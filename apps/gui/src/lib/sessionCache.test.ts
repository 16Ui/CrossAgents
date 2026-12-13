import assert from "node:assert/strict";
import test from "node:test";
import type { Event as HubEvent } from "@bindings/Event";
import type { Transcript } from "@bindings/Transcript";
import { SessionCache } from "./sessionCache.ts";

const tick = () => new Promise((done) => setImmediate(done));
const noop = () => {};
const page = (id: string, first = 1, last = first): Transcript => ({
  agent: { id } as Transcript["agent"], last_seq: 10, has_more: first > 1, total_turns: last,
  driver: null, capabilities: null, delivery: { state: "idle", queued: 0 }, switches: [], usage: null,
  turns: Array.from({ length: last - first + 1 }, (_, i) => ({
    input: "test", from: null, sent_at: "now", stop_reason: null,
    message_id: String(first + i), items: [], started_at: "now", completed_at: first + i === last ? null : "done",
  })),
});
const output = (id: string, seq: number) =>
  ({ seq, type: "agent.output", data: { id, stream: "text", text: String(seq) } } as HubEvent);

function harness() {
  const reads: { key: string; limit: number; before?: string; resolve: (t: Transcript) => void; reject: (error: Error) => void }[] = [];
  const cache = new SessionCache((key, limit, before) => new Promise((resolve, reject) => {
    reads.push({ key, limit, before, resolve, reject });
  }));
  return { cache, reads, current: (key = "a") => cache.snapshot(key)?.transcript };
}

test("remote chat and Changes share one read across a rapid switch, then reuse live output", async () => {
  const { cache, reads, current } = harness();
  const chat = cache.subscribe("a", noop);
  assert.equal(reads.length, 0);
  cache.connect("remote");
  const panel = cache.subscribe("a", () => {});
  chat();
  panel();
  cache.push(output("a", 11));
  const close = cache.subscribe("a", noop);
  assert.equal(reads.length, 1);
  assert.equal(reads[0].limit, 12);
  reads[0].resolve(page("a"));
  await tick();
  close();
  cache.push(output("other", 12));
  cache.push(output("a", 13));
  cache.subscribe("a", noop);
  assert.equal(reads.length, 1);
  assert.deepEqual(current()?.turns[0].items, [{ type: "output", stream: "text", text: "1113" }]);
});

test("older pages use the oldest id, preserve the live cursor and cannot duplicate a turn", async () => {
  const { cache, reads, current } = harness();
  cache.connect("remote");
  cache.subscribe("a", noop);
  reads[0].resolve(page("a", 51, 62));
  await tick();
  cache.earlier("a");
  cache.earlier("a");
  assert.equal(reads.length, 2);
  assert.equal(reads[1].before, "51");
  assert.equal(reads[1].limit, 38);
  cache.push(output("a", 11));
  reads[1].resolve({ ...page("a", 13, 51), last_seq: 99 });
  await tick();
  assert.equal(current()?.turns.length, 50);
  assert.equal(current()?.turns[0].message_id, "13");
  assert.equal(current()?.last_seq, 11);
  cache.push(output("a", 12));
  cache.earlier("a");
  assert.equal(reads[2].before, "13");
  assert.equal(reads[2].limit, 50);
  reads[2].resolve(page("a", 1, 12));
  await tick();
  assert.equal(current()?.has_more, false);
  assert.deepEqual(current()?.turns.at(-1)?.items, [{ type: "output", stream: "text", text: "1112" }]);
});

test("disconnect drops idle data and late responses, and local reconnect restores 50 turns", async () => {
  const { cache, reads, current } = harness();
  cache.connect("remote");
  const close = cache.subscribe("b", noop);
  reads[0].resolve(page("b"));
  await tick();
  close();
  cache.subscribe("a", noop);
  cache.connect();
  assert.equal(current("b"), undefined);
  cache.connect("local");
  assert.equal(reads.length, 3);
  assert.equal(reads[2].limit, 50);
  reads[1].resolve(page("old hub"));
  await tick();
  assert.equal(current(), undefined);
  reads[2].resolve(page("a"));
  await tick();
  assert.equal(current()?.agent.id, "a");
});

test("a removed session disappears immediately, even with a reload in flight", async () => {
  const { cache, reads, current } = harness();
  cache.connect("remote");
  const close = cache.subscribe("a", noop);
  reads[0].resolve(page("a"));
  await tick();
  cache.reload("a");
  cache.push({ type: "agent.removed", seq: 12, data: { id: "a" } } as HubEvent);
  reads[1].resolve(page("a"));
  await tick();
  assert.equal(current(), undefined);
  assert.match(cache.snapshot("a")!.error!, /not found/);
  close();
  assert.equal(cache.snapshot("a"), undefined);
});

test("recent history is bounded, excludes aliases and never evicts a visible chat", async () => {
  const cache = new SessionCache(async (key) => page(key === "name" ? "actual-id" : key));
  cache.connect("remote");
  cache.subscribe("open", noop);
  for (const key of ["a", "b", "c", "d", "e", "name"]) {
    const close = cache.subscribe(key, noop);
    await tick();
    close();
  }
  assert.equal(cache.snapshot("name"), undefined);
  assert.equal(cache.snapshot("a"), undefined);
  for (const key of ["open", "b", "c", "d", "e"]) assert.ok(cache.snapshot(key)?.transcript);
});

test("closing a long scrollback keeps the latest remote page and live events", async () => {
  const { cache, reads, current } = harness();
  cache.connect("remote");
  const close = cache.subscribe("a", noop);
  reads[0].resolve(page("a", 1, 100));
  await tick();
  assert.equal(current()?.turns.length, 100);
  close();
  cache.push(output("a", 11));
  cache.subscribe("a", noop);
  assert.equal(current()?.turns.length, 12);
  assert.equal(current()?.turns[0].message_id, "89");
  assert.equal(current()?.has_more, true);
  assert.equal(current()?.last_seq, 11);
  assert.equal(reads.length, 1);
});

test("a stale return revalidates in the background while a failed page can be retried", async (t) => {
  t.mock.timers.enable({ apis: ["Date"], now: 1000 });
  const { cache, reads, current } = harness();
  cache.connect("remote");
  const close = cache.subscribe("a", noop);
  reads[0].resolve(page("a", 51, 62));
  await tick();
  close();
  t.mock.timers.tick(31_000);
  cache.subscribe("a", noop);
  assert.equal(current()?.turns.length, 12);
  cache.earlier("a");
  assert.equal(reads.length, 2);
  reads[1].resolve(page("a", 52, 63));
  await tick();
  assert.equal(reads[2].before, "52");
  reads[2].reject(new Error("timeout"));
  await tick();
  assert.equal(cache.snapshot("a")?.error, "timeout");
  assert.equal(current()?.turns.length, 12);
  cache.earlier("a");
  reads[3].resolve(page("a", 14, 51));
  await tick();
  assert.equal(cache.snapshot("a")?.error, undefined);
  assert.equal(current()?.turns.length, 50);
});
