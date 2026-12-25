//! MP4/MOV 音画校准。封装时只复制原始包；解码仅用于核验帧、采样边界与起始静音。
use std::io::{self, BufRead, BufReader};
use std::path::Path;
use std::process::{Output, Stdio};

use serde_json::Value;
use sha2::{Digest, Sha256};

use super::ffmpeg::{make_command, FfmpegTools};
use super::model::EditorError;

fn invalid(message: &str) -> EditorError {
    EditorError::new("AV_REMUX_INVALID", 422, message)
}

fn probe(tools: &FfmpegTools, path: &Path, args: &[&str]) -> Result<Output, EditorError> {
    let out = make_command(&tools.ffprobe_bin)
        .args(["-v", "error", "-protocol_whitelist", "file,pipe"])
        .args(args)
        .arg(path)
        .output()
        .map_err(|_| invalid("无法启动媒体核验，请检查 FFprobe 是否可用"))?;
    if !out.status.success() || !out.stderr.is_empty() {
        return Err(invalid("媒体解码异常，无法确认音画完整性"));
    }
    Ok(out)
}

#[derive(Debug, PartialEq)]
struct Stream {
    index: u64,
    codec: String,
    tag: String,
    timescale: u32,
    config: Option<String>,
    profile: Option<String>,
    channel_layout: Option<String>,
    width: u64,
    height: u64,
    channels: u64,
}

impl Stream {
    fn read(item: &Value) -> Result<Self, EditorError> {
        let error = || invalid("无法核实轨道编码或时间基");
        let timescale = item["time_base"]
            .as_str()
            .and_then(|t| t.strip_prefix("1/"))
            .and_then(|n| n.parse::<u32>().ok())
            .filter(|v| *v > 0 && *v <= i32::MAX as u32)
            .ok_or_else(error)?;
        Ok(Self {
            index: item["index"].as_u64().ok_or_else(error)?,
            codec: item["codec_name"].as_str().ok_or_else(error)?.to_owned(),
            tag: item["codec_tag_string"]
                .as_str()
                .ok_or_else(error)?
                .to_owned(),
            timescale,
            config: item["extradata_hash"].as_str().map(str::to_owned),
            profile: item["profile"].as_str().map(str::to_owned),
            channel_layout: item["channel_layout"].as_str().map(str::to_owned),
            width: item["width"].as_u64().unwrap_or_default(),
            height: item["height"].as_u64().unwrap_or_default(),
            channels: item["channels"].as_u64().unwrap_or_default(),
        })
    }
}

struct Media {
    video: Stream,
    audio: Stream,
    video_frames: u64,
    video_start: i64,
    audio_start: i64,
}

fn inspect(tools: &FfmpegTools, path: &Path) -> Result<Media, EditorError> {
    let out = probe(tools, path, &[
        "-count_frames", "-show_data_hash", "sha256", "-show_entries",
        "stream=index,codec_type,codec_name,codec_tag_string,time_base,start_pts,width,height,sample_rate,channels,channel_layout,profile,extradata_hash,nb_read_frames:stream_disposition=attached_pic:format=format_name",
        "-of", "json",
    ])?;
    let bad = || invalid("请使用仅有一条画面和一条音频的 MP4 或 MOV 文件");
    let info: Value = serde_json::from_slice(&out.stdout).map_err(|_| bad())?;
    let streams = info["streams"]
        .as_array()
        .filter(|s| s.len() == 2)
        .ok_or_else(bad)?;
    if !info["format"]["format_name"]
        .as_str()
        .is_some_and(|s| s.split(',').any(|name| matches!(name, "mov" | "mp4")))
    {
        return Err(bad());
    }
    let v = streams
        .iter()
        .find(|s| s["codec_type"] == "video" && s["disposition"]["attached_pic"] != 1)
        .ok_or_else(bad)?;
    let a = streams
        .iter()
        .find(|s| s["codec_type"] == "audio")
        .ok_or_else(bad)?;
    let video = Stream::read(v)?;
    let audio = Stream::read(a)?;
    if a["sample_rate"]
        .as_str()
        .and_then(|s| s.parse::<u32>().ok())
        != Some(audio.timescale)
        || audio.channels == 0
        || video.width == 0
        || video.height == 0
    {
        return Err(invalid("声画轨道不支持按原采样精度校准"));
    }
    Ok(Media {
        video,
        audio,
        video_frames: v["nb_read_frames"]
            .as_str()
            .and_then(|s| s.parse().ok())
            .filter(|&n| n > 0)
            .ok_or_else(bad)?,
        video_start: v["start_pts"].as_i64().ok_or_else(bad)?,
        audio_start: a["start_pts"].as_i64().ok_or_else(bad)?,
    })
}

