import { useRef, useState } from "react";
import { Icon } from "./EditorIcon";
import {
  moveCueBoundary,
  SCORE_ACTION_LABELS,
  type ScoreCue,
} from "./scorePlanModel";
import "./ScoreRail.css";

interface ScoreRailProps {
  cues: ScoreCue[];
  totalDurationMs: number;
  trackCanvasWidth: number;
  selectedIndex: number | null;
  busy: boolean;
  onSelectCue: (index: number, seekMs: number) => void;
  onCommitCues: (nextCues: ScoreCue[]) => void;
}

export function ScoreRail({
  cues,
  totalDurationMs,
  trackCanvasWidth,
  selectedIndex,
  busy,
  onSelectCue,
  onCommitCues,
}: ScoreRailProps) {
  const [dragCues, setDragCues] = useState<ScoreCue[] | null>(null);
  const [dragIndex, setDragIndex] = useState<number | null>(null);
  const startRef = useRef<{ x: number; index: number; baseMs: number; baseCues: ScoreCue[] } | null>(null);

  if (!cues.length || totalDurationMs <= 0) return null;
  const activeCues = dragCues ?? cues;
  const pxPerMs = trackCanvasWidth / totalDurationMs;

  function beginEdgeDrag(e: React.PointerEvent<HTMLSpanElement>, idx: number) {
    if (busy) return;
    const left = cues[idx - 1];
    const right = cues[idx];
    if (!left || !right || left.locked || right.locked || left.end_ms !== right.start_ms) return;
    e.stopPropagation();
    e.preventDefault();
    const el = e.currentTarget;
    el.setPointerCapture(e.pointerId);
    startRef.current = { x: e.clientX, index: idx, baseMs: right.start_ms, baseCues: cues };
    setDragIndex(idx);
    setDragCues(cues);

    const onMove = (move: PointerEvent) => {
      const origin = startRef.current;
      if (!origin) return;
      const nextMs = origin.baseMs + (move.clientX - origin.x) / Math.max(0.0001, pxPerMs);
      const updated = moveCueBoundary(origin.baseCues, origin.index, nextMs);
      setDragCues(updated);
    };

    const finish = (commit: boolean) => {
      el.removeEventListener("pointermove", onMove);
      el.removeEventListener("pointerup", onUp);
      el.removeEventListener("pointercancel", onCancel);
      el.removeEventListener("lostpointercapture", onLost);
      const origin = startRef.current;
      startRef.current = null;
      setDragIndex(null);
      setDragCues((current) => {
        if (commit && origin && current && current !== origin.baseCues) {
          onCommitCues(current);
        }
        return null;
      });
    };

    const onUp = () => finish(true);
    const onCancel = () => finish(false);
    const onLost = () => finish(true);
    el.addEventListener("pointermove", onMove);
    el.addEventListener("pointerup", onUp);
    el.addEventListener("pointercancel", onCancel);
    el.addEventListener("lostpointercapture", onLost);
  }

  return (
    <>
      <div
        className="hm-lane hm-lane-score"
        data-testid="hm-score-rail"
        onClick={(e) => e.stopPropagation()}
      >
        {activeCues.map((cue, idx) => {
          const prev = activeCues[idx - 1];
          const canDragEdge =
            !busy &&
            Boolean(prev) &&
            !prev.locked &&
            !cue.locked &&
            prev.end_ms === cue.start_ms;
          const leftPx = cue.start_ms * pxPerMs;
          const widthPx = Math.max(4, (cue.end_ms - cue.start_ms) * pxPerMs);
          const actionText = SCORE_ACTION_LABELS[cue.action] ?? cue.action;
          return (
            <div
              key={`${idx}-${cue.start_ms}`}
              className={`hm-score-cue is-${cue.action}${selectedIndex === idx ? " is-selected" : ""}`}
              style={{ left: `${leftPx}px`, width: `${widthPx}px` }}
            >
              <button
                type="button"
                aria-pressed={selectedIndex === idx}
                title={`${cue.title} · ${actionText} (${(cue.start_ms / 1000).toFixed(1)}s–${(cue.end_ms / 1000).toFixed(1)}s)`}
                onClick={() => onSelectCue(idx, cue.start_ms)}
              >
                {cue.locked && <Icon name="lock" size={11} />}
                <span className="hm-ellipsis">
                  {cue.title} · {actionText}
                </span>
              </button>
              {canDragEdge && (
                <span
                  role="separator"
                  aria-label={`调整 ${cue.title} 起始边界`}
                  className={`hm-score-cue__edge${dragIndex === idx ? " is-dragging" : ""}`}
                  onPointerDown={(e) => beginEdgeDrag(e, idx)}
                />
              )}
            </div>
          );
        })}
      </div>

      <div
        className="hm-lane hm-lane-story"
        data-testid="hm-story-rail"
        onClick={(e) => e.stopPropagation()}
      >
        {activeCues.map((cue, idx) => {
          const spanSec = ((cue.end_ms - cue.start_ms) / 1000).toFixed(1);
          return (
            <button
              type="button"
              key={`story-${idx}-${cue.start_ms}`}
              className={`hm-story-seg is-tone-${idx % 6}${selectedIndex === idx ? " is-selected" : ""}`}
              style={{
                left: `${cue.start_ms * pxPerMs}px`,
                width: `${Math.max(4, (cue.end_ms - cue.start_ms) * pxPerMs)}px`,
              }}
              title={`${cue.title} · ${spanSec}s${cue.reason ? ` · ${cue.reason}` : ""}`}
              onClick={() => onSelectCue(idx, cue.start_ms)}
            >
              <span className="hm-story-seg__title">{cue.title}</span>
              <span className="hm-story-seg__dur">{spanSec}s</span>
            </button>
          );
        })}
      </div>
    </>
  );
}
