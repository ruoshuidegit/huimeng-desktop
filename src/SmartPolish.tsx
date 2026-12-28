import { useEffect, useRef, useState } from "react";
import { Icon } from "./EditorIcon";
import { formatClock } from "./editorTools";
import type { ProjectFile, TrackClip } from "./LocalEditor";
import type { OverlayItem } from "./TimelineStyle";
import "./SmartPolish.css";

export const polishNotice = "一键精剪将主轨已选画面的低清无声视频、字幕、镜头分析和已应用的剧本摘要、人物线索及相关场次发送至分析服务，消耗额度。原声本机分析，先出草案再确认。";
export function polishNoticeFor(localCodexEnabled: boolean): string {
  return localCodexEnabled
    ? "一键精剪通过本机 Codex 将主轨已选画面的低清无声视频、字幕、镜头分析和已应用的剧本摘要、人物线索及相关场次发送至已登录的服务，消耗额度。原声本机分析，先出草案再确认。"
    : polishNotice;
}

const modes = {
  smart: ["智能推荐", "根据剧情、动作和情绪分配节奏，保留必要停顿。"],
  natural: ["自然流畅", "轻微加快日常动作，让镜头衔接更流畅。"],
  brisk: ["紧凑爽剧", "缩短走路、上下车等过场，加快剧情推进。"],
  cinematic: ["情绪电影感", "适当放慢回眸、落泪和反转等情绪节点。"],
  action: ["高燃动作", "在动作起落之间加速，重点突出碰撞或出手的瞬间。"],
  beat: ["音乐卡点", "参考已有音乐的拍点调整画面。拍点不可靠时保留原速。"],
  target: ["目标时长", "按主画面长度分配调整量，无法达到目标时请核对草案提示。"],
  custom: ["自定义", "手选变速预设，或指定片段内的速度控制点。"],
  off: ["保持原速", "保留当前速度，仍分析可裁剪的区间。"],
};
const presets = {
  natural: "自然提速", transit: "过场压缩", emotion: "情绪慢放", hero: "英雄时刻",
  impact: "动作冲击", montage: "蒙太奇", accelerate: "渐快推进", decelerate: "渐慢收尾",
  beat: "音乐卡点", target: "目标时长适配",
};
const genres = { auto: "自动判断", drama: "剧情", romance: "爱情", suspense: "悬疑", comedy: "喜剧", action: "动作" };
const guards = {
  protect_dialogue: "保护对白",
  protect_landscape_speed: "横屏 16:9 保持原速",
  protect_manual: "保护手动调速",
  interpolate: "慢动作补帧",
};
const trimModes = {
  conservative: ["保守删减（默认）", "仅删除已审核的黑场与静音废片，完整保留全部镜头与原停顿。"],
  aggressive: ["激进删减（快节奏）", "自动删减无对白低运动拖沓镜头，并收紧对白镜首尾静音留白；仍保护对白、配音、字幕与关键情绪节拍。"],
};
type TrimAggressiveness = keyof typeof trimModes;
type Mode = keyof typeof modes;
const commonModes: Mode[] = ["smart", "natural", "brisk", "off"];
const advancedModes = (Object.keys(modes) as Mode[]).filter(mode => !commonModes.includes(mode));
type Preset = keyof typeof presets;
type Point = { position: number; speed: number };
export type SpeedStrategy = {
  mode: Mode;
  genre: keyof typeof genres;
  auto_intros: boolean;
  intro_min_duration_ms?: number;
  intensity: number;
  preset: Preset;
  points?: Point[];
  target_duration_ms?: number;
  trim_aggressiveness?: TrimAggressiveness;
  exclude_clip_ids: string[];
} & Record<keyof typeof guards, boolean>;

