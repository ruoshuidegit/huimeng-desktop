//! 自动配乐结果验收引擎：同时核验时间线规划/编排与最终导出 MP4 实测听感，
//! 明确区分算法执行成功、素材匹配成功、时间线写入成功、声音渲染成功和实际听感验收通过。
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use serde_json::{json, Value};

use super::{
    automix::{compute_energy_bins_250ms, decode_clip_pcm_16k},
    dialogue::Ducking,
    draft::merge_intervals,
    ffmpeg::FfmpegTools,
    model::{effective_audio_track_state, ProjectFile},
    story_music::{self, MusicDensity, SoundRole},
};

#[derive(Debug, Clone)]
pub struct MusicAuditAnomaly {
    pub code: &'static str,
    pub severity: &'static str, // "error" | "warning"
    pub message: String,
}

impl MusicAuditAnomaly {
    fn err(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            severity: "error",
            message: message.into(),
        }
    }

    fn warn(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            severity: "warning",
            message: message.into(),
        }
    }

    fn to_json(&self) -> Value {
        json!({
            "code": self.code,
            "severity": self.severity,
            "message": self.message
        })
    }
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn parse_clip_role_and_profile(stem_origin: Option<&str>, label: &str) -> (SoundRole, Option<String>) {
    if let Some(raw) = stem_origin {
        if let Some(rest) = raw.strip_prefix("diegetic_music:") {
            return (SoundRole::DiegeticMusic, Some(rest.to_string()));
        }
        if raw == "diegetic_music" {
            return (SoundRole::DiegeticMusic, None);
        }
        if let Some(rest) = raw.strip_prefix("dramatic_bgm:") {
            return (SoundRole::DramaticBgm, Some(rest.to_string()));
        }
        if raw == "dramatic_bgm" {
            return (SoundRole::DramaticBgm, None);
        }
    }
    if story_music::looks_like_diegetic_track_name(label) {
        (SoundRole::DiegeticMusic, None)
    } else {
        (SoundRole::DramaticBgm, None)
    }
}

fn clip_mean_envelope_gain(clip: &super::model::AudioClip) -> f64 {
    if clip.gain_points.is_empty() {
        return 1.0;
    }
    let sum: f64 = clip.gain_points.iter().map(|p| p.level.clamp(0.0, 2.0)).sum();
    (sum / clip.gain_points.len() as f64).clamp(0.0, 2.0)
}

fn invert_covered(covered: &[(u64, u64)], total_ms: u64) -> Vec<(u64, u64)> {
    let merged = merge_intervals(
        covered
            .iter()
            .copied()
            .filter(|&(a, b)| b > a && a < total_ms)
            .map(|(a, b)| (a, b.min(total_ms)))
            .collect(),
    );
    let mut gaps = Vec::new();
    let mut cursor = 0u64;
    for (s, e) in merged {
        if s > cursor {
            gaps.push((cursor, s));
        }
        cursor = cursor.max(e);
    }
    if total_ms > cursor {
        gaps.push((cursor, total_ms));
    }
    gaps
}

fn normalized_energy_correlation(a: &[f64], b: &[f64]) -> f64 {
    let n = a.len().min(b.len());
    if n < 6 {
        return 0.0;
    }
    let mean_a = a[..n].iter().sum::<f64>() / n as f64;
    let mean_b = b[..n].iter().sum::<f64>() / n as f64;
    let mut num = 0.0f64;
    let mut den_a = 0.0f64;
    let mut den_b = 0.0f64;
    for i in 0..n {
        let da = a[i] - mean_a;
        let db = b[i] - mean_b;
        num += da * db;
        den_a += da * da;
        den_b += db * db;
    }
    let denom = (den_a * den_b).sqrt();
    if denom < 1e-9 {
        0.0
    } else {
        (num / denom).clamp(-1.0, 1.0)
    }
}

