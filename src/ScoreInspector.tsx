import { useEffect, useMemo, useState } from "react";
import { Icon } from "./EditorIcon";
import { formatClock } from "./editorTools";
import {
  applyCueAction,
  moveCueBoundary,
  SCORE_ACTION_LABELS,
  SCORE_ACTIONS,
  SCORE_PROFILE_LIMITS,
  splitScoreCue,
  usesMusic,
  validateScoreCues,
  type ProjectScore,
  type ScoreCue,
  type ScorePlan,
  type ScoreProfile,
} from "./scorePlanModel";
import "./ScoreRail.css";

interface ScoreInspectorProps {
  plan: ScorePlan;
  selectedIndex: number;
  totalDurationMs: number;
  playheadMs: number;
  busy: boolean;
  onSelectIndex: (index: number, seekMs?: number) => void;
  onAudition: (cue: ScoreCue) => void;
  onReference?: (index: number) => void;
  onSavePlan: (next: ScorePlan | null) => Promise<void>;
}

export function ScoreInspector({
  plan,
  selectedIndex,
  totalDurationMs,
  playheadMs,
  busy,
  onSelectIndex,
  onAudition,
  onReference,
  onSavePlan,
}: ScoreInspectorProps) {
  const [draftCues, setDraftCues] = useState<ScoreCue[]>(plan.cues);
  const [error, setError] = useState("");
  const planJson = useMemo(() => JSON.stringify(plan.cues), [plan.cues]);

  useEffect(() => {
    setDraftCues(plan.cues);
    setError("");
  }, [planJson]);

  const idx = Math.max(0, Math.min(draftCues.length - 1, selectedIndex));
  const cue = draftCues[idx];
  if (!cue) return null;

  const dirty = JSON.stringify(draftCues) !== planJson;
  const validationError = validateScoreCues(draftCues, totalDurationMs);

  function updateCue(patch: Partial<ScoreCue>) {
    if (cue.locked && patch.locked !== false) return;
    setDraftCues((prev) => prev.map((c, i) => (i === idx ? { ...c, ...patch } : c)));
    setError("");
  }

  function changeBoundary(isStart: boolean, nextMs: number) {
    const rounded = Math.max(0, Math.round(nextMs));
    if (isStart && draftCues[idx - 1]?.end_ms === cue.start_ms) {
      setDraftCues(moveCueBoundary(draftCues, idx, rounded));
    } else if (!isStart && draftCues[idx + 1]?.start_ms === cue.end_ms) {
      setDraftCues(moveCueBoundary(draftCues, idx + 1, rounded));
    } else {
      updateCue(isStart ? { start_ms: rounded } : { end_ms: rounded });
    }
    setError("");
  }

  function handleSplit() {
    const split = splitScoreCue(draftCues, idx, playheadMs);
    if (split === draftCues) {
      setError("请将播放头移至本段中间（避开淡入区与锁定段）后再拆分");
      return;
    }
    setDraftCues(split);
    onSelectIndex(idx + 1);
    setError("");
  }

  function handleDelete() {
    if (cue.locked || draftCues.length <= 1) return;
    const next = draftCues.filter((_, i) => i !== idx);
    setDraftCues(next);
    onSelectIndex(Math.max(0, idx - 1));
    setError("");
  }

  async function commit() {
    if (validationError || busy) return;
    try {
      await onSavePlan({ ...plan, cues: draftCues });
      setError("");
    } catch (e) {
      setError(e instanceof Error ? e.message : "保存配乐决策失败");
    }
  }

  return (
    <section className="hm-score-inspector" aria-label="配乐决策属性">
      <div className="hm-inspector-head">
        <h3>配乐决策属性</h3>
        <span className="hm-meta-chip">
          {formatClock(cue.start_ms)} – {formatClock(cue.end_ms)}
        </span>
      </div>

      <div className="hm-score-picker">
        <button
          type="button"
          className="hm-icon-btn"
          disabled={idx === 0}
          aria-label="上一段"
          onClick={() => onSelectIndex(idx - 1, draftCues[idx - 1].start_ms)}
        >
          <Icon name="prev" size={14} />
        </button>
        <select
          aria-label="选择配乐决策段"
          value={idx}
          onChange={(e) => {
            const nextIdx = Number(e.target.value);
            onSelectIndex(nextIdx, draftCues[nextIdx]?.start_ms);
          }}
        >
          {draftCues.map((c, i) => (
            <option key={`${i}-${c.start_ms}`} value={i}>
              {String(i + 1).padStart(2, "0")} / {draftCues.length} · {c.title}
            </option>
          ))}
        </select>
        <button
          type="button"
          className="hm-icon-btn"
          disabled={idx >= draftCues.length - 1}
          aria-label="下一段"
          onClick={() => onSelectIndex(idx + 1, draftCues[idx + 1].start_ms)}
        >
          <Icon name="next" size={14} />
        </button>
        <button
          type="button"
          className="hm-icon-btn"
          aria-pressed={cue.locked}
          title={cue.locked ? "解锁本段" : "锁定本段"}
          aria-label={cue.locked ? "解锁本段" : "锁定本段"}
          disabled={busy}
          onClick={() => updateCue({ locked: !cue.locked })}
        >
          <Icon name={cue.locked ? "lock" : "unlock"} size={14} />
        </button>
      </div>

      <div className="hm-score-actions" role="group" aria-label="配乐动作">
        {SCORE_ACTIONS.map((action) => (
          <button
            key={action}
            type="button"
            className={`is-${action}`}
            aria-pressed={cue.action === action}
            disabled={busy || cue.locked}
            onClick={() => updateCue(applyCueAction(cue, action))}
          >
            {SCORE_ACTION_LABELS[action]}
          </button>
        ))}
      </div>

      <div className="hm-time-pair">
        <label className="hm-field">
          <span>起始（秒）</span>
          <input
            type="number"
            min={0}
            max={totalDurationMs / 1000}
            step={0.1}
            disabled={busy || cue.locked}
            value={(cue.start_ms / 1000).toFixed(2)}
            onChange={(e) => {
              const v = Number(e.target.value);
              if (Number.isFinite(v)) changeBoundary(true, v * 1000);
            }}
          />
        </label>
        <label className="hm-field">
          <span>结束（秒）</span>
          <input
            type="number"
            min={0}
            max={totalDurationMs / 1000}
            step={0.1}
            disabled={busy || cue.locked}
            value={(cue.end_ms / 1000).toFixed(2)}
            onChange={(e) => {
              const v = Number(e.target.value);
              if (Number.isFinite(v)) changeBoundary(false, v * 1000);
            }}
          />
        </label>
      </div>

      <div className="hm-action-pair">
        <button
          type="button"
          className="hm-btn hm-btn-sm hm-flex-1"
          disabled={busy}
          onClick={() => onAudition(cue)}
        >
          <Icon name="play" size={12} />试听 {((cue.end_ms - cue.start_ms) / 1000).toFixed(1)}s
        </button>
        <button
          type="button"
          className="hm-btn hm-btn-sm"
          disabled={busy || cue.locked}
          onClick={handleSplit}
        >
          <Icon name="split" size={13} />拆分
        </button>
      </div>

      {usesMusic(cue.action) && (
        <>
          <label className="hm-check-row">
            <input
              type="checkbox"
              checked={cue.auto_mix}
              disabled={busy || cue.locked}
              onChange={(e) =>
                updateCue({
                  auto_mix: e.target.checked,
                  gain: e.target.checked ? Math.min(0.32, cue.gain || 0.3) : cue.gain,
                })
              }
            />
            <span>自动混音与对白避让</span>
          </label>
          <label className="hm-mix-row">
            <span className="hm-mix-head">
              <span>配乐音量</span>
              <strong>{Math.round(cue.gain * 100)}%</strong>
            </span>
            <input
              type="range"
              min={0}
              max={100}
              step={1}
              disabled={busy || cue.locked}
              value={Math.round(cue.gain * 100)}
              onChange={(e) => updateCue({ gain: Number(e.target.value) / 100 })}
            />
          </label>
          <label className="hm-field">
            <span>配乐提示词</span>
            <textarea
              rows={2}
              maxLength={800}
              disabled={busy || cue.locked}
              value={cue.music_prompt}
              placeholder="描述配器、情绪与节奏走向"
              onChange={(e) => updateCue({ music_prompt: e.target.value })}
            />
          </label>
          <details className="hm-media-fold">
            <summary>
              淡入 / 恢复 · {cue.fade_in_ms} / {cue.return_ms} ms
            </summary>
            <div className="hm-time-pair">
              <label className="hm-field">
                <span>淡入 (ms)</span>
                <input
                  type="number"
                  min={0}
                  max={5000}
                  step={50}
                  disabled={busy || cue.locked}
                  value={cue.fade_in_ms}
                  onChange={(e) =>
                    updateCue({ fade_in_ms: Math.max(0, Math.min(5000, Number(e.target.value) || 0)) })
                  }
                />
              </label>
              <label className="hm-field">
                <span>恢复 (ms)</span>
                <input
                  type="number"
                  min={0}
                  max={5000}
                  step={50}
                  disabled={busy || cue.locked}
                  value={cue.return_ms}
                  onChange={(e) =>
                    updateCue({ return_ms: Math.max(0, Math.min(5000, Number(e.target.value) || 0)) })
                  }
                />
              </label>
            </div>
          </details>
        </>
      )}

      <label className="hm-field">
        <span>标题</span>
        <input
          type="text"
          maxLength={80}
          disabled={busy || cue.locked}
          value={cue.title}
          onChange={(e) => updateCue({ title: e.target.value })}
        />
      </label>
      <label className="hm-field">
        <span>决策理由</span>
        <textarea
          rows={2}
          maxLength={300}
          disabled={busy || cue.locked}
          value={cue.reason}
          onChange={(e) => updateCue({ reason: e.target.value })}
        />
      </label>

      {(validationError || error) && (
        <p className="hm-score-error" role="alert">
          {validationError || error}
        </p>
      )}

      <div className="hm-action-pair">
        {onReference && (
          <button
            type="button"
            className="hm-btn hm-btn-sm"
            disabled={busy}
            onClick={() => onReference(idx)}
          >
            <Icon name="magic" size={13} />引用到 AI
          </button>
        )}
        <button
          type="button"
          className="hm-btn hm-btn-sm"
          disabled={busy || cue.locked || draftCues.length <= 1}
          onClick={handleDelete}
        >
          删除本段
        </button>
        <button
          type="button"
          className="hm-btn hm-btn-sm hm-btn-danger"
          disabled={busy}
          onClick={() => void onSavePlan(null)}
        >
          移除方案
        </button>
      </div>

      {dirty && (
        <div className="hm-action-pair">
          <button
            type="button"
            className="hm-btn hm-btn-sm"
            disabled={busy}
            onClick={() => {
              setDraftCues(plan.cues);
              setError("");
            }}
          >
            放弃
          </button>
          <button
            type="button"
            className="hm-btn hm-btn-sm hm-btn-primary hm-flex-1"
            disabled={busy || Boolean(validationError)}
            onClick={() => void commit()}
          >
            保存配乐决策
          </button>
        </div>
      )}
    </section>
  );
}

