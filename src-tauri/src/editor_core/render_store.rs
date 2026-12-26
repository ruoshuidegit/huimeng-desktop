//! 预览、成片与剪映回片核验共用一次时间线合成。只保留每个工程的最近一版。
//! 导出副本独立于缓存，核验直出时只用编码之前分流的画面和声音。
use super::{
    av_sync::{recheck, snapshot, stamp, timeline_key, Stamp},
    ffmpeg::FfmpegTools,
    model::{EditorError, ProjectFile, RenderReport},
    render,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::Mutex,
};

#[derive(Serialize, Deserialize)]
struct Receipt {
    key: String,
    movie_digest: String,
    basis_digest: String,
    target_lufs: f64,
    report: RenderReport,
}

pub(super) struct Rendered {
    pub movie: PathBuf,
    pub basis: PathBuf,
    pub report: RenderReport,
    pub reused: bool,
    pub target_lufs: f64,
    movie_digest: String,
    version: (Stamp, Stamp),
}

impl Rendered {
    pub fn is_export(&self, p: &Path) -> Result<bool, EditorError> {
        Ok(stamp(p)?.size == self.version.0.size && digest(p)? == self.movie_digest)
    }

    pub fn verify(&self) -> Result<(), EditorError> {
        if (stamp(&self.movie)?, stamp(&self.basis)?) != self.version {
            return Err(EditorError::invalid_input(
                "参考片已更新，请重新核对当前工程",
            ));
        }
        Ok(())
    }
}

fn io_error(_: io::Error) -> EditorError {
    EditorError::io_error("无法保存成片或质检数据，请检查工程目录权限和可用空间")
}

pub(super) fn digest(p: &Path) -> Result<String, EditorError> {
    let mut f = fs::File::open(p).map_err(io_error)?;
    let mut state = Sha256::new();
    io::copy(&mut f, &mut state).map_err(io_error)?;
    Ok(hex::encode(state.finalize()))
}

fn folder(p: &ProjectFile, dir: &Path) -> PathBuf {
    dir.join(format!(
        "render-{}",
        hex::encode(&Sha256::digest(p.project_id.as_bytes())[..12])
    ))
}

fn key(project: &ProjectFile, tools: &FfmpegTools, lufs: f64) -> Result<String, EditorError> {
    let mut h = Sha256::new();
    h.update(b"hm-render-v2");
    let policy = super::entitlement::resolve_export_security_policy();
    if policy.add_trial_watermark {
        h.update(b"|wm|");
        if let Some(ref tid) = policy.trace_id {
            h.update(tid.as_bytes());
        }
    }
    h.update(env!("CARGO_PKG_VERSION"));
    h.update(timeline_key(project)?);
    serde_json::to_writer(
        &mut h,
        &(lufs, tools, stamp(&tools.ffmpeg_bin)?, snapshot(project)?),
    )
    .map_err(|_| EditorError::invalid_input("无法核对渲染参数"))?;
    Ok(hex::encode(h.finalize()))
}

fn read_receipt(dir: &Path) -> Option<Receipt> {
    serde_json::from_slice(&fs::read(dir.join("receipt.json")).ok()?).ok()
}

fn known_file(path: &Path, hash: &str) -> bool {
    path.symlink_metadata().is_ok_and(|m| m.is_file()) && digest(path).is_ok_and(|v| v == hash)
}

