use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use super::draft::merge_intervals;
use super::ffmpeg::{make_command, parse_loudnorm_stats, parse_silence_and_loudnorm, probe_media, FfmpegTools, LoudnormStats};

/// 构建与在线端对齐的两遍线性 loudnorm 滤镜（TP=-2.8 dBTP）；无有效测值时返回 acopy 避免抬高静音底噪。
pub fn build_two_pass_loudnorm_filter(target_lufs: f64, stats: Option<LoudnormStats>) -> String {
    let target = target_lufs.clamp(-24.0, -10.0);
    match stats {
        Some(s) if s.input_i > -60.0
            && s.input_tp.is_finite()
            && s.input_lra.is_finite()
            && s.input_thresh.is_finite()
            && s.target_offset.is_finite() =>
        {
            format!(
                "loudnorm=I={target:.1}:TP=-2.8:LRA=11:measured_I={:.2}:measured_TP={:.2}:measured_LRA={:.2}:measured_thresh={:.2}:offset={:.2}:linear=true:print_format=none",
                s.input_i, s.input_tp, s.input_lra, s.input_thresh, s.target_offset
            )
        }
        _ => "acopy".to_string(),
    }
}
use super::{artwork, styles::{Frame, Motion, pages}};
use super::model::{
    AudioClip, EditorError, GainPoint, ProjectFile,
    RenderReport, TrackClip,
};

pub(crate) fn format_atempo_chain(speed: f64) -> String {
    let mut s = speed.clamp(0.25, 4.0);
    if (s - 1.0).abs() <= 0.001 {
        return String::new();
    }
    let mut parts = Vec::new();
    while s > 2.0 {
        parts.push(",atempo=2.0000".to_string());
        s /= 2.0;
    }
    while s < 0.5 {
        parts.push(",atempo=0.5000".to_string());
        s /= 0.5;
    }
    parts.push(format!(",atempo={s:.4}"));
    parts.concat()
}

pub(crate) fn canonical_path_key(path: &Path) -> String {
    fs::canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .display()
        .to_string()
}

pub fn build_encoder_args(encoder: &str) -> Vec<&'static str> {
    build_encoder_args_for_resolution(encoder, 1920, 1080)
}

pub fn build_encoder_args_for_resolution(
    encoder: &str,
    width: u32,
    height: u32,
) -> Vec<&'static str> {
    let pixels = (width as u64).saturating_mul(height as u64);
    if pixels <= 500_000 {
        match encoder {
            "h264_videotoolbox" => {
                vec!["-c:v", "h264_videotoolbox", "-b:v", "1800k", "-maxrate", "2400k", "-bufsize", "4800k", "-pix_fmt", "yuv420p"]
            }
            "h264_nvenc" => {
                vec!["-c:v", "h264_nvenc", "-preset", "p4", "-cq", "23", "-maxrate", "2400k", "-bufsize", "4800k", "-pix_fmt", "yuv420p"]
            }
            "h264_qsv" => {
                vec!["-c:v", "h264_qsv", "-b:v", "1800k", "-maxrate", "2400k", "-bufsize", "4800k", "-pix_fmt", "yuv420p"]
            }
            "h264_amf" => {
                vec!["-c:v", "h264_amf", "-b:v", "1800k", "-maxrate", "2400k", "-bufsize", "4800k", "-pix_fmt", "yuv420p"]
            }
            _ => {
                vec!["-c:v", "libx264", "-preset", "veryfast", "-crf", "22", "-maxrate", "2400k", "-bufsize", "4800k", "-pix_fmt", "yuv420p"]
            }
        }
    } else if pixels <= 1_000_000 {
        match encoder {
            "h264_videotoolbox" => {
                vec!["-c:v", "h264_videotoolbox", "-b:v", "3500k", "-maxrate", "4800k", "-bufsize", "9600k", "-pix_fmt", "yuv420p"]
            }
            "h264_nvenc" => {
                vec!["-c:v", "h264_nvenc", "-preset", "p4", "-cq", "21", "-maxrate", "4800k", "-bufsize", "9600k", "-pix_fmt", "yuv420p"]
            }
            "h264_qsv" => {
                vec!["-c:v", "h264_qsv", "-b:v", "3500k", "-maxrate", "4800k", "-bufsize", "9600k", "-pix_fmt", "yuv420p"]
            }
            "h264_amf" => {
                vec!["-c:v", "h264_amf", "-b:v", "3500k", "-maxrate", "4800k", "-bufsize", "9600k", "-pix_fmt", "yuv420p"]
            }
            _ => {
                vec!["-c:v", "libx264", "-preset", "veryfast", "-crf", "20", "-maxrate", "4800k", "-bufsize", "9600k", "-pix_fmt", "yuv420p"]
            }
        }
    } else {
        match encoder {
            "h264_videotoolbox" => {
                vec!["-c:v", "h264_videotoolbox", "-b:v", "6000k", "-maxrate", "8500k", "-bufsize", "17000k", "-pix_fmt", "yuv420p"]
            }
            "h264_nvenc" => {
                vec!["-c:v", "h264_nvenc", "-preset", "p4", "-cq", "20", "-maxrate", "8500k", "-bufsize", "17000k", "-pix_fmt", "yuv420p"]
            }
            "h264_qsv" => {
                vec!["-c:v", "h264_qsv", "-b:v", "6000k", "-maxrate", "8500k", "-bufsize", "17000k", "-pix_fmt", "yuv420p"]
            }
            "h264_amf" => {
                vec!["-c:v", "h264_amf", "-b:v", "6000k", "-maxrate", "8500k", "-bufsize", "17000k", "-pix_fmt", "yuv420p"]
            }
            _ => {
                vec!["-c:v", "libx264", "-preset", "veryfast", "-crf", "19", "-maxrate", "8500k", "-bufsize", "17000k", "-pix_fmt", "yuv420p"]
            }
        }
    }
}

/// Build an FFmpeg `aeval` filter string combining piecewise-linear gain keyframes
/// with smooth linear fade-in and fade-out ramps in clip-relative seconds (`t`).
pub fn build_audio_automation_filter(clip: &AudioClip, rendered_dur_s: f64) -> String {
    if rendered_dur_s <= 0.01
        || (clip.fade_in_ms == 0 && clip.fade_out_ms == 0 && clip.gain_points.is_empty())
    {
        return String::new();
    }

    let mut pts: Vec<GainPoint> = clip
        .gain_points
        .iter()
        .filter(|p| p.level.is_finite())
        .map(|p| GainPoint {
            time_ms: p.time_ms,
            level: p.level.clamp(0.0, 2.0),
        })
        .collect();
    pts.sort_by_key(|p| p.time_ms);
    let mut dedup: Vec<GainPoint> = Vec::with_capacity(pts.len());
    for pt in pts {
        if let Some(last) = dedup.last_mut() {
            if last.time_ms == pt.time_ms {
                last.level = pt.level;
                continue;
            }
        }
        dedup.push(pt);
    }

    let mut factors: Vec<String> = Vec::new();
    if !dedup.is_empty() {
        let mut kf_expr = format!("{:.4}", dedup[0].level);
        let mut has_slope = false;
        for pair in dedup.windows(2) {
            let a = &pair[0];
            let b = &pair[1];
            if b.time_ms > a.time_ms {
                let dl = b.level - a.level;
                if dl.abs() >= 1e-4 {
                    let a_s = a.time_ms as f64 / 1000.0;
                    let span_s = (b.time_ms - a.time_ms) as f64 / 1000.0;
                    kf_expr.push_str(&format!("+({dl:.4})*clip((t-{a_s:.4})/{span_s:.4},0,1)"));
                    has_slope = true;
                }
            }
        }
        if has_slope || (dedup[0].level - 1.0).abs() >= 1e-4 {
            factors.push(format!("({kf_expr})"));
        }
    }

    let fade_in_s = (clip.fade_in_ms as f64 / 1000.0).min(rendered_dur_s);
    let fade_out_s = (clip.fade_out_ms as f64 / 1000.0).min((rendered_dur_s - fade_in_s).max(0.0));
    if fade_in_s > 0.005 {
        factors.push(format!("clip(t/{fade_in_s:.4},0,1)"));
    }
    if fade_out_s > 0.005 {
        factors.push(format!(
            "clip(({rendered_dur_s:.4}-t)/{fade_out_s:.4},0,1)"
        ));
    }

    if factors.is_empty() {
        return String::new();
    }
    let expr = factors.join("*");
    format!(",aeval=exprs='val(0)*({expr})|val(1)*({expr})':c=stereo")
}

/// Build an FFmpeg `[acat]volume=...:eval=frame[aorig]` filter that smoothly ducks
/// original audio around `dub_spans` with 160ms attack / 280ms release ramps and
/// coalesces adjacent dialogue gaps (`<= 440ms`) to prevent gain pumping.
pub fn build_smooth_duck_filter(dub_spans: &[(u64, u64)], orig_vol: f64, duck_gain: f64) -> String {
    const ATTACK_MS: u64 = 160;
    const RELEASE_MS: u64 = 280;

    let clean_orig = orig_vol.clamp(0.0, 3.0);
    let clean_duck_gain = duck_gain.clamp(0.0, 1.0);
    if dub_spans.is_empty() || (clean_duck_gain - 1.0).abs() < 1e-3 || clean_orig <= 1e-4 {
        return format!("[acat]volume={clean_orig:.3}[aorig]");
    }

    let mut sorted = merge_intervals(dub_spans.iter().copied().filter(|(s, e)| e > s).collect());
    if sorted.is_empty() {
        return format!("[acat]volume={clean_orig:.3}[aorig]");
    }
    let mut coalesced: Vec<(u64, u64)> = Vec::with_capacity(sorted.len());
    let mut cur = sorted.remove(0);
    for (s, e) in sorted {
        if s <= cur.1.saturating_add(ATTACK_MS + RELEASE_MS) {
            cur.1 = cur.1.max(e);
        } else {
            coalesced.push(cur);
            cur = (s, e);
        }
    }
    coalesced.push(cur);

    let mut masks: Vec<String> = Vec::with_capacity(coalesced.len());
    for (s_ms, e_ms) in coalesced {
        let t0 = s_ms.saturating_sub(ATTACK_MS) as f64 / 1000.0;
        let t1 = s_ms as f64 / 1000.0;
        let t2 = e_ms as f64 / 1000.0;
        let t3 = e_ms.saturating_add(RELEASE_MS) as f64 / 1000.0;
        let rel_span = (t3 - t2).max(0.001);
        let ramp_out = format!("clip(({t3:.3}-t)/{rel_span:.3},0,1)");
        if t1 > t0 + 0.001 {
            let atk_span = t1 - t0;
            masks.push(format!(
                "min(clip((t-{t0:.3})/{atk_span:.3},0,1),{ramp_out})"
            ));
        } else {
            masks.push(ramp_out);
        }
    }

    let sum = masks.join("+");
    let ducked = (clean_orig * clean_duck_gain).clamp(0.0, 3.0);
    let delta = ducked - clean_orig;
    format!("[acat]volume='{clean_orig:.4}+({delta:.4})*min(1,{sum})':eval=frame[aorig]")
}

/// 剪映恒速从入点向下取源帧。片前空隙只计入 tpad，不能摊进变速时长。
fn clip_transform_filter(clip: &TrackClip) -> String {
    let mut parts: Vec<&str> = Vec::new();
    // 与 CSS `transform: rotate(Rdeg) scaleX(-1)` 语义一致：局部坐标先水平镜像再顺时针旋转。
    if clip.flip_horizontal {
        parts.push("hflip");
    }
    match clip.rotation % 360 {
        90 => parts.push("transpose=1"),
        180 => {
            parts.push("hflip");
            parts.push("vflip");
        }
        270 => parts.push("transpose=2"),
        _ => {}
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!(",{}", parts.join(","))
    }
}

fn picture_sampling(clip: &TrackClip, source_fps: f64, fps: f64, target_frames: u64) -> String {
    let speed = clip.speed.clamp(0.25, 4.0);
    if (speed - 1.).abs() <= 0.001 {
        return format!("setpts=PTS-STARTPTS,fps={fps:.3}");
    }

    // 仅将同帧率、入出点均能还原到帧格的剪段换算为整数帧比。
    // 使用 PTS 而非 N，变帧率素材中的长帧仍占据原本的时间间隔。
    let boundary = |ms: u64| {
        let frame = (ms as f64 * source_fps / 1000.).round();
        ((frame * 1000. / source_fps - ms as f64).abs() <= 0.5).then_some(frame as u64)
    };
    let end_ms = clip.source_in_ms.saturating_add(clip.source_used_ms());
    let source_frames = boundary(clip.source_in_ms)
        .zip(boundary(end_ms))
        .map(|(first, end)| end.saturating_sub(first));
    if let Some(source) = source_frames.filter(|&n| {
        n > 0 && target_frames > 0 && (source_fps - fps).abs() < 0.0005
    }) {
        // 每帧的时基细分为源帧数的整数倍，避免 setpts 先截断到整帧。
        // 向上量化源帧到达时刻，使输出帧 j 对应 floor(j * source / target)。
        let ticks = source * 1000_u64.div_ceil(source);
        return format!(
            "setpts=PTS-STARTPTS,settb=expr=1/({fps:.3}*{ticks}),setpts=PTS*{target_frames}/{source},fps={fps:.3}:round=up"
        );
    }
    format!("setpts=(PTS-STARTPTS)/{speed:.4},fps={fps:.3}")
}

