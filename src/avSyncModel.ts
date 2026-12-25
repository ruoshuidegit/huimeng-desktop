export interface ShotCheck {
  index: number;
  start_frame: number;
  end_frame: number;
  start_ms: number;
  end_ms: number;
  retimed: boolean;
  dialogue: boolean;
  video_matches: number;
  video_offset_frames: number | null;
  audio_matches: number;
  audio_offset_ms: number | null;
}

export type TriageTier = "major_reshoot" | "trimmable" | "minor_detail";

export const triageTierLabels: Record<TriageTier, string> = {
  major_reshoot: "大穿帮·转补拍",
  trimmable: "可剪修",
  minor_detail: "小细节",
};

export interface ShotIssue {
  kind: string;
  start_ms: number;
  end_ms: number;
  repairable: boolean;
  detail: string;
  triage_tier?: TriageTier;
}

export interface ShotAudit {
  fps: number;
  shots: ShotCheck[];
  issues: ShotIssue[];
  frames: number;
  reference_frames: number;
  matched_frames: number;
  windows: number;
  matched_windows: number;
  protected_windows: number;
  matched_protected: number;
  dialogue_spans: number;
  subtitle_count: number;
  from_plan: boolean;
  frame_repairs: number;
  audio_repairs: number;
  passed: boolean;
  can_repair: boolean;
}

export const issueNames: Record<string, string> = {
  duplicate_frame: "重帧", dropped_frame: "掉帧", ghost_frame: "跨镜重影",
  audio_gap: "断音", dialogue_damage: "对白受损", dialogue_conflict: "对白保护冲突",
  av_drift: "局部不同步", av_offset: "固定偏移", video_mismatch: "画面不符",
  audio_mismatch: "声音不符", weak_audio: "声音证据不足", weak_video: "画面证据不足",
  insufficient: "匹配不足", silent_mouth_suspect: "口型疑点",
  static_footstep_mismatch: "脚步错配", mono_phase_cancellation: "单声道反相",
  word_boundary_cut: "词内误切", word_boundary_tight: "切点余量偏紧",
};

export function classifyIssueTier(issue: ShotIssue): TriageTier {
  if (issue.triage_tier) return issue.triage_tier;
  if (["video_mismatch", "audio_mismatch", "ghost_frame", "dialogue_damage", "multi_face_anomaly"].includes(issue.kind)) {
    return "major_reshoot";
  }
  if (
    issue.repairable ||
    ["duplicate_frame", "dropped_frame", "audio_gap", "av_offset", "av_drift", "dialogue_conflict", "word_boundary_cut", "black_frame", "freeze_frame", "unexpected_black"].includes(issue.kind)
  ) {
    return "trimmable";
  }
  return "minor_detail";
}

export function summarizeIssueTriage(issues: ShotIssue[]) {
  let major_reshoot = 0;
  let trimmable = 0;
  let minor_detail = 0;
  for (const issue of issues) {
    const tier = classifyIssueTier(issue);
    if (tier === "major_reshoot") major_reshoot += 1;
    else if (tier === "trimmable") trimmable += 1;
    else minor_detail += 1;
  }
  return { major_reshoot, trimmable, minor_detail };
}

export function issuesAt(shot: ShotCheck, issues: ShotIssue[]) {
  return issues.filter(i => i.kind !== "av_offset" && i.start_ms < shot.end_ms &&
    shot.start_ms < Math.max(i.end_ms, i.start_ms + 1));
}

export function hasContentFix(audit?: ShotAudit | null) {
  return !!audit && (audit.frame_repairs > 0 || audit.audio_repairs > 0);
}

export function auditPassed(audit?: ShotAudit | null) {
  return !!audit && audit.passed && audit.shots.length > 0 && audit.issues.length === 0 &&
    audit.frames > 0 && audit.frames === audit.reference_frames && !hasContentFix(audit);
}

export interface SyncPoint {
  at_ms: number;
  audio_delay_ms: number | null;
  video_delay_ms: number | null;
  relative_ms: number | null;
  audio_confidence: number;
  video_confidence: number;
}

export interface SyncReport {
  status: "aligned" | "detected" | "corrected" | "uncertain" | "drift" | "mismatch";
  message: string;
  video_path: string;
  reference_kind: "project" | "file";
  offset_ms: number | null;
  residual_ms: number | null;
  confidence: number;
  valid_points: number;
  total_points: number;
  spread_ms: number | null;
  drift_ms: number | null;
  output_path: string | null;
  streams_verified: boolean;
  points: SyncPoint[];
  post_points?: SyncPoint[];
  audit?: ShotAudit | null;
  post_audit?: ShotAudit | null;
  video_reencoded?: boolean;
  audio_reencoded?: boolean;
}

export function validMovie(path: string) {
  return /^(?:\/|[a-z]:[\\/]|\\\\)/i.test(path) && /\.(?:mp4|mov)$/i.test(path);
}

