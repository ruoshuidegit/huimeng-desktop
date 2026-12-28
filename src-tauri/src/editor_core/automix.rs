use std::collections::{BTreeSet, HashMap};
use std::path::Path;

use serde_json::{json, Value};

use super::draft::{apply_direct_ops, merge_intervals, propose_draft, sanitize_gain_points};
use super::ffmpeg::{make_command, FfmpegTools};
use super::model::{EditOp, EditorError, GainPoint, ProjectFile, MAX_GAIN_POINTS};

/// Decode up to 600s of clip audio into 16kHz mono signed-16 PCM samples via FFmpeg pipe.
pub fn decode_clip_pcm_16k(
    tools: &FfmpegTools,
    path: &Path,
    source_in_ms: u64,
    duration_ms: u64,
) -> Vec<i16> {
    let clean = dunce::simplified(path);
    if !clean.is_file() || duration_ms == 0 {
        return Vec::new();
    }
    let src_in_s = source_in_ms as f64 / 1000.0;
    let dur_s = (duration_ms as f64 / 1000.0).clamp(0.05, 600.0);
    let ss_arg = format!("{src_in_s:.3}");
    let t_arg = format!("{dur_s:.3}");

    let Ok(out) = make_command(&tools.ffmpeg_bin)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-ss",
            &ss_arg,
            "-t",
            &t_arg,
            "-i",
        ])
        .arg(clean)
        .args(["-vn", "-ac", "1", "-ar", "16000", "-f", "s16le", "pipe:1"])
        .output()
    else {
        return Vec::new();
    };
    if !out.status.success() || out.stdout.len() < 2 {
        return Vec::new();
    }
    out.stdout
        .chunks_exact(2)
        .map(|c| i16::from_le_bytes([c[0], c[1]]))
        .collect()
}

/// Compute 250ms RMS energy bins in dBFS referenced to `origin_ms`.
pub fn compute_energy_bins_250ms(samples: &[i16], origin_ms: u64, gain: f64) -> Vec<(u64, f64)> {
    const CHUNK_SAMPLES: usize = 4000; // 250ms @ 16kHz
    if samples.is_empty() || !gain.is_finite() || gain <= 0.0 {
        return Vec::new();
    }
    let scale = gain / 32768.0;
    samples
        .chunks(CHUNK_SAMPLES)
        .enumerate()
        .map(|(i, chunk)| {
            let sum_sq: f64 = chunk
                .iter()
                .map(|&s| {
                    let v = (s as f64) * scale;
                    v * v
                })
                .sum();
            let mean_sq = sum_sq / (chunk.len().max(1) as f64);
            let db = 10.0 * (mean_sq + 1e-10).log10();
            (origin_ms.saturating_add((i as u64) * 250), (db * 10.0).round() / 10.0)
        })
        .collect()
}

/// Resolve discrete dialogue focus intervals for non-destructive BGM ducking & beat splits.
/// Prefer explicit `subtitles` + active `a2` dubbing clips; only fall back to sparse (`<85%`)
/// raw non-silent spans when no explicit dialogue cues exist (avoiding continuous foley lockouts).
pub fn dialogue_focus_spans(project: &ProjectFile) -> Vec<(u64, u64)> {
    let mut explicit: Vec<(u64, u64)> = Vec::new();
    for c in &project.audio_clips {
        if c.track_id == "a2" && !c.muted && c.duration_ms > 0 {
            explicit.push((c.start_ms, c.end_ms()));
        }
    }
    for sub in &project.subtitles {
        if sub.end_ms > sub.start_ms {
            explicit.push((sub.start_ms, sub.end_ms));
        }
    }
    if !explicit.is_empty() {
        return merge_intervals(explicit);
    }

    if !project.audio_mix.mute_original_audio {
        if let Some(analysis) = &project.last_analysis {
            let merged = merge_intervals(
                analysis
                    .non_silent_spans
                    .iter()
                    .copied()
                    .filter(|(s, e)| e > s)
                    .collect(),
            );
            let total_dur = project.total_duration_ms();
            let covered: u64 = merged.iter().map(|(s, e)| e - s).sum();
            if total_dur > 0 && (covered as f64) < (total_dur as f64) * 0.85 {
                return merged;
            }
        }
    }
    Vec::new()
}

pub fn collect_timeline_sound_context(
    tools: &FfmpegTools,
    project: &ProjectFile,
) -> (Vec<(u64, u64)>, Vec<(u64, f64)>) {
    let speech_spans = dialogue_focus_spans(project);

    let mut background_db: Vec<(u64, f64)> = Vec::new();
    if !project.audio_mix.mute_original_audio && project.audio_mix.original_volume > 0.01 {
        let orig_vol = project.audio_mix.original_volume.max(0.0);
        if let Some(v_track) = project.primary_video_track() {
            if !v_track.muted && v_track.volume > 0.01 {
                for clip in &v_track.clips {
                    if clip.muted || clip.duration_ms == 0 || clip.volume <= 0.01 {
                        continue;
                    }
                    let Some(asset) = project.find_media(&clip.media_id) else {
                        continue;
                    };
                    if !asset.has_audio {
                        continue;
                    }
                    let src_dur = ((clip.duration_ms as f64) * clip.speed.max(0.1)).round() as u64;
                    let pcm = decode_clip_pcm_16k(
                        tools,
                        Path::new(&asset.path),
                        clip.source_in_ms,
                        src_dur,
                    );
                    let gain = orig_vol * v_track.volume.max(0.0) * clip.volume.max(0.0);
                    background_db.extend(compute_energy_bins_250ms(&pcm, clip.start_ms, gain));
                }
            }
        }
    }

    let dub_vol = project.audio_mix.dub_volume.max(0.0);
    if dub_vol > 0.01 {
        for clip in &project.audio_clips {
            if clip.track_id == "a2" && !clip.muted && clip.duration_ms > 0 && clip.volume > 0.01
            {
                let pcm = decode_clip_pcm_16k(
                    tools,
                    Path::new(&clip.path),
                    clip.source_in_ms,
                    clip.duration_ms,
                );
                let gain = dub_vol * clip.volume.max(0.0);
                background_db.extend(compute_energy_bins_250ms(&pcm, clip.start_ms, gain));
            }
        }
    }

    (speech_spans, background_db)
}

