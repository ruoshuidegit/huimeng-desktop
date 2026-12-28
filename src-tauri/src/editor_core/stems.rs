use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::draft::merge_intervals;
use super::ffmpeg::{make_command, FfmpegTools};
use super::model::{
    now_iso, AudioClip, ClipZipEntry, ClipsZipExportReport, EditorError, ProjectFile,
    StemFileEntry, StemsExportReport, SubtitleCue,
};
use super::render::{
    build_audio_automation_filter, build_encoder_args, build_smooth_duck_filter, canonical_path_key,
    format_atempo_chain,
};

#[derive(Debug, Clone)]
pub enum ZipSource {
    File(PathBuf),
    Bytes(Vec<u8>),
}

#[derive(Debug, Clone)]
pub struct ZipEntry {
    pub name: String,
    pub source: ZipSource,
}

/// Standard IEEE 802.3 CRC-32 (`0xEDB88320` reflected polynomial).
pub fn crc32_update(mut crc: u32, data: &[u8]) -> u32 {
    crc = !crc;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

pub fn crc32_bytes(data: &[u8]) -> u32 {
    crc32_update(0, data)
}

fn stream_file_hashes(path: &Path) -> Result<(u64, u32, String), EditorError> {
    let file = File::open(path)
        .map_err(|e| EditorError::io_error(format!("读取分轨文件失败 {}: {e}", path.display())))?;
    let mut reader = BufReader::new(file);
    let mut buf = vec![0u8; 256 * 1024];
    let mut total: u64 = 0;
    let mut crc: u32 = 0;
    let mut sha = Sha256::new();
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|e| EditorError::io_error(format!("流式读取分轨失败: {e}")))?;
        if n == 0 {
            break;
        }
        let slice = &buf[..n];
        total = total.saturating_add(n as u64);
        crc = crc32_update(crc, slice);
        sha.update(slice);
    }
    Ok((total, crc, hex::encode(sha.finalize())))
}

/// Atomically write an uncompressed (`ZIP_STORED`, UTF-8 bit `0x0800`) standard ZIP archive.
pub fn write_stored_zip(zip_path: &Path, entries: &[ZipEntry]) -> Result<u64, EditorError> {
    if entries.is_empty() {
        return Err(EditorError::invalid_input("分轨打包条目不能为空"));
    }
    let clean_dest = dunce::simplified(zip_path).to_path_buf();
    if let Some(parent) = clean_dest.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| EditorError::io_error(format!("创建分轨导出目录失败: {e}")))?;
    }
    let tmp_path = clean_dest.with_extension("zip.tmp");

    struct CdRecord {
        name_bytes: Vec<u8>,
        crc: u32,
        size: u32,
        offset: u32,
    }

    let write_res: Result<u64, EditorError> = (|| {
        let file = File::create(&tmp_path)
            .map_err(|e| EditorError::io_error(format!("创建 ZIP 临时文件失败: {e}")))?;
        let mut w = BufWriter::new(file);
        let mut offset: u64 = 0;
        let mut cds: Vec<CdRecord> = Vec::with_capacity(entries.len());
        let mut copy_buf = vec![0u8; 256 * 1024];

        for entry in entries {
            let name_bytes = entry.name.as_bytes().to_vec();
            let name_len = u16::try_from(name_bytes.len())
                .map_err(|_| EditorError::invalid_input("ZIP 条目文件名过长"))?;

            let (size_u64, crc) = match &entry.source {
                ZipSource::Bytes(b) => (b.len() as u64, crc32_bytes(b)),
                ZipSource::File(p) => {
                    let (sz, c, _) = stream_file_hashes(p)?;
                    (sz, c)
                }
            };
            let size_u32 = u32::try_from(size_u64).map_err(|_| {
                EditorError::invalid_input(format!("分轨文件超过经典 4GB ZIP 上限: {}", entry.name))
            })?;
            let offset_u32 = u32::try_from(offset).map_err(|_| {
                EditorError::invalid_input("分轨 ZIP 总大小超过经典 4GB 上限，请改选 MP3 256k")
            })?;

            // Local file header (30 bytes + filename).
            w.write_all(&0x0403_4b50_u32.to_le_bytes())
                .and_then(|_| w.write_all(&20_u16.to_le_bytes())) // version needed 2.0
                .and_then(|_| w.write_all(&0x0800_u16.to_le_bytes())) // UTF-8 flag
                .and_then(|_| w.write_all(&0_u16.to_le_bytes())) // method = STORED
                .and_then(|_| w.write_all(&0_u16.to_le_bytes())) // mod time
                .and_then(|_| w.write_all(&0x5421_u16.to_le_bytes())) // mod date (2022-01-01)
                .and_then(|_| w.write_all(&crc.to_le_bytes()))
                .and_then(|_| w.write_all(&size_u32.to_le_bytes()))
                .and_then(|_| w.write_all(&size_u32.to_le_bytes()))
                .and_then(|_| w.write_all(&name_len.to_le_bytes()))
                .and_then(|_| w.write_all(&0_u16.to_le_bytes())) // extra len
                .and_then(|_| w.write_all(&name_bytes))
                .map_err(|e| EditorError::io_error(format!("写入 ZIP 文件头失败: {e}")))?;
            offset = offset.saturating_add(30 + name_bytes.len() as u64);

            match &entry.source {
                ZipSource::Bytes(b) => {
                    w.write_all(b)
                        .map_err(|e| EditorError::io_error(format!("写入 ZIP 数据失败: {e}")))?;
                }
                ZipSource::File(p) => {
                    let f = File::open(p)
                        .map_err(|e| EditorError::io_error(format!("打开分轨文件失败: {e}")))?;
                    let mut r = BufReader::new(f);
                    loop {
                        let n = r
                            .read(&mut copy_buf)
                            .map_err(|e| EditorError::io_error(format!("复制分轨字节失败: {e}")))?;
                        if n == 0 {
                            break;
                        }
                        w.write_all(&copy_buf[..n])
                            .map_err(|e| EditorError::io_error(format!("写入 ZIP 载荷失败: {e}")))?;
                    }
                }
            }
            offset = offset.saturating_add(size_u64);

            cds.push(CdRecord {
                name_bytes,
                crc,
                size: size_u32,
                offset: offset_u32,
            });
        }

        let cd_offset = u32::try_from(offset).map_err(|_| {
            EditorError::invalid_input("分轨 ZIP 偏移超出 4GB 上限，请改选 MP3 格式")
        })?;
        let mut cd_size: u64 = 0;

        for cd in &cds {
            let name_len = cd.name_bytes.len() as u16;
            w.write_all(&0x0201_4b50_u32.to_le_bytes())
                .and_then(|_| w.write_all(&0x0314_u16.to_le_bytes())) // made by UNIX 2.0
                .and_then(|_| w.write_all(&20_u16.to_le_bytes())) // needed 2.0
                .and_then(|_| w.write_all(&0x0800_u16.to_le_bytes())) // UTF-8 flag
                .and_then(|_| w.write_all(&0_u16.to_le_bytes())) // STORED
                .and_then(|_| w.write_all(&0_u16.to_le_bytes())) // time
                .and_then(|_| w.write_all(&0x5421_u16.to_le_bytes())) // date
                .and_then(|_| w.write_all(&cd.crc.to_le_bytes()))
                .and_then(|_| w.write_all(&cd.size.to_le_bytes()))
                .and_then(|_| w.write_all(&cd.size.to_le_bytes()))
                .and_then(|_| w.write_all(&name_len.to_le_bytes()))
                .and_then(|_| w.write_all(&0_u16.to_le_bytes())) // extra
                .and_then(|_| w.write_all(&0_u16.to_le_bytes())) // comment
                .and_then(|_| w.write_all(&0_u16.to_le_bytes())) // disk start
                .and_then(|_| w.write_all(&0_u16.to_le_bytes())) // internal attrs
                .and_then(|_| w.write_all(&(0o100644_u32 << 16).to_le_bytes())) // external attrs
                .and_then(|_| w.write_all(&cd.offset.to_le_bytes()))
                .and_then(|_| w.write_all(&cd.name_bytes))
                .map_err(|e| EditorError::io_error(format!("写入 ZIP 中央目录失败: {e}")))?;
            cd_size = cd_size.saturating_add(46 + cd.name_bytes.len() as u64);
        }

        let count_u16 = u16::try_from(cds.len())
            .map_err(|_| EditorError::invalid_input("ZIP 条目总数超过上限"))?;
        let cd_size_u32 = u32::try_from(cd_size)
            .map_err(|_| EditorError::invalid_input("ZIP 中央目录大小超出上限"))?;

        // End of Central Directory (22 bytes).
        w.write_all(&0x0605_4b50_u32.to_le_bytes())
            .and_then(|_| w.write_all(&0_u16.to_le_bytes()))
            .and_then(|_| w.write_all(&0_u16.to_le_bytes()))
            .and_then(|_| w.write_all(&count_u16.to_le_bytes()))
            .and_then(|_| w.write_all(&count_u16.to_le_bytes()))
            .and_then(|_| w.write_all(&cd_size_u32.to_le_bytes()))
            .and_then(|_| w.write_all(&cd_offset.to_le_bytes()))
            .and_then(|_| w.write_all(&0_u16.to_le_bytes()))
            .map_err(|e| EditorError::io_error(format!("写入 ZIP 结束记录失败: {e}")))?;

        w.flush()
            .map_err(|e| EditorError::io_error(format!("刷新 ZIP 缓冲区失败: {e}")))?;
        let inner = w
            .into_inner()
            .map_err(|e| EditorError::io_error(format!("提交 ZIP 文件句柄失败: {e}")))?;
        inner
            .sync_all()
            .map_err(|e| EditorError::io_error(format!("同步 ZIP 落盘失败: {e}")))?;

        let total_zip_bytes = fs::metadata(&tmp_path).map(|m| m.len()).unwrap_or(0);
        fs::rename(&tmp_path, &clean_dest)
            .map_err(|e| EditorError::io_error(format!("原子替换分轨 ZIP 失败: {e}")))?;
        Ok(total_zip_bytes)
    })();

    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_res
}