export function isVerified(report: SyncReport) {
  if (report.audit && (!auditPassed(report.post_audit) ||
    report.audit.shots.length !== report.post_audit?.shots.length)) return false;
  const integrity = hasContentFix(report.audit)
    ? !!report.audit && report.audit.can_repair && report.video_reencoded === (report.audit.frame_repairs > 0)
      && report.audio_reencoded === (report.audit.audio_repairs > 0)
    : report.streams_verified === true;
  return report.status === "corrected" && integrity &&
    Number.isFinite(report.residual_ms) && !!report.output_path &&
    validMovie(report.output_path) && report.output_path !== report.video_path;
}

export function mayCalibrate(report: SyncReport) {
  if (report.audit && (!report.audit.can_repair || !report.audit.issues.length ||
      report.audit.issues.some(i => !i.repairable))) return false;
  if (hasContentFix(report.audit)) return report.status === "detected" && Number.isFinite(report.offset_ms);
  return report.status === "detected" && Number.isFinite(report.offset_ms) &&
    report.offset_ms !== 0 && report.valid_points > 0;
}

// 弹窗、工具栏与后台导出通知共用同一判定，不能仅凭导出成功显示质检通过。
export function checkSummary(report: SyncReport) {
  const passed = report.status === "aligned" && !report.output_path && !report.post_audit && auditPassed(report.audit);
  const verified = !!report.audit && isVerified(report);
  const fixable = !report.post_audit && mayCalibrate(report);
  const issues = report.post_audit?.issues.length ? report.post_audit.issues : report.audit?.issues ?? [];
  const count = issues.length;
  const label = passed ? "通过" : verified ? "已修复" : "需处理";
  const detail = passed ? `${report.audit!.shots.length} 镜，未发现问题`
    : verified ? (count ? count + " 项，复检通过" : "复检通过")
    : report.status === "corrected" ? "副本未通过核验"
    : report.post_audit ? "复检未通过" + (count ? " · " + count + " 项" : "")
    : count ? count + " 项 · " + (issueNames[issues[0].kind] || "请查看详情") + (count > 1 ? "等" : "")
    : report.status === "mismatch" ? "请核对参考片版本"
    : fixable ? "可修复" : "检测结果不足，请查看详情";
  return { label, detail, issues, passed, verified, fixable };
}

export function checkNotice(report: SyncReport) {
  const { label, passed, detail } = checkSummary(report);
  return passed ? `${report.audit!.shots.length} 镜质检通过` : "逐镜质检" + label + " · " + detail;
}

// 回执可能在一次导出期间被重复转发。完成后的同名新导出仍须重新检查。
export function enqueueRender(pending: string[], active: string, path: string) {
  if (!validMovie(path) || path === active || pending.includes(path)) return pending;
  return [...pending, path];
}

export function describeOffset(ms: number | null) {
  if (ms == null || !Number.isFinite(ms)) return "无法判定";
  const magnitude = Number(Math.abs(ms).toFixed(2));
  if (!magnitude) return "约 0 ms";
  return "声音" + (ms > 0 ? "晚" : "早") + " " + magnitude + " ms";
}

interface Watch {
  name: string;
  busy: () => boolean;
  find: () => Promise<string | null>;
  found: (path: string) => void;
  failed: (message: string) => void;
}

// 每次成功写入本机剪映草稿只启动一次。下一次查找要等上一次返回，停止后不消费迟到的结果。
export function watchExport({ name, busy, find, found, failed }: Watch) {
  const deadline = Date.now() + 30 * 60_000;
  let done = false;
  let path: string | null = null;
  let timer: ReturnType<typeof setTimeout>;
  function finish() {
    done = true;
    clearTimeout(timer);
  }
  function fail(message: string) {
    finish();
    failed(message);
  }
  const timeout = "30 分钟内未找到同名成片。可手动选择剪映导出的视频。";
  const schedule = () => { timer = setTimeout(check, Math.min(4000, Math.max(0, deadline - Date.now()))); };
  async function check() {
    if (done) return;
    if (Date.now() >= deadline) return fail(timeout);
    if (busy()) return schedule();
    try {
      // 原生端只交付一次。若结果到达时用户正在操作，保留这个候选，等空闲后再检测。
      if (!path) path = await find();
    } catch {
      if (!done) fail("未能继续查找本次剪映成片，请手动选择已导出的视频。");
      return;
    }
    if (done) return;
    if (Date.now() >= deadline) return fail(timeout);
    if (!path || busy()) return schedule();
    const stem = path.split(/[\\/]/).pop()?.replace(/\.(?:mp4|mov)$/i, "");
    if (!validMovie(path) || stem?.normalize("NFC") !== name.normalize("NFC")) {
      return fail("文件名与本次草稿不同，请手动选择剪映导出的成片。");
    }
    finish();
    found(path);
  }
  schedule();
  return finish;
}
