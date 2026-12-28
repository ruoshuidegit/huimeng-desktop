use std::collections::{HashMap, VecDeque};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{LazyLock, Mutex};

use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::draft::{merge_intervals, overlaps_speech};
use super::model::{
    default_archive_dir, editor_data_root, now_iso, stable_uuid, AnalysisSummary, AuditFinding,
    EditorError, FindingKind, MediaAsset, ProjectFile, ShotSegment, SubtitleCue, TrackClip,
    TypoHint,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FfmpegTools {
    pub ffmpeg_bin: PathBuf,
    pub ffprobe_bin: PathBuf,
    pub encoder: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoctorReport {
    pub ready: bool,
    pub ffmpeg_found: bool,
    pub ffprobe_found: bool,
    pub ffmpeg_path: Option<String>,
    pub ffprobe_path: Option<String>,
    pub encoder: Option<String>,
    pub jianying_draft_root: Option<String>,
    pub jianying_root_exists: bool,
    pub archive_dir: Option<String>,
    pub gui_session_alive: bool,
    pub gui_port: Option<u16>,
    pub message: String,
}

#[cfg(target_os = "windows")]
pub fn make_command(program: &Path) -> Command {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x08000000;
    let mut cmd = Command::new(program);
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd
}

#[cfg(not(target_os = "windows"))]
pub fn make_command(program: &Path) -> Command {
    Command::new(program)
}

fn exe_name(base: &str) -> String {
    #[cfg(target_os = "windows")]
    {
        format!("{base}.exe")
    }
    #[cfg(not(target_os = "windows"))]
    {
        base.to_string()
    }
}

mod manifest {
    include!(concat!(env!("OUT_DIR"), "/ffmpeg_manifest.rs"));
}

fn expected_bundled_sha256(base: &str) -> Option<&'static str> {
    match base {
        "ffmpeg" => manifest::BUNDLED_FFMPEG_SHA256,
        "ffprobe" => manifest::BUNDLED_FFPROBE_SHA256,
        _ => None,
    }
}

fn file_sha256_hex(path: &Path) -> Result<String, EditorError> {
    let mut file = File::open(path)
        .map_err(|e| EditorError::io_error(format!("无法读取媒体引擎文件: {e}")))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65_536];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| EditorError::io_error(format!("校验媒体引擎哈希失败: {e}")))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

fn verify_binary_sha256(path: &Path, expected_hex: &str) -> Result<(), EditorError> {
    let canonical = fs::canonicalize(path)
        .map_err(|_| EditorError::new("BINARY_INTEGRITY_FAILED", 403, "内嵌媒体引擎不可用，请重新安装官方版本"))?;
    let meta = fs::metadata(&canonical)
        .map_err(|_| EditorError::new("BINARY_INTEGRITY_FAILED", 403, "内嵌媒体引擎不可用，请重新安装官方版本"))?;
    let mtime_nanos = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let cache_key = (canonical.clone(), meta.len(), mtime_nanos);

    static HASH_CACHE: Mutex<Option<HashMap<(PathBuf, u64, u128), String>>> = Mutex::new(None);
    let actual_hex = {
        let mut guard = HASH_CACHE
            .lock()
            .map_err(|_| EditorError::io_error("无法锁定媒体引擎校验缓存"))?;
        let map = guard.get_or_insert_with(HashMap::new);
        if let Some(cached) = map.get(&cache_key) {
            cached.clone()
        } else {
            if map.len() >= 64 {
                map.clear();
            }
            let computed = file_sha256_hex(&canonical)?;
            map.insert(cache_key, computed.clone());
            computed
        }
    };

    if actual_hex.eq_ignore_ascii_case(expected_hex) {
        Ok(())
    } else {
        Err(EditorError::new(
            "BINARY_INTEGRITY_FAILED",
            403,
            "内嵌媒体引擎校验失败，请重新安装官方版本",
        ))
    }
}

fn bundled_candidates_from_exe(exe_path: &Path, name: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(parent) = exe_path.parent() {
        let clean = dunce::simplified(parent).to_path_buf();
        out.push(clean.join("bin").join(name));
        out.push(clean.join("resources").join("bin").join(name));
        if let Some(contents) = clean.parent() {
            out.push(contents.join("Resources").join("bin").join(name));
        }
        out.push(clean.join(name));
    }
    out
}

fn bundled_roots_from_exe(exe_path: &Path) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(parent) = exe_path.parent() {
        let clean = dunce::simplified(parent);
        if let Ok(c) = fs::canonicalize(clean) {
            roots.push(c);
        }
        if let Some(contents) = clean.parent() {
            let res = contents.join("Resources");
            if let Ok(c) = fs::canonicalize(res) {
                roots.push(c);
            }
        }
    }
    roots
}

fn select_binary_candidate(
    bundled: &[PathBuf],
    allowed_bundled_roots: &[PathBuf],
    system: &[PathBuf],
    user_writable: &[PathBuf],
    commercial: bool,
    expected_sha256: Option<&str>,
) -> Result<Option<PathBuf>, EditorError> {
    for c in bundled {
        if c.is_file() {
            let canonical = fs::canonicalize(c).map_err(|_| {
                EditorError::new(
                    "BINARY_INTEGRITY_FAILED",
                    403,
                    "内嵌媒体引擎路径异常，请重新安装官方版本",
                )
            })?;
            // 阻断安装目录内指向外部位置的软链接劫持。
            if !allowed_bundled_roots.is_empty()
                && !allowed_bundled_roots.iter().any(|root| canonical.starts_with(root))
            {
                return Err(EditorError::new(
                    "BINARY_INTEGRITY_FAILED",
                    403,
                    "内嵌媒体引擎指向非受信任目录，已拒绝执行",
                ));
            }
            if let Some(hash) = expected_sha256 {
                verify_binary_sha256(&canonical, hash)?;
            }
            return Ok(Some(dunce::simplified(&canonical).to_path_buf()));
        }
    }
    // 商业发行包若已锁定内嵌哈希清单，严禁回退 PATH 或用户可写目录。
    if commercial && expected_sha256.is_some() {
        return Err(EditorError::new(
            "BINARY_INTEGRITY_FAILED",
            403,
            "缺少经过校验的内嵌媒体引擎，请重新安装官方版本",
        ));
    }
    for c in system {
        if c.is_file() {
            return Ok(Some(dunce::simplified(c).to_path_buf()));
        }
    }
    if !commercial {
        for c in user_writable {
            if c.is_file() {
                return Ok(Some(dunce::simplified(c).to_path_buf()));
            }
        }
    }
    Ok(None)
}

fn resolve_binary_checked(base: &str) -> Result<PathBuf, EditorError> {
    let name = exe_name(base);
    let exe_opt = std::env::current_exe().ok();
    let bundled = exe_opt
        .as_deref()
        .map(|exe| bundled_candidates_from_exe(exe, &name))
        .unwrap_or_default();
    let allowed_roots = exe_opt
        .as_deref()
        .map(bundled_roots_from_exe)
        .unwrap_or_default();

    let mut system = Vec::new();
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            system.push(dir.join(&name));
        }
    }
    #[cfg(target_os = "macos")]
    for extra in ["/opt/homebrew/bin", "/usr/local/bin"] {
        system.push(Path::new(extra).join(&name));
    }

    let mut user_writable = Vec::new();
    if let Ok(root) = editor_data_root() {
        user_writable.push(root.join("bin").join(&name));
    }

    let commercial = cfg!(feature = "commercial-gui");
    let expected = expected_bundled_sha256(base);
    let missing_msg = if base == "ffmpeg" {
        if commercial {
            "未检测到受支持的 ffmpeg，请重新安装官方客户端或使用系统预装版本"
        } else {
            "未检测到 ffmpeg，请先安装 ffmpeg（macOS 可运行 brew install ffmpeg，Windows 请将其加入 PATH 或放入 ~/.huimeng/editor/bin）"
        }
    } else {
        "未检测到 ffprobe，请确认与 ffmpeg 配套安装"
    };
    select_binary_candidate(&bundled, &allowed_roots, &system, &user_writable, commercial, expected)?
        .ok_or_else(|| EditorError::ffmpeg_missing(missing_msg))
}

fn resolve_binary(base: &str) -> Option<PathBuf> {
    resolve_binary_checked(base).ok()
}

pub fn detect_video_encoder(ffmpeg_bin: &Path) -> String {
    let Ok(output) = make_command(ffmpeg_bin)
        .args(["-hide_banner", "-encoders"])
        .output()
    else {
        return "libx264".to_string();
    };
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    #[cfg(target_os = "macos")]
    let candidates = ["h264_videotoolbox", "libx264"];
    #[cfg(target_os = "windows")]
    let candidates = ["h264_nvenc", "h264_qsv", "h264_amf", "libx264"];
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let candidates = ["h264_nvenc", "h264_vaapi", "libx264"];

    for enc in candidates {
        if text.lines().any(|l| l.contains(enc)) {
            return enc.to_string();
        }
    }
    "libx264".to_string()
}

/// 解析 `ffmpeg -version` 首行以决定复杂滤镜脚本参数：
/// FFmpeg 7.0+ 支持 `-/filter_complex <path>`，FFmpeg 9.0+ 已移除旧选项 `-filter_complex_script`；
/// 6.x 及更早版本回退 `-filter_complex_script`。
pub(crate) fn select_filter_complex_script_flag_from_version(version_output: &str) -> &'static str {
    let first_line = version_output.lines().next().unwrap_or("").trim();
    if let Some(rest) = first_line.strip_prefix("ffmpeg version ") {
        let token = rest.split_whitespace().next().unwrap_or("");
        let without_epoch = token.split_once(':').map(|(_, rhs)| rhs).unwrap_or(token);
        let cleaned = without_epoch.trim_start_matches(['n', 'v', 'V']);
        if let Some(major_str) = cleaned.split(['.', '-', '_']).next() {
            if let Ok(major) = major_str.parse::<u32>() {
                return if major >= 7 {
                    "-/filter_complex"
                } else {
                    "-filter_complex_script"
                };
            }
        }
        if token.starts_with("N-") {
            return "-/filter_complex";
        }
    }
    "-/filter_complex"
}

