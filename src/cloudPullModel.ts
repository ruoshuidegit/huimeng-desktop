export interface CloudUser {
  id: number;
  username: string;
  email: string;
  full_name?: string | null;
  avatar_url?: string | null;
}

export interface CloudAuthStatus {
  logged_in: boolean;
  base_url: string;
  user?: CloudUser | null;
}

export interface EntitlementSnapshot {
  active: boolean;
  reason: string;
  member_level: number;
  features: string[];
  expires_at_unix?: number | null;
  clock_rollback_detected: boolean;
  device_id_hash: string;
}

export interface DesktopDeviceItem {
  id: number;
  platform: string;
  app_version: string;
  device_name: string;
  status: string;
  last_seen_at?: string | null;
  created_at?: string | null;
}

export interface DesktopDeviceListResponse {
  items: DesktopDeviceItem[];
  max_devices: number;
}

export function formatLeaseRemaining(expiresAtUnix?: number | null, nowUnix?: number): string {
  if (!expiresAtUnix || expiresAtUnix <= 0) return "未获取离线租约";
  const now = nowUnix ?? Math.floor(Date.now() / 1000);
  const diff = expiresAtUnix - now;
  if (diff <= 0) return "已过期，请联网续签";
  const hours = Math.floor(diff / 3600);
  const mins = Math.floor((diff % 3600) / 60);
  if (hours >= 24) {
    const days = Math.floor(hours / 24);
    const remH = hours % 24;
    return `剩余 ${days} 天 ${remH} 小时`;
  }
  if (hours > 0) return `剩余 ${hours} 小时 ${mins} 分钟`;
  return `剩余 ${Math.max(1, mins)} 分钟`;
}

export const PRO_STYLE_PACK_CODES = [
  "gufeng_ink",
  "modern_urban",
  "suspense_noir",
  "anime_cyber",
  "period_warm",
  "cinematic_vertical_plaque",
] as const;

const ENTITLEMENT_FEATURE_LABELS: Record<string, string> = {
  export_clean_mp4: "无水印高清导出",
  export_jianying: "剪映草稿导出",
  style_pack_pro: "高级样式包",
  ai_cloud_polish: "云端 AI 精剪与定调",
  local_agent_bridge: "本机 Agent / CLI 联动",
  cli_mcp_access: "CLI / MCP 自动化",
};

export function formatEntitlementFeatureLabel(feature: string): string {
  return ENTITLEMENT_FEATURE_LABELS[feature] ?? feature;
}

const SECURITY_HINTS: Array<{ match: (msg: string) => boolean; hint: string }> = [
  {
    match: (msg) => msg.includes("版本过低") || msg.includes("CLIENT_UPGRADE_REQUIRED"),
    hint: "（请点击菜单「检查更新」升级至最新版本）",
  },
  {
    match: (msg) => msg.includes("设备数") || msg.includes("上限") || msg.includes("DEVICE_LIMIT_EXCEEDED"),
    hint: "（请在已登录设备上打开「授权与设备」移除旧设备后重试）",
  },
  {
    match: (msg) =>
      msg.includes("时间超出允许窗口") || msg.includes("时间异常回拨") || msg.includes("CLOCK_SKEW"),
    hint: "（请开启系统自动校准日期与时间后重试）",
  },
  {
    match: (msg) =>
      msg.includes("未开通") || msg.includes("需要开通会员") || msg.includes("ENTITLEMENT_REQUIRED"),
    hint: "（可前往官网升级会员，或在「授权与设备」续签租约）",
  },
];

export function formatSecurityErrorHint(rawMessage: string): string {
  const msg = rawMessage.trim();
  if (!msg) return rawMessage;
  for (const rule of SECURITY_HINTS) {
    if (rule.match(msg)) {
      return msg.includes(rule.hint) ? msg : `${msg}${rule.hint}`;
    }
  }
  return rawMessage;
}

export interface CloudProjectItem {
  id: number;
  title: string;
  genre?: string | null;
  style?: string | null;
  aspect_ratio: string;
  project_kind: string;
  status: string;
  description_preview?: string | null;
  cover_image_url?: string | null;
  created_at?: string | null;
  updated_at?: string | null;
}

export interface CloudProjectPage {
  items: CloudProjectItem[];
  total: number;
  page: number;
  page_size: number;
}

