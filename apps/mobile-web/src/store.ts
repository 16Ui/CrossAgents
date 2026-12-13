import { read, write, forgetOffline } from "./offline.ts";
import { activeTurnIndex, rememberRead, findTool, mergeOutput } from "../../shared/transcriptSync.ts";
import type {
  Agent,
  Attachment,
  LocalUpload,
  HubEvent,
  HubInfo,
  HumanItem,
  PairingRecord,
  PluginInfo,
  QuotaResponse,
  RemoteNodeInfo,
  SessionRef,
  Transcript,
  TranscriptItem,
  UserProfile,
} from "./types";

const PAIRING_KEY = "crossagents.mobile.pairing.v1";
const SNAPSHOT_KEY = "crossagents.mobile.snapshot.v1";
const AVATARS_KEY = "crossagents.mobile.avatars.v1";
const TRANSCRIPTS_KEY = "crossagents.mobile.transcripts.v1";
const COLLAPSED_KEY = "crossagents.mobile.collapsed.v1";

const MAX_CACHED_AVATARS = 24;
const MAX_CACHED_TRANSCRIPTS = 6;
const MAX_CACHED_TURNS = 35;
const MAX_CACHED_TOOL_OUTPUT = 6000;

export interface CachedSnapshot {
  savedAt: string;
  hubInfo?: HubInfo;
  agents: Agent[];
  questions: HumanItem[];
  nodes: RemoteNodeInfo[];
  quota?: QuotaResponse;
  profile?: UserProfile;
}

interface StoredTranscriptCache {
  order: string[];
  entries: Record<string, Transcript>;
}

export function loadPairing(): PairingRecord | null {
  try {
    const raw = localStorage.getItem(PAIRING_KEY);
    if (!raw) return null;
    return JSON.parse(raw) as PairingRecord;
  } catch {
    return null;
  }
}

export function savePairing(record: PairingRecord): void {
  localStorage.setItem(PAIRING_KEY, JSON.stringify(record));
}

export function cacheScope(pairing: PairingRecord | null) {
  return pairing ? pairing.deviceId + "-" + pairing.pairedAt : undefined;
}

export function clearPairing(): void {
  forgetOffline(cacheScope(loadPairing()));
  localStorage.removeItem(PAIRING_KEY);
  localStorage.removeItem(SNAPSHOT_KEY);
  localStorage.removeItem(AVATARS_KEY);
  localStorage.removeItem(TRANSCRIPTS_KEY);
  localStorage.removeItem(COLLAPSED_KEY);
}

export function loadSnapshot(): CachedSnapshot | null {
  const cached = read<CachedSnapshot>("snapshot");
  if (cached) return cached;
  try {
    const raw = localStorage.getItem(SNAPSHOT_KEY);
    if (!raw) return null;
    return JSON.parse(raw) as CachedSnapshot;
  } catch {
    return null;
  }
}

export function saveSnapshot(snap: CachedSnapshot): void {
  void write({snapshot: snap}).then(ok => { if (ok) localStorage.removeItem(SNAPSHOT_KEY); });
}

export function loadAvatarCache(): Record<string, string> {
  const cached = read<Record<string,string>>("avatars");
  if (cached) return cached;
  try {
    const raw = localStorage.getItem(AVATARS_KEY);
    if (!raw) return {};
    const parsed = JSON.parse(raw) as Record<string, string>;
    return parsed && typeof parsed === "object" ? parsed : {};
  } catch {
    return {};
  }
}

export function saveAvatarCache(avatars: Record<string, string>): void {
  const keys = Object.keys(avatars);
  const trimmed: Record<string, string> = {};
  for (const k of keys.slice(-MAX_CACHED_AVATARS)) {
    trimmed[k] = avatars[k];
  }
  void write({avatars: trimmed}).then(ok => { if (ok) localStorage.removeItem(AVATARS_KEY); });
}

