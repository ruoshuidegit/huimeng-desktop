import assert from "node:assert/strict";
import test from "node:test";
import {
  buildStructuredContextPrompt,
  computeLoweredCueGain,
  parseDesktopCopilotIntent,
  redactSensitiveText,
} from "../src/aiCopilotModel.ts";

const unlockedCue = {
  title: "开场定调",
  reason: "",
  music_prompt: "冷峻古琴",
  action: "add",
  start_ms: 0,
  end_ms: 12000,
  locked: false,
  bed_id: null,
  bed_in_ms: 0,
  music_id: null,
  music_in_ms: 0,
  auto_mix: false,
  gain: 0.35,
  fade_in_ms: 200,
  return_ms: 200,
};

const lockedCue = { ...unlockedCue, locked: true };

const baseCtx = {
  projectName: "雪夜孤城",
  playheadMs: 4200,
  selectedClipId: "clip_1",
  selectedClipCount: 1,
};

test("parses split, rhythm, smart polish, and episode score intents", () => {
  assert.deepEqual(parseDesktopCopilotIntent("在此分割", baseCtx), { kind: "split_playhead" });
  assert.deepEqual(parseDesktopCopilotIntent("检查节奏", baseCtx), { kind: "analyze_rhythm" });
  assert.deepEqual(parseDesktopCopilotIntent("一键精剪", baseCtx), { kind: "smart_polish" });
  assert.deepEqual(parseDesktopCopilotIntent("规划整集配乐", baseCtx), { kind: "plan_episode_score" });
});

test("lowers referenced cue gain with floor clamping at zero", () => {
  assert.equal(computeLoweredCueGain(0.35), 0.25);
  assert.equal(computeLoweredCueGain(0.05), 0);
  const intent = parseDesktopCopilotIntent("调低此段配乐", {
    ...baseCtx,
    referencedCueIndex: 1,
    referencedCue: unlockedCue,
  });
  assert.deepEqual(intent, { kind: "lower_cue_gain", cueIndex: 1, nextGain: 0.25 });
});

test("blocks gain lowering and auto-mix when cue is locked or missing", () => {
  const lockedRes = parseDesktopCopilotIntent("调低此段配乐", {
    ...baseCtx,
    referencedCueIndex: 0,
    referencedCue: lockedCue,
  });
  assert.equal(lockedRes.kind, "blocked");

  const missingRes = parseDesktopCopilotIntent("开启人声避让", baseCtx);
  assert.equal(missingRes.kind, "blocked");
});

test("supports enabling auto-mix and toggling lock on referenced cue", () => {
  assert.deepEqual(
    parseDesktopCopilotIntent("开启人声避让", {
      ...baseCtx,
      referencedCueIndex: 0,
      referencedCue: unlockedCue,
    }),
    { kind: "enable_cue_automix", cueIndex: 0 },
  );
  assert.deepEqual(
    parseDesktopCopilotIntent("解锁此段", {
      ...baseCtx,
      referencedCueIndex: 0,
      referencedCue: lockedCue,
    }),
    { kind: "toggle_cue_lock", cueIndex: 0, locked: false },
  );
});

test("builds redacted handoff context without local paths or tokens", () => {
  const raw = "参考 /Users/alice/secret.mp4 使用 Bearer eyJhbGciOi.abc.def 和 hm_sk_123456 调整节奏";
  const cleaned = redactSensitiveText(raw);
  assert.ok(!cleaned.includes("/Users/alice"));
  assert.ok(!cleaned.includes("eyJhbGciOi"));
  assert.ok(!cleaned.includes("hm_sk_123456"));

  const intent = parseDesktopCopilotIntent("帮我重新设计第三幕转场节奏 /Users/alice/a.mov", {
    ...baseCtx,
    projectName: "/Users/alice/my_project",
    referencedCueIndex: 0,
    referencedCue: unlockedCue,
  });
  assert.equal(intent.kind, "codex_handoff");
  if (intent.kind === "codex_handoff") {
    assert.ok(!intent.prompt.includes("/Users/alice"));
    assert.ok(intent.prompt.includes('"number":1'));
    assert.ok(intent.prompt.includes('"playhead_ms":4200'));
  }
});

test("empty prompt is blocked cleanly", () => {
  assert.equal(parseDesktopCopilotIntent("   ", baseCtx).kind, "blocked");
  const structured = buildStructuredContextPrompt("优化转场", baseCtx);
  assert.ok(structured.includes("优化转场"));
});
