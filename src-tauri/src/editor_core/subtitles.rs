//! 零外部模型依赖的自动台词字幕生成与 WebRTC-VAD 对齐引擎。
//!
//! 优先级：
//! 1. 云端 `/api/v1/drama/episodes/{episode_id}/subtitle-cues`（结构化分镜台词）
//! 2. 回退 `/api/v1/drama/episodes/{episode_id}/video-drafts` 或本地 drafts JSON 解析 `current_version.prompt`
//! 3. 可选使用 `dialogue::scan`（WebRTC-VAD 16kHz）做局部语音活动对齐，失败自动 fail-open 保留规划时码。

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use url::Url;

use super::cloud::{
    huimeng_json_request_sync, is_same_origin, resolve_huimeng_auth, HuimengAuthKind,
    ResolvedHuimengAuth,
};
use super::dialogue;
use super::ffmpeg::{detect_typo_in_text, resolve_ffmpeg_tools, FfmpegTools};
use super::model::{push_project_snapshot, stable_uuid, ProjectFile, SubtitleCue};
use super::model::EditorError;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LocalSubtitleCue {
    pub start_ms: u64,
    pub end_ms: u64,
    pub text: String,
    #[serde(default = "default_role")]
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speaker: Option<String>,
    #[serde(default = "default_source")]
    pub source: String,
}

fn default_role() -> String {
    "dialogue".to_string()
}

fn default_source() -> String {
    "planned".to_string()
}

#[derive(Debug, Clone, Default)]
pub struct DraftCueEntry {
    pub draft_id: String,
    pub duration_ms: u64,
    pub cues: Vec<LocalSubtitleCue>,
}

#[derive(Debug, Clone, Default)]
pub struct DraftCueBundle {
    pub by_draft_id: HashMap<String, DraftCueEntry>,
    pub ordered: Vec<DraftCueEntry>,
}

impl DraftCueBundle {
    pub fn is_empty(&self) -> bool {
        self.ordered.is_empty() && self.by_draft_id.is_empty()
    }