/// 返回当前 `ffmpeg_bin` 兼容的复杂滤镜脚本参数（按二进制指纹缓存）。
pub fn filter_complex_script_flag(ffmpeg_bin: &Path) -> &'static str {
    static FLAG_CACHE: Mutex<Option<(PathBuf, super::av_sync::Stamp, &'static str)>> =
        Mutex::new(None);
    if let Ok(stamp) = super::av_sync::stamp(ffmpeg_bin) {
        if let Ok(guard) = FLAG_CACHE.lock() {
            if let Some((path, saved_stamp, flag)) = guard.as_ref() {
                if path == ffmpeg_bin && *saved_stamp == stamp {
                    return *flag;
                }
            }
        }
        let flag = make_command(ffmpeg_bin)
            .args(["-hide_banner", "-version"])
            .output()
            .ok()
            .map(|out| {
                let text = String::from_utf8_lossy(&out.stdout);
                select_filter_complex_script_flag_from_version(&text)
            })
            .unwrap_or("-/filter_complex");
        if let Ok(mut guard) = FLAG_CACHE.lock() {
            *guard = Some((ffmpeg_bin.to_path_buf(), stamp, flag));
        }
        return flag;
    }
    "-/filter_complex"
}

pub fn resolve_ffmpeg_tools() -> Result<FfmpegTools, EditorError> {
    let ffmpeg_bin = resolve_binary_checked("ffmpeg")?;
    let ffprobe_bin = resolve_binary_checked("ffprobe")?;
    static ENCODER: Mutex<Option<(PathBuf, super::av_sync::Stamp, String)>> = Mutex::new(None);
    let mut saved = ENCODER.lock().map_err(|_| EditorError::io_error("无法核对本机编码器"))?;
    let stamp = super::av_sync::stamp(&ffmpeg_bin)?;
    let encoder = match saved.as_ref() {
        Some((path, version, value)) if path == &ffmpeg_bin && *version == stamp => value.clone(),
        _ => {
            let value = detect_video_encoder(&ffmpeg_bin);
            *saved = Some((ffmpeg_bin.clone(),stamp,value.clone()));
            value
        }
    };
    Ok(FfmpegTools {
        ffmpeg_bin,
        ffprobe_bin,
        encoder,
    })
}

pub fn compute_sha256_prefix(path: &Path) -> Result<(u64, String), EditorError> {
    let meta = fs::metadata(path)
        .map_err(|err| EditorError::io_error(format!("无法读取媒体信息 {}: {err}", path.display())))?;
    let mut file = File::open(path)
        .map_err(|err| EditorError::io_error(format!("无法打开媒体文件 {}: {err}", path.display())))?;
    let mut buf = vec![0u8; 65_536];
    let n = file
        .read(&mut buf)
        .map_err(|err| EditorError::io_error(format!("读取媒体头失败: {err}")))?;
    let mut hasher = Sha256::new();
    hasher.update(&buf[..n]);
    hasher.update(meta.len().to_le_bytes());
    let digest = hasher.finalize();
    Ok((meta.len(), hex::encode(&digest[..12])))
}

fn parse_fps(raw: Option<&str>) -> f64 {
    let Some(s) = raw else {
        return 30.0;
    };
    let s = s.trim();
    if let Some((num, den)) = s.split_once('/') {
        let n: f64 = num.parse().unwrap_or(30.0);
        let d: f64 = den.parse().unwrap_or(1.0);
        if d > 0.0 && n > 0.0 {
            return (n / d * 1000.0).round() / 1000.0;
        }
    }
    s.parse::<f64>().ok().filter(|v| *v > 0.0).unwrap_or(30.0)
}

pub fn probe_media(tools: &FfmpegTools, path: &Path) -> Result<MediaAsset, EditorError> {
    let clean = dunce::simplified(path);
    if !clean.is_file() {
        return Err(EditorError::not_found(format!(
            "媒体文件不存在: {}",
            clean.display()
        )));
    }
    let (size_bytes, sha256_prefix) = compute_sha256_prefix(clean)?;

    let out = make_command(&tools.ffprobe_bin)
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
        .map_err(|err| EditorError::io_error(format!("执行 ffprobe 失败: {err}")))?;

    if !out.status.success() {
        return Err(EditorError::invalid_input(format!(
            "ffprobe 无法解析媒体 {}: {}",
            clean.display(),
            String::from_utf8_lossy(&out.stderr)
        )));
    }

    let json: serde_json::Value = serde_json::from_slice(&out.stdout)
        .map_err(|err| EditorError::invalid_input(format!("解析 ffprobe JSON 失败: {err}")))?;

    let streams = json["streams"].as_array().cloned().unwrap_or_default();
    let video_stream = streams
        .iter()
        .find(|s| s["codec_type"].as_str() == Some("video"))
        .ok_or_else(|| EditorError::invalid_input("媒体文件中不包含视频流"))?;
    let has_audio = streams
        .iter()
        .any(|s| s["codec_type"].as_str() == Some("audio"));

    let width = video_stream["width"].as_u64().unwrap_or(1080) as u32;
    let height = video_stream["height"].as_u64().unwrap_or(1920) as u32;
    let fps = parse_fps(
        video_stream["avg_frame_rate"]
            .as_str()
            .filter(|s| *s != "0/0")
            .or_else(|| video_stream["r_frame_rate"].as_str()),
    );

    let duration_sec = json["format"]["duration"]
        .as_str()
        .and_then(|s| s.parse::<f64>().ok())
        .or_else(|| {
            video_stream["duration"]
                .as_str()
                .and_then(|s| s.parse::<f64>().ok())
        })
        .unwrap_or(0.0);
    let duration_ms = (duration_sec * 1000.0).round().max(100.0) as u64;
    let canonical_path = fs::canonicalize(clean)
        .map(|p| dunce::simplified(&p).display().to_string())
        .unwrap_or_else(|_| clean.display().to_string());

    Ok(MediaAsset {
        media_id: format!("m_{}", &sha256_prefix[..12]),
        path: canonical_path,
        duration_ms,
        width,
        height,
        fps,
        has_audio,
        size_bytes,
        sha256_prefix,
        preview: None,
    })
}

pub fn compute_waveform_peaks(samples: &[i16], bars: usize) -> Vec<f32> {
    if samples.is_empty() || bars == 0 {
        return Vec::new();
    }
    let len = samples.len();
    let mut rms_vals = Vec::with_capacity(bars);
    let mut max_rms = 0.0f64;

    for i in 0..bars {
        let start = (i * len) / bars;
        let end = (((i + 1) * len) / bars).max(start + 1).min(len);
        let slice = &samples[start..end];
        let sum_sq: f64 = slice
            .iter()
            .map(|&s| {
                let v = (s as f64) / 32768.0;
                v * v
            })
            .sum();
        let rms = (sum_sq / (slice.len().max(1) as f64)).sqrt();
        if rms > max_rms {
            max_rms = rms;
        }
        rms_vals.push(rms);
    }

    if max_rms <= 1e-6 {
        return vec![0.04; bars];
    }

    rms_vals
        .into_iter()
        .map(|r| {
            let norm = (r / max_rms).clamp(0.04, 1.0) as f32;
            (norm * 1000.0).round() / 1000.0
        })
        .collect()
}

/// Lazily generate and cache poster frame, 16-tile filmstrip sprite, and normalized audio waveform.
pub fn ensure_preview_assets(
    tools: &FfmpegTools,
    project: &mut ProjectFile,
    cache_dir: &Path,
) -> bool {
    const FILMSTRIP_FRAMES: usize = 16;
    const WAVEFORM_BARS: usize = 160;
    let mut changed = false;

    for asset in &mut project.source_media {
        let media_path = Path::new(&asset.path);
        if !media_path.is_file() {
            continue;
        }

        let mut preview = asset.preview.clone().unwrap_or_default();
        let has_poster = preview
            .poster_path
            .as_deref()
            .is_some_and(|p| Path::new(p).is_file());
        let has_filmstrip = preview
            .filmstrip_path
            .as_deref()
            .is_some_and(|p| Path::new(p).is_file())
            && preview.filmstrip_frames > 0;
        let has_waveform = !asset.has_audio || !preview.waveform_peaks.is_empty();

        if has_poster && has_filmstrip && has_waveform {
            continue;
        }

        let out_dir = cache_dir.join("preview").join(&asset.media_id);
        if fs::create_dir_all(&out_dir).is_err() {
            continue;
        }

        if !has_poster {
            let poster_path = out_dir.join("poster.jpg");
            let poster_sec = if asset.duration_ms < 400 {
                0.0
            } else {
                ((asset.duration_ms as f64 * 0.10) / 1000.0)
                    .min(1.5)
                    .max(0.0)
            };
            let ss_arg = format!("{poster_sec:.3}");
            let status = make_command(&tools.ffmpeg_bin)
                .args(["-y", "-hide_banner", "-loglevel", "error", "-ss", &ss_arg, "-i"])
                .arg(dunce::simplified(media_path))
                .args(["-frames:v", "1", "-vf", "scale=640:-2", "-q:v", "4"])
                .arg(dunce::simplified(&poster_path))
                .status();
            if status.is_ok_and(|s| s.success())
                && fs::metadata(&poster_path).is_ok_and(|m| m.len() > 0)
            {
                preview.poster_path =
                    Some(dunce::simplified(&poster_path).display().to_string());
                changed = true;
            }
        }

        if !has_filmstrip {
            let filmstrip_path = out_dir.join("filmstrip.jpg");
            let dur_sec = (asset.duration_ms as f64 / 1000.0).max(0.5);
            let fps_val = (FILMSTRIP_FRAMES as f64 + 0.4) / dur_sec;
            let vf = format!("fps={fps_val:.4},scale=160:-2,tile={FILMSTRIP_FRAMES}x1");
            let status = make_command(&tools.ffmpeg_bin)
                .args(["-y", "-hide_banner", "-loglevel", "error", "-i"])
                .arg(dunce::simplified(media_path))
                .args(["-an", "-vf", &vf, "-frames:v", "1", "-q:v", "6"])
                .arg(dunce::simplified(&filmstrip_path))
                .status();
            if status.is_ok_and(|s| s.success())
                && fs::metadata(&filmstrip_path).is_ok_and(|m| m.len() > 0)
            {
                preview.filmstrip_path =
                    Some(dunce::simplified(&filmstrip_path).display().to_string());
                preview.filmstrip_frames = FILMSTRIP_FRAMES;
                changed = true;
            }
        }

        if !has_waveform && asset.has_audio {
            if let Ok(out) = make_command(&tools.ffmpeg_bin)
                .args(["-hide_banner", "-loglevel", "error", "-i"])
                .arg(dunce::simplified(media_path))
                .args(["-vn", "-ac", "1", "-ar", "4000", "-f", "s16le", "pipe:1"])
                .output()
            {
                if out.status.success() && out.stdout.len() >= 2 {
                    let samples: Vec<i16> = out
                        .stdout
                        .chunks_exact(2)
                        .map(|c| i16::from_le_bytes([c[0], c[1]]))
                        .collect();
                    let peaks = compute_waveform_peaks(&samples, WAVEFORM_BARS);
                    if !peaks.is_empty() {
                        preview.waveform_peaks = peaks;
                        changed = true;
                    }
                }
            }
        }

        asset.preview = Some(preview);
    }

    changed
}

