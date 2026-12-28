//! 工程只保存用户校对过的剧本摘要和场次锚点，不保存导入文件路径或剧本原文。
use super::model::{push_project_snapshot, EditorError, ProjectFile};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ScriptContext {
    pub source_name: String,
    // 旧工程没有来源和结构化导演意见，只读显示，不能冒充 Codex 的分析结果。
    pub analysis_source: String,
    pub episode_arc: String,
    pub edit_genre: String,
    pub recommended_pack: String,
    pub genre: String,
    pub era: String,
    pub style: String,
    pub tone: String,
    pub palette: String,
    pub synopsis: String,
    pub pace: String,
    pub characters: Vec<String>,
    /// 旧工程仅存有角色名。缺少公开身份时不推断境界、头衔或未来身份。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cast: Vec<Character>,
    pub scenes: Vec<ScriptScene>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ScriptScene {
    pub title: String,
    pub mood: String,
    /// 未命中已有字幕时，按场次在全篇中的相对位置估算（万分比）。
    pub position: u64,
    pub cue_id: Option<String>,
    /// 真实分镜场次索引（0-based，对齐 `cloud_ref.scene_position` 与 `第N场` 标签）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scene_position: Option<i64>,
    /// 场次地点（如「太官署后堂」「秦地官道旁」），用于自动规划场景介绍卡。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    /// 场次时辰/内外景（如「日 内」「晨 外」），用于场景介绍卡 time_label。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_of_day: Option<String>,
    pub direction: Option<SceneDirection>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(default)]
pub struct SilenceWindow {
    /// `"whole"` | `"head"` | `"tail"` | `"range"`
    pub mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct SceneDirection {
    pub beat: String,
    pub intent: String,
    pub pace: String,
    pub edit_hint: String,
    pub preserve_pause: bool,
    pub music_profile: String,
    pub intensity: u8,
    pub music_reason: String,
    /// 声音分层角色：`"dramatic_bgm"` | `"diegetic_music"` | `"ambient_sfx"` | `"silence"`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sound_role: Option<String>,
    /// 留白层级：`"no_bgm"` | `"duck_bgm"` | `"keep_ambient"` | `"keep_diegetic"` | `"full_silence"`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub silence_kind: Option<String>,
    /// 局部留白窗口（避免因 2 秒停顿而让整段 30 秒场景全部静音）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub silence_window: Option<SilenceWindow>,
    /// 剧情功能（开场钩子 / 悬念铺垫 / 危机爆发 / 反转 / 结尾悬念等）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub story_function: Option<String>,
    /// 冲突强度（0..=100）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conflict_level: Option<u8>,
    /// 悬念程度（0..=100）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suspense_level: Option<u8>,
    /// 动作强度（0..=100）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_level: Option<u8>,
    /// 节奏变化描述
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rhythm_change: Option<String>,
    /// 情绪转折点描述
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emotion_turn: Option<String>,
    /// 音乐进入时机提示
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub music_entry_hint: Option<String>,
    /// 音乐退出时机提示
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub music_exit_hint: Option<String>,
    /// 留白的具体戏剧理由（非空时参与合理留白判定）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub silence_reason: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct Character {
    pub name: String,
    pub identity: String,
    pub badge: String,
    pub clue: String,
}

impl ScriptContext {
    pub fn is_trusted_source(source: &str) -> bool {
        matches!(source, "codex" | "cloud")
    }

    pub fn is_codex(&self) -> bool {
        Self::is_trusted_source(&self.analysis_source) && self.validate().is_ok()
    }

    pub(super) fn validate(&self) -> Result<(), EditorError> {
        let text = |s: &str, max| {
            !s.trim().is_empty()
                && s.chars().count() <= max
                && !s.contains(['\0', '\r'])
                && !s.contains("://")
                && !s.contains("drama-media:")
        };
        let pace = |v: &str| matches!(v, "fast" | "natural" | "calm");
        if !Self::is_trusted_source(&self.analysis_source)
            || !text(&self.era, 48)
            || !text(&self.genre, 64)
            || !text(&self.style, 80)
            || !text(&self.tone, 80)
            || !text(&self.palette, 200)
            || !text(&self.synopsis, 240)
            || !text(&self.episode_arc, 240)
            || self.source_name.chars().count() > 128
            || !matches!(
                self.edit_genre.as_str(),
                "drama" | "romance" | "suspense" | "comedy" | "action"
            )
            || super::styles::config(&self.recommended_pack).is_err()
            || !pace(&self.pace)
            || self.characters.len() > 16
            || self.cast.len() > self.characters.len()
            || self.cast.iter().enumerate().any(|(i, role)| {
                !self.characters.contains(&role.name)
                    || self.cast[..i].iter().any(|v| v.name == role.name)
                    || [(&role.identity, 18), (&role.badge, 6), (&role.clue, 80)]
                        .iter()
                        .any(|(s, limit)| !s.is_empty() && !text(s, *limit))
            })
            || self.characters.iter().any(|name| !text(name, 32))
            || self.scenes.is_empty()
            || self.scenes.len() > 24
            || self.scenes[0].position != 0
            || self
                .scenes
                .windows(2)
                .any(|w| w[0].position >= w[1].position)
            || self.scenes.iter().any(|s| {
                let Some(d) = s.direction.as_ref() else {
                    return true;
                };
                s.position >= 10000
                    || s.scene_position.is_some_and(|v| v < 0)
                    || !text(&s.title, 60)
                    || !text(&s.mood, 40)
                    || s.location.as_deref().is_some_and(|v| !v.is_empty() && !text(v, 40))
                    || s.time_of_day.as_deref().is_some_and(|v| !v.is_empty() && !text(v, 24))
                    || s.cue_id.as_ref().is_some_and(|id| id.len() > 128)
                    || !text(&d.beat, 120)
                    || !text(&d.intent, 100)
                    || !text(&d.edit_hint, 120)
                    || !pace(&d.pace)
                    || !text(&d.music_reason, 120)
                    || d.intensity > 100
                    || d.conflict_level.is_some_and(|v| v > 100)
                    || d.suspense_level.is_some_and(|v| v > 100)
                    || d.action_level.is_some_and(|v| v > 100)
                    || d.sound_role.as_deref().is_some_and(|r| {
                        !matches!(r, "dramatic_bgm" | "diegetic_music" | "ambient_sfx" | "silence")
                    })
                    || d.silence_kind.as_deref().is_some_and(|k| {
                        !matches!(k, "no_bgm" | "duck_bgm" | "keep_ambient" | "keep_diegetic" | "full_silence")
                    })
                    || d.silence_window.as_ref().is_some_and(|w| {
                        !matches!(w.mode.as_str(), "whole" | "head" | "tail" | "range")
                    })
                    || d.story_function.as_deref().is_some_and(|v| !v.is_empty() && !text(v, 80))
                    || d.rhythm_change.as_deref().is_some_and(|v| !v.is_empty() && !text(v, 80))
                    || d.emotion_turn.as_deref().is_some_and(|v| !v.is_empty() && !text(v, 100))
                    || d.music_entry_hint.as_deref().is_some_and(|v| !v.is_empty() && !text(v, 100))
                    || d.music_exit_hint.as_deref().is_some_and(|v| !v.is_empty() && !text(v, 100))
                    || d.silence_reason.as_deref().is_some_and(|v| !v.is_empty() && !text(v, 120))
                    || if d.music_profile == "silence" {
                        d.intensity != 0
                    } else {
                        d.intensity == 0
                            || !super::scoring::scoring_profiles()
                                .iter()
                                .any(|v| v.id == d.music_profile)
                    }
            })
        {
            return Err(EditorError::invalid_input(
                "剧本分析不完整或场次信息无效，请核对后重试",
            ));
        }
        Ok(())
    }

    /// 只在已有曲库中加权。情绪和节拍同样合适时，优先选择贴合年代、配器的曲目。
    pub fn track_bonus(&self, name: &str) -> f64 {
        let setting = format!("{} {} {}", self.era, self.genre, self.style);
        let palette = self.palette.to_lowercase();
        let name = name.to_lowercase();
        let mut score = 0.0;
        for word in [
            "古筝", "古琴", "笛", "琵琶", "钢琴", "弦乐", "吉他", "电子", "摇滚", "鼓", "交响",
            "管弦", "低频", "脉冲", "piano", "ambient",
        ] {
            if palette.contains(word) && name.contains(word) {
                score += 0.42;
            }
        }
        for family in [
            &["古装", "古风", "仙侠", "武侠", "国风", "古筝", "古琴"][..],
            &["民国", "年代", "怀旧", "复古"],
            &["科幻", "赛博", "机甲", "未来", "电子"],
            &["都市", "职场", "现代"],
        ] {
            if family.iter().any(|v| setting.contains(v)) && family.iter().any(|v| name.contains(v))
            {
                score += 0.32;
            }
        }
        f64::min(score, 0.8)
    }

    /// 优先使用仍然存在且有序的字幕锚点；无字幕时优先绑定真实视频场次跨度（`cloud_ref.scene_position` / 片段标签 / 场次标记）；
    /// 只有完全缺失场次信息时才退回万分比估算并吸附到最近的镜头切点。
    pub fn anchors<'a>(&'a self, p: &ProjectFile) -> Vec<(u64, &'a ScriptScene)> {
        let total = p.total_duration_ms();
        if self.scenes.is_empty() || total == 0 {
            return vec![];
        }
        let has_valid_subtitle_anchor = self.scenes.iter().any(|scene| {
            scene.cue_id.as_ref().is_some_and(|id| {
                p.subtitles
                    .iter()
                    .any(|s| s.cue_id == *id && s.start_ms < total)
            })
        });
        if !has_valid_subtitle_anchor {
            let real_spans = video_scene_spans(p);
            if real_spans.len() >= 2 {
                let mut v1_cuts: Vec<u64> = Vec::new();
                if let Some(vt) = p.primary_video_track() {
                    for c in &vt.clips {
                        v1_cuts.push(c.start_ms);
                        v1_cuts.push(c.end_ms());
                    }
                }
                v1_cuts.sort_unstable();
                v1_cuts.dedup();

                let non_silence: Vec<&ScriptScene> = self
                    .scenes
                    .iter()
                    .filter(|s| s.direction.as_ref().is_none_or(|d| d.music_profile != "silence"))
                    .collect();
                let n = non_silence.len();
                let m = real_spans.len();
                if n > 0 {
                    let mut span_by_title: Vec<(u64, u64)> = Vec::with_capacity(n);
                    for (k, sc) in non_silence.iter().enumerate() {
                        let span = sc
                            .scene_position
                            .and_then(|pos| real_spans.iter().find(|v| v.0 == pos))
                            .copied()
                            .unwrap_or_else(|| {
                                let idx = if n == m {
                                    k
                                } else if n <= 1 {
                                    0
                                } else {
                                    (k * (m - 1) + (n - 1) / 2) / (n - 1)
                                };
                                real_spans[idx.min(m - 1)]
                            });
                        span_by_title.push((span.1, span.2));
                    }

                    let mut out: Vec<(u64, &'a ScriptScene)> = Vec::new();
                    let mut ns_cursor = 0usize;
                    let mut last_span: Option<(u64, u64)> = None;
                    for sc in &self.scenes {
                        let is_silence = sc
                            .direction
                            .as_ref()
                            .is_some_and(|d| d.music_profile == "silence");
                        if !is_silence {
                            let (s_ms, e_ms) = span_by_title[ns_cursor];
                            ns_cursor += 1;
                            last_span = Some((s_ms, e_ms));
                            let mut at = s_ms;
                            if out.is_empty() {
                                at = 0;
                            } else if let Some(&(prev_t, _)) = out.last() {
                                if at <= prev_t {
                                    continue;
                                }
                            }
                            out.push((at, sc));
                        } else if let Some((prev_s, prev_e)) = last_span {
                            let min_cut = prev_s.saturating_add(prev_e.saturating_sub(prev_s) / 2);
                            let tail_cut = v1_cuts
                                .iter()
                                .copied()
                                .filter(|&cut| {
                                    cut > min_cut
                                        && cut < prev_e
                                        && (4_000..=15_000).contains(&prev_e.saturating_sub(cut))
                                })
                                .min_by_key(|&cut| prev_e.saturating_sub(cut).abs_diff(10_000));
                            let at = tail_cut.unwrap_or_else(|| {
                                prev_e
                                    .saturating_sub(8_000)
                                    .max(prev_s.saturating_add(prev_e.saturating_sub(prev_s) * 2 / 3))
                            });
                            if at < prev_e && out.last().is_none_or(|&(prev_t, _)| at > prev_t) {
                                out.push((at, sc));
                            }
                        }
                    }
                    if !out.is_empty() {
                        return out;
                    }
                }
            }

            // 无字幕且无真实场次元数据：退回万分比估算，但把非零锚点吸附到最近镜头切点。
            let mut v1_cuts: Vec<u64> = Vec::new();
            if let Some(vt) = p.primary_video_track() {
                for c in &vt.clips {
                    v1_cuts.push(c.start_ms);
                    v1_cuts.push(c.end_ms());
                }
            }
            v1_cuts.sort_unstable();
            v1_cuts.dedup();
            let mut out = vec![(0, &self.scenes[0])];
            for sc in &self.scenes[1..] {
                let raw = total.saturating_mul(sc.position) / 10_000;
                let snapped = v1_cuts
                    .iter()
                    .copied()
                    .filter(|&c| c > 0 && c < total)
                    .min_by_key(|&c| c.abs_diff(raw))
                    .filter(|&c| c.abs_diff(raw) <= 4_000)
                    .unwrap_or(raw);
                if snapped < total && out.last().is_some_and(|&(last, _)| snapped > last) {
                    out.push((snapped, sc));
                }
            }
            return out;
        }

        let mut out = vec![(0, &self.scenes[0])];
        let mut prev = 0;
        let mut start = 0;
        for i in 1..=self.scenes.len() {
            let (end, pos) = if let Some(scene) = self.scenes.get(i) {
                let Some(cue) = scene
                    .cue_id
                    .as_ref()
                    .and_then(|id| p.subtitles.iter().find(|s| s.cue_id == *id))
                    .filter(|s| s.start_ms > start && s.start_ms < total)
                else {
                    continue;
                };
                (cue.start_ms, scene.position)
            } else {
                (total, 10000)
            };
            let base = self.scenes[prev].position;
            for s in &self.scenes[prev + 1..i] {
                let t = start
                    + (end - start).saturating_mul(s.position.saturating_sub(base))
                        / pos.saturating_sub(base).max(1);
                if t < end && out.last().is_some_and(|(last, _)| t > *last) {
                    out.push((t, s));
                }
            }
            if i < self.scenes.len() {
                out.push((end, &self.scenes[i]));
            }
            prev = i;
            start = end;
        }
        out
    }

    pub fn scene_at<'a>(&'a self, p: &ProjectFile, t: u64) -> Option<&'a ScriptScene> {
        self.anchors(p)
            .into_iter()
            .rev()
            .find(|(at, _)| *at <= t)
            .map(|(_, s)| s)
    }
}