pub(super) fn acquire(
    tools: &FfmpegTools,
    project: &ProjectFile,
    dir: &Path,
    target: Option<f64>,
) -> Result<Rendered, EditorError> {
    static RENDER: Mutex<()> = Mutex::new(());
    let _guard = RENDER
        .lock()
        .map_err(|_| EditorError::io_error("无法读取渲染状态"))?;
    let dir = folder(project, dir);
    let master = dir.join("master.mp4");
    let basis = dir.join("clock.mov");
    let saved = read_receipt(&dir);
    // 质检沿用直出的实际响度，导出时则始终遵循显式指定的参数。
    let lufs = target
        .or_else(|| saved.as_ref().map(|r| r.target_lufs))
        .unwrap_or(project.target_lufs);
    let mut current_key = key(project, tools, lufs)?;
    if let Some(r) = saved {
        // 响度不达标仍按原回执提示。重新编码不会修复混音，不能因此重复合成。
        if r.key == current_key
            && r.report
                .decoded_duration_ms
                .abs_diff(project.rendered_total_duration_ms())
                <= 120
            && known_file(&master, &r.movie_digest)
            && known_file(&basis, &r.basis_digest)
        {
            return Ok(Rendered {
                version: (stamp(&master)?, stamp(&basis)?),
                movie: master,
                basis,
                report: r.report,
                reused: true,
                target_lufs: lufs,
                movie_digest: r.movie_digest,
            });
        }
    }
    let requested = target.unwrap_or(project.target_lufs);
    if requested != lufs {
        current_key = key(project, tools, requested)?;
    }
    let lufs = requested;
    let files = snapshot(project)?;
    fs::create_dir_all(&dir).map_err(io_error)?;
    let staging = tempfile::Builder::new()
        .prefix("encode-")
        .tempdir_in(&dir)
        .map_err(io_error)?;
    let scratch = staging.path();
    let temp = |ext: &str| {
        tempfile::Builder::new()
            .suffix(ext)
            .tempfile_in(scratch)
            .map_err(io_error)
    };
    let mp4 = temp(".mp4")?;
    let mov = temp(".mov")?;
    let mut report = render::compose(tools, project, mp4.path(), mov.path(), scratch, lufs)?;
    recheck(&files)?;
    if key(project, tools, lufs)? != current_key {
        return Err(EditorError::invalid_input("素材或渲染设置发生变化，请重试"));
    }
    let movie_digest = digest(mp4.path())?;
    let basis_digest = digest(mov.path())?;
    report.output_path = dunce::simplified(&master).display().to_string();
    let receipt = Receipt {
        key: current_key,
        movie_digest: movie_digest.clone(),
        basis_digest,
        target_lufs: lufs,
        report: report.clone(),
    };
    let mut meta = temp(".json")?;
    serde_json::to_writer(meta.as_file_mut(), &receipt)
        .map_err(|_| EditorError::io_error("无法记录质检基准"))?;
    mp4.persist(&master).map_err(|e| io_error(e.error))?;
    mov.persist(&basis).map_err(|e| io_error(e.error))?;
    meta.persist(dir.join("receipt.json"))
        .map_err(|e| io_error(e.error))?;
    Ok(Rendered {
        version: (stamp(&master)?, stamp(&basis)?),
        movie: master,
        basis,
        report,
        reused: false,
        target_lufs: lufs,
        movie_digest,
    })
}

pub fn export(
    tools: &FfmpegTools,
    project: &mut ProjectFile,
    output: &Path,
    dir: &Path,
    target: Option<f64>,
) -> Result<RenderReport, EditorError> {
    let output = dunce::simplified(output);
    let parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent).map_err(io_error)?;
    let existing = output.canonicalize().ok();
    if let Some(path) = existing.as_ref() {
        if project
            .source_media
            .iter()
            .map(|m| &m.path)
            .chain(project.audio_clips.iter().map(|a| &a.path))
            .any(|p| Path::new(p).canonicalize().ok().as_ref() == Some(path))
            || folder(project, dir)
                .canonicalize()
                .is_ok_and(|base| path.starts_with(base))
        {
            return Err(EditorError::invalid_input(
                "导出位置与素材或参考文件相同，请更换路径",
            ));
        }
    }
    let result = acquire(
        tools,
        project,
        dir,
        Some(target.unwrap_or(project.target_lufs)),
    )?;
    if !known_file(output, &result.movie_digest) {
        let dest = tempfile::NamedTempFile::new_in(parent).map_err(io_error)?;
        fs::copy(&result.movie, dest.path()).map_err(io_error)?;
        result.verify()?;
        dest.persist(output).map_err(|e| io_error(e.error))?;
    }
    result.verify()?;
    let mut report = result.report;
    report.output_path = output.display().to_string();
    project.last_render = Some(report.clone());
    project.touch();
    Ok(report)
}

