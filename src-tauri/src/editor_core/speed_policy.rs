//! 自动精剪策略只读片内源时码。控制点用源毫秒，音乐拍点和目标时长用成片毫秒。
use std::{collections::HashSet, sync::LazyLock};

use regex::Regex;
use serde::{Deserialize, Serialize};

use super::{model::EditorError, speed_media::Motion};

// 与本地逐段渲染器接受的最长窗口一致。
const MAX_WINDOW_MS: u64 = 86_400_000;
const PRESETS: &[&str] = &[
    "natural",
    "transit",
    "emotion",
    "hero",
    "impact",
    "montage",
    "accelerate",
    "decelerate",
    "beat",
    "target",
];

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeedPoint {
    pub position: f64,
    pub speed: f64,
}

fn default_true() -> bool {
    true
}

fn default_conservative() -> String {
    "conservative".into()
}

pub fn is_conservative(value: &str) -> bool {
    value.is_empty() || value == "conservative"
}

/// 精确覆盖 16:9 及更宽横屏，不误伤 4:3 素材与测试夹具。
pub fn is_landscape_16_9(width: u32, height: u32) -> bool {
    width > height && height > 0 && (width as f64 / height as f64) >= 1.65
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SpeedStrategy {
    pub mode: String,
    pub intensity: u8,
    pub genre: String,
    pub preset: String,
    pub points: Vec<SpeedPoint>,
    pub target_duration_ms: Option<u64>,
    pub auto_intros: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_scene_cards: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intro_min_duration_ms: Option<u64>,
    pub protect_dialogue: bool,
    #[serde(default = "default_true")]
    pub protect_landscape_speed: bool,
    pub protect_manual: bool,
    pub interpolate: bool,
    #[serde(
        default = "default_conservative",
        skip_serializing_if = "is_conservative"
    )]
    pub trim_aggressiveness: String,
    pub exclude_clip_ids: Vec<String>,
}

impl Default for SpeedStrategy {
    fn default() -> Self {
        Self {
            mode: "smart".into(),
            intensity: 50,
            genre: "auto".into(),
            preset: "natural".into(),
            points: Vec::new(),
            target_duration_ms: None,
            auto_intros: false,
            auto_scene_cards: None,
            intro_min_duration_ms: None,
            protect_dialogue: true,
            protect_landscape_speed: true,
            protect_manual: true,
            interpolate: true,
            trim_aggressiveness: default_conservative(),
            exclude_clip_ids: Vec::new(),
        }
    }
}

impl SpeedStrategy {
    pub fn is_aggressive(&self) -> bool {
        self.trim_aggressiveness == "aggressive"
    }

    pub fn should_plan_scene_cards(&self) -> bool {
        self.auto_scene_cards.unwrap_or(self.auto_intros)
    }

    fn policy(&self) -> &str {
        if self.mode == "custom" && self.points.is_empty() {
            &self.preset
        } else {
            &self.mode
        }
    }

