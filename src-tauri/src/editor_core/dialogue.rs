//! A3 对白避让：只有配乐经过这层增益，A1 原声和手工包络保持独立。
use super::{
    automix::decode_clip_pcm_16k,
    draft::merge_intervals,
    ffmpeg::FfmpegTools,
    model::{
        stable_uuid, AudioClip, AudioMixSettings, AudioSceneClassification, EditorError,
        ProjectFile,
    },
};
use serde::Serialize;
use serde_json::{json, Value};
use std::{
    collections::{BTreeSet, HashMap},
    path::Path,
    sync::{Mutex, OnceLock},
    time::UNIX_EPOCH,
};
use webrtc_vad::{SampleRate, Vad, VadMode};

type Span = (u64, u64);
type VoiceCache = Mutex<HashMap<(String, u64, u64, u64, u64), Vec<Span>>>;
const ATTACK: u64 = 160;

fn voice_regions(pcm: &[i16]) -> Result<Vec<Span>, EditorError> {
    let frames: Vec<&[i16]> = pcm.chunks_exact(320).collect();
    if frames.is_empty() {
        return Ok(vec![]);
    }
    let mut frame_db: Vec<f64> = Vec::with_capacity(frames.len());
    let mut frame_zcr: Vec<f64> = Vec::with_capacity(frames.len());
    let mut active_db: Vec<f64> = Vec::new();
    for frame in &frames {
        let sum_sq: f64 = frame.iter().map(|&s| (s as f64) * (s as f64)).sum();
        let rms = (sum_sq / frame.len() as f64).sqrt() / 32768.0;
        let db = 20.0 * rms.max(1e-6).log10();
        frame_db.push(db);
        if db > -65.0 {
            active_db.push(db);
        }
        let mut crossings = 0usize;
        for w in frame.windows(2) {
            if (w[0] >= 0) != (w[1] >= 0) {
                crossings += 1;
            }
        }
        frame_zcr.push(crossings as f64 / frame.len().max(1) as f64);
    }
    active_db.sort_by(|a, b| a.total_cmp(b));
    let (p25_db, p50_db, p75_db) = if active_db.len() >= 10 {
        let p25 = active_db[active_db.len() / 4];
        let p50 = active_db[active_db.len() / 2];
        let p75 = active_db[(active_db.len() * 3) / 4];
        (p25, p50, p75)
    } else {
        (-65.0, -65.0, -65.0)
    };

    // 计算 2 秒滑窗局地底噪（p25），区分持续雨声/引擎底噪与前景人声起伏。
    let mut local_floor = vec![p25_db; frames.len()];
    if frames.len() >= 50 {
        let half = 50usize; // +/- 1.0s
        let mut scratch = Vec::with_capacity(101);
        for (i, out) in local_floor.iter_mut().enumerate() {
            let lo = i.saturating_sub(half);
            let hi = (i + half + 1).min(frames.len());
            scratch.clear();
            scratch.extend_from_slice(&frame_db[lo..hi]);
            scratch.sort_by(|a, b| a.total_cmp(b));
            *out = scratch[scratch.len() / 4];
        }
    }

    let mut vad = Vad::new_with_rate_and_mode(SampleRate::Rate16kHz, VadMode::VeryAggressive);
    let mut vad_hits: Vec<bool> = Vec::with_capacity(frames.len());
    for frame in &frames {
        vad_hits.push(
            vad.is_voice_segment(frame)
                .map_err(|_| EditorError::io_error("本机人声检测失败"))?,
        );
    }

    let build_spans = |gate_db: f64, min_local_snr: f64, reject_rain_zcr: bool| -> Vec<Span> {
        let mut spans: Vec<Span> = vec![];
        for i in 0..frames.len() {
            let is_v = vad_hits[i];
            let db = frame_db[i];
            let zcr = frame_zcr[i];
            // 宽带暴雨/风噪高过零率 (>0.34) 且缺乏相对局地底噪突起时，不判为人声。
            let looks_like_broadband_rain = reject_rain_zcr && zcr > 0.34 && db < local_floor[i] + 9.0;
            let looks_like_sub_rumble = reject_rain_zcr && zcr < 0.015 && db < local_floor[i] + 7.0;
            let above_local = db >= local_floor[i] + min_local_snr;
            if is_v && db >= gate_db && above_local && !looks_like_broadband_rain && !looks_like_sub_rumble {
                let at = i as u64 * 20;
                if let Some(last) = spans.last_mut().filter(|v| at <= v.1 + 180) {
                    last.1 = at + 20;
                } else {
                    spans.push((at, at + 20));
                }
            }
        }
        spans.retain(|v| v.1 - v.0 >= 240);
        spans
    };

    let mut spans = build_spans((-34.0_f64).max(p25_db + 5.5), 2.5, true);
    if frames.len() >= 250 {
        let total_ms = (frames.len() as u64) * 20;
        let voiced_ms: u64 = spans.iter().map(|(a, b)| b - a).sum();
        if (voiced_ms as f64) > (total_ms as f64) * 0.62 {
            // 持续雨声/引擎/风雪强底噪场景下抬高前景信噪比门限，防止整段配乐被压死。
            spans = build_spans((-26.0_f64).max(p50_db + 3.5), 4.5, true);
            let voiced2: u64 = spans.iter().map(|(a, b)| b - a).sum();
            if (voiced2 as f64) > (total_ms as f64) * 0.68 {
                spans = build_spans((-22.0_f64).max(p75_db + 1.5), 6.0, true);
            }
        }
    }
    Ok(spans)
}

