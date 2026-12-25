import { useCallback, useEffect, useMemo, useRef, useState, type FormEvent } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { publicErr } from "./editorTools";
import {
  computeSelectionSummary,
  episodeClipCountForScope,
  episodeHasAnyKnownCounts,
  formatEntitlementFeatureLabel,
  formatLeaseRemaining,
  formatPullBytes,
  formatSecurityErrorHint,
  formatServerHost,
  MAX_MERGE_CLIPS,
  PLATFORM_WEBSITE_URL,
  PRO_STYLE_PACK_CODES,
  type ClipScope,
  type CloudAuthStatus,
  type CloudEpisodeItem,
  type CloudProjectItem,
  type CloudProjectPage,
  type CloudPullProgress,
  type CloudPullResult,
  type DesktopDeviceItem,
  type DesktopDeviceListResponse,
  type EntitlementSnapshot,
  type PullMode,
} from "./cloudPullModel";
import "./CloudPullModal.css";

const DEFAULT_BASE_URL = "https://tapxflow.com";
const LOCAL_TEST_URL = "http://localhost:5011";

export interface CloudPullModalProps {
  open: boolean;
  authStatus: CloudAuthStatus | null;
  onAuthChange: (next: CloudAuthStatus) => void;
  onRefreshProjects: () => Promise<void>;
  onOpenPlatformWebsite: () => void;
  onClose: () => void;
  onPullComplete: (result: CloudPullResult) => void;
}

