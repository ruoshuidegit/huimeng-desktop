//! 比较同一剪辑的两次渲染。以每份文件的首画面为本地时钟零点，
//! 只用实际解码信号估算延迟；不把封装时长、文件类型或编码器当作校准依据。
use std::path::Path;
use std::process::Output;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::ffmpeg::{make_command, FfmpegTools};
use super::model::EditorError;
use super::shot_picture::{self, Film, PicturePair, SYNC_PIXELS as PIXELS};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Measurements {
    pub points: Vec<MeasurePoint>,
    pub reference_duration_ms: f64,
    pub candidate_duration_ms: f64,
    pub reference_fps: f64,
    pub candidate_fps: f64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct MeasurePoint {
    pub at_ms: f64,
    pub audio_delay_ms: Option<f64>,
    pub video_delay_ms: Option<f64>,
    /// 正数为待测文件的声音相对画面落后。仅当两个信号可独立定位时有效。
    pub relative_ms: Option<f64>,
    pub audio_confidence: f64,
    pub video_confidence: f64,
    pub audio_matches: usize,
    pub video_matches: usize,
}

const SEARCH_MS: f64 = 1_500.0;
const SAMPLES_MS: usize = 16;
const BLOCK: usize = 8; // 2kHz 粗定位，回到 16kHz 细化。

fn invalid(msg: &str) -> EditorError {
    EditorError::new("AV_MEASURE_FAILED", 422, msg)
}

fn checked(output: std::io::Result<Output>) -> Result<Output, EditorError> {
    let data = output.map_err(|e| EditorError::io_error(format!("无法启动本地音画检测：{e}")))?;
    if !data.status.success() {
        return Err(invalid("无法读取指定区间，请检查本机解码工具和素材"));
    }
    Ok(data)
}

fn number(v: &Value) -> Option<f64> {
    v.as_f64()
        .or_else(|| v.as_str()?.parse().ok())
        .filter(|x| x.is_finite())
}

fn ratio(v: &Value) -> Option<f64> {
    let (a, b) = v.as_str()?.split_once('/')?;
    let r = a.parse::<f64>().ok()? / b.parse::<f64>().ok()?;
    (r.is_finite() && r > 0.).then_some(r)
}

struct Input<'a> {
    path: &'a Path,
    origin: f64,
    duration_ms: f64,
    fps: f64,
    audio: Option<u64>,
}

impl<'a> Input<'a> {
    fn open(tools: &FfmpegTools, path: &'a Path) -> Result<Self, EditorError> {
        let path = dunce::simplified(path);
        if !path.is_file() {
            return Err(EditorError::not_found("找不到音画检测所需的本地素材"));
        }
        let data = checked(make_command(&tools.ffprobe_bin)
            .args(["-v","error","-protocol_whitelist","file,pipe","-show_entries",
                "stream=index,codec_type,start_pts,start_time,time_base,avg_frame_rate,r_frame_rate,duration:stream_disposition=attached_pic:format=format_name,start_time,duration",
                "-of","json"]).arg(path).output())?;
        let doc: Value =
            serde_json::from_slice(&data.stdout).map_err(|_| invalid("素材时基无法核对"))?;
        let entries = doc["streams"]
            .as_array()
            .ok_or_else(|| invalid("素材缺少轨道信息"))?;
        let mut videos = entries
            .iter()
            .filter(|t| t["codec_type"] == "video" && t["disposition"]["attached_pic"] != 1);
        let mut sounds = entries.iter().filter(|t| t["codec_type"] == "audio");
        let video = videos.next().ok_or_else(|| invalid("素材中没有视频轨"))?;
        let audio = sounds.next().and_then(|t| t["index"].as_u64());
        if videos.next().is_some() || sounds.next().is_some() {
            return Err(invalid("请先选择只有一条画面和一条音轨的成片"));
        }
        let origin = number(&video["start_pts"])
            .zip(ratio(&video["time_base"]))
            .map(|(pts, tb)| pts * tb)
            .or_else(|| number(&video["start_time"]))
            .ok_or_else(|| invalid("无法核对首帧起点"))?;
        let duration = number(&video["duration"])
            .or_else(|| {
                let format = &doc["format"];
                let duration = number(&format["duration"])?;
                // 部分容器的总长包含非零起点。没有流时长时，区间可信度仍须实际解码确认。
                Some(
                    if format["format_name"]
                        .as_str()
                        .is_some_and(|name| name.contains("matroska"))
                        && duration > origin
                        && origin > 0.
                        && number(&format["start_time"])? > 0.
                    {
                        duration - origin
                    } else {
                        duration
                    },
                )
            })
            .filter(|d| *d > 0.)
            .ok_or_else(|| invalid("无法核对画面时长"))?;
        let fps = ratio(&video["avg_frame_rate"])
            .or_else(|| ratio(&video["r_frame_rate"]))
            .ok_or_else(|| invalid("无法核对画面帧率"))?;
        Ok(Self {
            path,
            origin,
            duration_ms: duration * 1000.,
            fps,
            audio,
        })
    }

