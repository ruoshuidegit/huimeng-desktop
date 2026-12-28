use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use url::Url;
use uuid::Uuid;

use super::ffmpeg::{build_doctor_report, ensure_preview_assets, probe_media, resolve_ffmpeg_tools};
use super::live::{
    self, LiveAuditStatus, LiveFocusHint, LivePhase, LivePointer, LiveProgressUpdate,
    LiveVersionEntry,
};
use super::model::{
    default_archive_dir, default_project_path_for_video, editor_data_root,
    init_project_from_media_list, load_project, now_iso, save_project_atomic, EditorError,
    MediaAsset, ProjectFile,
};
use super::rpc::{
    collect_video_paths, execute_on_loaded_project, project_work_dir, should_skip_save,
};

pub const PROTOCOL_VERSION: u32 = 1;
pub const DESKTOP_CAPABILITIES: &[&str] = &[
    "cloud_pull",
    "smart_polish",
    "script_analyze",
    "post_finish_30fps",
    "audio_finish",
    "local_mrx_separate",
    "jianying_write_local",
    "rhythm_bpm",
    "qc_sync",
    "live_pointer",
    "review_notes",
    "atomic_project_guard",
    "overlay_edit",
];
const MAX_BACKGROUND_JOBS: usize = 64;

fn default_protocol_version() -> u32 {
    PROTOCOL_VERSION
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionInfo {
    pub pid: u32,
    pub port: u16,
    pub token: String,
    pub project_path: Option<String>,
    pub started_at: String,
    #[serde(default = "default_protocol_version")]
    pub protocol_version: u32,
    #[serde(default)]
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_uid: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub site_origin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_pointer_path: Option<String>,
    #[serde(default)]
    pub capabilities: Vec<String>,
}

/// `~/.huimeng/local-engine.json`：仅声明安装/桥接与能力元数据，严禁写入任何可执行文件路径。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalEngineManifest {
    pub schema_version: u32,
    pub engine_version: String,
    pub protocol_version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub site_origin: Option<String>,
    pub bridge_enabled: bool,
    pub capabilities: Vec<String>,
    pub updated_at: String,
}

#[derive(Debug, Clone, Default)]
struct BridgeMeta {
    session_id: String,
    account_uid: Option<i64>,
    site_origin: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackgroundJobRecord {
    pub job_id: String,
    pub method: String,
    pub status: String, // "running" | "succeeded" | "failed" | "conflict"
    pub base_revision: Option<u64>,
    pub result: Option<Value>,
    pub error: Option<Value>,
    pub started_at: String,
    pub updated_at: String,
}

pub type StateChangeCallback = Arc<dyn Fn(Option<&Path>, Option<&ProjectFile>) + Send + Sync>;
pub type LiveChangeCallback = Arc<dyn Fn(&LivePointer) + Send + Sync>;
pub type WakeEditorCallback = Arc<dyn Fn() + Send + Sync>;

pub struct EditorRuntimeState {
    pub project_path: Option<PathBuf>,
    pub project: Option<ProjectFile>,
}

const MAX_MEDIA_HANDLES: usize = 4096;

#[derive(Default)]
struct MediaHandleMap {
    by_path: HashMap<PathBuf, String>,
    by_handle: HashMap<String, PathBuf>,
}

pub struct LocalServerHandle {
    pub port: u16,
    pub media_token: String,
    rpc_enabled: Arc<AtomicBool>,
    active_token: Arc<RwLock<Option<String>>>,
    bridge_meta: Arc<RwLock<BridgeMeta>>,
    pub state: Arc<Mutex<EditorRuntimeState>>,
    media_handles: Arc<Mutex<MediaHandleMap>>,
    shutdown: Arc<AtomicBool>,
    on_change: StateChangeCallback,
    on_live_change: Mutex<Option<LiveChangeCallback>>,
    on_wake_editor: Mutex<Option<WakeEditorCallback>>,
    before_cache_cleanup: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    async_handle: Mutex<Option<tokio::runtime::Handle>>,
    write_session: Arc<AtomicBool>,
    jobs: Arc<Mutex<HashMap<String, BackgroundJobRecord>>>,
}

impl LocalServerHandle {
    pub fn register_media_path(&self, raw_path: &Path) -> Option<String> {
        let canonical = fs::canonicalize(dunce::simplified(raw_path)).ok()?;
        if !is_path_allowlisted(&canonical, self) {
            return None;
        }
        let mut guard = self.media_handles.lock().ok()?;
        if let Some(existing) = guard.by_path.get(&canonical) {
            return Some(existing.clone());
        }
        if guard.by_handle.len() >= MAX_MEDIA_HANDLES {
            guard.by_path.clear();
            guard.by_handle.clear();
        }
        let handle = Uuid::new_v4().simple().to_string();
        guard.by_path.insert(canonical.clone(), handle.clone());
        guard.by_handle.insert(handle.clone(), canonical);
        Some(handle)
    }

    pub fn resolve_media_handle(&self, handle: &str) -> Option<PathBuf> {
        if handle.len() != 32 || !handle.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let guard = self.media_handles.lock().ok()?;
        guard.by_handle.get(&handle.to_ascii_lowercase()).cloned()
    }

    pub fn collect_media_handles<I, P>(&self, paths: I) -> HashMap<String, String>
    where
        I: IntoIterator<Item = P>,
        P: Into<String>,
    {
        let mut out = HashMap::new();
        for p in paths {
            let raw = p.into();
            let trimmed = raw.trim();
            if trimmed.is_empty() || out.contains_key(trimmed) {
                continue;
            }
            if let Some(handle) = self.register_media_path(Path::new(trimmed)) {
                out.insert(raw, handle);
            }
        }
        out
    }

    pub fn media_url_for_path(&self, path: &Path) -> String {
        let file_name = path
            .file_name()
            .and_then(|s| s.to_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("media.bin");
        let mut url = Url::parse(&format!("http://127.0.0.1:{}/", self.port)).unwrap();
        if let Some(handle) = self.register_media_path(path) {
            if let Ok(mut segs) = url.path_segments_mut() {
                segs.push("media");
                segs.push("h");
                segs.push(&handle);
                segs.push(file_name);
            }
            url.query_pairs_mut()
                .append_pair("token", &self.media_token);
            return url.to_string();
        }
        if let Ok(mut segs) = url.path_segments_mut() {
            segs.push("media");
            segs.push(file_name);
        }
        url.query_pairs_mut()
            .append_pair("path", &dunce::simplified(path).display().to_string())
            .append_pair("token", &self.media_token);
        url.to_string()
    }

    pub fn set_async_handle(&self, handle: tokio::runtime::Handle) {
        if let Ok(mut guard) = self.async_handle.lock() {
            *guard = Some(handle);
        }
    }

    pub fn set_live_change(&self, cb: LiveChangeCallback) {
        if let Ok(mut guard) = self.on_live_change.lock() {
            *guard = Some(cb);
        }
    }

    pub fn set_wake_editor(&self, cb: WakeEditorCallback) {
        if let Ok(mut guard) = self.on_wake_editor.lock() {
            *guard = Some(cb);
        }
    }

    pub fn wake_editor_window(&self) {
        if let Ok(guard) = self.on_wake_editor.lock() {
            if let Some(cb) = guard.as_ref() {
                cb();
            }
        }
    }

    pub fn set_before_cache_cleanup(&self, cb: Arc<dyn Fn() + Send + Sync>) {
        if let Ok(mut guard) = self.before_cache_cleanup.lock() {
            *guard = Some(cb);
        }
    }

    fn notify_before_cache_cleanup(&self) {
        if let Ok(guard) = self.before_cache_cleanup.lock() {
            if let Some(cb) = guard.as_ref() {
                cb();
            }
        }
    }

    pub fn emit_live_pointer(&self, pointer: &LivePointer) {
        if let Ok(guard) = self.on_live_change.lock() {
            if let Some(cb) = guard.as_ref() {
                cb(pointer);
            }
        }
    }

    pub fn is_bridge_enabled(&self) -> bool {
        self.rpc_enabled.load(Ordering::Acquire)
            && self
                .active_token
                .read()
                .ok()
                .is_some_and(|g| g.as_deref().is_some_and(|t| !t.is_empty()))
    }

    pub fn active_token_string(&self) -> Option<String> {
        self.active_token.read().ok().and_then(|g| g.clone())
    }

    pub fn bridge_meta_snapshot(&self) -> (String, Option<i64>, Option<String>) {
        if let Ok(g) = self.bridge_meta.read() {
            (g.session_id.clone(), g.account_uid, g.site_origin.clone())
        } else {
            (String::new(), None, None)
        }
    }

    pub fn update_bridge_identity(&self, account_uid: Option<i64>, site_origin: Option<String>) {
        if let Ok(mut g) = self.bridge_meta.write() {
            g.account_uid = account_uid;
            g.site_origin = site_origin.clone();
        }
        if self.write_session.load(Ordering::Acquire) {
            let _ = write_local_engine_manifest(self.is_bridge_enabled(), site_origin.as_deref());
            self.sync_session_file_if_enabled();
        }
    }

    pub fn enable_bridge(
        &self,
        account_uid: Option<i64>,
        site_origin: Option<String>,
    ) -> Result<SessionInfo, EditorError> {
        let fresh_token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let session_id = format!("sess_{}", Uuid::new_v4().simple());
        {
            let mut tok = self
                .active_token
                .write()
                .map_err(|_| EditorError::io_error("桥接令牌锁异常"))?;
            *tok = Some(fresh_token.clone());
        }
        {
            let mut meta = self
                .bridge_meta
                .write()
                .map_err(|_| EditorError::io_error("桥接元数据锁异常"))?;
            meta.session_id = session_id.clone();
            meta.account_uid = account_uid;
            meta.site_origin = site_origin.clone();
        }
        self.rpc_enabled.store(true, Ordering::Release);
        self.write_session.store(true, Ordering::Release);
        let (proj_path, _) = self.snapshot();
        let info = build_session_info(
            self.port,
            &fresh_token,
            proj_path.as_deref(),
            &session_id,
            account_uid,
            site_origin.clone(),
        );
        write_session_file_info(&info)?;
        let _ = write_local_engine_manifest(true, site_origin.as_deref());
        Ok(info)
    }

    pub fn disable_bridge(&self) {
        self.rpc_enabled.store(false, Ordering::Release);
        if let Ok(mut tok) = self.active_token.write() {
            if let Some(ref mut s) = *tok {
                s.clear();
            }
            *tok = None;
        }
        let origin = if let Ok(mut meta) = self.bridge_meta.write() {
            let prev_origin = meta.site_origin.clone();
            meta.session_id.clear();
            meta.account_uid = None;
            prev_origin
        } else {
            None
        };
        if self.write_session.load(Ordering::Acquire) {
            cleanup_session_file_if_owner();
            let _ = write_local_engine_manifest(false, origin.as_deref());
        }
    }

    /// 进程退出时调用：吊销内存令牌并删除活会话文件，但保留 `local-engine.json` 中已持久化的 `bridge_enabled` 偏好，
    /// 使 CLI 在桌面端未运行时准确识别为 `DESKTOP_NOT_RUNNING` 而非误报 `BRIDGE_DISABLED`。
    pub fn shutdown_bridge(&self) {
        self.rpc_enabled.store(false, Ordering::Release);
        if let Ok(mut tok) = self.active_token.write() {
            if let Some(ref mut s) = *tok {
                s.clear();
            }
            *tok = None;
        }
        if let Ok(mut meta) = self.bridge_meta.write() {
            meta.session_id.clear();
            meta.account_uid = None;
        }
        if self.write_session.load(Ordering::Acquire) {
            cleanup_session_file_if_owner();
        }
    }

    #[cfg(test)]
    pub fn enable_bridge_for_test(
        &self,
        account_uid: Option<i64>,
        site_origin: Option<String>,
    ) -> String {
        let fresh_token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let session_id = format!("sess_{}", Uuid::new_v4().simple());
        {
            let mut tok = self.active_token.write().unwrap();
            *tok = Some(fresh_token.clone());
        }
        {
            let mut meta = self.bridge_meta.write().unwrap();
            meta.session_id = session_id;
            meta.account_uid = account_uid;
            meta.site_origin = site_origin;
        }
        // 测试不得污染或删除宿主真实 ~/.huimeng/ 会话与清单文件。
        self.write_session.store(false, Ordering::Release);
        self.rpc_enabled.store(true, Ordering::Release);
        fresh_token
    }

    fn sync_session_file_if_enabled(&self) {
        if !self.write_session.load(Ordering::Acquire) || !self.is_bridge_enabled() {
            return;
        }
        let Some(token) = self.active_token_string() else {
            return;
        };
        let (session_id, account_uid, site_origin) = self.bridge_meta_snapshot();
        let (proj_path, _) = self.snapshot();
        let info = build_session_info(
            self.port,
            &token,
            proj_path.as_deref(),
            &session_id,
            account_uid,
            site_origin,
        );
        let _ = write_session_file_info(&info);
    }

    pub fn set_active_project(&self, project_path: PathBuf, project: ProjectFile) {
        {
            let mut guard = self.state.lock().unwrap();
            guard.project_path = Some(project_path.clone());
            guard.project = Some(project.clone());
        }
        self.sync_session_file_if_enabled();
        (self.on_change)(Some(&project_path), Some(&project));
    }

    pub fn snapshot(&self) -> (Option<PathBuf>, Option<ProjectFile>) {
        let guard = self.state.lock().unwrap();
        (guard.project_path.clone(), guard.project.clone())
    }

    pub fn notify_change(&self) {
        let (path, proj) = self.snapshot();
        (self.on_change)(path.as_deref(), proj.as_ref());
    }

    pub fn clear_active_project(&self) {
        {
            let mut guard = self.state.lock().unwrap();
            guard.project_path = None;
            guard.project = None;
        }
        self.sync_session_file_if_enabled();
        (self.on_change)(None, None);
    }

    pub fn stop(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
        self.shutdown_bridge();
        let _ = TcpStream::connect_timeout(
            &SocketAddr::from(([127, 0, 0, 1], self.port)),
            Duration::from_millis(120),
        );
    }
}

impl Drop for LocalServerHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

pub fn local_engine_manifest_path() -> Option<PathBuf> {
    let home = dirs::home_dir()?;
    Some(home.join(".huimeng").join("local-engine.json"))
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentBridgePreference {
    pub schema_version: u32,
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_uid: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub site_origin: Option<String>,
    pub updated_at: String,
}

pub fn bridge_pref_path() -> Option<PathBuf> {
    Some(editor_data_root().ok()?.join("agent-bridge-pref.json"))
}

pub fn read_bridge_preference_from(path: &Path) -> Option<AgentBridgePreference> {
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

pub fn read_bridge_preference() -> Option<AgentBridgePreference> {
    let path = bridge_pref_path()?;
    read_bridge_preference_from(&path)
}

pub fn write_bridge_preference_to(
    path: &Path,
    enabled: bool,
    account_uid: Option<i64>,
    site_origin: Option<&str>,
) -> Result<(), EditorError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|err| EditorError::io_error(format!("创建本机联动配置目录失败: {err}")))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
    }
    let pref = AgentBridgePreference {
        schema_version: 1,
        enabled,
        account_uid: if enabled { account_uid } else { None },
        site_origin: if enabled {
            site_origin
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| s.trim_end_matches('/').to_string())
        } else {
            None
        },
        updated_at: now_iso(),
    };
    let tmp = path.with_extension(format!("json.{}.tmp", Uuid::new_v4().simple()));
    let text = serde_json::to_string_pretty(&pref)
        .map_err(|err| EditorError::io_error(format!("序列化本机联动配置失败: {err}")))?;
    fs::write(&tmp, text)
        .map_err(|err| EditorError::io_error(format!("写入本机联动配置失败: {err}")))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
    }
    fs::rename(&tmp, path).map_err(|err| {
        let _ = fs::remove_file(&tmp);
        EditorError::io_error(format!("更新本机联动配置失败: {err}"))
    })?;
    Ok(())
}

