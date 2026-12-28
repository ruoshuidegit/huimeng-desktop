use std::collections::HashSet;

use super::model::{
    now_iso, push_project_snapshot, stable_uuid, AudioClip, AuditFinding, DraftStatus, EditDraft,
    EditOp, EditorError, GainPoint, OverlayItem, ProjectFile, SubtitleCue, TimelineMarker,
    TrackClip, MAX_GAIN_POINTS, MAX_TIMELINE_MARKERS, MAX_TRACK_CLIPS,
};

fn ranges_overlap(a_start: u64, a_end: u64, b_start: u64, b_end: u64) -> bool {
    a_start < b_end && b_start < a_end
}

/// Collect protected speech intervals from subtitle cues, verified VAD speech spans,
/// or sparse non-silent spans (avoiding treating continuous rain/engine noise as 100% speech).
pub fn speech_protected_spans(project: &ProjectFile) -> Vec<(u64, u64)> {
    let mut spans: Vec<(u64, u64)> = project
        .subtitles
        .iter()
        .filter(|c| c.end_ms > c.start_ms)
        .map(|c| (c.start_ms, c.end_ms))
        .collect();
    for clip in &project.audio_clips {
        if clip.track_id == "a2" && !clip.muted && clip.duration_ms > 0 && clip.stem_origin.as_deref() != Some("separated") {
            spans.push((clip.start_ms, clip.end_ms()));
        }
    }
    let total_dur = project.total_duration_ms();
    if let Some(analysis) = &project.last_analysis {
        if let Some(vad_speech) = &analysis.speech_spans {
            spans.extend(vad_speech.iter().copied().filter(|(s, e)| e > s));
        } else if spans.is_empty() {
            // 仅当无字幕且无 VAD 人声区间时才回退 raw non_silent_spans，且排除 >=85% 的持续环境噪（雨声/引擎）。
            let raw: Vec<(u64, u64)> = analysis
                .non_silent_spans
                .iter()
                .copied()
                .filter(|(s, e)| e > s)
                .collect();
            let merged_raw = merge_intervals(raw);
            let covered: u64 = merged_raw.iter().map(|(s, e)| e - s).sum();
            if total_dur == 0 || (covered as f64) < (total_dur as f64) * 0.85 {
                spans.extend(merged_raw);
            }
        }
    }
    merge_intervals(spans)
}

pub fn merge_intervals(mut spans: Vec<(u64, u64)>) -> Vec<(u64, u64)> {
    if spans.is_empty() {
        return spans;
    }
    spans.sort_by_key(|(s, e)| (*s, *e));
    let mut merged = Vec::with_capacity(spans.len());
    let mut cur = spans[0];
    for (s, e) in spans.into_iter().skip(1) {
        if s <= cur.1 {
            cur.1 = cur.1.max(e);
        } else {
            merged.push(cur);
            cur = (s, e);
        }
    }
    merged.push(cur);
    merged
}

pub fn overlaps_speech(project: &ProjectFile, start_ms: u64, end_ms: u64) -> bool {
    speech_protected_spans(project)
        .into_iter()
        .any(|(s, e)| ranges_overlap(start_ms, end_ms, s, e))
}

fn push_snapshot(project: &mut ProjectFile, label: impl Into<String>) {
    push_project_snapshot(project, label);
}

/// Validate and queue a transactional draft without mutating active tracks yet.
pub fn propose_draft(
    project: &mut ProjectFile,
    expected_revision: u64,
    source: &str,
    author: &str,
    summary: &str,
    ops: Vec<EditOp>,
) -> Result<EditDraft, EditorError> {
    propose_draft_with_notes(project, expected_revision, source, author, summary, ops, Vec::new())
}

pub fn propose_draft_with_notes(
    project: &mut ProjectFile,
    expected_revision: u64,
    source: &str,
    author: &str,
    summary: &str,
    ops: Vec<EditOp>,
    resolves_note_ids: Vec<String>,
) -> Result<EditDraft, EditorError> {
    if expected_revision != project.revision {
        return Err(EditorError::revision_conflict(
            expected_revision,
            project.revision,
        ));
    }
    if ops.is_empty() {
        return Err(EditorError::invalid_input("草案操作列表不能为空"));
    }

    // Dry-run against a clone so invalid/conflicting drafts are caught upfront.
    let mut sandbox = project.clone();
    let warnings = execute_ops(&mut sandbox, &ops)?;

    let draft_id = stable_uuid(
        &project.project_id,
        &format!("draft:{}:{}:{}", project.revision, author, now_iso()),
    );
    let clean_notes: Vec<String> = resolves_note_ids
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let draft = EditDraft {
        draft_id,
        base_revision: project.revision,
        source: source.to_string(),
        author: author.to_string(),
        summary: summary.to_string(),
        status: DraftStatus::Pending,
        ops,
        warnings,
        resolves_note_ids: clean_notes,
        created_at: now_iso(),
    };
    project.pending_drafts.push(draft.clone());
    project.touch();
    Ok(draft)
}

/// Apply an existing pending draft atomically and bump `revision`.
pub fn apply_draft(
    project: &mut ProjectFile,
    draft_id: &str,
    expected_revision: Option<u64>,
) -> Result<EditDraft, EditorError> {
    apply_draft_with_options(project, draft_id, expected_revision, false)
}

/// Apply an existing pending draft, optionally rebasing across orthogonal audio/score/mix edits.
pub fn apply_draft_with_options(
    project: &mut ProjectFile,
    draft_id: &str,
    expected_revision: Option<u64>,
    allow_rebase: bool,
) -> Result<EditDraft, EditorError> {
    if let Some(exp) = expected_revision {
        if exp != project.revision {
            return Err(EditorError::revision_conflict(exp, project.revision));
        }
    }
    let idx = project
        .pending_drafts
        .iter()
        .position(|d| d.draft_id == draft_id)
        .ok_or_else(|| EditorError::not_found(format!("未找到草案: {draft_id}")))?;
    let mut draft = project.pending_drafts[idx].clone();
    if draft.status != DraftStatus::Pending {
        return Err(EditorError::invalid_input(format!(
            "草案 {draft_id} 当前状态不可应用"
        )));
    }
    if draft.base_revision != project.revision {
        let can_try_rebase = allow_rebase || expected_revision == Some(project.revision);
        let orthogonal_ok = if can_try_rebase && draft.base_revision < project.revision {
            project
                .undo_stack
                .iter()
                .rev()
                .find(|s| s.revision == draft.base_revision)
                .is_some_and(|snap| {
                    serde_json::to_string(&snap.tracks).ok()
                        == serde_json::to_string(&project.tracks).ok()
                        && serde_json::to_string(&snap.overlays).ok()
                            == serde_json::to_string(&project.overlays).ok()
                        && serde_json::to_string(&snap.subtitles).ok()
                            == serde_json::to_string(&project.subtitles).ok()
                })
        } else {
            false
        };
        if !orthogonal_ok {
            return Err(EditorError::revision_conflict(
                draft.base_revision,
                project.revision,
            ));
        }
        draft.base_revision = project.revision;
    }

    let mut candidate = project.clone();
    push_snapshot(&mut candidate, &draft.summary);
    if let Some(snapshot) = candidate.undo_stack.last_mut() {
        snapshot.applied_draft_id = Some(draft.draft_id.clone());
        if matches!(draft.ops.as_slice(), [EditOp::SmartPolish { .. }]) {
            snapshot.polish_draft_id = Some(draft.draft_id.clone());
        }
    }
    let warnings = execute_ops(&mut candidate, &draft.ops)?;
    if matches!(draft.ops.as_slice(), [EditOp::SmartPolish { .. }]) {
        // 重新打开草案时，原媒体与已渲染的曲线缓存都必须仍然有效。
        super::smart_polish::verify_media(project)?;
        super::smart_polish::verify_media(&candidate)?;
    }
    // 仅翻转本草案显式解决的 open 批注，不快照 review_notes 本体，防止撤销剪辑抹掉用户新批注。
    let mut addressed_ids: Vec<String> = Vec::new();
    if !draft.resolves_note_ids.is_empty() {
        let now = now_iso();
        let target_set: HashSet<&str> = draft.resolves_note_ids.iter().map(String::as_str).collect();
        for note in candidate.review_notes.iter_mut() {
            if target_set.contains(note.note_id.as_str()) && note.status == "open" {
                note.status = "addressed".to_string();
                note.resolved_by_draft_id = Some(draft.draft_id.clone());
                note.updated_at = now.clone();
                addressed_ids.push(note.note_id.clone());
            }
        }
    }
    if let Some(snapshot) = candidate.undo_stack.last_mut() {
        snapshot.addressed_note_ids = addressed_ids;
    }
    candidate.revision = candidate.revision.saturating_add(1);
    candidate.pending_drafts[idx].base_revision = draft.base_revision;
    candidate.pending_drafts[idx].status = DraftStatus::Applied;
    candidate.pending_drafts[idx].warnings = warnings;
    candidate.touch();

    let applied = candidate.pending_drafts[idx].clone();
    *project = candidate;
    Ok(applied)
}

pub fn discard_draft(project: &mut ProjectFile, draft_id: &str) -> Result<EditDraft, EditorError> {
    let idx = project
        .pending_drafts
        .iter()
        .position(|d| d.draft_id == draft_id)
        .ok_or_else(|| EditorError::not_found(format!("未找到草案: {draft_id}")))?;
    if project.pending_drafts[idx].status != DraftStatus::Pending {
        return Err(EditorError::invalid_input("只能忽略待审状态的草案"));
    }
    project.pending_drafts[idx].status = DraftStatus::Discarded;
    project.touch();
    Ok(project.pending_drafts[idx].clone())
}