const EMPTY_PROFILE: ScoreProfile = { era: "", genre: "", style: "", tone: "", palette: "" };

export interface EpScorePlanSummary {
  batch_id: string;
  provider: string;
  mode_name: string;
  available: boolean;
  episode_arc: string;
  add_cue_count: number;
  silence_cue_count: number;
  reused_cue_count?: number;
  new_generation_count?: number;
  saved_credits_estimate?: number;
  estimated_credits: number;
  max_credits: number;
  cues: Array<{
    action: string;
    start_ms: number;
    end_ms: number;
    duration_s: number;
    title: string;
    reason: string;
    job_id?: string;
    already_done?: boolean;
    reuse_source?: string | null;
  }>;
}

interface ProjectScoreCardProps {
  totalDurationMs: number;
  scorePlan: ScorePlan | null | undefined;
  projectScore: ProjectScore | null | undefined;
  epScoreMaxCues: number;
  epScoreReuseMode: "reuse_first" | "library_only" | "fresh";
  epScorePlan: EpScorePlanSummary | null;
  epScoreSelected: Record<string, boolean>;
  scoreConfigured: boolean;
  busy: boolean;
  onChangeMaxCues: (n: number) => void;
  onChangeReuseMode: (m: "reuse_first" | "library_only" | "fresh") => void;
  onToggleEpCue: (jobId: string, checked: boolean) => void;
  onPlanEpisode: () => void;
  onRunBatch: () => void;
  onEditCues: () => void;
  onSaveProfile: (next: ProjectScore) => Promise<void>;
}

