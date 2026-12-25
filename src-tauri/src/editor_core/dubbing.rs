use std::collections::HashMap;
#[cfg(target_os = "windows")]
use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::thread;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::cloud::{
    huimeng_download_to_file_sync, huimeng_json_request_sync, resolve_huimeng_auth,
    HuimengAuthKind, ResolvedHuimengAuth,
};
use super::ffmpeg::{compute_waveform_peaks, make_command, FfmpegTools};
use super::model::EditorError;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VoiceOption {
    pub voice_id: String,
    pub name: String,
    pub language: String,
    pub provider: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloudModelOption {
    pub model: String,
    pub mode_name: String,
    pub is_default: bool,
    pub description: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloudDubStatus {
    pub available: bool,
    pub base_url: String,
    pub has_api_key: bool,
    pub auth_source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_username: Option<String>,
    pub models: Vec<CloudModelOption>,
    pub voices: Vec<VoiceOption>,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DubStatusReport {
    pub default_provider: String,
    pub system_voices: Vec<VoiceOption>,
    pub huimeng_cloud: CloudDubStatus,
}

pub fn parse_macos_say_voices(raw: &str) -> Vec<VoiceOption> {
    let voice_rank = |voice_id: &str, language: &str| -> u8 {
        let l = language.to_ascii_lowercase();
        if l.starts_with("zh_cn") || l.starts_with("zh-cn") {
            if voice_id.eq_ignore_ascii_case("Tingting") {
                0
            } else {
                1
            }
        } else if l.starts_with("zh") {
            2
        } else if l.starts_with("en") {
            3
        } else {
            4
        }
    };

    let mut by_id: HashMap<String, usize> = HashMap::new();
    let mut voices: Vec<VoiceOption> = Vec::new();

    for line in raw.lines() {
        let head = line.split('#').next().unwrap_or("").trim();
        if head.is_empty() {
            continue;
        }
        let Some((left, lang_raw)) = head.rsplit_once(|c: char| c.is_whitespace()) else {
            continue;
        };
        let language = lang_raw.trim().to_string();
        if language.is_empty() {
            continue;
        }
        let left_trimmed = left.trim();
        let voice_name = left_trimmed
            .split(" (")
            .next()
            .unwrap_or(left_trimmed)
            .trim()
            .to_string();
        if voice_name.is_empty() {
            continue;
        }
        let cand = VoiceOption {
            voice_id: voice_name.clone(),
            name: format!("{voice_name} ({language})"),
            language: language.clone(),
            provider: "system_tts".to_string(),
        };
        if let Some(&idx) = by_id.get(&voice_name) {
            let old = &voices[idx];
            if voice_rank(&cand.voice_id, &cand.language) < voice_rank(&old.voice_id, &old.language) {
                voices[idx] = cand;
            }
        } else {
            by_id.insert(voice_name, voices.len());
            voices.push(cand);
        }
    }

    voices.sort_by(|a, b| {
        voice_rank(&a.voice_id, &a.language)
            .cmp(&voice_rank(&b.voice_id, &b.language))
            .then_with(|| a.voice_id.cmp(&b.voice_id))
    });
    voices
}

pub fn list_system_voices() -> Vec<VoiceOption> {
    #[cfg(target_os = "macos")]
    {
        if let Ok(out) = Command::new("/usr/bin/say").args(["-v", "?"]).output() {
            if out.status.success() {
                return parse_macos_say_voices(&String::from_utf8_lossy(&out.stdout));
            }
        }
        Vec::new()
    }
    #[cfg(target_os = "windows")]
    {
        let script = "Add-Type -AssemblyName System.Speech; $s = New-Object System.Speech.Synthesis.SpeechSynthesizer; $s.GetInstalledVoices() | ForEach-Object { $v = $_.VoiceInfo; Write-Output ($v.Name + '|' + $v.Culture.Name) }";
        if let Ok(out) = make_command(Path::new("powershell"))
            .args(["-NoProfile", "-Command", script])
            .output()
        {
            if out.status.success() {
                let text = String::from_utf8_lossy(&out.stdout);
                let mut seen = HashSet::new();
                let mut voices = Vec::new();
                for line in text.lines() {
                    if let Some((name, lang)) = line.trim().split_once('|') {
                        let v = name.trim().to_string();
                        if !v.is_empty() && seen.insert(v.clone()) {
                            voices.push(VoiceOption {
                                voice_id: v.clone(),
                                name: format!("{v} ({})", lang.trim()),
                                language: lang.trim().to_string(),
                                provider: "system_tts".to_string(),
                            });
                        }
                    }
                }
                return voices;
            }
        }
        Vec::new()
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        Vec::new()
    }
}

pub fn fetch_huimeng_cloud_status_with_auth(auth: &ResolvedHuimengAuth) -> CloudDubStatus {
    let base_url = auth.base_url.clone();
    let has_auth = auth.is_authenticated();
    let auth_source = auth.source_label().to_string();
    let account_username = auth.account_username().map(ToString::to_string);

    let catalog_res = match &auth.kind {
        HuimengAuthKind::AccountSession { .. } => {
            huimeng_json_request_sync(auth, "GET", "/api/v1/generate/audio/catalog", None, 5, None)
        }
        _ => {
            let anon = ResolvedHuimengAuth {
                base_url: auth.base_url.clone(),
                kind: HuimengAuthKind::None,
                bearer: None,
                session_path: None,
            };
            huimeng_json_request_sync(&anon, "GET", "/api/v1/open/generate/docs/audio", None, 5, None)
        }
    };

    let resp = match catalog_res {
        Ok(r) => r,
        Err(err) if err.code == "AUTH_EXPIRED" => {
            return CloudDubStatus {
                available: false,
                base_url,
                has_api_key: false,
                auth_source: "none".to_string(),
                account_username: None,
                models: Vec::new(),
                voices: Vec::new(),
                message: "登录状态已过期，请重新登录慧梦账号".to_string(),
            };
        }
        Err(_) => {
            return CloudDubStatus {
                available: false,
                base_url,
                has_api_key: has_auth,
                auth_source,
                account_username,
                models: Vec::new(),
                voices: Vec::new(),
                message: "暂未连接慧梦云端配音目录，可直接使用本机系统免费配音".to_string(),
            };
        }
    };

    if matches!(auth.kind, HuimengAuthKind::AccountSession { .. }) && resp.status == 401 {
        return CloudDubStatus {
            available: false,
            base_url,
            has_api_key: false,
            auth_source: "none".to_string(),
            account_username: None,
            models: Vec::new(),
            voices: Vec::new(),
            message: "登录状态已过期，请重新登录慧梦账号".to_string(),
        };
    }
    if matches!(auth.kind, HuimengAuthKind::AccountSession { .. }) && resp.status == 404 {
        return CloudDubStatus {
            available: false,
            base_url,
            has_api_key: has_auth,
            auth_source,
            account_username,
            models: Vec::new(),
            voices: Vec::new(),
            message: "当前服务端尚未开放账号直连配音接口，请更新服务端或使用 huimeng CLI 授权".to_string(),
        };
    }

    if !(200..300).contains(&resp.status) {
        return CloudDubStatus {
            available: false,
            base_url,
            has_api_key: has_auth,
            auth_source,
            account_username,
            models: Vec::new(),
            voices: Vec::new(),
            message: "慧梦云端配音目录暂不可用".to_string(),
        };
    }

    let parsed: Value = serde_json::from_str(&resp.body).unwrap_or_default();
    let models: Vec<CloudModelOption> = parsed["models"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|m| {
                    let model = m["model"].as_str()?.to_string();
                    Some(CloudModelOption {
                        model,
                        mode_name: m["mode_name"].as_str().unwrap_or("音频生成").to_string(),
                        is_default: m["is_default"].as_bool().unwrap_or(false),
                        description: m["description"].as_str().unwrap_or("").to_string(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    if models.is_empty() {
        return CloudDubStatus {
            available: false,
            base_url,
            has_api_key: has_auth,
            auth_source,
            account_username,
            models,
            voices: Vec::new(),
            message: "当前慧梦云端暂未开通音频模型，可直接使用本机系统免费配音".to_string(),
        };
    }

    let selected_model = models
        .iter()
        .find(|m| m.is_default)
        .map(|m| m.model.clone())
        .unwrap_or_else(|| models[0].model.clone());

    let mut voices = Vec::new();
    if has_auth {
        let encoded_model = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("model", &selected_model)
            .finish();
        let voices_path = match &auth.kind {
            HuimengAuthKind::AccountSession { .. } => {
                format!("/api/v1/generate/audio/voices?{encoded_model}")
            }
            HuimengAuthKind::CliApiKey => {
                format!("/api/v1/open/generate/audio/voices?{encoded_model}")
            }
            HuimengAuthKind::None => unreachable!(),
        };
        if let Ok(vresp) = huimeng_json_request_sync(auth, "GET", &voices_path, None, 6, None) {
            if (200..300).contains(&vresp.status) {
                let vjson: Value = serde_json::from_str(&vresp.body).unwrap_or_default();
                if let Some(items) = vjson["items"].as_array() {
                    for it in items {
                        if let Some(id) = it["voice_id"].as_str() {
                            let name = it["name"].as_str().unwrap_or(id);
                            let lang = it["language"].as_str().unwrap_or("zh");
                            voices.push(VoiceOption {
                                voice_id: id.to_string(),
                                name: name.to_string(),
                                language: lang.to_string(),
                                provider: "huimeng_cloud".to_string(),
                            });
                        }
                    }
                }
            }
        }
    }

    let message = match &auth.kind {
        HuimengAuthKind::AccountSession { username } if has_auth => {
            format!(
                "慧梦云端可用（账号 {username} · {} 个音频模型，{} 个内置音色）",
                models.len(),
                voices.len()
            )
        }
        HuimengAuthKind::CliApiKey if has_auth => {
            format!(
                "慧梦云端可用（CLI 授权 · {} 个音频模型，{} 个内置音色）",
                models.len(),
                voices.len()
            )
        }
        _ => "检测到慧梦云端音频模型，请先登录慧梦账号或运行 huimeng login 授权".to_string(),
    };

    CloudDubStatus {
        available: true,
        base_url,
        has_api_key: has_auth,
        auth_source,
        account_username,
        models,
        voices,
        message,
    }
}

pub fn fetch_huimeng_cloud_status() -> CloudDubStatus {
    let auth = resolve_huimeng_auth();
    fetch_huimeng_cloud_status_with_auth(&auth)
}

pub fn build_dub_status_report() -> DubStatusReport {
    let system_voices = list_system_voices();
    let huimeng_cloud = fetch_huimeng_cloud_status();

    let default_provider = if huimeng_cloud.available && huimeng_cloud.has_api_key {
        "huimeng_cloud".to_string()
    } else {
        "system_tts".to_string()
    };

    DubStatusReport {
        default_provider,
        system_voices,
        huimeng_cloud,
    }
}

/// Probe duration_ms and compute normalized 80-bar waveform peaks for any local audio file.
pub fn probe_audio_file(
    tools: &FfmpegTools,
    audio_path: &Path,
) -> Result<(u64, Vec<f32>), EditorError> {
    let clean = dunce::simplified(audio_path);
    if !clean.is_file() {
        return Err(EditorError::not_found(format!(
            "音频文件不存在: {}",
            clean.display()
        )));
    }

    let probe = make_command(&tools.ffprobe_bin)
        .args([
            "-v",
            "quiet",
            "-print_format",
            "json",
            "-show_format",
            "-show_streams",
        ])
        .arg(clean)
        .output()
        .map_err(|e| EditorError::io_error(format!("执行 ffprobe 解析音频失败: {e}")))?;

    if !probe.status.success() {
        return Err(EditorError::invalid_input(format!(
            "无法解析音频文件: {}",
            clean.display()
        )));
    }
    let json: Value = serde_json::from_slice(&probe.stdout)
        .map_err(|e| EditorError::invalid_input(format!("解析音频 JSON 失败: {e}")))?;
    let streams = json["streams"].as_array().cloned().unwrap_or_default();
    let audio_stream = streams
        .iter()
        .find(|s| s["codec_type"].as_str() == Some("audio"))
        .ok_or_else(|| EditorError::invalid_input("目标文件中不包含音频流"))?;

    let dur_sec = json["format"]["duration"]
        .as_str()
        .and_then(|s| s.parse::<f64>().ok())
        .or_else(|| audio_stream["duration"].as_str().and_then(|s| s.parse::<f64>().ok()))
        .unwrap_or(0.5);
    let duration_ms = (dur_sec * 1000.0).round().max(100.0) as u64;

    let mut peaks = Vec::new();
    if let Ok(out) = make_command(&tools.ffmpeg_bin)
        .args(["-hide_banner", "-loglevel", "error", "-i"])
        .arg(clean)
        .args(["-vn", "-ac", "1", "-ar", "4000", "-f", "s16le", "pipe:1"])
        .output()
    {
        if out.status.success() && out.stdout.len() >= 2 {
            let samples: Vec<i16> = out
                .stdout
                .chunks_exact(2)
                .map(|c| i16::from_le_bytes([c[0], c[1]]))
                .collect();
            peaks = compute_waveform_peaks(&samples, 80);
        }
    }

    Ok((duration_ms, peaks))
}

fn transcode_to_standard_mp3(
    tools: &FfmpegTools,
    src_audio: &Path,
    out_mp3: &Path,
) -> Result<(), EditorError> {
    let mut cmd = make_command(&tools.ffmpeg_bin);
    cmd.args(["-y", "-hide_banner", "-loglevel", "error", "-i"])
        .arg(dunce::simplified(src_audio))
        .arg("-vn");
    let out = cmd
        .args(["-ac", "2", "-ar", "48000", "-b:a", "128k"])
        .arg(dunce::simplified(out_mp3))
        .output()
        .map_err(|e| EditorError::io_error(format!("转码配音音频失败: {e}")))?;
    if !out.status.success() {
        return Err(EditorError::io_error(format!(
            "FFmpeg 转码配音失败: {}",
            String::from_utf8_lossy(&out.stderr)
        )));
    }
    Ok(())
}

fn clean_spoken_text(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn synthesize_text_to_mp3(
    tools: &FfmpegTools,
    provider: &str,
    voice: Option<&str>,
    text: &str,
    out_mp3: &Path,
) -> Result<String, EditorError> {
    let auth = resolve_huimeng_auth();
    synthesize_text_to_mp3_with_auth(tools, &auth, provider, voice, text, out_mp3)
}

pub fn synthesize_text_to_mp3_with_auth(
    tools: &FfmpegTools,
    auth: &ResolvedHuimengAuth,
    provider: &str,
    voice: Option<&str>,
    text: &str,
    out_mp3: &Path,
) -> Result<String, EditorError> {
    let spoken = clean_spoken_text(text);
    if spoken.is_empty() {
        return Err(EditorError::invalid_input("配音文本不能为空"));
    }
    if let Some(parent) = out_mp3.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| EditorError::io_error(format!("创建配音目录失败: {e}")))?;
    }

    match provider {
        "system_tts" => {
            #[cfg(target_os = "macos")]
            {
                let voice_id = voice
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
                    .or_else(|| list_system_voices().into_iter().next().map(|v| v.voice_id))
                    .unwrap_or_else(|| "Tingting".to_string());
                let tmp_aiff = out_mp3.with_extension("aiff");
                let say_out = make_command(Path::new("/usr/bin/say"))
                    .args(["-v", &voice_id, "-o"])
                    .arg(dunce::simplified(&tmp_aiff))
                    .args(["--", &spoken])
                    .output()
                    .map_err(|e| EditorError::io_error(format!("调用系统语音引擎失败: {e}")))?;
                if !say_out.status.success() || !tmp_aiff.is_file() {
                    let _ = fs::remove_file(&tmp_aiff);
                    return Err(EditorError::io_error(format!(
                        "系统配音合成失败（音色 {voice_id}）: {}",
                        String::from_utf8_lossy(&say_out.stderr)
                    )));
                }
                let conv = transcode_to_standard_mp3(tools, &tmp_aiff, out_mp3);
                let _ = fs::remove_file(&tmp_aiff);
                conv?;
                Ok(voice_id)
            }
            #[cfg(target_os = "windows")]
            {
                let voice_id = voice
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("");
                let tmp_wav = out_mp3.with_extension("wav");
                let script = "Add-Type -AssemblyName System.Speech; $s = New-Object System.Speech.Synthesis.SpeechSynthesizer; if ($env:HM_TTS_VOICE) { try { $s.SelectVoice($env:HM_TTS_VOICE) } catch {} }; $s.SetOutputToWaveFile($env:HM_TTS_OUT); $s.Speak($env:HM_TTS_TEXT); $s.Dispose()";
                let ps_out = make_command(Path::new("powershell"))
                    .env("HM_TTS_TEXT", &spoken)
                    .env("HM_TTS_OUT", dunce::simplified(&tmp_wav))
                    .env("HM_TTS_VOICE", voice_id)
                    .args(["-NoProfile", "-Command", script])
                    .output()
                    .map_err(|e| EditorError::io_error(format!("调用 Windows 系统配音失败: {e}")))?;
                if !ps_out.status.success() || !tmp_wav.is_file() {
                    let _ = fs::remove_file(&tmp_wav);
                    return Err(EditorError::io_error("Windows 系统语音合成失败"));
                }
                let conv = transcode_to_standard_mp3(tools, &tmp_wav, out_mp3);
                let _ = fs::remove_file(&tmp_wav);
                conv?;
                Ok(if voice_id.is_empty() {
                    "SystemDefault".to_string()
                } else {
                    voice_id.to_string()
                })
            }
            #[cfg(not(any(target_os = "macos", target_os = "windows")))]
            {
                Err(EditorError::invalid_input("当前系统不支持内置 TTS，请使用云端配音"))
            }
        }
        "huimeng_cloud" => {
            if !auth.is_authenticated() {
                return Err(EditorError::new(
                    "UNAUTHORIZED",
                    401,
                    "未登录慧梦账号，请先在客户端登录或运行 huimeng login 授权",
                ));
            }
            let status = fetch_huimeng_cloud_status_with_auth(auth);
            if !status.available || status.models.is_empty() {
                return Err(EditorError::new(
                    "CLOUD_AUDIO_UNAVAILABLE",
                    412,
                    status.message,
                ));
            }
            let model = status
                .models
                .iter()
                .find(|m| m.is_default)
                .map(|m| m.model.clone())
                .unwrap_or_else(|| status.models[0].model.clone());
            let voice_id = voice
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .or_else(|| status.voices.first().map(|v| v.voice_id.clone()));

            let mut payload = json!({
                "model": model,
                "prompt": spoken,
            });
            if let Some(ref vid) = voice_id {
                payload["voice_id"] = json!(vid);
            }
            let post_path = match &auth.kind {
                HuimengAuthKind::AccountSession { .. } => "/api/v1/generate/audio/speech",
                HuimengAuthKind::CliApiKey => "/api/v1/open/generate/audio",
                HuimengAuthKind::None => unreachable!(),
            };
            let submit_resp =
                huimeng_json_request_sync(auth, "POST", post_path, Some(&payload), 30, None)?;
            if !(200..300).contains(&submit_resp.status) {
                return Err(EditorError::io_error("慧梦云端配音提交失败，请检查账号或余额状态"));
            }
            let submitted: Value = serde_json::from_str(&submit_resp.body)
                .map_err(|_| EditorError::io_error("解析慧梦云端任务回执失败"))?;
            let task_id = submitted["task_id"]
                .as_str()
                .ok_or_else(|| EditorError::io_error("慧梦云端未返回任务 ID"))?;

            let query_path = match &auth.kind {
                HuimengAuthKind::AccountSession { .. } => {
                    format!("/api/v1/generate/query/{task_id}")
                }
                HuimengAuthKind::CliApiKey => {
                    format!("/api/v1/open/generate/query/{task_id}")
                }
                HuimengAuthKind::None => unreachable!(),
            };
            let mut result_url: Option<String> = None;
            for _ in 0..45 {
                let qresp = huimeng_json_request_sync(auth, "GET", &query_path, None, 10, None)?;
                if !(200..300).contains(&qresp.status) {
                    return Err(EditorError::io_error("查询慧梦云端配音进度失败"));
                }
                let qv: Value = serde_json::from_str(&qresp.body).unwrap_or_default();
                let st = qv["status"].as_str().unwrap_or("").to_ascii_lowercase();
                if matches!(st.as_str(), "completed" | "success" | "succeeded") {
                    if let Some(u) = qv["result_url"].as_str().filter(|s| !s.trim().is_empty()) {
                        result_url = Some(u.to_string());
                        break;
                    }
                } else if matches!(st.as_str(), "failed" | "error" | "cancelled") {
                    return Err(EditorError::io_error("云端音频任务生成失败，请稍后重试"));
                }
                thread::sleep(Duration::from_secs(2));
            }
            let audio_url =
                result_url.ok_or_else(|| EditorError::io_error("等待云端配音生成超时"))?;
            let tmp_dl = out_mp3.with_extension("dl.audio");
            huimeng_download_to_file_sync(
                auth,
                &audio_url,
                &tmp_dl,
                Some(64 * 1024 * 1024),
                60,
                None,
            )?;
            let conv = transcode_to_standard_mp3(tools, &tmp_dl, out_mp3);
            let _ = fs::remove_file(&tmp_dl);
            conv?;
            Ok(voice_id.unwrap_or_else(|| model))
        }
        other => Err(EditorError::invalid_input(format!(
            "未知配音引擎: {other}（支持 system_tts / huimeng_cloud）"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    fn spawn_mock(
        handler: impl Fn(&str, &str) -> (u16, String) + Send + Sync + 'static,
    ) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_t = Arc::clone(&seen);
        let handler = Arc::new(handler);
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let mut buf = [0u8; 8192];
                let n = stream.read(&mut buf).unwrap_or(0);
                if n == 0 {
                    continue;
                }
                let raw = String::from_utf8_lossy(&buf[..n]).to_string();
                let first_line = raw.lines().next().unwrap_or("");
                let mut parts = first_line.split_whitespace();
                let method = parts.next().unwrap_or("GET");
                let target = parts.next().unwrap_or("/");
                seen_t.lock().unwrap().push(format!("{method} {target}"));
                let (code, body) = handler(method, target);
                let resp = format!(
                    "HTTP/1.1 {code} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        (format!("http://127.0.0.1:{port}"), seen)
    }

    #[test]
    fn parses_macos_say_voice_list_and_deduplicates() {
        let raw = r#"
Eddy (德语（德国）)       de_DE    # Hallo! Ich heiße Eddy.
Eddy (中文（中国大陆）)     zh_CN    # 你好！我叫Eddy。
Reed (中文（中国大陆）)     zh_CN    # 你好！我叫Reed。
Tingting (中文（中国大陆）) zh_CN    # 你好！我叫婷婷。
Tingting (中文（中国大陆）) zh_CN    # 你好！我叫婷婷。
Samantha             en_US    # Hello! My name is Samantha.
"#;
        let voices = parse_macos_say_voices(raw);
        let ids: Vec<&str> = voices.iter().map(|v| v.voice_id.as_str()).collect();
        // Deduplicated by voice_id, with Tingting + zh_CN prioritized before en_US.
        assert_eq!(ids, vec!["Tingting", "Eddy", "Reed", "Samantha"]);
        assert_eq!(voices[0].language, "zh_CN");
        assert_eq!(voices[3].language, "en_US");
    }

    #[test]
    fn rejects_removed_openai_tts_provider() {
        let tmp = tempfile::tempdir().unwrap();
        let tools = FfmpegTools {
            ffmpeg_bin: Path::new("ffmpeg").to_path_buf(),
            ffprobe_bin: Path::new("ffprobe").to_path_buf(),
            encoder: "libx264".into(),
        };
        let auth = ResolvedHuimengAuth {
            base_url: "https://tapxflow.com".into(),
            kind: HuimengAuthKind::None,
            bearer: None,
            session_path: None,
        };
        let err = synthesize_text_to_mp3_with_auth(
            &tools,
            &auth,
            "openai_tts",
            None,
            "你好",
            &tmp.path().join("out.mp3"),
        )
        .unwrap_err();
        assert_eq!(err.code, "INVALID_INPUT");
        assert!(err.message.contains("system_tts / huimeng_cloud"));
    }

    #[test]
    fn cloud_status_routes_account_jwt_handles_404_401_and_cli_key() {
        let (base_url, seen) = spawn_mock(|_m, target| {
            if target == "/api/v1/generate/audio/catalog" {
                return (
                    200,
                    json!({
                        "models": [{"model": "speech-1.0", "mode_name": "语音1.0", "is_default": true, "description": ""}]
                    })
                    .to_string(),
                );
            }
            if target == "/api/v1/open/generate/docs/audio" {
                return (
                    200,
                    json!({
                        "models": [{"model": "speech-1.0", "mode_name": "语音1.0", "is_default": true, "description": ""}]
                    })
                    .to_string(),
                );
            }
            if target == "/api/v1/generate/audio/voices?model=speech-1.0" {
                return (
                    200,
                    json!({"items": [{"voice_id": "v_acct", "name": "账号音色", "language": "zh"}]}).to_string(),
                );
            }
            if target == "/api/v1/open/generate/audio/voices?model=speech-1.0" {
                return (
                    200,
                    json!({"items": [{"voice_id": "v_cli", "name": "CLI音色", "language": "zh"}]}).to_string(),
                );
            }
            (404, "{}".into())
        });

        let acct_auth = ResolvedHuimengAuth {
            base_url: base_url.clone(),
            kind: HuimengAuthKind::AccountSession {
                username: "ruoshui".into(),
            },
            bearer: Some("jwt".into()),
            session_path: None,
        };
        let st_acct = fetch_huimeng_cloud_status_with_auth(&acct_auth);
        assert!(st_acct.available);
        assert_eq!(st_acct.auth_source, "account");
        assert_eq!(st_acct.account_username.as_deref(), Some("ruoshui"));
        assert_eq!(st_acct.voices[0].voice_id, "v_acct");
        assert!(st_acct.message.contains("账号 ruoshui"));

        seen.lock().unwrap().clear();
        let cli_auth = ResolvedHuimengAuth {
            base_url,
            kind: HuimengAuthKind::CliApiKey,
            bearer: Some("hm_sk_1".into()),
            session_path: None,
        };
        let st_cli = fetch_huimeng_cloud_status_with_auth(&cli_auth);
        assert!(st_cli.available);
        assert_eq!(st_cli.auth_source, "cli");
        assert_eq!(st_cli.voices[0].voice_id, "v_cli");
        assert!(st_cli.message.contains("CLI 授权"));
        let reqs = seen.lock().unwrap().clone();
        assert!(reqs.contains(&"GET /api/v1/open/generate/docs/audio".to_string()));
        assert!(reqs.contains(&"GET /api/v1/open/generate/audio/voices?model=speech-1.0".to_string()));

        // Account 404 must report unavailable instead of falling back to public /docs/audio.
        let (url_404, seen_404) = spawn_mock(|_m, _t| (404, "{}".into()));
        let auth_404 = ResolvedHuimengAuth {
            base_url: url_404,
            kind: HuimengAuthKind::AccountSession { username: "ruoshui".into() },
            bearer: Some("jwt".into()),
            session_path: None,
        };
        let st_404 = fetch_huimeng_cloud_status_with_auth(&auth_404);
        assert!(!st_404.available);
        assert!(st_404.message.contains("尚未开放账号直连配音接口"));
        assert_eq!(seen_404.lock().unwrap().len(), 1);

        // Account 401 must clear reported auth state.
        let (url_401, _) = spawn_mock(|_m, _t| (401, "{}".into()));
        let auth_401 = ResolvedHuimengAuth {
            base_url: url_401,
            kind: HuimengAuthKind::AccountSession { username: "ruoshui".into() },
            bearer: Some("jwt".into()),
            session_path: None,
        };
        let st_401 = fetch_huimeng_cloud_status_with_auth(&auth_401);
        assert!(!st_401.available);
        assert!(!st_401.has_api_key);
        assert_eq!(st_401.auth_source, "none");
        assert!(st_401.account_username.is_none());
    }
}
