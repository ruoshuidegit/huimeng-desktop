use std::fs;
use std::path::{Path, PathBuf};

use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::dubbing::{fetch_huimeng_cloud_status, probe_audio_file, synthesize_text_to_mp3};
use super::ffmpeg::{
    analyze_project_media, extract_light_audio, make_command, parse_silence_and_loudnorm,
    probe_media, resolve_ffmpeg_tools,
};
use super::graphics::extract_contact_sheets;
use super::model::{editor_data_root, init_project_from_media, EditorError};
use super::render::build_encoder_args;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MiniToolDescriptor {
    pub tool_id: String,
    pub name: String,
    pub subtitle: String,
    pub category: String,
    pub badge: String,
    pub requires_video: bool,
    pub cli_example: String,
}

pub fn toolbox_output_root() -> Result<PathBuf, EditorError> {
    Ok(editor_data_root()?.join("toolbox"))
}

pub fn list_mini_tools() -> Vec<MiniToolDescriptor> {
    vec![
        MiniToolDescriptor {
            tool_id: "extract_audio".to_string(),
            name: "音频提取".to_string(),
            subtitle: "从本地视频快速抽离高音质 MP3、无损 WAV 或 16kHz ASR 轻音频".to_string(),
            category: "audio".to_string(),
            badge: "MP3 / WAV".to_string(),
            requires_video: true,
            cli_example: "hm-edit tool run extract_audio --video <MP4> --mode hq_mp3".to_string(),
        },
        MiniToolDescriptor {
            tool_id: "normalize_lufs".to_string(),
            name: "响度规范化".to_string(),
            subtitle: "视频流无损直出拷贝 + EBU R128 一键对齐短剧响度（默认 -16 LUFS）".to_string(),
            category: "audio".to_string(),
            badge: "-16 LUFS".to_string(),
            requires_video: true,
            cli_example: "hm-edit tool run normalize_lufs --video <MP4> --target-lufs -16.0".to_string(),
        },
        MiniToolDescriptor {
            tool_id: "contact_sheet".to_string(),
            name: "9 宫格安全区抽帧".to_string(),
            subtitle: "按镜头中点生成带九宫格标尺的接触表大图，直接给 Agent 读图看穿帮".to_string(),
            category: "inspect".to_string(),
            badge: "Agent 看图".to_string(),
            requires_video: true,
            cli_example: "hm-edit tool run contact_sheet --video <MP4> --max-frames 16".to_string(),
        },
        MiniToolDescriptor {
            tool_id: "trim_clip".to_string(),
            name: "精准片段裁剪".to_string(),
            subtitle: "无需建工程，指定起止毫秒即可硬件加速裁切独立小片段".to_string(),
            category: "video".to_string(),
            badge: "硬件加速".to_string(),
            requires_video: true,
            cli_example: "hm-edit tool run trim_clip --video <MP4> --start-ms 1000 --end-ms 6500".to_string(),
        },
        MiniToolDescriptor {
            tool_id: "quick_tts".to_string(),
            name: "文本一键配音".to_string(),
            subtitle: "输入一句文案即刻合成独立 MP3 配音文件，支持离线或云端音色".to_string(),
            category: "audio".to_string(),
            badge: "零模型配音".to_string(),
            requires_video: false,
            cli_example: "hm-edit tool run quick_tts --provider system_tts --voice Tingting --text \"全剧高能反转\"".to_string(),
        },
    ]
}

fn time_stamp_token() -> String {
    Utc::now().format("%Y%m%d_%H%M%S_%3f").to_string()
}

fn sanitized_stem(path: &Path) -> String {
    let raw = path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("clip");
    let out: String = raw
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' || c as u32 >= 0x4e00 {
                c
            } else {
                '_'
            }
        })
        .take(32)
        .collect();
    if out.is_empty() {
        "clip".to_string()
    } else {
        out
    }
}

fn req_str<'a>(params: &'a Value, key: &str) -> Result<&'a str, EditorError> {
    params[key]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| EditorError::invalid_input(format!("缺少必填参数: {key}")))
}

fn opt_str<'a>(params: &'a Value, key: &str) -> Option<&'a str> {
    params[key].as_str().map(str::trim).filter(|s| !s.is_empty())
}