    pub fn validate(&self) -> Result<(), EditorError> {
        if !matches!(
            self.mode.as_str(),
            "off"
                | "smart"
                | "natural"
                | "brisk"
                | "cinematic"
                | "action"
                | "beat"
                | "target"
                | "custom"
        ) || !matches!(
            self.genre.as_str(),
            "auto" | "drama" | "romance" | "suspense" | "comedy" | "action"
        ) || !PRESETS.contains(&self.preset.as_str())
            || self.intensity > 100
        {
            return Err(EditorError::invalid_input(
                "请核对变速模式、题材、预设和强度",
            ));
        }
        if self
            .target_duration_ms
            .is_some_and(|v| !(100..=1_800_000).contains(&v))
            || (self.policy() == "target" && self.target_duration_ms.is_none())
        {
            return Err(EditorError::invalid_input(
                "目标画面时长应在 100 毫秒至 30 分钟之间",
            ));
        }
        if !self.points.is_empty()
            && (self.mode != "custom"
                || !(2..=12).contains(&self.points.len())
                || self.points[0].position != 0.0
                || self.points.last().map(|p| p.position) != Some(1.0)
                || self
                    .points
                    .windows(2)
                    .any(|w| w[0].position >= w[1].position)
                || self.points.iter().any(|p| {
                    !(0.0..=1.0).contains(&p.position) || !(0.25..=4.0).contains(&p.speed)
                }))
        {
            return Err(EditorError::invalid_input(
                "曲线需有 2 至 12 个从 0 到 1 严格递增的控制点，倍速为 0.25 至 4",
            ));
        }
        if self
            .intro_min_duration_ms
            .is_some_and(|ms| !(400..=3000).contains(&ms))
        {
            return Err(EditorError::invalid_input(
                "人物登场卡最小时长应在 400 至 3000 毫秒之间",
            ));
        }
        if !matches!(
            self.trim_aggressiveness.as_str(),
            "conservative" | "aggressive"
        ) {
            return Err(EditorError::invalid_input(
                "请核对拖沓镜头删减程度（conservative / aggressive）",
            ));
        }
        if self.exclude_clip_ids.len() > 200
            || self.exclude_clip_ids.iter().any(|id| id.trim().is_empty())
        {
            return Err(EditorError::invalid_input("请核对保留原速的片段"));
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub struct SpeedShot {
    pub clip_id: String,
    pub duration_ms: u64,
    pub text: String,
    pub dialogue: bool,
    pub protected: bool,
    pub fps: f64,
    pub motion: Motion,
    pub suggested_preset: String,
    pub emotion: String,
    pub action_ms: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SpeedDecision {
    pub clip_id: String,
    pub preset: String,
    pub points: Vec<(u64, f64)>,
    pub duration_ms: u64,
    pub reason: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SpeedPlan {
    pub decisions: Vec<SpeedDecision>,
    pub duration_ms: u64,
    pub target_error_ms: Option<i64>,
    pub warnings: Vec<String>,
}

// 对速度倒数做 smoothstep 插值，段间加速度连续。积分给出同一源位置在成片中的时刻。
fn integral(width: f64, left: f64, right: f64, u: f64) -> f64 {
    width * (u / left + (right.recip() - left.recip()) * u.powi(3) * (1.0 - u * 0.5))
}

pub fn speed_at(points: &[(u64, f64)], source_ms: f64) -> f64 {
    for pair in points.windows(2) {
        let ((a, v), (b, w)) = (pair[0], pair[1]);
        if source_ms <= b as f64 && b > a {
            let u = ((source_ms - a as f64) / (b - a) as f64).clamp(0.0, 1.0);
            return (v.recip() + (w.recip() - v.recip()) * u * u * (3.0 - 2.0 * u)).recip();
        }
    }
    points.last().map_or(1.0, |p| p.1)
}

pub fn elapsed_ms(points: &[(u64, f64)], source_ms: f64) -> f64 {
    if points.is_empty() {
        return source_ms;
    }
    let mut total = 0.0;
    for pair in points.windows(2) {
        let ((a, v), (b, w)) = (pair[0], pair[1]);
        if b <= a {
            continue;
        }
        let width = (b - a) as f64;
        if source_ms <= b as f64 {
            return total + integral(width, v, w, ((source_ms - a as f64) / width).max(0.0));
        }
        total += width * (v.recip() + w.recip()) * 0.5;
    }
    total
}

pub fn source_ms_at(points: &[(u64, f64)], output_ms: f64) -> f64 {
    if points.is_empty() {
        return output_ms;
    }
    let mut remaining = output_ms.max(0.0);
    for pair in points.windows(2) {
        let ((a, v), (b, w)) = (pair[0], pair[1]);
        if b <= a {
            continue;
        }
        let width = (b - a) as f64;
        let duration = width * (v.recip() + w.recip()) * 0.5;
        if remaining <= duration {
            if v == w {
                return a as f64 + remaining * v;
            }
            // 所有速度均为正，源时间到成片时间的映射严格递增。
            let (mut lo, mut hi) = (0.0, 1.0);
            for _ in 0..40 {
                let mid = (lo + hi) * 0.5;
                if integral(width, v, w, mid) < remaining {
                    lo = mid;
                } else {
                    hi = mid;
                }
            }
            return a as f64 + width * (lo + hi) * 0.5;
        }
        remaining -= duration;
    }
    points.last().map_or(0.0, |p| p.0 as f64)
}

static NO_SPEECH: LazyLock<Regex> = LazyLock::new(|| {
    let label = r"(?:台词|对白|对话|旁白(?:念白)?|独白|画外音|念白|播报)";
    Regex::new(&format!(
        r"{label}\s*[：:]\s*无(?:$|[\s，,。；;、.])|(?:没有|无|不含|无需)\s*{label}(?:\s*[与及和或、]\s*{label})*"
    )).unwrap()
});
static SPEECH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"对白|对话|台词|独白|旁白|念白|画外音|说[道话：]|喊[道出：]|演唱|唱歌|吟唱|[“「].+?[”」]").unwrap()
});
static PAUSE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"留白|停顿|沉默|静默|屏息|定格|静止|凝固|无言|久久|凝望良久|不语|长久凝视").unwrap()
});
static REACTION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"落泪|泪[水光滴]|流泪|抽泣|哽咽|回眸|对视|相拥|拥抱|心动|震惊|错愕|心碎|亲吻|吻[上住]|告别|悲痛|悲伤|感动").unwrap()
});
static TRANSIT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"过场|走[向入路进出过上开到下]|行走|步行|赶路|开门|推门|关门|上车|下车|转场|穿过|驶[向出入]|移动空镜").unwrap()
});
static IMPACT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"挥拳|出拳|拳头|挥刀|拔剑|出剑|劈砍|碰撞|撞击|命中|打斗|打脸|耳光|巴掌|掌掴|踢[出中飞]|爆炸|落地|扣动扳机").unwrap()
});
static KEY_BEAT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"登场|亮相|现身|身份揭晓|逆光出场|英雄时刻|反转|悬念|集尾|钩子|揭晓|真相大白|揭开真相|弹窗|系统|结算|奖励|爆出|标题卡|片尾").unwrap()
});

pub fn is_aggressive_removable_text(text: &str, emotion: &str) -> bool {
    !PAUSE.is_match(text)
        && !PAUSE.is_match(emotion)
        && !REACTION.is_match(text)
        && !REACTION.is_match(emotion)
        && !IMPACT.is_match(text)
        && !KEY_BEAT.is_match(text)
}

pub fn is_dragging_text(text: &str) -> bool {
    TRANSIT.is_match(text) || text.contains("空镜") || text.contains("过场") || text.contains("转场")
}

fn contains(text: &str, words: &[&str]) -> bool {
    words.iter().any(|word| text.contains(word))
}

