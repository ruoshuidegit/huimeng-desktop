//! 跨端一次性 SSO 授权码桥梁：在保持远程网页零 Tauri 权限的前提下，
//! 通过宿主侧同源 `Webview::eval` / `eval_with_callback` 与 `~/.huimeng/editor/cloud-session.enc`
//! 双向同步登录态与登出动作。

use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tauri::{AppHandle, Emitter, Manager, Webview};
use tokio::sync::Mutex as AsyncMutex;
use url::Url;

use crate::editor_core::cloud::{
    self, CloudAuthStatus, DesktopSessionSummary, SsoLogoutMarker,
};

const BACKOFF_FAILURE_SECS: u64 = 30;
const BACKOFF_UNSUPPORTED_SECS: u64 = 300;
const WATCH_INTERVAL_MS: u64 = 1500;
const TICKET_POLL_INTERVAL_MS: u64 = 80;
const TICKET_POLL_MAX_ATTEMPTS: usize = 75;
const EVAL_TIMEOUT_MS: u64 = 3000;

#[derive(Debug, Default)]
struct SsoBridgeMemory {
    prev_web_uid: Option<i64>,
    suppress_web_logout_uid: Option<i64>,
    failed_web_pull: Option<(i64, i64, Instant)>,
    failed_desktop_push: Option<(i64, String, Instant)>,
    sso_unsupported_until: Option<Instant>,
}

