//! 离线剧情情绪配乐引擎：
//! 1. 独立区分三类声音：剧情背景配乐 BGM / 剧情内音乐(diegetic) / 环境与动作音效；
//! 2. 反过度静音纠偏与局部留白窗口（避免因雨声/对白/音效把大量剧情段整段静音）；
//! 3. 五档独立配乐密度（与剪辑力度解耦）：diegetic_only / restrained / standard / dense / adaptive；
//! 4. 15+ 剧情功能曲库深度分析（BPM、能量、高潮点、循环点）、多样性反单调与缺失曲风报告。
use super::{
    automix::{compute_energy_bins_250ms, decode_clip_pcm_16k},
    dialogue::Ducking,
    dubbing::probe_audio_file,
    ffmpeg::FfmpegTools,
    model::{
        push_project_snapshot, stable_uuid, AudioClip, EditorError, ProjectFile, ScoreCue,
        ScorePlan, MAX_TRACK_CLIPS,
    },
    rhythm::{detect_pcm_onsets, fit_comb_tempo_candidates},
    scoring::{scoring_profiles, ScoringProfileSpec},
    script_context::{SceneDirection, ScriptContext, ScriptScene},
};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::{Mutex, OnceLock},
    time::UNIX_EPOCH,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MusicDensity {
    DiegeticOnly,
    Restrained,
    Standard,
    Dense,
    Adaptive,
}

impl MusicDensity {
    pub fn from_str_opt(raw: Option<&str>) -> Option<Self> {
        match raw.map(str::trim)?.to_ascii_lowercase().as_str() {
            "diegetic_only" => Some(Self::DiegeticOnly),
            "restrained" => Some(Self::Restrained),
            "standard" => Some(Self::Standard),
            "dense" => Some(Self::Dense),
            "adaptive" => Some(Self::Adaptive),
            _ => None,
        }
    }