impl SpeedShot {
    fn keep(&self, reason: &str) -> SpeedDecision {
        SpeedDecision {
            clip_id: self.clip_id.clone(),
            preset: "off".into(),
            points: Vec::new(),
            duration_ms: self.duration_ms,
            reason: reason.into(),
        }
    }

    fn guard(&self, strategy: &SpeedStrategy) -> Option<&'static str> {
        if strategy.mode == "off" || strategy.intensity == 0 {
            return Some("未启用变速");
        }
        if self.protected || strategy.exclude_clip_ids.contains(&self.clip_id) {
            return Some("保留受保护或手动排除的片段");
        }
        if self.duration_ms < 500 {
            return Some("短镜头保留原速");
        }
        if !(1.0..=240.0).contains(&self.fps)
            || self.duration_ms > MAX_WINDOW_MS
            || !(0.0..=1.0).contains(&self.motion.strength)
        {
            return Some("媒体证据不足，保留原速");
        }
        if strategy.protect_dialogue
            && (self.dialogue || SPEECH.is_match(&NO_SPEECH.replace_all(&self.text, "")))
        {
            return Some("保护对白和人声");
        }
        if PAUSE.is_match(&self.text) || PAUSE.is_match(&self.emotion) {
            return Some("保留情绪停顿");
        }
        None
    }

    fn anchor(&self) -> Option<u64> {
        // 显式动作落点优先，越界落点不用于当前裁剪窗口。
        let valid = |t: &u64| *t > 0 && *t < self.duration_ms;
        self.action_ms
            .filter(valid)
            .or_else(|| self.motion.peak_ms.filter(valid))
    }

    fn minimum_speed(&self, fps: f64, interpolate: bool) -> f64 {
        (fps / (self.fps * if interpolate { 4.0 } else { 1.0 }))
            .max(self.duration_ms as f64 / MAX_WINDOW_MS as f64)
            .clamp(0.25, 1.0)
    }

    fn reaction(&self) -> bool {
        REACTION.is_match(&self.text) || REACTION.is_match(&self.emotion)
    }

    fn genre<'a>(&self, strategy: &'a SpeedStrategy) -> &'a str {
        if strategy.genre != "auto" {
            return &strategy.genre;
        }
        let text = &self.text;
        if contains(
            text,
            &["甜宠", "恋爱", "言情", "浪漫", "心动", "爱情", "婚恋"],
        ) {
            "romance"
        } else if contains(
            text,
            &["罪案", "推理", "刑侦", "悬疑", "惊悚", "恐怖", "暗黑"],
        ) {
            "suspense"
        } else if contains(text, &["喜剧", "搞笑", "喜感", "滑稽", "笑点", "包袱"]) {
            "comedy"
        } else if contains(
            text,
            &[
                "热血",
                "高燃",
                "武侠",
                "格斗",
                "动作片",
                "机甲",
                "战斗",
                "打斗",
            ],
        ) {
            "action"
        } else {
            "drama"
        }
    }

    fn select<'a>(&'a self, strategy: &'a SpeedStrategy, genre: &str) -> &'a str {
        let mode = strategy.mode.as_str();
        if matches!(mode, "off" | "natural" | "custom" | "beat" | "target") {
            return strategy.policy();
        }
        let text = &self.text;
        let hint = self.suggested_preset.as_str();
        if mode == "smart" {
            if hint == "off" {
                return "off";
            }
            if PRESETS.contains(&hint) {
                if hint == "impact" && self.anchor().is_none() {
                    return "off";
                }
                return hint;
            }
        }
        if self.reaction()
            || (genre == "romance" && contains(text, &["转身", "牵手", "凝视", "相遇"]))
        {
            return if mode == "brisk" || genre == "comedy" {
                "off"
            } else {
                "emotion"
            };
        }
        if contains(
            text,
            &[
                "蒙太奇",
                "训练",
                "成长",
                "时光流逝",
                "岁月流转",
                "快切",
                "四季更替",
            ],
        ) {
            return "montage";
        }
        if contains(
            text,
            &["登场", "亮相", "现身", "身份揭晓", "逆光出场", "英雄时刻"],
        ) {
            return "hero";
        }
        if contains(
            text,
            &[
                "反转",
                "悬念",
                "集尾",
                "钩子",
                "揭晓",
                "真相大白",
                "揭开真相",
            ],
        ) {
            return "decelerate";
        }
        if contains(
            text,
            &[
                "追逐",
                "追击",
                "飞奔",
                "逼近",
                "逃跑",
                "冲刺",
                "疾驰",
                "追赶",
                "倒计时",
            ],
        ) {
            return "accelerate";
        }
        if IMPACT.is_match(text)
            || ((mode == "action" || genre == "action")
                && (self.action_ms.is_some() || self.motion.strength >= 0.45)
                && self.anchor().is_some())
        {
            return if self.anchor().is_some() {
                "impact"
            } else {
                "accelerate"
            };
        }
        if TRANSIT.is_match(text) {
            return if mode == "cinematic" || genre == "suspense" {
                "natural"
            } else {
                "transit"
            };
        }
        if self.motion.strength < 0.05 && self.anchor().is_none() {
            return if strategy.is_aggressive()
                && matches!(mode, "smart" | "brisk" | "natural" | "action")
            {
                "transit"
            } else {
                "off"
            };
        }
        if genre == "suspense" && contains(text, &["线索", "发现", "回头", "转身", "黑影"])
        {
            return "decelerate";
        }
        if mode == "brisk" || genre == "comedy" {
            return "transit";
        }
        if mode == "cinematic" && self.anchor().is_some() {
            return "emotion";
        }
        "natural"
    }

    fn anchors(&self, preset: &str, genre: &str) -> Vec<(f64, f64)> {
        let length = self.duration_ms as f64;
        let center = self.anchor().map_or(0.5, |ms| ms as f64 / length);
        let left = self
            .motion
            .onset_ms
            .map(|t| t as f64 / length)
            .filter(|x| *x > 0.0 && *x < center)
            .unwrap_or(center * 0.6);
        let right = self
            .motion
            .end_ms
            .map(|t| t as f64 / length)
            .filter(|x| *x > center && *x < 1.0)
            .unwrap_or(center + (1.0 - center) * 0.4);
        match preset {
            "impact" => vec![
                (0.0, 1.3),
                (left, 1.8),
                (center, 0.5),
                (right, 1.5),
                (1.0, 1.0),
            ],
            "hero" => vec![
                (0.0, 1.5),
                (left, 1.3),
                (center, 0.5),
                (right, 1.0),
                (1.0, 1.2),
            ],
            "emotion" => vec![
                (0.0, 1.0),
                (center, if genre == "romance" { 0.7 } else { 0.75 }),
                (1.0, 1.0),
            ],
            "montage" => vec![
                (0.0, 1.1),
                (0.2, 1.6),
                (0.4, 0.85),
                (0.6, 1.6),
                (0.8, 0.85),
                (1.0, 1.35),
            ],
            "accelerate" => vec![(0.0, 1.0), (1.0, 1.8)],
            "decelerate" => vec![
                (0.0, 1.2),
                (1.0, if genre == "suspense" { 0.65 } else { 0.7 }),
            ],
            _ => {
                let speed = match (preset, genre) {
                    ("transit", "comedy") => 1.45,
                    ("transit", "romance") => 1.2,
                    ("transit", "action") => 1.4,
                    ("transit", _) => 1.35,
                    (_, "suspense") => 1.05,
                    (_, "comedy") => 1.15,
                    (_, "action") => 1.12,
                    _ => 1.1,
                };
                vec![(0.0, speed), (1.0, speed)]
            }
        }
    }

    fn curve(
        &self,
        preset: &str,
        genre: &str,
        strategy: &SpeedStrategy,
        fps: f64,
    ) -> SpeedDecision {
        let custom = preset == "custom";
        let anchors = if custom {
            strategy
                .points
                .iter()
                .map(|p| (p.position, p.speed))
                .collect()
        } else {
            self.anchors(preset, genre)
        };
        let strength = f64::from(strategy.intensity) / if custom { 100.0 } else { 50.0 };
        let ceiling = match preset {
            "custom" => 4.0,
            "natural" => 1.15,
            "transit" => 1.6,
            _ => 2.0,
        };
        let minimum = self.minimum_speed(fps, strategy.interpolate);
        let mut limited = false;
        // 很短的动作镜头里，几个控制点可能仅相隔一帧。智能模式压低相邻速度差，
        // 避免极短镜头中的反复抽动，显式自定义仍使用用户输入。
        let mut points = Vec::with_capacity(anchors.len());
        let mut anchors = anchors;
        let mut strength = strength;
        if strategy.mode == "smart" && anchors.len() > 2 {
            let duration = self.duration_ms as f64;
            let spacing = (3_000.0 / fps / duration).min(0.95 / (anchors.len() - 1) as f64);
            let last = anchors.len() - 1;
            for i in 1..last {
                let lower = anchors[i - 1].0 + spacing;
                let upper = 1. - spacing * (last - i) as f64;
                anchors[i].0 = anchors[i].0.clamp(lower, upper);
            }
            strength *= (duration / 2500.).clamp(0.4, 1.);
        }
        for (pos, speed) in anchors {
            let ms = (pos * self.duration_ms as f64).round() as u64;
            if points.last().is_some_and(|&(t, _)| t >= ms) {
                return self.keep("曲线控制点过密，保留原速");
            }
            let rate =
                (1.0 + (speed - 1.0) * strength).clamp(if custom { 0.25 } else { 0.4 }, ceiling);
            limited |= rate < minimum;
            points.push((ms, rate.max(minimum)));
        }
        if points.iter().all(|&(_, speed)| speed == 1.0) {
            return self.keep(if limited {
                "原片帧率不足，保留原速"
            } else {
                "保持原速"
            });
        }
        let duration_ms = elapsed_ms(&points, self.duration_ms as f64).round() as u64;
        let reason = if limited {
            "根据原片帧率限制慢放"
        } else if custom {
            "自定义速度曲线"
        } else if self.anchor().is_some() && matches!(preset, "emotion" | "impact" | "hero") {
            "围绕动作落点调整快慢"
        } else {
            "按镜头节奏调整"
        };
        SpeedDecision {
            clip_id: self.clip_id.clone(),
            preset: preset.into(),
            duration_ms,
            points,
            reason: reason.into(),
        }
    }

    fn constant(&self, duration_ms: u64, preset: &str, reason: &str) -> SpeedDecision {
        if duration_ms == self.duration_ms {
            return self.keep("已符合节奏");
        }
        let rate = self.duration_ms as f64 / duration_ms as f64;
        SpeedDecision {
            clip_id: self.clip_id.clone(),
            preset: preset.into(),
            duration_ms,
            points: vec![(0, rate), (self.duration_ms, rate)],
            reason: reason.into(),
        }
    }

    fn beat(
        &self,
        start: u64,
        beats: &[u64],
        strategy: &SpeedStrategy,
        fps: f64,
    ) -> Option<SpeedDecision> {
        let length = self.duration_ms as f64;
        let anchor = self.anchor().unwrap_or(self.duration_ms) as f64;
        let strength = f64::from(strategy.intensity) / 50.0;
        let min = self
            .minimum_speed(fps, strategy.interpolate)
            .max(1.0 - 0.15 * strength);
        let max = 1.0 + 0.25 * strength;
        let result = beats
            .iter()
            .filter_map(|&beat| {
                let offset = beat.checked_sub(start)? as f64;
                let duration = (offset * length / anchor).round();
                if duration > 0.0 && (min..=max).contains(&(length / duration)) {
                    Some(duration as u64)
                } else {
                    None
                }
            })
            .min_by_key(|d| (d.abs_diff(self.duration_ms), *d));
        result.map(|d| {
            self.constant(
                d,
                "beat",
                if anchor < length {
                    "动作峰值对齐音乐拍点"
                } else {
                    "镜尾对齐音乐拍点"
                },
            )
        })
    }
}

