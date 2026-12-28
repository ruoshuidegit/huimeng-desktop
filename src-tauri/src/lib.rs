use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use tauri::webview::DownloadEvent;
#[cfg(not(target_os = "windows"))]
use tauri::webview::PageLoadEvent;
use tauri::{Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder};
use tauri_plugin_dialog::{DialogExt, MessageDialogKind};

const CLOUD_URL: &str = "https://tapxflow.com/?client=desktop";
const PROXY_SETTINGS_WINDOW: &str = "proxy-settings";
pub const LOCAL_EDITOR_WINDOW: &str = "local-editor";

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
mod chrome;
mod editor_bridge;
pub mod editor_core;
mod locale;
#[cfg(target_os = "macos")]
mod macos_chrome;
mod menu;
mod proxy;
pub mod security;
pub mod sso_bridge;
mod updater;
use locale::DesktopLocale;
use proxy::ProxySettings;

#[derive(Default)]
struct ProxySettingsLock(Mutex<()>);

pub(crate) fn app_locale(app: &tauri::AppHandle) -> DesktopLocale {
    *app.state::<DesktopLocale>()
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

pub(crate) fn resolve_proxy_settings(app: &tauri::AppHandle) -> ProxySettings {
    app.try_state::<ProxySettings>()
        .map(|s| s.inner().clone())
        .or_else(|| load_proxy_settings(app).ok())
        .unwrap_or_default()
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
    // WebView2 不允许同一数据目录的窗口使用不同代理参数。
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

pub fn show_local_editor(app: &tauri::AppHandle) -> tauri::Result<()> {
    let editor_only = cfg!(feature = "editor-only");
    if let Some(window) = app.get_webview_window(LOCAL_EDITOR_WINDOW) {
        window.show()?;
        window.unminimize()?;
        window.set_focus()?;
        sso_bridge::emit_cloud_auth_changed(app, &editor_core::cloud::current_cloud_auth_status_local());
        if !editor_only {
            let handle = app.clone();
            tauri::async_runtime::spawn(async move {
                sso_bridge::reconcile_now(handle).await;
            });
        }
        return Ok(());
    }
    let builder = WebviewWindowBuilder::new(
        app,
        LOCAL_EDITOR_WINDOW,
        WebviewUrl::App(if std::env::args().any(|arg| arg == "--editor-styles") {
            "index.html?view=editor&section=styles"
        } else { "index.html?view=editor" }.into()),
    )
    .title(app_locale(app).text("本地自动剪辑 · 慧梦", "Local Auto Editor · Huimeng"))
    .inner_size(1380.0, 880.0)
    .min_inner_size(1024.0, 680.0)
    .theme(Some(tauri::Theme::Dark))
    .on_navigation(is_local_settings_url);
    #[cfg(target_os = "windows")]
    let builder = builder.data_directory(
        app.path()
            .app_local_data_dir()?
            .join("local-editor-webview"),
    );
    let window = builder.build()?;
    let focus_app = app.clone();
    window.on_window_event(move |event| {
        if let tauri::WindowEvent::Focused(true) = event {
            sso_bridge::emit_cloud_auth_changed(
                &focus_app,
                &editor_core::cloud::current_cloud_auth_status_local(),
            );
            if !editor_only {
                let handle = focus_app.clone();
                tauri::async_runtime::spawn(async move {
                    sso_bridge::reconcile_now(handle).await;
                });
            }
        }
    });
    if !editor_only {
        let handle = app.clone();
        tauri::async_runtime::spawn(async move {
            sso_bridge::reconcile_now(handle).await;
        });
    }
    let _ = window.show();
    let _ = window.unminimize();
    let _ = window.set_focus();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{is_local_settings_url, sanitize_download_filename, suggested_download_filename};
    use std::path::Path;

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
        assert_eq!(
            suggested_download_filename(
                Path::new("/Users/ruoshui/Downloads/第一幕分镜.zip"),
                "blob:https://tapxflow.com/48de7670-a2c4-4c1b-bea5-53257a358501",
            ),
            "第一幕分镜.zip"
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
                "https://cdn.example.com/assets/video.mp4?exp=123#frag",
            ),
            "video.mp4"
        );
        assert_eq!(
            suggested_download_filename(
                Path::new("/Users/ruoshui/Downloads/Unknown"),
                "blob:https://tapxflow.com/48de7670-a2c4-4c1b-bea5-53257a358501",
            ),
            "download"
        );
        assert_eq!(
            suggested_download_filename(
                Path::new(""),
                "blob:https://tapxflow.com/48de7670-a2c4-4c1b-bea5-53257a358501",
            ),
            "download"
        );
    }
}

