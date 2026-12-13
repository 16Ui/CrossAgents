import { useGestures } from "../gestures";
import { read, write, subscribe, version } from "../offline";
import { cancelUpload, active, enqueue, change, queue, progress } from "../outbox";
import { sessionCatalog } from "../../../shared/modelCatalog";
import { useSyncExternalStore, useEffect, useMemo, useRef, useState } from "react";
import {
  ArchiveRestore,
  ArrowDown,
  ArrowLeft,
  ArrowUp,
  AtSign,
  Check,
  ChevronUp,
  Copy,
  Hand,
  Paperclip,
  RefreshCw,
  Square,
  X,
} from "lucide-react";
import {
  AgentAvatar,
  agentTone,
  effortLabel,
  FamilyMark,
  groupModels,
  ModelMark,
  OsIcon,
  prettyModel,
  UserAvatar,
  vendorName,
} from "../brands";
import { DiffView, MarkdownView } from "../components/MarkdownView";
import { MobileMediaCard } from "../components/MobileMediaCard";
import {
  HeldSessionRefs,
  MAX_SESSION_REFS,
  ScopedNameLabel,
  SessionRefPickerSheet,
  TurnSessionRefs,
  useSessionAtMention,
  useSessionRefs,
} from "../components/SessionRefTools";
import {
  formatBytes,
  inferMime,
  mediaKindOfMime,
  mediaKindOfPath,
  MOBILE_FILE_ACCEPT,
  MOBILE_MAX_FILE_BYTES,
  MOBILE_MAX_FILES,
  MOBILE_MAX_TOTAL_BYTES,
} from "../media";
import {
  availableEfforts,
  copyText,
  extractErrorMessage,
  isImeEvent,
  nodeDisplayName,
  prepareFileForUpload,
  relativeTime,
} from "../store";
import type { HubTransport } from "../transport";
import type {
  Agent,
  LocalUpload,
  HubInfo,
  HeldSessionRef,
  HumanItem,
  AccountQuota,
  PluginInfo,
  RemoteNodeInfo,
  ToolCallDetailResponse,
  ToolDetail,
  Transcript,
  TranscriptItem,
  UserProfile,
} from "../types";

const INITIAL_TURN_LIMIT = 12;
const OLDER_PAGE_SIZE = 15;

interface PendingAttachment {
  id: string;
  size: number;
  upload: LocalUpload;
}

function DraftImage({ upload }: { upload: LocalUpload }) {
  const [url, setUrl] = useState<string>();
  useEffect(() => {
    const src = URL.createObjectURL(upload.blob);
    setUrl(src);
    return () => URL.revokeObjectURL(src);
  }, [upload]);
  return <img src={url} alt={upload.name} />;
}

export interface SessionBanner {
  tone: "info" | "warn" | "danger";
  text: string;
  action?: string;
}