fn verify_rendered_mp4_music(
    tools: &FfmpegTools,
    project: &ProjectFile,
    video_path: &Path,
    active_a3: &[&super::model::AudioClip],
    speech_spans: &[(u64, u64)],
    a3_track_vol: f64,
) -> Option<Value> {
    if !video_path.is_file() {
        return None;
    }
    let total_ms = project.rendered_total_duration_ms().max(project.total_duration_ms());
    if total_ms < 200 {
        return None;
    }
    let rendered_pcm = decode_clip_pcm_16k(tools, video_path, 0, total_ms.min(600_000));
    if rendered_pcm.is_empty() {
        return Some(json!({
            "video_path": dunce::simplified(video_path).display().to_string(),
            "mp4_has_audio": false,
            "bgm_detected_in_mp4": false,
            "bgm_audible_segment_count": 0,
            "bgm_total_segment_count": active_a3.len(),
            "rendered_audible_coverage_ratio": 0.0,
            "detail": "最终 MP4 无法解码出有效音轨"
        }));
    }

    let rendered_bins = compute_energy_bins_250ms(&rendered_pcm, 0, 1.0);
    let mut bin_map: HashMap<u64, f64> = HashMap::with_capacity(rendered_bins.len());
    for &(t, db) in &rendered_bins {
        bin_map.insert(t / 250, db);
    }

    // 计算对白窗（含全片对白与 BGM 叠加对白）与纯 BGM（非对白）窗的平均响度
    let mut speech_dbs = Vec::new();
    let mut speech_in_bgm_dbs = Vec::new();
    let mut bgm_non_speech_dbs = Vec::new();
    let mut uncovered_non_speech_dbs = Vec::new();
    for &(t, db) in &rendered_bins {
        let in_speech = speech_spans.iter().any(|&(a, b)| t + 250 > a && t < b);
        let in_bgm = active_a3.iter().any(|c| t + 250 > c.start_ms && t < c.end_ms());
        if in_speech {
            speech_dbs.push(db);
            if in_bgm {
                speech_in_bgm_dbs.push(db);
            }
        } else if in_bgm {
            bgm_non_speech_dbs.push(db);
        } else {
            uncovered_non_speech_dbs.push(db);
        }
    }
    let mean_opt = |xs: &[f64]| -> Option<f64> {
        if xs.is_empty() {
            None
        } else {
            Some(round2(xs.iter().sum::<f64>() / xs.len() as f64))
        }
    };
    let speech_rms = mean_opt(&speech_dbs);
    let speech_in_bgm_rms = mean_opt(&speech_in_bgm_dbs);
    let bgm_rms = mean_opt(&bgm_non_speech_dbs);
    let uncovered_rms = mean_opt(&uncovered_non_speech_dbs);

    let mut audible_segments = 0usize;
    let mut audible_ms = 0u64;
    let mut segment_checks = Vec::new();

    for clip in active_a3 {
        let dur = clip.duration_ms.min(total_ms.saturating_sub(clip.start_ms));
        if dur < 100 {
            continue;
        }
        let b_start = clip.start_ms / 250;
        let b_end = (clip.start_ms + dur).div_ceil(250);
        let mut mp4_seg_dbs = Vec::new();
        for b in b_start..b_end {
            if let Some(&db) = bin_map.get(&b) {
                mp4_seg_dbs.push(db);
            }
        }
        let seg_mean_db = mean_opt(&mp4_seg_dbs).unwrap_or(-96.0);
        let eff_gain = (clip.volume * a3_track_vol * clip_mean_envelope_gain(clip)).clamp(0.0, 5.0);

        // 读取 BGM 源片段，计算源曲可听度及与成片能量的相关性
        let src_path = Path::new(&clip.path);
        let (src_mean_db, energy_corr) = if src_path.is_file() {
            let src_pcm = decode_clip_pcm_16k(
                tools,
                src_path,
                clip.source_in_ms,
                clip.effective_source_duration_ms().min(30_000),
            );
            if !src_pcm.is_empty() {
                let src_bins = compute_energy_bins_250ms(&src_pcm, 0, eff_gain.max(0.01));
                let src_dbs: Vec<f64> = src_bins.iter().map(|(_, db)| *db).collect();
                let sm = mean_opt(&src_dbs).unwrap_or(-96.0);
                let corr = normalized_energy_correlation(&mp4_seg_dbs, &src_dbs);
                (Some(sm), Some(round3(corr)))
            } else {
                (None, None)
            }
        } else {
            (None, None)
        };

        let expected_bgm_db = src_mean_db.unwrap_or(-32.0);
        // 判定该段配乐在成片中是否实际可听：
        // 1) 渲染成片在该段非静音 (> -46 dBFS)，2) 源曲叠加有效增益本身可听 (> -44 dBFS)，3) 有效增益 > 0.04。
        let seg_audible = eff_gain >= 0.04 && seg_mean_db > -46.0 && expected_bgm_db > -44.0;
        if seg_audible {
            audible_segments += 1;
            audible_ms = audible_ms.saturating_add(dur);
        }
        segment_checks.push(json!({
            "clip_id": clip.clip_id,
            "label": clip.label,
            "start_ms": clip.start_ms,
            "end_ms": clip.start_ms + dur,
            "effective_gain": round3(eff_gain),
            "mp4_mean_dbfs": seg_mean_db,
            "expected_bgm_dbfs": src_mean_db,
            "energy_correlation": energy_corr,
            "audible": seg_audible
        }));
    }

    let rendered_audible_ratio = if total_ms > 0 {
        round3((audible_ms as f64 / total_ms as f64).clamp(0.0, 1.0))
    } else {
        0.0
    };
    let bgm_to_dialogue_db = match (bgm_rms, speech_rms) {
        (Some(b), Some(s)) => Some(round2(b - s)),
        _ => None,
    };
    let ducking_contrast_db = match (bgm_rms, speech_in_bgm_rms) {
        (Some(b), Some(sb)) => Some(round2(b - sb)),
        _ => None,
    };

    Some(json!({
        "video_path": dunce::simplified(video_path).display().to_string(),
        "mp4_has_audio": true,
        "bgm_detected_in_mp4": audible_segments > 0,
        "bgm_audible_segment_count": audible_segments,
        "bgm_total_segment_count": active_a3.len(),
        "rendered_audible_ms": audible_ms,
        "rendered_audible_coverage_ratio": rendered_audible_ratio,
        "mp4_speech_mean_dbfs": speech_rms,
        "mp4_speech_in_bgm_mean_dbfs": speech_in_bgm_rms,
        "mp4_bgm_window_mean_dbfs": bgm_rms,
        "mp4_uncovered_mean_dbfs": uncovered_rms,
        "bgm_to_dialogue_db_delta": bgm_to_dialogue_db,
        "mp4_ducking_contrast_db": ducking_contrast_db,
        "segments": segment_checks
    }))
}

