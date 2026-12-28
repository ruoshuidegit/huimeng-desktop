import type { DesktopLocale } from "./i18n";

export type MiniToolId =
  | "agent_connector"
  | "auto_clean_wizard"
  | "extract_audio"
  | "normalize_lufs"
  | "contact_sheet"
  | "trim_clip"
  | "quick_tts";

export type ToolCategory = "workflow" | "audio" | "video" | "inspect";

export interface RecentFileItem {
  name: string;
  path: string;
  size_bytes: number;
  modified_secs: number;
}

export interface ProjectSummary {
  project_id: string;
  name: string;
  project_path: string;
  project_dir: string;
  poster_path?: string | null;
  duration_ms: number;
  width: number;
  height: number;
  aspect_ratio: string;
  fps: number;
  revision: number;
  clip_count: number;
  subtitle_count: number;
  overlay_count: number;
  dub_count: number;
  bgm_count: number;
  has_render: boolean;
  last_render_path?: string | null;
  has_jianying_export: boolean;
  last_jianying_dir?: string | null;
  cloud_source_label?: string | null;
  updated_at: string;
  modified_secs: number;
  disk_bytes: number;
  cache_bytes?: number;
  cloud_cache_bytes?: number;
}

export interface ExportArtifactWarning {
  name: string;
  path: string;
  size_bytes: number;
}

export interface ProjectDeletePlan {
  project_path: string;
  project_dir: string;
  project_name: string;
  project_dir_bytes: number;
  project_cache_bytes: number;
  exclusive_cloud_cache_bytes: number;
  exclusive_cloud_cache_file_count: number;
  shared_cloud_cache_file_count: number;
  has_local_external_media: boolean;
  in_dir_exports: ExportArtifactWarning[];
  unreadable_sibling_projects: number;
}

export interface DeleteProjectResponse {
  projects: ProjectSummary[];
  freed_project_bytes: number;
  freed_cloud_cache_bytes: number;
  deleted_cloud_cache_files: number;
  total_freed_bytes: number;
}

export interface ClearProjectCacheResponse {
  projects: ProjectSummary[];
  freed_bytes: number;
  removed_entries: number;
}

export interface StorageOverview {
  data_root: string;
  total_bytes: number;
  projects_total_bytes: number;
  projects_cache_bytes: number;
  projects_count: number;
  cloud_cache_total_bytes: number;
  cloud_cache_orphan_bytes: number;
  cloud_cache_orphan_files: number;
  scoring_jobs_total_bytes: number;
  scoring_jobs_orphan_bytes: number;
  scoring_jobs_orphan_files: number;
  toolbox_total_bytes: number;
  toolbox_cleanable_bytes: number;
  samples_total_bytes: number;
  unreadable_projects: number;
}

export interface StorageCleanupRequest {
  clear_project_caches: boolean;
  clear_orphan_cloud_cache: boolean;
  clear_orphan_scoring_jobs: boolean;
  clear_toolbox_outputs: boolean;
}

export interface StorageCleanupResponse {
  projects: ProjectSummary[];
  freed_bytes: number;
  removed_entries: number;
  overview: StorageOverview;
}

export interface MiniToolDescriptor {
  tool_id: string;
  name: string;
  subtitle: string;
  category: string;
  badge: string;
  requires_video: boolean;
  cli_example: string;
}

export interface RegisteredMiniTool {
  id: MiniToolId;
  name: string;
  subtitle: string;
  category: ToolCategory;
  badge: string;
  icon: string;
  tone: "teal" | "purple" | "amber" | "blue" | "rose";
  mode: "modal_tool" | "action_agent" | "action_autoclean";
  requiresVideo?: boolean;
}

export interface VoiceOption {
  voice_id: string;
  name: string;
  language: string;
  provider: string;
}

export interface CloudModelOption {
  model: string;
  mode_name: string;
  is_default: boolean;
  description: string;
}

export interface CloudDubStatus {
  available: boolean;
  base_url: string;
  has_api_key: boolean;
  auth_source: "account" | "cli" | "none" | string;
  account_username?: string | null;
  models: CloudModelOption[];
  voices: VoiceOption[];
  message: string;
}

export interface DubStatusReport {
  default_provider: string;
  system_voices: VoiceOption[];
  huimeng_cloud: CloudDubStatus;
}

export const MINI_TOOL_REGISTRY: RegisteredMiniTool[] = [
  {
    id: "agent_connector",
    name: "Agent 连接器",
    subtitle: "接入 Codex / WorkBuddy / Claude Code，实时协同审阅",
    category: "workflow",
    badge: "MCP / SKILL",
    icon: "⚡",
    tone: "purple",
    mode: "action_agent",
  },
  {
    id: "auto_clean_wizard",
    name: "智能粗剪向导",
    subtitle: "选视频自动建工程，一键程序化去废片并保护人声对白",
    category: "workflow",
    badge: "零模型质检",
    icon: "✂️",
    tone: "teal",
    mode: "action_autoclean",
  },
  {
    id: "quick_tts",
    name: "文本一键配音",
    subtitle: "输入一句文案即刻生成本地/云端 MP3 配音并支持试听",
    category: "audio",
    badge: "TTS 配音",
    icon: "🎙️",
    tone: "amber",
    mode: "modal_tool",
    requiresVideo: false,
  },
  {
    id: "extract_audio",
    name: "音频提取",
    subtitle: "从视频快速抽离高音质 MP3、无损 WAV 或 16kHz ASR 轻音频",
    category: "audio",
    badge: "MP3 / WAV",
    icon: "🎵",
    tone: "blue",
    mode: "modal_tool",
    requiresVideo: true,
  },
  {
    id: "normalize_lufs",
    name: "响度规范化",
    subtitle: "视频流无损直拷 + EBU R128 响度一键对齐短剧标准",
    category: "audio",
    badge: "-16 LUFS",
    icon: "🎚️",
    tone: "teal",
    mode: "modal_tool",
    requiresVideo: true,
  },
  {
    id: "contact_sheet",
    name: "9 宫格抽帧",
    subtitle: "按镜头中点生成安全区标尺接触表，辅助避脸选位",
    category: "inspect",
    badge: "Agent 看图",
    icon: "🪪",
    tone: "rose",
    mode: "modal_tool",
    requiresVideo: true,
  },
  {
    id: "trim_clip",
    name: "精准片段裁剪",
    subtitle: "不用建工程，指定起止时间硬件加速直剪独立片段",
    category: "video",
    badge: "硬件直剪",
    icon: "🎞️",
    tone: "blue",
    mode: "modal_tool",
    requiresVideo: true,
  },
];

