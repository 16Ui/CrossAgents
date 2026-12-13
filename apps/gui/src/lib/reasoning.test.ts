import assert from "node:assert/strict";
import { test } from "node:test";
import { cursorFamilies, cursorMode, cursorModeLabel, cursorVariants, cursorVariantsOrdered, cursorWith, isVariantsOnly, modelReasoningOf, reasoningModeOf, reasoningModels, usesVariantReasoning } from "./reasoning.ts";

const models = ["auto", "claude-opus-5-thinking-high", "claude-opus-5-high", "claude-opus-5-medium", "claude-opus-5-thinking-max", "claude-opus-5-thinking-high-fast", "composer-2.5", "composer-2.5-fast"];

test("Cursor mode parsing preserves model version numbers and handles suffix order", () => {
  assert.deepEqual(cursorMode("claude-opus-5-5-thinking-high-fast"), { base: "claude-opus-5-5", effort: "high", thinking: true, fast: true });
  assert.deepEqual(cursorMode("claude-4.6-sonnet-medium-thinking"), { base: "claude-4.6-sonnet", effort: "medium", thinking: true, fast: false });
  assert.equal(cursorMode("composer-2.5").base, "composer-2.5");
  assert.equal(cursorMode("deepseek-v41-flash-1017-none").effort, "none");
});

test("Cursor extra-high suffix is effort xhigh, not part of the base", () => {
  assert.deepEqual(cursorMode("gpt-5.5-extra-high"), { base: "gpt-5.5", effort: "xhigh", thinking: false, fast: false });
  assert.deepEqual(cursorMode("gpt-5.5-extra-high-fast"), { base: "gpt-5.5", effort: "xhigh", thinking: false, fast: true });
  assert.deepEqual(cursorMode("gpt-5.5-high"), { base: "gpt-5.5", effort: "high", thinking: false, fast: false });
  assert.equal(cursorMode("gpt-5.5").base, "gpt-5.5");
});

test("model_variants and hybrid catalogs collapse combinations and keep selected variants without affecting effort_flag providers", () => {
  assert.equal(reasoningModeOf(undefined), "effort_flag");
  assert.equal(usesVariantReasoning("model_variants"), true);
  assert.equal(usesVariantReasoning({ reasoning_mode: "model_variants" }), true);
  assert.equal(usesVariantReasoning("hybrid"), true);
  assert.equal(usesVariantReasoning({ reasoning_mode: "hybrid" }), true);
  assert.equal(usesVariantReasoning("effort_flag"), false);
  assert.equal(usesVariantReasoning(undefined), false);
  assert.equal(isVariantsOnly({ reasoning_mode: "model_variants" }), true);
  assert.equal(isVariantsOnly({ reasoning_mode: "hybrid" }), false);
  assert.equal(isVariantsOnly(undefined), false);
  assert.deepEqual(reasoningModels("model_variants", models, "claude-opus-5-medium"), ["auto", "claude-opus-5-medium", "composer-2.5"]);
  assert.deepEqual(
    reasoningModels(
      { reasoning_mode: "hybrid" },
      ["gemini-4-neon-high", "gemini-4-neon-xhigh", "gemini-4-neon-medium", "gemini-4-neon-low", "gpt-oss-120b-medium"],
      "gemini-4-neon-xhigh",
    ),
    ["gemini-4-neon-xhigh", "gpt-oss-120b-medium"],
  );
  // Signed-out fallback bare models stay untouched.
  assert.deepEqual(reasoningModels("hybrid", ["gemini-3.8-flash", "gemini-3.1-pro"]), ["gemini-3.8-flash", "gemini-3.1-pro"]);
  assert.deepEqual(reasoningModels("effort_flag", models), models);
  assert.deepEqual(reasoningModels(undefined, models), models);
  assert.deepEqual(cursorVariants(models, "composer-2.5"), ["composer-2.5", "composer-2.5-fast"]);
});

test("cursorFamilies groups every variant under its base in first-seen order", () => {
  const more = [...models, "gpt-5.5-extra-high", "gpt-5.5", "gpt-5.5-extra-high-fast", "gpt-5.5-low"];
  assert.deepEqual(cursorFamilies(more), [
    { base: "auto", variants: ["auto"] },
    { base: "claude-opus-5", variants: ["claude-opus-5-thinking-high", "claude-opus-5-high", "claude-opus-5-medium", "claude-opus-5-thinking-max", "claude-opus-5-thinking-high-fast"] },
    { base: "composer-2.5", variants: ["composer-2.5", "composer-2.5-fast"] },
    { base: "gpt-5.5", variants: ["gpt-5.5-extra-high", "gpt-5.5", "gpt-5.5-extra-high-fast", "gpt-5.5-low"] },
  ]);
});

