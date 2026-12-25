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
    if (event.ctrlKey || event.metaKey) {
      // Chromium 也会将触控板捏合派发为带 Ctrl 的滚轮事件。
      event.preventDefault();
      if (pinch || !delta) return;
      const factor = Math.exp(Math.max(-0.3, Math.min(0.3, -delta * 0.003)));
      apply(zoomAt(read(), factor, localX(event.clientX)));
      return;
    }
    // 横向手势保留原生惯性。全片已可见时，纵向滚动仍能查看下方音轨。
    if (!delta || Math.abs(event.deltaX) > Math.abs(event.deltaY)) return;
    if (target && target.zoom !== zoom) {
      event.preventDefault();
      target = { ...target, left: Math.max(0, target.left + delta) };
    } else if (port.scrollWidth > port.clientWidth) {
      event.preventDefault();
      port.scrollLeft += delta;
    }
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
