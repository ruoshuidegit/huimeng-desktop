//! 本地免费三轨分离（纯 Rust `tract-onnx` + `rustfft`，MRX INT8 ONNX，MERL MIT License）。
//!
//! 仅用于桌面端离线运行：
//! - 模型随桌面端安装包内置（`models/mrx.int8.onnx`），启动校验 SHA256，开箱即用；
//! - 采用 8s 处理块 + 1s 边缘上下文 + 0.25s 线性交叉淡化、进程内单并发互斥锁；
//! - 模型重构残差全部归入 `music` 轨，避免静音 BGM 时向人声/音效底床泄漏旧乐；
//! - 严格逐样本核对输出 WAV 帧数与输入一致。
use super::{
    dubbing::probe_audio_file,
    ffmpeg::{make_command, FfmpegTools},
    model::{
        editor_data_root, push_project_snapshot, stable_uuid, AudioClip, EditorError, ProjectFile,
    },
};
use rustfft::{num_complex::Complex, FftPlanner};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::Read,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
};
use tract_onnx::prelude::*;

pub const MRX_MODEL_FILENAME: &str = "mrx.int8.onnx";
pub const MRX_MODEL_SHA256: &str =
    "d876c92d224f5d8cd2207d528b23369da895a6de71fb24132416fcb16f9f8424";
const MODEL_MIN_BYTES: u64 = 20_000_000;
const MODEL_MAX_BYTES: u64 = 40_000_000;
const LICENSE_SUMMARY: &str =
    "MIT License — Copyright (c) 2023 Mitsubishi Electric Research Laboratories (MERL)";

const RATE: usize = 44_100;
const SIZES: [usize; 3] = [1024, 2048, 8192];
const HOP: usize = 256;
const BLOCK_SAMPLES: usize = 8 * RATE;
const MARGIN_SAMPLES: usize = RATE;
const OVERLAP_SAMPLES: usize = RATE / 4;
const FIXED_CHUNK_SAMPLES: usize = BLOCK_SAMPLES + 2 * MARGIN_SAMPLES;
const FIXED_FRAMES: usize = FIXED_CHUNK_SAMPLES / HOP + 1;

type MrxRunnable = std::sync::Arc<TypedRunnableModel>;

static SEP_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
static PLAN_CACHE: OnceLock<Mutex<Option<(PathBuf, MrxRunnable)>>> = OnceLock::new();

#[derive(Debug, Clone)]
pub struct LocalSeparationFiles {
    pub frames: usize,
    pub sample_exact: bool,
    pub dialogue_path: PathBuf,
    pub effects_path: PathBuf,
    pub music_path: PathBuf,
    pub bed_no_bgm_path: PathBuf,
    pub mono_dedup_blocks: usize,
    pub stereo_blocks: usize,
}

pub fn sha256_file(path: &Path) -> Result<String, EditorError> {
    let mut file = File::open(dunce::simplified(path))
        .map_err(|e| EditorError::io_error(format!("读取模型文件失败: {e}")))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| EditorError::io_error(format!("计算 SHA256 失败: {e}")))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

pub fn validate_mrx_model_file(path: &Path) -> Result<u64, EditorError> {
    let clean = dunce::simplified(path);
    let meta = fs::metadata(clean)
        .map_err(|_| EditorError::not_found(format!("MRX 模型文件不存在: {}", clean.display())))?;
    if !meta.is_file() {
        return Err(EditorError::invalid_input("MRX 模型路径不是有效文件"));
    }
    let size = meta.len();
    if !(MODEL_MIN_BYTES..=MODEL_MAX_BYTES).contains(&size) {
        return Err(EditorError::invalid_input(format!(
            "MRX 模型文件大小异常（{size} 字节，预期约 30 MB）"
        )));
    }
    let digest = sha256_file(clean)?;
    if digest != MRX_MODEL_SHA256 {
        return Err(EditorError::invalid_input(format!(
            "MRX 模型 SHA256 校验失败：期望 {MRX_MODEL_SHA256}，实际 {digest}"
        )));
    }
    Ok(size)
}

fn bundled_model_candidates_from_exe(exe_path: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(parent) = exe_path.parent() {
        let clean = dunce::simplified(parent).to_path_buf();
        out.push(clean.join("models").join(MRX_MODEL_FILENAME));
        out.push(clean.join("resources").join("models").join(MRX_MODEL_FILENAME));
        if let Some(contents) = clean.parent() {
            out.push(contents.join("Resources").join("models").join(MRX_MODEL_FILENAME));
            out.push(
                contents
                    .join("Resources")
                    .join("resources")
                    .join("models")
                    .join(MRX_MODEL_FILENAME),
            );
        }
    }
    out
}