pub fn undo_last(project: &mut ProjectFile) -> Result<u64, EditorError> {
    let snap = project
        .undo_stack
        .pop()
        .ok_or_else(|| EditorError::invalid_input("当前没有可撤销的历史记录"))?;
    let mut redo_snap = crate::editor_core::model::capture_project_snapshot(project, snap.label.clone());
    redo_snap.polish_draft_id = snap.polish_draft_id.clone();
    redo_snap.applied_draft_id = snap.applied_draft_id.clone();
    redo_snap.addressed_note_ids = snap.addressed_note_ids.clone();
    project.redo_stack.push(redo_snap);
    if project.redo_stack.len() > crate::editor_core::model::MAX_UNDO_STACK {
        let excess = project.redo_stack.len() - crate::editor_core::model::MAX_UNDO_STACK;
        project.redo_stack.drain(0..excess);
    }
    // 精准将本次草案核销的批注回滚为 open，保留撤销前/后新增的其他批注。
    if !snap.addressed_note_ids.is_empty() {
        let now = now_iso();
        let ids: HashSet<&str> = snap.addressed_note_ids.iter().map(String::as_str).collect();
        for note in project.review_notes.iter_mut() {
            if ids.contains(note.note_id.as_str()) && note.status == "addressed" {
                note.status = "open".to_string();
                note.resolved_by_draft_id = None;
                note.updated_at = now.clone();
            }
        }
    }
    restore_snapshot(project, snap);
    project.touch();
    Ok(project.revision)
}

pub fn redo_last(project: &mut ProjectFile) -> Result<u64, EditorError> {
    let snap = project
        .redo_stack
        .pop()
        .ok_or_else(|| EditorError::invalid_input("当前没有可重做的历史记录"))?;
    let mut undo_snap = crate::editor_core::model::capture_project_snapshot(project, snap.label.clone());
    undo_snap.polish_draft_id = snap.polish_draft_id.clone();
    undo_snap.applied_draft_id = snap.applied_draft_id.clone();
    undo_snap.addressed_note_ids = snap.addressed_note_ids.clone();
    project.undo_stack.push(undo_snap);
    if project.undo_stack.len() > crate::editor_core::model::MAX_UNDO_STACK {
        let excess = project.undo_stack.len() - crate::editor_core::model::MAX_UNDO_STACK;
        project.undo_stack.drain(0..excess);
    }
    if !snap.addressed_note_ids.is_empty() {
        let now = now_iso();
        let draft_id = snap.applied_draft_id.clone();
        let ids: HashSet<&str> = snap.addressed_note_ids.iter().map(String::as_str).collect();
        for note in project.review_notes.iter_mut() {
            if ids.contains(note.note_id.as_str()) && note.status == "open" {
                note.status = "addressed".to_string();
                note.resolved_by_draft_id = draft_id.clone();
                note.updated_at = now.clone();
            }
        }
    }
    let applied_draft_id = snap.applied_draft_id.clone();
    restore_snapshot(project, snap);
    if let Some(id) = applied_draft_id {
        if let Some(draft) = project
            .pending_drafts
            .iter_mut()
            .find(|d| d.draft_id == id && d.status == DraftStatus::Pending)
        {
            draft.status = DraftStatus::Applied;
        }
    }
    project.touch();
    Ok(project.revision)
}

fn restore_snapshot(project: &mut ProjectFile, snap: crate::editor_core::model::ProjectSnapshot) {
    project.tracks = snap.tracks;
    if let Some(timing) = snap.timing {
        project.findings = timing.findings;
        project.last_analysis = timing.analysis;
        project.last_rhythm = timing.rhythm;
        project.last_contact_sheets = timing.sheets;
    }
    project.subtitles = snap.subtitles;
    project.overlays = snap.overlays;
    project.packaging = snap.packaging;
    project.script_context = snap.script_context;
    if let Some(ratio) = snap.aspect_ratio { project.aspect_ratio = ratio; }
    if let Some(w) = snap.width { project.width = w; }
    if let Some(h) = snap.height { project.height = h; }
    if let Some(zone) = snap.platform_safe_zone { project.platform_safe_zone = zone; }
    project.audio_clips = snap.audio_clips;
    project.audio_mix = snap.audio_mix;
    project.audio_tracks = snap.audio_tracks;
    project.score_plan = snap.score_plan;
    project.project_score = snap.project_score;
    project.time_jumps = snap.time_jumps;
    project.ending_preset = snap.ending_preset;
    project.introduced_characters = snap.introduced_characters;
    project.markers = snap.markers;
    project.target_lufs = snap.target_lufs;
    project.revision = project.revision.saturating_add(1);
    if let Some(id) = snap.polish_draft_id {
        if let Some(draft) = project.pending_drafts.iter_mut().find(|d| d.draft_id == id && d.status == DraftStatus::Applied) {
            draft.base_revision = project.revision;
            draft.status = DraftStatus::Pending;
        }
    }
}

/// Atomically apply a batch of direct UI/RPC edits with one undo snapshot and revision increment.
pub fn apply_direct_ops(
    project: &mut ProjectFile,
    summary: impl Into<String>,
    ops: Vec<EditOp>,
) -> Result<Vec<String>, EditorError> {
    if ops.is_empty() {
        return Err(EditorError::invalid_input("操作列表不能为空"));
    }
    let mut candidate = project.clone();
    push_snapshot(&mut candidate, summary);
    let warnings = execute_ops(&mut candidate, &ops)?;
    candidate.revision = candidate.revision.saturating_add(1);
    candidate.touch();
    *project = candidate;
    Ok(warnings)
}

/// Atomically apply a single direct UI/RPC edit with undo snapshot and revision increment.
pub fn apply_direct_op(
    project: &mut ProjectFile,
    summary: impl Into<String>,
    op: EditOp,
) -> Result<Vec<String>, EditorError> {
    apply_direct_ops(project, summary, vec![op])
}

/// Validate, sort, clamp, and deduplicate clip-relative audio automation gain points.
pub fn sanitize_gain_points(
    points: Vec<GainPoint>,
    duration_ms: u64,
) -> Result<Vec<GainPoint>, EditorError> {
    if points.len() > MAX_GAIN_POINTS {
        return Err(EditorError::invalid_input(format!(
            "音频增益包络关键帧数量 ({}) 超过上限 {MAX_GAIN_POINTS}",
            points.len()
        )));
    }
    let mut indexed: Vec<(usize, u64, f64)> = Vec::with_capacity(points.len());
    for (idx, pt) in points.into_iter().enumerate() {
        if !pt.level.is_finite() {
            return Err(EditorError::invalid_input("音频包络关键帧增益值必须为有效数字"));
        }
        indexed.push((idx, pt.time_ms.min(duration_ms), pt.level.clamp(0.0, 2.0)));
    }
    indexed.sort_by_key(|(idx, t, _)| (*t, *idx));
    let mut out: Vec<GainPoint> = Vec::with_capacity(indexed.len());
    for (_, time_ms, level) in indexed {
        if let Some(last) = out.last_mut() {
            if time_ms.saturating_sub(last.time_ms) <= 10 {
                last.time_ms = time_ms;
                last.level = level;
                continue;
            }
        }
        out.push(GainPoint { time_ms, level });
    }
    Ok(out)
}

/// Build a safe pending draft from deterministic findings that do NOT touch speech.
pub fn build_auto_clean_draft(project: &mut ProjectFile) -> Result<Option<EditDraft>, EditorError> {
    let safe_findings: Vec<AuditFinding> = project
        .findings
        .iter()
        .filter(|f| f.safe_to_trim && !f.in_speech && f.end_ms > f.start_ms)
        .cloned()
        .collect();
    if safe_findings.is_empty() {
        return Ok(None);
    }

    let ops: Vec<EditOp> = safe_findings
        .iter()
        .map(|f| EditOp::DeleteRange {
            start_ms: f.start_ms,
            end_ms: f.end_ms,
            reason: f.message.clone(),
            force_speech_cut: false,
        })
        .collect();

    let total_trim_ms: u64 = safe_findings.iter().map(|f| f.end_ms - f.start_ms).sum();
    let summary = format!(
        "程序去废草案：安全清理 {} 处非人声废段（共 {:.2} 秒）",
        safe_findings.len(),
        total_trim_ms as f64 / 1000.0
    );
    let draft = propose_draft(
        project,
        project.revision,
        "local_rule",
        "auto_rule",
        &summary,
        ops,
    )?;
    Ok(Some(draft))
}

/// Execute a batch of operations on `project` atomically in base-revision coordinate space.
fn execute_ops(project: &mut ProjectFile, ops: &[EditOp]) -> Result<Vec<String>, EditorError> {
    if let [EditOp::SmartPolish { plan }] = ops {
        return super::speed_apply::apply(project, plan);
    }
    let mut warnings = Vec::new();
    // 只对独立的修剪事务保留连续裁边关系。中间有字幕编辑、导入等操作则不跨越。
    if let [EditOp::TrimClip { clip_id, new_start_ms: None, .. }] = ops {
        if let Some(snap) = project.undo_stack.last_mut().filter(|s| s.revision == project.revision) {
            snap.trim_id = Some(clip_id.clone());
        }
    }
    let mut delete_ranges: Vec<(u64, u64, String, bool)> = Vec::new();
    let mut other_ops: Vec<&EditOp> = Vec::new();

    for op in ops {
        match op {
            EditOp::DeleteRange {
                start_ms,
                end_ms,
                reason,
                force_speech_cut,
            } => {
                if end_ms <= start_ms {
                    return Err(EditorError::invalid_input(format!(
                        "裁剪区间无效: {start_ms}..{end_ms}"
                    )));
                }
                delete_ranges.push((*start_ms, *end_ms, reason.clone(), *force_speech_cut));
            }
            _ => other_ops.push(op),
        }
    }

    // Apply non-delete operations first so timestamps match base_revision before ripple deletes.
    for op in other_ops {
        apply_non_delete_op(project, op, &mut warnings)?;
    }

    // Validate speech protection against base timeline before merging & executing cuts.
    for (start_ms, end_ms, reason, force) in &delete_ranges {
        let touches_speech = overlaps_speech(project, *start_ms, *end_ms)
            || project.findings.iter().any(|f| {
                f.in_speech && ranges_overlap(*start_ms, *end_ms, f.start_ms, f.end_ms)
            });
        if touches_speech && !force {
            return Err(EditorError::speech_protected(format!(
                "区间 {start_ms}-{end_ms}ms（{reason}）跨越人声或对白保护区，已拒绝自动裁剪"
            )));
        }
        if touches_speech && *force {
            warnings.push(format!(
                "已强制裁剪跨越人声区间 {start_ms}-{end_ms}ms（{reason}），请务必试听确认"
            ));
        }
    }

    if !delete_ranges.is_empty() {
        let merged = merge_intervals(
            delete_ranges
                .iter()
                .map(|(s, e, _, _)| (*s, *e))
                .collect(),
        );
        // Apply from latest timestamp back to earliest so earlier timestamps stay valid.
        for (start_ms, end_ms) in merged.into_iter().rev() {
            apply_delete_range(project, start_ms, end_ms)?;
        }
    }

    Ok(warnings)
}

