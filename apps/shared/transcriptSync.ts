// One journal per session. Only the stream itself may advance the global resume cursor.
export class TranscriptSync<T extends { last_seq: number }, E extends { seq: number }> {
  private generation = 0;
  private lostThrough = 0;
  private refresh = false;

  get buffered() { return this.journal.size; }
  takeRefresh() {
    if (this.pending || !this.refresh) return false;
    this.refresh = false;
    return true;
  }
  private pending = false;
  private journal = new Map<number, E>();
  private base?: T;
  private midpoint?: T;
  current?: T;
  private fold: (t: T, e: E) => T;

  constructor(fold: (t: T, e: E) => T, initial?: T) {
    this.fold = fold;
    this.base = this.current = initial;
  }

  isPending(token: number) { return this.pending && token === this.generation; }

  begin() {
    this.pending = true;
    return ++this.generation;
  }

  finish(token: number, snapshot?: T) {
    if (token !== this.generation || !this.pending) return;
    this.pending = false;
    if (!snapshot || snapshot.last_seq < (this.base?.last_seq ?? 0)) {
      this.checkpoint();
      return this.current;
    }
    if (snapshot.last_seq < this.lostThrough) {
      this.refresh = true;
      return this.current;
    }
    this.lostThrough = 0;
    this.refresh = false;
    this.base = snapshot;
    return this.replay();
  }

  // Merge pagination or local metadata into both the checkpoint and the live view.
  patch(update: (value: T) => T) {
    if (this.base) this.base = update(this.base);
    if (this.midpoint) this.midpoint = update(this.midpoint);
    if (this.current) this.current = update(this.current);
    return this.current;
  }

  push(event: E) {
    if (event.seq <= (this.base?.last_seq ?? 0) || this.journal.has(event.seq)) return;
    if (!this.current && !this.pending) return;
    this.journal.set(event.seq, event);
    if (this.journal.size > 1024) {
      this.lostThrough = Math.max(this.lostThrough, ...this.journal.keys());
      this.journal.clear();
      this.refresh = true;
      return;
    }
    if (this.lostThrough) return;
    if (!this.current) return;
    if (event.seq <= this.current.last_seq) return this.replay();
    this.current = this.apply(this.current, event);
    this.checkpoint();
    return this.current;
  }

  private apply(t: T, e: E) {
    if (missingTurn(t, e)) {
      this.lostThrough = Math.max(this.lostThrough, e.seq);
      this.refresh = true;
      return t;
    }
    return this.fold(t, e);
  }

  private replay() {
    if (!this.base) return;
    this.midpoint = undefined;
    let value = this.base;
    for (const e of [...this.journal.values()].sort((a, b) => a.seq - b.seq)) {
      if (e.seq <= this.base.last_seq) this.journal.delete(e.seq);
      else if (!this.lostThrough) value = this.apply(value, e);
    }
    this.current = value;
    this.checkpoint();
    return value;
  }

  // SSE is ordered. Keep a short reorder window, and retain the entire overlap during fetch.
  private checkpoint() {
    if (this.pending || !this.current) return;
    if (this.journal.size >= 256 && this.midpoint) {
      this.base = this.midpoint;
      for (const seq of this.journal.keys()) {
        if (seq <= this.base.last_seq) this.journal.delete(seq);
      }
      this.midpoint = undefined;
    }
    if (!this.midpoint && this.journal.size >= 128) this.midpoint = this.current;
  }
}

/** Same target as Hub Fold.active_items. Queued inputs never receive live output. */
export function activeTurnIndex(turns: readonly { started_at: string | null; completed_at: string | null }[]) {
  let latest = -1;
  for (let i = turns.length - 1; i >= 0; i--) {
    if (!turns[i].started_at) continue;
    if (!turns[i].completed_at) return i;
    if (latest < 0) latest = i;
  }
  return latest;
}

export function rememberRead(ids: string[] | undefined, id: string) {
  return ids?.includes(id) ? ids : [...(ids ?? []), id];
}

type Item = {type: string; tool_call_id?: string};
type Turn = {items: Item[]; started_at: string | null; completed_at: string | null; message_id: string};

export function findTool(turns: readonly {items: Item[]}[], id: unknown) {
  if (typeof id !== "string") return null;
  for (let turnIdx = turns.length - 1; turnIdx >= 0; turnIdx--) {
    const itemIdx = turns[turnIdx].items.findIndex(x => x.type === "tool_call" && x.tool_call_id === id);
    if (itemIdx >= 0) return { turnIdx, itemIdx };
  }
  return null;
}

function missingTurn(value: unknown, event: unknown) {
  const t = value as {turns?:Turn[]; has_more?:boolean; agent?:{id:string}};
  const e = event as {type:string; data?:{id?:string; message_id?:string; tool_call_id?:string}};
  if (!t.has_more || !t.turns || e.data?.id !== t.agent?.id) return false;
  switch (e.type) {
    case "agent.turn_started":
      return !t.turns.some(x => x.message_id === e.data?.message_id);
    case "agent.output": case "agent.steered": case "agent.tool_call":
      return activeTurnIndex(t.turns) < 0;
    case "agent.tool_output": case "agent.tool_detail": case "agent.tool_call_updated":
      return !findTool(t.turns, e.data?.tool_call_id);
    default: return false;
  }
}

export function mergeOutput<T extends {type:string; stream?:string; text?:string}>(items:T[], item:T): T[] {
  const last = items.at(-1);
  if (last?.type !== "output" || last.stream !== item.stream) return [...items, item];
  return [...items.slice(0,-1), {...last, text: (last.text ?? "") + item.text}];
}