/// 按「环境变量 → 应用内置资源 → 开发目录 → 用户数据目录」顺序定位并硬校验 MRX 模型。
pub fn resolve_mrx_model_path() -> Result<(PathBuf, &'static str), EditorError> {
    let mut candidates: Vec<(PathBuf, &'static str)> = Vec::new();
    if let Ok(env_path) = std::env::var("HM_MRX_MODEL_PATH") {
        let trimmed = env_path.trim();
        if !trimmed.is_empty() {
            candidates.push((PathBuf::from(trimmed), "env"));
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        for p in bundled_model_candidates_from_exe(&exe) {
            candidates.push((p, "bundled"));
        }
    }
    #[cfg(any(debug_assertions, test))]
    candidates.push((
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("resources")
            .join("models")
            .join(MRX_MODEL_FILENAME),
        "bundled",
    ));
    if let Ok(root) = editor_data_root() {
        candidates.push((root.join("models").join(MRX_MODEL_FILENAME), "user_data"));
    }

    for (path, source) in candidates {
        let clean = dunce::simplified(&path).to_path_buf();
        if clean.is_file() {
            validate_mrx_model_file(&clean)?;
            return Ok((clean, source));
        }
    }
    Err(EditorError::not_found(
        "内置音频分离组件缺失或已损坏，请重新安装官方版本",
    ))
}

pub fn mrx_model_status() -> Value {
    match resolve_mrx_model_path() {
        Ok((path, source)) => {
            let size_bytes = fs::metadata(&path).ok().map(|m| m.len());
            json!({
                "ready": true,
                "source": source,
                "model_path": path.display().to_string(),
                "size_bytes": size_bytes,
                "expected_sha256": MRX_MODEL_SHA256,
                "license": LICENSE_SUMMARY,
            })
        }
        Err(err) => json!({
            "ready": false,
            "source": null,
            "model_path": null,
            "size_bytes": null,
            "expected_sha256": MRX_MODEL_SHA256,
            "license": LICENSE_SUMMARY,
            "error": err.message,
        }),
    }
}

fn periodic_hann(n: usize) -> Vec<f32> {
    let denom = n as f64;
    (0..n)
        .map(|k| (0.5 - 0.5 * (2.0 * std::f64::consts::PI * (k as f64) / denom).cos()) as f32)
        .collect()
}

fn reflect_pad(y: &[f32], pad: usize) -> Vec<f32> {
    let n = y.len();
    let mut out = Vec::with_capacity(n + 2 * pad);
    if n <= 1 {
        let v = y.first().copied().unwrap_or(0.0);
        out.resize(n + 2 * pad, v);
        return out;
    }
    let reflect_idx = |mut idx: isize| -> usize {
        let period = (n - 1) as isize * 2;
        idx = idx.rem_euclid(period);
        if idx >= n as isize {
            (period - idx) as usize
        } else {
            idx as usize
        }
    };
    for i in 0..pad {
        let src = pad as isize - i as isize;
        out.push(y[reflect_idx(src)]);
    }
    out.extend_from_slice(y);
    for i in 0..pad {
        let src = n as isize - 2 - i as isize;
        out.push(y[reflect_idx(src)]);
    }
    out
}

/// 正交归一化实信号 STFT，返回 `[T][freq_bins]` 复谱与 `[1, freq_bins, T]` 幅度张量数据。
fn stft_ortho_rfft(
    y: &[f32],
    n: usize,
    planner: &mut FftPlanner<f32>,
) -> (Vec<Complex<f32>>, Vec<f32>, usize) {
    let pad = n / 2;
    let freq_bins = n / 2 + 1;
    let padded = reflect_pad(y, pad);
    let t_frames = y.len() / HOP + 1;
    let win = periodic_hann(n);
    let fft = planner.plan_fft_forward(n);
    let scale = 1.0 / (n as f32).sqrt();

    let mut specs = vec![Complex::new(0.0_f32, 0.0_f32); t_frames * freq_bins];
    let mut mag = vec![0.0_f32; freq_bins * t_frames];
    let mut buf = vec![Complex::new(0.0_f32, 0.0_f32); n];

    for t in 0..t_frames {
        let left = t * HOP;
        for k in 0..n {
            buf[k] = Complex::new(padded[left + k] * win[k], 0.0);
        }
        fft.process(&mut buf);
        let row = &mut specs[t * freq_bins..(t + 1) * freq_bins];
        for f in 0..freq_bins {
            let c = Complex::new(buf[f].re * scale, buf[f].im * scale);
            row[f] = c;
            mag[f * t_frames + t] = c.norm();
        }
    }
    (specs, mag, t_frames)
}

/// 正交归一化逆 STFT 与 Hann² 补偿叠加，输出 3 条轨道（music / dialogue / effects）。
fn istft_ortho_combine(
    specs: &[Complex<f32>],
    mask: &[f32],
    n: usize,
    t_frames: usize,
    out_len: usize,
    planner: &mut FftPlanner<f32>,
) -> [Vec<f32>; 3] {
    let pad = n / 2;
    let freq_bins = n / 2 + 1;
    let size = n + HOP * t_frames.saturating_sub(1);
    let win = periodic_hann(n);
    let ifft = planner.plan_fft_inverse(n);
    let scale = 1.0 / (n as f32).sqrt();

    let mut weights = vec![0.0_f32; size];
    for t in 0..t_frames {
        let left = t * HOP;
        for k in 0..n {
            weights[left + k] += win[k] * win[k];
        }
    }

    let mut stems = [
        vec![0.0_f32; out_len],
        vec![0.0_f32; out_len],
        vec![0.0_f32; out_len],
    ];
    let mut accum = vec![0.0_f32; size];
    let mut buf = vec![Complex::new(0.0_f32, 0.0_f32); n];

    for stem in 0..3 {
        accum.fill(0.0);
        let stem_base = stem * freq_bins * t_frames;
        for t in 0..t_frames {
            let spec_row = &specs[t * freq_bins..(t + 1) * freq_bins];
            for f in 0..freq_bins {
                let m = mask[stem_base + f * t_frames + t];
                let mut c = spec_row[f] * m;
                if f == 0 || f == n / 2 {
                    c.im = 0.0;
                }
                buf[f] = c;
            }
            for f in 1..(n / 2) {
                buf[n - f] = buf[f].conj();
            }
            ifft.process(&mut buf);
            let left = t * HOP;
            for k in 0..n {
                accum[left + k] += buf[k].re * scale * win[k];
            }
        }
        let dst = &mut stems[stem];
        for i in 0..out_len {
            let idx = pad + i;
            let w = weights[idx].max(1e-8);
            dst[i] = accum[idx] / w;
        }
    }
    stems
}

fn load_or_build_plan(model_path: &Path) -> Result<MrxRunnable, EditorError> {
    let clean = dunce::simplified(model_path).to_path_buf();
    let cache = PLAN_CACHE.get_or_init(|| Mutex::new(None));
    {
        let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((ref cached_path, ref plan)) = *guard {
            if *cached_path == clean {
                return Ok(plan.clone());
            }
        }
    }
    validate_mrx_model_file(&clean)?;
    let model = tract_onnx::onnx()
        .model_for_path(&clean)
        .map_err(|e| EditorError::io_error(format!("加载 MRX ONNX 模型失败: {e:#}")))?
        .with_input_fact(0, f32::fact([1usize, 513, FIXED_FRAMES]).into())
        .map_err(|e| EditorError::io_error(format!("设置 mag_1024 形状失败: {e:#}")))?
        .with_input_fact(1, f32::fact([1usize, 1025, FIXED_FRAMES]).into())
        .map_err(|e| EditorError::io_error(format!("设置 mag_2048 形状失败: {e:#}")))?
        .with_input_fact(2, f32::fact([1usize, 4097, FIXED_FRAMES]).into())
        .map_err(|e| EditorError::io_error(format!("设置 mag_8192 形状失败: {e:#}")))?
        .into_optimized()
        .map_err(|e| EditorError::io_error(format!("优化 MRX ONNX 图失败: {e:#}")))?
        .into_runnable()
        .map_err(|e| EditorError::io_error(format!("构建 MRX 推理计划失败: {e:#}")))?;

    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    *guard = Some((clean, model.clone()));
    Ok(model)
}

fn infer_channel(
    plan: &MrxRunnable,
    x_raw: &[f32],
    planner: &mut FftPlanner<f32>,
) -> Result<[Vec<f32>; 3], EditorError> {
    let out_len = x_raw.len();
    if out_len == 0 {
        return Ok([Vec::new(), Vec::new(), Vec::new()]);
    }
    let sum_sq: f64 = x_raw.iter().map(|&v| (v as f64) * (v as f64)).sum();
    let rms = (sum_sq / out_len as f64).sqrt() as f32;
    if rms < 1e-6 {
        return Ok([vec![0.0; out_len], vec![0.0; out_len], vec![0.0; out_len]]);
    }
    let gain = (0.0447_f32 / rms).min(80.0);
    let mut x_pad = vec![0.0_f32; FIXED_CHUNK_SAMPLES];
    let copy_len = out_len.min(FIXED_CHUNK_SAMPLES);
    for i in 0..copy_len {
        x_pad[i] = x_raw[i] * gain;
    }

    let (spec_1024, mag_1024, t_1024) = stft_ortho_rfft(&x_pad, SIZES[0], planner);
    let (spec_2048, mag_2048, t_2048) = stft_ortho_rfft(&x_pad, SIZES[1], planner);
    let (spec_8192, mag_8192, t_8192) = stft_ortho_rfft(&x_pad, SIZES[2], planner);

    let t1024 = Tensor::from_shape(&[1, SIZES[0] / 2 + 1, t_1024], &mag_1024)
        .map_err(|e| EditorError::io_error(format!("构造 mag_1024 张量失败: {e:#}")))?;
    let t2048 = Tensor::from_shape(&[1, SIZES[1] / 2 + 1, t_2048], &mag_2048)
        .map_err(|e| EditorError::io_error(format!("构造 mag_2048 张量失败: {e:#}")))?;
    let t8192 = Tensor::from_shape(&[1, SIZES[2] / 2 + 1, t_8192], &mag_8192)
        .map_err(|e| EditorError::io_error(format!("构造 mag_8192 张量失败: {e:#}")))?;

    let outputs = plan
        .run(tvec!(t1024.into(), t2048.into(), t8192.into()))
        .map_err(|e| EditorError::io_error(format!("MRX 推理失败: {e:#}")))?;

    let mut out = [
        vec![0.0_f32; out_len],
        vec![0.0_f32; out_len],
        vec![0.0_f32; out_len],
    ];
    let scales = [
        (0usize, SIZES[0], &spec_1024, t_1024),
        (1usize, SIZES[1], &spec_2048, t_2048),
        (2usize, SIZES[2], &spec_8192, t_8192),
    ];
    for (idx, n, spec, t_frames) in scales {
        let view = outputs[idx]
            .to_plain_array_view::<f32>()
            .map_err(|e| EditorError::io_error(format!("读取 MRX mask_{n} 失败: {e:#}")))?;
        let owned;
        let mask_slice = if let Some(s) = view.as_slice() {
            s
        } else {
            owned = view.iter().copied().collect::<Vec<_>>();
            &owned
        };
        let parts = istft_ortho_combine(spec, mask_slice, n, t_frames, out_len, planner);
        for stem in 0..3 {
            let dst = &mut out[stem];
            let src = &parts[stem];
            for i in 0..out_len {
                dst[i] += src[i] / gain;
            }
        }
    }

    for stem in 0..3 {
        if out[stem].iter().any(|v| !v.is_finite()) {
            return Err(EditorError::io_error("分离结果异常，原声音轨已保留"));
        }
    }
    // 重构残差全部归入 music 轨（out[0]），静音 BGM 时绝不向人声/音效底床泄漏旧乐。
    for i in 0..out_len {
        let sum = out[0][i] + out[1][i] + out[2][i];
        out[0][i] += x_raw[i] - sum;
    }
    Ok(out)
}

/// 读取 44.1 kHz 立体声 16-bit PCM WAV，兼容含扩展元数据块（LIST/JUNK 等）的文件。
pub fn read_pcm16_stereo_wav(path: &Path) -> Result<(Vec<f32>, Vec<f32>), EditorError> {
    let bytes = fs::read(dunce::simplified(path))
        .map_err(|e| EditorError::io_error(format!("读取 WAV 失败: {e}")))?;
    if bytes.len() < 44 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err(EditorError::invalid_input("无效的 RIFF/WAVE 音频文件"));
    }
    let mut pos = 12usize;
    let mut audio_format = 0u16;
    let mut channels = 0u16;
    let mut sample_rate = 0u32;
    let mut bits_per_sample = 0u16;
    let mut data_slice: Option<&[u8]> = None;

    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let size = u32::from_le_bytes([
            bytes[pos + 4],
            bytes[pos + 5],
            bytes[pos + 6],
            bytes[pos + 7],
        ]) as usize;
        let payload_start = pos + 8;
        let payload_end = payload_start.saturating_add(size).min(bytes.len());
        if id == b"fmt " && payload_end - payload_start >= 16 {
            let f = &bytes[payload_start..payload_end];
            audio_format = u16::from_le_bytes([f[0], f[1]]);
            channels = u16::from_le_bytes([f[2], f[3]]);
            sample_rate = u32::from_le_bytes([f[4], f[5], f[6], f[7]]);
            bits_per_sample = u16::from_le_bytes([f[14], f[15]]);
        } else if id == b"data" {
            data_slice = Some(&bytes[payload_start..payload_end]);
            break;
        }
        pos = payload_start.saturating_add(size + (size & 1));
    }

    if audio_format != 1 || channels != 2 || sample_rate != RATE as u32 || bits_per_sample != 16 {
        return Err(EditorError::invalid_input(format!(
            "仅支持 44.1 kHz 立体声 16-bit PCM WAV（当前 format={audio_format}, ch={channels}, sr={sample_rate}, bits={bits_per_sample}）"
        )));
    }
    let data = data_slice.ok_or_else(|| EditorError::invalid_input("WAV 缺少 data 数据块"))?;
    let frames = data.len() / 4;
    let mut left = Vec::with_capacity(frames);
    let mut right = Vec::with_capacity(frames);
    for frame in data[..frames * 4].chunks_exact(4) {
        let l = i16::from_le_bytes([frame[0], frame[1]]) as f32 / 32768.0;
        let r = i16::from_le_bytes([frame[2], frame[3]]) as f32 / 32768.0;
        left.push(l);
        right.push(r);
    }
    Ok((left, right))
}

