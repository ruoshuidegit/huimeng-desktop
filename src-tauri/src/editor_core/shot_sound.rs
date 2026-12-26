//! 与同版参考片在播放时钟上逐镜核对原声。先移除实测全局延迟，再区分局部错位、
//! 异常掉声和两版共同的静音。字幕只定义加密采样区间，不把字幕字数当作已识别的词。
use super::{
    av_measure::Sound,
    ffmpeg::{make_command, FfmpegTools},
    model::EditorError,
    shot_qc::{AudioPatch, AudioScan, Issue, Shot, Span},
};
use serde_json::Value;
use std::path::Path;

const RATE: usize = 16; // 每毫秒的采样数，与 Sound 的 16 kHz 时钟一致。
const CHUNK_MS: u64 = 30_000;
const CONTEXT_MS: u64 = 320;
const LOW: f32 = 0.000_316_228; // -70 dBFS 峰值
const ACTIVE_POWER: f64 = 0.000_004; // 约 -54 dBFS，给编码底噪留余量。
type Frame = [f32; 2];

fn invalid(message: &str) -> EditorError {
    EditorError::new("SHOT_AUDIO_FAILED", 422, message)
}

struct Track<'a> {
    file: &'a Path,
    // 在视频起点加上本次测得的偏移，保留非零 PTS 与播放列表的有效起点。
    zero: i64,
    applied_ms: f64,
    channels: usize,
}

impl<'a> Track<'a> {
    fn open(tools: &FfmpegTools, file: &'a Path, offset: f64) -> Result<Self, EditorError> {
        let file = dunce::simplified(file);
        let data = make_command(&tools.ffprobe_bin)
            .args([
                "-v", "error", "-protocol_whitelist", "file,pipe", "-show_entries",
                "stream=codec_type,start_pts,start_time,time_base,channels:stream_disposition=attached_pic",
                "-of", "json",
            ])
            .arg(file)
            .output()
            .map_err(|_| invalid("无法启动音轨探测"))?;
        let message = || invalid("请使用单路视频、单路原声的同版本地成片");
        if !data.status.success() {
            return Err(message());
        }
        let doc: Value = serde_json::from_slice(&data.stdout).map_err(|_| message())?;
        let tracks = doc["streams"].as_array().ok_or_else(message)?;
        let mut picture = tracks
            .iter()
            .filter(|t| t["codec_type"] == "video" && t["disposition"]["attached_pic"] != 1);
        let video = picture.next().ok_or_else(message)?;
        let mut sounds = tracks.iter().filter(|t| t["codec_type"] == "audio");
        let channels = match sounds.next() {
            Some(a) => a["channels"]
                .as_u64()
                .filter(|c| *c > 0)
                .ok_or_else(message)? as usize,
            None => 0,
        };
        if picture.next().is_some() || sounds.next().is_some() {
            return Err(message());
        }
        let origin = video["start_pts"]
            .as_i64()
            .and_then(|t| {
                let (n, d) = video["time_base"].as_str()?.split_once('/')?;
                Some(t as f64 * n.parse::<f64>().ok()? / d.parse::<f64>().ok()?)
            })
            .or_else(|| video["start_time"].as_str()?.parse().ok())
            .filter(|x| x.is_finite() && x.abs() < 1e10)
            .ok_or_else(|| invalid("无法确定逐镜音轨的首画面时刻"))?
            * 1000.;
        let zero = ((origin + offset) * RATE as f64).round() as i64;
        Ok(Self {
            file,
            zero,
            applied_ms: zero as f64 / RATE as f64 - origin,
            channels,
        })
    }

    fn decode(&self, tools: &FfmpegTools, start: u64, end: u64) -> Result<Vec<Frame>, EditorError> {
        let first = self.zero + start as i64 * RATE as i64;
        let samples = (end - start) as usize * RATE;
        let mut cmd = make_command(&tools.ffmpeg_bin);
        cmd.args([
            "-nostdin",
            "-v",
            "error",
            "-xerror",
            "-protocol_whitelist",
            "file,pipe",
            "-copyts",
            "-threads",
            "1",
            "-filter_threads",
            "1",
        ]);
        let seek = first as f64 / 16000. - 1.;
        if seek > 0. {
            cmd.args([
                "-noaccurate_seek",
                "-seek_timestamp",
                "1",
                "-ss",
                &format!("{seek:.8}"),
            ]);
        }
        // 先统一采样时钟，再按实际时间戳保留迟到的首包和中间断流。过短音轨补零仅用于比较。
        let af = format!("aresample=16000,asettb=1/16000,asetpts=PTS-({first}),aresample=16000:async=1:first_pts=0:min_hard_comp=0.001,atrim=end_sample={samples}");
        let data = cmd
            .arg("-i")
            .arg(self.file)
            .args([
                "-map", "0:a:0", "-vn", "-af", &af, "-ac", "2", "-f", "f32le", "pipe:1",
            ])
            .output()
            .map_err(|_| invalid("无法启动逐镜音轨解码"))?;
        if !data.status.success()
            || !data.stderr.is_empty()
            || data.stdout.len() % 8 != 0
            || data.stdout.len() > 8 * samples
        {
            return Err(invalid("音轨解码不完整，请检查素材或重新导出"));
        }
        let mut result = Vec::with_capacity(samples);
        for pair in data.stdout.chunks_exact(8) {
            let l = f32::from_le_bytes(pair[..4].try_into().unwrap());
            let r = f32::from_le_bytes(pair[4..].try_into().unwrap());
            if !l.is_finite() || !r.is_finite() {
                return Err(invalid("音轨采样无效"));
            }
            result.push([l, r]);
        }
        result.resize(samples, [0.; 2]);
        Ok(result)
    }
}

fn protected(spans: &[Span], a: u64, b: u64) -> bool {
    spans.iter().any(|s| s.start_ms < b && s.end_ms > a)
}

fn power(samples: &[Frame], side: usize) -> f64 {
    samples
        .iter()
        .map(|s| (s[side] as f64).powi(2))
        .sum::<f64>()
        / samples.len().max(1) as f64
}

fn median(data: &mut [f64]) -> Option<f64> {
    if data.is_empty() {
        return None;
    }
    data.sort_by(f64::total_cmp);
    Some((data[(data.len() - 1) / 2] + data[data.len() / 2]) * 0.5)
}

#[derive(Clone, Copy)]
struct Problem {
    start: u64,
    end: u64,
    kind: &'static str,
}

/// 按参考片时钟累计低电平区间，即使断声横跨解码块也只报一次。
#[derive(Default)]
struct Quiet {
    count: usize,
    energy: f64,
    active: usize,
}