export function SessionScreen({
  accounts,
  agentId,
  agent,
  agents,
  transcript,
  nodes,
  hubInfo,
  profile,
  avatarUrls,
  fallbackHost,
  pendingQuestions,
  transport,
  banner,
  onBannerAction,
  refreshKey = 0,
  onBack,
  onOpenAgent,
  onAgentUpdated,
  onStartTranscript,
  onOlderTranscript,
  onAnsweredQuestion,
}: {
  accounts?: AccountQuota[];
  agentId: string;
  agent?: Agent;
  agents: Agent[];
  transcript?: Transcript;
  nodes: RemoteNodeInfo[];
  hubInfo?: HubInfo;
  profile?: UserProfile;
  avatarUrls: Record<string, string>;
  fallbackHost?: string;
  pendingQuestions: HumanItem[];
  transport: HubTransport | null;
  banner?: SessionBanner | null;
  onBannerAction?: () => void;
  refreshKey?: number;
  onBack: () => void;
  onOpenAgent: (agentId: string) => void;
  onAgentUpdated?: (agent: Agent) => void;
  onStartTranscript: () => (t?: Transcript) => void;
  onOlderTranscript: (t: Transcript, before: string) => void;
  onAnsweredQuestion: (item: HumanItem) => void;
}) {
  const [saved] = useState(() => read<{text: string; refs: HeldSessionRef[]}>("draft:" + agentId));
  const [draft, setDraft] = useState(saved?.text ?? "");
  const [photos, setPhotos] = useState(() => read<PendingAttachment[]>("files:" + agentId) ?? []);
  const [mode, setMode] = useState<"auto" | "now" | "queue">("auto");
  const [preparing, setPreparing] = useState(false);
  const picking = useRef(0);
  useSyncExternalStore(subscribe, version);
  const pending = queue(agentId);
  const head = pending[0];
  const uploadProgress = progress.get(agentId);
  const [loading, setLoading] = useState(false);
  const [loadingOlder, setLoadingOlder] = useState(false);
  const [sending, setSending] = useState(false);
  const [unarchiving, setUnarchiving] = useState(false);
  const [error, setError] = useState<string>();
  const [errorKind, setErrorKind] = useState<"load" | "send" | "other">("other");

  const showError = (msg: string | undefined, kind: "load" | "send" | "other" = "other") => {
    setError(msg);
    setErrorKind(msg ? kind : "other");
  };
  const [toolDetails, setToolDetails] = useState<Record<string, { output?: string; detail?: ToolDetail }>>({});
  const [loadingTools, setLoadingTools] = useState<Record<string, boolean>>({});
  const [clientWindow, setClientWindow] = useState(INITIAL_TURN_LIMIT);
  const [zoom, setZoom] = useState(1);
  const pinch = useRef(0);
  const [zoomUrl, setZoomUrl] = useState<string>();
  const [modelModalOpen, setModelModalOpen] = useState(false);
  const [refPickerOpen, setRefPickerOpen] = useState(false);
  const [manualReload, setManualReload] = useState(0);
  const [unread, setUnread] = useState(0);
  const [showJumpBottom, setShowJumpBottom] = useState(false);

  const fileInputRef = useRef<HTMLInputElement>(null);
  const textareaRef = useRef<HTMLTextAreaElement>(null);
  const messagesRef = useRef<HTMLDivElement>(null);
  const bottomRef = useRef<HTMLDivElement>(null);
  const initialScrollDoneRef = useRef(false);
  const isNearBottomRef = useRef(true);
  const gestures = useGestures(transport && !loading ? () => setManualReload(n => n + 1) : undefined, onBack);
  const anchor = useRef(read<{id:string; top:number}>("scroll:" + agentId));
  const requestedTurns = useRef(Math.max(INITIAL_TURN_LIMIT, Math.min(60, transcript?.turns.length ?? 0)));
  function insertText(text: string, quote: boolean) {
    const addition = quote ? text.split("\n").map(line => "> " + line).join("\n") + "\n\n" : text;
    setDraft(value => value ? value + "\n" + addition : addition);
    textareaRef.current?.focus();
  }

  const sessionRefs = useSessionRefs((why) => showError(why, "other"), saved?.refs);
  useEffect(() => {
    const value = draft || sessionRefs.held.length ? {text: draft, refs: sessionRefs.held} : undefined;
    void write({["draft:" + agentId]: value}).then(ok => {
      if (!ok && value) showError("草稿仅在内存中，关闭应用后将丢失");
    });
  }, [agentId, draft, sessionRefs.held]);
  useEffect(() => {
    void write({["files:" + agentId]: photos.length ? photos : undefined}).then(ok => {
      if (!ok && photos.length) showError("附件未能保存到本机");
    });
  }, [agentId, photos]);
  const heldRefIds = useMemo(() => new Set(sessionRefs.held.map((r) => r.agentId)), [sessionRefs.held]);

  const mention = useSessionAtMention({
    textareaRef,
    setValue: (v) => {
      setDraft(v);
    },
    agents,
    excludeId: agentId,
    heldIds: heldRefIds,
    onPickSession: (picked) => {
      sessionRefs.add(picked);
    },
    onOpenPicker: () => setRefPickerOpen(true),
    nodes,
    hubInfo,
    fallbackHost,
    avatarUrls,
  });

  const activeAgent = transcript?.agent ?? agent;
  const isArchived = Boolean(activeAgent?.archived_at);
  const agentImgUrl = activeAgent?.profile?.avatar_image ? avatarUrls[activeAgent.profile.avatar_image] : undefined;
  const nodeInfo = nodes.find((n) =>
    !activeAgent?.node || activeAgent.node === "local"
      ? n.local
      : n.id === activeAgent.node || n.name === activeAgent.node || n.hostname === activeAgent.node,
  );
  const nodeOs = nodeInfo?.os ?? hubInfo?.machine?.os ?? "windows";

  const isRunning =
    (transcript?.delivery && transcript.delivery.state !== "idle") ||
    activeAgent?.status === "running" ||
    activeAgent?.status === "starting";

  // An interrupt is only meaningful for the turn the user was looking at.
  const runningTurn = transcript?.turns.slice().reverse().find(t => t.started_at && !t.completed_at)?.message_id;
  useEffect(() => { setMode("auto"); }, [runningTurn, transport]);

  // Auto-grow composer textarea
  useEffect(() => {
    const el = textareaRef.current;
    if (!el) return;
    el.style.height = "auto";
    el.style.height = `${Math.min(el.scrollHeight, 132)}px`;
  }, [draft]);

  useEffect(() => {
    setClientWindow(INITIAL_TURN_LIMIT);
    setToolDetails({});
    setLoadingTools({});
  }, [agentId]);

  useEffect(() => {
    if (!transport) { setLoading(false); return; }
    let cancelled = false;
    const finish = onStartTranscript();
    setLoading(true);
    transport
      .request(
        "GET",
        `/v1/agents/${encodeURIComponent(agentId)}/transcript?limit=${requestedTurns.current}&slim=true&include_active=true`,
      )
      .then((res) => {
        if (cancelled) return;
        if (res.status >= 400) throw new Error(extractErrorMessage(res.status, res.body));
        finish(JSON.parse(res.body) as Transcript);
        showError(undefined);
      })
      .catch((err) => {
        if (!cancelled) showError(err instanceof Error ? err.message : String(err), "load");
      })
      .finally(() => {
        finish();
        if (!cancelled) setLoading(false);
      });
    return () => {
      cancelled = true;
      finish();
    };
  }, [agentId, transport, refreshKey, manualReload]);

  // Visible slice: on new Hub (`has_more !== undefined`) server already sliced to latest turns;
  // on legacy Hub (full transcript returned), still window DOM to latest `clientWindow` turns!
  const allTurns = transcript?.turns ?? [];
  const serverPaginated = transcript?.has_more !== undefined;
  const visibleTurns = serverPaginated
    ? allTurns
    : allTurns.length > clientWindow
      ? allTurns.slice(-clientWindow)
      : allTurns;
  const hiddenClientCount = serverPaginated ? 0 : Math.max(0, allTurns.length - visibleTurns.length);
  const remainingCount = serverPaginated
    ? Math.max(0, (transcript?.total_turns ?? allTurns.length) - allTurns.length)
    : hiddenClientCount;
  const hasOlder = serverPaginated ? Boolean(transcript?.has_more) : hiddenClientCount > 0;

  async function loadOlder() {
    if (loadingOlder || !transcript) return;
    const container = messagesRef.current;
    const prevHeight = container?.scrollHeight ?? 0;
    const prevTop = container?.scrollTop ?? 0;
    const restoreScroll = () => {
      requestAnimationFrame(() => {
        if (!container) return;
        container.scrollTop = container.scrollHeight - prevHeight + prevTop;
      });
    };

    if (!serverPaginated) {
      setClientWindow((n) => n + OLDER_PAGE_SIZE);
      restoreScroll();
      return;
    }

    const oldest = transcript.turns[0];
    if (!oldest || !transport) return;
    setLoadingOlder(true);
    setError(undefined);
    try {
      const res = await transport.request(
        "GET",
        `/v1/agents/${encodeURIComponent(agentId)}/transcript?limit=${OLDER_PAGE_SIZE}&before=${encodeURIComponent(oldest.message_id)}&slim=true`,
      );
      if (res.status >= 400) throw new Error(extractErrorMessage(res.status, res.body));
      const older = JSON.parse(res.body) as Transcript;
      onOlderTranscript(older, oldest.message_id);
      restoreScroll();
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    } finally {
      setLoadingOlder(false);
    }
  }

  function expandToolDetail(toolCallId: string) {
    if (!transport || !toolCallId || toolDetails[toolCallId] || loadingTools[toolCallId]) return;
    setLoadingTools((prev) => ({ ...prev, [toolCallId]: true }));
    void transport
      .request("GET", `/v1/agents/${encodeURIComponent(agentId)}/tools/${encodeURIComponent(toolCallId)}`)
      .then((res) => {
        if (res.status < 400) {
          const parsed = JSON.parse(res.body) as ToolCallDetailResponse;
          setToolDetails((prev) => ({
            ...prev,
            [toolCallId]: { output: parsed.output, detail: parsed.detail },
          }));
        }
      })
      .catch(() => {})
      .finally(() => {
        setLoadingTools((prev) => {
          const next = { ...prev };
          delete next[toolCallId];
          return next;
        });
      });
  }

  const turnsCount = visibleTurns.length;
  const lastTurn = visibleTurns[turnsCount - 1];
  const lastTurnId = lastTurn?.message_id ?? "";
  const lastItemLen = lastTurn?.items.reduce((acc, it) => acc + (it.type === "output" ? it.text.length : 1), 0) ?? 0;
  const activeTool = lastTurn?.items
    .slice()
    .reverse()
    .find((it) => it.type === "tool_call" && it.status !== "completed" && it.status !== "failed");

  useEffect(() => {
    initialScrollDoneRef.current = false;
    isNearBottomRef.current = true;
    setShowJumpBottom(false);
  }, [agentId]);

  function handleMessagesScroll() {
    const el = messagesRef.current;
    if (!el) return;
    const gap = el.scrollHeight - el.scrollTop - el.clientHeight;
    const near = gap < 120;
    isNearBottomRef.current = near;
    if (near) setUnread(0);
    setShowJumpBottom(!near);
    const bounds = el.getBoundingClientRect();
    const turn = near ? null : Array.from(el.querySelectorAll<HTMLElement>("[data-turn]"))
      .find(node => node.getBoundingClientRect().bottom > bounds.top);
    anchor.current = turn ? {id:turn.dataset.turn!, top:turn.getBoundingClientRect().top - bounds.top} : undefined;
  }

  useEffect(() => {
    const save = () => { void write({["scroll:" + agentId]: anchor.current}); };
    window.addEventListener("pagehide", save);
    return () => { window.removeEventListener("pagehide", save); save(); };
  }, [agentId]);

  function scrollToBottom(behavior: ScrollBehavior = "smooth") {
    isNearBottomRef.current = true;
    setShowJumpBottom(false);
    bottomRef.current?.scrollIntoView({ behavior });
  }

  // Only auto-scroll on initial open or when user is already near the bottom (never hijack reading older turns).
  useEffect(() => {
    if (!lastTurnId) return;
    if (!initialScrollDoneRef.current) {
      initialScrollDoneRef.current = true;
      const el = messagesRef.current;
      const saved = anchor.current;
      const turn = saved && el?.querySelector<HTMLElement>('[data-turn="' + CSS.escape(saved.id) + '"]');
      if (turn && saved && el) {
        isNearBottomRef.current = false;
        el.scrollTop += turn.getBoundingClientRect().top - el.getBoundingClientRect().top - saved.top;
        handleMessagesScroll();
      } else bottomRef.current?.scrollIntoView({behavior:"auto"});
    } else if (isNearBottomRef.current) {
      bottomRef.current?.scrollIntoView({behavior:"auto"});
    }
  }, [lastTurnId, lastItemLen]);

  const previousTurn = useRef(lastTurnId);
  useEffect(() => {
    if (previousTurn.current && !isNearBottomRef.current) {
      const index = visibleTurns.findIndex(t => t.message_id === previousTurn.current);
      if (index >= 0) setUnread(n => n + visibleTurns.length - index - 1);
    }
    previousTurn.current = lastTurnId;
  }, [lastTurnId]);

  async function onPickFiles(files: FileList | null) {
    if (!files || files.length === 0) return;
    setError(undefined);
    const remaining = Math.max(0, MOBILE_MAX_FILES - photos.length);
    if (remaining === 0) {
      setError(`一条消息最多带 ${MOBILE_MAX_FILES} 个文件`);
      return;
    }
    const chosen = Array.from(files).slice(0, remaining);
    const ticket = ++picking.current;
    setPreparing(true);
    try {
      const next: PendingAttachment[] = [];
      let total = photos.reduce((acc, p) => acc + p.size, 0);
      for (const f of chosen) {
        const mime = inferMime(f.name, f.type);
        if (!mediaKindOfMime(mime)) {
          throw new Error(`${f.name}：暂不支持的文件类型（${mime || "未知"}）`);
        }
        if (f.size > MOBILE_MAX_FILE_BYTES) {
          throw new Error(`${f.name} 超过单个文件 ${formatBytes(MOBILE_MAX_FILE_BYTES)} 上限`);
        }
        const prepared = await prepareFileForUpload(f, mime);
        if (picking.current !== ticket) return;
        total += prepared.size;
        if (total > MOBILE_MAX_TOTAL_BYTES) {
          throw new Error(`附件总大小超过 ${formatBytes(MOBILE_MAX_TOTAL_BYTES)} 上限`);
        }
        next.push({ id: crypto.randomUUID(), ...prepared });
      }
      setPhotos((prev) => [...prev, ...next]);
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    } finally {
      if (picking.current === ticket) setPreparing(false);
      if (fileInputRef.current) fileInputRef.current.value = "";
    }
  }

  async function send() {
    if (preparing || sending || isArchived) return;
    const text = draft.trim();
    const refInputs = sessionRefs.toInputs();
    if (!text && photos.length === 0 && refInputs.length === 0) return;

    setSending(true);
    showError(undefined);
    mention.close();
    try {
      const busy = !!transport && transcript?.delivery?.state === "turn";
      const steer = busy && transcript?.capabilities?.steer && mode === "auto";
      const images = photos.every(p => p.upload.mime.startsWith("image/"));
      await enqueue(agentId, {
        text: text || (photos.length ? images ? "请查看这张图片。" : "请查看我发送的附件。" : ""),
        ...(steer ? { steer: true } : {}),
        ...(busy && mode === "now" ? { now: true } : {}),
        ...(photos.length ? { attachments: photos.map(p => p.upload) } : {}),
        ...(refInputs.length ? { session_refs: refInputs } : {}),
        client_message_id: crypto.randomUUID(),
      });
      setMode("auto");
      setDraft("");
      setPhotos([]);
      sessionRefs.clear();
      scrollToBottom("smooth");
    } catch (err) {
      showError(err instanceof Error ? err.message : String(err), "send");
    } finally {
      setSending(false);
    }
  }

  async function unarchiveSession() {
    if (!transport || unarchiving) return;
    setUnarchiving(true);
    setError(undefined);
    try {
      const res = await transport.request("POST", `/v1/agents/${encodeURIComponent(agentId)}/archive`, {
        archived: false,
      });
      if (res.status >= 400) throw new Error(extractErrorMessage(res.status, res.body));
      const updated = JSON.parse(res.body) as Agent;
      onAgentUpdated?.(updated);
      setManualReload((n) => n + 1);
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    } finally {
      setUnarchiving(false);
    }
  }

  async function cancelTurn() {
    if (!transport) return;
    try {
      await transport.request("POST", `/v1/agents/${encodeURIComponent(agentId)}/cancel`);
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    }
  }

  async function sendNow(messageId: string, withdraw = false) {
    if (!transport) return;
    try {
      const response = await transport.request(
        withdraw ? "DELETE" : "POST",
        `/v1/agents/${encodeURIComponent(agentId)}/messages/${encodeURIComponent(messageId)}${withdraw ? "" : "/send-now"}`,
      );
      if (response.status >= 400) throw new Error(extractErrorMessage(response.status, response.body));
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    }
  }

  const hasInput = Boolean(draft.trim() || photos.length > 0 || sessionRefs.held.length > 0);
  const activeEffort = typeof activeAgent?.config?.effort === "string" ? activeAgent.config.effort : "";
  const activeModelText = activeAgent?.model ? prettyModel(activeAgent.model) : activeAgent ? vendorName(activeAgent.plugin) : "";
  const tone = activeAgent ? agentTone(activeAgent.status) : null;

  return (
    <div className={`app-shell session-shell ${banner ? "has-banner" : ""}`}>
      {banner && (
        <div className={`status-banner ${banner.tone}`}>
          <span className="status-banner-msg">{banner.text}</span>
          {banner.action && onBannerAction && (
            <button type="button" className="status-banner-btn" onClick={onBannerAction}>
              {banner.action}
            </button>
          )}
        </div>
      )}

      <div className="nav-bar">
        <button type="button" className="icon-btn" onClick={onBack} aria-label="返回">
          <ArrowLeft size={18} />
        </button>
        {activeAgent && <AgentAvatar agent={activeAgent} imageUrl={agentImgUrl} size={30} status />}
        <div className="nav-title-wrap">
          <div style={{ display: "flex", alignItems: "center", gap: 6 }}>
            <h1 className="nav-title" style={{ fontSize: 15.5 }}>
              {activeAgent ? <ScopedNameLabel name={activeAgent.name} /> : "对话"}
            </h1>
            {isArchived ? (
              <span className="chip tiny">已归档</span>
            ) : (
              tone && tone.color !== "off" && <span className={`chip tiny ${tone.color}`}>{tone.label}</span>
            )}
            {loading && transcript && (
              <span className="sync-pill" aria-label="同步中">
                <span className="sync-spinner" />
                同步中
              </span>
            )}
          </div>
          <div className="nav-subtitle">
            <OsIcon os={nodeOs} size={11} />
            <span>{nodeDisplayName(activeAgent?.node, nodes, hubInfo, fallbackHost)}</span>
            {activeAgent && (
              <>
                <span style={{ opacity: 0.45 }}>·</span>
                <ModelMark plugin={activeAgent.plugin} model={activeAgent.model} size={11} />
                <span style={{ overflow: "hidden", textOverflow: "ellipsis" }}>{activeModelText}</span>
              </>
            )}
          </div>
        </div>
        <button
          type="button"
          className="icon-btn"
          title="重新同步对话"
          aria-label="重新同步对话"
          disabled={loading || !transport}
          onClick={() => setManualReload((n) => n + 1)}
        >
          <RefreshCw size={16} style={loading ? { animation: "spin 1s linear infinite" } : undefined} />
        </button>
      </div>

      {error && (
        <div className="status-banner danger" style={{ paddingTop: 7 }}>
          <span className="status-banner-msg">{error}</span>
          {errorKind === "send" ? (
            <button
              type="button"
              className="status-banner-btn"
              disabled={sending}
              onClick={() => void send()}
            >
              重试发送
            </button>
          ) : errorKind === "load" ? (
            <button
              type="button"
              className="status-banner-btn"
              onClick={() => {
                showError(undefined);
                setManualReload((n) => n + 1);
              }}
            >
              重试
            </button>
          ) : null}
          <button
            type="button"
            className="status-banner-close"
            onClick={() => showError(undefined)}
            aria-label="关闭提示"
          >
            <X size={13} />
          </button>
        </div>
      )}

      <div className="session-messages-wrap">
        <div className="session-messages" {...gestures} ref={messagesRef} onScroll={handleMessagesScroll}>
          {loading && !transcript ? (
            <div className="empty-state">
              <p>正在同步最近对话…</p>
            </div>
          ) : !transcript || visibleTurns.length === 0 ? (
            <div className="empty-state">
              {activeAgent && <AgentAvatar agent={activeAgent} imageUrl={agentImgUrl} size={48} />}
              <h3>{activeAgent?.name ?? "开始对话"}</h3>
              <p>在下方输入指令、输入 @ 引用其他会话，或发送文件即可开始。</p>
            </div>
          ) : (
            <>
              {hasOlder && (
                <div className="load-older-wrap">
                  <button
                    type="button"
                    className="load-older-btn"
                    disabled={loadingOlder}
                    onClick={() => void loadOlder()}
                  >
                    <ChevronUp size={13} />
                    <span>
                      {loadingOlder
                        ? "正在加载更早的对话…"
                        : remainingCount > 0
                          ? `加载更早的对话（还有 ${remainingCount} 轮）`
                          : "加载更早的对话"}
                    </span>
                  </button>
                </div>
              )}
              {visibleTurns.map((turn) => {
                const isQueued = !turn.started_at && !turn.completed_at && !turn.withdrawn;
                const plainReply = turn.items
                  .filter((it): it is Extract<TranscriptItem, { type: "output" }> => it.type === "output" && it.stream === "text")
                  .map((it) => it.text)
                  .join("\n\n");
                const hasPersonContent = Boolean(
                  turn.input ||
                    (turn.attachments && turn.attachments.length > 0) ||
                    (turn.session_refs && turn.session_refs.length > 0),
                );

                return (
                  <div key={turn.message_id} data-turn={turn.message_id} className="turn-block">
                    {hasPersonContent && (
                      <div className="person-turn">
                        <div className="person-turn-col">
                          {profile?.name?.trim() && (
                            <div className="person-turn-name">{profile.name.trim()}</div>
                          )}
                          <TurnSessionRefs refs={turn.session_refs} onOpenAgent={onOpenAgent} />
                          {turn.attachments && turn.attachments.length > 0 && (
                            <div style={{ display: "flex", gap: 6, flexWrap: "wrap", justifyContent: "flex-end", width: "100%" }}>
                              {turn.attachments.map((att) => {
                                const kind = mediaKindOfMime(att.mime) ?? mediaKindOfPath(att.name) ?? "file";
                                return (
                                  <MobileMediaCard
                                    key={att.id}
                                    source={{ kind: "attachment", agentId, attId: att.id, mime: att.mime }}
                                    mediaKind={kind}
                                    label={att.name}
                                    sizeHint={att.size}
                                    transport={transport}
                                    onZoomImage={setZoomUrl}
                                  />
                                );
                              })}
                            </div>
                          )}
                          {turn.input && (
                            <div className={`bubble ${turn.withdrawn ? "withdrawn" : ""}`}>{turn.input}</div>
                          )}
                          <div className="bubble-meta">
                            {turn.withdrawn && <span>已撤回</span>}
                            {isQueued && (
                              <>
                                <span style={{ color: "var(--warn-text)" }}>排队中</span>
                                <button
                                  type="button"
                                  className="chip accent tiny"
                                  disabled={!transport}
                                  onClick={() => void sendNow(turn.message_id)}
                                >
                                  立即插队
                                </button>
                                <button type="button" className="chip tiny" disabled={!transport}
                                  onClick={() => void sendNow(turn.message_id, true)}>
                                  撤回
                                </button>
                              </>
                            )}
                            {turn.input && !isArchived && <button className="msg-copy-btn" disabled={sending}
                              onClick={() => insertText(turn.input, false)}>再次编辑</button>}
                            <span>{relativeTime(turn.sent_at)}</span>
                          </div>
                        </div>
                        <UserAvatar image={profile?.avatar} size={26} />
                      </div>
                    )}

                    {turn.items.length > 0 && (
                      <div className="assistant-turn">
                        {activeAgent && (
                          <div className="assistant-head">
                            <AgentAvatar agent={activeAgent} imageUrl={agentImgUrl} size={20} />
                            <span className="assistant-head-name">{activeAgent.name}</span>
                            <span className="assistant-head-model">
                              <ModelMark plugin={activeAgent.plugin} model={activeAgent.model} size={11} />
                              <span>{activeModelText}</span>
                            </span>
                          </div>
                        )}
                        <div className="assistant-body">
                          {turn.items.map((item, idx) => (
                            <ItemView
                              key={idx}
                              item={item}
                              agentId={agentId}
                              transport={transport}
                              onZoomImage={setZoomUrl}
                              loadedTool={item.type === "tool_call" ? toolDetails[item.tool_call_id] : undefined}
                              loadingTool={item.type === "tool_call" ? Boolean(loadingTools[item.tool_call_id]) : false}
                              onExpandTool={expandToolDetail}
                            />
                          ))}
                        </div>
                        {plainReply && turn.completed_at && <CopyReplyRow text={plainReply} quote={isArchived || sending ? undefined : () => insertText(plainReply,true)} />}
                      </div>
                    )}
                  </div>
                );
              })}
            </>
          )}

          {transcript?.error && <div className="error-box">{transcript.error}</div>}

          {isRunning && (
            <div className="working-live">
              <div className="working-row">
                <span className="working-spark" aria-hidden="true">
                  ✦
                </span>
                <span>
                  {transcript?.delivery.state === "starting"
                    ? "正在启动 Agent…"
                    : transcript?.delivery.state === "held"
                      ? "等待处理中…"
                      : "正在思考并执行…"}
                </span>
              </div>
              {activeTool && activeTool.type === "tool_call" && (
                <div className="working-now">{activeTool.title}</div>
              )}
            </div>
          )}
          <div ref={bottomRef} />
        </div>

        {showJumpBottom && (
          <button
            type="button"
            className="scroll-bottom-btn"
            onClick={() => scrollToBottom("smooth")}
            aria-label="回到底部"
            title="回到底部"
          >
            <ArrowDown size={15} />{unread > 0 && <span className="new-count">{unread}</span>}
          </button>
        )}
      </div>

      {pendingQuestions[0] && transport && (
        <InlineQuestionBanner
          question={pendingQuestions[0]}
          transport={transport}
          onAnswered={onAnsweredQuestion}
        />
      )}

      {isArchived ? (
        <div className="composer-dock">
          <div className="m-archived-bar">
            <span className="m-archived-text">该会话已归档（只读查看），恢复后可继续对话</span>
            <button
              type="button"
              className="secondary-btn"
              style={{ padding: "6px 12px", fontSize: 12.5 }}
              disabled={unarchiving || !transport}
              onClick={() => void unarchiveSession()}
            >
              <ArchiveRestore size={14} />
              <span>{unarchiving ? "恢复中…" : "恢复会话"}</span>
            </button>
          </div>
        </div>
      ) : (
        <div className="composer-dock">
          {mention.menu}
          <div className="composer-box">
            <HeldSessionRefs
              refs={sessionRefs.held}
              onRemove={(id) => {
                sessionRefs.remove(id);
              }}
              onCycleMode={(id) => {
                sessionRefs.cycleMode(id);
              }}
            />
            {photos.length > 0 && (
              <div className="composer-photos">
                {photos.map((p) =>
                  p.upload.mime.startsWith("image/") ? (
                    <div key={p.id} className="composer-photo-item">
                      <DraftImage upload={p.upload} />
                      <button
                        type="button"
                        className="composer-photo-del"
                        onClick={() => {
                          setPhotos((prev) => prev.filter((x) => x.id !== p.id));
                        }}
                      >
                        <X size={11} />
                      </button>
                    </div>
                  ) : (
                    <div key={p.id} className="composer-file-chip">
                      <span className="composer-file-ext">
                        {(p.upload.name.split(".").pop() || "FILE").slice(0, 4).toUpperCase()}
                      </span>
                      <span className="composer-file-name">{p.upload.name}</span>
                      <span className="composer-file-size">{formatBytes(p.size)}</span>
                      <button
                        type="button"
                        className="composer-file-del"
                        onClick={() => {
                          setPhotos((prev) => prev.filter((x) => x.id !== p.id));
                        }}
                      >
                        <X size={12} />
                      </button>
                    </div>
                  ),
                )}
              </div>
            )}

            {preparing && <button className="chip preparing" onClick={() => { picking.current++; setPreparing(false); }}>
              正在处理附件 · 取消
            </button>}
            {head && <div className="outbox-row" role="status">
              <span>{pending.length} 条 · {active(head) ? "发送中" : head.state === "waiting" && !head.error ? "联网后自动发送" :
                head.error ?? "上次发送结果未知"} · {head.body.text.slice(0, 36) || "会话引用"}</span>
              {!active(head) && <>
                {(head.state !== "waiting" || head.error) && <button className="chip accent" onClick={() =>
                  void change(head, true).catch(e => showError(String(e)))}>原样重试</button>}
                <button className="chip" onClick={() => {
                  if (head.state === "waiting" || confirm("仅移除本地记录，已送达的消息不会撤回。确定移除？"))
                    void change(head, false).catch(e => showError(String(e)));
                }}>移除</button>
              </>}
            </div>}
            {uploadProgress && (
              <div className="composer-upload-bar" role="status" aria-live="polite">
                <div className="composer-upload-head">
                  {uploadProgress.sent < uploadProgress.total && <button className="chip" onClick={() => cancelUpload(agentId)}>取消上传</button>}
                  <span>
                    {uploadProgress.total > 1 && uploadProgress.sent < uploadProgress.total
                      ? `正在上传附件 ${Math.min(99, Math.round((uploadProgress.sent / uploadProgress.total) * 100))}%（${formatBytes(uploadProgress.sent)} / ${formatBytes(uploadProgress.total)}）`
                      : uploadProgress.total > 1
                        ? "附件已上传，等待中心保存…"
                        : "正在准备上传附件…"}
                  </span>
                </div>
                <div className="m-media-bar">
                  <span
                    style={{
                      width: `${
                        uploadProgress.total > 1
                          ? Math.min(100, Math.max(4, Math.round((uploadProgress.sent / uploadProgress.total) * 100)))
                          : 8
                      }%`,
                      transition: "width 0.2s ease",
                    }}
                  />
                </div>
              </div>
            )}

            <textarea
              ref={textareaRef}
              className="composer-textarea"
              rows={1}
              placeholder={
                isRunning
                  ? "继续补充或输入 @ 引用会话…"
                  : `发消息给 ${activeAgent?.name ?? "Agent"}（输入 @ 可引用会话）…`
              }
              readOnly={sending}
              value={draft}
              onChange={(e) => {
                const val = e.target.value;
                setDraft(val);
                mention.sync(val, e.target.selectionStart ?? val.length);
              }}
              onClick={() => mention.sync()}
              onKeyDown={(e) => {
                if (mention.onKeyDown(e)) return;
                if (e.key === "Enter" && !e.shiftKey && !isImeEvent(e)) {
                  e.preventDefault();
                  void send();
                }
              }}
            />

            <div className="composer-toolbar">
              <input
                ref={fileInputRef}
                type="file"
                accept={MOBILE_FILE_ACCEPT}
                multiple
                style={{ display: "none" }}
                onChange={(e) => void onPickFiles(e.target.files)}
              />
              <button
                type="button"
                className="composer-tool-btn icon-only"
                disabled={photos.length >= MOBILE_MAX_FILES || sending || preparing}
                onClick={() => fileInputRef.current?.click()}
                title="选择图片、音频、视频、PDF 或文本文件"
                aria-label="添加文件附件"
              >
                <Paperclip size={15} />
              </button>

              <button
                type="button"
                className={`composer-tool-btn icon-only ${sessionRefs.held.length > 0 ? "has-active" : ""}`}
                disabled={sending || agents.length <= 1}
                onClick={() => {
                  mention.close();
                  setRefPickerOpen(true);
                }}
                title={`引用其他会话（已选 ${sessionRefs.held.length}/${MAX_SESSION_REFS}）`}
                aria-label="引用其他会话"
              >
                <AtSign size={15} />
                {sessionRefs.held.length > 0 && (
                  <span className="tool-count-badge">{sessionRefs.held.length}</span>
                )}
              </button>

              {activeAgent && (
                <button
                  type="button"
                  className="composer-tool-btn"
                  disabled={!transport}
                  onClick={() => setModelModalOpen(true)}
                  title="切换模型与推理力度"
                >
                  <ModelMark plugin={activeAgent.plugin} model={activeAgent.model} size={13} />
                  <span className="composer-model-label">
                    {activeModelText}
                    {activeEffort ? ` · ${effortLabel(activeEffort)}` : ""}
                  </span>
                </button>
              )}

              {transport && transcript?.delivery?.state === "turn" && hasInput &&
                <select className="chip delivery-mode" aria-label="发送方式" value={mode}
                  onChange={e => setMode(e.target.value as typeof mode)}>
                  <option value="auto">{transcript.capabilities?.steer ? "补充" : "排队"}</option>
                  {transcript.capabilities?.steer && <option value="queue">排队</option>}
                  <option value="now">中断发送</option>
                </select>}
              {isRunning && !hasInput ? (
                <button
                  type="button"
                  className="composer-send-btn stop"
                  onClick={() => void cancelTurn()}
                  title="中断本轮"
                >
                  <Square size={13} fill="currentColor" />
                </button>
              ) : (
                <button
                  type="button"
                  className="composer-send-btn"
                  disabled={!hasInput || sending || preparing || !!(transport && !transcript && loading)}
                  onClick={() => void send()}
                  title="发送"
                >
                  <ArrowUp size={17} strokeWidth={2.2} />
                </button>
              )}
            </div>
          </div>
        </div>
      )}

      {zoomUrl && (
        <div
          className="qr-fullscreen image-viewer"
          onTouchStart={e => {
            if (e.touches.length === 2) {
              const [a,b] = Array.from(e.touches);
              pinch.current = Math.hypot(a.clientX-b.clientX,a.clientY-b.clientY)/zoom;
            }
          }}
          onTouchMove={e => {
            if (e.touches.length === 2 && pinch.current > 0) {
              const [a,b] = Array.from(e.touches);
              setZoom(Math.max(1,Math.min(5,Math.hypot(a.clientX-b.clientX,a.clientY-b.clientY)/pinch.current)));
            }
          }}
          onClick={() => { setZoom(1); setZoomUrl(undefined); }}
        >
          <button aria-label="关闭预览" className="icon-btn"><X /></button>
          <img src={zoomUrl} alt="预览" style={{width: zoom*100+"%",height:zoom*100+"%"}} />
        </div>
      )}

      {refPickerOpen && (
        <SessionRefPickerSheet
          agents={agents}
          excludeId={agentId}
          held={sessionRefs.held}
          nodes={nodes}
          hubInfo={hubInfo}
          fallbackHost={fallbackHost}
          avatarUrls={avatarUrls}
          onToggle={(a) => {
            sessionRefs.toggle(a);
          }}
          onCycleMode={(id) => {
            sessionRefs.cycleMode(id);
          }}
          onRemove={(id) => {
            sessionRefs.remove(id);
          }}
          onClose={() => setRefPickerOpen(false)}
        />
      )}

      {modelModalOpen && activeAgent && transport && (
        <ModelSwitcherModal
          accounts={accounts}
          agent={activeAgent}
          transport={transport}
          onClose={() => setModelModalOpen(false)}
          onSaved={(updated) => {
            onAgentUpdated?.(updated);
            setModelModalOpen(false);
          }}
        />
      )}
    </div>
  );
}

