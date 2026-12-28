use std::fs;
use std::io::{self, Read};
use std::path::PathBuf;
use std::process::ExitCode;

use huimeng_desktop_lib::editor_core::agent_setup::setup_agents;
use huimeng_desktop_lib::editor_core::mcp::run_mcp_stdio;
use huimeng_desktop_lib::editor_core::model::EditorError;
use huimeng_desktop_lib::editor_core::rpc::dispatch_smart;
use serde_json::{json, Value};

fn usage_text() -> &'static str {
    r#"hm-edit - 慧梦本地自动剪辑引擎 CLI & MCP（零本地模型 / 支持 Codex & WorkBuddy）

用法:
  hm-edit doctor
  hm-edit project list
  hm-edit project init --video <VIDEO_FILE>... [--project <HMPROJ>] [--name <TITLE>]
  hm-edit project open --project <HMPROJ>
  hm-edit project inspect [--project <HMPROJ>]
  hm-edit project summary [--project <HMPROJ>]
  hm-edit project rename --project <HMPROJ> --name <NEW_TITLE>
  hm-edit project duplicate --project <HMPROJ> [--name <NEW_TITLE>]
  hm-edit project delete --project <HMPROJ> --confirm
  hm-edit tool list
  hm-edit tool run <TOOL_ID> [--video <MP4>] [--mode asr_16k|hq_mp3|wav] [--target-lufs -16.0] [--max-frames 16] [--start-ms <MS>] [--end-ms <MS>] [--provider system_tts|huimeng_cloud] [--voice <VOICE>] [--text <TEXT>] [--output <FILE>] [--out-dir <DIR>]
  hm-edit media append --video <VIDEO_FILE>... [--project <HMPROJ>]
  hm-edit media analyze [--project <HMPROJ>] [--auto-draft]
  hm-edit media extract-frames [--project <HMPROJ>] [--max-frames 16] [--out-dir <DIR>]
  hm-edit media extract-audio [--project <HMPROJ>] [--output <MP3_FILE>]
  hm-edit subtitle import [--project <HMPROJ>] --srt <SRT_FILE> [--glossary 词1,词2]
  hm-edit subtitle auto [--project <HMPROJ>] [--drafts <JSON>] [--glossary 词1,词2] [--no-vad] [--replace]
  hm-edit draft propose [--project <HMPROJ>] --expected-revision <N> [--author codex] [--summary <TEXT>] (--ops-json <JSON> | --ops-file <FILE> | --input -)
  hm-edit draft apply <DRAFT_ID> [--project <HMPROJ>] [--expected-revision <N>] --confirm
  hm-edit draft discard <DRAFT_ID> [--project <HMPROJ>]
  hm-edit draft undo [--project <HMPROJ>]
  hm-edit dub status
  hm-edit audio add [--project <HMPROJ>] --track a2|a3 --file <AUDIO_FILE> [--start-ms 0] [--volume 1.0] [--label <TEXT>]
  hm-edit audio trim [--project <HMPROJ>] --clip-id <ID> --new-duration-ms <MS> [--start-ms <MS>] [--new-source-in-ms <MS>]
  hm-edit audio envelope [--project <HMPROJ>] --clip-id <ID> [--volume <0..2>] [--fade-in-ms <MS>] [--fade-out-ms <MS>] [--gain-points <JSON>]
  hm-edit audio automix [--project <HMPROJ>] [--clip-id <ID>] [--profile calm|tense|acute] [--duck-db 7.5] [--impact-ms <MS>] [--apply]
  hm-edit audio remove [--project <HMPROJ>] <CLIP_ID>
  hm-edit audio mix [--project <HMPROJ>] [--original-volume <0..2>] [--dub-volume <0..2>] [--bgm-volume <0..2>] [--duck-gain <0..1>] [--duck | --no-duck] [--mute-original | --unmute-original] [--audio-finish-preset off|gentle_denoise|cinema_vocal] [--dialogue-space-filter off|flashback|phone] [--ambient-bed-lpf-hz <480..1000>]
  hm-edit rhythm analyze [--project <HMPROJ>] [--source auto|bgm|original|visual] [--clip-id <ID>] [--bpm-min 70] [--bpm-max 160]
  hm-edit rhythm plan [--project <HMPROJ>] [--mode markers|beat_cuts] [--pace fast|natural|calm] [--max-markers 48] [--apply]
  hm-edit marker add [--project <HMPROJ>] --at-ms <MS> [--label <TEXT>] [--color <HEX>] [--marker-id <ID>]
  hm-edit marker remove [--project <HMPROJ>] (<MARKER_ID> | --marker-id <ID>)
  hm-edit qc check --video <待检成片> (--project <HMPROJ> | --reference <同版参考片>) [--apply]
  hm-edit sync check --video <剪映成片> (--project <HMPROJ> | --reference <同版参考片>) [--apply]
  hm-edit render mp4 [--project <HMPROJ>] [--output <MP4_FILE>] [--target-lufs -16.0]
  hm-edit render post-finish [--project <HMPROJ>] [--output <MP4_FILE>] [--target-lufs -16.0]
  hm-edit review list [--project <HMPROJ>] [--status open|addressed|dismissed|all]
  hm-edit review add [--project <HMPROJ>] --start-ms <MS> [--end-ms <MS>] [--target-type range|clip|subtitle|score_cue|marker] [--target-id <ID>] [--category pacing|cut|subtitle|audio|music|visual|other] --comment <TEXT>
  hm-edit review resolve [--project <HMPROJ>] --note-id <ID> [--status addressed|dismissed|open]
  hm-edit export jianying [--project <HMPROJ>] [--write-local] [--out-dir <DIR>]
  hm-edit export stems [--project <HMPROJ>] [--format wav|mp3] [--output <ZIP_FILE>] [--target-lufs -16.0] [--no-duck] [--no-subtitles]
  hm-edit export clips-zip [--project <HMPROJ>] [--output <ZIP_FILE>] [--no-audio]
  hm-edit score status
  hm-edit music plan [--project <HMPROJ>] [--density diegetic_only|restrained|standard|dense|adaptive] [--music-dir <DIR>]
  hm-edit music arrange [--project <HMPROJ>] --expected-revision <N> [--density diegetic_only|restrained|standard|dense|adaptive] [--music-dir <DIR>] --confirm
  hm-edit music audit [--project <HMPROJ>] [--video <MP4_FILE>] [--density diegetic_only|restrained|standard|dense|adaptive]
  hm-edit score profiles
  hm-edit score jobs
  hm-edit script apply [--project <HMPROJ>] --expected-revision <N> (--input <JSON> | --input -) [--pack-code <CODE>]
  hm-edit clip tag-scenes [--project <HMPROJ>] (--input <JSON> | --input -)
  hm-edit score cue-sheet [--project <HMPROJ>] [--profile <ID|auto>] [--tension calm|uneasy|tense|acute] [--mood <TEXT>] [--style <TEXT>] [--start-ms <MS>] [--end-ms <MS>] [--duration-s <S>]
  hm-edit score auto-plan [--project <HMPROJ>] [--max-cues <N>] [--duration-s <S>] [--batch-id <ID>] [--provider auto|huimeng_cloud|volc_ark] [--reuse-mode reuse_first|library_only|fresh] [--series-key <KEY>] [--max-unique <N>]
  hm-edit score bank [--project <HMPROJ>] [--series-key <KEY>]
  hm-edit score batch [--project <HMPROJ>] [--batch-id <ID>] [--max-cues <N>] [--duration-s <S>] [--max-credits <N>] [--reuse-mode reuse_first|library_only|fresh] [--series-key <KEY>] [--max-unique <N>] [--input <JSON> | --input -] [--keep-a3] [--dry-run]
  hm-edit score submit [--project <HMPROJ>] --prompt <TEXT> [--start-ms <MS>] [--duration-s <S>] [--job-id <ID>] [--provider auto|huimeng_cloud|volc_ark] [--max-credits <N>] [--auto-import] [--dry-run]
  hm-edit score import [--project <HMPROJ>] --job-id <ID> [--track a3|a2] [--start-ms <MS>] [--replace-overlap]
  hm-edit score separate [--project <HMPROJ>] [--start-ms <MS>] [--end-ms <MS>] [--chunk-s 55] [--stems dialogue,bgm,sfx] [--mute-original] [--dry-run]
  hm-edit score separate-local [--project <HMPROJ>] [--start-ms <MS>] [--end-ms <MS>] [--mute-original] [--no-backfill-bed]
  hm-edit mcp
  hm-edit agent-setup [--codex] [--workbuddy] [--claude] [--apply | --dry-run] [--bin <PATH>]