/// 识别系统播报区间（独立于普通对白与环境噪，确保系统语音播报始终清晰）。
pub fn detect_system_broadcast_spans(project: &ProjectFile) -> Vec<Span> {
    let mut raw: Vec<Span> = Vec::new();
    const SYS_MARKERS: &[&str] = &[
        "【系统",
        "[系统",
        "【播报",
        "【提示",
        "【警告",
        "【公告",
        "系统提示",
        "系统播报",
        "系统警告",
        "系统音",
        "机械音",
        "播报：",
        "广播：",
        "警告：",
        "提示：",
        "公告：",
        "本段规则",
        "规则一",
        "规则二",
        "规则三",
        "规则：",
        "欢迎进入",
        "倒计时",
    ];
    for sub in &project.subtitles {
        if sub.end_ms <= sub.start_ms {
            continue;
        }
        let role = sub.role.trim().to_ascii_lowercase();
        let is_sys_role = matches!(role.as_str(), "system" | "broadcast" | "announcement" | "system_voice");
        let is_sys_text = SYS_MARKERS.iter().any(|m| sub.text.contains(m));
        if is_sys_role || is_sys_text {
            raw.push((sub.start_ms, sub.end_ms));
        }
    }
    for clip in &project.audio_clips {
        if clip.track_id == "a2" && !clip.muted && clip.duration_ms > 0 {
            let lbl = clip.label.as_str();
            let vn = clip.voice_name.as_deref().unwrap_or("");
            if lbl.contains("系统") || lbl.contains("播报") || vn.contains("系统") {
                raw.push((clip.start_ms, clip.end_ms()));
            }
        }
    }
    merge_intervals(raw)
}