fn fit_target(
    shots: &[SpeedShot],
    decisions: &mut [SpeedDecision],
    adjustable: &[usize],
    strategy: &SpeedStrategy,
    fps: f64,
    target: u64,
) {
    let base = decisions.iter().map(|d| d.duration_ms).sum::<u64>();
    if base == target {
        return;
    }
    let shorter = target < base;
    let strength = f64::from(strategy.intensity) / 50.0;
    let room = adjustable
        .iter()
        .map(|&i| {
            let shot = &shots[i];
            let weight = if shot.reaction() {
                0.04
            } else if TRANSIT.is_match(&shot.text) {
                0.35
            } else {
                0.15
            };
            let duration = shot.duration_ms as f64;
            let bound = if shorter {
                (duration / (1.0 + weight * strength).min(1.6)).ceil()
            } else {
                let minimum = shot.minimum_speed(fps, strategy.interpolate).max(0.75);
                (duration / (1.0 - weight * strength).max(minimum)).floor()
            };
            shot.duration_ms.abs_diff(bound as u64)
        })
        .collect::<Vec<_>>();
    let capacity: u64 = room.iter().sum();
    if capacity == 0 {
        return;
    }
    let total = base.abs_diff(target).min(capacity);
    // 累计分配整数毫秒，最后一镜补齐舍入余差，禁止向受保护片段借用时长。
    let (mut accumulated, mut assigned) = (0_u64, 0_u64);
    for (&i, available) in adjustable.iter().zip(room) {
        accumulated += available;
        let now = (u128::from(total) * u128::from(accumulated) / u128::from(capacity)) as u64;
        let delta = now - assigned;
        let duration = if shorter {
            shots[i].duration_ms - delta
        } else {
            shots[i].duration_ms + delta
        };
        decisions[i] = shots[i].constant(duration, "target", "按可调余量匹配目标时长");
        assigned = now;
    }
}

