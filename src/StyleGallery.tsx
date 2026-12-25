import { Icon } from "./EditorIcon";
import { memo, useEffect, useId, useState, type CSSProperties } from "react";
import catalog from "./timelineStyles.json";
import { ANCHOR_GRID, Artwork, CardFields, defaultPackaging, packs, roles, sampleCard, sampleCue, SlotPicker, slots,
  type Frame, type OverlayItem, type PackCode, type StyleChoice, type Slot } from "./TimelineStyle";

const colors: Record<PackCode, string[]> = {
  gufeng_ink: ["#12263a", "#547982", "#c6c9b5", "#122b35", "#091923", "#fff0c5"],
  modern_urban: ["#222f66", "#7a89be", "#ffc0a3", "#283b67", "#101934", "#ffdda5"],
  suspense_noir: ["#060c14", "#18364a", "#668088", "#12202e", "#08111c", "#fc594b"],
  anime_cyber: ["#251854", "#903880", "#ff8351", "#511f6b", "#1a1145", "#ffe190"],
  period_warm: ["#482c30", "#c67a51", "#f4ce86", "#663d37", "#2e2526", "#ffe6af"],
  cinematic_vertical_plaque: ["#101318", "#2d343d", "#c7b189", "#171c22", "#0b0d10", "#f5e4be"],
};