pub fn current(p: &ProjectFile) -> Option<&ScriptContext> {
    p.script_context.as_ref().filter(|ctx| ctx.is_codex())
}

/// 精剪只取得整集摘要及当前窗口的场次。题材与表演提示不是视频证据，也不是删改授权。
pub fn editing_context(p: &ProjectFile, start: u64, end: u64) -> Option<Value> {
    let ctx = current(p)?;
    let anchors = ctx.anchors(p);
    let mut scenes = Vec::new();
    for (i, &(a, scene)) in anchors.iter().enumerate() {
        let b = anchors.get(i + 1).map_or(p.total_duration_ms(), |v| v.0);
        if b <= start || a >= end {
            continue;
        }
        let d = scene.direction.as_ref()?;
        let aligned = scene.cue_id.as_ref().is_some_and(|id| {
            p.subtitles
                .iter()
                .any(|s| &s.cue_id == id && s.start_ms == a)
        });
        scenes.push(json!({
            "start_ms":a.max(start), "end_ms":b.min(end), "anchor": if aligned { "subtitle" } else { "estimate" },
            "title":scene.title, "emotion":scene.mood, "beat":d.beat, "character_intent":d.intent,
            "pace":d.pace, "preserve_pause":d.preserve_pause, "edit_hint":d.edit_hint
        }));
    }
    Some(json!({
        "story":{"genre":ctx.genre, "era":ctx.era, "style":ctx.style, "synopsis":ctx.synopsis,
            "characters":ctx.characters, "tone":ctx.tone, "episode_arc":ctx.episode_arc, "pace":ctx.pace},
        "scenes":scenes
    }))
}

