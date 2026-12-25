import { useEffect, useState, type CSSProperties } from "react";
import { invoke } from "@tauri-apps/api/core";
import catalog from "./timelineStyles.json";
import { formatClock, publicErr } from "./editorTools";
import "./StyleLibrary.css";

export type PackCode = keyof typeof catalog.packs;
export type Slot = keyof typeof catalog.packs.modern_urban.config.slots;
export type NineGridAnchor =
  | "upper_left" | "top_center" | "upper_right"
  | "middle_left" | "center" | "middle_right"
  | "lower_left" | "bottom_center" | "lower_right";

export const packs = Object.values(catalog.packs);
export const slots = Object.keys(catalog.packs.modern_urban.config.slots) as Slot[];
export const roles = { dialogue: "对白", monologue: "独白", narration: "旁白" };
export const fonts = { sans_bold: "黑体 · 粗", sans: "黑体 · 常规", serif_bold: "宋体 · 粗", serif: "宋体 · 常规" };
const animations = {
  auto: "跟随主题", none: "无动效", ink_fade: "水墨浮现", slide_left: "侧滑入场",
  typewriter_fade: "打字渐显", pop_slash: "斜切弹出", soft_fade: "柔和淡入",
};

export const ANCHOR_GRID: Array<{ anchor: NineGridAnchor; code: string; label: string }> = [
  { anchor: "upper_left", code: "UL", label: "左上" },
  { anchor: "top_center", code: "TC", label: "顶部居中" },
  { anchor: "upper_right", code: "UR", label: "右上" },
  { anchor: "middle_left", code: "ML", label: "左中" },
  { anchor: "center", code: "C", label: "画面中央" },
  { anchor: "middle_right", code: "MR", label: "右中" },
  { anchor: "lower_left", code: "LL", label: "左下" },
  { anchor: "bottom_center", code: "BC", label: "中下" },
  { anchor: "lower_right", code: "LR", label: "右下" },
];

type Overrides = {
  primary_color?: string; secondary_color?: string; accent_color?: string;
  bg_color?: string; border_color?: string; bg_alpha?: number;
  title_font?: string; body_font?: string; scale?: number; orientation?: string;
  subtitle_font?: string; subtitle_size_ratio?: number; subtitle_color?: string;
};

export interface Packaging {
  pack_code: PackCode;
  theme_overrides: Overrides;
  subtitle_enabled: boolean;
  subtitle_role_styles_enabled: boolean;
  subtitle_display_replace_preset?: "none" | "short_drama_cn";
  subtitle_display_replacements?: Record<string, string>;
  subtitle_anchor_lock?: boolean;
}
export interface Frame {
  width: number;
  height: number;
  platform_safe_zone: string;
  packaging: Packaging;
}
type Design = {
  pack_code?: PackCode;
  fields: Record<string, string>;
  animation?: string;
  theme_overrides: Overrides;
};
export interface OverlayItem {
  overlay_id: string;
  slot_type: Slot;
  text: string;
  start_ms: number;
  end_ms: number;
  anchor: NineGridAnchor;
  style_preset: string;
  fg_color: string;
  bg_color: string;
  design?: Design;
}
export interface SubtitleCue {
  cue_id: string;
  start_ms: number;
  end_ms: number;
  text: string;
  role: string;
  typo_hint?: { wrong_term: string; suggested_term: string; source: string };
}
export type StyleChoice = { packaging: Packaging; item: OverlayItem };
export const defaultPackaging = (pack_code = catalog.default as PackCode): Packaging => ({
  pack_code, theme_overrides: {}, subtitle_enabled: true, subtitle_role_styles_enabled: true,
});

