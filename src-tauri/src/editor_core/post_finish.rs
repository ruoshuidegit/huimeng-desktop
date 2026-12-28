//! 桌面端可选 30 fps 离线精修管线：无字母版 → 切点隔离降噪/补帧/细节增强 → 后置烧字 → 质检签收 `verified.json`。
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::ffmpeg::{make_command, probe_media, FfmpegTools};
use super::model::{EditorError, ProjectFile};
use super::render;
use super::shot_qc::{
    audit_subtitle_cut_boundaries, summarize_triage, Issue, PlannedPictureSpan, TriageSummary,
};
use super::shot_sound;

fn default_target_fps() -> f64 {
    30.0
}
fn default_denoise_strength() -> f32 {
    1.2
}
fn default_interpolate_mode() -> String {
    "mci".into()
}
fn default_sharpen_amount() -> f32 {
    0.35
}
fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct PostFinishConfig {
    #[serde(default = "default_target_fps")]
    pub target_fps: f64,
    #[serde(default = "default_denoise_strength")]
    pub denoise_strength: f32,
    #[serde(default = "default_interpolate_mode")]
    pub interpolate_mode: String,
    #[serde(default = "default_sharpen_amount")]
    pub sharpen_amount: f32,
    #[serde(default = "default_true")]
    pub write_verified_json: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_lufs: Option<f64>,
}

impl Default for PostFinishConfig {
    fn default() -> Self {
        Self {
            target_fps: default_target_fps(),
            denoise_strength: default_denoise_strength(),
            interpolate_mode: default_interpolate_mode(),
            sharpen_amount: default_sharpen_amount(),
            write_verified_json: true,
            target_lufs: None,
        }
    }
}