    fn extract_audio(
        &self,
        tools: &FfmpegTools,
        start_ms: f64,
        end_ms: f64,
    ) -> Result<Output, EditorError> {
        let begin = self.origin + start_ms / 1000.;
        let end = self.origin + end_ms / 1000.;
        let mut cmd = make_command(&tools.ffmpeg_bin);
        cmd.args([
            "-hide_banner",
            "-nostdin",
            "-nostats",
            "-loglevel",
            "info",
            "-xerror",
            "-protocol_whitelist",
            "file,pipe",
            "-copyts",
            "-filter_threads",
            "1",
        ]);
        // 从目标之前的关键帧解码，保留实际 PTS。禁用隐式二次裁剪，预留重采样前瞻。
        if begin > 0.75 {
            cmd.args([
                "-noaccurate_seek",
                "-seek_timestamp",
                "1",
                "-ss",
                &format!("{:.9}", begin - 0.75),
            ]);
        }
        cmd.args(["-threads", "2", "-i"]).arg(self.path);
        let trim = format!("trim=start={begin:.9}:end={end:.9}");
        let index = self.audio.ok_or_else(|| invalid("素材没有音轨"))?;
        let audio =
            format!("aresample=16000,a{trim},asettb=1/16000,asetnsamples=n=1600:p=0,ashowinfo");
        cmd.args([
            "-map",
            &format!("0:{index}"),
            "-vn",
            "-af",
            &audio,
            "-ac",
            "1",
            "-ar",
            "16000",
            "-frames:a",
            "256",
            "-f",
            "f32le",
        ]);
        checked(cmd.arg("pipe:1").output())
    }

    fn segment(
        &self,
        tools: &FfmpegTools,
        film: &Film,
        left: f64,
        right: f64,
    ) -> Result<Segment, EditorError> {
        // 帧时钟与声音均以视频轨的绝对起点换算，保留非零起点和变帧率间隔。
        let origin_ms = self.origin * 1000.;
        let at = |ms: f64| ((origin_ms + ms) * 1000.).round() as i64;
        let (pts, pixels) = film.sync_window(at(left), at(right));
        let video = Picture {
            pixels: pixels.to_vec(),
            times: pts.iter().map(|&v| v as f64 / 1000. - origin_ms).collect(),
        };
        let mut audio = Sound::default();
        if self.audio.is_some() {
            let decoded = self.extract_audio(tools, left, right)?;
            let mut pts = timestamps(&decoded.stderr, "Parsed_ashowinfo_");
            if let Some(first) = pts.next() {
                // 经解码器处理 AAC 跳过样本后再读取时间。不假定视频与音轨同时开始。
                let mut count = 1;
                let continuous = pts.all(|p| {
                    let expected = first + 1600 * count;
                    count += 1;
                    p.abs_diff(expected) <= 2
                });
                let samples = decoded.stdout.len() / 4;
                if continuous && samples.div_ceil(1600) == count as usize {
                    let signal: Vec<f32> = decoded
                        .stdout
                        .chunks_exact(4)
                        .map(|b| f32::from_le_bytes(b.try_into().unwrap()))
                        .collect();
                    if signal.iter().all(|s| s.is_finite()) {
                        audio = Sound::new(
                            first as f64 / SAMPLES_MS as f64 - self.origin * 1000.,
                            signal,
                        );
                    }
                }
            }
        }
        Ok(Segment { audio, video })
    }
}

