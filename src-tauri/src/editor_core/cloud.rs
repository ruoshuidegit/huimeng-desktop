use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, RANGE};
use reqwest::StatusCode;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::{Mutex as AsyncMutex, Semaphore};
use tokio::task::JoinSet;
use url::Url;

use super::ffmpeg::{ensure_preview_assets, probe_media, resolve_ffmpeg_tools, FfmpegTools};
use super::model::{
    cloud_project_path, editor_data_root, init_project_from_cloud_clips, load_project, now_iso,
    push_project_snapshot, resolve_clip_trim_window, save_project_atomic, stable_uuid,
    CloudBinding, CloudClipRef, CloudTrackClipInput, EditorError, MediaAsset, ProjectFile,
    TimelineMarker, TrackClip, MAX_TRACK_CLIPS,
};
use super::rpc::project_work_dir;

pub const DEFAULT_CLOUD_BASE_URL: &str = "https://tapxflow.com";
const CLOUD_USER_AGENT: &str = concat!("HuimengEditor/", env!("CARGO_PKG_VERSION"));
const SESSION_FILE_NAME: &str = "cloud-session.enc";
const LEGACY_SESSION_FILE_NAME: &str = "cloud-session.json";
const SSO_SYNC_STATE_FILE_NAME: &str = "sso-sync-state.json";
const MAX_CONCURRENT_DOWNLOADS: usize = 3;
const CONNECT_TIMEOUT_SECS: u64 = 15;
const API_TIMEOUT_SECS: u64 = 30;
const DOWNLOAD_TIMEOUT_SECS: u64 = 180;

static REFRESH_LOCK: OnceLock<AsyncMutex<()>> = OnceLock::new();
static RUNTIME_PROXY_URL: OnceLock<std::sync::RwLock<Option<Url>>> = OnceLock::new();

fn refresh_lock() -> &'static AsyncMutex<()> {
    REFRESH_LOCK.get_or_init(|| AsyncMutex::new(()))
}

fn runtime_proxy_slot() -> &'static std::sync::RwLock<Option<Url>> {
    RUNTIME_PROXY_URL.get_or_init(|| std::sync::RwLock::new(None))
}

pub fn set_runtime_proxy_url(proxy: Option<Url>) {
    if let Ok(mut guard) = runtime_proxy_slot().write() {
        *guard = proxy;
    }
}

pub fn effective_proxy_url(explicit: Option<&Url>) -> Option<Url> {
    if let Some(p) = explicit {
        return Some(p.clone());
    }
    runtime_proxy_slot().read().ok().and_then(|g| g.clone())
}

pub fn is_same_origin(base_url: &str, target_url: &str) -> bool {
    let (Ok(base), Ok(target)) = (Url::parse(base_url), Url::parse(target_url)) else {
        return false;
    };
    base.scheme() == target.scheme()
        && base.host_str().is_some()
        && base.host_str() == target.host_str()
        && base.port_or_known_default() == target.port_or_known_default()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HuimengAuthKind {
    AccountSession { username: String },
    CliApiKey,
    None,
}

#[derive(Debug, Clone)]
pub struct ResolvedHuimengAuth {
    pub base_url: String,
    pub kind: HuimengAuthKind,
    pub bearer: Option<String>,
    pub session_path: Option<PathBuf>,
}

impl ResolvedHuimengAuth {
    pub fn is_authenticated(&self) -> bool {
        !matches!(self.kind, HuimengAuthKind::None)
            && self.current_bearer().is_some_and(|t| !t.trim().is_empty())
    }

    pub fn source_label(&self) -> &'static str {
        match self.kind {
            HuimengAuthKind::AccountSession { .. } => "account",
            HuimengAuthKind::CliApiKey => "cli",
            HuimengAuthKind::None => "none",
        }
    }

    pub fn account_username(&self) -> Option<&str> {
        match &self.kind {
            HuimengAuthKind::AccountSession { username } => Some(username.as_str()),
            _ => None,
        }
    }

    pub fn current_bearer(&self) -> Option<String> {
        if let HuimengAuthKind::AccountSession { .. } = &self.kind {
            if let Some(ref p) = self.session_path {
                if let Some(sess) = load_session_from(p) {
                    if !sess.access_token.trim().is_empty() {
                        return Some(sess.access_token);
                    }
                }
            }
        }
        self.bearer.clone().filter(|s| !s.trim().is_empty())
    }
}

fn opt_trimmed(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

pub fn resolve_huimeng_auth() -> ResolvedHuimengAuth {
    let sess_path = cloud_session_path().ok();
    let home = dirs::home_dir();
    let env_base = std::env::var("HUIMENG_BASE_URL").ok();
    let env_key = std::env::var("HUIMENG_API_KEY").ok();
    resolve_huimeng_auth_in(
        sess_path.as_deref(),
        home.as_deref(),
        env_base.as_deref(),
        env_key.as_deref(),
    )
}

pub fn resolve_huimeng_auth_in(
    session_path: Option<&Path>,
    home_dir: Option<&Path>,
    env_base: Option<&str>,
    env_key: Option<&str>,
) -> ResolvedHuimengAuth {
    let raw_env_base = opt_trimmed(env_base);
    let norm_env_base = match raw_env_base.as_deref() {
        Some(raw) => match normalize_base_url(raw) {
            Ok(valid) => Some(valid),
            // 显式指定了不安全或非法的站点地址（如非本机明文 HTTP），绝不携带任何凭据。
            Err(_) => {
                return ResolvedHuimengAuth {
                    base_url: DEFAULT_CLOUD_BASE_URL.to_string(),
                    kind: HuimengAuthKind::None,
                    bearer: None,
                    session_path: None,
                };
            }
        },
        None => None,
    };

    if let Some(key) = opt_trimmed(env_key) {
        return ResolvedHuimengAuth {
            base_url: norm_env_base.unwrap_or_else(|| DEFAULT_CLOUD_BASE_URL.to_string()),
            kind: HuimengAuthKind::CliApiKey,
            bearer: Some(key),
            session_path: None,
        };
    }

    if let Some(sp) = session_path {
        if let Some(session) = load_session_from(sp) {
            if let Ok(valid_base) = normalize_base_url(&session.base_url) {
                let env_matches = norm_env_base
                    .as_deref()
                    .map_or(true, |target| is_same_origin(&valid_base, target));
                if env_matches {
                    return ResolvedHuimengAuth {
                        base_url: valid_base,
                        kind: HuimengAuthKind::AccountSession {
                            username: session.user.username,
                        },
                        bearer: Some(session.access_token),
                        session_path: Some(sp.to_path_buf()),
                    };
                }
            }
        }
    }

    let mut stored_base: Option<String> = None;
    let mut stored_key: Option<String> = None;
    if let Some(home) = home_dir {
        let hm_dir = home.join(".huimeng");
        let profile = fs::read_to_string(hm_dir.join("active-profile.json"))
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .and_then(|v| v["name"].as_str().map(ToString::to_string))
            .unwrap_or_else(|| "default".to_string());
        let cred_path = if profile == "default" {
            hm_dir.join("credentials.json")
        } else {
            hm_dir.join("profiles").join(profile).join("credentials.json")
        };
        if let Ok(raw) = fs::read_to_string(cred_path) {
            if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                if let Some(valid_base) =
                    opt_trimmed(val["base_url"].as_str()).and_then(|b| normalize_base_url(&b).ok())
                {
                    stored_base = Some(valid_base);
                    stored_key = opt_trimmed(val["api_key"].as_str());
                }
            }
        }
    }

    let base_url = norm_env_base
        .clone()
        .or_else(|| stored_base.clone())
        .unwrap_or_else(|| DEFAULT_CLOUD_BASE_URL.to_string());

    let site_matches = stored_base
        .as_deref()
        .is_some_and(|b| is_same_origin(b, &base_url));
    if site_matches {
        if let Some(key) = stored_key {
            return ResolvedHuimengAuth {
                base_url,
                kind: HuimengAuthKind::CliApiKey,
                bearer: Some(key),
                session_path: None,
            };
        }
    }

    ResolvedHuimengAuth {
        base_url,
        kind: HuimengAuthKind::None,
        bearer: None,
        session_path: None,
    }
}

#[derive(Debug, Clone)]
pub struct CloudHttpResult {
    pub status: u16,
    pub body: String,
    pub request_id: String,
}

fn run_blocking_future<F, T>(fut: F) -> Result<T, EditorError>
where
    F: std::future::Future<Output = Result<T, EditorError>> + Send,
    T: Send,
{
    let exec = move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| EditorError::io_error(format!("初始化网络运行时失败: {e}")))?;
        rt.block_on(fut)
    };
    if tokio::runtime::Handle::try_current().is_err() {
        exec()
    } else {
        std::thread::scope(|s| {
            s.spawn(exec)
                .join()
                .map_err(|_| EditorError::io_error("云端请求执行线程异常中止"))?
        })
    }
}

fn header_request_id(headers: &reqwest::header::HeaderMap) -> String {
    headers
        .get("x-request-id")
        .or_else(|| headers.get("x-tt-logid"))
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string()
}

pub fn huimeng_json_request_sync(
    auth: &ResolvedHuimengAuth,
    method: &str,
    path_and_query: &str,
    json_body: Option<&Value>,
    timeout_secs: u64,
    proxy_url: Option<&Url>,
) -> Result<CloudHttpResult, EditorError> {
    let eff_proxy = effective_proxy_url(proxy_url);
    let url = format!(
        "{}{}",
        auth.base_url.trim_end_matches('/'),
        path_and_query
    );
    let method_owned = reqwest::Method::from_bytes(method.as_bytes())
        .map_err(|_| EditorError::invalid_input("不支持的 HTTP 方法"))?;
    let body_bytes = match json_body {
        Some(v) => Some(
            serde_json::to_vec(v)
                .map_err(|e| EditorError::io_error(format!("序列化请求载荷失败: {e}")))?,
        ),
        None => None,
    };
    let is_account = matches!(auth.kind, HuimengAuthKind::AccountSession { .. });
    let sess_path = auth.session_path.clone();
    let initial_bearer = auth.current_bearer();

    run_blocking_future(async move {
        let client = build_http_client(&url, eff_proxy.as_ref(), timeout_secs)?;
        let mut active_bearer = initial_bearer;
        for attempt in 0..2 {
            let ver_hdr = hm_security_core::hm_obf!("X-HM-Client-Ver");
            let mut req = client
                .request(method_owned.clone(), &url)
                .header(ver_hdr.as_str(), env!("CARGO_PKG_VERSION"));
            if let Some(ref tok) = active_bearer {
                req = req.header(AUTHORIZATION, format!("Bearer {tok}"));
            }
            if let Some(ref bytes) = body_bytes {
                req = req
                    .header(CONTENT_TYPE, "application/json")
                    .body(bytes.clone());
            }
            let resp = req
                .send()
                .await
                .map_err(|e| map_reqwest_error(e, "请求云端接口"))?;
            let status = resp.status();
            let req_id = header_request_id(resp.headers());
            let bytes = resp
                .bytes()
                .await
                .map_err(|e| map_reqwest_error(e, "读取云端响应"))?;
            // 仅在账号态收到 401 时刷新 JWT 并重试一次；5xx/超时/网络错误绝不重试。
            if status == StatusCode::UNAUTHORIZED && is_account {
                if attempt == 0 {
                    if let (Some(ref sp), Some(ref used_tok)) = (&sess_path, &active_bearer) {
                        let refreshed =
                            refresh_session_at(sp, used_tok, eff_proxy.as_ref()).await?;
                        active_bearer = Some(refreshed.access_token);
                        continue;
                    }
                }
                if let Some(ref sp) = sess_path {
                    clear_session_at(sp);
                }
                super::entitlement::clear_signed_lease();
                return Err(EditorError::new(
                    "AUTH_EXPIRED",
                    401,
                    "登录状态已过期，请重新登录",
                ));
            }
            let body = String::from_utf8_lossy(&bytes).to_string();
            return Ok(CloudHttpResult {
                status: status.as_u16(),
                body,
                request_id: req_id,
            });
        }
        Err(EditorError::new(
            "AUTH_EXPIRED",
            401,
            "登录状态已过期，请重新登录",
        ))
    })
}

pub fn huimeng_download_to_file_sync(
    auth: &ResolvedHuimengAuth,
    download_url: &str,
    out_path: &Path,
    max_bytes: Option<u64>,
    timeout_secs: u64,
    proxy_url: Option<&Url>,
) -> Result<u64, EditorError> {
    let resolved_url = resolve_media_url(&auth.base_url, download_url)?;
    let parsed = Url::parse(&resolved_url)
        .map_err(|_| EditorError::invalid_input("云端返回的音频下载地址格式无效"))?;
    let same_origin = is_same_origin(&auth.base_url, &resolved_url);
    let is_local_http = same_origin
        && parsed.scheme() == "http"
        && parsed.host_str().is_some_and(is_loopback_host);
    if (parsed.scheme() != "https" && !is_local_http)
        || parsed.host_str().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return Err(EditorError::invalid_input("云端返回的音频下载地址不安全或缺少 HTTPS"));
    }

    let eff_proxy = effective_proxy_url(proxy_url);
    let url_owned = resolved_url;
    let dest = dunce::simplified(out_path).to_path_buf();
    let is_account = matches!(auth.kind, HuimengAuthKind::AccountSession { .. });
    let sess_path = auth.session_path.clone();
    let initial_bearer = if same_origin {
        auth.current_bearer()
    } else {
        None
    };

    run_blocking_future(async move {
        let client = build_http_client(&url_owned, eff_proxy.as_ref(), timeout_secs)?;
        let mut active_bearer = initial_bearer;
        for attempt in 0..2 {
            let mut req = client
                .get(&url_owned)
                .header(reqwest::header::ACCEPT, "audio/*,*/*");
            if let Some(ref tok) = active_bearer {
                req = req.header(AUTHORIZATION, format!("Bearer {tok}"));
            }
            let mut resp = req
                .send()
                .await
                .map_err(|e| map_reqwest_error(e, "下载云端音频"))?;
            let status = resp.status();
            if status == StatusCode::UNAUTHORIZED && same_origin && is_account {
                if attempt == 0 {
                    if let (Some(ref sp), Some(ref used_tok)) = (&sess_path, &active_bearer) {
                        let refreshed =
                            refresh_session_at(sp, used_tok, eff_proxy.as_ref()).await?;
                        active_bearer = Some(refreshed.access_token);
                        continue;
                    }
                }
                if let Some(ref sp) = sess_path {
                    clear_session_at(sp);
                }
                super::entitlement::clear_signed_lease();
                return Err(EditorError::new(
                    "AUTH_EXPIRED",
                    401,
                    "登录状态已过期，请重新登录",
                ));
            }
            if !status.is_success() {
                return Err(EditorError::io_error(
                    "云端音频已完成，下载失败（可使用原任务 ID 取回）",
                ));
            }
            if let Some(limit) = max_bytes {
                if let Some(cl) = resp.content_length() {
                    if cl > limit {
                        return Err(EditorError::io_error("下载音频超出大小上限"));
                    }
                }
            }
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| EditorError::io_error(format!("创建音频保存目录失败: {e}")))?;
            }
            let part_path = dest.with_extension(format!(
                "{}.part",
                dest.extension().and_then(|s| s.to_str()).unwrap_or("tmp")
            ));
            let mut file = File::create(&part_path)
                .map_err(|e| EditorError::io_error(format!("创建临时音频文件失败: {e}")))?;
            let mut written: u64 = 0;
            let write_res: Result<(), EditorError> = async {
                while let Some(chunk) = resp
                    .chunk()
                    .await
                    .map_err(|e| map_reqwest_error(e, "读取云端音频"))?
                {
                    written = written.saturating_add(chunk.len() as u64);
                    if let Some(limit) = max_bytes {
                        if written > limit {
                            return Err(EditorError::io_error("下载音频超出大小上限"));
                        }
                    }
                    file.write_all(&chunk)
                        .map_err(|e| EditorError::io_error(format!("写入云端音频文件失败: {e}")))?;
                }
                file.sync_all()
                    .map_err(|e| EditorError::io_error(format!("音频文件刷盘失败: {e}")))?;
                Ok(())
            }
            .await;
            drop(file);
            if let Err(err) = write_res {
                let _ = fs::remove_file(&part_path);
                return Err(err);
            }
            if dest.exists() {
                let _ = fs::remove_file(&dest);
            }
            if let Err(e) = fs::rename(&part_path, &dest) {
                let _ = fs::remove_file(&part_path);
                return Err(EditorError::io_error(format!("保存云端音频文件失败: {e}")));
            }
            return Ok(written);
        }
        Err(EditorError::new(
            "AUTH_EXPIRED",
            401,
            "登录状态已过期，请重新登录",
        ))
    })
}

fn ensure_rustls_ring_provider() {
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        let _ = rustls::crypto::ring::default_provider().install_default();
    }
}

fn null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    T: Default + Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

fn null_default_aspect_ratio<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<String>::deserialize(deserializer)?
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(default_aspect_ratio))
}