impl Quiet {
    fn append(&mut self, sample: f32) {
        self.count += 1;
        self.energy += (sample as f64).powi(2);
        self.active += usize::from(sample.abs() > LOW * 3.);
    }

    fn finish(&mut self, end: usize, total: usize, problems: &mut Vec<Problem>) {
        let run = std::mem::take(self);
        // 参考片同处也安静时，不把剧情停顿、淡出或 AAC 片尾填充分成断音。
        let length = if end == total || end == run.count {
            12
        } else {
            6
        };
        if run.count >= length * RATE
            && run.energy > ACTIVE_POWER * run.count as f64
            && run.active * 2 >= run.count
        {
            problems.push(Problem {
                start: ((end - run.count) / RATE) as u64,
                end: end.div_ceil(RATE) as u64,
                kind: "audio_gap",
            });
        }
    }
}

#[derive(Clone, Copy)]
struct Window {
    shot: usize,
    t: u64,
    speech: bool,
}

fn windows(shots: &[Shot], spans: &[Span]) -> Vec<Window> {
    let mut points = Vec::new();
    for (i, q) in shots.iter().enumerate() {
        let (a, b) = (q.start_ms, q.end_ms);
        let mut centers = Vec::new();
        let mut sample = |start: u64, end: u64, step: u64, min: u64| {
            if end <= start {
                return;
            }
            let len = end - start;
            let count = len.div_ceil(step).max(min);
            for k in 0..count {
                centers.push(start + (2 * k + 1) * len / (2 * count));
            }
        };
        sample(a, b, if q.retimed { 106 } else { 148 }, 3);
        for s in spans.iter().filter(|s| s.start_ms < b && s.end_ms > a) {
            sample(a.max(s.start_ms), b.min(s.end_ms), 84, 1);
        }
        centers.sort_unstable();
        centers.dedup_by(|x, y| x.abs_diff(*y) < 16);
        for t in centers {
            points.push(Window {
                shot: i,
                t,
                speech: protected(spans, t.saturating_sub(40), t + 40),
            });
        }
    }
    points
}

// 短对白即便保留了周围音乐也可能被截断。检查局部有效波形，不能只信 120ms 大窗的主峰。
fn near_similarity(src: &[Frame], dst: &[Frame], center: usize, side: usize, delay: f64) -> f64 {
    let lag = (delay * RATE as f64).round() as isize;
    let start = center
        .saturating_sub(32 * RATE)
        .max((2 - lag).max(0) as usize);
    let end = (center + 32 * RATE).min(src.len().saturating_sub((lag + 2).max(0) as usize));
    if end <= start {
        return 0.;
    }
    let mut cross = [0.; 5];
    let mut ss = 0.;
    let mut tt = [0.; 5];
    for i in start..end {
        let a = src[i][side] as f64;
        ss += a * a;
        let pos = (i as isize + lag - 2) as usize;
        for j in 0..5 {
            let b = dst[pos + j][side] as f64;
            cross[j] += a * b;
            tt[j] += b * b;
        }
    }
    if ss < ACTIVE_POWER * (end - start) as f64 {
        return 1.;
    }
    (0..5)
        .map(|j| cross[j] / (ss * tt[j]).sqrt().max(1e-12))
        .fold(-1., f64::max)
}

// 高频辅音在 2 kHz 粗搜索中可能被滤除。在原 16 kHz 上交错取样搜索局部峰，
// 仅在有唯一强峰且用完整窗口复验通过时采纳，弱信号不会被邻镜时移替代。
fn local_peak(src: &[Frame], dst: &[Frame], center: usize, side: usize) -> Option<f64> {
    const MAX: usize = 32 * RATE;
    let start = center.saturating_sub(40 * RATE).max(MAX);
    let end = (center + 40 * RATE).min(src.len().saturating_sub(MAX));
    if end <= start + 32 * RATE {
        return None;
    }
    let source: Vec<_> = (start..end).step_by(4).map(|i| src[i][side]).collect();
    let ss = source.iter().map(|s| s * s).sum::<f32>();
    if ss < source.len() as f32 * ACTIVE_POWER as f32 {
        return None;
    }
    let mut values = Vec::with_capacity(2 * MAX + 1);
    for lag in 0..=2 * MAX {
        let mut dot = 0.;
        let mut power = 0.;
        for (i, &x) in source.iter().enumerate() {
            let y = dst[start - MAX + i * 4 + lag][side];
            dot += x * y;
            power += y * y;
        }
        values.push(dot / (ss * power).sqrt().max(1e-12));
    }
    let (k, &best) = values
        .iter()
        .enumerate()
        .max_by(|a, b| a.1.total_cmp(b.1))?;
    let alt = values
        .iter()
        .enumerate()
        .filter(|(i, _)| i.abs_diff(k) > 12 * RATE)
        .map(|(_, v)| *v)
        .fold(-1., f32::max);
    let delay = (k as f64 - MAX as f64) / RATE as f64;
    (best > 0.81 && best - alt > 0.075 && near_similarity(src, dst, center, side, delay) > 0.78)
        .then_some(delay)
}

// 保调变速能改变波形相位。对弱匹配的非对白窗，用分层差分的六个频带检测能量
// 随时间的变化。只有独立的瞬态峰可提供时移，持续相同的底噪不能投票。
fn event_delay(src: &[Frame], dst: &[Frame], center: usize, side: usize) -> Option<f64> {
    const HOP: usize = 4 * RATE;
    const RADIUS: usize = 24;
    const HALF: usize = 35;
    let pad = (HALF + RADIUS) * HOP + 8 * RATE;
    if center < pad || center + pad > src.len() {
        return None;
    }
    let features = |samples: &[Frame]| {
        samples
            .windows(16 * RATE)
            .step_by(HOP)
            .map(|window| {
                let mut powers = [0f64; 6];
                for block in window.chunks_exact(32) {
                    let mut y: [f64; 32] = std::array::from_fn(|i| block[i][side] as f64);
                    for (level, p) in powers.iter_mut().take(5).enumerate() {
                        for i in 0..(16 >> level) {
                            let (a, b) = (y[i * 2], y[i * 2 + 1]);
                            *p += (a - b) * (a - b);
                            y[i] = (a + b) * 0.5;
                        }
                    }
                    powers[5] += y[0] * y[0];
                }
                powers.map(|p| (1. + p * 1000.).ln())
            })
            .collect::<Vec<_>>()
    };
    let x = features(&src[center - pad + RADIUS * HOP..center + pad - RADIUS * HOP]);
    let y = features(&dst[center - pad..center + pad]);
    let scores: Vec<_> = y
        .windows(x.len())
        .map(|row| {
            let (mut xx, mut yy, mut xy) = (0., 0., 0.);
            for i in 0..6 {
                let (mut sx, mut sy) = (0., 0.);
                for (u, v) in x.iter().zip(row) {
                    sx += u[i];
                    sy += v[i];
                    xx += u[i] * u[i];
                    yy += v[i] * v[i];
                    xy += u[i] * v[i];
                }
                let n = x.len() as f64;
                xx -= sx * sx / n;
                yy -= sy * sy / n;
                xy -= sx * sy / n;
            }
            if xx < 1. || yy < 1. {
                -1.
            } else {
                xy / (xx * yy).sqrt()
            }
        })
        .collect();
    let (idx, &peak) = scores
        .iter()
        .enumerate()
        .max_by(|a, b| a.1.total_cmp(b.1))?;
    let second = scores
        .iter()
        .enumerate()
        .filter(|(i, _)| i.abs_diff(idx) > 9)
        .map(|(_, v)| *v)
        .fold(-1., f64::max);
    (peak > 0.60 && peak - second > 0.065 && idx > 0 && idx + 1 < scores.len())
        .then_some((idx as f64 - RADIUS as f64) * 4.)
}

