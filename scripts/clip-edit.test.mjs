import { test } from "node:test";
import assert from "node:assert/strict";
import {
  buildClipTransformCss,
  buildSmartSplitCandidates,
  computeAspectDimensions,
  computeReorderIndex,
  estimateVuLevel,
} from "../src/clipEditModel.ts";

test("computeAspectDimensions returns even dimensions and right safe zone", () => {
  assert.deepEqual(computeAspectDimensions("9:16", 1280, 720), {
    width: 720,
    height: 1280,
    platformSafeZone: "short_drama_vertical",
  });
  assert.deepEqual(computeAspectDimensions("16:9", 1080, 1920), {
    width: 1920,
    height: 1080,
    platformSafeZone: "standard",
  });
  const sq = computeAspectDimensions("1:1", 854, 480);
  assert.equal(sq.width % 2, 0);
  assert.equal(sq.height % 2, 0);
  assert.equal(sq.width, sq.height);
});

test("buildClipTransformCss maps mirror and rotation cleanly", () => {
  assert.equal(buildClipTransformCss(false, 0), undefined);
  assert.equal(buildClipTransformCss(true, 0), "scaleX(-1)");
  assert.equal(buildClipTransformCss(false, 90), "rotate(90deg)");
  assert.equal(buildClipTransformCss(true, 180), "rotate(180deg) scaleX(-1)");
});

test("estimateVuLevel returns 0 when paused/muted and scales with gain", () => {
  const peaks = [0.2, 0.5, 0.9, 0.1];
  assert.equal(estimateVuLevel(peaks, 4000, 0, 1, 2200, 1, false, false), 0);
  assert.equal(estimateVuLevel(peaks, 4000, 0, 1, 2200, 1, true, true), 0);
  const lvl = estimateVuLevel(peaks, 4000, 0, 1, 2200, 0.5, false, true);
  assert.ok(Math.abs(lvl - 0.45) < 0.001);
});

test("buildSmartSplitCandidates filters boundaries, dedupes near points, prefers story/marker", () => {
  const clip = { start_ms: 1000, duration_ms: 9000 };
  const cands = buildSmartSplitCandidates(
    clip,
    [{ start_ms: 1100 }, { start_ms: 4000 }, { start_ms: 6050 }],
    [{ start_ms: 6000, title: "反转" }],
    [{ at_ms: 8500, label: "爆点" }],
  );
  assert.equal(cands.length, 3);
  assert.deepEqual(
    cands.map((c) => c.source),
    ["shot", "story", "marker"],
  );
});

test("computeReorderIndex finds insertion slot from midpoint", () => {
  const clips = [
    { clip_id: "c1", start_ms: 0, duration_ms: 2000 },
    { clip_id: "c2", start_ms: 2000, duration_ms: 2000 },
    { clip_id: "c3", start_ms: 4000, duration_ms: 2000 },
  ];
  assert.equal(computeReorderIndex(clips, "c1", 5500 * 0.1, 0.1), 2);
  assert.equal(computeReorderIndex(clips, "c3", 500 * 0.1, 0.1), 0);
  assert.equal(computeReorderIndex(clips, "c2", 2500 * 0.1, 0.1), 1);
});
