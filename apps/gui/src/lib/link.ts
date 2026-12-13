// 内置打洞 on the 连接 page (docs/MULTI-NODE.md §14): what a pasted pairing code says before it
// is used, how the hub's entrance stands, and what a failed pairing means. Pure: the page
// renders these words, the tests pin them. The desktop backend checks the code again
// (src-tauri/src/remote.rs): this copy only lets the page say what is wrong at once.

import type { LinkStatus } from "@bindings/LinkStatus";
import type { PairStep, TunnelState } from "../bridge";
import type { Tone } from "./connection";

export const CODE_PREFIX = "ca1-";

/** What the page shows under the code box. */
export type CodePreview =
  | { ok: true; host: string; expires: Date; relay: boolean; lan: number; publicAddr?: string }
  | { ok: false; error: string };

function base64url(body: string): string {
  const b64 = body.replace(/-/g, "+").replace(/_/g, "/");
  const padded = b64 + "=".repeat((4 - (b64.length % 4)) % 4);
  const bytes = Uint8Array.from(atob(padded), (c) => c.charCodeAt(0));
  return new TextDecoder().decode(bytes);
}

/** `undefined` for an empty box; else what the code says, or what is wrong with it. */
export function previewCode(code: string, now = new Date()): CodePreview | undefined {
  const text = code.replace(/\s+/g, "");
  if (!text) return undefined;
  if (!text.startsWith(CODE_PREFIX)) return { ok: false, error: `这不是配对码：配对码以 ${CODE_PREFIX} 开头。` };
  let value: { e?: unknown; s?: unknown; h?: unknown; x?: unknown; r?: unknown; a?: unknown; p?: unknown };
  try {
    value = JSON.parse(base64url(text.slice(CODE_PREFIX.length)));
  } catch {
    return { ok: false, error: "配对码不完整或被改动过：请在中心上重新复制一次。" };
  }
  if (typeof value?.e !== "string" || typeof value.s !== "string" || typeof value.x !== "number") {
    return { ok: false, error: "配对码不完整或被改动过：请在中心上重新复制一次。" };
  }
  const expires = new Date(value.x * 1000);
  if (expires.getTime() <= now.getTime()) return { ok: false, error: "这个配对码已经过期：在中心上重新生成一个（30 分钟内有效）。" };
  return {
    ok: true,
    host: typeof value.h === "string" && value.h ? value.h : "中心",
    expires,
    relay: typeof value.r === "string" && !!value.r,
    publicAddr: typeof value.p === "string" ? value.p : undefined,
    lan: Array.isArray(value.a) ? value.a.length : 0,
  };
}

/** "29:05": minutes and seconds left, or "" once it is over. */
export function countdown(until: Date, now = new Date()): string {
  const left = Math.floor((until.getTime() - now.getTime()) / 1000);
  if (left <= 0) return "";
  return `${Math.floor(left / 60)}:${String(left % 60).padStart(2, "0")}`;
}

/** Pairing by code: its three steps, in order, as the person reads them. */
export const CODE_STEPS: readonly { key: PairStep; label: string }[] = [
  { key: "redeem", label: "连接中心，换取设备 token" },
  { key: "forward", label: "在本机起转发" },
  { key: "check", label: "检查设备 token" },
];

export function codeStepIndex(step: PairStep | undefined): number {
  return step ? CODE_STEPS.findIndex((s) => s.key === step) : -1;
}

/** How the hub's entrance stands, for the 中心 side of the page. */
export type EntranceWords = { word: string; tone: Tone; detail: string };

export function entranceWords(status: LinkStatus | undefined): EntranceWords {
  if (!status) return { word: "读取中", tone: "muted", detail: "" };
  switch (status.state) {
    case "off":
      return { word: "未开启", tone: "muted", detail: "默认自动打洞。有公网 IP 时，可在详情中指定 UDP 端口。" };
    case "starting":
      return {
        word: "连接中继中",
        tone: "warn",
        detail: status.proxy
          ? "一直停在这里，多半是代理不通或中继被墙：换个代理后点「重新开启」，或在「详情」里填自建中继。"
          : "国内网络连公共中继常常要代理：一直停在这里，就开系统代理后点「重新开启」，或在「详情」里填自建中继。",
      };
    case "online":
      if (status.public_addr) return { word: "已监听", tone: "ok", detail: `公网地址 ${status.public_addr}，请在客户端查看实际连接线路。` };
      return { word: "在线", tone: "ok", detail: "别的电脑现在可以用配对码连进来。" };
    case "failed":
      return { word: "没有开起来", tone: "danger", detail: status.error ?? "内置打洞没有开起来。" };
  }
}

