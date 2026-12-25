import test from "node:test";
import assert from "node:assert/strict";
import {
  computeSelectionSummary,
  episodeClipCountForScope,
  formatEntitlementFeatureLabel,
  formatLeaseRemaining,
  formatPullBytes,
  formatPullSuccessToast,
  formatSecurityErrorHint,
  formatServerHost,
  MAX_MERGE_CLIPS,
  PRO_STYLE_PACK_CODES,
} from "../src/cloudPullModel.ts";

function makeEp(overrides = {}) {
  return {
    id: 1,
    episode_number: 1,
    title: "第1集",
    status: "ready",
    has_script: true,
    video_draft_count: 10,
    video_draft_selected_count: 4,
    video_draft_completed_count: 8,
    video_draft_downloadable_count: 4,
    ...overrides,
  };
}

test("episodeClipCountForScope respects selected vs prefer_selected", () => {
  const ep = makeEp({ video_draft_selected_count: 4, video_draft_completed_count: 8 });
  assert.equal(episodeClipCountForScope(ep, "selected"), 4);
  assert.equal(episodeClipCountForScope(ep, "prefer_selected"), 8);
});

test("computeSelectionSummary enforces 200 clip merge limit only in merge mode", () => {
  const eps = [
    makeEp({ id: 1, video_draft_completed_count: 120 }),
    makeEp({ id: 2, episode_number: 2, video_draft_completed_count: 100 }),
  ];
  const ids = new Set([1, 2]);
  const merged = computeSelectionSummary(eps, ids, "prefer_selected", "merge_single_track");
  assert.equal(merged.estimatedClips, 220);
  assert.equal(merged.exceedsMergeLimit, true);
  assert.equal(merged.canPull, false);
  assert.equal(MAX_MERGE_CLIPS, 200);

  const perEp = computeSelectionSummary(eps, ids, "prefer_selected", "per_episode");
  assert.equal(perEp.exceedsMergeLimit, false);
  assert.equal(perEp.canPull, true);
});

test("formatServerHost and toast formatting", () => {
  assert.equal(formatServerHost("https://tapxflow.com"), "tapxflow.com");
  assert.equal(formatServerHost("http://localhost:5011/"), "localhost:5011");
  assert.equal(formatPullBytes(512 * 1024), "512 KB");
  assert.equal(formatPullBytes(2.5 * 1024 * 1024), "2.5 MB");

  const toast = formatPullSuccessToast({
    opened: { project_path: "/a", project: {}, data: {} },
    created_projects: [
      { episode_id: 1, episode_number: 1, episode_title: "第1集", clip_count: 10, skipped_clip_count: 1, cached_clip_count: 3 },
      { episode_id: 2, episode_number: 2, episode_title: "第2集", clip_count: 8, skipped_clip_count: 0, cached_clip_count: 2 },
    ],
    skipped_episodes: [
      { episode_id: 3, episode_number: 3, episode_title: "第3集", clip_count: 0, skipped_clip_count: 5, cached_clip_count: 0 },
    ],
    total_clips: 18,
    total_skipped_clips: 1,
    total_cached_clips: 5,
  });
  assert.match(toast, /已拉取 2 集共 18 个片段/);
  assert.match(toast, /缓存命中 5/);
  assert.match(toast, /跳过缺镜 1/);
  assert.match(toast, /1 集暂无可用片段/);
});

test("formatLeaseRemaining handles unset, expired, minute, hour, and day windows", () => {
  const now = 1_800_000_000;
  assert.equal(formatLeaseRemaining(null, now), "未获取离线租约");
  assert.equal(formatLeaseRemaining(0, now), "未获取离线租约");
  assert.equal(formatLeaseRemaining(now - 10, now), "已过期，请联网续签");
  assert.equal(formatLeaseRemaining(now + 120, now), "剩余 2 分钟");
  assert.equal(formatLeaseRemaining(now + 3 * 3600 + 25 * 60, now), "剩余 3 小时 25 分钟");
  assert.equal(formatLeaseRemaining(now + 2 * 86400 + 5 * 3600, now), "剩余 2 天 5 小时");
});

test("formatEntitlementFeatureLabel maps known features and passes unknown through", () => {
  assert.equal(formatEntitlementFeatureLabel("export_clean_mp4"), "无水印高清导出");
  assert.equal(formatEntitlementFeatureLabel("export_jianying"), "剪映草稿导出");
  assert.equal(formatEntitlementFeatureLabel("style_pack_pro"), "高级样式包");
  assert.equal(formatEntitlementFeatureLabel("ai_cloud_polish"), "云端 AI 精剪与定调");
  assert.equal(formatEntitlementFeatureLabel("cli_mcp_access"), "CLI / MCP 自动化");
  assert.equal(formatEntitlementFeatureLabel("future_flag"), "future_flag");
  assert.equal(PRO_STYLE_PACK_CODES.length, 6);
});

test("formatSecurityErrorHint appends actionable guidance idempotently", () => {
  const upg = formatSecurityErrorHint("当前客户端版本过低，请更新至最新版本");
  assert.match(upg, /检查更新/);
  assert.equal(formatSecurityErrorHint(upg), upg);

  const cap = formatSecurityErrorHint("已达到最大桌面设备数上限（3 台）");
  assert.match(cap, /授权与设备/);
  assert.equal(formatSecurityErrorHint(cap), cap);

  const clk = formatSecurityErrorHint("请求时间超出允许窗口，请校准系统时间后重试");
  assert.match(clk, /自动校准日期与时间/);
  assert.equal(formatSecurityErrorHint(clk), clk);

  const ent = formatSecurityErrorHint("当前账号未开通该高级权益");
  assert.match(ent, /官网升级会员/);
  assert.equal(formatSecurityErrorHint(ent), ent);

  assert.equal(formatSecurityErrorHint("普通网络超时"), "普通网络超时");
});
