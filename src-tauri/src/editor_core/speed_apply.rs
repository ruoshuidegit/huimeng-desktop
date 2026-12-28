//! 将已审精剪草案一次映射到工程。预演和应用共用同一套校验，版本、快照和提交由草案事务管理。
use std::collections::HashSet;

use super::draft::{merge_intervals, speech_protected_spans};
use super::model::{stable_uuid, AudioClip, EditorError, ProjectFile, TrackClip, MAX_TRACK_CLIPS};
use super::smart_polish::{SmartDecision, SmartPlan};
use super::speed_policy::elapsed_ms;

fn invalid(message: &str) -> EditorError {
    EditorError::invalid_input(message)
}

fn validate_removals(project: &ProjectFile, plan: &SmartPlan) -> Result<(), EditorError> {
    if plan.trim_aggressiveness == "aggressive" {
        let total = project.total_duration_ms();
        for r in &plan.removals {
            let (a, b) = (r.start_ms, r.end_ms);
            if a >= b || b > total {
                return Err(invalid("待裁片段超出工程时间范围，请重新分析"));
            }
            let touches = |left, right| a < right && left < b;
            if project
                .subtitles
                .iter()
                .any(|s| touches(s.start_ms, s.end_ms))
                || plan
                    .auto_subtitles
                    .iter()
                    .any(|s| touches(s.start_ms, s.end_ms))
                || project
                    .audio_clips
                    .iter()
                    .any(|c| c.track_id == "a2" && touches(c.start_ms, c.end_ms()))
            {
                return Err(EditorError::speech_protected(
                    "待裁片段涉及对白、字幕或配音，请重新核对",
                ));
            }
        }
        return Ok(());
    }
    let safe = merge_intervals(
        project
            .findings
            .iter()
            .filter(|f| f.safe_to_trim && !f.in_speech && f.start_ms < f.end_ms)
            .map(|f| (f.start_ms, f.end_ms))
            .collect(),
    );
    let protected = speech_protected_spans(project);
    for r in &plan.removals {
        let (a, b) = (r.start_ms, r.end_ms);
        if a >= b || !safe.iter().any(|&(left, right)| left <= a && b <= right) {
            return Err(invalid("待裁片段不在已审核的安全范围内，请重新分析"));
        }
        let touches = |left, right| a < right && left < b;
        if protected.iter().any(|&(left, right)| touches(left, right))
            || project
                .findings
                .iter()
                .any(|f| f.in_speech && touches(f.start_ms, f.end_ms))
            || project
                .audio_clips
                .iter()
                .any(|c| c.track_id == "a2" && touches(c.start_ms, c.end_ms()))
        {
            return Err(EditorError::speech_protected(
                "待裁片段涉及对白、字幕或配音，请重新核对",
            ));
        }
    }
    Ok(())
}

// 同一素材的连续原速镜头只在分析时拆分，落轨时保留原片段的身份与包络。
fn join_unchanged(plan: &SmartPlan) -> Result<Vec<SmartDecision>, EditorError> {
    let mut kept: Vec<SmartDecision> = Vec::new();
    for d in &plan.decisions {
        if d.start_ms >= d.end_ms || d.duration_ms < 40 || d.end_ms > plan.before_ms {
            return Err(invalid("精剪镜头的起止或时长无效"));
        }
        if d.points.is_empty()
            && (d.duration_ms != d.end_ms - d.start_ms
                || d.rendered_media_id.is_some()
                || d.interpolated)
        {
            return Err(invalid("保持原速的镜头不能变更时长或替换媒体"));
        }
        if let Some(prev) = kept.last_mut() {
            if prev.end_ms > d.start_ms {
                return Err(invalid("精剪镜头顺序错误或区间重叠"));
            }
            if prev.end_ms == d.start_ms
                && prev.clip_id == d.clip_id
                && prev.points.is_empty()
                && d.points.is_empty()
            {
                prev.end_ms = d.end_ms;
                prev.duration_ms = prev.end_ms - prev.start_ms;
                continue;
            }
        }
        kept.push(d.clone());
    }
    if kept.is_empty() {
        return Err(invalid("自动精剪不能移除全部画面"));
    }
    Ok(kept)
}

/// 左闭右开的原时间轴区间。废段时长变为零，未列出的主轨空隙维持原长。
struct Span<'a> {
    start: u64,
    end: u64,
    output: u64,
    duration: u64,
    points: &'a [(u64, f64)],
}

impl Span<'_> {
    fn at(&self, time: u64) -> u64 {
        if time >= self.end {
            return (self.output + self.duration).saturating_add(time - self.end);
        }
        if self.duration == 0 || time <= self.start {
            return self.output;
        }
        let Some(&(source, _)) = self.points.last() else {
            return self.output + (time - self.start);
        };
        let pos = source as f64 * ((time - self.start) as f64 / (self.end - self.start) as f64);
        let total = elapsed_ms(self.points, source as f64);
        let projected = self.duration as f64 * elapsed_ms(self.points, pos) / total;
        self.output + (projected.round() as u64).min(self.duration)
    }
}

struct Clock<'a>(Vec<Span<'a>>);

impl Clock<'_> {
    fn at(&self, time: u64) -> u64 {
        let i = self.0.partition_point(|part| part.start <= time);
        if i == 0 {
            time
        } else {
            self.0[i - 1].at(time)
        }
    }

    fn dub(&self, clip: &mut AudioClip, track_locked: bool) -> Result<(), EditorError> {
        let old = clip.start_ms;
        let start = self.at(old);
        let end = self.at(clip.end_ms());
        let duration = end.saturating_sub(start);
        if duration == 0 {
            return Err(EditorError::speech_protected("精剪会截断独立配音"));
        }
        if track_locked || clip.locked {
            if start != old
                || duration != clip.duration_ms
                || self
                    .0
                    .iter()
                    .any(|p| p.start < clip.end_ms() && old < p.end && !p.points.is_empty())
            {
                return Err(EditorError::locked_target(
                    "独立配音已锁定，无法随画面调整时间",
                ));
            }
            return Ok(());
        }
        // A2 保留源入点和全部发声范围，只改变成片区间；A3 的节拍、位置和包络不参与。
        let speed = clip.speed * clip.duration_ms as f64 / duration as f64;
        if !(0.25..=4.0).contains(&speed) {
            return Err(invalid("配音同步后的速度越界，请调整变速范围"));
        }
        let local = |ms: u64| {
            self.at(old.saturating_add(ms))
                .saturating_sub(start)
                .min(duration)
        };
        clip.fade_in_ms = local(clip.fade_in_ms);
        clip.fade_out_ms = duration - local(clip.duration_ms.saturating_sub(clip.fade_out_ms));
        for point in &mut clip.gain_points {
            point.time_ms = local(point.time_ms);
        }
        clip.gain_points.dedup_by(|a, b| {
            if a.time_ms == b.time_ms {
                b.level = a.level;
                true
            } else {
                false
            }
        });
        if clip.duration_ms != duration {
            clip.speed = speed;
        }
        clip.start_ms = start;
        clip.duration_ms = duration;
        Ok(())
    }
}