pub(super) fn build_time_jump_overlay(
    tj: &super::model::TimeJumpInsert,
    card_start: u64,
    card_end: u64,
) -> Option<super::model::OverlayItem> {
    if card_end <= card_start + 100 || (tj.time_text.is_empty() && tj.location_text.is_empty()) {
        return None;
    }
    if tj.mode == "cinematic_title_card" {
        let mut design = super::styles::Design::default();
        design.theme_overrides.orientation = Some("vertical".into());
        let has_loc = !tj.location_text.is_empty();
        if has_loc && !tj.time_text.is_empty() {
            design.fields.insert("time_label".into(), tj.time_text.clone());
        }
        return Some(super::model::OverlayItem {
            overlay_id: format!("tj_{}", tj.insert_id),
            slot_type: "plot_caption".to_string(),
            text: if has_loc {
                tj.location_text.clone()
            } else {
                tj.time_text.clone()
            },
            start_ms: card_start,
            end_ms: card_end,
            anchor: if has_loc {
                super::model::NineGridAnchor::MiddleLeft
            } else {
                super::model::NineGridAnchor::Center
            },
            style_preset: "ink".to_string(),
            design: Some(design),
            fg_color: "#FFFFFF".to_string(),
            bg_color: "transparent".to_string(),
        });
    }
    let text = match (tj.time_text.is_empty(), tj.location_text.is_empty()) {
        (false, false) => format!("{} · {}", tj.time_text, tj.location_text),
        (false, true) => tj.time_text.clone(),
        (true, false) => tj.location_text.clone(),
        (true, true) => return None,
    };
    Some(super::model::OverlayItem {
        overlay_id: format!("tj_{}", tj.insert_id),
        slot_type: "plot_caption".to_string(),
        text,
        start_ms: card_start,
        end_ms: card_end,
        anchor: super::model::NineGridAnchor::LowerLeft,
        style_preset: "ink".to_string(),
        design: None,
        fg_color: "#FFFFFF".to_string(),
        bg_color: "transparent".to_string(),
    })
}

/// Export the active timeline locally with hardware acceleration, 2x overlays,
/// `-16 LUFS` loudness normalization, and post-render decode verification.
pub fn render_project_mp4(
    tools: &FfmpegTools,
    project: &mut ProjectFile,
    output_path: &Path,
    work_dir: &Path,
    override_target_lufs: Option<f64>,
) -> Result<RenderReport, EditorError> {
    super::render_store::export(tools,project,output_path,work_dir,override_target_lufs)
}

pub(super) fn compose(
    tools: &FfmpegTools, project: &ProjectFile, output_path: &Path, basis: &Path,
    work_dir: &Path, target_lufs: f64,
) -> Result<RenderReport, EditorError> {
    compose_with_options(tools, project, output_path, basis, work_dir, target_lufs, true)
}

pub(super) fn compose_with_options(
    tools: &FfmpegTools, project: &ProjectFile, output_path: &Path, basis: &Path,
    work_dir: &Path, target_lufs: f64, include_text_layers: bool,
) -> Result<RenderReport, EditorError> {
    compose_with_policy(
        tools,
        project,
        output_path,
        basis,
        work_dir,
        target_lufs,
        include_text_layers,
        super::entitlement::resolve_export_security_policy(),
    )
}

