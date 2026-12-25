//! 只执行逐镜质检给出的局部映射。参考片和待检片都已完成变速，
//! 因此使用成片帧号及展示时钟，不能再按素材速度换算。最终复检与发布由调用方负责。
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::process::{Command, Stdio};

use serde_json::Value;
use sha2::{Digest, Sha256};

use super::ffmpeg::{make_command, FfmpegTools};
use super::model::EditorError;
use super::shot_qc::{AudioPatch, FramePatch};

fn invalid(message: &str) -> EditorError {
    EditorError::new("SHOT_REPAIR_INVALID", 422, message)
}

fn io_error(_: io::Error) -> EditorError {
    EditorError::io_error("无法读写局部修复临时文件，请检查目录权限和剩余空间")
}

fn ffmpeg(tools: &FfmpegTools) -> Command {
    let mut cmd = make_command(&tools.ffmpeg_bin);
    cmd.args(["-nostdin", "-v", "error", "-xerror", "-n", "-copyts"]);
    cmd
}

fn input(cmd: &mut Command, path: &Path) {
    cmd.args(["-protocol_whitelist", "file,pipe", "-threads", "2", "-i"])
        .arg(dunce::simplified(path));
}

fn checked(cmd: &mut Command, error: &str) -> Result<Vec<u8>, EditorError> {
    let result = cmd.output().map_err(|_| invalid(error))?;
    if !result.status.success() || !result.stderr.is_empty() {
        return Err(invalid(error));
    }
    Ok(result.stdout)
}

struct Media {
    picture: Value,
    audio: Value,
    frames: usize,
    fps: (u32, u32),
    scale: u32,
    sample_rate: u32,
    channels: usize,
}

fn ratio(v: &Value) -> Option<(u32, u32)> {
    let (x, y) = v.as_str()?.split_once('/')?;
    let n = x.parse().ok()?;
    let d = y.parse().ok()?;
    (n > 0 && d > 0).then_some((n, d))
}

fn inspect(tools: &FfmpegTools, path: &Path) -> Result<Media, EditorError> {
    let mut cmd = make_command(&tools.ffprobe_bin);
    cmd.args(["-v","error","-protocol_whitelist","file,pipe","-show_data_hash","sha256","-show_entries",
        "stream=codec_name,codec_type,codec_tag_string,start_pts,time_base,nb_frames,duration_ts,r_frame_rate,avg_frame_rate,width,height,pix_fmt,field_order,sample_aspect_ratio,color_range,color_space,color_transfer,color_primaries,sample_rate,channel_layout,channels,extradata_hash:stream_disposition=attached_pic:stream_side_data=rotation:format=format_name",
        "-of","json"]).arg(dunce::simplified(path));
    let raw = checked(&mut cmd, "无法核验修复素材的格式与时间基")?;
    let bad = || invalid("局部修复需要时钟明确、仅有一条视频和一条音频的 MP4 或 MOV");
    let doc: Value = serde_json::from_slice(&raw).map_err(|_| bad())?;
    if !doc["format"]["format_name"]
        .as_str()
        .is_some_and(|s| s.split(',').any(|f| matches!(f, "mov" | "mp4")))
    {
        return Err(bad());
    }
    let tracks = doc["streams"]
        .as_array()
        .filter(|s| s.len() == 2)
        .ok_or_else(bad)?;
    let v = tracks
        .iter()
        .find(|s| s["codec_type"] == "video" && s["disposition"]["attached_pic"] != 1)
        .ok_or_else(bad)?;
    let a = tracks
        .iter()
        .find(|s| s["codec_type"] == "audio")
        .ok_or_else(bad)?;
    let fps = ratio(&v["r_frame_rate"]).ok_or_else(bad)?;
    let (_, scale) = ratio(&v["time_base"])
        .filter(|(n, _)| *n == 1)
        .ok_or_else(bad)?;
    let frames = v["nb_frames"]
        .as_str()
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|n| *n > 0 && *n <= i32::MAX as usize)
        .ok_or_else(bad)?;
    let sample_rate = a["sample_rate"]
        .as_str()
        .and_then(|s| s.parse::<u32>().ok())
        .filter(|s| (8000..=192000).contains(s))
        .ok_or_else(bad)?;
    let channels = a["channels"]
        .as_u64()
        .filter(|n| matches!(n, 1 | 2))
        .ok_or_else(bad)? as usize;
    if v["start_pts"].as_i64() != Some(0)
        || !a["start_pts"].as_i64().is_some_and(|n| n >= 0)
        || ratio(&a["time_base"]) != Some((1, sample_rate))
        || v["side_data_list"]
            .as_array()
            .is_some_and(|xs| xs.iter().any(|s| s["rotation"].as_i64().unwrap_or(0) != 0))
    {
        return Err(invalid("轨道起点、旋转或采样时基无法安全对应，未修复"));
    }
    Ok(Media {
        picture: v.clone(),
        audio: a.clone(),
        frames,
        fps,
        scale,
        sample_rate,
        channels,
    })
}

