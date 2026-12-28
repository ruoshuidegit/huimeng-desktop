export interface ContextMenuTargetLike {
  tagName?: string;
  type?: string;
  isContentEditable?: boolean;
  getAttribute?: (name: string) => string | null;
  parentElement?: ContextMenuTargetLike | null;
}

const TEXT_INPUT_TYPES = new Set([
  "",
  "text",
  "search",
  "url",
  "email",
  "password",
  "tel",
  "number",
]);

const NON_SELECTION_TAGS = new Set([
  "IMG",
  "VIDEO",
  "AUDIO",
  "CANVAS",
  "SVG",
  "PATH",
  "CIRCLE",
  "RECT",
  "LINE",
  "POLYGON",
  "POLYLINE",
  "BUTTON",
]);

function asTargetLike(target: EventTarget | null): ContextMenuTargetLike | null {
  if (!target || typeof target !== "object") return null;
  const candidate = target as ContextMenuTargetLike;
  if (typeof candidate.tagName !== "string" && !candidate.parentElement) {
    return null;
  }
  return candidate;
}

function isEditableElement(el: ContextMenuTargetLike): boolean {
  const tag = (el.tagName || "").toUpperCase();
  if (tag === "TEXTAREA") return true;
  if (el.isContentEditable === true) return true;
  const ce = el.getAttribute?.("contenteditable");
  if (ce !== null && ce !== undefined) {
    const norm = ce.toLowerCase();
    if (norm === "" || norm === "true" || norm === "plaintext-only") return true;
  }
  if (tag === "INPUT") {
    const rawType = (el.getAttribute?.("type") ?? el.type ?? "text").toLowerCase();
    return TEXT_INPUT_TYPES.has(rawType);
  }
  return false;
}

export function shouldAllowNativeContextMenu(
  target: EventTarget | null,
  selectionText: string,
  selectionContainsTarget = true,
): boolean {
  let current = asTargetLike(target);
  let sawBlockedSelectionHost = false;

  while (current) {
    if (isEditableElement(current)) return true;
    const tag = (current.tagName || "").toUpperCase();
    if (NON_SELECTION_TAGS.has(tag)) {
      sawBlockedSelectionHost = true;
    }
    current = current.parentElement ?? null;
  }

  if (sawBlockedSelectionHost) return false;
  return selectionContainsTarget && selectionText.trim().length > 0;
}

export function hasSelectionContainingTarget(
  target: EventTarget | null,
): { text: string; containsTarget: boolean } {
  if (typeof window === "undefined") {
    return { text: "", containsTarget: false };
  }
  const sel = window.getSelection?.();
  const text = sel?.toString() || "";
  if (!sel || !text.trim()) {
    return { text: "", containsTarget: false };
  }
  if (!target || typeof Node === "undefined" || !(target instanceof Node)) {
    return { text, containsTarget: false };
  }
  let containsTarget = false;
  try {
    containsTarget = sel.containsNode(target, true);
  } catch {
    containsTarget = false;
  }
  return { text, containsTarget };
}

export function clampContextMenuPosition(
  x: number,
  y: number,
  menuWidth: number,
  menuHeight: number,
  viewportWidth: number,
  viewportHeight: number,
  margin = 8,
): { left: number; top: number } {
  const safeX = Number.isFinite(x) ? x : margin;
  const safeY = Number.isFinite(y) ? y : margin;
  const safeMenuW = Number.isFinite(menuWidth) && menuWidth > 0 ? menuWidth : 0;
  const safeMenuH = Number.isFinite(menuHeight) && menuHeight > 0 ? menuHeight : 0;
  const safeVpW = Number.isFinite(viewportWidth) && viewportWidth > 0 ? viewportWidth : 1024;
  const safeVpH = Number.isFinite(viewportHeight) && viewportHeight > 0 ? viewportHeight : 768;

  const maxLeft = Math.max(margin, safeVpW - safeMenuW - margin);
  const maxTop = Math.max(margin, safeVpH - safeMenuH - margin);
  return {
    left: Math.round(Math.max(margin, Math.min(safeX, maxLeft))),
    top: Math.round(Math.max(margin, Math.min(safeY, maxTop))),
  };
}

export function computeDeleteFreedBytes(
  plan: {
    project_dir_bytes: number;
    exclusive_cloud_cache_bytes: number;
    unreadable_sibling_projects: number;
  },
  includeCloudCache: boolean,
): number {
  const projBytes = Math.max(0, Number.isFinite(plan.project_dir_bytes) ? plan.project_dir_bytes : 0);
  const cloudBytes =
    includeCloudCache && plan.unreadable_sibling_projects === 0
      ? Math.max(0, Number.isFinite(plan.exclusive_cloud_cache_bytes) ? plan.exclusive_cloud_cache_bytes : 0)
      : 0;
  return projBytes + cloudBytes;
}

export function getRevealInFolderLabel(userAgent = ""): string {
  const ua = userAgent || (typeof navigator !== "undefined" ? navigator.userAgent : "");
  if (/mac|darwin/i.test(ua)) return "在访达中显示";
  if (/win/i.test(ua)) return "在资源管理器中显示";
  return "在文件夹中显示";
}