fn format_srt_timestamp(ms: u64) -> String {
    let h = ms / 3_600_000;
    let m = (ms % 3_600_000) / 60_000;
    let s = (ms % 60_000) / 1_000;
    let rem = ms % 1_000;
    format!("{h:02}:{m:02}:{s:02},{rem:03}")
}

/// Format subtitles into UTF-8 SRT text sorted by `start_ms`.
pub fn format_srt_from_cues(cues: &[SubtitleCue]) -> String {
    let mut ordered: Vec<&SubtitleCue> = cues.iter().filter(|c| c.end_ms > c.start_ms).collect();
    ordered.sort_by_key(|c| (c.start_ms, c.end_ms));
    let mut out = String::new();
    for (idx, cue) in ordered.iter().enumerate() {
        out.push_str(&format!(
            "{}\n{} --> {}\n{}\n\n",
            idx + 1,
            format_srt_timestamp(cue.start_ms),
            format_srt_timestamp(cue.end_ms),
            cue.text.trim()
        ));
    }
    out
}

/// 导出 SRT 时仅对展示副本应用敏感字单向替换，保留原字幕不变。
pub fn format_srt_from_cues_with_packaging(
    cues: &[SubtitleCue],
    packaging: &super::styles::Packaging,
) -> String {
    let mut ordered: Vec<&SubtitleCue> = cues.iter().filter(|c| c.end_ms > c.start_ms).collect();
    ordered.sort_by_key(|c| (c.start_ms, c.end_ms));
    let mut out = String::new();
    for (idx, cue) in ordered.iter().enumerate() {
        let display = packaging.apply_subtitle_display(cue.text.trim());
        out.push_str(&format!(
            "{}\n{} --> {}\n{}\n\n",
            idx + 1,
            format_srt_timestamp(cue.start_ms),
            format_srt_timestamp(cue.end_ms),
            display
        ));
    }
    out
}

fn stem_codec_args(format: &str) -> Vec<&'static str> {
    if format == "mp3" {
        vec!["-ar", "48000", "-ac", "2", "-c:a", "libmp3lame", "-b:a", "256k"]
    } else {
        vec!["-ar", "48000", "-ac", "2", "-c:a", "pcm_s16le"]
    }
}

fn run_ffmpeg_audio_filter(
    tools: &FfmpegTools,
    inputs: &[PathBuf],
    filter_text: &str,
    map_label: &str,
    script_path: &Path,
    format: &str,
    out_path: &Path,
) -> Result<(), EditorError> {
    fs::write(script_path, filter_text)
        .map_err(|e| EditorError::io_error(format!("写入分轨滤镜脚本失败: {e}")))?;

    let mut cmd = make_command(&tools.ffmpeg_bin);
    cmd.args(["-y", "-hide_banner", "-loglevel", "error"]);
    for p in inputs {
        cmd.arg("-i").arg(p);
    }
    cmd.arg(super::ffmpeg::filter_complex_script_flag(&tools.ffmpeg_bin)).arg(script_path);
    cmd.args(["-map", map_label, "-vn"]);
    cmd.args(stem_codec_args(format));
    cmd.arg(dunce::simplified(out_path));

    let out = cmd
        .output()
        .map_err(|e| EditorError::io_error(format!("执行 FFmpeg 分轨渲染失败: {e}")))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(EditorError::io_error(format!(
            "FFmpeg 分轨渲染失败: {}",
            stderr.chars().take(400).collect::<String>()
        )));
    }
    Ok(())
}

fn sanitize_stem_prefix(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' || c as u32 >= 0x4e00 {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.trim_matches('_').is_empty() {
        "project".to_string()
    } else {
        cleaned.trim_matches('_').to_string()
    }
}