const fieldNames: Record<Slot, [string, string, string, string, string?]> = {
  character_intro: ["姓名", "subtitle", "身份说明", "badge", "徽章"],
  plot_caption: ["地点", "subtitle", "剧情说明", "time_label", "时间"],
  chapter_card: ["章节标题", "subtitle", "副标题", "episode_label", "集标"],
  callout_badge: ["重点文案", "subtext", "补充文案", ""],
};
const samples: Record<PackCode, Record<Slot, string[]>> = {
  gufeng_ink: {
    character_intro: ["沈清霜", "镇北王府嫡女 · 执掌暗卫", "领衔主演"],
    plot_caption: ["镇北王府", "真相揭晓前夕", "三年前 · 冬夜"],
    chapter_card: ["雪夜归人", "一纸旧约 · 半生浮沉", "第一集"],
    callout_badge: ["身份曝光", "全场震动"],
  },
  modern_urban: {
    character_intro: ["程夏", "设计总监 · 城市计划", "主理人"], plot_caption: ["南城天台", "最后一次面谈", "今天 · 18:30"],
    chapter_card: ["日落之后", "下一站 · 城市之光", "第二集"], callout_badge: ["意外重逢", "心跳漏了一拍"],
  },
  suspense_noir: {
    character_intro: ["陈默", "刑侦支队 · 专案组", "队长"], plot_caption: ["旧港仓库", "失联后的第七天", "凌晨 · 03:15"],
    chapter_card: ["消失的证人", "档案 017 · 雨夜来电", "第三集"], callout_badge: ["线索中断", "记录已被清空"],
  },
  anime_cyber: {
    character_intro: ["星野", "破晓战队 · 先锋", "王牌"], plot_caption: ["天际竞技场", "最后的挑战者", "决赛日"],
    chapter_card: ["逆风觉醒", "燃尽最后一秒", "第四集"], callout_badge: ["极限反击", "胜负未定"],
  },
  period_warm: {
    character_intro: ["林小满", "红星厂 · 放映员", "主演"], plot_caption: ["老街电影院", "故事开始的地方", "1986 年 · 夏"],
    chapter_card: ["旧时光", "被风吹过的夏天", "第五集"], callout_badge: ["久别重逢", "一切如昨"],
  },
  cinematic_vertical_plaque: {
    character_intro: ["陆沉舟", "暗卫统领 · 执刃护主", "领衔"],
    plot_caption: ["镇北王府密室", "真相揭晓", "三年前 · 冬夜"],
    chapter_card: ["长风破夜", "一诺千钧 · 风云再起", "第六集"],
    callout_badge: ["底牌揭晓", "逆转全局"],
  },
};

export function sampleCard(code: PackCode, slot: Slot): OverlayItem {
  const config = catalog.packs[code].config;
  const spec = config.slots[slot];
  const [text, detail, label] = samples[code][slot];
  const [, sub, , tag] = fieldNames[slot];
  return {
    overlay_id: "", text, slot_type: slot, start_ms: 0, end_ms: spec.default_duration_ms,
    anchor: spec.default_anchor as NineGridAnchor, style_preset: "",
    fg_color: config.palette.primary_color, bg_color: config.palette.bg_color,
    design: { fields: { [sub]: detail, ...(tag ? { [tag]: label } : {}) }, theme_overrides: {} },
  };
}
export function sampleCue(role: string): SubtitleCue {
  return { cue_id: "", role, text: role === "monologue" ? "原来，他一直都记得。" :
    role === "narration" ? "这一别，便是三年。" : "我等你很久了。", start_ms: 0, end_ms: 3600 };
}

type Layer = {
  url: string; x: number; y: number; w: number; h: number; start_ms: number; end_ms: number;
  motion: { fade_in_ms: number; fade_out_ms: number; dx: number; dy: number };
};
type Source = { kind: "card"; item: OverlayItem; overlaps_subtitle: boolean } | { kind: "subtitle"; cue: SubtitleCue };
const artworkCache = new Map<string, Promise<Layer[]>>();
function getArtwork(key: string) {
  let result = artworkCache.get(key);
  if (!result) {
    result = invoke<Layer[]>("editor_preview_style", JSON.parse(key));
    if (artworkCache.size >= 48) artworkCache.delete(artworkCache.keys().next().value!);
    artworkCache.set(key, result);
    result.catch(() => artworkCache.delete(key));
  }
  return result;
}