fn field<'a>(line: &'a str, name: &str) -> Option<&'a str> {
    line.split('|').find_map(|item| {
        let (key, value) = item.split_once('=')?;
        (key.rsplit(':').next() == Some(name)).then_some(value)
    })
}

#[derive(Clone, Default)]
struct Packets {
    count: u64,
    first: i64,
    skip: i64,
    digest: Sha256,
}

impl Packets {
    fn add(&mut self, line: &str) -> Result<(), EditorError> {
        let bad = || invalid("压缩包缺少有效时间戳或校验指纹");
        let read = |key| {
            field(line, key)
                .and_then(|s| s.parse::<i64>().ok())
                .ok_or_else(bad)
        };
        let pts = read("pts")?;
        let dts = read("dts")?;
        let skip = field(line, "skip_samples")
            .unwrap_or("0")
            .parse::<i64>()
            .map_err(|_| bad())?;
        if self.count == 0 {
            self.first = pts;
            self.skip = skip;
        } else if skip != 0 {
            return Err(invalid("音频含多个剪辑起点，无法无损平移"));
        }
        let hash = field(line, "data_hash")
            .and_then(|s| s.strip_prefix("SHA256:"))
            .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
            .ok_or_else(bad)?;
        // 包的交错顺序可以变，但每一轨内的内容、顺序、相对时码和时长必须逐包保持。
        for n in [
            pts.checked_sub(self.first).ok_or_else(bad)?,
            dts.checked_sub(self.first).ok_or_else(bad)?,
            read("duration")?,
            read("size")?,
        ] {
            self.digest.update(n.to_le_bytes());
        }
        self.digest.update(hash.as_bytes());
        self.count += 1;
        Ok(())
    }

    fn same_data(self, other: Self) -> bool {
        self.count == other.count && self.digest.finalize() == other.digest.finalize()
    }
}

// 对完整长片逐行核验，避免把所有包的哈希与解码日志常驻内存。
fn scan(
    tools: &FfmpegTools,
    path: &Path,
    args: &[&str],
    mut visit: impl FnMut(&str) -> Result<(), EditorError>,
) -> Result<(), EditorError> {
    let error = || invalid("读取音视频校验数据失败");
    let mut child = make_command(&tools.ffprobe_bin)
        .args(["-v", "error", "-protocol_whitelist", "file,pipe"])
        .args(args)
        .args(["-of", "compact"])
        .arg(path)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|_| error())?;
    let mut stderr = child.stderr.take().unwrap();
    let errors = std::thread::spawn(move || io::copy(&mut stderr, &mut io::sink()));
    let stdout = child.stdout.take().unwrap();
    let result = BufReader::new(stdout)
        .lines()
        .try_for_each(|row| visit(&row.map_err(|_| error())?));
    let status = child.wait().map_err(|_| error())?;
    let messages = errors.join().map_err(|_| error())?.map_err(|_| error())?;
    result?;
    if !status.success() || messages != 0 {
        return Err(error());
    }
    Ok(())
}

fn packets(
    tools: &FfmpegTools,
    path: &Path,
    media: &Media,
    physical: bool,
) -> Result<[Packets; 2], EditorError> {
    let mut tracks = [Packets::default(), Packets::default()];
    let mut partial = String::new();
    scan(tools, path, &[
        "-ignore_editlist", if physical { "1" } else { "0" },
        "-show_packets", "-show_data_hash", "sha256", "-show_entries",
        "packet=stream_index,pts,dts,duration,size,data_hash:packet_side_data=skip_samples,discard_padding",
    ], |line| {
        // 某些版本将带 Skip Samples 的包指纹放在下一行。
        if line.starts_with("packet|") && !partial.is_empty() {
            return Err(invalid("无法核实带预延迟的音频包指纹"));
        }
        if line.starts_with("packet|") || !partial.is_empty() {
            partial.push_str(line);
            if field(&partial,"data_hash").is_some() {
                let index = field(&partial, "stream_index").and_then(|s| s.parse::<u64>().ok());
                if index == Some(media.video.index) {
                    tracks[0].add(&partial)?;
                } else if index == Some(media.audio.index) {
                    tracks[1].add(&partial)?;
                } else {
                    return Err(invalid("出现未识别的媒体包"));
                }
                partial.clear();
            }
        }
        Ok(())
    })?;
    if !partial.is_empty() || tracks.iter().any(|p| p.count == 0 || p.skip < 0) {
        return Err(invalid("缺少可核对的音视频包"));
    }
    Ok(tracks)
}