fn make_piece(
    project: &ProjectFile,
    clip: &TrackClip,
    d: &SmartDecision,
    part: &Span<'_>,
) -> Result<TrackClip, EditorError> {
    let mut next = clip.clone();
    next.start_ms = part.output;
    next.duration_ms = d.duration_ms;
    let advance = ((d.start_ms - clip.start_ms) as f64 * clip.speed).round() as u64;
    next.source_in_ms = clip
        .source_in_ms
        .checked_add(advance)
        .ok_or_else(|| invalid("源入点越界"))?;
    // 与采样和派生素材的裁剪逻辑一致，先换算两个绝对边界，再相减。
    let length = ((d.end_ms - clip.start_ms) as f64 * clip.speed).round() as u64 - advance;
    let source = project
        .find_media(&clip.media_id)
        .ok_or_else(|| invalid("找不到原片素材"))?;
    if length == 0
        || next.source_in_ms.saturating_add(length) > source.duration_ms.saturating_add(1)
    {
        return Err(invalid("精剪片段超出原片可用范围"));
    }
    if !d.points.is_empty() {
        if !(2..=12).contains(&d.points.len())
            || d.points[0].0 != 0
            || d.points.last().map(|p| p.0) != Some(length)
            || d.points.windows(2).any(|pair| pair[0].0 >= pair[1].0)
            || d.points
                .iter()
                .any(|&(_, rate)| !(0.25..=4.0).contains(&rate))
        {
            return Err(invalid("变速曲线与原片范围或目标时长不符"));
        }
        // 已有非整数倍速时，控制点从工程毫秒换算到源毫秒会分别舍入。
        // 单段误差上限是一毫秒乘以两端速度倒数均值；整数倍速没有这项误差。
        let rounding = if clip.speed.fract() == 0.0 {
            0.0
        } else {
            d.points
                .windows(2)
                .map(|p| (p[0].1.recip() + p[1].1.recip()) / 2.0)
                .sum::<f64>()
        };
        if (elapsed_ms(&d.points, length as f64) - d.duration_ms as f64).abs() > rounding + 0.500001
        {
            return Err(invalid("变速曲线与目标时长不符"));
        }
        if let Some(media_id) = &d.rendered_media_id {
            let media = project
                .find_media(media_id)
                .ok_or_else(|| invalid("变速素材尚未就绪"))?;
            let margin = (1000.0 / project.fps).ceil() as u64 + 1;
            if media_id == &clip.media_id
                || media.has_audio != source.has_audio
                || media.duration_ms.abs_diff(d.duration_ms) > margin
                || media.duration_ms.saturating_add(1) < d.duration_ms
            {
                return Err(invalid("变速素材的时长或原声不匹配，请重新生成精剪草案"));
            }
            next.media_id.clone_from(media_id);
            next.source_in_ms = 0;
            next.speed = 1.0;
        } else {
            let rate = length as f64 / d.duration_ms as f64;
            if d.interpolated
                || d.points.windows(2).any(|p| (p[1].1 - p[0].1).abs() > 1e-7)
                || !(0.25..=4.0).contains(&rate)
            {
                return Err(invalid("曲线变速或补帧需要已登记的变速素材"));
            }
            next.speed = rate;
        }
    }
    if !clip.locked {
        next.fade_in_ms = 0;
        next.fade_out_ms = 0;
    }
    let local_s = d.start_ms.saturating_sub(clip.start_ms);
    let local_e = d.end_ms.saturating_sub(clip.start_ms);
    let (ve, spans) = super::model::slice_flashback_spans(clip, local_s, local_e, d.duration_ms);
    next.visual_effect = ve;
    next.flashback_spans = spans;
    if local_s > 0 {
        next.transition = None;
        next.transition_duration_ms = None;
    }
    Ok(next)
}