// 轨道时钟必须能在 MP4 编辑表内同时精确表达，避免复制 AAC 时引入额外的跳样。
fn movie_scale(media: &Media) -> Result<u32, EditorError> {
    let (mut x, mut y) = (media.scale, media.sample_rate);
    while y != 0 {
        (x, y) = (y, x % y);
    }
    (media.scale / x)
        .checked_mul(media.sample_rate)
        .filter(|n| *n <= i32::MAX as u32)
        .ok_or_else(|| invalid("无法精确保留原音视频时基"))
}

// 将全部包的内容校验值、展示与解码时间、长度和预跳采样流式纳入比较。
fn digest(cmd: &mut Command) -> Result<[u8; 32], EditorError> {
    let error = || invalid("无法完整核对修复前后的媒体数据");
    let mut process = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|_| error())?;
    let mut stderr = process.stderr.take().ok_or_else(error)?;
    let errors = std::thread::spawn(move || io::copy(&mut stderr, &mut io::sink()));
    let mut hash = Sha256::new();
    let size = io::copy(&mut process.stdout.take().ok_or_else(error)?, &mut hash);
    let status = process.wait().map_err(|_| error())?;
    if !status.success()
        || errors.join().map_err(|_| error())?.map_err(|_| error())? != 0
        || size.map_err(|_| error())? == 0
    {
        return Err(error());
    }
    Ok(hash.finalize().into())
}

fn packets(
    tools: &FfmpegTools,
    path: &Path,
    stream: &str,
    physical: bool,
) -> Result<[u8; 32], EditorError> {
    let mut cmd = make_command(&tools.ffprobe_bin);
    cmd.args([
        "-v",
        "error",
        "-protocol_whitelist",
        "file,pipe",
        "-ignore_editlist",
        if physical { "1" } else { "0" },
        "-select_streams",
        stream,
        "-show_packets",
        "-show_data_hash",
        "sha256",
        "-show_entries",
        "packet=pts,dts,duration,size,data_hash:packet_side_data=skip_samples,discard_padding",
        "-of",
        "compact",
    ])
    .arg(dunce::simplified(path));
    digest(&mut cmd)
}

fn verify_copy(
    tools: &FfmpegTools,
    video: &Path,
    output: &Path,
    stream: &str,
    before: &Value,
    after: &Value,
) -> Result<(), EditorError> {
    let bad = || invalid("未受损轨道的编码、压缩包或时间戳变化，未输出修复文件");
    if before != after || before["extradata_hash"].as_str().is_none() {
        return Err(bad());
    }
    for physical in [false, true] {
        if packets(tools, video, stream, physical)? != packets(tools, output, stream, physical)? {
            return Err(bad());
        }
    }
    Ok(())
}