pub fn score_plan_from_script(p: &ProjectFile, context: &ScriptContext) -> Option<super::model::ScorePlan> {
    let total = p.total_duration_ms();
    if total == 0 || context.scenes.is_empty() {
        return None;
    }
    // 复用整集反过度静音纠偏与配乐密度规划器，避免仅因脚本大量标 silence 就落盘空配乐方案。
    let mut shadow = p.clone();
    shadow.script_context = Some(context.clone());
    let density = super::story_music::MusicDensity::resolve(
        None,
        p.audio_mix.music_density.as_deref(),
        Some(context),
    );
    super::story_music::build_score_plan_from_episode(&shadow, density)
}

pub fn apply_initial(
    p: &mut ProjectFile,
    context: ScriptContext,
    pack_code: Option<&str>,
) -> Result<(), EditorError> {
    context.validate()?;
    let mut packaging = p.packaging.clone();
    if let Some(code) = pack_code {
        packaging.pack_code = code.to_owned();
        packaging.validate()?;
    }
    if p.score_plan.is_none() {
        p.score_plan = score_plan_from_script(p, &context);
    }
    if p.project_score.is_none() {
        p.project_score = Some(super::model::ProjectScore {
            revision: 1,
            source: "auto".to_string(),
            profile: Some(super::model::ScoreProfile {
                era: context.era.chars().take(48).collect(),
                genre: context.genre.chars().take(64).collect(),
                style: context.style.chars().take(80).collect(),
                tone: context.tone.chars().take(80).collect(),
                palette: context.palette.chars().take(200).collect(),
            }),
        });
    }
    p.script_context = Some(context);
    p.packaging = packaging;
    infer_flashback_effects_from_script_context(p);
    Ok(())
}