    pub fn resolve(
        override_raw: Option<&str>,
        project_setting: Option<&str>,
        _ctx: Option<&ScriptContext>,
    ) -> Self {
        Self::from_str_opt(override_raw)
            .or_else(|| Self::from_str_opt(project_setting))
            .unwrap_or(Self::Standard)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::DiegeticOnly => "diegetic_only",
            Self::Restrained => "restrained",
            Self::Standard => "standard",
            Self::Dense => "dense",
            Self::Adaptive => "adaptive",
        }
    }

    pub fn label_cn(self) -> &'static str {
        match self {
            Self::DiegeticOnly => "仅剧情内音乐",
            Self::Restrained => "克制配乐",
            Self::Standard => "标准短剧配乐",
            Self::Dense => "高密度配乐",
            Self::Adaptive => "AI 自适应",
        }
    }

    pub fn coverage_band(self, ctx: Option<&ScriptContext>) -> (f64, f64) {
        match self {
            Self::DiegeticOnly => (0.0, 1.0),
            Self::Restrained => (0.30, 0.50),
            Self::Standard => (0.60, 0.80),
            Self::Dense => (0.80, 0.95),
            Self::Adaptive => {
                let genre_text = ctx
                    .map(|c| format!("{} {} {}", c.edit_genre, c.genre, c.tone).to_lowercase())
                    .unwrap_or_default();
                if ["suspense", "action", "悬疑", "惊悚", "恐怖", "动作", "规则", "爽剧", "犯罪"]
                    .iter()
                    .any(|k| genre_text.contains(k))
                {
                    (0.65, 0.85)
                } else if ["comedy", "喜剧", "搞笑", "轻喜"]
                    .iter()
                    .any(|k| genre_text.contains(k))
                {
                    (0.55, 0.78)
                } else {
                    (0.50, 0.75)
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SoundRole {
    DramaticBgm,
    DiegeticMusic,
    AmbientSfx,
    Silence,
}

impl SoundRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::DramaticBgm => "dramatic_bgm",
            Self::DiegeticMusic => "diegetic_music",
            Self::AmbientSfx => "ambient_sfx",
            Self::Silence => "silence",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SilenceVerdict {
    ExplicitScriptSilence,
    LocalizedPause,
    OptionalBreath,
    UnjustifiedMixExcuse,
}

pub struct InferredEmotion {
    pub profile: &'static ScoringProfileSpec,
    pub dramatic_function: &'static str,
    pub intensity_ref: u8,
    pub feeling: String,
    pub evidence: String,
}

#[derive(Clone)]
pub struct PlannedEpisodeScene {
    pub start_ms: u64,
    pub end_ms: u64,
    pub music_start_ms: u64,
    pub music_end_ms: u64,
    pub title: String,
    pub feeling: String,
    pub profile: &'static ScoringProfileSpec,
    pub dramatic_function: &'static str,
    pub intensity_ref: u8,
    pub sound_role: SoundRole,
    pub silence_kind: &'static str,
    pub silence_reason: String,
    pub evidence: String,
    pub original_was_silence: bool,
    pub rectified: bool,
    pub local_silence_tail_ms: u64,
    pub local_silence_head_ms: u64,
}

fn signals(id: &str) -> &'static [&'static str] {
    match id {
        "lament" => &[
            "对不起", "求你", "求求", "舍不得", "再见", "难过", "痛苦", "失去", "委屈", "连守住",
            "懒得", "可怜", "后悔", "无奈", "低声", "绝望", "崩溃", "离别", "哭", "悲伤", "心疼",
            "伤心", "虐恋", "钢琴", "sad", "farewell", "emotional", "piano",
        ],
        "quiet" => &[
            "想念", "想你", "口粮", "父亲", "母亲", "爹娘", "儿时", "想家", "回家", "我爱", "拥抱",
            "别怕", "小时候", "往事", "喜欢你", "思念", "温暖", "温情", "治愈", "甜宠", "恋爱",
            "从前", "曾经", "warm", "romantic", "romance",
        ],
        "standoff" => &[
            "住手", "可恶", "逼我", "放开", "别动", "敢", "滚", "威胁", "闭嘴", "混蛋", "你欺",
            "可笑", "太甚", "废物", "废柴", "也配", "怒", "讨债", "没用", "嘲讽", "愤恨", "压迫",
            "警告", "禁止", "规则", "僵持", "对峙", "暗黑", "阴谋", "低鸣", "恐怖", "angry",
            "drone", "oppressive", "dark",
        ],
        "suspense" => &[
            "为什么", "怎么会", "怎么可能", "是谁", "到底", "难道", "诡异", "究竟", "不对劲",
            "怀疑", "不安", "？", "疑惑", "悬疑", "惊悚", "神秘", "白雾", "迷雾", "雨夜", "转冷",
            "回忆", "光幕", "怪影", "黑泥", "后视镜", "调查", "脉冲", "mystery", "suspense",
            "pulse", "thriller", "eerie", "horror",
        ],
        "vigilance" => &[
            "害怕", "小心", "冷静", "有人", "暴露", "不能让", "灭口", "忍住", "恐惧", "紧张",
            "忍。", "恐慌", "慌张", "警惕", "戒备", "招手", "来客", "车尾", "脚步声", "结尾悬念",
            "暗藏", "fear", "vigilance", "tension",
        ],
        "resolve" => &[
            "一定要", "一定会", "坚持", "必须", "继续忍", "我发誓", "路就在", "必定", "绝不",
            "不会再", "我要", "我能", "终于", "不认命", "记住", "决不", "发誓", "我来", "振作",
            "坚决", "不放弃", "hope", "resolve",
        ],
        "chase" => &[
            "快跑", "别跑", "追上", "冲啊", "杀啊", "快走", "拦住", "跑不了", "激动", "急促",
            "提速", "摆脱", "袭车", "袭击", "追逐", "追击", "动作", "高燃", "热血", "冲阵",
            "卡点", "飙车", "action", "chase", "pursuit",
        ],
        "ambush" => &[
            "救命", "快躲", "快闪", "来袭", "突变", "来不及", "爆炸", "惊慌", "突发", "危急关头",
            "亮刀", "持刀", "抢车", "求救", "尖叫", "撞击", "吞没", "突袭", "危机", "险境",
            "danger", "ambush", "crisis",
        ],
        "reversal" => &[
            "居然", "竟然", "没想到", "突破", "瓶颈", "意外", "原来是", "真相", "居然是",
            "反击", "报仇", "复仇", "血债", "逆转", "震惊", "惊讶", "反杀", "反转", "打脸",
            "爽剧", "高能", "破解", "破局", "另辟蹊径", "收刀", "拔下钥匙", "reveal", "reversal",
        ],
        "epic" => &[
            "发现", "奇迹", "珍贵", "宝藏", "奇遇", "惊喜", "传说", "觉醒", "降临", "天地",
            "壮阔", "震撼", "惊叹", "史诗", "异界", "宏大", "epic",
        ],
        "lively" => &[
            "开心", "太好了", "高兴", "哈哈", "快乐", "好笑", "笑声", "喜悦", "兴奋", "俏皮",
            "诙谐", "张扬", "搞笑", "喜剧", "反差", "舞曲", "起舞", "机智", "嘴硬", "笑请",
            "happy", "comedy", "lively", "dance",
        ],
        _ => &["平静", "闲聊", "轻松", "日常", "daily"],
    }
}

fn relevance(text: &str, p: &ScoringProfileSpec) -> u32 {
    p.keywords
        .iter()
        .chain(signals(p.id))
        .filter(|v| text.contains(**v))
        .map(|v| if v.chars().count() == 1 { 1 } else { 3 })
        .sum()
}

pub fn looks_like_diegetic_track_name(name: &str) -> bool {
    let low = name.to_ascii_lowercase();
    const DIEGETIC_TRACK_HINTS: &[&str] = &[
        "drive", "舞曲", "社会摇", "车载", "片头冲阵", "电台", "收音机", "酒吧", "dj", "disco",
        "bgm_diegetic", "diegetic", "喇叭",
    ];
    DIEGETIC_TRACK_HINTS.iter().any(|k| low.contains(k))
}

pub fn is_diegetic_scene(scene: &ScriptScene, dir: Option<&SceneDirection>) -> bool {
    if let Some(d) = dir {
        if d.sound_role.as_deref() == Some("diegetic_music") {
            return true;
        }
        if d.sound_role.as_deref() == Some("dramatic_bgm") {
            return false;
        }
    }
    let text = format!(
        "{} {} {} {} {}",
        scene.title,
        scene.mood,
        dir.map(|d| d.beat.as_str()).unwrap_or(""),
        dir.map(|d| d.edit_hint.as_str()).unwrap_or(""),
        dir.map(|d| d.music_reason.as_str()).unwrap_or(""),
    )
    .to_lowercase();
    const DIEGETIC_SCENE_HINTS: &[&str] = &[
        "车载音响", "车载舞曲", "开音响", "音响开启", "车顶响起舞曲", "响起舞曲", "社会摇",
        "随拍起舞", "随音乐起舞", "跟着鼓点", "收音机", "酒吧音乐", "放歌", "播放音乐",
        "现场乐队", "角色播放", "diegetic", "dj",
    ];
    DIEGETIC_SCENE_HINTS.iter().any(|k| text.contains(k))
}

pub fn assess_silence_justification(
    scene: &ScriptScene,
    dir: Option<&SceneDirection>,
) -> SilenceVerdict {
    let Some(d) = dir else {
        return SilenceVerdict::OptionalBreath;
    };
    if d.silence_kind.as_deref() == Some("full_silence") {
        return SilenceVerdict::ExplicitScriptSilence;
    }
    if let Some(ref win) = d.silence_window {
        if matches!(win.mode.as_str(), "head" | "tail" | "range") {
            return SilenceVerdict::LocalizedPause;
        }
    }
    let combined = format!(
        "{} {} {} {} {} {}",
        scene.title,
        scene.mood,
        d.beat,
        d.edit_hint,
        d.music_reason,
        d.silence_reason.as_deref().unwrap_or(""),
    );
    const EXPLICIT_FORBID: &[&str] = &[
        "剧本明确要求无配乐",
        "明确要求无配乐",
        "强制无配乐",
        "纯静音",
        "禁止配乐",
        "完全静音",
    ];
    if EXPLICIT_FORBID.iter().any(|k| combined.contains(k)) {
        return SilenceVerdict::ExplicitScriptSilence;
    }

    // 仅以混音/音效/对白冲突作为理由（如雨声、引擎、脚步、金属摩擦、刀/钥匙声、避免遮住对白/旁白/字幕）
    // 属于混音与人声闪避职责，不是把整场设为 silence 的正当理由。
    const MIX_EXCUSES: &[&str] = &[
        "保留雨声",
        "避免音乐遮住",
        "遮住说话",
        "遮住对白",
        "内心旁白",
        "多余字幕",
        "计时表",
        "金属摩擦",
        "推动切点",
        "突出钥匙",
        "门锁响声",
        "刀掉落",
        "撞击声",
        "嘴硬台词",
        "台词连续",
        "保留原声",
    ];
    const PAUSE_CUES: &[&str] = &[
        "音乐退下",
        "保留停顿",
        "反转前停顿",
        "惊吓前",
        "制造真空",
        "只留脚步声",
        "呼吸",
        "突然停掉",
    ];

    let has_mix_excuse = MIX_EXCUSES.iter().any(|k| combined.contains(k));
    let has_pause_cue = PAUSE_CUES.iter().any(|k| combined.contains(k));
    if d.silence_kind.as_deref() == Some("no_bgm") && !has_mix_excuse {
        let has_reason = d
            .silence_reason
            .as_deref()
            .is_some_and(|r| !r.trim().is_empty() && r.trim() != "无需留白");
        if has_reason {
            return SilenceVerdict::ExplicitScriptSilence;
        }
    }
    let has_high_drama = d.conflict_level.unwrap_or(0) >= 45
        || d.suspense_level.unwrap_or(0) >= 50
        || d.action_level.unwrap_or(0) >= 45
        || [
            "紧张", "反转", "压迫", "惊悚", "恐怖", "危机", "追", "袭", "亮刀", "抢", "诡异",
            "不安", "警惕", "悬疑", "转冷", "杀", "怒", "险",
        ]
        .iter()
        .any(|k| scene.mood.contains(k) || d.beat.contains(k) || scene.title.contains(k));

    if has_pause_cue {
        // 明确要求“音乐退下 + 保留停顿”的短停顿或系统宣读转场可作呼吸留白；
        // 带有悬疑/不安/脚步/呼吸的结尾或长段则优先用“局部留白窗口”（保留前段铺垫 + 尾段骤停留呼吸）。
        if combined.contains("音乐退下") && d.preserve_pause {
            return SilenceVerdict::OptionalBreath;
        }
        return SilenceVerdict::LocalizedPause;
    }

    if d.preserve_pause
        && !has_high_drama
        && (scene.title.contains("留白") || scene.mood.contains("留白") || scene.mood.contains("静默"))
    {
        return SilenceVerdict::OptionalBreath;
    }

    if has_mix_excuse || has_high_drama {
        return SilenceVerdict::UnjustifiedMixExcuse;
    }

    if d.preserve_pause && d.pace == "calm" {
        SilenceVerdict::OptionalBreath
    } else {
        SilenceVerdict::UnjustifiedMixExcuse
    }
}

pub fn dramatic_function_for(profile_id: &str, text: &str, is_ending: bool) -> &'static str {
    if is_ending
        && ["不安", "悬疑", "诡异", "后视镜", "缓缓", "走向", "阴影", "尾声", "未完", "冷笑", "眼神"]
            .iter()
            .any(|k| text.contains(k))
    {
        return "结尾悬念";
    }
    // 明确欢快/舞曲/搞笑/反差基调时，不被台词中顺带提及的“诡异/怪物”抢占为惊悚
    if profile_id == "lively"
        && ["欢快", "搞笑", "诙谐", "反差", "舞曲", "起舞", "俏皮", "喜剧", "潮"]
            .iter()
            .any(|k| text.contains(k))
    {
        if ["危局", "诡异", "冲阵", "怪影", "黑泥", "丧尸"]
            .iter()
            .any(|k| text.contains(k))
        {
            return "反差喜剧";
        }
        return "搞笑";
    }
    if ["恐怖", "黑泥", "空壳", "怪影", "厉鬼", "阴森", "毛骨悚然"]
        .iter()
        .any(|k| text.contains(k))
    {
        return "恐怖";
    }
    if ["惊悚", "诡异", "招手", "脚步声", "呼吸", "毛骨"]
        .iter()
        .any(|k| text.contains(k))
    {
        return "惊悚";
    }
    if ["亮刀", "持刀", "求救", "抢车", "危机", "吞没", "险境", "绝境"]
        .iter()
        .any(|k| text.contains(k))
    {
        return "危机";
    }
    if ["压迫", "禁止", "警告", "规则", "倒计时", "对峙"]
        .iter()
        .any(|k| text.contains(k))
    {
        return "压迫";
    }
    if ["白雾", "迷雾", "异界", "神秘", "光幕", "消失"]
        .iter()
        .any(|k| text.contains(k))
    {
        return "神秘";
    }
    match profile_id {
        "suspense" => "悬疑",
        "vigilance" => if is_ending { "结尾悬念" } else { "惊悚" },
        "ambush" => "危机",
        "chase" => if text.contains("热血") { "热血" } else { "追逐" },
        "standoff" => "压迫",
        "reversal" => "反转",
        "lively" => "搞笑",
        "lament" => "悲伤",
        "quiet" => "温情",
        "epic" => "史诗",
        "resolve" => "热血",
        _ => "日常",
    }
}

pub fn infer_scene_emotion_profile(
    p: &ProjectFile,
    scene: &ScriptScene,
    start_ms: u64,
    end_ms: u64,
) -> InferredEmotion {
    let profiles = scoring_profiles();
    let dir = scene.direction.as_ref();
    let total = p.total_duration_ms().max(1);
    let is_ending = end_ms >= total.saturating_sub(2_000) && start_ms >= total * 70 / 100;

    // 汇总场次标题、情绪、节拍、意图、剪辑提示、转折、台词与标记
    let mut text = format!(
        "{} {} {} {} {} {} {} {}",
        scene.title,
        scene.mood,
        dir.map(|d| d.beat.as_str()).unwrap_or(""),
        dir.map(|d| d.intent.as_str()).unwrap_or(""),
        dir.map(|d| d.edit_hint.as_str()).unwrap_or(""),
        dir.map(|d| d.music_reason.as_str()).unwrap_or(""),
        dir.and_then(|d| d.story_function.as_deref()).unwrap_or(""),
        dir.and_then(|d| d.emotion_turn.as_deref()).unwrap_or(""),
    );
    let mut emphasis = 0u32;
    for cue in p
        .subtitles
        .iter()
        .filter(|s| s.start_ms < end_ms && s.end_ms > start_ms)
    {
        text.push(' ');
        text.push_str(&cue.text);
        if cue.text.contains(['！', '!']) {
            emphasis += 1;
        }
    }
    for m in p.markers.iter().filter(|m| m.at_ms >= start_ms && m.at_ms < end_ms) {
        text.push(' ');
        text.push_str(&m.label);
    }
    let low = text.to_lowercase();

    // 若剧本原本就给出了非 silence 的有效 profile，优先尊重它并补充 dramatic_function。
    if let Some(d) = dir {
        if d.music_profile != "silence" {
            if let Some(sp) = profiles.iter().find(|v| v.id == d.music_profile) {
                let df = dramatic_function_for(sp.id, &text, is_ending);
                return InferredEmotion {
                    profile: sp,
                    dramatic_function: df,
                    intensity_ref: d.intensity.clamp(15, 100),
                    feeling: scene.mood.clone(),
                    evidence: format!("剧本 · {} · {}", scene.title, d.music_reason),
                };
            }
        }
    }

    // 针对被错误标为 silence（或缺失 direction）的场次，按剧情语义、张力与节奏推断真实情绪画像。
    let mut weights = vec![0u32; profiles.len()];
    for (i, sp) in profiles.iter().enumerate() {
        weights[i] += relevance(&low, sp) * 2;
        weights[i] += relevance(&scene.mood.to_lowercase(), sp) * 5;
        weights[i] += relevance(&scene.title.to_lowercase(), sp) * 3;
    }
    let mut boost = |pid: &str, w: u32| {
        if let Some(idx) = profiles.iter().position(|sp| sp.id == pid) {
            weights[idx] += w;
        }
    };

    // 语义组合加权（通用剧情模式，非针对单一剧本）
    if ["袭车", "袭击", "摆脱", "追击", "追逐", "狂奔", "逃命", "飙车"]
        .iter()
        .any(|k| text.contains(k))
    {
        boost("chase", 18);
    }
    if ["亮刀", "持刀", "抢车", "偷袭", "突袭", "致命", "暗算"]
        .iter()
        .any(|k| text.contains(k))
    {
        boost("reversal", 16);
        boost("ambush", 14);
    }
    if ["反转", "反杀", "拔下钥匙", "关门", "破局", "破解", "另辟蹊径", "收刀"]
        .iter()
        .any(|k| text.contains(k))
    {
        if ["笑请", "嘴硬", "诙谐", "机智", "搞笑", "逗趣", "反差"]
            .iter()
            .any(|k| text.contains(k))
        {
            boost("lively", 10);
            boost("vigilance", 12);
        } else {
            boost("reversal", 18);
        }
    }
    if ["禁止", "警告", "压迫", "对峙", "僵持", "威胁", "规则"]
        .iter()
        .any(|k| text.contains(k))
    {
        boost("standoff", 14);
        boost("suspense", 8);
    }
    if ["转冷", "雨夜", "白雾", "迷雾", "光幕", "回忆", "不安", "悬疑", "诡异", "招手"]
        .iter()
        .any(|k| text.contains(k))
    {
        boost("suspense", 14);
    }
    if is_ending && ["不安", "悬疑", "诡异", "后视镜", "缓缓", "走向", "阴影"]
        .iter()
        .any(|k| text.contains(k))
    {
        boost("vigilance", 20);
    }

    // 结合显式冲突/悬念/动作数值加权
    if let Some(d) = dir {
        if d.action_level.unwrap_or(0) >= 70 {
            boost("chase", 10);
            boost("ambush", 8);
        }
        if d.conflict_level.unwrap_or(0) >= 75 {
            boost("reversal", 8);
            boost("standoff", 8);
        }
        if d.suspense_level.unwrap_or(0) >= 65 {
            boost("suspense", 10);
            boost("vigilance", 8);
        }
    }

    let best_idx = weights
        .iter()
        .enumerate()
        .filter(|(_, &w)| w > 0)
        .max_by_key(|(_, &w)| w)
        .map(|(i, _)| i)
        .unwrap_or_else(|| {
            // 仍无命中时，按题材与叙事位置平滑回退
            let genre = p
                .script_context
                .as_ref()
                .map(|c| c.edit_genre.as_str())
                .unwrap_or("drama");
            let fallback_id = match genre {
                "suspense" => if is_ending { "vigilance" } else { "suspense" },
                "action" => "chase",
                "comedy" => "lively",
                "romance" => "quiet",
                _ => "suspense",
            };
            profiles
                .iter()
                .position(|sp| sp.id == fallback_id)
                .unwrap_or(profiles.len() - 1)
        });
    let profile = &profiles[best_idx];
    let dramatic_function = dramatic_function_for(profile.id, &text, is_ending);

    // 推算情绪强度参考值（不等同于音量！）
    let base_intensity: u8 = match profile.id {
        "ambush" => 88,
        "chase" => 85,
        "reversal" => 82,
        "standoff" => 60,
        "vigilance" => if is_ending { 76 } else { 58 },
        "suspense" => if text.contains("雨夜") || text.contains("回忆") || text.contains("转冷") {
            32
        } else if text.contains("光幕") || text.contains("规则") {
            40
        } else {
            55
        },
        "epic" => 78,
        "lively" => 65,
        "resolve" => 64,
        "lament" => 35,
        "quiet" => 32,
        _ => 42,
    };
    let max_metric = dir
        .map(|d| {
            d.conflict_level
                .unwrap_or(0)
                .max(d.suspense_level.unwrap_or(0))
                .max(d.action_level.unwrap_or(0))
        })
        .unwrap_or(0);
    let pace_adj: i32 = match dir.map(|d| d.pace.as_str()) {
        Some("fast") => 6,
        Some("calm") => -8,
        _ => 0,
    };
    let intensity_ref = if max_metric > 0 {
        ((base_intensity as i32 + max_metric as i32) / 2 + pace_adj).clamp(20, 96) as u8
    } else {
        (base_intensity as i32 + pace_adj + (emphasis.min(2) as i32) * 3).clamp(20, 96) as u8
    };

    InferredEmotion {
        profile,
        dramatic_function,
        intensity_ref,
        feeling: scene.mood.clone(),
        evidence: format!(
            "情绪曲线纠偏 · {} · {}（{}，参考强度 {}）",
            scene.title, dramatic_function, profile.name, intensity_ref
        ),
    }
}

pub struct Mood {
    pub profile: &'static ScoringProfileSpec,
    pub intensity: f64,
    pub evidence: String,
    pub feeling: String,
}

const SILENCE: ScoringProfileSpec = ScoringProfileSpec {
    id: "silence",
    name: "留白 · 仅原声",
    tempo: "",
    default_tension: "",
    texture: "",
    players: "",
    colour: "",
    keywords: &[],
};

pub fn infer(p: &ProjectFile, start: u64, end: u64) -> Mood {
    let profiles = scoring_profiles();
    // 单段查询保持与现有单测兼容：剧本已明确类别时直接返回；整集规划由 plan_episode_scenes 做全局反过度静音纠偏。
    if let Some(scene) = super::script_context::current(p).and_then(|s| s.scene_at(p, start)) {
        if let Some(direction) = &scene.direction {
            let profile = profiles
                .iter()
                .find(|v| v.id == direction.music_profile)
                .unwrap_or(&SILENCE);
            return Mood {
                profile,
                intensity: f64::from(direction.intensity) / 100.,
                feeling: scene.mood.clone(),
                evidence: format!("剧本 · {} · {}", scene.title, direction.music_reason),
            };
        }
    }
    // 无剧本时沿用素材模式；这里不读取任何剧本文本。
    let mut weights = vec![0u32; profiles.len()];
    let mut evidence = vec![];
    let mut emphasis = 0;
    let mut line_count = 0;
    let mut add = |raw: &str, weight: u32| {
        let text = raw.to_lowercase();
        for (i, profile) in profiles.iter().enumerate() {
            weights[i] += relevance(&text, profile) * weight;
        }
    };
    for cue in p
        .subtitles
        .iter()
        .filter(|s| s.start_ms < end && s.end_ms > start)
    {
        line_count += 1;
        let punct = cue.text.contains(['！', '!']);
        if punct {
            emphasis += 1;
        }
        add(
            &cue.text,
            if punct {
                4
            } else if cue.role == "narration" {
                1
            } else {
                2
            },
        );
        if cue.text.contains("？！") || cue.text.contains("！？") {
            add("震惊", 4);
        }
    }
    if line_count > 0 {
        evidence.push(format!("{line_count} 句台词"));
    }
    let mut overlay = false;
    for ov in p
        .overlays
        .iter()
        .filter(|o| o.start_ms < end && o.end_ms > start)
    {
        add(&ov.text, 5);
        if let Some(design) = &ov.design {
            for v in design.fields.values() {
                add(v, 2);
            }
        }
        overlay = true;
    }
    if overlay {
        evidence.push("剧情包装".to_string());
    }
    let mut marker = false;
    for m in p
        .markers
        .iter()
        .filter(|m| m.at_ms >= start && m.at_ms < end)
    {
        add(&m.label, 7);
        marker = true;
    }
    if marker {
        evidence.push("标记".to_string());
    }
    let shots = p.last_analysis.as_ref().map_or(0, |a| {
        a.shots
            .iter()
            .filter(|s| s.start_ms >= start && s.start_ms < end)
            .count()
    });
    let rapid = shots > 1 && (end - start) / (shots as u64) < 2200;
    if rapid {
        add("追逐", 1);
        evidence.push("快切".to_string());
    }
    if emphasis >= 2 && line_count >= 3 {
        add("激动", 1);
    }
    if weights.iter().all(|v| *v == 0) && line_count == 0 && !marker && !overlay {
        for (i, profile) in profiles.iter().enumerate() {
            weights[i] = relevance(&p.name, profile);
        }
        if weights.iter().any(|v| *v > 0) {
            evidence.push("片名".to_string());
        }
    }
    let total_dur = p.total_duration_ms().max(1);
    let fallback_idx = if weights.iter().all(|v| *v == 0) && line_count == 0 && !marker && !overlay {
        let ratio = start as f64 / total_dur as f64;
        let preferred = if rapid {
            "chase"
        } else if ratio < 0.16 {
            "vigilance"
        } else if ratio < 0.36 {
            "suspense"
        } else if ratio < 0.62 {
            "standoff"
        } else if ratio < 0.80 {
            "reversal"
        } else {
            "resolve"
        };
        evidence.push("叙事位置推进".to_string());
        profiles
            .iter()
            .position(|sp| sp.id == preferred)
            .unwrap_or(profiles.len() - 1)
    } else {
        profiles.len() - 1
    };
    let index = weights
        .iter()
        .enumerate()
        .filter(|(_, v)| **v > 0)
        .max_by_key(|(_, v)| **v)
        .map(|(idx, _)| idx)
        .unwrap_or(fallback_idx);
    let profile = &profiles[index];
    let energy: f64 = match profile.id {
        "lament" | "quiet" => 0.19,
        "suspense" | "vigilance" => 0.36,
        "resolve" | "lively" => 0.62,
        "epic" | "reversal" => 0.81,
        "ambush" | "chase" => 0.94,
        "standoff" => 0.68,
        _ => 0.41,
    };
    if evidence.is_empty() {
        evidence.push("缺少情绪线索 · 中性铺底".to_string());
    }
    let feeling = match profile.id {
        "quiet" => "思念",
        "lament" => "失落",
        "standoff" => "愤怒",
        "ambush" => "惊慌",
        "chase" => "急切",
        "suspense" => "疑虑",
        "vigilance" => "警惕",
        "epic" => "震撼",
        "lively" => "欣喜",
        "reversal" => "惊愕",
        "resolve" => "坚定",
        _ => "平静",
    };
    Mood {
        profile,
        feeling: feeling.to_owned(),
        intensity: (energy + 0.045 * (emphasis.min(3) as f64)).min(1.),
        evidence: evidence.join(" · "),
    }
}

/// 整集全剧情绪曲线规划 + 反过度静音纠偏 + 五档配乐密度校准 + 局部留白窗口。
pub fn plan_episode_scenes(p: &ProjectFile, density: MusicDensity) -> Vec<PlannedEpisodeScene> {
    let total = p.total_duration_ms();
    if total == 0 {
        return Vec::new();
    }
    let ctx = super::script_context::current(p);
    let (min_cov, max_cov) = density.coverage_band(ctx);

    let mut items: Vec<(PlannedEpisodeScene, SilenceVerdict, bool)> = Vec::new();
    if let Some(script) = ctx {
        let anchors = script.anchors(p);
        let raw_silence_count = anchors
            .iter()
            .filter(|(_, sc)| sc.direction.as_ref().is_some_and(|d| d.music_profile == "silence"))
            .count();
        let over_silenced_script = anchors.len() >= 4 && raw_silence_count * 10 >= anchors.len() * 4;

        for (i, &(start_ms, sc)) in anchors.iter().enumerate() {
            let end_ms = anchors.get(i + 1).map_or(total, |v| v.0).min(total);
            if end_ms <= start_ms {
                continue;
            }
            let dir = sc.direction.as_ref();
            let orig_silence = dir.is_some_and(|d| d.music_profile == "silence");
            let diegetic = is_diegetic_scene(sc, dir);
            let verdict = if orig_silence {
                assess_silence_justification(sc, dir)
            } else {
                SilenceVerdict::UnjustifiedMixExcuse
            };
            let inferred = infer_scene_emotion_profile(p, sc, start_ms, end_ms);
            let span = end_ms - start_ms;

            if density == MusicDensity::DiegeticOnly {
                if diegetic && !orig_silence {
                    items.push((
                        PlannedEpisodeScene {
                            start_ms,
                            end_ms,
                            music_start_ms: start_ms,
                            music_end_ms: end_ms,
                            title: sc.title.clone(),
                            feeling: inferred.feeling,
                            profile: inferred.profile,
                            dramatic_function: inferred.dramatic_function,
                            intensity_ref: inferred.intensity_ref,
                            sound_role: SoundRole::DiegeticMusic,
                            silence_kind: "keep_diegetic",
                            silence_reason: String::new(),
                            evidence: inferred.evidence,
                            original_was_silence: false,
                            rectified: false,
                            local_silence_tail_ms: 0,
                            local_silence_head_ms: 0,
                        },
                        SilenceVerdict::ExplicitScriptSilence,
                        true,
                    ));
                } else {
                    items.push((
                        PlannedEpisodeScene {
                            start_ms,
                            end_ms,
                            music_start_ms: start_ms,
                            music_end_ms: start_ms,
                            title: sc.title.clone(),
                            feeling: sc.mood.clone(),
                            profile: &SILENCE,
                            dramatic_function: "留白",
                            intensity_ref: 0,
                            sound_role: SoundRole::Silence,
                            silence_kind: "no_bgm",
                            silence_reason: "仅剧情内音乐模式：保留原声与环境声".into(),
                            evidence: format!("仅剧情内音乐 · {} · 无画内源乐", sc.title),
                            original_was_silence: orig_silence,
                            rectified: false,
                            local_silence_tail_ms: 0,
                            local_silence_head_ms: 0,
                        },
                        SilenceVerdict::ExplicitScriptSilence,
                        false,
                    ));
                }
                continue;
            }

            if !orig_silence {
                let role = if diegetic {
                    SoundRole::DiegeticMusic
                } else {
                    SoundRole::DramaticBgm
                };
                // 支持显式局部留白窗口（如 30s 惊悚场最后 2s 骤停）
                let (mut head_sil, mut tail_sil) = (0u64, 0u64);
                if let Some(win) = dir.and_then(|d| d.silence_window.as_ref()) {
                    let dur = win.duration_ms.unwrap_or(2_000).min(span / 3);
                    match win.mode.as_str() {
                        "head" => head_sil = dur,
                        "tail" => tail_sil = dur,
                        _ => {}
                    }
                }
                let ms = start_ms.saturating_add(head_sil);
                let me = end_ms.saturating_sub(tail_sil).max(ms);
                items.push((
                    PlannedEpisodeScene {
                        start_ms,
                        end_ms,
                        music_start_ms: ms,
                        music_end_ms: me,
                        title: sc.title.clone(),
                        feeling: inferred.feeling,
                        profile: inferred.profile,
                        dramatic_function: inferred.dramatic_function,
                        intensity_ref: inferred.intensity_ref,
                        sound_role: role,
                        silence_kind: if diegetic { "keep_diegetic" } else { "duck_bgm" },
                        silence_reason: String::new(),
                        evidence: inferred.evidence,
                        original_was_silence: false,
                        rectified: false,
                        local_silence_tail_ms: tail_sil,
                        local_silence_head_ms: head_sil,
                    },
                    SilenceVerdict::UnjustifiedMixExcuse,
                    diegetic,
                ));
            } else {
                // 原本标为 silence：按留白正当性分级决策！
                match verdict {
                    SilenceVerdict::ExplicitScriptSilence => {
                        items.push((
                            PlannedEpisodeScene {
                                start_ms,
                                end_ms,
                                music_start_ms: start_ms,
                                music_end_ms: start_ms,
                                title: sc.title.clone(),
                                feeling: sc.mood.clone(),
                                profile: &SILENCE,
                                dramatic_function: "留白",
                                intensity_ref: 0,
                                sound_role: SoundRole::Silence,
                                silence_kind: "full_silence",
                                silence_reason: dir
                                    .and_then(|d| d.silence_reason.clone())
                                    .unwrap_or_else(|| dir.map(|d| d.music_reason.clone()).unwrap_or_default()),
                                evidence: format!(
                                    "剧本明确无配乐 · {} · {}",
                                    sc.title,
                                    dir.map(|d| d.music_reason.as_str()).unwrap_or("")
                                ),
                                original_was_silence: true,
                                rectified: false,
                                local_silence_tail_ms: 0,
                                local_silence_head_ms: 0,
                            },
                            verdict,
                            false,
                        ));
                    }
                    SilenceVerdict::OptionalBreath if !over_silenced_script || density != MusicDensity::Dense => {
                        items.push((
                            PlannedEpisodeScene {
                                start_ms,
                                end_ms,
                                music_start_ms: start_ms,
                                music_end_ms: start_ms,
                                title: sc.title.clone(),
                                feeling: sc.mood.clone(),
                                profile: &SILENCE,
                                dramatic_function: "留白",
                                intensity_ref: 0,
                                sound_role: SoundRole::Silence,
                                silence_kind: "keep_ambient",
                                silence_reason: dir
                                    .and_then(|d| d.silence_reason.clone())
                                    .unwrap_or_else(|| dir.map(|d| d.music_reason.clone()).unwrap_or_else(|| "情绪停顿留白".into())),
                                evidence: format!(
                                    "合理戏剧留白 · {} · {}",
                                    sc.title,
                                    dir.map(|d| d.music_reason.as_str()).unwrap_or("保留停顿")
                                ),
                                original_was_silence: true,
                                rectified: false,
                                local_silence_tail_ms: 0,
                                local_silence_head_ms: 0,
                            },
                            verdict,
                            false,
                        ));
                    }
                    SilenceVerdict::LocalizedPause if span >= 6_000 => {
                        // 局部留白：保留前段情绪铺垫/悬念张力，仅在局部尾段(2–3.5s)骤停留出脚步/呼吸/惊吓真空！
                        let tail_ms = dir
                            .and_then(|d| d.silence_window.as_ref())
                            .and_then(|w| w.duration_ms)
                            .unwrap_or_else(|| if span >= 16_000 { 3_500 } else { 2_200 })
                            .min(span / 3);
                        let music_end = end_ms.saturating_sub(tail_ms).max(start_ms + 3_000).min(end_ms);
                        items.push((
                            PlannedEpisodeScene {
                                start_ms,
                                end_ms,
                                music_start_ms: start_ms,
                                music_end_ms: music_end,
                                title: sc.title.clone(),
                                feeling: inferred.feeling,
                                profile: inferred.profile,
                                dramatic_function: inferred.dramatic_function,
                                intensity_ref: inferred.intensity_ref,
                                sound_role: SoundRole::DramaticBgm,
                                silence_kind: "keep_ambient",
                                silence_reason: format!("局部尾段 {:.1}s 留白收束呼吸感", (end_ms - music_end) as f64 / 1000.0),
                                evidence: format!("{}（局部尾段留白 {:.1}s）", inferred.evidence, (end_ms - music_end) as f64 / 1000.0),
                                original_was_silence: true,
                                rectified: true,
                                local_silence_tail_ms: end_ms.saturating_sub(music_end),
                                local_silence_head_ms: 0,
                            },
                            verdict,
                            false,
                        ));
                    }
                    _ => {
                        // 反过度静音纠偏：将仅因雨声/引擎/音效/对白恐惧而被整段静音的剧情场次恢复为情绪 BGM！
                        items.push((
                            PlannedEpisodeScene {
                                start_ms,
                                end_ms,
                                music_start_ms: start_ms,
                                music_end_ms: end_ms,
                                title: sc.title.clone(),
                                feeling: inferred.feeling,
                                profile: inferred.profile,
                                dramatic_function: inferred.dramatic_function,
                                intensity_ref: inferred.intensity_ref,
                                sound_role: SoundRole::DramaticBgm,
                                silence_kind: "duck_bgm",
                                silence_reason: String::new(),
                                evidence: inferred.evidence,
                                original_was_silence: true,
                                rectified: true,
                                local_silence_tail_ms: 0,
                                local_silence_head_ms: 0,
                            },
                            verdict,
                            false,
                        ));
                    }
                }
            }
        }
    } else {
        // 无 ScriptContext 时按镜头切点/标记分段并按情绪曲线铺排
        let boundaries = cuts(p);
        for (idx, pair) in boundaries.windows(2).enumerate() {
            let (s, e) = (pair[0], pair[1]);
            if e <= s {
                continue;
            }
            let m = infer(p, s, e);
            let is_end = e >= total.saturating_sub(2_000);
            let df = dramatic_function_for(m.profile.id, &m.evidence, is_end);
            items.push((
                PlannedEpisodeScene {
                    start_ms: s,
                    end_ms: e,
                    music_start_ms: s,
                    music_end_ms: e,
                    title: format!("第{}段", idx + 1),
                    feeling: m.feeling,
                    profile: m.profile,
                    dramatic_function: df,
                    intensity_ref: (m.intensity * 100.0).round().clamp(20.0, 95.0) as u8,
                    sound_role: if m.profile.id == "silence" {
                        SoundRole::Silence
                    } else {
                        SoundRole::DramaticBgm
                    },
                    silence_kind: "duck_bgm",
                    silence_reason: String::new(),
                    evidence: m.evidence,
                    original_was_silence: m.profile.id == "silence",
                    rectified: false,
                    local_silence_tail_ms: 0,
                    local_silence_head_ms: 0,
                },
                SilenceVerdict::OptionalBreath,
                false,
            ));
        }
    }

    if density != MusicDensity::DiegeticOnly && !items.is_empty() {
        let calc_cov = |list: &[(PlannedEpisodeScene, SilenceVerdict, bool)]| -> f64 {
            let cov_ms: u64 = list
                .iter()
                .filter(|(s, _, _)| s.profile.id != "silence" && s.music_end_ms > s.music_start_ms)
                .map(|(s, _, _)| s.music_end_ms - s.music_start_ms)
                .sum();
            cov_ms as f64 / total as f64
        };

        // 1) 若覆盖率低于当前密度档位下限：按戏剧张力从高到低激活非显式禁乐的留白段
        if calc_cov(&items) < min_cov {
            let mut silent_idxs: Vec<usize> = items
                .iter()
                .enumerate()
                .filter(|(_, (s, v, _))| {
                    s.profile.id == "silence" && *v != SilenceVerdict::ExplicitScriptSilence
                })
                .map(|(i, _)| i)
                .collect();
            // 优先恢复时长较长或更具剧情张力的段落
            silent_idxs.sort_by_key(|&i| std::cmp::Reverse(items[i].0.end_ms - items[i].0.start_ms));
            for idx in silent_idxs {
                if calc_cov(&items) >= min_cov {
                    break;
                }
                let s_ms = items[idx].0.start_ms;
                let e_ms = items[idx].0.end_ms;
                let fallback = ctx
                    .and_then(|c| c.scene_at(p, s_ms))
                    .map(|sc| infer_scene_emotion_profile(p, sc, s_ms, e_ms));
                if let Some(inf) = fallback {
                    let row = &mut items[idx].0;
                    row.profile = inf.profile;
                    row.dramatic_function = inf.dramatic_function;
                    row.intensity_ref = inf.intensity_ref;
                    row.music_start_ms = s_ms;
                    row.music_end_ms = e_ms;
                    row.sound_role = SoundRole::DramaticBgm;
                    row.silence_kind = "duck_bgm";
                    row.silence_reason.clear();
                    row.evidence = inf.evidence;
                    row.rectified = true;
                }
            }
        }

        // 2) 若覆盖率高于当前密度档位上限：
        // - restrained 模式：按用户明确克制偏好，从低张力场次开始腾出呼吸空间；
        // - standard / adaptive / dense 模式：仅对原本被标为 silence 后刚纠偏的候选场次择优留出 1-2 处合理呼吸，
        //   绝不擅自删除剧本原本明确指定了情绪配乐的非 silence 场次！
        if calc_cov(&items) > max_cov && items.len() >= 3 {
            let allow_trim_explicit = density == MusicDensity::Restrained;
            let mut candidates: Vec<(usize, u32)> = items
                .iter()
                .enumerate()
                .filter(|(_, (s, _, is_diegetic))| {
                    !*is_diegetic
                        && s.profile.id != "silence"
                        && s.music_end_ms > s.music_start_ms
                        && (allow_trim_explicit || s.original_was_silence)
                        // 保护核心强冲突/动作/反转/结尾悬念，不随意砍掉关键高能段
                        && s.intensity_ref < 78
                        && !matches!(s.profile.id, "ambush" | "chase" | "reversal")
                        && s.dramatic_function != "结尾悬念"
                })
                .map(|(i, (s, v, _))| {
                    // 分数越低越优先留作合理呼吸段（preserve_pause/低强度/过渡段优先）
                    let mut keep_priority = u32::from(s.intensity_ref) * 10;
                    if *v == SilenceVerdict::OptionalBreath {
                        keep_priority = keep_priority.saturating_sub(250);
                    }
                    if s.original_was_silence {
                        keep_priority = keep_priority.saturating_sub(150);
                    }
                    if s.title.contains("规则")
                        || s.title.contains("过渡")
                        || s.title.contains("来客")
                        || s.title.contains("禁止")
                        || s.title.contains("系统")
                    {
                        keep_priority = keep_priority.saturating_sub(120);
                    }
                    (i, keep_priority)
                })
                .collect();
            candidates.sort_by_key(|&(_, prio)| prio);
            for (idx, _) in candidates {
                let cur_cov = calc_cov(&items);
                if cur_cov <= max_cov {
                    break;
                }
                let seg_ratio =
                    (items[idx].0.music_end_ms - items[idx].0.music_start_ms) as f64 / total as f64;
                // 如果整段留白会跌破下限，改为段尾局部呼吸留白而不整段置空
                if cur_cov - seg_ratio < min_cov {
                    let excess_ms = ((cur_cov - max_cov) * total as f64).round() as u64;
                    let span = items[idx].0.music_end_ms - items[idx].0.music_start_ms;
                    if span >= 10_000 {
                        let trim = excess_ms.min(span / 3).max(2_000);
                        items[idx].0.music_end_ms = items[idx].0.music_end_ms.saturating_sub(trim);
                        items[idx].0.local_silence_tail_ms =
                            items[idx].0.end_ms.saturating_sub(items[idx].0.music_end_ms);
                        items[idx].0.silence_reason = format!(
                            "按「{}」密度留出局部尾段呼吸 {:.1}s",
                            density.label_cn(),
                            trim as f64 / 1000.0
                        );
                    }
                    continue;
                }
                let row = &mut items[idx].0;
                row.profile = &SILENCE;
                row.dramatic_function = "留白";
                row.intensity_ref = 0;
                row.music_end_ms = row.music_start_ms;
                row.sound_role = SoundRole::Silence;
                row.silence_kind = "keep_ambient";
                row.silence_reason = format!(
                    "按「{}」留出节奏呼吸与关键台词/系统信息空间",
                    density.label_cn()
                );
                row.evidence = format!("节奏留白 · {} · 保留原声与呼吸感", row.title);
                row.rectified = !row.original_was_silence;
            }
        }
    }

    items.into_iter().map(|(s, _, _)| s).collect()
}

/// 根据整集情绪曲线生成 `ScorePlan`（供 `script.apply` 与 `music.arrange` 共用，杜绝过度静音落盘）。
pub fn build_score_plan_from_episode(
    p: &ProjectFile,
    density: MusicDensity,
) -> Option<ScorePlan> {
    let planned = plan_episode_scenes(p, density);
    if planned.is_empty() {
        return None;
    }
    let ctx = super::script_context::current(p);
    let mut cues = Vec::new();
    let mut prev_end = 0u64;

    for (idx, sc) in planned.iter().enumerate() {
        let start_ms = sc.start_ms.max(prev_end);
        let end_ms = sc.end_ms.min(p.total_duration_ms());
        if end_ms <= start_ms {
            continue;
        }
        let is_silent = sc.profile.id == "silence" || sc.music_end_ms <= sc.music_start_ms;
        if is_silent {
            cues.push(ScoreCue {
                title: sc.title.chars().take(80).collect(),
                reason: if sc.silence_reason.is_empty() {
                    sc.evidence.chars().take(300).collect()
                } else {
                    sc.silence_reason.chars().take(300).collect()
                },
                music_prompt: String::new(),
                action: "silence".into(),
                start_ms,
                end_ms,
                locked: false,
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
                local_source: Some(sc.silence_kind.to_string()),
            });
            prev_end = end_ms;
            continue;
        }

        let m_start = sc.music_start_ms.max(start_ms).min(end_ms);
        let m_end = sc.music_end_ms.max(m_start).min(end_ms);
        if m_start > start_ms + 500 {
            cues.push(ScoreCue {
                title: format!("{} · 入前留白", sc.title).chars().take(80).collect(),
                reason: "局部前段呼吸留白".into(),
                music_prompt: String::new(),
                action: "silence".into(),
                start_ms,
                end_ms: m_start,
                locked: false,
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
                local_source: Some("keep_ambient".into()),
            });
        }
        if m_end > m_start {
            // 情绪强度是参考值，实际推子音量控制在清晰舒适的混音区间内（0.18..0.42）。
            let gain = (0.18 + (f64::from(sc.intensity_ref) / 100.0) * 0.24).clamp(0.18, 0.44);
            let prompt = if let Some(c) = ctx {
                format!("{} {} {} · {}", c.era, c.tone, sc.dramatic_function, sc.profile.name)
            } else {
                format!("{} · {}", sc.dramatic_function, sc.profile.name)
            };
            let title: String = if sc.title.trim().is_empty() {
                format!("第{}场", idx + 1)
            } else {
                sc.title.trim().chars().take(80).collect()
            };
            cues.push(ScoreCue {
                title,
                reason: sc.evidence.chars().take(300).collect(),
                music_prompt: prompt.chars().take(800).collect(),
                action: "add".into(),
                start_ms: m_start,
                end_ms: m_end,
                locked: false,
                bed_id: None,
                bed_in_ms: 0,
                music_id: None,
                music_in_ms: 0,
                auto_mix: true,
                gain,
                fade_in_ms: 400,
                return_ms: if sc.local_silence_tail_ms > 0 { 180 } else { 400 },
                local_bed_path: None,
                local_music_path: None,
                local_source: Some(sc.sound_role.as_str().to_string()),
            });
        }
        if end_ms > m_end + 500 {
            cues.push(ScoreCue {
                title: format!("{} · 尾段留白", sc.title).chars().take(80).collect(),
                reason: if sc.silence_reason.is_empty() {
                    "局部尾段呼吸留白".into()
                } else {
                    sc.silence_reason.chars().take(300).collect()
                },
                music_prompt: String::new(),
                action: "silence".into(),
                start_ms: m_end,
                end_ms,
                locked: false,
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
                local_source: Some("keep_ambient".into()),
            });
        }
        prev_end = end_ms;
    }

    if cues.is_empty() {
        return None;
    }
    let plan = ScorePlan {
        cues,
        source_key: super::model::compute_score_source_key(p),
        materialized: Some(false),
        created_track_ids: None,
    };
    super::model::validate_score_plan(&plan).ok()?;
    Some(plan)
}

// 优先用明确转折、画面边界或镜头切点；避免在一句对白正中换曲。
fn cuts(p: &ProjectFile) -> Vec<u64> {
    let total = p.total_duration_ms();
    if let Some(ctx) = super::script_context::current(p) {
        let mut points: Vec<u64> = ctx.anchors(p).into_iter().map(|(t, _)| t).collect();
        points.push(total);
        return points;
    }
    let mut anchors: Vec<u64> = p
        .markers
        .iter()
        .map(|m| m.at_ms)
        .chain(p.overlays.iter().map(|o| o.start_ms))
        .chain(
            p.primary_video_track()
                .into_iter()
                .flat_map(|t| t.clips.iter().map(|c| c.start_ms)),
        )
        .collect();
    anchors.sort_unstable();
    let mut out = vec![0];
    let mut at = 0;
    while total.saturating_sub(at) > 8500 {
        let mut next = anchors
            .iter()
            .copied()
            .find(|t| *t >= at + 6000 && *t <= at + 20000 && *t + 3500 < total)
            .unwrap_or_else(|| {
                if total - at < 20000 {
                    return total;
                }
                p.last_analysis
                    .iter()
                    .flat_map(|a| &a.shots)
                    .map(|s| s.start_ms)
                    .filter(|t| *t > at + 9500 && *t < at + 18000)
                    .min_by_key(|t| t.abs_diff(at + 14000))
                    .unwrap_or(at + 14000)
            });
        if next >= total {
            break;
        }
        if let Some(cue) = p
            .subtitles
            .iter()
            .find(|s| s.start_ms < next && s.end_ms > next)
        {
            let best = if next - cue.start_ms < cue.end_ms - next {
                cue.start_ms
            } else {
                cue.end_ms
            };
            if best > at + 4000 && best + 3000 < total && best.abs_diff(next) < 1800 {
                next = best;
            }
        }
        if next <= at {
            break;
        }
        out.push(next);
        at = next;
    }
    out.push(total);
    out
}

#[derive(Clone)]
struct Track {
    path: String,
    name: String,
    duration: u64,
    bpm: Option<f64>,
    peaks: Vec<f32>,
    energy: Vec<f64>,
    energy_mean: f64,
    energy_peak: f64,
    climax_ms: u64,
    loop_start_ms: u64,
    loop_end_ms: u64,
    mood_tags: Vec<String>,
    is_diegetic_candidate: bool,
}

fn infer_track_mood_tags(name: &str, bpm: Option<f64>, energy_mean: f64) -> Vec<String> {
    let low = name.to_lowercase();
    let mut tags = Vec::new();
    for sp in scoring_profiles() {
        if relevance(&low, sp) > 0 {
            tags.push(sp.id.to_string());
        }
    }
    if tags.is_empty() {
        if energy_mean >= 0.65 || bpm.is_some_and(|b| b >= 118.0) {
            tags.push("chase".into());
            tags.push("lively".into());
        } else if energy_mean <= 0.35 {
            tags.push("suspense".into());
            tags.push("lament".into());
        } else {
            tags.push("standoff".into());
            tags.push("suspense".into());
        }
    }
    tags
}

type LibraryCache = Mutex<HashMap<(String, u64, u64), Track>>;
fn inspect_track(tools: &FfmpegTools, path: &Path) -> Result<Track, EditorError> {
    static CACHE: OnceLock<LibraryCache> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    let meta = path
        .metadata()
        .map_err(|_| EditorError::not_found("配乐素材不存在，请重新选择"))?;
    let key = (
        path.to_string_lossy().into_owned(),
        meta.len(),
        meta.modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_millis() as u64),
    );
    if let Some(hit) = cache.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
        return Ok(hit.clone());
    }
    let (duration, peaks) = probe_audio_file(tools, path)?;
    if duration < 1000 {
        return Err(EditorError::invalid_input("匹配曲目不能短于一秒"));
    }
    let pcm = decode_clip_pcm_16k(tools, path, 0, duration.min(180000));
    if pcm.is_empty() {
        return Err(EditorError::io_error("无法解码候选配乐"));
    }
    let onsets = detect_pcm_onsets(&pcm, 16000);
    let tempos = fit_comb_tempo_candidates(&onsets, 56., 178., 1);
    let bpm = tempos
        .first()
        .filter(|c| c.confidence >= 0.15)
        .map(|c| c.bpm);
    let bins = compute_energy_bins_250ms(&pcm, 0, 1.);
    let energy: Vec<f64> = bins
        .into_iter()
        .map(|(_, v)| ((v + 45.) / 36.).clamp(0., 1.))
        .collect();
    let energy_mean = if energy.is_empty() {
        0.5
    } else {
        energy.iter().sum::<f64>() / energy.len() as f64
    };
    let energy_peak = energy.iter().copied().fold(0.0_f64, f64::max);
    // 2 秒滑窗定位高潮位置
    let win = 8usize.min(energy.len().max(1));
    let mut best_climax_idx = 0usize;
    let mut best_climax_val = -1.0_f64;
    if !energy.is_empty() {
        for i in 0..=energy.len().saturating_sub(win) {
            let avg = energy[i..i + win].iter().sum::<f64>() / win as f64;
            if avg > best_climax_val {
                best_climax_val = avg;
                best_climax_idx = i;
            }
        }
    }
    let climax_ms = (best_climax_idx as u64 * 250).min(duration);
    // 节拍对齐循环点（避开曲首/曲尾淡入淡出边缘）
    let beat_ms = bpm.map(|b| (60_000.0 / b).round() as u64).unwrap_or(500).max(250);
    let bar_ms = beat_ms * 4;
    let loop_start_ms = if duration > bar_ms * 3 {
        bar_ms.min(duration / 6)
    } else {
        0
    };
    let usable_bars = duration.saturating_sub(loop_start_ms + beat_ms) / bar_ms.max(1);
    let loop_end_ms = if usable_bars >= 2 {
        (loop_start_ms + usable_bars * bar_ms).min(duration)
    } else {
        duration.saturating_sub(250).max(loop_start_ms + 500).min(duration)
    };
    let name = path
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let mood_tags = infer_track_mood_tags(&name, bpm, energy_mean);
    let is_diegetic_candidate = looks_like_diegetic_track_name(&name);
    let t = Track {
        path: key.0.clone(),
        name,
        duration,
        bpm,
        peaks,
        energy,
        energy_mean,
        energy_peak,
        climax_ms,
        loop_start_ms,
        loop_end_ms,
        mood_tags,
        is_diegetic_candidate,
    };
    let mut entries = cache.lock().unwrap_or_else(|e| e.into_inner());
    if entries.len() >= 64 {
        entries.clear();
    }
    entries.insert(key, t.clone());
    Ok(t)
}