// 不把播放器时间、工程媒体路径或其他轨道送入预览缓存。
export function Artwork({ frame, item, cue, time, overlaps = false, fit = false, selected, onSelect, onReady }: {
  frame: Frame; item?: OverlayItem; cue?: SubtitleCue; time?: number; overlaps?: boolean;
  fit?: boolean; selected?: boolean; onSelect?: () => void; onReady?: () => void;
}) {
  const source: Source = item ? { kind: "card", item, overlaps_subtitle: overlaps } : { kind: "subtitle", cue: cue! };
  const { width, height, packaging, platform_safe_zone } = frame;
  const key = JSON.stringify({ frame: { width: width & ~1, height: height & ~1, packaging, platform_safe_zone }, source });
  const [state, setState] = useState<{ key: string; layers?: Layer[]; error?: string }>();
  const [retry, setRetry] = useState(0);
  useEffect(() => {
    let active = true;
    const timer = window.setTimeout(() => {
      getArtwork(key).then(
        (layers) => { if (active) setState({ key, layers }); },
        (err) => { if (active) setState({ key, error: publicErr(err, "图层预览失败") }); },
      );
    }, fit ? 60 : 0);
    return () => { active = false; window.clearTimeout(timer); };
  }, [key, fit, retry]);

  if (state?.key !== key) return null;
  if (state.error) return <button type="button" className="hs-error" title={state.error} onClick={() => setRetry(retry + 1)}>预览失败 · 重试</button>;
  const layer = time === undefined ? state.layers?.[0] : state.layers?.find((l) => l.start_ms <= time && time < l.end_ms);
  if (!layer) return null;
  const label = item?.text ?? cue?.text;
  if (fit) return <img className="hs-fit" src={layer.url} draggable={false} alt={label} />;
  const t = time === undefined ? (layer.end_ms - layer.start_ms) / 2 : time - layer.start_ms;
  const { fade_in_ms: entry, fade_out_ms: exit, dx, dy } = layer.motion;
  const progress = entry ? Math.min(1, Math.max(0, t / entry)) : 1;
  const offset = (1 - progress) ** 2;
  const style: CSSProperties = {
    opacity: exit ? Math.max(0, Math.min(progress, (layer.end_ms - layer.start_ms - t) / exit)) : 1,
    left: ((layer.x + Math.round(dx * offset)) * 100) / (width & ~1) + "%",
    top: ((layer.y + Math.round(dy * offset)) * 100) / (height & ~1) + "%",
    width: (layer.w * 100) / (width & ~1) + "%",
  };
  const image = <img src={layer.url} onLoad={onReady} draggable={false} alt={label} />;
  return onSelect ? (
    <button type="button" className={"hs-layer" + (selected ? " is-selected" : "")}
      onClick={onSelect} title="在属性面板中编辑" style={style}>{image}</button>
  ) : <span className="hs-layer" style={style}>{image}</span>;
}

export function Options({ items }: { items: Record<string, string> }) {
  return <>{Object.entries(items).map(([id, name]) => <option key={id} value={id}>{name}</option>)}</>;
}

export function SlotPicker({ value, onPick }: { value: Slot; onPick: (s: Slot) => void }) {
  return <div className="hs-slots">{slots.map((slot) => (
    <button type="button" key={slot} aria-pressed={value === slot} onClick={() => onPick(slot)}>
      {catalog.packs.modern_urban.config.slots[slot].label}
    </button>
  ))}</div>;
}

export function CardFields({ item, change, pack }: { item: OverlayItem; change: (v: OverlayItem) => void; pack: PackCode }) {
  const [name, sub, desc, tag, badge] = fieldNames[item.slot_type];
  const d = item.design!;
  const spec = catalog.packs[d.pack_code || pack].config.slots[item.slot_type];
  const setDesign = (patch: Partial<Design>) => change({ ...item, design: { ...d, ...patch } });
  const extra = (field: string, label: string) => (
    <label className="hm-field"><span>{label}</span><input value={d.fields[field] || ""} maxLength={120}
      onChange={(e) => setDesign({ fields: { ...d.fields, [field]: e.target.value } })} /></label>
  );
  return <>
    <div className={tag ? "hs-main-fields" : undefined}>
      <label className="hm-field"><span>{name}</span><input value={item.text} maxLength={120} required
        onChange={(e) => change({ ...item, text: e.target.value })} /></label>
      {tag && extra(tag, badge!)}
    </div>
    {extra(sub, desc)}
    <div className={item.slot_type === "character_intro" ? "hm-time-pair" : undefined}>
      <label className="hm-field"><span>入场动效</span>
        <select value={d.animation || "auto"} onChange={(e) => setDesign({ animation: e.target.value })}>
          <Options items={{ ...animations, auto: "自动 · " + animations[spec.animation as keyof typeof animations] }} />
        </select>
      </label>
      {item.slot_type === "character_intro" &&
        <label className="hm-field"><span>排列</span>
          <select value={d.theme_overrides.orientation || ""} onChange={(e) =>
            setDesign({ theme_overrides: { ...d.theme_overrides, orientation: e.target.value || undefined } })}>
            <option value="">跟随主题</option><option value="horizontal">横排</option><option value="vertical">竖排</option>
          </select>
        </label>}
    </div>
  </>;
}