pub fn apply(
    p: &mut ProjectFile,
    context: ScriptContext,
    pack_code: Option<&str>,
) -> Result<(), EditorError> {
    context.validate()?;
    let mut packaging = p.packaging.clone();
    if let Some(code) = pack_code {
        packaging.pack_code = code.to_owned();
        packaging.validate()?;
    }
    push_project_snapshot(p, "应用剧本分析");
    if p.score_plan.is_none() {
        p.score_plan = score_plan_from_script(p, &context);
    }
    if p.project_score.is_none() {
        p.project_score = Some(super::model::ProjectScore {
            revision: 1,
            source: "auto".to_string(),
            profile: Some(super::model::ScoreProfile {
                era: context.era.chars().take(48).collect(),
                genre: context.genre.chars().take(64).collect(),
                style: context.style.chars().take(80).collect(),
                tone: context.tone.chars().take(80).collect(),
                palette: context.palette.chars().take(200).collect(),
            }),
        });
    }
    p.script_context = Some(context);
    p.packaging = packaging;
    infer_flashback_effects_from_script_context(p);
    p.revision = p.revision.saturating_add(1);
    p.touch();
    Ok(())
}

fn is_flashback_script_scene(scene: &ScriptScene) -> bool {
    const KEYS: [&str; 6] = ["回忆", "闪回", "往事", "前尘", "梦境", "梦中"];
    let mut parts = vec![
        scene.title.as_str(),
        scene.mood.as_str(),
        scene.location.as_deref().unwrap_or(""),
    ];
    if let Some(dir) = scene.direction.as_ref() {
        parts.push(dir.beat.as_str());
        parts.push(dir.edit_hint.as_str());
    }
    parts.into_iter().any(|txt| KEYS.iter().any(|k| txt.contains(k)))
}