#[allow(clippy::too_many_arguments)]
fn compose_with_policy(
    tools: &FfmpegTools, project: &ProjectFile, output_path: &Path, basis: &Path,
    work_dir: &Path, target_lufs: f64, include_text_layers: bool,
    export_policy: super::entitlement::ExportSecurityPolicy,
) -> Result<RenderReport, EditorError> {
    let video_track = project
        .primary_video_track()
        .ok_or_else(|| EditorError::invalid_input("当前工程没有主视频轨"))?
        .clone();
    if video_track.clips.is_empty() {
        return Err(EditorError::invalid_input("当前视频轨道为空，无法导出成片"));
    }

    let mut ordered_clips: Vec<TrackClip> = video_track.clips.clone();
    ordered_clips.sort_by_key(|c| c.start_ms);

    let clean_out = dunce::simplified(output_path).to_path_buf();
    if let Some(parent) = clean_out.parent() {
        fs::create_dir_all(parent)
            .map_err(|err| EditorError::io_error(format!("创建导出目录失败: {err}")))?;
    }
    let overlay_dir = work_dir.join("render_overlays");
    fs::create_dir_all(&overlay_dir)
        .map_err(|err| EditorError::io_error(format!("创建渲染临时目录失败: {err}")))?;

    // Map unique source media files to FFmpeg input indices.
    let mut input_paths: Vec<PathBuf> = Vec::new();
    let mut media_to_input: HashMap<String, usize> = HashMap::new();
    let mut any_audio = false;

    for clip in &ordered_clips {
        let asset = project
            .find_media(&clip.media_id)
            .ok_or_else(|| EditorError::not_found(format!("缺少源媒体 {}", clip.media_id)))?;
        let path = Path::new(&asset.path);
        if !path.is_file() {
            return Err(EditorError::not_found(format!("源视频文件不存在: {}", asset.path)));
        }
        if asset.has_audio {
            any_audio = true;
        }
        if !media_to_input.contains_key(&clip.media_id) {
            let idx = input_paths.len();
            input_paths.push(dunce::simplified(path).to_path_buf());
            media_to_input.insert(clip.media_id.clone(), idx);
        }
    }

    let mix = project.audio_mix.clone();
    let (a1_muted, a1_vol, _) = super::model::effective_audio_track_state(project, "a1");
    let (a2_muted, a2_vol, _) = super::model::effective_audio_track_state(project, "a2");
    let (a3_muted, a3_vol, _) = super::model::effective_audio_track_state(project, "a3");
    let has_original_audio = any_audio && !a1_muted && a1_vol > 0.001;
    let mut dub_clips: Vec<AudioClip> = if a2_muted || a2_vol <= 0.001 {
        Vec::new()
    } else {
        project
            .audio_clips
            .iter()
            .filter(|c| !c.muted && c.duration_ms > 0 && c.track_id == "a2")
            .cloned()
            .collect()
    };
    dub_clips.sort_by_key(|c| (c.start_ms, c.clip_id.clone()));

    let mut bgm_clips: Vec<AudioClip> = if a3_muted || a3_vol <= 0.001 {
        Vec::new()
    } else {
        project
            .audio_clips
            .iter()
            .filter(|c| !c.muted && c.duration_ms > 0 && c.track_id == "a3")
            .cloned()
            .collect()
    };
    if mix.bgm_seamless_non_overlap == Some(true) {
        super::automix::enforce_bgm_seamless_non_overlap(&mut bgm_clips, &mix);
    }
    bgm_clips.sort_by_key(|c| (c.start_ms, c.clip_id.clone()));

    let (a4_muted, a4_vol, _) = super::model::effective_audio_track_state(project, "a4");
    let (a5_muted, a5_vol, _) = super::model::effective_audio_track_state(project, "a5");
    let (a6_muted, a6_vol, _) = super::model::effective_audio_track_state(project, "a6");
    let collect_extra = |tid: &str, muted: bool, vol: f64| -> Vec<AudioClip> {
        if muted || vol <= 0.001 {
            return Vec::new();
        }
        let mut list: Vec<AudioClip> = project
            .audio_clips
            .iter()
            .filter(|c| !c.muted && c.duration_ms > 0 && c.track_id == tid)
            .cloned()
            .collect();
        list.sort_by_key(|c| (c.start_ms, c.clip_id.clone()));
        list
    };
    let mut ambient_clips = collect_extra("a4", a4_muted, a4_vol);
    let mut sfx_action_clips = collect_extra("a5", a5_muted, a5_vol);
    let mut sfx_cue_clips = collect_extra("a6", a6_muted, a6_vol);

    let ending_sfx_path: Option<PathBuf> = project
        .ending_preset
        .as_ref()
        .filter(|e| e.enabled)
        .and_then(|e| e.ending_sfx_path.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_file());

    let mut audio_to_input: HashMap<String, usize> = HashMap::new();
    for ac in dub_clips
        .iter()
        .chain(bgm_clips.iter())
        .chain(ambient_clips.iter())
        .chain(sfx_action_clips.iter())
        .chain(sfx_cue_clips.iter())
    {
        let p = Path::new(&ac.path);
        if !p.is_file() {
            return Err(EditorError::not_found(format!("音频素材不存在: {}", ac.path)));
        }
        let key = canonical_path_key(p);
        if !audio_to_input.contains_key(&key) {
            let idx = input_paths.len();
            input_paths.push(dunce::simplified(p).to_path_buf());
            audio_to_input.insert(key, idx);
        }
    }
    if let Some(ref sfx_p) = ending_sfx_path {
        let key = canonical_path_key(sfx_p);
        if !audio_to_input.contains_key(&key) {
            let idx = input_paths.len();
            input_paths.push(dunce::simplified(sfx_p).to_path_buf());
            audio_to_input.insert(key, idx);
        }
    }

    let w = (project.width / 2) * 2;
    let h = (project.height / 2) * 2;
    let fps = if project.fps > 1.0 { project.fps } else { 30.0 };

    // P1-A: 去重跳时黑场插入计划（按主轨索引映射至精确整数帧数），并计算后续时间偏移。
    let resolved_jumps = project.resolved_time_jumps();
    let mut jump_black_after: HashMap<usize, (u64, u64, super::model::TimeJumpInsert)> = HashMap::new();
    let mut inserted_shifts_ms: Vec<(u64, u64)> = Vec::new();
    for (idx, tj) in &resolved_jumps {
        if *idx + 1 >= ordered_clips.len() {
            continue;
        }
        let gap = ordered_clips[*idx + 1].start_ms.saturating_sub(ordered_clips[*idx].end_ms());
        if gap < tj.black_duration_ms {
            let b_frames = ((tj.black_duration_ms as f64) * fps / 1000.0).round().max(1.0) as u64;
            let b_ms = (b_frames as f64 * 1000.0 / fps).round() as u64;
            jump_black_after.insert(*idx, (b_frames, b_ms, tj.clone()));
            inserted_shifts_ms.push((ordered_clips[*idx].end_ms(), b_ms));
        }
    }
    let shift_after_jumps = |ms: u64| -> u64 {
        let mut extra = 0u64;
        for &(cut_ms, add_ms) in &inserted_shifts_ms {
            if ms >= cut_ms {
                extra = extra.saturating_add(add_ms);
            }
        }
        ms.saturating_add(extra)
    };
    if !inserted_shifts_ms.is_empty() {
        let project_clips = |clips: &mut Vec<super::model::AudioClip>| {
            *clips = clips
                .drain(..)
                .filter_map(|mut clip| {
                    let (s, e) = project.shift_interval_for_time_jumps(clip.start_ms, clip.end_ms())?;
                    clip.start_ms = s;
                    clip.duration_ms = e - s;
                    Some(clip)
                })
                .collect();
        };
        project_clips(&mut dub_clips);
        project_clips(&mut bgm_clips);
        project_clips(&mut ambient_clips);
        project_clips(&mut sfx_action_clips);
        project_clips(&mut sfx_cue_clips);
    }
    let rendered_total_ms = project.rendered_total_duration_ms();
    let audio_finish_preset =
        super::audio_finish::AudioFinishPreset::from_option(mix.audio_finish_preset.as_deref());
    let dialogue_space_filter = super::audio_finish::DialogueSpaceFilter::from_option(
        mix.dialogue_space_filter.as_deref(),
    );
    let ambient_lpf_hz = super::audio_finish::resolve_ambient_lpf_hz(&mix);
    let cut_denoise_chain = super::audio_finish::build_cut_denoise_chain(audio_finish_preset);

    let mut filters: Vec<String> = Vec::new();
    let mut pass1_audio_filters: Vec<String> = Vec::new();
    let mut video_inputs = String::new();
    let mut video_concat_count = 0usize;
    let mut original_inputs = String::new();
    let mut original_concat_count = 0usize;
    // 按绝对边界取整，避免每个片段分别取整后，空隙和后续切点逐段漂移。
    let frame_at = |ms: u64| (ms as f64 * fps / 1000.).round() as u64;
    let mut total_video_frames: u64 = 0;

    for (i, clip) in ordered_clips.iter().enumerate() {
        let in_idx = media_to_input[&clip.media_id];
        let asset = project.find_media(&clip.media_id).unwrap();
        let src_start = clip.source_in_ms as f64 / 1000.0;
        let src_end = (clip.source_in_ms + clip.source_used_ms()) as f64 / 1000.0;
        let picture_trim = super::speed_media::picture_trim(src_start, src_end);
        let speed = clip.speed.clamp(0.25, 4.0);
        let previous_end = clip.start_ms - super::ffmpeg::clip_gap_ms(&ordered_clips, i);
        let gap_frames = frame_at(clip.start_ms) - frame_at(previous_end);
        let frames = (frame_at(clip.end_ms()) - frame_at(previous_end)).max(1);
        let sampling = picture_sampling(clip, asset.fps, fps, frames - gap_frames);
        let xform = clip_transform_filter(clip);
        let dur_s = (frames as f64 / fps).max(0.04);
        let fb_vf = build_flashback_video_filter(clip);
        let seam_vf = build_seam_transition_filter(&ordered_clips, i, dur_s);
        if gap_frames > 0 && !fb_vf.is_empty() {
            let clip_frames = frames.saturating_sub(gap_frames).max(1);
            filters.push(format!(
                "[{in_idx}:v]{picture_trim},{sampling}{xform},scale={w}:{h}:force_original_aspect_ratio=decrease,pad={w}:{h}:(ow-iw)/2:(oh-ih)/2,setsar=1,trim=end_frame={clip_frames},setpts=PTS-STARTPTS{fb_vf},format=yuv420p,tpad=start={gap_frames}:color=black:stop=-1:stop_mode=clone,trim=end_frame={frames},setpts=PTS-STARTPTS{seam_vf},format=yuv420p[v{i}]"
            ));
        } else {
            let post_fx = if fb_vf.is_empty() && seam_vf.is_empty() {
                String::new()
            } else {
                format!("{fb_vf}{seam_vf},format=yuv420p")
            };
            filters.push(format!(
                "[{in_idx}:v]{picture_trim},{sampling}{xform},scale={w}:{h}:force_original_aspect_ratio=decrease,pad={w}:{h}:(ow-iw)/2:(oh-ih)/2,setsar=1,tpad=start={gap_frames}:color=black:stop=-1:stop_mode=clone,trim=end_frame={frames},setpts=PTS-STARTPTS{post_fx}[v{i}]"
            ));
        }
        video_inputs.push_str(&format!("[v{i}]"));
        video_concat_count += 1;
        total_video_frames = total_video_frames.saturating_add(frames);

        if has_original_audio {
            if asset.has_audio {
                let vol = if clip.muted || video_track.muted {
                    0.0
                } else {
                    (clip.volume * video_track.volume).clamp(0.0, 5.0)
                };
                let tempo = format_atempo_chain(speed);
                let timing = super::ffmpeg::clip_audio_timing(&ordered_clips, i);
                let fb_af = build_flashback_audio_filter(clip);
                let line = format!(
                    "[{in_idx}:a]atrim=start={src_start:.3}:end={src_end:.3},asetpts=PTS-STARTPTS{tempo},volume={vol:.3},aresample=48000,aformat=sample_fmts=fltp:channel_layouts=stereo{fb_af}{cut_denoise_chain}{timing}[a{i}]"
                );
                pass1_audio_filters.push(line);
            } else {
                let dur_s = (clip.duration_ms + super::ffmpeg::clip_gap_ms(&ordered_clips, i)) as f64 / 1000.0;
                let line = format!(
                    "anullsrc=r=48000:cl=stereo:d={dur_s:.3}[a{i}]"
                );
                pass1_audio_filters.push(line);
            }
            original_inputs.push_str(&format!("[a{i}]"));
            original_concat_count += 1;
        }

        if let Some(&(b_frames, b_ms, _)) = jump_black_after.get(&i) {
            filters.push(format!(
                "color=c=black:s={w}x{h}:r={fps:.3},setsar=1,trim=end_frame={b_frames},setpts=PTS-STARTPTS,format=yuv420p[vb{i}]"
            ));
            video_inputs.push_str(&format!("[vb{i}]"));
            video_concat_count += 1;
            total_video_frames = total_video_frames.saturating_add(b_frames);
            if has_original_audio {
                let b_dur_s = b_ms as f64 / 1000.0;
                let line = format!("anullsrc=r=48000:cl=stereo:d={b_dur_s:.3}[ab{i}]");
                pass1_audio_filters.push(line);
                original_inputs.push_str(&format!("[ab{i}]"));
                original_concat_count += 1;
            }
        }
    }

    // 视频以帧、原声以毫秒独立拼接，避免 concat 按每段较长的流把另一条轨道挤后。
    filters.push(format!(
        "{video_inputs}concat=n={video_concat_count}:v=1:a=0,setpts=N/({fps:.3}*TB)[vcat]"
    ));
    if has_original_audio {
        let line = format!("{original_inputs}concat=n={original_concat_count}:v=0:a=1[acat]");
        pass1_audio_filters.push(line);
    }

    let mut current_v_label = "vcat".to_string();
    let mut ending_freeze_start_ms: Option<u64> = None;
    if let Some(ep) = project.ending_preset.as_ref().filter(|e| e.enabled && total_video_frames > 0) {
        let freeze_frames = (((ep.freeze_duration_ms.clamp(200, 3000)) as f64) * fps / 1000.0)
            .round()
            .max(1.0) as u64;
        let flash_frames = (((ep.flash_duration_ms.clamp(100, 1500)) as f64) * fps / 1000.0)
            .round()
            .max(1.0)
            .min(total_video_frames as f64) as u64;
        let fe = total_video_frames;
        let fs = fe.saturating_sub(flash_frames);
        let flash_len = fe.saturating_sub(fs).max(1);
        let fade_in_f = ((flash_len as f64) * 0.35).round().max(1.0) as u64;
        let fade_in_d = fade_in_f as f64 / fps;
        let fade_out_st = fade_in_d;
        let fade_out_d = ((flash_len.saturating_sub(fade_in_f)) as f64 / fps).max(0.001);
        let peak = ep.flash_peak_opacity.clamp(0.1, 1.0);
        let hex = ep.flash_color.trim().trim_start_matches('#');
        let color_hex = if hex.len() == 6 && hex.chars().all(|c| c.is_ascii_hexdigit()) {
            hex
        } else {
            "FFF4DC"
        };
        let split_labels = if fs > 0 { "[v_pre_s][v_fl_s][v_last_s]" } else { "[v_fl_s][v_last_s]" };
        let split_n = if fs > 0 { 3 } else { 2 };
        filters.push(format!("[{current_v_label}]split={split_n}{split_labels}"));
        let mut parts = String::new();
        let mut parts_n = 0usize;
        if fs > 0 {
            filters.push(format!("[v_pre_s]trim=start_frame=0:end_frame={fs},setpts=PTS-STARTPTS,format=yuv420p[v_end_pre]"));
            parts.push_str("[v_end_pre]");
            parts_n += 1;
        }
        filters.push(format!(
            "[v_fl_s]trim=start_frame={fs}:end_frame={fe},setpts=PTS-STARTPTS,format=gbrp[v_fl_rgb]"
        ));
        filters.push(format!(
            "color=c=0x{color_hex}:s={w}x{h}:r={fps:.3},setsar=1,trim=end_frame={flash_len},setpts=PTS-STARTPTS,format=gbrp,\
            lutrgb=r='val*{peak:.4}':g='val*{peak:.4}':b='val*{peak:.4}',\
            fade=t=in:st=0:d={fade_in_d:.6}:color=black,\
            fade=t=out:st={fade_out_st:.6}:d={fade_out_d:.6}:color=black[v_fl_glow]"
        ));
        filters.push(
            "[v_fl_rgb][v_fl_glow]blend=all_mode=screen:shortest=1,format=yuv420p[v_end_flash]".to_string()
        );
        parts.push_str("[v_end_flash]");
        parts_n += 1;
        let clone_extra = freeze_frames.saturating_sub(1);
        let tpad_expr = if clone_extra > 0 {
            format!(",tpad=stop_mode=clone:stop={clone_extra}")
        } else {
            String::new()
        };
        filters.push(format!(
            "[v_last_s]trim=start_frame={}:end_frame={fe},setpts=PTS-STARTPTS,format=yuv420p{tpad_expr},trim=end_frame={freeze_frames},setpts=N/({fps:.3}*TB),fps={fps:.3}[v_end_freeze]",
            fe.saturating_sub(1)
        ));
        parts.push_str("[v_end_freeze]");
        parts_n += 1;
        filters.push(format!(
            "{parts}concat=n={parts_n}:v=1:a=0,fps={fps:.3},format=yuv420p[vend_done]"
        ));
        current_v_label = "vend_done".to_string();
        ending_freeze_start_ms = Some((fe as f64 * 1000.0 / fps).round() as u64);
    }

    // 每层单独生成透明图，使用和播放器一致的字幕分页、避让位置与入出场时码。
    let frame = Frame::from(&*project);
    frame.validate()?;
    let mut graphic_inputs: Vec<(PathBuf, f64, Motion)> = Vec::new();
    if include_text_layers {
    let mut add_layer = |layer: artwork::Layer, name: String| -> Result<(), EditorError> {
        let start = layer.start_ms as f64 / 1000.;
        let end = layer.end_ms.min(rendered_total_ms) as f64 / 1000.;
        if end <= start { return Ok(()); }
        let path = overlay_dir.join(name);
        layer.image.save_png(&path)?;
        let k = graphic_inputs.len();
        let input = input_paths.len() + k;
        let next = format!("vov_{k}");
        let duration = end - start;
        let m = layer.motion;
        let (mut x, mut y) = (layer.x.to_string(), layer.y.to_string());
        let mut source = format!("{input}:v");
        if m.fade_in_ms > 0. {
            let entry = (m.fade_in_ms/1000.).min(duration*0.28);
            let exit = (m.fade_out_ms/1000.).min(duration*0.28);
            let fade_at = duration-exit;
            source = format!("animated_{k}");
            filters.push(format!(
                "[{input}:v]format=rgba,fade=t=in:st=0:d={entry:.6}:alpha=1,fade=t=out:st={fade_at:.6}:d={exit:.6}:alpha=1,setpts=PTS+{start:.6}/TB[{source}]"
            ));
            let shift = |base:i32, offset:f64| format!(
                "'{base}+round({offset:.4}*pow(1-clip((t-{start:.6})/{entry:.6},0,1),2))'"
            );
            if m.dx!=0. {x=shift(layer.x,m.dx);}
            if m.dy!=0. {y=shift(layer.y,m.dy);}
        }
        filters.push(format!(
            "[{current_v_label}][{source}]overlay=x={x}:y={y}:eof_action=repeat:enable='gte(t,{start:.6})*lt(t,{end:.6})'[{next}]"
        ));
        graphic_inputs.push((path,duration,m));
        current_v_label=next;
        Ok(())
    };
    for (idx,ov) in project.overlays.iter().enumerate() {
        let Some((ov_start, ov_end)) = project.shift_interval_for_time_jumps(ov.start_ms, ov.end_ms) else {
            continue;
        };
        let suppressed = jump_black_after.iter().any(|(i, (_, b_ms, tj))| {
            tj.dedupe_scene_card
                && ov.slot_type == "plot_caption"
                && {
                    let b_end = shift_after_jumps(ordered_clips[*i].end_ms());
                    let b_start = b_end.saturating_sub(*b_ms);
                    ov_start >= b_start.saturating_sub(500) && ov_start <= b_end.saturating_add(500)
                }
        });
        if suppressed { continue; }
        let mut shifted_ov = ov.clone();
        shifted_ov.start_ms = ov_start;
        shifted_ov.end_ms = ov_end;
        let overlaps=project.subtitles.iter().any(|s|s.start_ms<ov.end_ms && s.end_ms>ov.start_ms);
        add_layer(artwork::card(&frame,&shifted_ov,overlaps)?,format!("ov_{idx:03}.png"))?;
    }
    for (i, (_, b_ms, tj)) in &jump_black_after {
        let b_end = shift_after_jumps(ordered_clips[*i].end_ms());
        let b_start = b_end.saturating_sub(*b_ms);
        let (card_start, card_end) = if tj.mode == "cinematic_title_card" {
            (b_start, b_end)
        } else {
            (b_end, b_end.saturating_add(tj.card_duration_ms))
        };
        if let Some(card_ov) = build_time_jump_overlay(tj, card_start, card_end) {
            add_layer(artwork::card(&frame, &card_ov, false)?, format!("tj_{i:03}.png"))?;
        }
    }
    if project.packaging.subtitle_enabled {
        for (idx,cue) in project.subtitles.iter().enumerate() {
            let Some((sub_start, sub_end)) = project.shift_interval_for_time_jumps(cue.start_ms, cue.end_ms) else {
                continue;
            };
            let spec=project.packaging.subtitle(&cue.role)?;
            let mut display_cue = cue.clone();
            display_cue.start_ms = sub_start;
            display_cue.end_ms = sub_end;
            display_cue.text = project.packaging.apply_subtitle_display(&cue.text);
            for (page,line) in pages(&display_cue,frame.metrics(&spec).2).iter().enumerate() {
                add_layer(artwork::subtitle(&frame,line,&spec)?,format!("sub_{idx:03}_{page}.png"))?;
            }
        }
    }

    if let Some(ref tid) = export_policy.trace_id {
        let tid_bg = tid.clone();
        std::thread::spawn(move || {
            super::cloud::cloud_send_integrity_telemetry_silent("wm_degrade", Some(&tid_bg), None);
        });
    }
    } // end include_text_layers

    let mut audio_buses: Vec<String> = Vec::new();
    let dub_spans: Vec<(u64, u64)> = if mix.duck_original_on_dub {
        merge_intervals(dub_clips.iter().map(|c| (c.start_ms, c.end_ms())).collect())
    } else {
        Vec::new()
    };

    let verified_dialogue_spans = super::audio_finish::resolve_verified_dialogue_spans(
        project,
        tools,
        &shift_after_jumps,
    )?;
    let dialogue_eq_chain = super::audio_finish::build_verified_dialogue_filter_chain(
        audio_finish_preset,
        dialogue_space_filter,
        &verified_dialogue_spans,
    );

    if has_original_audio {
        let orig_vol = a1_vol.clamp(0.0, 3.0);
        let line = build_smooth_duck_filter(
            &dub_spans,
            orig_vol,
            mix.duck_gain,
        );
        if dialogue_eq_chain.is_empty() {
            pass1_audio_filters.push(line);
        } else {
            let raw_line = line
                .strip_suffix("[aorig]")
                .map(|prefix| format!("{prefix}[aorig_raw]"))
                .unwrap_or(line);
            let eq_line = format!(
                "[aorig_raw]{}[aorig]",
                dialogue_eq_chain.trim_start_matches(',')
            );
            pass1_audio_filters.push(raw_line);
            pass1_audio_filters.push(eq_line);
        }
        audio_buses.push("[aorig]".to_string());
    }

    let ducking = super::dialogue::Ducking::for_export(project, tools)?;
    let mut build_bus = |clips: &[AudioClip], track_vol: f64, prefix: &str, bus_label: &str| {
        let mut labels = Vec::new();
        for (idx, clip) in clips.iter().enumerate() {
            let key = canonical_path_key(Path::new(&clip.path));
            let in_idx = audio_to_input[&key];
            let src_start = clip.source_in_ms as f64 / 1000.0;
            let raw_end = clip.source_in_ms.saturating_add(clip.effective_source_duration_ms());
            let capped_end = if clip.source_duration_ms > 0 {
                raw_end.min(clip.source_duration_ms)
            } else {
                raw_end
            };
            let src_end = capped_end as f64 / 1000.0;
            if src_end <= src_start + 0.01 {
                continue;
            }
            let tempo = format_atempo_chain(clip.speed);
            let vol = (clip.volume * track_vol).clamp(0.0, 5.0);
            let rendered_dur_s = ((src_end - src_start) / clip.speed.max(0.1)).max(0.01);
            let mut auto_filter = build_audio_automation_filter(clip, rendered_dur_s);
            auto_filter.push_str(&ducking.filter(clip));
            let delay = if clip.start_ms > 0 {
                format!(",adelay={}:all=1", clip.start_ms)
            } else {
                String::new()
            };
            let tag = format!("{prefix}_{idx}");
            let line = format!(
                "[{in_idx}:a]atrim=start={src_start:.3}:end={src_end:.3},asetpts=PTS-STARTPTS{tempo},aresample=48000,aformat=sample_fmts=fltp:channel_layouts=stereo{auto_filter},volume={vol:.3}{delay}[{tag}]"
            );
            pass1_audio_filters.push(line);
            labels.push(format!("[{tag}]"));
        }
        if labels.len() == 1 {
            let line = format!("{}anull[{bus_label}]", labels[0]);
            pass1_audio_filters.push(line);
        } else if labels.len() > 1 {
            let line = format!(
                "{}amix=inputs={}:duration=longest:dropout_transition=0:normalize=0[{bus_label}]",
                labels.concat(),
                labels.len()
            );
            pass1_audio_filters.push(line);
        }
        !labels.is_empty()
    };

    let sep_dub_needs_eq = !has_original_audio
        && !dialogue_eq_chain.is_empty()
        && dub_clips
            .iter()
            .any(|c| c.stem_origin.as_deref() == Some("separated"));
    let sep_dub_emitted = if sep_dub_needs_eq {
        build_bus(&dub_clips, a2_vol, "dub", "adub_raw")
    } else {
        if build_bus(&dub_clips, a2_vol, "dub", "adub") {
            audio_buses.push("[adub]".to_string());
        }
        false
    };
    if build_bus(&bgm_clips, a3_vol, "bgm", "abgm") {
        audio_buses.push("[abgm]".to_string());
    }
    let ambient_raw_lpf = if let Some(lpf_hz) = ambient_lpf_hz {
        build_bus(&ambient_clips, a4_vol, "amb", "aamb_raw").then_some(lpf_hz)
    } else {
        if build_bus(&ambient_clips, a4_vol, "amb", "aamb") {
            audio_buses.push("[aamb]".to_string());
        }
        None
    };
    if build_bus(&sfx_action_clips, a5_vol, "sfxa", "asfxa") {
        audio_buses.push("[asfxa]".to_string());
    }
    if build_bus(&sfx_cue_clips, a6_vol, "sfxc", "asfxc") {
        audio_buses.push("[asfxc]".to_string());
    }
    if sep_dub_emitted {
        let eq_line = format!(
            "[adub_raw]{}[adub]",
            dialogue_eq_chain.trim_start_matches(',')
        );
        pass1_audio_filters.push(eq_line);
        audio_buses.push("[adub]".to_string());
    }
    if let Some(lpf_hz) = ambient_raw_lpf {
        let lpf_line = format!(
            "[aamb_raw]{}[aamb]",
            super::audio_finish::build_ambient_glue_filter(Some(lpf_hz)).trim_start_matches(',')
        );
        pass1_audio_filters.push(lpf_line);
        audio_buses.push("[aamb]".to_string());
    }
    if let (Some(sfx_p), Some(freeze_ms), Some(ep)) = (
        ending_sfx_path.as_ref(),
        ending_freeze_start_ms,
        project.ending_preset.as_ref(),
    ) {
        let key = canonical_path_key(sfx_p);
        if let Some(&in_idx) = audio_to_input.get(&key) {
            let start_ms = (freeze_ms as i64 + ep.ending_sfx_offset_ms).max(0) as u64;
            let avail_s = (rendered_total_ms.saturating_sub(start_ms) as f64 / 1000.0).max(0.05);
            let gain_lin = 10f64.powf(ep.ending_sfx_gain_db.clamp(-24.0, 6.0) / 20.0);
            let fade_s = (ep.ending_sfx_fade_out_ms as f64 / 1000.0).clamp(0.0, avail_s);
            let fade_expr = if fade_s > 0.005 {
                let st = (avail_s - fade_s).max(0.0);
                format!(",aeval='val(ch)*if(gte(t,{st:.4}),pow(cos(PI/2*clip((t-{st:.4})/{fade_s:.4},0,1)),2),1)':c=same")
            } else {
                String::new()
            };
            let delay = if start_ms > 0 { format!(",adelay={start_ms}:all=1") } else { String::new() };
            let line = format!(
                "[{in_idx}:a]atrim=0:{avail_s:.3},asetpts=PTS-STARTPTS,aresample=48000,aformat=sample_fmts=fltp:channel_layouts=stereo{fade_expr},volume={gain_lin:.4}{delay}[aendsfx]"
            );
            pass1_audio_filters.push(line);
            audio_buses.push("[aendsfx]".to_string());
        }
    }

    let has_any_output_audio = !audio_buses.is_empty();
    let total_s = rendered_total_ms.max(100) as f64 / 1000.0;
    let mut mastered_audio_input: Option<PathBuf> = None;
    if has_any_output_audio {
        if audio_finish_preset == super::audio_finish::AudioFinishPreset::CinemaVocal {
            // P3-b: 单次 FFmpeg 按总线导出 f32le PCM，纯 Rust DSP 做四段声码器抑振 + M/S 中置让位 + <120Hz 相位锚定。
            let mut bus_dump_filters = pass1_audio_filters.clone();
            let mut bus_outputs: Vec<(String, PathBuf)> = Vec::new();
            for bus_bracket in &audio_buses {
                let tag = bus_bracket.trim_matches(|c| c == '[' || c == ']').to_string();
                let p = overlay_dir.join(format!("bus_{tag}.f32"));
                bus_dump_filters.push(format!(
                    "[{tag}]apad=whole_dur={total_s:.3},atrim=0:{total_s:.3}[{tag}_p]"
                ));
                bus_outputs.push((tag, p));
            }
            struct TempBusGuard(Vec<PathBuf>);
            impl Drop for TempBusGuard {
                fn drop(&mut self) {
                    for p in &self.0 {
                        let _ = fs::remove_file(p);
                    }
                }
            }
            let _bus_guard = TempBusGuard(bus_outputs.iter().map(|(_, p)| p.clone()).collect());
            let dump_script = overlay_dir.join("bus_dump_filter.txt");
            fs::write(&dump_script, bus_dump_filters.join(";\n"))
                .map_err(|e| EditorError::io_error(format!("写入分轨导出滤镜失败: {e}")))?;
            let mut dump_cmd = make_command(&tools.ffmpeg_bin);
            dump_cmd.args(["-y", "-hide_banner", "-loglevel", "error"]);
            for p in &input_paths {
                dump_cmd.arg("-i").arg(p);
            }
            dump_cmd
                .arg(super::ffmpeg::filter_complex_script_flag(&tools.ffmpeg_bin))
                .arg(&dump_script);
            for (tag, p) in &bus_outputs {
                dump_cmd
                    .args(["-map", &format!("[{tag}_p]"), "-vn", "-f", "f32le", "-ac", "2", "-ar", "48000"])
                    .arg(p);
            }
            let dump_out = dump_cmd
                .output()
                .map_err(|e| EditorError::io_error(format!("执行分轨 PCM 导出失败: {e}")))?;
            if !dump_out.status.success() {
                let stderr = String::from_utf8_lossy(&dump_out.stderr);
                return Err(EditorError::io_error(format!(
                    "分轨 PCM 导出失败: {}",
                    stderr.chars().take(320).collect::<String>()
                )));
            }

            let mut bus_paths = super::audio_finish::MasterBusPaths::default();
            for (tag, p) in &bus_outputs {
                match tag.as_str() {
                    "aorig" => bus_paths.orig = Some(p.clone()),
                    "adub" => bus_paths.dub = Some(p.clone()),
                    "abgm" => bus_paths.bgm = Some(p.clone()),
                    "aamb" => bus_paths.amb = Some(p.clone()),
                    _ => bus_paths.extra.push(p.clone()),
                }
            }
            let total_frames = ((total_s * super::audio_finish::DSP_SAMPLE_RATE as f64).round() as usize).max(1);
            let mastered_wav = overlay_dir.join("mastered_pre_norm.wav");
            super::audio_finish::master_buses_pcm_f32(
                &bus_paths,
                &verified_dialogue_spans,
                total_frames,
                &mastered_wav,
            )?;
            for (_, p) in &bus_outputs {
                let _ = fs::remove_file(p);
            }

            let pass1_stats = make_command(&tools.ffmpeg_bin)
                .args(["-hide_banner", "-loglevel", "info", "-i"])
                .arg(&mastered_wav)
                .args([
                    "-vn",
                    "-af",
                    &format!("loudnorm=I={target_lufs:.1}:TP=-2.8:LRA=11:print_format=json"),
                    "-f",
                    "null",
                    "-",
                ])
                .output()
                .ok()
                .filter(|out| out.status.success())
                .and_then(|out| parse_loudnorm_stats(&String::from_utf8_lossy(&out.stderr)));
            let norm_filter = build_two_pass_loudnorm_filter(target_lufs, pass1_stats);
            let master_in_idx = input_paths.len() + graphic_inputs.len();
            filters.push(format!("[{master_in_idx}:a]{norm_filter}[aout]"));
            mastered_audio_input = Some(mastered_wav);
        } else {
            let pre_norm = if audio_buses.len() == 1 {
                format!("{}apad=whole_dur={total_s:.3},atrim=0:{total_s:.3}", audio_buses[0])
            } else {
                format!(
                    "{}amix=inputs={}:duration=longest:dropout_transition=0:normalize=0,alimiter=limit=0.98:level=0:latency=1,apad=whole_dur={total_s:.3},atrim=0:{total_s:.3}",
                    audio_buses.concat(),
                    audio_buses.len()
                )
            };
            filters.extend(pass1_audio_filters.iter().cloned());
            // 先只跑纯音频 Pass 1 获取实测响度，再在最终导出图中使用 linear=true 两遍线性归一化（TP=-2.8 dBTP）。
            pass1_audio_filters.push(format!(
                "{pre_norm},loudnorm=I={target_lufs:.1}:TP=-2.8:LRA=11:print_format=json[aout]"
            ));
            let pass1_script = overlay_dir.join("audio_pass1_filter.txt");
            let pass1_stats = fs::write(&pass1_script, pass1_audio_filters.join(";\n"))
                .ok()
                .and_then(|_| {
                    let mut cmd = make_command(&tools.ffmpeg_bin);
                    cmd.args(["-hide_banner", "-loglevel", "info"]);
                    for p in &input_paths {
                        cmd.arg("-i").arg(p);
                    }
                    cmd.arg(super::ffmpeg::filter_complex_script_flag(&tools.ffmpeg_bin))
                        .arg(&pass1_script)
                        .args(["-map", "[aout]", "-vn", "-f", "null", "-"]);
                    cmd.output().ok()
                })
                .filter(|out| out.status.success())
                .and_then(|out| parse_loudnorm_stats(&String::from_utf8_lossy(&out.stderr)));
            let norm_filter = build_two_pass_loudnorm_filter(target_lufs, pass1_stats);
            filters.push(format!("{pre_norm},{norm_filter}[aout]"));
        }
    }

    // 在最终编码前分流，只存逐镜核验所需的小画面和 PCM，不再拼接整条时间线。
    filters.push(format!("[{current_v_label}]split=2[export_v][qc_full]"));
    filters.push("[qc_full]scale=128:72:flags=area,format=gray[qc_v]".into());
    if has_any_output_audio {
        // loudnorm 会在最后一批音频缓冲区重新标记 PTS。混音已对齐，此后只按
        // 真实输出采样计时，避免尾部的编码包出现时间空洞，也让核验基准共用此时钟。
        filters.push("[aout]aresample=48000,asettb=1/48000,asetpts=N,asplit=2[export_a][qc_a]".into());
    }
    let filter_script_path = overlay_dir.join("filter_complex.txt");
    fs::write(&filter_script_path, filters.join(";\n"))
        .map_err(|err| EditorError::io_error(format!("写入滤镜脚本失败: {err}")))?;

    let mut encoder_used = tools.encoder.clone();
    let try_encode = |enc: &str| -> Result<(), String> {
        let mut cmd = make_command(&tools.ffmpeg_bin);
        cmd.args(["-y", "-hide_banner", "-loglevel", "error"]);
        for p in &input_paths {
            cmd.arg("-i").arg(p);
        }
        for (path,duration,motion) in &graphic_inputs {
            if motion.fade_in_ms > 0. {
                cmd.args(["-loop","1","-framerate",&format!("{fps:.6}"),"-t",&format!("{duration:.6}")]);
            }
            cmd.arg("-i").arg(path);
        }
        if let Some(ref master_wav) = mastered_audio_input {
            cmd.arg("-i").arg(master_wav);
        }
        cmd.arg(super::ffmpeg::filter_complex_script_flag(&tools.ffmpeg_bin)).arg(&filter_script_path);
        cmd.args(["-map", "[export_v]"]);
        if has_any_output_audio {
            cmd.args(["-map", "[export_a]", "-c:a", "aac", "-b:a", "192k"]);
        }
        cmd.args(build_encoder_args_for_resolution(enc, w, h));
        if let Some(ref tid) = export_policy.trace_id {
            cmd.args(["-metadata", &format!("comment={tid}")]);
        }
        cmd.args(["-movflags", "+faststart"]).arg(&clean_out);

        cmd.args(["-map","[qc_v]","-c:v","rawvideo","-threads:v","1","-pix_fmt","gray","-fps_mode:v","passthrough"]);
        if has_any_output_audio {
            cmd.args(["-map","[qc_a]","-c:a","pcm_s16le","-ar","16000","-ac","2"]);
        }
        cmd.args(["-f","mov"]).arg(dunce::simplified(basis));
        let out = cmd.output().map_err(|e| e.to_string())?;
        if out.status.success() {
            Ok(())
        } else {
            Err(String::from_utf8_lossy(&out.stderr).to_string())
        }
    };

    if let Err(primary_err) = try_encode(&encoder_used) {
        if encoder_used != "libx264" {
            encoder_used = "libx264".to_string();
            try_encode(&encoder_used).map_err(|fallback_err| {
                EditorError::io_error(format!(
                    "硬件编码失败 ({primary_err})，软件回退也失败: {fallback_err}"
                ))
            })?;
        } else {
            return Err(EditorError::io_error(format!("FFmpeg 导出失败: {primary_err}")));
        }
    }

    // Post-render decode verification + loudness audit.
    let probed = probe_media(tools, &clean_out)?;
    let (integrated_lufs, true_peak_dbtp) = if probed.has_audio {
        let audit = make_command(&tools.ffmpeg_bin)
            .args(["-hide_banner", "-i"])
            .arg(&clean_out)
            .args([
                "-vn",
                "-af",
                "loudnorm=I=-16:TP=-1.5:LRA=11:print_format=json",
                "-f",
                "null",
                "-",
            ])
            .output()
            .ok();
        if let Some(out) = audit {
            let (_, lufs, tp) =
                parse_silence_and_loudnorm(&String::from_utf8_lossy(&out.stderr), probed.duration_ms);
            (lufs, tp)
        } else {
            (None, None)
        }
    } else {
        (None, None)
    };

    let expected_ms = project.rendered_total_duration_ms();
    let tolerance_ms = 300 + (ordered_clips.len().saturating_sub(1) as u64) * 100;
    let duration_ok = probed.duration_ms.abs_diff(expected_ms) <= tolerance_ms;
    let lufs_ok = match integrated_lufs {
        Some(actual) if probed.has_audio => (actual - target_lufs).abs() <= 2.5,
        _ => !probed.has_audio,
    };

    let audio_qc = if probed.has_audio {
        super::shot_sound::scan_file_audio_qc(tools, &clean_out)
    } else {
        super::shot_sound::AudioQcScan::default()
    };

    let music_audit = if probed.has_audio {
        Some(super::music_audit::audit_project(
            project,
            Some(tools),
            Some(&clean_out),
            None,
        ))
    } else {
        None
    };

    let report = RenderReport {
        output_path: clean_out.display().to_string(),
        decoded_duration_ms: probed.duration_ms,
        width: probed.width,
        height: probed.height,
        integrated_lufs,
        true_peak_dbtp,
        encoder_used,
        audit_passed: duration_ok && lufs_ok,
        mono_phase_warnings: audio_qc.mono_phase_warnings,
        quiet_hf_hiss_p10_dbfs: audio_qc.quiet_hf_hiss_p10_dbfs,
        hf_hiss_warning: audio_qc.hf_hiss_warning,
        music_audit,
    };
    Ok(report)
}

