//! 离线匹配已导入的 A3 与用户选择的曲目。只读取本地素材，不生成、上传或改写源音频。
use super::{
    automix::{compute_energy_bins_250ms, decode_clip_pcm_16k},
    dialogue::Ducking,
    dubbing::probe_audio_file,
    ffmpeg::FfmpegTools,
    model::{
        push_project_snapshot, stable_uuid, AudioClip, EditorError, ProjectFile, MAX_TRACK_CLIPS,
    },
    rhythm::{detect_pcm_onsets, fit_comb_tempo_candidates},
    scoring::{ScoringProfileSpec, SCORING_PROFILES},
};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::{Mutex, OnceLock},
    time::UNIX_EPOCH,
};

fn signals(id: &str) -> &'static [&'static str] {
    match id {
        "lament" => &[
            "对不起",
            "求你",
            "求求",
            "舍不得",
            "再见",
            "难过",
            "痛苦",
            "失去",
            "委屈",
            "连守住",
            "懒得",
            "可怜",
            "后悔",
            "无奈",
            "低声",
            "绝望",
            "崩溃",
            "离别",
            "哭",
            "悲伤",
            "心疼",
            "伤心",
            "sad",
            "farewell",
        ],
        "quiet" => &[
            "想念",
            "想你",
            "口粮",
            "父亲",
            "母亲",
            "爹娘",
            "儿时",
            "想家",
            "回家",
            "我爱",
            "拥抱",
            "别怕",
            "小时候",
            "往事",
            "喜欢你",
            "思念",
            "温暖",
            "从前",
            "曾经",
            "warm",
            "romantic",
        ],
        "standoff" => &[
            "住手", "可恶", "逼我", "放开", "别动", "敢", "滚", "威胁", "闭嘴", "混蛋", "你欺",
            "可笑", "太甚", "废物", "废柴", "也配", "怒", "讨债", "没用", "嘲讽", "愤恨", "angry",
        ],
        "suspense" => &[
            "为什么",
            "怎么会",
            "怎么可能",
            "是谁",
            "到底",
            "难道",
            "诡异",
            "究竟",
            "不对劲",
            "怀疑",
            "不安",
            "？",
            "疑惑",
            "mystery",
        ],
        "vigilance" => &[
            "害怕",
            "小心",
            "冷静",
            "有人",
            "暴露",
            "不能让",
            "灭口",
            "忍住",
            "恐惧",
            "紧张",
            "忍。",
            "恐慌",
            "慌张",
            "fear",
        ],
        "resolve" => &[
            "一定要",
            "一定会",
            "坚持",
            "必须",
            "继续忍",
            "我发誓",
            "路就在",
            "必定",
            "绝不",
            "不会再",
            "我要",
            "我能",
            "终于",
            "不认命",
            "记住",
            "决不",
            "发誓",
            "我来",
            "振作",
            "坚决",
            "不放弃",
            "hope",
        ],
        "chase" => &[
            "快跑",
            "别跑",
            "追上",
            "冲啊",
            "杀啊",
            "快走",
            "拦住",
            "跑不了",
            "激动",
            "急促",
            "action",
            "chase",
        ],
        "ambush" => &[
            "救命",
            "快躲",
            "快闪",
            "来袭",
            "突变",
            "来不及",
            "爆炸",
            "惊慌",
            "突发",
            "危急关头",
            "danger",
        ],
        "reversal" => &[
            "居然",
            "竟然",
            "没想到",
            "突破",
            "瓶颈",
            "意外",
            "原来是",
            "真相",
            "居然是",
            "反击",
            "报仇",
            "复仇",
            "血债",
            "逆转",
            "震惊",
            "惊讶",
            "反杀",
            "reveal",
        ],
        "epic" => &[
            "发现", "奇迹", "珍贵", "宝藏", "奇遇", "惊喜", "传说", "觉醒", "降临", "天地", "壮阔",
            "震撼", "惊叹", "史诗", "epic",
        ],
        "lively" => &[
            "开心",
            "太好了",
            "高兴",
            "哈哈",
            "快乐",
            "好笑",
            "笑声",
            "喜悦",
            "兴奋",
            "俏皮",
            "happy",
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
    // 剧本已明确人物潜台词与听觉意图，直接使用经用户核对的类别与能量，不二次猜词。
    if let Some(scene) = super::script_context::current(p).and_then(|s| s.scene_at(p, start)) {
        if let Some(direction) = &scene.direction {
            let profile = SCORING_PROFILES
                .iter()
                .find(|v| v.id == direction.music_profile)
                .unwrap_or(&SILENCE);
            return Mood {
                profile,
                intensity: f64::from(direction.intensity) / 100.,
                feeling: scene.mood.clone(),
                evidence: format!("Codex 剧本 · {} · {}", scene.title, direction.music_reason),
            };
        }
    }
    // 无剧本时沿用素材模式；这里不读取任何剧本文本。
    let mut weights = vec![0u32; SCORING_PROFILES.len()];
    let mut evidence = vec![];
    let mut emphasis = 0;
    let mut line_count = 0;
    let mut add = |raw: &str, weight: u32| {
        let text = raw.to_lowercase();
        for (i, profile) in SCORING_PROFILES.iter().enumerate() {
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
        for (i, profile) in SCORING_PROFILES.iter().enumerate() {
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
        SCORING_PROFILES
            .iter()
            .position(|sp| sp.id == preferred)
            .unwrap_or(SCORING_PROFILES.len() - 1)
    } else {
        SCORING_PROFILES.len() - 1
    };
    let index = weights
        .iter()
        .enumerate()
        .filter(|(_, v)| **v > 0)
        .max_by_key(|(_, v)| **v)
        .map(|(idx, _)| idx)
        .unwrap_or(fallback_idx);
    let profile = &SCORING_PROFILES[index];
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

// 优先用明确转折、画面边界或镜头切点；避免在一句对白正中换曲。
fn cuts(p: &ProjectFile) -> Vec<u64> {
    let total = p.total_duration_ms();
    if let Some(ctx) = super::script_context::current(p) {
        // 保留每一个情绪转折和主动留白；长场景在段内续接曲目，不再强行每 14 秒换情绪。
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
    let energy = bins
        .into_iter()
        .map(|(_, v)| ((v + 45.) / 36.).clamp(0., 1.))
        .collect();
    let t = Track {
        path: key.0.clone(),
        name: path
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned(),
        duration,
        bpm,
        peaks,
        energy,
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

fn choose(
    pool: &[Track],
    script: Option<&super::script_context::ScriptContext>,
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
    let spoken = Ducking::analyze(p, tools)?;
    let mut paths = Vec::new();
    if let Some(values) = params["paths"].as_array() {
        for v in values {
            let path = v
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| EditorError::invalid_input("曲目路径不能为空"))?;
            paths.push(path.to_owned());
        }
    }
    if paths.is_empty() {
        for clip in p
            .audio_clips
            .iter()
            .filter(|v| v.track_id == "a3" && !v.muted)
        {
            paths.push(clip.path.clone());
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
        return Err(EditorError::invalid_input("每次最多分析 24 首候选配乐"));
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
        }
        pool.push(track);
    }
    let mut rows = vec![];
    let mut clips = Vec::new();
    let mut prev = None;
    let script = super::script_context::current(p);
    let boundaries = cuts(p);
    for pair in boundaries.windows(2) {
        let (start, end) = (pair[0], pair[1]);
        let mood = infer(p, start, end);
        let mut at = start;
        let mut picks = vec![];
        while at < end && !pool.is_empty() {
            let Some((idx, source_in)) = choose(&pool, script, &mood, end - at, prev) else {
                break;
            };
            let t = &pool[idx];
            let duration = (end - at).min(t.duration - source_in);
            if duration < 40 {
                break;
            }
            if clips.len() >= MAX_TRACK_CLIPS {
                return Err(EditorError::track_clip_limit("a3", clips.len() + 1));
            }
            let id = stable_uuid(&p.project_id, &format!("story:{}:{at}:{idx}", p.revision));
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
                volume: 0.80 + mood.intensity * 0.2,
                muted: false,
                locked: false,
                fade_in_ms: 220.min(duration / 4),
                fade_out_ms: 380.min(duration / 4),
                gain_points: vec![],
                subtitle_cue_id: None,
                voice_name: None,
                provider: Some("local_story_match".into()),
                stem_origin: Some("library".into()),
                waveform_peaks: t.peaks.clone(),
            };
            picks.push(json!({"name":t.name,"offset_ms":source_in,"bpm":t.bpm.map(|v|v.round()),"duration_ms":duration}));
            clips.push(clip);
            at += duration;
            prev = Some((idx, source_in));
        }
        rows.push(json!({"start_ms":start,"end_ms":end,"profile":mood.profile.id,"name":mood.profile.name,
            "emotion":mood.feeling,"intensity":mood.intensity,"evidence":mood.evidence,"picks":picks}));
    }
    if apply {
        if clips.is_empty() {
            return Err(EditorError::invalid_input(
                if rows.iter().all(|row| row["profile"] == "silence") {
                    "本集剧本建议保留原声，未替换当前配乐"
                } else {
                    "请先选择本地配乐"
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
        p.revision += 1;
        p.touch();
    }
    Ok(
        json!({"project_id":p.project_id,"revision":p.revision,"ducking":spoken,"scenes":rows,"tracks":pool.len()}),
    )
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
        let song = |name: &str, bpm: f64, energy: f64| Track {
            path: String::new(),
            name: name.to_owned(),
            duration: 20000,
            bpm: Some(bpm),
            peaks: vec![],
            energy: vec![energy; 80],
        };
        let setting = super::super::script_context::ScriptContext {
            genre: "仙侠".into(),
            palette: "古筝".into(),
            ..Default::default()
        };
        let same_energy = [song("都市", 88., 0.3), song("古筝", 88., 0.3)];
        assert_eq!(
            choose(&same_energy, Some(&setting), &loss, 12500, None)
                .unwrap()
                .0,
            1
        );
        let pool = [song("剧情·追逐", 137., 0.84), song("伤感", 88., 0.35)];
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
        };
        let pool = [track];
        // 当前选段目标 = 0.28 + 强度 × 0.59；在 500ms 网格上最接近 0.3921 和 0.8228 的两段。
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
}