impl Track {
    fn best_section(&self, intensity: f64, len: u64, previous: Option<u64>) -> (u64, f64) {
        let bins = ((len / 250) as usize).max(1).min(self.energy.len());
        if bins == 0 {
            return (0, 0.5);
        }
        let mut prefix = vec![0.];
        for v in &self.energy {
            prefix.push(prefix.last().unwrap() + v);
        }
        let mut best = (0, f64::MAX);
        for i in (0..=self.energy.len() - bins).step_by(2) {
            let off = i as u64 * 250;
            if off + len > self.duration {
                break;
            }
            let mean = (prefix[i + bins] - prefix[i]) / bins as f64;
            let cost = (mean - (0.28 + intensity * 0.59)).abs()
                + if previous.is_some_and(|t| t.abs_diff(off) < 1800) {
                    0.08
                } else {
                    0.
                };
            if cost < best.1 {
                best = (off, cost);
            }
        }
        best
    }
}

#[cfg(test)]
fn choose(
    pool: &[Track],
    script: Option<&ScriptContext>,
    mood: &Mood,
    duration: u64,
    last: Option<(usize, u64)>,
) -> Option<(usize, u64)> {
    if mood.profile.id == "silence" {
        return None;
    }
    let mut best = None;
    let mut low = f64::MAX;
    let numbers: Vec<f64> = mood
        .profile
        .tempo
        .split('–')
        .filter_map(|n| n.parse().ok())
        .collect();
    let tempo = if numbers.len() == 2 {
        (numbers[0] + numbers[1]) / 2.
    } else {
        100.
    };
    for (i, t) in pool.iter().enumerate() {
        let matching = relevance(&t.name.to_lowercase(), mood.profile);
        let previous = last.filter(|(idx, _)| *idx == i).map(|(_, t)| t);
        let (off, cost) = t.best_section(mood.intensity, duration.min(t.duration), previous);
        let err = t.bpm.map_or(0.45, |b| (b - tempo).abs() / 90.);
        let penalty = if t.duration < duration { 0.35 } else { 0. };
        let score = cost + err + penalty + if previous.is_some() { 0.12 } else { 0. }
            - matching.min(4) as f64 * 0.45
            - script.map_or(0., |s| s.track_bonus(&t.name));
        if score < low {
            best = Some((i, off));
            low = score;
        }
    }
    best
}

