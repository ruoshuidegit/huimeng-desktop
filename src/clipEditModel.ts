export const ASPECT_RATIOS = ["16:9", "9:16", "1:1", "3:4", "4:3", "21:9"] as const;
export type AspectRatio = (typeof ASPECT_RATIOS)[number];

export interface AspectDimensions {
  width: number;
  height: number;
  platformSafeZone: "short_drama_vertical" | "standard";
}

function toEven(value: number): number {
  return Math.max(2, Math.round(value / 2) * 2);
}

/**
 * 根据目标画幅比例和当前工程长边计算偶数像素宽高及默认安全区。
 */
export function computeAspectDimensions(
  ratio: string,
  currentWidth: number,
  currentHeight: number,
): AspectDimensions {
  const parts = ratio.split(":");
  const rw = Number(parts[0]) || 16;
  const rh = Number(parts[1]) || 9;
  const longEdge = Math.max(480, currentWidth, currentHeight);
  let width: number;
  let height: number;
  if (rw >= rh) {
    width = toEven(longEdge);
    height = toEven((longEdge * rh) / rw);
  } else {
    height = toEven(longEdge);
    width = toEven((longEdge * rw) / rh);
  }
  return {
    width,
    height,
    platformSafeZone: rw < rh ? "short_drama_vertical" : "standard",
  };
}

/**
 * 生成预览视频的 CSS 变换（与 Rust render.rs 的 hflip / transpose 顺序一致）。
 */
export function buildClipTransformCss(
  flipHorizontal?: boolean,
  rotation?: number,
): string | undefined {
  const parts: string[] = [];
  const rot = ((rotation ?? 0) % 360 + 360) % 360;
  if (rot === 90 || rot === 180 || rot === 270) {
    parts.push(`rotate(${rot}deg)`);
  }
  if (flipHorizontal) {
    parts.push("scaleX(-1)");
  }
  return parts.length ? parts.join(" ") : undefined;
}

/**
 * 利用本地预提取 waveform_peaks 在播放时估算 0..1 实时电平（零跨域、无额外 WebAudio 节点）。
 */
export function estimateVuLevel(
  peaks: readonly number[] | undefined,
  assetDurationMs: number,
  sourceInMs: number,
  speed: number,
  elapsedInClipMs: number,
  gain: number,
  muted: boolean,
  playing: boolean,
): number {
  if (!playing || muted || gain <= 0.001 || !peaks?.length || assetDurationMs <= 0) {
    return 0;
  }
  const sourcePosMs = sourceInMs + Math.max(0, elapsedInClipMs) * Math.max(0.1, speed || 1);
  const ratio = Math.max(0, Math.min(0.9999, sourcePosMs / assetDurationMs));
  const idx = Math.floor(ratio * peaks.length);
  const raw = Math.abs(peaks[idx] ?? 0);
  return Math.max(0, Math.min(1, raw * Math.min(2, gain)));
}

export interface SmartSplitCandidate {
  id: string;
  timeMs: number;
  label: string;
  source: "shot" | "story" | "marker";
}

export function buildSmartSplitCandidates(
  clip: { start_ms: number; duration_ms: number },
  shots: ReadonlyArray<{ start_ms: number; end_ms?: number }> | undefined,
  scoreCues: ReadonlyArray<{ start_ms: number; title: string }> | undefined,
  markers: ReadonlyArray<{ at_ms: number; label: string }> | undefined,
): SmartSplitCandidate[] {
  const minMs = clip.start_ms + 250;
  const maxMs = clip.start_ms + clip.duration_ms - 250;
  if (maxMs <= minMs) return [];

  const buckets = new Map<number, SmartSplitCandidate>();
  const add = (timeMs: number, label: string, source: SmartSplitCandidate["source"]) => {
    const t = Math.round(timeMs);
    if (t < minMs || t > maxMs) return;
    // 180ms 窗口内去重，优先保留剧情划分与标记
    for (const existing of buckets.values()) {
      if (Math.abs(existing.timeMs - t) <= 180) {
        if (existing.source === "shot" && source !== "shot") {
          buckets.delete(existing.timeMs);
          break;
        }
        return;
      }
    }
    buckets.set(t, { id: `${source}:${t}`, timeMs: t, label, source });
  };

  for (const cue of scoreCues ?? []) {
    add(cue.start_ms, `剧情 · ${cue.title}`, "story");
  }
  for (const mk of markers ?? []) {
    add(mk.at_ms, `标记 · ${mk.label}`, "marker");
  }
  for (const sh of shots ?? []) {
    add(sh.start_ms, "镜头切点", "shot");
  }
  return Array.from(buckets.values()).sort((a, b) => a.timeMs - b.timeMs);
}

/**
 * 计算拖拽视频片段松手时的目标插入索引（0..clips.length-1）。
 */
export function computeReorderIndex(
  clips: ReadonlyArray<{ clip_id: string; start_ms: number; duration_ms: number }>,
  dragClipId: string,
  pointerXInTrack: number,
  pxPerMs: number,
): number {
  const fromIdx = clips.findIndex((c) => c.clip_id === dragClipId);
  if (fromIdx < 0 || clips.length <= 1 || pxPerMs <= 0) return fromIdx;
  const targetMs = Math.max(0, pointerXInTrack / pxPerMs);
  for (let i = 0; i < clips.length; i++) {
    const midMs = clips[i].start_ms + clips[i].duration_ms / 2;
    if (targetMs < midMs) {
      return i > fromIdx ? i - 1 : i;
    }
  }
  return clips.length - 1;
}