pub fn write_bridge_preference(
    enabled: bool,
    account_uid: Option<i64>,
    site_origin: Option<&str>,
) -> Result<(), EditorError> {
    let Some(path) = bridge_pref_path() else {
        return Ok(());
    };
    write_bridge_preference_to(&path, enabled, account_uid, site_origin)
}

fn paths_match(actual: &Path, expected_raw: &str) -> bool {
    let expected = Path::new(expected_raw);
    if dunce::simplified(actual) == dunce::simplified(expected) {
        return true;
    }
    let c_act = fs::canonicalize(actual).unwrap_or_else(|_| actual.to_path_buf());
    let c_exp = fs::canonicalize(expected).unwrap_or_else(|_| expected.to_path_buf());
    c_act == c_exp
}

/// 在持有 `server.state` 锁期间原子核验当前活动工程、路径、版本、云绑定与画幅尺寸。
fn validate_project_guard(
    project: &ProjectFile,
    project_path: &Path,
    params: &Value,
) -> Result<(), EditorError> {
    if let Some(exp_id) = params["expected_project_id"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if exp_id != project.project_id {
            return Err(EditorError::new(
                "ACTIVE_PROJECT_MISMATCH",
                409,
                "桌面端活动工程已切换，请重新核对工程后再操作",
            ));
        }
    }
    if let Some(exp_path) = params["expected_project_path"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if !paths_match(project_path, exp_path) {
            return Err(EditorError::new(
                "ACTIVE_PROJECT_MISMATCH",
                409,
                "桌面端活动工程路径已变化，请重新核对工程后再操作",
            ));
        }
    }
    if let Some(exp_rev) = params["expected_revision"].as_u64() {
        if exp_rev != project.revision {
            return Err(EditorError::revision_conflict(exp_rev, project.revision));
        }
    }
    if let Some(exp_binding) = params["expected_cloud_binding"].as_object() {
        let Some(actual) = project.cloud_binding.as_ref() else {
            return Err(EditorError::new(
                "ACTIVE_PROJECT_MISMATCH",
                409,
                "桌面端当前工程未绑定目标云项目，请重新核对工程后再操作",
            ));
        };
        if let Some(exp_cloud_pid) = exp_binding.get("project_id").and_then(Value::as_i64) {
            if actual.project_id != exp_cloud_pid {
                return Err(EditorError::new(
                    "ACTIVE_PROJECT_MISMATCH",
                    409,
                    "桌面端当前工程绑定的云项目不一致，请先切换回目标工程",
                ));
            }
        }
        if let Some(exp_eps) = exp_binding.get("episode_ids").and_then(Value::as_array) {
            let parsed: Vec<i64> = exp_eps.iter().filter_map(Value::as_i64).collect();
            if parsed.len() != exp_eps.len() || actual.episode_ids != parsed {
                return Err(EditorError::new(
                    "ACTIVE_PROJECT_MISMATCH",
                    409,
                    "桌面端当前工程绑定的分集已变化，请重新核对后再操作",
                ));
            }
        }
        if let Some(exp_fp) = exp_binding
            .get("delivery_fingerprint")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if actual.delivery_fingerprint.as_deref() != Some(exp_fp) {
                return Err(EditorError::new(
                    "CLOUD_SOURCE_DRIFTED",
                    409,
                    "桌面端当前工程的云端素材指纹已变化，请先同步或重新核对",
                ));
            }
        }
    }
    if let Some(exp_dim) = params["expected_dimensions"].as_object() {
        let exp_w = exp_dim.get("width").and_then(Value::as_u64);
        let exp_h = exp_dim.get("height").and_then(Value::as_u64);
        if exp_w != Some(u64::from(project.width)) || exp_h != Some(u64::from(project.height)) {
            return Err(EditorError::new(
                "PRODUCTION_SCOPE_MISMATCH",
                409,
                "桌面端工程画幅尺寸与核对计划不一致，请重新核对导出尺寸",
            ));
        }
    }
    Ok(())
}

pub fn write_local_engine_manifest(
    bridge_enabled: bool,
    site_origin: Option<&str>,
) -> Result<(), EditorError> {
    let Some(path) = local_engine_manifest_path() else {
        return Ok(());
    };
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|err| EditorError::io_error(format!("创建本地引擎登记目录失败: {err}")))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
    }
    let manifest = LocalEngineManifest {
        schema_version: 1,
        engine_version: env!("CARGO_PKG_VERSION").to_string(),
        protocol_version: PROTOCOL_VERSION,
        site_origin: site_origin
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.trim_end_matches('/').to_string()),
        bridge_enabled,
        capabilities: DESKTOP_CAPABILITIES.iter().map(|s| (*s).to_string()).collect(),
        updated_at: now_iso(),
    };
    let tmp = path.with_extension(format!("json.{}.tmp", Uuid::new_v4().simple()));
    let text = serde_json::to_string_pretty(&manifest)
        .map_err(|err| EditorError::io_error(format!("序列化本地引擎登记表失败: {err}")))?;
    fs::write(&tmp, text)
        .map_err(|err| EditorError::io_error(format!("写入本地引擎登记表失败: {err}")))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
    }
    fs::rename(&tmp, &path).map_err(|err| {
        let _ = fs::remove_file(&tmp);
        EditorError::io_error(format!("更新本地引擎登记表失败: {err}"))
    })?;
    Ok(())
}

pub fn session_file_path() -> Option<PathBuf> {
    let home = dirs::home_dir()?;
    Some(home.join(".huimeng").join("local-editor-session.json"))
}

fn build_session_info(
    port: u16,
    token: &str,
    project_path: Option<&Path>,
    session_id: &str,
    account_uid: Option<i64>,
    site_origin: Option<String>,
) -> SessionInfo {
    SessionInfo {
        pid: std::process::id(),
        port,
        token: token.to_string(),
        project_path: project_path.map(|p| dunce::simplified(p).display().to_string()),
        started_at: now_iso(),
        protocol_version: PROTOCOL_VERSION,
        session_id: session_id.to_string(),
        account_uid,
        site_origin,
        live_pointer_path: project_path.map(|p| {
            dunce::simplified(&live::live_pointer_path_for(p))
                .display()
                .to_string()
        }),
        capabilities: DESKTOP_CAPABILITIES.iter().map(|s| (*s).to_string()).collect(),
    }
}

fn write_session_file_info(payload: &SessionInfo) -> Result<(), EditorError> {
    let Some(path) = session_file_path() else {
        return Ok(());
    };
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|err| EditorError::io_error(format!("创建会话目录失败: {err}")))?;
    }
    let tmp = path.with_extension(format!("json.{}.tmp", Uuid::new_v4().simple()));
    let text = serde_json::to_string_pretty(payload)
        .map_err(|err| EditorError::io_error(format!("序列化会话文件失败: {err}")))?;
    fs::write(&tmp, text)
        .map_err(|err| EditorError::io_error(format!("写入会话文件失败: {err}")))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
    }
    fs::rename(&tmp, &path).map_err(|err| {
        let _ = fs::remove_file(&tmp);
        EditorError::io_error(format!("原子更新会话文件失败: {err}"))
    })?;
    Ok(())
}

pub fn cleanup_session_file_if_owner() {
    let Some(path) = session_file_path() else {
        return;
    };
    let Ok(raw) = fs::read_to_string(&path) else {
        return;
    };
    if let Ok(info) = serde_json::from_str::<SessionInfo>(&raw) {
        if info.pid == std::process::id() {
            let _ = fs::remove_file(path);
        }
    }
}

pub fn start_local_server(on_change: StateChangeCallback) -> Result<Arc<LocalServerHandle>, EditorError> {
    let commercial = cfg!(feature = "commercial-gui");
    start_local_server_with_options(on_change, !commercial, !commercial)
}

#[cfg(test)]
pub fn start_local_server_ephemeral(
    on_change: StateChangeCallback,
) -> Result<Arc<LocalServerHandle>, EditorError> {
    start_local_server_with_options(on_change, false, true)
}

fn start_local_server_with_options(
    on_change: StateChangeCallback,
    write_session: bool,
    rpc_enabled: bool,
) -> Result<Arc<LocalServerHandle>, EditorError> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .map_err(|err| EditorError::io_error(format!("绑定本地回环端口失败: {err}")))?;
    listener
        .set_nonblocking(true)
        .map_err(|err| EditorError::io_error(format!("配置监听套接字失败: {err}")))?;
    let port = listener
        .local_addr()
        .map_err(|err| EditorError::io_error(format!("获取监听端口失败: {err}")))?
        .port();
    let token = if rpc_enabled {
        Some(format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple()))
    } else {
        None
    };
    let session_id = if rpc_enabled {
        format!("sess_{}", Uuid::new_v4().simple())
    } else {
        String::new()
    };
    let media_token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    let state = Arc::new(Mutex::new(EditorRuntimeState {
        project_path: None,
        project: None,
    }));
    let shutdown = Arc::new(AtomicBool::new(false));
    if write_session {
        if let Some(ref tok) = token {
            let info = build_session_info(port, tok, None, &session_id, None, None);
            write_session_file_info(&info)?;
        }
    }

    let handle = Arc::new(LocalServerHandle {
        port,
        media_token,
        rpc_enabled: Arc::new(AtomicBool::new(rpc_enabled)),
        active_token: Arc::new(RwLock::new(token)),
        bridge_meta: Arc::new(RwLock::new(BridgeMeta {
            session_id,
            account_uid: None,
            site_origin: None,
        })),
        state: Arc::clone(&state),
        media_handles: Arc::new(Mutex::new(MediaHandleMap::default())),
        shutdown: Arc::clone(&shutdown),
        on_change,
        on_live_change: Mutex::new(None),
        on_wake_editor: Mutex::new(None),
        before_cache_cleanup: Mutex::new(None),
        async_handle: Mutex::new(None),
        write_session: Arc::new(AtomicBool::new(write_session)),
        jobs: Arc::new(Mutex::new(HashMap::new())),
    });

    let server_handle = Arc::clone(&handle);
    std::thread::Builder::new()
        .name("hm-local-editor-http".to_string())
        .spawn(move || {
            while !server_handle.shutdown.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _addr)) => {
                        let h = Arc::clone(&server_handle);
                        std::thread::spawn(move || {
                            let _ = handle_connection(stream, &h);
                        });
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(25));
                    }
                    Err(_) => {
                        std::thread::sleep(Duration::from_millis(50));
                    }
                }
            }
        })
        .map_err(|err| EditorError::io_error(format!("启动本地服务线程失败: {err}")))?;

    Ok(handle)
}

pub fn discover_live_session() -> Option<SessionInfo> {
    let path = session_file_path()?;
    let raw = fs::read_to_string(path).ok()?;
    let info: SessionInfo = serde_json::from_str(&raw).ok()?;
    let addr = SocketAddr::from(([127, 0, 0, 1], info.port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_millis(250)).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(400)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(400)));
    stream
        .write_all(
            format!(
                "GET /health HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n",
                info.port
            )
            .as_bytes(),
        )
        .ok()?;
    let mut resp = String::new();
    stream.read_to_string(&mut resp).ok()?;
    if resp.starts_with("HTTP/1.1 200") && resp.contains("\"ok\":true") {
        Some(info)
    } else {
        None
    }
}