pub fn run_mini_tool(tool_id: &str, params: &Value) -> Result<Value, EditorError> {
    match tool_id.trim() {
        "extract_audio" => run_extract_audio(params),
        "normalize_lufs" => run_normalize_lufs(params),
        "contact_sheet" => run_contact_sheet(params),
        "trim_clip" => run_trim_clip(params),
        "quick_tts" => run_quick_tts(params),
        other => Err(EditorError::invalid_input(format!(
            "未知小工具 ID: {other}（可用: extract_audio, normalize_lufs, contact_sheet, trim_clip, quick_tts）"
        ))),
    }
}

fn run_extract_audio(params: &Value) -> Result<Value, EditorError> {
    let tools = resolve_ffmpeg_tools()?;
    let video_raw = req_str(params, "video_path")?;
    let video_path = Path::new(video_raw);
    let asset = probe_media(&tools, video_path)?;
    if !asset.has_audio {
        return Err(EditorError::invalid_input("该视频不包含音轨，无法提取音频"));
    }

    let mode = opt_str(params, "mode").unwrap_or("hq_mp3");
    let (ext, ff_args): (&str, Vec<&str>) = match mode {
        "asr_16k" => ("mp3", vec!["-vn", "-ac", "1", "-ar", "16000", "-b:a", "32k"]),
        "hq_mp3" => ("mp3", vec!["-vn", "-ac", "2", "-ar", "48000", "-b:a", "192k"]),
        "wav" => ("wav", vec!["-vn", "-ac", "2", "-ar", "48000", "-c:a", "pcm_s16le"]),
        other => {
            return Err(EditorError::invalid_input(format!(
                "不支持的导出模式: {other}（可选 asr_16k / hq_mp3 / wav）"
            )));
        }
    };

    let out_path = if let Some(custom) = opt_str(params, "output_path") {
        PathBuf::from(custom)
    } else {
        toolbox_output_root()?
            .join("audio")
            .join(format!("{}_{}_{}.{}", sanitized_stem(video_path), mode, time_stamp_token(), ext))
    };
    if let Some(parent) = out_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| EditorError::io_error(format!("创建工具输出目录失败: {e}")))?;
    }

    let clean_out = dunce::simplified(&out_path).to_path_buf();
    let size_bytes = if mode == "asr_16k" {
        let (_p, bytes) = extract_light_audio(&tools, video_path, &clean_out)?;
        bytes
    } else {
        let out = make_command(&tools.ffmpeg_bin)
            .args(["-y", "-hide_banner", "-loglevel", "error", "-i"])
            .arg(dunce::simplified(video_path))
            .args(&ff_args)
            .arg(&clean_out)
            .output()
            .map_err(|e| EditorError::io_error(format!("执行音频提取失败: {e}")))?;
        if !out.status.success() {
            return Err(EditorError::invalid_input(format!(
                "提取音频失败: {}",
                String::from_utf8_lossy(&out.stderr)
            )));
        }
        fs::metadata(&clean_out).map(|m| m.len()).unwrap_or(0)
    };

    let (duration_ms, _) = probe_audio_file(&tools, &clean_out).unwrap_or((asset.duration_ms, Vec::new()));
    Ok(json!({
        "tool_id": "extract_audio",
        "output_path": clean_out.display().to_string(),
        "mode": mode,
        "duration_ms": duration_ms,
        "size_bytes": size_bytes
    }))
}

fn measure_file_loudness(ffmpeg_bin: &Path, path: &Path, duration_ms: u64) -> (Option<f64>, Option<f64>) {
    let out = make_command(ffmpeg_bin)
        .args(["-hide_banner", "-i"])
        .arg(dunce::simplified(path))
        .args([
            "-vn",
            "-af",
            "loudnorm=I=-16:TP=-1.5:LRA=11:print_format=json",
            "-f",
            "null",
            "-",
        ])
        .output()
        .ok();
    if let Some(res) = out {
        let (_, lufs, tp) =
            parse_silence_and_loudnorm(&String::from_utf8_lossy(&res.stderr), duration_ms);
        (lufs, tp)
    } else {
        (None, None)
    }
}