struct Evidence {
    at: u64,
    speech: bool,
    delay: Option<f64>,
    similar: bool,
    damaged: bool,
}

fn compare(
    src: &[Frame],
    dst: &[Frame],
    at: Window,
    first_ms: u64,
    previous: Option<&Evidence>,
) -> Option<Evidence> {
    let pos = (at.t - first_ms) as usize * RATE;
    let l = pos.saturating_sub(48 * RATE);
    let r = (pos + 48 * RATE).min(src.len());
    let powers = [power(&src[l..r], 0), power(&src[l..r], 1)];
    let side = usize::from(powers[1] > powers[0]);
    if powers[side] < ACTIVE_POWER {
        // 两版都安静时没有时间证据；参考无声而待检版本明显有声则不能直接放行。
        if power(&dst[l..r], 0).max(power(&dst[l..r], 1)) < 0.00025 {
            return None;
        }
        return Some(Evidence {
            at: at.t,
            speech: at.speech,
            delay: None,
            similar: false,
            damaged: true,
        });
    }
    let begin = pos.saturating_sub(215 * RATE);
    let end = (pos + 215 * RATE).min(src.len());
    let to_sound =
        |audio: &[Frame]| Sound::new(0., audio[begin..end].iter().map(|x| x[side]).collect());
    let mut delay = None;
    if end - begin >= 120 * RATE {
        let a = to_sound(src);
        let b = to_sound(dst);
        let lo = 60.;
        let hi = (end - begin) as f64 / RATE as f64 - lo;
        let t = ((pos - begin) as f64 / RATE as f64).clamp(lo, hi);
        delay = a.matched(&b, t).map(|h| h.delay);
        // 重复音节可能使中央窗口没有唯一相关峰。换用两侧独立窗口，必须彼此同意，
        // 中央短窗也确实在相同延迟处匹配，才补充证据。单侧匹配不能掩盖缺字。
        if delay.is_none() && t - 48. >= lo && t + 48. <= hi {
            if let (Some(l), Some(r)) = (a.matched(&b, t - 48.), a.matched(&b, t + 48.)) {
                let mean = (l.delay + r.delay) / 2.;
                if (l.delay - r.delay).abs() < 1.
                    && near_similarity(src, dst, pos, side, mean) > 0.83
                {
                    delay = Some(mean);
                }
            }
        }
    }
    if delay.is_none() {
        delay = local_peak(src, dst, pos, side);
    }
    let fallback = previous
        .filter(|p| at.t.abs_diff(p.at) < 600)
        .and_then(|p| p.delay)
        .unwrap_or_default();
    let mut similarity = near_similarity(src, dst, pos, side, delay.unwrap_or(fallback));
    if delay.is_none() && fallback != 0. {
        // 一个窗口不足以排除近似周期峰，不能凭上一点的推断记录命中。
        similarity = similarity.max(near_similarity(src, dst, pos, side, 0.));
    }
    let transient = if !at.speech && delay.is_none() && similarity < 0.48 {
        event_delay(src, dst, pos, side)
    } else {
        None
    };
    Some(Evidence {
        at: at.t,
        speech: at.speech,
        delay: delay.or(transient),
        similar: similarity >= 0.80,
        damaged: transient.is_none() && similarity < 0.48,
    })
}

fn diagnose(evidence: &[Evidence], shot: &mut Shot, base: f64, problems: &mut Vec<Problem>) {
    let mut delays: Vec<_> = evidence.iter().filter_map(|e| e.delay).collect();
    shot.audio_matches = delays.len();
    shot.audio_offset_ms = median(&mut delays).map(|m| {
        let t = ((base + m) * 1000.).round() / 1000.;
        if t == 0. {
            0.
        } else {
            t
        }
    });
    // 保调引擎若使整段动作声提前，逐个短窗补回会在相邻窗口间留下错位的碎片。
    // 只在该镜头本身变速，且多处信号共同证明同向偏移时，才按完整镜头修补。
    if shot.retimed && delays.len() >= 4 {
        let center = shot.audio_offset_ms.unwrap() - base;
        let consistent = delays.iter().filter(|&&v| (v - center).abs() < 12.).count();
        if center.abs() > 22. && consistent * 2 > delays.len() && delays.len() * 2 >= evidence.len()
        {
            problems.push(Problem {
                start: shot.start_ms,
                end: shot.end_ms,
                kind: "av_drift",
            });
            return;
        }
    }
    let edge = |a: u64, b: u64| (shot.start_ms.max(a), shot.end_ms.min(b));
    for (n, item) in evidence.iter().enumerate() {
        let neighbours = &evidence[n.saturating_sub(1)..(n + 2).min(evidence.len())];
        let same = neighbours
            .iter()
            .filter(|x| x.damaged && x.at.abs_diff(item.at) <= 170)
            .count();
        let supported = neighbours
            .iter()
            .filter_map(|x| x.delay)
            .any(|lag| lag.abs() < 1.);
        let shifted = item.delay.is_some_and(|lag| {
            lag.abs() > 22.
                && neighbours
                    .iter()
                    .filter_map(|v| v.delay)
                    .filter(|v| (*v - lag).abs() < 12.)
                    .count()
                    >= 2
        });
        let kind = if shifted {
            "av_drift"
        } else if item.damaged && ((item.speech && supported) || same >= 2) {
            if item.speech {
                "dialogue_damage"
            } else {
                "audio_mismatch"
            }
        } else {
            continue;
        };
        let (start, end) = edge(item.at.saturating_sub(84), item.at + 84);
        if end > start {
            problems.push(Problem { start, end, kind });
        }
    }
}