export const initialSpeed: SpeedStrategy = {
  mode: "smart", genre: "auto", intensity: 50, preset: "natural",
  auto_intros: true, protect_dialogue: true, protect_landscape_speed: true, protect_manual: true, interpolate: true,
  trim_aggressiveness: "conservative", exclude_clip_ids: [],
};
type Draft = ProjectFile["pending_drafts"][number];
type Span = { start_ms: number; end_ms: number; reason: string };
type Decision = Span & {
  clip_id: string; duration_ms: number; preset: string; points: [number, number][];
  emotion: string; action: string; interpolated: boolean;
};
interface SmartPlan {
  story: string;
  mode: string;
  trim_aggressiveness?: TrimAggressiveness;
  before_ms: number;
  duration_ms: number;
  analysis_input: "video";
  decisions: Decision[];
  removals: Span[];
  intro_cards?: {
    item: OverlayItem;
    output_start_ms: number;
    output_end_ms: number;
    evidence: string;
    confidence: number;
  }[];
  scene_cards?: {
    item: OverlayItem;
    output_start_ms: number;
    output_end_ms: number;
    reason: string;
  }[];
}

export type PolishResult = {
  draft: Draft | null;
  plan: SmartPlan;
  summary: string;
  warnings: string[];
};

export function smartPlan(draft?: Draft): SmartPlan | undefined {
  const plan = draft?.ops.find(op => op.op === "smart_polish")?.plan as SmartPlan | undefined;
  if (plan && Array.isArray(plan.decisions) && Array.isArray(plan.removals)) return plan;
}

function seconds(ms: number) {
  return Number((ms / 1000).toFixed(3)) + "s";
}

function label(preset: string) {
  if (preset === "off") return "保留原速";
  if (preset === "custom") return "自定义曲线";
  return presets[preset as Preset] || "调整速度";
}

export function speedTitle(strategy: SpeedStrategy) {
  const base = strategy.mode !== "custom"
    ? modes[strategy.mode][0]
    : strategy.points?.length ? "自定义曲线" : label(strategy.preset);
  return strategy.trim_aggressiveness === "aggressive" ? `${base} · 激进` : base;
}

function Curve({ points }: { points: [number, number][] }) {
  const last = points[points.length - 1]?.[0];
  if (points.length < 2 || !last) return null;
  const y = (v: number) => 29 - 12 * Math.log2(Math.max(0.25, v));
  const title = points.map(([pos, rate]) => Math.round((pos / last) * 100) + "% · " + Number(rate.toFixed(3)) + "×").join(" → ");
  const path = points.slice(1).flatMap(([end, right], i) => {
    const [start, left] = points[i];
    return Array.from({ length: 17 }, (_, j) => {
      const t = j / 16;
      const u = t * t * (3 - 2 * t);
      const speed = 1 / ((1 - u) / left + u / right);
      return ((start + (end - start) * t) / last * 224) + "," + y(speed);
    });
  });
  return (
    <svg viewBox="-4 0 232 58" className="hm-speed-curve" role="img" aria-label={title}>
      <title>{title}</title>
      <line x2="224" y1="29" y2="29" stroke="currentColor" strokeDasharray="3 3" opacity=".4" />
      <polyline points={path.join(" ")} stroke="currentColor" strokeWidth="2" fill="none" />
      {points.map(([pos, rate], i) => <circle key={i} cx={pos / last * 224} cy={y(rate)} r="2.6" fill="currentColor" />)}
    </svg>
  );
}

function CurveInputs({ points, update }: { points: Point[]; update: (points: Point[]) => void }) {
  const set = (i: number, patch: Partial<Point>) => update(points.map((p, j) => i === j ? { ...p, ...patch } : p));
  function add() {
    const gaps = points.slice(1).map((p, i) => p.position - points[i].position);
    const i = gaps.indexOf(Math.max(...gaps));
    const position = Math.round((points[i].position + gaps[i] / 2) * 1000) / 1000;
    update([...points.slice(0, i + 1), { position, speed: 1 }, ...points.slice(i + 1)]);
  }
  const complete = points.every((p) => Number.isFinite(p.speed) && Number.isFinite(p.position) && p.speed > 0);
  return (
    <div className="hm-speed-curve-inputs">
      {complete && <Curve points={points.map(p => [p.position, p.speed])} />}
      <div><span>素材位置（%）</span><span>倍速（×）</span></div>
      {points.map((p, i) => {
        const edge = i === 0 || i === points.length - 1;
        return (
          <div key={i}>
            <input aria-label={`控制点 ${i + 1} 的位置`} type="number" min="0" max="100" step="0.1" required
              value={Number.isFinite(p.position) ? Number((p.position * 100).toFixed(1)) : ""} disabled={edge}
              onChange={e => set(i, { position: e.target.valueAsNumber / 100 })} />
            <input aria-label={`控制点 ${i + 1} 的速度`} type="number" min="0.25" max="4" step="0.01" required
              value={Number.isFinite(p.speed) ? p.speed : ""} onChange={e => set(i, { speed: e.target.valueAsNumber })} />
            {!edge && <button type="button" className="hm-icon-btn" aria-label={`移除控制点 ${i + 1}`}
              onClick={() => update(points.filter((_, j) => j !== i))}><Icon name="minus" /></button>}
          </div>
        );
      })}
      <button type="button" className="hm-btn hm-btn-sm" disabled={!complete || points.length >= 12} onClick={add}>
        <Icon name="add" size={13} />添加控制点
      </button>
      <p>位置从 0% 到 100% 依次递增，速度范围为 0.25 到 4 倍。强度 100% 按输入曲线调整。</p>
    </div>
  );
}