function compactTranscriptForCache(t: Transcript): Transcript {
  const turns = t.turns.slice(-MAX_CACHED_TURNS).map((turn) => ({
    ...turn,
    items: turn.items.map((item) => {
      if (item.type !== "tool_call") return item;
      const out =
        item.output && item.output.length > MAX_CACHED_TOOL_OUTPUT
          ? `${item.output.slice(0, MAX_CACHED_TOOL_OUTPUT)}\n…`
          : item.output;
      const detail = item.detail
        ? {
            ...item.detail,
            output:
              item.detail.output && item.detail.output.length > MAX_CACHED_TOOL_OUTPUT
                ? `${item.detail.output.slice(0, MAX_CACHED_TOOL_OUTPUT)}\n…`
                : item.detail.output,
            result:
              item.detail.result && item.detail.result.length > MAX_CACHED_TOOL_OUTPUT
                ? `${item.detail.result.slice(0, MAX_CACHED_TOOL_OUTPUT)}\n…`
                : item.detail.result,
          }
        : undefined;
      return { ...item, output: out, detail };
    }),
  }));
  return { ...t, turns };
}

export function loadTranscriptCache(): Record<string, Transcript> {
  const order = read<string[]>("recent");
  if (order) return Object.fromEntries(order.flatMap(id => {
    const t = read<Transcript>("chat:" + id);
    return t ? [[id,t]] : [];
  }));
  try {
    const raw = localStorage.getItem(TRANSCRIPTS_KEY);
    if (!raw) return {};
    const parsed = JSON.parse(raw) as StoredTranscriptCache;
    return parsed?.entries && typeof parsed.entries === "object" ? parsed.entries : {};
  } catch {
    return {};
  }
}

export function saveTranscriptCacheEntry(transcript: Transcript): void {
  const id = transcript.agent.id;
  const previous = read<string[]>("recent");
  const legacy = previous ? {} : loadTranscriptCache();
  const ids = [id, ...(previous ?? Object.keys(legacy)).filter(k => k !== id)];
  const recent = ids.slice(0, MAX_CACHED_TRANSCRIPTS);
  const updates: Record<string, unknown> = {recent};
  for (const key of ids.slice(MAX_CACHED_TRANSCRIPTS)) updates["chat:" + key] = undefined;
  for (const key of recent) if (legacy[key]) updates["chat:" + key] = legacy[key];
  updates["chat:" + id] = compactTranscriptForCache(transcript);
  void write(updates).then(ok => { if (ok) localStorage.removeItem(TRANSCRIPTS_KEY); });
}

export function loadCollapsed(): Set<string> {
  try {
    const raw = localStorage.getItem(COLLAPSED_KEY);
    if (!raw) return new Set();
    const parsed = JSON.parse(raw);
    return Array.isArray(parsed) ? new Set(parsed.filter((x): x is string => typeof x === "string")) : new Set();
  } catch {
    return new Set();
  }
}

export function saveCollapsed(collapsed: ReadonlySet<string>): void {
  try {
    localStorage.setItem(COLLAPSED_KEY, JSON.stringify([...collapsed]));
  } catch {
    // ignore
  }
}

/** Exact desktop workspace helpers (`apps/gui/src/lib/projectView.ts`). */
export const CHATS_GROUP_KEY = "__chats";

export function homeOf(agent: Agent): string {
  return agent.home || agent.cwd || "";
}

export function wsKey(path: string): string {
  return path.replace(/\\/g, "/").replace(/\/+$/, "").toLowerCase();
}

export function wsName(path: string): string {
  return path.replace(/\\/g, "/").replace(/\/+$/, "").split("/").pop() || path;
}

export function isStandaloneChat(agent: Agent): boolean {
  const home = homeOf(agent);
  if (!home) return true;
  const parts = home.replace(/\\/g, "/").replace(/\/+$/, "").split("/");
  const [dotHome, chats, last] = parts.slice(-3);
  return (
    chats === "chats" &&
    (dotHome === ".crossagents" ||
      last === agent.id ||
      (last ?? "").toLowerCase() === agent.name.toLowerCase())
  );
}