fn compatible(
    source: &Media,
    candidate: &Media,
    fps: f64,
    repair_picture: bool,
) -> Result<(), EditorError> {
    for m in [source, candidate] {
        let rate = m.fps.0 as f64 / m.fps.1 as f64;
        if !fps.is_finite() || !(1.0..=240.).contains(&fps) || (rate - fps).abs() > 0.001 {
            return Err(invalid("两版帧率不同，无法按帧号修复"));
        }
    }
    if ["width", "height"]
        .iter()
        .any(|k| source.picture[*k] != candidate.picture[*k])
        || source.channels != candidate.channels
        || source.audio["channel_layout"] != candidate.audio["channel_layout"]
    {
        return Err(invalid("两版视频尺寸或音频声道不同，无法局部修复"));
    }
    if repair_picture {
        for m in [source, candidate] {
            if m.picture["pix_fmt"] != "yuv420p"
                || !matches!(
                    m.picture["field_order"].as_str(),
                    None | Some("progressive" | "unknown")
                )
                || !matches!(
                    m.picture["sample_aspect_ratio"].as_str(),
                    None | Some("1:1" | "N/A")
                )
                || matches!(
                    m.picture["color_transfer"].as_str(),
                    Some("smpte2084" | "arib-std-b67")
                )
            {
                return Err(invalid("当前只能修复同尺寸、无旋转、逐行扫描的 SDR 画面"));
            }
        }
        for key in ["color_range", "color_space", "color_primaries"] {
            if !source.picture[key].is_null()
                && !candidate.picture[key].is_null()
                && source.picture[key] != candidate.picture[key]
            {
                return Err(invalid("画面色彩空间不匹配，未进行局部替换"));
            }
        }
    }
    Ok(())
}

/// 两路按帧号单次解码并交错输出。使用累计净插入量定位保留帧，参考帧只取明确指定的区间。
fn picture_graph(
    patches: &[FramePatch],
    count: usize,
    expected: usize,
    fps: (u32, u32),
) -> Result<String, EditorError> {
    let bad = || invalid("画面修复区间越界、重叠或与参考时间线不一致");
    let mut remove = vec![];
    let mut insert = vec![];
    let mut delta = String::new();
    let (mut consumed, mut rendered, mut replaced) = (0, 0, 0);
    for p in patches {
        if p.start < consumed
            || p.start > p.end
            || p.end > count
            || p.source_start > p.source_end
            || p.source_end > expected
        {
            return Err(bad());
        }
        rendered += p.start - consumed;
        let old = p.end - p.start;
        let new = p.source_end - p.source_start;
        if old + new == 0 || (new != 0 && p.source_start != rendered) {
            return Err(bad());
        }
        if old > 0 {
            remove.push(format!("between(n,{},{})", p.start, p.end - 1));
        }
        if new > 0 {
            insert.push(format!(
                "between(n,{},{})",
                p.source_start,
                p.source_end - 1
            ));
        }
        if old != new {
            delta.push_str(&format!("{:+}*gte(PTS,{})", new as i64 - old as i64, p.end));
        }
        replaced += old;
        consumed = p.end;
        rendered += new;
    }
    let kept = count - replaced;
    if rendered + count - consumed != expected || kept * 2 <= expected || kept * 2 <= count {
        return Err(bad());
    }
    let tb = format!("{}/{}", fps.1, fps.0);
    let select = if remove.is_empty() {
        String::new()
    } else {
        format!(",select='not({})'", remove.join("+"))
    };
    let mut graph = format!("[0:v:0]settb={tb},setpts=N{select},setpts='PTS{delta}',setsar=1");
    if !insert.is_empty() {
        graph.push_str(&format!("[base];[1:v:0]settb={tb},setpts=N,select='{}',setsar=1[patch];[base][patch]interleave=duration=longest",insert.join("+")));
    }
    graph.push_str(&format!(",settb={tb},setpts=N[fixed]"));
    Ok(graph)
}

