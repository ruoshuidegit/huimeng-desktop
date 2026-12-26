//! 合流前 AI 成片音质精修策略与 FFmpeg 分轨滤镜构造器。
//!
//! 本模块所有滤镜默认关闭且非破坏，仅在导出合流前分别作用于：
//! 1. 主轨原声各片段 `[a{i}]`（切点隔离降噪 + 温和气口向下扩展，保护物理瞬态）；
//! 2. 合并后的原声总线 `[aorig_raw]`（严格限定在 `webrtc_vad` + 字幕双核实的对白窗内执行 EQ 去闷、去齿及可选回忆/电话空间滤波）；
//! 3. 环境轨 `[aamb_raw]`（`<1000Hz` / 静室 `<480Hz` 低通净化连续底床）。
use super::{
    draft::merge_intervals,
    ffmpeg::FfmpegTools,
    model::{AudioMixSettings, EditorError, ProjectFile},
};
use std::fs;
use std::path::{Path, PathBuf};

pub const DSP_SAMPLE_RATE: u32 = 48_000;
const MAX_SPANS_PER_EXPR: usize = 16;
const DIALOGUE_PAD_MS: u64 = 120;
const MIN_VERIFIED_SPAN_MS: u64 = 120;
const COALESCE_GAP_MS: u64 = 320;
const DEFAULT_AMBIENT_LPF_HZ: u32 = 1000;
const MIN_AMBIENT_LPF_HZ: u32 = 480;
const MAX_AMBIENT_LPF_HZ: u32 = 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioFinishPreset {
    Off,
    GentleDenoise,
    CinemaVocal,
}

