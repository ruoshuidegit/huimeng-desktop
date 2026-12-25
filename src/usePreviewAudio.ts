import { useCallback, useLayoutEffect, useRef } from "react";
import { invoke } from "@tauri-apps/api/core";
import type { EditorBootstrap, ProjectFile } from "./LocalEditor";
import { buildMediaUrl, registerMediaHandle } from "./editorTools";

// 连续原声只在开始播放时接管时钟。缓存未就绪或加载失败时仍能用原视频直接播放。
export function usePreviewAudio(project: ProjectFile | null, bootstrap: EditorBootstrap | null, enabled: boolean) {
  const prepared = useRef<HTMLAudioElement | null>(null);
  const clock = useRef<HTMLAudioElement | null>(null);
  const projectId = project?.project_id;
  const expectedRevision = project?.revision;
  useLayoutEffect(() => {
    if (!enabled || !projectId || !bootstrap) return;
    let disposed = false;
    const timer = window.setTimeout(() => {
      void invoke<string | null>("editor_preview_audio", { projectId, expectedRevision }).then(async (path) => {
        if (disposed || !path) return;
        const handle = await invoke<string | null>("editor_register_media_handle", { path }).catch(() => null);
        if (disposed) return;
        registerMediaHandle(path, handle);
        const audio = new Audio();
        prepared.current = audio;
        audio.preload = "auto";
        audio.onerror = () => {
          if (clock.current === audio) clock.current = null;
          prepared.current = null;
          console.warn("连续原声加载失败，使用素材原声");
        };
        audio.src = buildMediaUrl(bootstrap.media_base_url, bootstrap.media_token, path);
      }).catch(() => {
        if (!disposed) console.warn("连续原声暂不可用，使用素材原声");
      });
    }, 100);
    return () => {
      disposed = true;
      window.clearTimeout(timer);
      const audio = prepared.current;
      prepared.current = null;
      clock.current = null;
      if (audio) {
        audio.onerror = null;
        audio.pause();
        audio.removeAttribute("src");
        audio.load();
      }
    };
  }, [enabled, projectId, expectedRevision, bootstrap]);

  const startOriginal = useCallback((atMs: number) => {
    const audio = prepared.current;
    if (!audio || audio.readyState < 2) return;
    clock.current = audio;
    if (Math.abs(audio.currentTime * 1000 - atMs) > 1) audio.currentTime = atMs / 1000;
    void audio.play().catch(() => {
      if (clock.current !== audio || !audio.paused) return;
      clock.current = null;
      console.warn("连续原声播放失败，使用素材原声");
    });
  }, []);

  return { clock, startOriginal };
}