pub fn call_live_rpc(
    session: &SessionInfo,
    method: &str,
    params: &Value,
) -> Result<Value, EditorError> {
    let addr = SocketAddr::from(([127, 0, 0, 1], session.port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2))
        .map_err(|e| EditorError::io_error(format!("连接运行中的本地桌面端失败: {e}")))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(600)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));

    let body = serde_json::to_string(&json!({
        "method": method,
        "params": params,
    }))
    .map_err(|e| EditorError::io_error(format!("序列化 RPC 请求失败: {e}")))?;

    let req = format!(
        "POST /api/rpc HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        session.port,
        session.token,
        body.len(),
        body
    );
    stream
        .write_all(req.as_bytes())
        .map_err(|e| EditorError::io_error(format!("发送 RPC 请求失败: {e}")))?;

    let mut raw = Vec::new();
    stream
        .read_to_end(&mut raw)
        .map_err(|e| EditorError::io_error(format!("读取 RPC 响应失败: {e}")))?;
    let text = String::from_utf8_lossy(&raw);
    let Some((_headers, resp_body)) = text.split_once("\r\n\r\n") else {
        return Err(EditorError::io_error("本地桌面端返回无效 HTTP 响应"));
    };
    let parsed: Value = serde_json::from_str(resp_body.trim())
        .map_err(|e| EditorError::io_error(format!("解析 RPC 响应 JSON 失败: {e}")))?;
    if let Some(err_obj) = parsed.get("error") {
        if err_obj.is_object() {
            return Err(EditorError::new(
                err_obj["code"].as_str().unwrap_or("RPC_ERROR"),
                err_obj["status"].as_u64().unwrap_or(500) as u16,
                err_obj["message"].as_str().unwrap_or("RPC 执行失败"),
            ));
        }
    }
    Ok(parsed)
}

fn ct_str_eq(a: &str, b: &str) -> bool {
    let (ab, bb) = (a.as_bytes(), b.as_bytes());
    if ab.len() != bb.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in ab.iter().zip(bb.iter()) {
        diff |= x ^ y;
    }
    std::hint::black_box(diff) == 0
}

fn is_allowed_host(host: &str, port: u16) -> bool {
    let lower = host.trim().to_ascii_lowercase();
    lower == format!("127.0.0.1:{port}") || lower == format!("localhost:{port}")
}

fn is_allowed_origin(origin: &str) -> bool {
    let clean = origin.trim().trim_end_matches('/').to_ascii_lowercase();
    if matches!(
        clean.as_str(),
        "tauri://localhost" | "http://tauri.localhost" | "https://tauri.localhost"
    ) {
        return true;
    }
    #[cfg(debug_assertions)]
    if matches!(
        clean.as_str(),
        "http://localhost:1420" | "http://127.0.0.1:1420"
    ) {
        return true;
    }
    false
}

fn format_cors_headers(cors_origin: Option<&str>) -> String {
    match cors_origin {
        Some(origin) => format!("Access-Control-Allow-Origin: {origin}\r\nVary: Origin\r\n"),
        None => String::new(),
    }
}

const MAX_HEADER_LINES: usize = 64;
const MAX_HEADER_LINE_BYTES: usize = 8 * 1024;
const MAX_TOTAL_HEADER_BYTES: usize = 16 * 1024;

fn read_bounded_line<R: BufRead>(reader: &mut R, limit: usize) -> std::io::Result<Result<String, ()>> {
    let mut buf = Vec::new();
    let n = reader.take((limit + 1) as u64).read_until(b'\n', &mut buf)?;
    if n > limit {
        return Ok(Err(()));
    }
    if n == 0 {
        return Ok(Ok(String::new()));
    }
    Ok(Ok(String::from_utf8_lossy(&buf).into_owned()))
}

fn graceful_close(stream: &mut TcpStream) {
    let _ = stream.flush();
    let _ = stream.shutdown(Shutdown::Write);
    let _ = stream.set_read_timeout(Some(Duration::from_millis(100)));
    let mut drain = [0u8; 4096];
    let mut drained = 0usize;
    // RFC 7230 §6.6 tear-down: half-close write and drain bounded unread bytes so
    // Windows Winsock does not emit WSAECONNRESET (10054) on closesocket().
    while drained < 64 * 1024 {
        match stream.read(&mut drain) {
            Ok(0) => break,
            Ok(n) => drained += n,
            Err(_) => break,
        }
    }
}

fn handle_connection(mut stream: TcpStream, server: &Arc<LocalServerHandle>) -> std::io::Result<()> {
    let res = handle_connection_inner(&mut stream, server);
    graceful_close(&mut stream);
    res
}

fn handle_connection_inner(stream: &mut TcpStream, server: &Arc<LocalServerHandle>) -> std::io::Result<()> {
    // Accepted sockets on macOS and Windows inherit non-blocking mode from a non-blocking TcpListener.
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));

    let mut reader = BufReader::new(stream.try_clone()?);
    let request_line = match read_bounded_line(&mut reader, MAX_HEADER_LINE_BYTES)? {
        Ok(line) => line,
        Err(()) => {
            return write_json_response(
                stream,
                431,
                &EditorError::new("HEADER_TOO_LARGE", 431, "请求头过大").to_json_value(),
                None,
            );
        }
    };
    if request_line.is_empty() {
        return Ok(());
    }
    let parts: Vec<&str> = request_line.trim_end().split_whitespace().collect();
    if parts.len() < 2 {
        return write_json_response(
            stream,
            400,
            &json!({"error":{"code":"BAD_REQUEST","status":400,"message":"Bad HTTP request"}}),
            None,
        );
    }
    let http_method = parts[0];
    let target = parts[1];

    let mut host_header: Option<String> = None;
    let mut origin_header: Option<String> = None;
    let mut auth_header: Option<String> = None;
    let mut range_header: Option<String> = None;
    let mut content_length: usize = 0;
    let mut header_count: usize = 0;
    let mut total_header_bytes: usize = request_line.len();

    loop {
        let line = match read_bounded_line(&mut reader, MAX_HEADER_LINE_BYTES)? {
            Ok(l) => l,
            Err(()) => {
                return write_json_response(
                    stream,
                    431,
                    &EditorError::new("HEADER_TOO_LARGE", 431, "请求头过大").to_json_value(),
                    None,
                );
            }
        };
        if line.is_empty() || line == "\r\n" || line == "\n" {
            break;
        }
        header_count += 1;
        total_header_bytes = total_header_bytes.saturating_add(line.len());
        if header_count > MAX_HEADER_LINES || total_header_bytes > MAX_TOTAL_HEADER_BYTES {
            return write_json_response(
                stream,
                431,
                &EditorError::new("HEADER_TOO_LARGE", 431, "请求头过大").to_json_value(),
                None,
            );
        }
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().to_string();
            match key.as_str() {
                "host" => host_header = Some(val),
                "origin" => origin_header = Some(val),
                "authorization" => auth_header = Some(val),
                "range" => range_header = Some(val),
                "content-length" => content_length = val.parse().unwrap_or(0),
                _ => {}
            }
        }
    }

    match host_header.as_deref() {
        Some(host) if is_allowed_host(host, server.port) => {}
        _ => {
            return write_json_response(
                stream,
                403,
                &EditorError::new("FORBIDDEN", 403, "非法的本地 Host 请求头").to_json_value(),
                None,
            );
        }
    }

    let cors_origin: Option<&str> = match origin_header.as_deref() {
        Some(origin) if is_allowed_origin(origin) => Some(origin),
        Some(_) => {
            return write_json_response(
                stream,
                403,
                &EditorError::new("FORBIDDEN", 403, "来源未获允许").to_json_value(),
                None,
            );
        }
        None => None,
    };

    if http_method == "OPTIONS" {
        let cors = format_cors_headers(cors_origin);
        let resp = format!(
            "HTTP/1.1 204 No Content\r\n{cors}Access-Control-Allow-Headers: Authorization, Content-Type, Range\r\nAccess-Control-Allow-Methods: GET, HEAD, POST, OPTIONS\r\nConnection: close\r\n\r\n"
        );
        return stream.write_all(resp.as_bytes());
    }

    let parsed_url = Url::parse(&format!("http://127.0.0.1{target}"))
        .unwrap_or_else(|_| Url::parse("http://127.0.0.1/").unwrap());
    let path = parsed_url.path();

    if path == "/health" {
        // 严格保持最小未鉴权探活字段，严禁暴露 account_uid / site_origin 或工程信息。
        return write_json_response(
            stream,
            200,
            &json!({
                "ok": true,
                "pid": std::process::id(),
                "port": server.port,
                "protocol_version": PROTOCOL_VERSION
            }),
            cors_origin,
        );
    }

    if path == "/media" || path.starts_with("/media/") {
        if http_method != "GET" && http_method != "HEAD" {
            return write_json_response(
                stream,
                405,
                &EditorError::new("METHOD_NOT_ALLOWED", 405, "媒体接口仅支持 GET 或 HEAD 请求")
                    .to_json_value(),
                cors_origin,
            );
        }
        let query_token = parsed_url
            .query_pairs()
            .find(|(k, _)| k == "token")
            .map(|(_, v)| v.to_string());
        let bearer = auth_header
            .as_deref()
            .and_then(|v| v.strip_prefix("Bearer "))
            .map(str::trim);
        let query_ok = query_token
            .as_deref()
            .is_some_and(|t| ct_str_eq(t, server.media_token.as_str()));
        let bearer_ok = bearer.is_some_and(|t| ct_str_eq(t, server.media_token.as_str()));
        if !query_ok && !bearer_ok {
            return write_json_response(
                stream,
                401,
                &EditorError::new("UNAUTHORIZED", 401, "未授权访问本地媒体").to_json_value(),
                cors_origin,
            );
        }
        let head_only = http_method == "HEAD";
        if let Some(rest) = path.strip_prefix("/media/h/") {
            let handle = rest.split('/').next().unwrap_or("");
            let Some(resolved) = server.resolve_media_handle(handle) else {
                return write_json_response(
                    stream,
                    404,
                    &EditorError::not_found("媒体句柄不存在或已失效").to_json_value(),
                    cors_origin,
                );
            };
            return serve_media_range(
                stream,
                &resolved,
                range_header.as_deref(),
                head_only,
                server,
                cors_origin,
            );
        }
        if cfg!(feature = "commercial-gui") {
            return write_json_response(
                stream,
                400,
                &EditorError::invalid_input("仅支持受控媒体句柄访问").to_json_value(),
                cors_origin,
            );
        }
        let media_raw = parsed_url
            .query_pairs()
            .find(|(k, _)| k == "path")
            .map(|(_, v)| v.to_string())
            .unwrap_or_default();
        return serve_media_range(
            stream,
            Path::new(&media_raw),
            range_header.as_deref(),
            head_only,
            server,
            cors_origin,
        );
    }

    if !server.rpc_enabled.load(Ordering::Acquire) {
        return write_json_response(
            stream,
            403,
            &EditorError::new("FORBIDDEN", 403, "当前商业桌面版未启用本机 Agent / CLI 联动").to_json_value(),
            cors_origin,
        );
    }

    // All /api/* endpoints strictly require RPC Bearer token (media_token is rejected).
    let expected_token = server.active_token_string();
    let authorized = match expected_token.as_deref() {
        Some(exp) if !exp.is_empty() => auth_header
            .as_deref()
            .and_then(|v| v.strip_prefix("Bearer "))
            .map(str::trim)
            .is_some_and(|t| ct_str_eq(t, exp)),
        _ => false,
    };
    if !authorized {
        return write_json_response(
            stream,
            401,
            &EditorError::new("UNAUTHORIZED", 401, "无效的本地会话令牌").to_json_value(),
            cors_origin,
        );
    }

    if path == "/api/live" && http_method == "GET" {
        let (proj_path, _) = server.snapshot();
        let ptr = proj_path.as_deref().and_then(live::read_live_pointer);
        return write_json_response(stream, 200, &json!({ "live_pointer": ptr }), cors_origin);
    }

    if path == "/api/state" && http_method == "GET" {
        let (proj_path, proj) = server.snapshot();
        let (_, account_uid, site_origin) = server.bridge_meta_snapshot();
        return write_json_response(
            stream,
            200,
            &json!({
                "protocol_version": PROTOCOL_VERSION,
                "account_uid": account_uid,
                "site_origin": site_origin,
                "project_path": proj_path.map(|p| p.display().to_string()),
                "project": proj
            }),
            cors_origin,
        );
    }

    if path == "/api/rpc" && http_method == "POST" {
        if content_length > 8 * 1024 * 1024 {
            return write_json_response(
                stream,
                413,
                &EditorError::invalid_input("请求体过大").to_json_value(),
                cors_origin,
            );
        }
        let mut body_buf = vec![0u8; content_length];
        reader.read_exact(&mut body_buf)?;
        let req_json: Value = match serde_json::from_slice(&body_buf) {
            Ok(v) => v,
            Err(err) => {
                return write_json_response(
                    stream,
                    400,
                    &EditorError::invalid_input(format!("请求 JSON 无效: {err}")).to_json_value(),
                    cors_origin,
                );
            }
        };
        let rpc_method = req_json["method"].as_str().unwrap_or("");
        let params = &req_json["params"];

        match dispatch_live_rpc(server, rpc_method, params) {
            Ok(val) => return write_json_response(stream, 200, &val, cors_origin),
            Err(err) => return write_json_response(stream, err.status, &err.to_json_value(), cors_origin),
        }
    }

    write_json_response(
        stream,
        404,
        &EditorError::not_found("未找到该本地接口").to_json_value(),
        cors_origin,
    )
}