impl AudioFinishPreset {
    pub fn from_option(raw: Option<&str>) -> Self {
        match raw.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
            Some("gentle_denoise") => Self::GentleDenoise,
            Some("cinema_vocal") => Self::CinemaVocal,
            _ => Self::Off,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::GentleDenoise => "gentle_denoise",
            Self::CinemaVocal => "cinema_vocal",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DialogueSpaceFilter {
    Off,
    Flashback,
    Phone,
}

impl DialogueSpaceFilter {
    pub fn from_option(raw: Option<&str>) -> Self {
        match raw.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
            Some("flashback") => Self::Flashback,
            Some("phone") => Self::Phone,
            _ => Self::Off,
        }
    }
}

pub fn parse_preset_param(raw: Option<&str>) -> Result<Option<String>, EditorError> {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    match s.to_ascii_lowercase().as_str() {
        "off" => Ok(None),
        "gentle_denoise" => Ok(Some("gentle_denoise".to_string())),
        "cinema_vocal" => Ok(Some("cinema_vocal".to_string())),
        other => Err(EditorError::invalid_input(format!(
            "不支持的音质精修预设: {other}"
        ))),
    }
}

pub fn parse_space_filter_param(raw: Option<&str>) -> Result<Option<String>, EditorError> {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    match s.to_ascii_lowercase().as_str() {
        "off" => Ok(None),
        "flashback" => Ok(Some("flashback".to_string())),
        "phone" => Ok(Some("phone".to_string())),
        other => Err(EditorError::invalid_input(format!(
            "不支持的对白空间滤镜: {other}"
        ))),
    }
}

/// 解析环境轨低通截止频率（480..=1000 Hz）；预设关闭时返回 `None`。
pub fn resolve_ambient_lpf_hz(mix: &AudioMixSettings) -> Option<u32> {
    if AudioFinishPreset::from_option(mix.audio_finish_preset.as_deref()) == AudioFinishPreset::Off
    {
        return None;
    }
    Some(
        mix.ambient_bed_lpf_hz
            .unwrap_or(DEFAULT_AMBIENT_LPF_HZ)
            .clamp(MIN_AMBIENT_LPF_HZ, MAX_AMBIENT_LPF_HZ),
    )
}

/// 按片段切点隔离构建轻度 FFT 降噪 + 温和气口向下扩展链（保护巴掌、关门等瞬态）。
pub fn build_cut_denoise_chain(preset: AudioFinishPreset) -> String {
    match preset {
        AudioFinishPreset::Off => String::new(),
        AudioFinishPreset::GentleDenoise => {
            ",afftdn=nr=7:nf=-48:tn=1:gs=6,agate=detection=peak:attack=1.5:release=140:threshold=0.004:ratio=1.8:range=0.45:knee=4.0".to_string()
        }
        AudioFinishPreset::CinemaVocal => {
            ",afftdn=nr=10:nf=-44:tn=1:gs=8,agate=detection=peak:attack=1.5:release=150:threshold=0.006:ratio=2.2:range=0.32:knee=4.0".to_string()
        }
    }
}

fn coalesce_spans(mut spans: Vec<(u64, u64)>, gap_ms: u64) -> Vec<(u64, u64)> {
    spans.retain(|&(s, e)| e > s);
    let merged = merge_intervals(spans);
    let mut out: Vec<(u64, u64)> = Vec::with_capacity(merged.len());
    for (s, e) in merged {
        if let Some(last) = out.last_mut().filter(|v| s <= v.1.saturating_add(gap_ms)) {
            last.1 = last.1.max(e);
        } else {
            out.push((s, e));
        }
    }
    out
}

/// 仅保留 `vad_spans` 与扩展 `pad_ms` 后的 `subtitle_spans` 的交集，杜绝无双核实时的盲修。
pub fn intersect_verified_dialogue_spans(
    vad_spans: &[(u64, u64)],
    subtitle_spans: &[(u64, u64)],
    pad_ms: u64,
) -> Vec<(u64, u64)> {
    if vad_spans.is_empty() || subtitle_spans.is_empty() {
        return Vec::new();
    }
    let norm_vad = merge_intervals(
        vad_spans
            .iter()
            .copied()
            .filter(|&(s, e)| e > s)
            .collect(),
    );
    let padded_subs = merge_intervals(
        subtitle_spans
            .iter()
            .copied()
            .filter(|&(s, e)| e > s)
            .map(|(s, e)| (s.saturating_sub(pad_ms), e.saturating_add(pad_ms)))
            .collect(),
    );
    let mut hits = Vec::new();
    for (vs, ve) in norm_vad {
        for &(ss, se) in &padded_subs {
            if se <= vs {
                continue;
            }
            if ss >= ve {
                break;
            }
            let s = vs.max(ss);
            let e = ve.min(se);
            if e.saturating_sub(s) >= MIN_VERIFIED_SPAN_MS {
                hits.push((s, e));
            }
        }
    }
    coalesce_spans(hits, COALESCE_GAP_MS)
}

/// 收集全片经 `webrtc_vad` + 字幕时间戳双核实的对白窗，并按跳时黑场插入偏移映射至成片时间轴。
pub fn resolve_verified_dialogue_spans<F>(
    project: &ProjectFile,
    tools: &FfmpegTools,
    shift_after_jumps: F,
) -> Result<Vec<(u64, u64)>, EditorError>
where
    F: Fn(u64) -> u64,
{
    let mix = &project.audio_mix;
    let preset = AudioFinishPreset::from_option(mix.audio_finish_preset.as_deref());
    let space = DialogueSpaceFilter::from_option(mix.dialogue_space_filter.as_deref());
    if preset == AudioFinishPreset::Off && space == DialogueSpaceFilter::Off {
        return Ok(Vec::new());
    }
    if project.subtitles.is_empty() {
        return Ok(Vec::new());
    }
    let (a1_muted, a1_vol, _) = super::model::effective_audio_track_state(project, "a1");
    let (a2_muted, a2_vol, _) = super::model::effective_audio_track_state(project, "a2");
    let has_orig = !a1_muted && a1_vol > 0.001;
    let sep_dub_clips: Vec<_> = if !has_orig && !a2_muted && a2_vol > 0.001 {
        project
            .audio_clips
            .iter()
            .filter(|c| {
                c.track_id == "a2"
                    && !c.muted
                    && c.volume > 0.001
                    && c.duration_ms > 0
                    && c.stem_origin.as_deref() == Some("separated")
            })
            .collect()
    } else {
        Vec::new()
    };

    let mut verified_all = Vec::new();
    if has_orig {
        let Some(track) = project
            .primary_video_track()
            .filter(|t| !t.muted && t.volume > 0.001)
        else {
            return Ok(Vec::new());
        };
        for clip in track.clips.iter().filter(|c| !c.muted && c.volume > 0.001) {
            let Some(asset) = project.find_media(&clip.media_id).filter(|a| a.has_audio) else {
                continue;
            };
            let clip_start = clip.start_ms;
            let clip_end = clip.end_ms();
            let sub_tl: Vec<(u64, u64)> = project
                .subtitles
                .iter()
                .map(|sub| (sub.start_ms.max(clip_start), sub.end_ms.min(clip_end)))
                .filter(|&(s, e)| e > s)
                .collect();
            if sub_tl.is_empty() {
                continue;
            }
            let rate = clip.speed.max(0.1);
            let src_spans = super::dialogue::scan(
                tools,
                Path::new(&asset.path),
                clip.source_in_ms,
                clip.source_used_ms(),
            )?;
            let vad_tl: Vec<(u64, u64)> = src_spans
                .into_iter()
                .filter_map(|(a, b)| {
                    let s = clip_start.saturating_add((a as f64 / rate).round() as u64);
                    let e = clip_start
                        .saturating_add((b as f64 / rate).round() as u64)
                        .min(clip_end);
                    (e > s).then_some((s, e))
                })
                .collect();
            let verified = intersect_verified_dialogue_spans(&vad_tl, &sub_tl, DIALOGUE_PAD_MS);
            let has_jumps = !project.time_jump_shifts_ms().is_empty();
            for (s, e) in verified {
                if has_jumps {
                    if let Some((ss, se)) = project.shift_interval_for_time_jumps(s, e) {
                        verified_all.push((ss, se));
                    }
                } else {
                    let ss = shift_after_jumps(s);
                    let se = shift_after_jumps(e);
                    if se > ss {
                        verified_all.push((ss, se));
                    }
                }
            }
        }
    } else if !sep_dub_clips.is_empty() {
        for clip in sep_dub_clips {
            let clip_start = clip.start_ms;
            let clip_end = clip.end_ms();
            let sub_tl: Vec<(u64, u64)> = project
                .subtitles
                .iter()
                .map(|sub| (sub.start_ms.max(clip_start), sub.end_ms.min(clip_end)))
                .filter(|&(s, e)| e > s)
                .collect();
            if sub_tl.is_empty() {
                continue;
            }
            let rate = clip.speed.max(0.1);
            let src_spans = super::dialogue::scan(
                tools,
                Path::new(&clip.path),
                clip.source_in_ms,
                clip.effective_source_duration_ms(),
            )?;
            let vad_tl: Vec<(u64, u64)> = src_spans
                .into_iter()
                .filter_map(|(a, b)| {
                    let s = clip_start.saturating_add((a as f64 / rate).round() as u64);
                    let e = clip_start
                        .saturating_add((b as f64 / rate).round() as u64)
                        .min(clip_end);
                    (e > s).then_some((s, e))
                })
                .collect();
            let verified = intersect_verified_dialogue_spans(&vad_tl, &sub_tl, DIALOGUE_PAD_MS);
            let has_jumps = !project.time_jump_shifts_ms().is_empty();
            for (s, e) in verified {
                if has_jumps {
                    if let Some((ss, se)) = project.shift_interval_for_time_jumps(s, e) {
                        verified_all.push((ss, se));
                    }
                } else {
                    let ss = shift_after_jumps(s);
                    let se = shift_after_jumps(e);
                    if se > ss {
                        verified_all.push((ss, se));
                    }
                }
            }
        }
    } else {
        return Ok(Vec::new());
    }
    Ok(coalesce_spans(verified_all, COALESCE_GAP_MS))
}

/// 构造仅在双核实对白窗内启用的 EQ / 去齿 / 空间滤波链。
/// 严格只使用支持 FFmpeg timeline `enable` 的滤镜（`equalizer`、`deesser`、`highpass`、`lowpass`）。
pub fn build_verified_dialogue_filter_chain(
    preset: AudioFinishPreset,
    space_filter: DialogueSpaceFilter,
    verified_spans_ms: &[(u64, u64)],
) -> String {
    if verified_spans_ms.is_empty()
        || (preset == AudioFinishPreset::Off && space_filter == DialogueSpaceFilter::Off)
    {
        return String::new();
    }
    let mut chain = String::new();
    for chunk in verified_spans_ms.chunks(MAX_SPANS_PER_EXPR) {
        let en = chunk
            .iter()
            .map(|&(s, e)| {
                format!(
                    "between(t,{:.3},{:.3})",
                    s as f64 / 1000.0,
                    e as f64 / 1000.0
                )
            })
            .collect::<Vec<_>>()
            .join("+");
        match preset {
            AudioFinishPreset::Off => {}
            AudioFinishPreset::GentleDenoise => {
                chain.push_str(&format!(
                    ",equalizer=f=350:t=q:w=1.2:g=-2.0:enable='{en}'"
                ));
                chain.push_str(&format!(
                    ",deesser=i=0.25:m=0.45:f=0.55:s=o:enable='{en}'"
                ));
            }
            AudioFinishPreset::CinemaVocal => {
                chain.push_str(&format!(",highpass=f=80:enable='{en}'"));
                chain.push_str(&format!(
                    ",equalizer=f=350:t=q:w=1.1:g=-3.0:enable='{en}'"
                ));
                chain.push_str(&format!(
                    ",deesser=i=0.40:m=0.50:f=0.55:s=o:enable='{en}'"
                ));
            }
        }
        match space_filter {
            DialogueSpaceFilter::Off => {}
            DialogueSpaceFilter::Flashback => {
                chain.push_str(&format!(
                    ",highpass=f=220:enable='{en}',lowpass=f=3600:enable='{en}',equalizer=f=900:t=q:w=1.1:g=-2.5:enable='{en}'"
                ));
            }
            DialogueSpaceFilter::Phone => {
                chain.push_str(&format!(
                    ",highpass=f=340:enable='{en}',lowpass=f=3100:enable='{en}',equalizer=f=1800:t=q:w=1.4:g=2.5:enable='{en}'"
                ));
            }
        }
    }
    chain
}

/// 构造 `a4` 环境轨低通胶水滤镜（钳位 `480..=1000 Hz`）。
pub fn build_ambient_glue_filter(lpf_hz: Option<u32>) -> String {
    match lpf_hz {
        Some(hz) => format!(",lowpass=f={}", hz.clamp(MIN_AMBIENT_LPF_HZ, MAX_AMBIENT_LPF_HZ)),
        None => String::new(),
    }
}

// ---------- Phase P3-b: 分轨 f32 PCM 纯 Rust DSP 母带（cinema_vocal 预设） ----------

#[derive(Clone, Copy)]
struct Biquad {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    z1: f64,
    z2: f64,
}

impl Biquad {
    /// RBJ 常 0 dB 峰值带通（中心频率处增益 = 1、相移 = 0°），用于相位相干的动态衰减 `x - k * bp(x)`。
    fn bandpass_0db(fs: f64, f0: f64, q: f64) -> Self {
        let omega = 2.0 * std::f64::consts::PI * (f0 / fs).clamp(1e-4, 0.48);
        let alpha = omega.sin() / (2.0 * q.max(0.1));
        let a0 = 1.0 + alpha;
        Self {
            b0: alpha / a0,
            b1: 0.0,
            b2: -alpha / a0,
            a1: (-2.0 * omega.cos()) / a0,
            a2: (1.0 - alpha) / a0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    /// 二阶 Butterworth 高通（`Q = 1/sqrt(2)`），用于 `<120Hz` Side 声道超低频相位锚定。
    fn highpass_butterworth(fs: f64, f0: f64) -> Self {
        let omega = 2.0 * std::f64::consts::PI * (f0 / fs).clamp(1e-4, 0.48);
        let cos_w = omega.cos();
        let alpha = omega.sin() / (2.0 * std::f64::consts::FRAC_1_SQRT_2);
        let a0 = 1.0 + alpha;
        let b0 = ((1.0 + cos_w) * 0.5) / a0;
        Self {
            b0,
            b1: -(1.0 + cos_w) / a0,
            b2: b0,
            a1: (-2.0 * cos_w) / a0,
            a2: (1.0 - alpha) / a0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    #[inline]
    fn process(&mut self, x: f64) -> f64 {
        let y = self.b0 * x + self.z1;
        self.z1 = self.b1 * x - self.a1 * y + self.z2;
        self.z2 = self.b2 * x - self.a2 * y;
        y
    }
}

fn coeff_ms(ms: f64, sample_rate: u32) -> f64 {
    let tau = (ms / 1000.0).max(1e-4) * (sample_rate.max(1) as f64);
    (-1.0 / tau).exp()
}

fn build_dialogue_gate(
    total_frames: usize,
    sample_rate: u32,
    verified_spans_ms: &[(u64, u64)],
) -> Vec<f32> {
    let mut gate = vec![0.0_f32; total_frames];
    if total_frames == 0 || verified_spans_ms.is_empty() || sample_rate == 0 {
        return gate;
    }
    let ramp = ((sample_rate as usize) * 25 / 1000).max(1);
    for &(s_ms, e_ms) in verified_spans_ms {
        if e_ms <= s_ms {
            continue;
        }
        let s = ((s_ms as u128 * sample_rate as u128) / 1000) as usize;
        let e = (((e_ms as u128 * sample_rate as u128) / 1000) as usize).min(total_frames);
        if s >= e {
            continue;
        }
        let span_len = e - s;
        let r = ramp.min(span_len / 2).max(1);
        for i in 0..span_len {
            let g = if i < r {
                (i as f32) / (r as f32)
            } else if i + r >= span_len {
                ((span_len - 1 - i) as f32) / (r as f32)
            } else {
                1.0
            };
            let idx = s + i;
            if g > gate[idx] {
                gate[idx] = g;
            }
        }
    }
    gate
}

/// 对原声总线执行四段 AI 声码器高频金属毛刺动态抑振（2.25–4.9kHz / 6.2–8.4kHz）
/// 与柔和稳态人声压缩（严格限定在双核实对白窗 `verified_spans_ms` 内，无窗直接跳过）。
pub fn process_dialogue_vocoder_dsp(
    pcm: &mut [[f32; 2]],
    sample_rate: u32,
    verified_spans_ms: &[(u64, u64)],
) {
    if pcm.is_empty() || verified_spans_ms.is_empty() || sample_rate == 0 {
        return;
    }
    let fs = sample_rate as f64;
    let gate = build_dialogue_gate(pcm.len(), sample_rate, verified_spans_ms);

    let band_specs: [(f64, f64, f64, f64); 4] = [
        (2450.0, 3.2, 0.24, 4.0),
        (3450.0, 3.0, 0.22, 4.5),
        (4450.0, 3.2, 0.20, 4.5),
        (7200.0, 2.6, 0.16, 4.5),
    ];
    let mut bands_l = band_specs.map(|(f0, q, _, _)| Biquad::bandpass_0db(fs, f0, q));
    let mut bands_r = band_specs.map(|(f0, q, _, _)| Biquad::bandpass_0db(fs, f0, q));
    let mut band_pow = [0.0_f64; 4];
    let mut cut_db_state = [0.0_f64; 4];

    let bb_atk = coeff_ms(15.0, sample_rate);
    let bb_rel = coeff_ms(90.0, sample_rate);
    let b_atk = coeff_ms(12.0, sample_rate);
    let b_rel = coeff_ms(85.0, sample_rate);
    let mut bb_pow = 0.0_f64;

    let comp_atk = coeff_ms(12.0, sample_rate);
    let comp_rel = coeff_ms(120.0, sample_rate);
    let mut comp_gr_db = 0.0_f64;
    let thresh_db = -14.0_f64;
    let ratio = 1.8_f64;
    let knee_db = 6.0_f64;
    let half_knee = knee_db * 0.5;
    let slope = 1.0 - 1.0 / ratio;

    for (i, frame) in pcm.iter_mut().enumerate() {
        let mut l = frame[0] as f64;
        let mut r = frame[1] as f64;
        let g = gate[i] as f64;

        let inst_pow = 0.5 * (l * l + r * r);
        let c_bb = if inst_pow > bb_pow { bb_atk } else { bb_rel };
        bb_pow = c_bb * bb_pow + (1.0 - c_bb) * inst_pow;
        let bb_rms = bb_pow.sqrt();

        for b in 0..4 {
            let bl = bands_l[b].process(l);
            let br = bands_r[b].process(r);
            let bp = 0.5 * (bl * bl + br * br);
            let c_b = if bp > band_pow[b] { b_atk } else { b_rel };
            band_pow[b] = c_b * band_pow[b] + (1.0 - c_b) * bp;
            let b_rms = band_pow[b].sqrt();

            let (_, _, ratio_thresh, max_cut_db) = band_specs[b];
            let target_cut = if bb_rms > 0.005 {
                let ref_level = (bb_rms * ratio_thresh).max(1e-6);
                let excess = ((b_rms / ref_level) - 1.0).clamp(0.0, 1.0);
                excess * max_cut_db
            } else {
                0.0
            };
            let c_cut = if target_cut > cut_db_state[b] { b_atk } else { b_rel };
            cut_db_state[b] = c_cut * cut_db_state[b] + (1.0 - c_cut) * target_cut;

            if g > 1e-4 && cut_db_state[b] > 1e-3 {
                let k = (1.0 - 10.0_f64.powf(-cut_db_state[b] / 20.0)) * g;
                l -= k * bl;
                r -= k * br;
            }
        }

        // 柔和稳态压缩（线性增益调节，无 tanh 谐波削波）。
        let post_env = l.abs().max(r.abs()).max(1e-6);
        let db = 20.0 * post_env.log10();
        let over = db - thresh_db;
        let target_gr = if over <= -half_knee {
            0.0
        } else if over >= half_knee {
            over * slope
        } else {
            let x = over + half_knee;
            slope * (x * x) / (2.0 * knee_db)
        };
        let c_comp = if target_gr > comp_gr_db { comp_atk } else { comp_rel };
        comp_gr_db = c_comp * comp_gr_db + (1.0 - c_comp) * target_gr;
        if g > 1e-4 && comp_gr_db > 1e-3 {
            let comp_lin = 10.0_f64.powf(-comp_gr_db / 20.0);
            let applied = 1.0 + g * (comp_lin - 1.0);
            l *= applied;
            r *= applied;
        }

        frame[0] = l as f32;
        frame[1] = r as f32;
    }
}

/// 根据原声（仅双核实对白窗内）与独立配音轨计算 `[0.0, 1.0]` 平滑人声侧链包络。
pub fn compute_speech_sidechain_env(
    orig: Option<&[[f32; 2]]>,
    dub: Option<&[[f32; 2]]>,
    total_frames: usize,
    sample_rate: u32,
    verified_spans_ms: &[(u64, u64)],
) -> Vec<f32> {
    let mut env = vec![0.0_f32; total_frames];
    if total_frames == 0 || sample_rate == 0 {
        return env;
    }
    let gate = build_dialogue_gate(total_frames, sample_rate, verified_spans_ms);
    let speech_lin_thresh = 10.0_f64.powf(-36.0 / 20.0);
    let det_rel = coeff_ms(40.0, sample_rate);
    let atk = coeff_ms(80.0, sample_rate);
    let rel = coeff_ms(260.0, sample_rate);
    let mut det_pow = 0.0_f64;
    let mut smoothed = 0.0_f64;

    for i in 0..total_frames {
        let mut active_pow = 0.0_f64;
        if let Some(buf) = orig {
            if i < buf.len() && gate[i] > 0.05 {
                let [l, r] = buf[i];
                let p = 0.5 * ((l as f64) * (l as f64) + (r as f64) * (r as f64));
                active_pow = active_pow.max(p);
            }
        }
        if let Some(buf) = dub {
            let gate_ok = orig.is_some() || verified_spans_ms.is_empty() || gate[i] > 0.05;
            if i < buf.len() && gate_ok {
                let [l, r] = buf[i];
                let p = 0.5 * ((l as f64) * (l as f64) + (r as f64) * (r as f64));
                active_pow = active_pow.max(p);
            }
        }
        det_pow = if active_pow > det_pow {
            active_pow
        } else {
            det_rel * det_pow + (1.0 - det_rel) * active_pow
        };
        let target = if det_pow.sqrt() > speech_lin_thresh {
            1.0
        } else {
            0.0
        };
        let c = if target > smoothed { atk } else { rel };
        smoothed = c * smoothed + (1.0 - c) * target;
        env[i] = smoothed as f32;
    }
    env
}

/// DSP 版 M/S 中置人声关键带柔和让位（`-3.2 dB @ 1200 Hz, Q=0.55`）
/// 与 `<120 Hz` Side 超低频单声道相位锚定（完整保留 `>180 Hz` 立体声宽度）。
pub fn process_bgm_ms_duck_and_mono_anchor(
    bgm: &mut [[f32; 2]],
    sidechain_speech_env: &[f32],
    sample_rate: u32,
) {
    if bgm.is_empty() || sample_rate == 0 {
        return;
    }
    let fs = sample_rate as f64;
    let mut bp_mid = Biquad::bandpass_0db(fs, 1200.0, 0.55);
    let mut hpf_side_120 = Biquad::highpass_butterworth(fs, 120.0);
    let max_dip_k = 1.0 - 10.0_f64.powf(-3.2 / 20.0);

    for (i, frame) in bgm.iter_mut().enumerate() {
        let l = frame[0] as f64;
        let r = frame[1] as f64;
        let m = 0.5 * (l + r);
        let s = 0.5 * (l - r);

        let sc = sidechain_speech_env
            .get(i)
            .copied()
            .unwrap_or(0.0)
            .clamp(0.0, 1.0) as f64;
        let m_band = bp_mid.process(m);
        let m_out = m - sc * max_dip_k * m_band;
        let s_out = hpf_side_120.process(s);

        frame[0] = (m_out + s_out) as f32;
        frame[1] = (m_out - s_out) as f32;
    }
}

/// 透明线性峰值限幅器（瞬时起振、`80ms` 释放，严格禁用 `tanh` 软削波）。
pub fn apply_linear_ceiling_limiter(pcm: &mut [[f32; 2]], sample_rate: u32, ceiling: f32) {
    if pcm.is_empty() || sample_rate == 0 {
        return;
    }
    let ceil = (ceiling as f64).clamp(0.1, 1.0);
    let rel = coeff_ms(80.0, sample_rate);
    let mut gain = 1.0_f64;
    for frame in pcm.iter_mut() {
        let l = if frame[0].is_finite() { frame[0] as f64 } else { 0.0 };
        let r = if frame[1].is_finite() { frame[1] as f64 } else { 0.0 };
        let peak = l.abs().max(r.abs());
        let needed = if peak > ceil { ceil / peak } else { 1.0 };
        gain = if needed < gain {
            needed
        } else {
            rel * gain + (1.0 - rel) * 1.0
        };
        let gl = (l * gain).clamp(-ceil, ceil);
        let gr = (r * gain).clamp(-ceil, ceil);
        frame[0] = gl as f32;
        frame[1] = gr as f32;
    }
}

pub fn read_f32le_stereo(path: &Path, expected_frames: usize) -> Result<Vec<[f32; 2]>, EditorError> {
    let bytes = fs::read(dunce::simplified(path))
        .map_err(|e| EditorError::io_error(format!("读取分轨 PCM 失败: {e}")))?;
    let mut out = vec![[0.0_f32; 2]; expected_frames];
    let avail = (bytes.len() / 8).min(expected_frames);
    for (i, chunk) in bytes[..avail * 8].chunks_exact(8).enumerate() {
        let l = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        let r = f32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
        out[i] = [
            if l.is_finite() { l } else { 0.0 },
            if r.is_finite() { r } else { 0.0 },
        ];
    }
    Ok(out)
}

pub fn write_f32_stereo_wav(
    path: &Path,
    pcm: &[[f32; 2]],
    sample_rate: u32,
) -> Result<(), EditorError> {
    let data_bytes = (pcm.len() * 8) as u32;
    let riff_size = 36u32.saturating_add(data_bytes);
    let mut out = Vec::with_capacity(44 + pcm.len() * 8);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&3u16.to_le_bytes()); // WAVE_FORMAT_IEEE_FLOAT
    out.extend_from_slice(&2u16.to_le_bytes()); // Stereo
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&(sample_rate * 8).to_le_bytes());
    out.extend_from_slice(&8u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());
    for &[l, r] in pcm {
        let lc = if l.is_finite() { l } else { 0.0 };
        let rc = if r.is_finite() { r } else { 0.0 };
        out.extend_from_slice(&lc.to_le_bytes());
        out.extend_from_slice(&rc.to_le_bytes());
    }
    let clean = dunce::simplified(path);
    if let Some(parent) = clean.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| EditorError::io_error(format!("创建母带临时目录失败: {e}")))?;
    }
    fs::write(clean, out).map_err(|e| EditorError::io_error(format!("写入浮点母带 WAV 失败: {e}")))
}

#[derive(Debug, Default)]
pub struct MasterBusPaths {
    pub orig: Option<PathBuf>,
    pub dub: Option<PathBuf>,
    pub bgm: Option<PathBuf>,
    pub amb: Option<PathBuf>,
    pub extra: Vec<PathBuf>,
}

/// 安静间隙被动式高频去嘶（零过冲一阶低通混合：`fc = 2600 Hz, k_max = 0.70`）。
/// 仅在 `-32 dBFS` 以下的安静气口平滑压低 `4–8 kHz` 高频底噪；
/// 遇到 `-24 dBFS` 以上的人声或物理瞬态时快速归零，100% 保留全频清晰度。
pub fn apply_quiet_gap_hf_dehiss(pcm: &mut [[f32; 2]], sample_rate: u32) {
    if pcm.is_empty() || sample_rate == 0 {
        return;
    }
    let dt = 1.0 / sample_rate as f64;
    let rc = 1.0 / (2.0 * std::f64::consts::PI * 2600.0);
    let alpha = dt / (rc + dt);
    let mut lpf_state = [0.0_f64; 2];

    let env_atk = coeff_ms(2.0, sample_rate);
    let env_rel = coeff_ms(120.0, sample_rate);
    let k_atk = coeff_ms(30.0, sample_rate);
    let k_rel = coeff_ms(12.0, sample_rate);
    let mut env = 0.0_f64;
    let mut k = 0.0_f64;

    const LOW_THRESH: f64 = 0.025; // ~ -32 dBFS
    const HIGH_THRESH: f64 = 0.063; // ~ -24 dBFS
    const MAX_BLEND: f64 = 0.70;

    for frame in pcm.iter_mut() {
        let l = if frame[0].is_finite() { frame[0] as f64 } else { 0.0 };
        let r = if frame[1].is_finite() { frame[1] as f64 } else { 0.0 };
        let level = l.abs().max(r.abs());
        let c_env = if level > env { env_atk } else { env_rel };
        env = c_env * env + (1.0 - c_env) * level;

        let target_k = if env <= LOW_THRESH {
            MAX_BLEND
        } else if env >= HIGH_THRESH {
            0.0
        } else {
            MAX_BLEND * (HIGH_THRESH - env) / (HIGH_THRESH - LOW_THRESH)
        };
        let c_k = if target_k > k { k_atk } else { k_rel };
        k = c_k * k + (1.0 - c_k) * target_k;

        // 始终更新低通状态，避免气口切换瞬间产生台阶或爆音。
        lpf_state[0] += alpha * (l - lpf_state[0]);
        lpf_state[1] += alpha * (r - lpf_state[1]);

        frame[0] = ((1.0 - k) * l + k * lpf_state[0]) as f32;
        frame[1] = ((1.0 - k) * r + k * lpf_state[1]) as f32;
    }
}

/// 读取分轨 `f32le` PCM，执行 P3-b 纯 Rust DSP 处理，线性合流限幅并写入 32-bit float WAV。
pub fn master_buses_pcm_f32(
    buses: &MasterBusPaths,
    verified_dialogue_spans_ms: &[(u64, u64)],
    total_frames: usize,
    out_wav: &Path,
) -> Result<(), EditorError> {
    let mut orig = match buses.orig.as_deref() {
        Some(p) => Some(read_f32le_stereo(p, total_frames)?),
        None => None,
    };
    let mut dub = match buses.dub.as_deref() {
        Some(p) => Some(read_f32le_stereo(p, total_frames)?),
        None => None,
    };
    let mut bgm = match buses.bgm.as_deref() {
        Some(p) => Some(read_f32le_stereo(p, total_frames)?),
        None => None,
    };
    let amb = match buses.amb.as_deref() {
        Some(p) => Some(read_f32le_stereo(p, total_frames)?),
        None => None,
    };

    if let Some(ref mut orig_buf) = orig {
        process_dialogue_vocoder_dsp(orig_buf, DSP_SAMPLE_RATE, verified_dialogue_spans_ms);
        apply_quiet_gap_hf_dehiss(orig_buf, DSP_SAMPLE_RATE);
    } else if let Some(ref mut dub_buf) = dub {
        process_dialogue_vocoder_dsp(dub_buf, DSP_SAMPLE_RATE, verified_dialogue_spans_ms);
        apply_quiet_gap_hf_dehiss(dub_buf, DSP_SAMPLE_RATE);
    }
    if let Some(ref mut bgm_buf) = bgm {
        let speech_env = compute_speech_sidechain_env(
            orig.as_deref(),
            dub.as_deref(),
            total_frames,
            DSP_SAMPLE_RATE,
            verified_dialogue_spans_ms,
        );
        process_bgm_ms_duck_and_mono_anchor(bgm_buf, &speech_env, DSP_SAMPLE_RATE);
    }

    let mut master = vec![[0.0_f32; 2]; total_frames];
    let add_bus = |dst: &mut [[f32; 2]], src: &[[f32; 2]]| {
        for (d, s) in dst.iter_mut().zip(src.iter()) {
            d[0] += s[0];
            d[1] += s[1];
        }
    };
    if let Some(ref b) = orig {
        add_bus(&mut master, b);
    }
    if let Some(ref b) = dub {
        add_bus(&mut master, b);
    }
    if let Some(ref b) = bgm {
        add_bus(&mut master, b);
    }
    if let Some(ref b) = amb {
        add_bus(&mut master, b);
    }
    for extra_path in &buses.extra {
        let b = read_f32le_stereo(extra_path, total_frames)?;
        add_bus(&mut master, &b);
    }

    apply_linear_ceiling_limiter(&mut master, DSP_SAMPLE_RATE, 0.98);
    write_f32_stereo_wav(out_wav, &master, DSP_SAMPLE_RATE)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn off_preset_produces_empty_chains_and_no_ambient_lpf() {
        let mix = AudioMixSettings::default();
        assert_eq!(AudioFinishPreset::Off.as_str(), "off");
        assert_eq!(build_cut_denoise_chain(AudioFinishPreset::Off), "");
        assert_eq!(
            build_verified_dialogue_filter_chain(
                AudioFinishPreset::Off,
                DialogueSpaceFilter::Off,
                &[(500, 1500)]
            ),
            ""
        );
        assert_eq!(resolve_ambient_lpf_hz(&mix), None);
        assert_eq!(build_ambient_glue_filter(None), "");
    }

    #[test]
    fn missing_vad_or_subtitle_spans_strictly_skips_dialogue_eq() {
        assert!(intersect_verified_dialogue_spans(&[], &[(0, 2000)], 120).is_empty());
        assert!(intersect_verified_dialogue_spans(&[(0, 2000)], &[], 120).is_empty());
        assert_eq!(
            build_verified_dialogue_filter_chain(
                AudioFinishPreset::CinemaVocal,
                DialogueSpaceFilter::Phone,
                &[]
            ),
            ""
        );
    }

    #[test]
    fn intersects_with_padding_coalesces_and_chunks_enable_expressions() {
        let vad = vec![(500, 900), (1100, 1600), (4000, 4080)];
        let subs = vec![(600, 1500), (3900, 4200)];
        let verified = intersect_verified_dialogue_spans(&vad, &subs, 120);
        // (500..900) and (1100..1600) gap 200ms <= 320ms -> coalesced to (500..1600); 80ms hit dropped.
        assert_eq!(verified, vec![(500, 1600)]);

        let many: Vec<(u64, u64)> = (0..18).map(|i| (i * 1000, i * 1000 + 500)).collect();
        let chain = build_verified_dialogue_filter_chain(
            AudioFinishPreset::GentleDenoise,
            DialogueSpaceFilter::Off,
            &many,
        );
        assert_eq!(chain.matches("equalizer=f=350").count(), 2);
        assert_eq!(chain.matches("deesser=i=0.25").count(), 2);
        assert!(chain.contains("between(t,0.000,0.500)+between(t,1.000,1.500)"));
        assert!(chain.contains("between(t,16.000,16.500)+between(t,17.000,17.500)"));
    }

    #[test]
    fn presets_and_space_filters_use_only_timeline_safe_filters() {
        let spans = vec![(1000, 2500)];
        let cinema_flash = build_verified_dialogue_filter_chain(
            AudioFinishPreset::CinemaVocal,
            DialogueSpaceFilter::Flashback,
            &spans,
        );
        assert!(cinema_flash.contains("highpass=f=80:enable="));
        assert!(cinema_flash.contains("equalizer=f=350:t=q:w=1.1:g=-3.0:enable="));
        assert!(cinema_flash.contains("deesser=i=0.40:m=0.50:f=0.55:s=o:enable="));
        assert!(cinema_flash.contains("highpass=f=220:enable="));
        assert!(cinema_flash.contains("lowpass=f=3600:enable="));
        assert!(!cinema_flash.contains("aecho"));
        assert!(!cinema_flash.contains("compand"));

        let phone = build_verified_dialogue_filter_chain(
            AudioFinishPreset::Off,
            DialogueSpaceFilter::Phone,
            &spans,
        );
        assert!(phone.contains("highpass=f=340:enable="));
        assert!(phone.contains("lowpass=f=3100:enable="));
        assert!(phone.contains("equalizer=f=1800:t=q:w=1.4:g=2.5:enable="));
        assert!(!phone.contains("aecho"));
        assert!(!phone.contains("compand"));

        let cut = build_cut_denoise_chain(AudioFinishPreset::GentleDenoise);
        assert!(cut.contains("afftdn=nr=7:nf=-48:tn=1:gs=6"));
        assert!(cut.contains("agate=detection=peak:attack=1.5"));
    }

    #[test]
    fn ambient_lpf_and_param_parsers_validate_and_clamp() {
        assert_eq!(parse_preset_param(None).unwrap(), None);
        assert_eq!(parse_preset_param(Some("off")).unwrap(), None);
        assert_eq!(
            parse_preset_param(Some("gentle_denoise")).unwrap(),
            Some("gentle_denoise".into())
        );
        assert!(parse_preset_param(Some("invalid_preset")).is_err());

        assert_eq!(parse_space_filter_param(Some("")).unwrap(), None);
        assert_eq!(
            parse_space_filter_param(Some("phone")).unwrap(),
            Some("phone".into())
        );
        assert!(parse_space_filter_param(Some("hall")).is_err());

        let mut mix = AudioMixSettings {
            audio_finish_preset: Some("cinema_vocal".into()),
            ..Default::default()
        };
        assert_eq!(resolve_ambient_lpf_hz(&mix), Some(1000));
        mix.ambient_bed_lpf_hz = Some(200);
        assert_eq!(resolve_ambient_lpf_hz(&mix), Some(480));
        mix.ambient_bed_lpf_hz = Some(2400);
        assert_eq!(resolve_ambient_lpf_hz(&mix), Some(1000));
        assert_eq!(build_ambient_glue_filter(Some(300)), ",lowpass=f=480");
    }

    fn rms_db_slice(pcm: &[[f32; 2]], ch: Option<usize>) -> f64 {
        let mut sum = 0.0_f64;
        let mut n = 0usize;
        for &[l, r] in pcm {
            match ch {
                Some(0) => {
                    let m = 0.5 * (l as f64 + r as f64);
                    sum += m * m;
                    n += 1;
                }
                Some(1) => {
                    let s = 0.5 * (l as f64 - r as f64);
                    sum += s * s;
                    n += 1;
                }
                _ => {
                    sum += (l as f64) * (l as f64) + (r as f64) * (r as f64);
                    n += 2;
                }
            }
        }
        20.0 * (sum / n.max(1) as f64).sqrt().max(1e-9).log10()
    }

    #[test]
    fn vocoder_dsp_suppresses_harsh_band_only_inside_verified_dialogue_spans() {
        let sr = DSP_SAMPLE_RATE;
        let len = sr as usize; // 1.0s
        let make_sig = || -> Vec<[f32; 2]> {
            (0..len)
                .map(|i| {
                    let t = i as f32 / sr as f32;
                    let s = 0.35 * (2.0 * std::f32::consts::PI * 3450.0 * t).sin();
                    [s, s]
                })
                .collect()
        };

        let orig = make_sig();
        let mut empty_span = orig.clone();
        process_dialogue_vocoder_dsp(&mut empty_span, sr, &[]);
        assert_eq!(empty_span, orig, "empty verified spans must never alter audio");

        let mut gated = orig.clone();
        process_dialogue_vocoder_dsp(&mut gated, sr, &[(200, 800)]);
        // Outside verified span (first 150ms) stays identical.
        assert_eq!(&gated[..7000], &orig[..7000]);
        // Inside steady center (400..700ms) attenuated by >= 1.5 dB.
        let before_db = rms_db_slice(&orig[19_200..33_600], None);
        let after_db = rms_db_slice(&gated[19_200..33_600], None);
        assert!(
            before_db - after_db >= 1.5,
            "expected >= 1.5 dB suppression on 3450Hz spike, got {:.2} dB",
            before_db - after_db
        );
    }

    #[test]
    fn bgm_ms_dsp_ducks_mid_vocal_band_preserves_side_width_and_anchors_sub_120hz() {
        let sr = DSP_SAMPLE_RATE;
        let len = sr as usize; // 1.0s
        let env = vec![1.0_f32; len];

        let mid_side_1200: Vec<[f32; 2]> = (0..len)
            .map(|i| {
                let t = i as f32 / sr as f32;
                let m = 0.3 * (2.0 * std::f32::consts::PI * 1200.0 * t).sin();
                let s = 0.25 * (2.0 * std::f32::consts::PI * 1200.0 * t).sin();
                [m + s, m - s]
            })
            .collect();
        let mut proc_1200 = mid_side_1200.clone();
        process_bgm_ms_duck_and_mono_anchor(&mut proc_1200, &env, sr);
        let mid_delta =
            rms_db_slice(&proc_1200[sr as usize / 4..], Some(0))
                - rms_db_slice(&mid_side_1200[sr as usize / 4..], Some(0));
        let side_delta =
            rms_db_slice(&proc_1200[sr as usize / 4..], Some(1))
                - rms_db_slice(&mid_side_1200[sr as usize / 4..], Some(1));
        assert!(
            (-3.8..=-2.5).contains(&mid_delta),
            "expected Mid dip in [-3.8, -2.5] dB, got {mid_delta:.2}"
        );
        assert!(
            side_delta.abs() <= 0.3,
            "expected Side 1200Hz width preserved within 0.3 dB, got {side_delta:.2}"
        );

        let sub_side: Vec<[f32; 2]> = (0..len)
            .map(|i| {
                let t = i as f32 / sr as f32;
                let s = 0.3 * (2.0 * std::f32::consts::PI * 60.0 * t).sin();
                [s, -s]
            })
            .collect();
        let mut proc_sub = sub_side.clone();
        process_bgm_ms_duck_and_mono_anchor(&mut proc_sub, &env, sr);
        let sub_drop =
            rms_db_slice(&sub_side[sr as usize / 4..], Some(1))
                - rms_db_slice(&proc_sub[sr as usize / 4..], Some(1));
        assert!(
            sub_drop >= 10.0,
            "expected 60Hz anti-phase Side attenuated >= 10 dB, got {sub_drop:.2}"
        );
    }

    #[test]
    fn linear_ceiling_limiter_clamps_peaks_without_nan_and_wav_roundtrips() {
        let mut pcm = vec![[1.8_f32, -1.5_f32], [f32::NAN, 0.4], [0.2, -0.3]];
        apply_linear_ceiling_limiter(&mut pcm, DSP_SAMPLE_RATE, 0.98);
        for &[l, r] in &pcm {
            assert!(l.is_finite() && r.is_finite());
            assert!(l.abs() <= 0.9801 && r.abs() <= 0.9801);
        }

        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("master.wav");
        write_f32_stereo_wav(&wav, &pcm, DSP_SAMPLE_RATE).unwrap();
        let raw = fs::read(&wav).unwrap();
        assert_eq!(&raw[0..4], b"RIFF");
        assert_eq!(&raw[8..12], b"WAVE");
        assert_eq!(u16::from_le_bytes([raw[20], raw[21]]), 3);
        assert_eq!(u16::from_le_bytes([raw[34], raw[35]]), 32);
        assert_eq!(raw.len(), 44 + pcm.len() * 8);
    }

    #[test]
    fn quiet_gap_hf_dehiss_cleans_hiss_and_preserves_loud_dialogue_and_transients() {
        let sr = DSP_SAMPLE_RATE;
        let len = sr as usize; // 1.0s
        let make_tone = |freq: f32, db: f32| -> Vec<[f32; 2]> {
            let amp = 10.0_f32.powf(db / 20.0) * std::f32::consts::SQRT_2;
            (0..len)
                .map(|i| {
                    let s = amp * (2.0 * std::f32::consts::PI * freq * i as f32 / sr as f32).sin();
                    [s, s]
                })
                .collect()
        };

        let quiet_hiss = make_tone(6000.0, -42.0);
        let mut quiet_out = quiet_hiss.clone();
        apply_quiet_gap_hf_dehiss(&mut quiet_out, sr);
        let hiss_drop = rms_db_slice(&quiet_hiss[sr as usize / 4..], None)
            - rms_db_slice(&quiet_out[sr as usize / 4..], None);
        assert!(
            hiss_drop >= 4.5,
            "expected quiet 6kHz hiss attenuated >= 4.5 dB, got {hiss_drop:.2} dB"
        );

        let loud_vocal = make_tone(6000.0, -12.0);
        let mut loud_out = loud_vocal.clone();
        apply_quiet_gap_hf_dehiss(&mut loud_out, sr);
        let loud_diff = (rms_db_slice(&loud_out[sr as usize / 4..], None)
            - rms_db_slice(&loud_vocal[sr as usize / 4..], None))
        .abs();
        assert!(
            loud_diff <= 0.3,
            "expected loud 6kHz speech preserved within 0.3 dB, got {loud_diff:.2} dB"
        );

        let room_warmth = make_tone(250.0, -42.0);
        let mut warm_out = room_warmth.clone();
        apply_quiet_gap_hf_dehiss(&mut warm_out, sr);
        let warm_diff = (rms_db_slice(&warm_out[sr as usize / 4..], None)
            - rms_db_slice(&room_warmth[sr as usize / 4..], None))
        .abs();
        assert!(
            warm_diff <= 0.3,
            "expected quiet 250Hz room warmth preserved within 0.3 dB, got {warm_diff:.2} dB"
        );
    }

    #[test]
    fn master_buses_processes_separated_dub_when_orig_is_absent() {
        let dir = tempfile::tempdir().unwrap();
        let sr = DSP_SAMPLE_RATE;
        let frames = (sr * 2) as usize; // 2.0s; [0.2..1.0s] verified speech, [1.2..2.0s] quiet gap

        let write_f32 = |path: &Path, buf: &[[f32; 2]]| {
            let mut bytes = Vec::with_capacity(buf.len() * 8);
            for &[l, r] in buf {
                bytes.extend_from_slice(&l.to_le_bytes());
                bytes.extend_from_slice(&r.to_le_bytes());
            }
            fs::write(path, bytes).unwrap();
        };

        let mut dub_pcm = vec![[0.0_f32; 2]; frames];
        let mut bgm_pcm = vec![[0.0_f32; 2]; frames];
        for i in 0..frames {
            let t = i as f32 / sr as f32;
            if (0.2..1.0).contains(&t) {
                // Loud mid-band speech + harsh 3450Hz vocoder peak
                let v = 0.20 * (2.0 * std::f32::consts::PI * 300.0 * t).sin()
                    + 0.25 * (2.0 * std::f32::consts::PI * 3450.0 * t).sin();
                dub_pcm[i] = [v, v];
            } else {
                // Quiet 6kHz hiss in non-dialogue gap
                let h = 0.01 * (2.0 * std::f32::consts::PI * 6000.0 * t).sin();
                dub_pcm[i] = [h, h];
            }
            // Centered 1200Hz BGM to check M/S ducking only during verified speech span
            let b = 0.15 * (2.0 * std::f32::consts::PI * 1200.0 * t).sin();
            bgm_pcm[i] = [b, b];
        }

        let dub_p = dir.path().join("dub.f32");
        let bgm_p = dir.path().join("bgm.f32");
        let out_dub_only = dir.path().join("master_dub.wav");
        let out_full = dir.path().join("master_full.wav");
        write_f32(&dub_p, &dub_pcm);
        write_f32(&bgm_p, &bgm_pcm);

        let spans = vec![(200, 1000)];
        let dub_buses = MasterBusPaths {
            dub: Some(dub_p.clone()),
            ..Default::default()
        };
        master_buses_pcm_f32(&dub_buses, &spans, frames, &out_dub_only).unwrap();
        let read_wav_f32 = |p: &Path| -> Vec<[f32; 2]> {
            let raw = fs::read(p).unwrap();
            raw[44..]
                .chunks_exact(8)
                .map(|c| {
                    [
                        f32::from_le_bytes([c[0], c[1], c[2], c[3]]),
                        f32::from_le_bytes([c[4], c[5], c[6], c[7]]),
                    ]
                })
                .collect()
        };
        let proc_dub = read_wav_f32(&out_dub_only);
        let speech_in = rms_db_slice(&dub_pcm[(sr as f32 * 0.4) as usize..(sr as f32 * 0.9) as usize], None);
        let speech_out = rms_db_slice(&proc_dub[(sr as f32 * 0.4) as usize..(sr as f32 * 0.9) as usize], None);
        assert!(speech_out < speech_in - 0.8, "expected vocoder harshness cut on separated dub: {speech_in:.2} -> {speech_out:.2}");

        let gap_in = rms_db_slice(&dub_pcm[(sr as f32 * 1.4) as usize..(sr as f32 * 1.9) as usize], None);
        let gap_out = rms_db_slice(&proc_dub[(sr as f32 * 1.4) as usize..(sr as f32 * 1.9) as usize], None);
        assert!(gap_out < gap_in - 4.0, "expected quiet-gap hiss cleaned on separated dub: {gap_in:.2} -> {gap_out:.2}");

        let bgm_only_buses = MasterBusPaths {
            dub: Some(dub_p),
            bgm: Some(bgm_p),
            ..Default::default()
        };
        master_buses_pcm_f32(&bgm_only_buses, &spans, frames, &out_full).unwrap();
        let full_pcm = read_wav_f32(&out_full);
        let speech_env = compute_speech_sidechain_env(None, Some(&dub_pcm), frames, sr, &spans);
        let env_speech = speech_env[(sr as f32 * 0.6) as usize];
        let env_gap = speech_env[(sr as f32 * 1.9) as usize];
        assert!(env_speech > 0.8, "expected active speech_env > 0.8, got {env_speech:.3}");
        assert!(env_gap < 0.1, "expected released gap speech_env < 0.1, got {env_gap:.3}");
        assert_eq!(full_pcm.len(), frames);
    }
}
