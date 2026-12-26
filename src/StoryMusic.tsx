import { useEffect, useMemo, useState, type CSSProperties } from "react";
import { invoke } from "@tauri-apps/api/core";
import { formatDurationShort, publicErr } from "./editorTools";
import type { AudioMixSettings, ProjectFile } from "./LocalEditor";
import { musicDensityNames, type MusicDensity } from "./scriptProfile";
import { Icon } from "./EditorIcon";

type Span = [number, number];
interface Ducking {
  spans: Span[];
  system_spans?: Span[];
  detected: number;
  attack_ms: number;
  release_ms: number;
  gain: number;
  system_gain?: number;
  continuous_ambient_detected?: boolean;
}
type Scene = {
  start_ms: number; end_ms: number; profile: string; name: string; emotion: string; evidence: string;
  intensity: number; sound_role?: string; dramatic_function?: string; rectified_from_silence?: boolean;
  local_silence_tail_ms?: number; local_silence_head_ms?: number;
  picks: { name: string; bpm: number | null; offset_ms: number; duration_ms: number }[];
};
interface MusicAuditSummary {
  audible_bgm_coverage_ratio?: number;
  bgm_coverage_ratio?: number;
  unique_track_count?: number;
  passed?: boolean;
  anomalies?: { code: string; severity: string; message: string }[];
}
interface Plan {
  project_id: string;
  revision: number;
  tracks: number;
  music_density?: MusicDensity;
  rectified_silence_count?: number;
  ducking: Ducking;
  scenes: Scene[];
  library_coverage?: { missing_moods?: { dramatic_function: string; licensed_library_suggestion: string }[] };
  music_audit?: MusicAuditSummary;
}

function spanGainAt(spans: Span[], gain: number, attack: number, release: number, at: number) {
  if (!spans.length || gain >= 1) return 1;
  // 有序区间互不重叠；二分定位下一句，避免整集播放时逐帧遍历全部字幕。
  let lo = 0, hi = spans.length;
  while (lo < hi) {
    const mid = (lo + hi) >>> 1;
    if (spans[mid][1] + release <= at) lo = mid + 1;
    else hi = mid;
  }
  const span = spans[lo];
  if (!span || at + attack < span[0]) return 1;
  const phase = Math.max(0, (span[0] - at) / attack, (at - span[1]) / release);
  return gain + (1 - gain) * (0.5 - 0.5 * Math.cos(Math.PI * phase));
}

export function autoLevel(curve: Ducking, at: number) {
  const { attack_ms: attack, release_ms: release } = curve;
  const base = spanGainAt(curve.spans, curve.gain, attack, release, at);
  if (!curve.system_spans?.length || curve.system_gain === undefined || curve.system_gain >= base) return base;
  return Math.min(base, spanGainAt(curve.system_spans, curve.system_gain, attack, release, at));
}

