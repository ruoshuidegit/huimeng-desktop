//! 桌面工作台的 Codex 进程边界。仅允许显式触发的分析，不记录原文、模型输出或凭据。
use super::{ffmpeg::make_command, model::EditorError};
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

pub(super) enum Input {
    Video,
    Script,
}

fn failure(msg: &str) -> EditorError {
    EditorError::new("CODEX_ANALYSIS", 422, msg)
}

fn local_error(_: std::io::Error) -> EditorError {
    failure("无法读写分析结果，请检查空间与权限后重试")
}

fn binary() -> Result<PathBuf, EditorError> {
    let exe = if cfg!(windows) { "codex.exe" } else { "codex" };
    let mut paths: Vec<_> = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .filter(|p| p.is_absolute())
        .map(|p| p.join(exe))
        .collect();
    if let Some(home) = dirs::home_dir() {
        paths.push(home.join(".local/bin").join(exe));
        paths.push(home.join(".codex/bin").join(exe));
    }
    #[cfg(target_os = "macos")]
    paths.extend([
        PathBuf::from("/opt/homebrew/bin/codex"),
        PathBuf::from("/usr/local/bin/codex"),
        PathBuf::from("/Applications/ChatGPT.app/Contents/Resources/codex-cli/bin/codex"),
        PathBuf::from("/Applications/Codex.app/Contents/Resources/codex"),
    ]);
    paths
        .into_iter()
        .find(|p| p.is_file())
        .ok_or_else(|| failure("未找到本机 Codex，请安装并登录后重试"))
}

#[derive(Default)]
struct Evidence {
    metadata: bool,
    views: usize,
    completed: bool,
    failed: bool,
    stream_error: bool,
    used_tool: bool,
}
impl Evidence {
    fn collect(&mut self, event: &Value, video: &Path) {
        let item = &event["item"];
        if matches!(
            item["type"].as_str(),
            Some("mcp_tool_call" | "command_execution" | "web_search" | "file_change")
        ) {
            self.used_tool = true;
        }
        // 流中间的 error（例如连接恢复）不是 turn.failed。保留终态，而非把恢复前
        // 的通知永久记作失败。只有进程成功、结果文件非空且通过结构和语义校验才可使用。
        match event["type"].as_str() {
            Some("turn.completed") => {
                self.completed = true;
                self.stream_error = false;
            }
            Some("turn.failed") => self.failed = true,
            Some("error") => self.stream_error = true,
            _ => {}
        }
        if event["type"] != "item.completed"
            || item["type"] != "mcp_tool_call"
            || item["status"] != "completed"
            || !item["error"].is_null()
            || item["result"]["isError"] == true
            || item["result"]["is_error"] == true
        {
            return;
        }
        let tool = item["tool"].as_str().unwrap_or("");
        if tool.ends_with("video_understanding.get_metadata") {
            self.metadata = item["arguments"]["path"].as_str().is_some_and(|p| {
                let requested = Path::new(p);
                let supplied = if requested.is_absolute() {
                    requested.to_path_buf()
                } else {
                    video.parent().unwrap_or(Path::new(".")).join(requested)
                };
                supplied == video
                    || (video.is_file()
                        && supplied.canonicalize().ok() == video.canonicalize().ok())
            });
        }
        if self.metadata
            && tool.ends_with("video_understanding.video_view")
            && item["arguments"]["source_ref"]
                .as_str()
                .is_some_and(|p| !p.is_empty())
            && item["arguments"]["modalities"]
                .as_array()
                .is_none_or(|a| a.iter().any(|v| v == "frames"))
            && item["result"]["content"]
                .as_array()
                .is_some_and(|a| !a.is_empty())
        {
            self.views += 1;
        }
    }
    fn verify_script(&self) -> Result<(), EditorError> {
        if self.used_tool {
            return Err(failure("剧本分析触发了非预期工具，结果未采用"));
        }
        if self.failed || self.stream_error {
            return Err(failure("本机 Codex 未完成剧本分析，请检查网络和可用额度"));
        }
        // 剧本以 --output-last-message 的结构化文本作为交付凭据，视频另外要求看帧回执。
        Ok(())
    }

    fn verify(&self) -> Result<(), EditorError> {
        if self.failed || self.stream_error || !self.completed {
            return Err(failure(
                "本机 Codex 分析未完成，请检查登录、网络与可用额度后重试",
            ));
        }
        if !self.metadata || self.views == 0 {
            return Err(failure(
                "Codex 未成功读取视频。请启用视频理解插件并授权访问后重试，未生成剪辑草案",
            ));
        }
        Ok(())
    }
}