#[cfg(target_os = "windows")]
fn build_main_window(app: &tauri::AppHandle, settings: &ProxySettings) -> Result<(), String> {
    chrome::build_window(app, settings)
}

#[cfg(not(target_os = "windows"))]
fn build_main_window(app: &tauri::AppHandle, settings: &ProxySettings) -> Result<(), String> {
    let entry_url = sso_bridge::cloud_entry_url();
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
    let page_load_app = app.clone();
    let focus_app = app.clone();
    let download_app = app.clone();
    builder
        .on_page_load(move |_webview, payload| {
            if matches!(payload.event(), PageLoadEvent::Finished) {
                let handle = page_load_app.clone();
                tauri::async_runtime::spawn(async move {
                    sso_bridge::reconcile_now(handle).await;
                });
            }
        })
        .on_download(move |_webview, event| handle_cloud_download_event(&download_app, event))
        .build()
        .and_then(|window| {
            window.on_window_event(move |event| {
                if let tauri::WindowEvent::Focused(true) = event {
                    let handle = focus_app.clone();
                    tauri::async_runtime::spawn(async move {
                        sso_bridge::reconcile_now(handle).await;
                    });
                }
            });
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
            app_locale(app).text(
                "无法打开慧梦，请检查网络代理配置后重启应用。",
                "Unable to open Huimeng. Check your network proxy settings and restart the app.",
            ).to_string()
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
    let archive = editor_core::model::default_archive_dir()?;
    let _ = std::fs::create_dir_all(&archive);
    archive.is_dir().then_some(archive)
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
    // 不可调用 tauri-plugin-dialog 的 blocking_save_file：它在主线程派发并阻塞等待，
    // 而 macOS on_download 回调本身已在 AppKit 主线程，会直接死锁。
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
        // 在独立 STA 线程弹出 IFileSaveDialog，避免 WebView2 DownloadStarting 同步回调
        // 内的 COM 重入错误及跨线程 HWND 死锁。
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
                    // 系统保存弹窗已二次确认替换，先删除旧文件避免 WKDownload 失败或 WebView2 自动重命名。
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

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let locale = DesktopLocale::detect();
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .manage(locale)
        .manage(ProxySettingsLock::default())
        .manage(editor_bridge::CloudPullCancelState::default())
        .manage(sso_bridge::SsoBridgeState::default())
        .manage(updater::UpdaterState::default())
        .invoke_handler(tauri::generate_handler![
            get_desktop_locale,
            chrome::get_chrome_state,
            chrome::desktop_window_action,
            get_proxy_settings,
            save_proxy_settings,
            editor_bridge::editor_get_bootstrap,
            editor_bridge::editor_pick_file,
            editor_bridge::editor_pick_videos,
            editor_bridge::editor_open_video,
            editor_bridge::editor_open_videos,
            editor_bridge::editor_append_videos,
            editor_bridge::editor_open_project,
            editor_bridge::editor_analyze,
            editor_bridge::editor_smart_polish,
            editor_bridge::editor_preview_polish,
            editor_bridge::editor_preview_audio,
            editor_bridge::editor_extract_frames,
            editor_bridge::editor_import_srt,
            editor_bridge::editor_auto_subtitles,
            editor_bridge::editor_preview_style,
            editor_bridge::editor_set_packaging,
            editor_bridge::editor_analyze_script,
            editor_bridge::editor_apply_script,
            editor_bridge::editor_upsert_overlay,
            editor_bridge::editor_remove_overlay,
            editor_bridge::editor_replace_subtitle,
            editor_bridge::editor_split_clip,
            editor_bridge::editor_extract_audio,
            editor_bridge::editor_apply_draft,
            editor_bridge::editor_discard_draft,
            editor_bridge::editor_undo,
            editor_bridge::editor_redo,
            editor_bridge::editor_save_score_plan,
            editor_bridge::editor_save_project_score,
            editor_bridge::editor_update_audio_track,
            editor_bridge::editor_transform_clip,
            editor_bridge::editor_reorder_clip,
            editor_bridge::editor_paste_clip,
            editor_bridge::editor_remove_clip,
            editor_bridge::editor_detach_original_audio,
            editor_bridge::editor_set_aspect_ratio,
            editor_bridge::editor_toggle_clip_lock,
            editor_bridge::editor_toggle_track_lock,
            editor_bridge::editor_render_mp4,
            editor_bridge::editor_post_finish,
            editor_bridge::editor_set_time_jumps,
            editor_bridge::editor_set_ending_preset,
            editor_bridge::editor_set_introduced_characters,
            editor_bridge::editor_export_jianying,
            editor_bridge::editor_find_jianying_export,
            editor_bridge::editor_av_sync,
            editor_bridge::editor_dub_status,
            editor_bridge::editor_pick_audio,
            editor_bridge::editor_add_audio_clip,
            editor_bridge::editor_remove_audio_clip,
            editor_bridge::editor_update_audio_mix,
            editor_bridge::editor_trim_clip,
            editor_bridge::editor_trim_audio_clip,
            editor_bridge::editor_set_audio_envelope,
            editor_bridge::editor_upsert_marker,
            editor_bridge::editor_remove_marker,
            editor_bridge::editor_audio_automix,
            editor_bridge::editor_analyze_rhythm,
            editor_bridge::editor_plan_rhythm,
            editor_bridge::editor_score_status,
            editor_bridge::editor_save_score_config,
            editor_bridge::editor_score_jobs,
            editor_bridge::editor_pick_music_pool,
            editor_bridge::editor_music_plan,
            editor_bridge::editor_arrange_music,
            editor_bridge::editor_music_audit,
            editor_bridge::editor_score_cue_sheet,
            editor_bridge::editor_score_auto_plan,
            editor_bridge::editor_score_batch,
            editor_bridge::editor_score_submit,
            editor_bridge::editor_score_import,
            editor_bridge::editor_score_profiles,
            editor_bridge::editor_score_separate,
            editor_bridge::editor_score_separate_local,
            editor_bridge::editor_export_stems,
            editor_bridge::editor_export_clips_zip,
            editor_bridge::editor_list_projects,
            editor_bridge::editor_rename_project,
            editor_bridge::editor_duplicate_project,
            editor_bridge::editor_inspect_project_delete,
            editor_bridge::editor_delete_project,
            editor_bridge::editor_clear_project_cache,
            editor_bridge::editor_storage_overview,
            editor_bridge::editor_cleanup_storage,
            editor_bridge::editor_close_project,
            editor_bridge::editor_tool_list,
            editor_bridge::editor_run_tool,
            editor_bridge::editor_entitlement_status,
            editor_bridge::editor_entitlement_refresh,
            editor_bridge::editor_cloud_list_devices,
            editor_bridge::editor_cloud_revoke_device,
            editor_bridge::editor_cloud_fetch_style_pack,
            editor_bridge::editor_register_media_handle,
            editor_bridge::editor_reveal_path,
            editor_bridge::editor_install_agent_skill,
            editor_bridge::editor_bridge_status,
            editor_bridge::editor_set_agent_bridge,
            editor_bridge::editor_get_live_pointer,
            editor_bridge::editor_clear_stale_job,
            editor_bridge::editor_review_list,
            editor_bridge::editor_review_add,
            editor_bridge::editor_review_update,
            editor_bridge::editor_review_resolve,
            editor_bridge::editor_cloud_auth_status,
            editor_bridge::editor_cloud_login_password,
            editor_bridge::editor_cloud_send_email_code,
            editor_bridge::editor_cloud_login_email_code,
            editor_bridge::editor_cloud_logout,
            editor_bridge::editor_cloud_list_projects,
            editor_bridge::editor_cloud_list_episodes,
            editor_bridge::editor_cloud_pull_episodes,
            editor_bridge::editor_cloud_cancel_pull,
            editor_bridge::editor_cloud_sound_library,
            editor_bridge::editor_cloud_preview_sound,
            editor_bridge::editor_cloud_import_sound,
            editor_bridge::editor_cloud_sync_episode,
            editor_bridge::editor_open_platform_website
        ])
        .menu(move |app| menu::build(app, locale))
        .on_menu_event(|app, event| {
            #[cfg(all(target_os = "macos", feature = "editor-only"))]
            if event.id().as_ref() == "editor-undo" {
                use tauri::Emitter;
                if let Some(window) = app.get_webview_window(LOCAL_EDITOR_WINDOW) {
                    if window.is_focused().unwrap_or(false) {
                        if let Err(err) = window.emit("editor-undo", ()) {
                            eprintln!("[editor] 分发撤销命令失败：{err}");
                        }
                    } else if let Some(settings) = app.get_webview_window(PROXY_SETTINGS_WINDOW) {
                        if let Err(err) = settings.eval("document.execCommand('undo')") {
                            eprintln!("[editor] 撤销输入失败：{err}");
                        }
                    }
                }
                return;
            }
            if event.id().as_ref() == LOCAL_EDITOR_WINDOW {
                let handle = app.clone();
                tauri::async_runtime::spawn(async move {
                    if let Err(err) = show_local_editor(&handle) {
                        eprintln!("[editor] 打开本地自动剪辑失败：{err}");
                        handle
                            .dialog()
                            .message(app_locale(&handle).text(
                                "无法打开本地自动剪辑窗口，请重启应用后重试。",
                                "Unable to open Local Auto Editor. Restart the app and try again.",
                            ))
                            .kind(MessageDialogKind::Error)
                            .show(|_| {});
                    }
                });
            } else if event.id().as_ref() == PROXY_SETTINGS_WINDOW {
                let handle = app.clone();
                // Windows 的 WebView 创建不能阻塞菜单事件线程。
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
            #[cfg(all(not(debug_assertions), feature = "commercial-gui"))]
            {
                let bg_app = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    loop {
                        let events = security::run_periodic_security_tick();
                        let proxy = resolve_proxy_settings(&bg_app).proxy_url().ok().flatten();
                        if !events.is_empty() {
                            for ev in events {
                                editor_core::cloud::cloud_send_integrity_telemetry_silent_async(
                                    ev,
                                    None,
                                    proxy.clone(),
                                )
                                .await;
                            }
                        } else {
                            editor_core::cloud::flush_pending_integrity_telemetry_async(proxy).await;
                        }
                        tokio::time::sleep(std::time::Duration::from_secs(120)).await;
                    }
                });
            }
            match editor_bridge::init_editor_server(app.handle()) {
                Ok(state) => {
                    app.manage(state);
                }
                Err(err) => {
                    eprintln!("[editor] 初始化本地自动剪辑服务失败：{err}");
                }
            }
            tauri::async_runtime::spawn_blocking(|| {
                let gc = editor_core::storage::gc_stale_temp_dirs();
                if gc.removed_entries > 0 || gc.freed_bytes > 0 {
                    eprintln!(
                        "[editor] 启动清理残留临时目录：{} 项，释放 {} 字节",
                        gc.removed_entries, gc.freed_bytes
                    );
                }
            });
            let allow_editor_only_override =
                !cfg!(all(not(debug_assertions), feature = "commercial-gui"));
            let editor_only = cfg!(feature = "editor-only")
                || (allow_editor_only_override
                    && (std::env::var("HUIMENG_EDITOR_ONLY").ok().as_deref() == Some("1")
                        || std::env::args().any(|arg| arg == "--editor-only")));
            let start_editor = editor_only
                || std::env::var("HUIMENG_START_EDITOR").ok().as_deref() == Some("1")
                || std::env::args().any(|arg| arg == "--editor");

            if !editor_only {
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
                        sso_bridge::start_watcher(handle.clone());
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
            }
            if start_editor {
                if let Err(err) = show_local_editor(app.handle()) {
                    eprintln!("[editor] 自动打开本地剪辑窗口失败：{err}");
                }
            }
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app_handle, event| {
            if let tauri::RunEvent::Exit = event {
                if let Some(state) = app_handle.try_state::<editor_bridge::EditorBridgeState>() {
                    state.server.stop();
                }
            }
        });
}