fn render_audio_track_stem(
    tools: &FfmpegTools,
    clips: &[AudioClip],
    ducking: &super::dialogue::Ducking,
    track_vol: f64,
    total_s: f64,
    script_path: &Path,
    format: &str,
    out_path: &Path,
) -> Result<bool, EditorError> {
    let mut active: Vec<AudioClip> = clips
        .iter()
        .filter(|c| !c.muted && c.duration_ms > 0)
        .cloned()
        .collect();
    active.sort_by_key(|c| (c.start_ms, c.clip_id.clone()));
    if active.is_empty() {
        return Ok(false);
    }

    let mut inputs: Vec<PathBuf> = Vec::new();
    let mut path_to_idx: HashMap<String, usize> = HashMap::new();
    for c in &active {
        let p = Path::new(&c.path);
        if !p.is_file() {
            return Err(EditorError::not_found(format!("音频素材不存在: {}", c.path)));
        }
        let key = canonical_path_key(p);
        if !path_to_idx.contains_key(&key) {
            path_to_idx.insert(key, inputs.len());
            inputs.push(dunce::simplified(p).to_path_buf());
        }
    }

    let mut filters = Vec::new();
    let mut labels = Vec::new();
    for (idx, clip) in active.iter().enumerate() {
        let key = canonical_path_key(Path::new(&clip.path));
        let in_idx = path_to_idx[&key];
        let src_start = clip.source_in_ms as f64 / 1000.0;
        let raw_end = clip.source_in_ms.saturating_add(clip.effective_source_duration_ms());
        let capped_end = if clip.source_duration_ms > 0 {
            raw_end.min(clip.source_duration_ms)
        } else {
            raw_end
        };
        let src_end = capped_end as f64 / 1000.0;
        if src_end <= src_start + 0.01 {
            continue;
        }
        let tempo = format_atempo_chain(clip.speed);
        let vol = (clip.volume * track_vol).clamp(0.0, 5.0);
        let rendered_dur_s = ((src_end - src_start) / clip.speed.max(0.1)).max(0.01);
        let mut auto_filter = build_audio_automation_filter(clip, rendered_dur_s);
        auto_filter.push_str(&ducking.filter(clip));
        let delay = if clip.start_ms > 0 {
            format!(",adelay={}:all=1", clip.start_ms)
        } else {
            String::new()
        };
        let tag = format!("s_{idx}");
        filters.push(format!(
            "[{in_idx}:a]atrim=start={src_start:.3}:end={src_end:.3},asetpts=PTS-STARTPTS{tempo},aresample=48000,aformat=sample_fmts=fltp:channel_layouts=stereo{auto_filter},volume={vol:.3}{delay}[{tag}]"
        ));
        labels.push(format!("[{tag}]"));
    }

    if labels.is_empty() {
        return Ok(false);
    }
    if labels.len() == 1 {
        filters.push(format!(
            "{}alimiter=limit=0.98:level=0:latency=1,apad=whole_dur={total_s:.3},atrim=0:{total_s:.3}[stem]",
            labels[0]
        ));
    } else {
        filters.push(format!(
            "{}amix=inputs={}:duration=longest:dropout_transition=0:normalize=0,alimiter=limit=0.98:level=0:latency=1,apad=whole_dur={total_s:.3},atrim=0:{total_s:.3}[stem]",
            labels.concat(),
            labels.len()
        ));
    }

    run_ffmpeg_audio_filter(
        tools,
        &inputs,
        &filters.join(";\n"),
        "[stem]",
        script_path,
        format,
        out_path,
    )?;
    Ok(true)
}

fn active_dub_clips(project: &ProjectFile) -> Vec<AudioClip> {
    project
        .audio_clips
        .iter()
        .filter(|c| !c.muted && c.duration_ms > 0 && c.track_id == "a2")
        .cloned()
        .collect()
}

/// 分轨包和剪映共用同一条 A1，按工程时间拼接，避免播放器对每段各自取整。
fn render_original_stem(
    tools: &FfmpegTools,
    project: &ProjectFile,
    dub_clips: &[AudioClip],
    apply_ducking: bool,
    script_path: &Path,
    format: &str,
    output: &Path,
) -> Result<bool, EditorError> {
    let Some(v_track) = project.primary_video_track() else {
        return Ok(false);
    };
    let mix = &project.audio_mix;
    if mix.mute_original_audio
        || mix.original_volume <= 0.001
        || v_track.muted
        || v_track.volume <= 0.0
    {
        return Ok(false);
    }

    let mut v_clips = v_track.clips.clone();
    v_clips.sort_by_key(|c| c.start_ms);
    let mut v_inputs = Vec::new();
    let mut media_idx = HashMap::new();
    for clip in &v_clips {
        if clip.muted
            || clip.volume <= 0.0
            || clip.duration_ms == 0
            || media_idx.contains_key(&clip.media_id)
        {
            continue;
        }
        let asset = project
            .find_media(&clip.media_id)
            .ok_or_else(|| EditorError::not_found(format!("缺少源媒体 {}", clip.media_id)))?;
        if !asset.has_audio {
            continue;
        }
        let path = Path::new(&asset.path);
        if !path.is_file() {
            return Err(EditorError::not_found(format!(
                "源视频文件不存在: {}",
                asset.path
            )));
        }
        media_idx.insert(clip.media_id.clone(), v_inputs.len());
        v_inputs.push(dunce::simplified(path).to_path_buf());
    }
    if v_inputs.is_empty() {
        return Ok(false);
    }
    let fps = if project.fps > 1.0 { project.fps } else { 30.0 };
    let resolved_jumps = project.resolved_time_jumps();
    let mut jump_black_after: HashMap<usize, u64> = HashMap::new();
    for (idx, tj) in &resolved_jumps {
        if *idx + 1 >= v_clips.len() {
            continue;
        }
        let gap = v_clips[*idx + 1]
            .start_ms
            .saturating_sub(v_clips[*idx].end_ms());
        if gap < tj.black_duration_ms {
            let b_frames = ((tj.black_duration_ms as f64) * fps / 1000.0)
                .round()
                .max(1.0) as u64;
            let b_ms = (b_frames as f64 * 1000.0 / fps).round() as u64;
            jump_black_after.insert(*idx, b_ms);
        }
    }
    let total_s = project.rendered_total_duration_ms().max(100) as f64 / 1000.0;
    let mut filters = Vec::new();
    let mut cat_inputs = String::new();
    let mut concat_count = 0usize;
    for (i, clip) in v_clips.iter().enumerate() {
        if let Some(in_idx) = media_idx.get(&clip.media_id) {
            let src_start = clip.source_in_ms as f64 / 1000.0;
            let src_end = (clip.source_in_ms + clip.source_used_ms()) as f64 / 1000.0;
            let speed = clip.speed.clamp(0.25, 4.0);
            let tempo = format_atempo_chain(speed);
            let vol = if clip.muted || v_track.muted {
                0.0
            } else {
                (clip.volume * v_track.volume).clamp(0.0, 5.0)
            };
            let timing = super::ffmpeg::clip_audio_timing(&v_clips, i);
            filters.push(format!(
                "[{in_idx}:a]atrim=start={src_start:.3}:end={src_end:.3},asetpts=PTS-STARTPTS{tempo},volume={vol:.3},aresample=48000,aformat=sample_fmts=fltp:channel_layouts=stereo{timing}[a{i}]"
            ));
        } else {
            let dur_s =
                (clip.duration_ms + super::ffmpeg::clip_gap_ms(&v_clips, i)) as f64 / 1000.0;
            filters.push(format!("anullsrc=r=48000:cl=stereo:d={dur_s:.3}[a{i}]"));
        }
        cat_inputs.push_str(&format!("[a{i}]"));
        concat_count += 1;
        if let Some(&b_ms) = jump_black_after.get(&i) {
            let b_dur_s = b_ms as f64 / 1000.0;
            filters.push(format!("anullsrc=r=48000:cl=stereo:d={b_dur_s:.3}[ab{i}]"));
            cat_inputs.push_str(&format!("[ab{i}]"));
            concat_count += 1;
        }
    }
    filters.push(format!(
        "{cat_inputs}concat=n={concat_count}:v=0:a=1[acat]"
    ));

    let dub_spans = if apply_ducking && mix.duck_original_on_dub {
        merge_intervals(dub_clips.iter().map(|c| (c.start_ms, c.end_ms())).collect())
    } else {
        Vec::new()
    };
    filters.push(build_smooth_duck_filter(
        &dub_spans,
        mix.original_volume.clamp(0.0, 3.0),
        mix.duck_gain,
    ));
    filters.push(format!(
        "[aorig]apad=whole_dur={total_s:.3},atrim=0:{total_s:.3}[stem]"
    ));

    run_ffmpeg_audio_filter(
        tools,
        &v_inputs,
        &filters.join(";\n"),
        "[stem]",
        script_path,
        format,
        output,
    )?;
    Ok(true)
}