#[derive(Debug, Clone, Copy, Default)]
pub struct AuditOptions {
    /// 预览模式（如 `music.plan`）：尚未写入真实时间线，也不核验陈旧成片
    pub is_preview: bool,
    /// 忽略工程历史 `last_render`（如刚重新编排 A3、尚未重新导出成片时）
    pub ignore_last_render: bool,
}

/// 对当前工程的时间线（以及可选最终导出 MP4）执行完整自动配乐验收审计。
pub fn audit_project(
    project: &ProjectFile,
    tools: Option<&FfmpegTools>,
    video_path: Option<&Path>,
    density_override: Option<&str>,
) -> Value {
    audit_project_with_options(
        project,
        tools,
        video_path,
        density_override,
        AuditOptions::default(),
    )
}

pub fn audit_project_with_options(
    project: &ProjectFile,
    tools: Option<&FfmpegTools>,
    video_path: Option<&Path>,
    density_override: Option<&str>,
    opts: AuditOptions,
) -> Value {
    let total_ms = project.total_duration_ms();
    let density = MusicDensity::resolve(
        density_override,
        project.audio_mix.music_density.as_deref(),
        super::script_context::current(project),
    );
    let (target_min, target_max) = density.coverage_band(super::script_context::current(project));

    let (a3_muted, a3_vol, _) = effective_audio_track_state(project, "a3");
    let active_a3: Vec<&super::model::AudioClip> = project
        .audio_clips
        .iter()
        .filter(|c| c.track_id == "a3" && !c.muted && c.duration_ms > 0 && c.volume > 0.001)
        .collect();

    let mut all_bgm_spans: Vec<(u64, u64)> = Vec::new();
    let mut audible_bgm_spans: Vec<(u64, u64)> = Vec::new();
    let mut diegetic_spans: Vec<(u64, u64)> = Vec::new();
    let mut dramatic_spans: Vec<(u64, u64)> = Vec::new();
    let mut unique_tracks: HashSet<String> = HashSet::new();
    let mut unique_moods: HashSet<String> = HashSet::new();
    let mut track_reuse_map: BTreeMap<String, (String, usize, u64, HashSet<String>)> = BTreeMap::new();

    for clip in &active_a3 {
        let s = clip.start_ms.min(total_ms);
        let e = clip.end_ms().min(total_ms);
        if e <= s {
            continue;
        }
        all_bgm_spans.push((s, e));
        let eff_gain = if a3_muted {
            0.0
        } else {
            clip.volume * a3_vol * clip_mean_envelope_gain(clip)
        };
        if eff_gain >= 0.04 {
            audible_bgm_spans.push((s, e));
        }
        let (role, maybe_prof) = parse_clip_role_and_profile(clip.stem_origin.as_deref(), &clip.label);
        match role {
            SoundRole::DiegeticMusic => diegetic_spans.push((s, e)),
            _ => dramatic_spans.push((s, e)),
        }
        let profile_tag = maybe_prof.unwrap_or_else(|| {
            story_music::infer(project, s, e).profile.id.to_string()
        });
        if profile_tag != "silence" {
            unique_moods.insert(profile_tag.clone());
        }
        let track_key = if !clip.path.trim().is_empty() {
            clip.path.clone()
        } else {
            clip.label.clone()
        };
        unique_tracks.insert(track_key.clone());
        let entry = track_reuse_map
            .entry(track_key)
            .or_insert_with(|| (clip.label.clone(), 0, 0, HashSet::new()));
        entry.1 += 1;
        entry.2 = entry.2.saturating_add(e - s);
        entry.3.insert(profile_tag);
    }

    let merged_bgm = merge_intervals(all_bgm_spans);
    let merged_audible = merge_intervals(audible_bgm_spans);
    let merged_diegetic = merge_intervals(diegetic_spans);
    let merged_dramatic = merge_intervals(dramatic_spans);

    let bgm_covered_ms: u64 = merged_bgm.iter().map(|(a, b)| b - a).sum();
    let audible_bgm_ms: u64 = merged_audible.iter().map(|(a, b)| b - a).sum();
    let diegetic_ms: u64 = merged_diegetic.iter().map(|(a, b)| b - a).sum();
    let dramatic_ms: u64 = merged_dramatic.iter().map(|(a, b)| b - a).sum();

    let bgm_coverage_ratio = if total_ms > 0 {
        round3(bgm_covered_ms as f64 / total_ms as f64)
    } else {
        0.0
    };
    let audible_coverage_ratio = if total_ms > 0 {
        round3(audible_bgm_ms as f64 / total_ms as f64)
    } else {
        0.0
    };
    let diegetic_coverage_ratio = if total_ms > 0 {
        round3(diegetic_ms as f64 / total_ms as f64)
    } else {
        0.0
    };
    let dramatic_coverage_ratio = if total_ms > 0 {
        round3(dramatic_ms as f64 / total_ms as f64)
    } else {
        0.0
    };

    let uncovered_raw = invert_covered(&merged_bgm, total_ms);
    let longest_uncovered_ms = uncovered_raw
        .iter()
        .map(|(a, b)| b.saturating_sub(*a))
        .max()
        .unwrap_or(0);
    let uncovered_spans: Vec<Value> = uncovered_raw
        .iter()
        .filter(|(a, b)| b.saturating_sub(*a) >= 500)
        .map(|&(a, b)| {
            json!({
                "start_ms": a,
                "end_ms": b,
                "duration_ms": b - a
            })
        })
        .collect();

    // 分析剧本节点与强冲突未配乐连段
    let mut total_nodes = 0usize;
    let mut silence_nodes = 0usize;
    let mut unjustified_silence_nodes: Vec<String> = Vec::new();
    let mut max_consec_high_conflict_unscored = 0usize;
    let mut cur_consec_high_conflict_unscored = 0usize;
    let mut distinct_script_moods: HashSet<String> = HashSet::new();

    if let Some(ctx) = super::script_context::current(project) {
        let anchors = ctx.anchors(project);
        total_nodes = anchors.len();
        for (i, &(s, sc)) in anchors.iter().enumerate() {
            let e = anchors.get(i + 1).map_or(total_ms, |v| v.0);
            let dir = sc.direction.as_ref();
            let raw_prof = dir.map(|d| d.music_profile.as_str()).unwrap_or("silence");
            let has_bgm_here = merged_bgm.iter().any(|&(bs, be)| bs < e && be > s);
            if !has_bgm_here {
                silence_nodes += 1;
            }
            if raw_prof == "silence" && !has_bgm_here {
                let is_intentional_pause = dir.is_some_and(|d| {
                    let has_reason = d
                        .silence_reason
                        .as_deref()
                        .is_some_and(|r| !r.trim().is_empty() && r.trim() != "无需留白");
                    d.preserve_pause
                        && (matches!(d.silence_kind.as_deref(), Some("full_silence" | "no_bgm"))
                            || has_reason)
                });
                let verdict = story_music::assess_silence_justification(sc, dir);
                if !is_intentional_pause && verdict == story_music::SilenceVerdict::UnjustifiedMixExcuse {
                    unjustified_silence_nodes.push(sc.title.clone());
                }
            }
            let inferred = story_music::infer_scene_emotion_profile(project, sc, s, e);
            if inferred.profile.id != "silence" {
                distinct_script_moods.insert(inferred.profile.id.to_string());
            }
            let high_conflict = inferred.intensity_ref >= 55
                || matches!(
                    inferred.profile.id,
                    "ambush" | "chase" | "reversal" | "standoff" | "vigilance" | "suspense"
                );
            if high_conflict && !has_bgm_here {
                cur_consec_high_conflict_unscored += 1;
                max_consec_high_conflict_unscored =
                    max_consec_high_conflict_unscored.max(cur_consec_high_conflict_unscored);
            } else {
                cur_consec_high_conflict_unscored = 0;
            }
        }
    } else if let Some(sp) = &project.score_plan {
        total_nodes = sp.cues.len();
        for cue in &sp.cues {
            if matches!(cue.action.as_str(), "silence" | "keep" | "focus") {
                silence_nodes += 1;
            }
        }
    }
    let silence_node_ratio = if total_nodes > 0 {
        round3(silence_nodes as f64 / total_nodes as f64)
    } else {
        0.0
    };

    // 评估对白闪避与是否过度压制
    let duck_opt = tools.and_then(|t| Ducking::analyze(project, t).ok());
    let speech_spans: Vec<(u64, u64)> = match &duck_opt {
        Some(d) => d.spans.clone(),
        None => super::automix::dialogue_focus_spans(project),
    };
    let system_spans = super::dialogue::detect_system_broadcast_spans(project);
    let mut ducked_in_bgm_ms = 0u64;
    if project.audio_mix.music_duck && bgm_covered_ms > 0 {
        let all_voice = merge_intervals(
            speech_spans
                .iter()
                .chain(system_spans.iter())
                .copied()
                .collect(),
        );
        for &(bs, be) in &merged_bgm {
            for &(vs, ve) in &all_voice {
                let lo = bs.max(vs);
                let hi = be.min(ve);
                if hi > lo {
                    ducked_in_bgm_ms = ducked_in_bgm_ms.saturating_add(hi - lo);
                }
            }
        }
    }
    let ducked_ratio_in_bgm = if bgm_covered_ms > 0 {
        round3((ducked_in_bgm_ms as f64 / bgm_covered_ms as f64).clamp(0.0, 1.0))
    } else {
        0.0
    };
    let mean_clip_env = if active_a3.is_empty() {
        1.0
    } else {
        round3(
            active_a3.iter().map(|c| clip_mean_envelope_gain(c)).sum::<f64>()
                / active_a3.len() as f64,
        )
    };
    let ducking_active = project.audio_mix.music_duck && (!speech_spans.is_empty() || !system_spans.is_empty());

    // 如提供了导出 MP4 路径（或非预览且允许沿用最近导出文件），实测验证成片音轨
    let resolved_video = video_path.map(Path::to_path_buf).or_else(|| {
        if opts.is_preview || opts.ignore_last_render {
            None
        } else {
            project
                .last_render
                .as_ref()
                .map(|r| std::path::PathBuf::from(&r.output_path))
                .filter(|p| p.is_file())
        }
    });
    let mp4_verification = match (tools, resolved_video.as_deref()) {
        (Some(t), Some(vp)) => verify_rendered_mp4_music(t, project, vp, &active_a3, &speech_spans, a3_vol),
        _ => None,
    };

    // 8 类异常触发器
    let mut anomalies: Vec<MusicAuditAnomaly> = Vec::new();
    let score_plan_exists = project.score_plan.as_ref().is_some_and(|sp| !sp.cues.is_empty());

    // 异常 8：自动配乐标记/规划存在，但有效音乐片段为零
    if active_a3.is_empty() || bgm_covered_ms == 0 {
        anomalies.push(MusicAuditAnomaly::err(
            "ZERO_EFFECTIVE_BGM",
            "时间线 A3 有效配乐片段为零（无任何可听配乐落轨）",
        ));
    }

    // 异常 1：覆盖率低于当前密度档位合理范围
    if density != MusicDensity::DiegeticOnly && audible_coverage_ratio < target_min {
        anomalies.push(MusicAuditAnomaly::err(
            "COVERAGE_BELOW_TARGET",
            format!(
                "当前为「{}」模式（建议覆盖率 {:.0}%–{:.0}%），但实际有效可听配乐覆盖率仅 {:.1}%（最长无配乐区间 {:.1}s）",
                density.label_cn(),
                target_min * 100.0,
                target_max * 100.0,
                audible_coverage_ratio * 100.0,
                longest_uncovered_ms as f64 / 1000.0
            ),
        ));
    }

    // 异常 2：大量剧情节点被设为 silence（克制档位允许最多 70% 节点留白，标准/高密/自适应档位阈值 45%）
    let silence_ratio_threshold = match density {
        MusicDensity::Restrained => 0.72,
        _ => 0.45,
    };
    let max_unjustified_allowed = match density {
        MusicDensity::Restrained => total_nodes / 2 + 1,
        _ => 1,
    };
    if density != MusicDensity::DiegeticOnly
        && total_nodes >= 4
        && (silence_node_ratio >= silence_ratio_threshold
            || unjustified_silence_nodes.len() > max_unjustified_allowed)
    {
        let msg = format!(
            "共 {} 个剧情节点中有 {} 个无配乐（占比 {:.0}%，含 {} 处无正当戏剧理由的静音节点）",
            total_nodes,
            silence_nodes,
            silence_node_ratio * 100.0,
            unjustified_silence_nodes.len()
        );
        if audible_coverage_ratio < target_min {
            anomalies.push(MusicAuditAnomaly::err("EXCESSIVE_SILENCE_NODES", msg));
        } else if !unjustified_silence_nodes.is_empty() {
            anomalies.push(MusicAuditAnomaly::warn("EXCESSIVE_SILENCE_NODES", msg));
        }
    }

    // 异常 3：多个强冲突场景连续没有情绪配乐（克制档位允许最多连续 2 处留白以换取重点突击）
    let conflict_gap_limit = match density {
        MusicDensity::Restrained => 3,
        _ => 2,
    };
    if density != MusicDensity::DiegeticOnly && max_consec_high_conflict_unscored >= conflict_gap_limit {
        anomalies.push(MusicAuditAnomaly::err(
            "HIGH_CONFLICT_UNSCORED",
            format!("存在连续 {max_consec_high_conflict_unscored} 个强冲突/高悬念/反转场景完全缺少情绪配乐"),
        ));
    }

    // 异常 4：音乐轨存在但最终成片听不到
    if !active_a3.is_empty() {
        if a3_muted || a3_vol <= 0.01 || audible_bgm_ms == 0 {
            anomalies.push(MusicAuditAnomaly::err(
                "BGM_INAUDIBLE_IN_MP4",
                "A3 轨道存在配乐片段，但轨道静音或有效增益过低导致听不到配乐",
            ));
        } else if let Some(ref mp4) = mp4_verification {
            let detected = mp4["bgm_detected_in_mp4"].as_bool().unwrap_or(false);
            let audible_segs = mp4["bgm_audible_segment_count"].as_u64().unwrap_or(0);
            if !detected || audible_segs == 0 {
                anomalies.push(MusicAuditAnomaly::err(
                    "BGM_INAUDIBLE_IN_MP4",
                    "时间线存在 A3 配乐，但最终导出 MP4 实测听不到有效背景音乐",
                ));
            }
        }
    }

    // 异常 5：音乐被全程过度闪避或包络被环境噪压死
    if !active_a3.is_empty() && (ducked_ratio_in_bgm >= 0.85 || mean_clip_env < 0.35) {
        anomalies.push(MusicAuditAnomaly::warn(
            "BGM_OVER_DUCKED",
            format!(
                "配乐疑似被过度压低（闪避占比 {:.0}%，平均包络增益 {:.2}），请检查是否受持续环境声影响",
                ducked_ratio_in_bgm * 100.0,
                mean_clip_env
            ),
        ));
    }

    // 异常 6：所有不同情绪使用同一首音乐
    let expected_multi_mood = distinct_script_moods.len() >= 2 || unique_moods.len() >= 2;
    if unique_tracks.len() == 1 && active_a3.len() >= 2 && expected_multi_mood && density != MusicDensity::DiegeticOnly {
        anomalies.push(MusicAuditAnomaly::err(
            "SINGLE_TRACK_MONOTONY",
            format!(
                "本集存在 {} 种不同情绪，但全部 {} 段配乐均强行使用同一首曲目",
                distinct_script_moods.len().max(unique_moods.len()),
                active_a3.len()
            ),
        ));
    }

    // 异常 7：非仅剧情内音乐模式下，只生成了剧情内音乐，没有剧情背景配乐 BGM
    if density != MusicDensity::DiegeticOnly && diegetic_ms > 0 && dramatic_ms == 0 {
        anomalies.push(MusicAuditAnomaly::err(
            "DIEGETIC_ONLY_WITHOUT_DRAMATIC_BGM",
            "仅存在剧情内音乐（如车载舞曲），完全缺失剧情背景情绪配乐 BGM",
        ));
    }

    // 原视频疑似自带音乐冲突检查（仅对未做包络让位的剧情 BGM 告警）
    let original_music_spans = project
        .last_analysis
        .as_ref()
        .and_then(|a| a.audio_classification.as_ref())
        .filter(|c| c.original_music_suspected)
        .map(|c| c.original_music_spans.as_slice())
        .unwrap_or(&[]);
    if !original_music_spans.is_empty() && !project.audio_mix.mute_original_audio {
        let unmitigated_conflict = active_a3.iter().any(|c| {
            let (role, _) = parse_clip_role_and_profile(c.stem_origin.as_deref(), &c.label);
            role == SoundRole::DramaticBgm
                && c.gain_points.is_empty()
                && original_music_spans
                    .iter()
                    .any(|&(os, oe)| oe > c.start_ms && os < c.end_ms())
        });
        if unmitigated_conflict {
            anomalies.push(MusicAuditAnomaly::warn(
                "ORIGINAL_MUSIC_CONFLICT",
                format!(
                    "原视频检测到 {} 段疑似自带背景音乐并与 A3 剧情配乐重叠，建议启用自动避让包络或先分离人声/伴奏",
                    original_music_spans.len()
                ),
            ));
        }
    }

    let has_error_anomaly = anomalies.iter().any(|a| a.severity == "error");
    let algorithm_ok = score_plan_exists || !active_a3.is_empty();
    let asset_match_ok = !active_a3.is_empty()
        && active_a3.iter().all(|c| !c.path.trim().is_empty())
        && !anomalies.iter().any(|a| a.code == "SINGLE_TRACK_MONOTONY");
    let timeline_written_ok = !opts.is_preview && !active_a3.is_empty() && !a3_muted && audible_bgm_ms > 0;
    let audio_rendered_ok = if opts.is_preview {
        None
    } else {
        mp4_verification.as_ref().map(|m| {
            m["mp4_has_audio"].as_bool().unwrap_or(false)
                && m["bgm_detected_in_mp4"].as_bool().unwrap_or(false)
        })
    };
    let plan_quality_ok = !active_a3.is_empty() && !a3_muted && audible_bgm_ms > 0 && !has_error_anomaly;
    let listening_audit_passed = !opts.is_preview
        && timeline_written_ok
        && !has_error_anomaly
        && audio_rendered_ok.unwrap_or(true);
    let overall_passed = if opts.is_preview {
        plan_quality_ok
    } else {
        listening_audit_passed
    };

    let track_reuse: Vec<Value> = track_reuse_map
        .into_iter()
        .map(|(path, (name, count, ms, profs))| {
            let mut ps: Vec<String> = profs.into_iter().collect();
            ps.sort();
            json!({
                "name": name,
                "path": path,
                "clip_count": count,
                "total_ms": ms,
                "profiles": ps
            })
        })
        .collect();

    let mut recommendations = Vec::new();
    if has_error_anomaly {
        recommendations.push("建议重新执行自动配乐规划与编排（hm-edit music arrange --density standard --confirm），并确保共享情绪曲库可用".to_string());
    }
    if anomalies.iter().any(|a| a.code == "EXCESSIVE_SILENCE_NODES") {
        recommendations.push("请复核剧本分析中的 silence 节点：雨声、引擎、动作音效与普通对白应由混音和闪避处理，不得整段设为静音".to_string());
    }
    if anomalies.iter().any(|a| a.code == "SINGLE_TRACK_MONOTONY") {
        recommendations.push("请引入多种情绪曲目（悬疑、惊悚、追击、反转、抒情等），不要把剧情内舞曲复用到所有冲突场景".to_string());
    }

    json!({
        "total_duration_ms": total_ms,
        "music_density": density.as_str(),
        "music_density_label": density.label_cn(),
        "target_coverage_range": [target_min, target_max],
        "bgm_covered_ms": bgm_covered_ms,
        "bgm_coverage_ratio": bgm_coverage_ratio,
        "audible_bgm_covered_ms": audible_bgm_ms,
        "audible_bgm_coverage_ratio": audible_coverage_ratio,
        "diegetic_covered_ms": diegetic_ms,
        "diegetic_coverage_ratio": diegetic_coverage_ratio,
        "dramatic_bgm_covered_ms": dramatic_ms,
        "dramatic_bgm_coverage_ratio": dramatic_coverage_ratio,
        "uncovered_spans": uncovered_spans,
        "longest_uncovered_ms": longest_uncovered_ms,
        "bgm_clip_count": active_a3.len(),
        "unique_track_count": unique_tracks.len(),
        "unique_mood_count": unique_moods.len(),
        "track_reuse": track_reuse,
        "total_node_count": total_nodes,
        "silence_node_count": silence_nodes,
        "silence_node_ratio": silence_node_ratio,
        "unjustified_silence_nodes": unjustified_silence_nodes,
        "consecutive_high_conflict_unscored": max_consec_high_conflict_unscored,
        "ducking": {
            "enabled": project.audio_mix.music_duck,
            "active": ducking_active,
            "duck_db": project.audio_mix.music_duck_db,
            "release_ms": project.audio_mix.music_release_ms,
            "speech_span_count": speech_spans.len(),
            "system_broadcast_span_count": system_spans.len(),
            "ducked_ratio_in_bgm": ducked_ratio_in_bgm,
            "mean_envelope_gain": mean_clip_env,
            "bgm_volume": a3_vol,
            "original_volume": project.audio_mix.original_volume
        },
        "mp4_verification": mp4_verification,
        "anomalies": anomalies.iter().map(MusicAuditAnomaly::to_json).collect::<Vec<_>>(),
        "stage_status": {
            "algorithm_ok": algorithm_ok,
            "asset_match_ok": asset_match_ok,
            "timeline_written_ok": timeline_written_ok,
            "audio_rendered_ok": audio_rendered_ok,
            "listening_audit_passed": listening_audit_passed
        },
        "passed": overall_passed,
        "needs_reevaluation": !overall_passed,
        "recommendations": recommendations
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::editor_core::model::{init_project_from_media, AudioClip, MediaAsset};
    use crate::editor_core::script_context::{SceneDirection, ScriptContext, ScriptScene};

    fn make_test_project(dur_ms: u64) -> ProjectFile {
        init_project_from_media(
            Some("验收测试".into()),
            MediaAsset {
                media_id: "m1".into(),
                path: "/tmp/demo.mp4".into(),
                duration_ms: dur_ms,
                width: 1280,
                height: 720,
                fps: 24.0,
                has_audio: true,
                size_bytes: 0,
                sha256_prefix: "demo".into(),
                preview: None,
            },
        )
    }

    #[test]
    fn audit_catches_over_silenced_diegetic_only_episode() {
        let mut p = make_test_project(190_000);
        let mk = |pos, title: &str, mood: &str, prof: &str, intensity, reason: &str| ScriptScene {
            title: title.into(),
            mood: mood.into(),
            position: pos,
            cue_id: None,
            scene_position: None,
            location: None,
            time_of_day: None,
            direction: Some(SceneDirection {
                beat: title.into(),
                intent: title.into(),
                pace: "natural".into(),
                edit_hint: reason.into(),
                preserve_pause: prof == "silence",
                music_profile: prof.into(),
                intensity,
                music_reason: reason.into(),
                ..Default::default()
            }),
        };
        p.script_context = Some(ScriptContext {
            source_name: "test".into(),
            analysis_source: "codex".into(),
            episode_arc: "悬疑".into(),
            edit_genre: "suspense".into(),
            recommended_pack: "suspense_noir".into(),
            genre: "悬疑惊悚".into(),
            era: "当代".into(),
            style: "写实".into(),
            tone: "紧张".into(),
            palette: "低频".into(),
            synopsis: "测试".into(),
            pace: "fast".into(),
            characters: vec!["主角".into()],
            cast: vec![],
            scenes: vec![
                mk(0, "片头冲阵", "张扬", "lively", 88, "车载舞曲"),
                mk(1200, "雨夜回忆", "转冷", "silence", 0, "保留雨声和内心旁白，避免音乐遮住说话声"),
                mk(2500, "怪影袭击", "紧张", "silence", 0, "用雨声、金属摩擦与尖叫推动切点"),
                mk(5000, "亮刀抢车", "反转", "silence", 0, "突出钥匙、刀掉落和门锁响声"),
                mk(7000, "音响起舞", "诙谐", "lively", 92, "车载音响开启"),
                mk(8500, "结尾悬念", "不安", "silence", 0, "只留脚步声与呼吸"),
            ],
        });
        p.audio_clips.push(AudioClip {
            clip_id: "c1".into(),
            track_id: "a3".into(),
            label: "车载舞曲".into(),
            path: "/tmp/drive.wav".into(),
            start_ms: 0,
            duration_ms: 21_000,
            source_in_ms: 0,
            source_duration_ms: 24_000,
            speed: 1.0,
            volume: 0.85,
            muted: false,
            locked: false,
            fade_in_ms: 300,
            fade_out_ms: 300,
            gain_points: vec![],
            subtitle_cue_id: None,
            voice_name: None,
            provider: Some("local_story_match".into()),
            stem_origin: Some("diegetic_music:lively".into()),
            waveform_peaks: vec![],
        });
        p.audio_clips.push(AudioClip {
            clip_id: "c2".into(),
            track_id: "a3".into(),
            label: "车载舞曲".into(),
            path: "/tmp/drive.wav".into(),
            start_ms: 133_000,
            duration_ms: 13_000,
            source_in_ms: 5_000,
            source_duration_ms: 24_000,
            speed: 1.0,
            volume: 0.85,
            muted: false,
            locked: false,
            fade_in_ms: 100,
            fade_out_ms: 300,
            gain_points: vec![],
            subtitle_cue_id: None,
            voice_name: None,
            provider: Some("local_story_match".into()),
            stem_origin: Some("diegetic_music:lively".into()),
            waveform_peaks: vec![],
        });

        let report = audit_project(&p, None, None, Some("standard"));
        assert_eq!(report["passed"], false);
        assert_eq!(report["needs_reevaluation"], true);
        let codes: HashSet<&str> = report["anomalies"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|a| a["code"].as_str())
            .collect();
        assert!(codes.contains("COVERAGE_BELOW_TARGET"));
        assert!(codes.contains("EXCESSIVE_SILENCE_NODES"));
        assert!(codes.contains("HIGH_CONFLICT_UNSCORED"));
        assert!(codes.contains("DIEGETIC_ONLY_WITHOUT_DRAMATIC_BGM"));
        assert!(codes.contains("SINGLE_TRACK_MONOTONY"));
        assert_eq!(report["stage_status"]["timeline_written_ok"], true);
        assert_eq!(report["stage_status"]["listening_audit_passed"], false);
    }

    #[test]
    fn audit_passes_balanced_diverse_dramatic_episode() {
        let mut p = make_test_project(100_000);
        p.audio_mix.bgm_volume = 0.65;
        let clips = [
            ("c1", "车载舞曲", "/lib/drive.wav", 0, 18_000, "diegetic_music:lively"),
            ("c2", "暗黑悬疑低鸣", "/lib/mystery.mp3", 18_000, 22_000, "dramatic_bgm:suspense"),
            ("c3", "高燃动作追击", "/lib/action.mp3", 48_000, 20_000, "dramatic_bgm:chase"),
            ("c4", "反转蓄力张力", "/lib/reversal.mp3", 68_000, 14_000, "dramatic_bgm:reversal"),
        ];
        for (id, lbl, path, s, d, orig) in clips {
            p.audio_clips.push(AudioClip {
                clip_id: id.into(),
                track_id: "a3".into(),
                label: lbl.into(),
                path: path.into(),
                start_ms: s,
                duration_ms: d,
                source_in_ms: 0,
                source_duration_ms: 30_000,
                speed: 1.0,
                volume: 0.78,
                muted: false,
                locked: false,
                fade_in_ms: 300,
                fade_out_ms: 400,
                gain_points: vec![],
                subtitle_cue_id: None,
                voice_name: None,
                provider: Some("local_story_match".into()),
                stem_origin: Some(orig.into()),
                waveform_peaks: vec![],
            });
        }
        let report = audit_project(&p, None, None, Some("standard"));
        assert_eq!(report["passed"], true, "report: {report}");
        assert_eq!(report["unique_track_count"], 4);
        assert_eq!(report["stage_status"]["listening_audit_passed"], true);
    }
}
