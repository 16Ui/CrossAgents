import assert from "node:assert/strict";
import test from "node:test";
import { TranscriptSync, activeTurnIndex, rememberRead } from "../../../shared/transcriptSync.ts";
import { applyEvent } from "./sessionEvents.ts";
import { applyAgentEvent, applyTranscriptEvent } from "../../../mobile-web/src/store.ts";

const snapshot = { last_seq: 10, text: "a" };
const fold = (t: typeof snapshot, event: { seq: number }) =>
  ({ last_seq: event.seq, text: t.text + event.seq });

test("overlapping loads, sorted replay and duplicates", () => {
  const sync = new TranscriptSync(fold);
  const old = sync.begin();
  sync.push({ seq: 12 });
  const latest = sync.begin();
  for (const seq of [10, 11, 12]) sync.push({ seq });
  assert.equal(sync.finish(old, snapshot), undefined);
  assert.equal(sync.finish(latest, snapshot)?.text, "a1112");
  sync.push({ seq: 14 });
  assert.equal(sync.push({ seq: 13 })?.text, "a11121314");
  assert.equal(sync.push({ seq: 11 }), undefined);
});

test("reconnect retains all events beyond a delayed snapshot", () => {
  const sync = new TranscriptSync(fold, snapshot);
  const token = sync.begin();
  for (let seq = 11; seq <= 500; seq++) sync.push({ seq });
  const t = sync.finish(token, { last_seq: 498, text: "b" });
  assert.deepEqual(t, { last_seq: 500, text: "b499500" });
});

test("queued turns never steal output, early read receipts are idempotent", () => {
  const queued = { started_at: null, completed_at: null };
  const running = { started_at: "start", completed_at: null };
  assert.equal(activeTurnIndex([queued]), -1);
  assert.equal(activeTurnIndex([running, queued]), 0);
  assert.equal(activeTurnIndex([{ ...running, completed_at: "end" }, queued]), 0);
  assert.deepEqual(rememberRead(rememberRead(undefined, "m"), "m"), ["m"]);
});


for (const [client, reducer] of [["Desktop", applyEvent], ["Mobile", applyTranscriptEvent]] as const) {
  test(client + " replays a delayed transcript with early reads and interleaved output", () => {
    const initial = { agent: { id: "one" }, last_seq: 9, turns: [
      { message_id: "m", started_at: "start", completed_at: null, items: [] },
    ] };
    const event = (seq: number, type: string, text = "") => ({
      seq, type, ts: "now", data: { id: "one", message_id: "s", stream: "text", text },
    });
    const sync = new TranscriptSync(reducer as unknown as (t: typeof initial, e: ReturnType<typeof event>) => typeof initial);
    const first = sync.begin();
    sync.push(event(14, "agent.output", "B"));
    sync.push(event(10, "agent.steer_read"));
    sync.push(event(12, "agent.output", "A"));
    sync.push(event(11, "agent.steered", "next"));
    sync.push(event(12, "agent.output", "A"));
    const t = sync.finish(first, initial)!;
    assert.deepEqual(t.turns[0].items.map((i: {type:string; text:string; read?:boolean}) => [i.type, i.text, i.read]),
      [["steer", "next", true], ["output", "AB", undefined]]);
    assert.deepEqual(initial.turns[0].items, []);
    const reload = sync.begin();
    const snapshot = { ...initial, last_seq: 10, pending_reads: ["s"] };
    assert.deepEqual(sync.finish(reload, snapshot)?.turns, t.turns);
  });
}

test("failed reload preserves the live object and a late event across journal rotation", () => {
  const sync = new TranscriptSync(fold, snapshot);
  for (let seq = 11; seq <= 267; seq++) if (seq !== 265) sync.push({ seq });
  assert.ok(sync.push({ seq: 265 })?.text.endsWith("264265266267"));
  const before = sync.current;
  assert.equal(sync.finish(sync.begin()), before);
});

test("mobile bootstrap replays status updates even before the sidebar has its first row", () => {
  const agents = [{ id: "a", status: "idle" }] as Parameters<typeof applyAgentEvent>[0];
  const next = applyAgentEvent(agents, { seq: 10, ts: "", type: "agent.status_changed", data: { id: "a", to: "running" } });
  assert.equal(next[0].status, "running");
  assert.equal(agents[0].status, "idle");
  assert.deepEqual(applyAgentEvent(next, { seq: 11, ts: "", type: "agent.removed", data: { id: "a" } }), []);
});

test("failed bootstrap is bounded and an overflow requires a covering snapshot", () => {
  const sync = new TranscriptSync(fold);
  sync.finish(sync.begin());
  for (let seq=1; seq<=5000; seq++) sync.push({seq});
  assert.equal(sync.buffered, 0);
  const token=sync.begin();
  for (let seq=1; seq<=5000; seq++) sync.push({seq});
  assert.ok(sync.buffered <= 1024);
  assert.equal(sync.finish(token,snapshot), undefined);
  assert.ok(sync.takeRefresh());
  assert.equal(sync.finish(sync.begin(), {last_seq:5000,text:"ok"})?.text,"ok");
});

for (const reducer of [applyEvent,applyTranscriptEvent]) {
  test(reducer.name+" updates only the newest matching tool and requests an absent active page",()=>{
    const item={type:"tool_call",tool_call_id:"same",title:"old",status:"pending"};
    const turns=["a","b"].map(message_id=>({message_id,items:[item],started_at:"t",completed_at:null as string|null}));
    const t={turns,agent:{id:"one"},last_seq:1,has_more:true};
    const e={seq:2,type:"agent.tool_call_updated",data:{id:"one",tool_call_id:"same",title:"new"}};
    const t0=t, e0=e;
    const sync=new TranscriptSync(reducer as unknown as (t:typeof t0,e:typeof e0)=>typeof t0,t);

    assert.deepEqual(sync.push(e)?.turns.map(x=>x.items[0].title),["old","new"]);
    sync.push({...e,seq:3,type:"agent.turn_started"});
    assert.equal(sync.current?.last_seq,2);
    assert.ok(sync.takeRefresh());
  });
}

test("shared Rust, Swift and TS transcript fixture", async () => {
  const { readFile } = await import("node:fs/promises");
  const fixture = JSON.parse(await readFile(new URL("../../../ios/CrossAgentsTests/tool-reuse.json", import.meta.url), "utf8"));
  for (const reducer of [applyEvent,applyTranscriptEvent]) {
    const result = fixture.events.reduce(reducer,fixture.snapshot);
    assert.deepEqual(result.turns.map((t: {items:{title:string}[]})=>t.items[0].title),fixture.expected);
  }
});
