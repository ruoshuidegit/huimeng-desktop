// 在桌面端根目录运行 node --test scripts/polish-receipt.test.mjs，使用内存中的模拟 IPC 快照。
import { test } from "node:test";
import assert from "node:assert/strict";
import { resolvePolishReceipt } from "../src/polishReceipt.ts";

function fixtures(count = 74) {
  const path = "/本地工程/第一集.hmproj.json";
  const state = project => ({ project, projectPath: path, viewMode: "studio" });
  const before = { project_id: "episode", revision: 3, updated_at: "2026-12-24T07:20:01Z", pending_drafts: [] };
  const decisions = Array.from({ length: count }, (_, i) => ({
    clip_id: "clip-" + i, start_ms: i * 2000, end_ms: (i + 1) * 2000, points: [[0, 1], [1000, 0.7], [2000, 1]],
  }));
  const draft = { draft_id: "new", base_revision: 3, status: "pending", ops: [{ op: "smart_polish", plan: { decisions } }] };
  const after = { ...before, updated_at: "2026-12-24T07:24:16Z", pending_drafts: [draft] };
  const result = { project: after, project_path: path };
  const receive = live => resolvePolishReceipt(state(before), live, result, "generate", draft.draft_id);
  return { state, before, draft, after, result, receive };
}

for (const size of [28, 74]) {
  test(size + " 镜，命令先到、同基线重复广播、草案先同步均只安装一次", () => {
    const { before, after, receive, state } = fixtures(size);
    assert.equal(receive(state(before)), "install");
    assert.equal(receive(state(structuredClone(before))), "install");
    const eventCopy = JSON.parse(JSON.stringify(after, (_, value) =>
      value && typeof value === "object" && !Array.isArray(value)
        ? Object.fromEntries(Object.entries(value).reverse()) : value));
    assert.equal(receive(state(eventCopy)), "synced");
    assert.equal(receive(state({ ...after, updated_at: "2026-12-24T07:24:17Z" })), "synced");
  });
}

test("同版新草案已在本地时保留其他待审状态，不用旧响应覆盖", () => {
  const { after, draft, receive, state } = fixtures();
  assert.equal(receive(state({
    ...after, pending_drafts: [draft, { ...draft, draft_id: "another" }], updated_at: "2026-12-24T07:24:18Z",
  })), "synced");
});

test("基线经事件通道重新序列化，仅 f32 波形有效位和更新时间变化不失效", () => {
  const { before, receive, state } = fixtures();
  before.source_media = [{ preview: { waveform_peaks: [0.17, 0.38] } }];
  const copy = structuredClone(before);
  copy.updated_at = "2026-12-24T07:21:15Z";
  copy.source_media[0].preview.waveform_peaks = [Math.fround(0.17), Math.fround(0.38)];
  assert.equal(receive(state(copy)), "install");
  copy.source_media[0].preview.waveform_peaks[0] = 0.18;
  assert.equal(receive(state(copy)), "stale");
});

test("同秒但草案不同、已忽略、已应用、内容变化均拒收", () => {
  const { after, draft, receive, state } = fixtures();
  for (const change of [{ draft_id: "other" }, { status: "discarded" }, { status: "applied" }, { ops: [] }]) {
    assert.equal(receive(state({ ...after, pending_drafts: [{ ...draft, ...change }] })), "stale");
  }
  assert.equal(receive(state({ ...after, revision: 4 })), "stale");
});

test("拒绝切换工程、同 ID 异路径、退出工作区和过期响应", () => {
  const { after, before, result, receive, state } = fixtures();
  for (const live of [
    state(null), state({ ...after, project_id: "other" }),
    { ...state(after), projectPath: "/another.hmproj.json" }, { ...state(after), viewMode: "home" },
  ]) assert.equal(receive(live), "stale");
  for (const mismatch of [
    { ...result, project_path: "/other" },
    { ...result, project: { ...after, revision: 2 } },
    { ...result, project: { ...after, project_id: "other" } },
  ]) assert.equal(resolvePolishReceipt(state(before), state(before), mismatch, "generate", "new"), "stale");
});

test("确认应用须为同一草案且版本恰好推进一次，先收到事件时无需再次替换", () => {
  const { draft, after, result, state } = fixtures();
  const applied = { ...after, revision: 4, pending_drafts: [{ ...draft, status: "applied" }] };
  const response = { ...result, project: applied };
  const receive = live => resolvePolishReceipt(state(after), state(live), response, "apply", "new");
  assert.equal(receive(structuredClone(after)), "install");
  assert.equal(receive(structuredClone(applied)), "synced");
  assert.equal(receive({ ...applied, revision: 5 }), "stale");
  assert.equal(resolvePolishReceipt(state(after), state(after), result, "apply", "new"), "stale");
});

test("无变更反馈不覆盖并发的新草案", () => {
  const { state, before, after, result } = fixtures();
  const noop = { ...result, project: { ...before, updated_at: after.updated_at } };
  assert.equal(resolvePolishReceipt(state(before), state(after), noop, "generate"), "stale");
});

test("自动人物卡的缩放参数按 Rust 精度对拍，但不能接受名字、位置或时间发生变化的卡", () => {
  const { after, draft, receive, state } = fixtures(10);
  const item = { text: "阿林", start_ms: 150, end_ms: 2900, anchor: "middle_left",
    design: { theme_overrides: { scale: 1.056 } } };
  draft.ops[0].plan.intro_cards = [{ item, confidence: 95 }];
  const snapshot = structuredClone(after);
  const event = snapshot.pending_drafts[0].ops[0].plan.intro_cards[0].item;
  event.design.theme_overrides.scale = Math.fround(item.design.theme_overrides.scale);
  assert.equal(receive(state(snapshot)), "synced");
  for (const [k,v] of [["text","小陈"],["anchor","upper_left"],["start_ms",151]]) {
    event[k] = v;
    assert.equal(receive(state(snapshot)), "stale");
    event[k] = item[k];
  }
  event.design.theme_overrides.scale = 1.06;
  assert.equal(receive(state(snapshot)), "stale");
});