/// 剪映草稿用连续、未做母带响度处理的 48 kHz 双声道 PCM，不包含配音和配乐本身。
pub(super) fn render_original_wav(
    tools: &FfmpegTools,
    project: &ProjectFile,
    output: &Path,
) -> Result<bool, EditorError> {
    let dir = output
        .parent()
        .ok_or_else(|| EditorError::invalid_input("原声轨输出目录无效"))?;
    let temp = tempfile::Builder::new()
        .prefix(".hm-a1-")
        .tempdir_in(dir)
        .map_err(|_| EditorError::io_error("无法创建原声轨临时目录"))?;
    let wav = temp.path().join("original.wav");
    let dub_clips: Vec<AudioClip> = active_dub_clips(project)
        .into_iter()
        .filter_map(|mut clip| {
            let (s, e) = project.shift_interval_for_time_jumps(clip.start_ms, clip.end_ms())?;
            clip.start_ms = s;
            clip.duration_ms = e - s;
            Some(clip)
        })
        .collect();
    if !render_original_stem(
        tools,
        project,
        &dub_clips,
        true,
        &temp.path().join("a1.filter"),
        "wav",
        &wav,
    )? {
        return Ok(false);
    }
    fs::hard_link(&wav, output)
        .map_err(|_| EditorError::io_error("无法保存原声轨，请检查同名文件或目录权限"))?;
    Ok(true)
}

/// 预览只缓存一条按主轨时间排列的原声。音量、静音和配音闪避由播放器实时处理。
#[derive(Default)]
pub(crate) struct PreviewAudio {
    current: Option<(String, tempfile::TempDir)>,
}

impl PreviewAudio {
    pub(crate) fn clear(&mut self) {
        self.current = None;
    }

    fn key(project: &ProjectFile) -> Result<String, EditorError> {
        let track = project.primary_video_track()
            .ok_or_else(|| EditorError::invalid_input("当前工程没有主视频轨"))?;
        let mut hash = Sha256::new();
        hash.update(project.project_id.as_bytes());
        for clip in &track.clips {
            let media = project.find_media(&clip.media_id)
                .ok_or_else(|| EditorError::not_found("无法定位原声素材"))?;
            let version = super::av_sync::stamp(Path::new(&media.path))?;
            serde_json::to_writer(&mut hash, &(
                &media.path, version, media.has_audio, clip.start_ms, clip.duration_ms,
                clip.source_in_ms, clip.speed, clip.muted || clip.volume <= 0.,
            )).map_err(|_| EditorError::invalid_input("无法核对预览时间轴"))?;
        }
        Ok(hex::encode(hash.finalize()))
    }

    pub(crate) fn prepare(
        &mut self, mut project: ProjectFile, dir: &Path,
    ) -> Result<Option<PathBuf>, EditorError> {
        // 双声道 PCM 每秒 192 KB。长工程超出临时缓存预算时继续使用视频内嵌原声。
        if project.total_duration_ms().saturating_mul(192) > 512 * 1024 * 1024 {
            return Ok(None);
        }
        let key = Self::key(&project)?;
        if let Some((saved, folder)) = &self.current {
            let file = folder.path().join("preview.wav");
            if saved == &key && folder.path().parent() == Some(dir) && file.is_file() {
                return Ok(Some(file));
            }
        }
        project.audio_mix = Default::default();
        project.audio_clips.clear();
        project.time_jumps.clear();
        project.ending_preset = None;
        if let Some(track) = project.primary_video_track_mut() {
            track.muted = false;
            track.volume = 1.;
            for clip in &mut track.clips {
                // 静音片段在切点处也应逐样本保持无声，避免等待下一次 UI 刷新才静音。
                clip.muted |= clip.volume <= 0.;
                clip.volume = 1.;
            }
        }
        fs::create_dir_all(dir).map_err(|_| EditorError::io_error("无法准备原声缓存目录"))?;
        let folder = tempfile::Builder::new().prefix("preview-a1-").tempdir_in(dir)
            .map_err(|_| EditorError::io_error("无法创建原声预览目录"))?;
        let file = folder.path().join("preview.wav");
        let tools = super::ffmpeg::resolve_ffmpeg_tools()?;
        if !render_original_wav(&tools, &project, &file)? {
            return Ok(None);
        }
        if Self::key(&project)? != key {
            return Err(EditorError::invalid_input("素材已更新，请重新播放"));
        }
        self.current = Some((key, folder));
        Ok(Some(file))
    }
}

