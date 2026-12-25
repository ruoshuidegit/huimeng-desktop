// node --test scripts/av-sync.test.mjs
import { test } from "node:test";
import assert from "node:assert/strict";
import { checkNotice, checkSummary, describeOffset, enqueueRender, isVerified, mayCalibrate, validMovie, watchExport } from "../src/avSyncModel.ts";

function fixture(t, find, busy = () => false) {
  t.mock.timers.enable({ apis: ["Date", "setTimeout"], now: 1000 });
  const checked = t.mock.fn(find);
  const found = t.mock.fn(), failed = t.mock.fn();
  const stop = watchExport({ name: "第1集", busy, find: checked, found, failed });
  const tick = async (ms = 4000) => {
    t.mock.timers.tick(ms);
    await Promise.resolve();
  };
  return { stop, checked, found, failed, tick };
}

test("只在上次查找返回后继续，写完后只触发一次", async t => {
  let release;
  const { tick, checked, found, failed } = fixture(t, () => new Promise(res => { release = res; }));
  await tick(3999);
  assert.equal(checked.mock.callCount(), 0);
  await tick(1);
  await tick(40000);
  assert.equal(checked.mock.callCount(), 1);
  release(null);
  await Promise.resolve();
  await tick();
  release("/Movies/第1集.MOV");
  await Promise.resolve();
  await tick(120000);
  assert.equal(checked.mock.callCount(), 2);
  assert.equal(found.mock.callCount(), 1);
  assert.equal(found.mock.calls[0].arguments[0], "/Movies/第1集.MOV");
  assert.equal(failed.mock.callCount(), 0);
});

test("停止匹配或切换工程不采纳迟到的路径", async t => {
  let release;
  const { tick, checked, found, stop } = fixture(t, () => new Promise(res => { release = res; }));
  await tick();
  stop();
  release("/Movies/第1集.mp4");
  await Promise.resolve();
  await tick(50000);
  assert.equal(checked.mock.callCount(), 1);
  assert.equal(found.mock.callCount(), 0);
});

test("用户操作期间不查找，30 分钟终止监测", async t => {
  let busy = true;
  const { tick, checked, failed } = fixture(t, async () => null, () => busy);
  await tick(20000);
  assert.equal(checked.mock.callCount(), 0);
  busy = false;
  await tick();
  assert.equal(checked.mock.callCount(), 1);
  await tick(30 * 60000);
  assert.equal(failed.mock.callCount(), 1);
  assert.equal(checked.mock.callCount(), 1);
});

test("查找完成时用户正在操作，空闲后仅消费一次已收到的候选", async t => {
  let busy = false;
  const { tick, checked, found } = fixture(t, async () => {
    busy = true;
    return "/Movies/第1集.mp4";
  }, () => busy);
  await tick();
  assert.equal(found.mock.callCount(), 0);
  busy = false;
  await tick();
  await tick();
  assert.equal(checked.mock.callCount(), 1);
  assert.equal(found.mock.callCount(), 1);
});

for (const path of ["/Movies/其他草稿.mp4", "/Movies/第1集_音画校准.mp4", "https://example.invalid/第1集.mp4", "/Movies/第1集.webm"]) {
  test("拒绝同名以外或不受支持的文件 " + path, async t => {
    const { tick, failed, found, checked } = fixture(t, async () => path);
    await tick();
    await tick();
    assert.equal(found.mock.callCount(), 0);
    assert.equal(failed.mock.callCount(), 1);
    assert.equal(checked.mock.callCount(), 1);
  });
}

test("小于显示精度的偏移不标为声音早或晚", () => {
  for (const ms of [-0.004, -0, 0, 0.0007]) assert.equal(describeOffset(ms), "约 0 ms");
  assert.equal(describeOffset(-0.012), "声音早 0.01 ms");
  assert.equal(describeOffset(0.012), "声音晚 0.01 ms");
});

test("检测方向按本次实测显示，只有稳定偏移能发起校准", () => {
  assert.ok(validMovie("C:\\Movies\\成片.MP4"));
  assert.equal(describeOffset(38.25), "声音晚 38.25 ms");
  assert.equal(describeOffset(-12.4), "声音早 12.4 ms");
  assert.equal(describeOffset(null), "无法判定");
  const report = { status: "detected", offset_ms: -80, valid_points: 8 };
  assert.equal(mayCalibrate(report), true);
  for (const status of ["uncertain", "mismatch", "drift", "aligned", "corrected"]) {
    assert.equal(mayCalibrate({ ...report, status }), false);
  }
  for (const offset_ms of [0, null, NaN]) assert.equal(mayCalibrate({ ...report, offset_ms }), false);
});

test("复测缺失、原文件回写或码流校验未通过不能显示成功", () => {
  const report = { status: "corrected", streams_verified: true, residual_ms: 0,
    output_path: "/Movies/a_音画校准.mov", video_path: "/Movies/a.mov" };
  assert.equal(isVerified(report), true);
  for (const patch of [{ streams_verified: false }, { residual_ms: null }, { residual_ms: NaN },
    { output_path: null }, { output_path: report.video_path }, { status: "detected" }]) {
    assert.equal(isVerified({ ...report, ...patch }), false);
  }
});