// 仅用于样式库的矢量布景，不写入工程。预览中的标题、文字和装饰由本地导出引擎绘制。
export const Scene = memo(function Scene({ code, small = false, ratio = 16/9 }: { code: PackCode; small?: boolean; ratio?: number }) {
  const uid = "sky" + useId().replace(/[^a-z0-9]/gi, "");
  const [top, mid, low, far, near, sun] = colors[code];
  const ink = code === "gufeng_ink" || code === "cinematic_vertical_plaque";
  const warm = code === "period_warm";
  const cyber = code === "anime_cyber";
  const noir = code === "suspense_noir";
  const ref = (suffix: string) => "url(#" + uid + suffix + ")";
  const sx = warm ? 216 : ink ? 586 : 614;
  const sy = warm ? 207 : cyber ? 220 : 117;
  // 竖构图按题材的视觉重心取景，不把日月、檐角和灯光切在画面外。
  const viewWidth = 450 * ratio;
  const center = warm ? 198 : ink ? 616 : noir ? 540 : cyber ? 581 : 552;
  const left = Math.max(0, Math.min(800 - viewWidth, center - viewWidth / 2));
  return <svg className="hs-scene" viewBox={[left, 0, viewWidth, 450].join(" ")} preserveAspectRatio="xMidYMid slice" aria-hidden="true">
    <defs>
      <linearGradient id={uid + "sky"} x2="0" y2="1">
        <stop stopColor={top} /><stop offset=".39" stopColor={mid} /><stop offset=".65" stopColor={low} /><stop offset="1" stopColor={far} />
      </linearGradient>
      <radialGradient id={uid + "haze"}>
        <stop stopColor={sun} stopOpacity=".43" /><stop offset="1" stopColor={sun} stopOpacity="0" />
      </radialGradient>
      <linearGradient id={uid + "ridge"} x2="0" y2="1">
        <stop stopColor={far}/><stop offset="1" stopColor={mid} stopOpacity=".4"/>
      </linearGradient>
      <pattern id={uid + "windows"} width="11" height="17" patternUnits="userSpaceOnUse">
        <path d="M1 1h3v3H1zM6 7h4v2H6z" fill={sun} opacity=".5" />
      </pattern>
      <linearGradient id={uid + "veil"} x2="0" y2="1">
        <stop stopColor="#050812" stopOpacity=".12"/><stop offset=".46" stopColor="#050812" stopOpacity=".19"/>
        <stop offset="1" stopColor="#050812" stopOpacity=".66"/>
      </linearGradient>
      {!small && <filter id={uid + "grain"}><feTurbulence type="fractalNoise" baseFrequency=".74" numOctaves="2" stitchTiles="stitch" /></filter>}
    </defs>
    <rect width="800" height="450" fill={ref("sky")} />
    <circle cx={sx} cy={sy} r="243" fill={ref("haze")} />
    {!noir && <circle cx={sx} cy={sy} r={cyber ? 138 : ink ? 43 : warm ? 62 : 29} fill={sun} opacity=".93"/>}
    {cyber && Array.from({ length: 10 }, (_, i) =>
      <rect key={i} x="462" y={191 + i * 16} width="315" height={1 + i * 1.3} fill={mid} />)}
    {(ink || warm) ? <>
      {Array.from({ length: 4 }, (_, i) => {
        const path = Array.from({ length: 201 }, (_, j) => {
          const x = j * 4;
          const y = 224 + i * 48 - Math.abs(x - 420) * .15 + Math.sin(j / 11 + i * 7) * 24 +
            Math.sin(j / 21 + i * 5) * 29 + Math.sin(j / 4.2 + 3 * i) * 9 + Math.sin(j / 1.8) * 4 + Math.cos(j * 11) * 2.1;
          return "L" + x + " " + y.toFixed(1);
        }).join("");
        return <path key={i} d={"M0 450" + path + "L800 450Z"} fill={i < 3 ? ref("ridge") : near} opacity={.47 + .17 * i} />;
      })}
      <path d="M0 308 Q260 246 408 296 T800 289 Q533 294 417 315 T0 349Z" fill={low} opacity=".13"/>
      {ink ? <>
        <g fill={near} transform="translate(686 212)">
          {[0, 1, 2, 3].map((i) => <g key={i} transform={"translate(0 " + i * 21 + ") scale(" + (.78 + i * .12) + ")"}>
            <path d="M-40 6 Q-18 5 0 -10 Q18 5 40 6 L31 10 L-31 10Z M-19 10H19V34H-19Z"/>
            <path d="M-12 13h3v6h-3zM-5 13h3v6h-3zM6 13h3v6H6z" fill={sun} opacity=".65"/>
          </g>)}
          <path d="M-2 -5L0 -28L2 -5ZM-39 77H39V158H-39Z"/>
        </g>
        {Array.from({length: 58}, (_,i) => {
          const x = i * 15;
          const size = 4 + Math.abs(Math.cos(i * 15)) * 21;
          const y = 387 - Math.abs(400-x)*.23 + 42*Math.sin(i*.17);
          return <path key={i} d={"M"+x+" "+y+"l-"+size+" "+size*3+"h"+size*2+"Z"} fill={near}/>;
        })}
        <g fill={near}><path d="M0 0H31L42 110L31 183L60 367L46 450H0Z"/>
          <path d="M18 31L144 78L220 65L326 86L223 71L149 89L209 151L129 89L17 62Z"/>
          {Array.from({length:68},(_,i)=><ellipse key={i} cx={i*4} cy={35+Math.sin(i*.46)*12+Math.sin(i*3.71)*20+i*.54}
            rx={10+(i%5)*3} ry={6+(i%4)*2} opacity=".86"/>)}
        </g>
      </> : <g stroke={near} fill="none">
        <path d="M0 40Q321 197 657 107T900 72M0 51Q340 242 657 123L810 91" strokeWidth="2"/>
        <path d="M657 87L647 420M619 109L689 105M627 125L680 121" strokeWidth="7"/>
        <path d="M-10 376L104 299L212 371V460H0Z M550 403L730 278L815 334V455H550Z" fill={near}/>
        <path d="M85 376h25v36H85ZM732 352h34v40h-34Z" fill={sun}/>
      </g>}
      {Array.from({length:6},(_,i) => <path key={i} d="M-10 -4 Q-3 -5 0 2 Q4 -6 10 -4 Q4 -4 0 5Q-5 -3 -10 -4"
        transform={"translate("+(316+i*25)+" "+(97+Math.sin(i*4)*16-i*5)+") scale("+(.5+i*.08)+")"} fill={near}/>)}
    </> : <>
      {[0, 1, 2].map((row) => <g key={row} fill={row===2?near:far} opacity={.44+.28*row}>
        {Array.from({length: 24},(_,i) => {
          const w = 18 + (i * 13 + row * 8) % 33;
          const y = 310 - Math.pow(Math.cos(i*1.69+row*2),2)*(Math.abs(i-12)*14+41) + 32*row;
          return <g key={i} transform={"translate("+(i*36-12*row)+" "+y+")"}>
            <path d={"M0 450V0H"+w+"V450Z"} />
            <rect width={w-4} x="2" y="4" height="184" fill={ref("windows")} opacity={i%2 ? .5 : .9} />
            {i%4===1 && <path d="M3 0V-12H12V-27H14V-12H20V0Z"/>}
          </g>;
        })}
      </g>)}
      {noir ? <>
        <path d="M0 450V353L350 300H448L800 353V450Z" fill="#0b151a"/>
        <path d="M190 450L380 304L250 450ZM650 450L471 309L620 450Z" fill={sun} opacity=".45"/>
        <path d="M661 326V85H584" fill="none" stroke={near} strokeWidth="7" />
        <path d="M572 89H608L684 332H458Z" fill={sun} opacity=".14"/>
        <path d="M569 88H602" stroke={sun} strokeWidth="7"/>
        {Array.from({length:145},(_,i)=><path key={i} d={"M"+(i*37%835)+" "+(i*173%450)+"l-7 21"} stroke="#ecf8ff" opacity=".13"/>)}
      </> : <path d="M0 395Q325 311 800 361L800 450H0Z" fill={near}/>}
      {cyber && <g transform="skewX(-33)">
        {Array.from({length:10},(_,i)=><rect key={i} x={i*31+32} y={-120+i*29} width={i%3?6:18} height="570" opacity=".75" fill={i%2 ? "#ff4867" : "#ffdb70"}/>)}
      </g>}
    </>}
    <rect width="800" height="450" fill={ref("veil")} />
    {!small && <rect width="800" height="450" filter={ref("grain")} opacity=".09" />}
  </svg>;
});