// 既允许已重排时间戳的删帧，也允许恰好在补帧位置留下相同数量的整帧空洞。
// 其余可变帧间隔都不能用 N/fps 重新定时。
fn validate_grid(
    tools: &FfmpegTools,
    path: &Path,
    m: &Media,
    patches: &[FramePatch],
) -> Result<(), EditorError> {
    let bad = || invalid("画面时钟并非可确认的固定帧率，无法安全按帧号修复");
    let mut cmd = make_command(&tools.ffprobe_bin);
    cmd.args([
        "-v",
        "error",
        "-threads",
        "2",
        "-protocol_whitelist",
        "file,pipe",
        "-select_streams",
        "v:0",
        "-show_frames",
        "-show_entries",
        "frame=pts",
        "-of",
        "compact",
    ])
    .arg(dunce::simplified(path));
    let data = checked(&mut cmd, "无法解码画面展示时钟")?;
    let text = std::str::from_utf8(&data).map_err(|_| bad())?;
    let mut holes = 0;
    let mut count = 0;
    let ticks = m.scale as f64 * m.fps.1 as f64 / m.fps.0 as f64;
    let on_grid = |pts: u64, n: usize| (pts as f64 - n as f64 * ticks).abs() <= 0.51;
    for row in text.lines().filter(|s| s.starts_with("frame|")) {
        let pts = row
            .split('|')
            .find_map(|p| p.strip_prefix("pts=")?.parse::<u64>().ok())
            .ok_or_else(bad)?;
        if !on_grid(pts, count + holes) {
            let missing = patches
                .iter()
                .filter(|p| p.end == count)
                .map(|p| (p.source_end - p.source_start).saturating_sub(p.end - p.start))
                .sum::<usize>();
            if missing == 0 || !on_grid(pts, count + holes + missing) {
                return Err(bad());
            }
            holes += missing;
        }
        count += 1;
    }
    if count != m.frames {
        return Err(bad());
    }
    Ok(())
}

fn decode_pcm(tools: &FfmpegTools, path: &Path, out: &Path, rate: u32) -> Result<(), EditorError> {
    let mut cmd = ffmpeg(tools);
    input(&mut cmd, path);
    // 保留容器给出的实播起点和包间空隙。补洞只补静音，不拉伸其后的有效采样。
    cmd.args([
        "-map",
        "0:a:0",
        "-vn",
        "-af",
        &format!("aresample={rate}:async=1:first_pts=0:min_hard_comp=0.00001"),
        "-c:a",
        "pcm_s24le",
        "-f",
        "s24le",
    ])
    .arg(dunce::simplified(out));
    checked(&mut cmd, "无法将音轨解码到统一采样时钟")?;
    Ok(())
}

fn sample(p: &[u8]) -> f64 {
    i32::from_le_bytes([0, p[0], p[1], p[2]]) as f64 / 2147483648.
}

fn encode(value: f64) -> [u8; 3] {
    let bytes = ((value * 8388608.).round().clamp(-8388608., 8388607.) as i32).to_le_bytes();
    [bytes[0], bytes[1], bytes[2]]
}

fn read_pcm(f: &mut File, start: u64, n: u64, stride: u64) -> Result<Vec<u8>, EditorError> {
    let mut data = vec![0u8; (n * stride) as usize];
    f.seek(SeekFrom::Start(start * stride)).map_err(io_error)?;
    f.read_exact(&mut data).map_err(io_error)?;
    Ok(data)
}

// 仅从补丁两侧仍可辨认的同一段声音估算增益，不把断音本身当作正常电平。
fn gain(a: &[u8], b: &[u8]) -> Option<f64> {
    let (mut xx, mut yy, mut xy) = (0., 0., 0.);
    for (x, y) in a.chunks_exact(3).zip(b.chunks_exact(3)) {
        let (x, y) = (sample(x), sample(y));
        xx += x * x;
        yy += y * y;
        xy += x * y;
    }
    if a.is_empty() || xx.min(yy) < 1e-6 * (a.len() / 3) as f64 || xy < 0.55 * (xx * yy).sqrt() {
        return None;
    }
    Some((xx / yy).sqrt().clamp(0.5, 2.))
}