fn null_default_project_kind<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<String>::deserialize(deserializer)?
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(default_project_kind))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudUser {
    pub id: i64,
    pub username: String,
    #[serde(default, deserialize_with = "null_default")]
    pub email: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub full_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CloudSession {
    base_url: String,
    access_token: String,
    refresh_token: String,
    user: CloudUser,
    saved_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    device_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    device_id_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    device_secret: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct DesktopTokenResponse {
    access_token: String,
    refresh_token: String,
    user: CloudUser,
    #[serde(default)]
    device_id: Option<i64>,
    #[serde(default)]
    device_id_hash: Option<String>,
    #[serde(default)]
    device_secret: Option<String>,
    #[serde(default)]
    server_unix_ts: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudAuthStatus {
    pub logged_in: bool,
    pub base_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<CloudUser>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SsoLogoutMarker {
    pub logged_out_at_ms: i64,
    pub logged_out_user_id: i64,
    pub base_url: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopSessionSummary {
    pub base_url: String,
    pub user_id: i64,
    pub username: String,
    pub saved_at: String,
    pub saved_at_ms: i64,
    pub has_device_secret: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopSsoTicketResult {
    pub ticket: String,
    pub user_id: i64,
    pub base_url: String,
}

#[derive(Debug, Clone, Deserialize)]
struct TokenResponse {
    access_token: String,
    refresh_token: String,
    user: CloudUser,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloudProjectItem {
    pub id: i64,
    pub title: String,
    #[serde(default)]
    pub genre: Option<String>,
    #[serde(default)]
    pub style: Option<String>,
    #[serde(default = "default_aspect_ratio", deserialize_with = "null_default_aspect_ratio")]
    pub aspect_ratio: String,
    #[serde(default = "default_project_kind", deserialize_with = "null_default_project_kind")]
    pub project_kind: String,
    #[serde(default, deserialize_with = "null_default")]
    pub status: String,
    #[serde(default)]
    pub description_preview: Option<String>,
    #[serde(default)]
    pub cover_image_url: Option<String>,
    #[serde(default)]
    pub created_at: Option<String>,
    #[serde(default)]
    pub updated_at: Option<String>,
}

fn default_aspect_ratio() -> String {
    "9:16".to_string()
}

fn default_project_kind() -> String {
    "linear".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloudProjectPage {
    pub items: Vec<CloudProjectItem>,
    pub total: i64,
    pub page: u32,
    pub page_size: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloudEpisodeItem {
    pub id: i64,
    pub episode_number: i64,
    #[serde(default, deserialize_with = "null_default")]
    pub title: String,
    #[serde(default, deserialize_with = "null_default")]
    pub status: String,
    #[serde(default, deserialize_with = "null_default")]
    pub has_script: bool,
    #[serde(default, deserialize_with = "null_default")]
    pub video_draft_count: i64,
    #[serde(default, deserialize_with = "null_default")]
    pub video_draft_selected_count: i64,
    #[serde(default, deserialize_with = "null_default")]
    pub video_draft_completed_count: i64,
    #[serde(default, deserialize_with = "null_default")]
    pub video_draft_downloadable_count: i64,
}

#[derive(Debug, Clone, Deserialize)]
struct StudioSnapshotResponse {
    #[serde(default, deserialize_with = "null_default")]
    episodes: Vec<CloudEpisodeItem>,
}

#[derive(Debug, Clone, Deserialize)]
struct FallbackEpisodeItem {
    id: i64,
    episode_number: i64,
    #[serde(default, deserialize_with = "null_default")]
    title: String,
    #[serde(default, deserialize_with = "null_default")]
    status: String,
    #[serde(default, deserialize_with = "null_default")]
    has_script: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClipScope {
    Selected,
    PreferSelected,
}

impl ClipScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Selected => "selected",
            Self::PreferSelected => "prefer_selected",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PullMode {
    PerEpisode,
    MergeSingleTrack,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TakeBoardResponse {
    #[allow(dead_code)]
    pub episode_id: i64,
    #[serde(default, deserialize_with = "null_default")]
    pub items: Vec<TakeBoardItem>,
    #[serde(default, deserialize_with = "null_default")]
    #[allow(dead_code)]
    pub total: i64,
    #[serde(default, deserialize_with = "null_default")]
    #[allow(dead_code)]
    pub selected_count: i64,
    #[serde(default, deserialize_with = "null_default")]
    #[allow(dead_code)]
    pub downloadable_count: i64,
    #[serde(default)]
    pub delivery_fingerprint: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TakeBoardItem {
    pub draft_id: String,
    #[serde(default, deserialize_with = "null_default")]
    pub status: String,
    #[serde(default, deserialize_with = "null_default")]
    pub scene_position: i64,
    #[serde(default, deserialize_with = "null_default")]
    pub position: i64,
    #[serde(default)]
    pub selection: Option<TakeBoardSelection>,
    #[serde(default, deserialize_with = "null_default")]
    pub candidates: Vec<TakeBoardCandidate>,
    #[serde(default)]
    pub flashback_plan: Option<super::model::CloudFlashbackPlan>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TakeBoardSelection {
    #[allow(dead_code)]
    pub id: Option<String>,
    pub take_id: String,
    #[serde(default)]
    pub start_ms: Option<u64>,
    #[serde(default)]
    pub end_ms: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TakeBoardCandidate {
    #[serde(default, deserialize_with = "null_default")]
    pub id: String,
    #[serde(default, deserialize_with = "null_default")]
    pub take_id: String,
    #[serde(default, deserialize_with = "null_default")]
    pub status: String,
    #[serde(default)]
    pub video_url: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    pub duration_ms: Option<u64>,
    #[serde(default)]
    pub sha256: Option<String>,
    #[serde(default)]
    pub media_id: Option<i64>,
}

impl TakeBoardCandidate {
    fn effective_take_id(&self) -> &str {
        if !self.take_id.trim().is_empty() {
            self.take_id.trim()
        } else {
            self.id.trim()
        }
    }

    fn usable_video_url(&self) -> Option<&str> {
        if self.status != "ready" {
            return None;
        }
        self.video_url
            .as_deref()
            .map(str::trim)
            .filter(|u| !u.is_empty())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct PlannedCloudClip {
    pub episode_id: i64,
    pub episode_number: i64,
    pub draft_id: String,
    pub take_id: String,
    pub media_id: Option<i64>,
    pub scene_position: i64,
    pub position: i64,
    pub label: String,
    pub video_url: String,
    pub sha256: Option<String>,
    pub selection_start_ms: Option<u64>,
    pub selection_end_ms: Option<u64>,
    pub from_selection: bool,
    pub flashback_plan: Option<super::model::CloudFlashbackPlan>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedCloudClip {
    pub episode_id: i64,
    pub episode_number: i64,
    pub draft_id: String,
    pub scene_position: i64,
    pub position: i64,
    pub label: String,
    pub reason: &'static str,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ResolvedBoardEntry {
    Clip(PlannedCloudClip),
    Skipped(SkippedCloudClip),
}

#[derive(Debug, Clone)]
pub struct ResolvedEpisodeBoard {
    pub entries: Vec<ResolvedBoardEntry>,
    pub clip_count: usize,
    pub skipped_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloudPullProgress {
    pub phase: String,
    pub episode_index: usize,
    pub episode_total: usize,
    pub episode_number: i64,
    pub episode_title: String,
    pub clip_done: usize,
    pub clip_total: usize,
    pub cached_clips: usize,
    pub skipped_clips: usize,
    pub current_clip_label: String,
    pub downloaded_bytes: u64,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloudPullEpisodeReport {
    pub episode_id: i64,
    pub episode_number: i64,
    pub episode_title: String,
    pub project_path: Option<String>,
    pub project_name: Option<String>,
    pub clip_count: usize,
    pub skipped_clip_count: usize,
    pub cached_clip_count: usize,
}

#[derive(Debug, Clone)]
pub struct CloudPullOutcome {
    pub opened_project_path: String,
    pub opened_project: ProjectFile,
    pub opened_data: Value,
    pub created_projects: Vec<CloudPullEpisodeReport>,
    pub skipped_episodes: Vec<CloudPullEpisodeReport>,
    pub total_clips: usize,
    pub total_skipped_clips: usize,
    pub total_cached_clips: usize,
}

pub struct CloudPullRequest {
    pub project_id: i64,
    pub project_title: String,
    pub episodes: Vec<CloudEpisodeItem>,
    pub scope: ClipScope,
    pub mode: PullMode,
}

enum DownloadOutcome {
    Downloaded {
        path: PathBuf,
        #[cfg_attr(not(test), allow(dead_code))]
        bytes: u64,
        cached: bool,
    },
    TicketExpired,
    Cancelled,
}

pub fn normalize_base_url(raw: &str) -> Result<String, EditorError> {
    let trimmed = raw.trim();
    let candidate = if trimmed.is_empty() {
        DEFAULT_CLOUD_BASE_URL
    } else {
        trimmed
    };
    let parsed = Url::parse(candidate).map_err(|_| {
        EditorError::invalid_input("服务器地址格式无效，请输入如 https://tapxflow.com 的地址")
    })?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(EditorError::invalid_input("服务器地址不能包含账号或密码"));
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(EditorError::invalid_input("服务器地址不能包含查询参数或锚点"));
    }
    let path = parsed.path();
    if !path.is_empty() && path != "/" {
        return Err(EditorError::invalid_input(
            "服务器地址请只填写站点根地址，不要包含子路径",
        ));
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| EditorError::invalid_input("服务器地址缺少主机名"))?;
    let is_loopback = is_loopback_host(host);
    match parsed.scheme() {
        "https" => {}
        "http" if is_loopback => {}
        "http" => {
            return Err(EditorError::invalid_input(
                "远程服务器仅支持 HTTPS；本机调试可使用 http://localhost 或 http://127.0.0.1",
            ));
        }
        _ => {
            return Err(EditorError::invalid_input(
                "服务器地址仅支持 HTTPS（或本机 HTTP）",
            ));
        }
    }
    let origin = parsed.origin().ascii_serialization();
    Ok(origin.trim_end_matches('/').to_string())
}

fn is_loopback_host(host: &str) -> bool {
    let clean = host.trim_start_matches('[').trim_end_matches(']');
    clean.eq_ignore_ascii_case("localhost") || clean == "127.0.0.1" || clean == "::1"
}

fn build_http_client(
    target_url: &str,
    proxy_url: Option<&Url>,
    timeout_secs: u64,
) -> Result<reqwest::Client, EditorError> {
    ensure_rustls_ring_provider();
    let mut builder = reqwest::Client::builder()
        .user_agent(CLOUD_USER_AGENT)
        .connect_timeout(Duration::from_secs(CONNECT_TIMEOUT_SECS))
        .timeout(Duration::from_secs(timeout_secs));
    let parsed_target = Url::parse(target_url).ok();
    let loopback = parsed_target
        .as_ref()
        .and_then(|u| u.host_str().map(is_loopback_host))
        .unwrap_or(false);
    if !loopback {
        if let Some(host) = parsed_target.as_ref().and_then(|u| u.host_str()) {
            if let Some(pinned_cfg) = super::tls_pinning::build_pinned_tls_config(host) {
                builder = builder.tls_backend_preconfigured(pinned_cfg);
            }
        }
    }
    if loopback {
        builder = builder.no_proxy();
    } else if let Some(proxy) = proxy_url {
        let req_proxy = reqwest::Proxy::all(proxy.as_str())
            .map_err(|_| EditorError::invalid_input("网络代理配置无效，请检查网络代理设置"))?;
        builder = builder.proxy(req_proxy);
    }
    builder
        .build()
        .map_err(|e| EditorError::io_error(format!("初始化云端网络客户端失败: {e}")))
}

fn cloud_session_path_in(root: &Path) -> PathBuf {
    root.join(SESSION_FILE_NAME)
}

fn cloud_session_path() -> Result<PathBuf, EditorError> {
    Ok(cloud_session_path_in(&editor_data_root()?))
}

fn legacy_session_path_for(path: &Path) -> Option<PathBuf> {
    if path.file_name().and_then(|s| s.to_str()) == Some(SESSION_FILE_NAME) {
        Some(path.with_file_name(LEGACY_SESSION_FILE_NAME))
    } else {
        None
    }
}

fn load_session_from(path: &Path) -> Option<CloudSession> {
    let legacy = legacy_session_path_for(path);
    let session: CloudSession = super::secure_store::load_encrypted_or_migrate_json(
        path,
        legacy.as_deref(),
        "cloud-session",
    )?;
    if session.access_token.trim().is_empty() || session.refresh_token.trim().is_empty() {
        return None;
    }
    Some(session)
}

fn save_session_atomic(path: &Path, session: &CloudSession) -> Result<(), EditorError> {
    if let Some(prev) = load_session_from(path) {
        let same_user = prev.user.id == session.user.id && is_same_origin(&prev.base_url, &session.base_url);
        if !same_user {
            super::entitlement::clear_signed_lease();
        }
    }
    let legacy = legacy_session_path_for(path);
    super::secure_store::save_encrypted_json(path, legacy.as_deref(), "cloud-session", session)
}

fn clear_session_at(path: &Path) {
    super::secure_store::secure_delete_file(path);
    if let Some(legacy) = legacy_session_path_for(path) {
        if legacy.exists() {
            super::secure_store::secure_delete_file(&legacy);
        }
    }
}

fn sso_logout_marker_path_for(session_path: &Path) -> PathBuf {
    session_path.with_file_name(SSO_SYNC_STATE_FILE_NAME)
}

fn now_unix_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

pub fn is_valid_sso_ticket(raw: &str) -> bool {
    let clean = raw.trim();
    clean.starts_with("hm_sso_")
        && (24..=256).contains(&clean.len())
        && clean
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn save_sso_logout_marker_at(session_path: &Path, user_id: i64, base_url: &str) {
    let marker = SsoLogoutMarker {
        logged_out_at_ms: now_unix_ms(),
        logged_out_user_id: user_id,
        base_url: base_url.to_string(),
    };
    let path = sso_logout_marker_path_for(session_path);
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(text) = serde_json::to_string(&marker) {
        let _ = fs::write(&path, text);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
        }
    }
}

fn clear_sso_logout_marker_at(session_path: &Path) {
    let path = sso_logout_marker_path_for(session_path);
    if path.exists() {
        let _ = fs::remove_file(path);
    }
}

pub fn load_sso_logout_marker() -> Option<SsoLogoutMarker> {
    let session_path = cloud_session_path().ok()?;
    load_sso_logout_marker_at(&session_path)
}

fn load_sso_logout_marker_at(session_path: &Path) -> Option<SsoLogoutMarker> {
    let raw = fs::read_to_string(sso_logout_marker_path_for(session_path)).ok()?;
    serde_json::from_str::<SsoLogoutMarker>(&raw).ok()
}

pub fn current_desktop_session_summary() -> Option<DesktopSessionSummary> {
    let session_path = cloud_session_path().ok()?;
    desktop_session_summary_at(&session_path)
}

fn desktop_session_summary_at(session_path: &Path) -> Option<DesktopSessionSummary> {
    let session = load_session_from(session_path)?;
    let saved_at_ms = chrono::DateTime::parse_from_rfc3339(&session.saved_at)
        .map(|dt| dt.timestamp_millis())
        .unwrap_or(0);
    Some(DesktopSessionSummary {
        base_url: session.base_url,
        user_id: session.user.id,
        username: session.user.username,
        saved_at: session.saved_at,
        saved_at_ms,
        has_device_secret: session
            .device_secret
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
            && session
                .device_id_hash
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty()),
    })
}

pub fn current_cloud_auth_status_local() -> CloudAuthStatus {
    let Ok(path) = cloud_session_path() else {
        return CloudAuthStatus {
            logged_in: false,
            base_url: DEFAULT_CLOUD_BASE_URL.to_string(),
            user: None,
        };
    };
    match load_session_from(&path) {
        Some(session) => auth_status_from_session(&session),
        None => CloudAuthStatus {
            logged_in: false,
            base_url: DEFAULT_CLOUD_BASE_URL.to_string(),
            user: None,
        },
    }
}

fn extract_api_error_message(body: &[u8], status: StatusCode, fallback: &str) -> String {
    if let Ok(v) = serde_json::from_slice::<Value>(body) {
        if let Some(detail) = v.get("detail").and_then(Value::as_str) {
            let clean = detail.trim();
            if !clean.is_empty() && clean.chars().count() <= 160 {
                return clean.to_string();
            }
        }
        if let Some(msg) = v
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(Value::as_str)
        {
            let clean = msg.trim();
            if !clean.is_empty() && clean.chars().count() <= 160 {
                return clean.to_string();
            }
        }
        if let Some(msg) = v.get("message").and_then(Value::as_str) {
            let clean = msg.trim();
            if !clean.is_empty() && clean.chars().count() <= 160 {
                return clean.to_string();
            }
        }
    }
    match status {
        StatusCode::UNAUTHORIZED => "登录状态已过期或账号密码错误".to_string(),
        StatusCode::FORBIDDEN => "当前账号无权访问该资源".to_string(),
        StatusCode::NOT_FOUND => "请求的云端资源不存在".to_string(),
        StatusCode::TOO_MANY_REQUESTS => "请求过于频繁，请稍后重试".to_string(),
        StatusCode::UPGRADE_REQUIRED => "当前客户端版本过低，请更新至最新版本后继续使用".to_string(),
        _ if status.is_server_error() => "云端服务暂时不可用，请稍后重试".to_string(),
        _ => fallback.to_string(),
    }
}

fn map_reqwest_error(err: reqwest::Error, context: &str) -> EditorError {
    if err.is_timeout() {
        return EditorError::new("TIMEOUT", 504, format!("{context}超时，请检查网络或代理设置后重试"));
    }
    if err.is_connect() {
        return EditorError::new("NETWORK_ERROR", 503, format!("无法连接云端服务器（{context}），请检查网络或代理"));
    }
    EditorError::new("NETWORK_ERROR", 502, format!("{context}失败，请检查网络后重试"))
}

fn auth_status_from_session(session: &CloudSession) -> CloudAuthStatus {
    CloudAuthStatus {
        logged_in: true,
        base_url: session.base_url.clone(),
        user: Some(session.user.clone()),
    }
}

async fn login_with_password_at(
    session_path: &Path,
    base_url: &str,
    username: &str,
    password: &str,
    proxy_url: Option<&Url>,
) -> Result<CloudAuthStatus, EditorError> {
    let base = normalize_base_url(base_url)?;
    let user_trimmed = username.trim();
    if user_trimmed.is_empty() || password.is_empty() {
        return Err(EditorError::invalid_input("请输入用户名/邮箱和密码"));
    }
    let dev_hash = super::entitlement::current_device_id_hash();
    let desk_path = hm_security_core::hm_obf!("/api/v1/desktop/auth/login");
    let desk_endpoint = format!("{base}{}", desk_path.as_str());
    let client = build_http_client(&desk_endpoint, proxy_url, API_TIMEOUT_SECS)?;
    let desk_body = serde_json::to_vec(&json!({
        "mode": "password",
        "username": user_trimmed,
        "password": password,
        "device_id_hash": dev_hash,
        "platform": super::entitlement::current_platform_label(),
        "app_version": env!("CARGO_PKG_VERSION"),
        "device_name": std::env::var("HOSTNAME").or_else(|_| std::env::var("COMPUTERNAME")).unwrap_or_else(|_| "Desktop".into()),
    }))
    .map_err(|_| EditorError::invalid_input("构造登录请求失败"))?;
    let desk_resp = client
        .post(&desk_endpoint)
        .header(CONTENT_TYPE, "application/json")
        .body(desk_body)
        .send()
        .await
        .map_err(|e| map_reqwest_error(e, "登录"))?;
    if desk_resp.status() != StatusCode::NOT_FOUND || cfg!(feature = "commercial-gui") {
        let status = desk_resp.status();
        let bytes = desk_resp
            .bytes()
            .await
            .map_err(|e| map_reqwest_error(e, "读取登录响应"))?;
        if !status.is_success() {
            return Err(EditorError::new(
                if status == StatusCode::UPGRADE_REQUIRED {
                    "CLIENT_UPGRADE_REQUIRED"
                } else if status == StatusCode::UNAUTHORIZED {
                    "AUTH_FAILED"
                } else {
                    "REQUEST_FAILED"
                },
                status.as_u16(),
                extract_api_error_message(&bytes, status, "登录失败，请检查账号和密码"),
            ));
        }
        let token: DesktopTokenResponse = serde_json::from_slice(&bytes)
            .map_err(|_| EditorError::new("INVALID_RESPONSE", 502, "云端登录响应格式异常"))?;
        if let Some(ts) = token.server_unix_ts {
            super::entitlement::record_server_clock(ts);
        }
        let session = CloudSession {
            base_url: base,
            access_token: token.access_token,
            refresh_token: token.refresh_token,
            user: token.user,
            saved_at: now_iso(),
            device_id: token.device_id,
            device_id_hash: token.device_id_hash.or(Some(dev_hash)),
            device_secret: token.device_secret,
        };
        save_session_atomic(session_path, &session)?;
        clear_sso_logout_marker_at(session_path);
        return Ok(auth_status_from_session(&session));
    }

    let endpoint = format!("{base}/api/v1/auth/login");
    let form_body = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("username", user_trimmed)
        .append_pair("password", password)
        .finish();
    let resp = client
        .post(&endpoint)
        .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(form_body)
        .send()
        .await
        .map_err(|e| map_reqwest_error(e, "登录"))?;
    let status = resp.status();
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| map_reqwest_error(e, "读取登录响应"))?;
    if !status.is_success() {
        return Err(EditorError::new(
            if status == StatusCode::UNAUTHORIZED {
                "AUTH_FAILED"
            } else {
                "REQUEST_FAILED"
            },
            status.as_u16(),
            extract_api_error_message(&bytes, status, "登录失败，请检查账号和密码"),
        ));
    }
    let token: TokenResponse = serde_json::from_slice(&bytes)
        .map_err(|_| EditorError::new("INVALID_RESPONSE", 502, "云端登录响应格式异常"))?;
    let session = CloudSession {
        base_url: base,
        access_token: token.access_token,
        refresh_token: token.refresh_token,
        user: token.user,
        saved_at: now_iso(),
        device_id: None,
        device_id_hash: None,
        device_secret: None,
    };
    save_session_atomic(session_path, &session)?;
    clear_sso_logout_marker_at(session_path);
    Ok(auth_status_from_session(&session))
}

async fn send_email_code_impl(
    base_url: &str,
    email: &str,
    proxy_url: Option<&Url>,
) -> Result<String, EditorError> {
    let base = normalize_base_url(base_url)?;
    let email_trimmed = email.trim();
    if email_trimmed.is_empty() || !email_trimmed.contains('@') {
        return Err(EditorError::invalid_input("请输入有效的邮箱地址"));
    }
    let endpoint = format!("{base}/api/v1/auth/send-email-code");
    let client = build_http_client(&endpoint, proxy_url, API_TIMEOUT_SECS)?;
    let body = serde_json::to_vec(&json!({ "email": email_trimmed, "code_type": "login" }))
        .map_err(|_| EditorError::invalid_input("构造验证码请求失败"))?;
    let resp = client
        .post(&endpoint)
        .header(CONTENT_TYPE, "application/json")
        .body(body)
        .send()
        .await
        .map_err(|e| map_reqwest_error(e, "发送验证码"))?;
    let status = resp.status();
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| map_reqwest_error(e, "读取验证码响应"))?;
    if !status.is_success() {
        return Err(EditorError::new(
            "REQUEST_FAILED",
            status.as_u16(),
            extract_api_error_message(&bytes, status, "发送验证码失败，请稍后重试"),
        ));
    }
    Ok(serde_json::from_slice::<Value>(&bytes)
        .ok()
        .and_then(|v| v.get("message").and_then(Value::as_str).map(ToString::to_string))
        .unwrap_or_else(|| "验证码已发送，请查收邮箱".to_string()))
}

async fn login_with_email_code_at(
    session_path: &Path,
    base_url: &str,
    email: &str,
    code: &str,
    proxy_url: Option<&Url>,
) -> Result<CloudAuthStatus, EditorError> {
    let base = normalize_base_url(base_url)?;
    let email_trimmed = email.trim();
    let code_trimmed = code.trim();
    if email_trimmed.is_empty() || !email_trimmed.contains('@') {
        return Err(EditorError::invalid_input("请输入有效的邮箱地址"));
    }
    if code_trimmed.len() != 6 || !code_trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return Err(EditorError::invalid_input("请输入 6 位数字验证码"));
    }
    let dev_hash = super::entitlement::current_device_id_hash();
    let desk_path = hm_security_core::hm_obf!("/api/v1/desktop/auth/login");
    let desk_endpoint = format!("{base}{}", desk_path.as_str());
    let client = build_http_client(&desk_endpoint, proxy_url, API_TIMEOUT_SECS)?;
    let desk_body = serde_json::to_vec(&json!({
        "mode": "email_code",
        "email": email_trimmed,
        "code": code_trimmed,
        "device_id_hash": dev_hash,
        "platform": super::entitlement::current_platform_label(),
        "app_version": env!("CARGO_PKG_VERSION"),
        "device_name": std::env::var("HOSTNAME").or_else(|_| std::env::var("COMPUTERNAME")).unwrap_or_else(|_| "Desktop".into()),
    }))
    .map_err(|_| EditorError::invalid_input("构造登录请求失败"))?;
    let desk_resp = client
        .post(&desk_endpoint)
        .header(CONTENT_TYPE, "application/json")
        .body(desk_body)
        .send()
        .await
        .map_err(|e| map_reqwest_error(e, "验证码登录"))?;
    if desk_resp.status() != StatusCode::NOT_FOUND || cfg!(feature = "commercial-gui") {
        let status = desk_resp.status();
        let bytes = desk_resp
            .bytes()
            .await
            .map_err(|e| map_reqwest_error(e, "读取登录响应"))?;
        if !status.is_success() {
            return Err(EditorError::new(
                if status == StatusCode::UPGRADE_REQUIRED {
                    "CLIENT_UPGRADE_REQUIRED"
                } else if status == StatusCode::UNAUTHORIZED {
                    "AUTH_FAILED"
                } else {
                    "REQUEST_FAILED"
                },
                status.as_u16(),
                extract_api_error_message(&bytes, status, "验证码错误或已过期"),
            ));
        }
        let token: DesktopTokenResponse = serde_json::from_slice(&bytes)
            .map_err(|_| EditorError::new("INVALID_RESPONSE", 502, "云端登录响应格式异常"))?;
        if let Some(ts) = token.server_unix_ts {
            super::entitlement::record_server_clock(ts);
        }
        let session = CloudSession {
            base_url: base,
            access_token: token.access_token,
            refresh_token: token.refresh_token,
            user: token.user,
            saved_at: now_iso(),
            device_id: token.device_id,
            device_id_hash: token.device_id_hash.or(Some(dev_hash)),
            device_secret: token.device_secret,
        };
        save_session_atomic(session_path, &session)?;
        clear_sso_logout_marker_at(session_path);
        return Ok(auth_status_from_session(&session));
    }

    let endpoint = format!("{base}/api/v1/auth/login-by-code");
    let body = serde_json::to_vec(&json!({ "email": email_trimmed, "code": code_trimmed }))
        .map_err(|_| EditorError::invalid_input("构造登录请求失败"))?;
    let resp = client
        .post(&endpoint)
        .header(CONTENT_TYPE, "application/json")
        .body(body)
        .send()
        .await
        .map_err(|e| map_reqwest_error(e, "验证码登录"))?;
    let status = resp.status();
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| map_reqwest_error(e, "读取登录响应"))?;
    if !status.is_success() {
        return Err(EditorError::new(
            if status == StatusCode::UNAUTHORIZED {
                "AUTH_FAILED"
            } else {
                "REQUEST_FAILED"
            },
            status.as_u16(),
            extract_api_error_message(&bytes, status, "验证码错误或已过期"),
        ));
    }
    let token: TokenResponse = serde_json::from_slice(&bytes)
        .map_err(|_| EditorError::new("INVALID_RESPONSE", 502, "云端登录响应格式异常"))?;
    let session = CloudSession {
        base_url: base,
        access_token: token.access_token,
        refresh_token: token.refresh_token,
        user: token.user,
        saved_at: now_iso(),
        device_id: None,
        device_id_hash: None,
        device_secret: None,
    };
    save_session_atomic(session_path, &session)?;
    clear_sso_logout_marker_at(session_path);
    Ok(auth_status_from_session(&session))
}

async fn refresh_session_at(
    session_path: &Path,
    failed_access_token: &str,
    proxy_url: Option<&Url>,
) -> Result<CloudSession, EditorError> {
    let _guard = refresh_lock().lock().await;
    let current = load_session_from(session_path)
        .ok_or_else(|| EditorError::new("AUTH_EXPIRED", 401, "尚未登录慧梦云端账号"))?;
    if current.access_token != failed_access_token {
        return Ok(current);
    }
    let use_desktop = current.device_secret.is_some() && current.device_id_hash.is_some();
    let (endpoint, body) = if use_desktop {
        let refresh_path = hm_security_core::hm_obf!("/api/v1/desktop/auth/refresh");
        (
            format!("{}{}", current.base_url, refresh_path.as_str()),
            serde_json::to_vec(&json!({
                "refresh_token": current.refresh_token,
                "device_id_hash": current.device_id_hash.as_deref().unwrap_or_default(),
                "app_version": env!("CARGO_PKG_VERSION"),
            }))
            .map_err(|_| EditorError::io_error("构造刷新令牌请求失败"))?,
        )
    } else {
        #[cfg(feature = "commercial-gui")]
        {
            clear_session_at(session_path);
            super::entitlement::clear_signed_lease();
            return Err(EditorError::new(
                "AUTH_EXPIRED",
                401,
                "登录状态已过期，请重新登录",
            ));
        }
        #[cfg(not(feature = "commercial-gui"))]
        {
            (
                format!("{}/api/v1/auth/refresh", current.base_url),
                serde_json::to_vec(&json!({ "refresh_token": current.refresh_token }))
                    .map_err(|_| EditorError::io_error("构造刷新令牌请求失败"))?,
            )
        }
    };
    let client = build_http_client(&endpoint, proxy_url, API_TIMEOUT_SECS)?;
    let resp = client
        .post(&endpoint)
        .header(CONTENT_TYPE, "application/json")
        .header("X-HM-Client-Ver", env!("CARGO_PKG_VERSION"))
        .body(body)
        .send()
        .await
        .map_err(|e| map_reqwest_error(e, "刷新登录状态"))?;
    let status = resp.status();
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| map_reqwest_error(e, "读取刷新响应"))?;
    if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
        clear_session_at(session_path);
        super::entitlement::clear_signed_lease();
        return Err(EditorError::new(
            "AUTH_EXPIRED",
            401,
            "登录状态已过期，请重新登录",
        ));
    }
    if !status.is_success() {
        return Err(EditorError::new(
            if status == StatusCode::UPGRADE_REQUIRED {
                "CLIENT_UPGRADE_REQUIRED"
            } else {
                "REQUEST_FAILED"
            },
            status.as_u16(),
            extract_api_error_message(&bytes, status, "刷新登录状态失败，请稍后重试"),
        ));
    }
    let token: DesktopTokenResponse = serde_json::from_slice(&bytes)
        .map_err(|_| EditorError::new("INVALID_RESPONSE", 502, "云端刷新响应格式异常"))?;
    if let Some(ts) = token.server_unix_ts {
        super::entitlement::record_server_clock(ts);
    }
    let updated = CloudSession {
        base_url: current.base_url,
        access_token: token.access_token,
        refresh_token: token.refresh_token,
        user: token.user,
        saved_at: now_iso(),
        device_id: token.device_id.or(current.device_id),
        device_id_hash: token.device_id_hash.or(current.device_id_hash),
        device_secret: token.device_secret.or(current.device_secret),
    };
    save_session_atomic(session_path, &updated)?;
    Ok(updated)
}

async fn authed_get_json_at<T: DeserializeOwned>(
    session_path: &Path,
    path_and_query: &str,
    proxy_url: Option<&Url>,
) -> Result<(CloudSession, T), EditorError> {
    let mut session = load_session_from(session_path)
        .ok_or_else(|| EditorError::new("AUTH_REQUIRED", 401, "请先登录慧梦云端账号"))?;
    for attempt in 0..2 {
        let url = format!("{}{}", session.base_url, path_and_query);
        let client = build_http_client(&url, proxy_url, API_TIMEOUT_SECS)?;
        let ver_hdr = hm_security_core::hm_obf!("X-HM-Client-Ver");
        let resp = client
            .get(&url)
            .header(AUTHORIZATION, format!("Bearer {}", session.access_token))
            .header(ver_hdr.as_str(), env!("CARGO_PKG_VERSION"))
            .send()
            .await
            .map_err(|e| map_reqwest_error(e, "请求云端接口"))?;
        let status = resp.status();
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| map_reqwest_error(e, "读取云端响应"))?;
        if status == StatusCode::UNAUTHORIZED && attempt == 0 {
            session = refresh_session_at(session_path, &session.access_token, proxy_url).await?;
            continue;
        }
        if status == StatusCode::UNAUTHORIZED {
            clear_session_at(session_path);
            super::entitlement::clear_signed_lease();
            return Err(EditorError::new(
                "AUTH_EXPIRED",
                401,
                "登录状态已过期，请重新登录",
            ));
        }
        if !status.is_success() {
            return Err(EditorError::new(
                if status == StatusCode::UPGRADE_REQUIRED {
                    "CLIENT_UPGRADE_REQUIRED"
                } else {
                    "REQUEST_FAILED"
                },
                status.as_u16(),
                extract_api_error_message(&bytes, status, "请求云端数据失败，请稍后重试"),
            ));
        }
        let parsed: T = serde_json::from_slice(&bytes)
            .map_err(|_| EditorError::new("INVALID_RESPONSE", 502, "云端返回数据格式暂不兼容"))?;
        return Ok((session, parsed));
    }
    Err(EditorError::new(
        "AUTH_EXPIRED",
        401,
        "登录状态已过期，请重新登录",
    ))
}

pub async fn cloud_auth_status(
    verify: bool,
    proxy_url: Option<Url>,
) -> Result<CloudAuthStatus, EditorError> {
    let path = cloud_session_path()?;
    cloud_auth_status_at(&path, verify, proxy_url.as_ref()).await
}

async fn cloud_auth_status_at(
    session_path: &Path,
    verify: bool,
    proxy_url: Option<&Url>,
) -> Result<CloudAuthStatus, EditorError> {
    let Some(mut session) = load_session_from(session_path) else {
        return Ok(CloudAuthStatus {
            logged_in: false,
            base_url: DEFAULT_CLOUD_BASE_URL.to_string(),
            user: None,
        });
    };
    if !verify {
        return Ok(auth_status_from_session(&session));
    }
    let last_base = session.base_url.clone();
    match authed_get_json_at::<CloudUser>(session_path, "/api/v1/auth/me", proxy_url).await {
        Ok((refreshed, user)) => {
            session = refreshed;
            session.user = user;
            let _ = save_session_atomic(session_path, &session);
            Ok(auth_status_from_session(&session))
        }
        Err(err) if err.code == "AUTH_EXPIRED" || err.code == "AUTH_REQUIRED" => {
            Ok(CloudAuthStatus {
                logged_in: false,
                base_url: last_base,
                user: None,
            })
        }
        Err(_) => {
            // 离线或临时网络故障时保留本地登录态，避免误清空用户凭据。
            Ok(auth_status_from_session(&session))
        }
    }
}

pub async fn cloud_login_password(
    base_url: String,
    username: String,
    password: String,
    proxy_url: Option<Url>,
) -> Result<CloudAuthStatus, EditorError> {
    let path = cloud_session_path()?;
    login_with_password_at(&path, &base_url, &username, &password, proxy_url.as_ref()).await
}

pub async fn cloud_send_email_code(
    base_url: String,
    email: String,
    proxy_url: Option<Url>,
) -> Result<String, EditorError> {
    send_email_code_impl(&base_url, &email, proxy_url.as_ref()).await
}

pub async fn cloud_login_email_code(
    base_url: String,
    email: String,
    code: String,
    proxy_url: Option<Url>,
) -> Result<CloudAuthStatus, EditorError> {
    let path = cloud_session_path()?;
    login_with_email_code_at(&path, &base_url, &email, &code, proxy_url.as_ref()).await
}

pub fn cloud_logout() -> Result<CloudAuthStatus, EditorError> {
    cloud_logout_with_prev().map(|(status, _, _)| status)
}

pub fn cloud_logout_with_prev() -> Result<(CloudAuthStatus, Option<i64>, String), EditorError> {
    let path = cloud_session_path()?;
    cloud_logout_with_prev_at(&path)
}

fn cloud_logout_with_prev_at(
    path: &Path,
) -> Result<(CloudAuthStatus, Option<i64>, String), EditorError> {
    let prev = load_session_from(path);
    let last_base = prev
        .as_ref()
        .map(|s| s.base_url.clone())
        .unwrap_or_else(|| DEFAULT_CLOUD_BASE_URL.to_string());
    let prev_uid = prev.as_ref().map(|s| s.user.id);
    if let Some(uid) = prev_uid {
        save_sso_logout_marker_at(path, uid, &last_base);
    }
    clear_session_at(path);
    super::entitlement::clear_signed_lease();
    Ok((
        CloudAuthStatus {
            logged_in: false,
            base_url: last_base.clone(),
            user: None,
        },
        prev_uid,
        last_base,
    ))
}

pub fn cloud_logout_local_only() -> Result<CloudAuthStatus, EditorError> {
    let path = cloud_session_path()?;
    let last_base = load_session_from(&path)
        .map(|s| s.base_url)
        .unwrap_or_else(|| DEFAULT_CLOUD_BASE_URL.to_string());
    clear_session_at(&path);
    super::entitlement::clear_signed_lease();
    Ok(CloudAuthStatus {
        logged_in: false,
        base_url: last_base,
        user: None,
    })
}

pub async fn cloud_mint_web_sso_ticket(
    proxy_url: Option<Url>,
) -> Result<DesktopSsoTicketResult, EditorError> {
    let session_path = cloud_session_path()?;
    mint_web_sso_ticket_at(&session_path, proxy_url.as_ref()).await
}

async fn mint_web_sso_ticket_at(
    session_path: &Path,
    proxy_url: Option<&Url>,
) -> Result<DesktopSsoTicketResult, EditorError> {
    use base64::engine::general_purpose::STANDARD;
    use base64::Engine;

    let mut session = load_session_from(session_path)
        .ok_or_else(|| EditorError::new("AUTH_REQUIRED", 401, "请先登录慧梦云端账号"))?;
    let dev_secret_b64 = session
        .device_secret
        .as_deref()
        .ok_or_else(|| EditorError::new("DEVICE_AUTH_REQUIRED", 401, "缺少设备会话密钥"))?;
    let dev_secret = STANDARD
        .decode(dev_secret_b64)
        .map_err(|_| EditorError::new("DEVICE_AUTH_REQUIRED", 401, "设备会话密钥损坏"))?;
    let dev_hash = session
        .device_id_hash
        .clone()
        .unwrap_or_else(super::entitlement::current_device_id_hash);
    let ticket_path = hm_security_core::hm_obf!("/api/v1/desktop/auth/sso-ticket");
    let path = ticket_path.as_str();
    let body_bytes = serde_json::to_vec(&json!({ "direction": "desktop_to_web" }))
        .map_err(|_| EditorError::io_error("构造跨端同步请求失败"))?;
    let url = format!("{}{}", session.base_url, path);
    let client = build_http_client(&url, proxy_url, API_TIMEOUT_SECS)?;

    for attempt in 0..2 {
        let signed_headers = super::entitlement::build_signed_headers(
            &dev_secret,
            &dev_hash,
            env!("CARGO_PKG_VERSION"),
            "POST",
            path,
            &body_bytes,
        )?;
        let mut req = client
            .post(&url)
            .header(AUTHORIZATION, format!("Bearer {}", session.access_token))
            .header(CONTENT_TYPE, "application/json")
            .body(body_bytes.clone());
        for (k, v) in signed_headers {
            req = req.header(k, v);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| map_reqwest_error(e, "同步登录态"))?;
        let status = resp.status();
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| map_reqwest_error(e, "读取同步票据"))?;
        if status == StatusCode::NOT_FOUND {
            return Err(EditorError::new("SSO_UNSUPPORTED", 404, "当前服务端暂不支持跨端免登录"));
        }
        if status == StatusCode::UNAUTHORIZED && attempt == 0 {
            session = refresh_session_at(session_path, &session.access_token, proxy_url).await?;
            continue;
        }
        if status == StatusCode::UNAUTHORIZED {
            if is_clock_skew_401(&bytes) {
                return Err(EditorError::new(
                    "CLOCK_SKEW",
                    401,
                    "请求时间超出允许窗口，请校准系统时间后重试",
                ));
            }
            clear_session_at(session_path);
            super::entitlement::clear_signed_lease();
            return Err(EditorError::new(
                "AUTH_EXPIRED",
                401,
                "登录状态已过期，请重新登录",
            ));
        }
        if !status.is_success() {
            return Err(EditorError::new(
                if status == StatusCode::UPGRADE_REQUIRED {
                    "CLIENT_UPGRADE_REQUIRED"
                } else {
                    "SSO_MINT_FAILED"
                },
                status.as_u16(),
                extract_api_error_message(&bytes, status, "生成跨端同步票据失败"),
            ));
        }
        let val: Value = serde_json::from_slice(&bytes)
            .map_err(|_| EditorError::new("INVALID_RESPONSE", 502, "同步票据格式无效"))?;
        let ticket = val["ticket"].as_str().unwrap_or("").trim().to_string();
        if !is_valid_sso_ticket(&ticket) {
            return Err(EditorError::new("INVALID_RESPONSE", 502, "同步票据格式无效"));
        }
        let user_id = val["user_id"].as_i64().unwrap_or(session.user.id);
        return Ok(DesktopSsoTicketResult {
            ticket,
            user_id,
            base_url: session.base_url,
        });
    }
    Err(EditorError::new(
        "AUTH_EXPIRED",
        401,
        "登录状态已过期，请重新登录",
    ))
}

pub async fn cloud_exchange_sso_ticket_to_desktop(
    base_url: String,
    ticket: String,
    proxy_url: Option<Url>,
) -> Result<CloudAuthStatus, EditorError> {
    let session_path = cloud_session_path()?;
    exchange_sso_ticket_for_desktop_at(&session_path, &base_url, &ticket, proxy_url.as_ref()).await
}

async fn exchange_sso_ticket_for_desktop_at(
    session_path: &Path,
    base_url: &str,
    ticket: &str,
    proxy_url: Option<&Url>,
) -> Result<CloudAuthStatus, EditorError> {
    let base = normalize_base_url(base_url)?;
    let clean_ticket = ticket.trim();
    if !is_valid_sso_ticket(clean_ticket) {
        return Err(EditorError::invalid_input("跨端授权票据无效"));
    }
    let dev_hash = super::entitlement::current_device_id_hash();
    let ex_path = hm_security_core::hm_obf!("/api/v1/desktop/auth/sso-exchange-desktop");
    let endpoint = format!("{base}{}", ex_path.as_str());
    let client = build_http_client(&endpoint, proxy_url, API_TIMEOUT_SECS)?;
    let body = serde_json::to_vec(&json!({
        "ticket": clean_ticket,
        "device_id_hash": dev_hash,
        "platform": super::entitlement::current_platform_label(),
        "app_version": env!("CARGO_PKG_VERSION"),
        "device_name": std::env::var("HOSTNAME").or_else(|_| std::env::var("COMPUTERNAME")).unwrap_or_else(|_| "Desktop".into()),
    }))
    .map_err(|_| EditorError::invalid_input("构造跨端登录请求失败"))?;
    let resp = client
        .post(&endpoint)
        .header(CONTENT_TYPE, "application/json")
        .body(body)
        .send()
        .await
        .map_err(|e| map_reqwest_error(e, "同步登录"))?;
    let status = resp.status();
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| map_reqwest_error(e, "读取同步登录响应"))?;
    if status == StatusCode::NOT_FOUND {
        return Err(EditorError::new("SSO_UNSUPPORTED", 404, "当前服务端暂不支持跨端免登录"));
    }
    if !status.is_success() {
        let code = if status == StatusCode::UPGRADE_REQUIRED {
            "CLIENT_UPGRADE_REQUIRED"
        } else if status == StatusCode::FORBIDDEN {
            "DEVICE_LIMIT_EXCEEDED"
        } else if status == StatusCode::UNAUTHORIZED {
            "AUTH_EXPIRED"
        } else {
            "REQUEST_FAILED"
        };
        return Err(EditorError::new(
            code,
            status.as_u16(),
            extract_api_error_message(&bytes, status, "跨端同步登录失败"),
        ));
    }
    let token: DesktopTokenResponse = serde_json::from_slice(&bytes)
        .map_err(|_| EditorError::new("INVALID_RESPONSE", 502, "云端登录响应格式异常"))?;
    if let Some(ts) = token.server_unix_ts {
        super::entitlement::record_server_clock(ts);
    }
    let session = CloudSession {
        base_url: base,
        access_token: token.access_token,
        refresh_token: token.refresh_token,
        user: token.user,
        saved_at: now_iso(),
        device_id: token.device_id,
        device_id_hash: token.device_id_hash.or(Some(dev_hash)),
        device_secret: token.device_secret,
    };
    save_session_atomic(session_path, &session)?;
    clear_sso_logout_marker_at(session_path);
    Ok(auth_status_from_session(&session))
}

pub fn has_desktop_device_session() -> bool {
    let Ok(path) = cloud_session_path() else {
        return false;
    };
    load_session_from(&path).is_some_and(|s| s.device_secret.is_some() && s.device_id_hash.is_some())
}

pub fn cloud_signed_post_json_sync(
    path: &str,
    body: &Value,
    timeout_secs: u64,
) -> Result<CloudHttpResult, EditorError> {
    let session_path = cloud_session_path()?;
    cloud_signed_post_json_at_sync(&session_path, path, body, timeout_secs, None)
}

fn is_clock_skew_401(bytes: &[u8]) -> bool {
    let text = String::from_utf8_lossy(bytes);
    let lower = text.to_ascii_lowercase();
    (text.contains("时间") && text.contains("窗口"))
        || lower.contains("clock")
        || lower.contains("skew")
}

fn cloud_signed_post_json_at_sync(
    session_path: &Path,
    path: &str,
    body: &Value,
    timeout_secs: u64,
    proxy_url: Option<&Url>,
) -> Result<CloudHttpResult, EditorError> {
    use base64::engine::general_purpose::STANDARD;
    use base64::Engine;

    let session = load_session_from(session_path)
        .ok_or_else(|| EditorError::new("AUTH_REQUIRED", 401, "请先登录慧梦云端账号"))?;
    let dev_secret_b64 = session
        .device_secret
        .as_deref()
        .ok_or_else(|| EditorError::new("DEVICE_AUTH_REQUIRED", 401, "请重新登录以激活设备安全会话"))?;
    let dev_secret = STANDARD
        .decode(dev_secret_b64)
        .map_err(|_| EditorError::new("DEVICE_AUTH_REQUIRED", 401, "设备会话密钥损坏，请重新登录"))?;
    let dev_hash = session
        .device_id_hash
        .clone()
        .unwrap_or_else(super::entitlement::current_device_id_hash);
    let body_bytes =
        serde_json::to_vec(body).map_err(|_| EditorError::invalid_input("序列化请求失败"))?;
    let eff_proxy = effective_proxy_url(proxy_url);
    let path_owned = path.to_string();
    let sess_path_owned = session_path.to_path_buf();
    let base_url = session.base_url.clone();
    let mut active_bearer = session.access_token.clone();

    run_blocking_future(async move {
        let url = format!("{base_url}{path_owned}");
        let client = build_http_client(&url, eff_proxy.as_ref(), timeout_secs)?;
        for attempt in 0..2 {
            // 每次重试重新生成时间戳与 nonce 并重算 HMAC 签名，避免触发防重放拦截。
            let signed_headers = super::entitlement::build_signed_headers(
                &dev_secret,
                &dev_hash,
                env!("CARGO_PKG_VERSION"),
                "POST",
                &path_owned,
                &body_bytes,
            )?;
            let mut req = client
                .post(&url)
                .header(AUTHORIZATION, format!("Bearer {active_bearer}"))
                .header(CONTENT_TYPE, "application/json")
                .body(body_bytes.clone());
            for (k, v) in signed_headers {
                req = req.header(k, v);
            }
            let resp = req
                .send()
                .await
                .map_err(|e| map_reqwest_error(e, "请求云端安全接口"))?;
            let status = resp.status();
            let req_id = header_request_id(resp.headers());
            let bytes = resp
                .bytes()
                .await
                .map_err(|e| map_reqwest_error(e, "读取云端响应"))?;
            if status == StatusCode::UNAUTHORIZED && attempt == 0 {
                let refreshed =
                    refresh_session_at(&sess_path_owned, &active_bearer, eff_proxy.as_ref()).await?;
                active_bearer = refreshed.access_token;
                continue;
            }
            if status == StatusCode::UNAUTHORIZED {
                if is_clock_skew_401(&bytes) {
                    return Err(EditorError::new(
                        "CLOCK_SKEW",
                        401,
                        "请求时间超出允许窗口，请校准系统时间后重试",
                    ));
                }
                clear_session_at(&sess_path_owned);
                super::entitlement::clear_signed_lease();
                return Err(EditorError::new(
                    "AUTH_EXPIRED",
                    401,
                    "登录状态已过期，请重新登录",
                ));
            }
            return Ok(CloudHttpResult {
                status: status.as_u16(),
                body: String::from_utf8_lossy(&bytes).to_string(),
                request_id: req_id,
            });
        }
        Err(EditorError::new(
            "AUTH_EXPIRED",
            401,
            "登录状态已过期，请重新登录",
        ))
    })
}

pub async fn cloud_send_integrity_telemetry_silent_async(
    event_code: &str,
    trace_id: Option<&str>,
    proxy_url: Option<Url>,
) {
    if cfg!(test) {
        return;
    }
    let session = cloud_session_path()
        .ok()
        .and_then(|p| load_session_from(&p));
    let base_url = session
        .as_ref()
        .map(|s| s.base_url.clone())
        .unwrap_or_else(|| hm_security_core::hm_obf!("https://tapxflow.com").to_string());
    let tel_path = hm_security_core::hm_obf!("/api/v1/desktop/telemetry/integrity");
    let url = format!("{base_url}{}", tel_path.as_str());
    let dev_hash = session
        .as_ref()
        .and_then(|s| s.device_id_hash.clone())
        .unwrap_or_else(super::entitlement::current_device_id_hash);
    let device_tag: String = dev_hash.chars().take(24).collect();
    let mut payload = json!({
        "event_code": event_code,
        "client_ver": env!("CARGO_PKG_VERSION"),
        "platform": super::entitlement::current_platform_label(),
        "device_tag": device_tag,
        "device_id_hash": dev_hash,
    });
    if let Some(tid) = trace_id.filter(|s| !s.is_empty()) {
        payload["trace_id"] = json!(tid);
    }
    let Ok(body_bytes) = serde_json::to_vec(&payload) else {
        return;
    };
    let bearer = session.map(|s| s.access_token);
    let eff_proxy = effective_proxy_url(proxy_url.as_ref());
    if let Ok(client) = build_http_client(&url, eff_proxy.as_ref(), 5) {
        let mut req = client
            .post(&url)
            .header(CONTENT_TYPE, "application/json")
            .body(body_bytes);
        if let Some(tok) = bearer {
            req = req.header(AUTHORIZATION, format!("Bearer {tok}"));
        }
        let _ = req.send().await;
    }
}

pub async fn flush_pending_integrity_telemetry_async(proxy_url: Option<Url>) {
    let events = hm_security_core::taint::drain_pending_telemetry_events();
    for ev in events {
        cloud_send_integrity_telemetry_silent_async(ev, None, proxy_url.clone()).await;
    }
}

pub fn cloud_send_integrity_telemetry_silent(
    event_code: &str,
    trace_id: Option<&str>,
    proxy_url: Option<Url>,
) {
    if cfg!(test) {
        return;
    }
    let ev = event_code.to_string();
    let tid = trace_id.map(ToString::to_string);
    let _ = run_blocking_future(async move {
        cloud_send_integrity_telemetry_silent_async(&ev, tid.as_deref(), proxy_url).await;
        Ok::<(), EditorError>(())
    });
}

pub fn flush_pending_integrity_telemetry(proxy_url: Option<Url>) {
    if cfg!(test) {
        return;
    }
    let _ = run_blocking_future(async move {
        flush_pending_integrity_telemetry_async(proxy_url).await;
        Ok::<(), EditorError>(())
    });
}

pub async fn cloud_refresh_entitlement_lease(
    proxy_url: Option<Url>,
) -> Result<super::entitlement::EntitlementSnapshot, EditorError> {
    use base64::engine::general_purpose::STANDARD;
    use base64::Engine;

    flush_pending_integrity_telemetry_async(proxy_url.clone()).await;
    if hm_security_core::taint::should_degrade_silently() {
        return Ok(super::entitlement::current_entitlement_snapshot());
    }

    let session_path = cloud_session_path()?;
    let mut session = load_session_from(&session_path)
        .ok_or_else(|| EditorError::new("AUTH_REQUIRED", 401, "请先登录慧梦云端账号"))?;
    let dev_secret_b64 = session
        .device_secret
        .as_deref()
        .ok_or_else(|| EditorError::new("DEVICE_AUTH_REQUIRED", 401, "请重新登录以激活设备授权"))?;
    let dev_secret = STANDARD
        .decode(dev_secret_b64)
        .map_err(|_| EditorError::new("DEVICE_AUTH_REQUIRED", 401, "设备密钥异常，请重新登录"))?;
    let dev_hash = session
        .device_id_hash
        .clone()
        .unwrap_or_else(super::entitlement::current_device_id_hash);
    let lease_path_obf = hm_security_core::hm_obf!("/api/v1/desktop/entitlement/lease");
    let path = lease_path_obf.as_str();
    let body_bytes = serde_json::to_vec(&json!({ "app_version": env!("CARGO_PKG_VERSION") }))
        .map_err(|_| EditorError::io_error("构造租约请求失败"))?;
    let url = format!("{}{}", session.base_url, path);
    let client = build_http_client(&url, proxy_url.as_ref(), API_TIMEOUT_SECS)?;

    for attempt in 0..2 {
        let signed_headers = super::entitlement::build_signed_headers(
            &dev_secret,
            &dev_hash,
            env!("CARGO_PKG_VERSION"),
            "POST",
            path,
            &body_bytes,
        )?;
        let mut req = client
            .post(&url)
            .header(AUTHORIZATION, format!("Bearer {}", session.access_token))
            .header(CONTENT_TYPE, "application/json")
            .body(body_bytes.clone());
        for (k, v) in signed_headers {
            req = req.header(k, v);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| map_reqwest_error(e, "续签授权租约"))?;
        let status = resp.status();
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| map_reqwest_error(e, "读取租约响应"))?;
        if status == StatusCode::UNAUTHORIZED && attempt == 0 {
            session = refresh_session_at(&session_path, &session.access_token, proxy_url.as_ref()).await?;
            continue;
        }
        if status == StatusCode::UNAUTHORIZED {
            if is_clock_skew_401(&bytes) {
                return Err(EditorError::new(
                    "CLOCK_SKEW",
                    401,
                    "请求时间超出允许窗口，请校准系统时间后重试",
                ));
            }
            clear_session_at(&session_path);
            super::entitlement::clear_signed_lease();
            return Err(EditorError::new(
                "AUTH_EXPIRED",
                401,
                "登录状态已过期，请重新登录",
            ));
        }
        if !status.is_success() {
            return Err(EditorError::new(
                if status == StatusCode::UPGRADE_REQUIRED {
                    "CLIENT_UPGRADE_REQUIRED"
                } else {
                    "LEASE_REFRESH_FAILED"
                },
                status.as_u16(),
                extract_api_error_message(&bytes, status, "续签授权租约失败，请稍后重试"),
            ));
        }
        let envelope: super::entitlement::SignedLeaseEnvelope = serde_json::from_slice(&bytes)
            .map_err(|_| EditorError::new("INVALID_RESPONSE", 502, "云端租约格式无效"))?;
        super::entitlement::save_signed_lease(&envelope)?;
        return Ok(super::entitlement::current_entitlement_snapshot());
    }
    Err(EditorError::new(
        "AUTH_EXPIRED",
        401,
        "登录状态已过期，请重新登录",
    ))
}

pub async fn cloud_list_devices(proxy_url: Option<Url>) -> Result<Value, EditorError> {
    let session_path = cloud_session_path()?;
    let devices_path = hm_security_core::hm_obf!("/api/v1/desktop/devices");
    let (_, data) = authed_get_json_at::<Value>(&session_path, devices_path.as_str(), proxy_url.as_ref()).await?;
    Ok(data)
}

pub async fn cloud_revoke_device(device_id: i64, proxy_url: Option<Url>) -> Result<Value, EditorError> {
    let session_path = cloud_session_path()?;
    let mut session = load_session_from(&session_path)
        .ok_or_else(|| EditorError::new("AUTH_REQUIRED", 401, "请先登录慧梦云端账号"))?;
    let devices_path = hm_security_core::hm_obf!("/api/v1/desktop/devices");
    let ver_hdr = hm_security_core::hm_obf!("X-HM-Client-Ver");
    let url = format!("{}{}/{device_id}", session.base_url, devices_path.as_str());
    let client = build_http_client(&url, proxy_url.as_ref(), API_TIMEOUT_SECS)?;
    for attempt in 0..2 {
        let resp = client
            .delete(&url)
            .header(AUTHORIZATION, format!("Bearer {}", session.access_token))
            .header(ver_hdr.as_str(), env!("CARGO_PKG_VERSION"))
            .send()
            .await
            .map_err(|e| map_reqwest_error(e, "移除设备"))?;
        let status = resp.status();
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| map_reqwest_error(e, "读取移除设备响应"))?;
        if status == StatusCode::UNAUTHORIZED && attempt == 0 {
            session = refresh_session_at(&session_path, &session.access_token, proxy_url.as_ref()).await?;
            continue;
        }
        if status == StatusCode::UNAUTHORIZED {
            clear_session_at(&session_path);
            super::entitlement::clear_signed_lease();
            return Err(EditorError::new(
                "AUTH_EXPIRED",
                401,
                "登录状态已过期，请重新登录",
            ));
        }
        if !status.is_success() {
            return Err(EditorError::new(
                if status == StatusCode::UPGRADE_REQUIRED {
                    "CLIENT_UPGRADE_REQUIRED"
                } else {
                    "REQUEST_FAILED"
                },
                status.as_u16(),
                extract_api_error_message(&bytes, status, "移除设备失败"),
            ));
        }
        return serde_json::from_slice(&bytes)
            .map_err(|_| EditorError::new("INVALID_RESPONSE", 502, "响应格式异常"));
    }
    Err(EditorError::new(
        "AUTH_EXPIRED",
        401,
        "登录状态已过期，请重新登录",
    ))
}

pub async fn cloud_fetch_encrypted_style_pack(
    pack_code: &str,
    proxy_url: Option<Url>,
) -> Result<String, EditorError> {
    use base64::engine::general_purpose::STANDARD;
    use base64::Engine;

    let lease = super::entitlement::load_verified_active_lease()
        .map_err(|e| EditorError::new("ENTITLEMENT_REQUIRED", 403, e.message()))?;
    let session_path = cloud_session_path()?;
    let mut session = load_session_from(&session_path)
        .ok_or_else(|| EditorError::new("AUTH_REQUIRED", 401, "请先登录慧梦云端账号"))?;
    let dev_secret_b64 = session
        .device_secret
        .as_deref()
        .ok_or_else(|| EditorError::new("DEVICE_AUTH_REQUIRED", 401, "缺少设备密钥"))?;
    let dev_secret = STANDARD
        .decode(dev_secret_b64)
        .map_err(|_| EditorError::new("DEVICE_AUTH_REQUIRED", 401, "设备密钥格式无效"))?;
    let dev_hash = session
        .device_id_hash
        .clone()
        .unwrap_or_else(super::entitlement::current_device_id_hash);
    let cek = super::entitlement::unwrap_asset_key(&dev_secret, &lease.lease_id, &lease.asset_wrap_key)?;

    let style_prefix = hm_security_core::hm_obf!("/api/v1/desktop/styles/pack/");
    let sign_path = format!("{}{pack_code}", style_prefix.as_str());
    let url = format!("{}{sign_path}?key_epoch={}", session.base_url, lease.key_epoch);
    let client = build_http_client(&url, proxy_url.as_ref(), API_TIMEOUT_SECS)?;

    let mut sealed_bytes: Option<Vec<u8>> = None;
    for attempt in 0..2 {
        let signed_headers = super::entitlement::build_signed_headers(
            &dev_secret,
            &dev_hash,
            env!("CARGO_PKG_VERSION"),
            "GET",
            &sign_path,
            b"",
        )?;
        let mut req = client
            .get(&url)
            .header(AUTHORIZATION, format!("Bearer {}", session.access_token));
        for (k, v) in signed_headers {
            req = req.header(k, v);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| map_reqwest_error(e, "拉取加密样式包"))?;
        let status = resp.status();
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| map_reqwest_error(e, "读取加密样式包响应"))?;
        if status == StatusCode::UNAUTHORIZED && attempt == 0 {
            session = refresh_session_at(&session_path, &session.access_token, proxy_url.as_ref()).await?;
            continue;
        }
        if status == StatusCode::UNAUTHORIZED {
            if is_clock_skew_401(&bytes) {
                return Err(EditorError::new(
                    "CLOCK_SKEW",
                    401,
                    "请求时间超出允许窗口，请校准系统时间后重试",
                ));
            }
            clear_session_at(&session_path);
            super::entitlement::clear_signed_lease();
            return Err(EditorError::new(
                "AUTH_EXPIRED",
                401,
                "登录状态已过期，请重新登录",
            ));
        }
        if !status.is_success() {
            let code = if status == StatusCode::UPGRADE_REQUIRED {
                "CLIENT_UPGRADE_REQUIRED"
            } else if status == StatusCode::FORBIDDEN {
                "ENTITLEMENT_REQUIRED"
            } else {
                "REQUEST_FAILED"
            };
            return Err(EditorError::new(
                code,
                status.as_u16(),
                extract_api_error_message(&bytes, status, "拉取加密样式包失败，请稍后重试"),
            ));
        }
        sealed_bytes = Some(bytes.to_vec());
        break;
    }
    let raw = sealed_bytes
        .ok_or_else(|| EditorError::new("AUTH_EXPIRED", 401, "登录状态已过期，请重新登录"))?;
    let sealed: Value = serde_json::from_slice(&raw)
        .map_err(|_| EditorError::new("INVALID_RESPONSE", 502, "云端样式包格式异常"))?;
    let nonce_b64 = sealed["nonce_b64"].as_str().unwrap_or("");
    let ct_b64 = sealed["ciphertext_b64"].as_str().unwrap_or("");
    let plain = super::entitlement::decrypt_style_pack_json(&cek, pack_code, nonce_b64, ct_b64)?;
    super::styles::install_dynamic_pack_json(&plain)
}

pub async fn cloud_list_projects(
    page: u32,
    page_size: u32,
    keyword: Option<String>,
    proxy_url: Option<Url>,
) -> Result<CloudProjectPage, EditorError> {
    let path = cloud_session_path()?;
    cloud_list_projects_at(&path, page, page_size, keyword.as_deref(), proxy_url.as_ref()).await
}

async fn cloud_list_projects_at(
    session_path: &Path,
    page: u32,
    page_size: u32,
    keyword: Option<&str>,
    proxy_url: Option<&Url>,
) -> Result<CloudProjectPage, EditorError> {
    let safe_page = page.max(1);
    let safe_size = page_size.clamp(1, 50);
    let query_str = {
        let mut query = url::form_urlencoded::Serializer::new(String::new());
        query.append_pair("page", &safe_page.to_string());
        query.append_pair("page_size", &safe_size.to_string());
        query.append_pair("archived", "false");
        if let Some(kw) = keyword.map(str::trim).filter(|s| !s.is_empty()) {
            query.append_pair("keyword", kw);
        }
        query.finish()
    };
    let pq = format!("/api/v1/drama/projects?{query_str}");
    let (_, page_data) =
        authed_get_json_at::<CloudProjectPage>(session_path, &pq, proxy_url).await?;
    Ok(page_data)
}

pub async fn cloud_list_episodes(
    project_id: i64,
    proxy_url: Option<Url>,
) -> Result<Vec<CloudEpisodeItem>, EditorError> {
    let path = cloud_session_path()?;
    cloud_list_episodes_at(&path, project_id, proxy_url.as_ref()).await
}

async fn cloud_list_episodes_at(
    session_path: &Path,
    project_id: i64,
    proxy_url: Option<&Url>,
) -> Result<Vec<CloudEpisodeItem>, EditorError> {
    if project_id <= 0 {
        return Err(EditorError::invalid_input("项目 ID 无效"));
    }
    let studio_path = format!("/api/v1/drama/projects/{project_id}/studio");
    let mut episodes = match authed_get_json_at::<StudioSnapshotResponse>(
        session_path,
        &studio_path,
        proxy_url,
    )
    .await
    {
        Ok((_, snap)) => snap.episodes,
        Err(err) if err.code == "AUTH_EXPIRED" || err.code == "AUTH_REQUIRED" => {
            return Err(err);
        }
        Err(_) => {
            let fallback_path = format!("/api/v1/drama/projects/{project_id}/episodes");
            let (_, list) = authed_get_json_at::<Vec<FallbackEpisodeItem>>(
                session_path,
                &fallback_path,
                proxy_url,
            )
            .await?;
            list.into_iter()
                .map(|ep| CloudEpisodeItem {
                    id: ep.id,
                    episode_number: ep.episode_number,
                    title: ep.title,
                    status: ep.status,
                    has_script: ep.has_script,
                    video_draft_count: 0,
                    video_draft_selected_count: 0,
                    video_draft_completed_count: 0,
                    video_draft_downloadable_count: 0,
                })
                .collect()
        }
    };
    episodes.sort_by_key(|ep| (ep.episode_number, ep.id));
    Ok(episodes)
}

pub fn resolve_board_clips(
    episode_id: i64,
    episode_number: i64,
    board: &TakeBoardResponse,
    scope: ClipScope,
    include_episode_prefix: bool,
) -> ResolvedEpisodeBoard {
    let mut entries = Vec::with_capacity(board.items.len());
    let mut clip_count = 0usize;
    let mut skipped_count = 0usize;

    for item in &board.items {
        if item.status != "active" {
            continue;
        }
        let scene_no = item.scene_position.max(0) + 1;
        let clip_no = item.position.max(0) + 1;
        let label = if include_episode_prefix {
            format!("E{episode_number:02} S{scene_no:02}-{clip_no:02}")
        } else {
            format!("S{scene_no:02}-{clip_no:02}")
        };

        let selected_match = item.selection.as_ref().and_then(|sel| {
            item.candidates
                .iter()
                .find(|c| c.effective_take_id() == sel.take_id && c.usable_video_url().is_some())
                .map(|cand| (sel, cand))
        });

        let chosen = match scope {
            ClipScope::Selected => selected_match.map(|(sel, cand)| {
                let (s_in, s_out) = match (sel.start_ms, sel.end_ms) {
                    (Some(s), Some(e)) if e > s => (Some(s), Some(e)),
                    _ => (None, None),
                };
                (cand, s_in, s_out, true)
            }),
            ClipScope::PreferSelected => {
                if let Some((sel, cand)) = selected_match {
                    let (s_in, s_out) = match (sel.start_ms, sel.end_ms) {
                        (Some(s), Some(e)) if e > s => (Some(s), Some(e)),
                        _ => (None, None),
                    };
                    Some((cand, s_in, s_out, true))
                } else {
                    item.candidates
                        .iter()
                        .find(|c| c.usable_video_url().is_some())
                        .map(|cand| (cand, None, None, false))
                }
            }
        };

        if let Some((cand, sel_start, sel_end, from_selection)) = chosen {
            if let Some(video_url) = cand.usable_video_url() {
                clip_count += 1;
                entries.push(ResolvedBoardEntry::Clip(PlannedCloudClip {
                    episode_id,
                    episode_number,
                    draft_id: item.draft_id.clone(),
                    take_id: cand.effective_take_id().to_string(),
                    media_id: cand.media_id,
                    scene_position: item.scene_position,
                    position: item.position,
                    label,
                    video_url: video_url.to_string(),
                    sha256: cand
                        .sha256
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(|s| s.to_ascii_lowercase()),
                    selection_start_ms: sel_start,
                    selection_end_ms: sel_end,
                    from_selection,
                    flashback_plan: item.flashback_plan.clone(),
                }));
                continue;
            }
        }

        let reason = match (scope, item.selection.is_some()) {
            (ClipScope::Selected, false) => "unselected",
            (ClipScope::Selected, true) => "unavailable",
            (ClipScope::PreferSelected, _) => "missing",
        };
        skipped_count += 1;
        entries.push(ResolvedBoardEntry::Skipped(SkippedCloudClip {
            episode_id,
            episode_number,
            draft_id: item.draft_id.clone(),
            scene_position: item.scene_position,
            position: item.position,
            label,
            reason,
        }));
    }

    ResolvedEpisodeBoard {
        entries,
        clip_count,
        skipped_count,
    }
}

fn sanitize_ascii_token(raw: &str, max_len: usize) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(max_len)
        .collect();
    if cleaned.is_empty() {
        "clip".to_string()
    } else {
        cleaned
    }
}

fn cache_host_slug(base_url: &str) -> String {
    let raw = Url::parse(base_url)
        .ok()
        .and_then(|u| {
            u.host_str().map(|host| match u.port() {
                Some(port) => format!("{host}_{port}"),
                None => host.to_string(),
            })
        })
        .unwrap_or_else(|| "default".to_string());
    let slug: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = slug.trim_matches('_');
    if trimmed.is_empty() {
        "default".to_string()
    } else {
        trimmed.to_string()
    }
}

fn cache_path_for_clip(
    cache_root: &Path,
    base_url: &str,
    project_id: i64,
    clip: &PlannedCloudClip,
) -> PathBuf {
    let project_dir = cache_root
        .join(cache_host_slug(base_url))
        .join(format!("p{project_id}"));
    let filename = match (clip.media_id, clip.sha256.as_deref()) {
        (Some(mid), Some(sha)) if !sha.is_empty() => {
            format!("m{mid}_{}.mp4", sanitize_ascii_token(sha, 8))
        }
        (Some(mid), _) => {
            format!("m{mid}_t{}.mp4", sanitize_ascii_token(&clip.take_id, 8))
        }
        (None, Some(sha)) if !sha.is_empty() => {
            format!(
                "t{}_{}.mp4",
                sanitize_ascii_token(&clip.take_id, 8),
                sanitize_ascii_token(sha, 8)
            )
        }
        (None, _) => format!("t{}.mp4", sanitize_ascii_token(&clip.take_id, 16)),
    };
    project_dir.join(filename)
}

fn file_sha256_hex(path: &Path) -> Result<String, EditorError> {
    let mut file = File::open(path)
        .map_err(|e| EditorError::io_error(format!("读取缓存视频校验失败: {e}")))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| EditorError::io_error(format!("读取缓存视频失败: {e}")))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

fn resolve_media_url(base_url: &str, raw_url: &str) -> Result<String, EditorError> {
    let trimmed = raw_url.trim();
    if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
        let parsed = Url::parse(trimmed)
            .map_err(|_| EditorError::invalid_input("云端视频地址格式无效"))?;
        let loopback = parsed.host_str().is_some_and(is_loopback_host);
        if parsed.scheme() == "http" && !loopback {
            return Err(EditorError::invalid_input("拒绝通过非 HTTPS 下载远程视频"));
        }
        return Ok(trimmed.to_string());
    }
    if trimmed.starts_with('/') {
        return Ok(format!("{base_url}{trimmed}"));
    }
    Err(EditorError::invalid_input("云端视频地址格式不受支持"))
}

fn is_valid_cached_file(path: &Path, expected_sha256: Option<&str>) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() || meta.len() == 0 {
        return false;
    }
    match expected_sha256.filter(|s| !s.is_empty()) {
        Some(expected) => file_sha256_hex(path)
            .map(|actual| actual.eq_ignore_ascii_case(expected))
            .unwrap_or(false),
        None => true,
    }
}

async fn download_clip_to_cache(
    base_url: &str,
    cache_root: &Path,
    project_id: i64,
    clip: &PlannedCloudClip,
    proxy_url: Option<&Url>,
    cancel_flag: &AtomicBool,
    on_bytes: impl Fn(u64) + Send + Sync,
) -> Result<DownloadOutcome, EditorError> {
    if cancel_flag.load(Ordering::Relaxed) {
        return Ok(DownloadOutcome::Cancelled);
    }
    let final_path = cache_path_for_clip(cache_root, base_url, project_id, clip);
    let check_path = final_path.clone();
    let check_sha = clip.sha256.clone();
    let cache_hit = tokio::task::spawn_blocking(move || {
        is_valid_cached_file(&check_path, check_sha.as_deref())
    })
    .await
    .map_err(|e| EditorError::io_error(format!("校验本地缓存任务异常: {e}")))?;
    if cache_hit {
        let len = fs::metadata(&final_path).map(|m| m.len()).unwrap_or(0);
        return Ok(DownloadOutcome::Downloaded {
            path: final_path,
            bytes: len,
            cached: true,
        });
    }
    if let Some(parent) = final_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| EditorError::io_error(format!("创建本地缓存目录失败: {e}")))?;
    }
    let part_path = final_path.with_extension("mp4.part");
    let media_url = resolve_media_url(base_url, &clip.video_url)?;
    let client = build_http_client(&media_url, proxy_url, DOWNLOAD_TIMEOUT_SECS)?;

    let mut sha_retried = false;
    let mut range_retried = false;

    loop {
        if cancel_flag.load(Ordering::Relaxed) {
            return Ok(DownloadOutcome::Cancelled);
        }
        let existing_offset = fs::metadata(&part_path)
            .ok()
            .filter(|m| m.is_file())
            .map(|m| m.len())
            .unwrap_or(0);
        let mut req = client.get(&media_url);
        if existing_offset > 0 {
            req = req.header(RANGE, format!("bytes={existing_offset}-"));
        }
        let mut resp = req
            .send()
            .await
            .map_err(|e| map_reqwest_error(e, &format!("下载片段 {}", clip.label)))?;
        let status = resp.status();
        if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
            return Ok(DownloadOutcome::TicketExpired);
        }
        if status == StatusCode::RANGE_NOT_SATISFIABLE && existing_offset > 0 && !range_retried {
            range_retried = true;
            let _ = fs::remove_file(&part_path);
            continue;
        }
        if status != StatusCode::OK && status != StatusCode::PARTIAL_CONTENT {
            let body = resp.bytes().await.unwrap_or_default();
            return Err(EditorError::new(
                "DOWNLOAD_FAILED",
                status.as_u16(),
                extract_api_error_message(
                    &body,
                    status,
                    &format!("下载片段 {} 失败", clip.label),
                ),
            ));
        }

        let (mut file, mut written) = if status == StatusCode::PARTIAL_CONTENT && existing_offset > 0
        {
            let mut f = OpenOptions::new()
                .create(true)
                .write(true)
                .open(&part_path)
                .map_err(|e| EditorError::io_error(format!("打开断点缓存文件失败: {e}")))?;
            f.seek(SeekFrom::End(0))
                .map_err(|e| EditorError::io_error(format!("定位断点位置失败: {e}")))?;
            (f, existing_offset)
        } else {
            let f = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&part_path)
                .map_err(|e| EditorError::io_error(format!("创建缓存视频文件失败: {e}")))?;
            (f, 0u64)
        };

        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| map_reqwest_error(e, &format!("读取片段 {}", clip.label)))?
        {
            if cancel_flag.load(Ordering::Relaxed) {
                drop(file);
                return Ok(DownloadOutcome::Cancelled);
            }
            file.write_all(&chunk)
                .map_err(|e| EditorError::io_error(format!("写入缓存视频失败: {e}")))?;
            written = written.saturating_add(chunk.len() as u64);
            on_bytes(chunk.len() as u64);
        }
        file.sync_all()
            .map_err(|e| EditorError::io_error(format!("缓存视频刷盘失败: {e}")))?;
        drop(file);

        if written == 0 {
            let _ = fs::remove_file(&part_path);
            return Err(EditorError::new(
                "DOWNLOAD_FAILED",
                502,
                format!("片段 {} 下载结果为空", clip.label),
            ));
        }
        if let Some(expected_sha) = clip.sha256.as_deref().filter(|s| !s.is_empty()) {
            let hash_path = part_path.clone();
            let actual = tokio::task::spawn_blocking(move || file_sha256_hex(&hash_path))
                .await
                .map_err(|e| EditorError::io_error(format!("校验缓存视频任务异常: {e}")))??;
            if !actual.eq_ignore_ascii_case(expected_sha) {
                let _ = fs::remove_file(&part_path);
                if !sha_retried {
                    sha_retried = true;
                    continue;
                }
                return Err(EditorError::new(
                    "CHECKSUM_MISMATCH",
                    502,
                    format!("片段 {} 文件校验失败，请重试拉取", clip.label),
                ));
            }
        }
        if final_path.exists() {
            let _ = fs::remove_file(&final_path);
        }
        fs::rename(&part_path, &final_path)
            .map_err(|e| EditorError::io_error(format!("保存缓存视频失败: {e}")))?;
        return Ok(DownloadOutcome::Downloaded {
            path: final_path,
            bytes: written,
            cached: false,
        });
    }
}