const ratios = { "16:9": [1280, 720], "9:16": [720, 1280], "1:1": [720, 720] };
const ThemeTile = memo(function ThemeTile({ code, active, onSelect }: {
  code: PackCode; active: boolean; onSelect: (id: PackCode) => void;
}) {
  const p = catalog.packs[code];
  const cover = { ...sampleCard(code, "chapter_card"), design: { fields: {}, theme_overrides: {} } };
  return (
    <button type="button" className="hs-tile" aria-label={p.name} title={p.description}
      aria-pressed={active} onClick={() => onSelect(code)}>
      <span className="hs-cover">
        <Scene code={code} small />
        <Artwork fit frame={{ width: 1280, height: 720, packaging: defaultPackaging(code), platform_safe_zone: "standard" }}
          item={cover} />
        {active && <i><Icon name="check" /></i>}
      </span>
      <span className="hs-caption"><strong>{p.name}</strong><small>{p.category}</small></span>
    </button>
  );
});

function StylePlayer({ item, frame, role }: { item: OverlayItem; frame: Frame; role: string }) {
  const { width, height, packaging } = frame;
  const code = packaging.pack_code;
  const [guides, setGuides] = useState(false);
  const [time, setTime] = useState<number | null>(null);
  const [startedAt, setStartedAt] = useState<number | null>(null);
  const duration = item.end_ms;
  const current = time ?? Math.min(900, duration / 2);
  const playing = startedAt !== null;

  useEffect(() => {
    if (startedAt === null) return;
    let id: number;
    const tick = (now: number) => {
      const ms = Math.max(0, now - startedAt);
      if (ms >= duration) {
        setStartedAt(null);
        setTime(null);
        return;
      }
      setTime(ms);
      id = requestAnimationFrame(tick);
    };
    id = requestAnimationFrame(tick);
    return () => cancelAnimationFrame(id);
  }, [startedAt, duration]);

  function start(from: number) {
    setTime(from);
    setStartedAt(performance.now() - from);
  }

  return <>
    <div className="hs-screen">
      <div className="hs-ambient" aria-hidden="true"><Scene code={code} small /></div>
      <div className="hs-film" style={{ "--ratio": width / height } as CSSProperties}>
        <Scene code={code} ratio={width / height}/>
        {item.text.trim() && <Artwork frame={frame} item={item} time={current} overlaps={!!role} />}
        {role && <Artwork frame={frame} cue={sampleCue(role)} />}
        {guides && <div className={"hs-guide" + (width < height ? " is-portrait" : "")} aria-hidden="true" />}
      </div>
    </div>
    <div className="hs-transport">
      <button type="button" className="hs-play" aria-label={playing ? "暂停" : "播放动效"}
        title={playing ? "暂停" : "播放动效"}
        onClick={() => playing ? setStartedAt(null) : start(time ?? 0)}>
        <Icon name={playing ? "pause" : "play"} />
      </button>
      <button type="button" className="hs-icon" aria-label="从头播放" title="从头播放" onClick={() => start(0)}>
        <Icon name="replay" />
      </button>
      <input className="hs-scrub" aria-label="动效时间" type="range" min={0} max={duration - 1}
        value={Math.floor(current)} style={{ "--progress": current / duration * 100 + "%" } as CSSProperties}
        onChange={(e) => { setStartedAt(null); setTime(+e.target.value); }} />
      <small><b>{(current/1000).toFixed(2)}</b> / {(duration/1000).toFixed(2)} s</small>
      <button type="button" className="hs-icon hs-guides" aria-pressed={guides} aria-label="安全区"
        title="显示或隐藏安全区" onClick={() => setGuides(!guides)}>
        <Icon name="guide" /><span>安全区</span>
      </button>
    </div>
  </>;
}

