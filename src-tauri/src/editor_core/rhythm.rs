use std::collections::HashSet;
use std::f64::consts::TAU;
use std::path::Path;

use serde_json::{json, Value};

use super::automix::{decode_clip_pcm_16k, dialogue_focus_spans};
use super::draft::{apply_direct_ops, propose_draft};
use super::ffmpeg::FfmpegTools;
use super::model::{
    now_iso, EditOp, EditorError, ProjectFile, RhythmSummary, TempoCandidate, MAX_TRACK_CLIPS,
};

fn median_and_mad(values: &[f64]) -> (f64, f64) {
    if values.is_empty() {
        return (0.0, 0.0);
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let n = sorted.len();
    let med = if n % 2 == 1 {
        sorted[n / 2]
    } else {
        0.5 * (sorted[n / 2 - 1] + sorted[n / 2])
    };
    let mut devs: Vec<f64> = sorted.iter().map(|&v| (v - med).abs()).collect();
    devs.sort_by(|a, b| a.total_cmp(b));
    let mad = if n % 2 == 1 {
        devs[n / 2]
    } else {
        0.5 * (devs[n / 2 - 1] + devs[n / 2])
    };
    (med, mad)
}

/// 2-band spectral flux PCM onset detector (bass kick + high percussion transient), zero FFT crates.
pub fn detect_pcm_onsets(samples: &[i16], sample_rate: u32) -> Vec<f64> {
    if sample_rate == 0 || samples.len() < (sample_rate as usize / 10) {
        return Vec::new();
    }
    let hop = ((sample_rate as usize) * 20 / 1000).max(1);
    let win = (hop * 2).max(2);
    if samples.len() < win + hop {
        return Vec::new();
    }

    // 1-pole IIR split (~400Hz @ 16kHz).
    let alpha = 0.15_f64;
    let mut lp = 0.0_f64;
    let mut lp_sq = Vec::with_capacity(samples.len());
    let mut hp_sq = Vec::with_capacity(samples.len());
    for &s in samples {
        let x = s as f64 / 32768.0;
        lp += alpha * (x - lp);
        let hp = x - lp;
        lp_sq.push(lp * lp);
        hp_sq.push(hp * hp);
    }

    let n_frames = (samples.len() - win) / hop + 1;
    let mut low_e = Vec::with_capacity(n_frames);
    let mut high_e = Vec::with_capacity(n_frames);
    for i in 0..n_frames {
        let a = i * hop;
        let b = a + win;
        let l_sum: f64 = lp_sq[a..b].iter().sum();
        let h_sum: f64 = hp_sq[a..b].iter().sum();
        low_e.push(l_sum / (win as f64));
        high_e.push(h_sum / (win as f64));
    }

    let mut flux = vec![0.0_f64; n_frames];
    let mut positive = Vec::new();
    for i in 1..n_frames {
        let dl = (low_e[i] - low_e[i - 1]).max(0.0);
        let dh = (high_e[i] - high_e[i - 1]).max(0.0);
        let val = dl * 1.4 + dh;
        flux[i] = val;
        if val > 0.0 {
            positive.push(val);
        }
    }
    if positive.is_empty() {
        return Vec::new();
    }

    positive.sort_by(|a, b| a.total_cmp(b));
    let pos_p90 = positive[(positive.len() - 1) * 9 / 10];
    let (med, mad) = median_and_mad(&flux[1..]);
    let thr = (med + 3.0 * mad).max(pos_p90 * 0.25).max(1e-4);
    let min_gap_hops = (220 / 20).max(1);
    let mut last_peak: Option<usize> = None;
    let mut onsets = Vec::new();

    for i in 1..n_frames.saturating_sub(1) {
        let v = flux[i];
        if v >= thr
            && v >= flux[i - 1]
            && v >= flux[i + 1]
            && last_peak.is_none_or(|p| i - p >= min_gap_hops)
        {
            let center_sample = i * hop + win / 2;
            let t_s = center_sample as f64 / (sample_rate as f64);
            onsets.push((t_s * 1000.0).round() / 1000.0);
            last_peak = Some(i);
        }
    }
    onsets
}

/// 0.01 BPM circular-mean comb-filter tempo estimator adapted from ReelCue `fit_comb_tempo_candidates`.
pub fn fit_comb_tempo_candidates(
    event_times_s: &[f64],
    bpm_lo: f64,
    bpm_hi: f64,
    top_k: usize,
) -> Vec<TempoCandidate> {
    if event_times_s.len() < 3 || top_k == 0 {
        return Vec::new();
    }
    let lo = bpm_lo.clamp(40.0, 220.0);
    let hi = bpm_hi.clamp(lo + 1.0, 240.0);

    // Coarse 0.25 BPM sweep.
    let mut coarse: Vec<(f64, f64)> = Vec::new();
    let n_coarse = (((hi - lo) / 0.25).round() as usize) + 1;
    let inv_n = 1.0 / (event_times_s.len() as f64);
    for idx in 0..=n_coarse {
        let bpm = lo + (idx as f64) * 0.25;
        if bpm > hi + 1e-6 {
            break;
        }
        let beat = 60.0 / bpm;
        let (mut sum_c, mut sum_s) = (0.0_f64, 0.0_f64);
        for &t in event_times_s {
            let ang = TAU * (t / beat);
            sum_c += ang.cos();
            sum_s += ang.sin();
        }
        let r = (sum_c * inv_n).hypot(sum_s * inv_n);
        coarse.push((r, bpm));
    }
    coarse.sort_by(|a, b| {
        b.0.total_cmp(&a.0)
            .then_with(|| a.1.total_cmp(&b.1))
    });

    // Refine distinct peaks (>= 4.0 BPM apart) on a 0.01 BPM fine grid.
    let mut picked: Vec<TempoCandidate> = Vec::with_capacity(top_k);
    for (_, b0) in coarse {
        if picked.iter().any(|p| (b0 - p.bpm).abs() < 4.0) {
            continue;
        }
        let fine_lo = lo.max(b0 - 0.35);
        let fine_hi = hi.min(b0 + 0.35);
        let n_fine = (((fine_hi - fine_lo) / 0.01).round() as usize) + 1;
        let mut best: Option<TempoCandidate> = None;

        for f_idx in 0..=n_fine {
            let bpm = fine_lo + (f_idx as f64) * 0.01;
            if bpm > fine_hi + 1e-6 {
                break;
            }
            let beat = 60.0 / bpm;
            let (mut sum_c, mut sum_s) = (0.0_f64, 0.0_f64);
            for &t in event_times_s {
                let ang = TAU * (t / beat);
                sum_c += ang.cos();
                sum_s += ang.sin();
            }
            let phi = (sum_s * inv_n).atan2(sum_c * inv_n);
            let mut t0 = (phi / TAU) * beat;
            if t0 < 0.0 {
                t0 += beat;
            }
            let mean_err_s: f64 = event_times_s
                .iter()
                .map(|&t| {
                    let wrapped = ((t - t0 + 0.5 * beat).rem_euclid(beat)) - 0.5 * beat;
                    wrapped.abs()
                })
                .sum::<f64>()
                * inv_n;
            let mean_error_ms = (mean_err_s * 1000.0 * 100.0).round() / 100.0;
            let confidence =
                (1.0 - (mean_error_ms / (beat * 500.0)).min(1.0)).clamp(0.0, 1.0);

            if best
                .as_ref()
                .is_none_or(|cur| mean_error_ms < cur.mean_error_ms)
            {
                best = Some(TempoCandidate {
                    bpm: (bpm * 100.0).round() / 100.0,
                    t0_s: (t0 * 10000.0).round() / 10000.0,
                    mean_error_ms,
                    confidence: (confidence * 1000.0).round() / 1000.0,
                });
            }
        }

        if let Some(cand) = best {
            picked.push(cand);
        }
        if picked.len() >= top_k {
            break;
        }
    }
    picked
}

/// Generate quantized beats & every-4th-beat downbeat timestamps in `[0, total_duration_ms]`.
pub fn build_beat_grid(bpm: f64, t0_s: f64, total_duration_ms: u64) -> (Vec<u64>, Vec<u64>) {
    if bpm <= 1.0 || total_duration_ms == 0 {
        return (Vec::new(), Vec::new());
    }
    let beat_ms = 60_000.0 / bpm;
    let mut beats = Vec::new();
    let mut downbeats = Vec::new();
    let mut k = 0usize;
    let t0_ms = t0_s.max(0.0) * 1000.0;
    loop {
        let pos = (t0_ms + (k as f64) * beat_ms).round() as u64;
        if pos > total_duration_ms {
            break;
        }
        beats.push(pos);
        if k % 4 == 0 {
            downbeats.push(pos);
        }
        k += 1;
        if k > 4000 {
            break;
        }
    }
    (beats, downbeats)
}

pub fn analyze_project_rhythm(
    tools: &FfmpegTools,
    project: &mut ProjectFile,
    params: &Value,
) -> Result<Value, EditorError> {
    let source_pref = params["source"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("auto")
        .to_ascii_lowercase();
    if !matches!(
        source_pref.as_str(),
        "auto" | "bgm" | "original" | "visual"
    ) {
        return Err(EditorError::invalid_input(format!(
            "不支持的节奏音源 {source_pref}，仅支持 auto / bgm / original / visual"
        )));
    }

    let bpm_min = params["bpm_min"].as_f64().unwrap_or(70.0).clamp(40.0, 180.0);
    let bpm_max = params["bpm_max"]
        .as_f64()
        .unwrap_or(160.0)
        .clamp(bpm_min + 5.0, 220.0);
    let req_clip_id = params["clip_id"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let mut onsets: Vec<f64> = Vec::new();
    let mut source_used = String::new();

    let try_bgm = |proj: &ProjectFile| -> Option<(String, Vec<f64>)> {
        let clip = if let Some(cid) = req_clip_id {
            proj.audio_clips.iter().find(|c| c.clip_id == cid)?
        } else {
            proj.audio_clips
                .iter()
                .find(|c| c.track_id == "a3" && !c.muted && !c.locked)
                .or_else(|| proj.audio_clips.iter().find(|c| c.track_id == "a3" && !c.muted))?
        };
        let dur_cap = clip.duration_ms.min(120_000);
        let pcm = decode_clip_pcm_16k(tools, Path::new(&clip.path), clip.source_in_ms, dur_cap);
        if pcm.is_empty() {
            return None;
        }
        let offset_s = clip.start_ms as f64 / 1000.0;
        let pts: Vec<f64> = detect_pcm_onsets(&pcm, 16_000)
            .into_iter()
            .map(|t| t + offset_s)
            .collect();
        Some((format!("bgm:{}", clip.label), pts))
    };

    let try_original = |proj: &ProjectFile| -> Option<(String, Vec<f64>)> {
        let v_track = proj.primary_video_track()?;
        let mut pts = Vec::new();
        let mut decoded_ms = 0u64;
        for clip in &v_track.clips {
            if decoded_ms >= 120_000 {
                break;
            }
            if clip.muted || clip.duration_ms == 0 {
                continue;
            }
            let Some(asset) = proj.find_media(&clip.media_id) else {
                continue;
            };
            if !asset.has_audio {
                continue;
            }
            let remain = 120_000u64.saturating_sub(decoded_ms);
            let span_ms = clip.duration_ms.min(remain);
            let pcm = decode_clip_pcm_16k(tools, Path::new(&asset.path), clip.source_in_ms, span_ms);
            decoded_ms = decoded_ms.saturating_add(span_ms);
            let offset_s = clip.start_ms as f64 / 1000.0;
            pts.extend(
                detect_pcm_onsets(&pcm, 16_000)
                    .into_iter()
                    .map(|t| t + offset_s),
            );
        }
        if pts.is_empty() {
            None
        } else {
            Some(("original_audio".to_string(), pts))
        }
    };

    let try_visual = |proj: &ProjectFile| -> Option<(String, Vec<f64>)> {
        let analysis = proj.last_analysis.as_ref()?;
        let pts: Vec<f64> = analysis
            .shots
            .iter()
            .skip(1)
            .map(|s| s.start_ms as f64 / 1000.0)
            .collect();
        if pts.is_empty() {
            None
        } else {
            Some(("visual_cuts".to_string(), pts))
        }
    };

    match source_pref.as_str() {
        "bgm" => {
            let (s, p) = try_bgm(project).ok_or_else(|| {
                EditorError::invalid_input("未检测到可用的 A3 BGM 音频流，请先导入配乐")
            })?;
            source_used = s;
            onsets = p;
        }
        "original" => {
            let (s, p) = try_original(project).ok_or_else(|| {
                EditorError::invalid_input("未检测到可用的原声音频流")
            })?;
            source_used = s;
            onsets = p;
        }
        "visual" => {
            let (s, p) = try_visual(project).ok_or_else(|| {
                EditorError::invalid_input("尚无视觉切镜头数据，请先运行「一键精剪」分析镜头")
            })?;
            source_used = s;
            onsets = p;
        }
        _ => {
            if let Some((s, p)) = try_bgm(project) {
                source_used = s;
                onsets = p;
            } else if let Some((s, p)) = try_original(project) {
                source_used = s;
                onsets = p;
            } else if let Some((s, p)) = try_visual(project) {
                source_used = s;
                onsets = p;
            }
        }
    }

    if source_used.is_empty() {
        return Err(EditorError::invalid_input(
            "当前工程缺少可用于检测节奏的 BGM、原声或镜头切点，请先导入配乐或运行「一键精剪」",
        ));
    }

    let candidates = fit_comb_tempo_candidates(&onsets, bpm_min, bpm_max, 3);
    let best = candidates.first().cloned();
    let total_ms = project.total_duration_ms();
    let (beats_ms, downbeats_ms) = if let Some(ref top) = best {
        build_beat_grid(top.bpm, top.t0_s, total_ms)
    } else {
        let fallback_ms: Vec<u64> = onsets
            .iter()
            .map(|&t| (t * 1000.0).round() as u64)
            .filter(|&ms| ms <= total_ms)
            .collect();
        (fallback_ms.clone(), fallback_ms)
    };

    let summary = RhythmSummary {
        analyzed_at: now_iso(),
        source_used,
        bpm: best.as_ref().map(|c| c.bpm),
        t0_s: best.as_ref().map_or(0.0, |c| c.t0_s),
        mean_error_ms: best.as_ref().map(|c| c.mean_error_ms),
        onset_count: onsets.len(),
        candidates,
        beats_ms,
        downbeats_ms,
    };
    project.last_rhythm = Some(summary.clone());
    project.touch();

    serde_json::to_value(&summary)
        .map_err(|err| EditorError::io_error(format!("序列化节奏分析结果失败: {err}")))
}

fn select_evenly<T: Copy>(items: &[T], cap: usize) -> Vec<T> {
    if items.len() <= cap || cap == 0 {
        return items.to_vec();
    }
    if cap == 1 {
        return vec![items[0]];
    }
    let mut out = Vec::with_capacity(cap);
    for i in 0..cap {
        let idx = (i * (items.len() - 1)) / (cap - 1);
        out.push(items[idx]);
    }
    out
}

pub fn plan_project_rhythm(
    tools: &FfmpegTools,
    project: &mut ProjectFile,
    params: &Value,
) -> Result<Value, EditorError> {
    let mode = params["mode"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("markers")
        .to_ascii_lowercase();
    if !matches!(mode.as_str(), "markers" | "beat_cuts") {
        return Err(EditorError::invalid_input(format!(
            "不支持的节奏规划模式 {mode}，仅支持 markers / beat_cuts"
        )));
    }
    let pace = params["pace"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("natural")
        .to_ascii_lowercase();
    if !matches!(pace.as_str(), "fast" | "natural" | "calm") {
        return Err(EditorError::invalid_input(format!(
            "不支持的节奏步长 {pace}，仅支持 fast / natural / calm"
        )));
    }
    let max_markers = params["max_markers"].as_u64().unwrap_or(48).clamp(4, 80) as usize;
    let apply = params["apply"].as_bool().unwrap_or(false);

    if project
        .last_rhythm
        .as_ref()
        .is_none_or(|r| r.beats_ms.is_empty())
    {
        analyze_project_rhythm(tools, project, &json!({}))?;
    }
    let rhythm = project
        .last_rhythm
        .clone()
        .ok_or_else(|| EditorError::invalid_input("未能提取节拍网格，请先运行节奏检测"))?;

    let pace_ms: u64 = match pace.as_str() {
        "fast" => 1250,
        "calm" => 3600,
        _ => 2200,
    };

    let mut ops: Vec<EditOp> = Vec::new();
    let mut split_count = 0usize;
    let mut marker_count = 0usize;
    let mut fallback_used = false;

    if mode == "beat_cuts" {
        let v_track = project
            .primary_video_track()
            .ok_or_else(|| EditorError::not_found("当前工程缺少主视频轨 V1"))?;
        if v_track.locked {
            return Err(EditorError::locked_target(
                "主视频轨 V1 已锁定，无法生成卡点切分草案",
            ));
        }
        let speech_spans = dialogue_focus_spans(project);
        let max_new_splits = MAX_TRACK_CLIPS.saturating_sub(v_track.clips.len()).min(24);
        let grid = if rhythm.downbeats_ms.len() >= 6 && pace == "calm" {
            &rhythm.downbeats_ms
        } else {
            &rhythm.beats_ms
        };

        let mut planned_splits: Vec<(String, Vec<u64>)> = Vec::new();
        let mut all_cut_times: Vec<u64> = Vec::new();
        let mut seen_times: HashSet<u64> = HashSet::new();

        for clip in &v_track.clips {
            if split_count >= max_new_splits {
                break;
            }
            if clip.locked || clip.duration_ms <= ((pace_ms as f64) * 1.5) as u64 {
                continue;
            }
            let min_t = clip.start_ms.saturating_add(300);
            let max_t = clip.end_ms().saturating_sub(300);
            let mut last_t = clip.start_ms;
            let mut clip_cuts = Vec::new();

            for &bt in grid {
                if split_count >= max_new_splits {
                    break;
                }
                if bt <= min_t || bt >= max_t {
                    continue;
                }
                if bt.saturating_sub(last_t) < pace_ms || max_t.saturating_sub(bt) < 350 {
                    continue;
                }
                let hits_speech = speech_spans
                    .iter()
                    .any(|&(s, e)| bt.saturating_sub(120) < e && s < bt.saturating_add(120));
                if hits_speech {
                    continue;
                }
                clip_cuts.push(bt);
                all_cut_times.push(bt);
                last_t = bt;
                split_count += 1;
            }
            if !clip_cuts.is_empty() {
                // CRITICAL: emit descending split timestamps per clip so earlier splits stay within `clip_id`.
                clip_cuts.sort_by(|a, b| b.cmp(a));
                planned_splits.push((clip.clip_id.clone(), clip_cuts));
            }
        }

        if split_count == 0 {
            fallback_used = true;
            let ref_beats = if rhythm.downbeats_ms.len() >= 4 {
                &rhythm.downbeats_ms
            } else {
                &rhythm.beats_ms
            };
            let picked = select_evenly(ref_beats, max_markers.min(16));
            for (idx, ms) in picked.into_iter().enumerate() {
                if seen_times.insert(ms) {
                    ops.push(EditOp::UpsertMarker {
                        marker_id: Some(format!("beat_{ms}")),
                        at_ms: ms,
                        label: format!("节拍 #{}", idx + 1),
                        color: Some("#38bdf8".to_string()),
                    });
                    marker_count += 1;
                }
            }
        } else {
            for (clip_id, cuts) in planned_splits {
                for at_ms in cuts {
                    ops.push(EditOp::SplitClip {
                        clip_id: clip_id.clone(),
                        at_ms,
                    });
                }
            }
            all_cut_times.sort_unstable();
            for (idx, ms) in all_cut_times.into_iter().enumerate() {
                if seen_times.insert(ms) {
                    ops.push(EditOp::UpsertMarker {
                        marker_id: Some(format!("beatcut_{ms}")),
                        at_ms: ms,
                        label: format!("卡点 #{}", idx + 1),
                        color: Some("#38bdf8".to_string()),
                    });
                    marker_count += 1;
                }
            }
        }
    } else {
        let base_beats = if rhythm.downbeats_ms.len() >= 4 {
            &rhythm.downbeats_ms
        } else {
            &rhythm.beats_ms
        };
        let picked = select_evenly(base_beats, max_markers);
        let mut seen = HashSet::new();
        for (idx, ms) in picked.into_iter().enumerate() {
            if seen.insert(ms) {
                ops.push(EditOp::UpsertMarker {
                    marker_id: Some(format!("beat_{ms}")),
                    at_ms: ms,
                    label: format!("节拍 #{}", idx + 1),
                    color: Some("#38bdf8".to_string()),
                });
                marker_count += 1;
            }
        }
    }

    if ops.is_empty() {
        return Err(EditorError::invalid_input(
            "未能在当前工程时长内生成有效节拍位置，请先检查节奏分析结果",
        ));
    }

    let bpm_tag = rhythm
        .bpm
        .map(|b| format!("{b:.2} BPM"))
        .unwrap_or_else(|| "自适应节拍".to_string());
    let summary = if mode == "beat_cuts" && !fallback_used {
        format!(
            "节奏自动卡点草案（{bpm_tag} · {split_count} 处避对白切分 + {marker_count} 个标记）"
        )
    } else if fallback_used {
        format!(
            "节拍标记草案（{bpm_tag} · 所选片段较短或受人声对白保护，已退回生成 {marker_count} 个节拍参考标记）"
        )
    } else {
        format!("时间轴节拍标记（{bpm_tag} · {marker_count} 个重拍打点）")
    };

    if apply {
        apply_direct_ops(project, summary.clone(), ops)?;
        Ok(json!({
            "applied": true,
            "revision": project.revision,
            "mode": mode,
            "bpm": rhythm.bpm,
            "split_count": split_count,
            "marker_count": marker_count,
            "fallback_to_markers": fallback_used,
            "summary": summary
        }))
    } else {
        let draft = propose_draft(
            project,
            project.revision,
            "rhythm",
            "rhythm",
            &summary,
            ops,
        )?;
        Ok(json!({
            "applied": false,
            "revision": project.revision,
            "mode": mode,
            "bpm": rhythm.bpm,
            "split_count": split_count,
            "marker_count": marker_count,
            "fallback_to_markers": fallback_used,
            "draft": draft
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::editor_core::draft::{apply_draft, undo_last};
    use crate::editor_core::model::{init_project_from_media, MediaAsset, SubtitleCue};

    #[test]
    fn comb_filter_recovers_synthesized_120bpm_pulse_train() {
        let sample_rate = 16_000usize;
        let total_samples = sample_rate * 16; // 16 seconds = 32 beats at 120 BPM (0.500s apart)
        let mut samples = vec![0i16; total_samples];
        for beat_idx in 1..32 {
            let start = beat_idx * 8000;
            for k in 0..320 {
                if start + k < total_samples {
                    let env = (-0.015 * (k as f64)).exp();
                    let tone = (2.0 * std::f64::consts::PI * 180.0 * (k as f64) / 16_000.0).sin();
                    samples[start + k] = (tone * env * 28_000.0) as i16;
                }
            }
        }

        let onsets = detect_pcm_onsets(&samples, 16_000);
        assert!(onsets.len() >= 20, "detected onsets={:?}", onsets.len());
        let candidates = fit_comb_tempo_candidates(&onsets, 70.0, 160.0, 3);
        assert!(!candidates.is_empty());
        let top = &candidates[0];
        assert!(
            (top.bpm - 120.0).abs() <= 0.15,
            "expected ~120.0 BPM, got {} (candidates={candidates:?})",
            top.bpm
        );
        assert!(top.mean_error_ms < 25.0, "err={}", top.mean_error_ms);
    }

    #[test]
    fn descending_beat_cuts_respect_speech_and_undo_cleanly() {
        let mut proj = init_project_from_media(
            Some("卡点测试".into()),
            MediaAsset {
                media_id: "m_long".into(),
                path: "/tmp/long.mp4".into(),
                duration_ms: 20_000,
                width: 1080,
                height: 1920,
                fps: 30.0,
                has_audio: true,
                size_bytes: 4096,
                sha256_prefix: "abcd1234".into(),
                preview: None,
            },
        );
        // Even with continuous ambient sound in last_analysis, beat cuts still use subtitle dialogue gaps.
        proj.last_analysis = Some(crate::editor_core::model::AnalysisSummary {
            analyzed_at: now_iso(),
            shots: vec![],
            non_silent_spans: vec![(0, 20_000)],
            measured_lufs: None,
            measured_true_peak_dbtp: None,
            protected_ranges_count: 1,
            safe_waste_count: 0,
            ..Default::default()
        });
        // Protect 5s..11s dialogue window.
        proj.subtitles.push(SubtitleCue {
            cue_id: "sub_speech".into(),
            start_ms: 5_000,
            end_ms: 11_000,
            text: "保护区间对白".into(),
            role: "dialogue".into(),
            speaker: None,
            typo_hint: None,
        });
        let (beats_ms, downbeats_ms) = build_beat_grid(120.0, 0.0, 20_000);
        proj.last_rhythm = Some(RhythmSummary {
            analyzed_at: now_iso(),
            source_used: "test".into(),
            bpm: Some(120.0),
            t0_s: 0.0,
            mean_error_ms: Some(0.5),
            onset_count: 40,
            candidates: vec![],
            beats_ms,
            downbeats_ms,
        });

        let tools = FfmpegTools {
            ffmpeg_bin: Path::new("ffmpeg").to_path_buf(),
            ffprobe_bin: Path::new("ffprobe").to_path_buf(),
            encoder: "libx264".into(),
        };
        let res = plan_project_rhythm(
            &tools,
            &mut proj,
            &json!({ "mode": "beat_cuts", "pace": "natural", "apply": false }),
        )
        .unwrap();
        assert_eq!(res["applied"], false);
        let split_count = res["split_count"].as_u64().unwrap();
        assert!(split_count >= 3, "res={res}");

        let draft_id = res["draft"]["draft_id"].as_str().unwrap().to_string();
        apply_draft(&mut proj, &draft_id, Some(1)).unwrap();

        let clips = &proj.tracks[0].clips;
        assert_eq!(clips.len(), 1 + split_count as usize);
        // Verify no clip boundary cuts inside [4900, 11100] protected speech region.
        for c in clips.iter().skip(1) {
            assert!(
                c.start_ms <= 4_880 || c.start_ms >= 11_120,
                "cut {} violated speech window",
                c.start_ms
            );
        }
        assert_eq!(proj.total_duration_ms(), 20_000);

        undo_last(&mut proj).unwrap();
        assert_eq!(proj.tracks[0].clips.len(), 1);
        assert!(proj.markers.is_empty());
    }
}