export function ProjectScoreCard({
  totalDurationMs,
  scorePlan,
  projectScore,
  epScoreMaxCues,
  epScoreReuseMode,
  epScorePlan,
  epScoreSelected,
  scoreConfigured,
  busy,
  onChangeMaxCues,
  onChangeReuseMode,
  onToggleEpCue,
  onPlanEpisode,
  onRunBatch,
  onEditCues,
  onSaveProfile,
}: ProjectScoreCardProps) {
  const [editingProfile, setEditingProfile] = useState(false);
  const [draftProfile, setDraftProfile] = useState<ScoreProfile>(
    projectScore?.profile ?? EMPTY_PROFILE,
  );

  useEffect(() => {
    setDraftProfile(projectScore?.profile ?? EMPTY_PROFILE);
  }, [projectScore]);

  const profileSummary = projectScore?.profile
    ? [
        projectScore.profile.era,
        projectScore.profile.genre,
        projectScore.profile.style,
        projectScore.profile.tone,
      ]
        .filter((s) => s.trim())
        .join(" · ")
    : "";

  return (
    <div className="hm-pane-stack">
      <section className="hm-score-card">
        <div className="hm-score-card__head">
          <strong>
            <Icon name="magic" size={13} />整集一键智能配乐
          </strong>
          {scorePlan?.cues?.length ? (
            <button type="button" className="hm-link-btn" onClick={onEditCues}>
              编辑区间 ({scorePlan.cues.length})
            </button>
          ) : null}
        </div>
        <div className="hm-score-card__selects">
          <select
            aria-label="整集配乐段数"
            value={epScoreMaxCues}
            disabled={busy}
            onChange={(e) => onChangeMaxCues(Number(e.target.value))}
          >
            {[6, 7, 8, 10, 12].map((n) => (
              <option key={n} value={n}>
                {n} 段配乐
              </option>
            ))}
          </select>
          <select
            aria-label="配乐复用策略"
            value={epScoreReuseMode}
            disabled={busy}
            onChange={(e) =>
              onChangeReuseMode(e.target.value as "reuse_first" | "library_only" | "fresh")
            }
          >
            <option value="reuse_first">智能复用</option>
            <option value="library_only">仅用曲库（0积分）</option>
            <option value="fresh">全新生成</option>
          </select>
        </div>
        <button
          type="button"
          className="hm-btn hm-btn-sm hm-btn-full"
          disabled={busy || totalDurationMs <= 0}
          onClick={onPlanEpisode}
        >
          规划整集配乐
        </button>

        {epScorePlan && (
          <div className="hm-score-card__cues">
            <p className="hm-score-card__summary">
              {epScorePlan.mode_name} · {epScorePlan.episode_arc}
            </p>
            {epScorePlan.cues
              .filter((c) => c.action === "add" || c.action === "replace")
              .map((cue) => (
                <label key={cue.job_id || `${cue.start_ms}`} className="hm-check-row">
                  <input
                    type="checkbox"
                    checked={!cue.job_id || epScoreSelected[cue.job_id] !== false}
                    disabled={busy}
                    onChange={(e) => cue.job_id && onToggleEpCue(cue.job_id, e.target.checked)}
                  />
                  <span className="hm-ellipsis" title={cue.reason}>
                    {formatClock(cue.start_ms)} · {cue.title}
                  </span>
                </label>
              ))}
            <button
              type="button"
              className="hm-btn hm-btn-sm hm-btn-primary hm-btn-full"
              disabled={busy || ((epScorePlan.new_generation_count ?? 0) > 0 && !scoreConfigured)}
              onClick={onRunBatch}
            >
              {(epScorePlan.new_generation_count ?? 0) === 0
                ? "零积分落轨整集配乐"
                : "确认生成整集配乐"}
            </button>
          </div>
        )}
      </section>

      <section className="hm-score-card">
        <div className="hm-score-card__head">
          <strong>
            <Icon name="music" size={13} />配乐方案 · {formatClock(totalDurationMs)}
          </strong>
          <button
            type="button"
            className="hm-link-btn"
            onClick={() => setEditingProfile((v) => !v)}
          >
            {editingProfile ? "收起定调" : "编辑定调"}
          </button>
        </div>
        {!editingProfile ? (
          <p className="hm-score-card__summary">
            {profileSummary
              ? `全剧定调 · ${profileSummary}${projectScore?.profile?.palette ? ` · ${projectScore.profile.palette}` : ""}`
              : "尚未设置全剧配乐定调。拉取云端工程或导入剧本后自动生成。"}
          </p>
        ) : (
          <div className="hm-pane-stack">
            {(
              [
                ["era", "时代背景"],
                ["genre", "剧集题材"],
                ["style", "音乐风格"],
                ["tone", "情绪基调"],
                ["palette", "配器方向"],
              ] as const
            ).map(([key, label]) => (
              <label key={key} className="hm-field">
                <span>{label}</span>
                <input
                  type="text"
                  maxLength={SCORE_PROFILE_LIMITS[key]}
                  disabled={busy}
                  value={draftProfile[key]}
                  onChange={(e) =>
                    setDraftProfile((prev) => ({ ...prev, [key]: e.target.value }))
                  }
                />
              </label>
            ))}
            <button
              type="button"
              className="hm-btn hm-btn-sm hm-btn-primary hm-btn-full"
              disabled={busy}
              onClick={async () => {
                await onSaveProfile({
                  revision: (projectScore?.revision ?? 0) + 1,
                  source: "manual",
                  profile: draftProfile,
                });
                setEditingProfile(false);
              }}
            >
              保存全剧定调
            </button>
          </div>
        )}
      </section>
    </div>
  );
}