fn sec_to_ms(sec_str: &str) -> Option<u64> {
    sec_str
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v >= 0.0)
        .map(|v| (v * 1000.0).round() as u64)
}

pub fn parse_scene_cuts(stderr: &str, duration_ms: u64) -> Vec<ShotSegment> {
    let re = Regex::new(r"pts_time:([0-9]+(?:\.[0-9]+)?)").unwrap();
    let cuts = re.captures_iter(stderr).filter_map(|cap| sec_to_ms(&cap[1])).collect();
    shots_from_cuts(cuts, duration_ms)
}

fn shots_from_cuts(mut cuts: Vec<u64>, duration_ms: u64) -> Vec<ShotSegment> {
    cuts.retain(|&ms| ms >= 40 && ms <= duration_ms.saturating_sub(40));
    cuts.sort_unstable();
    cuts.dedup();

    let mut boundaries = Vec::with_capacity(cuts.len() + 2);
    boundaries.push(0);
    boundaries.extend(cuts);
    boundaries.push(duration_ms);

    let mut shots = Vec::new();
    for (idx, win) in boundaries.windows(2).enumerate() {
        let start_ms = win[0];
        let end_ms = win[1];
        if end_ms <= start_ms {
            continue;
        }
        let dur = end_ms - start_ms;
        shots.push(ShotSegment {
            shot_index: idx + 1,
            start_ms,
            end_ms,
            duration_ms: dur,
            mid_ms: start_ms + dur / 2,
        });
    }
    if shots.is_empty() {
        shots.push(ShotSegment {
            shot_index: 1,
            start_ms: 0,
            end_ms: duration_ms,
            duration_ms,
            mid_ms: duration_ms / 2,
        });
    }
    shots
}

pub fn parse_black_intervals(stderr: &str) -> Vec<(u64, u64)> {
    let re = Regex::new(r"black_start:([0-9]+(?:\.[0-9]+)?)\s+black_end:([0-9]+(?:\.[0-9]+)?)")
        .unwrap();
    re.captures_iter(stderr)
        .filter_map(|cap| Some((sec_to_ms(&cap[1])?, sec_to_ms(&cap[2])?)))
        .filter(|(s, e)| e > s)
        .collect()
}