pub fn write_pcm16_stereo_wav(
    path: &Path,
    left: &[f32],
    right: &[f32],
) -> Result<(), EditorError> {
    if left.len() != right.len() {
        return Err(EditorError::invalid_input("左右声道采样长度不一致"));
    }
    let frames = left.len();
    let data_bytes = (frames * 4) as u32;
    let riff_size = 36u32.saturating_add(data_bytes);
    let mut out = Vec::with_capacity(44 + frames * 4);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&2u16.to_le_bytes()); // Stereo
    out.extend_from_slice(&(RATE as u32).to_le_bytes());
    out.extend_from_slice(&((RATE * 4) as u32).to_le_bytes()); // Byte rate
    out.extend_from_slice(&4u16.to_le_bytes()); // Block align
    out.extend_from_slice(&16u16.to_le_bytes()); // Bits per sample
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());
    for (&l, &r) in left.iter().zip(right.iter()) {
        let li = (l * 32768.0).round().clamp(-32768.0, 32767.0) as i16;
        let ri = (r * 32768.0).round().clamp(-32768.0, 32767.0) as i16;
        out.extend_from_slice(&li.to_le_bytes());
        out.extend_from_slice(&ri.to_le_bytes());
    }
    let clean = dunce::simplified(path);
    if let Some(parent) = clean.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| EditorError::io_error(format!("创建输出目录失败: {e}")))?;
    }
    fs::write(clean, out).map_err(|e| EditorError::io_error(format!("写入 WAV 失败: {e}")))
}