fn timestamps<'a>(stderr: &'a [u8], filter: &'static str) -> impl Iterator<Item = i64> + 'a {
    stderr.split(|&b| b == b'\n').filter_map(move |line| {
        let row = std::str::from_utf8(line).ok()?;
        if !row.contains(filter) {
            return None;
        }
        row.split_once(" pts:")?
            .1
            .split_whitespace()
            .next()?
            .parse()
            .ok()
    })
}

struct Segment {
    audio: Sound,
    video: Picture,
}

struct Picture {
    pixels: Vec<u8>,
    times: Vec<f64>,
}

#[derive(Default)]
pub(super) struct Sound {
    start_ms: f64,
    signal: Vec<f32>,
    coarse: Vec<f32>,
}

#[derive(Clone, Copy)]
pub(super) struct Hit {
    pub(super) delay: f64,
    pub(super) confidence: f64,
}

impl Sound {
    pub(super) fn new(start_ms: f64, signal: Vec<f32>) -> Self {
        let coarse = signal
            .chunks_exact(BLOCK)
            .map(|v| v.iter().sum::<f32>() / BLOCK as f32)
            .collect();
        Self {
            start_ms,
            signal,
            coarse,
        }
    }

    fn time(&self, sample: usize) -> f64 {
        self.start_ms + sample as f64 / SAMPLES_MS as f64
    }

    fn index(&self, at_ms: f64) -> isize {
        ((at_ms - self.start_ms) * SAMPLES_MS as f64).round() as isize
    }

    fn locate(&self, other: &Self, first: usize, expected_ms: f64) -> Option<(usize, f64, f64)> {
        const WINDOW: usize = 120 * SAMPLES_MS;
        let template = self.signal.get(first..first + WINDOW)?;
        let expected = other.index(expected_ms);
        let radius = (SEARCH_MS * SAMPLES_MS as f64) as isize;
        let start = (expected - radius).max(0) as usize / BLOCK;
        let stop = ((expected + radius).max(0) as usize / BLOCK)
            .min(other.coarse.len().checked_sub(WINDOW / BLOCK)?);
        if stop <= start + 100 {
            return None;
        }
        let coarse_start = first / BLOCK;
        let short = self
            .coarse
            .get(coarse_start..coarse_start + WINDOW / BLOCK)?;
        let corr = correlations(short, &other.coarse[start..stop + WINDOW / BLOCK])?;
        let (best, score) = peak(&corr)?;
        // 重复音色、节拍与稳定单音可能有多个同强度峰。近邻样本不作为第二个事件。
        let second = corr
            .iter()
            .enumerate()
            .filter(|(i, _)| i.abs_diff(best) > 36)
            .map(|(_, s)| *s)
            .fold(-1.0_f64, f64::max);
        if score < 0.65 || score - second < 0.085 {
            return None;
        }
        let center = (start + best) * BLOCK;
        let begin = center.saturating_sub(BLOCK * 2);
        let end = (center + 2 * BLOCK + WINDOW).min(other.signal.len());
        let fine = correlations(template, &other.signal[begin..end])?;
        let (at, c) = peak(&fine)?;
        if c < 0.74 {
            return None;
        }
        // 对峰顶三点拟合抛物线；只用于已通过唯一性校验的局部峰。
        let fraction = if at > 0 && at + 1 < fine.len() {
            let curvature = 2.0 * c - fine[at - 1] - fine[at + 1];
            if curvature > 1e-8 {
                ((fine[at + 1] - fine[at - 1]) / (2.0 * curvature)).clamp(-0.5, 0.5)
            } else {
                0.0
            }
        } else {
            0.0
        };
        Some((
            begin + at,
            c.min((score - second + 0.65).min(1.0)),
            fraction,
        ))
    }

    pub(super) fn matched(&self, other: &Self, at: f64) -> Option<Hit> {
        let first = usize::try_from(self.index(at - 60.)).ok()?;
        let (hit, quality, fraction) = self.locate(other, first, self.time(first))?;
        let (reverse, back, _) = other.locate(self, hit, other.time(hit))?;
        if first.abs_diff(reverse) > SAMPLES_MS * 2 {
            return None;
        }
        let delay = other.time(hit) - self.time(first) + fraction / SAMPLES_MS as f64;
        if delay.abs() >= SEARCH_MS - 1. {
            return None;
        }
        Some(Hit {
            delay,
            confidence: quality.min(back),
        })
    }
}