pub fn parse_freeze_intervals(stderr: &str, duration_ms: u64) -> Vec<(u64, u64)> {
    let start_re = Regex::new(r"freeze_start:\s*([0-9]+(?:\.[0-9]+)?)").unwrap();
    let end_re = Regex::new(r"freeze_end:\s*([0-9]+(?:\.[0-9]+)?)").unwrap();
    let mut intervals = Vec::new();
    let mut open_start: Option<u64> = None;

    for line in stderr.lines() {
        if let Some(cap) = start_re.captures(line) {
            open_start = sec_to_ms(&cap[1]);
        } else if let Some(cap) = end_re.captures(line) {
            if let (Some(s), Some(e)) = (open_start.take(), sec_to_ms(&cap[1])) {
                if e > s {
                    intervals.push((s, e));
                }
            }
        }
    }
    if let Some(s) = open_start {
        if duration_ms > s + 450 {
            intervals.push((s, duration_ms));
        }
    }
    intervals
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LoudnormStats {
    pub input_i: f64,
    pub input_tp: f64,
    pub input_lra: f64,
    pub input_thresh: f64,
    pub target_offset: f64,
}

/// 解析 FFmpeg `loudnorm=print_format=json` 测量结果；静音（<= -60 LUFS）或非有限值返回 None。
pub fn parse_loudnorm_stats(stderr: &str) -> Option<LoudnormStats> {
    let start_idx = stderr.rfind('{')?;
    let end_rel = stderr[start_idx..].find('}')?;
    let candidate = &stderr[start_idx..=start_idx + end_rel];
    let val = serde_json::from_str::<serde_json::Value>(candidate).ok()?;
    let read = |key: &str| -> Option<f64> {
        val[key]
            .as_str()
            .and_then(|s| s.parse::<f64>().ok())
            .or_else(|| val[key].as_f64())
            .filter(|v| v.is_finite())
    };
    let input_i = read("input_i")?;
    if input_i <= -60.0 {
        return None;
    }
    Some(LoudnormStats {
        input_i,
        input_tp: read("input_tp")?,
        input_lra: read("input_lra")?,
        input_thresh: read("input_thresh")?,
        target_offset: read("target_offset")?,
    })
}

pub fn parse_silence_and_loudnorm(
    stderr: &str,
    duration_ms: u64,
) -> (Vec<(u64, u64)>, Option<f64>, Option<f64>) {
    let s_re = Regex::new(r"silence_start:\s*([0-9]+(?:\.[0-9]+)?)").unwrap();
    let e_re = Regex::new(r"silence_end:\s*([0-9]+(?:\.[0-9]+)?)").unwrap();
    let mut silences = Vec::new();
    let mut open_start: Option<u64> = None;

    for line in stderr.lines() {
        if let Some(cap) = s_re.captures(line) {
            open_start = sec_to_ms(&cap[1]);
        } else if let Some(cap) = e_re.captures(line) {
            if let (Some(s), Some(e)) = (open_start.take(), sec_to_ms(&cap[1])) {
                if e > s {
                    silences.push((s, e));
                }
            }
        }
    }
    if let Some(s) = open_start {
        if duration_ms > s + 300 {
            silences.push((s, duration_ms));
        }
    }
    let silences = merge_intervals(silences);

    // Parse loudnorm JSON block printed near EOF.
    let mut lufs = None;
    let mut tp = None;
    if let Some(start_idx) = stderr.rfind('{') {
        if let Some(end_rel) = stderr[start_idx..].find('}') {
            let candidate = &stderr[start_idx..=start_idx + end_rel];
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(candidate) {
                lufs = val["input_i"]
                    .as_str()
                    .and_then(|s| s.parse::<f64>().ok())
                    .filter(|v| v.is_finite());
                tp = val["input_tp"]
                    .as_str()
                    .and_then(|s| s.parse::<f64>().ok())
                    .filter(|v| v.is_finite());
            }
        }
    }

    (silences, lufs, tp)
}

pub fn invert_intervals(silences: &[(u64, u64)], duration_ms: u64) -> Vec<(u64, u64)> {
    if duration_ms == 0 {
        return Vec::new();
    }
    let mut active = Vec::new();
    let mut cursor = 0u64;
    for &(s, e) in silences {
        let s = s.min(duration_ms);
        let e = e.min(duration_ms);
        if s > cursor {
            active.push((cursor, s));
        }
        cursor = cursor.max(e);
    }
    if cursor < duration_ms {
        active.push((cursor, duration_ms));
    }
    active
}

fn to_timeline_offset_ms(local_src_ms: u64, clip: &TrackClip) -> u64 {
    let tl_rel = ((local_src_ms as f64) / clip.speed.max(0.1)).round() as u64;
    clip.start_ms.saturating_add(tl_rel.min(clip.duration_ms))
}

// 全片仅保留六张低分辨率邻帧，在相同色阶上比较硬切和局部运动。
const CUT_WIDTH: usize = 96;
const CUT_HEIGHT: usize = 54;
const CUT_BYTES: usize = CUT_WIDTH * CUT_HEIGHT * 3;

struct CutFrame {
    rgb: Vec<u8>,
    delta: f64,
}

fn frame_delta(a: &[u8], b: &[u8]) -> f64 {
    a.iter()
        .zip(b)
        .map(|(x, y)| x.abs_diff(*y) as u32)
        .sum::<u32>() as f64
        / a.len() as f64
}

// 对候选帧才计算颜色分布距离和去亮度偏移后的空间相关性，避免相似构图、暗场只能靠绝对亮度阈值。
fn appearance(a: &[u8], b: &[u8]) -> (f64, f64) {
    let mut histogram = [0_i32; 512];
    let bin =
        |p: &[u8]| ((p[0] as usize >> 5) << 6) | ((p[1] as usize >> 5) << 3) | (p[2] as usize >> 5);
    let light = |p: &[u8]| (p[0] as f64 + 2.0 * p[1] as f64 + p[2] as f64) / 4.0;
    let (mut x, mut y, mut xx, mut yy, mut xy) = (0., 0., 0., 0., 0.);
    for (u, v) in a.chunks_exact(3).zip(b.chunks_exact(3)) {
        histogram[bin(u)] += 1;
        histogram[bin(v)] -= 1;
        let (l, r) = (light(u), light(v));
        x += l;
        y += r;
        xx += l * l;
        yy += r * r;
        xy += l * r;
    }
    let count = (a.len() / 3) as f64;
    let dist = histogram.iter().map(|d| d.unsigned_abs()).sum::<u32>() as f64 / (2.0 * count);
    let norm = ((xx - x * x / count).max(0.) * (yy - y * y / count).max(0.)).sqrt();
    let correlation = if norm < count {
        0.
    } else {
        (xy - x * y / count) / norm
    };
    (dist, correlation)
}

// 急摇或丢帧会产生很大的相邻帧差，但在平移后仍能匹配大部分画面。
fn translated(a: &[u8], b: &[u8]) -> bool {
    let error = |dx: isize, dy: isize| {
        let mut sum = 0_u32;
        for y in (8..CUT_HEIGHT - 8).step_by(3) {
            for x in (12..CUT_WIDTH - 12).step_by(3) {
                let i = y * CUT_WIDTH + x;
                let j = (i as isize + dy * CUT_WIDTH as isize + dx) as usize;
                sum += a[i * 3 + 1].abs_diff(b[j * 3 + 1]) as u32;
            }
        }
        sum
    };
    let reference = error(0, 0);
    reference > 0 && (-8..=8).any(|dy| (-12..=12).any(|dx| error(dx, dy) * 5 < reference * 2))
}

fn hard_cut(frames: &VecDeque<CutFrame>, i: usize) -> bool {
    let jump = frames[i].delta;
    if jump < 6.0 {
        return false;
    }
    let mut total = 0.0;
    let mut count = 0;
    for j in i.saturating_sub(2).max(1)..=(i + 2).min(frames.len() - 1) {
        if i == j {
            continue;
        }
        let other = frames[j].delta;
        if i.abs_diff(j) == 1 && other > jump {
            return false;
        }
        total += other;
        count += 1;
    }
    // 两侧相邻帧给出局部运动基线。加一色阶的噪声底，避免静止暗帧量化波动放大。
    let peak = jump / (1.0 + total / count.max(1) as f64);
    if peak < 1.6 {
        return false;
    }
    let (a, b) = (&frames[i - 1].rgb, &frames[i].rgb);
    // 单帧和双帧闪光很快回到切前画面，进出两侧均排除。
    for offset in 1..=2 {
        if i > offset && frame_delta(&frames[i - 1 - offset].rgb, b) < jump * 0.45
            || i + offset < frames.len() && frame_delta(a, &frames[i + offset].rgb) < jump * 0.45
        {
            return false;
        }
    }
    let (color, correlation) = appearance(a, b);
    if correlation > 0.92 {
        return false;
    }
    if peak < 2.2 && color < 0.28 {
        // 动作特写切到稳定远景时，切前的运动会抬高整段基线。只有空间结构和
        // 色彩同时突变、至少一侧连续两帧稳定时才认作硬切，防止跨镜运动补偿。
        let steady_side = i >= 3 && i + 2 < frames.len()
            && (frames[i - 1].delta.max(frames[i - 2].delta)
                .min(frames[i + 1].delta.max(frames[i + 2].delta)) < jump * 0.4);
        if !steady_side || color < 0.18 || correlation.abs() > 0.25 {
            return false;
        }
    }
    let changed = color >= 0.12 || correlation < 0.5 || (peak > 4.0 && correlation < 0.85);
    changed && (color >= 0.35 || !translated(a, b))
}

fn detect_boundaries(mut input: impl Read) -> std::io::Result<(usize, Vec<usize>)> {
    let mut frames = VecDeque::<CutFrame>::with_capacity(6);
    let mut count = 0;
    let mut cuts = Vec::new();
    let mut buffer = vec![0; CUT_BYTES];
    while input.read(&mut buffer[..1])? != 0 {
        input.read_exact(&mut buffer[1..])?;
        let delta = frames.back().map_or(0., |f| frame_delta(&f.rgb, &buffer));
        frames.push_back(CutFrame { rgb: buffer, delta });
        count += 1;
        if frames.len() >= 4 && hard_cut(&frames, frames.len() - 3) {
            cuts.push(count - 3);
        }
        buffer = if frames.len() == 6 {
            frames.pop_front().unwrap().rgb
        } else {
            vec![0; CUT_BYTES]
        };
    }
    for i in frames.len().saturating_sub(2).max(1)..frames.len() {
        if hard_cut(&frames, i) {
            cuts.push(count - frames.len() + i);
        }
    }
    Ok((count, cuts))
}

fn video_origin_us(tools: &FfmpegTools, path: &Path) -> Result<i64, EditorError> {
    let out = make_command(&tools.ffprobe_bin)
        .args([
            "-v",
            "error",
            "-select_streams",
            "V:0",
            "-show_entries",
            "stream=start_time",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
        ])
        .arg(dunce::simplified(path))
        .output()
        .map_err(|err| EditorError::io_error(format!("无法读取画面起点: {err}")))?;
    let text = String::from_utf8_lossy(&out.stdout);
    if out.status.success() {
        if text.trim() == "N/A" {
            return Ok(0);
        }
        if let Some(origin) = text.trim().parse::<f64>().ok().filter(|v| v.is_finite()) {
            return Ok((origin * 1_000_000.0).round() as i64);
        }
    }
    Err(EditorError::invalid_input("无法确认原片画面时间起点"))
}

fn analyze_video_window(
    tools: &FfmpegTools,
    path: &Path,
    origin: i64,
    start_ms: u64,
    length_ms: u64,
) -> Result<(Vec<ShotSegment>, String), EditorError> {
    let timestamp =
        |ms: u64| origin.saturating_add(ms.saturating_mul(1000).min(i64::MAX as u64) as i64);
    let start = timestamp(start_ms);
    let end = timestamp(start_ms.saturating_add(length_ms));
    let mut command = make_command(&tools.ffmpeg_bin);
    command.args([
        "-nostdin",
        "-hide_banner",
        "-nostats",
        "-xerror",
        "-copyts",
        "-threads",
        "2",
        "-filter_threads",
        "1",
    ]);
    if start_ms > 500 && start > 500_000 {
        command.args([
            "-noaccurate_seek",
            "-seek_timestamp",
            "1",
            "-ss",
            &format!("{:.6}", start as f64 / 1e6 - 0.5),
        ]);
    }
    // 精确裁切后仍保留首个可见帧相对原入点的余量。使用实际 PTS，不从平均帧率推算 VFR 时码。
    let filter = format!(
        "settb=AVTB,trim=start_pts={start}:end_pts={end},setpts=PTS-({start}),\
         blackdetect=d=0.15:pix_th=0.10,freezedetect=n=-60dB:d=0.5,\
         scale={CUT_WIDTH}:{CUT_HEIGHT}:flags=area,format=rgb24,\
         metadata=mode=add:key=hm.time:value=1,metadata=mode=print:key=hm.time"
    );
    let mut child = command
        .arg("-i")
        .arg(dunce::simplified(path))
        .args([
            "-map",
            "0:V:0",
            "-vf",
            &filter,
            "-an",
            "-fps_mode",
            "passthrough",
            "-threads",
            "1",
            "-f",
            "rawvideo",
            "pipe:1",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| EditorError::io_error(format!("无法启动镜头分析: {err}")))?;
    let stderr = child.stderr.take().unwrap();
    let logs = std::thread::spawn(move || -> std::io::Result<_> {
        let mut reader = BufReader::new(stderr);
        let mut times = Vec::new();
        let mut diagnostics = String::new();
        let mut line = Vec::new();
        while reader.read_until(b'\n', &mut line)? > 0 {
            let text = String::from_utf8_lossy(&line);
            if text.contains("Parsed_metadata_") && text.contains("frame:") {
                if let Some(pts) = text
                    .split_once(" pts:")
                    .and_then(|(_, v)| v.split_whitespace().next())
                    .and_then(|v| v.parse::<u64>().ok())
                {
                    times.push((pts + 500) / 1000);
                }
            } else if text.contains("black_start:") || text.contains("lavfi.freezedetect.") {
                diagnostics.push_str(&text);
            }
            line.clear();
        }
        Ok((times, diagnostics))
    });
    let frames = detect_boundaries(BufReader::new(child.stdout.take().unwrap()));
    let status = child
        .wait()
        .map_err(|err| EditorError::io_error(format!("画面分析异常: {err}")))?;
    let (times, diagnostics) = logs
        .join()
        .map_err(|_| EditorError::io_error("画面时码分析中断"))?
        .map_err(|err| EditorError::io_error(format!("读取画面时码失败: {err}")))?;
    let (count, cuts) =
        frames.map_err(|err| EditorError::io_error(format!("读取画面失败: {err}")))?;
    if !status.success()
        || count == 0
        || count != times.len()
        || times.windows(2).any(|w| w[0] > w[1])
    {
        return Err(EditorError::invalid_input(
            "镜头画面或时码不完整，请确认素材可正常解码",
        ));
    }
    Ok((
        shots_from_cuts(cuts.into_iter().map(|i| times[i]).collect(), length_ms),
        diagnostics,
    ))
}

// 复用的是源时钟上的检测结果，字幕、人声保护和剪辑后的时间映射每次重新计算。
type RawAudio = (Vec<(u64, u64)>, Option<f64>, Option<f64>);

#[derive(Clone)]
struct SourceAnalysis {
    shots: Vec<ShotSegment>,
    black: Vec<(u64, u64)>,
    frozen: Vec<(u64, u64)>,
    audio: Option<RawAudio>,
}

#[derive(PartialEq, Eq)]
struct SourceWindow {
    path: PathBuf,
    stamp: super::av_sync::Stamp,
    start: u64,
    length: u64,
    duration: u64,
    sound: bool,
    binary: PathBuf,
}

fn analyze_source(
    tools: &FfmpegTools,
    asset: &MediaAsset,
    start: u64,
    src_used: u64,
    origins: &mut HashMap<String, i64>,
) -> Result<SourceAnalysis, EditorError> {
    type Recent = VecDeque<(SourceWindow,SourceAnalysis)>;
    static CACHE: LazyLock<Mutex<Recent>> = LazyLock::new(Mutex::default);
    let path = Path::new(&asset.path);
    let key = SourceWindow {
        path: path.to_path_buf(),
        stamp: super::av_sync::stamp(path)?,
        start, length: src_used, duration: asset.duration_ms,
        sound: asset.has_audio, binary: tools.ffmpeg_bin.clone(),
    };
    let mut cache = CACHE.lock().map_err(|_| EditorError::io_error("无法读取镜头分析记录"))?;
    if let Some((_, hit)) = cache.iter().find(|(saved,_)| saved == &key) {
        return Ok(hit.clone());
    }
    let use_trim = start > 0 || src_used.saturating_add(60) < asset.duration_ms;

    // 单次解码同时提取硬切、闪黑和冻结区间；每个素材各自使用源视频起点。
    let origin = if let Some(&t) = origins.get(&asset.media_id) {
        t
    } else {
        let t = video_origin_us(tools, path)?;
        origins.insert(asset.media_id.clone(), t);
        t
    };
    let (local_shots, v_stderr) = analyze_video_window(tools, path, origin, start, src_used)?;
    // 2) Audio silence + EBU R128 loudness pass (only when audio exists).
    let audio = if asset.has_audio {
        let mut a_cmd = make_command(&tools.ffmpeg_bin);
        a_cmd.arg("-hide_banner");
        if use_trim {
            a_cmd.args([
                "-ss",
                &format!("{:.3}", start as f64 / 1000.0),
                "-t",
                &format!("{:.3}", src_used as f64 / 1000.0),
            ]);
        }
        let a_out = a_cmd
            .arg("-i")
            .arg(dunce::simplified(path))
            .args([
                "-vn",
                "-af",
                "silencedetect=noise=-42dB:d=0.35,loudnorm=I=-16:TP=-1.5:LRA=11:print_format=json",
                "-f",
                "null",
                "-",
            ])
            .output()
            .map_err(|err| EditorError::io_error(format!("执行音频响度分析失败: {err}")))?;
        if !a_out.status.success() {
            return Err(EditorError::io_error("源音频分析失败，请检查素材后重试"));
        }
        let a_stderr = String::from_utf8_lossy(&a_out.stderr);
        Some(parse_silence_and_loudnorm(&a_stderr, src_used))
    } else { None };
    let result = SourceAnalysis {
        shots: local_shots,
        black: parse_black_intervals(&v_stderr),
        frozen: parse_freeze_intervals(&v_stderr, src_used),
        audio,
    };
    if super::av_sync::stamp(path)? != key.stamp {
        return Err(EditorError::invalid_input("分析期间源素材发生变化，请重新导入"));
    }
    if cache.len() >= 256 { cache.pop_front(); }
    cache.push_back((key,result.clone()));
    Ok(result)
}

/// Run zero-ML deterministic analysis across ALL ordered clips on the primary video track.
pub fn analyze_project_media(
    tools: &FfmpegTools,
    project: &mut ProjectFile,
) -> Result<AnalysisSummary, EditorError> {
    let video_track = project
        .primary_video_track()
        .ok_or_else(|| EditorError::invalid_input("当前工程没有主视频轨"))?;
    if video_track.clips.is_empty() {
        return Err(EditorError::invalid_input("当前工程没有媒体素材"));
    }
    let mut ordered_clips = video_track.clips.clone();
    ordered_clips.sort_by_key(|c| c.start_ms);
    let total_dur = ordered_clips.iter().map(|c| c.end_ms()).max().unwrap_or(0);

    let mut origins = HashMap::new();
    let mut all_shots: Vec<ShotSegment> = Vec::new();
    let mut raw_blacks: Vec<(u64, u64, String)> = Vec::new();
    let mut raw_freezes: Vec<(u64, u64, String)> = Vec::new();
    let mut raw_glitches: Vec<(u64, u64, u64, String)> = Vec::new();
    let mut clip_silences: Vec<(u64, u64, u64, u64, String)> = Vec::new();
    let mut all_non_silent_spans: Vec<(u64, u64)> = Vec::new();
    let mut lufs_power_weighted_sum = 0.0f64;
    let mut audio_dur_ms_sum = 0.0f64;
    let mut max_true_peak: Option<f64> = None;

    for clip in &ordered_clips {
        let asset = project
            .find_media(&clip.media_id)
            .cloned()
            .ok_or_else(|| EditorError::not_found(format!("缺少源媒体: {}", clip.media_id)))?;
        let path = Path::new(&asset.path);
        if !path.is_file() {
            return Err(EditorError::not_found(format!("源视频不存在: {}", asset.path)));
        }

        let src_used = clip
            .source_used_ms()
            .min(asset.duration_ms.saturating_sub(clip.source_in_ms));
        let analysis = analyze_source(tools, &asset, clip.source_in_ms, src_used, &mut origins)?;
        let local_shots = analysis.shots;
        let local_shot_count = local_shots.len();
        for shot in local_shots {
            let tl_start = to_timeline_offset_ms(shot.start_ms, clip);
            let tl_end = if shot.end_ms == src_used { clip.end_ms() } else { to_timeline_offset_ms(shot.end_ms, clip) };
            if tl_end <= tl_start {
                continue;
            }
            let dur = tl_end - tl_start;
            all_shots.push(ShotSegment {
                shot_index: all_shots.len() + 1,
                start_ms: tl_start,
                end_ms: tl_end,
                duration_ms: dur,
                mid_ms: tl_start + dur / 2,
            });
            if dur < 200 && (local_shot_count > 1 || ordered_clips.len() > 1) {
                raw_glitches.push((tl_start, tl_end, dur, asset.media_id.clone()));
            }
        }

        for (s, e) in analysis.black {
            let tl_s = to_timeline_offset_ms(s, clip);
            let tl_e = to_timeline_offset_ms(e, clip);
            if tl_e > tl_s {
                raw_blacks.push((tl_s, tl_e, asset.media_id.clone()));
            }
        }
        for (s, e) in analysis.frozen {
            let tl_s = to_timeline_offset_ms(s, clip);
            let tl_e = to_timeline_offset_ms(e, clip);
            if tl_e > tl_s {
                raw_freezes.push((tl_s, tl_e, asset.media_id.clone()));
            }
        }

        if let Some((sil, clip_lufs, clip_tp)) = analysis.audio {
            let active = invert_intervals(&sil, src_used);
            for (s, e) in sil {
                let tl_s = to_timeline_offset_ms(s, clip);
                let tl_e = to_timeline_offset_ms(e, clip);
                if tl_e > tl_s {
                    clip_silences.push((
                        tl_s,
                        tl_e,
                        clip.start_ms,
                        clip.end_ms(),
                        asset.media_id.clone(),
                    ));
                }
            }
            for (s, e) in active {
                let tl_s = to_timeline_offset_ms(s, clip);
                let tl_e = to_timeline_offset_ms(e, clip);
                if tl_e > tl_s {
                    all_non_silent_spans.push((tl_s, tl_e));
                }
            }
            if let Some(lufs) = clip_lufs.filter(|v| v.is_finite() && *v > -100.0) {
                let lin = 10f64.powf(lufs / 10.0);
                lufs_power_weighted_sum += lin * (clip.duration_ms as f64);
                audio_dur_ms_sum += clip.duration_ms as f64;
            }
            if let Some(tp) = clip_tp.filter(|v| v.is_finite()) {
                max_true_peak = Some(match max_true_peak {
                    Some(prev) => prev.max(tp),
                    None => tp,
                });
            }
        }
    }

    for (idx, s) in all_shots.iter_mut().enumerate() {
        s.shot_index = idx + 1;
    }
    let non_silent_spans = merge_intervals(all_non_silent_spans);
    let measured_lufs = if audio_dur_ms_sum > 0.0 && lufs_power_weighted_sum > 0.0 {
        Some((10.0 * (lufs_power_weighted_sum / audio_dur_ms_sum).log10() * 100.0).round() / 100.0)
    } else {
        None
    };

    // 区分“有声音(non_silent_spans)”与“真实人声/系统播报(speech_spans)”，避免持续雨声/引擎声锁死人声保护。
    let mut raw_speech_spans: Vec<(u64, u64)> = project
        .subtitles
        .iter()
        .filter(|s| s.end_ms > s.start_ms)
        .map(|s| (s.start_ms, s.end_ms))
        .collect();
    for clip in &ordered_clips {
        let Some(asset) = project.find_media(&clip.media_id).filter(|a| a.has_audio) else {
            continue;
        };
        let has_subs_in_clip = project
            .subtitles
            .iter()
            .any(|s| s.start_ms < clip.end_ms() && s.end_ms > clip.start_ms);
        if has_subs_in_clip {
            continue;
        }
        let src_used = clip
            .source_used_ms()
            .min(asset.duration_ms.saturating_sub(clip.source_in_ms));
        if let Ok(vad_spans) =
            super::dialogue::scan(tools, Path::new(&asset.path), clip.source_in_ms, src_used)
        {
            let rate = clip.speed.max(0.1);
            for (a, b) in vad_spans {
                let s = clip.start_ms + (a as f64 / rate).round() as u64;
                let e = (clip.start_ms + (b as f64 / rate).round() as u64).min(clip.end_ms());
                if e > s {
                    raw_speech_spans.push((s, e));
                }
            }
        }
    }
    let speech_spans = merge_intervals(raw_speech_spans);
    let audio_classification =
        super::dialogue::detect_audio_layers(tools, project, &non_silent_spans, &speech_spans);

    // Temporarily populate speech_spans and non_silent_spans so overlaps_speech uses true speech protection.
    project.last_analysis = Some(AnalysisSummary {
        analyzed_at: now_iso(),
        shots: all_shots.clone(),
        non_silent_spans: non_silent_spans.clone(),
        speech_spans: Some(speech_spans.clone()),
        audio_classification: Some(audio_classification.clone()),
        measured_lufs,
        measured_true_peak_dbtp: max_true_peak,
        protected_ranges_count: 0,
        safe_waste_count: 0,
    });

    let mut findings = Vec::new();

    for (idx, (s, e, media_id)) in raw_blacks.into_iter().enumerate() {
        let in_speech = overlaps_speech(project, s, e);
        findings.push(AuditFinding {
            finding_id: stable_uuid(&media_id, &format!("black:{idx}:{s}:{e}")),
            kind: FindingKind::BlackFrame,
            start_ms: s,
            end_ms: e,
            in_speech,
            safe_to_trim: !in_speech,
            confidence: 0.99,
            message: format!("黑屏/闪黑片段 ({:.2}s - {:.2}s)", s as f64 / 1000.0, e as f64 / 1000.0),
            suggested_action: if in_speech {
                "review_only".to_string()
            } else {
                "trim_safe".to_string()
            },
        });
    }

    for (idx, (s, e, media_id)) in raw_freezes.into_iter().enumerate() {
        if findings
            .iter()
            .any(|f| f.kind == FindingKind::BlackFrame && f.start_ms <= s + 60 && f.end_ms + 60 >= e)
        {
            continue;
        }
        let in_speech = overlaps_speech(project, s, e);
        findings.push(AuditFinding {
            finding_id: stable_uuid(&media_id, &format!("freeze:{idx}:{s}:{e}")),
            kind: FindingKind::FreezeFrame,
            start_ms: s,
            end_ms: e,
            in_speech,
            safe_to_trim: !in_speech,
            confidence: 0.95,
            message: format!("画面冻结/卡住 ({:.2}s - {:.2}s)", s as f64 / 1000.0, e as f64 / 1000.0),
            suggested_action: if in_speech {
                "review_only".to_string()
            } else {
                "trim_safe".to_string()
            },
        });
    }

    for (idx, (s, e, dur, media_id)) in raw_glitches.into_iter().enumerate() {
        let in_speech = overlaps_speech(project, s, e);
        findings.push(AuditFinding {
            finding_id: stable_uuid(&media_id, &format!("glitch:{idx}:{s}:{e}")),
            kind: FindingKind::GlitchSubshot,
            start_ms: s,
            end_ms: e,
            in_speech,
            safe_to_trim: !in_speech,
            confidence: 0.88,
            message: format!("超短疑似夹帧 ({dur}ms @ {:.1}s)", s as f64 / 1000.0),
            suggested_action: if in_speech {
                "review_only".to_string()
            } else {
                "trim_safe".to_string()
            },
        });
    }

    for (idx, (s, e, clip_start, clip_end, media_id)) in clip_silences.into_iter().enumerate() {
        let dur = e.saturating_sub(s);
        if dur < 350 {
            continue;
        }
        let overlaps_existing = findings.iter().any(|f| s <= f.end_ms && f.start_ms <= e);
        if overlaps_existing {
            continue;
        }
        if s <= 60 {
            let in_speech = overlaps_speech(project, s, e);
            findings.push(AuditFinding {
                finding_id: stable_uuid(&media_id, &format!("lead_sil:{idx}:{s}:{e}")),
                kind: FindingKind::LeadingSilence,
                start_ms: s,
                end_ms: e,
                in_speech,
                safe_to_trim: !in_speech,
                confidence: 0.92,
                message: format!("片头死寂留白 ({:.2}s)", dur as f64 / 1000.0),
                suggested_action: if in_speech { "review_only" } else { "trim_safe" }.to_string(),
            });
        } else if e >= total_dur.saturating_sub(60) {
            let in_speech = overlaps_speech(project, s, e);
            findings.push(AuditFinding {
                finding_id: stable_uuid(&media_id, &format!("trail_sil:{idx}:{s}:{e}")),
                kind: FindingKind::TrailingSilence,
                start_ms: s,
                end_ms: e,
                in_speech,
                safe_to_trim: !in_speech,
                confidence: 0.92,
                message: format!("片尾死寂留白 ({:.2}s)", dur as f64 / 1000.0),
                suggested_action: if in_speech { "review_only" } else { "trim_safe" }.to_string(),
            });
        } else if dur >= 450 && (s <= clip_start + 60 || e >= clip_end.saturating_sub(60)) {
            let in_speech = overlaps_speech(project, s, e);
            if !in_speech {
                findings.push(AuditFinding {
                    finding_id: stable_uuid(&media_id, &format!("edge_sil:{idx}:{s}:{e}")),
                    kind: if s <= clip_start + 60 {
                        FindingKind::LeadingSilence
                    } else {
                        FindingKind::TrailingSilence
                    },
                    start_ms: s,
                    end_ms: e,
                    in_speech: false,
                    safe_to_trim: true,
                    confidence: 0.88,
                    message: format!("片段边缘静音 ({:.2}s @ {:.1}s)", dur as f64 / 1000.0, s as f64 / 1000.0),
                    suggested_action: "trim_safe".to_string(),
                });
            }
        }
    }

    findings.sort_by_key(|f| (f.start_ms, f.end_ms));
    let safe_waste_count = findings
        .iter()
        .filter(|f| f.safe_to_trim && !f.in_speech)
        .count();
    let protected_ranges_count = findings.iter().filter(|f| f.in_speech).count();

    let summary = AnalysisSummary {
        analyzed_at: now_iso(),
        shots: all_shots,
        non_silent_spans,
        speech_spans: Some(speech_spans),
        audio_classification: Some(audio_classification),
        measured_lufs,
        measured_true_peak_dbtp: max_true_peak,
        protected_ranges_count,
        safe_waste_count,
    };

    project.findings = findings;
    project.last_analysis = Some(summary.clone());
    project.touch();
    Ok(summary)
}

/// 输入按主轨起点排序；第一个镜头前也可以有空隙。
pub(super) fn clip_gap_ms(clips: &[TrackClip], i: usize) -> u64 {
    let prev_end = if i == 0 { 0 } else { clips[i - 1].end_ms() };
    clips[i].start_ms.saturating_sub(prev_end)
}

/// 原声、导出分轨与识别用音频共用同一时基。先校正变速/解码尾差，再补片前静音。
pub(super) fn clip_audio_timing(clips: &[TrackClip], i: usize) -> String {
    let duration = clips[i].duration_ms as f64 / 1000.;
    let mut filter = format!(",apad=whole_dur={duration:.3},atrim=duration={duration:.3}");
    let gap = clip_gap_ms(clips, i);
    if gap > 0 {
        filter.push_str(&format!(",adelay={gap}:all=1"));
    }
    // adelay 的静音帧和首包可能使用不同起始 PTS；按实际样本重排后再 concat。
    filter.push_str(",asetpts=N/SR/TB");
    filter
}

/// Extract lightweight 16kHz mono 32k MP3 for the full multi-clip timeline without uploading raw video.
pub fn extract_project_light_audio(
    tools: &FfmpegTools,
    project: &ProjectFile,
    out_mp3: &Path,
) -> Result<(PathBuf, u64), EditorError> {
    let video_track = project
        .primary_video_track()
        .ok_or_else(|| EditorError::invalid_input("当前工程没有主视频轨"))?;
    if video_track.clips.is_empty() {
        return Err(EditorError::invalid_input("当前工程没有媒体素材"));
    }
    let mut ordered_clips = video_track.clips.clone();
    ordered_clips.sort_by_key(|c| c.start_ms);

    if ordered_clips.len() == 1 {
        let clip = &ordered_clips[0];
        let asset = project
            .find_media(&clip.media_id)
            .ok_or_else(|| EditorError::not_found(format!("缺少源媒体: {}", clip.media_id)))?;
        if clip.start_ms == 0 && clip.source_in_ms == 0
            && clip.source_used_ms().saturating_add(60) >= asset.duration_ms
            && (clip.speed - 1.0).abs() <= 0.001
        {
            if !asset.has_audio {
                return Err(EditorError::invalid_input("当前视频不包含音频流"));
            }
            return extract_light_audio(tools, Path::new(&asset.path), out_mp3);
        }
    }

    if let Some(parent) = out_mp3.parent() {
        fs::create_dir_all(parent)
            .map_err(|err| EditorError::io_error(format!("创建音频输出目录失败: {err}")))?;
    }

    let mut input_paths: Vec<PathBuf> = Vec::new();
    let mut media_to_input: HashMap<String, usize> = HashMap::new();
    let mut any_audio = false;

    for clip in &ordered_clips {
        let asset = project
            .find_media(&clip.media_id)
            .ok_or_else(|| EditorError::not_found(format!("缺少源媒体: {}", clip.media_id)))?;
        let path = Path::new(&asset.path);
        if !path.is_file() {
            return Err(EditorError::not_found(format!("源视频不存在: {}", asset.path)));
        }
        if asset.has_audio {
            any_audio = true;
        }
        if !media_to_input.contains_key(&clip.media_id) {
            let idx = input_paths.len();
            input_paths.push(dunce::simplified(path).to_path_buf());
            media_to_input.insert(clip.media_id.clone(), idx);
        }
    }
    if !any_audio {
        return Err(EditorError::invalid_input("当前工程所有片段均不包含音频流"));
    }

    let mut filters = Vec::new();
    let mut concat_inputs = String::new();
    for (i, clip) in ordered_clips.iter().enumerate() {
        let asset = project.find_media(&clip.media_id).unwrap();
        let in_idx = media_to_input[&clip.media_id];
        let src_start = clip.source_in_ms as f64 / 1000.0;
        let src_end = (clip.source_in_ms + clip.source_used_ms()) as f64 / 1000.0;
        let speed = clip.speed.clamp(0.25, 4.0);
        if asset.has_audio {
            let tempo = if (speed - 1.0).abs() > 0.001 {
                format!(",atempo={speed:.4}")
            } else {
                String::new()
            };
            let timing = clip_audio_timing(&ordered_clips, i);
            filters.push(format!(
                "[{in_idx}:a]atrim=start={src_start:.3}:end={src_end:.3},asetpts=PTS-STARTPTS{tempo},aresample=16000,aformat=sample_fmts=fltp:channel_layouts=mono{timing}[a{i}]"
            ));
        } else {
            let dur_s = (clip.duration_ms + clip_gap_ms(&ordered_clips, i)) as f64 / 1000.0;
            filters.push(format!("anullsrc=r=16000:cl=mono:d={dur_s:.3}[a{i}]"));
        }
        concat_inputs.push_str(&format!("[a{i}]"));
    }
    filters.push(format!(
        "{concat_inputs}concat=n={}:v=0:a=1[aout]",
        ordered_clips.len()
    ));

    let filter_complex = filters.join(";");
    let mut cmd = make_command(&tools.ffmpeg_bin);
    cmd.args(["-y", "-hide_banner", "-loglevel", "error"]);
    for p in &input_paths {
        cmd.arg("-i").arg(p);
    }
    cmd.args(["-filter_complex", &filter_complex, "-map", "[aout]", "-ac", "1", "-ar", "16000", "-b:a", "32k"])
        .arg(dunce::simplified(out_mp3));
    let out = cmd
        .output()
        .map_err(|err| EditorError::io_error(format!("拼接提取多片段轻音频失败: {err}")))?;
    if !out.status.success() {
        return Err(EditorError::invalid_input(format!(
            "提取轻音频失败: {}",
            String::from_utf8_lossy(&out.stderr)
        )));
    }
    let bytes = fs::metadata(out_mp3).map(|m| m.len()).unwrap_or(0);
    Ok((dunce::simplified(out_mp3).to_path_buf(), bytes))
}

/// Extract lightweight 16kHz mono 32k MP3 for optional cloud ASR without uploading raw video.
pub fn extract_light_audio(
    tools: &FfmpegTools,
    media_path: &Path,
    out_mp3: &Path,
) -> Result<(PathBuf, u64), EditorError> {
    if !media_path.is_file() {
        return Err(EditorError::not_found(format!(
            "源视频不存在: {}",
            media_path.display()
        )));
    }
    if let Some(parent) = out_mp3.parent() {
        fs::create_dir_all(parent)
            .map_err(|err| EditorError::io_error(format!("创建音频输出目录失败: {err}")))?;
    }
    let out = make_command(&tools.ffmpeg_bin)
        .args(["-y", "-hide_banner", "-loglevel", "error", "-i"])
        .arg(dunce::simplified(media_path))
        .args(["-vn", "-ac", "1", "-ar", "16000", "-b:a", "32k"])
        .arg(dunce::simplified(out_mp3))
        .output()
        .map_err(|err| EditorError::io_error(format!("提取轻音频失败: {err}")))?;
    if !out.status.success() {
        return Err(EditorError::invalid_input(format!(
            "提取轻音频失败: {}",
            String::from_utf8_lossy(&out.stderr)
        )));
    }
    let bytes = fs::metadata(out_mp3).map(|m| m.len()).unwrap_or(0);
    Ok((dunce::simplified(out_mp3).to_path_buf(), bytes))
}

fn parse_srt_timestamp(raw: &str) -> Option<u64> {
    let clean = raw.trim().replace(',', ".");
    let mut parts = clean.split(':');
    let h: u64 = parts.next()?.parse().ok()?;
    let m: u64 = parts.next()?.parse().ok()?;
    let sec_parts = parts.next()?;
    let (s_str, ms_str) = sec_parts.split_once('.').unwrap_or((sec_parts, "0"));
    let s: u64 = s_str.parse().ok()?;
    let ms_padded = format!("{ms_str:0<3}");
    let ms: u64 = ms_padded[..3].parse().ok()?;
    Some(((h * 3600 + m * 60 + s) * 1000) + ms)
}

/// Parse SRT text into `SubtitleCue` records and run glossary typo hints.
pub fn parse_srt(
    project_id: &str,
    srt_content: &str,
    glossary_terms: &[String],
) -> Result<Vec<SubtitleCue>, EditorError> {
    let normalized = srt_content.replace("\r\n", "\n").replace('\r', "\n");
    let mut cues = Vec::new();
    for (idx, block) in normalized.split("\n\n").enumerate() {
        let lines: Vec<&str> = block.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
        if lines.len() < 2 {
            continue;
        }
        let arrow_pos = lines.iter().position(|l| l.contains("-->"));
        let Some(pos) = arrow_pos else {
            continue;
        };
        let Some((left, right)) = lines[pos].split_once("-->") else {
            continue;
        };
        let (Some(start_ms), Some(end_ms)) = (
            parse_srt_timestamp(left),
            parse_srt_timestamp(right.split_whitespace().next().unwrap_or(right)),
        ) else {
            continue;
        };
        if end_ms <= start_ms {
            continue;
        }
        let text = lines[pos + 1..].join(" ").trim().to_string();
        if text.is_empty() {
            continue;
        }
        let typo_hint = detect_typo_in_text(&text, glossary_terms);
        cues.push(SubtitleCue {
            cue_id: stable_uuid(project_id, &format!("srt:{idx}:{start_ms}:{end_ms}")),
            start_ms,
            end_ms,
            role: super::styles::subtitle_role(&text).to_string(),
            text,
            speaker: None,
            typo_hint,
        });
    }
    if cues.is_empty() {
        return Err(EditorError::invalid_input("未能从 SRT 内容中解析出有效字幕条目"));
    }
    Ok(cues)
}

/// Zero-ML near-homophone / 1-char substitution detector against project character/prop glossary.
pub fn detect_typo_in_text(text: &str, glossary_terms: &[String]) -> Option<TypoHint> {
    let text_chars: Vec<char> = text.chars().collect();
    for term in glossary_terms {
        let term = term.trim();
        let term_chars: Vec<char> = term.chars().collect();
        if term_chars.len() < 2 || term_chars.len() > 8 || text.contains(term) {
            continue;
        }
        if text_chars.len() < term_chars.len() {
            continue;
        }
        for win in text_chars.windows(term_chars.len()) {
            let diffs = win
                .iter()
                .zip(term_chars.iter())
                .filter(|(a, b)| a != b)
                .count();
            if diffs == 1 {
                let wrong: String = win.iter().collect();
                // 跳过含空白或任何标点（含全角标点 `，`、`：`）的跨词窗口，以及词表自身已存在的合法词条（如 `苏清雪` vs `苏清荷`）。
                if wrong.chars().any(|c| !c.is_alphanumeric())
                    || glossary_terms.iter().any(|g| g.trim() == wrong)
                {
                    continue;
                }
                return Some(TypoHint {
                    wrong_term: wrong,
                    suggested_term: term.to_string(),
                    source: "glossary_match".to_string(),
                });
            }
        }
    }
    None
}

pub fn build_doctor_report(gui_port: Option<u16>) -> DoctorReport {
    let jianying_root = super::jianying::detect_jianying_draft_root();
    let jianying_exists = jianying_root.as_ref().is_some_and(|p| p.exists());
    let archive = default_archive_dir().map(|p| p.display().to_string());

    match resolve_ffmpeg_tools() {
        Ok(tools) => DoctorReport {
            ready: true,
            ffmpeg_found: true,
            ffprobe_found: true,
            ffmpeg_path: Some(tools.ffmpeg_bin.display().to_string()),
            ffprobe_path: Some(tools.ffprobe_bin.display().to_string()),
            encoder: Some(tools.encoder.clone()),
            jianying_draft_root: jianying_root.map(|p| p.display().to_string()),
            jianying_root_exists: jianying_exists,
            archive_dir: archive,
            gui_session_alive: gui_port.is_some(),
            gui_port,
            message: format!("就绪 · 编码器 {}", tools.encoder),
        },
        Err(err) => DoctorReport {
            ready: false,
            ffmpeg_found: resolve_binary("ffmpeg").is_some(),
            ffprobe_found: resolve_binary("ffprobe").is_some(),
            ffmpeg_path: resolve_binary("ffmpeg").map(|p| p.display().to_string()),
            ffprobe_path: resolve_binary("ffprobe").map(|p| p.display().to_string()),
            encoder: None,
            jianying_draft_root: jianying_root.map(|p| p.display().to_string()),
            jianying_root_exists: jianying_exists,
            archive_dir: archive,
            gui_session_alive: gui_port.is_some(),
            gui_port,
            message: err.message,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_pixels(draw: impl Fn(usize, usize) -> u8) -> Vec<u8> {
        let mut bytes = Vec::new();
        for y in 0..CUT_HEIGHT {
            for x in 0..CUT_WIDTH {
                bytes.extend([draw(x, y); 3]);
            }
        }
        bytes
    }

    #[test]
    fn finds_dark_geometry_change_without_histogram_change_and_ignores_pan_flash() {
        let left = test_pixels(|x, _| if x < 48 { 9 } else { 29 });
        let right = test_pixels(|_, y| if y < 27 { 9 } else { 29 });
        assert_eq!(appearance(&left, &right).0, 0.0);
        let mut sequence = left.repeat(8);
        sequence.extend(right.repeat(8));
        assert_eq!(detect_boundaries(&sequence[..]).unwrap(), (16, vec![8]));
        let pattern = |x: usize, y: usize| ((x * 27 + y * 11 + x * y) % 170) as u8;
        let base = test_pixels(pattern);
        let pan = test_pixels(|x, y| pattern((x + 5) % CUT_WIDTH, y));
        let mut sequence = base.repeat(5);
        sequence.extend(pan.repeat(6));
        sequence.extend(vec![255; CUT_BYTES * 2]);
        sequence.extend(pan.repeat(5));
        assert!(detect_boundaries(&sequence[..]).unwrap().1.is_empty());
        sequence.pop();
        assert!(detect_boundaries(&sequence[..]).is_err());
    }

    #[test]
    fn separates_motion_cut_into_a_new_stable_view_before_interpolation() {
        let moving = test_pixels(|x, _| if x < 48 { 20 } else { 60 });
        let bright = test_pixels(|x, _| if x < 48 { 38 } else { 78 });
        let wide = test_pixels(|_, y| match y { 0..=12 => 38, 13..=26 => 20, _ => 60 });
        let mut frames = moving.repeat(4);
        frames.extend_from_slice(&bright);
        frames.extend_from_slice(&moving);
        frames.extend(wide.repeat(5));
        assert_eq!(detect_boundaries(&frames[..]).unwrap().1, vec![6]);
        let mut flash = moving.repeat(4);
        flash.extend_from_slice(&bright);
        flash.extend_from_slice(&moving);
        flash.extend(wide.repeat(2));
        flash.extend(moving.repeat(4));
        assert!(detect_boundaries(&flash[..]).unwrap().1.is_empty());
    }

    #[test]
    fn analysis_uses_actual_pts_and_clip_in_points_on_multiple_vfr_assets() {
        let tools = resolve_ffmpeg_tools().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut assets = vec![];
        for delay in ["2.5", "0"] {
            let path = dir.path().join(format!("vfr-{delay}.mp4"));
            let status=make_command(&tools.ffmpeg_bin).args([
                "-nostdin","-v","error","-f","lavfi","-i","color=c=0x141414:size=96x54:rate=25:d=0.64",
                "-vf","drawbox=w=iw:h=ih:c=0x585858:t=fill:enable='gte(n,6)',settb=AVTB,setpts='if(lt(N,6),100000*N,800000+40000*(N-6))'",
                "-an","-c:v","libx264","-bf","0","-threads","1","-enc_time_base:v","1:1000",
                "-fps_mode:v","vfr","-output_ts_offset",delay,
            ]).arg(&path).status().unwrap();
            assert!(status.success());
            assets.push(probe_media(&tools, &path).unwrap());
        }
        let mut p = super::super::model::init_project_from_media_list(None, assets).unwrap();
        let clips = &mut p.tracks[0].clips;
        clips[0].source_in_ms = 150;
        clips[0].duration_ms = 900;
        clips[1].start_ms = 1100;
        clips[1].source_in_ms = 200;
        clips[1].speed = 2.0;
        clips[1].duration_ms = 400;
        let summary = analyze_project_media(&tools, &mut p).unwrap();
        // 切点在各源第 800ms。首镜裁入 150ms，第二镜取入 200ms 后倍速，间隙不合并。
        assert_eq!(
            summary
                .shots
                .iter()
                .map(|s| (s.start_ms, s.end_ms))
                .collect::<Vec<_>>(),
            [(0, 650), (650, 900), (1100, 1400), (1400, 1500)]
        );
    }

    #[test]
    fn parses_ffmpeg_scene_black_freeze_and_loudnorm_logs() {
        let log = r#"
[Parsed_blackdetect_0 @ 0x1] black_start:0 black_end:0.6 black_duration:0.6
[Parsed_showinfo_3 @ 0x2] n:   0 pts:  18000 pts_time:0.600
[Parsed_showinfo_3 @ 0x2] n:  12 pts: 120000 pts_time:4.000
[Parsed_freezedetect_1 @ 0x3] lavfi.freezedetect.freeze_start: 7.200
[Parsed_freezedetect_1 @ 0x3] lavfi.freezedetect.freeze_end: 8.000
"#;
        let shots = parse_scene_cuts(log, 8000);
        assert_eq!(shots.len(), 3);
        assert_eq!((shots[0].start_ms, shots[0].end_ms), (0, 600));
        assert_eq!((shots[1].start_ms, shots[1].end_ms), (600, 4000));
        assert_eq!((shots[2].start_ms, shots[2].end_ms), (4000, 8000));

        assert_eq!(parse_black_intervals(log), vec![(0, 600)]);
        assert_eq!(parse_freeze_intervals(log, 8000), vec![(7200, 8000)]);

        let audio_log = r#"
[silencedetect @ 0x1] silence_start: 0
[silencedetect @ 0x1] silence_end: 0.62 | silence_duration: 0.62
[silencedetect @ 0x1] silence_start: 7.15
{
  "input_i": "-18.42",
  "input_tp": "-2.10"
}
"#;
        let (sil, lufs, tp) = parse_silence_and_loudnorm(audio_log, 8000);
        assert_eq!(sil, vec![(0, 620), (7150, 8000)]);
        assert_eq!(lufs, Some(-18.42));
        assert_eq!(tp, Some(-2.10));
        assert_eq!(invert_intervals(&sil, 8000), vec![(620, 7150)]);
    }

    #[test]
    fn parses_srt_and_flags_glossary_typos() {
        let srt = "1\n00:00:01,200 --> 00:00:03,400\n依旧是小棉奥的返还系统\n\n2\n00:00:04,000 --> 00:00:05,500\n小棉袄真好\n";
        let cues = parse_srt("p1", srt, &["小棉袄".to_string()]).unwrap();
        assert_eq!(cues.len(), 2);
        assert_eq!(cues[0].start_ms, 1200);
        let hint = cues[0].typo_hint.as_ref().expect("typo detected");
        assert_eq!(hint.wrong_term, "小棉奥");
        assert_eq!(hint.suggested_term, "小棉袄");
        assert!(cues[1].typo_hint.is_none());
    }

    #[test]
    fn waveform_peaks_downsamples_and_normalizes() {
        let mut samples = vec![0i16; 320];
        for s in &mut samples[80..160] {
            *s = 16_384;
        }
        for s in &mut samples[160..240] {
            *s = 8_192;
        }
        let peaks = compute_waveform_peaks(&samples, 4);
        assert_eq!(peaks.len(), 4);
        assert!((peaks[0] - 0.04).abs() < 1e-4);
        assert!((peaks[1] - 1.0).abs() < 1e-4);
        assert!((peaks[2] - 0.5).abs() < 1e-4);
        assert!((peaks[3] - 0.04).abs() < 1e-4);
        assert!(compute_waveform_peaks(&[], 160).is_empty());
    }

    #[test]
    fn bundled_binary_beats_user_writable_and_verifies_sha256() {
        let dir = tempfile::tempdir().unwrap();
        let bundled = dir.path().join("bundled_ffmpeg");
        let system = dir.path().join("sys_ffmpeg");
        let writable = dir.path().join("user_ffmpeg");
        fs::write(&bundled, b"official-ffmpeg-bytes").unwrap();
        fs::write(&system, b"system-ffmpeg-bytes").unwrap();
        fs::write(&writable, b"evil-ffmpeg-bytes").unwrap();
        let good_hash = file_sha256_hex(&bundled).unwrap();

        let root_canon = fs::canonicalize(dir.path()).unwrap();
        // Bundled wins over system and writable even in non-commercial mode.
        let picked = select_binary_candidate(
            &[bundled.clone()],
            &[root_canon.clone()],
            &[system.clone()],
            &[writable.clone()],
            false,
            Some(&good_hash),
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            picked,
            dunce::simplified(&fs::canonicalize(&bundled).unwrap()).to_path_buf()
        );

        // Commercial mode rejects writable fallback and refuses PATH when manifest hash is set.
        let refused_missing = select_binary_candidate(
            &[dir.path().join("missing")],
            &[root_canon.clone()],
            &[system.clone()],
            &[writable.clone()],
            true,
            Some(&good_hash),
        )
        .unwrap_err();
        assert_eq!(refused_missing.code, "BINARY_INTEGRITY_FAILED");

        let commercial_no_manifest = select_binary_candidate(
            &[],
            &[root_canon.clone()],
            &[],
            &[writable.clone()],
            true,
            None,
        )
        .unwrap();
        assert!(commercial_no_manifest.is_none());

        #[cfg(unix)]
        {
            let outside_dir = tempfile::tempdir().unwrap();
            let outside_bin = outside_dir.path().join("evil_ffmpeg");
            fs::write(&outside_bin, b"outside").unwrap();
            let symlink_in_bundle = dir.path().join("ffmpeg_link");
            std::os::unix::fs::symlink(&outside_bin, &symlink_in_bundle).unwrap();
            let refused_link = select_binary_candidate(
                &[symlink_in_bundle],
                &[root_canon],
                &[],
                &[],
                true,
                None,
            )
            .unwrap_err();
            assert_eq!(refused_link.code, "BINARY_INTEGRITY_FAILED");
        }

        // Tampering the binary invalidates SHA-256 verification.
        verify_binary_sha256(&bundled, &good_hash).unwrap();
        fs::write(&bundled, b"tampered-ffmpeg-bytes").unwrap();
        let err = verify_binary_sha256(&bundled, &good_hash).unwrap_err();
        assert_eq!(err.code, "BINARY_INTEGRITY_FAILED");
    }

    #[test]
    fn detect_typo_skips_punctuation_and_known_glossary_terms() {
        let glossary = vec![
            "苏清雪".to_string(),
            "苏清荷".to_string(),
            "陆衡".to_string(),
            "李二狗".to_string(),
            "断魂墩".to_string(),
            "小棉袄".to_string(),
        ];
        // Known sibling character names and punctuation-spanning windows must not false-positive.
        assert!(detect_typo_in_text("苏清雪看向窗外", &glossary).is_none());
        assert!(detect_typo_in_text("王屠逼死我老娘，衡哥替我报了仇", &glossary).is_none());
        assert!(detect_typo_in_text("喊道：二狗！快跑", &glossary).is_none());

        // Real 1-char typos still trigger hints.
        let hit1 = detect_typo_in_text("快回断混墩集合", &glossary).unwrap();
        assert_eq!(hit1.wrong_term, "断混墩");
        assert_eq!(hit1.suggested_term, "断魂墩");

        let hit2 = detect_typo_in_text("穿上这件小棉奥", &glossary).unwrap();
        assert_eq!(hit2.wrong_term, "小棉奥");
        assert_eq!(hit2.suggested_term, "小棉袄");
    }

    #[test]
    fn filter_complex_script_flag_handles_ffmpeg_versions() {
        for modern in [
            "ffmpeg version 9.1-essentials_build-www.gyan.dev Copyright (c) 2000-2026",
            "ffmpeg version 8.1.2 Copyright (c) 2000-2026",
            "ffmpeg version 7.0 Copyright (c) 2000-2024",
            "ffmpeg version n7.1.1-1-gabcdef",
            "ffmpeg version N-118234-gabcdef",
        ] {
            assert_eq!(
                select_filter_complex_script_flag_from_version(modern),
                "-/filter_complex",
                "unexpected flag for {modern}"
            );
        }
        for legacy in [
            "ffmpeg version 6.1.1 Copyright (c) 2000-2023",
            "ffmpeg version 5.1.4 Copyright (c) 2000-2023",
            "ffmpeg version 7:6.1.1-3ubuntu5 Copyright (c) 2000-2023",
        ] {
            assert_eq!(
                select_filter_complex_script_flag_from_version(legacy),
                "-filter_complex_script",
                "unexpected flag for {legacy}"
            );
        }
    }
}
