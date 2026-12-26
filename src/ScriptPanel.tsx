import { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { Icon } from "./EditorIcon";
import { formatSecurityErrorHint } from "./cloudPullModel";
import { publicErr } from "./editorTools";
import type { ProjectFile } from "./LocalEditor";
import { editGenres, paceNames, readScript, scoreNames, type ScriptContext, type ScriptScene } from "./scriptProfile";
import catalog from "./timelineStyles.json";
import "./ScriptPanel.css";

type Props = {
  project: ProjectFile;
  busy: boolean;
  pause: () => void;
  save: (profile: ScriptContext, packCode: string | null) => Promise<void>;
};
const fields = [
  ["genre", "题材", 64], ["era", "时代背景", 48], ["style", "视觉风格", 80],
  ["tone", "情绪基调", 80], ["palette", "配乐方向", 200],
] as const;

function isSupportedAnalysisSource(source?: string) {
  return source === "codex" || source === "cloud";
}

export function ScriptPanel(props: Props) {
  const [open, setOpen] = useState(false);
  const [cloudLoggedIn, setCloudLoggedIn] = useState(false);
  const p = props.project.script_context;
  const ready = isSupportedAnalysisSource(p?.analysis_source);
  useEffect(() => {
    let alive = true;
    invoke<{ logged_in?: boolean }>("editor_cloud_auth_status", { verify: false })
      .then((st) => {
        if (alive) setCloudLoggedIn(Boolean(st?.logged_in));
      })
      .catch(() => {});
    const unlistenPromise = listen<{ logged_in?: boolean }>("cloud-auth-changed", (event) => {
      if (alive) setCloudLoggedIn(Boolean(event.payload?.logged_in));
    });
    return () => {
      alive = false;
      void unlistenPromise.then((unlisten) => unlisten());
    };
  }, [open]);
  const modePrefix = p?.analysis_source === "cloud" ? "云端导演 · " : cloudLoggedIn ? "云端导演 · " : "Codex · ";
  return <>
    <button type="button" className="hm-story-entry" disabled={props.busy}
      onClick={() => { props.pause(); setOpen(true); }}>
      <Icon name="list" size={18} />
      <span>
        <strong>{ready ? modePrefix + p!.genre : cloudLoggedIn ? "导入剧本 · 云端导演分析" : "导入剧本 · Codex 基础分析"}</strong>
        <small>{ready ? [paceNames[p!.pace] + "节奏", p!.scenes.length + " 场", p!.tone].join(" · ")
          : p ? "旧版定调 · 请重新导入分析" : cloudLoggedIn ? "慧梦云端导演策略（推荐）" : "本机开放模式，不含云端增强策略"}</small>
      </span>
      <Icon name={ready ? "panel" : "add"} size={15} />
    </button>
    {open && <ScriptDialog {...props} cloudLoggedIn={cloudLoggedIn} close={() => setOpen(false)} />}
  </>;
}

function SceneCard({ scene, index, aligned, change }: {
  scene: ScriptScene; index: number; aligned: boolean; change: (scene: ScriptScene) => void;
}) {
  const d = scene.direction;
  if (!d) return null;
  const muted = d.music_profile === "silence";
  return <details className="hm-script-beat" open={index === 0}>
    <summary><b>{String(index + 1).padStart(2, "0")}　{scene.title}</b>
      <small>{index === 0 ? "起始场" : aligned ? "字幕定位" : "估算位置"} · {scene.mood}</small>
    </summary>
    <div className="hm-script-fields">
      <p className="hm-script-wide">{d.beat}<br /><span>人物意图 · {d.intent}</span></p>
      <label className="hm-field">场次情绪
        <input value={scene.mood} maxLength={40} onChange={e => change({ ...scene, mood: e.target.value })} />
      </label>
      <label className="hm-field">镜头节奏
        <select value={d.pace} onChange={e => change({ ...scene, direction: { ...d, pace: e.target.value as typeof d.pace } })}>
          {Object.entries(paceNames).map(([k,v]) => <option key={k} value={k}>{v}</option>)}
        </select>
      </label>
      <label className="hm-field hm-script-wide">精剪建议
        <textarea rows={2} value={d.edit_hint} maxLength={120}
          onChange={e => change({ ...scene, direction: { ...d, edit_hint: e.target.value } })} />
      </label>
      <label className="hm-script-wide hm-script-pack"><input type="checkbox" checked={d.preserve_pause}
        onChange={e => change({ ...scene, direction: { ...d, preserve_pause: e.target.checked } })} />提示精剪保留情绪停顿</label>
      <label className="hm-field">配乐方向
        <select value={d.music_profile} onChange={e => {
          const music_profile = e.target.value as typeof d.music_profile;
          change({ ...scene, direction: { ...d, music_profile, intensity: music_profile === "silence" ? 0 : d.intensity || 50 } });
        }}>
          {Object.entries(scoreNames).map(([k,v]) => <option key={k} value={k}>{v}</option>)}
        </select>
      </label>
      <label className="hm-field">情绪强度 · {d.intensity}%
        <input type="range" min={muted ? 0 : 1} max={100} disabled={muted} value={d.intensity}
          onChange={e => change({ ...scene, direction: { ...d, intensity: Number(e.target.value) } })} />
      </label>
      <small className="hm-script-wide">
        分析依据 · {d.music_reason}
        {d.sound_role === "diegetic_music" ? "（剧情内音乐）" : d.sound_role === "dramatic_bgm" ? "（剧情情绪 BGM）" : ""}
      </small>
    </div>
  </details>;
}

function ScriptDialog({ project, save, close, busy, cloudLoggedIn }: Props & { cloudLoggedIn: boolean; close: () => void }) {
  const dialog = useRef<HTMLDialogElement>(null);
  const input = useRef<HTMLInputElement>(null);
  const [revision] = useState(project.revision);
  const [raw, setRaw] = useState("");
  const [file, setFile] = useState("");
  const [data, setData] = useState(isSupportedAnalysisSource(project.script_context?.analysis_source) ? project.script_context : null);
  const [pending, setPending] = useState("");
  const [error, setError] = useState("");
  const [usePack, setUsePack] = useState(false);
  const disabled = !!pending || busy;
  const stale = revision !== project.revision;
  const pack = data?.recommended_pack && catalog.packs[data.recommended_pack];
  const chars = Array.from(raw).length;
  const tooLong = chars > 50000;
  const invalid = data && (fields.some(([key]) => !data[key].trim()) || !data.episode_arc?.trim()
    || !data.synopsis.trim() || data.scenes.some(s => !s.direction?.edit_hint.trim() || !s.mood.trim()));
  const cast = data?.characters.map(name =>
    data.cast?.find(role => role.name === name) ?? { name, identity: "", badge: "", clue: "" }
  ) ?? [];
  const aligned = (s: ScriptScene) => !!s.cue_id && project.subtitles.some(c => c.cue_id === s.cue_id);

  useEffect(() => {
    const el = dialog.current!;
    el.showModal();
    return () => el.close();
  }, []);

  async function load(f: File) {
    setPending("正在读取…");
    setError("");
    setRaw("");
    setFile("");
    try {
      const text = await readScript(f);
      if (text.includes("\0") || !text.trim()) throw Error("没有可用的文本，请检查剧本文件。");
      setRaw(text);
      setFile(f.name);
    } catch (e) {
      setError(publicErr(e, "无法读取剧本，请另存为 UTF-8 文本。"));
    } finally { setPending(""); }
  }

  async function analyze() {
    if (!raw.trim() || tooLong || disabled || stale) return;
    setError("");
    setPending(cloudLoggedIn ? "云端导演正在分析…" : "Codex 正在分析…");
    try {
      const next = await invoke<ScriptContext>("editor_analyze_script", {
        scriptText: raw, sourceName: file || "粘贴的剧本", projectId: project.project_id, expectedRevision: revision,
      });
      if (!isSupportedAnalysisSource(next.analysis_source) || !next.scenes?.length) throw Error("未收到有效分场，请重试。");
      setData(next);
      setRaw("");
      setFile("");
      setUsePack(false);
    } catch (e) {
      setError(formatSecurityErrorHint(publicErr(e, cloudLoggedIn ? "云端剧本定调暂不可用，请稍后重试。" : "本机 Codex 未完成分析，请检查登录状态后重试。")));
    } finally { setPending(""); }
  }
  async function apply() {
    if (!data || disabled || stale || invalid) return;
    setPending("正在应用…");
    try {
      await save(data, usePack && pack ? pack.pack_code : null);
      close();
    } catch (e) {
      setError(publicErr(e, "应用失败，请重新打开工程后再试。"));
      setPending("");
    }
  }

  return <dialog ref={dialog} className="hm-script-dialog" aria-label={cloudLoggedIn ? "慧梦云端导演剧本分析" : "Codex 剧本分析"}
    onCancel={e => { e.preventDefault(); if (!disabled) close(); }}>
    <header>
      <div><h2>{data ? "校对剧本分析" : cloudLoggedIn ? "慧梦云端导演剧本分析（推荐，云端策略）" : "本机 Codex 基础分析（开放模式）"}</h2>
        <small>{data ? data.source_name + " · 校对后应用到当前工程" : cloudLoggedIn ? "已连接云端导演策略，仅上传分场剧本文本，不上传原片或工程路径。" : "当前未登录云端，使用本机 Codex 开放模式分析（不含云端增强策略）。"}</small>
      </div>
      <button type="button" className="hm-icon-btn" aria-label="关闭剧本分析" disabled={disabled} onClick={close}><Icon name="close" /></button>
    </header>
    {!data ? <div className="hm-script-main">
      <section>
        <h3>导入本集剧本</h3>
        <input ref={input} type="file" hidden accept=".txt,.md,.srt,.docx,.fountain"
          onChange={e => {
            const f = e.currentTarget.files?.[0];
            e.currentTarget.value = "";
            if (f) void load(f);
          }} />
        <button type="button" className="hm-script-pick" onClick={() => input.current?.click()} disabled={disabled}>
          <Icon name="import" size={23} /><b>{file || "选择剧本文件"}</b>
          <small>DOCX / TXT / MD / SRT / Fountain</small>
        </button>
        <label className="hm-field">{file ? "正文预览" : "或粘贴剧本正文"} · {chars.toLocaleString()} / 50,000 字
          <textarea value={raw} disabled={disabled} rows={9}
            onChange={e => { setRaw(e.target.value); setError(""); if (!e.target.value) setFile(""); }}
            placeholder="粘贴含场景、人物对白及动作的正文，保留分场和换行。" />
        </label>
      </section>
      <section>
        <h3>分析结果将用于</h3>
        <div className="hm-script-guide">
          <Icon name="magic" size={19} /><div><b>一键精剪</b><p>结合实拍画面，识别该保留的表演停顿、转折与可压缩的过场。</p></div>
          <Icon name="music" size={19} /><div><b>剧情配乐</b><p>按场次匹配本地曲库的情绪与强度，需要留白时只保留原声。</p></div>
          <Icon name="overlay" size={19} /><div><b>包装样式</b><p>提取主要人物的登场身份。精剪时在清晰露脸的镜头中自动避让字幕和花字。</p></div>
        </div>
        {project.script_context && <small>上次定调 · {project.script_context.genre}。新结果确认前不会覆盖原设置。</small>}
        <div className="hm-script-notice">
          {cloudLoggedIn
            ? "点击分析后，将经加密签名通道把剧本文本发送至慧梦云端导演分析服务。不附带工程、视频、原声或已有字幕。"
            : "当前使用本机 Codex 基础开放模式（不含云端导演增强策略）。点击分析后，本机 Codex 会将剧本正文发送至已登录的服务，可能消耗账户额度。"}
        </div>
      </section>
    </div> : <div className="hm-script-main is-review">
      <section>
        <h3>全剧定调</h3>
        <div className="hm-script-fields">
          {fields.map(([key,label,max]) => <label key={key} className={"hm-field" + (key === "palette" ? " hm-script-wide" : "")}>{label}
            <input value={data[key]} maxLength={max} onChange={e => setData({ ...data, [key]: e.target.value })} />
          </label>)}
          <label className="hm-field">精剪类型
            <select value={data.edit_genre} onChange={e => setData({ ...data, edit_genre: e.target.value as ScriptContext["edit_genre"] })}>
              {Object.entries(editGenres).map(([k,v]) => <option key={k} value={k}>{v}</option>)}
            </select>
          </label>
          <label className="hm-field">卡点节奏
            <select value={data.pace} onChange={e => setData({ ...data, pace: e.target.value as ScriptContext["pace"] })}>
              {Object.entries(paceNames).map(([k,v]) => <option key={k} value={k}>{v}</option>)}
            </select>
          </label>
          <label className="hm-field hm-script-wide">剧情梗概
            <textarea rows={3} maxLength={240} value={data.synopsis} onChange={e => setData({ ...data, synopsis: e.target.value })} />
          </label>
          <label className="hm-field hm-script-wide">本集情绪走向
            <textarea rows={3} maxLength={240} value={data.episode_arc} onChange={e => setData({ ...data, episode_arc: e.target.value })} />
          </label>
          {cast.length > 0 && <details className="hm-script-wide hm-cast-fields">
            <summary>人物登场卡 · {cast.map(c => c.name).join("、")}</summary>
            <small>校对首次出场时的身份。留空的字段不会上屏，已添加的卡不会被覆盖。</small>
            {cast.map((role, i) => <div key={role.name + i}>
              <strong>{role.name}</strong>
              {role.clue && <small>{role.clue}</small>}
              <div className="hm-script-fields">
                {(["identity", "badge"] as const).map(key =>
                  <label key={key} className="hm-field">{key === "identity" ? "身份说明" : "徽章"}
                    <input value={role[key]} maxLength={key === "identity" ? 18 : 6}
                      aria-label={role.name + (key === "identity" ? "身份" : "徽章")}
                      placeholder={key === "identity" ? "如：外门弟子" : "可选"}
                      onChange={e => setData({ ...data, cast: cast.map((c,n) =>
                        i === n ? { ...c, [key]: e.target.value } : c) })} />
                  </label>)}
              </div>
            </div>)}
          </details>}
          {pack && <label className="hm-script-wide hm-script-pack">
            <input type="checkbox" disabled={disabled} checked={usePack} onChange={e => setUsePack(e.target.checked)} />
            同时应用推荐包装「{pack.name}」
          </label>}
        </div>
      </section>
      <section>
        <div className="hm-script-section"><h3>分场建议 · {data.scenes.length} 场</h3></div>
        <small>按已有字幕定位转场，无法对应的场次按篇幅估算。实际精剪以画面和人声保护为准。</small>
        {data.scenes.map((scene, i) => <SceneCard scene={scene} key={i} index={i} aligned={aligned(scene)}
          change={next => setData({ ...data, scenes: data.scenes.map((s, n) => i === n ? next : s) })} />)}
      </section>
    </div>}
    <footer>
      <small role="status" className={error || stale || invalid || tooLong ? "hs-warning" : ""}>
        {stale ? "工程已变化，请关闭并重新核对。" : error || (tooLong ? "请分集导入，单次最多 5 万字。" :
          invalid ? "请补全定调、梗概及场次建议。" : data ? "仅保存分析结果，不自动改动时间轴或替换配乐。" :
            pending ? "正在分析人物动机与剧情转折，请稍候。" : "选择文件不会自动提交。")}
      </small>
      {data && <button type="button" className="hm-btn" disabled={disabled} onClick={() => { setData(null); setError(""); }}>换剧本</button>}
      <button type="button" className="hm-btn" disabled={disabled} onClick={close}>取消</button>
      <button type="button" className="hm-btn hm-btn-primary" onClick={data ? apply : analyze}
        disabled={disabled || stale || (data ? !!invalid : tooLong || !raw.trim())}>
        {pending || (data ? "应用到工程" : error && raw.trim() ? (cloudLoggedIn ? "重试云端分析" : "重试 Codex 分析") : cloudLoggedIn ? "用云端导演分析" : "用本机 Codex 基础分析")}
      </button>
    </footer>
  </dialog>;
}
