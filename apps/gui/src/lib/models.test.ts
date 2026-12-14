import assert from "node:assert/strict";
import { test } from "node:test";
import { agentNameFor, chatNameFor, chatTitle, effortLabel, effortLevels, effortOf, groupModels, modelFamily, onlyModels, peekModelLabel, prettyModel, providerLabel, regionLabel, shortModelLabel, switchModels, vendorLabel, vendorRegion, workerModelFor } from "./models.ts";

test("session peek shows configured effort once and preserves the vendor fallback", () => {
  const gpt = "gpt-6.3-astra";
  const gemini = "gemini-4-neon-high";
  assert.equal(peekModelLabel("codex", gpt, { effort: "xhigh" }), "gpt-6.3-astra · xhigh");
  assert.equal(peekModelLabel("gemini", gemini, { effort: "high" }), gemini);
  assert.equal(peekModelLabel("gemini", gemini, { effort: "xhigh" }), gemini + " · xhigh");
  assert.equal(peekModelLabel("codex", gpt, {}), gpt);
  assert.equal(peekModelLabel("codex", null, null), "Codex");
});

test("models fall into their family, whatever gateway prefix they carry", () => {
  const family = (m: string) => modelFamily(m).key;
  assert.equal(family("claude-4.6-opus-1m-context"), "claude");
  assert.equal(family("opus"), "claude");
  assert.equal(family("gpt-6.1-sol"), "openai");
  assert.equal(family("tokenhub_deepseek-v4-flash"), "deepseek");
  assert.equal(family("ext-glm-5.2"), "glm");
  assert.equal(family("tokenhub_kimi-k3"), "kimi");
  assert.equal(family("hy3-preview"), "hunyuan");
  assert.equal(family("hunyuan-2.0-thinking"), "hunyuan");
  assert.equal(family("hy4-preview-ioa"), "hunyuan");
  assert.equal(family("minimax-m3-ioa"), "minimax");
  assert.equal(family("echo"), "other");
  assert.equal(family("mimo-v2.6-pro"), "mimo");
  assert.equal(family("grok-4.2"), "grok");
  assert.equal(family("doubao-seed-1.6"), "doubao");
});

test("groups come in a fixed order, newest model first", () => {
  const groups = groupModels(["echo", "glm-5", "claude-opus-5", "glm-5.3", "claude-4.6-sonnet", "gpt-5.4"]);
  assert.deepEqual(
    groups.map((g) => g.key),
    ["claude", "openai", "glm", "other"],
  );
  assert.deepEqual(groups.find((g) => g.key === "glm")?.models, ["glm-5.3", "glm-5"]);
  const glm = groupModels(["ext-glm-5.2", "glm-5.2", "tokenhub_glm-5.3-flash", "glm-4.7", "glm-5.3-flash"])[0].models;
  assert.deepEqual(glm, ["glm-5.3-flash", "tokenhub_glm-5.3-flash", "glm-5.2", "ext-glm-5.2", "glm-4.7"]);
  const claude = groupModels(["claude-4.8-opus", "claude-opus-5", "claude-sonnet-5.5", "claude-5-sonnet", "claude-4.5-sonnet"])[0].models;
  assert.deepEqual(claude, ["claude-sonnet-5.5", "claude-5-sonnet", "claude-opus-5", "claude-4.8-opus", "claude-4.5-sonnet"]);
});

test("models switch on and off together, and one always stays", () => {
  const all = ["a", "b", "c", "d"];
  assert.deepEqual(switchModels(all, new Set(["a"]), ["c", "b"], true), ["a", "b", "c"]);
  assert.equal(switchModels(all, new Set(["a", "b"]), ["c", "d"], true), null);
  assert.deepEqual(switchModels(all, new Set(["a", "b", "c"]), ["a"], false), ["b", "c"]);
  assert.equal(switchModels(all, new Set(["a"]), ["a"], false), undefined);
  assert.deepEqual(onlyModels(all, ["d", "b"]), ["b", "d"]);
  assert.equal(onlyModels(all, all), null);
  assert.equal(onlyModels(all, []), undefined);
});

