use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use tauri::webview::{DownloadEvent, NewWindowResponse};
use tauri::{Manager, Webview, WebviewUrl, WebviewWindow, WebviewWindowBuilder};
use tauri_plugin_dialog::{DialogExt, MessageDialogKind};
use tauri_plugin_opener::OpenerExt;
use url::Url;

const CLOUD_URL: &str = "https://tapxflow.com/?client=desktop";
const PROD_BASE_URL: &str = "https://tapxflow.com";
const PROXY_SETTINGS_WINDOW: &str = "proxy-settings";
const EDITOR_DEEP_LINK_URL: &str = "huimeng-editor://open";

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
mod chrome;
mod locale;
#[cfg(target_os = "macos")]
mod macos_chrome;
mod menu;
mod proxy;
mod updater;
use locale::DesktopLocale;
use proxy::ProxySettings;

#[derive(Default)]
struct ProxySettingsLock(Mutex<()>);

pub(crate) fn app_locale(app: &tauri::AppHandle) -> DesktopLocale {
    *app.state::<DesktopLocale>()
}

pub fn cloud_entry_url() -> String {
    #[cfg(debug_assertions)]
    if let Ok(raw) = std::env::var("HUIMENG_DESKTOP_CLOUD_URL") {
        let trimmed = raw.trim();
        if let Ok(parsed) = Url::parse(trimmed) {
            let host = parsed.host_str().unwrap_or("");
            let allowed_https =
                parsed.scheme() == "https" && matches!(host, "tapxflow.com" | "www.tapxflow.com");
            let allowed_local =
                parsed.scheme() == "http" && matches!(host, "localhost" | "127.0.0.1");
            if allowed_https || allowed_local {
                return trimmed.to_string();
            }
        }
    }
    CLOUD_URL.to_string()
}

pub fn cloud_base_origin() -> String {
    let entry = cloud_entry_url();
    Url::parse(&entry)
        .ok()
        .map(|u| u.origin().ascii_serialization())
        .filter(|o| o != "null")
        .unwrap_or_else(|| PROD_BASE_URL.to_string())
}

fn cloud_webview(app: &tauri::AppHandle) -> Option<Webview> {
    #[cfg(target_os = "windows")]
    {
        app.get_webview(chrome::CLOUD_WEBVIEW)
    }
    #[cfg(not(target_os = "windows"))]
    {
        app.get_webview("main")
    }
}

fn normalize_cloud_origin(url: &Url) -> Option<String> {
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let host = url.host_str()?.to_ascii_lowercase();
    if url.scheme() == "https"
        && url.port_or_known_default() == Some(443)
        && matches!(host.as_str(), "tapxflow.com" | "www.tapxflow.com")
    {
        return Some(PROD_BASE_URL.to_string());
    }
    let serialized = url.origin().ascii_serialization();
    (serialized != "null").then_some(serialized)
}

pub(crate) fn is_same_cloud_origin(expected_base: &str, actual: &Url) -> bool {
    let Ok(expected) = Url::parse(expected_base) else {
        return false;
    };
    matches!(
        (normalize_cloud_origin(&expected), normalize_cloud_origin(actual)),
        (Some(lhs), Some(rhs)) if lhs == rhs
    )
}

pub(crate) fn is_valid_editor_deep_link(raw: &str) -> bool {
    let Ok(url) = Url::parse(raw.trim()) else {
        return false;
    };
    if url.scheme() != "huimeng-editor" {
        return false;
    }
    match url.host_str() {
        None | Some("") => true,
        Some(host) => host.eq_ignore_ascii_case("open"),
    }
}

#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
fn parse_windows_protocol_command_exe(reg_output: &str) -> Option<PathBuf> {
    for line in reg_output.lines() {
        let lower = line.to_ascii_lowercase();
        let Some(pos) = lower.find("reg_sz") else {
            continue;
        };
        let rest = line[pos + "reg_sz".len()..].trim();
        if rest.is_empty() {
            continue;
        }
        let exe = if let Some(after_quote) = rest.strip_prefix('"') {
            after_quote.split('"').next().unwrap_or("")
        } else {
            rest.split_whitespace().next().unwrap_or("")
        };
        let exe = exe.trim();
        if !exe.is_empty() && exe.to_ascii_lowercase().ends_with(".exe") {
            return Some(PathBuf::from(exe));
        }
    }
    None
}