#[derive(Default)]
pub struct SsoBridgeState {
    sync_lock: AsyncMutex<()>,
    inner: Mutex<SsoBridgeMemory>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebAuthSnapshot {
    pub bridge_ready: bool,
    pub logged_in: bool,
    pub user_id: Option<i64>,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReconcileAction {
    None,
    PushDesktopToWeb { user_id: i64, force: bool },
    PullWebToDesktop { user_id: i64 },
    LogoutWeb { user_id: i64 },
    LogoutDesktop { user_id: i64 },
}

pub fn cloud_entry_url() -> String {
    #[cfg(all(debug_assertions, not(feature = "commercial-gui")))]
    if let Ok(raw) = std::env::var("HUIMENG_DESKTOP_CLOUD_URL") {
        let trimmed = raw.trim();
        if let Ok(parsed) = Url::parse(trimmed) {
            let host = parsed.host_str().unwrap_or("");
            let allowed_https = parsed.scheme() == "https" && host == "tapxflow.com";
            let allowed_local =
                parsed.scheme() == "http" && matches!(host, "localhost" | "127.0.0.1");
            if allowed_https || allowed_local {
                return trimmed.to_string();
            }
        }
    }
    crate::CLOUD_URL.to_string()
}

pub fn cloud_base_origin_url(entry_url: &str) -> String {
    let Ok(parsed) = Url::parse(entry_url) else {
        return cloud::DEFAULT_CLOUD_BASE_URL.to_string();
    };
    let origin = parsed.origin().ascii_serialization();
    if origin == "null" {
        cloud::DEFAULT_CLOUD_BASE_URL.to_string()
    } else {
        origin
    }
}

pub fn expected_cloud_base_url() -> String {
    cloud_base_origin_url(&cloud_entry_url())
}

pub fn cloud_webview(app: &AppHandle) -> Option<Webview> {
    #[cfg(target_os = "windows")]
    {
        app.get_webview(crate::chrome::CLOUD_WEBVIEW)
    }
    #[cfg(not(target_os = "windows"))]
    {
        app.get_webview("main")
    }
}

pub fn is_trusted_cloud_url(expected_base_url: &str, actual_url: &str) -> bool {
    cloud::is_same_origin(expected_base_url, actual_url)
}

fn is_trusted_cloud_webview(webview: &Webview, expected_base_url: &str) -> bool {
    webview
        .url()
        .ok()
        .is_some_and(|url| is_trusted_cloud_url(expected_base_url, url.as_str()))
}

pub fn parse_eval_json(raw: &str) -> Option<Value> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "null" || trimmed == "undefined" {
        return None;
    }
    let val: Value = serde_json::from_str(trimmed).ok()?;
    match val {
        Value::String(inner) => serde_json::from_str::<Value>(inner.trim()).ok(),
        other => Some(other),
    }
}

pub fn decide_reconcile_action(
    web: &WebAuthSnapshot,
    desktop: Option<&DesktopSessionSummary>,
    logout_marker: Option<&SsoLogoutMarker>,
    prev_web_uid: Option<i64>,
    expected_base_url: &str,
) -> ReconcileAction {
    if !web.bridge_ready {
        return ReconcileAction::None;
    }

    let desktop_same_origin = desktop.filter(|d| {
        d.has_device_secret && cloud::is_same_origin(expected_base_url, &d.base_url)
    });

    // 观测到 Web 端实时从已登录变成未登录 -> 同步退出本地桌面会话
    if !web.logged_in {
        if let Some(prev_uid) = prev_web_uid {
            if let Some(d) = desktop_same_origin {
                if d.user_id == prev_uid {
                    return ReconcileAction::LogoutDesktop { user_id: prev_uid };
                }
            }
            return ReconcileAction::None;
        }
        return match desktop_same_origin {
            Some(d) => ReconcileAction::PushDesktopToWeb {
                user_id: d.user_id,
                force: false,
            },
            None => ReconcileAction::None,
        };
    }

    let Some(web_uid) = web.user_id else {
        return ReconcileAction::None;
    };

    match desktop_same_origin {
        None => {
            if let Some(marker) = logout_marker {
                if marker.logged_out_user_id == web_uid
                    && cloud::is_same_origin(expected_base_url, &marker.base_url)
                    && marker.logged_out_at_ms > web.updated_at_ms
                {
                    return ReconcileAction::LogoutWeb { user_id: web_uid };
                }
            }
            ReconcileAction::PullWebToDesktop { user_id: web_uid }
        }
        Some(d) if d.user_id == web_uid => ReconcileAction::None,
        Some(d) => {
            if d.saved_at_ms > web.updated_at_ms {
                ReconcileAction::PushDesktopToWeb {
                    user_id: d.user_id,
                    force: true,
                }
            } else {
                ReconcileAction::PullWebToDesktop { user_id: web_uid }
            }
        }
    }
}

pub fn emit_cloud_auth_changed(app: &AppHandle, status: &CloudAuthStatus) {
    if let Some(bridge) = app.try_state::<crate::editor_bridge::EditorBridgeState>() {
        let (_, prev_uid, prev_origin) = bridge.server.bridge_meta_snapshot();
        let new_uid = if status.logged_in {
            status.user.as_ref().map(|u| u.id)
        } else {
            None
        };
        let origin = crate::editor_bridge::resolve_bridge_site_origin(status);
        let account_changed = !status.logged_in
            || (prev_uid.is_some() && prev_uid != new_uid)
            || (prev_origin.is_some()
                && origin.is_some()
                && prev_origin.as_deref() != origin.as_deref());
        if account_changed && bridge.server.is_bridge_enabled() {
            bridge.server.disable_bridge();
        }
        if status.logged_in {
            bridge.server.update_bridge_identity(new_uid, origin.clone());
            if !bridge.server.is_bridge_enabled() {
                let _ = crate::editor_bridge::try_restore_persisted_bridge(&bridge.server, status);
            }
            let _ = crate::editor_core::server::write_local_engine_manifest(
                bridge.server.is_bridge_enabled(),
                origin.as_deref(),
            );
        }
        crate::editor_bridge::emit_bridge_state_event(app, &bridge.server);
    }
    let _ = app.emit_to(crate::LOCAL_EDITOR_WINDOW, "cloud-auth-changed", status);
}

async fn eval_json_value(webview: &Webview, js: &str, timeout_ms: u64) -> Option<Value> {
    let (tx, rx) = tokio::sync::oneshot::channel::<String>();
    let tx_slot = std::sync::Mutex::new(Some(tx));
    webview
        .eval_with_callback(js.to_string(), move |res| {
            if let Ok(mut guard) = tx_slot.lock() {
                if let Some(sender) = guard.take() {
                    let _ = sender.send(res);
                }
            }
        })
        .ok()?;
    let raw = tokio::time::timeout(Duration::from_millis(timeout_ms), rx)
        .await
        .ok()?
        .ok()?;
    parse_eval_json(&raw)
}

async fn read_web_auth_snapshot(webview: &Webview, expected_base_url: &str) -> Option<WebAuthSnapshot> {
    let expected_origin_json = serde_json::to_string(expected_base_url).ok()?;
    let js = format!(
        r#"(function() {{
  try {{
    if (window.location.origin !== {expected_origin_json}) return JSON.stringify({{ wrong_origin: true }});
    var bridgeReady = Boolean(window.__HM_DESKTOP_SSO_BRIDGE__);
    var raw = window.localStorage.getItem('auth-storage');
    var parsed = raw ? JSON.parse(raw) : null;
    var state = parsed && parsed.state ? parsed.state : null;
    var token = state && typeof state.token === 'string' ? state.token.trim() : '';
    var uid = state && state.user && typeof state.user.id === 'number' ? state.user.id : null;
    var updated = Number(window.localStorage.getItem('hm_web_auth_updated_at') || '0') || 0;
    return JSON.stringify({{
      bridge_ready: bridgeReady,
      logged_in: Boolean(token && uid),
      user_id: uid,
      updated_at_ms: updated
    }});
  }} catch (_e) {{
    return JSON.stringify({{ bridge_ready: false, logged_in: false, user_id: null, updated_at_ms: 0 }});
  }}
}})()"#
    );
    let val = eval_json_value(webview, &js, EVAL_TIMEOUT_MS).await?;
    if val.get("wrong_origin").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    Some(WebAuthSnapshot {
        bridge_ready: val.get("bridge_ready").and_then(Value::as_bool).unwrap_or(false),
        logged_in: val.get("logged_in").and_then(Value::as_bool).unwrap_or(false),
        user_id: val.get("user_id").and_then(Value::as_i64),
        updated_at_ms: val.get("updated_at_ms").and_then(Value::as_i64).unwrap_or(0),
    })
}