export default function CloudPullModal({
  open,
  authStatus,
  onAuthChange,
  onRefreshProjects,
  onOpenPlatformWebsite,
  onClose,
  onPullComplete,
}: CloudPullModalProps) {
  const dialogRef = useRef<HTMLDialogElement | null>(null);
  const projReqSeqRef = useRef<number>(0);
  const epReqSeqRef = useRef<number>(0);
  const mountedRef = useRef<boolean>(true);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  // Auth states
  const [authTab, setAuthTab] = useState<"password" | "email">("password");
  const [baseUrl, setBaseUrl] = useState<string>(DEFAULT_BASE_URL);
  const [username, setUsername] = useState<string>("");
  const [password, setPassword] = useState<string>("");
  const [email, setEmail] = useState<string>("");
  const [emailCode, setEmailCode] = useState<string>("");
  const [codeCooldown, setCodeCooldown] = useState<number>(0);
  const [authBusy, setAuthBusy] = useState<boolean>(false);

  // Feedback
  const [errorMsg, setErrorMsg] = useState<string>("");
  const [noticeMsg, setNoticeMsg] = useState<string>("");

  // Project / episode picker states
  const [keyword, setKeyword] = useState<string>("");
  const [projects, setProjects] = useState<CloudProjectItem[]>([]);
  const [projTotal, setProjTotal] = useState<number>(0);
  const [projPage, setProjPage] = useState<number>(1);
  const [projLoading, setProjLoading] = useState<boolean>(false);

  const [selectedProject, setSelectedProject] = useState<CloudProjectItem | null>(null);
  const [episodes, setEpisodes] = useState<CloudEpisodeItem[]>([]);
  const [epLoading, setEpLoading] = useState<boolean>(false);
  const [selectedEpIds, setSelectedEpIds] = useState<Set<number>>(new Set());

  const [clipScope, setClipScope] = useState<ClipScope>("prefer_selected");
  const [pullMode, setPullMode] = useState<PullMode>("per_episode");

  // Pulling progress state
  const [pulling, setPulling] = useState<boolean>(false);
  const [pullProgress, setPullProgress] = useState<CloudPullProgress | null>(null);
  const [cancelling, setCancelling] = useState<boolean>(false);

  // Entitlement & device management states
  const [modalTab, setModalTab] = useState<"projects" | "security">("projects");
  const [entitlement, setEntitlement] = useState<EntitlementSnapshot | null>(null);
  const [leaseBusy, setLeaseBusy] = useState<boolean>(false);
  const [styleSyncBusy, setStyleSyncBusy] = useState<boolean>(false);
  const [devices, setDevices] = useState<DesktopDeviceItem[]>([]);
  const [maxDevices, setMaxDevices] = useState<number>(3);
  const [devicesLoading, setDevicesLoading] = useState<boolean>(false);
  const [revokingDeviceId, setRevokingDeviceId] = useState<number | null>(null);

  useEffect(() => {
    const dlg = dialogRef.current;
    if (!dlg) return;
    if (open && !dlg.open) {
      setErrorMsg("");
      setNoticeMsg("");
      dlg.showModal();
    } else if (!open && dlg.open) {
      dlg.close();
    }
  }, [open]);

  useEffect(() => {
    if (authStatus?.base_url) {
      setBaseUrl(authStatus.base_url);
    }
  }, [authStatus?.base_url]);

  useEffect(() => {
    if (codeCooldown <= 0) return;
    const timer = window.setTimeout(() => setCodeCooldown((v) => Math.max(0, v - 1)), 1000);
    return () => window.clearTimeout(timer);
  }, [codeCooldown]);

  const loadProjects = useCallback(
    async (page: number, append: boolean, kw: string) => {
      const seq = ++projReqSeqRef.current;
      setProjLoading(true);
      setErrorMsg("");
      try {
        const res = await invoke<CloudProjectPage>("editor_cloud_list_projects", {
          page,
          pageSize: 20,
          keyword: kw.trim() || null,
        });
        if (!mountedRef.current || seq !== projReqSeqRef.current) return;
        setProjPage(res.page);
        setProjTotal(res.total);
        setProjects((prev) => (append ? [...prev, ...res.items] : res.items));
        if (!append && res.items.length > 0) {
          setSelectedProject((cur) => {
            if (cur && res.items.some((i) => i.id === cur.id)) return cur;
            return res.items[0];
          });
        } else if (!append && res.items.length === 0) {
          setSelectedProject(null);
          setEpisodes([]);
          setSelectedEpIds(new Set());
        }
      } catch (err) {
        if (!mountedRef.current || seq !== projReqSeqRef.current) return;
        const msg = publicErr(err, "获取云端项目列表失败");
        setErrorMsg(msg);
        if (msg.includes("登录状态已过期") || msg.includes("请先登录")) {
          onAuthChange({ logged_in: false, base_url: baseUrl, user: null });
        }
      } finally {
        if (mountedRef.current && seq === projReqSeqRef.current) {
          setProjLoading(false);
        }
      }
    },
    [baseUrl, onAuthChange],
  );

  const loadEpisodes = useCallback(
    async (projectId: number) => {
      const seq = ++epReqSeqRef.current;
      setEpLoading(true);
      setErrorMsg("");
      setEpisodes([]);
      setSelectedEpIds(new Set());
      try {
        const list = await invoke<CloudEpisodeItem[]>("editor_cloud_list_episodes", {
          projectId,
        });
        if (!mountedRef.current || seq !== epReqSeqRef.current) return;
        setEpisodes(list);
      } catch (err) {
        if (!mountedRef.current || seq !== epReqSeqRef.current) return;
        const msg = publicErr(err, "获取分集列表失败");
        setErrorMsg(msg);
        setEpisodes([]);
        if (msg.includes("登录状态已过期") || msg.includes("请先登录")) {
          onAuthChange({ logged_in: false, base_url: baseUrl, user: null });
        }
      } finally {
        if (mountedRef.current && seq === epReqSeqRef.current) {
          setEpLoading(false);
        }
      }
    },
    [baseUrl, onAuthChange],
  );

  const loggedIn = Boolean(authStatus?.logged_in);
  const selectedProjectId = selectedProject?.id ?? null;

  useEffect(() => {
    if (open && loggedIn) {
      void loadProjects(1, false, keyword);
    }
    // Load when modal opens or login succeeds; keyword searches are triggered explicitly.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [open, loggedIn]);

  const loadEntitlementAndDevices = useCallback(async () => {
    setDevicesLoading(true);
    try {
      const [ent, devRes] = await Promise.all([
        invoke<EntitlementSnapshot>("editor_entitlement_status").catch(() => null),
        invoke<DesktopDeviceListResponse>("editor_cloud_list_devices"),
      ]);
      if (!mountedRef.current) return;
      if (ent) setEntitlement(ent);
      setDevices(devRes.items || []);
      setMaxDevices(devRes.max_devices || 3);
    } catch (err) {
      if (!mountedRef.current) return;
      setErrorMsg(formatSecurityErrorHint(publicErr(err, "读取授权与设备列表失败")));
    } finally {
      if (mountedRef.current) setDevicesLoading(false);
    }
  }, []);

  const handleRefreshLease = useCallback(async () => {
    setLeaseBusy(true);
    setErrorMsg("");
    setNoticeMsg("");
    try {
      const next = await invoke<EntitlementSnapshot>("editor_entitlement_refresh");
      if (!mountedRef.current) return;
      setEntitlement(next);
      setNoticeMsg(next.active ? "已成功续签 72 小时离线授权租约" : next.reason || "当前为免费基础模式");
    } catch (err) {
      if (!mountedRef.current) return;
      setErrorMsg(formatSecurityErrorHint(publicErr(err, "续签授权租约失败，请检查网络或升级客户端后重试")));
    } finally {
      if (mountedRef.current) setLeaseBusy(false);
    }
  }, []);

  const handleSyncStylePacks = useCallback(async () => {
    setStyleSyncBusy(true);
    setErrorMsg("");
    setNoticeMsg("");
    try {
      let synced = 0;
      for (const packCode of PRO_STYLE_PACK_CODES) {
        await invoke<string>("editor_cloud_fetch_style_pack", { packCode });
        synced += 1;
      }
      if (!mountedRef.current) return;
      setNoticeMsg(`已成功同步并解密 ${synced} 套云端高级样式包`);
    } catch (err) {
      if (!mountedRef.current) return;
      setErrorMsg(formatSecurityErrorHint(publicErr(err, "同步云端高级样式包失败，请确认会员权益或先续签租约")));
    } finally {
      if (mountedRef.current) setStyleSyncBusy(false);
    }
  }, []);

  const handleRevokeDevice = useCallback(
    async (deviceId: number) => {
      setRevokingDeviceId(deviceId);
      setErrorMsg("");
      setNoticeMsg("");
      try {
        await invoke("editor_cloud_revoke_device", { deviceId });
        if (!mountedRef.current) return;
        setNoticeMsg("已移除指定设备，该设备需要重新登录");
        await loadEntitlementAndDevices();
      } catch (err) {
        if (!mountedRef.current) return;
        setErrorMsg(formatSecurityErrorHint(publicErr(err, "移除设备失败")));
      } finally {
        if (mountedRef.current) setRevokingDeviceId(null);
      }
    },
    [loadEntitlementAndDevices],
  );

  useEffect(() => {
    if (open && loggedIn && modalTab === "security") {
      void loadEntitlementAndDevices();
    }
  }, [open, loggedIn, modalTab, loadEntitlementAndDevices]);

  useEffect(() => {
    if (open && loggedIn && selectedProjectId !== null) {
      void loadEpisodes(selectedProjectId);
    }
  }, [open, loggedIn, selectedProjectId, loadEpisodes]);

  const summary = useMemo(
    () => computeSelectionSummary(episodes, selectedEpIds, clipScope, pullMode),
    [episodes, selectedEpIds, clipScope, pullMode],
  );

  async function handlePasswordLogin(e: FormEvent) {
    e.preventDefault();
    setAuthBusy(true);
    setErrorMsg("");
    setNoticeMsg("");
    try {
      const next = await invoke<CloudAuthStatus>("editor_cloud_login_password", {
        baseUrl: baseUrl.trim() || DEFAULT_BASE_URL,
        username,
        password,
      });
      setPassword("");
      onAuthChange(next);
      void invoke<EntitlementSnapshot>("editor_entitlement_refresh")
        .then((ent) => {
          if (mountedRef.current) setEntitlement(ent);
        })
        .catch(() => {});
    } catch (err) {
      setErrorMsg(formatSecurityErrorHint(publicErr(err, "登录失败，请检查账号和密码")));
    } finally {
      setAuthBusy(false);
    }
  }

  async function handleSendEmailCode() {
    setErrorMsg("");
    setNoticeMsg("");
    setAuthBusy(true);
    try {
      const msg = await invoke<string>("editor_cloud_send_email_code", {
        baseUrl: baseUrl.trim() || DEFAULT_BASE_URL,
        email,
      });
      setNoticeMsg(msg || "验证码已发送，请查收邮箱");
      setCodeCooldown(60);
    } catch (err) {
      setErrorMsg(publicErr(err, "发送验证码失败"));
    } finally {
      setAuthBusy(false);
    }
  }

  async function handleEmailLogin(e: FormEvent) {
    e.preventDefault();
    setAuthBusy(true);
    setErrorMsg("");
    setNoticeMsg("");
    try {
      const next = await invoke<CloudAuthStatus>("editor_cloud_login_email_code", {
        baseUrl: baseUrl.trim() || DEFAULT_BASE_URL,
        email,
        code: emailCode,
      });
      setEmailCode("");
      onAuthChange(next);
      void invoke<EntitlementSnapshot>("editor_entitlement_refresh")
        .then((ent) => {
          if (mountedRef.current) setEntitlement(ent);
        })
        .catch(() => {});
    } catch (err) {
      setErrorMsg(formatSecurityErrorHint(publicErr(err, "验证码登录失败")));
    } finally {
      setAuthBusy(false);
    }
  }

  async function handleLogout() {
    try {
      const next = await invoke<CloudAuthStatus>("editor_cloud_logout");
      setProjects([]);
      setEpisodes([]);
      setSelectedProject(null);
      setSelectedEpIds(new Set());
      setEntitlement(null);
      setDevices([]);
      setModalTab("projects");
      setErrorMsg("");
      setNoticeMsg("");
      onAuthChange(next);
    } catch (err) {
      setErrorMsg(publicErr(err, "退出登录失败"));
    }
  }

  function toggleEpisode(id: number) {
    setSelectedEpIds((prev) => {
      const next = new Set(prev);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });
  }

  function selectAllReadyEpisodes() {
    const next = new Set<number>();
    for (const ep of episodes) {
      const count = episodeClipCountForScope(ep, clipScope);
      if (count > 0 || !episodeHasAnyKnownCounts(ep)) {
        next.add(ep.id);
      }
    }
    setSelectedEpIds(next);
  }

  async function handlePull() {
    if (!selectedProject || !summary.canPull) return;
    const chosenEpisodes = episodes
      .filter((ep) => selectedEpIds.has(ep.id))
      .sort((a, b) => a.episode_number - b.episode_number || a.id - b.id);
    if (chosenEpisodes.length === 0) return;

    setErrorMsg("");
    setNoticeMsg("");
    setPulling(true);
    setCancelling(false);
    setPullProgress({
      phase: "fetching_board",
      episode_index: 1,
      episode_total: chosenEpisodes.length,
      episode_number: chosenEpisodes[0].episode_number,
      episode_title: chosenEpisodes[0].title,
      clip_done: 0,
      clip_total: 0,
      cached_clips: 0,
      skipped_clips: 0,
      current_clip_label: "",
      downloaded_bytes: 0,
      message: "正在连接云端并获取分镜清单…",
    });

    let unlisten: (() => void) | null = null;
    try {
      unlisten = await listen<CloudPullProgress>("cloud-pull-progress", (evt) => {
        if (mountedRef.current) setPullProgress(evt.payload);
      });
      const res = await invoke<CloudPullResult>("editor_cloud_pull_episodes", {
        projectId: selectedProject.id,
        projectTitle: selectedProject.title,
        episodes: chosenEpisodes,
        scope: clipScope,
        mode: pullMode,
      });
      if (!mountedRef.current) return;
      setPulling(false);
      setPullProgress(null);
      onClose();
      onPullComplete(res);
    } catch (err) {
      if (!mountedRef.current) return;
      const msg = publicErr(err, "云端拉取失败，请重试");
      setPulling(false);
      setCancelling(false);
      setErrorMsg(msg);
      // 多集按集拉取时若前序分集已落盘，失败或取消后同步刷新首页工程列表。
      void onRefreshProjects();
      if (msg.includes("登录状态已过期") || msg.includes("请先登录")) {
        onAuthChange({ logged_in: false, base_url: baseUrl, user: null });
      }
    } finally {
      if (unlisten) unlisten();
    }
  }

  async function handleCancelPull() {
    setCancelling(true);
    try {
      await invoke("editor_cloud_cancel_pull");
    } catch {
      // Ignore cancel race
    }
  }

  const progressPct = (() => {
    if (!pullProgress) return 5;
    if (pullProgress.phase === "building_project") return 96;
    if (pullProgress.clip_total > 0) {
      const epBase = ((Math.max(1, pullProgress.episode_index) - 1) / Math.max(1, pullProgress.episode_total)) * 100;
      const epSpan = 100 / Math.max(1, pullProgress.episode_total);
      const frac = Math.min(1, pullProgress.clip_done / pullProgress.clip_total);
      return Math.min(94, Math.max(6, Math.round(epBase + epSpan * frac)));
    }
    return Math.min(
      85,
      Math.max(
        8,
        Math.round(((Math.max(1, pullProgress.episode_index) - 0.5) / Math.max(1, pullProgress.episode_total)) * 100),
      ),
    );
  })();

  return (
    <dialog
      ref={dialogRef}
      className="hm-cloud-dialog"
      aria-labelledby="hm-cloud-dialog-title"
      onCancel={(e) => {
        if (pulling) {
          e.preventDefault();
          return;
        }
        onClose();
      }}
    >
      <div className="hm-cloud-shell">
        <header className="hm-cloud-head">
          <div className="hm-cloud-title-group">
            <h2 id="hm-cloud-dialog-title">
              {loggedIn
                ? modalTab === "security"
                  ? "授权租约与绑定设备"
                  : "从慧梦网页项目一键拉取"
                : "登录慧梦云端账号"}
            </h2>
            <p>
              {loggedIn
                ? modalTab === "security"
                  ? "查看 72 小时离线签名租约状态、已解锁权益与当前账号绑定的桌面设备"
                  : "按分镜顺序并发断点下载视频，自动加载到主视频轨 V1（支持本地缓存复用）"
                : "登录后即可浏览你的网页版短剧项目，勾选集数直接拉取到本地剪辑台"}
            </p>
          </div>
          <div className="hm-cloud-head-actions">
            {loggedIn && authStatus?.user && (
              <>
                <span className="hm-cloud-user-pill">
                  <span>{authStatus.user.username}</span>
                  <span className="hm-cloud-user-host">{formatServerHost(authStatus.base_url)}</span>
                </span>
                {!pulling && (
                  <>
                    <button
                      type="button"
                      className="hm-cloud-link-btn"
                      onClick={() => {
                        if (modalTab === "security") {
                          void loadEntitlementAndDevices();
                        } else {
                          void loadProjects(1, false, keyword);
                          if (selectedProjectId !== null) {
                            void loadEpisodes(selectedProjectId);
                          }
                        }
                      }}
                    >
                      刷新
                    </button>
                    <button
                      type="button"
                      className="hm-cloud-link-btn is-danger"
                      onClick={() => void handleLogout()}
                    >
                      退出
                    </button>
                  </>
                )}
              </>
            )}
            <button
              type="button"
              className="hm-cloud-close"
              disabled={pulling}
              aria-label="关闭"
              onClick={onClose}
            >
              ×
            </button>
          </div>
        </header>

        {errorMsg && <div className="hm-cloud-error" role="alert">{errorMsg}</div>}
        {noticeMsg && <div className="hm-cloud-notice" role="status">{noticeMsg}</div>}

        {loggedIn && !pulling && (
          <div className="hm-cloud-tabs hm-cloud-main-tabs" role="tablist" aria-label="云端功能切换">
            <button
              type="button"
              role="tab"
              aria-selected={modalTab === "projects"}
              className={`hm-cloud-tab ${modalTab === "projects" ? "is-active" : ""}`}
              onClick={() => {
                setModalTab("projects");
                setErrorMsg("");
              }}
            >
              拉取项目
            </button>
            <button
              type="button"
              role="tab"
              aria-selected={modalTab === "security"}
              className={`hm-cloud-tab ${modalTab === "security" ? "is-active" : ""}`}
              onClick={() => {
                setModalTab("security");
                setErrorMsg("");
                setNoticeMsg("");
              }}
            >
              授权与设备
            </button>
          </div>
        )}

        {!loggedIn ? (
          <div className="hm-cloud-auth-body">
            <div className="hm-cloud-tabs" role="tablist">
              <button
                type="button"
                role="tab"
                aria-selected={authTab === "password"}
                className={`hm-cloud-tab ${authTab === "password" ? "is-active" : ""}`}
                onClick={() => {
                  setAuthTab("password");
                  setErrorMsg("");
                }}
              >
                密码登录
              </button>
              <button
                type="button"
                role="tab"
                aria-selected={authTab === "email"}
                className={`hm-cloud-tab ${authTab === "email" ? "is-active" : ""}`}
                onClick={() => {
                  setAuthTab("email");
                  setErrorMsg("");
                }}
              >
                邮箱验证码
              </button>
            </div>

            {authTab === "password" ? (
              <form className="hm-cloud-form" onSubmit={(e) => void handlePasswordLogin(e)}>
                <label className="hm-cloud-field">
                  <span>用户名或邮箱</span>
                  <input
                    type="text"
                    required
                    autoComplete="username"
                    value={username}
                    placeholder="请输入网页版用户名或邮箱"
                    onChange={(e) => setUsername(e.target.value)}
                  />
                </label>
                <label className="hm-cloud-field">
                  <span>密码</span>
                  <input
                    type="password"
                    required
                    autoComplete="current-password"
                    value={password}
                    placeholder="请输入登录密码"
                    onChange={(e) => setPassword(e.target.value)}
                  />
                </label>
                <div className="hm-cloud-submit-row">
                  <button type="submit" className="hm-cloud-primary-btn" disabled={authBusy}>
                    {authBusy ? "正在登录…" : "登录并拉取项目"}
                  </button>
                </div>
              </form>
            ) : (
              <form className="hm-cloud-form" onSubmit={(e) => void handleEmailLogin(e)}>
                <label className="hm-cloud-field">
                  <span>注册邮箱</span>
                  <input
                    type="email"
                    required
                    autoComplete="email"
                    value={email}
                    placeholder="name@example.com"
                    onChange={(e) => setEmail(e.target.value)}
                  />
                </label>
                <label className="hm-cloud-field">
                  <span>6 位邮箱验证码</span>
                  <div className="hm-cloud-code-row">
                    <input
                      type="text"
                      required
                      inputMode="numeric"
                      maxLength={6}
                      value={emailCode}
                      placeholder="请输入 6 位数字验证码"
                      onChange={(e) => setEmailCode(e.target.value.replace(/\D/g, "").slice(0, 6))}
                    />
                    <button
                      type="button"
                      className="hm-cloud-secondary-btn"
                      disabled={authBusy || codeCooldown > 0 || !email.trim()}
                      onClick={() => void handleSendEmailCode()}
                    >
                      {codeCooldown > 0 ? `${codeCooldown}s 后重发` : "发送验证码"}
                    </button>
                  </div>
                </label>
                <div className="hm-cloud-submit-row">
                  <button type="submit" className="hm-cloud-primary-btn" disabled={authBusy}>
                    {authBusy ? "正在验证…" : "验证并登录"}
                  </button>
                </div>
              </form>
            )}

            <div className="hm-cloud-promo-bar">
              <span>
                还没有慧梦账号？前往 <strong>{PLATFORM_WEBSITE_URL}</strong> 创作 AI 短剧并同步到本地剪辑
              </span>
              <button
                type="button"
                className="hm-cloud-link-btn"
                onClick={onOpenPlatformWebsite}
              >
                打开官网 ↗
              </button>
            </div>

            <details className="hm-cloud-advanced">
              <summary>服务器地址（高级，当前：{formatServerHost(baseUrl)}）</summary>
              <div className="hm-cloud-advanced-body">
                <label className="hm-cloud-field">
                  <span>站点根地址</span>
                  <input
                    type="url"
                    value={baseUrl}
                    placeholder={DEFAULT_BASE_URL}
                    onChange={(e) => setBaseUrl(e.target.value)}
                  />
                </label>
                <div className="hm-cloud-preset-row">
                  <button
                    type="button"
                    className="hm-cloud-preset-btn"
                    onClick={() => setBaseUrl(DEFAULT_BASE_URL)}
                  >
                    线上 tapxflow.com
                  </button>
                  <button
                    type="button"
                    className="hm-cloud-preset-btn"
                    onClick={() => setBaseUrl(LOCAL_TEST_URL)}
                  >
                    本地测试 localhost:5011
                  </button>
                </div>
              </div>
            </details>
          </div>
        ) : pulling ? (
          <div className="hm-cloud-progress-body" role="status" aria-live="polite">
            <div className="hm-cloud-progress-msg">
              {pullProgress?.message || "正在准备拉取任务…"}
            </div>
            <div className="hm-cloud-progress-bar">
              <div className="hm-cloud-progress-fill" style={{ width: `${progressPct}%` }} />
            </div>
            <div className="hm-cloud-progress-meta">
              <span>
                分集：{pullProgress?.episode_index ?? 1} / {pullProgress?.episode_total ?? 1}
                {pullProgress?.episode_number ? `（第${pullProgress.episode_number}集）` : ""}
              </span>
              <span>
                片段：{pullProgress?.clip_done ?? 0} / {pullProgress?.clip_total ?? 0}
              </span>
              <span>命中缓存：{pullProgress?.cached_clips ?? 0}</span>
              <span>跳过缺镜：{pullProgress?.skipped_clips ?? 0}</span>
              <span>已下载：{formatPullBytes(pullProgress?.downloaded_bytes ?? 0)}</span>
            </div>
            <div className="hm-cloud-progress-actions">
              <button
                type="button"
                className="hm-cloud-secondary-btn"
                disabled={cancelling}
                onClick={() => void handleCancelPull()}
              >
                {cancelling ? "正在取消…" : "取消拉取"}
              </button>
            </div>
          </div>
        ) : modalTab === "security" ? (
          <div className="hm-cloud-security-body">
            {entitlement?.clock_rollback_detected && (
              <div className="hm-cloud-error" role="alert">
                检测到系统时间异常回拨，离线高级功能已暂停。请校准系统时间后点击「立即续签租约」。
              </div>
            )}
            <section className="hm-cloud-sec-card">
              <div className="hm-cloud-sec-head">
                <div>
                  <h3>72 小时离线签名租约</h3>
                  <p>
                    {entitlement?.active
                      ? `等级 Lv.${entitlement.member_level} · ${formatLeaseRemaining(entitlement.expires_at_unix)}`
                      : entitlement?.reason || "尚未获取有效离线租约，请点击右侧按钮续签"}
                  </p>
                </div>
                <div style={{ display: "flex", gap: "8px", flexWrap: "wrap" }}>
                  <button
                    type="button"
                    className="hm-cloud-secondary-btn"
                    disabled={styleSyncBusy || leaseBusy}
                    onClick={() => void handleSyncStylePacks()}
                  >
                    {styleSyncBusy ? "同步中…" : "同步云端高级样式包"}
                  </button>
                  <button
                    type="button"
                    className="hm-cloud-primary-btn"
                    disabled={leaseBusy || styleSyncBusy}
                    onClick={() => void handleRefreshLease()}
                  >
                    {leaseBusy ? "续签中…" : "立即续签租约"}
                  </button>
                </div>
              </div>
              <div className="hm-cloud-sec-meta">
                <span>
                  设备标识：
                  <code>
                    {entitlement?.device_id_hash
                      ? `${entitlement.device_id_hash.slice(0, 18)}…`
                      : "-"}
                  </code>
                </span>
                <div className="hm-cloud-feat-tags">
                  {entitlement?.features?.length ? (
                    entitlement.features.map((feat) => (
                      <span key={feat} className="hm-cloud-badge is-ready">
                        {formatEntitlementFeatureLabel(feat)}
                      </span>
                    ))
                  ) : (
                    <span className="hm-cloud-badge">基础免费版</span>
                  )}
                </div>
              </div>
            </section>

            <section className="hm-cloud-sec-card">
              <div className="hm-cloud-sec-head">
                <div>
                  <h3 id="hm-device-table-caption">
                    已绑定桌面设备（{devices.filter((d) => d.status === "active").length} / {maxDevices} 台）
                  </h3>
                  <p>超出上限时请先移除闲置旧设备，被移除设备的登录会话将立即失效。</p>
                </div>
              </div>
              <div
                tabIndex={0}
                role="region"
                aria-labelledby="hm-device-table-caption"
                className="hm-cloud-table-wrap"
              >
                <table className="hm-cloud-device-table">
                  <thead>
                    <tr>
                      <th scope="col">设备名称</th>
                      <th scope="col">平台</th>
                      <th scope="col">版本</th>
                      <th scope="col">最近活跃</th>
                      <th scope="col">状态</th>
                      <th scope="col">操作</th>
                    </tr>
                  </thead>
                  <tbody>
                    {devicesLoading && devices.length === 0 ? (
                      <tr>
                        <td colSpan={6} className="hm-cloud-empty-cell">正在读取绑定设备…</td>
                      </tr>
                    ) : devices.length === 0 ? (
                      <tr>
                        <td colSpan={6} className="hm-cloud-empty-cell">暂无绑定设备记录</td>
                      </tr>
                    ) : (
                      devices.map((dev) => (
                        <tr key={dev.id}>
                          <th scope="row">{dev.device_name || "桌面设备"}</th>
                          <td>{dev.platform}</td>
                          <td>{dev.app_version}</td>
                          <td>{dev.last_seen_at ? dev.last_seen_at.slice(0, 16).replace("T", " ") : "-"}</td>
                          <td>
                            <span className={`hm-cloud-badge ${dev.status === "active" ? "is-ready" : ""}`}>
                              {dev.status === "active" ? "活跃" : "已移除"}
                            </span>
                          </td>
                          <td>
                            {dev.status === "active" ? (
                              <button
                                type="button"
                                className="hm-cloud-link-btn is-danger"
                                disabled={revokingDeviceId === dev.id}
                                onClick={() => void handleRevokeDevice(dev.id)}
                              >
                                {revokingDeviceId === dev.id ? "移除中…" : "移除设备"}
                              </button>
                            ) : (
                              "-"
                            )}
                          </td>
                        </tr>
                      ))
                    )}
                  </tbody>
                </table>
              </div>
            </section>
          </div>
        ) : (
          <>
            <div className="hm-cloud-picker-grid">
              <div className="hm-cloud-col">
                <div className="hm-cloud-col-head">
                  <span>网页版项目（{projTotal}）</span>
                </div>
                <form
                  className="hm-cloud-search-row"
                  onSubmit={(e) => {
                    e.preventDefault();
                    void loadProjects(1, false, keyword);
                  }}
                >
                  <input
                    type="search"
                    value={keyword}
                    placeholder="搜索项目名称…"
                    onChange={(e) => setKeyword(e.target.value)}
                  />
                  <button type="submit" className="hm-cloud-secondary-btn" disabled={projLoading}>
                    搜索
                  </button>
                </form>
                <div className="hm-cloud-scroll">
                  {projLoading && projects.length === 0 ? (
                    <div className="hm-cloud-empty">正在读取项目列表…</div>
                  ) : projects.length === 0 ? (
                    <div className="hm-cloud-empty hm-cloud-empty-promo">
                      <div>暂无匹配的短剧项目</div>
                      <button
                        type="button"
                        className="hm-cloud-link-btn"
                        onClick={onOpenPlatformWebsite}
                      >
                        前往 www.tapxflow.com 创建短剧 ↗
                      </button>
                    </div>
                  ) : (
                    projects.map((p) => (
                      <button
                        key={p.id}
                        type="button"
                        className={`hm-cloud-proj-item ${selectedProject?.id === p.id ? "is-active" : ""}`}
                        onClick={() => setSelectedProject(p)}
                      >
                        <span className="hm-cloud-proj-name" title={p.title}>{p.title}</span>
                        <span className="hm-cloud-proj-meta">
                          <span>{p.aspect_ratio || "9:16"}</span>
                          {p.genre && <span>{p.genre}</span>}
                          {p.style && <span>{p.style}</span>}
                        </span>
                      </button>
                    ))
                  )}
                  {projects.length < projTotal && (
                    <button
                      type="button"
                      className="hm-cloud-secondary-btn"
                      disabled={projLoading}
                      onClick={() => void loadProjects(projPage + 1, true, keyword)}
                    >
                      {projLoading ? "加载中…" : `加载更多（${projects.length}/${projTotal}）`}
                    </button>
                  )}
                </div>
              </div>

              <div className="hm-cloud-col">
                <div className="hm-cloud-col-head">
                  <span>
                    {selectedProject ? `${selectedProject.title} · 分集（${episodes.length}）` : "选择左侧项目查看分集"}
                  </span>
                  {episodes.length > 0 && (
                    <span>
                      <button type="button" className="hm-cloud-link-btn" onClick={selectAllReadyEpisodes}>
                        全选有视频
                      </button>
                      <button
                        type="button"
                        className="hm-cloud-link-btn"
                        onClick={() => setSelectedEpIds(new Set())}
                      >
                        清空
                      </button>
                    </span>
                  )}
                </div>
                <div className="hm-cloud-scroll">
                  {!selectedProject ? (
                    <div className="hm-cloud-empty">请先在左侧选择一个项目</div>
                  ) : epLoading ? (
                    <div className="hm-cloud-empty">正在读取分集与视频进度…</div>
                  ) : episodes.length === 0 ? (
                    <div className="hm-cloud-empty">该项目暂无分集</div>
                  ) : (
                    episodes.map((ep) => {
                      const checked = selectedEpIds.has(ep.id);
                      const estCount = episodeClipCountForScope(ep, clipScope);
                      const epTitle = ep.title?.trim();
                      const displayLabel =
                        epTitle && epTitle !== `第${ep.episode_number}集`
                          ? `第${ep.episode_number}集 · ${epTitle}`
                          : `第${ep.episode_number}集`;
                      return (
                        <label
                          key={ep.id}
                          className={`hm-cloud-ep-row ${checked ? "is-checked" : ""}`}
                        >
                          <span className="hm-cloud-ep-left">
                            <input
                              type="checkbox"
                              checked={checked}
                              onChange={() => toggleEpisode(ep.id)}
                            />
                            <span className="hm-cloud-ep-title" title={displayLabel}>
                              {displayLabel}
                            </span>
                          </span>
                          <span className="hm-cloud-ep-badges">
                            <span className={`hm-cloud-badge ${estCount > 0 ? "is-ready" : "is-warn"}`}>
                              {clipScope === "selected"
                                ? `已选 ${ep.video_draft_selected_count}`
                                : `可用 ${estCount}`}
                              {ep.video_draft_count > 0 ? ` / ${ep.video_draft_count}` : ""}
                            </span>
                            {ep.video_draft_completed_count > 0 && clipScope === "selected" && (
                              <span className="hm-cloud-badge">
                                成片 {ep.video_draft_completed_count}
                              </span>
                            )}
                          </span>
                        </label>
                      );
                    })
                  )}
                </div>
              </div>
            </div>

            <footer className="hm-cloud-footer">
              <div className="hm-cloud-options">
                <div className="hm-cloud-opt-group">
                  <span>拉取口径</span>
                  <div className="hm-cloud-seg" role="group" aria-label="拉取口径">
                    <button
                      type="button"
                      className={clipScope === "prefer_selected" ? "is-active" : ""}
                      onClick={() => setClipScope("prefer_selected")}
                    >
                      未选自动取最新
                    </button>
                    <button
                      type="button"
                      className={clipScope === "selected" ? "is-active" : ""}
                      onClick={() => setClipScope("selected")}
                    >
                      仅已选片
                    </button>
                  </div>
                </div>

                <div className="hm-cloud-opt-group">
                  <span>工程模式</span>
                  <div className="hm-cloud-seg" role="group" aria-label="工程模式">
                    <button
                      type="button"
                      className={pullMode === "per_episode" ? "is-active" : ""}
                      onClick={() => setPullMode("per_episode")}
                    >
                      按集建工程
                    </button>
                    <button
                      type="button"
                      className={pullMode === "merge_single_track" ? "is-active" : ""}
                      onClick={() => setPullMode("merge_single_track")}
                    >
                      合并到单轨
                    </button>
                  </div>
                </div>
              </div>

              <div className="hm-cloud-cta-group">
                {summary.selectedEpisodesCount > 0 && (
                  <span className={`hm-cloud-estimate ${summary.exceedsMergeLimit ? "is-error" : ""}`}>
                    {summary.exceedsMergeLimit
                      ? `已选约 ${summary.estimatedClips} 镜，超过单轨上限 ${MAX_MERGE_CLIPS}`
                      : `已选 ${summary.selectedEpisodesCount} 集 · 预计 ${summary.estimatedClips} 镜`}
                  </span>
                )}
                <button
                  type="button"
                  className="hm-cloud-primary-btn"
                  disabled={!summary.canPull}
                  onClick={() => void handlePull()}
                >
                  一键拉取并加载轨道
                </button>
              </div>
            </footer>
          </>
        )}
      </div>
    </dialog>
  );
}