fn read_wav_frame_count(path: &Path) -> Result<usize, EditorError> {
    let (l, _) = read_pcm16_stereo_wav(path)?;
    Ok(l.len())
}

pub fn separate_wav_file(
    model_path: &Path,
    src_wav: &Path,
    out_dir: &Path,
    stem_prefix: &str,
) -> Result<LocalSeparationFiles, EditorError> {
    let _guard = SEP_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let (orig_l, orig_r) = read_pcm16_stereo_wav(src_wav)?;
    let length = orig_l.len();
    if length == 0 {
        return Err(EditorError::invalid_input("选中的原片音频为空，未执行分离"));
    }
    let active = orig_l
        .iter()
        .chain(orig_r.iter())
        .any(|v| v.abs() > 0.0002);
    if !active {
        return Err(EditorError::invalid_input(
            "选中的原片声音为静音，未添加空轨",
        ));
    }

    let plan = load_or_build_plan(model_path)?;
    let mut planner = FftPlanner::<f32>::new();

    let mut music_l = vec![0.0_f32; length];
    let mut music_r = vec![0.0_f32; length];
    let mut dial_l = vec![0.0_f32; length];
    let mut dial_r = vec![0.0_f32; length];
    let mut sfx_l = vec![0.0_f32; length];
    let mut sfx_r = vec![0.0_f32; length];

    let mut carry_l: Option<[Vec<f32>; 3]> = None;
    let mut carry_r: Option<[Vec<f32>; 3]> = None;
    let mut start = 0usize;
    let mut mono_dedup_blocks = 0usize;
    let mut stereo_blocks = 0usize;

    while start < length {
        let lo = start.saturating_sub(MARGIN_SAMPLES);
        let end = (start + BLOCK_SAMPLES).min(length);
        let hi = (end + MARGIN_SAMPLES).min(length);
        let xl = &orig_l[lo..hi];
        let xr = &orig_r[lo..hi];

        let left_full = infer_channel(&plan, xl, &mut planner)?;
        let is_mono = xl
            .iter()
            .zip(xr.iter())
            .all(|(&a, &b)| (a - b).abs() < 0.00005);
        let right_full = if is_mono {
            mono_dedup_blocks += 1;
            left_full.clone()
        } else {
            stereo_blocks += 1;
            infer_channel(&plan, xr, &mut planner)?
        };

        let sl = start - lo;
        let el = end - lo;
        let mut block_l = [
            left_full[0][sl..el].to_vec(),
            left_full[1][sl..el].to_vec(),
            left_full[2][sl..el].to_vec(),
        ];
        let mut block_r = [
            right_full[0][sl..el].to_vec(),
            right_full[1][sl..el].to_vec(),
            right_full[2][sl..el].to_vec(),
        ];

        if let (Some(cl), Some(cr)) = (carry_l.take(), carry_r.take()) {
            let ov = OVERLAP_SAMPLES.min(block_l[0].len()).min(cl[0].len());
            if ov > 1 {
                let denom = (ov - 1) as f32;
                for stem in 0..3 {
                    for i in 0..ov {
                        let ramp = i as f32 / denom;
                        block_l[stem][i] = cl[stem][i] * (1.0 - ramp) + block_l[stem][i] * ramp;
                        block_r[stem][i] = cr[stem][i] * (1.0 - ramp) + block_r[stem][i] * ramp;
                    }
                }
            }
        }

        let next_start = if end < length {
            end.saturating_sub(OVERLAP_SAMPLES)
        } else {
            end
        };
        if end < length {
            let ov = OVERLAP_SAMPLES.min(block_l[0].len());
            let tail_from = block_l[0].len() - ov;
            carry_l = Some([
                block_l[0][tail_from..].to_vec(),
                block_l[1][tail_from..].to_vec(),
                block_l[2][tail_from..].to_vec(),
            ]);
            carry_r = Some([
                block_r[0][tail_from..].to_vec(),
                block_r[1][tail_from..].to_vec(),
                block_r[2][tail_from..].to_vec(),
            ]);
        }
        let n_write = next_start - start;
        music_l[start..next_start].copy_from_slice(&block_l[0][..n_write]);
        music_r[start..next_start].copy_from_slice(&block_r[0][..n_write]);
        dial_l[start..next_start].copy_from_slice(&block_l[1][..n_write]);
        dial_r[start..next_start].copy_from_slice(&block_r[1][..n_write]);
        sfx_l[start..next_start].copy_from_slice(&block_l[2][..n_write]);
        sfx_r[start..next_start].copy_from_slice(&block_r[2][..n_write]);
        start = next_start;
    }

    let bed_l: Vec<f32> = dial_l
        .iter()
        .zip(sfx_l.iter())
        .map(|(&d, &e)| (d + e).clamp(-1.0, 1.0))
        .collect();
    let bed_r: Vec<f32> = dial_r
        .iter()
        .zip(sfx_r.iter())
        .map(|(&d, &e)| (d + e).clamp(-1.0, 1.0))
        .collect();

    fs::create_dir_all(out_dir)
        .map_err(|e| EditorError::io_error(format!("创建本地分轨输出目录失败: {e}")))?;
    let dialogue_path = out_dir.join(format!("{stem_prefix}_dialogue.wav"));
    let effects_path = out_dir.join(format!("{stem_prefix}_effects.wav"));
    let music_path = out_dir.join(format!("{stem_prefix}_music.wav"));
    let bed_no_bgm_path = out_dir.join(format!("{stem_prefix}_bed_no_bgm.wav"));

    write_pcm16_stereo_wav(&dialogue_path, &dial_l, &dial_r)?;
    write_pcm16_stereo_wav(&effects_path, &sfx_l, &sfx_r)?;
    write_pcm16_stereo_wav(&music_path, &music_l, &music_r)?;
    write_pcm16_stereo_wav(&bed_no_bgm_path, &bed_l, &bed_r)?;

    let sample_exact = read_wav_frame_count(&dialogue_path)? == length
        && read_wav_frame_count(&effects_path)? == length
        && read_wav_frame_count(&music_path)? == length
        && read_wav_frame_count(&bed_no_bgm_path)? == length;
    if !sample_exact {
        return Err(EditorError::io_error(
            "本地分轨输出时长与输入不一致，未修改时间轴",
        ));
    }

    Ok(LocalSeparationFiles {
        frames: length,
        sample_exact,
        dialogue_path,
        effects_path,
        music_path,
        bed_no_bgm_path,
        mono_dedup_blocks,
        stereo_blocks,
    })
}