impl PostFinishConfig {
    pub fn validate(&self) -> Result<(), EditorError> {
        if !(24.0..=60.0).contains(&self.target_fps) || !self.target_fps.is_finite() {
            return Err(EditorError::invalid_input("目标精修帧率应在 24 至 60 fps 之间"));
        }
        if !matches!(self.interpolate_mode.as_str(), "mci" | "blend" | "fps") {
            return Err(EditorError::invalid_input("补帧模式仅支持 mci / blend / fps"));
        }
        if !(0.0..=6.0).contains(&self.denoise_strength) || !self.denoise_strength.is_finite() {
            return Err(EditorError::invalid_input("降噪强度应在 0 至 6 之间"));
        }
        if !(0.0..=1.5).contains(&self.sharpen_amount) || !self.sharpen_amount.is_finite() {
            return Err(EditorError::invalid_input("锐化强度应在 0 至 1.5 之间"));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct FinishSegmentPlan {
    pub index: usize,
    pub start_ms: u64,
    pub end_ms: u64,
    /// `"clip"`（允许切点隔离降噪/补帧/锐化）| `"planned_black"` | `"planned_freeze"`（严禁插帧融合）
    pub kind: String,
    pub allow_interpolate: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clip_id: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VerifiedReport {
    pub schema_version: u32,
    pub project_id: String,
    pub output_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_json_path: Option<String>,
    pub target_fps: f64,
    pub actual_fps: f64,
    pub width: u32,
    pub height: u32,
    pub decoded_duration_ms: u64,
    pub expected_duration_ms: u64,
    pub segment_count: usize,
    pub interpolated_segments: usize,
    pub frozen_or_black_segments: usize,
    pub cut_isolation_enforced: bool,
    pub interpolate_mode_used: String,
    pub encoder_used: String,
    pub planned_picture_spans: Vec<PlannedPictureSpan>,
    pub subtitle_boundary_issues: Vec<Issue>,
    pub mono_phase_warnings: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quiet_hf_hiss_p10_dbfs: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hf_hiss_warning: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub music_audit: Option<serde_json::Value>,
    pub triage_summary: TriageSummary,
    pub passed: bool,
    pub stages_completed: Vec<String>,
}

/// 按主轨切点、跳时纯黑插入与片尾定格严格隔离渲染段，绝不允许跨切点运动补偿或定格插帧。
pub fn plan_cut_isolated_segments(project: &ProjectFile) -> Vec<FinishSegmentPlan> {
    let Some(track) = project.primary_video_track() else {
        return Vec::new();
    };
    let mut ordered = track.clips.clone();
    ordered.sort_by_key(|c| c.start_ms);
    if ordered.is_empty() {
        return Vec::new();
    }

    let fps = if project.fps > 1.0 { project.fps } else { 30.0 };
    let resolved_jumps = project.resolved_time_jumps();
    let mut jump_after = std::collections::HashMap::new();
    for (idx, tj) in resolved_jumps {
        if idx + 1 < ordered.len() {
            let gap = ordered[idx + 1]
                .start_ms
                .saturating_sub(ordered[idx].end_ms());
            if gap < tj.black_duration_ms {
                let b_frames = ((tj.black_duration_ms as f64) * fps / 1000.0)
                    .round()
                    .max(1.0) as u64;
                let b_ms = (b_frames as f64 * 1000.0 / fps).round() as u64;
                jump_after.insert(idx, b_ms);
            }
        }
    }

    let mut segments = Vec::new();
    let frame_at = |ms: u64| ((ms as f64) * fps / 1000.0).round() as u64;
    let ms_of_frame = |f: u64| (f as f64 * 1000.0 / fps).round() as u64;
    let mut cursor_frames = 0u64;
    let mut raw_cursor = 0u64;
    for (idx, clip) in ordered.iter().enumerate() {
        if clip.start_ms > raw_cursor {
            let gap_frames = frame_at(clip.start_ms).saturating_sub(frame_at(raw_cursor)).max(1);
            let s_ms = ms_of_frame(cursor_frames);
            cursor_frames = cursor_frames.saturating_add(gap_frames);
            segments.push(FinishSegmentPlan {
                index: segments.len(),
                start_ms: s_ms,
                end_ms: ms_of_frame(cursor_frames),
                kind: "planned_black".into(),
                allow_interpolate: false,
                clip_id: None,
            });
        }
        let dur_frames = frame_at(clip.end_ms()).saturating_sub(frame_at(clip.start_ms)).max(1);
        let s_ms = ms_of_frame(cursor_frames);
        cursor_frames = cursor_frames.saturating_add(dur_frames);
        segments.push(FinishSegmentPlan {
            index: segments.len(),
            start_ms: s_ms,
            end_ms: ms_of_frame(cursor_frames),
            kind: "clip".into(),
            allow_interpolate: true,
            clip_id: Some(clip.clip_id.clone()),
        });
        raw_cursor = clip.end_ms().max(raw_cursor);

        if let Some(&b_ms) = jump_after.get(&idx) {
            if b_ms > 0 {
                let b_frames = ((b_ms as f64) * fps / 1000.0).round().max(1.0) as u64;
                let s_ms = ms_of_frame(cursor_frames);
                cursor_frames = cursor_frames.saturating_add(b_frames);
                segments.push(FinishSegmentPlan {
                    index: segments.len(),
                    start_ms: s_ms,
                    end_ms: ms_of_frame(cursor_frames),
                    kind: "planned_black".into(),
                    allow_interpolate: false,
                    clip_id: None,
                });
            }
        }
    }

    if let Some(ep) = project.ending_preset.as_ref().filter(|e| e.enabled) {
        let freeze_frames = ((ep.freeze_duration_ms.clamp(200, 3000) as f64) * fps / 1000.0)
            .round()
            .max(1.0) as u64;
        let s_ms = ms_of_frame(cursor_frames);
        cursor_frames = cursor_frames.saturating_add(freeze_frames);
        segments.push(FinishSegmentPlan {
            index: segments.len(),
            start_ms: s_ms,
            end_ms: ms_of_frame(cursor_frames),
            kind: "planned_freeze".into(),
            allow_interpolate: false,
            clip_id: None,
        });
    }
    segments
}

pub fn build_segment_finish_filter(
    seg: &FinishSegmentPlan,
    config: &PostFinishConfig,
    idx: usize,
) -> String {
    let s = seg.start_ms as f64 / 1000.0;
    let e = seg.end_ms as f64 / 1000.0;
    let fps = config.target_fps;
    let mut chain = vec![format!("trim=start={s:.6}:end={e:.6}"), "setpts=PTS-STARTPTS".into()];

    if seg.allow_interpolate {
        if config.denoise_strength > 0.01 {
            let luma = config.denoise_strength.clamp(0.0, 6.0);
            let chroma = (luma * 0.75).max(0.0);
            let l_tmp = (luma * 1.5).max(0.0);
            let c_tmp = (luma * 1.1).max(0.0);
            chain.push(format!("hqdn3d={luma:.2}:{chroma:.2}:{l_tmp:.2}:{c_tmp:.2}"));
        }
        match config.interpolate_mode.as_str() {
            "mci" => chain.push(format!(
                "minterpolate=fps={fps:.3}:mi_mode=mci:mc_mode=aobmc:me_mode=bidir:vsbmc=1"
            )),
            "blend" => chain.push(format!("minterpolate=fps={fps:.3}:mi_mode=blend")),
            _ => chain.push(format!("fps={fps:.3}")),
        }
        if config.sharpen_amount > 0.01 {
            let amt = config.sharpen_amount.clamp(0.0, 1.5);
            chain.push(format!("unsharp=5:5:{amt:.2}:5:5:0.0"));
        }
        chain.push("format=yuv420p".into());
    } else {
        // 黑场与定格严格禁止运动补偿、降噪与锐化。
        chain.push(format!("fps={fps:.3}"));
        chain.push("format=yuv420p".into());
    }

    format!("[fin_s{idx}]{}[fin_o{idx}]", chain.join(","))
}

pub fn build_finish_filter_graph(
    segments: &[FinishSegmentPlan],
    config: &PostFinishConfig,
) -> String {
    let n = segments.len();
    let split_labels: String = (0..n).map(|i| format!("[fin_s{i}]")).collect();
    let mut parts = vec![format!("[0:v]split={n}{split_labels}")];
    let mut concat_labels = String::new();
    for (i, seg) in segments.iter().enumerate() {
        parts.push(build_segment_finish_filter(seg, config, i));
        concat_labels.push_str(&format!("[fin_o{i}]"));
    }
    parts.push(format!(
        "{concat_labels}concat=n={n}:v=1:a=0,setpts=N/({:.3}*TB),format=yuv420p[vfin]",
        config.target_fps
    ));
    parts.join(";\n")
}

/// 运行完整离线精修流程：无字母版 -> 切点隔离补帧增强 -> 后置烧字 -> `shot_qc` 验收与 `verified.json`。
pub fn run_post_finish(
    tools: &FfmpegTools,
    project: &ProjectFile,
    output_path: &Path,
    work_dir: &Path,
    config: &PostFinishConfig,
) -> Result<VerifiedReport, EditorError> {
    config.validate()?;
    let segments = plan_cut_isolated_segments(project);
    if segments.is_empty() {
        return Err(EditorError::invalid_input("当前视频轨道为空，无法执行离线精修"));
    }

    let clean_out = dunce::simplified(output_path).to_path_buf();
    if let Some(parent) = clean_out.parent() {
        fs::create_dir_all(parent)
            .map_err(|err| EditorError::io_error(format!("创建精修输出目录失败: {err}")))?;
    }
    let stage_temp = tempfile::Builder::new()
        .prefix("post_finish_")
        .tempdir_in(work_dir)
        .map_err(|err| EditorError::io_error(format!("创建精修临时目录失败: {err}")))?;
    let stage_dir = stage_temp.path().to_path_buf();

    let target_lufs = config.target_lufs.unwrap_or(project.target_lufs);
    let clean_master = stage_dir.join("clean_master.mp4");
    let basis = stage_dir.join("clean_basis.mov");
    let enhanced_path = stage_dir.join("enhanced_master.mp4");
    let mut stages_completed = Vec::new();

    // Stage 1: 导出无字母版（保留黑场、片尾光效/定格与完整混音）
    render::compose_with_options(
        tools,
        project,
        &clean_master,
        &basis,
        &stage_dir,
        target_lufs,
        false,
    )?;
    stages_completed.push("clean_master".into());

    // Stage 2–4: 切点隔离降噪 / 30 fps 补帧 / 边缘保护细节增强（如宿主机 FFmpeg 不支持补帧滤镜则降级 fps）
    let mut interpolate_mode_used = config.interpolate_mode.clone();
    let mut encoder_used = tools.encoder.clone();
    let run_finish = |mode: &str, enc: &str| -> Result<(), String> {
        let mut eff_cfg = config.clone();
        eff_cfg.interpolate_mode = mode.into();
        let graph = build_finish_filter_graph(&segments, &eff_cfg);
        let script_path = stage_dir.join("post_finish_filter.txt");
        fs::write(&script_path, &graph).map_err(|e| e.to_string())?;
        let mut cmd = make_command(&tools.ffmpeg_bin);
        cmd.args(["-y", "-hide_banner", "-loglevel", "error", "-i"])
            .arg(&clean_master)
            .arg(super::ffmpeg::filter_complex_script_flag(&tools.ffmpeg_bin))
            .arg(&script_path)
            .args(["-map", "[vfin]", "-map", "0:a?", "-c:a", "copy"]);
        cmd.args(render::build_encoder_args_for_resolution(enc, project.width, project.height));
        cmd.args(["-movflags", "+faststart"]).arg(&enhanced_path);
        let out = cmd.output().map_err(|e| e.to_string())?;
        if out.status.success() {
            Ok(())
        } else {
            Err(String::from_utf8_lossy(&out.stderr).to_string())
        }
    };

    let finish_attempt = run_finish(&interpolate_mode_used, &encoder_used).or_else(|err1| {
        if encoder_used != "libx264" {
            encoder_used = "libx264".into();
            if run_finish(&interpolate_mode_used, &encoder_used).is_ok() {
                return Ok(());
            }
        }
        if interpolate_mode_used != "fps" {
            interpolate_mode_used = "fps".into();
            run_finish(&interpolate_mode_used, &encoder_used)
        } else {
            Err(err1)
        }
    });
    if let Err(err) = finish_attempt {
        return Err(EditorError::io_error(format!("切点隔离精修失败: {err}")));
    }
    stages_completed.push("cut_isolated_finish".into());

    // Stage 5: 后置烧录字幕、人物卡、跳时牌与试用水印
    let burn_encoder = render::burn_text_layers_onto_video(
        tools,
        project,
        &enhanced_path,
        &clean_out,
        &stage_dir,
        config.target_fps,
    )?;
    if burn_encoder != "copy" {
        encoder_used = burn_encoder;
    }
    stages_completed.push("post_text_burn".into());

    // Stage 6: 验收与写入 verified.json
    let probed = probe_media(tools, &clean_out)?;
    let expected_duration_ms = project.rendered_total_duration_ms();
    let tolerance_ms = 350 + (segments.len().saturating_sub(1) as u64) * 100;
    let duration_ok = probed.duration_ms.abs_diff(expected_duration_ms) <= tolerance_ms;
    let fps_ok = (probed.fps - config.target_fps).abs() <= 0.6;
    let subtitle_boundary_issues = audit_subtitle_cut_boundaries(project);
    let audio_qc = if probed.has_audio {
        shot_sound::scan_file_audio_qc(tools, &clean_out)
    } else {
        shot_sound::AudioQcScan::default()
    };
    let mono_phase_warnings = audio_qc.mono_phase_warnings;
    let quiet_hf_hiss_p10_dbfs = audio_qc.quiet_hf_hiss_p10_dbfs;
    let hf_hiss_warning = audio_qc.hf_hiss_warning;
    let mut all_issues = subtitle_boundary_issues.clone();
    for warn in &mono_phase_warnings {
        all_issues.push(Issue::new("mono_phase_cancellation", 0, probed.duration_ms, warn.clone(), false));
    }
    if let Some(ref warn) = hf_hiss_warning {
        all_issues.push(Issue::new("quiet_hf_hiss", 0, probed.duration_ms, warn.clone(), false));
    }
    let triage_summary = summarize_triage(&all_issues);
    let has_cut_error = subtitle_boundary_issues
        .iter()
        .any(|i| i.kind == "word_boundary_cut");
    let passed = duration_ok && fps_ok && !has_cut_error && triage_summary.major_reshoot_count == 0;
    stages_completed.push("qc_verify".into());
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
    if music_audit.is_some() {
        stages_completed.push("music_audit".into());
    }

    let interpolated_segments = segments.iter().filter(|s| s.allow_interpolate).count();
    let frozen_or_black_segments = segments.len().saturating_sub(interpolated_segments);
    let verified_json_path = if config.write_verified_json {
        let stem = clean_out
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("output");
        let sidecar = clean_out
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(format!("{stem}.verified.json"));
        Some(sidecar.display().to_string())
    } else {
        None
    };

    let report = VerifiedReport {
        schema_version: 1,
        project_id: project.project_id.clone(),
        output_path: clean_out.display().to_string(),
        verified_json_path: verified_json_path.clone(),
        target_fps: config.target_fps,
        actual_fps: (probed.fps * 100.0).round() / 100.0,
        width: probed.width,
        height: probed.height,
        decoded_duration_ms: probed.duration_ms,
        expected_duration_ms,
        segment_count: segments.len(),
        interpolated_segments,
        frozen_or_black_segments,
        cut_isolation_enforced: true,
        interpolate_mode_used,
        encoder_used,
        planned_picture_spans: project.planned_picture_spans(),
        subtitle_boundary_issues,
        mono_phase_warnings,
        quiet_hf_hiss_p10_dbfs,
        hf_hiss_warning,
        music_audit,
        triage_summary,
        passed,
        stages_completed,
    };

    if let Some(ref json_path) = verified_json_path {
        let data = serde_json::to_vec_pretty(&report)
            .map_err(|e| EditorError::io_error(format!("序列化 verified.json 失败: {e}")))?;
        fs::write(json_path, data)
            .map_err(|e| EditorError::io_error(format!("写入 verified.json 失败: {e}")))?;
    }

    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::editor_core::{
        ffmpeg::resolve_ffmpeg_tools,
        model::{
            init_project_from_media, EpisodeEndingPreset, SubtitleCue, TimeJumpInsert, TrackClip,
        },
    };

    #[test]
    fn cut_isolation_never_interpolates_black_or_freeze_segments() {
        let mut p = init_project_from_media(
            None,
            crate::editor_core::model::MediaAsset {
                media_id: "m1".into(),
                path: "unused.mp4".into(),
                duration_ms: 2000,
                width: 320,
                height: 180,
                fps: 24.0,
                has_audio: true,
                size_bytes: 0,
                sha256_prefix: "x".into(),
                preview: None,
            },
        );
        p.tracks[0].clips = vec![
            TrackClip {
                clip_id: "c1".into(),
                media_id: "m1".into(),
                label: "镜1".into(),
                start_ms: 0,
                duration_ms: 1000,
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
            },
            TrackClip {
                clip_id: "c2".into(),
                media_id: "m1".into(),
                label: "镜2".into(),
                start_ms: 1000,
                duration_ms: 1000,
                source_in_ms: 1000,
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
            },
        ];
        p.time_jumps.push(TimeJumpInsert {
            insert_id: "tj1".into(),
            after_clip_id: "c1".into(),
            mode: "short_black_card".into(),
            black_duration_ms: 500,
            card_duration_ms: 1200,
            time_text: "次日".into(),
            location_text: String::new(),
            dedupe_scene_card: true,
        });
        p.ending_preset = Some(EpisodeEndingPreset {
            enabled: true,
            flash_duration_ms: 467,
            flash_color: "#FFF4DC".into(),
            flash_peak_opacity: 0.85,
            freeze_duration_ms: 800,
            ending_sfx_path: None,
            ending_sfx_offset_ms: -244,
            ending_sfx_fade_out_ms: 238,
            ending_sfx_gain_db: 0.0,
        });

        let segs = plan_cut_isolated_segments(&p);
        assert_eq!(segs.len(), 4);
        assert_eq!(segs[0].kind, "clip");
        assert!(segs[0].allow_interpolate);
        assert_eq!(segs[1].kind, "planned_black");
        assert!(!segs[1].allow_interpolate);
        assert_eq!(segs[2].kind, "clip");
        assert!(segs[2].allow_interpolate);
        assert_eq!(segs[3].kind, "planned_freeze");
        assert!(!segs[3].allow_interpolate);

        let cfg = PostFinishConfig {
            target_fps: 30.0,
            interpolate_mode: "mci".into(),
            ..Default::default()
        };
        let graph = build_finish_filter_graph(&segs, &cfg);
        assert!(graph.contains("split=4"));
        let lines: Vec<&str> = graph.lines().collect();
        assert!(lines[1].contains("minterpolate") && lines[1].contains("hqdn3d") && lines[1].contains("unsharp"));
        assert!(!lines[2].contains("minterpolate") && !lines[2].contains("hqdn3d") && !lines[2].contains("unsharp"));
        assert!(lines[3].contains("minterpolate"));
        assert!(!lines[4].contains("minterpolate") && !lines[4].contains("hqdn3d"));
    }

    #[test]
    fn post_finish_end_to_end_produces_30fps_mp4_and_verified_json() {
        let Ok(tools) = resolve_ffmpeg_tools() else {
            return;
        };
        let temp = tempfile::Builder::new()
            .prefix("hm-post-finish-test-")
            .tempdir()
            .unwrap();
        let src_mp4 = temp.path().join("src_24fps.mp4");
        let status = make_command(&tools.ffmpeg_bin)
            .args([
                "-y", "-hide_banner", "-v", "error",
                "-f", "lavfi", "-i", "color=c=navy:s=160x90:r=24:d=1.6",
                "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000:duration=1.6",
                "-map", "0:v:0", "-map", "1:a:0",
                "-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p", "-r", "24",
                "-c:a", "aac", "-ac", "2", "-ar", "48000", "-shortest",
            ])
            .arg(&src_mp4)
            .status()
            .unwrap();
        assert!(status.success());

        let asset = probe_media(&tools, &src_mp4).unwrap();
        let mut p = init_project_from_media(Some("精修测试".into()), asset.clone());
        p.tracks[0].clips = vec![
            TrackClip {
                clip_id: "c1".into(),
                media_id: asset.media_id.clone(),
                label: "镜头一".into(),
                start_ms: 0,
                duration_ms: 800,
                source_in_ms: 0,
                speed: 1.0,
                volume: 0.7,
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
            },
            TrackClip {
                clip_id: "c2".into(),
                media_id: asset.media_id,
                label: "镜头二".into(),
                start_ms: 800,
                duration_ms: 800,
                source_in_ms: 800,
                speed: 1.0,
                volume: 0.7,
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
            },
        ];
        p.time_jumps.push(TimeJumpInsert {
            insert_id: "tj1".into(),
            after_clip_id: "c1".into(),
            mode: "short_black_card".into(),
            black_duration_ms: 500,
            card_duration_ms: 800,
            time_text: "次日".into(),
            location_text: String::new(),
            dedupe_scene_card: true,
        });
        p.ending_preset = Some(EpisodeEndingPreset {
            enabled: true,
            flash_duration_ms: 300,
            flash_color: "#FFF4DC".into(),
            flash_peak_opacity: 0.85,
            freeze_duration_ms: 500,
            ending_sfx_path: None,
            ending_sfx_offset_ms: -200,
            ending_sfx_fade_out_ms: 180,
            ending_sfx_gain_db: 0.0,
        });
        p.subtitles.push(SubtitleCue {
            cue_id: "s1".into(),
            start_ms: 100,
            end_ms: 700,
            text: "精修测试字幕".into(),
            role: "dialogue".into(),
            speaker: None,
            typo_hint: None,
        });

        let out_mp4 = temp.path().join("finished.mp4");
        let cfg = PostFinishConfig {
            target_fps: 30.0,
            denoise_strength: 1.0,
            interpolate_mode: "blend".into(),
            sharpen_amount: 0.3,
            write_verified_json: true,
            target_lufs: None,
        };
        let report = run_post_finish(&tools, &p, &out_mp4, temp.path(), &cfg).unwrap();
        assert!(out_mp4.is_file());
        assert!(report.passed, "report={report:?}");
        assert!(report.cut_isolation_enforced);
        assert_eq!(report.segment_count, 4);
        assert_eq!(report.interpolated_segments, 2);
        assert_eq!(report.frozen_or_black_segments, 2);
        assert!((report.actual_fps - 30.0).abs() <= 0.6, "actual_fps={}", report.actual_fps);
        assert!(!report.planned_picture_spans.is_empty());
        let sidecar = Path::new(report.verified_json_path.as_ref().unwrap());
        assert!(sidecar.is_file());
    }
}
