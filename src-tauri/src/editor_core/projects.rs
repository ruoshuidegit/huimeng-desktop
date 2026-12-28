use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::model::{
    editor_data_root, load_project, now_iso, save_project_atomic, stable_uuid, EditorError,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectSummary {
    pub project_id: String,
    pub name: String,
    pub project_path: String,
    pub project_dir: String,
    pub poster_path: Option<String>,
    pub duration_ms: u64,
    pub width: u32,
    pub height: u32,
    pub aspect_ratio: String,
    pub fps: f64,
    pub revision: u64,
    pub clip_count: usize,
    pub subtitle_count: usize,
    pub overlay_count: usize,
    pub dub_count: usize,
    pub bgm_count: usize,
    pub has_render: bool,
    pub last_render_path: Option<String>,
    pub has_jianying_export: bool,
    pub last_jianying_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloud_source_label: Option<String>,
    pub updated_at: String,
    pub modified_secs: u64,
    pub disk_bytes: u64,
    #[serde(default)]
    pub cache_bytes: u64,
    #[serde(default)]
    pub cloud_cache_bytes: u64,
}

pub fn projects_root_dir() -> Result<PathBuf, EditorError> {
    Ok(editor_data_root()?.join("projects"))
}

fn sanitize_project_folder_prefix(raw: &str) -> String {
    let s: String = raw
        .trim()
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' || c as u32 >= 0x4e00 {
                c
            } else {
                '_'
            }
        })
        .take(32)
        .collect();
    if s.is_empty() {
        "project".to_string()
    } else {
        s
    }
}

pub fn summarize_project(project_path: &Path) -> Result<ProjectSummary, EditorError> {
    let clean_proj = dunce::simplified(project_path).to_path_buf();
    let project = load_project(&clean_proj)?;
    let meta = fs::metadata(&clean_proj)
        .map_err(|err| EditorError::io_error(format!("读取工程属性失败: {err}")))?;
    let modified_secs = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let proj_dir = clean_proj
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));

    let poster_path = project.source_media.iter().find_map(|m| {
        m.preview
            .as_ref()
            .and_then(|p| p.poster_path.as_ref())
            .filter(|p| Path::new(p).is_file())
            .cloned()
    });

    let clip_count = project
        .primary_video_track()
        .map(|t| t.clips.len())
        .unwrap_or(0);
    let dub_count = project
        .audio_clips
        .iter()
        .filter(|c| c.track_id == "a2")
        .count();
    let bgm_count = project
        .audio_clips
        .iter()
        .filter(|c| c.track_id == "a3")
        .count();

    let last_render_path = project
        .last_render
        .as_ref()
        .map(|r| r.output_path.clone())
        .filter(|p| Path::new(p).is_file());
    let last_jianying_dir = project
        .last_jianying_export
        .as_ref()
        .map(|e| e.draft_dir.clone())
        .filter(|d| Path::new(d).is_dir());

    let cloud_source_label = project.cloud_binding.as_ref().map(|binding| {
        let mut nums = binding.episode_numbers.clone();
        nums.sort_unstable();
        nums.dedup();
        match nums.as_slice() {
            [] => "云端工程".to_string(),
            [single] => format!("云端 · 第{single}集"),
            [first, .., last] if nums.windows(2).all(|w| w[1] == w[0] + 1) => {
                format!("云端 · 第{first}-{last}集")
            }
            _ => format!("云端 · {}集", nums.len()),
        }
    });

    let refs = super::storage::collect_project_referenced_paths(&project);
    let cache_bytes = super::storage::inspect_project_cache_targets_with_refs(&proj_dir, &refs).1;
    let cloud_cache_bytes = super::storage::project_cloud_cache_bytes_with_refs(&refs);

    Ok(ProjectSummary {
        project_id: project.project_id.clone(),
        name: project.name.clone(),
        project_path: clean_proj.display().to_string(),
        project_dir: proj_dir.display().to_string(),
        poster_path,
        duration_ms: project.total_duration_ms(),
        width: project.width,
        height: project.height,
        aspect_ratio: project.aspect_ratio.clone(),
        fps: project.fps,
        revision: project.revision,
        clip_count,
        subtitle_count: project.subtitles.len(),
        overlay_count: project.overlays.len(),
        dub_count,
        bgm_count,
        has_render: last_render_path.is_some(),
        last_render_path,
        has_jianying_export: last_jianying_dir.is_some(),
        last_jianying_dir,
        cloud_source_label,
        updated_at: project.updated_at.clone(),
        modified_secs,
        disk_bytes: super::storage::dir_size_bytes(&proj_dir),
        cache_bytes,
        cloud_cache_bytes,
    })
}

