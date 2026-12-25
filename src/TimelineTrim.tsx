import { useEffect, useRef, useState, type PointerEvent as ReactPointerEvent, type RefObject } from "react";
import type { TrackClip } from "./LocalEditor";
import { formatClock } from "./editorTools";

export type TrimClip = Pick<TrackClip, "clip_id" | "start_ms" | "duration_ms" | "source_in_ms" | "speed">;
type Kind = "video" | "audio";
type Edge = "left" | "right";
export interface TrimTarget {
  kind: Kind;
  clip: TrimClip;
  sourceDuration: number;
  fps: number;
  timelineEnd: number;
  previousEnd?: number;
  nextStart?: number;
  projectId: string;
  revision: number;
}

export interface Trim extends TrimTarget {
  edge: Edge;
  start: number;
  source: number;
  duration: number;
  snap: number | null;
  limit: boolean;
}

export const minDuration = (kind: Kind) => kind === "video" ? 100 : 40;
export function maxDuration({ clip, sourceDuration, kind, timelineEnd, nextStart }: TrimTarget) {
  const remaining = sourceDuration - clip.source_in_ms;
  const speed = Math.max(0.1, clip.speed);
  const available = sourceDuration <= 0 ? clip.duration_ms : kind === "video"
    ? Math.ceil((remaining + 0.5) / speed) - 1 : Math.floor(remaining / speed);
  const ceiling = kind === "audio" ? timelineEnd : nextStart ?? Infinity;
  return Math.min(available, Math.max(0, ceiling - clip.start_ms));
}

// 所有坐标以按下时的比例计算；左手柄固定出点，右手柄固定入点。
export function trimAt(target: TrimTarget, edge: Edge, rawDelta: number, magnets: number[] = [], threshold = 0): Trim {
  const { clip, kind, fps } = target;
  const speed = Math.max(0.1, clip.speed);
  const min = minDuration(kind);
  const left = edge === "left";
  const origin = clip.start_ms + (left ? 0 : clip.duration_ms);
  const sourceOut = clip.source_in_ms + Math.round(clip.duration_ms * speed);
  const headroom = kind === "video"
    ? Math.max(0, Math.ceil((sourceOut + 0.5) / speed) - 1 - clip.duration_ms)
    : Math.floor(clip.source_in_ms / speed);
  const lo = left ? -Math.min(headroom, Math.max(0, clip.start_ms - (target.previousEnd ?? 0)))
    : min - clip.duration_ms;
  const hi = left ? clip.duration_ms - min : Math.max(0, maxDuration(target) - clip.duration_ms);
  // 磁吸不能吸住自身的旧切点，也不能把指示线画到源素材之外。
  const frame = kind === "video" && fps > 0 ? 1000 / fps : 1;
  let delta = Math.round(Math.round(rawDelta / frame) * frame);
  let distance = threshold;
  let snap: number | null = null;
  for (const m of magnets) {
    const d = m - origin;
    if (!threshold || !d || d < lo || d > hi || Math.sign(d) !== Math.sign(rawDelta)) continue;
    const gap = Math.abs(rawDelta - d);
    if (gap <= distance && gap < Math.abs(rawDelta)) {
      distance = gap;
      delta = d;
      snap = m;
    }
  }
  const bounded = Math.max(lo, Math.min(hi, delta));
  const duration = clip.duration_ms + (left ? -bounded : bounded);
  // 和保存端共用“源出点 - 新素材跨度”，避免变速片段来回拖动时累计舍入误差。
  const source = !left ? clip.source_in_ms : kind === "video"
    ? sourceOut - Math.round(duration * speed)
    : Math.max(0, Math.round(clip.source_in_ms + bounded * speed));
  return { ...target, edge, start: clip.start_ms + (left ? bounded : 0), source, duration,
    snap, limit: delta !== bounded };
}

export function videoPosition(c: TrackClip, drag: Trim | null) {
  if (drag?.kind !== "video") return c;
  if (drag.clip.clip_id === c.clip_id) {
    return { ...c, start_ms: drag.start, source_in_ms: drag.source, duration_ms: drag.duration };
  }
  return c;
}

// 主轨按时间排序。空隙属于时间轴，不属于下一个片段，也不能回退到最后一个镜头。
export function videoGaps(clips: TrackClip[], drag: Trim | null) {
  const gaps: { start: number; end: number }[] = [];
  let end = 0;
  for (const original of clips) {
    const clip = videoPosition(original, drag);
    if (clip.start_ms > end) gaps.push({ start: end, end: clip.start_ms });
    end = clip.start_ms + clip.duration_ms;
  }
  return gaps;
}