// AAC 首包可能是负 PTS。实播第一帧由首包和解码器需跳过的采样共同决定。
fn decoded_samples(
    tools: &FfmpegTools,
    path: &Path,
    media: &Media,
    audio: &Packets,
) -> Result<i64, EditorError> {
    let error = || invalid("音频解码起点或有效样本数无法确认");
    let mut samples = 0_i64;
    let mut start = None;
    scan(
        tools,
        path,
        &[
            "-select_streams",
            "a:0",
            "-show_frames",
            "-show_entries",
            "frame=pts,nb_samples",
        ],
        |line| {
            if !line.starts_with("frame|") {
                return Ok(());
            }
            let pts = field(line, "pts")
                .and_then(|s| s.parse::<i64>().ok())
                .ok_or_else(error)?;
            let n = field(line, "nb_samples")
                .and_then(|s| s.parse::<i64>().ok())
                .filter(|n| *n > 0)
                .ok_or_else(error)?;
            let origin = *start.get_or_insert(pts);
            if origin.checked_add(samples) != Some(pts) {
                return Err(invalid("音频存在断流或多段时码，无法整体平移"));
            }
            samples = samples.checked_add(n).ok_or_else(error)?;
            Ok(())
        },
    )?;
    if start != Some(media.audio_start)
        || audio.first.checked_add(audio.skip) != start
        || samples == 0
    {
        return Err(error());
    }
    samples.checked_add(audio.skip).ok_or_else(error)
}

fn quiet(samples: &[u8]) -> bool {
    if samples.is_empty() || samples.len() % 4 != 0 {
        return false;
    }
    let mut energy = 0.0;
    for bytes in samples.chunks_exact(4) {
        let v = f32::from_le_bytes(bytes.try_into().unwrap()) as f64;
        if !v.is_finite() || v.abs() > 0.0005 {
            return false;
        }
        energy += v * v;
    }
    // 允许 AAC 编码器前瞻形成的极低底噪，峰值和整体能量均须接近静音。
    energy <= (samples.len() / 4) as f64 * 0.00002_f64.powi(2)
}

fn prefix_is_quiet(
    tools: &FfmpegTools,
    path: &Path,
    media: &Media,
    samples: i64,
) -> Result<bool, EditorError> {
    if samples == 0 {
        return Ok(true);
    }
    let error = || invalid("时间平移将截断或释放有声内容，无法无损校准");
    let size = (samples as u64)
        .checked_mul(media.audio.channels)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(error)?;
    if size > 64 * 1024 * 1024 {
        return Err(error());
    }
    let out = make_command(&tools.ffmpeg_bin)
        .args([
            "-nostdin",
            "-v",
            "error",
            "-xerror",
            "-protocol_whitelist",
            "file,pipe",
            "-i",
        ])
        .arg(path)
        .args([
            "-map",
            "0:a:0",
            "-af",
            &format!("atrim=end_sample={samples}"),
            "-f",
            "f32le",
            "pipe:1",
        ])
        .output()
        .map_err(|_| error())?;
    if !out.status.success()
        || !out.stderr.is_empty()
        || out.stdout.len() as u64 != size
        || out
            .stdout
            .chunks_exact(4)
            .any(|b| !f32::from_le_bytes(b.try_into().unwrap()).is_finite())
    {
        return Err(error());
    }
    Ok(quiet(&out.stdout))
}

// 恢复 AAC 编码预留的唯一例外：复原后必须与同版参考的音轨配置、可播放起点、
// 跳样和逐包数据完全一致。仅时长相同、音色近似或编码器相同都不是恢复依据。
fn restores_reference_priming(
    tools: &FfmpegTools,
    reference: &Path,
    restored: &Media,
    audio: &Packets,
    raw: &Packets,
    samples: i64,
) -> Result<bool, EditorError> {
    if restored.audio.codec != "aac" || restored.audio.config.is_none() || audio.skip <= 0 {
        return Ok(false);
    }
    let original = inspect(tools, reference)?;
    if original.audio != restored.audio
        || original.audio_start != restored.audio_start
        || i128::from(original.video_start) * i128::from(restored.video.timescale)
            != i128::from(restored.video_start) * i128::from(original.video.timescale)
    {
        return Ok(false);
    }
    let [_, active] = packets(tools, reference, &original, false)?;
    if active.first != audio.first
        || active.skip != audio.skip
        || decoded_samples(tools, reference, &original, &active)? != samples
        || !audio.clone().same_data(active)
    {
        return Ok(false);
    }
    let [_, physical] = packets(tools, reference, &original, true)?;
    Ok(physical.first == raw.first && physical.skip == raw.skip && raw.clone().same_data(physical))
}

