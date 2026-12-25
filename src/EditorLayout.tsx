import { useEffect, useState, type ReactNode } from "react";
import { Group, Panel, Separator, useDefaultLayout } from "react-resizable-panels";
import contract from "./editorContract.json";
import "./EditorLayout.css";

interface EditorLayoutProps {
  storageScope: string;
  previewExpanded?: boolean;
  focusProperties?: number;
  assets: ReactNode;
  preview: ReactNode;
  properties: ReactNode;
  timeline: ReactNode;
}

const L = contract.layout;

/**
 * 方案 A 双端统一「上三下通」可拖拽骨架：
 * - 上半区 58% 横向三栏：素材/工具 22% | 画面预览 54% | 属性/AI 协同 24%
 * - 下半区 42% 底部 100% 全宽时间轴（最大化时间轴可视跨度）
 * - previewExpanded 仅通过 CSS 类 .is-expanded 切换，不改变组件树以避免视频节点重建断流。
 */
export function EditorLayout({
  storageScope,
  previewExpanded = false,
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

  useEffect(() => {
    const onResize = () => setDesktop(window.innerWidth >= L.mobileBreakpointPx);
    window.addEventListener("resize", onResize);
    return () => window.removeEventListener("resize", onResize);
  }, []);

  useEffect(() => {
    if (focusProperties) setMobilePage("properties");
  }, [focusProperties]);

  const key = `huimeng:editing:${storageScope}`;
  const rows = useDefaultLayout({ id: `${key}${desktop ? ":studio-rows" : ":mobile"}`, onlySaveAfterUserInteractions: true });
  const topRow = useDefaultLayout({ id: `${key}:studio-top`, onlySaveAfterUserInteractions: true });

  const mobilePanels = { assets, preview, properties };
  return (
    <div className={`hm-cut-shell${previewExpanded ? " is-expanded" : ""}`}>
      <Group
        orientation="vertical"
        className="hm-cut-layout"
        defaultLayout={rows.defaultLayout}
        onLayoutChanged={rows.onLayoutChanged}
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
        <Separator className="hm-cut-splitter is-horizontal" />
        <Panel
          id="tracks"
          className="hm-cut-panel-tracks"
          style={{ overflow: "hidden" }}
          defaultSize={L.tracksDefault}
          minSize={L.tracksMin}
          maxSize={L.tracksMax}
        >
          {timeline}
        </Panel>
      </Group>
    </div>
  );
}
