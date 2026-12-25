export type ScoreAction = "keep" | "focus" | "add" | "replace" | "silence";

export interface ScoreCue {
  title: string;
  reason: string;
  music_prompt: string;
  action: ScoreAction;
  start_ms: number;
  end_ms: number;
  locked: boolean;
  bed_id: number | null;
  bed_in_ms: number;
  music_id: number | null;
  music_in_ms: number;
  auto_mix: boolean;
  gain: number;
  fade_in_ms: number;
  return_ms: number;
  local_bed_path?: string | null;
  local_music_path?: string | null;
  local_source?: string | null;
}

export interface ScorePlan {
  cues: ScoreCue[];
  source_key: string;
  materialized?: boolean | null;
  created_track_ids?: string[] | null;
}

export interface ScoreProfile {
  era: string;
  genre: string;
  style: string;
  tone: string;
  palette: string;
}

export interface ProjectScore {
  revision: number;
  source: "unset" | "auto" | "manual";
  profile?: ScoreProfile | null;
}

export interface AudioTrackMeta {
  track_id: string;
  name: string;
  role: string;
  muted: boolean;
  solo: boolean;
  locked: boolean;
  volume: number;
}

export const SCORE_ACTIONS: readonly ScoreAction[] = [
  "keep",
  "focus",
  "add",
  "replace",
  "silence",
];

export const SCORE_ACTION_LABELS: Record<ScoreAction, string> = {
  keep: "保留原声",
  focus: "聚焦对白",
  add: "新增配乐",
  replace: "替换配乐",
  silence: "留白静音",
};

export const SCORE_PROFILE_LIMITS = {
  era: 48,
  genre: 64,
  style: 80,
  tone: 80,
  palette: 200,
} as const;

export const usesBed = (action: ScoreAction): boolean =>
  action === "replace" || action === "silence";

export const usesMusic = (action: ScoreAction): boolean =>
  action === "replace" || action === "add";

export const mixesCue = (cue: Pick<ScoreCue, "action">): boolean =>
  usesBed(cue.action) || usesMusic(cue.action);

export function applyCueAction(cue: ScoreCue, action: ScoreAction): ScoreCue {
  return {
    ...cue,
    action,
    music_prompt: usesMusic(action) ? cue.music_prompt : "",
    bed_id: usesBed(action) ? cue.bed_id : null,
    bed_in_ms: usesBed(action) ? cue.bed_in_ms : 0,
    music_id: usesMusic(action) ? cue.music_id : null,
    music_in_ms: usesMusic(action) ? cue.music_in_ms : 0,
    local_bed_path: usesBed(action) ? cue.local_bed_path : null,
    local_music_path: usesMusic(action) ? cue.local_music_path : null,
    auto_mix: usesMusic(action) && cue.auto_mix,
    gain: action === "silence" ? 0 : usesMusic(action) ? cue.gain || 0.3 : cue.gain,
    ...(!usesBed(action) && !usesMusic(action) ? { fade_in_ms: 0, return_ms: 0 } : {}),
  };
}

/**
 * 相连未锁片段共享边界；向右或向左拖动时同步偏移右侧素材入点，防止破坏音画对齐。
 */
export function moveCueBoundary(
  cues: ScoreCue[],
  index: number,
  requestedMs: number,
): ScoreCue[] {
  const left = cues[index - 1];
  const right = cues[index];
  if (!left || !right || left.locked || right.locked || left.end_ms !== right.start_ms) {
    return cues;
  }
  const start = Math.round(requestedMs);
  const delta = start - right.start_ms;
  if (delta === 0) return cues;
  const minLeft = Math.max(left.fade_in_ms, 100);
  const minRight = Math.max(right.fade_in_ms, 100);
  if (start - left.start_ms < minLeft || right.end_ms - start < minRight) {
    return cues;
  }
  if ((right.bed_id != null || right.local_bed_path) && right.bed_in_ms + delta < 0) {
    return cues;
  }
  if ((right.music_id != null || right.local_music_path) && right.music_in_ms + delta < 0) {
    return cues;
  }
  const next = cues.slice();
  next[index - 1] = { ...left, end_ms: start };
  next[index] = {
    ...right,
    start_ms: start,
    bed_in_ms: right.bed_id != null || right.local_bed_path ? right.bed_in_ms + delta : 0,
    music_in_ms: right.music_id != null || right.local_music_path ? right.music_in_ms + delta : 0,
  };
  return next;
}

export function splitScoreCue(cues: ScoreCue[], index: number, atMs: number): ScoreCue[] {
  const cue = cues[index];
  if (!cue || cue.locked || cues.length >= 100) return cues;
  const at = Math.round(atMs);
  const minLeft = Math.max(cue.fade_in_ms, 100);
  if (at - cue.start_ms < minLeft || cue.end_ms - at < 100) {
    return cues;
  }
  const delta = at - cue.start_ms;
  const left: ScoreCue = {
    ...cue,
    end_ms: at,
    return_ms: 0,
  };
  const right: ScoreCue = {
    ...cue,
    start_ms: at,
    fade_in_ms: 0,
    bed_in_ms: cue.bed_id != null || cue.local_bed_path ? cue.bed_in_ms + delta : 0,
    music_in_ms: cue.music_id != null || cue.local_music_path ? cue.music_in_ms + delta : 0,
  };
  return [...cues.slice(0, index), left, right, ...cues.slice(index + 1)];
}

export function validateScoreCues(cues: ScoreCue[], totalDurationMs: number): string | null {
  if (!cues.length) return "配乐决策不能为空";
  if (cues.length > 100) return "配乐决策最多支持 100 段";
  let prevEnd = 0;
  for (let i = 0; i < cues.length; i++) {
    const cue = cues[i];
    const titleLen = cue.title.trim().length;
    if (titleLen === 0 || titleLen > 80) return `第 ${i + 1} 段标题须为 1–80 字`;
    if (!SCORE_ACTIONS.includes(cue.action)) return `第 ${i + 1} 段动作无效`;
    if (cue.end_ms <= cue.start_ms || cue.start_ms < prevEnd) {
      return `第 ${i + 1} 段起止时间无效或存在重叠`;
    }
    if (totalDurationMs > 0 && cue.end_ms > totalDurationMs) {
      return `第 ${i + 1} 段超出视频总时长`;
    }
    if (!Number.isFinite(cue.gain) || cue.gain < 0 || cue.gain > 1) {
      return `第 ${i + 1} 段音量须在 0–100% 之间`;
    }
    if (cue.fade_in_ms < 0 || cue.fade_in_ms > 5000 || cue.return_ms < 0 || cue.return_ms > 5000) {
      return `第 ${i + 1} 段淡入或恢复时长须在 0–5000 ms`;
    }
    prevEnd = cue.end_ms;
  }
  return null;
}

export function resolveEffectiveAudioMuted(
  tracks: readonly AudioTrackMeta[] | undefined,
  trackId: string,
  baseMuted: boolean,
): boolean {
  const list = tracks ?? [];
  const meta = list.find((t) => t.track_id === trackId);
  const anySolo = list.some((t) => t.solo);
  const selfMuted = baseMuted || Boolean(meta?.muted);
  if (selfMuted) return true;
  if (anySolo && !meta?.solo) return true;
  return false;
}

/**
 * 统一方向键步进规则：单按为单帧（1000/fps ms），按住 Shift 为 1 秒。
 */
export function computeKeyboardStepMs(fps: number, shiftKey: boolean): number {
  if (shiftKey) return 1000;
  const safeFps = Number.isFinite(fps) && fps > 1 ? fps : 24;
  return Math.max(1, Math.round(1000 / safeFps));
}
