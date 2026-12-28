use chrono::Utc;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fmt;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use uuid::Uuid;

pub const MAX_TRACK_CLIPS: usize = 200;
pub const MAX_UNDO_STACK: usize = 20;
pub const MAX_GAIN_POINTS: usize = 32;
pub const MAX_TIMELINE_MARKERS: usize = 200;
pub const SCHEMA_VERSION: &str = "1.0";

/// Structured error returned uniformly by CLI, HTTP RPC, MCP, and Tauri commands.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EditorError {
    pub code: String,
    pub status: u16,
    pub message: String,
}

impl EditorError {
    pub fn new(code: impl Into<String>, status: u16, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            status,
            message: message.into(),
        }
    }

    pub fn revision_conflict(expected: u64, actual: u64) -> Self {
        Self::new(
            "REVISION_CONFLICT",
            409,
            format!("工程版本已变更为 rev {actual}（期望 rev {expected}），请先重新读取最新状态"),
        )
    }

    pub fn locked_target(detail: impl Into<String>) -> Self {
        Self::new("LOCKED_TARGET", 409, detail)
    }

    pub fn track_clip_limit(track_id: &str, count: usize) -> Self {
        Self::new(
            "TRACK_CLIP_LIMIT",
            422,
            format!("轨道 {track_id} 片段数量 ({count}) 超过上限 {MAX_TRACK_CLIPS}"),
        )
    }

    pub fn speech_protected(detail: impl Into<String>) -> Self {
        Self::new("SPEECH_PROTECTED", 409, detail)
    }

    pub fn ffmpeg_missing(detail: impl Into<String>) -> Self {
        Self::new("FFMPEG_MISSING", 412, detail)
    }

    pub fn invalid_input(detail: impl Into<String>) -> Self {
        Self::new("INVALID_INPUT", 400, detail)
    }

    pub fn not_found(detail: impl Into<String>) -> Self {
        Self::new("NOT_FOUND", 404, detail)
    }

    pub fn io_error(detail: impl Into<String>) -> Self {
        Self::new("IO_ERROR", 500, detail)
    }

    pub fn to_json_value(&self) -> serde_json::Value {
        serde_json::json!({
            "error": {
                "code": self.code,
                "status": self.status,
                "message": self.message
            }
        })
    }
}

impl fmt::Display for EditorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[{}] {}", self.code, self.message)
    }
}

impl std::error::Error for EditorError {}

/// Nine-grid anchor positions matching Huimeng cloud timeline_overlay_renderer.py.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NineGridAnchor {
    UpperLeft,
    TopCenter,
    UpperRight,
    MiddleLeft,
    Center,
    MiddleRight,
    LowerLeft,
    #[serde(alias = "lower_center")]
    BottomCenter,
    LowerRight,
}

impl NineGridAnchor {
    pub fn as_code(self) -> &'static str {
        match self {
            Self::UpperLeft => "UL",
            Self::TopCenter => "TC",
            Self::UpperRight => "UR",
            Self::MiddleLeft => "ML",
            Self::Center => "C",
            Self::MiddleRight => "MR",
            Self::LowerLeft => "LL",
            Self::BottomCenter => "BC",
            Self::LowerRight => "LR",
        }
    }

    pub fn from_str_loose(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "upper_left" | "ul" => Some(Self::UpperLeft),
            "top_center" | "tc" => Some(Self::TopCenter),
            "upper_right" | "ur" => Some(Self::UpperRight),
            "middle_left" | "ml" => Some(Self::MiddleLeft),
            "center" | "c" => Some(Self::Center),
            "middle_right" | "mr" => Some(Self::MiddleRight),
            "lower_left" | "ll" => Some(Self::LowerLeft),
            "bottom_center" | "bc" => Some(Self::BottomCenter),
            "lower_right" | "lr" => Some(Self::LowerRight),
            _ => None,
        }
    }
}

/// Safe zone margins `(left, right, top, bottom)` in pixels, matching
/// `web-backend/app/services/drama/production/timeline_overlay_renderer.py`.
pub fn safe_zone_margins(width: u32, height: u32, platform_safe_zone: &str) -> (i32, i32, i32, i32) {
    let w = width as f64;
    let h = height as f64;
    let is_vertical = width < height;
    if is_vertical && platform_safe_zone == "short_drama_vertical" {
        (
            (w * 0.05).round().max(16.0) as i32,
            (w * 0.12).round().max(24.0) as i32,
            (h * 0.08).round().max(24.0) as i32,
            (h * 0.22).round().max(48.0) as i32,
        )
    } else if is_vertical {
        (
            (w * 0.05).round().max(16.0) as i32,
            (w * 0.05).round().max(16.0) as i32,
            (h * 0.06).round().max(20.0) as i32,
            (h * 0.10).round().max(36.0) as i32,
        )
    } else {
        (
            (w * 0.045).round().max(24.0) as i32,
            (w * 0.045).round().max(24.0) as i32,
            (h * 0.06).round().max(20.0) as i32,
            (h * 0.095).round().max(28.0) as i32,
        )
    }
}