fn build_track<'a>(
    project: &ProjectFile,
    plan: &SmartPlan,
    kept: &'a [SmartDecision],
) -> Result<(Vec<TrackClip>, Clock<'a>), EditorError> {
    let track = project
        .primary_video_track()
        .ok_or_else(|| invalid("主轨不存在"))?;
    if track.locked {
        return Err(EditorError::locked_target(
            "主视频轨已锁定，无法应用自动精剪",
        ));
    }
    if kept.len() > MAX_TRACK_CLIPS {
        return Err(EditorError::track_clip_limit(&track.track_id, kept.len()));
    }
    let mut originals: Vec<_> = track.clips.iter().collect();
    originals.sort_by_key(|clip| clip.start_ms);
    let mut seen = HashSet::new();
    let mut ids: HashSet<_> = project
        .tracks
        .iter()
        .flat_map(|t| t.clips.iter().map(|c| c.clip_id.clone()))
        .collect();
    let mut clock = Clock(Vec::new());
    let mut result = Vec::with_capacity(kept.len());
    let mut cuts: Vec<_> = plan
        .removals
        .iter()
        .map(|r| (r.start_ms, r.end_ms))
        .collect();
    cuts.sort_unstable();
    let mut cuts = cuts.into_iter().peekable();
    let mut shots = kept.iter().peekable();
    let (mut old_end, mut output) = (0_u64, 0_u64);
    for clip in originals {
        if !seen.insert(&clip.clip_id)
            || clip.start_ms < old_end
            || clip.duration_ms == 0
            || !(0.25..=4.0).contains(&clip.speed)
            || clip.start_ms.checked_add(clip.duration_ms).is_none()
        {
            return Err(invalid("原主轨重叠或片段信息无效"));
        }
        output = output
            .checked_add(clip.start_ms - old_end)
            .ok_or_else(|| invalid("主轨时长越界"))?;
        let mut cursor = clip.start_ms;
        let first = result.len();
        while cursor < clip.end_ms() {
            if let Some(r) = cuts.peek_mut().filter(|r| r.0 == cursor) {
                // 合并废段可与下一片相接，若中间跨了空隙，后续覆盖检查会拒绝。
                let end = r.1.min(clip.end_ms());
                r.0 = end;
                if end == r.1 {
                    cuts.next();
                }
                if clip.locked {
                    return Err(EditorError::locked_target("锁定片段不能裁剪"));
                }
                clock.0.push(Span {
                    start: cursor,
                    end,
                    output,
                    duration: 0,
                    points: &[],
                });
                cursor = end;
                continue;
            }
            let d = shots
                .next()
                .filter(|d| {
                    d.clip_id == clip.clip_id && d.start_ms == cursor && d.end_ms <= clip.end_ms()
                })
                .ok_or_else(|| invalid("精剪结果未完整覆盖原主轨，请重新分析"))?;
            if clip.locked
                && (!d.points.is_empty() || output != clip.start_ms || d.end_ms != clip.end_ms())
            {
                return Err(EditorError::locked_target(
                    "前序变速会移动锁定片段，无法应用",
                ));
            }
            let part = Span {
                start: cursor,
                end: d.end_ms,
                output,
                duration: d.duration_ms,
                points: &d.points,
            };
            output = output
                .checked_add(d.duration_ms)
                .ok_or_else(|| invalid("画面时长越界"))?;
            let mut item = make_piece(project, clip, d, &part)?;
            if result.len() > first {
                item.clip_id = stable_uuid(
                    &project.project_id,
                    &format!("speed:{}:{cursor}:{}", clip.clip_id, d.end_ms),
                );
                if !ids.insert(item.clip_id.clone()) {
                    return Err(invalid("精剪产生了重复片段，请刷新工程"));
                }
            }
            result.push(item);
            clock.0.push(part);
            cursor = d.end_ms;
        }
        // 同一原片只在首尾保留一次淡化，裁掉淡化的一部分时按剩余区间重新投影。
        if result.len() > first && !clip.locked {
            let fade_end = clock.at(clip
                .start_ms
                .saturating_add(clip.fade_in_ms)
                .min(clip.end_ms()));
            let fade_start = clock.at(clip
                .end_ms()
                .saturating_sub(clip.fade_out_ms)
                .max(clip.start_ms));
            let first_clip = &mut result[first];
            first_clip.fade_in_ms = fade_end
                .saturating_sub(first_clip.start_ms)
                .min(first_clip.duration_ms);
            let last = result.len() - 1;
            let last_clip = &mut result[last];
            last_clip.fade_out_ms = output.saturating_sub(fade_start).min(last_clip.duration_ms);
        }
        old_end = clip.end_ms();
    }
    if shots.next().is_some()
        || cuts.next().is_some()
        || output != plan.duration_ms
        || result.last().map(TrackClip::end_ms) != Some(output)
    {
        return Err(invalid("精剪结果的边界、空隙或总时长不一致"));
    }
    for i in 1..result.len() {
        let prev_ends_fb = super::model::clip_ends_in_flashback(&result[i - 1]);
        let curr_starts_fb = super::model::clip_starts_in_flashback(&result[i]);
        let min_dur = result[i - 1].duration_ms.min(result[i].duration_ms);
        if prev_ends_fb && curr_starts_fb {
            if result[i].transition.as_deref() == Some("fadewhite") {
                result[i].transition = None;
                result[i].transition_duration_ms = None;
            }
        } else if !prev_ends_fb && curr_starts_fb && min_dur >= 1200 {
            result[i].transition = Some("fadewhite".to_string());
            result[i].transition_duration_ms = Some(300);
        } else if prev_ends_fb && !curr_starts_fb && min_dur >= 1200 {
            result[i].transition = Some("fadewhite".to_string());
            result[i].transition_duration_ms = Some(200);
        }
    }
    Ok((result, clock))
}

/// 质检需要精剪前的镜头数和对白时间。先用应用草案时的相同时钟核对当前主轨，
/// 防止用户后续重新剪辑后仍按旧草案定位。合并片段内部按真实入点和源帧间距投影。
pub(super) fn audit_clock(
    project: &ProjectFile,
    original: &super::model::ProjectSnapshot,
    plan: &SmartPlan,
) -> Result<Option<Vec<(u64, u64)>>, EditorError> {
    if project.total_duration_ms() != plan.duration_ms { return Ok(None); }
    let mut before = project.clone();
    before.tracks = original.tracks.clone();
    let kept = join_unchanged(plan)?;
    let (expected, clock) = build_track(&before, plan, &kept)?;
    let Some(current) = project.primary_video_track() else { return Ok(None) };
    if expected.len() != current.clips.len()
        || expected.iter().zip(&current.clips).any(|(a,b)|
            a.media_id != b.media_id || a.start_ms != b.start_ms
                || a.source_in_ms != b.source_in_ms || a.duration_ms != b.duration_ms
                || (a.speed - b.speed).abs() > 1e-6)
    {
        return Ok(None);
    }
    Ok(Some(plan.decisions.iter().map(|d| (clock.at(d.start_ms),clock.at(d.end_ms))).collect()))
}

/// 让避让检测和真实写入共用变速曲线、删除区间及轨道空隙的映射。
pub(super) fn plan_intros_and_scenes(
    p: &ProjectFile,
    plan: &SmartPlan,
    strategy: &super::speed_policy::SpeedStrategy,
    sightings: Vec<super::intro_faces::Sighting>,
    tools: &super::ffmpeg::FfmpegTools,
) -> Result<
    (
        Vec<super::cast_intro::Intro>,
        Vec<super::cast_intro::SceneCard>,
        Vec<String>,
    ),
    EditorError,
> {
    let kept = join_unchanged(plan)?;
    let (track, clock) = build_track(p, plan, &kept)?;
    let (intros, notes) = super::cast_intro::plan(
        p,
        plan,
        strategy,
        &track,
        |t| clock.at(t),
        sightings,
        tools,
    );
    let scene_cards = super::cast_intro::plan_scene_cards(
        p,
        plan,
        strategy,
        &track,
        |t| clock.at(t),
        &intros,
        tools,
    );
    Ok((intros, scene_cards, notes))
}