export interface CloudEpisodeItem {
  id: number;
  episode_number: number;
  title: string;
  status: string;
  has_script: boolean;
  video_draft_count: number;
  video_draft_selected_count: number;
  video_draft_completed_count: number;
  video_draft_downloadable_count: number;
}

export type ClipScope = "selected" | "prefer_selected";
export type PullMode = "per_episode" | "merge_single_track";

export interface CloudPullProgress {
  phase: string;
  episode_index: number;
  episode_total: number;
  episode_number: number;
  episode_title: string;
  clip_done: number;
  clip_total: number;
  cached_clips: number;
  skipped_clips: number;
  current_clip_label: string;
  downloaded_bytes: number;
  message: string;
}

export interface CloudPullEpisodeReport {
  episode_id: number;
  episode_number: number;
  episode_title: string;
  project_path?: string | null;
  project_name?: string | null;
  clip_count: number;
  skipped_clip_count: number;
  cached_clip_count: number;
}

export interface CloudPullResult {
  opened: {
    project_path: string;
    project: unknown;
    data: unknown;
  };
  created_projects: CloudPullEpisodeReport[];
  skipped_episodes: CloudPullEpisodeReport[];
  total_clips: number;
  total_skipped_clips: number;
  total_cached_clips: number;
}

export const MAX_MERGE_CLIPS = 200;
export const PLATFORM_WEBSITE_URL = "https://www.tapxflow.com/";

export function episodeClipCountForScope(ep: CloudEpisodeItem, scope: ClipScope): number {
  if (scope === "selected") {
    return Math.max(0, ep.video_draft_selected_count || 0);
  }
  return Math.max(
    0,
    ep.video_draft_selected_count || 0,
    ep.video_draft_completed_count || 0,
  );
}

export function episodeHasAnyKnownCounts(ep: CloudEpisodeItem): boolean {
  return (
    (ep.video_draft_count || 0) > 0 ||
    (ep.video_draft_selected_count || 0) > 0 ||
    (ep.video_draft_completed_count || 0) > 0
  );
}

export function computeSelectionSummary(
  episodes: CloudEpisodeItem[],
  selectedIds: Set<number>,
  scope: ClipScope,
  mode: PullMode,
): {
  selectedEpisodesCount: number;
  estimatedClips: number;
  exceedsMergeLimit: boolean;
  canPull: boolean;
} {
  let selectedEpisodesCount = 0;
  let estimatedClips = 0;
  for (const ep of episodes) {
    if (!selectedIds.has(ep.id)) continue;
    selectedEpisodesCount += 1;
    estimatedClips += episodeClipCountForScope(ep, scope);
  }
  const exceedsMergeLimit = mode === "merge_single_track" && estimatedClips > MAX_MERGE_CLIPS;
  const canPull = selectedEpisodesCount > 0 && !exceedsMergeLimit;
  return { selectedEpisodesCount, estimatedClips, exceedsMergeLimit, canPull };
}

export function formatServerHost(baseUrl: string): string {
  try {
    const parsed = new URL(baseUrl);
    return parsed.host || baseUrl;
  } catch {
    return baseUrl.replace(/^https?:\/\//, "").replace(/\/$/, "");
  }
}

export function formatPullSuccessToast(result: CloudPullResult): string {
  const parts: string[] = [];
  if (result.created_projects.length > 1) {
    parts.push(`已拉取 ${result.created_projects.length} 集共 ${result.total_clips} 个片段，已打开首集`);
  } else {
    parts.push(`已拉取 ${result.total_clips} 个片段并按顺序加载到 V1 轨`);
  }
  if (result.total_cached_clips > 0) {
    parts.push(`缓存命中 ${result.total_cached_clips}`);
  }
  if (result.total_skipped_clips > 0) {
    parts.push(`跳过缺镜 ${result.total_skipped_clips}`);
  }
  if (result.skipped_episodes.length > 0) {
    parts.push(`${result.skipped_episodes.length} 集暂无可用片段`);
  }
  return parts.join(" · ");
}

export function formatPullBytes(bytes: number): string {
  if (!bytes || bytes < 1024) return "0 KB";
  if (bytes < 1024 * 1024) return `${Math.max(1, Math.round(bytes / 1024))} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
}