export function SpeedSettings({ initial, clips, cast, introducedCharacters = [], onSave, onClose }: {
  initial: SpeedStrategy;
  cast: string[];
  introducedCharacters?: string[];
  clips: TrackClip[];
  onSave: (strategy: SpeedStrategy, start: boolean) => void;
  onClose: () => void;
}) {
  const dialog = useRef<HTMLDialogElement>(null);
  const advanced = useRef<HTMLDetailsElement>(null);
  const [form, setForm] = useState(initial);
  const [target, setTarget] = useState(String((initial.target_duration_ms ?? 60000) / 1000));
  const [customCurve, setCustomCurve] = useState(!!initial.points?.length);
  const [curve, setCurve] = useState<Point[]>(initial.points ?? [
    { position: 0, speed: 1.3 }, { position: 0.5, speed: 0.7 }, { position: 1, speed: 1 },
  ]);
  const [error, setError] = useState("");
  useEffect(() => {
    const el = dialog.current!;
    el.showModal();
    return () => el.close();
  }, []);
  const change = (patch: Partial<SpeedStrategy>) => {
    setForm(prev => ({ ...prev, ...patch }));
    setError("");
  };
  const custom = form.mode === "custom";
  const timed = form.mode === "target" || (custom && form.preset === "target");
  const beat = form.mode === "beat" || (custom && form.preset === "beat");
  const showCurve = custom && !timed && !beat;
  const submit = (start: boolean) => {
    const fields = dialog.current?.querySelector("form");
    if (!fields) return;
    if (!fields.checkValidity()) {
      if (advanced.current) advanced.current.open = true;
      fields.reportValidity();
      return;
    }
    const points = showCurve && customCurve ? curve : undefined;
    if (points?.some((point, i) => i > 0 && point.position <= points[i - 1].position)) {
      if (advanced.current) advanced.current.open = true;
      setError("控制点位置必须从左到右依次递增。");
      return;
    }
    onSave({
      ...form, preset: custom ? form.preset : "natural",
      trim_aggressiveness: form.trim_aggressiveness ?? "conservative",
      auto_intros: cast.length > 0 && form.auto_intros,
      points, target_duration_ms: timed ? Math.round(Number(target) * 1000) : undefined,
      exclude_clip_ids: clips.filter(c => form.exclude_clip_ids.includes(c.clip_id)).map(c => c.clip_id),
    }, start);
  };
  const chooseMode = (mode: Mode) => (
    <button key={mode} type="button" aria-pressed={form.mode === mode}
      onClick={() => {
        if (form.mode !== mode) change({ mode, intensity: mode === "custom" && customCurve ? 100 : 50 });
      }}>
      {modes[mode][0]}
    </button>
  );
  const trimMode: TrimAggressiveness = form.trim_aggressiveness ?? "conservative";
  const activeOptions = [
    !commonModes.includes(form.mode) && speedTitle(form),
    trimMode === "aggressive" && "激进删减",
    form.mode !== "off" && form.genre !== "auto" && genres[form.genre],
    form.mode !== "off" && form.intensity !== 50 && `强度 ${form.intensity}%`,
    cast.length > 0 && form.auto_intros && "人物登场卡",
    form.exclude_clip_ids.length > 0 && `排除 ${form.exclude_clip_ids.length} 段`,
    !form.protect_landscape_speed && "允许横屏调速",
    !form.protect_manual && "允许调整手动变速",
    !form.interpolate && "关闭补帧",
  ].filter(Boolean);
  return (
    <dialog ref={dialog} className="hm-speed-dialog" aria-labelledby="hm-speed-title" onCancel={onClose}>
      <form noValidate onSubmit={event => { event.preventDefault(); submit(false); }}>
        <header>
          <strong id="hm-speed-title"><Icon name="magic" />一键精剪 · 变速策略</strong>
          <button type="button" aria-label="关闭策略设置" className="hm-icon-btn" onClick={onClose}><Icon name="close" /></button>
        </header>
        <div className="hm-speed-content">
          <div className="hm-speed-modes hm-speed-common" role="group" aria-label="常用策略">
            {commonModes.map(chooseMode)}
          </div>
          <p className="hm-speed-description">{modes[form.mode][1]}</p>
          <div className="hm-speed-modes hm-speed-trim" role="group" aria-label="拖沓镜头删减程度">
            {(Object.keys(trimModes) as TrimAggressiveness[]).map(value => (
              <button key={value} type="button" data-testid={`trim-mode-${value}`} aria-pressed={trimMode === value}
                onClick={() => change({ trim_aggressiveness: value })}>
                {trimModes[value][0]}
              </button>
            ))}
          </div>
          <p className="hm-speed-description">{trimModes[trimMode][1]}</p>
          {!form.protect_dialogue && <p className="hm-speed-warning">对白保护已关闭，变速可能改变对白语速。</p>}
          <details className="hm-speed-advanced" ref={advanced} open={advancedModes.includes(initial.mode)}>
            <summary>高级设置
              <small>{activeOptions.join(" · ") || "专业模式、题材与片段保护"}</small>
            </summary>
            <div className="hm-speed-columns">
              <section>
                <strong>专业模式</strong>
                <div className="hm-speed-modes" role="group" aria-label="专业模式">
                  {advancedModes.map(chooseMode)}
                </div>
                {custom && <label>变速预设
                  <select value={form.preset} onChange={e => {
                    setCustomCurve(false);
                    change({ preset: e.target.value as Preset, intensity: 50 });
                  }}>
                    {Object.entries(presets).map(([id, name]) => <option key={id} value={id}>{name}</option>)}
                  </select>
                </label>}
                {timed && <label>目标时长（秒）
                  <input type="number" required min="0.1" max="1800" step="0.001" value={target}
                    onChange={e => setTarget(e.target.value)} />
                </label>}
                {showCurve && <label className="hm-speed-check">
                  <input type="checkbox" checked={customCurve} onChange={e => {
                    setCustomCurve(e.target.checked);
                    change({ intensity: e.target.checked ? 100 : 50 });
                  }} />用自定义控制点覆盖预设
                </label>}
                {showCurve && customCurve && <CurveInputs points={curve} update={points => { setCurve(points); setError(""); }} />}
                {form.mode !== "off" && <>
                  <label>题材
                    <select value={form.genre} onChange={e => change({ genre: e.target.value as SpeedStrategy["genre"] })}>
                      {Object.entries(genres).map(([id, name]) => <option key={id} value={id}>{name}</option>)}
                    </select>
                  </label>
                  <label>变速强度
                    <input type="range" min="0" max="100" value={form.intensity}
                      onChange={e => change({ intensity: e.target.valueAsNumber })} />
                    <output>{form.intensity}%</output>
                  </label>
                </>}
                {cast.length > 0 && <div className="hm-intro-pref">
                  <label className="hm-speed-check">
                    <input type="checkbox" checked={form.auto_intros}
                      onChange={e => change({ auto_intros: e.target.checked })} />自动添加人物登场卡
                  </label>
                  {form.auto_intros && <>
                    <label>竖屏登场卡最小时长
                      <select
                        value={form.intro_min_duration_ms ?? ""}
                        onChange={e =>
                          change({
                            intro_min_duration_ms: e.target.value ? Number(e.target.value) : undefined,
                          })
                        }
                      >
                        <option value="">自动（横屏短显 / 竖屏 1700 ms）</option>
                        <option value="1500">1500 ms</option>
                        <option value="1600">1600 ms</option>
                        <option value="1700">1700 ms</option>
                      </select>
                    </label>
                    <p>
                      {cast.join("、")} · 首次成为当前镜头主角且正/侧脸清晰时落牌，自动避开人脸和字幕。
                      {introducedCharacters.length > 0 && `已跨集去重：${introducedCharacters.join("、")}。`}
                    </p>
                  </>}
                </div>}
                {(Object.keys(guards) as (keyof typeof guards)[]).map(key => (
                  <label key={key} className="hm-speed-check">
                    <input type="checkbox" checked={form[key]} onChange={e => change({ [key]: e.target.checked })} />{guards[key]}
                  </label>
                ))}
                <p>变速时保留音调。曲线或补帧可能生成本地视频素材，原片保留。</p>
              </section>
              <section>
                <strong>参与精剪的片段</strong>
                <p>取消勾选可保留原片段。已锁定的片段始终受保护。</p>
                {clips.map((clip, index) => {
                  const id = clip.clip_id;
                  const keep = form.exclude_clip_ids.includes(id);
                  return (
                    <label key={id} className="hm-speed-clip">
                      <input type="checkbox" disabled={clip.locked} checked={!clip.locked && !keep}
                        onChange={event => change({ exclude_clip_ids: event.target.checked
                          ? form.exclude_clip_ids.filter(other => other !== id) : [...form.exclude_clip_ids, id] })} />
                      <span>{clip.label || `片段 ${index + 1}`}<small>{formatClock(clip.start_ms)} · {seconds(clip.duration_ms)}</small></span>
                      {clip.locked ? <Icon name="lock" size={14} /> : <small>{clip.speed}×</small>}
                    </label>
                  );
                })}
              </section>
            </div>
          </details>
        </div>
        <footer>
          {error && <span role="alert" className="hm-speed-warning">{error}</span>}
          <p>{polishNotice}</p>
          <div>
            <button className="hm-btn" type="button" onClick={onClose}>取消</button>
            <button className="hm-btn" type="submit">保存策略</button>
            <button className="hm-btn hm-btn-primary" type="button" onClick={() => submit(true)}>生成待审草案</button>
          </div>
        </footer>
      </form>
    </dialog>
  );
}