fn format_episode_project_name(project_title: &str, ep: &CloudEpisodeItem) -> String {
    let ep_tag = format!("第{}集", ep.episode_number);
    let title_clean = ep.title.trim();
    if title_clean.is_empty() || title_clean == ep_tag {
        format!("{project_title} · {ep_tag}")
    } else if title_clean.contains(&ep_tag) {
        format!("{project_title} · {title_clean}")
    } else {
        format!("{project_title} · {ep_tag} · {title_clean}")
    }
}

fn format_merged_project_name(project_title: &str, episodes: &[CloudEpisodeItem]) -> String {
    if episodes.len() == 1 {
        return format_episode_project_name(project_title, &episodes[0]);
    }
    let mut nums: Vec<i64> = episodes.iter().map(|e| e.episode_number).collect();
    nums.sort_unstable();
    nums.dedup();
    match nums.as_slice() {
        [] => project_title.to_string(),
        [single] => format!("{project_title} · 第{single}集"),
        [first, .., last] if nums.windows(2).all(|w| w[1] == w[0] + 1) => {
            format!("{project_title} · 第{first}-{last}集")
        }
        _ => format!("{project_title} · 合并{}集", nums.len()),
    }
}

fn build_markers_and_clip_inputs(
    entries: &[ResolvedBoardEntry],
    downloaded_assets: &HashMap<String, (MediaAsset, PlannedCloudClip)>,
    episode_headers: &HashMap<i64, String>,
    include_episode_markers: bool,
) -> (Vec<CloudTrackClipInput>, Vec<TimelineMarker>) {
    let mut inputs = Vec::new();
    let mut markers = Vec::new();
    let mut cursor_ms: u64 = 0;
    let mut last_episode_id: Option<i64> = None;
    let mut last_scene_key: Option<(i64, i64)> = None;
    let mut marker_seq = 1usize;

    for entry in entries {
        match entry {
            ResolvedBoardEntry::Clip(clip) => {
                let Some((asset, _)) = downloaded_assets.get(&clip.draft_id) else {
                    continue;
                };
                if include_episode_markers && last_episode_id != Some(clip.episode_id) {
                    if let Some(ep_label) = episode_headers.get(&clip.episode_id) {
                        markers.push(TimelineMarker {
                            marker_id: format!("m_ep_{marker_seq}"),
                            at_ms: cursor_ms,
                            label: ep_label.clone(),
                            color: "#2dd4bf".to_string(),
                        });
                        marker_seq += 1;
                    }
                    last_episode_id = Some(clip.episode_id);
                    last_scene_key = Some((clip.episode_id, clip.scene_position));
                } else if last_scene_key != Some((clip.episode_id, clip.scene_position)) {
                    let scene_no = clip.scene_position.max(0) + 1;
                    let label = if include_episode_markers {
                        format!("第{}集 · 第{scene_no}场", clip.episode_number)
                    } else {
                        format!("第{scene_no}场")
                    };
                    if cursor_ms > 0 {
                        markers.push(TimelineMarker {
                            marker_id: format!("m_sc_{marker_seq}"),
                            at_ms: cursor_ms,
                            label,
                            color: "#60a5fa".to_string(),
                        });
                        marker_seq += 1;
                    }
                    last_scene_key = Some((clip.episode_id, clip.scene_position));
                }

                let (_, effective_dur) = resolve_clip_trim_window(
                    asset.duration_ms,
                    clip.selection_start_ms,
                    clip.selection_end_ms,
                );

                inputs.push(CloudTrackClipInput {
                    asset: asset.clone(),
                    label: clip.label.clone(),
                    selection_start_ms: clip.selection_start_ms,
                    selection_end_ms: clip.selection_end_ms,
                    cloud_ref: CloudClipRef {
                        episode_id: clip.episode_id,
                        episode_number: clip.episode_number,
                        draft_id: clip.draft_id.clone(),
                        take_id: clip.take_id.clone(),
                        media_id: clip.media_id,
                        scene_position: clip.scene_position,
                        position: clip.position,
                        sha256: clip.sha256.clone(),
                        ..Default::default()
                    },
                    flashback_plan: clip.flashback_plan.clone(),
                });
                cursor_ms = cursor_ms.saturating_add(effective_dur);
            }
            ResolvedBoardEntry::Skipped(skip) => {
                let prefix = match skip.reason {
                    "unselected" => "未选片",
                    "unavailable" => "不可用",
                    _ => "缺失",
                };
                markers.push(TimelineMarker {
                    marker_id: format!("m_miss_{marker_seq}"),
                    at_ms: cursor_ms,
                    label: format!("{prefix}：{}", skip.label),
                    color: "#f59e0b".to_string(),
                });
                marker_seq += 1;
            }
        }
    }

    (inputs, markers)
}