pub fn export_project_stems(
    tools: &FfmpegTools,
    project: &mut ProjectFile,
    project_path: &Path,
    work_dir: &Path,
    params: &Value,
) -> Result<StemsExportReport, EditorError> {
    let format = params["format"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("wav")
        .to_ascii_lowercase();
    if format != "wav" && format != "mp3" {
        return Err(EditorError::invalid_input(format!(
            "不支持的分轨格式 {format}，仅支持 wav / mp3"
        )));
    }
    let apply_ducking = params["apply_ducking"].as_bool().unwrap_or(true);
    let include_subtitles = params["include_subtitles"].as_bool().unwrap_or(true);
    let target_lufs = params["target_lufs"]
        .as_f64()
        .unwrap_or(project.target_lufs)
        .clamp(-30.0, -5.0);

    let default_zip = project_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(format!("{}_stems.zip", sanitize_stem_prefix(&project.name)));
    let zip_path = params["output_path"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or(default_zip);

    let stems_dir = work_dir.join("stems_tmp");
    if stems_dir.exists() {
        let _ = fs::remove_dir_all(&stems_dir);
    }
    fs::create_dir_all(&stems_dir)
        .map_err(|e| EditorError::io_error(format!("创建分轨临时目录失败: {e}")))?;

    let res: Result<StemsExportReport, EditorError> = (|| {
        let total_ms = project.rendered_total_duration_ms().max(100);
        let total_s = total_ms as f64 / 1000.0;
        let has_time_jumps = !project.time_jump_shifts_ms().is_empty();
        let mix = project.audio_mix.clone();
        let mut dub_clips = active_dub_clips(project);
        let mut bgm_clips: Vec<AudioClip> = project
            .audio_clips
            .iter()
            .filter(|c| !c.muted && c.duration_ms > 0 && c.track_id == "a3")
            .cloned()
            .collect();
        if mix.bgm_seamless_non_overlap == Some(true) {
            super::automix::enforce_bgm_seamless_non_overlap(&mut bgm_clips, &mix);
        }
        if has_time_jumps {
            dub_clips = dub_clips
                .into_iter()
                .filter_map(|mut clip| {
                    let (s, e) = project.shift_interval_for_time_jumps(clip.start_ms, clip.end_ms())?;
                    clip.start_ms = s;
                    clip.duration_ms = e - s;
                    Some(clip)
                })
                .collect();
            bgm_clips = bgm_clips
                .into_iter()
                .filter_map(|mut clip| {
                    let (s, e) = project.shift_interval_for_time_jumps(clip.start_ms, clip.end_ms())?;
                    clip.start_ms = s;
                    clip.duration_ms = e - s;
                    Some(clip)
                })
                .collect();
        }

        let mut rendered_audio_stems: Vec<(String, String, PathBuf)> = Vec::new();

        // 1. A1 Original Video Audio Stem
        let (a1_muted, a1_vol, _) = super::model::effective_audio_track_state(project, "a1");
        let original_name = format!("01_A1_原声.{format}");
        let original_out = stems_dir.join(&original_name);
        if !a1_muted
            && a1_vol > 0.001
            && render_original_stem(
                tools,
                project,
                &dub_clips,
                apply_ducking,
                &stems_dir.join("a1.filter"),
                &format,
                &original_out,
            )?
        {
            rendered_audio_stems.push((original_name, "a1_original".to_string(), original_out));
        }

        let ducking = if apply_ducking {
            super::dialogue::Ducking::for_export(project, tools)?
        } else {
            super::dialogue::Ducking::new(&mix, vec![], 0)
        };
        // 2. A2 Dubbing Stem
        let (a2_muted, a2_vol, _) = super::model::effective_audio_track_state(project, "a2");
        let dub_name = format!("02_A2_配音.{format}");
        let dub_out = stems_dir.join(&dub_name);
        if !a2_muted
            && a2_vol > 0.001
            && render_audio_track_stem(
                tools,
                &dub_clips,
                &ducking,
                a2_vol,
                total_s,
                &stems_dir.join("a2.filter"),
                &format,
                &dub_out,
            )?
        {
            rendered_audio_stems.push((dub_name, "a2_dubbing".to_string(), dub_out));
        }

        // 3. A3 BGM Stem (with 32-keypoint Auto-Mix + fades)
        let (a3_muted, a3_vol, _) = super::model::effective_audio_track_state(project, "a3");
        let bgm_name = format!("03_A3_BGM配乐.{format}");
        let bgm_out = stems_dir.join(&bgm_name);
        if !a3_muted
            && a3_vol > 0.001
            && render_audio_track_stem(
                tools,
                &bgm_clips,
                &ducking,
                a3_vol,
                total_s,
                &stems_dir.join("a3.filter"),
                &format,
                &bgm_out,
            )?
        {
            rendered_audio_stems.push((bgm_name, "a3_bgm".to_string(), bgm_out));
        }

        for (tid, stem_file, stem_kind) in [
            ("a4", format!("04_A4_环境底声.{format}"), "a4_ambient"),
            ("a5", format!("05_A5_动作拟音.{format}"), "a5_sfx_action"),
            ("a6", format!("06_A6_剧情提示音.{format}"), "a6_sfx_cue"),
        ] {
            let (muted, vol, _) = super::model::effective_audio_track_state(project, tid);
            if muted || vol <= 0.001 {
                continue;
            }
            let mut extra_clips: Vec<AudioClip> = project
                .audio_clips
                .iter()
                .filter(|c| !c.muted && c.duration_ms > 0 && c.track_id == tid)
                .cloned()
                .collect();
            if has_time_jumps {
                extra_clips = extra_clips
                    .into_iter()
                    .filter_map(|mut clip| {
                        let (s, e) = project.shift_interval_for_time_jumps(clip.start_ms, clip.end_ms())?;
                        clip.start_ms = s;
                        clip.duration_ms = e - s;
                        Some(clip)
                    })
                    .collect();
            }
            let extra_out = stems_dir.join(&stem_file);
            if render_audio_track_stem(
                tools,
                &extra_clips,
                &ducking,
                vol,
                total_s,
                &stems_dir.join(format!("{tid}.filter")),
                &format,
                &extra_out,
            )? {
                rendered_audio_stems.push((stem_file, stem_kind.to_string(), extra_out));
            }
        }

        if let Some(ep) = project.ending_preset.as_ref().filter(|e| e.enabled) {
            if let Some(sfx_raw) = ep.ending_sfx_path.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                let sfx_path = PathBuf::from(sfx_raw);
                if sfx_path.is_file() {
                    let fps = if project.fps > 1.0 { project.fps } else { 30.0 };
                    let freeze_frames = ((ep.freeze_duration_ms.clamp(200, 3000) as f64) * fps / 1000.0)
                        .round()
                        .max(1.0);
                    let freeze_ms_len = (freeze_frames * 1000.0 / fps).round() as u64;
                    let freeze_start_ms = total_ms.saturating_sub(freeze_ms_len);
                    let start_ms = (freeze_start_ms as i64 + ep.ending_sfx_offset_ms).max(0) as u64;
                    let avail_s = (total_ms.saturating_sub(start_ms) as f64 / 1000.0).max(0.05);
                    let gain_lin = 10f64.powf(ep.ending_sfx_gain_db.clamp(-24.0, 6.0) / 20.0);
                    let fade_s = (ep.ending_sfx_fade_out_ms as f64 / 1000.0).clamp(0.0, avail_s);
                    let fade_expr = if fade_s > 0.005 {
                        let st = (avail_s - fade_s).max(0.0);
                        format!(",aeval='val(ch)*if(gte(t,{st:.4}),pow(cos(PI/2*clip((t-{st:.4})/{fade_s:.4},0,1)),2),1)':c=same")
                    } else {
                        String::new()
                    };
                    let delay = if start_ms > 0 { format!(",adelay={start_ms}:all=1") } else { String::new() };
                    let sfx_name = format!("07_片尾音效.{format}");
                    let sfx_out = stems_dir.join(&sfx_name);
                    let sfx_filter = format!(
                        "[0:a]atrim=0:{avail_s:.3},asetpts=PTS-STARTPTS,aresample=48000,aformat=sample_fmts=fltp:channel_layouts=stereo{fade_expr},volume={gain_lin:.4}{delay},apad=whole_dur={total_s:.3},atrim=0:{total_s:.3}[endsfx]"
                    );
                    run_ffmpeg_audio_filter(
                        tools,
                        &[sfx_path],
                        &sfx_filter,
                        "[endsfx]",
                        &stems_dir.join("ending_sfx.filter"),
                        &format,
                        &sfx_out,
                    )?;
                    rendered_audio_stems.push((sfx_name, "ending_sfx".to_string(), sfx_out));
                }
            }
        }

        if rendered_audio_stems.is_empty() && project.subtitles.is_empty() {
            return Err(EditorError::invalid_input(
                "当前工程没有任何可导出的音频分轨或字幕",
            ));
        }

        // 4. Master Bus Mix Stem (exact sum of rendered stems -> alimiter -> two-pass linear EBU R128 loudnorm TP=-2.8)
        if !rendered_audio_stems.is_empty() {
            let mix_name = format!("04_全轨混音_Mix.{format}");
            let mix_out = stems_dir.join(&mix_name);
            let stem_inputs: Vec<PathBuf> = rendered_audio_stems
                .iter()
                .map(|(_, _, p)| p.clone())
                .collect();
            let pre_norm = if stem_inputs.len() == 1 {
                format!("[0:a]apad=whole_dur={total_s:.3},atrim=0:{total_s:.3}")
            } else {
                let tags: String = (0..stem_inputs.len()).map(|i| format!("[{i}:a]")).collect();
                format!(
                    "{tags}amix=inputs={}:duration=longest:dropout_transition=0:normalize=0,alimiter=limit=0.98:level=0:latency=1,apad=whole_dur={total_s:.3},atrim=0:{total_s:.3}",
                    stem_inputs.len()
                )
            };
            let pass1_script = stems_dir.join("mix_pass1.filter");
            let pass1_filter = format!(
                "{pre_norm},loudnorm=I={target_lufs:.1}:TP=-2.8:LRA=11:print_format=json[mix]"
            );
            let pass1_stats = fs::write(&pass1_script, &pass1_filter)
                .ok()
                .and_then(|_| {
                    let mut cmd = make_command(&tools.ffmpeg_bin);
                    cmd.args(["-hide_banner", "-loglevel", "info"]);
                    for p in &stem_inputs {
                        cmd.arg("-i").arg(p);
                    }
                    cmd.arg(super::ffmpeg::filter_complex_script_flag(&tools.ffmpeg_bin))
                        .arg(&pass1_script)
                        .args(["-map", "[mix]", "-vn", "-f", "null", "-"]);
                    cmd.output().ok()
                })
                .filter(|out| out.status.success())
                .and_then(|out| {
                    super::ffmpeg::parse_loudnorm_stats(&String::from_utf8_lossy(&out.stderr))
                });
            let norm_filter =
                super::render::build_two_pass_loudnorm_filter(target_lufs, pass1_stats);
            let filter = format!("{pre_norm},{norm_filter}[mix]");
            run_ffmpeg_audio_filter(
                tools,
                &stem_inputs,
                &filter,
                "[mix]",
                &stems_dir.join("mix.filter"),
                &format,
                &mix_out,
            )?;
            rendered_audio_stems.push((mix_name, "master_mix".to_string(), mix_out));
        }

        let mut zip_entries: Vec<ZipEntry> = Vec::new();
        let mut report_entries: Vec<StemFileEntry> = Vec::new();

        for (filename, kind, path) in &rendered_audio_stems {
            let (size_bytes, _, sha256) = stream_file_hashes(path)?;
            report_entries.push(StemFileEntry {
                filename: filename.clone(),
                kind: kind.clone(),
                size_bytes,
                sha256,
            });
            zip_entries.push(ZipEntry {
                name: filename.clone(),
                source: ZipSource::File(path.clone()),
            });
        }

        // 5. Subtitle SRT
        if include_subtitles && !project.subtitles.is_empty() {
            let shifted_subs: Vec<SubtitleCue> = if has_time_jumps {
                project
                    .subtitles
                    .iter()
                    .filter_map(|cue| {
                        let (s, e) = project.shift_interval_for_time_jumps(cue.start_ms, cue.end_ms)?;
                        let mut c = cue.clone();
                        c.start_ms = s;
                        c.end_ms = e;
                        Some(c)
                    })
                    .collect()
            } else {
                project.subtitles.clone()
            };
            let srt_bytes =
                format_srt_from_cues_with_packaging(&shifted_subs, &project.packaging)
                    .into_bytes();
            let sha = hex::encode(Sha256::digest(&srt_bytes));
            let sz = srt_bytes.len() as u64;
            let name = "05_台词字幕.srt".to_string();
            report_entries.push(StemFileEntry {
                filename: name.clone(),
                kind: "subtitles_srt".to_string(),
                size_bytes: sz,
                sha256: sha,
            });
            zip_entries.push(ZipEntry {
                name,
                source: ZipSource::Bytes(srt_bytes),
            });
        }

        // 6. Stems Manifest JSON
        let shifted_markers: Vec<_> = if has_time_jumps {
            project
                .markers
                .iter()
                .map(|m| {
                    let mut next = m.clone();
                    next.at_ms = project.shift_ms_for_time_jumps(m.at_ms);
                    next
                })
                .collect()
        } else {
            project.markers.clone()
        };
        let manifest_val = json!({
            "project_id": project.project_id,
            "project_name": project.name,
            "revision": project.revision,
            "duration_ms": total_ms,
            "format": format,
            "target_lufs": target_lufs,
            "apply_ducking": apply_ducking,
            "bpm": project.last_rhythm.as_ref().and_then(|r| r.bpm),
            "markers": shifted_markers,
            "exported_at": now_iso(),
            "stems": report_entries
        });
        let manifest_bytes = serde_json::to_vec_pretty(&manifest_val)
            .map_err(|e| EditorError::io_error(format!("序列化分轨清单失败: {e}")))?;
        let m_sha = hex::encode(Sha256::digest(&manifest_bytes));
        let m_sz = manifest_bytes.len() as u64;
        report_entries.push(StemFileEntry {
            filename: "stems_manifest.json".to_string(),
            kind: "manifest".to_string(),
            size_bytes: m_sz,
            sha256: m_sha,
        });
        zip_entries.push(ZipEntry {
            name: "stems_manifest.json".to_string(),
            source: ZipSource::Bytes(manifest_bytes),
        });

        let total_size_bytes = write_stored_zip(&zip_path, &zip_entries)?;
        let clean_zip = dunce::simplified(&zip_path).display().to_string();
        Ok(StemsExportReport {
            zip_path: clean_zip,
            format,
            total_size_bytes,
            stem_count: report_entries.len(),
            stems: report_entries,
        })
    })();

    let _ = fs::remove_dir_all(&stems_dir);
    let report = res?;
    project.last_stems_export = Some(report.clone());
    project.touch();
    Ok(report)
}

fn strip_video_extension(label: &str) -> &str {
    let trimmed = label.trim();
    for ext in [".mp4", ".mov", ".m4v", ".mkv", ".webm", ".MP4", ".MOV", ".M4V", ".MKV", ".WEBM"] {
        if let Some(stem) = trimmed.strip_suffix(ext) {
            if !stem.is_empty() {
                return stem;
            }
        }
    }
    trimmed
}

/// Export every V1 timeline clip as an independent normalized MP4 + SHA-256 manifest ZIP.
pub fn export_project_clips_zip(
    tools: &FfmpegTools,
    project: &mut ProjectFile,
    project_path: &Path,
    work_dir: &Path,
    params: &Value,
) -> Result<ClipsZipExportReport, EditorError> {
    let include_audio = params["include_audio"].as_bool().unwrap_or(true);
    let v1 = project
        .primary_video_track()
        .ok_or_else(|| EditorError::not_found("当前工程缺少主视频轨 V1"))?;
    if v1.clips.is_empty() {
        return Err(EditorError::invalid_input("主视频轨 V1 为空，没有可导出的分镜片段"));
    }

    let default_zip = project_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(format!("{}_clips.zip", sanitize_stem_prefix(&project.name)));
    let zip_path = params["output_path"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or(default_zip);

    let clips_dir = work_dir.join("clips_zip_tmp");
    if clips_dir.exists() {
        let _ = fs::remove_dir_all(&clips_dir);
    }
    fs::create_dir_all(&clips_dir)
        .map_err(|e| EditorError::io_error(format!("创建分镜打包临时目录失败: {e}")))?;

    let w = project.width;
    let h = project.height;
    let fps = project.fps;
    let v_clips = v1.clips.clone();

    let res: Result<ClipsZipExportReport, EditorError> = (|| {
        let mut encoder_used = tools.encoder.clone();
        let mut zip_entries: Vec<ZipEntry> = Vec::with_capacity(v_clips.len() + 1);
        let mut report_clips: Vec<ClipZipEntry> = Vec::with_capacity(v_clips.len());

        for (idx, clip) in v_clips.iter().enumerate() {
            let asset = project
                .find_media(&clip.media_id)
                .ok_or_else(|| EditorError::not_found(format!("找不到视频素材 {}", clip.media_id)))?;
            let src_path = Path::new(&asset.path);
            if !src_path.is_file() {
                return Err(EditorError::not_found(format!("原视频文件不存在: {}", asset.path)));
            }

            let src_start = clip.source_in_ms as f64 / 1000.0;
            let src_dur = clip.source_used_ms().max(40) as f64 / 1000.0;
            let speed = clip.speed.clamp(0.25, 4.0);
            let out_dur_s = clip.duration_ms.max(40) as f64 / 1000.0;

            let stem = sanitize_stem_prefix(strip_video_extension(&clip.label));
            let fname = format!("{:03}_{stem}.mp4", idx + 1);
            let clip_out = clips_dir.join(&fname);

            let v_filter = format!(
                "[0:v]setpts=(PTS-STARTPTS)/{speed:.5},scale={w}:{h}:force_original_aspect_ratio=decrease,pad={w}:{h}:(ow-iw)/2:(oh-ih)/2:black,setsar=1,fps={fps:.3}[vout]"
            );
            let has_usable_audio = include_audio && asset.has_audio && !clip.muted && clip.volume > 0.001;
            let atempo = format_atempo_chain(speed);

            let run_clip = |enc: &str| -> Result<(), String> {
                let mut cmd = make_command(&tools.ffmpeg_bin);
                cmd.args([
                    "-y",
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-ss",
                    &format!("{src_start:.3}"),
                    "-t",
                    &format!("{src_dur:.3}"),
                    "-i",
                ])
                .arg(dunce::simplified(src_path));

                if include_audio && !has_usable_audio {
                    cmd.args([
                        "-f",
                        "lavfi",
                        "-t",
                        &format!("{out_dur_s:.3}"),
                        "-i",
                        "anullsrc=r=48000:cl=stereo",
                    ]);
                }

                if include_audio {
                    let a_filter = if has_usable_audio {
                        let vol = clip.volume.clamp(0.0, 2.0);
                        format!(
                            "[0:a]asetpts=PTS-STARTPTS{atempo},volume={vol:.3},aresample=48000,aformat=sample_fmts=fltp:channel_layouts=stereo,apad=whole_dur={out_dur_s:.3},atrim=0:{out_dur_s:.3}[aout]"
                        )
                    } else {
                        format!("[1:a]atrim=0:{out_dur_s:.3}[aout]")
                    };
                    cmd.args(["-filter_complex", &format!("{v_filter};{a_filter}")])
                        .args(["-map", "[vout]", "-map", "[aout]", "-c:a", "aac", "-b:a", "192k"]);
                } else {
                    cmd.args(["-filter_complex", &v_filter])
                        .args(["-map", "[vout]", "-an"]);
                }

                cmd.args(build_encoder_args(enc));
                cmd.args(["-movflags", "+faststart"]).arg(&clip_out);
                let out = cmd.output().map_err(|e| e.to_string())?;
                if out.status.success() {
                    Ok(())
                } else {
                    Err(String::from_utf8_lossy(&out.stderr).to_string())
                }
            };

            if let Err(primary_err) = run_clip(&encoder_used) {
                if encoder_used != "libx264" {
                    encoder_used = "libx264".to_string();
                    run_clip(&encoder_used).map_err(|fb| {
                        EditorError::io_error(format!(
                            "分镜 {} 导出失败 ({primary_err})，软件回退也失败: {fb}",
                            clip.clip_id
                        ))
                    })?;
                } else {
                    return Err(EditorError::io_error(format!(
                        "分镜 {} 导出失败: {primary_err}",
                        clip.clip_id
                    )));
                }
            }

            let (size_bytes, _, sha256) = stream_file_hashes(&clip_out)?;
            report_clips.push(ClipZipEntry {
                filename: fname.clone(),
                clip_id: clip.clip_id.clone(),
                label: clip.label.clone(),
                start_ms: clip.start_ms,
                duration_ms: clip.duration_ms,
                size_bytes,
                sha256,
            });
            zip_entries.push(ZipEntry {
                name: fname,
                source: ZipSource::File(clip_out),
            });
        }

        let manifest = json!({
            "project_id": project.project_id,
            "project_name": project.name,
            "revision": project.revision,
            "encoder_used": encoder_used,
            "include_audio": include_audio,
            "exported_at": now_iso(),
            "clips": report_clips,
        });
        let manifest_bytes = serde_json::to_vec_pretty(&manifest)
            .map_err(|e| EditorError::io_error(format!("序列化分镜清单失败: {e}")))?;
        zip_entries.push(ZipEntry {
            name: "clips_manifest.json".to_string(),
            source: ZipSource::Bytes(manifest_bytes),
        });

        let total_size_bytes = write_stored_zip(&zip_path, &zip_entries)?;
        let clean_zip = dunce::simplified(&zip_path).display().to_string();
        Ok(ClipsZipExportReport {
            zip_path: clean_zip,
            encoder_used,
            clip_count: report_clips.len(),
            total_size_bytes,
            clips: report_clips,
        })
    })();

    let _ = fs::remove_dir_all(&clips_dir);
    let report = res?;
    project.last_clips_zip_export = Some(report.clone());
    project.touch();
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_audio_reuses_timing_and_invalidates_on_trim_or_mute() {
        use super::super::{ffmpeg, model};
        let tools = ffmpeg::resolve_ffmpeg_tools().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("source.mp4");
        assert!(make_command(&tools.ffmpeg_bin)
            .args(["-v", "error", "-f", "lavfi", "-i", "color=s=64x64:r=24",
                "-f", "lavfi", "-i", "anullsrc=r=48000:cl=stereo", "-t", "2",
                "-c:v", "mpeg4", "-c:a", "aac"])
            .arg(&src).status().unwrap().success());
        let asset = ffmpeg::probe_media(&tools, &src).unwrap();
        let mut project = model::init_project_from_media_list(None, vec![asset.clone(), asset]).unwrap();
        let clips = &mut project.primary_video_track_mut().unwrap().clips;
        clips[0].duration_ms = 800;
        clips[0].speed = 1.25;
        clips[1].start_ms = 1000;
        clips[1].duration_ms = 500;
        clips[1].source_in_ms = 1200;
        let mut cache = PreviewAudio::default();
        let file = cache.prepare(project.clone(), dir.path()).unwrap().unwrap();
        assert_eq!(fs::metadata(&file).unwrap().len() / 192, 1500);
        project.revision += 1;
        project.audio_mix.original_volume = 0.4;
        assert_eq!(cache.prepare(project.clone(), dir.path()).unwrap().unwrap(), file);
        project.primary_video_track_mut().unwrap().clips[0].muted = true;
        let muted = cache.prepare(project.clone(), dir.path()).unwrap().unwrap();
        assert_ne!(muted, file);
        assert!(!file.exists());
        project.primary_video_track_mut().unwrap().clips[1].duration_ms = 400;
        let trimmed = cache.prepare(project, dir.path()).unwrap().unwrap();
        assert_eq!(fs::metadata(&trimmed).unwrap().len() / 192, 1400);
        drop(cache);
        assert!(!trimmed.exists());
        assert!(src.is_file());
    }

    #[test]
    fn crc32_matches_standard_ieee_vector() {
        assert_eq!(crc32_bytes(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn stored_zip_roundtrip_writes_valid_utf8_headers_and_eocd() {
        let dir = tempfile::tempdir().unwrap();
        let src_file = dir.path().join("sample.bin");
        fs::write(&src_file, b"hello-stem-audio-bytes").unwrap();

        let zip_path = dir.path().join("导出_stems.zip");
        let entries = vec![
            ZipEntry {
                name: "01_A1_原声.wav".to_string(),
                source: ZipSource::File(src_file),
            },
            ZipEntry {
                name: "stems_manifest.json".to_string(),
                source: ZipSource::Bytes(br#"{"ok":true}"#.to_vec()),
            },
        ];
        let total = write_stored_zip(&zip_path, &entries).unwrap();
        assert!(total > 100);

        let raw = fs::read(&zip_path).unwrap();
        // Starts with Local File Header PK\x03\x04
        assert_eq!(&raw[0..4], b"PK\x03\x04");
        // Ends with EOCD signature PK\x05\x06 (no zip comment)
        assert_eq!(&raw[raw.len() - 22..raw.len() - 18], b"PK\x05\x06");
        // Contains UTF-8 encoded Chinese filename bytes & payload
        assert!(raw.windows("01_A1_原声.wav".len()).any(|w| w == "01_A1_原声.wav".as_bytes()));
        assert!(raw.windows(22).any(|w| w == b"hello-stem-audio-bytes"));
        assert!(raw.windows(11).any(|w| w == br#"{"ok":true}"#));
    }

    #[test]
    fn srt_formatter_orders_cues_with_standard_clocks() {
        let cues = vec![
            SubtitleCue {
                cue_id: "c2".into(),
                start_ms: 5_200,
                end_ms: 7_005,
                text: "第二句".into(),
                role: "dialogue".into(),
                speaker: None,
                typo_hint: None,
            },
            SubtitleCue {
                cue_id: "c1".into(),
                start_ms: 500,
                end_ms: 2_000,
                text: "第一句".into(),
                role: "dialogue".into(),
                speaker: None,
                typo_hint: None,
            },
        ];
        let srt = format_srt_from_cues(&cues);
        assert!(srt.contains("1\n00:00:00,500 --> 00:00:02,000\n第一句\n"));
        assert!(srt.contains("2\n00:00:05,200 --> 00:00:07,005\n第二句\n"));

        let mut pkg = super::super::styles::Packaging::default();
        pkg.subtitle_display_replace_preset = Some("short_drama_cn".into());
        let replaced_cues = vec![SubtitleCue {
            cue_id: "d1".into(),
            start_ms: 0,
            end_ms: 1_000,
            text: "累死我了".into(),
            role: "dialogue".into(),
            speaker: None,
            typo_hint: None,
        }];
        let srt_replaced = format_srt_from_cues_with_packaging(&replaced_cues, &pkg);
        assert!(srt_replaced.contains("累亖我了"));
        assert_eq!(replaced_cues[0].text, "累死我了");
    }

    #[test]
    fn sanitize_clip_zip_label_strips_video_ext() {
        assert_eq!(sanitize_stem_prefix(strip_video_extension("001-scene.mp4")), "001-scene");
        assert_eq!(sanitize_stem_prefix(strip_video_extension("Shot 02.MOV")), "Shot_02");
    }

    #[test]
    fn time_jumps_align_ducking_jianying_stems_and_preview_audio() {
        let Ok(tools) = super::super::ffmpeg::resolve_ffmpeg_tools() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let make_media = |name: &str, freq: u32, dur_s: f64| -> PathBuf {
            let p = dir.path().join(name);
            let out = make_command(&tools.ffmpeg_bin)
                .args([
                    "-y", "-hide_banner", "-v", "error",
                    "-f", "lavfi", "-i", &format!("color=c=0x224466:s=160x90:r=30:d={dur_s:.3}"),
                    "-f", "lavfi", "-i", &format!("sine=frequency={freq}:sample_rate=48000:duration={dur_s:.3}"),
                    "-map", "0:v:0", "-map", "1:a:0",
                    "-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p",
                    "-c:a", "aac", "-ar", "48000", "-ac", "2", "-shortest",
                ])
                .arg(&p)
                .output()
                .unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
            p
        };
        let make_wav = |name: &str, freq: u32, dur_s: f64| -> PathBuf {
            let p = dir.path().join(name);
            let out = make_command(&tools.ffmpeg_bin)
                .args([
                    "-y", "-hide_banner", "-v", "error",
                    "-f", "lavfi", "-i", &format!("sine=frequency={freq}:sample_rate=48000:duration={dur_s:.3}"),
                    "-af", "volume=0.25",
                    "-ar", "48000", "-ac", "2", "-c:a", "pcm_s16le",
                ])
                .arg(&p)
                .output()
                .unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
            p
        };
        let v1_path = make_media("v1.mp4", 440, 1.25);
        let v2_path = make_media("v2.mp4", 660, 1.0);
        let bgm_path = make_wav("bgm.wav", 220, 2.5);
        let asset = |id: &str, p: &Path, dur_ms: u64| super::super::model::MediaAsset {
            media_id: id.into(),
            path: p.display().to_string(),
            duration_ms: dur_ms,
            width: 160,
            height: 90,
            fps: 30.0,
            has_audio: true,
            size_bytes: fs::metadata(p).unwrap().len(),
            sha256_prefix: id.into(),
            preview: None,
        };
        let mut proj = super::super::model::init_project_from_media_list(
            Some("跳时对齐验证".into()),
            vec![asset("m1", &v1_path, 1250), asset("m2", &v2_path, 1000)],
        )
        .unwrap();
        let c1_id = proj.primary_video_track().unwrap().clips[0].clip_id.clone();
        proj.primary_video_track_mut().unwrap().clips[0].duration_ms = 1000;
        proj.primary_video_track_mut().unwrap().clips[0].speed = 1.25;
        proj.primary_video_track_mut().unwrap().clips[1].start_ms = 1000;
        proj.fps = 30.0;
        proj.time_jumps = vec![super::super::model::TimeJumpInsert {
            insert_id: "tj1".into(),
            after_clip_id: c1_id,
            mode: "short_black_card".into(),
            black_duration_ms: 500,
            card_duration_ms: 0,
            time_text: "次日".into(),
            location_text: String::new(),
            dedupe_scene_card: true,
        }];
        proj.ending_preset = Some(super::super::model::EpisodeEndingPreset {
            enabled: true,
            freeze_duration_ms: 500,
            ..Default::default()
        });
        proj.audio_mix.music_duck = true;
        proj.audio_clips.push(AudioClip {
            clip_id: "bgm_post".into(),
            track_id: "a3".into(),
            label: "后段配乐".into(),
            path: bgm_path.display().to_string(),
            start_ms: 1100,
            duration_ms: 800,
            source_in_ms: 0,
            source_duration_ms: 2500,
            speed: 1.0,
            volume: 0.6,
            muted: false,
            locked: false,
            fade_in_ms: 0,
            fade_out_ms: 0,
            gain_points: Vec::new(),
            subtitle_cue_id: None,
            voice_name: None,
            provider: None,
            stem_origin: Some("library".into()),
            waveform_peaks: Vec::new(),
        });
        proj.subtitles = vec![SubtitleCue {
            cue_id: "s1".into(),
            start_ms: 1200,
            end_ms: 1800,
            text: "后段台词".into(),
            role: "dialogue".into(),
            speaker: None,
            typo_hint: None,
        }];

        // base = 2000ms + 500ms black + 500ms ending freeze = 3000ms
        assert_eq!(proj.time_jump_shifts_ms(), vec![(1000, 500)]);
        assert_eq!(proj.shift_ms_for_time_jumps(1100), 1600);
        assert_eq!(proj.rendered_total_duration_ms(), 3000);

        let duck = super::super::dialogue::Ducking::for_export(&proj, &tools).unwrap();
        assert_eq!(duck.spans, vec![(1700, 2300)]);

        // PreviewAudio clears time_jumps & ending_preset so live preview matches unshifted timeline.
        let mut preview = PreviewAudio::default();
        let wav_prev = preview.prepare(proj.clone(), &dir.path().join("prev")).unwrap().unwrap();
        let (prev_dur, _) = super::super::dubbing::probe_audio_file(&tools, &wav_prev).unwrap();
        assert!((prev_dur as i64 - 2000).abs() <= 120, "preview wav={prev_dur}ms");

        // Stems manifest duration_ms & shifted SRT.
        let proj_path = dir.path().join("project.hmproj.json");
        let zip_path = dir.path().join("stems.zip");
        let report = export_project_stems(
            &tools,
            &mut proj.clone(),
            &proj_path,
            &dir.path().join("work"),
            &json!({"format": "wav", "output_path": zip_path.display().to_string(), "include_subtitles": true}),
        )
        .unwrap();
        assert!(report.total_size_bytes > 0);
        let zip_bytes = fs::read(&zip_path).unwrap();
        let zip_text = String::from_utf8_lossy(&zip_bytes);
        assert!(zip_text.contains("\"duration_ms\": 3000"), "manifest duration mismatch");
        assert!(zip_text.contains("00:00:01,700 --> 00:00:02,300"), "SRT not shifted");

        // Jianying draft shifts a3 and aligns original.wav duration.
        let jy_out = dir.path().join("jy");
        let jy_rep = super::super::jianying::export_jianying_draft(&mut proj, false, Some(&jy_out)).unwrap();
        let draft: Value = serde_json::from_str(
            &fs::read_to_string(Path::new(&jy_rep.draft_dir).join("draft_content.json")).unwrap(),
        )
        .unwrap();
        let orig_mat = draft["materials"]["audios"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["category_name"] == "original")
            .unwrap();
        assert_eq!(orig_mat["duration"].as_u64(), Some(3_000_000));
        let bgm_track = draft["tracks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| {
                t["type"] == "audio"
                    && t["segments"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|s| s["track_render_index"] == 4)
            })
            .unwrap();
        assert_eq!(
            bgm_track["segments"][0]["target_timerange"]["start"].as_u64(),
            Some(1_600_000)
        );
    }
}