// 滑动的去均值归一化互相关。静音、直流和无效样本不能提供定位证据。
fn correlations(window: &[f32], data: &[f32]) -> Option<Vec<f64>> {
    if window.is_empty() || window.len() > data.len() {
        return None;
    }
    let n = window.len();
    let mean = window.iter().sum::<f32>() / n as f32;
    let x: Vec<f32> = window.iter().map(|v| v - mean).collect();
    let energy = x.iter().map(|v| f64::from(*v).powi(2)).sum::<f64>();
    if energy < 1e-6 * n as f64 {
        return None;
    }
    let mut sum = 0.0;
    let mut squares = 0.0;
    let mut result = Vec::with_capacity(data.len() + 1 - n);
    for (i, &sample) in data.iter().enumerate() {
        let y = sample as f64;
        sum += y;
        squares += y * y;
        if i >= n {
            let old = data[i - n] as f64;
            sum -= old;
            squares -= old * old;
        }
        if i + 1 < n {
            continue;
        }
        let power = squares - sum * sum / n as f64;
        let value = if power > 1e-6 * n as f64 {
            let row = &data[i + 1 - n..=i];
            let dot = x.iter().zip(row).map(|(&a, &b)| a * b).sum::<f32>();
            (dot as f64 / (energy * power).sqrt()).clamp(-1., 1.)
        } else {
            -1.
        };
        result.push(value);
    }
    Some(result)
}

fn peak(values: &[f64]) -> Option<(usize, f64)> {
    values
        .iter()
        .copied()
        .enumerate()
        .max_by(|(_, x), (_, y)| x.total_cmp(y))
}

impl Picture {
    fn frame(&self, index: usize) -> &[u8] {
        &self.pixels[index * PIXELS..(index + 1) * PIXELS]
    }

    fn locate(&self, frame: &[u8], at: f64, period: f64) -> Option<(usize, f64)> {
        let first = self.times.partition_point(|&t| t < at - SEARCH_MS);
        let end = self.times.partition_point(|&t| t <= at + SEARCH_MS);
        let costs: Vec<f64> = (first..end)
            .map(|j| {
                let diff = frame
                    .iter()
                    .zip(self.frame(j))
                    .map(|(x, y)| u32::from(x.abs_diff(*y)))
                    .sum::<u32>();
                diff as f64 / PIXELS as f64
            })
            .collect();
        let (i, best) = costs
            .iter()
            .copied()
            .enumerate()
            .min_by(|(_, x), (_, y)| x.total_cmp(y))?;
        let candidate = first + i;
        let alt = costs
            .iter()
            .copied()
            .enumerate()
            .filter(|(j, _)| (self.times[first + j] - self.times[candidate]).abs() > period * 1.6)
            .map(|(_, v)| v)
            .fold(256., f64::min);
        if best > 10.0 || alt >= 256. || alt - best < (0.17 * best).max(0.55) {
            return None;
        }
        Some((
            candidate,
            (1. - best / 25.).min(0.6 + (alt - best) / 8.).clamp(0., 1.),
        ))
    }

    fn matched(&self, other: &Self, i: usize, period: f64) -> Option<Hit> {
        let (j, confidence) = other.locate(self.frame(i), self.times[i], period)?;
        let (back, reverse) = self.locate(other.frame(j), other.times[j], period)?;
        if (self.times[i] - self.times[back]).abs() > 0.55 * period {
            return None;
        }
        let delay = other.times[j] - self.times[i];
        if delay.abs() >= SEARCH_MS - 1. {
            return None;
        }
        Some(Hit {
            delay,
            confidence: confidence.min(reverse),
        })
    }
}