/// 当云端尚未下发 flashback_plan 时，根据 script_context.scenes 兜底推断回忆区间与闪白/黑场转场。
pub fn infer_flashback_effects_from_script_context(p: &mut ProjectFile) -> usize {
    let Some(ctx) = p.script_context.as_ref().cloned() else {
        return 0;
    };
    if ctx.scenes.is_empty() {
        return 0;
    }
    let total_ms = p.total_duration_ms();
    if total_ms == 0 {
        return 0;
    }
    let has_any_fb = p
        .primary_video_track()
        .is_some_and(|t| t.clips.iter().any(|c| c.visual_effect.as_deref() == Some("flashback")));
    if has_any_fb {
        return 0;
    }

    let scene_spans = video_scene_spans(p);
    let mut fb_ranges: Vec<(u64, u64)> = Vec::new();
    for (idx, sc) in ctx.scenes.iter().enumerate() {
        if !is_flashback_script_scene(sc) {
            continue;
        }
        let range = if let Some(sp) = sc.scene_position {
            scene_spans
                .iter()
                .find(|&&(s_pos, _, _)| s_pos == sp)
                .map(|&(_, s, e)| (s, e))
        } else {
            None
        }
        .unwrap_or_else(|| {
            let s = ((total_ms as f64) * (sc.position.min(10_000) as f64) / 10_000.0).round() as u64;
            let next_pos = ctx
                .scenes
                .get(idx + 1)
                .map(|n| n.position.min(10_000))
                .unwrap_or(10_000);
            let e = ((total_ms as f64) * (next_pos as f64) / 10_000.0).round() as u64;
            (s, e.max(s))
        });
        if range.1.saturating_sub(range.0) >= 400 {
            fb_ranges.push(range);
        }
    }
    if fb_ranges.is_empty() {
        return 0;
    }

    let Some(vt) = p.primary_video_track_mut() else {
        return 0;
    };
    let mut tagged = 0usize;
    let mut prev_ends_fb = false;
    for i in 0..vt.clips.len() {
        let cs = vt.clips[i].start_ms;
        let ce = vt.clips[i].end_ms();
        let dur = vt.clips[i].duration_ms;
        let min_dur = if i > 0 {
            vt.clips[i - 1].duration_ms.min(dur)
        } else {
            dur
        };
        let mut local_spans: Vec<super::model::FlashbackSpan> = Vec::new();
        for &(fs, fe) in &fb_ranges {
            let s = fs.max(cs);
            let e = fe.min(ce);
            if e.saturating_sub(s) >= 400 {
                let ls = s - cs;
                let le = e - cs;
                let starts_head = ls <= 120;
                let ends_tail = le >= dur.saturating_sub(200);
                local_spans.push(super::model::FlashbackSpan {
                    start_ms: ls,
                    end_ms: le,
                    flash_in_ms: if starts_head && i > 0 && !prev_ends_fb && min_dur >= 1200 {
                        0
                    } else {
                        300.min((le - ls) / 2)
                    },
                    flash_out_ms: if ends_tail { 0 } else { 200.min((le - ls) / 2) },
                });
            }
        }
        if !local_spans.is_empty() {
            tagged += 1;
            let covered: u64 = local_spans.iter().map(|sp| sp.end_ms - sp.start_ms).sum();
            let starts_head = local_spans[0].start_ms <= 120;
            let ends_tail = local_spans
                .last()
                .is_some_and(|sp| sp.end_ms >= dur.saturating_sub(200));
            if starts_head && i > 0 && !prev_ends_fb && min_dur >= 1200 {
                vt.clips[i].transition = Some("fadewhite".to_string());
                vt.clips[i].transition_duration_ms = Some(300);
            }
            vt.clips[i].visual_effect = Some("flashback".to_string());
            if covered.saturating_mul(100) >= dur.saturating_mul(92) && i > 0 {
                vt.clips[i].flashback_spans = None;
            } else {
                vt.clips[i].flashback_spans = Some(local_spans);
            }
            prev_ends_fb = ends_tail;
        } else {
            if prev_ends_fb && i > 0 && min_dur >= 1200 && vt.clips[i].transition.is_none() {
                vt.clips[i].transition = Some("fadewhite".to_string());
                vt.clips[i].transition_duration_ms = Some(200);
            }
            prev_ends_fb = false;
        }
    }
    tagged
}

