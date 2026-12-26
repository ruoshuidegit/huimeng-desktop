use std::io::{self, BufRead, Write};
use std::path::PathBuf;

use serde_json::{json, Value};

use super::model::EditorError;
use super::rpc::dispatch_smart;

const MCP_PROTOCOL_VERSION: &str = "2024-11-05";

pub fn mcp_tools_spec() -> Value {
    let mut tools = json!([
        {
            "name": "hm_doctor",
            "description": "检查本地 ffmpeg/ffprobe、硬件编码器（VideoToolbox/NVENC/QSV）、本机剪映草稿目录以及慧梦桌面端实时联机状态。",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        },
        {
            "name": "hm_project_init",
            "description": "基于一个或多个本地视频文件初始化工程文件（.hmproj.json），不上传原视频。若桌面端正在运行且未指定其他 project_path，会直接加载到实时工作台。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "video_path": { "type": "string", "description": "单个本地视频绝对路径（多片段请传 video_paths）" },
                    "video_paths": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "多个按顺序拼接的本地视频绝对路径列表"
                    },
                    "project_path": { "type": "string", "description": "可选：指定 .hmproj.json 保存路径" },
                    "name": { "type": "string", "description": "可选：工程显示名称" }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "hm_media_append",
            "description": "向当前工程主视频轨 V1 末尾按顺序追加一个或多个本地视频片段，不覆盖已有剪辑，并支持撤销。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project_path": { "type": "string" },
                    "video_path": { "type": "string", "description": "单个追加视频绝对路径" },
                    "video_paths": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "多个按顺序追加的视频绝对路径"
                    }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "hm_project_inspect",
            "description": "读取当前工程的完整状态、revision 版本号、轨道/片段锁定状态、已有质检问题与待审核草案。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project_path": { "type": "string", "description": "可选：指定 .hmproj.json 路径（联机时可省略）" }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "hm_media_analyze",
            "description": "纯程序执行零本地模型分析：切分镜头、检测黑屏/冻结帧/超短夹帧/首尾死寂、标记人声保护区间并测量原始 LUFS 响度。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project_path": { "type": "string" },
                    "auto_draft": { "type": "boolean", "description": "是否为安全非人声废段自动生成待审裁剪草案，默认 false" }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "hm_media_extract_frames",
            "description": "按真实镜头切点抽取带 9 宫格安全区标尺（UL/TC/UR/ML/C/MR/LL/BC/LR）的接触表 PNG，供 Agent 视觉查穿帮与选择避脸花字锚点。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project_path": { "type": "string" },
                    "max_frames": { "type": "integer", "minimum": 1, "maximum": 48, "description": "最大抽取镜头数，默认 16" },
                    "out_dir": { "type": "string", "description": "可选：输出目录" }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "hm_media_extract_audio",
            "description": "本地提取 16kHz 单声道 32k 轻量 MP3（约 240KB/分钟），用于外部轻量 ASR 转写，绝不上传原始大视频。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project_path": { "type": "string" },
                    "output_path": { "type": "string" }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "hm_subtitle_auto",
            "description": "自动从云端分集台词接口（或本地分镜草稿 JSON）提取台词并通过 WebRTC-VAD 对齐写入 C1 字幕轨。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project_path": { "type": "string" },
                    "drafts_path": { "type": "string", "description": "可选：本地 subtitle-cues 或 video-drafts JSON 文件路径" },
                    "glossary_terms": {
                        "type": "array",
                        "items": { "type": "string" }
                    },
                    "enable_vad": { "type": "boolean" },
                    "replace": { "type": "boolean" }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "hm_subtitle_import",
            "description": "导入 SRT 字幕文本或文件到工程，并与项目专词表做零模型近音错字初筛（如小棉奥->小棉袄）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project_path": { "type": "string" },
                    "srt_path": { "type": "string", "description": "SRT 文件路径（与 srt_content 二选一）" },
                    "srt_content": { "type": "string", "description": "SRT 文本正文（与 srt_path 二选一）" },
                    "glossary_terms": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "角色名、道具名、门派等专词列表"
                    }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "hm_draft_propose",
            "description": "以乐观锁 expected_revision 提交事务型编辑/包装草案（delete_range / add_overlay / replace_subtitle_text / trim_clip 等），自动校验轨道锁定与人声保护。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project_path": { "type": "string" },
                    "expected_revision": { "type": "integer", "minimum": 1 },
                    "author": { "type": "string", "description": "操作来源标识，如 codex / workbuddy" },
                    "source": { "type": "string" },
                    "summary": { "type": "string" },
                    "ops": {
                        "type": "array",
                        "items": { "type": "object" },
                        "description": "EditOp 操作列表"
                    }
                },
                "required": ["expected_revision", "ops"],
                "additionalProperties": false
            }
        },
        {
            "name": "hm_draft_apply",
            "description": "应用指定 draft_id 草案（或忽略），原子更新工程并递增 revision。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project_path": { "type": "string" },
                    "draft_id": { "type": "string" },
                    "expected_revision": { "type": "integer", "minimum": 1 }
                },
                "required": ["draft_id"],
                "additionalProperties": false
            }
        },
        {
            "name": "hm_render_mp4",
            "description": "使用本机硬件编码与 2x 纯 Rust 光栅化导出带花字、字幕及 -16 LUFS 响度归一的成片 MP4，并自动做解码核验。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project_path": { "type": "string" },
                    "output_path": { "type": "string" },
                    "target_lufs": { "type": "number", "description": "默认 -16.0" }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "hm_export_jianying",
            "description": "导出剪映专业版可编辑草稿（默认直写本机剪映草稿目录且绝不覆盖旧工程）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project_path": { "type": "string" },
                    "write_local": { "type": "boolean", "description": "默认 true，写入本机剪映草稿目录" },
                    "out_dir": { "type": "string", "description": "可选：自定义草稿父目录" }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "hm_dub_status",
            "description": "检测独立文本语音工具的可用性，包括慧梦云端音频（自动复用已登录账号或 CLI 授权）及本机离线 system_tts 音色列表。",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        },
    ])
    .as_array()
    .cloned()
    .unwrap_or_default();
    tools.extend(
        json!([
            {
                "name": "hm_audio_add",
            "description": "将本地配音（a2）或背景音乐 BGM（a3）音频文件导入当前工程独立音轨。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project_path": { "type": "string" },
                    "track_id": { "type": "string", "description": "a2（配音）或 a3（BGM）" },
                    "path": { "type": "string", "description": "本地音频绝对路径（mp3/wav/m4a/aac/ogg）" },
                    "start_ms": { "type": "integer", "minimum": 0 },
                    "duration_ms": { "type": "integer", "minimum": 40 },
                    "volume": { "type": "number" },
                    "label": { "type": "string" }
                },
                "required": ["track_id", "path"],
                "additionalProperties": false
            }
        },
        {
            "name": "hm_project_list",
            "description": "列出本机托管的所有本地剪辑工程及其封面、片段/字幕/配音数量、成片与剪映草稿导出状态。",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        },
        {
            "name": "hm_tool_list",
            "description": "列出所有无需建工程即可独立运行的本地音视频小工具（音频提取、响度规范化、9宫格抽帧、片段裁剪、快速配音）。",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        },
        {
            "name": "hm_tool_run",
            "description": "运行指定独立本地小工具（extract_audio / normalize_lufs / contact_sheet / trim_clip / quick_tts）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "tool_id": { "type": "string", "description": "工具 ID" },
                    "params": {
                        "type": "object",
                        "description": "工具参数，如 {video_path, mode, target_lufs, start_ms, end_ms, text, provider, voice}"
                    }
                },
                "required": ["tool_id"],
                "additionalProperties": false
            }
        },
        {
            "name": "hm_marker_upsert",
            "description": "在时间轴添加或更新节拍/剧情标记（支持与剪辑裁剪联动波纹平移及撤销）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project_path": { "type": "string" },
                    "marker_id": { "type": "string", "description": "可选：更新已有标记时传入" },
                    "at_ms": { "type": "integer", "minimum": 0 },
                    "label": { "type": "string" },
                    "color": { "type": "string" }
                },
                "required": ["at_ms"],
                "additionalProperties": false
            }
        },
        {
            "name": "hm_audio_envelope",
            "description": "为 A2 配音或 A3 BGM 片段设置音量、淡入/淡出时长及分段线性关键帧包络（gain_points）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project_path": { "type": "string" },
                    "clip_id": { "type": "string" },
                    "volume": { "type": "number", "minimum": 0.0, "maximum": 2.0 },
                    "fade_in_ms": { "type": "integer", "minimum": 0 },
                    "fade_out_ms": { "type": "integer", "minimum": 0 },
                    "gain_points": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "time_ms": { "type": "integer", "minimum": 0 },
                                "level": { "type": "number", "minimum": 0.0, "maximum": 2.0 }
                            },
                            "required": ["time_ms", "level"]
                        }
                    }
                },
                "required": ["clip_id"],
                "additionalProperties": false
            }
        },
        {
            "name": "hm_audio_automix",
            "description": "纯程序根据人声对白/A2配音与原声 250ms 能量，为 A3 BGM 生成 <=32 关键帧自适应包络（支持 calm/tense/acute 与落点吸气回落）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project_path": { "type": "string" },
                    "clip_id": { "type": "string" },
                    "profile": { "type": "string", "description": "calm / tense / acute" },
                    "duck_db": { "type": "number", "minimum": 2.0, "maximum": 18.0 },
                    "impact_ms": { "type": "integer", "minimum": 0 },
                    "apply": { "type": "boolean", "description": "默认 false 提交待审草案；true 直接生效" }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "hm_rhythm_analyze",
            "description": "使用双频谱通量起音检测与 0.01 BPM 循环均值梳状滤波，从 BGM/原声/切镜中提取精确节拍与小节强拍网格。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project_path": { "type": "string" },
                    "source": { "type": "string", "description": "auto / bgm / original / visual" },
                    "clip_id": { "type": "string" },
                    "bpm_min": { "type": "number" },
                    "bpm_max": { "type": "number" }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "hm_rhythm_plan",
            "description": "基于已检出节拍网格生成 M1 节拍标记或绕开人声保护区的 V1 自动卡点切分草案。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project_path": { "type": "string" },
                    "mode": { "type": "string", "description": "markers（节拍标记）或 beat_cuts（避对白切分）" },
                    "pace": { "type": "string", "description": "fast / natural / calm" },
                    "max_markers": { "type": "integer", "minimum": 4, "maximum": 80 },
                    "apply": { "type": "boolean" }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "hm_score_status",
            "description": "检测云端 Seed Audio 1.5 配乐密钥配置状态与本地幂等任务回执数量（绝不返回密钥原文）。",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        },
        {
            "name": "hm_score_cue_sheet",
            "description": "零费用离线根据工程字幕对白、时间轴标记与节拍速度生成 Seed Audio 1.5 分段提示词。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project_path": { "type": "string" },
                    "mood": { "type": "string" },
                    "style": { "type": "string" },
                    "profile": { "type": "string", "description": "12 套情绪配器模板 ID（reversal|vigilance|ambush|chase|lament|resolve|standoff|suspense|lively|epic|quiet|daily|auto）" },
                    "tension": { "type": "string", "description": "calm|uneasy|tense|acute" },
                    "start_ms": { "type": "integer", "minimum": 0 },
                    "end_ms": { "type": "integer", "minimum": 1000 },
                    "duration_s": { "type": "integer", "minimum": 5, "maximum": 120 }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "hm_score_submit",
            "description": "向方舟 Seed Audio 1.5 提交云端智能配乐任务，强制本地 SHA-256 幂等回执防重复计费（支持 dry_run 演练与自动导入 A3）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project_path": { "type": "string" },
                    "prompt": { "type": "string" },
                    "job_id": { "type": "string" },
                    "start_ms": { "type": "integer", "minimum": 0 },
                    "duration_s": { "type": "integer", "minimum": 5, "maximum": 120 },
                    "dry_run": { "type": "boolean" },
                    "auto_import": { "type": "boolean" }
                },
                "required": ["prompt"],
                "additionalProperties": false
            }
        },
        {
            "name": "hm_export_stems",
            "description": "零局部 AI 模型、纯程序将工程独立导出为 A1 原声/A2 配音/A3 BGM/混音总线/SRT 字幕与 SHA-256 清单打包 ZIP（支持 wav 与 mp3）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project_path": { "type": "string" },
                    "output_path": { "type": "string" },
                    "format": { "type": "string", "description": "wav（默认 48kHz 立体声）或 mp3（256k）" },
                    "apply_ducking": { "type": "boolean" },
                    "include_subtitles": { "type": "boolean" },
                    "target_lufs": { "type": "number" }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "hm_score_profiles",
            "description": "获取 12 套影视/短剧配器情绪模板（含目标 BPM、织体与防误判规则说明）。",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        },
        {
            "name": "hm_score_separate",
            "description": "零本地模型，调用 Seed Audio 1.5 云端对原声进行 <=60 秒自动分片与台词原话锚点分离（人声/纯器乐BGM/动作音效），支持 dry_run 免费预览分片计划。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project_path": { "type": "string" },
                    "start_ms": { "type": "integer", "minimum": 0 },
                    "end_ms": { "type": "integer", "minimum": 100 },
                    "chunk_s": { "type": "integer", "minimum": 30, "maximum": 60 },
                    "stems": { "type": "array", "items": { "type": "string" } },
                    "mute_original": { "type": "boolean", "default": false, "description": "默认仅保存分离文件；仅明确要求用全片分离音轨替换原声时启用" },
                    "dry_run": { "type": "boolean" }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "hm_export_clips_zip",
            "description": "将主视频轨 V1 每个切片独立导出为规范化 MP4 并打包为带 SHA-256 清单的 ZIP。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project_path": { "type": "string" },
                    "output_path": { "type": "string" },
                    "include_audio": { "type": "boolean" }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "hm_project_summary",
            "description": "返回不超过 2KB 的当前工程紧凑结构化速报（含阶段、时长、轨道/批注/质检计数与输出路径）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project_path": { "type": "string" }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "hm_review_list",
            "description": "读取工程中的审片批注列表，可按状态过滤（open/addressed/dismissed/all）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project_path": { "type": "string" },
                    "status": { "type": "string" }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "hm_review_add",
            "description": "在当前工程时间轴或指定片段上创建一条结构化审片批注。",
            "inputSchema": {
                "type": "object",
                "required": ["start_ms", "comment"],
                "properties": {
                    "project_path": { "type": "string" },
                    "start_ms": { "type": "integer" },
                    "end_ms": { "type": "integer" },
                    "target_type": { "type": "string" },
                    "target_id": { "type": "string" },
                    "category": { "type": "string" },
                    "comment": { "type": "string" },
                    "author": { "type": "string" }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "hm_music_plan",
            "description": "按全剧情绪曲线、声音三层分离与独立配乐密度（diegetic_only/restrained/standard/dense/adaptive）离线规划剧情配乐，自动纠偏过度 silence，输出曲库分析、缺失曲风与配乐审计。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project_path": { "type": "string" },
                    "music_density": { "type": "string", "enum": ["diegetic_only", "restrained", "standard", "dense", "adaptive"] },
                    "music_dir": { "type": "string" },
                    "paths": { "type": "array", "items": { "type": "string" } }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "hm_music_arrange",
            "description": "按情绪曲线与独立配乐密度将多种情绪曲目自动编排写入 A3 轨道并同步更新 score_plan（保留原文件、可撤销），同时返回自动配乐结果验收审计。",
            "inputSchema": {
                "type": "object",
                "required": ["expected_revision"],
                "properties": {
                    "project_path": { "type": "string" },
                    "expected_revision": { "type": "integer", "minimum": 0 },
                    "music_density": { "type": "string", "enum": ["diegetic_only", "restrained", "standard", "dense", "adaptive"] },
                    "music_dir": { "type": "string" },
                    "paths": { "type": "array", "items": { "type": "string" } }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "hm_music_audit",
            "description": "对时间线与最终导出 MP4 执行自动配乐结果验收（覆盖率、可听性、剧情内音乐与情绪BGM占比、曲目多样性、过度静音/闪避异常与 5 项分阶段状态）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project_path": { "type": "string" },
                    "video_path": { "type": "string", "description": "可选：已导出的成片 MP4 绝对路径，用于实测音频验收" },
                    "music_density": { "type": "string", "enum": ["diegetic_only", "restrained", "standard", "dense", "adaptive"] }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "hm_score_auto_plan",
            "description": "生成整集多段配乐方案（支持独立 music_density 密度与 reuse_mode 零扣费主题复用），自动纠偏过度 silence 并输出质量报告。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project_path": { "type": "string" },
                    "max_cues": { "type": "integer", "minimum": 1, "maximum": 16 },
                    "target_duration_s": { "type": "integer", "minimum": 2, "maximum": 30 },
                    "music_density": { "type": "string", "enum": ["diegetic_only", "restrained", "standard", "dense", "adaptive"] },
                    "reuse_mode": { "type": "string", "enum": ["reuse_first", "library_only", "fresh"] },
                    "persist": { "type": "boolean" }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "hm_review_resolve",
            "description": "更新指定审片批注状态为 addressed、dismissed 或重新打开 open。",
            "inputSchema": {
                "type": "object",
                "required": ["note_id"],
                "properties": {
                    "project_path": { "type": "string" },
                    "note_id": { "type": "string" },
                    "status": { "type": "string" },
                    "resolved_by_draft_id": { "type": "string" }
                },
                "additionalProperties": false
            }
        }
    ])
    .as_array()
    .cloned()
    .unwrap_or_default(),
    );
    Value::Array(tools)
}

