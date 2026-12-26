import { useState, type FormEvent } from "react";
import { Icon } from "./EditorIcon";
import { formatClock } from "./editorTools";
import { parseDesktopCopilotIntent, type CopilotContext } from "./aiCopilotModel";
import type { ScoreCue } from "./scorePlanModel";
import "./AiCopilotPanel.css";

interface CopilotMessage {
  id: string;
  role: "user" | "assistant";
  text: string;
  copyText?: string;
}

interface AiCopilotPanelProps {
  projectName: string;
  playheadMs: number;
  selectedClipId?: string | null;
  selectedClipCount: number;
  referencedCueIndex: number | null;
  referencedCue: ScoreCue | null;
  busy: boolean;
  onClearReference: () => void;
  onInspectReference: (index: number) => void;
  onSplitPlayhead: () => void;
  onAnalyzeRhythm: () => void;
  onSmartPolish: () => void;
  onPlanEpisodeScore: () => void;
  onAuditionCue: (cue: ScoreCue) => void;
  onUpdateCue: (index: number, patch: Partial<ScoreCue>) => Promise<void>;
  onOpenAgentConnector: () => void;
  onNotifyOk: (msg: string) => void;
  localCodexEnabled?: boolean;
}

export function AiCopilotPanel({
  projectName,
  playheadMs,
  selectedClipId,
  selectedClipCount,
  referencedCueIndex,
  referencedCue,
  busy,
  onClearReference,
  onInspectReference,
  onSplitPlayhead,
  onAnalyzeRhythm,
  onSmartPolish,
  onPlanEpisodeScore,
  onAuditionCue,
  onUpdateCue,
  onOpenAgentConnector,
  onNotifyOk,
  localCodexEnabled = false,
}: AiCopilotPanelProps) {
  const [input, setInput] = useState("");
  const [messages, setMessages] = useState<CopilotMessage[]>([]);

  const pushReply = (userText: string, replyText: string, copyText?: string) => {
    const seq = `${Date.now()}-${Math.random().toString(16).slice(2, 6)}`;
    setMessages((prev) => [
      ...prev.slice(-18),
      { id: `${seq}-u`, role: "user", text: userText },
      { id: `${seq}-a`, role: "assistant", text: replyText, copyText },
    ]);
  };

  async function runPrompt(rawText: string) {
    const trimmed = rawText.trim();
    if (!trimmed) return;
    const ctx: CopilotContext = {
      projectName,
      playheadMs,
      selectedClipId,
      selectedClipCount,
      referencedCueIndex,
      referencedCue,
    };
    const intent = parseDesktopCopilotIntent(trimmed, ctx);
    setInput("");
    switch (intent.kind) {
      case "blocked":
        pushReply(trimmed, intent.reason);
        return;
      case "split_playhead":
        onSplitPlayhead();
        pushReply(trimmed, `已在 ${formatClock(playheadMs)} 尝试分割当前片段（可按 ⌘Z 撤销）。`);
        return;
      case "analyze_rhythm":
        onAnalyzeRhythm();
        pushReply(trimmed, "已触发素材与节奏分析，完成后将在下方列出问题项。");
        return;
      case "smart_polish":
        onSmartPolish();
        pushReply(trimmed, "已触发一键精剪，生成草案后可预览效果并确认应用。");
        return;
      case "plan_episode_score":
        onPlanEpisodeScore();
        pushReply(trimmed, "已触发整集配乐规划。");
        return;
      case "tame_loud_cue":
        await onUpdateCue(intent.cueIndex, { gain: intent.nextGain, auto_mix: true });
        pushReply(
          trimmed,
          `已将第 ${intent.cueIndex + 1} 段配乐增益调低至 ${Math.round(intent.nextGain * 100)}% 并开启对白避让（可按 ⌘Z 撤销）。`,
        );
        return;
      case "lower_cue_gain":
        await onUpdateCue(intent.cueIndex, { gain: intent.nextGain });
        pushReply(
          trimmed,
          `已将第 ${intent.cueIndex + 1} 段配乐增益调整为 ${Math.round(intent.nextGain * 100)}%（可按 ⌘Z 撤销）。`,
        );
        return;
      case "enable_cue_automix":
        await onUpdateCue(intent.cueIndex, { auto_mix: true });
        pushReply(trimmed, `已为第 ${intent.cueIndex + 1} 段开启人声避让 / 自动混音（可按 ⌘Z 撤销）。`);
        return;
      case "toggle_cue_lock":
        await onUpdateCue(intent.cueIndex, { locked: intent.locked });
        pushReply(
          trimmed,
          `已${intent.locked ? "锁定" : "解锁"}第 ${intent.cueIndex + 1} 段配乐决策。`,
        );
        return;
      case "codex_handoff":
        pushReply(
          trimmed,
          localCodexEnabled
            ? "已整理脱敏后的时间轴上下文指令，可复制发送给本机 Codex 或外部 Agent 连接器。"
            : "已整理脱敏后的时间轴上下文指令，可复制给外部智能体或工作流继续处理。",
          intent.prompt,
        );
        return;
    }
  }

  function handleSubmit(e: FormEvent) {
    e.preventDefault();
    void runPrompt(input);
  }

  async function copyContext(text: string) {
    try {
      await navigator.clipboard.writeText(text);
      onNotifyOk("已复制脱敏上下文指令");
    } catch {
      onNotifyOk("请手动选中文本复制");
    }
  }

  return (
    <section className="hm-copilot" aria-label="AI 协同对话">
      {referencedCue && referencedCueIndex !== null ? (
        <div className="hm-copilot__loc is-cue">
          <button
            type="button"
            className="hm-copilot__loc-btn"
            title={`查看第 ${referencedCueIndex + 1} 段配乐属性`}
            onClick={() => onInspectReference(referencedCueIndex)}
          >
            <Icon name={referencedCue.locked ? "lock" : "music"} size={13} />
            <strong className="hm-ellipsis">
              第 {referencedCueIndex + 1} 段 · {referencedCue.title}
            </strong>
            <time>
              {formatClock(referencedCue.start_ms)}–{formatClock(referencedCue.end_ms)}
            </time>
          </button>
          <button
            type="button"
            className="hm-icon-btn"
            aria-label="清除配乐引用"
            title="清除引用"
            onClick={onClearReference}
          >
            <Icon name="close" size={13} />
          </button>
        </div>
      ) : (
        <div className="hm-copilot__loc">
          <Icon name="clock" size={13} />
          <strong className="hm-ellipsis">{projectName}</strong>
          <time>{formatClock(playheadMs)}</time>
          <span>已选 {selectedClipCount} 个片段</span>
        </div>
      )}

      <div className="hm-copilot__presets">
        {referencedCue && referencedCueIndex !== null ? (
          <>
            {!referencedCue.locked && !referencedCue.auto_mix && referencedCue.action !== "silence" && (
              <button
                type="button"
                className="hm-copilot__chip"
                disabled={busy}
                onClick={() => void runPrompt("开启人声避让")}
              >
                开启自动混音
              </button>
            )}
            {!referencedCue.locked && referencedCue.gain > 0 && referencedCue.action !== "silence" && (
              <button
                type="button"
                className="hm-copilot__chip"
                disabled={busy}
                onClick={() => void runPrompt("调低此段配乐")}
              >
                调低此段配乐
              </button>
            )}
            <button
              type="button"
              className="hm-copilot__chip"
              disabled={busy}
              onClick={() => onAuditionCue(referencedCue)}
            >
              试听此段
            </button>
          </>
        ) : (
          <>
            <button
              type="button"
              className="hm-copilot__chip"
              disabled={busy}
              onClick={() => void runPrompt("在此分割")}
            >
              在此分割
            </button>
            <button
              type="button"
              className="hm-copilot__chip"
              disabled={busy}
              onClick={() => void runPrompt("检查节奏")}
            >
              检查节奏
            </button>
            <button
              type="button"
              className="hm-copilot__chip"
              disabled={busy}
              onClick={() => void runPrompt("规划整集配乐")}
            >
              规划整集配乐
            </button>
          </>
        )}
      </div>

      {messages.length > 0 && (
        <ul className="hm-copilot__messages" aria-live="polite">
          {messages.map((msg) => (
            <li key={msg.id} className={`hm-copilot__msg is-${msg.role}`}>
              <p>{msg.text}</p>
              {msg.copyText && (
                <div className="hm-copilot__handoff">
                  <pre>{msg.copyText}</pre>
                  <div className="hm-action-pair">
                    <button
                      type="button"
                      className="hm-btn hm-btn-sm"
                      onClick={() => void copyContext(msg.copyText!)}
                    >
                      复制指令
                    </button>
                    <button
                      type="button"
                      className="hm-btn hm-btn-sm"
                      onClick={onOpenAgentConnector}
                    >
                      打开 Agent 连接器
                    </button>
                  </div>
                </div>
              )}
            </li>
          ))}
        </ul>
      )}

      <form className="hm-copilot__composer" onSubmit={handleSubmit}>
        <input
          type="text"
          value={input}
          disabled={busy}
          placeholder="描述剪辑需求，例如「把此处配乐调低一点」"
          aria-label="剪辑对话输入框"
          onChange={(e) => setInput(e.target.value)}
        />
        <button
          type="submit"
          className="hm-btn hm-btn-sm hm-btn-primary"
          disabled={busy || !input.trim()}
        >
          发送
        </button>
      </form>
    </section>
  );
}
