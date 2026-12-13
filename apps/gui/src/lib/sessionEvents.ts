// Pure live fold. Keep I/O and request generations in SessionCache.
import type { Event as HubEvent } from "@bindings/Event";
import type { Transcript } from "@bindings/Transcript";
import type { TranscriptItem } from "@bindings/TranscriptItem";
import type { TranscriptTurn } from "@bindings/TranscriptTurn";
import { activeTurnIndex, rememberRead, findTool, mergeOutput } from "../../../shared/transcriptSync.ts";
import { turnStat } from "./diff.ts";

/** Returns a new transcript with `event` folded in, or `t` itself if it is unrelated. */
export function applyEvent(t: Transcript, event: HubEvent): Transcript {
  const id = t.agent.id;
  const seq = event.seq;
  const turns = t.turns;
  switch (event.type) {
    case "agent.updated":
      // Profile, model or effort changed: the conversation shows the new card.
      if (event.data.agent.id !== id) return t;
      return { ...t, agent: { ...event.data.agent, status: t.agent.status }, last_seq: seq };
    case "agent.model_changed": {
      // Shown as a note between the turns.
      if (event.data.id !== id) return t;
      const { model, effort, from_model, from_effort } = event.data;
      return { ...t, switches: [...(t.switches ?? []), { at: event.ts, model, effort, from_model, from_effort }], last_seq: seq };
    }
    case "agent.status_changed":
      if (event.data.id !== id) return t;
      return { ...t, agent: { ...t.agent, status: event.data.to }, last_seq: seq };
    case "agent.delivery_changed":
      // What the session does with messages now, from the hub's own inbox (P1-4). activity.ts
      // keeps it for the sidebar; the transcript carries it for this pane.
      if (event.data.id !== id) return t;
      return { ...t, delivery: event.data.delivery, last_seq: seq };
    case "agent.input": {
      if (event.data.id !== id) return t;
      const turn: TranscriptTurn = {
        message_id: event.data.message_id,
        input: event.data.text,
        from: event.data.from ?? null,
        reply_to: event.data.reply_to,
        thread: event.data.thread,
        reply_excerpt: event.data.reply_excerpt,
        sent_at: event.ts,
        started_at: null,
        completed_at: null,
        stop_reason: null,
        items: [],
        ...(event.data.attachments?.length ? { attachments: event.data.attachments } : {}),
        ...(event.data.session_refs?.length ? { session_refs: event.data.session_refs } : {}),
        ...(event.data.notices?.length ? { notices: event.data.notices } : {}),
        ...(event.data.queued_reason ? { queued_reason: event.data.queued_reason } : {}),
      };
      return { ...t, turns: [...turns, turn], last_seq: seq };
    }
    case "agent.input_updated": {
      if (event.data.id !== id) return t;
      const { message_id, text } = event.data;
      return { ...t, turns: turns.map((x) => (x.message_id === message_id && !x.started_at ? { ...x, input: text } : x)), last_seq: seq };
    }
    case "agent.input_withdrawn": {
      if (event.data.id !== id) return t;
      const mid = event.data.message_id;
      // Not deleted: the row stays and says 已撤回, so a message never vanishes from where it was
      // sent (docs/tasks/DELIVERY-AUDIT.md §2, §8 P0-1). One that already started cannot be
      // withdrawn (the hub refuses), but if it is, it stays a started turn.
      return {
        ...t,
        turns: turns.map((x) => (x.message_id === mid && !x.started_at ? { ...x, withdrawn: true } : x)),
        last_seq: seq,
      };
    }
    case "agent.steered": {
      // Handed to the turn running now: it reads this at its next tool boundary. Shown inside
      // that turn, dashed until `agent.steer_read` says the model has it.
      if (event.data.id !== id) return t;
      const { message_id, text, attachments } = event.data;
      const item: TranscriptItem = { type: "steer", message_id, text, read: !!t.pending_reads?.includes(message_id), ...(attachments?.length ? { attachments } : {}) };
      return withActive({ ...t, pending_reads: t.pending_reads?.filter(id => id !== message_id) }, seq, (items) => [...items, item]);
    }
    case "agent.steer_read": {
      if (event.data.id !== id) return t;
      const mid = event.data.message_id;
      const found = turns.some(x => x.items.some(i => i.type === "steer" && i.message_id === mid));
      if (!found) return { ...t, pending_reads: rememberRead(t.pending_reads, mid), last_seq: seq };
      const read = (items: TranscriptItem[]): TranscriptItem[] =>
        items.map((x) => (x.type === "steer" && x.message_id === mid && !x.read ? { ...x, read: true } : x));
      return { ...t, turns: turns.map((x) => ({ ...x, items: read(x.items) })), last_seq: seq };
    }
    case "agent.turn_started": {
      if (event.data.id !== id) return t;
      const mid = event.data.message_id;
      return { ...t, turns: turns.map((x) => (x.message_id === mid ? { ...x, started_at: event.ts } : x)), last_seq: seq };
    }
    case "agent.turn_completed": {
      if (event.data.id !== id) return t;
      const { message_id, stop_reason } = event.data;
      return {
        ...t,
        turns: turns.map((x) => (x.message_id === message_id ? { ...x, completed_at: event.ts, stop_reason } : x)),
        last_seq: seq,
      };
    }
    case "agent.output": {
      if (event.data.id !== id) return t;
      const { stream, text } = event.data;
      return withActive(t, seq, items => mergeOutput<TranscriptItem>(items, {type:"output", stream, text}));
    }
    case "agent.tool_call": {
      if (event.data.id !== id) return t;
      const { tool_call_id, title, kind, status } = event.data;
      return withActive(t, seq, (items) => [...items, { type: "tool_call", tool_call_id, title, kind, status }]);
    }
    case "agent.tool_call_updated": {
      if (event.data.id !== id) return t;
      const { tool_call_id, title, status } = event.data;
      return withCall(t, seq, tool_call_id, item => ({...item, title: title ?? item.title, status: status ?? item.status}));
    }
    case "agent.tool_output": {
      if (event.data.id !== id) return t;
      const { tool_call_id, text } = event.data;
      return withCall(t, seq, tool_call_id, (item) => ({ ...item, output: (item.output ?? "") + text }));
    }
    case "agent.tool_detail": {
      if (event.data.id !== id) return t;
      const { tool_call_id, detail } = event.data;
      return withCall(t, seq, tool_call_id, (item) => ({ ...item, detail }));
    }
    case "agent.turn_diff": {
      if (event.data.id !== id) return t;
      const { message_id, diff, source } = event.data;
      const index = message_id ? t.turns.findIndex((x) => x.message_id === message_id) : activeTurnIndex(t.turns);
      if (index < 0) return { ...t, last_seq: seq };
      const turns = t.turns.slice();
      turns[index] = { ...turns[index], diff: turnStat(diff, source) };
      return { ...t, turns, last_seq: seq };
    }
    case "agent.permission": {
      if (event.data.id !== id) return t;
      const { kind, title, decision } = event.data;
      return withActive(t, seq, (items) => [...items, { type: "permission", kind, title, decision }]);
    }
    case "agent.warning": {
      if (event.data.id !== id) return t;
      const message = event.data.message;
      return withActive(t, seq, (items) => [...items, { type: "warning", message }]);
    }
    case "agent.adopted": {
      if (event.data.id !== id) return t;
      if (!event.data.message_id) return { ...t, last_seq: seq };
      const message = "hub 已重启，这一轮由新的 hub 接管，继续运行";
      return withActive(t, seq, (items) => [...items, { type: "warning", message }]);
    }
    case "agent.exited": {
      // The `agent.error` the hub sends next carries the same message; `error` is set now so
      // that one keeps `exit` (crates/hub/src/transcript.rs does the same).
      if (event.data.id !== id) return t;
      const { cause, code, message } = event.data;
      return { ...t, exit: { cause, code }, error: message, last_seq: seq };
    }
    case "agent.error": {
      if (event.data.id !== id) return t;
      const message = event.data.message;
      const exit = message === t.error ? t.exit : undefined;
      return { ...withActive(t, seq, (items) => [...items, { type: "error", message }]), error: message, exit };
    }
    case "agent.usage": {
      if (event.data.id !== id) return t;
      const { used, size, cost_usd, tokens } = event.data;
      // The breakdown arrives after the turn; keep the last one until then.
      return { ...t, usage: { used, size, cost_usd, tokens, parts: t.usage?.parts }, last_seq: seq };
    }
    case "agent.context": {
      if (event.data.id !== id || !t.usage) return t;
      return { ...t, usage: { ...t.usage, parts: event.data.parts }, last_seq: seq };
    }
    default:
      return t;
  }
}

type ToolCall = Extract<TranscriptItem, { type: "tool_call" }>;

/** Changes one tool call, searching back from the newest turn. */
function withCall(t: Transcript, seq: number, callId: string, change: (item: ToolCall) => ToolCall): Transcript {
  const loc = findTool(t.turns, callId);
  if (loc) {
    const {turnIdx:i, itemIdx:at} = loc;
    const items = t.turns[i].items.slice();
    items[at] = change(items[at] as ToolCall);
    const turns = t.turns.slice();
    turns[i] = { ...turns[i], items };
    return { ...t, turns, last_seq: seq };
  }
  return { ...t, last_seq: seq };
}

/** Changes the items of the running turn, else of the last turn that started. */
function withActive(t: Transcript, seq: number, change: (items: TranscriptItem[]) => TranscriptItem[]): Transcript {
  const index = activeTurnIndex(t.turns);
  if (index < 0) return { ...t, last_seq: seq };
  const turns = t.turns.slice();
  turns[index] = { ...turns[index], items: change(turns[index].items) };
  return { ...t, turns, last_seq: seq };
}
