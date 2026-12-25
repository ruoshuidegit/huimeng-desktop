import { lazy, Suspense, useImperativeHandle, useLayoutEffect, useRef, useState, type Ref } from "react";
import { invoke } from "@tauri-apps/api/core";
import type { ProjectFile } from "./LocalEditor";
import { Icon } from "./EditorIcon";
import { baseName, publicErr } from "./editorTools";
import {
  checkSummary, checkNotice, enqueueRender, validMovie, watchExport,
  type SyncReport,
} from "./avSyncModel";
import { listen } from "@tauri-apps/api/event";
import type { Locate } from "./ShotReport";
import "./AvSync.css";

const SyncDetails = lazy(() => import("./ShotReport"));

type Draft = NonNullable<ProjectFile["last_jianying_export"]>;
export interface AvSyncHandle {
  open: () => void;
  watch: (draft: Draft) => boolean;
  rendered: (path: string) => void;
}
interface Props {
  ref?: Ref<AvSyncHandle>;
  project?: ProjectFile;
  busy: boolean;
  pause?: () => void;
  locate?: Locate;
  isCurrent?: () => boolean;
  notify: (message: string) => void;
  notifyError: (message: string) => void;
}

function FileChoice({ label, value, disabled, choose }: {
  label: string; value: string; disabled: boolean; choose: () => void;
}) {
  return <div className="hm-av-file">
    <Icon name="media" />
    <div>
      <strong>{label}</strong>
      <small title={value || undefined}>{value ? baseName(value) : "本机 MP4 / MOV"}</small>
    </div>
    <button className={"hm-btn hm-btn-sm" + (value ? "" : " hm-btn-primary")} type="button"
      onClick={choose} disabled={disabled} aria-label={"选择" + label}>
      {value ? "更换" : "选择视频"}
    </button>
  </div>;
}