fn apply_non_delete_op(
    project: &mut ProjectFile,
    op: &EditOp,
    warnings: &mut Vec<String>,
) -> Result<(), EditorError> {
    match op {
        EditOp::SmartPolish { .. } => return Err(EditorError::invalid_input("精剪方案须独立采纳")),
        EditOp::SetTrackLock { track_id, locked } => {
            let track = project
                .tracks
                .iter_mut()
                .find(|t| t.track_id == *track_id)
                .ok_or_else(|| EditorError::not_found(format!("未找到轨道: {track_id}")))?;
            track.locked = *locked;
        }
        EditOp::SetClipLock { clip_id, locked } => {
            let mut found = false;
            for track in &mut project.tracks {
                if let Some(clip) = track.clips.iter_mut().find(|c| c.clip_id == *clip_id) {
                    clip.locked = *locked;
                    found = true;
                    break;
                }
            }
            if !found {
                return Err(EditorError::not_found(format!("未找到片段: {clip_id}")));
            }
        }
        EditOp::TrimClip {
            clip_id,
            new_start_ms,
            new_source_in_ms,
            new_duration_ms,
        } => {
            super::trim::trim_main(project, clip_id, *new_start_ms, *new_source_in_ms, *new_duration_ms)?;
        }
        EditOp::SplitClip { clip_id, at_ms } => {
            let mut existing_ids: HashSet<String> = project
                .tracks
                .iter()
                .flat_map(|t| t.clips.iter().map(|c| c.clip_id.clone()))
                .collect();

            let mut found = false;
            let mut remapped_primary_right: Option<String> = None;
            for track in &mut project.tracks {
                let Some(idx) = track.clips.iter().position(|c| c.clip_id == *clip_id) else {
                    continue;
                };
                let clip = track.clips[idx].clone();
                if track.locked || clip.locked {
                    return Err(EditorError::locked_target(format!(
                        "目标片段 {clip_id} 或所在轨道已锁定，无法分割"
                    )));
                }
                if *at_ms <= clip.start_ms.saturating_add(100)
                    || at_ms.saturating_add(100) >= clip.end_ms()
                {
                    return Err(EditorError::invalid_input("分割点需距离片段首尾至少 0.1 秒"));
                }
                if track.clips.len() + 1 > MAX_TRACK_CLIPS {
                    return Err(EditorError::track_clip_limit(
                        &track.track_id,
                        track.clips.len() + 1,
                    ));
                }

                let left_dur = *at_ms - clip.start_ms;
                let right_dur = clip.end_ms() - *at_ms;
                let src_advance = ((left_dur as f64) * clip.speed.max(0.1)).round() as u64;

                let mut seq = 1usize;
                let mut right_id = format!("{}_s{}", clip.clip_id, seq);
                while existing_ids.contains(&right_id) {
                    seq += 1;
                    right_id = format!("{}_s{}", clip.clip_id, seq);
                }
                existing_ids.insert(right_id.clone());
                if track.track_id == "v1" || track.kind == "video" {
                    remapped_primary_right = Some(right_id.clone());
                }

                let (left_ve, left_spans) =
                    super::model::slice_flashback_spans(&clip, 0, left_dur, left_dur);
                let (right_ve, right_spans) = super::model::slice_flashback_spans(
                    &clip,
                    left_dur,
                    clip.duration_ms,
                    right_dur,
                );
                track.clips[idx].duration_ms = left_dur;
                track.clips[idx].visual_effect = left_ve;
                track.clips[idx].flashback_spans = left_spans;
                let left_ends_fb = super::model::clip_ends_in_flashback(&track.clips[idx]);
                let mut right = TrackClip {
                    clip_id: right_id,
                    media_id: clip.media_id,
                    label: clip.label,
                    start_ms: *at_ms,
                    duration_ms: right_dur,
                    source_in_ms: clip.source_in_ms.saturating_add(src_advance),
                    speed: clip.speed,
                    volume: clip.volume,
                    muted: clip.muted,
                    locked: false,
                    fade_in_ms: clip.fade_in_ms,
                    fade_out_ms: clip.fade_out_ms,
                    flip_horizontal: clip.flip_horizontal,
                    rotation: clip.rotation,
                    cloud_ref: clip.cloud_ref,
                    transition: None,
                    transition_duration_ms: None,
                    visual_effect: right_ve,
                    flashback_spans: right_spans,
                };
                let right_starts_fb = super::model::clip_starts_in_flashback(&right);
                if left_ends_fb && !right_starts_fb && left_dur.min(right_dur) >= 1200 {
                    right.transition = Some("fadewhite".to_string());
                    right.transition_duration_ms = Some(200);
                } else if !left_ends_fb && right_starts_fb && left_dur.min(right_dur) >= 1200 {
                    right.transition = Some("fadewhite".to_string());
                    right.transition_duration_ms = Some(300);
                }
                track.clips.insert(idx + 1, right);
                found = true;
                break;
            }
            if !found {
                return Err(EditorError::not_found(format!("未找到片段: {clip_id}")));
            }
            if let Some(right_id) = remapped_primary_right {
                for tj in &mut project.time_jumps {
                    if tj.after_clip_id == *clip_id {
                        tj.after_clip_id = right_id.clone();
                    }
                }
            }
        }
        EditOp::UpsertSubtitle {
            cue_id,
            start_ms,
            end_ms,
            text,
            role,
        } => {
            if end_ms <= start_ms || text.trim().is_empty() {
                return Err(EditorError::invalid_input("字幕起止时间或文本无效"));
            }
            let id = cue_id
                .clone()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| {
                    stable_uuid(&project.project_id, &format!("sub:{start_ms}:{end_ms}:{text}"))
                });
            let new_cue = SubtitleCue {
                cue_id: id.clone(),
                start_ms: *start_ms,
                end_ms: *end_ms,
                text: text.trim().to_string(),
                role: role.clone().unwrap_or_else(|| "dialogue".to_string()),
                speaker: None,
                typo_hint: None,
            };
            if let Some(existing) = project.subtitles.iter_mut().find(|c| c.cue_id == id) {
                *existing = new_cue;
            } else {
                project.subtitles.push(new_cue);
                project.subtitles.sort_by_key(|c| c.start_ms);
            }
        }
        EditOp::SetPackaging { packaging, platform_safe_zone } => {
            packaging.validate()?;
            if !matches!(platform_safe_zone.as_str(), "standard" | "short_drama_vertical") {
                return Err(EditorError::invalid_input("不支持的安全区"));
            }
            project.packaging = packaging.clone();
            project.platform_safe_zone.clone_from(platform_safe_zone);
        }
        EditOp::ReplaceSubtitleText { cue_id, new_text, role } => {
            if new_text.trim().is_empty() {
                return Err(EditorError::invalid_input("替换后的字幕文本不能为空"));
            }
            let cue = project
                .subtitles
                .iter_mut()
                .find(|c| c.cue_id == *cue_id)
                .ok_or_else(|| EditorError::not_found(format!("未找到字幕: {cue_id}")))?;
            if let Some(role) = role {
                if !matches!(role.as_str(), "dialogue" | "monologue" | "narration") {
                    return Err(EditorError::invalid_input("未知字幕角色"));
                }
                cue.role.clone_from(role);
            }
            let old_text = cue.text.clone();
            cue.text = new_text.trim().to_string();
            cue.typo_hint = None;
            // Synchronize any overlay referencing the exact old subtitle text within the cue range.
            for ov in &mut project.overlays {
                if ov.text == old_text && ranges_overlap(ov.start_ms, ov.end_ms, cue.start_ms, cue.end_ms) {
                    ov.text = cue.text.clone();
                }
            }
        }
        EditOp::AddOverlay {
            overlay_id,
            slot_type,
            text,
            start_ms,
            end_ms,
            anchor,
            style_preset,
            design,
            fg_color,
            bg_color,
        } => {
            if end_ms <= start_ms || text.trim().is_empty() || text.chars().count()>240 {
                return Err(EditorError::invalid_input("包装区间无效或文案超出 1–240 个字符"));
            }
            // Warn on dense callouts (< 8s gap) following M2 density guardrail (skip self when editing).
            if slot_type.as_deref().unwrap_or("callout_badge") == "callout_badge" && project
                .overlays
                .iter()
                .filter(|ov| ov.slot_type == "callout_badge" && overlay_id.as_deref() != Some(ov.overlay_id.as_str()))
                .any(|ov| {
                    let dist = if *start_ms >= ov.end_ms {
                        *start_ms - ov.end_ms
                    } else if ov.start_ms >= *end_ms {
                        ov.start_ms - *end_ms
                    } else {
                        0
                    };
                    dist < 8_000
                })
            {
                warnings.push("花字提示间隔小于 8 秒，请注意画面节奏避免刷屏".to_string());
            }
            let id = overlay_id
                .clone()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| {
                    stable_uuid(&project.project_id, &format!("ov:{}:{start_ms}:{end_ms}:{text}:{}", project.revision, project.overlays.len()))
                });
            let design = design.clone().or_else(|| {
                (style_preset.is_none() && fg_color.is_none() && bg_color.is_none()).then(Default::default)
            });
            let preset = style_preset.clone().unwrap_or_default();
            let (default_fg, default_bg) = preset_colors(&preset);
            let mut item = OverlayItem {
                design,
                overlay_id: id.clone(),
                slot_type: slot_type.clone().unwrap_or_else(|| "callout_badge".to_string()),
                text: text.trim().to_string(),
                start_ms: *start_ms,
                end_ms: *end_ms,
                anchor: *anchor,
                style_preset: preset,
                fg_color: fg_color.clone().unwrap_or_else(|| default_fg.to_string()),
                bg_color: bg_color.clone().unwrap_or_else(|| default_bg.to_string()),
            };
            let cfg = project.packaging.card(&item)?;
            if let Some(spec) = &item.design {
                item.style_preset = spec.pack_code.clone().unwrap_or_default();
                item.fg_color = cfg.palette.primary_color;
                item.bg_color = cfg.palette.bg_color;
            }
            if let Some(existing) = project.overlays.iter_mut().find(|o| o.overlay_id == id) {
                *existing = item;
                project.overlays.sort_by_key(|o| o.start_ms);
            } else {
                project.overlays.push(item);
                project.overlays.sort_by_key(|o| o.start_ms);
            }
        }
        EditOp::RemoveOverlay { overlay_id } => {
            let before = project.overlays.len();
            project.overlays.retain(|o| o.overlay_id != *overlay_id);
            if project.overlays.len() == before {
                return Err(EditorError::not_found(format!("未找到花字包装: {overlay_id}")));
            }
        }
        EditOp::SetTargetLufs { target_lufs } => {
            if !(-30.0..=-5.0).contains(target_lufs) {
                return Err(EditorError::invalid_input("响度目标需在 -30.0 到 -5.0 LUFS 之间"));
            }
            project.target_lufs = *target_lufs;
        }
        EditOp::AddAudioClip {
            clip_id,
            track_id,
            label,
            path,
            start_ms,
            duration_ms,
            volume,
            subtitle_cue_id,
            voice_name,
            provider,
            stem_origin,
        } => {
            if !super::model::is_valid_audio_track_id(track_id) {
                return Err(EditorError::invalid_input("音频轨道仅支持 a2（配音）、a3（BGM）、a4（环境底声）、a5（动作拟音）或 a6（剧情提示音）"));
            }
            if path.trim().is_empty() {
                return Err(EditorError::invalid_input("音频文件路径不能为空"));
            }
            let id = clip_id
                .clone()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| {
                    stable_uuid(
                        &project.project_id,
                        &format!("aclip:{track_id}:{start_ms}:{path}"),
                    )
                });
            let is_new = !project.audio_clips.iter().any(|c| c.clip_id == id);
            let track_count = project
                .audio_clips
                .iter()
                .filter(|c| c.track_id == *track_id)
                .count();
            if is_new && track_count + 1 > MAX_TRACK_CLIPS {
                return Err(EditorError::track_clip_limit(track_id, track_count + 1));
            }
            let dur = duration_ms.unwrap_or(1000).max(40);
            let clip = AudioClip {
                clip_id: id.clone(),
                track_id: track_id.clone(),
                label: if label.trim().is_empty() {
                    "音频片段".to_string()
                } else {
                    label.trim().to_string()
                },
                path: path.trim().to_string(),
                start_ms: *start_ms,
                duration_ms: dur,
                source_in_ms: 0,
                source_duration_ms: dur,
                speed: 1.0,
                volume: volume.unwrap_or(1.0).clamp(0.0, 2.0),
                muted: false,
                locked: false,
                fade_in_ms: 0,
                fade_out_ms: 0,
                gain_points: Vec::new(),
                subtitle_cue_id: subtitle_cue_id.clone(),
                voice_name: voice_name.clone(),
                provider: provider.clone(),
                stem_origin: stem_origin.clone(),
                waveform_peaks: Vec::new(),
            };
            if let Some(existing) = project.audio_clips.iter_mut().find(|c| c.clip_id == id) {
                *existing = clip;
            } else {
                project.audio_clips.push(clip);
            }
            project
                .audio_clips
                .sort_by(|a, b| a.track_id.cmp(&b.track_id).then_with(|| a.start_ms.cmp(&b.start_ms)));
        }
        EditOp::RemoveAudioClip { clip_id } => {
            let before = project.audio_clips.len();
            project.audio_clips.retain(|c| c.clip_id != *clip_id);
            if project.audio_clips.len() == before {
                return Err(EditorError::not_found(format!("未找到音频片段: {clip_id}")));
            }
        }
        EditOp::UpdateAudioMix {
            original_volume,
            dub_volume,
            bgm_volume,
            duck_original_on_dub,
            duck_gain,
            mute_original_audio,
        } => {
            if let Some(v) = original_volume {
                project.audio_mix.original_volume = v.clamp(0.0, 2.0);
            }
            if let Some(v) = dub_volume {
                project.audio_mix.dub_volume = v.clamp(0.0, 2.0);
            }
            if let Some(v) = bgm_volume {
                project.audio_mix.bgm_volume = v.clamp(0.0, 2.0);
            }
            if let Some(d) = duck_original_on_dub {
                project.audio_mix.duck_original_on_dub = *d;
            }
            if let Some(g) = duck_gain {
                project.audio_mix.duck_gain = g.clamp(0.0, 1.0);
            }
            if let Some(m) = mute_original_audio {
                project.audio_mix.mute_original_audio = *m;
            }
        }
        EditOp::TrimAudioClip {
            clip_id,
            new_start_ms,
            new_source_in_ms,
            new_duration_ms,
        } => {
            if *new_duration_ms < 40 {
                return Err(EditorError::invalid_input("音频片段时长不能小于 40ms"));
            }
            let clip = project
                .audio_clips
                .iter_mut()
                .find(|c| c.clip_id == *clip_id)
                .ok_or_else(|| EditorError::not_found(format!("未找到音频片段: {clip_id}")))?;
            if clip.locked {
                return Err(EditorError::locked_target(format!(
                    "音频片段 {clip_id} 已锁定，无法修剪"
                )));
            }
            let speed = clip.speed.max(0.1);
            let old_src_in = clip.source_in_ms;
            let eff_src_in = new_source_in_ms.unwrap_or(old_src_in);
            if clip.source_duration_ms > 0 {
                let needed_end = eff_src_in
                    .saturating_add(((*new_duration_ms as f64) * speed).round() as u64);
                if needed_end > clip.source_duration_ms {
                    return Err(EditorError::invalid_input(format!(
                        "音频修剪区间超出源文件时长上限 ({}ms)",
                        clip.source_duration_ms
                    )));
                }
            }
            if eff_src_in != old_src_in && !clip.gain_points.is_empty() {
                let mut shifted = Vec::with_capacity(clip.gain_points.len());
                if eff_src_in > old_src_in {
                    let left_shift_ms = ((eff_src_in - old_src_in) as f64 / speed).round() as u64;
                    for pt in &clip.gain_points {
                        if pt.time_ms >= left_shift_ms {
                            let next_t = pt.time_ms - left_shift_ms;
                            if next_t <= *new_duration_ms {
                                shifted.push(GainPoint {
                                    time_ms: next_t,
                                    level: pt.level,
                                });
                            }
                        }
                    }
                } else {
                    let right_shift_ms = ((old_src_in - eff_src_in) as f64 / speed).round() as u64;
                    for pt in &clip.gain_points {
                        let next_t = pt.time_ms.saturating_add(right_shift_ms);
                        if next_t <= *new_duration_ms {
                            shifted.push(GainPoint {
                                time_ms: next_t,
                                level: pt.level,
                            });
                        }
                    }
                }
                clip.gain_points = shifted;
            } else {
                clip.gain_points.retain(|pt| pt.time_ms <= *new_duration_ms);
            }
            if let Some(st) = new_start_ms {
                clip.start_ms = *st;
            }
            clip.source_in_ms = eff_src_in;
            clip.duration_ms = *new_duration_ms;
            clip.fade_in_ms = clip.fade_in_ms.min(*new_duration_ms);
            clip.fade_out_ms = clip
                .fade_out_ms
                .min(new_duration_ms.saturating_sub(clip.fade_in_ms));
            project
                .audio_clips
                .sort_by(|a, b| a.track_id.cmp(&b.track_id).then_with(|| a.start_ms.cmp(&b.start_ms)));
        }
        EditOp::SetAudioEnvelope {
            clip_id,
            volume,
            fade_in_ms,
            fade_out_ms,
            gain_points,
        } => {
            let clip = project
                .audio_clips
                .iter_mut()
                .find(|c| c.clip_id == *clip_id)
                .ok_or_else(|| EditorError::not_found(format!("未找到音频片段: {clip_id}")))?;
            if clip.locked {
                return Err(EditorError::locked_target(format!(
                    "音频片段 {clip_id} 已锁定，无法调整包络"
                )));
            }
            if let Some(v) = volume {
                if !v.is_finite() {
                    return Err(EditorError::invalid_input("音频音量必须为有效数值"));
                }
                clip.volume = v.clamp(0.0, 2.0);
            }
            let next_in = fade_in_ms.unwrap_or(clip.fade_in_ms).min(clip.duration_ms);
            let next_out = fade_out_ms
                .unwrap_or(clip.fade_out_ms)
                .min(clip.duration_ms.saturating_sub(next_in));
            clip.fade_in_ms = next_in;
            clip.fade_out_ms = next_out;
            if let Some(pts) = gain_points {
                clip.gain_points = sanitize_gain_points(pts.clone(), clip.duration_ms)?;
            }
        }
        EditOp::UpsertMarker {
            marker_id,
            at_ms,
            label,
            color,
        } => {
            let clean_label = if label.trim().is_empty() {
                "标记".to_string()
            } else {
                label.trim().to_string()
            };
            let id = marker_id
                .clone()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| {
                    stable_uuid(
                        &project.project_id,
                        &format!("mk:{at_ms}:{clean_label}"),
                    )
                });
            let clean_color = color
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("#f59e0b")
                .to_string();
            let item = TimelineMarker {
                marker_id: id.clone(),
                at_ms: *at_ms,
                label: clean_label,
                color: clean_color,
            };
            if let Some(existing) = project.markers.iter_mut().find(|m| m.marker_id == id) {
                *existing = item;
            } else {
                if project.markers.len() >= MAX_TIMELINE_MARKERS {
                    return Err(EditorError::invalid_input(format!(
                        "时间轴标记数量已达上限 {MAX_TIMELINE_MARKERS}"
                    )));
                }
                project.markers.push(item);
            }
            project.markers.sort_by_key(|m| m.at_ms);
        }
        EditOp::RemoveMarker { marker_id } => {
            let before = project.markers.len();
            project.markers.retain(|m| m.marker_id != *marker_id);
            if project.markers.len() == before {
                return Err(EditorError::not_found(format!(
                    "未找到时间轴标记: {marker_id}"
                )));
            }
        }
        EditOp::DeleteRange { .. } => {}
    }
    Ok(())
}