"#
}

struct ParsedArgs {
    positionals: Vec<String>,
    project: Option<PathBuf>,
    multi_videos: Vec<String>,
    flags: std::collections::HashMap<String, String>,
    booleans: std::collections::HashSet<String>,
}

fn collect_cli_videos(parsed: &ParsedArgs) -> Result<Vec<String>, EditorError> {
    let mut videos: Vec<String> = Vec::new();
    for v in parsed.multi_videos.iter().chain(parsed.positionals.iter()) {
        let trimmed = v.trim();
        if !trimmed.is_empty() {
            videos.push(trimmed.to_string());
        }
    }
    if videos.is_empty() {
        return Err(EditorError::invalid_input("缺少 --video <VIDEO_FILE>"));
    }
    Ok(videos)
}

fn parse_tail(args: &[String]) -> Result<ParsedArgs, EditorError> {
    let mut positionals = Vec::new();
    let mut project = None;
    let mut multi_videos = Vec::new();
    let mut flags = std::collections::HashMap::new();
    let mut booleans = std::collections::HashSet::new();

    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if !arg.starts_with("--") && arg != "-h" {
            positionals.push(arg.clone());
            i += 1;
            continue;
        }
        if arg == "--help" || arg == "-h" {
            booleans.insert("help".to_string());
            i += 1;
            continue;
        }
        let key = arg.trim_start_matches("--");
        match key {
            "auto-draft" | "confirm" | "write-local" | "no-write-local" | "codex" | "workbuddy"
            | "claude" | "apply" | "dry-run" | "duck"
            | "no-duck" | "mute-original" | "unmute-original" | "auto-import" | "no-subtitles"
            | "keep-a3"
            | "replace-overlap" | "no-audio" | "no-vad" | "replace" | "no-backfill-bed"
            | "purge-cloud-cache" => {
                booleans.insert(key.to_string());
                i += 1;
            }
            "project" | "video" | "name" | "reference" | "max-frames" | "out-dir" | "output" | "srt"
            | "srt-content" | "glossary" | "expected-revision" | "author" | "source"
            | "summary" | "ops-json" | "ops-file" | "input" | "draft-id" | "target-lufs"
            | "bin" | "provider" | "voice" | "text" | "start-ms" | "end-ms"
            | "mode" | "track" | "file" | "volume" | "label" | "original-volume"
            | "dub-volume" | "bgm-volume" | "duck-gain" | "clip-id" | "at-ms" | "color"
            | "marker-id" | "fade-in-ms" | "fade-out-ms" | "gain-points"
            | "new-duration-ms" | "new-source-in-ms" | "profile" | "duck-db"
            | "impact-ms" | "bpm-min" | "bpm-max" | "pace" | "max-markers"
            | "mood" | "style" | "duration-s" | "prompt" | "job-id" | "format"
            | "tension" | "chunk-s" | "stems" | "max-credits" | "max-cues" | "batch-id" | "pack-code"
            | "reuse-mode" | "series-key" | "max-unique" | "drafts"
            | "audio-finish-preset" | "dialogue-space-filter" | "ambient-bed-lpf-hz"
            | "density" | "music-density" | "music-dir"
            | "status" | "target-type" | "target-id" | "category" | "comment" | "note-id" => {
                if i + 1 >= args.len() {
                    return Err(EditorError::invalid_input(format!("参数 --{key} 缺少取值")));
                }
                let val = args[i + 1].clone();
                if key == "project" {
                    project = Some(PathBuf::from(val));
                } else if key == "video" {
                    multi_videos.push(val);
                } else {
                    flags.insert(key.to_string(), val);
                }
                i += 2;
            }
            _ => {
                return Err(EditorError::invalid_input(format!("未知参数: {arg}")));
            }
        }
    }

    Ok(ParsedArgs {
        positionals,
        project,
        multi_videos,
        flags,
        booleans,
    })
}