pub(crate) fn preview(
    project: &ProjectFile,
    path: &Path,
    target: Option<f64>,
) -> Result<PathBuf, EditorError> {
    let tools = super::ffmpeg::resolve_ffmpeg_tools()?;
    let result = acquire(
        &tools,
        project,
        &super::rpc::project_work_dir(path),
        Some(target.unwrap_or(project.target_lufs)),
    )?;
    result.verify()?;
    Ok(result.movie)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::editor_core::ffmpeg::{make_command, probe_media, resolve_ffmpeg_tools};
    use crate::editor_core::model::init_project_from_media;

    #[test]
    fn curve_rates_keep_the_same_timeline_key_after_reopening() {
        use crate::editor_core::model::{load_project, save_project_atomic, MediaAsset};
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("draft.hmproj.json");
        let mut project = init_project_from_media(
            None,
            MediaAsset {
                media_id: "one".into(),
                path: "source.mp4".into(),
                duration_ms: 4000,
                width: 854,
                height: 480,
                fps: 24.,
                has_audio: true,
                size_bytes: 100,
                sha256_prefix: "sample".into(),
                preview: None,
            },
        );
        for (speed, ms) in [(1.8, 1209.), (1.5, 1417.)] {
            let rate = 1. + (speed - 1.) * (ms / 2500.);
            project.tracks[0].clips[0].speed = rate;
            save_project_atomic(&path, &project).unwrap();
            let restored = load_project(&path).unwrap();
            assert_eq!(restored.tracks[0].clips[0].speed, rate);
            assert_eq!(
                timeline_key(&project).unwrap(),
                timeline_key(&restored).unwrap()
            );
        }
    }

    #[test]
    fn preview_export_and_inspection_share_one_valid_version() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        let input = dir.join("input.mp4");
        let tools = resolve_ffmpeg_tools().unwrap();
        let status = make_command(&tools.ffmpeg_bin)
            .args([
                "-nostdin",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=256x144:r=24:d=1.5",
                "-c:v",
                "libx264",
                "-threads",
                "1",
                "-an",
            ])
            .arg(&input)
            .status()
            .unwrap();
        assert!(status.success());
        let mut project = init_project_from_media(None, probe_media(&tools, &input).unwrap());
        let first = acquire(&tools, &project, dir, Some(-16.)).unwrap();
        assert!(!first.reused);
        assert_ne!(digest(&first.basis).unwrap(), digest(&first.movie).unwrap());
        let dest = dir.join("release.mp4");
        export(&tools, &mut project, &dest, dir, Some(-16.)).unwrap();
        first.verify().unwrap();
        let hit = acquire(&tools, &project, dir, None).unwrap();
        assert!(hit.reused && hit.is_export(&dest).unwrap());
        // 模拟文件完整但响度超出目标，回执必须原样保留，不能误报通过。
        let folder = hit.movie.parent().unwrap();
        let mut saved = read_receipt(folder).unwrap();
        saved.report.audit_passed = false;
        fs::write(
            folder.join("receipt.json"),
            serde_json::to_vec(&saved).unwrap(),
        )
        .unwrap();
        let flagged = acquire(&tools, &project, dir, None).unwrap();
        assert!(flagged.reused && !flagged.report.audit_passed);
        hit.verify().unwrap();
        let correct = digest(&dest).unwrap();
        fs::write(&hit.movie, b"invalid").unwrap();
        let next = acquire(&tools, &project, dir, None).unwrap();
        assert!(!next.reused);
        assert_eq!(digest(&dest).unwrap(), correct);
        assert!(hit.verify().is_err());
        assert!(!acquire(&tools, &project, dir, Some(-14.)).unwrap().reused);
        let prior = key(&project, &tools, -14.).unwrap();
        project.tracks[0].clips[0].volume = 0.4;
        assert_ne!(key(&project, &tools, -14.).unwrap(), prior);
        project.tracks[0].clips[0].volume = 1.;
        assert_eq!(key(&project, &tools, -14.).unwrap(), prior);
        assert!(export(&tools, &mut project, &input, dir, Some(-14.)).is_err());
        fs::write(&input, b"new-source").unwrap();
        assert_ne!(key(&project, &tools, -14.).unwrap(), prior);
    }
}
