import { useCallback, useEffect, useMemo, useRef, useState, type FormEvent, type MouseEvent as ReactMouseEvent } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import logo from "./assets/huimeng.png";
import studioPromoPreview from "./assets/tapxflow-studio-preview.jpg";
import type { DesktopLocale } from "./i18n";
import {
  buildMediaUrl,
  formatBytes,
  formatClock,
  formatDurationShort,
  formatModifiedTime,
  groupToolsByCategory,
  MINI_TOOL_REGISTRY,
  publicErr,
  registerMediaHandle,
  type ClearProjectCacheResponse,
  type DeleteProjectResponse,
  type DubStatusReport,
  type MiniToolId,
  type ProjectDeletePlan,
  type ProjectSummary,
  type RecentFileItem,
  type RegisteredMiniTool,
  type StorageCleanupRequest,
  type StorageCleanupResponse,
  type StorageOverview,
} from "./editorTools";
import ContextMenu, { type ContextMenuEntry } from "./ContextMenu";
import { computeDeleteFreedBytes, getRevealInFolderLabel } from "./contextMenuModel";
import StyleGallery from "./StyleGallery";
import { AvSync } from "./AvSync";
import { packs, type StyleChoice } from "./TimelineStyle";
import CloudPullModal from "./CloudPullModal";
import {
  formatServerHost,
  PLATFORM_WEBSITE_URL,
  type CloudAuthStatus,
  type CloudPullResult,
} from "./cloudPullModel";
import "./ProjectHub.css";

type HubSection = "styles" | "home" | "tools" | "projects" | "archive" | "dubbing";
const navPaths = {
  home: "M3 10 12 3l9 7v10a1 1 0 0 1-1 1h-5v-7H9v7H4a1 1 0 0 1-1-1Z",
  styles: "m12 3 10 5-10 5L2 8Zm-10 9 10 5 10-5M2 16l10 5 10-5",
  tools: "M4 7h16a1 1 0 0 1 1 1v11a1 1 0 0 1-1 1H4a1 1 0 0 1-1-1V8a1 1 0 0 1 1-1ZM8 7V4h8v3M3 12h18M9 12v2m6-2v2",
  projects: "M3 6a2 2 0 0 1 2-2h5l2 3h7a2 2 0 0 1 2 2v9a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2Zm0 4h18",
  archive: "M3 4h18v16H3ZM3 9h18M9 4 6 9m9-5-3 5m9-5-3 5m-7 3 4 2.5-4 2.5Z",
  dubbing: "M3 7h4m4 0h10M3 17h10m4 0h4M11 7a2 2 0 1 1-4 0 2 2 0 1 1 4 0Zm6 10a2 2 0 1 1-4 0 2 2 0 1 1 4 0Z",
  agent: "M8 3v5m8-5v5M5 8h14M6 8v3a6 6 0 0 0 12 0V8m-6 9v4",
};

function NavIcon({ name }: { name: keyof typeof navPaths }) {
  return <svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="currentColor"
    strokeWidth="1.65" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
    <path d={navPaths[name]} />
  </svg>;
}

type ProjectFilter = "all" | "dubbed" | "exported";
type ProjectSort = "modified" | "name" | "duration" | "size";
type ViewStyle = "grid" | "list";

interface ToolRunResult {
  tool_id?: string;
  output_path?: string;
  out_dir?: string;
  mode?: string;
  duration_ms?: number;
  size_bytes?: number;
  before_lufs?: number | null;
  after_lufs?: number | null;
  after_true_peak_dbtp?: number | null;
  encoder_used?: string;
  provider?: string;
  voice?: string;
  sheets?: Array<{ sheet_path: string; shot_count: number }>;
}

export interface ProjectHubProps {
  locale: DesktopLocale;
  mediaBaseUrl: string;
  mediaToken: string;
  ipcPort?: number;
  agentBridgeEnabled?: boolean;
  encoderName?: string | null;
  busyTask: string | null;
  projects: ProjectSummary[];
  recentVideos: RecentFileItem[];
  activeProjectPath: string | null;
  activeProjectName?: string | null;
  onRefreshProjects: () => Promise<void>;
  onStartCreation: () => void;
  onStartWithStyle: (choice: StyleChoice) => void;
  onAutoCleanCreation: () => void;
  onResumeStudio: () => void;
  onOpenProjectPath: (projectPath: string) => void;
  onOpenProjectPicker: () => void;
  onOpenArchiveVideo: (videoPath: string) => void;
  onOpenAgentModal: () => void;
  onCloudPullComplete: (result: CloudPullResult) => void;
  onCloudAuthChange?: (next: CloudAuthStatus) => void;
  onProjectsUpdated: (next: ProjectSummary[]) => void;
  onNotifyOk: (msg: string) => void;
  onNotifyError: (msg: string) => void;
}

