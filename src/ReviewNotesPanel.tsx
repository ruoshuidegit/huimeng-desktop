import { useMemo, useState } from "react";

export interface ReviewNote {
  note_id: string;
  created_revision: number;
  target_type: "range" | "clip" | "subtitle" | "score_cue" | "marker" | string;
  target_id?: string | null;
  start_ms: number;
  end_ms: number;
  category: "pacing" | "cut" | "subtitle" | "audio" | "music" | "visual" | "other" | string;
  comment: string;
  status: "open" | "addressed" | "dismissed" | string;
  author: string;
  resolved_by_draft_id?: string | null;
  created_at: string;
  updated_at: string;
}

interface ReviewNotesPanelProps {
  projectPath: string | null;
  notes: ReviewNote[];
  playheadMs: number;
  defaultRange?: { startMs: number; endMs: number } | null;
  defaultTarget?: { type: string; id: string } | null;
  quickOpen: boolean;
  onCloseQuick: () => void;
  onJumpMs: (ms: number) => void;
  onAddNote: (payload: {
    startMs: number;
    endMs: number;
    targetType: string;
    targetId: string | null;
    category: string;
    comment: string;
  }) => Promise<void>;
  onResolveNote: (noteId: string, status: "open" | "addressed" | "dismissed") => Promise<void>;
  onCopyPendingSummary: (text: string) => void;
  onSendToAi?: (openNotes: ReviewNote[]) => void;
}

const STATUS_LABELS: Record<string, string> = {
  open: "待处理",
  addressed: "已处理",
  dismissed: "已忽略",
};

const CATEGORY_LABELS: Record<string, string> = {
  pacing: "节奏",
  cut: "切点",
  subtitle: "字幕",
  audio: "声音",
  music: "配乐",
  visual: "画面",
  other: "其他",
};

function fmtMs(ms: number): string {
  const sec = Math.floor(ms / 1000);
  const m = Math.floor(sec / 60);
  const s = sec % 60;
  const rem = Math.floor(ms % 1000);
  return `${String(m).padStart(2, "0")}:${String(s).padStart(2, "0")}.${String(rem).padStart(3, "0")}`;
}