fn dispatch_live_rpc(
    server: &Arc<LocalServerHandle>,
    method: &str,
    params: &Value,
) -> Result<Value, EditorError> {
    if method == "doctor" {
        let report = build_doctor_report(Some(server.port));
        let mut val = serde_json::to_value(report)
            .map_err(|e| EditorError::io_error(format!("序列化诊断信息失败: {e}")))?;
        let (_, account_uid, site_origin) = server.bridge_meta_snapshot();
        let (proj_path, proj) = server.snapshot();
        if let Some(obj) = val.as_object_mut() {
            obj.insert("protocol_version".into(), json!(PROTOCOL_VERSION));
            obj.insert("bridge_enabled".into(), json!(server.is_bridge_enabled()));
            obj.insert("account_uid".into(), json!(account_uid));
            obj.insert("site_origin".into(), json!(site_origin));
            obj.insert("capabilities".into(), json!(DESKTOP_CAPABILITIES));
            obj.insert(
                "active_project_path".into(),
                json!(proj_path.map(|p| dunce::simplified(&p).display().to_string())),
            );
            obj.insert(
                "active_cloud_binding".into(),
                proj.and_then(|p| p.cloud_binding)
                    .map(|b| serde_json::to_value(b).unwrap_or(Value::Null))
                    .unwrap_or(Value::Null),
            );
        }
        return Ok(val);
    }
    if method == "window.open" {
        server.wake_editor_window();
        return Ok(json!({ "opened": true }));
    }
    if method == "live.progress" {
        let (p, pr) = {
            let guard = server.state.lock().unwrap();
            let Some(p) = guard.project_path.clone() else {
                return Err(EditorError::not_found("当前未打开工程"));
            };
            let Some(pr) = guard.project.as_ref() else {
                return Err(EditorError::not_found("当前未加载有效工程"));
            };
            validate_project_guard(pr, &p, params)?;
            (p, pr.clone())
        };
        let phase = params["phase"]
            .as_str()
            .and_then(|s| serde_json::from_value::<LivePhase>(json!(s)).ok());
        let audit_status = params["audit_status"]
            .as_str()
            .and_then(|s| serde_json::from_value::<LiveAuditStatus>(json!(s)).ok());
        let focus_hint = if params["focus_hint"].is_object() {
            serde_json::from_value::<LiveFocusHint>(params["focus_hint"].clone()).ok()
        } else {
            None
        };
        let ptr = live::update_live_progress(
            &p,
            &pr.project_id,
            pr.revision,
            LiveProgressUpdate {
                phase,
                audit_status,
                job_id: params["job_id"].as_str(),
                label: params["label"].as_str(),
                stage: params["stage"].as_str(),
                progress_pct: params["progress_pct"].as_u64().map(|v| v.min(100) as u8),
                owner_pid: params["owner_pid"].as_u64().map(|v| v as u32),
                clear_job: params["clear_job"].as_bool().unwrap_or(false),
                focus_hint,
            },
        )?;
        server.emit_live_pointer(&ptr);
        return serde_json::to_value(ptr)
            .map_err(|e| EditorError::io_error(format!("序列化实时状态失败: {e}")));
    }
    if method == "live.publish" {
        let (p, pr) = {
            let guard = server.state.lock().unwrap();
            let Some(p) = guard.project_path.clone() else {
                return Err(EditorError::not_found("当前未打开工程"));
            };
            let Some(pr) = guard.project.as_ref() else {
                return Err(EditorError::not_found("当前未加载有效工程"));
            };
            validate_project_guard(pr, &p, params)?;
            (p, pr.clone())
        };
        let rev = params["revision"].as_u64().unwrap_or(pr.revision);
        let entry = LiveVersionEntry {
            version_id: params["version_id"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .unwrap_or_else(|| format!("rev_{rev}")),
            label: params["label"]
                .as_str()
                .filter(|s| !s.is_empty())
                .unwrap_or("最新版本")
                .to_string(),
            revision: rev,
            kind: params["kind"]
                .as_str()
                .filter(|s| !s.is_empty())
                .unwrap_or("applied_edit")
                .to_string(),
            created_at: now_iso(),
            preview_path: params["preview_path"].as_str().map(ToString::to_string),
        };
        let phase = params["phase"]
            .as_str()
            .and_then(|s| serde_json::from_value::<LivePhase>(json!(s)).ok())
            .unwrap_or(LivePhase::ReviewReady);
        let audit_status = params["audit_status"]
            .as_str()
            .and_then(|s| serde_json::from_value::<LiveAuditStatus>(json!(s)).ok())
            .unwrap_or(LiveAuditStatus::Auditing);
        let focus_hint = if params["focus_hint"].is_object() {
            serde_json::from_value::<LiveFocusHint>(params["focus_hint"].clone()).ok()
        } else {
            None
        };
        let ptr = live::publish_live_version(
            &p,
            &pr.project_id,
            entry,
            phase,
            audit_status,
            focus_hint,
            params["clear_job"].as_bool().unwrap_or(true),
        )?;
        server.emit_live_pointer(&ptr);
        return serde_json::to_value(ptr)
            .map_err(|e| EditorError::io_error(format!("序列化发布状态失败: {e}")));
    }
    if method == "job.status" {
        let job_id = params["job_id"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| EditorError::invalid_input("缺少必填参数: job_id"))?;
        let guard = server.jobs.lock().unwrap();
        let Some(rec) = guard.get(job_id) else {
            return Err(EditorError::not_found(format!("未找到后台作业: {job_id}")));
        };
        return serde_json::to_value(rec)
            .map_err(|e| EditorError::io_error(format!("序列化作业状态失败: {e}")));
    }
    if method == "job.start" {
        return start_background_job(server, params);
    }
    if method == "dub.status" {
        let report = super::dubbing::build_dub_status_report();
        return serde_json::to_value(report)
            .map_err(|e| EditorError::io_error(format!("序列化配音状态失败: {e}")));
    }
    if method == "score.status" {
        return serde_json::to_value(super::scoring::build_scoring_status_report())
            .map_err(|e| EditorError::io_error(format!("序列化配乐状态失败: {e}")));
    }
    if method == "score.config_save" {
        let report = super::scoring::update_scoring_config_from_json(params)?;
        return serde_json::to_value(report)
            .map_err(|e| EditorError::io_error(format!("序列化配乐配置失败: {e}")));
    }
    if method == "score.jobs" {
        return super::scoring::list_scoring_receipts();
    }
    if method == "score.profiles" {
        return Ok(super::scoring::list_scoring_profiles());
    }
    if method == "project.list" {
        let items = super::projects::list_projects();
        return serde_json::to_value(items)
            .map_err(|e| EditorError::io_error(format!("序列化工程列表失败: {e}")));
    }
    if method == "project.rename" {
        let proj_raw = params["project_path"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| EditorError::invalid_input("缺少 project_path"))?;
        let new_name = params["name"]
            .as_str()
            .or_else(|| params["new_name"].as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| EditorError::invalid_input("缺少新工程名称 name"))?;
        let target_path = PathBuf::from(proj_raw);
        let summary = super::projects::rename_project(&target_path, new_name)?;
        {
            let mut guard = server.state.lock().unwrap();
            let c_tgt = fs::canonicalize(&target_path).unwrap_or_else(|_| target_path.clone());
            let matches_active = guard
                .project_path
                .as_ref()
                .is_some_and(|p| fs::canonicalize(p).unwrap_or_else(|_| p.clone()) == c_tgt);
            if matches_active {
                if let Some(active_proj) = &mut guard.project {
                    active_proj.name = summary.name.clone();
                    active_proj.updated_at = summary.updated_at.clone();
                }
            }
        }
        server.notify_change();
        return serde_json::to_value(summary)
            .map_err(|e| EditorError::io_error(format!("序列化重命名结果失败: {e}")));
    }
    if method == "project.duplicate" {
        let proj_raw = params["project_path"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| EditorError::invalid_input("缺少 project_path"))?;
        let opt_name = params["name"]
            .as_str()
            .or_else(|| params["new_name"].as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let summary = super::projects::duplicate_project(&PathBuf::from(proj_raw), opt_name)?;
        server.notify_change();
        return serde_json::to_value(summary)
            .map_err(|e| EditorError::io_error(format!("序列化工程副本失败: {e}")));
    }
    if method == "project.delete" {
        let proj_raw = params["project_path"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| EditorError::invalid_input("缺少 project_path"))?;
        let target_path = PathBuf::from(proj_raw);
        let matches_active = {
            let guard = server.state.lock().unwrap();
            guard.project_path.as_ref().is_some_and(|active_path| {
                let c_act = fs::canonicalize(active_path).unwrap_or_else(|_| active_path.clone());
                let c_tgt = fs::canonicalize(&target_path).unwrap_or_else(|_| target_path.clone());
                c_act == c_tgt
            })
        };
        let purge_cloud = params["delete_cloud_cache"].as_bool().unwrap_or(false);
        if matches_active {
            server.notify_before_cache_cleanup();
        }
        let deleted = super::storage::delete_project_with_options(&target_path, purge_cloud)?;
        if matches_active {
            server.clear_active_project();
        } else {
            server.notify_change();
        }
        return serde_json::to_value(deleted)
            .map_err(|e| EditorError::io_error(format!("序列化删除结果失败: {e}")));
    }
    if method == "project.clear_cache" {
        let proj_raw = params["project_path"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| EditorError::invalid_input("缺少 project_path"))?;
        let target_path = PathBuf::from(proj_raw);
        let matches_active = {
            let guard = server.state.lock().unwrap();
            guard.project_path.as_ref().is_some_and(|active_path| {
                let c_act = fs::canonicalize(active_path).unwrap_or_else(|_| active_path.clone());
                let c_tgt = fs::canonicalize(&target_path).unwrap_or_else(|_| target_path.clone());
                c_act == c_tgt
            })
        };
        if matches_active {
            server.notify_before_cache_cleanup();
        }
        let outcome = super::storage::clear_project_cache(&target_path)?;
        server.notify_change();
        return serde_json::to_value(outcome)
            .map_err(|e| EditorError::io_error(format!("序列化清理缓存结果失败: {e}")));
    }
    if method == "storage.overview" {
        let overview = super::storage::inspect_storage_overview()?;
        return serde_json::to_value(overview)
            .map_err(|e| EditorError::io_error(format!("序列化存储概览失败: {e}")));
    }
    if method == "storage.cleanup" {
        let req: super::storage::StorageCleanupRequest = serde_json::from_value(params.clone())
            .map_err(|e| EditorError::invalid_input(format!("清理参数无效: {e}")))?;
        if req.clear_project_caches {
            server.notify_before_cache_cleanup();
        }
        let outcome = super::storage::cleanup_storage(&req)?;
        server.notify_change();
        return serde_json::to_value(outcome)
            .map_err(|e| EditorError::io_error(format!("序列化存储清理结果失败: {e}")));
    }
    if method == "project.close" {
        server.clear_active_project();
        return Ok(json!({ "closed": true }));
    }
    if method == "tool.list" {
        let tools = super::toolbox::list_mini_tools();
        return serde_json::to_value(tools)
            .map_err(|e| EditorError::io_error(format!("序列化小工具列表失败: {e}")));
    }
    if method == "tool.run" {
        let tool_id = params["tool_id"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| EditorError::invalid_input("缺少必填参数: tool_id"))?;
        let tool_params = if params["params"].is_object() {
            &params["params"]
        } else {
            params
        };
        return super::toolbox::run_mini_tool(tool_id, tool_params);
    }

    if method == "project.open" {
        let proj_raw = params["project_path"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| EditorError::invalid_input("缺少 project_path"))?;
        let target_path = PathBuf::from(proj_raw);
        let mut proj = load_project(&target_path)?;
        if let Ok(tools) = resolve_ffmpeg_tools() {
            if ensure_preview_assets(&tools, &mut proj, &project_work_dir(&target_path)) {
                let _ = save_project_atomic(&target_path, &proj);
            }
        }
        server.set_active_project(target_path.clone(), proj.clone());
        if params["focus"].as_bool().unwrap_or(true) {
            server.wake_editor_window();
        }
        return Ok(json!({
            "project_path": dunce::simplified(&target_path).display().to_string(),
            "project": proj
        }));
    }

    if method == "project.init" {
        let video_paths = collect_video_paths(params)?;
        let tools = resolve_ffmpeg_tools()?;
        let mut assets: Vec<MediaAsset> = Vec::with_capacity(video_paths.len());
        for vp in &video_paths {
            assets.push(probe_media(&tools, vp)?);
        }
        let target_path = if let Some(p) = params["project_path"].as_str().filter(|s| !s.trim().is_empty()) {
            PathBuf::from(p)
        } else {
            default_project_path_for_video(&video_paths[0])?
        };
        let name = params["name"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let mut proj = init_project_from_media_list(name, assets)?;
        let _ = ensure_preview_assets(&tools, &mut proj, &project_work_dir(&target_path));
        save_project_atomic(&target_path, &proj)?;
        server.set_active_project(target_path.clone(), proj.clone());
        if params["focus"].as_bool().unwrap_or(true) {
            server.wake_editor_window();
        }
        return Ok(json!({
            "project_path": dunce::simplified(&target_path).display().to_string(),
            "project": proj
        }));
    }

    let mut guard = server.state.lock().unwrap();
    let Some(proj_path) = guard.project_path.clone() else {
        return Err(EditorError::not_found(
            "桌面剪辑窗口当前未打开工程，请先打开视频或调用 hm_project_init",
        ));
    };
    let Some(mut project) = guard.project.clone() else {
        return Err(EditorError::not_found("当前未加载有效工程"));
    };
    validate_project_guard(&project, &proj_path, params)?;

    let result = execute_on_loaded_project(method, params, &mut project, &proj_path)?;
    if !should_skip_save(method, params) {
        save_project_atomic(&proj_path, &project)?;
        guard.project = Some(project.clone());
        drop(guard);
        (server.on_change)(Some(&proj_path), Some(&project));
    }
    Ok(result)
}

fn store_job_record(server: &LocalServerHandle, record: BackgroundJobRecord) {
    let mut guard = server.jobs.lock().unwrap();
    if guard.len() >= MAX_BACKGROUND_JOBS && !guard.contains_key(&record.job_id) {
        if let Some(oldest_key) = guard
            .iter()
            .filter(|(_, v)| v.status != "running")
            .min_by(|a, b| a.1.updated_at.cmp(&b.1.updated_at))
            .map(|(k, _)| k.clone())
        {
            guard.remove(&oldest_key);
        }
    }
    guard.insert(record.job_id.clone(), record);
}

fn finish_job_record(
    server: &LocalServerHandle,
    job_id: &str,
    status: &str,
    result: Option<Value>,
    error: Option<Value>,
) {
    let mut guard = server.jobs.lock().unwrap();
    if let Some(rec) = guard.get_mut(job_id) {
        rec.status = status.to_string();
        rec.result = result;
        rec.error = error;
        rec.updated_at = now_iso();
    }
}

fn start_background_job(
    server: &Arc<LocalServerHandle>,
    params: &Value,
) -> Result<Value, EditorError> {
    let job_method = params["method"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| EditorError::invalid_input("缺少必填参数: method"))?
        .to_string();
    let job_params = if params["params"].is_object() {
        params["params"].clone()
    } else {
        json!({})
    };

    match job_method.as_str() {
        "polish.analyze" | "script.analyze" => {
            super::entitlement::require_commercial_feature("ai_cloud_polish")?;
        }
        "render.post_finish" => {
            super::entitlement::require_commercial_feature("export_clean_mp4")?;
        }
        "export.jianying" => {
            super::entitlement::require_commercial_feature("export_jianying")?;
        }
        "cloud.pull" | "cloud.sync" | "render.mp4" | "score.separate_local" | "qc.check" | "sync.check" => {}
        other => {
            return Err(EditorError::invalid_input(format!(
                "不支持作为后台作业执行的方法: {other}"
            )));
        }
    }

    let job_id = format!("job_{}", Uuid::new_v4().simple());
    let now = now_iso();

    // 独立异步拉片作业无需先打开工程，通过注入的 Tokio Handle 执行。
    if job_method == "cloud.pull" {
        let rt = server
            .async_handle
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .ok_or_else(|| EditorError::io_error("当前运行时未绑定异步执行器，无法发起云端拉片"))?;
        let req_project_id = job_params["project_id"]
            .as_i64()
            .ok_or_else(|| EditorError::invalid_input("缺少必填整数参数: project_id"))?;
        let project_title = job_params["project_title"]
            .as_str()
            .unwrap_or("未命名短剧")
            .to_string();
        let episode_id = job_params["episode_id"].as_i64();
        let scope: super::cloud::ClipScope = job_params["clip_scope"]
            .as_str()
            .and_then(|s| serde_json::from_value(json!(s)).ok())
            .unwrap_or(super::cloud::ClipScope::PreferSelected);
        let focus = job_params["focus"].as_bool().unwrap_or(true);
        let fallback_fp = job_params["delivery_fingerprint"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        if focus {
            server.wake_editor_window();
        }
        store_job_record(
            server,
            BackgroundJobRecord {
                job_id: job_id.clone(),
                method: job_method.clone(),
                status: "running".into(),
                base_revision: None,
                result: None,
                error: None,
                started_at: now.clone(),
                updated_at: now,
            },
        );
        let srv = Arc::clone(server);
        let jid = job_id.clone();
        rt.spawn(async move {
            let episodes = match super::cloud::cloud_list_episodes(req_project_id, None).await {
                Ok(list) => match episode_id {
                    Some(eid) => list.into_iter().filter(|e| e.id == eid).collect::<Vec<_>>(),
                    None => list,
                },
                Err(err) => {
                    finish_job_record(&srv, &jid, "failed", None, Some(err.to_json_value()));
                    return;
                }
            };
            if episodes.is_empty() {
                finish_job_record(
                    &srv,
                    &jid,
                    "failed",
                    None,
                    Some(EditorError::not_found("未找到可拉取的分集").to_json_value()),
                );
                return;
            }
            let cancel_flag = Arc::new(AtomicBool::new(false));
            match super::cloud::cloud_pull_episodes(
                super::cloud::CloudPullRequest {
                    project_id: req_project_id,
                    project_title,
                    episodes,
                    scope,
                    mode: super::cloud::PullMode::PerEpisode,
                },
                None,
                cancel_flag,
                |_| {},
            )
            .await
            {
                Ok(mut outcome) => {
                    let path = PathBuf::from(&outcome.opened_project_path);
                    if let (Some(fp), Some(ref mut binding)) =
                        (fallback_fp, outcome.opened_project.cloud_binding.as_mut())
                    {
                        if binding.delivery_fingerprint.is_none() {
                            binding.delivery_fingerprint = Some(fp);
                            let _ = save_project_atomic(&path, &outcome.opened_project);
                        }
                    }
                    srv.set_active_project(path.clone(), outcome.opened_project.clone());
                    if let Ok(ptr) = live::publish_live_version(
                        &path,
                        &outcome.opened_project.project_id,
                        LiveVersionEntry {
                            version_id: format!("rev_{}", outcome.opened_project.revision),
                            label: "云端拉片初版".into(),
                            revision: outcome.opened_project.revision,
                            kind: "cloud_pull".into(),
                            created_at: now_iso(),
                            preview_path: None,
                        },
                        LivePhase::ReviewReady,
                        LiveAuditStatus::Auditing,
                        None,
                        true,
                    ) {
                        srv.emit_live_pointer(&ptr);
                    }
                    finish_job_record(
                        &srv,
                        &jid,
                        "succeeded",
                        Some(json!({
                            "project_path": outcome.opened_project_path,
                            "project_id": outcome.opened_project.project_id,
                            "revision": outcome.opened_project.revision,
                            "total_clips": outcome.total_clips,
                            "total_skipped_clips": outcome.total_skipped_clips,
                            "cloud_binding": outcome.opened_project.cloud_binding,
                            "script_context_applied": outcome.opened_project.script_context.as_ref().is_some_and(|c| c.is_codex()),
                            "script_context_source": outcome.opened_project.script_context.as_ref().map(|c| c.analysis_source.clone()),
                        })),
                        None,
                    );
                }
                Err(err) => {
                    finish_job_record(&srv, &jid, "failed", None, Some(err.to_json_value()));
                }
            }
        });
        return Ok(json!({ "job_id": job_id, "status": "running", "base_revision": Value::Null }));
    }

    if job_method == "cloud.sync" {
        let rt = server
            .async_handle
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .ok_or_else(|| EditorError::io_error("当前运行时未绑定异步执行器，无法发起云端同步"))?;
        let (base_path, base_revision, proj_id) = {
            let guard = server.state.lock().unwrap();
            let Some(p) = guard.project_path.clone() else {
                return Err(EditorError::not_found("当前未打开工程"));
            };
            let Some(pr) = guard.project.as_ref() else {
                return Err(EditorError::not_found("当前未加载有效工程"));
            };
            validate_project_guard(pr, &p, &job_params)?;
            (p, pr.revision, pr.project_id.clone())
        };
        let episode_id = job_params["episode_id"].as_i64();
        let refresh_score_plan = job_params["refresh_score_plan"].as_bool().unwrap_or(true);
        let refresh_subtitles = job_params["refresh_subtitles"].as_bool().unwrap_or(false);
        store_job_record(
            server,
            BackgroundJobRecord {
                job_id: job_id.clone(),
                method: job_method.clone(),
                status: "running".into(),
                base_revision: Some(base_revision),
                result: None,
                error: None,
                started_at: now.clone(),
                updated_at: now,
            },
        );
        if let Ok(ptr) = live::update_live_progress(
            &base_path,
            &proj_id,
            base_revision,
            LiveProgressUpdate {
                phase: Some(LivePhase::Preparing),
                audit_status: Some(LiveAuditStatus::Auditing),
                job_id: Some(&job_id),
                label: Some("cloud.sync"),
                stage: Some("running"),
                progress_pct: Some(5),
                owner_pid: Some(std::process::id()),
                clear_job: false,
                focus_hint: None,
            },
        ) {
            server.emit_live_pointer(&ptr);
        }
        let srv = Arc::clone(server);
        let jid = job_id.clone();
        let expected_proj_id = proj_id.clone();
        rt.spawn(async move {
            match super::cloud::cloud_sync_project_episodes_staged(
                &base_path,
                episode_id,
                refresh_score_plan,
                refresh_subtitles,
                None,
            )
            .await
            {
                Ok(outcome) => {
                    let mut guard = srv.state.lock().unwrap();
                    let same_proj = guard.project_path.as_deref() == Some(base_path.as_path());
                    let same_id = guard
                        .project
                        .as_ref()
                        .is_some_and(|p| p.project_id == expected_proj_id);
                    let cur_rev = guard.project.as_ref().map(|p| p.revision).unwrap_or(0);
                    if !same_proj || !same_id {
                        drop(guard);
                        let err = EditorError::new(
                            "ACTIVE_PROJECT_MISMATCH",
                            409,
                            "同步期间桌面端活动工程已切换，已取消回写",
                        );
                        if let Ok(Some(ptr)) = live::clear_stale_job(&base_path) {
                            srv.emit_live_pointer(&ptr);
                        }
                        finish_job_record(&srv, &jid, "conflict", None, Some(err.to_json_value()));
                        return;
                    }
                    if cur_rev != base_revision {
                        drop(guard);
                        let err = EditorError::revision_conflict(base_revision, cur_rev);
                        if let Ok(Some(ptr)) = live::clear_stale_job(&base_path) {
                            srv.emit_live_pointer(&ptr);
                        }
                        finish_job_record(&srv, &jid, "conflict", None, Some(err.to_json_value()));
                        return;
                    }
                    if let Err(err) = save_project_atomic(&base_path, &outcome.project) {
                        drop(guard);
                        if let Ok(Some(ptr)) = live::clear_stale_job(&base_path) {
                            srv.emit_live_pointer(&ptr);
                        }
                        finish_job_record(&srv, &jid, "failed", None, Some(err.to_json_value()));
                        return;
                    }
                    guard.project = Some(outcome.project.clone());
                    drop(guard);
                    (srv.on_change)(Some(&base_path), Some(&outcome.project));
                    if let Ok(ptr) = live::publish_live_version(
                        &base_path,
                        &outcome.project.project_id,
                        LiveVersionEntry {
                            version_id: format!("rev_{}", outcome.project.revision),
                            label: "云端同步更新".into(),
                            revision: outcome.project.revision,
                            kind: "cloud_sync".into(),
                            created_at: now_iso(),
                            preview_path: None,
                        },
                        LivePhase::ReviewReady,
                        LiveAuditStatus::Passed,
                        None,
                        true,
                    ) {
                        srv.emit_live_pointer(&ptr);
                    }
                    finish_job_record(
                        &srv,
                        &jid,
                        "succeeded",
                        Some(json!({
                            "added_clips": outcome.added_clips,
                            "updated_subtitles": outcome.updated_subtitles,
                            "updated_score_plan": outcome.updated_score_plan,
                            "updated_project_score": outcome.updated_project_score,
                            "revision": outcome.project.revision,
                        })),
                        None,
                    );
                }
                Err(err) => {
                    if let Ok(Some(ptr)) = live::clear_stale_job(&base_path) {
                        srv.emit_live_pointer(&ptr);
                    }
                    finish_job_record(&srv, &jid, "failed", None, Some(err.to_json_value()));
                }
            }
        });
        return Ok(json!({
            "job_id": job_id,
            "status": "running",
            "base_revision": base_revision
        }));
    }

    // 瞬时持锁原子核验并拍摄只读快照，随后立刻放锁，绝不在后台计算/网络期间阻塞人类审片或批注写入。
    let (base_path, mut snapshot_proj) = {
        let guard = server.state.lock().unwrap();
        let Some(p) = guard.project_path.clone() else {
            return Err(EditorError::not_found("当前未打开工程"));
        };
        let Some(pr) = guard.project.as_ref() else {
            return Err(EditorError::not_found("当前未加载有效工程"));
        };
        validate_project_guard(pr, &p, &job_params)?;
        (p, pr.clone())
    };
    let base_revision = snapshot_proj.revision;

    store_job_record(
        server,
        BackgroundJobRecord {
            job_id: job_id.clone(),
            method: job_method.clone(),
            status: "running".into(),
            base_revision: Some(base_revision),
            result: None,
            error: None,
            started_at: now.clone(),
            updated_at: now,
        },
    );
    if let Ok(ptr) = live::update_live_progress(
        &base_path,
        &snapshot_proj.project_id,
        base_revision,
        LiveProgressUpdate {
            phase: Some(LivePhase::Preparing),
            audit_status: Some(LiveAuditStatus::Auditing),
            job_id: Some(&job_id),
            label: Some(job_method.as_str()),
            stage: Some("running"),
            progress_pct: Some(5),
            owner_pid: Some(std::process::id()),
            clear_job: false,
            focus_hint: None,
        },
    ) {
        server.emit_live_pointer(&ptr);
    }

    let srv = Arc::clone(server);
    let jid = job_id.clone();
    std::thread::Builder::new()
        .name(format!("hm-job-{}", &jid[..jid.len().min(12)]))
        .spawn(move || {
            let outcome: Result<Value, EditorError> = match job_method.as_str() {
                "polish.analyze" => {
                    let strategy: super::speed_policy::SpeedStrategy =
                        serde_json::from_value(job_params["strategy"].clone()).unwrap_or_default();
                    super::smart_polish::generate_active(
                        &srv,
                        &snapshot_proj.project_id,
                        base_revision,
                        &strategy,
                    )
                    .map(|(_, proj, data)| {
                        if let Ok(ptr) = live::publish_live_version(
                            &base_path,
                            &proj.project_id,
                            LiveVersionEntry {
                                version_id: format!("rev_{}", proj.revision),
                                label: "精剪草案".into(),
                                revision: proj.revision,
                                kind: "draft_snapshot".into(),
                                created_at: now_iso(),
                                preview_path: None,
                            },
                            LivePhase::ReviewReady,
                            LiveAuditStatus::Auditing,
                            None,
                            true,
                        ) {
                            srv.emit_live_pointer(&ptr);
                        }
                        data
                    })
                }
                "script.analyze" => {
                    let text = job_params["script_text"].as_str().unwrap_or("");
                    let name = job_params["source_name"].as_str().unwrap_or("script.txt");
                    let should_apply = job_params["apply"].as_bool().unwrap_or(false);
                    let pack_code = job_params["pack_code"]
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string);
                    let expected_proj_id = snapshot_proj.project_id.clone();
                    let project_style = job_params.get("project_style").filter(|v| !v.is_null());
                    let force = job_params["force"].as_bool().unwrap_or(false);
                    super::script_analysis::analyze_active(
                        &srv,
                        &snapshot_proj.project_id,
                        base_revision,
                        name,
                        text,
                        project_style,
                        force,
                    )
                    .and_then(|ctx| {
                        let ctx_val = serde_json::to_value(&ctx)
                            .map_err(|e| EditorError::io_error(format!("序列化剧本定调失败: {e}")))?;
                        let mut applied_rev: Option<u64> = None;
                        if should_apply {
                            let mut guard = srv.state.lock().unwrap();
                            let same_proj = guard.project_path.as_deref() == Some(base_path.as_path());
                            let same_id = guard
                                .project
                                .as_ref()
                                .is_some_and(|p| p.project_id == expected_proj_id);
                            let cur_rev = guard.project.as_ref().map(|p| p.revision).unwrap_or(0);
                            if !same_proj || !same_id {
                                return Err(EditorError::new(
                                    "ACTIVE_PROJECT_MISMATCH",
                                    409,
                                    "剧本定调期间桌面端活动工程已切换，已取消写入",
                                ));
                            }
                            if cur_rev != base_revision {
                                return Err(EditorError::revision_conflict(base_revision, cur_rev));
                            }
                            let mut next_proj = guard
                                .project
                                .clone()
                                .ok_or_else(|| EditorError::not_found("当前未加载有效工程"))?;
                            let effective_pack = pack_code
                                .clone()
                                .unwrap_or_else(|| ctx.recommended_pack.clone());
                            super::script_context::apply(
                                &mut next_proj,
                                ctx,
                                Some(effective_pack.as_str()),
                            )?;
                            save_project_atomic(&base_path, &next_proj)?;
                            applied_rev = Some(next_proj.revision);
                            guard.project = Some(next_proj.clone());
                            drop(guard);
                            (srv.on_change)(Some(&base_path), Some(&next_proj));
                        }
                        if let Ok(ptr) = live::update_live_progress(
                            &base_path,
                            &snapshot_proj.project_id,
                            applied_rev.unwrap_or(base_revision),
                            LiveProgressUpdate {
                                phase: Some(LivePhase::ReviewReady),
                                audit_status: Some(LiveAuditStatus::Passed),
                                job_id: Some(&jid),
                                label: Some("剧本定调完成"),
                                stage: Some("done"),
                                progress_pct: Some(100),
                                owner_pid: Some(std::process::id()),
                                clear_job: true,
                                focus_hint: None,
                            },
                        ) {
                            srv.emit_live_pointer(&ptr);
                        }
                        if should_apply {
                            Ok(json!({
                                "applied": true,
                                "revision": applied_rev.unwrap_or(base_revision),
                                "context": ctx_val,
                            }))
                        } else {
                            Ok(ctx_val)
                        }
                    })
                }
                "qc.check" | "sync.check" => {
                    let video_raw = job_params["video_path"].as_str().unwrap_or("");
                    if video_raw.trim().is_empty() {
                        Err(EditorError::invalid_input("缺少必填参数: video_path"))
                    } else {
                        let apply = job_params["apply"].as_bool().unwrap_or(false);
                        let srv_check = Arc::clone(&srv);
                        let check_path = base_path.clone();
                        let check_id = snapshot_proj.project_id.clone();
                        super::av_sync::run(
                            Some(&snapshot_proj),
                            Some(&base_path),
                            Path::new(video_raw),
                            None,
                            apply,
                            move || {
                                let guard = srv_check.state.lock().unwrap();
                                let same_proj = guard.project_path.as_deref() == Some(check_path.as_path());
                                let same_id = guard
                                    .project
                                    .as_ref()
                                    .is_some_and(|p| p.project_id == check_id);
                                if !same_proj || !same_id {
                                    return Err(EditorError::new(
                                        "ACTIVE_PROJECT_MISMATCH",
                                        409,
                                        "质检期间桌面端活动工程已切换，已取消回写",
                                    ));
                                }
                                let cur_rev = guard.project.as_ref().map(|p| p.revision).unwrap_or(0);
                                if cur_rev != base_revision {
                                    return Err(EditorError::revision_conflict(base_revision, cur_rev));
                                }
                                Ok(())
                            },
                        )
                        .and_then(|rep| {
                            let val = serde_json::to_value(&rep)
                                .map_err(|e| EditorError::io_error(format!("序列化质检结果失败: {e}")))?;
                            let qc_passed = matches!(
                                rep.status,
                                super::av_sync::SyncStatus::Aligned
                                    | super::av_sync::SyncStatus::Corrected
                            );
                            let (still_active, updated_proj) = {
                                let mut guard = srv.state.lock().unwrap();
                                let same = guard.project_path.as_deref() == Some(base_path.as_path())
                                    && guard
                                        .project
                                        .as_ref()
                                        .is_some_and(|p| p.project_id == snapshot_proj.project_id);
                                let mut saved = None;
                                if same {
                                    if let Some(ref mut proj) = guard.project {
                                        if let Some(ref mut last) = proj.last_render {
                                            let matches_out = super::render::canonical_path_key(
                                                Path::new(video_raw),
                                            ) == super::render::canonical_path_key(Path::new(
                                                &last.output_path,
                                            ));
                                            if matches_out {
                                                last.audit_passed = qc_passed;
                                                if save_project_atomic(&base_path, proj).is_ok() {
                                                    saved = Some(proj.clone());
                                                }
                                            }
                                        }
                                    }
                                }
                                (same, saved)
                            };
                            if let Some(ref updated) = updated_proj {
                                (srv.on_change)(Some(&base_path), Some(updated));
                            }
                            if still_active {
                                if let Ok(ptr) = live::update_live_progress(
                                    &base_path,
                                    &snapshot_proj.project_id,
                                    base_revision,
                                    LiveProgressUpdate {
                                        phase: Some(LivePhase::Finalized),
                                        audit_status: Some(if qc_passed {
                                            LiveAuditStatus::Passed
                                        } else {
                                            LiveAuditStatus::IssuesFound
                                        }),
                                        job_id: Some(&jid),
                                        label: Some("质检完成"),
                                        stage: Some("done"),
                                        progress_pct: Some(100),
                                        owner_pid: Some(std::process::id()),
                                        clear_job: true,
                                        focus_hint: None,
                                    },
                                ) {
                                    srv.emit_live_pointer(&ptr);
                                }
                            }
                            Ok(val)
                        })
                    }
                }
                "render.mp4" | "render.post_finish" | "export.jianying" | "score.separate_local" => {
                    let expected_proj_id = snapshot_proj.project_id.clone();
                    match execute_on_loaded_project(&job_method, &job_params, &mut snapshot_proj, &base_path) {
                        Ok(data) => {
                            // 仅在活动工程与 revision 均未被并发修改时提交回写；冲突返回结构化错误，不覆盖人类手改。
                            let mut guard = srv.state.lock().unwrap();
                            let same_proj = guard.project_path.as_deref() == Some(base_path.as_path());
                            let same_id = guard
                                .project
                                .as_ref()
                                .is_some_and(|p| p.project_id == expected_proj_id);
                            let cur_rev = guard.project.as_ref().map(|p| p.revision).unwrap_or(0);
                            if !same_proj || !same_id {
                                drop(guard);
                                let err = EditorError::new(
                                    "ACTIVE_PROJECT_MISMATCH",
                                    409,
                                    "作业执行期间桌面端活动工程已切换，已取消回写",
                                );
                                finish_job_record(&srv, &jid, "conflict", None, Some(err.to_json_value()));
                                let _ = live::clear_stale_job(&base_path);
                                return;
                            }
                            if cur_rev != base_revision {
                                drop(guard);
                                let err = EditorError::revision_conflict(base_revision, cur_rev);
                                finish_job_record(&srv, &jid, "conflict", None, Some(err.to_json_value()));
                                let _ = live::clear_stale_job(&base_path);
                                return;
                            }
                            if !should_skip_save(&job_method, &job_params) {
                                if let Err(err) = save_project_atomic(&base_path, &snapshot_proj) {
                                    drop(guard);
                                    finish_job_record(&srv, &jid, "failed", None, Some(err.to_json_value()));
                                    return;
                                }
                                guard.project = Some(snapshot_proj.clone());
                                drop(guard);
                                (srv.on_change)(Some(&base_path), Some(&snapshot_proj));
                            } else {
                                drop(guard);
                            }
                            let out_preview = data["output_path"].as_str().map(ToString::to_string);
                            if let Ok(ptr) = live::publish_live_version(
                                &base_path,
                                &snapshot_proj.project_id,
                                LiveVersionEntry {
                                    version_id: format!("rev_{}", snapshot_proj.revision),
                                    label: if job_method == "render.post_finish" {
                                        "30fps 精修成片".into()
                                    } else {
                                        "最新导出".into()
                                    },
                                    revision: snapshot_proj.revision,
                                    kind: job_method.clone(),
                                    created_at: now_iso(),
                                    preview_path: out_preview,
                                },
                                LivePhase::Finalized,
                                LiveAuditStatus::Passed,
                                None,
                                true,
                            ) {
                                srv.emit_live_pointer(&ptr);
                            }
                            Ok(data)
                        }
                        Err(e) => Err(e),
                    }
                }
                _ => Err(EditorError::invalid_input(format!("未实现的后台作业: {job_method}"))),
            };

            match outcome {
                Ok(val) => {
                    finish_job_record(&srv, &jid, "succeeded", Some(val), None);
                }
                Err(err) => {
                    let st = if matches!(
                        err.code.as_str(),
                        "REVISION_CONFLICT" | "PROJECT_CHANGED" | "ACTIVE_PROJECT_MISMATCH"
                    ) {
                        "conflict"
                    } else {
                        "failed"
                    };
                    if let Ok(ptr) = live::clear_stale_job(&base_path) {
                        if let Some(p) = ptr {
                            srv.emit_live_pointer(&p);
                        }
                    }
                    finish_job_record(&srv, &jid, st, None, Some(err.to_json_value()));
                }
            }
        })
        .map_err(|e| EditorError::io_error(format!("启动后台作业线程失败: {e}")))?;

    Ok(json!({
        "job_id": job_id,
        "status": "running",
        "base_revision": base_revision
    }))
}

fn is_path_allowlisted(canonical: &Path, server: &LocalServerHandle) -> bool {
    if let Ok(root) = editor_data_root() {
        if let Ok(canon_root) = fs::canonicalize(&root) {
            if canonical.starts_with(&canon_root) {
                return true;
            }
        }
    }
    if let Some(archive) = default_archive_dir() {
        if let Ok(canon_archive) = fs::canonicalize(&archive) {
            if canonical.starts_with(&canon_archive) {
                return true;
            }
        }
    }
    let (proj_path, proj) = server.snapshot();
    if let Some(p) = proj_path {
        if let Some(parent) = p.parent() {
            if let Ok(canon_parent) = fs::canonicalize(parent) {
                if canonical.starts_with(&canon_parent) {
                    return true;
                }
            }
            let work = project_work_dir(&p);
            if let Ok(canon_work) = fs::canonicalize(work) {
                if canonical.starts_with(&canon_work) {
                    return true;
                }
            }
        }
    }
    if let Some(project) = proj {
        for media in &project.source_media {
            if let Ok(canon_media) = fs::canonicalize(&media.path) {
                if canonical == canon_media {
                    return true;
                }
            }
            if let Some(prev) = &media.preview {
                for p in [&prev.poster_path, &prev.filmstrip_path].into_iter().flatten() {
                    if let Ok(canon_p) = fs::canonicalize(p) {
                        if canonical == canon_p {
                            return true;
                        }
                    }
                }
            }
        }
        for sheet in &project.last_contact_sheets {
            if let Ok(canon_sheet) = fs::canonicalize(&sheet.sheet_path) {
                if canonical == canon_sheet {
                    return true;
                }
            }
        }
        if let Some(r) = &project.last_render {
            if let Ok(canon_out) = fs::canonicalize(&r.output_path) {
                if canonical == canon_out {
                    return true;
                }
            }
        }
        for ac in &project.audio_clips {
            if let Ok(canon_audio) = fs::canonicalize(&ac.path) {
                if canonical == canon_audio {
                    return true;
                }
            }
        }
    }
    false
}

fn mime_for_path(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("mp4" | "m4v") => "video/mp4",
        Some("mov") => "video/quicktime",
        Some("webm") => "video/webm",
        Some("mkv") => "video/x-matroska",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("mp3") => "audio/mpeg",
        Some("wav") => "audio/wav",
        Some("m4a" | "aac") => "audio/mp4",
        Some("ogg") => "audio/ogg",
        _ => "application/octet-stream",
    }
}

pub fn parse_byte_range(header: &str, total: u64) -> Option<(u64, u64)> {
    if total == 0 {
        return None;
    }
    let spec = header.trim().strip_prefix("bytes=")?;
    let first = spec.split(',').next()?.trim();
    let (start_s, end_s) = first.split_once('-')?;
    if start_s.is_empty() {
        let suffix: u64 = end_s.parse().ok()?;
        if suffix == 0 {
            return None;
        }
        let start = total.saturating_sub(suffix);
        return Some((start, total - 1));
    }
    let start: u64 = start_s.parse().ok()?;
    if start >= total {
        return None;
    }
    let end = if end_s.is_empty() {
        total - 1
    } else {
        end_s.parse::<u64>().ok()?.min(total - 1)
    };
    if end < start {
        None
    } else {
        Some((start, end))
    }
}

fn serve_media_range(
    stream: &mut TcpStream,
    raw_path: &Path,
    range_header: Option<&str>,
    head_only: bool,
    server: &LocalServerHandle,
    cors_origin: Option<&str>,
) -> std::io::Result<()> {
    let cors = format_cors_headers(cors_origin);
    let Ok(canonical) = fs::canonicalize(dunce::simplified(raw_path)) else {
        return write_json_response(
            stream,
            404,
            &EditorError::not_found("媒体文件不存在").to_json_value(),
            cors_origin,
        );
    };
    if !is_path_allowlisted(&canonical, server) {
        return write_json_response(
            stream,
            403,
            &EditorError::new("FORBIDDEN", 403, "路径不在当前本地工程白名单内").to_json_value(),
            cors_origin,
        );
    }
    let Ok(mut file) = File::open(&canonical) else {
        return write_json_response(
            stream,
            404,
            &EditorError::not_found("无法打开媒体文件").to_json_value(),
            cors_origin,
        );
    };
    let total = file.metadata()?.len();
    let mime = mime_for_path(&canonical);
    let cache_control = if mime.starts_with("video/") || mime.starts_with("audio/") {
        "private, max-age=60"
    } else {
        "private, no-cache"
    };

    let (status_line, start, end) = if let Some(rh) = range_header {
        match parse_byte_range(rh, total) {
            Some((s, e)) => ("206 Partial Content", s, e),
            None => {
                let err_hdr = format!(
                    "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{total}\r\n{cors}Connection: close\r\n\r\n"
                );
                return stream.write_all(err_hdr.as_bytes());
            }
        }
    } else if total == 0 {
        stream.write_all(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nContent-Length: 0\r\nAccept-Ranges: bytes\r\n{cors}Cache-Control: {cache_control}\r\nConnection: close\r\n\r\n"
            )
            .as_bytes(),
        )?;
        let _ = stream.flush();
        return Ok(());
    } else {
        ("200 OK", 0, total - 1)
    };

    let content_len = end - start + 1;
    let mut headers = format!(
        "HTTP/1.1 {status_line}\r\nContent-Type: {mime}\r\nContent-Length: {content_len}\r\nAccept-Ranges: bytes\r\n{cors}Cache-Control: {cache_control}\r\nConnection: close\r\n"
    );
    if status_line.starts_with("206") {
        headers.push_str(&format!("Content-Range: bytes {start}-{end}/{total}\r\n"));
    }
    headers.push_str("\r\n");
    stream.write_all(headers.as_bytes())?;

    if head_only {
        let _ = stream.flush();
        return Ok(());
    }

    file.seek(SeekFrom::Start(start))?;
    let mut remaining = content_len;
    let mut buf = [0u8; 65_536];
    while remaining > 0 {
        let to_read = (remaining as usize).min(buf.len());
        let n = file.read(&mut buf[..to_read])?;
        if n == 0 {
            break;
        }
        if let Err(err) = stream.write_all(&buf[..n]) {
            if err.kind() == std::io::ErrorKind::BrokenPipe
                || err.kind() == std::io::ErrorKind::ConnectionReset
            {
                return Ok(());
            }
            return Err(err);
        }
        remaining -= n as u64;
    }
    let _ = stream.flush();
    Ok(())
}

fn write_json_response(
    stream: &mut TcpStream,
    status: u16,
    body: &Value,
    cors_origin: Option<&str>,
) -> std::io::Result<()> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        412 => "Precondition Failed",
        413 => "Payload Too Large",
        422 => "Unprocessable Entity",
        431 => "Request Header Fields Too Large",
        _ => "Internal Server Error",
    };
    let text = serde_json::to_string(body).unwrap_or_else(|_| "{}".to_string());
    let cors = format_cors_headers(cors_origin);
    let resp = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\n{cors}Connection: close\r\n\r\n{}",
        text.len(),
        text
    );
    stream.write_all(resp.as_bytes())?;
    let _ = stream.flush();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_http_byte_ranges_accurately() {
        assert_eq!(parse_byte_range("bytes=0-", 1000), Some((0, 999)));
        assert_eq!(parse_byte_range("bytes=100-199", 1000), Some((100, 199)));
        assert_eq!(parse_byte_range("bytes=900-5000", 1000), Some((900, 999)));
        assert_eq!(parse_byte_range("bytes=-200", 1000), Some((800, 999)));
        assert_eq!(parse_byte_range("bytes=1000-", 1000), None);
        assert_eq!(parse_byte_range("bytes=500-400", 1000), None);
    }

    #[test]
    fn loopback_server_serves_health_requires_auth_and_streams_range() {
        let dir = tempfile::tempdir().unwrap();
        let video = dir.path().join("clip.mp4");
        fs::write(&video, b"0123456789ABCDEF").unwrap();
        let proj_path = dir.path().join("project.hmproj.json");
        let proj = super::super::model::init_project_from_media(
            Some("LoopbackTest".into()),
            super::super::model::MediaAsset {
                media_id: "m1".into(),
                path: video.display().to_string(),
                duration_ms: 1000,
                width: 720,
                height: 1280,
                fps: 30.0,
                has_audio: false,
                size_bytes: 16,
                sha256_prefix: "123".into(),
                preview: None,
            },
        );
        save_project_atomic(&proj_path, &proj).unwrap();

        let srv = start_local_server_ephemeral(Arc::new(|_, _| {})).unwrap();
        srv.set_active_project(proj_path, proj);

        // Minimal unauthenticated /health payload must expose only liveness fields.
        let mut sh = TcpStream::connect(format!("127.0.0.1:{}", srv.port)).unwrap();
        sh.write_all(
            format!("GET /health HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n", srv.port)
                .as_bytes(),
        )
        .unwrap();
        let mut rh = String::new();
        sh.read_to_string(&mut rh).unwrap();
        assert!(rh.starts_with("HTTP/1.1 200 OK"));
        let (_, health_body) = rh.split_once("\r\n\r\n").unwrap();
        let health_json: serde_json::Value = serde_json::from_str(health_body).unwrap();
        let mut keys: Vec<&str> = health_json
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(keys, vec!["ok", "pid", "port", "protocol_version"]);
        assert!(health_json.get("account_uid").is_none());
        assert!(health_json.get("site_origin").is_none());
        assert!(health_json.get("token").is_none());

        // Unauthorized RPC must return 401.
        let mut s1 = TcpStream::connect(format!("127.0.0.1:{}", srv.port)).unwrap();
        s1.write_all(
            format!("GET /api/state HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n", srv.port)
                .as_bytes(),
        )
        .unwrap();
        let mut r1 = String::new();
        s1.read_to_string(&mut r1).unwrap();
        assert!(r1.starts_with("HTTP/1.1 401"));

        // Byte range request on allowlisted video using opaque handle + media_token returns 206.
        let media_url = Url::parse(&srv.media_url_for_path(&video)).unwrap();
        assert!(media_url.path().starts_with("/media/h/"));
        assert!(media_url.path().ends_with("/clip.mp4"));
        assert!(!media_url.query().unwrap_or("").contains("path="));
        let req_target = format!("{}?{}", media_url.path(), media_url.query().unwrap());
        let mut s2 = TcpStream::connect(format!("127.0.0.1:{}", srv.port)).unwrap();
        s2.write_all(
            format!(
                "GET {} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nRange: bytes=4-9\r\nConnection: close\r\n\r\n",
                req_target, srv.port
            )
            .as_bytes(),
        )
        .unwrap();
        let mut r2 = Vec::new();
        s2.read_to_end(&mut r2).unwrap();
        let r2_str = String::from_utf8_lossy(&r2);
        assert!(r2_str.starts_with("HTTP/1.1 206 Partial Content"));
        assert!(r2_str.contains("Content-Range: bytes 4-9/16"));
        assert!(r2_str.ends_with("456789"));

        // media_token must NOT grant access to /api/state.
        let mut sm = TcpStream::connect(format!("127.0.0.1:{}", srv.port)).unwrap();
        sm.write_all(
            format!(
                "GET /api/state HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer {}\r\nConnection: close\r\n\r\n",
                srv.port, srv.media_token
            )
            .as_bytes(),
        )
        .unwrap();
        let mut rm = String::new();
        sm.read_to_string(&mut rm).unwrap();
        assert!(rm.starts_with("HTTP/1.1 401"));

        // RPC token must NOT grant access to /media.
        let rpc_tok = srv.active_token_string().unwrap();
        let bad_media = format!("/media/h/{}/clip.mp4?token={}", "0".repeat(32), rpc_tok);
        let mut sr = TcpStream::connect(format!("127.0.0.1:{}", srv.port)).unwrap();
        sr.write_all(
            format!("GET {} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n", bad_media, srv.port)
                .as_bytes(),
        )
        .unwrap();
        let mut rr = String::new();
        sr.read_to_string(&mut rr).unwrap();
        assert!(rr.starts_with("HTTP/1.1 401"));

        // Unknown opaque handle returns 404 even with valid media_token.
        let unknown_h = format!("/media/h/{}/clip.mp4?token={}", "a".repeat(32), srv.media_token);
        let mut su = TcpStream::connect(format!("127.0.0.1:{}", srv.port)).unwrap();
        su.write_all(
            format!("GET {} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n", unknown_h, srv.port)
                .as_bytes(),
        )
        .unwrap();
        let mut ru = String::new();
        su.read_to_string(&mut ru).unwrap();
        assert!(ru.starts_with("HTTP/1.1 404"));

        // Disallowed Origin (OPTIONS and GET) must return 403 without wildcard CORS.
        for req in [
            format!("OPTIONS /api/rpc HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nOrigin: https://evil.example\r\nConnection: close\r\n\r\n", srv.port),
            format!("GET /health HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nOrigin: https://evil.example\r\nConnection: close\r\n\r\n", srv.port),
            format!("GET /health HTTP/1.1\r\nHost: evil.example:{}\r\nConnection: close\r\n\r\n", srv.port),
            "GET /health HTTP/1.0\r\nConnection: close\r\n\r\n".to_string(),
        ] {
            let mut sb = TcpStream::connect(format!("127.0.0.1:{}", srv.port)).unwrap();
            sb.write_all(req.as_bytes()).unwrap();
            let mut rb = String::new();
            sb.read_to_string(&mut rb).unwrap();
            assert!(rb.starts_with("HTTP/1.1 403"), "expected 403 got: {rb}");
            assert!(!rb.contains("Access-Control-Allow-Origin: *"));
        }

        // Allowed Origin echoes exact origin + Vary: Origin.
        let mut sa = TcpStream::connect(format!("127.0.0.1:{}", srv.port)).unwrap();
        sa.write_all(
            format!(
                "GET /health HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nOrigin: tauri://localhost\r\nConnection: close\r\n\r\n",
                srv.port
            )
            .as_bytes(),
        )
        .unwrap();
        let mut ra = String::new();
        sa.read_to_string(&mut ra).unwrap();
        assert!(ra.starts_with("HTTP/1.1 200 OK"));
        assert!(ra.contains("Access-Control-Allow-Origin: tauri://localhost\r\n"));
        assert!(ra.contains("Vary: Origin\r\n"));

        // HEAD requests (full and byte-range) must return headers with ZERO body bytes.
        let mut s3 = TcpStream::connect(format!("127.0.0.1:{}", srv.port)).unwrap();
        s3.write_all(
            format!(
                "HEAD {} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n",
                req_target, srv.port
            )
            .as_bytes(),
        )
        .unwrap();
        let mut r3 = Vec::new();
        s3.read_to_end(&mut r3).unwrap();
        let r3_str = String::from_utf8_lossy(&r3);
        let (h3, b3) = r3_str.split_once("\r\n\r\n").unwrap();
        assert!(h3.starts_with("HTTP/1.1 200 OK"));
        assert!(h3.contains("Content-Length: 16"));
        assert!(h3.contains("Accept-Ranges: bytes"));
        assert_eq!(b3.len(), 0);

        let mut s4 = TcpStream::connect(format!("127.0.0.1:{}", srv.port)).unwrap();
        s4.write_all(
            format!(
                "HEAD {} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nRange: bytes=4-9\r\nConnection: close\r\n\r\n",
                req_target, srv.port
            )
            .as_bytes(),
        )
        .unwrap();
        let mut r4 = Vec::new();
        s4.read_to_end(&mut r4).unwrap();
        let r4_str = String::from_utf8_lossy(&r4);
        let (h4, b4) = r4_str.split_once("\r\n\r\n").unwrap();
        assert!(h4.starts_with("HTTP/1.1 206 Partial Content"));
        assert!(h4.contains("Content-Length: 6"));
        assert!(h4.contains("Content-Range: bytes 4-9/16"));
        assert_eq!(b4.len(), 0);

        // Oversized header (>16 KiB total) must be rejected with HTTP 431.
        let mut s_big = TcpStream::connect(format!("127.0.0.1:{}", srv.port)).unwrap();
        let pad_hdr = "a".repeat(6000);
        let big_req = format!(
            "GET /health HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nX-Pad-1: {pad_hdr}\r\nX-Pad-2: {pad_hdr}\r\nX-Pad-3: {pad_hdr}\r\nConnection: close\r\n\r\n",
            srv.port
        );
        s_big.write_all(big_req.as_bytes()).unwrap();
        let mut r_big = String::new();
        s_big.read_to_string(&mut r_big).unwrap();
        assert!(r_big.starts_with("HTTP/1.1 431"), "expected 431 got: {r_big}");

        srv.stop();
    }

    fn send_raw_http(port: u16, req: &str) -> (u16, String) {
        let mut s = TcpStream::connect(format!("127.0.0.1:{port}")).unwrap();
        s.write_all(req.as_bytes()).unwrap();
        let mut resp = String::new();
        s.read_to_string(&mut resp).unwrap();
        let (head, body) = resp.split_once("\r\n\r\n").unwrap();
        let code: u16 = head
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        (code, body.to_string())
    }

    fn make_test_project(dir: &Path) -> (PathBuf, ProjectFile) {
        let video = dir.join("clip.mp4");
        fs::write(&video, b"0123456789ABCDEF").unwrap();
        let proj_path = dir.join("project.hmproj.json");
        let proj = super::super::model::init_project_from_media(
            Some("BridgeTest".into()),
            super::super::model::MediaAsset {
                media_id: "m1".into(),
                path: video.display().to_string(),
                duration_ms: 1000,
                width: 720,
                height: 1280,
                fps: 30.0,
                has_audio: false,
                size_bytes: 16,
                sha256_prefix: "123".into(),
                preview: None,
            },
        );
        save_project_atomic(&proj_path, &proj).unwrap();
        (proj_path, proj)
    }

    #[test]
    fn bridge_disabled_blocks_rpc_and_live_and_token_rotation_revokes_old_session() {
        let dir = tempfile::tempdir().unwrap();
        let (proj_path, proj) = make_test_project(dir.path());
        let srv = start_local_server_ephemeral(Arc::new(|_, _| {})).unwrap();
        srv.set_active_project(proj_path, proj);

        srv.disable_bridge();
        let (c_live, _) = send_raw_http(
            srv.port,
            &format!("GET /api/live HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n", srv.port),
        );
        assert_eq!(c_live, 403);
        let rpc_body = r#"{"method":"doctor","params":{}}"#;
        let (c_rpc, _) = send_raw_http(
            srv.port,
            &format!(
                "POST /api/rpc HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                srv.port, rpc_body.len(), rpc_body
            ),
        );
        assert_eq!(c_rpc, 403);
        let (c_health, health_body) = send_raw_http(
            srv.port,
            &format!("GET /health HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n", srv.port),
        );
        assert_eq!(c_health, 200);
        let health_json: serde_json::Value = serde_json::from_str(&health_body).unwrap();
        let mut hkeys: Vec<&str> = health_json.as_object().unwrap().keys().map(String::as_str).collect();
        hkeys.sort_unstable();
        assert_eq!(hkeys, vec!["ok", "pid", "port", "protocol_version"]);

        let tok1 = srv.enable_bridge_for_test(Some(42), Some("https://tapxflow.com".into()));
        let (c_bad_host, _) = send_raw_http(
            srv.port,
            &format!("GET /api/live HTTP/1.1\r\nHost: evil.example:{}\r\nAuthorization: Bearer {tok1}\r\nConnection: close\r\n\r\n", srv.port),
        );
        assert_eq!(c_bad_host, 403);
        let (c_bad_origin, _) = send_raw_http(
            srv.port,
            &format!("GET /api/live HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nOrigin: https://evil.example\r\nAuthorization: Bearer {tok1}\r\nConnection: close\r\n\r\n", srv.port),
        );
        assert_eq!(c_bad_origin, 403);
        let (c_no_auth, _) = send_raw_http(
            srv.port,
            &format!("GET /api/live HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n", srv.port),
        );
        assert_eq!(c_no_auth, 401);
        let (c_wrong_auth, _) = send_raw_http(
            srv.port,
            &format!("GET /api/live HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer bad_tok\r\nConnection: close\r\n\r\n", srv.port),
        );
        assert_eq!(c_wrong_auth, 401);
        let (c_media_auth, _) = send_raw_http(
            srv.port,
            &format!("GET /api/live HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer {}\r\nConnection: close\r\n\r\n", srv.port, srv.media_token),
        );
        assert_eq!(c_media_auth, 401);
        let (c_ok_live, _) = send_raw_http(
            srv.port,
            &format!("GET /api/live HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer {tok1}\r\nConnection: close\r\n\r\n", srv.port),
        );
        assert_eq!(c_ok_live, 200);

        let (c_doc, doc_body) = send_raw_http(
            srv.port,
            &format!(
                "POST /api/rpc HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer {tok1}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                srv.port, rpc_body.len(), rpc_body
            ),
        );
        assert_eq!(c_doc, 200);
        let doc_json: serde_json::Value = serde_json::from_str(&doc_body).unwrap();
        assert_eq!(doc_json["account_uid"], 42);
        assert_eq!(doc_json["site_origin"], "https://tapxflow.com");
        assert_eq!(doc_json["protocol_version"], 1);

        let sum_body = r#"{"method":"project.summary","params":{}}"#;
        let (c_sum, sum_resp) = send_raw_http(
            srv.port,
            &format!(
                "POST /api/rpc HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer {tok1}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                srv.port, sum_body.len(), sum_body
            ),
        );
        assert_eq!(c_sum, 200);
        assert!(sum_resp.len() <= 2048);
        assert!(!sum_resp.contains(&tok1));

        let tok2 = srv.enable_bridge_for_test(Some(42), Some("https://tapxflow.com".into()));
        assert_ne!(tok1, tok2);
        let (c_old, _) = send_raw_http(
            srv.port,
            &format!("GET /api/live HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer {tok1}\r\nConnection: close\r\n\r\n", srv.port),
        );
        assert_eq!(c_old, 401);
        let (c_new, _) = send_raw_http(
            srv.port,
            &format!("GET /api/live HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer {tok2}\r\nConnection: close\r\n\r\n", srv.port),
        );
        assert_eq!(c_new, 200);

        srv.disable_bridge();
        let (c_after_off, _) = send_raw_http(
            srv.port,
            &format!("GET /api/live HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer {tok2}\r\nConnection: close\r\n\r\n", srv.port),
        );
        assert_eq!(c_after_off, 403);
        srv.stop();
    }

    #[test]
    fn live_pointer_rpc_and_job_start_revision_conflict() {
        let dir = tempfile::tempdir().unwrap();
        let (proj_path, proj) = make_test_project(dir.path());
        let srv = start_local_server_ephemeral(Arc::new(|_, _| {})).unwrap();
        srv.set_active_project(proj_path.clone(), proj);
        let tok = srv.enable_bridge_for_test(Some(42), Some("https://tapxflow.com".into()));

        let prog_body = r#"{"method":"live.progress","params":{"phase":"preparing","audit_status":"auditing","job_id":"j1","label":"分析中","stage":"analyze","progress_pct":35}}"#;
        let (c_prog, _) = send_raw_http(
            srv.port,
            &format!(
                "POST /api/rpc HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer {tok}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                srv.port, prog_body.len(), prog_body
            ),
        );
        assert_eq!(c_prog, 200);

        let pub_body = r#"{"method":"live.publish","params":{"version":{"version_id":"rev_1","label":"初剪版","revision":1,"kind":"draft_snapshot"},"phase":"review_ready","audit_status":"auditing"}}"#;
        let (c_pub, _) = send_raw_http(
            srv.port,
            &format!(
                "POST /api/rpc HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer {tok}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                srv.port, pub_body.len(), pub_body
            ),
        );
        assert_eq!(c_pub, 200);

        let (c_live, live_body) = send_raw_http(
            srv.port,
            &format!("GET /api/live HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer {tok}\r\nConnection: close\r\n\r\n", srv.port),
        );
        assert_eq!(c_live, 200);
        let live_json: serde_json::Value = serde_json::from_str(&live_body).unwrap();
        assert_eq!(live_json["live_pointer"]["phase"], "review_ready");
        assert_eq!(live_json["live_pointer"]["versions"].as_array().unwrap().len(), 1);
        assert!(dir.path().join(".hm_cache").join("live_pointer.json").is_file());

        let job_body = r#"{"method":"job.start","params":{"method":"render.mp4","params":{"expected_revision":999}}}"#;
        let (c_job, job_resp) = send_raw_http(
            srv.port,
            &format!(
                "POST /api/rpc HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer {tok}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                srv.port, job_body.len(), job_body
            ),
        );
        assert_eq!(c_job, 409);
        let job_json: serde_json::Value = serde_json::from_str(&job_resp).unwrap();
        assert_eq!(job_json["error"]["code"], "REVISION_CONFLICT");

        srv.stop();
    }

    #[test]
    fn atomic_project_guard_blocks_mismatched_project_binding_and_dimensions() {
        let dir = tempfile::tempdir().unwrap();
        let (proj_path, mut proj) = make_test_project(dir.path());
        proj.cloud_binding = Some(super::super::model::CloudBinding {
            base_url: "https://tapxflow.com".into(),
            project_id: 9,
            project_title: "测试剧".into(),
            episode_ids: vec![101],
            episode_numbers: vec![1],
            clip_scope: "prefer_selected".into(),
            pulled_at: now_iso(),
            delivery_fingerprint: Some("fp_v1".into()),
        });
        save_project_atomic(&proj_path, &proj).unwrap();
        let real_id = proj.project_id.clone();
        let real_rev = proj.revision;
        let srv = start_local_server_ephemeral(Arc::new(|_, _| {})).unwrap();
        srv.set_active_project(proj_path.clone(), proj);
        let tok = srv.enable_bridge_for_test(Some(42), Some("https://tapxflow.com".into()));

        let post = |payload: serde_json::Value| {
            let body = payload.to_string();
            send_raw_http(
                srv.port,
                &format!(
                    "POST /api/rpc HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer {tok}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    srv.port, body.len(), body
                ),
            )
        };

        // doctor 须声明 atomic_project_guard 能力
        let (c_doc, doc_raw) = post(json!({"method": "doctor", "params": {}}));
        assert_eq!(c_doc, 200);
        let doc_json: Value = serde_json::from_str(&doc_raw).unwrap();
        assert!(doc_json["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "atomic_project_guard"));

        // 同 revision 但 project_id 不同 -> job.start 拦截 ACTIVE_PROJECT_MISMATCH
        let (c1, r1) = post(json!({
            "method": "job.start",
            "params": {
                "method": "render.mp4",
                "params": {
                    "expected_project_id": "other-project-id",
                    "expected_revision": real_rev
                }
            }
        }));
        assert_eq!(c1, 409);
        assert_eq!(serde_json::from_str::<Value>(&r1).unwrap()["error"]["code"], "ACTIVE_PROJECT_MISMATCH");

        // cloud_binding delivery_fingerprint 漂移 -> CLOUD_SOURCE_DRIFTED
        let (c2, r2) = post(json!({
            "method": "job.start",
            "params": {
                "method": "render.mp4",
                "params": {
                    "expected_project_id": real_id,
                    "expected_revision": real_rev,
                    "expected_cloud_binding": {
                        "project_id": 9,
                        "episode_ids": [101],
                        "delivery_fingerprint": "fp_v2"
                    }
                }
            }
        }));
        assert_eq!(c2, 409);
        assert_eq!(serde_json::from_str::<Value>(&r2).unwrap()["error"]["code"], "CLOUD_SOURCE_DRIFTED");

        // 画幅尺寸不一致 -> PRODUCTION_SCOPE_MISMATCH
        let (c3, r3) = post(json!({
            "method": "job.start",
            "params": {
                "method": "render.mp4",
                "params": {
                    "expected_project_id": real_id,
                    "expected_revision": real_rev,
                    "expected_dimensions": { "width": 1920, "height": 1080 }
                }
            }
        }));
        assert_eq!(c3, 409);
        assert_eq!(serde_json::from_str::<Value>(&r3).unwrap()["error"]["code"], "PRODUCTION_SCOPE_MISMATCH");

        // 同步 RPC audio.mix 同样受原子保护，工程切换时不写入且 revision 不变
        let (c4, r4) = post(json!({
            "method": "audio.mix",
            "params": {
                "expected_project_id": "other-project-id",
                "expected_revision": real_rev,
                "bgm_volume": 0.4
            }
        }));
        assert_eq!(c4, 409);
        assert_eq!(serde_json::from_str::<Value>(&r4).unwrap()["error"]["code"], "ACTIVE_PROJECT_MISMATCH");
        assert_eq!(srv.snapshot().1.unwrap().revision, real_rev);

        // 匹配完整原子守卫时 audio.mix 成功并递增 revision
        let (c5, r5) = post(json!({
            "method": "audio.mix",
            "params": {
                "expected_project_id": real_id,
                "expected_project_path": dunce::simplified(&proj_path).display().to_string(),
                "expected_revision": real_rev,
                "expected_cloud_binding": {
                    "project_id": 9,
                    "episode_ids": [101],
                    "delivery_fingerprint": "fp_v1"
                },
                "bgm_volume": 0.4
            }
        }));
        assert_eq!(c5, 200);
        assert_eq!(serde_json::from_str::<Value>(&r5).unwrap()["revision"], real_rev + 1);

        // 本机联动偏好文件原子读写与禁用清理
        let pref_file = dir.path().join("agent-bridge-pref.json");
        assert!(read_bridge_preference_from(&pref_file).is_none());
        write_bridge_preference_to(&pref_file, true, Some(42), Some("https://tapxflow.com/")).unwrap();
        let loaded = read_bridge_preference_from(&pref_file).unwrap();
        assert!(loaded.enabled);
        assert_eq!(loaded.account_uid, Some(42));
        assert_eq!(loaded.site_origin.as_deref(), Some("https://tapxflow.com"));
        write_bridge_preference_to(&pref_file, false, Some(42), Some("https://tapxflow.com")).unwrap();
        let cleared = read_bridge_preference_from(&pref_file).unwrap();
        assert!(!cleared.enabled);
        assert_eq!(cleared.account_uid, None);

        // 退出停机 shutdown_bridge 必须立即吊销内存令牌并关闭 RPC，不覆盖已持久化偏好
        srv.shutdown_bridge();
        assert!(!srv.is_bridge_enabled());
        let (c_after_shutdown, _) = post(json!({"method": "doctor", "params": {}}));
        assert_eq!(c_after_shutdown, 403);

        srv.stop();
    }
}