fn is_huimeng_editor_installed() -> bool {
    #[cfg(target_os = "macos")]
    {
        let mut candidates = vec![
            PathBuf::from("/Applications/huimeng-editor.app"),
            PathBuf::from("/Applications/慧梦剪辑.app"),
        ];
        if let Some(home) = dirs::home_dir() {
            candidates.push(home.join("Applications").join("huimeng-editor.app"));
            candidates.push(home.join("Applications").join("慧梦剪辑.app"));
        }
        return candidates.iter().any(|p| p.exists());
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;

        let mut candidates = Vec::new();
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            let base = PathBuf::from(local);
            candidates.push(base.join("huimeng-editor").join("huimeng-editor.exe"));
            candidates.push(
                base.join("Programs")
                    .join("huimeng-editor")
                    .join("huimeng-editor.exe"),
            );
        }
        if let Some(pf) = std::env::var_os("ProgramFiles") {
            candidates.push(
                PathBuf::from(pf)
                    .join("huimeng-editor")
                    .join("huimeng-editor.exe"),
            );
        }
        if candidates.iter().any(|p| p.is_file()) {
            return true;
        }
        for key in [
            r"HKCU\Software\Classes\huimeng-editor\shell\open\command",
            r"HKLM\Software\Classes\huimeng-editor\shell\open\command",
        ] {
            if let Ok(output) = std::process::Command::new("reg")
                .args(["query", key, "/ve"])
                .creation_flags(0x0800_0000)
                .output()
            {
                if output.status.success() {
                    let text = String::from_utf8_lossy(&output.stdout);
                    if parse_windows_protocol_command_exe(&text).is_some_and(|exe| exe.is_file()) {
                        return true;
                    }
                }
            }
        }
        return false;
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        false
    }
}

fn open_editor_download_fallback(app: &tauri::AppHandle) {
    let base_origin = cloud_base_origin();
    let download_url = format!("{base_origin}/download#editor");
    let _ = app.opener().open_url(download_url, None::<&str>);
    let locale = app_locale(app);
    app.dialog()
        .message(locale.text(
            "未检测到已安装的「慧梦剪辑」客户端，已为你打开下载页。",
            "Huimeng Editor was not detected on this device. The download page has been opened.",
        ))
        .title(locale.text("打开慧梦剪辑", "Open Huimeng Editor"))
        .kind(MessageDialogKind::Info)
        .show(|_| {});
}

pub(crate) fn launch_editor_url_or_download(app: &tauri::AppHandle, editor_url: &str) {
    let target = if is_valid_editor_deep_link(editor_url) {
        editor_url.trim()
    } else {
        EDITOR_DEEP_LINK_URL
    };
    #[cfg(target_os = "windows")]
    if !is_huimeng_editor_installed() {
        open_editor_download_fallback(app);
        return;
    }
    if app.opener().open_url(target, None::<&str>).is_ok() {
        return;
    }
    open_editor_download_fallback(app);
}