/// 区分持续环境噪、人物对白、系统播报、动作瞬态音效与原片自带音乐。
pub fn detect_audio_layers(
    tools: &FfmpegTools,
    project: &ProjectFile,
    non_silent_spans: &[Span],
    speech_spans: &[Span],
) -> AudioSceneClassification {
    let total_ms = project.total_duration_ms().max(1);
    let non_silent_ms: u64 = non_silent_spans.iter().map(|(a, b)| b.saturating_sub(*a)).sum();
    let speech_ms: u64 = speech_spans.iter().map(|(a, b)| b.saturating_sub(*a)).sum();
    let ambient_ratio = ((non_silent_ms as f64 / total_ms as f64).clamp(0.0, 1.0) * 1000.0).round() / 1000.0;
    let speech_ratio = ((speech_ms as f64 / total_ms as f64).clamp(0.0, 1.0) * 1000.0).round() / 1000.0;
    let has_continuous_ambient = ambient_ratio >= 0.72 && (ambient_ratio - speech_ratio) >= 0.15;
    let system_broadcast_spans = detect_system_broadcast_spans(project);

    let mut action_sfx_raw: Vec<Span> = Vec::new();
    let mut orig_music_raw: Vec<Span> = Vec::new();
    if let Some(vt) = project.primary_video_track() {
        for clip in vt.clips.iter().filter(|c| !c.muted && c.volume > 0.01 && c.duration_ms > 0) {
            let Some(asset) = project.find_media(&clip.media_id).filter(|a| a.has_audio) else {
                continue;
            };
            let pcm = decode_clip_pcm_16k(
                tools,
                Path::new(&asset.path),
                clip.source_in_ms,
                clip.source_used_ms().min(120_000),
            );
            if pcm.len() < 3200 {
                continue;
            }
            let rate = clip.speed.max(0.1);
            let bins = super::automix::compute_energy_bins_250ms(&pcm, 0, 1.0);
            let mut db_sorted: Vec<f64> = bins.iter().map(|(_, db)| *db).collect();
            db_sorted.sort_by(|a, b| a.total_cmp(b));
            let floor_db = db_sorted.get(db_sorted.len() / 4).copied().unwrap_or(-50.0);
            let mut tonal_run_start: Option<u64> = None;
            let mut tonal_run_end: u64 = 0;

            for (idx, &(off_ms, db)) in bins.iter().enumerate() {
                let tl_s = clip.start_ms + (off_ms as f64 / rate).round() as u64;
                let tl_e = (clip.start_ms + ((off_ms + 250) as f64 / rate).round() as u64).min(clip.end_ms());
                if tl_e <= tl_s {
                    continue;
                }
                let in_speech = speech_spans.iter().any(|&(a, b)| a < tl_e && b > tl_s);
                let prev_db = idx.checked_sub(1).and_then(|j| bins.get(j)).map_or(floor_db, |b| b.1);
                // 动作重音/瞬态峰值：非对白窗内相对前窗陡升 >= 9 dB 且高于底噪 >= 11 dB。
                if !in_speech && db >= floor_db + 11.0 && db - prev_db >= 9.0 {
                    action_sfx_raw.push((tl_s, tl_e));
                }
                // 检测原片自带音乐：持续 >= 3s、能量高于 -26 dBFS、且相邻能量方差低（非随机白噪）。
                let chunk_lo = idx * 4000;
                let chunk_hi = (chunk_lo + 4000).min(pcm.len());
                let slice = &pcm[chunk_lo..chunk_hi];
                let zcr = if slice.len() > 2 {
                    slice.windows(2).filter(|w| (w[0] >= 0) != (w[1] >= 0)).count() as f64
                        / slice.len() as f64
                } else {
                    0.0
                };
                // 音乐通常能量高且 ZCR 介于低沉轰鸣与白噪雨声之间（0.04..=0.22），且持续稳定
                let musical_bin = !in_speech && db >= -24.0 && db >= floor_db + 3.0 && (0.04..=0.22).contains(&zcr);
                if musical_bin {
                    if tonal_run_start.is_none() {
                        tonal_run_start = Some(tl_s);
                    }
                    tonal_run_end = tl_e;
                } else if let Some(rs) = tonal_run_start.take() {
                    if tonal_run_end.saturating_sub(rs) >= 3_000 {
                        orig_music_raw.push((rs, tonal_run_end));
                    }
                }
            }
            if let Some(rs) = tonal_run_start.take() {
                if tonal_run_end.saturating_sub(rs) >= 3_000 {
                    orig_music_raw.push((rs, tonal_run_end));
                }
            }
        }
    }

    let action_sfx_spans = merge_intervals(action_sfx_raw);
    let original_music_spans = merge_intervals(orig_music_raw);
    AudioSceneClassification {
        has_continuous_ambient,
        ambient_coverage_ratio: ambient_ratio,
        speech_coverage_ratio: speech_ratio,
        system_broadcast_spans,
        action_sfx_spans,
        original_music_suspected: !original_music_spans.is_empty(),
        original_music_spans,
    }
}