test("cursorModeLabel names effort, then Thinking and Fast, or 默认", () => {
  assert.equal(cursorModeLabel("claude-opus-5-thinking-high-fast"), "高 · Thinking · Fast");
  assert.equal(cursorModeLabel("gpt-5.5-extra-high"), "超高");
  assert.equal(cursorModeLabel("composer-2.5-fast"), "Fast");
  assert.equal(cursorModeLabel("claude-4.6-sonnet-thinking"), "Thinking");
  assert.equal(cursorModeLabel("composer-2.5"), "默认");
});

test("cursorVariantsOrdered sorts by effort, then standard before Thinking, then Fast off before on", () => {
  const more = ["gpt-5.5-extra-high-fast", "gpt-5.5-max", "gpt-5.5-extra-high", "gpt-5.5", "gpt-5.5-low", "gpt-5.5-none", "composer-2.5"];
  assert.deepEqual(cursorVariantsOrdered(more, "gpt-5.5-low"), ["gpt-5.5", "gpt-5.5-none", "gpt-5.5-low", "gpt-5.5-extra-high", "gpt-5.5-extra-high-fast", "gpt-5.5-max"]);
  assert.deepEqual(cursorVariantsOrdered(models, "claude-opus-5-high"), [
    "claude-opus-5-medium", "claude-opus-5-high", "claude-opus-5-thinking-high", "claude-opus-5-thinking-high-fast", "claude-opus-5-thinking-max",
  ]);
  assert.deepEqual(cursorVariantsOrdered(models, "auto"), ["auto"]);
});

test("controls select only offered variants and effort never silently changes Thinking or Fast", () => {
  assert.equal(cursorWith(models, "claude-opus-5-thinking-high", { thinking: false }), "claude-opus-5-high");
  assert.equal(cursorWith(models, "claude-opus-5-medium", { thinking: true }), "claude-opus-5-thinking-high");
  assert.equal(cursorWith(models, "claude-opus-5-thinking-high", { effort: "medium" }), undefined);
  assert.equal(cursorWith(models, "claude-opus-5-thinking-high-fast", { effort: "max" }), undefined);
  assert.equal(cursorWith(models, "claude-opus-5-thinking-high", { fast: true }), "claude-opus-5-thinking-high-fast");
  assert.equal(cursorWith(models, "auto", { effort: "high" }), undefined);
});

test("modelReasoningOf unifies variant siblings and native effort into one popup footer model", () => {
  const agyModels = ["gemini-4-neon-xhigh", "gemini-4-neon-low", "gemini-4-neon-medium", "gemini-4-neon-high", "gemini-3.8-flash"];
  const agyPlugin = {
    reasoning_mode: "hybrid" as const,
    efforts: ["low", "medium", "high"],
    efforts_by_model: { "gemini-4-neon-xhigh": [], "gemini-3.8-flash": ["low", "high"] },
  };
  const agyVariant = modelReasoningOf(agyPlugin, agyModels, "gemini-4-neon-xhigh", "low");
  assert.equal(agyVariant.kind, "variants");
  assert.equal(agyVariant.tag, "超高");
  assert.equal(agyVariant.activeEffort, undefined);
  assert.deepEqual(
    agyVariant.variants.map((v) => [v.model, v.label, v.active]),
    [
      ["gemini-4-neon-low", "低", false],
      ["gemini-4-neon-medium", "中", false],
      ["gemini-4-neon-high", "高", false],
      ["gemini-4-neon-xhigh", "超高", true],
    ],
  );

  // Bare model on a hybrid plugin without sibling variants falls back to native effort.
  const agyBare = modelReasoningOf(agyPlugin, agyModels, "gemini-3.8-flash", "high");
  assert.equal(agyBare.kind, "effort");
  assert.equal(agyBare.activeEffort, "high");
  assert.equal(agyBare.tag, "高");
  assert.deepEqual(agyBare.levels.map((l) => l.value), ["low", "high"]);

  // Bare default variant omits redundant "默认" tag on the chip label while still showing pills.
  const cursorPlugin = { reasoning_mode: "model_variants" as const, efforts: [], efforts_by_model: {} };
  const cursorDefault = modelReasoningOf(cursorPlugin, models, "composer-2.5");
  assert.equal(cursorDefault.kind, "variants");
  assert.equal(cursorDefault.tag, undefined);
  assert.deepEqual(cursorDefault.variants.map((v) => [v.label, v.active]), [["默认", true], ["Fast", false]]);

  // Single-variant model on a variants-only plugin produces no footer.
  assert.deepEqual(modelReasoningOf(cursorPlugin, models, "auto"), { kind: "none" });

  // Native effort_flag plugin ignores stale effort values outside the model's offered list.
  const codexPlugin = { reasoning_mode: "effort_flag" as const, efforts: ["low", "medium", "high"], efforts_by_model: {} };
  const codexStale = modelReasoningOf(codexPlugin, ["gpt-5.4"], "gpt-5.4", "xhigh");
  assert.equal(codexStale.kind, "effort");
  assert.equal(codexStale.activeEffort, "");
  assert.equal(codexStale.tag, undefined);
});