pub fn apply(project: &mut ProjectFile, plan: &SmartPlan) -> Result<Vec<String>, EditorError> {
    if project.total_duration_ms() != plan.before_ms || !(1.0..=240.0).contains(&project.fps) {
        return Err(invalid("原工程时长或帧率已变化，请重新分析"));
    }
    validate_removals(project, plan)?;
    let kept = join_unchanged(plan)?;
    let (track, clock) = build_track(project, plan, &kept)?;
    // 只有登场卡/场景卡/自动字幕时不重写原片段的属性，也不丢失分析、节拍或手工设置。
    if (!plan.intro_cards.is_empty()
        || !plan.scene_cards.is_empty()
        || !plan.auto_subtitles.is_empty())
        && plan.removals.is_empty()
        && plan.decisions.iter().all(|d| d.points.is_empty())
    {
        super::cast_intro::append(project, plan, |t| clock.at(t))?;
        super::cast_intro::append_scene_cards(project, plan, |t| clock.at(t))?;
        if project.subtitles.is_empty() && !plan.auto_subtitles.is_empty() {
            project.subtitles = plan.auto_subtitles.clone();
            project.packaging.subtitle_enabled = true;
        }
        project.last_render = None;
        project.last_jianying_export = None;
        return Ok(plan.warnings.clone());
    }
    // 先完成所有可能失败的检查和配音换算，再一次替换，失败时原工程不变。
    let old_video_clips = project
        .primary_video_track()
        .map(|t| {
            let mut c = t.clips.clone();
            c.sort_by_key(|v| v.start_ms);
            c
        })
        .unwrap_or_default();
    let mut audio = project.audio_clips.clone();
    let a2_locked = project
        .audio_tracks
        .iter()
        .any(|t| t.track_id == "a2" && t.locked);
    let mut kept_audio = Vec::with_capacity(audio.len());
    for mut clip in audio.drain(..) {
        if clip.track_id == "a2" {
            clock.dub(&mut clip, a2_locked)?;
            kept_audio.push(clip);
        } else if matches!(clip.track_id.as_str(), "a4" | "a5" | "a6") {
            let tid_locked = project
                .audio_tracks
                .iter()
                .any(|t| t.track_id == clip.track_id && t.locked);
            if tid_locked || clip.locked {
                kept_audio.push(clip);
            } else {
                let old_s = clip.start_ms;
                let new_s = clock.at(old_s);
                let new_e = clock.at(clip.end_ms());
                if new_e > new_s {
                    let mut dur = new_e - new_s;
                    if matches!(clip.track_id.as_str(), "a5" | "a6") {
                        dur = dur.min(clip.duration_ms);
                    } else if clip.track_id == "a4" && clip.source_duration_ms > 0 {
                        let max_avail = ((clip.source_duration_ms.saturating_sub(clip.source_in_ms)) as f64
                            / clip.speed.max(0.1))
                        .round() as u64;
                        if max_avail > 0 {
                            dur = dur.min(max_avail);
                        }
                    }
                    let local = |ms: u64| {
                        clock
                            .at(old_s.saturating_add(ms))
                            .saturating_sub(new_s)
                            .min(dur)
                    };
                    clip.fade_in_ms = local(clip.fade_in_ms).min(dur / 2);
                    clip.fade_out_ms =
                        dur.saturating_sub(local(clip.duration_ms.saturating_sub(clip.fade_out_ms)))
                            .min(dur.saturating_sub(clip.fade_in_ms));
                    for pt in &mut clip.gain_points {
                        pt.time_ms = local(pt.time_ms);
                    }
                    clip.gain_points.sort_by_key(|pt| pt.time_ms);
                    clip.gain_points.dedup_by(|a, b| {
                        if a.time_ms == b.time_ms {
                            b.level = a.level;
                            true
                        } else {
                            false
                        }
                    });
                    clip.start_ms = new_s;
                    clip.duration_ms = dur;
                    kept_audio.push(clip);
                }
            }
        } else {
            kept_audio.push(clip);
        }
    }
    audio = kept_audio;
    if project
        .subtitles
        .iter()
        .any(|s| clock.at(s.start_ms) >= clock.at(s.end_ms))
    {
        return Err(EditorError::speech_protected(
            "精剪会导致字幕时长归零，请核对切点",
        ));
    }
    project
        .primary_video_track_mut()
        .ok_or_else(|| invalid("主轨不存在"))?
        .clips = track;
    project.audio_clips = audio;
    if !project.time_jumps.is_empty() {
        let new_last_id = project
            .primary_video_track()
            .and_then(|t| t.clips.iter().max_by_key(|c| c.end_ms()))
            .map(|c| c.clip_id.clone());
        let new_clips_sorted = project
            .primary_video_track()
            .map(|t| {
                let mut c = t.clips.clone();
                c.sort_by_key(|v| (v.start_ms, v.end_ms()));
                c
            })
            .unwrap_or_default();
        project.time_jumps.retain_mut(|tj| {
            let Some(old_clip) = old_video_clips
                .iter()
                .find(|c| c.clip_id == tj.after_clip_id)
            else {
                return false;
            };
            let cut_new_ms = clock.at(old_clip.end_ms());
            let Some(mapped) = new_clips_sorted
                .iter()
                .rfind(|c| c.end_ms() <= cut_new_ms)
            else {
                return false;
            };
            if new_last_id.as_deref() == Some(mapped.clip_id.as_str()) {
                return false;
            }
            tj.after_clip_id = mapped.clip_id.clone();
            true
        });
    }
    if let Some(mut sp) = project.score_plan.take() {
        sp.cues.retain_mut(|cue| {
            let s = clock.at(cue.start_ms);
            let e = clock.at(cue.end_ms);
            if e <= s {
                return false;
            }
            cue.start_ms = s;
            cue.end_ms = e;
            true
        });
        if !sp.cues.is_empty() {
            sp.source_key = super::model::compute_score_source_key(project);
            project.score_plan = Some(sp);
        }
    }
    for cue in &mut project.subtitles {
        cue.start_ms = clock.at(cue.start_ms);
        cue.end_ms = clock.at(cue.end_ms);
    }
    if project.subtitles.is_empty() && !plan.auto_subtitles.is_empty() {
        let mut mapped = Vec::with_capacity(plan.auto_subtitles.len());
        for cue in &plan.auto_subtitles {
            let s = clock.at(cue.start_ms);
            let e = clock.at(cue.end_ms);
            if e > s {
                let mut c = cue.clone();
                c.start_ms = s;
                c.end_ms = e;
                mapped.push(c);
            }
        }
        if !mapped.is_empty() {
            project.subtitles = mapped;
            project.packaging.subtitle_enabled = true;
        }
    }
    project.overlays.retain_mut(|item| {
        item.start_ms = clock.at(item.start_ms);
        item.end_ms = clock.at(item.end_ms);
        item.start_ms < item.end_ms
    });
    super::cast_intro::append(project, plan, |t| clock.at(t))?;
    super::cast_intro::append_scene_cards(project, plan, |t| clock.at(t))?;
    project.markers.retain_mut(|marker| {
        if plan
            .removals
            .iter()
            .any(|r| r.start_ms <= marker.at_ms && marker.at_ms < r.end_ms)
        {
            return false;
        }
        marker.at_ms = clock.at(marker.at_ms);
        true
    });
    project.findings.clear();
    project.last_analysis = None;
    project.last_rhythm = None;
    project.last_contact_sheets.clear();
    project.last_render = None;
    project.last_jianying_export = None;
    project.last_stems_export = None;
    project.last_clips_zip_export = None;
    Ok(plan.warnings.clone())
}