fn dispatch_ticket_to_webview(
    webview: &Webview,
    expected_base_url: &str,
    ticket: &str,
    user_id: i64,
    force: bool,
) -> bool {
    if !cloud::is_valid_sso_ticket(ticket) || !is_trusted_cloud_webview(webview, expected_base_url) {
        return false;
    }
    let Ok(expected_origin_json) = serde_json::to_string(expected_base_url) else {
        return false;
    };
    let Ok(detail_json) = serde_json::to_string(&json!({
        "ticket": ticket,
        "userId": user_id,
        "force": force,
    })) else {
        return false;
    };
    let js = format!(
        r#"(function() {{
  try {{
    if (window.location.origin !== {expected_origin_json}) return;
    var detail = {detail_json};
    window.__HM_DESKTOP_SSO_INBOX__ = detail;
    window.dispatchEvent(new CustomEvent('hm:desktop-sso-ticket', {{ detail: detail }}));
  }} catch (_e) {{}}
}})()"#
    );
    webview.eval(js).is_ok()
}

fn dispatch_logout_to_webview(
    webview: &Webview,
    expected_base_url: &str,
    user_id: Option<i64>,
) -> bool {
    if !is_trusted_cloud_webview(webview, expected_base_url) {
        return false;
    }
    let Ok(expected_origin_json) = serde_json::to_string(expected_base_url) else {
        return false;
    };
    let Ok(detail_json) = serde_json::to_string(&json!({ "userId": user_id })) else {
        return false;
    };
    let js = format!(
        r#"(function() {{
  try {{
    if (window.location.origin !== {expected_origin_json}) return;
    var detail = {detail_json};
    window.__HM_DESKTOP_SSO_PENDING_LOGOUT__ = detail;
    window.dispatchEvent(new CustomEvent('hm:desktop-sso-logout', {{ detail: detail }}));
  }} catch (_e) {{}}
}})()"#
    );
    webview.eval(js).is_ok()
}