function CopyReplyRow({ text,quote }: { text: string; quote?: () => void }) {
  const [copied, setCopied] = useState(false);
  return (
    <div className="msg-copy-row">
      {quote && <button type="button" className="msg-copy-btn" onClick={quote}>引用</button>}
      <button
        type="button"
        className={`msg-copy-btn ${copied ? "copied" : ""}`}
        onClick={() => {
          void copyText(text).then((ok) => {
            if (!ok) return;
            setCopied(true);
            window.setTimeout(() => setCopied(false), 1500);
          });
        }}
      >
        {copied ? <Check size={12} /> : <Copy size={12} />}
        <span>{copied ? "已复制" : "复制原文"}</span>
      </button>
    </div>
  );
}

function ItemView({
  item,
  agentId,
  transport,
  onZoomImage,
  loadedTool,
  loadingTool,
  onExpandTool,
}: {
  item: TranscriptItem;
  agentId: string;
  transport: HubTransport | null;
  onZoomImage: (url: string) => void;
  loadedTool?: { output?: string; detail?: ToolDetail };
  loadingTool?: boolean;
  onExpandTool: (toolCallId: string) => void;
}) {
  switch (item.type) {
    case "output":
      if (item.stream === "thought") {
        return (
          <details className="thought">
            <summary>思考过程（{item.text.length} 字）</summary>
            <div className="thought-body">{item.text}</div>
          </details>
        );
      }
      return <MarkdownView text={item.text} agentId={agentId} transport={transport} onZoomImage={onZoomImage} />;

    case "tool_call": {
      const done = item.status === "completed";
      const failed = item.status === "failed";
      const dotCls = done ? "ok" : failed ? "danger" : "accent pulse";
      const detail = item.detail ?? loadedTool?.detail;
      const output = detail?.output || item.output || loadedTool?.output || detail?.result;
      const changes = detail?.changes ?? [];
      const dur =
        detail?.duration_ms != null
          ? detail.duration_ms >= 1000
            ? `${(detail.duration_ms / 1000).toFixed(1)}s`
            : `${detail.duration_ms}ms`
          : null;
      const hasBody = Boolean(detail?.command || changes.length > 0 || output || detail?.error);
      const canExpand = hasBody || Boolean(item.has_detail);

      if (!canExpand) {
        return (
          <div className="tool-step">
            <div style={{ display: "flex", alignItems: "center", gap: 8, padding: "4px 0", fontFamily: "var(--font-mono)", fontSize: 12, color: "var(--text-2)" }}>
              <span className={`dot ${dotCls}`} />
              <span className="tool-title">{item.title}</span>
              {dur && <span className="muted" style={{ fontSize: 11 }}>{dur}</span>}
            </div>
          </div>
        );
      }

      return (
        <details
          className="tool-step"
          onToggle={(e) => {
            if (e.currentTarget.open && !hasBody && item.has_detail) {
              onExpandTool(item.tool_call_id);
            }
          }}
        >
          <summary>
            <span className={`dot ${dotCls}`} />
            <span className="tool-title">{item.title}</span>
            {dur && <span className="muted" style={{ fontSize: 11 }}>{dur}</span>}
            {failed && <span className="chip danger tiny">失败</span>}
          </summary>
          <div className="tool-detail">
            {loadingTool && !hasBody && <div className="tool-loading">正在加载工具输出…</div>}
            {detail?.command && <div className="tool-cmd">$ {detail.command}</div>}
            {changes.length > 0 && <DiffView changes={changes} />}
            {output && <pre className="tool-out mono">{output.slice(0, 3200)}</pre>}
            {detail?.error && <div className="error-box">{detail.error}</div>}
            {!loadingTool && !hasBody && <div className="tool-loading">暂无详细输出</div>}
          </div>
        </details>
      );
    }

    case "permission":
      return (
        <div className="chip" style={{ alignSelf: "flex-start" }}>
          权限「{item.title}」：{item.decision}
        </div>
      );

    case "steer":
      return (
        <div className="chip accent" style={{ borderRadius: 9, padding: "6px 10px", whiteSpace: "normal", alignSelf: "flex-start" }}>
          插话：{item.text}（{item.read ? "已读" : "待读"}）
        </div>
      );

    case "warning":
      return (
        <div className="chip warn" style={{ borderRadius: 9, padding: "7px 10px", whiteSpace: "normal" }}>
          {item.message}
        </div>
      );

    case "error":
      return <div className="error-box">{item.message}</div>;
  }
}