#[cfg(test)]
mod tests {
    use super::super::model::{
        init_project_from_media_list, AnalysisSummary, AuditFinding, FindingKind, GainPoint,
        MediaAsset, NineGridAnchor, OverlayItem, SubtitleCue, TimelineMarker,
    };
    use super::super::smart_polish::Removal;
    use super::*;

    fn asset(id: &str) -> MediaAsset {
        MediaAsset {
            media_id: id.into(),
            path: format!("{id}.mp4"),
            duration_ms: 4000,
            width: 854,
            height: 480,
            fps: 24.0,
            has_audio: true,
            size_bytes: 4,
            sha256_prefix: "test".into(),
            preview: None,
        }
    }

    fn clip(id: &str, start: u64, end: u64) -> SmartDecision {
        SmartDecision {
            clip_id: id.into(),
            start_ms: start,
            end_ms: end,
            duration_ms: end - start,
            preset: "off".into(),
            ..Default::default()
        }
    }

    fn plan() -> (ProjectFile, SmartPlan) {
        let mut p = init_project_from_media_list(None, vec![asset("one"), asset("two")]).unwrap();
        p.tracks[0].clips[1].start_ms = 4500;
        p.tracks[0].clips[0].fade_in_ms = 400;
        p.tracks[0].clips[0].fade_out_ms = 250;
        let first = SmartDecision {
            duration_ms: 2000,
            preset: "natural".into(),
            points: vec![(0, 2.0), (4000, 2.0)],
            ..clip("clip_1", 0, 4000)
        };
        (
            p,
            SmartPlan {
                before_ms: 8500,
                duration_ms: 6500,
                decisions: vec![
                    first,
                    clip("clip_2", 4500, 5000),
                    clip("clip_2", 5000, 8500),
                ],
                warnings: vec!["核对画面".into()],
                ..Default::default()
            },
        )
    }

    fn audio(track: &str) -> AudioClip {
        AudioClip {
            clip_id: track.into(),
            track_id: track.into(),
            label: "测试".into(),
            path: "test.wav".into(),
            start_ms: 1000,
            duration_ms: 2000,
            source_in_ms: 250,
            source_duration_ms: 4000,
            speed: 1.0,
            volume: 0.8,
            muted: false,
            locked: false,
            fade_in_ms: 150,
            fade_out_ms: 300,
            gain_points: vec![GainPoint {
                time_ms: 500,
                level: 0.7,
            }],
            subtitle_cue_id: None,
            voice_name: None,
            provider: None,
            stem_origin: None,
            waveform_peaks: Vec::new(),
        }
    }

    fn marker(at_ms: u64) -> TimelineMarker {
        TimelineMarker {
            marker_id: at_ms.to_string(),
            at_ms,
            label: "转折".into(),
            color: "#abcdef".into(),
        }
    }

    fn subtitle(start_ms: u64, end_ms: u64) -> SubtitleCue {
        SubtitleCue {
            cue_id: "c".into(),
            start_ms,
            end_ms,
            text: "对白".into(),
            role: "dialogue".into(),
            speaker: None,
            typo_hint: None,
        }
    }

    #[test]
    fn align_gap_audio_caption_and_fades_without_splitting_unchanged_shots() {
        let (mut p, plan) = plan();
        p.audio_clips = vec![audio("a2"), audio("a3")];
        let bgm = serde_json::to_value(&p.audio_clips[1]).unwrap();
        p.subtitles.push(subtitle(1000, 3000));
        p.overlays.push(OverlayItem {
            overlay_id: "o".into(),
            slot_type: "label".into(),
            text: "瞬间".into(),
            start_ms: 3000,
            end_ms: 5100,
            anchor: NineGridAnchor::UpperLeft,
            design: None,
            style_preset: "plain".into(),
            fg_color: "#ffffff".into(),
            bg_color: "#000000".into(),
        });
        p.markers = vec![marker(1500), marker(4250), marker(4600)];
        let warnings = apply(&mut p, &plan).unwrap();
        assert_eq!(warnings, plan.warnings);
        assert_eq!(p.total_duration_ms(), 6500);
        let clips = &p.tracks[0].clips;
        assert_eq!(clips.len(), 2);
        assert_eq!(clips[0].speed, 2.0);
        assert_eq!((clips[0].fade_in_ms, clips[0].fade_out_ms), (200, 125));
        assert_eq!(clips[1].start_ms, 2500);
        assert_eq!(clips[1].clip_id, "clip_2");
        assert_eq!(clips[1].duration_ms, 4000);
        assert_eq!(
            (p.subtitles[0].start_ms, p.subtitles[0].end_ms),
            (500, 1500)
        );
        assert_eq!((p.overlays[0].start_ms, p.overlays[0].end_ms), (1500, 3100));
        assert_eq!(
            p.markers.iter().map(|m| m.at_ms).collect::<Vec<_>>(),
            [750, 2250, 2600]
        );
        let a = &p.audio_clips[0];
        assert_eq!(
            (a.start_ms, a.duration_ms, a.source_in_ms),
            (500, 1000, 250)
        );
        assert_eq!(a.speed, 2.0);
        assert_eq!(a.effective_source_duration_ms(), 2000);
        assert_eq!(
            (a.fade_in_ms, a.fade_out_ms, a.gain_points[0].time_ms),
            (75, 150, 250)
        );
        assert_eq!(serde_json::to_value(&p.audio_clips[1]).unwrap(), bgm);
    }

    #[test]
    fn equal_duration_curve_remaps_interior_and_uses_rendered_media() {
        let (mut p, mut plan) = plan();
        p.markers = vec![marker(2000)];
        plan.duration_ms = 8500;
        let shot = &mut plan.decisions[0];
        shot.duration_ms = 4000;
        shot.points = vec![(0, 2.), (4000, 2. / 3.)];
        shot.preset = "custom".into();
        assert!(apply(&mut p, &plan).is_err());
        plan.decisions[0].rendered_media_id = Some("speed_a".into());
        assert!(apply(&mut p, &plan).is_err());
        p.source_media.push(asset("speed_a"));
        apply(&mut p, &plan).unwrap();
        let v = &p.tracks[0].clips[0];
        assert_eq!(v.media_id, "speed_a");
        assert_eq!(v.source_in_ms, 0);
        assert_eq!(v.speed, 1.);
        assert_eq!(p.markers[0].at_ms, 1375);
    }