async fn pull_web_sso_ticket(webview: &Webview, expected_base_url: &str) -> Option<String> {
    if !is_trusted_cloud_webview(webview, expected_base_url) {
        return None;
    }
    let req_id = format!("sso_{}", uuid::Uuid::new_v4().simple());
    let expected_origin_json = serde_json::to_string(expected_base_url).ok()?;
    let req_id_json = serde_json::to_string(&req_id).ok()?;
    let start_js = format!(
        r#"(function() {{
  try {{
    if (window.location.origin !== {expected_origin_json}) return JSON.stringify({{ ok: false }});
    var b = window.__HM_DESKTOP_SSO_BRIDGE__;
    if (!b || typeof b.mintDesktopTicket !== 'function') return JSON.stringify({{ ok: false }});
    return JSON.stringify({{ ok: Boolean(b.mintDesktopTicket({req_id_json})) }});
  }} catch (_e) {{
    return JSON.stringify({{ ok: false }});
  }}
}})()"#
    );
    let started = eval_json_value(webview, &start_js, EVAL_TIMEOUT_MS).await?;
    if started.get("ok").and_then(Value::as_bool) != Some(true) {
        return None;
    }

    let poll_js = format!(
        r#"(function() {{
  try {{
    if (window.location.origin !== {expected_origin_json}) return JSON.stringify({{ status: 'abort' }});
    var b = window.__HM_DESKTOP_SSO_BRIDGE__;
    if (!b || typeof b.consumeDesktopTicket !== 'function') return JSON.stringify({{ status: 'abort' }});
    var res = b.consumeDesktopTicket({req_id_json});
    return res || JSON.stringify({{ status: 'abort' }});
  }} catch (_e) {{
    return JSON.stringify({{ status: 'abort' }});
  }}
}})()"#
    );
    for _ in 0..TICKET_POLL_MAX_ATTEMPTS {
        tokio::time::sleep(Duration::from_millis(TICKET_POLL_INTERVAL_MS)).await;
        let Some(res) = eval_json_value(webview, &poll_js, EVAL_TIMEOUT_MS).await else {
            return None;
        };
        match res.get("status").and_then(Value::as_str) {
            Some("pending") => continue,
            Some("ok") => {
                let ticket = res.get("ticket").and_then(Value::as_str)?.trim().to_string();
                if cloud::is_valid_sso_ticket(&ticket) {
                    return Some(ticket);
                }
                return None;
            }
            _ => return None,
        }
    }
    None
}

fn is_backed_off(state: &SsoBridgeState, action: &ReconcileAction, web_updated_at: i64, desk_saved_at: &str) -> bool {
    let now = Instant::now();
    let Ok(mem) = state.inner.lock() else {
        return false;
    };
    if mem.sso_unsupported_until.is_some_and(|until| until > now) {
        return true;
    }
    match action {
        ReconcileAction::PullWebToDesktop { user_id } => mem
            .failed_web_pull
            .is_some_and(|(uid, ts, until)| uid == *user_id && ts == web_updated_at && until > now),
        ReconcileAction::PushDesktopToWeb { user_id, .. } => mem
            .failed_desktop_push
            .as_ref()
            .is_some_and(|(uid, saved, until)| uid == user_id && saved == desk_saved_at && *until > now),
        _ => false,
    }
}

fn record_sso_error(state: &SsoBridgeState, code: &str, action: &ReconcileAction, web_updated_at: i64, desk_saved_at: &str) {
    let Ok(mut mem) = state.inner.lock() else {
        return;
    };
    if code == "SSO_UNSUPPORTED" {
        mem.sso_unsupported_until = Some(Instant::now() + Duration::from_secs(BACKOFF_UNSUPPORTED_SECS));
        return;
    }
    let until = Instant::now() + Duration::from_secs(BACKOFF_FAILURE_SECS);
    match action {
        ReconcileAction::PullWebToDesktop { user_id } => {
            mem.failed_web_pull = Some((*user_id, web_updated_at, until));
        }
        ReconcileAction::PushDesktopToWeb { user_id, .. } => {
            mem.failed_desktop_push = Some((*user_id, desk_saved_at.to_string(), until));
        }
        _ => {}
    }
}