fn consensus(mut hits: Vec<Hit>, minimum: usize, tolerance: f64) -> (Option<f64>, f64, usize) {
    if hits.len() < minimum {
        return (None, 0., 0);
    }
    hits.sort_by(|a, b| a.delay.total_cmp(&b.delay));
    let mid = hits.len() / 2;
    let center = (hits[(hits.len() - 1) / 2].delay + hits[mid].delay) * 0.5;
    let total = hits.len();
    hits.retain(|m| (m.delay - center).abs() <= tolerance);
    if hits.len() < minimum || hits.len() * 3 < total * 2 {
        return (None, 0., 0);
    }
    let confidence = hits.iter().map(|m| m.confidence).sum::<f64>() / total as f64;
    let value = (hits[(hits.len() - 1) / 2].delay + hits[hits.len() / 2].delay) * 0.5;
    (Some(value), confidence, hits.len())
}

fn measure_point(r: &Segment, c: &Segment, at: f64, period: f64) -> MeasurePoint {
    let sounds = [-320., -160., 0., 160., 320.]
        .iter()
        .filter_map(|dt| r.audio.matched(&c.audio, at + dt))
        .collect();
    let (audio_delay_ms, audio_confidence, audio_matches) = consensus(sounds, 2, 3.);
    let first = r.video.times.partition_point(|&t| t < at - 390.);
    let end = r.video.times.partition_point(|&t| t < at + 390.);
    let stride = (end - first).div_ceil(31).max(1);
    let pictures = (first..end)
        .step_by(stride)
        .filter_map(|i| r.video.matched(&c.video, i, period))
        .collect();
    let (video_delay_ms, video_confidence, video_matches) = consensus(pictures, 4, period * 0.6);
    MeasurePoint {
        at_ms: at,
        audio_delay_ms,
        video_delay_ms,
        relative_ms: audio_delay_ms.zip(video_delay_ms).map(|(a, v)| a - v),
        audio_confidence,
        video_confidence,
        audio_matches,
        video_matches,
    }
}

fn positions(duration: f64) -> Vec<f64> {
    let mut values = Vec::new();
    let mut t = 450.;
    while t < 5000. && t <= duration - 350. {
        values.push(t);
        t += 950.;
    }
    if duration >= 6700. {
        let count = (((duration - 5000.) / 2400.).ceil() as usize).clamp(2, 24);
        for i in 0..count {
            values.push(5500. + (duration - 5950.) * i as f64 / (count - 1) as f64);
        }
    } else if duration > 1050. && values.last().is_none_or(|last| duration - last > 1100.) {
        values.push(duration - 450.);
    }
    values
}

pub(super) fn measure(
    tools: &FfmpegTools,
    reference: &Path,
    candidate: &Path,
) -> Result<(Measurements, PicturePair), EditorError> {
    let source = Input::open(tools, reference)?;
    let target = Input::open(tools, candidate)?;
    let pictures = shot_picture::decode_pair(tools, reference, candidate)?;
    let duration_ms = source.duration_ms.min(target.duration_ms);
    let mut result = Measurements {
        reference_duration_ms: source.duration_ms,
        candidate_duration_ms: target.duration_ms,
        reference_fps: source.fps,
        candidate_fps: target.fps,
        points: Vec::new(),
    };
    let period = 1000. / source.fps.min(target.fps);
    let slots = positions(duration_ms);
    let mut next = 0;
    while next < slots.len() {
        let first = slots[next];
        // 相邻抽样点共用同一个音频解码窗口，画面来自已有的全片指纹。
        let stop = slots.partition_point(|&t| t <= first + 11_000.);
        let left = (first - SEARCH_MS - 550.).max(0.);
        let right = (slots[stop - 1] + SEARCH_MS + 550.).min(duration_ms + SEARCH_MS);
        let r = source.segment(tools, &pictures.reference, left, right)?;
        let c = target.segment(tools, &pictures.candidate, left, right)?;
        for &at in &slots[next..stop] {
            result.points.push(measure_point(&r, &c, at, period));
        }
        next = stop;
    }
    Ok((result, pictures))
}

#[cfg(test)]
mod tests {
    use super::*;

    // 仅在内存中构造无量纲测量序列，用于验证归一化、时间戳与峰值唯一性。
    fn sequence(count: usize, seed: u32) -> Vec<f32> {
        let mut value = seed;
        (0..count)
            .map(|_| {
                value = value.wrapping_mul(1664525).wrapping_add(1013904223);
                (value >> 16) as f32 / 65536. - 0.5
            })
            .collect()
    }