pub(super) fn detect_mono_phase_cancellation(
    samples: &[Frame],
    origin_ms: u64,
) -> Vec<(u64, u64, f64, f64)> {
    const BLOCK_MS: usize = 250;
    let block_len = BLOCK_MS * RATE;
    if block_len == 0 || samples.len() < block_len {
        return Vec::new();
    }
    let floor_lin = 10.0_f64.powf(-40.0 / 20.0);
    let mut out: Vec<(u64, u64, f64, f64)> = Vec::new();
    for (idx, block) in samples.chunks_exact(block_len).enumerate() {
        let mut l_pow = 0.0_f64;
        let mut r_pow = 0.0_f64;
        let mut lr_dot = 0.0_f64;
        let mut m_pow = 0.0_f64;
        for &[l, r] in block {
            let lf = l as f64;
            let rf = r as f64;
            let m = 0.5 * (lf + rf);
            l_pow += lf * lf;
            r_pow += rf * rf;
            lr_dot += lf * rf;
            m_pow += m * m;
        }
        let n = block.len() as f64;
        l_pow /= n;
        r_pow /= n;
        m_pow /= n;
        let stereo_rms = (0.5 * (l_pow + r_pow)).sqrt();
        if stereo_rms < floor_lin {
            continue;
        }
        let mono_rms = m_pow.sqrt();
        let drop_db = 20.0 * (stereo_rms / mono_rms.max(1e-12)).log10();
        let denom = (l_pow * r_pow).max(1e-24).sqrt();
        let corr = (lr_dot / n / denom).clamp(-1.0, 1.0);
        if (drop_db > 4.5 && corr < -0.35) || (drop_db > 6.0 && corr < -0.2) {
            let t0 = origin_ms.saturating_add((idx * BLOCK_MS) as u64);
            let t1 = t0.saturating_add(BLOCK_MS as u64);
            if let Some(last) = out.last_mut().filter(|last| t0 <= last.1) {
                last.1 = t1;
                last.2 = last.2.max(drop_db);
                last.3 = last.3.min(corr);
            } else {
                out.push((t0, t1, drop_db, corr));
            }
        }
    }
    out
}

pub(super) const QUIET_HF_HISS_THRESHOLD_DBFS: f64 = -64.0;

#[derive(Debug, Default)]
pub(super) struct AudioQcScan {
    pub mono_phase_warnings: Vec<String>,
    pub quiet_hf_hiss_p10_dbfs: Option<f64>,
    pub hf_hiss_warning: Option<String>,
}

/// 统计安静段（`-92 < full_db <= -24 dBFS`）经二阶级联 `4 kHz` 高通后的块级 HF RMS (dBFS)。
pub(super) fn collect_quiet_hf_block_dbs(
    samples: &[Frame],
    sample_rate_hz: usize,
    out: &mut Vec<f64>,
) {
    let block_len = sample_rate_hz / 4;
    if sample_rate_hz == 0 || block_len == 0 || samples.len() < block_len {
        return;
    }
    let dt = 1.0 / sample_rate_hz as f64;
    let rc = 1.0 / (2.0 * std::f64::consts::PI * 4000.0);
    let alpha = rc / (rc + dt);
    let mut hp1_px = [0.0_f64; 2];
    let mut hp1_py = [0.0_f64; 2];
    let mut hp2_px = [0.0_f64; 2];
    let mut hp2_py = [0.0_f64; 2];

    for block in samples.chunks_exact(block_len) {
        let mut full_pow = 0.0_f64;
        let mut hf_pow = 0.0_f64;
        for &[l, r] in block {
            let xs = [l as f64, r as f64];
            for ch in 0..2 {
                let x = xs[ch];
                full_pow += x * x;
                let y1 = alpha * (hp1_py[ch] + x - hp1_px[ch]);
                hp1_px[ch] = x;
                hp1_py[ch] = y1;
                let y2 = alpha * (hp2_py[ch] + y1 - hp2_px[ch]);
                hp2_px[ch] = y1;
                hp2_py[ch] = y2;
                hf_pow += y2 * y2;
            }
        }
        let denom = (block.len() * 2) as f64;
        let full_rms = (full_pow / denom).sqrt();
        let full_db = 20.0 * full_rms.max(1e-6).log10();
        if full_db > -92.0 && full_db <= -24.0 {
            let hf_rms = (hf_pow / denom).sqrt();
            let hf_db = 20.0 * hf_rms.max(1e-6).log10();
            out.push(hf_db);
        }
    }
}