pub fn preset_colors(preset: &str) -> (&'static str, &'static str) {
    match preset {
        "alert_red" | "danger" => ("#FFFFFF", "#D93025"),
        "ice_cyan" | "reversal" => ("#0A1929", "#5CE1E6"),
        "neon_purple" | "funny" => ("#FFFFFF", "#7B3FE4"),
        _ => ("#1A1300", "#F7C948"),
    }
}

fn apply_delete_range(
    project: &mut ProjectFile,
    del_start: u64,
    del_end: u64,
) -> Result<(), EditorError> {
    let del_len = del_end.saturating_sub(del_start);
    if del_len == 0 {
        return Ok(());
    }

    let mut existing_ids: HashSet<String> = project
        .tracks
        .iter()
        .flat_map(|t| t.clips.iter().map(|c| c.clip_id.clone()))
        .collect();

    let mut primary_clip_remap: std::collections::HashMap<String, Option<String>> =
        std::collections::HashMap::new();
    let mut primary_last_clip_id: Option<String> = None;
    let primary_track_idx = project
        .tracks
        .iter()
        .position(|t| t.track_id == "v1")
        .or_else(|| project.tracks.iter().position(|t| t.kind == "video"));

    for (t_idx, track) in project.tracks.iter_mut().enumerate() {
        let is_primary = Some(t_idx) == primary_track_idx;
        let track_touched = track
            .clips
            .iter()
            .any(|c| ranges_overlap(c.start_ms, c.end_ms(), del_start, del_end));
        if track.locked && track_touched {
            return Err(EditorError::locked_target(format!(
                "轨道 {} 已锁定，拒绝裁剪",
                track.name
            )));
        }

        let mut next_clips: Vec<TrackClip> = Vec::with_capacity(track.clips.len() + 1);
        for clip in &track.clips {
            let cs = clip.start_ms;
            let ce = clip.end_ms();

            if ce <= del_start {
                if is_primary {
                    primary_clip_remap.insert(clip.clip_id.clone(), Some(clip.clip_id.clone()));
                }
                next_clips.push(clip.clone());
                continue;
            }
            if cs >= del_end {
                if clip.locked {
                    return Err(EditorError::locked_target(format!(
                        "片段 {} 已锁定，前序裁剪会导致其时间位置移动",
                        clip.label
                    )));
                }
                let mut shifted = clip.clone();
                shifted.start_ms = cs - del_len;
                if is_primary {
                    primary_clip_remap.insert(clip.clip_id.clone(), Some(shifted.clip_id.clone()));
                }
                next_clips.push(shifted);
                continue;
            }
            if clip.locked {
                return Err(EditorError::locked_target(format!(
                    "片段 {} 已锁定，拒绝裁剪",
                    clip.label
                )));
            }
            if cs >= del_start && ce <= del_end {
                // Entire clip falls inside deleted interval.
                if is_primary {
                    let prev_id = next_clips.last().map(|c| c.clip_id.clone());
                    primary_clip_remap.insert(clip.clip_id.clone(), prev_id);
                }
                continue;
            }
            if cs < del_start && ce > del_end {
                // Split into left and right pieces.
                let left_dur = del_start - cs;
                let right_dur = ce - del_end;
                let mut left = clip.clone();
                let (l_ve, l_spans) =
                    super::model::slice_flashback_spans(&clip, 0, left_dur, left_dur);
                left.duration_ms = left_dur;
                left.visual_effect = l_ve;
                left.flashback_spans = l_spans;

                let mut seq = 1usize;
                let mut right_id = format!("{}_r{}", clip.clip_id, seq);
                while existing_ids.contains(&right_id) {
                    seq += 1;
                    right_id = format!("{}_r{}", clip.clip_id, seq);
                }
                existing_ids.insert(right_id.clone());

                let right_src_advance = (((del_end - cs) as f64) * clip.speed.max(0.1)).round() as u64;
                let (r_ve, r_spans) = super::model::slice_flashback_spans(
                    &clip,
                    del_end - cs,
                    clip.duration_ms,
                    right_dur,
                );
                let right = TrackClip {
                    clip_id: right_id,
                    media_id: clip.media_id.clone(),
                    label: clip.label.clone(),
                    start_ms: del_start,
                    duration_ms: right_dur,
                    source_in_ms: clip.source_in_ms.saturating_add(right_src_advance),
                    speed: clip.speed,
                    volume: clip.volume,
                    muted: clip.muted,
                    locked: false,
                    fade_in_ms: clip.fade_in_ms,
                    fade_out_ms: clip.fade_out_ms,
                    flip_horizontal: clip.flip_horizontal,
                    rotation: clip.rotation,
                    cloud_ref: clip.cloud_ref.clone(),
                    transition: None,
                    transition_duration_ms: None,
                    visual_effect: r_ve,
                    flashback_spans: r_spans,
                };
                if left.duration_ms >= 40 {
                    next_clips.push(left);
                }
                if right.duration_ms >= 40 {
                    next_clips.push(right);
                }
                if is_primary {
                    let target = next_clips.last().map(|c| c.clip_id.clone());
                    primary_clip_remap.insert(clip.clip_id.clone(), target);
                }
                continue;
            }
            if cs < del_start {
                // Trim right tail of clip.
                let new_dur = del_start - cs;
                let (ve, spans) = super::model::slice_flashback_spans(&clip, 0, new_dur, new_dur);
                let mut trimmed = clip.clone();
                trimmed.duration_ms = new_dur;
                trimmed.visual_effect = ve;
                trimmed.flashback_spans = spans;
                if trimmed.duration_ms >= 40 {
                    next_clips.push(trimmed);
                }
                if is_primary {
                    let target = next_clips.last().map(|c| c.clip_id.clone());
                    primary_clip_remap.insert(clip.clip_id.clone(), target);
                }
            } else {
                // Trim left head of clip and ripple start_ms.
                let cut_head = del_end - cs;
                let new_dur = ce - del_end;
                let src_advance = ((cut_head as f64) * clip.speed.max(0.1)).round() as u64;
                let (ve, spans) =
                    super::model::slice_flashback_spans(&clip, cut_head, clip.duration_ms, new_dur);
                let mut trimmed = clip.clone();
                trimmed.start_ms = del_start;
                trimmed.source_in_ms = clip.source_in_ms.saturating_add(src_advance);
                trimmed.duration_ms = new_dur;
                trimmed.visual_effect = ve;
                trimmed.flashback_spans = spans;
                if trimmed.duration_ms >= 40 {
                    next_clips.push(trimmed);
                }
                if is_primary {
                    let target = next_clips.last().map(|c| c.clip_id.clone());
                    primary_clip_remap.insert(clip.clip_id.clone(), target);
                }
            }
        }

        if next_clips.len() > MAX_TRACK_CLIPS {
            return Err(EditorError::track_clip_limit(&track.track_id, next_clips.len()));
        }
        if is_primary {
            primary_last_clip_id = next_clips.last().map(|c| c.clip_id.clone());
        }
        track.clips = next_clips;
    }

    if !project.time_jumps.is_empty() {
        project.time_jumps.retain_mut(|tj| {
            if let Some(mapped) = primary_clip_remap.get(&tj.after_clip_id) {
                if let Some(ref target_id) = mapped {
                    tj.after_clip_id = target_id.clone();
                    return primary_last_clip_id.as_deref() != Some(target_id.as_str());
                }
                return false;
            }
            true
        });
    }
    if let Some(ref mut plan) = project.score_plan {
        plan.cues = ripple_timed_items(
            &plan.cues,
            del_start,
            del_end,
            |c| (c.start_ms, c.end_ms),
            |c, ns, ne| {
                let mut next = c.clone();
                next.start_ms = ns;
                next.end_ms = ne;
                next
            },
        );
    }

    // Ripple/clip subtitles, overlays, and remaining audit findings.
    project.subtitles = ripple_timed_items(
        &project.subtitles,
        del_start,
        del_end,
        |c| (c.start_ms, c.end_ms),
        |c, ns, ne| SubtitleCue {
            start_ms: ns,
            end_ms: ne,
            ..c.clone()
        },
    );
    project.overlays = ripple_timed_items(
        &project.overlays,
        del_start,
        del_end,
        |o| (o.start_ms, o.end_ms),
        |o, ns, ne| OverlayItem {
            start_ms: ns,
            end_ms: ne,
            ..o.clone()
        },
    );
    project.audio_clips = ripple_timed_items(
        &project.audio_clips,
        del_start,
        del_end,
        |c| (c.start_ms, c.end_ms()),
        |c, ns, ne| {
            let mut next = c.clone();
            if c.start_ms < del_end && c.end_ms() > del_end && c.start_ms >= del_start {
                let cut_head = del_end - c.start_ms;
                let src_adv = ((cut_head as f64) * c.speed.max(0.1)).round() as u64;
                next.source_in_ms = c.source_in_ms.saturating_add(src_adv);
            }
            next.start_ms = ns;
            next.duration_ms = ne.saturating_sub(ns).max(1);
            next
        },
    );
    project.findings = ripple_timed_items(
        &project.findings,
        del_start,
        del_end,
        |f| (f.start_ms, f.end_ms),
        |f, ns, ne| AuditFinding {
            start_ms: ns,
            end_ms: ne,
            ..f.clone()
        },
    );
    project.markers = project
        .markers
        .iter()
        .filter_map(|m| {
            if m.at_ms >= del_start && m.at_ms < del_end {
                None
            } else if m.at_ms >= del_end {
                Some(TimelineMarker {
                    at_ms: m.at_ms - del_len,
                    ..m.clone()
                })
            } else {
                Some(m.clone())
            }
        })
        .collect();
    Ok(())
}