export default function ProjectHub({
  locale,
  mediaBaseUrl,
  mediaToken,
  ipcPort,
  agentBridgeEnabled = true,
  encoderName,
  busyTask,
  projects,
  recentVideos,
  activeProjectPath,
  activeProjectName,
  onRefreshProjects,
  onStartCreation,
  onStartWithStyle,
  onAutoCleanCreation,
  onResumeStudio,
  onOpenProjectPath,
  onOpenProjectPicker,
  onOpenArchiveVideo,
  onOpenAgentModal,
  onCloudPullComplete,
  onCloudAuthChange,
  onProjectsUpdated,
  onNotifyOk,
  onNotifyError,
}: ProjectHubProps) {
  const [section, setSection] = useState<HubSection>(() => new URLSearchParams(window.location.search).get("section") === "styles" ? "styles" : "home");
  const [filter, setFilter] = useState<ProjectFilter>("all");
  const [sortBy, setSortBy] = useState<ProjectSort>("modified");
  const [viewStyle, setViewStyle] = useState<ViewStyle>("grid");
  const [searchQuery, setSearchQuery] = useState<string>("");

  // Rename / Delete modal states
  const renameDialogRef = useRef<HTMLDialogElement | null>(null);
  const deleteDialogRef = useRef<HTMLDialogElement | null>(null);
  const toolDialogRef = useRef<HTMLDialogElement | null>(null);

  const [renameTarget, setRenameTarget] = useState<ProjectSummary | null>(null);
  const [renameInput, setRenameInput] = useState<string>("");
  const [deleteTarget, setDeleteTarget] = useState<ProjectSummary | null>(null);
  const [deletePlan, setDeletePlan] = useState<ProjectDeletePlan | null>(null);
  const [deletePlanLoading, setDeletePlanLoading] = useState<boolean>(false);
  const [deleteCloudCache, setDeleteCloudCache] = useState<boolean>(true);
  const [deleteError, setDeleteError] = useState<string>("");
  const deleteInspectSeqRef = useRef<number>(0);
  const [ctxMenu, setCtxMenu] = useState<
    | { kind: "project"; item: ProjectSummary; x: number; y: number }
    | { kind: "archive"; item: RecentFileItem; x: number; y: number }
    | null
  >(null);
  const [storageOverview, setStorageOverview] = useState<StorageOverview | null>(null);
  const [storageLoading, setStorageLoading] = useState<boolean>(false);
  const [storageError, setStorageError] = useState<string>("");
  const storageSeqRef = useRef<number>(0);
  const [cleanupSelection, setCleanupSelection] = useState<StorageCleanupRequest>({
    clear_project_caches: true,
    clear_orphan_cloud_cache: true,
    clear_orphan_scoring_jobs: true,
    clear_toolbox_outputs: true,
  });
  const [localBusy, setLocalBusy] = useState<string | null>(null);
  const revealLabel = useMemo(() => getRevealInFolderLabel(), []);
  const [cloudAuth, setCloudAuth] = useState<CloudAuthStatus | null>(null);
  const [cloudModalOpen, setCloudModalOpen] = useState<boolean>(false);
  const authVersionRef = useRef<number>(0);

  function handleCloudAuthChange(next: CloudAuthStatus) {
    authVersionRef.current += 1;
    setCloudAuth(next);
    setDubRefreshSeq((n) => n + 1);
    onCloudAuthChange?.(next);
    if (next.logged_in) {
      void invoke("editor_entitlement_refresh").catch(() => {});
    }
  }

  useEffect(() => {
    let active = true;
    const ver = authVersionRef.current;
    invoke<CloudAuthStatus>("editor_cloud_auth_status", { verify: false })
      .then((status) => {
        if (active && authVersionRef.current === ver) {
          setCloudAuth(status);
          if (status.logged_in) {
            void invoke("editor_entitlement_refresh").catch(() => {});
          }
        }
      })
      .catch(() => {
        if (active && authVersionRef.current === ver) {
          setCloudAuth({ logged_in: false, base_url: "https://tapxflow.com", user: null });
        }
      });
    const unlistenPromise = listen<CloudAuthStatus>("cloud-auth-changed", (event) => {
      if (!active) return;
      authVersionRef.current += 1;
      setCloudAuth(event.payload);
      setDubRefreshSeq((n) => n + 1);
      onCloudAuthChangeRef.current?.(event.payload);
      if (event.payload?.logged_in) {
        void invoke("editor_entitlement_refresh").catch(() => {});
      }
    });
    return () => {
      active = false;
      void unlistenPromise.then((unlisten) => unlisten());
    };
  }, []);

  function openCloudPullModal() {
    setCloudModalOpen(true);
    if (!cloudAuth?.logged_in) return;
    const ver = authVersionRef.current;
    invoke<CloudAuthStatus>("editor_cloud_auth_status", { verify: true })
      .then((status) => {
        if (authVersionRef.current === ver) setCloudAuth(status);
      })
      .catch(() => {});
  }

  function openPlatformWebsite() {
    void invoke("editor_open_platform_website").catch((err) => {
      onNotifyError(publicErr(err, "无法打开浏览器访问官网"));
    });
  }

  // Standalone mini-tool runner state
  const [activeTool, setActiveTool] = useState<RegisteredMiniTool | null>(null);
  const [toolVideoPath, setToolVideoPath] = useState<string>("");
  const [toolAudioMode, setToolAudioMode] = useState<"hq_mp3" | "wav" | "asr_16k">("hq_mp3");
  const [toolTargetLufs, setToolTargetLufs] = useState<number>(-16);
  const [toolMaxFrames, setToolMaxFrames] = useState<number>(16);
  const [toolStartSec, setToolStartSec] = useState<string>("0.0");
  const [toolEndSec, setToolEndSec] = useState<string>("5.0");
  const [toolTtsProvider, setToolTtsProvider] = useState<
    "system_tts" | "huimeng_cloud"
  >("system_tts");
  const toolTtsProviderRef = useRef<"system_tts" | "huimeng_cloud">("system_tts");
  toolTtsProviderRef.current = toolTtsProvider;
  const [toolTtsVoice, setToolTtsVoice] = useState<string>("Tingting");
  const [toolTtsText, setToolTtsText] = useState<string>("");
  const [toolRunning, setToolRunning] = useState<boolean>(false);
  const [toolResult, setToolResult] = useState<ToolRunResult | null>(null);

  // 独立文本语音小工具不参与工程剪辑，按需加载，启动和导入视频时不访问语音服务。
  const [dubStatus, setDubStatus] = useState<DubStatusReport | null>(null);
  const [dubLoading, setDubLoading] = useState<boolean>(false);
  const [dubLoadError, setDubLoadError] = useState<string>("");
  const [dubRefreshSeq, setDubRefreshSeq] = useState<number>(0);
  const loadedDubSeqRef = useRef<number>(-1);
  const cloudLoggedInRef = useRef<boolean>(false);
  cloudLoggedInRef.current = Boolean(cloudAuth?.logged_in);
  const onCloudAuthChangeRef = useRef(onCloudAuthChange);
  onCloudAuthChangeRef.current = onCloudAuthChange;
  const onNotifyErrorRef = useRef(onNotifyError);
  onNotifyErrorRef.current = onNotifyError;
  const wantsSpeechTool = section === "dubbing" || activeTool?.id === "quick_tts";
  useEffect(() => {
    if (!wantsSpeechTool || loadedDubSeqRef.current === dubRefreshSeq) return;
    let active = true;
    const reqSeq = dubRefreshSeq;
    setDubLoading(true);
    setDubLoadError("");
    invoke<DubStatusReport>("editor_dub_status").then((st) => {
      if (!active) return;
      loadedDubSeqRef.current = reqSeq;
      setDubStatus(st);
      setDubLoading(false);
      if (toolTtsProviderRef.current === "system_tts") {
        setToolTtsVoice((prev) => prev || st.system_voices[0]?.voice_id || "Tingting");
      }
      if (st.huimeng_cloud.auth_source === "none" && cloudLoggedInRef.current) {
        const ver = authVersionRef.current;
        invoke<CloudAuthStatus>("editor_cloud_auth_status", { verify: false })
          .then((status) => {
            if (active && authVersionRef.current === ver) {
              setCloudAuth(status);
              onCloudAuthChangeRef.current?.(status);
            }
          })
          .catch(() => {});
      }
    }, (err) => {
      if (!active) return;
      loadedDubSeqRef.current = -1;
      setDubLoading(false);
      const msg = publicErr(err, "无法加载独立语音工具，请重新打开后重试");
      setDubLoadError(msg);
      onNotifyErrorRef.current(msg);
    });
    return () => {
      active = false;
      setDubLoading(false);
    };
  }, [wantsSpeechTool, dubRefreshSeq]);

  const categorizedTools = useMemo(() => groupToolsByCategory(), []);

  const totalReclaimableCacheBytes = useMemo(
    () => projects.reduce((sum, item) => sum + (item.cache_bytes || 0), 0),
    [projects],
  );

  const selectedCleanupBytes = useMemo(() => {
    if (!storageOverview) return 0;
    let total = 0;
    if (cleanupSelection.clear_project_caches) total += storageOverview.projects_cache_bytes;
    if (cleanupSelection.clear_orphan_cloud_cache) total += storageOverview.cloud_cache_orphan_bytes;
    if (cleanupSelection.clear_orphan_scoring_jobs) total += storageOverview.scoring_jobs_orphan_bytes;
    if (cleanupSelection.clear_toolbox_outputs) total += storageOverview.toolbox_cleanable_bytes;
    return total;
  }, [storageOverview, cleanupSelection]);

  const refreshStorageOverview = useCallback(async (silent = false) => {
    const seq = ++storageSeqRef.current;
    if (!silent) {
      setStorageLoading(true);
      setStorageError("");
    }
    try {
      const ov = await invoke<StorageOverview>("editor_storage_overview");
      if (storageSeqRef.current === seq) {
        setStorageOverview(ov);
        setStorageError("");
      }
    } catch (err) {
      if (storageSeqRef.current === seq && !silent) {
        setStorageError(publicErr(err, "扫描本地存储占用失败"));
      }
    } finally {
      if (storageSeqRef.current === seq && !silent) {
        setStorageLoading(false);
      }
    }
  }, []);

  useEffect(() => {
    if (section !== "dubbing") return;
    void refreshStorageOverview(false);
  }, [section, refreshStorageOverview]);

  const filteredProjects = useMemo(() => {
    const q = searchQuery.trim().toLowerCase();
    const list = projects.filter((p) => {
      if (filter === "dubbed" && p.dub_count === 0) return false;
      if (filter === "exported" && !p.has_render && !p.has_jianying_export) return false;
      if (q && !p.name.toLowerCase().includes(q)) return false;
      return true;
    });

    list.sort((a, b) => {
      if (sortBy === "name") return a.name.localeCompare(b.name, "zh-CN");
      if (sortBy === "duration") return b.duration_ms - a.duration_ms;
      if (sortBy === "size") {
        return b.disk_bytes + (b.cloud_cache_bytes || 0) - (a.disk_bytes + (a.cloud_cache_bytes || 0));
      }
      return b.modified_secs - a.modified_secs;
    });
    return list;
  }, [projects, filter, sortBy, searchQuery]);

  const openRenameModal = useCallback((item: ProjectSummary) => {
    setRenameTarget(item);
    setRenameInput(item.name);
    renameDialogRef.current?.showModal();
  }, []);

  async function submitRename(e: FormEvent) {
    e.preventDefault();
    if (!renameTarget || !renameInput.trim()) return;
    setLocalBusy("重命名工程");
    try {
      await invoke<ProjectSummary>("editor_rename_project", {
        projectPath: renameTarget.project_path,
        newName: renameInput.trim(),
      });
      await onRefreshProjects();
      renameDialogRef.current?.close();
      onNotifyOk(`已重命名为「${renameInput.trim()}」`);
    } catch (err) {
      onNotifyError(publicErr(err, "重命名工程失败"));
    } finally {
      setLocalBusy(null);
    }
  }

  const handleDuplicate = useCallback(
    async (item: ProjectSummary) => {
      setLocalBusy("创建副本");
      try {
        const dup = await invoke<ProjectSummary>("editor_duplicate_project", {
          projectPath: item.project_path,
          newName: null,
        });
        await onRefreshProjects();
        onNotifyOk(`已创建工程副本「${dup.name}」（共享原片，零额外复制视频）`);
      } catch (err) {
        onNotifyError(publicErr(err, "复制工程失败"));
      } finally {
        setLocalBusy(null);
      }
    },
    [onRefreshProjects, onNotifyOk, onNotifyError],
  );

  const openDeleteConfirm = useCallback((item: ProjectSummary) => {
    setCtxMenu(null);
    setDeleteTarget(item);
    setDeletePlan(null);
    setDeleteError("");
    setDeletePlanLoading(true);
    setDeleteCloudCache(true);
    deleteDialogRef.current?.showModal();
    const seq = ++deleteInspectSeqRef.current;
    void invoke<ProjectDeletePlan>("editor_inspect_project_delete", {
      projectPath: item.project_path,
    })
      .then((plan) => {
        if (deleteInspectSeqRef.current === seq) {
          setDeletePlan(plan);
        }
      })
      .catch((err) => {
        if (deleteInspectSeqRef.current === seq) {
          setDeleteError(publicErr(err, "读取工程空间信息失败"));
        }
      })
      .finally(() => {
        if (deleteInspectSeqRef.current === seq) {
          setDeletePlanLoading(false);
        }
      });
  }, []);

  async function confirmDelete() {
    if (!deleteTarget) return;
    const targetName = deleteTarget.name;
    const purgeCloud = Boolean(
      deletePlan &&
        deletePlan.unreadable_sibling_projects === 0 &&
        deletePlan.exclusive_cloud_cache_bytes > 0 &&
        deleteCloudCache,
    );
    setDeleteError("");
    setLocalBusy("删除工程");
    try {
      const res = await invoke<DeleteProjectResponse>("editor_delete_project", {
        projectPath: deleteTarget.project_path,
        deleteCloudCache: purgeCloud,
      });
      onProjectsUpdated(res.projects);
      deleteDialogRef.current?.close();
      if (storageOverview) void refreshStorageOverview(true);
      const cloudNote =
        res.deleted_cloud_cache_files > 0
          ? `（含独占云端缓存 ${res.deleted_cloud_cache_files} 个文件）`
          : "";
      onNotifyOk(
        `已删除工程「${targetName}」，释放 ${formatBytes(res.total_freed_bytes)}${cloudNote}`,
      );
    } catch (err) {
      setDeleteError(publicErr(err, "删除工程失败"));
    } finally {
      setLocalBusy(null);
    }
  }

  const handleClearProjectCache = useCallback(
    async (item: ProjectSummary) => {
      setLocalBusy("清理缓存");
      try {
        const res = await invoke<ClearProjectCacheResponse>("editor_clear_project_cache", {
          projectPath: item.project_path,
        });
        onProjectsUpdated(res.projects);
        if (storageOverview) void refreshStorageOverview(true);
        if (res.freed_bytes > 0 || res.removed_entries > 0) {
          onNotifyOk(`已清理「${item.name}」缓存，释放 ${formatBytes(res.freed_bytes)}`);
        } else {
          onNotifyOk(`「${item.name}」当前没有可清理的缓存`);
        }
      } catch (err) {
        onNotifyError(publicErr(err, "清理工程缓存失败"));
      } finally {
        setLocalBusy(null);
      }
    },
    [onProjectsUpdated, onNotifyOk, onNotifyError, refreshStorageOverview, storageOverview],
  );

  async function handleCleanupStorage() {
    if (!storageOverview || selectedCleanupBytes <= 0) return;
    const effectiveRequest: StorageCleanupRequest = {
      clear_project_caches:
        cleanupSelection.clear_project_caches && storageOverview.projects_cache_bytes > 0,
      clear_orphan_cloud_cache:
        cleanupSelection.clear_orphan_cloud_cache && storageOverview.cloud_cache_orphan_bytes > 0,
      clear_orphan_scoring_jobs:
        cleanupSelection.clear_orphan_scoring_jobs && storageOverview.scoring_jobs_orphan_bytes > 0,
      clear_toolbox_outputs:
        cleanupSelection.clear_toolbox_outputs && storageOverview.toolbox_cleanable_bytes > 0,
    };
    setLocalBusy("释放空间");
    try {
      const res = await invoke<StorageCleanupResponse>("editor_cleanup_storage", {
        request: effectiveRequest,
      });
      onProjectsUpdated(res.projects);
      setStorageOverview(res.overview);
      onNotifyOk(`已释放 ${formatBytes(res.freed_bytes)}（清理 ${res.removed_entries} 项）`);
    } catch (err) {
      onNotifyError(publicErr(err, "清理本地存储失败"));
    } finally {
      setLocalBusy(null);
    }
  }

  function openProjectContextMenu(e: ReactMouseEvent, item: ProjectSummary) {
    e.preventDefault();
    e.stopPropagation();
    setCtxMenu({ kind: "project", item, x: e.clientX, y: e.clientY });
  }

  function openArchiveContextMenu(e: ReactMouseEvent, item: RecentFileItem) {
    e.preventDefault();
    e.stopPropagation();
    setCtxMenu({ kind: "archive", item, x: e.clientX, y: e.clientY });
  }

  const closeContextMenu = useCallback(() => setCtxMenu(null), []);

  const contextMenuItems = useMemo<ContextMenuEntry[]>(() => {
    if (!ctxMenu) return [];
    const disabled = Boolean(busyTask || localBusy);
    if (ctxMenu.kind === "archive") {
      const v = ctxMenu.item;
      return [
        {
          id: "open-archive",
          label: "新建工程剪辑",
          primary: true,
          disabled,
          onSelect: () => onOpenArchiveVideo(v.path),
        },
        { kind: "separator", id: "sep-a1" },
        {
          id: "reveal-archive",
          label: revealLabel,
          onSelect: () => void invoke("editor_reveal_path", { path: v.path }),
        },
      ];
    }
    const item = ctxMenu.item;
    const cacheBytes = item.cache_bytes || 0;
    return [
      {
        id: "open",
        label: "打开剪辑",
        primary: true,
        disabled,
        onSelect: () => onOpenProjectPath(item.project_path),
      },
      { kind: "separator", id: "sep-1" },
      {
        id: "rename",
        label: "重命名",
        disabled,
        onSelect: () => openRenameModal(item),
      },
      {
        id: "duplicate",
        label: "创建副本",
        disabled,
        onSelect: () => void handleDuplicate(item),
      },
      {
        id: "reveal",
        label: revealLabel,
        onSelect: () => void invoke("editor_reveal_path", { path: item.project_dir }),
      },
      { kind: "separator", id: "sep-2" },
      {
        id: "clear-cache",
        label: "清理工程缓存",
        hint: cacheBytes > 0 ? formatBytes(cacheBytes) : "无缓存",
        disabled: disabled || cacheBytes <= 0,
        onSelect: () => void handleClearProjectCache(item),
      },
      {
        id: "delete",
        label: "删除本地工程…",
        danger: true,
        disabled,
        onSelect: () => openDeleteConfirm(item),
      },
    ];
  }, [
    ctxMenu,
    busyTask,
    localBusy,
    revealLabel,
    onOpenArchiveVideo,
    onOpenProjectPath,
    openRenameModal,
    handleDuplicate,
    openDeleteConfirm,
    handleClearProjectCache,
  ]);

  function handleTileClick(tool: RegisteredMiniTool) {
    if (tool.mode === "action_agent") {
      onOpenAgentModal();
      return;
    }
    if (tool.mode === "action_autoclean") {
      onAutoCleanCreation();
      return;
    }
    setActiveTool(tool);
    setToolResult(null);
    setToolTtsVoice(
      toolTtsProvider === "huimeng_cloud"
        ? dubStatus?.huimeng_cloud.voices[0]?.voice_id || ""
        : dubStatus?.system_voices[0]?.voice_id || "Tingting",
    );
    toolDialogRef.current?.showModal();
  }

  async function pickToolVideo() {
    try {
      const picked = await invoke<string | null>("editor_pick_file", { kind: "video" });
      if (picked) setToolVideoPath(picked);
    } catch (err) {
      onNotifyError(publicErr(err, "选择视频失败"));
    }
  }

  async function handleRunStandaloneTool(e: FormEvent) {
    e.preventDefault();
    if (!activeTool) return;
    const id: MiniToolId = activeTool.id;
    const params: Record<string, unknown> = {};

    if (activeTool.requiresVideo) {
      if (!toolVideoPath.trim()) {
        onNotifyError("请先选择一个本地视频文件");
        return;
      }
      params.video_path = toolVideoPath.trim();
    }

    if (id === "extract_audio") {
      params.mode = toolAudioMode;
    } else if (id === "normalize_lufs") {
      params.target_lufs = toolTargetLufs;
    } else if (id === "contact_sheet") {
      params.max_frames = toolMaxFrames;
    } else if (id === "trim_clip") {
      const sMs = Math.max(0, Math.round((Number(toolStartSec) || 0) * 1000));
      const eMs = Math.max(0, Math.round((Number(toolEndSec) || 0) * 1000));
      if (eMs <= sMs + 40) {
        onNotifyError("结束时间必须比开始时间晚至少 0.1 秒");
        return;
      }
      params.start_ms = sMs;
      params.end_ms = eMs;
    } else if (id === "quick_tts") {
      if (!toolTtsText.trim()) {
        onNotifyError("请输入要合成配音的台词文案");
        return;
      }
      params.text = toolTtsText.trim();
      params.provider = toolTtsProvider;
      if (toolTtsVoice.trim()) params.voice = toolTtsVoice.trim();
    }

    setToolRunning(true);
    setToolResult(null);
    try {
      const res = await invoke<ToolRunResult>("editor_run_tool", {
        toolId: id,
        params,
      });
      const toRegister: string[] = [];
      if (res.output_path) toRegister.push(res.output_path);
      if (res.sheets) {
        for (const s of res.sheets) {
          if (s.sheet_path) toRegister.push(s.sheet_path);
        }
      }
      await Promise.all(
        toRegister.map(async (p) => {
          const handle = await invoke<string | null>("editor_register_media_handle", { path: p }).catch(() => null);
          registerMediaHandle(p, handle);
        }),
      );
      setToolResult(res);
      onNotifyOk(`${activeTool.name}已完成`);
    } catch (err) {
      onNotifyError(publicErr(err, `${activeTool.name}执行失败`));
    } finally {
      setToolRunning(false);
    }
  }

  function renderProjectActions(item: ProjectSummary) {
    const disabled = Boolean(busyTask || localBusy);
    return (
      <div className="hm-proj-actions">
        <button
          type="button"
          className="hm-proj-action-btn is-primary"
          disabled={disabled}
          onClick={() => onOpenProjectPath(item.project_path)}
        >
          打开剪辑
        </button>
        <button
          type="button"
          className="hm-proj-action-btn"
          disabled={disabled}
          onClick={() => openRenameModal(item)}
          title="重命名工程"
        >
          重命名
        </button>
        <button
          type="button"
          className="hm-proj-action-btn"
          disabled={disabled}
          onClick={() => void handleDuplicate(item)}
          title="复制一份工程配置（不复制原视频）"
        >
          副本
        </button>
        <button
          type="button"
          className="hm-proj-action-btn"
          onClick={() => void invoke("editor_reveal_path", { path: item.project_dir })}
          title="在访达 / 文件管理器中查看"
        >
          目录
        </button>
        <button
          type="button"
          className="hm-proj-action-btn is-danger"
          disabled={disabled}
          onClick={() => openDeleteConfirm(item)}
          title="删除本地工程（不删原片）"
        >
          删除
        </button>
      </div>
    );
  }

  function renderProjectsPanel(showHeaderTitle: boolean) {
    return (
      <section aria-label="本地工程管理">
        {showHeaderTitle && (
          <div className="hm-hub-section-head" style={{ marginBottom: 12 }}>
            <h2>本地工程管理 ({projects.length})</h2>
          </div>
        )}
        <div className="hm-proj-toolbar" style={{ marginBottom: 12 }}>
          <div className="hm-proj-filters">
            {(
              [
                ["all", "全部"],
                ["dubbed", "含配音"],
                ["exported", "已导出"],
              ] as Array<[ProjectFilter, string]>
            ).map(([key, label]) => (
              <button
                key={key}
                type="button"
                className={`hm-proj-filter-btn ${filter === key ? "is-active" : ""}`}
                onClick={() => setFilter(key)}
              >
                {label}
              </button>
            ))}
          </div>

          <div className="hm-proj-controls">
            <input
              type="search"
              className="hm-hub-search"
              placeholder="搜索工程名称…"
              value={searchQuery}
              onChange={(e) => setSearchQuery(e.target.value)}
            />
            <select
              aria-label="排序方式"
              className="hm-hub-select"
              value={sortBy}
              onChange={(e) => setSortBy(e.target.value as ProjectSort)}
            >
              <option value="modified">最近修改</option>
              <option value="name">工程名称</option>
              <option value="duration">成片时长</option>
              <option value="size">缓存占用</option>
            </select>
            <button
              type="button"
              className="hm-btn hm-btn-sm"
              onClick={() => setViewStyle((v) => (v === "grid" ? "list" : "grid"))}
              title="切换视图"
            >
              {viewStyle === "grid" ? "☰ 列表" : "⊞ 网格"}
            </button>
            <button
              type="button"
              className="hm-btn hm-btn-sm"
              onClick={() => {
                setSection("dubbing");
                void refreshStorageOverview(false);
              }}
              disabled={Boolean(busyTask || localBusy)}
              title="查看并清理工程缓存、孤儿云端素材与历史配乐缓存"
            >
              存储管理
              {totalReclaimableCacheBytes > 0 && (
                <span className="hm-storage-pill">{formatBytes(totalReclaimableCacheBytes)}</span>
              )}
            </button>
            <button
              type="button"
              className="hm-btn hm-btn-sm"
              onClick={onOpenProjectPicker}
              disabled={Boolean(busyTask || localBusy)}
              title="从文件系统打开非托管目录中的工程文件（.hmproj.json）"
            >
              打开外部工程
            </button>
            <button
              type="button"
              className="hm-btn hm-btn-sm"
              onClick={() => void onRefreshProjects()}
              disabled={Boolean(busyTask || localBusy)}
            >
              刷新
            </button>
          </div>
        </div>

        {filteredProjects.length === 0 ? (
          <div className="hm-hub-empty">
            <p>
              {projects.length === 0
                ? "本地还没有剪辑工程，点击顶部「开始创作」导入视频片段即可生成。"
                : "没有符合当前筛选或搜索条件的工程。"}
            </p>
            <button type="button" className="hm-btn hm-btn-primary" onClick={onStartCreation}>
              + 开始创作
            </button>
          </div>
        ) : viewStyle === "grid" ? (
          <div className="hm-proj-grid">
            {filteredProjects.map((item) => {
              const isEditing = activeProjectPath === item.project_path;
              const thumbUrl = item.poster_path
                ? buildMediaUrl(mediaBaseUrl, mediaToken, item.poster_path)
                : "";
              return (
                <article
                  key={item.project_path}
                  className={`hm-proj-card ${isEditing ? "is-editing" : ""}`}
                  onContextMenu={(e) => openProjectContextMenu(e, item)}
                >
                  <div
                    className="hm-proj-thumb"
                    onClick={() => onOpenProjectPath(item.project_path)}
                  >
                    {thumbUrl ? (
                      <img src={thumbUrl} alt={item.name} draggable={false} />
                    ) : (
                      <div className="hm-proj-thumb-fallback">{item.aspect_ratio}</div>
                    )}
                    {isEditing && <span className="hm-proj-active-pill">正在编辑</span>}
                    <span className="hm-proj-dur-pill">
                      {formatDurationShort(item.duration_ms)}
                    </span>
                  </div>

                  <div className="hm-proj-body">
                    <div className="hm-proj-title-row">
                      <h3
                        className="hm-proj-title"
                        onClick={() => onOpenProjectPath(item.project_path)}
                        title={item.name}
                      >
                        {item.name}
                      </h3>
                      <span className="hm-meta-chip">rev {item.revision}</span>
                    </div>

                    <div className="hm-proj-meta">
                      <span>
                        {item.clip_count} 片段 · {item.subtitle_count} 字幕
                        {item.dub_count > 0 ? ` · ${item.dub_count} 配音` : ""}
                      </span>
                      <span
                        title={`工程目录 ${formatBytes(item.disk_bytes)}（其中可清理缓存 ${formatBytes(item.cache_bytes || 0)}）${
                          (item.cloud_cache_bytes || 0) > 0
                            ? ` · 关联云端缓存 ${formatBytes(item.cloud_cache_bytes || 0)}`
                            : ""
                        }`}
                      >
                        {formatModifiedTime(item.modified_secs, locale)} ·{" "}
                        {formatBytes(item.disk_bytes)}
                      </span>
                    </div>

                    <div className="hm-proj-tags">
                      <span className="hm-proj-tag">
                        {item.width}×{item.height}
                      </span>
                      {item.cloud_source_label && (
                        <span className="hm-proj-tag is-cloud">{item.cloud_source_label}</span>
                      )}
                      {item.has_render && (
                        <span className="hm-proj-tag is-green">已出成片</span>
                      )}
                      {item.has_jianying_export && (
                        <span className="hm-proj-tag is-amber">已导剪映</span>
                      )}
                    </div>

                    {renderProjectActions(item)}
                  </div>
                </article>
              );
            })}
          </div>
        ) : (
          <div className="hm-proj-list">
            {filteredProjects.map((item) => {
              const isEditing = activeProjectPath === item.project_path;
              const thumbUrl = item.poster_path
                ? buildMediaUrl(mediaBaseUrl, mediaToken, item.poster_path)
                : "";
              return (
                <article
                  key={item.project_path}
                  className={`hm-proj-row ${isEditing ? "is-editing" : ""}`}
                  onContextMenu={(e) => openProjectContextMenu(e, item)}
                >
                  <div
                    className="hm-proj-row-thumb"
                    onClick={() => onOpenProjectPath(item.project_path)}
                  >
                    {thumbUrl ? (
                      <img src={thumbUrl} alt={item.name} draggable={false} />
                    ) : (
                      <div className="hm-proj-thumb-fallback">{item.aspect_ratio}</div>
                    )}
                  </div>
                  <div className="hm-proj-row-info">
                    <div className="hm-proj-title-row">
                      <h3
                        className="hm-proj-title"
                        onClick={() => onOpenProjectPath(item.project_path)}
                      >
                        {item.name} {isEditing ? "（正在编辑）" : ""}
                      </h3>
                      {item.cloud_source_label && (
                        <span className="hm-proj-tag is-cloud">{item.cloud_source_label}</span>
                      )}
                    </div>
                    <div className="hm-proj-meta">
                      <span>
                        {formatClock(item.duration_ms)} · {item.clip_count} 片段 ·{" "}
                        {item.subtitle_count} 字幕 · {item.bgm_count} 配乐 · {item.width}×
                        {item.height}
                      </span>
                      <span
                        title={`工程目录 ${formatBytes(item.disk_bytes)}（其中可清理缓存 ${formatBytes(item.cache_bytes || 0)}）${
                          (item.cloud_cache_bytes || 0) > 0
                            ? ` · 关联云端缓存 ${formatBytes(item.cloud_cache_bytes || 0)}`
                            : ""
                        }`}
                      >
                        {formatModifiedTime(item.modified_secs, locale)} ·{" "}
                        {formatBytes(item.disk_bytes)}
                      </span>
                    </div>
                  </div>
                  {renderProjectActions(item)}
                </article>
              );
            })}
          </div>
        )}
      </section>
    );
  }

  return (
    <div className="hm-hub-shell">
      {/* LEFT NAVIGATION RAIL */}
      <aside className="hm-hub-rail" aria-label="主导航">
        <div className="hm-hub-rail-top">
          <div className="hm-hub-brand">
            <img src={logo} alt="" className="hm-hub-brand-logo" draggable={false} />
            <div className="hm-hub-brand-text">
              <strong>慧梦剪辑</strong>
              <button
                type="button"
                className="hm-hub-brand-link"
                onClick={openPlatformWebsite}
                title={`访问慧梦 AI 短剧创作平台 ${PLATFORM_WEBSITE_URL}`}
              >
                tapxflow.com ↗
              </button>
            </div>
          </div>

          <nav className="hm-hub-nav">
            {(
              [
                ["home", "首页"],
                ["styles", "剪辑样式库", packs.length],
                ["tools", "小工具箱", MINI_TOOL_REGISTRY.length],
                ["projects", "本地工程", projects.length],
                ["archive", "归档素材", recentVideos.length],
                ["dubbing", "引擎与设置"],
              ] as Array<[HubSection, string, number?]>
            ).map(([key, label, count]) => (
              <button
                key={key}
                type="button"
                className={`hm-hub-nav-btn ${section === key ? "is-active" : ""}`}
                aria-current={section === key ? "page" : undefined}
                title={label} aria-label={label}
                onClick={() => setSection(key)}
              >
                <span className="hm-hub-nav-left">
                  <NavIcon name={key} />
                  <span>{label}</span>
                </span>
                {count !== undefined && <span className="hm-hub-nav-pill">{count}</span>}
              </button>
            ))}

            <div className="hm-hub-rail-divider" />
            <AvSync busy={Boolean(busyTask || localBusy || toolRunning)} notify={onNotifyOk} notifyError={onNotifyError} />

            {agentBridgeEnabled && (
              <button type="button" className="hm-hub-nav-btn" title="Agent 连接器" aria-label="Agent 连接器" onClick={onOpenAgentModal}>
                <span className="hm-hub-nav-left">
                  <NavIcon name="agent" />
                  <span>Agent 连接器</span>
                </span>
              </button>
            )}
          </nav>

          <div className="hm-hub-rail-promo-wrap">
            <button
              type="button"
              className="hm-hub-promo-card"
              onClick={openPlatformWebsite}
              title={`访问慧梦 AI 短剧创作平台 ${PLATFORM_WEBSITE_URL}`}
            >
              <div className="hm-hub-promo-visual">
                <img
                  src={studioPromoPreview}
                  alt="慧梦 AI 短剧网页创作工作台预览"
                  className="hm-hub-promo-img"
                  draggable={false}
                />
                <div className="hm-hub-promo-img-shine" aria-hidden="true" />
                <span className="hm-hub-promo-pill">慧梦网页版</span>
              </div>
              <div className="hm-hub-promo-bottom">
                <strong className="hm-hub-promo-title">AI 短剧一站生成</strong>
                <span className="hm-hub-promo-desc">剧本 · 角色 · 分镜 · 视频</span>
                <span className="hm-hub-promo-cta">tapxflow.com ↗</span>
              </div>
            </button>
          </div>
        </div>

        <div className="hm-hub-rail-bottom">
          <button
            type="button"
            className="hm-hub-connector-card hm-hub-cloud-card"
            onClick={openCloudPullModal}
            title={
              cloudAuth?.logged_in
                ? `已登录 ${cloudAuth.user?.username ?? ""} (${formatServerHost(cloudAuth.base_url)})，点击拉取网页项目`
                : "登录慧梦网页版账号并拉取项目视频"
            }
          >
            <span className="hm-hub-connector-head">
              <span
                className={cloudAuth?.logged_in ? "hm-live-dot is-alive" : "hm-live-dot"}
                aria-hidden="true"
              />
              {cloudAuth?.logged_in
                ? cloudAuth.user?.username || "已登录云端"
                : "登录慧梦云端"}
            </span>
            <span className="hm-hub-connector-sub">
              {cloudAuth?.logged_in
                ? `${formatServerHost(cloudAuth.base_url)} · 拉取项目`
                : "拉取网页项目视频"}
            </span>
          </button>

          {agentBridgeEnabled && (
            <button type="button" className="hm-hub-connector-card" onClick={onOpenAgentModal}
              title={ipcPort ? `查看本地连接 · ${ipcPort}${encoderName ? ` · ${encoderName}` : ""}` : encoderName || "查看本地连接"}>
              <span className="hm-hub-connector-head">
                <span className={ipcPort ? "hm-live-dot is-alive" : "hm-live-dot"} aria-hidden="true" />
                {ipcPort ? "本地引擎已就绪" : "本地引擎待命中"}
              </span>
              <span className="hm-hub-connector-sub">Codex / WorkBuddy</span>
            </button>
          )}
        </div>
      </aside>

      {/* RIGHT CONTENT CANVAS */}
      <main key={section} className={"hm-hub-main" + (section === "styles" ? " is-gallery" : "")}>
        {section === "styles" && <StyleGallery onUse={onStartWithStyle} busy={!!busyTask} />}
        {section === "home" && (
          <>
            <section className="hm-hub-hero" aria-label="开始创作">
              <div className="hm-hub-hero-copy">
                <h1 className="hm-hub-hero-title">本地自动剪辑与工程工作台</h1>
                <p className="hm-hub-hero-desc">
                  保留原片对白，剪辑画面、字幕与背景音乐，支持导出成片和剪映草稿。
                </p>
              </div>
              <div className="hm-hub-hero-actions">
                <button
                  type="button"
                  className="hm-hub-cta-primary"
                  disabled={Boolean(busyTask)}
                  onClick={onStartCreation}
                >
                  <span>＋</span>
                  <span>开始创作</span>
                </button>
                <button
                  type="button"
                  className="hm-hub-cta-resume"
                  disabled={Boolean(busyTask)}
                  onClick={openCloudPullModal}
                >
                  <span>☁</span>
                  <span>云端拉取项目</span>
                </button>
                {activeProjectPath && activeProjectName && (
                  <button type="button" className="hm-hub-cta-resume" onClick={onResumeStudio}>
                    继续编辑：{activeProjectName} →
                  </button>
                )}
              </div>
            </section>

            <section className="hm-hub-platform-strip" aria-label="慧梦网页端创作平台">
              <div className="hm-hub-platform-copy">
                <span className="hm-hub-platform-badge">慧梦网页版</span>
                <span className="hm-hub-platform-text">
                  剧本创作 · 角色场景 · 分镜视频一站生成，一键拉取到本地精剪
                </span>
              </div>
              <button
                type="button"
                className="hm-hub-platform-btn"
                onClick={openPlatformWebsite}
              >
                访问 {PLATFORM_WEBSITE_URL} ↗
              </button>
            </section>

            <section>
              <div className="hm-hub-section-head" style={{ marginBottom: 10 }}>
                <h2>快捷小工具</h2>
                <button
                  type="button"
                  className="hm-link-btn"
                  onClick={() => setSection("tools")}
                >
                  查看全部工具 →
                </button>
              </div>
              <div className="hm-hub-tools-strip">
                {MINI_TOOL_REGISTRY.map((tool) => (
                  <button
                    key={tool.id}
                    type="button"
                    className={`hm-hub-tool-tile tone-${tool.tone}`}
                    onClick={() => handleTileClick(tool)}
                  >
                    <div className="hm-hub-tool-tile-top">
                      <span className="hm-hub-tool-icon" aria-hidden="true">
                        {tool.icon}
                      </span>
                      <span className="hm-hub-tool-badge">{tool.badge}</span>
                    </div>
                    <div className="hm-hub-tool-name">{tool.name}</div>
                    <div className="hm-hub-tool-desc">{tool.subtitle}</div>
                  </button>
                ))}
              </div>
            </section>

            {renderProjectsPanel(false)}
          </>
        )}

        {section === "tools" && (
          <div className="hm-tools-category-stack">
            <div className="hm-hub-section-head">
              <h2>本地工具箱（可独立运行 / 持续扩展）</h2>
            </div>
            {categorizedTools.map((group) => (
              <section key={group.category}>
                <h3 style={{ margin: "0 0 10px", fontSize: 13, color: "#9ca5bf" }}>
                  {group.label}
                </h3>
                <div className="hm-hub-tools-strip">
                  {group.items.map((tool) => (
                    <button
                      key={tool.id}
                      type="button"
                      className={`hm-hub-tool-tile tone-${tool.tone}`}
                      onClick={() => handleTileClick(tool)}
                    >
                      <div className="hm-hub-tool-tile-top">
                        <span className="hm-hub-tool-icon" aria-hidden="true">
                          {tool.icon}
                        </span>
                        <span className="hm-hub-tool-badge">{tool.badge}</span>
                      </div>
                      <div className="hm-hub-tool-name">{tool.name}</div>
                      <div className="hm-hub-tool-desc">{tool.subtitle}</div>
                    </button>
                  ))}
                </div>
              </section>
            ))}

            <div className="hm-tools-ext-note">
              所有独立工具均通过统一的 <code>hm-edit tool list</code> /{" "}
              <code>hm_tool_run</code> 注册表对外暴露，Codex 与 WorkBuddy 也可以直接调用任意小工具并查看输出目录（{" "}
              <code>~/.huimeng/editor/toolbox</code>）。后续新增工具只需在引擎与注册表中追加条目即可同步出现在本界面与 MCP 工具列表。
            </div>
          </div>
        )}

        {section === "projects" && renderProjectsPanel(true)}

        {section === "archive" && (
          <section>
            <div className="hm-hub-section-head" style={{ marginBottom: 12 }}>
              <h2>慧梦本地归档视频（~/Movies/Huimeng）</h2>
              <button
                type="button"
                className="hm-btn hm-btn-primary hm-btn-sm"
                onClick={onStartCreation}
              >
                + 选择其他本地视频
              </button>
            </div>
            {recentVideos.length === 0 ? (
              <div className="hm-hub-empty">
                <p>~/Movies/Huimeng 暂无归档成片，可直接点击上方选择本地任意文件夹中的 MP4 / MOV。</p>
              </div>
            ) : (
              <div className="hm-archive-grid">
                {recentVideos.map((v) => (
                  <article
                  key={v.path}
                  className="hm-archive-card"
                  onContextMenu={(e) => openArchiveContextMenu(e, v)}
                >
                    <strong className="hm-ellipsis" title={v.path}>
                      {v.name}
                    </strong>
                    <div className="hm-proj-meta">
                      <span>{formatBytes(v.size_bytes)}</span>
                      <span>{formatModifiedTime(v.modified_secs, locale)}</span>
                    </div>
                    <div className="hm-action-pair">
                      <button
                        type="button"
                        className="hm-btn hm-btn-primary hm-btn-sm hm-flex-1"
                        onClick={() => onOpenArchiveVideo(v.path)}
                      >
                        新建工程剪辑
                      </button>
                      <button
                        type="button"
                        className="hm-btn hm-btn-sm"
                        onClick={() => void invoke("editor_reveal_path", { path: v.path })}
                      >
                        目录
                      </button>
                    </div>
                  </article>
                ))}
              </div>
            )}
          </section>
        )}

        {section === "dubbing" && (
          <section style={{ maxWidth: 560 }} className="hm-pane-stack">
            <div className="hm-hub-section-head">
              <h2>引擎配置与外观主题</h2>
            </div>
            <div className="hm-tool-card hm-platform-settings-card">
              <div>
                <h3>慧梦 AI 短剧平台（网页端）</h3>
                <p className="hm-platform-settings-desc">
                  在网页端完成剧本、资产、分镜与视频生成，回到客户端一键按序拉取剪辑与导出剪映草稿。
                </p>
              </div>
              <button
                type="button"
                className="hm-hub-platform-btn"
                onClick={openPlatformWebsite}
              >
                {PLATFORM_WEBSITE_URL} ↗
              </button>
            </div>
            <div className="hm-tool-card">
              <div className="hm-provider-status">
                <strong>慧梦云端账号：</strong>
                {dubStatus?.huimeng_cloud.auth_source === "cli"
                  ? cloudAuth?.logged_in
                    ? `当前由环境变量 / huimeng CLI 授权生效（${formatServerHost(dubStatus.huimeng_cloud.base_url)}，覆盖已登录账号 ${cloudAuth.user?.username || ""}）`
                    : `已自动复用 huimeng CLI 授权（${formatServerHost(dubStatus.huimeng_cloud.base_url)}）`
                  : dubStatus?.huimeng_cloud.auth_source === "account" || cloudAuth?.logged_in
                    ? `已登录 ${dubStatus?.huimeng_cloud.account_username || cloudAuth?.user?.username || "当前账号"}（${formatServerHost(dubStatus?.huimeng_cloud.base_url || cloudAuth?.base_url || "https://tapxflow.com")}）· 云端项目拉取、配音与配乐自动复用当前账号`
                    : "未登录（登录慧梦账号即可使用云端能力，无需手动填写 API Key；也支持 huimeng login CLI 授权）"}
                <br />
                <strong>本机系统语音（离线免费）：</strong>
                可用 {dubStatus?.system_voices.length ?? 0} 个音色
                {dubStatus?.system_voices[0]
                  ? `（默认 ${dubStatus.system_voices[0].voice_id}）`
                  : ""}
                <br />
                <strong>慧梦云端语音：</strong>
                {dubLoading
                  ? "检测中…"
                  : dubLoadError
                    ? `检测失败：${dubLoadError}`
                    : dubStatus?.huimeng_cloud.message || "点击刷新状态检测"}
              </div>
              <div className="hm-action-pair" style={{ marginTop: 12 }}>
                <button
                  type="button"
                  className={cloudAuth?.logged_in ? "hm-btn hm-btn-sm" : "hm-btn hm-btn-primary hm-btn-sm"}
                  onClick={openCloudPullModal}
                >
                  {cloudAuth?.logged_in ? "管理账号 / 拉取项目" : "登录慧梦账号"}
                </button>
                <button
                  type="button"
                  className="hm-btn hm-btn-sm"
                  disabled={dubLoading}
                  onClick={() => setDubRefreshSeq((n) => n + 1)}
                >
                  {dubLoading ? "刷新中…" : "刷新状态"}
                </button>
              </div>
            </div>

            <div className="hm-tool-card hm-storage-card">
              <div className="hm-storage-head">
                <h3>本地存储与缓存管理</h3>
                <div className="hm-action-pair">
                  {storageOverview && (
                    <button
                      type="button"
                      className="hm-btn hm-btn-sm"
                      onClick={() =>
                        void invoke("editor_reveal_path", { path: storageOverview.data_root })
                      }
                    >
                      打开目录
                    </button>
                  )}
                  <button
                    type="button"
                    className="hm-btn hm-btn-sm"
                    disabled={storageLoading || Boolean(localBusy)}
                    onClick={() => void refreshStorageOverview(false)}
                  >
                    {storageLoading ? "扫描中…" : "刷新统计"}
                  </button>
                </div>
              </div>

              {storageError && <p className="hm-storage-note" style={{ color: "#fda4af" }}>{storageError}</p>}

              {storageOverview ? (
                <>
                  <div className="hm-storage-summary">
                    数据目录总占用：{formatBytes(storageOverview.total_bytes)}（工程 {storageOverview.projects_count} 个，占 {formatBytes(storageOverview.projects_total_bytes)}；云端素材缓存 {formatBytes(storageOverview.cloud_cache_total_bytes)}）
                  </div>

                  <div className="hm-storage-list">
                    <label className={`hm-storage-row ${storageOverview.projects_cache_bytes === 0 ? "is-empty" : ""}`}>
                      <input
                        type="checkbox"
                        checked={
                          cleanupSelection.clear_project_caches &&
                          storageOverview.projects_cache_bytes > 0
                        }
                        disabled={storageOverview.projects_cache_bytes === 0 || Boolean(localBusy)}
                        onChange={(e) =>
                          setCleanupSelection((prev) => ({
                            ...prev,
                            clear_project_caches: e.target.checked,
                          }))
                        }
                      />
                      <span className="hm-storage-row-info">
                        <strong>各工程渲染与预览缓存</strong>
                        <span>保留工程配置、封面、配音与分离原声，可随时重建</span>
                      </span>
                      <span className="hm-storage-size">{formatBytes(storageOverview.projects_cache_bytes)}</span>
                    </label>

                    <label className={`hm-storage-row ${storageOverview.cloud_cache_orphan_bytes === 0 ? "is-empty" : ""}`}>
                      <input
                        type="checkbox"
                        checked={
                          cleanupSelection.clear_orphan_cloud_cache &&
                          storageOverview.cloud_cache_orphan_bytes > 0
                        }
                        disabled={storageOverview.cloud_cache_orphan_bytes === 0 || Boolean(localBusy)}
                        onChange={(e) =>
                          setCleanupSelection((prev) => ({
                            ...prev,
                            clear_orphan_cloud_cache: e.target.checked,
                          }))
                        }
                      />
                      <span className="hm-storage-row-info">
                        <strong>无工程引用的孤儿云端素材</strong>
                        <span>{storageOverview.cloud_cache_orphan_files} 个文件，后续可从云端重新拉取</span>
                      </span>
                      <span className="hm-storage-size">{formatBytes(storageOverview.cloud_cache_orphan_bytes)}</span>
                    </label>

                    <label className={`hm-storage-row ${storageOverview.scoring_jobs_orphan_bytes === 0 ? "is-empty" : ""}`}>
                      <input
                        type="checkbox"
                        checked={
                          cleanupSelection.clear_orphan_scoring_jobs &&
                          storageOverview.scoring_jobs_orphan_bytes > 0
                        }
                        disabled={storageOverview.scoring_jobs_orphan_bytes === 0 || Boolean(localBusy)}
                        onChange={(e) =>
                          setCleanupSelection((prev) => ({
                            ...prev,
                            clear_orphan_scoring_jobs: e.target.checked,
                          }))
                        }
                      />
                      <span className="hm-storage-row-info">
                        <strong>无工程引用的历史配乐与分离缓存</strong>
                        <span>{storageOverview.scoring_jobs_orphan_files} 个文件，已自动保留 motif_bank 与工程引用音频</span>
                      </span>
                      <span className="hm-storage-size">{formatBytes(storageOverview.scoring_jobs_orphan_bytes)}</span>
                    </label>

                    <label className={`hm-storage-row ${storageOverview.toolbox_cleanable_bytes === 0 ? "is-empty" : ""}`}>
                      <input
                        type="checkbox"
                        checked={
                          cleanupSelection.clear_toolbox_outputs &&
                          storageOverview.toolbox_cleanable_bytes > 0
                        }
                        disabled={storageOverview.toolbox_cleanable_bytes === 0 || Boolean(localBusy)}
                        onChange={(e) =>
                          setCleanupSelection((prev) => ({
                            ...prev,
                            clear_toolbox_outputs: e.target.checked,
                          }))
                        }
                      />
                      <span className="hm-storage-row-info">
                        <strong>小工具箱历史输出</strong>
                        <span>仅清理未被任何工程引用的 ~/.huimeng/editor/toolbox 产物</span>
                      </span>
                      <span className="hm-storage-size">{formatBytes(storageOverview.toolbox_cleanable_bytes)}</span>
                    </label>
                  </div>

                  {storageOverview.unreadable_projects > 0 && (
                    <p className="hm-storage-note" style={{ color: "#fcd34d" }}>
                      检测到 {storageOverview.unreadable_projects} 个无法读取的工程文件，为防止误删，已暂缓清理孤儿云端素材、配乐缓存与小工具输出。
                    </p>
                  )}
                  {storageOverview.samples_total_bytes > 0 && (
                    <p className="hm-storage-note">
                      示例素材目录（samples）当前占用 {formatBytes(storageOverview.samples_total_bytes)}，不会自动删除。
                    </p>
                  )}

                  <div className="hm-action-pair">
                    <button
                      type="button"
                      className="hm-btn hm-btn-primary hm-btn-sm"
                      disabled={selectedCleanupBytes <= 0 || Boolean(localBusy) || storageLoading}
                      onClick={() => void handleCleanupStorage()}
                    >
                      {selectedCleanupBytes > 0
                        ? `一键释放选中空间（${formatBytes(selectedCleanupBytes)}）`
                        : "当前无可清理空间"}
                    </button>
                  </div>
                </>
              ) : (
                <p className="hm-storage-note">
                  {storageLoading ? "正在统计本地缓存占用…" : "点击「刷新统计」查看各目录空间占用。"}
                </p>
              )}
            </div>
          </section>
        )}
      </main>

      {/* RENAME PROJECT DIALOG */}
      <dialog ref={renameDialogRef} className="hm-tool-dialog" aria-labelledby="rename-dlg-title">
        <form className="hm-dialog-inner" onSubmit={(e) => void submitRename(e)}>
          <div className="hm-dialog-head">
            <h1 id="rename-dlg-title">重命名工程</h1>
            <button
              type="button"
              className="hm-btn hm-btn-sm"
              onClick={() => renameDialogRef.current?.close()}
            >
              取消
            </button>
          </div>
          <label className="hm-field">
            <span>新工程名称</span>
            <input
              type="text"
              maxLength={80}
              value={renameInput}
              onChange={(e) => setRenameInput(e.target.value)}
              autoFocus
            />
          </label>
          <div className="hm-action-pair">
            <button
              type="submit"
              className="hm-btn hm-btn-primary hm-flex-1"
              disabled={!renameInput.trim() || Boolean(localBusy)}
            >
              保存名称
            </button>
          </div>
        </form>
      </dialog>

      {/* SAFE DELETE CONFIRMATION DIALOG */}
      <dialog ref={deleteDialogRef} className="hm-tool-dialog" aria-labelledby="delete-dlg-title">
        <div className="hm-dialog-inner">
          <div className="hm-dialog-head">
            <h1 id="delete-dlg-title">删除本地工程</h1>
            <button
              type="button"
              className="hm-btn hm-btn-sm hm-dialog-close-x"
              aria-label="关闭"
              onClick={() => deleteDialogRef.current?.close()}
            >
              ×
            </button>
          </div>
          <p className="hm-dialog-desc">
            确定删除工程「<strong>{deletePlan?.project_name || deleteTarget?.name}</strong>」吗？
          </p>

          <div className="hm-delete-breakdown">
            <div className="hm-delete-row">
              <span>工程配置及目录内缓存</span>
              <strong>
                {deletePlan
                  ? formatBytes(deletePlan.project_dir_bytes)
                  : deleteTarget
                    ? formatBytes(deleteTarget.disk_bytes)
                    : "计算中…"}
              </strong>
            </div>
            <div className="hm-delete-path">
              {deletePlan?.project_dir || deleteTarget?.project_dir}
            </div>

            {deletePlanLoading && (
              <p className="hm-delete-note">正在扫描关联云端缓存与导出文件…</p>
            )}

            {deletePlan && deletePlan.exclusive_cloud_cache_bytes > 0 && deletePlan.unreadable_sibling_projects === 0 && (
              <label className="hm-delete-check">
                <input
                  type="checkbox"
                  checked={deleteCloudCache}
                  onChange={(e) => setDeleteCloudCache(e.target.checked)}
                />
                <span>
                  同时清理仅本工程使用的云端缓存素材（
                  {deletePlan.exclusive_cloud_cache_file_count} 个文件，释放{" "}
                  <strong>{formatBytes(deletePlan.exclusive_cloud_cache_bytes)}</strong>
                  ，后续可从云端重新拉取）
                </span>
              </label>
            )}

            {deletePlan && deletePlan.shared_cloud_cache_file_count > 0 && (
              <p className="hm-delete-note">
                另有 {deletePlan.shared_cloud_cache_file_count} 个云端缓存文件被其他本地工程共享或无法安全确认引用，将自动保留。
              </p>
            )}

            {deletePlan && deletePlan.unreadable_sibling_projects > 0 && (
              <p className="hm-delete-note" style={{ color: "#fcd34d" }}>
                检测到 {deletePlan.unreadable_sibling_projects} 个无法读取的工程文件，已暂停自动清理云端缓存以防误删。
              </p>
            )}

            {deletePlan && deletePlan.in_dir_exports.length > 0 && (
              <div className="hm-delete-warning">
                <div className="hm-delete-warning-head">
                  <strong>检测到工程目录内存在导出文件，删除后将一并移除！</strong>
                  <button
                    type="button"
                    className="hm-btn hm-btn-sm"
                    onClick={() =>
                      void invoke("editor_reveal_path", { path: deletePlan.project_dir })
                    }
                  >
                    打开目录
                  </button>
                </div>
                <ul className="hm-delete-warning-list">
                  {deletePlan.in_dir_exports.slice(0, 6).map((f) => (
                    <li key={f.path}>
                      {f.name}（{formatBytes(f.size_bytes)}）
                    </li>
                  ))}
                  {deletePlan.in_dir_exports.length > 6 && (
                    <li>其余 {deletePlan.in_dir_exports.length - 6} 项…</li>
                  )}
                </ul>
              </div>
            )}

            {deleteError && (
              <div className="hm-delete-warning" role="alert">
                <strong>{deleteError}</strong>
              </div>
            )}

            <p className="hm-delete-note">
              {deletePlan?.has_local_external_media !== false
                ? "绝不会删除你本地硬盘中的原始视频素材文件。"
                : "本工程素材均来自云端缓存或托管目录，后续可从云端重新拉取。"}
            </p>
          </div>

          <div className="hm-action-pair">
            <button
              type="button"
              className="hm-btn hm-flex-1"
              autoFocus
              onClick={() => deleteDialogRef.current?.close()}
            >
              取消
            </button>
            <button
              type="button"
              className="hm-btn hm-btn-danger hm-flex-1"
              disabled={Boolean(localBusy) || deletePlanLoading || Boolean(deleteError && !deletePlan)}
              onClick={() => void confirmDelete()}
            >
              {deletePlan && !deletePlanLoading
                ? `删除工程并释放 ${formatBytes(computeDeleteFreedBytes(deletePlan, deleteCloudCache))}`
                : "确认删除工程"}
            </button>
          </div>
        </div>
      </dialog>

      <ContextMenu
        open={Boolean(ctxMenu)}
        x={ctxMenu?.x ?? 0}
        y={ctxMenu?.y ?? 0}
        ariaLabel={ctxMenu?.kind === "archive" ? "归档视频操作菜单" : "本地工程操作菜单"}
        items={contextMenuItems}
        onClose={closeContextMenu}
      />

      {/* STANDALONE MINI-TOOL RUNNER DIALOG */}
      <dialog ref={toolDialogRef} className="hm-tool-dialog" aria-labelledby="tool-dlg-title">
        <form className="hm-dialog-inner" onSubmit={(e) => void handleRunStandaloneTool(e)}>
          <div className="hm-dialog-head">
            <h1 id="tool-dlg-title">
              {activeTool?.icon} {activeTool?.name}
            </h1>
            <button
              type="button"
              className="hm-btn hm-btn-sm"
              onClick={() => toolDialogRef.current?.close()}
            >
              关闭
            </button>
          </div>
          <p className="hm-dialog-desc">{activeTool?.subtitle}</p>

          {activeTool?.requiresVideo && (
            <div className="hm-field">
              <span>选择输入视频</span>
              <div className="hm-action-pair">
                <input
                  type="text"
                  className="hm-flex-1"
                  readOnly
                  value={toolVideoPath}
                  placeholder="请选择本地视频文件…"
                />
                <button type="button" className="hm-btn" onClick={() => void pickToolVideo()}>
                  浏览视频…
                </button>
              </div>
            </div>
          )}

          {activeTool?.id === "extract_audio" && (
            <label className="hm-field">
              <span>输出格式</span>
              <select
                value={toolAudioMode}
                onChange={(e) =>
                  setToolAudioMode(e.target.value as "hq_mp3" | "wav" | "asr_16k")
                }
              >
                <option value="hq_mp3">高音质立体声 MP3（48kHz / 192k）</option>
                <option value="wav">无损 PCM WAV（48kHz）</option>
                <option value="asr_16k">轻音频单声道 MP3（16kHz / 云端 ASR 专用）</option>
              </select>
            </label>
          )}

          {activeTool?.id === "normalize_lufs" && (
            <label className="hm-field">
              <span>响度目标 (EBU R128)</span>
              <select
                value={toolTargetLufs}
                onChange={(e) => setToolTargetLufs(Number(e.target.value))}
              >
                <option value={-16}>-16.0 LUFS（短剧平台标准）</option>
                <option value={-14}>-14.0 LUFS（响亮输出）</option>
                <option value={-18}>-18.0 LUFS（柔和保留动态）</option>
              </select>
            </label>
          )}

          {activeTool?.id === "contact_sheet" && (
            <label className="hm-field">
              <span>抽帧格数上限</span>
              <input
                type="number"
                min={1}
                max={36}
                value={toolMaxFrames}
                onChange={(e) => setToolMaxFrames(Math.max(1, Math.min(36, Number(e.target.value))))}
              />
            </label>
          )}

          {activeTool?.id === "trim_clip" && (
            <div className="hm-row-2col">
              <label className="hm-field">
                <span>开始秒数</span>
                <input
                  type="number"
                  step={0.1}
                  min={0}
                  value={toolStartSec}
                  onChange={(e) => setToolStartSec(e.target.value)}
                />
              </label>
              <label className="hm-field">
                <span>结束秒数</span>
                <input
                  type="number"
                  step={0.1}
                  min={0.1}
                  value={toolEndSec}
                  onChange={(e) => setToolEndSec(e.target.value)}
                />
              </label>
            </div>
          )}

          {activeTool?.id === "quick_tts" && (
            <>
              <div className="hm-row-2col">
                <label className="hm-field">
                  <span>合成引擎</span>
                  <select
                    value={toolTtsProvider}
                    onChange={(e) => {
                      const next = e.target.value as "system_tts" | "huimeng_cloud";
                      setToolTtsProvider(next);
                      setToolTtsVoice(
                        next === "huimeng_cloud"
                          ? dubStatus?.huimeng_cloud.voices[0]?.voice_id || ""
                          : dubStatus?.system_voices[0]?.voice_id || "Tingting",
                      );
                    }}
                  >
                    <option value="system_tts">系统离线语音（免费）</option>
                    <option value="huimeng_cloud">慧梦云端语音</option>
                  </select>
                </label>
                <label className="hm-field">
                  <span>音色名称</span>
                  {toolTtsProvider === "system_tts" &&
                  (dubStatus?.system_voices.length ?? 0) > 0 ? (
                    <select
                      value={toolTtsVoice}
                      onChange={(e) => setToolTtsVoice(e.target.value)}
                    >
                      {dubStatus!.system_voices.map((v) => (
                        <option key={v.voice_id} value={v.voice_id}>
                          {v.name}
                        </option>
                      ))}
                    </select>
                  ) : toolTtsProvider === "huimeng_cloud" &&
                    (dubStatus?.huimeng_cloud.voices.length ?? 0) > 0 ? (
                    <select
                      value={toolTtsVoice}
                      onChange={(e) => setToolTtsVoice(e.target.value)}
                    >
                      {dubStatus!.huimeng_cloud.voices.map((v) => (
                        <option key={v.voice_id} value={v.voice_id}>
                          {v.name}
                        </option>
                      ))}
                    </select>
                  ) : (
                    <input
                      type="text"
                      value={toolTtsVoice}
                      placeholder={
                        toolTtsProvider === "huimeng_cloud"
                          ? "留空使用云端默认音色"
                          : "Tingting"
                      }
                      onChange={(e) => setToolTtsVoice(e.target.value)}
                    />
                  )}
                </label>
              </div>
              {toolTtsProvider === "huimeng_cloud" &&
                (!dubStatus?.huimeng_cloud.available ||
                  !dubStatus?.huimeng_cloud.has_api_key) && (
                  <p className="hm-dialog-desc">
                    {dubStatus?.huimeng_cloud.message ||
                      "请先登录慧梦账号或运行 huimeng login 授权后再使用云端语音"}
                  </p>
                )}
              <label className="hm-field">
                <span>合成文案</span>
                <textarea
                  rows={3}
                  placeholder="输入要配音的台词或旁白…"
                  value={toolTtsText}
                  onChange={(e) => setToolTtsText(e.target.value)}
                />
              </label>
            </>
          )}

          <button
            type="submit"
            className="hm-btn hm-btn-primary"
            disabled={toolRunning}
          >
            {toolRunning ? "正在本地处理…" : "立即执行"}
          </button>

          {toolResult && (
            <div className="hm-tool-result-box">
              <div className="hm-proj-meta">
                <strong>处理完成</strong>
                <span>
                  {toolResult.size_bytes != null ? formatBytes(toolResult.size_bytes) : ""}
                  {toolResult.duration_ms != null
                    ? ` · ${formatClock(toolResult.duration_ms)}`
                    : ""}
                </span>
              </div>
              {toolResult.before_lufs != null && toolResult.after_lufs != null && (
                <div className="hm-proj-meta">
                  <span>
                    响度对比：{toolResult.before_lufs.toFixed(1)} LUFS →{" "}
                    <strong>{toolResult.after_lufs.toFixed(1)} LUFS</strong>
                  </span>
                </div>
              )}
              {toolResult.output_path &&
                /\.(mp3|wav)$/i.test(toolResult.output_path) && (
                  <audio
                    controls
                    src={buildMediaUrl(mediaBaseUrl, mediaToken, toolResult.output_path)}
                  />
                )}
              {toolResult.output_path &&
                /\.mp4$/i.test(toolResult.output_path) && (
                  <video
                    controls
                    src={buildMediaUrl(mediaBaseUrl, mediaToken, toolResult.output_path)}
                    style={{ maxHeight: 200 }}
                  />
                )}
              {toolResult.sheets && toolResult.sheets.length > 0 && (
                <div className="hm-tool-sheet-grid">
                  {toolResult.sheets.map((s) => (
                    <img
                      key={s.sheet_path}
                      src={buildMediaUrl(mediaBaseUrl, mediaToken, s.sheet_path)}
                      alt="9 宫格接触表"
                      onClick={() =>
                        void invoke("editor_reveal_path", { path: s.sheet_path })
                      }
                    />
                  ))}
                </div>
              )}
              {(toolResult.output_path || toolResult.out_dir) && (
                <button
                  type="button"
                  className="hm-btn hm-btn-sm"
                  onClick={() =>
                    void invoke("editor_reveal_path", {
                      path: toolResult.output_path || toolResult.out_dir!,
                    })
                  }
                >
                  在访达 / 文件管理器中打开
                </button>
              )}
            </div>
          )}
        </form>
      </dialog>

      <CloudPullModal
        open={cloudModalOpen}
        authStatus={cloudAuth}
        onAuthChange={handleCloudAuthChange}
        onRefreshProjects={onRefreshProjects}
        onOpenPlatformWebsite={openPlatformWebsite}
        onClose={() => setCloudModalOpen(false)}
        onPullComplete={onCloudPullComplete}
      />
    </div>
  );
}