pub fn list_projects_in(root: &Path) -> Vec<ProjectSummary> {
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut items = Vec::new();
    for entry in entries.flatten() {
        let candidate = entry.path().join("project.hmproj.json");
        if !candidate.is_file() {
            continue;
        }
        if let Ok(summary) = summarize_project(&candidate) {
            items.push(summary);
        }
    }
    items.sort_by(|a, b| {
        b.modified_secs
            .cmp(&a.modified_secs)
            .then_with(|| a.name.cmp(&b.name))
    });
    items
}

pub fn list_projects() -> Vec<ProjectSummary> {
    let Ok(root) = projects_root_dir() else {
        return Vec::new();
    };
    list_projects_in(&root)
}

pub fn rename_project(project_path: &Path, new_name: &str) -> Result<ProjectSummary, EditorError> {
    let trimmed = new_name.trim();
    if trimmed.is_empty() {
        return Err(EditorError::invalid_input("工程名称不能为空"));
    }
    let clean_proj = dunce::simplified(project_path).to_path_buf();
    let mut proj = load_project(&clean_proj)?;
    proj.name = trimmed.chars().take(80).collect();
    proj.touch();
    save_project_atomic(&clean_proj, &proj)?;
    summarize_project(&clean_proj)
}

pub fn duplicate_project_in(
    root: &Path,
    project_path: &Path,
    new_name: Option<&str>,
) -> Result<ProjectSummary, EditorError> {
    let clean_src = dunce::simplified(project_path).to_path_buf();
    let mut proj = load_project(&clean_src)?;
    let stamp = now_iso();
    let new_id = stable_uuid("proj_dup", &format!("{}:{}", proj.project_id, stamp));
    let resolved_name = new_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| format!("{} 副本", proj.name));

    proj.project_id = new_id.clone();
    proj.name = resolved_name;
    proj.revision = 1;
    proj.last_render = None;
    proj.last_jianying_export = None;
    proj.pending_drafts.clear();
    proj.undo_stack.clear();
    proj.redo_stack.clear();
    proj.touch();

    let folder_name = format!(
        "{}-{}",
        sanitize_project_folder_prefix(&proj.name),
        &new_id[..8]
    );
    let dst_path = root.join(folder_name).join("project.hmproj.json");
    save_project_atomic(&dst_path, &proj)?;
    summarize_project(&dst_path)
}

pub fn duplicate_project(
    project_path: &Path,
    new_name: Option<&str>,
) -> Result<ProjectSummary, EditorError> {
    let root = projects_root_dir()?;
    duplicate_project_in(&root, project_path, new_name)
}

