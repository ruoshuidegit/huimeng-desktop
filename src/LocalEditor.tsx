import {
  lazy, Suspense,
  useCallback,
  useEffect,
  useMemo,
  useLayoutEffect,
  useRef,
  useState,
  type CSSProperties,
  type PointerEvent as ReactPointerEvent,
} from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import type { DesktopLocale } from "./i18n";
import { ScriptPanel } from "./ScriptPanel";
import {
  PostFinishExportCard,
  StructureAndCastPanel,
  type PostFinishConfigInput,
  type VerifiedPostFinishReport,
} from "./PostFinishAndStructurePanel";
import type { ScriptContext } from "./scriptProfile";
import { Icon } from "./EditorIcon";
import { AvSync, type AvSyncHandle } from "./AvSync";
import { autoLevel, DuckControls, StoryPanel, useStoryMusic } from "./StoryMusic";
import { EdgePreview, TrimHandles, TrimInspector, useTrimGesture, videoGaps, videoPosition, type Trim, type TrimTarget } from "./TimelineTrim";
import { usePreviewAudio } from "./usePreviewAudio";
import { playbackError, playbackRuns, positionVideo, primeDeferredVideo } from "./timelinePlayback";
import { MAX_ZOOM, MIN_ZOOM } from "./timelineViewport";
import { AudioLaneHeader, ClipBin, LaneTitle, PlayerControls, ProjectOverview, clipTitle, useTimelineFollow } from "./StudioPanels";
import { ScoreRail } from "./ScoreRail";
import { ProjectScoreCard, ScoreInspector } from "./ScoreInspector";
import { SoundLibraryDrawer } from "./SoundLibraryDrawer";
import { AiCopilotPanel } from "./AiCopilotPanel";
import CloudPullModal from "./CloudPullModal";
import ContextMenu, { type ContextMenuEntry } from "./ContextMenu";
import { hasSelectionContainingTarget, shouldAllowNativeContextMenu } from "./contextMenuModel";
import type { CloudAuthStatus } from "./cloudPullModel";
import { LiveProgressBar, type LivePointer, type LiveVersionEntry } from "./LiveProgressBar";
import { ReviewNotesPanel, type ReviewNote } from "./ReviewNotesPanel";
import {
  computeKeyboardStepMs,
  resolveEffectiveAudioMuted,
  type AudioTrackMeta,
  type ProjectScore,
  type ScoreCue,
  type ScorePlan,
} from "./scorePlanModel";
import {
  baseName,
  buildMediaUrl,
  clearLegacyThemeAttribute,
  formatBytes,
  formatClock,
  publicErr,
  registerMediaHandle,
  registerMediaHandles,
  type ProjectSummary,
  type RecentFileItem,
} from "./editorTools";
import "./designTokens.css";
import { EditorLayout } from "./EditorLayout";
import {
  ASPECT_RATIOS,
  buildClipTransformCss,
  buildSmartSplitCandidates,
  computeReorderIndex,
  estimateVuLevel,
} from "./clipEditModel";
import logo from "./assets/huimeng.png";
import "./LocalEditor.css";
import {
  SmartDraftDetail, SmartDraftRanges, SpeedSettings, initialSpeed, polishNoticeFor, smartPlan, speedTitle,
  type PolishResult, type SpeedStrategy,
} from "./SmartPolish";
import { resolvePolishReceipt } from "./polishReceipt";

import {
  ANCHOR_GRID, Artwork, Options, OverlayForm, ThemeSettings, roles,
  type OverlayItem, type Packaging, type StyleChoice, type SubtitleCue,
} from "./TimelineStyle";
import catalog from "./timelineStyles.json";
import { formatPullSuccessToast, formatSecurityErrorHint, type CloudPullResult } from "./cloudPullModel";

const DEFAULT_POST_FINISH_CONFIG: PostFinishConfigInput = {
  targetFps: 30,
  interpolateMode: "mci",
  denoiseStrength: 1.2,
  sharpenAmount: 0.35,
  writeVerifiedJson: true,
};

function AudioFinishControls({
  idPrefix,
  effectiveMix,
  onChange,
}: {
  idPrefix?: string;
  effectiveMix: AudioMixSettings;
  onChange: (patch: Partial<AudioMixSettings>) => void;
}) {
  const presetId = idPrefix ? `${idPrefix}-preset` : undefined;
  const spaceId = idPrefix ? `${idPrefix}-space` : undefined;
  const lpfId = idPrefix ? `${idPrefix}-lpf` : undefined;
  return (
    <>
      <label className="hm-check-row">
        <input
          type="checkbox"
          checked={effectiveMix.mute_original_audio}
          onChange={(e) => onChange({ mute_original_audio: e.target.checked })}
        />
        <span>静音视频原声</span>
      </label>
      <label className="hm-check-row">
        <input
          type="checkbox"
          checked={Boolean(effectiveMix.bgm_seamless_non_overlap)}
          onChange={(e) => onChange({ bgm_seamless_non_overlap: e.target.checked })}
        />
        <span>BGM 零重叠满铺（500–800 ms 淡化 + 下限保护）</span>
      </label>
      <label className="hm-field" htmlFor={presetId}>
        <span>AI 音质精修</span>
        <select
          id={presetId}
          aria-label="AI 音质精修"
          value={effectiveMix.audio_finish_preset ?? "off"}
          onChange={(e) =>
            onChange(
              e.target.value === "off"
                ? { audio_finish_preset: null, ambient_bed_lpf_hz: null }
                : {
                    audio_finish_preset: e.target.value as
                      | "gentle_denoise"
                      | "cinema_vocal",
                  },
            )
          }
        >
          <option value="off">关闭（默认）</option>
          <option value="gentle_denoise">柔和去噪</option>
          <option value="cinema_vocal">影院人声（DSP 母带）</option>
        </select>
      </label>
      <label className="hm-field" htmlFor={spaceId}>
        <span>对白空间</span>
        <select
          id={spaceId}
          aria-label="对白空间"
          value={effectiveMix.dialogue_space_filter ?? "off"}
          onChange={(e) =>
            onChange({
              dialogue_space_filter:
                e.target.value === "off"
                  ? null
                  : (e.target.value as "flashback" | "phone"),
            })
          }
        >
          <option value="off">默认原声</option>
          <option value="flashback">回忆滤镜</option>
          <option value="phone">电话滤镜</option>
        </select>
      </label>
      {effectiveMix.audio_finish_preset && effectiveMix.audio_finish_preset !== "off" && (
        <label className="hm-field" htmlFor={lpfId}>
          <span>环境床低通</span>
          <select
            id={lpfId}
            aria-label="环境床低通"
            value={String(effectiveMix.ambient_bed_lpf_hz ?? 1000)}
            onChange={(e) => onChange({ ambient_bed_lpf_hz: Number(e.target.value) })}
          >
            <option value="1000">标准 &lt;1000Hz</option>
            <option value="480">静室 &lt;480Hz</option>
          </select>
        </label>
      )}
    </>
  );
}

const ProjectHub = lazy(() => import("./ProjectHub"));

export type LeftTab = "media" | "audio" | "overlay" | "subtitle" | "tools";
type RightTab = "ai" | "inspector";

type TimelineSelection =
  | { kind: "clip"; id: string }
  | { kind: "overlay"; id: string }
  | { kind: "subtitle"; id: string }
  | { kind: "audio"; id: string }
  | { kind: "marker"; id: string }
  | { kind: "score_cue"; index: number }
  | null;

interface DoctorReport {
  ready: boolean;
  ffmpeg_found: boolean;
  ffprobe_found: boolean;
  ffmpeg_path?: string | null;
  ffprobe_path?: string | null;
  encoder?: string | null;
  jianying_draft_root?: string | null;
  jianying_root_exists: boolean;
  archive_dir?: string | null;
  gui_session_alive: boolean;
  gui_port?: number | null;
  message: string;
}

interface AgentTargetPlan {
  target: string;
  skill_path: string;
  mcp_config_path: string;
  skill_written: boolean;
  mcp_config_updated: boolean;
  snippet: string;
}

interface AgentSetupResult {
  dry_run: boolean;
  binary_path: string;
  skill_markdown: string;
  targets: AgentTargetPlan[];
}

interface PreviewAssets {
  poster_path?: string | null;
  filmstrip_path?: string | null;
  filmstrip_frames: number;
  waveform_peaks: number[];
}

interface MediaAsset {
  media_id: string;
  path: string;
  duration_ms: number;
  width: number;
  height: number;
  fps: number;
  has_audio: boolean;
  size_bytes: number;
  preview?: PreviewAssets | null;
}

export interface TrackClip {
  clip_id: string;
  media_id: string;
  label: string;
  start_ms: number;
  duration_ms: number;
  source_in_ms: number;
  speed: number;
  volume: number;
  muted: boolean;
  locked: boolean;
  flip_horizontal?: boolean;
  rotation?: number;
}

interface Track {
  track_id: string;
  kind: string;
  name: string;
  locked: boolean;
  muted: boolean;
  volume: number;
  clips: TrackClip[];
}

interface AuditFinding {
  finding_id: string;
  kind: string;
  start_ms: number;
  end_ms: number;
  in_speech: boolean;
  safe_to_trim: boolean;
  confidence: number;
  message: string;
  suggested_action: string;
}

interface TempoCandidate {
  bpm: number;
  t0_s: number;
  mean_error_ms: number;
  confidence: number;
}

interface TempoSummary {
  analyzed_at: string;
  source_used: string;
  bpm?: number | null;
  t0_s: number;
  mean_error_ms?: number | null;
  onset_count: number;
  candidates: TempoCandidate[];
  beats_ms: number[];
  downbeats_ms: number[];
}

interface ShotSegment {
  shot_index: number;
  start_ms: number;
  end_ms: number;
  duration_ms: number;
  mid_ms: number;
}

interface ContactSheetInfo {
  sheet_path: string;
  index_json_path: string;
  shot_count: number;
  columns: number;
  tile_width: number;
  tile_height: number;
}

interface EditDraft {
  draft_id: string;
  base_revision: number;
  source: string;
  author: string;
  summary: string;
  status: "pending" | "applied" | "discarded";
  ops: Array<{ op: string; [key: string]: unknown }>;
  warnings: string[];
  created_at: string;
}

interface RenderReport {
  output_path: string;
  decoded_duration_ms: number;
  width: number;
  height: number;
  integrated_lufs?: number | null;
  true_peak_dbtp?: number | null;
  encoder_used: string;
  audit_passed: boolean;
  mono_phase_warnings?: string[];
  quiet_hf_hiss_p10_dbfs?: number | null;
  hf_hiss_warning?: string | null;
}

interface JianyingExportReport {
  draft_dir: string;
  draft_name: string;
  wrote_to_jianying_local: boolean;
  clip_count: number;
  subtitle_count: number;
  overlay_count: number;
  audio_clip_count?: number;
}

interface StemFileEntry {
  filename: string;
  kind: string;
  size_bytes: number;
  sha256: string;
}

interface StemsExportReport {
  zip_path: string;
  format: string;
  total_size_bytes: number;
  stem_count: number;
  stems: StemFileEntry[];
}

interface HuimengCloudScoreStatus {
  available: boolean;
  base_url: string;
  has_api_key: boolean;
  auth_source?: "account" | "cli" | "none" | string;
  account_username?: string | null;
  mode_name?: string | null;
  min_seconds: number;
  max_seconds: number;
  credits_per_second?: number | null;
  max_prompt_chars: number;
  message: string;
}

interface ScoringStatusReport {
  configured: boolean;
  active_provider: "huimeng_cloud" | "volc_ark" | "none" | string;
  has_api_key: boolean;
  has_ark_key: boolean;
  ark_base_url: string;
  ark_model: string;
  huimeng_cloud: HuimengCloudScoreStatus;
  recent_jobs_count: number;
  separation_configured: boolean;
  message: string;
}

interface ScoringJobReceipt {
  job_id: string;
  provider: string;
  model: string;
  status: string;
  prompt_preview: string;
  start_ms: number;
  duration_s: number;
  upstream_id?: string | null;
  log_id?: string | null;
  output_wav_path?: string | null;
  imported_clip_id?: string | null;
  message?: string | null;
  created_at: string;
  updated_at: string;
}

interface ScoringProfileSpec {
  id: string;
  name: string;
  tempo: string;
  default_tension: string;
  texture: string;
  players: string;
  colour: string;
}

interface ClipZipEntry {
  filename: string;
  clip_id: string;
  label: string;
  start_ms: number;
  duration_ms: number;
  size_bytes: number;
  sha256: string;
}

interface ClipsZipExportReport {
  zip_path: string;
  encoder_used: string;
  clip_count: number;
  total_size_bytes: number;
  clips: ClipZipEntry[];
}

interface GainPoint {
  time_ms: number;
  level: number;
}

interface TimelineMarker {
  marker_id: string;
  at_ms: number;
  label: string;
  color: string;
}

interface AudioClip {
  clip_id: string;
  track_id: string;
  label: string;
  path: string;
  start_ms: number;
  duration_ms: number;
  source_in_ms: number;
  source_duration_ms: number;
  speed: number;
  volume: number;
  muted: boolean;
  locked: boolean;
  fade_in_ms?: number;
  fade_out_ms?: number;
  gain_points?: GainPoint[];
  subtitle_cue_id?: string | null;
  voice_name?: string | null;
  provider?: string | null;
  stem_origin?: "native" | "separated" | "foley" | "library" | null;
  waveform_peaks: number[];
}

export interface TimeJumpInsert {
  insert_id: string;
  after_clip_id: string;
  mode: "short_black_card" | "cinematic_title_card";
  black_duration_ms: number;
  card_duration_ms: number;
  time_text: string;
  location_text: string;
  dedupe_scene_card: boolean;
}

export interface EpisodeEndingPreset {
  enabled: boolean;
  flash_duration_ms: number;
  flash_color: string;
  flash_peak_opacity: number;
  freeze_duration_ms: number;
  ending_sfx_path?: string | null;
  ending_sfx_offset_ms: number;
  ending_sfx_fade_out_ms: number;
  ending_sfx_gain_db: number;
}

export interface AudioMixSettings {
  music_duck: boolean;
  music_duck_db: number;
  music_release_ms: number;
  original_volume: number;
  dub_volume: number;
  bgm_volume: number;
  duck_original_on_dub: boolean;
  duck_gain: number;
  mute_original_audio: boolean;
  bgm_seamless_non_overlap?: boolean | null;
  bgm_fade_in_ms?: number | null;
  bgm_fade_out_ms?: number | null;
  bgm_floor_db?: number | null;
  audio_finish_preset?: "off" | "gentle_denoise" | "cinema_vocal" | null;
  dialogue_space_filter?: "off" | "flashback" | "phone" | null;
  ambient_bed_lpf_hz?: number | null;
  music_density?: "diegetic_only" | "restrained" | "standard" | "dense" | "adaptive" | null;
}

export interface ProjectFile {
  script_context?: ScriptContext | null;
  schema_version: string;
  project_id: string;
  name: string;
  revision: number;
  fps: number;
  width: number;
  height: number;
  aspect_ratio: string;
  platform_safe_zone: string;
  packaging: Packaging;
  target_lufs: number;
  source_media: MediaAsset[];
  tracks: Track[];
  audio_clips?: AudioClip[];
  audio_mix?: AudioMixSettings;
  audio_tracks?: AudioTrackMeta[];
  score_plan?: ScorePlan | null;
  project_score?: ProjectScore | null;
  time_jumps?: TimeJumpInsert[];
  ending_preset?: EpisodeEndingPreset | null;
  introduced_characters?: string[];
  cloud_binding?: {
    base_url: string;
    project_id: number;
    project_title: string;
    episode_ids: number[];
    episode_numbers: number[];
    clip_scope: string;
    pulled_at: string;
    delivery_fingerprint?: string | null;
  } | null;
  review_notes?: ReviewNote[];
  markers?: TimelineMarker[];
  subtitles: SubtitleCue[];
  overlays: OverlayItem[];
  findings: AuditFinding[];
  pending_drafts: EditDraft[];
  last_analysis?: {
    analyzed_at: string;
    shots: ShotSegment[];
    measured_lufs?: number | null;
    measured_true_peak_dbtp?: number | null;
    protected_ranges_count: number;
    safe_waste_count: number;
  } | null;
  last_rhythm?: TempoSummary | null;
  last_contact_sheets: ContactSheetInfo[];
  undo_stack: Array<{ revision: number; label: string }>;
  redo_stack?: Array<{ revision: number; label: string }>;
  last_render?: RenderReport | null;
  last_jianying_export?: JianyingExportReport | null;
  last_stems_export?: StemsExportReport | null;
  last_clips_zip_export?: ClipsZipExportReport | null;
  updated_at: string;
}

export interface EditorBootstrap {
  locale: DesktopLocale;
  media_base_url: string;
  media_token: string;
  ipc_port: number;
  agent_bridge_enabled?: boolean;
  live_pointer?: LivePointer | null;
  media_handles?: Record<string, string>;
  doctor: DoctorReport;
  project_path: string | null;
  project: ProjectFile | null;
  recent_videos: RecentFileItem[];
  recent_projects: RecentFileItem[];
  projects?: ProjectSummary[];
  agent_setup: AgentSetupResult;
}

export interface EditorActionResult {
  project_path: string;
  project: ProjectFile;
  data: Record<string, unknown>;
  media_handles?: Record<string, string>;
}

const MARKER_COLORS = ["#f59e0b", "#22c55e", "#38bdf8", "#f43f5e", "#a78bfa"];

type DragOp =
  | {
      kind: "fade_audio";
      clipId: string;
      side: "in" | "out";
      clipLeftPx: number;
      clipWidthPx: number;
      durationMs: number;
      otherFadeMs: number;
      currentMs: number;
    }
  | {
      kind: "gain_point";
      clipId: string;
      pointIndex: number;
      clipLeftPx: number;
      clipWidthPx: number;
      clipTopPx: number;
      clipHeightPx: number;
      durationMs: number;
      points: GainPoint[];
    };

function evalGainEnvelope(clip: AudioClip, relMs: number): number {
  const dur = Math.max(1, clip.duration_ms);
  const clampedRel = Math.max(0, Math.min(dur, relMs));
  let factor = 1.0;
  const rawPts = (clip.gain_points || [])
    .filter((p) => Number.isFinite(p.level))
    .slice()
    .sort((a, b) => a.time_ms - b.time_ms);
  if (rawPts.length === 1) {
    factor = Math.max(0, Math.min(2, rawPts[0].level));
  } else if (rawPts.length >= 2) {
    if (clampedRel <= rawPts[0].time_ms) {
      factor = Math.max(0, Math.min(2, rawPts[0].level));
    } else if (clampedRel >= rawPts[rawPts.length - 1].time_ms) {
      factor = Math.max(0, Math.min(2, rawPts[rawPts.length - 1].level));
    } else {
      for (let i = 0; i < rawPts.length - 1; i += 1) {
        const a = rawPts[i];
        const b = rawPts[i + 1];
        if (clampedRel >= a.time_ms && clampedRel <= b.time_ms) {
          const span = Math.max(1, b.time_ms - a.time_ms);
          const t = (clampedRel - a.time_ms) / span;
          factor = Math.max(0, Math.min(2, a.level + (b.level - a.level) * t));
          break;
        }
      }
    }
  }
  const fadeIn = Math.min(dur, Math.max(0, clip.fade_in_ms || 0));
  const fadeOut = Math.min(Math.max(0, dur - fadeIn), Math.max(0, clip.fade_out_ms || 0));
  if (fadeIn > 5 && clampedRel < fadeIn) {
    factor *= clampedRel / fadeIn;
  }
  if (fadeOut > 5 && clampedRel > dur - fadeOut) {
    factor *= Math.max(0, (dur - clampedRel) / fadeOut);
  }
  return Math.max(0, Math.min(2, factor));
}

function evalSmoothDuckFactor(dubClips: AudioClip[], atMs: number, duckGain: number): number {
  const ATTACK_MS = 160;
  const RELEASE_MS = 280;
  const spans = dubClips
    .filter((c) => !c.muted && c.duration_ms > 0)
    .map((c): [number, number] => [c.start_ms, c.start_ms + c.duration_ms])
    .sort((a, b) => a[0] - b[0]);
  if (spans.length === 0) return 1.0;

  const coalesced: Array<[number, number]> = [spans[0]];
  for (let i = 1; i < spans.length; i += 1) {
    const prev = coalesced[coalesced.length - 1];
    const [s, e] = spans[i];
    if (s <= prev[1] + ATTACK_MS + RELEASE_MS) {
      prev[1] = Math.max(prev[1], e);
    } else {
      coalesced.push([s, e]);
    }
  }

  let mask = 0;
  for (const [s, e] of coalesced) {
    const t0 = Math.max(0, s - ATTACK_MS);
    const t3 = e + RELEASE_MS;
    if (atMs < t0 || atMs > t3) continue;
    const rampIn = s > t0 ? Math.min(1, Math.max(0, (atMs - t0) / (s - t0))) : 1;
    const rampOut = Math.min(1, Math.max(0, (t3 - atMs) / RELEASE_MS));
    mask = Math.min(1, mask + Math.min(rampIn, rampOut));
  }
  const safeDuck = Math.max(0, Math.min(1, duckGain));
  return 1.0 + (safeDuck - 1.0) * mask;
}

function buildAudioEnvelopePolyline(
  volume: number,
  fadeInMs: number,
  fadeOutMs: number,
  durationMs: number,
  points: GainPoint[],
  offset: number,
  curve?: ReturnType<typeof useStoryMusic>["ducking"],
): string {
  const dur = Math.max(1, durationMs);
  const sampleSet = new Set<number>([0, dur]);
  if (fadeInMs > 10 && fadeInMs < dur) sampleSet.add(fadeInMs);
  if (fadeOutMs > 10 && fadeOutMs < dur) sampleSet.add(dur - fadeOutMs);
  for (const pt of points) {
    if (pt.time_ms >= 0 && pt.time_ms <= dur) {
      sampleSet.add(pt.time_ms);
    }
  }
  if (curve && curve.gain < 1) {
    for (const [a, b] of curve.spans) {
      if (a > offset + dur + curve.attack_ms || b + curve.release_ms < offset) continue;
      for (let i = 0; i <= 8; i++) {
        for (const t of [a - i * curve.attack_ms / 8, b + i * curve.release_ms / 8]) {
          if (t >= offset && t <= offset + dur) sampleSet.add(t - offset);
        }
      }
    }
  }
  const times = Array.from(sampleSet).sort((a, b) => a - b);
  const fakeClip: AudioClip = {
    clip_id: "",
    track_id: "a3",
    label: "",
    path: "",
    start_ms: 0,
    duration_ms: dur,
    source_in_ms: 0,
    source_duration_ms: dur,
    speed: 1,
    volume,
    muted: false,
    locked: false,
    fade_in_ms: fadeInMs,
    fade_out_ms: fadeOutMs,
    gain_points: points,
    waveform_peaks: [],
  };
  return times
    .map((t) => {
      const env = evalGainEnvelope(fakeClip, t);
      const eff = Math.max(0, Math.min(2, env * volume * (curve ? autoLevel(curve, offset + t) : 1)));
      const x = (t / dur) * 100;
      const y = (1 - eff / 2) * 100;
      return `${x.toFixed(2)},${y.toFixed(2)}`;
    })
    .join(" ");
}

const RULER_STEPS_MS = [200, 500, 1000, 2000, 5000, 10000, 15000, 30000, 60000];

function formatRulerClock(ms: number, stepMs: number): string {
  const safe = Math.max(0, Math.round(ms));
  const totalSec = Math.floor(safe / 1000);
  const mins = Math.floor(totalSec / 60);
  const secs = totalSec % 60;
  if (stepMs < 1000) {
    const tenths = Math.floor((safe % 1000) / 100);
    return `${String(mins).padStart(2, "0")}:${String(secs).padStart(2, "0")}.${tenths}`;
  }
  return `${String(mins).padStart(2, "0")}:${String(secs).padStart(2, "0")}`;
}

function TimeRulerCanvas({
  durationMs,
  widthPx,
}: {
  durationMs: number;
  widthPx: number;
}) {
  const canvasRef = useRef<HTMLCanvasElement | null>(null);

  useEffect(() => {
    const canvas = canvasRef.current;
    if (!canvas) return;
    const heightPx = 26;
    const dpr = Math.min(window.devicePixelRatio || 1, 16384 / Math.max(1, widthPx));
    canvas.width = Math.max(1, Math.floor(widthPx * dpr));
    canvas.height = Math.floor(heightPx * dpr);
    const ctx = canvas.getContext("2d");
    if (!ctx) return;

    ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
    ctx.clearRect(0, 0, widthPx, heightPx);

    if (durationMs <= 0 || widthPx <= 0) return;

    const pxPerMs = widthPx / durationMs;
    const stepMs =
      RULER_STEPS_MS.find((step) => step * pxPerMs >= 64) ??
      RULER_STEPS_MS[RULER_STEPS_MS.length - 1];
    const minorStepMs = stepMs / 5;

    ctx.font = '500 10px ui-monospace, SFMono-Regular, Menlo, monospace';
    ctx.textBaseline = "top";

    if (minorStepMs * pxPerMs >= 6) {
      ctx.strokeStyle = "rgba(255, 255, 255, 0.14)";
      ctx.lineWidth = 1;
      ctx.beginPath();
      for (let t = 0; t <= durationMs + 1; t += minorStepMs) {
        const x = Math.round(t * pxPerMs) + 0.5;
        ctx.moveTo(x, heightPx - 5);
        ctx.lineTo(x, heightPx);
      }
      ctx.stroke();
    }

    ctx.strokeStyle = "rgba(255, 255, 255, 0.34)";
    ctx.fillStyle = "#9ca6c2";
    ctx.beginPath();
    for (let t = 0; t <= durationMs + 1; t += stepMs) {
      const x = Math.round(t * pxPerMs) + 0.5;
      ctx.moveTo(x, heightPx - 11);
      ctx.lineTo(x, heightPx);
      const label = formatRulerClock(t, stepMs);
      const textX = Math.min(widthPx - ctx.measureText(label).width - 4, Math.round(t * pxPerMs) + 5);
      ctx.fillText(label, textX, 3);
    }
    ctx.stroke();
  }, [durationMs, widthPx]);

  return (
    <canvas
      ref={canvasRef}
      className="hm-tl-ruler-canvas"
      style={{ width: `${widthPx}px`, height: "26px" }}
    />
  );
}

function ClipFilmstripCanvas({
  spriteUrl,
  frameCount,
  assetDurationMs,
  sourceInMs,
  sourceSpanMs,
  clipWidthPx,
}: {
  spriteUrl: string;
  frameCount: number;
  assetDurationMs: number;
  sourceInMs: number;
  sourceSpanMs: number;
  clipWidthPx: number;
}) {
  const canvasRef = useRef<HTMLCanvasElement | null>(null);
  const [loadedImg, setLoadedImg] = useState<HTMLImageElement | null>(null);

  useEffect(() => {
    if (!spriteUrl) {
      setLoadedImg(null);
      return;
    }
    let cancelled = false;
    const img = new Image();
    img.onload = () => {
      if (!cancelled) setLoadedImg(img);
    };
    img.onerror = () => {
      if (!cancelled) setLoadedImg(null);
    };
    img.src = spriteUrl;
    return () => {
      cancelled = true;
    };
  }, [spriteUrl]);

  useEffect(() => {
    const canvas = canvasRef.current;
    if (!canvas || !loadedImg || frameCount <= 0 || assetDurationMs <= 0) return;
    const heightPx = 56;
    const dpr = Math.min(window.devicePixelRatio || 1, 2);
    const safeW = Math.max(18, Math.floor(clipWidthPx));
    canvas.width = Math.floor(safeW * dpr);
    canvas.height = Math.floor(heightPx * dpr);
    const ctx = canvas.getContext("2d");
    if (!ctx) return;

    ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
    ctx.clearRect(0, 0, safeW, heightPx);

    const tileW = loadedImg.naturalWidth / frameCount;
    const tileH = loadedImg.naturalHeight || 1;
    const thumbW = Math.max(24, Math.round(heightPx * (tileW / tileH)));
    const span = Math.max(100, sourceSpanMs);

    for (let x = 0; x < safeW; x += thumbW) {
      const frac = Math.min(1, (x + thumbW * 0.5) / safeW);
      const srcMs = sourceInMs + frac * span;
      const idx = Math.max(
        0,
        Math.min(frameCount - 1, Math.floor((srcMs / assetDurationMs) * frameCount)),
      );
      const drawW = Math.min(thumbW + 0.8, safeW - x + 0.5);
      ctx.drawImage(
        loadedImg,
        idx * tileW,
        0,
        Math.min(tileW, tileW * drawW / thumbW),
        tileH,
        x,
        0,
        drawW,
        heightPx,
      );
    }
  }, [loadedImg, frameCount, assetDurationMs, sourceInMs, sourceSpanMs, clipWidthPx]);

  if (!spriteUrl || !loadedImg) return null;
  return <canvas ref={canvasRef} className="hm-clip-filmstrip" aria-hidden="true" />;
}

function ClipWaveformCanvas({
  peaks,
  assetDurationMs,
  sourceInMs,
  sourceSpanMs,
  clipWidthPx,
  muted,
}: {
  peaks: number[];
  assetDurationMs: number;
  sourceInMs: number;
  sourceSpanMs: number;
  clipWidthPx: number;
  muted: boolean;
}) {
  const canvasRef = useRef<HTMLCanvasElement | null>(null);

  useEffect(() => {
    const canvas = canvasRef.current;
    if (!canvas || peaks.length === 0 || assetDurationMs <= 0) return;
    const heightPx = 38;
    const dpr = Math.min(window.devicePixelRatio || 1, 2);
    const safeW = Math.max(18, Math.floor(clipWidthPx));
    canvas.width = Math.floor(safeW * dpr);
    canvas.height = Math.floor(heightPx * dpr);
    const ctx = canvas.getContext("2d");
    if (!ctx) return;

    ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
    ctx.clearRect(0, 0, safeW, heightPx);

    const grad = ctx.createLinearGradient(0, 2, 0, heightPx - 2);
    if (muted) {
      grad.addColorStop(0, "rgba(148, 163, 184, 0.35)");
      grad.addColorStop(1, "rgba(100, 116, 139, 0.35)");
    } else {
      grad.addColorStop(0, "rgba(56, 189, 248, 0.92)");
      grad.addColorStop(0.5, "rgba(129, 140, 248, 0.85)");
      grad.addColorStop(1, "rgba(56, 189, 248, 0.92)");
    }
    ctx.fillStyle = grad;

    const midY = heightPx / 2;
    const maxAmpH = heightPx - 6;
    const step = 3;
    const span = Math.max(100, sourceSpanMs);

    for (let x = 2; x < safeW - 2; x += step) {
      const frac = x / safeW;
      const srcFrac = Math.max(0, Math.min(1, (sourceInMs + frac * span) / assetDurationMs));
      const idx = Math.max(0, Math.min(peaks.length - 1, Math.floor(srcFrac * peaks.length)));
      const amp = Math.max(0.05, Math.min(1, peaks[idx] ?? 0.08));
      const barH = Math.max(2, amp * maxAmpH);
      ctx.fillRect(x, midY - barH / 2, 2, barH);
    }
  }, [peaks, assetDurationMs, sourceInMs, sourceSpanMs, clipWidthPx, muted]);

  return <canvas ref={canvasRef} className="hm-clip-waveform" aria-hidden="true" />;
}

