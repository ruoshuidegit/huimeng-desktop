import { test } from "node:test";
import assert from "node:assert/strict";
import { bindTimelineGestures } from "../src/timelineViewport.ts";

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

test("普通滚轮横移，横向触控板保留原生滚动，适配时可上下查看轨道", () => {
  assert.equal(fixture().wheel(40), false);
  const { port, wheel, commit, gestures } = fixture(3, 20);
  assert.equal(wheel(3, { deltaMode: 1 }), true);
  assert.equal(port.scrollLeft, 68);
  assert.equal(wheel(-20), true);
  assert.equal(port.scrollLeft, 48);
  assert.equal(wheel(2, { deltaX: 22 }), false);
  assert.equal(commit(), 3);
  gestures.dispose();
  assert.equal(wheel(-100, { ctrlKey: true }), false);
  assert.equal(wheel(20), false);
});

test("同帧多次缩放以指针下的时间点为准，紧随的滚动仍生效", () => {
  const { port, wheel, commit } = fixture();
  assert.equal(wheel(-80, { metaKey: true }), true);
  assert.equal(wheel(-80, { ctrlKey: true }), true);
  wheel(40);
  const zoom = commit();
  assert.ok(zoom > 1);
  assert.equal(port.scrollLeft, Math.round(400 * (zoom - 1) + 40));
  for (let i = 0; i < 100; i++) {
    wheel(-0.1, { ctrlKey: true });
    const value = commit();
    assert.ok(Math.abs(port.scrollLeft + 400 - (400 * zoom + 40) * value / zoom) <= 0.51);
  }
});

test("达到 600% 后横移再缩小，不使用旧偏移，缩至 100% 时回到开头", () => {
  const { port, wheel, commit } = fixture(6, 2100);
  wheel(-100, { metaKey: true });
  assert.equal(commit(), 6);
  wheel(300);
  wheel(100, { metaKey: true });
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