pub fn plan_speeds_for_frame(
    shots: &[SpeedShot],
    strategy: &SpeedStrategy,
    beats_ms: &[u64],
    fps: f64,
    width: u32,
    height: u32,
) -> Result<SpeedPlan, EditorError> {
    strategy.validate()?;
    if is_landscape_16_9(width, height)
        && strategy.protect_landscape_speed
        && strategy.mode != "off"
        && strategy.intensity > 0
    {
        let decisions: Vec<SpeedDecision> = shots
            .iter()
            .map(|shot| shot.keep("横屏 16:9 默认保持 1.00× 原速"))
            .collect();
        let duration_ms: u64 = decisions.iter().map(|d| d.duration_ms).sum();
        let target_error_ms = strategy
            .target_duration_ms
            .filter(|_| strategy.policy() == "target")
            .map(|ms| duration_ms as i64 - ms as i64);
        let warning = if strategy.is_aggressive() {
            "已开启横屏 16:9 原速保护（1.00×），保留原速但激进删减模式仍会删除无对白拖沓镜头；如需调速请关闭「横屏 16:9 保持原速」"
        } else {
            "已开启横屏 16:9 原速保护（1.00×），保留原速仅清理废片；如需调速请关闭「横屏 16:9 保持原速」"
        };
        return Ok(SpeedPlan {
            decisions,
            duration_ms,
            target_error_ms,
            warnings: vec![warning.into()],
        });
    }
    plan_speeds(shots, strategy, beats_ms, fps)
}