/// 从片段或标记标题解析 0-based 场次号：支持 `第N场`、`#N-`、`scN`/`sceneN`/`sN_`/`sN-`。
pub fn parse_scene_number_from_label(label: &str) -> Option<i64> {
    let trimmed = label.trim();
    if trimmed.is_empty() {
        return None;
    }
    let digits_at = |s: &str| -> Option<(i64, usize)> {
        let len = s.bytes().take_while(|b| b.is_ascii_digit()).count();
        if len == 0 {
            return None;
        }
        let n = s[..len].parse::<i64>().ok()?;
        (n >= 1 && n <= 999).then_some((n - 1, len))
    };
    if let Some(pos) = trimmed.find('第') {
        let rest = &trimmed[pos + '第'.len_utf8()..];
        let trimmed_rest = rest.trim_start();
        if let Some((idx, dlen)) = digits_at(trimmed_rest) {
            if trimmed_rest[dlen..].trim_start().starts_with('场') {
                return Some(idx);
            }
        }
    }
    if let Some(pos) = trimmed.find('#') {
        let rest = &trimmed[pos + 1..];
        if let Some((idx, dlen)) = digits_at(rest) {
            if rest[dlen..].starts_with('-') {
                return Some(idx);
            }
        }
    }
    let lower = trimmed.to_ascii_lowercase();
    for prefix in ["scene", "sc", "s"] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            let rest = rest.trim_start_matches([' ', '-', '_']);
            if let Some((idx, dlen)) = digits_at(rest) {
                let tail = &rest[dlen..];
                if prefix != "s"
                    || tail.is_empty()
                    || tail.starts_with(['_', '-', ' ', ':'])
                {
                    return Some(idx);
                }
            }
        }
    }
    None
}

