import type { ProjectFile } from "./LocalEditor";

interface EditorState {
  viewMode: "home" | "studio";
  projectPath: string | null;
  project: ProjectFile | null;
}
interface Receipt {
  project_path: string;
  project: ProjectFile;
}

// Tauri 事件经 serde_json::Value，命令返回结构体。两条通道的 JSON 键序和 JS 引用不同。
function sameJson(a: unknown, b: unknown, parent = ""): boolean {
  if (a === b) return true;
  if (a === null || b === null || typeof a !== "object" || typeof b !== "object") return false;
  if (Array.isArray(a) || Array.isArray(b)) {
    return Array.isArray(a) && Array.isArray(b) && a.length === b.length && a.every((item, i) => sameJson(item, b[i]));
  }
  const keys = Object.keys(a);
  return keys.length === Object.keys(b).length && keys.every(key => {
    if (!Object.prototype.hasOwnProperty.call(b, key)) return false;
    const left = Reflect.get(a, key), right = Reflect.get(b, key);
    // 仅还原 Rust 明确为 f32 的样式参数及波形，避免把 1.056 与 1.055999994 的同一张卡判为过期。
    if (parent === "theme_overrides" && ["scale", "bg_alpha", "subtitle_size_ratio"].includes(key) &&
        typeof left === "number" && typeof right === "number") {
      return Math.fround(left) === Math.fround(right);
    }
    if (key === "waveform_peaks" && Array.isArray(left) && Array.isArray(right)) {
      return left.length === right.length && left.every((n, i) => Math.fround(n) === Math.fround(right[i]));
    }
    return sameJson(left, right, key);
  });
}

function sameProject(a: ProjectFile, b: ProjectFile) {
  return a === b || sameJson({ ...a, updated_at: b.updated_at }, b);
}

// 生成不推进 revision，采纳才推进。秒级 updated_at 不能单独证明是哪一份草案。
// 已通过事件同步时不再用命令返回的旧副本覆盖稍后收到的其他待审草案。
export function resolvePolishReceipt(
  base: EditorState, live: EditorState, result: Receipt,
  action: "generate" | "apply", draftId?: string,
): "install" | "synced" | "stale" {
  const before = base.project, current = live.project, next = result.project;
  if (!before || !current || !next || live.viewMode !== "studio" || !base.projectPath ||
    live.projectPath !== base.projectPath || result.project_path !== base.projectPath ||
    current.project_id !== before.project_id || next.project_id !== before.project_id ||
    next.revision !== before.revision + (action === "apply" ? 1 : 0)) return "stale";

  const draft = draftId && next.pending_drafts.find(item => item.draft_id === draftId);
  if (draftId && (!draft || draft.base_revision !== before.revision ||
    draft.status !== (action === "apply" ? "applied" : "pending"))) return "stale";

  if (current.revision === next.revision) {
    if (sameProject(current, next)) return "synced";
    if (draft && current.pending_drafts.some(item => item.draft_id === draftId && sameJson(item, draft))) {
      return "synced";
    }
  }
  return sameProject(current, before) ? "install" : "stale";
}