pub(super) fn run<T: DeserializeOwned>(
    dir: &Path,
    prompt: &str,
    schema: Value,
    kind: Input,
) -> Result<T, EditorError> {
    let schema_file = dir.join("schema.json");
    let response = dir.join("answer.json");
    fs::write(&schema_file, schema.to_string()).map_err(local_error)?;
    let mut cmd = make_command(&binary()?);
    // 不给进程继承宿主服务密钥、会话或剪辑 IPC 凭证。复用本机已登录的正常 Codex 账户。
    cmd.env_clear();
    for key in [
        "PATH",
        "HOME",
        "USER",
        "LOGNAME",
        "LANG",
        "LC_ALL",
        "SHELL",
        "CODEX_HOME",
        "TMPDIR",
        "TEMP",
        "TMP",
        "SystemRoot",
        "APPDATA",
        "USERPROFILE",
        "LOCALAPPDATA",
        "HTTPS_PROXY",
        "HTTP_PROXY",
        "ALL_PROXY",
        "NO_PROXY",
        "https_proxy",
        "http_proxy",
        "all_proxy",
        "no_proxy",
    ] {
        if let Some(value) = std::env::var_os(key) {
            cmd.env(key, value);
        }
    }
    cmd.current_dir(dir).args([
        "exec",
        "--ephemeral",
        "--skip-git-repo-check",
        "--json",
        "-s",
        "read-only",
        "--no-subagents",
        "--disable",
        "shell_tool",
        "--disable",
        "hooks",
    ]);
    match kind {
        Input::Video => {
            cmd.args(["-c", "model_reasoning_effort=\"low\""]);
        }
        Input::Script => {
            // 文本分析不需要插件或仓库。沿用本机账号的登录状态，避免带入其他工程指令。
            cmd.args([
                "--ignore-user-config",
                "--disable",
                "plugins",
                "--disable",
                "apps",
                "-c",
                "web_search=\"disabled\"",
                "-c",
                "project_doc_max_bytes=0",
                "-c",
                "model_reasoning_effort=\"medium\"",
            ]);
        }
    }
    cmd.arg("--output-schema")
        .arg(&schema_file)
        .arg("--output-last-message")
        .arg(&response)
        .arg("-")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = cmd
        .spawn()
        .map_err(|_| failure("无法启动本机 Codex，请检查安装和登录状态"))?;
    let stdout = child.stdout.take().unwrap();
    let video = dir.join("review.mp4");
    let monitor = std::thread::spawn(move || {
        let mut evidence = Evidence::default();
        let mut reader = BufReader::new(stdout);
        let mut line = Vec::new();
        loop {
            line.clear();
            if reader.read_until(b'\n', &mut line)? == 0 {
                break;
            }
            if let Ok(event) = serde_json::from_slice::<Value>(&line) {
                evidence.collect(&event, &video);
            }
        }
        Ok::<_, std::io::Error>(evidence)
    });
    // 长剧本可能超过系统管道容量，输入与输出并行，超时同时覆盖写入阶段。
    let mut stdin = child.stdin.take().unwrap();
    let bytes = prompt.as_bytes().to_vec();
    let writer = std::thread::spawn(move || stdin.write_all(&bytes));
    let started = Instant::now();
    let result = (|| loop {
        if let Some(status) = child.try_wait().map_err(local_error)? {
            return Ok(status.success());
        }
        if started.elapsed() > Duration::from_secs(180) {
            return Err(failure("本机 Codex 分析超时，请检查连接后重试"));
        }
        std::thread::sleep(Duration::from_millis(150));
    })();
    if result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    let sent = writer.join().is_ok_and(|r| r.is_ok());
    let ok = result?;
    let evidence = monitor
        .join()
        .map_err(|_| failure("Codex 分析中断，请重试"))?
        .map_err(local_error)?;
    if !ok || !sent {
        return Err(failure(
            "Codex 请求未完成，请检查本机登录、网络和可用额度后重试",
        ));
    }
    match kind {
        Input::Video => evidence.verify()?,
        Input::Script => evidence.verify_script()?,
    }
    let size = fs::metadata(&response).map_err(local_error)?.len();
    if size == 0 {
        return Err(failure("本机 Codex 未返回最终内容，请检查登录、网络和账户额度"));
    }
    if size > 512 * 1024 {
        return Err(failure("Codex 返回内容过长，请重试"));
    }
    serde_json::from_slice(&fs::read(response).map_err(local_error)?)
        .map_err(|_| failure("Codex 分析结果格式无效，请重试"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn recoverable_event_is_not_a_failed_turn() {
        let path = Path::new("example");
        let mut ev = Evidence::default();
        ev.collect(&json!({"type":"error","message":"reconnecting"}), path);
        assert!(ev.verify_script().is_err());
        ev.collect(&json!({"type":"turn.completed"}), path);
        assert!(ev.verify_script().is_ok());
        assert!(ev.verify().is_err());
        ev.collect(&json!({"type":"turn.failed"}), path);
        assert!(ev.verify_script().is_err());
        let mut tool = Evidence::default();
        tool.collect(&json!({"type":"item.completed","item":{"type":"command_execution"}}), path);
        tool.collect(&json!({"type":"turn.completed"}), path);
        assert!(tool.verify_script().is_err());
    }

    #[test]
    fn require_matching_video_and_frames() {
        let mut e = Evidence::default();
        let video = Path::new("/test/review.mp4");
        let metadata = |path: &str| {
            json!({"type":"item.completed","item":{"type":"mcp_tool_call","status":"completed",
            "tool":"video_understanding.get_metadata","arguments":{"path":path}}})
        };
        let view = |m: &str| {
            json!({"type":"item.completed","item":{"type":"mcp_tool_call","status":"completed",
            "tool":"video_understanding.video_view","arguments":{"source_ref":"test","modalities":[m]},"result":{"content":[{"type":"image"}]}}})
        };
        e.collect(&json!({"type":"turn.completed"}), video);
        assert!(e.verify().is_err());
        e.collect(&metadata("/test/other.mp4"), video);
        e.collect(&view("frames"), video);
        assert!(e.verify().is_err());
        e.collect(&metadata("review.mp4"), video);
        e.collect(&view("audio"), video);
        assert!(e.verify().is_err());
        e.collect(&view("frames"), video);
        assert!(e.verify().is_ok());
    }
}
