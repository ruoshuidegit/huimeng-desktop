import { test } from "node:test";
import assert from "node:assert/strict";
import { bindTimelineGestures, computeAutoTracksHeightPx } from "../src/timelineViewport.ts";

function fixture(zoom = 1, left = 0) {
  const port = Object.assign(new EventTarget(), {
    clientWidth: 1000, scrollWidth: 1000 * zoom,
    getBoundingClientRect: () => ({ left: 150 }),
  });
  // 模拟实际滚动区按整数像素定位，并在画布提交前限制可滚动宽度。
  Object.defineProperty(port, "scrollLeft", {
    get: () => left,
    set: value => { left = Math.round(Math.max(0, Math.min(value, port.scrollWidth - port.clientWidth))); },
  });
  const gestures = bindTimelineGestures(port, zoom, value => { zoom = value; });
  function send(type, fields) {
    const event = Object.assign(new Event(type, { cancelable: true }), { clientX: 550 }, fields);
    return !port.dispatchEvent(event);
  }
  function commit() {
    port.scrollWidth = Math.round(1000 * zoom);
    gestures.commit(zoom);
    return zoom;
  }
  const wheel = (deltaY, props = {}) => send("wheel", { deltaY, deltaX: 0, ...props });
  return { port, send, wheel, commit, gestures };
}

test("普通纵向滚轮直接以指针为中心缩放，横向滑动与 Alt+滚轮保留原生滚动", () => {
  const base = fixture(1, 0);
  assert.equal(base.wheel(40, { altKey: true }), false);
  assert.equal(base.commit(), 1);
  assert.equal(base.wheel(2, { deltaX: 22 }), false);
  assert.equal(base.commit(), 1);
  assert.equal(base.wheel(-80), true);
  const zoomed = base.commit();
  assert.ok(zoomed > 1);
  assert.equal(base.port.scrollLeft, Math.round(400 * (zoomed - 1)));
  assert.equal(base.wheel(80), true);
  assert.equal(base.commit(), 1);
  assert.equal(base.port.scrollLeft, 0);

  const { port, wheel, commit, gestures } = fixture(3, 20);
  assert.equal(wheel(3, { shiftKey: true, deltaMode: 1 }), true);
  assert.equal(port.scrollLeft, 68);
  assert.equal(wheel(0, { shiftKey: true, deltaX: -20 }), true);
  assert.equal(port.scrollLeft, 48);
  assert.equal(wheel(2, { deltaX: 22 }), false);
  assert.equal(wheel(40, { altKey: true }), false);
  assert.equal(commit(), 3);
  gestures.dispose();
  assert.equal(wheel(-100), false);
  assert.equal(wheel(-100, { ctrlKey: true }), false);
  assert.equal(wheel(20, { shiftKey: true }), false);
});

test("同帧多次缩放以指针下的时间点为准，紧随的 Shift+滚轮横移仍生效", () => {
  const { port, wheel, commit } = fixture();
  assert.equal(wheel(-80), true);
  assert.equal(wheel(-80, { ctrlKey: true }), true);
  assert.equal(wheel(40, { shiftKey: true }), true);
  const zoom = commit();
  assert.ok(zoom > 1);
  assert.equal(port.scrollLeft, Math.round(400 * (zoom - 1) + 40));
  for (let i = 0; i < 100; i++) {
    wheel(-0.1, { ctrlKey: true });
    const value = commit();
    assert.ok(Math.abs(port.scrollLeft + 400 - (400 * zoom + 40) * value / zoom) <= 0.51);
  }
});

test("达到 600% 后 Shift+滚轮横移再缩小，不使用旧偏移，缩至 100% 时回到开头", () => {
  const { port, wheel, commit } = fixture(6, 2100);
  wheel(-100, { metaKey: true });
  assert.equal(commit(), 6);
  assert.equal(wheel(300, { shiftKey: true }), true);
  wheel(100);
  const zoom = commit();
  assert.ok(zoom < 6);
  assert.equal(port.scrollLeft, Math.round((2400 + 400) * zoom / 6 - 400));
  for (let i = 0; i < 10; i++) wheel(100, { ctrlKey: true });
  assert.equal(commit(), 1);
  assert.equal(port.scrollLeft, 0);
});

test("WebKit 捏合按起始比例缩放，忽略同一手势的重复滚轮，工具栏可接管", () => {
  const { port, send, wheel, commit, gestures } = fixture(2, 300);
  assert.equal(send("gesturestart", { scale: 1 }), true);
  send("gesturechange", { scale: 1.25 });
  assert.equal(commit(), 2.5);
  send("gesturechange", { scale: 1.5 });
  wheel(-40, { ctrlKey: true });
  assert.equal(commit(), 3);
  assert.equal(port.scrollLeft, 650);
  send("gestureend", { scale: 1.5 });
  assert.equal(gestures.commit(2), false);
  port.scrollLeft = 200;
  wheel(-60, { ctrlKey: true });
  const zoom = commit();
  assert.equal(port.scrollLeft, Math.round(600 * zoom / 2 - 400));
});

test("computeAutoTracksHeightPx 按实际轨道高度贴合并受上下限保护", () => {
  // 常规 5 轨标准窗高：紧贴内容不留大片黑空（明显小于旧 42%）
  assert.equal(computeAutoTracksHeightPx(870, 42, 229), 281);
  // 4 轨大屏：按实际轨道高度收拢到约 19%
  assert.equal(computeAutoTracksHeightPx(1340, 42, 205), 257);
  // 多轨上限夹紧至 48%
  assert.equal(computeAutoTracksHeightPx(900, 42, 480), 432);
  // 下限保护与非法/过小尺寸保护
  assert.equal(computeAutoTracksHeightPx(1000, 42, 80), 160);
  assert.equal(computeAutoTracksHeightPx(280, 42, 200), null);
  assert.equal(computeAutoTracksHeightPx(800, 0, 200), null);
  assert.equal(computeAutoTracksHeightPx(800, 42, 0), null);
});