pub async fn reconcile_now(app: AppHandle) {
    let Some(state) = app.try_state::<SsoBridgeState>() else {
        return;
    };
    let _guard = state.sync_lock.lock().await;
    let Some(webview) = cloud_webview(&app) else {
        return;
    };
    let expected_base = expected_cloud_base_url();
    if !is_trusted_cloud_webview(&webview, &expected_base) {
        return;
    }
    let Some(web) = read_web_auth_snapshot(&webview, &expected_base).await else {
        return;
    };

    let (mut prev_web_uid, suppress_uid) = state
        .inner
        .lock()
        .map(|m| (m.prev_web_uid, m.suppress_web_logout_uid))
        .unwrap_or((None, None));
    if !web.logged_in && suppress_uid.is_some() {
        prev_web_uid = None;
        if let Ok(mut mem) = state.inner.lock() {
            mem.suppress_web_logout_uid = None;
            mem.prev_web_uid = None;
        }
    }

    let desktop = cloud::current_desktop_session_summary();
    let logout_marker = cloud::load_sso_logout_marker();
    let action = decide_reconcile_action(
        &web,
        desktop.as_ref(),
        logout_marker.as_ref(),
        prev_web_uid,
        &expected_base,
    );

    if let Ok(mut mem) = state.inner.lock() {
        mem.prev_web_uid = if web.logged_in { web.user_id } else { None };
    }

    let desk_saved_at = desktop
        .as_ref()
        .map(|d| d.saved_at.as_str())
        .unwrap_or("");
    if is_backed_off(state.inner(), &action, web.updated_at_ms, desk_saved_at) {
        return;
    }

    let proxy = crate::resolve_proxy_settings(&app).proxy_url().ok().flatten();
    cloud::set_runtime_proxy_url(proxy.clone());

    match action {
        ReconcileAction::None => {}
        ReconcileAction::LogoutDesktop { .. } => {
            if let Some(bridge) = app.try_state::<crate::editor_bridge::EditorBridgeState>() {
                bridge.server.disable_bridge();
                let _ = crate::editor_core::server::write_bridge_preference(false, None, None);
            }
            if let Ok(status) = cloud::cloud_logout_local_only() {
                emit_cloud_auth_changed(&app, &status);
            }
        }
        ReconcileAction::LogoutWeb { user_id } => {
            if dispatch_logout_to_webview(&webview, &expected_base, Some(user_id)) {
                if let Ok(mut mem) = state.inner.lock() {
                    mem.suppress_web_logout_uid = Some(user_id);
                    mem.prev_web_uid = None;
                }
            }
        }
        ReconcileAction::PushDesktopToWeb { user_id, force } => {
            match cloud::cloud_mint_web_sso_ticket(proxy).await {
                Ok(minted) => {
                    if dispatch_ticket_to_webview(
                        &webview,
                        &expected_base,
                        &minted.ticket,
                        minted.user_id,
                        force,
                    ) {
                        if let Ok(mut mem) = state.inner.lock() {
                            mem.prev_web_uid = Some(user_id);
                            mem.failed_desktop_push = None;
                        }
                    }
                }
                Err(err) => {
                    record_sso_error(state.inner(), &err.code, &action, web.updated_at_ms, desk_saved_at);
                }
            }
        }
        ReconcileAction::PullWebToDesktop { user_id } => {
            let Some(ticket) = pull_web_sso_ticket(&webview, &expected_base).await else {
                record_sso_error(state.inner(), "SSO_PULL_FAILED", &action, web.updated_at_ms, desk_saved_at);
                return;
            };
            match cloud::cloud_exchange_sso_ticket_to_desktop(
                expected_base,
                ticket,
                proxy.clone(),
            )
            .await
            {
                Ok(status) => {
                    if let Ok(mut mem) = state.inner.lock() {
                        mem.failed_web_pull = None;
                        mem.prev_web_uid = Some(user_id);
                    }
                    emit_cloud_auth_changed(&app, &status);
                    let app_lease = app.clone();
                    tauri::async_runtime::spawn(async move {
                        if cloud::cloud_refresh_entitlement_lease(proxy).await.is_ok() {
                            crate::editor_bridge::sync_bridge_after_lease_refresh(&app_lease);
                        }
                    });
                }
                Err(err) => {
                    record_sso_error(state.inner(), &err.code, &action, web.updated_at_ms, desk_saved_at);
                }
            }
        }
    }
}