// 只缓存时间区间，不保存解码后的原声。长文件按 5 分钟分块，绕开单次解码上限。
pub(super) fn scan(tools: &FfmpegTools, path: &Path, start: u64, dur: u64) -> Result<Vec<Span>, EditorError> {
    static CACHE: OnceLock<VoiceCache> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    let meta = path
        .metadata()
        .map_err(|_| EditorError::not_found("原片缺失，请重新关联后再检测对白"))?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |v| v.as_millis() as u64);
    let key = (
        path.to_string_lossy().into_owned(),
        meta.len(),
        mtime,
        start,
        dur,
    );
    if let Some(hit) = cache.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
        return Ok(hit.clone());
    }
    let mut spans = vec![];
    for off in (0..dur).step_by(300_000) {
        let len = (dur - off).min(300_000);
        let pcm = decode_clip_pcm_16k(tools, path, start + off, len);
        if pcm.is_empty() && len > 100 {
            return Err(EditorError::io_error("读取原片音频失败，无法检测对白"));
        }
        spans.extend(
            voice_regions(&pcm)?
                .into_iter()
                .map(|(a, b)| (a + off, b + off)),
        );
    }
    let mut entries = cache.lock().unwrap_or_else(|e| e.into_inner());
    if entries.len() >= 256 {
        entries.clear();
    }
    entries.insert(key, spans.clone());
    Ok(spans)
}

#[derive(Default, Debug, Clone, Serialize)]
pub struct Ducking {
    pub spans: Vec<Span>,
    pub detected: usize,
    pub attack_ms: u64,
    pub release_ms: u64,
    pub gain: f64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub system_spans: Vec<Span>,
    #[serde(default)]
    pub system_gain: f64,
    #[serde(default)]
    pub continuous_ambient_detected: bool,
    #[serde(default)]
    pub over_ducked_ratio: f64,
}
impl Ducking {
    pub fn new(mix: &AudioMixSettings, raw: Vec<Span>, detected: usize) -> Self {
        let release_ms = mix.music_release_ms.clamp(200, 2000);
        let mut spans: Vec<Span> = vec![];
        for (s, e) in merge_intervals(raw) {
            // 连续台词间不要刚抬高音量又立刻压低。
            if let Some(last) = spans.last_mut().filter(|v| s <= v.1 + ATTACK + release_ms) {
                last.1 = e;
            } else {
                spans.push((s, e));
            }
        }
        let gain = if mix.music_duck {
            let cap_db = if mix.bgm_seamless_non_overlap == Some(true) {
                mix.bgm_floor_db.unwrap_or(-7.0).abs().clamp(2.0, 18.0)
            } else {
                24.0
            };
            10f64.powf(-mix.music_duck_db.clamp(2., cap_db) / 20.)
        } else {
            1.
        };
        let system_gain = if mix.music_duck {
            let cap_db = if mix.bgm_seamless_non_overlap == Some(true) {
                (mix.bgm_floor_db.unwrap_or(-7.0).abs() + 2.0).clamp(4.0, 18.0)
            } else {
                24.0
            };
            10f64.powf(-(mix.music_duck_db + 2.0).clamp(4., cap_db) / 20.)
        } else {
            1.
        };
        Self {
            spans,
            detected,
            gain,
            attack_ms: ATTACK,
            release_ms,
            system_spans: Vec::new(),
            system_gain,
            continuous_ambient_detected: false,
            over_ducked_ratio: 0.0,
        }
    }

    pub fn with_system_spans(mut self, raw_sys: Vec<Span>, total_ms: u64, continuous_ambient: bool) -> Self {
        let mut sys: Vec<Span> = vec![];
        for (s, e) in merge_intervals(raw_sys) {
            if let Some(last) = sys.last_mut().filter(|v| s <= v.1 + self.attack_ms + self.release_ms) {
                last.1 = e;
            } else {
                sys.push((s, e));
            }
        }
        self.system_spans = sys;
        self.continuous_ambient_detected = continuous_ambient;
        if total_ms > 0 {
            let all = merge_intervals(
                self.spans
                    .iter()
                    .chain(self.system_spans.iter())
                    .copied()
                    .collect(),
            );
            let covered: u64 = all.iter().map(|(a, b)| b.saturating_sub(*a)).sum();
            self.over_ducked_ratio = ((covered as f64 / total_ms as f64).clamp(0.0, 1.0) * 1000.0).round() / 1000.0;
        }
        self
    }