pub(crate) fn handle_cloud_navigation(app: &tauri::AppHandle, url: &tauri::Url) -> bool {
    if url.scheme() == "huimeng-editor" {
        if is_valid_editor_deep_link(url.as_str()) {
            let handle = app.clone();
            let raw_url = url.as_str().to_string();
            tauri::async_runtime::spawn(async move {
                launch_editor_url_or_download(&handle, &raw_url);
            });
        }
        return false;
    }
    true
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CloudNewWindowAction {
    LaunchEditor(String),
    OpenExternal(String),
    Block,
}

pub(crate) fn classify_cloud_new_window_action(url: &tauri::Url) -> CloudNewWindowAction {
    if url.scheme() == "huimeng-editor" {
        return if is_valid_editor_deep_link(url.as_str()) {
            CloudNewWindowAction::LaunchEditor(url.as_str().to_string())
        } else {
            CloudNewWindowAction::Block
        };
    }
    if matches!(url.scheme(), "http" | "https") && url.host_str().is_some() {
        return CloudNewWindowAction::OpenExternal(url.as_str().to_string());
    }
    if url.scheme() == "mailto" && !url.path().trim().is_empty() {
        return CloudNewWindowAction::OpenExternal(url.as_str().to_string());
    }
    CloudNewWindowAction::Block
}

pub(crate) fn handle_cloud_new_window(
    app: &tauri::AppHandle,
    url: &tauri::Url,
) -> NewWindowResponse<tauri::Wry> {
    match classify_cloud_new_window_action(url) {
        CloudNewWindowAction::LaunchEditor(raw_url) => {
            let handle = app.clone();
            tauri::async_runtime::spawn(async move {
                launch_editor_url_or_download(&handle, &raw_url);
            });
        }
        CloudNewWindowAction::OpenExternal(raw_url) => {
            let handle = app.clone();
            tauri::async_runtime::spawn(async move {
                let _ = handle.opener().open_url(raw_url, None::<&str>);
            });
        }
        CloudNewWindowAction::Block => {}
    }
    NewWindowResponse::Deny
}

pub(crate) fn open_huimeng_editor(app: &tauri::AppHandle) {
    let base_origin = cloud_base_origin();
    // 若云端主窗口已同源加载且本机已安装慧梦剪辑，优先通知网页侧签发一次性 SSO 票据并唤起 huimeng-editor://。
    if let Some(webview) = cloud_webview(app) {
        let same_origin = webview
            .url()
            .ok()
            .is_some_and(|u| is_same_cloud_origin(&base_origin, &u));
        if same_origin && is_huimeng_editor_installed() {
            if webview
                .eval(
                    "(function(){if(window.__HM_DESKTOP_SSO_BRIDGE__){window.dispatchEvent(new CustomEvent('hm:open-huimeng-editor'));}else{window.location.href='huimeng-editor://open';}})();",
                )
                .is_ok()
            {
                return;
            }
        }
    }
    launch_editor_url_or_download(app, EDITOR_DEEP_LINK_URL);
}

fn proxy_error(locale: DesktopLocale, message: String) -> String {
    if locale.code() == "zh-CN" {
        return message;
    }
    match message.as_str() {
        "请输入代理主机名或 IP 地址，不要包含协议、端口、路径或账号密码。" =>
            "Enter a proxy hostname or IP address without a scheme, port, path or credentials.",
        "代理端口必须在 1 到 65535 之间。" => "The proxy port must be between 1 and 65535.",
        "当前版本不支持 HTTP 代理的 80 端口，请改用其他 HTTP 代理端口或 SOCKS5。" =>
            "HTTP proxy port 80 is not supported in this version. Use another HTTP proxy port or SOCKS5.",
        "当前 macOS 客户端暂不支持 IPv6 代理地址，请改用 IPv4 地址或主机名。" =>
            "IPv6 proxy addresses are not supported on macOS yet. Use an IPv4 address or hostname.",
        "代理配置保存失败，请检查本地配置目录的写入权限后重试。" =>
            "Unable to save the proxy settings. Check write permissions for the local settings folder and try again.",
        "代理配置读取失败，请在“网络代理”中重新保存配置。" =>
            "Unable to read the proxy settings. Open Network Proxy and save your settings again.",
        "代理配置已损坏，请在“网络代理”中重新保存配置。" =>
            "The proxy settings file is invalid. Open Network Proxy and save your settings again.",
        _ => "Unable to use the proxy settings. Open Network Proxy and save your settings again.",
    }
    .to_string()
}

fn proxy_settings_path(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    app.path()
        .app_config_dir()
        .map(|dir| dir.join("proxy.json"))
        .map_err(|_| {
            app_locale(app)
                .text(
                    "无法读取本地配置目录，请重启应用后重试。",
                    "Unable to access the local settings folder. Restart the app and try again.",
                )
                .to_string()
        })
}

fn load_proxy_settings(app: &tauri::AppHandle) -> Result<ProxySettings, String> {
    proxy::load(&proxy_settings_path(app)?).map_err(|message| proxy_error(app_locale(app), message))
}

pub(crate) fn is_local_settings_url(url: &tauri::Url) -> bool {
    let bundled = (url.scheme() == "tauri" && url.host_str() == Some("localhost"))
        || (matches!(url.scheme(), "http" | "https") && url.host_str() == Some("tauri.localhost"));
    #[cfg(debug_assertions)]
    let development =
        url.scheme() == "http" && url.host_str() == Some("localhost") && url.port() == Some(1420);
    #[cfg(not(debug_assertions))]
    let development = false;
    bundled || development
}

// 远程业务页面不能读写本机代理配置。
fn require_settings_window(window: &WebviewWindow) -> Result<(), String> {
    if window.label() == PROXY_SETTINGS_WINDOW
        && window.url().is_ok_and(|url| is_local_settings_url(&url))
    {
        Ok(())
    } else {
        Err(app_locale(window.app_handle())
            .text(
                "请从桌面端的“设置 → 网络代理”打开配置窗口。",
                "Open Settings → Network Proxy from the desktop app menu.",
            )
            .to_string())
    }
}

#[tauri::command]
fn get_desktop_locale(
    app: tauri::AppHandle,
    window: WebviewWindow,
) -> Result<&'static str, String> {
    require_settings_window(&window)?;
    Ok(app_locale(&app).code())
}