fn ripple_timed_items<T>(
    items: &[T],
    del_start: u64,
    del_end: u64,
    bounds: impl Fn(&T) -> (u64, u64),
    rebuild: impl Fn(&T, u64, u64) -> T,
) -> Vec<T> {
    let del_len = del_end - del_start;
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let (s, e) = bounds(item);
        if e <= del_start {
            out.push(rebuild(item, s, e));
        } else if s >= del_end {
            out.push(rebuild(item, s - del_len, e - del_len));
        } else if s >= del_start && e <= del_end {
            continue;
        } else if s < del_start && e > del_end {
            out.push(rebuild(item, s, e - del_len));
        } else if s < del_start {
            if del_start > s {
                out.push(rebuild(item, s, del_start));
            }
        } else {
            let new_end = del_start + (e - del_end);
            if new_end > del_start {
                out.push(rebuild(item, del_start, new_end));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::editor_core::model::{init_project_from_media, MediaAsset, NineGridAnchor};

    fn sample_project() -> ProjectFile {
        init_project_from_media(
            Some("样例".into()),
            MediaAsset {
                media_id: "m1".into(),
                path: "/tmp/sample.mp4".into(),
                duration_ms: 8000,
                width: 1080,
                height: 1920,
                fps: 30.0,
                has_audio: true,
                size_bytes: 2048,
                sha256_prefix: "deadbeef".into(),
                preview: None,
            },
        )
    }

    #[test]
    fn subtitle_import_and_edit_keep_the_source_soundtrack() {
        use crate::editor_core::rpc::execute_on_loaded_project;
        use serde_json::json;

        let mut proj = sample_project();
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("preview.hmproj.json");
        let before_mix = serde_json::to_value(&proj.audio_mix).unwrap();
        let before_tracks = serde_json::to_value(&proj.tracks).unwrap();
        execute_on_loaded_project(
            "subtitle.import",
            &json!({"srt_content": "1\n00:00:00,100 --> 00:00:01,000\n原片台词\n"}),
            &mut proj, &path,
        ).unwrap();
        let cue_id = proj.subtitles[0].cue_id.clone();
        apply_direct_op(&mut proj, "修改字幕", EditOp::ReplaceSubtitleText {
            cue_id,
            new_text: "仅校正文字".into(),
            role: Some("dialogue".into()),
        }).unwrap();
        assert_eq!(proj.subtitles[0].text, "仅校正文字");
        assert!(build_auto_clean_draft(&mut proj).unwrap().is_none());
        assert!(proj.audio_clips.is_empty());
        assert_eq!(serde_json::to_value(&proj.audio_mix).unwrap(), before_mix);
        assert_eq!(serde_json::to_value(&proj.tracks).unwrap(), before_tracks);
        assert!(!tmp.path().join(".hm_cache/dubbing").exists());
    }

    #[test]
    fn packaging_roundtrip_and_legacy_project_undo() {
        let mut legacy = serde_json::to_value(sample_project()).unwrap();
        legacy.as_object_mut().unwrap().remove("packaging");
        legacy["overlays"] = serde_json::json!([{
            "overlay_id":"old","slot_type":"callout_badge","text":"旧花字","start_ms":0,"end_ms":1000,
            "anchor":"bottom_center","style_preset":"ice_cyan","fg_color":"#0A1929","bg_color":"#5CE1E6"
        }]);
        let mut proj: ProjectFile = serde_json::from_value(legacy).unwrap();
        assert_eq!(proj.packaging.pack_code,"modern_urban");
        let zone=proj.platform_safe_zone.clone();
        let ops=serde_json::from_value(serde_json::json!([
            {"op":"set_packaging","packaging":{"pack_code":"gufeng_ink","theme_overrides":{"bg_alpha":0.25}},
             "platform_safe_zone":"standard"},
            {"op":"add_overlay","slot_type":"character_intro","text":"沈清霜","start_ms":200,"end_ms":2700,
             "anchor":"lower_left","design":{"fields":{"badge":"女主"},"animation":"pop_slash"}}
        ])).unwrap();
        apply_direct_ops(&mut proj,"切换样式",ops).unwrap();
        let mut loaded: ProjectFile=serde_json::from_str(&serde_json::to_string(&proj).unwrap()).unwrap();
        let config=loaded.packaging.card(&loaded.overlays[1]).unwrap();
        assert_eq!(config.palette.bg_alpha,0.25);
        assert_eq!(config.animation_default,"pop_slash");
        assert_eq!(config.slots["character_intro"].orientation,"vertical");
        undo_last(&mut loaded).unwrap();
        assert_eq!(loaded.packaging.pack_code,"modern_urban");
        assert_eq!(loaded.platform_safe_zone,zone);
        assert_eq!(loaded.overlays.len(),1);
        assert_eq!(loaded.packaging.card(&loaded.overlays[0]).unwrap().palette.bg_color,"#5CE1E6");
    }

    #[test]
    fn optimistic_lock_rejects_stale_revision() {
        let mut proj = sample_project();
        let err = propose_draft(
            &mut proj,
            999,
            "codex",
            "codex",
            "bad rev",
            vec![EditOp::SetTargetLufs { target_lufs: -16.0 }],
        )
        .unwrap_err();
        assert_eq!(err.code, "REVISION_CONFLICT");
        assert_eq!(err.status, 409);
    }

    #[test]
    fn locked_track_and_speech_protection_reject_cuts() {
        let mut proj = sample_project();
        proj.subtitles.push(SubtitleCue {
            cue_id: "c1".into(),
            start_ms: 1000,
            end_ms: 2500,
            text: "你好世界".into(),
            role: "dialogue".into(),
            speaker: None,
            typo_hint: None,
        });
        let speech_err = propose_draft(
            &mut proj,
            1,
            "codex",
            "codex",
            "cut speech",
            vec![EditOp::DeleteRange {
                start_ms: 1200,
                end_ms: 1800,
                reason: "test".into(),
                force_speech_cut: false,
            }],
        )
        .unwrap_err();
        assert_eq!(speech_err.code, "SPEECH_PROTECTED");

        proj.tracks[0].locked = true;
        let lock_err = propose_draft(
            &mut proj,
            1,
            "codex",
            "codex",
            "cut locked",
            vec![EditOp::DeleteRange {
                start_ms: 0,
                end_ms: 500,
                reason: "intro".into(),
                force_speech_cut: false,
            }],
        )
        .unwrap_err();
        assert_eq!(lock_err.code, "LOCKED_TARGET");
    }

    #[test]
    fn multi_delete_head_and_tail_ripples_cleanly_and_undoes() {
        let mut proj = sample_project();
        let draft = propose_draft(
            &mut proj,
            1,
            "local_rule",
            "auto_rule",
            "trim head and tail",
            vec![
                EditOp::DeleteRange {
                    start_ms: 0,
                    end_ms: 600,
                    reason: "black intro".into(),
                    force_speech_cut: false,
                },
                EditOp::DeleteRange {
                    start_ms: 7200,
                    end_ms: 8000,
                    reason: "frozen tail".into(),
                    force_speech_cut: false,
                },
                EditOp::AddOverlay {
                    overlay_id: None,
                    slot_type: None,
                    text: "高能反转".into(),
                    start_ms: 3000,
                    end_ms: 4200,
                    anchor: NineGridAnchor::UpperRight,
                    style_preset: None,
                    design: None,
                    fg_color: None,
                    bg_color: None,
                },
            ],
        )
        .unwrap();

        let applied = apply_draft(&mut proj, &draft.draft_id, Some(1)).unwrap();
        assert_eq!(applied.status, DraftStatus::Applied);
        assert_eq!(proj.revision, 2);
        assert_eq!(proj.total_duration_ms(), 6600);
        assert_eq!(proj.tracks[0].clips[0].source_in_ms, 600);
        assert_eq!(proj.overlays[0].start_ms, 2400);
        assert_eq!(proj.overlays[0].end_ms, 3600);

        let rev_after_undo = undo_last(&mut proj).unwrap();
        assert_eq!(rev_after_undo, 3);
        assert_eq!(proj.total_duration_ms(), 8000);
        assert!(proj.overlays.is_empty());
    }

    #[test]
    fn split_clip_preserves_source_continuity_respects_locks_and_undoes() {
        let mut proj = sample_project();

        let edge_err = propose_draft(
            &mut proj,
            1,
            "desktop_ui",
            "desktop_ui",
            "too close to start",
            vec![EditOp::SplitClip {
                clip_id: "clip_1".into(),
                at_ms: 80,
            }],
        )
        .unwrap_err();
        assert_eq!(edge_err.code, "INVALID_INPUT");

        let draft = propose_draft(
            &mut proj,
            1,
            "desktop_ui",
            "desktop_ui",
            "split at 3.2s",
            vec![EditOp::SplitClip {
                clip_id: "clip_1".into(),
                at_ms: 3200,
            }],
        )
        .unwrap();
        apply_draft(&mut proj, &draft.draft_id, Some(1)).unwrap();
        assert_eq!(proj.tracks[0].clips.len(), 2);
        let left = &proj.tracks[0].clips[0];
        let right = &proj.tracks[0].clips[1];
        assert_eq!((left.start_ms, left.duration_ms, left.source_in_ms), (0, 3200, 0));
        assert_eq!(
            (right.start_ms, right.duration_ms, right.source_in_ms),
            (3200, 4800, 3200)
        );

        let right_id = proj.tracks[0].clips[1].clip_id.clone();
        proj.tracks[0].clips[1].locked = true;
        let cur_rev = proj.revision;
        let lock_err = propose_draft(
            &mut proj,
            cur_rev,
            "desktop_ui",
            "desktop_ui",
            "split locked",
            vec![EditOp::SplitClip {
                clip_id: right_id,
                at_ms: 5000,
            }],
        )
        .unwrap_err();
        assert_eq!(lock_err.code, "LOCKED_TARGET");

        undo_last(&mut proj).unwrap();
        assert_eq!(proj.tracks[0].clips.len(), 1);
        assert_eq!(proj.tracks[0].clips[0].duration_ms, 8000);
    }

    #[test]
    fn audio_clip_add_ripple_mix_and_undo() {
        let mut proj = sample_project();
        let d1 = propose_draft(
            &mut proj,
            1,
            "codex",
            "codex",
            "add dub, bgm, and mix",
            vec![
                EditOp::AddAudioClip {
                    clip_id: Some("dub_1".into()),
                    track_id: "a2".into(),
                    label: "第一句".into(),
                    path: "/tmp/dub_1.mp3".into(),
                    start_ms: 2000,
                    duration_ms: Some(1500),
                    volume: Some(1.0),
                    subtitle_cue_id: Some("c1".into()),
                    voice_name: Some("Tingting".into()),
                    provider: Some("system_tts".into()),
                    stem_origin: None,
                },
                EditOp::AddAudioClip {
                    clip_id: Some("bgm_1".into()),
                    track_id: "a3".into(),
                    label: "BGM".into(),
                    path: "/tmp/bgm.mp3".into(),
                    start_ms: 0,
                    duration_ms: Some(8000),
                    volume: Some(0.5),
                    subtitle_cue_id: None,
                    voice_name: None,
                    provider: Some("local".into()),
                    stem_origin: None,
                },
                EditOp::UpdateAudioMix {
                    original_volume: Some(0.9),
                    dub_volume: Some(1.2),
                    bgm_volume: Some(0.35),
                    duck_original_on_dub: Some(true),
                    duck_gain: Some(0.15),
                    mute_original_audio: Some(false),
                },
            ],
        )
        .unwrap();
        apply_draft(&mut proj, &d1.draft_id, Some(1)).unwrap();
        assert_eq!(proj.audio_clips.len(), 2);
        assert!((proj.audio_mix.dub_volume - 1.2).abs() < 1e-6);

        // Delete 0..500ms: dub shifts from 2000 -> 1500ms, bgm trims 500ms and stays 0..7500.
        let rev2 = proj.revision;
        let d2 = propose_draft(
            &mut proj,
            rev2,
            "local_rule",
            "local_rule",
            "trim intro",
            vec![EditOp::DeleteRange {
                start_ms: 0,
                end_ms: 500,
                reason: "intro".into(),
                force_speech_cut: false,
            }],
        )
        .unwrap();
        apply_draft(&mut proj, &d2.draft_id, Some(2)).unwrap();
        let dub = proj.audio_clips.iter().find(|c| c.clip_id == "dub_1").unwrap();
        assert_eq!((dub.start_ms, dub.duration_ms), (1500, 1500));
        let bgm = proj.audio_clips.iter().find(|c| c.clip_id == "bgm_1").unwrap();
        assert_eq!((bgm.start_ms, bgm.duration_ms, bgm.source_in_ms), (0, 7500, 500));

        // Remove dub clip.
        let rev3 = proj.revision;
        let d3 = propose_draft(
            &mut proj,
            rev3,
            "desktop_ui",
            "desktop_ui",
            "remove dub",
            vec![EditOp::RemoveAudioClip {
                clip_id: "dub_1".into(),
            }],
        )
        .unwrap();
        apply_draft(&mut proj, &d3.draft_id, Some(3)).unwrap();
        assert_eq!(proj.audio_clips.len(), 1);

        // Undo brings dub back.
        undo_last(&mut proj).unwrap();
        assert_eq!(proj.audio_clips.len(), 2);
    }

    #[test]
    fn audio_trim_envelope_and_marker_ripple_with_undo() {
        let mut proj = sample_project();
        apply_direct_op(
            &mut proj,
            "add bgm",
            EditOp::AddAudioClip {
                clip_id: Some("bgm_1".into()),
                track_id: "a3".into(),
                label: "BGM".into(),
                path: "/tmp/bgm.mp3".into(),
                start_ms: 0,
                duration_ms: Some(6000),
                volume: Some(0.8),
                subtitle_cue_id: None,
                voice_name: None,
                provider: Some("local".into()),
                stem_origin: None,
            },
        )
        .unwrap();

        // Envelope sorts, clamps, deduplicates within 10ms, and enforces MAX_GAIN_POINTS.
        let too_many: Vec<GainPoint> = (0..=MAX_GAIN_POINTS)
            .map(|i| GainPoint {
                time_ms: (i as u64) * 50,
                level: 1.0,
            })
            .collect();
        let limit_err = apply_direct_op(
            &mut proj,
            "too many pts",
            EditOp::SetAudioEnvelope {
                clip_id: "bgm_1".into(),
                volume: None,
                fade_in_ms: None,
                fade_out_ms: None,
                gain_points: Some(too_many),
            },
        )
        .unwrap_err();
        assert_eq!(limit_err.code, "INVALID_INPUT");

        apply_direct_op(
            &mut proj,
            "set envelope",
            EditOp::SetAudioEnvelope {
                clip_id: "bgm_1".into(),
                volume: Some(1.1),
                fade_in_ms: Some(500),
                fade_out_ms: Some(800),
                gain_points: Some(vec![
                    GainPoint { time_ms: 2000, level: 3.0 }, // clamps to 2.0
                    GainPoint { time_ms: 1000, level: 0.4 },
                    GainPoint { time_ms: 1006, level: 0.9 }, // within 10ms -> overrides 0.4
                    GainPoint { time_ms: 300, level: 1.0 },
                ]),
            },
        )
        .unwrap();
        let bgm = proj.audio_clips.iter().find(|c| c.clip_id == "bgm_1").unwrap();
        assert_eq!((bgm.fade_in_ms, bgm.fade_out_ms), (500, 800));
        assert_eq!(bgm.gain_points.len(), 3);
        assert_eq!(bgm.gain_points[0].time_ms, 300);
        assert_eq!(bgm.gain_points[1].time_ms, 1006);
        assert!((bgm.gain_points[1].level - 0.9).abs() < 1e-6);
        assert!((bgm.gain_points[2].level - 2.0).abs() < 1e-6);

        // TrimAudioClip advancing source_in by 400ms shifts gain_points left & drops <400ms point.
        apply_direct_op(
            &mut proj,
            "trim audio head",
            EditOp::TrimAudioClip {
                clip_id: "bgm_1".into(),
                new_start_ms: Some(400),
                new_source_in_ms: Some(400),
                new_duration_ms: 1100,
            },
        )
        .unwrap();
        let bgm_trimmed = proj.audio_clips.iter().find(|c| c.clip_id == "bgm_1").unwrap();
        assert_eq!(bgm_trimmed.start_ms, 400);
        assert_eq!(bgm_trimmed.duration_ms, 1100);
        // fade_in=500, fade_out capped to 1100-500=600
        assert_eq!((bgm_trimmed.fade_in_ms, bgm_trimmed.fade_out_ms), (500, 600));
        // 300 dropped (<400), 1006->606 kept, 2000->1600 dropped (>1100)
        assert_eq!(bgm_trimmed.gain_points.len(), 1);
        assert_eq!(bgm_trimmed.gain_points[0].time_ms, 606);

        undo_last(&mut proj).unwrap();
        let bgm_restored = proj.audio_clips.iter().find(|c| c.clip_id == "bgm_1").unwrap();
        assert_eq!(bgm_restored.gain_points.len(), 3);
        assert_eq!(bgm_restored.fade_out_ms, 800);

        // Marker upsert, delete-range ripple, remove, and undo.
        apply_direct_op(
            &mut proj,
            "mk1",
            EditOp::UpsertMarker {
                marker_id: Some("m_early".into()),
                at_ms: 200,
                label: "开场".into(),
                color: None,
            },
        )
        .unwrap();
        apply_direct_op(
            &mut proj,
            "mk2",
            EditOp::UpsertMarker {
                marker_id: Some("m_mid".into()),
                at_ms: 1200,
                label: "将被删".into(),
                color: None,
            },
        )
        .unwrap();
        apply_direct_op(
            &mut proj,
            "mk3",
            EditOp::UpsertMarker {
                marker_id: Some("m_late".into()),
                at_ms: 4000,
                label: "高潮".into(),
                color: Some("#06b6d4".into()),
            },
        )
        .unwrap();
        assert_eq!(proj.markers.len(), 3);

        apply_direct_op(
            &mut proj,
            "cut middle",
            EditOp::DeleteRange {
                start_ms: 1000,
                end_ms: 2000,
                reason: "blank".into(),
                force_speech_cut: false,
            },
        )
        .unwrap();
        assert_eq!(proj.markers.len(), 2);
        assert_eq!(proj.markers[0].at_ms, 200);
        assert_eq!(proj.markers[1].at_ms, 3000);

        undo_last(&mut proj).unwrap();
        assert_eq!(proj.markers.len(), 3);
        assert_eq!(proj.markers[2].at_ms, 4000);

        apply_direct_op(
            &mut proj,
            "rm mk",
            EditOp::RemoveMarker {
                marker_id: "m_mid".into(),
            },
        )
        .unwrap();
        assert_eq!(proj.markers.len(), 2);
    }

    #[test]
    fn undo_redo_roundtrip_restores_score_plan_and_clears_on_new_edit() {
        use crate::editor_core::model::{compute_score_source_key, ScoreCue, ScorePlan};
        let mut proj = sample_project();
        let plan = ScorePlan {
            cues: vec![ScoreCue {
                title: "初段".into(),
                reason: "试探".into(),
                music_prompt: "低音大提琴".into(),
                action: "add".into(),
                start_ms: 0,
                end_ms: 4000,
                locked: false,
                bed_id: None,
                bed_in_ms: 0,
                music_id: None,
                music_in_ms: 0,
                auto_mix: true,
                gain: 0.3,
                fade_in_ms: 200,
                return_ms: 300,
                local_bed_path: None,
                local_music_path: None,
                local_source: None,
            }],
            source_key: compute_score_source_key(&proj),
            materialized: None,
            created_track_ids: None,
        };
        push_snapshot(&mut proj, "保存配乐决策");
        proj.score_plan = Some(plan.clone());
        proj.revision += 1;
        assert_eq!(proj.undo_stack.len(), 1);
        assert!(proj.redo_stack.is_empty());

        undo_last(&mut proj).unwrap();
        assert!(proj.score_plan.is_none());
        assert_eq!(proj.redo_stack.len(), 1);

        redo_last(&mut proj).unwrap();
        assert_eq!(proj.score_plan, Some(plan));
        assert!(proj.redo_stack.is_empty());

        undo_last(&mut proj).unwrap();
        assert_eq!(proj.redo_stack.len(), 1);
        apply_direct_op(
            &mut proj,
            "新标记",
            EditOp::UpsertMarker {
                marker_id: Some("mk_new".into()),
                at_ms: 500,
                label: "分支编辑".into(),
                color: None,
            },
        )
        .unwrap();
        assert!(proj.redo_stack.is_empty());
    }

    #[test]
    fn rpc_transform_reorder_paste_remove_and_aspect_support_undo() {
        use crate::editor_core::model::{append_media_to_project, MediaAsset};
        use crate::editor_core::rpc::execute_on_loaded_project;
        use serde_json::json;

        let mut proj = sample_project();
        append_media_to_project(
            &mut proj,
            vec![MediaAsset {
                media_id: "m2".into(),
                path: "/tmp/second.mp4".into(),
                duration_ms: 3000,
                width: 1080,
                height: 1920,
                fps: 30.0,
                has_audio: true,
                size_bytes: 1024,
                sha256_prefix: "m2".into(),
                preview: None,
            }],
        )
        .unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("ops.hmproj.json");
        let first_id = proj.tracks[0].clips[0].clip_id.clone();

        execute_on_loaded_project(
            "clip.transform",
            &json!({"clip_id": first_id, "flip_horizontal": true, "rotation": 90}),
            &mut proj,
            &path,
        )
        .unwrap();
        assert!(proj.tracks[0].clips[0].flip_horizontal);
        assert_eq!(proj.tracks[0].clips[0].rotation, 90);

        execute_on_loaded_project(
            "clip.reorder",
            &json!({"clip_id": first_id, "target_index": 1}),
            &mut proj,
            &path,
        )
        .unwrap();
        assert_eq!(proj.tracks[0].clips[1].clip_id, first_id);
        assert_eq!(proj.tracks[0].clips[0].start_ms, 0);
        assert_eq!(proj.tracks[0].clips[1].start_ms, 3000);

        let pasted = execute_on_loaded_project(
            "clip.paste",
            &json!({"kind": "video", "clip_id": first_id}),
            &mut proj,
            &path,
        )
        .unwrap();
        assert_eq!(proj.tracks[0].clips.len(), 3);
        let pasted_id = pasted["clip_id"].as_str().unwrap().to_string();

        execute_on_loaded_project(
            "clip.remove",
            &json!({"clip_id": pasted_id}),
            &mut proj,
            &path,
        )
        .unwrap();
        assert_eq!(proj.tracks[0].clips.len(), 2);

        execute_on_loaded_project(
            "project.set_aspect",
            &json!({"aspect_ratio": "16:9"}),
            &mut proj,
            &path,
        )
        .unwrap();
        assert_eq!(proj.aspect_ratio, "16:9");
        assert_eq!(proj.platform_safe_zone, "standard");
        assert_eq!(proj.width, 1920);
        assert_eq!(proj.height, 1080);

        undo_last(&mut proj).unwrap();
        assert_eq!(proj.aspect_ratio, "9:16");
    }

    #[test]
    fn split_clip_and_delete_range_remap_time_jumps_and_ripple_score_cues() {
        use crate::editor_core::model::{compute_score_source_key, ScoreCue, ScorePlan, TimeJumpInsert};
        let mut proj = sample_project();
        let c1 = proj.tracks[0].clips[0].clip_id.clone();
        let m1_id = proj.tracks[0].clips[0].media_id.clone();
        let c1_end = proj.tracks[0].clips[0].end_ms();
        proj.tracks[0].clips.push(TrackClip {
            clip_id: "c2_extra".into(),
            media_id: m1_id,
            label: "镜2".into(),
            start_ms: c1_end,
            duration_ms: 2000,
            source_in_ms: 0,
            speed: 1.0,
            volume: 1.0,
            muted: false,
            locked: false,
            fade_in_ms: 0,
            fade_out_ms: 0,
            flip_horizontal: false,
            rotation: 0,
            cloud_ref: None,
            transition: None,
            transition_duration_ms: None,
            visual_effect: None,
            flashback_spans: None,
        });
        proj.time_jumps.push(TimeJumpInsert {
            insert_id: "tj_s".into(),
            after_clip_id: c1.clone(),
            mode: "short_black_card".into(),
            black_duration_ms: 500,
            card_duration_ms: 1200,
            time_text: "次日".into(),
            location_text: String::new(),
            dedupe_scene_card: true,
        });
        proj.score_plan = Some(ScorePlan {
            cues: vec![ScoreCue {
                title: "尾段".into(),
                reason: "推进".into(),
                music_prompt: "弦乐".into(),
                action: "add".into(),
                start_ms: 2000,
                end_ms: 4000,
                locked: false,
                bed_id: None,
                bed_in_ms: 0,
                music_id: None,
                music_in_ms: 0,
                auto_mix: true,
                gain: 0.3,
                fade_in_ms: 200,
                return_ms: 300,
                local_bed_path: None,
                local_music_path: None,
                local_source: None,
            }],
            source_key: compute_score_source_key(&proj),
            materialized: None,
            created_track_ids: None,
        });

        let split_at = proj.tracks[0].clips[0].start_ms + 500;
        apply_direct_op(
            &mut proj,
            "分割",
            EditOp::SplitClip {
                clip_id: c1.clone(),
                at_ms: split_at,
            },
        )
        .unwrap();
        let right_id = proj.tracks[0].clips[1].clip_id.clone();
        assert_eq!(proj.time_jumps[0].after_clip_id, right_id);

        apply_delete_range(&mut proj, 0, 1000).unwrap();
        let cue = &proj.score_plan.as_ref().unwrap().cues[0];
        assert_eq!((cue.start_ms, cue.end_ms), (1000, 3000));

        // Removing the clip targeted by the time jump remaps to the preceding surviving clip.
        let right_pos = proj.tracks[0].clips.iter().position(|c| c.clip_id == right_id).unwrap();
        let right_s = proj.tracks[0].clips[right_pos].start_ms;
        let right_e = proj.tracks[0].clips[right_pos].end_ms();
        apply_delete_range(&mut proj, right_s, right_e).unwrap();
        assert!(proj.time_jumps.len() <= 1);
    }

    #[test]
    fn review_notes_lifecycle_survives_apply_undo_and_redo() {
        use crate::editor_core::model::ReviewNote;

        let mut proj = sample_project();
        let base_rev = proj.revision;
        proj.review_notes.push(ReviewNote {
            note_id: "n1".into(),
            created_revision: base_rev,
            target_type: "range".into(),
            target_id: None,
            start_ms: 0,
            end_ms: 1000,
            category: "pacing".into(),
            comment: "开头稍慢".into(),
            status: "open".into(),
            author: "human".into(),
            resolved_by_draft_id: None,
            created_at: "2026-12-26T00:00:00Z".into(),
            updated_at: "2026-12-26T00:00:00Z".into(),
        });

        let draft = propose_draft_with_notes(
            &mut proj,
            base_rev,
            "codex",
            "codex",
            "调整响度并处理批注",
            vec![EditOp::SetTargetLufs { target_lufs: -16.0 }],
            vec!["n1".into()],
        )
        .unwrap();
        let draft_id = draft.draft_id.clone();

        apply_draft(&mut proj, &draft_id, Some(base_rev)).unwrap();
        let n1 = proj.review_notes.iter().find(|n| n.note_id == "n1").unwrap();
        assert_eq!(n1.status, "addressed");
        assert_eq!(n1.resolved_by_draft_id.as_deref(), Some(draft_id.as_str()));

        // 应用后再新增一条批注，撤销和重做都不应丢失这条新批注。
        proj.review_notes.push(ReviewNote {
            note_id: "n2".into(),
            created_revision: proj.revision,
            target_type: "range".into(),
            target_id: None,
            start_ms: 2000,
            end_ms: 3000,
            category: "cut".into(),
            comment: "后续新增意见".into(),
            status: "open".into(),
            author: "human".into(),
            resolved_by_draft_id: None,
            created_at: "2026-12-26T00:01:00Z".into(),
            updated_at: "2026-12-26T00:01:00Z".into(),
        });

        undo_last(&mut proj).unwrap();
        assert_eq!(proj.review_notes.len(), 2);
        let n1_after_undo = proj.review_notes.iter().find(|n| n.note_id == "n1").unwrap();
        assert_eq!(n1_after_undo.status, "open");
        assert!(n1_after_undo.resolved_by_draft_id.is_none());
        let n2_after_undo = proj.review_notes.iter().find(|n| n.note_id == "n2").unwrap();
        assert_eq!(n2_after_undo.status, "open");
        assert_eq!(n2_after_undo.comment, "后续新增意见");

        redo_last(&mut proj).unwrap();
        assert_eq!(proj.review_notes.len(), 2);
        let n1_after_redo = proj.review_notes.iter().find(|n| n.note_id == "n1").unwrap();
        assert_eq!(n1_after_redo.status, "addressed");
        assert_eq!(n1_after_redo.resolved_by_draft_id.as_deref(), Some(draft_id.as_str()));
        let n2_after_redo = proj.review_notes.iter().find(|n| n.note_id == "n2").unwrap();
        assert_eq!(n2_after_redo.comment, "后续新增意见");
    }
}
