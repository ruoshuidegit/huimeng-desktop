import { useState } from "react";
import { auditPassed, classifyIssueTier, issuesAt, issueNames, describeOffset, checkSummary, hasContentFix, summarizeIssueTriage, triageTierLabels, type SyncPoint, type SyncReport, type ShotAudit, type ShotIssue } from "./avSyncModel";

export type Locate = (ms: number) => void;

function clock(ms: number) {
  return [Math.floor(ms / 60000), Math.floor(ms / 1000) % 60]
    .map(i => String(i).padStart(2, "0")).join(":") + "." + String(Math.round(ms) % 1000).padStart(3, "0");
}

function Time({ at, locate }: { at: number; locate?: Locate }) {
  if (!locate) return <span>{clock(at)}</span>;
  return <button type="button" className="hm-qc-locate" title="定位到工程时间线"
    onClick={() => locate(at)}>{clock(at)}</button>;
}

function Problems({ issues, fixed, locate }: { issues: ShotIssue[]; fixed: boolean; locate?: Locate }) {
  const [expanded, setExpanded] = useState(false);
  const count = expanded ? issues.length : 4;
  return <div className="hm-qc-problems">
    {issues.slice(0, count).map((i, index) => <div key={index}>
      <Time at={i.start_ms} locate={locate} />
      <strong>{issueNames[i.kind] || "需核对"}</strong>
      <span>{i.detail}</span><small>{fixed ? "已修复" : triageTierLabels[classifyIssueTier(i)]}</small>
    </div>)}
    {issues.length > 4 && <button type="button" className="hm-qc-locate"
      onClick={() => setExpanded(v => !v)}>{expanded ? "收起" : "查看全部 " + issues.length + " 项"}</button>}
  </div>;
}

export function ShotReport({ audit, after, locate, fixed }: {
  audit: ShotAudit; after?: ShotAudit | null; locate?: Locate; fixed: boolean;
}) {
  const [phase, setPhase] = useState<"before" | "after">(after ? "after" : "before");
  const [filter, setFilter] = useState("all");
  const [showShots, setShowShots] = useState(false);
  const view = phase === "after" && after ? after : audit;
  const shots = showShots ? view.shots.map(s => ({ ...s, issues: issuesAt(s, view.issues) })) : [];
  const filters = [
    ["all", "全部", shots.length],
    ["speed", "变速", shots.filter(s => s.retimed).length],
    ["voice", "对白", shots.filter(s => s.dialogue).length],
    ["issues", "局部异常", shots.filter(s => s.issues.length > 0).length],
  ] as const;
  const selected = shots.filter(s => filter === "all" || (filter === "speed" && s.retimed) ||
    (filter === "voice" && s.dialogue) || (filter === "issues" && s.issues.length > 0));
  return <div className="hm-qc">
    <div className="hm-av-line">
      <strong>{view.shots.length} 镜 · {view.frames} 帧</strong>
      {after && <div className="hm-av-tabs">
        <button type="button" aria-pressed={phase === "before"} onClick={() => { setPhase("before"); setFilter("all"); }}>
          初检 {audit.issues.length} 项
        </button>
        <button type="button" aria-pressed={phase === "after"} onClick={() => { setPhase("after"); setFilter("all"); }}>
          复检 {auditPassed(after) ? "通过" : "待核对"}
        </button>
      </div>}
    </div>
    <div className="hm-qc-summary">
      <span>画面匹配 <b>{view.matched_frames}</b> 帧</span>
      <span>声音匹配 <b>{view.matched_windows}/{view.windows}</b> 窗</span>
      {view.subtitle_count > 0 && <span>字幕 <b>{view.subtitle_count}</b> 条</span>}
      {view.issues.length > 0 && (() => {
        const tri = summarizeIssueTriage(view.issues);
        return <>
          {tri.major_reshoot > 0 && <span>{triageTierLabels.major_reshoot} <b>{tri.major_reshoot}</b></span>}
          {tri.trimmable > 0 && <span>{triageTierLabels.trimmable} <b>{tri.trimmable}</b></span>}
          {tri.minor_detail > 0 && <span>{triageTierLabels.minor_detail} <b>{tri.minor_detail}</b></span>}
        </>;
      })()}
    </div>
    {view.issues.length > 0 && <Problems issues={view.issues} locate={locate} fixed={fixed && view === audit} />}
    <details className="hm-av-points hm-qc-details" onToggle={e => setShowShots(e.currentTarget.open)}>
      <summary>查看逐镜结果 · {view.from_plan ? "精剪时间线" : "参考画面分镜"}</summary>
      {showShots && <><div className="hm-av-tabs">
        {filters.map(([id,label,count]) => <button type="button" key={id}
          aria-pressed={filter === id} onClick={() => setFilter(id)}>{label} {count}</button>)}
      </div>
      <p>按参考片核对画面和音轨，正值表示声音滞后，横线表示证据不足。{locate && "点击时间可回到工程。"}</p>
      <div className="hm-qc-table">
        <table><thead><tr><th>镜号</th><th>起点</th><th>内容</th><th>画面差</th><th>音画差</th><th>局部检查</th></tr></thead>
          <tbody>{selected.map(s => {
            const relative = s.audio_offset_ms == null || s.video_offset_frames == null ? null
              : s.audio_offset_ms - s.video_offset_frames * 1000 / view.fps;
            return <tr key={s.index}>
              <td>{s.index}</td>
              <td><Time at={s.start_ms} locate={locate} /></td>
              <td>{[s.retimed && "变速", s.dialogue && "对白"].filter(Boolean).join(" · ") || "画面"}</td>
              <td title={s.video_matches + " 个画面匹配"}>{s.video_offset_frames == null ? "—" : s.video_offset_frames + " 帧"}</td>
              <td title={s.audio_matches + " 个声音匹配"}>{relative == null ? "—" : Number(relative.toFixed(2)) + " ms"}</td>
              <td>{s.issues.length > 0 ? [...new Set(s.issues.map(i => issueNames[i.kind] || "需核对"))].join("、")
                : relative == null ? "证据不足" : "未见异常"}</td>
            </tr>;
          })}</tbody>
        </table>
        {selected.length === 0 && <p>此分类没有对应镜头。</p>}
      </div></>}
    </details>
  </div>;
}