fn tool_to_rpc_method(name: &str) -> Option<&'static str> {
    match name {
        "hm_doctor" => Some("doctor"),
        "hm_project_init" => Some("project.init"),
        "hm_project_inspect" => Some("project.inspect"),
        "hm_media_append" => Some("media.append"),
        "hm_media_analyze" => Some("media.analyze"),
        "hm_media_extract_frames" => Some("media.extract_frames"),
        "hm_media_extract_audio" => Some("media.extract_audio"),
        "hm_subtitle_import" => Some("subtitle.import"),
        "hm_subtitle_auto" => Some("subtitle.auto"),
        "hm_draft_propose" => Some("draft.propose"),
        "hm_draft_apply" => Some("draft.apply"),
        "hm_render_mp4" => Some("render.mp4"),
        "hm_export_jianying" => Some("export.jianying"),
        "hm_dub_status" => Some("dub.status"),
        "hm_audio_add" => Some("audio.add"),
        "hm_project_list" => Some("project.list"),
        "hm_tool_list" => Some("tool.list"),
        "hm_tool_run" => Some("tool.run"),
        "hm_marker_upsert" => Some("marker.upsert"),
        "hm_audio_envelope" => Some("audio.envelope"),
        "hm_audio_automix" => Some("audio.automix"),
        "hm_rhythm_analyze" => Some("rhythm.analyze"),
        "hm_rhythm_plan" => Some("rhythm.plan"),
        "hm_score_status" => Some("score.status"),
        "hm_score_cue_sheet" => Some("score.cue_sheet"),
        "hm_score_submit" => Some("score.submit"),
        "hm_score_profiles" => Some("score.profiles"),
        "hm_score_separate" => Some("score.separate"),
        "hm_export_stems" => Some("export.stems"),
        "hm_export_clips_zip" => Some("export.clips_zip"),
        "hm_project_summary" => Some("project.summary"),
        "hm_review_list" => Some("review.list"),
        "hm_review_add" => Some("review.add"),
        "hm_music_plan" => Some("music.plan"),
        "hm_music_arrange" => Some("music.arrange"),
        "hm_music_audit" => Some("music.audit"),
        "hm_score_auto_plan" => Some("score.auto_plan"),
        "hm_review_resolve" => Some("review.resolve"),
        _ => None,
    }
}