export function agentMachineKey(agent: { node?: string | null }): string {
  const n = (agent.node ?? "").trim();
  return !n || n.toLowerCase() === "local" || n === "centre" ? "local" : n;
}

/** Apply the same metadata changes to the sidebar, the first list response and open chats. */
export function applyAgentEvent(agents: Agent[], event: HubEvent): Agent[] {
  const data = event.data ?? {};
  const agent = data.agent as Agent | undefined;
  if (event.type === "agent.removed") return agents.filter(a => a.id !== data.id);
  if ((event.type === "agent.created" || event.type === "agent.updated") && agent) {
    if (!agents.some(a => a.id === agent.id)) return [agent, ...agents];
    return agents.map(a => a.id === agent.id ? { ...agent, status: a.status } : a);
  }
  return agents.map(a => {
    if (a.id !== data.id) return a;
    if (event.type === "agent.status_changed") return { ...a, status: data.to as Agent["status"] };
    if (event.type === "agent.model_changed") return {
      ...a,
      model: (data.model as string | null) ?? null,
      config: "effort" in data ? { ...a.config, effort: (data.effort as string | null) ?? undefined } : a.config,
    };
    return a;
  });
}

// Requests for open items and full history can overlap. Overlay only the IDs changed
// while each request was pending, preserving unrelated rows in the response.
export type QuestionPatch = HumanItem | { id: string; dismissed: true };

export function mergeQuestions(items: HumanItem[], changes: Iterable<QuestionPatch>) {
  const rows = new Map(items.map(item => [item.id,item]));
  const added: string[] = [];
  for (const change of changes) {
    const old = rows.get(change.id);
    if ("dismissed" in change) {
      if (old) rows.set(change.id, {...old, status:"dismissed"});
    } else {
      if (!old) added.unshift(change.id);
      rows.set(change.id, change);
    }
  }
  return [...added.map(id => rows.get(id)!), ...items.map(item => rows.get(item.id)!)];
}