function changed(item: Decision) {
  return !!item.points?.length || item.duration_ms !== item.end_ms - item.start_ms;
}

function DecisionRow({ item, number, seek }: {
  item: Decision;
  number: number;
  seek: (ms: number) => void;
}) {
  const [expanded, setExpanded] = useState(false);
  const original = item.end_ms - item.start_ms;
  return <div className="hm-speed-row">
    <div className="hm-speed-row-head">
      <button type="button" className="hm-link-btn" onClick={() => seek(item.start_ms)}
        title={`定位到 ${formatClock(item.start_ms)} – ${formatClock(item.end_ms)}`}>
        第 {number} 镜 · {formatClock(item.start_ms)}
      </button>
      <button type="button" className="hm-link-btn" aria-expanded={expanded}
        onClick={() => setExpanded(value => !value)}>
        {expanded ? "收起" : item.points?.length ? "原因与曲线" : "查看原因"}
      </button>
    </div>
    <strong>{label(item.preset)} · {seconds(original)}{changed(item) && " → " + seconds(item.duration_ms)}</strong>
    {expanded && <div className="hm-speed-reason">
      <small>{[item.emotion, item.action, item.interpolated && "补帧"].filter(Boolean).join(" · ")}</small>
      <p>{item.reason}</p>
      {item.points?.length > 0 && <>
        <Curve points={item.points} />
        <small>{item.points.map(([, speed]) => Number(speed.toFixed(2)) + "×").join(" → ")}</small>
      </>}
    </div>}
  </div>;
}