fn movie_scale(v: u32, a: u32) -> Result<u32, EditorError> {
    let (mut x, mut y) = (v, a);
    while y != 0 {
        (x, y) = (y, x % y);
    }
    (v / x)
        .checked_mul(a)
        .filter(|&s| s <= i32::MAX as u32)
        .ok_or_else(|| invalid("音视频时间基不能同时精确保存"))
}

fn sample_shift(audio_delay_ms: f64, rate: u32) -> Result<i64, EditorError> {
    let shift = -(audio_delay_ms * rate as f64 / 1000.).round();
    if !shift.is_finite() || shift.abs() > i32::MAX as f64 || (audio_delay_ms != 0. && shift == 0.)
    {
        return Err(invalid("偏移超出可精确表达的音频范围"));
    }
    Ok(shift as i64)
}

/// 正值表示音频落后，需要提前。视频一律保留原 PTS，不通过增加片头黑帧补偿。
#[cfg(test)]
fn remux(
    tools: &FfmpegTools,
    source: &Path,
    output: &Path,
    audio_delay_ms: f64,
) -> Result<(), EditorError> {
    remux_checked(tools, source, output, audio_delay_ms, None)
}

pub(super) fn remux_with_reference(
    tools: &FfmpegTools,
    source: &Path,
    output: &Path,
    audio_delay_ms: f64,
    reference: &Path,
) -> Result<(), EditorError> {
    remux_checked(tools, source, output, audio_delay_ms, Some(reference))
}