export function ReviewNotesPanel({
  projectPath,
  notes,
  playheadMs,
  defaultRange,
  defaultTarget,
  quickOpen,
  onCloseQuick,
  onJumpMs,
  onAddNote,
  onResolveNote,
  onCopyPendingSummary,
  onSendToAi,
}: ReviewNotesPanelProps) {
  const [filter, setFilter] = useState<"open" | "addressed" | "dismissed" | "all">("open");
  const [comment, setComment] = useState("");
  const [category, setCategory] = useState("cut");
  const [submitting, setSubmitting] = useState(false);

  const visibleNotes = useMemo(
    () => (filter === "all" ? notes : notes.filter((n) => n.status === filter)),
    [notes, filter],
  );
  const openNotes = useMemo(() => notes.filter((n) => n.status === "open"), [notes]);

  const handleSubmit = async () => {
    const clean = comment.trim();
    if (!clean || submitting) return;
    setSubmitting(true);
    try {
      const startMs = defaultRange ? defaultRange.startMs : Math.max(0, Math.round(playheadMs));
      const endMs = defaultRange ? Math.max(startMs, defaultRange.endMs) : startMs;
      await onAddNote({
        startMs,
        endMs,
        targetType: defaultTarget?.type || "range",
        targetId: defaultTarget?.id || null,
        category,
        comment: clean,
      });
      setComment("");
      onCloseQuick();
    } finally {
      setSubmitting(false);
    }
  };

  const handleCopy = () => {
    const ids = openNotes.map((n) => n.note_id).join(", ");
    onCopyPendingSummary(
      `请使用 huimeng edit review list --status open 读取以下未处理批注并按 ID 提交返修草案：工程=${projectPath || "-"}，note_ids=[${ids}]`,
    );
  };

  if (!quickOpen && notes.length === 0) {
    return null;
  }

  return (
    <section
      aria-label="审片批注"
      style={{
        display: "flex",
        flexDirection: "column",
        gap: "8px",
        padding: "8px 10px",
        background: "#111216",
        border: "1px solid #2b2f3a",
        borderRadius: "8px",
        fontSize: "12px",
      }}
    >
      <div style={{ display: "flex", alignItems: "center", justifyContent: "space-between", gap: "6px" }}>
        <strong>审片批注（{openNotes.length} 待处理）</strong>
        <div style={{ display: "flex", gap: "4px", flexWrap: "wrap" }}>
          {onSendToAi && (
            <button
              type="button"
              className="hm-btn hm-btn-sm hm-btn-primary"
              disabled={!openNotes.length}
              onClick={() => onSendToAi(openNotes)}
            >
              一键交给 AI 协同返修
            </button>
          )}
          <button type="button" className="hm-btn hm-btn-sm" disabled={!openNotes.length} onClick={handleCopy}>
            复制待改清单
          </button>
          <select
            aria-label="筛选批注状态"
            value={filter}
            onChange={(e) => setFilter(e.target.value as typeof filter)}
            style={{ background: "#181a20", color: "#dce1ea", border: "1px solid #2b2f3a", borderRadius: "4px" }}
          >
            <option value="open">待处理</option>
            <option value="addressed">已处理</option>
            <option value="dismissed">已忽略</option>
            <option value="all">全部</option>
          </select>
        </div>
      </div>

      {quickOpen && (
        <div style={{ display: "flex", flexDirection: "column", gap: "6px", padding: "6px", background: "#181a20", borderRadius: "6px" }}>
          <div style={{ display: "flex", alignItems: "center", justifyContent: "space-between", color: "#a7afbe" }}>
            <span>
              打标位置：{fmtMs(defaultRange ? defaultRange.startMs : playheadMs)}
              {defaultRange && defaultRange.endMs > defaultRange.startMs ? ` - ${fmtMs(defaultRange.endMs)}` : ""}
            </span>
            <select
              aria-label="批注分类"
              value={category}
              onChange={(e) => setCategory(e.target.value)}
              style={{ background: "#111216", color: "#dce1ea", border: "1px solid #2b2f3a", borderRadius: "4px" }}
            >
              {Object.entries(CATEGORY_LABELS).map(([k, v]) => (
                <option key={k} value={k}>
                  {v}
                </option>
              ))}
            </select>
          </div>
          <input
            type="text"
            autoFocus
            maxLength={500}
            value={comment}
            placeholder="输入修改意见，回车提交（例如：这句结尾空拍太长，收紧 0.3s）"
            onChange={(e) => setComment(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Enter") {
                e.preventDefault();
                void handleSubmit();
              } else if (e.key === "Escape") {
                e.preventDefault();
                onCloseQuick();
              }
            }}
            style={{
              padding: "6px 8px",
              background: "#090a0d",
              color: "#f5f7fa",
              border: "1px solid #5ea1ff",
              borderRadius: "4px",
            }}
          />
          <div style={{ display: "flex", justifyContent: "flex-end", gap: "6px" }}>
            <button type="button" className="hm-btn hm-btn-sm" onClick={onCloseQuick}>
              取消
            </button>
            <button
              type="button"
              className="hm-btn hm-btn-sm hm-btn-primary"
              disabled={!comment.trim() || submitting}
              onClick={() => void handleSubmit()}
            >
              保存批注
            </button>
          </div>
        </div>
      )}

      {visibleNotes.length > 0 && (
        <ul style={{ listStyle: "none", margin: 0, padding: 0, display: "flex", flexDirection: "column", gap: "6px", maxHeight: "180px", overflowY: "auto" }}>
          {visibleNotes.map((n) => (
            <li
              key={n.note_id}
              style={{
                padding: "6px 8px",
                background: "#181a20",
                borderRadius: "6px",
                display: "flex",
                flexDirection: "column",
                gap: "4px",
              }}
            >
              <div style={{ display: "flex", alignItems: "center", justifyContent: "space-between", gap: "6px" }}>
                <button
                  type="button"
                  onClick={() => onJumpMs(n.start_ms)}
                  style={{ background: "none", border: "none", color: "#5ea1ff", cursor: "pointer", padding: 0, fontSize: "12px" }}
                >
                  {fmtMs(n.start_ms)} · {CATEGORY_LABELS[n.category] || n.category}
                </button>
                <span style={{ color: n.status === "open" ? "#f5b544" : "#858d9d" }}>
                  {STATUS_LABELS[n.status] || n.status}
                </span>
              </div>
              <div style={{ color: "#dce1ea", lineHeight: 1.4 }}>{n.comment}</div>
              <div style={{ display: "flex", gap: "6px" }}>
                {n.status === "open" ? (
                  <>
                    <button type="button" className="hm-btn hm-btn-sm" onClick={() => void onResolveNote(n.note_id, "addressed")}>
                      标为已处理
                    </button>
                    <button type="button" className="hm-btn hm-btn-sm" onClick={() => void onResolveNote(n.note_id, "dismissed")}>
                      忽略
                    </button>
                  </>
                ) : (
                  <button type="button" className="hm-btn hm-btn-sm" onClick={() => void onResolveNote(n.note_id, "open")}>
                    重新打开
                  </button>
                )}
              </div>
            </li>
          ))}
        </ul>
      )}
    </section>
  );
}