    fn cut() -> (ProjectFile, SmartPlan) {
        let (mut p, mut plan) = plan();
        p.findings.push(AuditFinding {
            finding_id: "waste".into(),
            kind: FindingKind::BlackFrame,
            start_ms: 1000,
            end_ms: 2000,
            in_speech: false,
            safe_to_trim: true,
            confidence: 1.0,
            message: "黑场".into(),
            suggested_action: "trim_safe".into(),
        });
        p.last_analysis = Some(AnalysisSummary {
            analyzed_at: "now".into(),
            shots: vec![],
            non_silent_spans: vec![],
            measured_lufs: None,
            measured_true_peak_dbtp: None,
            protected_ranges_count: 0,
            safe_waste_count: 1,
            ..Default::default()
        });
        plan.decisions = vec![
            clip("clip_1", 0, 1000),
            clip("clip_1", 2000, 4000),
            clip("clip_2", 4500, 8500),
        ];
        plan.removals = vec![Removal {
            start_ms: 1000,
            end_ms: 2000,
            ..Default::default()
        }];
        plan.duration_ms = 7500;
        (p, plan)
    }

    #[test]
    fn only_reviewed_removals_change_source_and_invalidate_analysis() {
        let (mut p, plan) = cut();
        p.markers = vec![marker(900), marker(1000), marker(1500), marker(2000)];
        apply(&mut p, &plan).unwrap();
        let v = &p.tracks[0].clips;
        assert_eq!(v.len(), 3);
        assert_ne!(v[0].clip_id, v[1].clip_id);
        assert_eq!(
            (v[1].start_ms, v[1].source_in_ms, v[1].duration_ms),
            (1000, 2000, 2000)
        );
        assert_eq!((v[0].fade_out_ms, v[1].fade_in_ms), (0, 0));
        assert_eq!(v[2].start_ms, 3500);
        assert_eq!(
            p.markers.iter().map(|m| m.at_ms).collect::<Vec<_>>(),
            [900, 1000]
        );
        assert!(p.findings.is_empty() && p.last_analysis.is_none());
    }

    #[test]
    fn invalid_cut_lock_or_missing_coverage_leaves_original_untouched() {
        let (mut p, mut draft) = cut();
        p.findings[0].safe_to_trim = false;
        assert!(apply(&mut p, &draft).is_err());
        p.findings[0].safe_to_trim = true;
        p.subtitles.push(subtitle(1700, 2400));
        assert_eq!(apply(&mut p, &draft).unwrap_err().code, "SPEECH_PROTECTED");
        p.subtitles.clear();
        p.tracks[0].clips[1].locked = true;
        assert_eq!(apply(&mut p, &draft).unwrap_err().code, "LOCKED_TARGET");
        p.tracks[0].clips[1].locked = false;
        draft.removals.clear();
        assert!(apply(&mut p, &draft).is_err());
        assert_eq!(p.total_duration_ms(), 8500);
        assert_eq!(p.findings.len(), 1);
        let (mut p, mut draft) = plan();
        p.audio_clips = vec![AudioClip {
            locked: true,
            ..audio("a2")
        }];
        let before = serde_json::to_value(&p).unwrap();
        assert_eq!(apply(&mut p, &draft).unwrap_err().code, "LOCKED_TARGET");
        assert_eq!(serde_json::to_value(&p).unwrap(), before);
        p.audio_clips.clear();
        draft.decisions[0].points[1].0 = 3999;
        assert!(apply(&mut p, &draft).is_err());
        draft.decisions.clear();
        assert!(apply(&mut p, &draft).is_err());
    }

    #[test]
    fn trimmed_fade_and_fractional_manual_rate_use_absolute_source_boundaries() {
        let (mut p, mut draft) = cut();
        p.tracks[0].clips[0].speed = 0.75;
        p.findings[0].start_ms = 0;
        p.findings[0].end_ms = 101;
        draft.removals[0].start_ms = 0;
        draft.removals[0].end_ms = 101;
        draft.decisions = vec![clip("clip_1", 101, 4000), clip("clip_2", 4500, 8500)];
        draft.duration_ms = 8399;
        apply(&mut p, &draft).unwrap();
        let c = &p.tracks[0].clips[0];
        assert_eq!(c.source_in_ms, 76);
        assert_eq!(c.speed, 0.75);
        assert_eq!(c.fade_in_ms, 299);
        assert_eq!(c.fade_out_ms, 250);
    }

    #[test]
    fn reviewed_cut_across_neighbors_cannot_consume_a_timeline_gap() {
        let (mut p, mut draft) = cut();
        p.findings[0].start_ms = 3500;
        p.findings[0].end_ms = 5000;
        draft.removals[0].start_ms = 3500;
        draft.removals[0].end_ms = 5000;
        draft.decisions = vec![clip("clip_1", 0, 3500), clip("clip_2", 5000, 8500)];
        draft.duration_ms = 7000;
        assert!(apply(&mut p, &draft).is_err());
        p.tracks[0].clips[1].start_ms = 4000;
        draft.before_ms = 8000;
        draft.decisions[1] = clip("clip_2", 5000, 8000);
        draft.duration_ms = 6500;
        apply(&mut p, &draft).unwrap();
        assert_eq!(p.tracks[0].clips[1].start_ms, 3500);
        assert_eq!(p.tracks[0].clips[1].source_in_ms, 1000);
    }

