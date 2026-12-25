import type { TrackClip } from "./LocalEditor";

type PlaybackRun = { first: TrackClip; next?: TrackClip; slot: number };

// WebKit 按播放器记录用户操作。切镜、空隙结束或元数据到达时，首次播放可能已离开点击上下文。
export function primeDeferredVideo(video: HTMLVideoElement | null) {
  if (!video || !video.paused || video.error) return;
  const muted = video.muted;
  video.muted = true;
  const pending = video.play();
  video.pause();
  video.muted = muted;
  void pending.catch((err) => {
    // 同步暂停可能中断尚未完成的 play；实际播放时仍由主播放器处理失败。
    if (err?.name !== "AbortError") console.warn("预览播放器准备失败", err?.name);
  });
}

export function playbackError(err: unknown, action: "播放" | "试听") {
  if (err instanceof Error && err.name === "NotAllowedError") {
    return `系统阻止了自动${action}，请点击「${action}」重试`;
  }
  return `无法${action}当前片段，请检查素材后重试`;
}

// 同一源文件连续分割或变速时可以复用解码器。仅容许源时间换算引入的毫秒舍入差。
export function playbackRuns(clips: TrackClip[]): PlaybackRun[] {
  const byClip: PlaybackRun[] = [];
  for (const [i, clip] of clips.entries()) {
    const prev = clips[i - 1];
    const continuous = prev && prev.media_id === clip.media_id &&
      prev.start_ms + prev.duration_ms === clip.start_ms &&
      Math.abs(prev.source_in_ms + prev.duration_ms * prev.speed - clip.source_in_ms) <= 1;
    if (continuous) {
      byClip.push(byClip[i - 1]);
    } else {
      if (prev) byClip[i - 1].next = clip;
      byClip.push({ first: clip, slot: prev ? 1 - byClip[i - 1].slot : 0 });
    }
  }
  return byClip;
}

// 预载与实际播放共用源时间换算。自动连续过切点时保留已解码的进度，手动定位仍精确跳转。
export function positionVideo(
  video: HTMLVideoElement, clip: TrackClip, timelineMs: number, continuous = false, tolerance = 0.0005,
) {
  const speed = Math.min(4, Math.max(0.25, clip.speed));
  if (video.playbackRate !== speed) video.playbackRate = speed;
  if (continuous) return;
  const offset = Math.max(0, Math.min(clip.duration_ms, timelineMs - clip.start_ms));
  const source = (clip.source_in_ms + offset * clip.speed) / 1000;
  const target = Math.min(Math.max(0, source), video.duration || Infinity);
  if (Math.abs(video.currentTime - target) > tolerance) video.currentTime = target;
}