const percent = (v: number) => Number.isFinite(v) ? Math.round(v * 100) + "%" : "—";
const milliseconds = (v: number | null) => v != null && Number.isFinite(v) ? Number(v.toFixed(2)) + " ms" : "—";

function PointTable({ title, points, locate }: { title: string; points: SyncPoint[]; locate?: Locate }) {
  if (!points.length) return null;
  return <details className="hm-av-points">
    <summary>{title} · {points.length} 个采样点</summary>
    <div className="hm-qc-table"><table>
      <thead><tr><th>时间</th><th>音频延时</th><th>画面延时</th><th>相对偏移</th><th>置信度（音 / 画）</th></tr></thead>
      <tbody>{points.map((point, i) => <tr key={i}>
        <td><Time at={point.at_ms} locate={locate} /></td><td>{milliseconds(point.audio_delay_ms)}</td>
        <td>{milliseconds(point.video_delay_ms)}</td><td>{describeOffset(point.relative_ms)}</td>
        <td>{percent(point.audio_confidence)} / {percent(point.video_confidence)}</td>
      </tr>)}</tbody>
    </table></div>
  </details>;
}

export default function SyncDetails({ report, locate }: { report: SyncReport; locate?: Locate }) {
  const { verified, fixable } = checkSummary(report);
  const direction = (report.offset_ms ?? 0) > 0 ? "提前" : "延后";
  return <section className="hm-av-inspection">
    <div className="hm-av-line">
      <strong>音画同步</strong>
      <span>置信度 {percent(report.confidence)} · 有效采样 {report.valid_points}/{report.total_points}</span>
    </div>
    <div className="hm-av-metrics">
      <div><small>全片固定偏移</small><b>{describeOffset(report.offset_ms)}</b></div>
      <div><small title="90% 的有效采样点与固定偏移的差值不超过此数">局部波动（P90）</small><b>{milliseconds(report.spread_ms)}</b></div>
      <div><small title="末段与首段的偏移中位数之差">首尾偏移差</small><b>{milliseconds(report.drift_ms)}</b></div>
      <div><small>复检固定偏移</small><b>{report.residual_ms == null ? "—" : describeOffset(report.residual_ms)}</b></div>
    </div>
    {report.status === "corrected" && !verified
      ? <p>副本的音视频流或同步状态未能确认。请保留原文件并重新检测。</p>
      : <p>{report.message}</p>}
    {fixable && !hasContentFix(report.audit) && <p>建议将声音{direction} {milliseconds(Math.abs(report.offset_ms!))}。确认后会再次检测并按实际结果处理。</p>}
    {verified && <p>{report.video_reencoded ? "已重编码视频轨" : "视频轨原码流"} · {report.audio_reencoded ? "已将修补后的音轨编码为 ALAC" : "音轨原码流"}</p>}
    {report.status === "drift" && <p>无法用一次固定平移修复，请检查两版视频的帧率、变速与剪辑位置。</p>}
    {!report.audit && report.status === "uncertain" && <p>请选用音轨清楚、画面有变化的同版参考视频重试。</p>}
    {report.status === "mismatch" && <p>请检查片头片尾、剪辑顺序和时长，换用相同剪辑版本再检测。</p>}
    <small className="hm-av-path">原片 · {report.video_path}</small>
    {verified && report.output_path && <small className="hm-av-path">副本 · {report.output_path}</small>}
    {report.audit && <ShotReport audit={report.audit} after={report.post_audit} locate={locate} fixed={verified} />}
    <PointTable title="查看逐点检测" points={report.points} locate={locate} />
    {report.post_points && <PointTable title="查看逐点复检" points={report.post_points} locate={locate} />}
  </section>;
}