export function useStoryMusic(project: ProjectFile | null, mix: AudioMixSettings) {
  const [library, setLibrary] = useState<{ id: string; paths: string[] }>();
  const [plan, setPlan] = useState<Plan | null>(null);
  const [error, setError] = useState("");
  const [scan, setScan] = useState(0);
  const [loading, setLoading] = useState(false);
  const id = project?.project_id;
  const paths = useMemo(() => library && library.id === id ? library.paths : [], [library, id]);
  const density: MusicDensity = (mix.music_density as MusicDensity | undefined) || "standard";

  useEffect(() => {
    if (!project) return;
    let current = true;
    setLoading(true);
    setError("");
    const timer = window.setTimeout(() => {
      invoke<Plan>("editor_music_plan", { paths, musicDensity: density }).then((next) => {
        if (current && next.project_id === project.project_id && next.revision === project.revision) setPlan(next);
      }).catch((err) => {
        if (current) setError(publicErr(err, "无法分析当前素材，请重新选择配乐"));
      }).finally(() => { if (current) setLoading(false); });
    }, 80);
    return () => { current = false; window.clearTimeout(timer); };
  }, [project, paths, density, scan]);

  const valid = plan && plan.project_id === id && plan.revision === project?.revision ? plan : null;
  const ducking = useMemo<Ducking>(() => {
    const attack = 160, release = mix.music_release_ms ?? 720;
    const gain = mix.music_duck === false ? 1 : 10 ** (-(mix.music_duck_db ?? 10) / 20);
    if (valid && valid.ducking.release_ms === release) return { ...valid.ducking, gain };
    // 后台检测返回前，即时使用时间轴已有的对白区间。
    const cues: Span[] = [];
    if (project && !mix.mute_original_audio && mix.original_volume > 0) {
      const track = project.tracks.find((t) => t.kind === "video");
      if (track && !track.muted && track.volume > 0) {
        const sources = new Set(project.source_media.filter((m) => m.has_audio).map((m) => m.media_id));
        for (const c of track.clips) {
          if (c.muted || c.volume <= 0 || !sources.has(c.media_id)) continue;
          for (const sub of project.subtitles) {
            const a = Math.max(c.start_ms, sub.start_ms), b = Math.min(c.start_ms + c.duration_ms, sub.end_ms);
            if (b > a) cues.push([a, b]);
          }
        }
      }
    }
    for (const c of project?.audio_clips ?? []) {
      if (c.track_id === "a2" && mix.dub_volume > 0 && !c.muted && c.volume > 0) cues.push([c.start_ms, c.start_ms + c.duration_ms]);
    }
    const spans: Span[] = [];
    for (const cue of cues.sort((a,b) => a[0] - b[0])) {
      const last = spans[spans.length - 1];
      if (last && cue[0] <= last[1] + attack + release) last[1] = Math.max(last[1], cue[1]);
      else spans.push(cue);
    }
    return { spans, gain, attack_ms: attack, release_ms: release, detected: 0 };
  }, [valid, mix, project]);

  const pick = async () => {
    if (!id) return;
    try {
      const files = await invoke<string[] | null>("editor_pick_music_pool");
      if (files?.length) {
        setPlan(null);
        setLibrary({ id, paths: files });
      }
    } catch (err) {
      setError(publicErr(err, "读取配乐失败"));
    }
  };
  return {
    ducking, plan: valid, error, loading, paths, pick, retry: () => setScan((n) => n + 1),
    reset: () => { setPlan(null); setLibrary(undefined); },
  };
}
type MusicState = ReturnType<typeof useStoryMusic>;

export function DuckControls({ curve, mix, change, time, busy }: {
  curve: Ducking; mix: AudioMixSettings; change: (patch: Partial<AudioMixSettings>) => void;
  time: number; busy: boolean;
}) {
  const on = mix.music_duck !== false;
  const db = mix.music_duck_db ?? 10;
  const release = mix.music_release_ms ?? 720;
  const level = autoLevel(curve, time);
  return <section className="hm-tool-card hm-duck-controls">
    <label className="hm-check-row">
      <input type="checkbox" checked={on} disabled={busy} onChange={(e) => change({ music_duck: e.target.checked })} />
      <strong>对白自动避让</strong>
      <span className="hm-duck-meter">{!on ? "已关闭" : level < .999 ? (20 * Math.log10(level)).toFixed(1) + " dB" : "原音量"}</span>
    </label>
    {on && <>
      <div className="hm-time-pair">
        <label className="hm-field">配乐降低
          <select value={db} disabled={busy} onChange={(e) => change({ music_duck_db: +e.target.value })}>
            {[6, 8, 10, 12, 15, 18].map((v) => <option key={v} value={v}>−{v} dB</option>)}
          </select>
        </label>
        <label className="hm-field">平滑恢复
          <select value={release} disabled={busy} onChange={(e) => change({ music_release_ms: +e.target.value })}>
            {[350, 500, 720, 1000, 1500].map((v) => <option key={v} value={v}>{v} ms</option>)}
          </select>
        </label>
      </div>
      <small>{curve.spans.length ? "已识别 " + curve.spans.length + " 段对白 · 提前 160 ms 降低配乐" :
        "将依据字幕和本机人声检测调整配乐"}{curve.detected > 0 && "（含人声检测）"}
        {(curve.system_spans?.length ?? 0) > 0 && ` · 系统播报独立保护 ${curve.system_spans!.length} 段`}
      </small>
    </>}
  </section>;
}

