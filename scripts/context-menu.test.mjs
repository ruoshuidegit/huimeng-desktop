import { test } from "node:test";
import assert from "node:assert/strict";
import {
  clampContextMenuPosition,
  computeDeleteFreedBytes,
  getRevealInFolderLabel,
  shouldAllowNativeContextMenu,
} from "../src/contextMenuModel.ts";

function el(tagName, attrs = {}, parentElement = null) {
  return {
    tagName,
    type: attrs.type,
    isContentEditable: attrs.isContentEditable ?? false,
    parentElement,
    getAttribute(name) {
      return Object.prototype.hasOwnProperty.call(attrs, name) ? attrs[name] : null;
    },
  };
}

test("shouldAllowNativeContextMenu allows editable inputs and contenteditable", () => {
  assert.equal(shouldAllowNativeContextMenu(el("TEXTAREA"), ""), true);
  assert.equal(shouldAllowNativeContextMenu(el("INPUT", { type: "text" }), ""), true);
  assert.equal(shouldAllowNativeContextMenu(el("INPUT", { type: "search" }), ""), true);
  assert.equal(shouldAllowNativeContextMenu(el("INPUT", { type: "password" }), ""), true);
  assert.equal(shouldAllowNativeContextMenu(el("INPUT"), ""), true);
  assert.equal(shouldAllowNativeContextMenu(el("INPUT", { type: "checkbox" }), ""), false);
  assert.equal(shouldAllowNativeContextMenu(el("INPUT", { type: "range" }), ""), false);
  const editableParent = el("DIV", { contenteditable: "true" });
  assert.equal(shouldAllowNativeContextMenu(el("SPAN", {}, editableParent), ""), true);
  assert.equal(shouldAllowNativeContextMenu(el("DIV", { isContentEditable: true }), ""), true);
});

test("shouldAllowNativeContextMenu blocks images/buttons/videos even with selection text", () => {
  assert.equal(shouldAllowNativeContextMenu(el("IMG"), ""), false);
  assert.equal(shouldAllowNativeContextMenu(el("IMG"), "selected text"), false);
  assert.equal(shouldAllowNativeContextMenu(el("VIDEO"), "selected text"), false);
  assert.equal(shouldAllowNativeContextMenu(el("CANVAS"), "selected text"), false);
  const btn = el("BUTTON");
  assert.equal(shouldAllowNativeContextMenu(el("SPAN", {}, btn), "selected text"), false);
  const svg = el("SVG");
  assert.equal(shouldAllowNativeContextMenu(el("PATH", {}, svg), "selected text"), false);
  assert.equal(shouldAllowNativeContextMenu(el("P"), "selected text"), true);
  assert.equal(shouldAllowNativeContextMenu(el("P"), "selected text", false), false);
  assert.equal(shouldAllowNativeContextMenu(el("P"), "selected text", true), true);
  assert.equal(shouldAllowNativeContextMenu(el("P"), "   "), false);
  assert.equal(shouldAllowNativeContextMenu(null, "selected"), true);
  assert.equal(shouldAllowNativeContextMenu(null, "selected", false), false);
  assert.equal(shouldAllowNativeContextMenu(null, ""), false);
});

test("clampContextMenuPosition keeps menus inside viewport margins", () => {
  assert.deepEqual(clampContextMenuPosition(100, 120, 200, 180, 1280, 800), {
    left: 100,
    top: 120,
  });
  assert.deepEqual(clampContextMenuPosition(1200, 760, 200, 180, 1280, 800), {
    left: 1072,
    top: 612,
  });
  assert.deepEqual(clampContextMenuPosition(-20, -10, 200, 180, 1280, 800), {
    left: 8,
    top: 8,
  });
  assert.deepEqual(clampContextMenuPosition(50, 50, 300, 400, 220, 260), {
    left: 8,
    top: 8,
  });
});

test("computeDeleteFreedBytes handles cloud cache flag and unreadable siblings", () => {
  const plan = {
    project_dir_bytes: 207,
    exclusive_cloud_cache_bytes: 95,
    unreadable_sibling_projects: 0,
  };
  assert.equal(computeDeleteFreedBytes(plan, true), 302);
  assert.equal(computeDeleteFreedBytes(plan, false), 207);
  assert.equal(
    computeDeleteFreedBytes({ ...plan, unreadable_sibling_projects: 1 }, true),
    207,
  );
});

test("getRevealInFolderLabel picks platform-appropriate wording", () => {
  assert.equal(getRevealInFolderLabel("Mozilla/5.0 (Macintosh; Intel Mac OS X)"), "在访达中显示");
  assert.equal(getRevealInFolderLabel("Mozilla/5.0 (Windows NT 10.0)"), "在资源管理器中显示");
  assert.equal(getRevealInFolderLabel("Mozilla/5.0 (X11; Linux x86_64)"), "在文件夹中显示");
});
