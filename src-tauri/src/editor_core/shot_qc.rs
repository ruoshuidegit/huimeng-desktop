//! 逐镜质检使用零基、左闭右开的真实帧区间。只在参考版本匹配后提出局部修复。
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Serialize)]
pub struct Shot {
    pub index: usize,
    pub start_frame: usize,
    pub end_frame: usize,
    pub start_ms: u64,
    pub end_ms: u64,
    pub retimed: bool,
    pub dialogue: bool,
    pub video_matches: usize,
    pub video_offset_frames: Option<i32>,
    pub audio_matches: usize,
    pub audio_offset_ms: Option<f64>,
}

impl Shot {
    pub fn new(index: usize, start_frame: usize, end_frame: usize, fps: f64) -> Self {
        Self {
            index,
            start_frame,
            end_frame,
            start_ms: (1000. * start_frame as f64 / fps).round() as u64,
            end_ms: (1000. * end_frame as f64 / fps).round() as u64,
            ..Default::default()
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Issue {
    pub kind: String,
    pub start_ms: u64,
    pub end_ms: u64,
    pub detail: String,
    pub repairable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub triage_tier: Option<String>,
}

/// 三态分级：大穿帮（转补拍）、可剪修、小细节。
pub fn classify_issue_tier(kind: &str, repairable: bool) -> &'static str {
    match kind {
        "video_mismatch" | "audio_mismatch" | "ghost_frame" | "dialogue_damage"
        | "multi_face_anomaly" => "major_reshoot",
        "duplicate_frame" | "dropped_frame" | "audio_gap" | "av_offset" | "av_drift"
        | "dialogue_conflict" | "word_boundary_cut" | "black_frame" | "freeze_frame"
        | "unexpected_black" => "trimmable",
        "silent_mouth_suspect" | "static_footstep_mismatch" | "mono_phase_cancellation"
        | "quiet_hf_hiss" | "word_boundary_tight" | "weak_audio" | "weak_video"
        | "insufficient" => "minor_detail",
        _ if repairable => "trimmable",
        _ => "minor_detail",
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TriageSummary {
    pub major_reshoot_count: usize,
    pub trimmable_count: usize,
    pub minor_detail_count: usize,
    pub recommended_tier: String,
}

pub fn summarize_triage(issues: &[Issue]) -> TriageSummary {
    let mut major = 0usize;
    let mut trim = 0usize;
    let mut minor = 0usize;
    for issue in issues {
        match issue
            .triage_tier
            .as_deref()
            .unwrap_or_else(|| classify_issue_tier(&issue.kind, issue.repairable))
        {
            "major_reshoot" => major += 1,
            "trimmable" => trim += 1,
            _ => minor += 1,
        }
    }
    let recommended_tier = if major > 0 {
        "major_reshoot"
    } else if trim > 0 {
        "trimmable"
    } else if minor > 0 {
        "minor_detail"
    } else {
        "none"
    };
    TriageSummary {
        major_reshoot_count: major,
        trimmable_count: trim,
        minor_detail_count: minor,
        recommended_tier: recommended_tier.into(),
    }
}

impl Issue {
    pub fn new(
        kind: &str,
        start_ms: u64,
        end_ms: u64,
        detail: impl Into<String>,
        repairable: bool,
    ) -> Self {
        Self {
            kind: kind.into(),
            start_ms,
            end_ms,
            detail: detail.into(),
            repairable,
            triage_tier: Some(classify_issue_tier(kind, repairable).into()),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FramePatch {
    pub start: usize,
    pub end: usize,
    pub source_start: usize,
    pub source_end: usize,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AudioPatch {
    pub start_ms: u64,
    pub end_ms: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlannedPictureSpan {
    pub start_ms: u64,
    pub end_ms: u64,
    pub kind: String,
}

/// 过滤被计划内纯黑场/定格白名单完全覆盖的误报画面问题。
pub fn filter_planned_picture_issues(
    issues: Vec<Issue>,
    planned: &[PlannedPictureSpan],
) -> Vec<Issue> {
    if planned.is_empty() {
        return issues;
    }
    issues
        .into_iter()
        .filter(|issue| {
            let is_black = issue.kind == "black_frame" || issue.kind == "unexpected_black";
            let is_freeze = issue.kind == "freeze_frame" || issue.kind == "frozen_frame";
            if !is_black && !is_freeze {
                return true;
            }
            !planned.iter().any(|span| {
                let kind_match = (is_black && span.kind == "planned_black")
                    || (is_freeze && span.kind == "planned_freeze");
                kind_match && issue.start_ms >= span.start_ms && issue.end_ms <= span.end_ms
            })
        })
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MouthActivitySample {
    pub start_ms: u64,
    pub end_ms: u64,
    pub mouth_motion: f32,
    pub upper_motion: f32,
    pub audio_rms_dbfs: f32,
}

/// 纯数学双向口型核查：识别静音或独白窗内持续嘴部活动但上脸相对稳定的嫌疑区间。
pub fn find_silent_mouth_windows(
    samples: &[MouthActivitySample],
    monologue_windows: &[Span],
) -> Vec<Issue> {
    const MIN_DURATION_MS: u64 = 400;
    const MOUTH_THRESHOLD: f32 = 6.5;
    const UPPER_RATIO_THRESHOLD: f32 = 1.65;
    const SILENCE_DBFS: f32 = -38.0;

    if samples.is_empty() {
        return Vec::new();
    }
    let mut sorted: Vec<MouthActivitySample> = samples.to_vec();
    sorted.sort_by_key(|s| s.start_ms);

    let in_monologue = |s: u64, e: u64| {
        let mid = s.saturating_add(e.saturating_sub(s) / 2);
        monologue_windows
            .iter()
            .any(|sp| sp.end_ms > sp.start_ms && sp.start_ms <= mid && mid <= sp.end_ms)
    };

    let mut issues = Vec::new();
    let mut cur_start: Option<u64> = None;
    let mut cur_end: u64 = 0;
    let mut cur_sum: f32 = 0.0;
    let mut cur_cnt: u32 = 0;
    let mut cur_mono = false;

    let flush = |cur_start: &mut Option<u64>,
                 cur_end: u64,
                 cur_sum: &mut f32,
                 cur_cnt: &mut u32,
                 cur_mono: bool,
                 issues: &mut Vec<Issue>| {
        if let Some(st) = cur_start.take() {
            if cur_end.saturating_sub(st) >= MIN_DURATION_MS && *cur_cnt > 0 {
                let avg = *cur_sum / *cur_cnt as f32;
                let ctx = if cur_mono { "独白/旁白窗" } else { "静音窗" };
                issues.push(Issue::new(
                    "silent_mouth_suspect",
                    st,
                    cur_end,
                    format!("{ctx}内检测到持续嘴部动作（口部帧差 {avg:.1}），建议核查口型/声画"),
                    false,
                ));
            }
        }
        *cur_sum = 0.0;
        *cur_cnt = 0;
    };

    for item in sorted {
        if item.end_ms <= item.start_ms {
            continue;
        }
        let ratio = item.mouth_motion / item.upper_motion.max(0.8);
        let mono = in_monologue(item.start_ms, item.end_ms);
        let is_hit = item.mouth_motion >= MOUTH_THRESHOLD
            && ratio >= UPPER_RATIO_THRESHOLD
            && (item.audio_rms_dbfs < SILENCE_DBFS || mono);
        if !is_hit {
            flush(&mut cur_start, cur_end, &mut cur_sum, &mut cur_cnt, cur_mono, &mut issues);
            continue;
        }
        if let Some(_st) = cur_start {
            if item.start_ms <= cur_end.saturating_add(220) {
                cur_end = cur_end.max(item.end_ms);
                cur_sum += item.mouth_motion;
                cur_cnt += 1;
                cur_mono |= mono;
                continue;
            }
        }
        flush(&mut cur_start, cur_end, &mut cur_sum, &mut cur_cnt, cur_mono, &mut issues);
        cur_start = Some(item.start_ms);
        cur_end = item.end_ms;
        cur_sum = item.mouth_motion;
        cur_cnt = 1;
        cur_mono = mono;
    }
    flush(&mut cur_start, cur_end, &mut cur_sum, &mut cur_cnt, cur_mono, &mut issues);
    issues
}

/// 结合已知人脸千分比框解码低帧率灰度流与 16 kHz 单声道音频，定位嘴动无声嫌疑区间。
pub fn detect_silent_mouth_suspects(
    tools: &FfmpegTools,
    video: &Path,
    face_boxes: &[(u64, u64, [u16; 4])],
    monologue_windows: &[Span],
) -> Result<Vec<Issue>, EditorError> {
    if face_boxes.is_empty() {
        return Ok(Vec::new());
    }
    const W: usize = 160;
    const H: usize = 90;
    const FPS: f64 = 6.0;
    const RATE: usize = 16_000;
    let mut all_samples = Vec::new();
    for &(seg_start, seg_end, box_pm) in face_boxes {
        if seg_end <= seg_start + 400 || box_pm[2] <= box_pm[0] || box_pm[3] <= box_pm[1] {
            continue;
        }
        let dur_s = (seg_end - seg_start) as f64 / 1000.0;
        let ss_s = seg_start as f64 / 1000.0;
        let v_out = super::ffmpeg::make_command(&tools.ffmpeg_bin)
            .args([
                "-nostdin", "-v", "error", "-protocol_whitelist", "file,pipe",
                "-ss", &format!("{ss_s:.3}"), "-t", &format!("{dur_s:.3}"), "-i",
            ])
            .arg(video)
            .args([
                "-map", "0:v:0", "-an", "-sn", "-dn",
                "-vf", &format!("fps={FPS:.1},scale={W}:{H}:flags=area"),
                "-frames:v", "180", "-pix_fmt", "gray", "-f", "rawvideo", "-",
            ])
            .output()
            .ok();
        let a_out = super::ffmpeg::make_command(&tools.ffmpeg_bin)
            .args([
                "-nostdin", "-v", "error", "-protocol_whitelist", "file,pipe",
                "-ss", &format!("{ss_s:.3}"), "-t", &format!("{dur_s:.3}"), "-i",
            ])
            .arg(video)
            .args([
                "-map", "0:a:0", "-vn", "-sn", "-dn",
                "-ac", "1", "-ar", &RATE.to_string(), "-f", "f32le", "-",
            ])
            .output()
            .ok();
        let (Some(v_out), Some(a_out)) = (v_out, a_out) else {
            continue;
        };
        let frame_bytes = W * H;
        if !v_out.status.success() || !a_out.status.success() || v_out.stdout.len() < frame_bytes * 2 {
            continue;
        }
        let pcm: Vec<f32> = a_out
            .stdout
            .chunks_exact(4)
            .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .collect();
        let n_frames = v_out.stdout.len() / frame_bytes;
        let fx = box_pm[0] as f32 / 1000.0;
        let fy = box_pm[1] as f32 / 1000.0;
        let fw = (box_pm[2] - box_pm[0]) as f32 / 1000.0;
        let fh = (box_pm[3] - box_pm[1]) as f32 / 1000.0;
        let roi_diff = |prev: &[u8], curr: &[u8], x0r: f32, y0r: f32, x1r: f32, y1r: f32| -> f32 {
            let x0 = ((x0r * W as f32).round() as usize).min(W - 1);
            let x1 = ((x1r * W as f32).round() as usize).max(x0 + 1).min(W);
            let y0 = ((y0r * H as f32).round() as usize).min(H - 1);
            let y1 = ((y1r * H as f32).round() as usize).max(y0 + 1).min(H);
            let mut sum = 0.0f32;
            let mut cnt = 0usize;
            for y in y0..y1 {
                let row = y * W;
                for x in x0..x1 {
                    sum += (curr[row + x] as f32 - prev[row + x] as f32).abs();
                    cnt += 1;
                }
            }
            if cnt == 0 { 0.0 } else { sum / cnt as f32 }
        };
        let step_ms = 1000.0 / FPS;
        for i in 1..n_frames {
            let prev = &v_out.stdout[(i - 1) * frame_bytes..i * frame_bytes];
            let curr = &v_out.stdout[i * frame_bytes..(i + 1) * frame_bytes];
            let rel_s = ((i - 1) as f64 * step_ms).round() as u64;
            let rel_e = (i as f64 * step_ms).round() as u64;
            let mouth_motion = roi_diff(prev, curr, fx + 0.18 * fw, fy + 0.58 * fh, fx + 0.82 * fw, fy + 0.96 * fh);
            let upper_motion = roi_diff(prev, curr, fx + 0.15 * fw, fy + 0.08 * fh, fx + 0.85 * fw, fy + 0.45 * fh);
            let a_lo = ((rel_s as usize) * 16).min(pcm.len());
            let a_hi = ((rel_e as usize) * 16).max(a_lo).min(pcm.len());
            let rms = if a_hi > a_lo {
                (pcm[a_lo..a_hi].iter().map(|v| v * v).sum::<f32>() / (a_hi - a_lo) as f32).sqrt()
            } else {
                0.0
            };
            let audio_rms_dbfs = 20.0 * rms.max(1e-6).log10();
            all_samples.push(MouthActivitySample {
                start_ms: seg_start + rel_s,
                end_ms: seg_start + rel_e,
                mouth_motion,
                upper_motion,
                audio_rms_dbfs,
            });
        }
    }
    Ok(find_silent_mouth_windows(&all_samples, monologue_windows))
}

/// 静态检查主轨切点是否切入字幕区间内部，或向内裁剪后起止余量过紧。
pub fn audit_subtitle_cut_boundaries(project: &ProjectFile) -> Vec<Issue> {
    let mut issues = Vec::new();
    let Some(track) = project.primary_video_track() else {
        return issues;
    };
    let mut clips = track.clips.clone();
    clips.sort_by_key(|c| c.start_ms);
    let total_dur = project.total_duration_ms();
    for clip in &clips {
        let clip_start = clip.start_ms;
        let clip_end = clip.end_ms();
        for cue in &project.subtitles {
            if cue.end_ms <= cue.start_ms {
                continue;
            }
            if cue.start_ms < clip_start && clip_start < cue.end_ms {
                issues.push(Issue::new(
                    "word_boundary_cut",
                    clip_start,
                    clip_start.saturating_add(1),
                    format!("入点切在字幕「{}」内部", cue.text.chars().take(12).collect::<String>()),
                    false,
                ));
            }
            if cue.start_ms < clip_end && clip_end < cue.end_ms {
                issues.push(Issue::new(
                    "word_boundary_cut",
                    clip_end,
                    clip_end.saturating_add(1),
                    format!("出点切在字幕「{}」内部", cue.text.chars().take(12).collect::<String>()),
                    false,
                ));
            }
            if clip_start > 0 && cue.start_ms >= clip_start && cue.start_ms - clip_start < 50 && cue.end_ms <= clip_end {
                issues.push(Issue::new(
                    "word_boundary_margin",
                    clip_start,
                    cue.start_ms,
                    format!("入点距字幕「{}」首字不足 50ms", cue.text.chars().take(12).collect::<String>()),
                    false,
                ));
            }
            if clip_end < total_dur && cue.end_ms <= clip_end && clip_end - cue.end_ms < 80 && cue.start_ms >= clip_start {
                issues.push(Issue::new(
                    "word_boundary_margin",
                    cue.end_ms,
                    clip_end,
                    format!("出点距字幕「{}」末字不足 80ms", cue.text.chars().take(12).collect::<String>()),
                    false,
                ));
            }
        }
    }
    issues
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Span {
    pub start_ms: u64,
    pub end_ms: u64,
}

#[derive(Debug, Default)]
pub struct VideoScan {
    pub timed_gaps: bool,
    pub frames: usize,
    pub reference_frames: usize,
    pub matched_frames: usize,
    pub compatible: bool,
    pub issues: Vec<Issue>,
    pub patches: Vec<FramePatch>,
}

#[derive(Debug, Default)]
pub struct AudioScan {
    pub compatible: bool,
    pub windows: usize,
    pub matched_windows: usize,
    pub protected_windows: usize,
    pub matched_protected: usize,
    pub issues: Vec<Issue>,
    pub patches: Vec<AudioPatch>,
}

use super::{
    av_measure::Measurements,
    av_sync::{SyncReport, SyncStatus},
    dialogue,
    ffmpeg::FfmpegTools,
    model::{DraftStatus, EditOp, EditorError, ProjectFile},
    speed_apply,
};
use std::path::Path;

#[derive(Clone, Debug, Serialize, Default)]
pub struct Audit {
    pub fps: f64,
    pub shots: Vec<Shot>,
    pub issues: Vec<Issue>,
    pub frames: usize,
    pub reference_frames: usize,
    pub matched_frames: usize,
    pub windows: usize,
    pub matched_windows: usize,
    pub protected_windows: usize,
    pub matched_protected: usize,
    pub dialogue_spans: usize,
    pub subtitle_count: usize,
    pub from_plan: bool,
    pub frame_repairs: usize,
    pub audio_repairs: usize,
    pub passed: bool,
    pub can_repair: bool,
    #[serde(skip)]
    pub(super) frame_patches: Vec<FramePatch>,
    #[serde(skip)]
    pub(super) audio_patches: Vec<AudioPatch>,
    #[serde(skip)]
    pub(super) shift: Option<f64>,
}

impl Audit {
    pub(super) fn has_content_repair(&self) -> bool {
        self.frame_repairs > 0 || self.audio_repairs > 0
    }
}

fn spans(project: &ProjectFile) -> Vec<Span> {
    project
        .subtitles
        .iter()
        .filter_map(|c| project.shift_interval_for_time_jumps(c.start_ms, c.end_ms))
        .map(|(start_ms, end_ms)| Span { start_ms, end_ms })
        .chain(
            project
                .audio_clips
                .iter()
                .filter(|c| c.track_id == "a2" && !c.muted && c.volume > 0.)
                .filter_map(|c| project.shift_interval_for_time_jumps(c.start_ms, c.end_ms()))
                .map(|(start_ms, end_ms)| Span { start_ms, end_ms }),
        )
        .filter(|s| s.end_ms > s.start_ms)
        .collect()
}

fn project_shots(p: &ProjectFile, audit: &mut Audit) -> Result<(), EditorError> {
    let fps = audit.fps;
    let frame = |t: u64| (t as f64 * fps / 1000.).round() as usize;
    audit.subtitle_count = p.subtitles.len();
    let Some(track) = p.primary_video_track() else {
        return Err(EditorError::invalid_input("当前工程没有可核对的画面"));
    };
    for snap in p.undo_stack.iter().rev() {
        let Some(id) = &snap.polish_draft_id else {
            continue;
        };
        let Some(draft) = p
            .pending_drafts
            .iter()
            .find(|d| d.status == DraftStatus::Applied && &d.draft_id == id)
        else {
            continue;
        };
        let [EditOp::SmartPolish { plan }] = draft.ops.as_slice() else {
            continue;
        };
        let Some(timing) = speed_apply::audit_clock(p, snap, plan)? else {
            break;
        };
        let mut edges = vec![0];
        let mut modified = vec![];
        for ((a, b), choice) in timing.iter().copied().zip(&plan.decisions) {
            let mut start = frame(a);
            // 同一原速素材的连续镜头共享片段起点，不能给每一镜独立舍入。
            if let Some(c) = track
                .clips
                .iter()
                .find(|c| c.start_ms <= a && a < c.end_ms())
            {
                if (c.speed - 1.).abs() < 1e-6
                    && p.find_media(&c.media_id)
                        .is_some_and(|m| (m.fps - fps).abs() < 0.001)
                {
                    let advance = a - c.start_ms;
                    start = frame(c.start_ms)
                        + frame(c.source_in_ms.saturating_add(advance))
                            .saturating_sub(frame(c.source_in_ms));
                }
            }
            edges.push(start);
            if !choice.points.is_empty() {
                modified.push((a, b));
            }
        }
        for c in &track.clips {
            edges.extend([frame(c.start_ms), frame(c.end_ms())]);
        }
        edges.sort_unstable();
        edges.dedup();
        for (i, t) in edges.windows(2).enumerate() {
            let raw_s = (t[0] as f64 * 1000. / fps).round() as u64;
            let raw_e = (t[1] as f64 * 1000. / fps).round() as u64;
            let (s_ms, e_ms) = p
                .shift_interval_for_time_jumps(raw_s, raw_e)
                .unwrap_or_else(|| {
                    (
                        p.shift_ms_for_time_jumps(raw_s),
                        p.shift_ms_for_time_jumps(raw_e),
                    )
                });
            let s_f = frame(s_ms);
            let e_f = frame(e_ms).max(s_f + 1);
            let mut shot = Shot::new(i + 1, s_f, e_f, fps);
            shot.retimed = modified
                .iter()
                .any(|&(a, b)| frame(a) < t[1] && t[0] < frame(b));
            audit.shots.push(shot);
        }
        // 只把可追溯至上次应用、尚未再次手改的对白当作强约束。
        if p.revision == snap.revision.saturating_add(1) {
            for cue in &snap.subtitles {
                let start = cue.start_ms;
                let end = cue.end_ms;
                let removed = plan
                    .removals
                    .iter()
                    .any(|r| r.start_ms < end && start < r.end_ms);
                let changed = plan
                    .decisions
                    .iter()
                    .any(|d| d.start_ms < end && start < d.end_ms && !d.points.is_empty());
                let project_time = |ms: u64| {
                    let mut pos = ms;
                    for (d, &(a, b)) in plan.decisions.iter().zip(&timing) {
                        if ms < d.start_ms {
                            break;
                        }
                        if ms <= d.end_ms {
                            return a + (ms - d.start_ms).min(b - a);
                        }
                        pos = b.saturating_add(ms - d.end_ms);
                    }
                    pos
                };
                let (a, b) = (project_time(start), project_time(end));
                let kept = p.subtitles.iter().any(|t| {
                    t.cue_id == cue.cue_id
                        && t.text == cue.text
                        && t.start_ms.abs_diff(a) <= 1
                        && t.end_ms.abs_diff(b) <= 1
                });
                if removed || changed || !kept {
                    audit.issues.push(Issue::new("dialogue_conflict",a,b,
                        "精剪前后的对白文字、原速范围或起止时间不一致。请核对工程或使用完整同版参考。",false));
                }
            }
        }
        audit.from_plan = true;
        break;
    }
    Ok(())
}

fn overlaps(shot: &Shot, interval: Span) -> bool {
    shot.start_ms < interval.end_ms && interval.start_ms < shot.end_ms
}

fn middle(values: &mut [f64]) -> f64 {
    values.sort_by(f64::total_cmp);
    (values[values.len() / 2] + values[(values.len() - 1) / 2]) / 2.
}

// 缺少或插入一帧会令后续图像时间偏离，无法用音画差确定原声应移动多少。
// 仅在画面已找到可逆的局部编辑、或音频存在孤立异常时从分散的原声锚点重估固定项。
fn audio_anchor(data: &Measurements) -> Option<f64> {
    let mut anchors: Vec<_> = data
        .points
        .iter()
        .filter_map(|p| {
            p.audio_delay_ms
                .filter(|d| d.is_finite() && p.audio_confidence >= 0.6)
                .map(|d| (p.at_ms, d))
        })
        .collect();
    if anchors.len() < 4 {
        return None;
    }
    let center = middle(&mut anchors.iter().map(|p| p.1).collect::<Vec<_>>());
    let count = anchors.len();
    anchors.retain(|p| (p.1 - center).abs() <= 3.);
    if anchors.len() < 4
        || anchors.len() * 4 < count * 3
        || anchors.last()?.0 - anchors.first()?.0 < data.reference_duration_ms * 0.5
    {
        return None;
    }
    Some(middle(&mut anchors.iter().map(|p| p.1).collect::<Vec<_>>()))
}

fn reference_speech(
    tools: &FfmpegTools,
    reference: &Path,
    len: u64,
) -> Result<Vec<Span>, EditorError> {
    if !super::ffmpeg::probe_media(tools, reference)?.has_audio {
        return Ok(Vec::new());
    }
    Ok(dialogue::scan(tools, reference, 0, len)?
        .into_iter()
        .map(|(start_ms, end_ms)| Span { start_ms, end_ms })
        .collect())
}

pub(super) fn scan(
    tools: &FfmpegTools,
    reference: &Path,
    video: &Path,
    project: Option<&ProjectFile>,
    progress: &impl Fn(&str),
) -> Result<SyncReport, EditorError> {
    progress("比对全片画面与声音时钟");
    let (data, pictures) = super::av_measure::measure(tools, reference, video)?;
    let fps = data.reference_fps;
    let duration = data.reference_duration_ms.round() as u64;
    let raw_anchor = audio_anchor(&data);
    let rate_ok = (fps - data.candidate_fps).abs() < 0.01;
    let mut result = super::av_sync::classify(data);
    let mut audit = Audit {
        fps,
        ..Default::default()
    };
    if let Some(p) = project {
        project_shots(p, &mut audit)?;
    }
    progress("逐帧核对重帧、掉帧和跨镜重影");
    let picture = super::shot_picture::inspect(pictures, fps, &mut audit.shots)?;
    audit.frames = picture.frames;
    audit.reference_frames = picture.reference_frames;
    audit.matched_frames = picture.matched_frames;
    if !rate_ok && !picture.timed_gaps {
        audit.issues.push(Issue::new(
            "video_mismatch",
            0,
            duration,
            "参考和成片帧率不同，无法逐帧确认缺失或重复。请选择同帧率参考片。",
            false,
        ));
        result.status = SyncStatus::Mismatch;
        result.message = "帧率不同，暂停逐镜修复。".into();
        result.audit = Some(audit);
        return Ok(result);
    }
    audit.frame_patches = picture.patches;
    audit.frame_repairs = audit.frame_patches.len();
    audit.issues.extend(picture.issues);
    // 已定位的图像缺帧会改变后续的音画差，但音轨自身可能没有变化。
    // 先剔除画面移位，再以本次波形实测值安排平移和局部修复。
    let independent = audit
        .frame_patches
        .iter()
        .any(|p| p.end - p.start != p.source_end - p.source_start);
    let offset = if independent {
        raw_anchor
    } else {
        result.offset_ms.or(raw_anchor)
    };
    let mut dialogue = project.map(spans).unwrap_or_default();
    if dialogue.is_empty() {
        dialogue = reference_speech(tools, reference, duration)?;
    }
    dialogue.sort_by_key(|s| s.start_ms);
    audit.dialogue_spans = dialogue.len();
    for shot in &mut audit.shots {
        shot.dialogue = dialogue.iter().any(|&s| overlaps(shot, s));
        if !audit.from_plan {
            if let Some(track) = project.and_then(ProjectFile::primary_video_track) {
                shot.retimed = track.clips.iter().any(|c| {
                    (c.speed != 1. || c.media_id.starts_with("speed_"))
                        && c.start_ms < shot.end_ms
                        && shot.start_ms < c.end_ms()
                });
            }
        }
    }
    progress("逐镜检查断音、对白保护和音画同步");
    let sound = super::shot_sound::inspect(
        tools,
        reference,
        video,
        &mut audit.shots,
        &dialogue,
        offset.unwrap_or(0.),
    )?;
    audit.windows = sound.windows;
    audit.matched_windows = sound.matched_windows;
    audit.protected_windows = sound.protected_windows;
    audit.matched_protected = sound.matched_protected;
    audit.audio_patches = sound.patches;
    audit.audio_repairs = audit.audio_patches.len();
    audit.issues.extend(sound.issues);
    let deadband = (200. / fps).clamp(5., 10.);
    let content = audit.has_content_repair();
    let strong = picture.compatible
        && sound.compatible
        && !audit.shots.is_empty()
        && audit.reference_frames > 0
        && audit.frames > 0
        && audit.matched_frames > 0
        && audit.matched_windows > 0;
    // 即使单点偏移与切点相邻，仍要求画面映射与声音证据分别成立。
    // 已解释的局部编辑允许先修复再检查，绝不对未知漂移套用全片平移。
    let got_clock = matches!(result.status, SyncStatus::Aligned | SyncStatus::Detected)
        || (content && raw_anchor.is_some() && (independent || audit.audio_repairs > 0));
    let trustworthy = strong && got_clock && offset.is_some();
    if trustworthy {
        let value = offset.unwrap();
        result.offset_ms = Some((value * 1000.).round() / 1000. + 0.);
        if value.abs() > deadband {
            audit.shift = Some(value);
            audit.issues.push(Issue::new(
                "av_offset",
                0,
                duration,
                format!(
                    "原声{} {:.2} 毫秒，将按音轨采样率平移",
                    if value > 0. { "滞后" } else { "提前" },
                    value.abs()
                ),
                true,
            ));
        }
    }
    if !trustworthy && !audit.issues.iter().any(|i| !i.repairable) {
        let drift = result.status == SyncStatus::Drift;
        audit.issues.push(Issue::new(
            if drift { "av_drift" } else { "insufficient" },
            0,
            duration,
            if drift {
                "不同时间段漂移不一致，无法安全整体平移"
            } else {
                "没有足够的同版画面和声音证据，无法安全修复"
            },
            false,
        ));
    }
    for shot in &audit.shots {
        let (Some(audio), Some(video)) = (shot.audio_offset_ms, shot.video_offset_frames) else {
            continue;
        };
        let delta = audio - offset.unwrap_or(0.) - video as f64 * 1000. / fps;
        if delta.abs() > (1000. / fps * 0.75).max(22.)
            && !independent
            && !audit.issues.iter().any(|i| {
                i.kind != "av_offset" && i.start_ms < shot.end_ms && shot.start_ms < i.end_ms
            })
        {
            audit.issues.push(Issue::new(
                "av_drift",
                shot.start_ms,
                shot.end_ms,
                format!(
                    "第 {} 镜局部音画偏差 {:.1} 毫秒，请核对切点与速度",
                    shot.index, delta
                ),
                false,
            ));
        }
    }
    audit.issues.sort_by_key(|i| i.start_ms);
    audit.passed = trustworthy
        && audit.issues.is_empty()
        && !content
        && audit.frames == audit.reference_frames;
    audit.can_repair = trustworthy
        && (content || audit.shift.is_some())
        && audit.issues.iter().all(|i| i.repairable);
    if audit.passed {
        result.status = SyncStatus::Aligned;
        result.message = format!("{} 镜复核通过，未发现需要修复的偏差。", audit.shots.len());
    } else if audit.can_repair {
        result.status = SyncStatus::Detected;
        result.message = if content {
            "已定位受损区间，可从同版参考修补并复检。"
        } else {
            "发现稳定偏移，可无损校准并复检。"
        }
        .into();
    } else {
        result.status = if audit
            .issues
            .iter()
            .any(|i| matches!(i.kind.as_str(), "audio_mismatch" | "video_mismatch"))
        {
            SyncStatus::Mismatch
        } else if result.status == SyncStatus::Drift
            || audit.issues.iter().any(|i| i.kind == "av_drift")
        {
            SyncStatus::Drift
        } else if result.status == SyncStatus::Mismatch {
            SyncStatus::Mismatch
        } else {
            SyncStatus::Uncertain
        };
        result.message = "逐镜检查仍有疑点，未输出修复副本。请查看问题位置并核对同版参考。".into();
    }
    result.audit = Some(audit);
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::editor_core::{
        av_measure::MeasurePoint,
        model::{
            init_project_from_media, push_project_snapshot, EditDraft, MediaAsset, SubtitleCue,
        },
        smart_polish::{SmartDecision, SmartPlan},
    };

    fn edited() -> ProjectFile {
        let mut p = init_project_from_media(
            Some("质检时间线".into()),
            MediaAsset {
                media_id: "a".into(),
                path: "source.mp4".into(),
                duration_ms: 6000,
                width: 640,
                height: 360,
                fps: 24.,
                has_audio: true,
                size_bytes: 1024,
                sha256_prefix: "12345".into(),
                preview: None,
            },
        );
        p.subtitles.push(SubtitleCue {
            cue_id: "line".into(),
            start_ms: 2500,
            end_ms: 4500,
            text: "对白".into(),
            role: "dialogue".into(),
            speaker: None,
            typo_hint: None,
        });
        let clip_id = p.tracks[0].clips[0].clip_id.clone();
        let decisions = (0..3)
            .map(|i| SmartDecision {
                clip_id: clip_id.clone(),
                start_ms: i * 2000,
                end_ms: (i + 1) * 2000,
                duration_ms: if i == 0 { 1000 } else { 2000 },
                points: if i == 0 {
                    vec![(0, 2.), (2000, 2.)]
                } else {
                    vec![]
                },
                ..Default::default()
            })
            .collect();
        let plan = SmartPlan {
            before_ms: 6000,
            duration_ms: 5000,
            decisions,
            ..Default::default()
        };
        push_project_snapshot(&mut p, "质检");
        p.undo_stack.last_mut().unwrap().polish_draft_id = Some("draft".into());
        speed_apply::apply(&mut p, &plan).unwrap();
        p.pending_drafts.push(EditDraft {
            draft_id: "draft".into(),
            source: "smart_polish".into(),
            base_revision: p.revision,
            author: "codex".into(),
            summary: String::new(),
            status: DraftStatus::Applied,
            ops: vec![EditOp::SmartPolish { plan }],
            warnings: vec![],
            resolves_note_ids: vec![],
            created_at: String::new(),
        });
        p.revision += 1;
        p
    }

    #[test]
    fn cuts_survive_unchanged_clip_merging_and_retiming() {
        let p = edited();
        assert_eq!(p.tracks[0].clips.len(), 2);
        let mut a = Audit {
            fps: 24.,
            ..Default::default()
        };
        project_shots(&p, &mut a).unwrap();
        assert!(a.from_plan && a.issues.is_empty());
        assert_eq!(
            a.shots
                .iter()
                .map(|s| (s.start_frame, s.end_frame, s.retimed))
                .collect::<Vec<_>>(),
            vec![(0, 24, true), (24, 72, false), (72, 120, false)]
        );
        assert_eq!(
            spans(&p),
            [Span {
                start_ms: 1500,
                end_ms: 3500
            }]
        );
    }
    #[test]
    fn voice_boundaries_and_unrelated_revisions_are_not_silently_trusted() {
        let mut p = edited();
        p.subtitles[0].start_ms += 150;
        let mut a = Audit {
            fps: 24.,
            ..Default::default()
        };
        project_shots(&p, &mut a).unwrap();
        assert_eq!(a.issues[0].kind, "dialogue_conflict");
        assert!(!a.issues[0].repairable);
        p.tracks[0].clips[1].source_in_ms = 1100;
        let mut b = Audit {
            fps: 24.,
            ..Default::default()
        };
        project_shots(&p, &mut b).unwrap();
        assert!(!b.from_plan && b.shots.is_empty());
    }
    #[test]
    fn independent_clock_needs_consensus_across_the_whole_film() {
        let mut data = Measurements {
            reference_duration_ms: 10000.,
            ..Default::default()
        };
        for (i, d) in [94., 94.1, 94.2, 93.9, 94., 94.1].into_iter().enumerate() {
            data.points.push(MeasurePoint {
                at_ms: i as f64 * 1800. + 100.,
                audio_delay_ms: Some(d),
                audio_confidence: 0.9,
                ..Default::default()
            });
        }
        assert!((audio_anchor(&data).unwrap() - 94.05).abs() < 0.01);
        for p in &mut data.points[3..] {
            p.audio_delay_ms = Some(-70.);
        }
        assert!(audio_anchor(&data).is_none());
        for p in &mut data.points {
            p.audio_delay_ms = Some(60.);
            p.at_ms /= 9.;
        }
        assert!(audio_anchor(&data).is_none());
    }

    #[test]
    fn subtitle_cut_boundaries_and_planned_picture_whitelist() {
        let mut p = edited();
        // 第一镜 0..1000，第二镜 1000..5000；构造一条被切开在 1000ms 的字幕。
        p.subtitles.push(SubtitleCue {
            cue_id: "cut_mid".into(),
            start_ms: 800,
            end_ms: 1200,
            text: "被切开的台词".into(),
            role: "dialogue".into(),
            speaker: None,
            typo_hint: None,
        });
        let issues = audit_subtitle_cut_boundaries(&p);
        assert!(issues.iter().any(|i| i.kind == "word_boundary_cut" && i.start_ms == 1000));

        let raw = vec![
            Issue::new("black_frame", 1000, 1500, "计划内闪黑", false),
            Issue::new("black_frame", 2000, 2600, "意外黑帧", false),
            Issue::new("freeze_frame", 4200, 5000, "计划内定格", false),
        ];
        let planned = vec![
            PlannedPictureSpan { start_ms: 1000, end_ms: 1500, kind: "planned_black".into() },
            PlannedPictureSpan { start_ms: 4200, end_ms: 5000, kind: "planned_freeze".into() },
        ];
        let kept = filter_planned_picture_issues(raw, &planned);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].start_ms, 2000);
    }

    #[test]
    fn silent_mouth_detector_flags_silent_and_monologue_windows_only() {
        let silent = vec![
            MouthActivitySample { start_ms: 0, end_ms: 200, mouth_motion: 12.0, upper_motion: 1.0, audio_rms_dbfs: -52.0 },
            MouthActivitySample { start_ms: 200, end_ms: 400, mouth_motion: 11.5, upper_motion: 1.1, audio_rms_dbfs: -50.0 },
            MouthActivitySample { start_ms: 400, end_ms: 600, mouth_motion: 13.0, upper_motion: 0.9, audio_rms_dbfs: -54.0 },
        ];
        let hits = find_silent_mouth_windows(&silent, &[]);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].kind, "silent_mouth_suspect");
        assert!(!hits[0].repairable);

        let mono = vec![
            MouthActivitySample { start_ms: 1000, end_ms: 1250, mouth_motion: 10.0, upper_motion: 1.0, audio_rms_dbfs: -18.0 },
            MouthActivitySample { start_ms: 1250, end_ms: 1500, mouth_motion: 10.5, upper_motion: 1.0, audio_rms_dbfs: -18.0 },
        ];
        assert!(find_silent_mouth_windows(&mono, &[]).is_empty());
        assert_eq!(find_silent_mouth_windows(&mono, &[Span { start_ms: 900, end_ms: 1800 }]).len(), 1);

        let head_pan = vec![
            MouthActivitySample { start_ms: 0, end_ms: 300, mouth_motion: 12.0, upper_motion: 11.0, audio_rms_dbfs: -55.0 },
            MouthActivitySample { start_ms: 300, end_ms: 600, mouth_motion: 12.0, upper_motion: 11.0, audio_rms_dbfs: -55.0 },
        ];
        assert!(find_silent_mouth_windows(&head_pan, &[]).is_empty());
    }

    #[test]
    fn issue_triage_classifies_three_tiers_and_summarizes() {
        let major = Issue::new("video_mismatch", 0, 1000, "画面严重穿帮", false);
        let trim = Issue::new("duplicate_frame", 1000, 1100, "重帧", true);
        let minor = Issue::new("silent_mouth_suspect", 1200, 1800, "嘴动无声", false);
        assert_eq!(major.triage_tier.as_deref(), Some("major_reshoot"));
        assert_eq!(trim.triage_tier.as_deref(), Some("trimmable"));
        assert_eq!(minor.triage_tier.as_deref(), Some("minor_detail"));

        let summary = summarize_triage(&[major, trim, minor]);
        assert_eq!(summary.major_reshoot_count, 1);
        assert_eq!(summary.trimmable_count, 1);
        assert_eq!(summary.minor_detail_count, 1);
        assert_eq!(summary.recommended_tier, "major_reshoot");
        assert_eq!(summarize_triage(&[]).recommended_tier, "none");
    }
}