export function StoryPanel({ state, mix, time, change, seek, apply, busy, locked }: {
  state: MusicState; time: number; mix: AudioMixSettings; change: (patch: Partial<AudioMixSettings>) => void;
  seek: (t: number) => void; apply: () => void; busy: boolean; locked: boolean;
}) {
  const { plan, ducking, error, loading, pick } = state;
  const active = plan?.scenes.find((row) => time >= row.start_ms && time < row.end_ms) ?? plan?.scenes[0];
  const density: MusicDensity = (mix.music_density as MusicDensity | undefined) || "standard";
  const audit = plan?.music_audit;
  const missingMoods = plan?.library_coverage?.missing_moods ?? [];
  return <>
    <section className="hm-tool-card hm-story-panel">
      <div className="hm-inspector-head"><h3>剧情配乐</h3><small>{loading ? "本机分析中…" : (plan?.tracks ?? 0) + " 首候选"}</small></div>
      <label className="hm-field">配乐密度（与剪辑力度独立）
        <select aria-label="配乐密度" value={density} disabled={busy || loading}
          onChange={(e) => change({ music_density: e.target.value as MusicDensity })}>
          {(Object.entries(musicDensityNames) as [MusicDensity, string][]).map(([k, label]) => (
            <option key={k} value={k}>{label}</option>
          ))}
        </select>
      </label>
      {audit && (
        <small>
          覆盖率 {Math.round((audit.audible_bgm_coverage_ratio ?? audit.bgm_coverage_ratio ?? 0) * 100)}%
          {" · "}{audit.unique_track_count ?? 0} 首曲目
          {(plan?.rectified_silence_count ?? 0) > 0 ? ` · 已自动纠偏 ${plan!.rectified_silence_count} 处过度静音` : ""}
        </small>
      )}
      {audit?.anomalies?.filter((a) => a.severity === "error").map((a) => (
        <div key={a.code} className="hs-warning" role="alert">{a.message}</div>
      ))}
      {missingMoods.length > 0 && (
        <small>待补情绪曲目：{missingMoods.map((m) => m.dramatic_function).join("、")}</small>
      )}
      {active && <>
        <div className="hm-story-now">
          <strong>
            {active.emotion} · {active.name}
            {active.sound_role === "diegetic_music" ? "（剧情内音乐）" : active.sound_role === "dramatic_bgm" ? "（剧情 BGM）" : ""}
            {active.dramatic_function && active.dramatic_function !== "留白" ? ` · ${active.dramatic_function}` : ""}
          </strong>
          <span>
            {active.evidence}
            {(active.local_silence_tail_ms ?? 0) > 0 ? ` · 尾段留白 ${(active.local_silence_tail_ms! / 1000).toFixed(1)}s` : ""}
          </span>
        </div>
        <div className="hm-story-map" role="group" aria-label="剧情情绪分段">
          {plan?.scenes.map((row) => (
            <button type="button" key={row.start_ms} title={formatDurationShort(row.start_ms) + " · " + row.emotion + " · " + row.name + " · " + row.evidence}
              aria-label={formatDurationShort(row.start_ms) + " " + row.name} aria-pressed={row === active}
              style={{flexGrow: row.end_ms - row.start_ms, "--strength": row.intensity} as CSSProperties}
              onClick={() => seek(row.start_ms)} />
          ))}
        </div>
        <div className="hm-story-range">
          <span>{formatDurationShort(active.start_ms)} – {formatDurationShort(active.end_ms)}</span>
          <span>{plan?.scenes.length} 个情绪段</span>
        </div>
        <div className="hm-story-pick">
          {active.profile === "silence" ? <small>此段不铺背景音乐，保留原声与情绪停顿。</small> : active.picks[0] ? <>
            <span className="hm-ellipsis" title={active.picks[0].name}>{active.picks[0].name}</span>
            <small title={active.picks[0].bpm ? `${active.picks[0].bpm} BPM` : undefined}>
              从 {formatDurationShort(active.picks[0].offset_ms)} 起
            </small>
          </> : <small>选择本地曲目，按情绪、速度和强弱匹配。</small>}
        </div>
      </>}
      {error && <div className="hs-warning" role="alert">{error} <button type="button" className="hm-link-btn" onClick={state.retry}>重试</button></div>}
      <div className="hm-action-pair">
        <button type="button" className="hm-btn hm-flex-1" onClick={pick} disabled={busy || loading}><Icon name="folder" size={14} />选择曲库</button>
        <button type="button" className="hm-btn hm-btn-primary hm-flex-1" onClick={apply}
          title="按情绪重排未静音的配乐，保留原始文件，可撤销"
          disabled={!plan?.tracks || !plan.scenes.some(s => s.picks.length > 0) || busy || loading || locked || !!error}>应用匹配</button>
      </div>
      <small>{locked ? "请先解锁配乐片段" : plan?.tracks === 1 ? "按强弱选段，应用后可撤销" : "应用后会重排配乐，可撤销"}
        {state.paths.length > 0 && <button type="button" className="hm-link-btn" onClick={state.reset}>用当前轨道</button>}
      </small>
    </section>
    <details className="hm-media-fold">
      <summary>高级 · 对白避让</summary>
      <DuckControls curve={ducking} mix={mix} time={time} busy={busy} change={change} />
    </details>
  </>;
}
