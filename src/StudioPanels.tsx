import { memo, useLayoutEffect, useMemo, useRef, useState, type CSSProperties } from "react";
import { bindTimelineGestures } from "./timelineViewport";
import { Icon } from "./EditorIcon";
import type { EditorBootstrap, LeftTab, ProjectFile, TrackClip } from "./LocalEditor";
import { Scene } from "./StyleGallery";
import { Artwork, sampleCard } from "./TimelineStyle";
import catalog from "./timelineStyles.json";
import { baseName, buildMediaUrl, formatBytes, formatClock } from "./editorTools";

// 对自动生成的文件名显示有意义的序号；悬停和属性面板始终可查看完整文件名。
export function clipTitle(clip: TrackClip, index: number) {
  const name = clip.label.trim();
  return !name || /(?:^|[-_])[a-f0-9]{8}-(?:[a-f0-9]{4}-){3}[a-f0-9]{12}\.\w+$/i.test(name)
    ? "片段 " + String(index + 1).padStart(2, "0")
    : name;
}

export const ClipBin = memo(function ClipBin({ project, clips, bootstrap, currentId, select, busy, append }: {
  project: ProjectFile;
  clips: TrackClip[];
  bootstrap: EditorBootstrap | null;
  currentId?: string;
  select: (clip: TrackClip) => void;
  busy: boolean;
  append: () => void;
}) {
  const [search, setSearch] = useState("");
  const [list, setList] = useState(false);
  const input = useRef<HTMLInputElement>(null);
  const library = useMemo(() => {
    const byId = new Map(project.source_media.map((asset) => [asset.media_id, asset]));
    return clips.map((clip, index) => {
      const asset = byId.get(clip.media_id);
      const poster = asset?.preview?.poster_path;
      const src = bootstrap && poster ? buildMediaUrl(bootstrap.media_base_url, bootstrap.media_token, poster) : "";
      const title = clipTitle(clip, index);
      const file = asset && baseName(asset.path);
      return { clip, asset, index, title, file, src, searchable: [index + 1, title, file, clip.label].join(" ").toLowerCase() };
    });
  }, [project.source_media, clips, bootstrap]);
  const query = search.trim().toLowerCase();
  const visible = query ? library.filter((entry) => entry.searchable.includes(query)) : library;
  return (
    <section className="hm-bin">
      <div className="hm-section-head-row">
        <h3>工程片段 <span className="hm-section-count">{clips.length}</span></h3>
        <button type="button" className="hm-link-btn" disabled={busy} onClick={append}
          title="将新视频追加到当前工程末尾">
          <Icon name="add" size={14} />追加片段
        </button>
      </div>
      <div className="hm-bin-search">
        <div>
          <Icon name="search" size={15} />
          <input ref={input} placeholder="搜索片段或文件名" aria-label="搜索片段或文件名"
            value={search} onChange={(e) => setSearch(e.target.value)}
            onKeyDown={(e) => { if (e.key === "Escape") setSearch(""); }} />
          {search && <button type="button" className="hm-icon-btn" aria-label="清空搜索"
            onClick={() => { setSearch(""); input.current?.focus(); }}><Icon name="close" size={14} /></button>}
        </div>
        <div className="hm-view-switch" role="group" aria-label="片段视图">
          {(["grid", "list"] as const).map((mode) => (
            <button key={mode} type="button" className="hm-icon-btn" aria-pressed={list === (mode === "list")}
              title={mode === "list" ? "列表视图" : "网格视图"} aria-label={mode === "list" ? "列表视图" : "网格视图"}
              onClick={() => setList(mode === "list")}><Icon name={mode} size={15} /></button>
          ))}
        </div>
      </div>
      <ul className={"hm-bin-clips" + (list ? " is-list" : "")}>
        {visible.map(({ clip, asset, index, title, file, src }) => (
          <li key={clip.clip_id}>
            <button type="button" aria-pressed={clip.clip_id === currentId}
              title={[file || clip.label, "轨道起点 " + formatClock(clip.start_ms),
                asset && [asset.width + "×" + asset.height, formatBytes(asset.size_bytes)].join(" · ")].filter(Boolean).join("\n")}
              onClick={() => select(clip)}>
              <span className="hm-bin-frame">
                {src ? <img src={src} alt="" loading="lazy" /> : <Icon name="media" size={24} />}
                <time>{formatClock(clip.duration_ms)}</time>
                {clip.locked && <i><Icon name="lock" size={12} /></i>}
              </span>
              <span className="hm-bin-caption">
                <strong className="hm-ellipsis">{title}</strong>
                {list && <small>#{index + 1} · {formatClock(clip.start_ms)}</small>}
              </span>
            </button>
          </li>
        ))}
      </ul>
      {visible.length === 0 && <p className="hm-muted-note">没有匹配的片段，请更换关键词。</p>}
    </section>
  );
});

export const ProjectOverview = memo(function ProjectOverview({ project, duration, videoCount, onTab }: {
  project: ProjectFile;
  duration: number;
  videoCount: number;
  onTab: (tab: LeftTab) => void;
}) {
  const code = project.packaging.pack_code;
  const pack = catalog.packs[code];
  const tracks = [
    ["media", "画面", videoCount],
    ["overlay", "包装", project.overlays.length],
    ["subtitle", "字幕", project.subtitles.length],
    ["audio", "配乐", (project.audio_clips || []).filter((a) => a.track_id === "a3").length],
  ] as const;
  return <div className="hm-overview">
    <section>
      <div className="hm-section-head-row">
        <h3>工程信息</h3>
        <span className="hm-meta-chip">版本 {project.revision}</span>
      </div>
      <dl className="hm-facts">
        <div><dt>名称</dt><dd title={project.name}>{project.name}</dd></div>
        <div><dt>时长</dt><dd>{formatClock(duration)}</dd></div>
        <div><dt>画面</dt><dd>{project.width} × {project.height} · {project.aspect_ratio}</dd></div>
        <div><dt>帧率</dt><dd>{Number(project.fps.toFixed(2))} fps</dd></div>
      </dl>
    </section>
    {pack && <section>
      <div className="hm-section-head-row">
        <h3>工程主题</h3>
        <button type="button" className="hm-link-btn" onClick={() => onTab("overlay")}>调整样式</button>
      </div>
      <button type="button" className="hm-overview-theme" title="调整工程包装样式" onClick={() => onTab("overlay")}>
        <Scene code={code} small />
        <Artwork fit frame={{ ...project, width: 1280, height: 720 }} item={{
          ...sampleCard(code, "chapter_card"), text: pack.name, design: { fields: {}, theme_overrides: {} },
        }} />
      </button>
    </section>}
    <section>
      <h3>轨道内容</h3>
      <div className="hm-overview-tracks">
        {tracks.map(([key, label, count]) => (
          <button type="button" key={key} onClick={() => onTab(key)}>
            <Icon name={key === "audio" ? "music" : key} size={15} />{label}<b>{count}</b>
          </button>
        ))}
      </div>
    </section>
    <p className="hm-inspector-tip"><Icon name="info" size={15} />选中时间轴上的片段，在这里编辑属性。</p>
  </div>;
});

export function PlayerControls({
  time,
  duration,
  playing,
  seek,
  toggle,
  enabled,
  vuLevel = 0,
  auditionMode = "mix",
  onChangeAuditionMode,
  aspectRatio = "16:9",
  aspectRatios,
  onChangeAspectRatio,
  disabledActions = false,
}: {
  time: number;
  duration: number;
  playing: boolean;
  seek: (ms: number) => void;
  toggle: () => void;
  enabled: boolean;
  vuLevel?: number;
  auditionMode?: "original" | "mix";
  onChangeAuditionMode?: (next: "original" | "mix") => void;
  aspectRatio?: string;
  aspectRatios?: readonly string[];
  onChangeAspectRatio?: (next: string) => void;
  disabledActions?: boolean;
}) {
  const progress = duration > 0 ? Math.min(100, (time / duration) * 100) : 0;
  const activeBars = Math.round(Math.max(0, Math.min(1, vuLevel)) * 10);
  const hasExtras = Boolean(onChangeAuditionMode || (onChangeAspectRatio && aspectRatios));
  return (
    <div className="hm-transport-bar">
      <input
        className="hs-scrub"
        aria-label="预览进度"
        type="range"
        min={0}
        max={duration}
        disabled={!enabled}
        value={Math.round(time)}
        aria-valuetext={formatClock(time)}
        style={{ "--progress": progress + "%" } as CSSProperties}
        onChange={(e) => seek(+e.target.value)}
      />
      {hasExtras ? (
        <div className="hm-clock-group">
          <span className="hm-clock">{formatClock(time)}</span>
          <span className="hm-clock-sep">/</span>
          <span className="hm-clock is-total">{formatClock(duration)}</span>
        </div>
      ) : (
        <span className="hm-clock">{formatClock(time)}</span>
      )}
      <div className="hm-player-controls">
        <button
          type="button"
          className="hm-icon-btn"
          disabled={!enabled}
          onClick={() => seek(0)}
          aria-label="回到片头"
          title="回到片头"
        >
          <Icon name="start" />
        </button>
        <button
          type="button"
          className="hm-icon-btn"
          disabled={!enabled}
          onClick={() => seek(time - 1000)}
          aria-label="后退 1 秒"
          title="后退 1 秒"
        >
          <Icon name="prev" />
        </button>
        <button
          type="button"
          className="hm-play-btn"
          disabled={!enabled}
          onClick={toggle}
          title="播放 / 暂停 (Space)"
          aria-label={playing ? "暂停" : "播放"}
        >
          <Icon name={playing ? "pause" : "play"} size={18} />
        </button>
        <button
          type="button"
          className="hm-icon-btn"
          disabled={!enabled}
          onClick={() => seek(time + 1000)}
          aria-label="前进 1 秒"
          title="前进 1 秒"
        >
          <Icon name="next" />
        </button>
        <button
          type="button"
          className="hm-icon-btn"
          disabled={!enabled}
          onClick={() => seek(duration)}
          aria-label="定位到结尾"
          title="定位到结尾"
        >
          <Icon name="end" />
        </button>
      </div>
      {hasExtras ? (
        <div className="hm-player-extras">
          <div className="hm-vu-meter" aria-hidden="true" title="实时电平">
            {Array.from({ length: 10 }, (_, i) => (
              <span
                key={i}
                className={
                  "hm-vu-bar" +
                  (i < activeBars ? " is-on" : "") +
                  (i >= 7 && i < 9 ? " is-warn" : "") +
                  (i >= 9 ? " is-peak" : "")
                }
              />
            ))}
          </div>
          {onChangeAuditionMode && (
            <div className="hm-ab-group" role="group" aria-label="原片与新版对比试听">
              <button
                type="button"
                aria-pressed={auditionMode === "original"}
                title="仅播放原片声音进行对比"
                onClick={() => onChangeAuditionMode("original")}
              >
                A 原片
              </button>
              <button
                type="button"
                aria-pressed={auditionMode === "mix"}
                title="播放配乐与混音后的新版"
                onClick={() => onChangeAuditionMode("mix")}
              >
                B 新版
              </button>
            </div>
          )}
          {onChangeAspectRatio && aspectRatios && (
            <select
              className="hm-aspect-select"
              aria-label="画幅比例"
              value={aspectRatio}
              disabled={!enabled || disabledActions}
              onChange={(e) => onChangeAspectRatio(e.target.value)}
            >
              {aspectRatios.map((r) => (
                <option key={r} value={r}>
                  {r}
                </option>
              ))}
            </select>
          )}
        </div>
      ) : (
        <span className="hm-clock is-total">{formatClock(duration)}</span>
      )}
    </div>
  );
}

const trackIcons = {
  SC: "music",
  ST: "list",
  M1: "marker",
  T1: "overlay",
  C1: "subtitle",
  V1: "media",
  A1: "sound",
  A2: "voice",
  A3: "music",
} as const;

export function LaneTitle({
  id,
  name,
  detail,
  variant,
}: {
  id: keyof typeof trackIcons;
  name: string;
  detail?: string;
  variant?: "score" | "story";
}) {
  const cls = variant ? `is-${variant}` : `is-${id.toLowerCase()}`;
  return (
    <div className={`hm-tl-header-cell ${cls}`} title={detail ? `${name} · ${detail}` : name}>
      <Icon name={trackIcons[id]} size={14} />
      <span>{name}</span>
      {!variant && <small>{id}</small>}
    </div>
  );
}

export function AudioLaneHeader({
  id,
  name,
  detail,
  muted,
  solo,
  locked,
  showLock,
  volume,
  disabled,
  onToggleMute,
  onToggleSolo,
  onToggleLock,
  onDetach,
  onChangeVolume,
}: {
  id: "A1" | "A2" | "A3";
  name: string;
  detail?: string;
  muted: boolean;
  solo: boolean;
  locked: boolean;
  showLock?: boolean;
  volume: number;
  disabled: boolean;
  onToggleMute: () => void;
  onToggleSolo: () => void;
  onToggleLock?: () => void;
  onDetach?: () => void;
  onChangeVolume: (nextVolume: number) => void;
}) {
  const pct = Math.round(volume * 100);
  return (
    <div
      className={`hm-tl-header-cell has-controls is-${id.toLowerCase()}${muted ? " has-muted" : ""}${solo ? " has-solo" : ""}${locked ? " has-locked" : ""}`}
      title={detail ? `${id} · ${detail}` : id}
    >
      <span className="hm-lane-label">
        <Icon name={trackIcons[id]} size={13} />
        <span>{name}</span>
      </span>
      <small className="hm-lane-id">{id}</small>
      <span className="hm-lane-controls">
        {onDetach && (
          <button
            type="button"
            className="hm-lane-detach-btn"
            title="从当前视频片段分离原声至独立音轨"
            disabled={disabled}
            onClick={onDetach}
          >
            分离
          </button>
        )}
        <button
          type="button"
          className={`hm-lane-ctl${muted ? " is-muted" : ""}`}
          aria-pressed={muted}
          aria-label={`${name}静音`}
          title={muted ? `取消${name}静音` : `静音${name}`}
          disabled={disabled}
          onClick={onToggleMute}
        >
          M
        </button>
        <button
          type="button"
          className={`hm-lane-ctl${solo ? " is-solo" : ""}`}
          aria-pressed={solo}
          aria-label={`${name}独奏`}
          title={solo ? `取消${name}独奏` : `独奏${name} (Solo)`}
          disabled={disabled}
          onClick={onToggleSolo}
        >
          S
        </button>
        {showLock && onToggleLock && (
          <button
            type="button"
            className={`hm-lane-ctl${locked ? " is-locked" : ""}`}
            aria-pressed={locked}
            aria-label={locked ? `解锁${name}` : `锁定${name}`}
            title={locked ? `解锁${name}` : `锁定${name}`}
            disabled={disabled}
            onClick={onToggleLock}
          >
            <Icon name={locked ? "lock" : "unlock"} size={10} />
          </button>
        )}
        <button
          type="button"
          className="hm-lane-vol"
          title={`点击循环或滚轮微调${name}音量（当前 ${pct}%）`}
          disabled={disabled}
          onClick={() => onChangeVolume(pct >= 100 ? 0.5 : pct >= 50 ? 1.0 : 0.75)}
          onWheel={(e) => {
            e.preventDefault();
            const delta = e.deltaY < 0 ? 0.05 : -0.05;
            onChangeVolume(Math.max(0, Math.min(2, Math.round((volume + delta) * 20) / 20)));
          }}
        >
          {pct}%
        </button>
      </span>
    </div>
  );
}

// 滚轮和捏合以指针为中心，工具栏和窗口尺寸变化沿用播放头位置。
export function useTimelineFollow(
  ref: React.RefObject<HTMLDivElement | null>, canvasWidth: number, position: number, active: boolean,
  zoom: number, setZoom: (zoom: number) => void,
) {
  const last = useRef({ width: canvasWidth, position, zoom });
  const gestures = useRef<ReturnType<typeof bindTimelineGestures> | null>(null);
  useLayoutEffect(() => {
    const el = ref.current;
    if (!active || !el) return;
    gestures.current = bindTimelineGestures(el, last.current.zoom, setZoom);
    return () => {
      gestures.current?.dispose();
      gestures.current = null;
    };
  }, [ref, active, setZoom]);

  useLayoutEffect(() => {
    const old = last.current;
    last.current = { width: canvasWidth, position, zoom };
    const el = ref.current;
    if (!active || !el || !el.clientWidth) return;
    if (gestures.current?.commit(zoom) || el.scrollWidth <= el.clientWidth) return;
    if (old.width !== canvasWidth) {
      const oldOffset = old.position - el.scrollLeft;
      const anchor = oldOffset >= 0 && oldOffset < el.clientWidth ? oldOffset : el.clientWidth / 2;
      el.scrollLeft = Math.max(0, position - anchor);
    } else if (position !== old.position && (position < el.scrollLeft || position > el.scrollLeft + el.clientWidth)) {
      el.scrollLeft = Math.max(0, position - el.clientWidth * 0.16);
    }
  }, [active, canvasWidth, position, ref, zoom]);
}