pub async fn notify_desktop_logged_in(app: AppHandle, status: CloudAuthStatus) {
    emit_cloud_auth_changed(&app, &status);
    let app_lease = app.clone();
    let lease_proxy = crate::resolve_proxy_settings(&app).proxy_url().ok().flatten();
    tauri::async_runtime::spawn(async move {
        if cloud::cloud_refresh_entitlement_lease(lease_proxy).await.is_ok() {
            crate::editor_bridge::sync_bridge_after_lease_refresh(&app_lease);
        }
    });
    let Some(state) = app.try_state::<SsoBridgeState>() else {
        return;
    };
    let _guard = state.sync_lock.lock().await;
    if let Ok(mut mem) = state.inner.lock() {
        mem.failed_desktop_push = None;
        mem.failed_web_pull = None;
        mem.suppress_web_logout_uid = None;
    }
    let Some(webview) = cloud_webview(&app) else {
        return;
    };
    let expected_base = expected_cloud_base_url();
    if !cloud::is_same_origin(&expected_base, &status.base_url)
        || !is_trusted_cloud_webview(&webview, &expected_base)
    {
        return;
    }
    let proxy = crate::resolve_proxy_settings(&app).proxy_url().ok().flatten();
    if let Ok(minted) = cloud::cloud_mint_web_sso_ticket(proxy).await {
        if dispatch_ticket_to_webview(
            &webview,
            &expected_base,
            &minted.ticket,
            minted.user_id,
            true,
        ) {
            if let Ok(mut mem) = state.inner.lock() {
                mem.prev_web_uid = Some(minted.user_id);
            }
        }
    }
}

pub async fn notify_desktop_logged_out(
    app: AppHandle,
    status: CloudAuthStatus,
    prev_user_id: Option<i64>,
    prev_base_url: String,
) {
    emit_cloud_auth_changed(&app, &status);
    let Some(state) = app.try_state::<SsoBridgeState>() else {
        return;
    };
    let _guard = state.sync_lock.lock().await;
    let Some(webview) = cloud_webview(&app) else {
        return;
    };
    let expected_base = expected_cloud_base_url();
    if !cloud::is_same_origin(&expected_base, &prev_base_url)
        || !is_trusted_cloud_webview(&webview, &expected_base)
    {
        return;
    }
    if dispatch_logout_to_webview(&webview, &expected_base, prev_user_id) {
        if let Ok(mut mem) = state.inner.lock() {
            mem.suppress_web_logout_uid = prev_user_id;
            mem.prev_web_uid = None;
        }
    }
}