    #[test]
    fn aggressive_removals_apply_remap_undo_and_guard_speech() {
        use super::super::draft::{apply_draft, propose_draft, undo_last};
        use super::super::ffmpeg::compute_sha256_prefix;
        use super::super::model::EditOp;

        let dir = tempfile::tempdir().unwrap();
        let real_asset = |id: &str| {
            let path = dir.path().join(format!("{id}.mp4"));
            std::fs::write(&path, b"test").unwrap();
            let (size_bytes, sha256_prefix) = compute_sha256_prefix(&path).unwrap();
            MediaAsset {
                path: path.to_string_lossy().into_owned(),
                size_bytes,
                sha256_prefix,
                ..asset(id)
            }
        };
        let mut p =
            init_project_from_media_list(None, vec![real_asset("one"), real_asset("two")]).unwrap();
        // 不添加 findings，验证保守拒绝而激进放行
        p.subtitles.push(subtitle(5200, 6000));
        p.audio_clips.push(AudioClip {
            start_ms: 5200,
            duration_ms: 800,
            ..audio("a2")
        });
        let agg_plan = SmartPlan {
            trim_aggressiveness: "aggressive".into(),
            before_ms: 8000,
            duration_ms: 3200,
            removals: vec![
                Removal {
                    start_ms: 0,
                    end_ms: 4000,
                    reason: "激进删镜".into(),
                },
                Removal {
                    start_ms: 4000,
                    end_ms: 4800,
                    reason: "镜首深裁".into(),
                },
            ],
            decisions: vec![clip("clip_2", 4800, 8000)],
            ..Default::default()
        };

        // 保守模式无 findings 必须被拒绝
        let mut cons_plan = agg_plan.clone();
        cons_plan.trim_aggressiveness = "conservative".into();
        assert!(apply(&mut p.clone(), &cons_plan).is_err());

        // 激进模式重叠 subtitles / auto_subtitles / a2 均报 SPEECH_PROTECTED
        let mut bad_sub = agg_plan.clone();
        bad_sub.removals[1].end_ms = 5300;
        bad_sub.decisions[0].start_ms = 5300;
        bad_sub.decisions[0].duration_ms = 2700;
        bad_sub.duration_ms = 2700;
        assert_eq!(apply(&mut p.clone(), &bad_sub).unwrap_err().code, "SPEECH_PROTECTED");

        let mut p_auto = p.clone();
        p_auto.subtitles.clear();
        p_auto.audio_clips.clear();
        let mut bad_auto = bad_sub.clone();
        bad_auto.auto_subtitles = vec![subtitle(5200, 6000)];
        assert_eq!(apply(&mut p_auto, &bad_auto).unwrap_err().code, "SPEECH_PROTECTED");

        let mut p_a2 = p.clone();
        p_a2.subtitles.clear();
        assert_eq!(apply(&mut p_a2, &bad_sub).unwrap_err().code, "SPEECH_PROTECTED");

        // 正常激进应用 + 重映射 + 撤销还原
        let before_json = serde_json::to_value(&p.tracks).unwrap();
        let base = p.revision;
        let draft = propose_draft(
            &mut p,
            base,
            "smart_polish",
            "codex",
            "激进精剪",
            vec![EditOp::SmartPolish { plan: agg_plan }],
        )
        .unwrap();
        apply_draft(&mut p, &draft.draft_id, Some(base)).unwrap();
        assert_eq!(p.total_duration_ms(), 3200);
        assert_eq!(p.tracks[0].clips.len(), 1);
        assert_eq!(p.tracks[0].clips[0].clip_id, "clip_2");
        assert_eq!(p.tracks[0].clips[0].source_in_ms, 800);
        assert_eq!((p.subtitles[0].start_ms, p.subtitles[0].end_ms), (400, 1200));
        assert_eq!((p.audio_clips[0].start_ms, p.audio_clips[0].duration_ms), (400, 800));
        undo_last(&mut p).unwrap();
        assert_eq!(p.total_duration_ms(), 8000);
        assert_eq!(serde_json::to_value(&p.tracks).unwrap(), before_json);
    }