/// 将无旧乐底床 `bed_no_bgm.wav` 自动回填给 `replace` / `silence` 且缺少 `bed_id` 的配乐段。
pub fn backfill_score_plan_local_bed(
    project: &mut ProjectFile,
    bed_path: &str,
    overwrite_existing: bool,
) -> usize {
    let Some(plan) = project.score_plan.as_mut() else {
        return 0;
    };
    let mut updated = 0usize;
    for cue in &mut plan.cues {
        let action = cue.action.trim().to_ascii_lowercase();
        let needs_bed = matches!(action.as_str(), "replace" | "silence");
        if needs_bed
            && cue.bed_id.is_none()
            && (overwrite_existing || cue.local_bed_path.is_none())
        {
            cue.local_bed_path = Some(bed_path.to_string());
            cue.bed_in_ms = cue.start_ms;
            updated += 1;
        }
    }
    updated
}

pub fn separate_project_audio_local_in_dir(
    jobs_dir: &Path,
    model_path: &Path,
    tools: &FfmpegTools,
    project: &mut ProjectFile,
    work_dir: &Path,
    params: &Value,
) -> Result<Value, EditorError> {
    let total_ms = project.total_duration_ms();
    if total_ms == 0 {
        return Err(EditorError::invalid_input("工程总时长为 0，无法分离音轨"));
    }
    let start_ms = params["start_ms"]
        .as_u64()
        .unwrap_or(0)
        .min(total_ms.saturating_sub(100));
    let end_ms = params["end_ms"].as_u64().unwrap_or(total_ms).min(total_ms);
    if end_ms <= start_ms {
        return Err(EditorError::invalid_input("分离结束时间必须晚于开始时间"));
    }
    let is_partial = start_ms > 0 || end_ms < total_ms;
    let mute_original = params["mute_original"].as_bool().unwrap_or(false);
    if mute_original && is_partial {
        return Err(EditorError::invalid_input(
            "选区分离不能静音整片原声，请保留原声或选择全片",
        ));
    }
    let apply_to_score_plan = params["apply_to_score_plan"]
        .as_bool()
        .unwrap_or(!is_partial);
    let overwrite_existing_bed = params["overwrite_existing_bed"].as_bool().unwrap_or(false);

    validate_mrx_model_file(model_path)?;

    let sep_tmp = work_dir.join(format!("mrx_local_{}", uuid::Uuid::new_v4().simple()));
    fs::create_dir_all(&sep_tmp)
        .map_err(|e| EditorError::io_error(format!("创建本地分离临时目录失败: {e}")))?;

    let res = (|| -> Result<Value, EditorError> {
        let master_a1 = sep_tmp.join("master_a1.wav");
        super::scoring::render_original_v1_wav(tools, project, &master_a1)?;

        let input_wav = if is_partial {
            let sliced = sep_tmp.join("slice.wav");
            let s_start = start_ms as f64 / 1000.0;
            let s_dur = (end_ms - start_ms) as f64 / 1000.0;
            let mut cmd = make_command(&tools.ffmpeg_bin);
            cmd.args(["-y", "-hide_banner", "-loglevel", "error", "-ss"])
                .arg(format!("{s_start:.3}"))
                .args(["-t", &format!("{s_dur:.3}"), "-i"])
                .arg(&master_a1)
                .args(["-ar", "44100", "-ac", "2", "-c:a", "pcm_s16le"])
                .arg(&sliced);
            let out = cmd
                .output()
                .map_err(|e| EditorError::io_error(format!("切分本地待分离音频失败: {e}")))?;
            if !out.status.success() {
                return Err(EditorError::io_error("切分本地待分离 WAV 失败"));
            }
            sliced
        } else {
            master_a1
        };

        let batch_id = uuid::Uuid::new_v4().simple().to_string();
        let out_dir = jobs_dir.join("local-mrx");
        let files = separate_wav_file(model_path, &input_wav, &out_dir, &format!("mrx_{batch_id}"))?;

        let dialogue_str = dunce::simplified(&files.dialogue_path)
            .display()
            .to_string();
        let effects_str = dunce::simplified(&files.effects_path)
            .display()
            .to_string();
        let music_str = dunce::simplified(&files.music_path).display().to_string();
        let bed_str = dunce::simplified(&files.bed_no_bgm_path)
            .display()
            .to_string();

        let mut snapshot_pushed = false;
        let mut ensure_snapshot = |p: &mut ProjectFile, label: &str| {
            if !snapshot_pushed {
                push_project_snapshot(p, label);
                snapshot_pushed = true;
            }
        };

        let mut imported_clips = Vec::new();
        if mute_original {
            ensure_snapshot(project, "用本地 MRX 分离的人声和音效替换原声");
            project.audio_mix.mute_original_audio = true;
            if let Some(a1) = project.audio_tracks.iter_mut().find(|t| t.track_id == "a1") {
                a1.muted = true;
            }
            let defs = [
                ("dialogue", "a2", "分离人声 (本地 MRX)", false, &files.dialogue_path, &dialogue_str),
                ("effects", "a5", "分离环境音效 (本地 MRX)", false, &files.effects_path, &effects_str),
                ("music", "a3", "分离原片 BGM (本地 MRX)", true, &files.music_path, &music_str),
            ];
            for (kind, track_id, label, muted_init, path, path_str) in defs {
                let (probed_ms, peaks) = probe_audio_file(tools, path)?;
                let clip_id = stable_uuid(
                    &project.project_id,
                    &format!("mrx:{kind}:{start_ms}:{end_ms}:{}", project.revision),
                );
                imported_clips.push(AudioClip {
                    clip_id,
                    track_id: track_id.to_string(),
                    label: label.to_string(),
                    path: path_str.clone(),
                    start_ms,
                    duration_ms: probed_ms,
                    source_in_ms: 0,
                    source_duration_ms: probed_ms,
                    speed: 1.0,
                    volume: 1.0,
                    muted: muted_init,
                    locked: false,
                    fade_in_ms: 0,
                    fade_out_ms: 0,
                    gain_points: Vec::new(),
                    subtitle_cue_id: None,
                    voice_name: None,
                    provider: Some("local_mrx_onnx".to_string()),
                    stem_origin: Some("separated".to_string()),
                    waveform_peaks: peaks,
                });
            }
            project.audio_clips.extend(imported_clips.iter().cloned());
        }

        let backfilled_cue_count = if apply_to_score_plan && !is_partial {
            let needs_snap = project
                .score_plan
                .as_ref()
                .map(|sp| {
                    sp.cues.iter().any(|c| {
                        matches!(c.action.trim().to_ascii_lowercase().as_str(), "replace" | "silence")
                            && c.bed_id.is_none()
                            && (overwrite_existing_bed || c.local_bed_path.is_none())
                    })
                })
                .unwrap_or(false);
            if needs_snap {
                ensure_snapshot(project, "回填本地 MRX 纯人声底床");
            }
            backfill_score_plan_local_bed(project, &bed_str, overwrite_existing_bed)
        } else {
            0
        };

        if mute_original || backfilled_cue_count > 0 {
            project.revision = project.revision.saturating_add(1);
            project.touch();
        }

        Ok(json!({
            "provider": "local_mrx_onnx",
            "model_sha256": MRX_MODEL_SHA256,
            "start_ms": start_ms,
            "end_ms": end_ms,
            "duration_ms": end_ms - start_ms,
            "frames": files.frames,
            "sample_exact": files.sample_exact,
            "mono_dedup_blocks": files.mono_dedup_blocks,
            "stereo_blocks": files.stereo_blocks,
            "dialogue_path": dialogue_str,
            "effects_path": effects_str,
            "music_path": music_str,
            "bed_no_bgm_path": bed_str,
            "separated_files": [bed_str, dialogue_str, effects_str, music_str],
            "backfilled_cue_count": backfilled_cue_count,
            "mute_original": mute_original,
            "imported_clips": imported_clips,
        }))
    })();

    let _ = fs::remove_dir_all(&sep_tmp);
    res
}