/// 从 V1 真实片段元数据、标签或场次标记提取连续有序的场次时间跨度 `(scene_position, start_ms, end_ms)`。
pub fn video_scene_spans(p: &ProjectFile) -> Vec<(i64, u64, u64)> {
    let total = p.total_duration_ms();
    let Some(vt) = p.primary_video_track() else {
        return vec![];
    };
    if vt.clips.is_empty() || total == 0 {
        return vec![];
    }
    let mut clips = vt.clips.clone();
    clips.sort_by_key(|c| (c.start_ms, c.clip_id.clone()));

    let group_contiguous = |keys: &[Option<i64>]| -> Vec<(i64, u64, u64)> {
        let mut out: Vec<(i64, u64, u64)> = Vec::new();
        for (clip, key_opt) in clips.iter().zip(keys.iter()) {
            let Some(pos) = *key_opt else { continue };
            let s = clip.start_ms;
            let e = clip.end_ms().min(total);
            if e <= s {
                continue;
            }
            if let Some(last) = out.last_mut().filter(|last| last.0 == pos) {
                last.2 = last.2.max(e);
            } else {
                out.push((pos, s, e));
            }
        }
        out
    };

    // 1. 优先使用 cloud_ref.scene_position（完整绑定云端分镜真实场次）
    if clips.iter().any(|c| c.cloud_ref.is_some()) {
        let keys: Vec<Option<i64>> = clips
            .iter()
            .map(|c| c.cloud_ref.as_ref().map(|r| r.scene_position))
            .collect();
        let spans = group_contiguous(&keys);
        if spans.len() >= 2 {
            return spans;
        }
    }

    // 2. 其次解析 V1 片段标签中的 `第N场` / `#N-` / `scN`
    let label_keys: Vec<Option<i64>> = clips
        .iter()
        .map(|c| parse_scene_number_from_label(&c.label))
        .collect();
    let label_spans = group_contiguous(&label_keys);
    if label_spans.len() >= 2 {
        return label_spans;
    }

    // 3. 最后从时间轴标记中的 `第N场` 推算场次边界
    let mut marker_pts: Vec<(u64, i64)> = p
        .markers
        .iter()
        .filter_map(|m| {
            let idx = parse_scene_number_from_label(&m.label)?;
            (m.at_ms < total).then_some((m.at_ms, idx))
        })
        .collect();
    marker_pts.sort_by_key(|&(t, _)| t);
    marker_pts.dedup_by_key(|v| v.0);
    if marker_pts.len() >= 2 {
        let mut out = Vec::new();
        for (i, &(s, idx)) in marker_pts.iter().enumerate() {
            let e = marker_pts.get(i + 1).map_or(total, |v| v.0);
            if e > s {
                out.push((idx, s, e));
            }
        }
        if out.len() >= 2 {
            return out;
        }
    }

    vec![]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::editor_core::model::{init_project_from_media, CloudClipRef, MediaAsset, Track, TrackClip};

    fn scene(title: &str, position: u64, profile: &str, intensity: u8) -> ScriptScene {
        ScriptScene {
            title: title.into(),
            mood: "情绪".into(),
            position,
            cue_id: None,
            scene_position: None,
            location: None,
            time_of_day: None,
            direction: Some(SceneDirection {
                beat: "节拍".into(),
                intent: "意图".into(),
                pace: "natural".into(),
                edit_hint: "提示".into(),
                preserve_pause: profile == "silence",
                music_profile: profile.into(),
                intensity,
                music_reason: "理由".into(),
                ..Default::default()
            }),
        }
    }

    #[test]
    fn real_video_scene_spans_prevent_drift_and_place_silence_on_tail_clip() {
        let mut p = init_project_from_media(
            None,
            MediaAsset {
                media_id: "m1".into(),
                path: "ep1.mp4".into(),
                duration_ms: 436_840,
                width: 854,
                height: 480,
                fps: 24.0,
                has_audio: true,
                size_bytes: 0,
                sha256_prefix: "a".into(),
                preview: None,
            },
        );
        // 模拟真实不等长场次（第5场结尾 V16 为 316630..328670 = 12.04s 短尾镜头）
        let spec: &[(i64, u64, u64)] = &[
            (0, 0, 62_130),
            (1, 62_130, 156_290),
            (2, 156_290, 217_420),
            (3, 217_420, 278_550),
            (4, 278_550, 316_630),
            (4, 316_630, 328_670),
            (5, 328_670, 407_800),
            (6, 407_800, 436_840),
        ];
        let clips = spec
            .iter()
            .enumerate()
            .map(|(i, &(sp, s, e))| TrackClip {
                clip_id: format!("c{i}"),
                media_id: "m1".into(),
                label: format!("片段{}", i + 1),
                start_ms: s,
                duration_ms: e - s,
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
                    episode_id: 1,
                    episode_number: 1,
                    draft_id: format!("d{i}"),
                    take_id: format!("t{i}"),
                    media_id: None,
                    scene_position: sp,
                    position: i as i64,
                    sha256: None,
                    ..Default::default()
                }),
                transition: None,
                transition_duration_ms: None,
                visual_effect: None,
                flashback_spans: None,
            })
            .collect();
        p.tracks = vec![Track {
            track_id: "v1".into(),
            kind: "video".into(),
            name: "V1".into(),
            locked: false,
            muted: false,
            volume: 1.0,
            clips,
        }];
        let ctx = ScriptContext {
            source_name: "ep1".into(),
            analysis_source: "codex".into(),
            episode_arc: "arc".into(),
            edit_genre: "action".into(),
            recommended_pack: "gufeng_ink".into(),
            genre: "古装".into(),
            era: "北境".into(),
            style: "写实".into(),
            tone: "肃杀".into(),
            palette: "古琴".into(),
            synopsis: "syn".into(),
            pace: "natural".into(),
            characters: vec!["陆衡".into()],
            cast: vec![],
            scenes: vec![
                scene("1-1 校场", 0, "vigilance", 55),
                scene("1-2 泥坯房", 1400, "standoff", 70),
                scene("1-3 松林", 3000, "ambush", 82),
                scene("1-4 获罪证", 4400, "suspense", 65),
                scene("1-5 斩王屠", 5800, "reversal", 92),
                scene("1-5尾 铜锣留白", 6800, "silence", 0),
                scene("1-6 分肉", 7300, "resolve", 72),
                scene("1-7 敌袭", 8800, "chase", 86),
            ],
        };
        let anchors = ctx.anchors(&p);
        assert_eq!(anchors.len(), 8);
        assert_eq!(anchors[0].0, 0);
        assert_eq!(anchors[1].0, 62_130);
        assert_eq!(anchors[2].0, 156_290);
        assert_eq!(anchors[3].0, 217_420);
        assert_eq!(anchors[4].0, 278_550);
        assert_eq!(anchors[5].0, 316_630);
        assert_eq!(anchors[5].1.title, "1-5尾 铜锣留白");
        assert_eq!(anchors[6].0, 328_670);
        assert_eq!(anchors[7].0, 407_800);
        assert_eq!(parse_scene_number_from_label("第5场 · 片段1"), Some(4));
        assert_eq!(parse_scene_number_from_label("#3-2"), Some(2));
        assert_eq!(parse_scene_number_from_label("sc04_cut"), Some(3));
    }

    #[test]
    fn cloud_analysis_source_validates_applies_and_powers_current_context() {
        let mut p = init_project_from_media(
            None,
            MediaAsset {
                media_id: "m1".into(),
                path: "/tmp/a.mp4".into(),
                duration_ms: 15_000,
                width: 1080,
                height: 1920,
                fps: 24.0,
                has_audio: true,
                size_bytes: 100,
                sha256_prefix: "abc".into(),
                preview: None,
            },
        );
        let mut ctx = ScriptContext {
            source_name: "ep1.txt".into(),
            analysis_source: "cloud".into(),
            episode_arc: "首集立人设".into(),
            edit_genre: "drama".into(),
            recommended_pack: "gufeng_ink".into(),
            genre: "古装".into(),
            era: "北境".into(),
            style: "写实".into(),
            tone: "肃杀".into(),
            palette: "古琴".into(),
            synopsis: "简介".into(),
            pace: "natural".into(),
            characters: vec!["陆衡".into()],
            cast: vec![],
            scenes: vec![scene("1-1 开场", 0, "vigilance", 55)],
        };
        assert!(ctx.is_codex());
        apply(&mut p, ctx.clone(), Some("gufeng_ink")).unwrap();
        assert!(current(&p).is_some());
        assert_eq!(current(&p).unwrap().characters, vec!["陆衡"]);

        ctx.analysis_source = "legacy".into();
        assert!(!ctx.is_codex());
        assert!(ctx.validate().is_err());
    }
}