function InlineQuestionBanner({
  question,
  transport,
  onAnswered,
}: {
  question: HumanItem;
  transport: HubTransport;
  onAnswered: (item: HumanItem) => void;
}) {
  const [reply, setReply] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string>();

  async function submit(answer: string) {
    if (busy || !answer.trim()) return;
    setBusy(true);
    setError(undefined);
    try {
      const res = await transport.request("POST", `/v1/questions/${encodeURIComponent(question.id)}/answer`, {
        answer: answer.trim(),
      });
      if (res.status === 409 || res.status === 404) {
        onAnswered({ ...question, status: "answered" });
        return;
      }
      if (res.status >= 400) {
        throw new Error(extractErrorMessage(res.status, res.body));
      }
      onAnswered(JSON.parse(res.body) as HumanItem);
      setReply("");
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    } finally {
      setBusy(false);
    }
  }

  return (
    <div
      className="card"
      style={{
        margin: "0 12px 4px",
        borderColor: "color-mix(in srgb, var(--warn) 42%, var(--border))",
        borderLeft: "3px solid var(--warn)",
        boxShadow: "var(--shadow-float)",
        display: "flex",
        flexDirection: "column",
        gap: 8,
      }}
    >
      <div style={{ display: "flex", alignItems: "center", gap: 6, fontSize: 12, fontWeight: 600, color: "var(--warn-text)" }}>
        <Hand size={14} />
        <span>Agent 需要你的决定</span>
      </div>
      <MarkdownView text={question.text} className="compact" />
      {question.options.length > 0 && (
        <div className="pill-wrap">
          {question.options.map((opt, idx) => (
            <button
              key={opt}
              type="button"
              className={`option-pill ${idx === 0 ? "first" : ""}`}
              disabled={busy}
              onClick={() => void submit(opt)}
            >
              {opt}
            </button>
          ))}
        </div>
      )}
      <div style={{ display: "flex", gap: 6 }}>
        <input
          className="field-input"
          style={{ padding: "7px 10px", fontSize: 13.5 }}
          placeholder="或输入自定义回复…"
          value={reply}
          onChange={(e) => setReply(e.target.value)}
          disabled={busy}
        />
        <button
          type="button"
          className="secondary-btn"
          style={{ padding: "7px 12px", fontSize: 13 }}
          disabled={busy || !reply.trim()}
          onClick={() => void submit(reply)}
        >
          回复
        </button>
      </div>
      {error && <div className="error-box">{error}</div>}
    </div>
  );
}