/** The technical side of the entrance (relay, proxy, endpoint id), for the folded 详情. */
export type LinkDetail = { label: string; value: string; mono?: boolean; title?: string };

export function linkDetails(status: LinkStatus | undefined): LinkDetail[] {
  if (!status) return [];
  const rows: LinkDetail[] = [];
  if (status.public_addr) rows.push({ label: "公网地址", value: status.public_addr, mono: true });
  if (status.bind_port) rows.push({ label: "本机监听", value: `UDP ${status.bind_port}`, mono: true });
  const relay = status.relay ? `${status.custom_relay ? "自建 · " : ""}${hostOf(status.relay)}` : status.custom_relay ? `自建 · ${hostOf(status.custom_relay)}` : "";
  if (relay) rows.push({ label: "中继", value: `${relay}${status.relay_connected ? "" : "（未连上）"}`, mono: true });
  else if (status.state !== "off") rows.push({ label: "中继", value: `n0 的公共中继${status.relay_connected ? "" : "（未连上）"}` });
  rows.push({ label: "代理", value: status.proxy ?? "没有（直连；hub 用系统代理或 HTTPS_PROXY）", mono: !!status.proxy });
  if (status.endpoint)
    rows.push({ label: "节点 id", value: status.endpoint, mono: true, title: "这台中心的 id（公钥）：配对码里带着它，别的电脑凭它找到这里" });
  return rows;
}

function hostOf(url: string | undefined): string {
  if (!url) return "";
  try {
    return new URL(url).host;
  } catch {
    return url;
  }
}

/** Show measured transport only. A direct preference can still end up on a relay. */
export function pathWords(tunnel: TunnelState | undefined): { word: string; title: string } | undefined {
  if (tunnel?.status !== "connected" || !tunnel.path) return undefined;
  const label = { public: "公网直连", direct: "直连", relay: "经中继", ssh: "SSH 隧道" }[tunnel.path];
  const latency = typeof tunnel.rttMs === "number" ? ` · ${tunnel.rttMs} ms` : "";
  const title = tunnel.path === "ssh" ? "通过 SSH 隧道请求中心健康检查的响应时间，每 10 秒更新"
    : `${tunnel.path === "relay" ? "当前由中继转发，打洞成功后会自动直连。" : "数据直接在两台机器间传输。"}显示 QUIC 往返延迟，每 2 秒更新`;
  return { word: label + latency, title };
}

/** Why pairing by code failed, as far as the person can act on it. */
export type CodeFailure = { title: string; next: string };

export function codeFailure(reason: string): CodeFailure {
  const text = reason.toLowerCase();
  if (/过期|已经用过|expired|重启过/.test(reason)) {
    return { title: "配对码不能用了", next: "配对码只能用一次、30 分钟内有效，中心的 hub 重启后也会作废。在中心上重新生成一个，再粘贴过来。" };
  }
  if (/不是 crossagents 的配对码|不完整|被改动|请粘贴/i.test(reason)) {
    return { title: "配对码不对", next: "在中心上点「复制」，把整段配对码（以 ca1- 开头）原样粘贴过来。" };
  }
  if (/没有打洞程序|找不到 crossagents-link/.test(reason)) {
    return { title: "这个安装包缺少打洞程序", next: "用含 crossagents-link 的安装包重新安装；Mac 自己打包时先 cargo build --release -p crossagents-link（见 docs/INSTALL-MAC.md）。也可以先用下面的 SSH 方式连。" };
  }
  if (/无法安全保存 token/.test(reason)) {
    return { title: "这台电脑不能安全保存 token", next: "系统的加密存储不可用，所以没有配对。在有钥匙串（或 Windows 凭据保护）的账户下再试。" };
  }
  if (/找不到中心|no addressing|连不上中心|timed out|超时|unreachable|中继/i.test(text)) {
    return {
      title: "连不上中心",
      next: "确认中心开着、它的 设置 →「连接」里内置打洞显示「在线」。国内网络两边常常都要代理才能连上中继：开系统代理后重试；两台在同一局域网时不经中继也能连。",
    };
  }
  return { title: "配对没有完成", next: "按上面的原因检查；也可以在中心上重新生成配对码再试一次。" };
}