    #[test]
    fn speed_apply_remaps_extra_audio_time_jumps_and_score_plan() {
        let mut p = init_project_from_media_list(
            None,
            vec![asset("a1"), asset("a2"), asset("a3")],
        )
        .unwrap();
        // Normalize three 4s clips -> 0..4000, 4000..8000, 8000..12000
        let c1_id = p.tracks[0].clips[0].clip_id.clone();
        let c2_id = p.tracks[0].clips[1].clip_id.clone();
        let c3_id = p.tracks[0].clips[2].clip_id.clone();
        p.tracks[0].clips[0].start_ms = 0;
        p.tracks[0].clips[0].duration_ms = 4000;
        p.tracks[0].clips[1].start_ms = 4000;
        p.tracks[0].clips[1].duration_ms = 4000;
        p.tracks[0].clips[2].start_ms = 8000;
        p.tracks[0].clips[2].duration_ms = 4000;
        p.audio_tracks.push(super::super::model::AudioTrackMeta {
            track_id: "a4".into(),
            name: "环境底声".into(),
            role: "ambient".into(),
            muted: false,
            solo: false,
            locked: false,
            volume: 1.0,
        });
        p.audio_tracks.push(super::super::model::AudioTrackMeta {
            track_id: "a5".into(),
            name: "动作拟音".into(),
            role: "sfx".into(),
            muted: false,
            solo: false,
            locked: false,
            volume: 1.0,
        });
        p.audio_tracks.push(super::super::model::AudioTrackMeta {
            track_id: "a6".into(),
            name: "剧情提示音".into(),
            role: "sfx".into(),
            muted: false,
            solo: false,
            locked: true,
            volume: 1.0,
        });
        let mk_audio = |id: &str, tid: &str, start_ms: u64, dur_ms: u64, src_dur_ms: u64| AudioClip {
            clip_id: id.into(),
            track_id: tid.into(),
            label: id.into(),
            path: format!("{id}.wav"),
            start_ms,
            duration_ms: dur_ms,
            source_in_ms: 0,
            source_duration_ms: src_dur_ms,
            speed: 1.0,
            volume: 1.0,
            muted: false,
            locked: false,
            fade_in_ms: 100,
            fade_out_ms: 100,
            gain_points: vec![GainPoint { time_ms: dur_ms / 2, level: 0.8 }],
            subtitle_cue_id: None,
            voice_name: None,
            provider: None,
            stem_origin: Some("library".into()),
            waveform_peaks: Vec::new(),
        };
        p.audio_clips = vec![
            // a4 spans into slowed c1 (0..4000 -> 0..8000), capped by source_duration_ms=4500
            mk_audio("amb1", "a4", 500, 1000, 4500),
            // a5 inside slowed c1 (500ms at 0.5x -> must stay <= 500ms, never stretch to 1000ms)
            mk_audio("sfx_pt", "a5", 1000, 500, 500),
            // a5 inside deleted middle clip c2 -> dropped
            mk_audio("sfx_del", "a5", 5000, 400, 400),
            // a6 locked track -> preserved unchanged
            mk_audio("cue_lock", "a6", 8200, 400, 400),
        ];
        p.time_jumps = vec![
            super::super::model::TimeJumpInsert {
                insert_id: "tj_split".into(),
                after_clip_id: c1_id.clone(),
                mode: "short_black_card".into(),
                black_duration_ms: 500,
                card_duration_ms: 0,
                time_text: "split".into(),
                location_text: String::new(),
                dedupe_scene_card: true,
            },
            super::super::model::TimeJumpInsert {
                insert_id: "tj_del".into(),
                after_clip_id: c2_id.clone(),
                mode: "short_black_card".into(),
                black_duration_ms: 500,
                card_duration_ms: 0,
                time_text: "del".into(),
                location_text: String::new(),
                dedupe_scene_card: true,
            },
        ];
        p.score_plan = Some(super::super::model::ScorePlan {
            cues: vec![
                super::super::model::ScoreCue {
                    start_ms: 0,
                    end_ms: 4000,
                    title: "c1".into(),
                    action: "add".into(),
                    reason: String::new(),
                    music_prompt: String::new(),
                    gain: 0.3,
                    fade_in_ms: 500,
                    return_ms: 500,
                    locked: false,
                    bed_id: None,
                    bed_in_ms: 0,
                    music_id: None,
                    music_in_ms: 0,
                    auto_mix: false,
                    local_bed_path: None,
                    local_music_path: None,
                    local_source: None,
                },
                super::super::model::ScoreCue {
                    start_ms: 4200,
                    end_ms: 7800,
                    title: "c2_drop".into(),
                    action: "add".into(),
                    reason: String::new(),
                    music_prompt: String::new(),
                    gain: 0.3,
                    fade_in_ms: 500,
                    return_ms: 500,
                    locked: false,
                    bed_id: None,
                    bed_in_ms: 0,
                    music_id: None,
                    music_in_ms: 0,
                    auto_mix: false,
                    local_bed_path: None,
                    local_music_path: None,
                    local_source: None,
                },
            ],
            source_key: "stale".into(),
            materialized: Some(false),
            created_track_ids: None,
        });

        let slow_plan = SmartPlan {
            trim_aggressiveness: "aggressive".into(),
            before_ms: 12000,
            duration_ms: 10000, // c1 split 0..2000 (0.5x->4000) + 2000..4000 (1x->2000) = 6000; c2 removed; c3 4000
            removals: vec![Removal {
                start_ms: 4000,
                end_ms: 8000,
                reason: "删中段".into(),
            }],
            decisions: vec![
                SmartDecision {
                    clip_id: c1_id.clone(),
                    start_ms: 0,
                    end_ms: 2000,
                    duration_ms: 4000,
                    points: vec![(0, 0.5), (2000, 0.5)],
                    reason: "慢放前段".into(),
                    ..Default::default()
                },
                clip(&c1_id, 2000, 4000),
                clip(&c3_id, 8000, 12000),
            ],
            ..Default::default()
        };
        apply(&mut p, &slow_plan).unwrap();

        // c1 was split into two subclips; tj_split and tj_del both map to the last surviving subclip of c1 (not c3!).
        assert_eq!(p.tracks[0].clips.len(), 3);
        let c1_last_id = p.tracks[0].clips[1].clip_id.clone();
        assert_ne!(c1_last_id, c1_id);
        assert_eq!(p.time_jumps.len(), 2);
        assert!(p.time_jumps.iter().all(|tj| tj.after_clip_id == c1_last_id));

        // a4 mapped and capped; a5 point SFX not stretched past 500ms; deleted a5 dropped; locked a6 preserved.
        let amb = p.audio_clips.iter().find(|c| c.clip_id == "amb1").unwrap();
        assert_eq!(amb.start_ms, 1000);
        assert!(amb.duration_ms <= 2000);
        let sfx = p.audio_clips.iter().find(|c| c.clip_id == "sfx_pt").unwrap();
        assert_eq!(sfx.start_ms, 2000);
        assert_eq!(sfx.duration_ms, 500);
        assert!(p.audio_clips.iter().all(|c| c.clip_id != "sfx_del"));
        let lock = p.audio_clips.iter().find(|c| c.clip_id == "cue_lock").unwrap();
        assert_eq!((lock.start_ms, lock.duration_ms), (8200, 400));

        // score_plan dropped collapsed c2 cue, remapped c1 cue to 0..6000, and updated source_key.
        let sp = p.score_plan.as_ref().unwrap();
        assert_eq!(sp.cues.len(), 1);
        assert_eq!((sp.cues[0].start_ms, sp.cues[0].end_ms), (0, 6000));
        assert_eq!(sp.source_key, super::super::model::compute_score_source_key(&p));
    }

    #[test]
    fn flashback_split_dedupes_interior_fadewhite_and_adds_exit_fadewhite() {
        use super::super::model::FlashbackSpan;

        // 1. Full flashback clip with head fadewhite split into 2 pieces -> only first piece keeps fadewhite
        let mut p1 = init_project_from_media_list(None, vec![asset("fb_full")]).unwrap();
        p1.tracks[0].clips[0].duration_ms = 4000;
        p1.tracks[0].clips[0].transition = Some("fadewhite".into());
        p1.tracks[0].clips[0].transition_duration_ms = Some(300);
        p1.tracks[0].clips[0].visual_effect = Some("flashback".into());
        let plan1 = SmartPlan {
            before_ms: 4000,
            duration_ms: 4000,
            decisions: vec![
                clip("clip_1", 0, 2000),
                clip("clip_1", 2000, 4000),
            ],
            ..Default::default()
        };
        let (res1, _) = build_track(&p1, &plan1, &plan1.decisions).unwrap();
        assert_eq!(res1.len(), 2);
        assert_eq!(res1[0].transition.as_deref(), Some("fadewhite"));
        assert_eq!(res1[1].transition, None);

        // 2. Mixed clip [0..2000 flashback, 2000..4000 present] split at 2000 -> exit fadewhite 200ms on present piece
        let mut p2 = init_project_from_media_list(None, vec![asset("fb_mix")]).unwrap();
        p2.tracks[0].clips[0].duration_ms = 4000;
        p2.tracks[0].clips[0].visual_effect = Some("flashback".into());
        p2.tracks[0].clips[0].flashback_spans = Some(vec![FlashbackSpan {
            start_ms: 0,
            end_ms: 2000,
            flash_in_ms: 300,
            flash_out_ms: 0,
        }]);
        let plan2 = SmartPlan {
            before_ms: 4000,
            duration_ms: 4000,
            decisions: vec![
                clip("clip_1", 0, 2000),
                clip("clip_1", 2000, 4000),
            ],
            ..Default::default()
        };
        let (res2, _) = build_track(&p2, &plan2, &plan2.decisions).unwrap();
        assert_eq!(res2.len(), 2);
        assert_eq!(res2[0].visual_effect.as_deref(), Some("flashback"));
        assert_eq!(res2[1].visual_effect, None);
        assert_eq!(res2[1].transition.as_deref(), Some("fadewhite"));
        assert_eq!(res2[1].transition_duration_ms, Some(200));
    }
}