pub fn separate_project_audio_local(
    tools: &FfmpegTools,
    project: &mut ProjectFile,
    work_dir: &Path,
    params: &Value,
) -> Result<Value, EditorError> {
    let dir = super::scoring::scoring_jobs_dir()?;
    let (model, _) = resolve_mrx_model_path()?;
    separate_project_audio_local_in_dir(&dir, &model, tools, project, work_dir, params)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::editor_core::model::{init_project_from_media, MediaAsset, ScoreCue, ScorePlan};

    #[test]
    fn stft_istft_roundtrip_reconstructs_waveform() {
        let mut planner = FftPlanner::<f32>::new();
        let len = 12_000usize;
        let x: Vec<f32> = (0..len)
            .map(|i| {
                let t = i as f32 / RATE as f32;
                0.35 * (2.0 * std::f32::consts::PI * 330.0 * t).sin()
                    + 0.2 * (2.0 * std::f32::consts::PI * 1120.0 * t).sin()
            })
            .collect();
        for n in SIZES {
            let (spec, _mag, t_frames) = stft_ortho_rfft(&x, n, &mut planner);
            let freq_bins = n / 2 + 1;
            let mut mask = vec![0.0_f32; 3 * freq_bins * t_frames];
            // Put unit mask on stem 1 (dialogue)
            for idx in (freq_bins * t_frames)..(2 * freq_bins * t_frames) {
                mask[idx] = 1.0;
            }
            let out = istft_ortho_combine(&spec, &mask, n, t_frames, len, &mut planner);
            let max_err = x
                .iter()
                .zip(out[1].iter())
                .map(|(&a, &b)| (a - b).abs())
                .fold(0.0_f32, f32::max);
            assert!(
                max_err < 1e-4,
                "STFT/iSTFT roundtrip error too high for n={n}: {max_err}"
            );
        }
    }

    #[test]
    fn pcm16_wav_roundtrip_handles_extra_chunks_and_exact_frames() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("with_extra.wav");
        let left = vec![0.0_f32, 0.25, -0.5, 0.75, -0.125];
        let right = vec![0.1_f32, -0.2, 0.3, -0.4, 0.5];
        write_pcm16_stereo_wav(&p, &left, &right).unwrap();

        // Inject a JUNK chunk right before `data` to verify chunk skipping.
        let orig = fs::read(&p).unwrap();
        let mut with_junk = orig[..36].to_vec();
        with_junk.extend_from_slice(b"JUNK");
        with_junk.extend_from_slice(&4u32.to_le_bytes());
        with_junk.extend_from_slice(&[1, 2, 3, 4]);
        with_junk.extend_from_slice(&orig[36..]);
        let new_riff_len = (with_junk.len() - 8) as u32;
        with_junk[4..8].copy_from_slice(&new_riff_len.to_le_bytes());
        fs::write(&p, with_junk).unwrap();

        let (rl, rr) = read_pcm16_stereo_wav(&p).unwrap();
        assert_eq!(rl.len(), left.len());
        assert_eq!(rr.len(), right.len());
        for (&a, &b) in left.iter().zip(rl.iter()) {
            assert!((a - b).abs() < 1e-4);
        }
    }

    #[test]
    fn bundled_model_resolves_and_rejects_tampered_file() {
        let (path, source) = resolve_mrx_model_path().expect("bundled mrx.int8.onnx should exist");
        assert_eq!(source, "bundled");
        assert!(path.ends_with("resources/models/mrx.int8.onnx") || path.ends_with("models/mrx.int8.onnx"));

        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("fake.onnx");
        fs::write(&fake, vec![0u8; 1024]).unwrap();
        assert!(validate_mrx_model_file(&fake).is_err());
    }

    #[test]
    fn backfill_local_bed_updates_only_replace_and_silence_cues_without_bed_id() {
        let asset = MediaAsset {
            media_id: "m1".into(),
            path: "/tmp/demo.mp4".into(),
            duration_ms: 10_000,
            width: 1280,
            height: 720,
            fps: 30.0,
            has_audio: true,
            size_bytes: 1000,
            sha256_prefix: "deadbeef".into(),
            preview: None,
        };
        let mut proj = init_project_from_media(None, asset);
        let mk_cue = |title: &str, start_ms: u64, action: &str, bed_id: Option<i64>, local: Option<&str>| ScoreCue {
            title: title.into(),
            start_ms,
            end_ms: start_ms + 2000,
            action: action.into(),
            reason: String::new(),
            music_prompt: String::new(),
            locked: false,
            bed_id,
            bed_in_ms: 0,
            music_id: None,
            music_in_ms: 0,
            auto_mix: false,
            gain: 0.7,
            fade_in_ms: 200,
            return_ms: 300,
            local_bed_path: local.map(ToString::to_string),
            local_music_path: None,
            local_source: None,
        };
        proj.score_plan = Some(ScorePlan {
            cues: vec![
                mk_cue("c1", 1000, "replace", None, None),
                mk_cue("c2", 3000, "silence", None, None),
                mk_cue("c3", 5000, "replace", Some(42), None),
                mk_cue("c4", 7000, "add", None, None),
                mk_cue("c5", 9000, "replace", None, Some("/existing.wav")),
            ],
            source_key: "test".into(),
            materialized: None,
            created_track_ids: None,
        });
        let updated = backfill_score_plan_local_bed(&mut proj, "/tmp/bed_no_bgm.wav", false);
        assert_eq!(updated, 2);
        let cues = &proj.score_plan.unwrap().cues;
        assert_eq!(cues[0].local_bed_path.as_deref(), Some("/tmp/bed_no_bgm.wav"));
        assert_eq!(cues[0].bed_in_ms, 1000);
        assert_eq!(cues[1].local_bed_path.as_deref(), Some("/tmp/bed_no_bgm.wav"));
        assert_eq!(cues[1].bed_in_ms, 3000);
        assert_eq!(cues[2].local_bed_path, None);
        assert_eq!(cues[3].local_bed_path, None);
        assert_eq!(cues[4].local_bed_path.as_deref(), Some("/existing.wav"));
    }

    #[test]
    fn mrx_local_separation_end_to_end_when_model_present() {
        let (model, source) = resolve_mrx_model_path().expect("bundled mrx.int8.onnx should exist");
        assert_eq!(source, "bundled");
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src_3s.wav");
        let n = 3 * RATE;
        let orig_l: Vec<f32> = (0..n)
            .map(|i| {
                let t = i as f32 / RATE as f32;
                0.22 * (2.0 * std::f32::consts::PI * 300.0 * t).sin()
                    + 0.12 * (2.0 * std::f32::consts::PI * 880.0 * t).sin()
            })
            .collect();
        let orig_r: Vec<f32> = (0..n)
            .map(|i| {
                let t = i as f32 / RATE as f32;
                0.20 * (2.0 * std::f32::consts::PI * 300.0 * t).sin()
                    + 0.15 * (2.0 * std::f32::consts::PI * 880.0 * t).sin()
            })
            .collect();
        write_pcm16_stereo_wav(&src, &orig_l, &orig_r).unwrap();
        let (in_l, in_r) = read_pcm16_stereo_wav(&src).unwrap();

        let files = separate_wav_file(&model, &src, &dir.path().join("out"), "e2e").unwrap();
        assert!(files.sample_exact);
        assert_eq!(files.frames, n);
        assert!(files.dialogue_path.is_file());
        assert!(files.effects_path.is_file());
        assert!(files.music_path.is_file());
        assert!(files.bed_no_bgm_path.is_file());

        let (ml, mr) = read_pcm16_stereo_wav(&files.music_path).unwrap();
        let (dl, dr) = read_pcm16_stereo_wav(&files.dialogue_path).unwrap();
        let (el, er) = read_pcm16_stereo_wav(&files.effects_path).unwrap();
        let max_err_l = (0..n)
            .map(|i| ((ml[i] + dl[i] + el[i]) - in_l[i]).abs())
            .fold(0.0_f32, f32::max);
        let max_err_r = (0..n)
            .map(|i| ((mr[i] + dr[i] + er[i]) - in_r[i]).abs())
            .fold(0.0_f32, f32::max);
        let two_lsb = 2.0_f32 / 32768.0;
        assert!(max_err_l <= two_lsb, "left recon err={max_err_l}");
        assert!(max_err_r <= two_lsb, "right recon err={max_err_r}");
    }
}