export function applyTranscriptEvent(current: Transcript, ev: HubEvent): Transcript {
  const data = (ev.data ?? {}) as Record<string, unknown>;
  const targetId = data.id as string | undefined;
  if (targetId && targetId !== current.agent.id) return current;

  const next: Transcript = {
    ...current,
    turns: current.turns.slice(),
    last_seq: Math.max(current.last_seq, ev.seq || 0),
  };

  const writableItems = (idx: number) => {
    const prev = next.turns[idx];
    const items = prev.items.slice();
    next.turns[idx] = { ...prev, items };
    return items;
  };

  const activeIndex = () => activeTurnIndex(next.turns);

  const findToolCall = (id: unknown) => findTool(next.turns, id);

  switch (ev.type) {
    case "agent.updated":
    case "agent.status_changed":
    case "agent.model_changed":
      next.agent = applyAgentEvent([current.agent], ev)[0];
      return next;
    case "agent.delivery_changed":
      if (data.delivery) next.delivery = data.delivery as Transcript["delivery"];
      return next;
    case "agent.input": {
      const messageId = String(data.message_id ?? "");
      if (!messageId) return next;
      const incomingAtts = data.attachments as Attachment[] | undefined;
      const incomingRefs = data.session_refs as SessionRef[] | undefined;
      const existing = next.turns.findIndex((t) => t.message_id === messageId);
      if (existing >= 0) {
        const prev = next.turns[existing];
        next.turns[existing] = {
          ...prev,
          input: String(data.text ?? prev.input),
          attachments: incomingAtts?.length ? incomingAtts : prev.attachments,
          session_refs: incomingRefs?.length ? incomingRefs : prev.session_refs,
          queued_reason: data.queued_reason as string | undefined,
        };
      } else {
        if (next.total_turns !== undefined) next.total_turns++;
        next.turns.push({
          message_id: messageId,
          input: String(data.text ?? ""),
          from: (data.from as Transcript["turns"][number]["from"]) ?? null,
          sent_at: ev.ts,
          started_at: null,
          completed_at: null,
          stop_reason: null,
          items: [],
          attachments: incomingAtts,
          session_refs: incomingRefs?.length ? incomingRefs : undefined,
          notices: data.notices as string[] | undefined,
          queued_reason: data.queued_reason as string | undefined,
          withdrawn: false,
        });
      }
      return next;
    }
    case "agent.input_updated": {
      const idx = next.turns.findIndex((t) => t.message_id === data.message_id);
      if (idx >= 0 && !next.turns[idx].started_at && typeof data.text === "string") {
        next.turns[idx] = { ...next.turns[idx], input: data.text };
      }
      return next;
    }
    case "agent.input_withdrawn": {
      const idx = next.turns.findIndex((t) => t.message_id === data.message_id);
      if (idx >= 0 && !next.turns[idx].started_at) next.turns[idx] = { ...next.turns[idx], withdrawn: true };
      return next;
    }
    case "agent.turn_started": {
      const idx = next.turns.findIndex((t) => t.message_id === data.message_id);
      if (idx >= 0) {
        next.turns[idx] = { ...next.turns[idx], started_at: ev.ts, queued_reason: undefined };
      }
      return next;
    }
    case "agent.output": {
      const idx = activeIndex();
      if (idx < 0) return next;
      const stream = (data.stream === "thought" ? "thought" : "text") as "text" | "thought";
      const text = String(data.text ?? "");
      const items = next.turns[idx].items;
      next.turns[idx] = {
        ...next.turns[idx],
        items: mergeOutput<typeof items[number]>(items, {type:"output", stream, text}),
      };
      return next;
    }
    case "agent.tool_call": {
      const idx = activeIndex();
      if (idx < 0) return next;
      const item: TranscriptItem = {
        type: "tool_call",
        tool_call_id: String(data.tool_call_id ?? ""),
        title: String(data.title ?? "工具调用"),
        kind: (data.kind as string | null) ?? null,
        status: String(data.status ?? "in_progress"),
      };
      const items = writableItems(idx);
      const pos = items.findIndex((x) => x.type === "tool_call" && x.tool_call_id === item.tool_call_id);
      if (pos >= 0) items[pos] = item;
      else items.push(item);
      return next;
    }
    case "agent.tool_call_updated": {
      const loc = findToolCall(data.tool_call_id);
      if (loc) {
        const items = writableItems(loc.turnIdx);
        const cur = items[loc.itemIdx];
        if (cur.type === "tool_call") {
          items[loc.itemIdx] = {
            ...cur,
            title: (data.title as string | null) ?? cur.title,
            status: (data.status as string | null) ?? cur.status,
          };
        }
      }
      return next;
    }
    case "agent.tool_output": {
      const loc = findToolCall(data.tool_call_id);
      if (loc) {
        const items = writableItems(loc.turnIdx);
        const cur = items[loc.itemIdx];
        if (cur.type === "tool_call") {
          items[loc.itemIdx] = {
            ...cur,
            output: (cur.output ?? "") + String(data.text ?? ""),
          };
        }
      }
      return next;
    }
    case "agent.tool_detail": {
      const loc = findToolCall(data.tool_call_id);
      if (loc) {
        const items = writableItems(loc.turnIdx);
        const cur = items[loc.itemIdx];
        if (cur.type === "tool_call") {
          items[loc.itemIdx] = { ...cur, detail: data.detail as TranscriptItem extends { detail?: infer D } ? D : never };
        }
      }
      return next;
    }
    case "agent.permission": {
      const idx = activeIndex();
      if (idx >= 0) {
        writableItems(idx).push({
          type: "permission",
          kind: String(data.kind ?? ""),
          title: String(data.title ?? "权限"),
          decision: String(data.decision ?? ""),
        });
      }
      return next;
    }
    case "agent.steered": {
      const idx = activeIndex();
      if (idx >= 0) {
        writableItems(idx).push({
          type: "steer",
          message_id: String(data.message_id ?? ""),
          text: String(data.text ?? ""),
          attachments: data.attachments as Attachment[] | undefined,
          read: !!next.pending_reads?.includes(String(data.message_id)),
        });
        next.pending_reads = next.pending_reads?.filter(id => id !== data.message_id);
      }
      return next;
    }
    case "agent.steer_read": {
      const msgId = String(data.message_id ?? "");
      if (msgId) {
        for (let ti = next.turns.length - 1; ti >= 0; ti--) {
          const items = next.turns[ti].items;
          for (let ii = items.length - 1; ii >= 0; ii--) {
            const it = items[ii];
            if (it.type === "steer" && it.message_id === msgId) {
              writableItems(ti)[ii] = { ...it, read: true };
              return next;
            }
          }
        }
        next.pending_reads = rememberRead(next.pending_reads, msgId);
      }
      return next;
    }
    case "agent.warning": {
      const idx = activeIndex();
      if (idx >= 0) writableItems(idx).push({ type: "warning", message: String(data.message ?? "") });
      return next;
    }
    case "agent.error": {
      const msg = String(data.message ?? "");
      next.error = msg;
      const idx = activeIndex();
      if (idx >= 0) writableItems(idx).push({ type: "error", message: msg });
      return next;
    }
    case "agent.turn_completed": {
      const idx = next.turns.findIndex((t) => t.message_id === data.message_id);
      if (idx >= 0) {
        next.turns[idx] = {
          ...next.turns[idx],
          completed_at: ev.ts,
          stop_reason: String(data.stop_reason ?? "end_turn"),
        };
      }
      return next;
    }
    default:
      return next;
  }
}