    pub fn merge_from(&mut self, other: DraftCueBundle) {
        for entry in other.ordered {
            if !entry.draft_id.is_empty() {
                self.by_draft_id.insert(entry.draft_id.clone(), entry.clone());
            }
            self.ordered.push(entry);
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct AutoSubtitleOptions {
    pub drafts_json_path: Option<PathBuf>,
    pub drafts_json_content: Option<String>,
    pub glossary_terms: Vec<String>,
    pub enable_vad: bool,
    pub replace: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct AutoSubtitleReport {
    pub source: String,
    pub subtitle_count: usize,
    pub vad_aligned_count: usize,
    pub planned_count: usize,
    pub typo_candidates: usize,
    pub kept_existing: bool,
}

fn is_role_prefix_keyword(prefix: &str) -> bool {
    matches!(
        prefix,
        "旁白"
            | "画外音"
            | "画外对白"
            | "系统"
            | "系统声"
            | "系统提示"
            | "字幕"
            | "内心"
            | "内心独白"
            | "内心独白（不张嘴）"
            | "独白"
            | "心声"
            | "广播"
            | "录音"
            | "对白"
            | "OS"
            | "os"
    )
}

const DELIVERY_PREFIXES: &[&str] = &[
    "内心独白（不张嘴）",
    "内心独白",
    "画外对白",
    "画外音",
    "系统声",
    "旁白",
    "广播",
    "录音",
    "对白",
];

fn strip_delivery_prefix(raw: &str) -> (Option<&'static str>, &str) {
    let trimmed = raw.trim_start();
    for &tag in DELIVERY_PREFIXES {
        if let Some(rest) = trimmed.strip_prefix(tag) {
            if let Some(first) = rest.chars().next() {
                if first.is_whitespace() {
                    return (Some(tag), rest.trim_start());
                }
            }
        }
    }
    (None, trimmed)
}

fn contains_monologue_marker(text: &str) -> bool {
    ["现场人物听不到", "内心独白", "心理独白", "心声"]
        .iter()
        .any(|m| text.contains(m))
}

fn is_narration_tag(tag: &str) -> bool {
    matches!(tag, "旁白" | "系统声" | "系统提示" | "系统" | "广播" | "画外音")
}

fn strip_stage_brackets(input: &str) -> (String, bool) {
    let mut s = input.to_string();
    let mut removed = false;
    for _ in 0..8 {
        let mut out = String::with_capacity(s.len());
        let mut changed = false;
        let mut chars = s.chars().peekable();
        while let Some(c) = chars.next() {
            let closer = match c {
                '（' => Some('）'),
                '(' => Some(')'),
                '〔' => Some('〕'),
                _ => None,
            };
            if let Some(end_ch) = closer {
                let mut found = false;
                let mut buf = String::new();
                buf.push(c);
                for inner in chars.by_ref() {
                    buf.push(inner);
                    if inner == end_ch {
                        found = true;
                        break;
                    }
                    if inner == c {
                        // 遇到同类嵌套左括号：保留外层左括号及其中间正文，从内层重新尝试匹配闭合。
                        let keep_len = buf.len() - inner.len_utf8();
                        out.push_str(&buf[..keep_len]);
                        buf.clear();
                        buf.push(inner);
                        continue;
                    }
                }
                if found {
                    changed = true;
                    removed = true;
                } else {
                    out.push_str(&buf);
                }
            } else {
                out.push(c);
            }
        }
        s = out;
        if !changed {
            break;
        }
    }
    (s, removed)
}

fn collapse_spaces_and_punct(input: &str, removed_brackets: bool) -> String {
    let mut out = String::with_capacity(input.len());
    let mut prev_ws = false;
    for c in input.chars() {
        if c.is_whitespace() {
            if !prev_ws && !out.is_empty() {
                out.push(' ');
            }
            prev_ws = true;
        } else {
            out.push(c);
            prev_ws = false;
        }
    }
    let mut trimmed = out.trim().to_string();
    // 合并重复逗号/冒号
    let mut dedup = String::with_capacity(trimmed.len());
    let mut last_dup: Option<char> = None;
    for c in trimmed.chars() {
        let is_dup = matches!(c, '，' | ',' | '、' | '；' | ';' | '：' | ':');
        if is_dup && last_dup == Some(c) {
            continue;
        }
        dedup.push(c);
        last_dup = if is_dup { Some(c) } else { None };
    }
    trimmed = dedup;
    let strip_leading = |c: char| -> bool {
        if removed_brackets {
            matches!(c, '，' | ',' | '、' | '；' | ';' | '：' | ':' | '。' | '！' | '？' | '!' | '?')
                || c.is_whitespace()
        } else {
            matches!(c, '，' | ',' | '、' | '；' | ';' | '：' | ':') || c.is_whitespace()
        }
    };
    trimmed.trim_start_matches(strip_leading).trim().to_string()
}

fn infer_role(kind_hint: Option<&str>, raw_text: &str) -> &'static str {
    if let Some(k) = kind_hint {
        let lk = k.trim().to_ascii_lowercase();
        if matches!(lk.as_str(), "monologue" | "inner_os" | "inner_monologue" | "os" | "thought") {
            return "monologue";
        }
        if matches!(lk.as_str(), "narration" | "voiceover" | "vo" | "system" | "caption") {
            return "narration";
        }
    }
    let (delivery_tag, after_delivery) = strip_delivery_prefix(raw_text);
    if let Some(tag) = delivery_tag {
        if contains_monologue_marker(tag) {
            return "monologue";
        }
    }
    let t = raw_text.trim_start();
    if ["（内心", "（心声", "（独白", "（OS", "(内心", "(心声", "(独白", "(OS", "(os", "【心声】", "【独白】", "【内心】"]
        .iter()
        .any(|p| t.starts_with(p))
        || contains_monologue_marker(raw_text)
    {
        return "monologue";
    }
    if let Some(tag) = delivery_tag {
        if is_narration_tag(tag) {
            return "narration";
        }
    }
    for prefix in [
        "内心独白（不张嘴）：",
        "内心独白（不张嘴）:",
        "内心独白：",
        "内心独白:",
        "独白：",
        "独白:",
        "心声：",
        "心声:",
    ] {
        if after_delivery.starts_with(prefix) {
            return "monologue";
        }
    }
    if [
        "【旁白】", "【系统】", "【字幕】", "【画外音】", "[旁白]", "[系统]",
        "旁白：", "旁白:", "系统提示：", "系统提示:", "系统声：", "系统声:", "广播：", "广播:",
    ]
    .iter()
    .any(|p| t.starts_with(p))
    {
        "narration"
    } else {
        "dialogue"
    }
}

fn strip_speaker_prefix(raw: &str, strip_role_tags: bool) -> (&str, Option<String>) {
    let (_, trimmed) = strip_delivery_prefix(raw);
    let trimmed = trimmed.trim();
    let sep_pos = trimmed
        .char_indices()
        .find(|(_, c)| *c == '：' || *c == ':')
        .map(|(i, c)| (i, c.len_utf8()));
    let Some((idx, sep_len)) = sep_pos else {
        return (trimmed, None);
    };
    let prefix = trimmed[..idx].trim();
    let rest = trimmed[idx + sep_len..].trim();
    let p_chars = prefix.chars().count();
    let bad = prefix.chars().any(|c| {
        c.is_whitespace()
            || matches!(
                c,
                '，' | '。' | '！' | '？' | '；' | '、' | '〔' | '〕' | '【' | '】' | '[' | ']'
            )
    });
    if p_chars == 0 || p_chars > 12 || rest.is_empty() || bad {
        return (trimmed, None);
    }
    if is_role_prefix_keyword(prefix) {
        return if strip_role_tags {
            (rest, None)
        } else {
            (trimmed, None)
        };
    }
    if prefix.contains(['（', '）', '(', ')']) {
        return (trimmed, None);
    }
    (rest, Some(prefix.to_string()))
}

fn strip_trailing_subtitle_period(text: &str) -> String {
    let mut s = text.trim_end().to_string();
    if s.ends_with("。”") {
        s.truncate(s.len() - "。”".len());
        s.push('”');
    } else if s.ends_with("。」") {
        s.truncate(s.len() - "。」".len());
        s.push('」');
    } else if s.ends_with('。') && !s.ends_with("。。") {
        s.pop();
    }
    s
}

fn detect_tail_black_start_ms(
    tools: &FfmpegTools,
    path: &Path,
    src_in: u64,
    src_used: u64,
) -> Option<u64> {
    if src_used < 600 || !path.is_file() {
        return None;
    }
    let tail_window_ms = src_used.min(2_500);
    let seek_ms = src_in.saturating_add(src_used.saturating_sub(tail_window_ms));
    let mut cmd = super::ffmpeg::make_command(&tools.ffmpeg_bin);
    cmd.args([
        "-hide_banner",
        "-nostats",
        "-ss",
        &format!("{:.3}", seek_ms as f64 / 1000.0),
        "-t",
        &format!("{:.3}", tail_window_ms as f64 / 1000.0),
        "-i",
    ])
    .arg(dunce::simplified(path))
    .args(["-vf", "blackdetect=d=0.2:pix_th=0.08", "-an", "-f", "null", "-"]);
    let out = cmd.output().ok()?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    let tail_s = tail_window_ms as f64 / 1000.0;
    let mut last_black: Option<u64> = None;
    for line in stderr.lines() {
        let Some(rest) = line.split("black_start:").nth(1) else {
            continue;
        };
        let start_s = rest.split_whitespace().next()?.parse::<f64>().ok()?;
        let end_s = line
            .split("black_end:")
            .nth(1)
            .and_then(|s| s.split_whitespace().next())
            .and_then(|s| s.parse::<f64>().ok())?;
        if end_s >= tail_s - 0.12 {
            let rel_ms = src_used
                .saturating_sub(tail_window_ms)
                .saturating_add((start_s.max(0.0) * 1000.0).round() as u64);
            last_black = Some(rel_ms);
        }
    }
    last_black
}

/// 清洗台词文本，返回 `(正文, role, speaker)`。
pub fn clean_dialogue_text(raw: &str) -> (String, &'static str, Option<String>) {
    let role = infer_role(None, raw);
    let (without_speaker, speaker) = strip_speaker_prefix(raw, false);
    let (stripped, removed) = strip_stage_brackets(without_speaker);
    let text = strip_trailing_subtitle_period(&collapse_spaces_and_punct(&stripped, removed));
    (text, role, speaker)
}

fn visible_char_count(text: &str) -> usize {
    text.chars()
        .filter(|c| {
            !c.is_whitespace()
                && !"，。！？、；：…—,.!?;:-\"'“”‘’()（）【】[]《》〔〕".contains(*c)
        })
        .count()
}

fn parse_shot_duration_ms(line: &str) -> Option<(u64, u64)> {
    let trimmed = line.trim();
    let rest = trimmed
        .strip_prefix("时长：")
        .or_else(|| trimmed.strip_prefix("时长:"))?
        .trim();
    let rest = rest.split('秒').next()?.trim();
    let (lhs, rhs) = rest
        .split_once('–')
        .or_else(|| rest.split_once('—'))
        .or_else(|| rest.split_once('～'))
        .or_else(|| rest.split_once('~'))
        .or_else(|| rest.split_once('-'))?;
    let s = lhs.trim().parse::<f64>().ok()?;
    let e = rhs.trim().parse::<f64>().ok()?;
    if s >= 0.0 && e > s {
        Some(((s * 1000.0).round() as u64, (e * 1000.0).round() as u64))
    } else {
        None
    }
}

fn parse_dialogue_line(line: &str) -> Option<(&'static str, &str)> {
    let trimmed = line.trim();
    for (prefix, hint) in [
        ("内心独白：", "monologue"),
        ("内心独白:", "monologue"),
        ("台词：", "dialogue"),
        ("台词:", "dialogue"),
        ("独白：", "monologue"),
        ("独白:", "monologue"),
        ("心声：", "monologue"),
        ("心声:", "monologue"),
        ("旁白：", "narration"),
        ("旁白:", "narration"),
        ("画外音：", "narration"),
        ("画外音:", "narration"),
    ] {
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            let body = rest.trim();
            if !body.is_empty() {
                return Some((hint, body));
            }
        }
    }
    None
}

/// 解析分镜 v2 prompt 中的 `### 镜头 ...`、`时长：A–B秒` 与 `台词：...` 行。
pub fn parse_prompt_dialogue_cues(prompt: &str, clip_duration_ms: u64) -> Vec<LocalSubtitleCue> {
    if prompt.trim().is_empty() || clip_duration_ms == 0 {
        return Vec::new();
    }
    struct ShotBlock {
        start_ms: u64,
        end_ms: u64,
        lines: Vec<(String, String, Option<String>)>,
    }
    let mut blocks: Vec<ShotBlock> = Vec::new();
    let mut in_shot = false;
    let mut cur_start: Option<u64> = None;
    let mut cur_end: Option<u64> = None;
    let mut cur_lines: Vec<(String, String, Option<String>)> = Vec::new();

    let flush = |blocks: &mut Vec<ShotBlock>,
                 in_shot: bool,
                 cur_start: &mut Option<u64>,
                 cur_end: &mut Option<u64>,
                 cur_lines: &mut Vec<(String, String, Option<String>)>| {
        if in_shot {
            let fallback_s = blocks.last().map_or(0, |b| b.end_ms);
            let s = cur_start.unwrap_or(fallback_s);
            let e = cur_end.filter(|&v| v > s).unwrap_or(s + 3000);
            if !cur_lines.is_empty() || (cur_start.is_some() && cur_end.is_some()) {
                blocks.push(ShotBlock {
                    start_ms: s,
                    end_ms: e,
                    lines: std::mem::take(cur_lines),
                });
            }
        }
        *cur_start = None;
        *cur_end = None;
        cur_lines.clear();
    };

    for raw_line in prompt.lines() {
        let line = raw_line.trim();
        let is_header = (line.starts_with("### 镜头")
            || line.starts_with("## 镜头")
            || line.starts_with("#### 镜头")
            || line.starts_with("###镜头"))
            && line.contains("镜头");
        if is_header {
            flush(&mut blocks, in_shot, &mut cur_start, &mut cur_end, &mut cur_lines);
            in_shot = true;
            continue;
        }
        if in_shot && (line.starts_with("【段末衔接】") || line.starts_with("【画面约束】")) {
            flush(&mut blocks, in_shot, &mut cur_start, &mut cur_end, &mut cur_lines);
            in_shot = false;
            continue;
        }
        if !in_shot {
            continue;
        }
        if let Some((s, e)) = parse_shot_duration_ms(line) {
            cur_start = Some(s);
            cur_end = Some(e);
            continue;
        }
        if let Some((hint, payload)) = parse_dialogue_line(line) {
            let role = infer_role(if hint == "dialogue" { None } else { Some(hint) }, payload);
            let (without_speaker, speaker) = strip_speaker_prefix(payload, true);
            let (stripped, removed) = strip_stage_brackets(without_speaker);
            let text = strip_trailing_subtitle_period(&collapse_spaces_and_punct(&stripped, removed));
            if !text.is_empty() {
                cur_lines.push((text, role.to_string(), speaker));
            }
        }
    }
    flush(&mut blocks, in_shot, &mut cur_start, &mut cur_end, &mut cur_lines);

    if !blocks.iter().any(|b| !b.lines.is_empty()) {
        return Vec::new();
    }
    let prompt_total = blocks.iter().map(|b| b.end_ms).max().unwrap_or(0);
    let scale = if prompt_total > 0 && prompt_total.abs_diff(clip_duration_ms) > 500 {
        clip_duration_ms as f64 / prompt_total as f64
    } else {
        1.0
    };

    let mut out = Vec::new();
    for block in blocks {
        if block.lines.is_empty() {
            continue;
        }
        let bs = ((block.start_ms as f64 * scale).round() as u64).min(clip_duration_ms);
        let be = ((block.end_ms as f64 * scale).round() as u64).clamp(bs, clip_duration_ms);
        let span = be.saturating_sub(bs);
        if span < 50 {
            continue;
        }
        let weights: Vec<usize> = block
            .lines
            .iter()
            .map(|(t, _, _)| visible_char_count(t).max(1))
            .collect();
        let total_w: usize = weights.iter().sum::<usize>().max(1);
        let mut cursor = 0u64;
        let line_count = block.lines.len();
        for (idx, ((text, role, speaker), w)) in block.lines.into_iter().zip(weights).enumerate() {
            let sub = if idx + 1 == line_count {
                span.saturating_sub(cursor)
            } else {
                ((span as f64) * (w as f64) / (total_w as f64))
                    .round()
                    .clamp(0.0, span.saturating_sub(cursor) as f64) as u64
            };
            if sub >= 50 {
                out.push(LocalSubtitleCue {
                    start_ms: bs + cursor,
                    end_ms: bs + cursor + sub,
                    text,
                    role,
                    speaker,
                    source: "planned".to_string(),
                });
            }
            cursor = cursor.saturating_add(sub);
        }
    }
    out
}

/// 将规划时码字幕局部锚定到 WebRTC-VAD 语音区间，保留连续噪底保护与最小阅读时长。
pub fn align_local_cues_with_vad(
    cues: &[LocalSubtitleCue],
    voice_spans: &[(u64, u64)],
    clip_duration_ms: u64,
) -> Vec<LocalSubtitleCue> {
    if cues.is_empty() {
        return Vec::new();
    }
    let dur = clip_duration_ms.max(1);
    let mut cleaned: Vec<(u64, u64)> = Vec::new();
    let mut sorted = voice_spans.to_vec();
    sorted.sort_unstable();
    for (rs, re) in sorted {
        let s = rs.min(dur);
        let e = re.min(dur);
        if e <= s {
            continue;
        }
        if let Some(last) = cleaned.last_mut().filter(|v| s <= v.1) {
            last.1 = last.1.max(e);
        } else {
            cleaned.push((s, e));
        }
    }
    if cleaned.is_empty() {
        return cues.to_vec();
    }

    // 退化连续噪底保护：长片段语音覆盖率过高且缺少明显停顿时不覆盖规划时码。
    let total_vad: u64 = cleaned.iter().map(|(s, e)| e - s).sum();
    let max_gap = cleaned
        .windows(2)
        .map(|w| w[1].0.saturating_sub(w[0].1))
        .max()
        .unwrap_or(0);
    if dur >= 8_000 && total_vad >= (dur * 88) / 100 && max_gap <= 400 {
        return cues
            .iter()
            .map(|c| LocalSubtitleCue {
                source: "planned".to_string(),
                ..c.clone()
            })
            .collect();
    }

    #[derive(Clone)]
    struct Spec {
        p_start: u64,
        p_end: u64,
        p_dur: u64,
        p_mid: f64,
        win_lo: u64,
        win_hi: u64,
        clamp_lo: u64,
        clamp_hi: u64,
        max_cue_dur: u64,
        vis: usize,
    }

    let n = cues.len();
    let mut specs = Vec::with_capacity(n);
    for cue in cues {
        let p_start = cue.start_ms.min(dur.saturating_sub(1));
        let p_end = cue.end_ms.max(p_start + 1).min(dur);
        let p_dur = (p_end - p_start).max(1);
        let p_mid = (p_start as f64 + p_end as f64) / 2.0;
        let vis = visible_char_count(&cue.text).max(1);
        let win_pad = 650u64.max(p_dur / 4).min(900);
        let clamp_pad = 800u64.max(p_dur / 3).min(1_000);
        let max_cue_dur = ((vis as u64) * 450 + 1_200).max(p_dur + 800).max(2_200).min(dur);
        specs.push(Spec {
            p_start,
            p_end,
            p_dur,
            p_mid,
            win_lo: p_start.saturating_sub(win_pad),
            win_hi: p_end.saturating_add(win_pad).min(dur),
            clamp_lo: p_start.saturating_sub(clamp_pad),
            clamp_hi: p_end.saturating_add(clamp_pad).min(dur),
            max_cue_dur,
            vis,
        });
    }
    // 邻句边界约束
    for i in 0..n {
        if i > 0 {
            let prev_mid = specs[i - 1].p_mid as u64;
            specs[i].clamp_lo = specs[i].clamp_lo.max(prev_mid.min(specs[i].p_start));
        }
        if i + 1 < n {
            let next_mid = specs[i + 1].p_mid as u64;
            specs[i].clamp_hi = specs[i].clamp_hi.min(next_mid.max(specs[i].p_end));
        }
    }

    // Pass 1: 为每句选择最优种子 VAD 区间
    let mut seeds: Vec<Option<usize>> = Vec::with_capacity(n);
    let mut last_seed: Option<usize> = None;
    for sp in &specs {
        let mut best: Option<(u8, f64, usize)> = None;
        for (j, &(vs, ve)) in cleaned.iter().enumerate() {
            if let Some(ls) = last_seed {
                if j < ls {
                    continue;
                }
            }
            if ve <= sp.win_lo || vs >= sp.win_hi {
                continue;
            }
            let overlaps = vs < sp.p_end && ve > sp.p_start;
            let edge_gap = vs.saturating_sub(sp.p_end).max(sp.p_start.saturating_sub(ve));
            if !overlaps && edge_gap > 500 {
                continue;
            }
            let v_mid = (vs as f64 + ve as f64) / 2.0;
            let score = (if overlaps { 0 } else { 1 }, (v_mid - sp.p_mid).abs(), j);
            if best.is_none() || score < best.unwrap() {
                best = Some(score);
            }
        }
        if let Some((_, _, j)) = best {
            seeds.push(Some(j));
            last_seed = Some(j);
        } else {
            seeds.push(None);
        }
    }

    let claimed: BTreeSet<usize> = seeds.iter().copied().flatten().collect();
    let mut spans: Vec<(u64, u64, String)> = specs
        .iter()
        .zip(cues.iter())
        .map(|(sp, c)| (sp.p_start, sp.p_end, c.source.clone()))
        .collect();

    // Pass 2: 展开单句或按字数切分共享种子区间
    let mut i = 0;
    while i < n {
        let Some(seed_j) = seeds[i] else {
            i += 1;
            continue;
        };
        let mut run_end = i;
        while run_end + 1 < n && seeds[run_end + 1] == Some(seed_j) {
            run_end += 1;
        }
        if run_end > i {
            let group = &specs[i..=run_end];
            let (vs, ve) = cleaned[seed_j];
            let mut seg_s = vs.max(group.first().unwrap().clamp_lo);
            let mut seg_e = ve.min(group.last().unwrap().clamp_hi);
            if seg_e.saturating_sub(seg_s) >= 50 * (group.len() as u64) {
                let grp_cap: u64 = group.iter().map(|g| g.max_cue_dur).sum();
                let grp_mid = (group.first().unwrap().p_start as f64 + group.last().unwrap().p_end as f64) / 2.0;
                if seg_e - seg_s > grp_cap {
                    let mut sub_s = seg_s.max((grp_mid - grp_cap as f64 / 2.0).round().max(0.0) as u64);
                    let mut sub_e = sub_s + grp_cap;
                    if sub_e > seg_e {
                        sub_e = seg_e;
                        sub_s = seg_s.max(sub_e.saturating_sub(grp_cap));
                    }
                    seg_s = sub_s;
                    seg_e = sub_e;
                }
                let seg_total = seg_e - seg_s;
                let total_w: usize = group.iter().map(|g| g.vis).sum::<usize>().max(1);
                let mut cur = 0u64;
                for (k, g) in group.iter().enumerate() {
                    let w_dur = if k + 1 == group.len() {
                        seg_total.saturating_sub(cur)
                    } else {
                        ((seg_total as f64) * (g.vis as f64) / (total_w as f64))
                            .round()
                            .clamp(0.0, seg_total.saturating_sub(cur) as f64) as u64
                    };
                    spans[i + k] = (seg_s + cur, seg_s + cur + w_dur, "vad_aligned".to_string());
                    cur += w_dur;
                }
            }
            i = run_end + 1;
            continue;
        }

        let sp = &specs[i];
        let (mut cur_s, mut cur_e) = cleaned[seed_j];
        let expand_lo = sp.win_lo.max(sp.clamp_lo);
        let expand_hi = sp.win_hi.min(sp.clamp_hi);
        let mut left_idx: Option<usize> = seed_j.checked_sub(1);
        let mut right_idx: usize = seed_j + 1;

        loop {
            let mut left_choice: Option<(u8, u64, i64)> = None;
            let mut right_choice: Option<(u8, u64, i64)> = None;
            if let Some(li) = left_idx {
                if !claimed.contains(&li) {
                    let (ls, le) = cleaned[li];
                    let gap = cur_s.saturating_sub(le);
                    if gap <= 750 && ls >= expand_lo && cur_e.saturating_sub(ls) <= sp.max_cue_dur {
                        let in_plan = if ls.max(sp.p_start) < le.min(sp.p_end) { 0 } else { 1 };
                        let dist = (((ls + le) as f64 / 2.0) - sp.p_mid).abs() as i64;
                        left_choice = Some((in_plan, gap, dist));
                    }
                }
            }
            if right_idx < cleaned.len() && !claimed.contains(&right_idx) {
                let (rs, re) = cleaned[right_idx];
                let gap = rs.saturating_sub(cur_e);
                if gap <= 750 && re <= expand_hi && re.saturating_sub(cur_s) <= sp.max_cue_dur {
                    let in_plan = if rs.max(sp.p_start) < re.min(sp.p_end) { 0 } else { 1 };
                    let dist = (((rs + re) as f64 / 2.0) - sp.p_mid).abs() as i64;
                    right_choice = Some((in_plan, gap, dist));
                }
            }
            match (left_choice, right_choice) {
                (None, None) => break,
                (Some(lc), rc) if rc.is_none_or(|r| lc <= r) => {
                    cur_s = cleaned[left_idx.unwrap()].0;
                    left_idx = left_idx.unwrap().checked_sub(1);
                }
                _ => {
                    cur_e = cleaned[right_idx].1;
                    right_idx += 1;
                }
            }
        }

        cur_s = cur_s.max(sp.clamp_lo);
        let mut read_hi = dur.min(cur_s + 750);
        if i + 1 < n {
            let next_onset = seeds[i + 1].map_or(specs[i + 1].p_start, |j| cleaned[j].0);
            read_hi = read_hi.min(next_onset);
        }
        cur_e = cur_e.min(sp.clamp_hi.max(read_hi));
        if cur_e.saturating_sub(cur_s) > sp.max_cue_dur {
            let mut sub_s = cur_s.max((sp.p_mid - sp.max_cue_dur as f64 / 2.0).round().max(0.0) as u64);
            let mut sub_e = sub_s + sp.max_cue_dur;
            if sub_e > cur_e {
                sub_e = cur_e;
                sub_s = cur_s.max(sub_e.saturating_sub(sp.max_cue_dur));
            }
            cur_s = sub_s;
            cur_e = sub_e;
        }
        if cur_e > cur_s && cur_e - cur_s < 650 && sp.vis >= 4 {
            let mut min_hi = expand_hi;
            if i + 1 < n {
                let next_onset = seeds[i + 1].map_or(specs[i + 1].p_start, |j| cleaned[j].0);
                min_hi = min_hi.min(next_onset);
            }
            if min_hi > cur_e {
                cur_e = cur_e.max((cur_s + sp.p_dur.min(750)).min(min_hi));
            }
        }
        if cur_e.saturating_sub(cur_s) >= 50 {
            spans[i] = (cur_s, cur_e, "vad_aligned".to_string());
        }
        i += 1;
    }

    // Pass 3: 保证单调非重叠且最短 50ms
    let mut out = Vec::with_capacity(n);
    let mut prev_end = 0u64;
    for (idx, (cue, (raw_s, raw_e, src))) in cues.iter().zip(spans).enumerate() {
        let mut s = raw_s.max(prev_end).min(dur);
        let mut e = raw_e.max(s).min(dur);
        if e - s < 50 {
            e = (s + 50).min(dur);
            if e - s < 50 {
                s = e.saturating_sub(50).max(prev_end);
            }
        }
        if e > s {
            out.push(LocalSubtitleCue {
                start_ms: s,
                end_ms: e,
                text: cue.text.clone(),
                role: cue.role.clone(),
                speaker: cue.speaker.clone(),
                source: src,
            });
            prev_end = e;
        } else {
            let ps = specs[idx].p_start.max(prev_end);
            let pe = specs[idx].p_end.max(ps);
            if pe > ps {
                out.push(LocalSubtitleCue {
                    start_ms: ps,
                    end_ms: pe,
                    text: cue.text.clone(),
                    role: cue.role.clone(),
                    speaker: cue.speaker.clone(),
                    source: "planned".to_string(),
                });
                prev_end = pe;
            }
        }
    }
    out
}

/// 解析 `/episodes/{id}/subtitle-cues` 或 `/episodes/{id}/video-drafts` 两种 JSON 格式。
pub fn parse_drafts_or_subtitle_cues_json(raw: &str) -> Result<DraftCueBundle, EditorError> {
    let val: Value = serde_json::from_str(raw)
        .map_err(|e| EditorError::invalid_input(format!("台词 JSON 解析失败: {e}")))?;
    let items = val
        .get("items")
        .and_then(Value::as_array)
        .or_else(|| val.as_array())
        .ok_or_else(|| EditorError::invalid_input("台词 JSON 缺少 items 数组"))?;

    let mut bundle = DraftCueBundle::default();
    for item in items {
        let draft_id = item
            .get("draft_id")
            .or_else(|| item.get("id"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();

        // Format A: /episodes/{id}/subtitle-cues
        if let Some(cues_arr) = item.get("cues").and_then(Value::as_array) {
            let duration_ms = item.get("duration_ms").and_then(Value::as_u64).unwrap_or(0);
            let mut cues = Vec::new();
            for c in cues_arr {
                let raw_text = c.get("text").and_then(Value::as_str).unwrap_or("");
                let (clean, inferred_role, inferred_speaker) = clean_dialogue_text(raw_text);
                if clean.is_empty() {
                    continue;
                }
                let s = c.get("start_ms").and_then(Value::as_u64).unwrap_or(0);
                let e = c.get("end_ms").and_then(Value::as_u64).unwrap_or(0);
                if e <= s {
                    continue;
                }
                let role = c
                    .get("role")
                    .and_then(Value::as_str)
                    .filter(|r| matches!(*r, "dialogue" | "monologue" | "narration"))
                    .unwrap_or(inferred_role)
                    .to_string();
                let speaker = c
                    .get("speaker")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|x| !x.is_empty())
                    .map(ToString::to_string)
                    .or(inferred_speaker);
                let source = c
                    .get("source")
                    .and_then(Value::as_str)
                    .filter(|x| matches!(*x, "verified" | "vad_aligned" | "planned" | "manual"))
                    .unwrap_or("planned")
                    .to_string();
                cues.push(LocalSubtitleCue {
                    start_ms: s,
                    end_ms: e,
                    text: clean,
                    role,
                    speaker,
                    source,
                });
            }
            let entry = DraftCueEntry {
                draft_id: draft_id.clone(),
                duration_ms,
                cues,
            };
            if !draft_id.is_empty() {
                bundle.by_draft_id.insert(draft_id, entry.clone());
            }
            bundle.ordered.push(entry);
            continue;
        }

        // Format B: /episodes/{id}/video-drafts
        let ver = item
            .get("current_version")
            .or_else(|| item.get("current_input"))
            .unwrap_or(item);
        let prompt = ver.get("prompt").and_then(Value::as_str).unwrap_or("");
        let duration_ms = ver
            .get("parameters")
            .and_then(|p| p.get("duration_ms"))
            .and_then(Value::as_u64)
            .or_else(|| ver.get("creative_duration_ms").and_then(Value::as_u64))
            .unwrap_or(0);
        let cues = parse_prompt_dialogue_cues(prompt, duration_ms);
        let entry = DraftCueEntry {
            draft_id: draft_id.clone(),
            duration_ms,
            cues,
        };
        if !draft_id.is_empty() {
            bundle.by_draft_id.insert(draft_id, entry.clone());
        }
        bundle.ordered.push(entry);
    }
    Ok(bundle)
}

/// 将分镜台词 bundle 按片段顺序/draft_id 投影到工程时间轴并可选执行 VAD 声学对齐。
/// 返回 `(cues, vad_aligned_count, planned_count)`。
pub fn project_draft_cues_to_project(
    project: &ProjectFile,
    bundle: &DraftCueBundle,
    tools: Option<&FfmpegTools>,
    enable_vad: bool,
    extra_glossary: &[String],
) -> (Vec<SubtitleCue>, usize, usize) {
    let Some(vt) = project.primary_video_track() else {
        return (Vec::new(), 0, 0);
    };
    let mut clips = vt.clips.clone();
    clips.sort_by_key(|c| (c.start_ms, c.clip_id.clone()));
    if clips.is_empty() || bundle.is_empty() {
        return (Vec::new(), 0, 0);
    }
    let allow_pos_fallback =
        clips.iter().all(|c| c.cloud_ref.is_none()) && clips.len() == bundle.ordered.len();

    let mut glossary: Vec<String> = extra_glossary
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if let Some(ctx) = project.script_context.as_ref() {
        for name in &ctx.characters {
            let trimmed = name.trim();
            if !trimmed.is_empty() && !glossary.iter().any(|g| g == trimmed) {
                glossary.push(trimmed.to_string());
            }
        }
    }

    let mut out: Vec<SubtitleCue> = Vec::new();
    let mut vad_count = 0usize;
    let mut planned_count = 0usize;

    for (idx, clip) in clips.iter().enumerate() {
        let entry = clip
            .cloud_ref
            .as_ref()
            .and_then(|r| bundle.by_draft_id.get(&r.draft_id))
            .or_else(|| allow_pos_fallback.then(|| bundle.ordered.get(idx)).flatten());
        let Some(entry) = entry else {
            continue;
        };
        if entry.cues.is_empty() {
            continue;
        }
        let src_in = clip.source_in_ms;
        let src_used = clip.source_used_ms().max(1);
        let src_end = src_in.saturating_add(src_used);

        let mut local: Vec<LocalSubtitleCue> = entry
            .cues
            .iter()
            .filter(|c| c.end_ms > src_in && c.start_ms < src_end)
            .filter_map(|c| {
                let s = c.start_ms.saturating_sub(src_in);
                let e = c.end_ms.min(src_end).saturating_sub(src_in);
                (e.saturating_sub(s) >= 50).then(|| LocalSubtitleCue {
                    start_ms: s,
                    end_ms: e,
                    text: c.text.clone(),
                    role: c.role.clone(),
                    speaker: c.speaker.clone(),
                    source: c.source.clone(),
                })
            })
            .collect();
        if local.is_empty() {
            continue;
        }

        if enable_vad {
            if let (Some(ff), Some(asset)) = (tools, project.find_media(&clip.media_id)) {
                if asset.has_audio && Path::new(&asset.path).is_file() {
                    if let Ok(spans) = dialogue::scan(ff, Path::new(&asset.path), src_in, src_used) {
                        if !spans.is_empty() {
                            local = align_local_cues_with_vad(&local, &spans, src_used);
                        }
                    }
                }
            }
        }

        if let (Some(ff), Some(asset)) = (tools, project.find_media(&clip.media_id)) {
            if let Some(black_start) =
                detect_tail_black_start_ms(ff, Path::new(&asset.path), src_in, src_used)
            {
                let clamp_end = black_start.saturating_sub(40);
                for cue in &mut local {
                    if cue.end_ms > clamp_end {
                        cue.end_ms = clamp_end;
                    }
                }
                local.retain(|cue| cue.end_ms.saturating_sub(cue.start_ms) >= 50);
            }
        }
        if local.is_empty() {
            continue;
        }

        let speed = clip.speed.max(0.25);
        let clip_end = clips
            .get(idx + 1)
            .map_or(clip.end_ms(), |nxt| clip.end_ms().min(nxt.start_ms));
        for (c_idx, cue) in local.into_iter().enumerate() {
            let s_ms = clip.start_ms + (cue.start_ms as f64 / speed).round() as u64;
            let e_ms = (clip.start_ms + (cue.end_ms as f64 / speed).round() as u64).min(clip_end);
            if e_ms.saturating_sub(s_ms) < 50 {
                continue;
            }
            if cue.source == "vad_aligned" {
                vad_count += 1;
            } else {
                planned_count += 1;
            }
            let typo_hint = detect_typo_in_text(&cue.text, &glossary);
            out.push(SubtitleCue {
                cue_id: stable_uuid(
                    &project.project_id,
                    &format!("auto_sub:{}:{}:{}:{}:{}", clip.clip_id, c_idx, s_ms, e_ms, cue.text),
                ),
                start_ms: s_ms,
                end_ms: e_ms,
                text: cue.text,
                role: cue.role,
                speaker: cue.speaker,
                typo_hint,
            });
        }
    }

    out.sort_by_key(|c| (c.start_ms, c.end_ms));
    let mut dedup: Vec<SubtitleCue> = Vec::with_capacity(out.len());
    for mut cue in out {
        if let Some(prev) = dedup.last_mut() {
            if cue.start_ms < prev.end_ms {
                let trim_end = prev.end_ms.min(cue.start_ms);
                if trim_end.saturating_sub(prev.start_ms) >= 50 {
                    prev.end_ms = trim_end;
                } else {
                    let mid = prev.start_ms.saturating_add(cue.end_ms) / 2;
                    if mid.saturating_sub(prev.start_ms) >= 50
                        && cue.end_ms.saturating_sub(mid) >= 50
                    {
                        prev.end_ms = mid;
                        cue.start_ms = mid;
                    } else if cue.end_ms > prev.end_ms {
                        cue.start_ms = prev.end_ms;
                    }
                }
            }
        }
        if cue.end_ms.saturating_sub(cue.start_ms) >= 50 {
            dedup.push(cue);
        }
    }
    (dedup, vad_count, planned_count)
}

/// 返回云端单集字幕接口及回退草稿接口路径 `(subtitle_cues_path, video_drafts_path)`。
pub(crate) fn cloud_episode_subtitle_paths(
    kind: &HuimengAuthKind,
    episode_id: i64,
) -> Option<(String, String)> {
    let prefix = match kind {
        HuimengAuthKind::AccountSession { .. } => "/api/v1/drama",
        HuimengAuthKind::CliApiKey => "/api/v1/open/drama",
        HuimengAuthKind::None => return None,
    };
    Some((
        format!("{prefix}/episodes/{episode_id}/subtitle-cues"),
        format!("{prefix}/episodes/{episode_id}/video-drafts"),
    ))
}

/// 同步从云端拉取某集字幕（先 `/subtitle-cues`，404 自动回退 `/video-drafts` 本地解析）。
pub fn fetch_episode_cues_from_cloud(
    auth: &ResolvedHuimengAuth,
    episode_id: i64,
    proxy_url: Option<&Url>,
) -> Result<DraftCueBundle, EditorError> {
    let Some((sub_path, drafts_path)) = cloud_episode_subtitle_paths(&auth.kind, episode_id) else {
        return Err(EditorError::new(
            "AUTH_REQUIRED",
            401,
            "未登录慧梦云端账号，请先登录或传入 --drafts <JSON>",
        ));
    };
    let resp = huimeng_json_request_sync(auth, "GET", &sub_path, None, 25, proxy_url)?;
    if resp.status == 200 {
        return parse_drafts_or_subtitle_cues_json(&resp.body);
    }
    if resp.status != 404 {
        return Err(EditorError::io_error(format!(
            "拉取云端台词失败（HTTP {}）",
            resp.status
        )));
    }
    let fb = huimeng_json_request_sync(auth, "GET", &drafts_path, None, 25, proxy_url)?;
    if fb.status != 200 {
        return Err(EditorError::io_error(format!(
            "回退拉取分镜草稿失败（HTTP {}）",
            fb.status
        )));
    }
    parse_drafts_or_subtitle_cues_json(&fb.body)
}

pub fn collect_episode_ids(project: &ProjectFile) -> Vec<i64> {
    let mut ids = BTreeSet::new();
    if let Some(vt) = project.primary_video_track() {
        for clip in &vt.clips {
            if let Some(ref r) = clip.cloud_ref {
                if r.episode_id > 0 {
                    ids.insert(r.episode_id);
                }
            }
        }
    }
    if ids.is_empty() {
        if let Some(ref b) = project.cloud_binding {
            for &id in &b.episode_ids {
                if id > 0 {
                    ids.insert(id);
                }
            }
        }
    }
    ids.into_iter().collect()
}

pub fn auto_generate_subtitles(
    project: &mut ProjectFile,
    opts: AutoSubtitleOptions,
) -> Result<AutoSubtitleReport, EditorError> {
    if !opts.replace && !project.subtitles.is_empty() {
        let typos = project.subtitles.iter().filter(|c| c.typo_hint.is_some()).count();
        return Ok(AutoSubtitleReport {
            source: "existing".to_string(),
            subtitle_count: project.subtitles.len(),
            vad_aligned_count: 0,
            planned_count: 0,
            typo_candidates: typos,
            kept_existing: true,
        });
    }

    let (bundle, source) = if let Some(ref content) = opts.drafts_json_content {
        (parse_drafts_or_subtitle_cues_json(content)?, "drafts_json".to_string())
    } else if let Some(ref path) = opts.drafts_json_path {
        let raw = std::fs::read_to_string(path)
            .map_err(|e| EditorError::io_error(format!("读取台词文件失败: {e}")))?;
        (parse_drafts_or_subtitle_cues_json(&raw)?, "drafts_file".to_string())
    } else {
        let ep_ids = collect_episode_ids(project);
        if ep_ids.is_empty() {
            return Err(EditorError::invalid_input(
                "当前工程未绑定云端分集，请提供 --drafts <JSON> 或导入 SRT 字幕",
            ));
        }
        let mut auth = resolve_huimeng_auth();
        if !auth.is_authenticated() {
            return Err(EditorError::new(
                "AUTH_REQUIRED",
                401,
                "未登录慧梦云端账号，请先登录或传入 --drafts <JSON>",
            ));
        }
        if let Some(ref b) = project.cloud_binding {
            if !b.base_url.trim().is_empty() && is_same_origin(&auth.base_url, &b.base_url) {
                auth.base_url = b.base_url.clone();
            }
        }
        let mut merged = DraftCueBundle::default();
        for ep_id in ep_ids {
            merged.merge_from(fetch_episode_cues_from_cloud(&auth, ep_id, None)?);
        }
        (merged, "cloud".to_string())
    };

    let tools = if opts.enable_vad {
        resolve_ffmpeg_tools().ok()
    } else {
        None
    };
    let (cues, vad_aligned_count, planned_count) =
        project_draft_cues_to_project(project, &bundle, tools.as_ref(), opts.enable_vad, &opts.glossary_terms);
    if cues.is_empty() {
        return Err(EditorError::invalid_input(
            "未从分镜台词中匹配到可生成字幕的片段，请核对 draft_id 或改用 SRT 导入",
        ));
    }
    let typo_candidates = cues.iter().filter(|c| c.typo_hint.is_some()).count();
    push_project_snapshot(project, "自动生成台词字幕");
    project.subtitles = cues;
    project.packaging.subtitle_enabled = true;
    project.revision = project.revision.saturating_add(1);
    project.touch();
    Ok(AutoSubtitleReport {
        source,
        subtitle_count: project.subtitles.len(),
        vad_aligned_count,
        planned_count,
        typo_candidates,
        kept_existing: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::editor_core::model::{init_project_from_media, CloudClipRef, MediaAsset};

    #[test]
    fn parses_prompt_dialogue_and_strips_speaker_and_stage_brackets() {
        let prompt = r#"
### 镜头 1A-01｜远景｜固定
时长：0–3秒
画面：风雪交加。
### 镜头 1A-02｜中近景｜推进
时长：3–9秒
台词：官差：都别挑了！不配户一律扣冬饷！〔抖着皮鞭、高声〕
### 镜头 1A-03｜近景｜固定
时长：9–13秒
内心独白：（内心）先稳住他们再说。
### 镜头 1A-04｜全景｜固定
时长：13–19秒
旁白：北境寒冬将至。
【画面约束】无水印
"#;
        let cues = parse_prompt_dialogue_cues(prompt, 19_000);
        assert_eq!(cues.len(), 3);
        assert_eq!(cues[0].start_ms, 3_000);
        assert_eq!(cues[0].end_ms, 9_000);
        assert_eq!(cues[0].text, "都别挑了！不配户一律扣冬饷！");
        assert_eq!(cues[0].speaker.as_deref(), Some("官差"));
        assert_eq!(cues[0].role, "dialogue");
        assert_eq!(cues[1].role, "monologue");
        assert_eq!(cues[1].text, "先稳住他们再说");
        assert_eq!(cues[2].role, "narration");
        assert_eq!(cues[2].text, "北境寒冬将至");
    }

    #[test]
    fn strips_delivery_prefixes_and_classifies_monologue_vo() {
        let prompt = r#"
### 镜头 1C-01｜近景｜固定
时长：0–4秒
台词：画外对白 苏清雪：这个时辰去死人沟就是送死——〔低沉；原文 VO，非现场配音，本人不随这段原声开口，现场人物听不到；本人闭口〕
### 镜头 1C-02｜中景｜固定
时长：4–8秒
台词：画外对白 韩老六：敌袭——！三十骑斥候来了！〔画外、急促；本人闭口〕
### 镜头 1C-03｜特写｜固定
时长：8–12秒
台词：内心独白（不张嘴） 陆衡：先稳住军心。
### 镜头 1C-04｜远景｜固定
时长：12–16秒
台词：系统声：击杀敌首，获得战利品。
"#;
        let cues = parse_prompt_dialogue_cues(prompt, 16_000);
        assert_eq!(cues.len(), 4);
        assert_eq!(cues[0].text, "这个时辰去死人沟就是送死——");
        assert_eq!(cues[0].speaker.as_deref(), Some("苏清雪"));
        assert_eq!(cues[0].role, "monologue");
        assert_eq!(cues[1].text, "敌袭——！三十骑斥候来了！");
        assert_eq!(cues[1].speaker.as_deref(), Some("韩老六"));
        assert_eq!(cues[1].role, "dialogue");
        assert_eq!(cues[2].text, "先稳住军心");
        assert_eq!(cues[2].speaker.as_deref(), Some("陆衡"));
        assert_eq!(cues[2].role, "monologue");
        assert_eq!(cues[3].text, "击杀敌首，获得战利品");
        assert_eq!(cues[3].role, "narration");
    }

    #[test]
    fn vad_alignment_snaps_planned_cue_and_respects_noise_floor() {
        let planned = vec![LocalSubtitleCue {
            start_ms: 2_000,
            end_ms: 5_000,
            text: "赶紧领人画押！".into(),
            role: "dialogue".into(),
            speaker: Some("官差".into()),
            source: "planned".into(),
        }];
        let aligned = align_local_cues_with_vad(&planned, &[(2_600, 4_300)], 10_000);
        assert_eq!(aligned.len(), 1);
        assert_eq!(aligned[0].source, "vad_aligned");
        assert_eq!(aligned[0].start_ms, 2_600);
        assert_eq!(aligned[0].end_ms, 4_300);

        // 持续噪底 (>88% 覆盖且最大间隔 <= 400ms) 保留 planned
        let noisy = align_local_cues_with_vad(&planned, &[(0, 9_500)], 10_000);
        assert_eq!(noisy[0].source, "planned");
        assert_eq!(noisy[0].start_ms, 2_000);
    }

    #[test]
    fn projects_draft_cues_by_cloud_ref_and_detects_glossary_typos() {
        let mut p = init_project_from_media(
            None,
            MediaAsset {
                media_id: "m1".into(),
                path: "/nonexistent.mp4".into(),
                duration_ms: 10_000,
                width: 854,
                height: 480,
                fps: 24.0,
                has_audio: false,
                size_bytes: 0,
                sha256_prefix: "a".into(),
                preview: None,
            },
        );
        p.tracks[0].clips[0].cloud_ref = Some(CloudClipRef {
            episode_id: 1,
            episode_number: 1,
            draft_id: "draft-1".into(),
            take_id: "take-1".into(),
            media_id: None,
            scene_position: 0,
            position: 0,
            sha256: None,
            ..Default::default()
        });
        let raw = r#"{"items":[{"draft_id":"draft-1","duration_ms":10000,"cues":[{"start_ms":1000,"end_ms":4000,"text":"陆衡快回断混墩","role":"dialogue","source":"planned"}]}]}"#;
        let bundle = parse_drafts_or_subtitle_cues_json(raw).unwrap();
        let (cues, vad_n, plan_n) = project_draft_cues_to_project(&p, &bundle, None, false, &["断魂墩".into()]);
        assert_eq!(cues.len(), 1);
        assert_eq!(vad_n, 0);
        assert_eq!(plan_n, 1);
        assert!(cues[0].typo_hint.is_some());
        assert_eq!(cues[0].typo_hint.as_ref().unwrap().suggested_term, "断魂墩");
    }

    #[test]
    fn strip_stage_brackets_preserves_nested_and_unclosed_outer_text() {
        let (balanced, removed_b) = strip_stage_brackets("（外层（内层）外层）台词");
        assert!(removed_b);
        assert_eq!(balanced, "台词");

        let (unclosed, removed_u) = strip_stage_brackets("（未闭（内层）台词");
        assert!(removed_u);
        assert_eq!(unclosed, "（未闭台词");
    }

    #[test]
    fn cloud_episode_subtitle_paths_routes_by_auth_kind() {
        assert_eq!(
            cloud_episode_subtitle_paths(
                &HuimengAuthKind::AccountSession {
                    username: "ruoshui".into()
                },
                42
            ),
            Some((
                "/api/v1/drama/episodes/42/subtitle-cues".into(),
                "/api/v1/drama/episodes/42/video-drafts".into()
            ))
        );
        assert_eq!(
            cloud_episode_subtitle_paths(&HuimengAuthKind::CliApiKey, 42),
            Some((
                "/api/v1/open/drama/episodes/42/subtitle-cues".into(),
                "/api/v1/open/drama/episodes/42/video-drafts".into()
            ))
        );
        assert_eq!(
            cloud_episode_subtitle_paths(&HuimengAuthKind::None, 42),
            None
        );
    }
}