    pub fn analyze(project: &ProjectFile, tools: &FfmpegTools) -> Result<Self, EditorError> {
        let mut spans = Vec::new();
        let mix = &project.audio_mix;
        let mut detected = 0;
        if !mix.mute_original_audio && mix.original_volume > 0.001 {
            if let Some(track) = project
                .primary_video_track()
                .filter(|t| !t.muted && t.volume > 0.001)
            {
                for clip in track.clips.iter().filter(|c| !c.muted && c.volume > 0.001) {
                    let Some(asset) = project.find_media(&clip.media_id).filter(|a| a.has_audio)
                    else {
                        continue;
                    };
                    let start = clip.start_ms;
                    let end = clip.end_ms();
                    let mut cues: Vec<Span> = project
                        .subtitles
                        .iter()
                        .map(|sub| (sub.start_ms.max(start), sub.end_ms.min(end)))
                        .filter(|(a, b)| a < b)
                        .collect();
                    if cues.is_empty() {
                        let rate = clip.speed.max(0.1);
                        let src = scan(
                            tools,
                            Path::new(&asset.path),
                            clip.source_in_ms,
                            clip.source_used_ms(),
                        )?;
                        for (a, b) in src {
                            let s = start + (a as f64 / rate).round() as u64;
                            let e = (start + (b as f64 / rate).round() as u64).min(end);
                            if e > s {
                                cues.push((s, e));
                                detected += 1
                            }
                        }
                    }
                    spans.extend(cues);
                }
            }
        }
        if mix.dub_volume > 0.001 {
            for c in project.audio_clips.iter().filter(|c| {
                c.track_id == "a2" && !c.muted && c.volume > 0.001 && c.duration_ms > 0
            }) {
                if c.stem_origin.as_deref() == Some("separated") {
                    let start = c.start_ms;
                    let end = c.end_ms();
                    let mut cues: Vec<Span> = project
                        .subtitles
                        .iter()
                        .map(|sub| (sub.start_ms.max(start), sub.end_ms.min(end)))
                        .filter(|(a, b)| a < b)
                        .collect();
                    if cues.is_empty() {
                        let rate = c.speed.max(0.1);
                        let src = scan(
                            tools,
                            Path::new(&c.path),
                            c.source_in_ms,
                            c.effective_source_duration_ms(),
                        )?;
                        for (a, b) in src {
                            let s = start + (a as f64 / rate).round() as u64;
                            let e = (start + (b as f64 / rate).round() as u64).min(end);
                            if e > s {
                                cues.push((s, e));
                                detected += 1;
                            }
                        }
                    }
                    spans.extend(cues);
                } else {
                    spans.push((c.start_ms, c.end_ms()));
                }
            }
        }
        let sys_spans = detect_system_broadcast_spans(project);
        let continuous_ambient = project
            .last_analysis
            .as_ref()
            .and_then(|a| a.audio_classification.as_ref())
            .is_some_and(|c| c.has_continuous_ambient);
        Ok(Self::new(mix, spans, detected).with_system_spans(
            sys_spans,
            project.total_duration_ms(),
            continuous_ambient,
        ))
    }
    pub fn for_export(project: &ProjectFile, tools: &FfmpegTools) -> Result<Self, EditorError> {
        let (a3_muted, a3_vol, _) = super::model::effective_audio_track_state(project, "a3");
        if project.audio_mix.music_duck
            && !a3_muted
            && a3_vol > 0.001
            && project
                .audio_clips
                .iter()
                .any(|a| a.track_id == "a3" && !a.muted)
        {
            let mut duck = Self::analyze(project, tools)?;
            if !project.time_jump_shifts_ms().is_empty() {
                let shifted_spans: Vec<(u64, u64)> = duck
                    .spans
                    .into_iter()
                    .filter_map(|(s, e)| project.shift_interval_for_time_jumps(s, e))
                    .collect();
                let shifted_sys: Vec<(u64, u64)> = duck
                    .system_spans
                    .into_iter()
                    .filter_map(|(s, e)| project.shift_interval_for_time_jumps(s, e))
                    .collect();
                let continuous_ambient = duck.continuous_ambient_detected;
                duck = Self::new(&project.audio_mix, shifted_spans, duck.detected)
                    .with_system_spans(shifted_sys, project.rendered_total_duration_ms(), continuous_ambient);
            }
            Ok(duck)
        } else {
            Ok(Self::new(&project.audio_mix, Vec::new(), 0))
        }
    }

    fn span_level(spans: &[Span], gain: f64, attack_ms: u64, release_ms: u64, at: u64) -> f64 {
        for &(s, e) in spans {
            if at + attack_ms < s {
                break;
            }
            if at >= e + release_ms {
                continue;
            }
            let x = if at < s {
                (s - at) as f64 / attack_ms as f64
            } else if at > e {
                (at - e) as f64 / release_ms as f64
            } else {
                0.
            };
            return gain + (1. - gain) * (0.5 - 0.5 * (x * std::f64::consts::PI).cos());
        }
        1.
    }