#[allow(clippy::too_many_arguments)]
async fn download_episode_clips(
    session_path: &Path,
    base_url: &str,
    cache_root: &Path,
    project_id: i64,
    ep: &CloudEpisodeItem,
    scope: ClipScope,
    include_episode_prefix: bool,
    initial_board: ResolvedEpisodeBoard,
    proxy_url: Option<&Url>,
    cancel_flag: Arc<AtomicBool>,
    ep_index: usize,
    ep_total: usize,
    total_bytes: Arc<std::sync::atomic::AtomicU64>,
    on_progress: Arc<dyn Fn(CloudPullProgress) + Send + Sync>,
) -> Result<(Vec<ResolvedBoardEntry>, HashMap<String, PathBuf>, usize), EditorError> {
    let mut board = initial_board;
    let mut paths_by_draft: HashMap<String, PathBuf> = HashMap::new();
    let mut cached_count = 0usize;
    let mut ticket_refreshed = false;

    loop {
        let pending: Vec<PlannedCloudClip> = board
            .entries
            .iter()
            .filter_map(|e| match e {
                ResolvedBoardEntry::Clip(c) if !paths_by_draft.contains_key(&c.draft_id) => {
                    Some(c.clone())
                }
                _ => None,
            })
            .collect();

        if pending.is_empty() {
            break;
        }
        let clip_total = board.clip_count;
        let done_counter = Arc::new(std::sync::atomic::AtomicUsize::new(paths_by_draft.len()));
        let cached_counter = Arc::new(std::sync::atomic::AtomicUsize::new(cached_count));
        let started = std::time::Instant::now();
        let last_emit_ms = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let sem = Arc::new(Semaphore::new(MAX_CONCURRENT_DOWNLOADS));

        // 按最终缓存路径去重，避免同集多个分镜复用同一媒体时并发写坏同一个 .mp4.part。
        let mut grouped_pending: Vec<(PlannedCloudClip, Vec<String>)> = Vec::new();
        let mut group_index_by_path: HashMap<PathBuf, usize> = HashMap::new();
        for clip in pending {
            let target_path = cache_path_for_clip(cache_root, base_url, project_id, &clip);
            if let Some(&idx) = group_index_by_path.get(&target_path) {
                grouped_pending[idx].1.push(clip.draft_id);
            } else {
                let idx = grouped_pending.len();
                group_index_by_path.insert(target_path, idx);
                let first_draft_id = clip.draft_id.clone();
                grouped_pending.push((clip, vec![first_draft_id]));
            }
        }

        let mut join_set: JoinSet<Result<(Vec<String>, DownloadOutcome), EditorError>> =
            JoinSet::new();

        for (clip, draft_ids) in grouped_pending {
            let permit_sem = Arc::clone(&sem);
            let base = base_url.to_string();
            let cache_dir = cache_root.to_path_buf();
            let proxy_owned = proxy_url.cloned();
            let cancel = Arc::clone(&cancel_flag);
            let done_c = Arc::clone(&done_counter);
            let cached_c = Arc::clone(&cached_counter);
            let bytes_c = Arc::clone(&total_bytes);
            let last_emit = Arc::clone(&last_emit_ms);
            let progress_cb = Arc::clone(&on_progress);
            let ep_title = ep.title.clone();
            let ep_num = ep.episode_number;
            let skipped_n = board.skipped_count;

            join_set.spawn(async move {
                let _permit = permit_sem
                    .acquire_owned()
                    .await
                    .map_err(|_| EditorError::io_error("下载调度器异常"))?;
                if cancel.load(Ordering::Relaxed) {
                    return Ok((draft_ids, DownloadOutcome::Cancelled));
                }
                let clip_label = clip.label.clone();
                let outcome = download_clip_to_cache(
                    &base,
                    &cache_dir,
                    project_id,
                    &clip,
                    proxy_owned.as_ref(),
                    &cancel,
                    |delta| {
                        let cur = bytes_c.fetch_add(delta, Ordering::Relaxed) + delta;
                        let now_ms = started.elapsed().as_millis() as u64;
                        let prev = last_emit.load(Ordering::Relaxed);
                        if now_ms.saturating_sub(prev) >= 120
                            && last_emit
                                .compare_exchange(prev, now_ms, Ordering::Relaxed, Ordering::Relaxed)
                                .is_ok()
                        {
                            progress_cb(CloudPullProgress {
                                phase: "downloading".to_string(),
                                episode_index: ep_index,
                                episode_total: ep_total,
                                episode_number: ep_num,
                                episode_title: ep_title.clone(),
                                clip_done: done_c.load(Ordering::Relaxed),
                                clip_total,
                                cached_clips: cached_c.load(Ordering::Relaxed),
                                skipped_clips: skipped_n,
                                current_clip_label: clip_label.clone(),
                                downloaded_bytes: cur,
                                message: format!("正在下载 第{ep_num}集 {clip_label}"),
                            });
                        }
                    },
                )
                .await?;
                if let DownloadOutcome::Downloaded { cached, .. } = &outcome {
                    let group_count = draft_ids.len();
                    let done_now = done_c.fetch_add(group_count, Ordering::Relaxed) + group_count;
                    let cached_now = if *cached {
                        cached_c.fetch_add(group_count, Ordering::Relaxed) + group_count
                    } else {
                        cached_c.load(Ordering::Relaxed)
                    };
                    let bytes_now = bytes_c.load(Ordering::Relaxed);
                    progress_cb(CloudPullProgress {
                        phase: "downloading".to_string(),
                        episode_index: ep_index,
                        episode_total: ep_total,
                        episode_number: ep_num,
                        episode_title: ep_title,
                        clip_done: done_now,
                        clip_total,
                        cached_clips: cached_now,
                        skipped_clips: skipped_n,
                        current_clip_label: clip_label.clone(),
                        downloaded_bytes: bytes_now,
                        message: if *cached {
                            format!("已命中本地缓存：{clip_label}")
                        } else {
                            format!("已完成：{clip_label}")
                        },
                    });
                }
                Ok((draft_ids, outcome))
            });
        }

        let mut expired_any = false;
        let mut first_err: Option<EditorError> = None;
        let mut cancelled = false;

        while let Some(res) = join_set.join_next().await {
            match res {
                Ok(Ok((draft_ids, DownloadOutcome::Downloaded { path, cached, .. }))) => {
                    if cached {
                        cached_count += draft_ids.len();
                    }
                    for draft_id in draft_ids {
                        paths_by_draft.insert(draft_id, path.clone());
                    }
                }
                Ok(Ok((_, DownloadOutcome::TicketExpired))) => {
                    expired_any = true;
                }
                Ok(Ok((_, DownloadOutcome::Cancelled))) => {
                    cancelled = true;
                }
                Ok(Err(err)) => {
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                }
                Err(_) => {
                    if first_err.is_none() {
                        first_err = Some(EditorError::io_error("下载任务执行异常"));
                    }
                }
            }
        }

        if cancelled || cancel_flag.load(Ordering::Relaxed) {
            return Err(EditorError::new("CANCELLED", 499, "已取消云端拉取"));
        }
        if let Some(err) = first_err {
            return Err(err);
        }
        if expired_any {
            if ticket_refreshed {
                return Err(EditorError::new(
                    "TICKET_EXPIRED",
                    403,
                    format!("第{}集视频下载票据已失效，请重新发起拉取", ep.episode_number),
                ));
            }
            ticket_refreshed = true;
            on_progress(CloudPullProgress {
                phase: "refreshing_board".to_string(),
                episode_index: ep_index,
                episode_total: ep_total,
                episode_number: ep.episode_number,
                episode_title: ep.title.clone(),
                clip_done: paths_by_draft.len(),
                clip_total,
                cached_clips: cached_count,
                skipped_clips: board.skipped_count,
                current_clip_label: String::new(),
                downloaded_bytes: total_bytes.load(Ordering::Relaxed),
                message: format!("第{}集下载票据已过期，正在刷新地址重试…", ep.episode_number),
            });
            let bp = format!("/api/v1/drama/episodes/{}/video-draft-take-board", ep.id);
            let (_, fresh_board) =
                authed_get_json_at::<TakeBoardResponse>(session_path, &bp, proxy_url).await?;
            board = resolve_board_clips(
                ep.id,
                ep.episode_number,
                &fresh_board,
                scope,
                include_episode_prefix,
            );
            continue;
        }
        break;
    }

    Ok((board.entries, paths_by_draft, cached_count))
}

async fn probe_assets_map(
    tools: Arc<FfmpegTools>,
    entries: &[ResolvedBoardEntry],
    paths_by_draft: &HashMap<String, PathBuf>,
) -> Result<HashMap<String, (MediaAsset, PlannedCloudClip)>, EditorError> {
    let mut to_probe: Vec<(PlannedCloudClip, PathBuf)> = Vec::new();
    for entry in entries {
        if let ResolvedBoardEntry::Clip(clip) = entry {
            if let Some(p) = paths_by_draft.get(&clip.draft_id) {
                to_probe.push((clip.clone(), p.clone()));
            }
        }
    }
    tokio::task::spawn_blocking(move || {
        let mut map = HashMap::with_capacity(to_probe.len());
        let mut probed_by_path: HashMap<PathBuf, MediaAsset> = HashMap::new();
        for (clip, path) in to_probe {
            let asset = if let Some(cached_asset) = probed_by_path.get(&path) {
                cached_asset.clone()
            } else {
                let a = probe_media(&tools, &path)?;
                probed_by_path.insert(path.clone(), a.clone());
                a
            };
            map.insert(clip.draft_id.clone(), (asset, clip));
        }
        Ok::<_, EditorError>(map)
    })
    .await
    .map_err(|e| EditorError::io_error(format!("解析视频元数据任务异常: {e}")))?
}

async fn fetch_episode_subtitle_bundle_at(
    session_path: &Path,
    episode_id: i64,
    proxy_url: Option<&Url>,
) -> super::subtitles::DraftCueBundle {
    let Some((sub_path, drafts_path)) = super::subtitles::cloud_episode_subtitle_paths(
        &HuimengAuthKind::AccountSession {
            username: String::new(),
        },
        episode_id,
    ) else {
        return super::subtitles::DraftCueBundle::default();
    };
    if let Ok((_, raw)) = authed_get_json_at::<Value>(session_path, &sub_path, proxy_url).await {
        if let Ok(text) = serde_json::to_string(&raw) {
            if let Ok(bundle) = super::subtitles::parse_drafts_or_subtitle_cues_json(&text) {
                if !bundle.is_empty() {
                    return bundle;
                }
            }
        }
    }
    if let Ok((_, raw)) = authed_get_json_at::<Value>(session_path, &drafts_path, proxy_url).await {
        if let Ok(text) = serde_json::to_string(&raw) {
            if let Ok(bundle) = super::subtitles::parse_drafts_or_subtitle_cues_json(&text) {
                return bundle;
            }
        }
    }
    super::subtitles::DraftCueBundle::default()
}

fn clamp_score_plan_to_duration(
    plan: &mut super::model::ScorePlan,
    total_ms: u64,
) -> bool {
    let mut kept = Vec::with_capacity(plan.cues.len());
    let mut prev_end = 0u64;
    for mut cue in plan.cues.drain(..) {
        if total_ms > 0 && cue.start_ms >= total_ms {
            continue;
        }
        cue.start_ms = cue.start_ms.max(prev_end);
        if total_ms > 0 {
            cue.end_ms = cue.end_ms.min(total_ms);
        }
        if cue.end_ms <= cue.start_ms {
            continue;
        }
        if cue.local_source.is_none() {
            cue.local_source = Some("cloud_sync".to_string());
        }
        prev_end = cue.end_ms;
        kept.push(cue);
    }
    plan.cues = kept;
    !plan.cues.is_empty() && super::model::validate_score_plan(plan).is_ok()
}

fn score_plan_from_analysis_cues(raw_cues: &Value) -> Option<super::model::ScorePlan> {
    let arr = raw_cues.as_array()?;
    let mut cues = Vec::new();
    let mut prev_end = 0u64;
    for (idx, item) in arr.iter().enumerate() {
        let start_ms = item["start_ms"].as_u64().unwrap_or(prev_end).max(prev_end);
        let end_ms = item["end_ms"].as_u64().unwrap_or(start_ms);
        if end_ms <= start_ms {
            continue;
        }
        let action = match item["action"].as_str().unwrap_or("keep") {
            "keep" | "focus" | "add" | "replace" | "silence" => {
                item["action"].as_str().unwrap_or("keep")
            }
            _ => "keep",
        };
        let title_raw = item["title"].as_str().unwrap_or("").trim();
        let title: String = if title_raw.is_empty() {
            format!("第{}段", idx + 1)
        } else {
            title_raw.chars().take(80).collect()
        };
        cues.push(super::model::ScoreCue {
            title,
            reason: item["reason"].as_str().unwrap_or("").chars().take(300).collect(),
            music_prompt: item["music_prompt"]
                .as_str()
                .unwrap_or("")
                .chars()
                .take(800)
                .collect(),
            action: action.to_string(),
            start_ms,
            end_ms,
            locked: false,
            bed_id: None,
            bed_in_ms: 0,
            music_id: None,
            music_in_ms: 0,
            auto_mix: action == "add" || action == "replace",
            gain: if action == "silence" { 0.0 } else { 0.3 },
            fade_in_ms: 0,
            return_ms: 0,
            local_bed_path: None,
            local_music_path: None,
            local_source: Some("cloud_sync".to_string()),
        });
        prev_end = end_ms;
        if cues.len() >= 100 {
            break;
        }
    }
    if cues.is_empty() {
        None
    } else {
        Some(super::model::ScorePlan {
            cues,
            source_key: String::new(),
            materialized: Some(false),
            created_track_ids: None,
        })
    }
}

#[derive(Debug, Deserialize)]
struct CharacterIntroLedgerResponse {
    #[serde(default)]
    introduced_character_names: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct CloudEditingCharacterItem {
    #[serde(default)]
    pub character_id: Option<i64>,
    #[serde(default, deserialize_with = "null_default")]
    pub name: String,
    #[serde(default, deserialize_with = "null_default")]
    pub role: String,
    #[serde(default, deserialize_with = "null_default")]
    pub identity: String,
    #[serde(default, deserialize_with = "null_default")]
    pub badge: String,
    #[serde(default, deserialize_with = "null_default")]
    pub visual_clue: String,
    #[serde(default)]
    pub portrait_url: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct CloudEditingDraftItem {
    #[serde(default, deserialize_with = "null_default")]
    pub draft_id: String,
    #[serde(default)]
    pub scene_title: Option<String>,
    #[serde(default)]
    pub location: Option<String>,
    #[serde(default)]
    pub time_of_day: Option<String>,
    #[serde(default, deserialize_with = "null_default")]
    pub characters: Vec<String>,
    #[serde(default, deserialize_with = "null_default")]
    pub speakers: Vec<String>,
    #[serde(default, deserialize_with = "null_default")]
    pub shot_framings: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct EpisodeEditingContextResponse {
    #[serde(default, deserialize_with = "null_default")]
    pub characters: Vec<CloudEditingCharacterItem>,
    #[serde(default, deserialize_with = "null_default")]
    pub drafts: Vec<CloudEditingDraftItem>,
    #[serde(default)]
    pub project_style: Option<Value>,
    #[serde(default)]
    pub script_analysis: Option<super::script_analysis::CloudEpisodeScriptAnalysis>,
}

fn norm_char_name_key(name: &str) -> String {
    name.chars()
        .filter(|c| !c.is_whitespace())
        .flat_map(char::to_lowercase)
        .collect()
}

fn stable_portrait_cache_key(trimmed: &str) -> String {
    let without_frag = trimmed.split('#').next().unwrap_or(trimmed);
    let (base, query) = match without_frag.split_once('?') {
        Some((b, q)) => (b, q),
        None => return without_frag.to_string(),
    };
    let mut kept: Vec<&str> = query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .filter(|pair| {
            let k = pair.split('=').next().unwrap_or(pair).to_ascii_lowercase();
            !matches!(
                k.as_str(),
                "token"
                    | "sig"
                    | "signature"
                    | "exp"
                    | "expires"
                    | "x-amz-signature"
                    | "x-amz-date"
                    | "x-amz-credential"
                    | "x-amz-expires"
                    | "x-amz-security-token"
            )
        })
        .collect();
    kept.sort_unstable();
    if kept.is_empty() {
        base.to_string()
    } else {
        format!("{base}?{}", kept.join("&"))
    }
}

fn download_portrait_to_cache_sync(
    auth: &ResolvedHuimengAuth,
    cache_root: &Path,
    project_id: i64,
    raw_url: &str,
    proxy_url: Option<&Url>,
) -> Option<PathBuf> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return None;
    }
    let cache_key = stable_portrait_cache_key(trimmed);
    let digest = hex::encode(Sha256::digest(cache_key.as_bytes()));
    let path_part = trimmed.split(['?', '#']).next().unwrap_or(trimmed);
    let ext = Path::new(path_part)
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .filter(|s| matches!(s.as_str(), "jpg" | "jpeg" | "png" | "webp"))
        .unwrap_or_else(|| "jpg".to_string());
    let dest = cache_root
        .join(format!("project-{project_id}"))
        .join("portraits")
        .join(format!("char-{}.{}", &digest[..16], ext));
    if fs::metadata(&dest).is_ok_and(|m| m.is_file() && m.len() > 0) {
        return Some(dest);
    }
    huimeng_download_to_file_sync(
        auth,
        trimmed,
        &dest,
        Some(8 * 1024 * 1024),
        25,
        proxy_url,
    )
    .ok()
    .filter(|&bytes| bytes > 0)
    .map(|_| dest)
}

pub(crate) fn apply_editing_context_to_project(
    project: &mut ProjectFile,
    ctx: &EpisodeEditingContextResponse,
    portrait_paths: &HashMap<String, String>,
) -> bool {
    let mut changed = false;
    if !ctx.drafts.is_empty() {
        let by_draft: HashMap<&str, &CloudEditingDraftItem> = ctx
            .drafts
            .iter()
            .filter(|d| !d.draft_id.trim().is_empty())
            .map(|d| (d.draft_id.trim(), d))
            .collect();
        if let Some(vt) = project.primary_video_track_mut() {
            for clip in &mut vt.clips {
                let Some(ref mut cr) = clip.cloud_ref else { continue };
                let Some(info) = by_draft.get(cr.draft_id.trim()) else { continue };
                if !info.characters.is_empty() && cr.characters != info.characters {
                    cr.characters = info.characters.clone();
                    changed = true;
                }
                if !info.speakers.is_empty() && cr.speakers != info.speakers {
                    cr.speakers = info.speakers.clone();
                    changed = true;
                }
                if info.scene_title.as_deref().is_some_and(|s| !s.trim().is_empty())
                    && cr.scene_title != info.scene_title
                {
                    cr.scene_title = info.scene_title.clone();
                    changed = true;
                }
                if info.location.as_deref().is_some_and(|s| !s.trim().is_empty())
                    && cr.scene_location != info.location
                {
                    cr.scene_location = info.location.clone();
                    changed = true;
                }
                if info.time_of_day.as_deref().is_some_and(|s| !s.trim().is_empty())
                    && cr.scene_time_of_day != info.time_of_day
                {
                    cr.scene_time_of_day = info.time_of_day.clone();
                    changed = true;
                }
                if !info.shot_framings.is_empty() && cr.shot_framings != info.shot_framings {
                    cr.shot_framings = info.shot_framings.clone();
                    changed = true;
                }
            }
        }
    }
    if !ctx.characters.is_empty() {
        let mut seen: HashSet<String> = project
            .cloud_characters
            .iter()
            .map(|c| norm_char_name_key(&c.name))
            .collect();
        for ch in ctx.characters.iter().take(24) {
            let name = ch.name.trim();
            let k = norm_char_name_key(name);
            if name.is_empty() || k.is_empty() {
                continue;
            }
            let portrait_path = portrait_paths.get(&k).cloned();
            if let Some(existing) = project
                .cloud_characters
                .iter_mut()
                .find(|c| norm_char_name_key(&c.name) == k)
            {
                if existing.portrait_path.is_none() && portrait_path.is_some() {
                    existing.portrait_path = portrait_path;
                    changed = true;
                }
                if existing.visual_clue.is_empty() && !ch.visual_clue.trim().is_empty() {
                    existing.visual_clue = ch.visual_clue.trim().to_string();
                    changed = true;
                }
                continue;
            }
            if seen.insert(k) {
                project.cloud_characters.push(super::model::CloudCharacterRef {
                    character_id: ch.character_id,
                    name: name.to_string(),
                    role: ch.role.trim().to_string(),
                    identity: ch.identity.trim().to_string(),
                    badge: ch.badge.trim().to_string(),
                    visual_clue: ch.visual_clue.trim().to_string(),
                    portrait_path,
                });
                changed = true;
            }
        }
    }
    changed
}

async fn fetch_editing_context_at(
    session_path: &Path,
    cache_root: &Path,
    project_id: i64,
    episode_ids: &[i64],
    proxy_url: Option<&Url>,
) -> Option<(EpisodeEditingContextResponse, HashMap<String, String>)> {
    let mut merged = EpisodeEditingContextResponse::default();
    let mut seen_chars: HashSet<String> = HashSet::new();
    for &ep_id in episode_ids {
        if ep_id <= 0 {
            continue;
        }
        let path = format!("/api/v1/drama/episodes/{ep_id}/editing-context");
        let Ok((_, resp)) =
            authed_get_json_at::<EpisodeEditingContextResponse>(session_path, &path, proxy_url)
                .await
        else {
            continue;
        };
        merged.drafts.extend(resp.drafts);
        if merged.project_style.is_none() && resp.project_style.is_some() {
            merged.project_style = resp.project_style;
        }
        if episode_ids.len() == 1 && merged.script_analysis.is_none() && resp.script_analysis.is_some() {
            merged.script_analysis = resp.script_analysis;
        }
        for ch in resp.characters {
            let k = norm_char_name_key(&ch.name);
            if !k.is_empty() && seen_chars.insert(k) {
                merged.characters.push(ch);
            }
        }
    }
    if merged.drafts.is_empty() && merged.characters.is_empty() {
        return None;
    }
    let to_download: Vec<(String, String)> = merged
        .characters
        .iter()
        .take(16)
        .filter_map(|ch| {
            let url = ch.portrait_url.as_deref()?.trim();
            if url.is_empty() {
                return None;
            }
            let k = norm_char_name_key(&ch.name);
            (!k.is_empty()).then(|| (k, url.to_string()))
        })
        .collect();
    let portrait_paths = if to_download.is_empty() {
        HashMap::new()
    } else {
        let sess = session_path.to_path_buf();
        let cache = cache_root.to_path_buf();
        let proxy_owned = proxy_url.cloned();
        tokio::task::spawn_blocking(move || {
            let auth = resolve_huimeng_auth_in(Some(&sess), None, None, None);
            if !auth.is_authenticated() {
                return HashMap::new();
            }
            let mut map = HashMap::new();
            for (k, url) in to_download {
                if let Some(dest) =
                    download_portrait_to_cache_sync(&auth, &cache, project_id, &url, proxy_owned.as_ref())
                {
                    map.insert(k, dunce::simplified(&dest).display().to_string());
                }
            }
            map
        })
        .await
        .unwrap_or_default()
    };
    Some((merged, portrait_paths))
}

async fn fetch_and_apply_editing_context_at(
    session_path: &Path,
    cache_root: &Path,
    project_id: i64,
    episode_ids: &[i64],
    project: &mut ProjectFile,
    proxy_url: Option<&Url>,
) -> Option<(Option<super::script_analysis::CloudEpisodeScriptAnalysis>, Option<Value>)> {
    let (merged, portrait_paths) =
        fetch_editing_context_at(session_path, cache_root, project_id, episode_ids, proxy_url).await?;
    let _ = apply_editing_context_to_project(project, &merged, &portrait_paths);
    Some((merged.script_analysis, merged.project_style))
}

/// 同步按需补齐已拉取云工程的编辑上下文（角色定妆参考图 + 分镜出场人物/地点元数据）。
/// 仅在本地缓存目录下载参考图，失败静默跳过，绝不阻断精剪主流程。
pub(crate) fn hydrate_editing_context_sync(project: &mut ProjectFile) -> bool {
    let Some(binding) = project.cloud_binding.clone() else {
        return false;
    };
    let has_clip_meta = project.primary_video_track().is_some_and(|vt| {
        vt.clips.iter().any(|c| {
            c.cloud_ref.as_ref().is_some_and(|r| {
                !r.characters.is_empty() || r.scene_location.as_deref().is_some_and(|s| !s.is_empty())
            })
        })
    });
    if !project.cloud_characters.is_empty() && has_clip_meta {
        return false;
    }
    let mut auth = resolve_huimeng_auth();
    if !auth.is_authenticated() {
        return false;
    }
    if !binding.base_url.trim().is_empty() && is_same_origin(&auth.base_url, &binding.base_url) {
        auth.base_url = binding.base_url.clone();
    }
    let prefix = match auth.kind {
        HuimengAuthKind::AccountSession { .. } => "/api/v1/drama",
        HuimengAuthKind::CliApiKey => "/api/v1/open/drama",
        HuimengAuthKind::None => return false,
    };
    let ep_ids = super::subtitles::collect_episode_ids(project);
    if ep_ids.is_empty() {
        return false;
    }
    let mut merged = EpisodeEditingContextResponse::default();
    let mut seen_chars: HashSet<String> = HashSet::new();
    for ep_id in ep_ids {
        let path = format!("{prefix}/episodes/{ep_id}/editing-context");
        let Ok(resp) = huimeng_json_request_sync(&auth, "GET", &path, None, 20, None) else {
            continue;
        };
        if resp.status != 200 {
            continue;
        }
        let Ok(parsed) = serde_json::from_str::<EpisodeEditingContextResponse>(&resp.body) else {
            continue;
        };
        merged.drafts.extend(parsed.drafts);
        for ch in parsed.characters {
            let k = norm_char_name_key(&ch.name);
            if !k.is_empty() && seen_chars.insert(k) {
                merged.characters.push(ch);
            }
        }
    }
    if merged.drafts.is_empty() && merged.characters.is_empty() {
        return false;
    }
    let mut portrait_paths = HashMap::new();
    if let Ok(root) = editor_data_root() {
        let cache_root = root.join("cloud-cache");
        for ch in merged.characters.iter().take(16) {
            if let Some(url) = ch.portrait_url.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                let k = norm_char_name_key(&ch.name);
                if !k.is_empty() {
                    if let Some(dest) =
                        download_portrait_to_cache_sync(&auth, &cache_root, binding.project_id, url, None)
                    {
                        portrait_paths.insert(k, dunce::simplified(&dest).display().to_string());
                    }
                }
            }
        }
    }
    apply_editing_context_to_project(project, &merged, &portrait_paths)
}

async fn fetch_project_introduced_characters_at(
    session_path: &Path,
    project_id: i64,
    before_episode_number: Option<i64>,
    proxy_url: Option<&Url>,
) -> Vec<String> {
    let path = match before_episode_number {
        Some(n) if n > 0 => format!(
            "/api/v1/drama/projects/{project_id}/character-intro-ledger?before_episode_number={n}"
        ),
        _ => format!("/api/v1/drama/projects/{project_id}/character-intro-ledger"),
    };
    let Ok((_, resp)) =
        authed_get_json_at::<CharacterIntroLedgerResponse>(session_path, &path, proxy_url).await
    else {
        return Vec::new();
    };
    resp.introduced_character_names
}

#[derive(Default)]
struct EpisodeCompositionSync {
    score_plan: Option<super::model::ScorePlan>,
    project_score: Option<super::model::ProjectScore>,
    cloud_clip_refs: HashMap<String, (Option<String>, Option<String>)>,
    time_jumps: Vec<super::model::TimeJumpInsert>,
    ending_preset: Option<super::model::EpisodeEndingPreset>,
    ending_sfx_url: Option<String>,
    subtitle_display_replace_preset: Option<String>,
    subtitle_display_replacements: Option<std::collections::BTreeMap<String, String>>,
    subtitle_anchor_lock: Option<bool>,
    bgm_seamless_non_overlap: Option<bool>,
}

fn remap_time_jumps_to_local(
    jumps: &[super::model::TimeJumpInsert],
    cloud_clip_refs: &HashMap<String, (Option<String>, Option<String>)>,
    project: &ProjectFile,
    episode_id: Option<i64>,
) -> Vec<super::model::TimeJumpInsert> {
    let Some(vt) = project.primary_video_track() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for tj in jumps {
        if vt.clips.iter().any(|c| c.clip_id == tj.after_clip_id) {
            out.push(tj.clone());
            continue;
        }
        let Some((want_take, want_draft)) = cloud_clip_refs.get(&tj.after_clip_id) else {
            continue;
        };
        let matched = vt.clips.iter().find(|c| {
            let Some(ref cr) = c.cloud_ref else {
                return false;
            };
            if episode_id.is_some_and(|ep| cr.episode_id != ep) {
                return false;
            }
            if let Some(ref tid) = want_take {
                if !tid.is_empty() && cr.take_id == *tid {
                    return true;
                }
            }
            if let Some(ref did) = want_draft {
                if !did.is_empty() && cr.draft_id == *did {
                    return true;
                }
            }
            false
        });
        if let Some(local_clip) = matched {
            let mut remapped = tj.clone();
            remapped.after_clip_id = local_clip.clip_id.clone();
            out.push(remapped);
        }
    }
    out
}

fn merge_remapped_time_jumps(
    target: &mut Vec<super::model::TimeJumpInsert>,
    incoming: Vec<super::model::TimeJumpInsert>,
) {
    for tj in incoming {
        if !target.iter().any(|prev| prev.insert_id == tj.insert_id) {
            target.push(tj);
        }
    }
}

async fn download_ending_sfx_to_cache_at(
    session_path: &Path,
    cache_root: &Path,
    project_id: i64,
    raw_url: &str,
    proxy_url: Option<&Url>,
) -> Option<PathBuf> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return None;
    }
    let digest = hex::encode(Sha256::digest(trimmed.as_bytes()));
    let path_part = trimmed.split(['?', '#']).next().unwrap_or(trimmed);
    let ext = Path::new(path_part)
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .filter(|s| matches!(s.as_str(), "wav" | "mp3" | "m4a" | "aac" | "ogg" | "flac"))
        .unwrap_or_else(|| "wav".to_string());
    let dest = cache_root
        .join(format!("project-{project_id}"))
        .join("sfx")
        .join(format!("ending-{}.{}", &digest[..16], ext));
    if fs::metadata(&dest).is_ok_and(|m| m.is_file() && m.len() > 0) {
        return Some(dest);
    }
    let sess = session_path.to_path_buf();
    let url_owned = trimmed.to_string();
    let dest_owned = dest.clone();
    let proxy_owned = proxy_url.cloned();
    tokio::task::spawn_blocking(move || {
        let auth = resolve_huimeng_auth_in(Some(&sess), None, None, None);
        if !auth.is_authenticated() {
            return None;
        }
        huimeng_download_to_file_sync(
            &auth,
            &url_owned,
            &dest_owned,
            Some(32 * 1024 * 1024),
            60,
            proxy_owned.as_ref(),
        )
        .ok()
        .filter(|&bytes| bytes > 0)
        .map(|_| dest_owned)
    })
    .await
    .ok()
    .flatten()
}

fn apply_composition_settings_to_project(
    project: &mut ProjectFile,
    sync: &EpisodeCompositionSync,
    overwrite_existing: bool,
) -> bool {
    let mut changed = false;
    if !sync.time_jumps.is_empty() && (overwrite_existing || project.time_jumps.is_empty()) {
        if project.time_jumps != sync.time_jumps {
            project.time_jumps = sync.time_jumps.clone();
            changed = true;
        }
    }
    if let Some(ref incoming_ep) = sync.ending_preset {
        if overwrite_existing || project.ending_preset.is_none() {
            let mut merged = incoming_ep.clone();
            if merged.ending_sfx_path.is_none() {
                merged.ending_sfx_path = project
                    .ending_preset
                    .as_ref()
                    .and_then(|prev| prev.ending_sfx_path.clone());
            }
            if project.ending_preset.as_ref() != Some(&merged) {
                project.ending_preset = Some(merged);
                changed = true;
            }
        }
    }
    if let Some(ref preset) = sync.subtitle_display_replace_preset {
        if (overwrite_existing || project.packaging.subtitle_display_replace_preset.is_none())
            && project.packaging.subtitle_display_replace_preset.as_deref() != Some(preset.as_str())
        {
            project.packaging.subtitle_display_replace_preset = Some(preset.clone());
            changed = true;
        }
    }
    if let Some(ref reps) = sync.subtitle_display_replacements {
        if (overwrite_existing || project.packaging.subtitle_display_replacements.is_none())
            && project.packaging.subtitle_display_replacements.as_ref() != Some(reps)
        {
            project.packaging.subtitle_display_replacements = Some(reps.clone());
            changed = true;
        }
    }
    if let Some(lock) = sync.subtitle_anchor_lock {
        if (overwrite_existing || project.packaging.subtitle_anchor_lock.is_none())
            && project.packaging.subtitle_anchor_lock != Some(lock)
        {
            project.packaging.subtitle_anchor_lock = Some(lock);
            changed = true;
        }
    }
    if let Some(seamless) = sync.bgm_seamless_non_overlap {
        if (overwrite_existing || project.audio_mix.bgm_seamless_non_overlap.is_none())
            && project.audio_mix.bgm_seamless_non_overlap != Some(seamless)
        {
            project.audio_mix.bgm_seamless_non_overlap = Some(seamless);
            changed = true;
        }
    }
    changed
}

async fn fetch_episode_composition_score_at(
    session_path: &Path,
    project_id: i64,
    episode_id: i64,
    proxy_url: Option<&Url>,
) -> EpisodeCompositionSync {
    let list_path = format!(
        "/api/v1/drama/projects/{project_id}/compositions?episode_id={episode_id}&include_detail=true"
    );
    let Ok((_, list_raw)) = authed_get_json_at::<Value>(session_path, &list_path, proxy_url).await
    else {
        return EpisodeCompositionSync::default();
    };
    let active_detail = list_raw.get("active_detail").filter(|v| v.is_object()).cloned();
    let comp_id = active_detail
        .as_ref()
        .and_then(|d| d.get("id").and_then(Value::as_str))
        .or_else(|| {
            list_raw
                .get("items")
                .and_then(Value::as_array)
                .and_then(|arr| arr.first())
                .and_then(|it| it.get("id").and_then(Value::as_str))
        })
        .map(ToString::to_string);
    let Some(comp_id) = comp_id.filter(|s| !s.is_empty()) else {
        return EpisodeCompositionSync::default();
    };
    let detail = if let Some(d) = active_detail {
        Some(d)
    } else {
        let detail_path = format!("/api/v1/drama/compositions/{comp_id}");
        authed_get_json_at::<Value>(session_path, &detail_path, proxy_url)
            .await
            .ok()
            .map(|(_, v)| v)
    };
    let mut score_plan: Option<super::model::ScorePlan> = detail
        .as_ref()
        .and_then(|d| d.pointer("/body/settings/score_plan"))
        .filter(|v| v.is_object())
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .filter(|sp: &super::model::ScorePlan| super::model::validate_score_plan(sp).is_ok());

    let mut cloud_clip_refs: HashMap<String, (Option<String>, Option<String>)> = HashMap::new();
    if let Some(clips) = detail
        .as_ref()
        .and_then(|d| d.pointer("/body/tracks/0/clips"))
        .and_then(Value::as_array)
    {
        for clip in clips {
            if let Some(cid) = clip.get("clip_id").or_else(|| clip.get("id")).and_then(Value::as_str) {
                let take_id = clip
                    .get("take_id")
                    .and_then(Value::as_str)
                    .map(ToString::to_string);
                let draft_id = clip
                    .get("draft_id")
                    .and_then(Value::as_str)
                    .map(ToString::to_string);
                cloud_clip_refs.insert(cid.to_string(), (take_id, draft_id));
            }
        }
    }
    let time_jumps: Vec<super::model::TimeJumpInsert> = detail
        .as_ref()
        .and_then(|d| d.pointer("/body/settings/time_jumps"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|item| serde_json::from_value(item.clone()).ok())
                .collect()
        })
        .unwrap_or_default();
    let ending_preset_val = detail
        .as_ref()
        .and_then(|d| d.pointer("/body/settings/ending_preset"))
        .filter(|v| v.is_object());
    let ending_preset: Option<super::model::EpisodeEndingPreset> = ending_preset_val
        .and_then(|v| serde_json::from_value(v.clone()).ok());
    let ending_sfx_url: Option<String> = ending_preset_val
        .and_then(|v| v.get("ending_sfx_resource_id"))
        .and_then(Value::as_i64)
        .and_then(|rid| {
            let key = format!("resource:{rid}");
            detail.as_ref().and_then(|d| {
                d.get("resolved_resources")
                    .and_then(|m| m.get(&key))
                    .and_then(|entry| {
                        entry
                            .get("download_url")
                            .and_then(Value::as_str)
                            .or_else(|| entry.get("playback_url").and_then(Value::as_str))
                    })
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
            })
        });
    let subtitle_display_replace_preset: Option<String> = detail
        .as_ref()
        .and_then(|d| d.pointer("/body/settings/packaging/subtitle_display_replace_preset"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| matches!(*s, "none" | "short_drama_cn"))
        .map(ToString::to_string);
    let subtitle_display_replacements: Option<std::collections::BTreeMap<String, String>> = detail
        .as_ref()
        .and_then(|d| d.pointer("/body/settings/packaging/subtitle_display_replacements"))
        .filter(|v| v.is_object())
        .and_then(|v| serde_json::from_value(v.clone()).ok());
    let subtitle_anchor_lock: Option<bool> = detail
        .as_ref()
        .and_then(|d| d.pointer("/body/settings/packaging/subtitle_anchor_lock"))
        .and_then(Value::as_bool);
    let bgm_seamless_non_overlap: Option<bool> = detail
        .as_ref()
        .and_then(|d| d.pointer("/body/settings/audio_mix/bgm_seamless_non_overlap"))
        .and_then(Value::as_bool);

    let analysis_path = format!("/api/v1/drama/compositions/{comp_id}/score-analysis");
    let analysis_raw = authed_get_json_at::<Value>(session_path, &analysis_path, proxy_url)
        .await
        .ok()
        .map(|(_, v)| v);
    let project_score: Option<super::model::ProjectScore> = analysis_raw
        .as_ref()
        .and_then(|a| a.get("project_score"))
        .filter(|v| v.is_object())
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .filter(|ps: &super::model::ProjectScore| super::model::validate_project_score(ps).is_ok());
    if score_plan.is_none() {
        if let Some(cues_val) = analysis_raw.as_ref().and_then(|a| a.pointer("/task/cues")) {
            score_plan = score_plan_from_analysis_cues(cues_val);
        }
    }
    EpisodeCompositionSync {
        score_plan,
        project_score,
        cloud_clip_refs,
        time_jumps,
        ending_preset,
        ending_sfx_url,
        subtitle_display_replace_preset,
        subtitle_display_replacements,
        subtitle_anchor_lock,
        bgm_seamless_non_overlap,
    }
}

