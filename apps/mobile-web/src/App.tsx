import { clearMedia } from "./media";
import { retryDelay, wakeAction } from "./lifecycle";
import { initOffline, read, write } from "./offline";
import { resume } from "./outbox";
import { TranscriptSync } from "../../shared/transcriptSync";
import { useCallback, useEffect, useRef, useState } from "react";
import { Bell, Gauge, MessageSquare } from "lucide-react";
import { disableWebPush } from "./push";
import {
  applyAgentEvent,
  applyTranscriptEvent,
  cacheScope,
  mergeQuestions,
  type QuestionPatch,
  clearPairing,
  loadAvatarCache,
  loadPairing,
  loadSnapshot,
  loadTranscriptCache,
  saveAvatarCache,
  savePairing,
  saveSnapshot,
  saveTranscriptCacheEntry,
} from "./store";
import {
  connectTransport,
  TransportError,
  type EventHandle,
  type HubTransport,
  type LinkStatus,
} from "./transport";
import type {
  Agent,
  ConnectionState,
  HubEvent,
  HubInfo,
  HumanItem,
  PairingRecord,
  QuotaResponse,
  RemoteNodeInfo,
  Transcript,
  UserProfile,
} from "./types";
import { HomeChatsView } from "./views/HomeChatsView";
import { InboxView } from "./views/InboxView";
import { NewChatModal } from "./views/NewChatModal";
import { PairingScreen } from "./views/PairingScreen";
import { SessionScreen } from "./views/SessionScreen";
import { StatusView } from "./views/StatusView";

type Tab = "chats" | "inbox" | "status";