    pub fn level(&self, at: u64) -> f64 {
        let base = Self::span_level(&self.spans, self.gain, self.attack_ms, self.release_ms, at);
        if self.system_spans.is_empty() || self.system_gain >= base {
            base
        } else {
            base.min(Self::span_level(
                &self.system_spans,
                self.system_gain,
                self.attack_ms,
                self.release_ms,
                at,
            ))
        }
    }

    /// 单独的动态层不占用用户的 32 个编辑关键帧。每组最多 8 段，避免长片的滤镜表达式过深。
    /// 系统播报独立保护：若某区间含系统播报，叠加更清晰的独立避让保护层。
    pub fn filter(&self, clip: &AudioClip) -> String {
        if clip.track_id != "a3" || (self.gain >= 1. && self.system_gain >= 1.) {
            return String::new();
        }
        let build_masks = |spans: &[Span]| -> Vec<String> {
            let mut masks = vec![];
            for &(s, e) in spans {
                if s >= clip.end_ms() + self.attack_ms || e + self.release_ms <= clip.start_ms {
                    continue;
                }
                let start = (s as f64 - clip.start_ms as f64) / 1000.;
                let end = (e as f64 - clip.start_ms as f64) / 1000.;
                let a = self.attack_ms as f64 / 1000.;
                let r = self.release_ms as f64 / 1000.;
                masks.push(format!(
                    "(0.5+0.5*cos(PI*clip(max(({start:.4}-t)/{a:.4},(t-{end:.4})/{r:.4}),0,1)))"
                ));
            }
            masks
        };
        // 合并普通对白与系统播报作为基底闪避层，再对系统播报叠加额外保护层，
        // 保证即便系统播报区间未与普通对白重叠，也获得完整的 system_gain 避让（与 level() 严格一致）。
        let base_spans = if self.system_spans.is_empty() {
            self.spans.clone()
        } else {
            merge_intervals(
                self.spans
                    .iter()
                    .chain(self.system_spans.iter())
                    .copied()
                    .collect(),
            )
        };
        let masks = build_masks(&base_spans);
        let sys_extra_gain = if self.system_gain < self.gain && self.gain > 1e-6 {
            (self.system_gain / self.gain).clamp(0.4, 1.0)
        } else {
            1.0
        };
        let sys_masks = if sys_extra_gain < 0.995 {
            build_masks(&self.system_spans)
        } else {
            Vec::new()
        };
        if masks.is_empty() && sys_masks.is_empty() {
            return String::new();
        }
        let mut chain = String::from(",asetnsamples=n=480:p=0");
        for chunk in masks.chunks(8) {
            chain.push_str(&format!(
                ",volume='1-({:.8})*min(1,{})':eval=frame",
                1. - self.gain,
                chunk.join("+")
            ));
        }
        for chunk in sys_masks.chunks(8) {
            chain.push_str(&format!(
                ",volume='1-({:.8})*min(1,{})':eval=frame",
                1. - sys_extra_gain,
                chunk.join("+")
            ));
        }
        chain
    }