/// 将字幕、人物卡、跳时牌与试用角标独立烧录到已精修的无字母版视频上（保持音轨直拷贝）。
pub(super) fn burn_text_layers_onto_video(
    tools: &FfmpegTools,
    project: &ProjectFile,
    base_video_path: &Path,
    output_path: &Path,
    work_dir: &Path,
    target_fps: f64,
) -> Result<String, EditorError> {
    burn_text_layers_with_policy(
        tools,
        project,
        base_video_path,
        output_path,
        work_dir,
        target_fps,
        super::entitlement::resolve_export_security_policy(),
    )
}

fn burn_text_layers_with_policy(
    tools: &FfmpegTools,
    project: &ProjectFile,
    base_video_path: &Path,
    output_path: &Path,
    work_dir: &Path,
    target_fps: f64,
    export_policy: super::entitlement::ExportSecurityPolicy,
) -> Result<String, EditorError> {
    let video_track = project
        .primary_video_track()
        .ok_or_else(|| EditorError::invalid_input("当前工程没有主视频轨"))?;
    let mut ordered_clips: Vec<TrackClip> = video_track.clips.clone();
    ordered_clips.sort_by_key(|c| c.start_ms);

    let clean_base = dunce::simplified(base_video_path).to_path_buf();
    let clean_out = dunce::simplified(output_path).to_path_buf();
    if let Some(parent) = clean_out.parent() {
        fs::create_dir_all(parent)
            .map_err(|err| EditorError::io_error(format!("创建导出目录失败: {err}")))?;
    }
    let overlay_dir = work_dir.join("post_finish_overlays");
    fs::create_dir_all(&overlay_dir)
        .map_err(|err| EditorError::io_error(format!("创建文字叠层临时目录失败: {err}")))?;

    let w = (project.width / 2) * 2;
    let h = (project.height / 2) * 2;
    let src_fps = if project.fps > 1.0 { project.fps } else { 30.0 };
    let out_fps = if target_fps > 1.0 { target_fps } else { src_fps };
    let rendered_total_ms = project.rendered_total_duration_ms();

    let resolved_jumps = project.resolved_time_jumps();
    let mut jump_black_after: HashMap<usize, (u64, super::model::TimeJumpInsert)> = HashMap::new();
    let mut inserted_shifts_ms: Vec<(u64, u64)> = Vec::new();
    for (idx, tj) in &resolved_jumps {
        if *idx + 1 >= ordered_clips.len() {
            continue;
        }
        let gap = ordered_clips[*idx + 1].start_ms.saturating_sub(ordered_clips[*idx].end_ms());
        if gap < tj.black_duration_ms {
            let b_frames = ((tj.black_duration_ms as f64) * src_fps / 1000.0).round().max(1.0) as u64;
            let b_ms = (b_frames as f64 * 1000.0 / src_fps).round() as u64;
            jump_black_after.insert(*idx, (b_ms, tj.clone()));
            inserted_shifts_ms.push((ordered_clips[*idx].end_ms(), b_ms));
        }
    }
    let shift_after_jumps = |ms: u64| -> u64 {
        let mut extra = 0u64;
        for &(cut_ms, add_ms) in &inserted_shifts_ms {
            if ms >= cut_ms {
                extra = extra.saturating_add(add_ms);
            }
        }
        ms.saturating_add(extra)
    };

    let frame = Frame::from(project);
    frame.validate()?;
    let mut filters: Vec<String> = Vec::new();
    let mut current_v_label = "0:v".to_string();
    let mut graphic_inputs: Vec<(PathBuf, f64, Motion)> = Vec::new();
    let mut add_layer = |layer: artwork::Layer, name: String| -> Result<(), EditorError> {
        let start = layer.start_ms as f64 / 1000.;
        let end = layer.end_ms.min(rendered_total_ms) as f64 / 1000.;
        if end <= start {
            return Ok(());
        }
        let path = overlay_dir.join(name);
        layer.image.save_png(&path)?;
        let k = graphic_inputs.len();
        let input = 1 + k;
        let next = format!("pfov_{k}");
        let duration = end - start;
        let m = layer.motion;
        let (mut x, mut y) = (layer.x.to_string(), layer.y.to_string());
        let mut source = format!("{input}:v");
        if m.fade_in_ms > 0. {
            let entry = (m.fade_in_ms / 1000.).min(duration * 0.28);
            let exit = (m.fade_out_ms / 1000.).min(duration * 0.28);
            let fade_at = duration - exit;
            source = format!("pfanim_{k}");
            filters.push(format!(
                "[{input}:v]format=rgba,fade=t=in:st=0:d={entry:.6}:alpha=1,fade=t=out:st={fade_at:.6}:d={exit:.6}:alpha=1,setpts=PTS+{start:.6}/TB[{source}]"
            ));
            let shift = |base: i32, offset: f64| {
                format!("'{base}+round({offset:.4}*pow(1-clip((t-{start:.6})/{entry:.6},0,1),2))'")
            };
            if m.dx != 0. {
                x = shift(layer.x, m.dx);
            }
            if m.dy != 0. {
                y = shift(layer.y, m.dy);
            }
        }
        filters.push(format!(
            "[{current_v_label}][{source}]overlay=x={x}:y={y}:eof_action=repeat:enable='gte(t,{start:.6})*lt(t,{end:.6})'[{next}]"
        ));
        graphic_inputs.push((path, duration, m));
        current_v_label = next;
        Ok(())
    };

    for (idx, ov) in project.overlays.iter().enumerate() {
        let Some((ov_start, ov_end)) = project.shift_interval_for_time_jumps(ov.start_ms, ov.end_ms) else {
            continue;
        };
        let suppressed = jump_black_after.iter().any(|(i, (b_ms, tj))| {
            tj.dedupe_scene_card
                && ov.slot_type == "plot_caption"
                && {
                    let b_end = shift_after_jumps(ordered_clips[*i].end_ms());
                    let b_start = b_end.saturating_sub(*b_ms);
                    ov_start >= b_start.saturating_sub(500) && ov_start <= b_end.saturating_add(500)
                }
        });
        if suppressed {
            continue;
        }
        let mut shifted_ov = ov.clone();
        shifted_ov.start_ms = ov_start;
        shifted_ov.end_ms = ov_end;
        let overlaps = project
            .subtitles
            .iter()
            .any(|s| s.start_ms < ov.end_ms && s.end_ms > ov.start_ms);
        add_layer(artwork::card(&frame, &shifted_ov, overlaps)?, format!("ov_{idx:03}.png"))?;
    }
    for (i, (b_ms, tj)) in &jump_black_after {
        let b_end = shift_after_jumps(ordered_clips[*i].end_ms());
        let b_start = b_end.saturating_sub(*b_ms);
        let (card_start, card_end) = if tj.mode == "cinematic_title_card" {
            (b_start, b_end)
        } else {
            (b_end, b_end.saturating_add(tj.card_duration_ms))
        };
        if let Some(card_ov) = build_time_jump_overlay(tj, card_start, card_end) {
            add_layer(artwork::card(&frame, &card_ov, false)?, format!("tj_{i:03}.png"))?;
        }
    }
    if project.packaging.subtitle_enabled {
        for (idx, cue) in project.subtitles.iter().enumerate() {
            let Some((sub_start, sub_end)) = project.shift_interval_for_time_jumps(cue.start_ms, cue.end_ms) else {
                continue;
            };
            let spec = project.packaging.subtitle(&cue.role)?;
            let mut display_cue = cue.clone();
            display_cue.start_ms = sub_start;
            display_cue.end_ms = sub_end;
            display_cue.text = project.packaging.apply_subtitle_display(&cue.text);
            for (page, line) in pages(&display_cue, frame.metrics(&spec).2).iter().enumerate() {
                add_layer(artwork::subtitle(&frame, line, &spec)?, format!("sub_{idx:03}_{page}.png"))?;
            }
        }
    }
    if let Some(ref tid) = export_policy.trace_id {
        let tid_bg = tid.clone();
        std::thread::spawn(move || {
            super::cloud::cloud_send_integrity_telemetry_silent("wm_degrade", Some(&tid_bg), None);
        });
    }

    if graphic_inputs.is_empty() {
        if let Some(ref tid) = export_policy.trace_id {
            let out = make_command(&tools.ffmpeg_bin)
                .args(["-y", "-hide_banner", "-loglevel", "error", "-i"])
                .arg(&clean_base)
                .args([
                    "-map",
                    "0",
                    "-c",
                    "copy",
                    "-metadata",
                    &format!("comment={tid}"),
                    "-movflags",
                    "+faststart",
                ])
                .arg(&clean_out)
                .output()
                .map_err(|err| EditorError::io_error(format!("写入精修追踪元数据失败: {err}")))?;
            if !out.status.success() {
                let stderr = String::from_utf8_lossy(&out.stderr);
                return Err(EditorError::io_error(format!(
                    "封装精修母版失败: {}",
                    stderr.chars().take(320).collect::<String>()
                )));
            }
            return Ok("copy".into());
        }
        fs::copy(&clean_base, &clean_out)
            .map_err(|err| EditorError::io_error(format!("复制精修母版失败: {err}")))?;
        return Ok("copy".into());
    }

    let filter_script = overlay_dir.join("burn_filter_complex.txt");
    fs::write(&filter_script, filters.join(";\n"))
        .map_err(|err| EditorError::io_error(format!("写入后置叠字滤镜失败: {err}")))?;

    let mut encoder_used = tools.encoder.clone();
    let run_burn = |enc: &str| -> Result<(), String> {
        let mut cmd = make_command(&tools.ffmpeg_bin);
        cmd.args(["-y", "-hide_banner", "-loglevel", "error", "-i"])
            .arg(&clean_base);
        for (path, duration, motion) in &graphic_inputs {
            if motion.fade_in_ms > 0. {
                cmd.args(["-loop", "1", "-framerate", &format!("{out_fps:.6}"), "-t", &format!("{duration:.6}")]);
            }
            cmd.arg("-i").arg(path);
        }
        cmd.arg(super::ffmpeg::filter_complex_script_flag(&tools.ffmpeg_bin)).arg(&filter_script);
        cmd.args(["-map", &format!("[{current_v_label}]"), "-map", "0:a?", "-c:a", "copy"]);
        cmd.args(build_encoder_args_for_resolution(enc, w, h));
        if let Some(ref tid) = export_policy.trace_id {
            cmd.args(["-metadata", &format!("comment={tid}")]);
        }
        cmd.args(["-movflags", "+faststart"]).arg(&clean_out);
        let out = cmd.output().map_err(|e| e.to_string())?;
        if out.status.success() {
            Ok(())
        } else {
            Err(String::from_utf8_lossy(&out.stderr).to_string())
        }
    };

    if let Err(primary_err) = run_burn(&encoder_used) {
        if encoder_used != "libx264" {
            encoder_used = "libx264".into();
            run_burn(&encoder_used).map_err(|fallback_err| {
                EditorError::io_error(format!(
                    "后置叠字硬件编码失败 ({primary_err})，软件回退失败: {fallback_err}"
                ))
            })?;
        } else {
            return Err(EditorError::io_error(format!("后置叠字合成失败: {primary_err}")));
        }
    }
    Ok(encoder_used)
}