fn percentile_10_dbfs(values: &mut [f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    values.sort_by(|a, b| a.total_cmp(b));
    let idx = ((values.len() - 1) as f64 * 0.10).floor() as usize;
    Some((values[idx] * 10.0).round() / 10.0)
}

#[cfg(test)]
pub(super) fn compute_quiet_hf_hiss_p10_dbfs(
    samples: &[Frame],
    sample_rate_hz: usize,
) -> Option<f64> {
    let mut blocks = Vec::new();
    collect_quiet_hf_block_dbs(samples, sample_rate_hz, &mut blocks);
    percentile_10_dbfs(&mut blocks)
}

pub(super) fn format_hf_hiss_warning(p10_dbfs: Option<f64>) -> Option<String> {
    let p10 = p10_dbfs?;
    (p10 > QUIET_HF_HISS_THRESHOLD_DBFS).then(|| {
        format!(
            "安静段高频底噪偏高：P10 高频本底 {p10:.1} dBFS（阈值 ≤ {QUIET_HF_HISS_THRESHOLD_DBFS:.1} dBFS，建议开启「AI 音质精修」）"
        )
    })
}

pub(super) fn scan_file_audio_qc(tools: &FfmpegTools, video: &Path) -> AudioQcScan {
    let Ok(track) = Track::open(tools, video, 0.0) else {
        return AudioQcScan::default();
    };
    if track.channels == 0 {
        return AudioQcScan::default();
    }
    let probe_end = super::ffmpeg::probe_media(tools, video)
        .map(|a| a.duration_ms.min(600_000))
        .unwrap_or(0);
    if probe_end < 250 {
        return AudioQcScan::default();
    }
    let mut warnings = Vec::new();
    let mut quiet_hf_blocks = Vec::new();
    let mut pos = 0_u64;
    while pos < probe_end {
        let stop = (pos + CHUNK_MS).min(probe_end);
        let Ok(frames) = track.decode(tools, pos, stop) else {
            break;
        };
        collect_quiet_hf_block_dbs(&frames, RATE * 1000, &mut quiet_hf_blocks);
        if track.channels >= 2 && warnings.len() < 12 {
            for (s, e, drop_db, corr) in detect_mono_phase_cancellation(&frames, pos) {
                warnings.push(format!(
                    "声道反相告警：{s}–{e}ms 单声道折叠衰减 {drop_db:.1} dB（相关系数 {corr:.2}）"
                ));
                if warnings.len() >= 12 {
                    break;
                }
            }
        }
        pos = stop;
    }
    let quiet_hf_hiss_p10_dbfs = percentile_10_dbfs(&mut quiet_hf_blocks);
    let hf_hiss_warning = format_hf_hiss_warning(quiet_hf_hiss_p10_dbfs);
    AudioQcScan {
        mono_phase_warnings: warnings,
        quiet_hf_hiss_p10_dbfs,
        hf_hiss_warning,
    }
}

#[allow(dead_code)]
pub(super) fn scan_file_mono_phase(tools: &FfmpegTools, video: &Path) -> Vec<String> {
    scan_file_audio_qc(tools, video).mono_phase_warnings
}

/// 纯数学检测：在静止画面与非对白窗内捕捉 80–450 Hz 规律瞬态脚步节奏（约 1.2–3.5 Hz）。
#[allow(dead_code)]
pub fn detect_rhythmic_footstep_impulses(
    pcm_mono: &[f32],
    sample_rate: usize,
    motion_bins: &[(u64, u64, f32)],
    speech_windows: &[Span],
) -> Vec<Issue> {
    if sample_rate == 0 || pcm_mono.len() < sample_rate {
        return Vec::new();
    }
    let dt = 1.0 / sample_rate as f32;
    // 一阶高通 (80 Hz) + 一阶低通 (450 Hz) 串联带通，纯 Rust 零额外依赖
    let rc_hp = 1.0 / (2.0 * std::f32::consts::PI * 80.0);
    let alpha_hp = rc_hp / (rc_hp + dt);
    let rc_lp = 1.0 / (2.0 * std::f32::consts::PI * 450.0);
    let alpha_lp = dt / (rc_lp + dt);
    let mut hp_prev_x = 0.0f32;
    let mut hp_prev_y = 0.0f32;
    let mut lp_prev_y = 0.0f32;
    let mut band = Vec::with_capacity(pcm_mono.len());
    for &raw in pcm_mono {
        let x = if raw.is_finite() { raw } else { 0.0 };
        let hp = alpha_hp * (hp_prev_y + x - hp_prev_x);
        hp_prev_x = x;
        hp_prev_y = hp;
        let lp = lp_prev_y + alpha_lp * (hp - lp_prev_y);
        lp_prev_y = lp;
        band.push(lp);
    }

    let hop = ((sample_rate as f64) * 0.02).round().max(1.0) as usize;
    let n_bins = band.len() / hop;
    if n_bins < 30 {
        return Vec::new();
    }
    let env: Vec<f64> = band
        .chunks_exact(hop)
        .map(|chunk| {
            let energy: f64 = chunk.iter().map(|&v| (v as f64) * (v as f64)).sum();
            (energy / chunk.len() as f64 + 1e-12).sqrt()
        })
        .collect();

    let abs_floor = 10.0_f64.powf(-34.0 / 20.0);
    let med_all = median(&mut env.clone()).unwrap_or(0.0);
    let half_win = 25usize;
    let min_spacing_bins = 12usize; // 240 ms
    let mut peaks: Vec<usize> = Vec::new();
    for i in 1..(n_bins - 1) {
        let val = env[i];
        if val < abs_floor || val < env[i - 1] || val < env[i + 1] {
            continue;
        }
        let lo = i.saturating_sub(half_win);
        let hi = (i + half_win + 1).min(n_bins);
        let mut local = env[lo..hi].to_vec();
        let local_med = median(&mut local).unwrap_or(0.0);
        if val < (local_med * 2.6).max(med_all * 2.6).max(abs_floor) {
            continue;
        }
        if let Some(&last) = peaks.last() {
            if i - last < min_spacing_bins {
                if val > env[last] {
                    *peaks.last_mut().unwrap() = i;
                }
                continue;
            }
        }
        peaks.push(i);
    }
    if peaks.len() < 3 {
        return Vec::new();
    }

    let mut groups: Vec<Vec<usize>> = Vec::new();
    let mut cur = vec![peaks[0]];
    for &p in &peaks[1..] {
        let gap_ms = (p - *cur.last().unwrap()) * 20;
        if (280..=850).contains(&gap_ms) {
            cur.push(p);
        } else {
            if cur.len() >= 3 {
                groups.push(cur);
            }
            cur = vec![p];
        }
    }
    if cur.len() >= 3 {
        groups.push(cur);
    }

    let mut issues = Vec::new();
    for grp in groups {
        let s_ms = grp[0] as u64 * 20;
        let e_ms = grp[grp.len() - 1] as u64 * 20 + 20;
        let span_ms = e_ms.saturating_sub(s_ms);
        if span_ms < 1200 {
            continue;
        }
        let intervals: Vec<f64> = grp.windows(2).map(|w| (w[1] - w[0]) as f64 * 20.0).collect();
        let mean_iv = intervals.iter().sum::<f64>() / intervals.len() as f64;
        if mean_iv <= 0.0 {
            continue;
        }
        let var = intervals
            .iter()
            .map(|&v| (v - mean_iv) * (v - mean_iv))
            .sum::<f64>()
            / intervals.len() as f64;
        if var.sqrt() / mean_iv > 0.35 {
            continue;
        }
        let speech_ov: u64 = speech_windows
            .iter()
            .map(|sp| e_ms.min(sp.end_ms).saturating_sub(s_ms.max(sp.start_ms)))
            .sum();
        if speech_ov * 2 >= span_ms {
            continue;
        }
        let mut vis_sum = 0.0f32;
        let mut vis_cnt = 0usize;
        for &(a, b, m) in motion_bins {
            if a < e_ms && b > s_ms {
                vis_sum += m;
                vis_cnt += 1;
            }
        }
        if vis_cnt == 0 {
            continue;
        }
        let vis_mean = vis_sum / vis_cnt as f32;
        if vis_mean >= 2.2 {
            continue;
        }
        let cadence_hz = 1000.0 / mean_iv;
        issues.push(Issue::new(
            "static_footstep_mismatch",
            s_ms,
            e_ms,
            format!(
                "静止画面（帧差 {vis_mean:.1}）内检测到规律脚步瞬态 {} 次（{cadence_hz:.1} Hz），建议核查声画错配",
                grp.len()
            ),
            false,
        ));
    }
    issues
}

/// 从视频文件解码 16 kHz 单声道音频与 5 fps 灰度帧差，检测静止镜头脚步错配。
#[allow(dead_code)]
pub fn scan_static_footstep_mismatches(
    tools: &FfmpegTools,
    video: &Path,
    speech_windows: &[Span],
) -> Result<Vec<Issue>, EditorError> {
    const W: usize = 64;
    const H: usize = 36;
    const FPS: f64 = 5.0;
    const SR: usize = 16_000;
    let a_out = make_command(&tools.ffmpeg_bin)
        .args([
            "-nostdin", "-v", "error", "-protocol_whitelist", "file,pipe", "-i",
        ])
        .arg(video)
        .args([
            "-map", "0:a:0", "-vn", "-sn", "-dn",
            "-ac", "1", "-ar", &SR.to_string(), "-f", "f32le", "-",
        ])
        .output()
        .map_err(|_| invalid("无法读取音轨做脚步错配检测"))?;
    let v_out = make_command(&tools.ffmpeg_bin)
        .args([
            "-nostdin", "-v", "error", "-protocol_whitelist", "file,pipe", "-i",
        ])
        .arg(video)
        .args([
            "-map", "0:v:0", "-an", "-sn", "-dn",
            "-vf", &format!("fps={FPS:.1},scale={W}:{H}:flags=area"),
            "-frames:v", "300", "-pix_fmt", "gray", "-f", "rawvideo", "-",
        ])
        .output()
        .map_err(|_| invalid("无法读取画面做脚步错配检测"))?;
    let frame_bytes = W * H;
    if !a_out.status.success() || !v_out.status.success() || v_out.stdout.len() < frame_bytes * 3 {
        return Ok(Vec::new());
    }
    let pcm: Vec<f32> = a_out
        .stdout
        .chunks_exact(4)
        .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect();
    let n_frames = v_out.stdout.len() / frame_bytes;
    let step_ms = 1000.0 / FPS;
    let mut motion_bins = Vec::with_capacity(n_frames.saturating_sub(1));
    for i in 1..n_frames {
        let prev = &v_out.stdout[(i - 1) * frame_bytes..i * frame_bytes];
        let curr = &v_out.stdout[i * frame_bytes..(i + 1) * frame_bytes];
        let mean_diff = prev
            .iter()
            .zip(curr.iter())
            .map(|(&p, &c)| (c as f32 - p as f32).abs())
            .sum::<f32>()
            / frame_bytes as f32;
        motion_bins.push((
            ((i - 1) as f64 * step_ms).round() as u64,
            (i as f64 * step_ms).round() as u64,
            mean_diff,
        ));
    }
    Ok(detect_rhythmic_footstep_impulses(&pcm, SR, &motion_bins, speech_windows))
}

fn combine(mut problems: Vec<Problem>, spans: &[Span], limit: u64, scan: &mut AudioScan) {
    problems.sort_unstable_by_key(|p| (p.kind, p.start));
    let mut joined: Vec<Problem> = Vec::new();
    for p in problems {
        if let Some(last) = joined
            .last_mut()
            .filter(|last| last.kind == p.kind && p.start <= last.end + 2)
        {
            last.end = last.end.max(p.end);
        } else {
            joined.push(p);
        }
    }
    joined.sort_unstable_by_key(|p| p.start);
    for p in joined {
        let speech = protected(spans, p.start, p.end);
        let detail = match p.kind {
            "audio_gap" => format!(
                "{}有约 {} 毫秒断音，同处参考音轨仍有声音",
                if speech { "对白区间" } else { "原声" },
                p.end - p.start
            ),
            "dialogue_damage" => "对白区间的局部波形不符，可能存在替换、变速或截断".into(),
            "av_drift" => "去除全片偏移后，局部原声与参考时间仍有偏差".into(),
            "mono_phase_cancellation" => "折叠为单声道时出现明显反相抵消，请核查提示音或配乐相位".into(),
            _ => "该段声音与参考片不一致".into(),
        };
        let is_phase = p.kind == "mono_phase_cancellation";
        scan.issues.push(Issue::new(
            p.kind,
            p.start,
            p.end,
            detail,
            scan.compatible && !is_phase,
        ));
        if !scan.compatible || is_phase {
            continue;
        }
        let (a, b) = (p.start.saturating_sub(24), (p.end + 24).min(limit));
        if let Some(prev) = scan.patches.last_mut().filter(|r| r.end_ms >= a) {
            prev.end_ms = prev.end_ms.max(b);
        } else {
            scan.patches.push(AudioPatch {
                start_ms: a,
                end_ms: b,
            });
        }
    }
}

pub(super) fn inspect(
    tools: &FfmpegTools,
    reference: &Path,
    video: &Path,
    shots: &mut [Shot],
    dialogue: &[Span],
    offset_ms: f64,
) -> Result<AudioScan, EditorError> {
    let total = shots.last().map_or(0, |s| s.end_ms);
    if total == 0
        || total > 86_400_000
        || shots
            .iter()
            .any(|q| q.start_ms >= q.end_ms || q.end_ms > total)
        || shots.windows(2).any(|w| w[0].end_ms > w[1].start_ms)
        || !offset_ms.is_finite()
        || offset_ms.abs() > total as f64
    {
        return Err(invalid("逐镜音轨检测的时间范围无效"));
    }
    let reference = Track::open(tools, reference, 0.)?;
    let candidate = Track::open(tools, video, offset_ms)?;
    let mut scan = AudioScan::default();
    if reference.channels == 0 || candidate.channels == 0 {
        scan.issues.push(Issue::new(
            "weak_audio",
            0,
            total,
            "至少一个版本没有音轨，无法核对原声",
            false,
        ));
        return Ok(scan);
    }
    let grid = windows(shots, dialogue);
    let mut evidence: Vec<Vec<Evidence>> = (0..shots.len()).map(|_| vec![]).collect();
    let mut gaps = [Quiet::default(), Quiet::default()];
    let mut problems = Vec::new();
    let mut cursor = 0;
    let mut first = 0;
    while first < total {
        let stop = (first + CHUNK_MS).min(total);
        let left = first.saturating_sub(CONTEXT_MS);
        let right = (stop + CONTEXT_MS).min(total);
        let a = reference.decode(tools, left, right)?;
        let b = candidate.decode(tools, left, right)?;
        let head_idx = (first - left) as usize * RATE;
        let tail_idx = (stop - left) as usize * RATE;
        if candidate.channels >= 2 {
            for (s, e, _, _) in detect_mono_phase_cancellation(&b[head_idx..tail_idx], first) {
                problems.push(Problem {
                    start: s,
                    end: e,
                    kind: "mono_phase_cancellation",
                });
            }
        }
        for i in head_idx..tail_idx {
            for (ch, gap) in gaps.iter_mut().enumerate() {
                if b[i][ch].abs() < LOW {
                    gap.append(a[i][ch]);
                } else if gap.count != 0 {
                    gap.finish(
                        i + left as usize * RATE,
                        total as usize * RATE,
                        &mut problems,
                    );
                }
            }
        }
        while cursor < grid.len() && grid[cursor].t < stop {
            let point = grid[cursor];
            let previous = evidence[point.shot]
                .iter()
                .rev()
                .take(12)
                .find(|v| v.delay.is_some());
            if let Some(v) = compare(&a, &b, point, left, previous) {
                scan.windows += 1;
                scan.protected_windows += usize::from(v.speech);
                scan.matched_windows += usize::from(v.delay.is_some());
                scan.matched_protected += usize::from(v.delay.is_some() && v.speech);
                evidence[point.shot].push(v);
            }
            cursor += 1;
        }
        first = stop;
    }
    for gap in &mut gaps {
        gap.finish(total as usize * RATE, total as usize * RATE, &mut problems);
    }
    let mut supported = 0;
    for (shot, values) in shots.iter_mut().zip(evidence) {
        supported += values
            .iter()
            .filter(|v| v.similar || v.delay.is_some())
            .count();
        diagnose(
            &values,
            shot,
            candidate.applied_ms - reference.applied_ms,
            &mut problems,
        );
    }
    scan.compatible = scan.matched_windows >= 3 && supported * 2 >= scan.windows;
    if !scan.compatible {
        let (kind, detail) = if scan.windows < 3 || supported * 2 >= scan.windows {
            (
                "weak_audio",
                "两版有效声音证据不足，请换用原声清晰的同版成片",
            )
        } else {
            (
                "audio_mismatch",
                "成片与参考片的大部分音轨无法匹配，未尝试修补",
            )
        };
        scan.issues.push(Issue::new(kind, 0, total, detail, false));
    }
    combine(problems, dialogue, total, &mut scan);
    // 与局部替换器共用安全边界。大部分音轨都不同或持续变速时，不拼接整条参考声音。
    let changed: u64 = scan.patches.iter().map(|p| p.end_ms - p.start_ms).sum();
    if changed >= total.div_ceil(2) {
        scan.patches.clear();
        scan.compatible = false;
        for issue in &mut scan.issues {
            issue.repairable = false;
        }
        let drift = scan.issues.iter().any(|i| i.kind == "av_drift");
        scan.issues.insert(
            0,
            Issue::new(
                if drift { "av_drift" } else { "audio_mismatch" },
                0,
                total,
                "待修补区间已覆盖至少一半音轨，请先核对成片版本、剪点及速度",
                false,
            ),
        );
    }
    Ok(scan)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sequence(n: usize) -> Vec<Frame> {
        let mut x = 9031u32;
        (0..n)
            .map(|_| {
                x = x.wrapping_mul(1664525).wrapping_add(1013904223);
                let v = (x as f32 / u32::MAX as f32) - 0.5;
                [v, -v]
            })
            .collect()
    }

    fn shot() -> Shot {
        Shot {
            start_ms: 0,
            end_ms: 1000,
            ..Default::default()
        }
    }

    #[test]
    fn measures_both_directions_and_keeps_global_offset() {
        // 两个声道相位相反，直接合并为单声道会把证据全部抵消。
        let data = sequence(1200 * RATE);
        let src = &data[100 * RATE..1100 * RATE];
        for shift in [-65i32, 38, 0] {
            let start = (100 - shift) as usize * RATE;
            let dst = &data[start..start + src.len()];
            let points: Vec<_> = [245, 470, 700]
                .into_iter()
                .map(|t| {
                    compare(
                        src,
                        dst,
                        Window {
                            shot: 0,
                            t,
                            speech: true,
                        },
                        0,
                        None,
                    )
                    .unwrap()
                })
                .collect();
            let mut s = shot();
            let mut findings = Vec::new();
            diagnose(&points, &mut s, 72., &mut findings);
            assert_eq!(s.audio_matches, 3);
            assert!((s.audio_offset_ms.unwrap() - 72. - shift as f64).abs() < 0.04);
            assert_eq!(!findings.is_empty(), shift != 0);
            assert!(findings.iter().all(|p| p.kind == "av_drift"));
        }
    }

    #[test]
    fn dropout_crossing_chunk_or_stereo_boundary_is_reported_once() {
        let mut gaps = Vec::new();
        for width in [44, 42] {
            let mut q = Quiet::default();
            for _ in 0..width * RATE {
                q.append(-0.12)
            }
            q.finish(
                (CHUNK_MS as usize + 20) * RATE,
                2 * CHUNK_MS as usize * RATE,
                &mut gaps,
            );
        }
        let mut scan = AudioScan {
            compatible: true,
            ..Default::default()
        };
        combine(
            gaps,
            &[Span {
                start_ms: CHUNK_MS - 100,
                end_ms: CHUNK_MS,
            }],
            CHUNK_MS * 2,
            &mut scan,
        );
        assert_eq!(scan.issues.len(), 1);
        assert_eq!(scan.issues[0].kind, "audio_gap");
        assert!(scan.issues[0].detail.contains("对白"));
        assert_eq!(
            scan.patches,
            vec![AudioPatch {
                start_ms: CHUNK_MS - 48,
                end_ms: CHUNK_MS + 44
            }]
        );
    }

    #[test]
    fn common_silence_and_weak_noise_are_not_missing_speech() {
        let quiet = vec![[0.0002, 0.00008]; 480 * RATE];
        assert!(compare(
            &quiet,
            &quiet,
            Window {
                shot: 0,
                t: 220,
                speech: true
            },
            0,
            None
        )
        .is_none());
        let mut gaps = vec![];
        for (length, level) in [(200, 0.), (255, 0.0001), (4, 0.10)] {
            let mut q = Quiet::default();
            for _ in 0..length * RATE {
                q.append(level)
            }
            q.finish(390 * RATE, 480 * RATE, &mut gaps);
        }
        assert!(gaps.is_empty());
    }

    #[test]
    fn checks_both_ends_of_a_spanning_cue_without_duplicate_windows() {
        let mut a = shot();
        a.end_ms = 500;
        let mut b = shot();
        b.start_ms = 500;
        let d = Span {
            start_ms: 323,
            end_ms: 649,
        };
        let grid = windows(&[a, b], &[d, d]);
        for i in 0..=1 {
            assert!(grid.iter().filter(|w| w.shot == i && w.speech).count() >= 2);
        }
        assert!(grid.windows(2).all(|w| w[0].t < w[1].t));
    }

    #[test]
    fn detects_replaced_word_despite_intact_surrounding_sound() {
        let src = sequence(1000 * RATE);
        let mut dst = src.clone();
        dst[440 * RATE..560 * RATE].copy_from_slice(&src[10 * RATE..130 * RATE]);
        let evidence: Vec<_> = [325, 465, 530, 690]
            .into_iter()
            .map(|t| {
                compare(
                    &src,
                    &dst,
                    Window {
                        shot: 0,
                        t,
                        speech: true,
                    },
                    0,
                    None,
                )
                .unwrap()
            })
            .collect();
        let mut issues = vec![];
        diagnose(&evidence, &mut shot(), 0., &mut issues);
        assert!(issues
            .iter()
            .any(|p| p.kind == "dialogue_damage" && p.start <= 490 && p.end > 490));
        let mut scan = AudioScan::default();
        combine(issues, &[], 1000, &mut scan);
        assert!(scan.patches.is_empty());
        assert!(scan.issues.iter().all(|i| !i.repairable));
    }

    #[test]
    fn patch_boundaries_include_only_the_head_and_tail_when_separated() {
        let mut result = AudioScan {
            compatible: true,
            ..Default::default()
        };
        let issues = vec![
            Problem {
                start: 980,
                end: 1000,
                kind: "audio_gap",
            },
            Problem {
                start: 0,
                end: 45,
                kind: "audio_gap",
            },
        ];
        combine(issues, &[], 1000, &mut result);
        assert_eq!(
            result.patches,
            vec![
                AudioPatch {
                    start_ms: 0,
                    end_ms: 69
                },
                AudioPatch {
                    start_ms: 956,
                    end_ms: 1000
                }
            ]
        );
    }

    #[test]
    fn sustained_retiming_shift_is_repaired_without_gaps_between_short_windows() {
        let mut s = shot();
        s.retimed = true;
        let evidence: Vec<_> = [-16., -32., -34., -32., -33., -17.]
            .into_iter()
            .enumerate()
            .map(|(i, ms)| Evidence {
                at: 80 + i as u64 * 165,
                speech: false,
                delay: Some(ms),
                similar: true,
                damaged: false,
            })
            .collect();
        let mut issues = Vec::new();
        diagnose(&evidence, &mut s, 59., &mut issues);
        assert_eq!(issues.len(), 1);
        assert_eq!(
            (issues[0].start, issues[0].end, issues[0].kind),
            (0, 1000, "av_drift")
        );
    }

    #[test]
    fn mono_phase_detects_antiphase_but_ignores_normal_stereo() {
        let mut anti = Vec::with_capacity(500 * RATE);
        let mut mono_like = Vec::with_capacity(500 * RATE);
        for i in 0..(500 * RATE) {
            let v = (2.0 * std::f32::consts::PI * 440.0 * (i as f32 / (RATE * 1000) as f32)).sin()
                * 0.25;
            anti.push([v, -v]);
            mono_like.push([v, v]);
        }
        assert!(!detect_mono_phase_cancellation(&anti, 0).is_empty());
        assert!(detect_mono_phase_cancellation(&mono_like, 0).is_empty());
    }

    #[test]
    fn static_footstep_mismatch_flags_rhythmic_impulses_on_still_video() {
        let sr = 16_000usize;
        let dur_s = 3usize;
        let mut pcm = vec![0.0f32; sr * dur_s];
        for onset_ms in [300usize, 800, 1300, 1800, 2300] {
            let i0 = onset_ms * sr / 1000;
            let len = 60 * sr / 1000;
            for k in 0..len {
                let win = 0.5 - 0.5 * (2.0 * std::f32::consts::PI * k as f32 / (len - 1) as f32).cos();
                let t = k as f32 / sr as f32;
                pcm[i0 + k] += 0.4 * win * (2.0 * std::f32::consts::PI * 180.0 * t).sin();
            }
        }
        let still: Vec<(u64, u64, f32)> = (0..15).map(|i| (i * 200, (i + 1) * 200, 0.5)).collect();
        let hits = detect_rhythmic_footstep_impulses(&pcm, sr, &still, &[]);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].kind, "static_footstep_mismatch");
        assert!(!hits[0].repairable);

        let moving: Vec<(u64, u64, f32)> = (0..15).map(|i| (i * 200, (i + 1) * 200, 9.0)).collect();
        assert!(detect_rhythmic_footstep_impulses(&pcm, sr, &moving, &[]).is_empty());

        let tone: Vec<f32> = (0..(sr * dur_s))
            .map(|i| 0.25 * (2.0 * std::f32::consts::PI * 440.0 * i as f32 / sr as f32).sin())
            .collect();
        assert!(detect_rhythmic_footstep_impulses(&tone, sr, &still, &[]).is_empty());
    }

    #[test]
    fn quiet_hf_hiss_flags_hiss_and_ignores_low_hum_silence_or_loud() {
        let sr = 16_000usize;
        let len = sr; // 1.0s = 4 blocks of 250ms
        let amp_hiss = 10.0_f32.powf(-42.0 / 20.0) * std::f32::consts::SQRT_2;
        let hiss: Vec<Frame> = (0..len)
            .map(|i| {
                let s = amp_hiss * (2.0 * std::f32::consts::PI * 6000.0 * i as f32 / sr as f32).sin();
                [s, s]
            })
            .collect();
        let hiss_p10 = compute_quiet_hf_hiss_p10_dbfs(&hiss, sr).unwrap();
        assert!(hiss_p10 > -55.0, "expected hiss P10 > -55.0, got {hiss_p10}");
        assert!(format_hf_hiss_warning(Some(hiss_p10)).is_some());

        let amp_hum = 10.0_f32.powf(-42.0 / 20.0) * std::f32::consts::SQRT_2;
        let hum: Vec<Frame> = (0..len)
            .map(|i| {
                let s = amp_hum * (2.0 * std::f32::consts::PI * 250.0 * i as f32 / sr as f32).sin();
                [s, s]
            })
            .collect();
        let hum_p10 = compute_quiet_hf_hiss_p10_dbfs(&hum, sr).unwrap();
        assert!(hum_p10 <= -64.0, "expected hum P10 <= -64.0, got {hum_p10}");
        assert!(format_hf_hiss_warning(Some(hum_p10)).is_none());

        let silence = vec![[0.0_f32, 0.0_f32]; len];
        assert_eq!(compute_quiet_hf_hiss_p10_dbfs(&silence, sr), None);

        let amp_loud = 10.0_f32.powf(-10.0 / 20.0) * std::f32::consts::SQRT_2;
        let loud: Vec<Frame> = (0..len)
            .map(|i| {
                let s = amp_loud * (2.0 * std::f32::consts::PI * 6000.0 * i as f32 / sr as f32).sin();
                [s, s]
            })
            .collect();
        assert_eq!(compute_quiet_hf_hiss_p10_dbfs(&loud, sr), None);
    }
}