/// Top-left `(x, y)` box placement inside the safe zone for a card of size `(card_w, card_h)`.
pub fn resolve_overlay_box(
    slot_type: &str,
    anchor: NineGridAnchor,
    card_w: i32,
    card_h: i32,
    canvas_w: i32,
    canvas_h: i32,
    platform_safe_zone: &str,
) -> (i32, i32) {
    let (left_m, right_m, top_m, bottom_m) =
        safe_zone_margins(canvas_w.max(1) as u32, canvas_h.max(1) as u32, platform_safe_zone);

    let x = match anchor {
        NineGridAnchor::LowerLeft | NineGridAnchor::UpperLeft | NineGridAnchor::MiddleLeft => left_m,
        NineGridAnchor::LowerRight | NineGridAnchor::UpperRight | NineGridAnchor::MiddleRight => {
            canvas_w - right_m - card_w
        }
        NineGridAnchor::TopCenter | NineGridAnchor::Center | NineGridAnchor::BottomCenter => {
            (canvas_w - card_w) / 2
        }
    };

    let y = match anchor {
        NineGridAnchor::UpperLeft | NineGridAnchor::UpperRight | NineGridAnchor::TopCenter => top_m,
        NineGridAnchor::MiddleLeft | NineGridAnchor::MiddleRight | NineGridAnchor::Center => {
            let centered = (canvas_h - card_h) / 2;
            if slot_type != "chapter_card" {
                centered.clamp(top_m, (canvas_h - bottom_m - card_h).max(top_m))
            } else {
                centered
            }
        }
        NineGridAnchor::LowerLeft | NineGridAnchor::LowerRight | NineGridAnchor::BottomCenter => {
            canvas_h - bottom_m - card_h
        }
    };

    let clamped_x = x.clamp(0, (canvas_w - card_w).max(0));
    let clamped_y = y.clamp(0, (canvas_h - card_h).max(0));
    (clamped_x, clamped_y)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PreviewAssets {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub poster_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filmstrip_path: Option<String>,
    #[serde(default)]
    pub filmstrip_frames: usize,
    #[serde(default)]
    pub waveform_peaks: Vec<f32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaAsset {
    pub media_id: String,
    pub path: String,
    pub duration_ms: u64,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub has_audio: bool,
    pub size_bytes: u64,
    pub sha256_prefix: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<PreviewAssets>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudClipRef {
    pub episode_id: i64,
    pub episode_number: i64,
    pub draft_id: String,
    pub take_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_id: Option<i64>,
    pub scene_position: i64,
    pub position: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// 分镜出场人物名单（来自云端分镜快照）
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub characters: Vec<String>,
    /// 本镜在画开口说话人（来自云端分镜快照）
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub speakers: Vec<String>,
    /// 场次标题 / 地点 / 时辰（来自云端分镜快照）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scene_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scene_location: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scene_time_of_day: Option<String>,
    /// 分镜景别提示（如 特写 / 近景 / 中近景 / 全景）
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shot_framings: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudCharacterRef {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub character_id: Option<i64>,
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub role: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub identity: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub badge: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub visual_clue: String,
    /// 本机缓存的角色定妆参考图路径（仅本机转码用于识人，不对外暴露路径）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub portrait_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudBinding {
    pub base_url: String,
    pub project_id: i64,
    pub project_title: String,
    pub episode_ids: Vec<i64>,
    pub episode_numbers: Vec<i64>,
    pub clip_scope: String,
    pub pulled_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_fingerprint: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FlashbackSpan {
    pub start_ms: u64,
    pub end_ms: u64,
    #[serde(default)]
    pub flash_in_ms: u64,
    #[serde(default)]
    pub flash_out_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CloudFlashbackPlan {
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub spans: Vec<[f64; 2]>,
    #[serde(default)]
    pub starts_in_flashback: bool,
    #[serde(default)]
    pub ends_in_flashback: bool,
}

#[derive(Debug, Clone)]
pub struct CloudTrackClipInput {
    pub asset: MediaAsset,
    pub label: String,
    pub selection_start_ms: Option<u64>,
    pub selection_end_ms: Option<u64>,
    pub cloud_ref: CloudClipRef,
    pub flashback_plan: Option<CloudFlashbackPlan>,
}

pub fn resolve_clip_trim_window(
    asset_duration_ms: u64,
    selection_start_ms: Option<u64>,
    selection_end_ms: Option<u64>,
) -> (u64, u64) {
    let asset_dur = asset_duration_ms.max(100);
    if let (Some(start), Some(end)) = (selection_start_ms, selection_end_ms) {
        if end > start.saturating_add(40) && start < asset_dur {
            let avail = asset_dur.saturating_sub(start);
            let dur = (end - start).min(avail);
            if dur >= 40 {
                return (start, dur);
            }
        }
    }
    (0, asset_dur)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrackClip {
    pub clip_id: String,
    pub media_id: String,
    pub label: String,
    pub start_ms: u64,
    pub duration_ms: u64,
    pub source_in_ms: u64,
    pub speed: f64,
    pub volume: f64,
    pub muted: bool,
    pub locked: bool,
    pub fade_in_ms: u64,
    pub fade_out_ms: u64,
    #[serde(default)]
    pub flip_horizontal: bool,
    #[serde(default)]
    pub rotation: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloud_ref: Option<CloudClipRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transition: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transition_duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visual_effect: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flashback_spans: Option<Vec<FlashbackSpan>>,
}

pub fn normalize_flashback_spans(clip: &TrackClip) -> Vec<FlashbackSpan> {
    if clip.visual_effect.as_deref() != Some("flashback") || clip.duration_ms == 0 {
        return Vec::new();
    }
    let dur = clip.duration_ms;
    match clip.flashback_spans.as_ref() {
        Some(raw) if !raw.is_empty() => {
            let mut out: Vec<FlashbackSpan> = raw
                .iter()
                .filter_map(|sp| {
                    let s = sp.start_ms.min(dur);
                    let e = sp.end_ms.min(dur);
                    if e.saturating_sub(s) < 100 {
                        return None;
                    }
                    let span_dur = e - s;
                    Some(FlashbackSpan {
                        start_ms: s,
                        end_ms: e,
                        flash_in_ms: sp.flash_in_ms.min(span_dur / 2),
                        flash_out_ms: sp.flash_out_ms.min(span_dur / 2),
                    })
                })
                .collect();
            out.sort_by_key(|sp| (sp.start_ms, sp.end_ms));
            out
        }
        _ => vec![FlashbackSpan {
            start_ms: 0,
            end_ms: dur,
            flash_in_ms: 0,
            flash_out_ms: 0,
        }],
    }
}

pub fn slice_flashback_spans(
    clip: &TrackClip,
    local_start_ms: u64,
    local_end_ms: u64,
    out_dur_ms: u64,
) -> (Option<String>, Option<Vec<FlashbackSpan>>) {
    if clip.visual_effect.as_deref() != Some("flashback") || out_dur_ms == 0 {
        return (clip.visual_effect.clone(), clip.flashback_spans.clone());
    }
    if clip.flashback_spans.is_none() {
        return (Some("flashback".to_string()), None);
    }
    let slice_len = local_end_ms.saturating_sub(local_start_ms).max(1);
    let scale = out_dur_ms as f64 / slice_len as f64;
    let mut out: Vec<FlashbackSpan> = Vec::new();
    for sp in normalize_flashback_spans(clip) {
        let inter_s = sp.start_ms.max(local_start_ms);
        let inter_e = sp.end_ms.min(local_end_ms);
        if inter_e <= inter_s {
            continue;
        }
        let s = (((inter_s - local_start_ms) as f64) * scale).round() as u64;
        let e = (((inter_e - local_start_ms) as f64) * scale).round() as u64;
        let s = s.min(out_dur_ms);
        let e = e.min(out_dur_ms);
        if e.saturating_sub(s) < 100 {
            continue;
        }
        let flash_in_ms = if inter_s == sp.start_ms { sp.flash_in_ms } else { 0 };
        let flash_out_ms = if inter_e == sp.end_ms { sp.flash_out_ms } else { 0 };
        out.push(FlashbackSpan {
            start_ms: s,
            end_ms: e,
            flash_in_ms: flash_in_ms.min((e - s) / 2),
            flash_out_ms: flash_out_ms.min((e - s) / 2),
        });
    }
    if out.is_empty() {
        return (None, None);
    }
    let covered: u64 = out.iter().map(|sp| sp.end_ms - sp.start_ms).sum();
    if out.len() == 1
        && covered.saturating_mul(100) >= out_dur_ms.saturating_mul(95)
        && out[0].flash_in_ms == 0
        && out[0].flash_out_ms == 0
    {
        return (Some("flashback".to_string()), None);
    }
    (Some("flashback".to_string()), Some(out))
}

/// 恒速修剪平移回忆区间：正 head_delta_ms 向左切头，负值向左拉长恢复前段。
pub fn shift_flashback_spans(
    clip: &TrackClip,
    head_delta_ms: i64,
    new_dur_ms: u64,
) -> (Option<String>, Option<Vec<FlashbackSpan>>) {
    if clip.visual_effect.as_deref() != Some("flashback") || new_dur_ms == 0 {
        return (clip.visual_effect.clone(), clip.flashback_spans.clone());
    }
    if clip.flashback_spans.is_none() {
        return (Some("flashback".to_string()), None);
    }
    let max_e = new_dur_ms as i64;
    let mut out: Vec<FlashbackSpan> = Vec::new();
    for sp in normalize_flashback_spans(clip) {
        let raw_s = sp.start_ms as i64 - head_delta_ms;
        let raw_e = sp.end_ms as i64 - head_delta_ms;
        if raw_e <= 0 || raw_s >= max_e {
            continue;
        }
        let s = raw_s.max(0) as u64;
        let e = raw_e.min(max_e) as u64;
        if e.saturating_sub(s) < 100 {
            continue;
        }
        let flash_in_ms = if raw_s >= 0 { sp.flash_in_ms } else { 0 };
        let flash_out_ms = if raw_e <= max_e { sp.flash_out_ms } else { 0 };
        out.push(FlashbackSpan {
            start_ms: s,
            end_ms: e,
            flash_in_ms: flash_in_ms.min((e - s) / 2),
            flash_out_ms: flash_out_ms.min((e - s) / 2),
        });
    }
    if out.is_empty() {
        return (None, None);
    }
    let covered: u64 = out.iter().map(|sp| sp.end_ms - sp.start_ms).sum();
    if out.len() == 1
        && covered.saturating_mul(100) >= new_dur_ms.saturating_mul(95)
        && out[0].flash_in_ms == 0
        && out[0].flash_out_ms == 0
    {
        return (Some("flashback".to_string()), None);
    }
    (Some("flashback".to_string()), Some(out))
}

pub fn clip_ends_in_flashback(clip: &TrackClip) -> bool {
    if clip.visual_effect.as_deref() != Some("flashback") {
        return false;
    }
    let spans = normalize_flashback_spans(clip);
    spans
        .last()
        .is_some_and(|sp| sp.end_ms >= clip.duration_ms.saturating_sub(200))
}

pub fn clip_starts_in_flashback(clip: &TrackClip) -> bool {
    if clip.visual_effect.as_deref() != Some("flashback") {
        return false;
    }
    let spans = normalize_flashback_spans(clip);
    spans.first().is_some_and(|sp| sp.start_ms <= 120)
}

pub fn apply_cloud_flashback_and_transitions(
    clips: &mut [TrackClip],
    plans: &[Option<CloudFlashbackPlan>],
    asset_durations: &[u64],
) {
    apply_cloud_flashback_and_transitions_with_prev(clips, plans, asset_durations, None);
}

pub fn apply_cloud_flashback_and_transitions_with_prev(
    clips: &mut [TrackClip],
    plans: &[Option<CloudFlashbackPlan>],
    asset_durations: &[u64],
    prev_tail: Option<&TrackClip>,
) {
    let mut prev_ends_fb = prev_tail.is_some_and(clip_ends_in_flashback);
    let mut prev_dur_opt = prev_tail.map(|c| c.duration_ms);
    let mut prev_scene_pos =
        prev_tail.and_then(|c| c.cloud_ref.as_ref().map(|r| r.scene_position));
    for i in 0..clips.len() {
        let dur_ms = clips[i].duration_ms;
        let has_prev = i > 0 || prev_dur_opt.is_some();
        let min_dur = prev_dur_opt.map_or(dur_ms, |pd| pd.min(dur_ms));
        let curr_scene_pos = clips[i].cloud_ref.as_ref().map(|r| r.scene_position);
        let plan = plans.get(i).and_then(|p| p.as_ref());

        if let Some(p) = plan {
            if p.mode == "full" {
                clips[i].visual_effect = Some("flashback".to_string());
                if !has_prev {
                    let flash_in = (dur_ms / 4).clamp(100, 300);
                    clips[i].flashback_spans = Some(vec![FlashbackSpan {
                        start_ms: 0,
                        end_ms: dur_ms,
                        flash_in_ms: flash_in,
                        flash_out_ms: 0,
                    }]);
                } else {
                    clips[i].flashback_spans = None;
                    if !prev_ends_fb {
                        if min_dur >= 1200 {
                            clips[i].transition = Some("fadewhite".to_string());
                            clips[i].transition_duration_ms = Some(300);
                        } else if dur_ms >= 600 {
                            clips[i].flashback_spans = Some(vec![FlashbackSpan {
                                start_ms: 0,
                                end_ms: dur_ms,
                                flash_in_ms: 300.min(dur_ms / 2),
                                flash_out_ms: 0,
                            }]);
                        }
                    }
                }
                prev_ends_fb = true;
                prev_dur_opt = Some(dur_ms);
                prev_scene_pos = curr_scene_pos;
                continue;
            }

            if p.mode == "partial" && !p.spans.is_empty() {
                let src_in = clips[i].source_in_ms;
                let src_dur = asset_durations.get(i).copied().unwrap_or(0);
                let speed = clips[i].speed.max(0.1);
                let used_src = ((dur_ms as f64) * speed).round() as u64;
                let is_cropped = src_dur > 0 && (src_in > 0 || src_dur > used_src.saturating_add(120));
                let mut projected: Vec<(u64, u64)> = Vec::new();
                for &[sr, er] in &p.spans {
                    let (s_ms, e_ms) = if is_cropped {
                        let abs_s = ((src_dur as f64) * sr.clamp(0.0, 1.0)).round() as u64;
                        let abs_e = ((src_dur as f64) * er.clamp(0.0, 1.0)).round() as u64;
                        let inter_s = abs_s.max(src_in);
                        let inter_e = abs_e.min(src_in.saturating_add(used_src));
                        if inter_e.saturating_sub(inter_s) < 200 {
                            continue;
                        }
                        let ls = (((inter_s - src_in) as f64) / speed).round() as u64;
                        let le = (((inter_e - src_in) as f64) / speed).round() as u64;
                        (ls.min(dur_ms), le.min(dur_ms))
                    } else {
                        let ls = ((dur_ms as f64) * sr.clamp(0.0, 1.0)).round() as u64;
                        let le = ((dur_ms as f64) * er.clamp(0.0, 1.0)).round() as u64;
                        (ls.min(dur_ms), le.min(dur_ms))
                    };
                    if e_ms.saturating_sub(s_ms) >= 200 {
                        projected.push((s_ms, e_ms));
                    }
                }

                let covered: u64 = projected.iter().map(|(s, e)| e - s).sum();
                if is_cropped && !projected.is_empty() && covered.saturating_mul(100) >= dur_ms.saturating_mul(92) {
                    clips[i].visual_effect = Some("flashback".to_string());
                    if !has_prev {
                        let flash_in = (dur_ms / 4).clamp(100, 300);
                        clips[i].flashback_spans = Some(vec![FlashbackSpan {
                            start_ms: 0,
                            end_ms: dur_ms,
                            flash_in_ms: flash_in,
                            flash_out_ms: 0,
                        }]);
                    } else {
                        clips[i].flashback_spans = None;
                        if !prev_ends_fb {
                            if min_dur >= 1200 {
                                clips[i].transition = Some("fadewhite".to_string());
                                clips[i].transition_duration_ms = Some(300);
                            } else if dur_ms >= 600 {
                                clips[i].flashback_spans = Some(vec![FlashbackSpan {
                                    start_ms: 0,
                                    end_ms: dur_ms,
                                    flash_in_ms: 300.min(dur_ms / 2),
                                    flash_out_ms: 0,
                                }]);
                            }
                        }
                    }
                    prev_ends_fb = true;
                    prev_dur_opt = Some(dur_ms);
                    prev_scene_pos = curr_scene_pos;
                    continue;
                }

                let mut spans_out: Vec<FlashbackSpan> = Vec::new();
                for (sp_idx, (s_ms, e_ms)) in projected.into_iter().enumerate() {
                    let starts_at_head = sp_idx == 0 && s_ms <= 120;
                    let ends_at_tail = e_ms >= dur_ms.saturating_sub(200);
                    let flash_in_ms = if starts_at_head && has_prev && !prev_ends_fb && min_dur >= 1200 {
                        clips[i].transition = Some("fadewhite".to_string());
                        clips[i].transition_duration_ms = Some(300);
                        0
                    } else {
                        300.min((e_ms - s_ms) / 2)
                    };
                    let flash_out_ms = if ends_at_tail {
                        0
                    } else {
                        200.min((e_ms - s_ms) / 2)
                    };
                    spans_out.push(FlashbackSpan {
                        start_ms: s_ms,
                        end_ms: e_ms,
                        flash_in_ms,
                        flash_out_ms,
                    });
                }
                if !spans_out.is_empty() {
                    let ends_fb = spans_out
                        .last()
                        .is_some_and(|sp| sp.end_ms >= dur_ms.saturating_sub(200));
                    clips[i].visual_effect = Some("flashback".to_string());
                    clips[i].flashback_spans = Some(spans_out);
                    prev_ends_fb = ends_fb;
                    prev_dur_opt = Some(dur_ms);
                    prev_scene_pos = curr_scene_pos;
                    continue;
                }
            }
        }

        if prev_ends_fb && has_prev && min_dur >= 1200 {
            clips[i].transition = Some("fadewhite".to_string());
            clips[i].transition_duration_ms = Some(200);
        } else if has_prev && !prev_ends_fb && min_dur >= 1500
            && prev_scene_pos.is_some() && curr_scene_pos.is_some() && prev_scene_pos != curr_scene_pos
        {
            clips[i].transition = Some("fade".to_string());
            clips[i].transition_duration_ms = Some(250);
        }
        prev_ends_fb = false;
        prev_dur_opt = Some(dur_ms);
        prev_scene_pos = curr_scene_pos;
    }
}

impl TrackClip {
    pub fn end_ms(&self) -> u64 {
        self.start_ms.saturating_add(self.duration_ms)
    }

    pub fn source_used_ms(&self) -> u64 {
        ((self.duration_ms as f64) * self.speed.max(0.1)).round() as u64
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Track {
    pub track_id: String,
    pub kind: String,
    pub name: String,
    pub locked: bool,
    pub muted: bool,
    pub volume: f64,
    pub clips: Vec<TrackClip>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TypoHint {
    pub wrong_term: String,
    pub suggested_term: String,
    pub source: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubtitleCue {
    pub cue_id: String,
    pub start_ms: u64,
    pub end_ms: u64,
    pub text: String,
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speaker: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub typo_hint: Option<TypoHint>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OverlayItem {
    pub overlay_id: String,
    pub slot_type: String,
    pub text: String,
    pub start_ms: u64,
    pub end_ms: u64,
    pub anchor: NineGridAnchor,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub design: Option<super::styles::Design>,
    pub style_preset: String,
    pub fg_color: String,
    pub bg_color: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FindingKind {
    BlackFrame,
    FreezeFrame,
    GlitchSubshot,
    LeadingSilence,
    TrailingSilence,
    DuplicateSubshot,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditFinding {
    pub finding_id: String,
    pub kind: FindingKind,
    pub start_ms: u64,
    pub end_ms: u64,
    pub in_speech: bool,
    pub safe_to_trim: bool,
    pub confidence: f64,
    pub message: String,
    pub suggested_action: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShotSegment {
    pub shot_index: usize,
    pub start_ms: u64,
    pub end_ms: u64,
    pub duration_ms: u64,
    pub mid_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContactSheetInfo {
    pub sheet_path: String,
    pub index_json_path: String,
    pub shot_count: usize,
    pub columns: usize,
    pub tile_width: u32,
    pub tile_height: u32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct AudioSceneClassification {
    #[serde(default)]
    pub has_continuous_ambient: bool,
    #[serde(default)]
    pub ambient_coverage_ratio: f64,
    #[serde(default)]
    pub speech_coverage_ratio: f64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub system_broadcast_spans: Vec<(u64, u64)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub action_sfx_spans: Vec<(u64, u64)>,
    #[serde(default)]
    pub original_music_suspected: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub original_music_spans: Vec<(u64, u64)>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AnalysisSummary {
    pub analyzed_at: String,
    pub shots: Vec<ShotSegment>,
    pub non_silent_spans: Vec<(u64, u64)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speech_spans: Option<Vec<(u64, u64)>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_classification: Option<AudioSceneClassification>,
    pub measured_lufs: Option<f64>,
    pub measured_true_peak_dbtp: Option<f64>,
    pub protected_ranges_count: usize,
    pub safe_waste_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TempoCandidate {
    pub bpm: f64,
    pub t0_s: f64,
    pub mean_error_ms: f64,
    pub confidence: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RhythmSummary {
    pub analyzed_at: String,
    pub source_used: String,
    pub bpm: Option<f64>,
    pub t0_s: f64,
    pub mean_error_ms: Option<f64>,
    pub onset_count: usize,
    pub candidates: Vec<TempoCandidate>,
    pub beats_ms: Vec<u64>,
    pub downbeats_ms: Vec<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum EditOp {
    SmartPolish {
        plan: super::smart_polish::SmartPlan,
    },
    TrimClip {
        clip_id: String,
        /// 桌面修剪提交绝对轨道位置；旧批量草案未指定时仍按原有磁吸语义处理。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        new_start_ms: Option<u64>,
        #[serde(default)]
        new_source_in_ms: Option<u64>,
        new_duration_ms: u64,
    },
    SplitClip {
        clip_id: String,
        at_ms: u64,
    },
    DeleteRange {
        start_ms: u64,
        end_ms: u64,
        reason: String,
        #[serde(default)]
        force_speech_cut: bool,
    },
    SetClipLock {
        clip_id: String,
        locked: bool,
    },
    SetTrackLock {
        track_id: String,
        locked: bool,
    },
    UpsertSubtitle {
        #[serde(default)]
        cue_id: Option<String>,
        start_ms: u64,
        end_ms: u64,
        text: String,
        #[serde(default)]
        role: Option<String>,
    },
    ReplaceSubtitleText {
        cue_id: String,
        new_text: String,
        #[serde(default)]
        role: Option<String>,
    },
    SetPackaging {
        packaging: super::styles::Packaging,
        platform_safe_zone: String,
    },
    AddOverlay {
        #[serde(default)]
        overlay_id: Option<String>,
        #[serde(default)]
        slot_type: Option<String>,
        text: String,
        start_ms: u64,
        end_ms: u64,
        anchor: NineGridAnchor,
        #[serde(default)]
        design: Option<super::styles::Design>,
        #[serde(default)]
        style_preset: Option<String>,
        #[serde(default)]
        fg_color: Option<String>,
        #[serde(default)]
        bg_color: Option<String>,
    },
    RemoveOverlay {
        overlay_id: String,
    },
    SetTargetLufs {
        target_lufs: f64,
    },
    AddAudioClip {
        #[serde(default)]
        clip_id: Option<String>,
        track_id: String,
        label: String,
        path: String,
        start_ms: u64,
        #[serde(default)]
        duration_ms: Option<u64>,
        #[serde(default)]
        volume: Option<f64>,
        #[serde(default)]
        subtitle_cue_id: Option<String>,
        #[serde(default)]
        voice_name: Option<String>,
        #[serde(default)]
        provider: Option<String>,
        #[serde(default)]
        stem_origin: Option<String>,
    },
    RemoveAudioClip {
        clip_id: String,
    },
    UpdateAudioMix {
        #[serde(default)]
        original_volume: Option<f64>,
        #[serde(default)]
        dub_volume: Option<f64>,
        #[serde(default)]
        bgm_volume: Option<f64>,
        #[serde(default)]
        duck_original_on_dub: Option<bool>,
        #[serde(default)]
        duck_gain: Option<f64>,
        #[serde(default)]
        mute_original_audio: Option<bool>,
    },
    TrimAudioClip {
        clip_id: String,
        #[serde(default)]
        new_start_ms: Option<u64>,
        #[serde(default)]
        new_source_in_ms: Option<u64>,
        new_duration_ms: u64,
    },
    SetAudioEnvelope {
        clip_id: String,
        #[serde(default)]
        volume: Option<f64>,
        #[serde(default)]
        fade_in_ms: Option<u64>,
        #[serde(default)]
        fade_out_ms: Option<u64>,
        #[serde(default)]
        gain_points: Option<Vec<GainPoint>>,
    },
    UpsertMarker {
        #[serde(default)]
        marker_id: Option<String>,
        at_ms: u64,
        label: String,
        #[serde(default)]
        color: Option<String>,
    },
    RemoveMarker {
        marker_id: String,
    },
}

fn default_one() -> f64 {
    1.0
}

fn default_bgm_volume() -> f64 {
    0.28
}

fn default_duck_gain() -> f64 {
    0.18
}

fn default_marker_color() -> String {
    "#f59e0b".to_string()
}

fn default_score_gain() -> f64 {
    0.3
}

fn default_score_source() -> String {
    "unset".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ScoreCue {
    pub title: String,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub music_prompt: String,
    pub action: String, // "keep" | "focus" | "add" | "replace" | "silence"
    pub start_ms: u64,
    pub end_ms: u64,
    #[serde(default)]
    pub locked: bool,
    #[serde(default)]
    pub bed_id: Option<i64>,
    #[serde(default)]
    pub bed_in_ms: u64,
    #[serde(default)]
    pub music_id: Option<i64>,
    #[serde(default)]
    pub music_in_ms: u64,
    #[serde(default)]
    pub auto_mix: bool,
    #[serde(default = "default_score_gain")]
    pub gain: f64,
    #[serde(default)]
    pub fade_in_ms: u64,
    #[serde(default)]
    pub return_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_bed_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_music_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_source: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ScorePlan {
    pub cues: Vec<ScoreCue>,
    #[serde(default)]
    pub source_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub materialized: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_track_ids: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct ScoreProfile {
    #[serde(default)]
    pub era: String,
    #[serde(default)]
    pub genre: String,
    #[serde(default)]
    pub style: String,
    #[serde(default)]
    pub tone: String,
    #[serde(default)]
    pub palette: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProjectScore {
    #[serde(default)]
    pub revision: u64,
    #[serde(default = "default_score_source")]
    pub source: String, // "unset" | "auto" | "manual"
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<ScoreProfile>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AudioTrackMeta {
    pub track_id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub muted: bool,
    #[serde(default)]
    pub solo: bool,
    #[serde(default)]
    pub locked: bool,
    #[serde(default = "default_one")]
    pub volume: f64,
}

pub fn compute_score_source_key(project: &ProjectFile) -> String {
    let clips = project
        .primary_video_track()
        .map(|t| t.clips.as_slice())
        .unwrap_or(&[]);
    let rows: Vec<serde_json::Value> = clips
        .iter()
        .map(|c| {
            serde_json::json!([
                c.clip_id,
                c.cloud_ref.as_ref().map(|r| r.take_id.as_str()),
                c.media_id,
                "video",
                c.start_ms,
                c.duration_ms,
                c.source_in_ms,
                (c.speed * 10000.0).round() as i64,
                (c.volume * 10000.0).round() as i64,
                c.muted,
                c.fade_in_ms,
                c.fade_out_ms,
            ])
        })
        .collect();
    serde_json::to_string(&rows).unwrap_or_else(|_| "[]".to_string())
}

pub fn validate_score_plan(plan: &ScorePlan) -> Result<(), EditorError> {
    if plan.cues.is_empty() || plan.cues.len() > 100 {
        return Err(EditorError::invalid_input("配乐决策段数须在 1 到 100 之间"));
    }
    let mut prev_end = 0u64;
    for (idx, cue) in plan.cues.iter().enumerate() {
        let title_len = cue.title.trim().chars().count();
        if title_len == 0 || title_len > 80 {
            return Err(EditorError::invalid_input(format!(
                "第 {} 段配乐标题须为 1–80 字",
                idx + 1
            )));
        }
        if cue.reason.chars().count() > 300 {
            return Err(EditorError::invalid_input(format!(
                "第 {} 段配乐原因超过 300 字",
                idx + 1
            )));
        }
        if cue.music_prompt.chars().count() > 800 {
            return Err(EditorError::invalid_input(format!(
                "第 {} 段配乐提示词超过 800 字",
                idx + 1
            )));
        }
        if !matches!(
            cue.action.as_str(),
            "keep" | "focus" | "add" | "replace" | "silence"
        ) {
            return Err(EditorError::invalid_input(format!(
                "第 {} 段配乐动作无效: {}",
                idx + 1,
                cue.action
            )));
        }
        if cue.end_ms <= cue.start_ms || cue.start_ms < prev_end {
            return Err(EditorError::invalid_input(format!(
                "第 {} 段配乐时间区间无效或存在重叠",
                idx + 1
            )));
        }
        if !cue.gain.is_finite() || !(0.0..=1.0).contains(&cue.gain) {
            return Err(EditorError::invalid_input(format!(
                "第 {} 段配乐音量须在 0.0 到 1.0 之间",
                idx + 1
            )));
        }
        if cue.fade_in_ms > 5000 || cue.return_ms > 5000 {
            return Err(EditorError::invalid_input(format!(
                "第 {} 段淡入或恢复时长不能超过 5000 ms",
                idx + 1
            )));
        }
        prev_end = cue.end_ms;
    }
    Ok(())
}

pub fn validate_project_score(ps: &ProjectScore) -> Result<(), EditorError> {
    if !matches!(ps.source.as_str(), "unset" | "auto" | "manual") {
        return Err(EditorError::invalid_input(format!(
            "全剧定调来源无效: {}",
            ps.source
        )));
    }
    if let Some(ref p) = ps.profile {
        if p.era.chars().count() > 48
            || p.genre.chars().count() > 64
            || p.style.chars().count() > 80
            || p.tone.chars().count() > 80
            || p.palette.chars().count() > 200
        {
            return Err(EditorError::invalid_input("全剧定调字段超出长度限制"));
        }
    }
    Ok(())
}

pub fn is_valid_audio_track_id(track_id: &str) -> bool {
    matches!(track_id, "a2" | "a3" | "a4" | "a5" | "a6")
}

pub fn audio_track_default_meta(track_id: &str) -> (&'static str, &'static str) {
    match track_id {
        "a1" => ("original_audio", "原片声音"),
        "a2" => ("dialogue", "对白与配音"),
        "a3" => ("bgm", "背景音乐"),
        "a4" => ("ambient", "环境底声"),
        "a5" => ("sfx_action", "动作拟音"),
        "a6" => ("sfx_cue", "剧情提示音"),
        _ => ("other", "音频"),
    }
}

pub fn audio_stem_group_for_track(track_id: &str) -> &'static str {
    match track_id {
        "a1" | "a2" => "dialogue",
        "a3" => "bgm",
        "a4" => "ambient",
        "a5" | "a6" => "sfx",
        _ => "other",
    }
}

/// 返回音轨生效状态 `(muted, volume, locked)`，避免 `audio_tracks` 与 `audio_mix` 双倍相乘。
pub fn effective_audio_track_state(project: &ProjectFile, track_id: &str) -> (bool, f64, bool) {
    let meta = project.audio_tracks.iter().find(|t| t.track_id == track_id);
    let any_solo = project.audio_tracks.iter().any(|t| t.solo);
    let is_solo = meta.is_some_and(|m| m.solo);
    let meta_muted = meta.is_some_and(|m| m.muted);
    let meta_locked = meta.is_some_and(|m| m.locked);

    let (base_muted, base_vol, base_locked) = match track_id {
        "a1" => {
            let vtrack = project.primary_video_track();
            (
                project.audio_mix.mute_original_audio
                    || vtrack.is_some_and(|t| t.muted)
                    || meta_muted,
                project.audio_mix.original_volume.clamp(0.0, 3.0),
                vtrack.is_some_and(|t| t.locked) || meta_locked,
            )
        }
        "a2" => (
            meta_muted,
            project.audio_mix.dub_volume.clamp(0.0, 3.0),
            meta_locked,
        ),
        "a3" => (
            meta_muted,
            project.audio_mix.bgm_volume.clamp(0.0, 3.0),
            meta_locked,
        ),
        _ => (
            meta_muted,
            meta.map_or(1.0, |m| m.volume.clamp(0.0, 3.0)),
            meta_locked,
        ),
    };
    let muted = base_muted || (any_solo && !is_solo);
    (muted, base_vol, base_locked)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GainPoint {
    /// Clip-relative timeline position in milliseconds (0..=clip.duration_ms).
    pub time_ms: u64,
    /// Linear gain multiplier clamped to 0.0..=2.0 (1.0 = 100%).
    pub level: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TimelineMarker {
    pub marker_id: String,
    pub at_ms: u64,
    pub label: String,
    #[serde(default = "default_marker_color")]
    pub color: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioClip {
    pub clip_id: String,
    pub track_id: String, // "a2" (dub) or "a3" (bgm)
    pub label: String,
    pub path: String,
    pub start_ms: u64,
    pub duration_ms: u64,
    #[serde(default)]
    pub source_in_ms: u64,
    #[serde(default)]
    pub source_duration_ms: u64,
    #[serde(default = "default_one")]
    pub speed: f64,
    #[serde(default = "default_one")]
    pub volume: f64,
    #[serde(default)]
    pub muted: bool,
    #[serde(default)]
    pub locked: bool,
    #[serde(default)]
    pub fade_in_ms: u64,
    #[serde(default)]
    pub fade_out_ms: u64,
    #[serde(default)]
    pub gain_points: Vec<GainPoint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtitle_cue_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stem_origin: Option<String>,
    #[serde(default)]
    pub waveform_peaks: Vec<f32>,
}

impl AudioClip {
    pub fn end_ms(&self) -> u64 {
        self.start_ms.saturating_add(self.duration_ms)
    }

    pub fn effective_source_duration_ms(&self) -> u64 {
        // 文件总长是上限，不是剪辑后应该读取的长度。
        let used = (self.duration_ms as f64 * self.speed.max(0.1)).round() as u64;
        if self.source_duration_ms > 0 {
            used.min(self.source_duration_ms.saturating_sub(self.source_in_ms))
        } else {
            used
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioMixSettings {
    #[serde(default = "default_one")]
    pub original_volume: f64,
    #[serde(default = "default_one")]
    pub dub_volume: f64,
    #[serde(default = "default_bgm_volume")]
    pub bgm_volume: f64,
    #[serde(default)]
    pub duck_original_on_dub: bool,
    #[serde(default = "default_duck_gain")]
    pub duck_gain: f64,
    #[serde(default)]
    pub mute_original_audio: bool,
    #[serde(default = "default_music_duck")]
    pub music_duck: bool,
    #[serde(default = "default_music_depth")]
    pub music_duck_db: f64,
    #[serde(default = "default_music_release")]
    pub music_release_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bgm_seamless_non_overlap: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bgm_fade_in_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bgm_fade_out_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bgm_floor_db: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_finish_preset: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dialogue_space_filter: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ambient_bed_lpf_hz: Option<u32>,
    /// 自动配乐密度档位（与剪辑力度独立）：
    /// `"diegetic_only"` | `"restrained"` | `"standard"` | `"dense"` | `"adaptive"`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub music_density: Option<String>,
}

pub fn parse_music_density_param(raw: Option<&str>) -> Result<Option<String>, EditorError> {
    let Some(val) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let lower = val.to_ascii_lowercase();
    match lower.as_str() {
        "diegetic_only" | "restrained" | "standard" | "dense" | "adaptive" => Ok(Some(lower)),
        _ => Err(EditorError::invalid_input(format!(
            "不支持的配乐密度档位 {val}，仅支持 diegetic_only / restrained / standard / dense / adaptive"
        ))),
    }
}

fn default_music_duck() -> bool { true }
fn default_music_depth() -> f64 { 10.0 }
fn default_music_release() -> u64 { 720 }

impl Default for AudioMixSettings {
    fn default() -> Self {
        Self {
            original_volume: 1.0,
            dub_volume: 1.0,
            bgm_volume: 0.28,
            duck_original_on_dub: false,
            duck_gain: 0.18,
            mute_original_audio: false,
            music_duck: default_music_duck(),
            music_duck_db: default_music_depth(),
            music_release_ms: default_music_release(),
            bgm_seamless_non_overlap: None,
            bgm_fade_in_ms: None,
            bgm_fade_out_ms: None,
            bgm_floor_db: None,
            audio_finish_preset: None,
            dialogue_space_filter: None,
            ambient_bed_lpf_hz: None,
            music_density: None,
        }
    }
}

fn default_time_jump_mode() -> String { "short_black_card".to_string() }
fn default_black_duration_ms() -> u64 { 500 }
fn default_card_duration_ms() -> u64 { 1800 }
fn default_true() -> bool { true }
fn default_flash_duration_ms() -> u64 { 467 }
fn default_flash_color() -> String { "#FFF4DC".to_string() }
fn default_flash_peak_opacity() -> f64 { 0.85 }
fn default_freeze_duration_ms() -> u64 { 800 }
fn default_ending_sfx_offset_ms() -> i64 { -244 }
fn default_ending_sfx_fade_out_ms() -> u64 { 238 }

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimeJumpInsert {
    pub insert_id: String,
    pub after_clip_id: String,
    #[serde(default = "default_time_jump_mode")]
    pub mode: String, // "short_black_card" | "cinematic_title_card"
    #[serde(default = "default_black_duration_ms")]
    pub black_duration_ms: u64,
    #[serde(default = "default_card_duration_ms")]
    pub card_duration_ms: u64,
    #[serde(default)]
    pub time_text: String,
    #[serde(default)]
    pub location_text: String,
    #[serde(default = "default_true")]
    pub dedupe_scene_card: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EpisodeEndingPreset {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_flash_duration_ms")]
    pub flash_duration_ms: u64,
    #[serde(default = "default_flash_color")]
    pub flash_color: String,
    #[serde(default = "default_flash_peak_opacity")]
    pub flash_peak_opacity: f64,
    #[serde(default = "default_freeze_duration_ms")]
    pub freeze_duration_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ending_sfx_path: Option<String>,
    #[serde(default = "default_ending_sfx_offset_ms")]
    pub ending_sfx_offset_ms: i64,
    #[serde(default = "default_ending_sfx_fade_out_ms")]
    pub ending_sfx_fade_out_ms: u64,
    #[serde(default)]
    pub ending_sfx_gain_db: f64,
}

impl Default for EpisodeEndingPreset {
    fn default() -> Self {
        Self {
            enabled: false,
            flash_duration_ms: default_flash_duration_ms(),
            flash_color: default_flash_color(),
            flash_peak_opacity: default_flash_peak_opacity(),
            freeze_duration_ms: default_freeze_duration_ms(),
            ending_sfx_path: None,
            ending_sfx_offset_ms: default_ending_sfx_offset_ms(),
            ending_sfx_fade_out_ms: default_ending_sfx_fade_out_ms(),
            ending_sfx_gain_db: 0.0,
        }
    }
}

pub fn capture_project_snapshot(project: &ProjectFile, label: impl Into<String>) -> ProjectSnapshot {
    ProjectSnapshot {
        polish_draft_id: None,
        revision: project.revision,
        label: label.into(),
        tracks: project.tracks.clone(),
        trim_id: None,
        timing: Some(TimingSnapshot {
            findings: project.findings.clone(),
            analysis: project.last_analysis.clone(),
            rhythm: project.last_rhythm.clone(),
            sheets: project.last_contact_sheets.clone(),
        }),
        subtitles: project.subtitles.clone(),
        overlays: project.overlays.clone(),
        packaging: project.packaging.clone(),
        script_context: project.script_context.clone(),
        aspect_ratio: Some(project.aspect_ratio.clone()),
        width: Some(project.width),
        height: Some(project.height),
        platform_safe_zone: Some(project.platform_safe_zone.clone()),
        audio_clips: project.audio_clips.clone(),
        audio_mix: project.audio_mix.clone(),
        audio_tracks: project.audio_tracks.clone(),
        score_plan: project.score_plan.clone(),
        project_score: project.project_score.clone(),
        time_jumps: project.time_jumps.clone(),
        ending_preset: project.ending_preset.clone(),
        introduced_characters: project.introduced_characters.clone(),
        markers: project.markers.clone(),
        target_lufs: project.target_lufs,
        applied_draft_id: None,
        addressed_note_ids: Vec::new(),
        created_at: now_iso(),
    }
}

pub fn push_project_snapshot(project: &mut ProjectFile, label: impl Into<String>) {
    let snap = capture_project_snapshot(project, label);
    project.redo_stack.clear();
    project.undo_stack.push(snap);
    if project.undo_stack.len() > MAX_UNDO_STACK {
        let excess = project.undo_stack.len() - MAX_UNDO_STACK;
        project.undo_stack.drain(0..excess);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DraftStatus {
    Pending,
    Applied,
    Discarded,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EditDraft {
    pub draft_id: String,
    pub base_revision: u64,
    pub source: String,
    pub author: String,
    pub summary: String,
    pub status: DraftStatus,
    pub ops: Vec<EditOp>,
    pub warnings: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resolves_note_ids: Vec<String>,
    pub created_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewNote {
    pub note_id: String,
    pub created_revision: u64,
    pub target_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_id: Option<String>,
    pub start_ms: u64,
    pub end_ms: u64,
    pub category: String,
    pub comment: String,
    pub status: String,
    pub author: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_by_draft_id: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

pub const REVIEW_TARGET_TYPES: &[&str] = &["range", "clip", "subtitle", "score_cue", "marker"];
pub const REVIEW_CATEGORIES: &[&str] = &["pacing", "cut", "subtitle", "audio", "music", "visual", "other"];
pub const REVIEW_STATUSES: &[&str] = &["open", "addressed", "dismissed"];
pub const MAX_REVIEW_COMMENT_CHARS: usize = 500;
pub const MAX_REVIEW_NOTES: usize = 500;

pub fn validate_review_note_input(
    target_type: &str,
    start_ms: u64,
    end_ms: u64,
    category: &str,
    comment: &str,
    status: &str,
) -> Result<String, EditorError> {
    if !REVIEW_TARGET_TYPES.contains(&target_type) {
        return Err(EditorError::invalid_input(format!("不支持的批注目标类型: {target_type}")));
    }
    if end_ms < start_ms {
        return Err(EditorError::invalid_input("批注结束时间不能早于开始时间"));
    }
    if !REVIEW_CATEGORIES.contains(&category) {
        return Err(EditorError::invalid_input(format!("不支持的批注分类: {category}")));
    }
    if !REVIEW_STATUSES.contains(&status) {
        return Err(EditorError::invalid_input(format!("不支持的批注状态: {status}")));
    }
    let clean = comment.trim();
    if clean.is_empty() {
        return Err(EditorError::invalid_input("批注内容不能为空"));
    }
    if clean.chars().count() > MAX_REVIEW_COMMENT_CHARS {
        return Err(EditorError::invalid_input(format!(
            "批注内容不能超过 {MAX_REVIEW_COMMENT_CHARS} 字"
        )));
    }
    Ok(clean.to_string())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TimingSnapshot {
    pub findings: Vec<AuditFinding>,
    pub analysis: Option<AnalysisSummary>,
    pub rhythm: Option<RhythmSummary>,
    pub sheets: Vec<ContactSheetInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectSnapshot {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub polish_draft_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trim_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timing: Option<TimingSnapshot>,
    pub revision: u64,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aspect_ratio: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    #[serde(default)]
    pub platform_safe_zone: Option<String>,
    pub tracks: Vec<Track>,
    pub subtitles: Vec<SubtitleCue>,
    pub overlays: Vec<OverlayItem>,
    #[serde(default)]
    pub packaging: super::styles::Packaging,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub script_context: Option<super::script_context::ScriptContext>,
    #[serde(default)]
    pub audio_clips: Vec<AudioClip>,
    #[serde(default)]
    pub audio_mix: AudioMixSettings,
    #[serde(default)]
    pub audio_tracks: Vec<AudioTrackMeta>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub score_plan: Option<ScorePlan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_score: Option<ProjectScore>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub time_jumps: Vec<TimeJumpInsert>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ending_preset: Option<EpisodeEndingPreset>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub introduced_characters: Vec<String>,
    #[serde(default)]
    pub markers: Vec<TimelineMarker>,
    pub target_lufs: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied_draft_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub addressed_note_ids: Vec<String>,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RenderReport {
    pub output_path: String,
    pub decoded_duration_ms: u64,
    pub width: u32,
    pub height: u32,
    pub integrated_lufs: Option<f64>,
    pub true_peak_dbtp: Option<f64>,
    pub encoder_used: String,
    pub audit_passed: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mono_phase_warnings: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quiet_hf_hiss_p10_dbfs: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hf_hiss_warning: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub music_audit: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JianyingExportReport {
    pub draft_dir: String,
    pub draft_name: String,
    pub wrote_to_jianying_local: bool,
    pub clip_count: usize,
    pub subtitle_count: usize,
    pub overlay_count: usize,
    #[serde(default)]
    pub audio_clip_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StemFileEntry {
    pub filename: String,
    pub kind: String,
    pub size_bytes: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StemsExportReport {
    pub zip_path: String,
    pub format: String,
    pub total_size_bytes: u64,
    pub stem_count: usize,
    pub stems: Vec<StemFileEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClipZipEntry {
    pub filename: String,
    pub clip_id: String,
    pub label: String,
    pub start_ms: u64,
    pub duration_ms: u64,
    pub size_bytes: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PolishReviewRecord {
    pub revision: u64,
    pub aggressiveness: String,
    pub no_changes: bool,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    pub reviewed_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClipsZipExportReport {
    pub zip_path: String,
    pub encoder_used: String,
    pub clip_count: usize,
    pub total_size_bytes: u64,
    pub clips: Vec<ClipZipEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectFile {
    pub schema_version: String,
    pub project_id: String,
    pub name: String,
    pub revision: u64,
    pub fps: f64,
    pub width: u32,
    pub height: u32,
    pub aspect_ratio: String,
    pub platform_safe_zone: String,
    pub target_lufs: f64,
    pub source_media: Vec<MediaAsset>,
    pub tracks: Vec<Track>,
    pub subtitles: Vec<SubtitleCue>,
    pub overlays: Vec<OverlayItem>,
    #[serde(default)]
    pub packaging: super::styles::Packaging,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub script_context: Option<super::script_context::ScriptContext>,
    #[serde(default)]
    pub audio_clips: Vec<AudioClip>,
    #[serde(default)]
    pub audio_mix: AudioMixSettings,
    #[serde(default)]
    pub audio_tracks: Vec<AudioTrackMeta>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub score_plan: Option<ScorePlan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_score: Option<ProjectScore>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub time_jumps: Vec<TimeJumpInsert>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ending_preset: Option<EpisodeEndingPreset>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub introduced_characters: Vec<String>,
    #[serde(default)]
    pub markers: Vec<TimelineMarker>,
    pub findings: Vec<AuditFinding>,
    pub pending_drafts: Vec<EditDraft>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_analysis: Option<AnalysisSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_rhythm: Option<RhythmSummary>,
    #[serde(default)]
    pub last_contact_sheets: Vec<ContactSheetInfo>,
    #[serde(default)]
    pub undo_stack: Vec<ProjectSnapshot>,
    #[serde(default)]
    pub redo_stack: Vec<ProjectSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_render: Option<RenderReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_jianying_export: Option<JianyingExportReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_stems_export: Option<StemsExportReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_clips_zip_export: Option<ClipsZipExportReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloud_binding: Option<CloudBinding>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cloud_characters: Vec<CloudCharacterRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_polish_review: Option<PolishReviewRecord>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub review_notes: Vec<ReviewNote>,
    pub updated_at: String,
}

impl ProjectFile {
    pub fn total_duration_ms(&self) -> u64 {
        self.tracks
            .iter()
            .filter(|t| t.kind == "video")
            .flat_map(|t| t.clips.iter())
            .map(|c| c.end_ms())
            .max()
            .unwrap_or(0)
    }

    /// 返回去重后的跳时插黑清单（按主视频轨顺序），仅匹配非末段片段。
    pub fn resolved_time_jumps(&self) -> Vec<(usize, TimeJumpInsert)> {
        let Some(vtrack) = self.primary_video_track() else {
            return Vec::new();
        };
        if self.time_jumps.is_empty() || vtrack.clips.len() < 2 {
            return Vec::new();
        }
        let mut ordered = vtrack.clips.clone();
        ordered.sort_by_key(|c| c.start_ms);
        let max_idx = ordered.len() - 2;
        let mut by_idx: std::collections::BTreeMap<usize, TimeJumpInsert> = std::collections::BTreeMap::new();
        for tj in &self.time_jumps {
            let Some(idx) = ordered.iter().position(|c| c.clip_id == tj.after_clip_id) else {
                continue;
            };
            if idx > max_idx {
                continue;
            }
            let black_ms = tj.black_duration_ms.clamp(200, 5000);
            let card_ms = tj.card_duration_ms.min(5000);
            let mode = if tj.mode == "cinematic_title_card" {
                "cinematic_title_card".to_string()
            } else {
                "short_black_card".to_string()
            };
            if let Some(existing) = by_idx.get_mut(&idx) {
                if existing.time_text.is_empty() && !tj.time_text.trim().is_empty() {
                    existing.time_text = tj.time_text.trim().to_string();
                }
                if existing.location_text.is_empty() && !tj.location_text.trim().is_empty() {
                    existing.location_text = tj.location_text.trim().to_string();
                }
                existing.dedupe_scene_card = existing.dedupe_scene_card || tj.dedupe_scene_card;
            } else {
                by_idx.insert(
                    idx,
                    TimeJumpInsert {
                        insert_id: tj.insert_id.clone(),
                        after_clip_id: tj.after_clip_id.clone(),
                        mode,
                        black_duration_ms: black_ms,
                        card_duration_ms: card_ms,
                        time_text: tj.time_text.trim().to_string(),
                        location_text: tj.location_text.trim().to_string(),
                        dedupe_scene_card: tj.dedupe_scene_card,
                    },
                );
            }
        }
        by_idx.into_iter().collect()
    }

    /// 返回去重跳时插黑产生的时间偏移点列表 `(cut_ms, added_black_ms)`，与渲染/剪映/分轨严格对齐。
    pub fn time_jump_shifts_ms(&self) -> Vec<(u64, u64)> {
        let jumps = self.resolved_time_jumps();
        if jumps.is_empty() {
            return Vec::new();
        }
        let Some(vtrack) = self.primary_video_track() else {
            return Vec::new();
        };
        let fps = if self.fps > 1.0 { self.fps } else { 30.0 };
        let mut ordered = vtrack.clips.clone();
        ordered.sort_by_key(|c| c.start_ms);
        let mut shifts = Vec::new();
        for (idx, tj) in &jumps {
            if *idx + 1 >= ordered.len() {
                continue;
            }
            let gap = ordered[*idx + 1]
                .start_ms
                .saturating_sub(ordered[*idx].end_ms());
            if gap < tj.black_duration_ms {
                let black_frames = ((tj.black_duration_ms as f64) * fps / 1000.0)
                    .round()
                    .max(1.0);
                let add_ms = (black_frames * 1000.0 / fps).round() as u64;
                shifts.push((ordered[*idx].end_ms(), add_ms));
            }
        }
        shifts
    }

    pub fn shift_ms_for_time_jumps(&self, ms: u64) -> u64 {
        let shifts = self.time_jump_shifts_ms();
        if shifts.is_empty() {
            return ms;
        }
        let mut extra = 0u64;
        for (cut_ms, add_ms) in shifts {
            if ms >= cut_ms {
                extra = extra.saturating_add(add_ms);
            }
        }
        ms.saturating_add(extra)
    }

    /// 投影区间到插入跳时黑场后的成片时钟；起点 `>=`、终点严格 `>`，跨切点则截断于黑场前。
    pub fn shift_interval_for_time_jumps(&self, start_ms: u64, end_ms: u64) -> Option<(u64, u64)> {
        if end_ms <= start_ms {
            return None;
        }
        let shifts = self.time_jump_shifts_ms();
        if shifts.is_empty() {
            return Some((start_ms, end_ms));
        }
        let s_raw = start_ms;
        let mut e_raw = end_ms;
        for &(cut_ms, _) in &shifts {
            if s_raw < cut_ms && cut_ms < e_raw {
                e_raw = cut_ms;
                break;
            }
        }
        if e_raw <= s_raw {
            return None;
        }
        let shift_at = |ms: u64, strict: bool| -> u64 {
            let mut extra = 0u64;
            for &(cut_ms, add_ms) in &shifts {
                if if strict { ms > cut_ms } else { ms >= cut_ms } {
                    extra = extra.saturating_add(add_ms);
                }
            }
            ms.saturating_add(extra)
        };
        let s_out = shift_at(s_raw, false);
        let e_out = shift_at(e_raw, true);
        (e_out > s_out).then_some((s_out, e_out))
    }

    pub fn rendered_total_duration_ms(&self) -> u64 {
        let base = self.total_duration_ms();
        let fps = if self.fps > 1.0 { self.fps } else { 30.0 };
        let extra_ms: u64 = self
            .time_jump_shifts_ms()
            .into_iter()
            .map(|(_, add_ms)| add_ms)
            .fold(0u64, u64::saturating_add);
        let freeze_ms = self
            .ending_preset
            .as_ref()
            .filter(|e| e.enabled && base > 0)
            .map(|e| {
                let clamped = e.freeze_duration_ms.clamp(200, 3000);
                let frames = ((clamped as f64) * fps / 1000.0).round().max(1.0);
                (frames * 1000.0 / fps).round() as u64
            })
            .unwrap_or(0);
        base.saturating_add(extra_ms).saturating_add(freeze_ms)
    }

    pub fn planned_picture_spans(&self) -> Vec<super::shot_qc::PlannedPictureSpan> {
        let mut spans = Vec::new();
        let fps = if self.fps > 1.0 { self.fps } else { 30.0 };
        let jumps = self.resolved_time_jumps();
        let mut shift_ms = 0u64;
        if !jumps.is_empty() {
            if let Some(vtrack) = self.primary_video_track() {
                let mut ordered = vtrack.clips.clone();
                ordered.sort_by_key(|c| c.start_ms);
                for (idx, tj) in &jumps {
                    let gap = ordered[idx + 1].start_ms.saturating_sub(ordered[*idx].end_ms());
                    if gap < tj.black_duration_ms {
                        let black_frames = ((tj.black_duration_ms as f64) * fps / 1000.0).round().max(1.0);
                        let add_ms = (black_frames * 1000.0 / fps).round() as u64;
                        let start = ordered[*idx].end_ms().saturating_add(shift_ms);
                        spans.push(super::shot_qc::PlannedPictureSpan {
                            start_ms: start,
                            end_ms: start.saturating_add(add_ms),
                            kind: "planned_black".to_string(),
                        });
                        shift_ms = shift_ms.saturating_add(add_ms);
                    }
                }
            }
        }
        if let Some(ep) = self.ending_preset.as_ref().filter(|e| e.enabled) {
            let total = self.rendered_total_duration_ms();
            let base = self.total_duration_ms().saturating_add(shift_ms);
            if total > base && ep.freeze_duration_ms >= 200 {
                spans.push(super::shot_qc::PlannedPictureSpan {
                    start_ms: base,
                    end_ms: total,
                    kind: "planned_freeze".to_string(),
                });
            }
        }
        spans
    }

    pub fn primary_video_track(&self) -> Option<&Track> {
        self.tracks.iter().find(|t| t.kind == "video")
    }

    pub fn primary_video_track_mut(&mut self) -> Option<&mut Track> {
        self.tracks.iter_mut().find(|t| t.kind == "video")
    }

    pub fn find_media(&self, media_id: &str) -> Option<&MediaAsset> {
        self.source_media.iter().find(|m| m.media_id == media_id)
    }

    pub fn touch(&mut self) {
        self.updated_at = now_iso();
    }
}

pub fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// Deterministic UUIDv4-formatted hex string derived from SHA-256 of `(seed, key)`.
pub fn stable_uuid(seed: &str, key: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(seed.as_bytes());
    hasher.update(b":");
    hasher.update(key.as_bytes());
    let digest = hasher.finalize();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Uuid::from_bytes(bytes).to_string()
}

pub fn infer_aspect_and_safe_zone(width: u32, height: u32) -> (String, String) {
    if width < height {
        ("9:16".to_string(), "short_drama_vertical".to_string())
    } else if width == height {
        ("1:1".to_string(), "standard".to_string())
    } else {
        ("16:9".to_string(), "standard".to_string())
    }
}

pub fn init_project_from_media(name: Option<String>, asset: MediaAsset) -> ProjectFile {
    init_project_from_media_list(name, vec![asset]).expect("single-asset init should succeed")
}

pub fn init_project_from_media_list(
    name: Option<String>,
    assets: Vec<MediaAsset>,
) -> Result<ProjectFile, EditorError> {
    if assets.is_empty() {
        return Err(EditorError::invalid_input("至少需要一个本地视频文件"));
    }
    if assets.len() > MAX_TRACK_CLIPS {
        return Err(EditorError::track_clip_limit("v1", assets.len()));
    }
    let first = &assets[0];
    let file_stem = Path::new(&first.path)
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("未命名短剧")
        .to_string();
    let project_name = name.filter(|s| !s.trim().is_empty()).unwrap_or(file_stem);
    let project_id = stable_uuid("proj", &format!("{}:{}", first.path, now_iso()));
    let (aspect_ratio, platform_safe_zone) = infer_aspect_and_safe_zone(first.width, first.height);
    let fps = if first.fps > 1.0 { first.fps } else { 30.0 };
    let width = first.width.max(2);
    let height = first.height.max(2);

    let mut source_media: Vec<MediaAsset> = Vec::new();
    let mut seen_media: HashSet<String> = HashSet::new();
    let mut clips: Vec<TrackClip> = Vec::with_capacity(assets.len());
    let mut cursor: u64 = 0;

    for (idx, asset) in assets.into_iter().enumerate() {
        let dur = asset.duration_ms.max(100);
        let label = Path::new(&asset.path)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("原片")
            .to_string();
        clips.push(TrackClip {
            clip_id: format!("clip_{}", idx + 1),
            media_id: asset.media_id.clone(),
            label,
            start_ms: cursor,
            duration_ms: dur,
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
        cursor = cursor.saturating_add(dur);
        if seen_media.insert(asset.media_id.clone()) {
            source_media.push(asset);
        }
    }

    let track = Track {
        track_id: "v1".to_string(),
        kind: "video".to_string(),
        name: "主视频轨 V1".to_string(),
        locked: false,
        muted: false,
        volume: 1.0,
        clips,
    };

    Ok(ProjectFile {
        schema_version: SCHEMA_VERSION.to_string(),
        project_id,
        name: project_name,
        revision: 1,
        fps,
        width,
        height,
        aspect_ratio,
        platform_safe_zone,
        packaging: Default::default(),
        script_context: None,
        target_lufs: -16.0,
        source_media,
        tracks: vec![track],
        subtitles: Vec::new(),
        overlays: Vec::new(),
        audio_clips: Vec::new(),
        audio_mix: AudioMixSettings::default(),
        audio_tracks: Vec::new(),
        score_plan: None,
        project_score: None,
        time_jumps: Vec::new(),
        ending_preset: None,
        introduced_characters: Vec::new(),
        markers: Vec::new(),
        findings: Vec::new(),
        pending_drafts: Vec::new(),
        last_analysis: None,
        last_rhythm: None,
        last_contact_sheets: Vec::new(),
        undo_stack: Vec::new(),
        redo_stack: Vec::new(),
        last_render: None,
        last_jianying_export: None,
        last_stems_export: None,
        last_clips_zip_export: None,
        cloud_binding: None,
        cloud_characters: Vec::new(),
        last_polish_review: None,
        review_notes: Vec::new(),
        updated_at: now_iso(),
    })
}

pub fn init_project_from_cloud_clips(
    name: String,
    clips_input: Vec<CloudTrackClipInput>,
    markers: Vec<TimelineMarker>,
    binding: CloudBinding,
) -> Result<ProjectFile, EditorError> {
    if clips_input.is_empty() {
        return Err(EditorError::invalid_input("所选分集暂无可拉取的视频片段"));
    }
    if clips_input.len() > MAX_TRACK_CLIPS {
        return Err(EditorError::track_clip_limit("v1", clips_input.len()));
    }
    let first = &clips_input[0].asset;
    let project_name = if name.trim().is_empty() {
        binding.project_title.clone()
    } else {
        name.trim().chars().take(80).collect()
    };
    let project_id = stable_uuid(
        "cloud_proj",
        &format!("{}:{}:{}", binding.project_id, first.path, now_iso()),
    );
    let (aspect_ratio, platform_safe_zone) = infer_aspect_and_safe_zone(first.width, first.height);
    let fps = if first.fps > 1.0 { first.fps } else { 30.0 };
    let width = first.width.max(2);
    let height = first.height.max(2);

    let mut source_media: Vec<MediaAsset> = Vec::new();
    let mut seen_media: HashSet<String> = HashSet::new();
    let mut clips: Vec<TrackClip> = Vec::with_capacity(clips_input.len());
    let mut plans: Vec<Option<CloudFlashbackPlan>> = Vec::with_capacity(clips_input.len());
    let mut asset_durations: Vec<u64> = Vec::with_capacity(clips_input.len());
    let mut cursor: u64 = 0;

    for (idx, item) in clips_input.into_iter().enumerate() {
        let (source_in_ms, dur) = resolve_clip_trim_window(
            item.asset.duration_ms,
            item.selection_start_ms,
            item.selection_end_ms,
        );
        asset_durations.push(item.asset.duration_ms);
        plans.push(item.flashback_plan);
        clips.push(TrackClip {
            clip_id: format!("clip_{}", idx + 1),
            media_id: item.asset.media_id.clone(),
            label: item.label,
            start_ms: cursor,
            duration_ms: dur,
            source_in_ms,
            speed: 1.0,
            volume: 1.0,
            muted: false,
            locked: false,
            fade_in_ms: 0,
            fade_out_ms: 0,
            flip_horizontal: false,
            rotation: 0,
            cloud_ref: Some(item.cloud_ref),
            transition: None,
            transition_duration_ms: None,
            visual_effect: None,
            flashback_spans: None,
        });
        cursor = cursor.saturating_add(dur);
        if seen_media.insert(item.asset.media_id.clone()) {
            source_media.push(item.asset);
        }
    }
    apply_cloud_flashback_and_transitions(&mut clips, &plans, &asset_durations);

    let mut kept_markers = markers;
    kept_markers.truncate(MAX_TIMELINE_MARKERS);

    let track = Track {
        track_id: "v1".to_string(),
        kind: "video".to_string(),
        name: "主视频轨 V1".to_string(),
        locked: false,
        muted: false,
        volume: 1.0,
        clips,
    };

    Ok(ProjectFile {
        schema_version: SCHEMA_VERSION.to_string(),
        project_id,
        name: project_name,
        revision: 1,
        fps,
        width,
        height,
        aspect_ratio,
        platform_safe_zone,
        packaging: Default::default(),
        script_context: None,
        target_lufs: -16.0,
        source_media,
        tracks: vec![track],
        subtitles: Vec::new(),
        overlays: Vec::new(),
        audio_clips: Vec::new(),
        audio_mix: AudioMixSettings::default(),
        audio_tracks: Vec::new(),
        score_plan: None,
        project_score: None,
        time_jumps: Vec::new(),
        ending_preset: None,
        introduced_characters: Vec::new(),
        markers: kept_markers,
        findings: Vec::new(),
        pending_drafts: Vec::new(),
        last_analysis: None,
        last_rhythm: None,
        last_contact_sheets: Vec::new(),
        undo_stack: Vec::new(),
        redo_stack: Vec::new(),
        last_render: None,
        last_jianying_export: None,
        last_stems_export: None,
        last_clips_zip_export: None,
        cloud_binding: Some(binding),
        cloud_characters: Vec::new(),
        last_polish_review: None,
        review_notes: Vec::new(),
        updated_at: now_iso(),
    })
}

pub fn append_media_to_project(
    project: &mut ProjectFile,
    assets: Vec<MediaAsset>,
) -> Result<Vec<TrackClip>, EditorError> {
    if assets.is_empty() {
        return Err(EditorError::invalid_input("至少需要选择一个要追加的视频文件"));
    }
    let track = project
        .primary_video_track()
        .ok_or_else(|| EditorError::not_found("当前工程缺少主视频轨 V1"))?;
    if track.locked {
        return Err(EditorError::locked_target("主视频轨已锁定，无法追加片段"));
    }
    let new_total = track.clips.len() + assets.len();
    if new_total > MAX_TRACK_CLIPS {
        return Err(EditorError::track_clip_limit(&track.track_id, new_total));
    }

    push_project_snapshot(project, format!("追加 {} 个视频片段", assets.len()));

    let mut existing_clip_ids: HashSet<String> = project
        .tracks
        .iter()
        .flat_map(|t| t.clips.iter().map(|c| c.clip_id.clone()))
        .collect();
    let mut existing_media_ids: HashSet<String> = project
        .source_media
        .iter()
        .map(|m| m.media_id.clone())
        .collect();

    let mut cursor = project.total_duration_ms();
    let mut seq = project
        .primary_video_track()
        .map(|t| t.clips.len() + 1)
        .unwrap_or(1);
    let mut added = Vec::with_capacity(assets.len());

    for asset in assets {
        let dur = asset.duration_ms.max(100);
        let label = Path::new(&asset.path)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("原片")
            .to_string();
        let mut clip_id = format!("clip_{seq}");
        while existing_clip_ids.contains(&clip_id) {
            seq += 1;
            clip_id = format!("clip_{seq}");
        }
        existing_clip_ids.insert(clip_id.clone());
        seq += 1;

        let clip = TrackClip {
            clip_id,
            media_id: asset.media_id.clone(),
            label,
            start_ms: cursor,
            duration_ms: dur,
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
        };
        cursor = cursor.saturating_add(dur);
        added.push(clip);
        if existing_media_ids.insert(asset.media_id.clone()) {
            project.source_media.push(asset);
        }
    }

    if let Some(v_track) = project.primary_video_track_mut() {
        v_track.clips.extend(added.clone());
    }
    project.revision = project.revision.saturating_add(1);
    project.touch();
    Ok(added)
}

pub fn load_project(path: &Path) -> Result<ProjectFile, EditorError> {
    let raw = fs::read_to_string(path).map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            EditorError::not_found(format!("找不到工程文件: {}", path.display()))
        } else {
            EditorError::io_error(format!("读取工程文件失败: {err}"))
        }
    })?;
    serde_json::from_str::<ProjectFile>(&raw)
        .map_err(|err| EditorError::invalid_input(format!("工程文件 JSON 格式无效: {err}")))
}

pub fn save_project_atomic(path: &Path, project: &ProjectFile) -> Result<(), EditorError> {
    let clean_path = dunce::simplified(path);
    if let Some(parent) = clean_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|err| EditorError::io_error(format!("创建工程目录失败: {err}")))?;
    }
    let parent = clean_path.parent().unwrap_or_else(|| Path::new("."));
    let tmp_name = format!(
        ".{}.tmp-{}",
        clean_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("project"),
        Uuid::new_v4()
    );
    let tmp_path = parent.join(tmp_name);
    let serialized = serde_json::to_string_pretty(project)
        .map_err(|err| EditorError::io_error(format!("序列化工程失败: {err}")))?;
    {
        let mut file = fs::File::create(&tmp_path)
            .map_err(|err| EditorError::io_error(format!("写入临时工程文件失败: {err}")))?;
        file.write_all(serialized.as_bytes())
            .map_err(|err| EditorError::io_error(format!("写入工程内容失败: {err}")))?;
        file.sync_all()
            .map_err(|err| EditorError::io_error(format!("刷盘失败: {err}")))?;
    }
    fs::rename(&tmp_path, clean_path).map_err(|err| {
        let _ = fs::remove_file(&tmp_path);
        EditorError::io_error(format!("原子替换工程文件失败: {err}"))
    })?;
    Ok(())
}

/// Canonical project directory for locally managed `.hmproj.json` files.
pub fn editor_data_root() -> Result<PathBuf, EditorError> {
    let home = dirs::home_dir().ok_or_else(|| EditorError::io_error("无法读取用户主目录"))?;
    Ok(home.join(".huimeng").join("editor"))
}

pub fn default_project_path_for_video(video_path: &Path) -> Result<PathBuf, EditorError> {
    let stem = video_path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("project");
    let sanitized: String = stem
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' || c as u32 >= 0x4e00 {
                c
            } else {
                '_'
            }
        })
        .collect();
    let short_hash = &stable_uuid("projpath", &video_path.to_string_lossy())[..8];
    Ok(editor_data_root()?
        .join("projects")
        .join(format!("{sanitized}-{short_hash}"))
        .join("project.hmproj.json"))
}

pub fn cloud_project_path(project_id: i64, slug: &str) -> Result<PathBuf, EditorError> {
    let sanitized: String = slug
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' || c as u32 >= 0x4e00 {
                c
            } else {
                '_'
            }
        })
        .take(32)
        .collect();
    let safe_slug = sanitized.trim_matches('_');
    let slug_part = if safe_slug.is_empty() {
        "project"
    } else {
        safe_slug
    };
    let short_id = &Uuid::new_v4().to_string()[..8];
    Ok(editor_data_root()?
        .join("projects")
        .join(format!("cloud-p{project_id}-{slug_part}-{short_id}"))
        .join("project.hmproj.json"))
}

pub fn default_archive_dir() -> Option<PathBuf> {
    let home = dirs::home_dir()?;
    Some(home.join("Movies").join("Huimeng"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_zone_matches_huimeng_cloud_contract() {
        assert_eq!(
            safe_zone_margins(1080, 1920, "short_drama_vertical"),
            (54, 130, 154, 422)
        );
        assert_eq!(
            safe_zone_margins(1920, 1080, "standard"),
            (86, 86, 65, 103)
        );
        assert_eq!(
            resolve_overlay_box(
                "callout_badge",
                NineGridAnchor::UpperRight,
                220,
                72,
                1080,
                1920,
                "short_drama_vertical"
            ),
            (1080 - 130 - 220, 154)
        );
        assert_eq!(
            resolve_overlay_box(
                "callout_badge",
                NineGridAnchor::LowerLeft,
                220,
                72,
                1920,
                1080,
                "standard"
            ),
            (86, 1080 - 103 - 72)
        );
    }

    #[test]
    fn original_audio_is_the_default_without_overriding_saved_mix() {
        for mix in [
            AudioMixSettings::default(),
            serde_json::from_str::<AudioMixSettings>("{}").unwrap(),
        ] {
            assert_eq!(mix.original_volume, 1.0);
            assert!(!mix.mute_original_audio);
            assert!(!mix.duck_original_on_dub);
        }
        let saved: AudioMixSettings = serde_json::from_value(serde_json::json!({
            "mute_original_audio": true, "duck_original_on_dub": true, "original_volume": 0.65
        })).unwrap();
        assert!(saved.mute_original_audio && saved.duck_original_on_dub);
        assert_eq!(saved.original_volume, 0.65);
    }

    #[test]
    fn atomic_project_roundtrip_preserves_state() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("demo.hmproj.json");
        let asset = MediaAsset {
            media_id: "m1".into(),
            path: "/tmp/demo.mp4".into(),
            duration_ms: 8000,
            width: 1080,
            height: 1920,
            fps: 30.0,
            has_audio: true,
            size_bytes: 1024,
            sha256_prefix: "abcd".into(),
            preview: None,
        };
        let proj = init_project_from_media(Some("测试短剧".into()), asset);
        assert_eq!(proj.aspect_ratio, "9:16");
        assert_eq!(proj.platform_safe_zone, "short_drama_vertical");
        save_project_atomic(&path, &proj).unwrap();
        let loaded = load_project(&path).unwrap();
        assert_eq!(loaded.project_id, proj.project_id);
        assert_eq!(loaded.name, "测试短剧");
        assert_eq!(loaded.total_duration_ms(), 8000);
        assert!(loaded.audio_clips.is_empty());
        assert!(!loaded.audio_mix.mute_original_audio);
        assert!(!loaded.audio_mix.duck_original_on_dub);
        assert_eq!(loaded.audio_mix.original_volume, 1.0);
    }

    #[test]
    fn multi_clip_init_and_append_sequences_clips_and_supports_undo() {
        let mk = |id: &str, path: &str, dur: u64| MediaAsset {
            media_id: id.into(),
            path: path.into(),
            duration_ms: dur,
            width: 854,
            height: 480,
            fps: 24.0,
            has_audio: true,
            size_bytes: 1024,
            sha256_prefix: id.into(),
            preview: None,
        };
        let mut proj = init_project_from_media_list(
            Some("冲破测试".into()),
            vec![mk("m1", "/tmp/001.mp4", 4000), mk("m2", "/tmp/002.mp4", 1500)],
        )
        .unwrap();
        assert_eq!(proj.tracks[0].clips.len(), 2);
        assert_eq!(proj.tracks[0].clips[0].start_ms, 0);
        assert_eq!(proj.tracks[0].clips[1].start_ms, 4000);
        assert_eq!(proj.total_duration_ms(), 5500);
        assert_eq!(proj.source_media.len(), 2);

        let added = append_media_to_project(
            &mut proj,
            vec![mk("m2", "/tmp/002.mp4", 1500), mk("m3", "/tmp/003.mp4", 3000)],
        )
        .unwrap();
        assert_eq!(added.len(), 2);
        assert_eq!(proj.revision, 2);
        assert_eq!(proj.tracks[0].clips.len(), 4);
        assert_eq!(proj.tracks[0].clips[2].start_ms, 5500);
        assert_eq!(proj.tracks[0].clips[3].start_ms, 7000);
        assert_eq!(proj.total_duration_ms(), 10000);
        // Existing m2 must not duplicate in source_media.
        assert_eq!(proj.source_media.len(), 3);

        let rev = crate::editor_core::draft::undo_last(&mut proj).unwrap();
        assert_eq!(rev, 3);
        assert_eq!(proj.tracks[0].clips.len(), 2);
        assert_eq!(proj.total_duration_ms(), 5500);
    }

    #[test]
    fn legacy_project_deserializes_with_empty_score_and_redo_defaults() {
        let mut proj = init_project_from_media(
            Some("旧工程".into()),
            MediaAsset {
                media_id: "m1".into(),
                path: "/tmp/old.mp4".into(),
                duration_ms: 6000,
                width: 1280,
                height: 720,
                fps: 24.0,
                has_audio: true,
                size_bytes: 512,
                sha256_prefix: "old".into(),
                preview: None,
            },
        );
        proj.audio_mix.bgm_volume = 0.42;
        let mut raw = serde_json::to_value(&proj).unwrap();
        let obj = raw.as_object_mut().unwrap();
        obj.remove("score_plan");
        obj.remove("project_score");
        obj.remove("redo_stack");
        obj.remove("audio_tracks");

        let loaded: ProjectFile = serde_json::from_value(raw).unwrap();
        assert!(loaded.score_plan.is_none());
        assert!(loaded.project_score.is_none());
        assert!(loaded.redo_stack.is_empty());
        assert!(loaded.audio_tracks.is_empty());
        assert_eq!(effective_audio_track_state(&loaded, "a3"), (false, 0.42, false));
    }

    #[test]
    fn score_plan_validation_and_solo_effective_audio_state() {
        let mut proj = init_project_from_media(
            Some("配乐测试".into()),
            MediaAsset {
                media_id: "m1".into(),
                path: "/tmp/s.mp4".into(),
                duration_ms: 10_000,
                width: 1280,
                height: 720,
                fps: 24.0,
                has_audio: true,
                size_bytes: 1024,
                sha256_prefix: "s".into(),
                preview: None,
            },
        );
        proj.audio_mix.original_volume = 0.8;
        proj.audio_mix.bgm_volume = 0.35;
        proj.audio_tracks.push(AudioTrackMeta {
            track_id: "a3".into(),
            name: "背景音乐".into(),
            role: "bgm".into(),
            muted: false,
            solo: true,
            locked: true,
            volume: 0.99,
        });
        assert_eq!(effective_audio_track_state(&proj, "a1"), (true, 0.8, false));
        assert_eq!(effective_audio_track_state(&proj, "a2"), (true, 1.0, false));
        assert_eq!(effective_audio_track_state(&proj, "a3"), (false, 0.35, true));

        let valid = ScorePlan {
            cues: vec![
                ScoreCue {
                    title: "开场".into(),
                    reason: "铺垫氛围".into(),
                    music_prompt: "低沉弦乐".into(),
                    action: "add".into(),
                    start_ms: 0,
                    end_ms: 5000,
                    locked: false,
                    bed_id: None,
                    bed_in_ms: 0,
                    music_id: None,
                    music_in_ms: 0,
                    auto_mix: true,
                    gain: 0.3,
                    fade_in_ms: 300,
                    return_ms: 400,
                    local_bed_path: None,
                    local_music_path: None,
                    local_source: Some("local_library".into()),
                },
                ScoreCue {
                    title: "留白".into(),
                    reason: "保留对白".into(),
                    music_prompt: "".into(),
                    action: "silence".into(),
                    start_ms: 5000,
                    end_ms: 10_000,
                    locked: true,
                    bed_id: None,
                    bed_in_ms: 0,
                    music_id: None,
                    music_in_ms: 0,
                    auto_mix: false,
                    gain: 0.0,
                    fade_in_ms: 0,
                    return_ms: 0,
                    local_bed_path: None,
                    local_music_path: None,
                    local_source: None,
                },
            ],
            source_key: compute_score_source_key(&proj),
            materialized: Some(false),
            created_track_ids: None,
        };
        assert!(validate_score_plan(&valid).is_ok());

        let mut overlap = valid;
        overlap.cues[1].start_ms = 4999;
        assert!(validate_score_plan(&overlap).is_err());
    }

    #[test]
    fn legacy_track_clip_defaults_flip_and_rotation() {
        let proj = init_project_from_media(
            Some("变换兼容".into()),
            MediaAsset {
                media_id: "m1".into(),
                path: "/tmp/t.mp4".into(),
                duration_ms: 4000,
                width: 1280,
                height: 720,
                fps: 24.0,
                has_audio: true,
                size_bytes: 100,
                sha256_prefix: "t".into(),
                preview: None,
            },
        );
        let mut raw = serde_json::to_value(&proj).unwrap();
        let clip_obj = raw["tracks"][0]["clips"][0].as_object_mut().unwrap();
        clip_obj.remove("flip_horizontal");
        clip_obj.remove("rotation");
        let parsed: ProjectFile = serde_json::from_value(raw).unwrap();
        assert!(!parsed.tracks[0].clips[0].flip_horizontal);
        assert_eq!(parsed.tracks[0].clips[0].rotation, 0);
    }

    #[test]
    fn p1_fields_omit_when_unset_and_resolve_planned_spans() {
        let mut proj = init_project_from_media_list(
            Some("P1兼容".into()),
            vec![
                MediaAsset {
                    media_id: "m1".into(),
                    path: "/tmp/a.mp4".into(),
                    duration_ms: 1000,
                    width: 1280,
                    height: 720,
                    fps: 30.0,
                    has_audio: true,
                    size_bytes: 100,
                    sha256_prefix: "a".into(),
                    preview: None,
                },
                MediaAsset {
                    media_id: "m2".into(),
                    path: "/tmp/b.mp4".into(),
                    duration_ms: 1000,
                    width: 1280,
                    height: 720,
                    fps: 30.0,
                    has_audio: true,
                    size_bytes: 100,
                    sha256_prefix: "b".into(),
                    preview: None,
                },
            ],
        )
        .unwrap();
        let val = serde_json::to_value(&proj).unwrap();
        assert!(val.get("time_jumps").is_none());
        assert!(val.get("ending_preset").is_none());
        assert!(val["audio_mix"].get("bgm_seamless_non_overlap").is_none());
        assert!(val["audio_mix"].get("audio_finish_preset").is_none());
        assert!(val["audio_mix"].get("dialogue_space_filter").is_none());
        assert!(val["audio_mix"].get("ambient_bed_lpf_hz").is_none());
        assert_eq!(proj.rendered_total_duration_ms(), 2000);
        assert!(proj.planned_picture_spans().is_empty());

        let c1 = proj.tracks[0].clips[0].clip_id.clone();
        proj.time_jumps.push(TimeJumpInsert {
            insert_id: "tj1".into(),
            after_clip_id: c1,
            mode: "short_black_card".into(),
            black_duration_ms: 500,
            card_duration_ms: 1500,
            time_text: "次日".into(),
            location_text: String::new(),
            dedupe_scene_card: true,
        });
        proj.ending_preset = Some(EpisodeEndingPreset {
            enabled: true,
            ..Default::default()
        });
        assert_eq!(proj.rendered_total_duration_ms(), 3300);
        let spans = proj.planned_picture_spans();
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[0].kind, "planned_black");
        assert_eq!(spans[1].kind, "planned_freeze");
        assert_eq!(audio_stem_group_for_track("a4"), "ambient");
        assert_eq!(audio_stem_group_for_track("a5"), "sfx");
        assert_eq!(audio_stem_group_for_track("a6"), "sfx");
    }

    #[test]
    fn shift_interval_for_time_jumps_truncates_straddling_and_shifts_strictly() {
        let mut proj = init_project_from_media_list(
            None,
            vec![
                MediaAsset {
                    media_id: "m1".into(),
                    path: "/tmp/a.mp4".into(),
                    duration_ms: 1000,
                    width: 1280,
                    height: 720,
                    fps: 25.0,
                    has_audio: true,
                    size_bytes: 1,
                    sha256_prefix: "a".into(),
                    preview: None,
                },
                MediaAsset {
                    media_id: "m2".into(),
                    path: "/tmp/b.mp4".into(),
                    duration_ms: 1000,
                    width: 1280,
                    height: 720,
                    fps: 25.0,
                    has_audio: true,
                    size_bytes: 1,
                    sha256_prefix: "b".into(),
                    preview: None,
                },
            ],
        )
        .unwrap();
        let c1 = proj.tracks[0].clips[0].clip_id.clone();
        proj.time_jumps.push(TimeJumpInsert {
            insert_id: "tj_cut".into(),
            after_clip_id: c1,
            mode: "short_black_card".into(),
            black_duration_ms: 520,
            card_duration_ms: 1200,
            time_text: "次日".into(),
            location_text: String::new(),
            dedupe_scene_card: true,
        });
        assert_eq!(proj.shift_interval_for_time_jumps(0, 1000), Some((0, 1000)));
        assert_eq!(proj.shift_interval_for_time_jumps(800, 1400), Some((800, 1000)));
        assert_eq!(proj.shift_interval_for_time_jumps(1000, 1500), Some((1520, 2020)));
        assert_eq!(proj.shift_interval_for_time_jumps(500, 500), None);
    }
}