#[tauri::command]
fn get_proxy_settings(
    app: tauri::AppHandle,
    window: WebviewWindow,
) -> Result<ProxySettings, String> {
    require_settings_window(&window)?;
    load_proxy_settings(&app)
}

#[tauri::command]
fn save_proxy_settings(
    app: tauri::AppHandle,
    window: WebviewWindow,
    state: tauri::State<'_, ProxySettingsLock>,
    settings: ProxySettings,
) -> Result<ProxySettings, String> {
    require_settings_window(&window)?;
    let _guard = state.0.lock().map_err(|_| {
        app_locale(&app)
            .text(
                "代理配置暂时无法保存，请重启应用后重试。",
                "Unable to save the proxy settings right now. Restart the app and try again.",
            )
            .to_string()
    })?;
    proxy::save(&proxy_settings_path(&app)?, settings)
        .map_err(|message| proxy_error(app_locale(&app), message))
}

fn show_proxy_settings(app: &tauri::AppHandle) -> tauri::Result<()> {
    if let Some(window) = app.get_webview_window(PROXY_SETTINGS_WINDOW) {
        window.show()?;
        window.unminimize()?;
        return window.set_focus();
    }
    let builder = WebviewWindowBuilder::new(
        app,
        PROXY_SETTINGS_WINDOW,
        WebviewUrl::App("index.html".into()),
    )
    .title(app_locale(app).text("网络代理 · 慧梦", "Network Proxy · Huimeng"))
    .inner_size(540.0, 680.0)
    .min_inner_size(400.0, 500.0)
    .on_navigation(is_local_settings_url);
    #[cfg(target_os = "windows")]
    let builder = builder.data_directory(
        app.path()
            .app_local_data_dir()?
            .join("proxy-settings-webview"),
    );
    let window = builder.build()?;
    let _ = window.show();
    let _ = window.unminimize();
    let _ = window.set_focus();
    Ok(())
}

#[cfg(target_os = "windows")]
fn build_main_window(app: &tauri::AppHandle, settings: &ProxySettings) -> Result<(), String> {
    chrome::build_window(app, settings)
}