test("逐镜修复须每轨明确标记并且复检无问题", async () => {
  const { auditPassed, issuesAt } = await import("../src/avSyncModel.ts");
  const problem = { kind:"dropped_frame", start_ms:1000, end_ms:1042, repairable:true };
  const shots = [{start_ms:0,end_ms:1000},{start_ms:1000,end_ms:2000}];
  const audit = { shots, issues:[problem], frames:47, reference_frames:48,
    frame_repairs:1, audio_repairs:0, passed:false, can_repair:true };
  const post = { ...audit, frames:48, issues:[], passed:true, can_repair:false, frame_repairs:0 };
  const check = { status:"detected", audit, offset_ms:0 };
  assert.equal(mayCalibrate(check),true);
  assert.equal(mayCalibrate({...check,audit:{...audit,can_repair:false}}),false);
  assert.equal(mayCalibrate({...check,audit:{...audit,issues:[{...problem,repairable:false}]}}),false);
  assert.equal(issuesAt(shots[0], audit.issues).length,0);
  assert.equal(issuesAt(shots[1], audit.issues).length,1);
  assert.equal(auditPassed(post),true);
  const result = {...check,status:"corrected",post_audit:post,residual_ms:0,streams_verified:false,
    video_reencoded:true,audio_reencoded:false,output_path:"/Movies/修复.mp4",video_path:"/Movies/原片.mp4"};
  assert.equal(isVerified(result),true);
  for(const bad of [{post_audit:null},{post_audit:{...post,issues:[problem]}},
    {post_audit:{...post,shots:[shots[0]]}},{post_audit:{...post,frames:47}},
    {video_reencoded:false},{audio_reencoded:true},{output_path:result.video_path}]) {
    assert.equal(isVerified({...result,...bad}),false);
  }
});

test("同一导出回执只排一次，完成后允许重新检查同名新文件", () => {
  const path = "/Movies/第一集.mp4";
  const queue = enqueueRender([], "", path);
  assert.deepEqual(queue, [path]);
  assert.equal(enqueueRender(queue, "", path), queue);
  assert.equal(enqueueRender(queue, "", "https://invalid.example/a.mp4"), queue);
  assert.deepEqual(enqueueRender([], path, path), []);
  assert.deepEqual(enqueueRender(queue, "", "/Movies/第二集.mov"), [path, "/Movies/第二集.mov"]);
  assert.deepEqual(enqueueRender([], "", path), [path]);
});

test("后台回执和面板只凭真实逐镜结果提示通过", () => {
  const audit = { passed: true, frames: 115, reference_frames: 115, shots: [{}], issues: [] };
  const result = { status: "aligned", audit };
  assert.equal(checkNotice(result), "1 镜质检通过");
  assert.equal(checkSummary(result).label, "通过");
  for (const bad of [null, { ...audit, shots: [] }, { ...audit, frames: 114 },
    { ...audit, audio_repairs: 1 }, { ...audit, issues: [{ kind: "audio_gap" }] }]) {
    assert.equal(checkSummary({ ...result, audit: bad }).label, "需处理");
  }
  assert.equal(checkSummary({ ...result, output_path: "/movie.mp4" }).label, "需处理");
  assert.equal(checkSummary({ ...result, status: "uncertain" }).label, "需处理");
});

test("副本复检通过才显示已修复，并区分初检与复检问题数", () => {
  const issues = ["audio_gap", "av_offset"].map(kind => ({ kind, repairable: true }));
  const audit = { passed: false, can_repair: true, frames: 15, reference_frames: 15,
    audio_repairs: 1, frame_repairs: 0, shots: [{}], issues };
  const post = { ...audit, can_repair: false, passed: true, audio_repairs: 0, issues: [] };
  const fixed = { status: "corrected", audit, post_audit: post, offset_ms: 50.2,
    video_path: "/clip.mov", output_path: "/fixed.mov", residual_ms: 0,
    video_reencoded: false, audio_reencoded: true };
  assert.equal(checkSummary(fixed).label, "已修复");
  assert.match(checkNotice(fixed), /已修复.*2 项.*复检通过/);
  assert.doesNotMatch(checkNotice(fixed), /ms|置信度|\.mov/);
  const failed = checkSummary({ ...fixed, status: "uncertain", post_audit: { ...post, issues: [issues[1]] } });
  assert.equal(failed.label, "需处理");
  assert.equal(failed.fixable, false);
  assert.equal(failed.issues.length, 1);
  assert.match(failed.detail, /复检未通过.*1 项/);
  assert.equal(checkSummary({ ...fixed, post_audit: null }).label, "需处理");
  assert.equal(checkSummary({ ...fixed, output_path: fixed.video_path }).verified, false);
  const prior = checkSummary({ ...fixed, status: "detected", post_audit: null, output_path: null });
  assert.equal(prior.label, "需处理");
  assert.equal(prior.fixable, true);
  assert.match(prior.detail, /2 项.*断音/);
});