fn run_normalize_lufs(params: &Value) -> Result<Value, EditorError> {
    let tools = resolve_ffmpeg_tools()?;
    let video_raw = req_str(params, "video_path")?;
    let video_path = Path::new(video_raw);
    let asset = probe_media(&tools, video_path)?;
    if !asset.has_audio {
        return Err(EditorError::invalid_input("该视频不包含音轨，无法做响度规范化"));
    }

    let target_lufs = params["target_lufs"]
        .as_f64()
        .unwrap_or(-16.0)
        .clamp(-30.0, -5.0);
    let (before_lufs, _) = measure_file_loudness(&tools.ffmpeg_bin, video_path, asset.duration_ms);

    let out_path = if let Some(custom) = opt_str(params, "output_path") {
        PathBuf::from(custom)
    } else {
        toolbox_output_root()?
            .join("loudness")
            .join(format!("{}_lufs_{}.mp4", sanitized_stem(video_path), time_stamp_token()))
    };
    if let Some(parent) = out_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| EditorError::io_error(format!("创建响度输出目录失败: {e}")))?;
    }
    let clean_out = dunce::simplified(&out_path).to_path_buf();
    let af = format!("loudnorm=I={target_lufs:.1}:TP=-1.5:LRA=11");

    let out = make_command(&tools.ffmpeg_bin)
        .args(["-y", "-hide_banner", "-loglevel", "error", "-i"])
        .arg(dunce::simplified(video_path))
        .args(["-c:v", "copy", "-af", &af, "-c:a", "aac", "-b:a", "192k", "-movflags", "+faststart"])
        .arg(&clean_out)
        .output()
        .map_err(|e| EditorError::io_error(format!("执行响度规范化失败: {e}")))?;
    if !out.status.success() {
        return Err(EditorError::io_error(format!(
            "响度规范化编码失败: {}",
            String::from_utf8_lossy(&out.stderr)
        )));
    }

    let size_bytes = fs::metadata(&clean_out).map(|m| m.len()).unwrap_or(0);
    let (after_lufs, after_tp) =
        measure_file_loudness(&tools.ffmpeg_bin, &clean_out, asset.duration_ms);

    Ok(json!({
        "tool_id": "normalize_lufs",
        "output_path": clean_out.display().to_string(),
        "target_lufs": target_lufs,
        "before_lufs": before_lufs,
        "after_lufs": after_lufs,
        "after_true_peak_dbtp": after_tp,
        "size_bytes": size_bytes
    }))
}

fn run_contact_sheet(params: &Value) -> Result<Value, EditorError> {
    let tools = resolve_ffmpeg_tools()?;
    let video_raw = req_str(params, "video_path")?;
    let video_path = Path::new(video_raw);
    let asset = probe_media(&tools, video_path)?;
    let max_frames = params["max_frames"].as_u64().unwrap_or(16).clamp(1, 36) as usize;

    let out_dir = if let Some(custom) = opt_str(params, "out_dir") {
        PathBuf::from(custom)
    } else {
        toolbox_output_root()?
            .join("contact_sheets")
            .join(format!("{}_{}", sanitized_stem(video_path), time_stamp_token()))
    };

    let mut temp_proj = init_project_from_media(None, asset);
    let summary = analyze_project_media(&tools, &mut temp_proj)?;
    let (sheets, _) = extract_contact_sheets(&tools, &temp_proj, &summary.shots, &out_dir, max_frames)?;
    let clean_dir = dunce::simplified(&out_dir).to_path_buf();

    Ok(json!({
        "tool_id": "contact_sheet",
        "out_dir": clean_dir.display().to_string(),
        "sheets": sheets
    }))
}