#[cfg(not(target_os = "windows"))]
fn build_main_window(app: &tauri::AppHandle, settings: &ProxySettings) -> Result<(), String> {
    let entry_url = cloud_entry_url();
    let mut builder = WebviewWindowBuilder::new(
        app,
        "main",
        WebviewUrl::External(entry_url.parse().expect("valid cloud url")),
    )
    .title(app_locale(app).text("慧梦桌面端", "Huimeng"))
    .inner_size(1440.0, 900.0);
    if let Some(url) = settings
        .proxy_url()
        .map_err(|message| proxy_error(app_locale(app), message))?
    {
        builder = builder.proxy_url(url);
    }
    let nav_app = app.clone();
    let new_window_app = app.clone();
    let download_app = app.clone();
    builder
        .on_navigation(move |url| handle_cloud_navigation(&nav_app, url))
        .on_new_window(move |url, _features| handle_cloud_new_window(&new_window_app, &url))
        .on_download(move |_webview, event| handle_cloud_download_event(&download_app, event))
        .build()
        .and_then(|window| {
            #[cfg(target_os = "macos")]
            window.with_webview(|webview| {
                use objc2_app_kit::NSWindow;

                // with_webview 保证此处运行在 AppKit 主线程，窗口句柄在回调期间有效。
                let ns_window = unsafe { &*webview.ns_window().cast::<NSWindow>() };
                macos_chrome::install_separator(ns_window);
            })?;
            Ok(window)
        })
        .map_err(|err| {
            eprintln!("[desktop] 创建主窗口失败：{err}");
            app_locale(app)
                .text(
                    "无法打开慧梦，请检查网络代理配置后重启应用。",
                    "Unable to open Huimeng. Check your network proxy settings and restart the app.",
                )
                .to_string()
        })?;
    Ok(())
}

static LAST_DOWNLOAD_DIR: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();
const LAST_DOWNLOAD_DIR_FILE: &str = "last-download-dir.txt";

fn last_download_dir_cache() -> &'static Mutex<Option<PathBuf>> {
    LAST_DOWNLOAD_DIR.get_or_init(|| Mutex::new(None))
}

fn last_download_dir_file(app: &tauri::AppHandle) -> Option<PathBuf> {
    app.path()
        .app_config_dir()
        .ok()
        .map(|d| d.join(LAST_DOWNLOAD_DIR_FILE))
}

