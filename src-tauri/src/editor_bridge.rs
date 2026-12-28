use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tauri::{AppHandle, Emitter, Manager, State, WebviewWindow};
use tauri_plugin_dialog::DialogExt;
use tauri_plugin_opener::OpenerExt;

pub const PLATFORM_WEBSITE_URL: &str = "https://www.tapxflow.com/";

use crate::editor_core::agent_setup::{setup_agents, AgentSetupResult};
use crate::editor_core::av_sync::{self, ExportWatch, SyncReport};
use crate::editor_core::cloud::{
    self, ClipScope, CloudAuthStatus, CloudEpisodeItem, CloudProjectPage,
    CloudPullEpisodeReport, CloudPullRequest, CloudSoundLibraryResponse, PullMode,
};
use crate::editor_core::dubbing::{build_dub_status_report, DubStatusReport};
use crate::editor_core::ffmpeg::{
    build_doctor_report, ensure_preview_assets, probe_media, resolve_ffmpeg_tools, DoctorReport,
};
use crate::editor_core::model::{
    default_archive_dir, default_project_path_for_video, editor_data_root,
    init_project_from_media, init_project_from_media_list, load_project, save_project_atomic,
    EditorError, MediaAsset, OverlayItem, ProjectFile, SubtitleCue,
};
use crate::editor_core::projects::{
    duplicate_project, list_projects, rename_project, ProjectSummary,
};
use crate::editor_core::storage::{
    self, ProjectDeletePlan, StorageCleanupRequest, StorageOverview,
};
use crate::editor_core::rpc::{execute_on_loaded_project, project_work_dir};
use crate::editor_core::scoring::{
    build_scoring_status_report, list_scoring_profiles, list_scoring_receipts,
    update_scoring_config_from_json, ScoringStatusReport,
};
use crate::editor_core::server::{start_local_server, LocalServerHandle};
use crate::editor_core::{artwork, styles::{self, Frame, Packaging}};
use crate::editor_core::toolbox::{list_mini_tools, run_mini_tool, MiniToolDescriptor};
use crate::{app_locale, is_local_settings_url, LOCAL_EDITOR_WINDOW};

pub struct EditorBridgeState {
    pub server: Arc<LocalServerHandle>,
    preview_audio: Arc<std::sync::Mutex<crate::editor_core::stems::PreviewAudio>>,
    export_watch: Arc<std::sync::Mutex<Option<ExportWatch>>>,
}

#[derive(Default)]
pub struct CloudPullCancelState(
    Arc<std::sync::Mutex<Option<Arc<std::sync::atomic::AtomicBool>>>>,
);

struct CloudPullCancelGuard {
    slot: Arc<std::sync::Mutex<Option<Arc<std::sync::atomic::AtomicBool>>>>,
}