export function SmartDraftDetail({
  plan,
  seek,
  localCodexEnabled = false,
}: {
  plan: SmartPlan;
  seek: (ms: number) => void;
  localCodexEnabled?: boolean;
}) {
  const [showAll, setShowAll] = useState(false);
  const input =
    plan.analysis_input === "video"
      ? localCodexEnabled
        ? "Codex 视频分析 · 本机音频分析"
        : "云端视频分析 · 本机音频分析"
      : "分析来源待核对";
  const adjusted = plan.decisions.filter(changed).length;
  return (
    <div className="hm-speed-review">
      <strong>
        原片 {seconds(plan.before_ms)} → 预计 {seconds(plan.duration_ms)}
        {plan.trim_aggressiveness === "aggressive" && " · 激进删减"}
      </strong>
      <details className="hm-speed-story">
        <summary>{modes[plan.mode as Mode]?.[0] || "智能精剪"} · 剧情与分析依据</summary>
        <small>{input}</small>
        <p>{plan.story}</p>
      </details>
      {!!plan.intro_cards?.length && <section className="hm-intro-review">
        <strong>人物登场卡 · {plan.intro_cards.length}</strong>
        {plan.intro_cards.map(({item, output_start_ms, output_end_ms, evidence}) => (
          <button key={item.overlay_id} type="button" title={"在画面中预览 " + item.text}
            onClick={() => seek(Math.round((item.start_ms + item.end_ms) / 2))}>
            <span><b>{item.text}</b><time>{formatClock(output_start_ms)} – {formatClock(output_end_ms)}</time></span>
            <small>{[item.design?.fields.subtitle, item.design?.fields.badge,
              ({ middle_left: "左侧", middle_right: "右侧", lower_left: "左下", lower_right: "右下",
                upper_left: "左上", upper_right: "右上" } as Record<string,string>)[item.anchor]].filter(Boolean).join(" · ")}</small>
            <small>{evidence}</small>
          </button>
        ))}
        <small>显示成片时间，点击可在剪前画面核对。</small>
      </section>}
      {!!plan.scene_cards?.length && <section className="hm-intro-review">
        <strong>场景介绍卡 · {plan.scene_cards.length}</strong>
        {plan.scene_cards.map(({item, output_start_ms, output_end_ms, reason}) => (
          <button key={item.overlay_id} type="button" title={"在画面中预览 " + item.text}
            onClick={() => seek(Math.round((item.start_ms + item.end_ms) / 2))}>
            <span><b>{item.text}</b><time>{formatClock(output_start_ms)} – {formatClock(output_end_ms)}</time></span>
            <small>{[item.design?.fields.time_label, item.design?.fields.subtitle,
              ({ middle_left: "左侧", middle_right: "右侧", lower_left: "左下", lower_right: "右下",
                upper_left: "左上", upper_right: "右上" } as Record<string,string>)[item.anchor]].filter(Boolean).join(" · ")}</small>
            <small>{reason}</small>
          </button>
        ))}
        <small>显示成片时间，点击可在剪前画面核对。</small>
      </section>}
      {plan.removals.map((cut, i) => (
        <div className="hm-speed-row" key={i}>
          <button type="button" className="hm-link-btn" onClick={() => seek(cut.start_ms)}>
            拟裁 {formatClock(cut.start_ms)} – {formatClock(cut.end_ms)}
          </button>
          <details className="hm-speed-story"><summary>裁剪原因</summary><p>{cut.reason}</p></details>
        </div>
      ))}
      {adjusted < plan.decisions.length && <div className="hm-speed-filter">
        <small>{adjusted ? `调整 ${adjusted} 段` : "未调整速度"}</small>
        <button type="button" className="hm-link-btn" aria-expanded={showAll} onClick={() => setShowAll(value => !value)}>
          {showAll ? "只看变更" : `展开全部 ${plan.decisions.length} 镜`}
        </button>
      </div>}
      {plan.decisions.map((item, i) => (showAll || changed(item)) &&
        <DecisionRow key={item.clip_id + ":" + item.start_ms} item={item} number={i + 1} seek={seek} />
      )}
    </div>
  );
}

export function SmartDraftRanges({ draft, duration }: { draft: Draft; duration: number }) {
  const plan = smartPlan(draft);
  if (!plan || !duration) return null;
  const position = (item: Span) => ({
    left: (item.start_ms / duration * 100) + "%",
    width: ((item.end_ms - item.start_ms) / duration * 100) + "%",
  });
  return (
    <>
      {plan.decisions.filter(changed).map((item, i) => (
        <div key={item.clip_id + i} className="hm-draft-preview-block is-speed" style={position(item)}>
          {label(item.preset)}
        </div>
      ))}
      {plan.removals.map((item, i) => (
        <div key={i} className="hm-draft-preview-block is-delete" style={position(item)}>拟裁</div>
      ))}
    </>
  );
}