export default function LocalEditor() {
  const [bootstrap, setBootstrap] = useState<EditorBootstrap | null>(null);
  const [project, setProject] = useState<ProjectFile | null>(null);
  const [projectPath, setProjectPath] = useState<string | null>(null);
  const [busyTask, setBusyTask] = useState<string | null>(null);
  const [toast, setToast] = useState<{ kind: "ok" | "error"; text: string; retry?: "播放" | "试听" } | null>(null);

  const [leftTab, setLeftTab] = useState<LeftTab>("media");
  const [rightTab, setRightTab] = useState<RightTab>("inspector");
  const [selection, setSelection] = useState<TimelineSelection>(null);
  const [viewMode, setViewMode] = useState<"home" | "studio">("home");
  const [projects, setProjects] = useState<ProjectSummary[]>([]);

  const [playheadMs, setPlayheadMs] = useState<number>(0);
  const [isPlaying, setIsPlaying] = useState<boolean>(false);
  const [showNineGrid, setShowNineGrid] = useState<boolean>(false);
  const [hoveringGrid, setHoveringGrid] = useState<boolean>(false);
  const [videoError, setVideoError] = useState<string>("");

  const [previewExpanded, setPreviewExpanded] = useState(false);
  const [timelineFolded, setTimelineFolded] = useState(false);
  const [audioPage, setAudioPage] = useState("配乐");
  const [toolPage, setToolPage] = useState("节拍");
  const openOverviewPanel = useCallback((tab: LeftTab) => {
    if (tab === "audio") setAudioPage("配乐");
    setLeftTab(tab);
  }, []);
  const [tlViewportWidth, setTlViewportWidth] = useState<number>(960);
  const [tlZoom, setTlZoom] = useState(MIN_ZOOM);
  const [scaleDuration, setScaleDuration] = useState<number | null>(null);
  const [snapEnabled, setSnapEnabled] = useState(true);

  const [libraryItem, setLibraryItem] = useState<{ id: string; item: OverlayItem }>();
  const [exportMode, setExportMode] = useState("rendered_graphic");
  const [inspSubRole, setInspSubRole] = useState("dialogue");

  // Inspector subtitle edit state
  const [inspSubText, setInspSubText] = useState<string>("");

  // Inspector audio envelope & marker state
  const [inspAudioVolPct, setInspAudioVolPct] = useState<number>(100);
  const [inspAudioFadeInMs, setInspAudioFadeInMs] = useState<string>("0");
  const [inspAudioFadeOutMs, setInspAudioFadeOutMs] = useState<string>("0");
  const [inspMarkerLabel, setInspMarkerLabel] = useState<string>("");
  const [inspMarkerColor, setInspMarkerColor] = useState<string>("#f59e0b");

  // Direct timeline manipulation, loop range, & visual draft preview state
  const [dragOp, setDragOp] = useState<DragOp | null>(null);
  const [markerTrackOpen, setMarkerTrackOpen] = useState<boolean>(false);
  const [loopRange, setLoopRange] = useState<{ startMs: number; endMs: number } | null>(null);
  const [loopEnabled, setLoopEnabled] = useState<boolean>(false);
  const [hoveredDraftId, setHoveredDraftId] = useState<string | null>(null);
  const [pinnedDraftId, setPinnedDraftId] = useState<string | null>(null);
  const [speedStrategy, setStrategy] = useState<SpeedStrategy>(initialSpeed);
  const [speedSettings, setSpeedSettings] = useState(false);
  const [polishReport, setPolishReport] = useState<PolishResult | null>(null);
  const [polishFailure, setPolishFailure] = useState("");
  const [cutPreview, setCutPreview] = useState<{ path: string; draft: EditDraft; projectPath: string } | null>(null);
  const previewDialog = useRef<HTMLDialogElement>(null);
  const [previewFailed, setPreviewFailed] = useState(false);
  useLayoutEffect(() => {
    if (!cutPreview) return;
    if (viewMode !== "studio" || projectPath !== cutPreview.projectPath ||
        project?.revision !== cutPreview.draft.base_revision ||
        !project.pending_drafts.some(d => d.draft_id === cutPreview.draft.draft_id && d.status === "pending")) {
      setCutPreview(null);
      return;
    }
    if (!previewDialog.current?.open) previewDialog.current?.showModal();
  }, [cutPreview, project, projectPath, viewMode]);
  const [redoPolishId, setRedoPolishId] = useState<string | null>(null);
  const polishRunning = useRef(false);
  const currentEditor = useRef({ project, projectPath, viewMode });
  useLayoutEffect(() => {
    currentEditor.current = { project, projectPath, viewMode };
  }, [project, projectPath, viewMode]);

  // 原片对白保留在 A1，新增配乐只写入 A3。
  const [automixProfile, setAutomixProfile] = useState<"calm" | "tense" | "acute">("tense");
  const [automixDuckDb, setAutomixDuckDb] = useState<number>(7.5);
  const [automixUsePlayheadImpact, setAutomixUsePlayheadImpact] = useState<boolean>(false);
  const [rhythmPace, setRhythmPace] = useState<ScriptContext["pace"] | "auto">("auto");
  const scriptProfile = (project?.script_context?.analysis_source === "codex" || project?.script_context?.analysis_source === "cloud") ? project.script_context : null;
  const suggestedPace = scriptProfile?.pace ?? "natural";
  const [mixDraft, setMixDraft] = useState<AudioMixSettings | null>(null);
  // Seed Audio 1.5 cloud scoring & multi-stem ZIP export state
  const [scoreStatus, setScoreStatus] = useState<ScoringStatusReport | null>(null);
  const [scoreJobs, setScoreJobs] = useState<ScoringJobReceipt[]>([]);
  const [epScoreMaxCues, setEpScoreMaxCues] = useState<number>(8);
  const [epScoreReuseMode, setEpScoreReuseMode] = useState<"reuse_first" | "library_only" | "fresh">("reuse_first");
  const [epScoreDensity, setEpScoreDensity] = useState<"diegetic_only" | "restrained" | "standard" | "dense" | "adaptive">("standard");
  const [epScorePlan, setEpScorePlan] = useState<{
    batch_id: string;
    provider: string;
    mode_name: string;
    available: boolean;
    reuse_mode?: string;
    episode_arc: string;
    add_cue_count: number;
    silence_cue_count: number;
    reused_cue_count?: number;
    new_generation_count?: number;
    saved_credits_estimate?: number;
    estimated_credits: number;
    max_credits: number;
    quality?: {
      coverage_ratio: number;
      max_gap_ms: number;
      real_scene_count: number;
      covered_scene_count: number;
      climax_covered: boolean;
      boundary_snapped_ratio: number;
      passed: boolean;
      warnings: string[];
    };
    cues: Array<{
      action: string;
      start_ms: number;
      end_ms: number;
      duration_s: number;
      profile_name: string;
      title: string;
      reason: string;
      prompt_text: string;
      estimated_credits: number;
      max_credits: number;
      job_id?: string;
      already_done?: boolean;
      will_tile?: boolean;
      reuse_source?: string | null;
      reused_audio_path?: string | null;
      reuse_cue_index?: number | null;
      source_in_ms?: number;
    }>;
  } | null>(null);
  const [epScoreSelected, setEpScoreSelected] = useState<Record<string, boolean>>({});
  const [showScoreConfig, setShowScoreConfig] = useState<boolean>(false);
  const [cfgScoreProvider, setCfgScoreProvider] = useState<string>("auto");
  const [cfgArkUrl, setCfgArkUrl] = useState<string>("");
  const [cfgArkKey, setCfgArkKey] = useState<string>("");
  const [cfgArkModel, setCfgArkModel] = useState<string>("doubao-seed-audio-1-5-261128");
  const [scoreMood, setScoreMood] = useState<string>("");
  const [scoreDurationS, setScoreDurationS] = useState<number>(30);
  const [scorePrompt, setScorePrompt] = useState<string>("");
  const [scoreAutoImport, setScoreAutoImport] = useState<boolean>(true);
  const [scoreProfiles, setScoreProfiles] = useState<ScoringProfileSpec[]>([]);
  const [scoreProfileId, setScoreProfileId] = useState<string>("auto");
  const [sepMuteOriginal, setSepMuteOriginal] = useState(false);
  const [separationFile, setSeparationFile] = useState<string | null>(null);
  const [localSepBackfillBed, setLocalSepBackfillBed] = useState<boolean>(true);
  const [sepDryPlan, setSepDryPlan] = useState<{
    chunk_count: number;
    chunks: Array<{ index: number; start_ms: number; end_ms: number }>;
  } | null>(null);
  const [stemsFormat, setStemsFormat] = useState<"wav" | "mp3">("wav");
  const [stemsApplyDucking, setStemsApplyDucking] = useState<boolean>(true);
  const [stemsIncludeSubtitles, setStemsIncludeSubtitles] = useState<boolean>(true);
  const [clipsZipIncludeAudio, setClipsZipIncludeAudio] = useState<boolean>(true);
  const [auditionMode, setAuditionMode] = useState<"original" | "mix">("mix");
  const [mixPopoverOpen, setMixPopoverOpen] = useState<boolean>(false);
  const [exportMenuOpen, setExportMenuOpen] = useState<boolean>(false);
  const [lastPostFinish, setLastPostFinish] = useState<VerifiedPostFinishReport | null>(null);
  const [postFinishConfig, setPostFinishConfig] = useState<PostFinishConfigInput>(
    DEFAULT_POST_FINISH_CONFIG,
  );
  const [syncMenuOpen, setSyncMenuOpen] = useState<boolean>(false);
  const [cloudModalOpen, setCloudModalOpen] = useState<boolean>(false);
  const [cloudAuth, setCloudAuth] = useState<CloudAuthStatus | null>(null);
  const [livePointer, setLivePointer] = useState<LivePointer | null>(null);
  const [selectedLiveVersionId, setSelectedLiveVersionId] = useState<string | null>(null);
  const [liveVersionPreview, setLiveVersionPreview] = useState<{ entry: LiveVersionEntry; path: string } | null>(null);
  const liveVersionDialogRef = useRef<HTMLDialogElement>(null);
  useLayoutEffect(() => {
    if (!liveVersionPreview) return;
    if (!liveVersionDialogRef.current?.open) liveVersionDialogRef.current?.showModal();
  }, [liveVersionPreview]);
  const [pendingExternalUpdate, setPendingExternalUpdate] = useState<{
    project_path: string | null;
    project: ProjectFile | null;
    media_handles?: Record<string, string>;
  } | null>(null);
  const [quickNoteOpen, setQuickNoteOpen] = useState<boolean>(false);
  const [bridgeBusy, setBridgeBusy] = useState<boolean>(false);
  const [bridgeMsg, setBridgeMsg] = useState<string>("");
  const localCodexEnabled = !cloudAuth?.logged_in && bootstrap?.agent_bridge_enabled !== false;
  const [referencedScoreCueIndex, setReferencedScoreCueIndex] = useState<number | null>(null);
  const [smartSplitOpen, setSmartSplitOpen] = useState<boolean>(false);
  const [smartSplitDisabled, setSmartSplitDisabled] = useState<Record<string, boolean>>({});
  const [clipboardClip, setClipboardClip] = useState<{ kind: "video" | "audio"; clipId: string } | null>(null);
  const [contextMenu, setContextMenu] = useState<{
    kind: "video" | "audio";
    clipId: string;
    x: number;
    y: number;
  } | null>(null);
  const [reorderState, setReorderState] = useState<{
    clipId: string;
    targetIdx: number;
    fromIdx: number;
  } | null>(null);

  // Tools state
  const [targetLufs, setTargetLufs] = useState<number>(-16.0);
  const [glossaryInput, setGlossaryInput] = useState<string>("");
  const [lightAudioInfo, setLightAudioInfo] = useState<{ path: string; sizeBytes: number } | null>(
    null,
  );

  // Dialog feedback
  const [copiedId, setCopiedId] = useState<string>("");
  const [installFeedback, setInstallFeedback] = useState<string>("");

  const videoRef = useRef<HTMLVideoElement | null>(null);
  const standbyRef = useRef<HTMLVideoElement | null>(null);
  const audioPoolRef = useRef<Map<string, HTMLAudioElement>>(new Map());
  const previewAudioRef = useRef<HTMLAudioElement | null>(null);
  const tlScrollRef = useRef<HTMLDivElement | null>(null);
  const tlCanvasRef = useRef<HTMLDivElement | null>(null);
  const agentDialogRef = useRef<HTMLDialogElement | null>(null);
  const avSyncRef = useRef<AvSyncHandle>(null);
  const playheadMsRef = useRef<number>(0);
  const isPlayingRef = useRef<boolean>(false);
  const gapClock = useRef<{ timeline: number; now: number } | null>(null);
  const suppressClickUntilRef = useRef<number>(0);
  const dragOpRef = useRef<DragOp | null>(null);
  const mixDraftRef = useRef<AudioMixSettings | null>(null);
  mixDraftRef.current = mixDraft;
  const trimActiveRef = useRef(false);

  playheadMsRef.current = playheadMs;
  isPlayingRef.current = isPlaying;
  dragOpRef.current = dragOp;

  const notifyOk = useCallback((text: string) => {
    setToast({ kind: "ok", text });
  }, []);

  const notifyError = useCallback((text: string) => {
    setToast({ kind: "error", text });
  }, []);

  useEffect(() => {
    if (!toast || toast.kind !== "ok") return;
    const timer = window.setTimeout(() => setToast(null), 4200);
    return () => window.clearTimeout(timer);
  }, [toast]);

  const refreshProjects = useCallback(async () => {
    try {
      const items = await invoke<ProjectSummary[]>("editor_list_projects");
      setProjects(items);
    } catch {
      // preserve current cached list
    }
  }, []);

  const loadBootstrap = useCallback(async () => {
    try {
      const data = await invoke<EditorBootstrap>("editor_get_bootstrap");
      registerMediaHandles(data.media_handles);
      setBootstrap(data);
      setProject(data.project);
      setProjectPath(data.project_path);
      setProjects(data.projects || []);
      setLivePointer(data.live_pointer ?? null);
      if (data.project) {
        setTargetLufs(data.project.target_lufs);
        setViewMode("studio");
      } else {
        setViewMode("home");
      }
      document.title =
        data.locale === "en" ? "Local Auto Editor · Huimeng" : "本地自动剪辑 · 慧梦";
    } catch (err) {
      notifyError(publicErr(err, "初始化本地剪辑工作台失败"));
    }
  }, [notifyError]);

  const refreshScoreStatus = useCallback(async () => {
    try {
      const [st, jobs, profiles] = await Promise.all([
        invoke<ScoringStatusReport>("editor_score_status"),
        invoke<ScoringJobReceipt[]>("editor_score_jobs"),
        invoke<ScoringProfileSpec[]>("editor_score_profiles"),
      ]);
      setScoreStatus(st);
      setScoreJobs(Array.isArray(jobs) ? jobs : []);
      setScoreProfiles(Array.isArray(profiles) ? profiles : []);
      if (st.active_provider === "huimeng_cloud" && st.huimeng_cloud?.max_seconds) {
        setScoreDurationS((prev) => Math.min(prev, st.huimeng_cloud.max_seconds));
      }
      setCfgArkUrl(st.ark_base_url || "");
      setCfgArkModel(st.ark_model || "doubao-seed-audio-1-5-261128");
    } catch {
      // Seed Audio remains optional offline
    }
  }, []);

  useEffect(() => {
    clearLegacyThemeAttribute();
  }, []);

  const closeTimelineContextMenu = useCallback(() => setContextMenu(null), []);

  useEffect(() => {
    const closeMenus = () => {
      setContextMenu(null);
      setExportMenuOpen(false);
      setMixPopoverOpen(false);
      setSyncMenuOpen(false);
    };
    const onEsc = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        closeMenus();
        setSmartSplitOpen(false);
      }
    };
    const onDocumentContextMenu = (e: MouseEvent) => {
      if (e.defaultPrevented) return;
      const sel = hasSelectionContainingTarget(e.target);
      if (!shouldAllowNativeContextMenu(e.target, sel.text, sel.containsTarget)) {
        e.preventDefault();
        setContextMenu(null);
      }
    };
    window.addEventListener("pointerdown", closeMenus);
    window.addEventListener("keydown", onEsc);
    document.addEventListener("contextmenu", onDocumentContextMenu);
    return () => {
      window.removeEventListener("pointerdown", closeMenus);
      window.removeEventListener("keydown", onEsc);
      document.removeEventListener("contextmenu", onDocumentContextMenu);
    };
  }, []);

  useEffect(() => {
    let active = true;
    void loadBootstrap();
    void refreshScoreStatus();
    void invoke<CloudAuthStatus>("editor_cloud_auth_status", { verify: false })
      .then((status) => {
        if (active) setCloudAuth(status);
      })
      .catch(() => {});
    const unlistenAuthPromise = listen<CloudAuthStatus>("cloud-auth-changed", (event) => {
      if (!active) return;
      setCloudAuth(event.payload);
      void refreshScoreStatus();
      if (event.payload?.logged_in) {
        void invoke("editor_entitlement_refresh").catch(() => {});
      }
    });
    const unlistenLivePromise = listen<LivePointer>(
      "local-editor-live-state",
      (event) => {
        if (!active) return;
        setLivePointer(event.payload);
      },
    );
    const unlistenBridgePromise = listen<{
      bridge_enabled: boolean;
      ipc_port: number;
    }>("local-editor-bridge-state", (event) => {
      if (!active) return;
      setBootstrap((prev) =>
        prev
          ? {
              ...prev,
              agent_bridge_enabled: event.payload.bridge_enabled,
              ipc_port: event.payload.ipc_port,
            }
          : prev,
      );
    });
    const unlistenPromise = listen<{
      project_path: string | null;
      project: ProjectFile | null;
      media_handles?: Record<string, string>;
    }>(
      "local-editor-updated",
      (event) => {
        registerMediaHandles(event.payload.media_handles);
        const cur = currentEditor.current;
        const incoming = event.payload.project;
        const incomingPath = event.payload.project_path;
        // 若用户停留在首页、存在未保存混音草稿、或正在拖拽，不抢焦点、不冲掉草稿，改为顶部非阻塞提示。
        const busyInteracting =
          Boolean(dragOpRef.current) || Boolean(mixDraftRef.current) || trimActiveRef.current;
        const sameProject = incomingPath && cur.projectPath && incomingPath === cur.projectPath;
        if (incoming && (cur.viewMode === "home" || busyInteracting || (cur.project && !sameProject))) {
          setPendingExternalUpdate(event.payload);
          void refreshProjects();
          return;
        }
        // 事件与命令可在同一批 React 更新中到达。先登记事件，避免刚切走的工程被迟到的回执覆盖。
        currentEditor.current = {
          project: incoming,
          projectPath: incomingPath,
          viewMode: incoming ? "studio" : "home",
        };
        if (incoming) {
          setProject(incoming);
          setProjectPath(incomingPath);
          setTargetLufs(incoming.target_lufs);
          setPendingExternalUpdate(null);
          void refreshProjects();
          notifyOk(`已实时同步最新工程变更（rev ${incoming.revision}）`);
        } else {
          setProject(null);
          setProjectPath(null);
          setSelection(null);
          setIsPlaying(false);
          setLoopRange(null);
          setLoopEnabled(false);
          setHoveredDraftId(null);
          setPinnedDraftId(null);
          setPendingExternalUpdate(null);
          setViewMode("home");
          void refreshProjects();
        }
      },
    );
    return () => {
      active = false;
      void unlistenAuthPromise.then((unlisten) => unlisten());
      void unlistenLivePromise.then((unlisten) => unlisten());
      void unlistenBridgePromise.then((unlisten) => unlisten());
      void unlistenPromise.then((unlisten) => unlisten());
    };
  }, [loadBootstrap, refreshScoreStatus, refreshProjects, notifyOk]);

  useEffect(() => {
    setMixDraft(null);
  }, [project?.audio_mix]);

  // 预览画框由容器自身约束；这里只跟踪可滚动时间轴的真实宽度。
  useEffect(() => {
    const el = tlScrollRef.current;
    if (viewMode !== "studio" || !el || previewExpanded || timelineFolded) return;
    const update = () => { if (el.clientWidth) setTlViewportWidth(el.clientWidth); };
    update();
    const observer = new ResizeObserver(update);
    observer.observe(el);
    return () => observer.disconnect();
  }, [viewMode, previewExpanded, timelineFolded]);

  const fitTimeline = useCallback(() => {
    setScaleDuration(null);
    setTlZoom(MIN_ZOOM);
    if (tlScrollRef.current) tlScrollRef.current.scrollLeft = 0;
  }, []);

  useEffect(() => {
    setPreviewExpanded(false);
    setStrategy(initialSpeed);
    setRhythmPace("auto");
    setRedoPolishId(null);
    setTimelineFolded(false);
    setAudioPage("配乐");
    setSepMuteOriginal(false);
    setSeparationFile(null);
    setSepDryPlan(null);
    setScorePrompt("");
    setLastPostFinish(null);
    setReferencedScoreCueIndex(null);
    setLightAudioInfo(null);
    setLocalSepBackfillBed(true);
    fitTimeline();
    setIsPlaying(false);
    setPlayheadMs(0);
    setSelection(null);
    setLoopRange(null);
    setLoopEnabled(false);
  }, [project?.project_id, fitTimeline]);

  useEffect(() => {
    setSpeedSettings(false);
    setPolishReport(null);
    setPolishFailure("");
  }, [project?.project_id, project?.revision]);

  const totalDurationMs = useMemo(() => {
    if (!project) return 0;
    const vTrack = project.tracks.find((t) => t.kind === "video");
    if (!vTrack || vTrack.clips.length === 0) return 0;
    return Math.max(...vTrack.clips.map((c) => c.start_ms + c.duration_ms));
  }, [project]);

  const vTrack = useMemo(
    () => project?.tracks.find((t) => t.kind === "video") ?? null,
    [project],
  );

  const videoClips = useMemo(() => {
    if (!vTrack) return [];
    return [...vTrack.clips].sort((a, b) => a.start_ms - b.start_ms);
  }, [vTrack]);

  // 空隙期间预载下个镜头，但画面为黑、原声暂停，独立音轨和字幕继续走时间轴。
  const activeClipIndex = useMemo(() => {
    const i = videoClips.findIndex((c) => playheadMs < c.start_ms + c.duration_ms);
    return i < 0 ? Math.max(0, videoClips.length - 1) : i;
  }, [videoClips, playheadMs]);
  const runs = useMemo(() => playbackRuns(videoClips), [videoClips]);
  const run = runs[activeClipIndex];
  const activeVideo = videoClips[activeClipIndex];
  const continuousAdvance = useRef<TrackClip | null>(null);
  // 最后一段也保留原有的备用节点，循环或重播时复用已由用户启动的播放器。
  const standbyClip = run?.next ?? (run?.slot === 1 ? runs[0].first : runs[0]?.next);
  const nextMediaUrl = useMemo(() => {
    if (!standbyClip || !bootstrap) return "";
    const asset = project?.source_media.find((m) => m.media_id === standbyClip.media_id);
    return asset ? buildMediaUrl(bootstrap.media_base_url, bootstrap.media_token, asset.path) : "";
  }, [bootstrap, project, standbyClip]);
  const inGap = !!activeVideo && playheadMs < activeVideo.start_ms;

  const primaryAsset = useMemo(() => {
    if (!project || project.source_media.length === 0) return null;
    const clip = videoClips[activeClipIndex] || videoClips[0];
    return (
      project.source_media.find((m) => m.media_id === clip?.media_id) || project.source_media[0]
    );
  }, [project, videoClips, activeClipIndex]);

  const primaryMediaUrl = useMemo(() => {
    if (!bootstrap || !primaryAsset) return "";
    return buildMediaUrl(bootstrap.media_base_url, bootstrap.media_token, primaryAsset.path);
  }, [bootstrap, primaryAsset]);

  const posterUrl = useMemo(() => {
    if (!bootstrap || !primaryAsset?.preview?.poster_path) return "";
    return buildMediaUrl(
      bootstrap.media_base_url,
      bootstrap.media_token,
      primaryAsset.preview.poster_path,
    );
  }, [bootstrap, primaryAsset]);

  // 修剪期间及保存后保持同一像素/毫秒比例，只有“适配”才重新铺满视口。
  const scaleWidth = Math.max(320, tlViewportWidth) * tlZoom;
  const trackCanvasWidth = scaleDuration && totalDurationMs
    ? scaleWidth * totalDurationMs / scaleDuration : scaleWidth;

  const audioClips = useMemo(() => project?.audio_clips || [], [project]);
  const dubClips = useMemo(() => audioClips.filter((c) => c.track_id === "a2"), [audioClips]);
  const bgmClips = useMemo(() => audioClips.filter((c) => c.track_id === "a3"), [audioClips]);
  const effectiveMix = useMemo<AudioMixSettings>(
    () =>
      mixDraft ||
      project?.audio_mix || {
        original_volume: 1.0,
        dub_volume: 1.0,
        bgm_volume: 0.28,
        music_duck: true,
        music_duck_db: 10,
        music_release_ms: 720,
        duck_original_on_dub: false,
        duck_gain: 0.18,
        mute_original_audio: false,
      },
    [mixDraft, project],
  );

  const music = useStoryMusic(project, effectiveMix);
  const { ducking } = music;
  const { clock, startOriginal } = usePreviewAudio(project, bootstrap,
    viewMode === "studio" && videoClips.length > 1 && !!project?.source_media.some(m => m.has_audio));

  const syncAudioPool = useCallback(
    (atMs: number, playing: boolean) => {
      const vid = videoRef.current;
      if (vid) {
        const activeClip = videoClips[activeClipIndex] || videoClips[0];
        const origMuted =
          auditionMode === "original"
            ? Boolean(
                !activeClip ||
                  atMs < activeClip.start_ms ||
                  atMs >= activeClip.start_ms + activeClip.duration_ms ||
                  activeClip.muted,
              )
            : resolveEffectiveAudioMuted(
                project?.audio_tracks,
                "a1",
                Boolean(
                  !activeClip ||
                    atMs < activeClip.start_ms ||
                    atMs >= activeClip.start_ms + activeClip.duration_ms ||
                    activeClip.muted ||
                    vTrack?.muted ||
                    effectiveMix.mute_original_audio,
                ),
              );
        const duckFactor =
          auditionMode === "mix" && !origMuted && effectiveMix.duck_original_on_dub
            ? evalSmoothDuckFactor(dubClips, atMs, effectiveMix.duck_gain)
            : 1.0;
        const gain =
          auditionMode === "original"
            ? (activeClip?.volume ?? 1.0)
            : (activeClip?.volume ?? 1.0) *
              (vTrack?.volume ?? 1.0) *
              effectiveMix.original_volume *
              duckFactor;
        const original = clock.current;
        if (original && !playing) {
          original.pause();
          clock.current = null;
        }
        const muted = origMuted || gain <= 0.001;
        const volume = Math.max(0, Math.min(1, gain));
        if (clock.current) {
          clock.current.muted = muted;
          clock.current.volume = volume;
        }
        vid.muted = !!clock.current || muted;
        vid.volume = volume;
      }

      const pool = audioPoolRef.current;
      if (!bootstrap || audioClips.length === 0) {
        for (const el of pool.values()) {
          if (!el.paused) el.pause();
        }
        return;
      }

      const liveIds = new Set(audioClips.map((c) => c.clip_id));
      for (const [id, el] of pool.entries()) {
        if (!liveIds.has(id)) {
          el.pause();
          el.src = "";
          pool.delete(id);
        }
      }

      for (const clip of audioClips) {
        const effMuted =
          auditionMode === "original" ||
          resolveEffectiveAudioMuted(project?.audio_tracks, clip.track_id, clip.muted);
        const isActive =
          !effMuted && atMs >= clip.start_ms && atMs < clip.start_ms + clip.duration_ms;
        const isUpcoming =
          playing && !effMuted && clip.start_ms > atMs && clip.start_ms <= atMs + 2500;
        let el = pool.get(clip.clip_id);

        if (!isActive && !isUpcoming) {
          if (el && !el.paused) el.pause();
          continue;
        }

        const url = buildMediaUrl(bootstrap.media_base_url, bootstrap.media_token, clip.path);
        if (!el) {
          el = new Audio(url);
          el.preload = "auto";
          el.dataset.hmUrl = url;
          pool.set(clip.clip_id, el);
        } else if (el.dataset.hmUrl !== url) {
          el.src = url;
          el.dataset.hmUrl = url;
        }

        const trackGain =
          clip.track_id === "a3"
            ? effectiveMix.bgm_volume
            : clip.track_id === "a2"
              ? effectiveMix.dub_volume
              : (project?.audio_tracks?.find((t) => t.track_id === clip.track_id)?.volume ?? 1);
        const envGain = evalGainEnvelope(clip, Math.max(0, atMs - clip.start_ms));
        const dialogueGain = clip.track_id === "a3" ? autoLevel(ducking, atMs) : 1;
        el.volume = Math.max(0, Math.min(1, clip.volume * envGain * trackGain * dialogueGain));
        const spd = Math.max(0.25, Math.min(4, clip.speed || 1));
        if (Math.abs(el.playbackRate - spd) > 0.01) {
          el.playbackRate = spd;
        }

        if (isActive) {
          const targetSec =
            (clip.source_in_ms + Math.max(0, atMs - clip.start_ms) * spd) / 1000;
          if (!playing || Math.abs(el.currentTime - targetSec) > 0.16) {
            try {
              el.currentTime = Math.max(0, Math.min(targetSec, el.duration || targetSec));
            } catch {
              // ignore seek while buffering
            }
          }
          if (playing && el.paused) {
            void el.play().catch(() => {});
          } else if (!playing && !el.paused) {
            el.pause();
          }
        } else {
          if (!el.paused) el.pause();
          const preSec = Math.max(0, clip.source_in_ms / 1000);
          if (Math.abs(el.currentTime - preSec) > 0.05) {
            try {
              el.currentTime = preSec;
            } catch {
              // ignore preseek before ready
            }
          }
        }
      }
    },
    [audioClips, dubClips, bootstrap, effectiveMix, activeClipIndex, videoClips, vTrack, ducking, clock, project?.audio_tracks, auditionMode],
  );

  // 在备用播放器接管、开始出声前应用新片段的静音与音量。
  useLayoutEffect(() => {
    syncAudioPool(playheadMsRef.current, isPlaying);
  }, [isPlaying, effectiveMix, audioClips, syncAudioPool]);

  useEffect(() => {
    return () => {
      for (const el of audioPoolRef.current.values()) {
        el.pause();
        el.src = "";
      }
      audioPoolRef.current.clear();
      if (previewAudioRef.current) {
        previewAudioRef.current.pause();
        previewAudioRef.current = null;
      }
    };
  }, []);

  const prepareNextVideo = useCallback(() => {
    const standby = standbyRef.current;
    if (!standby || !standbyClip || standby.readyState < 1 || standby.currentSrc !== nextMediaUrl) return;
    positionVideo(standby, standbyClip, standbyClip.start_ms);
  }, [standbyClip, nextMediaUrl]);

  useLayoutEffect(prepareNextVideo, [prepareNextVideo, viewMode]);

  const handleVideoError = useCallback((vid: HTMLVideoElement) => {
    if (vid !== videoRef.current) return;
    isPlayingRef.current = false;
    setIsPlaying(false);
    const code = vid.error?.code;
    setVideoError(`本地视频解码失败${code ? ` (错误码 ${code})` : ""}，请检查视频编码或重试`);
  }, []);

  const waitingForAudio = useRef(false);
  const alignVideo = useCallback((continuous = false, manualSeek = false) => {
    const vid = videoRef.current;
    if (!vid || !activeVideo) return;
    if (vid.error) return handleVideoError(vid);
    const t = playheadMsRef.current;
    const gap = t < activeVideo.start_ms;
    if (gap || !isPlayingRef.current) vid.pause();
    if (vid.readyState < 1) return;
    // 连续原声已独立保调，画面变速时无需再让 WebKit 重建音频处理。
    const original = clock.current;
    const preservePitch = !original;
    if (vid.preservesPitch !== preservePitch) vid.preservesPitch = preservePitch;
    positionVideo(vid, activeVideo, t, continuous && !vid.paused && !gap, original && !manualSeek ? 0.05 : 0.0005);
    if (original && waitingForAudio.current) return;
    if (!gap && isPlayingRef.current && vid.paused) {
      void vid.play().catch((err) => {
        if (vid !== videoRef.current || !isPlayingRef.current || !vid.paused ||
            playheadMsRef.current < activeVideo.start_ms || playheadMsRef.current >= activeVideo.start_ms + activeVideo.duration_ms) return;
        isPlayingRef.current = false;
        setIsPlaying(false);
        setToast({ kind: "error", text: playbackError(err, "播放"), retry: "播放" });
      });
    }
  }, [activeVideo, clock, handleVideoError]);

  useLayoutEffect(() => {
    gapClock.current = null;
    const continuous = continuousAdvance.current === activeVideo;
    continuousAdvance.current = null;
    if (!videoRef.current?.error) setVideoError("");
    alignVideo(continuous);
  }, [activeVideo, alignVideo, inGap, isPlaying, primaryMediaUrl, viewMode]);

  const seekToTimelineMs = useCallback((targetMs: number) => {
    const t = Math.max(0, Math.min(totalDurationMs, targetMs));
    continuousAdvance.current = null;
    gapClock.current = null;
    playheadMsRef.current = t;
    setPlayheadMs(t);
    if (t === totalDurationMs) {
      isPlayingRef.current = false;
      setIsPlaying(false);
    }
    if (clock.current && isPlayingRef.current) {
      if (clock.current.ended) startOriginal(t);
      else clock.current.currentTime = t / 1000;
    }
    syncAudioPool(t, isPlayingRef.current);
    // 同片段内拖动播放头时，activeVideo 不会变化，需要主动定位。
    const end = activeVideo && activeVideo.start_ms + activeVideo.duration_ms;
    if (activeVideo && t >= activeVideo.start_ms && (t < end || (t === end && end === totalDurationMs))) {
      alignVideo(false, true);
    } else {
      videoRef.current?.pause();
    }
  }, [activeVideo, totalDurationMs, alignVideo, syncAudioPool, clock, startOriginal]);

  const togglePlayback = useCallback(() => {
    if (!activeVideo) return;
    const play = !isPlayingRef.current;
    if (play && playheadMsRef.current >= Math.max(0, totalDurationMs - 40)) {
      seekToTimelineMs(0);
    }
    isPlayingRef.current = play;
    setIsPlaying(play);
    if (play) {
      setToast((prev) => prev?.retry === "播放" ? null : prev);
      startOriginal(playheadMsRef.current);
      primeDeferredVideo(standbyRef.current);
      const video = videoRef.current;
      if (clock.current || playheadMsRef.current < activeVideo.start_ms || !video?.readyState) {
        primeDeferredVideo(video);
      }
    } else videoRef.current?.pause();
    waitingForAudio.current = play && !!clock.current;
    syncAudioPool(playheadMsRef.current, play);
  }, [activeVideo, totalDurationMs, seekToTimelineMs, syncAudioPool, startOriginal, clock]);

  const advanceToNextClip = useCallback(() => {
    if (!activeVideo || !isPlayingRef.current || inGap) return;
    const end = activeVideo.start_ms + activeVideo.duration_ms;
    const next = videoClips[activeClipIndex + 1];
    const vid = videoRef.current;
    if (next && run === runs[activeClipIndex + 1] && vid && !vid.paused && !vid.ended) {
      continuousAdvance.current = next;
      playheadMsRef.current = end;
      setPlayheadMs(end);
      return;
    }
    // 先走到当前出点，不直接跳过空隙。
    seekToTimelineMs(end);
  }, [activeVideo, activeClipIndex, videoClips, run, runs, inGap, seekToTimelineMs]);

  const syncPlaybackFrame = useCallback(() => {
    const vid = videoRef.current;
    if (!activeVideo || !isPlayingRef.current || !vid) return;
    let nextMs: number;
    const original = clock.current;
    // 音频设备冷启动时先保留当前帧，避免画面抢跑后回跳。音频不可用时恢复片内时钟。
    if (waitingForAudio.current) {
      if (original && (original.seeking || original.currentTime * 1000 <= playheadMsRef.current)) return;
      waitingForAudio.current = false;
      alignVideo();
    }
    if (original) {
      if (original.seeking) return;
      nextMs = original.ended ? totalDurationMs : Math.min(totalDurationMs, original.currentTime * 1000);
    } else if (inGap) {
      const now = performance.now();
      const base = gapClock.current ??= { timeline: playheadMsRef.current, now };
      nextMs = Math.min(activeVideo.start_ms, base.timeline + now - base.now);
    } else {
      // 暂停、定位或更换素材时的旧 timeupdate 不能覆盖用户的播放头位置。
      if (vid.seeking || vid.readyState < 2 || vid.paused) return;
      const delta = (vid.currentTime * 1000 - activeVideo.source_in_ms) / Math.max(0.1, activeVideo.speed);
      nextMs = activeVideo.start_ms + Math.max(0, delta);
    }
    if (loopEnabled && loopRange && nextMs >= loopRange.endMs - 25) {
      seekToTimelineMs(loopRange.startMs);
      return;
    }
    const end = activeVideo.start_ms + activeVideo.duration_ms;
    if (original) {
      if (nextMs >= totalDurationMs) return seekToTimelineMs(totalDurationMs);
      // 音频时钟贯穿切点和空隙。迟到的帧只校正画面，不重启声音或回拨时间轴。
      if (nextMs >= end) {
        if ((run.next && nextMs >= run.next.start_ms) || run !== runs[activeClipIndex + 1]) {
          vid.pause();
        } else {
          continuousAdvance.current = videoClips[activeClipIndex + 1];
        }
      } else if (!inGap && !vid.seeking && vid.readyState >= 2) {
        positionVideo(vid, activeVideo, nextMs, false, 0.085);
      }
    } else if (nextMs >= end) {
      advanceToNextClip();
      return;
    }
    playheadMsRef.current = nextMs;
    setPlayheadMs(nextMs);
    if (nextMs < end) syncAudioPool(nextMs, true);
  }, [activeVideo, activeClipIndex, videoClips, run, runs, clock, totalDurationMs, inGap, advanceToNextClip,
    alignVideo, syncAudioPool, loopEnabled, loopRange, seekToTimelineMs]);

  // Smooth 60fps playhead animation while playing.
  useEffect(() => {
    if (!isPlaying) return;
    let rafId = 0;
    const tick = () => {
      syncPlaybackFrame();
      rafId = window.requestAnimationFrame(tick);
    };
    rafId = window.requestAnimationFrame(tick);
    return () => window.cancelAnimationFrame(rafId);
  }, [isPlaying, syncPlaybackFrame]);

  const selectedOverlay = useMemo(
    () =>
      selection?.kind === "overlay"
        ? project?.overlays.find((o) => o.overlay_id === selection.id) ?? null
        : null,
    [project, selection],
  );

  const selectedSubtitle = useMemo(
    () =>
      selection?.kind === "subtitle"
        ? project?.subtitles.find((s) => s.cue_id === selection.id) ?? null
        : null,
    [project, selection],
  );

  const selectedClip = useMemo(
    () =>
      selection?.kind === "clip"
        ? videoClips.find((c) => c.clip_id === selection.id) ?? null
        : null,
    [videoClips, selection],
  );

  const selectedAudioClip = useMemo(
    () =>
      selection?.kind === "audio"
        ? audioClips.find((a) => a.clip_id === selection.id) ?? null
        : null,
    [audioClips, selection],
  );

  const selectedMarker = useMemo(
    () =>
      selection?.kind === "marker"
        ? (project?.markers || []).find((m) => m.marker_id === selection.id) ?? null
        : null,
    [project?.markers, selection],
  );

  // Keep inspector edit buffers synced when selection changes or project updates.
  useEffect(() => {
    if (selectedSubtitle) {
      setInspSubText(selectedSubtitle.text);
      setInspSubRole(selectedSubtitle.role || "dialogue");
    }
  }, [selectedSubtitle]);

  useEffect(() => {
    if (selectedAudioClip) {
      setInspAudioVolPct(Math.round((selectedAudioClip.volume ?? 1) * 100));
      setInspAudioFadeInMs(String(selectedAudioClip.fade_in_ms ?? 0));
      setInspAudioFadeOutMs(String(selectedAudioClip.fade_out_ms ?? 0));
    }
  }, [selectedAudioClip]);

  useEffect(() => {
    if (selectedMarker) {
      setInspMarkerLabel(selectedMarker.label);
      setInspMarkerColor(selectedMarker.color || "#f59e0b");
    }
  }, [selectedMarker]);

  useEffect(() => {
    if (!selection || !project) return;
    if (selection.kind === "overlay" && !project.overlays.some((o) => o.overlay_id === selection.id)) {
      setSelection(null);
    } else if (
      selection.kind === "subtitle" &&
      !project.subtitles.some((s) => s.cue_id === selection.id)
    ) {
      setSelection(null);
    } else if (selection.kind === "clip" && !videoClips.some((c) => c.clip_id === selection.id)) {
      setSelection(null);
    } else if (
      selection.kind === "audio" &&
      !audioClips.some((a) => a.clip_id === selection.id)
    ) {
      setSelection(null);
    } else if (
      selection.kind === "marker" &&
      !(project.markers || []).some((m) => m.marker_id === selection.id)
    ) {
      setSelection(null);
    } else if (
      selection.kind === "score_cue" &&
      !(project.score_plan?.cues?.[selection.index])
    ) {
      setSelection(null);
    }
  }, [project, selection, videoClips, audioClips]);

  const runAction = useCallback(
    async <T,>(label: string, fn: () => Promise<T>, onSuccess?: (res: T) => void) => {
      setBusyTask(label);
      setToast(null);
      try {
        const res = await fn();
        onSuccess?.(res);
      } catch (err) {
        notifyError(formatSecurityErrorHint(publicErr(err, `${label}失败`)));
      } finally {
        setBusyTask(null);
      }
    },
    [notifyError],
  );

  const applyResult = useCallback(
    (res: EditorActionResult, message: string) => {
      registerMediaHandles(res.media_handles);
      setProject(res.project);
      setProjectPath(res.project_path);
      setTargetLufs(res.project.target_lufs);
      setVideoError("");
      setViewMode("studio");
      void refreshProjects();
      notifyOk(message);
    },
    [notifyOk, refreshProjects],
  );

  const clipUnderPlayhead = useMemo(() => {
    const t = Math.round(playheadMs);
    return videoClips.find((c) => t > c.start_ms + 100 && t + 100 < c.start_ms + c.duration_ms);
  }, [videoClips, playheadMs]);

  const openCloudModal = useCallback(() => {
    setSyncMenuOpen(false);
    setCloudModalOpen(true);
    invoke<CloudAuthStatus>("editor_cloud_auth_status", { verify: true })
      .then((status) => setCloudAuth(status))
      .catch(() => {});
  }, []);

  const handleSyncCloudEpisode = useCallback(
    async (refreshSubtitles: boolean) => {
      if (!project?.cloud_binding || busyTask) return;
      setSyncMenuOpen(false);
      await runAction(
        refreshSubtitles ? "同步云端素材与字幕" : "增量同步云端素材与配乐",
        async () => {
          const res = await invoke<{
            action: EditorActionResult;
            message: string;
          }>("editor_cloud_sync_episode", {
            episodeId: null,
            refreshScorePlan: true,
            refreshSubtitles,
          });
          return { ...res.action, data: { ...res.action.data, sync_message: res.message } };
        },
        (res) => {
          applyResult(res, String(res.data.sync_message || "同步完成"));
        },
      );
    },
    [project?.cloud_binding, busyTask, runAction, applyResult],
  );

  const handleCloudPullFromEditor = useCallback(
    (result: CloudPullResult) => {
      setCloudModalOpen(false);
      setPlayheadMs(0);
      setSelection(null);
      setReferencedScoreCueIndex(null);
      setLoopRange(null);
      setLoopEnabled(false);
      setLightAudioInfo(null);
      applyResult(
        result.opened as EditorActionResult,
        formatPullSuccessToast(result),
      );
    },
    [applyResult],
  );

  const cloudEpisodeBadge = useMemo(() => {
    const nums = project?.cloud_binding?.episode_numbers || [];
    if (!nums.length) return "";
    if (nums.length === 1) return `第${nums[0]}集`;
    return `第${nums[0]}-${nums[nums.length - 1]}集`;
  }, [project?.cloud_binding?.episode_numbers]);

  const handleSplitAtPlayhead = useCallback(() => {
    if (!clipUnderPlayhead || vTrack?.locked || clipUnderPlayhead.locked || busyTask) return;
    const atMs = Math.round(playheadMs);
    void runAction(
      "分割片段",
      () =>
        invoke<EditorActionResult>("editor_split_clip", {
          clipId: clipUnderPlayhead.clip_id,
          atMs,
        }),
      (res) => applyResult(res, `已在 ${formatClock(atMs)} 分割片段`),
    );
  }, [clipUnderPlayhead, vTrack?.locked, busyTask, playheadMs, runAction, applyResult]);

  const handleRemoveSelectedOverlay = useCallback(() => {
    if (!selectedOverlay || busyTask) return;
    const id = selectedOverlay.overlay_id;
    const label = selectedOverlay.text;
    void runAction(
      "删除包装",
      () => invoke<EditorActionResult>("editor_remove_overlay", { overlayId: id }),
      (res) => {
        setSelection(null);
        applyResult(res, `已删除包装「${label}」`);
      },
    );
  }, [selectedOverlay, busyTask, runAction, applyResult]);

  const handleRemoveSelectedAudio = useCallback(() => {
    if (!selectedAudioClip || selectedAudioClip.locked || busyTask) return;
    const id = selectedAudioClip.clip_id;
    const label = selectedAudioClip.label;
    void runAction(
      "删除音频",
      () => invoke<EditorActionResult>("editor_remove_audio_clip", { clipId: id }),
      (res) => {
        setSelection(null);
        applyResult(res, `已删除音频「${label}」`);
      },
    );
  }, [selectedAudioClip, busyTask, runAction, applyResult]);

  const undoRunning = useRef(false);
  const handleUndo = useCallback(() => {
    if (!project || project.undo_stack.length === 0 || busyTask || undoRunning.current) return;
    undoRunning.current = true;
    void runAction(
      "撤销上一步",
      () => invoke<EditorActionResult>("editor_undo"),
      (res) => {
        const restored = res.project.pending_drafts.find(d => d.status === "pending" &&
          d.base_revision === res.project.revision && smartPlan(d) &&
          project.pending_drafts.some(old => old.draft_id === d.draft_id && old.status === "applied"));
        setRedoPolishId(restored?.draft_id ?? null);
        pendingSeek.current = playheadMsRef.current;
        applyResult(res, restored ? "已恢复原时间轴，可重做精剪，无需再次分析" : "已撤销至 rev " + res.project.revision);
      },
    ).finally(() => { undoRunning.current = false; });
  }, [project, busyTask, runAction, applyResult]);

  const selectedId = selection && "id" in selection ? selection.id : null;
  const handleSaveScorePlan = useCallback(
    async (next: ScorePlan | null) => {
      if (!project || busyTask) return;
      await runAction(
        next ? "保存配乐决策" : "移除配乐决策",
        () => invoke<EditorActionResult>("editor_save_score_plan", { scorePlan: next }),
        (res) => {
          if (!next) setSelection((cur) => (cur?.kind === "score_cue" ? null : cur));
          applyResult(res, next ? "已保存配乐决策" : "已移除配乐决策");
        },
      );
    },
    [project, busyTask, runAction, applyResult],
  );

  const handleCopilotUpdateCue = useCallback(
    async (cueIndex: number, patch: Partial<ScoreCue>) => {
      if (!project?.score_plan || busyTask) return;
      const nextCues = project.score_plan.cues.map((c, idx) =>
        idx === cueIndex ? { ...c, ...patch } : c,
      );
      await handleSaveScorePlan({ ...project.score_plan, cues: nextCues });
    },
    [project?.score_plan, busyTask, handleSaveScorePlan],
  );

  const handleSaveProjectScore = useCallback(
    async (next: ProjectScore) => {
      if (!project || busyTask) return;
      await runAction(
        "保存全剧定调",
        () => invoke<EditorActionResult>("editor_save_project_score", { projectScore: next }),
        (res) => applyResult(res, "已保存全剧配乐定调"),
      );
    },
    [project, busyTask, runAction, applyResult],
  );

  const handleUpdateAudioTrack = useCallback(
    (trackId: string, patch: Partial<AudioTrackMeta>) => {
      if (!project || busyTask) return;
      void runAction(
        "更新音轨状态",
        () => invoke<EditorActionResult>("editor_update_audio_track", { params: { track_id: trackId, ...patch } }),
        (res) => {
          setMixDraft(null);
          applyResult(res, "已更新音轨状态");
        },
      );
    },
    [project, busyTask, runAction, applyResult],
  );

  const handleAuditionScoreCue = useCallback(
    (cue: ScoreCue) => {
      const endMs = Math.min(totalDurationMs, cue.end_ms + (cue.return_ms || 0));
      setLoopRange({ startMs: cue.start_ms, endMs: Math.max(cue.start_ms + 200, endMs) });
      setLoopEnabled(true);
      seekToTimelineMs(cue.start_ms);
      if (!isPlayingRef.current) togglePlayback();
    },
    [totalDurationMs, seekToTimelineMs, togglePlayback],
  );

  const handleTransformClip = useCallback(
    (clipId: string, patch: { flip_horizontal?: boolean; rotation?: number }) => {
      if (!project || busyTask) return;
      void runAction(
        "变换视频画面",
        () => invoke<EditorActionResult>("editor_transform_clip", { params: { clip_id: clipId, ...patch } }),
        (res) => applyResult(res, "已更新片段画面变换"),
      );
    },
    [project, busyTask, runAction, applyResult],
  );

  const handleReorderClip = useCallback(
    (clipId: string, targetIndex: number) => {
      if (!project || busyTask) return;
      void runAction(
        "调整片段顺序",
        () => invoke<EditorActionResult>("editor_reorder_clip", { params: { clip_id: clipId, target_index: targetIndex } }),
        (res) => applyResult(res, "已调整片段顺序"),
      );
    },
    [project, busyTask, runAction, applyResult],
  );

  const handlePasteClipboard = useCallback(() => {
    if (!project || !clipboardClip || busyTask) return;
    void runAction(
      "粘贴片段",
      () =>
        invoke<EditorActionResult>("editor_paste_clip", {
          params: {
            kind: clipboardClip.kind,
            clip_id: clipboardClip.clipId,
            at_ms: Math.round(playheadMsRef.current),
          },
        }),
      (res) => applyResult(res, "已粘贴片段"),
    );
  }, [project, clipboardClip, busyTask, runAction, applyResult]);

  const handleRemoveVideoClip = useCallback(
    (clipId: string) => {
      if (!project || busyTask) return;
      void runAction(
        "删除视频片段",
        () => invoke<EditorActionResult>("editor_remove_clip", { clipId }),
        (res) => {
          setSelection(null);
          applyResult(res, "已删除视频片段");
        },
      );
    },
    [project, busyTask, runAction, applyResult],
  );

  const handleDetachOriginalAudio = useCallback(
    (clipId?: string) => {
      if (!project || busyTask) return;
      void runAction(
        "分离原声音频",
        () => invoke<EditorActionResult>("editor_detach_original_audio", { clipId: clipId ?? null }),
        (res) => applyResult(res, "已将原声分离至 A2 独立音轨"),
      );
    },
    [project, busyTask, runAction, applyResult],
  );

  const handleSetAspectRatio = useCallback(
    (aspectRatio: string) => {
      if (!project || busyTask || project.aspect_ratio === aspectRatio) return;
      void runAction(
        "切换画幅比例",
        () => invoke<EditorActionResult>("editor_set_aspect_ratio", { aspectRatio }),
        (res) => applyResult(res, `已切换画幅至 ${aspectRatio}`),
      );
    },
    [project, busyTask, runAction, applyResult],
  );

  const smartSplitTargetClip = selectedClip ?? videoClips[activeClipIndex] ?? videoClips[0] ?? null;
  const smartSplitCandidates = useMemo(
    () =>
      smartSplitTargetClip
        ? buildSmartSplitCandidates(
            smartSplitTargetClip,
            project?.last_analysis?.shots,
            project?.score_plan?.cues,
            project?.markers,
          )
        : [],
    [smartSplitTargetClip, project?.last_analysis?.shots, project?.score_plan?.cues, project?.markers],
  );

  const handleApplySmartSplit = useCallback(async () => {
    if (!smartSplitTargetClip || !project || busyTask) return;
    const cuts = smartSplitCandidates
      .filter((c) => !smartSplitDisabled[c.id])
      .map((c) => c.timeMs)
      .sort((a, b) => b - a);
    if (!cuts.length) {
      setSmartSplitOpen(false);
      return;
    }
    setSmartSplitOpen(false);
    await runAction("智能分割", async () => {
      const currentClipId = smartSplitTargetClip.clip_id;
      let latest: EditorActionResult | null = null;
      for (const atMs of cuts) {
        latest = await invoke<EditorActionResult>("editor_split_clip", {
          clipId: currentClipId,
          atMs,
        });
      }
      return latest;
    }, (res) => {
      if (res) applyResult(res, `已完成 ${cuts.length} 处智能分割`);
    });
  }, [smartSplitTargetClip, project, busyTask, smartSplitCandidates, smartSplitDisabled, runAction, applyResult]);

  const liveVuLevel = useMemo(() => {
    const active = videoClips[activeClipIndex] || videoClips[0];
    if (!active) return 0;
    const asset = project?.source_media.find((m) => m.media_id === active.media_id) || primaryAsset;
    const muted = auditionMode === "original"
      ? Boolean(active.muted)
      : resolveEffectiveAudioMuted(project?.audio_tracks, "a1", Boolean(active.muted || vTrack?.muted || effectiveMix.mute_original_audio));
    const gain = auditionMode === "original" ? active.volume : active.volume * (vTrack?.volume ?? 1) * effectiveMix.original_volume;
    return estimateVuLevel(
      asset?.preview?.waveform_peaks,
      asset?.duration_ms ?? active.duration_ms,
      active.source_in_ms,
      active.speed,
      playheadMs - active.start_ms,
      gain,
      muted,
      isPlaying,
    );
  }, [videoClips, activeClipIndex, project?.source_media, project?.audio_tracks, primaryAsset, auditionMode, vTrack, effectiveMix, playheadMs, isPlaying]);

  const startClipReorder = useCallback(
    (e: ReactPointerEvent<HTMLDivElement>, clip: TrackClip, fromIdx: number) => {
      if (e.button !== 0 || busyTask || vTrack?.locked || videoClips.length <= 1) return;
      const target = e.target as HTMLElement;
      if (target.closest("button") || target.closest(".hm-trim-handle")) return;
      const lane = e.currentTarget.parentElement;
      if (!lane || totalDurationMs <= 0) return;
      const startX = e.clientX;
      const laneRect = lane.getBoundingClientRect();
      const pxPerMs = trackCanvasWidth / totalDurationMs;
      let moved = false;
      let latestTarget = fromIdx;

      const onMove = (ev: PointerEvent) => {
        if (!moved && Math.abs(ev.clientX - startX) < 6) return;
        moved = true;
        const idx = computeReorderIndex(videoClips, clip.clip_id, ev.clientX - laneRect.left, pxPerMs);
        latestTarget = idx;
        setReorderState({ clipId: clip.clip_id, targetIdx: idx, fromIdx });
      };
      const finish = () => {
        window.removeEventListener("pointermove", onMove);
        window.removeEventListener("pointerup", finish);
        window.removeEventListener("pointercancel", finish);
        setReorderState(null);
        if (moved) {
          suppressClickUntilRef.current = Date.now() + 200;
          if (latestTarget !== fromIdx) {
            handleReorderClip(clip.clip_id, latestTarget);
          }
        }
      };
      window.addEventListener("pointermove", onMove);
      window.addEventListener("pointerup", finish);
      window.addEventListener("pointercancel", finish);
    },
    [busyTask, vTrack?.locked, videoClips, totalDurationMs, trackCanvasWidth, handleReorderClip],
  );

  const snapTargetsMs = useMemo(() => {
    const set = new Set<number>([0, Math.round(playheadMs)]);
    for (const c of videoClips) {
      set.add(c.start_ms);
      set.add(c.start_ms + c.duration_ms);
    }
    for (const cue of project?.subtitles || []) {
      set.add(cue.start_ms);
      set.add(cue.end_ms);
    }
    for (const m of project?.markers || []) {
      set.add(m.at_ms);
    }
    return Array.from(set);
  }, [playheadMs, videoClips, project?.markers, project?.subtitles]);

  const handleUpsertMarkerAtPlayhead = useCallback(() => {
    if (!project || busyTask) return;
    const atMs = Math.round(playheadMsRef.current);
    const label = `标记 ${formatClock(atMs)}`;
    setMarkerTrackOpen(true);
    void runAction(
      "添加时间轴标记",
      () =>
        invoke<EditorActionResult>("editor_upsert_marker", {
          markerId: null,
          atMs,
          label,
          color: "#f59e0b",
        }),
      (res) => {
        const added = (res.project.markers || []).find((m) => m.at_ms === atMs);
        if (added) {
          setSelection({ kind: "marker", id: added.marker_id });
          setRightTab("inspector");
        }
        applyResult(res, `已在 ${formatClock(atMs)} 添加标记`);
      },
    );
  }, [project, busyTask, runAction, applyResult]);

  const handleRemoveSelectedMarker = useCallback(() => {
    if (!selectedMarker || busyTask) return;
    const id = selectedMarker.marker_id;
    const lbl = selectedMarker.label;
    void runAction(
      "删除时间轴标记",
      () => invoke<EditorActionResult>("editor_remove_marker", { markerId: id }),
      (res) => {
        setSelection(null);
        applyResult(res, `已删除标记「${lbl}」`);
      },
    );
  }, [selectedMarker, busyTask, runAction, applyResult]);

  const handleSaveSelectedMarker = useCallback(() => {
    if (!selectedMarker || busyTask) return;
    const label = inspMarkerLabel.trim() || "标记";
    void runAction(
      "保存标记",
      () =>
        invoke<EditorActionResult>("editor_upsert_marker", {
          markerId: selectedMarker.marker_id,
          atMs: selectedMarker.at_ms,
          label,
          color: inspMarkerColor,
        }),
      (res) => applyResult(res, `已更新标记「${label}」`),
    );
  }, [selectedMarker, inspMarkerLabel, inspMarkerColor, busyTask, runAction, applyResult]);

  const handleSaveInspectorAudioEnvelope = useCallback(() => {
    if (!selectedAudioClip || selectedAudioClip.locked || busyTask) return;
    const vol = Math.max(0, Math.min(2, inspAudioVolPct / 100));
    const fadeIn = Math.max(0, Math.round(Number(inspAudioFadeInMs) || 0));
    const fadeOut = Math.max(0, Math.round(Number(inspAudioFadeOutMs) || 0));
    void runAction(
      "更新音频包络",
      () =>
        invoke<EditorActionResult>("editor_set_audio_envelope", {
          clipId: selectedAudioClip.clip_id,
          volume: vol,
          fadeInMs: fadeIn,
          fadeOutMs: fadeOut,
          gainPoints: selectedAudioClip.gain_points || [],
        }),
      (res) => applyResult(res, `已更新「${selectedAudioClip.label}」音量与淡入淡出`),
    );
  }, [
    selectedAudioClip,
    inspAudioVolPct,
    inspAudioFadeInMs,
    inspAudioFadeOutMs,
    busyTask,
    runAction,
    applyResult,
  ]);

  const handleInsertGainPointAt = useCallback(
    (clip: AudioClip, relMs: number, level: number) => {
      if (clip.locked || busyTask) return;
      const clampedT = Math.max(0, Math.min(clip.duration_ms, Math.round(relMs)));
      const clampedL = Math.max(0, Math.min(2, Number(level.toFixed(2))));
      const nextPts = [
        ...(clip.gain_points || []).filter((p) => Math.abs(p.time_ms - clampedT) > 10),
        { time_ms: clampedT, level: clampedL },
      ].sort((a, b) => a.time_ms - b.time_ms);
      if (nextPts.length > 32) {
        notifyError("单段音频最多支持 32 个包络关键帧");
        return;
      }
      void runAction(
        "添加音量关键帧",
        () =>
          invoke<EditorActionResult>("editor_set_audio_envelope", {
            clipId: clip.clip_id,
            volume: null,
            fadeInMs: null,
            fadeOutMs: null,
            gainPoints: nextPts,
          }),
        (res) => applyResult(res, `已在 +${(clampedT / 1000).toFixed(2)}s 插入包络点 (${Math.round(clampedL * 100)}%)`),
      );
    },
    [busyTask, notifyError, runAction, applyResult],
  );

  const handleAddGainPointAtPlayhead = useCallback(() => {
    if (!selectedAudioClip || selectedAudioClip.locked || busyTask) return;
    const t = Math.round(playheadMsRef.current);
    const clipEnd = selectedAudioClip.start_ms + selectedAudioClip.duration_ms;
    if (t < selectedAudioClip.start_ms || t > clipEnd) {
      notifyError("请先将播放头移动到所选音频片段范围内再按 K 插关键帧");
      return;
    }
    const relMs = t - selectedAudioClip.start_ms;
    const curLvl = evalGainEnvelope(selectedAudioClip, relMs);
    handleInsertGainPointAt(selectedAudioClip, relMs, curLvl);
  }, [selectedAudioClip, busyTask, notifyError, handleInsertGainPointAt]);

  const handleResetAudioEnvelope = useCallback(() => {
    if (!selectedAudioClip || selectedAudioClip.locked || busyTask) return;
    void runAction(
      "重置音频包络",
      () =>
        invoke<EditorActionResult>("editor_set_audio_envelope", {
          clipId: selectedAudioClip.clip_id,
          volume: null,
          fadeInMs: 0,
          fadeOutMs: 0,
          gainPoints: [],
        }),
      (res) => applyResult(res, `已重置「${selectedAudioClip.label}」包络曲线`),
    );
  }, [selectedAudioClip, busyTask, runAction, applyResult]);

  const handleSetLoopIn = useCallback(() => {
    if (!project || totalDurationMs <= 0) return;
    const t = Math.max(0, Math.min(totalDurationMs - 200, Math.round(playheadMsRef.current)));
    const nextEnd = loopRange && loopRange.endMs > t + 200 ? loopRange.endMs : Math.min(totalDurationMs, t + 4000);
    setLoopRange({ startMs: t, endMs: nextEnd });
  }, [project, totalDurationMs, loopRange]);

  const handleSetLoopOut = useCallback(() => {
    if (!project || totalDurationMs <= 0) return;
    const t = Math.max(200, Math.min(totalDurationMs, Math.round(playheadMsRef.current)));
    const nextStart = loopRange && loopRange.startMs < t - 200 ? loopRange.startMs : Math.max(0, t - 4000);
    setLoopRange({ startMs: nextStart, endMs: t });
    setLoopEnabled(true);
  }, [project, totalDurationMs, loopRange]);

  const toggleLoopPlayback = useCallback(() => {
    if (!project || totalDurationMs < 300) return;
    if (!loopRange) {
      const t = Math.round(playheadMsRef.current);
      const startMs = Math.max(0, Math.min(totalDurationMs - 300, t - 2000));
      const endMs = Math.min(totalDurationMs, Math.max(startMs + 300, t + 3000));
      setLoopRange({ startMs, endMs });
      setLoopEnabled(true);
    } else {
      setLoopEnabled((prev) => !prev);
    }
  }, [project, totalDurationMs, loopRange]);

  const pendingSeek = useRef<number | null>(null);
  useEffect(() => {
    if (!project || pendingSeek.current == null) return;
    const at = pendingSeek.current;
    pendingSeek.current = null;
    seekToTimelineMs(at);
  }, [project, seekToTimelineMs]);

  const cancelPlayback = () => {
    videoRef.current?.pause();
    isPlayingRef.current = false;
    setIsPlaying(false);
    syncAudioPool(playheadMsRef.current, false);
    suppressClickUntilRef.current = Date.now() + 200;
  };
  function handleSmartPolish(options = speedStrategy) {
    if (!project || busyTask || polishRunning.current || !videoClips.length || vTrack?.locked) return;
    polishRunning.current = true;
    cancelPlayback();
    setRightTab("ai");
    setPolishFailure("");
    setPolishReport(null);
    setPinnedDraftId(null);
    const strategy = {
      ...options,
      exclude_clip_ids: options.exclude_clip_ids.filter(id => videoClips.some(c => c.clip_id === id)),
    };
    void runAction(
      "准备精剪草案",
      async () => {
        try {
          return await invoke<EditorActionResult>("editor_smart_polish", {
            strategy, projectId: project.project_id, expectedRevision: project.revision,
          });
        } catch (err) {
          if (currentEditor.current.project?.project_id === project.project_id) {
            setPolishFailure(
              formatSecurityErrorHint(
                publicErr(
                  err,
                  localCodexEnabled
                    ? "本次精剪未完成，请检查 Codex 登录及可用额度后重试。"
                    : "本次精剪未完成，请检查登录状态及可用额度后重试。",
                ),
              ),
            );
          }
          throw err;
        }
      },
      (res) => {
        const { draft, ...report } = res.data as PolishResult;
        const receipt = resolvePolishReceipt(
          { project, projectPath, viewMode }, currentEditor.current, res, "generate", draft?.draft_id,
        );
        if (receipt === "stale") {
          notifyError("当前工程已变化，未加载旧的精剪草案。请重新分析。");
          return;
        }
        if ((!draft && !report.plan) || draft === undefined || (draft && !res.project.pending_drafts.some(item =>
          item.draft_id === draft.draft_id && item.status === "pending" &&
          item.base_revision === project.revision && smartPlan(item)))) {
          setPolishFailure("未能核对精剪草案，请检查工程并重试。");
          return;
        }
        setPinnedDraftId(draft?.draft_id ?? null);
        if (!draft) setPolishReport({ ...report, draft: null });
        const message = res.data.reused
          ? localCodexEnabled
            ? "已打开同一版草案，未重复调用 Codex"
            : "已打开同一版草案，未重复发起分析"
          : draft ? "草案已生成，可预览效果或确认应用" : "分析完成，保留当前时间轴";
        if (receipt === "synced") notifyOk(message);
        else applyResult(res, message);
      },
    ).finally(() => { polishRunning.current = false; });
  }

  function previewPolish(draft: EditDraft) {
    if (!project || !projectPath || busyTask || draft.base_revision !== project.revision) return;
    cancelPlayback();
    setPreviewFailed(false);
    void runAction("准备精剪预览", async () => {
      const path = await invoke<string>("editor_preview_polish", {
        draftId: draft.draft_id, projectId: project.project_id, expectedRevision: project.revision, targetLufs,
      });
      const handle = await invoke<string | null>("editor_register_media_handle", { path }).catch(() => null);
      registerMediaHandle(path, handle);
      return path;
    }, path => {
      const live = currentEditor.current;
      if (live.viewMode !== "studio" || live.projectPath !== projectPath ||
          live.project?.project_id !== project.project_id || live.project.revision !== project.revision) {
        notifyError("当前工程已变化，请重新预览。");
        return;
      }
      setCutPreview({ path, draft, projectPath });
    });
  }

  const redoPolish = project?.pending_drafts.find(d => d.draft_id === redoPolishId &&
    d.status === "pending" && d.base_revision === project.revision);
  const applyPolish = useCallback((draft: EditDraft) => {
    if (!project || busyTask || draft.base_revision !== project.revision || polishRunning.current) return;
    polishRunning.current = true;
    isPlayingRef.current = false;
    setIsPlaying(false);
    void runAction(
      "应用精剪草案",
      () => invoke<EditorActionResult>("editor_apply_draft", {
        draftId: draft.draft_id, projectId: project.project_id, expectedRevision: project.revision,
      }),
      res => {
        const receipt = resolvePolishReceipt(
          { project, projectPath, viewMode }, currentEditor.current, res, "apply", draft.draft_id,
        );
        if (receipt === "stale") {
          notifyError("当前工程已变化，请核对最新时间轴后重试。");
          return;
        }
        setLoopRange(null);
        setLoopEnabled(false);
        setRedoPolishId(null);
        const message = "精剪已应用，按 ⌘Z 可撤销并对比原片";
        if (receipt === "synced") {
          setPlayheadMs(0);
          notifyOk(message);
        } else {
          pendingSeek.current = 0;
          applyResult(res, message);
        }
      },
    ).finally(() => { polishRunning.current = false; });
  }, [applyResult, busyTask, notifyError, notifyOk, project, projectPath, runAction, viewMode]);

  const handleRedo = useCallback(() => {
    if (!project || busyTask || undoRunning.current) return;
    if ((project.redo_stack?.length ?? 0) > 0) {
      undoRunning.current = true;
      void runAction(
        "重做上一步",
        () => invoke<EditorActionResult>("editor_redo"),
        (res) => {
          setRedoPolishId(null);
          pendingSeek.current = playheadMsRef.current;
          applyResult(res, "已重做至 rev " + res.project.revision);
        },
      ).finally(() => { undoRunning.current = false; });
      return;
    }
    if (redoPolish) {
      applyPolish(redoPolish);
    }
  }, [project, busyTask, redoPolish, applyPolish, runAction, applyResult]);
  const clipBounds = useMemo(() => new Map(videoClips.map((c, i) => {
    const prev = videoClips[i - 1];
    return [c.clip_id, {
      previousEnd: prev ? prev.start_ms + prev.duration_ms : 0,
      nextStart: videoClips[i + 1]?.start_ms,
    }];
  })), [videoClips]);
  const makeTrimTarget = (kind: TrimTarget["kind"], clip: TrimTarget["clip"], duration?: number): TrimTarget => ({
    kind,
    clip: kind === "audio" && totalDurationMs > clip.start_ms
      ? { ...clip, duration_ms: Math.min(clip.duration_ms, totalDurationMs - clip.start_ms) }
      : clip,
    ...(kind === "video" ? clipBounds.get(clip.clip_id) : {}),
    sourceDuration: duration ?? 0,
    fps: project?.fps || 30,
    timelineEnd: totalDurationMs,
    projectId: project?.project_id ?? "", revision: project?.revision ?? 0,
  });
  async function commitTrim(done: Trim) {
    if (!project || busyTask) return;
    cancelPlayback();
    const video = done.kind === "video";
    const params = {
      clipId: done.clip.clip_id, newDurationMs: done.duration, newSourceInMs: done.source,
      expectedRevision: done.revision, projectId: done.projectId,
      newStartMs: done.start,
    };
    await runAction(
      video ? "修剪视频片段" : "修剪音频片段",
      () => invoke<EditorActionResult>(video ? "editor_trim_clip" : "editor_trim_audio_clip", params),
      (res) => {
        // 不将播放头拉回旧片头，也不因选中片段重置滚动位置或用户的循环区间。
        if (video && done.edge === "right" && done.clip.start_ms + done.clip.duration_ms === totalDurationMs) {
          setScaleDuration((before) => before ?? totalDurationMs);
          const end = done.start + done.duration;
          if (playheadMsRef.current > end) pendingSeek.current = end;
          if (loopRange && loopRange.endMs > end) {
            setLoopRange(null);
            setLoopEnabled(false);
          }
        }
        setSelection({ kind: video ? "clip" : "audio", id: done.clip.clip_id });
        setRightTab("inspector");
        applyResult(res, "已修剪至 " + (done.duration / 1000).toFixed(3) + " 秒 · ⌘Z 撤销");
      },
    );
  }

  const { trim, begin: beginTrim } = useTrimGesture({
    scroll: tlScrollRef, msPerPixel: totalDurationMs / Math.max(1, trackCanvasWidth),
    targets: snapTargetsMs, snap: snapEnabled, projectId: project?.project_id, revision: project?.revision,
    onCommit: commitTrim, cancelPlayback,
  });
  trimActiveRef.current = Boolean(trim);
  const trackGaps = useMemo(() => videoGaps(videoClips, trim), [videoClips, trim]);
  const edgeMedia = trim?.kind === "video" ? project?.source_media.find((m) =>
    m.media_id === videoClips.find((c) => c.clip_id === trim.clip.clip_id)?.media_id) : undefined;
  const trimX = trim ? (trim.start + (trim.edge === "left" ? 0 : trim.duration)) * trackCanvasWidth /
    Math.max(1, totalDurationMs) : 0;
  const extraMs = trim?.kind === "video" && trim.edge === "right" ?
    Math.max(0, trim.start + trim.duration - totalDurationMs) : 0;
  const rulerWidth = Math.max(scaleWidth, trackCanvasWidth * (1 + extraMs / Math.max(1, totalDurationMs)));
  const rulerDuration = Math.round(totalDurationMs * rulerWidth / Math.max(1, trackCanvasWidth));

  // 淡入淡出和手工包络的拖动，不与修剪手柄共用提交逻辑。
  useEffect(() => {
    if (!dragOp) return;
    const onMove = (e: PointerEvent) => {
      const cur = dragOpRef.current;
      if (!cur) return;
      suppressClickUntilRef.current = Date.now() + 200;
      if (cur.kind === "fade_audio") {
        const frac = Math.max(0, Math.min(1, (e.clientX - cur.clipLeftPx) / Math.max(1, cur.clipWidthPx)));
        const maxAllowed = Math.max(0, cur.durationMs - cur.otherFadeMs);
        const rawFade =
          cur.side === "in" ? Math.round(frac * cur.durationMs) : Math.round((1 - frac) * cur.durationMs);
        const cleanFade = rawFade < 20 ? 0 : Math.min(maxAllowed, rawFade);
        setDragOp({ ...cur, currentMs: cleanFade });
      } else if (cur.kind === "gain_point") {
        const xFrac = Math.max(0, Math.min(1, (e.clientX - cur.clipLeftPx) / Math.max(1, cur.clipWidthPx)));
        const yFrac = Math.max(0, Math.min(1, (e.clientY - cur.clipTopPx) / Math.max(1, cur.clipHeightPx)));
        const nextTime = Math.round(xFrac * cur.durationMs);
        const nextLevel = Number((2 * (1 - yFrac)).toFixed(2));
        const nextPts = cur.points.map((pt, i) =>
          i === cur.pointIndex ? { time_ms: nextTime, level: nextLevel } : pt,
        );
        setDragOp({ ...cur, points: nextPts });
      }
    };

    const onUp = () => {
      const done = dragOpRef.current;
      setDragOp(null);
      if (!done) return;
      if (done.kind === "fade_audio") {
        void runAction(
          done.side === "in" ? "调整音频淡入" : "调整音频淡出",
          () =>
            invoke<EditorActionResult>("editor_set_audio_envelope", {
              clipId: done.clipId,
              volume: null,
              fadeInMs: done.side === "in" ? done.currentMs : null,
              fadeOutMs: done.side === "out" ? done.currentMs : null,
              gainPoints: null,
            }),
          (res) =>
            applyResult(
              res,
              `${done.side === "in" ? "淡入" : "淡出"}已设为 ${done.currentMs}ms`,
            ),
        );
      } else if (done.kind === "gain_point") {
        const sortedPts = [...done.points].sort((a, b) => a.time_ms - b.time_ms);
        void runAction(
          "调整包络关键帧",
          () =>
            invoke<EditorActionResult>("editor_set_audio_envelope", {
              clipId: done.clipId,
              volume: null,
              fadeInMs: null,
              fadeOutMs: null,
              gainPoints: sortedPts,
            }),
          (res) => applyResult(res, "已更新音频包络关键帧"),
        );
      }
    };

    window.addEventListener("pointermove", onMove);
    window.addEventListener("pointerup", onUp);
    const onCancel = () => { dragOpRef.current = null; setDragOp(null); };
    window.addEventListener("pointercancel", onCancel);
    window.addEventListener("blur", onCancel);
    return () => {
      window.removeEventListener("pointermove", onMove);
      window.removeEventListener("pointerup", onUp);
      window.removeEventListener("pointercancel", onCancel);
      window.removeEventListener("blur", onCancel);
    };
  }, [Boolean(dragOp), runAction, applyResult]);

  // 菜单事件与工具栏共用一次撤销；文字输入框仍只撤销输入，不改变时间轴。
  const undoFromMenu = useRef<() => void>(() => undefined);
  undoFromMenu.current = () => {
    const el = document.activeElement;
    if (el instanceof HTMLElement && (el.matches("textarea, input:not([type=range]):not([type=checkbox])") || el.isContentEditable)) {
      document.execCommand("undo");
      return;
    }
    if (viewMode === "studio" && !document.querySelector("dialog[open]") && !dragOp && !trim) handleUndo();
  };
  useEffect(() => {
    const unlisten = listen("editor-undo", () => undoFromMenu.current());
    return () => { void unlisten.then((release) => release()); };
  }, []);

  // Global NLE keyboard shortcuts (ignored on Home Hub, inside inputs, or while dialog open).
  useEffect(() => {
    if (viewMode !== "studio" || trim) return;
    const onKeyDown = (e: KeyboardEvent) => {
      if (document.querySelector("dialog[open]") || e.defaultPrevented) return;
      if (e.key === "Escape" && previewExpanded) {
        setPreviewExpanded(false);
        return;
      }
      const target = e.target as HTMLElement | null;
      const tag = target?.tagName;
      const zoomSlider = target?.classList?.contains("hm-zoom-slider");
      if ((tag === "INPUT" && !zoomSlider) || tag === "TEXTAREA" || tag === "SELECT" || target?.isContentEditable) {
        return;
      }
      const isBareKeyC =
        e.code === "KeyC" && !e.metaKey && !e.ctrlKey && !e.altKey && !e.shiftKey && !e.repeat;
      // 仅在非输入控件、无修饰键时放宽 isComposing 拦截，确保中文输入法下也能按 C 秒切原片对比（不影响 ⌘C 复制）。
      if (isBareKeyC) {
        e.preventDefault();
        setAuditionMode((prev) => {
          const next = prev === "original" ? "mix" : "original";
          notifyOk(next === "original" ? "A 原片原声" : "B 当前混音");
          return next;
        });
        return;
      }
      if (e.isComposing) return;
      const isBareKeyN =
        e.code === "KeyN" && !e.metaKey && !e.ctrlKey && !e.altKey && !e.shiftKey && !e.repeat;
      if (isBareKeyN) {
        e.preventDefault();
        setPreviewExpanded(false);
        setRightTab("ai");
        setQuickNoteOpen(true);
        return;
      }
      if (project && !previewExpanded && !timelineFolded && !dragOp && e.shiftKey &&
          !e.metaKey && !e.ctrlKey && !e.altKey && e.key.toLowerCase() === "z") {
        e.preventDefault();
        fitTimeline();
        return;
      }
      if (zoomSlider) return;
      if (e.key === "Escape") {
        setSelection(null);
        return;
      }
      if (e.key.toLowerCase() === "f" && !e.metaKey && !e.ctrlKey && !e.altKey && !e.repeat) {
        e.preventDefault();
        setPreviewExpanded((v) => !v);
        return;
      }
      if (previewExpanded && !["Space", "ArrowLeft", "ArrowRight", "KeyC", "KeyN"].includes(e.code)) return;
      if (
        (e.metaKey || e.ctrlKey) &&
        ((e.shiftKey && e.key.toLowerCase() === "z") || (!e.shiftKey && e.key.toLowerCase() === "y"))
      ) {
        e.preventDefault();
        handleRedo();
        return;
      }
      if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === "z" && !e.shiftKey) {
        e.preventDefault();
        handleUndo();
        return;
      }
      if (e.code === "Space") {
        e.preventDefault();
        togglePlayback();
        return;
      }
      if (e.key === "ArrowLeft") {
        e.preventDefault();
        seekToTimelineMs(playheadMsRef.current - computeKeyboardStepMs(project?.fps || 24, e.shiftKey));
        return;
      }
      if (e.key === "ArrowRight") {
        e.preventDefault();
        seekToTimelineMs(playheadMsRef.current + computeKeyboardStepMs(project?.fps || 24, e.shiftKey));
        return;
      }
      if ((e.key === "s" || e.key === "S" || e.key === "b" || e.key === "B") && !e.metaKey && !e.ctrlKey) {
        e.preventDefault();
        handleSplitAtPlayhead();
        return;
      }
      if ((e.key === "m" || e.key === "M") && !e.metaKey && !e.ctrlKey) {
        e.preventDefault();
        handleUpsertMarkerAtPlayhead();
        return;
      }
      if ((e.key === "k" || e.key === "K") && !e.metaKey && !e.ctrlKey) {
        e.preventDefault();
        handleAddGainPointAtPlayhead();
        return;
      }
      if ((e.key === "l" || e.key === "L") && !e.metaKey && !e.ctrlKey) {
        e.preventDefault();
        toggleLoopPlayback();
        return;
      }
      if ((e.key === "[" || e.key.toLowerCase() === "i") && !e.metaKey && !e.ctrlKey) {
        e.preventDefault();
        handleSetLoopIn();
        return;
      }
      if ((e.key === "]" || e.key.toLowerCase() === "o") && !e.metaKey && !e.ctrlKey) {
        e.preventDefault();
        handleSetLoopOut();
        return;
      }
      if ((e.metaKey || e.ctrlKey) && !e.shiftKey && e.key.toLowerCase() === "c") {
        if (selectedClip) {
          setClipboardClip({ kind: "video", clipId: selectedClip.clip_id });
          notifyOk("已复制视频片段");
          e.preventDefault();
        } else if (selectedAudioClip) {
          setClipboardClip({ kind: "audio", clipId: selectedAudioClip.clip_id });
          notifyOk("已复制音频片段");
          e.preventDefault();
        }
        return;
      }
      if ((e.metaKey || e.ctrlKey) && !e.shiftKey && e.key.toLowerCase() === "v" && clipboardClip) {
        e.preventDefault();
        handlePasteClipboard();
        return;
      }
      if ((e.key === "Delete" || e.key === "Backspace") && selectedOverlay) {
        e.preventDefault();
        handleRemoveSelectedOverlay();
        return;
      }
      if ((e.key === "Delete" || e.key === "Backspace") && selectedMarker) {
        e.preventDefault();
        handleRemoveSelectedMarker();
        return;
      }
      if ((e.key === "Delete" || e.key === "Backspace") && selectedAudioClip && !selectedAudioClip.locked) {
        e.preventDefault();
        handleRemoveSelectedAudio();
        return;
      }
      if ((e.key === "Delete" || e.key === "Backspace") && selectedClip && !selectedClip.locked && videoClips.length > 1) {
        e.preventDefault();
        handleRemoveVideoClip(selectedClip.clip_id);
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [
    viewMode,
    Boolean(trim),
    Boolean(dragOp),
    project,
    timelineFolded,
    fitTimeline,
    previewExpanded,
    handleRedo,
    handleUndo,
    togglePlayback,
    seekToTimelineMs,
    handleSplitAtPlayhead,
    handleUpsertMarkerAtPlayhead,
    handleAddGainPointAtPlayhead,
    toggleLoopPlayback,
    handleSetLoopIn,
    handleSetLoopOut,
    selectedOverlay,
    handleRemoveSelectedOverlay,
    selectedMarker,
    handleRemoveSelectedMarker,
    selectedAudioClip,
    handleRemoveSelectedAudio,
    selectedClip,
    videoClips.length,
    clipboardClip,
    handlePasteClipboard,
    handleRemoveVideoClip,
    notifyOk,
  ]);

  async function handleOpenProjectPath(path: string) {
    await runAction(
      "加载工程",
      () => invoke<EditorActionResult>("editor_open_project", { projectPath: path }),
      (res) => {
        setPlayheadMs(0);
        setSelection(null);
        setLoopRange(null);
        setLoopEnabled(false);
        setLightAudioInfo(null);
        applyResult(res, `已打开工程「${res.project.name}」`);
      },
    );
  }

  async function handleAutoCleanCreation() {
    await runAction(
      "智能粗剪向导",
      async () => {
        const picked = await invoke<string[]>("editor_pick_videos");
        if (picked.length === 0) return null;
        const opened =
          picked.length === 1
            ? await invoke<EditorActionResult>("editor_open_video", { videoPath: picked[0] })
            : await invoke<EditorActionResult>("editor_open_videos", {
                videoPaths: picked,
                name: null,
              });
        return invoke<EditorActionResult>("editor_analyze_media", { autoDraft: true }).catch(
          () => opened,
        );
      },
      (res) => {
        if (!res) return;
        setPlayheadMs(0);
        setSelection(null);
        setRightTab("ai");
        applyResult(res, `已加载并完成去废片质检「${res.project.name}」`);
      },
    );
  }

  function returnToHomeHub() {
    videoRef.current?.pause();
    setIsPlaying(false);
    syncAudioPool(playheadMsRef.current, false);
    setViewMode("home");
    void refreshProjects();
  }

  async function handleOpenVideoPath(path: string) {
    await runAction(
      "加载视频",
      () => invoke<EditorActionResult>("editor_open_video", { videoPath: path }),
      (res) => {
        setPlayheadMs(0);
        setSelection(null);
        setLoopRange(null);
        setLoopEnabled(false);
        setLightAudioInfo(null);
        applyResult(res, `已加载视频「${res.project.name}」（原片留原地，不上传）`);
      },
    );
  }

  async function handlePickVideo() {
    await runAction(
      "选择视频",
      () => invoke<string[]>("editor_pick_videos"),
      (picked) => {
        if (picked.length === 1) {
          void handleOpenVideoPath(picked[0]);
        } else if (picked.length > 1) {
          void runAction(
            "加载多片段工程",
            () => invoke<EditorActionResult>("editor_open_videos", { videoPaths: picked, name: null }),
            (res) => {
              setPlayheadMs(0);
              setSelection(null);
              setLightAudioInfo(null);
              applyResult(res, `已导入 ${picked.length} 段视频工程「${res.project.name}」（原片留原地，不上传）`);
            },
          );
        }
      },
    );
  }

  async function handleAppendVideos() {
    if (!project) return;
    await runAction(
      "追加视频片段",
      () => invoke<string[]>("editor_pick_videos"),
      (picked) => {
        if (picked.length === 0) return;
        void runAction(
          "追加片段",
          () => invoke<EditorActionResult>("editor_append_videos", { videoPaths: picked }),
          (res) => {
            const totalClips =
              res.project.tracks.find((t) => t.kind === "video")?.clips.length ?? 0;
            applyResult(res, `已追加 ${picked.length} 个视频片段，共 ${totalClips} 段`);
          },
        );
      },
    );
  }

  async function handlePickProject() {
    await runAction(
      "选择工程",
      () => invoke<string | null>("editor_pick_file", { kind: "project" }),
      (picked) => {
        if (picked) {
          void runAction(
            "加载工程",
            () => invoke<EditorActionResult>("editor_open_project", { projectPath: picked }),
            (res) => {
              setPlayheadMs(0);
              setSelection(null);
              applyResult(res, `已打开工程「${res.project.name}」`);
            },
          );
        }
      },
    );
  }

  async function handleAutoSubtitles() {
    if (!project) return;
    const glossaryTerms = glossaryInput
      .split(/[,，\s]+/)
      .map((s) => s.trim())
      .filter(Boolean);
    await runAction(
      "自动生成台词字幕",
      () =>
        invoke<EditorActionResult>("editor_auto_subtitles", {
          draftsPath: null,
          glossaryTerms,
          enableVad: true,
          replace: true,
        }),
      (res) => {
        const vadCount = Number(res.data.vad_aligned_count || 0);
        const typos = Number(res.data.typo_candidates || 0);
        applyResult(
          res,
          `已自动生成 ${res.project.subtitles.length} 句台词字幕（VAD 对齐 ${vadCount} 句）${typos > 0 ? `，标出 ${typos} 处疑似错字` : ""}`,
        );
      },
    );
  }

  async function handlePickSrt() {
    if (!project) return;
    await runAction(
      "选择字幕",
      () => invoke<string | null>("editor_pick_file", { kind: "srt" }),
      (picked) => {
        if (!picked) return;
        const glossaryTerms = glossaryInput
          .split(/[,，\s]+/)
          .map((s) => s.trim())
          .filter(Boolean);
        void runAction(
          "导入字幕",
          () => invoke<EditorActionResult>("editor_import_srt", { srtPath: picked, glossaryTerms }),
          (res) => {
            const typos = Number(res.data.typo_candidates || 0);
            applyResult(
              res,
              `已导入 ${res.project.subtitles.length} 句字幕${typos > 0 ? `，标出 ${typos} 处疑似错字` : ""}`,
            );
          },
        );
      },
    );
  }

  async function saveScript(context: ScriptContext, packCode: string | null) {
    if (!project || busyTask) throw Error("请稍后再操作");
    const result = await invoke<EditorActionResult>("editor_apply_script", {
      context, packCode, projectId: project.project_id, expectedRevision: project.revision,
    });
    if (currentEditor.current.project?.project_id !== project.project_id) return;
    applyResult(
      result,
      localCodexEnabled
        ? "已应用 Codex 剧本分析，一键精剪和配乐已更新依据 · ⌘Z 撤销"
        : "已应用剧本分析，一键精剪和配乐已更新依据 · ⌘Z 撤销",
    );
  }

  function savePackaging(packaging: Packaging, platformSafeZone: string) {
    void runAction(
      "应用工程样式",
      () => invoke<EditorActionResult>("editor_set_packaging", { packaging, platformSafeZone }),
      (res) => applyResult(res, "已更新工程主题与字幕样式"),
    );
  }

  function startWithStyle(choice: StyleChoice) {
    void runAction(
      "使用样式新建工程",
      async () => {
        const videos = await invoke<string[]>("editor_pick_videos");
        if (!videos.length) return null;
        return invoke<EditorActionResult>("editor_open_videos", {
          videoPaths: videos, name: null, initialPackaging: choice.packaging,
        });
      },
      (res) => {
        if (!res) return;
        setPlayheadMs(0);
        setSelection(null);
        setLoopRange(null);
        setLoopEnabled(false);
        setLightAudioInfo(null);
        setLeftTab("overlay");
        setLibraryItem({ id: res.project.project_id, item: choice.item });
        applyResult(res, "主题已应用，可在左侧修改包装文案并添加到时间轴");
      },
    );
  }

  function saveOverlay(item: OverlayItem) {
    const before = new Set(project?.overlays.map((o) => o.overlay_id));
    void runAction(
      "保存包装",
      () => invoke<EditorActionResult>("editor_upsert_overlay", { item }),
      (res) => {
        const added = res.project.overlays.find((o) => !before.has(o.overlay_id));
        applyResult(res, (added ? "已添加" : "已更新") + "包装「" + item.text + "」");
        if (added) {
          setSelection({ kind: "overlay", id: added.overlay_id });
          setRightTab("inspector");
          seekToTimelineMs(Math.min(added.end_ms - 1, added.start_ms + 350));
        }
      },
    );
  }

  async function handleSaveSubtitle(cueId: string, nextText: string, role?: string) {
    const trimmed = nextText.trim();
    if (!trimmed) {
      notifyError("字幕文本不能为空");
      return;
    }
    await runAction(
      "保存字幕",
      () => invoke<EditorActionResult>("editor_replace_subtitle", { cueId, newText: trimmed, role: role ?? null }),
      (res) => applyResult(res, `已更新字幕「${trimmed}」`),
    );
  }

  async function copySnippet(id: string, content: string) {
    try {
      await navigator.clipboard.writeText(content);
      setCopiedId(id);
      window.setTimeout(() => setCopiedId(""), 1800);
    } catch {
      notifyError("复制失败，请手动选中文本复制");
    }
  }

  async function handleToggleAgentBridge(nextEnabled: boolean) {
    if (bridgeBusy) return;
    setBridgeBusy(true);
    setBridgeMsg("");
    try {
      const res = await invoke<{
        bridge_enabled: boolean;
        ipc_port: number;
      }>("editor_set_agent_bridge", { enabled: nextEnabled });
      setBootstrap((prev) =>
        prev
          ? {
              ...prev,
              agent_bridge_enabled: res.bridge_enabled,
              ipc_port: res.ipc_port,
            }
          : prev,
      );
      setBridgeMsg(
        res.bridge_enabled
          ? `已开启本机联动（127.0.0.1:${res.ipc_port}），huimeng edit 可实时同步`
          : "已关闭本机联动并吊销本地会话令牌",
      );
    } catch (err) {
      setBridgeMsg(publicErr(err, "切换本机联动状态失败"));
    } finally {
      setBridgeBusy(false);
    }
  }

  async function installAgent(target: string) {
    setInstallFeedback("");
    try {
      const res = await invoke<AgentSetupResult>("editor_install_agent_skill", { target });
      const item = res.targets[0];
      setInstallFeedback(
        `已为 ${target} 写入 SKILL.md（${item?.skill_path || ""}）${item?.mcp_config_updated ? " 并更新 MCP 配置" : "（MCP 条目已存在或按下方模板确认）"}`,
      );
    } catch (err) {
      setInstallFeedback(publicErr(err, `安装 ${target} 失败`));
    }
  }

  function scrubAtPointer(e: ReactPointerEvent<HTMLElement>) {
    if (!project || totalDurationMs <= 0 || !tlCanvasRef.current) return;
    const rect = tlCanvasRef.current.getBoundingClientRect();
    const frac = Math.max(0, Math.min(1, (e.clientX - rect.left) / Math.max(1, trackCanvasWidth)));
    seekToTimelineMs(Math.round(frac * totalDurationMs));
  }

  function startTimelineScrub(e: ReactPointerEvent<HTMLElement>) {
    if (!project || totalDurationMs <= 0) return;
    e.preventDefault();
    e.currentTarget.setPointerCapture(e.pointerId);
    scrubAtPointer(e);
  }

  function moveTimelineScrub(e: ReactPointerEvent<HTMLElement>) {
    if (!e.currentTarget.hasPointerCapture(e.pointerId)) return;
    scrubAtPointer(e);
  }

  const selectOverlay = (ov: OverlayItem, seek = true) => {
    setSelection({ kind: "overlay", id: ov.overlay_id });
    setRightTab("inspector");
    if (seek) seekToTimelineMs(Math.min(ov.end_ms - 1, ov.start_ms + 350));
  };

  const selectSubtitle = (cue: SubtitleCue, seek = true) => {
    setSelection({ kind: "subtitle", id: cue.cue_id });
    setRightTab("inspector");
    if (seek) seekToTimelineMs(cue.start_ms);
  };

  const selectClip = useCallback((clip: TrackClip, seek = true) => {
    setSelection({ kind: "clip", id: clip.clip_id });
    setRightTab("inspector");
    if (seek) seekToTimelineMs(clip.start_ms);
  }, [seekToTimelineMs]);

  const selectAudioClip = (clip: AudioClip, seek = true) => {
    setSelection({ kind: "audio", id: clip.clip_id });
    setRightTab("inspector");
    if (seek) seekToTimelineMs(clip.start_ms);
  };

  const previewAudioClip = (clip: AudioClip) => {
    if (!bootstrap) return;
    setToast((prev) => prev?.retry === "试听" ? null : prev);
    if (previewAudioRef.current) {
      previewAudioRef.current.pause();
      previewAudioRef.current = null;
    }
    const url = buildMediaUrl(bootstrap.media_base_url, bootstrap.media_token, clip.path);
    const el = new Audio(url);
    const trackGain =
      clip.track_id === "a3"
        ? effectiveMix.bgm_volume
        : clip.track_id === "a2"
          ? effectiveMix.dub_volume
          : (project?.audio_tracks?.find((t) => t.track_id === clip.track_id)?.volume ?? 1);
    el.playbackRate = Math.max(0.25, Math.min(4, clip.speed || 1));
    el.currentTime = clip.source_in_ms / 1000;
    const follow = () => {
      if (el !== previewAudioRef.current || el.paused) return;
      const t = Math.max(0, (el.currentTime * 1000 - clip.source_in_ms) / el.playbackRate);
      if (t >= clip.duration_ms) {
        el.pause();
        return;
      }
      const weight = clip.track_id === "a3" ? autoLevel(ducking, clip.start_ms + t) : 1;
      el.volume = Math.min(1, Math.max(0, clip.volume * trackGain * evalGainEnvelope(clip, t) * weight));
      requestAnimationFrame(follow);
    };
    el.volume = 0;
    el.addEventListener("playing", follow, { once: true });
    previewAudioRef.current = el;
    void el.play().catch((err) => {
      if (previewAudioRef.current === el) {
        setToast({ kind: "error", text: playbackError(err, "试听"), retry: "试听" });
      }
    });
  };

  async function applyAudioMix(patch: Partial<AudioMixSettings>) {
    if (!project) return;
    const next = { ...effectiveMix, ...patch };
    setMixDraft(next);
    await runAction(
      "更新混音参数",
      () => invoke<EditorActionResult>("editor_update_audio_mix", { params: patch }),
      (res) => applyResult(res, "多轨混音参数已生效"),
    );
    setMixDraft(null);
  }

  async function handleImportMusic() {
    if (!project || busyTask) return;
    await runAction(
      "导入本地配乐",
      async () => {
        const picked = await invoke<string | null>("editor_pick_audio");
        if (!picked) return null;
        return invoke<EditorActionResult>("editor_add_audio_clip", {
          params: { track_id: "a3", path: picked, start_ms: 0 },
        });
      },
      (res) => {
        if (res) applyResult(res, "已将本地配乐添加到 A3 轨");
      },
    );
  }

  function arrangeMusic() {
    if (!project || !music.plan || busyTask) return;
    cancelPlayback();
    void runAction("匹配剧情配乐", () =>
      invoke<EditorActionResult>("editor_arrange_music", {
        projectId: project.project_id, expectedRevision: project.revision, paths: music.paths,
        musicDensity: effectiveMix.music_density ?? epScoreDensity,
      }), (res) => {
        setSelection(null);
        applyResult(res, "已根据剧情与人物情绪排布 A3 · ⌘Z 可撤销");
      });
  }

  async function handleRunAutomix(apply: boolean) {
    if (!project || bgmClips.length === 0 || busyTask) return;
    const params: Record<string, unknown> = {
      profile: automixProfile,
      duck_db: automixDuckDb,
      apply,
    };
    if (automixUsePlayheadImpact) {
      params.impact_ms = Math.round(playheadMs);
    }
    await runAction(
      apply ? "生成并应用智能自动混音" : "生成智能自动混音草案",
      () => invoke<EditorActionResult>("editor_audio_automix", { params }),
      (res) => {
        if (!apply) setRightTab("ai");
        const count = Array.isArray(res.data.updated_clips) ? res.data.updated_clips.length : 0;
        const speechN = Number(res.data.speech_spans_count || 0);
        applyResult(
          res,
          apply
            ? `已为 ${count} 条 BGM 生成避让 ${speechN} 段人声的包络曲线`
            : `已提交智能自动混音待审草案（覆盖 ${count} 条 BGM）`,
        );
      },
    );
  }

  async function handleAnalyzeRhythm() {
    if (!project || busyTask) return;
    await runAction(
      "检测节拍",
      () => invoke<EditorActionResult>("editor_analyze_rhythm", { params: { source: "auto" } }),
      (res) => {
        const count = res.project.last_rhythm?.beats_ms.length ?? 0;
        applyResult(res, count ? `已检测到 ${count} 个节拍` : "未检测到节拍，请检查音频。");
      },
    );
  }

  async function handlePlanRhythm(mode: "markers" | "beat_cuts", apply: boolean) {
    if (!project || busyTask) return;
    await runAction(
      mode === "markers" ? "写入节拍标记" : "生成卡点草案",
      () =>
        invoke<EditorActionResult>("editor_plan_rhythm", {
          params: { mode, pace: rhythmPace === "auto" ? suggestedPace : rhythmPace, max_markers: 48, apply },
        }),
      (res) => {
        if (mode === "markers" && apply) {
          setMarkerTrackOpen(true);
        }
        if (!apply) {
          setRightTab("ai");
        }
        const splits = Number(res.data.split_count || 0);
        const markers = Number(res.data.marker_count || 0);
        applyResult(
          res,
          apply
            ? `已写入 ${markers} 个节拍标记`
            : splits > 0
              ? `已生成卡点草案，建议在 ${splits} 处切分。确认后生效。`
              : `没有合适的切点，已生成包含 ${markers} 个节拍标记的草案。确认后生效。`,
        );
      },
    );
  }

  async function handleSaveScoreConfig(e: React.FormEvent) {
    e.preventDefault();
    try {
      const payload: Record<string, unknown> = {
        provider: cfgScoreProvider,
        ark_base_url: cfgArkUrl,
        ark_model: cfgArkModel,
      };
      if (cfgArkKey.trim()) payload.ark_api_key = cfgArkKey.trim();
      const updated = await invoke<ScoringStatusReport>("editor_save_score_config", {
        params: payload,
      });
      setScoreStatus(updated);
      setCfgArkKey("");
      setShowScoreConfig(false);
      await refreshScoreStatus();
      notifyOk("云端配乐配置已私密保存至本地");
    } catch (err) {
      notifyError(publicErr(err, "保存配乐配置失败"));
    }
  }

  async function handleBuildCueSheet() {
    if (!project || busyTask) return;
    const hasSel = Boolean(loopRange && loopRange.endMs - loopRange.startMs >= 5000);
    const params: Record<string, unknown> = {
      mood: scoreMood.trim() || undefined,
      profile: scoreProfileId,
      start_ms: hasSel ? Math.round(loopRange!.startMs) : Math.round(playheadMs),
      duration_s: hasSel
        ? Math.min(120, Math.max(5, Math.round((loopRange!.endMs - loopRange!.startMs) / 1000)))
        : scoreDurationS,
    };
    if (hasSel) params.end_ms = Math.round(loopRange!.endMs);
    await runAction(
      "生成剧情 Cue-Sheet 配乐提示词",
      () => invoke<EditorActionResult>("editor_score_cue_sheet", { params }),
      (res) => {
        const text = String(res.data.prompt_text || "");
        const cues = Number(res.data.cue_count || 0);
        const pName = String(res.data.profile_name || "");
        if (text) setScorePrompt(text);
        notifyOk(`已按「${pName || "剧集情绪"}」生成 ${cues} 段分镜配乐提示词`);
      },
    );
  }

  async function handlePlanEpisodeScore() {
    if (!project || busyTask) return;
    await runAction(
      "规划整集云端配乐",
      () =>
        invoke<EditorActionResult>("editor_score_auto_plan", {
          params: {
            max_cues: epScoreMaxCues,
            target_duration_s: 28,
            reuse_mode: epScoreReuseMode,
            music_density: effectiveMix.music_density ?? epScoreDensity,
            persist: true,
          },
        }),
      (res) => {
        const data = res.data as unknown as typeof epScorePlan;
        setEpScorePlan(data);
        const defaults: Record<string, boolean> = {};
        for (const cue of data?.cues || []) {
          if (cue.job_id) defaults[cue.job_id] = true;
        }
        setEpScoreSelected(defaults);
        if (res.project?.score_plan?.cues?.length) {
          applyResult(res, `已规划并落盘 ${data?.add_cue_count ?? 0} 段配乐与 ${data?.silence_cue_count ?? 0} 段留白`);
        } else {
          setToast({ kind: "ok", text: `已规划 ${data?.add_cue_count ?? 0} 段配乐与 ${data?.silence_cue_count ?? 0} 段留白` });
        }
      },
    );
  }

  async function handleRunEpisodeScoreBatch() {
    if (!project || !epScorePlan || busyTask) return;
    const chosen = epScorePlan.cues.filter(
      (cue) => cue.action === "silence" || !cue.job_id || epScoreSelected[cue.job_id] !== false,
    );
    const activeAdd = chosen.filter((cue) => cue.action === "add" || cue.action === "replace");
    if (!activeAdd.length) {
      notifyError("请至少勾选 1 段需要生成的配乐");
      return;
    }
    const needCloud = activeAdd.some(
      (c) => !c.already_done && !c.reused_audio_path && c.reuse_cue_index == null && c.reuse_source !== "unavailable",
    );
    const maxCap = needCloud
      ? Math.max(
          1,
          Math.ceil(activeAdd.reduce((sum, c) => sum + (c.max_credits || c.duration_s || 25), 0) * 10) / 10,
        )
      : undefined;
    await runAction(
      needCloud ? "生成整集云端配乐" : "复用并落轨整集配乐",
      () =>
        invoke<EditorActionResult>("editor_score_batch", {
          params: {
            batch_id: epScorePlan.batch_id,
            provider: epScorePlan.provider,
            reuse_mode: epScoreReuseMode,
            cues: chosen,
            ...(maxCap ? { max_credits: maxCap } : {}),
            replace_a3: true,
          },
        }),
      (res) => {
        void refreshScoreStatus();
        const succ = Number(res.data.succeeded ?? 0);
        const hits = Number(res.data.idempotent_hits ?? 0);
        const fail = Number(res.data.failed ?? 0);
        applyResult(
          res,
          `整集配乐完成：成功 ${succ} 段（复用 ${hits} 段${fail ? `，失败 ${fail} 段` : ""}）`,
        );
      },
    );
  }

  async function handleSubmitScoring() {
    if (!project || !scorePrompt.trim() || busyTask) return;
    const hasSel = Boolean(loopRange && loopRange.endMs - loopRange.startMs >= 5000);
    const maxSec = scoreStatus?.active_provider === "huimeng_cloud"
      ? (scoreStatus.huimeng_cloud?.max_seconds || 30)
      : 120;
    await runAction(
      scoreStatus?.active_provider === "huimeng_cloud"
        ? "提交慧梦云端配乐"
        : "提交 Seed Audio 1.5 云端配乐",
      () =>
        invoke<EditorActionResult>("editor_score_submit", {
          params: {
            prompt: scorePrompt.trim(),
            start_ms: hasSel ? Math.round(loopRange!.startMs) : Math.round(playheadMs),
            duration_s: hasSel
              ? Math.min(
                  maxSec,
                  Math.max(5, Math.round((loopRange!.endMs - loopRange!.startMs) / 1000)),
                )
              : Math.min(maxSec, scoreDurationS),
            auto_import: scoreAutoImport,
          },
        }),
      (res) => {
        void refreshScoreStatus();
        const hit = Boolean(res.data.idempotent_hit);
        const receipt = (res.data.receipt || null) as ScoringJobReceipt | null;
        if (receipt?.status === "done") {
          applyResult(
            res,
            hit
              ? "命中本地幂等回执，已复用已生成配乐"
              : receipt.imported_clip_id
                ? "云端配乐已生成并自动导入 A3 轨"
                : "云端配乐已生成（可在下方回执一键导入 A3 轨）",
          );
        } else {
          setProject(res.project);
          notifyError(receipt?.message || `配乐任务状态：${receipt?.status || "unknown"}`);
        }
      },
    );
  }

  async function handleImportScoringJob(jobId: string, replaceOverlap = false) {
    if (!project || busyTask) return;
    await runAction(
      replaceOverlap ? "切换采纳云端配乐 Take" : "导入云端配乐至 A3 轨",
      () =>
        invoke<EditorActionResult>("editor_score_import", {
          params: {
            job_id: jobId,
            track_id: "a3",
            start_ms: Math.round(playheadMs),
            replace_overlap: replaceOverlap,
          },
        }),
      (res) => {
        void refreshScoreStatus();
        applyResult(
          res,
          replaceOverlap
            ? `已静音旧重迭配乐并切入新 Take（可 ⌘Z 对比撤销）`
            : `已将配乐导入 A3 轨（${formatClock(playheadMs)}）`,
        );
      },
    );
  }

  async function handleRunSeparation(dryRun: boolean) {
    if (!project || busyTask) return;
    const hasSel = Boolean(loopRange && loopRange.endMs - loopRange.startMs >= 1000);
    const params: Record<string, unknown> = {
      mute_original: !hasSel && sepMuteOriginal,
      dry_run: dryRun,
    };
    if (hasSel) {
      params.start_ms = Math.round(loopRange!.startMs);
      params.end_ms = Math.round(loopRange!.endMs);
    }
    await runAction(
      dryRun ? "预览云端音频分轨切片计划" : "提交 Seed Audio 1.5 云端音频分离",
      () => invoke<EditorActionResult>("editor_score_separate", { params }),
      (res) => {
        if (dryRun) {
          const cnt = Number(res.data.chunk_count || 0);
          const rawChunks = Array.isArray(res.data.chunks)
            ? (res.data.chunks as Array<{ index: number; start_ms: number; end_ms: number }>)
            : [];
          setSepDryPlan({ chunk_count: cnt, chunks: rawChunks });
          notifyOk(`免费预览：整段将自动切分为 ${cnt} 片（每片 ≤60 秒）并带原话锚点`);
        } else {
          setSepDryPlan(null);
          const files = res.data.separated_files;
          setSeparationFile(Array.isArray(files) ? files[0] ?? null : null);
          applyResult(res, res.data.mute_original
            ? "已用分离的人声和音效替换原声，可撤销"
            : "分离文件已保存，原声和时间轴保持不变");
        }
      },
    );
  }

  async function handleRunLocalSeparation() {
    if (!project || busyTask) return;
    const hasSel = Boolean(loopRange && loopRange.endMs - loopRange.startMs >= 1000);
    const params: Record<string, unknown> = {
      mute_original: !hasSel && sepMuteOriginal,
      apply_to_score_plan: !hasSel && localSepBackfillBed,
    };
    if (hasSel) {
      params.start_ms = Math.round(loopRange!.startMs);
      params.end_ms = Math.round(loopRange!.endMs);
    }
    await runAction(
      "本地免费分离音频",
      () => invoke<EditorActionResult>("editor_score_separate_local", { params }),
      (res) => {
        const bedPath = typeof res.data.bed_no_bgm_path === "string" ? res.data.bed_no_bgm_path : null;
        if (bedPath) setSeparationFile(bedPath);
        const backfilled = Number(res.data.backfilled_cue_count || 0);
        const note = res.data.mute_original
          ? `已用本地分离的人声和音效替换原声${backfilled > 0 ? `，并回填 ${backfilled} 段底床` : ""}（可撤销）`
          : backfilled > 0
            ? `本地分离完成，已回填 ${backfilled} 段换乐底床（原声保留）`
            : "本地分离完成，四轨 WAV 已保存（原声保留）";
        applyResult(res, note);
      },
    );
  }

  async function handleExportStems() {
    if (!project || busyTask) return;
    await runAction(
      "导出多轨分轨打包 ZIP",
      () =>
        invoke<EditorActionResult>("editor_export_stems", {
          params: {
            format: stemsFormat,
            apply_ducking: stemsApplyDucking,
            include_subtitles: stemsIncludeSubtitles,
            target_lufs: targetLufs,
          },
        }),
      (res) => {
        const rep = res.project.last_stems_export;
        applyResult(
          res,
          rep
            ? `已导出多轨分轨包（${rep.stem_count} 个文件 · ${formatBytes(rep.total_size_bytes)}）`
            : "多轨分轨包已导出",
        );
      },
    );
  }

  async function handleExportClipsZip() {
    if (!project || busyTask) return;
    await runAction(
      "导出分镜子视频打包 ZIP",
      () =>
        invoke<EditorActionResult>("editor_export_clips_zip", {
          params: {
            include_audio: clipsZipIncludeAudio,
          },
        }),
      (res) => {
        const rep = res.project.last_clips_zip_export;
        applyResult(
          res,
          rep
            ? `已导出 ${rep.clip_count} 个独立分镜 MP4 至 ZIP（${formatBytes(rep.total_size_bytes)}）`
            : "分镜子视频包已导出",
        );
      },
    );
  }

  const activeOverlays = useMemo(
    () => (project?.overlays || []).filter((o) => playheadMs >= o.start_ms && playheadMs < o.end_ms),
    [project, playheadMs],
  );

  const activeSubtitles = useMemo(
    () =>
      (project?.subtitles || []).filter((s) => playheadMs >= s.start_ms && playheadMs < s.end_ms),
    [project, playheadMs],
  );

  const pendingDrafts = useMemo(() => {
    const drafts = (project?.pending_drafts || []).filter((d) => d.status === "pending");
    return [...drafts.filter(smartPlan).reverse(), ...drafts.filter(d => !smartPlan(d))];
  }, [project]);

  const activePreviewDraft = useMemo(
    () => pendingDrafts.find((d) => d.draft_id === (pinnedDraftId || hoveredDraftId)) ?? null,
    [pendingDrafts, pinnedDraftId, hoveredDraftId],
  );
  const introPreview = activePreviewDraft && activePreviewDraft.base_revision === project?.revision
    ? [
        ...(smartPlan(activePreviewDraft)?.intro_cards ?? []),
        ...(smartPlan(activePreviewDraft)?.scene_cards ?? []),
      ]
    : [];

  useEffect(() => {
    if (pinnedDraftId && !pendingDrafts.some((d) => d.draft_id === pinnedDraftId)) {
      setPinnedDraftId(null);
    }
    if (hoveredDraftId && !pendingDrafts.some((d) => d.draft_id === hoveredDraftId)) {
      setHoveredDraftId(null);
    }
  }, [pendingDrafts, pinnedDraftId, hoveredDraftId]);

  // A2 只承载工程已有的片段或正在预览的新增片段。轨头和轨道使用同一份列表。
  const audioLanes = useMemo(() => {
    const previewA2 = activePreviewDraft?.ops.some((op) => op.op === "add_audio_clip" && op.track_id === "a2");
    const lanes = [{ id: "a3", clips: bgmClips }];
    if (dubClips.length || previewA2) lanes.unshift({ id: "a2", clips: dubClips });
    return lanes;
  }, [activePreviewDraft, dubClips, bgmClips]);

  const showMarkerLane = useMemo(
    () =>
      markerTrackOpen ||
      (project?.markers?.length ?? 0) > 0 ||
      Boolean(activePreviewDraft?.ops.some((op) => op.op === "upsert_marker")),
    [markerTrackOpen, project?.markers, activePreviewDraft],
  );

  const typoCount = useMemo(
    () => (project?.subtitles || []).filter((c) => Boolean(c.typo_hint)).length,
    [project],
  );

  const safeWasteCount = useMemo(
    () => (project?.findings || []).filter((f) => f.safe_to_trim && !f.in_speech).length,
    [project],
  );

  const protectedCount = useMemo(
    () => (project?.findings || []).filter((f) => f.in_speech).length,
    [project],
  );

  const scriptEntry = project && <ScriptPanel key={"script:" + project.project_id} project={project}
    pause={cancelPlayback} busy={!!busyTask} save={saveScript} />;
  const showEffectiveGrid = showNineGrid || hoveringGrid;
  const playheadLeftPx = totalDurationMs
    ? Math.max(0, Math.min(trackCanvasWidth, (playheadMs / totalDurationMs) * trackCanvasWidth))
    : 0;

  const handleOffset = Math.max(-playheadLeftPx, Math.min(-6, trackCanvasWidth - playheadLeftPx - 13));
  useTimelineFollow(tlScrollRef, scaleWidth, playheadLeftPx,
    viewMode === "studio" && totalDurationMs > 0 && !previewExpanded && !timelineFolded && !dragOp && !trim,
    tlZoom, setTlZoom);

  return (
    <>
      {viewMode === "home" ? (
        <Suspense fallback={<div role="status">正在打开工作台…</div>}><ProjectHub
          locale={bootstrap?.locale || "zh-CN"}
          mediaBaseUrl={bootstrap?.media_base_url || ""}
          mediaToken={bootstrap?.media_token || ""}
          ipcPort={bootstrap?.ipc_port}
          agentBridgeEnabled={bootstrap?.agent_bridge_enabled !== false}
          encoderName={bootstrap?.doctor.encoder}
          busyTask={busyTask}
          projects={projects}
          recentVideos={bootstrap?.recent_videos || []}
          activeProjectPath={projectPath}
          activeProjectName={project?.name}
          onRefreshProjects={refreshProjects}
          onStartCreation={() => void handlePickVideo()}
          onStartWithStyle={startWithStyle}
          onAutoCleanCreation={() => void handleAutoCleanCreation()}
          onResumeStudio={() => setViewMode("studio")}
          onOpenProjectPath={(p) => void handleOpenProjectPath(p)}
          onOpenProjectPicker={() => void handlePickProject()}
          onOpenArchiveVideo={(p) => void handleOpenVideoPath(p)}
          onOpenAgentModal={() => agentDialogRef.current?.showModal()}
          onCloudPullComplete={(result: CloudPullResult) => {
            setPlayheadMs(0);
            setSelection(null);
            setLoopRange(null);
            setLoopEnabled(false);
            setLightAudioInfo(null);
            applyResult(
              result.opened as EditorActionResult,
              formatPullSuccessToast(result),
            );
          }}
          onCloudAuthChange={() => void refreshScoreStatus()}
          onProjectsUpdated={setProjects}
          onNotifyOk={notifyOk}
          onNotifyError={notifyError}
        /></Suspense>
      ) : (
        <div className={"hm-editor-shell" + (previewExpanded ? " is-expanded" : "") +
          (timelineFolded ? " is-folded" : "")}>
          <header className={project ? "hm-topbar has-polish" : "hm-topbar"}>
            <div className="hm-topbar-left">
              <button type="button" className="hm-studio-home" onClick={returnToHomeHub}
                title="返回首页，保留当前工程" aria-label="返回首页">
                <Icon name="back" size={15} />
                <img src={logo} alt="" className="hm-brand-logo" />
                <span className="hm-brand-title">慧梦剪辑</span>
              </button>
              {project && <>
                <span className="hm-divider" aria-hidden="true" />
                <span className="hm-project-name" title={projectPath || project.name}>{project.name}</span>
                {project.cloud_binding && (
                  <div className="hm-popover-anchor" onPointerDown={(e) => e.stopPropagation()}>
                    <button
                      type="button"
                      className="hm-btn hm-btn-sm"
                      disabled={Boolean(busyTask)}
                      aria-expanded={syncMenuOpen}
                      aria-haspopup="menu"
                      title={`云端工程：${project.cloud_binding.project_title}`}
                      onClick={() => {
                        setMixPopoverOpen(false);
                        setExportMenuOpen(false);
                        setSyncMenuOpen((v) => !v);
                      }}
                    >
                      <Icon name="replay" size={13} />
                      {cloudEpisodeBadge ? `${cloudEpisodeBadge} · ` : ""}同步本集
                      <Icon name="down" size={12} />
                    </button>
                    {syncMenuOpen && (
                      <div className="hm-topbar-menu" role="menu" aria-label="云端分集同步">
                        <button
                          type="button"
                          role="menuitem"
                          className="hm-menu-item is-primary"
                          onClick={() => void handleSyncCloudEpisode(false)}
                        >
                          <span>增量同步素材与配乐</span>
                          <small>保留本地修剪与锁段</small>
                        </button>
                        <button
                          type="button"
                          role="menuitem"
                          className="hm-menu-item"
                          onClick={() => void handleSyncCloudEpisode(true)}
                        >
                          <span>同步并刷新台词字幕</span>
                          <small>拉取云端最新字幕</small>
                        </button>
                        <button
                          type="button"
                          role="menuitem"
                          className="hm-menu-item"
                          onClick={openCloudModal}
                        >
                          <span>切换 / 拉取其他分集</span>
                          <small>打开云端工程列表</small>
                        </button>
                      </div>
                    )}
                  </div>
                )}
                <button type="button" className="hm-icon-btn" onClick={handleUndo}
                  disabled={!project.undo_stack.length || !!busyTask} aria-label="撤销" title="撤销上一步 (⌘Z)">
                  <Icon name="undo" />
                </button>
                <button type="button" className="hm-icon-btn hm-redo-polish" disabled={(!(project.redo_stack?.length) && !redoPolish) || !!busyTask}
                  onClick={handleRedo} aria-label="重做" title="重做 (⇧⌘Z / Ctrl+Y)">
                  <Icon name="undo" />
                </button>
              </>}
            </div>
            <div className="hm-topbar-right">
              <button type="button" className="hm-agent-pill" onClick={() => agentDialogRef.current?.showModal()}
                title="开关本机 huimeng-cli 联动或查看环境诊断">
                <span className={bootstrap?.agent_bridge_enabled && bootstrap?.ipc_port ? "hm-live-dot is-alive" : "hm-live-dot"} aria-hidden="true" />
                Agent 连接器
              </button>
              {project && (
                <button
                  type="button"
                  className="hm-btn hm-btn-sm"
                  title="在当前播放头或选区添加审片批注 (N)"
                  onClick={() => {
                    setPreviewExpanded(false);
                    setRightTab("ai");
                    setQuickNoteOpen(true);
                  }}
                >
                  打标 (N)
                </button>
              )}
              <span className="hm-divider" aria-hidden="true" />
          <div className="hm-polish-group">
            <button type="button" className="hm-btn hm-btn-sm"
              title={vTrack?.locked ? "请先解锁视频主轨" : polishNoticeFor(localCodexEnabled)}
              disabled={!project || !videoClips.length || !!busyTask || vTrack?.locked}
              onClick={() => handleSmartPolish()}>
              <Icon name="magic" size={16} />一键精剪
            </button>
            <button type="button" className="hm-btn hm-btn-sm" title="精剪策略"
              aria-haspopup="dialog" aria-label="设置精剪策略" disabled={!project || !!busyTask || vTrack?.locked}
              onClick={() => { cancelPlayback(); setSpeedSettings(true); }}>
              {speedTitle(speedStrategy)}<Icon name="down" size={13} />
            </button>
          </div>

          <div className="hm-popover-anchor" onPointerDown={(e) => e.stopPropagation()}>
            <button
              type="button"
              className="hm-btn hm-btn-sm"
              disabled={!project}
              aria-expanded={mixPopoverOpen}
              onClick={() => {
                setExportMenuOpen(false);
                setSyncMenuOpen(false);
                setMixPopoverOpen((v) => !v);
              }}
            >
              <Icon name="dub" size={14} />混音
              {(bgmClips.length > 0 || effectiveMix.mute_original_audio || effectiveMix.music_duck !== false) && (
                <span className="hm-live-dot is-alive" aria-hidden="true" />
              )}
            </button>
            {mixPopoverOpen && project && (
              <div className="hm-topbar-popover" role="dialog" aria-label="快速混音设置">
                <label className="hm-mix-row">
                  <span className="hm-mix-head">
                    <span>视频原声</span>
                    <strong>{Math.round(effectiveMix.original_volume * 100)}%</strong>
                  </span>
                  <input type="range" min={0} max={2} step={0.05}
                    disabled={effectiveMix.mute_original_audio}
                    value={effectiveMix.original_volume}
                    onChange={(e) => setMixDraft({ ...effectiveMix, original_volume: Number(e.target.value) })}
                    onPointerUp={() => void applyAudioMix({ original_volume: effectiveMix.original_volume })} />
                </label>
                <label className="hm-mix-row">
                  <span className="hm-mix-head">
                    <span>背景音乐</span>
                    <strong>{Math.round(effectiveMix.bgm_volume * 100)}%</strong>
                  </span>
                  <input type="range" min={0} max={1.5} step={0.02}
                    value={effectiveMix.bgm_volume}
                    onChange={(e) => setMixDraft({ ...effectiveMix, bgm_volume: Number(e.target.value) })}
                    onPointerUp={() => void applyAudioMix({ bgm_volume: effectiveMix.bgm_volume })} />
                </label>
                <AudioFinishControls
                  effectiveMix={effectiveMix}
                  onChange={(patch) => void applyAudioMix(patch)}
                />
                <div className="hm-action-pair">
                  <button type="button" className="hm-btn hm-btn-sm hm-flex-1"
                    disabled={!bgmClips.length || Boolean(busyTask)}
                    onClick={() => void handleRunAutomix(false)}>预览草案</button>
                  <button type="button" className="hm-btn hm-btn-primary hm-btn-sm hm-flex-1"
                    disabled={!bgmClips.length || Boolean(busyTask)}
                    onClick={() => void handleRunAutomix(true)}>自动混音</button>
                </div>
                <DuckControls curve={ducking} mix={effectiveMix} time={playheadMs} busy={!!busyTask} change={applyAudioMix} />
              </div>
            )}
          </div>

          {project && <AvSync key={JSON.stringify([projectPath, project.project_id, project.revision])}
            ref={avSyncRef} project={project} busy={!!busyTask} pause={cancelPlayback} locate={seekToTimelineMs}
            notify={notifyOk} notifyError={notifyError} isCurrent={() => {
              const live = currentEditor.current;
              return live.viewMode === "studio" && live.projectPath === projectPath &&
                live.project?.project_id === project.project_id && live.project.revision === project.revision;
            }} />}

          <div className="hm-popover-anchor" onPointerDown={(e) => e.stopPropagation()}>
            <button
              type="button"
              className="hm-btn hm-btn-sm hm-btn-primary"
              disabled={!project || Boolean(busyTask)}
              aria-expanded={exportMenuOpen}
              aria-haspopup="menu"
              onClick={() => {
                setMixPopoverOpen(false);
                setSyncMenuOpen(false);
                setExportMenuOpen((v) => !v);
              }}
            >
              <Icon name="export" size={15} />导出<Icon name="down" size={12} />
            </button>
            {exportMenuOpen && project && (
              <div className="hm-topbar-menu" role="menu" aria-label="导出选项">
                <button
                  type="button"
                  role="menuitem"
                  className="hm-menu-item is-primary"
                  disabled={Boolean(busyTask)}
                  onClick={() => {
                    setExportMenuOpen(false);
                    void runAction(
                      "导出成片 MP4",
                      () => invoke<EditorActionResult>("editor_render_mp4", { outputPath: null, targetLufs }),
                      (res) => {
                        if (res.project_path === projectPath && res.project.project_id === project?.project_id &&
                          res.project.revision === project?.revision && res.project.last_render?.output_path) {
                          avSyncRef.current?.rendered(res.project.last_render.output_path);
                        }
                        applyResult(res, res.project.last_render?.audit_passed ? "成片已导出" : "成片已导出，请核对响度和时长");
                      },
                    );
                  }}
                >
                  <span>导出成片 MP4</span>
                  <small>{targetLufs} LUFS</small>
                </button>
                <button
                  type="button"
                  role="menuitem"
                  className="hm-menu-item"
                  disabled={Boolean(busyTask)}
                  onClick={() => {
                    setExportMenuOpen(false);
                    void runAction(
                      `${postFinishConfig.targetFps} fps 切点隔离精修导出`,
                      () =>
                        invoke<EditorActionResult>("editor_post_finish", {
                          outputPath: null,
                          targetFps: postFinishConfig.targetFps,
                          denoiseStrength: postFinishConfig.denoiseStrength,
                          interpolateMode: postFinishConfig.interpolateMode,
                          sharpenAmount: postFinishConfig.sharpenAmount,
                          writeVerifiedJson: postFinishConfig.writeVerifiedJson,
                          targetLufs,
                        }),
                      (res) => {
                        const rep = res.data as unknown as VerifiedPostFinishReport;
                        setLastPostFinish(rep);
                        applyResult(
                          res,
                          rep?.passed
                            ? `精修验收通过（${rep.actual_fps} fps · verified.json 已写出）`
                            : "精修已导出，请核对质检项",
                        );
                      },
                    );
                  }}
                >
                  <span>30 fps 切点隔离精修</span>
                  <small>verified.json</small>
                </button>
                <div className="hm-menu-field">
                  <span>目标响度</span>
                  <select value={targetLufs} onChange={(e) => setTargetLufs(Number(e.target.value))}>
                    <option value={-14}>-14 LUFS</option>
                    <option value={-16}>-16 LUFS</option>
                    <option value={-18}>-18 LUFS</option>
                  </select>
                </div>
                <button
                  type="button"
                  role="menuitem"
                  className="hm-menu-item"
                  disabled={Boolean(busyTask)}
                  onClick={() => {
                    setExportMenuOpen(false);
                    void runAction(
                      "导出剪映草稿",
                      () => invoke<EditorActionResult>("editor_export_jianying", { overlayMode: exportMode, writeLocal: true, outDir: null }),
                      (res) => {
                        const live = currentEditor.current;
                        if (!project || live.viewMode !== "studio" || live.projectPath !== projectPath ||
                          live.project?.project_id !== project.project_id || live.project.revision !== project.revision ||
                          res.project_path !== projectPath || res.project.project_id !== project.project_id ||
                          res.project.revision !== project.revision) {
                          notifyError("当前工程已变化，请核对剪映草稿后手动选择成片。");
                          return;
                        }
                        const draft = res.project.last_jianying_export;
                        const watching = draft && avSyncRef.current?.watch(draft);
                        applyResult(res, `已生成剪映草稿「${draft?.draft_name || ""}」` +
                          (watching ? "，同名成片导出后将自动检测。可在「逐镜质检」关闭。" : ""));
                      },
                    );
                  }}
                >
                  <span>导出剪映草稿</span>
                  <small>本地直写</small>
                </button>
                <div className="hm-menu-field">
                  <span>包装方式</span>
                  <select value={exportMode} onChange={(e) => setExportMode(e.target.value)}>
                    <option value="rendered_graphic">图形包装</option>
                    <option value="editable_text">可编辑文字</option>
                  </select>
                </div>
                <div className="hm-menu-sep" />
                <button
                  type="button"
                  role="menuitem"
                  className="hm-menu-item"
                  disabled={Boolean(busyTask)}
                  onClick={() => {
                    setExportMenuOpen(false);
                    void handleExportStems();
                  }}
                >
                  <span>导出音频分轨 ZIP</span>
                </button>
                <button
                  type="button"
                  role="menuitem"
                  className="hm-menu-item"
                  disabled={Boolean(busyTask)}
                  onClick={() => {
                    setExportMenuOpen(false);
                    void handleExportClipsZip();
                  }}
                >
                  <span>导出分镜视频 ZIP</span>
                </button>
                <button
                  type="button"
                  role="menuitem"
                  className="hm-menu-item"
                  onClick={() => {
                    setExportMenuOpen(false);
                    avSyncRef.current?.open();
                  }}
                >
                  <span>逐镜质检与音画校准</span>
                </button>
              </div>
            )}
          </div>
        </div>
      </header>
      <LiveProgressBar
        pointer={livePointer}
        hasPendingExternalUpdate={Boolean(pendingExternalUpdate)}
        pendingRevision={pendingExternalUpdate?.project?.revision ?? null}
        selectedVersionId={selectedLiveVersionId}
        onSelectVersion={(entry) => {
          setSelectedLiveVersionId(entry.version_id);
          if (entry.preview_path) {
            const p = entry.preview_path;
            void invoke<string | null>("editor_register_media_handle", { path: p })
              .then((handle) => {
                if (handle) registerMediaHandles({ [p]: handle });
                setLiveVersionPreview({ entry, path: p });
              })
              .catch(() => notifyError("无法注册版本预览媒体句柄"));
          } else {
            notifyOk(`已切换到版本摘要：${entry.label} · rev ${entry.revision}`);
          }
        }}
        onApplyPendingUpdate={() => {
          if (!pendingExternalUpdate) return;
          registerMediaHandles(pendingExternalUpdate.media_handles);
          if (pendingExternalUpdate.project) {
            setProject(pendingExternalUpdate.project);
            setProjectPath(pendingExternalUpdate.project_path);
            setTargetLufs(pendingExternalUpdate.project.target_lufs);
            setViewMode("studio");
          }
          setPendingExternalUpdate(null);
        }}
        onDismissPendingUpdate={() => setPendingExternalUpdate(null)}
        onClearStaleJob={() => {
          void invoke<LivePointer | null>("editor_clear_stale_job")
            .then((next) => setLivePointer(next))
            .catch(() => {});
        }}
        onJumpFocusHint={(ms) => seekToTimelineMs(ms)}
      />
      {liveVersionPreview && bootstrap && (
        <dialog
          className="hm-cut-preview"
          ref={liveVersionDialogRef}
          aria-labelledby="hm-live-version-preview-title"
          onClose={() => setLiveVersionPreview(null)}
        >
          <header>
            <strong id="hm-live-version-preview-title">
              版本预览：{liveVersionPreview.entry.label} · rev {liveVersionPreview.entry.revision}
            </strong>
            <button
              type="button"
              className="hm-icon-btn"
              aria-label="关闭版本预览"
              onClick={() => liveVersionDialogRef.current?.close()}
            >
              <Icon name="close" />
            </button>
          </header>
          <video
            controls
            playsInline
            preload="auto"
            aria-label="历史版本预览"
            src={buildMediaUrl(bootstrap.media_base_url, bootstrap.media_token, liveVersionPreview.path)}
          />
          <footer>
            <span>{liveVersionPreview.entry.created_at}</span>
            <button type="button" className="hm-btn" onClick={() => liveVersionDialogRef.current?.close()}>
              关闭
            </button>
          </footer>
        </dialog>
      )}
      {cutPreview && bootstrap && <dialog className="hm-cut-preview" ref={previewDialog}
        aria-labelledby="hm-cut-preview-title" onClose={() => setCutPreview(null)}>
        <header>
          <strong id="hm-cut-preview-title">精剪预览</strong>
          <button type="button" className="hm-icon-btn" aria-label="关闭预览" onClick={() => previewDialog.current?.close()}>
            <Icon name="close" />
          </button>
        </header>
        <video controls playsInline preload="auto" aria-label="精剪效果"
          src={buildMediaUrl(bootstrap.media_base_url, bootstrap.media_token, cutPreview.path) +
            "&preview=" + encodeURIComponent(cutPreview.draft.draft_id + "-" + targetLufs)}
          onError={() => setPreviewFailed(true)} />
        {previewFailed && <p role="alert">预览无法播放，请关闭后重新预览。</p>}
        <footer>
          <span>{cutPreview.draft.summary}</span>
          <button type="button" className="hm-btn" onClick={() => previewDialog.current?.close()}>返回调整</button>
          <button type="button" className="hm-btn hm-btn-primary" disabled={!!busyTask || previewFailed}
            onClick={() => { setCutPreview(null); applyPolish(cutPreview.draft); }}>确认应用</button>
        </footer>
      </dialog>}
      {speedSettings && project && <SpeedSettings initial={speedStrategy} clips={videoClips}
        cast={scriptProfile?.characters ?? []}
        introducedCharacters={project.introduced_characters ?? []}
        onClose={() => setSpeedSettings(false)}
        onSave={(strategy, start) => {
          setSpeedSettings(false);
          setStrategy(strategy);
          if (start) handleSmartPolish(strategy);
        }} />}

      <EditorLayout
        storageScope="desktop"
        previewExpanded={previewExpanded}
        timelineFolded={timelineFolded}
        focusProperties={rightTab === "inspector" ? 1 : 0}
        assets={
        /* LEFT DOCK: 顶部 5 格（图标 + 2 字中文）+ 紧凑二级切换条 */
        <aside className="hm-dock hm-left-dock" aria-label="创作工具栏">
          <div className="hm-segmented-tabs" role="tablist" aria-label="工具分类">
            {(
              [
                ["media", "素材", "本集片段"],
                ["audio", "音频", "音频与配乐"],
                ["overlay", "样式", "样式与包装"],
                ["subtitle", "字幕", "台词字幕"],
                ["tools", "工具", "本地工具"],
              ] as Array<[LeftTab, string, string]>
            ).map(([key, shortLabel, label]) => (
              <button
                key={key}
                type="button"
                role="tab"
                title={label}
                aria-label={label}
                aria-selected={leftTab === key}
                className={`hm-seg-tab${leftTab === key ? " is-active" : ""}`}
                onClick={() => setLeftTab(key)}
              >
                <Icon name={key === "audio" ? "music" : key} size={16} />
                <span>{shortLabel}</span>
                {key === "audio" && bgmClips.length > 0 && (
                  <span className="hm-tab-dot" aria-label={`${bgmClips.length}段配乐`} />
                )}
                {key === "subtitle" && typoCount > 0 && (
                  <span className="hm-tab-dot is-rose" aria-label={`${typoCount}处疑似错字`} />
                )}
              </button>
            ))}
          </div>

          {(leftTab === "audio" || leftTab === "tools") && (
            <div className="hm-dock-subbar">
              <div className="hm-nav-subpills" role="group" aria-label={leftTab === "audio" ? "音频工具" : "剪辑工具"}>
                {(leftTab === "audio" ? ["配乐", "音效库", "混音", "分离"] : ["节拍", "提取", "结构", "导出"]).map((page) => (
                  <button key={page} type="button" aria-pressed={page === (leftTab === "audio" ? audioPage : toolPage)}
                    onClick={() => leftTab === "audio" ? setAudioPage(page) : setToolPage(page)}>{page}</button>
                ))}
              </div>
            </div>
          )}
          <div className="hm-dock-scroll" role="tabpanel"
            key={leftTab + (leftTab === "audio" ? audioPage : leftTab === "tools" ? toolPage : "")}>
            {leftTab === "media" && (
              <div className="hm-pane-stack hm-media-pane">
                <div className="hm-action-pair">
                  <button type="button" className="hm-btn hm-flex-1" disabled={!!busyTask}
                    title="导入素材创建或打开工程。要添加到当前时间轴，请使用追加片段。" onClick={handlePickVideo}>
                    <Icon name="import" size={15} />导入视频
                  </button>
                  <button type="button" className="hm-btn hm-flex-1" disabled={!!busyTask} onClick={handlePickProject}>
                    <Icon name="folder" size={15} />打开工程
                  </button>
                </div>
                {scriptEntry}
                {project && (
                  <ClipBin key={project.project_id} project={project} clips={videoClips} bootstrap={bootstrap}
                    currentId={selection?.kind === "clip" ? selection.id : videoClips[activeClipIndex]?.clip_id}
                    select={selectClip} busy={!!busyTask} append={handleAppendVideos} />
                )}
                {bootstrap && bootstrap.recent_projects.length > 0 && (
                  <details className="hm-media-fold">
                    <summary>最近工程 <span>{bootstrap.recent_projects.length}</span></summary>
                    <ul className="hm-compact-list">
                      {bootstrap.recent_projects.map((item) => (
                        <li key={item.path}>
                          <button
                            type="button"
                            className={`hm-list-row ${projectPath === item.path ? "is-active" : ""}`}
                            onClick={() =>
                              void runAction(
                                "加载工程",
                                () =>
                                  invoke<EditorActionResult>("editor_open_project", {
                                    projectPath: item.path,
                                  }),
                                (res) => {
                                  setPlayheadMs(0);
                                  setSelection(null);
                                  applyResult(res, `已切换至「${res.project.name}」`);
                                },
                              )
                            }
                          >
                            <span className="hm-ellipsis">{item.name}</span>
                            <span className="hm-meta-chip">
                              {projectPath === item.path ? "当前" : "打开"}
                            </span>
                          </button>
                        </li>
                      ))}
                    </ul>
                  </details>
                )}

                <details className="hm-media-fold">
                  <summary>归档视频 <span>{bootstrap?.recent_videos.length || 0}</span></summary>
                  {bootstrap?.recent_videos.length ? (
                    <ul className="hm-compact-list">
                      {bootstrap.recent_videos.map((item) => (
                        <li key={item.path}>
                          <button
                            type="button"
                            className="hm-list-row"
                            onClick={() => void handleOpenVideoPath(item.path)}
                          >
                            <span className="hm-ellipsis">{item.name}</span>
                            <span className="hm-meta-chip">{formatBytes(item.size_bytes)}</span>
                          </button>
                        </li>
                      ))}
                    </ul>
                  ) : (
                    <p className="hm-muted-note">
                      ~/Movies/Huimeng 暂无归档视频，可直接点击上方导入任意 MP4 / MOV。
                    </p>
                  )}
                </details>
              </div>
            )}

            {leftTab === "audio" && (
              <div className="hm-pane-stack">
                {audioPage === "音效库" && (
                  <SoundLibraryDrawer
                    mediaBaseUrl={bootstrap?.media_base_url}
                    mediaToken={bootstrap?.media_token}
                    playheadMs={playheadMs}
                    disabled={Boolean(busyTask)}
                    hasProject={Boolean(project)}
                    onImportComplete={(res, msg) => applyResult(res, msg)}
                    onOpenCloudLogin={openCloudModal}
                    onError={notifyError}
                  />
                )}
                {audioPage === "混音" && <>
                <section className="hm-tool-card">
                  <h3>音量</h3>
                  <label className="hm-mix-row">
                    <span className="hm-mix-head">
                      <span>视频原声</span>
                      <strong>{Math.round(effectiveMix.original_volume * 100)}%</strong>
                    </span>
                    <input
                      type="range"
                      min={0}
                      max={2}
                      step={0.05}
                      disabled={effectiveMix.mute_original_audio}
                      value={effectiveMix.original_volume}
                      onChange={(e) =>
                        setMixDraft({ ...effectiveMix, original_volume: Number(e.target.value) })
                      }
                      onPointerUp={() =>
                        void applyAudioMix({ original_volume: effectiveMix.original_volume })
                      }
                    />
                  </label>

                  {dubClips.length > 0 && (
                    <label className="hm-mix-row">
                      <span className="hm-mix-head">
                        <span>配音</span>
                        <strong>{Math.round(effectiveMix.dub_volume * 100)}%</strong>
                      </span>
                      <input
                        type="range"
                        min={0}
                        max={2}
                        step={0.05}
                        value={effectiveMix.dub_volume}
                        onChange={(e) =>
                          setMixDraft({ ...effectiveMix, dub_volume: Number(e.target.value) })
                        }
                        onPointerUp={() => void applyAudioMix({ dub_volume: effectiveMix.dub_volume })}
                      />
                    </label>
                  )}

                  <label className="hm-mix-row">
                    <span className="hm-mix-head">
                      <span>背景配乐</span>
                      <strong>{Math.round(effectiveMix.bgm_volume * 100)}%</strong>
                    </span>
                    <input
                      type="range"
                      min={0}
                      max={1.5}
                      step={0.02}
                      value={effectiveMix.bgm_volume}
                      onChange={(e) =>
                        setMixDraft({ ...effectiveMix, bgm_volume: Number(e.target.value) })
                      }
                      onPointerUp={() => void applyAudioMix({ bgm_volume: effectiveMix.bgm_volume })}
                    />
                  </label>

                  <AudioFinishControls
                    idPrefix="audio-finish-panel"
                    effectiveMix={effectiveMix}
                    onChange={(patch) => void applyAudioMix(patch)}
                  />

                  <div className="hm-action-pair">
                    <button
                      type="button"
                      className="hm-btn hm-btn-sm hm-flex-1"
                      disabled={!project || bgmClips.length === 0 || Boolean(busyTask)}
                      onClick={() => void handleRunAutomix(false)}
                    >
                      预览草案
                    </button>
                    <button
                      type="button"
                      className="hm-btn hm-btn-primary hm-btn-sm hm-flex-1"
                      disabled={!project || bgmClips.length === 0 || Boolean(busyTask)}
                      onClick={() => void handleRunAutomix(true)}
                    >
                      自动混音
                    </button>
                  </div>
                </section>
                <details className="hm-media-fold">
                  <summary>高级 · 对白避让与混音设置</summary>
                  <div className="hm-pane-stack">
                    <DuckControls curve={ducking} mix={effectiveMix} time={playheadMs} busy={!!busyTask} change={applyAudioMix} />
                    {dubClips.length > 0 && (
                      <label className="hm-check-row">
                        <input
                          type="checkbox"
                          checked={effectiveMix.duck_original_on_dub}
                          onChange={(e) =>
                            void applyAudioMix({ duck_original_on_dub: e.target.checked })
                          }
                        />
                        <span>配音时将原声降至 {Math.round(effectiveMix.duck_gain * 100)}%</span>
                      </label>
                    )}

                    <section className="hm-tool-card">
                      <h3>自动混音设置</h3>
                      <p className="hm-muted-note">
                        按环境声和动作落点调整配乐音量。
                      </p>
                      <label className="hm-field" htmlFor="automix-profile-select">
                        <span>混音风格</span>
                        <select
                          id="automix-profile-select"
                          value={automixProfile}
                          onChange={(e) =>
                            setAutomixProfile(e.target.value as "calm" | "tense" | "acute")
                          }
                        >
                          <option value="calm">柔和叙事（缓起缓落）</option>
                          <option value="tense">紧张推进（均衡贴合）</option>
                          <option value="acute">高能冲击（快入锐切）</option>
                        </select>
                      </label>

                      <label className="hm-mix-row" htmlFor="automix-duck-slider">
                        <span className="hm-mix-head">
                          <span>有环境声时降低配乐</span>
                          <strong>-{automixDuckDb.toFixed(1)} dB</strong>
                        </span>
                        <input
                          id="automix-duck-slider"
                          type="range"
                          min={3}
                          max={15}
                          step={0.5}
                          value={automixDuckDb}
                          onChange={(e) => setAutomixDuckDb(Number(e.target.value))}
                        />
                      </label>

                      <label className="hm-check-row">
                        <input
                          type="checkbox"
                          checked={automixUsePlayheadImpact}
                          onChange={(e) => setAutomixUsePlayheadImpact(e.target.checked)}
                        />
                        <span>
                          将 {formatClock(playheadMs)} 设为动作落点，提前 420 毫秒降低配乐
                        </span>
                      </label>
                    </section>
                  </div>
                </details>
                </>}
                {audioPage === "配乐" && <>
                <section className="hm-tool-card hm-music-source">
                  <div className="hm-inspector-head">
                    <h3>背景配乐</h3>
                    <span className="hm-meta-chip">{bgmClips.length} 段</span>
                  </div>
                  <p className="hm-muted-note">
                    {effectiveMix.mute_original_audio || effectiveMix.original_volume === 0
                      ? "当前工程已静音原声，可在混音中恢复。"
                      : "导入配乐后保留视频原声。"}
                  </p>
                  <button type="button" className="hm-btn hm-btn-primary hm-btn-full"
                    disabled={!project || !!busyTask} onClick={() => void handleImportMusic()}>
                    <Icon name="music" size={16} />导入本地配乐
                  </button>
                  {bgmClips.length > 0 && <details className="hm-score-list">
                    <summary>当前时间轴 · {bgmClips.length} 段</summary>
                  {bgmClips.map((clip) => (
                    <button type="button" key={clip.clip_id} className="hm-list-row"
                      title={clip.label} onClick={() => selectAudioClip(clip)}>
                      <span className="hm-ellipsis">{clip.label}</span>
                      <span className="hm-meta-chip">{formatClock(clip.start_ms)}</span>
                    </button>
                  ))}
                  </details>}
                </section>
                <section className="hm-tool-card">
                  <div className="hm-inspector-head">
                    <h3>整集云端配乐</h3>
                    <select
                      aria-label="整集配乐段数"
                      value={epScoreMaxCues}
                      disabled={Boolean(busyTask)}
                      onChange={(e) => setEpScoreMaxCues(Number(e.target.value))}
                    >
                      {[6, 7, 8, 10, 12].map((n) => (
                        <option key={n} value={n}>{n} 段</option>
                      ))}
                    </select>
                    <select
                      aria-label="配乐复用策略"
                      value={epScoreReuseMode}
                      disabled={Boolean(busyTask)}
                      onChange={(e) =>
                        setEpScoreReuseMode(e.target.value as "reuse_first" | "library_only" | "fresh")
                      }
                    >
                      <option value="reuse_first">智能复用</option>
                      <option value="library_only">仅用曲库（0积分）</option>
                      <option value="fresh">全新生成</option>
                    </select>
                    <select
                      aria-label="自动配乐密度"
                      value={effectiveMix.music_density ?? epScoreDensity}
                      disabled={Boolean(busyTask)}
                      onChange={(e) => {
                        const next = e.target.value as "diegetic_only" | "restrained" | "standard" | "dense" | "adaptive";
                        setEpScoreDensity(next);
                        void applyAudioMix({ music_density: next });
                      }}
                    >
                      <option value="standard">标准短剧（60–80%）</option>
                      <option value="adaptive">AI 自适应</option>
                      <option value="restrained">克制配乐（30–50%）</option>
                      <option value="dense">高密度（80–95%）</option>
                      <option value="diegetic_only">仅剧情内音乐</option>
                    </select>
                  </div>
                  <p className="hm-muted-note">
                    {epScorePlan
                      ? `${epScorePlan.mode_name} · ${epScorePlan.episode_arc}`
                      : "按剧本场次或叙事弧线自动规划多段 ≤30s 云端配乐与留白，一次确认落轨并开启对白避让。"}
                  </p>
                  <button
                    type="button"
                    className="hm-btn hm-btn-full"
                    disabled={!project || Boolean(busyTask)}
                    onClick={() => void handlePlanEpisodeScore()}
                  >
                    规划整集配乐
                  </button>
                  {epScorePlan && (
                    <div className="hm-pane-stack">
                      {epScorePlan.cues
                        .filter((c) => c.action === "add" || c.action === "replace")
                        .map((cue) => (
                          <label key={cue.job_id || `${cue.start_ms}`} className="hm-check-row">
                            <input
                              type="checkbox"
                              checked={!cue.job_id || epScoreSelected[cue.job_id] !== false}
                              disabled={Boolean(busyTask)}
                              onChange={(e) =>
                                cue.job_id &&
                                setEpScoreSelected((prev) => ({ ...prev, [cue.job_id!]: e.target.checked }))
                              }
                            />
                            <span className="hm-ellipsis" title={cue.reason}>
                              {formatClock(cue.start_ms)} · {cue.title}
                            </span>
                            <small>
                              {cue.reuse_source === "series_bank"
                                ? "系列复用"
                                : cue.reuse_source === "episode_cluster"
                                  ? "同集共享"
                                  : cue.reuse_source === "local_library"
                                    ? "本地曲库"
                                    : cue.already_done
                                      ? "已就绪"
                                      : `${cue.duration_s}s`}
                            </small>
                          </label>
                        ))}
                      <small className="hm-muted-note">
                        预计 {epScorePlan.estimated_credits} 积分（上限 {epScorePlan.max_credits} 积分 · {epScorePlan.silence_cue_count} 段留白）
                      </small>
                      {(epScorePlan.reused_cue_count ?? 0) > 0 && (
                        <small className="hm-muted-note">
                          复用 {epScorePlan.reused_cue_count} 段 · 新生成 {epScorePlan.new_generation_count ?? 0} 段 · 省 {epScorePlan.saved_credits_estimate ?? 0} 积分
                        </small>
                      )}
                      {epScorePlan.quality && (
                        <small className="hm-muted-note">
                          覆盖率 {Math.round(epScorePlan.quality.coverage_ratio * 100)}% · 场次对齐{" "}
                          {epScorePlan.quality.covered_scene_count}/{epScorePlan.quality.real_scene_count} · 最大留白{" "}
                          {Math.round(epScorePlan.quality.max_gap_ms / 1000)}s
                          {epScorePlan.quality.passed ? " · 质检通过" : " · 待核对"}
                        </small>
                      )}
                      <button
                        type="button"
                        className="hm-btn hm-btn-primary hm-btn-full"
                        disabled={
                          !project ||
                          ((epScorePlan.new_generation_count ?? 0) > 0 && !scoreStatus?.configured) ||
                          Boolean(busyTask)
                        }
                        onClick={() => void handleRunEpisodeScoreBatch()}
                      >
                        {(epScorePlan.new_generation_count ?? 0) === 0 ? "零积分落轨整集配乐" : "确认生成整集配乐"}
                      </button>
                    </div>
                  )}
                </section>
                <StoryPanel state={music} mix={effectiveMix} time={playheadMs}
                  seek={seekToTimelineMs} change={applyAudioMix} apply={arrangeMusic}
                  busy={!!busyTask} locked={bgmClips.some((c) => c.locked)} />
                <details className="hm-media-fold">
                  <summary>高级 · 剧本与云端配乐</summary>
                  <div className="hm-pane-stack">
                    {scriptEntry}
                    <section className="hm-tool-card">
                      <div className="hm-inspector-head">
                        <h3>云端配乐</h3>
                        <button
                          type="button"
                          className="hm-link-btn"
                          onClick={() => setShowScoreConfig((s) => !s)}
                        >
                          {showScoreConfig
                            ? "收起配置"
                            : scoreStatus?.active_provider === "huimeng_cloud" && scoreStatus.configured
                              ? "慧梦云端已就绪"
                              : scoreStatus?.has_ark_key
                                ? "方舟已配置"
                                : "配乐设置"}
                        </button>
                      </div>
                      <p className="hm-muted-note">
                        {scoreStatus?.message ||
                          "根据对白空档和节拍生成配乐提示词。"}
                      </p>

                      {showScoreConfig && (
                        <form className="hm-pane-stack" onSubmit={(e) => void handleSaveScoreConfig(e)}>
                          <p className="hm-muted-note">
                            {scoreStatus?.huimeng_cloud?.auth_source === "account"
                              ? `已自动复用登录账号 ${scoreStatus.huimeng_cloud.account_username || ""}（无需填写 API Key）。`
                              : scoreStatus?.huimeng_cloud?.auth_source === "cli"
                                ? "已自动复用 huimeng CLI 授权（无需手动填写 API Key）。"
                                : "未登录慧梦账号，请返回首页左下角登录账号或运行 huimeng login 授权。"}
                          </p>
                          <label className="hm-field">
                            <span>配乐服务</span>
                            <select
                              value={cfgScoreProvider}
                              onChange={(e) => setCfgScoreProvider(e.target.value)}
                            >
                              <option value="auto">自动（优先慧梦云端）</option>
                              <option value="huimeng_cloud">慧梦云端</option>
                              <option value="volc_ark">自有方舟密钥</option>
                            </select>
                          </label>
                          <details className="hm-media-fold">
                            <summary>高级 · 自有方舟直连</summary>
                            <div className="hm-pane-stack">
                              <label className="hm-field">
                                <span>方舟 Endpoint</span>
                                <input
                                  type="text"
                                  value={cfgArkUrl}
                                  onChange={(e) => setCfgArkUrl(e.target.value)}
                                />
                              </label>
                              <label className="hm-field">
                                <span>方舟 API Key（留空保持不变）</span>
                                <input
                                  type="password"
                                  value={cfgArkKey}
                                  placeholder={scoreStatus?.has_ark_key ? "已私密保存" : "输入方舟 API Key"}
                                  onChange={(e) => setCfgArkKey(e.target.value)}
                                />
                              </label>
                              <label className="hm-field">
                                <span>模型名称</span>
                                <input
                                  type="text"
                                  value={cfgArkModel}
                                  onChange={(e) => setCfgArkModel(e.target.value)}
                                />
                              </label>
                            </div>
                          </details>
                          <button type="submit" className="hm-btn hm-btn-full">
                            保存配乐配置
                          </button>
                        </form>
                      )}

                      <label className="hm-field" htmlFor="score-profile-select">
                        <span>配乐风格</span>
                        <select
                          id="score-profile-select"
                          value={scoreProfileId}
                          onChange={(e) => setScoreProfileId(e.target.value)}
                        >
                          <option value="auto">自动匹配</option>
                          {scoreProfiles.map((p) => (
                            <option key={p.id} value={p.id}>
                              {p.name} · {p.tempo} BPM
                            </option>
                          ))}
                        </select>
                      </label>

                      {loopRange && loopRange.endMs - loopRange.startMs >= 5000 && (
                        <div className="hm-mini-receipt">
                          <span>
                            已锁定时间轴选区：{formatClock(loopRange.startMs)} –{" "}
                            {formatClock(loopRange.endMs)}
                          </span>
                        </div>
                      )}

                      <div className="hm-action-pair">
                        <label className="hm-field hm-flex-1" htmlFor="score-mood-input">
                          <span>情绪基调</span>
                          <input
                            id="score-mood-input"
                            type="text"
                            value={scoreMood}
                            onChange={(e) => setScoreMood(e.target.value)}
                            placeholder="自动识别剧情情绪"
                          />
                        </label>
                        <label className="hm-field" htmlFor="score-dur-select">
                          <span>时长</span>
                          <select
                            id="score-dur-select"
                            value={scoreDurationS}
                            onChange={(e) => setScoreDurationS(Number(e.target.value))}
                          >
                            <option value={10}>10 秒</option>
                            <option value={15}>15 秒</option>
                            <option value={20}>20 秒</option>
                            <option value={30}>30 秒</option>
                            {scoreStatus?.active_provider !== "huimeng_cloud" && (
                              <>
                                <option value={45}>45 秒</option>
                                <option value={60}>60 秒</option>
                              </>
                            )}
                          </select>
                        </label>
                      </div>

                      <button
                        type="button"
                        className="hm-btn hm-btn-full"
                        disabled={!project || Boolean(busyTask)}
                        onClick={() => void handleBuildCueSheet()}
                      >
                        从 {formatClock(playheadMs)} 生成剧情配乐提示词
                      </button>

                      <textarea
                        rows={3}
                        placeholder="点击上方生成或直接输入 Seed Audio 配乐提示词…"
                        value={scorePrompt}
                        onChange={(e) => setScorePrompt(e.target.value)}
                      />

                      <label className="hm-check-row">
                        <input
                          type="checkbox"
                          checked={scoreAutoImport}
                          onChange={(e) => setScoreAutoImport(e.target.checked)}
                        />
                        <span>生成后自动放入配乐轨道</span>
                      </label>

                      <button
                        type="button"
                        className="hm-btn hm-btn-primary hm-btn-full"
                        disabled={
                          !project || !scorePrompt.trim() || !scoreStatus?.configured || Boolean(busyTask)
                        }
                        onClick={() => void handleSubmitScoring()}
                      >
                        提交云端生成配乐
                      </button>

                      {scoreJobs.length > 0 && (
                        <div className="hm-pane-stack">
                          {scoreJobs.slice(0, 4).map((job) => (
                            <div key={job.job_id} className="hm-mini-receipt">
                              <span className="hm-ellipsis" title={job.prompt_preview}>
                                [{job.status}] {job.duration_s}s ·{" "}
                                {job.prompt_preview || job.job_id.slice(0, 8)}
                              </span>
                              {job.status === "done" && (
                                <div className="hm-action-pair">
                                  <button
                                    type="button"
                                    className="hm-link-btn"
                                    disabled={!project || Boolean(busyTask)}
                                    onClick={() => void handleImportScoringJob(job.job_id, false)}
                                  >
                                    导入配乐
                                  </button>
                                  <button
                                    type="button"
                                    className="hm-link-btn"
                                    disabled={!project || Boolean(busyTask)}
                                    title="静音重叠的旧配乐并切换到此版本，可撤销"
                                    onClick={() => void handleImportScoringJob(job.job_id, true)}
                                  >
                                    替换对比
                                  </button>
                                </div>
                              )}
                            </div>
                          ))}
                        </div>
                      )}
                    </section>
                  </div>
                </details>
                </>}
                {audioPage === "分离" && <>
                <section className="hm-tool-card">
                  <h3>本地免费分离音频</h3>
                  <p className="hm-muted-note">
                    完全离线免费，将原片拆分为人声、音效与背景音乐，便于直接换乐或留白。
                  </p>
                  <p className="hm-muted-note">
                    {loopRange && loopRange.endMs - loopRange.startMs >= 1000
                      ? `仅分离选区 ${formatClock(loopRange.startMs)} – ${formatClock(loopRange.endMs)}，保留原声。`
                      : sepMuteOriginal
                        ? "分离后用人声和音效替换全片原声。"
                        : "保存四轨 WAV，保留原声。"}
                  </p>
                  <label className="hm-check-row">
                    <input
                      type="checkbox"
                      disabled={!!loopRange && loopRange.endMs - loopRange.startMs >= 1000}
                      checked={localSepBackfillBed && !(loopRange && loopRange.endMs - loopRange.startMs >= 1000)}
                      onChange={(e) => setLocalSepBackfillBed(e.target.checked)}
                    />
                    <span>自动回填换乐纯人声底床</span>
                  </label>
                  <label className="hm-check-row">
                    <input
                      type="checkbox"
                      disabled={!!loopRange && loopRange.endMs - loopRange.startMs >= 1000}
                      checked={sepMuteOriginal && !(loopRange && loopRange.endMs - loopRange.startMs >= 1000)}
                      onChange={(e) => setSepMuteOriginal(e.target.checked)}
                    />
                    <span>用分离后的人声和音效替换原声（仅全片）</span>
                  </label>
                  <button
                    type="button"
                    className="hm-btn hm-btn-primary hm-btn-full"
                    disabled={!project || Boolean(busyTask)}
                    onClick={() => void handleRunLocalSeparation()}
                  >
                    本地免费分离音频
                  </button>
                  {separationFile && (
                    <button type="button" className="hm-btn hm-btn-full" onClick={() =>
                      void runAction("打开分轨目录", () => invoke("editor_reveal_path", { path: separationFile }))}>
                      查看分离文件
                    </button>
                  )}
                </section>
                <details className="hm-media-fold">
                  <summary>高级 · 云端音频分离（自配方舟 Key）</summary>
                  <div className="hm-pane-stack">
                    <section className="hm-tool-card">
                      <h3>云端音频分离</h3>
                      <p className="hm-muted-note">
                        分离人声、配乐和音效。音频将发送到云端，可能产生费用。
                      </p>
                      <p className="hm-muted-note">
                        {loopRange && loopRange.endMs - loopRange.startMs >= 1000
                          ? `仅分离选区 ${formatClock(loopRange.startMs)} – ${formatClock(loopRange.endMs)}，保留原声。`
                          : sepMuteOriginal ? "分离后用人声和音效替换全片原声。" : "仅保存分离文件，保留原声。"}
                      </p>
                      {!(scoreStatus?.has_ark_key || scoreStatus?.separation_configured) && <p className="hm-muted-note">云端音频分离需在「配乐」高级选项中配置自有方舟密钥或分离地址。</p>}
                      <button
                        type="button"
                        className="hm-btn hm-btn-primary hm-btn-full"
                        disabled={!project || !(scoreStatus?.has_ark_key || scoreStatus?.separation_configured) || Boolean(busyTask)}
                        onClick={() => void handleRunSeparation(false)}
                      >
                        云端分离音频
                      </button>
                      {separationFile && (
                        <button type="button" className="hm-btn" onClick={() =>
                          void runAction("打开分轨目录", () => invoke("editor_reveal_path", { path: separationFile }))}>
                          查看分离文件
                        </button>
                      )}
                      <label className="hm-check-row">
                        <input
                          type="checkbox"
                          disabled={!!loopRange && loopRange.endMs - loopRange.startMs >= 1000}
                          checked={sepMuteOriginal && !(loopRange && loopRange.endMs - loopRange.startMs >= 1000)}
                          onChange={(e) => setSepMuteOriginal(e.target.checked)}
                        />
                        <span>用分离后的人声和音效替换原声（仅全片）</span>
                      </label>
                      <button
                        type="button"
                        className="hm-btn hm-btn-full"
                        disabled={!project || Boolean(busyTask)}
                        onClick={() => void handleRunSeparation(true)}
                      >
                        预览分片计划（免费）
                      </button>
                      {sepDryPlan && (
                        <p className="hm-muted-note">
                          预计分为 {sepDryPlan.chunk_count} 段 ·{" "}
                          {sepDryPlan.chunks
                            .map((c) => `#${c.index} ${formatClock(c.start_ms)}-${formatClock(c.end_ms)}`)
                            .join(" · ")}
                        </p>
                      )}
                    </section>
                  </div>
                </details>
                </>}
              </div>
            )}

            {leftTab === "overlay" && project && (
              <div className="hm-pane-stack">
                <ThemeSettings key={project.project_id + JSON.stringify(project.packaging) + project.platform_safe_zone}
                  frame={project} busy={!!busyTask} save={savePackaging} />
                <OverlayForm key={project.project_id} frame={project} time={playheadMs} duration={totalDurationMs}
                  initial={libraryItem?.id === project.project_id ? libraryItem.item : undefined}
                  busy={!!busyTask} save={saveOverlay} onGrid={setHoveringGrid} />
              </div>
            )}

            {leftTab === "subtitle" && (
              <div className="hm-pane-stack">
                {project && <ThemeSettings key={project.project_id + JSON.stringify(project.packaging)} subtitle
                  frame={project} busy={!!busyTask} save={savePackaging} />}
                <button
                  type="button"
                  className="hm-btn hm-btn-primary hm-btn-full"
                  disabled={!project || Boolean(busyTask)}
                  onClick={() => void handleAutoSubtitles()}
                >
                  自动生成台词字幕
                </button>
                <button
                  type="button"
                  className="hm-btn hm-btn-full"
                  disabled={!project || Boolean(busyTask)}
                  onClick={handlePickSrt}
                >
                  + 导入 SRT 字幕
                </button>

                <label className="hm-field" htmlFor="glossary-terms-input">
                  <span>专词纠偏词表（逗号或空格分隔）</span>
                  <input
                    id="glossary-terms-input"
                    type="text"
                    value={glossaryInput}
                    onChange={(e) => setGlossaryInput(e.target.value)}
                    placeholder="小棉袄, 宗门令, 沈清秋"
                  />
                </label>

                <div className="hm-sub-head-row">
                  <span>字幕条目（{project?.subtitles.length ?? 0}）</span>
                  {typoCount > 0 && <span className="hm-rose-badge">{typoCount} 处疑似错字</span>}
                </div>

                {(project?.subtitles || []).length === 0 ? (
                  <p className="hm-muted-note">
                    尚未导入字幕。导入 SRT 后可做专词同音错字标红与一键纠偏。
                  </p>
                ) : (
                  <ul className="hm-cue-list">
                    {project!.subtitles.map((cue) => {
                      const fixedText = cue.typo_hint
                        ? cue.text.replace(
                            cue.typo_hint.wrong_term,
                            cue.typo_hint.suggested_term,
                          )
                        : cue.text;
                      return (
                        <li
                          key={cue.cue_id}
                          className={`hm-cue-card ${selectedId === cue.cue_id ? "is-selected" : ""} ${cue.typo_hint ? "has-typo" : ""}`}
                          onClick={() => selectSubtitle(cue)}
                        >
                          <div className="hm-cue-time">
                            {formatClock(cue.start_ms)} → {formatClock(cue.end_ms)}
                          </div>
                          <div className="hm-cue-text">{cue.text}</div>
                          {cue.typo_hint && (
                            <div className="hm-cue-typo-row">
                              <span>
                                {cue.typo_hint.wrong_term} → {cue.typo_hint.suggested_term}
                              </span>
                              <button
                                type="button"
                                className="hm-mini-fix-btn"
                                disabled={Boolean(busyTask)}
                                onClick={(e) => {
                                  e.stopPropagation();
                                  void handleSaveSubtitle(cue.cue_id, fixedText);
                                }}
                              >
                                一键改正
                              </button>
                            </div>
                          )}
                        </li>
                      );
                    })}
                  </ul>
                )}
              </div>
            )}

            {leftTab === "tools" && (
              <div className="hm-pane-stack">
                {toolPage === "节拍" && <>
                <section className="hm-tool-card">
                  <label className="hm-field" htmlFor="rhythm-pace-select">
                    <span>节奏强度</span>
                    <select
                      id="rhythm-pace-select"
                      value={rhythmPace}
                      onChange={(e) =>
                        setRhythmPace(e.target.value as typeof rhythmPace)
                      }
                    >
                      <option value="auto">{scriptProfile ? "跟随剧本 · " : "自动 · "}{({ fast: "紧凑", calm: "舒缓", natural: "自然" })[suggestedPace]}</option>
                      <option value="fast">紧凑</option>
                      <option value="natural">自然</option>
                      <option value="calm">舒缓</option>
                    </select>
                  </label>

                  <button
                    type="button"
                    className="hm-btn hm-btn-primary hm-btn-full"
                    title="根据节拍生成卡点草案，自动避开对白"
                    disabled={!project || Boolean(busyTask)}
                    onClick={() => void handlePlanRhythm("beat_cuts", false)}
                  >
                    自动卡点
                  </button>
                </section>
                <details className="hm-media-fold">
                  <summary>高级 · 节拍网格与标记</summary>
                  <div className="hm-pane-stack">
                    <section className="hm-tool-card">
                      <button
                        type="button"
                        className="hm-btn hm-btn-full"
                        disabled={!project || Boolean(busyTask)}
                        onClick={() => void handleAnalyzeRhythm()}
                      >
                        检测节拍网格
                      </button>

                      {project?.last_rhythm && (
                        <>
                          <div className="hm-metrics-strip">
                            <div className="hm-metric-cell">
                              <span>检出速度</span>
                              <strong>
                                {project.last_rhythm.bpm != null
                                  ? `${project.last_rhythm.bpm.toFixed(2)} BPM`
                                  : "自适应"}
                              </strong>
                            </div>
                            <div className="hm-metric-cell">
                              <span>平均偏差</span>
                              <strong>
                                {project.last_rhythm.mean_error_ms != null
                                  ? `${project.last_rhythm.mean_error_ms.toFixed(1)} ms`
                                  : "--"}
                              </strong>
                            </div>
                            <div className="hm-metric-cell">
                              <span>重拍 / 总拍数</span>
                              <strong>
                                {project.last_rhythm.downbeats_ms.length} /{" "}
                                {project.last_rhythm.beats_ms.length}
                              </strong>
                            </div>
                            <div className="hm-metric-cell">
                              <span>音源</span>
                              <strong className="hm-ellipsis" title={project.last_rhythm.source_used}>
                                {project.last_rhythm.source_used}
                              </strong>
                            </div>
                          </div>
                          {project.last_rhythm.candidates.length > 0 && (
                            <div className="hm-rhythm-pills">
                              {project.last_rhythm.candidates.map((cand, idx) => (
                                <span
                                  key={`${cand.bpm}-${idx}`}
                                  className={`hm-spec-chip ${idx === 0 ? "is-best" : ""}`}
                                  title={`偏差 ${cand.mean_error_ms.toFixed(1)}ms · 置信度 ${Math.round(cand.confidence * 100)}%`}
                                >
                                  #{idx + 1} {cand.bpm.toFixed(2)} BPM
                                </span>
                              ))}
                            </div>
                          )}
                        </>
                      )}

                      <button
                        type="button"
                        className="hm-btn hm-btn-full"
                        disabled={!project || Boolean(busyTask)}
                        onClick={() => void handlePlanRhythm("markers", true)}
                      >
                        写入节拍标记
                      </button>
                    </section>
                  </div>
                </details>
                </>}
                {toolPage === "提取" && <>
                <section className="hm-tool-card">
                  <h3>9 宫格抽帧给 Agent</h3>
                  <p className="hm-muted-note">
                    {localCodexEnabled
                      ? "按镜头中点抽帧并叠加 9 宫格安全线，供 Codex / WorkBuddy 视觉查穿帮与避脸选位。"
                      : "按镜头中点抽帧并叠加 9 宫格安全线，供视觉查穿帮与避脸选位。"}
                  </p>
                  <button
                    type="button"
                    className="hm-btn hm-btn-full"
                    disabled={!project || Boolean(busyTask)}
                    onClick={() =>
                      void runAction(
                        "9 宫格抽帧",
                        () => invoke<EditorActionResult>("editor_extract_frames", { maxFrames: 16 }),
                        (res) =>
                          applyResult(
                            res,
                            `已生成 ${res.project.last_contact_sheets.length} 张 9 宫格接触表`,
                          ),
                      )
                    }
                  >
                    生成 9 宫格接触表
                  </button>

                  {project && project.last_contact_sheets.length > 0 && bootstrap && (
                    <div className="hm-sheet-gallery">
                      {project.last_contact_sheets.map((sheet, idx) => (
                        <div key={sheet.sheet_path} className="hm-sheet-item">
                          <img
                            src={buildMediaUrl(
                              bootstrap.media_base_url,
                              bootstrap.media_token,
                              sheet.sheet_path,
                            )}
                            alt={`9宫格接触表 ${idx + 1}`}
                            onClick={() =>
                              void invoke("editor_reveal_path", { path: sheet.sheet_path })
                            }
                          />
                          <button
                            type="button"
                            className="hm-link-btn"
                            onClick={() =>
                              void invoke("editor_reveal_path", { path: sheet.sheet_path })
                            }
                          >
                            打开接触表 {idx + 1}
                          </button>
                        </div>
                      ))}
                    </div>
                  )}
                </section>

                <section className="hm-tool-card">
                  <h3>提取音频</h3>
                  <p className="hm-muted-note">
                    导出本地 MP3，方便后续识别字幕。
                  </p>
                  <button
                    type="button"
                    className="hm-btn hm-btn-full"
                    disabled={!project || !primaryAsset?.has_audio || Boolean(busyTask)}
                    onClick={() =>
                      void runAction(
                        "提取轻音频",
                        () => invoke<EditorActionResult>("editor_extract_audio"),
                        (res) => {
                          const audioPath = String(res.data.audio_path || "");
                          const sizeBytes = Number(res.data.size_bytes || 0);
                          if (audioPath) {
                            setLightAudioInfo({ path: audioPath, sizeBytes });
                          }
                          notifyOk(`轻音频已生成（${formatBytes(sizeBytes)}）`);
                        },
                      )
                    }
                  >
                    导出 MP3
                  </button>
                  {lightAudioInfo && (
                    <div className="hm-mini-receipt">
                      <span className="hm-ellipsis" title={lightAudioInfo.path}>
                        {baseName(lightAudioInfo.path)} · {formatBytes(lightAudioInfo.sizeBytes)}
                      </span>
                      <button
                        type="button"
                        className="hm-link-btn"
                        onClick={() =>
                          void invoke("editor_reveal_path", { path: lightAudioInfo.path })
                        }
                      >
                        定位文件
                      </button>
                    </div>
                  )}
                </section>
                </>}
                {toolPage === "结构" && project && (
                  <StructureAndCastPanel
                    key={project.project_id}
                    clips={videoClips}
                    timeJumps={project.time_jumps ?? []}
                    endingPreset={project.ending_preset ?? null}
                    introducedCharacters={project.introduced_characters ?? []}
                    busy={Boolean(busyTask)}
                    onSaveTimeJumps={(next) =>
                      void runAction(
                        "更新跳时转场卡",
                        () => invoke<EditorActionResult>("editor_set_time_jumps", { timeJumps: next }),
                        (res) => applyResult(res, `已保存 ${next.length} 条跳时转场卡`),
                      )
                    }
                    onSaveEndingPreset={(next) =>
                      void runAction(
                        "更新统一分集片尾",
                        () => invoke<EditorActionResult>("editor_set_ending_preset", { endingPreset: next }),
                        (res) => applyResult(res, next?.enabled ? "已启用统一分集片尾预设" : "已关闭统一分集片尾"),
                      )
                    }
                    onPickEndingSfx={() => invoke<string | null>("editor_pick_audio")}
                    onSaveIntroducedCharacters={(names) =>
                      void runAction(
                        "更新跨集角色台账",
                        () => invoke<EditorActionResult>("editor_set_introduced_characters", { names }),
                        (res) => applyResult(res, `已更新跨集角色台账（${names.length} 位）`),
                      )
                    }
                  />
                )}
                {toolPage === "导出" && <>
                {project && <>
                <PostFinishExportCard
                  busy={Boolean(busyTask)}
                  config={postFinishConfig}
                  onChangeConfig={setPostFinishConfig}
                  lastReport={lastPostFinish}
                  lastRenderHiss={
                    project.last_render
                      ? {
                          quiet_hf_hiss_p10_dbfs: project.last_render.quiet_hf_hiss_p10_dbfs,
                          hf_hiss_warning: project.last_render.hf_hiss_warning,
                        }
                      : null
                  }
                  onRunPostFinish={(cfg: PostFinishConfigInput) =>
                    void runAction(
                      "30 fps 切点隔离精修导出",
                      () =>
                        invoke<EditorActionResult>("editor_post_finish", {
                          outputPath: null,
                          targetFps: cfg.targetFps,
                          denoiseStrength: cfg.denoiseStrength,
                          interpolateMode: cfg.interpolateMode,
                          sharpenAmount: cfg.sharpenAmount,
                          writeVerifiedJson: cfg.writeVerifiedJson,
                          targetLufs,
                        }),
                      (res) => {
                        const rep = res.data as unknown as VerifiedPostFinishReport;
                        setLastPostFinish(rep);
                        applyResult(
                          res,
                          rep?.passed
                            ? `精修验收通过（${rep.actual_fps} fps · verified.json 已写出）`
                            : "精修已导出，请核对质检项",
                        );
                      },
                    )
                  }
                  onRevealPath={(p) => void invoke("editor_reveal_path", { path: p })}
                />
                <section className="hm-tool-card">
                  <h3>成片逐镜质检与音画校准</h3>
                  <p className="hm-muted-note">比对每镜画面和声音，检测坏帧、断音、对白受损和同步偏移。</p>
                  <button type="button" className="hm-btn hm-btn-full" onClick={() => avSyncRef.current?.open()}>
                    <Icon name="clock" size={15} />逐镜质检
                  </button>
                </section>
                <details className="hm-media-fold">
                  <summary>剪映导出设置</summary>
                  <label className="hm-field">包装方式
                    <select className="hm-select" aria-label="剪映包装方式" value={exportMode}
                      onChange={(e) => setExportMode(e.target.value)}>
                      <option value="rendered_graphic">图形包装</option>
                      <option value="editable_text">可编辑文字</option>
                    </select>
                  </label>
                </details></>}
                <details className="hm-media-fold">
                  <summary>高级 · 导出响度与音频分轨</summary>
                  <div className="hm-pane-stack">
                    <section className="hm-tool-card">
                      <label className="hm-field" htmlFor="lufs-target-select">
                        <span>导出响度</span>
                        <select
                          id="lufs-target-select"
                          value={targetLufs}
                          onChange={(e) => setTargetLufs(Number(e.target.value))}
                        >
                          <option value={-16}>-16.0 LUFS（短剧标准）</option>
                          <option value={-14}>-14.0 LUFS（平台响亮）</option>
                          <option value={-18}>-18.0 LUFS（柔和保留动态）</option>
                        </select>
                      </label>
                    </section>

                    <section className="hm-tool-card">
                      <h3>分轨导出</h3>
                      <p className="hm-muted-note">
                        本地打包原声、工程中已有的音频轨道、完整混音及 SRT 字幕与清单。
                      </p>
                      <label className="hm-field" htmlFor="stems-format-select">
                        <span>分轨音频格式</span>
                        <select
                          id="stems-format-select"
                          value={stemsFormat}
                          onChange={(e) => setStemsFormat(e.target.value as "wav" | "mp3")}
                        >
                          <option value="wav">48kHz 16-bit WAV（母带无损）</option>
                          <option value="mp3">320kbps MP3（轻量分发）</option>
                        </select>
                      </label>
                      <label className="hm-check-row">
                        <input
                          type="checkbox"
                          checked={stemsApplyDucking}
                          onChange={(e) => setStemsApplyDucking(e.target.checked)}
                        />
                        <span>保留配乐的自动混音与对白避让</span>
                      </label>
                      <label className="hm-check-row">
                        <input
                          type="checkbox"
                          checked={stemsIncludeSubtitles}
                          onChange={(e) => setStemsIncludeSubtitles(e.target.checked)}
                        />
                        <span>附带字幕和清单</span>
                      </label>
                      <button
                        type="button"
                        className="hm-btn hm-btn-full"
                        disabled={!project || Boolean(busyTask)}
                        onClick={() => void handleExportStems()}
                      >
                        <Icon name="export" size={15} />导出分轨 ZIP
                      </button>
                      {project?.last_stems_export && (
                        <div className="hm-mini-receipt">
                          <span className="hm-ellipsis" title={project.last_stems_export.zip_path}>
                            {baseName(project.last_stems_export.zip_path)} ·{" "}
                            {project.last_stems_export.stem_count} 项 ·{" "}
                            {formatBytes(project.last_stems_export.total_size_bytes)}
                          </span>
                          <button
                            type="button"
                            className="hm-link-btn"
                            onClick={() =>
                              void invoke("editor_reveal_path", {
                                path: project.last_stems_export!.zip_path,
                              })
                            }
                          >
                            打开位置
                          </button>
                        </div>
                      )}
                    </section>
                  </div>
                </details>

                <section className="hm-tool-card">
                  <h3>分镜子视频包导出（Clips ZIP）</h3>
                  <p className="hm-muted-note">
                    按主视频轨 V1 切片逐镜导出规范化独立 MP4 与 SHA-256 清单。
                  </p>
                  <label className="hm-check-row">
                    <input
                      type="checkbox"
                      checked={clipsZipIncludeAudio}
                      onChange={(e) => setClipsZipIncludeAudio(e.target.checked)}
                    />
                    <span>保留各分镜切片原声音轨</span>
                  </label>
                  <button
                    type="button"
                    className="hm-btn hm-btn-full"
                    disabled={!project || Boolean(busyTask)}
                    onClick={() => void handleExportClipsZip()}
                  >
                    <Icon name="export" size={15} />导出分镜视频 ZIP
                  </button>
                  {project?.last_clips_zip_export && (
                    <div className="hm-mini-receipt">
                      <span className="hm-ellipsis" title={project.last_clips_zip_export.zip_path}>
                        {baseName(project.last_clips_zip_export.zip_path)} ·{" "}
                        {project.last_clips_zip_export.clip_count} 镜 ·{" "}
                        {formatBytes(project.last_clips_zip_export.total_size_bytes)}
                      </span>
                      <button
                        type="button"
                        className="hm-link-btn"
                        onClick={() =>
                          void invoke("editor_reveal_path", {
                            path: project.last_clips_zip_export!.zip_path,
                          })
                        }
                      >
                        打开位置
                      </button>
                    </div>
                  )}
                </section>
                </>}
              </div>
            )}
          </div>
        </aside>
        }
        preview={
        /* CENTER MONITOR */
        <main className="hm-monitor-pane">
          <div className="hm-monitor-head">
            <strong>画面预览</strong>
            {project && <span className="hm-spec-chip">
              {project.aspect_ratio} · {project.width} × {project.height} · {Number(project.fps.toFixed(2))} fps
            </span>}
            <div className="hm-monitor-tools">
              {project && (
                <select
                  className="hm-aspect-select"
                  aria-label="画幅比例"
                  value={project.aspect_ratio || "16:9"}
                  disabled={!primaryMediaUrl || Boolean(busyTask)}
                  onChange={(e) => handleSetAspectRatio(e.target.value)}
                >
                  {ASPECT_RATIOS.map((r) => (
                    <option key={r} value={r}>
                      {r}
                    </option>
                  ))}
                </select>
              )}
              <button type="button" className="hm-icon-btn" title="切换九宫格安全区"
                aria-label="安全区标尺" aria-pressed={showNineGrid} disabled={!project}
                onClick={() => setShowNineGrid((v) => !v)}>
                <Icon name="guide" /><span>安全区</span>
              </button>
              <button type="button" className="hm-icon-btn" aria-pressed={previewExpanded}
                title={previewExpanded ? "退出放大 (Esc)" : "放大预览 (F)"} aria-label={previewExpanded ? "退出放大" : "放大预览"}
                onClick={() => setPreviewExpanded((value) => !value)}>
                <Icon name={previewExpanded ? "restore" : "expand"} />
              </button>
            </div>
          </div>
          <div className="hm-monitor-viewport">
            {posterUrl && <div className="hs-ambient" aria-hidden="true"><img src={posterUrl} alt="" /></div>}
            {project && primaryMediaUrl ? (
              <div className="hm-video-stage hs-film"
                style={{ "--ratio": project.width / project.height } as CSSProperties}
                onDoubleClick={(e) => {
                  if (e.target === videoRef.current) setPreviewExpanded((v) => !v);
                }}
              >
                {/* 只准备下一处需要换源或跳转的入点。切换时复用同一个已解码的 video 节点。 */}
                {[0, 1].map((slot) => {
                  const active = slot === run?.slot;
                  const first = active ? run?.first : standbyClip;
                  const url = active ? primaryMediaUrl : nextMediaUrl;
                  if (!first || !url) return null;
                  return (
                    <video
                      key={slot}
                      ref={active ? videoRef : standbyRef}
                      src={url}
                      poster={active && !isPlaying ? posterUrl || undefined : undefined}
                      playsInline
                      preload="auto"
                      muted={!active}
                      aria-hidden={!active}
                      className="hm-video-el"
                      style={{
                        visibility: active && !inGap ? "visible" : "hidden",
                        transform: active ? buildClipTransformCss(activeVideo?.flip_horizontal, activeVideo?.rotation) : undefined,
                      }}
                      onLoadedMetadata={() => {
                        if (active) alignVideo();
                        else prepareNextVideo();
                      }}
                      onLoadedData={() => { if (active) setVideoError(""); }}
                      onEnded={(e) => {
                        if (!clock.current && e.currentTarget === videoRef.current && e.currentTarget.ended) advanceToNextClip();
                      }}
                      onError={(e) => handleVideoError(e.currentTarget)}
                    />
                  );
                })}

                {inGap && !isPlaying && !trim && (
                  <span className="hm-gap-note">主轨空隙 · 无画面和原声</span>
                )}
                {videoError && (
                  <div className="hm-video-error-banner" role="alert">
                    <span>{videoError}</span>
                    <button
                      type="button"
                      className="hm-btn hm-btn-sm"
                      onClick={() => {
                        setVideoError("");
                        videoRef.current?.load();
                      }}
                    >
                      重试加载
                    </button>
                  </div>
                )}

                {trim?.kind === "video" && edgeMedia && bootstrap && (
                  <EdgePreview url={buildMediaUrl(bootstrap.media_base_url, bootstrap.media_token, edgeMedia.path)} drag={trim} />
                )}
                {showEffectiveGrid && (
                  <div
                    className={`hm-safe-zone-overlay ${project.width < project.height ? project.platform_safe_zone === "standard" ? "is-standard" : "is-vertical" : "is-horizontal"}`}
                    aria-hidden="true"
                  >
                    <div className="hm-safe-box">
                      {ANCHOR_GRID.map((c) => (
                        <div key={c.anchor} className="hm-safe-cell">
                          <span>{c.code}</span>
                        </div>
                      ))}
                    </div>
                  </div>
                )}

                {activeOverlays.map((ov) => (
                  <Artwork key={ov.overlay_id} item={ov} frame={project} time={playheadMs}
                    overlaps={project.subtitles.some((cue) => cue.start_ms < ov.end_ms && cue.end_ms > ov.start_ms)}
                    selected={selectedId === ov.overlay_id} onSelect={() => selectOverlay(ov, false)} />
                ))}
                {introPreview.map(({ item }) => playheadMs >= item.start_ms && playheadMs < item.end_ms &&
                  <Artwork key={"proposed:" + item.overlay_id} item={item} frame={project} time={playheadMs}
                    overlaps={project.subtitles.some(c => c.start_ms < item.end_ms && item.start_ms < c.end_ms)} />
                )}
                {project.packaging.subtitle_enabled && activeSubtitles.map((cue) => (
                  <Artwork key={cue.cue_id} cue={cue} frame={project} time={playheadMs}
                    selected={selectedId === cue.cue_id} onSelect={() => selectSubtitle(cue, false)} />
                ))}
              </div>
            ) : (
              <div className="hm-empty-stage">
                <img src={logo} alt="" className="hm-empty-logo" />
                <h2>
                  {localCodexEnabled
                    ? "打开本地视频，或让 Codex / WorkBuddy 直接协同剪辑"
                    : "打开本地视频，开始智能剪辑与配乐"}
                </h2>
                <p>
                  导入素材，预览精剪效果，确认后导出成片或剪映草稿。
                </p>
                <div className="hm-empty-cta">
                  <button type="button" className="hm-btn hm-btn-primary" onClick={handlePickVideo}>
                    + 选择本地视频开始
                  </button>
                  {bootstrap?.agent_bridge_enabled !== false && (
                    <button
                      type="button"
                      className="hm-btn"
                      onClick={() => agentDialogRef.current?.showModal()}
                    >
                      配置 Codex / WorkBuddy
                    </button>
                  )}
                </div>
              </div>
            )}
          </div>

          <PlayerControls
            time={playheadMs}
            duration={totalDurationMs}
            playing={isPlaying}
            seek={seekToTimelineMs}
            toggle={togglePlayback}
            enabled={!!primaryMediaUrl}
            vuLevel={liveVuLevel}
            auditionMode={auditionMode}
            onChangeAuditionMode={setAuditionMode}
            disabledActions={Boolean(busyTask)}
          />
        </main>
        }
        properties={
        /* RIGHT DOCK */
        <aside className="hm-dock hm-right-dock" aria-label="AI 协同与属性检查器">
          <div className="hm-segmented-tabs" role="tablist" aria-label="协同与属性">
            <button type="button" role="tab" aria-selected={rightTab === "inspector"}
              className={"hm-seg-tab" + (rightTab === "inspector" ? " is-active" : "")}
              onClick={() => setRightTab("inspector")}>
              <Icon name="panel" size={16} />属性
            </button>
            <button type="button" role="tab" aria-selected={rightTab === "ai"}
              className={"hm-seg-tab" + (rightTab === "ai" ? " is-active" : "")}
              onClick={() => setRightTab("ai")}>
              <Icon name="magic" size={16} />AI 协同
              {pendingDrafts.length > 0 && <span className="hm-count-pill">{pendingDrafts.length}</span>}
            </button>
          </div>

          <div className="hm-dock-scroll" role="tabpanel"
            key={rightTab === "inspector" ? (selection ? (selection.kind === "score_cue" ? `score:${selection.index}` : selection.id) : "overview") : "ai"}>
            {rightTab === "ai" && (
              <div className="hm-pane-stack">
                {project && (
                  <ReviewNotesPanel
                    projectPath={projectPath}
                    notes={project.review_notes || []}
                    playheadMs={playheadMs}
                    defaultRange={loopEnabled && loopRange ? loopRange : null}
                    defaultTarget={
                      selection && "id" in selection
                        ? { type: selection.kind, id: selection.id }
                        : null
                    }
                    quickOpen={quickNoteOpen}
                    onCloseQuick={() => setQuickNoteOpen(false)}
                    onJumpMs={(ms) => seekToTimelineMs(ms)}
                    onAddNote={async (payload) => {
                      await runAction(
                        "保存审片批注",
                        () =>
                          invoke<EditorActionResult>("editor_review_add", {
                            startMs: payload.startMs,
                            endMs: payload.endMs,
                            targetType: payload.targetType,
                            targetId: payload.targetId,
                            category: payload.category,
                            comment: payload.comment,
                            author: "human",
                          }),
                        (res) => applyResult(res, "审片批注已保存"),
                      );
                    }}
                    onResolveNote={async (noteId, status) => {
                      await runAction(
                        "更新批注状态",
                        () => invoke<EditorActionResult>("editor_review_resolve", { noteId, status }),
                        (res) => applyResult(res, "批注状态已更新"),
                      );
                    }}
                    onCopyPendingSummary={(text) => {
                      void copySnippet("review-notes", text);
                    }}
                    onSendToAi={(openNotes) => {
                      const ids = openNotes.map((n) => n.note_id).join(", ");
                      const prompt = `请使用 huimeng edit review list --status open 读取以下未处理批注并按 ID 提交返修草案：工程=${projectPath || "-"}，note_ids=[${ids}]`;
                      void copySnippet("review-notes", prompt);
                      notifyOk(`已复制 ${openNotes.length} 条待改批注并打开 AI 协同入口`);
                      agentDialogRef.current?.showModal();
                    }}
                  />
                )}
                {project && (
                  <AiCopilotPanel
                    projectName={project.name}
                    playheadMs={playheadMs}
                    selectedClipId={selection && "id" in selection ? selection.id : null}
                    selectedClipCount={selection ? 1 : 0}
                    referencedCueIndex={
                      referencedScoreCueIndex !== null && project.score_plan?.cues?.[referencedScoreCueIndex]
                        ? referencedScoreCueIndex
                        : null
                    }
                    referencedCue={
                      referencedScoreCueIndex !== null
                        ? project.score_plan?.cues?.[referencedScoreCueIndex] ?? null
                        : null
                    }
                    busy={Boolean(busyTask)}
                    onClearReference={() => setReferencedScoreCueIndex(null)}
                    onInspectReference={(index) => {
                      setSelection({ kind: "score_cue", index });
                      setRightTab("inspector");
                    }}
                    onSplitPlayhead={handleSplitAtPlayhead}
                    onAnalyzeRhythm={() => void handleAnalyzeRhythm()}
                    onSmartPolish={() => handleSmartPolish()}
                    onPlanEpisodeScore={() => void handlePlanEpisodeScore()}
                    onAuditionCue={handleAuditionScoreCue}
                    onUpdateCue={handleCopilotUpdateCue}
                    onOpenAgentConnector={() => agentDialogRef.current?.showModal()}
                    localCodexEnabled={localCodexEnabled}
                    onNotifyOk={notifyOk}
                  />
                )}
                {project && (
                  <ProjectScoreCard
                    totalDurationMs={totalDurationMs}
                    scorePlan={project.score_plan}
                    projectScore={project.project_score}
                    epScoreMaxCues={epScoreMaxCues}
                    epScoreReuseMode={epScoreReuseMode}
                    epScorePlan={epScorePlan}
                    epScoreSelected={epScoreSelected}
                    scoreConfigured={Boolean(scoreStatus?.configured)}
                    busy={Boolean(busyTask)}
                    onChangeMaxCues={setEpScoreMaxCues}
                    onChangeReuseMode={setEpScoreReuseMode}
                    onToggleEpCue={(jobId, checked) =>
                      setEpScoreSelected((prev) => ({ ...prev, [jobId]: checked }))
                    }
                    onPlanEpisode={() => void handlePlanEpisodeScore()}
                    onRunBatch={() => void handleRunEpisodeScoreBatch()}
                    onEditCues={() => {
                      setSelection({ kind: "score_cue", index: 0 });
                      setRightTab("inspector");
                    }}
                    onSaveProfile={handleSaveProjectScore}
                  />
                )}
                {polishFailure && <div className="hm-draft-card" role="alert">
                  <p className="hm-draft-warn">{polishFailure}</p>
                  <button type="button" className="hm-btn hm-btn-sm" disabled={!!busyTask}
                    onClick={() => handleSmartPolish()}>重试一键精剪</button>
                </div>}
                {polishReport && <div className="hm-draft-card">
                  <strong>已保留原片</strong>
                  <p className="hm-draft-summary">{polishReport.summary}</p>
                  {polishReport.warnings?.map((warning, i) => <p key={i} className="hm-draft-warn">{warning}</p>)}
                  {polishReport.plan && (
                    <SmartDraftDetail
                      plan={polishReport.plan}
                      seek={seekToTimelineMs}
                      localCodexEnabled={localCodexEnabled}
                    />
                  )}
                </div>}
                {pendingDrafts.length > 0 ? (
                  <section className="hm-sub-section">
                    <h3>待审草案（{pendingDrafts.length}）</h3>
                    <ul className="hm-draft-list">
                      {pendingDrafts.map((draft) => {
                        const isPinned = pinnedDraftId === draft.draft_id;
                        const isPreviewing = activePreviewDraft?.draft_id === draft.draft_id;
                        const plan = smartPlan(draft);
                        const outdated = draft.base_revision !== project?.revision;
                        return (
                        <li
                          key={draft.draft_id}
                          className={`hm-draft-card ${isPreviewing ? "is-previewing" : ""}`}
                          onMouseEnter={() => setHoveredDraftId(draft.draft_id)}
                          onMouseLeave={() =>
                            setHoveredDraftId((cur) => (cur === draft.draft_id ? null : cur))
                          }
                        >
                          {!plan && <div className="hm-draft-meta">
                            <span className="hm-author-tag">{draft.author}</span>
                            <span>
                              rev {draft.base_revision} · {draft.ops.length} 项操作
                            </span>
                          </div>}
                          <p className="hm-draft-summary">{draft.summary}</p>
                          {draft.warnings.length > 0 && (
                            <p className="hm-draft-warn">{draft.warnings.join("；")}</p>
                          )}
                          {plan && !outdated && (
                            <SmartDraftDetail
                              plan={plan}
                              localCodexEnabled={localCodexEnabled}
                              seek={ms => {
                            cancelPlayback();
                            setPinnedDraftId(draft.draft_id);
                            seekToTimelineMs(ms);
                          }} />
                          )}
                          {plan && outdated && <p className="hm-draft-warn">时间轴已改变，请重新运行一键精剪。</p>}
                          <div className="hm-draft-actions">
                            <button
                              type="button"
                              className={`hm-btn hm-btn-sm ${!plan && isPinned ? "hm-btn-accent" : ""}`}
                              disabled={!!busyTask || (!!plan && outdated)}
                              aria-pressed={plan ? undefined : isPinned}
                              onClick={() => plan ? previewPolish(draft) :
                                setPinnedDraftId((cur) =>
                                  cur === draft.draft_id ? null : draft.draft_id,
                                )
                              }
                              title={plan ? "播放精剪后的成片，保留当前工程" : "在时间轴预览此草案效果"}
                            >
                              <Icon name="eye" size={14} />{plan ? "预览效果" : isPinned ? "预览中" : "预览"}
                            </button>
                            {plan ? (
                              <button type="button" className="hm-btn hm-btn-sm hm-btn-primary hm-flex-1"
                                disabled={!!busyTask || outdated} onClick={() => applyPolish(draft)}>
                                {redoPolish === draft ? "重做精剪" : "确认应用"}
                              </button>
                            ) : <button
                              type="button"
                              className="hm-btn hm-btn-sm hm-btn-primary hm-flex-1"
                              disabled={Boolean(busyTask)}
                              onClick={() =>
                                void runAction(
                                  "采纳草案",
                                  () =>
                                    invoke<EditorActionResult>("editor_apply_draft", {
                                      draftId: draft.draft_id,
                                    }),
                                  (res) =>
                                    applyResult(
                                      res,
                                      `已采纳「${draft.summary}」(rev ${res.project.revision})`,
                                    ),
                                )
                              }
                            >
                              采纳应用
                            </button>}
                            <button
                              type="button"
                              className="hm-btn hm-btn-sm"
                              disabled={Boolean(busyTask)}
                              onClick={() =>
                                void runAction(
                                  "忽略草案",
                                  () =>
                                    invoke<EditorActionResult>("editor_discard_draft", {
                                      draftId: draft.draft_id,
                                    }),
                                  (res) => applyResult(res, `已忽略草案`),
                                )
                              }
                            >
                              忽略
                            </button>
                          </div>
                        </li>
                        );
                      })}
                    </ul>
                  </section>
                ) : polishReport || polishFailure ? null : (
                  <div className="hm-standby-bar">
                    <span className="hm-live-dot is-alive" aria-hidden="true" />
                    <span>等待草案，可运行「一键精剪」或连接 Agent。</span>
                  </div>
                )}

                {project && ((project.last_analysis && project.findings.length > 0) || typoCount > 0) && (
                  <section className="hm-sub-section">
                    <h3>素材问题</h3>
                    <ul className="hm-compact-list">
                      {project.last_analysis && project.findings.map((f) => (
                        <li key={f.finding_id}>
                          <button
                            type="button"
                            className="hm-finding-item"
                            title={f.message}
                            onClick={() => seekToTimelineMs(f.start_ms)}
                          >
                            <span className={`hm-tag ${f.safe_to_trim && !f.in_speech ? "is-safe" : "is-warn"}`}>
                              {f.in_speech ? "保护对白" : f.safe_to_trim ? "可裁剪" : "待复核"}
                            </span>
                            <span className="hm-ellipsis">
                              {formatClock(f.start_ms)} · {({
                                black_frame: "黑屏",
                                freeze_frame: "画面卡顿",
                                glitch_subshot: "疑似夹帧",
                                leading_silence: "开头静音",
                                trailing_silence: "结尾静音",
                                duplicate_subshot: "重复片段",
                              } as Record<string, string>)[f.kind] ?? f.message}
                            </span>
                          </button>
                        </li>
                      ))}
                      {typoCount > 0 && (
                        <li>
                          <button type="button" className="hm-finding-item" onClick={() => {
                            setLeftTab("subtitle");
                            const first = project.subtitles.find(cue => cue.typo_hint);
                            if (first) selectSubtitle(first);
                          }}>
                            <span className="hm-tag is-warn">字幕</span>
                            <span>{typoCount} 处疑似错字，点击核对</span>
                          </button>
                        </li>
                      )}
                    </ul>
                  </section>
                )}

                {(project?.last_render || project?.last_jianying_export) && (
                  <section className="hm-sub-section">
                    <h3>最近导出</h3>
                    {project.last_render?.audit_passed === false && (
                      <p className="hm-draft-warn">成片时长或响度需要复核，请查看下方质检数据。</p>
                    )}
                    {project.last_render?.hf_hiss_warning && (
                      <p className="hm-draft-warn">{project.last_render.hf_hiss_warning}</p>
                    )}
                    <div className="hm-receipt-stack">
                      {project.last_render && (
                        <div className="hm-receipt-card">
                          <div>
                            <strong>成片 MP4</strong>
                            <p title={project.last_render.output_path}>{baseName(project.last_render.output_path)}</p>
                          </div>
                          <button
                            type="button"
                            className="hm-btn hm-btn-sm"
                            onClick={() =>
                              void invoke("editor_reveal_path", {
                                path: project.last_render!.output_path,
                              })
                            }
                          >
                            打开位置
                          </button>
                        </div>
                      )}
                      {project.last_jianying_export && (
                        <div className="hm-receipt-card">
                          <div>
                            <strong>剪映草稿</strong>
                            <p>{project.last_jianying_export.draft_name}</p>
                          </div>
                          <button
                            type="button"
                            className="hm-btn hm-btn-sm"
                            onClick={() =>
                              void invoke("editor_reveal_path", {
                                path: project.last_jianying_export!.draft_dir,
                              })
                            }
                          >
                            查看草稿
                          </button>
                        </div>
                      )}
                    </div>
                  </section>
                )}

                {project && (project.last_analysis || project.last_render ||
                  project.last_stems_export || project.last_clips_zip_export) && (
                  <details className="hm-media-fold">
                    <summary>高级 · 质检数据与素材包</summary>
                    <div className="hm-pane-stack">
                      {project.last_analysis && (
                        <div className="hm-metrics-strip">
                          <div className="hm-metric-cell">
                            <span>镜头数</span>
                            <strong>{project.last_analysis.shots.length}</strong>
                          </div>
                          <div className="hm-metric-cell">
                            <span>可裁剪 / 保护对白</span>
                            <strong>
                              {safeWasteCount} / {protectedCount}
                            </strong>
                          </div>
                          <div className="hm-metric-cell">
                            <span>字幕 / 疑似错字</span>
                            <strong>
                              {project.subtitles.length} / {typoCount}
                            </strong>
                          </div>
                          <div className="hm-metric-cell">
                            <span>响度 · 素材 / 目标</span>
                            <strong>
                              {project.last_analysis.measured_lufs != null
                                ? `${project.last_analysis.measured_lufs.toFixed(1)}`
                                : "--"}{" "}
                              / {targetLufs.toFixed(0)} LUFS
                            </strong>
                          </div>
                        </div>
                      )}
                      {project.last_render && (
                        <div className="hm-metrics-strip">
                          <div className="hm-metric-cell">
                            <span>成片时长</span>
                            <strong>{formatClock(project.last_render.decoded_duration_ms)}</strong>
                          </div>
                          <div className="hm-metric-cell">
                            <span>成片响度</span>
                            <strong>{project.last_render.integrated_lufs != null
                              ? `${project.last_render.integrated_lufs.toFixed(1)} LUFS`
                              : "未测得"}</strong>
                          </div>
                          <div className="hm-metric-cell hm-span-2">
                            <span>编码器</span>
                            <strong>{project.last_render.encoder_used}</strong>
                          </div>
                          {project.last_render.quiet_hf_hiss_p10_dbfs != null && (
                            <div className="hm-metric-cell hm-span-2">
                              <span>安静段底噪</span>
                              <strong>{project.last_render.quiet_hf_hiss_p10_dbfs.toFixed(1)} dBFS</strong>
                            </div>
                          )}
                        </div>
                      )}
                      {project.last_stems_export && (
                        <div className="hm-receipt-card">
                          <div>
                            <strong>音频分轨包 ZIP</strong>
                            <p>
                              {project.last_stems_export.format.toUpperCase()} ·{" "}
                              {project.last_stems_export.stem_count} 个文件 ·{" "}
                              {formatBytes(project.last_stems_export.total_size_bytes)}
                            </p>
                          </div>
                          <button
                            type="button"
                            className="hm-btn hm-btn-sm"
                            onClick={() =>
                              void invoke("editor_reveal_path", {
                                path: project.last_stems_export!.zip_path,
                              })
                            }
                          >
                            打开位置
                          </button>
                        </div>
                      )}
                      {project.last_clips_zip_export && (
                        <div className="hm-receipt-card">
                          <div>
                            <strong>分镜视频包 ZIP</strong>
                            <p>
                              {project.last_clips_zip_export.encoder_used} ·{" "}
                              {project.last_clips_zip_export.clip_count} 个分镜 ·{" "}
                              {formatBytes(project.last_clips_zip_export.total_size_bytes)}
                            </p>
                          </div>
                          <button
                            type="button"
                            className="hm-btn hm-btn-sm"
                            onClick={() =>
                              void invoke("editor_reveal_path", {
                                path: project.last_clips_zip_export!.zip_path,
                              })
                            }
                          >
                            打开位置
                          </button>
                        </div>
                      )}
                    </div>
                  </details>
                )}
              </div>
            )}

            {rightTab === "inspector" && (
              <div className="hm-pane-stack">
                {selection && (
                  <button type="button" className="hm-link-btn hm-back-overview" onClick={() => setSelection(null)}>
                    <Icon name="back" size={14} />工程概览
                  </button>
                )}
                {selection?.kind === "score_cue" && project?.score_plan && (
                  <ScoreInspector
                    plan={project.score_plan}
                    selectedIndex={selection.index}
                    totalDurationMs={totalDurationMs}
                    playheadMs={playheadMs}
                    busy={Boolean(busyTask)}
                    onSelectIndex={(index, seekMs) => {
                      setSelection({ kind: "score_cue", index });
                      if (seekMs != null) seekToTimelineMs(seekMs);
                    }}
                    onAudition={handleAuditionScoreCue}
                    onReference={(index) => {
                      setReferencedScoreCueIndex(index);
                      setRightTab("ai");
                    }}
                    onSavePlan={handleSaveScorePlan}
                  />
                )}
                {selectedOverlay && project && (
                  <OverlayForm key={JSON.stringify(selectedOverlay)} frame={project} initial={selectedOverlay}
                    time={playheadMs} duration={totalDurationMs} busy={!!busyTask}
                    save={saveOverlay} remove={handleRemoveSelectedOverlay} onGrid={setHoveringGrid} />
                )}

                {selectedSubtitle && (
                  <div className="hm-pane-stack">
                    <div className="hm-inspector-head">
                      <h3>台词字幕属性</h3>
                      <span className="hm-meta-chip">
                        {formatClock(selectedSubtitle.start_ms)} -{" "}
                        {formatClock(selectedSubtitle.end_ms)}
                      </span>
                    </div>

                    <label className="hm-field">字幕角色
                      <select value={inspSubRole} onChange={(e) => setInspSubRole(e.target.value)}>
                        <Options items={roles} />
                      </select>
                    </label>
                    <label className="hm-field" htmlFor="insp-sub-text">
                      <span>台词文本</span>
                      <textarea
                        id="insp-sub-text"
                        rows={3}
                        value={inspSubText}
                        onChange={(e) => setInspSubText(e.target.value)}
                      />
                    </label>

                    {selectedSubtitle.typo_hint && (
                      <div className="hm-typo-callout">
                        <div>
                          疑似错字：「{selectedSubtitle.typo_hint.wrong_term}」→「
                          {selectedSubtitle.typo_hint.suggested_term}」
                        </div>
                        <button
                          type="button"
                          className="hm-btn hm-btn-sm"
                          onClick={() =>
                            setInspSubText((prev) =>
                              prev.replace(
                                selectedSubtitle.typo_hint!.wrong_term,
                                selectedSubtitle.typo_hint!.suggested_term,
                              ),
                            )
                          }
                        >
                          填入建议词
                        </button>
                      </div>
                    )}

                    <button
                      type="button"
                      className="hm-btn hm-btn-primary hm-btn-full"
                      disabled={Boolean(busyTask) || !inspSubText.trim()}
                      onClick={() => void handleSaveSubtitle(selectedSubtitle.cue_id, inspSubText, inspSubRole)}
                    >
                      保存字幕修改
                    </button>
                  </div>
                )}

                {selectedClip && (
                  <div className="hm-pane-stack">
                    <div className="hm-inspector-head">
                      <h3>视频片段属性</h3>
                      <span className="hm-meta-chip">{selectedClip.clip_id}</span>
                    </div>

                    <TrimInspector key={selectedClip.clip_id + ":" + project?.revision}
                      target={makeTrimTarget("video", selectedClip, project?.source_media.find((m) => m.media_id === selectedClip.media_id)?.duration_ms)}
                      disabled={!!busyTask || selectedClip.locked || !!vTrack?.locked} commit={commitTrim} />
                    <div className="hm-metrics-strip">
                      <div className="hm-metric-cell hm-span-2">
                        <span>文件名</span>
                        <strong className="hm-ellipsis">{selectedClip.label}</strong>
                      </div>
                      <div className="hm-metric-cell">
                        <span>轨道入点 / 出点</span>
                        <strong>
                          {(selectedClip.start_ms / 1000).toFixed(3)}s /{" "}
                          {((selectedClip.start_ms + selectedClip.duration_ms) / 1000).toFixed(3)}s
                        </strong>
                      </div>
                      <div className="hm-metric-cell">
                        <span>源片入点 / 时长</span>
                        <strong>
                          {formatClock(selectedClip.source_in_ms)} /{" "}
                          {formatClock(selectedClip.duration_ms)}
                        </strong>
                      </div>
                    </div>

                    <button
                      type="button"
                      className={`hm-btn hm-btn-full ${selectedClip.locked ? "hm-btn-accent" : ""}`}
                      disabled={Boolean(busyTask)}
                      onClick={() =>
                        void runAction(
                          "切换片段锁",
                          () =>
                            invoke<EditorActionResult>("editor_toggle_clip_lock", {
                              clipId: selectedClip.clip_id,
                              locked: !selectedClip.locked,
                            }),
                          (res) =>
                            applyResult(
                              res,
                              selectedClip.locked ? "已解锁片段" : "已锁定片段（Agent 不可改动）",
                            ),
                        )
                      }
                    >
                      <Icon name={selectedClip.locked ? "lock" : "unlock"} size={15} />
                      {selectedClip.locked ? "解锁片段" : "锁定片段，防止 AI 修改"}
                    </button>

                    <button
                      type="button"
                      className="hm-btn hm-btn-full"
                      disabled={
                        Boolean(busyTask) ||
                        selectedClip.locked ||
                        Boolean(vTrack?.locked) ||
                        !(
                          playheadMs > selectedClip.start_ms + 100 &&
                          playheadMs + 100 < selectedClip.start_ms + selectedClip.duration_ms
                        )
                      }
                      onClick={handleSplitAtPlayhead}
                    >
                      <Icon name="split" size={15} />在播放头分割 ({formatClock(playheadMs)})
                    </button>
                  </div>
                )}

                {selectedAudioClip && (
                  <div className="hm-pane-stack">
                    <div className="hm-inspector-head">
                      <h3>{selectedAudioClip.track_id === "a3" ? "配乐片段属性" : "配音片段属性"}</h3>
                      <span className="hm-meta-chip">
                        {selectedAudioClip.track_id.toUpperCase()}
                      </span>
                    </div>

                    <TrimInspector key={selectedAudioClip.clip_id + ":" + project?.revision}
                      target={makeTrimTarget("audio", selectedAudioClip, selectedAudioClip.source_duration_ms)}
                      disabled={!!busyTask || selectedAudioClip.locked} commit={commitTrim} />
                    <div className="hm-metrics-strip">
                      <div className="hm-metric-cell hm-span-2">
                        <span>内容 / 名称</span>
                        <strong className="hm-ellipsis">{selectedAudioClip.label}</strong>
                      </div>
                      <div className="hm-metric-cell">
                        <span>时间轴区间</span>
                        <strong>
                          {formatClock(selectedAudioClip.start_ms)} -{" "}
                          {formatClock(selectedAudioClip.start_ms + selectedAudioClip.duration_ms)}
                        </strong>
                      </div>
                      <div className="hm-metric-cell">
                        <span>音色 / 来源</span>
                        <strong>
                          {selectedAudioClip.voice_name || selectedAudioClip.provider || "本地音频"}
                        </strong>
                      </div>
                    </div>

                    <label className="hm-mix-row" htmlFor="insp-audio-vol">
                      <div className="hm-mix-head">
                        <span>片段音量</span>
                        <strong>{inspAudioVolPct}%</strong>
                      </div>
                      <input
                        id="insp-audio-vol"
                        type="range"
                        min={0}
                        max={200}
                        step={5}
                        value={inspAudioVolPct}
                        disabled={selectedAudioClip.locked}
                        onChange={(e) => setInspAudioVolPct(Number(e.target.value))}
                      />
                    </label>

                    <details className="hm-media-fold" key={selectedAudioClip.clip_id}>
                      <summary>高级 · 淡入淡出与音量包络</summary>
                      <div className="hm-pane-stack">
                        <div className="hm-time-pair">
                          <label className="hm-field" htmlFor="insp-audio-fade-in">
                            <span>淡入（毫秒）</span>
                            <input
                              id="insp-audio-fade-in"
                              type="number"
                              min={0}
                              step={50}
                              value={inspAudioFadeInMs}
                              disabled={selectedAudioClip.locked}
                              onChange={(e) => setInspAudioFadeInMs(e.target.value)}
                            />
                          </label>
                          <label className="hm-field" htmlFor="insp-audio-fade-out">
                            <span>淡出（毫秒）</span>
                            <input
                              id="insp-audio-fade-out"
                              type="number"
                              min={0}
                              step={50}
                              value={inspAudioFadeOutMs}
                              disabled={selectedAudioClip.locked}
                              onChange={(e) => setInspAudioFadeOutMs(e.target.value)}
                            />
                          </label>
                        </div>

                        <div className="hm-provider-status">
                          已有 {(selectedAudioClip.gain_points || []).length} 个音量关键帧。
                          双击音频片段添加，拖动圆点调节，双击或右键圆点删除。
                        </div>

                        <div className="hm-action-pair">
                          <button
                            type="button"
                            className="hm-btn hm-btn-sm hm-flex-1"
                            disabled={Boolean(busyTask) || selectedAudioClip.locked}
                            onClick={handleAddGainPointAtPlayhead}
                            title="快捷键 K"
                          >
                            添加关键帧 (K)
                          </button>
                          <button
                            type="button"
                            className="hm-btn hm-btn-sm"
                            disabled={Boolean(busyTask) || selectedAudioClip.locked}
                            onClick={handleResetAudioEnvelope}
                          >
                            重置曲线
                          </button>
                        </div>
                      </div>
                    </details>
                    <div className="hm-action-pair">
                      <button
                        type="button"
                        className="hm-btn hm-btn-primary hm-flex-1"
                        disabled={Boolean(busyTask) || selectedAudioClip.locked}
                        onClick={handleSaveInspectorAudioEnvelope}
                      >
                        保存设置
                      </button>
                      <button
                        type="button"
                        className="hm-btn"
                        onClick={() => previewAudioClip(selectedAudioClip)}
                      >
                        ▶ 试听
                      </button>
                      <button
                        type="button"
                        className="hm-btn hm-btn-danger"
                        disabled={Boolean(busyTask) || selectedAudioClip.locked}
                        onClick={handleRemoveSelectedAudio}
                      >
                        删除
                      </button>
                    </div>
                  </div>
                )}

                {selectedMarker && (
                  <div className="hm-pane-stack">
                    <div className="hm-inspector-head">
                      <h3>时间轴标记属性</h3>
                      <span className="hm-meta-chip">{formatClock(selectedMarker.at_ms)}</span>
                    </div>

                    <label className="hm-field" htmlFor="insp-marker-label">
                      <span>标记名称</span>
                      <input
                        id="insp-marker-label"
                        type="text"
                        maxLength={32}
                        value={inspMarkerLabel}
                        onChange={(e) => setInspMarkerLabel(e.target.value)}
                      />
                    </label>

                    <div className="hm-field">
                      <span>标记颜色</span>
                      <div className="hm-preset-mini-row">
                        {MARKER_COLORS.map((hex) => (
                          <button
                            key={hex}
                            type="button"
                            className={`hm-swatch-dot ${inspMarkerColor === hex ? "is-selected" : ""}`}
                            style={{ backgroundColor: hex, color: "#111" }}
                            onClick={() => setInspMarkerColor(hex)}
                            aria-label={`颜色 ${hex}`}
                          >
                            {inspMarkerColor === hex ? "✓" : ""}
                          </button>
                        ))}
                      </div>
                    </div>

                    <div className="hm-action-pair">
                      <button
                        type="button"
                        className="hm-btn hm-btn-primary hm-flex-1"
                        disabled={Boolean(busyTask)}
                        onClick={handleSaveSelectedMarker}
                      >
                        保存标记
                      </button>
                      <button
                        type="button"
                        className="hm-btn hm-btn-danger"
                        disabled={Boolean(busyTask)}
                        onClick={handleRemoveSelectedMarker}
                      >
                        删除
                      </button>
                    </div>
                  </div>
                )}

                {!selection && project && (
                  <ProjectOverview project={project} duration={totalDurationMs} videoCount={videoClips.length} onTab={openOverviewPanel} />
                )}
              </div>
            )}
          </div>
        </aside>
        }
        timeline={
      /* BOTTOM TIMELINE */
      <section className={"hm-timeline-dock" + (trim ? " is-trimming" : "")} aria-label="多轨时间轴">
        <div className="hm-tl-toolbar">
          <div className="hm-tl-tools-left">
            <button type="button" className="hm-fold-timeline" aria-controls="studio-tracks"
              aria-expanded={!timelineFolded} onClick={() => setTimelineFolded((v) => !v)}
              title={timelineFolded ? "展开时间轴" : "收起时间轴"}>
              <Icon name="down" size={14} />时间轴
            </button>
            <span className="hm-divider" />
            <button
              type="button"
              className="hm-btn hm-btn-ghost hm-btn-sm"
              disabled={!clipUnderPlayhead || Boolean(vTrack?.locked) || Boolean(busyTask)}
              onClick={handleSplitAtPlayhead}
              title="在播放头位置分割视频片段 (S)"
            >
              <Icon name="split" size={16} />分割
            </button>
            <button
              type="button"
              className={`hm-btn hm-btn-sm ${smartSplitOpen ? "hm-btn-accent" : "hm-btn-ghost"}`}
              disabled={!smartSplitTargetClip || Boolean(vTrack?.locked) || Boolean(busyTask)}
              onClick={() => {
                setSmartSplitDisabled({});
                setSmartSplitOpen((v) => !v);
              }}
              title="按镜头切点、剧情划分与标记批量智能分割"
            >
              <Icon name="magic" size={14} />智能分割
            </button>
            <button
              type="button"
              className="hm-btn hm-btn-ghost hm-btn-sm"
              disabled={!selectedClip || selectedClip.locked || Boolean(vTrack?.locked) || Boolean(busyTask)}
              onClick={() => selectedClip && handleTransformClip(selectedClip.clip_id, { flip_horizontal: !selectedClip.flip_horizontal })}
              title="水平镜像当前视频片段"
            >
              镜像
            </button>
            <button
              type="button"
              className="hm-btn hm-btn-ghost hm-btn-sm"
              disabled={!selectedClip || selectedClip.locked || Boolean(vTrack?.locked) || Boolean(busyTask)}
              onClick={() => selectedClip && handleTransformClip(selectedClip.clip_id, { rotation: ((selectedClip.rotation ?? 0) + 90) % 360 })}
              title="顺时针旋转 90°"
            >
              旋转
            </button>
            <button
              type="button"
              className={`hm-btn hm-btn-sm ${vTrack?.locked ? "hm-btn-accent" : "hm-btn-ghost"}`}
              disabled={!vTrack || Boolean(busyTask)}
              onClick={() =>
                vTrack &&
                void runAction(
                  "切换轨道锁",
                  () =>
                    invoke<EditorActionResult>("editor_toggle_track_lock", {
                      trackId: vTrack.track_id,
                      locked: !vTrack.locked,
                    }),
                  (res) => applyResult(res, vTrack.locked ? "已解锁 V1 主画面" : "已锁定 V1 主画面"),
                )
              }
            >
              <Icon name={vTrack?.locked ? "lock" : "unlock"} size={15} />
              {vTrack?.locked ? "解锁主轨" : "锁定主轨"}
            </button>
            <button
              type="button"
              className="hm-btn hm-btn-ghost hm-btn-sm"
              disabled={!selectedOverlay || Boolean(busyTask)}
              onClick={handleRemoveSelectedOverlay}
              title="删除选中的包装 (Delete)"
            >
              <Icon name="trash" size={15} />删除包装
            </button>
            <button
              type="button"
              className="hm-btn hm-btn-ghost hm-btn-sm"
              disabled={!project || Boolean(busyTask)}
              onClick={handleUpsertMarkerAtPlayhead}
              title="在播放头添加时间轴标记 (M)"
            >
              <Icon name="marker" size={15} />标记
            </button>
            <span className="hm-divider" />
            <button
              type="button"
              className="hm-btn hm-btn-ghost hm-btn-sm"
              disabled={!project || totalDurationMs <= 0}
              onClick={handleSetLoopIn}
              title="设置循环试听入点 (I / [)"
            >
              入点 (I)
            </button>
            <button
              type="button"
              className="hm-btn hm-btn-ghost hm-btn-sm"
              disabled={!project || totalDurationMs <= 0}
              onClick={handleSetLoopOut}
              title="设置循环试听出点并启用 (O / ])"
            >
              出点 (O)
            </button>
            <button
              type="button"
              className={`hm-btn hm-btn-sm ${loopEnabled && loopRange ? "hm-btn-accent" : "hm-btn-ghost"}`}
              aria-pressed={Boolean(loopEnabled && loopRange)}
              disabled={!project || totalDurationMs < 300}
              onClick={toggleLoopPlayback}
              title="区间循环试听 (L)"
            >
              <Icon name="loop" size={16} />{loopRange ? `${formatClock(loopRange.startMs)}-${formatClock(loopRange.endMs)}` : "循环"}
            </button>
            {loopRange && (
              <button
                type="button"
                className="hm-btn hm-btn-ghost hm-btn-sm"
                onClick={() => {
                  setLoopEnabled(false);
                  setLoopRange(null);
                }}
                title="清除循环区间"
                aria-label="清除循环区间"
              >
                ×
              </button>
            )}
          </div>

          {trim ? (
            <div role="status" className="hm-trim-status">
              <b>{trim.edge === "left" ? "固定出点" : "固定入点"}</b>
              <span>{trim.edge === "left" ? "入点" : "出点"} {((trim.start + (trim.edge === "left" ? 0 : trim.duration)) / 1000).toFixed(3)} s</span>
              <span>时长 {(trim.duration / 1000).toFixed(3)} s</span>
              <span>{trim.duration > trim.clip.duration_ms ? "+" : ""}{((trim.duration - trim.clip.duration_ms) / 1000).toFixed(3)} s</span>
              <span>{busyTask ? "保存中…" : trim.limit ? "已到可用边界" : trim.snap !== null ? "已吸附" : "松开应用 · Esc 取消"}</span>
            </div>
          ) : null}
          <div className="hm-tl-tools-right">
            <button type="button" className="hm-icon-btn hm-magnet" aria-pressed={snapEnabled}
              title="对齐相邻切点、字幕和播放头，不自动合拢空隙 · 按 Alt 临时关闭" onClick={() => setSnapEnabled((v) => !v)}>
              <Icon name="magnet" size={15} />吸附
            </button>
            <output className="hm-zoom-value" title="滚轮或双指捏合缩放 · Shift + 滚轮横移 · Alt + 滚轮上下滚动轨道">{Math.round(tlZoom * 100)}%</output>
            <button
              type="button"
              className="hm-btn hm-btn-ghost hm-btn-sm"
              disabled={!project || tlZoom <= MIN_ZOOM}
              onClick={() => setTlZoom((z) => Math.max(MIN_ZOOM, z - 0.5))}
              aria-label="缩小时间轴"
            >
              <Icon name="minus" size={15} />
            </button>
            <input
              type="range"
              className="hm-zoom-slider hs-scrub"
              style={{ "--progress": (tlZoom - MIN_ZOOM) / (MAX_ZOOM - MIN_ZOOM) * 100 + "%" } as CSSProperties}
              aria-label="时间轴缩放"
              aria-valuetext={Math.round(tlZoom * 100) + "%"}
              title="在轨道区滚轮或双指捏合缩放 · Shift + 滚轮横移"
              min={MIN_ZOOM}
              max={MAX_ZOOM}
              step={0.01}
              value={tlZoom}
              disabled={!project}
              onChange={(e) => setTlZoom(Number(e.target.value))}
            />
            <button
              type="button"
              className="hm-btn hm-btn-ghost hm-btn-sm"
              disabled={!project || tlZoom >= MAX_ZOOM}
              onClick={() => setTlZoom((z) => Math.min(MAX_ZOOM, z + 0.5))}
              aria-label="放大时间轴"
            >
              <Icon name="add" size={15} />
            </button>
            <button
              type="button"
              className="hm-btn hm-btn-ghost hm-btn-sm"
              disabled={!project}
              onClick={fitTimeline}
              title="显示完整时间轴 (Shift + Z)"
              aria-keyshortcuts="Shift+Z"
            >
              <Icon name="fit" size={16} />适配
            </button>
          </div>
        </div>

        <div className="hm-tl-body" id="studio-tracks">
          <div className="hm-tl-headers">
            <div className="hm-tl-corner"><Icon name="clock" size={14} />{formatClock(playheadMs)}</div>
            {(project?.score_plan?.cues?.length ?? 0) > 0 && (
              <>
                <LaneTitle id="SC" name="配乐决策" variant="score" detail={`${project!.score_plan!.cues.length} 段`} />
                <LaneTitle id="ST" name="剧情划分" variant="story" detail={`${project!.score_plan!.cues.length} 场`} />
              </>
            )}
            {showMarkerLane && <LaneTitle id="M1" name="标记" detail={(project?.markers?.length ?? 0) + " 个"} />}
            <LaneTitle id="T1" name="包装" detail={(project?.overlays.length ?? 0) + " 条"} />
            <LaneTitle id="C1" name="字幕" detail={(project?.subtitles.length ?? 0) + " 条"} />
            <LaneTitle id="V1" name="画面" detail={videoClips.length + " 段"} />
            {(() => {
              const a1Meta = project?.audio_tracks?.find((t) => t.track_id === "a1");
              const a1Muted = Boolean(a1Meta?.muted || effectiveMix.mute_original_audio);
              return (
                <AudioLaneHeader
                  id="A1"
                  name="原声"
                  detail={project?.last_analysis?.measured_lufs != null ? project.last_analysis.measured_lufs.toFixed(1) + " LUFS" : undefined}
                  muted={a1Muted}
                  solo={Boolean(a1Meta?.solo)}
                  locked={Boolean(vTrack?.locked || a1Meta?.locked)}
                  volume={effectiveMix.original_volume}
                  disabled={!project || Boolean(busyTask)}
                  onToggleMute={() => handleUpdateAudioTrack("a1", { muted: !a1Muted })}
                  onToggleSolo={() => handleUpdateAudioTrack("a1", { solo: !a1Meta?.solo })}
                  onDetach={() => handleDetachOriginalAudio(selectedClip?.clip_id)}
                  onChangeVolume={(v) => handleUpdateAudioTrack("a1", { volume: v })}
                />
              );
            })()}
            {audioLanes.map(({ id, clips }) => {
              const meta = project?.audio_tracks?.find((t) => t.track_id === id);
              const vol = id === "a2" ? effectiveMix.dub_volume : effectiveMix.bgm_volume;
              return (
                <AudioLaneHeader
                  key={id}
                  id={id === "a2" ? "A2" : "A3"}
                  name={id === "a2" ? "配音" : "配乐"}
                  detail={clips.length + (id === "a2" ? " 条" : " 首")}
                  muted={Boolean(meta?.muted)}
                  solo={Boolean(meta?.solo)}
                  locked={Boolean(meta?.locked)}
                  showLock
                  volume={vol}
                  disabled={!project || Boolean(busyTask)}
                  onToggleMute={() => handleUpdateAudioTrack(id, { muted: !meta?.muted })}
                  onToggleSolo={() => handleUpdateAudioTrack(id, { solo: !meta?.solo })}
                  onToggleLock={() => handleUpdateAudioTrack(id, { locked: !meta?.locked })}
                  onChangeVolume={(v) => handleUpdateAudioTrack(id, { volume: v })}
                />
              );
            })}
          </div>
          <div className="hm-tl-scroll" ref={tlScrollRef}>
            <div
              className="hm-tl-canvas"
              onPointerDown={(e) => {
                if (e.target instanceof HTMLElement && e.target.classList.contains("hm-lane")) {
                  setSelection(null);
                  startTimelineScrub(e);
                }
              }}
              onPointerMove={moveTimelineScrub}
              ref={tlCanvasRef}
              style={{ width: rulerWidth }}
            >
              {/* Adaptive Time Ruler + Loop Band */}
              <div
                className="hm-tl-ruler"
                onPointerDown={startTimelineScrub}
                onPointerMove={moveTimelineScrub}
                role="slider"
                aria-label="时间轴播放头标尺"
                aria-valuemin={0}
                aria-valuemax={Math.max(100, totalDurationMs)}
                aria-valuenow={Math.round(playheadMs)}
                tabIndex={0}
              >
                <TimeRulerCanvas durationMs={rulerDuration} widthPx={rulerWidth} />
                {loopRange && totalDurationMs > 0 && (
                  <div
                    className={`hm-loop-band ${loopEnabled ? "is-active" : ""}`}
                    style={{
                      left: `${(loopRange.startMs / totalDurationMs) * trackCanvasWidth}px`,
                      width: `${Math.max(6, ((loopRange.endMs - loopRange.startMs) / totalDurationMs) * trackCanvasWidth)}px`,
                    }}
                    title={`循环区间 ${formatClock(loopRange.startMs)} - ${formatClock(loopRange.endMs)}`}
                  />
                )}
              </div>

              {(project?.score_plan?.cues?.length ?? 0) > 0 && project?.score_plan && (
                <ScoreRail
                  cues={project.score_plan.cues}
                  totalDurationMs={totalDurationMs}
                  trackCanvasWidth={trackCanvasWidth}
                  selectedIndex={selection?.kind === "score_cue" ? selection.index : null}
                  busy={Boolean(busyTask)}
                  onSelectCue={(index, seekMs) => {
                    setSelection({ kind: "score_cue", index });
                    setRightTab("inspector");
                    seekToTimelineMs(seekMs);
                  }}
                  onCommitCues={(nextCues) => {
                    if (project.score_plan) {
                      void handleSaveScorePlan({ ...project.score_plan, cues: nextCues });
                    }
                  }}
                />
              )}

              {showMarkerLane && (
                <div className="hm-lane hm-lane-m1">
                  {(project?.markers || []).map((mk) => {
                    const leftPx = totalDurationMs ? (mk.at_ms / totalDurationMs) * trackCanvasWidth : 0;
                    return (
                      <button
                        key={mk.marker_id}
                        type="button"
                        className={`hm-marker-pin ${selectedId === mk.marker_id ? "is-selected" : ""}`}
                        style={{ left: `${leftPx}px`, borderColor: mk.color }}
                        onClick={() => {
                          setSelection({ kind: "marker", id: mk.marker_id });
                          setRightTab("inspector");
                          seekToTimelineMs(mk.at_ms);
                        }}
                        title={`${mk.label} (${formatClock(mk.at_ms)})`}
                      >
                        <span className="hm-marker-dot" style={{ backgroundColor: mk.color }} />
                        <span className="hm-ellipsis">{mk.label}</span>
                      </button>
                    );
                  })}
                  {activePreviewDraft &&
                    totalDurationMs > 0 &&
                    activePreviewDraft.ops
                      .filter((op) => op.op === "upsert_marker")
                      .map((op, i) => {
                        const atMs = Number(op.at_ms || 0);
                        const leftPx = (atMs / totalDurationMs) * trackCanvasWidth;
                        return (
                          <div
                            key={`prev-mk-${i}`}
                            className="hm-draft-preview-block is-marker"
                            style={{ left: `${leftPx}px`, width: "68px" }}
                            title={`草案预览标记：${String(op.label || "标记")}`}
                          >
                            +{String(op.label || "标记")}
                          </div>
                        );
                      })}
                </div>
              )}

              {/* T1 Overlays */}
              <div className="hm-lane hm-lane-t1">
                {(project?.overlays || []).map((ov) => {
                  const tint = ov.design && project ? ov.design.theme_overrides.accent_color ||
                    project.packaging.theme_overrides.accent_color ||
                    catalog.packs[ov.design.pack_code || project.packaging.pack_code].config.palette.accent_color : ov.bg_color;
                  const leftPx = totalDurationMs
                    ? (ov.start_ms / totalDurationMs) * trackCanvasWidth
                    : 0;
                  const widthPx = totalDurationMs
                    ? Math.max(2, ((ov.end_ms - ov.start_ms) / totalDurationMs) * trackCanvasWidth)
                    : 32;
                  return (
                    <button
                      key={ov.overlay_id}
                      type="button"
                      aria-label={ov.text}
                      className={`hm-tl-overlay ${widthPx < 54 ? "is-compact" : ""} ${selectedId === ov.overlay_id ? "is-selected" : ""}`}
                      style={{
                        left: `${leftPx}px`,
                        width: `${widthPx}px`,
                        borderColor: tint,
                        "--hm-card": tint,
                      } as CSSProperties}
                      onClick={() => selectOverlay(ov)}
                      title={`${ov.text} (${formatClock(ov.start_ms)} - ${formatClock(ov.end_ms)})`}
                    >
                      <span
                        className="hm-ov-swatch"
                        style={{ backgroundColor: tint }}
                        aria-hidden="true"
                      />
                      {widthPx >= 54 && <span className="hm-ellipsis">{ov.text}</span>}
                    </button>
                  );
                })}
                {totalDurationMs > 0 && introPreview.map(({ item }) =>
                  <div key={"intro:" + item.overlay_id} className="hm-draft-preview-block is-overlay"
                    style={{ left: item.start_ms / totalDurationMs * trackCanvasWidth,
                      width: (item.end_ms - item.start_ms) / totalDurationMs * trackCanvasWidth }}
                    title={(item.slot_type === "plot_caption" ? "拟添加场景介绍卡：" : "拟添加人物登场卡：") + item.text}>+{item.text}</div>
                )}
                {activePreviewDraft &&
                  totalDurationMs > 0 &&
                  activePreviewDraft.ops
                    .filter((op) => op.op === "add_overlay")
                    .map((op, i) => {
                      const s = Number(op.start_ms || 0);
                      const e = Math.max(s + 100, Number(op.end_ms || s + 1000));
                      return (
                        <div
                          key={`prev-ov-${i}`}
                          className="hm-draft-preview-block is-overlay"
                          style={{
                            left: `${(s / totalDurationMs) * trackCanvasWidth}px`,
                            width: `${Math.max(22, ((e - s) / totalDurationMs) * trackCanvasWidth)}px`,
                          }}
                          title={`草案新增包装：${String(op.text || "")}`}
                        >
                          +{String(op.text || "花字")}
                        </div>
                      );
                    })}
              </div>

              {/* C1 Subtitles */}
              <div className="hm-lane hm-lane-c1">
                {(project?.subtitles || []).map((cue) => {
                  const leftPx = totalDurationMs
                    ? (cue.start_ms / totalDurationMs) * trackCanvasWidth
                    : 0;
                  const widthPx = totalDurationMs
                    ? Math.max(2, ((cue.end_ms - cue.start_ms) / totalDurationMs) * trackCanvasWidth)
                    : 24;
                  return (
                    <button
                      key={cue.cue_id}
                      type="button"
                      aria-label={cue.text}
                      className={`hm-tl-sub ${widthPx < 36 ? "is-compact" : ""} ${cue.typo_hint ? "has-typo" : ""} ${selectedId === cue.cue_id ? "is-selected" : ""}`}
                      style={{ left: `${leftPx}px`, width: `${widthPx}px` }}
                      onClick={() => selectSubtitle(cue)}
                      title={cue.text}
                    >
                      {widthPx >= 36 && cue.text}
                    </button>
                  );
                })}
              </div>

              {/* V1 Filmstrip Clips + Trim Handles + Waste & Draft Preview */}
              <div className="hm-lane hm-lane-v1">
                {trackGaps.map(({ start, end }) => {
                  const pixels = trackCanvasWidth / Math.max(1, totalDurationMs);
                  return <div key={start} className="hm-track-gap"
                    style={{ left: start * pixels, width: (end - start) * pixels }}>
                    {(end - start) * pixels > 84 && <span>空隙 {((end - start) / 1000).toFixed(2)}s</span>}
                  </div>;
                })}
                {videoClips.map((clip, idx) => {
                  const isTrimming = trim?.kind === "video" && trim.clip.clip_id === clip.clip_id;
                  const preview = videoPosition(clip, trim);
                  const effSourceInMs = preview.source_in_ms;
                  const effDurationMs = preview.duration_ms;
                  const leftPx = totalDurationMs ? (preview.start_ms / totalDurationMs) * trackCanvasWidth : 0;
                  const widthPx = totalDurationMs
                    ? (effDurationMs / totalDurationMs) * trackCanvasWidth
                    : trackCanvasWidth;
                  const asset =
                    project?.source_media.find((m) => m.media_id === clip.media_id) || primaryAsset;
                  const spriteUrl =
                    bootstrap && asset?.preview?.filmstrip_path
                      ? buildMediaUrl(
                          bootstrap.media_base_url,
                          bootstrap.media_token,
                          asset.preview.filmstrip_path,
                        )
                      : "";
                  const canTrim = !clip.locked && !vTrack?.locked && (!busyTask || isTrimming);

                  return (
                    <div
                      key={clip.clip_id}
                      role="button"
                      tabIndex={0}
                      title={clip.label + " · " + formatClock(effDurationMs)}
                      onKeyDown={(e) => {
                        if (e.currentTarget === e.target && (e.key === "Enter" || e.key === " ")) {
                          e.preventDefault();
                          selectClip(clip);
                        }
                      }}
                      className={`hm-tl-clip ${clip.locked ? "is-locked" : ""} ${selectedId === clip.clip_id ? "is-selected" : ""} ${isTrimming ? "is-dragging" : ""} ${reorderState && reorderState.clipId !== clip.clip_id && reorderState.targetIdx === idx ? (reorderState.fromIdx < idx ? "is-reorder-after" : "is-reorder-before") : ""}`}
                      style={{ left: leftPx, width: widthPx, borderInlineWidth: widthPx < 4 ? 0 : undefined }}
                      onPointerDown={(e) => startClipReorder(e, clip, idx)}
                      onContextMenu={(e) => {
                        e.preventDefault();
                        selectClip(clip);
                        setContextMenu({ kind: "video", clipId: clip.clip_id, x: e.clientX, y: e.clientY });
                      }}
                      onClick={() => {
                        if (Date.now() < suppressClickUntilRef.current) return;
                        selectClip(clip);
                      }}
                    >
                      {spriteUrl && asset && asset.preview && (
                        <ClipFilmstripCanvas
                          spriteUrl={spriteUrl}
                          frameCount={asset.preview.filmstrip_frames || 16}
                          assetDurationMs={asset.duration_ms}
                          sourceInMs={effSourceInMs}
                          sourceSpanMs={effDurationMs * clip.speed}
                          clipWidthPx={widthPx}
                        />
                      )}
                      {canTrim && (
                        <TrimHandles target={makeTrimTarget("video", clip, asset?.duration_ms)} begin={beginTrim} />
                      )}
                      <div className="hm-clip-chrome">
                        <span className="hm-clip-title">
                          {clipTitle(clip, idx)}{widthPx > 156 && " · " + formatClock(effDurationMs)}
                        </span>
                        <button
                          type="button"
                          className="hm-clip-lock-badge"
                          title={clip.locked ? "解锁片段" : "锁定保护（防 AI 修改）"}
                          onClick={(e) => {
                            e.stopPropagation();
                            void runAction(
                              "切换片段锁",
                              () =>
                                invoke<EditorActionResult>("editor_toggle_clip_lock", {
                                  clipId: clip.clip_id,
                                  locked: !clip.locked,
                                }),
                              (res) =>
                                applyResult(
                                  res,
                                  clip.locked ? `已解锁 ${clip.label}` : `已锁定 ${clip.label}`,
                                ),
                            );
                          }}
                        >
                          <Icon name={clip.locked ? "lock" : "unlock"} size={12} />
                        </button>
                      </div>
                    </div>
                  );
                })}

                {(project?.findings || []).map((f) => {
                  const leftPx = totalDurationMs
                    ? (f.start_ms / totalDurationMs) * trackCanvasWidth
                    : 0;
                  const widthPx = totalDurationMs
                    ? Math.max(8, ((f.end_ms - f.start_ms) / totalDurationMs) * trackCanvasWidth)
                    : 10;
                  return (
                    <button
                      key={f.finding_id}
                      type="button"
                      className={`hm-waste-stripe ${f.in_speech ? "is-protected" : "is-safe"}`}
                      style={{ left: `${leftPx}px`, width: `${widthPx}px` }}
                      title={f.message}
                      onClick={(e) => {
                        e.stopPropagation();
                        seekToTimelineMs(f.start_ms);
                      }}
                    />
                  );
                })}

                {activePreviewDraft && activePreviewDraft.base_revision === project?.revision &&
                  <SmartDraftRanges draft={activePreviewDraft} duration={totalDurationMs} />}
                {activePreviewDraft &&
                  totalDurationMs > 0 &&
                  activePreviewDraft.ops
                    .filter((op) => op.op === "delete_range")
                    .map((op, i) => {
                      const s = Number(op.start_ms || 0);
                      const e = Math.max(s + 50, Number(op.end_ms || s + 100));
                      return (
                        <div
                          key={`prev-del-${i}`}
                          className="hm-draft-preview-block is-delete"
                          style={{
                            left: `${(s / totalDurationMs) * trackCanvasWidth}px`,
                            width: `${Math.max(10, ((e - s) / totalDurationMs) * trackCanvasWidth)}px`,
                          }}
                          title={`草案拟删除区间：${String(op.reason || "删除")} (${formatClock(s)} - ${formatClock(e)})`}
                        >
                          ✕ 拟裁
                        </div>
                      );
                    })}
                {activePreviewDraft &&
                  totalDurationMs > 0 &&
                  activePreviewDraft.ops
                    .filter((op) => op.op === "split_clip")
                    .map((op, i) => {
                      const atMs = Number(op.at_ms || 0);
                      return (
                        <div
                          key={`prev-split-${i}`}
                          className="hm-draft-preview-cut"
                          style={{ left: `${(atMs / totalDurationMs) * trackCanvasWidth}px` }}
                          title={`草案拟卡点切分 (${formatClock(atMs)})`}
                        >
                          <span><Icon name="split" size={12} /></span>
                        </div>
                      );
                    })}
              </div>

              {/* A1 Audio Waveform */}
              <div className="hm-lane hm-lane-a1">
                {videoClips.map((original) => {
                  const clip = videoPosition(original, trim);
                  const leftPx = totalDurationMs
                    ? (clip.start_ms / totalDurationMs) * trackCanvasWidth
                    : 0;
                  const widthPx = totalDurationMs
                    ? (clip.duration_ms / totalDurationMs) * trackCanvasWidth
                    : trackCanvasWidth;
                  const asset =
                    project?.source_media.find((m) => m.media_id === clip.media_id) || primaryAsset;
                  const peaks = asset?.preview?.waveform_peaks || [];

                  return (
                    <div
                      key={`a-${clip.clip_id}`}
                      className="hm-tl-audio-clip"
                      style={{ left: leftPx, width: widthPx, borderInlineWidth: widthPx < 4 ? 0 : undefined }}
                      onClick={() => selectClip(clip)}
                    >
                      {asset?.has_audio && peaks.length > 0 && asset ? (
                        <ClipWaveformCanvas
                          peaks={peaks}
                          assetDurationMs={asset.duration_ms}
                          sourceInMs={clip.source_in_ms}
                          sourceSpanMs={clip.duration_ms * clip.speed}
                          clipWidthPx={widthPx}
                          muted={clip.muted || Boolean(vTrack?.muted)}
                        />
                      ) : (
                        <span className="hm-audio-empty-lbl">
                          {asset?.has_audio ? "正在提取音频波形…" : "无音频轨道"}
                        </span>
                      )}
                    </div>
                  );
                })}
              </div>

              {audioLanes.map(({ id: laneId, clips: laneClips }) => {
                const isBgm = laneId === "a3";
                return (
                  <div key={laneId} className={`hm-lane ${isBgm ? "hm-lane-a3" : "hm-lane-a2"}`}>
                    {laneClips.map((ac) => {
                      const isTrim = trim?.kind === "audio" && trim.clip.clip_id === ac.clip_id;
                      const isFade = dragOp?.kind === "fade_audio" && dragOp.clipId === ac.clip_id;
                      const isGainDrag = dragOp?.kind === "gain_point" && dragOp.clipId === ac.clip_id;

                      const effStartMs = isTrim ? trim.start : ac.start_ms;
                      const rawDurMs = isTrim ? trim.duration : ac.duration_ms;
                      const effSrcInMs = isTrim ? trim.source : ac.source_in_ms;
                      const spanMs = isBgm && totalDurationMs
                        ? Math.min(rawDurMs, Math.max(0, totalDurationMs - effStartMs))
                        : rawDurMs;
                      if (spanMs <= 0) return null;
                      const leftPx = totalDurationMs ? (effStartMs / totalDurationMs) * trackCanvasWidth : 0;
                      const widthPx = totalDurationMs
                        ? (spanMs / totalDurationMs) * trackCanvasWidth
                        : isBgm ? 48 : 32;

                      const effFadeIn =
                        isFade && dragOp.side === "in" ? dragOp.currentMs : ac.fade_in_ms || 0;
                      const effFadeOut =
                        isFade && dragOp.side === "out" ? dragOp.currentMs : ac.fade_out_ms || 0;
                      const effPoints = isGainDrag ? dragOp.points : ac.gain_points || [];
                      const isSelected = selectedId === ac.clip_id;
                      const fadeInPct = Math.min(100, (effFadeIn / Math.max(1, spanMs)) * 100);
                      const fadeOutPct = Math.min(100, (effFadeOut / Math.max(1, spanMs)) * 100);
                      const polyPts = buildAudioEnvelopePolyline(
                        ac.volume ?? 1,
                        effFadeIn,
                        effFadeOut,
                        spanMs,
                        effPoints,
                        effStartMs,
                        isBgm ? ducking : undefined,
                      );

                      return (
                        <div
                          key={ac.clip_id}
                          role="button"
                          tabIndex={0}
                          className={`hm-tl-track-audio ${isTrim ? "is-dragging" : ""} ${isBgm ? "is-bgm" : "is-dub"} ${isSelected ? "is-selected" : ""} ${ac.locked ? "is-locked" : ""}`}
                          style={{ left: leftPx, width: widthPx, borderInlineWidth: widthPx < 4 ? 0 : undefined }}
                          onContextMenu={(e) => {
                            e.preventDefault();
                            selectAudioClip(ac);
                            setContextMenu({ kind: "audio", clipId: ac.clip_id, x: e.clientX, y: e.clientY });
                          }}
                          onClick={() => {
                            if (Date.now() < suppressClickUntilRef.current) return;
                            selectAudioClip(ac);
                          }}
                          onKeyDown={(e) => {
                            if (e.key === "Enter" || e.key === " ") {
                              e.preventDefault();
                              selectAudioClip(ac);
                            }
                          }}
                          onDoubleClick={(e) => {
                            if (ac.locked || busyTask) return;
                            e.stopPropagation();
                            const rect = e.currentTarget.getBoundingClientRect();
                            const xFrac = Math.max(0, Math.min(1, (e.clientX - rect.left) / Math.max(1, rect.width)));
                            const yFrac = Math.max(0, Math.min(1, (e.clientY - rect.top) / Math.max(1, rect.height)));
                            handleInsertGainPointAt(ac, xFrac * spanMs, 2 * (1 - yFrac));
                          }}
                          title={`${ac.label} (双击插入包络关键帧)`}
                        >
                          {ac.waveform_peaks.length > 0 && (
                            <ClipWaveformCanvas
                              peaks={ac.waveform_peaks}
                              assetDurationMs={Math.max(100, ac.source_duration_ms || ac.duration_ms)}
                              sourceInMs={effSrcInMs}
                              sourceSpanMs={spanMs * (ac.speed || 1)}
                              clipWidthPx={widthPx}
                              muted={ac.muted}
                            />
                          )}

                          {/* Envelope SVG curve + Fade triangles */}
                          <svg
                            className="hm-auto-svg"
                            viewBox="0 0 100 100"
                            preserveAspectRatio="none"
                            aria-hidden="true"
                          >
                            {fadeInPct > 0.2 && (
                              <polygon
                                className="hm-auto-fade-poly"
                                points={`0,0 ${fadeInPct.toFixed(2)},0 0,100`}
                              />
                            )}
                            {fadeOutPct > 0.2 && (
                              <polygon
                                className="hm-auto-fade-poly"
                                points={`${(100 - fadeOutPct).toFixed(2)},0 100,0 100,100`}
                              />
                            )}
                            <polyline className="hm-auto-curve" points={polyPts} />
                          </svg>

                          {/* Interactive keyframe dots when selected or already carrying envelope keyframes */}
                          {!ac.locked &&
                            (isSelected || effPoints.length > 0) &&
                            effPoints.map((pt, ptIdx) => {
                              const xPct = Math.max(0, Math.min(100, (pt.time_ms / Math.max(1, spanMs)) * 100));
                              const yPct = Math.max(0, Math.min(100, (1 - pt.level / 2) * 100));
                              return (
                                <button
                                  key={`pt-${ac.clip_id}-${ptIdx}`}
                                  type="button"
                                  className="hm-auto-point"
                                  style={{ left: `${xPct}%`, top: `${yPct}%` }}
                                  title={`${(pt.time_ms / 1000).toFixed(2)}s · ${Math.round(pt.level * 100)}%（拖动调整 / 双击删除）`}
                                  onClick={(e) => e.stopPropagation()}
                                  onPointerDown={(e) => {
                                    e.stopPropagation();
                                    e.preventDefault();
                                    const box = e.currentTarget.parentElement?.getBoundingClientRect();
                                    if (!box) return;
                                    setDragOp({
                                      kind: "gain_point",
                                      clipId: ac.clip_id,
                                      pointIndex: ptIdx,
                                      clipLeftPx: box.left,
                                      clipWidthPx: box.width,
                                      clipTopPx: box.top,
                                      clipHeightPx: box.height,
                                      durationMs: ac.duration_ms,
                                      points: [...(ac.gain_points || [])],
                                    });
                                  }}
                                  onDoubleClick={(e) => {
                                    e.stopPropagation();
                                    e.preventDefault();
                                    const remaining = effPoints.filter((_, i) => i !== ptIdx);
                                    void runAction(
                                      "删除包络关键帧",
                                      () =>
                                        invoke<EditorActionResult>("editor_set_audio_envelope", {
                                          clipId: ac.clip_id,
                                          volume: null,
                                          fadeInMs: null,
                                          fadeOutMs: null,
                                          gainPoints: remaining,
                                        }),
                                      (res) => applyResult(res, "已删除包络关键帧"),
                                    );
                                  }}
                                />
                              );
                            })}

                          {/* Fade & Edge Trim Handles */}
                          {!ac.locked && !busyTask && widthPx >= 26 && (
                            <>
                              <div
                                className="hm-fade-grip is-in"
                                title="向右拖拽设置淡入时长"
                                onPointerDown={(e) => {
                                  e.stopPropagation();
                                  e.preventDefault();
                                  const box = e.currentTarget.parentElement?.getBoundingClientRect();
                                  if (!box) return;
                                  setDragOp({
                                    kind: "fade_audio",
                                    clipId: ac.clip_id,
                                    side: "in",
                                    clipLeftPx: box.left,
                                    clipWidthPx: box.width,
                                    durationMs: ac.duration_ms,
                                    otherFadeMs: ac.fade_out_ms || 0,
                                    currentMs: ac.fade_in_ms || 0,
                                  });
                                }}
                              />
                              <div
                                className="hm-fade-grip is-out"
                                title="向左拖拽设置淡出时长"
                                onPointerDown={(e) => {
                                  e.stopPropagation();
                                  e.preventDefault();
                                  const box = e.currentTarget.parentElement?.getBoundingClientRect();
                                  if (!box) return;
                                  setDragOp({
                                    kind: "fade_audio",
                                    clipId: ac.clip_id,
                                    side: "out",
                                    clipLeftPx: box.left,
                                    clipWidthPx: box.width,
                                    durationMs: ac.duration_ms,
                                    otherFadeMs: ac.fade_in_ms || 0,
                                    currentMs: ac.fade_out_ms || 0,
                                  });
                                }}
                              />
                            </>
                          )}
                          {!ac.locked && (!busyTask || isTrim) && (
                            <TrimHandles target={makeTrimTarget("audio", ac, ac.source_duration_ms)} begin={beginTrim} />
                          )}

                          {isFade && <div className="hm-trim-hint">
                            {dragOp.side === "in" ? "淡入" : "淡出"} {dragOp.currentMs}ms
                          </div>}

                          <span className="hm-tl-audio-label">{ac.label}</span>
                        </div>
                      );
                    })}

                    {activePreviewDraft &&
                      totalDurationMs > 0 &&
                      activePreviewDraft.ops
                        .filter(
                          (op) =>
                            (op.op === "add_audio_clip" && (op.track_id || "a3") === laneId) ||
                            op.op === "set_audio_envelope",
                        )
                        .map((op, i) => {
                          if (op.op === "add_audio_clip") {
                            const s = Number(op.start_ms || 0);
                            const d = Math.max(200, Number(op.duration_ms || 1200));
                            return (
                              <div
                                key={`prev-au-${laneId}-${i}`}
                                className="hm-draft-preview-block is-audio"
                                style={{
                                  left: `${(s / totalDurationMs) * trackCanvasWidth}px`,
                                  width: `${Math.max(18, (d / totalDurationMs) * trackCanvasWidth)}px`,
                                }}
                                title={`草案新增音频：${String(op.label || "音频")}`}
                              >
                                +{String(op.label || "音频")}
                              </div>
                            );
                          }
                          const target = laneClips.find((c) => c.clip_id === op.clip_id);
                          if (!target) return null;
                          return (
                            <div
                              key={`prev-env-${laneId}-${i}`}
                              className="hm-draft-preview-block is-audio"
                              style={{
                                left: `${(target.start_ms / totalDurationMs) * trackCanvasWidth}px`,
                                width: `${Math.max(18, (target.duration_ms / totalDurationMs) * trackCanvasWidth)}px`,
                              }}
                              title={`草案调整音频包络：${target.label}`}
                            >
                              包络预览
                            </div>
                          );
                        })}
                  </div>
                );
              })}

              {trim && (
                <div className={"hm-trim-guide" + (trim.snap !== null ? " is-snap" : "")}
                  style={{ left: Math.max(0, Math.min(rulerWidth - 1, trimX)) }} />
              )}

              {/* Vertical Full-Height Playhead */}
              {project && (
                <div
                  className="hm-tl-playhead"
                  style={{ transform: `translateX(${playheadLeftPx}px)` }}
                >
                  <div
                    className="hm-tl-playhead-handle"
                    style={{ left: handleOffset, "--tip": -handleOffset + "px" } as CSSProperties}
                    onPointerDown={startTimelineScrub}
                    onPointerMove={moveTimelineScrub}
                    title="拖动定位播放头"
                  />
                  <div className="hm-tl-playhead-line" />
                </div>
              )}
            </div>
          </div>
        </div>
      </section>
        }
      />
      {smartSplitOpen && smartSplitTargetClip && (
        <div
          className="hm-smart-split-pop"
          style={{ left: 260, bottom: 260 }}
          role="dialog"
          aria-label="智能分割候选切点"
          onPointerDown={(e) => e.stopPropagation()}
        >
          <div className="hm-smart-split-pop__head">
            <span>智能分割 · {smartSplitTargetClip.label}</span>
            <button type="button" className="hm-icon-btn" aria-label="关闭智能分割" onClick={() => setSmartSplitOpen(false)}>
              <Icon name="close" size={14} />
            </button>
          </div>
          {smartSplitCandidates.length === 0 ? (
            <p className="hm-muted-note">当前片段内未检测到可用的镜头切点、剧情边界或标记。</p>
          ) : (
            <div className="hm-smart-split-pop__list">
              {smartSplitCandidates.map((cand) => (
                <label key={cand.id} className="hm-check-row">
                  <input
                    type="checkbox"
                    checked={!smartSplitDisabled[cand.id]}
                    onChange={(e) =>
                      setSmartSplitDisabled((prev) => ({ ...prev, [cand.id]: !e.target.checked }))
                    }
                  />
                  <span className="hm-ellipsis">{formatClock(cand.timeMs)} · {cand.label}</span>
                </label>
              ))}
            </div>
          )}
          <div className="hm-action-pair">
            <button type="button" className="hm-btn hm-btn-sm" onClick={() => setSmartSplitOpen(false)}>取消</button>
            <button
              type="button"
              className="hm-btn hm-btn-sm hm-btn-primary hm-flex-1"
              disabled={Boolean(busyTask) || !smartSplitCandidates.some((c) => !smartSplitDisabled[c.id])}
              onClick={() => void handleApplySmartSplit()}
            >
              应用分割
            </button>
          </div>
        </div>
      )}
      <ContextMenu
        open={Boolean(contextMenu)}
        x={contextMenu?.x ?? 0}
        y={contextMenu?.y ?? 0}
        ariaLabel={contextMenu?.kind === "video" ? "视频片段操作菜单" : "音频片段操作菜单"}
        onClose={closeTimelineContextMenu}
        items={(() => {
          if (!contextMenu) return [] as ContextMenuEntry[];
          if (contextMenu.kind === "video") {
            const vc = videoClips.find((c) => c.clip_id === contextMenu.clipId);
            if (!vc) return [] as ContextMenuEntry[];
            const lockedOrTrackLocked = vc.locked || Boolean(vTrack?.locked);
            return [
              {
                id: "split",
                label: "在此分割 (S)",
                disabled: !clipUnderPlayhead || lockedOrTrackLocked,
                onSelect: () => handleSplitAtPlayhead(),
              },
              {
                id: "flip",
                label: vc.flip_horizontal ? "取消水平镜像" : "水平镜像",
                disabled: lockedOrTrackLocked,
                onSelect: () => handleTransformClip(vc.clip_id, { flip_horizontal: !vc.flip_horizontal }),
              },
              {
                id: "rotate",
                label: "顺时针旋转 90°",
                disabled: lockedOrTrackLocked,
                onSelect: () => handleTransformClip(vc.clip_id, { rotation: ((vc.rotation ?? 0) + 90) % 360 }),
              },
              {
                id: "detach",
                label: "分离音频至 A2",
                disabled: lockedOrTrackLocked,
                onSelect: () => handleDetachOriginalAudio(vc.clip_id),
              },
              {
                id: "copy-v",
                label: "复制 (⌘C)",
                onSelect: () => {
                  setClipboardClip({ kind: "video", clipId: vc.clip_id });
                  notifyOk("已复制视频片段");
                },
              },
              { kind: "separator", id: "sep-v1" },
              {
                id: "lock",
                label: vc.locked ? "解锁片段" : "锁定片段",
                onSelect: () => {
                  void runAction(
                    "切换片段锁",
                    () => invoke<EditorActionResult>("editor_toggle_clip_lock", { clipId: vc.clip_id, locked: !vc.locked }),
                    (res) => applyResult(res, vc.locked ? "已解锁片段" : "已锁定片段"),
                  );
                },
              },
              {
                id: "remove-v",
                label: "删除片段 (Delete)",
                danger: true,
                disabled: lockedOrTrackLocked || videoClips.length <= 1,
                onSelect: () => handleRemoveVideoClip(vc.clip_id),
              },
            ] as ContextMenuEntry[];
          }
          const ac = audioClips.find((c) => c.clip_id === contextMenu.clipId);
          if (!ac) return [] as ContextMenuEntry[];
          return [
            {
              id: "copy-a",
              label: "复制 (⌘C)",
              onSelect: () => {
                setClipboardClip({ kind: "audio", clipId: ac.clip_id });
                notifyOk("已复制音频片段");
              },
            },
            {
              id: "remove-a",
              label: "删除音频 (Delete)",
              danger: true,
              disabled: ac.locked,
              onSelect: () => handleRemoveSelectedAudio(),
            },
          ] as ContextMenuEntry[];
        })()}
      />
        </div>
      )}

      {/* SHARED FLOATING STATUS TOAST */}
      {(busyTask || toast) && (
        <div
          className={`hm-toast ${toast?.kind === "error" ? "is-error" : "is-ok"} ${viewMode === "home" ? "in-hub" : ""}`}
          role="status"
          aria-live="polite"
        >
          <span>
            {busyTask ? `正在${busyTask}…` : toast?.text}
          </span>
          {!busyTask && toast && (
            <button
              type="button"
              className="hm-toast-close"
              onClick={() => setToast(null)}
              aria-label="关闭提示"
            >
              ×
            </button>
          )}
        </div>
      )}

      {/* SHARED AGENT & DIAGNOSTICS MODAL */}
      <dialog
        ref={agentDialogRef}
        className="hm-agent-dialog"
        aria-labelledby="agent-dialog-title"
      >
        <div className="hm-dialog-inner">
          <div className="hm-dialog-head">
            <h1 id="agent-dialog-title">接入 Codex / WorkBuddy / Claude Code</h1>
            <button
              type="button"
              className="hm-btn hm-btn-sm"
              onClick={() => agentDialogRef.current?.close()}
            >
              关闭
            </button>
          </div>
          <p className="hm-dialog-desc">
            外部智能体统一通过 <code>huimeng-cli</code>（唯一 Skill）经本机回环接口与桌面端实时协同，不再写入独立 <code>hm-edit</code> Skill。已登录且具备有效权益时默认自动开启联动；若手动关闭则会记住偏好并立即吊销本地会话令牌，退出登录同样立即吊销令牌，仅关闭剪辑子窗口不断开联动。
          </p>

          <section className="hm-snippet-block">
            <div className="hm-snippet-head">
              <strong>允许本机 Agent / CLI 联动</strong>
              <button
                type="button"
                className={bootstrap?.agent_bridge_enabled ? "hm-btn hm-btn-sm" : "hm-btn hm-btn-sm hm-btn-primary"}
                disabled={bridgeBusy}
                onClick={() => void handleToggleAgentBridge(!bootstrap?.agent_bridge_enabled)}
              >
                {bridgeBusy
                  ? "切换中…"
                  : bootstrap?.agent_bridge_enabled
                    ? "关闭本机联动"
                    : "开启本机联动"}
              </button>
            </div>
            {bridgeMsg && <p className="hm-install-feedback">{bridgeMsg}</p>}
          </section>

          {bootstrap?.agent_setup.targets.length ? (
            <div className="hm-agent-quick-install">
              <button
                type="button"
                className="hm-btn hm-btn-primary"
                onClick={() => void installAgent("codex")}
              >
                安装开发版 Codex Skill & MCP
              </button>
              <button
                type="button"
                className="hm-btn hm-btn-primary"
                onClick={() => void installAgent("workbuddy")}
              >
                安装开发版 WorkBuddy Skill & MCP
              </button>
              <button type="button" className="hm-btn" onClick={() => void installAgent("claude")}>
                安装开发版 Claude Code Skill & MCP
              </button>
            </div>
          ) : null}
          {installFeedback && <p className="hm-install-feedback">{installFeedback}</p>}

          <section className="hm-snippet-block">
            <div className="hm-snippet-head">
              <strong>运行环境诊断</strong>
            </div>
            <div className="hm-diag-grid">
              <div>
                <span>FFmpeg 硬件管线：</span>
                <strong className={bootstrap?.doctor.ready ? "is-ok" : "is-warn"}>
                  {bootstrap?.doctor.ready
                    ? `就绪 (${bootstrap.doctor.encoder || "libx264"})`
                    : "未检测到"}
                </strong>
              </div>
              <div>
                <span>本地回环会话：</span>
                <strong>
                  {bootstrap?.ipc_port ? `127.0.0.1:${bootstrap.ipc_port}` : "未激活"}
                </strong>
              </div>
              <div>
                <span>剪映草稿目录：</span>
                <strong>
                  {bootstrap?.doctor.jianying_draft_root || "导出时自动探测"}
                </strong>
              </div>
            </div>
          </section>

          {bootstrap?.agent_setup.targets.map((t) => (
            <section key={t.target} className="hm-snippet-block">
              <div className="hm-snippet-head">
                <strong>
                  {t.target.toUpperCase()} MCP 配置（{t.mcp_config_path}）
                </strong>
                <button
                  type="button"
                  className="hm-btn hm-btn-sm"
                  onClick={() => void copySnippet(t.target, t.snippet)}
                >
                  {copiedId === t.target ? "已复制" : "复制配置"}
                </button>
              </div>
              <pre className="hm-code-pre">{t.snippet}</pre>
            </section>
          ))}

          <section className="hm-snippet-block">
            <div className="hm-snippet-head">
              <strong>推荐给 Codex / WorkBuddy 的一句话指令示例</strong>
              <button
                type="button"
                className="hm-btn hm-btn-sm"
                onClick={() =>
                  void copySnippet(
                    "prompt",
                    "请检查当前慧梦本地剪辑窗口打开的视频：1. 跑程序质检生成去废草案；2. 抽 9 宫格安全区接触表并亲自读图判断哪里没人挡脸；3. 在高能点位加上避脸花字；4. 把待审草案推送到桌面端等我确认，不要动我锁定的片段。",
                  )
                }
              >
                {copiedId === "prompt" ? "已复制" : "复制指令"}
              </button>
            </div>
            <pre className="hm-code-pre">
              请检查当前慧梦本地剪辑窗口打开的视频：1. 跑程序质检生成去废草案；2. 抽 9 宫格安全区接触表并亲自读图判断哪里没人挡脸；3. 在高能点位加上避脸花字；4. 把待审草案推送到桌面端等我确认，不要动我锁定的片段。
            </pre>
          </section>
        </div>
      </dialog>

      <CloudPullModal
        open={cloudModalOpen}
        authStatus={cloudAuth}
        onAuthChange={(next) => {
          setCloudAuth(next);
          void refreshScoreStatus();
        }}
        onRefreshProjects={refreshProjects}
        onOpenPlatformWebsite={() => void invoke("editor_open_platform_website")}
        onClose={() => setCloudModalOpen(false)}
        onPullComplete={handleCloudPullFromEditor}
      />
    </>
  );
}
