//! 配乐成曲二次测速、加权切点微移、整拍周期立体声交叉淡化续接与参考音乐 BPM 提取。
//! 仅复用已有 `rhythm.rs` 脉搏检测与 `render::format_atempo_chain`，不引入任何频谱质心或外部 ML 依赖。
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::ffmpeg::{make_command, FfmpegTools};
use super::model::EditorError;
use super::render::format_atempo_chain;
use super::rhythm::{detect_pcm_onsets, fit_comb_tempo_candidates};

pub const ALIGN_SAMPLE_RATE: u32 = 48_000;
const MAX_TAIL_REST_MS: usize = 550;
const MIN_TEMPO_DEVIATION: f64 = 0.005;
const MAX_TEMPO_DEVIATION: f64 = 0.035;
const DEFAULT_MIN_TEMPO_CONFIDENCE: f64 = 0.55;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AlignHit {
    pub ms: i64,
    /// `"marker"` | `"turn"` | `"hard_cut"` | `"other"`
    pub kind: String,
    #[serde(default)]
    pub is_primary: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AlignReport {
    pub speed: f64,
    pub shift_ms: i64,
    pub detected_bpm: Option<f64>,
    pub confidence: f64,
    pub before_error_ms: Option<f64>,
    pub after_error_ms: Option<f64>,
    pub extended: bool,
    pub tail_rest_ms: u64,
    pub target_bpm: f64,
    pub tempo_adjusted: bool,
}

/// 5ms 级立体声能量起音检测，避免宽立体声音乐折叠单声道时发生反相抵消。
pub fn measure_stereo_attacks_ms(signal: &[[f32; 2]], sample_rate: u32) -> Vec<f64> {
    let hop = ((sample_rate as usize) / 200).max(1);
    let blocks = signal.len() / hop;
    if blocks < 12 {
        return Vec::new();
    }
    let mut energy = Vec::with_capacity(blocks);
    for b in 0..blocks {
        let slice = &signal[b * hop..(b + 1) * hop];
        let sum_sq: f64 = slice
            .iter()
            .map(|&[l, r]| (l as f64) * (l as f64) + (r as f64) * (r as f64))
            .sum();
        energy.push((sum_sq / ((hop * 2) as f64)).sqrt());
    }
    let mut env = vec![0.0_f64; blocks];
    for i in 0..blocks {
        let a = i.saturating_sub(1);
        let b = (i + 2).min(blocks);
        env[i] = energy[a..b].iter().sum::<f64>() / ((b - a) as f64);
    }
    let mut change = vec![0.0_f64; blocks];
    let mut max_change = 0.0_f64;
    for i in 0..blocks {
        let prev = env[i.saturating_sub(4)];
        let d = (env[i] - prev).max(0.0);
        change[i] = d;
        if d > max_change {
            max_change = d;
        }
    }
    let mut sorted_e = energy.clone();
    sorted_e.sort_by(|a, b| a.total_cmp(b));
    let p90 = sorted_e[(sorted_e.len() - 1) * 9 / 10];
    let gate = 0.0008_f64.max(p90 * 0.13).max(max_change * 0.18);

    let step_ms = (hop as f64) * 1000.0 / (sample_rate as f64);
    let mut picked: Vec<usize> = Vec::new();
    for i in 1..blocks.saturating_sub(1) {
        let v = change[i];
        if v > gate && v >= change[i - 1] && v > change[i + 1] {
            if let Some(&last) = picked.last() {
                if (i - last) as f64 * step_ms < 100.0 {
                    if v > change[last] {
                        if let Some(slot) = picked.last_mut() {
                            *slot = i;
                        }
                    }
                    continue;
                }
            }
            picked.push(i);
        }
    }
    picked
        .into_iter()
        .map(|i| ((i as f64 * step_ms) - step_ms).max(0.0))
        .collect()
}

/// 仅从接近目标脉搏的稳定重复间隔估计 BPM 与置信度；自由速度/稀疏抒情段返回 `None`。
pub fn estimate_pulse_bpm(attack_times_ms: &[f64], target_bpm: f64) -> Option<(f64, f64)> {
    if attack_times_ms.len() < 5 || !target_bpm.is_finite() || target_bpm <= 20.0 {
        return None;
    }
    let beat_ms = 60_000.0 / target_bpm;
    let mut periods = Vec::new();
    let mut total_gaps = 0usize;
    for w in attack_times_ms.windows(2) {
        let gap = w[1] - w[0];
        if gap <= 0.0 {
            continue;
        }
        total_gaps += 1;
        let cycles = ((gap / beat_ms) * 2.0).round() / 2.0;
        let clamped_cycles = cycles.clamp(0.5, 2.0);
        let period = gap / clamped_cycles;
        if (period - beat_ms).abs() < beat_ms * 0.065 {
            periods.push(period);
        }
    }
    let min_hits = 4usize.max((total_gaps as f64 * 0.55).ceil() as usize);
    if periods.len() < min_hits {
        return None;
    }
    periods.sort_by(|a, b| a.total_cmp(b));
    let med = periods[periods.len() / 2];
    let bpm = ((60_000.0 / med) * 100.0).round() / 100.0;
    let ratio_conf = (periods.len() as f64) / (total_gaps.max(1) as f64);
    let event_s: Vec<f64> = attack_times_ms.iter().map(|t| t / 1000.0).collect();
    let comb_conf = fit_comb_tempo_candidates(&event_s, (bpm - 2.0).max(40.0), bpm + 2.0, 1)
        .first()
        .map(|c| c.confidence)
        .unwrap_or(0.0);
    let confidence = (ratio_conf * 0.65 + comb_conf * 0.35).clamp(0.0, 1.0);
    Some((bpm, confidence))
}

/// 在 `±limit_ms`（默认不超过 140ms）内按 `marker > turn > hard_cut > other` 加权微移对齐。
pub fn fit_weighted_offset_ms(
    attack_times_ms: &[f64],
    hits: &[AlignHit],
    limit_ms: i64,
) -> (i64, Option<f64>, Option<f64>) {
    let lim = limit_ms.clamp(0, 140);
    if attack_times_ms.is_empty() || hits.is_empty() || lim < 5 {
        return (0, None, None);
    }
    let mut weights: Vec<f64> = hits
        .iter()
        .map(|h| {
            let base = match h.kind.as_str() {
                "marker" => 8.0,
                "turn" => 4.0,
                "hard_cut" => 2.0,
                _ => 1.0,
            };
            if h.is_primary {
                base * 2.0
            } else {
                base
            }
        })
        .collect();
    if !hits.iter().any(|h| h.is_primary) {
        if let Some((best_i, _)) = hits.iter().enumerate().max_by_key(|(_, h)| match h.kind.as_str() {
            "marker" => 4,
            "turn" => 3,
            "hard_cut" => 2,
            _ => 1,
        }) {
            weights[best_i] *= 2.0;
        }
    }
    let w_sum: f64 = weights.iter().sum();
    let eval_loss = |offset: i64| -> f64 {
        let mut total = 0.0_f64;
        for (h, &w) in hits.iter().zip(&weights) {
            let target = (h.ms - offset) as f64;
            let idx = attack_times_ms.partition_point(|&t| t < target);
            let mut best_d = 180.0_f64;
            if idx < attack_times_ms.len() {
                best_d = best_d.min((attack_times_ms[idx] - target).abs());
            }
            if idx > 0 {
                best_d = best_d.min((attack_times_ms[idx - 1] - target).abs());
            }
            total += best_d.min(180.0) * w;
        }
        total / w_sum.max(1.0)
    };

    let origin_loss = eval_loss(0);
    let mut best_off = 0i64;
    let mut best_loss = origin_loss;
    let mut best_score = origin_loss;
    let mut off = -lim;
    while off <= lim {
        let l = eval_loss(off);
        let score = l + (off.abs() as f64) * 0.09;
        if score < best_score {
            best_score = score;
            best_loss = l;
            best_off = off;
        }
        off += 5;
    }
    if origin_loss - best_loss < 7.0 {
        return (0, Some(origin_loss.round()), Some(origin_loss.round()));
    }
    (best_off, Some(origin_loss.round()), Some(best_loss.round()))
}

/// 保持画面时长固定：不足目标长度时按整拍周期立体声交叉淡化续接；仅差半拍内（<=550ms）自然淡出留白。
pub fn cut_to_length_stereo(
    signal: &[[f32; 2]],
    target_samples: usize,
    shift_samples: isize,
    bpm: f64,
    sample_rate: u32,
) -> Result<(Vec<[f32; 2]>, bool, u64), EditorError> {
    if target_samples == 0 || !bpm.is_finite() || bpm <= 20.0 || sample_rate == 0 {
        return Err(EditorError::invalid_input("无效的配乐对齐长度或 BPM"));
    }
    let mut result = vec![[0.0_f32; 2]; target_samples];
    let first = shift_samples.max(0) as usize;
    let src_skip = (-shift_samples).max(0) as usize;
    if src_skip >= signal.len() || first >= target_samples {
        return Err(EditorError::invalid_input("没有可回填的配乐采样，已保留原始音频"));
    }
    let avail = &signal[src_skip..];
    let copy_n = avail.len().min(target_samples - first);
    result[first..first + copy_n].copy_from_slice(&avail[..copy_n]);

    let mut cursor = first + copy_n;
    if cursor >= target_samples {
        return Ok((result, false, 0));
    }
    let beat = ((60.0 * sample_rate as f64) / bpm).round().max(1.0) as usize;
    let max_rest = ((sample_rate as usize) * MAX_TAIL_REST_MS) / 1000;
    let gap = target_samples - cursor;
    let fade = (sample_rate as usize / 20).min(copy_n / 6);
    if gap <= beat.min(max_rest) && copy_n > beat {
        let tail = fade.min((sample_rate as usize * 35) / 1000);
        if tail > 0 && cursor >= tail {
            for i in 0..tail {
                let g = 1.0 - (i as f32) / (tail as f32);
                result[cursor - tail + i][0] *= g;
                result[cursor - tail + i][1] *= g;
            }
        }
        let rest_ms = ((gap as f64) * 1000.0 / (sample_rate as f64)).round() as u64;
        return Ok((result, true, rest_ms));
    }

    let usable = copy_n.saturating_sub(fade);
    let whole_beats = (usable / beat) * beat;
    let period = if whole_beats >= beat { whole_beats } else { usable.max(1) };
    while cursor < target_samples {
        let size = period.min(target_samples - cursor);
        if fade > 0 && cursor >= period + fade {
            for i in 0..fade {
                let ramp = (i as f32) / (fade as f32);
                let src_idx = cursor - period - fade + i;
                let dst_idx = cursor - fade + i;
                result[dst_idx][0] = result[dst_idx][0] * (1.0 - ramp) + result[src_idx][0] * ramp;
                result[dst_idx][1] = result[dst_idx][1] * (1.0 - ramp) + result[src_idx][1] * ramp;
            }
        }
        let src_start = cursor.saturating_sub(period);
        for i in 0..size {
            if src_start + i < result.len() && cursor + i < result.len() {
                result[cursor + i] = result[src_start + i];
            }
        }
        cursor += size;
    }
    Ok((result, true, 0))
}

/// 实测成曲脉搏并在高节拍置信度门限下尝试 `0.5%–3.5%` 保音高 `atempo` 对齐。
pub fn align_music_take_pcm<F>(
    raw: &[[f32; 2]],
    target_samples: usize,
    target_bpm: f64,
    hits: &[AlignHit],
    free_time: bool,
    min_tempo_confidence: f64,
    sample_rate: u32,
    mut resample_at_speed: F,
) -> Result<(Vec<[f32; 2]>, AlignReport), EditorError>
where
    F: FnMut(f64) -> Option<Vec<[f32; 2]>>,
{
    if sample_rate == 0 {
        return Err(EditorError::invalid_input("音频采样率无效，无法对齐配乐"));
    }
    let peak = raw
        .iter()
        .flat_map(|&[l, r]| [l.abs(), r.abs()])
        .fold(0.0_f32, f32::max);
    if raw.len() < (target_samples / 2).min((sample_rate / 8) as usize) || peak < 0.0001 {
        return Err(EditorError::invalid_input("返回的配乐过短或静音，已保留原始音频"));
    }
    let limit_ms = (((target_samples as i64) * 1000) / ((sample_rate as i64) * 8)).min(140);
    let attacks = measure_stereo_attacks_ms(raw, sample_rate);
    let detected = estimate_pulse_bpm(&attacks, target_bpm);
    let (measured_bpm, confidence) = detected.map(|(b, c)| (Some(b), c)).unwrap_or((None, 0.0));
    let (mut shift_ms, before_err, mut after_err) = fit_weighted_offset_ms(&attacks, hits, limit_ms);

    let mut chosen = raw.to_vec();
    let mut chosen_speed = 1.0_f64;
    let mut tempo_adjusted = false;
    let conf_gate = min_tempo_confidence.max(DEFAULT_MIN_TEMPO_CONFIDENCE);
    if !free_time && confidence >= conf_gate {
        if let Some(mbpm) = measured_bpm {
            let dev = (target_bpm / mbpm - 1.0).abs();
            if (MIN_TEMPO_DEVIATION..=MAX_TEMPO_DEVIATION).contains(&dev) {
                let proposed = target_bpm / mbpm;
                if let Some(candidate) = resample_at_speed(proposed) {
                    if candidate.len() >= (target_samples / 2).min((sample_rate / 8) as usize) {
                        let cand_attacks = measure_stereo_attacks_ms(&candidate, sample_rate);
                        if let Some((corr_bpm, _)) = estimate_pulse_bpm(&cand_attacks, target_bpm) {
                            if (corr_bpm - target_bpm).abs() < (mbpm - target_bpm).abs() {
                                let (cand_shift, _, cand_err) =
                                    fit_weighted_offset_ms(&cand_attacks, hits, limit_ms);
                                let improved = match (after_err, cand_err) {
                                    (None, _) => true,
                                    (Some(old), Some(new)) => new <= old,
                                    _ => false,
                                };
                                if improved {
                                    chosen = candidate;
                                    shift_ms = cand_shift;
                                    after_err = cand_err;
                                    chosen_speed = proposed;
                                    tempo_adjusted = true;
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    let shift_samples = (shift_ms * (sample_rate as i64) / 1000) as isize;
    let (out, extended, tail_rest_ms) =
        cut_to_length_stereo(&chosen, target_samples, shift_samples, target_bpm, sample_rate)?;
    let report = AlignReport {
        speed: (chosen_speed * 100_000.0).round() / 100_000.0,
        shift_ms,
        detected_bpm: measured_bpm,
        confidence: (confidence * 1000.0).round() / 1000.0,
        before_error_ms: before_err,
        after_error_ms: after_err,
        extended,
        tail_rest_ms,
        target_bpm,
        tempo_adjusted,
    };
    Ok((out, report))
}

fn decode_stereo_f32(tools: &FfmpegTools, path: &Path, speed: f64) -> Option<Vec<[f32; 2]>> {
    let mut cmd = make_command(&tools.ffmpeg_bin);
    cmd.args(["-v", "error", "-i"]).arg(path).arg("-vn");
    if (speed - 1.0).abs() >= 1e-4 {
        let tempo = format_atempo_chain(speed);
        let chain = tempo.trim_start_matches(',');
        if !chain.is_empty() {
            cmd.args(["-af", chain]);
        }
    }
    cmd.args([
        "-ar",
        &ALIGN_SAMPLE_RATE.to_string(),
        "-ac",
        "2",
        "-f",
        "f32le",
        "-",
    ]);
    let out = cmd.output().ok()?;
    if !out.status.success() || out.stdout.len() < 8 {
        return None;
    }
    let frames = out.stdout.len() / 8;
    let mut pcm = Vec::with_capacity(frames);
    for chunk in out.stdout.chunks_exact(8) {
        let l = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        let r = f32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
        if !l.is_finite() || !r.is_finite() {
            return None;
        }
        pcm.push([l, r]);
    }
    Some(pcm)
}

fn write_stereo_wav(path: &Path, pcm: &[[f32; 2]], sample_rate: u32) -> Result<(), EditorError> {
    use std::io::Write;
    let data_bytes = (pcm.len() * 4) as u32;
    let mut buf = Vec::with_capacity(44 + data_bytes as usize);
    buf.extend_from_slice(b"RIFF");
    buf.extend_from_slice(&(36 + data_bytes).to_le_bytes());
    buf.extend_from_slice(b"WAVEfmt ");
    buf.extend_from_slice(&16u32.to_le_bytes());
    buf.extend_from_slice(&1u16.to_le_bytes());
    buf.extend_from_slice(&2u16.to_le_bytes());
    buf.extend_from_slice(&sample_rate.to_le_bytes());
    buf.extend_from_slice(&(sample_rate * 4).to_le_bytes());
    buf.extend_from_slice(&4u16.to_le_bytes());
    buf.extend_from_slice(&16u16.to_le_bytes());
    buf.extend_from_slice(b"data");
    buf.extend_from_slice(&data_bytes.to_le_bytes());
    for &[l, r] in pcm {
        let ls = (l.clamp(-1.0, 1.0) * 32767.0).round() as i16;
        let rs = (r.clamp(-1.0, 1.0) * 32767.0).round() as i16;
        buf.extend_from_slice(&ls.to_le_bytes());
        buf.extend_from_slice(&rs.to_le_bytes());
    }
    let mut fp = std::fs::File::create(path)
        .map_err(|e| EditorError::io_error(format!("写入对齐配乐失败: {e}")))?;
    fp.write_all(&buf)
        .map_err(|e| EditorError::io_error(format!("写入对齐配乐采样失败: {e}")))
}

/// 读取成曲文件并按目标时长与 BPM 完成保音高微速对齐、切点微移及整拍续接，输出 WAV。
pub fn align_music_file_to_wav(
    tools: &FfmpegTools,
    input_path: &Path,
    output_wav: &Path,
    target_duration_ms: u64,
    target_bpm: f64,
    hits: &[AlignHit],
    free_time: bool,
) -> Result<AlignReport, EditorError> {
    let raw = decode_stereo_f32(tools, input_path, 1.0)
        .ok_or_else(|| EditorError::io_error("无法解码待对齐配乐音频"))?;
    let target_samples = ((target_duration_ms as u128) * (ALIGN_SAMPLE_RATE as u128) / 1000) as usize;
    let (aligned, report) = align_music_take_pcm(
        &raw,
        target_samples,
        target_bpm,
        hits,
        free_time,
        DEFAULT_MIN_TEMPO_CONFIDENCE,
        ALIGN_SAMPLE_RATE,
        |speed| decode_stereo_f32(tools, input_path, speed),
    )?;
    write_stereo_wav(output_wav, &aligned, ALIGN_SAMPLE_RATE)?;
    Ok(report)
}

/// 仅提取参考音频前 90 秒的 BPM 数值线索（不提取频谱质心、不混入任何音频字节）。
pub fn extract_reference_music_bpm(tools: &FfmpegTools, ref_path: &Path) -> Option<f64> {
    let out = make_command(&tools.ffmpeg_bin)
        .args(["-v", "error", "-t", "90", "-i"])
        .arg(ref_path)
        .args(["-vn", "-ar", "16000", "-ac", "1", "-f", "s16le", "-"])
        .output()
        .ok()?;
    if !out.status.success() || out.stdout.len() < 16_000 * 2 {
        return None;
    }
    let samples: Vec<i16> = out
        .stdout
        .chunks_exact(2)
        .map(|c| i16::from_le_bytes([c[0], c[1]]))
        .collect();
    let onsets = detect_pcm_onsets(&samples, 16_000);
    fit_comb_tempo_candidates(&onsets, 65.0, 175.0, 1)
        .first()
        .filter(|c| c.confidence >= 0.35)
        .map(|c| (c.bpm * 100.0).round() / 100.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_click_track(bpm: f64, duration_s: f64, sr: u32) -> Vec<[f32; 2]> {
        let total = (duration_s * sr as f64) as usize;
        let mut out = vec![[0.0_f32; 2]; total];
        let step = ((60.0 / bpm) * sr as f64) as usize;
        let mut pos = 0usize;
        while pos < total {
            let hit_len = ((sr as usize) / 25).min(total - pos);
            for i in 0..hit_len {
                let env = (1.0 - i as f32 / hit_len as f32).powi(2);
                let s = (i as f32 * 0.25).sin() * env * 0.8;
                out[pos + i] = [s, s];
            }
            pos += step;
        }
        out
    }

    #[test]
    fn stereo_attacks_and_pulse_bpm_detect_steady_pulse_and_skip_free_time() {
        let track = make_click_track(120.0, 8.0, ALIGN_SAMPLE_RATE);
        let attacks = measure_stereo_attacks_ms(&track, ALIGN_SAMPLE_RATE);
        let (bpm, conf) = estimate_pulse_bpm(&attacks, 120.0).expect("steady click track should resolve BPM");
        assert!((bpm - 120.0).abs() <= 1.5, "bpm={bpm}");
        assert!(conf >= 0.55, "conf={conf}");

        let sparse = vec![100.0, 950.0, 2100.0, 3900.0, 5200.0];
        assert!(estimate_pulse_bpm(&sparse, 120.0).is_none());
    }

    #[test]
    fn weighted_offset_prioritizes_marker_over_hard_cut() {
        let attacks = vec![1000.0, 1500.0, 2000.0, 2500.0];
        let hits = vec![
            AlignHit { ms: 1080, kind: "marker".into(), is_primary: true },
            AlignHit { ms: 1470, kind: "hard_cut".into(), is_primary: false },
        ];
        let (shift, before, after) = fit_weighted_offset_ms(&attacks, &hits, 140);
        assert!(shift > 0 && shift <= 100, "shift={shift} before={before:?} after={after:?}");
    }

    #[test]
    fn cut_to_length_rests_short_tail_and_loops_whole_beats() {
        let beat_src = make_click_track(120.0, 4.0, ALIGN_SAMPLE_RATE);
        let target_short_tail = (4.35 * ALIGN_SAMPLE_RATE as f64) as usize;
        let (rested, extended, tail_rest_ms) =
            cut_to_length_stereo(&beat_src, target_short_tail, 0, 120.0, ALIGN_SAMPLE_RATE).unwrap();
        assert!(extended);
        assert!((340..=360).contains(&tail_rest_ms), "tail_rest_ms={tail_rest_ms}");
        assert_eq!(rested.len(), target_short_tail);
        assert_eq!(rested[target_short_tail - 1], [0.0, 0.0]);

        let target_long = (6.0 * ALIGN_SAMPLE_RATE as f64) as usize;
        let (looped, ext2, rest2) =
            cut_to_length_stereo(&beat_src, target_long, 0, 120.0, ALIGN_SAMPLE_RATE).unwrap();
        assert!(ext2 && rest2 == 0);
        assert_eq!(looped.len(), target_long);
        let tail_energy: f32 = looped[target_long - 24000..].iter().map(|[l, r]| l.abs() + r.abs()).sum();
        assert!(tail_energy > 1.0);
    }

    #[test]
    fn align_music_take_converges_small_bpm_error_and_skips_free_time() {
        let slightly_slow = make_click_track(117.6, 8.0, ALIGN_SAMPLE_RATE);
        let target_samples = 8 * ALIGN_SAMPLE_RATE as usize;
        let hits = vec![AlignHit { ms: 2000, kind: "marker".into(), is_primary: true }];

        let (_, free_report) = align_music_take_pcm(
            &slightly_slow,
            target_samples,
            120.0,
            &hits,
            true,
            0.55,
            ALIGN_SAMPLE_RATE,
            |_| panic!("free_time must skip tempo resampling"),
        )
        .unwrap();
        assert!(!free_report.tempo_adjusted);
        assert_eq!(free_report.speed, 1.0);

        let (_, adj_report) = align_music_take_pcm(
            &slightly_slow,
            target_samples,
            120.0,
            &hits,
            false,
            0.55,
            ALIGN_SAMPLE_RATE,
            |speed| {
                let adj_bpm = 117.6 * speed;
                Some(make_click_track(adj_bpm, 8.0 / speed, ALIGN_SAMPLE_RATE))
            },
        )
        .unwrap();
        assert!(adj_report.tempo_adjusted, "report={adj_report:?}");
        assert!((adj_report.speed - (120.0 / 117.6)).abs() < 0.015);
    }
}