pub fn delete_project_in(root: &Path, project_path: &Path) -> Result<Value, EditorError> {
    if project_path.file_name().and_then(|s| s.to_str()) != Some("project.hmproj.json") {
        return Err(EditorError::invalid_input(
            "安全保护：只能删除托管的 project.hmproj.json 工程文件",
        ));
    }
    if !root.is_dir() {
        return Err(EditorError::not_found("本地工程根目录不存在"));
    }
    let Some(project_dir) = project_path.parent() else {
        return Err(EditorError::invalid_input("无效的工程目录路径"));
    };
    if !project_dir.is_dir() {
        return Err(EditorError::not_found("目标工程目录不存在"));
    }

    let canon_root = fs::canonicalize(root)
        .map_err(|err| EditorError::io_error(format!("校验工程根目录失败: {err}")))?;
    let canon_dir = fs::canonicalize(project_dir)
        .map_err(|err| EditorError::io_error(format!("校验目标工程目录失败: {err}")))?;

    if canon_dir.parent() != Some(canon_root.as_path()) {
        return Err(EditorError::new(
            "FORBIDDEN_PATH",
            403,
            "安全保护：仅允许删除本地托管目录（~/.huimeng/editor/projects）内的直属工程，且绝不删除原始视频",
        ));
    }

    let freed_project_bytes = super::storage::dir_size_bytes(&canon_dir);
    fs::remove_dir_all(&canon_dir)
        .map_err(|err| EditorError::io_error(format!("删除工程目录失败: {err}")))?;

    Ok(json!({
        "deleted_project_path": dunce::simplified(project_path).display().to_string(),
        "deleted_dir": dunce::simplified(&canon_dir).display().to_string(),
        "freed_project_bytes": freed_project_bytes,
        "total_freed_bytes": freed_project_bytes
    }))
}

pub fn delete_project(project_path: &Path) -> Result<Value, EditorError> {
    let out = super::storage::delete_project_with_options(project_path, false)?;
    Ok(json!({
        "deleted_project_path": out.deleted_project_path,
        "deleted_dir": out.deleted_dir,
        "freed_project_bytes": out.freed_project_bytes,
        "freed_cloud_cache_bytes": out.freed_cloud_cache_bytes,
        "deleted_cloud_cache_files": out.deleted_cloud_cache_files,
        "total_freed_bytes": out.total_freed_bytes
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::editor_core::model::{init_project_from_media, MediaAsset};

    #[test]
    fn lists_renames_duplicates_and_safely_deletes_projects() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("projects");
        fs::create_dir_all(&root).unwrap();

        let raw_video = dir.path().join("raw_source.mp4");
        fs::write(&raw_video, b"raw-video-untouched").unwrap();

        let mut p1 = init_project_from_media(
            Some("短剧第一集".into()),
            MediaAsset {
                media_id: "m1".into(),
                path: raw_video.display().to_string(),
                duration_ms: 4200,
                width: 1080,
                height: 1920,
                fps: 30.0,
                has_audio: true,
                size_bytes: 19,
                sha256_prefix: "1234".into(),
                preview: None,
            },
        );
        p1.subtitles.push(crate::editor_core::model::SubtitleCue {
            cue_id: "c1".into(),
            start_ms: 0,
            end_ms: 1500,
            text: "你好世界".into(),
            role: "narrator".into(),
            speaker: None,
            typo_hint: None,
        });
        let p1_path = root.join("ep1").join("project.hmproj.json");
        save_project_atomic(&p1_path, &p1).unwrap();

        let listed = list_projects_in(&root);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, "短剧第一集");
        assert_eq!(listed[0].subtitle_count, 1);

        let renamed = rename_project(&p1_path, "冲破天地桎梏 EP1").unwrap();
        assert_eq!(renamed.name, "冲破天地桎梏 EP1");

        let dup = duplicate_project_in(&root, &p1_path, None).unwrap();
        assert_eq!(dup.name, "冲破天地桎梏 EP1 副本");
        assert_ne!(dup.project_id, renamed.project_id);
        assert_eq!(list_projects_in(&root).len(), 2);

        // Reject deletion outside managed root even if named project.hmproj.json.
        let outside_dir = dir.path().join("outside");
        fs::create_dir_all(&outside_dir).unwrap();
        let outside_proj = outside_dir.join("project.hmproj.json");
        save_project_atomic(&outside_proj, &p1).unwrap();
        let err = delete_project_in(&root, &outside_proj).unwrap_err();
        assert_eq!(err.code, "FORBIDDEN_PATH");
        assert!(outside_proj.is_file());

        // Safe delete removes duplicate folder only, leaving raw video & p1 untouched.
        delete_project_in(&root, Path::new(&dup.project_path)).unwrap();
        assert!(!Path::new(&dup.project_path).exists());
        assert_eq!(list_projects_in(&root).len(), 1);
        assert!(p1_path.is_file());
        assert!(raw_video.is_file());
    }
}
