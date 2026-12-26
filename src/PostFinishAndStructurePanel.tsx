import { useEffect, useState } from "react";
import type { EpisodeEndingPreset, TimeJumpInsert, TrackClip } from "./LocalEditor";
import { triageTierLabels } from "./avSyncModel";

export interface PostFinishConfigInput {
  targetFps: number;
  interpolateMode: "mci" | "blend" | "fps";
  denoiseStrength: number;
  sharpenAmount: number;
  writeVerifiedJson: boolean;
}

export interface VerifiedPostFinishReport {
  output_path: string;
  verified_json_path?: string | null;
  target_fps: number;
  actual_fps: number;
  decoded_duration_ms: number;
  expected_duration_ms: number;
  segment_count: number;
  interpolated_segments: number;
  frozen_or_black_segments: number;
  cut_isolation_enforced: boolean;
  interpolate_mode_used: string;
  encoder_used: string;
  passed: boolean;
  triage_summary?: {
    major_reshoot_count: number;
    trimmable_count: number;
    minor_detail_count: number;
    recommended_tier: string;
  };
}

const DEFAULT_ENDING: EpisodeEndingPreset = {
  enabled: true,
  flash_duration_ms: 467,
  flash_color: "#FFF4DC",
  flash_peak_opacity: 0.85,
  freeze_duration_ms: 800,
  ending_sfx_offset_ms: -244,
  ending_sfx_fade_out_ms: 238,
  ending_sfx_gain_db: 0,
};

