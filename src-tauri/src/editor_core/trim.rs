//! 主轨修剪。手柄只改变选中的一侧；没有指定轨道位置的旧草案才使用磁吸映射。
use super::model::{EditorError, ProjectFile};

struct Ripple {
    start: u64,
    old_end: u64,
    new_end: u64,
    // 正值剪掉头部，负值向前恢复源素材。
    head: i64,
}

impl Ripple {
    fn map(&self, t: u64, end: bool) -> u64 {
        if t < self.start || (end && t == self.start) {
            t
        } else if t > self.old_end || (!end && t == self.old_end) {
            self.new_end.saturating_add(t - self.old_end)
        } else {
            t.saturating_add_signed(-self.head)
                .clamp(self.start, self.new_end)
        }
    }

    fn range(&self, start: &mut u64, end: &mut u64) -> bool {
        *start = self.map(*start, false);
        *end = self.map(*end, true);
        *end > *start
    }

    fn point(&self, t: u64) -> Option<u64> {
        if (self.start..self.old_end).contains(&t) {
            let shifted = t.saturating_add_signed(-self.head);
            if self.head > 0 && t - self.start < self.head as u64 || shifted >= self.new_end {
                return None;
            }
        }
        Some(self.map(t, false))
    }

    fn linked(&self, p: &mut ProjectFile) -> Result<(), EditorError> {
        p.subtitles
            .retain_mut(|v| self.range(&mut v.start_ms, &mut v.end_ms));
        p.overlays
            .retain_mut(|v| self.range(&mut v.start_ms, &mut v.end_ms));
        p.findings
            .retain_mut(|v| self.range(&mut v.start_ms, &mut v.end_ms));
        p.markers.retain_mut(|v| {
            self.point(v.at_ms).is_some_and(|t| {
                v.at_ms = t;
                true
            })
        });
        // 长配乐跨过切点时保持音频连续，不重启或拉伸；切点之后的音频整体跟随。
        for audio in &mut p.audio_clips {
            let start = audio.start_ms;
            let end = audio.end_ms();
            let next = self.map(start, false);
            let stop = self.map(end, true);
            if audio.track_id == "a3" && (start < self.start && end > self.start || audio.locked) {
                continue;
            }
            let duration = stop.saturating_sub(next).min(audio.duration_ms);
            if next == start && duration == audio.duration_ms {
                continue;
            }
            if audio.locked {
                return Err(EditorError::locked_target("关联音频已锁定，无法跟随修剪"));
            }
            let removed = self
                .start
                .saturating_add_signed(self.head)
                .saturating_sub(start)
                .min(audio.duration_ms - duration);
            if removed > 0 && start >= self.start {
                audio.source_in_ms = audio
                    .source_in_ms
                    .saturating_add((removed as f64 * audio.speed).round() as u64);
                audio.gain_points.retain_mut(|pt| {
                    if pt.time_ms < removed {
                        return false;
                    }
                    pt.time_ms -= removed;
                    true
                });
            }
            audio.start_ms = next;
            audio.duration_ms = duration;
            audio.gain_points.retain(|pt| pt.time_ms <= duration);
            audio.fade_in_ms = audio.fade_in_ms.min(duration);
            audio.fade_out_ms = audio.fade_out_ms.min(duration - audio.fade_in_ms);
        }
        p.audio_clips.retain(|a| a.duration_ms > 0);
        if let Some(analysis) = p.last_analysis.as_mut() {
            analysis
                .non_silent_spans
                .retain_mut(|(start, end)| self.range(start, end));
            analysis
                .shots
                .retain_mut(|s| self.range(&mut s.start_ms, &mut s.end_ms));
            for (i, shot) in analysis.shots.iter_mut().enumerate() {
                shot.shot_index = i + 1;
                shot.duration_ms = shot.end_ms - shot.start_ms;
                shot.mid_ms = shot.start_ms + shot.duration_ms / 2;
            }
            analysis.protected_ranges_count = p.findings.iter().filter(|f| f.in_speech).count();
            analysis.safe_waste_count = p
                .findings
                .iter()
                .filter(|f| f.safe_to_trim && !f.in_speech)
                .count();
        }
        if let Some(r) = p.last_rhythm.as_mut() {
            for beats in [&mut r.beats_ms, &mut r.downbeats_ms] {
                beats.retain_mut(|t| {
                    self.point(*t).is_some_and(|v| {
                        *t = v;
                        true
                    })
                });
            }
        }
        p.last_contact_sheets.clear();
        Ok(())
    }
}