test("model ids read like names", () => {
  assert.equal(prettyModel("claude-opus-4-1"), "Opus 4.1");
  assert.equal(prettyModel("claude-sonnet-4-5"), "Sonnet 4.5");
  assert.equal(prettyModel("gpt-5-codex"), "GPT-5 Codex");
  assert.equal(prettyModel("gpt-5-mini"), "GPT-5 Mini");
  assert.equal(prettyModel("opus"), "Opus");
  assert.equal(vendorLabel("codex"), "Codex");
});

test("vendor labels and regions come from plugin/provider metadata with safe fallbacks", () => {
  assert.equal(vendorLabel("qoder", { display_name: "Qoder", region: "international" }), "Qoder");
  assert.equal(vendorLabel("qoder-cn", { display_name: "Qoder CN", region: "china" }), "Qoder CN");
  assert.equal(vendorLabel("codebuddy", { display_name: "CodeBuddy" }), "CodeBuddy");
  assert.equal(vendorLabel("custom-vendor"), "Custom-vendor");
  assert.equal(vendorRegion({ region: "international" }), "international");
  assert.equal(vendorRegion({ region: "china" }), "china");
  assert.equal(vendorRegion({}), undefined);
  assert.equal(vendorRegion(undefined), undefined);
  assert.equal(regionLabel("china"), "中国站");
  assert.equal(regionLabel("international"), "国际站");
  assert.equal(providerLabel("qoder", { display_name: "Qoder", region: "international" }), "Qoder（国际站）");
  assert.equal(providerLabel("qoder-cn", { display_name: "Qoder CN", region: "china" }), "Qoder CN（中国站）");
  assert.equal(providerLabel("claude", { display_name: "Claude" }), "Claude");
  assert.equal(providerLabel("claude"), "Claude");
});

test("workers get the cheap sibling when there is one", () => {
  assert.equal(workerModelFor(["claude-opus-4-1", "claude-sonnet-4-5", "claude-haiku-4-5"], "claude-opus-4-1"), "claude-haiku-4-5");
  assert.equal(workerModelFor(["gpt-5-codex", "gpt-5"], "gpt-5-codex"), "gpt-5-codex");
});

test("a chip writes the model's own name, not the gateway's", () => {
  // Account metadata spells a gateway's model out to its full width; a chip has no room for that.
  assert.equal(shortModelLabel("Tokenhub Deepseek V4.1 Flash"), "DeepSeek V4.1 Flash");
  assert.equal(shortModelLabel("Ext Glm 5.3 Flash"), "GLM 5.3 Flash");
  assert.equal(shortModelLabel("Claude Opus 5.5"), "Claude Opus 5.5");
  assert.equal(shortModelLabel("Tokenhub"), "Tokenhub");
  assert.equal(shortModelLabel("  Tokenhub   Deepseek V4 Pro "), "DeepSeek V4 Pro");
});

test("agent names are valid and free", () => {
  assert.equal(agentNameFor("planner", "claude-opus-4-1", new Set()), "lead-opus-4-1");
  assert.equal(agentNameFor("worker", "gpt-5-codex", new Set(["worker-gpt-5-codex"])), "worker-gpt-5-codex-2");
  assert.match(agentNameFor("planner", "Some Model!", new Set()), /^[a-z][a-z0-9_-]{0,31}$/);
});

test("chats are named after the model and titled by their first line", () => {
  assert.equal(chatNameFor("claude-sonnet-4-5", new Set(["chat-sonnet-4-5"])), "chat-sonnet-4-5-2");
  assert.equal(chatTitle("  修一下登录页\n细节如下……"), "修一下登录页");
  assert.equal(chatTitle("a".repeat(30), 10), "aaaaaaaaa…");
});

test("effort levels come from the plugin, and from an agent's config", () => {
  assert.deepEqual(effortLevels(["minimal", "low", "turbo"]), [
    { value: "minimal", label: "最低" },
    { value: "low", label: "低" },
    { value: "turbo", label: "turbo" },
  ]);
  assert.deepEqual(effortLevels([]), []);
  assert.deepEqual(effortLevels(undefined), []);
  assert.equal(effortLabel("xhigh"), "超高");
  assert.equal(effortLabel("ultra"), "极致");
  assert.equal(effortOf({ effort: "high", account: "a" }), "high");
  assert.equal(effortOf(null), undefined);
  assert.equal(effortOf({ effort: "" }), undefined);
});