fn choose_diverse(
    pool: &[Track],
    script: Option<&ScriptContext>,
    scene: &PlannedEpisodeScene,
    duration: u64,
    last: Option<(usize, u64, &'static str)>,
    used_moods_by_track: &HashMap<usize, HashSet<&'static str>>,
    track_scene_counts: &HashMap<usize, usize>,
) -> Option<(usize, u64, &'static str)> {
    if scene.profile.id == "silence" || pool.is_empty() {
        return None;
    }
    let has_non_diegetic_tracks = pool.iter().any(|t| !t.is_diegetic_candidate);
    let is_light_mood = matches!(scene.profile.id, "lively" | "daily" | "quiet")
        || (script.is_some_and(|s| s.edit_genre == "comedy")
            && !matches!(scene.profile.id, "ambush" | "chase" | "standoff" | "suspense"));
    let is_sad_or_dark = |t: &Track| -> bool {
        let ln = t.name.to_lowercase();
        t.mood_tags.iter().any(|tag| tag == "lament")
            || [
                "虐恋", "悲伤", "伤心", "催泪", "苦情", "sad", "lament", "tragic", "horror",
                "暗黑", "恐怖",
            ]
            .iter()
            .any(|kw| ln.contains(kw))
    };
    let has_non_sad_tracks = pool.iter().any(|t| !is_sad_or_dark(t));
    let numbers: Vec<f64> = scene
        .profile
        .tempo
        .split('–')
        .filter_map(|n| n.parse().ok())
        .collect();
    let tempo = if numbers.len() == 2 {
        (numbers[0] + numbers[1]) / 2.
    } else {
        100.
    };
    let intensity = f64::from(scene.intensity_ref) / 100.0;
    let is_diegetic_scene = scene.sound_role == SoundRole::DiegeticMusic;

    let mut best: Option<(usize, u64, &'static str)> = None;
    let mut low = f64::MAX;

    for (i, t) in pool.iter().enumerate() {
        let low_name = t.name.to_lowercase();
        let exact_match = relevance(&low_name, scene.profile);
        let func_match = if low_name.contains(scene.dramatic_function) { 3u32 } else { 0 };
        let previous_off = last.filter(|(idx, _, _)| *idx == i).map(|(_, off, _)| off);
        let (off, cost) = t.best_section(intensity, duration.min(t.duration), previous_off);
        // 倍频/半速等距节拍匹配：避免慢速低鸣/钢琴曲因能量包络测出倍速 BPM 被错误重罚
        let err = t.bpm.map_or(0.42, |b| {
            (b - tempo)
                .abs()
                .min((b * 0.5 - tempo).abs())
                .min((b * 2.0 - tempo).abs())
                / 90.0
        });
        let short_pen = if t.duration < duration { 0.25 } else { 0. };

        // 声音分层强隔离：剧情内舞曲优先给剧情内音乐段，严禁强套到悬疑/恐怖/危机/反转剧情 BGM！
        let role_adj = if is_diegetic_scene {
            if t.is_diegetic_candidate { -1.8 } else { 0.35 }
        } else if t.is_diegetic_candidate && has_non_diegetic_tracks {
            2.6
        } else {
            0.0
        };

        // 反单调多样性约束：不同情绪场次尽量选不同曲目，相邻场次避免连播同一首曲目，适度轮换候选情绪库。
        let cross_mood_penalty = match used_moods_by_track.get(&i) {
            Some(used) if !used.is_empty() && !used.contains(scene.profile.id) && pool.len() >= 2 => {
                0.95
            }
            _ => 0.0,
        };
        let adj_change_penalty = match last {
            Some((prev_i, _, _)) if prev_i == i && !is_diegetic_scene && pool.len() >= 2 => 0.85,
            Some((prev_i, _, _)) if prev_i == i => 0.14,
            _ => 0.0,
        };
        let reuse_fatigue = if !is_diegetic_scene && pool.len() >= 3 {
            (*track_scene_counts.get(&i).unwrap_or(&0) as f64) * 0.28
        } else {
            0.0
        };

        let match_bonus = (exact_match + func_match).min(6) as f64 * 0.48;
        let polarity_penalty = if is_light_mood && has_non_sad_tracks && is_sad_or_dark(t) {
            8.0
        } else {
            0.0
        };
        let score = cost
            + err
            + short_pen
            + role_adj
            + cross_mood_penalty
            + adj_change_penalty
            + reuse_fatigue
            + polarity_penalty
            - match_bonus
            - script.map_or(0., |s| s.track_bonus(&t.name));

        let quality = if (is_diegetic_scene && t.is_diegetic_candidate) || exact_match >= 3 || func_match > 0 {
            "exact"
        } else if exact_match > 0 || t.mood_tags.iter().any(|tag| tag == scene.profile.id) {
            "compatible"
        } else {
            "fallback"
        };

        if score < low {
            best = Some((i, off, quality));
            low = score;
        }
    }
    best
}

pub fn discover_local_music_paths(dirs: &[std::path::PathBuf]) -> Vec<String> {
    let mut found = Vec::new();
    let mut seen = HashSet::new();
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        let mut files: Vec<_> = entries
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| {
                p.is_file()
                    && p.extension()
                        .and_then(|x| x.to_str())
                        .is_some_and(|ext| matches!(ext.to_ascii_lowercase().as_str(), "mp3" | "wav" | "m4a" | "flac"))
            })
            .collect();
        files.sort();
        for f in files {
            let s = dunce::simplified(&f).display().to_string();
            if seen.insert(s.clone()) {
                found.push(s);
                if found.len() >= 24 {
                    return found;
                }
            }
        }
    }
    found
}