pub fn trim_main(
    project: &mut ProjectFile,
    id: &str,
    new_start: Option<u64>,
    source_in: Option<u64>,
    duration: u64,
) -> Result<(), EditorError> {
    if duration < 100 {
        return Err(EditorError::invalid_input("片段时长不能小于 100ms"));
    }
    // 同一镜头连续收短、拉回：以最早的连续修剪快照投影时码，恢复被截的字幕和标记。
    let source_in = source_in.or_else(|| {
        project
            .primary_video_track()?
            .clips
            .iter()
            .find(|c| c.clip_id == id)
            .map(|c| c.source_in_ms)
    });
    let baseline = project
        .undo_stack
        .iter()
        .rev()
        .enumerate()
        .take_while(|(i, s)| {
            s.trim_id.as_deref() == Some(id)
                && s.revision.checked_add(*i as u64) == Some(project.revision)
        })
        .filter(|(i, _)| *i > 0)
        .last()
        .map(|(_, s)| s);
    if let Some(old) = baseline.filter(|_| new_start.is_none()) {
        project.tracks.clone_from(&old.tracks);
        project.subtitles.clone_from(&old.subtitles);
        project.overlays.clone_from(&old.overlays);
        project.markers.clone_from(&old.markers);
        project.audio_clips.clone_from(&old.audio_clips);
        if let Some(timing) = &old.timing {
            project.findings.clone_from(&timing.findings);
            project.last_analysis.clone_from(&timing.analysis);
            project.last_rhythm.clone_from(&timing.rhythm);
            project.last_contact_sheets.clone_from(&timing.sheets);
        }
    }
    let track = project
        .primary_video_track()
        .ok_or_else(|| EditorError::not_found("主轨不存在"))?;
    let clip = track
        .clips
        .iter()
        .find(|v| v.clip_id == id)
        .ok_or_else(|| EditorError::not_found("未找到要修剪的画面片段"))?;
    if track.locked || clip.locked {
        return Err(EditorError::locked_target("片段或主轨已锁定，无法修剪"));
    }
    let source = source_in.unwrap_or(clip.source_in_ms);
    let rate = clip.speed.max(0.1);
    let asset = project
        .find_media(&clip.media_id)
        .ok_or_else(|| EditorError::not_found("缺少源视频"))?;
    if asset.duration_ms > 0
        && source.saturating_add((duration as f64 * rate).round() as u64) > asset.duration_ms
    {
        return Err(EditorError::invalid_input("修剪超出源视频可用范围"));
    }
    if let Some(start) = new_start {
        // 时间轴出入点和源素材出入点都要固定。不能在这里回贴、二次量化或套用旧快照。
        let end = start.checked_add(duration)
            .ok_or_else(|| EditorError::invalid_input("轨道时间超出范围"))?;
        if start == clip.start_ms {
            if source != clip.source_in_ms {
                return Err(EditorError::invalid_input("调整右手柄时不能改变素材入点"));
            }
        } else {
            let old_out = clip.source_in_ms.saturating_add(clip.source_used_ms());
            let new_out = source.saturating_add((duration as f64 * rate).round() as u64);
            if end != clip.end_ms() || new_out != old_out {
                return Err(EditorError::invalid_input("调整左手柄时不能改变出点"));
            }
        }
        if track.clips.iter().any(|c| {
            c.clip_id != id && start < c.end_ms() && end > c.start_ms
        }) {
            return Err(EditorError::invalid_input("修剪范围与相邻片段重叠"));
        }
        let target = project.primary_video_track_mut()
            .and_then(|t| t.clips.iter_mut().find(|c| c.clip_id == id))
            .ok_or_else(|| EditorError::not_found("未找到要修剪的画面片段"))?;
        let head_delta = ((source as f64 - target.source_in_ms as f64) / rate).round() as i64;
        let (ve, spans) = super::model::shift_flashback_spans(target, head_delta, duration);
        target.start_ms = start;
        target.source_in_ms = source;
        target.duration_ms = duration;
        target.visual_effect = ve;
        target.flashback_spans = spans;
        target.fade_in_ms = target.fade_in_ms.min(duration);
        target.fade_out_ms = target.fade_out_ms.min(duration - target.fade_in_ms);
        // 字幕、配乐、标记、其他画面均保留绝对时码；A1 直接使用主轨的源区间。
        project.last_contact_sheets.clear();
        return Ok(());
    }
    let ripple = Ripple {
        start: clip.start_ms,
        old_end: clip.end_ms(),
        new_end: clip.start_ms.saturating_add(duration),
        head: ((source as f64 - clip.source_in_ms as f64) / rate).round() as i64,
    };
    let track = project
        .primary_video_track_mut()
        .ok_or_else(|| EditorError::not_found("主轨不存在"))?;
    for c in &mut track.clips {
        if c.clip_id == id {
            let (ve, spans) = super::model::shift_flashback_spans(c, ripple.head, duration);
            c.source_in_ms = source;
            c.duration_ms = duration;
            c.visual_effect = ve;
            c.flashback_spans = spans;
            c.fade_in_ms = c.fade_in_ms.min(duration);
            c.fade_out_ms = c.fade_out_ms.min(duration - c.fade_in_ms);
        } else if c.start_ms >= ripple.old_end && ripple.new_end != ripple.old_end {
            if c.locked {
                return Err(EditorError::locked_target("后续片段已锁定，无法自动贴合"));
            }
            c.start_ms = ripple.map(c.start_ms, false);
        }
    }
    ripple.linked(project)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::editor_core::{
        draft::{apply_direct_op, undo_last},
        model::{
            init_project_from_media_list, AnalysisSummary, EditOp, MediaAsset, ShotSegment,
            SubtitleCue, TimelineMarker,
        },
    };
    fn project() -> ProjectFile {
        let mut p = init_project_from_media_list(
            None,
            ["one", "two", "three"]
                .iter()
                .map(|&id| MediaAsset {
                    media_id: id.into(),
                    path: format!("{id}.mp4"),
                    duration_ms: 4000,
                    width: 854,
                    height: 480,
                    fps: 25.,
                    has_audio: true,
                    size_bytes: 4,
                    sha256_prefix: "test".into(),
                    preview: None,
                })
                .collect(),
        )
        .unwrap();
        p.subtitles = vec![
            (2000, 3100),
            (3900, 4500),
            (4600, 4800),
            (5200, 6300),
            (8200, 9400),
        ]
        .into_iter()
        .map(|(s, e)| SubtitleCue {
            cue_id: s.to_string(),
            text: "对白".into(),
            role: "dialogue".into(),
            start_ms: s,
            end_ms: e,
            speaker: None,
            typo_hint: None,
        })
        .collect();
        p.markers.push(TimelineMarker {
            marker_id: "m".into(),
            label: "转折".into(),
            at_ms: 9000,
            color: "#123456".into(),
        });
        p.last_analysis = Some(AnalysisSummary {
            analyzed_at: "now".into(),
            shots: vec![ShotSegment {
                shot_index: 1,
                start_ms: 4000,
                end_ms: 8000,
                duration_ms: 4000,
                mid_ms: 6000,
            }],
            non_silent_spans: vec![(8200, 9400)],
            measured_lufs: None,
            measured_true_peak_dbtp: None,
            protected_ranges_count: 0,
            safe_waste_count: 0,
            ..Default::default()
        });
        p
    }
    fn trim(p: &mut ProjectFile, source: u64, duration: u64) -> Result<(), EditorError> {
        let op = EditOp::TrimClip {
            clip_id: p.tracks[0].clips[1].clip_id.clone(),
            new_start_ms: None,
            new_source_in_ms: Some(source),
            new_duration_ms: duration,
        };
        apply_direct_op(p, "剪辑", op).map(|_| ())
    }

    fn edge(p: &mut ProjectFile, i: usize, start: u64, source: u64, duration: u64) -> Result<(), EditorError> {
        let params = serde_json::json!({
            "clip_id": p.tracks[0].clips[i].clip_id,
            "project_id": p.project_id, "expected_revision": p.revision,
            "new_start_ms": start, "new_source_in_ms": source, "new_duration_ms": duration
        });
        super::super::rpc::execute_on_loaded_project(
            "clip.trim", &params, p, std::path::Path::new("edge.hmproj.json"),
        ).map(|_| ())
    }

    #[test]
    fn left_edge_stays_put_after_rpc_reload_retrim_and_undo() {
        let mut p = project();
        p.tracks[0].clips[2].locked = true;
        let subtitles = serde_json::to_value(&p.subtitles).unwrap();
        for start in [5000, 5500, 4200, 4000] {
            edge(&mut p, 1, start, start - 4000, 8000 - start).unwrap();
            p = serde_json::from_slice(&serde_json::to_vec(&p).unwrap()).unwrap();
            let clips = &p.tracks[0].clips;
            assert_eq!((clips[1].start_ms, clips[1].end_ms()), (start, 8000));
            assert_eq!(clips[1].source_in_ms + clips[1].source_used_ms(), 4000);
            assert_eq!(super::super::ffmpeg::clip_gap_ms(clips, 1), start - 4000);
            assert_eq!((clips[0].end_ms(), clips[2].start_ms), (4000, 8000));
            assert_eq!(p.total_duration_ms(), 12000);
            assert_eq!(p.markers[0].at_ms, 9000);
            assert_eq!(serde_json::to_value(&p.subtitles).unwrap(), subtitles);
        }
        undo_last(&mut p).unwrap();
        let clip = &p.tracks[0].clips[1];
        assert_eq!((clip.start_ms, clip.end_ms()), (4200, 8000));
    }

    #[test]
    fn edge_respects_adjacent_clips_locks_and_fixed_source_out_at_speed() {
        let mut p = project();
        p.source_media[1].duration_ms = 8000;
        p.tracks[0].clips[1].source_in_ms = 1000;
        p.tracks[0].clips[1].speed = 1.5;
        assert!(edge(&mut p, 1, 3998, 997, 4002).is_err()); // 不能覆盖前片
        assert!(edge(&mut p, 1, 4000, 1000, 4100).is_err()); // 不能覆盖后片
        assert!(edge(&mut p, 1, 4050, 1075, 3900).is_err()); // 出点改变
        assert!(edge(&mut p, 1, 4050, 1077, 3950).is_err()); // 源出点改变
        p.tracks[0].clips[1].locked = true;
        assert!(edge(&mut p, 1, 4050, 1075, 3950).is_err());
        assert!(p.undo_stack.is_empty());
        p.tracks[0].clips[1].locked = false;
        edge(&mut p, 1, 4051, 1076, 3949).unwrap();
        edge(&mut p, 1, 4051, 1076, 3000).unwrap();
        assert_eq!(p.tracks[0].clips[1].start_ms, 4051);
        assert_eq!(p.tracks[0].clips[2].start_ms, 8000);
    }

    #[test]
    fn edge_handles_leading_gap_and_never_rewinds_previous_ripple_edits() {
        let mut p = project();
        trim(&mut p, 1000, 3000).unwrap();
        edge(&mut p, 1, 4200, 1200, 2800).unwrap();
        assert_eq!(p.tracks[0].clips[1].end_ms(), 7000);
        assert_eq!(p.tracks[0].clips[2].start_ms, 7000);
        edge(&mut p, 0, 250, 250, 3750).unwrap();
        assert_eq!(super::super::ffmpeg::clip_gap_ms(&p.tracks[0].clips, 0), 250);
        edge(&mut p, 0, 0, 0, 4000).unwrap();
        assert_eq!(p.tracks[0].clips[0].end_ms(), 4000);
    }

    #[test]
    fn legacy_draft_ripples_linked_timing_and_undo_is_lossless() {
        let mut p = project();
        trim(&mut p, 1000, 3000).unwrap();
        assert_eq!(p.tracks[0].clips[1].start_ms, 4000);
        assert_eq!(p.tracks[0].clips[1].source_in_ms, 1000);
        assert_eq!(p.tracks[0].clips[2].start_ms, 7000);
        let cues: Vec<_> = p.subtitles.iter().map(|c| (c.start_ms, c.end_ms)).collect();
        assert_eq!(
            cues,
            [(2000, 3100), (3900, 4000), (4200, 5300), (7200, 8400)]
        );
        assert_eq!(p.markers[0].at_ms, 8000);
        assert_eq!(p.last_analysis.as_ref().unwrap().shots[0].mid_ms, 5500);
        undo_last(&mut p).unwrap();
        assert_eq!(p.total_duration_ms(), 12000);
        assert_eq!(p.markers[0].at_ms, 9000);
        assert_eq!(
            p.last_analysis.as_ref().unwrap().non_silent_spans,
            [(8200, 9400)]
        );
        assert_eq!(p.subtitles.len(), 5);
    }
    #[test]
    fn legacy_draft_respects_locks_source_limits_and_original_in_point() {
        let mut p = project();
        p.tracks[0].clips[2].locked = true;
        assert!(trim(&mut p, 0, 2000).is_err());
        p.tracks[0].clips[2].locked = false;
        assert!(trim(&mut p, 1000, 3001).is_err());
        assert!(trim(&mut p, 0, 99).is_err());
        assert!(p.undo_stack.is_empty());
        trim(&mut p, 0, 2000).unwrap();
        assert_eq!(p.tracks[0].clips[2].start_ms, 6000);
        assert_eq!(p.subtitles[3].end_ms, 6000);
        assert_eq!(p.subtitles[4].start_ms, 6200);
        trim(&mut p, 0, 4000).unwrap();
        assert_eq!(p.tracks[0].clips[2].start_ms, 8000);
        assert_eq!(p.subtitles[3].end_ms, 6300);
        trim(&mut p, 1000, 3000).unwrap();
        trim(&mut p, 0, 4000).unwrap();
        assert_eq!(p.subtitles.len(), 5);
        assert_eq!(p.subtitles[2].start_ms, 4600);
    }
}