function ColorControls({ pack, value, onChange }: { pack: PackCode; value: Overrides; onChange: (v: Overrides) => void }) {
  const cfg = catalog.packs[pack].config;
  const alpha = Math.round((value.bg_alpha ?? cfg.palette.bg_alpha) * 100);
  return <>
    <div className="hs-colors">
      {([["primary_color", "主色"], ["secondary_color", "辅色"], ["accent_color", "强调"], ["border_color", "饰线"], ["bg_color", "底色"]] as const)
        .map(([field, name]) => (
          <label key={field}>{name}<input type="color" value={value[field] || cfg.palette[field]}
            onChange={(e) => onChange({ ...value, [field]: e.target.value })} /></label>
        ))}
    </div>
    <label className="hs-slider">底色不透明度
      <input type="range" min={0} max={100} value={alpha} onChange={(e) => onChange({ ...value, bg_alpha: +e.target.value / 100 })} />
      <span>{alpha}%</span>
    </label>
    <div className="hm-time-pair">
      {(["title_font", "body_font"] as const).map((field) => (
        <label className="hm-field" key={field}><span>{field === "title_font" ? "标题字体" : "正文字体"}</span>
          <select value={value[field] || cfg.typography[field]} onChange={(e) => onChange({ ...value, [field]: e.target.value })}>
            <Options items={fonts} />
          </select>
        </label>
      ))}
    </div>
  </>;
}

function PackOptions() {
  return <>{packs.map((p) => <option key={p.pack_code} value={p.pack_code}>{p.name}</option>)}</>;
}

