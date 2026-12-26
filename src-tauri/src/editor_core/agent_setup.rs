use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::json;

use super::model::EditorError;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentTargetPlan {
    pub target: String,
    pub skill_path: String,
    pub mcp_config_path: String,
    pub skill_written: bool,
    pub mcp_config_updated: bool,
    pub snippet: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentSetupResult {
    pub dry_run: bool,
    pub binary_path: String,
    pub skill_markdown: String,
    pub targets: Vec<AgentTargetPlan>,
}

pub fn built_in_skill_markdown(bin_path: &str) -> String {
    format!(
        r#"---
name: hm-edit
description: 操作慧梦本地自动剪辑引擎（hm-edit CLI 与 MCP），对本地视频执行零模型程序化去废片、9 宫格安全区抽帧看图、避脸花字包装、-16 LUFS 响度归一导出及一键直写剪映草稿。当用户使用 Codex、WorkBuddy 或 Claude Code 剪辑本地视频或与慧梦桌面端实时协同时使用。
---

# 慧梦本地自动剪辑引擎（`hm-edit`）

> 零本地模型、原片不上传、CLI/MCP 与 `huimeng-desktop` 本地剪辑工作台实时联动。

可执行命令：`{bin_path}`（或直接 `hm-edit`）

## 标准执行流程（严格遵守顺序）

1. **环境检查**：调用 `hm_doctor`（CLI：`hm-edit doctor`），确认 `ffmpeg`/`ffprobe`、本机硬件编码器、剪映草稿目录及桌面端联机状态（`gui_session_alive`）。
2. **绑定或初始化工程**：
   - 桌面端已打开视频时，直接 `hm_project_inspect` 读取当前 `revision` 与 `tracks`；
   - 否则用 `hm_project_init --video <绝对路径>` 创建 `.hmproj.json`。
3. **程序去废初筛（0 费用本地）**：
   - 执行 `hm_media_analyze`（建议 `auto_draft: true`），识别切镜头、黑屏、冻结帧、超短夹帧（`<200ms`）、片头/片尾死寂及原始响度；
   - 严禁自动裁剪 `in_speech == true`（跨越人声/对白保护区）的区间。
4. **9 宫格标尺抽帧看画面（核心视觉步骤）**：
   - 调用 `hm_media_extract_frames` 生成带安全区边界和 `UL/TC/UR/ML/C/MR/LL/BC/LR` 标尺的接触表 PNG；
   - **必须直接用多模态读图工具打开接触表 PNG**，亲自确认画面穿帮位置与人物面部占区，再选择与人脸零重叠（IoU=0）的 9 宫格安全锚点添加花字！
5. **字幕与专词纠偏（可选）**：
   - 有外挂字幕时用 `hm_subtitle_import` 导入并传入人物/道具专词表标出近音错字；
   - 无字幕且需识别时，仅调用 `hm_media_extract_audio` 导出 ~240KB/分钟 的 16kHz 单声道轻音频走云端轻量 ASR，绝不上传原视频。
5b. **保留原声与配乐（可选）**：
   - 默认保留 A1 原视频的人物对白、环境音和音效；字幕用于显示、校对与定位，不根据字幕合成或追加配音。不要自动静音或压低原声。
   - 需要配乐时使用 A3，混音优先让背景音乐避让原对白。不为填充 A2 生成音频；已有的用户音轨保留。
   - 导入本地配乐使用 `hm_audio_add`（CLI：`hm-edit audio add --track a3 --file <BGM>`）。
   - 调整音频淡入淡出与分段线性音量包络：`hm_audio_envelope`（CLI：`hm-edit audio envelope --clip-id <ID> --fade-in-ms 150 --fade-out-ms 250 --gain-points '...'`）或修剪音频 `hm-edit audio trim`；
   - 智能自动混音（按人声对白/250ms能量生成 `<=32` 点 BGM 包络）：`hm_audio_automix`（CLI：`hm-edit audio automix --profile tense --duck-db 8.0 [--apply]`）；
   - 0.01 BPM 节奏检测与避对白自动卡点：`hm_rhythm_analyze` 与 `hm_rhythm_plan`（CLI：`hm-edit rhythm analyze`、`hm-edit rhythm plan --mode beat_cuts --pace natural`）；
   - 云端 Seed Audio 1.5 分段配乐：`hm_score_profiles` 查看 12 套短剧情绪配器模板，`hm_score_cue_sheet` 按剧情/对白/节拍/选区生成提示词，`hm_score_submit` 幂等单次提交（永不自动重试扣费）；
   - 云端音频分离（零本地模型）：`hm_score_separate` 按 `<=60s` 自动切片与台词原话锚点分离人声/BGM/音效；
   - 在时间轴打剧情/节拍标记：`hm_marker_upsert`（CLI：`hm-edit marker add --at-ms <MS> --label <TEXT>` / `hm-edit marker remove <ID>`）。
6. **事务型草案提交（先审后写 + 乐观锁）**：
   - 提交 `hm_draft_propose` 必须携带最新的 `expected_revision` 与 `author`（`codex` / `workbuddy`）；
   - 如果桌面端本地剪辑窗口正开着，草案会实时推入右侧「待审草案」由人类剪辑师试听点击「采纳」；若处于无头批跑模式或用户明确授权，调用 `hm_draft_apply` 原子生效（如遇 `LOCKED_TARGET` 或 `409 REVISION_CONFLICT`，先重新 `inspect` 再协调）。
7. **交付与解码验收**：
   - 导出成品 MP4：`hm_render_mp4`（自动走硬件编码、2× 超采样花字合成、`-16 LUFS` 归一及解码核验）；
   - 导出多轨分轨 ZIP：`hm_export_stems`（CLI：`hm-edit export stems --format wav`，打包 `A1/A2/A3/Mix/SRT/SHA256` 清单）；
   - 导出分镜子视频 ZIP：`hm_export_clips_zip`（CLI：`hm-edit export clips-zip`，按 V1 切片输出规范化 MP4 + 清单）；
   - 交接给剪映精修：`hm_export_jianying`（默认直写本机剪映草稿目录，绝不覆盖旧工程）。
   - 30fps 切点隔离精修（CLI）：`hm-edit render post-finish`。

## 速报与审片批注闭环

- **紧凑速报（≤ 2 KB JSON）**：`hm_project_summary`（CLI：`hm-edit project summary`），适合子 Agent 汇报状态与输出路径。
- **结构化审片批注**：`hm_review_list`、`hm_review_add`、`hm_review_resolve`（CLI：`hm-edit review list|add|resolve`）；提交返修草案时传 `resolves_note_ids` 可在应用时自动核销，撤销时精准回滚且不丢失后续新批注。

## 导演级声学与配乐提示词铁律

- **台词 100% 保真与双引号锁定**：待朗读台词原样放在 `“……”` 内，重音与语气写在引号外；不得擅自删改字词或念出画面文字。
- **固有声线与当句动态分离**：括号内只写已知声线与 `@音频1~6`，括号外写当句情绪、停顿、距离或设备失真；绝不脑补未给的性别/年龄。
- **纯配乐与剥离纯视觉词**：删除“特写/推拉摇移/8K”等摄影词；Bgm 默认锁定 `纯器乐，不要人声`，对白期间压低避让；音频分离死守「正向目标 + 原话锚点 + <=60s 分片」。

## 项目管理与独立小工具

- **浏览本地工程列表**：调用 `hm_project_list`（CLI：`hm-edit project list`），获取所有工程及封面、时长、配音/导出状态；支持 `hm-edit project rename` / `duplicate` / `delete --confirm`。
- **独立运行实用小工具（无需新建工程）**：先调 `hm_tool_list`（CLI：`hm-edit tool list`），再调用 `hm_tool_run`：
  - `extract_audio`（提取 `asr_16k` / `hq_mp3` / `wav`）
  - `normalize_lufs`（视频无损直拷 + EBU R128 响度对齐）
  - `contact_sheet`（生成 9 宫格安全区抽帧大图）
  - `trim_clip`（硬件加速精准裁剪视频片段）
  - `quick_tts`（单句文案直接合成 MP3 配音）
"#
    )
}

pub fn resolve_hm_edit_binary_display() -> String {
    if let Ok(exe) = std::env::current_exe() {
        let clean = dunce::simplified(&exe).to_path_buf();
        if clean
            .file_stem()
            .and_then(|s| s.to_str())
            .is_some_and(|s| s.eq_ignore_ascii_case("hm-edit"))
        {
            return clean.display().to_string();
        }
        if let Some(parent) = clean.parent() {
            #[cfg(target_os = "windows")]
            let sibling = parent.join("hm-edit.exe");
            #[cfg(not(target_os = "windows"))]
            let sibling = parent.join("hm-edit");
            if sibling.is_file() {
                return sibling.display().to_string();
            }
        }
    }
    "hm-edit".to_string()
}

pub fn setup_agents(
    targets: &[String],
    apply: bool,
    bin_override: Option<&str>,
) -> Result<AgentSetupResult, EditorError> {
    let home = dirs::home_dir().ok_or_else(|| EditorError::io_error("无法读取用户主目录"))?;
    setup_agents_in_home(&home, targets, apply, bin_override)
}

pub fn setup_agents_in_home(
    home: &Path,
    targets: &[String],
    apply: bool,
    bin_override: Option<&str>,
) -> Result<AgentSetupResult, EditorError> {
    let bin_path = bin_override
        .map(|s| s.to_string())
        .unwrap_or_else(resolve_hm_edit_binary_display);
    let skill_md = built_in_skill_markdown(&bin_path);
    let normalized_targets: Vec<String> = if targets.is_empty() {
        vec![
            "codex".to_string(),
            "workbuddy".to_string(),
            "claude".to_string(),
        ]
    } else {
        targets
            .iter()
            .map(|t| t.trim().to_ascii_lowercase())
            .filter(|t| !t.is_empty())
            .collect()
    };

    let mut plans = Vec::new();
    for target in normalized_targets {
        match target.as_str() {
            "codex" => {
                let skill_path = home.join(".codex").join("skills").join("hm-edit").join("SKILL.md");
                let cfg_path = home.join(".codex").join("config.toml");
                let escaped_bin = bin_path.replace('\\', "\\\\").replace('"', "\\\"");
                let snippet = format!(
                    "[mcp_servers.hm-edit]\ncommand = \"{escaped_bin}\"\nargs = [\"mcp\"]\n"
                );
                let mut skill_written = false;
                let mut mcp_config_updated = false;
                if apply {
                    write_skill_file(&skill_path, &skill_md)?;
                    skill_written = true;
                    mcp_config_updated = append_codex_mcp_if_absent(&cfg_path, &snippet)?;
                }
                plans.push(AgentTargetPlan {
                    target,
                    skill_path: skill_path.display().to_string(),
                    mcp_config_path: cfg_path.display().to_string(),
                    skill_written,
                    mcp_config_updated,
                    snippet,
                });
            }
            "workbuddy" | "claude" => {
                let dir_name = if target == "workbuddy" {
                    ".workbuddy"
                } else {
                    ".claude"
                };
                let skill_path = home.join(dir_name).join("skills").join("hm-edit").join("SKILL.md");
                let cfg_path = if target == "claude" {
                    home.join(".claude.json")
                } else {
                    home.join(".workbuddy").join("mcp.json")
                };
                let snippet_json = json!({
                    "mcpServers": {
                        "hm-edit": {
                            "command": bin_path,
                            "args": ["mcp"]
                        }
                    }
                });
                let snippet = serde_json::to_string_pretty(&snippet_json).unwrap();
                let mut skill_written = false;
                let mut mcp_config_updated = false;
                if apply {
                    write_skill_file(&skill_path, &skill_md)?;
                    skill_written = true;
                    mcp_config_updated = merge_json_mcp_server(&cfg_path, &bin_path)?;
                }
                plans.push(AgentTargetPlan {
                    target,
                    skill_path: skill_path.display().to_string(),
                    mcp_config_path: cfg_path.display().to_string(),
                    skill_written,
                    mcp_config_updated,
                    snippet,
                });
            }
            other => {
                return Err(EditorError::invalid_input(format!(
                    "不支持的接入目标: {other}（支持 codex / workbuddy / claude）"
                )));
            }
        }
    }

    Ok(AgentSetupResult {
        dry_run: !apply,
        binary_path: bin_path,
        skill_markdown: skill_md,
        targets: plans,
    })
}

fn write_skill_file(path: &Path, content: &str) -> Result<(), EditorError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|err| EditorError::io_error(format!("创建 Skill 目录失败: {err}")))?;
    }
    fs::write(path, content)
        .map_err(|err| EditorError::io_error(format!("写入 SKILL.md 失败: {err}")))
}

