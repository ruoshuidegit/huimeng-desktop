import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { Icon } from "./EditorIcon";
import { buildMediaUrl, formatClock, publicErr, registerMediaHandle } from "./editorTools";
import type { EditorActionResult } from "./LocalEditor";
import "./SoundLibraryDrawer.css";

export interface CloudSoundLibraryItem {
  id: string;
  kind: "bgm" | "sfx" | string;
  title: string;
  title_en: string;
  category: string;
  tags: string[];
  bpm?: number | null;
  duration_ms: number;
  file_size: number;
  filename: string;
  sha256: string;
  license: string;
  author: string;
  attribution: string;
  preview_url: string;
}

interface CloudSoundLibraryResponse {
  items: CloudSoundLibraryItem[];
  total: number;
  categories: string[];
}

interface CloudSoundPreviewResult {
  sound_id: string;
  path: string;
  media_handle?: string | null;
}

interface SoundLibraryDrawerProps {
  mediaBaseUrl?: string;
  mediaToken?: string;
  playheadMs: number;
  disabled: boolean;
  hasProject: boolean;
  onImportComplete: (res: EditorActionResult, message: string) => void;
  onOpenCloudLogin: () => void;
  onError: (msg: string) => void;
}

export function SoundLibraryDrawer({
  mediaBaseUrl,
  mediaToken,
  playheadMs,
  disabled,
  hasProject,
  onImportComplete,
  onOpenCloudLogin,
  onError,
}: SoundLibraryDrawerProps) {
  const [kind, setKind] = useState<"all" | "bgm" | "sfx">("all");
  const [search, setSearch] = useState("");
  const [items, setItems] = useState<CloudSoundLibraryItem[]>([]);
  const [loading, setLoading] = useState(false);
  const [needAuth, setNeedAuth] = useState(false);
  const [errorText, setErrorText] = useState("");
  const [previewingId, setPreviewingId] = useState<string | null>(null);
  const [previewLoadingId, setPreviewLoadingId] = useState<string | null>(null);
  const [importingId, setImportingId] = useState<string | null>(null);
  const audioRef = useRef<HTMLAudioElement | null>(null);

  const stopPreview = useCallback(() => {
    const el = audioRef.current;
    if (el) {
      el.pause();
      el.removeAttribute("src");
      el.load();
    }
    setPreviewingId(null);
  }, []);

  useEffect(() => stopPreview, [stopPreview]);

  const loadLibrary = useCallback(async (q: string, k: "all" | "bgm" | "sfx") => {
    setLoading(true);
    setErrorText("");
    setNeedAuth(false);
    try {
      const res = await invoke<CloudSoundLibraryResponse>("editor_cloud_sound_library", {
        query: q.trim() || null,
        kind: k === "all" ? null : k,
        category: null,
        limit: 48,
      });
      setItems(Array.isArray(res.items) ? res.items : []);
    } catch (err) {
      const msg = publicErr(err, "暂时无法读取云端音效库，请稍后重试");
      if (/登录|AUTH_REQUIRED|AUTH_EXPIRED|401/i.test(String(err)) || /登录/.test(msg)) {
        setNeedAuth(true);
      } else {
        setErrorText(msg);
      }
      setItems([]);
    } finally {
      setLoading(false);
    }
  }, []);

  useEffect(() => {
    const timer = window.setTimeout(() => {
      void loadLibrary(search, kind);
    }, 180);
    return () => window.clearTimeout(timer);
  }, [search, kind, loadLibrary]);

  const visibleItems = useMemo(() => {
    const q = search.trim().toLowerCase();
    if (!q) return items;
    return items.filter((item) =>
      [item.title, item.title_en, item.category, ...(item.tags || [])]
        .join(" ")
        .toLowerCase()
        .includes(q),
    );
  }, [items, search]);

  const handleTogglePreview = useCallback(
    async (item: CloudSoundLibraryItem) => {
      if (previewingId === item.id) {
        stopPreview();
        return;
      }
      if (!mediaBaseUrl || !mediaToken) {
        onError("本地媒体服务尚未就绪，暂无法试听");
        return;
      }
      stopPreview();
      setPreviewLoadingId(item.id);
      try {
        const res = await invoke<CloudSoundPreviewResult>("editor_cloud_preview_sound", {
          soundId: item.id,
          filename: item.filename || null,
          sha256: item.sha256 || null,
        });
        if (res.media_handle) {
          registerMediaHandle(res.path, res.media_handle);
        }
        const src = buildMediaUrl(mediaBaseUrl, mediaToken, res.path);
        const el = audioRef.current ?? new Audio();
        audioRef.current = el;
        el.src = src;
        el.onended = () => setPreviewingId(null);
        el.onerror = () => {
          setPreviewingId(null);
          onError("试听音频加载失败，请稍后重试");
        };
        await el.play();
        setPreviewingId(item.id);
      } catch (err) {
        onError(publicErr(err, "暂时无法试听该音频，请稍后重试"));
      } finally {
        setPreviewLoadingId(null);
      }
    },
    [mediaBaseUrl, mediaToken, onError, previewingId, stopPreview],
  );

  const handleImport = useCallback(
    async (item: CloudSoundLibraryItem) => {
      if (!hasProject || disabled || importingId) return;
      stopPreview();
      setImportingId(item.id);
      try {
        const res = await invoke<EditorActionResult>("editor_cloud_import_sound", {
          soundId: item.id,
          title: item.title || item.title_en || item.id,
          kind: item.kind,
          filename: item.filename || null,
          sha256: item.sha256 || null,
          startMs: Math.max(0, Math.round(playheadMs)),
          trackId: "a3",
        });
        onImportComplete(res, `已加入「${item.title}」至 ${formatClock(playheadMs)}`);
      } catch (err) {
        onError(publicErr(err, "导入音效失败，请稍后重试"));
      } finally {
        setImportingId(null);
      }
    },
    [disabled, hasProject, importingId, onError, onImportComplete, playheadMs, stopPreview],
  );

  return (
    <section className="hm-tool-card hm-sound-lib" aria-label="云端 CC0 音效与配乐库">
      <div className="hm-inspector-head">
        <h3>免费音效库</h3>
        <button
          type="button"
          className="hm-icon-btn"
          disabled={loading}
          aria-label="刷新音效库"
          title="刷新音效库"
          onClick={() => void loadLibrary(search, kind)}
        >
          <Icon name="replay" size={14} />
        </button>
      </div>

      <div className="hm-sound-lib__filters" role="group" aria-label="音频类型筛选">
        {(
          [
            ["all", "全部"],
            ["bgm", "配乐 BGM"],
            ["sfx", "音效 SFX"],
          ] as const
        ).map(([val, label]) => (
          <button
            key={val}
            type="button"
            className={`hm-sound-lib__chip${kind === val ? " is-active" : ""}`}
            aria-pressed={kind === val}
            onClick={() => setKind(val)}
          >
            {label}
          </button>
        ))}
      </div>

      <div className="hm-bin-search">
        <div>
          <Icon name="search" size={14} />
          <input
            type="text"
            placeholder="搜索氛围、乐器或音效"
            aria-label="搜索音效库"
            value={search}
            onChange={(e) => setSearch(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Escape") setSearch("");
            }}
          />
          {search && (
            <button
              type="button"
              className="hm-icon-btn"
              aria-label="清空搜索"
              onClick={() => setSearch("")}
            >
              <Icon name="close" size={13} />
            </button>
          )}
        </div>
      </div>

      {needAuth ? (
        <div className="hm-sound-lib__empty">
          <p>登录慧梦云端账号后，可试听并一键导入免费 CC0 配乐与音效。</p>
          <button type="button" className="hm-btn hm-btn-sm hm-btn-primary" onClick={onOpenCloudLogin}>
            登录云端账号
          </button>
        </div>
      ) : errorText ? (
        <div className="hm-sound-lib__empty">
          <p role="alert">{errorText}</p>
          <button
            type="button"
            className="hm-btn hm-btn-sm"
            onClick={() => void loadLibrary(search, kind)}
          >
            重试
          </button>
        </div>
      ) : loading && items.length === 0 ? (
        <p className="hm-muted-note">正在加载音效库…</p>
      ) : visibleItems.length === 0 ? (
        <p className="hm-muted-note">暂无匹配的音效素材，请更换关键词。</p>
      ) : (
        <ul className="hm-sound-lib__list">
          {visibleItems.map((item) => {
            const isPlaying = previewingId === item.id;
            const isLoadingPreview = previewLoadingId === item.id;
            const isImporting = importingId === item.id;
            return (
              <li key={item.id} className="hm-sound-lib__item">
                <button
                  type="button"
                  className={`hm-sound-lib__play${isPlaying ? " is-playing" : ""}`}
                  disabled={isLoadingPreview}
                  aria-label={isPlaying ? `停止试听 ${item.title}` : `试听 ${item.title}`}
                  title={isPlaying ? "停止试听" : "试听"}
                  onClick={() => void handleTogglePreview(item)}
                >
                  <Icon name={isPlaying ? "pause" : "play"} size={13} />
                </button>
                <div className="hm-sound-lib__meta">
                  <strong className="hm-ellipsis" title={item.title}>
                    {item.title}
                  </strong>
                  <span className="hm-sound-lib__sub">
                    <i className="hm-sound-lib__tag">{item.kind === "sfx" ? "SFX" : "BGM"}</i>
                    {item.bpm ? <span>{item.bpm} BPM</span> : null}
                    <span>{formatClock(item.duration_ms)}</span>
                    {item.license ? <span>{item.license}</span> : null}
                  </span>
                </div>
                <button
                  type="button"
                  className="hm-btn hm-btn-sm hm-sound-lib__add"
                  disabled={!hasProject || disabled || isImporting}
                  title="插入当前播放头位置（背景音乐轨 A3）"
                  onClick={() => void handleImport(item)}
                >
                  {isImporting ? "…" : "+"}
                </button>
              </li>
            );
          })}
        </ul>
      )}
    </section>
  );
}