export function ThemeSettings({ frame, busy, save, subtitle = false }: {
  frame: Frame; busy: boolean; save: (settings: Packaging, zone: string) => void; subtitle?: boolean;
}) {
  const [next, setNext] = useState(frame.packaging);
  const [zone, setZone] = useState(frame.platform_safe_zone);
  const config = catalog.packs[next.pack_code].config;
  const [role, setRole] = useState("dialogue");
  const ov = next.theme_overrides;
  const setOv = (theme_overrides: Overrides) => setNext({ ...next, theme_overrides });
  const preview = { ...frame, packaging: next, platform_safe_zone: zone };
  const [show, setShow] = useState(subtitle);
  return <div className="hs-settings">
    <button className="hs-toggle" type="button" onClick={() => setShow(!show)} aria-expanded={show}>
      <span>{subtitle ? "字幕样式" : "工程主题"}</span><b>{catalog.packs[next.pack_code].name} {show ? "⌃" : "⌄"}</b>
    </button>
    {show && <div className="hs-stack">
      <label className="hm-field">套用至工程
        <select value={next.pack_code} onChange={(e) => {
          const code = e.target.value as PackCode;
          setNext({ ...next, pack_code: code, theme_overrides: {} });
        }}><PackOptions /></select>
      </label>
      <div className="hs-proof">
        <Artwork fit frame={preview} {...(subtitle ? { cue: sampleCue(role) } : { item: sampleCard(next.pack_code, "chapter_card") })} />
      </div>
      {subtitle ? <>
        <div className="hs-segments">{Object.entries(roles).map(([id, text]) =>
          <button type="button" key={id} aria-pressed={role === id} onClick={() => setRole(id)}>{text}</button>)}</div>
        <label className="hs-check"><input type="checkbox" checked={next.subtitle_enabled}
          onChange={(e) => setNext({ ...next, subtitle_enabled: e.target.checked })} />预览及导出字幕</label>
        <label className="hs-check"><input type="checkbox" checked={next.subtitle_role_styles_enabled}
          onChange={(e) => setNext({ ...next, subtitle_role_styles_enabled: e.target.checked })} />区分对白、独白和旁白</label>
        <label className="hs-check"><input type="checkbox" checked={next.subtitle_anchor_lock !== false}
          onChange={(e) => setNext({ ...next, subtitle_anchor_lock: e.target.checked })} />全剧固定对白字幕位置</label>
        <label className="hs-check" title="仅影响字幕预览与导出，不修改原剧本与配音稿">
          <input type="checkbox" checked={next.subtitle_display_replace_preset === "short_drama_cn"}
            onChange={(e) => setNext({ ...next, subtitle_display_replace_preset: e.target.checked ? "short_drama_cn" : "none" })} />
          敏感字展示替换（死→亖）
        </label>
        <div className="hm-time-pair">
          <label className="hm-field">字幕字体
            <select value={ov.subtitle_font || config.subtitle_styles.dialogue.font} onChange={(e) => setOv({ ...ov, subtitle_font: e.target.value })}><Options items={fonts} /></select>
          </label>
          <label className="hm-field">字号
            <select value={ov.subtitle_size_ratio ?? config.subtitle_styles.dialogue.size_ratio} onChange={(e) => setOv({ ...ov, subtitle_size_ratio: +e.target.value })}>
              <option value="0.042">小</option><option value="0.05">标准</option><option value="0.058">大</option>
            </select>
          </label>
        </div>
        <label className="hs-check">统一字色
          <input type="color" value={ov.subtitle_color || ov.primary_color || config.subtitle_styles.dialogue.primary_color}
            onChange={(e) => setOv({ ...ov, subtitle_color: e.target.value })} />
          <button type="button" className="hm-link-btn" onClick={() => setOv({ ...ov, subtitle_color: undefined })}>跟随主题</button>
        </label>
      </> : <>
        <ColorControls pack={next.pack_code} value={ov} onChange={setOv} />
        <label className="hm-field">平台安全区
          <select value={zone} onChange={(e) => setZone(e.target.value)}>
            <option value="short_drama_vertical">短剧竖屏</option><option value="standard">标准</option>
          </select>
        </label>
      </>}
      <div className="hm-action-pair">
        <button type="button" className="hm-btn hm-btn-sm" onClick={() => setOv(subtitle ?
          { ...ov, subtitle_size_ratio: undefined, subtitle_font: undefined, subtitle_color: undefined } :
          { subtitle_size_ratio: ov.subtitle_size_ratio, subtitle_font: ov.subtitle_font, subtitle_color: ov.subtitle_color })}>重置</button>
        <button type="button" className="hm-btn hm-btn-primary hm-btn-sm hm-flex-1" disabled={busy}
          onClick={() => save(next, zone)}>应用到工程</button>
      </div>
    </div>}
  </div>;
}