export function relativeTime(iso?: string | null): string {
  if (!iso) return "";
  const ts = Date.parse(iso);
  if (Number.isNaN(ts)) return "";
  const diff = Math.floor((Date.now() - ts) / 1000);
  if (diff < 45) return "刚刚";
  if (diff < 3600) return `${Math.floor(diff / 60)} 分钟前`;
  if (diff < 86400) return `${Math.floor(diff / 3600)} 小时前`;
  const d = new Date(ts);
  return `${d.getMonth() + 1}-${String(d.getDate()).padStart(2, "0")} ${String(d.getHours()).padStart(2, "0")}:${String(d.getMinutes()).padStart(2, "0")}`;
}

export function resetCountdown(iso?: string | null): string | null {
  if (!iso) return null;
  const ts = Date.parse(iso);
  if (Number.isNaN(ts)) return null;
  const diff = Math.floor((ts - Date.now()) / 1000);
  if (diff <= 0) return "即将重置";
  const days = Math.floor(diff / 86400);
  const hours = Math.floor((diff % 86400) / 3600);
  const mins = Math.floor((diff % 3600) / 60);
  if (days > 0) return `${days} 天 ${hours} 小时后重置`;
  if (hours > 0) return `${hours} 小时 ${mins} 分钟后重置`;
  return `${Math.max(1, mins)} 分钟后重置`;
}

export function shortWorkspace(agent: Agent): string {
  const raw = agent.home || agent.cwd || "";
  if (!raw) return "";
  const parts = raw.split(/[\\/]+/).filter(Boolean);
  return parts[parts.length - 1] ?? raw;
}

export function nodeDisplayName(
  nodeId: string | null | undefined,
  nodes: RemoteNodeInfo[],
  hubInfo?: HubInfo,
  fallbackHost?: string,
): string {
  const key = (nodeId ?? "").trim();
  if (!key || key === "local") {
    const local = nodes.find((n) => n.local);
    if (local) return local.hostname ? `${local.hostname}（中心）` : "中心电脑";
    if (hubInfo?.machine?.hostname) return `${hubInfo.machine.hostname}（中心）`;
    return fallbackHost || "中心电脑";
  }
  const found = nodes.find((n) => n.id === key || n.name === key || n.hostname === key);
  return found ? found.name || found.hostname : key;
}