export function StructureAndCastPanel({
  clips,
  timeJumps,
  endingPreset,
  introducedCharacters,
  busy,
  onSaveTimeJumps,
  onSaveEndingPreset,
  onPickEndingSfx,
  onSaveIntroducedCharacters,
}: {
  clips: TrackClip[];
  timeJumps: TimeJumpInsert[];
  endingPreset: EpisodeEndingPreset | null;
  introducedCharacters: string[];
  busy: boolean;
  onSaveTimeJumps: (next: TimeJumpInsert[]) => void;
  onSaveEndingPreset: (next: EpisodeEndingPreset | null) => void;
  onPickEndingSfx?: () => Promise<string | null>;
  onSaveIntroducedCharacters: (next: string[]) => void;
}) {
  const [afterClipId, setAfterClipId] = useState(clips[0]?.clip_id ?? "");
  const [jumpMode, setJumpMode] = useState<TimeJumpInsert["mode"]>("short_black_card");
  const [timeText, setTimeText] = useState("次日");
  const [locationText, setLocationText] = useState("");
  const [dedupeScene, setDedupeScene] = useState(true);

  const [endingDraft, setEndingDraft] = useState<EpisodeEndingPreset>(
    endingPreset ?? DEFAULT_ENDING,
  );
  const [castInput, setCastInput] = useState("");

  useEffect(() => {
    if (!clips.some((c) => c.clip_id === afterClipId)) {
      setAfterClipId(clips[0]?.clip_id ?? "");
    }
  }, [clips, afterClipId]);

  useEffect(() => {
    setEndingDraft(endingPreset ?? DEFAULT_ENDING);
  }, [endingPreset]);

  function addJump() {
    if (!afterClipId) return;
    const isCinematic = jumpMode === "cinematic_title_card";
    const nextItem: TimeJumpInsert = {
      insert_id: `tj_${Date.now().toString(36)}`,
      after_clip_id: afterClipId,
      mode: jumpMode,
      black_duration_ms: isCinematic ? 2960 : 500,
      card_duration_ms: isCinematic ? 2960 : 1800,
      time_text: timeText.trim(),
      location_text: locationText.trim(),
      dedupe_scene_card: dedupeScene,
    };
    onSaveTimeJumps([...timeJumps, nextItem]);
  }

  function addCharacters() {
    const tokens = castInput
      .split(/[,，、;\n]+/)
      .map((s) => s.trim())
      .filter(Boolean);
    if (!tokens.length) return;
    const merged = Array.from(new Set([...introducedCharacters, ...tokens]));
    setCastInput("");
    onSaveIntroducedCharacters(merged);
  }

  return (
    <div className="hm-pane-stack">
      <section className="hm-tool-card">
        <h3>跳时转场卡</h3>
        <p className="hm-muted-note">
          在指定镜头后插入纯黑跳时卡（竖屏 0.5 s + 时间卡）或影院竖排牌匾（2.96 s）。
        </p>
        <label className="hm-field">
          <span>插入位置（镜头后）</span>
          <select value={afterClipId} onChange={(e) => setAfterClipId(e.target.value)}>
            {clips.map((c, idx) => (
              <option key={c.clip_id} value={c.clip_id}>
                #{idx + 1} {c.label || c.clip_id}
              </option>
            ))}
          </select>
        </label>
        <label className="hm-field">
          <span>模式</span>
          <select
            value={jumpMode}
            onChange={(e) => setJumpMode(e.target.value as TimeJumpInsert["mode"])}
          >
            <option value="short_black_card">0.5 s 黑场 + 时间卡</option>
            <option value="cinematic_title_card">2.96 s 竖排时间地点牌匾</option>
          </select>
        </label>
        <label className="hm-field">
          <span>时间文案</span>
          <input
            type="text"
            value={timeText}
            placeholder="例如：三日后 · 冬夜"
            onChange={(e) => setTimeText(e.target.value)}
          />
        </label>
        <label className="hm-field">
          <span>地点文案（可选）</span>
          <input
            type="text"
            value={locationText}
            placeholder="例如：镇北王府密室"
            onChange={(e) => setLocationText(e.target.value)}
          />
        </label>
        <label className="hm-check-row">
          <input
            type="checkbox"
            checked={dedupeScene}
            onChange={(e) => setDedupeScene(e.target.checked)}
          />
          <span>同次跳时兼换景时自动去重剧情卡</span>
        </label>
        <button
          type="button"
          className="hm-btn hm-btn-primary hm-btn-full"
          disabled={busy || !afterClipId || (!timeText.trim() && !locationText.trim())}
          onClick={addJump}
        >
          添加跳时转场卡
        </button>

        {timeJumps.length > 0 && (
          <div className="hm-pane-stack" style={{ marginTop: 8 }}>
            {timeJumps.map((tj) => {
              const clipIdx = clips.findIndex((c) => c.clip_id === tj.after_clip_id);
              return (
                <div key={tj.insert_id} className="hm-mini-receipt">
                  <span className="hm-ellipsis">
                    #{clipIdx >= 0 ? clipIdx + 1 : "?"} 后 ·{" "}
                    {tj.mode === "cinematic_title_card" ? "竖排牌匾" : "短黑卡"} ·{" "}
                    {[tj.time_text, tj.location_text].filter(Boolean).join(" / ")}
                  </span>
                  <button
                    type="button"
                    className="hm-link-btn"
                    disabled={busy}
                    onClick={() =>
                      onSaveTimeJumps(timeJumps.filter((item) => item.insert_id !== tj.insert_id))
                    }
                  >
                    删除
                  </button>
                </div>
              );
            })}
          </div>
        )}
      </section>

      <section className="hm-tool-card">
        <h3>统一分集片尾</h3>
        <label className="hm-check-row">
          <input
            type="checkbox"
            checked={endingDraft.enabled}
            onChange={(e) => setEndingDraft({ ...endingDraft, enabled: e.target.checked })}
          />
          <span>启用暖白闪屏 + 原色定格片尾</span>
        </label>
        {endingDraft.enabled && (
          <>
            <label className="hm-field">
              <span>闪屏时长 (ms)</span>
              <input
                type="number"
                min={100}
                max={1500}
                step={10}
                value={endingDraft.flash_duration_ms}
                onChange={(e) =>
                  setEndingDraft({ ...endingDraft, flash_duration_ms: Number(e.target.value) || 467 })
                }
              />
            </label>
            <label className="hm-field">
              <span>定格时长 (ms)</span>
              <input
                type="number"
                min={200}
                max={3000}
                step={50}
                value={endingDraft.freeze_duration_ms}
                onChange={(e) =>
                  setEndingDraft({ ...endingDraft, freeze_duration_ms: Number(e.target.value) || 800 })
                }
              />
            </label>
            <label className="hm-field">
              <span>尾音提前进音 (ms)</span>
              <input
                type="number"
                min={-1000}
                max={0}
                step={10}
                value={endingDraft.ending_sfx_offset_ms}
                onChange={(e) =>
                  setEndingDraft({ ...endingDraft, ending_sfx_offset_ms: Number(e.target.value) })
                }
              />
            </label>
            <label className="hm-field">
              <span>尾音淡出 (ms)</span>
              <input
                type="number"
                min={0}
                max={2000}
                step={10}
                value={endingDraft.ending_sfx_fade_out_ms}
                onChange={(e) =>
                  setEndingDraft({ ...endingDraft, ending_sfx_fade_out_ms: Number(e.target.value) || 0 })
                }
              />
            </label>
            <label className="hm-field">
              <span>片尾音效路径（可选）</span>
              <div className="hm-action-pair">
                <input
                  type="text"
                  className="hm-flex-1"
                  value={endingDraft.ending_sfx_path ?? ""}
                  placeholder="留空则仅使用暖白闪屏与定格"
                  onChange={(e) =>
                    setEndingDraft({
                      ...endingDraft,
                      ending_sfx_path: e.target.value.trim() ? e.target.value : null,
                    })
                  }
                />
                {onPickEndingSfx && (
                  <button
                    type="button"
                    className="hm-btn hm-btn-sm"
                    disabled={busy}
                    onClick={() => {
                      void onPickEndingSfx().then((picked) => {
                        if (picked) {
                          setEndingDraft((prev) => ({ ...prev, ending_sfx_path: picked }));
                        }
                      });
                    }}
                  >
                    选择音频
                  </button>
                )}
              </div>
            </label>
          </>
        )}
        <button
          type="button"
          className="hm-btn hm-btn-full"
          disabled={busy}
          onClick={() => {
            const safeFlash = Number.isFinite(endingDraft.flash_duration_ms)
              ? endingDraft.flash_duration_ms
              : DEFAULT_ENDING.flash_duration_ms;
            const safeFreeze = Number.isFinite(endingDraft.freeze_duration_ms)
              ? endingDraft.freeze_duration_ms
              : DEFAULT_ENDING.freeze_duration_ms;
            const safeOffset = Number.isFinite(endingDraft.ending_sfx_offset_ms)
              ? endingDraft.ending_sfx_offset_ms
              : -244;
            const safeFade = Number.isFinite(endingDraft.ending_sfx_fade_out_ms)
              ? endingDraft.ending_sfx_fade_out_ms
              : DEFAULT_ENDING.ending_sfx_fade_out_ms;
            onSaveEndingPreset({
              ...endingDraft,
              enabled: Boolean(endingDraft.enabled),
              ending_sfx_path: endingDraft.ending_sfx_path?.trim() || null,
              flash_duration_ms: Math.max(100, Math.min(1500, Math.round(safeFlash))),
              freeze_duration_ms: Math.max(200, Math.min(3000, Math.round(safeFreeze))),
              ending_sfx_offset_ms: Math.max(-1000, Math.min(0, Math.round(safeOffset))),
              ending_sfx_fade_out_ms: Math.max(0, Math.min(2000, Math.round(safeFade))),
            });
          }}
        >
          保存片尾预设
        </button>
      </section>

      <section className="hm-tool-card">
        <h3>跨集已落牌角色台账</h3>
        <p className="hm-muted-note">
          记录前序分集已展示登场卡的角色名，自动精剪时跨集去重避免重复落牌。
        </p>
        <div className="hm-action-pair">
          <input
            type="text"
            className="hm-flex-1"
            value={castInput}
            placeholder="输入角色名，逗号分隔"
            onChange={(e) => setCastInput(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Enter" && !e.nativeEvent.isComposing) {
                e.preventDefault();
                addCharacters();
              }
            }}
          />
          <button
            type="button"
            className="hm-btn hm-btn-sm"
            disabled={busy || !castInput.trim()}
            onClick={addCharacters}
          >
            添加
          </button>
        </div>
        {introducedCharacters.length > 0 ? (
          <div className="hm-rhythm-pills" style={{ marginTop: 8 }}>
            {introducedCharacters.map((name) => (
              <span key={name} className="hm-spec-chip">
                {name}
                <button
                  type="button"
                  className="hm-link-btn"
                  style={{ marginLeft: 4 }}
                  disabled={busy}
                  aria-label={`移除 ${name}`}
                  onClick={() =>
                    onSaveIntroducedCharacters(introducedCharacters.filter((item) => item !== name))
                  }
                >
                  ×
                </button>
              </span>
            ))}
            <button
              type="button"
              className="hm-link-btn"
              disabled={busy}
              onClick={() => onSaveIntroducedCharacters([])}
            >
              清空
            </button>
          </div>
        ) : (
          <p className="hm-muted-note" style={{ marginTop: 6 }}>
            暂无跨集已落牌记录（云端拉取分集时会自动同步）。
          </p>
        )}
      </section>
    </div>
  );
}