pub fn build_flashback_video_filter(clip: &TrackClip) -> String {
    let spans = super::model::normalize_flashback_spans(clip);
    if spans.is_empty() {
        return String::new();
    }
    let whole_plain = spans.len() == 1
        && spans[0].start_ms == 0
        && spans[0].end_ms >= clip.duration_ms.saturating_sub(20)
        && spans[0].flash_in_ms == 0
        && spans[0].flash_out_ms == 0;
    if whole_plain {
        return ",eq=saturation=0.55:contrast=1.06:brightness=0.02,colorbalance=rs=0.06:gs=0.02:bs=-0.05:rm=0.04:bm=-0.04,vignette=angle=PI/4".to_string();
    }
    let en = spans
        .iter()
        .map(|sp| {
            format!(
                "between(t,{:.3},{:.3})",
                sp.start_ms as f64 / 1000.0,
                sp.end_ms as f64 / 1000.0
            )
        })
        .collect::<Vec<_>>()
        .join("+");
    let mut parts = vec![
        format!("eq=saturation=0.55:contrast=1.06:brightness=0.02:enable='{en}'"),
        format!("colorbalance=rs=0.06:gs=0.02:bs=-0.05:rm=0.04:bm=-0.04:enable='{en}'"),
        format!("vignette=angle=PI/4:enable='{en}'"),
    ];
    for sp in &spans {
        if sp.flash_in_ms > 0 {
            let s = sp.start_ms as f64 / 1000.0;
            let fi = (sp.flash_in_ms as f64 / 1000.0).max(0.05);
            let e = (s + fi).min(sp.end_ms as f64 / 1000.0);
            let d = e - s;
            if d > 0.01 {
                parts.push(format!(
                    "eq=brightness='0.65*(1-(t-{s:.3})/{d:.3})':saturation='1-0.85*(1-(t-{s:.3})/{d:.3})':enable='between(t,{s:.3},{e:.3})'"
                ));
            }
        }
        if sp.flash_out_ms > 0 {
            let e = sp.end_ms as f64 / 1000.0;
            let fo = (sp.flash_out_ms as f64 / 1000.0).max(0.05);
            let s = (e - fo).max(sp.start_ms as f64 / 1000.0);
            let d = e - s;
            if d > 0.01 {
                parts.push(format!(
                    "eq=brightness='0.60*((t-{s:.3})/{d:.3})':saturation='1-0.80*((t-{s:.3})/{d:.3})':enable='between(t,{s:.3},{e:.3})'"
                ));
            }
        }
    }
    format!(",{}", parts.join(","))
}