async function compressImageForUpload(file: File, maxDimension = 1600): Promise<LocalUpload> {
  const url = URL.createObjectURL(file);
  const img = new Image();
  try {
    img.src = url;
    await img.decode();
  } finally {
    URL.revokeObjectURL(url);
  }

  let { width, height } = img;
  if (Math.max(width, height) > maxDimension) {
    const scale = maxDimension / Math.max(width, height);
    width = Math.round(width * scale);
    height = Math.round(height * scale);
  }

  const canvas = document.createElement("canvas");
  canvas.width = width;
  canvas.height = height;
  const ctx = canvas.getContext("2d");
  if (!ctx) throw new Error("浏览器不支持画布压缩");
  ctx.drawImage(img, 0, 0, width, height);

  const blob = await new Promise<Blob>((resolve, reject) => {
    canvas.toBlob(data => data ? resolve(data) : reject(new Error("压缩图片失败")), "image/jpeg", 0.82);
  });
  return {name: (file.name || "photo").replace(/\.[^.]+$/, "") + ".jpg", mime: blob.type, blob};
}

export async function prepareFileForUpload(file: File, mime: string) {
  const upload = /^image\/(png|jpeg|webp)$/i.test(mime)
    ? await compressImageForUpload(file)
    : {name: file.name || "attachment", mime, blob: file.slice(0,file.size,mime)};
  return {size: upload.blob.size, upload};
}

export function extractErrorMessage(status: number, body: string): string {
  try {
    const parsed = JSON.parse(body) as { error?: { message?: string } };
    if (parsed.error?.message) return parsed.error.message;
  } catch {
    // ignore
  }
  return body.trim() || `HTTP ${status}`;
}

export function availableEfforts(plugin: PluginInfo | undefined, model: string): string[] {
  if (!plugin) return [];
  if (model && plugin.efforts_by_model?.[model]) {
    return plugin.efforts_by_model[model];
  }
  return plugin.efforts ?? [];
}

/** Reliable clipboard copy with legacy textarea fallback for iOS Safari / standalone PWAs. */
export async function copyText(text: string): Promise<boolean> {
  try {
    if (navigator.clipboard?.writeText) {
      await navigator.clipboard.writeText(text);
      return true;
    }
  } catch {
    // Fall through to execCommand fallback
  }
  try {
    const ta = document.createElement("textarea");
    ta.value = text;
    ta.setAttribute("readonly", "");
    ta.style.position = "fixed";
    ta.style.opacity = "0";
    ta.style.pointerEvents = "none";
    document.body.appendChild(ta);
    ta.focus();
    ta.select();
    const ok = document.execCommand("copy");
    document.body.removeChild(ta);
    return ok;
  } catch {
    return false;
  }
}

let imeComposing = false;
let imeLastEnd = -Infinity;
let imeInstalled = false;

function ensureImeListeners() {
  if (imeInstalled || typeof window === "undefined") return;
  imeInstalled = true;
  window.addEventListener("compositionstart", () => {
    imeComposing = true;
  }, true);
  window.addEventListener("compositionend", () => {
    imeComposing = false;
    imeLastEnd = performance.now();
  }, true);
}

/** Reliable WebKit / iOS Safari IME confirmation guard (mirrors desktop `apps/gui/src/lib/ime.ts`). */
export function isImeEvent(e: { nativeEvent: KeyboardEvent }): boolean {
  ensureImeListeners();
  const ne = e.nativeEvent;
  if (ne.isComposing || imeComposing || ne.keyCode === 229) return true;
  if (ne.key === "Enter" && performance.now() - imeLastEnd < 80) return true;
  return false;
}