fn remux_checked(
    tools: &FfmpegTools,
    source: &Path,
    output: &Path,
    audio_delay_ms: f64,
    reference: Option<&Path>,
) -> Result<(), EditorError> {
    if !audio_delay_ms.is_finite()
        || source == output
        || reference.is_some_and(|r| !r.is_file() || r == output)
        || !source.is_file()
        || output.symlink_metadata().is_ok()
    {
        return Err(EditorError::invalid_input(
            "请核对输入文件、校准毫秒数及未占用的输出位置",
        ));
    }
    let src = source
        .canonicalize()
        .map_err(|_| invalid("找不到原始媒体"))?;
    let before = inspect(tools, &src)?;
    let rate = before.audio.timescale;
    let shift = sample_shift(audio_delay_ms, rate)?;
    let scale = movie_scale(before.video.timescale, rate)?;
    let [v1, a1] = packets(tools, &src, &before, false)?;
    let [raw_v1, raw_a1] = packets(tools, &src, &before, true)?;
    if raw_v1.count != v1.count || raw_a1.count != a1.count {
        return Err(invalid("原片包含隐藏剪辑包，直接重封装会丢失素材"));
    }
    let before_samples = decoded_samples(tools, &src, &before, &a1)?;
    let (first, second) = if before.video.index < before.audio.index {
        ("0:v:0", "1:a:0")
    } else {
        ("1:a:0", "0:v:0")
    };
    let out = make_command(&tools.ffmpeg_bin)
        .args([
            "-nostdin",
            "-v",
            "error",
            "-xerror",
            "-n",
            "-copyts",
            "-protocol_whitelist",
            "file,pipe",
            "-i",
        ])
        .arg(&src)
        .args([
            "-itsoffset",
            &format!("{:.9}", shift as f64 / rate as f64),
            "-protocol_whitelist",
            "file,pipe",
            "-i",
        ])
        .arg(&src)
        .args([
            "-map",
            first,
            "-map",
            second,
            "-c",
            "copy",
            "-tag:v",
            &before.video.tag,
            "-avoid_negative_ts",
            "disabled",
            "-use_editlist",
            "1",
            "-movie_timescale",
            &scale.to_string(),
            "-video_track_timescale",
            &before.video.timescale.to_string(),
            "-movflags",
            "+faststart",
        ])
        .arg(output)
        .output()
        .map_err(|_| invalid("无法启动音画时间校准"))?;
    if !out.status.success() || !out.stderr.is_empty() {
        return Err(invalid(
            "该文件无法直接复制音视频包，请检查输出格式和可用空间",
        ));
    }
    let after = inspect(tools, output)?;
    if before.video != after.video
        || before.audio != after.audio
        || before.video_frames != after.video_frames
        || before.video_start != after.video_start
    {
        return Err(invalid("校准后画面、轨道或编码参数发生变化"));
    }
    let [v2, a2] = packets(tools, output, &after, false)?;
    let [raw_v2, raw_a2] = packets(tools, output, &after, true)?;
    if v1.first != v2.first || a1.first.checked_add(shift) != Some(a2.first) {
        return Err(invalid("封装器未精确应用目标音频偏移"));
    }
    if before_samples != decoded_samples(tools, output, &after, &a2)? {
        return Err(invalid("校准前后音频有效样本范围不一致"));
    }
    let audible = || invalid("时间平移将截断或释放有声内容，无法无损校准");
    if a2.skip > a1.skip && !prefix_is_quiet(tools, &src, &before, a2.skip - a1.skip)? {
        let reference = reference
            .filter(|_| a1.skip == 0 && a1.first >= 0)
            .ok_or_else(audible)?;
        if !restores_reference_priming(tools, reference, &after, &a2, &raw_a2, before_samples)? {
            return Err(audible());
        }
    } else if a2.skip < a1.skip && !prefix_is_quiet(tools, output, &after, a1.skip - a2.skip)? {
        return Err(audible());
    }
    if !v1.same_data(v2)
        || !a1.same_data(a2)
        || !raw_v1.same_data(raw_v2)
        || !raw_a1.same_data(raw_a2)
    {
        return Err(invalid("音视频压缩包或相对时码发生变化，已拒绝发布"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet(pts: i64, digit: &str) -> String {
        format!(
            "packet|stream_index=1|pts={pts}|dts={pts}|duration=1024|size=64|data_hash=SHA256:{}",
            digit.repeat(64)
        )
    }

    fn pair(start: i64, gap: i64, tail: &str) -> Packets {
        let mut p = Packets::default();
        p.add(&packet(start, "a")).unwrap();
        p.add(&packet(start + gap, tail)).unwrap();
        p
    }

    #[test]
    fn packet_integrity_only_allows_unmodified_translation() {
        assert!(pair(0, 1024, "b").same_data(pair(-3072, 1024, "b")));
        assert!(!pair(0, 1024, "b").same_data(pair(-3072, 1024, "c")));
        assert!(!pair(0, 1024, "b").same_data(pair(-3072, 1025, "b")));
        let mut shorter = Packets::default();
        shorter.add(&packet(0, "a")).unwrap();
        assert!(!shorter.same_data(pair(0, 1024, "b")));
        assert!(Packets::default()
            .add("packet|pts=0|dts=0|size=10")
            .is_err());
    }

    #[test]
    fn accounts_for_existing_aac_priming_and_positive_track_starts() {
        let mut audio = Packets::default();
        let first=packet(-1024,"e")+"|side_datum/skip_samples:skip_samples=1024|side_datum/skip_samples:discard_padding=0";
        audio.add(&first).unwrap();
        assert_eq!(audio.first + audio.skip, 0);
        assert!(audio.add(&first).is_err());
        let late = pair(4410, 1024, "b");
        assert_eq!(late.first + sample_shift(100.0, 44100).unwrap(), 0);
        assert_eq!(sample_shift(73.13, 44100).unwrap(), -3225);
        assert_eq!(sample_shift(-83.333, 48000).unwrap(), 4000);
        assert!(sample_shift(f64::NAN, 44100).is_err());
        assert!(sample_shift(0.001, 44100).is_err());
        let scale = movie_scale(19200, 44100).unwrap();
        assert_eq!((scale % 19200, scale % 44100), (0, 0));
        assert!(movie_scale(1_000_000_007, 44100).is_err());
    }

    #[test]
    fn audible_or_unreadable_prefix_is_not_encoder_padding() {
        assert!(quiet(&0.0f32.to_le_bytes()));
        assert!(!quiet(&[]));
        assert!(!quiet(&f32::NAN.to_le_bytes()));
        assert!(!quiet(&0.0001f32.to_le_bytes()));
        let mut transient = vec![0; 4 * 10000];
        transient.extend(0.001f32.to_le_bytes());
        assert!(!quiet(&transient));
    }

    #[test]
    fn never_overwrites_original_or_an_existing_output() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("before.mp4");
        let output = dir.path().join("after.mp4");
        std::fs::write(&input, b"before").unwrap();
        std::fs::write(&output, b"after").unwrap();
        let tools = FfmpegTools {
            ffmpeg_bin: dir.path().join("missing"),
            ffprobe_bin: dir.path().join("missing"),
            encoder: String::new(),
        };
        assert_eq!(
            remux(&tools, &input, &input, 100.).unwrap_err().code,
            "INVALID_INPUT"
        );
        assert_eq!(
            remux(&tools, &input, &output, 100.).unwrap_err().code,
            "INVALID_INPUT"
        );
        assert_eq!(std::fs::read(input).unwrap(), b"before");
        assert_eq!(std::fs::read(output).unwrap(), b"after");
    }
}
