import { test } from "node:test";
import assert from "node:assert/strict";
import {
  applyCueAction,
  computeKeyboardStepMs,
  moveCueBoundary,
  resolveEffectiveAudioMuted,
  splitScoreCue,
  validateScoreCues,
} from "../src/scorePlanModel.ts";

function sampleCue(overrides = {}) {
  return {
    title: "开场定调",
    reason: "建立情绪",
    music_prompt: "古琴低弦",
    action: "add",
    start_ms: 0,
    end_ms: 10000,
    locked: false,
    bed_id: null,
    bed_in_ms: 0,
    music_id: 12,
    music_in_ms: 2000,
    auto_mix: true,
    gain: 0.32,
    fade_in_ms: 400,
    return_ms: 500,
    ...overrides,
  };
}

test("applyCueAction clears unused music/bed fields per action", () => {
  const silent = applyCueAction(sampleCue(), "silence");
  assert.equal(silent.action, "silence");
  assert.equal(silent.music_id, null);
  assert.equal(silent.music_in_ms, 0);
  assert.equal(silent.music_prompt, "");
  assert.equal(silent.auto_mix, false);
  assert.equal(silent.gain, 0);

  const kept = applyCueAction(sampleCue(), "keep");
  assert.equal(kept.music_id, null);
  assert.equal(kept.fade_in_ms, 0);
  assert.equal(kept.return_ms, 0);
});

test("moveCueBoundary shifts adjacent cues, syncs offsets, and respects locks", () => {
  const cues = [
    sampleCue({ title: "A", start_ms: 0, end_ms: 10000, music_id: 1, music_in_ms: 0 }),
    sampleCue({ title: "B", start_ms: 10000, end_ms: 20000, music_id: 2, music_in_ms: 1500 }),
  ];

  // Move boundary right by +1000ms
  const movedRight = moveCueBoundary(cues, 1, 11000);
  assert.equal(movedRight[0].end_ms, 11000);
  assert.equal(movedRight[1].start_ms, 11000);
  assert.equal(movedRight[1].music_in_ms, 2500);

  // Move boundary too far left so right music_in_ms < 0 -> rejected
  assert.equal(moveCueBoundary(cues, 1, 8000), cues);

  // Move boundary within fade_in_ms clamp -> rejected
  assert.equal(moveCueBoundary(cues, 1, 200), cues);

  // Locked left or right forbids resize
  const locked = [cues[0], { ...cues[1], locked: true }];
  assert.equal(moveCueBoundary(locked, 1, 11000), locked);
});

test("splitScoreCue splits unlocked cue and shifts right audio offset", () => {
  const cues = [sampleCue({ start_ms: 0, end_ms: 10000, music_in_ms: 500 })];
  const split = splitScoreCue(cues, 0, 4000);
  assert.equal(split.length, 2);
  assert.equal(split[0].end_ms, 4000);
  assert.equal(split[0].return_ms, 0);
  assert.equal(split[1].start_ms, 4000);
  assert.equal(split[1].fade_in_ms, 0);
  assert.equal(split[1].music_in_ms, 4500);

  // Split inside fade_in_ms or locked -> no-op
  assert.equal(splitScoreCue(cues, 0, 200), cues);
  const locked = [{ ...cues[0], locked: true }];
  assert.equal(splitScoreCue(locked, 0, 4000), locked);
});

test("validateScoreCues catches overlap, out-of-range, and bad gain", () => {
  const valid = [
    sampleCue({ start_ms: 0, end_ms: 5000 }),
    sampleCue({ start_ms: 5000, end_ms: 10000, action: "keep", music_id: null }),
  ];
  assert.equal(validateScoreCues(valid, 10000), null);
  assert.ok(validateScoreCues([valid[0], { ...valid[1], start_ms: 4999 }], 10000));
  assert.ok(validateScoreCues(valid, 8000));
  assert.ok(validateScoreCues([sampleCue({ gain: 1.5 })], 10000));
});

test("resolveEffectiveAudioMuted implements Mute and Solo truth table", () => {
  const tracks = [
    { track_id: "a1", name: "原声", role: "original_audio", muted: false, solo: false, locked: false, volume: 1 },
    { track_id: "a3", name: "配乐", role: "bgm", muted: false, solo: true, locked: false, volume: 0.4 },
  ];
  assert.equal(resolveEffectiveAudioMuted(tracks, "a1", false), true);
  assert.equal(resolveEffectiveAudioMuted(tracks, "a2", false), true);
  assert.equal(resolveEffectiveAudioMuted(tracks, "a3", false), false);
  assert.equal(resolveEffectiveAudioMuted(tracks, "a3", true), true);
  assert.equal(resolveEffectiveAudioMuted([], "a1", false), false);
  assert.equal(resolveEffectiveAudioMuted([], "a1", true), true);
});

test("computeKeyboardStepMs uses single frame by default and 1s with Shift", () => {
  assert.equal(computeKeyboardStepMs(24, false), 42);
  assert.equal(computeKeyboardStepMs(25, false), 40);
  assert.equal(computeKeyboardStepMs(30, false), 33);
  assert.equal(computeKeyboardStepMs(24, true), 1000);
});