    pub fn keyframes(&self, clip: &AudioClip, volume: f64, dur: u64) -> Vec<Value> {
        if dur == 0 || volume == 0. {
            return vec![];
        }
        let mut times = BTreeSet::from([0, dur]);
        if clip.track_id == "a3" && self.gain < 1. {
            for &(s, e) in &self.spans {
                if s >= clip.start_ms + dur + self.attack_ms || e + self.release_ms <= clip.start_ms
                {
                    continue;
                }
                for i in 0..=8 {
                    for t in [
                        s.saturating_sub(self.attack_ms * i / 8),
                        e + self.release_ms * i / 8,
                    ] {
                        if t >= clip.start_ms && t <= clip.start_ms + dur {
                            times.insert(t - clip.start_ms);
                        }
                    }
                }
            }
        }
        let fade_in = clip.fade_in_ms.min(clip.duration_ms);
        let fade_out = clip.fade_out_ms.min(clip.duration_ms - fade_in);
        times.insert(fade_in.min(dur));
        times.insert((clip.duration_ms - fade_out).min(dur));
        for pt in &clip.gain_points {
            if pt.time_ms < dur {
                times.insert(pt.time_ms);
            }
        }
        if times.len() == 2
            && clip.gain_points.is_empty()
            && fade_in + fade_out == 0
            && (clip.track_id != "a3" || self.level(clip.start_ms) == 1.)
        {
            return vec![];
        }
        let mut points = vec![];
        for t in times {
            let gain = manual_gain(clip, t);
            let fade = (if fade_in > 0 {
                (t as f64 / fade_in as f64).min(1.)
            } else {
                1.
            }) * if fade_out > 0 {
                ((clip.duration_ms - t) as f64 / fade_out as f64).min(1.)
            } else {
                1.
            };
            let duck = if clip.track_id == "a3" {
                self.level(clip.start_ms + t)
            } else {
                1.
            };
            points.push(
                json!({"id":stable_uuid(&clip.clip_id,&format!("volume:{t}")),"time_offset":t*1000,
                "values":[volume*gain*fade*duck],"curveType":"Line"}),
            );
        }
        vec![
            json!({"id":stable_uuid(&clip.clip_id,"volume"),"material_id":"","property_type":"KFTypeVolume","keyframe_list":points}),
        ]
    }
}