export function PostFinishExportCard({
  busy,
  config,
  onChangeConfig,
  lastReport,
  lastRenderHiss,
  onRunPostFinish,
  onRevealPath,
}: {
  busy: boolean;
  config: PostFinishConfigInput;
  onChangeConfig: (next: PostFinishConfigInput) => void;
  lastReport: VerifiedPostFinishReport | null;
  lastRenderHiss?: {
    quiet_hf_hiss_p10_dbfs?: number | null;
    hf_hiss_warning?: string | null;
  } | null;
  onRunPostFinish: (config: PostFinishConfigInput) => void;
  onRevealPath: (path: string) => void;
}) {
  const { targetFps, interpolateMode, denoiseStrength, sharpenAmount, writeVerifiedJson } = config;
  const setConfig = (patch: Partial<PostFinishConfigInput>) =>
    onChangeConfig({ ...config, ...patch });

  return (
    <section className="hm-tool-card">
      <h3>30 fps 切点隔离精修导出</h3>
      <p className="hm-muted-note">
        无字母版 → 切点隔离降噪/补帧/锐化（严禁跨镜融合及黑场定格插帧） → 后置烧字 → 生成 verified.json。
      </p>
      <label className="hm-field">
        <span>目标帧率</span>
        <select value={targetFps} onChange={(e) => setConfig({ targetFps: Number(e.target.value) })}>
          <option value={30}>30 fps（推荐）</option>
          <option value={60}>60 fps</option>
        </select>
      </label>
      <label className="hm-field">
        <span>补帧模式</span>
        <select
          value={interpolateMode}
          onChange={(e) =>
            setConfig({ interpolateMode: e.target.value as "mci" | "blend" | "fps" })
          }
        >
          <option value="mci">运动补偿 mci（高质量）</option>
          <option value="blend">帧混合 blend（较快）</option>
          <option value="fps">直接帧率转换 fps</option>
        </select>
      </label>
      <label className="hm-field">
        <span>轻度降噪 ({denoiseStrength.toFixed(1)})</span>
        <input
          type="range"
          min={0}
          max={4}
          step={0.2}
          value={denoiseStrength}
          onChange={(e) => setConfig({ denoiseStrength: Number(e.target.value) })}
        />
      </label>
      <label className="hm-field">
        <span>边缘保护锐化 ({sharpenAmount.toFixed(2)})</span>
        <input
          type="range"
          min={0}
          max={1.2}
          step={0.05}
          value={sharpenAmount}
          onChange={(e) => setConfig({ sharpenAmount: Number(e.target.value) })}
        />
      </label>
      <label className="hm-check-row">
        <input
          type="checkbox"
          checked={writeVerifiedJson}
          onChange={(e) => setConfig({ writeVerifiedJson: e.target.checked })}
        />
        <span>写出 verified.json 质检签收文件</span>
      </label>
      <button
        type="button"
        className="hm-btn hm-btn-primary hm-btn-full"
        disabled={busy}
        onClick={() => onRunPostFinish(config)}
      >
        执行精修并导出成片
      </button>

      {lastRenderHiss?.hf_hiss_warning && (
        <p className="hm-draft-warn" style={{ marginTop: 8 }}>
          {lastRenderHiss.hf_hiss_warning}
        </p>
      )}
      {lastRenderHiss?.quiet_hf_hiss_p10_dbfs != null && (
        <div className="hm-mini-receipt" style={{ marginTop: 6 }}>
          <span>安静段高频底噪 (P10)</span>
          <strong>{lastRenderHiss.quiet_hf_hiss_p10_dbfs.toFixed(1)} dBFS</strong>
        </div>
      )}

      {lastReport && (
        <div className="hm-mini-receipt" style={{ marginTop: 8, flexDirection: "column", alignItems: "flex-start", gap: 4 }}>
          <strong>
            {lastReport.passed ? "精修验收通过" : "精修已导出，请核对质检项"} · {lastReport.actual_fps} fps
          </strong>
          <span>
            隔离段 {lastReport.segment_count}（补帧 {lastReport.interpolated_segments} / 保护黑定 {lastReport.frozen_or_black_segments}）· {lastReport.interpolate_mode_used}
          </span>
          {lastReport.triage_summary && (
            <span>
              {triageTierLabels.major_reshoot} {lastReport.triage_summary.major_reshoot_count} ·{" "}
              {triageTierLabels.trimmable} {lastReport.triage_summary.trimmable_count} ·{" "}
              {triageTierLabels.minor_detail} {lastReport.triage_summary.minor_detail_count}
            </span>
          )}
          <div className="hm-action-pair">
            <button type="button" className="hm-link-btn" onClick={() => onRevealPath(lastReport.output_path)}>
              定位 MP4
            </button>
            {lastReport.verified_json_path && (
              <button
                type="button"
                className="hm-link-btn"
                onClick={() => onRevealPath(lastReport.verified_json_path!)}
              >
                定位 verified.json
              </button>
            )}
          </div>
        </div>
      )}
    </section>
  );
}
