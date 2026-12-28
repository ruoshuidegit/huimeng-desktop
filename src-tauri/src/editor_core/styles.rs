//! 网页端时间轴样式快照。预览、MP4 和剪映图层使用同一份排版数据。
use super::model::{EditorError, NineGridAnchor, OverlayItem, ProjectFile, SubtitleCue};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, sync::{Arc, OnceLock}};

#[derive(Deserialize)]
struct Catalog {
    default: String,
    packs: BTreeMap<String, Pack>,
}
#[derive(Deserialize)]
struct Pack {
    config: Arc<Config>,
}

#[derive(Clone, Deserialize)]
pub struct Config {
    pub palette: Palette,
    pub typography: Typography,
    pub ornament: String,
    pub animation_default: String,
    pub slots: BTreeMap<String, Slot>,
    pub subtitle_styles: BTreeMap<String, SubtitleStyle>,
}
#[derive(Clone, Deserialize)]
pub struct Palette {
    pub primary_color: String,
    pub secondary_color: String,
    pub accent_color: String,
    pub bg_color: String,
    pub bg_alpha: f32,
    pub border_color: String,
    pub shadow_color: String,
}
#[derive(Clone, Deserialize)]
pub struct Typography {
    pub title_font: String,
    pub body_font: String,
}
#[derive(Clone, Deserialize)]
pub struct Slot {
    pub orientation: String,
    pub scale: f32,
    pub animation: String,
    pub max_width_ratio_9_16: f32,
    pub max_width_ratio_16_9: f32,
}
#[derive(Clone, Deserialize)]
pub struct SubtitleStyle {
    pub font: String,
    pub size_ratio: f32,
    pub primary_color: String,
    pub outline_color: String,
    pub outline_width: f32,
    pub shadow_depth: f32,
    pub margin_v_ratio: f32,
    pub bold: bool,
}

include!(concat!(env!("OUT_DIR"), "/timeline_styles_key.rs"));

fn catalog() -> &'static Catalog {
    static DATA: OnceLock<Catalog> = OnceLock::new();
    DATA.get_or_init(|| {
        use flate2::read::DeflateDecoder;
        use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, CHACHA20_POLY1305};
        use std::io::Read;
        use zeroize::Zeroize;

        let mut key_bytes = [0u8; 32];
        for i in 0..32 {
            key_bytes[i] = STYLE_KEY_MASK_A[i] ^ STYLE_KEY_MASK_B[i];
        }
        let unbound = UnboundKey::new(&CHACHA20_POLY1305, &key_bytes).expect("样式密钥无效");
        key_bytes.zeroize();
        let key = LessSafeKey::new(unbound);

        let mut buf = include_bytes!(concat!(env!("OUT_DIR"), "/timeline_styles.enc")).to_vec();
        let plain = key
            .open_in_place(Nonce::assume_unique_for_key(STYLE_NONCE), Aad::from(b"hm-styles-v1"), &mut buf)
            .expect("内置样式校验失败");

        let mut json_bytes = Vec::new();
        DeflateDecoder::new(&*plain)
            .read_to_end(&mut json_bytes)
            .expect("内置样式解压失败");
        buf.zeroize();

        let parsed: Catalog =
            serde_json::from_slice(&json_bytes).expect("内置样式解析失败");
        json_bytes.zeroize();
        parsed
    })
}
fn dynamic_packs() -> &'static std::sync::Mutex<BTreeMap<String, Arc<Config>>> {
    static CACHE: OnceLock<std::sync::Mutex<BTreeMap<String, Arc<Config>>>> = OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(BTreeMap::new()))
}

#[derive(Deserialize)]
struct DynamicPackEnvelope {
    pack_code: String,
    config: Config,
}