fn envelope(distance: u64, fade: u64) -> f64 {
    if fade == 0 || distance >= fade {
        return 1.;
    }
    let u = distance as f64 / fade as f64;
    u * u * (3. - 2. * u)
}

fn patch_pcm(
    target: &Path,
    source: &Path,
    m: &Media,
    patches: &[AudioPatch],
) -> Result<(), EditorError> {
    let mut dst = OpenOptions::new()
        .read(true)
        .write(true)
        .open(target)
        .map_err(io_error)?;
    let mut src = File::open(source).map_err(io_error)?;
    let stride = (m.channels * 3) as u64;
    let rate = m.sample_rate as u64;
    let bad = || invalid("音轨修复区间越界、重叠或无法与参考采样对应");
    let length = |file: &File| -> Result<u64, EditorError> {
        let bytes = file.metadata().map_err(io_error)?.len();
        if bytes == 0 || bytes % stride != 0 {
            return Err(bad());
        }
        Ok(bytes / stride)
    };
    let original = length(&dst)?;
    let reference = length(&src)?;
    let total = original.min(reference);
    let at = |ms: u64| {
        ms.checked_mul(rate)
            .and_then(|n| n.checked_add(500))
            .map(|n| n / 1000)
            .ok_or_else(bad)
    };
    let mut previous = 0;
    let mut changed = 0;
    for (i, patch) in patches.iter().enumerate() {
        let start = at(patch.start_ms)?;
        let end = at(patch.end_ms)?;
        if start >= end || start < previous || start > original || end > reference {
            return Err(bad());
        }
        let len = end - start;
        changed += len;
        if changed >= total.div_ceil(2) {
            return Err(bad());
        }
        let next = match patches.get(i + 1) {
            Some(p) => at(p.start_ms)?.min(total),
            None => total,
        };
        let context = rate * 150 / 1000;
        let left = (start - previous).min(context);
        let right = next.saturating_sub(end).min(context);
        let mut match_gain = |pos, n| -> Result<Option<f64>, EditorError> {
            Ok(gain(
                &read_pcm(&mut dst, pos, n, stride)?,
                &read_pcm(&mut src, pos, n, stride)?,
            ))
        };
        let before = match_gain(start - left, left)?;
        let after = match_gain(end, right)?;
        let gl = before.or(after).unwrap_or(1.);
        let gr = after.or(before).unwrap_or(1.);
        let fade = (rate * 6 / 1000).min(len / 5);
        let mut offset = start;
        while offset < end {
            let n = (end - offset).min(rate);
            let mut patch_data = read_pcm(&mut src, offset, n, stride)?;
            let old = read_pcm(
                &mut dst,
                offset,
                n.min(original.saturating_sub(offset)),
                stride,
            )?;
            for (k, value) in patch_data.chunks_exact_mut(3).enumerate() {
                let pos = offset + (k / m.channels) as u64;
                let t = (pos - start) as f64 / len as f64;
                let gain = gl + (gr - gl) * t;
                let alpha = if start > 0 {
                    envelope(pos - start, fade)
                } else {
                    1.
                } * if end < original {
                    envelope(end - 1 - pos, fade)
                } else {
                    1.
                };
                let old_value = old.get(k * 3..k * 3 + 3).map(sample).unwrap_or(0.);
                let mixed = old_value * (1. - alpha) + sample(value) * gain * alpha;
                value.copy_from_slice(&encode(mixed));
            }
            dst.seek(SeekFrom::Start(offset * stride))
                .map_err(io_error)?;
            dst.write_all(&patch_data).map_err(io_error)?;
            offset += n;
        }
        previous = end;
    }
    Ok(())
}