export default function StyleGallery({ onUse, busy }: {
  onUse: (choice: StyleChoice) => void; busy: boolean;
}) {
  const [code, setCode] = useState<PackCode>("gufeng_ink");
  const [slot, setSlot] = useState<Slot>("chapter_card");
  const [ratio, setRatio] = useState<keyof typeof ratios>("16:9");
  const [role, setRole] = useState("dialogue");
  const [expanded, setExpanded] = useState(false);
  const [drafts, setDrafts] = useState<Record<string, OverlayItem>>({});
  const [width, height] = ratios[ratio];
  const pack = catalog.packs[code];
  const packaging = defaultPackaging(code);
  const frame: Frame = { width, height, platform_safe_zone: "short_drama_vertical", packaging };
  const key = code + ":" + slot;
  const item = drafts[key] ?? sampleCard(code, slot);
  const design = item.design!;
  const zoom = Math.round((design.theme_overrides.scale ?? 1) * 100);
  const change = (next: OverlayItem) => setDrafts((all) => ({ ...all, [key]: next }));
  useEffect(() => {
    if (!expanded) return;
    const exit = (e: KeyboardEvent) => { if (e.key === "Escape") setExpanded(false); };
    window.addEventListener("keydown", exit);
    return () => window.removeEventListener("keydown", exit);
  }, [expanded]);

  return <section className={"hs-gallery" + (expanded ? " is-expanded" : "")}>
    <header className="hs-heading">
      <div><h1>剪辑样式库</h1><p>{packs.length} 套主题 · {packs.length * slots.length} 款包装</p></div>
      <button type="button" className="hs-primary" disabled={busy || !item.text.trim()}
        title="选择本地视频并新建工程，不会覆盖已有工程" onClick={() => onUse({ packaging, item })}>
        <Icon name="add" />用此样式新建工程
      </button>
    </header>
    <div className="hs-work">
      <div className="hs-tiles" role="group" aria-label="题材主题">
        {packs.map((p) => <ThemeTile key={p.pack_code} code={p.pack_code as PackCode}
          active={code === p.pack_code} onSelect={setCode} />)}
      </div>
      <div className="hs-theater">
        <div className="hs-theater-head">
          <strong>{pack.name}<span> / {pack.config.slots[slot].label}</span></strong>
          <div className="hs-segments" role="group" aria-label="预览比例">
            {(Object.keys(ratios) as (keyof typeof ratios)[]).map((r) =>
              <button key={r} type="button" aria-pressed={ratio === r} onClick={() => setRatio(r)}>{r}</button>)}
          </div>
          <button type="button" className="hs-icon" aria-label={expanded ? "退出放大" : "放大预览"}
            title={expanded ? "退出放大 (Esc)" : "放大预览"} onClick={() => setExpanded(!expanded)}>
            <Icon name={expanded ? "restore" : "expand"} />
          </button>
        </div>
        <StylePlayer key={key} item={item} frame={frame} role={role} />
      </div>
      <aside className="hs-inspector hs-stack">
        <div className="hs-row"><strong>包装模板</strong>
          <button type="button" className="hs-reset" title="仅重置当前模板" disabled={!drafts[key]}
            onClick={() => setDrafts((all) => {
              const next = { ...all };
              delete next[key];
              return next;
            })}><Icon name="replay" />重置</button>
        </div>
        <SlotPicker value={slot} onPick={setSlot} />
        <div className="hs-stack hs-group">
          <CardFields item={item} change={change} pack={code} />
          {!item.text.trim() && <span className="hs-warning" role="alert">请填写主文案后再新建工程。</span>}
        </div>
        <div className="hs-stack hs-group">
          <strong>画面布局</strong>
          <div className="hs-placement">
            <div className="hs-anchor" role="group" aria-label="包装位置">
              {ANCHOR_GRID.map((cell) => <button key={cell.anchor} type="button" aria-label={cell.label}
                aria-pressed={item.anchor === cell.anchor} title={cell.label}
                onClick={() => change({ ...item, anchor: cell.anchor })}><span /></button>)}
            </div>
            <div className="hs-placement-info">
              <div className="hs-row"><span>位置</span><b>{ANCHOR_GRID.find((a) => a.anchor === item.anchor)?.label}</b></div>
              <label className="hs-scale"><span>缩放</span><b>{zoom}%</b>
                <input className="hs-scrub" aria-label="缩放" type="range" min={50} max={180} step={5} value={zoom}
                  style={{ "--progress": (zoom - 50) / 130 * 100 + "%" } as CSSProperties}
                  onChange={(e) => change({ ...item, design: {
                    ...design, theme_overrides: { ...design.theme_overrides, scale: +e.target.value / 100 },
                  } })} />
              </label>
            </div>
          </div>
        </div>
        <div className="hs-stack hs-group">
          <strong>字幕预览</strong>
          <div className="hs-segments" role="group" aria-label="字幕预览">
            {Object.entries({ ...roles, "": "关闭" }).map(([id, text]) =>
              <button type="button" key={id} aria-pressed={role === id} onClick={() => setRole(id)}>{text}</button>)}
          </div>
        </div>
      </aside>
    </div>
  </section>;
}