/// 仅接受经 `entitlement::decrypt_style_pack_json` 解密验证后的云端扩展样式包（Arc 避免重复加载内存泄漏）。
pub fn install_dynamic_pack_json(plain_json: &[u8]) -> Result<String, EditorError> {
    let parsed: DynamicPackEnvelope = serde_json::from_slice(plain_json)
        .map_err(|_| EditorError::invalid_input("云端样式包结构无效"))?;
    let mut map = dynamic_packs()
        .lock()
        .map_err(|_| EditorError::io_error("样式缓存锁异常"))?;
    if !map.contains_key(&parsed.pack_code) && map.len() >= 64 {
        return Err(EditorError::invalid_input("已加载扩展样式包数量达上限"));
    }
    map.insert(parsed.pack_code.clone(), Arc::new(parsed.config));
    Ok(parsed.pack_code)
}

pub(super) fn pack_codes() -> Vec<&'static str> {
    catalog().packs.keys().map(String::as_str).collect()
}
pub(super) fn config(code: &str) -> Result<Arc<Config>, EditorError> {
    if let Some(p) = catalog().packs.get(code) {
        return Ok(Arc::clone(&p.config));
    }
    if let Ok(map) = dynamic_packs().lock() {
        if let Some(cfg) = map.get(code) {
            return Ok(Arc::clone(cfg));
        }
    }
    Err(EditorError::invalid_input("未找到此剪辑主题，请重新选择"))
}

#[derive(Clone, Default, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Overrides {
    pub primary_color: Option<String>,
    pub secondary_color: Option<String>,
    pub accent_color: Option<String>,
    pub bg_color: Option<String>,
    pub bg_alpha: Option<f32>,
    pub border_color: Option<String>,
    pub title_font: Option<String>,
    pub body_font: Option<String>,
    pub orientation: Option<String>,
    pub scale: Option<f32>,
    pub subtitle_font: Option<String>,
    pub subtitle_size_ratio: Option<f32>,
    pub subtitle_color: Option<String>,
}