export function useTrimGesture({ scroll, msPerPixel, targets, snap, revision, projectId, cancelPlayback, onCommit }: {
  scroll: RefObject<HTMLDivElement | null>;
  msPerPixel: number;
  targets: number[];
  snap: boolean;
  revision?: number;
  projectId?: string;
  cancelPlayback: () => void;
  onCommit: (value: Trim) => Promise<void>;
}) {
  const [preview, setTrim] = useState<Trim | null>(null);
  const trim = preview && preview.projectId === projectId && preview.revision === revision ? preview : null;
  const stop = useRef<(() => void) | null>(null);
  useEffect(() => {
    const cancel = () => stop.current?.();
    const key = (e: KeyboardEvent) => {
      if (e.key === "Escape" && stop.current) {
        e.preventDefault();
        cancel();
      }
    };
    window.addEventListener("keydown", key, true);
    window.addEventListener("blur", cancel);
    window.addEventListener("resize", cancel);
    return () => {
      cancel();
      window.removeEventListener("keydown", key, true);
      window.removeEventListener("blur", cancel);
      window.removeEventListener("resize", cancel);
    };
  }, [revision, projectId]);

  function begin(e: ReactPointerEvent<HTMLElement>, target: TrimTarget, edge: Edge) {
    if (trim || target.clip.duration_ms < minDuration(target.kind) || !e.isPrimary || e.button !== 0 || stop.current || !scroll.current || msPerPixel <= 0) return;
    e.preventDefault();
    e.stopPropagation();
    const node = e.currentTarget;
    const port = scroll.current;
    const { pointerId, clientX } = e;
    const x = clientX + port.scrollLeft;
    const controller = new AbortController();
    const options = { signal: controller.signal };
    let raf = 0;
    let last = e.nativeEvent;
    let moved = false;

    const calculate = (event: PointerEvent) => trimAt(target, edge,
      (event.clientX + port.scrollLeft - x) * msPerPixel,
      targets, snap && !event.altKey ? Math.min(220, msPerPixel * 6) : 0);

    function release() {
      controller.abort();
      cancelAnimationFrame(raf);
      if (node.hasPointerCapture(pointerId)) node.releasePointerCapture(pointerId);
      stop.current = null;
    }
    function cancel() {
      release();
      setTrim(null);
    }
    function paint() {
      raf = 0;
      const bounds = port.getBoundingClientRect();
      const dx = last.clientX < bounds.left + 20 ? last.clientX - bounds.left - 20 :
        last.clientX > bounds.right - 20 ? last.clientX - bounds.right + 20 : 0;
      const before = port.scrollLeft;
      // 从可视区边缘向内拖时，不应被反向自动滚动拉走。
      if (dx && Math.sign(dx) === Math.sign(last.clientX - clientX) && !calculate(last).limit) {
        port.scrollLeft += Math.sign(dx) * Math.min(14, Math.ceil(Math.abs(dx) / 3));
      }
      setTrim(calculate(last));
      if (before !== port.scrollLeft) raf = requestAnimationFrame(paint);
    }
    stop.current = cancel;
    node.setPointerCapture(pointerId);
    cancelPlayback();
    setTrim(trimAt(target, edge, 0));
    window.addEventListener("pointermove", (event) => {
      if (event.pointerId !== pointerId) return;
      if (!moved && Math.abs(event.clientX - clientX) < 2) return;
      last = event;
      moved = true;
      if (!raf) raf = requestAnimationFrame(paint);
    }, options);
    window.addEventListener("pointerup", (event) => {
      if (event.pointerId !== pointerId) return;
      // 抬起可能早于最后一次 RAF；在同一位置松开 Alt 不能导致二次吸附。
      const done = calculate(moved && event.clientX === last.clientX ? last : event);
      if ((!moved && Math.abs(event.clientX - clientX) < 2) || done.duration === target.clip.duration_ms) {
        cancel();
        return;
      }
      release();
      // 释放指针不等于撤销预览。持有最终几何，直到对应版本的工程写入完成。
      setTrim(done);
      void onCommit(done).finally(() => setTrim((current) => current === done ? null : current));
    }, options);
    const interrupted = (event: PointerEvent) => { if (event.pointerId === pointerId) cancel(); };
    window.addEventListener("pointercancel", interrupted, options);
    node.addEventListener("lostpointercapture", interrupted, options);
  }
  return { trim, begin };
}

export function TrimHandles({ target, begin }: {
  target: TrimTarget;
  begin: ReturnType<typeof useTrimGesture>["begin"];
}) {
  return <>{(["left", "right"] as const).map((edge) => (
    <div key={edge} className={"hm-trim-handle is-" + edge}
      title={(edge === "left" ? "修剪左侧，固定出点" : "修剪右侧，固定入点") + " · Alt 取消吸附 · Esc 放弃"}
      onClick={(e) => e.stopPropagation()} onDoubleClick={(e) => e.stopPropagation()}
      onPointerDown={(e) => begin(e, target, edge)} />
  ))}</>;
}

export function EdgePreview({ url, drag }: { url: string; drag: Trim }) {
  const ref = useRef<HTMLVideoElement>(null);
  const at = drag.source + (drag.edge === "right" ? Math.max(0, drag.duration - 1000 / Math.max(1, drag.fps)) * drag.clip.speed : 0);
  useEffect(() => {
    const el = ref.current;
    if (!el) return;
    const seek = () => { el.currentTime = Math.max(0.001, at / 1000); };
    if (el.readyState >= 1) seek();
    else el.addEventListener("loadedmetadata", seek, { once: true });
    return () => el.removeEventListener("loadedmetadata", seek);
  }, [at, url]);
  return <div className="hm-edge-preview">
    <video ref={ref} preload="auto" src={url} muted playsInline />
    <span>{drag.edge === "left" ? "入点" : "出点"} · {formatClock(at)}</span>
  </div>;
}

export function TrimInspector({ target, commit, disabled }: {
  target: TrimTarget; commit: (trim: Trim) => void; disabled: boolean;
}) {
  const [entry, setEntry] = useState(String(target.clip.duration_ms / 1000));
  const lo = minDuration(target.kind);
  const hi = maxDuration(target);
  const value = Math.round(Number(entry) * 1000);
  const valid = value >= lo && value <= hi;
  return <div className="hm-precise-trim">
    <label className="hm-field">时长（秒）
      <input type="number" min={lo/1000} max={hi/1000} step="0.001" value={entry} disabled={disabled}
        onChange={(e) => setEntry(e.target.value)} />
    </label>
    <button type="button" className="hm-btn hm-btn-sm" disabled={!valid || disabled || value === target.clip.duration_ms}
      onClick={() => commit({ ...trimAt(target, "right", 0), duration: value })}>应用时长</button>
    <small className={valid ? "" : "hs-warning"}>固定入点 · 最长 {(hi/1000).toFixed(3)} 秒</small>
  </div>;
}