/// Generate up to `MAX_GAIN_POINTS` (32) piecewise-linear keyframes with early speech
/// attenuation (-160ms attack, +280ms recovery), ambient responsiveness, and pre-impact dip.
pub fn build_bgm_envelope_curve(
    duration_ms: u64,
    clip_start_ms: u64,
    background_db: &[(u64, f64)],
    speech_spans: &[(u64, u64)],
    profile: &str,
    duck_db: f64,
    impact_ms: Option<u64>,
) -> (u64, u64, Vec<GainPoint>) {
    if duration_ms < 40 {
        return (0, 0, Vec::new());
    }

    let is_acute = profile == "acute";
    let (rise_cap, fall_cap, low, high) = match profile {
        "calm" => (800u64, 600u64, 0.40_f64, 0.90_f64),
        "acute" => (120u64, 320u64, 0.55_f64, 1.12_f64),
        _ => (400u64, 480u64, 0.48_f64, 1.00_f64),
    };
    let rise_ms = (duration_ms / 3).min(rise_cap);
    let fall_ms = (duration_ms / 3).min(fall_cap);
    let clean_duck_db = duck_db.clamp(2.0, 18.0);

    let mut times_set: BTreeSet<u64> = BTreeSet::new();
    times_set.insert(0);
    times_set.insert(duration_ms);
    times_set.insert(rise_ms);
    times_set.insert(duration_ms.saturating_sub(fall_ms));

    let mut grid_t = 0u64;
    while grid_t <= duration_ms {
        times_set.insert(grid_t);
        grid_t = grid_t.saturating_add(250);
    }

    let clip_end_abs = clip_start_ms.saturating_add(duration_ms);
    for &(s, e) in speech_spans {
        if e.saturating_add(300) < clip_start_ms || s > clip_end_abs.saturating_add(200) {
            continue;
        }
        let rel_s = s.saturating_sub(clip_start_ms).min(duration_ms);
        let rel_e = e.saturating_sub(clip_start_ms).min(duration_ms);
        times_set.insert(rel_s.saturating_sub(160));
        times_set.insert(rel_s);
        times_set.insert(rel_e);
        times_set.insert(rel_e.saturating_add(280).min(duration_ms));
    }

    if let Some(imp) = impact_ms {
        if imp < duration_ms {
            for off in [420u64, 180, 60, 0] {
                times_set.insert(imp.saturating_sub(off));
            }
        }
    }

    let mut noise_bins: HashMap<u64, f64> = HashMap::new();
    let mut bin_dbs: Vec<f64> = Vec::new();
    for &(t_bin, db) in background_db {
        if t_bin.saturating_add(250) < clip_start_ms || t_bin > clip_end_abs.saturating_add(250) {
            continue;
        }
        let bucket = t_bin / 250;
        noise_bins
            .entry(bucket)
            .and_modify(|prev| *prev = prev.max(db))
            .or_insert(db);
        if db > -70.0 {
            bin_dbs.push(db);
        }
    }
    bin_dbs.sort_by(|a, b| a.total_cmp(b));
    // 估计本段持续环境底噪基线（p25），防止暴雨/引擎等稳态环境声把整段 BGM 永久压死在低音量。
    let ambient_floor_db = if bin_dbs.len() >= 8 {
        bin_dbs[bin_dbs.len() / 4].max(-44.0)
    } else {
        -44.0
    };

    let times: Vec<u64> = times_set.into_iter().collect();
    let mut values: Vec<f64> = Vec::with_capacity(times.len());
    let mut env = 1.0_f64;

    for &t in &times {
        let abs_t = clip_start_ms.saturating_add(t);
        let db = [-100i64, 0, 150]
            .iter()
            .filter_map(|&off| {
                let q = (abs_t as i64 + off).max(0) as u64 / 250;
                noise_bins.get(&q).copied()
            })
            .fold(-100.0_f64, f64::max);
        // 仅对显著高出稳态环境底噪（+6 dB 以上）的瞬态动作冲击做温和让位（最高 0.35 权重），
        // 持续雨声/引擎声本身不触发常态降音量；人声对白仍保持 1.0 完整闪避权重。
        let foreground_surge = ((db - (ambient_floor_db + 6.0)) / 18.0).clamp(0.0, 1.0);
        let voice = speech_spans
            .iter()
            .any(|&(s, e)| abs_t.saturating_add(160) >= s && abs_t <= e.saturating_add(280));
        let weight = (0.35 * foreground_surge).max(if voice { 1.0 } else { 0.0 });
        let target = 10.0_f64.powf(-clean_duck_db * weight / 20.0);
        env = target.min(env + 0.14);
        let mut point = high * env;

        if let Some(imp) = impact_ms {
            if imp < duration_ms && t < imp && (imp - t) < 420 {
                let dip = if is_acute { 0.34 } else { 0.22 };
                let ratio = ((420 - (imp - t)) as f64 / 220.0).min(1.0);
                point *= 1.0 - dip * ratio;
            }
        }
        if rise_ms > 0 && t < rise_ms {
            point *= low / high + (1.0 - low / high) * (t as f64 / rise_ms as f64);
        }
        if fall_ms > 0 && t > duration_ms - fall_ms {
            point *= 1.0 - 0.65 * ((t - (duration_ms - fall_ms)) as f64 / fall_ms as f64);
        }
        values.push(point.clamp(0.05, 2.0));
    }

    let n = times.len();
    let mut keep: BTreeSet<usize> = BTreeSet::new();
    keep.insert(0);
    if n > 1 {
        keep.insert(n - 1);
    }

    while keep.len() < MAX_GAIN_POINTS && keep.len() < n {
        let keys: Vec<usize> = keep.iter().copied().collect();
        let mut best_idx = 0usize;
        let mut max_err = -1.0_f64;

        for seg in keys.windows(2) {
            let k0 = seg[0];
            let k1 = seg[1];
            let t0 = times[k0] as f64;
            let t1 = times[k1] as f64;
            let v0 = values[k0];
            let v1 = values[k1];
            let span = (t1 - t0).max(1.0);
            for idx in (k0 + 1)..k1 {
                let frac = (times[idx] as f64 - t0) / span;
                let interp = v0 + (v1 - v0) * frac;
                let err = (values[idx] - interp).abs();
                if err > max_err {
                    max_err = err;
                    best_idx = idx;
                }
            }
        }

        if max_err <= 0.025 {
            break;
        }
        keep.insert(best_idx);
    }

    let raw_pts: Vec<GainPoint> = keep
        .into_iter()
        .map(|idx| GainPoint {
            time_ms: times[idx],
            level: ((values[idx] * 1000.0).round() / 1000.0).clamp(0.0, 2.0),
        })
        .collect();
    let clean_pts = sanitize_gain_points(raw_pts, duration_ms).unwrap_or_default();

    let fade_in_ms = rise_ms.min(600).min(duration_ms);
    let fade_out_ms = fall_ms.min(800).min(duration_ms.saturating_sub(fade_in_ms));
    (fade_in_ms, fade_out_ms, clean_pts)
}