fn sanitize_download_filename(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || c.is_control() {
                '_'
            } else {
                c
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches(|c: char| c.is_whitespace() || c == '.');
    if trimmed.is_empty() {
        return "download".to_string();
    }
    let stem = trimmed.split('.').next().unwrap_or(trimmed);
    let is_reserved = matches!(
        stem.to_ascii_uppercase().as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    );
    if is_reserved {
        format!("_{trimmed}")
    } else {
        trimmed.to_string()
    }
}

fn is_generic_download_name(name: &str) -> bool {
    let trimmed = name.trim();
    trimmed.is_empty() || trimmed.eq_ignore_ascii_case("unknown")
}

fn suggested_download_filename(destination: &Path, url: &str) -> String {
    let is_inline_url = url.starts_with("blob:") || url.starts_with("data:");
    if let Some(file_name) = destination.file_name().and_then(|n| n.to_str()) {
        if !is_generic_download_name(file_name) {
            return sanitize_download_filename(file_name);
        }
    }
    if !is_inline_url {
        let without_fragment = url.split('#').next().unwrap_or(url);
        let without_query = without_fragment
            .split('?')
            .next()
            .unwrap_or(without_fragment);
        if let Some(tail) = without_query.rsplit('/').next() {
            if !tail.trim().is_empty() {
                return sanitize_download_filename(tail);
            }
        }
    }
    "download".to_string()
}

fn resolve_initial_download_dir(app: &tauri::AppHandle) -> Option<PathBuf> {
    if let Ok(guard) = last_download_dir_cache().lock() {
        if let Some(dir) = guard.as_ref() {
            if dir.is_dir() {
                return Some(dir.clone());
            }
        }
    }
    if let Some(path) = last_download_dir_file(app) {
        if let Ok(raw) = std::fs::read_to_string(&path) {
            let trimmed = raw.trim();
            let candidate = PathBuf::from(trimmed);
            if !trimmed.is_empty() && candidate.is_dir() {
                if let Ok(mut guard) = last_download_dir_cache().lock() {
                    *guard = Some(candidate.clone());
                }
                return Some(candidate);
            }
        }
    }
    if let Some(dir) = dirs::download_dir().filter(|d| d.is_dir()) {
        return Some(dir);
    }
    let fallback = dirs::home_dir()?.join(".huimeng").join("downloads");
    let _ = std::fs::create_dir_all(&fallback);
    fallback.is_dir().then_some(fallback)
}

fn remember_download_dir(app: &tauri::AppHandle, dir: &Path) {
    if let Ok(mut guard) = last_download_dir_cache().lock() {
        *guard = Some(dir.to_path_buf());
    }
    if let Some(path) = last_download_dir_file(app) {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(path, dir.to_string_lossy().as_bytes());
    }
}

fn pick_download_destination(
    app: &tauri::AppHandle,
    suggested_name: &str,
    initial_dir: Option<PathBuf>,
) -> Option<PathBuf> {
    let locale = app_locale(app);
    let mut dialog = rfd::FileDialog::new()
        .set_title(locale.text("保存文件", "Save File"))
        .set_file_name(suggested_name)
        .set_can_create_directories(true);
    if let Some(dir) = initial_dir.filter(|d| d.is_dir()) {
        dialog = dialog.set_directory(dir);
    }
    #[cfg(target_os = "windows")]
    {
        if let Some(ext) = Path::new(suggested_name)
            .extension()
            .and_then(|e| e.to_str())
            .filter(|e| (1..=10).contains(&e.len()) && e.chars().all(|c| c.is_ascii_alphanumeric()))
        {
            let ext = ext.to_ascii_lowercase();
            dialog = dialog
                .add_filter(
                    format!("{} (*.{})", ext.to_ascii_uppercase(), ext),
                    &[ext.as_str()],
                )
                .add_filter(locale.text("所有文件", "All Files"), &["*"]);
        }
        return std::thread::spawn(move || dialog.save_file())
            .join()
            .ok()
            .flatten();
    }
    #[cfg(not(target_os = "windows"))]
    dialog.save_file()
}

pub(crate) fn handle_cloud_download_event(app: &tauri::AppHandle, event: DownloadEvent) -> bool {
    match event {
        DownloadEvent::Requested { url, destination } => {
            let suggested = suggested_download_filename(destination, url.as_str());
            let initial_dir = resolve_initial_download_dir(app);
            match pick_download_destination(app, &suggested, initial_dir) {
                Some(chosen) => {
                    if let Some(parent) = chosen.parent() {
                        if !parent.as_os_str().is_empty() {
                            let _ = std::fs::create_dir_all(parent);
                            remember_download_dir(app, parent);
                        }
                    }
                    if chosen.is_file() {
                        let _ = std::fs::remove_file(&chosen);
                    }
                    *destination = chosen;
                    true
                }
                None => false,
            }
        }
        DownloadEvent::Finished { path, success, .. } => {
            if success {
                if let Some(p) = path {
                    println!("[download] saved: {}", p.display());
                }
            }
            true
        }
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        classify_cloud_new_window_action, is_local_settings_url, is_same_cloud_origin,
        is_valid_editor_deep_link, parse_windows_protocol_command_exe, sanitize_download_filename,
        suggested_download_filename, CloudNewWindowAction,
    };
    use std::path::{Path, PathBuf};
    use url::Url;

    #[test]
    fn settings_navigation_only_allows_local_app_origins() {
        for url in [
            "tauri://localhost/index.html",
            "http://tauri.localhost/index.html",
        ] {
            assert!(is_local_settings_url(&url.parse().unwrap()));
        }
        for url in [
            "https://tapxflow.com/",
            "https://tauri.localhost.attacker.example/",
            "tauri://attacker.example/",
            "file:///tmp/settings.html",
        ] {
            assert!(!is_local_settings_url(&url.parse().unwrap()));
        }
    }

    #[test]
    fn suggested_download_filename_preserves_blob_extension_and_unicode() {
        assert_eq!(
            suggested_download_filename(
                Path::new("/Users/ruoshui/Downloads/image-1798208284.png"),
                "blob:https://tapxflow.com/48de7670-a2c4-4c1b-bea5-53257a358501",
            ),
            "image-1798208284.png"
        );
        assert_eq!(
            suggested_download_filename(
                Path::new("/Users/ruoshui/Downloads/角色三视图 (1).png"),
                "blob:https://tapxflow.com/48de7670-a2c4-4c1b-bea5-53257a358501",
            ),
            "角色三视图 (1).png"
        );
    }

    #[test]
    fn sanitize_download_filename_handles_illegal_and_reserved_names() {
        assert_eq!(
            sanitize_download_filename("..a/b\\c:d*e?f\"g<h>i|j\n.."),
            "a_b_c_d_e_f_g_h_i_j_"
        );
        assert_eq!(sanitize_download_filename("CON.png"), "_CON.png");
        assert_eq!(sanitize_download_filename("nul"), "_nul");
        assert_eq!(sanitize_download_filename(" ... "), "download");
    }

    #[test]
    fn suggested_download_filename_falls_back_on_generic_or_empty_destination() {
        assert_eq!(
            suggested_download_filename(
                Path::new("/Users/ruoshui/Downloads/Unknown"),
                "https://cdn.example.com/assets/poster.webp?token=abc#top",
            ),
            "poster.webp"
        );
        assert_eq!(
            suggested_download_filename(
                Path::new(""),
                "blob:https://tapxflow.com/48de7670-a2c4-4c1b-bea5-53257a358501",
            ),
            "download"
        );
    }

    #[test]
    fn normalizes_official_cloud_origins_and_rejects_spoofs() {
        assert!(is_same_cloud_origin(
            "https://tapxflow.com",
            &Url::parse("https://tapxflow.com/studio").unwrap()
        ));
        assert!(is_same_cloud_origin(
            "https://tapxflow.com",
            &Url::parse("https://www.tapxflow.com/studio").unwrap()
        ));
        assert!(is_same_cloud_origin(
            "https://www.tapxflow.com",
            &Url::parse("https://tapxflow.com/").unwrap()
        ));
        assert!(is_same_cloud_origin(
            "http://localhost:3011",
            &Url::parse("http://localhost:3011/studio").unwrap()
        ));
        assert!(!is_same_cloud_origin(
            "https://tapxflow.com",
            &Url::parse("http://tapxflow.com/studio").unwrap()
        ));
        assert!(!is_same_cloud_origin(
            "https://tapxflow.com",
            &Url::parse("https://tapxflow.com:8443/studio").unwrap()
        ));
        assert!(!is_same_cloud_origin(
            "https://tapxflow.com",
            &Url::parse("https://tapxflow.com.evil.example/studio").unwrap()
        ));
    }

    #[test]
    fn validates_editor_deep_link_scheme_and_host() {
        assert!(is_valid_editor_deep_link("huimeng-editor://open"));
        assert!(is_valid_editor_deep_link("huimeng-editor://open?ticket=hm_sso_123"));
        assert!(!is_valid_editor_deep_link("https://tapxflow.com/open"));
        assert!(!is_valid_editor_deep_link("huimeng-editor://settings"));
    }

    #[test]
    fn parses_windows_protocol_command_executable() {
        let reg = "HKEY_CURRENT_USER\\Software\\Classes\\huimeng-editor\\shell\\open\\command\r\n    (Default)    REG_SZ    \"D:\\Apps\\huimeng-editor\\huimeng-editor.exe\" \"%1\"\r\n";
        assert_eq!(
            parse_windows_protocol_command_exe(reg),
            Some(PathBuf::from(r"D:\Apps\huimeng-editor\huimeng-editor.exe"))
        );
        let unquoted = "    (Default)    REG_SZ    C:\\huimeng-editor.exe %1\n";
        assert_eq!(
            parse_windows_protocol_command_exe(unquoted),
            Some(PathBuf::from(r"C:\huimeng-editor.exe"))
        );
        assert_eq!(
            parse_windows_protocol_command_exe("    (Default)    REG_SZ    \"C:\\bad\\script.bat\" \"%1\""),
            None
        );
        assert_eq!(parse_windows_protocol_command_exe("ERROR: unable to find key"), None);
    }

    #[test]
    fn classifies_cloud_new_window_actions_safely() {
        assert_eq!(
            classify_cloud_new_window_action(
                &Url::parse("https://tapxflow.com/download#editor").unwrap()
            ),
            CloudNewWindowAction::OpenExternal("https://tapxflow.com/download#editor".to_string())
        );
        assert_eq!(
            classify_cloud_new_window_action(
                &Url::parse("https://github.com/ruoshuidegit/huimeng-editor/releases/latest")
                    .unwrap()
            ),
            CloudNewWindowAction::OpenExternal(
                "https://github.com/ruoshuidegit/huimeng-editor/releases/latest".to_string()
            )
        );
        assert_eq!(
            classify_cloud_new_window_action(&Url::parse("mailto:support@tapxflow.com").unwrap()),
            CloudNewWindowAction::OpenExternal("mailto:support@tapxflow.com".to_string())
        );
        assert_eq!(
            classify_cloud_new_window_action(
                &Url::parse("huimeng-editor://open?ticket=hm_sso_123").unwrap()
            ),
            CloudNewWindowAction::LaunchEditor(
                "huimeng-editor://open?ticket=hm_sso_123".to_string()
            )
        );
        for blocked in [
            "huimeng-editor://settings",
            "javascript:alert(1)",
            "about:blank",
            "file:///etc/passwd",
            "data:text/html,x",
        ] {
            assert_eq!(
                classify_cloud_new_window_action(&Url::parse(blocked).unwrap()),
                CloudNewWindowAction::Block,
                "expected {blocked} to be blocked"
            );
        }
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let locale = DesktopLocale::detect();
    tauri::Builder::default()
        // 关闭默认注入的 init-iife.js（避免无远程 IPC 权限的云端页面点击 <a target="_blank"> 被提前 preventDefault 吞掉），统一由 on_new_window 安全分发。
        .plugin(
            tauri_plugin_opener::Builder::new()
                .open_js_links_on_click(false)
                .build(),
        )
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .manage(locale)
        .manage(ProxySettingsLock::default())
        .manage(updater::UpdaterState::default())
        .invoke_handler(tauri::generate_handler![
            get_desktop_locale,
            chrome::get_chrome_state,
            chrome::desktop_window_action,
            get_proxy_settings,
            save_proxy_settings
        ])
        .menu(move |app| menu::build(app, locale))
        .on_menu_event(|app, event| {
            if event.id().as_ref() == "local-editor" {
                let handle = app.clone();
                tauri::async_runtime::spawn(async move {
                    open_huimeng_editor(&handle);
                });
            } else if event.id().as_ref() == PROXY_SETTINGS_WINDOW {
                let handle = app.clone();
                tauri::async_runtime::spawn(async move {
                    if let Err(err) = show_proxy_settings(&handle) {
                        eprintln!("[desktop] 打开代理设置失败：{err}");
                        handle
                            .dialog()
                            .message(app_locale(&handle).text(
                                "无法打开网络代理设置，请重启应用后重试。",
                                "Unable to open Network Proxy. Restart the app and try again.",
                            ))
                            .kind(MessageDialogKind::Error)
                            .show(|_| {});
                    }
                });
            } else if event.id().as_ref() == "check-for-updates" {
                let handle = app.clone();
                tauri::async_runtime::spawn(async move {
                    let locale = app_locale(&handle);
                    let settings = handle
                        .try_state::<ProxySettings>()
                        .map(|settings| settings.inner().clone())
                        .map(Ok)
                        .unwrap_or_else(|| load_proxy_settings(&handle));
                    match settings {
                        Ok(settings) => updater::check(handle, settings, locale, true).await,
                        Err(message) => handle
                            .dialog()
                            .message(message)
                            .title(locale.text("请检查网络代理", "Check Network Proxy"))
                            .kind(MessageDialogKind::Error)
                            .show(|_| {}),
                    }
                });
            }
        })
        .setup(|app| {
            // 本地设置不依赖云端，代理配置损坏或离线时仍可恢复。
            let settings = load_proxy_settings(app.handle());
            match settings.and_then(|settings| {
                build_main_window(app.handle(), &settings)?;
                Ok(settings)
            }) {
                Ok(settings) => {
                    app.manage(settings.clone());
                    let handle = app.handle().clone();
                    let locale = app_locale(&handle);
                    tauri::async_runtime::spawn(async move {
                        updater::check(handle, settings, locale, false).await;
                    });
                }
                Err(message) => {
                    show_proxy_settings(app.handle())?;
                    app.dialog()
                        .message(message)
                        .title(
                            app_locale(app.handle()).text("请检查网络代理", "Check Network Proxy"),
                        )
                        .kind(MessageDialogKind::Error)
                        .show(|_| {});
                }
            }
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|_app_handle, _event| {});
}