export function OverlayForm({ frame, initial, time, duration, busy, save, remove, onGrid }: {
  frame: Frame; initial?: OverlayItem; time: number; duration: number; busy: boolean;
  save: (item: OverlayItem) => void; remove?: () => void; onGrid: (show: boolean) => void;
}) {
  const [item, change] = useState<OverlayItem>(() => {
    if (!initial) return sampleCard(frame.packaging.pack_code, "character_intro");
    if (initial.design) return initial;
    return { ...initial, design: {
      fields: {}, theme_overrides: { primary_color: initial.fg_color, bg_color: initial.bg_color, accent_color: initial.bg_color },
    } };
  });
  const [start, setStart] = useState(String(item.start_ms / 1000));
  const [end, setEnd] = useState(String(item.end_ms / 1000));
  const [length, setLength] = useState(String((item.end_ms - item.start_ms) / 1000));
  const d = item.design!;
  const code = d.pack_code || frame.packaging.pack_code;
  const ov = d.theme_overrides;
  const edit = Boolean(item.overlay_id);
  const update = (theme_overrides: Overrides) => change({ ...item, design: { ...d, theme_overrides } });
  const from = edit ? Math.round(+start * 1000) : Math.round(time);
  const until = edit ? Math.round(+end * 1000) : Math.min(duration, from + Math.round(+length * 1000));
  const valid = item.text.trim() && until > from && from >= 0 && until <= duration;
  const zoom = Math.round((ov.scale ?? 1) * 100);
  const pickSlot = (slot: Slot) => {
    if (item.slot_type === slot) return;
    const next = sampleCard(code, slot);
    setLength(String(next.end_ms / 1000));
    change({ ...next, overlay_id: item.overlay_id, design: { ...next.design!, pack_code: d.pack_code } });
  };
  useEffect(() => () => onGrid(false), [onGrid]);
  return (
    <form className="hs-stack hs-form" onSubmit={(e) => {
      e.preventDefault();
      if (valid) save({ ...item, text: item.text.trim(), start_ms: from, end_ms: until });
    }}>
      <div className="hs-row"><strong>{edit ? "包装属性" : "添加包装"}</strong><span>{catalog.packs[code].name}</span></div>
      <SlotPicker value={item.slot_type} onPick={pickSlot} />
      <div className="hs-proof hs-card-proof">
        {item.text.trim() ? <Artwork fit frame={frame} item={item} /> : "输入主文案预览"}
      </div>
      <label className="hm-field">单卡主题
        <select value={d.pack_code || ""} onChange={(e) => change({ ...item,
          design: { ...d, pack_code: (e.target.value || undefined) as PackCode | undefined, theme_overrides: {} },
        })}>
          <option value="">跟随工程 · {catalog.packs[frame.packaging.pack_code].name}</option>
          <PackOptions />
        </select>
      </label>
      <CardFields item={item} change={change} pack={code} />
      <details className="hs-detail">
        <summary>颜色与字体</summary>
        <div className="hs-stack">
          <ColorControls pack={code} value={ov} onChange={update} />
          <button className="hm-link-btn" type="button" onClick={() => update({ scale: ov.scale, orientation: ov.orientation })}>还原配色与字体</button>
        </div>
      </details>
      <label className="hs-slider">缩放
        <input type="range" min={50} max={180} step={5} value={zoom} onChange={(e) => update({ ...ov, scale: +e.target.value / 100 })} />
        <span>{zoom}%</span>
      </label>
      <div className="hs-row">放置位置<span>{ANCHOR_GRID.find((c) => c.anchor === item.anchor)?.label}</span></div>
      <div className="hm-nine-grid-picker" onMouseEnter={() => onGrid(true)} onMouseLeave={() => onGrid(false)}
        onFocus={() => onGrid(true)} onBlur={() => onGrid(false)}>
        {ANCHOR_GRID.map((c) => <button key={c.anchor} type="button" title={c.label} aria-label={c.label}
          className={"hm-grid-cell" + (c.anchor === item.anchor ? " is-selected" : "")}
          onClick={() => change({ ...item, anchor: c.anchor })}>{c.code}</button>)}
      </div>
      {edit ? <div className="hm-time-pair">
        {([["开始", start, setStart], ["结束", end, setEnd]] as const).map(([name, value, setter]) =>
          <label className="hm-field" key={name}>{name}（秒）
            <input type="number" min={0} max={duration / 1000} step="0.001" required value={value} onChange={(e) => setter(e.target.value)} />
            <button type="button" className="hm-link-btn" onClick={() => setter(String(Math.round(time) / 1000))}>取播放头</button>
          </label>)}
      </div> : <label className="hm-field">持续时间（秒）
        <input type="number" min="0.3" max="30" step="0.1" required value={length} onChange={(e) => setLength(e.target.value)} />
      </label>}
      {!valid && <span className="hs-warning">请检查文案和起止时间，播放头须在片段内。</span>}
      <div className="hm-action-pair hs-actions">
        <button className="hm-btn hm-btn-primary hm-flex-1" type="submit" disabled={busy || !valid}>
          {edit ? "保存修改" : "添加到 " + formatClock(time)}
        </button>
        {remove && <button className="hm-btn hm-btn-danger" type="button" disabled={busy} onClick={remove}>删除</button>}
      </div>
    </form>
  );
}
