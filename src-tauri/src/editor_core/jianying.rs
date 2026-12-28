use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use chrono::Utc;
use serde_json::json;

use super::{artwork, styles::{self, Frame}};
use super::model::{
    stable_uuid, EditorError, JianyingExportReport, ProjectFile, TrackClip,
};

const JIANYING_PATH_PLACEHOLDER: &str = "##_draftpath_placeholder_0E685133-18CE-45ED-8CB8-2904A212EC80_##";

/// Detect local Jianying Pro draft folder on macOS / Windows.
pub fn detect_jianying_draft_root() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        let home = dirs::home_dir()?;
        let p = home
            .join("Movies")
            .join("JianyingPro")
            .join("User Data")
            .join("Projects")
            .join("com.lveditor.draft");
        return Some(p);
    }
    #[cfg(target_os = "windows")]
    {
        if let Some(local_app_data) = dirs::data_local_dir() {
            return Some(
                local_app_data
                    .join("JianyingPro")
                    .join("User Data")
                    .join("Projects")
                    .join("com.lveditor.draft"),
            );
        }
        return None;
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        None
    }
}

fn hex_to_float_rgb(hex: &str) -> [f64; 3] {
    let raw = hex.trim().trim_start_matches('#');
    if raw.len() == 6 && raw.is_ascii() {
        if let (Ok(r), Ok(g), Ok(b)) = (
            u8::from_str_radix(&raw[0..2], 16),
            u8::from_str_radix(&raw[2..4], 16),
            u8::from_str_radix(&raw[4..6], 16),
        ) {
            return [
                (r as f64 / 255.0 * 10000.0).round() / 10000.0,
                (g as f64 / 255.0 * 10000.0).round() / 10000.0,
                (b as f64 / 255.0 * 10000.0).round() / 10000.0,
            ];
        }
    }
    [1.0, 1.0, 1.0]
}

fn text_run(range: [usize;2], color: &str, bold: bool, size: f64, edge: &str, stroke: f32) -> serde_json::Value {
    json!({
        "fill": {"alpha":1.0, "content":{"render_type":"solid", "solid":{"alpha":1.0, "color":hex_to_float_rgb(color)}}},
        "range":range, "size":size, "bold":bold, "italic":false, "underline":false,
        "strokes":[{"content":{"solid":{"alpha":1.0,"color":hex_to_float_rgb(edge)}}, "width":stroke}]
    })
}

fn editable_card(ov: &super::model::OverlayItem, cfg: &styles::Config, portrait: bool) -> String {
    let field = |name: &str| ov.design.as_ref().and_then(|d|d.fields.get(name)).map_or("",|s|s.trim());
    let factor = cfg.slots[&ov.slot_type].scale as f64 * 8.0 / 36.0 * if portrait {1.22} else {1.0};
    let p = &cfg.palette;
    let mut content = String::new();
    let mut styles = vec![];
    let mut add = |text:&str, size:f64, color:&str, bold:bool| {
        if text.is_empty() {return;}
        if !content.is_empty() {content.push('\n');}
        let start = content.chars().count();
        content.push_str(text);
        styles.push(text_run([start,content.chars().count()], color, bold, size*factor, &p.shadow_color,0.032));
    };
    let title_size = match ov.slot_type.as_str() {
        "character_intro" => {add(field("badge"),21.,&p.secondary_color,false);49.},
        "plot_caption" => {add(field("time_label"),23.,&p.secondary_color,false);41.},
        "chapter_card" => {add(field("episode_label"),26.,&p.border_color,false);68.},
        _ => 54.,
    };
    add(&ov.text,title_size,&p.primary_color,cfg.typography.title_font.ends_with("_bold"));
    add(field(if ov.slot_type=="callout_badge" {"subtext"} else {"subtitle"}),26.,&p.secondary_color,cfg.typography.body_font.ends_with("_bold"));
    json!({"text":content,"styles":styles}).to_string()
}

// 同一时间展示的多个包装必须分轨，否则剪映会裁短重叠片段。
fn push_layers(tracks: &mut Vec<serde_json::Value>, id: &str, kind: &str, segments: &[serde_json::Value]) {
    let mut lanes: Vec<(u64, Vec<&serde_json::Value>)> = vec![];
    let mut ordered = segments.iter().collect::<Vec<_>>();
    ordered.sort_by_key(|s|s["target_timerange"]["start"].as_u64());
    for seg in ordered {
        let range=&seg["target_timerange"];
        let start=range["start"].as_u64().unwrap_or_default();
        let end=start.saturating_add(range["duration"].as_u64().unwrap_or_default());
        if let Some(lane)=lanes.iter_mut().find(|l|l.0<=start) {
            lane.0=end; lane.1.push(seg);
        } else {lanes.push((end,vec![seg]));}
    }
    for (i,(_,items)) in lanes.into_iter().enumerate(){
        tracks.push(json!({"id": stable_uuid(id,&format!("jy:track:overlays:{i}")),
            "type":kind,"attribute":0,"flag":0,"segments":items}));
    }
}

fn canvas_px_to_jianying_transform(
    x_px: i32,
    y_px: i32,
    box_w: i32,
    box_h: i32,
    canvas_w: u32,
    canvas_h: u32,
) -> serde_json::Value {
    let cx = (x_px as f64 + box_w as f64 / 2.0) / canvas_w.max(1) as f64;
    let cy = (y_px as f64 + box_h as f64 / 2.0) / canvas_h.max(1) as f64;
    let norm_x = ((cx * 2.0 - 1.0) * 10000.0).round() / 10000.0;
    let norm_y = ((1.0 - cy * 2.0) * 10000.0).round() / 10000.0;
    json!({
        "x": norm_x.clamp(-0.85, 0.85),
        "y": norm_y.clamp(-0.85, 0.85)
    })
}

fn sanitize_folder_name(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' || c as u32 >= 0x4e00 {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('_');
    if trimmed.is_empty() {
        "HuimengDraft".to_string()
    } else {
        trimmed.chars().take(40).collect()
    }
}

// 剪映按帧装配主轨。将每个绝对边界取到和本机成片相同的帧，再相减得到片长。
// 避免剪映分别向上量化毫秒切点，产生上一镜重复一帧、下一镜提前或延迟的现象。
fn frame_us(ms: u64, fps: f64) -> u64 {
    let frame = (ms as f64 * fps / 1000.).round();
    (frame * 1_000_000. / fps).round() as u64
}

fn source_us(ms: u64, fps: f64) -> u64 {
    let exact = ms.saturating_mul(1000);
    if !(1.0..=240.0).contains(&fps) { return exact; }
    // 原生变速从入点向下取源帧，分数微秒向上编码，不能让 4159.999992 读成上一帧。
    let frame = (ms as f64 * fps / 1000.).round();
    let candidate = (frame * 1_000_000. / fps).ceil() as u64;
    if candidate.abs_diff(exact) <= 500 { candidate } else { exact }
}

pub(crate) fn write_solid_black_png(path: &Path, width: u32, height: u32) -> Result<(), EditorError> {
    let w = width.max(2);
    let h = height.max(2);
    let data = vec![0u8; (w * h * 3) as usize];
    let file = fs::File::create(path)
        .map_err(|err| EditorError::io_error(format!("创建黑场 PNG 失败: {err}")))?;
    let mut encoder = png::Encoder::new(file, w, h);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder
        .write_header()
        .map_err(|err| EditorError::io_error(format!("写入黑场 PNG 头失败: {err}")))?;
    writer
        .write_image_data(&data)
        .map_err(|err| EditorError::io_error(format!("写入黑场 PNG 像素失败: {err}")))?;
    Ok(())
}