pub fn build_seam_transition_filter(ordered_clips: &[TrackClip], idx: usize, dur_s: f64) -> String {
    let mut parts: Vec<String> = Vec::new();
    if idx + 1 < ordered_clips.len() && super::ffmpeg::clip_gap_ms(ordered_clips, idx + 1) == 0 {
        if let Some(t) = ordered_clips[idx + 1].transition.as_deref() {
            if t == "fadewhite" || t == "fade" {
                let default_ms = if t == "fadewhite" { 300 } else { 250 };
                let trans_ms = ordered_clips[idx + 1]
                    .transition_duration_ms
                    .unwrap_or(default_ms)
                    .clamp(100, 1200);
                let half_s = (trans_ms as f64 / 2000.0).min(dur_s * 0.4);
                if half_s >= 0.02 {
                    let color = if t == "fadewhite" { "white" } else { "black" };
                    let st = (dur_s - half_s).max(0.0);
                    parts.push(format!("fade=t=out:st={st:.3}:d={half_s:.3}:color={color}"));
                }
            }
        }
    }
    if idx > 0 && super::ffmpeg::clip_gap_ms(ordered_clips, idx) == 0 {
        if let Some(t) = ordered_clips[idx].transition.as_deref() {
            if t == "fadewhite" || t == "fade" {
                let default_ms = if t == "fadewhite" { 300 } else { 250 };
                let trans_ms = ordered_clips[idx]
                    .transition_duration_ms
                    .unwrap_or(default_ms)
                    .clamp(100, 1200);
                let half_s = (trans_ms as f64 / 2000.0).min(dur_s * 0.4);
                if half_s >= 0.02 {
                    let color = if t == "fadewhite" { "white" } else { "black" };
                    parts.push(format!("fade=t=in:st=0:d={half_s:.3}:color={color}"));
                }
            }
        }
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!(",{}", parts.join(","))
    }
}