fn run() -> Result<Option<Value>, EditorError> {
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    if raw_args.is_empty() || raw_args[0] == "--help" || raw_args[0] == "-h" || raw_args[0] == "help"
    {
        println!("{}", usage_text());
        return Ok(None);
    }

    let group = raw_args[0].as_str();
    match group {
        "mcp" => {
            run_mcp_stdio()?;
            return Ok(None);
        }
        "doctor" => {
            let val = dispatch_smart("doctor", &json!({}), None)?;
            return Ok(Some(val));
        }
        "agent-setup" => {
            let parsed = parse_tail(&raw_args[1..])?;
            if parsed.booleans.contains("help") {
                println!("{}", usage_text());
                return Ok(None);
            }
            let mut targets = Vec::new();
            for t in ["codex", "workbuddy", "claude"] {
                if parsed.booleans.contains(t) {
                    targets.push(t.to_string());
                }
            }
            let apply = parsed.booleans.contains("apply") && !parsed.booleans.contains("dry-run");
            let res = setup_agents(
                &targets,
                apply,
                parsed.flags.get("bin").map(String::as_str),
            )?;
            return Ok(Some(serde_json::to_value(res).unwrap()));
        }
        _ => {}
    }

    if raw_args.len() < 2 {
        return Err(EditorError::invalid_input(format!(
            "子命令不完整，请运行 `hm-edit --help` 查看用法（收到: {group}）"
        )));
    }
    let sub = raw_args[1].as_str();
    let parsed = parse_tail(&raw_args[2..])?;
    if parsed.booleans.contains("help") {
        println!("{}", usage_text());
        return Ok(None);
    }

    let proj_ref = parsed.project.as_deref();
    let val = match (group, sub) {
        ("sync" | "qc", "check") => {
            use huimeng_desktop_lib::editor_core::{av_sync, model::load_project};
            let videos = collect_cli_videos(&parsed)?;
            let reference = parsed.flags.get("reference").map(std::path::Path::new);
            if videos.len() != 1 || proj_ref.is_some() == reference.is_some() {
                return Err(EditorError::invalid_input("请指定一个待测视频，以及 --reference 或 --project 二者之一"));
            }
            let project = proj_ref.map(load_project).transpose()?;
            let report = av_sync::run(
                project.as_ref(), proj_ref, std::path::Path::new(&videos[0]), reference,
                parsed.booleans.contains("apply"), || {
                    if let (Some(file), Some(base)) = (proj_ref, project.as_ref()) {
                        if av_sync::timeline_key(base)? != av_sync::timeline_key(&load_project(file)?)? {
                            return Err(EditorError::invalid_input("工程版本已变化，请重试"));
                        }
                    }
                    Ok(())
                }
            )?;
            serde_json::to_value(report).map_err(|_| EditorError::io_error("无法读取同步检测结果"))?
        }
        ("project", "init") => {
            let videos = collect_cli_videos(&parsed)?;
            let mut params = if videos.len() == 1 {
                json!({ "video_path": videos[0] })
            } else {
                json!({ "video_paths": videos })
            };
            if let Some(p) = proj_ref {
                params["project_path"] = json!(p.display().to_string());
            }
            if let Some(n) = parsed.flags.get("name") {
                params["name"] = json!(n);
            }
            dispatch_smart("project.init", &params, proj_ref)?
        }
        ("media", "append") => {
            let videos = collect_cli_videos(&parsed)?;
            dispatch_smart("media.append", &json!({ "video_paths": videos }), proj_ref)?
        }
        ("project", "open") => {
            let p = proj_ref
                .map(|path| path.display().to_string())
                .or_else(|| parsed.positionals.first().cloned())
                .ok_or_else(|| EditorError::invalid_input("缺少 --project <HMPROJ>"))?;
            dispatch_smart("project.open", &json!({ "project_path": p }), proj_ref)?
        }
        ("project", "list") => dispatch_smart("project.list", &json!({}), None)?,
        ("project", "rename") => {
            let p = proj_ref
                .map(|path| path.display().to_string())
                .or_else(|| parsed.positionals.first().cloned())
                .ok_or_else(|| EditorError::invalid_input("缺少 --project <HMPROJ>"))?;
            let name = parsed
                .flags
                .get("name")
                .cloned()
                .or_else(|| parsed.positionals.get(1).cloned())
                .ok_or_else(|| EditorError::invalid_input("缺少 --name <NEW_TITLE>"))?;
            dispatch_smart(
                "project.rename",
                &json!({ "project_path": p, "name": name }),
                proj_ref,
            )?
        }
        ("project", "duplicate") => {
            let p = proj_ref
                .map(|path| path.display().to_string())
                .or_else(|| parsed.positionals.first().cloned())
                .ok_or_else(|| EditorError::invalid_input("缺少 --project <HMPROJ>"))?;
            let mut params = json!({ "project_path": p });
            if let Some(name) = parsed.flags.get("name") {
                params["name"] = json!(name);
            }
            dispatch_smart("project.duplicate", &params, proj_ref)?
        }
        ("project", "delete") => {
            if !parsed.booleans.contains("confirm") {
                return Err(EditorError::invalid_input(
                    "删除本地工程必须追加 --confirm（仅删工程配置与缓存，不删原视频）",
                ));
            }
            let p = proj_ref
                .map(|path| path.display().to_string())
                .or_else(|| parsed.positionals.first().cloned())
                .ok_or_else(|| EditorError::invalid_input("缺少 --project <HMPROJ>"))?;
            let purge_cloud = parsed.booleans.contains("purge-cloud-cache");
            dispatch_smart(
                "project.delete",
                &json!({ "project_path": p, "delete_cloud_cache": purge_cloud }),
                proj_ref,
            )?
        }
        ("project", "inspect") => dispatch_smart("project.inspect", &json!({}), proj_ref)?,
        ("tool", "list") => dispatch_smart("tool.list", &json!({}), None)?,
        ("tool", "run") => {
            let tool_id = parsed
                .positionals
                .first()
                .cloned()
                .or_else(|| parsed.flags.get("name").cloned())
                .ok_or_else(|| EditorError::invalid_input("缺少小工具 ID，例如 `hm-edit tool run extract_audio --video ...`"))?;
            let mut tool_params = json!({});
            if let Some(v) = parsed.multi_videos.first() {
                tool_params["video_path"] = json!(v);
            }
            if let Some(out) = parsed.flags.get("output") {
                tool_params["output_path"] = json!(out);
            }
            if let Some(dir) = parsed.flags.get("out-dir") {
                tool_params["out_dir"] = json!(dir);
            }
            if let Some(m) = parsed.flags.get("mode") {
                tool_params["mode"] = json!(m);
            }
            if let Some(p) = parsed.flags.get("provider") {
                tool_params["provider"] = json!(p);
            }
            if let Some(v) = parsed.flags.get("voice") {
                tool_params["voice"] = json!(v);
            }
            if let Some(t) = parsed.flags.get("text") {
                tool_params["text"] = json!(t);
            }
            if let Some(lufs_s) = parsed.flags.get("target-lufs") {
                let lufs: f64 = lufs_s
                    .parse()
                    .map_err(|_| EditorError::invalid_input("--target-lufs 必须为数值"))?;
                tool_params["target_lufs"] = json!(lufs);
            }
            if let Some(mf_s) = parsed.flags.get("max-frames") {
                let mf: u64 = mf_s
                    .parse()
                    .map_err(|_| EditorError::invalid_input("--max-frames 必须为正整数"))?;
                tool_params["max_frames"] = json!(mf);
            }
            if let Some(st_s) = parsed.flags.get("start-ms") {
                let st: u64 = st_s
                    .parse()
                    .map_err(|_| EditorError::invalid_input("--start-ms 必须为非负整数"))?;
                tool_params["start_ms"] = json!(st);
            }
            if let Some(en_s) = parsed.flags.get("end-ms") {
                let en: u64 = en_s
                    .parse()
                    .map_err(|_| EditorError::invalid_input("--end-ms 必须为非负整数"))?;
                tool_params["end_ms"] = json!(en);
            }
            dispatch_smart(
                "tool.run",
                &json!({ "tool_id": tool_id, "params": tool_params }),
                None,
            )?
        }
        ("media", "analyze") => {
            let auto_draft = parsed.booleans.contains("auto-draft");
            dispatch_smart("media.analyze", &json!({ "auto_draft": auto_draft }), proj_ref)?
        }
        ("media", "extract-frames") => {
            let max_frames: u64 = parsed
                .flags
                .get("max-frames")
                .map(|s| s.parse())
                .transpose()
                .map_err(|_| EditorError::invalid_input("--max-frames 必须为正整数"))?
                .unwrap_or(16);
            let mut params = json!({ "max_frames": max_frames });
            if let Some(out) = parsed.flags.get("out-dir") {
                params["out_dir"] = json!(out);
            }
            dispatch_smart("media.extract_frames", &params, proj_ref)?
        }
        ("media", "extract-audio") => {
            let mut params = json!({});
            if let Some(out) = parsed.flags.get("output") {
                params["output_path"] = json!(out);
            }
            dispatch_smart("media.extract_audio", &params, proj_ref)?
        }
        ("subtitle", "auto") => {
            let mut params = json!({
                "enable_vad": !parsed.booleans.contains("no-vad"),
                "replace": parsed.booleans.contains("replace"),
            });
            if let Some(p) = parsed.flags.get("drafts") {
                params["drafts_path"] = json!(p);
            }
            if let Some(g) = parsed.flags.get("glossary") {
                let terms: Vec<String> = g
                    .split([',', '，'])
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
                params["glossary_terms"] = json!(terms);
            }
            dispatch_smart("subtitle.auto", &params, proj_ref)?
        }
        ("subtitle", "import") => {
            let mut params = json!({});
            if let Some(p) = parsed.flags.get("srt") {
                params["srt_path"] = json!(p);
            } else if let Some(c) = parsed.flags.get("srt-content") {
                params["srt_content"] = json!(c);
            } else {
                return Err(EditorError::invalid_input("请提供 --srt 或 --srt-content"));
            }
            if let Some(g) = parsed.flags.get("glossary") {
                let terms: Vec<String> = g
                    .split([',', '，'])
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
                params["glossary_terms"] = json!(terms);
            }
            dispatch_smart("subtitle.import", &params, proj_ref)?
        }
        ("draft", "propose") => {
            let raw_payload: Option<Value> = if let Some(inp) = parsed.flags.get("input") {
                let text = if inp == "-" {
                    let mut buf = String::new();
                    io::stdin()
                        .read_to_string(&mut buf)
                        .map_err(|e| EditorError::io_error(format!("读取 stdin 失败: {e}")))?;
                    buf
                } else {
                    fs::read_to_string(inp)
                        .map_err(|e| EditorError::io_error(format!("读取输入文件失败: {e}")))?
                };
                Some(
                    serde_json::from_str(&text)
                        .map_err(|e| EditorError::invalid_input(format!("输入 JSON 无效: {e}")))?,
                )
            } else {
                None
            };

            let ops: Value = if let Some(ops_str) = parsed.flags.get("ops-json") {
                serde_json::from_str(ops_str)
                    .map_err(|e| EditorError::invalid_input(format!("--ops-json 无效: {e}")))?
            } else if let Some(ops_file) = parsed.flags.get("ops-file") {
                let raw = fs::read_to_string(ops_file)
                    .map_err(|e| EditorError::io_error(format!("读取 --ops-file 失败: {e}")))?;
                serde_json::from_str(&raw)
                    .map_err(|e| EditorError::invalid_input(format!("ops 文件 JSON 无效: {e}")))?
            } else if let Some(ref p) = raw_payload {
                if p.is_array() {
                    p.clone()
                } else {
                    p["ops"].clone()
                }
            } else {
                return Err(EditorError::invalid_input(
                    "请通过 --ops-json、--ops-file 或 --input 提供编辑操作",
                ));
            };

            let expected_revision: u64 = parsed
                .flags
                .get("expected-revision")
                .map(|s| s.parse::<u64>())
                .transpose()
                .map_err(|_| EditorError::invalid_input("--expected-revision 必须为整数"))?
                .or_else(|| raw_payload.as_ref().and_then(|v| v["expected_revision"].as_u64()))
                .ok_or_else(|| EditorError::invalid_input("必须提供 --expected-revision <N>"))?;

            let author = parsed
                .flags
                .get("author")
                .cloned()
                .or_else(|| {
                    raw_payload
                        .as_ref()
                        .and_then(|v| v["author"].as_str().map(ToString::to_string))
                })
                .unwrap_or_else(|| "cli".to_string());
            let source = parsed
                .flags
                .get("source")
                .cloned()
                .unwrap_or_else(|| author.clone());
            let summary = parsed
                .flags
                .get("summary")
                .cloned()
                .or_else(|| {
                    raw_payload
                        .as_ref()
                        .and_then(|v| v["summary"].as_str().map(ToString::to_string))
                })
                .unwrap_or_else(|| "CLI 提交的剪辑包装草案".to_string());

            let params = json!({
                "expected_revision": expected_revision,
                "author": author,
                "source": source,
                "summary": summary,
                "ops": ops,
            });
            dispatch_smart("draft.propose", &params, proj_ref)?
        }
        ("draft", "apply") => {
            if !parsed.booleans.contains("confirm") {
                return Err(EditorError::invalid_input(
                    "应用草案需要显式确认，请追加 --confirm",
                ));
            }
            let draft_id = parsed
                .flags
                .get("draft-id")
                .cloned()
                .or_else(|| parsed.positionals.first().cloned())
                .ok_or_else(|| EditorError::invalid_input("缺少草案 ID"))?;
            let mut params = json!({ "draft_id": draft_id });
            if let Some(rev_str) = parsed.flags.get("expected-revision") {
                let rev: u64 = rev_str
                    .parse()
                    .map_err(|_| EditorError::invalid_input("--expected-revision 必须为整数"))?;
                params["expected_revision"] = json!(rev);
            }
            dispatch_smart("draft.apply", &params, proj_ref)?
        }
        ("draft", "discard") => {
            let draft_id = parsed
                .flags
                .get("draft-id")
                .cloned()
                .or_else(|| parsed.positionals.first().cloned())
                .ok_or_else(|| EditorError::invalid_input("缺少草案 ID"))?;
            dispatch_smart("draft.discard", &json!({ "draft_id": draft_id }), proj_ref)?
        }
        ("draft", "undo") => dispatch_smart("draft.undo", &json!({}), proj_ref)?,
        ("dub", "status") => dispatch_smart("dub.status", &json!({}), proj_ref)?,
        ("audio", "add") => {
            let path = parsed
                .flags
                .get("file")
                .cloned()
                .or_else(|| parsed.positionals.first().cloned())
                .ok_or_else(|| EditorError::invalid_input("缺少 --file <AUDIO_FILE>"))?;
            let track_id = parsed
                .flags
                .get("track")
                .map(String::as_str)
                .unwrap_or("a3");
            let mut params = json!({
                "track_id": track_id,
                "path": path
            });
            if let Some(s) = parsed.flags.get("start-ms") {
                let start_ms: u64 = s
                    .parse()
                    .map_err(|_| EditorError::invalid_input("--start-ms 必须为非负整数"))?;
                params["start_ms"] = json!(start_ms);
            }
            if let Some(v) = parsed.flags.get("volume") {
                let vol: f64 = v
                    .parse()
                    .map_err(|_| EditorError::invalid_input("--volume 必须为数值"))?;
                params["volume"] = json!(vol);
            }
            if let Some(l) = parsed.flags.get("label") {
                params["label"] = json!(l);
            }
            dispatch_smart("audio.add", &params, proj_ref)?
        }
        ("audio", "remove") => {
            let clip_id = parsed
                .flags
                .get("clip-id")
                .cloned()
                .or_else(|| parsed.positionals.first().cloned())
                .ok_or_else(|| EditorError::invalid_input("缺少音频片段 clip_id"))?;
            dispatch_smart("audio.remove", &json!({ "clip_id": clip_id }), proj_ref)?
        }
        ("audio", "trim") => {
            let clip_id = parsed
                .flags
                .get("clip-id")
                .cloned()
                .or_else(|| parsed.positionals.first().cloned())
                .ok_or_else(|| EditorError::invalid_input("缺少 --clip-id <CLIP_ID>"))?;
            let new_duration_ms: u64 = parsed
                .flags
                .get("new-duration-ms")
                .ok_or_else(|| EditorError::invalid_input("缺少 --new-duration-ms <MS>"))?
                .parse()
                .map_err(|_| EditorError::invalid_input("--new-duration-ms 必须为非负整数"))?;
            let mut params = json!({
                "clip_id": clip_id,
                "new_duration_ms": new_duration_ms
            });
            if let Some(s) = parsed.flags.get("start-ms") {
                let st: u64 = s
                    .parse()
                    .map_err(|_| EditorError::invalid_input("--start-ms 必须为非负整数"))?;
                params["new_start_ms"] = json!(st);
            }
            if let Some(si) = parsed.flags.get("new-source-in-ms") {
                let src_in: u64 = si
                    .parse()
                    .map_err(|_| EditorError::invalid_input("--new-source-in-ms 必须为非负整数"))?;
                params["new_source_in_ms"] = json!(src_in);
            }
            dispatch_smart("audio.trim", &params, proj_ref)?
        }
        ("audio", "envelope") => {
            let clip_id = parsed
                .flags
                .get("clip-id")
                .cloned()
                .or_else(|| parsed.positionals.first().cloned())
                .ok_or_else(|| EditorError::invalid_input("缺少 --clip-id <CLIP_ID>"))?;
            let mut params = json!({ "clip_id": clip_id });
            if let Some(v) = parsed.flags.get("volume") {
                let vol: f64 = v
                    .parse()
                    .map_err(|_| EditorError::invalid_input("--volume 必须为数值"))?;
                params["volume"] = json!(vol);
            }
            if let Some(fi) = parsed.flags.get("fade-in-ms") {
                let val: u64 = fi
                    .parse()
                    .map_err(|_| EditorError::invalid_input("--fade-in-ms 必须为非负整数"))?;
                params["fade_in_ms"] = json!(val);
            }
            if let Some(fo) = parsed.flags.get("fade-out-ms") {
                let val: u64 = fo
                    .parse()
                    .map_err(|_| EditorError::invalid_input("--fade-out-ms 必须为非负整数"))?;
                params["fade_out_ms"] = json!(val);
            }
            if let Some(gp) = parsed.flags.get("gain-points") {
                let parsed_pts: Value = serde_json::from_str(gp)
                    .map_err(|e| EditorError::invalid_input(format!("--gain-points JSON 无效: {e}")))?;
                params["gain_points"] = parsed_pts;
            }
            dispatch_smart("audio.envelope", &params, proj_ref)?
        }
        ("audio", "automix") => {
            let mut params = json!({ "apply": parsed.booleans.contains("apply") });
            if let Some(cid) = parsed.flags.get("clip-id") {
                params["clip_id"] = json!(cid);
            }
            if let Some(p) = parsed.flags.get("profile") {
                params["profile"] = json!(p);
            }
            if let Some(db_s) = parsed.flags.get("duck-db") {
                let db: f64 = db_s
                    .parse()
                    .map_err(|_| EditorError::invalid_input("--duck-db 必须为数值"))?;
                params["duck_db"] = json!(db);
            }
            if let Some(imp_s) = parsed.flags.get("impact-ms") {
                let imp: u64 = imp_s
                    .parse()
                    .map_err(|_| EditorError::invalid_input("--impact-ms 必须为非负整数"))?;
                params["impact_ms"] = json!(imp);
            }
            dispatch_smart("audio.automix", &params, proj_ref)?
        }
        ("rhythm", "analyze") => {
            let mut params = json!({});
            if let Some(s) = parsed.flags.get("source") {
                params["source"] = json!(s);
            }
            if let Some(cid) = parsed.flags.get("clip-id") {
                params["clip_id"] = json!(cid);
            }
            if let Some(lo_s) = parsed.flags.get("bpm-min") {
                let lo: f64 = lo_s
                    .parse()
                    .map_err(|_| EditorError::invalid_input("--bpm-min 必须为数值"))?;
                params["bpm_min"] = json!(lo);
            }
            if let Some(hi_s) = parsed.flags.get("bpm-max") {
                let hi: f64 = hi_s
                    .parse()
                    .map_err(|_| EditorError::invalid_input("--bpm-max 必须为数值"))?;
                params["bpm_max"] = json!(hi);
            }
            dispatch_smart("rhythm.analyze", &params, proj_ref)?
        }
        ("rhythm", "plan") => {
            let mut params = json!({ "apply": parsed.booleans.contains("apply") });
            if let Some(m) = parsed.flags.get("mode") {
                params["mode"] = json!(m);
            }
            if let Some(p) = parsed.flags.get("pace") {
                params["pace"] = json!(p);
            }
            if let Some(mm_s) = parsed.flags.get("max-markers") {
                let mm: u64 = mm_s
                    .parse()
                    .map_err(|_| EditorError::invalid_input("--max-markers 必须为正整数"))?;
                params["max_markers"] = json!(mm);
            }
            dispatch_smart("rhythm.plan", &params, proj_ref)?
        }
        ("marker", "add") => {
            let at_ms: u64 = parsed
                .flags
                .get("at-ms")
                .ok_or_else(|| EditorError::invalid_input("缺少 --at-ms <MS>"))?
                .parse()
                .map_err(|_| EditorError::invalid_input("--at-ms 必须为非负整数"))?;
            let mut params = json!({ "at_ms": at_ms });
            if let Some(l) = parsed.flags.get("label") {
                params["label"] = json!(l);
            }
            if let Some(c) = parsed.flags.get("color") {
                params["color"] = json!(c);
            }
            if let Some(id) = parsed.flags.get("marker-id") {
                params["marker_id"] = json!(id);
            }
            dispatch_smart("marker.upsert", &params, proj_ref)?
        }
        ("marker", "remove") => {
            let marker_id = parsed
                .flags
                .get("marker-id")
                .cloned()
                .or_else(|| parsed.positionals.first().cloned())
                .ok_or_else(|| EditorError::invalid_input("缺少标记 ID"))?;
            dispatch_smart("marker.remove", &json!({ "marker_id": marker_id }), proj_ref)?
        }
        ("audio", "mix") => {
            let mut params = json!({});
            for (flag, key) in [
                ("original-volume", "original_volume"),
                ("dub-volume", "dub_volume"),
                ("bgm-volume", "bgm_volume"),
                ("duck-gain", "duck_gain"),
            ] {
                if let Some(raw) = parsed.flags.get(flag) {
                    let val: f64 = raw
                        .parse()
                        .map_err(|_| EditorError::invalid_input(format!("--{flag} 必须为数值")))?;
                    params[key] = json!(val);
                }
            }
            if parsed.booleans.contains("duck") {
                params["duck_original_on_dub"] = json!(true);
            } else if parsed.booleans.contains("no-duck") {
                params["duck_original_on_dub"] = json!(false);
            }
            if parsed.booleans.contains("mute-original") {
                params["mute_original_audio"] = json!(true);
            } else if parsed.booleans.contains("unmute-original") {
                params["mute_original_audio"] = json!(false);
            }
            if let Some(v) = parsed.flags.get("audio-finish-preset") {
                params["audio_finish_preset"] = if v == "off" { json!(null) } else { json!(v) };
            }
            if let Some(v) = parsed.flags.get("dialogue-space-filter") {
                params["dialogue_space_filter"] = if v == "off" { json!(null) } else { json!(v) };
            }
            if let Some(v) = parsed.flags.get("ambient-bed-lpf-hz") {
                let hz: u64 = v
                    .parse()
                    .map_err(|_| EditorError::invalid_input("--ambient-bed-lpf-hz 必须为整数"))?;
                params["ambient_bed_lpf_hz"] = json!(hz);
            }
            if let Some(d) = parsed.flags.get("density").or_else(|| parsed.flags.get("music-density")) {
                params["music_density"] = json!(d);
            }
            dispatch_smart("audio.mix", &params, proj_ref)?
        }
        ("project", "summary") => {
            dispatch_smart("project.summary", &json!({ "engine": "hm_edit" }), proj_ref)?
        }
        ("review", "list") => {
            let mut params = json!({});
            if let Some(st) = parsed.flags.get("status") {
                params["status"] = json!(st);
            }
            dispatch_smart("review.list", &params, proj_ref)?
        }
        ("review", "add") => {
            let start_ms: u64 = parsed
                .flags
                .get("start-ms")
                .ok_or_else(|| EditorError::invalid_input("缺少 --start-ms"))?
                .parse()
                .map_err(|_| EditorError::invalid_input("--start-ms 必须为非负整数"))?;
            let end_ms: u64 = match parsed.flags.get("end-ms") {
                Some(v) => v
                    .parse()
                    .map_err(|_| EditorError::invalid_input("--end-ms 必须为非负整数"))?,
                None => start_ms,
            };
            let comment = parsed
                .flags
                .get("comment")
                .ok_or_else(|| EditorError::invalid_input("缺少 --comment"))?;
            let mut params = json!({
                "start_ms": start_ms,
                "end_ms": end_ms,
                "comment": comment,
                "author": parsed.flags.get("author").cloned().unwrap_or_else(|| "codex".to_string()),
            });
            for (flag, key) in [
                ("target-type", "target_type"),
                ("target-id", "target_id"),
                ("category", "category"),
            ] {
                if let Some(v) = parsed.flags.get(flag) {
                    params[key] = json!(v);
                }
            }
            dispatch_smart("review.add", &params, proj_ref)?
        }
        ("review", "resolve") => {
            let note_id = parsed
                .flags
                .get("note-id")
                .or_else(|| parsed.positionals.first())
                .ok_or_else(|| EditorError::invalid_input("缺少 --note-id"))?;
            let mut params = json!({ "note_id": note_id });
            if let Some(st) = parsed.flags.get("status") {
                params["status"] = json!(st);
            }
            dispatch_smart("review.resolve", &params, proj_ref)?
        }
        ("render", "mp4") => {
            let mut params = json!({});
            if let Some(out) = parsed.flags.get("output") {
                params["output_path"] = json!(out);
            }
            if let Some(lufs_s) = parsed.flags.get("target-lufs") {
                let lufs: f64 = lufs_s
                    .parse()
                    .map_err(|_| EditorError::invalid_input("--target-lufs 必须为数值"))?;
                params["target_lufs"] = json!(lufs);
            }
            dispatch_smart("render.mp4", &params, proj_ref)?
        }
        ("render", "post-finish") => {
            let mut params = json!({});
            if let Some(out) = parsed.flags.get("output") {
                params["output_path"] = json!(out);
            }
            if let Some(lufs_s) = parsed.flags.get("target-lufs") {
                let lufs: f64 = lufs_s
                    .parse()
                    .map_err(|_| EditorError::invalid_input("--target-lufs 必须为数值"))?;
                params["target_lufs"] = json!(lufs);
            }
            dispatch_smart("render.post_finish", &params, proj_ref)?
        }
        ("export", "jianying") => {
            let write_local = !parsed.booleans.contains("no-write-local");
            let mut params = json!({ "write_local": write_local });
            if let Some(dir) = parsed.flags.get("out-dir") {
                params["out_dir"] = json!(dir);
            }
            dispatch_smart("export.jianying", &params, proj_ref)?
        }
        ("export", "stems") => {
            let mut params = json!({
                "format": parsed.flags.get("format").cloned().unwrap_or_else(|| "wav".to_string()),
                "apply_ducking": !parsed.booleans.contains("no-duck"),
                "include_subtitles": !parsed.booleans.contains("no-subtitles"),
            });
            if let Some(out) = parsed.flags.get("output") {
                params["output_path"] = json!(out);
            }
            if let Some(lufs_raw) = parsed.flags.get("target-lufs") {
                let lufs = lufs_raw
                    .parse::<f64>()
                    .map_err(|_| EditorError::invalid_input("target-lufs 必须为数字"))?;
                params["target_lufs"] = json!(lufs);
            }
            dispatch_smart("export.stems", &params, proj_ref)?
        }
        ("export", "clips-zip") => {
            let mut params = json!({
                "include_audio": !parsed.booleans.contains("no-audio"),
            });
            if let Some(out) = parsed.flags.get("output") {
                params["output_path"] = json!(out);
            }
            dispatch_smart("export.clips_zip", &params, proj_ref)?
        }
        ("score", "status") => dispatch_smart("score.status", &json!({}), proj_ref)?,
        ("score", "profiles") => dispatch_smart("score.profiles", &json!({}), proj_ref)?,
        ("score", "jobs") => dispatch_smart("score.jobs", &json!({}), proj_ref)?,
        ("music", "plan") => {
            let mut params = json!({});
            if let Some(d) = parsed.flags.get("density").or_else(|| parsed.flags.get("music-density")) {
                params["music_density"] = json!(d);
            }
            if let Some(dir) = parsed.flags.get("music-dir") {
                params["music_dir"] = json!(dir);
            }
            dispatch_smart("music.plan", &params, proj_ref)?
        }
        ("music", "arrange") => {
            if !parsed.booleans.contains("confirm") {
                return Err(EditorError::invalid_input("重新排布 A3 配乐需传入 --confirm"));
            }
            let rev = parsed.flags.get("expected-revision").and_then(|v|v.parse::<u64>().ok())
                .ok_or_else(||EditorError::invalid_input("需指定 --expected-revision"))?;
            let mut params = json!({"expected_revision": rev});
            if let Some(d) = parsed.flags.get("density").or_else(|| parsed.flags.get("music-density")) {
                params["music_density"] = json!(d);
            }
            if let Some(dir) = parsed.flags.get("music-dir") {
                params["music_dir"] = json!(dir);
            }
            dispatch_smart("music.arrange", &params, proj_ref)?
        }
        ("music", "audit") => {
            let mut params = json!({});
            if let Some(v) = parsed.multi_videos.first().or_else(|| parsed.flags.get("video")) {
                params["video_path"] = json!(v);
            }
            if let Some(d) = parsed.flags.get("density").or_else(|| parsed.flags.get("music-density")) {
                params["music_density"] = json!(d);
            }
            dispatch_smart("music.audit", &params, proj_ref)?
        }
        ("score", "cue-sheet") => {
            let mut params = json!({});
            if let Some(profile) = parsed.flags.get("profile") {
                params["profile"] = json!(profile);
            }
            if let Some(tension) = parsed.flags.get("tension") {
                params["tension"] = json!(tension);
            }
            if let Some(mood) = parsed.flags.get("mood") {
                params["mood"] = json!(mood);
            }
            if let Some(style) = parsed.flags.get("style") {
                params["style"] = json!(style);
            }
            if let Some(start_raw) = parsed.flags.get("start-ms") {
                let ms = start_raw
                    .parse::<u64>()
                    .map_err(|_| EditorError::invalid_input("start-ms 必须为非负整数"))?;
                params["start_ms"] = json!(ms);
            }
            if let Some(end_raw) = parsed.flags.get("end-ms") {
                let ms = end_raw
                    .parse::<u64>()
                    .map_err(|_| EditorError::invalid_input("end-ms 必须为非负整数"))?;
                params["end_ms"] = json!(ms);
            }
            if let Some(dur_raw) = parsed.flags.get("duration-s") {
                let dur = dur_raw
                    .parse::<u64>()
                    .map_err(|_| EditorError::invalid_input("duration-s 必须为正整数"))?;
                params["duration_s"] = json!(dur);
            }
            dispatch_smart("score.cue_sheet", &params, proj_ref)?
        }
        ("score", "submit") => {
            let prompt = parsed
                .flags
                .get("prompt")
                .cloned()
                .ok_or_else(|| EditorError::invalid_input("缺少必填参数 --prompt <TEXT>"))?;
            let mut params = json!({
                "prompt": prompt,
                "dry_run": parsed.booleans.contains("dry-run"),
                "auto_import": parsed.booleans.contains("auto-import"),
            });
            if let Some(start_raw) = parsed.flags.get("start-ms") {
                let ms = start_raw
                    .parse::<u64>()
                    .map_err(|_| EditorError::invalid_input("start-ms 必须为非负整数"))?;
                params["start_ms"] = json!(ms);
            }
            if let Some(dur_raw) = parsed.flags.get("duration-s") {
                let dur = dur_raw
                    .parse::<u64>()
                    .map_err(|_| EditorError::invalid_input("duration-s 必须为正整数"))?;
                params["duration_s"] = json!(dur);
            }
            if let Some(job_id) = parsed.flags.get("job-id") {
                params["job_id"] = json!(job_id);
            }
            if let Some(provider) = parsed.flags.get("provider") {
                params["provider"] = json!(provider);
            }
            if let Some(mc_raw) = parsed.flags.get("max-credits") {
                let mc = mc_raw
                    .parse::<f64>()
                    .map_err(|_| EditorError::invalid_input("max-credits 必须为正数"))?;
                if !mc.is_finite() || mc <= 0.0 {
                    return Err(EditorError::invalid_input("max-credits 必须为正数"));
                }
                params["max_credits"] = json!(mc);
            }
            dispatch_smart("score.submit", &params, proj_ref)?
        }
        ("score", "import") => {
            let job_id = parsed
                .flags
                .get("job-id")
                .or_else(|| parsed.positionals.first())
                .cloned()
                .ok_or_else(|| EditorError::invalid_input("缺少 --job-id <ID>"))?;
            let mut params = json!({
                "job_id": job_id,
                "track_id": parsed.flags.get("track").cloned().unwrap_or_else(|| "a3".to_string()),
                "replace_overlap": parsed.booleans.contains("replace-overlap"),
            });
            if let Some(start_raw) = parsed.flags.get("start-ms") {
                let ms = start_raw
                    .parse::<u64>()
                    .map_err(|_| EditorError::invalid_input("start-ms 必须为非负整数"))?;
                params["start_ms"] = json!(ms);
            }
            dispatch_smart("score.import", &params, proj_ref)?
        }
        ("clip", "tag-scenes") => {
            let raw = match parsed.flags.get("input").map(String::as_str) {
                Some("-") => {
                    use std::io::Read;
                    let mut buf = String::new();
                    std::io::stdin()
                        .read_to_string(&mut buf)
                        .map_err(|e| EditorError::io_error(format!("读取 stdin 失败: {e}")))?;
                    buf
                }
                Some(path) => std::fs::read_to_string(path)
                    .map_err(|e| EditorError::io_error(format!("读取场次标注文件失败: {e}")))?,
                None => return Err(EditorError::invalid_input("缺少 --input <JSON|- >")),
            };
            let params: Value = serde_json::from_str(&raw)
                .map_err(|e| EditorError::invalid_input(format!("场次标注 JSON 无效: {e}")))?;
            dispatch_smart("clip.tag_scenes", &params, proj_ref)?
        }
        ("script", "apply") => {
            let raw = match parsed.flags.get("input").map(String::as_str) {
                Some("-") => {
                    use std::io::Read;
                    let mut buf = String::new();
                    std::io::stdin()
                        .read_to_string(&mut buf)
                        .map_err(|e| EditorError::io_error(format!("读取 stdin 失败: {e}")))?;
                    buf
                }
                Some(path) => std::fs::read_to_string(path)
                    .map_err(|e| EditorError::io_error(format!("读取剧本文件失败: {e}")))?,
                None => return Err(EditorError::invalid_input("缺少 --input <JSON|- >")),
            };
            let context: Value = serde_json::from_str(&raw)
                .map_err(|e| EditorError::invalid_input(format!("剧本 JSON 无效: {e}")))?;
            let rev = parsed
                .flags
                .get("expected-revision")
                .ok_or_else(|| EditorError::invalid_input("缺少 --expected-revision <N>"))?
                .parse::<u64>()
                .map_err(|_| EditorError::invalid_input("expected-revision 必须为正整数"))?;
            let mut params = json!({ "expected_revision": rev, "context": context });
            if let Some(pack) = parsed.flags.get("pack-code") {
                params["pack_code"] = json!(pack);
            }
            dispatch_smart("script.apply", &params, proj_ref)?
        }
        ("score", "auto-plan") => {
            let mut params = json!({});
            if let Some(n) = parsed.flags.get("max-cues") {
                params["max_cues"] = json!(n.parse::<u64>().map_err(|_| EditorError::invalid_input("max-cues 必须为正整数"))?);
            }
            if let Some(dur) = parsed.flags.get("duration-s") {
                params["target_duration_s"] = json!(dur.parse::<u64>().map_err(|_| EditorError::invalid_input("duration-s 必须为正整数"))?);
            }
            if let Some(bid) = parsed.flags.get("batch-id") {
                params["batch_id"] = json!(bid);
            }
            if let Some(prov) = parsed.flags.get("provider") {
                params["provider"] = json!(prov);
            }
            if let Some(rm) = parsed.flags.get("reuse-mode") {
                params["reuse_mode"] = json!(rm);
            }
            if let Some(d) = parsed.flags.get("density").or_else(|| parsed.flags.get("music-density")) {
                params["music_density"] = json!(d);
            }
            if let Some(sk) = parsed.flags.get("series-key") {
                params["series_key"] = json!(sk);
            }
            if let Some(mu) = parsed.flags.get("max-unique") {
                params["max_unique_generations"] = json!(mu.parse::<u64>().map_err(|_| EditorError::invalid_input("max-unique 必须为正整数"))?);
            }
            dispatch_smart("score.auto_plan", &params, proj_ref)?
        }
        ("score", "bank") => {
            let mut params = json!({});
            if let Some(sk) = parsed.flags.get("series-key") {
                params["series_key"] = json!(sk);
            }
            dispatch_smart("score.bank", &params, proj_ref)?
        }
        ("score", "batch") => {
            let mut params = json!({
                "dry_run": parsed.booleans.contains("dry-run"),
                "replace_a3": !parsed.booleans.contains("keep-a3"),
            });
            if let Some(n) = parsed.flags.get("max-cues") {
                params["max_cues"] = json!(n.parse::<u64>().map_err(|_| EditorError::invalid_input("max-cues 必须为正整数"))?);
            }
            if let Some(dur) = parsed.flags.get("duration-s") {
                params["target_duration_s"] = json!(dur.parse::<u64>().map_err(|_| EditorError::invalid_input("duration-s 必须为正整数"))?);
            }
            if let Some(bid) = parsed.flags.get("batch-id") {
                params["batch_id"] = json!(bid);
            }
            if let Some(rm) = parsed.flags.get("reuse-mode") {
                params["reuse_mode"] = json!(rm);
            }
            if let Some(d) = parsed.flags.get("density").or_else(|| parsed.flags.get("music-density")) {
                params["music_density"] = json!(d);
            }
            if let Some(sk) = parsed.flags.get("series-key") {
                params["series_key"] = json!(sk);
            }
            if let Some(mu) = parsed.flags.get("max-unique") {
                params["max_unique_generations"] = json!(mu.parse::<u64>().map_err(|_| EditorError::invalid_input("max-unique 必须为正整数"))?);
            }
            if let Some(mc) = parsed.flags.get("max-credits") {
                let v = mc.parse::<f64>().map_err(|_| EditorError::invalid_input("max-credits 必须为正数"))?;
                if !v.is_finite() || v <= 0.0 {
                    return Err(EditorError::invalid_input("max-credits 必须为正数"));
                }
                params["max_credits"] = json!(v);
            }
            if let Some(prov) = parsed.flags.get("provider") {
                params["provider"] = json!(prov);
            }
            if let Some(input_src) = parsed.flags.get("input") {
                let raw = if input_src == "-" {
                    use std::io::Read;
                    let mut buf = String::new();
                    std::io::stdin()
                        .read_to_string(&mut buf)
                        .map_err(|e| EditorError::io_error(format!("读取 stdin 失败: {e}")))?;
                    buf
                } else {
                    std::fs::read_to_string(input_src)
                        .map_err(|e| EditorError::io_error(format!("读取配乐方案失败: {e}")))?
                };
                let doc: Value = serde_json::from_str(&raw)
                    .map_err(|e| EditorError::invalid_input(format!("配乐方案 JSON 无效: {e}")))?;
                if let Some(cues) = doc.get("cues") {
                    params["cues"] = cues.clone();
                } else if doc.is_array() {
                    params["cues"] = doc;
                }
            }
            dispatch_smart("score.batch", &params, proj_ref)?
        }
        ("score", "separate") => {
            let mut params = json!({
                "dry_run": parsed.booleans.contains("dry-run"),
                "mute_original": parsed.booleans.contains("mute-original"),
            });
            if let Some(start_raw) = parsed.flags.get("start-ms") {
                let ms = start_raw
                    .parse::<u64>()
                    .map_err(|_| EditorError::invalid_input("start-ms 必须为非负整数"))?;
                params["start_ms"] = json!(ms);
            }
            if let Some(end_raw) = parsed.flags.get("end-ms") {
                let ms = end_raw
                    .parse::<u64>()
                    .map_err(|_| EditorError::invalid_input("end-ms 必须为非负整数"))?;
                params["end_ms"] = json!(ms);
            }
            if let Some(chunk_raw) = parsed.flags.get("chunk-s") {
                let cs = chunk_raw
                    .parse::<u64>()
                    .map_err(|_| EditorError::invalid_input("chunk-s 必须为正整数"))?;
                params["chunk_s"] = json!(cs);
            }
            if let Some(stems_raw) = parsed.flags.get("stems") {
                let list: Vec<String> = stems_raw
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
                params["stems"] = json!(list);
            }
            dispatch_smart("score.separate", &params, proj_ref)?
        }
        ("score", "separate-local") => {
            let mut params = json!({
                "mute_original": parsed.booleans.contains("mute-original"),
                "apply_to_score_plan": !parsed.booleans.contains("no-backfill-bed"),
            });
            if let Some(start_raw) = parsed.flags.get("start-ms") {
                let ms = start_raw
                    .parse::<u64>()
                    .map_err(|_| EditorError::invalid_input("start-ms 必须为非负整数"))?;
                params["start_ms"] = json!(ms);
            }
            if let Some(end_raw) = parsed.flags.get("end-ms") {
                let ms = end_raw
                    .parse::<u64>()
                    .map_err(|_| EditorError::invalid_input("end-ms 必须为非负整数"))?;
                params["end_ms"] = json!(ms);
            }
            dispatch_smart("score.separate_local", &params, proj_ref)?
        }
        _ => {
            return Err(EditorError::invalid_input(format!(
                "未知子命令: {group} {sub}（运行 hm-edit --help 查看）"
            )));
        }
    };

    Ok(Some(val))
}

fn main() -> ExitCode {
    match run() {
        Ok(Some(val)) => {
            match serde_json::to_string_pretty(&val) {
                Ok(text) => println!("{text}"),
                Err(err) => {
                    eprintln!(
                        "{}",
                        EditorError::io_error(format!("输出序列化失败: {err}")).to_json_value()
                    );
                    return ExitCode::from(1);
                }
            }
            ExitCode::SUCCESS
        }
        Ok(None) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("{}", err.to_json_value());
            ExitCode::from(1)
        }
    }
}