fn append_codex_mcp_if_absent(cfg_path: &Path, snippet: &str) -> Result<bool, EditorError> {
    let existing = fs::read_to_string(cfg_path).unwrap_or_default();
    if existing.contains("[mcp_servers.hm-edit]") || existing.contains("[mcp_servers.\"hm-edit\"]") {
        return Ok(false);
    }
    if let Some(parent) = cfg_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|err| EditorError::io_error(format!("创建 Codex 配置目录失败: {err}")))?;
    }
    let next = if existing.trim().is_empty() {
        snippet.to_string()
    } else {
        format!("{}\n\n{}", existing.trim_end(), snippet)
    };
    fs::write(cfg_path, next)
        .map_err(|err| EditorError::io_error(format!("更新 Codex config.toml 失败: {err}")))?;
    Ok(true)
}

fn merge_json_mcp_server(cfg_path: &Path, bin_path: &str) -> Result<bool, EditorError> {
    let mut root: serde_json::Value = if cfg_path.is_file() {
        let raw = fs::read_to_string(cfg_path)
            .map_err(|err| EditorError::io_error(format!("读取 MCP 配置失败: {err}")))?;
        serde_json::from_str(&raw).unwrap_or_else(|_| json!({}))
    } else {
        json!({})
    };
    if !root.is_object() {
        root = json!({});
    }
    let obj = root.as_object_mut().unwrap();
    let servers = obj
        .entry("mcpServers")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| EditorError::invalid_input("目标配置文件中的 mcpServers 不是对象"))?;
    if servers.contains_key("hm-edit") {
        return Ok(false);
    }
    servers.insert(
        "hm-edit".to_string(),
        json!({
            "command": bin_path,
            "args": ["mcp"]
        }),
    );
    if let Some(parent) = cfg_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|err| EditorError::io_error(format!("创建 MCP 配置目录失败: {err}")))?;
    }
    fs::write(
        cfg_path,
        serde_json::to_string_pretty(&root).unwrap() + "\n",
    )
    .map_err(|err| EditorError::io_error(format!("写入 MCP 配置失败: {err}")))?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_setup_dry_run_never_writes_and_apply_preserves_existing_keys() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        fs::create_dir_all(home.join(".codex")).unwrap();
        fs::write(
            home.join(".codex/config.toml"),
            "model = \"gpt-5\"\n[mcp_servers.existing]\ncommand = \"foo\"\n",
        )
        .unwrap();
        fs::write(
            home.join(".claude.json"),
            "{\"theme\":\"dark\",\"mcpServers\":{\"other\":{\"command\":\"bar\"}}}",
        )
        .unwrap();

        let dry = setup_agents_in_home(
            home,
            &["codex".into(), "workbuddy".into(), "claude".into()],
            false,
            Some("/usr/local/bin/hm-edit"),
        )
        .unwrap();
        assert!(dry.dry_run);
        assert!(!home.join(".codex/skills/hm-edit/SKILL.md").exists());

        let applied = setup_agents_in_home(
            home,
            &["codex".into(), "workbuddy".into(), "claude".into()],
            true,
            Some("/usr/local/bin/hm-edit"),
        )
        .unwrap();
        assert!(!applied.dry_run);
        assert!(home.join(".codex/skills/hm-edit/SKILL.md").is_file());
        assert!(home.join(".workbuddy/skills/hm-edit/SKILL.md").is_file());
        assert!(home.join(".claude/skills/hm-edit/SKILL.md").is_file());

        let toml = fs::read_to_string(home.join(".codex/config.toml")).unwrap();
        assert!(toml.contains("[mcp_servers.existing]"));
        assert!(toml.contains("[mcp_servers.hm-edit]"));

        let claude: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(home.join(".claude.json")).unwrap()).unwrap();
        assert_eq!(claude["theme"], "dark");
        assert_eq!(claude["mcpServers"]["other"]["command"], "bar");
        assert_eq!(claude["mcpServers"]["hm-edit"]["command"], "/usr/local/bin/hm-edit");
    }
}