pub fn plan_speeds(
    shots: &[SpeedShot],
    strategy: &SpeedStrategy,
    beats_ms: &[u64],
    fps: f64,
) -> Result<SpeedPlan, EditorError> {
    strategy.validate()?;
    if !(1.0..=240.0).contains(&fps) {
        return Err(EditorError::invalid_input("请核对工程帧率"));
    }
    let mut ids = HashSet::new();
    let mut source_total = 0_u64;
    for shot in shots {
        // 预留最慢 0.25 倍速的空间，确保时长投影可以用 f64 精确表达整数毫秒。
        source_total = source_total.saturating_add(shot.duration_ms);
        if shot.clip_id.trim().is_empty()
            || !ids.insert(shot.clip_id.as_str())
            || shot.duration_ms == 0
            || source_total >= 1 << 51
        {
            return Err(EditorError::invalid_input("请核对片段标识与时长"));
        }
    }
    if strategy
        .exclude_clip_ids
        .iter()
        .any(|id| !ids.contains(id.as_str()))
    {
        return Err(EditorError::invalid_input(
            "保留原速的片段不在本次主轨中，请重新预览",
        ));
    }
    let mut decisions = Vec::with_capacity(shots.len());
    let mut adjustable = Vec::new();
    let mut position = 0;
    let mut warnings = Vec::new();
    let mut target_mode = strategy.policy() == "target";
    let mut beat_mode = strategy.policy() == "beat";
    let mut last_accent: Option<u64> = None;
    for (index, shot) in shots.iter().enumerate() {
        let decision = if let Some(reason) = shot.guard(strategy) {
            shot.keep(reason)
        } else {
            let genre = shot.genre(strategy);
            let preset = shot.select(strategy, genre);
            match preset {
                "off" => shot.keep(
                    if strategy.mode == "smart" && shot.suggested_preset == "off" {
                        "按分镜建议保留原速"
                    } else {
                        "没有明确的变速需求"
                    },
                ),
                "target" => {
                    target_mode = true;
                    adjustable.push(index);
                    shot.keep("保持原时长")
                }
                "beat" => {
                    beat_mode = true;
                    let result = shot.beat(position, beats_ms, strategy, fps);
                    // 智能模式可混合多种建议。已对准的音乐落点不能再受前段定长分摊影响。
                    if result.is_some() {
                        adjustable.clear();
                    }
                    result.unwrap_or_else(|| shot.keep("可调范围内无可靠音乐拍点"))
                }
                "impact" | "hero" | "montage" if strategy.mode == "smart" => {
                    let accent = position + shot.anchor().unwrap_or(shot.duration_ms / 2);
                    if last_accent.is_some_and(|t| accent.saturating_sub(t) < 2_000) {
                        shot.keep("与上一动作重音过近，保留动作衔接")
                    } else {
                        let adjusted = shot.curve(preset, genre, strategy, fps);
                        if !adjusted.points.is_empty() {
                            last_accent = Some(
                                position
                                    + elapsed_ms(&adjusted.points, (accent - position) as f64)
                                        .round() as u64,
                            );
                        }
                        adjusted
                    }
                }
                _ => shot.curve(preset, genre, strategy, fps),
            }
        };
        position += decision.duration_ms;
        decisions.push(decision);
    }
    if beat_mode && beats_ms.is_empty() && strategy.intensity > 0 {
        warnings.push("缺少可靠音乐拍点，已保留相关镜头原速".into());
    }
    let target = strategy.target_duration_ms.filter(|_| target_mode);
    if let Some(ms) = target {
        fit_target(shots, &mut decisions, &adjustable, strategy, fps, ms);
    } else if target_mode {
        warnings.push("未指定目标画面时长，已保留相关镜头原速".into());
    }
    let duration_ms: u64 = decisions.iter().map(|d| d.duration_ms).sum();
    let target_error_ms = target.map(|ms| duration_ms as i64 - ms as i64);
    if let Some(error) = target_error_ms.filter(|err| err.unsigned_abs() as f64 * fps > 500.0) {
        warnings.push(format!(
            "受保护片段、帧率和变速范围限制，实际画面时长与目标相差 {} 毫秒",
            error.unsigned_abs()
        ));
    }
    Ok(SpeedPlan {
        decisions,
        duration_ms,
        target_error_ms,
        warnings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shot(id: &str, text: &str) -> SpeedShot {
        SpeedShot {
            clip_id: id.into(),
            text: text.into(),
            duration_ms: 4000,
            dialogue: false,
            protected: false,
            fps: 24.0,
            motion: Motion {
                onset_ms: Some(800),
                peak_ms: Some(1500),
                end_ms: Some(1800),
                strength: 0.6,
            },
            suggested_preset: "auto".into(),
            emotion: String::new(),
            action_ms: None,
        }
    }

    fn mode(name: &str) -> SpeedStrategy {
        SpeedStrategy {
            mode: name.into(),
            ..SpeedStrategy::default()
        }
    }

    fn one(s: &SpeedShot, strategy: &SpeedStrategy) -> SpeedDecision {
        plan_speeds(std::slice::from_ref(s), strategy, &[], 24.0)
            .unwrap()
            .decisions
            .remove(0)
    }

    #[test]
    fn preset_selection_from_shot_and_motion() {
        for (text, expected) in [
            ("跟拍", "natural"),
            ("走向车站", "transit"),
            ("回眸落泪", "emotion"),
            ("主角登场", "hero"),
            ("挥拳", "impact"),
            ("训练蒙太奇", "montage"),
            ("汽车追逐", "accelerate"),
            ("集尾悬念", "decelerate"),
        ] {
            let s = shot("a", text);
            let actual = one(&s, &mode("smart"));
            assert_eq!(actual.preset, expected);
            let preset = SpeedStrategy {
                preset: expected.into(),
                ..mode("custom")
            };
            assert_eq!(actual.points, one(&s, &preset).points);
            assert_eq!(actual.points.first().unwrap().0, 0);
            assert_eq!(actual.points.last().unwrap().0, s.duration_ms);
            assert_eq!(
                elapsed_ms(&actual.points, 4000.0).round() as u64,
                actual.duration_ms
            );
        }
    }

    #[test]
    fn curve_inverse_and_action_evidence() {
        let mut s = shot("a", "挥拳");
        s.action_ms = Some(1380);
        let d = one(&s, &mode("smart"));
        assert_eq!(d.points[2], (1380, 0.5));
        assert_eq!(d.points[1].0, 800);
        assert_eq!(d.points[3].0, 1800);
        for at in [0.0, 450.0, 800.0, 1380.0, 1799.0, 2080.0, 4000.0] {
            let duration = elapsed_ms(&d.points, at);
            assert!((source_ms_at(&d.points, duration) - at).abs() < 1e-6);
            if at > 0.0 && at < 4000.0 {
                let delta = elapsed_ms(&d.points, at + 0.01) - elapsed_ms(&d.points, at - 0.01);
                assert!((0.02 / delta - speed_at(&d.points, at)).abs() < 1e-6);
            }
        }
        s.action_ms = Some(4100);
        assert_eq!(one(&s, &mode("smart")).points[2].0, 1500);
    }

    #[test]
    fn short_impact_accent_has_room_and_is_not_repeated_on_next_reverse_angle() {
        let mut a = shot("first", "出拳");
        a.duration_ms = 1200;
        a.motion.onset_ms = Some(42);
        a.action_ms = Some(600);
        let mut b = a.clone();
        b.clip_id = "second".into();
        let p = plan_speeds(&[a, b], &mode("smart"), &[], 24.).unwrap();
        assert!(p.decisions[0]
            .points
            .windows(2)
            .all(|x| x[1].0 - x[0].0 >= 125));
        assert!(p.decisions[0].points[2].1 > 0.5);
        assert_eq!(p.decisions[1].preset, "off");
    }

    #[test]
    fn no_forced_speed_or_dialogue_override() {
        let mut s = shot("a", "");
        s.motion = Motion::default();
        assert!(one(&s, &mode("smart")).points.is_empty());
        s.suggested_preset = "impact".into();
        assert!(one(&s, &mode("smart")).points.is_empty());
        s.action_ms = Some(1200);
        assert_eq!(one(&s, &mode("smart")).preset, "impact");
        s.suggested_preset = "off".into();
        assert!(one(&s, &mode("smart")).points.is_empty());
        s.suggested_preset = "transit".into();
        s.text = "推门，全程无对白与旁白念白。台词：无".into();
        assert_eq!(one(&s, &mode("smart")).preset, "transit");
        s.text = "他张嘴打了个哈欠，推门离开。".into();
        assert_eq!(one(&s, &mode("smart")).preset, "transit");
        s.dialogue = true;
        assert!(one(&s, &mode("smart")).points.is_empty());
        s.dialogue = false;
        s.text = "他说道：“再见。”".into();
        assert!(one(&s, &mode("smart")).points.is_empty());
        s.text = "沉默留白".into();
        assert!(one(&s, &mode("brisk")).points.is_empty());
        s.text.clear();
        s.protected = true;
        assert!(one(&s, &mode("natural")).points.is_empty());
    }

    #[test]
    fn genre_intensity_and_frame_budget() {
        let mut s = shot("a", "推门");
        let mut strategy = mode("smart");
        strategy.genre = "comedy".into();
        let comedy = one(&s, &strategy).duration_ms;
        strategy.genre = "romance".into();
        assert!(one(&s, &strategy).duration_ms > comedy);
        strategy.intensity = 0;
        assert_eq!(one(&s, &strategy).preset, "off");
        s.emotion = "心碎".into();
        strategy.intensity = 50;
        strategy.interpolate = false;
        assert!(one(&s, &strategy).points.is_empty());
        s.fps = 60.0;
        assert!(one(&s, &strategy).duration_ms > s.duration_ms);
    }

    #[test]
    fn target_distributes_only_available_duration() {
        let mut protected = shot("b", "对白");
        protected.dialogue = true;
        let items = [shot("a", "走路"), protected, shot("c", "回眸")];
        let mut strategy = SpeedStrategy {
            target_duration_ms: Some(11551),
            ..mode("target")
        };
        let result = plan_speeds(&items, &strategy, &[], 24.0).unwrap();
        assert_eq!(result.target_error_ms, Some(0));
        assert_eq!(result.decisions[1].duration_ms, 4000);
        assert!(result.decisions[0].duration_ms < result.decisions[2].duration_ms);
        strategy.target_duration_ms = Some(12699);
        assert_eq!(
            plan_speeds(&items, &strategy, &[], 24.0)
                .unwrap()
                .duration_ms,
            12699
        );
        strategy.target_duration_ms = Some(5000);
        let impossible = plan_speeds(&items, &strategy, &[], 24.0).unwrap();
        assert!(impossible.target_error_ms.unwrap() > 0 && !impossible.warnings.is_empty());
    }

    #[test]
    fn beat_uses_changed_start_and_missing_beats_keep_original() {
        let s = shot("a", "过场");
        let mut second = shot("b", "走路");
        second.motion = Motion::default();
        let items = [s, second];
        let result = plan_speeds(&items, &mode("beat"), &[1300, 7100], 24.0).unwrap();
        assert!((elapsed_ms(&result.decisions[0].points, 1500.0) - 1300.0).abs() <= 0.5);
        assert_eq!(result.duration_ms, 7100);
        let missing = plan_speeds(&items, &mode("beat"), &[], 24.0).unwrap();
        assert_eq!(missing.duration_ms, 8000);
        assert!(!missing.warnings.is_empty());
    }

    #[test]
    fn serde_defaults_and_custom_points() {
        let mut strategy: SpeedStrategy = serde_json::from_str("{}").unwrap();
        assert_eq!(strategy.mode, "smart");
        assert_eq!(strategy.genre, "auto");
        assert!(!strategy.auto_intros);
        assert!(
            strategy.protect_dialogue
                && strategy.protect_landscape_speed
                && strategy.protect_manual
                && strategy.interpolate
        );
        let mut s = shot("a", "快速走过走廊");
        s.suggested_preset = "transit".into();
        let locked = plan_speeds_for_frame(&[s.clone()], &mode("brisk"), &[], 24.0, 1920, 1080)
            .unwrap();
        assert!(locked.decisions[0].points.is_empty());
        assert_eq!(locked.decisions[0].preset, "off");
        assert!(locked.warnings.iter().any(|w| w.contains("16:9")));
        let mut allow = mode("brisk");
        allow.protect_landscape_speed = false;
        let unlocked = plan_speeds_for_frame(&[s], &allow, &[], 24.0, 1920, 1080).unwrap();
        assert!(!unlocked.decisions[0].points.is_empty());
        assert!(!is_landscape_16_9(160, 120));
        assert!(is_landscape_16_9(1920, 1080));
        strategy.mode = "custom".into();
        strategy.intensity = 100;
        strategy.points = vec![
            SpeedPoint {
                position: 0.0,
                speed: 2.0,
            },
            SpeedPoint {
                position: 1.0,
                speed: 2.0 / 3.0,
            },
        ];
        let result = one(&shot("a", ""), &strategy);
        assert_eq!(result.preset, "custom");
        assert_eq!(result.duration_ms, 4000);
        assert!((elapsed_ms(&result.points, 2000.0) - 1375.0).abs() < 1e-6);
        strategy.points[0].position = f64::NAN;
        assert!(strategy.validate().is_err());
        assert!(mode("target").validate().is_err());
        assert!(mode("unknown").validate().is_err());
        assert!(serde_json::from_str::<SpeedStrategy>(r#"{"unexpected":true}"#).is_err());
    }

    #[test]
    fn mixed_advice_respects_beat_and_exclusions() {
        let mut early = shot("early", "");
        early.suggested_preset = "target".into();
        let mut timed = shot("timed", "");
        timed.suggested_preset = "beat".into();
        let mut late = early.clone();
        late.clip_id = "late".into();
        let mut strategy = SpeedStrategy {
            target_duration_ms: Some(11600),
            ..mode("smart")
        };
        let items = [early, timed, late];
        let plan = plan_speeds(&items, &strategy, &[5500], 24.0).unwrap();
        assert_eq!(plan.decisions[0].duration_ms, 4000);
        assert_eq!(plan.decisions[1].duration_ms, 4000);
        assert_eq!(plan.decisions[2].duration_ms, 3600);
        strategy.exclude_clip_ids = vec!["late".into()];
        let protected = plan_speeds(&items, &strategy, &[5500], 24.0).unwrap();
        assert_eq!(protected.target_error_ms, Some(400));
        strategy.exclude_clip_ids = vec!["unknown".into()];
        assert!(plan_speeds(&items, &strategy, &[5500], 24.0).is_err());
    }

    #[test]
    fn aggressive_trim_serde_defaults_and_policy() {
        let def = SpeedStrategy::default();
        assert_eq!(def.trim_aggressiveness, "conservative");
        let serialized_def = serde_json::to_value(&def).unwrap();
        assert!(serialized_def.get("trim_aggressiveness").is_none());

        let legacy: SpeedStrategy = serde_json::from_str("{}").unwrap();
        assert_eq!(legacy.trim_aggressiveness, "conservative");
        assert!(!legacy.is_aggressive());

        let agg = SpeedStrategy {
            trim_aggressiveness: "aggressive".into(),
            ..mode("smart")
        };
        assert!(agg.is_aggressive());
        assert_eq!(
            serde_json::to_value(&agg).unwrap()["trim_aggressiveness"],
            "aggressive"
        );
        agg.validate().unwrap();

        let mut invalid = agg.clone();
        invalid.trim_aggressiveness = "extreme".into();
        assert!(invalid.validate().is_err());

        let mut low = shot("low", "空镜走廊");
        low.motion = Motion {
            onset_ms: None,
            peak_ms: None,
            end_ms: None,
            strength: 0.02,
        };
        assert_eq!(one(&low, &mode("smart")).preset, "off");
        for m in ["smart", "brisk", "action"] {
            let s = SpeedStrategy {
                trim_aggressiveness: "aggressive".into(),
                ..mode(m)
            };
            assert_eq!(one(&low, &s).preset, "transit");
        }
        let nat = SpeedStrategy {
            trim_aggressiveness: "aggressive".into(),
            ..mode("natural")
        };
        assert_eq!(one(&low, &nat).preset, "natural");

        let locked = plan_speeds_for_frame(&[low], &agg, &[], 24.0, 1920, 1080).unwrap();
        assert!(locked.decisions[0].points.is_empty());
        assert!(locked
            .warnings
            .iter()
            .any(|w| w.contains("16:9") && w.contains("激进删减")));

        assert!(is_aggressive_removable_text("走廊空镜", "平淡"));
        assert!(!is_aggressive_removable_text("主角登场", "紧张"));
        assert!(!is_aggressive_removable_text("回眸落泪", "悲伤"));
        assert!(!is_aggressive_removable_text("挥拳", "激烈"));
        assert!(!is_aggressive_removable_text("沉默", "凝重"));
        assert!(is_dragging_text("走廊空镜"));
        assert!(is_dragging_text("走路"));
    }
}
