//! 桌面一键精剪。只提交待审草案，时间线写入由用户确认后的草案事务完成。
use super::codex_cut::{self, Review};
use super::dialogue::Ducking;
use super::draft::{merge_intervals, overlaps_speech, propose_draft};
use super::ffmpeg::{
    analyze_project_media, compute_sha256_prefix, resolve_ffmpeg_tools, FfmpegTools,
};
use super::model::{EditOp, EditorError, ProjectFile, TrackClip, MAX_TRACK_CLIPS};
use super::speed_media::{self, Motion};
use super::speed_policy::{
    is_aggressive_removable_text, is_conservative, is_dragging_text, is_landscape_16_9,
    plan_speeds_for_frame, SpeedShot, SpeedStrategy,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::Path;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SmartDecision {
    pub clip_id: String,
    pub start_ms: u64,
    pub end_ms: u64,
    pub duration_ms: u64,
    pub preset: String,
    pub points: Vec<(u64, f64)>,
    pub reason: String,
    pub emotion: String,
    pub action: String,
    pub interpolated: bool,
    pub rendered_media_id: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Removal {
    pub start_ms: u64,
    pub end_ms: u64,
    pub reason: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SmartPlan {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_key: Option<String>,
    pub story: String,
    pub mode: String,
    #[serde(default, skip_serializing_if = "is_conservative")]
    pub trim_aggressiveness: String,
    pub before_ms: u64,
    pub duration_ms: u64,
    pub analysis_input: String,
    pub decisions: Vec<SmartDecision>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub intro_cards: Vec<super::cast_intro::Intro>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scene_cards: Vec<super::cast_intro::SceneCard>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub auto_subtitles: Vec<super::model::SubtitleCue>,
    pub removals: Vec<Removal>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone)]
struct Window {
    clip: TrackClip,
    start: u64,
    end: u64,
    protected: bool,
    dialogue: bool,
    dubbed: bool,
}
// 只在本次草案内共享。取材起止变化后按新窗口测量，重复使用的源段只解码一次。
type MotionSamples = HashMap<(String, u64, u64), Option<Motion>>;

impl Window {
    fn needs_motion(&self, strategy: &SpeedStrategy) -> bool {
        (strategy.is_aggressive() || (strategy.mode != "off" && strategy.intensity > 0))
            && !self.protected
            && !self.dubbed
            && !(strategy.protect_dialogue && self.dialogue)
            && self.end - self.start >= 500
            && self.source_at(self.end) - self.source_at(self.start) >= 500
    }

    fn motion(
        &self,
        samples: &mut MotionSamples,
        measure: impl FnOnce(u64, u64) -> Option<Motion>,
    ) -> Option<Motion> {
        let start = self.source_at(self.start);
        let len = self.source_at(self.end) - start;
        samples
            .entry((self.clip.media_id.clone(), start, len))
            .or_insert_with(|| measure(start, len))
            .clone()
    }

    fn source_at(&self, t: u64) -> u64 {
        self.clip.source_in_ms + ((t - self.clip.start_ms) as f64 * self.clip.speed).round() as u64
    }
}
fn overlaps(a: u64, b: u64, c: u64, d: u64) -> bool {
    a < d && c < b
}

fn windows(
    project: &ProjectFile,
    strategy: &SpeedStrategy,
    voices: &[(u64, u64)],
) -> Result<Vec<Window>, EditorError> {
    let track = project
        .primary_video_track()
        .ok_or_else(|| EditorError::invalid_input("工程缺少视频主轨"))?;
    if track.locked {
        return Err(EditorError::locked_target("主轨已锁定，请先解锁"));
    }
    let mut clips = track.clips.clone();
    clips.sort_by_key(|c| c.start_ms);
    if clips.is_empty()
        || clips.windows(2).any(|p| p[0].end_ms() > p[1].start_ms)
        || clips
            .iter()
            .any(|c| c.duration_ms < 40 || !(0.25..=4.).contains(&c.speed))
    {
        return Err(EditorError::invalid_input(
            "请确认主轨包含可用且不重叠的视频",
        ));
    }
    if strategy
        .exclude_clip_ids
        .iter()
        .any(|id| !clips.iter().any(|c| c.clip_id == *id))
    {
        return Err(EditorError::invalid_input("排除的画面已变化，请重新选择"));
    }
    let freeze_until = clips
        .iter()
        .filter(|c| c.locked)
        .map(TrackClip::end_ms)
        .chain(
            project
                .audio_clips
                .iter()
                .filter(|c| c.locked && c.track_id != "a3")
                .map(|c| c.end_ms()),
        )
        .max()
        .unwrap_or(0);
    let mut result = Vec::new();
    let shots = &project.last_analysis.as_ref().unwrap().shots;
    for clip in clips {
        let protected = clip.start_ms < freeze_until
            || strategy.exclude_clip_ids.contains(&clip.clip_id)
            || (strategy.protect_manual
                && (clip.speed != 1. || clip.media_id.starts_with("speed_")));
        let mut left = clip.start_ms;
        let mut ends = Vec::new();
        if !protected {
            for shot in shots {
                // 分镜只标识视觉边界，跨镜台词仍保护两侧。应用时会合并连续的原速区间，
                // 不为分析而在同一句对白里新增声音切口。
                if shot.end_ms >= left + 160 && shot.end_ms + 160 <= clip.end_ms() {
                    ends.push(shot.end_ms);
                    left = shot.end_ms;
                }
            }
        }
        ends.push(clip.end_ms());
        left = clip.start_ms;
        let mut bounded = Vec::new();
        for right in ends {
            while right - left > 60_000 {
                left += (right - left).min(120_000) / 2;
                bounded.push(left);
            }
            bounded.push(right);
            left = right;
        }
        left = clip.start_ms;
        for right in bounded {
            let dialogue = voices.iter().any(|&(a, b)| overlaps(left, right, a, b));
            result.push(Window {
                clip: clip.clone(),
                start: left,
                end: right,
                protected,
                dialogue,
                dubbed: project
                    .audio_clips
                    .iter()
                    .any(|a| a.track_id == "a2" && overlaps(a.start_ms, a.end_ms(), left, right)),
            });
            left = right;
        }
    }
    Ok(result)
}

fn safe_removals(
    project: &ProjectFile,
    strategy: &SpeedStrategy,
    clips: &[Window],
    review: &Review,
    voices: &[(u64, u64)],
    motions: &[Option<Motion>],
) -> (Vec<Removal>, Vec<String>) {
    if !strategy.is_aggressive() {
        let mut valid = Vec::new();
        for &i in &review.remove {
            let Some(item) = project.findings.get(i) else {
                continue;
            };
            let (a, b) = (item.start_ms, item.end_ms);
            if !item.safe_to_trim
                || item.in_speech
                || b <= a
                || overlaps_speech(project, a, b)
                || project
                    .audio_clips
                    .iter()
                    .any(|c| c.track_id != "a3" && overlaps(a, b, c.start_ms, c.end_ms()))
            {
                continue;
            }
            if clips.iter().zip(&review.shots).any(|(w, o)| {
                overlaps(a, b, w.start, w.end)
                    && (w.protected
                        || w.dialogue
                        || o.preserve_pause
                        || (a as i64..b as i64).contains(&o.action_ms))
            }) {
                continue;
            }
            // 主轨留白不是媒体，跨越空隙的建议只取实际画面交集。
            valid.extend(
                clips
                    .iter()
                    .filter(|w| overlaps(a, b, w.start, w.end))
                    .map(|w| (a.max(w.start), b.min(w.end))),
            );
        }
        let merged = merge_intervals(valid);
        if clips
            .iter()
            .all(|w| merged.iter().any(|&(a, b)| a <= w.start && b >= w.end))
        {
            return (vec![], vec![]);
        }
        let removals = merged
            .into_iter()
            .filter(|&(a, b)| {
                clips.iter().any(|w| overlaps(a, b, w.start, w.end))
                    && !clips.iter().any(|w| {
                        (w.start < a && a < w.start + 100) || (b < w.end && b + 100 > w.end)
                    })
            })
            .map(|(start_ms, end_ms)| Removal {
                start_ms,
                end_ms,
                reason: project
                    .findings
                    .iter()
                    .filter(|f| f.safe_to_trim && overlaps(start_ms, end_ms, f.start_ms, f.end_ms))
                    .map(|f| f.message.clone())
                    .collect::<Vec<_>>()
                    .join("、"),
            })
            .collect();
        return (removals, vec![]);
    }

    let mut candidates: Vec<(u64, u64, String)> = Vec::new();
    let has_non_bgm = |a: u64, b: u64| {
        project
            .audio_clips
            .iter()
            .any(|c| c.track_id != "a3" && overlaps(a, b, c.start_ms, c.end_ms()))
    };
    let has_overlay = |a: u64, b: u64| {
        strategy.protect_manual
            && project
                .overlays
                .iter()
                .any(|o| overlaps(a, b, o.start_ms, o.end_ms))
    };
    let has_subtitle = |a: u64, b: u64| {
        project
            .subtitles
            .iter()
            .any(|s| overlaps(a, b, s.start_ms, s.end_ms))
    };
    let has_voice = |a: u64, b: u64| voices.iter().any(|&(va, vb)| overlaps(a, b, va, vb));

    // 1. 已审核废片
    for &i in &review.remove {
        let Some(item) = project.findings.get(i) else {
            continue;
        };
        let (a, b) = (item.start_ms, item.end_ms);
        if !item.safe_to_trim
            || item.in_speech
            || b <= a
            || overlaps_speech(project, a, b)
            || has_non_bgm(a, b)
        {
            continue;
        }
        if clips.iter().zip(&review.shots).any(|(w, o)| {
            overlaps(a, b, w.start, w.end)
                && (w.protected
                    || w.dialogue
                    || o.preserve_pause
                    || (a as i64..b as i64).contains(&o.action_ms))
        }) {
            continue;
        }
        for w in clips.iter().filter(|w| overlaps(a, b, w.start, w.end)) {
            candidates.push((a.max(w.start), b.min(w.end), item.message.clone()));
        }
    }

    // 2. AI 激进删镜建议
    for agg in &review.aggressive_remove_shots {
        let (Some(w), Some(o)) = (clips.get(agg.index), review.shots.get(agg.index)) else {
            continue;
        };
        if w.protected
            || w.dubbed
            || o.preserve_pause
            || has_non_bgm(w.start, w.end)
            || has_overlay(w.start, w.end)
            || (w.start as i64..w.end as i64).contains(&o.action_ms)
        {
            continue;
        }
        if strategy.protect_dialogue && (w.dialogue || has_voice(w.start, w.end) || has_subtitle(w.start, w.end)) {
            continue;
        }
        candidates.push((
            w.start,
            w.end,
            format!("激进删镜：{}", agg.reason.trim()),
        ));
    }

    // 3. 本地拖沓镜头识别（3A 整镜删除 + 3B 对白首尾深裁）
    for (idx, w) in clips.iter().enumerate() {
        let Some(o) = review.shots.get(idx) else {
            continue;
        };
        if w.protected
            || w.dubbed
            || o.preserve_pause
            || has_non_bgm(w.start, w.end)
            || has_overlay(w.start, w.end)
        {
            continue;
        }
        let dur = w.end.saturating_sub(w.start);
        let motion = motions.get(idx).and_then(|m| m.as_ref());
        let action_in_window = (w.start as i64..w.end as i64).contains(&o.action_ms);
        let dialogue_hit = w.dialogue || has_voice(w.start, w.end) || has_subtitle(w.start, w.end);

        let is_last_clip = idx + 1 == clips.len();

        // 3A. 低运动无对白拖沓镜头整镜删除（保护最后一镜以防误删集尾标题卡）
        if !(clips.len() > 1 && is_last_clip)
            && !(strategy.protect_dialogue && dialogue_hit)
            && !action_in_window
            && is_aggressive_removable_text(&o.action, &o.emotion)
        {
            if let Some(m) = motion {
                let static_drag = m.strength < 0.05
                    && m.peak_ms.is_none()
                    && (dur >= 1500 || is_dragging_text(&o.action));
                let slow_drag = m.strength < 0.12
                    && m.peak_ms.is_none()
                    && dur >= 2500
                    && is_dragging_text(&o.action);
                if static_drag || slow_drag {
                    candidates.push((
                        w.start,
                        w.end,
                        "激进删镜：低运动无对白拖沓镜头".into(),
                    ));
                    continue;
                }
            }
        }

        // 3B. 对白窗口首尾空白深裁
        let mut speech_spans: Vec<(u64, u64)> = voices
            .iter()
            .copied()
            .chain(project.subtitles.iter().map(|s| (s.start_ms, s.end_ms)))
            .filter(|&(a, b)| overlaps(a, b, w.start, w.end))
            .map(|(a, b)| (a.max(w.start), b.min(w.end)))
            .collect();
        if !speech_spans.is_empty() && dur >= 1000 {
            let mut keep_start = speech_spans
                .iter()
                .map(|&(a, _)| a)
                .min()
                .unwrap()
                .saturating_sub(150)
                .max(w.start);
            let mut keep_end = speech_spans
                .iter()
                .map(|&(_, b)| b)
                .max()
                .unwrap()
                .saturating_add(200)
                .min(w.end);
            speech_spans.clear();
            if action_in_window {
                let act = o.action_ms as u64;
                keep_start = keep_start.min(act.saturating_sub(100).max(w.start));
                keep_end = keep_end.max(act.saturating_add(100).min(w.end));
            }
            if let Some(m) = motion.filter(|m| m.strength >= 0.25) {
                let abs = |t: u64| {
                    (w.start + (t as f64 / w.clip.speed).round() as u64).clamp(w.start, w.end)
                };
                if let Some(t) = m.onset_ms.or(m.peak_ms) {
                    keep_start = keep_start.min(abs(t));
                }
                if let Some(t) = m.end_ms.or(m.peak_ms) {
                    keep_end = keep_end.max(abs(t));
                }
            }
            if keep_start.saturating_sub(w.start) >= 400
                && !has_voice(w.start, keep_start)
                && !has_subtitle(w.start, keep_start)
            {
                candidates.push((w.start, keep_start, "激进精剪：裁除镜首无声拖沓".into()));
            }
            if !is_last_clip
                && w.end.saturating_sub(keep_end) >= 400
                && !has_voice(keep_end, w.end)
                && !has_subtitle(keep_end, w.end)
            {
                candidates.push((keep_end, w.end, "激进精剪：裁除镜尾无声拖沓".into()));
            }
        }
    }

    let mut clamped = Vec::new();
    for (a, b, reason) in candidates {
        for w in clips.iter().filter(|w| overlaps(a, b, w.start, w.end)) {
            let ca = a.max(w.start);
            let cb = b.min(w.end);
            if cb > ca {
                clamped.push((ca, cb, reason.clone()));
            }
        }
    }
    let mut merged = merge_intervals(clamped.iter().map(|&(a, b, _)| (a, b)).collect());
    merged.retain(|&(a, b)| {
        clips.iter().any(|w| overlaps(a, b, w.start, w.end))
            && !clips
                .iter()
                .any(|w| (w.start < a && a < w.start + 100) || (b < w.end && b + 100 > w.end))
    });
    let mut warnings = Vec::new();
    if !clips.is_empty()
        && clips
            .iter()
            .all(|w| merged.iter().any(|&(a, b)| a <= w.start && b >= w.end))
    {
        // 至少保留第一个主画面镜头，防止激进删减清空整条时间线。
        let keep = (clips[0].start, clips[0].end);
        let mut adjusted = Vec::new();
        for (a, b) in merged {
            if !overlaps(a, b, keep.0, keep.1) {
                adjusted.push((a, b));
            } else {
                if a < keep.0 {
                    adjusted.push((a, keep.0));
                }
                if b > keep.1 {
                    adjusted.push((keep.1, b));
                }
            }
        }
        merged = adjusted;
        warnings.push("激进模式已保留至少 1 个主画面镜头".into());
    }
    let removals = merged
        .into_iter()
        .map(|(start_ms, end_ms)| {
            let mut reasons = Vec::new();
            for (ca, cb, reason) in &clamped {
                if overlaps(start_ms, end_ms, *ca, *cb)
                    && !reason.is_empty()
                    && !reasons.contains(reason)
                {
                    reasons.push(reason.clone());
                }
            }
            Removal {
                start_ms,
                end_ms,
                reason: reasons.join("、"),
            }
        })
        .collect();
    (removals, warnings)
}

fn kept_windows(windows: &[Window], cuts: &[Removal]) -> Vec<(usize, Window)> {
    let mut kept = Vec::new();
    for (index, w) in windows.iter().enumerate() {
        let mut pos = w.start;
        for cut in cuts
            .iter()
            .filter(|c| overlaps(c.start_ms, c.end_ms, w.start, w.end))
        {
            if cut.start_ms > pos {
                kept.push((
                    index,
                    Window {
                        start: pos,
                        end: cut.start_ms,
                        ..w.clone()
                    },
                ));
            }
            pos = pos.max(cut.end_ms);
        }
        if pos < w.end {
            kept.push((
                index,
                Window {
                    start: pos,
                    ..w.clone()
                },
            ));
        }
    }
    kept
}

fn music_beats(project: &ProjectFile, tools: &FfmpegTools) -> Vec<u64> {
    use super::rhythm::{detect_pcm_onsets, fit_comb_tempo_candidates};
    let mut beats = Vec::new();
    let bgm: Vec<_> = project
        .audio_clips
        .iter()
        .filter(|c| c.track_id == "a3" && !c.muted && c.volume > 0.)
        .collect();
    for clip in &bgm {
        if bgm.iter().any(|b| {
            b.clip_id != clip.clip_id
                && overlaps(clip.start_ms, clip.end_ms(), b.start_ms, b.end_ms())
        }) {
            continue;
        }
        let mut offset = 0;
        while offset < clip.effective_source_duration_ms() {
            let span = (clip.effective_source_duration_ms() - offset).min(30_000);
            let samples = super::automix::decode_clip_pcm_16k(
                tools,
                Path::new(&clip.path),
                clip.source_in_ms + offset,
                span,
            );
            let onsets = detect_pcm_onsets(&samples, 16000);
            if onsets.len() >= 4
                && fit_comb_tempo_candidates(&onsets, 60., 180., 1)
                    .first()
                    .is_some_and(|t| t.confidence >= 0.68)
            {
                beats.extend(
                    onsets
                        .into_iter()
                        .map(|t| {
                            clip.start_ms
                                + ((offset as f64 + t * 1000.) / clip.speed.max(0.25)).round()
                                    as u64
                        })
                        .filter(|&t| t < clip.end_ms()),
                );
            }
            offset += span;
        }
    }
    beats.sort_unstable();
    beats.dedup();
    beats
}

pub(super) fn verify_media(project: &ProjectFile) -> Result<(), EditorError> {
    let track = project
        .primary_video_track()
        .ok_or_else(|| EditorError::invalid_input("工程缺少视频主轨"))?;
    let mut seen = HashSet::new();
    for clip in &track.clips {
        if !seen.insert(&clip.media_id) {
            continue;
        }
        let asset = project
            .find_media(&clip.media_id)
            .ok_or_else(|| EditorError::invalid_input("请重新关联主轨素材"))?;
        let (size, hash) = compute_sha256_prefix(Path::new(&asset.path))?;
        if size != asset.size_bytes || hash != asset.sha256_prefix {
            return Err(EditorError::invalid_input(
                "主轨素材内容已变更，请重新导入后精剪",
            ));
        }
    }
    Ok(())
}

fn build_plan(
    project: &mut ProjectFile,
    tools: &FfmpegTools,
    strategy: &SpeedStrategy,
    windows: &[Window],
    samples: &mut MotionSamples,
    review: Review,
    voices: &[(u64, u64)],
    raw_motions: &[Option<Motion>],
    dir: &Path,
) -> Result<SmartPlan, EditorError> {
    let (cuts, cut_warnings) =
        safe_removals(project, strategy, windows, &review, voices, raw_motions);
    let parts = kept_windows(windows, &cuts);
    if parts.is_empty() {
        return Err(EditorError::invalid_input(
            "精剪无法保留足够画面，请检查镜头范围",
        ));
    }
    let mut normalized = strategy.clone();
    normalized.exclude_clip_ids.clear(); // 已按原 clip_id 标记保护，同一片段的不同镜头使用各自编号。
    let mut shots = Vec::new();
    let mut indices = Vec::new();
    let mut previous = 0;
    let mut warnings = cut_warnings;
    for (n, (index, w)) in parts.iter().enumerate() {
        let asset = project.find_media(&w.clip.media_id).unwrap();
        let advice = &review.shots[*index];
        let start = w.source_at(w.start);
        let length = w.source_at(w.end) - start;
        let mut protected = w.protected || advice.preserve_pause || w.dubbed || length < 100;
        let motion = if protected || !w.needs_motion(strategy) {
            Motion::default()
        } else {
            let evidence = w.motion(samples, |at, len| {
                speed_media::motion(tools, asset, at, len).ok()
            });
            match evidence {
                Some(m) => m,
                None => {
                    protected = true;
                    warnings.push(format!("镜头 {} 的运动证据不足，保留原速", index + 1));
                    Motion::default()
                }
            }
        };
        let removed = cuts
            .iter()
            .map(|c| {
                c.end_ms
                    .min(w.start)
                    .saturating_sub(c.start_ms.max(previous))
            })
            .sum::<u64>();
        let gap = (w.start - previous).saturating_sub(removed);
        let manual = w.clip.speed != 1.;
        let shot = SpeedShot {
            clip_id: format!("shot-{n}"),
            duration_ms: w.end - w.start,
            text: advice.action.clone(),
            emotion: advice.emotion.clone(),
            suggested_preset: advice.preset.clone(),
            dialogue: w.dialogue,
            protected,
            fps: asset.fps * w.clip.speed,
            action_ms: u64::try_from(advice.action_ms)
                .ok()
                .filter(|&t| t >= w.start && t < w.end)
                .map(|t| t - w.start),
            motion: if manual {
                let rel = |t: u64| (t as f64 / w.clip.speed).round() as u64;
                Motion {
                    onset_ms: motion.onset_ms.map(rel),
                    peak_ms: motion.peak_ms.map(rel),
                    end_ms: motion.end_ms.map(rel),
                    strength: motion.strength,
                }
            } else {
                motion
            },
        };
        if gap > 0 {
            shots.push(SpeedShot {
                clip_id: format!("gap-{n}"),
                duration_ms: gap,
                protected: true,
                ..shot.clone()
            });
        }
        indices.push(shots.len());
        shots.push(shot);
        previous = w.end;
    }
    let beats = if strategy.mode == "beat" || strategy.preset == "beat" {
        music_beats(project, tools)
    } else {
        vec![]
    };
    let plan = plan_speeds_for_frame(
        &shots,
        &normalized,
        &beats,
        project.fps,
        project.width,
        project.height,
    )?;
    warnings.extend(plan.warnings);
    let mut decisions = Vec::new();
    for ((index, w), n) in parts.iter().zip(indices) {
        let choice = &plan.decisions[n];
        let advice = &review.shots[*index];
        let asset = project.find_media(&w.clip.media_id).unwrap();
        let points: Vec<_> = choice
            .points
            .iter()
            .map(|&(t, v)| {
                (
                    w.source_at(w.start + t) - w.source_at(w.start),
                    v * w.clip.speed,
                )
            })
            .collect();
        if points.iter().any(|&(_, s)| !(0.25..=4.).contains(&s))
            || points.windows(2).any(|p| p[0].0 >= p[1].0)
        {
            return Err(EditorError::invalid_input(
                "当前手动速度与拟用曲线叠加后超限，请保护手动调速或降低强度",
            ));
        }
        let interpolated = strategy.interpolate
            && points
                .iter()
                .any(|&(_, s)| s < 1. && asset.fps * s < project.fps - 0.01);
        let curve = points.windows(2).any(|p| (p[0].1 - p[1].1).abs() > 1e-7);
        let rendered_media_id = if curve || interpolated {
            let rendered = speed_media::render_curve(
                tools,
                asset,
                w.source_at(w.start),
                &points,
                choice.duration_ms,
                project.fps,
                strategy.interpolate,
                dir,
            )?;
            let id = rendered.media_id.clone();
            project.source_media.push(rendered);
            Some(id)
        } else {
            None
        };
        decisions.push(SmartDecision {
            clip_id: w.clip.clip_id.clone(),
            start_ms: w.start,
            end_ms: w.end,
            duration_ms: choice.duration_ms,
            preset: choice.preset.clone(),
            points,
            interpolated,
            rendered_media_id,
            emotion: advice.emotion.clone(),
            action: advice.action.clone(),
            reason: format!(
                "{}。{}",
                advice.reason.trim_end_matches('。'),
                choice.reason
            ),
        });
    }
    if project
        .audio_clips
        .iter()
        .any(|a| a.track_id == "a3" && a.end_ms() > plan.duration_ms)
    {
        warnings.push("配乐保持原速度和位置，请复核画面结束处的收尾".into());
    }
    if strategy.is_aggressive() && !cuts.is_empty() {
        let removed_ms: u64 = cuts
            .iter()
            .map(|c| c.end_ms.saturating_sub(c.start_ms))
            .sum();
        warnings.push(format!(
            "激进删减模式：拟裁 {} 处，共 {:.2}s",
            cuts.len(),
            removed_ms as f64 / 1000.0
        ));
    }
    Ok(SmartPlan {
        input_key: None,
        story: review.story,
        mode: strategy.mode.clone(),
        trim_aggressiveness: strategy.trim_aggressiveness.clone(),
        analysis_input: "video".into(),
        before_ms: project.total_duration_ms(),
        duration_ms: plan.duration_ms,
        decisions,
        intro_cards: Vec::new(),
        scene_cards: Vec::new(),
        auto_subtitles: Vec::new(),
        removals: cuts,
        warnings,
    })
}

fn effective_strategy(project: &ProjectFile, chosen: &SpeedStrategy) -> SpeedStrategy {
    let mut effective = chosen.clone();
    let context = super::script_context::current(project);
    if chosen.genre == "auto" {
        if let Some(ctx) = context {
            effective.genre.clone_from(&ctx.edit_genre);
        }
    }
    if is_landscape_16_9(project.width, project.height)
        && chosen.protect_landscape_speed
        && chosen.mode != "off"
    {
        effective.mode = "off".into();
    }
    effective.auto_intros &= context.is_some_and(|ctx| !ctx.characters.is_empty());
    effective
}

// 只认仍待审且基于同一组输入的精剪草案。派生曲线不参与输入指纹，
// 但复用前须验证每一份派生素材，防止已移走的缓存被误认为可用。
fn input_key(project: &ProjectFile, strategy: &SpeedStrategy) -> Result<String, EditorError> {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    let media = super::av_sync::snapshot(project)?;
    serde_json::to_writer(
        &mut h,
        &(
            &project.project_id,
            project.revision,
            &project.tracks,
            project.width,
            project.height,
            project.fps,
            &project.audio_clips,
            &project.audio_mix,
            &project.overlays,
            &project.packaging,
            &project.subtitles,
            &project.script_context,
            strategy,
            media,
        ),
    )
    .map_err(|_| EditorError::invalid_input("无法核对精剪输入"))?;
    Ok(hex::encode(h.finalize()))
}

fn reuse_pending(project: &ProjectFile, key: &str) -> Option<Value> {
    project.pending_drafts.iter().rev().find_map(|draft| {
        if draft.status != super::model::DraftStatus::Pending
            || draft.base_revision != project.revision
            || draft.source != "smart_polish"
        {
            return None;
        }
        let [EditOp::SmartPolish { plan }] = draft.ops.as_slice() else {
            return None;
        };
        if plan.input_key.as_deref() != Some(key) {
            return None;
        }
        let mut check = project.clone();
        super::draft::apply_draft(&mut check, &draft.draft_id, Some(project.revision)).ok()?;
        Some(
            json!({"draft":draft,"summary":draft.summary,"warnings":plan.warnings,
            "plan":plan,"reused":true}),
        )
    })
}

/// 仅由本地窗口显式触发，不把模型调用暴露给通用 IPC 或 MCP 的媒体分析命令。
pub fn generate(
    project: &mut ProjectFile,
    strategy: &SpeedStrategy,
    work_dir: &Path,
) -> Result<Value, EditorError> {
    strategy.validate()?;
    let chosen = strategy;
    let effective = effective_strategy(project, chosen);
    let strategy = &effective;
    let key = input_key(project, strategy)?;
    if let Some(hit) = reuse_pending(project, &key) {
        return Ok(hit);
    }
    let tools = resolve_ffmpeg_tools()?;
    let mut next = project.clone();
    verify_media(&next)?;
    if next.primary_video_track().is_some_and(|t| t.locked) {
        return Err(EditorError::locked_target("主轨已锁定，请先解锁"));
    }
    analyze_project_media(&tools, &mut next)?;
    let mut auto_subtitles: Vec<super::model::SubtitleCue> = Vec::new();
    if next.subtitles.is_empty() {
        let ep_ids = super::subtitles::collect_episode_ids(&next);
        let auth = super::cloud::resolve_huimeng_auth();
        if !ep_ids.is_empty() && auth.is_authenticated() {
            let mut merged = super::subtitles::DraftCueBundle::default();
            for ep_id in ep_ids {
                if let Ok(b) = super::subtitles::fetch_episode_cues_from_cloud(&auth, ep_id, None) {
                    merged.merge_from(b);
                }
            }
            if !merged.is_empty() {
                let (cues, _, _) = super::subtitles::project_draft_cues_to_project(
                    &next,
                    &merged,
                    Some(&tools),
                    true,
                    &[],
                );
                auto_subtitles = cues;
            }
        }
    }
    if !auto_subtitles.is_empty() {
        next.subtitles = auto_subtitles.clone();
    }
    let voices = Ducking::analyze(&next, &tools)?;
    let mut spans = voices.spans;
    spans.extend(next.subtitles.iter().map(|s| (s.start_ms, s.end_ms)));
    let merged_voices = merge_intervals(spans);
    let shots = windows(&next, strategy, &merged_voices)?;
    if shots.is_empty() || shots.len() > MAX_TRACK_CLIPS {
        return Err(EditorError::invalid_input(
            "请将工程分为 1–200 个镜头的段落后再精剪",
        ));
    }
    // 在发送分析片前提取动作证据。取材窗口未改变时，决策可直接复用这次测量。
    let mut samples = MotionSamples::new();
    let mut raw_motions = Vec::with_capacity(shots.len());
    let mut motions = Vec::with_capacity(shots.len());
    for w in &shots {
        let motion = if w.needs_motion(strategy) {
            let asset = next.find_media(&w.clip.media_id).unwrap();
            w.motion(&mut samples, |at, len| {
                speed_media::motion(&tools, asset, at, len).ok()
            })
        } else {
            None
        };
        let abs = |t: u64| w.start + (t as f64 / w.clip.speed).round() as u64;
        motions.push(motion.as_ref().map(|m| json!({
            "onset_ms":m.onset_ms.map(abs), "peak_ms":m.peak_ms.map(abs), "end_ms":m.end_ms.map(abs), "strength":m.strength
        })));
        raw_motions.push(motion);
    }
    let ranges: Vec<_> = shots.iter().map(|w| (w.start, w.end)).collect();
    let protected: Vec<_> = shots
        .iter()
        .map(|w| w.protected || w.dubbed || (strategy.protect_dialogue && w.dialogue))
        .collect();
    let names = super::cast_intro::roster(&next, strategy);
    // 在独立副本上按需补齐云端角色定妆图与分镜人物/地点元数据，不改变 next 的 input_key 基线。
    let mut analysis_ctx = next.clone();
    let _ = super::cloud::hydrate_editing_context_sync(&mut analysis_ctx);
    let mut review = codex_cut::analyze(
        &tools,
        &analysis_ctx,
        &ranges,
        &protected,
        &motions,
        &strategy.genre,
        &names,
        &strategy.trim_aggressiveness,
    )?;
    verify_media(&next)?;
    let sightings = std::mem::take(&mut review.appearances)
        .into_iter()
        .filter_map(|v| serde_json::from_value(v).ok())
        .collect();
    let mut plan = build_plan(
        &mut next,
        &tools,
        strategy,
        &shots,
        &mut samples,
        review,
        &merged_voices,
        &raw_motions,
        work_dir,
    )?;
    // 同步 build_plan 生成的变速派生素材引用，确保规划人物/场景卡时可定位 rendered_media_id。
    analysis_ctx.source_media.clone_from(&next.source_media);
    let (cards, scene_cards, notes) =
        super::speed_apply::plan_intros_and_scenes(&analysis_ctx, &plan, strategy, sightings, &tools)?;
    if !names.is_empty() {
        plan.intro_cards = cards;
        plan.warnings.extend(notes);
    } else if chosen.auto_intros && super::script_context::current(&next).is_none_or(|ctx| ctx.characters.is_empty()) {
        plan.warnings.push(
            "未导入剧本定调与人物表（script_context），本次精剪未自动生成人物出场介绍卡；请先执行剧本定调（script-analyze）后再精剪".into(),
        );
    } else if strategy.auto_intros
        && next
            .tracks
            .iter()
            .any(|t| t.locked && (t.track_id == "t1" || t.kind == "overlay"))
    {
        plan.warnings.push("包装轨已锁定，保留已有包装".into());
    }
    plan.scene_cards = scene_cards;
    let adjusted = plan
        .decisions
        .iter()
        .filter(|d| !d.points.is_empty())
        .count();
    let mut changes = Vec::new();
    if adjusted > 0 {
        changes.push(format!("变速 {adjusted} 段"));
    }
    if !plan.removals.is_empty() {
        changes.push(format!("拟裁 {} 处", plan.removals.len()));
    }
    if !plan.intro_cards.is_empty() {
        changes.push(format!("人物登场卡 {} 张", plan.intro_cards.len()));
    }
    if !plan.scene_cards.is_empty() {
        changes.push(format!("场景介绍卡 {} 张", plan.scene_cards.len()));
    }
    if !auto_subtitles.is_empty() {
        changes.push(format!("台词字幕 {} 条", auto_subtitles.len()));
        // 恢复原空字幕后再校验 input_key 与生成待审草案，避免未确认前污染工程字幕。
        next.subtitles.clear();
    }
    plan.auto_subtitles = auto_subtitles;
    let summary = if changes.is_empty() {
        format!("已分析 {} 镜，建议保留当前剪辑。", ranges.len())
    } else {
        format!("已分析 {} 镜 · {}", ranges.len(), changes.join(" · "))
    };
    if input_key(&next, strategy)? != key {
        return Err(EditorError::invalid_input(
            "分析期间工程素材发生变化，请重新检查",
        ));
    }
    plan.input_key = Some(key);
    let rev = next.revision;
    let draft = if adjusted == 0
        && plan.removals.is_empty()
        && plan.intro_cards.is_empty()
        && plan.scene_cards.is_empty()
        && plan.auto_subtitles.is_empty()
    {
        next.last_polish_review = Some(super::model::PolishReviewRecord {
            revision: rev,
            aggressiveness: strategy.trim_aggressiveness.clone(),
            no_changes: true,
            summary: summary.clone(),
            warnings: plan.warnings.clone(),
            reviewed_at: super::model::now_iso(),
        });
        None
    } else {
        next.last_polish_review = None;
        Some(propose_draft(
            &mut next,
            rev,
            "smart_polish",
            "codex",
            &summary,
            vec![EditOp::SmartPolish { plan: plan.clone() }],
        )?)
    };
    verify_media(&next)?;
    *project = next;
    Ok(json!({"summary":summary,"warnings":plan.warnings,"plan":plan,"draft":draft}))
}

/// 长分析不持有剪辑锁。同时提交的草案不会递增 revision，所以落盘前也逐项核对原工程。
pub fn generate_active(
    server: &super::server::LocalServerHandle,
    id: &str,
    rev: u64,
    strategy: &SpeedStrategy,
) -> Result<(std::path::PathBuf, ProjectFile, Value), EditorError> {
    use std::sync::atomic::{AtomicBool, Ordering};
    static BUSY: AtomicBool = AtomicBool::new(false);
    struct Release;
    impl Drop for Release {
        fn drop(&mut self) {
            BUSY.store(false, Ordering::Release);
        }
    }
    if BUSY.swap(true, Ordering::AcqRel) {
        return Err(EditorError::invalid_input("已有精剪正在分析，请等待完成"));
    }
    let _release = Release;
    let changed = || {
        EditorError::new(
            "PROJECT_CHANGED",
            409,
            "分析期间工程已更新或切换，请重新核对后精剪",
        )
    };
    let (Some(path), Some(mut project)) = server.snapshot() else {
        return Err(changed());
    };
    if project.project_id != id || project.revision != rev {
        return Err(changed());
    }
    let original = serde_json::to_vec(&project).map_err(|_| changed())?;
    let disk = std::fs::read(&path).map_err(|_| changed())?;
    let root = super::rpc::project_work_dir(&path);
    let io = |_| EditorError::io_error("精剪缓存不可写");
    std::fs::create_dir_all(&root).map_err(io)?;
    let dir = tempfile::Builder::new()
        .prefix("smart-cut-")
        .tempdir_in(&root)
        .map_err(io)?;
    let media_count = project.source_media.len();
    let data = generate(&mut project, strategy, dir.path())?;
    let mut state = server.state.lock().map_err(|_| changed())?;
    if state.project_path.as_ref() != Some(&path)
        || serde_json::to_vec(state.project.as_ref().ok_or_else(changed)?).map_err(|_| changed())?
            != original
        || std::fs::read(&path).map_err(|_| changed())? != disk
    {
        return Err(changed());
    }
    if data["reused"] == true {
        return Ok((path, project, data));
    }
    super::model::save_project_atomic(&path, &project)?;
    if project.source_media.len() > media_count {
        let _ = dir.keep();
    }
    state.project = Some(project.clone());
    drop(state);
    server.notify_change();
    Ok((path, project, data))
}

#[cfg(test)]
mod tests {
    use super::super::{
        codex_cut::Opinion,
        draft::{apply_draft, undo_last},
        model::*,
    };
    use super::*;

    fn sample(dir: &Path) -> ProjectFile {
        let path = dir.join("test.dat");
        std::fs::write(&path, b"test fixture").unwrap();
        let (size_bytes, sha256_prefix) = compute_sha256_prefix(&path).unwrap();
        let mut project = init_project_from_media(
            None,
            MediaAsset {
                media_id: "m".into(),
                path: path.to_string_lossy().into_owned(),
                duration_ms: 3000,
                width: 160,
                height: 120,
                fps: 24.,
                has_audio: false,
                size_bytes,
                sha256_prefix,
                preview: None,
            },
        );
        project.last_analysis = Some(AnalysisSummary {
            analyzed_at: now_iso(),
            shots: vec![],
            non_silent_spans: vec![],
            measured_lufs: None,
            measured_true_peak_dbtp: None,
            protected_ranges_count: 0,
            safe_waste_count: 1,
            ..Default::default()
        });
        project.findings.push(AuditFinding {
            finding_id: "black".into(),
            kind: FindingKind::BlackFrame,
            start_ms: 0,
            end_ms: 500,
            in_speech: false,
            safe_to_trim: true,
            confidence: 1.,
            message: "黑场".into(),
            suggested_action: "trim_safe".into(),
        });
        project
    }
    #[test]
    fn script_genre_reaches_cut_policy_but_never_overrides_manual_choice() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = sample(dir.path());
        let mut strategy = SpeedStrategy::default();
        assert_eq!(effective_strategy(&p, &strategy).genre, "auto");
        p.script_context = Some(super::super::script_analysis::tests::example(&p));
        assert_eq!(effective_strategy(&p, &strategy).genre, "suspense");
        strategy.genre = "comedy".to_owned();
        assert_eq!(effective_strategy(&p, &strategy).genre, "comedy");
        assert!(effective_strategy(&p, &strategy).protect_dialogue);
    }

    #[test]
    fn intros_require_opt_in_and_an_applied_cast() {
        let dir = tempfile::tempdir().unwrap();
        let mut project = sample(dir.path());
        let mut strategy = SpeedStrategy {
            auto_intros: true,
            ..Default::default()
        };
        assert!(!effective_strategy(&project, &strategy).auto_intros);
        project.script_context = Some(super::super::script_analysis::tests::example(&project));
        assert!(effective_strategy(&project, &strategy).auto_intros);
        strategy.auto_intros = false;
        assert!(!effective_strategy(&project, &strategy).auto_intros);
    }

    #[test]
    fn landscape_16_9_switches_effective_mode_to_off_unless_disabled() {
        let dir = tempfile::tempdir().unwrap();
        let mut project = sample(dir.path());
        project.width = 1920;
        project.height = 1080;
        let mut strategy = SpeedStrategy::default();
        assert_eq!(effective_strategy(&project, &strategy).mode, "off");
        strategy.protect_landscape_speed = false;
        assert_eq!(effective_strategy(&project, &strategy).mode, "smart");
    }

    #[test]
    fn only_measure_adjustable_windows_once_per_source_range() {
        let dir = tempfile::tempdir().unwrap();
        let p = sample(dir.path());
        let mut cfg = SpeedStrategy::default();
        let mut w = windows(&p, &cfg, &[]).unwrap().remove(0);
        assert!(w.needs_motion(&cfg));
        let mut samples = MotionSamples::new();
        w.motion(&mut samples, |start, length| {
            assert_eq!((start, length), (0, 3000));
            Some(Motion::default())
        });
        w.clip.clip_id = "repeat".into();
        w.clip.start_ms = 4000;
        w.start += 4000;
        w.end += 4000;
        assert!(w
            .motion(&mut samples, |_, _| panic!("不应再次采样"))
            .is_some());
        w.start += 400;
        assert!(w
            .motion(&mut samples, |a, b| {
                assert_eq!((a, b), (400, 2600));
                None
            })
            .is_none());
        assert!(w
            .motion(&mut samples, |_, _| panic!("不得重复失败的取材"))
            .is_none());
        w.dialogue = true;
        assert!(!w.needs_motion(&cfg));
        cfg.protect_dialogue = false;
        assert!(w.needs_motion(&cfg));
        w.dubbed = true;
        assert!(!w.needs_motion(&cfg));
        w.dubbed = false;
        cfg.mode = "off".into();
        assert!(!w.needs_motion(&cfg));
        cfg.mode = "smart".into();
        cfg.intensity = 0;
        assert!(!w.needs_motion(&cfg));
    }

    #[test]
    fn card_only_draft_preserves_track_and_can_be_undone_after_reload() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = sample(dir.path());
        p.script_context = Some(super::super::script_analysis::tests::example(&p));
        let old = serde_json::to_value(&p.tracks).unwrap();
        let card = super::super::cast_intro::card(&p, "阿林", 200, 2700).unwrap();
        let plan = SmartPlan {
            before_ms: 3000,
            duration_ms: 3000,
            analysis_input: "video".into(),
            decisions: vec![SmartDecision {
                clip_id: p.tracks[0].clips[0].clip_id.clone(),
                start_ms: 0,
                end_ms: 3000,
                duration_ms: 3000,
                ..Default::default()
            }],
            intro_cards: vec![super::super::cast_intro::Intro {
                item: card,
                output_start_ms: 200,
                output_end_ms: 2700,
                evidence: "清晰的镜头".into(),
                confidence: 95,
            }],
            ..Default::default()
        };
        let mut legacy = serde_json::to_value(&plan).unwrap();
        legacy.as_object_mut().unwrap().remove("intro_cards");
        assert!(serde_json::from_value::<SmartPlan>(legacy)
            .unwrap()
            .intro_cards
            .is_empty());
        let base = p.revision;
        let draft = propose_draft(
            &mut p,
            base,
            "smart_polish",
            "codex",
            "人物卡",
            vec![EditOp::SmartPolish { plan }],
        )
        .unwrap();
        assert!(p.overlays.is_empty());
        p = serde_json::from_slice(&serde_json::to_vec(&p).unwrap()).unwrap();
        apply_draft(&mut p, &draft.draft_id, Some(base)).unwrap();
        assert_eq!(p.overlays[0].text, "阿林");
        assert_eq!(serde_json::to_value(&p.tracks).unwrap(), old);
        assert!(p.last_analysis.is_some());
        assert!(apply_draft(&mut p, &draft.draft_id, Some(base)).is_err());
        undo_last(&mut p).unwrap();
        assert!(p.overlays.is_empty());
        assert_eq!(serde_json::to_value(&p.tracks).unwrap(), old);
    }
    fn review() -> Review {
        Review {
            story: "人物登场".into(),
            appearances: vec![],
            remove: vec![0],
            aggressive_remove_shots: vec![],
            shots: vec![Opinion {
                index: 0,
                action: "开门".into(),
                emotion: "从容".into(),
                preserve_pause: false,
                reason: "清理片头黑场".into(),
                action_ms: 1280,
                preset: "auto".into(),
            }],
        }
    }
    #[test]
    fn cross_shot_dialogue_keeps_visual_boundaries_without_cutting_audio() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = sample(dir.path());
        p.last_analysis.as_mut().unwrap().shots = [(0, 1000), (1000, 1800), (1800, 3000)]
            .iter()
            .enumerate()
            .map(|(n, &(a, b))| ShotSegment {
                shot_index: n + 1,
                start_ms: a,
                end_ms: b,
                duration_ms: b - a,
                mid_ms: (a + b) / 2,
            })
            .collect();
        let parts = windows(&p, &SpeedStrategy::default(), &[(200, 1450)]).unwrap();
        assert_eq!(
            parts
                .iter()
                .map(|w| (w.start, w.end, w.dialogue))
                .collect::<Vec<_>>(),
            vec![(0, 1000, true), (1000, 1800, true), (1800, 3000, false)]
        );
    }

    #[test]
    fn codex_cannot_remove_speech_pauses_locked_or_excluded_ranges() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = sample(dir.path());
        let mut cfg = SpeedStrategy::default();
        let w = windows(&p, &cfg, &[]).unwrap();
        let mut r = review();
        assert_eq!(safe_removals(&p, &cfg, &w, &r, &[], &[]).0.len(), 1);
        r.shots[0].preserve_pause = true;
        assert!(safe_removals(&p, &cfg, &w, &r, &[], &[]).0.is_empty());
        r.shots[0].preserve_pause = false;
        r.shots[0].action_ms = 300;
        assert!(safe_removals(&p, &cfg, &w, &r, &[], &[]).0.is_empty());
        assert!(safe_removals(
            &p,
            &cfg,
            &windows(&p, &cfg, &[(0, 440)]).unwrap(),
            &review(),
            &[(0, 440)],
            &[],
        )
        .0
        .is_empty());
        cfg.exclude_clip_ids.push("clip_1".into());
        assert!(safe_removals(
            &p,
            &cfg,
            &windows(&p, &cfg, &[]).unwrap(),
            &review(),
            &[],
            &[],
        )
        .0
        .is_empty());
        p.tracks[0].locked = true;
        assert!(windows(&p, &cfg, &[]).is_err());
    }
    #[test]
    fn proposal_reopens_reapplies_and_refuses_changed_media() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = sample(dir.path());
        let cfg = SpeedStrategy {
            mode: "off".into(),
            ..Default::default()
        };
        let w = windows(&p, &cfg, &[]).unwrap();
        let tools = FfmpegTools {
            ffmpeg_bin: Default::default(),
            ffprobe_bin: Default::default(),
            encoder: String::new(),
        };
        let mut plan = build_plan(
            &mut p,
            &tools,
            &cfg,
            &w,
            &mut MotionSamples::new(),
            review(),
            &[],
            &[],
            dir.path(),
        )
        .unwrap();
        let key = input_key(&p, &cfg).unwrap();
        plan.input_key = Some(key.clone());
        let draft = propose_draft(
            &mut p,
            1,
            "smart_polish",
            "codex",
            "待审",
            vec![EditOp::SmartPolish { plan }],
        )
        .unwrap();
        assert_eq!(p.total_duration_ms(), 3000);
        let file = dir.path().join("test.hmproj.json");
        save_project_atomic(&file, &p).unwrap();
        p = load_project(&file).unwrap();
        assert_eq!(
            reuse_pending(&p, &key).unwrap()["draft"]["draft_id"],
            draft.draft_id
        );
        let mut different = cfg.clone();
        different.mode = "brisk".into();
        assert!(reuse_pending(&p, &input_key(&p, &different).unwrap()).is_none());
        let mut discarded = p.clone();
        discarded.pending_drafts[0].status = DraftStatus::Discarded;
        assert!(reuse_pending(&discarded, &key).is_none());
        assert!(apply_draft(&mut p, &draft.draft_id, Some(2)).is_err());
        apply_draft(&mut p, &draft.draft_id, Some(1)).unwrap();
        assert_eq!(p.total_duration_ms(), 2500);
        assert_eq!(p.tracks[0].clips[0].source_in_ms, 500);
        undo_last(&mut p).unwrap();
        assert_eq!(p.pending_drafts[0].status, DraftStatus::Pending);
        apply_draft(&mut p, &draft.draft_id, Some(3)).unwrap();
        undo_last(&mut p).unwrap();
        std::fs::write(dir.path().join("test.dat"), b"changed").unwrap();
        assert!(apply_draft(&mut p, &draft.draft_id, Some(5)).is_err());
        assert_eq!(p.total_duration_ms(), 3000);
        assert_eq!(p.revision, 5);
    }

    fn multi_clip_project(dir: &Path, durations: &[u64]) -> ProjectFile {
        let path = dir.join("multi.dat");
        std::fs::write(&path, b"multi fixture").unwrap();
        let (size_bytes, sha256_prefix) = compute_sha256_prefix(&path).unwrap();
        let total: u64 = durations.iter().sum();
        let assets: Vec<MediaAsset> = (0..durations.len())
            .map(|i| MediaAsset {
                media_id: format!("m{i}"),
                path: path.to_string_lossy().into_owned(),
                duration_ms: durations[i],
                width: 160,
                height: 120,
                fps: 24.,
                has_audio: false,
                size_bytes,
                sha256_prefix: sha256_prefix.clone(),
                preview: None,
            })
            .collect();
        let mut p = init_project_from_media_list(None, assets).unwrap();
        p.last_analysis = Some(AnalysisSummary {
            analyzed_at: now_iso(),
            shots: vec![],
            non_silent_spans: vec![(0, total)],
            measured_lufs: None,
            measured_true_peak_dbtp: None,
            protected_ranges_count: 0,
            safe_waste_count: 0,
            ..Default::default()
        });
        p
    }

    #[test]
    fn aggressive_mode_deletes_ai_and_local_dragging_shots_with_protections() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = multi_clip_project(dir.path(), &[2000, 2000, 3000, 2000, 2000, 2000]);
        p.subtitles.push(SubtitleCue {
            cue_id: "s1".into(),
            start_ms: 5000,
            end_ms: 5600,
            text: "快跑".into(),
            role: "dialogue".into(),
            speaker: None,
            typo_hint: None,
        });
        p.overlays.push(OverlayItem {
            overlay_id: "ov1".into(),
            slot_type: "label".into(),
            text: "标题".into(),
            start_ms: 11200,
            end_ms: 12000,
            anchor: NineGridAnchor::UpperLeft,
            design: None,
            style_preset: "plain".into(),
            fg_color: "#ffffff".into(),
            bg_color: "#000000".into(),
        });
        let agg = SpeedStrategy {
            trim_aggressiveness: "aggressive".into(),
            ..Default::default()
        };
        let voices = vec![(5000, 5600)];
        let w = windows(&p, &agg, &voices).unwrap();
        assert_eq!(w.len(), 6);
        let op = |index, action: &str, preserve_pause, action_ms| Opinion {
            index,
            action: action.into(),
            emotion: "平淡".into(),
            preserve_pause,
            reason: "测试".into(),
            action_ms,
            preset: "auto".into(),
        };
        let rev = Review {
            story: "测试多镜".into(),
            appearances: vec![],
            remove: vec![],
            aggressive_remove_shots: vec![codex_cut::AggressiveRemoveShot {
                index: 1,
                reason: "AI判定拖沓".into(),
            }],
            shots: vec![
                op(0, "走廊空镜", false, -1),
                op(1, "多余空镜", false, -1),
                op(2, "主角对白", false, -1),
                op(3, "情绪留白", true, -1),
                op(4, "转身动作", false, 9500),
                op(5, "走廊空镜", false, -1),
            ],
        };
        let static_motion = Some(Motion {
            onset_ms: None,
            peak_ms: None,
            end_ms: None,
            strength: 0.01,
        });
        let motions = vec![
            static_motion.clone(),
            static_motion.clone(),
            static_motion.clone(),
            static_motion.clone(),
            static_motion.clone(),
            static_motion.clone(),
        ];

        // 保守模式零删除
        let cons = SpeedStrategy::default();
        assert!(safe_removals(&p, &cons, &w, &rev, &voices, &motions).0.is_empty());

        // 激进模式：删 0(本地3A)、删 1(AI)、深裁 2 首尾 [4000,4850] 与 [5800,7000]；保护 3(pause)/4(action_ms)/5(overlay)
        let (cuts, warnings) = safe_removals(&p, &agg, &w, &rev, &voices, &motions);
        assert!(warnings.is_empty());
        let spans: Vec<(u64, u64)> = cuts.iter().map(|c| (c.start_ms, c.end_ms)).collect();
        assert_eq!(spans, vec![(0, 4850), (5800, 7000)]);

        // 验证保守 SmartPlan 序列化省略 trim_aggressiveness，激进版保留
        let tools = FfmpegTools {
            ffmpeg_bin: Default::default(),
            ffprobe_bin: Default::default(),
            encoder: String::new(),
        };
        let cons_plan = build_plan(
            &mut p.clone(),
            &tools,
            &cons,
            &w,
            &mut MotionSamples::new(),
            rev.clone(),
            &voices,
            &motions,
            dir.path(),
        )
        .unwrap();
        assert!(serde_json::to_value(&cons_plan)
            .unwrap()
            .get("trim_aggressiveness")
            .is_none());

        // 16:9 横屏开启原速保护时，effective_strategy 仍保留 aggressive，且 needs_motion 在 mode=off 下仍为 true
        let mut land = multi_clip_project(dir.path(), &[2000, 2000]);
        land.width = 1920;
        land.height = 1080;
        let eff = effective_strategy(&land, &agg);
        assert_eq!(eff.mode, "off");
        assert!(eff.is_aggressive());
        let lw = windows(&land, &eff, &[]).unwrap();
        assert!(lw[0].needs_motion(&eff));

        // 全部镜头都为低运动空镜时，至少保留 1 个主画面镜头（且最后一镜受片尾保护不被 3A 删除）
        let all_drag = Review {
            story: "全空镜".into(),
            appearances: vec![],
            remove: vec![],
            aggressive_remove_shots: vec![],
            shots: vec![op(0, "空镜", false, -1), op(1, "空镜", false, -1)],
        };
        let (guarded_cuts, guarded_warnings) = safe_removals(
            &land,
            &eff,
            &lw,
            &all_drag,
            &[],
            &[static_motion.clone(), static_motion.clone()],
        );
        assert_eq!(
            guarded_cuts
                .iter()
                .map(|c| (c.start_ms, c.end_ms))
                .collect::<Vec<_>>(),
            vec![(0, 2000)]
        );
        assert!(guarded_warnings.is_empty());

        // AI 建议删除全部镜头时仍兜底保留至少 1 镜；弹窗/系统关键词不可被激进删除；最后一镜不做镜尾深裁
        let all_ai_drag = Review {
            story: "AI全删".into(),
            appearances: vec![],
            remove: vec![],
            aggressive_remove_shots: vec![
                codex_cut::AggressiveRemoveShot {
                    index: 0,
                    reason: "空镜".into(),
                },
                codex_cut::AggressiveRemoveShot {
                    index: 1,
                    reason: "空镜".into(),
                },
            ],
            shots: vec![op(0, "空镜", false, -1), op(1, "空镜", false, -1)],
        };
        let (ai_cuts, ai_warnings) = safe_removals(
            &land,
            &eff,
            &lw,
            &all_ai_drag,
            &[],
            &[static_motion.clone(), static_motion.clone()],
        );
        assert_eq!(
            ai_cuts
                .iter()
                .map(|c| (c.start_ms, c.end_ms))
                .collect::<Vec<_>>(),
            vec![(2000, 4000)]
        );
        assert!(ai_warnings
            .iter()
            .any(|msg| msg.contains("保留至少 1 个主画面镜头")));

        let mut ending = multi_clip_project(dir.path(), &[2000, 3000]);
        ending.subtitles.push(SubtitleCue {
            cue_id: "end_sub".into(),
            start_ms: 2100,
            end_ms: 2800,
            text: "尾声".into(),
            role: "dialogue".into(),
            speaker: None,
            typo_hint: None,
        });
        let ew = windows(&ending, &agg, &[(2100, 2800)]).unwrap();
        let end_rev = Review {
            story: "弹窗与片尾".into(),
            appearances: vec![],
            remove: vec![],
            aggressive_remove_shots: vec![],
            shots: vec![
                op(0, "系统奖励弹窗结算", false, -1),
                op(1, "人物收尾对白", false, -1),
            ],
        };
        let (end_cuts, _) = safe_removals(
            &ending,
            &agg,
            &ew,
            &end_rev,
            &[(2100, 2800)],
            &[static_motion.clone(), static_motion],
        );
        assert!(end_cuts.is_empty());
    }
}