fn run_trim_clip(params: &Value) -> Result<Value, EditorError> {
    let tools = resolve_ffmpeg_tools()?;
    let video_raw = req_str(params, "video_path")?;
    let video_path = Path::new(video_raw);
    let asset = probe_media(&tools, video_path)?;

    let start_ms = params["start_ms"].as_u64().unwrap_or(0);
    let raw_end_ms = params["end_ms"]
        .as_u64()
        .ok_or_else(|| EditorError::invalid_input("缺少必填参数: end_ms"))?;
    if start_ms >= asset.duration_ms {
        return Err(EditorError::invalid_input(format!(
            "开始时间 ({start_ms}ms) 超过视频总时长 ({}ms)",
            asset.duration_ms
        )));
    }
    let end_ms = raw_end_ms.min(asset.duration_ms);
    if end_ms <= start_ms + 40 {
        return Err(EditorError::invalid_input(
            "裁剪区间至少需要 40ms（end_ms 必须大于 start_ms）",
        ));
    }

    let out_path = if let Some(custom) = opt_str(params, "output_path") {
        PathBuf::from(custom)
    } else {
        toolbox_output_root()?
            .join("trim")
            .join(format!("{}_trim_{}.mp4", sanitized_stem(video_path), time_stamp_token()))
    };
    if let Some(parent) = out_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| EditorError::io_error(format!("创建裁剪输出目录失败: {e}")))?;
    }
    let clean_out = dunce::simplified(&out_path).to_path_buf();

    let start_s = format!("{:.3}", start_ms as f64 / 1000.0);
    let end_s = format!("{:.3}", end_ms as f64 / 1000.0);

    let try_trim = |enc: &str| -> Result<(), String> {
        let mut cmd = make_command(&tools.ffmpeg_bin);
        cmd.args([
            "-y",
            "-hide_banner",
            "-loglevel",
            "error",
            "-ss",
            &start_s,
            "-to",
            &end_s,
            "-i",
        ])
        .arg(dunce::simplified(video_path))
        .args(build_encoder_args(enc));
        if asset.has_audio {
            cmd.args(["-c:a", "aac", "-b:a", "192k"]);
        } else {
            cmd.arg("-an");
        }
        cmd.args(["-movflags", "+faststart"]).arg(&clean_out);
        let out = cmd
            .output()
            .map_err(|e| format!("启动 FFmpeg 裁剪失败: {e}"))?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
        }
        Ok(())
    };

    let mut encoder_used = tools.encoder.clone();
    if let Err(primary_err) = try_trim(&encoder_used) {
        if encoder_used != "libx264" {
            encoder_used = "libx264".to_string();
            try_trim(&encoder_used).map_err(|fallback_err| {
                EditorError::io_error(format!(
                    "硬件裁剪失败 ({primary_err})，软件回退也失败: {fallback_err}"
                ))
            })?;
        } else {
            return Err(EditorError::io_error(format!("裁剪视频失败: {primary_err}")));
        }
    }

    let size_bytes = fs::metadata(&clean_out).map(|m| m.len()).unwrap_or(0);
    let trimmed = probe_media(&tools, &clean_out)?;
    Ok(json!({
        "tool_id": "trim_clip",
        "output_path": clean_out.display().to_string(),
        "start_ms": start_ms,
        "end_ms": end_ms,
        "duration_ms": trimmed.duration_ms,
        "encoder_used": encoder_used,
        "size_bytes": size_bytes
    }))
}

fn run_quick_tts(params: &Value) -> Result<Value, EditorError> {
    let tools = resolve_ffmpeg_tools()?;
    let text = req_str(params, "text")?;
    let provider = opt_str(params, "provider")
        .map(ToString::to_string)
        .unwrap_or_else(|| {
            let st = fetch_huimeng_cloud_status();
            if st.available && st.has_api_key {
                "huimeng_cloud".to_string()
            } else {
                "system_tts".to_string()
            }
        });
    let voice = opt_str(params, "voice");
    let out_path = if let Some(custom) = opt_str(params, "output_path") {
        PathBuf::from(custom)
    } else {
        toolbox_output_root()?
            .join("tts")
            .join(format!("tts_{}.mp3", time_stamp_token()))
    };
    let clean_out = dunce::simplified(&out_path).to_path_buf();
    let used_voice = synthesize_text_to_mp3(&tools, &provider, voice, text, &clean_out)?;
    let (duration_ms, _) = probe_audio_file(&tools, &clean_out)?;
    let size_bytes = fs::metadata(&clean_out).map(|m| m.len()).unwrap_or(0);

    Ok(json!({
        "tool_id": "quick_tts",
        "output_path": clean_out.display().to_string(),
        "provider": provider,
        "voice": used_voice,
        "duration_ms": duration_ms,
        "size_bytes": size_bytes
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_list_contains_all_builtin_tools_and_rejects_unknown_id() {
        let tools = list_mini_tools();
        let ids: Vec<&str> = tools.iter().map(|t| t.tool_id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "extract_audio",
                "normalize_lufs",
                "contact_sheet",
                "trim_clip",
                "quick_tts"
            ]
        );
        let err = run_mini_tool("nonexistent_tool", &json!({})).unwrap_err();
        assert_eq!(err.code, "INVALID_INPUT");
    }
}