    fn moving(shift_ms: f64) -> Picture {
        let times = (0..38)
            .map(|i| i as f64 * 40.0 + (i % 3) as f64 * 3. + shift_ms)
            .collect();
        let pixels = (0..38)
            .flat_map(|i| (0..PIXELS).map(move |j| ((j * (i + 5) + i * 7) % 201) as u8))
            .collect();
        Picture { pixels, times }
    }

    #[test]
    fn estimate_relative_offset_from_two_independent_nonzero_clocks() {
        let signal = sequence(24000, 33);
        let reference = Segment {
            audio: Sound::new(28., signal.clone()),
            video: moving(0.),
        };
        for (sound, video) in [(76.5, 17.0), (-53.25, 40.5), (11.25, 11.25)] {
            let candidate = Segment {
                audio: Sound::new(
                    28. + sound,
                    signal.iter().map(|v| v * 0.17 + 0.05).collect(),
                ),
                video: moving(video),
            };
            let point = measure_point(&reference, &candidate, 700., 40.);
            assert!((point.audio_delay_ms.unwrap() - sound).abs() < 0.01);
            assert!((point.video_delay_ms.unwrap() - video).abs() < 0.01);
            assert!((point.relative_ms.unwrap() - sound + video).abs() < 0.01);
        }
    }

    #[test]
    fn reject_ambiguous_or_missing_measurements() {
        let repeated = Sound::new(0., sequence(800, 3).repeat(24));
        assert!(repeated.matched(&repeated, 500.).is_none());
        let silent = Sound::new(0., vec![0.; 24000]);
        assert!(silent.matched(&silent, 500.).is_none());
        let random = Sound::new(0., sequence(24000, 7));
        assert!(random
            .matched(&Sound::new(0., sequence(24000, 15)), 550.)
            .is_none());
        let mut still = moving(0.);
        still.pixels.fill(55);
        let segment = Segment {
            audio: random,
            video: still,
        };
        let point = measure_point(&segment, &segment, 600., 40.);
        assert!(
            point.audio_delay_ms.is_some()
                && point.video_delay_ms.is_none()
                && point.relative_ms.is_none()
        );
    }

    #[test]
    fn different_sample_indices_and_global_pts_both_count() {
        let original = sequence(24000, 5);
        let a = Sound::new(34.5, original.clone());
        let b = Sound::new(81.5, original[536..].to_vec());
        let result = a.matched(&b, 600.).unwrap();
        assert!((result.delay - (81.5 - 34.5 - 536. / 16.)).abs() < 0.01);
    }

    #[test]
    fn sub_sample_peak_preserves_direction_and_resolves_fractional_shift() {
        // 对同一随机数列作局部平滑后移动四分之一格，避免整数峰掩盖亚采样偏移。
        let raw = sequence(24010, 452);
        let values: Vec<_> = raw
            .windows(5)
            .map(|w| (w[0] + 4. * w[1] + 6. * w[2] + 4. * w[3] + w[4]) / 16.)
            .collect();
        let shifted = values
            .windows(2)
            .map(|w| w[1] * 0.75 + w[0] * 0.25)
            .collect();
        let a = Sound::new(0., values[1..].to_vec());
        let b = Sound::new(0., shifted);
        for (first, second, sign) in [(&a, &b, 1.), (&b, &a, -1.)] {
            let delay = first.matched(second, 600.).unwrap().delay;
            assert!((delay * SAMPLES_MS as f64 - sign * 0.25).abs() < 0.08);
        }
    }

    #[test]
    fn local_discontinuities_do_not_become_a_single_measurement() {
        let hits = [-51., -51., 125., 125.].map(|delay| Hit {
            delay,
            confidence: 1.,
        });
        assert!(consensus(hits.into(), 2, 3.).0.is_none());
        let t = positions(300_000.);
        assert!(t.iter().filter(|&&s| s < 5000.).count() >= 5 && t.len() <= 30);
        assert!(t.windows(2).all(|x| x[1] > x[0]));
        assert!(t.last().unwrap() > &299_000.);
        for len in [1650., 3000., 5900., 6060., 6700., 9000., 60_000.] {
            assert!(positions(len)
                .windows(2)
                .all(|pair| pair[1] - pair[0] >= 650.));
        }
    }
}