pub fn start_watcher(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_millis(WATCH_INTERVAL_MS)).await;
            if cloud_webview(&app).is_none() {
                continue;
            }
            reconcile_now(app.clone()).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn desk(uid: i64, saved_at_ms: i64, base: &str) -> DesktopSessionSummary {
        DesktopSessionSummary {
            base_url: base.to_string(),
            user_id: uid,
            username: format!("u{uid}"),
            saved_at: "2026-12-25T00:00:00Z".into(),
            saved_at_ms,
            has_device_secret: true,
        }
    }

    #[test]
    fn reconcile_matrix_handles_all_auth_combinations() {
        let base = "https://tapxflow.com";

        // 1. Both logged out -> None
        assert_eq!(
            decide_reconcile_action(
                &WebAuthSnapshot { bridge_ready: true, logged_in: false, user_id: None, updated_at_ms: 0 },
                None,
                None,
                None,
                base,
            ),
            ReconcileAction::None
        );

        // 2. Web logged out + Desktop logged in -> Push desktop -> web
        let d7 = desk(7, 2000, base);
        assert_eq!(
            decide_reconcile_action(
                &WebAuthSnapshot { bridge_ready: true, logged_in: false, user_id: None, updated_at_ms: 0 },
                Some(&d7),
                None,
                None,
                base,
            ),
            ReconcileAction::PushDesktopToWeb { user_id: 7, force: false }
        );

        // 3. Web logged in + Desktop logged out (no logout marker) -> Pull web -> desktop
        assert_eq!(
            decide_reconcile_action(
                &WebAuthSnapshot { bridge_ready: true, logged_in: true, user_id: Some(7), updated_at_ms: 1000 },
                None,
                None,
                None,
                base,
            ),
            ReconcileAction::PullWebToDesktop { user_id: 7 }
        );

        // 4. Web logged in + Desktop logged out with newer marker -> Logout web (anti-resurrection)
        let marker = SsoLogoutMarker {
            logged_out_at_ms: 2000,
            logged_out_user_id: 7,
            base_url: base.to_string(),
        };
        assert_eq!(
            decide_reconcile_action(
                &WebAuthSnapshot { bridge_ready: true, logged_in: true, user_id: Some(7), updated_at_ms: 1000 },
                None,
                Some(&marker),
                None,
                base,
            ),
            ReconcileAction::LogoutWeb { user_id: 7 }
        );

        // 5. Same user logged in on both -> None
        assert_eq!(
            decide_reconcile_action(
                &WebAuthSnapshot { bridge_ready: true, logged_in: true, user_id: Some(7), updated_at_ms: 1000 },
                Some(&d7),
                None,
                Some(7),
                base,
            ),
            ReconcileAction::None
        );

        // 6. Different users -> newer side wins
        let d9_newer = desk(9, 5000, base);
        assert_eq!(
            decide_reconcile_action(
                &WebAuthSnapshot { bridge_ready: true, logged_in: true, user_id: Some(7), updated_at_ms: 1000 },
                Some(&d9_newer),
                None,
                Some(7),
                base,
            ),
            ReconcileAction::PushDesktopToWeb { user_id: 9, force: true }
        );
        let d9_older = desk(9, 500, base);
        assert_eq!(
            decide_reconcile_action(
                &WebAuthSnapshot { bridge_ready: true, logged_in: true, user_id: Some(7), updated_at_ms: 1000 },
                Some(&d9_older),
                None,
                Some(7),
                base,
            ),
            ReconcileAction::PullWebToDesktop { user_id: 7 }
        );

        // 7. Observed live web logout -> logout desktop
        assert_eq!(
            decide_reconcile_action(
                &WebAuthSnapshot { bridge_ready: true, logged_in: false, user_id: None, updated_at_ms: 0 },
                Some(&d7),
                None,
                Some(7),
                base,
            ),
            ReconcileAction::LogoutDesktop { user_id: 7 }
        );

        // 8. Bridge not ready or different origin desktop session -> None
        assert_eq!(
            decide_reconcile_action(
                &WebAuthSnapshot { bridge_ready: false, logged_in: false, user_id: None, updated_at_ms: 0 },
                Some(&d7),
                None,
                None,
                base,
            ),
            ReconcileAction::None
        );
        let d_other_origin = desk(7, 2000, "http://localhost:5011");
        assert_eq!(
            decide_reconcile_action(
                &WebAuthSnapshot { bridge_ready: true, logged_in: false, user_id: None, updated_at_ms: 0 },
                Some(&d_other_origin),
                None,
                None,
                base,
            ),
            ReconcileAction::None
        );
    }

    #[test]
    fn parses_eval_json_for_wkwebview_and_webview2() {
        assert_eq!(
            parse_eval_json(r#"{"status":"ok","ticket":"hm_sso_abc"}"#).unwrap()["status"],
            "ok"
        );
        assert_eq!(
            parse_eval_json(r#""{\"status\":\"pending\"}""#).unwrap()["status"],
            "pending"
        );
        assert!(parse_eval_json("").is_none());
        assert!(parse_eval_json("null").is_none());
    }

    #[test]
    fn trusted_cloud_url_requires_exact_origin() {
        assert!(is_trusted_cloud_url("https://tapxflow.com", "https://tapxflow.com/main?client=desktop"));
        assert!(!is_trusted_cloud_url("https://tapxflow.com", "https://tapxflow.com.evil.example/"));
        assert!(!is_trusted_cloud_url("https://tapxflow.com", "http://tapxflow.com/"));
        assert!(is_trusted_cloud_url("http://localhost:3011", "http://localhost:3011/main?client=desktop"));
        assert!(!is_trusted_cloud_url("http://localhost:3011", "http://localhost:3012/main"));
    }
}
