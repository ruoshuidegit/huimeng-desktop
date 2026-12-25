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
            json!({"name":n, "identity":role.map(|r| &r.identity), "clue":role.map(|r| &r.clue)})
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

pub(super) fn plan(
    p: &ProjectFile,
    plan: &SmartPlan,
    strategy: &SpeedStrategy,
    projected: &[TrackClip],
    at: impl Fn(u64) -> u64,
    mut seen: Vec<Sighting>,
    tools: &FfmpegTools,
) -> (Vec<Intro>, Vec<String>) {
    let names = roster(p, strategy);
    if names.is_empty() {
        return (vec![], vec![]);
    }
    let mut notes = Vec::new();
    let mut result = Vec::<Intro>::new();
    let mut busy: Vec<_> = p.overlays.iter().map(|o| (o.start_ms, o.end_ms)).collect();
    let mut reasons = HashMap::new();
    let mut attempts = HashMap::new();
    let min_ms = effective_min_ms(p, strategy);
    seen.sort_by_key(|s| (s.start_ms, std::cmp::Reverse(s.confidence)));
    for s in seen {
        if !s.usable() || !names.contains(&s.name) || result.iter().any(|r| r.item.text == s.name) {
            continue;
        }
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
                let obstacles = match intro_faces::inspect(tools, p, track, from, to, &s) {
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
    for name in names {
        if !result.iter().any(|r| r.item.text == name) {
            let why = reasons
                .get(&name)
                .copied()
                .unwrap_or("没有确认身份的清晰正脸");
            notes.push(format!("{name}：{why}，未加登场卡"));
        }
    }
    result.sort_by_key(|r| r.item.start_ms);
    (result, notes)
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
            || !(85..=100).contains(&card.confidence)
            || item.start_ms >= item.end_ms
            || a != card.output_start_ms
            || b != card.output_end_ms
            || b > plan.duration_ms
            || !(min_allowed..=IDEAL_MS).contains(&b.saturating_sub(a))
            || !plan
                .decisions
                .iter()
                .any(|d| d.start_ms <= item.start_ms && d.end_ms >= item.end_ms)
            || p.overlays
                .iter()
                .any(|o| o.overlay_id == item.overlay_id || (a < o.end_ms && o.start_ms < b))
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
}