/// Export the current timeline as an editable Jianying Pro draft directory.
/// Always creates a fresh timestamped folder and never overwrites an existing draft.
pub fn export_jianying_draft(
    project: &mut ProjectFile,
    write_local: bool,
    custom_out_dir: Option<&Path>,
) -> Result<JianyingExportReport, EditorError> {
    export_with_styles(project, write_local, custom_out_dir, false)
}

pub fn export_with_styles(
    project: &mut ProjectFile,
    write_local: bool,
    custom_out_dir: Option<&Path>,
    graphic: bool,
) -> Result<JianyingExportReport, EditorError> {
    let frame = Frame::from(&*project);
    frame.validate()?;
    let video_track = project
        .primary_video_track()
        .ok_or_else(|| EditorError::invalid_input("当前工程没有主视频轨"))?
        .clone();
    if video_track.clips.is_empty() {
        return Err(EditorError::invalid_input("当前视频轨道为空，无法导出剪映草稿"));
    }

    let base_root = if let Some(dir) = custom_out_dir {
        dir.to_path_buf()
    } else if write_local {
        detect_jianying_draft_root().ok_or_else(|| {
            EditorError::not_found("未能自动定位本机剪映草稿目录，请使用 --out-dir 指定目标路径")
        })?
    } else {
        super::model::editor_data_root()?.join("exports").join("jianying")
    };

    fs::create_dir_all(&base_root)
        .map_err(|err| EditorError::io_error(format!("创建剪映草稿根目录失败: {err}")))?;

    // 长片取材需要时间。剪映会在发现新目录时立即扫描，所以先在同一磁盘暂存，
    // 媒体、草稿正文和元数据三者就绪后，再让客户端一次看到完整工程。
    let parent = if write_local && custom_out_dir.is_none() {
        base_root.parent().unwrap_or(&base_root)
    } else {
        base_root.as_path()
    };
    let staged = tempfile::Builder::new().prefix(".hm-jy-stage-").tempdir_in(parent)
        .map_err(|_| EditorError::io_error("无法准备剪映草稿，请检查存储空间与目录权限"))?;
    let draft_dir = staged.path();
    let video_res_dir = draft_dir.join("Resources").join("video");
    fs::create_dir_all(&video_res_dir)
        .map_err(|err| EditorError::io_error(format!("创建草稿资源目录失败: {err}")))?;
    let audio_res_dir = draft_dir.join("Resources").join("audio");
    fs::create_dir_all(&audio_res_dir)
        .map_err(|err| EditorError::io_error(format!("创建音频资源目录失败: {err}")))?;

    let mut ordered_clips: Vec<TrackClip> = video_track.clips.clone();
    ordered_clips.sort_by_key(|c| c.start_ms);

    let mut videos = Vec::new();
    let mut audios = Vec::new();
    let mut speeds = Vec::new();
    let mut texts = Vec::new();
    let mut video_segments = Vec::new();
    let mut dub_segments = Vec::new();
    let mut bgm_segments = Vec::new();
    let mut ambient_segments = Vec::new();
    let mut sfx_action_segments = Vec::new();
    let mut sfx_cue_segments = Vec::new();
    let mut text_segments = Vec::new();
    let mut overlay_segments = Vec::new();

    let mut arc_by_media: HashMap<String, (String, String)> = HashMap::new();
    let mut arc_by_audio: HashMap<String, String> = HashMap::new();
    let mut total_bytes: u64 = 0;
    let mut cursor_us: u64 = 0;

    // 剪映会按整帧分别截断每个变速片段的声音，原生保调还会丢掉片尾采样。
    // 连续原声轨沿用慧梦 A1 的采样时钟。视频按片段保留素材和速度控件，避免两份声音叠加。
    let needs_stem = ordered_clips.len() > 1 && ordered_clips.iter().any(|clip| {
        clip.media_id.starts_with("speed_") || (clip.speed != 1. && clip.source_used_ms() >= 100)
    });
    let original_path = audio_res_dir.join("original.wav");
    let mut speed_tools = if needs_stem {
        Some(super::ffmpeg::resolve_ffmpeg_tools()?)
    } else {
        None
    };
    let (a1_muted, a1_vol, _) = super::model::effective_audio_track_state(project, "a1");
    let continuous_audio = if a1_muted {
        false
    } else {
        match &speed_tools {
            Some(tools) => super::stems::render_original_wav(tools, project, &original_path)?,
            None => false,
        }
    };
    let fps = if project.fps > 1.0 { project.fps } else { 30.0 };
    let resolved_jumps = project.resolved_time_jumps();
    let mut jump_black_after: HashMap<usize, (u64, u64, super::model::TimeJumpInsert)> = HashMap::new();
    let mut inserted_shifts_ms: Vec<(u64, u64)> = Vec::new();
    for (j_idx, tj) in &resolved_jumps {
        if *j_idx + 1 >= ordered_clips.len() {
            continue;
        }
        let gap = ordered_clips[*j_idx + 1].start_ms.saturating_sub(ordered_clips[*j_idx].end_ms());
        if gap < tj.black_duration_ms {
            let b_frames = ((tj.black_duration_ms as f64) * fps / 1000.0).round().max(1.0) as u64;
            let b_ms = (b_frames as f64 * 1000.0 / fps).round() as u64;
            jump_black_after.insert(*j_idx, (b_frames, b_ms, tj.clone()));
            inserted_shifts_ms.push((ordered_clips[*j_idx].end_ms(), b_ms));
        }
    }
    let shift_ms = |ms: u64| -> u64 {
        let mut extra = 0u64;
        for &(cut_ms, add_ms) in &inserted_shifts_ms {
            if ms >= cut_ms {
                extra = extra.saturating_add(add_ms);
            }
        }
        ms.saturating_add(extra)
    };
    let mut insert_shift_us: u64 = 0;
    for (idx, clip) in ordered_clips.iter().enumerate() {
        let asset = project
            .find_media(&clip.media_id)
            .ok_or_else(|| EditorError::not_found(format!("缺少源媒体 {}", clip.media_id)))?;
        let mut source_in_us = source_us(clip.source_in_ms, asset.fps);
        let source_out_us = source_us(clip.source_in_ms.saturating_add(clip.source_used_ms()), asset.fps);
        let source_used_us = source_out_us.saturating_sub(source_in_us);

        // 剪映对非零入点的片段（包括原速）可能重复首帧。交付独立、从零起的原速取材，
        // 倍速仍写进剪映速度控件，避免二次变速。原片和慧梦时间线均不被改写。
        let prepared;
        let staging;
        let asset = if clip.source_in_ms > 0 && clip.source_used_ms() >= 100 {
            if speed_tools.is_none() {
                speed_tools = Some(super::ffmpeg::resolve_ffmpeg_tools()?);
            }
            staging = tempfile::Builder::new().prefix("hm-edit-segment-").tempdir()
                .map_err(|_| EditorError::io_error("无法创建剪映取材临时目录"))?;
            let length = clip.source_used_ms();
            prepared = super::speed_media::render_curve(
                speed_tools.as_ref().unwrap(), asset, clip.source_in_ms, &[(0, 1.), (length, 1.)],
                length, asset.fps, false, staging.path(),
            )?;
            source_in_us = 0;
            &prepared
        } else {
            asset
        };
        let src_path = Path::new(&asset.path);
        if !src_path.is_file() {
            return Err(EditorError::not_found(format!("源视频不存在: {}", asset.path)));
        }

        let (material_id, arcname) = if let Some(found) = arc_by_media.get(&asset.media_id) {
            found.clone()
        } else {
            let ext = src_path
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or("mp4");
            let name = format!("clip_{}.{}", arc_by_media.len() + 1, ext);
            let dst = video_res_dir.join(&name);
            fs::copy(src_path, &dst)
                .map_err(|err| EditorError::io_error(format!("复制视频素材到草稿失败: {err}")))?;
            total_bytes += fs::metadata(&dst).map(|m| m.len()).unwrap_or(asset.size_bytes);
            let mat_id = stable_uuid(&project.project_id, &format!("jy:vmat:{name}"));
            let placeholder_path = format!("{JIANYING_PATH_PLACEHOLDER}/Resources/video/{name}");
            videos.push(json!({
                "id": mat_id,
                "material_name": name,
                "path": placeholder_path,
                "type": "video",
                "width": asset.width,
                "height": asset.height,
                "duration": source_us(asset.duration_ms, asset.fps),
                "has_audio": asset.has_audio,
                "crop": {
                    "lower_left_x": 0.0, "lower_left_y": 1.0,
                    "lower_right_x": 1.0, "lower_right_y": 1.0,
                    "upper_left_x": 0.0, "upper_left_y": 0.0,
                    "upper_right_x": 1.0, "upper_right_y": 0.0
                }
            }));
            arc_by_media.insert(asset.media_id.clone(), (mat_id.clone(), name.clone()));
            (mat_id, name)
        };

        let _ = arcname;
        let start_us = frame_us(clip.start_ms, fps).saturating_add(insert_shift_us);
        let end_us = frame_us(clip.end_ms(), fps).saturating_add(insert_shift_us);
        let duration_us = end_us.saturating_sub(start_us);
        if start_us < cursor_us || duration_us == 0 || source_used_us == 0 {
            return Err(EditorError::invalid_input("主轨存在重叠或不足一帧的片段，请核对切点后导出"));
        }
        // 原速及已生成的曲线素材保留音调与速度，恒速镜头按实际取材范围反推速度。
        let (source_used_us, speed) = if clip.speed == 1. {
            // 已插帧的中间片覆盖到末帧。按目标帧长度读取，不能在片尾过早终止。
            let available = source_us(asset.duration_ms, asset.fps).saturating_sub(source_in_us);
            let span = if asset.media_id.starts_with("speed_") { duration_us } else { source_used_us.min(duration_us) };
            (span.min(available), 1.)
        } else {
            (source_used_us, source_used_us as f64 / duration_us as f64)
        };
        cursor_us = end_us;

        let speed_id = stable_uuid(&project.project_id, &format!("jy:speed:{}:{}", clip.clip_id, idx));
        speeds.push(json!({
            "id": speed_id,
            "mode": 0,
            "speed": speed,
            "type": "speed"
        }));

        let vol = if continuous_audio || clip.muted || a1_muted {
            0.0
        } else {
            (clip.volume * video_track.volume * a1_vol).clamp(0.0, 5.0)
        };

        video_segments.push(json!({
            "id": stable_uuid(&project.project_id, &format!("jy:vseg:{}:{}", clip.clip_id, idx)),
            "material_id": material_id,
            "extra_material_refs": [speed_id],
            "source_timerange": {"start": source_in_us, "duration": source_used_us},
            "target_timerange": {"start": start_us, "duration": duration_us},
            "speed": speed,
            "volume": vol,
            "visible": true,
            "track_render_index": 0,
            "clip": {
                "scale": {"x": 1.0, "y": 1.0},
                "rotation": (clip.rotation % 360) as f64,
                "flip": {"horizontal": clip.flip_horizontal, "vertical": false},
                "transform": {"x": 0.0, "y": 0.0}
            }
        }));

        if let Some((b_frames, _b_ms, _tj)) = jump_black_after.get(&idx) {
            let b_us = (*b_frames as f64 * 1_000_000.0 / fps).round() as u64;
            let b_name = format!("black_{idx}.png");
            let b_path = video_res_dir.join(&b_name);
            write_solid_black_png(&b_path, frame.width, frame.height)?;
            total_bytes += fs::metadata(&b_path).map(|m| m.len()).unwrap_or(0);
            let b_mat_id = stable_uuid(&project.project_id, &format!("jy:vmat:black:{idx}"));
            let b_speed_id = stable_uuid(&project.project_id, &format!("jy:speed:black:{idx}"));
            videos.push(json!({
                "id": b_mat_id,
                "material_name": b_name,
                "path": format!("{JIANYING_PATH_PLACEHOLDER}/Resources/video/{b_name}"),
                "type": "photo",
                "width": frame.width,
                "height": frame.height,
                "duration": b_us,
                "has_audio": false,
                "crop": {
                    "lower_left_x": 0.0, "lower_left_y": 1.0,
                    "lower_right_x": 1.0, "lower_right_y": 1.0,
                    "upper_left_x": 0.0, "upper_left_y": 0.0,
                    "upper_right_x": 1.0, "upper_right_y": 0.0
                }
            }));
            speeds.push(json!({"id": b_speed_id, "mode": 0, "speed": 1.0, "type": "speed"}));
            video_segments.push(json!({
                "id": stable_uuid(&project.project_id, &format!("jy:vseg:black:{idx}")),
                "material_id": b_mat_id,
                "extra_material_refs": [b_speed_id],
                "source_timerange": {"start": 0, "duration": b_us},
                "target_timerange": {"start": cursor_us, "duration": b_us},
                "speed": 1.0,
                "volume": 0.0,
                "visible": true,
                "track_render_index": 0
            }));
            cursor_us = cursor_us.saturating_add(b_us);
            insert_shift_us = insert_shift_us.saturating_add(b_us);
        }
    }

    let ending_freeze_start_us: Option<u64> =
        if let Some(ep) = project.ending_preset.as_ref().filter(|e| e.enabled && cursor_us > 0) {
            let freeze_start = cursor_us;
            let freeze_frames = ((ep.freeze_duration_ms.clamp(200, 3000) as f64) * fps / 1000.0)
                .round()
                .max(1.0);
            let freeze_us = (freeze_frames * 1_000_000.0 / fps).round() as u64;
        let f_name = "ending_freeze.png".to_string();
        let f_path = video_res_dir.join(&f_name);
        if let Some(last_clip) = ordered_clips.last() {
            if let Some(last_asset) = project.find_media(&last_clip.media_id) {
                let extract_ok = super::ffmpeg::resolve_ffmpeg_tools()
                    .ok()
                    .and_then(|tools| {
                        let at_s = last_clip
                            .source_in_ms
                            .saturating_add(last_clip.source_used_ms())
                            .saturating_sub(40) as f64
                            / 1000.0;
                        super::ffmpeg::make_command(&tools.ffmpeg_bin)
                            .args(["-y", "-ss", &format!("{at_s:.3}"), "-i", &last_asset.path, "-frames:v", "1"])
                            .arg(&f_path)
                            .output()
                            .ok()
                    })
                    .is_some_and(|o| o.status.success() && f_path.is_file());
                if !extract_ok {
                    write_solid_black_png(&f_path, frame.width, frame.height)?;
                }
            } else {
                write_solid_black_png(&f_path, frame.width, frame.height)?;
            }
        } else {
            write_solid_black_png(&f_path, frame.width, frame.height)?;
        }
        total_bytes += fs::metadata(&f_path).map(|m| m.len()).unwrap_or(0);
        let f_mat_id = stable_uuid(&project.project_id, "jy:vmat:ending_freeze");
        let f_speed_id = stable_uuid(&project.project_id, "jy:speed:ending_freeze");
        videos.push(json!({
            "id": f_mat_id,
            "material_name": f_name,
            "path": format!("{JIANYING_PATH_PLACEHOLDER}/Resources/video/{f_name}"),
            "type": "photo",
            "width": frame.width,
            "height": frame.height,
            "duration": freeze_us,
            "has_audio": false,
            "crop": {
                "lower_left_x": 0.0, "lower_left_y": 1.0,
                "lower_right_x": 1.0, "lower_right_y": 1.0,
                "upper_left_x": 0.0, "upper_left_y": 0.0,
                "upper_right_x": 1.0, "upper_right_y": 0.0
            }
        }));
        speeds.push(json!({"id": f_speed_id, "mode": 0, "speed": 1.0, "type": "speed"}));
        video_segments.push(json!({
            "id": stable_uuid(&project.project_id, "jy:vseg:ending_freeze"),
            "material_id": f_mat_id,
            "extra_material_refs": [f_speed_id],
            "source_timerange": {"start": 0, "duration": freeze_us},
            "target_timerange": {"start": cursor_us, "duration": freeze_us},
            "speed": 1.0,
            "volume": 0.0,
            "visible": true,
            "track_render_index": 0
        }));
        cursor_us = cursor_us.saturating_add(freeze_us);
        Some(freeze_start)
    } else {
        None
    };

    if frame.packaging.subtitle_enabled {
        let anchor_locked = frame.packaging.anchor_locked();
        let dlg_spec = frame.packaging.subtitle("dialogue")?;
        let (dlg_px, dlg_margin, _) = frame.metrics(&dlg_spec);
        let fixed_h = (dlg_px * 1.45).round() as i32;
        for cue in &project.subtitles {
            let Some((s_ms, e_ms)) = project.shift_interval_for_time_jumps(cue.start_ms, cue.end_ms) else {
                continue;
            };
            let spec=frame.packaging.subtitle(&cue.role)?;
            let (px,margin,limit)=frame.metrics(&spec);
            let size=(8.0*px.round()/(0.05*frame.width.min(frame.height) as f32)) as f64;
            let mut display_cue = cue.clone();
            display_cue.start_ms = s_ms;
            display_cue.end_ms = e_ms;
            display_cue.text = frame.packaging.apply_subtitle_display(&cue.text);
            for line in styles::pages(&display_cue,limit) {
                let end=frame_us(line.end_ms, fps).min(cursor_us);
                let start=frame_us(line.start_ms, fps);
                if end<=start {continue;}
                let idx=text_segments.len();
                let id=stable_uuid(&project.project_id,&format!("jy:tmat:{}:{idx}",cue.cue_id));
                let style=text_run([0,line.text.chars().count()],&spec.primary_color,spec.bold,size,&spec.outline_color,spec.outline_width/54.);
                let tf = if anchor_locked {
                    let mut locked_tf = canvas_px_to_jianying_transform(
                        0,
                        frame.height as i32 - dlg_margin as i32 - fixed_h,
                        frame.width as i32,
                        fixed_h,
                        frame.width,
                        frame.height,
                    );
                    locked_tf["x"] = json!(0.0);
                    locked_tf
                } else {
                    let height=(px*1.45).round() as i32;
                    canvas_px_to_jianying_transform(0, frame.height as i32-margin as i32-height,
                        frame.width as i32,height,frame.width,frame.height)
                };
                texts.push(json!({
                    "id":id,"type":"subtitle","content":json!({"text":line.text,"styles":[style]}).to_string(),
                    "font_size":size,"alignment":1,"line_feed":0,"check_flag":15,
                    "line_max_width": if frame.width<frame.height {0.82} else {0.90},
                    "text_color":spec.primary_color,"global_alpha":1.0
                }));
                text_segments.push(json!({
                    "id":stable_uuid(&project.project_id,&format!("jy:tseg:{idx}")),"material_id":id,
                    "extra_material_refs":[],"source_timerange":{"start":0,"duration":end-start},
                    "target_timerange":{"start":start,"duration":end-start},"visible":true,
                    "track_render_index":1,"clip":{"scale":{"x":1.0,"y":1.0},"rotation":0.0,"transform":tf}
                }));
            }
        }
    }

    let mut push_overlay = |idx_tag: String, ov: &super::model::OverlayItem, overlaps: bool| -> Result<(), EditorError> {
        let start=ov.start_ms.saturating_mul(1000);
        let end=ov.end_ms.saturating_mul(1000).min(cursor_us);
        if end<=start {return Ok(());}
        let layer=artwork::card(&frame,ov,overlaps)?;
        let (w,h)=(layer.image.width,layer.image.height);
        let transform=canvas_px_to_jianying_transform(layer.x,layer.y,w as i32,h as i32,frame.width,frame.height);
        let id=stable_uuid(&project.project_id,&format!("jy:ovmat:{}:{idx_tag}",ov.overlay_id));
        let mut refs=Vec::new();
        let mut scale=1.;
        if graphic {
            let name=format!("overlay-{idx_tag}.png");
            let path=draft_dir.join("Resources/overlay").join(&name);
            layer.image.save_png(&path)?;
            total_bytes+=fs::metadata(&path).map_err(|e|EditorError::io_error(e.to_string()))?.len();
            let speed=stable_uuid(&project.project_id,&format!("jy:ovspeed:{idx_tag}"));
            videos.push(json!({
                "id":id,"type":"photo","material_name":name,"width":w,"height":h,"duration":end-start,
                "path":format!("{JIANYING_PATH_PLACEHOLDER}/Resources/overlay/{name}"),"has_audio":false,
                "crop":{"lower_left_x":0.0,"lower_left_y":1.0,"lower_right_x":1.0,"lower_right_y":1.0,
                    "upper_left_x":0.0,"upper_left_y":0.0,"upper_right_x":1.0,"upper_right_y":0.0}
            }));
            speeds.push(json!({"id":speed,"mode":0,"speed":1.0}));
            refs.push(speed);
            scale=(w as f64/frame.width as f64).max(h as f64/frame.height as f64);
        } else {
            let cfg=project.packaging.card(ov)?;
            texts.push(json!({
                "id":id,"type":"text","content":editable_card(ov,&cfg,frame.width<frame.height),
                "text_color":cfg.palette.primary_color,"global_alpha":1.0,"check_flag":15,
                "font_size":10.0,"alignment":if matches!(ov.slot_type.as_str(),"chapter_card"|"callout_badge"){1}else{0}
            }));
        }
        overlay_segments.push(json!({
            "id":stable_uuid(&project.project_id,&format!("jy:ovseg:{}:{idx_tag}",ov.overlay_id)),
            "material_id":id,"extra_material_refs":refs,"speed":1.0,"volume":0.0,
            "source_timerange":{"start":0,"duration":end-start},"target_timerange":{"start":start,"duration":end-start},
            "visible":true,"track_render_index":2,"clip":{"scale":{"x":scale,"y":scale},"rotation":0.0,
                "flip":{"horizontal":false,"vertical":false},"transform":transform}
        }));
        Ok(())
    };
    for (idx, ov) in project.overlays.iter().enumerate() {
        let Some((ov_start, ov_end)) = project.shift_interval_for_time_jumps(ov.start_ms, ov.end_ms) else {
            continue;
        };
        let suppressed = jump_black_after.iter().any(|(i, (_b_frames, b_ms, tj))| {
            tj.dedupe_scene_card
                && ov.slot_type == "plot_caption"
                && {
                    let b_end = shift_ms(ordered_clips[*i].end_ms());
                    let b_start = b_end.saturating_sub(*b_ms);
                    ov_start >= b_start.saturating_sub(500) && ov_start <= b_end.saturating_add(500)
                }
        });
        if suppressed { continue; }
        let mut shifted_ov = ov.clone();
        shifted_ov.start_ms = ov_start;
        shifted_ov.end_ms = ov_end;
        let overlaps=project.subtitles.iter().any(|s|s.start_ms<ov.end_ms && s.end_ms>ov.start_ms);
        push_overlay(format!("{idx:04}"), &shifted_ov, overlaps)?;
    }
    for (i, (_b_frames, b_ms, tj)) in &jump_black_after {
        let b_end = shift_ms(ordered_clips[*i].end_ms());
        let b_start = b_end.saturating_sub(*b_ms);
        let (card_start, card_end) = if tj.mode == "cinematic_title_card" {
            (b_start, b_end)
        } else {
            (b_end, b_end.saturating_add(tj.card_duration_ms))
        };
        if let Some(card_ov) = super::render::build_time_jump_overlay(tj, card_start, card_end) {
            push_overlay(format!("tj-{i:04}"), &card_ov, false)?;
        }
    }

    let mut tracks = vec![json!({
        "id": stable_uuid(&project.project_id, "jy:track:video"),
        "type": "video",
        "attribute": 0,
        "flag": 0,
        "segments": video_segments
    })];
    if !text_segments.is_empty() {
        tracks.push(json!({
            "id": stable_uuid(&project.project_id, "jy:track:subtitles"),
            "type": "text",
            "attribute": 0,
            "flag": 0,
            "segments": text_segments
        }));
    }
    let ducking = if project.audio_mix.music_duck
        && !super::model::effective_audio_track_state(project, "a3").0
        && project.audio_clips.iter().any(|c| c.track_id == "a3" && !c.muted)
    {
        super::dialogue::Ducking::for_export(project, &super::ffmpeg::resolve_ffmpeg_tools()?)?
    } else {
        super::dialogue::Ducking::new(&project.audio_mix, vec![], 0)
    };
    let mut ordered_audio = project.audio_clips.clone();
    if project.audio_mix.bgm_seamless_non_overlap == Some(true) {
        super::automix::enforce_bgm_seamless_non_overlap(&mut ordered_audio, &project.audio_mix);
    }
    ordered_audio.sort_by_key(|c| (c.track_id.clone(), c.start_ms, c.clip_id.clone()));
    for (idx, aclip) in ordered_audio.iter().enumerate() {
        let Some((aligned_start_ms, aligned_end_ms)) =
            project.shift_interval_for_time_jumps(aclip.start_ms, aclip.end_ms())
        else {
            continue;
        };
        let aligned_dur_ms = aligned_end_ms.saturating_sub(aligned_start_ms);
        let mut shifted_aclip = aclip.clone();
        shifted_aclip.start_ms = aligned_start_ms;
        shifted_aclip.duration_ms = aligned_dur_ms;
        let start_us = aligned_start_ms.saturating_mul(1000);
        let duration_us = aligned_dur_ms.saturating_mul(1000).min(cursor_us.saturating_sub(start_us));
        if duration_us == 0 { continue; }
        let src_path = Path::new(&aclip.path);
        if !src_path.is_file() {
            return Err(EditorError::not_found(format!("音频素材不存在: {}", aclip.path)));
        }
        let canon = fs::canonicalize(src_path)
            .unwrap_or_else(|_| src_path.to_path_buf())
            .display()
            .to_string();
        let mat_id = if let Some(existing) = arc_by_audio.get(&canon) {
            existing.clone()
        } else {
            let ext = src_path.extension().and_then(|s| s.to_str()).unwrap_or("mp3");
            let name = format!("audio_{}.{}", arc_by_audio.len() + 1, ext);
            let dst = audio_res_dir.join(&name);
            fs::copy(src_path, &dst)
                .map_err(|err| EditorError::io_error(format!("复制音频素材到草稿失败: {err}")))?;
            total_bytes += fs::metadata(&dst).map(|m| m.len()).unwrap_or(0);
            let mid = stable_uuid(&project.project_id, &format!("jy:amat:{name}"));
            let placeholder_path = format!("{JIANYING_PATH_PLACEHOLDER}/Resources/audio/{name}");
            let src_dur_ms = if aclip.source_duration_ms > 0 {
                aclip.source_duration_ms
            } else {
                aclip.duration_ms
            };
            audios.push(json!({
                "id": mid,
                "name": name,
                "path": placeholder_path,
                "type": "music",
                "duration": src_dur_ms.max(100).saturating_mul(1000),
                "local_material_id": mid,
                "music_id": mid,
                "category_name": match aclip.track_id.as_str() {
                    "a3" => "bgm",
                    "a4" => "ambient",
                    "a5" => "sfx_action",
                    "a6" => "sfx_cue",
                    _ => "dub",
                }
            }));
            arc_by_audio.insert(canon, mid.clone());
            mid
        };

        let speed_id = stable_uuid(&project.project_id, &format!("jy:aspeed:{}:{}", aclip.clip_id, idx));
        speeds.push(json!({
            "id": speed_id,
            "mode": 0,
            "speed": aclip.speed,
            "type": "speed"
        }));
        let (track_muted, track_vol, _) = super::model::effective_audio_track_state(project, &aclip.track_id);
        let vol = if aclip.muted || track_muted {
            0.0
        } else {
            (aclip.volume * track_vol).clamp(0.0, 5.0)
        };
        let source_in_us = aclip.source_in_ms.saturating_mul(1000);
        let source_used_us = aclip.effective_source_duration_ms().saturating_mul(1000)
            .min((duration_us as f64 * aclip.speed).round() as u64);
        let seg = json!({
            "id": stable_uuid(&project.project_id, &format!("jy:aseg:{}:{}", aclip.clip_id, idx)),
            "material_id": mat_id,
            "extra_material_refs": [speed_id],
            "source_timerange": {"start": source_in_us, "duration": source_used_us},
            "target_timerange": {"start": start_us, "duration": duration_us},
            "speed": aclip.speed,
            "volume": vol,
            "visible": true,
            "common_keyframes": ducking.keyframes(&shifted_aclip, vol, duration_us/1000),
            "track_render_index": match aclip.track_id.as_str() {
                "a3" => 4,
                "a4" => 5,
                "a5" => 6,
                "a6" => 7,
                _ => 3,
            }
        });
        match aclip.track_id.as_str() {
            "a3" => bgm_segments.push(seg),
            "a4" => ambient_segments.push(seg),
            "a5" => sfx_action_segments.push(seg),
            "a6" => sfx_cue_segments.push(seg),
            _ => dub_segments.push(seg),
        }
    }

    if let (Some(ep), Some(freeze_start_us)) = (
        project.ending_preset.as_ref().filter(|e| e.enabled),
        ending_freeze_start_us,
    ) {
        if let Some(sfx_raw) = ep.ending_sfx_path.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            let src_path = Path::new(sfx_raw);
            if src_path.is_file() {
                let start_ms = ((freeze_start_us / 1000) as i64 + ep.ending_sfx_offset_ms).max(0) as u64;
                let start_us = start_ms.saturating_mul(1000);
                let avail_us = cursor_us.saturating_sub(start_us);
                if avail_us > 0 {
                    let ext = src_path.extension().and_then(|s| s.to_str()).unwrap_or("wav");
                    let name = format!("ending_sfx.{ext}");
                    let dst = audio_res_dir.join(&name);
                    fs::copy(src_path, &dst)
                        .map_err(|err| EditorError::io_error(format!("复制片尾音效到草稿失败: {err}")))?;
                    total_bytes += fs::metadata(&dst).map(|m| m.len()).unwrap_or(0);
                    let mid = stable_uuid(&project.project_id, "jy:amat:ending_sfx");
                    let speed_id = stable_uuid(&project.project_id, "jy:aspeed:ending_sfx");
                    audios.push(json!({
                        "id": mid,
                        "name": name,
                        "path": format!("{JIANYING_PATH_PLACEHOLDER}/Resources/audio/{name}"),
                        "type": "music",
                        "duration": avail_us,
                        "local_material_id": mid,
                        "music_id": mid,
                        "category_name": "sfx_cue"
                    }));
                    speeds.push(json!({"id": speed_id, "mode": 0, "speed": 1.0, "type": "speed"}));
                    let gain_lin = 10f64.powf(ep.ending_sfx_gain_db.clamp(-24.0, 6.0) / 20.0).clamp(0.0, 5.0);
                    sfx_cue_segments.push(json!({
                        "id": stable_uuid(&project.project_id, "jy:aseg:ending_sfx"),
                        "material_id": mid,
                        "extra_material_refs": [speed_id],
                        "source_timerange": {"start": 0, "duration": avail_us},
                        "target_timerange": {"start": start_us, "duration": avail_us},
                        "speed": 1.0,
                        "volume": gain_lin,
                        "visible": true,
                        "track_render_index": 7
                    }));
                }
            }
        }
    }

    push_layers(&mut tracks, &project.project_id, if graphic {"video"} else {"text"}, &overlay_segments);
    if continuous_audio {
        let original_id = stable_uuid(&project.project_id, "jy:original:material");
        let speed_id = stable_uuid(&project.project_id, "jy:original:speed");
        let duration = project.rendered_total_duration_ms() * 1000;
        let used = duration.min(cursor_us);
        total_bytes += fs::metadata(&original_path)
            .map_err(|_| EditorError::io_error("无法核实剪映连续原声素材"))?.len();
        audios.push(json!({
            "id": original_id, "name": "original.wav",
            "path": format!("{JIANYING_PATH_PLACEHOLDER}/Resources/audio/original.wav"),
            "type": "music", "duration": duration, "local_material_id": original_id,
            "music_id": original_id, "category_name": "original"
        }));
        speeds.push(json!({"id":speed_id,"mode":0,"speed":1.0,"type":"speed"}));
        tracks.push(json!({
            "id": stable_uuid(&project.project_id, "jy:track:original"),
            "type":"audio", "attribute":0, "flag":0,
            "segments":[{
                "id":stable_uuid(&project.project_id,"jy:original:segment"),
                "material_id":original_id, "extra_material_refs":[speed_id],
                "source_timerange":{"start":0,"duration":used},
                "target_timerange":{"start":0,"duration":used},
                "speed":1.0, "volume":1.0, "visible":true, "track_render_index":2
            }]
        }));
    }
    if !dub_segments.is_empty() {
        tracks.push(json!({
            "id": stable_uuid(&project.project_id, "jy:track:dub"),
            "type": "audio",
            "attribute": 0,
            "flag": 0,
            "segments": dub_segments
        }));
    }
    if !bgm_segments.is_empty() {
        tracks.push(json!({
            "id": stable_uuid(&project.project_id, "jy:track:bgm"),
            "type": "audio",
            "attribute": 0,
            "flag": 0,
            "segments": bgm_segments
        }));
    }
    for (tid, segs) in [
        ("ambient", &ambient_segments),
        ("sfx_action", &sfx_action_segments),
        ("sfx_cue", &sfx_cue_segments),
    ] {
        if !segs.is_empty() {
            tracks.push(json!({
                "id": stable_uuid(&project.project_id, &format!("jy:track:{tid}")),
                "type": "audio",
                "attribute": 0,
                "flag": 0,
                "segments": segs
            }));
        }
    }

    let stamp = Utc::now().format("%Y%m%d_%H%M%S").to_string();
    let base_name = format!("{}_{}", sanitize_folder_name(&project.name), stamp);
    let mut draft_name = base_name.clone();
    let mut suffix = 1usize;
    while base_root.join(&draft_name).exists() {
        draft_name = format!("{base_name}_{suffix}");
        suffix += 1;
    }
    let draft_id = stable_uuid(&project.project_id, &format!("jy:draft:{draft_name}"));
    let draft_content = json!({
        "id": draft_id,
        "version": 360000,
        "new_version": "110.0.0",
        "fps": project.fps,
        "duration": cursor_us,
        "canvas_config": {
            "width": project.width,
            "height": project.height,
            "ratio": "original"
        },
        "materials": {
            "videos": videos,
            "speeds": speeds,
            "texts": texts,
            "audios": audios
        },
        "tracks": tracks
    });

    let clean_draft_dir = dunce::simplified(&base_root).join(&draft_name);
    let draft_meta_info = json!({
        "draft_id": draft_id,
        "draft_name": draft_name,
        "draft_fold_path": clean_draft_dir.display().to_string(),
        "draft_root_path": dunce::simplified(&base_root).display().to_string(),
        "draft_removable_storage_device": "",
        "draft_timeline_materials_size_": total_bytes,
        "tm_duration": cursor_us
    });

    fs::write(
        draft_dir.join("draft_content.json"),
        serde_json::to_string_pretty(&draft_content)
            .map_err(|err| EditorError::io_error(format!("序列化草稿内容失败: {err}")))?,
    )
    .map_err(|err| EditorError::io_error(format!("写入 draft_content.json 失败: {err}")))?;

    fs::write(
        draft_dir.join("draft_meta_info.json"),
        serde_json::to_string_pretty(&draft_meta_info)
            .map_err(|err| EditorError::io_error(format!("序列化草稿元信息失败: {err}")))?,
    )
    .map_err(|err| EditorError::io_error(format!("写入 draft_meta_info.json 失败: {err}")))?;

    if clean_draft_dir.exists() {
        return Err(EditorError::invalid_input("有其他导出刚创建同名草稿，请重新导出"));
    }
    fs::rename(draft_dir, &clean_draft_dir)
        .map_err(|_| EditorError::io_error("剪映草稿未能完整移入目标目录，请检查存储权限"))?;
    let _ = staged.keep();
    let report = JianyingExportReport {
        draft_dir: clean_draft_dir.display().to_string(),
        draft_name,
        wrote_to_jianying_local: write_local && custom_out_dir.is_none(),
        clip_count: ordered_clips.len(),
        subtitle_count: text_segments.len(),
        overlay_count: overlay_segments.len(),
        audio_clip_count: dub_segments.len()
            + bgm_segments.len()
            + ambient_segments.len()
            + sfx_action_segments.len()
            + sfx_cue_segments.len()
            + usize::from(continuous_audio),
    };
    project.last_jianying_export = Some(report.clone());
    project.touch();
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::editor_core::model::{init_project_from_media, MediaAsset, NineGridAnchor, OverlayItem};

    #[test]
    fn project_and_source_cuts_use_the_same_pts_as_native_render() {
        assert_eq!(frame_us(168226,24.),168208333);
        assert_eq!(source_us(173333,24.),173333334);
        assert_eq!(source_us(11417,24.),11416667);
        assert_eq!(source_us(11432,24.),11432000);
        let mut total=0;
        for i in 0..2048 {
            total += frame_us((i+1)*1101, 30.) - frame_us(i*1101, 30.);
        }
        assert_eq!(total,frame_us(2048*1101,30.));
    }

    #[test]
    fn retimed_draft_has_zero_based_pictures_and_one_continuous_original() {
        let dir = tempfile::tempdir().unwrap();
        let tools = super::super::ffmpeg::resolve_ffmpeg_tools().unwrap();
        let source = dir.path().join("input.mp4");
        let status = super::super::ffmpeg::make_command(&tools.ffmpeg_bin)
            .args([
                "-nostdin", "-v", "error", "-f", "lavfi", "-i", "testsrc2=s=96x54:r=25:d=2",
                "-f", "lavfi", "-i", "anullsrc=r=48000:cl=stereo:d=2",
                "-c:v", "libx264", "-c:a", "aac", "-threads", "1",
            ])
            .arg(&source).status().unwrap();
        assert!(status.success());
        let asset = super::super::ffmpeg::probe_media(&tools, &source).unwrap();
        let mut p = init_project_from_media(Some("原声连续性".into()), asset);
        let mut a = p.tracks[0].clips[0].clone();
        a.source_in_ms = 200;
        a.duration_ms = 400;
        let mut b = a.clone();
        b.start_ms = 400;
        b.source_in_ms = 600;
        b.speed = 1.5;
        b.clip_id = "second".into();
        p.tracks[0].clips = vec![a, b];
        let report = export_jianying_draft(&mut p, false, Some(dir.path())).unwrap();
        assert_eq!(report.audio_clip_count, 1);
        let folder = Path::new(&report.draft_dir);
        let doc: serde_json::Value = serde_json::from_slice(
            &fs::read(folder.join("draft_content.json")).unwrap()).unwrap();
        let segments = doc["tracks"][0]["segments"].as_array().unwrap();
        assert_eq!(segments.len(), 2);
        for seg in segments {
            assert_eq!(seg["source_timerange"]["start"], 0);
            assert_eq!(seg["volume"], 0.0);
        }
        assert_eq!(segments[1]["speed"], 1.5);
        assert_eq!(doc["tracks"][1]["type"], "audio");
        assert_eq!(doc["tracks"][1]["segments"][0]["target_timerange"]["duration"], 800000);
        assert_eq!(doc["tracks"][1]["segments"][0]["volume"], 1.0);
        assert!(folder.join("Resources/audio/original.wav").metadata().unwrap().len() >= 38400 * 4);
        p.audio_mix.mute_original_audio = true;
        let muted = export_jianying_draft(&mut p, false, Some(dir.path())).unwrap();
        assert_eq!(muted.audio_clip_count, 0);
        assert!(!Path::new(&muted.draft_dir).join("Resources/audio/original.wav").exists());
    }

    #[test]
    fn writes_complete_jianying_draft_folder() {
        let dir = tempfile::tempdir().unwrap();
        let src_video = dir.path().join("src.mp4");
        fs::write(&src_video, b"fake-mp4-bytes").unwrap();

        let mut proj = init_project_from_media(
            Some("测试草稿".into()),
            MediaAsset {
                media_id: "m1".into(),
                path: src_video.display().to_string(),
                duration_ms: 5000,
                width: 1080,
                height: 1920,
                fps: 30.0,
                has_audio: true,
                size_bytes: 14,
                sha256_prefix: "abc".into(),
                preview: None,
            },
        );
        proj.overlays.push(OverlayItem {
            overlay_id: "ov1".into(),
            slot_type: "callout_badge".into(),
            text: "反转时刻".into(),
            start_ms: 1000,
            end_ms: 2500,
            anchor: NineGridAnchor::UpperRight,
            style_preset: "drama_gold".into(),
            design: None,
            fg_color: "#1A1300".into(),
            bg_color: "#F7C948".into(),
        });

        let src_dub = dir.path().join("dub1.mp3");
        fs::write(&src_dub, b"fake-mp3-bytes").unwrap();
        proj.audio_clips.push(crate::editor_core::model::AudioClip {
            clip_id: "ac1".into(),
            track_id: "a2".into(),
            label: "配音1".into(),
            path: src_dub.display().to_string(),
            start_ms: 500,
            duration_ms: 1500,
            source_in_ms: 0,
            source_duration_ms: 1500,
            speed: 1.0,
            volume: 1.0,
            muted: false,
            locked: false,
            fade_in_ms: 0,
            fade_out_ms: 0,
            gain_points: Vec::new(),
            subtitle_cue_id: None,
            voice_name: Some("Tingting".into()),
            provider: Some("system_tts".into()),
            stem_origin: None,
            waveform_peaks: vec![0.4, 0.8],
        });

        let out_root = dir.path().join("jy_root");
        let report = export_jianying_draft(&mut proj, false, Some(&out_root)).unwrap();
        let draft_dir = PathBuf::from(&report.draft_dir);
        assert!(draft_dir.join("draft_content.json").is_file());
        assert!(draft_dir.join("draft_meta_info.json").is_file());
        let meta: serde_json::Value = serde_json::from_slice(&fs::read(draft_dir.join("draft_meta_info.json")).unwrap()).unwrap();
        assert_eq!(meta["draft_fold_path"],report.draft_dir);
        assert_eq!(fs::read_dir(&out_root).unwrap().count(),1);
        assert!(draft_dir.join("Resources/video/clip_1.mp4").is_file());
        assert!(draft_dir.join("Resources/audio/audio_1.mp3").is_file());
        assert_eq!(report.overlay_count, 1);
        assert_eq!(report.audio_clip_count, 1);

        let content: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(draft_dir.join("draft_content.json")).unwrap())
                .unwrap();
        assert_eq!(content["new_version"], "110.0.0");
        assert_eq!(content["tracks"].as_array().unwrap().len(), 3);
        assert_eq!(content["materials"]["audios"].as_array().unwrap().len(), 1);
        assert_eq!(content["tracks"][2]["type"], "audio");
        assert_eq!(content["materials"]["texts"][0]["text_color"], "#1A1300");
        let report = export_with_styles(&mut proj, false, Some(&out_root), true).unwrap();
        let folder=PathBuf::from(&report.draft_dir);
        assert!(folder.join("Resources/overlay/overlay-0000.png").is_file());
        let graphic: serde_json::Value = serde_json::from_slice(&fs::read(folder.join("draft_content.json")).unwrap()).unwrap();
        assert_eq!(graphic["materials"]["videos"][1]["type"], "photo");
        assert_eq!(graphic["tracks"][1]["type"], "video");
        assert_ne!(graphic["id"],content["id"]);
        assert_eq!(folder.file_name().unwrap().to_string_lossy(),report.draft_name);

        let mut clip = proj.tracks[0].clips[0].clone();
        proj.fps = 24.;
        proj.source_media[0].fps = 24.;
        clip.duration_ms = 84;
        clip.speed = 0.5;
        let mut tail = clip.clone();
        tail.clip_id = "tail".into();
        tail.start_ms = 84;
        tail.duration_ms = 200;
        tail.speed = 1.;
        proj.tracks[0].clips = vec![clip,tail];
        proj.audio_clips.clear();
        proj.overlays.clear();
        let third = export_with_styles(&mut proj, false, Some(&out_root), false).unwrap();
        let saved: serde_json::Value = serde_json::from_slice(
            &fs::read(PathBuf::from(&third.draft_dir).join("draft_content.json")).unwrap()).unwrap();
        let v = &saved["tracks"][0]["segments"];
        assert_eq!(v[0]["source_timerange"]["duration"],41667);
        assert_eq!(v[1]["target_timerange"]["start"],83333);
        assert_eq!(saved["duration"],291667);

        proj.subtitles = vec![
            crate::editor_core::model::SubtitleCue {
                cue_id: "s1".into(),
                start_ms: 0,
                end_ms: 120,
                text: "累死我了".into(),
                role: "dialogue".into(),
                speaker: None,
                typo_hint: None,
            },
            crate::editor_core::model::SubtitleCue {
                cue_id: "s2".into(),
                start_ms: 120,
                end_ms: 260,
                text: "死都不怕".into(),
                role: "monologue".into(),
                speaker: None,
                typo_hint: None,
            },
        ];
        proj.packaging.subtitle_display_replace_preset = Some("short_drama_cn".into());
        let fourth = export_with_styles(&mut proj, false, Some(&out_root), false).unwrap();
        let sub_json: serde_json::Value = serde_json::from_slice(
            &fs::read(PathBuf::from(&fourth.draft_dir).join("draft_content.json")).unwrap(),
        )
        .unwrap();
        let sub_texts: Vec<String> = sub_json["materials"]["texts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| {
                let c: serde_json::Value = serde_json::from_str(m["content"].as_str().unwrap()).unwrap();
                c["text"].as_str().unwrap().to_owned()
            })
            .collect();
        assert_eq!(sub_texts, vec!["累亖我了", "亖都不怕"]);
        assert_eq!(proj.subtitles[0].text, "累死我了");
        let text_segs = sub_json["tracks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["type"] == "text")
            .unwrap()["segments"]
            .as_array()
            .unwrap();
        assert_eq!(text_segs[0]["clip"]["transform"]["x"], 0.0);
        assert_eq!(
            text_segs[0]["clip"]["transform"]["y"],
            text_segs[1]["clip"]["transform"]["y"]
        );
        proj.time_jumps.push(crate::editor_core::model::TimeJumpInsert {
            insert_id: "tj1".into(),
            after_clip_id: proj.tracks[0].clips[0].clip_id.clone(),
            mode: "short_black_card".into(),
            black_duration_ms: 500,
            card_duration_ms: 800,
            time_text: "次日".into(),
            location_text: String::new(),
            dedupe_scene_card: true,
        });
        proj.ending_preset = Some(crate::editor_core::model::EpisodeEndingPreset {
            enabled: true,
            ..Default::default()
        });
        let fifth = export_with_styles(&mut proj, false, Some(&out_root), false).unwrap();
        let p1_json: serde_json::Value = serde_json::from_slice(
            &fs::read(PathBuf::from(&fifth.draft_dir).join("draft_content.json")).unwrap(),
        )
        .unwrap();
        let mats = p1_json["materials"]["videos"].as_array().unwrap();
        assert!(mats.iter().any(|v| v["material_name"] == "ending_freeze.png"));
    }

    #[test]
    fn jianying_export_writes_clip_transforms_and_respects_track_mute_solo() {
        let dir = tempfile::tempdir().unwrap();
        let src_video = dir.path().join("src.mp4");
        fs::write(&src_video, b"fake-mp4-bytes").unwrap();
        let src_dub = dir.path().join("dub.mp3");
        fs::write(&src_dub, b"fake-dub-bytes").unwrap();
        let src_bgm = dir.path().join("bgm.mp3");
        fs::write(&src_bgm, b"fake-bgm-bytes").unwrap();

        let mut proj = init_project_from_media(
            Some("变换与静音测试".into()),
            MediaAsset {
                media_id: "m1".into(),
                path: src_video.display().to_string(),
                duration_ms: 4000,
                width: 1080,
                height: 1920,
                fps: 30.0,
                has_audio: true,
                size_bytes: 14,
                sha256_prefix: "abc".into(),
                preview: None,
            },
        );
        proj.tracks[0].clips[0].flip_horizontal = true;
        proj.tracks[0].clips[0].rotation = 90;
        proj.audio_mix.music_duck = false;
        for (cid, tid, path) in [("ac_dub", "a2", &src_dub), ("ac_bgm", "a3", &src_bgm)] {
            proj.audio_clips.push(crate::editor_core::model::AudioClip {
                clip_id: cid.into(),
                track_id: tid.into(),
                label: cid.into(),
                path: path.display().to_string(),
                start_ms: 0,
                duration_ms: 2000,
                source_in_ms: 0,
                source_duration_ms: 2000,
                speed: 1.0,
                volume: 1.0,
                muted: false,
                locked: false,
                fade_in_ms: 0,
                fade_out_ms: 0,
                gain_points: Vec::new(),
                subtitle_cue_id: None,
                voice_name: None,
                provider: None,
                stem_origin: None,
                waveform_peaks: vec![0.5],
            });
        }
        proj.audio_tracks = vec![crate::editor_core::model::AudioTrackMeta {
            track_id: "a3".into(),
            name: "BGM".into(),
            role: "bgm".into(),
            muted: false,
            solo: true,
            locked: false,
            volume: 1.0,
        }];

        let out_root = dir.path().join("jy_out");
        let solo_rep = export_jianying_draft(&mut proj, false, Some(&out_root)).unwrap();
        let solo_json: serde_json::Value = serde_json::from_slice(
            &fs::read(PathBuf::from(&solo_rep.draft_dir).join("draft_content.json")).unwrap(),
        )
        .unwrap();
        let tracks = solo_json["tracks"].as_array().unwrap();
        let vseg = &tracks
            .iter()
            .find(|t| t["type"] == "video")
            .unwrap()["segments"][0];
        assert_eq!(vseg["clip"]["flip"]["horizontal"], true);
        assert_eq!(vseg["clip"]["flip"]["vertical"], false);
        assert_eq!(vseg["clip"]["rotation"], 90.0);
        assert_eq!(vseg["volume"], 0.0);

        let dub_id = stable_uuid(&proj.project_id, "jy:track:dub");
        let bgm_id = stable_uuid(&proj.project_id, "jy:track:bgm");
        let dub_vol = tracks
            .iter()
            .find(|t| t["id"] == dub_id)
            .unwrap()["segments"][0]["volume"]
            .as_f64()
            .unwrap();
        let bgm_vol = tracks
            .iter()
            .find(|t| t["id"] == bgm_id)
            .unwrap()["segments"][0]["volume"]
            .as_f64()
            .unwrap();
        assert_eq!(dub_vol, 0.0);
        assert!(bgm_vol > 0.0);

        proj.audio_tracks[0].solo = false;
        proj.audio_tracks[0].muted = true;
        let mute_rep = export_jianying_draft(&mut proj, false, Some(&out_root)).unwrap();
        let mute_json: serde_json::Value = serde_json::from_slice(
            &fs::read(PathBuf::from(&mute_rep.draft_dir).join("draft_content.json")).unwrap(),
        )
        .unwrap();
        let mute_tracks = mute_json["tracks"].as_array().unwrap();
        let v_vol_after = mute_tracks
            .iter()
            .find(|t| t["type"] == "video")
            .unwrap()["segments"][0]["volume"]
            .as_f64()
            .unwrap();
        let bgm_vol_after = mute_tracks
            .iter()
            .find(|t| t["id"] == bgm_id)
            .unwrap()["segments"][0]["volume"]
            .as_f64()
            .unwrap();
        assert!(v_vol_after > 0.0);
        assert_eq!(bgm_vol_after, 0.0);
    }
}