pub fn build_flashback_audio_filter(clip: &TrackClip) -> String {
    let spans = super::model::normalize_flashback_spans(clip);
    if spans.is_empty() {
        return String::new();
    }
    let whole = spans.len() == 1
        && spans[0].start_ms == 0
        && spans[0].end_ms >= clip.duration_ms.saturating_sub(20);
    if whole {
        return ",highpass=f=220,lowpass=f=3600,equalizer=f=900:t=q:w=1.1:g=-2.5".to_string();
    }
    let en = spans
        .iter()
        .map(|sp| {
            format!(
                "between(t,{:.3},{:.3})",
                sp.start_ms as f64 / 1000.0,
                sp.end_ms as f64 / 1000.0
            )
        })
        .collect::<Vec<_>>()
        .join("+");
    format!(
        ",highpass=f=220:enable='{en}',lowpass=f=3600:enable='{en}',equalizer=f=900:t=q:w=1.1:g=-2.5:enable='{en}'"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sampling_test_clip() -> TrackClip {
        TrackClip {
            clip_id: "sample".into(),
            media_id: "source".into(),
            label: "时钟".into(),
            start_ms: 205017,
            duration_ms: 2879,
            source_in_ms: 213250,
            speed: 3167. / 2879.,
            volume: 1.,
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
        }
    }

    #[test]
    fn flashback_and_seam_transition_filters_and_ffmpeg_render() {
        use crate::editor_core::model::{
            apply_cloud_flashback_and_transitions, CloudClipRef, CloudFlashbackPlan, FlashbackSpan,
        };
        let mut c0 = sampling_test_clip();
        c0.clip_id = "c0".into();
        c0.start_ms = 0;
        c0.duration_ms = 2000;
        c0.source_in_ms = 0;
        c0.speed = 1.0;
        c0.cloud_ref = Some(CloudClipRef {
            episode_id: 1,
            episode_number: 1,
            draft_id: "d0".into(),
            take_id: "t0".into(),
            scene_position: 0,
            position: 0,
            ..Default::default()
        });

        let mut c1 = c0.clone();
        c1.clip_id = "c1".into();
        c1.start_ms = 2000;
        c1.duration_ms = 3000;
        c1.cloud_ref.as_mut().unwrap().draft_id = "d1".into();
        c1.cloud_ref.as_mut().unwrap().scene_position = 1;

        let mut c2 = c0.clone();
        c2.clip_id = "c2".into();
        c2.start_ms = 5000;
        c2.duration_ms = 2000;
        c2.cloud_ref.as_mut().unwrap().draft_id = "d2".into();
        c2.cloud_ref.as_mut().unwrap().scene_position = 1;

        let mut clips = vec![c0, c1, c2];
        let plans = vec![
            None,
            Some(CloudFlashbackPlan {
                mode: "full".into(),
                spans: vec![[0.0, 1.0]],
                starts_in_flashback: true,
                ends_in_flashback: true,
            }),
            None,
        ];
        apply_cloud_flashback_and_transitions(&mut clips, &plans, &[2000, 3000, 2000]);
        assert_eq!(clips[0].visual_effect, None);
        assert_eq!(clips[1].visual_effect.as_deref(), Some("flashback"));
        assert_eq!(clips[1].transition.as_deref(), Some("fadewhite"));
        assert_eq!(clips[1].transition_duration_ms, Some(300));
        assert_eq!(clips[2].transition.as_deref(), Some("fadewhite"));
        assert_eq!(clips[2].transition_duration_ms, Some(200));

        let f0 = build_seam_transition_filter(&clips, 0, 2.0);
        assert!(f0.contains("fade=t=out:") && f0.contains("color=white"));
        let f1_seam = build_seam_transition_filter(&clips, 1, 3.0);
        assert!(f1_seam.contains("fade=t=in:st=0:") && f1_seam.contains("fade=t=out:"));
        let f1_fb = build_flashback_video_filter(&clips[1]);
        assert!(f1_fb.contains("eq=saturation=0.55") && f1_fb.contains("vignette=angle=PI/4"));
        let f1_af = build_flashback_audio_filter(&clips[1]);
        assert!(f1_af.contains("highpass=f=220") && f1_af.contains("lowpass=f=3600"));

        let mut partial = clips[1].clone();
        partial.flashback_spans = Some(vec![FlashbackSpan {
            start_ms: 400,
            end_ms: 1800,
            flash_in_ms: 300,
            flash_out_ms: 200,
        }]);
        let p_vf = build_flashback_video_filter(&partial);
        assert!(p_vf.contains("enable='between(t,0.400,1.800)'"));
        assert!(p_vf.contains("brightness='0.65*(1-(t-0.400)"));
        assert!(p_vf.contains("brightness='0.60*((t-1.600)"));

        if let Ok(tools) = super::super::ffmpeg::resolve_ffmpeg_tools() {
            let vf = format!("format=yuv420p{f1_fb}{f1_seam},format=yuv420p");
            let status = std::process::Command::new(&tools.ffmpeg_bin)
                .args([
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "color=c=0x2266cc:s=160x90:r=24:d=3",
                    "-vf",
                    &vf,
                    "-f",
                    "null",
                    "-",
                ])
                .status()
                .expect("spawn ffmpeg");
            assert!(status.success(), "ffmpeg flashback+fadewhite filter failed: {vf}");

            let af = format!("aformat=sample_fmts=fltp:channel_layouts=stereo{f1_af}");
            let a_status = std::process::Command::new(&tools.ffmpeg_bin)
                .args([
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=frequency=440:sample_rate=48000:duration=2",
                    "-af",
                    &af,
                    "-f",
                    "null",
                    "-",
                ])
                .status()
                .expect("spawn ffmpeg audio");
            assert!(a_status.success(), "ffmpeg flashback audio filter failed: {af}");

            // Verify partial flashback audio filter with enable='between(...)' in real FFmpeg
            let p_af = format!(
                "aformat=sample_fmts=fltp:channel_layouts=stereo{}",
                build_flashback_audio_filter(&partial)
            );
            let pa_status = std::process::Command::new(&tools.ffmpeg_bin)
                .args([
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=frequency=440:sample_rate=48000:duration=2",
                    "-af",
                    &p_af,
                    "-f",
                    "null",
                    "-",
                ])
                .status()
                .expect("spawn ffmpeg partial audio");
            assert!(pa_status.success(), "ffmpeg partial flashback audio filter failed: {p_af}");
        }
    }

    #[test]
    fn shift_spans_sync_seam_cropped_i0_and_gap_skip_transitions() {
        use crate::editor_core::model::{
            apply_cloud_flashback_and_transitions_with_prev, shift_flashback_spans,
            CloudFlashbackPlan, FlashbackSpan,
        };

        // 1. Constant-speed shift_flashback_spans (left-extend, right-extend, left-trim, right-trim)
        let mut base = sampling_test_clip();
        base.start_ms = 0;
        base.duration_ms = 4000;
        base.source_in_ms = 1000;
        base.speed = 1.0;
        base.visual_effect = Some("flashback".into());
        base.flashback_spans = Some(vec![FlashbackSpan {
            start_ms: 1000,
            end_ms: 3000,
            flash_in_ms: 300,
            flash_out_ms: 200,
        }]);
        let (ve_le, sp_le) = shift_flashback_spans(&base, -1000, 5000);
        assert_eq!(ve_le.as_deref(), Some("flashback"));
        assert_eq!(
            sp_le.unwrap(),
            vec![FlashbackSpan { start_ms: 2000, end_ms: 4000, flash_in_ms: 300, flash_out_ms: 200 }]
        );
        let (ve_re, sp_re) = shift_flashback_spans(&base, 0, 5500);
        assert_eq!(ve_re.as_deref(), Some("flashback"));
        assert_eq!(
            sp_re.unwrap(),
            vec![FlashbackSpan { start_ms: 1000, end_ms: 3000, flash_in_ms: 300, flash_out_ms: 200 }]
        );
        let (ve_lt, sp_lt) = shift_flashback_spans(&base, 1500, 2500);
        assert_eq!(ve_lt.as_deref(), Some("flashback"));
        assert_eq!(
            sp_lt.unwrap(),
            vec![FlashbackSpan { start_ms: 0, end_ms: 1500, flash_in_ms: 0, flash_out_ms: 200 }]
        );
        let (ve_rt, sp_rt) = shift_flashback_spans(&base, 0, 2000);
        assert_eq!(ve_rt.as_deref(), Some("flashback"));
        assert_eq!(
            sp_rt.unwrap(),
            vec![FlashbackSpan { start_ms: 1000, end_ms: 2000, flash_in_ms: 300, flash_out_ms: 0 }]
        );

        // 2. Cropped i==0 promoted to full flashback keeps flash_in_ms pulse
        let mut head = base.clone();
        head.source_in_ms = 1000;
        head.duration_ms = 4000;
        head.visual_effect = None;
        head.flashback_spans = None;
        let mut head_vec = vec![head];
        let head_plan = vec![Some(CloudFlashbackPlan {
            mode: "partial".into(),
            spans: vec![[0.1, 0.9]],
            starts_in_flashback: false,
            ends_in_flashback: false,
        })];
        apply_cloud_flashback_and_transitions_with_prev(&mut head_vec, &head_plan, &[6000], None);
        assert_eq!(head_vec[0].visual_effect.as_deref(), Some("flashback"));
        assert_eq!(
            head_vec[0].flashback_spans.as_ref().unwrap()[0].flash_in_ms,
            300
        );

        // 3. Incremental sync seam: prev_tail ends in flashback -> first synced present clip gets fadewhite 200ms
        let mut prev_tail = base.clone();
        prev_tail.duration_ms = 3000;
        prev_tail.flashback_spans = None;
        let mut synced = base.clone();
        synced.clip_id = "sync_1".into();
        synced.start_ms = 3000;
        synced.duration_ms = 3000;
        synced.visual_effect = None;
        synced.flashback_spans = None;
        let mut synced_vec = vec![synced];
        apply_cloud_flashback_and_transitions_with_prev(
            &mut synced_vec,
            &[None],
            &[3000],
            Some(&prev_tail),
        );
        assert_eq!(synced_vec[0].transition.as_deref(), Some("fadewhite"));
        assert_eq!(synced_vec[0].transition_duration_ms, Some(200));

        // 4. Seam transition filter skips fades across a non-zero gap
        let mut g0 = base.clone();
        g0.start_ms = 0;
        g0.duration_ms = 2000;
        let mut g1 = base.clone();
        g1.clip_id = "g1".into();
        g1.start_ms = 2500;
        g1.duration_ms = 2000;
        g1.transition = Some("fadewhite".into());
        g1.transition_duration_ms = Some(300);
        let gapped = vec![g0, g1];
        assert_eq!(build_seam_transition_filter(&gapped, 0, 2.0), "");
        assert_eq!(build_seam_transition_filter(&gapped, 1, 2.0), "");
    }

    #[test]
    fn clip_transform_filter_matches_mirror_and_rotation() {
        let mut c = sampling_test_clip();
        assert_eq!(clip_transform_filter(&c), "");
        c.flip_horizontal = true;
        assert_eq!(clip_transform_filter(&c), ",hflip");
        c.rotation = 90;
        assert_eq!(clip_transform_filter(&c), ",hflip,transpose=1");
        c.flip_horizontal = false;
        c.rotation = 180;
        assert_eq!(clip_transform_filter(&c), ",hflip,vflip");
        c.rotation = 270;
        assert_eq!(clip_transform_filter(&c), ",transpose=2");
    }

    // 让每个输入像素记录帧号，逐帧比较真正经过 FFmpeg 滤镜的取样结果。
    fn sample_numbers(input: &str, sampling: &str, frames: usize) -> Vec<u8> {
        let tools = super::super::ffmpeg::resolve_ffmpeg_tools().unwrap();
        let out = make_command(&tools.ffmpeg_bin)
            .args([
                "-nostdin", "-v", "error", "-f", "lavfi", "-i",
                &format!("nullsrc=s=16x16:r=24,format=gray,geq=lum=N,{input}"),
                "-vf", &format!("{sampling},trim=end_frame={frames},crop=1:1:0:0"),
                "-fps_mode", "passthrough", "-f", "rawvideo", "pipe:1",
            ])
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        out.stdout
    }

    #[test]
    fn constant_speed_uses_the_actual_target_span_without_a_cloned_tail() {
        let clip = sampling_test_clip();
        let at = |ms: u64| (ms as f64 * 0.024).round() as u64;
        let previous = at(clip.start_ms - 500);
        let gap = at(clip.start_ms) - previous;
        let target = at(clip.end_ms()) - previous - gap;
        assert_eq!(target, 70);
        assert_eq!(at(clip.duration_ms), 69);
        let sampling = picture_sampling(&clip, 24., 24., target);
        let actual = sample_numbers("trim=end_frame=76", &sampling, target as usize);
        let expected: Vec<u8> = (0..target).map(|i| (i * 76 / target) as u8).collect();
        assert_eq!(actual, expected);
    }

    #[test]
    fn variable_rate_holds_are_preserved_and_normal_speed_is_unchanged() {
        let mut clip = sampling_test_clip();
        clip.source_in_ms = 0;
        clip.duration_ms = 250;
        clip.speed = 1.5;
        let sampling = picture_sampling(&clip, 24., 24., 6);
        assert_eq!(
            sample_numbers("trim=end_frame=6,setpts='if(lt(N,3),N,N+3)'", &sampling, 6),
            [0, 1, 2, 2, 3, 4]
        );
        assert!(!picture_sampling(&clip, 30., 24., 6).contains("round=up"));
        clip.speed = 1.;
        assert_eq!(picture_sampling(&clip, 24., 24., 6), "setpts=PTS-STARTPTS,fps=24.000");
    }

    fn mk_audio(fade_in_ms: u64, fade_out_ms: u64, gain_points: Vec<GainPoint>) -> AudioClip {
        AudioClip {
            clip_id: "ac_test".into(),
            track_id: "a3".into(),
            label: "test".into(),
            path: "/tmp/test.mp3".into(),
            start_ms: 0,
            duration_ms: 5000,
            source_in_ms: 0,
            source_duration_ms: 5000,
            speed: 1.0,
            volume: 1.0,
            muted: false,
            locked: false,
            fade_in_ms,
            fade_out_ms,
            gain_points,
            subtitle_cue_id: None,
            voice_name: None,
            provider: None,
            stem_origin: None,
            waveform_peaks: Vec::new(),
        }
    }

    #[test]
    fn automation_filter_handles_empty_fades_and_keyframes() {
        let plain = mk_audio(0, 0, Vec::new());
        assert_eq!(build_audio_automation_filter(&plain, 5.0), "");

        let fades_only = mk_audio(250, 500, Vec::new());
        let f_expr = build_audio_automation_filter(&fades_only, 5.0);
        assert!(f_expr.starts_with(",aeval=exprs='val(0)*("));
        assert!(f_expr.contains("clip(t/0.2500,0,1)"));
        assert!(f_expr.contains("clip((5.0000-t)/0.5000,0,1)"));
        assert!(f_expr.ends_with(":c=stereo"));

        let keyed = mk_audio(
            150,
            200,
            vec![
                GainPoint { time_ms: 2000, level: 1.2 },
                GainPoint { time_ms: 0, level: 0.6 },
                GainPoint { time_ms: 1000, level: 0.6 },
            ],
        );
        let k_expr = build_audio_automation_filter(&keyed, 3.0);
        assert!(k_expr.contains("0.6000+(0.6000)*clip((t-1.0000)/1.0000,0,1)"));
        assert!(k_expr.contains("clip(t/0.1500,0,1)"));
        assert!(k_expr.contains("clip((3.0000-t)/0.2000,0,1)"));
    }

    #[test]
    fn smooth_duck_filter_coalesces_adjacent_gaps_and_handles_zero_start() {
        assert_eq!(
            build_smooth_duck_filter(&[], 1.0, 0.2),
            "[acat]volume=1.000[aorig]"
        );

        let zero_and_close = build_smooth_duck_filter(&[(0, 1000), (1300, 2200), (4000, 5000)], 1.0, 0.2);
        // 0..1000 and 1300..2200 gap is 300ms <= 160+280 -> coalesced into 0..2200!
        assert!(zero_and_close.contains("clip((2.480-t)/0.280,0,1)"));
        // Second merged region 4000..5000 has 160ms attack starting at 3.840s and release to 5.280s.
        assert!(zero_and_close.contains("min(clip((t-3.840)/0.160,0,1),clip((5.280-t)/0.280,0,1))"));
        assert!(zero_and_close.ends_with(":eval=frame[aorig]"));
    }

    #[test]
    fn p1_render_time_jump_ending_and_extra_tracks_e2e() {
        let dir = tempfile::tempdir().unwrap();
        let tools = match super::super::ffmpeg::resolve_ffmpeg_tools() {
            Ok(t) => t,
            Err(_) => return,
        };
        let make_vid = |name: &str, color: &str| -> std::path::PathBuf {
            let p = dir.path().join(name);
            let st = make_command(&tools.ffmpeg_bin)
                .args([
                    "-y", "-hide_banner", "-v", "error",
                    "-f", "lavfi", "-i", &format!("color=c={color}:s=160x90:r=30:d=1.0"),
                    "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000:duration=1.0",
                    "-map", "0:v:0", "-map", "1:a:0",
                    "-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p",
                    "-c:a", "aac", "-ac", "2", "-ar", "48000", "-shortest",
                ])
                .arg(&p)
                .status()
                .unwrap();
            assert!(st.success());
            p
        };
        let v1 = make_vid("v1.mp4", "0x205090");
        let v2 = make_vid("v2.mp4", "0x804020");
        let a1 = probe_media(&tools, &v1).unwrap();
        let a2 = probe_media(&tools, &v2).unwrap();
        let mut proj = super::super::model::init_project_from_media_list(
            Some("P1Render".into()),
            vec![a1, a2],
        )
        .unwrap();
        let first_id = proj.tracks[0].clips[0].clip_id.clone();
        proj.time_jumps.push(super::super::model::TimeJumpInsert {
            insert_id: "tj1".into(),
            after_clip_id: first_id,
            mode: "short_black_card".into(),
            black_duration_ms: 500,
            card_duration_ms: 800,
            time_text: "次日".into(),
            location_text: String::new(),
            dedupe_scene_card: true,
        });
        proj.ending_preset = Some(super::super::model::EpisodeEndingPreset {
            enabled: true,
            flash_duration_ms: 467,
            freeze_duration_ms: 800,
            ..Default::default()
        });
        let sfx = dir.path().join("sfx.wav");
        let st = make_command(&tools.ffmpeg_bin)
            .args([
                "-y", "-hide_banner", "-v", "error",
                "-f", "lavfi", "-i", "sine=frequency=520:sample_rate=48000:duration=0.4",
                "-c:a", "pcm_s16le", "-ac", "2", "-ar", "48000",
            ])
            .arg(&sfx)
            .status()
            .unwrap();
        assert!(st.success());
        proj.audio_clips.push(AudioClip {
            clip_id: "sfx_cue_1".into(),
            track_id: "a6".into(),
            label: "提示音".into(),
            path: sfx.display().to_string(),
            start_ms: 200,
            duration_ms: 400,
            source_in_ms: 0,
            source_duration_ms: 400,
            speed: 1.0,
            volume: 0.6,
            muted: false,
            locked: false,
            fade_in_ms: 20,
            fade_out_ms: 40,
            gain_points: Vec::new(),
            subtitle_cue_id: None,
            voice_name: None,
            provider: None,
            stem_origin: Some("library".into()),
            waveform_peaks: Vec::new(),
        });
        let out = dir.path().join("out.mp4");
        let report = render_project_mp4(&tools, &mut proj, &out, dir.path(), None).unwrap();
        assert!(out.is_file());
        let expected = proj.rendered_total_duration_ms();
        assert!(
            report.decoded_duration_ms.abs_diff(expected) <= 400,
            "decoded={} expected={}",
            report.decoded_duration_ms,
            expected
        );
    }

    #[test]
    fn p3a_audio_finish_pre_mix_render_e2e() {
        let dir = tempfile::tempdir().unwrap();
        let tools = match super::super::ffmpeg::resolve_ffmpeg_tools() {
            Ok(t) => t,
            Err(_) => return,
        };
        let src = dir.path().join("speech_like.mp4");
        let amb = dir.path().join("amb_room.wav");
        let st_src = make_command(&tools.ffmpeg_bin)
            .args([
                "-y", "-hide_banner", "-v", "error",
                "-f", "lavfi", "-i", "color=c=0x182838:s=160x90:r=30:d=1.6",
                "-f", "lavfi", "-i", "sine=frequency=320:sample_rate=48000:duration=1.6",
                "-af", "volume=0.35",
                "-map", "0:v:0", "-map", "1:a:0",
                "-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p",
                "-c:a", "aac", "-ac", "2", "-ar", "48000", "-shortest",
            ])
            .arg(&src)
            .status()
            .unwrap();
        assert!(st_src.success());
        let st_amb = make_command(&tools.ffmpeg_bin)
            .args([
                "-y", "-hide_banner", "-v", "error",
                "-f", "lavfi", "-i", "anoisesrc=color=pink:amplitude=0.05:sample_rate=48000:duration=1.6",
                "-c:a", "pcm_s16le", "-ac", "2", "-ar", "48000",
            ])
            .arg(&amb)
            .status()
            .unwrap();
        assert!(st_amb.success());

        let asset = probe_media(&tools, &src).unwrap();
        let mut proj = super::super::model::init_project_from_media_list(
            Some("P3aAudioFinish".into()),
            vec![asset],
        )
        .unwrap();
        proj.subtitles.push(super::super::model::SubtitleCue {
            cue_id: "sub_p3a".into(),
            start_ms: 100,
            end_ms: 1400,
            text: "测试对白精修".into(),
            role: "dialogue".into(),
            speaker: None,
            typo_hint: None,
        });
        proj.audio_clips.push(AudioClip {
            clip_id: "amb_p3a".into(),
            track_id: "a4".into(),
            label: "环境床".into(),
            path: amb.display().to_string(),
            start_ms: 0,
            duration_ms: 1600,
            source_in_ms: 0,
            source_duration_ms: 1600,
            speed: 1.0,
            volume: 0.25,
            muted: false,
            locked: false,
            fade_in_ms: 0,
            fade_out_ms: 0,
            gain_points: Vec::new(),
            subtitle_cue_id: None,
            voice_name: None,
            provider: None,
            stem_origin: Some("library".into()),
            waveform_peaks: Vec::new(),
        });

        let out_default = dir.path().join("out_default.mp4");
        let rep_default = render_project_mp4(&tools, &mut proj, &out_default, dir.path(), None).unwrap();
        assert!(out_default.is_file());
        assert!(rep_default.decoded_duration_ms > 1000);

        proj.audio_mix.audio_finish_preset = Some("gentle_denoise".into());
        proj.audio_mix.dialogue_space_filter = Some("phone".into());
        proj.audio_mix.ambient_bed_lpf_hz = Some(480);
        let out_polished = dir.path().join("out_polished.mp4");
        let rep_polished = render_project_mp4(&tools, &mut proj, &out_polished, dir.path(), None).unwrap();
        assert!(out_polished.is_file());
        assert!(rep_polished.decoded_duration_ms.abs_diff(rep_default.decoded_duration_ms) <= 150);
    }

    #[test]
    fn p3b_cinema_vocal_per_bus_dsp_render_e2e() {
        let dir = tempfile::tempdir().unwrap();
        let tools = match super::super::ffmpeg::resolve_ffmpeg_tools() {
            Ok(t) => t,
            Err(_) => return,
        };
        let src = dir.path().join("voc_src.mp4");
        let bgm = dir.path().join("bgm_bed.wav");
        let amb = dir.path().join("amb_room.wav");
        let st_src = make_command(&tools.ffmpeg_bin)
            .args([
                "-y", "-hide_banner", "-v", "error",
                "-f", "lavfi", "-i", "color=c=0x142230:s=160x90:r=30:d=1.6",
                "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000:duration=1.6",
                "-af", "volume=0.35",
                "-map", "0:v:0", "-map", "1:a:0",
                "-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p",
                "-c:a", "aac", "-ac", "2", "-ar", "48000", "-shortest",
            ])
            .arg(&src)
            .status()
            .unwrap();
        assert!(st_src.success());
        let st_bgm = make_command(&tools.ffmpeg_bin)
            .args([
                "-y", "-hide_banner", "-v", "error",
                "-f", "lavfi", "-i", "sine=frequency=1200:sample_rate=48000:duration=1.6",
                "-af", "volume=0.25",
                "-c:a", "pcm_s16le", "-ac", "2", "-ar", "48000",
            ])
            .arg(&bgm)
            .status()
            .unwrap();
        assert!(st_bgm.success());
        let st_amb = make_command(&tools.ffmpeg_bin)
            .args([
                "-y", "-hide_banner", "-v", "error",
                "-f", "lavfi", "-i", "anoisesrc=color=pink:amplitude=0.04:sample_rate=48000:duration=1.6",
                "-c:a", "pcm_s16le", "-ac", "2", "-ar", "48000",
            ])
            .arg(&amb)
            .status()
            .unwrap();
        assert!(st_amb.success());

        let asset = probe_media(&tools, &src).unwrap();
        let mut proj = super::super::model::init_project_from_media_list(
            Some("P3bCinemaVocal".into()),
            vec![asset],
        )
        .unwrap();
        proj.subtitles.push(super::super::model::SubtitleCue {
            cue_id: "sub_p3b".into(),
            start_ms: 100,
            end_ms: 1400,
            text: "测试影院人声母带".into(),
            role: "dialogue".into(),
            speaker: None,
            typo_hint: None,
        });
        for (cid, tid, path, vol) in [
            ("bgm_p3b", "a3", bgm.display().to_string(), 0.4),
            ("amb_p3b", "a4", amb.display().to_string(), 0.2),
        ] {
            proj.audio_clips.push(AudioClip {
                clip_id: cid.into(),
                track_id: tid.into(),
                label: cid.into(),
                path,
                start_ms: 0,
                duration_ms: 1600,
                source_in_ms: 0,
                source_duration_ms: 1600,
                speed: 1.0,
                volume: vol,
                muted: false,
                locked: false,
                fade_in_ms: 0,
                fade_out_ms: 0,
                gain_points: Vec::new(),
                subtitle_cue_id: None,
                voice_name: None,
                provider: None,
                stem_origin: Some("library".into()),
                waveform_peaks: Vec::new(),
            });
        }
        proj.audio_mix.audio_finish_preset = Some("cinema_vocal".into());
        let out = dir.path().join("out_p3b.mp4");
        let rep = render_project_mp4(&tools, &mut proj, &out, dir.path(), None).unwrap();
        assert!(out.is_file());
        assert!(rep.integrated_lufs.is_some());
        assert!(
            rep.decoded_duration_ms.abs_diff(proj.rendered_total_duration_ms()) <= 350,
            "decoded={} expected={}",
            rep.decoded_duration_ms,
            proj.rendered_total_duration_ms()
        );
    }

    #[test]
    fn export_security_policy_watermark_and_trace_metadata_e2e() {
        let Ok(tools) = super::super::ffmpeg::resolve_ffmpeg_tools() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("dark_src.mp4");
        let gen = make_command(&tools.ffmpeg_bin)
            .args([
                "-y", "-hide_banner", "-v", "error",
                "-f", "lavfi", "-i", "color=c=0x101010:s=720x1280:r=30:d=1",
                "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000:duration=1",
                "-af", "volume=0.2", "-ac", "2",
                "-shortest", "-c:v", "libx264", "-pix_fmt", "yuv420p", "-c:a", "aac",
            ])
            .arg(&src)
            .status()
            .unwrap();
        assert!(gen.success());
        let asset = probe_media(&tools, &src).unwrap();
        let proj = super::super::model::init_project_from_media_list(
            Some("WatermarkE2E".into()),
            vec![asset],
        )
        .unwrap();

        let probe_comment = |p: &Path| -> Option<String> {
            let out = make_command(&tools.ffprobe_bin)
                .args(["-v", "quiet", "-print_format", "json", "-show_format"])
                .arg(p)
                .output()
                .unwrap();
            assert!(out.status.success());
            let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
            v["format"]["tags"]["comment"]
                .as_str()
                .map(ToString::to_string)
        };

        let mean_top_right_luma = |p: &Path| -> f64 {
            let out = make_command(&tools.ffmpeg_bin)
                .args([
                    "-v", "error", "-i",
                ])
                .arg(p)
                .args([
                    "-vf", "crop=280:90:420:10,format=gray",
                    "-frames:v", "1", "-f", "rawvideo", "pipe:1",
                ])
                .output()
                .unwrap();
            assert!(out.status.success());
            assert!(!out.stdout.is_empty());
            let sum: u64 = out.stdout.iter().map(|&b| b as u64).sum();
            sum as f64 / out.stdout.len() as f64
        };

        // Case 1: Clean member
        let clean_out = dir.path().join("case1_clean.mp4");
        let clean_basis = dir.path().join("case1_basis.mov");
        compose_with_policy(
            &tools,
            &proj,
            &clean_out,
            &clean_basis,
            &dir.path().join("w1"),
            -16.0,
            true,
            super::super::entitlement::ExportSecurityPolicy {
                add_trial_watermark: false,
                trace_id: None,
            },
        )
        .unwrap();
        let c1_comment = probe_comment(&clean_out);
        assert!(
            !c1_comment.as_deref().unwrap_or("").contains("hm-tr-"),
            "clean comment unexpected: {c1_comment:?}"
        );
        let base_luma = mean_top_right_luma(&clean_out);

        // Case 2: Free commercial (no visible watermark, no trace_id)
        let free_out = dir.path().join("case2_free.mp4");
        let free_basis = dir.path().join("case2_basis.mov");
        compose_with_policy(
            &tools,
            &proj,
            &free_out,
            &free_basis,
            &dir.path().join("w2"),
            -16.0,
            true,
            super::super::entitlement::ExportSecurityPolicy {
                add_trial_watermark: true,
                trace_id: None,
            },
        )
        .unwrap();
        let c2_comment = probe_comment(&free_out);
        assert!(
            !c2_comment.as_deref().unwrap_or("").contains("hm-tr-"),
            "free comment unexpected: {c2_comment:?}"
        );
        let free_luma = mean_top_right_luma(&free_out);
        assert!(
            (free_luma - base_luma).abs() < 1.5,
            "expected NO visible trial watermark on free export: free_luma={free_luma:.2} base_luma={base_luma:.2}"
        );

        // Case 3: Tainted render.mp4 (no visible watermark, trace_id preserved)
        let taint_out = dir.path().join("case3_tainted.mp4");
        let taint_basis = dir.path().join("case3_basis.mov");
        let tid_render = "hm-tr-a1b2c3d4e5f60708";
        compose_with_policy(
            &tools,
            &proj,
            &taint_out,
            &taint_basis,
            &dir.path().join("w3"),
            -16.0,
            true,
            super::super::entitlement::ExportSecurityPolicy {
                add_trial_watermark: true,
                trace_id: Some(tid_render.into()),
            },
        )
        .unwrap();
        assert_eq!(probe_comment(&taint_out).as_deref(), Some(tid_render));
        let taint_luma = mean_top_right_luma(&taint_out);
        assert!(
            (taint_luma - base_luma).abs() < 1.5,
            "expected NO visible trial watermark on tainted render.mp4: taint_luma={taint_luma:.2} base_luma={base_luma:.2}"
        );

        // Case 4: Tainted post_finish Stage 5 (no visible watermark, trace_id preserved)
        let pf_out = dir.path().join("case4_post_finish.mp4");
        let tid_pf = "hm-tr-8877665544332211";
        burn_text_layers_with_policy(
            &tools,
            &proj,
            &clean_out,
            &pf_out,
            &dir.path().join("w4"),
            30.0,
            super::super::entitlement::ExportSecurityPolicy {
                add_trial_watermark: true,
                trace_id: Some(tid_pf.into()),
            },
        )
        .unwrap();
        assert_eq!(probe_comment(&pf_out).as_deref(), Some(tid_pf));
        let pf_luma = mean_top_right_luma(&pf_out);
        assert!(
            (pf_luma - base_luma).abs() < 1.5,
            "expected NO visible trial watermark on post_finish burn: pf_luma={pf_luma:.2} base_luma={base_luma:.2}"
        );
        println!(
            "[E2E-PASS] luma base={base_luma:.2} free={free_luma:.2} taint_render={taint_luma:.2} taint_post_finish={pf_luma:.2}"
        );
    }

    #[test]
    fn cinematic_time_jump_overlay_uses_vertical_scene_plaque() {
        let tj = super::super::model::TimeJumpInsert {
            insert_id: "tj_cine".into(),
            after_clip_id: "c1".into(),
            mode: "cinematic_title_card".into(),
            black_duration_ms: 2960,
            card_duration_ms: 2960,
            time_text: "三年前 · 冬夜".into(),
            location_text: "镇北王府密室".into(),
            dedupe_scene_card: true,
        };
        let ov = build_time_jump_overlay(&tj, 1000, 3960).unwrap();
        assert_eq!(ov.anchor, super::super::model::NineGridAnchor::MiddleLeft);
        assert_eq!(ov.text, "镇北王府密室");
        let design = ov.design.as_ref().unwrap();
        assert_eq!(design.theme_overrides.orientation.as_deref(), Some("vertical"));
        assert_eq!(design.fields.get("time_label").map(String::as_str), Some("三年前 · 冬夜"));
        let frame = Frame {
            width: 1280,
            height: 720,
            platform_safe_zone: "standard".into(),
            packaging: Default::default(),
        };
        let layer = artwork::card(&frame, &ov, false).unwrap();
        assert!(layer.image.height > layer.image.width);
    }

    #[test]
    fn two_pass_loudnorm_filter_uses_linear_tp_28_and_skips_silence() {
        let silent = build_two_pass_loudnorm_filter(-16.0, None);
        assert_eq!(silent, "acopy");

        let stats = LoudnormStats {
            input_i: -18.5,
            input_tp: -2.1,
            input_lra: 7.4,
            input_thresh: -29.0,
            target_offset: 0.4,
        };
        let f = build_two_pass_loudnorm_filter(-16.0, Some(stats));
        assert!(f.contains("TP=-2.8"));
        assert!(f.contains("linear=true"));
        assert!(f.contains("measured_I=-18.50"));

        let parsed = parse_loudnorm_stats(
            r#"[Parsed_loudnorm] {"input_i":"-18.50","input_tp":"-2.10","input_lra":"7.40","input_thresh":"-29.00","target_offset":"0.40"}"#,
        )
        .unwrap();
        assert_eq!(parsed.input_i, -18.5);
        assert!(parse_loudnorm_stats(r#"{"input_i":"-inf","input_tp":"-inf","input_lra":"0","input_thresh":"-70","target_offset":"0"}"#).is_none());
    }
}