fn verify_pcm(tools: &FfmpegTools, path: &Path, pcm: &Path) -> Result<(), EditorError> {
    let mut file = BufReader::new(File::open(pcm).map_err(io_error)?);
    let mut hash = Sha256::new();
    io::copy(&mut file, &mut hash).map_err(io_error)?;
    let mut cmd = ffmpeg(tools);
    input(&mut cmd, path);
    cmd.args([
        "-map",
        "0:a:0",
        "-vn",
        "-c:a",
        "pcm_s24le",
        "-f",
        "s24le",
        "pipe:1",
    ]);
    if digest(&mut cmd)? != <[u8; 32]>::from(hash.finalize()) {
        return Err(invalid("局部修复后的声音采样未能完整保留"));
    }
    Ok(())
}

pub(super) fn repair(
    tools: &FfmpegTools,
    reference: &Path,
    video: &Path,
    output: &Path,
    fps: f64,
    frames: &[FramePatch],
    audio: &[AudioPatch],
) -> Result<(), EditorError> {
    if frames.is_empty() && audio.is_empty() || frames.len() > 256 || audio.len() > 256 {
        return Err(invalid("没有可确认的局部修复区间，或区间过多"));
    }
    if !video.is_file()
        || !reference.is_file()
        || video.canonicalize().map_err(io_error)? == reference.canonicalize().map_err(io_error)?
        || output.symlink_metadata().is_ok()
        || !output
            .extension()
            .and_then(|s| s.to_str())
            .is_some_and(|s| s.eq_ignore_ascii_case("mp4") || s.eq_ignore_ascii_case("mov"))
    {
        return Err(EditorError::invalid_input(
            "请选择独立的本地参考、成片和未使用的 MP4 或 MOV 临时路径",
        ));
    }
    let source = inspect(tools, reference)?;
    let original = inspect(tools, video)?;
    compatible(&source, &original, fps, !frames.is_empty())?;
    let mut frames = frames.to_vec();
    frames.sort_by_key(|p| (p.start, p.end, p.source_start));
    let mut audio = audio.to_vec();
    audio.sort_by_key(|p| p.start_ms);
    let graph = if frames.is_empty() {
        if source.frames != original.frames {
            return Err(invalid("两版长度不符，缺少明确的画面修复映射"));
        }
        None
    } else {
        Some(picture_graph(
            &frames,
            original.frames,
            source.frames,
            source.fps,
        )?)
    };
    validate_grid(tools, reference, &source, &[])?;
    validate_grid(tools, video, &original, &frames)?;
    let scale = movie_scale(&original)?;
    let parent = output
        .parent()
        .ok_or_else(|| invalid("修复文件输出目录无效"))?;
    let temp = tempfile::Builder::new()
        .prefix("shot-repair-")
        .tempdir_in(parent)
        .map_err(io_error)?;
    let pcm = temp.path().join("target.pcm");
    let mut cmd = ffmpeg(tools);
    input(&mut cmd, video);
    if graph.is_some() {
        input(&mut cmd, reference);
    }
    if !audio.is_empty() {
        let ref_pcm = temp.path().join("reference.pcm");
        decode_pcm(tools, video, &pcm, original.sample_rate)?;
        decode_pcm(tools, reference, &ref_pcm, original.sample_rate)?;
        patch_pcm(&pcm, &ref_pcm, &original, &audio)?;
        cmd.args([
            "-f",
            "s24le",
            "-ar",
            &original.sample_rate.to_string(),
            "-ac",
            &original.channels.to_string(),
        ]);
        input(&mut cmd, &pcm);
    }
    if let Some(graph) = &graph {
        let script = temp.path().join("picture.filter");
        fs::write(&script, graph).map_err(io_error)?;
        cmd.arg(super::ffmpeg::filter_complex_script_flag(&tools.ffmpeg_bin))
            .arg(dunce::simplified(&script))
            .args([
                "-map",
                "[fixed]",
                "-fps_mode:v",
                "cfr",
                "-r:v",
                &format!("{}/{}", source.fps.0, source.fps.1),
                "-c:v",
                "libx264",
                "-preset",
                "fast",
                "-crf",
                "10",
                "-threads:v",
                "4",
                "-pix_fmt",
                "yuv420p",
            ]);
        for (key, flag) in [
            ("color_range", "-color_range"),
            ("color_space", "-colorspace"),
            ("color_transfer", "-color_trc"),
            ("color_primaries", "-color_primaries"),
        ] {
            if let Some(value) = original.picture[key].as_str() {
                cmd.args([flag, value]);
            }
        }
    } else {
        cmd.args(["-map", "0:v:0", "-c:v", "copy"]);
        if let Some(tag) = original.picture["codec_tag_string"].as_str() {
            cmd.args(["-tag:v", tag]);
        }
    }
    if audio.is_empty() {
        cmd.args(["-map", "0:a:0", "-c:a", "copy"]);
    } else {
        // ALAC 保留 24 位 PCM，避免重新编码 AAC 产生新的编码延迟或额外尾帧。
        cmd.args([
            "-map",
            if graph.is_some() { "2:a:0" } else { "1:a:0" },
            "-c:a",
            "alac",
            "-sample_fmt:a",
            "s32p",
        ]);
    }
    cmd.args([
        "-avoid_negative_ts",
        "disabled",
        "-use_editlist",
        "1",
        "-movie_timescale",
        &scale.to_string(),
        "-video_track_timescale",
        &original.scale.to_string(),
        "-movflags",
        "+faststart",
    ])
    .arg(dunce::simplified(output));
    checked(
        &mut cmd,
        "无法可靠地修复该成片，请检查视频编码、音频格式和可用空间",
    )?;
    let result = inspect(tools, output)?;
    if result.frames != source.frames
        || result.sample_rate != original.sample_rate
        || result.channels != original.channels
    {
        return Err(invalid("修复后轨道帧数、采样率或声道发生异常变化"));
    }
    if frames.is_empty() {
        verify_copy(
            tools,
            video,
            output,
            "v:0",
            &original.picture,
            &result.picture,
        )?;
    } else {
        compatible(&original, &result, fps, true)?;
        validate_grid(tools, output, &result, &[])?;
    }
    if audio.is_empty() {
        verify_copy(tools, video, output, "a:0", &original.audio, &result.audio)?;
    } else {
        if result.audio["codec_name"] != "alac" || result.audio["start_pts"] != 0 {
            return Err(invalid("修补后的音轨编码或采样起点不一致"));
        }
        verify_pcm(tools, output, &pcm)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_clock_remains_monotonic_after_combined_repairs() {
        let map = [
            FramePatch {
                start: 5,
                end: 6,
                source_start: 5,
                source_end: 5,
            },
            FramePatch {
                start: 12,
                end: 12,
                source_start: 11,
                source_end: 12,
            },
            FramePatch {
                start: 19,
                end: 20,
                source_start: 19,
                source_end: 20,
            },
        ];
        assert!(picture_graph(&map, 60, 60, (24, 1)).is_ok());
        assert!(picture_graph(&map, 60, 59, (24, 1)).is_err());
        let mut displaced = map;
        displaced[1].source_start += 1;
        assert!(picture_graph(&displaced, 60, 60, (24, 1)).is_err());
        assert!(picture_graph(
            &[FramePatch {
                start: 0,
                end: 60,
                source_start: 0,
                source_end: 60
            }],
            60,
            60,
            (24, 1)
        )
        .is_err());
    }

    #[test]
    fn transition_never_clips_or_reverses() {
        let f: Vec<_> = (0..=288).map(|i| envelope(i, 288)).collect();
        assert_eq!(f[0], 0.);
        assert_eq!(f[288], 1.);
        assert!(f.windows(2).all(|w| w[0] <= w[1]));
        for input in [-1.2, -0.3, 0., 0.5, 1.5] {
            let b = encode(input);
            assert!((sample(&b) - input.clamp(-1., 1.)).abs() < 0.000001);
        }
    }
}