pub fn manual_gain(clip: &AudioClip, t: u64) -> f64 {
    let pts = &clip.gain_points;
    if pts.is_empty() {
        return 1.;
    }
    let i = pts.partition_point(|p| p.time_ms < t);
    if i == 0 {
        return pts[0].level;
    }
    if i == pts.len() {
        return pts[i - 1].level;
    }
    let (a, b) = (&pts[i - 1], &pts[i]);
    let ratio = (t - a.time_ms) as f64 / (b.time_ms - a.time_ms).max(1) as f64;
    a.level + (b.level - a.level) * ratio
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn speech_duck_is_continuous_and_does_not_pump_inside_pauses() {
        let settings = AudioMixSettings::default();
        let curve = Ducking::new(&settings, vec![(1000, 2000), (2100, 2600), (5000, 6000)], 0);
        assert_eq!(curve.spans, vec![(1000, 2600), (5000, 6000)]);
        assert_eq!(curve.level(840), 1.);
        assert!((20. * curve.level(1000).log10() + 10.).abs() < 1e-6);
        assert!(curve.level(920) > curve.level(1000));
        assert_eq!(curve.level(2050), curve.gain);
        assert!((curve.level(2960) - (1. + curve.gain) / 2.).abs() < 1e-7);
        for t in 2600..3320 {
            assert!(curve.level(t) <= curve.level(t + 1));
        }
        assert_eq!(curve.level(3320), 1.);
        let off = AudioMixSettings {
            music_duck: false,
            ..settings
        };
        assert_eq!(Ducking::new(&off, curve.spans, 0).level(2000), 1.);
    }
    #[test]
    fn silence_is_not_speech_and_long_dialogue_lists_keep_the_last_cue() {
        assert!(voice_regions(&vec![0; 32000]).unwrap().is_empty());
        let curve = Ducking::new(
            &AudioMixSettings::default(),
            (0..96).map(|i| (i * 3000, i * 3000 + 1000)).collect(),
            0,
        );
        assert_eq!(curve.spans.len(), 96);
        assert_eq!(curve.level(95 * 3000 + 900), curve.gain);
    }
    #[test]
    fn continuous_ambient_noise_does_not_saturate_ducking() {
        // 10 秒持续约 -28 dBFS 伪风噪 + 两处 1 秒更强前景波峰，验证不会全段锁死闪避。
        let mut pcm = Vec::with_capacity(160_000);
        let mut state: u32 = 0x1234_5678;
        for i in 0..160_000 {
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            let white = ((state >> 16) as i32 - 32768) as f64 / 32768.0;
            let t = i as f64 / 16000.0;
            let in_burst = (2.0..3.0).contains(&t) || (6.0..7.0).contains(&t);
            let tone = if in_burst { 0.25 * (2.0 * std::f64::consts::PI * 300.0 * t).sin() } else { 0.0 };
            let s = (white * 0.068 + tone) * 32767.0;
            pcm.push(s.clamp(-32767.0, 32767.0) as i16);
        }
        let spans = voice_regions(&pcm).unwrap();
        let covered: u64 = spans.iter().map(|(a, b)| b - a).sum();
        assert!(covered <= 6_500, "ambient noise saturated ducking: {covered}ms / 10000ms");
    }

    #[test]
    fn separated_a2_vocal_only_ducks_on_subtitle_spans() {
        use crate::editor_core::model::{init_project_from_media, MediaAsset, SubtitleCue};
        let mut proj = init_project_from_media(
            Some("sep_duck_test".into()),
            MediaAsset {
                media_id: "m1".into(),
                path: "/tmp/nonexistent.mp4".into(),
                duration_ms: 10_000,
                width: 1280,
                height: 720,
                fps: 25.0,
                has_audio: true,
                size_bytes: 1024,
                sha256_prefix: "deadbeef".into(),
                preview: None,
            },
        );
        proj.audio_mix.mute_original_audio = true;
        proj.audio_mix.music_duck = true;
        proj.audio_mix.music_duck_db = 6.5;
        proj.audio_mix.music_release_ms = 500;
        proj.subtitles = vec![
            SubtitleCue {
                cue_id: "s1".into(),
                start_ms: 1_000,
                end_ms: 2_000,
                text: "第一句".into(),
                role: "dialogue".into(),
                speaker: None,
                typo_hint: None,
            },
            SubtitleCue {
                cue_id: "s2".into(),
                start_ms: 7_000,
                end_ms: 8_000,
                text: "第二句".into(),
                role: "dialogue".into(),
                speaker: None,
                typo_hint: None,
            },
        ];
        proj.audio_clips.push(AudioClip {
            clip_id: "sep_v".into(),
            track_id: "a2".into(),
            label: "分离人声 (本地 MRX)".into(),
            path: "/tmp/nonexistent_voc.wav".into(),
            start_ms: 0,
            duration_ms: 10_000,
            source_in_ms: 0,
            source_duration_ms: 10_000,
            speed: 1.0,
            volume: 1.0,
            muted: false,
            locked: false,
            fade_in_ms: 0,
            fade_out_ms: 0,
            gain_points: Vec::new(),
            subtitle_cue_id: None,
            voice_name: None,
            provider: Some("local_mrx_onnx".into()),
            stem_origin: Some("separated".into()),
            waveform_peaks: Vec::new(),
        });
        let tools = FfmpegTools {
            ffmpeg_bin: "ffmpeg".into(),
            ffprobe_bin: "ffprobe".into(),
            encoder: "libx264".into(),
        };
        let curve = Ducking::analyze(&proj, &tools).unwrap();
        assert_eq!(curve.spans, vec![(1_000, 2_000), (7_000, 8_000)]);
        assert!((curve.level(1_500) - curve.gain).abs() < 1e-6);
        assert!((curve.level(4_500) - 1.0).abs() < 1e-6);
        assert!((curve.level(7_500) - curve.gain).abs() < 1e-6);
        assert!((curve.level(9_500) - 1.0).abs() < 1e-6);
    }

    #[test]
    fn isolated_system_broadcast_gets_full_system_gain_in_level_and_filter() {
        let mut mix = AudioMixSettings::default();
        mix.music_duck = true;
        mix.music_duck_db = 10.0;
        let curve = Ducking::new(&mix, vec![(1_000, 2_000)], 0)
            .with_system_spans(vec![(5_000, 6_500)], 10_000, false);
        assert!(curve.system_gain < curve.gain);
        assert!((curve.level(5_500) - curve.system_gain).abs() < 1e-6);
        let clip = AudioClip {
            clip_id: "a3".into(),
            track_id: "a3".into(),
            label: "bgm".into(),
            path: "/tmp/bgm.mp3".into(),
            start_ms: 4_000,
            duration_ms: 4_000,
            source_in_ms: 0,
            source_duration_ms: 10_000,
            speed: 1.0,
            volume: 0.8,
            muted: false,
            locked: false,
            fade_in_ms: 0,
            fade_out_ms: 0,
            gain_points: vec![],
            subtitle_cue_id: None,
            voice_name: None,
            provider: None,
            stem_origin: None,
            waveform_peaks: vec![],
        };
        let f = curve.filter(&clip);
        // 孤立的系统播报段必须同时进入基底 volume 层和系统保护 volume 层，合计达到完整 system_gain
        assert_eq!(f.matches(",volume='").count(), 2, "expected base + system volume filters, got {f}");
    }
}
