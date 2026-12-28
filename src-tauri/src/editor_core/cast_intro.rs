//! 人物卡和变速共用一次草案，分析依据是剪前时码，落轨和避让均以成片时码为准。
use super::{
    artwork,
    ffmpeg::FfmpegTools,
    intro_faces::{self, Bounds, Sighting},
    model::{
        stable_uuid, EditorError, NineGridAnchor as Anchor, OverlayItem, ProjectFile, TrackClip,
    },
    script_context,
    smart_polish::SmartPlan,
    speed_policy::SpeedStrategy,
    styles::{Design, Frame},
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;

const MIN_MS: u64 = 1700;
const IDEAL_MS: u64 = 3000;
const GAP: u64 = 140;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Intro {
    /// 预览用剪前时码；采纳后的时码单独保存以便与变速时钟交叉验证。
    pub item: OverlayItem,
    pub output_start_ms: u64,
    pub output_end_ms: u64,
    pub evidence: String,
    pub confidence: u8,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SceneCard {
    /// 预览用剪前时码；采纳后的时码单独保存以便与变速时钟交叉验证。
    pub item: OverlayItem,
    pub output_start_ms: u64,
    pub output_end_ms: u64,
    pub reason: String,
}

fn key(name: &str) -> String {
    name.chars()
        .filter(|c| !c.is_whitespace())
        .flat_map(char::to_lowercase)
        .collect()
}

fn locked(p: &ProjectFile) -> bool {
    p.tracks
        .iter()
        .any(|t| t.locked && (t.track_id == "t1" || t.kind == "overlay"))
}

fn already(p: &ProjectFile, name: &str) -> bool {
    let target = key(name);
    p.overlays
        .iter()
        .any(|v| v.slot_type == "character_intro" && key(&v.text) == target)
        || p.introduced_characters
            .iter()
            .any(|n| key(n) == target)
}

pub fn set_introduced_characters(p: &mut ProjectFile, names: Vec<String>) {
    let mut seen = std::collections::HashSet::new();
    let mut cleaned = Vec::new();
    for raw in names {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let k = key(trimmed);
        if !k.is_empty() && seen.insert(k) {
            cleaned.push(trimmed.chars().take(32).collect());
        }
    }
    p.introduced_characters = cleaned;
}

pub fn effective_min_ms(p: &ProjectFile, strategy: &SpeedStrategy) -> u64 {
    if super::speed_policy::is_landscape_16_9(p.width, p.height) {
        strategy.intro_min_duration_ms.unwrap_or(400).clamp(400, 1700)
    } else {
        strategy
            .intro_min_duration_ms
            .unwrap_or(MIN_MS)
            .clamp(1200, 2500)
    }
}

pub fn roster(p: &ProjectFile, strategy: &SpeedStrategy) -> Vec<String> {
    if !strategy.auto_intros || locked(p) {
        return vec![];
    }
    let Some(ctx) = script_context::current(p) else {
        return vec![];
    };
    let mut names = Vec::<String>::new();
    for name in &ctx.characters {
        if !already(p, name) && !names.iter().any(|n| key(n) == key(name)) {
            names.push(name.clone());
        }
    }
    names
}

pub fn clues(p: &ProjectFile, names: &[String]) -> Vec<Value> {
    let Some(ctx) = script_context::current(p) else {
        return vec![];
    };
    names
        .iter()
        .map(|n| {
            let role = ctx.cast.iter().find(|r| &r.name == n);
            let nk = key(n);
            let cloud_char = p.cloud_characters.iter().find(|c| key(&c.name) == nk);
            let mut obj = json!({
                "name": n,
                "identity": role.map(|r| &r.identity),
                "clue": role.map(|r| &r.clue),
            });
            if let Some(vc) = cloud_char
                .map(|c| c.visual_clue.trim())
                .filter(|s| !s.is_empty())
            {
                obj["visual_clue"] = json!(vc);
            }
            obj
        })
        .collect()
}

pub(super) fn card(p: &ProjectFile, name: &str, start_ms: u64, end_ms: u64) -> Option<OverlayItem> {
    let ctx = script_context::current(p)?;
    let mut design = Design::default();
    if let Some(role) = ctx.cast.iter().find(|r| r.name == name) {
        for (k, v) in [("subtitle", &role.identity), ("badge", &role.badge)] {
            if !v.trim().is_empty() {
                design.fields.insert(k.into(), v.clone());
            }
        }
    }
    // 使用工程已选主题；未选定专用主题时按本剧推荐包定调。
    let code = if p.packaging.pack_code == super::styles::Packaging::default().pack_code {
        &ctx.recommended_pack
    } else {
        &p.packaging.pack_code
    };
    design.pack_code = Some(code.clone());
    design.animation = Some("auto".into());
    if name.chars().count() > 8 {
        design.theme_overrides.orientation = Some("horizontal".into());
    }
    let mut item = OverlayItem {
        overlay_id: stable_uuid(&p.project_id, &format!("intro:{}", key(name))),
        slot_type: "character_intro".into(),
        text: name.to_owned(),
        start_ms,
        end_ms,
        anchor: Anchor::MiddleLeft,
        design: Some(design),
        style_preset: code.clone(),
        fg_color: String::new(),
        bg_color: String::new(),
    };
    let palette = p.packaging.card(&item).ok()?.palette;
    item.fg_color = palette.primary_color;
    item.bg_color = palette.bg_color;
    Some(item)
}

fn available(mut spans: Vec<(u64, u64)>, occupied: &[(u64, u64)]) -> Vec<(u64, u64)> {
    for &(a, b) in occupied {
        let (a, b) = (a.saturating_sub(GAP), b.saturating_add(GAP));
        let mut next = Vec::new();
        for (left, right) in spans {
            if left < a {
                next.push((left, right.min(a)));
            }
            if right > b {
                next.push((left.max(b), right));
            }
        }
        spans = next;
    }
    spans
}

fn place(
    p: &ProjectFile,
    mut item: OverlayItem,
    face: Bounds,
    avoid: &[Bounds],
) -> Option<OverlayItem> {
    use Anchor::*;
    let anchors = if face[0] + face[2] >= 1000 {
        [
            MiddleRight,
            UpperRight,
            MiddleLeft,
            UpperLeft,
            LowerRight,
            LowerLeft,
        ]
    } else {
        [
            MiddleLeft,
            UpperLeft,
            MiddleRight,
            UpperRight,
            LowerLeft,
            LowerRight,
        ]
    };
    let frame = Frame::from(p);
    let mut safe_bottom = frame.height as i32;
    if frame.packaging.subtitle_enabled {
        for cue in p
            .subtitles
            .iter()
            .filter(|s| s.start_ms < item.end_ms && item.start_ms < s.end_ms)
        {
            let style = frame.packaging.subtitle(&cue.role).ok()?;
            let (px, margin, _) = frame.metrics(&style);
            safe_bottom =
                safe_bottom.min(frame.height as i32 - margin as i32 - (px * 3.).ceil() as i32);
        }
    }
    let overlap = safe_bottom < frame.height as i32;
    let cfg = frame.packaging.card(&item).ok()?;
    let slot = &cfg.slots["character_intro"];
    let initial = if slot.orientation == "vertical"
        && frame.width >= frame.height
        && frame.packaging.theme_overrides.scale.is_none()
    {
        1.2
    } else {
        slot.scale
    };
    for scale in [initial, initial * 0.88, initial * 0.76] {
        if scale < 0.6 {
            continue;
        }
        item.design.as_mut()?.theme_overrides.scale = Some(scale);
        for anchor in anchors {
            item.anchor = anchor;
            let layer = artwork::card(&frame, &item, overlap).ok()?;
            // 渲染器实测框加上整段入场位移和安全边距，不仅检查静止时的文字中心。
            let mx = layer.motion.dx as f32;
            let my = layer.motion.dy as f32;
            let (w, h) = (frame.width as f32, frame.height as f32);
            let (x, y) = (layer.x as f32, layer.y as f32);
            let l = x + mx.min(0.) - 4.;
            let t = y + my.min(0.) - 4.;
            let r = x + layer.image.width as f32 + mx.max(0.) + 4.;
            let b = y + layer.image.height as f32 + my.max(0.) + 4.;
            if l < 0. || t < 0. || r > w || b > safe_bottom as f32 {
                continue;
            }
            let rect = [
                (l * 1000. / w).floor() as u16,
                (t * 1000. / h).floor() as u16,
                (r * 1000. / w).ceil() as u16,
                (b * 1000. / h).ceil() as u16,
            ];
            if !avoid.iter().any(|&ob| intro_faces::overlaps(rect, ob)) {
                return Some(item);
            }
        }
    }
    None
}

/// 在裁边、变速之后拟合可读时长，返回可用于原时间轴定位的区间。
fn fit_with_min(
    start: u64,
    end: u64,
    min_ms: u64,
    at: &impl Fn(u64) -> u64,
) -> Option<(u64, u64)> {
    let target = at(start).saturating_add(IDEAL_MS);
    let (mut low, mut high) = (start, end);
    while low < high {
        let mid = low + (high - low).div_ceil(2);
        if at(mid) <= target {
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    (at(low).saturating_sub(at(start)) >= min_ms).then_some((start, low))
}

#[cfg(test)]
fn fit(start: u64, end: u64, at: &impl Fn(u64) -> u64) -> Option<(u64, u64)> {
    fit_with_min(start, end, MIN_MS, at)
}

fn is_sighting_grounded(p: &ProjectFile, name: &str, start_ms: u64, end_ms: u64) -> bool {
    let target = key(name);
    if target.is_empty() {
        return false;
    }
    let clip_hit = p.primary_video_track().is_some_and(|vt| {
        vt.clips
            .iter()
            .filter(|c| c.start_ms < end_ms && start_ms < c.end_ms())
            .filter_map(|c| c.cloud_ref.as_ref())
            .any(|cr| {
                cr.characters.iter().any(|ch| key(ch) == target)
                    || cr.speakers.iter().any(|sp| key(sp) == target)
            })
    });
    if clip_hit {
        return true;
    }
    p.subtitles.iter().any(|s| {
        s.start_ms < end_ms
            && start_ms < s.end_ms
            && s.role == "dialogue"
            && s.speaker.as_deref().is_some_and(|sp| key(sp) == target)
    })
}

fn overlay_norm_rect(p: &ProjectFile, item: &OverlayItem) -> Option<Bounds> {
    let frame = Frame::from(p);
    let overlap = frame.packaging.subtitle_enabled
        && p.subtitles
            .iter()
            .any(|s| s.start_ms < item.end_ms && item.start_ms < s.end_ms);
    let layer = artwork::card(&frame, item, overlap).ok()?;
    let mx = layer.motion.dx as f32;
    let my = layer.motion.dy as f32;
    let (w, h) = (frame.width.max(1) as f32, frame.height.max(1) as f32);
    let (x, y) = (layer.x as f32, layer.y as f32);
    let l = (x + mx.min(0.) - 4.).max(0.);
    let t = (y + my.min(0.) - 4.).max(0.);
    let r = (x + layer.image.width as f32 + mx.max(0.) + 4.).min(w);
    let b = (y + layer.image.height as f32 + my.max(0.) + 4.).min(h);
    Some([
        (l * 1000. / w).floor() as u16,
        (t * 1000. / h).floor() as u16,
        (r * 1000. / w).ceil() as u16,
        (b * 1000. / h).ceil() as u16,
    ])
}

pub(super) fn plan(
    p: &ProjectFile,
    plan: &SmartPlan,
    strategy: &SpeedStrategy,
    projected: &[TrackClip],
    at: impl Fn(u64) -> u64,
    seen: Vec<Sighting>,
    tools: &FfmpegTools,
) -> (Vec<Intro>, Vec<String>) {
    let names = roster(p, strategy);
    if names.is_empty() {
        return (vec![], vec![]);
    }
    let mut notes = Vec::new();
    let mut result = Vec::<Intro>::new();
    let mut busy: Vec<_> = p
        .overlays
        .iter()
        .filter(|o| o.slot_type == "character_intro")
        .map(|o| (o.start_ms, o.end_ms))
        .collect();
    let mut reasons = HashMap::new();
    let mut attempts = HashMap::new();
    let min_ms = effective_min_ms(p, strategy);

    // Pass 1：按角色聚合视觉候选，严格优先开场/首次出场窗口（最早出场 +15s 内），再择优清晰度与分镜佐证。
    let mut by_name: HashMap<String, Vec<Sighting>> = HashMap::new();
    for s in seen {
        if s.usable_for(p.width, p.height) && names.contains(&s.name) {
            by_name.entry(s.name.clone()).or_default().push(s);
        }
    }

    for name in &names {
        let Some(mut candidates) = by_name.remove(name) else {
            continue;
        };
        let earliest_ms = candidates.iter().map(|s| s.start_ms).min().unwrap_or(0);
        let early_cutoff = earliest_ms.saturating_add(15_000);
        candidates.sort_by_key(|s| {
            let is_late = s.start_ms > early_cutoff;
            let grounded = is_sighting_grounded(p, &s.name, s.start_ms, s.end_ms);
            let clear_front = matches!(
                s.face_angle.as_deref().map(str::trim),
                Some("front" | "three_quarter") | None
            ) && s.confidence >= 80;
            (
                is_late,
                !grounded,
                !clear_front,
                std::cmp::Reverse(s.confidence),
                s.start_ms,
            )
        });

        for s in candidates {
            if result.iter().any(|r| r.item.text == s.name) {
                break;
            }
            let grounded = is_sighting_grounded(p, &s.name, s.start_ms, s.end_ms);
            for d in plan
                .decisions
                .iter()
                .filter(|d| d.start_ms < s.end_ms && s.start_ms < d.end_ms)
            {
                let Some(clip) = p
                    .primary_video_track()
                    .and_then(|t| t.clips.iter().find(|c| c.clip_id == d.clip_id))
                else {
                    continue;
                };
                if clip.locked || strategy.exclude_clip_ids.contains(&d.clip_id) {
                    continue;
                }
                let a = s.start_ms.max(d.start_ms) + 45;
                let b = s.end_ms.min(d.end_ms).saturating_sub(45);
                if b <= a {
                    continue;
                }
                reasons
                    .entry(s.name.clone())
                    .or_insert("清晰露脸时长不足或已有包装占位");
                for (left, right) in available(vec![(a, b)], &busy) {
                    let Some((start, end)) = fit_with_min(left, right, min_ms, &at) else {
                        continue;
                    };
                    let (from, to) = (at(start), at(end));
                    let Some(track) = projected
                        .iter()
                        .find(|c| c.start_ms <= from && c.end_ms() >= to)
                    else {
                        continue;
                    };
                    let count = attempts.entry(s.name.clone()).or_insert(0);
                    if *count >= 8 {
                        break;
                    }
                    *count += 1;
                    let obstacles = match intro_faces::inspect(tools, p, track, from, to, &s, grounded) {
                        Ok(regions) => regions,
                        Err(why) => {
                            reasons.insert(s.name.clone(), why);
                            continue;
                        }
                    };
                    let Some(base) = card(p, &s.name, start, end) else {
                        continue;
                    };
                    if let Some(item) = place(p, base, s.face, &obstacles) {
                        busy.push((start, end));
                        result.push(Intro {
                            item,
                            output_start_ms: from,
                            output_end_ms: to,
                            evidence: s.evidence.clone(),
                            confidence: s.confidence,
                        });
                        break;
                    }
                    reasons.insert(s.name.clone(), "没有避开人脸、字幕和画面文字的安全位置");
                }
                if result.iter().any(|r| r.item.text == s.name) {
                    break;
                }
            }
        }
    }

    // Pass 2：对视觉阶段漏掉的角色，基于「对白说话人 + 分镜人物绑定」在首次有效出场镜兜底落位，
    // 仍运行本机人脸与文字避让，绝不遮挡人脸或字幕。
    let v1_clips = p
        .primary_video_track()
        .map(|t| t.clips.as_slice())
        .unwrap_or(&[]);
    for name in &names {
        if result.iter().any(|r| r.item.text == *name) {
            continue;
        }
        let target = key(name);
        let mut grounded_slots: Vec<(u8, u64, u64, u8, &'static str)> = Vec::new();
        for d in &plan.decisions {
            let Some(clip) = v1_clips.iter().find(|c| c.clip_id == d.clip_id) else {
                continue;
            };
            if clip.locked || strategy.exclude_clip_ids.contains(&d.clip_id) {
                continue;
            }
            let cr = clip.cloud_ref.as_ref();
            let in_clip_chars = cr.is_some_and(|r| r.characters.iter().any(|ch| key(ch) == target));
            let in_clip_speakers = cr.is_some_and(|r| r.speakers.iter().any(|sp| key(sp) == target));
            let clip_has_char_meta = cr.is_some_and(|r| !r.characters.is_empty());

            // 2a: 在画对白字幕说话人命中（且若分镜有人物元数据则须一致）
            let speaking_cue = p.subtitles.iter().find(|s| {
                s.role == "dialogue"
                    && s.start_ms < d.end_ms
                    && d.start_ms < s.end_ms
                    && s.speaker.as_deref().is_some_and(|sp| key(sp) == target)
            });
            if let Some(cue) = speaking_cue {
                if !clip_has_char_meta || in_clip_chars || in_clip_speakers {
                    let s_ms = cue.start_ms.max(d.start_ms).saturating_add(45);
                    let e_ms = d.end_ms.saturating_sub(45);
                    if e_ms > s_ms {
                        grounded_slots.push((0, s_ms, e_ms, 78, "首句对白与分镜人物绑定落位"));
                        if e_ms.saturating_sub(s_ms) >= min_ms {
                            continue;
                        }
                    }
                }
            }

            // 2b: 分镜明确绑定该角色出场（优先单人镜或中近景/近景/特写）
            if in_clip_chars || in_clip_speakers {
                let is_close = cr.is_some_and(|r| {
                    r.characters.len() <= 1
                        || r.shot_framings.iter().any(|f| {
                            f.contains("特写") || f.contains("近景") || f.contains("中景")
                        })
                });
                let prio = if in_clip_speakers {
                    1
                } else if is_close {
                    2
                } else {
                    3
                };
                let s_ms = d.start_ms.saturating_add(60);
                let e_ms = d.end_ms.saturating_sub(45);
                if e_ms > s_ms {
                    grounded_slots.push((prio, s_ms, e_ms, 72, "分镜首次出场镜头绑定落位"));
                }
            }
        }
        // 在首次出场 15s 窗口内优先高优先级（对白说话人 > 单人/中近景 > 多人镜），整体仍优先靠前出场
        if let Some(earliest_g) = grounded_slots.iter().map(|v| v.1).min() {
            let cutoff = earliest_g.saturating_add(15_000);
            grounded_slots.sort_by_key(|&(prio, s_ms, _, _, _)| (s_ms > cutoff, prio, s_ms));
        }

        for (_, a, b, conf, ev) in grounded_slots {
            if result.iter().any(|r| r.item.text == *name) {
                break;
            }
            for (left, right) in available(vec![(a, b)], &busy) {
                let Some((start, end)) = fit_with_min(left, right, min_ms, &at) else {
                    continue;
                };
                let (from, to) = (at(start), at(end));
                let Some(track) = projected
                    .iter()
                    .find(|c| c.start_ms <= from && c.end_ms() >= to)
                else {
                    continue;
                };
                let (obstacles, detected_face) =
                    intro_faces::collect_obstacles(tools, p, track, from, to);
                let face_hint = detected_face.unwrap_or([350, 200, 650, 600]);
                let Some(base) = card(p, name, start, end) else {
                    continue;
                };
                if let Some(item) = place(p, base, face_hint, &obstacles) {
                    busy.push((start, end));
                    result.push(Intro {
                        item,
                        output_start_ms: from,
                        output_end_ms: to,
                        evidence: ev.to_string(),
                        confidence: conf,
                    });
                    break;
                }
            }
        }
    }

    for name in names {
        if !result.iter().any(|r| r.item.text == name) {
            let why = reasons
                .get(&name)
                .copied()
                .unwrap_or("没有确认身份的清晰露脸或分镜出场绑定");
            notes.push(format!("{name}：{why}，未加登场卡"));
        }
    }
    result.sort_by_key(|r| r.item.start_ms);
    (result, notes)
}

fn format_scene_time_label(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let parts: Vec<&str> = trimmed
        .split(|c: char| c.is_whitespace() || matches!(c, '/' | '·' | '、'))
        .filter(|s| !s.is_empty())
        .collect();
    if parts.is_empty() {
        String::new()
    } else {
        parts.join(" · ").chars().take(20).collect()
    }
}

fn clean_scene_location_text(raw: &str) -> String {
    let mut s = raw.trim();
    if let Some(rest) = s.strip_prefix('第') {
        if let Some(idx) = rest.find('场') {
            if idx <= 12 {
                s = rest[idx + '场'.len_utf8()..]
                    .trim_start_matches([' ', '\t', '：', ':', '·', '-', '—', '、', '.']);
            }
        }
    }
    // 去掉 `1-2 ` 编号前缀
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i > 0 && i < bytes.len() && matches!(bytes[i], b'-' | b'.' | b'_') {
        let mut j = i + 1;
        while j < bytes.len() && bytes[j].is_ascii_digit() {
            j += 1;
        }
        if s[j..].starts_with([' ', '\t', '·', '：', ':']) {
            s = s[j..].trim_start_matches([' ', '\t', '·', '：', ':']);
        }
    }
    s.trim().chars().take(22).collect()
}

fn build_scene_card_item(
    p: &ProjectFile,
    idx: usize,
    location: &str,
    time_label: &str,
    subtitle: &str,
    start_ms: u64,
    end_ms: u64,
) -> Option<OverlayItem> {
    let code = if p.packaging.pack_code == super::styles::Packaging::default().pack_code {
        script_context::current(p)
            .map(|ctx| ctx.recommended_pack.clone())
            .unwrap_or_else(|| p.packaging.pack_code.clone())
    } else {
        p.packaging.pack_code.clone()
    };
    let mut design = Design::default();
    design.pack_code = Some(code.clone());
    design.animation = Some("auto".into());
    if !time_label.trim().is_empty() {
        design.fields.insert("time_label".into(), time_label.trim().to_string());
    }
    if !subtitle.trim().is_empty() && key(subtitle) != key(location) {
        design
            .fields
            .insert("subtitle".into(), subtitle.trim().chars().take(18).collect());
    }
    let default_anchor = super::styles::config(&code)
        .ok()
        .and_then(|cfg| cfg.slots.get("plot_caption").map(|s| s.orientation.clone()))
        .map(|orient| if orient == "vertical" { Anchor::MiddleLeft } else { Anchor::UpperLeft })
        .unwrap_or(Anchor::UpperLeft);
    let mut item = OverlayItem {
        overlay_id: stable_uuid(&p.project_id, &format!("scene:{idx}:{}:{start_ms}", key(location))),
        slot_type: "plot_caption".into(),
        text: location.trim().to_string(),
        start_ms,
        end_ms,
        anchor: default_anchor,
        design: Some(design),
        style_preset: code,
        fg_color: String::new(),
        bg_color: String::new(),
    };
    let palette = p.packaging.card(&item).ok()?.palette;
    item.fg_color = palette.primary_color;
    item.bg_color = palette.bg_color;
    Some(item)
}

fn place_scene_card(
    p: &ProjectFile,
    mut item: OverlayItem,
    avoid: &[Bounds],
) -> Option<OverlayItem> {
    use Anchor::*;
    let preferred = item.anchor;
    let mut anchors = vec![preferred];
    for candidate in [UpperLeft, UpperRight, MiddleLeft, MiddleRight, LowerLeft, LowerRight] {
        if !anchors.contains(&candidate) {
            anchors.push(candidate);
        }
    }
    let frame = Frame::from(p);
    let mut safe_bottom = frame.height as i32;
    if frame.packaging.subtitle_enabled {
        for cue in p
            .subtitles
            .iter()
            .filter(|s| s.start_ms < item.end_ms && item.start_ms < s.end_ms)
        {
            let style = frame.packaging.subtitle(&cue.role).ok()?;
            let (px, margin, _) = frame.metrics(&style);
            safe_bottom =
                safe_bottom.min(frame.height as i32 - margin as i32 - (px * 3.).ceil() as i32);
        }
    }
    let overlap = safe_bottom < frame.height as i32;
    let cfg = frame.packaging.card(&item).ok()?;
    let slot = &cfg.slots["plot_caption"];
    let initial = slot.scale;
    for scale in [initial, initial * 0.88, initial * 0.76] {
        if scale < 0.6 {
            continue;
        }
        item.design.as_mut()?.theme_overrides.scale = Some(scale);
        for &anchor in &anchors {
            item.anchor = anchor;
            let layer = artwork::card(&frame, &item, overlap).ok()?;
            let mx = layer.motion.dx as f32;
            let my = layer.motion.dy as f32;
            let (w, h) = (frame.width as f32, frame.height as f32);
            let (x, y) = (layer.x as f32, layer.y as f32);
            let l = x + mx.min(0.) - 4.;
            let t = y + my.min(0.) - 4.;
            let r = x + layer.image.width as f32 + mx.max(0.) + 4.;
            let b = y + layer.image.height as f32 + my.max(0.) + 4.;
            if l < 0. || t < 0. || r > w || b > safe_bottom as f32 {
                continue;
            }
            let rect = [
                (l * 1000. / w).floor() as u16,
                (t * 1000. / h).floor() as u16,
                (r * 1000. / w).ceil() as u16,
                (b * 1000. / h).ceil() as u16,
            ];
            if !avoid.iter().any(|&ob| intro_faces::overlaps(rect, ob)) {
                return Some(item);
            }
        }
    }
    None
}

/// 在大场景/地点切换首镜自动规划 2–3 秒同风格 `plot_caption` 场景介绍卡。
pub(super) fn plan_scene_cards(
    p: &ProjectFile,
    plan: &SmartPlan,
    strategy: &SpeedStrategy,
    projected: &[TrackClip],
    at: impl Fn(u64) -> u64,
    intro_cards: &[Intro],
    tools: &FfmpegTools,
) -> Vec<SceneCard> {
    if !strategy.should_plan_scene_cards() || locked(p) {
        return vec![];
    }
    // 1. 收集大场景切换节点：(pre_start_ms, pre_end_ms, location, time_label, subtitle, reason)
    let mut transitions: Vec<(u64, u64, String, String, String, String)> = Vec::new();
    let mut last_loc_key = String::new();

    if let Some(vt) = p.primary_video_track() {
        let mut clips = vt.clips.clone();
        clips.sort_by_key(|c| c.start_ms);
        for clip in &clips {
            let Some(ref cr) = clip.cloud_ref else { continue };
            let raw_loc = cr
                .scene_location
                .as_deref()
                .map(clean_scene_location_text)
                .filter(|s| !s.is_empty());
            let Some(loc) = raw_loc else { continue };
            let lk = key(&loc);
            if lk.is_empty() {
                continue;
            }
            if lk == last_loc_key {
                if let Some(last) = transitions.last_mut() {
                    last.1 = last.1.max(clip.end_ms());
                }
                continue;
            }
            let time_label = cr
                .scene_time_of_day
                .as_deref()
                .map(format_scene_time_label)
                .unwrap_or_default();
            let subtitle = cr
                .scene_title
                .as_deref()
                .map(clean_scene_location_text)
                .filter(|s| !s.is_empty() && key(s) != lk && s.chars().count() <= 16)
                .unwrap_or_default();
            transitions.push((
                clip.start_ms,
                clip.end_ms(),
                loc.clone(),
                time_label,
                subtitle,
                if transitions.is_empty() {
                    format!("开场地点「{loc}」")
                } else {
                    format!("场景切换至「{loc}」")
                },
            ));
            last_loc_key = lk;
        }
    }

    // 2. 若云端片段缺少地点元数据，则从已确认的 script_context 场次锚点提取
    if transitions.is_empty() {
        if let Some(ctx) = script_context::current(p) {
            let anchors = ctx.anchors(p);
            let total = p.total_duration_ms();
            for (i, &(a_ms, sc)) in anchors.iter().enumerate() {
                let b_ms = anchors.get(i + 1).map_or(total, |v| v.0);
                if b_ms <= a_ms {
                    continue;
                }
                let raw_loc = sc
                    .location
                    .as_deref()
                    .map(clean_scene_location_text)
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        let cleaned = clean_scene_location_text(&sc.title);
                        (!cleaned.is_empty() && cleaned.chars().count() <= 14).then_some(cleaned)
                    });
                let Some(loc) = raw_loc else { continue };
                let lk = key(&loc);
                if lk.is_empty() || lk == last_loc_key {
                    continue;
                }
                let time_label = sc
                    .time_of_day
                    .as_deref()
                    .map(format_scene_time_label)
                    .unwrap_or_default();
                transitions.push((
                    a_ms,
                    b_ms,
                    loc.clone(),
                    time_label,
                    String::new(),
                    if transitions.is_empty() {
                        format!("开场场景「{loc}」")
                    } else {
                        format!("剧本场景切换至「{loc}」")
                    },
                ));
                last_loc_key = lk;
            }
        }
    }

    if transitions.is_empty() {
        return vec![];
    }

    let min_ms: u64 = if super::speed_policy::is_landscape_16_9(p.width, p.height) {
        1200
    } else {
        1500
    };
    let ideal_scene_ms: u64 = 2600;
    let mut result: Vec<SceneCard> = Vec::new();
    let mut last_out_start: Option<u64> = None;

    for (idx, (t_start, t_end, loc, time_label, subtitle, reason)) in transitions.into_iter().enumerate() {
        if result.len() >= 6 {
            break;
        }
        // 依次尝试该场景前 12s 内最多 6 个幸存且未锁定的镜头，避免开场短空镜直接丢卡。
        let scene_end = t_end.max(t_start.saturating_add(1));
        let scene_out_cutoff = at(t_start).saturating_add(12_000);
        let candidate_decisions: Vec<_> = plan
            .decisions
            .iter()
            .filter(|d| {
                d.end_ms > t_start
                    && d.start_ms < scene_end
                    && at(d.start_ms) <= scene_out_cutoff
                    && !strategy.exclude_clip_ids.contains(&d.clip_id)
                    && p.primary_video_track()
                        .and_then(|t| t.clips.iter().find(|c| c.clip_id == d.clip_id))
                        .is_some_and(|c| !c.locked)
            })
            .take(6)
            .collect();
        if candidate_decisions.is_empty() {
            continue;
        }
        // 拟合 2.6s（最多 3.0s，最少 min_ms）
        let fit_scene = |s: u64, e: u64| -> Option<(u64, u64)> {
            let target = at(s).saturating_add(ideal_scene_ms);
            let (mut lo, mut hi) = (s, e);
            while lo < hi {
                let mid = lo + (hi - lo).div_ceil(2);
                if at(mid) <= target {
                    lo = mid;
                } else {
                    hi = mid - 1;
                }
            }
            (at(lo).saturating_sub(at(s)) >= min_ms).then_some((s, lo))
        };
        let mut placed_scene: Option<(OverlayItem, u64, u64)> = None;
        for d in candidate_decisions {
            let win_start = d.start_ms.max(t_start).saturating_add(120);
            let win_end = d.end_ms.saturating_sub(60);
            if win_end <= win_start {
                continue;
            }
            let Some((mut start, mut end)) = fit_scene(win_start, win_end) else {
                continue;
            };
            let (mut from, mut to) = (at(start), at(end));

            if let Some(prev_out) = last_out_start {
                if from < prev_out.saturating_add(8_000) {
                    break;
                }
            }
            // 将剪前工程的已有包装投影到成片时码后再去重与避让
            if p.overlays.iter().any(|o| {
                if o.slot_type != "plot_caption" {
                    return false;
                }
                let (ov_s, ov_e) = (at(o.start_ms), at(o.end_ms));
                ov_e > ov_s
                    && (ov_s.abs_diff(from) <= 5_000
                        || (key(&o.text) == key(&loc) && ov_s.abs_diff(from) <= 30_000))
            }) {
                break;
            }
            let has_dedupe_jump = p.resolved_time_jumps().iter().any(|(_, tj)| {
                tj.dedupe_scene_card
                    && p.primary_video_track()
                        .and_then(|vt| vt.clips.iter().find(|c| c.clip_id == tj.after_clip_id))
                        .is_some_and(|c| at(c.end_ms()).abs_diff(from) <= 1_500)
            });
            if has_dedupe_jump {
                break;
            }

            let try_place_at = |s: u64, e: u64, o_from: u64, o_to: u64| -> Option<OverlayItem> {
                let track = projected
                    .iter()
                    .find(|c| c.start_ms <= o_from && c.end_ms() >= o_to)?;
                let (mut obstacles, _) = intro_faces::collect_obstacles(tools, p, track, o_from, o_to);
                // 将同时段人物登场卡与已有包装（投影到成片时码）的像素渲染框加入避让集合，确保绝不重叠
                for ic in intro_cards
                    .iter()
                    .filter(|ic| ic.output_start_ms < o_to && o_from < ic.output_end_ms)
                {
                    if let Some(rect) = overlay_norm_rect(p, &ic.item) {
                        obstacles.push(rect);
                    }
                }
                for ov in p.overlays.iter().filter(|ov| {
                    let (ov_s, ov_e) = (at(ov.start_ms), at(ov.end_ms));
                    ov_s < o_to && o_from < ov_e
                }) {
                    if let Some(rect) = overlay_norm_rect(p, ov) {
                        obstacles.push(rect);
                    }
                }
                let base = build_scene_card_item(p, idx, &loc, &time_label, &subtitle, s, e)?;
                place_scene_card(p, base, &obstacles)
            };

            let placed = try_place_at(start, end, from, to).or_else(|| {
                // 若与同时段人物卡冲突，尝试顺移到该人物卡结束后（同一场景前 6s 内）
                let blocking = intro_cards
                    .iter()
                    .find(|ic| ic.output_start_ms < to && from < ic.output_end_ms)?;
                let shifted_s = blocking.item.end_ms.saturating_add(GAP);
                if shifted_s < win_end && at(shifted_s) <= at(t_start).saturating_add(6_000) {
                    let (ns, ne) = fit_scene(shifted_s, win_end)?;
                    start = ns;
                    end = ne;
                    from = at(ns);
                    to = at(ne);
                    return try_place_at(start, end, from, to);
                }
                None
            });

            if let Some(item) = placed {
                placed_scene = Some((item, from, to));
                break;
            }
        }
        if let Some((item, from, to)) = placed_scene {
            last_out_start = Some(from);
            result.push(SceneCard {
                item,
                output_start_ms: from,
                output_end_ms: to,
                reason,
            });
        }
    }
    result.sort_by_key(|c| c.item.start_ms);
    result
}

pub(super) fn append(
    p: &mut ProjectFile,
    plan: &SmartPlan,
    at: impl Fn(u64) -> u64,
) -> Result<(), EditorError> {
    if plan.intro_cards.is_empty() {
        return Ok(());
    }
    let ctx = script_context::current(p)
        .ok_or_else(|| EditorError::invalid_input("请先确认本集剧本人物"))?;
    let names = ctx.characters.clone();
    if locked(p) {
        return Err(EditorError::locked_target("包装轨已锁定"));
    }
    let min_allowed = if super::speed_policy::is_landscape_16_9(p.width, p.height) {
        400
    } else {
        1200
    };
    for card in &plan.intro_cards {
        let mut item = card.item.clone();
        let (a, b) = (at(item.start_ms), at(item.end_ms));
        if item.slot_type != "character_intro"
            || !names.contains(&item.text)
            || already(p, &item.text)
            || !(65..=100).contains(&card.confidence)
            || item.start_ms >= item.end_ms
            || a != card.output_start_ms
            || b != card.output_end_ms
            || b > plan.duration_ms
            || !(min_allowed..=IDEAL_MS).contains(&b.saturating_sub(a))
            || !plan
                .decisions
                .iter()
                .any(|d| d.start_ms <= item.start_ms && d.end_ms >= item.end_ms)
            || p.overlays.iter().any(|o| {
                o.overlay_id == item.overlay_id
                    || (o.slot_type == "character_intro" && a < o.end_ms && o.start_ms < b)
            })
        {
            return Err(EditorError::invalid_input(
                "人物卡与当前工程的名单或时码冲突，请重新精剪",
            ));
        }
        item.start_ms = a;
        item.end_ms = b;
        p.packaging.card(&item)?;
        p.overlays.push(item);
    }
    p.overlays.sort_by_key(|o| o.start_ms);
    Ok(())
}

pub(super) fn append_scene_cards(
    p: &mut ProjectFile,
    plan: &SmartPlan,
    at: impl Fn(u64) -> u64,
) -> Result<(), EditorError> {
    if plan.scene_cards.is_empty() {
        return Ok(());
    }
    if locked(p) {
        return Err(EditorError::locked_target("包装轨已锁定"));
    }
    let min_allowed = if super::speed_policy::is_landscape_16_9(p.width, p.height) {
        800
    } else {
        1200
    };
    for card in &plan.scene_cards {
        let mut item = card.item.clone();
        let (a, b) = (at(item.start_ms), at(item.end_ms));
        if item.slot_type != "plot_caption"
            || item.text.trim().is_empty()
            || item.start_ms >= item.end_ms
            || a != card.output_start_ms
            || b != card.output_end_ms
            || b > plan.duration_ms
            || !(min_allowed..=IDEAL_MS).contains(&b.saturating_sub(a))
            || p.overlays.iter().any(|o| o.overlay_id == item.overlay_id)
        {
            return Err(EditorError::invalid_input(
                "场景介绍卡与当前工程的时码冲突，请重新精剪",
            ));
        }
        item.start_ms = a;
        item.end_ms = b;
        p.packaging.card(&item)?;
        p.overlays.push(item);
    }
    p.overlays.sort_by_key(|o| o.start_ms);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::editor_core::{
        model::{init_project_from_media, MediaAsset, SubtitleCue},
        script_analysis,
    };

    fn sample() -> ProjectFile {
        let mut p = init_project_from_media(
            None,
            MediaAsset {
                media_id: "v".into(),
                path: "not-opened.mp4".into(),
                duration_ms: 9000,
                width: 854,
                height: 480,
                fps: 24.,
                has_audio: true,
                size_bytes: 0,
                sha256_prefix: "unused".into(),
                preview: None,
            },
        );
        p.script_context = Some(script_analysis::tests::example(&p));
        p
    }

    #[test]
    fn only_confirmed_cast_and_no_duplicate_cards() {
        let mut p = sample();
        let mut strategy = SpeedStrategy::default();
        assert!(roster(&p, &strategy).is_empty());
        strategy.auto_intros = true;
        assert_eq!(roster(&p, &strategy), vec!["阿林"]);
        let mut added = card(&p, "阿林", 100, 2500).unwrap();
        assert_eq!(added.design.as_ref().unwrap().fields["subtitle"], "车手");
        assert_eq!(added.style_preset, "suspense_noir");
        added.text = "阿 林 ".to_owned();
        p.overlays.push(added);
        assert!(roster(&p, &strategy).is_empty());
        p.overlays.clear();
        strategy.auto_intros = false;
        assert!(roster(&p, &strategy).is_empty());
        p.script_context = None;
        strategy.auto_intros = true;
        assert!(roster(&p, &strategy).is_empty());
    }

    #[test]
    fn first_safe_gap_respects_titles_and_retimed_reading_duration() {
        let slots = available(vec![(0, 9000)], &[(1200, 2800), (5300, 7300)]);
        assert_eq!(slots, [(0, 1060), (2940, 5160), (7440, 9000)]);
        assert_eq!(
            slots.into_iter().find_map(|(a, b)| fit(a, b, &|t| t)),
            Some((2940, 5160))
        );
        assert_eq!(fit(0, 3000, &|t| t / 2), None);
        assert_eq!(fit(0, 3000, &|t| t * 2), Some((0, 1500)));
        assert!(available(vec![(900, 1500)], &[(0, 4000)]).is_empty());
    }

    #[test]
    fn different_aspects_avoid_faces_and_subtitle_band_and_reject_full_screen() {
        let mut p = sample();
        p.subtitles.push(SubtitleCue {
            cue_id: "c".into(),
            start_ms: 0,
            end_ms: 2900,
            role: "dialogue".into(),
            text: "他终于回来了。".into(),
            speaker: None,
            typo_hint: None,
        });
        for (w, h) in [(854, 480), (540, 960), (720, 720)] {
            p.width = w;
            p.height = h;
            let subject = [120, 160, 440, 590];
            let item = card(&p, "阿林", 100, 2500).unwrap();
            let chosen = place(&p, item.clone(), subject, &[[0, 0, 510, 950]]).unwrap();
            assert!(matches!(
                chosen.anchor,
                Anchor::UpperRight | Anchor::MiddleRight | Anchor::LowerRight
            ));
            let frame = Frame::from(&p);
            let layer = artwork::card(&frame, &chosen, true).unwrap();
            assert!(layer.x as f32 > w as f32 * 0.51);
            assert!(
                layer.y + layer.image.height as i32 + layer.motion.dy.ceil() as i32
                    <= h as i32 - frame.clearance().unwrap()
            );
            assert!(place(&p, item, subject, &[[0, 0, 1000, 1000]]).is_none());
        }
    }

    #[test]
    fn cross_episode_ledger_dedupes_and_aspect_sets_min_duration() {
        let mut p = sample();
        let val_empty = serde_json::to_value(&p).unwrap();
        assert!(val_empty.get("introduced_characters").is_none());

        let mut strategy = SpeedStrategy::default();
        strategy.auto_intros = true;
        // 854x480 横屏 16:9：短镜短显（默认 400ms，不再卡死 1700ms）
        assert_eq!(effective_min_ms(&p, &strategy), 400);
        assert_eq!(fit_with_min(0, 800, effective_min_ms(&p, &strategy), &|t| t), Some((0, 800)));

        // 540x960 竖屏 9:16：默认 1700ms，支持配置 1500ms
        p.width = 540;
        p.height = 960;
        assert_eq!(effective_min_ms(&p, &strategy), 1700);
        assert_eq!(fit_with_min(0, 1600, effective_min_ms(&p, &strategy), &|t| t), None);
        strategy.intro_min_duration_ms = Some(1500);
        assert!(strategy.validate().is_ok());
        assert_eq!(effective_min_ms(&p, &strategy), 1500);
        assert_eq!(fit_with_min(0, 1600, effective_min_ms(&p, &strategy), &|t| t), Some((0, 1600)));

        // 跨集台账去重：已落牌角色不再出现在待落牌名单中
        assert_eq!(roster(&p, &strategy), vec!["阿林"]);
        set_introduced_characters(&mut p, vec![" 阿 林 ".into(), "阿林".into(), "".into()]);
        assert_eq!(p.introduced_characters, vec!["阿 林"]);
        assert!(roster(&p, &strategy).is_empty());
        let val_set = serde_json::to_value(&p).unwrap();
        assert!(val_set.get("introduced_characters").is_some());
    }

    #[test]
    fn grounded_fallback_and_scene_cards_plan_and_apply_cleanly() {
        use crate::editor_core::model::{CloudClipRef, Track, TrackClip};
        use crate::editor_core::smart_polish::{SmartDecision, SmartPlan};
        let mut p = sample();
        p.width = 1920;
        p.height = 1080;
        p.aspect_ratio = "16:9".into();
        p.packaging.pack_code = "gufeng_ink".into();
        if let Some(ctx) = p.script_context.as_mut() {
            ctx.recommended_pack = "gufeng_ink".into();
            ctx.characters = vec!["高照".into(), "吕五".into()];
            ctx.cast = vec![
                script_context::Character {
                    name: "高照".into(),
                    identity: "太官署小吏".into(),
                    badge: "主角".into(),
                    clue: "灰衣".into(),
                },
                script_context::Character {
                    name: "吕五".into(),
                    identity: "管事".into(),
                    badge: "".into(),
                    clue: "粗眉".into(),
                },
            ];
        }
        p.tracks = vec![Track {
            track_id: "v1".into(),
            kind: "video".into(),
            name: "V1".into(),
            locked: false,
            muted: false,
            volume: 1.0,
            clips: vec![
                TrackClip {
                    clip_id: "c1".into(),
                    media_id: "v".into(),
                    label: "第1场".into(),
                    start_ms: 0,
                    duration_ms: 4000,
                    source_in_ms: 0,
                    speed: 1.0,
                    volume: 1.0,
                    muted: false,
                    locked: false,
                    fade_in_ms: 0,
                    fade_out_ms: 0,
                    flip_horizontal: false,
                    rotation: 0,
                    cloud_ref: Some(CloudClipRef {
                        episode_id: 7222,
                        episode_number: 1,
                        draft_id: "d1".into(),
                        take_id: "t1".into(),
                        scene_position: 0,
                        position: 0,
                        characters: vec!["高照".into(), "吕五".into()],
                        speakers: vec!["吕五".into()],
                        scene_location: Some("太官署后堂".into()),
                        scene_time_of_day: Some("日 内".into()),
                        shot_framings: vec!["中近景".into()],
                        ..Default::default()
                    }),
                    transition: None,
                    transition_duration_ms: None,
                    visual_effect: None,
                    flashback_spans: None,
                },
                TrackClip {
                    clip_id: "c2".into(),
                    media_id: "v".into(),
                    label: "第2场".into(),
                    start_ms: 4000,
                    duration_ms: 6000,
                    source_in_ms: 0,
                    speed: 1.0,
                    volume: 1.0,
                    muted: false,
                    locked: false,
                    fade_in_ms: 0,
                    fade_out_ms: 0,
                    flip_horizontal: false,
                    rotation: 0,
                    cloud_ref: Some(CloudClipRef {
                        episode_id: 7222,
                        episode_number: 1,
                        draft_id: "d2".into(),
                        take_id: "t2".into(),
                        scene_position: 1,
                        position: 0,
                        characters: vec!["高照".into()],
                        speakers: vec!["高照".into()],
                        scene_location: Some("秦地官道旁".into()),
                        scene_time_of_day: Some("晨 外".into()),
                        shot_framings: vec!["近景".into()],
                        ..Default::default()
                    }),
                    transition: None,
                    transition_duration_ms: None,
                    visual_effect: None,
                    flashback_spans: None,
                },
            ],
        }];
        p.subtitles = vec![
            SubtitleCue {
                cue_id: "s1".into(),
                start_ms: 300,
                end_ms: 2500,
                text: "高照，跪下！".into(),
                role: "dialogue".into(),
                speaker: Some("吕五".into()),
                typo_hint: None,
            },
            SubtitleCue {
                cue_id: "s2".into(),
                start_ms: 4500,
                end_ms: 7500,
                text: "终有一日。".into(),
                role: "dialogue".into(),
                speaker: Some("高照".into()),
                typo_hint: None,
            },
        ];
        let mut smart = SmartPlan {
            before_ms: 10_000,
            duration_ms: 10_000,
            decisions: vec![
                SmartDecision {
                    clip_id: "c1".into(),
                    start_ms: 0,
                    end_ms: 4000,
                    duration_ms: 4000,
                    ..Default::default()
                },
                SmartDecision {
                    clip_id: "c2".into(),
                    start_ms: 4000,
                    end_ms: 10_000,
                    duration_ms: 6000,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let strategy = SpeedStrategy {
            auto_intros: true,
            auto_scene_cards: Some(true),
            ..Default::default()
        };
        let tools = FfmpegTools {
            ffmpeg_bin: Default::default(),
            ffprobe_bin: Default::default(),
            encoder: String::new(),
        };
        let projected = p.primary_video_track().unwrap().clips.clone();
        // 即使视觉模型返回 0 个 Sighting，Pass 2 也能凭分镜 + 说话人字幕为两位角色落位，且自动规划场景介绍卡
        let (intros, notes) = plan(&p, &smart, &strategy, &projected, |t| t, vec![], &tools);
        assert!(notes.is_empty(), "unexpected notes: {notes:?}");
        assert_eq!(intros.len(), 2);
        assert!(intros.iter().any(|c| c.item.text == "高照"));
        assert!(intros.iter().any(|c| c.item.text == "吕五"));

        let scenes = plan_scene_cards(&p, &smart, &strategy, &projected, |t| t, &intros, &tools);
        assert_eq!(scenes.len(), 1); // 第二场距首场仅 4s (<8s 最小间距)，首场「太官署后堂」必出卡
        assert_eq!(scenes[0].item.slot_type, "plot_caption");
        assert_eq!(scenes[0].item.text, "太官署后堂");
        assert_eq!(scenes[0].item.design.as_ref().unwrap().fields["time_label"], "日 · 内");

        smart.intro_cards = intros;
        smart.scene_cards = scenes;
        append(&mut p, &smart, |t| t).unwrap();
        append_scene_cards(&mut p, &smart, |t| t).unwrap();
        assert_eq!(p.overlays.iter().filter(|o| o.slot_type == "character_intro").count(), 2);
        assert_eq!(p.overlays.iter().filter(|o| o.slot_type == "plot_caption").count(), 1);
    }

    #[test]
    fn scene_card_falls_through_short_shot_dedupes_in_output_clock_and_pass2_falls_back_on_tail_cue() {
        use crate::editor_core::model::{CloudClipRef, Track, TrackClip};
        use crate::editor_core::smart_polish::{SmartDecision, SmartPlan};
        let mut p = sample();
        p.width = 1920;
        p.height = 1080;
        p.aspect_ratio = "16:9".into();
        p.packaging.pack_code = "gufeng_ink".into();
        if let Some(ctx) = p.script_context.as_mut() {
            ctx.recommended_pack = "gufeng_ink".into();
            ctx.characters = vec!["高照".into()];
            ctx.cast = vec![script_context::Character {
                name: "高照".into(),
                identity: "太官署小吏".into(),
                badge: "主角".into(),
                clue: "灰衣".into(),
            }];
        }
        p.tracks = vec![Track {
            track_id: "v1".into(),
            kind: "video".into(),
            name: "V1".into(),
            locked: false,
            muted: false,
            volume: 1.0,
            clips: vec![
                // 800ms 短空镜（同一场景首镜）
                TrackClip {
                    clip_id: "c1".into(),
                    media_id: "v".into(),
                    label: "空镜".into(),
                    start_ms: 0,
                    duration_ms: 800,
                    source_in_ms: 0,
                    speed: 1.0,
                    volume: 1.0,
                    muted: false,
                    locked: false,
                    fade_in_ms: 0,
                    fade_out_ms: 0,
                    flip_horizontal: false,
                    rotation: 0,
                    cloud_ref: Some(CloudClipRef {
                        episode_id: 7222,
                        episode_number: 1,
                        draft_id: "d1".into(),
                        take_id: "t1".into(),
                        scene_position: 0,
                        position: 0,
                        characters: vec![],
                        speakers: vec![],
                        scene_location: Some("太官署后堂".into()),
                        scene_time_of_day: Some("日 内".into()),
                        shot_framings: vec!["远景".into()],
                        ..Default::default()
                    }),
                    transition: None,
                    transition_duration_ms: None,
                    visual_effect: None,
                    flashback_spans: None,
                },
                // 同一场景第 2 镜，4000ms 足够挂场景卡且测试尾句对白回退至整镜 2b
                TrackClip {
                    clip_id: "c2".into(),
                    media_id: "v".into(),
                    label: "问责".into(),
                    start_ms: 800,
                    duration_ms: 4000,
                    source_in_ms: 0,
                    speed: 1.0,
                    volume: 1.0,
                    muted: false,
                    locked: false,
                    fade_in_ms: 0,
                    fade_out_ms: 0,
                    flip_horizontal: false,
                    rotation: 0,
                    cloud_ref: Some(CloudClipRef {
                        episode_id: 7222,
                        episode_number: 1,
                        draft_id: "d2".into(),
                        take_id: "t2".into(),
                        scene_position: 0,
                        position: 1,
                        characters: vec!["高照".into()],
                        speakers: vec!["高照".into()],
                        scene_location: Some("太官署后堂".into()),
                        scene_time_of_day: Some("日 内".into()),
                        shot_framings: vec!["中近景".into()],
                        ..Default::default()
                    }),
                    transition: None,
                    transition_duration_ms: None,
                    visual_effect: None,
                    flashback_spans: None,
                },
            ],
        }];
        // 台词落在镜头末尾 4500..4800ms，不足 min_ms(400ms)，应不阻断 2b 整镜兜底
        p.subtitles = vec![SubtitleCue {
            cue_id: "s1".into(),
            start_ms: 4500,
            end_ms: 4800,
            text: "遵命。".into(),
            role: "dialogue".into(),
            speaker: Some("高照".into()),
            typo_hint: None,
        }];
        let smart = SmartPlan {
            before_ms: 4800,
            duration_ms: 4800,
            decisions: vec![
                SmartDecision {
                    clip_id: "c1".into(),
                    start_ms: 0,
                    end_ms: 800,
                    duration_ms: 800,
                    ..Default::default()
                },
                SmartDecision {
                    clip_id: "c2".into(),
                    start_ms: 800,
                    end_ms: 4800,
                    duration_ms: 4000,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let strategy = SpeedStrategy {
            auto_intros: true,
            auto_scene_cards: Some(true),
            ..Default::default()
        };
        let tools = FfmpegTools {
            ffmpeg_bin: Default::default(),
            ffprobe_bin: Default::default(),
            encoder: String::new(),
        };
        let projected = p.primary_video_track().unwrap().clips.clone();

        let (intros, notes) = plan(&p, &smart, &strategy, &projected, |t| t, vec![], &tools);
        assert!(notes.is_empty(), "tail cue must fall back to full shot 2b: {notes:?}");
        assert_eq!(intros.len(), 1);
        assert_eq!(intros[0].item.text, "高照");
        assert!(intros[0].item.start_ms < 4000);

        let scenes = plan_scene_cards(&p, &smart, &strategy, &projected, |t| t, &intros, &tools);
        assert_eq!(scenes.len(), 1, "short c1 must fall through to c2");
        assert_eq!(scenes[0].item.text, "太官署后堂");
        assert!(scenes[0].item.start_ms >= 800);

        // 验证去重在剪后成片坐标系下比较：剪前 overlay 在 5200ms，经 at(t)=t-5000 投影到 200ms 后应去重
        p.overlays.push(OverlayItem {
            overlay_id: "existing-sc".into(),
            slot_type: "plot_caption".into(),
            text: "太官署后堂".into(),
            start_ms: 5200,
            end_ms: 7800,
            anchor: Anchor::UpperLeft,
            design: None,
            style_preset: "gufeng_ink".into(),
            fg_color: "#ffffff".into(),
            bg_color: "#000000".into(),
        });
        let c1_shift = TrackClip {
            clip_id: "c1".into(),
            media_id: "v".into(),
            label: "空镜".into(),
            start_ms: 0,
            duration_ms: 4000,
            source_in_ms: 0,
            speed: 1.0,
            volume: 1.0,
            muted: false,
            locked: false,
            fade_in_ms: 0,
            fade_out_ms: 0,
            flip_horizontal: false,
            rotation: 0,
            cloud_ref: Some(CloudClipRef {
                episode_id: 7222,
                episode_number: 1,
                draft_id: "d1".into(),
                take_id: "t1".into(),
                scene_position: 0,
                position: 0,
                scene_location: Some("太官署后堂".into()),
                scene_time_of_day: Some("日 内".into()),
                ..Default::default()
            }),
            transition: None,
            transition_duration_ms: None,
            visual_effect: None,
            flashback_spans: None,
        };
        let mut p2 = p.clone();
        p2.tracks[0].clips = vec![c1_shift.clone()];
        let smart2 = SmartPlan {
            before_ms: 8000,
            duration_ms: 3000,
            decisions: vec![SmartDecision {
                clip_id: "c1".into(),
                start_ms: 5000,
                end_ms: 8000,
                duration_ms: 3000,
                ..Default::default()
            }],
            ..Default::default()
        };
        p2.tracks[0].clips[0].start_ms = 5000;
        let proj2 = vec![TrackClip { start_ms: 0, duration_ms: 3000, ..c1_shift }];
        let deduped = plan_scene_cards(
            &p2,
            &smart2,
            &strategy,
            &proj2,
            |t| t.saturating_sub(5000),
            &[],
            &tools,
        );
        assert!(deduped.is_empty(), "pre-edit overlay at 5200ms projected to 200ms must dedupe");
    }
}