impl Drop for CloudPullCancelGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.slot.lock() {
            *guard = None;
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloudPullResult {
    pub opened: EditorActionResult,
    pub created_projects: Vec<CloudPullEpisodeReport>,
    pub skipped_episodes: Vec<CloudPullEpisodeReport>,
    pub total_clips: usize,
    pub total_skipped_clips: usize,
    pub total_cached_clips: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecentFileItem {
    pub name: String,
    pub path: String,
    pub size_bytes: u64,
    pub modified_secs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EditorBootstrap {
    pub locale: &'static str,
    pub media_base_url: String,
    pub media_token: String,
    pub ipc_port: u16,
    pub agent_bridge_enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_pointer: Option<crate::editor_core::live::LivePointer>,
    pub media_handles: HashMap<String, String>,
    pub doctor: DoctorReport,
    pub project_path: Option<String>,
    pub project: Option<ProjectFile>,
    pub recent_videos: Vec<RecentFileItem>,
    pub recent_projects: Vec<RecentFileItem>,
    pub projects: Vec<ProjectSummary>,
    pub agent_setup: AgentSetupResult,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EditorActionResult {
    pub project_path: String,
    pub project: ProjectFile,
    pub data: Value,
    #[serde(default)]
    pub media_handles: HashMap<String, String>,
}

fn collect_project_media_handles(
    server: &LocalServerHandle,
    project: Option<&ProjectFile>,
    recent_videos: &[RecentFileItem],
    projects: &[ProjectSummary],
) -> HashMap<String, String> {
    let mut paths: Vec<String> = Vec::new();
    if let Some(proj) = project {
        for media in &proj.source_media {
            paths.push(media.path.clone());
            if let Some(prev) = &media.preview {
                if let Some(ref p) = prev.poster_path {
                    paths.push(p.clone());
                }
                if let Some(ref p) = prev.filmstrip_path {
                    paths.push(p.clone());
                }
            }
        }
        for ac in &proj.audio_clips {
            paths.push(ac.path.clone());
        }
        for sheet in &proj.last_contact_sheets {
            paths.push(sheet.sheet_path.clone());
        }
        if let Some(ref r) = proj.last_render {
            paths.push(r.output_path.clone());
        }
    }
    for v in recent_videos {
        paths.push(v.path.clone());
    }
    for p in projects {
        if let Some(ref poster) = p.poster_path {
            paths.push(poster.clone());
        }
    }
    server.collect_media_handles(paths)
}

fn make_action_result(
    server: &LocalServerHandle,
    project_path: &Path,
    project: ProjectFile,
    data: Value,
) -> EditorActionResult {
    let media_handles = collect_project_media_handles(server, Some(&project), &[], &[]);
    EditorActionResult {
        project_path: dunce::simplified(project_path).display().to_string(),
        project,
        data,
        media_handles,
    }
}

pub fn is_editor_origin(window_label: &str, url: &tauri::Url) -> bool {
    window_label == LOCAL_EDITOR_WINDOW && is_local_settings_url(url)
}

fn require_editor_window(window: &WebviewWindow) -> Result<(), String> {
    if window
        .url()
        .is_ok_and(|url| is_editor_origin(window.label(), &url))
    {
        Ok(())
    } else {
        Err(app_locale(window.app_handle())
            .text(
                "仅本地自动剪辑窗口可执行本机剪辑操作。",
                "Local editing actions are only allowed from the Local Auto Editor window.",
            )
            .to_string())
    }
}

pub fn resolve_bridge_site_origin(auth: &cloud::CloudAuthStatus) -> Option<String> {
    if auth.logged_in && !auth.base_url.trim().is_empty() {
        return Some(auth.base_url.trim().trim_end_matches('/').to_string());
    }
    #[cfg(all(debug_assertions, not(feature = "commercial-gui")))]
    {
        let expected = crate::sso_bridge::expected_cloud_base_url();
        if !expected.trim().is_empty() && expected != cloud::DEFAULT_CLOUD_BASE_URL {
            return Some(expected.trim_end_matches('/').to_string());
        }
    }
    None
}

pub fn init_editor_server(app: &AppHandle) -> Result<EditorBridgeState, EditorError> {
    let app_handle = app.clone();
    let server = start_local_server(Arc::new(move |proj_path, proj| {
        if let Some(window) = app_handle.get_webview_window(LOCAL_EDITOR_WINDOW) {
            let media_handles = app_handle
                .try_state::<EditorBridgeState>()
                .map(|st| collect_project_media_handles(&st.server, proj, &[], &[]))
                .unwrap_or_default();
            let payload = json!({
                "project_path": proj_path.map(|p| dunce::simplified(p).display().to_string()),
                "project": proj,
                "media_handles": media_handles,
            });
            let _ = window.emit("local-editor-updated", payload);
        }
    }))?;
    server.set_async_handle(tauri::async_runtime::handle().inner().clone());
    let live_app = app.clone();
    server.set_live_change(Arc::new(move |pointer| {
        if let Some(window) = live_app.get_webview_window(LOCAL_EDITOR_WINDOW) {
            let _ = window.emit("local-editor-live-state", pointer);
        }
    }));
    let wake_app = app.clone();
    server.set_wake_editor(Arc::new(move || {
        let _ = crate::show_local_editor(&wake_app);
    }));
    let preview_audio: Arc<std::sync::Mutex<crate::editor_core::stems::PreviewAudio>> =
        Default::default();
    let cleanup_audio = Arc::clone(&preview_audio);
    server.set_before_cache_cleanup(Arc::new(move || {
        if let Ok(mut guard) = cleanup_audio.lock() {
            guard.clear();
        }
    }));
    let auth = cloud::current_cloud_auth_status_local();
    let site_origin = resolve_bridge_site_origin(&auth);
    server.update_bridge_identity(auth.user.as_ref().map(|u| u.id), site_origin.clone());
    let restored = if is_bridge_auto_enable_allowed() {
        try_restore_persisted_bridge(&server, &auth)
    } else {
        if server.is_bridge_enabled() {
            server.disable_bridge();
        }
        false
    };
    let _ = crate::editor_core::server::write_local_engine_manifest(
        server.is_bridge_enabled(),
        site_origin.as_deref(),
    );
    if !restored && auth.logged_in && is_bridge_auto_enable_allowed() {
        let boot_app = app.clone();
        tauri::async_runtime::spawn(async move {
            let proxy = current_proxy_url(&boot_app);
            if cloud::cloud_refresh_entitlement_lease(proxy).await.is_ok() {
                sync_bridge_after_lease_refresh(&boot_app);
            }
        });
    }
    Ok(EditorBridgeState { server, preview_audio, export_watch: Default::default() })
}

/// 通知剪辑窗口本机联动开关与端口最新状态，使界面指示灯和开关实时同步。
pub fn emit_bridge_state_event(app: &AppHandle, server: &LocalServerHandle) {
    let enabled = server.is_bridge_enabled();
    let _ = app.emit_to(
        LOCAL_EDITOR_WINDOW,
        "local-editor-bridge-state",
        json!({
            "bridge_enabled": enabled,
            "ipc_port": if enabled { server.port } else { 0 },
        }),
    );
}

pub fn should_revoke_active_bridge(logged_in: bool, has_local_bridge_feature: bool) -> bool {
    !logged_in || !has_local_bridge_feature
}

/// 异步租约刷新完成后尝试自动启用/恢复本机联动，若已开启但权益被撤销或已登出则主动关闭，
/// 并同步 `local-engine.json` 与剪辑窗口状态。
pub fn sync_bridge_after_lease_refresh(app: &AppHandle) {
    let Some(bridge) = app.try_state::<EditorBridgeState>() else {
        return;
    };
    let auth = cloud::current_cloud_auth_status_local();
    let site_origin = resolve_bridge_site_origin(&auth);
    if cfg!(feature = "commercial-gui") && bridge.server.is_bridge_enabled() {
        let has_feature =
            crate::editor_core::entitlement::require_commercial_feature("local_agent_bridge")
                .is_ok();
        if should_revoke_active_bridge(auth.logged_in, has_feature) {
            bridge.server.disable_bridge();
        }
    }
    if auth.logged_in && !bridge.server.is_bridge_enabled() {
        let _ = try_restore_persisted_bridge(&bridge.server, &auth);
    }
    let _ = crate::editor_core::server::write_local_engine_manifest(
        bridge.server.is_bridge_enabled(),
        site_origin.as_deref(),
    );
    emit_bridge_state_event(app, &bridge.server);
}

/// 仅当用户从未手动关闭本机联动（无偏好文件或偏好为开启）时允许自动启用；
/// 一旦用户在界面手动关闭（`enabled: false`），重启或刷新租约时均尊重该关闭选择。
pub fn is_bridge_auto_enable_allowed_with(
    pref: Option<&crate::editor_core::server::AgentBridgePreference>,
) -> bool {
    !pref.is_some_and(|p| !p.enabled)
}

pub fn is_bridge_auto_enable_allowed() -> bool {
    let pref = crate::editor_core::server::read_bridge_preference();
    is_bridge_auto_enable_allowed_with(pref.as_ref())
}

/// 已登录且具备有效 `local_agent_bridge` 权益租约时默认自动开启本机联动（生成全新随机 0600 令牌）；
/// 未登录、缺少权益或用户手动关闭过开关时保持关闭（`/api/rpc` 返回 403，不写会话令牌）。
pub fn try_restore_persisted_bridge(
    server: &LocalServerHandle,
    auth: &cloud::CloudAuthStatus,
) -> bool {
    let pref = crate::editor_core::server::read_bridge_preference();
    if !is_bridge_auto_enable_allowed_with(pref.as_ref()) {
        return false;
    }
    let site_origin = resolve_bridge_site_origin(auth)
        .or_else(|| pref.as_ref().and_then(|p| p.site_origin.clone()));
    let mut account_uid = auth.user.as_ref().map(|u| u.id);
    if cfg!(feature = "commercial-gui") {
        if !auth.logged_in {
            return false;
        }
        if crate::editor_core::entitlement::require_commercial_feature("local_agent_bridge").is_err() {
            return false;
        }
        let Ok(lease) = crate::editor_core::entitlement::load_verified_active_lease() else {
            return false;
        };
        if let Some(cur_uid) = account_uid {
            if lease.uid != cur_uid {
                return false;
            }
        }
        account_uid = Some(lease.uid);
    }
    server.enable_bridge(account_uid, site_origin).is_ok()
}

fn list_recent_videos() -> Vec<RecentFileItem> {
    let Some(dir) = default_archive_dir() else {
        return Vec::new();
    };
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let exts = ["mp4", "mov", "mkv", "webm", "m4v"];
    let mut items = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let is_video = path
            .extension()
            .and_then(|s| s.to_str())
            .is_some_and(|e| exts.contains(&e.to_ascii_lowercase().as_str()));
        if !is_video {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let modified_secs = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        items.push(RecentFileItem {
            name: path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("video")
                .to_string(),
            path: dunce::simplified(&path).display().to_string(),
            size_bytes: meta.len(),
            modified_secs,
        });
    }
    items.sort_by(|a, b| b.modified_secs.cmp(&a.modified_secs));
    items.truncate(15);
    items
}

fn list_recent_projects() -> Vec<RecentFileItem> {
    let Ok(root) = editor_data_root() else {
        return Vec::new();
    };
    let projects_dir = root.join("projects");
    let Ok(entries) = fs::read_dir(projects_dir) else {
        return Vec::new();
    };
    let mut items = Vec::new();
    for entry in entries.flatten() {
        let candidate = entry.path().join("project.hmproj.json");
        if !candidate.is_file() {
            continue;
        }
        let Ok(meta) = fs::metadata(&candidate) else {
            continue;
        };
        let modified_secs = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let display_name = load_project(&candidate)
            .map(|p| p.name)
            .unwrap_or_else(|_| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .to_string()
            });
        items.push(RecentFileItem {
            name: display_name,
            path: dunce::simplified(&candidate).display().to_string(),
            size_bytes: meta.len(),
            modified_secs,
        });
    }
    items.sort_by(|a, b| b.modified_secs.cmp(&a.modified_secs));
    items.truncate(10);
    items
}

fn map_editor_err(err: EditorError) -> String {
    err.message
}

fn run_active_rpc(
    server: &Arc<LocalServerHandle>,
    method: &str,
    params: Value,
    save_changes: bool,
) -> Result<EditorActionResult, String> {
    let (maybe_path, maybe_proj) = server.snapshot();
    let proj_path = maybe_path.ok_or_else(|| "请先打开一个本地视频或工程文件".to_string())?;
    let mut project = maybe_proj.ok_or_else(|| "当前工程尚未加载".to_string())?;
    if method == "draft.apply" && params["project_id"].as_str().is_some_and(|id| id != project.project_id) {
        return Err("当前工程已切换，请重新核对草案".into());
    }
    let data = execute_on_loaded_project(method, &params, &mut project, &proj_path)
        .map_err(map_editor_err)?;
    if save_changes {
        if let Some(expected) = params["expected_revision"].as_u64()
            .filter(|_| matches!(method, "music.arrange" | "clip.trim" | "audio.trim" | "script.apply"))
        {
            // 分析曲库时不占用工程锁，落盘前再次校验，避免覆盖同时提交的编辑。
            let mut state = server.state.lock().map_err(|_| "无法锁定剪辑工程".to_owned())?;
            let active = state.project.as_ref().ok_or_else(|| "当前工程已关闭".to_owned())?;
            if state.project_path.as_deref() != Some(proj_path.as_path()) || active.project_id != project.project_id {
                return Err("当前工程已切换，请重新操作".to_owned());
            }
            if active.revision != expected {
                return Err(map_editor_err(EditorError::revision_conflict(expected, active.revision)));
            }
            save_project_atomic(&proj_path, &project).map_err(map_editor_err)?;
            state.project = Some(project.clone());
            drop(state);
            server.notify_change();
        } else {
            save_project_atomic(&proj_path, &project).map_err(map_editor_err)?;
            server.set_active_project(proj_path.clone(), project.clone());
        }
    }
    Ok(make_action_result(server, &proj_path, project, data))
}

fn ensure_and_persist_previews(
    server: &Arc<LocalServerHandle>,
    proj_path: &Path,
    project: &mut ProjectFile,
) {
    if let Ok(tools) = resolve_ffmpeg_tools() {
        if ensure_preview_assets(&tools, project, &project_work_dir(proj_path)) {
            let _ = save_project_atomic(proj_path, project);
            server.set_active_project(proj_path.to_path_buf(), project.clone());
        }
    }
}

fn apply_direct_ui_ops(
    server: &Arc<LocalServerHandle>,
    summary: &str,
    ops: Value,
) -> Result<EditorActionResult, String> {
    let (_, maybe_proj) = server.snapshot();
    let rev = maybe_proj
        .as_ref()
        .map(|p| p.revision)
        .ok_or_else(|| "当前没有已加载的工程".to_string())?;
    let prop = run_active_rpc(
        server,
        "draft.propose",
        json!({
            "expected_revision": rev,
            "author": "desktop_ui",
            "source": "desktop_ui",
            "summary": summary,
            "ops": ops,
        }),
        true,
    )?;
    let draft_id = prop.data["draft"]["draft_id"]
        .as_str()
        .ok_or_else(|| "创建编辑草案失败".to_string())?
        .to_string();
    run_active_rpc(server, "draft.apply", json!({ "draft_id": draft_id }), true)
}

#[tauri::command]
pub async fn editor_get_bootstrap(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
) -> Result<EditorBootstrap, String> {
    require_editor_window(&window)?;
    let server = Arc::clone(&state.server);
    let locale = app_locale(&app).code();

    tauri::async_runtime::spawn_blocking(move || {
        let (proj_path, mut proj) = server.snapshot();
        if let (Some(ref p), Some(ref mut project)) = (&proj_path, &mut proj) {
            ensure_and_persist_previews(&server, p, project);
        }
        let commercial = cfg!(feature = "commercial-gui");
        let bridge_enabled = server.is_bridge_enabled();
        let live_pointer = proj_path
            .as_deref()
            .and_then(crate::editor_core::live::read_live_pointer);
        let doctor = build_doctor_report(if bridge_enabled { Some(server.port) } else { None });
        let agent_setup = if commercial {
            AgentSetupResult {
                dry_run: true,
                binary_path: String::new(),
                skill_markdown: String::new(),
                targets: Vec::new(),
            }
        } else {
            setup_agents(&[], false, None).map_err(map_editor_err)?
        };
        let recent_videos = list_recent_videos();
        let recent_projects = list_recent_projects();
        let projects = list_projects();
        let media_handles = collect_project_media_handles(
            &server,
            proj.as_ref(),
            &recent_videos,
            &projects,
        );
        Ok(EditorBootstrap {
            locale,
            media_base_url: format!("http://127.0.0.1:{}/media", server.port),
            media_token: server.media_token.clone(),
            ipc_port: if bridge_enabled { server.port } else { 0 },
            agent_bridge_enabled: bridge_enabled,
            live_pointer,
            media_handles,
            doctor,
            project_path: proj_path.map(|p| dunce::simplified(&p).display().to_string()),
            project: proj,
            recent_videos,
            recent_projects,
            projects,
            agent_setup,
        })
    })
    .await
    .map_err(|e| format!("读取工作台状态失败: {e}"))?
}

#[tauri::command]
pub async fn editor_pick_file(
    app: AppHandle,
    window: WebviewWindow,
    kind: String,
) -> Result<Option<String>, String> {
    require_editor_window(&window)?;
    tauri::async_runtime::spawn_blocking(move || {
        let builder = app.dialog().file();
        let builder = match kind.as_str() {
            "sync_video" => builder
                .set_title("选择本地剪映成片或同版参考片")
                .add_filter("本地视频", &["mp4", "mov"]),
            "srt" => builder
                .set_title("选择 SRT 字幕文件")
                .add_filter("Subtitles", &["srt"]),
            "project" => builder
                .set_title("打开本地剪辑工程")
                .add_filter("Huimeng Project", &["json", "hmproj.json"]),
            _ => builder
                .set_title("选择本地视频文件")
                .add_filter("Video", &["mp4", "mov", "mkv", "webm", "m4v"]),
        };
        let picked = builder.blocking_pick_file();
        let Some(file_path) = picked else {
            return Ok(None);
        };
        let path_buf = file_path
            .into_path()
            .map_err(|_| "无法解析所选本地文件路径".to_string())?;
        let path_buf = if kind == "sync_video" {
            fs::canonicalize(&path_buf).map_err(|_| "无法读取所选视频，请检查访问权限")?
        } else {
            path_buf
        };
        Ok(Some(dunce::simplified(&path_buf).display().to_string()))
    })
    .await
    .map_err(|e| format!("文件选择弹窗异常: {e}"))?
}

#[tauri::command]
pub async fn editor_pick_videos(
    app: AppHandle,
    window: WebviewWindow,
) -> Result<Vec<String>, String> {
    require_editor_window(&window)?;
    tauri::async_runtime::spawn_blocking(move || {
        let picked = app
            .dialog()
            .file()
            .set_title("选择本地视频文件（支持多选）")
            .add_filter("Video", &["mp4", "mov", "mkv", "webm", "m4v"])
            .blocking_pick_files();
        let Some(files) = picked else {
            return Ok(Vec::new());
        };
        let mut out = Vec::with_capacity(files.len());
        for f in files {
            let p = f
                .into_path()
                .map_err(|_| "无法解析所选本地视频路径".to_string())?;
            out.push(dunce::simplified(&p).display().to_string());
        }
        Ok(out)
    })
    .await
    .map_err(|e| format!("多选视频弹窗异常: {e}"))?
}

fn open_videos_blocking(
    server: &Arc<LocalServerHandle>,
    video_paths: Vec<String>,
    name: Option<String>,
    initial_packaging: Option<Packaging>,
) -> Result<EditorActionResult, String> {
    let cleaned: Vec<PathBuf> = video_paths
        .into_iter()
        .map(|s| PathBuf::from(s.trim()))
        .filter(|p| !p.as_os_str().is_empty())
        .collect();
    if cleaned.is_empty() {
        return Err("请至少选择一个本地视频文件".to_string());
    }
    let tools = resolve_ffmpeg_tools().map_err(map_editor_err)?;
    let mut proj_path = default_project_path_for_video(&cleaned[0]).map_err(map_editor_err)?;
    // 从样式库开始的是新工程，不覆盖同一素材已有的项目。
    if let Some(settings) = &initial_packaging {
        settings.validate().map_err(map_editor_err)?;
        proj_path = editor_data_root().map_err(map_editor_err)?.join("projects")
            .join(format!("style-{}", uuid::Uuid::new_v4())).join("project.hmproj.json");
    }

    let mut project = if cleaned.len() == 1 && initial_packaging.is_none() {
        let asset = probe_media(&tools, &cleaned[0]).map_err(map_editor_err)?;
        if proj_path.is_file() {
            load_project(&proj_path).unwrap_or_else(|_| init_project_from_media(name.clone(), asset))
        } else {
            let p = init_project_from_media(name, asset);
            save_project_atomic(&proj_path, &p).map_err(map_editor_err)?;
            p
        }
    } else {
        let mut assets: Vec<MediaAsset> = Vec::with_capacity(cleaned.len());
        for vpath in &cleaned {
            assets.push(probe_media(&tools, vpath).map_err(map_editor_err)?);
        }
        let mut p = init_project_from_media_list(name, assets).map_err(map_editor_err)?;
        if let Some(settings) = initial_packaging { p.packaging = settings; }
        save_project_atomic(&proj_path, &p).map_err(map_editor_err)?;
        p
    };

    if ensure_preview_assets(&tools, &mut project, &project_work_dir(&proj_path)) {
        let _ = save_project_atomic(&proj_path, &project);
    }
    server.set_active_project(proj_path.clone(), project.clone());
    Ok(make_action_result(
        server,
        &proj_path,
        project,
        json!({ "opened": true, "clip_count": cleaned.len() }),
    ))
}

#[tauri::command]
pub async fn editor_open_video(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    video_path: String,
) -> Result<EditorActionResult, String> {
    require_editor_window(&window)?;
    let server = Arc::clone(&state.server);
    tauri::async_runtime::spawn_blocking(move || {
        open_videos_blocking(&server, vec![video_path], None, None)
    })
    .await
    .map_err(|e| format!("打开视频任务异常: {e}"))?
}

#[tauri::command]
pub async fn editor_open_videos(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    video_paths: Vec<String>,
    name: Option<String>,
    initial_packaging: Option<Packaging>,
) -> Result<EditorActionResult, String> {
    require_editor_window(&window)?;
    let server = Arc::clone(&state.server);
    tauri::async_runtime::spawn_blocking(move || {
        open_videos_blocking(&server, video_paths, name, initial_packaging)
    })
    .await
    .map_err(|e| format!("打开多片段视频工程异常: {e}"))?
}

#[tauri::command]
pub async fn editor_append_videos(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    video_paths: Vec<String>,
) -> Result<EditorActionResult, String> {
    require_editor_window(&window)?;
    let server = Arc::clone(&state.server);
    tauri::async_runtime::spawn_blocking(move || {
        run_active_rpc(
            &server,
            "media.append",
            json!({ "video_paths": video_paths }),
            true,
        )
    })
    .await
    .map_err(|e| format!("追加视频片段异常: {e}"))?
}

#[tauri::command]
pub async fn editor_open_project(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    project_path: String,
) -> Result<EditorActionResult, String> {
    require_editor_window(&window)?;
    let server = Arc::clone(&state.server);
    tauri::async_runtime::spawn_blocking(move || {
        let p = PathBuf::from(project_path.trim());
        let mut project = load_project(&p).map_err(map_editor_err)?;
        if let Ok(tools) = resolve_ffmpeg_tools() {
            if ensure_preview_assets(&tools, &mut project, &project_work_dir(&p)) {
                let _ = save_project_atomic(&p, &project);
            }
        }
        server.set_active_project(p.clone(), project.clone());
        Ok(make_action_result(&server, &p, project, json!({ "opened": true })))
    })
    .await
    .map_err(|e| format!("打开工程任务异常: {e}"))?
}

#[tauri::command]
pub async fn editor_smart_polish(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    project_id: String,
    expected_revision: u64,
    strategy: crate::editor_core::speed_policy::SpeedStrategy,
) -> Result<EditorActionResult, String> {
    require_editor_window(&window)?;
    let server = Arc::clone(&state.server);
    tauri::async_runtime::spawn_blocking(move || {
        let (path, project, data) = crate::editor_core::smart_polish::generate_active(
            &server, &project_id, expected_revision, &strategy,
        ).map_err(|e| match e.code.as_str() {
            "IO_ERROR" => "无法读取或保存精剪素材，请检查文件和可用空间后重试".to_owned(),
            _ => e.message,
        })?;
        Ok(make_action_result(&server, &path, project, data))
    }).await.map_err(|_| "精剪分析中断，请重试".to_owned())?
}

#[tauri::command]
pub async fn editor_analyze(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    auto_draft: bool,
) -> Result<EditorActionResult, String> {
    require_editor_window(&window)?;
    let server = Arc::clone(&state.server);
    tauri::async_runtime::spawn_blocking(move || {
        run_active_rpc(&server, "media.analyze", json!({ "auto_draft": auto_draft }), true)
    })
    .await
    .map_err(|e| format!("分析线程异常: {e}"))?
}

#[tauri::command]
pub async fn editor_extract_frames(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    max_frames: Option<usize>,
) -> Result<EditorActionResult, String> {
    require_editor_window(&window)?;
    let server = Arc::clone(&state.server);
    let max_f = max_frames.unwrap_or(16);
    tauri::async_runtime::spawn_blocking(move || {
        run_active_rpc(
            &server,
            "media.extract_frames",
            json!({ "max_frames": max_f }),
            true,
        )
    })
    .await
    .map_err(|e| format!("抽帧线程异常: {e}"))?
}

#[tauri::command]
pub async fn editor_auto_subtitles(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    drafts_path: Option<String>,
    glossary_terms: Vec<String>,
    enable_vad: Option<bool>,
    replace: Option<bool>,
) -> Result<EditorActionResult, String> {
    require_editor_window(&window)?;
    let server = Arc::clone(&state.server);
    tauri::async_runtime::spawn_blocking(move || {
        let mut params = json!({
            "glossary_terms": glossary_terms,
            "enable_vad": enable_vad.unwrap_or(true),
            "replace": replace.unwrap_or(true),
        });
        if let Some(p) = drafts_path.filter(|s| !s.trim().is_empty()) {
            params["drafts_path"] = json!(p);
        }
        run_active_rpc(&server, "subtitle.auto", params, true)
    })
    .await
    .map_err(|e| format!("自动生成字幕线程异常: {e}"))?
}

#[tauri::command]
pub async fn editor_import_srt(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    srt_path: String,
    glossary_terms: Vec<String>,
) -> Result<EditorActionResult, String> {
    require_editor_window(&window)?;
    let server = Arc::clone(&state.server);
    tauri::async_runtime::spawn_blocking(move || {
        run_active_rpc(
            &server,
            "subtitle.import",
            json!({
                "srt_path": srt_path,
                "glossary_terms": glossary_terms
            }),
            true,
        )
    })
    .await
    .map_err(|e| format!("导入字幕线程异常: {e}"))?
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PreviewSource {
    Card { item: OverlayItem, overlaps_subtitle: bool },
    Subtitle { cue: SubtitleCue },
}

#[tauri::command]
pub async fn editor_preview_style(
    window: WebviewWindow,
    frame: Frame,
    source: PreviewSource,
) -> Result<Vec<Value>, String> {
    require_editor_window(&window)?;
    tauri::async_runtime::spawn_blocking(move || {
        use base64::{engine::general_purpose::STANDARD, Engine};
        let encode = |layer: artwork::Layer| -> Result<Value, String> {
            let mut png = Vec::new();
            layer.image.write_png(&mut png).map_err(map_editor_err)?;
            Ok(json!({
                "url": format!("data:image/png;base64,{}", STANDARD.encode(png)),
                "x": layer.x, "y": layer.y, "w": layer.image.width, "h": layer.image.height,
                "start_ms": layer.start_ms, "end_ms": layer.end_ms, "motion": layer.motion,
            }))
        };
        frame.validate().map_err(map_editor_err)?;
        match source {
            PreviewSource::Card { item, overlaps_subtitle } => {
                let card = artwork::card(&frame, &item, overlaps_subtitle).map_err(map_editor_err)?;
                Ok(vec![encode(card)?])
            }
            PreviewSource::Subtitle { cue } => {
                let spec = frame.packaging.subtitle(&cue.role).map_err(map_editor_err)?;
                styles::pages(&cue, frame.metrics(&spec).2).iter().map(|line| {
                    encode(artwork::subtitle(&frame, line, &spec).map_err(map_editor_err)?)
                }).collect()
            }
        }
    }).await.map_err(|e|format!("样式预览任务异常: {e}"))?
}

// 与精剪一样，仅由本地编辑窗口主动发起。读取文件、打开工程、查看曲库均不调用模型。
#[tauri::command]
pub async fn editor_analyze_script(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    script_text: String,
    source_name: String,
    project_id: String,
    expected_revision: u64,
) -> Result<crate::editor_core::script_context::ScriptContext, String> {
    require_editor_window(&window)?;
    let server = Arc::clone(&state.server);
    tauri::async_runtime::spawn_blocking(move || {
        crate::editor_core::script_analysis::analyze_active(
            &server, &project_id, expected_revision, &source_name, &script_text, None, false,
        ).map_err(map_editor_err)
    }).await.map_err(|_| "本机剧本分析中断，请重试".to_owned())?
}

#[tauri::command]
pub async fn editor_apply_script(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    context: crate::editor_core::script_context::ScriptContext,
    pack_code: Option<String>,
    project_id: String,
    expected_revision: u64,
) -> Result<EditorActionResult, String> {
    require_editor_window(&window)?;
    let server = Arc::clone(&state.server);
    tauri::async_runtime::spawn_blocking(move || {
        run_active_rpc(&server, "script.apply", json!({
            "context": context, "pack_code": pack_code,
            "project_id": project_id, "expected_revision": expected_revision
        }), true)
    }).await.map_err(|e| format!("保存剧本定调失败: {e}"))?
}

#[tauri::command]
pub async fn editor_set_packaging(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    packaging: Packaging,
    platform_safe_zone: String,
) -> Result<EditorActionResult, String> {
    require_editor_window(&window)?;
    let server = Arc::clone(&state.server);
    tauri::async_runtime::spawn_blocking(move || {
        apply_direct_ui_ops(&server, "更新工程样式", json!([{
            "op":"set_packaging", "packaging":packaging, "platform_safe_zone":platform_safe_zone,
        }]))
    }).await.map_err(|e| format!("更新工程样式异常: {e}"))?
}

#[tauri::command]
pub async fn editor_upsert_overlay(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    item: OverlayItem,
) -> Result<EditorActionResult, String> {
    require_editor_window(&window)?;
    let server = Arc::clone(&state.server);
    tauri::async_runtime::spawn_blocking(move || {
        let action = if item.overlay_id.is_empty() { "添加" } else { "更新" };
        let summary = format!("{action}包装「{}」", item.text.trim());
        apply_direct_ui_ops(&server, &summary, json!([{
            "op": "add_overlay", "overlay_id": item.overlay_id, "slot_type": item.slot_type,
            "text": item.text, "start_ms": item.start_ms, "end_ms": item.end_ms,
            "anchor": item.anchor, "design": item.design,
        }]))
    }).await.map_err(|e| format!("编辑包装异常: {e}"))?
}

#[tauri::command]
pub async fn editor_remove_overlay(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    overlay_id: String,
) -> Result<EditorActionResult, String> {
    require_editor_window(&window)?;
    let server = Arc::clone(&state.server);
    tauri::async_runtime::spawn_blocking(move || {
        apply_direct_ui_ops(
            &server,
            "删除花字包装",
            json!([{
                "op": "remove_overlay",
                "overlay_id": overlay_id
            }]),
        )
    })
    .await
    .map_err(|e| format!("删除花字异常: {e}"))?
}

#[tauri::command]
pub async fn editor_replace_subtitle(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    cue_id: String,
    new_text: String,
    role: Option<String>,
) -> Result<EditorActionResult, String> {
    require_editor_window(&window)?;
    let server = Arc::clone(&state.server);
    tauri::async_runtime::spawn_blocking(move || {
        let summary = format!("修改字幕「{}」", new_text.trim());
        apply_direct_ui_ops(
            &server,
            &summary,
            json!([{
                "op": "replace_subtitle_text",
                "cue_id": cue_id,
                "new_text": new_text,
                "role": role
            }]),
        )
    })
    .await
    .map_err(|e| format!("修改字幕异常: {e}"))?
}

#[tauri::command]
pub async fn editor_split_clip(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    clip_id: String,
    at_ms: u64,
) -> Result<EditorActionResult, String> {
    require_editor_window(&window)?;
    let server = Arc::clone(&state.server);
    tauri::async_runtime::spawn_blocking(move || {
        let summary = format!("在 {:.1}s 分割片段", at_ms as f64 / 1000.0);
        apply_direct_ui_ops(
            &server,
            &summary,
            json!([{
                "op": "split_clip",
                "clip_id": clip_id,
                "at_ms": at_ms
            }]),
        )
    })
    .await
    .map_err(|e| format!("分割片段异常: {e}"))?
}

#[tauri::command]
pub async fn editor_extract_audio(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
) -> Result<EditorActionResult, String> {
    require_editor_window(&window)?;
    let server = Arc::clone(&state.server);
    tauri::async_runtime::spawn_blocking(move || {
        run_active_rpc(&server, "media.extract_audio", json!({}), false)
    })
    .await
    .map_err(|e| format!("提取轻音频异常: {e}"))?
}

#[tauri::command]
pub async fn editor_preview_audio(
    window: WebviewWindow, state: State<'_, EditorBridgeState>, project_id: String, expected_revision: u64,
) -> Result<Option<String>, String> {
    require_editor_window(&window)?;
    let server = Arc::clone(&state.server);
    let cache = Arc::clone(&state.preview_audio);
    tauri::async_runtime::spawn_blocking(move || {
        let mut cache = cache.lock().map_err(|_| "无法访问原声缓存")?;
        let stale = "工程已变化，请重新播放";
        let valid = |p: &ProjectFile| p.project_id == project_id && p.revision == expected_revision;
        let (Some(path), Some(project)) = server.snapshot() else { return Err(stale.to_owned()) };
        if !valid(&project) { return Err(stale.to_owned()); }
        let file = cache.prepare(project, &project_work_dir(&path)).map_err(map_editor_err)?;
        let (active, live) = server.snapshot();
        if active.as_ref() != Some(&path) || !live.as_ref().is_some_and(valid) {
            return Err(stale.to_owned());
        }
        Ok(file.map(|p| dunce::simplified(&p).display().to_string()))
    }).await.map_err(|_| "准备预览原声失败".to_owned())?
}

/// 在独立工程快照上预演实际应用，预览关闭不会改变主轨、撤销栈或待审状态。
#[tauri::command]
pub async fn editor_preview_polish(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    project_id: String,
    expected_revision: u64,
    draft_id: String,
    target_lufs: Option<f64>,
) -> Result<String, String> {
    require_editor_window(&window)?;
    let server=Arc::clone(&state.server);
    tauri::async_runtime::spawn_blocking(move || {
        let stale="工程或草案已变化，请重新预览";
        let (Some(path),Some(mut preview))=server.snapshot() else {return Err(stale.into())};
        let selected=|p:&ProjectFile| p.project_id==project_id && p.revision==expected_revision
            && p.pending_drafts.iter().any(|d|d.draft_id==draft_id && d.source=="smart_polish"
                && d.status==crate::editor_core::model::DraftStatus::Pending && d.base_revision==expected_revision);
        if !selected(&preview){return Err(stale.into());}
        let before=av_sync::timeline_key(&preview).map_err(map_editor_err)?;
        crate::editor_core::draft::apply_draft(&mut preview,&draft_id,Some(expected_revision)).map_err(map_editor_err)?;
        let movie=crate::editor_core::render_store::preview(&preview,&path,target_lufs).map_err(map_editor_err)?;
        let (active,live)=server.snapshot();
        let live=live.ok_or(stale)?;
        if active.as_ref()!=Some(&path) || !selected(&live) || av_sync::timeline_key(&live).map_err(map_editor_err)?!=before {
            return Err(stale.to_string());
        }
        Ok(dunce::simplified(&movie).display().to_string())
    }).await.map_err(|_|"无法准备精剪预览，请重试".to_owned())?
}

#[tauri::command]
pub async fn editor_apply_draft(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    draft_id: String,
    project_id: Option<String>,
    expected_revision: Option<u64>,
) -> Result<EditorActionResult, String> {
    require_editor_window(&window)?;
    let server = Arc::clone(&state.server);
    tauri::async_runtime::spawn_blocking(move || {
        run_active_rpc(&server, "draft.apply", json!({ "draft_id": draft_id, "project_id":project_id, "expected_revision":expected_revision }), true)
    })
    .await
    .map_err(|e| format!("应用草案异常: {e}"))?
}

#[tauri::command]
pub async fn editor_discard_draft(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    draft_id: String,
) -> Result<EditorActionResult, String> {
    require_editor_window(&window)?;
    let server = Arc::clone(&state.server);
    tauri::async_runtime::spawn_blocking(move || {
        run_active_rpc(&server, "draft.discard", json!({ "draft_id": draft_id }), true)
    })
    .await
    .map_err(|e| format!("忽略草案异常: {e}"))?
}

#[tauri::command]
pub async fn editor_undo(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
) -> Result<EditorActionResult, String> {
    require_editor_window(&window)?;
    let server = Arc::clone(&state.server);
    tauri::async_runtime::spawn_blocking(move || {
        run_active_rpc(&server, "draft.undo", json!({}), true)
    })
    .await
    .map_err(|e| format!("撤销操作异常: {e}"))?
}

#[tauri::command]
pub async fn editor_redo(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
) -> Result<EditorActionResult, String> {
    require_editor_window(&window)?;
    let server = Arc::clone(&state.server);
    tauri::async_runtime::spawn_blocking(move || {
        run_active_rpc(&server, "draft.redo", json!({}), true)
    })
    .await
    .map_err(|e| format!("重做操作异常: {e}"))?
}

#[tauri::command]
pub async fn editor_save_score_plan(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    score_plan: Value,
) -> Result<EditorActionResult, String> {
    require_editor_window(&window)?;
    let server = Arc::clone(&state.server);
    tauri::async_runtime::spawn_blocking(move || {
        run_active_rpc(
            &server,
            "score.save_plan",
            json!({ "score_plan": score_plan }),
            true,
        )
    })
    .await
    .map_err(|e| format!("保存配乐决策线程异常: {e}"))?
}

#[tauri::command]
pub async fn editor_save_project_score(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    project_score: Value,
) -> Result<EditorActionResult, String> {
    require_editor_window(&window)?;
    let server = Arc::clone(&state.server);
    tauri::async_runtime::spawn_blocking(move || {
        run_active_rpc(
            &server,
            "score.save_profile",
            json!({ "project_score": project_score }),
            true,
        )
    })
    .await
    .map_err(|e| format!("保存全剧定调线程异常: {e}"))?
}

#[tauri::command]
pub async fn editor_update_audio_track(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    params: Value,
) -> Result<EditorActionResult, String> {
    require_editor_window(&window)?;
    let server = Arc::clone(&state.server);
    tauri::async_runtime::spawn_blocking(move || {
        run_active_rpc(&server, "audio.track_update", params, true)
    })
    .await
    .map_err(|e| format!("更新音轨状态线程异常: {e}"))?
}

#[tauri::command]
pub async fn editor_transform_clip(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    params: Value,
) -> Result<EditorActionResult, String> {
    require_editor_window(&window)?;
    let server = Arc::clone(&state.server);
    tauri::async_runtime::spawn_blocking(move || {
        run_active_rpc(&server, "clip.transform", params, true)
    })
    .await
    .map_err(|e| format!("变换视频片段线程异常: {e}"))?
}

#[tauri::command]
pub async fn editor_reorder_clip(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    params: Value,
) -> Result<EditorActionResult, String> {
    require_editor_window(&window)?;
    let server = Arc::clone(&state.server);
    tauri::async_runtime::spawn_blocking(move || {
        run_active_rpc(&server, "clip.reorder", params, true)
    })
    .await
    .map_err(|e| format!("调整片段顺序线程异常: {e}"))?
}

#[tauri::command]
pub async fn editor_paste_clip(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    params: Value,
) -> Result<EditorActionResult, String> {
    require_editor_window(&window)?;
    let server = Arc::clone(&state.server);
    tauri::async_runtime::spawn_blocking(move || {
        run_active_rpc(&server, "clip.paste", params, true)
    })
    .await
    .map_err(|e| format!("粘贴片段线程异常: {e}"))?
}

#[tauri::command]
pub async fn editor_remove_clip(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    clip_id: String,
) -> Result<EditorActionResult, String> {
    require_editor_window(&window)?;
    let server = Arc::clone(&state.server);
    tauri::async_runtime::spawn_blocking(move || {
        run_active_rpc(&server, "clip.remove", json!({ "clip_id": clip_id }), true)
    })
    .await
    .map_err(|e| format!("删除视频片段线程异常: {e}"))?
}

#[tauri::command]
pub async fn editor_detach_original_audio(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    clip_id: Option<String>,
) -> Result<EditorActionResult, String> {
    require_editor_window(&window)?;
    let server = Arc::clone(&state.server);
    tauri::async_runtime::spawn_blocking(move || {
        let p = match clip_id {
            Some(cid) => json!({ "clip_id": cid }),
            None => json!({}),
        };
        run_active_rpc(&server, "audio.detach_original", p, true)
    })
    .await
    .map_err(|e| format!("分离音频线程异常: {e}"))?
}

#[tauri::command]
pub async fn editor_set_aspect_ratio(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    aspect_ratio: String,
) -> Result<EditorActionResult, String> {
    require_editor_window(&window)?;
    let server = Arc::clone(&state.server);
    tauri::async_runtime::spawn_blocking(move || {
        run_active_rpc(
            &server,
            "project.set_aspect",
            json!({ "aspect_ratio": aspect_ratio }),
            true,
        )
    })
    .await
    .map_err(|e| format!("切换画幅比例线程异常: {e}"))?
}

#[tauri::command]
pub async fn editor_toggle_clip_lock(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    clip_id: String,
    locked: bool,
) -> Result<EditorActionResult, String> {
    require_editor_window(&window)?;
    let server = Arc::clone(&state.server);
    tauri::async_runtime::spawn_blocking(move || {
        let (_, maybe_proj) = server.snapshot();
        let rev = maybe_proj
            .as_ref()
            .map(|p| p.revision)
            .ok_or_else(|| "当前没有已加载的工程".to_string())?;
        let prop = run_active_rpc(
            &server,
            "draft.propose",
            json!({
                "expected_revision": rev,
                "author": "desktop_ui",
                "source": "desktop_ui",
                "summary": if locked { format!("锁定片段 {clip_id}") } else { format!("解锁片段 {clip_id}") },
                "ops": [{
                    "op": "set_clip_lock",
                    "clip_id": clip_id,
                    "locked": locked
                }]
            }),
            true,
        )?;
        let draft_id = prop.data["draft"]["draft_id"]
            .as_str()
            .ok_or_else(|| "创建锁定草案失败".to_string())?
            .to_string();
        run_active_rpc(&server, "draft.apply", json!({ "draft_id": draft_id }), true)
    })
    .await
    .map_err(|e| format!("切换片段锁定失败: {e}"))?
}

#[tauri::command]
pub async fn editor_toggle_track_lock(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    track_id: String,
    locked: bool,
) -> Result<EditorActionResult, String> {
    require_editor_window(&window)?;
    let server = Arc::clone(&state.server);
    tauri::async_runtime::spawn_blocking(move || {
        let (_, maybe_proj) = server.snapshot();
        let rev = maybe_proj
            .as_ref()
            .map(|p| p.revision)
            .ok_or_else(|| "当前没有已加载的工程".to_string())?;
        let prop = run_active_rpc(
            &server,
            "draft.propose",
            json!({
                "expected_revision": rev,
                "author": "desktop_ui",
                "source": "desktop_ui",
                "summary": if locked { format!("锁定轨道 {track_id}") } else { format!("解锁轨道 {track_id}") },
                "ops": [{
                    "op": "set_track_lock",
                    "track_id": track_id,
                    "locked": locked
                }]
            }),
            true,
        )?;
        let draft_id = prop.data["draft"]["draft_id"]
            .as_str()
            .ok_or_else(|| "创建锁定草案失败".to_string())?
            .to_string();
        run_active_rpc(&server, "draft.apply", json!({ "draft_id": draft_id }), true)
    })
    .await
    .map_err(|e| format!("切换轨道锁定失败: {e}"))?
}

#[tauri::command]
pub async fn editor_render_mp4(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    output_path: Option<String>,
    target_lufs: Option<f64>,
) -> Result<EditorActionResult, String> {
    require_editor_window(&window)?;
    // 免费商业版允许导出带可见试用水印的 MP4；无水印高清导出由 entitlement::resolve_export_security_policy 裁决。
    let server = Arc::clone(&state.server);
    tauri::async_runtime::spawn_blocking(move || {
        let mut params = json!({});
        if let Some(p) = output_path.filter(|s| !s.trim().is_empty()) {
            params["output_path"] = json!(p);
        }
        if let Some(l) = target_lufs {
            params["target_lufs"] = json!(l);
        }
        run_active_rpc(&server, "render.mp4", params, true)
    })
    .await
    .map_err(|e| format!("导出成片线程异常: {e}"))?
}

#[allow(clippy::too_many_arguments)]
#[tauri::command]
pub async fn editor_post_finish(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    output_path: Option<String>,
    target_fps: Option<f64>,
    denoise_strength: Option<f32>,
    interpolate_mode: Option<String>,
    sharpen_amount: Option<f32>,
    write_verified_json: Option<bool>,
    target_lufs: Option<f64>,
) -> Result<EditorActionResult, String> {
    require_editor_window(&window)?;
    let server = Arc::clone(&state.server);
    tauri::async_runtime::spawn_blocking(move || {
        let mut params = json!({});
        if let Some(p) = output_path.filter(|s| !s.trim().is_empty()) {
            params["output_path"] = json!(p);
        }
        if let Some(v) = target_fps {
            params["target_fps"] = json!(v);
        }
        if let Some(v) = denoise_strength {
            params["denoise_strength"] = json!(v);
        }
        if let Some(v) = interpolate_mode.filter(|s| !s.trim().is_empty()) {
            params["interpolate_mode"] = json!(v);
        }
        if let Some(v) = sharpen_amount {
            params["sharpen_amount"] = json!(v);
        }
        if let Some(v) = write_verified_json {
            params["write_verified_json"] = json!(v);
        }
        if let Some(v) = target_lufs {
            params["target_lufs"] = json!(v);
        }
        run_active_rpc(&server, "render.post_finish", params, true)
    })
    .await
    .map_err(|e| format!("30 fps 精修导出线程异常: {e}"))?
}

#[tauri::command]
pub async fn editor_set_time_jumps(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    time_jumps: Value,
) -> Result<EditorActionResult, String> {
    require_editor_window(&window)?;
    let server = Arc::clone(&state.server);
    tauri::async_runtime::spawn_blocking(move || {
        run_active_rpc(
            &server,
            "structure.set_time_jumps",
            json!({ "time_jumps": time_jumps }),
            true,
        )
    })
    .await
    .map_err(|e| format!("更新跳时转场卡线程异常: {e}"))?
}

#[tauri::command]
pub async fn editor_set_ending_preset(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    ending_preset: Value,
) -> Result<EditorActionResult, String> {
    require_editor_window(&window)?;
    let server = Arc::clone(&state.server);
    tauri::async_runtime::spawn_blocking(move || {
        run_active_rpc(
            &server,
            "structure.set_ending_preset",
            json!({ "ending_preset": ending_preset }),
            true,
        )
    })
    .await
    .map_err(|e| format!("更新统一片尾预设线程异常: {e}"))?
}

#[tauri::command]
pub async fn editor_set_introduced_characters(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    names: Vec<String>,
) -> Result<EditorActionResult, String> {
    require_editor_window(&window)?;
    let server = Arc::clone(&state.server);
    tauri::async_runtime::spawn_blocking(move || {
        run_active_rpc(
            &server,
            "cast.set_introduced_characters",
            json!({ "names": names }),
            true,
        )
    })
    .await
    .map_err(|e| format!("更新跨集已落牌角色台账线程异常: {e}"))?
}

#[tauri::command]
pub async fn editor_export_jianying(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    write_local: bool,
    out_dir: Option<String>,
    overlay_mode: Option<String>,
) -> Result<EditorActionResult, String> {
    require_editor_window(&window)?;
    crate::editor_core::entitlement::require_commercial_feature("export_jianying")
        .map_err(map_editor_err)?;
    let server = Arc::clone(&state.server);
    let watch = Arc::clone(&state.export_watch);
    tauri::async_runtime::spawn_blocking(move || {
        let mut params = json!({ "write_local": write_local, "overlay_mode":overlay_mode });
        if let Some(d) = out_dir.filter(|s| !s.trim().is_empty()) {
            params["out_dir"] = json!(d);
        }
        let res = run_active_rpc(&server, "export.jianying", params, true)?;
        *watch.lock().map_err(|_| "无法记录剪映回片任务".to_string())? =
            ExportWatch::new(&res.project, Path::new(&res.project_path));
        Ok(res)
    })
    .await
    .map_err(|e| format!("导出剪映草稿线程异常: {e}"))?
}

#[tauri::command]
pub async fn editor_find_jianying_export(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    project_id: String,
    expected_revision: u64,
    draft_name: String,
) -> Result<Option<String>, String> {
    require_editor_window(&window)?;
    let server = Arc::clone(&state.server);
    let watch = Arc::clone(&state.export_watch);
    tauri::async_runtime::spawn_blocking(move || {
        let (_, current) = server.snapshot();
        let mut guard = watch.lock().map_err(|_| "无法读取剪映回片任务".to_string())?;
        let entry = guard.as_mut().ok_or("当前没有待检测的剪映导出，请手动选择文件")?;
        if !current.as_ref().is_some_and(|p| p.project_id == project_id
            && p.revision == expected_revision && entry.matches(p, &draft_name)) {
            return Err("工程或剪映草稿已变化，已停止本次自动检测".to_owned());
        }
        let path = entry.poll().map_err(map_editor_err)?;
        if path.is_some() { *guard = None; }
        Ok(path)
    }).await.map_err(|_| "检查剪映导出状态失败".to_owned())?
}

#[tauri::command]
pub async fn editor_av_sync(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    video_path: String,
    reference_path: Option<String>,
    project_id: Option<String>,
    expected_revision: Option<u64>,
    calibrate: bool,
    force: Option<bool>,
) -> Result<SyncReport, String> {
    require_editor_window(&window)?;
    let server = Arc::clone(&state.server);
    tauri::async_runtime::spawn_blocking(move || {
        let stale = || EditorError::new("SYNC_PROJECT_CHANGED", 409, "工程已修改或切换，请重新检测");
        let (project_path, project) = match (project_id, expected_revision) {
            (Some(id), Some(rev)) => {
                let (path, snapshot) = server.snapshot();
                if !snapshot.as_ref().is_some_and(|p| p.project_id == id && p.revision == rev) {
                    return Err(stale().message);
                }
                (path, snapshot)
            }
            (None, None) if reference_path.is_some() => (None, None),
            _ => return Err("请打开对应的剪辑工程或选择参考片".to_string()),
        };
        let key = project.as_ref().map(av_sync::timeline_key).transpose().map_err(map_editor_err)?;
        av_sync::run_with_progress(project.as_ref(), project_path.as_deref(), Path::new(&video_path), reference_path.as_deref().map(Path::new), calibrate, force.unwrap_or(false), || {
            if let Some(expected) = key {
                let (path, live) = server.snapshot();
                if path != project_path || av_sync::timeline_key(&live.ok_or_else(stale)?)? != expected {
                    return Err(stale());
                }
            }
            Ok(())
        }, |step| {
            // 仅反馈阶段，不发送任何文件路径或工程信息。
            let _ = window.emit_to(window.label(), "hm-shot-progress", step);
        }).map_err(map_editor_err)
    }).await.map_err(|_| "逐镜检测中断，请重试".to_string())?
}

#[tauri::command]
pub async fn editor_dub_status(
    app: AppHandle,
    window: WebviewWindow,
) -> Result<DubStatusReport, String> {
    require_editor_window(&window)?;
    cloud::set_runtime_proxy_url(current_proxy_url(&app));
    tauri::async_runtime::spawn_blocking(build_dub_status_report)
        .await
        .map_err(|e| format!("查询配音状态异常: {e}"))
}

#[tauri::command]
pub async fn editor_pick_audio(
    app: AppHandle,
    window: WebviewWindow,
) -> Result<Option<String>, String> {
    require_editor_window(&window)?;
    tauri::async_runtime::spawn_blocking(move || {
        let picked = app
            .dialog()
            .file()
            .set_title("选择本地音频文件（配音 / BGM）")
            .add_filter("Audio", &["mp3", "wav", "m4a", "aac", "ogg", "flac"])
            .blocking_pick_file();
        let Some(file) = picked else {
            return Ok(None);
        };
        let path = file
            .into_path()
            .map_err(|_| "无法解析所选本地音频路径".to_string())?;
        Ok(Some(dunce::simplified(&path).display().to_string()))
    })
    .await
    .map_err(|e| format!("音频选择弹窗异常: {e}"))?
}

#[tauri::command]
pub async fn editor_add_audio_clip(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    params: Value,
) -> Result<EditorActionResult, String> {
    require_editor_window(&window)?;
    let server = Arc::clone(&state.server);
    tauri::async_runtime::spawn_blocking(move || run_active_rpc(&server, "audio.add", params, true))
        .await
        .map_err(|e| format!("导入音频线程异常: {e}"))?
}

#[tauri::command]
pub async fn editor_remove_audio_clip(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    clip_id: String,
) -> Result<EditorActionResult, String> {
    require_editor_window(&window)?;
    let server = Arc::clone(&state.server);
    tauri::async_runtime::spawn_blocking(move || {
        run_active_rpc(&server, "audio.remove", json!({ "clip_id": clip_id }), true)
    })
    .await
    .map_err(|e| format!("删除音频片段线程异常: {e}"))?
}

#[tauri::command]
pub async fn editor_update_audio_mix(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    params: Value,
) -> Result<EditorActionResult, String> {
    require_editor_window(&window)?;
    let server = Arc::clone(&state.server);
    tauri::async_runtime::spawn_blocking(move || run_active_rpc(&server, "audio.mix", params, true))
        .await
        .map_err(|e| format!("更新混音参数线程异常: {e}"))?
}

#[tauri::command]
pub async fn editor_trim_clip(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    clip_id: String,
    new_start_ms: u64,
    new_source_in_ms: Option<u64>,
    new_duration_ms: u64,
    project_id: String,
    expected_revision: u64,
) -> Result<EditorActionResult, String> {
    require_editor_window(&window)?;
    let server = Arc::clone(&state.server);
    tauri::async_runtime::spawn_blocking(move || {
        let mut params = json!({
            "clip_id": clip_id,
            "new_start_ms": new_start_ms,
            "new_duration_ms": new_duration_ms,
            "project_id": project_id,
            "expected_revision": expected_revision
        });
        if let Some(src_in) = new_source_in_ms {
            params["new_source_in_ms"] = json!(src_in);
        }
        run_active_rpc(&server, "clip.trim", params, true)
    })
    .await
    .map_err(|e| format!("修剪视频片段线程异常: {e}"))?
}

#[tauri::command]
pub async fn editor_trim_audio_clip(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    clip_id: String,
    new_start_ms: Option<u64>,
    new_source_in_ms: Option<u64>,
    new_duration_ms: u64,
    project_id: String,
    expected_revision: u64,
) -> Result<EditorActionResult, String> {
    require_editor_window(&window)?;
    let server = Arc::clone(&state.server);
    tauri::async_runtime::spawn_blocking(move || {
        let mut params = json!({
            "clip_id": clip_id,
            "new_duration_ms": new_duration_ms,
            "project_id": project_id,
            "expected_revision": expected_revision
        });
        if let Some(st) = new_start_ms {
            params["new_start_ms"] = json!(st);
        }
        if let Some(src_in) = new_source_in_ms {
            params["new_source_in_ms"] = json!(src_in);
        }
        run_active_rpc(&server, "audio.trim", params, true)
    })
    .await
    .map_err(|e| format!("修剪音频片段线程异常: {e}"))?
}

#[tauri::command]
pub async fn editor_set_audio_envelope(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    clip_id: String,
    volume: Option<f64>,
    fade_in_ms: Option<u64>,
    fade_out_ms: Option<u64>,
    gain_points: Option<Value>,
) -> Result<EditorActionResult, String> {
    require_editor_window(&window)?;
    let server = Arc::clone(&state.server);
    tauri::async_runtime::spawn_blocking(move || {
        let mut params = json!({ "clip_id": clip_id });
        if let Some(v) = volume {
            params["volume"] = json!(v);
        }
        if let Some(fi) = fade_in_ms {
            params["fade_in_ms"] = json!(fi);
        }
        if let Some(fo) = fade_out_ms {
            params["fade_out_ms"] = json!(fo);
        }
        if let Some(pts) = gain_points {
            params["gain_points"] = pts;
        }
        run_active_rpc(&server, "audio.envelope", params, true)
    })
    .await
    .map_err(|e| format!("更新音频包络线程异常: {e}"))?
}

#[tauri::command]
pub async fn editor_upsert_marker(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    marker_id: Option<String>,
    at_ms: u64,
    label: String,
    color: Option<String>,
) -> Result<EditorActionResult, String> {
    require_editor_window(&window)?;
    let server = Arc::clone(&state.server);
    tauri::async_runtime::spawn_blocking(move || {
        let mut params = json!({
            "at_ms": at_ms,
            "label": label
        });
        if let Some(id) = marker_id.filter(|s| !s.trim().is_empty()) {
            params["marker_id"] = json!(id);
        }
        if let Some(c) = color.filter(|s| !s.trim().is_empty()) {
            params["color"] = json!(c);
        }
        run_active_rpc(&server, "marker.upsert", params, true)
    })
    .await
    .map_err(|e| format!("设置时间轴标记线程异常: {e}"))?
}

#[tauri::command]
pub async fn editor_remove_marker(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    marker_id: String,
) -> Result<EditorActionResult, String> {
    require_editor_window(&window)?;
    let server = Arc::clone(&state.server);
    tauri::async_runtime::spawn_blocking(move || {
        run_active_rpc(&server, "marker.remove", json!({ "marker_id": marker_id }), true)
    })
    .await
    .map_err(|e| format!("删除时间轴标记线程异常: {e}"))?
}

#[tauri::command]
pub async fn editor_audio_automix(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    params: Value,
) -> Result<EditorActionResult, String> {
    require_editor_window(&window)?;
    let server = Arc::clone(&state.server);
    tauri::async_runtime::spawn_blocking(move || {
        run_active_rpc(&server, "audio.automix", params, true)
    })
    .await
    .map_err(|e| format!("智能自动混音线程异常: {e}"))?
}

#[tauri::command]
pub async fn editor_analyze_rhythm(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    params: Value,
) -> Result<EditorActionResult, String> {
    require_editor_window(&window)?;
    let server = Arc::clone(&state.server);
    tauri::async_runtime::spawn_blocking(move || {
        run_active_rpc(&server, "rhythm.analyze", params, true)
    })
    .await
    .map_err(|e| format!("节奏分析线程异常: {e}"))?
}

#[tauri::command]
pub async fn editor_plan_rhythm(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    params: Value,
) -> Result<EditorActionResult, String> {
    require_editor_window(&window)?;
    let server = Arc::clone(&state.server);
    tauri::async_runtime::spawn_blocking(move || {
        run_active_rpc(&server, "rhythm.plan", params, true)
    })
    .await
    .map_err(|e| format!("节奏卡点规划线程异常: {e}"))?
}

#[tauri::command]
pub async fn editor_score_status(
    app: AppHandle,
    window: WebviewWindow,
) -> Result<ScoringStatusReport, String> {
    require_editor_window(&window)?;
    cloud::set_runtime_proxy_url(current_proxy_url(&app));
    tauri::async_runtime::spawn_blocking(build_scoring_status_report)
        .await
        .map_err(|e| format!("读取配乐状态异常: {e}"))
}

#[tauri::command]
pub async fn editor_save_score_config(
    window: WebviewWindow,
    params: Value,
) -> Result<ScoringStatusReport, String> {
    require_editor_window(&window)?;
    tauri::async_runtime::spawn_blocking(move || {
        update_scoring_config_from_json(&params).map_err(map_editor_err)
    })
    .await
    .map_err(|e| format!("保存配乐配置异常: {e}"))?
}

#[tauri::command]
pub async fn editor_score_jobs(window: WebviewWindow) -> Result<Value, String> {
    require_editor_window(&window)?;
    tauri::async_runtime::spawn_blocking(move || list_scoring_receipts().map_err(map_editor_err))
        .await
        .map_err(|e| format!("读取配乐任务列表异常: {e}"))?
}

#[tauri::command]
pub async fn editor_pick_music_pool(
    app: AppHandle, window: WebviewWindow,
) -> Result<Option<Vec<String>>, String> {
    require_editor_window(&window)?;
    tauri::async_runtime::spawn_blocking(move || {
        let picked = app.dialog().file()
            .set_title("选择本地配乐（可多选，最多 24 首）")
            .add_filter("音频", &["mp3", "wav", "m4a", "aac", "ogg", "flac"])
            .blocking_pick_files();
        let Some(files) = picked else { return Ok(None); };
        if files.len() > 24 {return Err("每次最多选择 24 首".to_owned());}
        let mut paths = Vec::new();
        for f in files {
            let path = f.into_path().map_err(|_|"无法解析所选曲目".to_owned())?;
            paths.push(dunce::simplified(&path).display().to_string());
        }
        Ok(Some(paths))
    }).await.map_err(|e| format!("选择配乐异常: {e}"))?
}

#[tauri::command]
pub async fn editor_music_plan(
    window: WebviewWindow, state: State<'_, EditorBridgeState>, paths: Vec<String>,
    music_density: Option<String>,
) -> Result<Value, String> {
    require_editor_window(&window)?;
    let server = Arc::clone(&state.server);
    tauri::async_runtime::spawn_blocking(move || {
        let mut params = json!({"paths": paths});
        if let Some(d) = music_density.filter(|s| !s.trim().is_empty()) {
            params["music_density"] = json!(d);
        }
        run_active_rpc(&server, "music.plan", params, false).map(|r| r.data)
    }).await.map_err(|e| format!("配乐分析异常: {e}"))?
}

#[tauri::command]
pub async fn editor_arrange_music(
    window: WebviewWindow, state: State<'_, EditorBridgeState>, paths: Vec<String>,
    project_id: String, expected_revision: u64, music_density: Option<String>,
) -> Result<EditorActionResult, String> {
    require_editor_window(&window)?;
    let server = Arc::clone(&state.server);
    tauri::async_runtime::spawn_blocking(move || {
        let mut params = json!({
            "paths": paths, "project_id": project_id, "expected_revision": expected_revision
        });
        if let Some(d) = music_density.filter(|s| !s.trim().is_empty()) {
            params["music_density"] = json!(d);
        }
        run_active_rpc(&server, "music.arrange", params, true)
    }).await.map_err(|e| format!("配乐铺轨异常: {e}"))?
}

#[tauri::command]
pub async fn editor_music_audit(
    window: WebviewWindow, state: State<'_, EditorBridgeState>,
    video_path: Option<String>, music_density: Option<String>,
) -> Result<Value, String> {
    require_editor_window(&window)?;
    let server = Arc::clone(&state.server);
    tauri::async_runtime::spawn_blocking(move || {
        let mut params = json!({});
        if let Some(v) = video_path.filter(|s| !s.trim().is_empty()) {
            params["video_path"] = json!(v);
        }
        if let Some(d) = music_density.filter(|s| !s.trim().is_empty()) {
            params["music_density"] = json!(d);
        }
        run_active_rpc(&server, "music.audit", params, false).map(|r| r.data)
    }).await.map_err(|e| format!("配乐验收异常: {e}"))?
}

#[tauri::command]
pub async fn editor_score_cue_sheet(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    params: Value,
) -> Result<EditorActionResult, String> {
    require_editor_window(&window)?;
    let server = Arc::clone(&state.server);
    tauri::async_runtime::spawn_blocking(move || {
        run_active_rpc(&server, "score.cue_sheet", params, false)
    })
    .await
    .map_err(|e| format!("生成配乐提示词线程异常: {e}"))?
}

#[tauri::command]
pub async fn editor_score_auto_plan(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    params: Value,
) -> Result<EditorActionResult, String> {
    require_editor_window(&window)?;
    cloud::set_runtime_proxy_url(current_proxy_url(&app));
    let persist = params["persist"].as_bool().unwrap_or(false);
    let server = Arc::clone(&state.server);
    tauri::async_runtime::spawn_blocking(move || {
        run_active_rpc(&server, "score.auto_plan", params, persist)
    })
    .await
    .map_err(|e| format!("规划整集配乐线程异常: {e}"))?
}

#[tauri::command]
pub async fn editor_score_batch(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    params: Value,
) -> Result<EditorActionResult, String> {
    require_editor_window(&window)?;
    cloud::set_runtime_proxy_url(current_proxy_url(&app));
    let server = Arc::clone(&state.server);
    tauri::async_runtime::spawn_blocking(move || {
        run_active_rpc(&server, "score.batch", params, true)
    })
    .await
    .map_err(|e| format!("整集云端配乐线程异常: {e}"))?
}

#[tauri::command]
pub async fn editor_score_submit(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    params: Value,
) -> Result<EditorActionResult, String> {
    require_editor_window(&window)?;
    cloud::set_runtime_proxy_url(current_proxy_url(&app));
    let server = Arc::clone(&state.server);
    tauri::async_runtime::spawn_blocking(move || {
        run_active_rpc(&server, "score.submit", params, true)
    })
    .await
    .map_err(|e| format!("提交云端配乐线程异常: {e}"))?
}

#[tauri::command]
pub async fn editor_score_import(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    params: Value,
) -> Result<EditorActionResult, String> {
    require_editor_window(&window)?;
    let server = Arc::clone(&state.server);
    tauri::async_runtime::spawn_blocking(move || {
        run_active_rpc(&server, "score.import", params, true)
    })
    .await
    .map_err(|e| format!("导入云端配乐线程异常: {e}"))?
}

#[tauri::command]
pub async fn editor_export_stems(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    params: Value,
) -> Result<EditorActionResult, String> {
    require_editor_window(&window)?;
    let server = Arc::clone(&state.server);
    tauri::async_runtime::spawn_blocking(move || {
        run_active_rpc(&server, "export.stems", params, true)
    })
    .await
    .map_err(|e| format!("导出分轨打包线程异常: {e}"))?
}

#[tauri::command]
pub async fn editor_score_profiles(window: WebviewWindow) -> Result<Value, String> {
    require_editor_window(&window)?;
    Ok(list_scoring_profiles())
}

#[tauri::command]
pub async fn editor_score_separate(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    params: Value,
) -> Result<EditorActionResult, String> {
    require_editor_window(&window)?;
    let persist = params["dry_run"].as_bool() != Some(true);
    let server = Arc::clone(&state.server);
    tauri::async_runtime::spawn_blocking(move || {
        run_active_rpc(&server, "score.separate", params, persist)
    })
    .await
    .map_err(|e| format!("云端音频分离线程异常: {e}"))?
}

#[tauri::command]
pub async fn editor_score_separate_local(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    params: Value,
) -> Result<EditorActionResult, String> {
    require_editor_window(&window)?;
    let server = Arc::clone(&state.server);
    tauri::async_runtime::spawn_blocking(move || {
        run_active_rpc(&server, "score.separate_local", params, true)
    })
    .await
    .map_err(|e| format!("本地音频分离线程异常: {e}"))?
}

#[tauri::command]
pub async fn editor_export_clips_zip(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    params: Value,
) -> Result<EditorActionResult, String> {
    require_editor_window(&window)?;
    let server = Arc::clone(&state.server);
    tauri::async_runtime::spawn_blocking(move || {
        run_active_rpc(&server, "export.clips_zip", params, true)
    })
    .await
    .map_err(|e| format!("导出分镜子视频打包线程异常: {e}"))?
}

#[tauri::command]
pub async fn editor_list_projects(window: WebviewWindow) -> Result<Vec<ProjectSummary>, String> {
    require_editor_window(&window)?;
    tauri::async_runtime::spawn_blocking(list_projects)
        .await
        .map_err(|e| format!("读取本地工程列表异常: {e}"))
}

#[tauri::command]
pub async fn editor_rename_project(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    project_path: String,
    new_name: String,
) -> Result<ProjectSummary, String> {
    require_editor_window(&window)?;
    let server = Arc::clone(&state.server);
    tauri::async_runtime::spawn_blocking(move || {
        let target_path = PathBuf::from(project_path.trim());
        let summary = rename_project(&target_path, &new_name).map_err(map_editor_err)?;
        let (active_path, active_proj) = server.snapshot();
        if let (Some(ap), Some(mut proj)) = (active_path, active_proj) {
            let c_act = fs::canonicalize(&ap).unwrap_or(ap.clone());
            let c_tgt = fs::canonicalize(&target_path).unwrap_or(target_path);
            if c_act == c_tgt {
                proj.name = summary.name.clone();
                proj.updated_at = summary.updated_at.clone();
                server.set_active_project(ap, proj);
            } else {
                server.notify_change();
            }
        } else {
            server.notify_change();
        }
        Ok(summary)
    })
    .await
    .map_err(|e| format!("重命名工程线程异常: {e}"))?
}

#[tauri::command]
pub async fn editor_duplicate_project(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    project_path: String,
    new_name: Option<String>,
) -> Result<ProjectSummary, String> {
    require_editor_window(&window)?;
    let server = Arc::clone(&state.server);
    tauri::async_runtime::spawn_blocking(move || {
        let summary = duplicate_project(Path::new(project_path.trim()), new_name.as_deref())
            .map_err(map_editor_err)?;
        server.notify_change();
        Ok(summary)
    })
    .await
    .map_err(|e| format!("复制工程副本线程异常: {e}"))?
}

#[derive(Debug, Clone, Serialize)]
pub struct DeleteProjectResponse {
    pub projects: Vec<ProjectSummary>,
    pub freed_project_bytes: u64,
    pub freed_cloud_cache_bytes: u64,
    pub deleted_cloud_cache_files: usize,
    pub total_freed_bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ClearProjectCacheResponse {
    pub projects: Vec<ProjectSummary>,
    pub freed_bytes: u64,
    pub removed_entries: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct StorageCleanupResponse {
    pub projects: Vec<ProjectSummary>,
    pub freed_bytes: u64,
    pub removed_entries: usize,
    pub overview: StorageOverview,
}

#[tauri::command]
pub async fn editor_inspect_project_delete(
    window: WebviewWindow,
    project_path: String,
) -> Result<ProjectDeletePlan, String> {
    require_editor_window(&window)?;
    tauri::async_runtime::spawn_blocking(move || {
        storage::inspect_project_delete(Path::new(project_path.trim())).map_err(map_editor_err)
    })
    .await
    .map_err(|e| format!("检查删除信息线程异常: {e}"))?
}

#[tauri::command]
pub async fn editor_delete_project(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    project_path: String,
    delete_cloud_cache: Option<bool>,
) -> Result<DeleteProjectResponse, String> {
    require_editor_window(&window)?;
    let server = Arc::clone(&state.server);
    let preview_audio = Arc::clone(&state.preview_audio);
    let purge_cloud = delete_cloud_cache.unwrap_or(false);
    tauri::async_runtime::spawn_blocking(move || {
        let target_path = PathBuf::from(project_path.trim());
        let (active_path, _) = server.snapshot();
        let matches_active = active_path.as_ref().is_some_and(|ap| {
            let c_act = fs::canonicalize(ap).unwrap_or_else(|_| ap.clone());
            let c_tgt = fs::canonicalize(&target_path).unwrap_or_else(|_| target_path.clone());
            c_act == c_tgt
        });
        if matches_active {
            if let Ok(mut guard) = preview_audio.lock() {
                guard.clear();
            }
        }
        let outcome = storage::delete_project_with_options(&target_path, purge_cloud)
            .map_err(map_editor_err)?;
        if matches_active {
            server.clear_active_project();
        } else {
            server.notify_change();
        }
        Ok(DeleteProjectResponse {
            projects: list_projects(),
            freed_project_bytes: outcome.freed_project_bytes,
            freed_cloud_cache_bytes: outcome.freed_cloud_cache_bytes,
            deleted_cloud_cache_files: outcome.deleted_cloud_cache_files,
            total_freed_bytes: outcome.total_freed_bytes,
        })
    })
    .await
    .map_err(|e| format!("删除工程线程异常: {e}"))?
}

#[tauri::command]
pub async fn editor_clear_project_cache(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    project_path: String,
) -> Result<ClearProjectCacheResponse, String> {
    require_editor_window(&window)?;
    let server = Arc::clone(&state.server);
    let preview_audio = Arc::clone(&state.preview_audio);
    tauri::async_runtime::spawn_blocking(move || {
        let target_path = PathBuf::from(project_path.trim());
        let (active_path, _) = server.snapshot();
        let matches_active = active_path.as_ref().is_some_and(|ap| {
            let c_act = fs::canonicalize(ap).unwrap_or_else(|_| ap.clone());
            let c_tgt = fs::canonicalize(&target_path).unwrap_or_else(|_| target_path.clone());
            c_act == c_tgt
        });
        if matches_active {
            if let Ok(mut guard) = preview_audio.lock() {
                guard.clear();
            }
        }
        let outcome = storage::clear_project_cache(&target_path).map_err(map_editor_err)?;
        server.notify_change();
        Ok(ClearProjectCacheResponse {
            projects: list_projects(),
            freed_bytes: outcome.freed_bytes,
            removed_entries: outcome.removed_entries,
        })
    })
    .await
    .map_err(|e| format!("清理工程缓存线程异常: {e}"))?
}

#[tauri::command]
pub async fn editor_storage_overview(window: WebviewWindow) -> Result<StorageOverview, String> {
    require_editor_window(&window)?;
    tauri::async_runtime::spawn_blocking(|| {
        storage::inspect_storage_overview().map_err(map_editor_err)
    })
    .await
    .map_err(|e| format!("扫描本地存储线程异常: {e}"))?
}

#[tauri::command]
pub async fn editor_cleanup_storage(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    request: StorageCleanupRequest,
) -> Result<StorageCleanupResponse, String> {
    require_editor_window(&window)?;
    let server = Arc::clone(&state.server);
    let preview_audio = Arc::clone(&state.preview_audio);
    tauri::async_runtime::spawn_blocking(move || {
        if request.clear_project_caches {
            if let Ok(mut guard) = preview_audio.lock() {
                guard.clear();
            }
        }
        let outcome = storage::cleanup_storage(&request).map_err(map_editor_err)?;
        server.notify_change();
        Ok(StorageCleanupResponse {
            projects: list_projects(),
            freed_bytes: outcome.freed_bytes,
            removed_entries: outcome.removed_entries,
            overview: outcome.overview,
        })
    })
    .await
    .map_err(|e| format!("清理本地存储线程异常: {e}"))?
}

#[tauri::command]
pub async fn editor_close_project(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
) -> Result<(), String> {
    require_editor_window(&window)?;
    state.server.clear_active_project();
    Ok(())
}

#[tauri::command]
pub async fn editor_tool_list(window: WebviewWindow) -> Result<Vec<MiniToolDescriptor>, String> {
    require_editor_window(&window)?;
    tauri::async_runtime::spawn_blocking(list_mini_tools)
        .await
        .map_err(|e| format!("获取小工具列表异常: {e}"))
}

#[tauri::command]
pub async fn editor_run_tool(
    app: AppHandle,
    window: WebviewWindow,
    tool_id: String,
    params: Value,
) -> Result<Value, String> {
    require_editor_window(&window)?;
    cloud::set_runtime_proxy_url(current_proxy_url(&app));
    tauri::async_runtime::spawn_blocking(move || {
        run_mini_tool(&tool_id, &params).map_err(map_editor_err)
    })
    .await
    .map_err(|e| format!("运行本地小工具异常: {e}"))?
}

#[tauri::command]
pub async fn editor_reveal_path(window: WebviewWindow, path: String) -> Result<(), String> {
    require_editor_window(&window)?;
    let target = dunce::simplified(Path::new(path.trim())).to_path_buf();
    let folder = if target.is_file() {
        target
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| target.clone())
    } else {
        target.clone()
    };
    if !folder.exists() {
        return Err("目标路径不存在".to_string());
    }

    #[cfg(target_os = "macos")]
    {
        let mut cmd = std::process::Command::new("open");
        if target.is_file() {
            cmd.arg("-R").arg(&target);
        } else {
            cmd.arg(&folder);
        }
        cmd.spawn().map_err(|e| format!("打开 Finder 失败: {e}"))?;
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        let mut cmd = std::process::Command::new("explorer.exe");
        if target.is_file() {
            let quoted = target.display().to_string().replace('"', "");
            cmd.raw_arg(format!("/select,\"{quoted}\""));
        } else {
            cmd.arg(&folder);
        }
        cmd.spawn()
            .map_err(|e| format!("打开资源管理器失败: {e}"))?;
    }
    Ok(())
}

#[tauri::command]
pub fn editor_entitlement_status(
    window: WebviewWindow,
) -> Result<crate::editor_core::entitlement::EntitlementSnapshot, String> {
    require_editor_window(&window)?;
    Ok(crate::editor_core::entitlement::current_entitlement_snapshot())
}

#[tauri::command]
pub async fn editor_entitlement_refresh(
    app: AppHandle,
    window: WebviewWindow,
) -> Result<crate::editor_core::entitlement::EntitlementSnapshot, String> {
    require_editor_window(&window)?;
    let proxy = current_proxy_url(&app);
    let snap = cloud::cloud_refresh_entitlement_lease(proxy)
        .await
        .map_err(map_editor_err)?;
    sync_bridge_after_lease_refresh(&app);
    Ok(snap)
}

#[tauri::command]
pub async fn editor_cloud_list_devices(
    app: AppHandle,
    window: WebviewWindow,
) -> Result<Value, String> {
    require_editor_window(&window)?;
    let proxy = current_proxy_url(&app);
    cloud::cloud_list_devices(proxy)
        .await
        .map_err(map_editor_err)
}

#[tauri::command]
pub async fn editor_cloud_revoke_device(
    app: AppHandle,
    window: WebviewWindow,
    device_id: i64,
) -> Result<Value, String> {
    require_editor_window(&window)?;
    let proxy = current_proxy_url(&app);
    cloud::cloud_revoke_device(device_id, proxy)
        .await
        .map_err(map_editor_err)
}

#[tauri::command]
pub async fn editor_cloud_fetch_style_pack(
    app: AppHandle,
    window: WebviewWindow,
    pack_code: String,
) -> Result<String, String> {
    require_editor_window(&window)?;
    let proxy = current_proxy_url(&app);
    cloud::cloud_fetch_encrypted_style_pack(&pack_code, proxy)
        .await
        .map_err(map_editor_err)
}

#[tauri::command]
pub fn editor_register_media_handle(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    path: String,
) -> Result<Option<String>, String> {
    require_editor_window(&window)?;
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    Ok(state.server.register_media_path(Path::new(trimmed)))
}

#[tauri::command]
pub fn editor_bridge_status(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
) -> Result<Value, String> {
    require_editor_window(&window)?;
    let enabled = state.server.is_bridge_enabled();
    let (_, account_uid, site_origin) = state.server.bridge_meta_snapshot();
    Ok(json!({
        "bridge_enabled": enabled,
        "ipc_port": if enabled { state.server.port } else { 0 },
        "commercial": cfg!(feature = "commercial-gui"),
        "protocol_version": crate::editor_core::server::PROTOCOL_VERSION,
        "account_uid": account_uid,
        "site_origin": site_origin,
        "capabilities": crate::editor_core::server::DESKTOP_CAPABILITIES,
    }))
}

#[tauri::command]
pub async fn editor_set_agent_bridge(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    enabled: bool,
) -> Result<Value, String> {
    require_editor_window(&window)?;
    if !enabled {
        state.server.disable_bridge();
        let _ = crate::editor_core::server::write_bridge_preference(false, None, None);
        return Ok(json!({
            "bridge_enabled": false,
            "ipc_port": 0,
            "protocol_version": crate::editor_core::server::PROTOCOL_VERSION,
        }));
    }
    let auth = cloud::current_cloud_auth_status_local();
    let mut account_uid = auth.user.as_ref().map(|u| u.id);
    let site_origin = resolve_bridge_site_origin(&auth);
    if cfg!(feature = "commercial-gui") {
        // 老 72h 租约可能尚未包含 local_agent_bridge，开启联动前主动强刷一次租约。
        let snap = crate::editor_core::entitlement::current_entitlement_snapshot();
        if !snap.active || !snap.features.iter().any(|f| f == "local_agent_bridge") {
            let proxy = current_proxy_url(&app);
            if let Ok(refreshed) = cloud::cloud_refresh_entitlement_lease(proxy).await {
                let _ = refreshed;
            }
        }
        crate::editor_core::entitlement::require_commercial_feature("local_agent_bridge")
            .map_err(map_editor_err)?;
        if let Ok(lease) = crate::editor_core::entitlement::load_verified_active_lease() {
            account_uid = Some(lease.uid);
        }
    }
    let info = state
        .server
        .enable_bridge(account_uid, site_origin.clone())
        .map_err(map_editor_err)?;
    let _ = crate::editor_core::server::write_bridge_preference(
        true,
        account_uid,
        site_origin.as_deref(),
    );
    Ok(json!({
        "bridge_enabled": true,
        "ipc_port": info.port,
        "protocol_version": info.protocol_version,
        "session_id": info.session_id,
    }))
}

#[tauri::command]
pub fn editor_get_live_pointer(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
) -> Result<Option<crate::editor_core::live::LivePointer>, String> {
    require_editor_window(&window)?;
    let (proj_path, _) = state.server.snapshot();
    Ok(proj_path
        .as_deref()
        .and_then(crate::editor_core::live::read_live_pointer))
}

#[tauri::command]
pub fn editor_clear_stale_job(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
) -> Result<Option<crate::editor_core::live::LivePointer>, String> {
    require_editor_window(&window)?;
    let (proj_path, _) = state.server.snapshot();
    let Some(p) = proj_path else {
        return Ok(None);
    };
    let cleared = crate::editor_core::live::clear_stale_job(&p).map_err(map_editor_err)?;
    if let Some(ref ptr) = cleared {
        state.server.emit_live_pointer(ptr);
    }
    Ok(cleared)
}

#[tauri::command]
pub async fn editor_review_list(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    status: Option<String>,
) -> Result<EditorActionResult, String> {
    require_editor_window(&window)?;
    let server = Arc::clone(&state.server);
    tauri::async_runtime::spawn_blocking(move || {
        let params = match status {
            Some(st) => json!({ "status": st }),
            None => json!({}),
        };
        run_active_rpc(&server, "review.list", params, false)
    })
    .await
    .map_err(|e| format!("读取审片批注失败: {e}"))?
}

#[allow(clippy::too_many_arguments)]
#[tauri::command]
pub async fn editor_review_add(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    start_ms: u64,
    end_ms: u64,
    target_type: Option<String>,
    target_id: Option<String>,
    category: Option<String>,
    comment: String,
    author: Option<String>,
) -> Result<EditorActionResult, String> {
    require_editor_window(&window)?;
    let server = Arc::clone(&state.server);
    tauri::async_runtime::spawn_blocking(move || {
        run_active_rpc(
            &server,
            "review.add",
            json!({
                "start_ms": start_ms,
                "end_ms": end_ms,
                "target_type": target_type.unwrap_or_else(|| "range".into()),
                "target_id": target_id,
                "category": category.unwrap_or_else(|| "other".into()),
                "comment": comment,
                "author": author.unwrap_or_else(|| "human".into()),
            }),
            true,
        )
    })
    .await
    .map_err(|e| format!("新增审片批注失败: {e}"))?
}

#[tauri::command]
pub async fn editor_review_update(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    note_id: String,
    comment: Option<String>,
    category: Option<String>,
    status: Option<String>,
) -> Result<EditorActionResult, String> {
    require_editor_window(&window)?;
    let server = Arc::clone(&state.server);
    tauri::async_runtime::spawn_blocking(move || {
        run_active_rpc(
            &server,
            "review.update",
            json!({
                "note_id": note_id,
                "comment": comment,
                "category": category,
                "status": status,
            }),
            true,
        )
    })
    .await
    .map_err(|e| format!("更新审片批注失败: {e}"))?
}

#[tauri::command]
pub async fn editor_review_resolve(
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    note_id: String,
    status: Option<String>,
) -> Result<EditorActionResult, String> {
    require_editor_window(&window)?;
    let server = Arc::clone(&state.server);
    tauri::async_runtime::spawn_blocking(move || {
        run_active_rpc(
            &server,
            "review.resolve",
            json!({
                "note_id": note_id,
                "status": status.unwrap_or_else(|| "addressed".into()),
            }),
            true,
        )
    })
    .await
    .map_err(|e| format!("更新批注状态失败: {e}"))?
}

#[tauri::command]
pub async fn editor_install_agent_skill(
    window: WebviewWindow,
    target: String,
) -> Result<AgentSetupResult, String> {
    require_editor_window(&window)?;
    if cfg!(feature = "commercial-gui") {
        return Err("商业版已统一使用 huimeng-cli Skill，不再写入独立 hm-edit Skill；请在上方开启「允许本机 Agent / CLI 联动」后直接使用 huimeng edit".to_string());
    }
    tauri::async_runtime::spawn_blocking(move || {
        setup_agents(&[target], true, None).map_err(map_editor_err)
    })
    .await
    .map_err(|e| format!("安装智能体技能失败: {e}"))?
}

fn current_proxy_url(app: &AppHandle) -> Option<url::Url> {
    let proxy = crate::resolve_proxy_settings(app)
        .proxy_url()
        .ok()
        .flatten();
    cloud::set_runtime_proxy_url(proxy.clone());
    proxy
}

#[tauri::command]
pub async fn editor_cloud_auth_status(
    app: AppHandle,
    window: WebviewWindow,
    verify: Option<bool>,
) -> Result<CloudAuthStatus, String> {
    require_editor_window(&window)?;
    let proxy = current_proxy_url(&app);
    cloud::cloud_auth_status(verify.unwrap_or(false), proxy)
        .await
        .map_err(map_editor_err)
}

#[tauri::command]
pub async fn editor_cloud_login_password(
    app: AppHandle,
    window: WebviewWindow,
    base_url: String,
    username: String,
    password: String,
) -> Result<CloudAuthStatus, String> {
    require_editor_window(&window)?;
    let proxy = current_proxy_url(&app);
    let status = cloud::cloud_login_password(base_url, username, password, proxy)
        .await
        .map_err(map_editor_err)?;
    let handle = app.clone();
    let notify_status = status.clone();
    tauri::async_runtime::spawn(async move {
        crate::sso_bridge::notify_desktop_logged_in(handle, notify_status).await;
    });
    Ok(status)
}

#[tauri::command]
pub async fn editor_cloud_send_email_code(
    app: AppHandle,
    window: WebviewWindow,
    base_url: String,
    email: String,
) -> Result<String, String> {
    require_editor_window(&window)?;
    let proxy = current_proxy_url(&app);
    cloud::cloud_send_email_code(base_url, email, proxy)
        .await
        .map_err(map_editor_err)
}

#[tauri::command]
pub async fn editor_cloud_login_email_code(
    app: AppHandle,
    window: WebviewWindow,
    base_url: String,
    email: String,
    code: String,
) -> Result<CloudAuthStatus, String> {
    require_editor_window(&window)?;
    let proxy = current_proxy_url(&app);
    let status = cloud::cloud_login_email_code(base_url, email, code, proxy)
        .await
        .map_err(map_editor_err)?;
    let handle = app.clone();
    let notify_status = status.clone();
    tauri::async_runtime::spawn(async move {
        crate::sso_bridge::notify_desktop_logged_in(handle, notify_status).await;
    });
    Ok(status)
}

#[tauri::command]
pub async fn editor_cloud_logout(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
) -> Result<CloudAuthStatus, String> {
    require_editor_window(&window)?;
    state.server.disable_bridge();
    emit_bridge_state_event(&app, &state.server);
    let (status, prev_uid, prev_base) = cloud::cloud_logout_with_prev().map_err(map_editor_err)?;
    let handle = app.clone();
    let notify_status = status.clone();
    tauri::async_runtime::spawn(async move {
        crate::sso_bridge::notify_desktop_logged_out(handle, notify_status, prev_uid, prev_base)
            .await;
    });
    Ok(status)
}

#[tauri::command]
pub async fn editor_cloud_list_projects(
    app: AppHandle,
    window: WebviewWindow,
    page: Option<u32>,
    page_size: Option<u32>,
    keyword: Option<String>,
) -> Result<CloudProjectPage, String> {
    require_editor_window(&window)?;
    let proxy = current_proxy_url(&app);
    cloud::cloud_list_projects(page.unwrap_or(1), page_size.unwrap_or(20), keyword, proxy)
        .await
        .map_err(map_editor_err)
}

#[tauri::command]
pub async fn editor_cloud_list_episodes(
    app: AppHandle,
    window: WebviewWindow,
    project_id: i64,
) -> Result<Vec<CloudEpisodeItem>, String> {
    require_editor_window(&window)?;
    let proxy = current_proxy_url(&app);
    cloud::cloud_list_episodes(project_id, proxy)
        .await
        .map_err(map_editor_err)
}

#[tauri::command]
pub async fn editor_cloud_pull_episodes(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    cancel_state: State<'_, CloudPullCancelState>,
    project_id: i64,
    project_title: String,
    episodes: Vec<CloudEpisodeItem>,
    scope: ClipScope,
    mode: PullMode,
) -> Result<CloudPullResult, String> {
    require_editor_window(&window)?;
    let cancel_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    {
        let mut guard = cancel_state
            .0
            .lock()
            .map_err(|_| "拉取状态锁异常，请重试".to_string())?;
        if guard.is_some() {
            return Err("当前已有云端拉取任务正在进行，请等待完成或先取消".to_string());
        }
        *guard = Some(Arc::clone(&cancel_flag));
    }
    let _cancel_guard = CloudPullCancelGuard {
        slot: Arc::clone(&cancel_state.0),
    };

    let proxy = current_proxy_url(&app);
    let win_emit = window.clone();
    let outcome = cloud::cloud_pull_episodes(
        CloudPullRequest {
            project_id,
            project_title,
            episodes,
            scope,
            mode,
        },
        proxy,
        cancel_flag,
        move |progress| {
            let _ = win_emit.emit("cloud-pull-progress", &progress);
        },
    )
    .await
    .map_err(map_editor_err)?;

    state.server.set_active_project(
        PathBuf::from(&outcome.opened_project_path),
        outcome.opened_project.clone(),
    );
    let opened = make_action_result(
        &state.server,
        Path::new(&outcome.opened_project_path),
        outcome.opened_project,
        outcome.opened_data,
    );
    Ok(CloudPullResult {
        opened,
        created_projects: outcome.created_projects,
        skipped_episodes: outcome.skipped_episodes,
        total_clips: outcome.total_clips,
        total_skipped_clips: outcome.total_skipped_clips,
        total_cached_clips: outcome.total_cached_clips,
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloudSoundPreviewResult {
    pub sound_id: String,
    pub path: String,
    pub media_handle: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloudSyncResult {
    pub action: EditorActionResult,
    pub added_clips: usize,
    pub updated_subtitles: bool,
    pub updated_score_plan: bool,
    pub updated_project_score: bool,
    pub message: String,
}

#[tauri::command]
pub async fn editor_cloud_sound_library(
    app: AppHandle,
    window: WebviewWindow,
    query: Option<String>,
    kind: Option<String>,
    category: Option<String>,
    limit: Option<u32>,
) -> Result<CloudSoundLibraryResponse, String> {
    require_editor_window(&window)?;
    let proxy = current_proxy_url(&app);
    cloud::cloud_list_sound_library(query, kind, category, limit, proxy)
        .await
        .map_err(map_editor_err)
}

#[tauri::command]
pub async fn editor_cloud_preview_sound(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    sound_id: String,
    filename: Option<String>,
    sha256: Option<String>,
) -> Result<CloudSoundPreviewResult, String> {
    require_editor_window(&window)?;
    let proxy = current_proxy_url(&app);
    let path = cloud::cloud_download_sound_library_audio(
        &sound_id,
        filename.as_deref(),
        sha256.as_deref(),
        proxy,
    )
    .await
    .map_err(map_editor_err)?;
    let media_handle = state.server.register_media_path(&path);
    Ok(CloudSoundPreviewResult {
        sound_id,
        path: dunce::simplified(&path).display().to_string(),
        media_handle,
    })
}

#[allow(clippy::too_many_arguments)]
#[tauri::command]
pub async fn editor_cloud_import_sound(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    sound_id: String,
    title: Option<String>,
    kind: Option<String>,
    filename: Option<String>,
    sha256: Option<String>,
    start_ms: Option<u64>,
    track_id: Option<String>,
) -> Result<EditorActionResult, String> {
    require_editor_window(&window)?;
    let proxy = current_proxy_url(&app);
    let path = cloud::cloud_download_sound_library_audio(
        &sound_id,
        filename.as_deref(),
        sha256.as_deref(),
        proxy,
    )
    .await
    .map_err(map_editor_err)?;
    let clean_path = dunce::simplified(&path).display().to_string();
    let target_track = track_id
        .as_deref()
        .filter(|t| matches!(*t, "a2" | "a3"))
        .unwrap_or(if kind.as_deref() == Some("sfx") { "a3" } else { "a3" });
    let params = json!({
        "track_id": target_track,
        "path": clean_path,
        "label": title.unwrap_or_else(|| sound_id.clone()),
        "start_ms": start_ms.unwrap_or(0),
    });
    let server = Arc::clone(&state.server);
    tauri::async_runtime::spawn_blocking(move || run_active_rpc(&server, "audio.add", params, true))
        .await
        .map_err(|_| "导入云端音频任务异常，请重试".to_string())?
}

#[tauri::command]
pub async fn editor_cloud_sync_episode(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, EditorBridgeState>,
    episode_id: Option<i64>,
    refresh_score_plan: Option<bool>,
    refresh_subtitles: Option<bool>,
) -> Result<CloudSyncResult, String> {
    require_editor_window(&window)?;
    let (maybe_path, _) = state.server.snapshot();
    let proj_path = maybe_path.ok_or_else(|| "请先打开已绑定云端分集的工程".to_string())?;
    let proxy = current_proxy_url(&app);
    let outcome = cloud::cloud_sync_project_episodes(
        &proj_path,
        episode_id,
        refresh_score_plan.unwrap_or(true),
        refresh_subtitles.unwrap_or(false),
        proxy,
    )
    .await
    .map_err(map_editor_err)?;
    state
        .server
        .set_active_project(proj_path.clone(), outcome.project.clone());
    let action = make_action_result(
        &state.server,
        &proj_path,
        outcome.project,
        json!({
            "cloud_sync": true,
            "added_clips": outcome.added_clips,
            "updated_subtitles": outcome.updated_subtitles,
            "updated_score_plan": outcome.updated_score_plan,
            "updated_project_score": outcome.updated_project_score,
        }),
    );
    Ok(CloudSyncResult {
        action,
        added_clips: outcome.added_clips,
        updated_subtitles: outcome.updated_subtitles,
        updated_score_plan: outcome.updated_score_plan,
        updated_project_score: outcome.updated_project_score,
        message: outcome.message,
    })
}

#[tauri::command]
pub fn editor_open_platform_website(
    app: AppHandle,
    window: WebviewWindow,
) -> Result<(), String> {
    require_editor_window(&window)?;
    app.opener()
        .open_url(PLATFORM_WEBSITE_URL, None::<&str>)
        .map_err(|e| format!("无法打开浏览器访问官网: {e}"))
}

#[tauri::command]
pub fn editor_cloud_cancel_pull(
    window: WebviewWindow,
    cancel_state: State<'_, CloudPullCancelState>,
) -> Result<bool, String> {
    require_editor_window(&window)?;
    let guard = cancel_state
        .0
        .lock()
        .map_err(|_| "拉取状态锁异常，请重试".to_string())?;
    if let Some(flag) = guard.as_ref() {
        flag.store(true, std::sync::atomic::Ordering::Relaxed);
        Ok(true)
    } else {
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_editor_capability_and_origin_isolation() {
        for url in [
            "tauri://localhost/index.html?view=editor",
            "http://tauri.localhost/index.html?view=editor",
        ] {
            assert!(is_editor_origin(LOCAL_EDITOR_WINDOW, &url.parse().unwrap()));
        }
        for (win, url) in [
            ("main", "https://tapxflow.com/"),
            ("main", "tauri://localhost/index.html?view=editor"),
            (LOCAL_EDITOR_WINDOW, "https://tapxflow.com/"),
            (LOCAL_EDITOR_WINDOW, "https://tauri.localhost.attacker.example/"),
            ("proxy-settings", "tauri://localhost/index.html?view=editor"),
        ] {
            assert!(!is_editor_origin(win, &url.parse().unwrap()));
        }

        let cap: Value =
            serde_json::from_str(include_str!("../capabilities/local-editor.json")).unwrap();
        assert!(cap.get("remote").is_none());
        assert_eq!(cap["windows"], json!([LOCAL_EDITOR_WINDOW]));
    }

    #[test]
    fn bridge_auto_enable_defaults_on_and_respects_manual_opt_out() {
        assert!(is_bridge_auto_enable_allowed_with(None));
        let opted_in = crate::editor_core::server::AgentBridgePreference {
            schema_version: 1,
            enabled: true,
            account_uid: Some(4),
            site_origin: Some("https://tapxflow.com".into()),
            updated_at: "2026-12-27T00:00:00Z".into(),
        };
        assert!(is_bridge_auto_enable_allowed_with(Some(&opted_in)));
        let opted_out = crate::editor_core::server::AgentBridgePreference {
            schema_version: 1,
            enabled: false,
            account_uid: None,
            site_origin: None,
            updated_at: "2026-12-27T00:00:00Z".into(),
        };
        assert!(!is_bridge_auto_enable_allowed_with(Some(&opted_out)));
        assert!(!should_revoke_active_bridge(true, true));
        assert!(should_revoke_active_bridge(true, false));
        assert!(should_revoke_active_bridge(false, true));
    }
}
