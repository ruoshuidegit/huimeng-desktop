//! 剪映回片验收。以本工程按当前时钟渲染的画面与声音（或显式指定的同版成片）
//! 为基准，只有跨时段的稳定偏差才校准。临时文件复核通过前不发布。
use super::{
    av_measure::{MeasurePoint, Measurements},
    av_remux::remux_with_reference,
    ffmpeg::{make_command, resolve_ffmpeg_tools},
    model::{EditorError, ProjectFile},
    render_store,
    shot_qc::{self, Audit},
};
use serde::Serialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant, SystemTime},
};

#[derive(Clone, Copy, Debug, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum SyncStatus {
    Aligned,
    Detected,
    Corrected,
    Uncertain,
    Drift,
    Mismatch,
}

#[derive(Clone, Debug, Serialize)]
pub struct SyncReport {
    pub status: SyncStatus,
    pub message: String,
    pub video_path: String,
    pub reference_kind: &'static str,
    pub offset_ms: Option<f64>,
    pub residual_ms: Option<f64>,
    pub confidence: f64,
    pub valid_points: usize,
    pub total_points: usize,
    pub spread_ms: Option<f64>,
    pub drift_ms: Option<f64>,
    pub output_path: Option<String>,
    pub streams_verified: bool,
    pub points: Vec<MeasurePoint>,
    pub post_points: Vec<MeasurePoint>,
    pub audit: Option<Audit>,
    pub post_audit: Option<Audit>,
    pub video_reencoded: bool,
    pub audio_reencoded: bool,
}

fn precision(n: f64) -> f64 {
    let rounded = (n * 1000.).round() / 1000.;
    if rounded == 0. {
        0.
    } else {
        rounded
    }
}

fn median(values: &[f64]) -> f64 {
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    (sorted[sorted.len() / 2] + sorted[(sorted.len() - 1) / 2]) / 2.
}

/// 对一段时间内密集的测试点取中位数，每个时间区间至多一票，防止片头独占总权重。
fn bins(valid: &[&MeasurePoint], duration: f64) -> Vec<(usize, f64)> {
    let mut spans: [Vec<f64>; 6] = Default::default();
    for p in valid {
        spans[((p.at_ms / duration * 6.) as usize).min(5)].push(p.relative_ms.unwrap());
    }
    spans
        .iter()
        .enumerate()
        .filter(|(_, v)| !v.is_empty())
        .map(|(i, v)| (i, median(v)))
        .collect()
}

fn estimate(valid: &[&MeasurePoint], typical: f64, tolerance: f64) -> f64 {
    // 无剪辑的连续原速声音可给出稳定到采样级的峰。只允许多个相互独立、与全片
    // 中心一致的峰细化结果，不能让某个误匹配的单词决定整部影片的校准量。
    let mut best = (0usize, 0., typical);
    for item in valid {
        let center = item.relative_ms.unwrap();
        if (center - typical).abs() > tolerance {
            continue;
        }
        let mut matches = Vec::new();
        let mut last = -1e9;
        let mut weight = 0.;
        for p in valid {
            let d = p.relative_ms.unwrap();
            if (d - center).abs() <= 0.5 && p.at_ms - last >= 240. {
                matches.push(d);
                last = p.at_ms;
                weight += p.audio_confidence.min(p.video_confidence);
            }
        }
        if matches.len() >= 3
            && (matches.len() > best.0 || (matches.len() == best.0 && weight > best.1))
        {
            best = (matches.len(), weight, median(&matches));
        }
    }
    best.2
}

