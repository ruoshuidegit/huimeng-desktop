import type { ScoreCue } from "./scorePlanModel.ts";

export interface CopilotContext {
  projectName: string;
  playheadMs: number;
  selectedClipId?: string | null;
  selectedClipCount: number;
  referencedCueIndex?: number | null;
  referencedCue?: ScoreCue | null;
}

export type CopilotIntent =
  | { kind: "split_playhead" }
  | { kind: "analyze_rhythm" }
  | { kind: "lower_cue_gain"; cueIndex: number; nextGain: number }
  | { kind: "enable_cue_automix"; cueIndex: number }
  | { kind: "toggle_cue_lock"; cueIndex: number; locked: boolean }
  | { kind: "smart_polish" }
  | { kind: "plan_episode_score" }
  | { kind: "blocked"; reason: string }
  | { kind: "codex_handoff"; prompt: string };

const SECRET_OR_PATH_PATTERNS = [
  /\/Users\/[^\s"']+/g,
  /\/home\/[^\s"']+/g,
  /\/var\/[^\s"']+/g,
  /[A-Za-z]:\\[^\s"']+/g,
  /Bearer\s+[A-Za-z0-9._-]+/gi,
  /hm_sk_[A-Za-z0-9_-]+/g,
  /eyJ[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+/g,
];

export function redactSensitiveText(raw: string): string {
  let out = raw;
  for (const re of SECRET_OR_PATH_PATTERNS) {
    out = out.replace(re, "[REDACTED]");
  }
  return out;
}

export function computeLoweredCueGain(currentGain: number): number {
  const safe = Number.isFinite(currentGain) ? currentGain : 0.3;
  return Math.max(0, Math.round((safe - 0.1) * 100) / 100);
}

export function buildStructuredContextPrompt(input: string, ctx: CopilotContext): string {
  const payload: Record<string, unknown> = {
    project_name: redactSensitiveText(ctx.projectName),
    playhead_ms: Math.max(0, Math.round(ctx.playheadMs)),
    selected_clip_count: Math.max(0, ctx.selectedClipCount),
  };
  if (ctx.selectedClipId) {
    payload.selected_clip_id = redactSensitiveText(ctx.selectedClipId);
  }
  if (ctx.referencedCue && typeof ctx.referencedCueIndex === "number") {
    payload.referenced_score_cue = {
      number: ctx.referencedCueIndex + 1,
      title: redactSensitiveText(ctx.referencedCue.title),
      action: ctx.referencedCue.action,
      start_ms: ctx.referencedCue.start_ms,
      end_ms: ctx.referencedCue.end_ms,
      locked: ctx.referencedCue.locked,
      gain: ctx.referencedCue.gain,
      auto_mix: ctx.referencedCue.auto_mix,
    };
  }
  const cleanInput = redactSensitiveText(input.trim());
  return `剪辑指令：${cleanInput}\n上下文：${JSON.stringify(payload)}`;
}

export function parseDesktopCopilotIntent(input: string, ctx: CopilotContext): CopilotIntent {
  const text = input.trim();
  if (!text) {
    return { kind: "blocked", reason: "请先输入剪辑需求" };
  }

  const lowerCueHit = /(调低|降低|小点|轻一点|减弱).*(配乐|音乐|bgm|背景)|配乐.*(调低|降低|小点|轻一点)/i.test(text);
  const autoMixHit = /(自动混音|人声避让|对白避让|避让对白|开启避让)/.test(text);
  const lockHit = /(解锁|取消锁定).*(此段|当前|这段|配乐)?/.test(text)
    ? false
    : /(锁定).*(此段|当前|这段|配乐)?/.test(text)
      ? true
      : null;

  if (lowerCueHit) {
    if (ctx.referencedCue == null || typeof ctx.referencedCueIndex !== "number") {
      return { kind: "blocked", reason: "请先在时间轴或属性面板点击「引用到 AI」选中一段配乐决策" };
    }
    if (ctx.referencedCue.locked) {
      return { kind: "blocked", reason: "当前引用的配乐段已锁定，请先解锁后再调整音量" };
    }
    return {
      kind: "lower_cue_gain",
      cueIndex: ctx.referencedCueIndex,
      nextGain: computeLoweredCueGain(ctx.referencedCue.gain),
    };
  }

  if (autoMixHit) {
    if (ctx.referencedCue == null || typeof ctx.referencedCueIndex !== "number") {
      return { kind: "blocked", reason: "请先引用一段配乐决策后再开启人声避让" };
    }
    if (ctx.referencedCue.locked) {
      return { kind: "blocked", reason: "当前引用的配乐段已锁定，请先解锁后再开启自动混音" };
    }
    return { kind: "enable_cue_automix", cueIndex: ctx.referencedCueIndex };
  }

  if (lockHit !== null) {
    if (ctx.referencedCue == null || typeof ctx.referencedCueIndex !== "number") {
      return { kind: "blocked", reason: "请先引用一段配乐决策后再切换锁定状态" };
    }
    return { kind: "toggle_cue_lock", cueIndex: ctx.referencedCueIndex, locked: lockHit };
  }

  if (/^(在此)?(分割|切开|剪开|拆分)$|在(这里|当前|播放头)(分割|切开|剪开)/.test(text)) {
    return { kind: "split_playhead" };
  }

  if (/(检查节奏|节奏分析|检查问题|质检素材|分析节奏)/.test(text)) {
    return { kind: "analyze_rhythm" };
  }

  if (/(一键精剪|自动精剪|智能精剪)/.test(text)) {
    return { kind: "smart_polish" };
  }

  if (/(规划整集配乐|自动配乐|整集配乐|生成配乐方案)/.test(text)) {
    return { kind: "plan_episode_score" };
  }

  return { kind: "codex_handoff", prompt: buildStructuredContextPrompt(text, ctx) };
}
