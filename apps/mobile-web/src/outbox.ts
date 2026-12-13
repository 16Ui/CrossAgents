import { keys, notify, read, write } from "./offline.ts";
import type { HubTransport } from "./transport";
import type { LocalUpload, AttachmentUpload, SessionRefInput } from "./types";
import { extractErrorMessage } from "./store.ts";

export interface Payload {
  text: string;
  attachments?: LocalUpload[];
  session_refs?: SessionRefInput[];
  client_message_id: string;
  steer?: boolean;
  now?: boolean;
}
interface Entry {
  agent: string;
  created: number;
  body: Payload;
  state: "waiting" | "sending" | "failed";
  error?: string;
}
const key = (e: Entry) => "send:" + e.body.client_message_id;
const uploads = new Map<string, AbortController>();
export function cancelUpload(agent: string) {
  uploads.get(agent)?.abort();
}
const running = new Map<string, Entry>();
let link: HubTransport | null = null;
export function queue(agent?: string) {
  return keys("send:").map(k => read<Entry>(k)!).filter(e => !agent || e.agent === agent)
    .sort((a,b) => a.created - b.created);
}
export const progress = new Map<string, { sent: number; total: number }>();
export const active = (e: Entry) => running.get(e.agent)?.body === e.body;

export function resume(transport: HubTransport | null) {
  link = transport;
  if (link) for (const agent of new Set(queue().map(e => e.agent))) void drain(agent);
}

let lastCreated = 0;
export async function enqueue(agent: string, body: Payload) {
  const created = lastCreated = Math.max(Date.now(), lastCreated + 1, (queue(agent).at(-1)?.created ?? 0) + 1);
  const entry: Entry = { agent, body, created, state: "waiting" };
  if (!await write({ [key(entry)]: entry, ["draft:" + agent]: undefined, ["files:" + agent]: undefined }, true))
    throw new Error("无法保存待发消息，请检查浏览器存储空间。草稿已保留");
  notify();
  void drain(agent);
}

export async function change(e: Entry, retry: boolean) {
  if (active(e) || read(key(e)) !== e) return;
  if (!await write({ [key(e)]: retry ? { ...e, state: "waiting", error: undefined } : undefined },
      true, {key:key(e), state:e.state}))
    throw new Error("无法更新待发消息，请检查浏览器存储空间");
  notify();
  void drain(e.agent);
}

async function encodeFiles(files: LocalUpload[], signal: AbortSignal) {
  const encoded: AttachmentUpload[] = [];
  for (const {name,mime,blob} of files) {
    signal.throwIfAborted();
    const data = await new Promise<string>((resolve,reject) => {
      const reader = new FileReader();
      const abort = () => reader.abort();
      signal.addEventListener("abort",abort,{once:true});
      reader.onloadend = () => signal.removeEventListener("abort",abort);
      reader.onabort = () => reject(new Error("上传已取消"));
      reader.onerror = () => reject(new Error("无法读取附件 " + name));
      reader.onload = () => {
        const url = String(reader.result);
        resolve(url.slice(url.indexOf(",")+1));
      };
      reader.readAsDataURL(blob);
    });
    encoded.push({name,mime,data});
  }
  return encoded;
}

// Keep one FIFO per agent. A crash after the claim is ambiguous. Only the user may
// retry that entry, always with the original payload and idempotency key.
async function drain(agent: string) {
  if (running.has(agent)) return;
  const entry = queue(agent)[0];
  const transport = link;
  if (!transport || transport.isClosed() || entry?.state !== "waiting" || entry.error) return;
  running.set(agent, entry);
  const id = key(entry);
  const claim: Entry = { ...entry, state: "sending" };
  let timer: ReturnType<typeof setTimeout> | undefined;
  try {
    if (!await write({ [id]: claim }, true, {key:id, state:"waiting"})) {
      if (read(id) === entry) entry.error = "本机存储不可用，尚未发送";
      return;
    }
    if (link !== transport || transport.isClosed()) {
      await write({ [id]: entry }, true, {key:id,state:"sending"});
      return;
    }
    notify();
    const controller = new AbortController();
    uploads.set(agent, controller);
    const {attachments, ...payload} = entry.body;
    if (attachments?.length) {
      progress.set(agent,{sent:0,total:1});
      notify();
    }
    const body = attachments ? {...payload,attachments:await encodeFiles(attachments,controller.signal)} : payload;
    if (read(id) !== claim) return;
    if (link !== transport || transport.isClosed()) {
      await write({ [id]: entry }, true, {key:id,state:"sending"});
      return;
    }
    const result = await Promise.race([
      transport.request("POST", "/v1/agents/" + encodeURIComponent(agent) + "/messages", body, {
        signal: controller.signal,
        onProgress(sent, total) {
          if (running.get(agent) === entry && entry.body.attachments) {
            progress.set(agent, { sent, total });
            notify();
          }
        },
      }),
      new Promise<never>((_, reject) => {
        timer = setTimeout(() => { controller.abort(); reject(new Error("等待确认超时")); }, 120000);
      }),
    ]);
    if (read(id) !== claim) return;
    if (result.status < 200 || result.status >= 300) throw new Error(extractErrorMessage(result.status, result.body));
    if (!await write({ [id]: undefined }, true, {key:id,state:"sending"})) throw new Error("已发送，本地记录清理失败");
  } catch (err) {
    if (read(id) === claim) {
      const error = err instanceof Error ? err.message : String(err);
      await write({ [id]: { ...claim, state: "failed", error } }, true, {key:id,state:"sending"});
    }
  } finally {
    clearTimeout(timer);
    uploads.delete(agent);
    running.delete(agent);
    progress.delete(agent);
    notify();
    void drain(agent);
  }
}