pub(super) fn classify(data: Measurements) -> SyncReport {
    let mut report = SyncReport {
        status: SyncStatus::Uncertain,
        message: "有效的画面和声音匹配点不足，请选择同一剪辑版本的参考片。静音、静帧或重复素材不会自动校准。".into(),
        video_path: String::new(),
        reference_kind: "file",
        offset_ms: None,
        residual_ms: None,
        confidence: 0.,
        valid_points: 0,
        total_points: data.points.len(),
        spread_ms: None,
        drift_ms: None,
        output_path: None,
        streams_verified: false,
        points: data.points,
        post_points: vec![],
        audit: None,
        post_audit: None,
        video_reencoded: false,
        audio_reencoded: false,
    };
    let duration = data.reference_duration_ms;
    if [
        duration,
        data.candidate_duration_ms,
        data.reference_fps,
        data.candidate_fps,
    ]
    .iter()
    .any(|v| !v.is_finite() || *v <= 0.)
    {
        return report;
    }
    let frame = 1000. / data.reference_fps.min(data.candidate_fps);
    if (duration - data.candidate_duration_ms).abs() > (frame * 2.5).max(120.) {
        report.status = SyncStatus::Mismatch;
        report.message =
            "两份画面时长不一致。请使用相同剪辑、相同起止范围的参考片，未生成校准文件。".into();
        return report;
    }
    let mut valid: Vec<_> = report
        .points
        .iter()
        .filter(|p| {
            p.at_ms.is_finite()
                && p.at_ms >= 0.
                && p.at_ms <= duration
                && p.audio_delay_ms.is_some_and(f64::is_finite)
                && p.video_delay_ms.is_some_and(f64::is_finite)
                && p.relative_ms.is_some_and(f64::is_finite)
                && p.audio_confidence > 0.
                && p.video_confidence > 0.
        })
        .collect();
    valid.sort_by(|a, b| a.at_ms.total_cmp(&b.at_ms));
    report.valid_points = valid.len();
    let spans = bins(&valid, duration);
    if valid.len() < 4
        || spans.len() < 3
        || valid.len() * 3 < report.total_points
        || valid[0].at_ms > duration * 0.35
        || valid.last().unwrap().at_ms < duration * 0.65
        || valid.last().unwrap().at_ms - valid[0].at_ms < duration * 0.5
    {
        return report;
    }
    let values: Vec<_> = spans.iter().map(|p| p.1).collect();
    let typical = median(&values);
    let tolerance = (frame * 0.55).clamp(12., 26.);
    let offset = estimate(&valid, typical, tolerance);
    let mut errors: Vec<_> = valid
        .iter()
        .map(|p| (p.relative_ms.unwrap() - offset).abs())
        .collect();
    errors.sort_by(f64::total_cmp);
    let spread = errors[(9 * errors.len()).div_ceil(10) - 1];
    let drift = values.last().unwrap() - values.first().unwrap();
    report.spread_ms = Some(precision(spread));
    report.drift_ms = Some(precision(drift));
    let inliers = errors.iter().filter(|&&v| v <= tolerance).count();
    let quality: Vec<_> = valid
        .iter()
        .map(|p| p.video_confidence.min(p.audio_confidence))
        .collect();
    let score = median(&quality).clamp(0., 1.)
        * (inliers as f64 / valid.len() as f64)
        * (0.75 + 0.25 * spans.len() as f64 / 6.);
    report.confidence = precision(score);
    // 同一时段的画面切点必须在两个版本中保持相对次序和间距。
    let picture: Vec<_> = valid.iter().map(|p| p.video_delay_ms.unwrap()).collect();
    let picture_center = median(&picture);
    if picture
        .iter()
        .any(|v| (v - picture_center).abs() > frame * 2.0)
    {
        report.status = SyncStatus::Mismatch;
        report.message =
            "画面切点不一致，可能在剪映中改动了片段。请用相同版本的参考片重新检测。".into();
        return report;
    }
    let trend = values
        .windows(2)
        .filter(|p| (p[1] - p[0]) * drift > 0.)
        .count();
    if drift.abs() > tolerance * 1.4
        || (drift.abs() > tolerance * 0.75 && trend + 1 == values.len())
        || values.iter().any(|v| (v - typical).abs() > tolerance * 1.5)
        || spread > tolerance * 1.5
        || errors.last().is_some_and(|&v| v > tolerance * 2.)
        || inliers * 4 < valid.len() * 3
    {
        report.status = SyncStatus::Drift;
        report.message =
            "不同段落的偏移不一致，整体平移可能使局部更差。请核对变速、帧率和切点。".into();
        return report;
    }
    if score < 0.5 {
        return report;
    }
    report.offset_ms = Some(precision(offset));
    // 帧率转换可能让同一幅画面落到相邻时间格，不能把半帧以内的量化差当作音频偏移。
    let deadband = if (data.reference_fps - data.candidate_fps).abs() > 0.01 {
        (frame * 0.5).max(5.)
    } else {
        (frame * 0.2).clamp(5., 10.)
    };
    if offset.abs() <= deadband {
        report.status = SyncStatus::Aligned;
        report.message = "音画已对齐，无需另存。".into();
    } else {
        report.status = SyncStatus::Detected;
        report.message = "多个时段检测到一致偏移，可无损校准。".into();
    }
    report
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub(super) struct Stamp {
    pub(super) size: u64,
    modified: SystemTime,
    #[cfg(unix)]
    inode: u64,
    #[cfg(unix)]
    change: (i64, i64),
}
pub(super) fn stamp(file: &Path) -> Result<Stamp, EditorError> {
    let meta = file
        .metadata()
        .map_err(|_| EditorError::not_found("媒体文件不可读或已被移动"))?;
    if !meta.is_file() || meta.len() == 0 {
        return Err(EditorError::invalid_input("请选择完整的本地成片"));
    }
    Ok(Stamp {
        size: meta.len(),
        modified: meta
            .modified()
            .map_err(|_| EditorError::io_error("无法读取素材修改时间"))?,
        #[cfg(unix)]
        inode: std::os::unix::fs::MetadataExt::ino(&meta),
        #[cfg(unix)]
        change: (
            std::os::unix::fs::MetadataExt::ctime(&meta),
            std::os::unix::fs::MetadataExt::ctime_nsec(&meta),
        ),
    })
}

fn local_video(file: &Path) -> Result<PathBuf, EditorError> {
    if !file
        .extension()
        .and_then(|s| s.to_str())
        .is_some_and(|s| s.eq_ignore_ascii_case("mp4") || s.eq_ignore_ascii_case("mov"))
    {
        return Err(EditorError::invalid_input("请选择本地 MP4 或 MOV 视频"));
    }
    let path =
        fs::canonicalize(file).map_err(|_| EditorError::not_found("找不到所选成片，请重新选择"))?;
    stamp(&path)?;
    Ok(path)
}

pub(super) fn snapshot(project: &ProjectFile) -> Result<BTreeMap<PathBuf, Stamp>, EditorError> {
    let mut result = BTreeMap::new();
    let track = project
        .primary_video_track()
        .ok_or_else(|| EditorError::invalid_input("工程没有视频主轨"))?;
    for c in &track.clips {
        let media = project
            .find_media(&c.media_id)
            .ok_or_else(|| EditorError::not_found("工程源视频不可用，请重新关联"))?;
        let path = PathBuf::from(&media.path);
        if !result.contains_key(&path) {
            result.insert(path.clone(), stamp(&path)?);
        }
    }
    for audio in project
        .audio_clips
        .iter()
        .filter(|a| !a.muted && a.volume > 0.)
    {
        let path = PathBuf::from(&audio.path);
        result.insert(path.clone(), stamp(&path)?);
    }
    if let Some(sfx_raw) = project
        .ending_preset
        .as_ref()
        .filter(|e| e.enabled)
        .and_then(|e| e.ending_sfx_path.as_deref())
    {
        let sfx_path = PathBuf::from(sfx_raw);
        if sfx_path.is_file() {
            result.insert(sfx_path.clone(), stamp(&sfx_path)?);
        }
    }
    Ok(result)
}

pub(super) fn recheck(files: &BTreeMap<PathBuf, Stamp>) -> Result<(), EditorError> {
    for (path, expected) in files {
        if stamp(path)? != *expected {
            return Err(EditorError::new(
                "SYNC_SOURCE_CHANGED",
                409,
                "检测期间文件已改变，请等待导出结束后再试",
            ));
        }
    }
    Ok(())
}

// 仅复用最近一次未变更的初检。显式重检和修复后的复检都直接读取媒体。
type ScanKey = (BTreeMap<PathBuf, Stamp>, PathBuf, PathBuf, Option<[u8; 32]>);
struct RecentScan {
    key: ScanKey,
    initial: SyncReport,
    repaired: Option<(Stamp, SyncReport)>,
}

impl RecentScan {
    fn lookup(&self, key: &ScanKey, apply: bool) -> Option<SyncReport> {
        if &self.key != key {
            return None;
        }
        if let (true, Some((expected, report))) = (apply, &self.repaired) {
            if report
                .output_path
                .as_deref()
                .is_some_and(|path| candidate_stamp(Path::new(path)) == Some(*expected))
            {
                return Some(report.clone());
            }
        }
        Some(self.initial.clone())
    }
}

static LAST_SCAN: std::sync::Mutex<Option<RecentScan>> = std::sync::Mutex::new(None);

fn publish(temp: &Path, source: &Path, content: bool) -> Result<PathBuf, EditorError> {
    let label = if content {
        "逐镜修复"
    } else {
        "音画校准"
    };
    let parent = source
        .parent()
        .ok_or_else(|| EditorError::invalid_input("输出路径无效"))?;
    let stem = source.file_stem().unwrap_or_default().to_string_lossy();
    let ext = source.extension().unwrap_or_default().to_string_lossy();
    for n in 1..=9999 {
        let suffix = if n == 1 {
            String::new()
        } else {
            format!("_{n}")
        };
        let output = parent.join(format!("{stem}_{label}{suffix}.{ext}"));
        // 临时文件在同一文件系统。链接发布不覆盖同名文件，也不会把半写入的文件暴露给播放器。
        match fs::hard_link(temp, &output) {
            Ok(()) => return Ok(output),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(_) => {
                return Err(EditorError::io_error(
                    "无法在源视频旁安全另存，请检查目录权限和文件系统支持",
                ))
            }
        }
    }
    Err(EditorError::io_error("同名校准文件过多，请更换文件名"))
}

pub fn run(
    project: Option<&ProjectFile>,
    project_path: Option<&Path>,
    video: &Path,
    explicit_reference: Option<&Path>,
    calibrate: bool,
    current: impl Fn() -> Result<(), EditorError>,
) -> Result<SyncReport, EditorError> {
    run_with_progress(
        project,
        project_path,
        video,
        explicit_reference,
        calibrate,
        false,
        current,
        |_| {},
    )
}

#[allow(clippy::too_many_arguments)]
pub fn run_with_progress(
    project: Option<&ProjectFile>,
    project_path: Option<&Path>,
    video: &Path,
    explicit_reference: Option<&Path>,
    calibrate: bool,
    force: bool,
    current: impl Fn() -> Result<(), EditorError>,
    progress: impl Fn(&str),
) -> Result<SyncReport, EditorError> {
    static BUSY: AtomicBool = AtomicBool::new(false);
    struct Release;
    impl Drop for Release {
        fn drop(&mut self) {
            BUSY.store(false, Ordering::Release);
        }
    }
    if BUSY.swap(true, Ordering::AcqRel) {
        return Err(EditorError::invalid_input(
            "已有同步任务正在检测，请等待完成",
        ));
    }
    let _release = Release;
    current()?;
    let tools = resolve_ffmpeg_tools()?;
    let video = local_video(video)?;
    let mut files = BTreeMap::from([(video.clone(), stamp(&video)?)]);
    let timeline = if explicit_reference.is_some() {
        None
    } else {
        project
    };
    let mut rendered = None;
    let reference = if let Some(path) = explicit_reference {
        let path = local_video(path)?;
        if path == video {
            return Err(EditorError::invalid_input("参考片和待检成片必须是不同文件"));
        }
        path
    } else {
        let p =
            project.ok_or_else(|| EditorError::invalid_input("请打开对应工程或选择同步参考片"))?;
        let path =
            project_path.ok_or_else(|| EditorError::invalid_input("缺少工程路径，请重新打开"))?;
        progress("正在核对工程版本");
        super::smart_polish::verify_media(p)?;
        files.extend(snapshot(p)?);
        let work = super::rpc::project_work_dir(path);
        let r = render_store::acquire(&tools, p, &work, None)?;
        if r.report.decoded_duration_ms.abs_diff(p.rendered_total_duration_ms()) > 120 {
            return Err(EditorError::invalid_input("参考片时长异常，未自动修复"));
        }
        if r.reused {
            progress("正在使用同版参考");
        }
        // 与主文件完全相同的直出副本不能用于自证，必须使用编码前独立分流的信号。
        let same = r.is_export(&video)?;
        let selected = if same {
            r.basis.clone()
        } else {
            r.movie.clone()
        };
        files.insert(r.movie.clone(), stamp(&r.movie)?);
        if same {
            files.insert(r.basis.clone(), stamp(&r.basis)?);
        }
        r.verify()?;
        rendered = Some(r);
        selected
    };
    files.insert(reference.clone(), stamp(&reference)?);
    recheck(&files)?;
    current()?;
    let key = (
        files.clone(),
        video.clone(),
        reference.clone(),
        timeline.map(timeline_key).transpose()?,
    );
    let cached = LAST_SCAN
        .lock()
        .map_err(|_| EditorError::io_error("无法读取上次质检结果"))?
        .as_ref()
        .filter(|_| !force)
        .and_then(|saved| saved.lookup(&key, calibrate));
    let mut report = if let Some(existing) = cached {
        progress("已核对同版质检记录");
        existing
    } else {
        let measured = shot_qc::scan(&tools, &reference, &video, timeline, &progress)?;
        current()?;
        recheck(&files)?;
        *LAST_SCAN
            .lock()
            .map_err(|_| EditorError::io_error("无法记录质检结果"))? = Some(RecentScan {
            key,
            initial: measured.clone(),
            repaired: None,
        });
        measured
    };
    report.video_path = dunce::simplified(&video).to_string_lossy().into_owned();
    report.reference_kind = if timeline.is_some() {
        "project"
    } else {
        "file"
    };
    current()?;
    recheck(&files)?;
    if !calibrate || report.status != SyncStatus::Detected {
        return Ok(report);
    }
    let Some(before) = report.audit.as_ref().filter(|a| a.can_repair) else {
        return Ok(report);
    };
    let dir = tempfile::Builder::new()
        .prefix(".hm-sync-")
        .tempdir_in(video.parent().unwrap())
        .map_err(|_| EditorError::io_error("请检查成片目录的写入权限和可用空间"))?;
    let temp = dir.path().join(format!(
        "review.{}",
        video.extension().unwrap().to_string_lossy()
    ));
    let content = before.has_content_repair();
    let ext = video.extension().and_then(|s| s.to_str()).unwrap_or("mp4");
    let shifted = dir.path().join(format!(".shifted-{ext}.{ext}"));
    let perform = || -> Result<(), EditorError> {
        let mut source = video.as_path();
        if let Some(delay) = before.shift {
            progress("无损平移音轨并逐包核验");
            remux_with_reference(
                &tools,
                &video,
                if content { &shifted } else { &temp },
                delay,
                &reference,
            )?;
            source = &shifted;
        }
        if content {
            current()?;
            recheck(&files)?;
            progress("根据同版参考逐段修补受损画面和声音");
            // 编码前的轻量画面只负责定位。仅有实际损伤且缺乏全分辨率参考时，
            // 才按原时间线使用独立软件编码恢复素材，不能放大缩略图补帧。
            let recovery = dir.path().join("repair-source.mp4");
            let patch_source = if rendered.as_ref().is_some_and(|r| r.basis == reference) {
                progress("正在为受损区间恢复高清素材");
                let p = timeline.ok_or_else(|| EditorError::invalid_input("缺少修复工程"))?;
                let mut sw = tools.clone();
                sw.encoder = "libx264".into();
                let report = super::render::compose(
                    &sw,
                    p,
                    &recovery,
                    &dir.path().join("check.mov"),
                    dir.path(),
                    rendered.as_ref().unwrap().target_lufs,
                )?;
                if !report.audit_passed {
                    return Err(EditorError::invalid_input("高清参考未通过检查"));
                }
                &recovery
            } else {
                &reference
            };
            super::shot_repair::repair(
                &tools,
                patch_source,
                source,
                &temp,
                before.fps,
                &before.frame_patches,
                &before.audio_patches,
            )?;
        }
        Ok(())
    };
    if let Err(e) = perform() {
        current()?;
        recheck(&files)?;
        report.status = SyncStatus::Uncertain;
        report.message = format!("无法安全修复，未另存副本。{}", e.message);
        return Ok(report);
    }
    current()?;
    recheck(&files)?;
    let mut after = shot_qc::scan(&tools, &reference, &temp, timeline, &|step| {
        progress(&format!("正在复检 · {step}"))
    })?;
    recheck(&files)?;
    current()?;
    let verified = after.status == SyncStatus::Aligned
        && after.audit.as_ref().is_some_and(|a| {
            a.passed
                && a.shots.len() == before.shots.len()
                && a.reference_frames == before.reference_frames
                && a.frames == a.reference_frames
                && a.matched_frames * 4 >= before.matched_frames * 3
                && a.matched_windows * 4 >= before.matched_windows * 3
                && a.matched_protected * 4 >= before.matched_protected * 3
        })
        && after.valid_points * 4 >= report.valid_points * 3
        && after
            .offset_ms
            .is_some_and(|v| before.shift.is_none_or(|shift| v.abs() < shift.abs()));
    report.residual_ms = after.offset_ms;
    report.post_points = after.points;
    report.post_audit = after.audit.take();
    if !verified {
        report.status = SyncStatus::Uncertain;
        report.message = "修复后仍有异常或证据不足，未发布临时副本。请检查参考版本和素材。".into();
        return Ok(report);
    }
    let dest = publish(&temp, &video, content)?;
    report.output_path = Some(dunce::simplified(&dest).to_string_lossy().into_owned());
    report.status = SyncStatus::Corrected;
    report.video_reencoded = before.frame_repairs > 0;
    report.audio_reencoded = before.audio_repairs > 0;
    report.streams_verified = !content;
    report.message = if content {
        "受损区间已按参考片修补，逐镜复检通过，原片保持不变。"
    } else {
        "已无损另存，音视频压缩数据一致，逐镜复检通过。"
    }
    .into();
    // 只记住已逐镜复检并发布的副本。原片、参考或副本被改动后绝不沿用。
    if let (Some(stamp), Ok(mut slot)) = (candidate_stamp(&dest), LAST_SCAN.lock()) {
        if let Some(saved) = slot.as_mut() {
            saved.repaired = Some((stamp, report.clone()));
        }
    }
    Ok(report)
}

/// 从当前这次「导出剪映」得到的回执派生候选文件名。不会扫描用户素材库，也不读取剪映配置。
pub struct ExportWatch {
    project_id: String,
    revision: u64,
    draft_name: String,
    timeline_key: [u8; 32],
    baseline: BTreeMap<PathBuf, Option<Stamp>>,
    pending: Option<(PathBuf, Stamp, Instant)>,
    started: Instant,
}

pub fn timeline_key(project: &ProjectFile) -> Result<[u8; 32], EditorError> {
    use sha2::{Digest, Sha256};
    let media = project
        .source_media
        .iter()
        .map(|m| (&m.media_id, &m.path, m.size_bytes, &m.sha256_prefix))
        .collect::<Vec<_>>();
    let audit_history = project
        .undo_stack
        .iter()
        .filter_map(|snap| {
            let id = snap.polish_draft_id.as_ref()?;
            let plan = project.pending_drafts.iter().find(|d| &d.draft_id == id)?;
            Some((
                &snap.tracks,
                &snap.subtitles,
                snap.revision,
                &plan.status,
                &plan.ops,
            ))
        })
        .collect::<Vec<_>>();
    let mut hash = Sha256::new();
    serde_json::to_writer(
        &mut hash,
        &(
            (
                &project.project_id,
                project.revision,
                project.fps,
                project.width,
                project.height,
                &project.tracks,
                &project.audio_tracks,
                &project.time_jumps,
                &project.ending_preset,
            ),
            (
                &project.subtitles,
                &project.overlays,
                &project.packaging,
                &project.audio_mix,
                &project.audio_clips,
                project.target_lufs,
                media,
                audit_history,
            ),
        ),
    )
    .map_err(|_| EditorError::invalid_input("无法核对工程版本"))?;
    Ok(hash.finalize().into())
}

fn export_paths(project_path: &Path, name: &str) -> BTreeSet<PathBuf> {
    let mut dirs = vec![
        dirs::video_dir(),
        dirs::download_dir(),
        dirs::desktop_dir(),
        project_path.parent().map(Path::to_path_buf),
    ];
    if let Some(dir) = dirs::video_dir() {
        dirs.push(Some(dir.join("Huimeng")));
    }
    if let Some(home) = dirs::home_dir() {
        dirs.push(Some(home.join("Movies")));
        dirs.push(Some(home.join("Videos")));
    }
    let mut result = BTreeSet::new();
    for dir in dirs.into_iter().flatten().filter(|d| d.is_absolute()) {
        for ext in ["mp4", "mov", "MP4", "MOV"] {
            result.insert(dir.join(format!("{name}.{ext}")));
        }
    }
    result
}

fn candidate_stamp(path: &Path) -> Option<Stamp> {
    if !path.symlink_metadata().ok()?.is_file() {
        return None;
    }
    stamp(path).ok()
}

fn ready_for_analysis(path: &Path) -> bool {
    let Ok(tools) = resolve_ffmpeg_tools() else {
        return false;
    };
    let Ok(output) = make_command(&tools.ffprobe_bin)
        .args([
            "-v",
            "error",
            "-protocol_whitelist",
            "file,pipe",
            "-select_streams",
            "V:0",
            "-show_entries",
            "stream=duration",
            "-of",
            "default=nw=1:nk=1",
        ])
        .arg(path)
        .output()
    else {
        return false;
    };
    output.status.success()
        && String::from_utf8_lossy(&output.stdout)
            .trim()
            .parse::<f64>()
            .is_ok_and(|t| t.is_finite() && t > 0.)
}

impl ExportWatch {
    pub fn new(project: &ProjectFile, path: &Path) -> Option<Self> {
        let draft = project.last_jianying_export.as_ref()?;
        if !draft.wrote_to_jianying_local
            || draft.draft_name.is_empty()
            || Path::new(&draft.draft_name).file_name()?.to_str()? != draft.draft_name
        {
            return None;
        }
        let baseline = export_paths(path, &draft.draft_name)
            .into_iter()
            .map(|p| {
                let old = candidate_stamp(&p);
                (p, old)
            })
            .collect();
        Some(Self {
            project_id: project.project_id.clone(),
            revision: project.revision,
            draft_name: draft.draft_name.clone(),
            timeline_key: timeline_key(project).ok()?,
            baseline,
            pending: None,
            started: Instant::now(),
        })
    }

    pub fn matches(&self, project: &ProjectFile, name: &str) -> bool {
        self.project_id == project.project_id
            && self.revision == project.revision
            && name == self.draft_name
            && project
                .last_jianying_export
                .as_ref()
                .is_some_and(|report| report.draft_name == name)
            && timeline_key(project).ok() == Some(self.timeline_key)
    }

    pub fn poll(&mut self) -> Result<Option<String>, EditorError> {
        self.poll_at(Instant::now(), ready_for_analysis)
    }

    fn poll_at(
        &mut self,
        now: Instant,
        ready: impl FnOnce(&Path) -> bool,
    ) -> Result<Option<String>, EditorError> {
        if now.duration_since(self.started) > Duration::from_secs(30 * 60) {
            return Err(EditorError::invalid_input(
                "已结束本次等待，仍可手动选择回片",
            ));
        }
        let mut files = BTreeMap::new();
        for (path, old) in &self.baseline {
            let Some(stamp) = candidate_stamp(path) else {
                continue;
            };
            if Some(stamp) != *old {
                if let Ok(full) = path.canonicalize() {
                    files.insert(full, stamp);
                }
            }
        }
        if files.len() > 1 {
            return Err(EditorError::invalid_input(
                "发现多份同名成片，请手动选择需要检测的文件",
            ));
        }
        let Some((path, seen)) = files.pop_first() else {
            self.pending = None;
            return Ok(None);
        };
        match &self.pending {
            Some((previous, version, at)) if path == *previous && seen == *version => {
                if now.duration_since(*at) >= Duration::from_secs(6)
                    && ready(&path)
                    && candidate_stamp(&path) == Some(seen)
                {
                    return Ok(Some(
                        dunce::simplified(&path).to_string_lossy().into_owned(),
                    ));
                }
            }
            _ => self.pending = Some((path, seen, now)),
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::editor_core::model::{init_project_from_media, JianyingExportReport, MediaAsset};

    fn measured(delays: &[f64]) -> Measurements {
        let points = delays
            .iter()
            .enumerate()
            .map(|(i, &delta)| MeasurePoint {
                at_ms: 500. + 1000. * i as f64,
                audio_delay_ms: Some(125. + delta),
                video_delay_ms: Some(125.),
                relative_ms: Some(delta),
                audio_confidence: 0.95,
                video_confidence: 0.9,
                audio_matches: 4,
                video_matches: 9,
            })
            .collect();
        let duration = 1000. * delays.len() as f64;
        Measurements {
            points,
            reference_duration_ms: duration,
            candidate_duration_ms: duration,
            reference_fps: 24.,
            candidate_fps: 24.,
        }
    }

    #[test]
    fn signed_estimate_is_relative_to_picture_and_uses_consistent_peaks() {
        for lag in [-93.71, 19.375, 125., 342.56] {
            let report = classify(measured(&[
                lag,
                lag + 0.001,
                lag - 0.001,
                lag + 8.,
                lag - 6.,
                lag + 12.,
            ]));
            assert_eq!(report.status, SyncStatus::Detected);
            assert_eq!(report.offset_ms, Some(lag));
            assert_eq!(report.valid_points, 6);
            assert!(!report.streams_verified && report.output_path.is_none());
        }
        for lag in [-0.0001, 0., 1.2] {
            let report = classify(measured(&[lag; 6]));
            assert_eq!(report.status, SyncStatus::Aligned);
            assert!(report.output_path.is_none());
        }
        let mut converted = measured(&[12.5; 6]);
        converted.candidate_fps = 30.;
        assert_eq!(classify(converted).status, SyncStatus::Aligned);
    }

    #[test]
    fn sparse_or_weak_samples_cannot_authorize_a_shift() {
        let mut intro = measured(&[60.; 15]);
        for p in &mut intro.points[6..] {
            p.video_delay_ms = None;
        }
        let mut weak = measured(&[60.; 10]);
        for p in &mut weak.points {
            p.audio_confidence = 0.28;
        }
        let mut silence = measured(&[60.; 10]);
        for p in &mut silence.points {
            p.audio_delay_ms = None;
            p.relative_ms = None;
        }
        for data in [
            intro,
            weak,
            silence,
            measured(&[60.; 3]),
            Measurements::default(),
        ] {
            let report = classify(data);
            assert_eq!(report.status, SyncStatus::Uncertain);
            assert!(report.offset_ms.is_none());
        }
    }

    #[test]
    fn drift_local_discontinuity_and_changed_picture_are_not_a_constant_lag() {
        let mut local = [70.; 24];
        local[12] = -35.;
        for delays in [
            &[10., 22., 34., 46., 58., 70.][..],
            &[75., 75., 75., -75., -75., -75.],
            &local,
        ] {
            let report = classify(measured(delays));
            assert_eq!(report.status, SyncStatus::Drift);
            assert!(report.offset_ms.is_none());
        }
        let mut changed = measured(&[60.; 12]);
        changed.points[5].video_delay_ms = Some(400.);
        let mut shorter = measured(&[60.; 12]);
        shorter.candidate_duration_ms -= 500.;
        for data in [changed, shorter] {
            assert_eq!(classify(data).status, SyncStatus::Mismatch);
        }
    }

    fn project() -> ProjectFile {
        let mut p = init_project_from_media(
            Some("回片".into()),
            MediaAsset {
                media_id: "test".into(),
                path: "test.mp4".into(),
                duration_ms: 8000,
                width: 640,
                height: 360,
                fps: 24.,
                has_audio: true,
                size_bytes: 2000,
                sha256_prefix: "fixture".into(),
                preview: None,
            },
        );
        p.last_jianying_export = Some(JianyingExportReport {
            draft_dir: "本次".into(),
            draft_name: "本次".into(),
            wrote_to_jianying_local: true,
            clip_count: 1,
            subtitle_count: 0,
            overlay_count: 0,
            audio_clip_count: 0,
        });
        p
    }

    #[test]
    fn watch_is_bound_to_the_exact_draft_and_timeline() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fixture.hmproj.json");
        let mut p = project();
        let watch = ExportWatch::new(&p, &path).unwrap();
        assert!(watch.matches(&p, "本次"));
        assert!(!watch.matches(&p, "上次"));
        p.fps = 30.;
        assert!(!watch.matches(&p, "本次"));
        p.fps = 24.;
        p.revision += 1;
        assert!(!watch.matches(&p, "本次"));
        p.last_jianying_export
            .as_mut()
            .unwrap()
            .wrote_to_jianying_local = false;
        assert!(ExportWatch::new(&p, &path).is_none());
        p.last_jianying_export
            .as_mut()
            .unwrap()
            .wrote_to_jianying_local = true;
        p.last_jianying_export.as_mut().unwrap().draft_name = "../旧片".into();
        assert!(ExportWatch::new(&p, &path).is_none());
    }

    #[test]
    fn wait_for_new_complete_unambiguous_export_only() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("本次.mp4");
        fs::write(&file, b"old").unwrap();
        let mut watch =
            ExportWatch::new(&project(), &dir.path().join("fixture.hmproj.json")).unwrap();
        watch.baseline.retain(|p, _| p.starts_with(dir.path()));
        let start = watch.started;
        let at = |t| start + Duration::from_secs(t);
        fs::write(dir.path().join("其他.mp4"), b"other").unwrap();
        assert!(watch.poll_at(at(0), |_| true).unwrap().is_none());
        assert!(watch.poll_at(at(10), |_| true).unwrap().is_none());
        fs::write(&file, b"start").unwrap();
        assert!(watch.poll_at(at(12), |_| true).unwrap().is_none());
        fs::write(&file, b"complete").unwrap();
        assert!(watch.poll_at(at(18), |_| true).unwrap().is_none());
        assert!(watch.poll_at(at(23), |_| true).unwrap().is_none());
        assert!(watch.poll_at(at(24), |_| false).unwrap().is_none());
        let found = watch.poll_at(at(28), |_| true).unwrap().unwrap();
        assert_eq!(
            Path::new(&found).canonicalize().unwrap(),
            file.canonicalize().unwrap()
        );
        fs::write(dir.path().join("本次.mov"), b"other").unwrap();
        assert!(watch.poll_at(at(30), |_| true).is_err());
        assert!(watch.poll_at(at(1801), |_| true).is_err());
    }

    #[test]
    fn source_changes_abort_and_publish_never_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("回片.mov");
        let temp = dir.path().join("temporary.mov");
        let existing = dir.path().join("回片_音画校准.mov");
        fs::write(&source, b"original").unwrap();
        let snapshot = BTreeMap::from([(source.clone(), stamp(&source).unwrap())]);
        fs::write(&temp, b"verified").unwrap();
        fs::write(&existing, b"existing").unwrap();
        let dest = publish(&temp, &source, false).unwrap();
        assert_eq!(dest, dir.path().join("回片_音画校准_2.mov"));
        assert_eq!(fs::read(dest).unwrap(), b"verified");
        assert_eq!(fs::read(existing).unwrap(), b"existing");
        assert_eq!(fs::read(&source).unwrap(), b"original");
        recheck(&snapshot).unwrap();
        fs::write(&source, b"replaced file").unwrap();
        assert_eq!(recheck(&snapshot).unwrap_err().code, "SYNC_SOURCE_CHANGED");
    }

    #[test]
    fn check_only_and_apply_are_distinct_and_modified_outputs_are_rejected() {
        let root = tempfile::tempdir().unwrap();
        let out = root.path().join("copy.mp4");
        fs::write(&out, b"repaired").unwrap();
        let initial = classify(measured(&[60.; 6]));
        let mut verified = initial.clone();
        verified.status = SyncStatus::Corrected;
        verified.output_path = Some(out.display().to_string());
        let key = (
            BTreeMap::new(),
            PathBuf::from("video.mp4"),
            PathBuf::from("reference.mp4"),
            None,
        );
        let saved = RecentScan {
            key: key.clone(),
            initial,
            repaired: Some((stamp(&out).unwrap(), verified)),
        };
        assert_eq!(
            saved.lookup(&key, true).unwrap().status,
            SyncStatus::Corrected
        );
        assert_eq!(
            saved.lookup(&key, false).unwrap().status,
            SyncStatus::Detected
        );
        fs::write(&out, b"altered-copy").unwrap();
        assert_eq!(
            saved.lookup(&key, true).unwrap().status,
            SyncStatus::Detected
        );
        let mut other = key;
        other.3 = Some([1; 32]);
        assert!(saved.lookup(&other, true).is_none());
    }
}
