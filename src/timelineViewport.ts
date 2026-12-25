export const MIN_ZOOM = 1;
export const MAX_ZOOM = 6;

type TimelineView = { zoom: number; left: number };

// 鼠标下的时间点由 (left + x) / zoom 决定。右端边界交给更新宽度后的滚动容器处理。
function zoomAt(view: TimelineView, factor: number, x: number): TimelineView {
  const zoom = Math.max(MIN_ZOOM, Math.min(MAX_ZOOM, view.zoom * factor));
  return { zoom, left: Math.max(0, (view.left + x) * (zoom / view.zoom) - x) };
}

export function bindTimelineGestures(
  port: HTMLDivElement,
  initialZoom: number,
  setZoom: (zoom: number) => void,
) {
  const controller = new AbortController();
  const options = { signal: controller.signal, passive: false };
  const localX = (clientX: number) =>
    Math.min(port.clientWidth, Math.max(0, clientX - port.getBoundingClientRect().left));

  let zoom = initialZoom;
  let target: TimelineView | null = null;
  function read(): TimelineView {
    // 连续事件可能先于渲染到达。渲染后只保留不足一像素的舍入差，手动横移后以实际位置为准。
    if (target && (target.zoom !== zoom || Math.abs(target.left - port.scrollLeft) < 1)) return target;
    return { zoom, left: port.scrollLeft };
  }
  function apply(view: TimelineView) {
    target = view;
    // 同帧反向滚回原比例时，React 不一定再次渲染。
    if (zoom === view.zoom) port.scrollLeft = view.left;
    setZoom(view.zoom);
  }

  // macOS WebKit 的 scale 相对于手势起点，不能逐次相乘。
  let pinch: { view: TimelineView; x: number } | null = null;
  port.addEventListener("gesturestart", (event) => {
    event.preventDefault();
    const { clientX } = event as MouseEvent;
    pinch = { view: read(), x: Number.isFinite(clientX) ? localX(clientX) : port.clientWidth / 2 };
  }, options);
  port.addEventListener("gesturechange", (event) => {
    if (!pinch) return;
    event.preventDefault();
    const { scale } = event as Event & { scale: number };
    if (Number.isFinite(scale) && scale > 0) apply(zoomAt(pinch.view, scale, pinch.x));
  }, options);
  port.addEventListener("gestureend", (event) => {
    event.preventDefault();
    pinch = null;
  }, options);

  port.addEventListener("wheel", (event) => {
    if (event.defaultPrevented || event.altKey) return;
    const unit = event.deltaMode === 1 ? 16 : event.deltaMode === 2 ? port.clientWidth : 1;
    const delta = event.deltaY * unit;
    const deltaX = event.deltaX * unit;
    if (event.shiftKey) {
      // macOS 会将 Shift + 滚轮转为 deltaX，Windows/Linux 保留 deltaY。
      const pan = delta || deltaX;
      if (!pan) return;
      if (target && target.zoom !== zoom) {
        event.preventDefault();
        target = { ...target, left: Math.max(0, target.left + pan) };
      } else if (port.scrollWidth > port.clientWidth) {
        event.preventDefault();
        port.scrollLeft += pan;
      }
      return;
    }
    if (event.ctrlKey || event.metaKey) {
      // Chromium 也会将触控板捏合派发为带 Ctrl 的滚轮事件。
      event.preventDefault();
      if (pinch || !delta) return;
      const factor = Math.exp(Math.max(-0.3, Math.min(0.3, -delta * 0.003)));
      apply(zoomAt(read(), factor, localX(event.clientX)));
      return;
    }
    // 横向触控板手势保留原生惯性；普通纵向滚轮直接以指针为中心缩放。
    if (!delta || Math.abs(event.deltaX) > Math.abs(event.deltaY)) return;
    event.preventDefault();
    if (pinch) return;
    const factor = Math.exp(Math.max(-0.3, Math.min(0.3, -delta * 0.003)));
    apply(zoomAt(read(), factor, localX(event.clientX)));
  }, options);

  return {
    // 画布更新后、浏览器绘制前恢复指针下的时间点。工具栏缩放交给播放头跟随逻辑。
    commit(nextZoom: number) {
      if (zoom === nextZoom) return false;
      zoom = nextZoom;
      if (target?.zoom !== zoom) {
        target = null;
        return false;
      }
      port.scrollLeft = target.left;
      return true;
    },
    dispose: () => controller.abort(),
  };
}

export function computeAutoTracksHeightPx(
  groupHeight: number,
  toolbarHeight: number,
  canvasHeight: number,
  minRatio = 0.16,
  maxRatio = 0.48,
): number | null {
  if (!Number.isFinite(groupHeight) || groupHeight < 300) return null;
  if (!Number.isFinite(toolbarHeight) || !Number.isFinite(canvasHeight)) return null;
  if (toolbarHeight <= 0 || canvasHeight <= 0) return null;
  // 留 10px 给放大后的横向滚动条与上下边框，避免缩放时额外冒出纵向滚动条。
  const neededPx = Math.ceil(toolbarHeight + canvasHeight + 10);
  const minPx = Math.max(150, Math.ceil(groupHeight * minRatio));
  const maxPx = Math.max(minPx, Math.floor(groupHeight * maxRatio));
  return Math.max(minPx, Math.min(neededPx, maxPx));
}