export const TOOL_CATEGORY_LABELS: Record<ToolCategory, string> = {
  workflow: "创作流与智能体协同",
  audio: "音频提取、配音与响度",
  video: "视频快剪处理",
  inspect: "画面分析与 Agent 辅助",
};

export function groupToolsByCategory(): Array<{
  category: ToolCategory;
  label: string;
  items: RegisteredMiniTool[];
}> {
  const order: ToolCategory[] = ["workflow", "audio", "video", "inspect"];
  return order
    .map((category) => ({
      category,
      label: TOOL_CATEGORY_LABELS[category],
      items: MINI_TOOL_REGISTRY.filter((t) => t.category === category),
    }))
    .filter((group) => group.items.length > 0);
}

export function formatClock(ms: number): string {
  const safe = Math.max(0, Math.round(ms));
  const totalSec = Math.floor(safe / 1000);
  const mins = Math.floor(totalSec / 60);
  const secs = totalSec % 60;
  const tenths = Math.floor((safe % 1000) / 100);
  return `${String(mins).padStart(2, "0")}:${String(secs).padStart(2, "0")}.${tenths}`;
}

export function formatDurationShort(ms: number): string {
  const safe = Math.max(0, Math.round(ms));
  const totalSec = Math.floor(safe / 1000);
  const mins = Math.floor(totalSec / 60);
  const secs = totalSec % 60;
  return `${String(mins).padStart(2, "0")}:${String(secs).padStart(2, "0")}`;
}

export function formatBytes(bytes: number): string {
  if (bytes < 1024 * 1024) return `${Math.max(1, Math.round(bytes / 1024))} KB`;
  if (bytes < 1024 * 1024 * 1024) return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
  return `${(bytes / (1024 * 1024 * 1024)).toFixed(2)} GB`;
}

export function formatModifiedTime(epochSecs: number, locale?: DesktopLocale): string {
  if (!epochSecs) return "刚刚";
  const d = new Date(epochSecs * 1000);
  const now = Date.now();
  const diffSec = Math.max(0, Math.floor((now - d.getTime()) / 1000));
  if (diffSec < 60) return locale === "en" ? "Just now" : "刚刚";
  if (diffSec < 3600) {
    const m = Math.floor(diffSec / 60);
    return locale === "en" ? `${m}m ago` : `${m} 分钟前`;
  }
  if (diffSec < 86400) {
    const h = Math.floor(diffSec / 3600);
    return locale === "en" ? `${h}h ago` : `${h} 小时前`;
  }
  const month = String(d.getMonth() + 1).padStart(2, "0");
  const day = String(d.getDate()).padStart(2, "0");
  const hh = String(d.getHours()).padStart(2, "0");
  const mm = String(d.getMinutes()).padStart(2, "0");
  return `${month}-${day} ${hh}:${mm}`;
}

export function baseName(filePath: string): string {
  const parts = filePath.split(/[/\\]/);
  return parts[parts.length - 1] || filePath;
}

const mediaHandleMap = new Map<string, string>();

export function registerMediaHandles(handles?: Record<string, string> | null): void {
  if (!handles) return;
  for (const [rawPath, handle] of Object.entries(handles)) {
    if (rawPath && handle) {
      mediaHandleMap.set(rawPath, handle);
    }
  }
}

export function registerMediaHandle(filePath: string, handle?: string | null): void {
  if (filePath && handle) {
    mediaHandleMap.set(filePath, handle);
  }
}

export function buildMediaUrl(baseUrl: string, token: string, filePath: string): string {
  const u = new URL(baseUrl);
  const fileName = baseName(filePath) || "media.bin";
  const prefix = u.pathname.replace(/\/$/, "");
  const handle = mediaHandleMap.get(filePath);
  if (handle) {
    u.pathname = `${prefix}/h/${encodeURIComponent(handle)}/${encodeURIComponent(fileName)}`;
    u.searchParams.set("token", token);
    return u.toString();
  }
  u.pathname = `${prefix}/${encodeURIComponent(fileName)}`;
  u.searchParams.set("path", filePath);
  u.searchParams.set("token", token);
  return u.toString();
}

export function publicErr(err: unknown, fallback: string): string {
  if (typeof err === "string" && err.trim()) return err;
  if (err instanceof Error && err.message) return err.message;
  return fallback;
}

export function clearLegacyThemeAttribute(): void {
  delete document.documentElement.dataset.hmTheme;
  try {
    window.localStorage.removeItem("hm-editor-theme-v1");
  } catch {
    // ignore storage restrictions
  }
}