pub fn run_mcp_stdio() -> Result<(), EditorError> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    serve_mcp_streams(stdin.lock(), stdout.lock())
}

pub fn serve_mcp_streams<R: BufRead, W: Write>(mut reader: R, mut writer: W) -> Result<(), EditorError> {
    let mut line = String::new();
    loop {
        line.clear();
        let bytes = reader
            .read_line(&mut line)
            .map_err(|err| EditorError::io_error(format!("读取 MCP 输入失败: {err}")))?;
        if bytes == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(err) => {
                let err_resp = json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": { "code": -32700, "message": format!("Parse error: {err}") }
                });
                writeln!(writer, "{err_resp}")
                    .map_err(|e| EditorError::io_error(format!("写入 MCP 响应失败: {e}")))?;
                writer.flush().ok();
                continue;
            }
        };

        let id = msg.get("id").cloned();
        let method = msg["method"].as_str().unwrap_or("");
        let params = &msg["params"];

        // Notifications have no id and expect no response.
        if id.is_none() || id == Some(Value::Null) {
            continue;
        }
        let req_id = id.unwrap();

        let response = match method {
            "initialize" => json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "protocolVersion": MCP_PROTOCOL_VERSION,
                    "capabilities": {
                        "tools": { "listChanged": false }
                    },
                    "serverInfo": {
                        "name": "hm-edit",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                }
            }),
            "ping" => json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {}
            }),
            "tools/list" => json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": { "tools": mcp_tools_spec() }
            }),
            "tools/call" => {
                let tool_name = params["name"].as_str().unwrap_or("");
                let args = &params["arguments"];
                match tool_to_rpc_method(tool_name) {
                    None => json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "error": { "code": -32601, "message": format!("Unknown tool: {tool_name}") }
                    }),
                    Some(rpc_method) => {
                        let explicit_proj = args["project_path"]
                            .as_str()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(PathBuf::from);
                        match dispatch_smart(rpc_method, args, explicit_proj.as_deref()) {
                            Ok(val) => {
                                let text = serde_json::to_string_pretty(&val)
                                    .unwrap_or_else(|_| val.to_string());
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": req_id,
                                    "result": {
                                        "content": [{ "type": "text", "text": text }],
                                        "structuredContent": val
                                    }
                                })
                            }
                            Err(err) => {
                                let err_val = err.to_json_value();
                                let text = serde_json::to_string_pretty(&err_val)
                                    .unwrap_or_else(|_| err_val.to_string());
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": req_id,
                                    "result": {
                                        "isError": true,
                                        "content": [{ "type": "text", "text": text }],
                                        "structuredContent": err_val
                                    }
                                })
                            }
                        }
                    }
                }
            }
            _ => json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "error": { "code": -32601, "message": format!("Method not found: {method}") }
            }),
        };

        writeln!(writer, "{response}")
            .map_err(|e| EditorError::io_error(format!("写入 MCP 响应失败: {e}")))?;
        writer
            .flush()
            .map_err(|e| EditorError::io_error(format!("刷新 MCP 输出失败: {e}")))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn mcp_stdio_handles_initialize_list_and_doctor_call() {
        let input = concat!(
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n",
            "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\",\"params\":{}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\",\"params\":{}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/call\",\"params\":{\"name\":\"hm_doctor\",\"arguments\":{}}}\n"
        );
        let mut out = Vec::new();
        serve_mcp_streams(Cursor::new(input.as_bytes()), &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        let lines: Vec<Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0]["id"], 1);
        assert_eq!(lines[0]["result"]["serverInfo"]["name"], "hm-edit");
        assert_eq!(lines[1]["id"], 2);
        let tools = lines[1]["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 38);
        assert!(!tools.iter().any(|t| t["name"] == "hm_dub_generate"));
        assert!(tools.iter().any(|t| t["name"] == "hm_score_submit"));
        assert!(tools.iter().any(|t| t["name"] == "hm_subtitle_import"));
        assert!(tools.iter().any(|t| t["name"] == "hm_subtitle_auto"));
        assert!(tools.iter().any(|t| t["name"] == "hm_project_summary"));
        assert!(tools.iter().any(|t| t["name"] == "hm_review_list"));
        assert!(tools.iter().any(|t| t["name"] == "hm_review_add"));
        assert!(tools.iter().any(|t| t["name"] == "hm_review_resolve"));
        assert!(tools.iter().any(|t| t["name"] == "hm_music_plan"));
        assert!(tools.iter().any(|t| t["name"] == "hm_music_arrange"));
        assert!(tools.iter().any(|t| t["name"] == "hm_music_audit"));
        assert!(tools.iter().any(|t| t["name"] == "hm_score_auto_plan"));
        assert_eq!(lines[2]["id"], 3);
        assert!(lines[2]["result"]["structuredContent"].is_object());
    }
}