function ModelSwitcherModal({
  accounts,
  agent,
  transport,
  onClose,
  onSaved,
}: {
  accounts?: AccountQuota[];
  agent: Agent;
  transport: HubTransport;
  onClose: () => void;
  onSaved: (agent: Agent) => void;
}) {
  const [catalog, setPlugin] = useState<PluginInfo>();
  const [loadingModels, setLoadingModels] = useState(true);
  const [model, setModel] = useState(agent.model ?? "");
  const [effort, setEffort] = useState(
    typeof agent.config?.effort === "string" ? agent.config.effort : "",
  );
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string>();

  useEffect(() => {
    let cancelled = false;
    setLoadingModels(true);
    setError(undefined);
    const q = agent.node && agent.node !== "local" ? `?node=${encodeURIComponent(agent.node)}` : "";
    void transport
      .request("GET", `/v1/plugins${q}`)
      .then((res) => {
        if (cancelled) return;
        if (res.status >= 400) throw new Error(extractErrorMessage(res.status, res.body));
        const parsed = JSON.parse(res.body) as { plugins: PluginInfo[] };
        setPlugin(parsed.plugins.find((p) => p.name === agent.plugin));
      })
      .catch((err) => {
        if (!cancelled) setError(err instanceof Error ? err.message : String(err));
      })
      .finally(() => {
        if (!cancelled) setLoadingModels(false);
      });
    return () => {
      cancelled = true;
    };
  }, [agent.node, agent.plugin, transport]);

  const account = typeof agent.config?.account === "string" ? agent.config.account : undefined;
  const plugin = sessionCatalog(catalog, agent, account, accounts);
  const models = plugin?.models ?? [];
  const grouped = groupModels(models);
  const efforts = availableEfforts(plugin, model);

  function pickModel(nextModel: string) {
    setModel(nextModel);
    const nextEfforts = availableEfforts(plugin, nextModel);
    if (effort && !nextEfforts.includes(effort)) {
      setEffort("");
    }
  }

  async function save() {
    setSaving(true);
    setError(undefined);
    try {
      const nextEffort = effort && efforts.includes(effort) ? effort : "";
      const res = await transport.request("POST", `/v1/agents/${encodeURIComponent(agent.id)}/model`, {
        model: model || null,
        effort: nextEffort,
      });
      if (res.status >= 400) throw new Error(extractErrorMessage(res.status, res.body));
      onSaved(JSON.parse(res.body) as Agent);
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    } finally {
      setSaving(false);
    }
  }

  return (
    <div className="sheet-backdrop" onClick={onClose}>
      <div className="sheet-panel" onClick={(e) => e.stopPropagation()}>
        <div className="sheet-head">
          <div style={{ display: "flex", alignItems: "center", gap: 7 }}>
            <ModelMark plugin={agent.plugin} model={model || agent.model} defaultFamily={plugin?.default_model_family} icon={plugin?.icon} size={16} />
            <strong>切换模型 · {vendorName(agent.plugin, plugin)}</strong>
          </div>
          <button type="button" className="icon-btn" onClick={onClose}>
            <X size={17} />
          </button>
        </div>

        <div className="sheet-body" style={{ display: "flex", flexDirection: "column", gap: 14 }}>
          {error && <div className="error-box">{error}</div>}
          {efforts.length > 0 && (
            <div>
              <div style={{ fontSize: 12, color: "var(--muted)", marginBottom: 6 }}>推理力度</div>
              <div className="choice-grid">
                <button
                  type="button"
                  className={`choice-pill ${effort === "" ? "active" : ""}`}
                  onClick={() => setEffort("")}
                >
                  默认
                </button>
                {efforts.map((ef) => (
                  <button
                    key={ef}
                    type="button"
                    className={`choice-pill ${effort === ef ? "active" : ""}`}
                    onClick={() => setEffort(ef)}
                  >
                    {effortLabel(ef)}
                  </button>
                ))}
              </div>
            </div>
          )}

          <div>
            <div style={{ fontSize: 12, color: "var(--muted)", marginBottom: 6 }}>选择模型</div>
            {loadingModels ? (
              <div style={{ fontSize: 12.5, color: "var(--muted)", padding: "8px 2px" }}>正在读取可用模型列表…</div>
            ) : (
              <>
                <button
                  type="button"
                  className={`model-opt-row ${model === "" ? "active" : ""}`}
                  onClick={() => pickModel("")}
                >
                  <span>默认模型</span>
                  {model === "" && <Check size={15} />}
                </button>
                {grouped.map((g) => (
                  <div key={g.key}>
                    <div className="model-group-head">
                      <FamilyMark familyKey={g.key} size={13} />
                      <span>{g.label}</span>
                    </div>
                    {g.models.map((m) => (
                      <button
                        key={m}
                        type="button"
                        className={`model-opt-row ${model === m ? "active" : ""}`}
                        onClick={() => pickModel(m)}
                      >
                        <span style={{ overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap" }}>
                          {prettyModel(m)}
                        </span>
                        {model === m && <Check size={15} />}
                      </button>
                    ))}
                  </div>
                ))}
              </>
            )}
          </div>

          <button type="button" className="primary-btn" disabled={saving || loadingModels} onClick={() => void save()}>
            {saving ? "保存中…" : "应用模型设置"}
          </button>
        </div>
      </div>
    </div>
  );
}
