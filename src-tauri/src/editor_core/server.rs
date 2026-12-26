use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use url::Url;
use uuid::Uuid;

use super::ffmpeg::{build_doctor_report, ensure_preview_assets, probe_media, resolve_ffmpeg_tools};
use super::model::{
    default_archive_dir, default_project_path_for_video, editor_data_root,
    init_project_from_media_list, load_project, now_iso, save_project_atomic, EditorError,
    MediaAsset, ProjectFile,
};
use super::rpc::{collect_video_paths, execute_on_loaded_project, project_work_dir};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionInfo {
    pub pid: u32,
    pub port: u16,
    pub token: String,
    pub project_path: Option<String>,
    pub started_at: String,
}

pub type StateChangeCallback = Arc<dyn Fn(Option<&Path>, Option<&ProjectFile>) + Send + Sync>;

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
    pub token: String,
    pub media_token: String,
    pub rpc_enabled: bool,
    pub state: Arc<Mutex<EditorRuntimeState>>,
    media_handles: Arc<Mutex<MediaHandleMap>>,
    shutdown: Arc<AtomicBool>,
    on_change: StateChangeCallback,
    write_session: bool,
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

    pub fn set_active_project(&self, project_path: PathBuf, project: ProjectFile) {
        {
            let mut guard = self.state.lock().unwrap();
            guard.project_path = Some(project_path.clone());
            guard.project = Some(project.clone());
        }
        if self.write_session {
            let _ = write_session_file(self.port, &self.token, Some(&project_path));
        }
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
        if self.write_session {
            let _ = write_session_file(self.port, &self.token, None);
        }
        (self.on_change)(None, None);
    }

    pub fn stop(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect_timeout(
            &SocketAddr::from(([127, 0, 0, 1], self.port)),
            Duration::from_millis(120),
        );
        if self.write_session {
            cleanup_session_file_if_owner();
        }
    }
}

impl Drop for LocalServerHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

pub fn session_file_path() -> Option<PathBuf> {
    let home = dirs::home_dir()?;
    Some(home.join(".huimeng").join("local-editor-session.json"))
}

fn write_session_file(
    port: u16,
    token: &str,
    project_path: Option<&Path>,
) -> Result<(), EditorError> {
    let Some(path) = session_file_path() else {
        return Ok(());
    };
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|err| EditorError::io_error(format!("创建会话目录失败: {err}")))?;
    }
    let payload = SessionInfo {
        pid: std::process::id(),
        port,
        token: token.to_string(),
        project_path: project_path.map(|p| dunce::simplified(p).display().to_string()),
        started_at: now_iso(),
    };
    let text = serde_json::to_string_pretty(&payload)
        .map_err(|err| EditorError::io_error(format!("序列化会话文件失败: {err}")))?;
    fs::write(&path, text)
        .map_err(|err| EditorError::io_error(format!("写入会话文件失败: {err}")))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
    }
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
    let token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    let media_token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    let state = Arc::new(Mutex::new(EditorRuntimeState {
        project_path: None,
        project: None,
    }));
    let shutdown = Arc::new(AtomicBool::new(false));
    if write_session {
        write_session_file(port, &token, None)?;
    }

    let handle = Arc::new(LocalServerHandle {
        port,
        token: token.clone(),
        media_token,
        rpc_enabled,
        state: Arc::clone(&state),
        media_handles: Arc::new(Mutex::new(MediaHandleMap::default())),
        shutdown: Arc::clone(&shutdown),
        on_change,
        write_session,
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

fn handle_connection(mut stream: TcpStream, server: &LocalServerHandle) -> std::io::Result<()> {
    let res = handle_connection_inner(&mut stream, server);
    graceful_close(&mut stream);
    res
}

fn handle_connection_inner(stream: &mut TcpStream, server: &LocalServerHandle) -> std::io::Result<()> {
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
        return write_json_response(
            stream,
            200,
            &json!({"ok": true, "pid": std::process::id(), "port": server.port}),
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

    if !server.rpc_enabled {
        return write_json_response(
            stream,
            403,
            &EditorError::new("FORBIDDEN", 403, "当前商业桌面版未启用外部 RPC 接口").to_json_value(),
            cors_origin,
        );
    }

    // All /api/* endpoints strictly require RPC Bearer token (media_token is rejected).
    let authorized = auth_header
        .as_deref()
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim)
        .is_some_and(|t| ct_str_eq(t, server.token.as_str()));
    if !authorized {
        return write_json_response(
            stream,
            401,
            &EditorError::new("UNAUTHORIZED", 401, "无效的本地会话令牌").to_json_value(),
            cors_origin,
        );
    }

    if path == "/api/state" && http_method == "GET" {
        let (proj_path, proj) = server.snapshot();
        return write_json_response(
            stream,
            200,
            &json!({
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
    server: &LocalServerHandle,
    method: &str,
    params: &Value,
) -> Result<Value, EditorError> {
    if method == "doctor" {
        let report = build_doctor_report(Some(server.port));
        return serde_json::to_value(report)
            .map_err(|e| EditorError::io_error(format!("序列化诊断信息失败: {e}")));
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
        let deleted = super::projects::delete_project(&target_path)?;
        if matches_active {
            server.clear_active_project();
        } else {
            server.notify_change();
        }
        return Ok(deleted);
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

    let result = execute_on_loaded_project(method, params, &mut project, &proj_path)?;
    let is_dry_run = params["dry_run"].as_bool() == Some(true);
    let skip_save = matches!(method, "project.inspect" | "score.cue_sheet" | "music.plan")
        || (is_dry_run && matches!(method, "score.submit" | "score.separate"));
    if !skip_save {
        save_project_atomic(&proj_path, &project)?;
        guard.project = Some(project.clone());
        drop(guard);
        (server.on_change)(Some(&proj_path), Some(&project));
    }
    Ok(result)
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
        let bad_media = format!("/media/h/{}/clip.mp4?token={}", "0".repeat(32), srv.token);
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
}
