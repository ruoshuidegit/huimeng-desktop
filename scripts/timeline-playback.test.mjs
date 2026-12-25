import { test } from "node:test";
import assert from "node:assert/strict";
import { playbackError, playbackRuns, positionVideo, primeDeferredVideo } from "../src/timelinePlayback.ts";

test("用户点播时同步准备延后出画的播放器，不提前出声或改变入点", () => {
  for (const muted of [false, true]) {
    const calls = [];
    const video = {
      paused: true, muted, currentTime: 1.75,
      play() {
        calls.push(["play", this.muted]);
        this.paused = false;
        return Promise.reject(new DOMException("已暂停", "AbortError"));
      },
      pause() { calls.push(["pause", this.muted]); this.paused = true; },
    };
    primeDeferredVideo(video);
    assert.deepEqual(calls, [["play", true], ["pause", true]]);
    assert.equal(video.paused, true);
    assert.equal(video.muted, muted);
    assert.equal(video.currentTime, 1.75);
  }
});

test("备用播放器未挂载、已有错误或正在播放时不打断它", () => {
  primeDeferredVideo(null);
  primeDeferredVideo({ paused: true, error: { code: 3 } });
  primeDeferredVideo({ paused: false });
});

test("WebKit 拒绝播放或试听时给出对应重试操作，其他异常不误报权限问题", () => {
  const denied = new DOMException("The request is not allowed by the user agent", "NotAllowedError");
  assert.match(playbackError(denied, "播放"), /点击「播放」重试/);
  assert.match(playbackError(denied, "试听"), /点击「试听」重试/);
  assert.match(playbackError(new Error("decode failed"), "播放"), /检查素材/);
});

function clip(start_ms, source_in_ms, speed = 1, media_id = "a") {
  return { start_ms, source_in_ms, speed, media_id, duration_ms: 1000 };
}

test("连续切点沿用解码器，预载直接指向下一个不连续的入点", () => {
  const clips = [clip(0, 0), clip(1000, 1000, 1.2505), clip(2000, 2251),
    clip(3000, 0, 1, "b"), clip(4000, 3251), clip(5000, 6000)];
  const runs = playbackRuns(clips);
  assert.equal(runs[0], runs[1]);
  assert.equal(runs[1], runs[2]);
  assert.equal(runs[0].next, clips[3]);
  assert.equal(runs[3].next, clips[4]);
  assert.equal(runs[4].next, clips[5]);
  assert.deepEqual(runs.map(r => r.slot), [0, 0, 0, 1, 0, 1]);
  assert.equal(runs[5].next, undefined);
});

test("主轨空隙、源时间跳跃和换文件均不能当作连续播放", () => {
  const runs = playbackRuns([clip(0, 300), clip(1200, 1300), clip(2200, 2304), clip(3200, 3304, 1, "b")]);
  assert.deepEqual(runs.map(r => r.slot), [0, 1, 0, 1]);
  assert.deepEqual(playbackRuns([]), []);
});

test("自动跨段只更新速度，手工定位和预载按变速源时间计算", () => {
  const video = { currentTime: 1.517, playbackRate: 1, duration: 4 };
  const next = clip(2000, 1500, 1.25);
  positionVideo(video, next, 2000, true);
  assert.equal(video.currentTime, 1.517);
  assert.equal(video.playbackRate, 1.25);
  positionVideo(video, next, 2000);
  assert.equal(video.currentTime, 1.5);
  positionVideo(video, next, 2400);
  assert.equal(video.currentTime, 2);
  positionVideo(video, next, 1300);
  assert.equal(video.currentTime, 1.5);
});

test("原声时钟在容差内不触发解码器回跳，偏差过大才校正", () => {
  const video = { currentTime: 1.55, playbackRate: 1, duration: 4 };
  const next = clip(2000, 1500);
  positionVideo(video, next, 2000, false, 0.085);
  assert.equal(video.currentTime, 1.55);
  positionVideo(video, next, 2400, false, 0.085);
  assert.equal(video.currentTime, 1.9);
});