pub async fn cloud_pull_episodes(
    req: CloudPullRequest,
    proxy_url: Option<Url>,
    cancel_flag: Arc<AtomicBool>,
    on_progress: impl Fn(CloudPullProgress) + Send + Sync + 'static,
) -> Result<CloudPullOutcome, EditorError> {
    let session_path = cloud_session_path()?;
    let cache_root = editor_data_root()?.join("cloud-cache");
    cloud_pull_episodes_at(
        &session_path,
        &cache_root,
        None,
        req,
        proxy_url.as_ref(),
        cancel_flag,
        Arc::new(on_progress),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn cloud_pull_episodes_at(
    session_path: &Path,
    cache_root: &Path,
    projects_root_override: Option<&Path>,
    req: CloudPullRequest,
    proxy_url: Option<&Url>,
    cancel_flag: Arc<AtomicBool>,
    on_progress: Arc<dyn Fn(CloudPullProgress) + Send + Sync>,
) -> Result<CloudPullOutcome, EditorError> {
    if req.episodes.is_empty() {
        return Err(EditorError::invalid_input("请至少勾选一集"));
    }
    let session = load_session_from(session_path)
        .ok_or_else(|| EditorError::new("AUTH_REQUIRED", 401, "请先登录慧梦云端账号"))?;
    let mut episodes = req.episodes;
    episodes.sort_by_key(|ep| (ep.episode_number, ep.id));
    let mut seen_ep_ids = HashSet::new();
    episodes.retain(|ep| seen_ep_ids.insert(ep.id));

    let tools = Arc::new(resolve_ffmpeg_tools()?);
    let ep_total = episodes.len();
    let total_bytes = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let project_title = req.project_title.trim().to_string();
    let safe_project_title = if project_title.is_empty() {
        format!("短剧项目 {}", req.project_id)
    } else {
        project_title
    };

    match req.mode {
        PullMode::MergeSingleTrack => {
            let mut all_entries: Vec<ResolvedBoardEntry> = Vec::new();
            let mut all_paths: HashMap<String, PathBuf> = HashMap::new();
            let mut episode_headers: HashMap<i64, String> = HashMap::new();
            let mut skipped_episodes: Vec<CloudPullEpisodeReport> = Vec::new();
            let mut total_clips = 0usize;
            let mut total_skipped_clips = 0usize;
            let mut total_cached_clips = 0usize;
            let mut included_episodes: Vec<CloudEpisodeItem> = Vec::new();
            let mut merged_delivery_fp: Option<String> = None;

            for (idx, ep) in episodes.iter().enumerate() {
                if cancel_flag.load(Ordering::Relaxed) {
                    return Err(EditorError::new("CANCELLED", 499, "已取消云端拉取"));
                }
                on_progress(CloudPullProgress {
                    phase: "fetching_board".to_string(),
                    episode_index: idx + 1,
                    episode_total: ep_total,
                    episode_number: ep.episode_number,
                    episode_title: ep.title.clone(),
                    clip_done: 0,
                    clip_total: 0,
                    cached_clips: total_cached_clips,
                    skipped_clips: total_skipped_clips,
                    current_clip_label: String::new(),
                    downloaded_bytes: total_bytes.load(Ordering::Relaxed),
                    message: format!("正在获取 第{}集 分镜清单…", ep.episode_number),
                });
                let bp = format!("/api/v1/drama/episodes/{}/video-draft-take-board", ep.id);
                let (_, board) =
                    authed_get_json_at::<TakeBoardResponse>(session_path, &bp, proxy_url).await?;
                if let Some(fp) = board
                    .delivery_fingerprint
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    merged_delivery_fp = Some(fp.to_string());
                }
                let resolved = resolve_board_clips(
                    ep.id,
                    ep.episode_number,
                    &board,
                    req.scope,
                    ep_total > 1,
                );
                if resolved.clip_count == 0 {
                    skipped_episodes.push(CloudPullEpisodeReport {
                        episode_id: ep.id,
                        episode_number: ep.episode_number,
                        episode_title: ep.title.clone(),
                        project_path: None,
                        project_name: None,
                        clip_count: 0,
                        skipped_clip_count: resolved.skipped_count,
                        cached_clip_count: 0,
                    });
                    continue;
                }
                let next_total = total_clips + resolved.clip_count;
                if next_total > MAX_TRACK_CLIPS {
                    return Err(EditorError::track_clip_limit("v1", next_total));
                }
                let (entries, paths_map, cached_n) = download_episode_clips(
                    session_path,
                    &session.base_url,
                    cache_root,
                    req.project_id,
                    ep,
                    req.scope,
                    ep_total > 1,
                    resolved,
                    proxy_url,
                    Arc::clone(&cancel_flag),
                    idx + 1,
                    ep_total,
                    Arc::clone(&total_bytes),
                    Arc::clone(&on_progress),
                )
                .await?;
                let actual_clips = entries
                    .iter()
                    .filter(|e| {
                        matches!(e, ResolvedBoardEntry::Clip(c) if paths_map.contains_key(&c.draft_id))
                    })
                    .count();
                let actual_skipped = entries
                    .iter()
                    .filter(|e| matches!(e, ResolvedBoardEntry::Skipped(_)))
                    .count();
                if actual_clips == 0 {
                    skipped_episodes.push(CloudPullEpisodeReport {
                        episode_id: ep.id,
                        episode_number: ep.episode_number,
                        episode_title: ep.title.clone(),
                        project_path: None,
                        project_name: None,
                        clip_count: 0,
                        skipped_clip_count: actual_skipped,
                        cached_clip_count: 0,
                    });
                    continue;
                }
                if total_clips + actual_clips > MAX_TRACK_CLIPS {
                    return Err(EditorError::track_clip_limit("v1", total_clips + actual_clips));
                }
                let header = if ep.title.trim().is_empty()
                    || ep.title.trim() == format!("第{}集", ep.episode_number)
                {
                    format!("第{}集", ep.episode_number)
                } else {
                    format!("第{}集 · {}", ep.episode_number, ep.title.trim())
                };
                episode_headers.insert(ep.id, header);
                all_entries.extend(entries);
                all_paths.extend(paths_map);
                total_clips += actual_clips;
                total_skipped_clips += actual_skipped;
                total_cached_clips += cached_n;
                included_episodes.push(ep.clone());
            }

            if included_episodes.is_empty() || total_clips == 0 {
                return Err(EditorError::invalid_input(
                    "所选分集暂无可拉取的视频片段（可尝试切换为「未选自动取最新」）",
                ));
            }

            on_progress(CloudPullProgress {
                phase: "building_project".to_string(),
                episode_index: ep_total,
                episode_total: ep_total,
                episode_number: included_episodes[0].episode_number,
                episode_title: included_episodes[0].title.clone(),
                clip_done: total_clips,
                clip_total: total_clips,
                cached_clips: total_cached_clips,
                skipped_clips: total_skipped_clips,
                current_clip_label: String::new(),
                downloaded_bytes: total_bytes.load(Ordering::Relaxed),
                message: "正在解析视频并构建时间轴轨道…".to_string(),
            });

            let assets_map = probe_assets_map(Arc::clone(&tools), &all_entries, &all_paths).await?;
            let (clip_inputs, markers) = build_markers_and_clip_inputs(
                &all_entries,
                &assets_map,
                &episode_headers,
                included_episodes.len() > 1,
            );
            let proj_name = format_merged_project_name(&safe_project_title, &included_episodes);
            let binding = CloudBinding {
                base_url: session.base_url.clone(),
                project_id: req.project_id,
                project_title: safe_project_title.clone(),
                episode_ids: included_episodes.iter().map(|e| e.id).collect(),
                episode_numbers: included_episodes.iter().map(|e| e.episode_number).collect(),
                clip_scope: req.scope.as_str().to_string(),
                pulled_at: now_iso(),
                delivery_fingerprint: if included_episodes.len() == 1 {
                    merged_delivery_fp
                } else {
                    None
                },
            };
            let mut project =
                init_project_from_cloud_clips(proj_name.clone(), clip_inputs, markers, binding)?;
            let prior_introduced = fetch_project_introduced_characters_at(
                session_path,
                req.project_id,
                included_episodes.first().map(|e| e.episode_number),
                proxy_url,
            )
            .await;
            if !prior_introduced.is_empty() {
                super::cast_intro::set_introduced_characters(&mut project, prior_introduced);
            }
            let merged_ep_ids: Vec<i64> = included_episodes.iter().map(|e| e.id).collect();
            let pre_script_meta = fetch_and_apply_editing_context_at(
                session_path,
                cache_root,
                req.project_id,
                &merged_ep_ids,
                &mut project,
                proxy_url,
            )
            .await;
            super::script_context::infer_flashback_effects_from_script_context(&mut project);
            let mut merged_sub_bundle = super::subtitles::DraftCueBundle::default();
            for ep in &included_episodes {
                let b = fetch_episode_subtitle_bundle_at(session_path, ep.id, proxy_url).await;
                merged_sub_bundle.merge_from(b);
            }
            if !merged_sub_bundle.is_empty() {
                let tools_sub = Arc::clone(&tools);
                project = tokio::task::spawn_blocking(move || {
                    let (cues, _, _) = super::subtitles::project_draft_cues_to_project(
                        &project,
                        &merged_sub_bundle,
                        Some(&tools_sub),
                        true,
                        &[],
                    );
                    if !cues.is_empty() {
                        project.subtitles = cues;
                        project.packaging.subtitle_enabled = true;
                    }
                    project
                })
                .await
                .map_err(|e| EditorError::io_error(format!("生成云端台词字幕异常: {e}")))?;
            }
            if included_episodes.len() == 1 && project.script_context.is_none() {
                if let Some((Some(sa), ps)) = pre_script_meta {
                    if sa.status == "ready" {
                        if let Ok(ctx) = super::script_analysis::from_precomputed_cloud(
                            &project,
                            &sa,
                            ps.as_ref(),
                        ) {
                            let pack = ctx.recommended_pack.clone();
                            let _ = super::script_context::apply_initial(
                                &mut project,
                                ctx,
                                Some(&pack),
                            );
                        }
                    }
                }
            }
            let total_dur = project.total_duration_ms();
            let mut merged_cues: Vec<super::model::ScoreCue> = Vec::new();
            let mut first_project_score: Option<super::model::ProjectScore> = None;
            let mut merged_ep_bounds: HashMap<i64, (u64, u64)> = HashMap::new();
            if let Some(vt) = project.primary_video_track() {
                for clip in &vt.clips {
                    if let Some(ref cr) = clip.cloud_ref {
                        let end = clip.end_ms();
                        merged_ep_bounds
                            .entry(cr.episode_id)
                            .and_modify(|(s, e)| {
                                *s = (*s).min(clip.start_ms);
                                *e = (*e).max(end);
                            })
                            .or_insert((clip.start_ms, end));
                    }
                }
            }
            let mut merged_sync = EpisodeCompositionSync::default();
            for ep in &included_episodes {
                let comp_sync =
                    fetch_episode_composition_score_at(session_path, req.project_id, ep.id, proxy_url)
                        .await;
                let maybe_plan = comp_sync.score_plan.clone();
                let maybe_ps = comp_sync.project_score.clone();
                let remapped = remap_time_jumps_to_local(
                    &comp_sync.time_jumps,
                    &comp_sync.cloud_clip_refs,
                    &project,
                    Some(ep.id),
                );
                merge_remapped_time_jumps(&mut merged_sync.time_jumps, remapped);
                if let Some(ref ep_preset) = comp_sync.ending_preset {
                    if ep_preset.enabled || merged_sync.ending_preset.is_none() {
                        merged_sync.ending_preset = Some(ep_preset.clone());
                        if comp_sync.ending_sfx_url.is_some() {
                            merged_sync.ending_sfx_url = comp_sync.ending_sfx_url.clone();
                        }
                    }
                }
                if merged_sync.subtitle_display_replace_preset.is_none() {
                    merged_sync.subtitle_display_replace_preset =
                        comp_sync.subtitle_display_replace_preset.clone();
                }
                if merged_sync.subtitle_display_replacements.is_none() {
                    merged_sync.subtitle_display_replacements =
                        comp_sync.subtitle_display_replacements.clone();
                }
                if merged_sync.subtitle_anchor_lock.is_none() {
                    merged_sync.subtitle_anchor_lock = comp_sync.subtitle_anchor_lock;
                }
                if merged_sync.bgm_seamless_non_overlap.is_none() {
                    merged_sync.bgm_seamless_non_overlap = comp_sync.bgm_seamless_non_overlap;
                }
                if first_project_score.is_none() {
                    first_project_score = maybe_ps;
                }
                if let Some(mut sp) = maybe_plan {
                    let (ep_start, ep_end) =
                        merged_ep_bounds.get(&ep.id).copied().unwrap_or((0, total_dur));
                    let span = ep_end.saturating_sub(ep_start);
                    for mut cue in sp.cues.drain(..) {
                        if span > 0 && cue.start_ms >= span {
                            continue;
                        }
                        cue.start_ms = ep_start.saturating_add(cue.start_ms);
                        cue.end_ms = ep_start.saturating_add(if span > 0 { cue.end_ms.min(span) } else { cue.end_ms });
                        if cue.end_ms > cue.start_ms && merged_cues.len() < 100 {
                            if cue.local_source.is_none() {
                                cue.local_source = Some("cloud_sync".to_string());
                            }
                            merged_cues.push(cue);
                        }
                    }
                }
            }
            if merged_sync.ending_preset.as_ref().is_some_and(|e| e.enabled && e.ending_sfx_path.is_none()) {
                if let Some(ref sfx_url) = merged_sync.ending_sfx_url {
                    if let Some(path) = download_ending_sfx_to_cache_at(
                        session_path,
                        cache_root,
                        req.project_id,
                        sfx_url,
                        proxy_url,
                    )
                    .await
                    {
                        if let Some(ref mut ep_preset) = merged_sync.ending_preset {
                            ep_preset.ending_sfx_path = Some(dunce::simplified(&path).display().to_string());
                        }
                    }
                }
            }
            apply_composition_settings_to_project(&mut project, &merged_sync, false);
            if !merged_cues.is_empty() {
                merged_cues.sort_by_key(|c| (c.start_ms, c.end_ms));
                let mut merged_plan = super::model::ScorePlan {
                    cues: merged_cues,
                    source_key: super::model::compute_score_source_key(&project),
                    materialized: Some(false),
                    created_track_ids: None,
                };
                if clamp_score_plan_to_duration(&mut merged_plan, total_dur) {
                    project.score_plan = Some(merged_plan);
                }
            }
            if project.project_score.is_none() {
                project.project_score = first_project_score;
            }
            let proj_path = match projects_root_override {
                Some(root) => root
                    .join(format!("cloud-p{}-merged-{}", req.project_id, &uuid::Uuid::new_v4().to_string()[..8]))
                    .join("project.hmproj.json"),
                None => cloud_project_path(req.project_id, &proj_name)?,
            };
            save_project_atomic(&proj_path, &project)?;

            let tools_preview = Arc::clone(&tools);
            let proj_path_preview = proj_path.clone();
            project = tokio::task::spawn_blocking(move || {
                if ensure_preview_assets(&tools_preview, &mut project, &project_work_dir(&proj_path_preview)) {
                    let _ = save_project_atomic(&proj_path_preview, &project);
                }
                project
            })
            .await
            .map_err(|e| EditorError::io_error(format!("生成预览资源异常: {e}")))?;

            let path_str = dunce::simplified(&proj_path).display().to_string();
            let created_projects = vec![CloudPullEpisodeReport {
                episode_id: included_episodes[0].id,
                episode_number: included_episodes[0].episode_number,
                episode_title: included_episodes[0].title.clone(),
                project_path: Some(path_str.clone()),
                project_name: Some(project.name.clone()),
                clip_count: total_clips,
                skipped_clip_count: total_skipped_clips,
                cached_clip_count: total_cached_clips,
            }];
            let subtitle_count = project.subtitles.len();
            let score_cue_count = project.score_plan.as_ref().map_or(0, |sp| sp.cues.len());
            Ok(CloudPullOutcome {
                opened_project_path: path_str,
                opened_project: project,
                opened_data: json!({
                    "opened": true,
                    "cloud_pull": true,
                    "clip_count": total_clips,
                    "subtitle_count": subtitle_count,
                    "score_cue_count": score_cue_count,
                }),
                created_projects,
                skipped_episodes,
                total_clips,
                total_skipped_clips,
                total_cached_clips,
            })
        }
        PullMode::PerEpisode => {
            let mut created_projects: Vec<CloudPullEpisodeReport> = Vec::new();
            let mut skipped_episodes: Vec<CloudPullEpisodeReport> = Vec::new();
            let mut first_opened: Option<(String, ProjectFile)> = None;
            let mut total_clips = 0usize;
            let mut total_skipped_clips = 0usize;
            let mut total_cached_clips = 0usize;

            for (idx, ep) in episodes.iter().enumerate() {
                if cancel_flag.load(Ordering::Relaxed) {
                    return Err(EditorError::new("CANCELLED", 499, "已取消云端拉取"));
                }
                on_progress(CloudPullProgress {
                    phase: "fetching_board".to_string(),
                    episode_index: idx + 1,
                    episode_total: ep_total,
                    episode_number: ep.episode_number,
                    episode_title: ep.title.clone(),
                    clip_done: 0,
                    clip_total: 0,
                    cached_clips: total_cached_clips,
                    skipped_clips: total_skipped_clips,
                    current_clip_label: String::new(),
                    downloaded_bytes: total_bytes.load(Ordering::Relaxed),
                    message: format!("正在获取 第{}集 分镜清单…", ep.episode_number),
                });
                let bp = format!("/api/v1/drama/episodes/{}/video-draft-take-board", ep.id);
                let (_, board) =
                    authed_get_json_at::<TakeBoardResponse>(session_path, &bp, proxy_url).await?;
                let resolved =
                    resolve_board_clips(ep.id, ep.episode_number, &board, req.scope, false);
                if resolved.clip_count == 0 {
                    skipped_episodes.push(CloudPullEpisodeReport {
                        episode_id: ep.id,
                        episode_number: ep.episode_number,
                        episode_title: ep.title.clone(),
                        project_path: None,
                        project_name: None,
                        clip_count: 0,
                        skipped_clip_count: resolved.skipped_count,
                        cached_clip_count: 0,
                    });
                    continue;
                }
                if resolved.clip_count > MAX_TRACK_CLIPS {
                    return Err(EditorError::track_clip_limit("v1", resolved.clip_count));
                }
                let (entries, paths_map, cached_n) = download_episode_clips(
                    session_path,
                    &session.base_url,
                    cache_root,
                    req.project_id,
                    ep,
                    req.scope,
                    false,
                    resolved,
                    proxy_url,
                    Arc::clone(&cancel_flag),
                    idx + 1,
                    ep_total,
                    Arc::clone(&total_bytes),
                    Arc::clone(&on_progress),
                )
                .await?;

                let actual_clips = entries
                    .iter()
                    .filter(|e| {
                        matches!(e, ResolvedBoardEntry::Clip(c) if paths_map.contains_key(&c.draft_id))
                    })
                    .count();
                let actual_skipped = entries
                    .iter()
                    .filter(|e| matches!(e, ResolvedBoardEntry::Skipped(_)))
                    .count();
                if actual_clips == 0 {
                    skipped_episodes.push(CloudPullEpisodeReport {
                        episode_id: ep.id,
                        episode_number: ep.episode_number,
                        episode_title: ep.title.clone(),
                        project_path: None,
                        project_name: None,
                        clip_count: 0,
                        skipped_clip_count: actual_skipped,
                        cached_clip_count: 0,
                    });
                    continue;
                }
                if actual_clips > MAX_TRACK_CLIPS {
                    return Err(EditorError::track_clip_limit("v1", actual_clips));
                }

                on_progress(CloudPullProgress {
                    phase: "building_project".to_string(),
                    episode_index: idx + 1,
                    episode_total: ep_total,
                    episode_number: ep.episode_number,
                    episode_title: ep.title.clone(),
                    clip_done: actual_clips,
                    clip_total: actual_clips,
                    cached_clips: total_cached_clips + cached_n,
                    skipped_clips: total_skipped_clips + actual_skipped,
                    current_clip_label: String::new(),
                    downloaded_bytes: total_bytes.load(Ordering::Relaxed),
                    message: format!("正在创建 第{}集 工程并加载轨道…", ep.episode_number),
                });

                let assets_map = probe_assets_map(Arc::clone(&tools), &entries, &paths_map).await?;
                let empty_headers = HashMap::new();
                let (clip_inputs, markers) =
                    build_markers_and_clip_inputs(&entries, &assets_map, &empty_headers, false);
                let final_ep_clip_count = clip_inputs.len();
                let proj_name = format_episode_project_name(&safe_project_title, ep);
                let binding = CloudBinding {
                    base_url: session.base_url.clone(),
                    project_id: req.project_id,
                    project_title: safe_project_title.clone(),
                    episode_ids: vec![ep.id],
                    episode_numbers: vec![ep.episode_number],
                    clip_scope: req.scope.as_str().to_string(),
                    pulled_at: now_iso(),
                    delivery_fingerprint: board
                        .delivery_fingerprint
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string),
                };
                let mut project =
                    init_project_from_cloud_clips(proj_name.clone(), clip_inputs, markers, binding)?;
                let prior_introduced = fetch_project_introduced_characters_at(
                    session_path,
                    req.project_id,
                    Some(ep.episode_number),
                    proxy_url,
                )
                .await;
                if !prior_introduced.is_empty() {
                    super::cast_intro::set_introduced_characters(&mut project, prior_introduced);
                }
                let pre_script_meta = fetch_and_apply_editing_context_at(
                    session_path,
                    cache_root,
                    req.project_id,
                    &[ep.id],
                    &mut project,
                    proxy_url,
                )
                .await;
                super::script_context::infer_flashback_effects_from_script_context(&mut project);
                let ep_sub_bundle = fetch_episode_subtitle_bundle_at(session_path, ep.id, proxy_url).await;
                if !ep_sub_bundle.is_empty() {
                    let tools_sub = Arc::clone(&tools);
                    project = tokio::task::spawn_blocking(move || {
                        let (cues, _, _) = super::subtitles::project_draft_cues_to_project(
                            &project,
                            &ep_sub_bundle,
                            Some(&tools_sub),
                            true,
                            &[],
                        );
                        if !cues.is_empty() {
                            project.subtitles = cues;
                            project.packaging.subtitle_enabled = true;
                        }
                        project
                    })
                    .await
                    .map_err(|e| EditorError::io_error(format!("生成云端台词字幕异常: {e}")))?;
                }
                if project.script_context.is_none() {
                    if let Some((Some(sa), ps)) = pre_script_meta {
                        if sa.status == "ready" {
                            if let Ok(ctx) = super::script_analysis::from_precomputed_cloud(
                                &project,
                                &sa,
                                ps.as_ref(),
                            ) {
                                let pack = ctx.recommended_pack.clone();
                                let _ = super::script_context::apply_initial(
                                    &mut project,
                                    ctx,
                                    Some(&pack),
                                );
                            }
                        }
                    }
                }
                let mut comp_sync =
                    fetch_episode_composition_score_at(session_path, req.project_id, ep.id, proxy_url)
                        .await;
                let maybe_score_plan = comp_sync.score_plan.clone();
                let maybe_project_score = comp_sync.project_score.clone();
                comp_sync.time_jumps = remap_time_jumps_to_local(
                    &comp_sync.time_jumps,
                    &comp_sync.cloud_clip_refs,
                    &project,
                    Some(ep.id),
                );
                if comp_sync.ending_preset.as_ref().is_some_and(|e| e.enabled && e.ending_sfx_path.is_none()) {
                    if let Some(ref sfx_url) = comp_sync.ending_sfx_url {
                        if let Some(path) = download_ending_sfx_to_cache_at(
                            session_path,
                            cache_root,
                            req.project_id,
                            sfx_url,
                            proxy_url,
                        )
                        .await
                        {
                            if let Some(ref mut ep_preset) = comp_sync.ending_preset {
                                ep_preset.ending_sfx_path = Some(dunce::simplified(&path).display().to_string());
                            }
                        }
                    }
                }
                apply_composition_settings_to_project(&mut project, &comp_sync, true);
                if let Some(mut sp) = maybe_score_plan {
                    let total_dur = project.total_duration_ms();
                    sp.source_key = super::model::compute_score_source_key(&project);
                    if clamp_score_plan_to_duration(&mut sp, total_dur) {
                        project.score_plan = Some(sp);
                    }
                }
                if maybe_project_score.is_some() {
                    project.project_score = maybe_project_score;
                }
                let proj_path = match projects_root_override {
                    Some(root) => root
                        .join(format!("cloud-p{}-ep{}-{}", req.project_id, ep.episode_number, &uuid::Uuid::new_v4().to_string()[..8]))
                        .join("project.hmproj.json"),
                    None => cloud_project_path(req.project_id, &proj_name)?,
                };
                save_project_atomic(&proj_path, &project)?;

                let is_first = first_opened.is_none();
                let tools_preview = Arc::clone(&tools);
                let proj_path_preview = proj_path.clone();
                project = tokio::task::spawn_blocking(move || {
                    if is_first {
                        if ensure_preview_assets(
                            &tools_preview,
                            &mut project,
                            &project_work_dir(&proj_path_preview),
                        ) {
                            let _ = save_project_atomic(&proj_path_preview, &project);
                        }
                    } else if let Some(first_media) = project.source_media.first().cloned() {
                        // 非首集仅预先生成首镜缩略图，兼顾首页卡片展示与批量拉取速度。
                        let mut temp_proj = project.clone();
                        temp_proj.source_media = vec![first_media];
                        if ensure_preview_assets(
                            &tools_preview,
                            &mut temp_proj,
                            &project_work_dir(&proj_path_preview),
                        ) {
                            if let Some(updated_first) = temp_proj.source_media.into_iter().next() {
                                project.source_media[0] = updated_first;
                                let _ = save_project_atomic(&proj_path_preview, &project);
                            }
                        }
                    }
                    project
                })
                .await
                .map_err(|e| EditorError::io_error(format!("生成预览资源异常: {e}")))?;

                let path_str = dunce::simplified(&proj_path).display().to_string();
                created_projects.push(CloudPullEpisodeReport {
                    episode_id: ep.id,
                    episode_number: ep.episode_number,
                    episode_title: ep.title.clone(),
                    project_path: Some(path_str.clone()),
                    project_name: Some(project.name.clone()),
                    clip_count: final_ep_clip_count,
                    skipped_clip_count: actual_skipped,
                    cached_clip_count: cached_n,
                });
                total_clips += final_ep_clip_count;
                total_skipped_clips += actual_skipped;
                total_cached_clips += cached_n;
                if is_first {
                    first_opened = Some((path_str, project));
                }
            }

            let Some((opened_project_path, opened_project)) = first_opened else {
                return Err(EditorError::invalid_input(
                    "所选分集暂无可拉取的视频片段（可尝试切换为「未选自动取最新」）",
                ));
            };
            let score_cue_count = opened_project
                .score_plan
                .as_ref()
                .map_or(0, |sp| sp.cues.len());
            let script_context_applied = opened_project
                .script_context
                .as_ref()
                .is_some_and(|c| c.is_codex());
            Ok(CloudPullOutcome {
                opened_project_path,
                opened_project,
                opened_data: json!({
                    "opened": true,
                    "cloud_pull": true,
                    "clip_count": total_clips,
                    "project_count": created_projects.len(),
                    "score_cue_count": score_cue_count,
                    "script_context_applied": script_context_applied,
                }),
                created_projects,
                skipped_episodes,
                total_clips,
                total_skipped_clips,
                total_cached_clips,
            })
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloudSoundLibraryItem {
    pub id: String,
    #[serde(default, deserialize_with = "null_default")]
    pub kind: String,
    #[serde(default, deserialize_with = "null_default")]
    pub title: String,
    #[serde(default, deserialize_with = "null_default")]
    pub title_en: String,
    #[serde(default, deserialize_with = "null_default")]
    pub category: String,
    #[serde(default, deserialize_with = "null_default")]
    pub tags: Vec<String>,
    #[serde(default)]
    pub bpm: Option<i64>,
    #[serde(default)]
    pub duration_ms: u64,
    #[serde(default)]
    pub file_size: u64,
    #[serde(default, deserialize_with = "null_default")]
    pub filename: String,
    #[serde(default, deserialize_with = "null_default")]
    pub sha256: String,
    #[serde(default, deserialize_with = "null_default")]
    pub license: String,
    #[serde(default, deserialize_with = "null_default")]
    pub author: String,
    #[serde(default, deserialize_with = "null_default")]
    pub attribution: String,
    #[serde(default, deserialize_with = "null_default")]
    pub preview_url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloudSoundLibraryResponse {
    #[serde(default, deserialize_with = "null_default")]
    pub items: Vec<CloudSoundLibraryItem>,
    #[serde(default)]
    pub total: usize,
    #[serde(default, deserialize_with = "null_default")]
    pub categories: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloudSyncEpisodeOutcome {
    pub project: ProjectFile,
    pub added_clips: usize,
    pub updated_subtitles: bool,
    pub updated_score_plan: bool,
    pub updated_project_score: bool,
    pub message: String,
}

pub fn validate_sound_library_id(raw: &str) -> Result<String, EditorError> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 80
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(EditorError::invalid_input("音频标识格式无效"));
    }
    Ok(trimmed.to_string())
}

pub async fn cloud_list_sound_library(
    query: Option<String>,
    kind: Option<String>,
    category: Option<String>,
    limit: Option<u32>,
    proxy_url: Option<Url>,
) -> Result<CloudSoundLibraryResponse, EditorError> {
    let session_path = cloud_session_path()?;
    cloud_list_sound_library_at(
        &session_path,
        query.as_deref(),
        kind.as_deref(),
        category.as_deref(),
        limit.unwrap_or(48),
        proxy_url.as_ref(),
    )
    .await
}

async fn cloud_list_sound_library_at(
    session_path: &Path,
    query: Option<&str>,
    kind: Option<&str>,
    category: Option<&str>,
    limit: u32,
    proxy_url: Option<&Url>,
) -> Result<CloudSoundLibraryResponse, EditorError> {
    let path = {
        let mut ser = url::form_urlencoded::Serializer::new(String::new());
        ser.append_pair("limit", &limit.clamp(1, 48).to_string());
        if let Some(q) = query.map(str::trim).filter(|s| !s.is_empty()) {
            ser.append_pair("query", q);
        }
        if let Some(k) = kind.map(str::trim).filter(|s| matches!(*s, "bgm" | "sfx")) {
            ser.append_pair("kind", k);
        }
        if let Some(c) = category.map(str::trim).filter(|s| !s.is_empty()) {
            ser.append_pair("category", c);
        }
        format!("/api/v1/drama/sound-library?{}", ser.finish())
    };
    let (_, data) =
        authed_get_json_at::<CloudSoundLibraryResponse>(session_path, &path, proxy_url).await?;
    Ok(data)
}

pub async fn cloud_download_sound_library_audio(
    sound_id: &str,
    filename_hint: Option<&str>,
    sha256_hint: Option<&str>,
    proxy_url: Option<Url>,
) -> Result<PathBuf, EditorError> {
    let session_path = cloud_session_path()?;
    let cache_root = editor_data_root()?.join("cloud-cache");
    cloud_download_sound_library_audio_at(
        &session_path,
        &cache_root,
        sound_id,
        filename_hint,
        sha256_hint,
        proxy_url.as_ref(),
    )
    .await
}

async fn cloud_download_sound_library_audio_at(
    session_path: &Path,
    cache_root: &Path,
    sound_id: &str,
    _filename_hint: Option<&str>,
    sha256_hint: Option<&str>,
    proxy_url: Option<&Url>,
) -> Result<PathBuf, EditorError> {
    let safe_id = validate_sound_library_id(sound_id)?;
    let expected_sha = sha256_hint
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase());
    let dir = cache_root.join("sound-library");
    fs::create_dir_all(&dir)
        .map_err(|e| EditorError::io_error(format!("创建音频缓存目录失败: {e}")))?;
    let target = dir.join(format!("{safe_id}.mp3"));
    if is_valid_cached_file(&target, expected_sha.as_deref()) {
        return Ok(target);
    }

    let mut session = load_session_from(session_path)
        .ok_or_else(|| EditorError::new("AUTH_REQUIRED", 401, "请先登录慧梦云端账号"))?;
    let api_path = format!("/api/v1/drama/sound-library/{safe_id}/audio");
    for attempt in 0..2 {
        let url = format!("{}{}", session.base_url.trim_end_matches('/'), api_path);
        let client = build_http_client(&url, proxy_url, DOWNLOAD_TIMEOUT_SECS)?;
        let resp = client
            .get(&url)
            .header(AUTHORIZATION, format!("Bearer {}", session.access_token))
            .header(reqwest::header::ACCEPT, "audio/mpeg,audio/*,*/*")
            .send()
            .await
            .map_err(|e| map_reqwest_error(e, "下载音频素材"))?;
        let status = resp.status();
        if status == StatusCode::UNAUTHORIZED && attempt == 0 {
            session = refresh_session_at(session_path, &session.access_token, proxy_url).await?;
            continue;
        }
        if status == StatusCode::UNAUTHORIZED {
            clear_session_at(session_path);
            return Err(EditorError::new(
                "AUTH_EXPIRED",
                401,
                "登录状态已过期，请重新登录",
            ));
        }
        if !status.is_success() {
            return Err(EditorError::new(
                "REQUEST_FAILED",
                status.as_u16(),
                "当前音频素材暂时不可用，请稍后重试",
            ));
        }
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| map_reqwest_error(e, "读取音频素材"))?;
        if bytes.is_empty() {
            return Err(EditorError::new(
                "INVALID_RESPONSE",
                502,
                "音频素材内容为空，请稍后重试",
            ));
        }
        if let Some(ref exp) = expected_sha {
            let actual = hex::encode(Sha256::digest(&bytes));
            if !actual.eq_ignore_ascii_case(exp) {
                return Err(EditorError::new(
                    "CHECKSUM_MISMATCH",
                    502,
                    "音频素材校验失败，请稍后重试",
                ));
            }
        }
        let part = dir.join(format!("{safe_id}.{}.part", uuid::Uuid::new_v4().simple()));
        let write_res = (|| -> Result<(), EditorError> {
            let mut file = File::create(&part)
                .map_err(|e| EditorError::io_error(format!("写入临时音频失败: {e}")))?;
            file.write_all(&bytes)
                .map_err(|e| EditorError::io_error(format!("保存音频数据失败: {e}")))?;
            file.flush()
                .map_err(|e| EditorError::io_error(format!("刷新音频文件失败: {e}")))?;
            drop(file);
            fs::rename(&part, &target)
                .map_err(|e| EditorError::io_error(format!("提交缓存音频失败: {e}")))?;
            Ok(())
        })();
        if write_res.is_err() {
            let _ = fs::remove_file(&part);
        }
        write_res?;
        return Ok(target);
    }
    Err(EditorError::new(
        "AUTH_EXPIRED",
        401,
        "登录状态已过期，请重新登录",
    ))
}

fn merge_synced_score_plan(
    existing: Option<&super::model::ScorePlan>,
    mut incoming: super::model::ScorePlan,
    total_dur: u64,
    project: &ProjectFile,
) -> Option<super::model::ScorePlan> {
    let locked_existing: Vec<super::model::ScoreCue> = existing
        .map(|sp| sp.cues.iter().filter(|c| c.locked).cloned().collect())
        .unwrap_or_default();
    if locked_existing.is_empty() {
        incoming.source_key = super::model::compute_score_source_key(project);
        incoming.materialized = Some(false);
        if clamp_score_plan_to_duration(&mut incoming, total_dur) {
            return Some(incoming);
        }
        return None;
    }
    let mut merged = locked_existing;
    for mut cue in incoming.cues.drain(..) {
        if cue.local_source.is_none() {
            cue.local_source = Some("cloud_sync".to_string());
        }
        let overlaps_locked = merged
            .iter()
            .any(|l| cue.start_ms < l.end_ms && cue.end_ms > l.start_ms);
        if !overlaps_locked && merged.len() < 100 {
            merged.push(cue);
        }
    }
    merged.sort_by_key(|c| (c.start_ms, c.end_ms));
    let mut plan = super::model::ScorePlan {
        cues: merged,
        source_key: super::model::compute_score_source_key(project),
        materialized: existing.and_then(|p| p.materialized),
        created_track_ids: existing.and_then(|p| p.created_track_ids.clone()),
    };
    if clamp_score_plan_to_duration(&mut plan, total_dur) {
        Some(plan)
    } else {
        existing.cloned()
    }
}

pub async fn cloud_sync_project_episodes(
    project_path: &Path,
    episode_id: Option<i64>,
    refresh_score_plan: bool,
    refresh_subtitles: bool,
    proxy_url: Option<Url>,
) -> Result<CloudSyncEpisodeOutcome, EditorError> {
    let session_path = cloud_session_path()?;
    let cache_root = editor_data_root()?.join("cloud-cache");
    cloud_sync_project_episodes_inner(
        &session_path,
        &cache_root,
        project_path,
        episode_id,
        refresh_score_plan,
        refresh_subtitles,
        proxy_url.as_ref(),
        None,
        true,
    )
    .await
}

/// 后台异步同步专用：不直接覆盖磁盘工程文件，由调用方持状态锁校验活动工程与版本后再原子落盘。
pub async fn cloud_sync_project_episodes_staged(
    project_path: &Path,
    episode_id: Option<i64>,
    refresh_score_plan: bool,
    refresh_subtitles: bool,
    proxy_url: Option<Url>,
) -> Result<CloudSyncEpisodeOutcome, EditorError> {
    let session_path = cloud_session_path()?;
    let cache_root = editor_data_root()?.join("cloud-cache");
    cloud_sync_project_episodes_inner(
        &session_path,
        &cache_root,
        project_path,
        episode_id,
        refresh_score_plan,
        refresh_subtitles,
        proxy_url.as_ref(),
        None,
        false,
    )
    .await
}

#[allow(clippy::too_many_arguments, dead_code)]
async fn cloud_sync_project_episodes_at(
    session_path: &Path,
    cache_root: &Path,
    project_path: &Path,
    episode_id: Option<i64>,
    refresh_score_plan: bool,
    refresh_subtitles: bool,
    proxy_url: Option<&Url>,
    tools_override: Option<Arc<FfmpegTools>>,
) -> Result<CloudSyncEpisodeOutcome, EditorError> {
    cloud_sync_project_episodes_inner(
        session_path,
        cache_root,
        project_path,
        episode_id,
        refresh_score_plan,
        refresh_subtitles,
        proxy_url,
        tools_override,
        true,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn cloud_sync_project_episodes_inner(
    session_path: &Path,
    cache_root: &Path,
    project_path: &Path,
    episode_id: Option<i64>,
    refresh_score_plan: bool,
    refresh_subtitles: bool,
    proxy_url: Option<&Url>,
    tools_override: Option<Arc<FfmpegTools>>,
    persist_to_disk: bool,
) -> Result<CloudSyncEpisodeOutcome, EditorError> {
    let session = load_session_from(session_path)
        .ok_or_else(|| EditorError::new("AUTH_REQUIRED", 401, "请先登录慧梦云端账号"))?;
    let mut project = load_project(project_path)?;
    let Some(binding) = project.cloud_binding.clone() else {
        return Err(EditorError::invalid_input("当前工程未绑定云端分集"));
    };
    let scope = match binding.clip_scope.as_str() {
        "prefer_selected" => ClipScope::PreferSelected,
        _ => ClipScope::Selected,
    };
    let target_pairs: Vec<(i64, i64)> = binding
        .episode_ids
        .iter()
        .enumerate()
        .filter_map(|(i, &ep_id)| {
            if episode_id.is_some_and(|want| want != ep_id) {
                return None;
            }
            let ep_num = binding.episode_numbers.get(i).copied().unwrap_or((i + 1) as i64);
            Some((ep_id, ep_num))
        })
        .collect();
    if target_pairs.is_empty() {
        return Err(EditorError::invalid_input("未在当前工程绑定中找到目标分集"));
    }

    let existing_keys: HashSet<(String, String)> = project
        .primary_video_track()
        .map(|vt| {
            vt.clips
                .iter()
                .filter_map(|c| {
                    c.cloud_ref
                        .as_ref()
                        .map(|r| (r.draft_id.clone(), r.take_id.clone()))
                })
                .collect()
        })
        .unwrap_or_default();

    let mut new_entries: Vec<ResolvedBoardEntry> = Vec::new();
    let mut new_paths: HashMap<String, PathBuf> = HashMap::new();
    let cancel_flag = Arc::new(AtomicBool::new(false));
    let total_bytes = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let noop_progress: Arc<dyn Fn(CloudPullProgress) + Send + Sync> = Arc::new(|_| {});
    let multi_ep = target_pairs.len() > 1;
    let mut latest_board_fp: Option<String> = None;

    for (idx, (ep_id, ep_num)) in target_pairs.iter().enumerate() {
        let bp = format!("/api/v1/drama/episodes/{ep_id}/video-draft-take-board");
        let (_, board) =
            authed_get_json_at::<TakeBoardResponse>(session_path, &bp, proxy_url).await?;
        if let Some(fp) = board
            .delivery_fingerprint
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            latest_board_fp = Some(fp.to_string());
        }
        let resolved = resolve_board_clips(*ep_id, *ep_num, &board, scope, multi_ep);
        let filtered_entries: Vec<ResolvedBoardEntry> = resolved
            .entries
            .into_iter()
            .filter(|e| match e {
                ResolvedBoardEntry::Clip(c) => {
                    !existing_keys.contains(&(c.draft_id.clone(), c.take_id.clone()))
                }
                ResolvedBoardEntry::Skipped(_) => false,
            })
            .collect();
        if filtered_entries.is_empty() {
            continue;
        }
        let filtered_count = filtered_entries.len();
        let filtered_board = ResolvedEpisodeBoard {
            entries: filtered_entries,
            clip_count: filtered_count,
            skipped_count: 0,
        };
        let ep_meta = CloudEpisodeItem {
            id: *ep_id,
            episode_number: *ep_num,
            title: format!("第{ep_num}集"),
            status: String::new(),
            has_script: false,
            video_draft_count: 0,
            video_draft_selected_count: 0,
            video_draft_completed_count: 0,
            video_draft_downloadable_count: 0,
        };
        let (entries_out, paths_out, _) = download_episode_clips(
            session_path,
            &session.base_url,
            cache_root,
            binding.project_id,
            &ep_meta,
            scope,
            multi_ep,
            filtered_board,
            proxy_url,
            Arc::clone(&cancel_flag),
            idx + 1,
            target_pairs.len(),
            Arc::clone(&total_bytes),
            Arc::clone(&noop_progress),
        )
        .await?;
        new_entries.extend(entries_out);
        new_paths.extend(paths_out);
    }

    let mut added_clips = 0usize;
    let mut snapshot_taken = false;
    let ensure_snapshot = |proj: &mut ProjectFile, taken: &mut bool| {
        if !*taken {
            push_project_snapshot(proj, "云端增量同步");
            *taken = true;
        }
    };

    let tools = match tools_override {
        Some(t) => Some(t),
        None if !new_paths.is_empty() => Some(Arc::new(resolve_ffmpeg_tools()?)),
        None => resolve_ffmpeg_tools().ok().map(Arc::new),
    };

    if !new_paths.is_empty() {
        let ff = tools.clone().ok_or_else(|| {
            EditorError::invalid_input("未找到 FFmpeg，无法解析同步的新增视频片段")
        })?;
        let assets_map = probe_assets_map(ff, &new_entries, &new_paths).await?;
        let (inputs, _) =
            build_markers_and_clip_inputs(&new_entries, &assets_map, &HashMap::new(), multi_ep);
        if !inputs.is_empty() {
            let cur_count = project
                .primary_video_track()
                .map_or(0, |vt| vt.clips.len());
            if cur_count + inputs.len() > MAX_TRACK_CLIPS {
                return Err(EditorError::track_clip_limit("v1", cur_count + inputs.len()));
            }
            ensure_snapshot(&mut project, &mut snapshot_taken);
            let mut cursor = project.total_duration_ms();
            let mut seen_media: HashSet<String> = project
                .source_media
                .iter()
                .map(|m| m.media_id.clone())
                .collect();
            let mut next_clips: Vec<TrackClip> = Vec::with_capacity(inputs.len());
            let mut plans: Vec<Option<super::model::CloudFlashbackPlan>> =
                Vec::with_capacity(inputs.len());
            let mut asset_durations: Vec<u64> = Vec::with_capacity(inputs.len());
            for item in inputs {
                let (source_in_ms, dur) = resolve_clip_trim_window(
                    item.asset.duration_ms,
                    item.selection_start_ms,
                    item.selection_end_ms,
                );
                asset_durations.push(item.asset.duration_ms);
                plans.push(item.flashback_plan);
                let clip_id = stable_uuid(
                    &project.project_id,
                    &format!(
                        "sync_clip:{}:{}:{}",
                        item.cloud_ref.draft_id, item.cloud_ref.take_id, cursor
                    ),
                );
                next_clips.push(TrackClip {
                    clip_id,
                    media_id: item.asset.media_id.clone(),
                    label: item.label,
                    start_ms: cursor,
                    duration_ms: dur,
                    source_in_ms,
                    speed: 1.0,
                    volume: 1.0,
                    muted: false,
                    locked: false,
                    fade_in_ms: 0,
                    fade_out_ms: 0,
                    flip_horizontal: false,
                    rotation: 0,
                    cloud_ref: Some(item.cloud_ref),
                    transition: None,
                    transition_duration_ms: None,
                    visual_effect: None,
                    flashback_spans: None,
                });
                cursor = cursor.saturating_add(dur);
                if seen_media.insert(item.asset.media_id.clone()) {
                    project.source_media.push(item.asset);
                }
            }
            let prev_tail = project
                .primary_video_track()
                .and_then(|vt| vt.clips.last().cloned());
            super::model::apply_cloud_flashback_and_transitions_with_prev(
                &mut next_clips,
                &plans,
                &asset_durations,
                prev_tail.as_ref(),
            );
            added_clips = next_clips.len();
            if let Some(vt) = project.primary_video_track_mut() {
                vt.clips.extend(next_clips);
            }
        }
    }

    let mut updated_subtitles = false;
    if refresh_subtitles || (project.subtitles.is_empty() && added_clips > 0) {
        let mut merged_sub_bundle = super::subtitles::DraftCueBundle::default();
        for (ep_id, _) in &target_pairs {
            let b = fetch_episode_subtitle_bundle_at(session_path, *ep_id, proxy_url).await;
            merged_sub_bundle.merge_from(b);
        }
        if !merged_sub_bundle.is_empty() {
            let tools_sub = tools.clone();
            let proj_clone = project.clone();
            let cues = tokio::task::spawn_blocking(move || {
                let (cues, _, _) = super::subtitles::project_draft_cues_to_project(
                    &proj_clone,
                    &merged_sub_bundle,
                    tools_sub.as_deref(),
                    true,
                    &[],
                );
                cues
            })
            .await
            .map_err(|e| EditorError::io_error(format!("同步云端字幕异常: {e}")))?;
            if !cues.is_empty() {
                ensure_snapshot(&mut project, &mut snapshot_taken);
                project.subtitles = cues;
                project.packaging.subtitle_enabled = true;
                updated_subtitles = true;
            }
        }
    }

    let mut updated_score_plan = false;
    let mut updated_project_score = false;
    let mut updated_composition_settings = false;
    if refresh_score_plan || project.score_plan.is_none() {
        let total_dur = project.total_duration_ms();
        let mut merged_cues: Vec<super::model::ScoreCue> = Vec::new();
        let mut incoming_ps: Option<super::model::ProjectScore> = None;
        let mut ep_bounds: HashMap<i64, (u64, u64)> = HashMap::new();
        if let Some(vt) = project.primary_video_track() {
            for clip in &vt.clips {
                if let Some(ref cr) = clip.cloud_ref {
                    let end = clip.end_ms();
                    ep_bounds
                        .entry(cr.episode_id)
                        .and_modify(|(s, e)| {
                            *s = (*s).min(clip.start_ms);
                            *e = (*e).max(end);
                        })
                        .or_insert((clip.start_ms, end));
                }
            }
        }
        let mut merged_sync = EpisodeCompositionSync::default();
        for (ep_id, _) in &target_pairs {
            let comp_sync =
                fetch_episode_composition_score_at(session_path, binding.project_id, *ep_id, proxy_url)
                    .await;
            let maybe_plan = comp_sync.score_plan.clone();
            let maybe_ps = comp_sync.project_score.clone();
            let remapped = remap_time_jumps_to_local(
                &comp_sync.time_jumps,
                &comp_sync.cloud_clip_refs,
                &project,
                Some(*ep_id),
            );
            merge_remapped_time_jumps(&mut merged_sync.time_jumps, remapped);
            if let Some(ref ep_preset) = comp_sync.ending_preset {
                if ep_preset.enabled || merged_sync.ending_preset.is_none() {
                    merged_sync.ending_preset = Some(ep_preset.clone());
                    if comp_sync.ending_sfx_url.is_some() {
                        merged_sync.ending_sfx_url = comp_sync.ending_sfx_url.clone();
                    }
                }
            }
            if merged_sync.subtitle_display_replace_preset.is_none() {
                merged_sync.subtitle_display_replace_preset =
                    comp_sync.subtitle_display_replace_preset.clone();
            }
            if merged_sync.subtitle_display_replacements.is_none() {
                merged_sync.subtitle_display_replacements =
                    comp_sync.subtitle_display_replacements.clone();
            }
            if merged_sync.subtitle_anchor_lock.is_none() {
                merged_sync.subtitle_anchor_lock = comp_sync.subtitle_anchor_lock;
            }
            if merged_sync.bgm_seamless_non_overlap.is_none() {
                merged_sync.bgm_seamless_non_overlap = comp_sync.bgm_seamless_non_overlap;
            }
            if incoming_ps.is_none() {
                incoming_ps = maybe_ps;
            }
            if let Some(mut sp) = maybe_plan {
                let (ep_start, ep_end) = ep_bounds.get(ep_id).copied().unwrap_or((0, total_dur));
                let span = ep_end.saturating_sub(ep_start);
                for mut cue in sp.cues.drain(..) {
                    if span > 0 && cue.start_ms >= span {
                        continue;
                    }
                    cue.start_ms = ep_start.saturating_add(cue.start_ms);
                    cue.end_ms = ep_start.saturating_add(if span > 0 {
                        cue.end_ms.min(span)
                    } else {
                        cue.end_ms
                    });
                    if cue.end_ms > cue.start_ms && merged_cues.len() < 100 {
                        if cue.local_source.is_none() {
                            cue.local_source = Some("cloud_sync".to_string());
                        }
                        merged_cues.push(cue);
                    }
                }
            }
        }
        let has_local_ending_sfx = project
            .ending_preset
            .as_ref()
            .and_then(|e| e.ending_sfx_path.as_deref())
            .is_some_and(|s| !s.trim().is_empty());
        if !has_local_ending_sfx
            && merged_sync
                .ending_preset
                .as_ref()
                .is_some_and(|e| e.enabled && e.ending_sfx_path.is_none())
        {
            if let Some(ref sfx_url) = merged_sync.ending_sfx_url {
                if let Some(path) = download_ending_sfx_to_cache_at(
                    session_path,
                    cache_root,
                    binding.project_id,
                    sfx_url,
                    proxy_url,
                )
                .await
                {
                    if let Some(ref mut ep_preset) = merged_sync.ending_preset {
                        ep_preset.ending_sfx_path = Some(dunce::simplified(&path).display().to_string());
                    }
                }
            }
        }
        let settings_changed = {
            let mut probe = project.clone();
            apply_composition_settings_to_project(&mut probe, &merged_sync, refresh_score_plan)
        };
        if settings_changed {
            ensure_snapshot(&mut project, &mut snapshot_taken);
            apply_composition_settings_to_project(&mut project, &merged_sync, refresh_score_plan);
            updated_composition_settings = true;
        }
        if !merged_cues.is_empty() {
            merged_cues.sort_by_key(|c| (c.start_ms, c.end_ms));
            let incoming_plan = super::model::ScorePlan {
                cues: merged_cues,
                source_key: String::new(),
                materialized: Some(false),
                created_track_ids: None,
            };
            if let Some(merged) =
                merge_synced_score_plan(project.score_plan.as_ref(), incoming_plan, total_dur, &project)
            {
                let changed = project
                    .score_plan
                    .as_ref()
                    .map_or(true, |prev| prev.cues != merged.cues);
                if changed {
                    ensure_snapshot(&mut project, &mut snapshot_taken);
                    project.score_plan = Some(merged);
                    updated_score_plan = true;
                }
            }
        }
        if let Some(ps) = incoming_ps {
            if project.project_score.as_ref() != Some(&ps) {
                ensure_snapshot(&mut project, &mut snapshot_taken);
                project.project_score = Some(ps);
                updated_project_score = true;
            }
        }
    }

    let sync_ep_ids: Vec<i64> = target_pairs.iter().map(|(id, _)| *id).collect();
    if let Some((ctx, portraits)) = fetch_editing_context_at(
        session_path,
        cache_root,
        binding.project_id,
        &sync_ep_ids,
        proxy_url,
    )
    .await
    {
        let mut probe = project.clone();
        if apply_editing_context_to_project(&mut probe, &ctx, &portraits) {
            ensure_snapshot(&mut project, &mut snapshot_taken);
            apply_editing_context_to_project(&mut project, &ctx, &portraits);
        }
    }

    if let Some(ref mut b) = project.cloud_binding {
        b.pulled_at = now_iso();
        if !multi_ep {
            if let Some(fp) = latest_board_fp {
                b.delivery_fingerprint = Some(fp);
            }
        }
    }
    if snapshot_taken {
        project.revision = project.revision.saturating_add(1);
    }
    project.touch();
    if persist_to_disk {
        save_project_atomic(project_path, &project)?;
    }

    let mut parts: Vec<String> = Vec::new();
    if added_clips > 0 {
        parts.push(format!("新增 {added_clips} 段分镜"));
    }
    if updated_score_plan {
        parts.push("已刷新配乐决策".to_string());
    }
    if updated_project_score {
        parts.push("已更新全剧定调".to_string());
    }
    if updated_composition_settings {
        parts.push("已同步剪辑结构与封装参数".to_string());
    }
    if updated_subtitles {
        parts.push("已刷新台词字幕".to_string());
    }
    let message = if parts.is_empty() {
        "云端内容已是最新，无需更新".to_string()
    } else {
        format!("同步完成：{}", parts.join(" · "))
    };
    Ok(CloudSyncEpisodeOutcome {
        project,
        added_clips,
        updated_subtitles,
        updated_score_plan,
        updated_project_score,
        message,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;
    use std::sync::Mutex;
    use tempfile::TempDir;

    fn sample_board() -> TakeBoardResponse {
        serde_json::from_value(json!({
            "episode_id": 101,
            "total": 3,
            "selected_count": 1,
            "downloadable_count": 1,
            "items": [
                {
                    "draft_id": "d_retired",
                    "status": "retired",
                    "scene_position": 0,
                    "position": 0,
                    "selection": null,
                    "candidates": [{"id": "t0", "take_id": "t0", "status": "ready", "video_url": "/v0.mp4"}]
                },
                {
                    "draft_id": "d1",
                    "status": "active",
                    "scene_position": 0,
                    "position": 0,
                    "selection": {"id": "s1", "take_id": "t1_sel", "start_ms": 200, "end_ms": 3200},
                    "candidates": [
                        {"id": "t1_new", "take_id": "t1_new", "status": "ready", "video_url": "/api/v1/drama/projects/1/media/11/content?token=abc"},
                        {"id": "t1_sel", "take_id": "t1_sel", "status": "ready", "video_url": "/api/v1/drama/projects/1/media/10/content?token=def", "media_id": 10, "sha256": "deadbeef"}
                    ]
                },
                {
                    "draft_id": "d2",
                    "status": "active",
                    "scene_position": 0,
                    "position": 1,
                    "selection": null,
                    "candidates": [
                        {"id": "t2_fail", "take_id": "t2_fail", "status": "failed", "video_url": null},
                        {"id": "t2_ok", "take_id": "t2_ok", "status": "ready", "video_url": "/api/v1/drama/projects/1/media/20/content?token=ghi", "media_id": 20}
                    ]
                },
                {
                    "draft_id": "d3",
                    "status": "active",
                    "scene_position": 1,
                    "position": 0,
                    "selection": null,
                    "candidates": []
                }
            ]
        })).unwrap()
    }

    #[test]
    fn normalizes_base_url_safely() {
        assert_eq!(normalize_base_url("").unwrap(), DEFAULT_CLOUD_BASE_URL);
        assert_eq!(
            normalize_base_url("https://tapxflow.com/").unwrap(),
            "https://tapxflow.com"
        );
        assert_eq!(
            normalize_base_url("http://localhost:5011/").unwrap(),
            "http://localhost:5011"
        );
        assert_eq!(
            normalize_base_url("http://127.0.0.1:5011").unwrap(),
            "http://127.0.0.1:5011"
        );
        assert!(normalize_base_url("http://tapxflow.com").is_err());
        assert!(normalize_base_url("https://user:pass@tapxflow.com").is_err());
        assert!(normalize_base_url("https://tapxflow.com/api").is_err());
        assert!(normalize_base_url("https://tapxflow.com?a=1").is_err());
        assert!(normalize_base_url("ftp://localhost:21").is_err());
    }

    #[test]
    fn resolves_board_clips_by_scope_and_order() {
        let board = sample_board();
        let selected_only = resolve_board_clips(101, 1, &board, ClipScope::Selected, false);
        assert_eq!(selected_only.clip_count, 1);
        assert_eq!(selected_only.skipped_count, 2);
        match &selected_only.entries[0] {
            ResolvedBoardEntry::Clip(c) => {
                assert_eq!(c.draft_id, "d1");
                assert_eq!(c.take_id, "t1_sel");
                assert_eq!(c.label, "S01-01");
                assert_eq!(c.selection_start_ms, Some(200));
                assert_eq!(c.selection_end_ms, Some(3200));
                assert!(c.from_selection);
            }
            _ => panic!("expected clip"),
        }
        match &selected_only.entries[1] {
            ResolvedBoardEntry::Skipped(s) => assert_eq!(s.reason, "unselected"),
            _ => panic!("expected skipped"),
        }

        let prefer = resolve_board_clips(101, 2, &board, ClipScope::PreferSelected, true);
        assert_eq!(prefer.clip_count, 2);
        assert_eq!(prefer.skipped_count, 1);
        match &prefer.entries[1] {
            ResolvedBoardEntry::Clip(c) => {
                assert_eq!(c.draft_id, "d2");
                assert_eq!(c.take_id, "t2_ok");
                assert_eq!(c.label, "E02 S01-02");
                assert_eq!(c.selection_start_ms, None);
                assert!(!c.from_selection);
            }
            _ => panic!("expected fallback clip"),
        }
        match &prefer.entries[2] {
            ResolvedBoardEntry::Skipped(s) => assert_eq!(s.reason, "missing"),
            _ => panic!("expected missing"),
        }
    }

    #[test]
    fn build_markers_and_project_roundtrip_contains_no_tokens() {
        let board = sample_board();
        let resolved = resolve_board_clips(101, 1, &board, ClipScope::PreferSelected, false);
        let mut map = HashMap::new();
        for entry in &resolved.entries {
            if let ResolvedBoardEntry::Clip(c) = entry {
                map.insert(
                    c.draft_id.clone(),
                    (
                        MediaAsset {
                            media_id: format!("med_{}", c.draft_id),
                            path: format!("/tmp/{}.mp4", c.draft_id),
                            duration_ms: 5000,
                            width: 1080,
                            height: 1920,
                            fps: 25.0,
                            has_audio: true,
                            size_bytes: 1024,
                            sha256_prefix: "abcd1234".into(),
                            preview: None,
                        },
                        c.clone(),
                    ),
                );
            }
        }
        let (inputs, markers) = build_markers_and_clip_inputs(&resolved.entries, &map, &HashMap::new(), false);
        assert_eq!(inputs.len(), 2);
        assert_eq!(markers.len(), 1);
        assert!(markers[0].label.contains("缺失：S02-01"));

        let binding = CloudBinding {
            base_url: "https://tapxflow.com".into(),
            project_id: 9,
            project_title: "测试剧".into(),
            episode_ids: vec![101],
            episode_numbers: vec![1],
            clip_scope: "prefer_selected".into(),
            pulled_at: now_iso(),
            delivery_fingerprint: None,
        };
        let proj = init_project_from_cloud_clips("测试剧 · 第1集".into(), inputs, markers, binding).unwrap();
        let json_str = serde_json::to_string(&proj).unwrap();
        assert!(!json_str.contains("?token="));
        assert!(!json_str.contains("access_token"));
        assert!(!json_str.contains("refresh_token"));
        assert_eq!(proj.tracks[0].clips[0].source_in_ms, 200);
        assert_eq!(proj.tracks[0].clips[0].duration_ms, 3000);
        assert_eq!(proj.tracks[0].clips[1].start_ms, 3000);
        assert_eq!(proj.tracks[0].clips[1].duration_ms, 5000);
        let reloaded: ProjectFile = serde_json::from_str(&json_str).unwrap();
        assert_eq!(reloaded.cloud_binding.unwrap().project_id, 9);
    }

    #[derive(Debug)]
    struct RecordedReq {
        method: String,
        target: String,
        headers: HashMap<String, String>,
        body: String,
    }

    fn spawn_mock_server(
        handler: impl Fn(&RecordedReq) -> (u16, &'static str, Vec<(String, String)>, Vec<u8>)
            + Send
            + Sync
            + 'static,
    ) -> (String, Arc<Mutex<Vec<RecordedReq>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let rec_clone = Arc::clone(&recorded);
        let handler = Arc::new(handler);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                    continue;
                }
                let mut parts = req_line.split_whitespace();
                let method = parts.next().unwrap_or("").to_string();
                let target = parts.next().unwrap_or("").to_string();
                let mut headers = HashMap::new();
                let mut content_len = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" || line == "\n"
                    {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':') {
                        let key = k.trim().to_ascii_lowercase();
                        let val = v.trim().to_string();
                        if key == "content-length" {
                            content_len = val.parse().unwrap_or(0);
                        }
                        headers.insert(key, val);
                    }
                }
                let mut body_buf = vec![0u8; content_len];
                if content_len > 0 {
                    let _ = reader.read_exact(&mut body_buf);
                }
                let rec = RecordedReq {
                    method,
                    target,
                    headers,
                    body: String::from_utf8_lossy(&body_buf).to_string(),
                };
                let (status, ct, extra_headers, resp_body) = handler(&rec);
                rec_clone.lock().unwrap().push(rec);
                let mut out = stream;
                let reason = match status {
                    200 => "OK",
                    206 => "Partial Content",
                    401 => "Unauthorized",
                    403 => "Forbidden",
                    _ => "Error",
                };
                let mut head = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n",
                    resp_body.len()
                );
                for (k, v) in extra_headers {
                    head.push_str(&format!("{k}: {v}\r\n"));
                }
                head.push_str("\r\n");
                let _ = out.write_all(head.as_bytes());
                let _ = out.write_all(&resp_body);
                let _ = out.flush();
            }
        });
        (format!("http://127.0.0.1:{port}"), recorded)
    }

    #[tokio::test]
    async fn login_refresh_and_user_agent_fingerprint_work() {
        let proj_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let proj_calls_h = Arc::clone(&proj_calls);
        let (base_url, recorded) = spawn_mock_server(move |req| {
            if req.target == "/api/v1/auth/login" {
                let body = json!({
                    "access_token": "tok_old",
                    "refresh_token": "ref_1",
                    "token_type": "bearer",
                    "user": {"id": 7, "username": "ruoshui", "email": "r@example.com"}
                })
                .to_string()
                .into_bytes();
                return (200, "application/json", vec![], body);
            }
            if req.target == "/api/v1/auth/refresh" {
                let body = json!({
                    "access_token": "tok_new",
                    "refresh_token": "ref_2",
                    "token_type": "bearer",
                    "user": {"id": 7, "username": "ruoshui", "email": "r@example.com"}
                })
                .to_string()
                .into_bytes();
                return (200, "application/json", vec![], body);
            }
            if req.target.starts_with("/api/v1/drama/projects?") {
                let n = proj_calls_h.fetch_add(1, Ordering::Relaxed);
                if n == 0 {
                    return (
                        401,
                        "application/json",
                        vec![],
                        br#"{"detail":"expired"}"#.to_vec(),
                    );
                }
                assert_eq!(
                    req.headers.get("authorization").map(String::as_str),
                    Some("Bearer tok_new")
                );
                let body = json!({
                    "items": [{"id": 12, "title": "测试短剧", "aspect_ratio": "9:16", "status": "active"}],
                    "total": 1,
                    "page": 1,
                    "page_size": 20
                })
                .to_string()
                .into_bytes();
                return (200, "application/json", vec![], body);
            }
            (404, "application/json", vec![], b"{}".to_vec())
        });

        let tmp = TempDir::new().unwrap();
        let sess_path = cloud_session_path_in(tmp.path());
        if cfg!(feature = "commercial-gui") {
            let err = login_with_password_at(&sess_path, &base_url, "ruoshui", "secret", None)
                .await
                .unwrap_err();
            assert_eq!(err.status, 404);
            let reqs = recorded.lock().unwrap();
            assert_eq!(reqs.len(), 1);
            assert_eq!(reqs[0].target, "/api/v1/desktop/auth/login");
            return;
        }
        let status = login_with_password_at(&sess_path, &base_url, "ruoshui", "secret", None)
            .await
            .unwrap();
        assert!(status.logged_in);
        let status_json = serde_json::to_string(&status).unwrap();
        assert!(!status_json.contains("tok_old"));
        assert!(!status_json.contains("ref_1"));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&sess_path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }

        let page = cloud_list_projects_at(&sess_path, 1, 20, None, None)
            .await
            .unwrap();
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].title, "测试短剧");

        let reqs = recorded.lock().unwrap();
        let desk_req = reqs
            .iter()
            .find(|r| r.target == "/api/v1/desktop/auth/login")
            .expect("desktop login attempted first");
        assert!(desk_req.body.contains("device_id_hash"));
        let login_req = reqs
            .iter()
            .find(|r| r.target == "/api/v1/auth/login")
            .expect("fallback legacy login");
        let refresh_req = reqs
            .iter()
            .find(|r| r.target == "/api/v1/auth/refresh")
            .expect("refresh request");
        assert_eq!(login_req.method, "POST");
        assert_eq!(login_req.headers.get("user-agent").unwrap(), CLOUD_USER_AGENT);
        assert_eq!(refresh_req.headers.get("user-agent").unwrap(), CLOUD_USER_AGENT);
        assert!(login_req.body.contains("username=ruoshui"));
        assert!(login_req.body.contains("password=secret"));
    }

    #[tokio::test]
    async fn resumable_download_cache_hit_and_ticket_expiry_retry() {
        let full_payload = b"0123456789abcdefghijklmnopqrstuvwxyz".to_vec();
        let mut hasher = Sha256::new();
        hasher.update(&full_payload);
        let expected_sha = hex::encode(hasher.finalize());
        let payload_h = full_payload.clone();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_h = Arc::clone(&hits);

        let (base_url, recorded) = spawn_mock_server(move |req| {
            if req.target.starts_with("/expired.mp4") {
                return (403, "application/json", vec![], br#"{"detail":"expired"}"#.to_vec());
            }
            if req.target.starts_with("/video.mp4") {
                hits_h.fetch_add(1, Ordering::Relaxed);
                if let Some(range) = req.headers.get("range") {
                    if let Some(start_str) = range.strip_prefix("bytes=").and_then(|s| s.strip_suffix('-')) {
                        if let Ok(start) = start_str.parse::<usize>() {
                            let slice = payload_h[start..].to_vec();
                            let cr = format!("bytes {start}-{}/{}", payload_h.len() - 1, payload_h.len());
                            return (206, "video/mp4", vec![("Content-Range".into(), cr)], slice);
                        }
                    }
                }
                return (200, "video/mp4", vec![], payload_h.clone());
            }
            (404, "application/json", vec![], b"{}".to_vec())
        });

        let tmp = TempDir::new().unwrap();
        let expired_clip = PlannedCloudClip {
            episode_id: 1,
            episode_number: 1,
            draft_id: "d1".into(),
            take_id: "take_abc".into(),
            media_id: Some(42),
            scene_position: 0,
            position: 0,
            label: "S01-01".into(),
            video_url: "/expired.mp4".into(),
            sha256: Some(expected_sha.clone()),
            selection_start_ms: None,
            selection_end_ms: None,
            from_selection: true,
            flashback_plan: None,
        };
        let cancel = AtomicBool::new(false);
        let res = download_clip_to_cache(&base_url, tmp.path(), 5, &expired_clip, None, &cancel, |_| {})
            .await
            .unwrap();
        assert!(matches!(res, DownloadOutcome::TicketExpired));

        // Seed partial .part file to exercise 206 resume.
        let mut clip = expired_clip;
        clip.video_url = "/video.mp4".into();
        let final_path = cache_path_for_clip(tmp.path(), &base_url, 5, &clip);
        fs::create_dir_all(final_path.parent().unwrap()).unwrap();
        fs::write(final_path.with_extension("mp4.part"), &full_payload[..10]).unwrap();

        let res2 = download_clip_to_cache(&base_url, tmp.path(), 5, &clip, None, &cancel, |_| {})
            .await
            .unwrap();
        match res2 {
            DownloadOutcome::Downloaded { path, bytes, cached } => {
                assert!(!cached);
                assert_eq!(bytes, full_payload.len() as u64);
                assert_eq!(fs::read(&path).unwrap(), full_payload);
            }
            _ => panic!("expected downloaded"),
        }
        assert_eq!(hits.load(Ordering::Relaxed), 1);

        // Cache hit should skip HTTP entirely.
        let res3 = download_clip_to_cache(&base_url, tmp.path(), 5, &clip, None, &cancel, |_| {})
            .await
            .unwrap();
        assert!(matches!(res3, DownloadOutcome::Downloaded { cached: true, .. }));
        assert_eq!(hits.load(Ordering::Relaxed), 1);

        // Verify Range header was sent and no Authorization leaked on media download.
        let reqs = recorded.lock().unwrap();
        assert_eq!(reqs[1].headers.get("range").map(String::as_str), Some("bytes=10-"));
        assert!(!reqs[1].headers.contains_key("authorization"));
    }

    #[tokio::test]
    async fn episode_download_refreshes_board_once_on_ticket_expiry() {
        let board_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let board_hits_h = Arc::clone(&board_hits);
        let payload = b"fresh-video-bytes".to_vec();
        let payload_h = payload.clone();
        let (base_url, _) = spawn_mock_server(move |req| {
            if req.target == "/api/v1/drama/episodes/101/video-draft-take-board" {
                let n = board_hits_h.fetch_add(1, Ordering::Relaxed);
                let vurl = if n == 0 { "/v_fresh.mp4" } else { "/v_fresh.mp4" };
                let body = json!({
                    "episode_id": 101,
                    "items": [{
                        "draft_id": "d1",
                        "status": "active",
                        "scene_position": 0,
                        "position": 0,
                        "selection": {"id": "s1", "take_id": "t1"},
                        "candidates": [{"id": "t1", "take_id": "t1", "status": "ready", "video_url": vurl, "media_id": 99}]
                    }]
                }).to_string().into_bytes();
                return (200, "application/json", vec![], body);
            }
            if req.target == "/v_expired.mp4" {
                return (403, "application/json", vec![], br#"{"detail":"expired"}"#.to_vec());
            }
            if req.target == "/v_fresh.mp4" {
                return (200, "video/mp4", vec![], payload_h.clone());
            }
            (404, "application/json", vec![], b"{}".to_vec())
        });

        let tmp = TempDir::new().unwrap();
        let sess_path = cloud_session_path_in(tmp.path());
        save_session_atomic(
            &sess_path,
            &CloudSession {
                base_url: base_url.clone(),
                access_token: "tok".into(),
                refresh_token: "ref".into(),
                user: CloudUser {
                    id: 1,
                    username: "ruoshui".into(),
                    email: "r@example.com".into(),
                    full_name: None,
                    avatar_url: None,
                },
                saved_at: now_iso(),
                device_id: None,
                device_id_hash: None,
                device_secret: None,
            },
        )
        .unwrap();
        let ep = CloudEpisodeItem {
            id: 101,
            episode_number: 1,
            title: "第1集".into(),
            status: "ready".into(),
            has_script: true,
            video_draft_count: 1,
            video_draft_selected_count: 1,
            video_draft_completed_count: 1,
            video_draft_downloadable_count: 1,
        };
        let initial = ResolvedEpisodeBoard {
            entries: vec![ResolvedBoardEntry::Clip(PlannedCloudClip {
                episode_id: 101,
                episode_number: 1,
                draft_id: "d1".into(),
                take_id: "t1".into(),
                media_id: Some(99),
                scene_position: 0,
                position: 0,
                label: "S01-01".into(),
                video_url: "/v_expired.mp4".into(),
                sha256: None,
                selection_start_ms: None,
                selection_end_ms: None,
                from_selection: true,
                flashback_plan: None,
            })],
            clip_count: 1,
            skipped_count: 0,
        };
        let (_, paths, cached_n) = download_episode_clips(
            &sess_path,
            &base_url,
            tmp.path(),
            1,
            &ep,
            ClipScope::Selected,
            false,
            initial,
            None,
            Arc::new(AtomicBool::new(false)),
            1,
            1,
            Arc::new(std::sync::atomic::AtomicU64::new(0)),
            Arc::new(|_| {}),
        )
        .await
        .unwrap();
        assert_eq!(board_hits.load(Ordering::Relaxed), 1);
        assert_eq!(cached_n, 0);
        assert_eq!(fs::read(paths.get("d1").unwrap()).unwrap(), payload);
    }

    #[test]
    fn build_https_client_succeeds_with_ring_provider() {
        let client = build_http_client("https://tapxflow.com", None, 10);
        assert!(client.is_ok());
    }

    #[test]
    fn deserializes_null_fields_cleanly() {
        let proj: CloudProjectItem = serde_json::from_value(json!({
            "id": 7,
            "title": "空字段测试",
            "aspect_ratio": null,
            "project_kind": null,
            "status": null
        }))
        .unwrap();
        assert_eq!(proj.aspect_ratio, "9:16");
        assert_eq!(proj.project_kind, "linear");
        assert_eq!(proj.status, "");

        let ep: CloudEpisodeItem = serde_json::from_value(json!({
            "id": 9,
            "episode_number": 1,
            "title": null,
            "status": null,
            "has_script": null,
            "video_draft_count": null,
            "video_draft_selected_count": null,
            "video_draft_completed_count": null,
            "video_draft_downloadable_count": null
        }))
        .unwrap();
        assert_eq!(ep.title, "");
        assert_eq!(ep.video_draft_count, 0);

        let board: TakeBoardResponse = serde_json::from_value(json!({
            "episode_id": 9,
            "items": [{
                "draft_id": "d1",
                "status": "active",
                "scene_position": null,
                "position": null,
                "candidates": null
            }],
            "total": null,
            "selected_count": null,
            "downloadable_count": null
        }))
        .unwrap();
        assert_eq!(board.items[0].scene_position, 0);
        assert!(board.items[0].candidates.is_empty());
    }

    #[test]
    fn cache_path_isolates_hosts() {
        let root = Path::new("/tmp/hm-cache");
        let clip = PlannedCloudClip {
            episode_id: 1,
            episode_number: 1,
            draft_id: "d1".into(),
            take_id: "t1".into(),
            media_id: Some(99),
            scene_position: 0,
            position: 0,
            label: "S01-01".into(),
            video_url: "/v.mp4".into(),
            sha256: None,
            selection_start_ms: None,
            selection_end_ms: None,
            from_selection: true,
            flashback_plan: None,
        };
        let prod = cache_path_for_clip(root, "https://tapxflow.com", 10, &clip);
        let local = cache_path_for_clip(root, "http://localhost:5011", 10, &clip);
        assert_ne!(prod, local);
        assert!(prod.to_string_lossy().contains("tapxflow_com"));
        assert!(local.to_string_lossy().contains("localhost_5011"));
    }

    #[tokio::test]
    async fn concurrent_duplicate_media_downloads_once() {
        let payload = b"shared-media-bytes-0123456789".to_vec();
        let mut hasher = Sha256::new();
        hasher.update(&payload);
        let expected_sha = hex::encode(hasher.finalize());
        let payload_h = payload.clone();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_h = Arc::clone(&hits);

        let (base_url, _) = spawn_mock_server(move |req| {
            if req.target == "/shared.mp4" {
                hits_h.fetch_add(1, Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(60));
                return (200, "video/mp4", vec![], payload_h.clone());
            }
            (404, "application/json", vec![], b"{}".to_vec())
        });

        let tmp = TempDir::new().unwrap();
        let sess_path = cloud_session_path_in(tmp.path());
        let ep = CloudEpisodeItem {
            id: 201,
            episode_number: 1,
            title: "第1集".into(),
            status: "ready".into(),
            has_script: true,
            video_draft_count: 2,
            video_draft_selected_count: 2,
            video_draft_completed_count: 2,
            video_draft_downloadable_count: 2,
        };
        let make_clip = |draft_id: &str, pos: i64| {
            ResolvedBoardEntry::Clip(PlannedCloudClip {
                episode_id: 201,
                episode_number: 1,
                draft_id: draft_id.into(),
                take_id: "take_shared".into(),
                media_id: Some(777),
                scene_position: 0,
                position: pos,
                label: format!("S01-0{}", pos + 1),
                video_url: "/shared.mp4".into(),
                sha256: Some(expected_sha.clone()),
                selection_start_ms: None,
                selection_end_ms: None,
                from_selection: true,
                flashback_plan: None,
            })
        };
        let initial = ResolvedEpisodeBoard {
            entries: vec![make_clip("d1", 0), make_clip("d2", 1)],
            clip_count: 2,
            skipped_count: 0,
        };
        let (_, paths, cached_n) = download_episode_clips(
            &sess_path,
            &base_url,
            tmp.path(),
            1,
            &ep,
            ClipScope::Selected,
            false,
            initial,
            None,
            Arc::new(AtomicBool::new(false)),
            1,
            1,
            Arc::new(std::sync::atomic::AtomicU64::new(0)),
            Arc::new(|_| {}),
        )
        .await
        .unwrap();
        assert_eq!(hits.load(Ordering::Relaxed), 1);
        assert_eq!(cached_n, 0);
        assert_eq!(paths.get("d1"), paths.get("d2"));
        assert_eq!(fs::read(paths.get("d1").unwrap()).unwrap(), payload);
    }

    #[test]
    fn trim_window_edge_case_stays_aligned_between_markers_and_clips() {
        let clip = PlannedCloudClip {
            episode_id: 1,
            episode_number: 1,
            draft_id: "d1".into(),
            take_id: "t1".into(),
            media_id: Some(1),
            scene_position: 0,
            position: 0,
            label: "S01-01".into(),
            video_url: "/v.mp4".into(),
            sha256: None,
            selection_start_ms: Some(4980),
            selection_end_ms: Some(5100),
            from_selection: true,
            flashback_plan: None,
        };
        let skip = SkippedCloudClip {
            episode_id: 1,
            episode_number: 1,
            draft_id: "d2".into(),
            scene_position: 0,
            position: 1,
            label: "S01-02".into(),
            reason: "missing",
        };
        let entries = vec![
            ResolvedBoardEntry::Clip(clip.clone()),
            ResolvedBoardEntry::Skipped(skip),
        ];
        let mut map = HashMap::new();
        map.insert(
            "d1".into(),
            (
                MediaAsset {
                    media_id: "m1".into(),
                    path: "/tmp/m1.mp4".into(),
                    duration_ms: 5000,
                    width: 1080,
                    height: 1920,
                    fps: 25.0,
                    has_audio: true,
                    size_bytes: 1024,
                    sha256_prefix: "abcd".into(),
                    preview: None,
                },
                clip,
            ),
        );
        let (inputs, markers) =
            build_markers_and_clip_inputs(&entries, &map, &HashMap::new(), false);
        let binding = CloudBinding {
            base_url: "https://tapxflow.com".into(),
            project_id: 1,
            project_title: "边界测试".into(),
            episode_ids: vec![1],
            episode_numbers: vec![1],
            clip_scope: "selected".into(),
            pulled_at: now_iso(),
            delivery_fingerprint: None,
        };
        let proj =
            init_project_from_cloud_clips("边界测试".into(), inputs, markers, binding).unwrap();
        assert_eq!(proj.tracks[0].clips[0].source_in_ms, 0);
        assert_eq!(proj.tracks[0].clips[0].duration_ms, 5000);
        assert_eq!(proj.markers[0].at_ms, proj.tracks[0].clips[0].end_ms());
    }

    #[test]
    fn resolve_huimeng_auth_in_respects_priority_and_cross_origin_guard() {
        let tmp = TempDir::new().unwrap();
        let sess_path = cloud_session_path_in(tmp.path());
        let home = tmp.path().join("home");
        let hm_dir = home.join(".huimeng");
        fs::create_dir_all(hm_dir.join("profiles/work")).unwrap();
        fs::write(hm_dir.join("active-profile.json"), r#"{"name":"work"}"#).unwrap();
        fs::write(
            hm_dir.join("profiles/work/credentials.json"),
            r#"{"base_url":"https://cli.example.com","api_key":"hm_sk_cli"}"#,
        )
        .unwrap();

        // No session, matching CLI credentials -> CliApiKey
        let cli = resolve_huimeng_auth_in(Some(&sess_path), Some(&home), None, None);
        assert_eq!(cli.kind, HuimengAuthKind::CliApiKey);
        assert_eq!(cli.base_url, "https://cli.example.com");
        assert_eq!(cli.current_bearer().as_deref(), Some("hm_sk_cli"));

        // HUIMENG_BASE_URL mismatch -> do not leak stored CLI key to different origin
        let mismatch = resolve_huimeng_auth_in(
            Some(&sess_path),
            Some(&home),
            Some("https://other.example.com/"),
            None,
        );
        assert_eq!(mismatch.kind, HuimengAuthKind::None);
        assert_eq!(mismatch.base_url, "https://other.example.com");
        assert!(mismatch.current_bearer().is_none());

        // Account session beats CLI credentials
        save_session_atomic(
            &sess_path,
            &CloudSession {
                base_url: "https://acct.example.com".into(),
                access_token: "jwt-1".into(),
                refresh_token: "ref-1".into(),
                user: CloudUser {
                    id: 7,
                    username: "ruoshui".into(),
                    email: "r@example.com".into(),
                    full_name: None,
                    avatar_url: None,
                },
                saved_at: now_iso(),
                device_id: None,
                device_id_hash: None,
                device_secret: None,
            },
        )
        .unwrap();
        let acct = resolve_huimeng_auth_in(Some(&sess_path), Some(&home), None, None);
        assert_eq!(
            acct.kind,
            HuimengAuthKind::AccountSession {
                username: "ruoshui".into()
            }
        );
        assert_eq!(acct.base_url, "https://acct.example.com");
        assert_eq!(acct.current_bearer().as_deref(), Some("jwt-1"));

        // Explicit HUIMENG_BASE_URL to a different origin skips mismatched account session.
        let env_base_mismatch = resolve_huimeng_auth_in(
            Some(&sess_path),
            Some(&home),
            Some("http://localhost:5011"),
            None,
        );
        assert_eq!(env_base_mismatch.kind, HuimengAuthKind::None);
        assert_eq!(env_base_mismatch.base_url, "http://localhost:5011");
        assert!(env_base_mismatch.current_bearer().is_none());

        // Explicit HUIMENG_API_KEY env beats account session
        let env_auth = resolve_huimeng_auth_in(
            Some(&sess_path),
            Some(&home),
            Some("https://env.example.com/"),
            Some("hm_sk_env"),
        );
        assert_eq!(env_auth.kind, HuimengAuthKind::CliApiKey);
        assert_eq!(env_auth.base_url, "https://env.example.com");
        assert_eq!(env_auth.current_bearer().as_deref(), Some("hm_sk_env"));
    }

    #[test]
    fn huimeng_json_request_sync_refreshes_on_401_and_never_retries_5xx() {
        let auth_headers = Arc::new(std::sync::Mutex::new(Vec::<Option<String>>::new()));
        let auth_headers_h = Arc::clone(&auth_headers);
        let hits_500 = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_500_h = Arc::clone(&hits_500);
        let (base_url, _) = spawn_mock_server(move |req| {
            if req.target == "/api/v1/desktop/auth/refresh" {
                let body = json!({
                    "access_token": "jwt-fresh",
                    "refresh_token": "ref-fresh",
                    "user": {"id": 1, "username": "ruoshui", "email": "r@example.com"}
                })
                .to_string()
                .into_bytes();
                return (200, "application/json", vec![], body);
            }
            if req.target == "/api/v1/protected" {
                let hdr = req.headers.get("authorization").cloned();
                auth_headers_h.lock().unwrap().push(hdr.clone());
                if hdr.as_deref() == Some("Bearer jwt-old") {
                    return (401, "application/json", vec![], b"{}".to_vec());
                }
                return (
                    200,
                    "application/json",
                    vec![("x-request-id".to_string(), "req-ok-1".to_string())],
                    br#"{"ok":true}"#.to_vec(),
                );
            }
            if req.target == "/api/v1/boom" {
                hits_500_h.fetch_add(1, Ordering::Relaxed);
                return (502, "application/json", vec![], b"{}".to_vec());
            }
            (404, "application/json", vec![], b"{}".to_vec())
        });

        let tmp = TempDir::new().unwrap();
        let sess_path = cloud_session_path_in(tmp.path());
        save_session_atomic(
            &sess_path,
            &CloudSession {
                base_url: base_url.clone(),
                access_token: "jwt-old".into(),
                refresh_token: "ref-old".into(),
                user: CloudUser {
                    id: 1,
                    username: "ruoshui".into(),
                    email: "r@example.com".into(),
                    full_name: None,
                    avatar_url: None,
                },
                saved_at: now_iso(),
                device_id: Some(1),
                device_id_hash: Some("hash-1".into()),
                device_secret: Some("sec-1".into()),
            },
        )
        .unwrap();
        let auth = resolve_huimeng_auth_in(Some(&sess_path), None, None, None);

        let res = huimeng_json_request_sync(&auth, "GET", "/api/v1/protected", None, 10, None)
            .unwrap();
        assert_eq!(res.status, 200);
        assert_eq!(res.request_id, "req-ok-1");
        assert_eq!(res.body, r#"{"ok":true}"#);
        let seen = auth_headers.lock().unwrap().clone();
        assert_eq!(
            seen,
            vec![
                Some("Bearer jwt-old".to_string()),
                Some("Bearer jwt-fresh".to_string())
            ]
        );
        assert_eq!(auth.current_bearer().as_deref(), Some("jwt-fresh"));

        let err_502 = huimeng_json_request_sync(&auth, "POST", "/api/v1/boom", Some(&json!({})), 10, None)
            .unwrap();
        assert_eq!(err_502.status, 502);
        assert_eq!(hits_500.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn huimeng_download_to_file_sync_omits_auth_on_cross_origin() {
        let dl_headers = Arc::new(std::sync::Mutex::new(Option::<String>::None));
        let dl_headers_h = Arc::clone(&dl_headers);
        let (cdn_url, _) = spawn_mock_server(move |req| {
            *dl_headers_h.lock().unwrap() = req.headers.get("authorization").cloned();
            (200, "audio/wav", vec![], b"RIFF0000WAVE".to_vec())
        });
        let (api_url, _) = spawn_mock_server(|_| (404, "application/json", vec![], b"{}".to_vec()));

        let auth = ResolvedHuimengAuth {
            base_url: api_url,
            kind: HuimengAuthKind::CliApiKey,
            bearer: Some("hm_sk_secret".into()),
            session_path: None,
        };
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("cross.wav");
        // Plain http loopback is only permitted on same origin; test same-origin bearer vs cross-origin guard.
        let err = huimeng_download_to_file_sync(&auth, &format!("{cdn_url}/a.wav"), &out, None, 10, None);
        assert!(err.is_err());
        assert!(!out.exists());

        // Same-origin loopback download succeeds and attaches Bearer.
        let same_headers = Arc::new(std::sync::Mutex::new(Option::<String>::None));
        let same_headers_h = Arc::clone(&same_headers);
        let (same_url, _) = spawn_mock_server(move |req| {
            *same_headers_h.lock().unwrap() = req.headers.get("authorization").cloned();
            (200, "audio/wav", vec![], b"RIFF0000WAVE".to_vec())
        });
        let same_auth = ResolvedHuimengAuth {
            base_url: same_url.clone(),
            kind: HuimengAuthKind::CliApiKey,
            bearer: Some("hm_sk_same".into()),
            session_path: None,
        };
        let n = huimeng_download_to_file_sync(&same_auth, &format!("{same_url}/a.wav"), &out, None, 10, None)
            .unwrap();
        assert_eq!(n, 12);
        assert_eq!(
            same_headers.lock().unwrap().as_deref(),
            Some("Bearer hm_sk_same")
        );

        // Same-origin relative path succeeds and enforces max_bytes while streaming.
        let rel_out = tmp.path().join("rel.wav");
        let rn = huimeng_download_to_file_sync(&same_auth, "/a.wav", &rel_out, Some(32), 10, None).unwrap();
        assert_eq!(rn, 12);
        assert!(rel_out.is_file());

        let too_big = tmp.path().join("big.wav");
        let big_err = huimeng_download_to_file_sync(&same_auth, "/a.wav", &too_big, Some(4), 10, None).unwrap_err();
        assert!(big_err.message.contains("超出大小上限"));
        assert!(!too_big.exists());
    }

    #[test]
    fn resolve_auth_rejects_plaintext_remote_http_and_normalizes_origin_case_port() {
        let tmp = TempDir::new().unwrap();
        let sess_path = cloud_session_path_in(tmp.path());
        let home = tmp.path().join("home");
        let hm_dir = home.join(".huimeng");
        fs::create_dir_all(&hm_dir).unwrap();
        fs::write(
            hm_dir.join("credentials.json"),
            r#"{"base_url":"https://TAPXFLOW.COM:443/","api_key":"hm_sk_norm"}"#,
        )
        .unwrap();

        // Plaintext remote HTTP env base must never attach API key.
        let insecure = resolve_huimeng_auth_in(
            Some(&sess_path),
            Some(&home),
            Some("http://evil.example.com"),
            Some("hm_sk_env"),
        );
        assert_eq!(insecure.kind, HuimengAuthKind::None);
        assert!(insecure.current_bearer().is_none());

        // Uppercase host + explicit default :443 port matches stored CLI credential.
        let matched = resolve_huimeng_auth_in(
            Some(&sess_path),
            Some(&home),
            Some("https://tapxflow.com"),
            None,
        );
        assert_eq!(matched.kind, HuimengAuthKind::CliApiKey);
        assert_eq!(matched.base_url, "https://tapxflow.com");
        assert_eq!(matched.current_bearer().as_deref(), Some("hm_sk_norm"));
    }

    #[test]
    fn huimeng_json_request_sync_clears_session_on_second_401() {
        let refresh_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let refresh_hits_h = Arc::clone(&refresh_hits);
        let (base_url, _) = spawn_mock_server(move |req| {
            if req.target == "/api/v1/desktop/auth/refresh" {
                refresh_hits_h.fetch_add(1, Ordering::Relaxed);
                let body = json!({
                    "access_token": "jwt-still-bad",
                    "refresh_token": "ref-2",
                    "user": {"id": 1, "username": "ruoshui", "email": "r@example.com"}
                })
                .to_string()
                .into_bytes();
                return (200, "application/json", vec![], body);
            }
            (401, "application/json", vec![], b"{}".to_vec())
        });

        let tmp = TempDir::new().unwrap();
        let sess_path = cloud_session_path_in(tmp.path());
        save_session_atomic(
            &sess_path,
            &CloudSession {
                base_url,
                access_token: "jwt-1".into(),
                refresh_token: "ref-1".into(),
                user: CloudUser {
                    id: 1,
                    username: "ruoshui".into(),
                    email: "r@example.com".into(),
                    full_name: None,
                    avatar_url: None,
                },
                saved_at: now_iso(),
                device_id: Some(1),
                device_id_hash: Some("hash-1".into()),
                device_secret: Some("sec-1".into()),
            },
        )
        .unwrap();
        let auth = resolve_huimeng_auth_in(Some(&sess_path), None, None, None);
        let err = huimeng_json_request_sync(&auth, "GET", "/api/v1/protected", None, 10, None)
            .unwrap_err();
        assert_eq!(refresh_hits.load(Ordering::Relaxed), 1);
        assert_eq!(err.code, "AUTH_EXPIRED");
        assert!(!sess_path.exists());
    }

    #[test]
    fn cloud_session_is_encrypted_on_disk_and_migrates_legacy_json() {
        let tmp = TempDir::new().unwrap();
        let enc = cloud_session_path_in(tmp.path());
        let legacy = tmp.path().join(LEGACY_SESSION_FILE_NAME);
        let session = CloudSession {
            base_url: "https://tapxflow.com".into(),
            access_token: "plain-access-token-sentinel".into(),
            refresh_token: "plain-refresh-token-sentinel".into(),
            user: CloudUser {
                id: 7,
                username: "ruoshui".into(),
                email: "r@example.com".into(),
                full_name: None,
                avatar_url: None,
            },
            saved_at: now_iso(),
            device_id: None,
            device_id_hash: None,
            device_secret: None,
        };
        fs::write(&legacy, serde_json::to_vec(&session).unwrap()).unwrap();

        let migrated = load_session_from(&enc).expect("should migrate legacy session");
        assert_eq!(migrated.access_token, "plain-access-token-sentinel");
        assert!(enc.is_file());
        assert!(!legacy.exists());

        let disk = String::from_utf8_lossy(&fs::read(&enc).unwrap()).to_string();
        assert!(!disk.contains("plain-access-token-sentinel"));
        assert!(!disk.contains("plain-refresh-token-sentinel"));

        clear_session_at(&enc);
        assert!(!enc.exists());
    }

    #[tokio::test]
    async fn fetch_episode_composition_score_reads_plan_and_falls_back_on_404() {
        let (ok_url, _) = spawn_mock_server(|req| {
            if req.target.starts_with("/api/v1/drama/projects/9/compositions?episode_id=101") {
                let body = json!({
                    "items": [{"id": "comp-1"}],
                    "total": 1,
                    "active_detail": {
                        "id": "comp-1",
                        "body": {
                            "settings": {
                                "score_plan": {
                                    "source_key": "old",
                                    "cues": [
                                        {
                                            "title": "第1场 · 开场定调",
                                            "reason": "建立气氛",
                                            "music_prompt": "古琴低弦",
                                            "action": "add",
                                            "start_ms": 0,
                                            "end_ms": 15000,
                                            "locked": false,
                                            "bed_id": null,
                                            "bed_in_ms": 0,
                                            "music_id": 42,
                                            "music_in_ms": 0,
                                            "auto_mix": true,
                                            "gain": 0.32,
                                            "fade_in_ms": 300,
                                            "return_ms": 500
                                        },
                                        {
                                            "title": "第2场 · 静场对峙",
                                            "reason": "保留呼吸",
                                            "music_prompt": "",
                                            "action": "silence",
                                            "start_ms": 15000,
                                            "end_ms": 28000,
                                            "locked": true,
                                            "bed_id": null,
                                            "bed_in_ms": 0,
                                            "music_id": null,
                                            "music_in_ms": 0,
                                            "auto_mix": false,
                                            "gain": 0.0,
                                            "fade_in_ms": 0,
                                            "return_ms": 0
                                        }
                                    ]
                                }
                            }
                        }
                    }
                })
                .to_string()
                .into_bytes();
                return (200, "application/json", vec![], body);
            }
            if req.target == "/api/v1/drama/compositions/comp-1/score-analysis" {
                let body = json!({
                    "project_score": {
                        "revision": 2,
                        "source": "manual",
                        "profile": {
                            "era": "古代北境",
                            "genre": "写实武侠",
                            "style": "肃杀悲壮",
                            "tone": "克制凌厉",
                            "palette": "低音大提琴与古琴"
                        }
                    },
                    "task": null
                })
                .to_string()
                .into_bytes();
                return (200, "application/json", vec![], body);
            }
            (404, "application/json", vec![], b"{}".to_vec())
        });

        let tmp = TempDir::new().unwrap();
        let sess_path = cloud_session_path_in(tmp.path());
        save_session_atomic(
            &sess_path,
            &CloudSession {
                base_url: ok_url,
                access_token: "jwt-ok".into(),
                refresh_token: "ref-ok".into(),
                user: CloudUser {
                    id: 1,
                    username: "ruoshui".into(),
                    email: "r@example.com".into(),
                    full_name: None,
                    avatar_url: None,
                },
                saved_at: now_iso(),
                device_id: None,
                device_id_hash: None,
                device_secret: None,
            },
        )
        .unwrap();

        let mut sync_hit = fetch_episode_composition_score_at(&sess_path, 9, 101, None).await;
        let plan = sync_hit.score_plan.as_mut().expect("score plan should load");
        assert!(clamp_score_plan_to_duration(plan, 20_000));
        assert_eq!(plan.cues.len(), 2);
        assert_eq!(plan.cues[1].end_ms, 20_000);
        assert_eq!(plan.cues[1].locked, true);
        let profile = sync_hit.project_score.expect("project score should load").profile.unwrap();
        assert_eq!(profile.era, "古代北境");

        // 404 on unknown episode degrades silently to empty sync struct.
        let miss = fetch_episode_composition_score_at(&sess_path, 9, 999, None).await;
        assert!(miss.score_plan.is_none());
        assert!(miss.project_score.is_none());
    }

    #[tokio::test]
    async fn cloud_pull_auto_populates_subtitles_from_subtitle_cues_and_fallback_video_drafts() {
        let (base_url, recorded) = spawn_mock_server(|req| {
            if req.target == "/api/v1/drama/episodes/101/subtitle-cues"
                || req.target == "/api/v1/open/drama/episodes/201/subtitle-cues"
            {
                let body = json!({
                    "episode_id": 101,
                    "items": [{
                        "draft_id": "draft-1",
                        "duration_ms": 8000,
                        "cues": [{
                            "start_ms": 500,
                            "end_ms": 3000,
                            "text": "赶紧领人画押！",
                            "role": "dialogue",
                            "speaker": "官差",
                            "source": "planned"
                        }]
                    }],
                    "total_cues": 1
                })
                .to_string()
                .into_bytes();
                return (200, "application/json", vec![], body);
            }
            if req.target == "/api/v1/drama/episodes/102/video-drafts"
                || req.target == "/api/v1/open/drama/episodes/202/video-drafts"
            {
                let body = json!({
                    "items": [{
                        "id": "draft-2",
                        "current_version": {
                            "parameters": {"duration_ms": 6000},
                            "prompt": "### 镜头 1A-01｜近景｜固定\n时长：0–6秒\n台词：内心独白（不张嘴） 陆衡：先稳住再说。"
                        }
                    }]
                })
                .to_string()
                .into_bytes();
                return (200, "application/json", vec![], body);
            }
            (404, "application/json", vec![], b"{}".to_vec())
        });

        let tmp = TempDir::new().unwrap();
        let sess_path = cloud_session_path_in(tmp.path());
        save_session_atomic(
            &sess_path,
            &CloudSession {
                base_url: base_url.clone(),
                access_token: "jwt-sub".into(),
                refresh_token: "ref-sub".into(),
                user: CloudUser {
                    id: 1,
                    username: "ruoshui".into(),
                    email: "r@example.com".into(),
                    full_name: None,
                    avatar_url: None,
                },
                saved_at: now_iso(),
                device_id: None,
                device_id_hash: None,
                device_secret: None,
            },
        )
        .unwrap();

        let b1 = fetch_episode_subtitle_bundle_at(&sess_path, 101, None).await;
        let c1 = &b1.by_draft_id.get("draft-1").expect("draft-1 cues").cues;
        assert_eq!(c1.len(), 1);
        assert_eq!(c1[0].text, "赶紧领人画押！");

        let b2 = fetch_episode_subtitle_bundle_at(&sess_path, 102, None).await;
        let c2 = &b2.by_draft_id.get("draft-2").expect("draft-2 cues").cues;
        assert_eq!(c2.len(), 1);
        assert_eq!(c2[0].role, "monologue");

        let cli_auth = ResolvedHuimengAuth {
            base_url: base_url.clone(),
            kind: HuimengAuthKind::CliApiKey,
            bearer: Some("hm_sk_test".into()),
            session_path: None,
        };
        let b_cli_1 = crate::editor_core::subtitles::fetch_episode_cues_from_cloud(&cli_auth, 201, None).unwrap();
        assert_eq!(b_cli_1.by_draft_id["draft-1"].cues[0].text, "赶紧领人画押！");
        let b_cli_2 = crate::editor_core::subtitles::fetch_episode_cues_from_cloud(&cli_auth, 202, None).unwrap();
        assert_eq!(b_cli_2.by_draft_id["draft-2"].cues[0].role, "monologue");

        let jwt_auth = ResolvedHuimengAuth {
            base_url,
            kind: HuimengAuthKind::AccountSession {
                username: "ruoshui".into(),
            },
            bearer: Some("jwt-sub".into()),
            session_path: Some(sess_path),
        };
        let b_jwt_1 = crate::editor_core::subtitles::fetch_episode_cues_from_cloud(&jwt_auth, 101, None).unwrap();
        assert_eq!(b_jwt_1.by_draft_id["draft-1"].cues.len(), 1);

        let none_auth = ResolvedHuimengAuth {
            base_url: "http://127.0.0.1:9".into(),
            kind: HuimengAuthKind::None,
            bearer: None,
            session_path: None,
        };
        let err = crate::editor_core::subtitles::fetch_episode_cues_from_cloud(&none_auth, 101, None).unwrap_err();
        assert_eq!(err.code, "AUTH_REQUIRED");
        assert_eq!(err.status, 401);

        let targets: Vec<String> = recorded.lock().unwrap().iter().map(|r| r.target.clone()).collect();
        assert!(targets.contains(&"/api/v1/open/drama/episodes/201/subtitle-cues".to_string()));
        assert!(targets.contains(&"/api/v1/open/drama/episodes/202/video-drafts".to_string()));
        assert!(targets.contains(&"/api/v1/drama/episodes/101/subtitle-cues".to_string()));
    }

    #[tokio::test]
    async fn cloud_sound_library_lists_downloads_caches_and_rejects_traversal() {
        let mp3_bytes = b"ID3\x03\x00\x00\x00\x00\x00\x00fake-cc0-audio-bytes".to_vec();
        let mp3_sha = hex::encode(Sha256::digest(&mp3_bytes));
        let mp3_resp = mp3_bytes.clone();
        let mp3_sha_resp = mp3_sha.clone();
        let hit_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hit_count_srv = Arc::clone(&hit_count);

        let (base_url, recorded) = spawn_mock_server(move |req| {
            if req.target.starts_with("/api/v1/drama/sound-library?") {
                let body = json!({
                    "items": [{
                        "id": "bgm_snow_01",
                        "kind": "bgm",
                        "title": "雪夜孤城",
                        "title_en": "Snowy Outpost",
                        "category": "epic",
                        "tags": ["古装", "苍凉"],
                        "bpm": 72,
                        "duration_ms": 18000,
                        "file_size": mp3_resp.len(),
                        "filename": "bgm_snow_01.mp3",
                        "sha256": mp3_sha_resp,
                        "license": "CC0",
                        "author": "Huimeng",
                        "attribution": "CC0 Public Domain",
                        "preview_url": "/api/v1/drama/sound-library/bgm_snow_01/audio"
                    }],
                    "total": 1,
                    "categories": ["epic"]
                })
                .to_string()
                .into_bytes();
                return (200, "application/json", vec![], body);
            }
            if req.target == "/api/v1/drama/sound-library/bgm_snow_01/audio" {
                hit_count_srv.fetch_add(1, Ordering::Relaxed);
                return (200, "audio/mpeg", vec![], mp3_resp.clone());
            }
            (404, "application/json", vec![], b"{}".to_vec())
        });

        let tmp = TempDir::new().unwrap();
        let sess_path = cloud_session_path_in(tmp.path());
        save_session_atomic(
            &sess_path,
            &CloudSession {
                base_url,
                access_token: "jwt-sfx".into(),
                refresh_token: "ref-sfx".into(),
                user: CloudUser {
                    id: 1,
                    username: "ruoshui".into(),
                    email: "r@example.com".into(),
                    full_name: None,
                    avatar_url: None,
                },
                saved_at: now_iso(),
                device_id: None,
                device_id_hash: None,
                device_secret: None,
            },
        )
        .unwrap();

        let list = cloud_list_sound_library_at(
            &sess_path,
            Some("雪夜"),
            Some("bgm"),
            None,
            24,
            None,
        )
        .await
        .unwrap();
        assert_eq!(list.total, 1);
        assert_eq!(list.items[0].id, "bgm_snow_01");

        let cache_root = tmp.path().join("cache");
        let p1 = cloud_download_sound_library_audio_at(
            &sess_path,
            &cache_root,
            "bgm_snow_01",
            None,
            Some(&mp3_sha),
            None,
        )
        .await
        .unwrap();
        assert_eq!(fs::read(&p1).unwrap(), mp3_bytes);
        let p2 = cloud_download_sound_library_audio_at(
            &sess_path,
            &cache_root,
            "bgm_snow_01",
            None,
            Some(&mp3_sha),
            None,
        )
        .await
        .unwrap();
        assert_eq!(p1, p2);
        assert_eq!(hit_count.load(Ordering::Relaxed), 1);

        // Reject path traversal IDs cleanly.
        let bad = cloud_download_sound_library_audio_at(
            &sess_path,
            &cache_root,
            "../evil",
            None,
            None,
            None,
        )
        .await;
        assert!(bad.is_err());

        let targets: Vec<String> = recorded.lock().unwrap().iter().map(|r| r.target.clone()).collect();
        assert!(targets.iter().any(|t| t.contains("kind=bgm") && t.contains("limit=24")));
    }

    #[tokio::test]
    async fn cloud_sync_project_episodes_appends_new_clip_preserves_old_refreshes_score_and_undoes() {
        let tools = resolve_ffmpeg_tools().expect("ffmpeg required for sync test");
        let tmp = TempDir::new().unwrap();
        let sample_mp4 = tmp.path().join("new_shot.mp4");
        let status = std::process::Command::new(&tools.ffmpeg_bin)
            .args([
                "-y",
                "-f", "lavfi", "-i", "color=c=black:s=320x180:d=1:r=24",
                "-f", "lavfi", "-i", "anullsrc=r=44100:cl=stereo",
                "-shortest",
                "-c:v", "libx264", "-pix_fmt", "yuv420p",
                "-c:a", "aac",
                sample_mp4.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(status.status.success(), "ffmpeg synthetic mp4 failed");
        let mp4_bytes = fs::read(&sample_mp4).unwrap();
        let mp4_sha = hex::encode(Sha256::digest(&mp4_bytes));
        let mp4_resp = mp4_bytes.clone();
        let mp4_sha_resp = mp4_sha.clone();

        let (base_url, _recorded) = spawn_mock_server(move |req| {
            if req.target == "/api/v1/drama/episodes/101/video-draft-take-board" {
                let body = json!({
                    "episode_id": 101,
                    "total": 2,
                    "selected_count": 2,
                    "downloadable_count": 2,
                    "items": [
                        {
                            "draft_id": "d_old",
                            "status": "active",
                            "scene_position": 1,
                            "position": 1,
                            "selection": {"id": "s1", "take_id": "t_old"},
                            "candidates": [{"id": "t_old", "take_id": "t_old", "status": "ready", "video_url": "/old.mp4"}]
                        },
                        {
                            "draft_id": "d_new",
                            "status": "active",
                            "scene_position": 1,
                            "position": 2,
                            "selection": {"id": "s2", "take_id": "t_new"},
                            "candidates": [{"id": "t_new", "take_id": "t_new", "status": "ready", "video_url": "/new.mp4", "sha256": mp4_sha_resp}]
                        }
                    ]
                })
                .to_string()
                .into_bytes();
                return (200, "application/json", vec![], body);
            }
            if req.target == "/new.mp4" {
                return (200, "video/mp4", vec![], mp4_resp.clone());
            }
            if req.target == "/api/v1/drama/projects/9/compositions?episode_id=101&include_detail=true" {
                let body = json!({
                    "active_detail": {
                        "id": "comp-1",
                        "body": {
                            "settings": {
                                "score_plan": {
                                    "source_key": "k1",
                                    "cues": [
                                        {"title": "旧段重叠", "reason": "", "music_prompt": "p", "action": "keep", "start_ms": 0, "end_ms": 800, "locked": false, "auto_mix": false, "gain": 0.3, "fade_in_ms": 0, "return_ms": 0},
                                        {"title": "新增尾段", "reason": "云端更新", "music_prompt": "p2", "action": "add", "start_ms": 1000, "end_ms": 2000, "locked": false, "auto_mix": true, "gain": 0.4, "fade_in_ms": 0, "return_ms": 0}
                                    ]
                                }
                            }
                        }
                    }
                })
                .to_string()
                .into_bytes();
                return (200, "application/json", vec![], body);
            }
            if req.target == "/api/v1/drama/compositions/comp-1/score-analysis" {
                return (200, "application/json", vec![], json!({
                    "project_score": {
                        "revision": 2,
                        "source": "auto",
                        "profile": {"era": "古代", "genre": "武侠", "style": "写实", "tone": "肃杀", "palette": "古琴"}
                    }
                }).to_string().into_bytes());
            }
            (404, "application/json", vec![], b"{}".to_vec())
        });

        let sess_path = cloud_session_path_in(tmp.path());
        save_session_atomic(
            &sess_path,
            &CloudSession {
                base_url: base_url.clone(),
                access_token: "jwt-sync".into(),
                refresh_token: "ref-sync".into(),
                user: CloudUser {
                    id: 1,
                    username: "ruoshui".into(),
                    email: "r@example.com".into(),
                    full_name: None,
                    avatar_url: None,
                },
                saved_at: now_iso(),
                device_id: None,
                device_id_hash: None,
                device_secret: None,
            },
        )
        .unwrap();

        let existing_asset = probe_media(&tools, &sample_mp4).unwrap();
        let binding = CloudBinding {
            base_url,
            project_id: 9,
            project_title: "同步测试".into(),
            episode_ids: vec![101],
            episode_numbers: vec![1],
            clip_scope: "selected".into(),
            pulled_at: now_iso(),
            delivery_fingerprint: None,
        };
        let mut proj = init_project_from_cloud_clips(
            "同步测试".into(),
            vec![CloudTrackClipInput {
                asset: existing_asset,
                label: "旧片段".into(),
                selection_start_ms: None,
                selection_end_ms: None,
                cloud_ref: CloudClipRef {
                    episode_id: 101,
                    episode_number: 1,
                    draft_id: "d_old".into(),
                    take_id: "t_old".into(),
                    media_id: None,
                    scene_position: 1,
                    position: 1,
                    sha256: Some(mp4_sha),
                    ..Default::default()
                },
                flashback_plan: None,
            }],
            vec![],
            binding,
        )
        .unwrap();
        // Lock the first cue locally; sync should preserve it and append non-overlapping cloud cue.
        proj.score_plan = Some(super::super::model::ScorePlan {
            cues: vec![super::super::model::ScoreCue {
                title: "本地锁定段".into(),
                reason: String::new(),
                music_prompt: "keep".into(),
                action: "keep".into(),
                start_ms: 0,
                end_ms: 900,
                locked: true,
                bed_id: None,
                bed_in_ms: 0,
                music_id: None,
                music_in_ms: 0,
                auto_mix: false,
                gain: 0.35,
                fade_in_ms: 0,
                return_ms: 0,
                local_bed_path: None,
                local_music_path: None,
                local_source: Some("cloud_sync".into()),
            }],
            source_key: String::new(),
            materialized: Some(false),
            created_track_ids: None,
        });
        let proj_path = tmp.path().join("project.hmproj.json");
        save_project_atomic(&proj_path, &proj).unwrap();

        let outcome = cloud_sync_project_episodes_at(
            &sess_path,
            &tmp.path().join("cache"),
            &proj_path,
            None,
            true,
            false,
            None,
            Some(Arc::new(tools)),
        )
        .await
        .unwrap();

        assert_eq!(outcome.added_clips, 1);
        assert!(outcome.updated_score_plan);
        assert!(outcome.updated_project_score);
        let vt = outcome.project.primary_video_track().unwrap();
        assert_eq!(vt.clips.len(), 2);
        assert_eq!(vt.clips[0].label, "旧片段");
        let cues = &outcome.project.score_plan.as_ref().unwrap().cues;
        assert_eq!(cues.len(), 2);
        assert_eq!(cues[0].title, "本地锁定段");
        assert!(cues[0].locked);
        assert_eq!(cues[1].title, "新增尾段");

        // Undo reverts the entire incremental sync in one step.
        let mut reverted = outcome.project.clone();
        crate::editor_core::draft::undo_last(&mut reverted).unwrap();
        assert_eq!(reverted.primary_video_track().unwrap().clips.len(), 1);
        assert_eq!(reverted.score_plan.as_ref().unwrap().cues.len(), 1);
        assert!(reverted.project_score.is_none());
    }

    #[test]
    fn signed_post_refreshes_on_401_and_retries_with_fresh_nonce() {
        use base64::engine::general_purpose::STANDARD;
        use base64::Engine;

        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls_h = Arc::clone(&calls);
        let (base_url, recorded) = spawn_mock_server(move |req| {
            if req.target == "/api/v1/desktop/auth/refresh" {
                let body = json!({
                    "access_token": "jwt_fresh",
                    "refresh_token": "ref_fresh",
                    "token_type": "bearer",
                    "user": {"id": 7, "username": "ruoshui", "email": "r@example.com"},
                    "device_id": 11
                })
                .to_string()
                .into_bytes();
                return (200, "application/json", vec![], body);
            }
            if req.target == "/api/v1/desktop/editor/script-analyze" {
                let n = calls_h.fetch_add(1, Ordering::Relaxed);
                if n == 0 {
                    return (401, "application/json", vec![], br#"{"detail":"expired"}"#.to_vec());
                }
                assert_eq!(
                    req.headers.get("authorization").map(String::as_str),
                    Some("Bearer jwt_fresh")
                );
                return (200, "application/json", vec![], br#"{"ok":true}"#.to_vec());
            }
            (404, "application/json", vec![], b"{}".to_vec())
        });

        let tmp = TempDir::new().unwrap();
        let sess_path = cloud_session_path_in(tmp.path());
        let dev_secret = STANDARD.encode([7u8; 32]);
        save_session_atomic(
            &sess_path,
            &CloudSession {
                base_url,
                access_token: "jwt_stale".into(),
                refresh_token: "ref_old".into(),
                user: CloudUser {
                    id: 7,
                    username: "ruoshui".into(),
                    email: "r@example.com".into(),
                    full_name: None,
                    avatar_url: None,
                },
                saved_at: now_iso(),
                device_id: Some(11),
                device_id_hash: Some("sha256:dev11".into()),
                device_secret: Some(dev_secret),
            },
        )
        .unwrap();

        let res = cloud_signed_post_json_at_sync(
            &sess_path,
            "/api/v1/desktop/editor/script-analyze",
            &json!({"lines": ["第一场"]}),
            10,
            None,
        )
        .unwrap();
        assert_eq!(res.status, 200);
        assert_eq!(res.body, r#"{"ok":true}"#);

        let reqs = recorded.lock().unwrap();
        let ai_reqs: Vec<_> = reqs
            .iter()
            .filter(|r| r.target == "/api/v1/desktop/editor/script-analyze")
            .collect();
        assert_eq!(ai_reqs.len(), 2);
        let n1 = ai_reqs[0].headers.get("x-hm-nonce").unwrap();
        let n2 = ai_reqs[1].headers.get("x-hm-nonce").unwrap();
        assert_ne!(n1, n2);
    }

    #[test]
    fn clock_skew_401_preserves_local_session_and_returns_clock_skew_error() {
        use base64::engine::general_purpose::STANDARD;
        use base64::Engine;

        let (base_url, _) = spawn_mock_server(move |req| {
            if req.target == "/api/v1/desktop/auth/refresh" {
                let body = json!({
                    "access_token": "jwt_fresh",
                    "refresh_token": "ref_fresh",
                    "token_type": "bearer",
                    "user": {"id": 7, "username": "ruoshui", "email": "r@example.com"},
                    "device_id": 11
                })
                .to_string()
                .into_bytes();
                return (200, "application/json", vec![], body);
            }
            if req.target == "/api/v1/desktop/editor/script-analyze" {
                return (
                    401,
                    "application/json",
                    vec![],
                    json!({"detail": "请求时间超出允许窗口，请校准系统时间后重试"})
                        .to_string()
                        .into_bytes(),
                );
            }
            (404, "application/json", vec![], b"{}".to_vec())
        });

        let tmp = TempDir::new().unwrap();
        let sess_path = cloud_session_path_in(tmp.path());
        save_session_atomic(
            &sess_path,
            &CloudSession {
                base_url,
                access_token: "jwt_stale".into(),
                refresh_token: "ref_old".into(),
                user: CloudUser {
                    id: 7,
                    username: "ruoshui".into(),
                    email: "r@example.com".into(),
                    full_name: None,
                    avatar_url: None,
                },
                saved_at: now_iso(),
                device_id: Some(11),
                device_id_hash: Some("sha256:dev11".into()),
                device_secret: Some(STANDARD.encode([9u8; 32])),
            },
        )
        .unwrap();

        let err = cloud_signed_post_json_at_sync(
            &sess_path,
            "/api/v1/desktop/editor/script-analyze",
            &json!({"lines": ["第一场"]}),
            10,
            None,
        )
        .unwrap_err();
        assert_eq!(err.code, "CLOCK_SKEW");
        assert!(load_session_from(&sess_path).is_some());
    }

    #[test]
    fn sso_exchange_mint_and_logout_marker_work_and_never_leak_tokens() {
        use base64::engine::general_purpose::STANDARD;
        use base64::Engine;

        let ticket_d2w = "hm_sso_d2w_1234567890abcdef1234567890";
        let ticket_w2d = "hm_sso_w2d_fedcba0987654321fedcba0987";
        let (base_url, _rx) = spawn_mock_server(move |req| {
            if req.target == "/api/v1/desktop/auth/sso-exchange-desktop" {
                let body = json!({
                    "access_token": "jwt_sso_desk",
                    "refresh_token": "ref_sso_desk",
                    "token_type": "bearer",
                    "user": {"id": 7, "username": "ruoshui", "email": "r@example.com"},
                    "device_id": 21,
                    "device_id_hash": "sha256:dev21",
                    "device_secret": STANDARD.encode([3u8; 32]),
                    "server_unix_ts": 1798191000
                })
                .to_string()
                .into_bytes();
                return (200, "application/json", vec![], body);
            }
            if req.target == "/api/v1/desktop/auth/sso-ticket" {
                assert!(req.headers.contains_key("x-hm-sig"));
                let body = json!({
                    "ticket": ticket_d2w,
                    "direction": "desktop_to_web",
                    "user_id": 7,
                    "expires_in": 60
                })
                .to_string()
                .into_bytes();
                return (200, "application/json", vec![], body);
            }
            (404, "application/json", vec![], b"{}".to_vec())
        });

        let tmp = TempDir::new().unwrap();
        let sess_path = cloud_session_path_in(tmp.path());
        save_sso_logout_marker_at(&sess_path, 7, &base_url);
        assert!(load_sso_logout_marker_at(&sess_path).is_some());

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let status = rt
            .block_on(exchange_sso_ticket_for_desktop_at(
                &sess_path,
                &base_url,
                ticket_w2d,
                None,
            ))
            .unwrap();
        assert!(status.logged_in);
        assert_eq!(status.user.unwrap().id, 7);
        assert!(load_sso_logout_marker_at(&sess_path).is_none());

        let minted = rt
            .block_on(mint_web_sso_ticket_at(&sess_path, None))
            .unwrap();
        assert_eq!(minted.ticket, ticket_d2w);
        assert_eq!(minted.user_id, 7);

        let (logged_out, prev_uid, prev_base) = cloud_logout_with_prev_at(&sess_path).unwrap();
        assert!(!logged_out.logged_in);
        assert_eq!(prev_uid, Some(7));
        assert_eq!(prev_base, base_url);
        let marker = load_sso_logout_marker_at(&sess_path).unwrap();
        assert_eq!(marker.logged_out_user_id, 7);
        assert!(marker.logged_out_at_ms > 0);
    }

    #[tokio::test]
    async fn cloud_sync_pulls_structure_packaging_settings_preserves_sfx_and_snapshots() {
        let (base_url, _) = spawn_mock_server(|req| {
            if req.target.starts_with("/api/v1/drama/projects/9/compositions?") {
                let body = json!({
                    "items": [{"id": "comp-9"}],
                    "active_detail": {
                        "id": "comp-9",
                        "body": {
                            "settings": {
                                "time_jumps": [{
                                    "insert_id": "tj-cloud",
                                    "after_clip_id": "c1",
                                    "mode": "short_black_card",
                                    "black_duration_ms": 500,
                                    "card_duration_ms": 1800,
                                    "time_text": "三日后",
                                    "location_text": "旧码头",
                                    "dedupe_scene_card": true
                                }],
                                "ending_preset": {
                                    "enabled": true,
                                    "flash_duration_ms": 467,
                                    "flash_color": "#FFF4DC",
                                    "flash_peak_opacity": 0.85,
                                    "freeze_duration_ms": 800,
                                    "ending_sfx_resource_id": 77,
                                    "ending_sfx_offset_ms": -244,
                                    "ending_sfx_fade_out_ms": 238,
                                    "ending_sfx_gain_db": -1.5
                                },
                                "packaging": {
                                    "subtitle_display_replace_preset": "short_drama_cn",
                                    "subtitle_display_replacements": {"死": "亖"},
                                    "subtitle_anchor_lock": true
                                },
                                "audio_mix": {
                                    "bgm_seamless_non_overlap": true
                                }
                            }
                        }
                    }
                })
                .to_string()
                .into_bytes();
                return (200, "application/json", vec![], body);
            }
            if req.target == "/api/v1/drama/compositions/comp-9/score-analysis" {
                return (200, "application/json", vec![], b"{}".to_vec());
            }
            if req.target.contains("/video-draft-take-board") {
                return (
                    200,
                    "application/json",
                    vec![],
                    r#"{"project_id":9,"episode_id":101,"episode_number":1,"episode_title":"第1集","drafts":[]}"#.as_bytes().to_vec(),
                );
            }
            (404, "application/json", vec![], b"{}".to_vec())
        });

        let tmp = TempDir::new().unwrap();
        let sess_path = cloud_session_path_in(tmp.path());
        save_session_atomic(
            &sess_path,
            &CloudSession {
                base_url: base_url.clone(),
                access_token: "jwt_sync".into(),
                refresh_token: "ref_sync".into(),
                user: CloudUser {
                    id: 7,
                    username: "ruoshui".into(),
                    email: "r@example.com".into(),
                    full_name: None,
                    avatar_url: None,
                },
                saved_at: now_iso(),
                device_id: None,
                device_id_hash: None,
                device_secret: None,
            },
        )
        .unwrap();

        let mut proj = crate::editor_core::model::init_project_from_media_list(
            Some("sync-test".into()),
            vec![crate::editor_core::model::MediaAsset {
                media_id: "m1".into(),
                path: "/tmp/dummy.mp4".into(),
                duration_ms: 2000,
                width: 1280,
                height: 720,
                fps: 30.0,
                has_audio: true,
                size_bytes: 100,
                sha256_prefix: "m1".into(),
                preview: None,
            }],
        )
        .unwrap();
        proj.tracks[0].clips[0].clip_id = "c1".into();
        proj.ending_preset = Some(crate::editor_core::model::EpisodeEndingPreset {
            enabled: false,
            ending_sfx_path: Some("/local/sfx/ending.wav".into()),
            ..Default::default()
        });
        proj.cloud_binding = Some(CloudBinding {
            base_url: base_url.clone(),
            project_id: 9,
            project_title: "测试剧".into(),
            episode_ids: vec![101],
            episode_numbers: vec![1],
            clip_scope: "selected".into(),
            pulled_at: now_iso(),
            delivery_fingerprint: None,
        });
        let proj_path = tmp.path().join("project.hmproj.json");
        save_project_atomic(&proj_path, &proj).unwrap();

        let out = cloud_sync_project_episodes_at(
            &sess_path,
            &tmp.path().join("cache"),
            &proj_path,
            None,
            true,
            false,
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(out.project.revision, proj.revision + 1);
        assert_eq!(out.project.undo_stack.len(), 1);
        assert_eq!(out.project.time_jumps.len(), 1);
        assert_eq!(out.project.time_jumps[0].insert_id, "tj-cloud");
        let ep = out.project.ending_preset.as_ref().unwrap();
        assert!(ep.enabled);
        assert_eq!(ep.ending_sfx_path.as_deref(), Some("/local/sfx/ending.wav"));
        assert_eq!(out.project.packaging.subtitle_display_replace_preset.as_deref(), Some("short_drama_cn"));
        assert_eq!(
            out.project.packaging.subtitle_display_replacements.as_ref().and_then(|m| m.get("死")).map(String::as_str),
            Some("亖")
        );
        assert_eq!(out.project.packaging.subtitle_anchor_lock, Some(true));
        assert_eq!(out.project.audio_mix.bgm_seamless_non_overlap, Some(true));
        assert!(out.message.contains("已同步剪辑结构与封装参数"));
    }

    #[test]
    fn remap_and_merge_time_jumps_matches_take_and_draft_and_dedupes() {
        let mut proj = crate::editor_core::model::init_project_from_media_list(
            Some("remap".into()),
            vec![
                crate::editor_core::model::MediaAsset {
                    media_id: "m1".into(),
                    path: "/tmp/a.mp4".into(),
                    duration_ms: 1000,
                    width: 1280,
                    height: 720,
                    fps: 30.0,
                    has_audio: true,
                    size_bytes: 1,
                    sha256_prefix: "a".into(),
                    preview: None,
                },
                crate::editor_core::model::MediaAsset {
                    media_id: "m2".into(),
                    path: "/tmp/b.mp4".into(),
                    duration_ms: 1000,
                    width: 1280,
                    height: 720,
                    fps: 30.0,
                    has_audio: true,
                    size_bytes: 1,
                    sha256_prefix: "b".into(),
                    preview: None,
                },
            ],
        )
        .unwrap();
        proj.tracks[0].clips[0].cloud_ref = Some(crate::editor_core::model::CloudClipRef {
            episode_id: 101,
            episode_number: 1,
            draft_id: "d1".into(),
            take_id: "t1".into(),
            media_id: None,
            scene_position: 1,
            position: 1,
            sha256: None,
            ..Default::default()
        });
        let local_id = proj.tracks[0].clips[0].clip_id.clone();
        let mut refs = HashMap::new();
        refs.insert("cloud-c1".into(), (Some("t1".into()), Some("d1".into())));
        let incoming = vec![
            crate::editor_core::model::TimeJumpInsert {
                insert_id: "tj1".into(),
                after_clip_id: "cloud-c1".into(),
                mode: "short_black_card".into(),
                black_duration_ms: 500,
                card_duration_ms: 1200,
                time_text: "次日".into(),
                location_text: String::new(),
                dedupe_scene_card: true,
            },
            crate::editor_core::model::TimeJumpInsert {
                insert_id: "tj-dangling".into(),
                after_clip_id: "missing".into(),
                mode: "short_black_card".into(),
                black_duration_ms: 500,
                card_duration_ms: 1200,
                time_text: "三日后".into(),
                location_text: String::new(),
                dedupe_scene_card: true,
            },
        ];
        let remapped = remap_time_jumps_to_local(&incoming, &refs, &proj, Some(101));
        assert_eq!(remapped.len(), 1);
        assert_eq!(remapped[0].after_clip_id, local_id);
        let mut merged = Vec::new();
        merge_remapped_time_jumps(&mut merged, remapped.clone());
        merge_remapped_time_jumps(&mut merged, remapped);
        assert_eq!(merged.len(), 1);
    }

    #[tokio::test]
    async fn fetch_episode_composition_parses_clip_id_and_resolved_ending_sfx() {
        let (base_url, _) = spawn_mock_server(|req| {
            if req.target.starts_with("/api/v1/drama/projects/9/compositions?") {
                let body = json!({
                    "items": [{"id": "comp-clip-id"}],
                    "active_detail": {
                        "id": "comp-clip-id",
                        "body": {
                            "tracks": [{
                                "track_id": "video-main",
                                "kind": "video",
                                "clips": [{
                                    "clip_id": "clip_real_abc",
                                    "source_type": "take",
                                    "take_id": "take-real-1",
                                    "draft_id": "draft-real-1"
                                }]
                            }],
                            "settings": {
                                "time_jumps": [{
                                    "insert_id": "tj-real",
                                    "after_clip_id": "clip_real_abc",
                                    "mode": "short_black_card",
                                    "black_duration_ms": 500,
                                    "card_duration_ms": 1500,
                                    "time_text": "三日后",
                                    "location_text": "旧码头",
                                    "dedupe_scene_card": true
                                }],
                                "ending_preset": {
                                    "enabled": true,
                                    "ending_sfx_resource_id": 88
                                }
                            }
                        },
                        "resolved_resources": {
                            "resource:88": {
                                "available": true,
                                "download_url": "https://cdn.example.com/sfx/ending.wav"
                            }
                        }
                    }
                })
                .to_string()
                .into_bytes();
                return (200, "application/json", vec![], body);
            }
            if req.target.ends_with("/score-analysis") {
                return (200, "application/json", vec![], b"{}".to_vec());
            }
            (404, "application/json", vec![], b"{}".to_vec())
        });
        let tmp = TempDir::new().unwrap();
        let sess_path = cloud_session_path_in(tmp.path());
        save_session_atomic(
            &sess_path,
            &CloudSession {
                base_url,
                access_token: "jwt_clip_id".into(),
                refresh_token: "ref_clip_id".into(),
                user: CloudUser {
                    id: 4,
                    username: "ruoshui".into(),
                    email: "r@example.com".into(),
                    full_name: None,
                    avatar_url: None,
                },
                saved_at: now_iso(),
                device_id: None,
                device_id_hash: None,
                device_secret: None,
            },
        )
        .unwrap();

        let sync = fetch_episode_composition_score_at(&sess_path, 9, 101, None).await;
        assert_eq!(
            sync.cloud_clip_refs.get("clip_real_abc"),
            Some(&(Some("take-real-1".into()), Some("draft-real-1".into())))
        );
        assert_eq!(
            sync.ending_sfx_url.as_deref(),
            Some("https://cdn.example.com/sfx/ending.wav")
        );

        let mut proj = crate::editor_core::model::init_project_from_media_list(
            Some("clip-id-map".into()),
            vec![crate::editor_core::model::MediaAsset {
                media_id: "m1".into(),
                path: "/tmp/a.mp4".into(),
                duration_ms: 1000,
                width: 720,
                height: 1280,
                fps: 25.0,
                has_audio: true,
                size_bytes: 1,
                sha256_prefix: "a".into(),
                preview: None,
            }],
        )
        .unwrap();
        proj.tracks[0].clips[0].cloud_ref = Some(crate::editor_core::model::CloudClipRef {
            episode_id: 101,
            episode_number: 1,
            draft_id: "draft-real-1".into(),
            take_id: "take-real-1".into(),
            media_id: None,
            scene_position: 1,
            position: 1,
            sha256: None,
            ..Default::default()
        });
        let local_id = proj.tracks[0].clips[0].clip_id.clone();
        let remapped = remap_time_jumps_to_local(
            &sync.time_jumps,
            &sync.cloud_clip_refs,
            &proj,
            Some(101),
        );
        assert_eq!(remapped.len(), 1);
        assert_eq!(remapped[0].after_clip_id, local_id);
    }

    #[test]
    fn stable_portrait_cache_key_strips_rotating_tokens_and_preserves_width() {
        let a = "https://example.com/api/v1/drama/projects/270/media/99/content?token=aaa.sig1&width=320#v1";
        let b = "https://example.com/api/v1/drama/projects/270/media/99/content?width=320&token=bbb.sig2";
        let c = "https://example.com/api/v1/drama/projects/270/media/99/content?token=bbb.sig2&width=640";
        assert_eq!(stable_portrait_cache_key(a), stable_portrait_cache_key(b));
        assert_ne!(stable_portrait_cache_key(a), stable_portrait_cache_key(c));
    }
}
