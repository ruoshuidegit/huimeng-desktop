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
  | { kind: "tame_loud_cue"; cueIndex: number; nextGain: number }
  | { kind: "lower_cue_gain"; cueIndex: number; nextGain: number }
  | { kind: "enable_cue_automix"; cueIndex: number }
  | { kind: "toggle_cue_lock"; cueIndex: number; locked: boolean }
  | { kind: "smart_polish" }
  | { kind: "plan_episode_score" }
  | { kind: "blocked"; reason: string }
  | { kind: "codex_handoff"; prompt: string };

const SCORE_TUNING_RULES: ReadonlyArray<{ pattern: RegExp; hint: string }> = [
  { pattern: /太吵|太闹|盖过人|盖住台词|压过对白/, hint: "低密度稀疏织体，砍重镲与密集高频弹拨；降低 BGM 音量并开启对白避让" },
  { pattern: /太煽情|太狗血|哭丧感/, hint: "克制暗涌，禁用大弦乐长线条渐强，收平动态起伏与淡入推升幅度" },
  { pattern: /网红歌|抖音|短视频味/, hint: "纯正电影院线铺底，禁用流行鼓机与人声切片，重新生成并避开流行重拍" },
  { pattern: /广告片|宣传片味/, hint: "禁用尤克里里、拍手、清脆竖琴琶音与欢快大调分解，改纪实或暗色原声质感" },
  { pattern: /古偶|页游|小曲/, hint: "去旋律化：砍竹笛、碎琵琶与甜二胡，改用低音弦乐短断奏、紧鼓与暗黑铜管" },
  { pattern: /太平|没氛围|前面太安静/, hint: "先区分层次单一、方向偏差与电平过低，建议先等响对听纯乐或撤乐后再微调音量" },
  { pattern: /太赶|催着跑/, hint: "放宽为半拍律动或慢板长音，拉长和声变换周期，建议重新生成慢脉搏版本" },
  { pattern: /太拖|走不动/, hint: "加入十六分音符低音弦乐紧绷脉冲或心跳底拍推进，适当缩短入点前留白拖尾" },
  { pattern: /要透气|别堵着/, hint: "稀疏开场，并发乐器限 2–3 件，句尾留呼吸空隙，关键对白句前略微压低" },
  { pattern: /一下收掉|卡死|悬着先别放|悬着别放/, hint: "骤停段写明精确秒数骤停并收紧出点缩短淡出；悬置段写不解决的悬置和声与半音张力" },
];

export function matchScoreTuningHints(input: string): string[] {
  const clean = input.trim();
  if (!clean) return [];
  return SCORE_TUNING_RULES.filter((rule) => rule.pattern.test(clean)).map((rule) => rule.hint);
}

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
  const tuningHints = matchScoreTuningHints(cleanInput);
  if (tuningHints.length > 0) {
    payload.score_tuning_hints = tuningHints;
  }
  return `剪辑指令：${cleanInput}\n上下文：${JSON.stringify(payload)}`;
}

export function parseDesktopCopilotIntent(input: string, ctx: CopilotContext): CopilotIntent {
  const text = input.trim();
  if (!text) {
    return { kind: "blocked", reason: "请先输入剪辑需求" };
  }

  const tameLoudHit = /(太吵|太闹|盖过人|盖住台词|压过对白)/.test(text);
  const lowerCueHit = /(调低|降低|小点|轻一点|减弱).*(配乐|音乐|bgm|背景)|配乐.*(调低|降低|小点|轻一点)/i.test(text);
  const autoMixHit = /(自动混音|人声避让|对白避让|避让对白|开启避让)/.test(text);
  const lockHit = /(解锁|取消锁定).*(此段|当前|这段|配乐)?/.test(text)
    ? false
    : /(锁定).*(此段|当前|这段|配乐)?/.test(text)
      ? true
      : null;

  if (tameLoudHit) {
    if (ctx.referencedCue == null || typeof ctx.referencedCueIndex !== "number") {
      return { kind: "blocked", reason: "请先在时间轴或属性面板点击「引用到 AI」选中一段配乐决策" };
    }
    if (ctx.referencedCue.locked) {
      return { kind: "blocked", reason: "当前引用的配乐段已锁定，请先解锁后再调整音量与避让" };
    }
    return {
      kind: "tame_loud_cue",
      cueIndex: ctx.referencedCueIndex,
      nextGain: computeLoweredCueGain(ctx.referencedCue.gain),
    };
  }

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