export function App() {
  const [pairing, setPairing] = useState<PairingRecord | null>(() => loadPairing());
  const [connection, setConnection] = useState<ConnectionState>(() =>
    loadPairing() ? { kind: "connecting", detail: "正在连接中心…" } : { kind: "unpaired" },
  );

  const [initialSnap] = useState(loadSnapshot);
  const [snapshotSavedAt, setSnapshotSavedAt] = useState<string | undefined>(initialSnap?.savedAt);
  const [hubInfo, setHubInfo] = useState<HubInfo | undefined>(initialSnap?.hubInfo);
  const [agents, setAgents] = useState<Agent[]>(initialSnap?.agents ?? []);
  const [questions, setQuestions] = useState<HumanItem[]>(initialSnap?.questions ?? []);
  const [nodes, setNodes] = useState<RemoteNodeInfo[]>(initialSnap?.nodes ?? []);
  const [quota, setQuota] = useState<QuotaResponse | undefined>(initialSnap?.quota);
  const [profile, setProfile] = useState<UserProfile | undefined>(initialSnap?.profile);

  const [transcripts, setTranscripts] = useState<Record<string, Transcript>>(() => loadTranscriptCache());
  const [avatarUrls, setAvatarUrls] = useState<Record<string, string>>(() => loadAvatarCache());

  const [tab, setTab] = useState<Tab>("chats");
  const [sessionStack, setSessionStack] = useState<string[]>(() => {
    const id = read<string>("lastSession");
    return id && (transcripts[id] || agents.some(a => a.id === id)) ? [id] : [];
  });
  const openAgentId = sessionStack.length > 0 ? sessionStack[sessionStack.length - 1] : null;
  const [highlightQuestionId, setHighlightQuestionId] = useState<string>();
  const [newChatPreset, setNewChatPreset] = useState<{ node?: string; cwd?: string } | null>(null);
  const [refreshing, setRefreshing] = useState(false);
  const [sessionRefreshKey, setSessionRefreshKey] = useState(0);
  const [hubUpdateTick, setHubUpdateTick] = useState(0);

  const openSessionRoot = useCallback((id: string) => {
    setSessionStack([id]);
  }, []);

  const pushSession = useCallback((id: string) => {
    setSessionStack((prev) => (prev[prev.length - 1] === id ? prev : [...prev, id]));
  }, []);

  const popSession = useCallback(() => {
    setSessionStack((prev) => prev.slice(0, -1));
  }, []);

  const transportRef = useRef<HubTransport | null>(null);
  const [connectMs, setConnectMs] = useState<number>();
  const [transport, setTransport] = useState<HubTransport | null>(null);
  useEffect(() => {
    if (pairing) void write({lastSession: openAgentId ?? undefined});
  }, [pairing, openAgentId]);
  useEffect(() => {
    resume(connection.kind === "connected" ? transport : null);
    return () => resume(null);
  }, [connection.kind, transport]);
  const [linkStatus, setLinkStatus] = useState<LinkStatus | undefined>(undefined);
  const linkUnsubRef = useRef<(() => void) | null>(null);
  const sseRef = useRef<EventHandle | null>(null);
  const [sessions] = useState(() => new Map(Object.entries(transcripts).map(([id, t]) =>
    [id, new TranscriptSync(applyTranscriptEvent, t)] as const)));
  // Reduce every event immediately. Read the latest journal at paint time so a pending
  // frame can never restore a stale snapshot over pagination or a newer request.
  const frame = useRef(0);
  const paint = useCallback(() => {
    if (frame.current || document.hidden) return;
    frame.current = requestAnimationFrame(() => {
      frame.current = 0;
      const views: Record<string, Transcript> = {};
      for (const [id, sync] of sessions) if (sync.current) views[id] = sync.current;
      setTranscripts(views);
    });
  }, [sessions]);
  useEffect(() => {
    const visibility = () => {
      if (!document.hidden) paint();
      else if (openAgentId) {
        const current = sessions.get(openAgentId)?.current;
        if (current) saveTranscriptCacheEntry(current);
      }
    };
    document.addEventListener("visibilitychange", visibility);
    return () => document.removeEventListener("visibilitychange", visibility);
  }, [paint, sessions, openAgentId]);
  function display(t?: Transcript) {
    if (!t || !pairingRef.current) return;
    setTranscripts(prev => ({ ...prev, [t.agent.id]: t }));
    saveTranscriptCacheEntry(t);
  }

  const lastSeqRef = useRef<number | undefined>(undefined);
  const attempts = useRef(0);
  const stateRef = useRef(connection.kind);
  stateRef.current = connection.kind;
  const openChanges = useRef<QuestionPatch[] | null>(null);
  const historyChanges = useRef<QuestionPatch[] | null>(null);
  const bootstrapGeneration = useRef(0);
  const bootstrapAgents = useRef<HubEvent[] | null>(null);
  const connectEpochRef = useRef(0);
  const pairingRef = useRef<PairingRecord | null>(pairing);
  pairingRef.current = pairing;

  const avatarUrlsRef = useRef<Record<string, string>>(avatarUrls);
  avatarUrlsRef.current = avatarUrls;
  const inFlightAvatarsRef = useRef<Set<string>>(new Set());

  const snapStateRef = useRef<{
    hubInfo?: HubInfo;
    agents: Agent[];
    questions: HumanItem[];
    nodes: RemoteNodeInfo[];
    quota?: QuotaResponse;
    profile?: UserProfile;
  }>({
    hubInfo: initialSnap?.hubInfo,
    agents: initialSnap?.agents ?? [],
    questions: initialSnap?.questions ?? [],
    nodes: initialSnap?.nodes ?? [],
    quota: initialSnap?.quota,
    profile: initialSnap?.profile,
  });

  const flushSnapshot = useCallback(() => {
    const savedAt = new Date().toISOString();
    setSnapshotSavedAt(savedAt);
    saveSnapshot({ savedAt, ...snapStateRef.current });
  }, []);

  useEffect(() => {
    const route = (hash: string) => {
      const [target,query] = hash.split("?");
      const params = new URLSearchParams(query);
      if (target === "#session" && params.get("id")) {
        setSessionStack([params.get("id")!]);
      } else if (target === "#inbox" || target === "#status") {
        setSessionStack([]);
        setTab(target === "#status" ? "status" : "inbox");
        setHighlightQuestionId(params.get("q") || undefined);
      } else return;
      history.replaceState(null, "", location.pathname + location.search);
    };
    const parseHash = () => route(location.hash);
    parseHash();
    window.addEventListener("hashchange", parseHash);

    const onSwMsg = (ev: MessageEvent) => {
      const msg = ev.data;
      if (msg?.type === "OPEN_NOTICE" && typeof msg.targetHash === "string") route(msg.targetHash);
      if (msg?.type === "OPEN_QUESTION") route("#inbox?q=" + encodeURIComponent(msg.question_id ?? ""));
    };
    navigator.serviceWorker?.addEventListener("message", onSwMsg);
    return () => {
      window.removeEventListener("hashchange", parseHash);
      navigator.serviceWorker?.removeEventListener("message", onSwMsg);
    };
  }, []);

  const fetchAvatars = useCallback((t: HubTransport, list: Agent[], includeArchived = false) => {
    const queue: string[] = [];
    for (const a of list) {
      if (!includeArchived && a.archived_at) continue;
      const imgId = a.profile?.avatar_image;
      if (imgId && !avatarUrlsRef.current[imgId] && !inFlightAvatarsRef.current.has(imgId)) {
        inFlightAvatarsRef.current.add(imgId);
        queue.push(imgId);
      }
    }
    if (queue.length === 0) return;

    // Limit concurrent avatar fetches to 2 (and yield briefly on relay) so avatars never trigger
    // n0 relay rate-limiting or starve `/v1/agents/{id}/transcript` session loading.
    const startWorkers = () => {
      const workers = Math.min(2, queue.length);
      for (let w = 0; w < workers; w++) {
        void (async () => {
          while (queue.length > 0 && transportRef.current === t && !t.isClosed()) {
            const id = queue.shift()!;
            try {
              const res = await t.request("GET", `/v1/avatars/${encodeURIComponent(id)}`);
              if (transportRef.current === t && res.status < 400) {
                const parsed = JSON.parse(res.body) as { mime: string; data: string };
                const dataUrl = `data:${parsed.mime};base64,${parsed.data}`;
                setAvatarUrls((prev) => {
                  const next = { ...prev, [id]: dataUrl };
                  avatarUrlsRef.current = next;
                  saveAvatarCache(next);
                  return next;
                });
              }
            } catch {
              // ignore individual avatar errors
            } finally {
              inFlightAvatarsRef.current.delete(id);
            }
          }
          // Release remaining queued ids if transport was replaced before finishing.
          while (queue.length > 0) {
            inFlightAvatarsRef.current.delete(queue.shift()!);
          }
        })();
      }
    };

    if (t.linkStatus?.kind === "p2p" || t.mode === "direct") {
      startWorkers();
    } else {
      window.setTimeout(startWorkers, 700);
    }
  }, []);

  // Bootstrap and SSE invalidations share one request generation per resource.
  const versions = useRef({ nodes: 0, profile: 0, quota: 0 });
  const refreshResource = useCallback(async (t: HubTransport, resource: keyof typeof versions.current) => {
    const version = ++versions.current[resource];
    try {
      const res = await t.request("GET", `/v1/${resource}`);
      if (t !== transportRef.current || version !== versions.current[resource] || res.status >= 400) return;
      const snapshot = snapStateRef.current;
      switch (resource) {
        case "nodes":
          snapshot.nodes = (JSON.parse(res.body) as { nodes: RemoteNodeInfo[] }).nodes ?? [];
          setNodes(snapshot.nodes);
          break;
        case "profile":
          snapshot.profile = JSON.parse(res.body) as UserProfile;
          setProfile(snapshot.profile);
          break;
        case "quota":
          snapshot.quota = JSON.parse(res.body) as QuotaResponse;
          setQuota(snapshot.quota);
          break;
      }
      flushSnapshot();
    } catch {
      // Keep the last good snapshot while offline.
    }
  }, [flushSnapshot]);

  /**
   * Progressive non-blocking sync: each endpoint updates UI the millisecond it resolves
   * (instead of stalling the chat list behind slower upstream `/v1/quota` checks).
   * Returns `false` if core requests fail so callers (e.g. `onWake`) know to reconnect.
   */
  const bootstrap = useCallback(
    async (t: HubTransport): Promise<boolean> => {
      const generation = ++bootstrapGeneration.current;
      const fresh = () => generation === bootstrapGeneration.current && transportRef.current === t;
      const changes: HubEvent[] = [];
      bootstrapAgents.current = changes;
      setRefreshing(true);
      let coreOk = false;

      const agentsP = t
        .request("GET", "/v1/agents")
        .then((res) => {
          if (fresh() && res.status < 400) {
            const nextAgents = (JSON.parse(res.body) as { agents: Agent[] }).agents ?? [];
            coreOk = true;
            bootstrapAgents.current = null;
            const merged = changes.sort((a, b) => a.seq - b.seq).reduce(applyAgentEvent, nextAgents);
            snapStateRef.current.agents = merged;
            setAgents(merged);
            fetchAvatars(t, nextAgents, false);
          }
        })
        .catch(() => {});

      // Fetch ONLY open questions on bootstrap (~12 bytes vs ~111 KB gzip for full history) so
      // relay links stay fast and never trigger n0 relay rate-limiting; full history loads when
      // opening the Inbox tab.
      const questionPatches: QuestionPatch[] = [];
      openChanges.current = questionPatches;
      const questionsP = t
        .request("GET", "/v1/questions")
        .then((res) => {
          if (!fresh() || res.status >= 400) return;
          const open = (JSON.parse(res.body) as { items: HumanItem[] }).items ?? [];
          const ids = new Set(open.map(item => item.id));
          const snapshot = snapStateRef.current;
          const history = snapshot.questions.filter(q => q.status !== "open" && !ids.has(q.id));
          snapshot.questions = mergeQuestions([...open, ...history], questionPatches);
          setQuestions(snapshot.questions);
        })
        .finally(() => { if (openChanges.current === questionPatches) openChanges.current = null; })
        .catch(() => {});

      const infoP = t
        .request("GET", "/v1/info")
        .then((res) => {
          if (fresh() && res.status < 400) {
            const nextInfo = JSON.parse(res.body) as HubInfo;
            coreOk = true;
            snapStateRef.current.hubInfo = nextInfo;
            setHubInfo(nextInfo);
          }
        })
        .catch(() => {});

      const nodesP = refreshResource(t, "nodes");
      const profileP = refreshResource(t, "profile");
      // Vendor probes can take seconds and must not delay first paint.
      void refreshResource(t, "quota");

      try {
        await Promise.all([agentsP, questionsP, infoP, nodesP, profileP]);
        if (!fresh()) return true;
        if (coreOk) flushSnapshot();
        return coreOk;
      } finally {
        if (fresh()) {
          bootstrapAgents.current = null;
          setRefreshing(false);
        }
      }
    },
    [fetchAvatars, flushSnapshot, refreshResource],
  );

  const handleEvent = useCallback(
    (raw: string, t: HubTransport) => {
      let ev: HubEvent;
      try {
        ev = JSON.parse(raw) as HubEvent;
      } catch {
        return;
      }
      if (ev.seq && ev.seq > (lastSeqRef.current ?? 0)) {
        lastSeqRef.current = ev.seq;
      }
      const data = (ev.data ?? {}) as Record<string, unknown>;

      switch (ev.type) {
        case "agent.created":
        case "agent.updated":
        case "agent.removed":
        case "agent.status_changed":
        case "agent.model_changed": {
          bootstrapAgents.current?.push(ev);
          setAgents(prev => {
            const next = applyAgentEvent(prev, ev);
            snapStateRef.current.agents = next;
            return next;
          });
          if (ev.type === "agent.removed") sessions.delete(data.id as string);
          if (data.agent) fetchAvatars(t, [data.agent as Agent], true);
          break;
        }
        case "human.asked":
        case "human.answered": {
          const item = data.item as HumanItem | undefined;
          if (item) updateQuestion(item);
          break;
        }
        case "human.dismissed":
          updateQuestion({id: data.id as string, dismissed:true});
          break;
        case "profile.updated":
          void refreshResource(t, "profile");
          break;
        case "node.changed":
          void refreshResource(t, "nodes");
          break;
        case "account.quota_updated":
        case "account.created":
        case "account.removed":
          void refreshResource(t, "quota");
          break;
        case "hub.update.changed": {
          setHubUpdateTick((n) => n + 1);
          break;
        }
        case "device.revoked": {
          const dev = data.device as { id?: string } | undefined;
          if (dev?.id && dev.id === pairingRef.current?.deviceId) {
            connectEpochRef.current++;
            resume(null);
            sseRef.current?.cancel();
            setConnection({ kind: "revoked", message: "该设备授权已在中心被吊销，请重新扫码配对" });
          }
          break;
        }
      }

      if (ev.type.startsWith("agent.")) {
        const targetId = (data.id as string | undefined) ?? (data.agent as Agent | undefined)?.id;
        if (targetId) {
          const session = sessions.get(targetId);
          const updated = session?.push(ev);
          if (session?.takeRefresh()) setSessionRefreshKey(k => k + 1);
          if (updated) {
            paint();
            if (ev.type === "agent.turn_completed" || ev.type === "agent.input") saveTranscriptCacheEntry(updated);
          }
        }
      }
    },
    [fetchAvatars, flushSnapshot, refreshResource],
  );

  const teardown = useCallback(async () => {
    resume(null);
    bootstrapGeneration.current++;
    bootstrapAgents.current = null;
    openChanges.current = null;
    setRefreshing(false);
    linkUnsubRef.current?.();
    linkUnsubRef.current = null;
    setLinkStatus(undefined);
    sseRef.current?.cancel();
    sseRef.current = null;
    const prev = transportRef.current;
    transportRef.current = null;
    setTransport(null);
    if (prev) await prev.close();
  }, []);

  const connect = useCallback(
    async (record: PairingRecord) => {
      const epoch = ++connectEpochRef.current;
      const started = performance.now();
      await teardown();
      if (epoch !== connectEpochRef.current) return;
      if (!navigator.onLine) {
        setConnection({kind:"hub_offline", message:"当前离线，可查看缓存并暂存消息"});
        return;
      }
      setConnection({
        kind: "connecting",
        detail: record.mode === "iroh" ? "正在经加密中继连接中心…" : `正在连接 ${record.host}…`,
      });

      try {
        const t = await connectTransport(record, (detail) => {
          if (epoch === connectEpochRef.current) {
            setConnection({ kind: "connecting", detail });
          }
        });
        if (epoch !== connectEpochRef.current) {
          await t.close();
          return;
        }
        transportRef.current = t;

        setLinkStatus(t.linkStatus);
        linkUnsubRef.current =
          t.onLinkStatusChange?.((status) => {
            if (epoch === connectEpochRef.current) setLinkStatus(status);
          }) ?? null;

        if (record.mode === "iroh" && t.connectedRelay && t.connectedRelay !== record.relay) {
          const updated: PairingRecord = { ...record, relay: t.connectedRelay };
          savePairing(updated);
          pairingRef.current = updated;
        }

        // Establish the stream boundary before loading snapshots. An EOF can arrive
        // even before subscribeEvents resolves, so invalidate that handle synchronously.
        const handle = await t.subscribeEvents(
          lastSeqRef.current,
          raw => { if (epoch === connectEpochRef.current) handleEvent(raw, t); },
          err => {
            if (epoch !== connectEpochRef.current) return;
            connectEpochRef.current++;
            resume(null);
            setConnection(err.code === "unauthorized"
              ? { kind: "revoked", message: err.message }
              : { kind: "hub_offline", message: "实时连接已断开，正在重连…" });
          },
        );
        if (epoch !== connectEpochRef.current) {
          handle.cancel();
          return;
        }
        setConnectMs(Math.round(performance.now()-started));
        sseRef.current = handle;
        setTransport(t);
        setConnection({ kind: "connected", mode: t.mode });
        const ok = await bootstrap(t);
        if (!ok && epoch === connectEpochRef.current) {
          setConnection({kind:"hub_offline", message:"中心未响应，正在重连…"});
        }
      } catch (err) {
        if (epoch !== connectEpochRef.current) return;
        const te = err instanceof TransportError ? err : new TransportError("hub_offline", String(err));
        if (te.code === "unauthorized") {
          setConnection({ kind: "revoked", message: te.message });
        } else if (te.code === "relay_unreachable") {
          setConnection({ kind: "relay_unreachable", message: te.message });
        } else {
          setConnection({ kind: "hub_offline", message: te.message });
        }
      }
    },
    [bootstrap, handleEvent, teardown],
  );

  useEffect(() => {
    if (!pairing) {
      void teardown();
      setConnection({ kind: "unpaired" });
      return;
    }
    void connect(pairing);
    return () => {
      connectEpochRef.current++;
      void teardown();
    };
  }, [pairing]);

  useEffect(() => {
    if (connection.kind === "connected") {
      // A rapidly flapping stream must not continually reset the backoff.
      const timer = setTimeout(() => { attempts.current = 0; }, 15000);
      return () => clearTimeout(timer);
    }
    if (!["hub_offline","relay_unreachable","revoked"].includes(connection.kind)) return;
    connectEpochRef.current++;
    void teardown();
    if (connection.kind === "revoked" || !navigator.onLine || document.hidden) return;
    const timer = setTimeout(() => {
      if (pairingRef.current && !document.hidden) void connect(pairingRef.current);
    }, retryDelay(attempts.current++));
    return () => clearTimeout(timer);
  }, [connection, connect, teardown]);

  useEffect(() => {
    let hiddenAt = 0;
    let probing = false;
    let networkChanged = false;
    const wake = async () => {
      if (document.hidden) {
        if (!hiddenAt) hiddenAt = Date.now();
        return;
      }
      const record = pairingRef.current;
      if (!record || !navigator.onLine || stateRef.current === "revoked") return;
      const elapsed = hiddenAt ? Date.now() - hiddenAt : 0;
      hiddenAt = 0;
      const current = transportRef.current;
      if (stateRef.current === "connecting" && !networkChanged && elapsed < 60000) return;
      const action = wakeAction(elapsed, networkChanged, !!current && !current.isClosed() && !!sseRef.current);
      networkChanged = false;
      if (action === "reconnect" || !current) {
        void connect(record);
        return;
      }
      if (action !== "probe" || probing) return;
      probing = true;
      let timer: number | undefined;
      try {
        const state = await Promise.race([
          current.wakeCheck?.() ?? current.request("GET", "/v1/info").then(res => res.status < 400 ? "alive" : "dead"),
          new Promise(resolve => { timer = window.setTimeout(() => resolve("dead"), 4000); }),
        ]);
        if (state !== "alive" && transportRef.current === current) void connect(record);
      } catch {
        if (transportRef.current === current) void connect(record);
      } finally {
        clearTimeout(timer);
        probing = false;
      }
    };
    const offline = () => {
      if (!pairingRef.current || stateRef.current === "revoked") return;
      resume(null);
      networkChanged = true;
      setConnection({kind:"hub_offline", message:"当前离线，可查看缓存并暂存消息"});
    };
    let timer: number;
    const online = () => {
      networkChanged = true;
      clearTimeout(timer);
      timer = window.setTimeout(wake, 250);
    };
    const network = (navigator as Navigator & {connection?: EventTarget & {type?: string}}).connection;
    let networkType = network?.type;
    // Connection.change also fires for bandwidth estimates. A throughput change alone
    // must not tear down a healthy upload or restart the event stream.
    const onNetworkChange = () => {
      if (network?.type && network.type !== networkType) {
        networkType = network.type;
        online();
      }
    };
    const restore = (event: PageTransitionEvent) => { if (event.persisted) online(); };
    document.addEventListener("visibilitychange", wake);
    window.addEventListener("online", online);
    window.addEventListener("offline", offline);
    window.addEventListener("pageshow", restore);
    network?.addEventListener("change", onNetworkChange);
    return () => {
      clearTimeout(timer);
      document.removeEventListener("visibilitychange", wake);
      window.removeEventListener("online", online);
      window.removeEventListener("offline", offline);
      window.removeEventListener("pageshow", restore);
      network?.removeEventListener("change", onNetworkChange);
    };
  }, [connect]);

  // Lazily fetch answered/dismissed question history only when opening the Inbox tab.
  useEffect(() => {
    if (tab !== "inbox" || !transport || transport.isClosed()) return;
    let cancelled = false;
    const changes: QuestionPatch[] = [];
    historyChanges.current = changes;
    void transport
      .request("GET", "/v1/questions?all=true")
      .then((res) => {
        if (cancelled || transportRef.current !== transport || res.status >= 400) return;
        const nextQuestions = (JSON.parse(res.body) as { items: HumanItem[] }).items ?? [];
        const merged = mergeQuestions(nextQuestions, changes);
        snapStateRef.current.questions = merged;
        setQuestions(merged);
      })
      .finally(() => { if (historyChanges.current === changes) historyChanges.current = null; })
      .catch(() => {});
    return () => {
      historyChanges.current = null;
      cancelled = true;
    };
  }, [tab, transport]);

  function updateQuestion(updated: QuestionPatch) {
    openChanges.current?.push(updated);
    historyChanges.current?.push(updated);
    const snapshot = snapStateRef.current;
    snapshot.questions = mergeQuestions(snapshot.questions, [updated]);
    setQuestions(snapshot.questions);
    flushSnapshot();
  }

  useEffect(() => {
    if (connection.kind === "revoked") forget();
  }, [connection.kind]);

  function forget() {
    connectEpochRef.current++;
    resume(null);
    pairingRef.current = null;
    setHubInfo(undefined);
    setSnapshotSavedAt(undefined);
    snapStateRef.current = { agents: [], questions: [], nodes: [] };
    void disableWebPush(transportRef.current).catch(() => {});
    clearMedia();
    clearPairing();
    setSessionStack([]);
    setTab("chats");
    setNewChatPreset(null);
    setHighlightQuestionId(undefined);
    setPairing(null);
    setAgents([]);
    setQuestions([]);
    setNodes([]);
    setQuota(undefined);
    setProfile(undefined);
    setAvatarUrls({});
    avatarUrlsRef.current = {};
    sessions.clear();
    lastSeqRef.current = undefined;
    setTranscripts({});
  }

  if (!pairing) {
    return (
      <PairingScreen
        onPaired={async (record) => {
          await initOffline(cacheScope(record));
          savePairing(record);
          lastSeqRef.current = undefined;
          setPairing(record);
        }}
      />
    );
  }

  const openQuestions = questions.filter((q) => q.status === "open");
  const isConnected = connection.kind === "connected";

  const banner =
    connection.kind === "connecting"
      ? { tone: "info" as const, text: connection.detail, action: undefined }
      : connection.kind === "relay_unreachable"
        ? { tone: "warn" as const, text: `中继不可达：${connection.message}`, action: "重试" }
        : connection.kind === "hub_offline"
          ? { tone: "warn" as const, text: connection.message, action: "重连" }
          : connection.kind === "revoked"
            ? { tone: "danger" as const, text: connection.message, action: "重新配对" }
            : null;

  const handleBannerAction = () => {
    if (connection.kind === "revoked") {
      forget();
    } else {
      void connect(pairingRef.current ?? pairing);
    }
  };

  if (openAgentId) {
    return (
      <SessionScreen
        accounts={quota?.accounts}
        key={openAgentId}
        agentId={openAgentId}
        agent={agents.find((a) => a.id === openAgentId)}
        agents={agents}
        transcript={transcripts[openAgentId]}
        nodes={nodes}
        hubInfo={hubInfo}
        profile={profile}
        avatarUrls={avatarUrls}
        fallbackHost={pairing.host}
        pendingQuestions={openQuestions.filter((q) => q.from === openAgentId)}
        transport={transport}
        banner={banner}
        onBannerAction={handleBannerAction}
        refreshKey={sessionRefreshKey}
        onBack={popSession}
        onOpenAgent={pushSession}
        onAgentUpdated={(updated) => {
          setAgents((prev) => {
            const idx = prev.findIndex((a) => a.id === updated.id);
            const next = idx >= 0 ? prev.map((a, i) => (i === idx ? updated : a)) : [updated, ...prev];
            snapStateRef.current.agents = next;
            return next;
          });
          display(sessions.get(updated.id)?.patch(t => ({ ...t, agent: updated })));
        }}
        onStartTranscript={() => {
          const sync = sessions.get(openAgentId) ?? new TranscriptSync(applyTranscriptEvent);
          sessions.delete(openAgentId);
          sessions.set(openAgentId, sync);
          if (sessions.size > 6) {
            sessions.delete(sessions.keys().next().value!);
            paint();
          }
          const token = sync.begin();
          return (t?: Transcript) => {
            if (sessions.get(openAgentId) !== sync || !sync.isPending(token)) return;
            display(sync.finish(token, t));
            if (sync.takeRefresh()) setSessionRefreshKey(k => k + 1);
            else if (!sync.current) sessions.delete(openAgentId);
          };
        }}
        onOlderTranscript={(older, before) => {
          display(sessions.get(openAgentId)?.patch(t => {
            if (t.turns[0]?.message_id !== before) return t;
            const seen = new Set(t.turns.map(turn => turn.message_id));
            return { ...t, turns: [...older.turns.filter(turn => !seen.has(turn.message_id)), ...t.turns],
              has_more: older.has_more, total_turns: older.total_turns ?? t.total_turns };
          }));
        }}
        onAnsweredQuestion={(updated) => {
          updateQuestion(updated);
        }}
      />
    );
  }

  return (
    <div className={`app-shell ${banner ? "has-banner" : ""}`}>
      {banner && (
        <div className={`status-banner ${banner.tone}`}>
          <span className="status-banner-msg">{banner.text}</span>
          {banner.action && (
            <button type="button" className="status-banner-btn" onClick={handleBannerAction}>
              {banner.action}
            </button>
          )}
        </div>
      )}

      {tab === "chats" && (
        <HomeChatsView
          agents={agents}
          nodes={nodes}
          hubInfo={hubInfo}
          profile={profile}
          fallbackHost={pairing.host}
          openQuestions={openQuestions}
          avatarUrls={avatarUrls}
          snapshotSavedAt={snapshotSavedAt}
          isConnected={isConnected}
          linkStatus={linkStatus}
          transport={transport}
          refreshing={refreshing}
          onRefresh={() => (transport ? void bootstrap(transport) : void connect(pairing))}
          onOpenAgent={openSessionRoot}
          onOpenInbox={() => setTab("inbox")}
          onOpenStatus={() => setTab("status")}
          onOpenNewChat={(preset) => setNewChatPreset(preset ?? {})}
          onEnsureArchivedAvatars={() => {
            if (transport) fetchAvatars(transport, agents, true);
          }}
        />
      )}

      {tab === "inbox" && (
        <InboxView
          questions={questions}
          agents={agents}
          nodes={nodes}
          hubInfo={hubInfo}
          avatarUrls={avatarUrls}
          fallbackHost={pairing.host}
          highlightId={highlightQuestionId}
          transport={transport}
          isConnected={isConnected}
          onRefresh={() => (transport ? void bootstrap(transport) : void connect(pairing))}
          onUpdatedQuestion={(updated) => {
            updateQuestion(updated);
          }}
        />
      )}

      {tab === "status" && (
        <StatusView
          connectMs={connectMs}
          pairing={pairingRef.current ?? pairing}
          connection={connection}
          linkStatus={linkStatus}
          hubInfo={hubInfo}
          profile={profile}
          nodes={nodes}
          quota={quota}
          transport={transport}
          hubUpdateTick={hubUpdateTick}
          onReconnect={() => void connect(pairingRef.current ?? pairing)}
          onRefresh={() => (transport ? void bootstrap(transport) : void connect(pairingRef.current ?? pairing))}
          onForget={forget}
        />
      )}

      <nav className="tab-bar" aria-label="主导航">
        <button type="button" className={`tab-btn ${tab === "chats" ? "active" : ""}`} onClick={() => setTab("chats")}>
          <span className="tab-icon-wrap">
            <MessageSquare size={21} strokeWidth={tab === "chats" ? 2.1 : 1.7} />
          </span>
          <span>对话</span>
        </button>
        <button type="button" className={`tab-btn ${tab === "inbox" ? "active" : ""}`} onClick={() => setTab("inbox")}>
          <span className="tab-icon-wrap">
            <Bell size={21} strokeWidth={tab === "inbox" ? 2.1 : 1.7} />
            {openQuestions.length > 0 && <span className="badge-pill">{openQuestions.length}</span>}
          </span>
          <span>待办</span>
        </button>
        <button type="button" className={`tab-btn ${tab === "status" ? "active" : ""}`} onClick={() => setTab("status")}>
          <span className="tab-icon-wrap">
            <Gauge size={21} strokeWidth={tab === "status" ? 2.1 : 1.7} />
          </span>
          <span>概览</span>
        </button>
      </nav>

      {newChatPreset && transport && (
        <NewChatModal
          transport={transport}
          agents={agents}
          nodes={nodes}
          hubInfo={hubInfo}
          avatarUrls={avatarUrls}
          fallbackHost={pairing.host}
          initialNode={newChatPreset.node}
          initialCwd={newChatPreset.cwd}
          onClose={() => setNewChatPreset(null)}
          onCreated={(created) => {
            setAgents((prev) => [created, ...prev.filter((a) => a.id !== created.id)]);
            setNewChatPreset(null);
            openSessionRoot(created.id);
          }}
        />
      )}
    </div>
  );
}
