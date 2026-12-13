import "fake-indexeddb/auto";
import test from "node:test";
import assert from "node:assert/strict";
import { initOffline, read, write, forgetOffline, busy } from "../src/offline.ts";
import { queue, resume, enqueue, change, active } from "../src/outbox.ts";
import { applyTranscriptEvent, saveTranscriptCacheEntry, loadTranscriptCache } from "../src/store.ts";

globalThis.localStorage = { getItem: () => null, removeItem: () => {} };
async function until(fn) {
  for (let n=0; n<100; n++) {
    if (fn()) return;
    await new Promise(r => setTimeout(r, 5));
  }
  assert.fail("condition timed out");
}
const msg = id => ({client_message_id: id, text: id});
const link = request => ({isClosed: () => false, request});

test("draft, attachments, snapshot and recent transcripts survive reload in this pairing only", async () => {
  await initOffline("one");
  await write({"draft:a":{text:"hello", refs:[{agentId:"b"}]}, "files:a":[{upload:{blob:new Blob(["sample"])}}]});
  for (let i=0;i<8;i++) saveTranscriptCacheEntry({agent:{id:String(i)}, turns:[]});
  await until(() => !busy());
  await initOffline("two");
  assert.equal(read("draft:a"), undefined);
  await initOffline("one");
  assert.equal(await read("files:a")[0].upload.blob.text(), "sample");
  assert.equal(read("draft:a").refs[0].agentId,"b");
  assert.deepEqual(Object.keys(loadTranscriptCache()),["2","3","4","5","6","7"]);
  forgetOffline("one");
  await initOffline("one");
  assert.equal(read("draft:a"), undefined);
});

test("offline FIFO, independent agents, ambiguous send and original-id retry", async () => {
  await initOffline("queue");
  await write({"draft:a":{text:"first"}});
  await enqueue("a",msg("first"));
  await enqueue("a",msg("second"));
  await enqueue("b",msg("parallel"));
  await initOffline("queue");
  assert.equal(read("draft:a"),undefined);
  const seen = [];
  const t = link(async (_,path,body) => {
    seen.push(body.client_message_id);
    if (body.text==="first" && seen.filter(x=>x==="first").length===1) throw Error("timeout");
    return {status:200};
  });
  resume(t); resume(t);
  await until(()=> queue().length===2 && queue("a")[0].state==="failed" && !active(queue("a")[0]));
  resume(null);
  await write({"draft:a":{text:"new"}});
  await initOffline("queue");
  resume(t);
  await change(queue("a")[0],true);
  await until(()=>!queue().length);
  assert.deepEqual(seen,["first","parallel","first","second"]);
  assert.equal(read("draft:a").text,"new");
  resume(null);
});

test("recovered in-flight entries require a decision, storage failure cannot start a POST",async()=>{
  await initOffline("crash");
  await write({"send:x":{agent:"a",state:"sending",body:msg("x")}});
  await initOffline("crash");
  let count=0;
  resume(link(async()=>{count++; return {status:200}}));
  await change(queue()[0],false);
  forgetOffline("crash");
  await assert.rejects(enqueue("a",msg("y")));
  assert.equal(count,0);
  resume(null);
});

import {retryDelay, wakeAction} from "../src/lifecycle.ts";
test("wake distinguishes short interruption, reclaimed stream and network switch",()=>{
  assert.equal(wakeAction(100,false,true),"keep");
  assert.equal(wakeAction(5000,false,true),"probe");
  assert.equal(wakeAction(60000,false,true),"reconnect");
  assert.equal(wakeAction(5,true,true),"reconnect");
  assert.equal(wakeAction(5,false,false),"reconnect");
  assert.deepEqual([0,1,4,5,80].map(i=>retryDelay(i,1)),[1000,2000,16000,30000,30000]);
});

test("streaming copies only the affected turn and handles early steer read",()=>{
  const old={message_id:"old",started_at:"1",completed_at:"2",items:[]};
  const last={message_id:"new",started_at:"3",items:[]};
  const t={agent:{id:"a"},turns:[old,last],last_seq:0};
  const event=(seq,type,data={})=>({type:"agent."+type,seq,data:{id:"a",...data}});
  let next=applyTranscriptEvent(t,event(1,"output",{text:"a"}));
  next=applyTranscriptEvent(next,event(2,"output",{text:"b"}));
  next=applyTranscriptEvent(next,event(3,"steer_read",{message_id:"m"}));
  next=applyTranscriptEvent(next,event(4,"steered",{message_id:"m"}));
  const tool=applyTranscriptEvent(next,event(5,"tool_call",{tool_call_id:"x"}));
  const output=applyTranscriptEvent(tool,event(6,"tool_output",{tool_call_id:"x",text:"hi"}));
  assert.equal(output.turns[0],old);
  assert.equal(output.turns[1].items[0].text,"ab");
  assert.equal(output.turns[1].items[1].read,true);
  assert.equal(tool.turns[1].items[2].output,undefined);
  assert.deepEqual(last.items,[]);
});

import {cancelUpload} from "../src/outbox.ts";
import {cacheScope} from "../src/store.ts";
test("direct pairing, cancellation and stale claims cannot replay another copy", async()=>{
  assert.notEqual(cacheScope({deviceId:"direct-client",pairedAt:"a"}),cacheScope({deviceId:"direct-client",pairedAt:"b"}));
  await initOffline("uploads");
  await enqueue("a",msg("file"));
  let started=false;
  resume(link((_,path,body,opts)=>new Promise((resolve,reject)=>{
    started=true;
    opts.signal.addEventListener("abort",()=>reject(Error("cancelled")));
  })));
  await until(()=>started);
  cancelUpload("a");
  await until(()=>queue()[0].state==="failed" && !active(queue()[0]));
  assert.equal(queue()[0].body.client_message_id,"file");
  assert.equal(await write({"send:file":undefined},true,{key:"send:file",state:"waiting"}),false);
  assert.equal(queue()[0].state,"failed");
  resume(null);
  await change(queue()[0],false);
});

import {runInNewContext} from "node:vm";
import {readFileSync} from "node:fs";
test("notification opens its question, agent, or status, even with a separate tab on the same origin", async()=>{
  const handlers = {}, urls = [];
  const self = {
    registration:{scope:"https://test.local/pwa/"},
    addEventListener:(type,cb)=>handlers[type]=cb,
    clients:{
      matchAll:async()=>[{url:"https://test.local/other",focus:()=>assert.fail("wrong tab")}],
      openWindow:url=>urls.push(url),
    },
  };
  runInNewContext(readFileSync("public/sw.js","utf8"),{self,URL});
  for (const data of [{question_id:"a&b",agent_id:"a"},{agent_id:"a/b"},{category:"quota"}]) {
    let pending;
    handlers.notificationclick({notification:{data,close(){}},waitUntil:p=>pending=p});
    await pending;
  }
  assert.deepEqual(urls,["./#inbox?q=a%26b","./#session?id=a%2Fb","./#status"]);
});

import {mergeQuestions} from "../src/store.ts";
test("late inbox snapshot keeps new, answered and dismissed questions plus unrelated history",()=>{
  const items = ["a","b","c"].map(id=>({id,status:"open"}));
  const d = {id:"d",status:"open"};
  const merged = mergeQuestions(items,[d,d,{id:"a",status:"answered"},{id:"b",dismissed:true}]);
  assert.deepEqual(merged,[d,{id:"a",status:"answered"},{id:"b",status:"dismissed"},items[2]]);
  assert.equal(items[1].status,"open");
});