// 由工程、路径和版本共同作为组件 key。离开编辑器、换版本或换工程时旧任务不再更新界面。
export function AvSync({ ref, project, busy, pause, locate, isCurrent, notify, notifyError }: Props) {
  const dialog = useRef<HTMLDialogElement>(null);
  const live = useRef(false);
  const body = useRef<HTMLDivElement>(null);
  const activeRender = useRef("");
  const [advanced, setAdvanced] = useState(false);
  const inFlight = useRef(false);
  const lastExport = useRef("");
  const stop = useRef<(() => void) | undefined>(undefined);
  const [video, setVideo] = useState("");
  const [external, setExternal] = useState(!project);
  const [reference, setReference] = useState("");
  const [renders, setRenders] = useState<string[]>([]);
  const [watching, setWatching] = useState("");
  const [progress, setProgress] = useState("");
  const [error, setError] = useState("");
  const [report, setReport] = useState<SyncReport>();
  const [autoMatch, setAutoMatch] = useState(() => sessionStorage.getItem("hm-av-match") !== "off");
  const [checkLocal, setCheckLocal] = useState(() => sessionStorage.getItem("hm-qc-local") !== "off");
  const [autoFix, setAutoFix] = useState(() => sessionStorage.getItem("hm-av-fix") !== "off");
  const flags = useRef({ busy, autoFix });
  const disabled = !!progress || busy;
  const ready = !!video && (!external || !!reference);
  const current = () => live.current && (!isCurrent || isCurrent());
  const scope = { projectId: project?.project_id ?? null, expectedRevision: project?.revision ?? null };

  useLayoutEffect(() => {
    live.current = true;
    const unlisten = listen<string>("hm-shot-progress", e => {
      if (live.current && inFlight.current) setProgress(e.payload);
    });
    return () => {
      void unlisten.then(stopListening => stopListening());
      live.current = false;
      stop.current?.();
    };
  }, []);
  useLayoutEffect(() => {
    flags.current = { busy, autoFix };
  }, [busy, autoFix]);

  useLayoutEffect(() => {
    if (dialog.current?.open && body.current && (report || error)) body.current.scrollTop = 0;
  }, [report, error]);

  function endWatch() {
    stop.current?.();
    stop.current = undefined;
    setWatching("");
  }

  useLayoutEffect(() => {
    if (watching && project?.last_jianying_export?.draft_name !== watching) {
      endWatch();
      setError("已切换剪映草稿，旧草稿不再自动匹配。");
    }
  }, [watching, project?.last_jianying_export?.draft_name]);

  function showError(message: string) {
    if (!current()) return;
    setError(message);
    if (!dialog.current?.open) notifyError(message);
  }

  function open() {
    pause?.();
    if (!dialog.current?.open) dialog.current?.showModal();
    if (body.current) body.current.scrollTop = 0;
  }

  async function run(target: string, referencePath: string | null, calibrate: boolean,
    trigger: "normal" | "render" | "refresh" = "normal") {
    if (!current() || inFlight.current || flags.current.busy) return;
    if (trigger !== "render") endWatch();
    setError("");
    setReport(undefined);
    if (!validMovie(target) || (referencePath && !validMovie(referencePath))) {
      showError("请选择已导出完成的本地 MP4 或 MOV 文件。");
      return;
    }
    if (target === referencePath || (!project && !referencePath)) {
      showError("请另选同一剪辑版本且音画已同步的参考视频。");
      return;
    }
    inFlight.current = true;
    if (trigger === "render") activeRender.current = target;
    setProgress("正在逐镜检查");
    try {
      const next = await invoke<SyncReport>("editor_av_sync", {
        ...scope, videoPath: target, referencePath, calibrate, force: trigger === "refresh",
      });
      if (!current()) return;
      if (next.video_path !== target || next.reference_kind !== (referencePath ? "file" : "project") ||
        (next.output_path && (next.output_path === target || next.output_path === referencePath || !calibrate))) {
        showError("返回结果与所选文件不符，请重新选择视频。");
        return;
      }
      setReport(next);
      if (!dialog.current?.open) {
        const result = checkSummary(next);
        const announce = result.verified || result.passed ? notify : notifyError;
        announce(checkNotice(next));
      }
    } catch (err) {
      showError(publicErr(err, "本机检测失败，请检查视频能否完整播放，然后重新检测。"));
    } finally {
      activeRender.current = "";
      inFlight.current = false;
      if (current()) setProgress("");
    }
  }

  function watch(draft: Draft) {
    if (!project || !current() || !autoMatch || !draft.wrote_to_jianying_local || !draft.draft_name ||
      draft.draft_dir === lastExport.current) return false;
    endWatch();
    lastExport.current = draft.draft_dir;
    if (!inFlight.current) {
      setExternal(false);
      setReference("");
      setVideo("");
      setReport(undefined);
      setError("");
    }
    const draftName = draft.draft_name;
    setWatching(draftName);
    stop.current = watchExport({
      name: draftName,
      busy: () => flags.current.busy || inFlight.current || !current(),
      find: () => invoke<string | null>("editor_find_jianying_export", { ...scope, draftName }),
      found: path => {
        if (!current()) return;
        setExternal(false);
        setReference("");
        setVideo(path);
        void run(path, null, flags.current.autoFix);
      },
      failed: message => {
        if (!current()) return;
        endWatch();
        showError(message);
      },
    });
    return true;
  }

  // 本地导出完成回调处于编辑器的 busy 周期，等待工程回执合并后再启动质检。
  useImperativeHandle(ref, () => ({ watch, open, rendered(path) {
    if (!current() || !checkLocal || !project) return;
    const active = activeRender.current;
    setRenders(items => enqueueRender(items, active, path));
  } }));
  useLayoutEffect(() => {
    if (!checkLocal || !renders.length || disabled || inFlight.current || !current()) return;
    const [target, ...rest] = renders;
    setRenders(rest);
    setExternal(false);
    setReference("");
    setVideo(target);
    void run(target, null, flags.current.autoFix, "render");
  }, [renders, disabled, checkLocal]);

  async function pick(kind: "video" | "reference") {
    if (!current() || inFlight.current || disabled) return;
    inFlight.current = true;
    setProgress("选择本地文件");
    setError("");
    let picked: string | null = null;
    try {
      picked = await invoke<string | null>("editor_pick_file", { kind: "sync_video" });
    } catch (err) {
      showError(publicErr(err, "无法选择视频，请重试。"));
    } finally {
      inFlight.current = false;
      if (current()) setProgress("");
    }
    if (!current() || !picked) return;
    if (!validMovie(picked)) return showError("目前仅支持本机 MP4 / MOV 文件。");
    const source = kind === "video" ? picked : video;
    const refPath = kind === "reference" ? picked : external ? reference : null;
    if (source === refPath) return showError("待检测文件与参考成片不能相同。");
    endWatch();
    setReport(undefined);
    setVideo(source);
    setReference(refPath || "");
    if (source && (!external || refPath)) await run(source, refPath, flags.current.autoFix);
  }

  async function reveal(path: string) {
    try {
      await invoke("editor_reveal_path", { path });
    } catch (err) {
      showError(publicErr(err, "打开位置失败，请在质检详情中查看完整路径。"));
    }
  }

  function sourceMode(file: boolean) {
    if (external === file) return;
    endWatch();
    setExternal(file);
    setError("");
    setReport(undefined);
  }

  const summary = report && checkSummary(report);
  const state = progress ? "检查中" : error ? "需处理" : summary?.label || (watching ? "等待剪映导出" : "");
  const success = !!summary && (summary.passed || summary.verified);
  const locateInProject = locate && report?.reference_kind === "project" ? (at: number) => {
    dialog.current?.close();
    locate(at);
  } : undefined;
  const firstIssue = summary?.issues[0];
  const referenceChoice = <FileChoice label="已同步的参考成片" value={reference}
    disabled={disabled} choose={() => void pick("reference")} />;
  return <>
    {project ? (
      <button type="button" className="hm-btn hm-btn-sm hm-btn-jy hm-av-open" onClick={open}
        title={state || "逐镜检查成片的画面和声音"} aria-haspopup="dialog">
        <Icon name="clock" size={14} />逐镜质检
        {state && <span className={progress || (!summary && watching && !error) ? "is-running" : success && !error ? "is-ok" : "is-warning"}
          aria-label={state} />}
      </button>
    ) : (
      <button type="button" className="hm-hub-nav-btn" onClick={open} aria-haspopup="dialog">
        <span className="hm-hub-nav-left"><Icon name="clock" size={18} />逐镜质检</span>
      </button>
    )}
    <dialog ref={dialog} className="hm-av-dialog" aria-labelledby="hm-av-heading" onClose={() => setAdvanced(false)}>
      <header>
        <h2 id="hm-av-heading"><Icon name="clock" />逐镜质检</h2>
        <button className="hm-icon-btn" type="button" aria-label="关闭逐镜质检" onClick={() => dialog.current?.close()}>
          <Icon name="close" />
        </button>
      </header>
      <div ref={body} className="hm-av-body">
        <div aria-live="polite">
          {progress ? <p className="hm-av-progress">{progress}…</p>
            : report && summary && <section className={"hm-av-report " + (success ? "is-ok" : "is-warning")}>
              <div className="hm-av-line">
                <div className="hm-av-verdict">
                  <Icon name={success ? "check" : "info"} />
                  <strong>{summary.label}</strong><span>{summary.detail}</span>
                </div>
                {summary.verified && report.output_path
                  ? <button type="button" className="hm-btn hm-btn-sm" title={report.output_path}
                      onClick={() => void reveal(report.output_path!)}><Icon name="folder" size={14} />打开副本位置</button>
                  : !success && firstIssue && locateInProject && <button type="button" className="hm-btn hm-btn-sm"
                      onClick={() => locateInProject(firstIssue.start_ms)}>定位问题</button>}
              </div>
            </section>}
          {error && <p role="alert" className="hm-av-error">{error}</p>}
        </div>
        {watching && <div className="hm-av-line hm-av-wait" role="status">
          <span title={watching}>正在等待剪映导出同名成片</span>
          <button type="button" className="hm-btn hm-btn-sm" onClick={endWatch}>停止匹配</button>
        </div>}
        <section className="hm-av-files">
          <FileChoice label="待检成片" value={video} disabled={disabled} choose={() => void pick("video")} />
          {!project && referenceChoice}
          {!report && !progress && <p>{!project ? "选择剪辑一致、音画同步的参考片，选齐后自动检查。" :
            external ? (reference ? "使用已选参考片进行检查。" : "请在高级设置中选择参考片。") :
            "选择成片后自动对照当前工程检查。"}</p>}
        </section>
        <div className="hm-av-advanced">
          <button type="button" className="hm-av-expand" aria-expanded={advanced} onClick={() => setAdvanced(!advanced)}>
            <Icon name="down" size={14} />{report ? "高级设置与质检详情" : "高级设置"}
          </button>
          {advanced && <>
            {report && <Suspense fallback={<p>正在载入质检详情…</p>}>
              <SyncDetails report={report} locate={locateInProject} />
            </Suspense>}
            {project && <section>
              <div className="hm-av-line">
                <strong>质检参考</strong>
                <div className="hm-av-tabs">
                  <button type="button" disabled={disabled} aria-pressed={!external} onClick={() => sourceMode(false)}>当前工程</button>
                  <button type="button" disabled={disabled} aria-pressed={external} onClick={() => sourceMode(true)}>参考成片</button>
                </div>
              </div>
              {external ? referenceChoice : <p>{project.name} · 版本 {project.revision}</p>}
              <p>参考和待检成片应使用相同的剪辑顺序、变速和音轨。</p>
            </section>}
            <section className="hm-av-auto">
              {project && <label><input type="checkbox" checked={checkLocal} disabled={!!progress}
                onChange={e => {
                  const enabled = e.target.checked;
                  sessionStorage.setItem("hm-qc-local", enabled ? "on" : "off");
                  setCheckLocal(enabled);
                  if (!enabled) setRenders([]);
                }} />慧梦导出后自动检查</label>}
              {project && <label><input type="checkbox" checked={autoMatch} disabled={!!progress}
                onChange={e => {
                  const enabled = e.target.checked;
                  sessionStorage.setItem("hm-av-match", enabled ? "on" : "off");
                  setAutoMatch(enabled);
                  if (!enabled) endWatch();
                }} />自动匹配剪映同名成片</label>}
              {project && autoMatch && <p>导出草稿后，在影片、桌面、下载和工程目录查找同名成片，最多等待 30 分钟。</p>}
              <label><input type="checkbox" checked={autoFix} disabled={!!progress}
                onChange={e => {
                  const enabled = e.target.checked;
                  sessionStorage.setItem("hm-av-fix", enabled ? "on" : "off");
                  setAutoFix(enabled);
                }} />自动修复并复检</label>
              <p>固定偏移可无损校准。局部损伤用同版参考片补回，受损轨道会重新编码。</p>
            </section>
          </>}
        </div>
      </div>
      <footer>
        <span>{progress ? "关闭后继续检查" : autoFix ? "自动修复后另存副本，保留原片" : "仅检测，保留原片"}</span>
        {ready && !progress && <button type="button" className="hm-btn" disabled={disabled}
          onClick={() => void run(video, external ? reference : null, false, report ? "refresh" : "normal")}>
          {report ? "重新检测" : "仅检测"}
        </button>}
        {summary?.fixable && <button type="button" className="hm-btn hm-btn-primary" disabled={disabled}
          onClick={() => void run(video, external ? reference : null, true)}>修复并复检</button>}
      </footer>
    </dialog>
  </>;
}