fn suggest_licensed_library_for_mood(profile_id: &str) -> &'static str {
    match profile_id {
        "reversal" => "内置授权库：反转蓄力张力（Reversal Tension）",
        "suspense" => "内置授权库：悬疑紧迫脉冲（Suspense Pulse）",
        "vigilance" | "standoff" => "内置授权库：暗黑悬疑低鸣（Mystery Drone）",
        "chase" | "ambush" | "epic" => "内置授权库：高燃动作追击（Action Chase）",
        "lament" | "resolve" => "内置授权库：虐恋情绪钢琴（Emotional Piano）",
        "quiet" | "daily" => "内置授权库：甜宠温暖旋律（Warm Romance）",
        "lively" => "内置授权库：轻快温暖旋律（Warm Romance / Comedy）",
        _ => "内置授权库：暗黑悬疑低鸣（Mystery Drone）",
    }
}

pub fn plan(
    p: &mut ProjectFile,
    tools: &FfmpegTools,
    params: &Value,
    apply: bool,
) -> Result<Value, EditorError> {
    let total = p.total_duration_ms();
    if total < 100 {
        return Err(EditorError::invalid_input("请先导入视频"));
    }
    let density_param = params["music_density"]
        .as_str()
        .or_else(|| params["density"].as_str());
    let density = if let Some(raw) = density_param {
        MusicDensity::from_str_opt(Some(raw)).ok_or_else(|| {
            EditorError::invalid_input(format!(
                "不支持的配乐密度档位 {raw}，仅支持 diegetic_only / restrained / standard / dense / adaptive"
            ))
        })?
    } else {
        MusicDensity::resolve(None, p.audio_mix.music_density.as_deref(), super::script_context::current(p))
    };

    let spoken = Ducking::analyze(p, tools)?;
    let mut paths = Vec::new();
    let mut explicit_paths = false;
    if let Some(values) = params["paths"].as_array() {
        for v in values {
            let path = v
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| EditorError::invalid_input("曲目路径不能为空"))?;
            paths.push(path.to_owned());
        }
        explicit_paths = !paths.is_empty();
    }
    let strict_paths = params["strict_paths"].as_bool().unwrap_or(false);
    if !strict_paths {
        // 先保留当前 A3 上已有的有效素材（例如剧情内车载舞曲），再始终补充共享情绪曲库，
        // 避免仅因工程已挂 1 首舞曲就跳过全部悬疑/惊悚/追击/反转情绪曲库！
        if !explicit_paths {
            for clip in p
                .audio_clips
                .iter()
                .filter(|v| v.track_id == "a3" && !v.muted && Path::new(&v.path).is_file())
            {
                paths.push(clip.path.clone());
            }
        }
        let mut search_dirs = Vec::new();
        if let Some(dir) = params["music_dir"].as_str().filter(|s| !s.trim().is_empty()) {
            search_dirs.push(std::path::PathBuf::from(dir).join("配乐素材"));
            search_dirs.push(std::path::PathBuf::from(dir));
        }
        if let Ok(root) = super::model::editor_data_root() {
            search_dirs.push(root.join("music-library"));
        }
        paths.extend(discover_local_music_paths(&search_dirs));
    }
    let mut seen = HashSet::new();
    paths.retain(|p| seen.insert(p.clone()));
    if paths.len() > 24 {
        paths.truncate(24);
    }

    let mut pool = Vec::new();
    for path in &paths {
        let mut track = inspect_track(tools, Path::new(path))?;
        if let Some(clip) = p
            .audio_clips
            .iter()
            .find(|c| c.track_id == "a3" && c.path == *path && !c.label.trim().is_empty())
        {
            track.name = clip.label.clone();
            if clip.stem_origin.as_deref().is_some_and(|s| s.starts_with("diegetic_music"))
                || looks_like_diegetic_track_name(&track.name)
            {
                track.is_diegetic_candidate = true;
            }
        }
        pool.push(track);
    }

    let script = super::script_context::current(p);
    let planned_scenes = plan_episode_scenes(p, density);
    let original_music_spans: Vec<(u64, u64)> = p
        .last_analysis
        .as_ref()
        .and_then(|a| a.audio_classification.as_ref())
        .filter(|c| c.original_music_suspected)
        .map(|c| c.original_music_spans.clone())
        .unwrap_or_default();
    let mut rows = vec![];
    let mut clips: Vec<AudioClip> = Vec::new();
    let mut prev: Option<(usize, u64, &'static str)> = None;
    let mut used_moods_by_track: HashMap<usize, HashSet<&'static str>> = HashMap::new();
    let mut track_scene_counts: HashMap<usize, usize> = HashMap::new();
    let mut matched_moods: Vec<Value> = Vec::new();
    let mut missing_moods: Vec<Value> = Vec::new();
    let mut missing_seen: HashSet<String> = HashSet::new();
    let mut rectified_count = 0usize;

    for sc in &planned_scenes {
        if sc.rectified {
            rectified_count += 1;
        }
        let mut picks: Vec<Value> = vec![];
        if sc.profile.id != "silence" && sc.music_end_ms > sc.music_start_ms && !pool.is_empty() {
            let scene_span = sc.music_end_ms - sc.music_start_ms;
            let chosen = choose_diverse(
                &pool,
                script,
                sc,
                scene_span,
                prev,
                &used_moods_by_track,
                &track_scene_counts,
            );
            let mut at = sc.music_start_ms;
            let mut seg_idx = 0usize;
            if let Some((idx, first_source_in, match_quality)) = chosen {
                let t = &pool[idx];
                while at < sc.music_end_ms {
                    let remaining = sc.music_end_ms - at;
                    // 同场次循环收尾不足 1.8s 时，优先延长上一段的源音频尾音，避免生成生硬短碎段
                    if seg_idx > 0 && remaining < 1_800 {
                        if let Some(last_clip) = clips.last_mut() {
                            if last_clip.source_in_ms + last_clip.duration_ms + remaining
                                <= last_clip.source_duration_ms
                            {
                                last_clip.duration_ms += remaining;
                                if let Some(last_pick) = picks.last_mut() {
                                    last_pick["duration_ms"] = json!(last_clip.duration_ms);
                                }
                                break;
                            }
                        }
                        if remaining < 600 {
                            break;
                        }
                    }
                    // 同一场次内保持同一首曲目连贯循环，不在场中突然切歌
                    let source_in = if seg_idx == 0 {
                        first_source_in
                    } else if t.loop_end_ms > t.loop_start_ms + 1_000 {
                        t.loop_start_ms
                    } else {
                        0
                    };
                    let avail_dur = if seg_idx > 0 && t.loop_end_ms > source_in {
                        t.loop_end_ms - source_in
                    } else {
                        t.duration.saturating_sub(source_in)
                    };
                    let duration = remaining.min(avail_dur);
                    if duration < 40 {
                        break;
                    }
                    if clips.len() >= MAX_TRACK_CLIPS {
                        return Err(EditorError::track_clip_limit("a3", clips.len() + 1));
                    }
                    let id = stable_uuid(&p.project_id, &format!("story:{}:{at}:{idx}", p.revision));
                    // 情绪强度参考值(0..100)映射为平衡的片段相对增益(0.58..0.88)，避免与音量线性硬绑定
                    let clip_volume = if sc.sound_role == SoundRole::DiegeticMusic {
                        (0.76 + (f64::from(sc.intensity_ref) / 100.0) * 0.16).clamp(0.72, 0.94)
                    } else {
                        (0.58 + (f64::from(sc.intensity_ref) / 100.0) * 0.30).clamp(0.56, 0.88)
                    };
                    let is_last_part = at + duration >= sc.music_end_ms.saturating_sub(600);
                    let fade_out = if is_last_part && sc.local_silence_tail_ms > 0 {
                        180.min(duration / 4)
                    } else {
                        420.min(duration / 4)
                    };
                    // 若原视频疑似自带音乐且与本段剧情 BGM 重叠，自动在重叠区间压低 A3 包络防双曲打架
                    let mut conflict_gain_points: Vec<super::model::GainPoint> = Vec::new();
                    if sc.sound_role == SoundRole::DramaticBgm && !original_music_spans.is_empty() {
                        let c_end = at + duration;
                        let mut overlaps: Vec<(u64, u64)> = Vec::new();
                        for &(os, oe) in &original_music_spans {
                            let lo = at.max(os);
                            let hi = c_end.min(oe);
                            if hi > lo.saturating_add(500) {
                                overlaps.push((lo - at, hi - at));
                            }
                        }
                        if !overlaps.is_empty() {
                            let mut pts: Vec<(u64, f64)> = vec![(0, 1.0)];
                            for (rs, re) in overlaps {
                                let ramp_in = rs.saturating_sub(250);
                                let ramp_out = (re + 300).min(duration);
                                if ramp_in > 0 {
                                    pts.push((ramp_in, 1.0));
                                }
                                pts.push((rs, 0.28));
                                pts.push((re, 0.28));
                                if ramp_out < duration {
                                    pts.push((ramp_out, 1.0));
                                }
                            }
                            pts.push((duration, 1.0));
                            pts.sort_by_key(|(t_ms, _)| *t_ms);
                            pts.dedup_by_key(|(t_ms, _)| *t_ms);
                            for (time_ms, level) in pts.into_iter().take(24) {
                                conflict_gain_points.push(super::model::GainPoint { time_ms, level });
                            }
                        }
                    }
                    let stem_tag = format!("{}:{}", sc.sound_role.as_str(), sc.profile.id);
                    let clip = AudioClip {
                        clip_id: id,
                        track_id: "a3".into(),
                        path: t.path.clone(),
                        label: t.name.clone(),
                        start_ms: at,
                        duration_ms: duration,
                        source_in_ms: source_in,
                        source_duration_ms: t.duration,
                        speed: 1.,
                        volume: (clip_volume * 1000.0).round() / 1000.0,
                        muted: false,
                        locked: false,
                        fade_in_ms: if seg_idx == 0 { 260.min(duration / 4) } else { 180.min(duration / 4) },
                        fade_out_ms: fade_out,
                        gain_points: conflict_gain_points,
                        subtitle_cue_id: None,
                        voice_name: None,
                        provider: Some("local_story_match".into()),
                        stem_origin: Some(stem_tag),
                        waveform_peaks: t.peaks.clone(),
                    };
                    picks.push(json!({
                        "name": t.name,
                        "offset_ms": source_in,
                        "bpm": t.bpm.map(|v| v.round()),
                        "duration_ms": duration,
                        "match_quality": match_quality,
                        "climax_ms": t.climax_ms
                    }));
                    if seg_idx == 0 {
                        used_moods_by_track.entry(idx).or_default().insert(sc.profile.id);
                        *track_scene_counts.entry(idx).or_insert(0) += 1;
                        if match_quality == "fallback" {
                            let key = format!("{}:{}", sc.profile.id, sc.dramatic_function);
                            if missing_seen.insert(key) {
                                missing_moods.push(json!({
                                    "profile_id": sc.profile.id,
                                    "dramatic_function": sc.dramatic_function,
                                    "fallback_track_used": t.name,
                                    "licensed_library_suggestion": suggest_licensed_library_for_mood(sc.profile.id)
                                }));
                            }
                        } else {
                            matched_moods.push(json!({
                                "profile_id": sc.profile.id,
                                "dramatic_function": sc.dramatic_function,
                                "track": t.name,
                                "match_quality": match_quality
                            }));
                        }
                    }
                    clips.push(clip);
                    at += duration;
                    seg_idx += 1;
                    prev = Some((idx, source_in, sc.profile.id));
                }
            }
        } else if sc.profile.id != "silence" && pool.is_empty() {
            let key = format!("{}:{}", sc.profile.id, sc.dramatic_function);
            if missing_seen.insert(key) {
                missing_moods.push(json!({
                    "profile_id": sc.profile.id,
                    "dramatic_function": sc.dramatic_function,
                    "fallback_track_used": Value::Null,
                    "licensed_library_suggestion": suggest_licensed_library_for_mood(sc.profile.id)
                }));
            }
        }

        rows.push(json!({
            "title": sc.title,
            "start_ms": sc.start_ms,
            "end_ms": sc.end_ms,
            "music_start_ms": sc.music_start_ms,
            "music_end_ms": sc.music_end_ms,
            "profile": sc.profile.id,
            "name": sc.profile.name,
            "dramatic_function": sc.dramatic_function,
            "sound_role": sc.sound_role.as_str(),
            "silence_kind": sc.silence_kind,
            "silence_reason": sc.silence_reason,
            "local_silence_tail_ms": sc.local_silence_tail_ms,
            "local_silence_head_ms": sc.local_silence_head_ms,
            "rectified_from_silence": sc.rectified,
            "emotion": sc.feeling,
            "intensity": f64::from(sc.intensity_ref) / 100.0,
            "intensity_ref": sc.intensity_ref,
            "evidence": sc.evidence,
            "picks": picks
        }));
    }

    let library_coverage = json!({
        "available_tracks": pool.iter().map(|t| json!({
            "name": t.name,
            "duration_ms": t.duration,
            "bpm": t.bpm.map(|b| (b * 10.0).round() / 10.0),
            "energy_mean": (t.energy_mean * 1000.0).round() / 1000.0,
            "energy_peak": (t.energy_peak * 1000.0).round() / 1000.0,
            "climax_ms": t.climax_ms,
            "suitable_duration_ms": t.duration,
            "loop_start_ms": t.loop_start_ms,
            "loop_end_ms": t.loop_end_ms,
            "mood_tags": t.mood_tags,
            "is_diegetic_candidate": t.is_diegetic_candidate
        })).collect::<Vec<_>>(),
        "matched_moods": matched_moods,
        "missing_moods": missing_moods,
        "ai_generation_option": {
            "needed": !missing_moods.is_empty(),
            "requires_user_approval": true,
            "estimated_credits_per_cue": if missing_moods.is_empty() { 0.0 } else { 25.0 },
            "estimated_total_credits": (missing_moods.len() as f64) * 25.0,
            "note": "仅在用户明确允许并设定预算上限后，才使用 AI 原创配乐补齐缺失情绪素材"
        }
    });

    let arranged_clip_count = clips.len();
    let audit = if apply {
        if clips.is_empty() {
            return Err(EditorError::invalid_input(
                if rows.iter().all(|row| row["profile"] == "silence") {
                    "当前配乐策略建议保留原声，未替换当前配乐"
                } else {
                    "请先选择或配置本地情绪配乐库"
                },
            ));
        }
        if p.audio_clips.iter().any(|a| a.track_id == "a3" && a.locked) {
            return Err(EditorError::locked_target("配乐片段已锁定，未更改 A3"));
        }
        let keep = p
            .audio_clips
            .iter()
            .filter(|a| a.track_id == "a3" && a.muted)
            .count();
        if keep + clips.len() > MAX_TRACK_CLIPS {
            return Err(EditorError::track_clip_limit("a3", keep + clips.len()));
        }
        push_project_snapshot(p, "按剧情与人物情绪匹配配乐");
        p.audio_clips.retain(|a| a.track_id != "a3" || a.muted);
        p.audio_clips.extend(clips);
        p.audio_clips
            .sort_by_key(|c| (c.track_id.clone(), c.start_ms));
        p.audio_mix.music_density = Some(density.as_str().to_string());
        if let Some(mut sp) = build_score_plan_from_episode(p, density) {
            sp.materialized = Some(true);
            sp.created_track_ids = Some(vec!["a3".into()]);
            p.score_plan = Some(sp);
        }
        p.revision += 1;
        p.touch();
        // 新编排落轨后尚未导出新 MP4，忽略旧 last_render 避免拿旧成片误报 audio_rendered_ok
        super::music_audit::audit_project_with_options(
            p,
            Some(tools),
            None,
            Some(density.as_str()),
            super::music_audit::AuditOptions {
                is_preview: false,
                ignore_last_render: true,
            },
        )
    } else {
        let mut preview = p.clone();
        preview.last_render = None;
        preview.audio_clips.retain(|a| a.track_id != "a3" || a.muted);
        preview.audio_clips.extend(clips);
        preview.audio_mix.music_density = Some(density.as_str().to_string());
        if let Some(sp) = build_score_plan_from_episode(&preview, density) {
            preview.score_plan = Some(sp);
        }
        super::music_audit::audit_project_with_options(
            &preview,
            Some(tools),
            None,
            Some(density.as_str()),
            super::music_audit::AuditOptions {
                is_preview: true,
                ignore_last_render: true,
            },
        )
    };

    Ok(json!({
        "project_id": p.project_id,
        "revision": p.revision,
        "music_density": density.as_str(),
        "music_density_label": density.label_cn(),
        "rectified_silence_count": rectified_count,
        "arranged_clip_count": arranged_clip_count,
        "ducking": spoken,
        "scenes": rows,
        "tracks": pool.len(),
        "library_coverage": library_coverage,
        "music_audit": audit
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::editor_core::model::{
        init_project_from_media, MediaAsset, SubtitleCue, TimelineMarker,
    };
    fn project() -> ProjectFile {
        init_project_from_media(
            None,
            MediaAsset {
                media_id: "v".into(),
                path: "scene.mp4".into(),
                duration_ms: 25000,
                width: 1280,
                height: 720,
                fps: 25.,
                has_audio: true,
                size_bytes: 0,
                sha256_prefix: "test".into(),
                preview: None,
            },
        )
    }

    fn mk_track(name: &str, bpm: f64, energy: f64) -> Track {
        Track {
            path: format!("/lib/{name}.mp3"),
            name: name.to_owned(),
            duration: 24_000,
            bpm: Some(bpm),
            peaks: vec![],
            energy: vec![energy; 96],
            energy_mean: energy,
            energy_peak: energy,
            climax_ms: 12_000,
            loop_start_ms: 2_000,
            loop_end_ms: 22_000,
            mood_tags: infer_track_mood_tags(name, Some(bpm), energy),
            is_diegetic_candidate: looks_like_diegetic_track_name(name),
        }
    }

    #[test]
    fn script_drives_scene_music_and_survives_reload_without_touching_tracks() {
        use crate::editor_core::{draft::undo_last, rpc::execute_on_loaded_project};
        let mut p = project();
        p.subtitles.push(SubtitleCue {
            cue_id: "line".into(),
            text: "到了。".into(),
            role: "dialogue".into(),
            start_ms: 11000,
            end_ms: 12000,
            speaker: None,
            typo_hint: None,
        });
        let tracks = serde_json::to_value(&p.tracks).unwrap();
        let mut ctx = super::super::script_analysis::tests::example(&p);
        ctx.scenes[1].cue_id = Some("line".into());
        let params = json!({
            "project_id":p.project_id, "expected_revision":p.revision,
            "pack_code":"suspense_noir", "context":ctx
        });
        let path = Path::new("story.hmproj.json");
        execute_on_loaded_project("script.apply", &params, &mut p, path).unwrap();
        assert!(execute_on_loaded_project("script.apply", &params, &mut p, path).is_err());
        p = serde_json::from_slice(&serde_json::to_vec(&p).unwrap()).unwrap();
        assert_eq!(p.packaging.pack_code, "suspense_noir");
        assert_eq!(cuts(&p), vec![0, 11000, 25000]);
        assert_eq!(infer(&p, 0, 11000).profile.id, "lament");
        assert_eq!(infer(&p, 11000, 25000).profile.id, "chase");
        assert_eq!(serde_json::to_value(&p.tracks).unwrap(), tracks);
        assert!(p.audio_clips.is_empty());
        undo_last(&mut p).unwrap();
        assert!(p.script_context.is_none());
        assert_eq!(p.packaging.pack_code, "modern_urban");
    }

    #[test]
    fn local_match_uses_story_turns_and_actor_emotion_without_reading_lines_aloud() {
        let mut project = project();
        project.subtitles.push(SubtitleCue {
            cue_id: "s".into(),
            text: "我舍不得你……".into(),
            role: "monologue".into(),
            start_ms: 2000,
            end_ms: 4100,
            speaker: None,
            typo_hint: None,
        });
        project.markers.push(TimelineMarker {
            marker_id: "m".into(),
            label: "追逐".into(),
            at_ms: 12500,
            color: "#ffffff".into(),
        });
        let cues = cuts(&project);
        assert_eq!(cues, vec![0, 12500, 25000]);
        let loss = infer(&project, 0, 12500);
        let chase = infer(&project, 12500, 25000);
        assert_eq!(loss.profile.id, "lament");
        assert_eq!(chase.profile.id, "chase");
        assert!(loss.intensity < chase.intensity);
        let setting = ScriptContext {
            genre: "仙侠".into(),
            palette: "古筝".into(),
            ..Default::default()
        };
        let same_energy = [mk_track("都市", 88., 0.3), mk_track("古筝", 88., 0.3)];
        assert_eq!(
            choose(&same_energy, Some(&setting), &loss, 12500, None)
                .unwrap()
                .0,
            1
        );
        let pool = [mk_track("剧情·追逐", 137., 0.84), mk_track("伤感", 88., 0.35)];
        assert_eq!(choose(&pool, None, &loss, 12500, None).unwrap().0, 1);
        assert_eq!(choose(&pool, None, &chase, 12500, None).unwrap().0, 0);
    }

    #[test]
    fn codex_subtext_drives_energy_selection_and_silence_even_with_misleading_words() {
        let mut p = project();
        let mut ctx = super::super::script_analysis::tests::example(&p);
        ctx.scenes[0].mood = "兴奋、开心、热血、快跑！".to_owned();
        ctx.scenes[1].position = 1000;
        p.script_context = Some(ctx.clone());
        assert_eq!(cuts(&p), vec![0, 2500, 25000]);
        let low = infer(&p, 0, 2500);
        let high = infer(&p, 2500, 25000);
        assert_eq!(low.profile.id, "lament");
        assert_eq!(low.intensity, 0.19);
        assert_eq!(high.intensity, 0.92);
        let track = Track {
            path: String::new(),
            name: "无标签曲目".to_owned(),
            duration: 10000,
            bpm: None,
            peaks: vec![],
            energy: [vec![0.19; 20], vec![0.92; 20]].concat(),
            energy_mean: 0.55,
            energy_peak: 0.92,
            climax_ms: 5000,
            loop_start_ms: 0,
            loop_end_ms: 10000,
            mood_tags: vec![],
            is_diegetic_candidate: false,
        };
        let pool = [track];
        assert_eq!(choose(&pool, Some(&ctx), &low, 5000, None), Some((0, 1500)));
        assert_eq!(
            choose(&pool, Some(&ctx), &high, 5000, None),
            Some((0, 4500))
        );
        let d = ctx.scenes[1].direction.as_mut().unwrap();
        d.music_profile = "silence".to_owned();
        d.intensity = 0;
        p.script_context = Some(ctx.clone());
        let silent = infer(&p, 2500, 25000);
        assert_eq!(silent.profile.id, "silence");
        assert!(choose(&pool, Some(&ctx), &silent, 5000, None).is_none());
    }

    #[test]
    fn a_single_piece_matches_existing_energy_sections_without_overrun() {
        let track = Track {
            path: String::new(),
            name: "测试".into(),
            duration: 10000,
            bpm: None,
            peaks: vec![],
            energy: [vec![0.35; 20], vec![0.87; 20]].concat(),
            energy_mean: 0.61,
            energy_peak: 0.87,
            climax_ms: 5000,
            loop_start_ms: 0,
            loop_end_ms: 10000,
            mood_tags: vec![],
            is_diegetic_candidate: false,
        };
        assert_eq!(track.best_section(0.1, 5000, None).0, 0);
        assert_eq!(track.best_section(1., 5000, None).0, 5000);
    }

    #[test]
    fn discovers_sorted_audio_files_from_shared_music_library() {
        let dir = tempfile::tempdir().unwrap();
        let lib = dir.path().join("music-library");
        std::fs::create_dir_all(&lib).unwrap();
        std::fs::write(lib.join("b.mp3"), b"mp3").unwrap();
        std::fs::write(lib.join("a.wav"), b"wav").unwrap();
        std::fs::write(lib.join("notes.txt"), b"ignore").unwrap();
        let got = discover_local_music_paths(&[lib]);
        assert_eq!(got.len(), 2);
        assert!(got[0].ends_with("a.wav"));
        assert!(got[1].ends_with("b.mp3"));
    }

    #[test]
    fn raw_timeline_fallback_varies_profile_across_narrative_arc() {
        let mut p = project();
        p.tracks[0].clips[0].duration_ms = 120_000;
        let opening = infer(&p, 0, 15_000);
        let middle = infer(&p, 55_000, 70_000);
        let climax = infer(&p, 85_000, 100_000);
        let ending = infer(&p, 105_000, 120_000);
        assert_eq!(opening.profile.id, "vigilance");
        assert_eq!(middle.profile.id, "standoff");
        assert_eq!(climax.profile.id, "reversal");
        assert_eq!(ending.profile.id, "resolve");
    }

    #[test]
    fn anti_over_silence_rectifies_thriller_and_respects_all_density_modes() {
        let mut p = init_project_from_media(
            Some("悬疑测试".into()),
            MediaAsset {
                media_id: "v".into(),
                path: "ep1.mp4".into(),
                duration_ms: 190_000,
                width: 1280,
                height: 720,
                fps: 24.0,
                has_audio: true,
                size_bytes: 0,
                sha256_prefix: "test".into(),
                preview: None,
            },
        );
        let mk = |pos, title: &str, mood: &str, beat: &str, hint: &str, pace: &str, prof: &str, intensity: u8| ScriptScene {
            title: title.into(),
            mood: mood.into(),
            position: pos,
            cue_id: None,
            scene_position: None,
            location: None,
            time_of_day: None,
            direction: Some(SceneDirection {
                beat: beat.into(),
                intent: title.into(),
                pace: pace.into(),
                edit_hint: hint.into(),
                preserve_pause: pace == "calm",
                music_profile: prof.into(),
                intensity,
                music_reason: hint.into(),
                ..Default::default()
            }),
        };
        p.script_context = Some(ScriptContext {
            source_name: "ep1".into(),
            analysis_source: "codex".into(),
            episode_arc: "悬疑惊悚与反差喜剧".into(),
            edit_genre: "suspense".into(),
            recommended_pack: "suspense_noir".into(),
            genre: "公路规则惊悚与黑色喜剧".into(),
            era: "当代中国".into(),
            style: "写实悬疑".into(),
            tone: "冷峻紧张".into(),
            palette: "低频脉冲".into(),
            synopsis: "测试".into(),
            pace: "fast".into(),
            characters: vec!["主角".into()],
            cast: vec![],
            scenes: vec![
                mk(0, "开场冲阵", "张扬", "重卡冲入，车顶响起舞曲", "欢快重拍衬托危局", "fast", "lively", 88),
                mk(1121, "雨夜回忆", "转冷", "暴雨中误入公路", "保留雨声和内心旁白，避免音乐遮住说话声", "natural", "silence", 0),
                mk(1877, "规则光幕", "不安", "系统光幕说明离舱时限", "三页光幕上不出现多余字幕，计时表读数清楚", "calm", "silence", 0),
                mk(3513, "怪影袭车", "紧张", "提速摆脱纠缠，听见求救", "用雨声、金属摩擦与尖叫推动切点", "fast", "silence", 0),
                mk(5042, "亮刀抢车", "反转", "陌生人亮刀，拔钥匙关门", "突出钥匙、刀掉落和门锁响声", "fast", "silence", 0),
                mk(6384, "禁止鸣笛", "压迫", "系统警告禁止鸣笛", "单独保留系统播报，听完再反问", "natural", "silence", 0),
                mk(6802, "随拍起舞", "诙谐", "车载音响开启，怪影起舞", "首拍与开关对齐", "fast", "lively", 94),
                mk(7474, "路肩来客", "悬疑", "老人招手，系统宣布搭载规则", "音乐退下，保持系统声线统一，保留停顿", "calm", "silence", 0),
                mk(7989, "机智破局", "警惕", "收刀打开货厢笑请坐后面", "嘴硬台词连续，不提前揭示身份", "natural", "silence", 0),
                mk(9575, "后视镜结尾", "不安", "老人缓缓走向车尾", "只留脚步声、雨声与呼吸", "calm", "silence", 0),
            ],
        });

        let cov_of = |scenes: &[PlannedEpisodeScene]| -> f64 {
            let ms: u64 = scenes
                .iter()
                .filter(|s| s.profile.id != "silence")
                .map(|s| s.music_end_ms.saturating_sub(s.music_start_ms))
                .sum();
            ms as f64 / 190_000.0
        };

        // 1. Standard mode: 60%-80% coverage, separates diegetic vs dramatic BGM, rectifies false silences!
        let std_plan = plan_episode_scenes(&p, MusicDensity::Standard);
        let std_cov = cov_of(&std_plan);
        assert!(
            (0.60..=0.82).contains(&std_cov),
            "standard coverage should be ~60%-80%, got {:.1}%",
            std_cov * 100.0
        );
        let diegetic_cnt = std_plan.iter().filter(|s| s.sound_role == SoundRole::DiegeticMusic).count();
        let dramatic_cnt = std_plan.iter().filter(|s| s.sound_role == SoundRole::DramaticBgm).count();
        assert_eq!(diegetic_cnt, 2, "expected 2 diegetic dance scenes");
        assert!(dramatic_cnt >= 4, "expected >=4 rectified dramatic BGM scenes, got {dramatic_cnt}");
        // 结尾悬念保留局部尾段留白，不是整段死静音
        let ending = std_plan.last().unwrap();
        assert_ne!(ending.profile.id, "silence");
        assert!(ending.local_silence_tail_ms >= 1_500);

        // 2. DiegeticOnly mode: strictly only the 2 diegetic scenes
        let dieg_plan = plan_episode_scenes(&p, MusicDensity::DiegeticOnly);
        assert_eq!(
            dieg_plan.iter().filter(|s| s.profile.id != "silence").count(),
            2
        );

        // 3. Restrained mode: 30%-50%
        let rest_plan = plan_episode_scenes(&p, MusicDensity::Restrained);
        let rest_cov = cov_of(&rest_plan);
        assert!(
            (0.28..=0.55).contains(&rest_cov),
            "restrained coverage should be ~30%-50%, got {:.1}%",
            rest_cov * 100.0
        );

        // 4. Dense mode: >= 80%
        let dense_plan = plan_episode_scenes(&p, MusicDensity::Dense);
        let dense_cov = cov_of(&dense_plan);
        assert!(
            dense_cov >= 0.80,
            "dense coverage should be >=80%, got {:.1}%",
            dense_cov * 100.0
        );

        // 5. Diverse track selection never slaps diegetic dance track onto suspense/action/reversal!
        let pool = vec![
            mk_track("野狼号·片头冲阵", 128.0, 0.85),
            mk_track("暗黑悬疑低鸣 · Mystery Drone", 90.0, 0.35),
            mk_track("悬疑紧迫脉冲 · Suspense Pulse", 98.0, 0.55),
            mk_track("高燃动作追击 · Action Chase", 124.0, 0.85),
            mk_track("反转蓄力张力 · Reversal Tension", 112.0, 0.78),
        ];
        let mut used = HashMap::new();
        let mut scene_counts = HashMap::new();
        let mut last = None;
        let mut chosen_tracks = HashSet::new();
        for sc in &std_plan {
            if sc.profile.id == "silence" {
                continue;
            }
            let (idx, off, _) = choose_diverse(
                &pool,
                p.script_context.as_ref(),
                sc,
                sc.music_end_ms - sc.music_start_ms,
                last,
                &used,
                &scene_counts,
            )
            .unwrap();
            if sc.sound_role == SoundRole::DiegeticMusic {
                assert_eq!(idx, 0, "diegetic scene {} should pick dance track", sc.title);
            } else {
                assert_ne!(idx, 0, "dramatic scene {} must NOT pick diegetic dance track", sc.title);
            }
            used.entry(idx).or_default().insert(sc.profile.id);
            *scene_counts.entry(idx).or_insert(0) += 1;
            chosen_tracks.insert(idx);
            last = Some((idx, off, sc.profile.id));
        }
        assert!(chosen_tracks.len() >= 4, "expected >=4 diverse tracks, got {}", chosen_tracks.len());
    }

    #[test]
    fn multi_genre_regression_avoids_hardcoding_across_romance_wuxia_and_comedy() {
        let mk_proj = |name: &str, dur_ms: u64, ctx: ScriptContext| {
            let mut p = init_project_from_media(
                Some(name.into()),
                MediaAsset {
                    media_id: "v".into(),
                    path: "ep.mp4".into(),
                    duration_ms: dur_ms,
                    width: 1280,
                    height: 720,
                    fps: 24.0,
                    has_audio: true,
                    size_bytes: 0,
                    sha256_prefix: "multi".into(),
                    preview: None,
                },
            );
            p.script_context = Some(ctx);
            p
        };
        let mk_sc = |pos, title: &str, mood: &str, beat: &str, hint: &str, pace: &str, prof: &str, intensity: u8| ScriptScene {
            title: title.into(),
            mood: mood.into(),
            position: pos,
            cue_id: None,
            scene_position: None,
            location: None,
            time_of_day: None,
            direction: Some(SceneDirection {
                beat: beat.into(),
                intent: title.into(),
                pace: pace.into(),
                edit_hint: hint.into(),
                preserve_pause: pace == "calm",
                music_profile: prof.into(),
                intensity,
                music_reason: hint.into(),
                ..Default::default()
            }),
        };

        // 题材 1：现代都市言情（咖啡馆音响画内音乐 + 误会争吵 + 虐心告别 + 温暖重逢）
        let romance = mk_proj(
            "都市言情测试",
            150_000,
            ScriptContext {
                source_name: "romance_ep1".into(),
                analysis_source: "cloud".into(),
                episode_arc: "从甜蜜相遇经误会分离到雨后重逢".into(),
                edit_genre: "romance".into(),
                recommended_pack: "modern_urban".into(),
                genre: "现代都市温暖言情".into(),
                era: "当代".into(),
                style: "温暖治愈".into(),
                tone: "细腻抒情".into(),
                palette: "柔和钢琴".into(),
                synopsis: "两人在咖啡馆重逢后解开多年心结。".into(),
                pace: "natural".into(),
                characters: vec!["沈清".into(), "顾言".into()],
                cast: vec![],
                scenes: vec![
                    mk_sc(0, "咖啡馆初遇", "温暖", "咖啡馆音响放着轻快老歌，两人擦肩", "保留店内音乐氛围", "natural", "lively", 55),
                    mk_sc(2000, "旧信曝光", "心酸", "发现当年未寄出的信件，眼眶发红", "保留翻纸声和呼吸声", "calm", "silence", 0),
                    mk_sc(4000, "雨夜争执", "崩溃", "情绪爆发质问当年真相", "突出对话情绪，避免遮挡台词", "fast", "silence", 0),
                    mk_sc(6000, "街角泪别", "悲伤", "转身离开，雨滴打湿肩膀", "保留雨声和抽泣", "calm", "silence", 0),
                    mk_sc(8000, "天台和解", "温情", "递上热茶微笑拥抱，解开心结", "温柔收束", "calm", "silence", 0),
                ],
            },
        );
        let rom_plan = plan_episode_scenes(&romance, MusicDensity::Standard);
        let rom_cov: f64 = rom_plan
            .iter()
            .filter(|s| s.profile.id != "silence")
            .map(|s| s.music_end_ms.saturating_sub(s.music_start_ms))
            .sum::<u64>() as f64
            / 150_000.0;
        assert!(
            (0.60..=0.88).contains(&rom_cov),
            "romance standard coverage should be 60%-88%, got {:.1}%",
            rom_cov * 100.0
        );
        assert!(
            rom_plan.iter().any(|s| s.profile.id == "lament" || s.profile.id == "quiet" || s.profile.id == "resolve"),
            "romance should pick emotional/warm profiles, got {:?}",
            rom_plan.iter().map(|s| s.profile.id).collect::<Vec<_>>()
        );
        assert!(
            rom_plan.iter().any(|s| s.sound_role == SoundRole::DramaticBgm),
            "romance must generate dramatic_bgm beyond coffee-shop diegetic song"
        );

        // 题材 2：古风武侠动作（酒楼琵琶画内音乐 + 竹林突袭 + 拔剑对峙 + 反转破局 + 悲壮收尾）
        let wuxia = mk_proj(
            "古风武侠测试",
            160_000,
            ScriptContext {
                source_name: "wuxia_ep1".into(),
                analysis_source: "cloud".into(),
                episode_arc: "酒楼暗潮涌动，竹林伏击生死对决，绝境反转".into(),
                edit_genre: "action".into(),
                recommended_pack: "gufeng_ink".into(),
                genre: "古风武侠动作".into(),
                era: "古代".into(),
                style: "硬派凌厉".into(),
                tone: "肃杀燃情".into(),
                palette: "急促打击与低沉弦乐".into(),
                synopsis: "侠客护送密信突围。".into(),
                pace: "fast".into(),
                characters: vec!["谢尘".into()],
                cast: vec![],
                scenes: vec![
                    mk_sc(0, "醉仙楼听曲", "闲适", "台上乐师拨动琵琶弹奏小调", "保留酒楼乐曲", "natural", "lively", 60),
                    mk_sc(2000, "暗箭来袭", "紧张", "刺客破窗突袭，刀光骤起", "只留刀剑碰撞声和破风声", "fast", "silence", 0),
                    mk_sc(4000, "竹林死斗", "激烈", "连环追击与招式对拼", "突出打斗音效", "fast", "silence", 0),
                    mk_sc(6000, "密信反转", "震撼", "当众揭穿幕后主谋真身", "保留台词爆发力", "fast", "silence", 0),
                    mk_sc(8000, "残阳立誓", "悲壮", "拭剑望向京城，大战将启", "留风声与脚步声", "calm", "silence", 0),
                ],
            },
        );
        let wx_plan = plan_episode_scenes(&wuxia, MusicDensity::Standard);
        let wx_dramatic = wx_plan.iter().filter(|s| s.sound_role == SoundRole::DramaticBgm).count();
        assert!(wx_dramatic >= 3, "wuxia should rectify combat/reversal scenes into dramatic_bgm, got {wx_dramatic}");
        assert!(
            wx_plan.iter().any(|s| matches!(s.profile.id, "chase" | "ambush" | "reversal" | "standoff")),
            "wuxia should infer action/reversal/standoff moods, got {:?}",
            wx_plan.iter().map(|s| s.profile.id).collect::<Vec<_>>()
        );

        // 题材 3：职场轻喜剧（剧本明确要求冷场静音保留，其余情绪场次正常配乐）
        let comedy = mk_proj(
            "职场喜剧测试",
            120_000,
            ScriptContext {
                source_name: "comedy_ep1".into(),
                analysis_source: "cloud".into(),
                episode_arc: "乌龙提案引发冷场，随即脑洞反转赢得满堂彩".into(),
                edit_genre: "comedy".into(),
                recommended_pack: "modern_urban".into(),
                genre: "现代职场轻喜剧".into(),
                era: "当代".into(),
                style: "明快俏皮".into(),
                tone: "轻松反差".into(),
                palette: "轻快弹拨".into(),
                synopsis: "实习生把方案放错却歪打正着。".into(),
                pace: "fast".into(),
                characters: vec!["小周".into()],
                cast: vec![],
                scenes: vec![
                    mk_sc(0, "早高峰狂奔", "搞笑", "抱电脑冲进电梯差点掉鞋", "轻快节奏", "fast", "lively", 72),
                    mk_sc(2500, "错放表情包", "冷场", "会议室鸦雀无声", "剧本明确要求无配乐，制造三秒冷场笑点", "calm", "silence", 0),
                    mk_sc(5000, "急中生智", "反转", "顺势把表情包讲成年轻化营销方案", "保留快速口播", "fast", "silence", 0),
                    mk_sc(7500, "老板拍板", "欢快", "全员鼓掌，直接晋升项目组长", "保留掌声与欢呼", "fast", "silence", 0),
                ],
            },
        );
        let com_plan = plan_episode_scenes(&comedy, MusicDensity::Standard);
        // 明确要求无配乐的冷场节点必须保持 silence
        assert_eq!(com_plan[1].profile.id, "silence", "explicit script-forbids-music punchline must remain silence");
        assert!(
            com_plan[2].profile.id != "silence" || com_plan[3].profile.id != "silence",
            "comedy reversal/climax scenes should be rectified into upbeat/reversal BGM"
        );
    }
}
