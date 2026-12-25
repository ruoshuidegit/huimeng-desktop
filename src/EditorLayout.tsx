import { useCallback, useEffect, useLayoutEffect, useRef, useState, type ReactNode } from "react";
import { Group, Panel, Separator, useDefaultLayout, usePanelRef } from "react-resizable-panels";
import contract from "./editorContract.json";
import { computeAutoTracksHeightPx } from "./timelineViewport";
import "./EditorLayout.css";

interface EditorLayoutProps {
  storageScope: string;
  previewExpanded?: boolean;
  timelineFolded?: boolean;
  focusProperties?: number;
  assets: ReactNode;
  preview: ReactNode;
  properties: ReactNode;
  timeline: ReactNode;
}

const L = contract.layout;

/**
 * 方案 A 双端统一「上三下通」可拖拽骨架：
 * - 上半区默认 68% 横向三栏：素材/工具 22% | 画面预览 54% | 属性/AI 协同 24%
 * - 下半区默认 32% 底部 100% 全宽时间轴，并按实际轨道高度自动贴合（用户拖拽后尊重用户高度）
 * - previewExpanded 仅通过 CSS 类 .is-expanded 切换，不改变组件树以避免视频节点重建断流。
 */
export function EditorLayout({
  storageScope,
  previewExpanded = false,
  timelineFolded = false,
  focusProperties,
  assets,
  preview,
  properties,
  timeline,
}: EditorLayoutProps) {
  const [desktop, setDesktop] = useState(() =>
    typeof window === "undefined" ? true : window.innerWidth >= L.mobileBreakpointPx,
  );
  const [mobilePage, setMobilePage] = useState<"assets" | "preview" | "properties">("preview");
  const [forceAutoFit, setForceAutoFit] = useState(false);
  const tracksPanelRef = usePanelRef();
  const tracksHostRef = useRef<HTMLDivElement | null>(null);
  const userResizedRows = useRef(false);

  useEffect(() => {
    const onResize = () => setDesktop(window.innerWidth >= L.mobileBreakpointPx);
    window.addEventListener("resize", onResize);
    return () => window.removeEventListener("resize", onResize);
  }, []);

  useEffect(() => {
    if (focusProperties) setMobilePage("properties");
  }, [focusProperties]);

  const key = `huimeng:editing:${storageScope}`;
  const rowsId = `${key}${desktop ? ":studio-rows-v2" : ":mobile"}`;
  const rows = useDefaultLayout({ id: rowsId, onlySaveAfterUserInteractions: true });
  const topRow = useDefaultLayout({ id: `${key}:studio-top`, onlySaveAfterUserInteractions: true });
  const shouldAutoFit = (!rows.defaultLayout || forceAutoFit) && !userResizedRows.current;

  const syncTracksHeight = useCallback(() => {
    if (previewExpanded || timelineFolded) return;
    const host = tracksHostRef.current;
    const panel = tracksPanelRef.current;
    if (!host || !panel) return;
    const groupEl = host.closest<HTMLElement>("[data-group]");
    const toolbar = host.querySelector<HTMLElement>(".hm-tl-toolbar");
    const canvas = host.querySelector<HTMLElement>(".hm-tl-canvas");
    if (!groupEl || !toolbar || !canvas) return;
    const targetPx = computeAutoTracksHeightPx(
      groupEl.clientHeight,
      toolbar.offsetHeight,
      canvas.offsetHeight,
    );
    if (targetPx === null) return;
    if (Math.abs(panel.getSize().inPixels - targetPx) >= 4) {
      panel.resize(`${targetPx}px`);
    }
  }, [previewExpanded, timelineFolded, tracksPanelRef]);

  useLayoutEffect(() => {
    if (!shouldAutoFit || previewExpanded || timelineFolded) return;
    const host = tracksHostRef.current;
    if (!host) return;
    syncTracksHeight();
    const raf = window.requestAnimationFrame(syncTracksHeight);
    const groupEl = host.closest<HTMLElement>("[data-group]");
    const toolbar = host.querySelector<HTMLElement>(".hm-tl-toolbar");
    const canvas = host.querySelector<HTMLElement>(".hm-tl-canvas");
    const targets = [groupEl, toolbar, canvas].filter((el): el is HTMLElement => Boolean(el));
    if (typeof ResizeObserver === "undefined" || !targets.length) {
      return () => window.cancelAnimationFrame(raf);
    }
    const observer = new ResizeObserver(syncTracksHeight);
    for (const el of targets) observer.observe(el);
    return () => {
      window.cancelAnimationFrame(raf);
      observer.disconnect();
    };
  }, [shouldAutoFit, previewExpanded, timelineFolded, syncTracksHeight]);

  const handleResetTracksHeight = useCallback(() => {
    userResizedRows.current = false;
    setForceAutoFit(true);
    try {
      window.localStorage.removeItem(`react-resizable-panels:${rowsId}`);
    } catch {
      // 忽略无痕或存储受限环境
    }
    window.requestAnimationFrame(syncTracksHeight);
  }, [rowsId, syncTracksHeight]);

  const mobilePanels = { assets, preview, properties };
  return (
    <div className={`hm-cut-shell${previewExpanded ? " is-expanded" : ""}`}>
      <Group
        orientation="vertical"
        className="hm-cut-layout"
        defaultLayout={rows.defaultLayout}
        onLayoutChanged={(layout, meta) => {
          if (meta?.isUserInteraction) {
            userResizedRows.current = true;
            setForceAutoFit(false);
          }
          rows.onLayoutChanged(layout, meta);
        }}
      >
        <Panel
          id="mainContent"
          className="hm-cut-panel-main"
          style={{ overflow: "hidden" }}
          defaultSize={L.mainContentDefault}
          minSize={L.mainContentMin}
          maxSize={L.mainContentMax}
        >
          {desktop ? (
            <Group
              orientation="horizontal"
              className="hm-cut-media-group"
              defaultLayout={topRow.defaultLayout}
              onLayoutChanged={topRow.onLayoutChanged}
            >
              <Panel
                id="tools"
                className="hm-cut-panel-tools"
                style={{ overflow: "hidden" }}
                defaultSize={L.toolsDefault}
                minSize={L.toolsMinPx}
                maxSize={L.toolsMax}
              >
                {assets}
              </Panel>
              <Separator className="hm-cut-splitter" />
              <Panel
                id="player"
                className="hm-cut-panel-player"
                style={{ overflow: "hidden" }}
                defaultSize={L.playerDefault}
                minSize={L.playerMin}
              >
                {preview}
              </Panel>
              <Separator className="hm-cut-splitter" />
              <Panel
                id="properties"
                className="hm-cut-panel-properties"
                style={{ overflow: "hidden" }}
                defaultSize={L.propertiesDefault}
                minSize={L.propertiesMinPx}
                maxSize={L.propertiesMax}
              >
                {properties}
              </Panel>
            </Group>
          ) : (
            <div className="hm-cut-mobile">
              <div className="hm-cut-mobile__tabs">
                {([
                  ["assets", "素材"],
                  ["preview", "预览"],
                  ["properties", "属性 / AI"],
                ] as const).map(([id, label]) => (
                  <button
                    key={id}
                    type="button"
                    aria-pressed={mobilePage === id}
                    onClick={() => setMobilePage(id)}
                  >
                    {label}
                  </button>
                ))}
              </div>
              {(["assets", "preview", "properties"] as const).map((id) => (
                <div key={id} hidden={mobilePage !== id} className="hm-cut-mobile__page">
                  {mobilePanels[id]}
                </div>
              ))}
            </div>
          )}
        </Panel>
        <Separator
          className="hm-cut-splitter is-horizontal"
          title="拖动调整时间轴高度 · 双击自动贴合轨道高度"
          onDoubleClick={handleResetTracksHeight}
        />
        <Panel
          id="tracks"
          panelRef={tracksPanelRef}
          className="hm-cut-panel-tracks"
          style={{ overflow: "hidden" }}
          defaultSize={L.tracksDefault}
          minSize={L.tracksMin}
          maxSize={L.tracksMax}
        >
          <div className="hm-cut-tracks-host" ref={tracksHostRef}>
            {timeline}
          </div>
        </Panel>
      </Group>
    </div>
  );
}
