// Run after npm run build. This isolated browser talks only to the local test fixture.
import test from "node:test";
import assert from "node:assert/strict";
import {createServer} from "node:http";
import {readFileSync} from "node:fs";
import {extname} from "node:path";
import {chromium} from "playwright-core";

test("installed shell starts offline, preserves draft and drains exactly once", {timeout: 60000}, async t => {
  const agent = {id:"a",name:"PWA Fixture",plugin:"codex",status:"idle",home:"/a",cwd:"/a",profile:{},created_at:new Date().toISOString()};
  const messages = [];
  const errors = [];
  let broken = false;
  let upgrade = false;
  let streams = 0;
  let stream;
  const server = createServer((req,res) => {
    const path = new URL(req.url,"http://localhost").pathname;
    if (path === "/v1/events") {
      stream = res;
      streams++;
      res.writeHead(200,{"Content-Type":"text/event-stream"});
      res.write(": live\n\n");
      return;
    }
    if (path === "/v1/agents/a/messages") {
      let body="";
      req.on("data",chunk => body+=chunk);
      req.on("end",() => { messages.push(JSON.parse(body)); res.end("{}"); });
      return;
    }
    if (upgrade && path === "/v1/agents/a/transcript") {
      const event = (seq, type, data={}) => stream.write("data: "+ JSON.stringify({
        seq, type:"agent."+type, ts:agent.created_at, data:{id:"a",message_id:"m",...data},
      })+"\n\n");
      event(2,"input",{text:"incoming"});
      event(3,"turn_started");
      event(5,"output",{text:"world"});
      event(4,"output",{text:"hello "});
      event(5,"output",{text:"world"});
      setTimeout(() => res.end(JSON.stringify({
        agent,delivery:{state:"turn"},last_seq:1,turns:[],
      })),180);
      return;
    }
    if (path.startsWith("/v1/")) {
      const data = {
        "/v1/agents":{agents:[agent]}, "/v1/info":{version:"test",plugins:[],machine:{hostname:"test",os:"windows"}},
        "/v1/agents/a/transcript":{agent,delivery:{state:"turn"},capabilities:{steer:true},turns:[],last_seq:1},
        "/v1/questions":{items:[]}, "/v1/nodes":{nodes:[]}, "/v1/quota":{accounts:[]},
      };
      res.end(JSON.stringify(data[path] ?? {}));
      return;
    }
    try {
      if (path.includes("..")) throw Error();
      const file = path === "/" ? "/index.html" : path;
      const type = {".html":"text/html",".js":"application/javascript",".css":"text/css",".svg":"image/svg+xml",".png":"image/png",".webmanifest":"application/manifest+json"}[extname(file)];
      res.setHeader("Content-Type",type ?? "application/octet-stream");
      res.setHeader("Cache-Control","no-store");
      let content = readFileSync("dist"+file);
      if (upgrade && file==="/sw.js") content = content.toString().replace('const BUILD = "', 'const BUILD = "upgrade');
      if (broken && file==="/sw.js") content = content.toString().replace('const BUILD = "', 'const BUILD = "broken');
      if (broken && file.endsWith(".css")) content = "truncated";
      res.end(content);
    } catch { res.writeHead(404); res.end(); }
  });
  await new Promise(resolve => server.listen(0,"127.0.0.1",resolve));
  t.after(() => {server.closeAllConnections();server.close()});
  const url = "http://127.0.0.1:"+server.address().port;
  const browser = await chromium.launch({channel:process.env.CHROME_CHANNEL ?? "chrome", headless:true});
  t.after(() => browser.close());
  const context = await browser.newContext({viewport:{width:390,height:844},isMobile:true,hasTouch:true});
  const page = await context.newPage();
  page.setDefaultTimeout(7000);
  page.on("pageerror",err => {errors.push(err.message);console.error(err.message)});
  await page.goto(url);
  await page.getByText("HTTPS 直连（备选）").click();
  await page.getByPlaceholder("https://desktop.tailnet.ts.net").fill(url);
  await page.getByPlaceholder("cad_...").fill("fixture");
  await page.getByText("连接中心",{exact:true}).click();
  await page.waitForFunction(() => navigator.serviceWorker.controller !== null);
  await page.goto(url+"/#session?id=a");
  const box = page.locator(".composer-textarea");
  await box.fill("first draft");
  await page.locator('input[type=file]').setInputFiles({name:"sample.txt",mimeType:"text/plain",buffer:Buffer.from("hello")});
  await page.getByText("sample.txt").waitFor();
  await page.getByText("PWA Fixture",{exact:true}).first().waitFor();
  await page.waitForFunction(()=>!document.querySelector(".status-banner"));
  await page.waitForTimeout(200);
  assert.equal(streams,1);
  broken = true;
  await page.evaluate(async () => {
    const reg = await navigator.serviceWorker.ready;
    await reg.update();
    const worker = reg.installing;
    if (worker) await new Promise(resolve => worker.onstatechange = () => {
      if (["redundant","installed"].includes(worker.state)) resolve();
    });
    if (reg.waiting) throw Error("incomplete worker installed");
  });
  await context.setOffline(true);
  await page.reload({waitUntil:"domcontentloaded"});
  assert.equal(await box.inputValue(),"first draft");
  await page.locator(".composer-send-btn").click();
  await page.getByText(/联网后自动发送/).waitFor();
  await box.fill("new edit");
  await page.waitForTimeout(150);
  await page.reload({waitUntil:"domcontentloaded"});
  assert.equal(await box.inputValue(),"new edit");
  assert.equal(messages.length,0);
  await context.setOffline(false);
  await page.locator(".outbox-row").waitFor({state:"detached"});
  assert.equal(messages.length,1);
  assert.ok(messages[0].client_message_id);
  assert.equal(messages[0].text,"first draft");
  assert.equal(messages[0].attachments[0].data,"aGVsbG8=");
  assert.equal(messages[0].attachments[0].name,"sample.txt");
  assert.equal(await box.inputValue(),"new edit");
  assert.equal(messages[0].steer,undefined);
  for (const mode of ["auto","queue","now"]) {
    await box.fill(mode);
    await page.getByLabel("发送方式").selectOption(mode);
    await page.locator(".composer-send-btn").click();
    await page.waitForFunction(()=>!document.querySelector(".composer-textarea").value && !document.querySelector(".outbox-row"));
  }
  assert.equal(messages[1].steer,true);
  assert.equal(messages[2].steer,undefined);
  assert.equal(messages[2].now,undefined);
  assert.equal(messages[3].now,true);
  await box.fill("after upgrade");
  broken = false;
  upgrade = true;
  await page.evaluate(async()=>{await (await navigator.serviceWorker.ready).update()});
  await page.locator(".update-prompt").waitFor();
  await Promise.all([page.waitForEvent("domcontentloaded"),page.locator(".update-prompt .accent").click()]);
  assert.equal(await box.inputValue(),"after upgrade");
  await page.getByText("hello world",{exact:true}).waitFor();
  assert.equal(await page.getByText("incoming",{exact:true}).count(),1);
  await page.getByRole("button",{name:"返回",exact:true}).click();
  await page.getByText("草稿",{exact:true}).waitFor();
  await page.locator(".agent-row").filter({hasText:"PWA Fixture"}).click();
  assert.equal(await box.inputValue(),"after upgrade");
  await page.getByRole("button",{name:"返回",exact:true}).click();
  await page.locator(".tab-btn").filter({hasText:"概览"}).click();
  await page.getByRole("button",{name:"忘记",exact:true}).click();
  await page.getByRole("button",{name:"确认忘记",exact:true}).click();
  await page.getByText("HTTPS 直连（备选）").waitFor();
  await page.waitForFunction(async()=>!(await indexedDB.databases()).some(db=>db.name.startsWith("crossagents-mobile-")));
  assert.deepEqual(errors,[]);
});