impl Overrides {
    fn validate(&self) -> Result<(), EditorError> {
        for color in [
            &self.primary_color,
            &self.secondary_color,
            &self.accent_color,
            &self.bg_color,
            &self.border_color,
            &self.subtitle_color,
        ]
        .into_iter()
        .flatten()
        {
            if color.len() != 7
                || !color.starts_with('#')
                || !color.as_bytes()[1..].iter().all(u8::is_ascii_hexdigit)
            {
                return Err(EditorError::invalid_input("颜色格式应为 #RRGGBB"));
            }
        }
        for font in [&self.title_font, &self.body_font, &self.subtitle_font]
            .into_iter()
            .flatten()
        {
            if !matches!(font.as_str(), "sans" | "sans_bold" | "serif" | "serif_bold") {
                return Err(EditorError::invalid_input("未知字体"));
            }
        }
        if self.bg_alpha.is_some_and(|v| !(0.0..=1.0).contains(&v))
            || self.scale.is_some_and(|v| !(0.5..=1.8).contains(&v))
            || self
                .subtitle_size_ratio
                .is_some_and(|v| !(0.025..=0.10).contains(&v))
            || self
                .orientation
                .as_deref()
                .is_some_and(|v| !matches!(v, "vertical" | "horizontal"))
        {
            return Err(EditorError::invalid_input(
                "不支持的方向、透明度、缩放或字幕字号",
            ));
        }
        Ok(())
    }
    fn apply(&self, cfg: &mut Config, slot: &str) -> Result<(), EditorError> {
        self.validate()?;
        let spec = cfg
            .slots
            .get_mut(slot)
            .ok_or_else(|| EditorError::invalid_input("未知包装模板"))?;
        if let Some(s) = self.scale {
            spec.scale = s;
        }
        if let Some(v) = &self.orientation {
            spec.orientation.clone_from(v);
        }
        let p = &mut cfg.palette;
        if let Some(a) = self.bg_alpha {
            p.bg_alpha = a;
        }
        for (dst, src) in [
            (&mut p.primary_color, &self.primary_color),
            (&mut p.secondary_color, &self.secondary_color),
            (&mut p.accent_color, &self.accent_color),
            (&mut p.border_color, &self.border_color),
            (&mut p.bg_color, &self.bg_color),
            (&mut cfg.typography.title_font, &self.title_font),
            (&mut cfg.typography.body_font, &self.body_font),
        ] {
            if let Some(v) = src {
                dst.clone_from(v);
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Packaging {
    pub pack_code: String,
    pub theme_overrides: Overrides,
    pub subtitle_enabled: bool,
    pub subtitle_role_styles_enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtitle_display_replace_preset: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtitle_display_replacements: Option<BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtitle_anchor_lock: Option<bool>,
}
impl Default for Packaging {
    fn default() -> Self {
        Self {
            pack_code: catalog().default.clone(),
            theme_overrides: Overrides::default(),
            subtitle_enabled: true,
            subtitle_role_styles_enabled: true,
            subtitle_display_replace_preset: None,
            subtitle_display_replacements: None,
            subtitle_anchor_lock: None,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Design {
    /// 不指定时跟随工程；主文案只有 OverlayItem.text 一个来源。
    pub pack_code: Option<String>,
    pub fields: BTreeMap<String, String>,
    pub animation: Option<String>,
    pub theme_overrides: Overrides,
}

pub fn luminance(hex: &str) -> f32 {
    let v = super::graphics::parse_hex_color(hex, super::graphics::Rgba::new(255, 255, 255, 255));
    let linear = |c: u8| {
        let x = c as f32 / 255.;
        if x <= 0.04045 {
            x / 12.92
        } else {
            ((x + 0.055) / 1.055).powf(2.4)
        }
    };
    linear(v.r) * 0.2126 + linear(v.g) * 0.7152 + linear(v.b) * 0.0722
}

impl Packaging {
    pub fn validate(&self) -> Result<(), EditorError> {
        config(&self.pack_code)?;
        if let Some(preset) = self.subtitle_display_replace_preset.as_deref() {
            if !matches!(preset, "none" | "short_drama_cn") {
                return Err(EditorError::invalid_input("不支持的字幕展示替换预设"));
            }
        }
        if let Some(map) = &self.subtitle_display_replacements {
            if map.len() > 32 {
                return Err(EditorError::invalid_input("字幕展示替换规则最多 32 条"));
            }
            for (raw_k, raw_v) in map {
                let k = raw_k.trim();
                let v = raw_v.trim();
                let k_len = k.chars().count();
                let v_len = v.chars().count();
                if !(1..=16).contains(&k_len)
                    || !(1..=16).contains(&v_len)
                    || k.chars().any(char::is_control)
                    || v.chars().any(char::is_control)
                {
                    return Err(EditorError::invalid_input(
                        "字幕展示替换规则须为 1–16 个不含控制字符的字符",
                    ));
                }
            }
        }
        self.theme_overrides.validate()
    }

    pub fn anchor_locked(&self) -> bool {
        self.subtitle_anchor_lock.unwrap_or(true)
    }

    pub fn display_replacements(&self) -> Vec<(String, String)> {
        let mut merged: BTreeMap<String, String> = BTreeMap::new();
        if self.subtitle_display_replace_preset.as_deref() == Some("short_drama_cn") {
            merged.insert("死".into(), "亖".into());
        }
        if let Some(custom) = &self.subtitle_display_replacements {
            for (raw_k, raw_v) in custom {
                let k = raw_k.trim();
                let v = raw_v.trim();
                if !k.is_empty() && !v.is_empty() {
                    merged.insert(k.to_owned(), v.to_owned());
                }
            }
        }
        let mut pairs: Vec<(String, String)> = merged.into_iter().collect();
        pairs.sort_by(|a, b| {
            b.0.chars()
                .count()
                .cmp(&a.0.chars().count())
                .then_with(|| a.0.cmp(&b.0))
        });
        pairs
    }

    /// 仅对展示与导出副本做单向敏感字替换，严禁写回原字幕或剧本。
    pub fn apply_subtitle_display(&self, text: &str) -> String {
        let pairs = self.display_replacements();
        if text.is_empty() || pairs.is_empty() {
            return text.to_owned();
        }
        let mut out = text.to_owned();
        for (src, dst) in pairs {
            if out.contains(&src) {
                out = out.replace(&src, &dst);
            }
        }
        out
    }

    pub fn card(&self, item: &OverlayItem) -> Result<Config, EditorError> {
        let slot = &item.slot_type;
        let code = item
            .design
            .as_ref()
            .and_then(|v| v.pack_code.as_deref())
            .unwrap_or(&self.pack_code);
        let base = config(code)?;
        let mut cfg = (*base).clone();
        self.theme_overrides.apply(&mut cfg, slot)?;
        if let Some(design) = &item.design {
            if design.fields.len() > 8
                || design.fields.iter().any(|(k, v)| {
                    !matches!(
                        k.as_str(),
                        "badge" | "subtitle" | "time_label" | "episode_label" | "subtext"
                    ) || v.chars().count() > 240
                })
            {
                return Err(EditorError::invalid_input("包装字段无效或超过 240 字"));
            }
            design.theme_overrides.apply(&mut cfg, slot)?;
            if let Some(anim) = &design.animation {
                if !matches!(
                    anim.as_str(),
                    "auto"
                        | "none"
                        | "slide_left"
                        | "ink_fade"
                        | "soft_fade"
                        | "typewriter_fade"
                        | "pop_slash"
                ) {
                    return Err(EditorError::invalid_input("未知包装动效"));
                }
                if anim != "auto" {
                    cfg.animation_default.clone_from(anim);
                    return Ok(cfg);
                }
            }
        } else {
            // 旧工程只保留原配色，不再走旧胶囊绘制器。
            cfg.palette.primary_color.clone_from(&item.fg_color);
            cfg.palette.bg_color.clone_from(&item.bg_color);
            cfg.palette.accent_color.clone_from(&item.bg_color);
        }
        if cfg.slots[slot].animation != "auto" {
            cfg.animation_default = cfg.slots[slot].animation.clone();
        }
        Ok(cfg)
    }

    pub fn subtitle(&self, role: &str) -> Result<SubtitleStyle, EditorError> {
        self.validate()?;
        let key = if self.subtitle_role_styles_enabled && matches!(role, "narration" | "monologue")
        {
            role
        } else {
            "dialogue"
        };
        let mut style = config(&self.pack_code)?.subtitle_styles[key].clone();
        if self.anchor_locked() && key != "dialogue" {
            style.margin_v_ratio = config(&self.pack_code)?.subtitle_styles["dialogue"].margin_v_ratio;
        }
        let ov = &self.theme_overrides;
        if let Some(font) = &ov.subtitle_font {
            style.font.clone_from(font);
            style.bold = font.ends_with("_bold");
        }
        if let Some(ratio) = ov.subtitle_size_ratio {
            style.size_ratio = ratio;
        }
        if let Some(color) = ov
            .subtitle_color
            .as_ref()
            .or_else(|| ov.primary_color.as_ref().filter(|_| key == "dialogue"))
        {
            style.primary_color.clone_from(color);
            let (fg, bg) = (luminance(color), luminance(&style.outline_color));
            if (fg.max(bg) + 0.05) / (fg.min(bg) + 0.05) < 3. {
                style.outline_color = if fg < 0.18 { "#FFFFFF" } else { "#000000" }.to_owned();
            }
        }
        Ok(style)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub platform_safe_zone: String,
    pub packaging: Packaging,
}
impl From<&ProjectFile> for Frame {
    fn from(project: &ProjectFile) -> Self {
        Self {
            width: project.width & !1,
            height: project.height & !1,
            platform_safe_zone: project.platform_safe_zone.clone(),
            packaging: project.packaging.clone(),
        }
    }
}
impl Frame {
    pub fn validate(&self) -> Result<(), EditorError> {
        if !(32..=8192).contains(&self.width)
            || !(32..=8192).contains(&self.height)
            || !matches!(
                self.platform_safe_zone.as_str(),
                "standard" | "short_drama_vertical"
            )
        {
            return Err(EditorError::invalid_input("不支持的画幅尺寸或安全区"));
        }
        self.packaging.validate()
    }
    pub fn metrics(&self, style: &SubtitleStyle) -> (f32, u32, usize) {
        let (w, h) = (self.width as f32, self.height as f32);
        let vertical = w < h;
        let size = h.min(1.6 * w) * style.size_ratio;
        let margin = if vertical && self.platform_safe_zone == "short_drama_vertical" {
            style.margin_v_ratio.max(0.165)
        } else {
            style.margin_v_ratio
        } * h;
        let capacity = ((w * if vertical { 0.82 } else { 0.90 }) / size
            - 2. * style.outline_width / 54.)
            .floor() as usize;
        (
            size,
            if vertical {
                margin.ceil()
            } else {
                margin.round()
            } as u32,
            capacity.clamp(1, if vertical { 12 } else { 18 }),
        )
    }
    pub fn clearance(&self) -> Result<i32, EditorError> {
        let (size, margin, _) = self.metrics(&self.packaging.subtitle("dialogue")?);
        Ok(margin as i32 + 3 * size.round() as i32)
    }
}

pub fn subtitle_role(text: &str) -> &'static str {
    let t = text.trim_start();
    if [
        "（内心",
        "（心声",
        "（独白",
        "（OS",
        "(OS",
        "(独白",
        "【心声】",
        "【独白】",
        "【内心】",
    ]
    .iter()
    .any(|s| t.starts_with(s))
    {
        "monologue"
    } else if [
        "【旁白】",
        "【系统】",
        "【字幕】",
        "【画外音】",
        "[旁白]",
        "[系统]",
        "旁白：",
        "旁白:",
        "系统提示：",
    ]
    .iter()
    .any(|s| t.starts_with(s))
    {
        "narration"
    } else {
        "dialogue"
    }
}

fn voiced(c: char) -> bool {
    !c.is_whitespace() && !"，。！？、；：…—,.!?;:-\"'“”‘’()（）【】[]《》".contains(c)
}

/// 中文优先在标点、短语边界处换屏，尾部不留孤字；按有效字数连续分配原有时间。
pub fn pages(cue: &SubtitleCue, limit: usize) -> Vec<SubtitleCue> {
    let mut rest = cue.text.trim();
    let mut parts = Vec::new();
    while !rest.is_empty() {
        let chars = rest.char_indices().take(limit + 1).collect::<Vec<_>>();
        if chars.len() <= limit {
            parts.push(rest);
            break;
        }
        let mut cut = limit;
        for i in ((limit / 2).max(1)..=limit).rev() {
            if "，。！？；、,.!?;: ".contains(chars[i - 1].1)
                && !"，。！？、；：,.!?;:）】》”’".contains(chars[i].1)
            {
                cut = i;
                break;
            }
        }
        if cut == limit && limit >= 4 && rest[chars[limit].0..].chars().nth(1).is_none() {
            cut -= 1
        }
        while cut > 1 && "，。！？、；：,.!?;:）】》”’".contains(chars[cut].1) {
            cut -= 1
        }
        let (line, tail) = rest.split_at(chars[cut].0);
        parts.push(line.trim_end());
        rest = tail.trim_start();
    }
    let weights: Vec<u64> = parts
        .iter()
        .map(|s| s.chars().filter(|c| voiced(*c)).count().max(1) as u64)
        .collect();
    let mut total = weights.iter().sum::<u64>();
    let mut cursor = cue.start_ms;
    let hold = 600.min(cue.end_ms.saturating_sub(cursor) / parts.len().max(1) as u64);
    let mut result = vec![];
    for (i, part) in parts.iter().enumerate() {
        let remaining = cue.end_ms.saturating_sub(cursor);
        let span = ((remaining as f64 * weights[i] as f64 / total as f64).round() as u64)
            .clamp(hold, remaining - hold * (parts.len() - i - 1) as u64);
        if span > 0 {
            result.push(SubtitleCue {
                text: part.to_string(),
                start_ms: cursor,
                end_ms: cursor + span,
                ..cue.clone()
            });
        }
        cursor += span;
        total -= weights[i];
    }
    result
}

#[derive(Debug, Default, Clone, Copy, Serialize)]
pub struct Motion {
    pub fade_in_ms: f64,
    pub fade_out_ms: f64,
    pub dx: f64,
    pub dy: f64,
}
impl Motion {
    pub fn for_card(animation: &str, anchor: NineGridAnchor, duration: u64, short: u32) -> Self {
        if duration < 200 || animation == "none" {
            return Self::default();
        }
        let (entry, x, y) = match animation {
            "slide_left" => (300., 28., 0.),
            "pop_slash" => (200., 24., 0.),
            "typewriter_fade" => (220., 8., 0.),
            "ink_fade" => (320., 0., 12.),
            _ => (320., 0., 8.),
        };
        let unit = short as f64 / 720.;
        let sign = if matches!(
            anchor,
            NineGridAnchor::UpperRight | NineGridAnchor::MiddleRight | NineGridAnchor::LowerRight
        ) {
            1.
        } else {
            -1.
        };
        let cap = duration as f64 * 0.28;
        Self {
            fade_in_ms: cap.min(entry),
            fade_out_ms: cap.min(300.),
            dx: x * sign * unit,
            dy: y * unit,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::editor_core::{artwork, model::NineGridAnchor};
    use sha2::{Digest, Sha256};
    use std::collections::HashSet;

    #[test]
    fn catalog_card_variants_and_safe_zones() {
        assert_eq!(catalog().packs.len(), 6);
        let plaque = config("cinematic_vertical_plaque").unwrap();
        assert_eq!(plaque.slots["character_intro"].orientation, "vertical");
        assert_eq!(plaque.slots["plot_caption"].orientation, "vertical");
        assert_eq!(plaque.slots["character_intro"].max_width_ratio_16_9, 0.26);
        assert_eq!(plaque.slots["plot_caption"].max_width_ratio_16_9, 0.24);
        for (width, height) in [(640, 360), (360, 640)] {
            for slot in [
                "character_intro",
                "plot_caption",
                "chapter_card",
                "callout_badge",
            ] {
                let mut seen = HashSet::new();
                for code in catalog().packs.keys() {
                    let frame = Frame {
                        width,
                        height,
                        platform_safe_zone: "short_drama_vertical".into(),
                        packaging: Packaging {
                            pack_code: code.clone(),
                            ..Default::default()
                        },
                    };
                    let item = OverlayItem {
                        overlay_id: "card".into(),
                        slot_type: slot.into(),
                        text: "雪夜归来".into(),
                        start_ms: 200,
                        end_ms: 2700,
                        anchor: NineGridAnchor::LowerLeft,
                        design: Some(Design {
                            fields: BTreeMap::from([
                                ("subtitle".into(), "重逢在即".into()),
                                ("badge".into(), "领衔主演".into()),
                                ("subtext".into(), "身份揭晓".into()),
                                ("episode_label".into(), "第三集".into()),
                                ("time_label".into(), "三年前".into()),
                            ]),
                            ..Default::default()
                        }),
                        style_preset: String::new(),
                        fg_color: String::new(),
                        bg_color: String::new(),
                    };
                    let layer = artwork::card(&frame, &item, true).unwrap();
                    assert!(layer.motion.fade_in_ms > 0.);
                    assert!(
                        layer.y + layer.image.height as i32
                            <= height as i32 - frame.clearance().unwrap()
                    );
                    assert!(layer.x + layer.image.width as i32 <= width as i32);
                    assert!(layer.image.data.chunks_exact(4).any(|c| c[3] > 200));
                    assert!(
                        seen.insert(Sha256::digest(&layer.image.data)),
                        "{code}:{slot}"
                    );
                }
            }
            for code in catalog().packs.keys() {
                let frame = Frame {
                    width,
                    height,
                    platform_safe_zone: "short_drama_vertical".into(),
                    packaging: Packaging {
                        pack_code: code.clone(),
                        ..Default::default()
                    },
                };
                let mut seen = HashSet::new();
                for role in ["dialogue", "monologue", "narration"] {
                    let style = frame.packaging.subtitle(role).unwrap();
                    let cue = SubtitleCue {
                        cue_id: "1".into(),
                        start_ms: 500,
                        end_ms: 4500,
                        text: "等到月光落在屋檐上，我们就出发。".into(),
                        role: role.into(),
                        speaker: None,
                        typo_hint: None,
                    };
                    let lines = pages(&cue, frame.metrics(&style).2);
                    assert_eq!(lines[0].start_ms, 500);
                    assert_eq!(lines.last().unwrap().end_ms, 4500);
                    assert_eq!(
                        lines.iter().map(|l| l.text.as_str()).collect::<String>(),
                        cue.text
                    );
                    for w in lines.windows(2) {
                        assert_eq!(w[0].end_ms, w[1].start_ms)
                    }
                    let layer = artwork::subtitle(&frame, &lines[0], &style).unwrap();
                    assert!(
                        seen.insert(Sha256::digest(&layer.image.data)),
                        "{code}:{role}"
                    );
                }
            }
        }
    }
    #[test]
    fn subtitle_and_motion_overrides() {
        let mut p = Packaging::default();
        p.theme_overrides.primary_color = Some("#000000".into());
        p.subtitle_role_styles_enabled = false;
        assert_eq!(p.subtitle("monologue").unwrap().outline_color, "#FFFFFF");
        p.theme_overrides.subtitle_size_ratio = Some(0.058);
        p.theme_overrides.subtitle_font = Some("serif".into());
        assert!(!p.subtitle("narration").unwrap().bold);
        p.theme_overrides.accent_color = Some("#无效".into());
        assert!(p.validate().is_err());
        assert_eq!(
            Motion::for_card("slide_left", NineGridAnchor::MiddleRight, 1800, 720).dx,
            28.
        );
        assert_eq!(
            Motion::for_card("none", NineGridAnchor::Center, 1800, 720).fade_in_ms,
            0.
        );
        assert_eq!(subtitle_role("【心声】就在这里"), "monologue");
        assert_eq!(subtitle_role("旁白：夜色将至"), "narration");
    }

    #[test]
    fn display_replacements_and_anchor_lock_preserve_legacy_json() {
        let base = Packaging::default();
        let serialized = serde_json::to_string(&base).unwrap();
        assert!(!serialized.contains("subtitle_display_replace_preset"));
        assert!(!serialized.contains("subtitle_display_replacements"));
        assert!(!serialized.contains("subtitle_anchor_lock"));
        assert!(base.anchor_locked());
        assert_eq!(base.apply_subtitle_display("累死我了"), "累死我了");

        let mut custom = BTreeMap::new();
        custom.insert("拼死".into(), "拼命".into());
        let p = Packaging {
            subtitle_display_replace_preset: Some("short_drama_cn".into()),
            subtitle_display_replacements: Some(custom),
            ..Default::default()
        };
        assert!(p.validate().is_ok());
        assert_eq!(
            p.apply_subtitle_display("累死我了，我要拼死一搏"),
            "累亖我了，我要拼命一搏"
        );
        let dlg_margin = p.subtitle("dialogue").unwrap().margin_v_ratio;
        assert_eq!(p.subtitle("monologue").unwrap().margin_v_ratio, dlg_margin);
        assert_eq!(p.subtitle("narration").unwrap().margin_v_ratio, dlg_margin);

        let mut invalid = p.clone();
        invalid.subtitle_display_replace_preset = Some("bad_preset".into());
        assert!(invalid.validate().is_err());

        // 缺字回退渲染含「亖」的字幕不崩溃且产出可见像素。
        let frame = Frame {
            width: 720,
            height: 1280,
            platform_safe_zone: "short_drama_vertical".into(),
            packaging: p,
        };
        let cue = SubtitleCue {
            cue_id: "c1".into(),
            start_ms: 0,
            end_ms: 1000,
            text: "累死我了".into(),
            role: "dialogue".into(),
            speaker: None,
            typo_hint: None,
        };
        let layer = artwork::subtitle(&frame, &cue, &frame.packaging.subtitle("dialogue").unwrap())
            .unwrap();
        assert!(layer.image.data.chunks_exact(4).any(|px| px[3] > 200));
    }
}