pub fn run_project_automix(
    tools: &FfmpegTools,
    project: &mut ProjectFile,
    params: &Value,
) -> Result<Value, EditorError> {
    let profile = params["profile"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("tense")
        .to_ascii_lowercase();
    if !matches!(profile.as_str(), "calm" | "tense" | "acute") {
        return Err(EditorError::invalid_input(format!(
            "不支持的混音强度档位 {profile}，仅支持 calm / tense / acute"
        )));
    }
    let duck_db = params["duck_db"].as_f64().unwrap_or(7.5).clamp(2.0, 18.0);
    let seamless_bgm = project.audio_mix.bgm_seamless_non_overlap == Some(true);
    let effective_duck_db = if seamless_bgm {
        let floor_cap = project.audio_mix.bgm_floor_db.unwrap_or(-7.0).abs().clamp(2.0, 18.0);
        duck_db.min(floor_cap)
    } else {
        duck_db
    };
    let impact_abs_ms = params["impact_ms"].as_u64();
    let apply = params["apply"].as_bool().unwrap_or(false);
    let req_clip_id = params["clip_id"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let targets: Vec<_> = if let Some(cid) = req_clip_id {
        let clip = project
            .audio_clips
            .iter()
            .find(|c| c.clip_id == cid)
            .ok_or_else(|| EditorError::not_found(format!("未找到音频片段: {cid}")))?;
        if clip.track_id != "a3" {
            return Err(EditorError::invalid_input("智能配乐混音只作用于 A3"));
        }
        if clip.locked {
            return Err(EditorError::locked_target(format!(
                "音频片段 {cid} 已锁定，无法执行智能混音"
            )));
        }
        vec![clip.clone()]
    } else {
        let all_bgm: Vec<_> = project
            .audio_clips
            .iter()
            .filter(|c| c.track_id == "a3")
            .cloned()
            .collect();
        if all_bgm.is_empty() {
            return Err(EditorError::invalid_input(
                "请先向 A3 轨道导入 BGM 配乐，再运行智能自动混音",
            ));
        }
        let unlocked: Vec<_> = all_bgm.into_iter().filter(|c| !c.locked).collect();
        if unlocked.is_empty() {
            return Err(EditorError::locked_target(
                "A3 轨道上的配乐片段均已锁定，请先解锁后再自动混音",
            ));
        }
        unlocked
    };

    let (speech_spans, background_db) = collect_timeline_sound_context(tools, project);
    let total_dur = project.total_duration_ms();
    let mut ops: Vec<EditOp> = Vec::with_capacity(targets.len());
    let mut updated_clips: Vec<Value> = Vec::with_capacity(targets.len());

    for clip in &targets {
        let audible_dur = if total_dur > clip.start_ms {
            clip.duration_ms.min(total_dur - clip.start_ms).max(40)
        } else {
            clip.duration_ms
        };
        let rel_impact = impact_abs_ms.and_then(|t| {
            (t >= clip.start_ms && t < clip.start_ms.saturating_add(audible_dur))
                .then(|| t - clip.start_ms)
        });
        let (fade_in_ms, fade_out_ms, gain_points) = build_bgm_envelope_curve(
            audible_dur,
            clip.start_ms,
            &background_db,
            // 开启动态避让时，不把同一段对白再烘焙进手动关键帧。
            if project.audio_mix.music_duck { &[] } else { &speech_spans },
            &profile,
            effective_duck_db,
            rel_impact,
        );
        let (fade_in_ms, fade_out_ms, gain_points) = if seamless_bgm {
            let fi_t = project.audio_mix.bgm_fade_in_ms.unwrap_or(600).clamp(500, 800);
            let fo_t = project.audio_mix.bgm_fade_out_ms.unwrap_or(600).clamp(500, 800);
            let floor_lin = 10f64.powf(-project.audio_mix.bgm_floor_db.unwrap_or(-7.0).abs().clamp(2.0, 18.0) / 20.0);
            let clamped_pts: Vec<GainPoint> = gain_points
                .into_iter()
                .map(|p| GainPoint { time_ms: p.time_ms, level: p.level.max(floor_lin) })
                .collect();
            (fi_t.min(audible_dur / 2), fo_t.min(audible_dur / 2), clamped_pts)
        } else {
            (fade_in_ms, fade_out_ms, gain_points)
        };
        updated_clips.push(json!({
            "clip_id": clip.clip_id,
            "label": clip.label,
            "fade_in_ms": fade_in_ms,
            "fade_out_ms": fade_out_ms,
            "keypoint_count": gain_points.len()
        }));
        ops.push(EditOp::SetAudioEnvelope {
            clip_id: clip.clip_id.clone(),
            volume: None,
            fade_in_ms: Some(fade_in_ms),
            fade_out_ms: Some(fade_out_ms),
            gain_points: Some(gain_points),
        });
    }

    let profile_cn = match profile.as_str() {
        "calm" => "柔和叙事",
        "acute" => "高能冲击",
        _ => "紧张推进",
    };
    let summary = format!(
        "智能自动混音（{profile_cn} · 避让 -{duck_db:.1}dB · {} 段对白锚定 · {} 条配乐）",
        speech_spans.len(),
        targets.len()
    );

    if apply {
        apply_direct_ops(project, summary, ops)?;
        Ok(json!({
            "applied": true,
            "revision": project.revision,
            "profile": profile,
            "duck_db": duck_db,
            "speech_spans_count": speech_spans.len(),
            "updated_clips": updated_clips
        }))
    } else {
        let draft = propose_draft(
            project,
            project.revision,
            "automix",
            "automix",
            &summary,
            ops,
        )?;
        Ok(json!({
            "applied": false,
            "revision": project.revision,
            "profile": profile,
            "duck_db": duck_db,
            "speech_spans_count": speech_spans.len(),
            "draft": draft,
            "updated_clips": updated_clips
        }))
    }
}

/// P1-B: 7 类剧情提示音目标峰值参考表（dBFS）。
pub fn cue_sfx_target_peak_dbfs(category: &str) -> (&'static str, f64) {
    let raw = category.trim().to_ascii_lowercase();
    let orig = category.trim();
    if raw == "whoosh_transition" || raw.contains("whoosh") || orig.contains("转场") || orig.contains("挥风") {
        ("whoosh_transition", -8.5)
    } else if raw == "tension_riser" || raw.contains("riser") || raw.contains("tension") || orig.contains("紧张") || orig.contains("拉升") {
        ("tension_riser", -7.2)
    } else if raw == "heartbeat_pulse" || raw.contains("heartbeat") || orig.contains("心跳") {
        ("heartbeat_pulse", -6.5)
    } else if raw == "sting_reversal" || raw.contains("sting") || raw.contains("reversal") || orig.contains("反转") || orig.contains("悬疑") {
        ("sting_reversal", -5.6)
    } else if raw == "slap_hit" || raw.contains("slap") || raw.contains("hit") || orig.contains("巴掌") || orig.contains("重击") {
        ("slap_hit", -4.6)
    } else if raw == "climax_boom" || raw.contains("boom") || raw.contains("climax") || orig.contains("高潮") || orig.contains("重音") {
        ("climax_boom", -3.6)
    } else {
        ("ui_reveal", -8.0)
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CueSfxRequest {
    pub cue_id: String,
    pub category: String,
    pub at_ms: u64,
    pub duration_ms: u64,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub stem_origin: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CueSfxPlacement {
    pub cue_id: String,
    pub category: String,
    pub target_peak_dbfs: f64,
    pub status: String, // "placed" | "shifted" | "shortened" | "skipped"
    pub reason: String,
    pub placed_start_ms: Option<u64>,
    pub placed_duration_ms: u64,
    pub shift_ms: Option<i64>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CueSfxCalibration {
    pub category: String,
    pub target_peak_dbfs: f64,
    pub initial_gain_db: f64,
    pub final_gain_db: f64,
    pub gain_linear: f64,
    pub projected_peak_dbfs: f64,
    pub projected_rms_dbfs: f64,
    pub suggested_bed_duck_db: f64,
}

fn subtract_occupied_windows(windows: &[(u64, u64)], occupied: &[(u64, u64)]) -> Vec<(u64, u64)> {
    if occupied.is_empty() {
        return windows.to_vec();
    }
    let busy = merge_intervals(occupied.to_vec());
    let mut out = Vec::new();
    for &(ws, we) in windows {
        let mut cursor = ws;
        for &(bs, be) in &busy {
            if be <= cursor {
                continue;
            }
            if bs >= we {
                break;
            }
            if bs > cursor {
                out.push((cursor, bs));
            }
            cursor = cursor.max(be);
            if cursor >= we {
                break;
            }
        }
        if cursor < we {
            out.push((cursor, we));
        }
    }
    out
}

/// 剧情提示音避对白窗口自动吸附：`[prev_speech_end + 70ms, next_speech_start - 100ms]`。
pub fn plan_cue_sfx_placements(
    speech_spans: &[(u64, u64)],
    total_duration_ms: u64,
    requests: &[CueSfxRequest],
    max_shift_ms: u64,
    min_duration_ms: u64,
) -> Vec<CueSfxPlacement> {
    if total_duration_ms == 0 || requests.is_empty() {
        return Vec::new();
    }
    let merged = merge_intervals(speech_spans.iter().copied().filter(|(a, b)| b > a).collect());
    let mut base_windows: Vec<(u64, u64)> = Vec::new();
    if merged.is_empty() {
        base_windows.push((0, total_duration_ms));
    } else {
        let head_end = merged[0].0.saturating_sub(100).min(total_duration_ms);
        if head_end > 0 {
            base_windows.push((0, head_end));
        }
        for pair in merged.windows(2) {
            let gs = pair[0].1.saturating_add(70);
            let ge = pair[1].0.saturating_sub(100).min(total_duration_ms);
            if ge > gs {
                base_windows.push((gs, ge));
            }
        }
        let tail_start = merged.last().unwrap().1.saturating_add(70);
        if total_duration_ms > tail_start {
            base_windows.push((tail_start, total_duration_ms));
        }
    }

    let mut order: Vec<usize> = (0..requests.len()).collect();
    order.sort_by_key(|&i| (requests[i].at_ms, i));
    let mut occupied: Vec<(u64, u64)> = Vec::new();
    let mut out: Vec<Option<CueSfxPlacement>> = vec![None; requests.len()];

    for idx in order {
        let req = &requests[idx];
        let (canonical, target_peak) = cue_sfx_target_peak_dbfs(&req.category);
        let req_start = req.at_ms;
        let req_dur = req.duration_ms.max(1);
        let req_end = req_start.saturating_add(req_dur);
        let available = subtract_occupied_windows(&base_windows, &occupied);

        if available.iter().any(|&(ws, we)| ws <= req_start && req_end <= we) {
            occupied.push((req_start, req_end));
            out[idx] = Some(CueSfxPlacement {
                cue_id: req.cue_id.clone(),
                category: canonical.to_string(),
                target_peak_dbfs: target_peak,
                status: "placed".to_string(),
                reason: "exact_safe_window".to_string(),
                placed_start_ms: Some(req_start),
                placed_duration_ms: req_dur,
                shift_ms: Some(0),
            });
            continue;
        }

        let mut best_shift: Option<(u64, u64)> = None;
        for &(ws, we) in &available {
            if we.saturating_sub(ws) < req_dur {
                continue;
            }
            let cand = req_start.clamp(ws, we - req_dur);
            let shift = cand.abs_diff(req_start);
            if shift <= max_shift_ms && best_shift.is_none_or(|(b, _)| shift < b) {
                best_shift = Some((shift, cand));
            }
        }
        if let Some((_, cand)) = best_shift {
            occupied.push((cand, cand + req_dur));
            out[idx] = Some(CueSfxPlacement {
                cue_id: req.cue_id.clone(),
                category: canonical.to_string(),
                target_peak_dbfs: target_peak,
                status: "shifted".to_string(),
                reason: "snapped_to_pause".to_string(),
                placed_start_ms: Some(cand),
                placed_duration_ms: req_dur,
                shift_ms: Some(cand as i64 - req_start as i64),
            });
            continue;
        }

        let mut best_short: Option<(u64, u64, u64)> = None;
        for &(ws, we) in &available {
            let avail_len = we.saturating_sub(ws);
            if avail_len < min_duration_ms {
                continue;
            }
            let fit_dur = req_dur.min(avail_len);
            let cand = req_start.clamp(ws, we - fit_dur);
            let shift = cand.abs_diff(req_start);
            if shift <= max_shift_ms
                && best_short.is_none_or(|(bs, bd, _)| shift < bs || (shift == bs && fit_dur > bd))
            {
                best_short = Some((shift, fit_dur, cand));
            }
        }
        if let Some((_, fit_dur, cand)) = best_short {
            occupied.push((cand, cand + fit_dur));
            out[idx] = Some(CueSfxPlacement {
                cue_id: req.cue_id.clone(),
                category: canonical.to_string(),
                target_peak_dbfs: target_peak,
                status: "shortened".to_string(),
                reason: "trimmed_to_pause".to_string(),
                placed_start_ms: Some(cand),
                placed_duration_ms: fit_dur,
                shift_ms: Some(cand as i64 - req_start as i64),
            });
            continue;
        }

        out[idx] = Some(CueSfxPlacement {
            cue_id: req.cue_id.clone(),
            category: canonical.to_string(),
            target_peak_dbfs: target_peak,
            status: "skipped".to_string(),
            reason: "insufficient_pause_gap".to_string(),
            placed_start_ms: None,
            placed_duration_ms: 0,
            shift_ms: None,
        });
    }

    out.into_iter().flatten().collect()
}

/// 两级电平校准：峰值初始化 + 相对底声 `[-55ms, +120ms]` RMS 校准（+6~+9 dB）。
pub fn calibrate_cue_sfx_gain(
    category: &str,
    measured_peak_dbfs: f64,
    measured_rms_dbfs: f64,
    bed_rms_dbfs: Option<f64>,
) -> CueSfxCalibration {
    let (canonical, target_peak_dbfs) = cue_sfx_target_peak_dbfs(category);
    if !measured_peak_dbfs.is_finite() || measured_peak_dbfs <= -90.0 {
        return CueSfxCalibration {
            category: canonical.to_string(),
            target_peak_dbfs,
            initial_gain_db: 0.0,
            final_gain_db: 0.0,
            gain_linear: 1.0,
            projected_peak_dbfs: -120.0,
            projected_rms_dbfs: -120.0,
            suggested_bed_duck_db: 0.0,
        };
    }
    let initial_gain_db = target_peak_dbfs - measured_peak_dbfs;
    let mut final_gain_db = initial_gain_db;
    let peak_ceiling = (target_peak_dbfs + 1.5).min(-1.2);
    let mut suggested_bed_duck_db = 0.0;

    if let Some(bed_db) = bed_rms_dbfs.filter(|v| v.is_finite() && *v > -80.0) {
        let est_rms = measured_rms_dbfs + initial_gain_db;
        let min_rms = bed_db + 6.0;
        let max_rms = bed_db + 9.0;
        if est_rms < min_rms {
            let desired = (bed_db + 7.5) - measured_rms_dbfs;
            final_gain_db = desired.min(peak_ceiling - measured_peak_dbfs);
            let proj_rms = measured_rms_dbfs + final_gain_db;
            if proj_rms < min_rms {
                let deficit = (min_rms - proj_rms).clamp(1.0, 3.0);
                suggested_bed_duck_db = -(deficit * 100.0).round() / 100.0;
            }
        } else if est_rms > max_rms {
            final_gain_db = (bed_db + 7.5) - measured_rms_dbfs;
        }
    }

    let mut proj_peak = measured_peak_dbfs + final_gain_db;
    if proj_peak > peak_ceiling {
        final_gain_db = peak_ceiling - measured_peak_dbfs;
        proj_peak = measured_peak_dbfs + final_gain_db;
    }
    let proj_rms = measured_rms_dbfs + final_gain_db;
    final_gain_db = (final_gain_db.clamp(-24.0, 18.0) * 100.0).round() / 100.0;
    let gain_linear = (10f64.powf(final_gain_db / 20.0).clamp(0.0, 5.0) * 10000.0).round() / 10000.0;

    CueSfxCalibration {
        category: canonical.to_string(),
        target_peak_dbfs,
        initial_gain_db: (initial_gain_db * 100.0).round() / 100.0,
        final_gain_db,
        gain_linear,
        projected_peak_dbfs: (proj_peak * 100.0).round() / 100.0,
        projected_rms_dbfs: (proj_rms * 100.0).round() / 100.0,
        suggested_bed_duck_db,
    }
}

/// P1-C: 强制 A3 BGM 片段 0ms 重叠、独立 500–800ms 淡入淡出及基础推子下限保护。
pub fn enforce_bgm_seamless_non_overlap(
    clips: &mut Vec<super::model::AudioClip>,
    mix: &super::model::AudioMixSettings,
) {
    if mix.bgm_seamless_non_overlap != Some(true) {
        return;
    }
    let fade_in_t = mix.bgm_fade_in_ms.unwrap_or(600).clamp(500, 800);
    let fade_out_t = mix.bgm_fade_out_ms.unwrap_or(600).clamp(500, 800);
    let floor_db = mix.bgm_floor_db.unwrap_or(-7.0).abs().clamp(2.0, 18.0);
    let floor_lin = 10f64.powf(-floor_db / 20.0);

    let mut idxs: Vec<usize> = clips
        .iter()
        .enumerate()
        .filter(|(_, c)| c.track_id == "a3" && !c.muted && c.duration_ms > 0)
        .map(|(i, _)| i)
        .collect();
    idxs.sort_by(|&a, &b| {
        clips[a]
            .start_ms
            .cmp(&clips[b].start_ms)
            .then_with(|| clips[a].clip_id.cmp(&clips[b].clip_id))
    });

    let mut dropped = std::collections::HashSet::new();
    let mut prev_idx: Option<usize> = None;
    for idx in idxs {
        let cur_start = clips[idx].start_ms;
        if let Some(pi) = prev_idx {
            let prev_start = clips[pi].start_ms;
            let prev_end = clips[pi].end_ms();
            if cur_start < prev_end {
                let trimmed = cur_start.saturating_sub(prev_start);
                if trimmed >= 100 {
                    clips[pi].duration_ms = trimmed;
                    clips[pi].fade_in_ms = fade_in_t.min(trimmed / 2);
                    clips[pi].fade_out_ms = fade_out_t.min(trimmed / 2);
                    for pt in &mut clips[pi].gain_points {
                        pt.time_ms = pt.time_ms.min(trimmed);
                        pt.level = pt.level.max(floor_lin);
                    }
                } else {
                    let shift = prev_end.saturating_sub(cur_start);
                    let speed = clips[idx].speed.max(0.25);
                    let next_src_in = clips[idx]
                        .source_in_ms
                        .saturating_add((shift as f64 * speed).round() as u64);
                    let occluded = shift >= clips[idx].duration_ms
                        || clips[idx].duration_ms.saturating_sub(shift) < 100
                        || (clips[idx].source_duration_ms > 0
                            && next_src_in >= clips[idx].source_duration_ms);
                    if occluded {
                        dropped.insert(idx);
                        continue;
                    }
                    clips[idx].start_ms = prev_end;
                    clips[idx].source_in_ms = next_src_in;
                    clips[idx].duration_ms = clips[idx].duration_ms.saturating_sub(shift);
                }
            }
        }
        let dur = clips[idx].duration_ms;
        clips[idx].fade_in_ms = fade_in_t.min(dur / 2);
        clips[idx].fade_out_ms = fade_out_t.min(dur / 2);
        for pt in &mut clips[idx].gain_points {
            pt.level = pt.level.max(floor_lin);
        }
        prev_idx = Some(idx);
    }
    if !dropped.is_empty() {
        let mut i = 0usize;
        clips.retain(|_| {
            let keep = !dropped.contains(&i);
            i += 1;
            keep
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn energy_bins_distinguish_silence_and_sine_wave() {
        let silent = vec![0i16; 8000];
        let s_bins = compute_energy_bins_250ms(&silent, 1000, 1.0);
        assert_eq!(s_bins.len(), 2);
        assert_eq!(s_bins[0].0, 1000);
        assert_eq!(s_bins[1].0, 1250);
        assert!(s_bins[0].1 < -90.0);

        let loud: Vec<i16> = (0..8000)
            .map(|i| ((i as f64 * 0.1).sin() * 16000.0) as i16)
            .collect();
        let l_bins = compute_energy_bins_250ms(&loud, 0, 1.0);
        assert_eq!(l_bins.len(), 2);
        assert!(l_bins[0].1 > -12.0);
    }

    #[test]
    fn bgm_envelope_caps_at_32_keypoints_ducks_speech_and_dips_before_impact() {
        let speech = vec![
            (3_000, 6_000),
            (18_000, 24_000),
            (45_000, 52_000),
            (80_000, 90_000),
        ];
        let bg = vec![(3500, -14.0), (19000, -15.0), (46000, -13.0)];
        let (fade_in, fade_out, pts) =
            build_bgm_envelope_curve(120_000, 0, &bg, &speech, "tense", 8.0, Some(60_000));

        assert!(fade_in > 0 && fade_in <= 600);
        assert!(fade_out > 0 && fade_out <= 800);
        assert!(pts.len() <= MAX_GAIN_POINTS);
        assert!(pts.len() >= 6);
        assert!(pts.windows(2).all(|w| w[1].time_ms > w[0].time_ms));

        let eval_at = |t_ms: u64| -> f64 {
            if t_ms <= pts[0].time_ms {
                return pts[0].level;
            }
            if t_ms >= pts.last().unwrap().time_ms {
                return pts.last().unwrap().level;
            }
            for w in pts.windows(2) {
                if t_ms >= w[0].time_ms && t_ms <= w[1].time_ms {
                    let frac = (t_ms - w[0].time_ms) as f64 / (w[1].time_ms - w[0].time_ms) as f64;
                    return w[0].level + (w[1].level - w[0].level) * frac;
                }
            }
            1.0
        };

        // Duck level inside speech (~4.5s) is much quieter than clear recovery (~12s).
        let level_during_speech = eval_at(4_500);
        let level_in_gap = eval_at(12_000);
        assert!(
            level_during_speech < level_in_gap * 0.65,
            "speech={level_during_speech}, gap={level_in_gap}"
        );

        // Pre-impact dip right before 60_000ms (< 60_000ms) stays attenuated below nominal.
        let level_pre_impact = eval_at(59_900);
        assert!(
            level_pre_impact < 0.85,
            "expected pre-impact breath dip < 0.85, got {level_pre_impact}"
        );
    }

    #[test]
    fn dialogue_focus_spans_prefers_subtitles_and_ignores_continuous_ambience() {
        use crate::editor_core::model::{init_project_from_media, AnalysisSummary, MediaAsset, SubtitleCue};

        let mut proj = init_project_from_media(
            Some("对白区间".into()),
            MediaAsset {
                media_id: "m1".into(),
                path: "/tmp/a.mp4".into(),
                duration_ms: 20_000,
                width: 854,
                height: 480,
                fps: 24.0,
                has_audio: true,
                size_bytes: 1024,
                sha256_prefix: "aaaa".into(),
                preview: None,
            },
        );
        // Sparse non_silent_spans (<85%) used when no explicit dialogue exists.
        proj.last_analysis = Some(AnalysisSummary {
            analyzed_at: "2026-12-18T00:00:00Z".into(),
            shots: vec![],
            non_silent_spans: vec![(1_000, 3_000), (8_000, 10_000)],
            measured_lufs: None,
            measured_true_peak_dbtp: None,
            protected_ranges_count: 2,
            safe_waste_count: 0,
            ..Default::default()
        });
        assert_eq!(dialogue_focus_spans(&proj), vec![(1_000, 3_000), (8_000, 10_000)]);

        // Continuous ambient sound (>=85%) ignored when no explicit subtitles exist.
        proj.last_analysis.as_mut().unwrap().non_silent_spans = vec![(0, 20_000)];
        assert!(dialogue_focus_spans(&proj).is_empty());

        // When explicit subtitles exist, preserve exact subtitle gaps regardless of non_silent_spans.
        proj.subtitles.push(SubtitleCue {
            cue_id: "c1".into(),
            start_ms: 2_000,
            end_ms: 4_000,
            text: "第一句".into(),
            role: "dialogue".into(),
            speaker: None,
            typo_hint: None,
        });
        assert_eq!(dialogue_focus_spans(&proj), vec![(2_000, 4_000)]);
    }

    #[test]
    fn p1_cue_sfx_placement_calibration_and_bgm_non_overlap() {
        let (_, peak_w) = cue_sfx_target_peak_dbfs("whoosh_transition");
        let (_, peak_b) = cue_sfx_target_peak_dbfs("高潮重音");
        assert!((peak_w - (-8.5)).abs() < 1e-6);
        assert!((peak_b - (-3.6)).abs() < 1e-6);

        let speech = vec![(500, 1500), (2200, 3500)];
        let reqs = vec![
            CueSfxRequest {
                cue_id: "shift".into(),
                category: "反转".into(),
                at_ms: 1520,
                duration_ms: 200,
                path: None,
                label: None,
                stem_origin: None,
            },
            CueSfxRequest {
                cue_id: "exact".into(),
                category: "whoosh_transition".into(),
                at_ms: 1800,
                duration_ms: 250,
                path: None,
                label: None,
                stem_origin: None,
            },
            CueSfxRequest {
                cue_id: "skip".into(),
                category: "climax_boom".into(),
                at_ms: 900,
                duration_ms: 300,
                path: None,
                label: None,
                stem_origin: None,
            },
        ];
        let placed = plan_cue_sfx_placements(&speech, 4000, &reqs, 350, 120);
        assert!(placed[0].status == "shifted" || placed[0].status == "shortened");
        let s = placed[0].placed_start_ms.unwrap();
        assert!(s >= 1570 && s + placed[0].placed_duration_ms <= 2100);
        assert_eq!(placed[1].status, "placed");
        assert_eq!(placed[2].status, "skipped");

        let cal = calibrate_cue_sfx_gain("whoosh_transition", -1.0, -18.0, Some(-19.0));
        assert!(cal.projected_peak_dbfs <= -1.2);
        assert!(cal.suggested_bed_duck_db <= -1.0 && cal.suggested_bed_duck_db >= -3.0);

        let mut clips = vec![
            crate::editor_core::model::AudioClip {
                clip_id: "b1".into(),
                track_id: "a3".into(),
                label: "B1".into(),
                path: "/tmp/b1.wav".into(),
                start_ms: 0,
                duration_ms: 2500,
                source_in_ms: 0,
                source_duration_ms: 3000,
                speed: 1.0,
                volume: 0.5,
                muted: false,
                locked: false,
                fade_in_ms: 0,
                fade_out_ms: 0,
                gain_points: vec![GainPoint { time_ms: 500, level: 0.1 }],
                subtitle_cue_id: None,
                voice_name: None,
                provider: None,
                stem_origin: None,
                waveform_peaks: Vec::new(),
            },
            crate::editor_core::model::AudioClip {
                clip_id: "b2".into(),
                track_id: "a3".into(),
                label: "B2".into(),
                path: "/tmp/b2.wav".into(),
                start_ms: 2000,
                duration_ms: 2500,
                source_in_ms: 0,
                source_duration_ms: 3000,
                speed: 1.0,
                volume: 0.5,
                muted: false,
                locked: false,
                fade_in_ms: 0,
                fade_out_ms: 0,
                gain_points: Vec::new(),
                subtitle_cue_id: None,
                voice_name: None,
                provider: None,
                stem_origin: None,
                waveform_peaks: Vec::new(),
            },
        ];
        let mix = crate::editor_core::model::AudioMixSettings {
            bgm_seamless_non_overlap: Some(true),
            bgm_fade_in_ms: Some(600),
            bgm_fade_out_ms: Some(700),
            bgm_floor_db: Some(-7.0),
            ..Default::default()
        };
        enforce_bgm_seamless_non_overlap(&mut clips, &mix);
        assert_eq!(clips[0].end_ms(), clips[1].start_ms);
        assert!((500..=800).contains(&clips[0].fade_in_ms));
        assert!((500..=800).contains(&clips[0].fade_out_ms));
        let floor = 10f64.powf(-7.0 / 20.0);
        assert!(clips[0].gain_points[0].level >= floor - 1e-4);
    }
}
