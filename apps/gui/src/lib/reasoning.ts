import type { PluginInfo } from "@bindings/PluginInfo";
import type { ReasoningMode } from "@bindings/ReasoningMode";
import { effortLabel, effortLevels } from "./models.ts";

/** Metadata describing how a plugin exposes reasoning levels (or bare mode, or absent on older hubs). */
export type ReasoningSource = Pick<PluginInfo, "reasoning_mode"> | ReasoningMode | undefined | null;

/** How this plugin expresses reasoning modes; defaults to `"effort_flag"` when metadata is absent. */
export function reasoningModeOf(source: ReasoningSource): ReasoningMode {
  if (!source) return "effort_flag";
  if (typeof source === "string") return source;
  return source.reasoning_mode ?? "effort_flag";
}

/** Vendors whose CLI encodes reasoning modes/effort in offered model IDs (`"model_variants"` or `"hybrid"`). */
export function usesVariantReasoning(source: ReasoningSource): boolean {
  return reasoningModeOf(source) !== "effort_flag";
}

/** Vendors whose reasoning modes exist exclusively as model ID variants (never an effort flag). */
export function isVariantsOnly(source: ReasoningSource): boolean {
  return reasoningModeOf(source) === "model_variants";
}

/** Cursor and Antigravity encode reasoning modes in model IDs; never manufacture an ID the CLI didn't offer. */
export function cursorMode(model: string) {
  let base = model;
  let fast = false;
  let thinking = false;
  let effort = "";
  let suffix: RegExpMatchArray | null;
  while ((suffix = base.match(/-(extra-high|fast|thinking|minimal|low|medium|high|xhigh|max|none)$/))) {
    const value = suffix[1];
    base = base.slice(0, -suffix[0].length);
    if (value === "fast") fast = true;
    else if (value === "thinking") thinking = true;
    else effort = value === "extra-high" ? "xhigh" : value;
  }
  return { base, fast, thinking, effort };
}

export function cursorVariants(models: readonly string[], model: string) {
  const base = cursorMode(model).base;
  return models.filter((m) => cursorMode(m).base === base);
}

/** One entry per base model in first-seen order, with every offered variant ID of that base. */
export function cursorFamilies(models: readonly string[]): { base: string; variants: string[] }[] {
  const families = new Map<string, string[]>();
  for (const m of models) {
    const base = cursorMode(m).base;
    const list = families.get(base);
    if (list) list.push(m);
    else families.set(base, [m]);
  }
  return [...families].map(([base, variants]) => ({ base, variants }));
}

/** "claude-opus-5-thinking-high-fast" → "高 · Thinking · Fast"; a bare base is "默认". */
export function cursorModeLabel(model: string): string {
  const mode = cursorMode(model);
  const parts = [mode.effort ? effortLabel(mode.effort) : "", mode.thinking ? "Thinking" : "", mode.fast ? "Fast" : ""].filter(Boolean);
  return parts.length ? parts.join(" · ") : "默认";
}

const EFFORT_ORDER = ["none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra"];

/** A base's offered variants for a menu: no effort suffix first, then weakest to strongest; standard before Thinking; Fast off before on. */
export function cursorVariantsOrdered(models: readonly string[], model: string): string[] {
  const rank = (m: string) => {
    const mode = cursorMode(m);
    const e = mode.effort ? EFFORT_ORDER.indexOf(mode.effort) : -1;
    return [mode.effort && e === -1 ? EFFORT_ORDER.length : e, Number(mode.thinking), Number(mode.fast)];
  };
  return cursorVariants(models, model)
    .map((m, i) => ({ m, i, r: rank(m) }))
    .sort((a, b) => a.r[0] - b.r[0] || a.r[1] - b.r[1] || a.r[2] - b.r[2] || a.i - b.i)
    .map((x) => x.m);
}

/** One entry per base model, preserving the selected variant and the CLI's default order. */
export function reasoningModels(source: ReasoningSource, models: readonly string[], selected?: string | null): string[] {
  if (!usesVariantReasoning(source)) return [...models];
  const seen = new Set<string>();
  return models.filter((m) => {
    const base = cursorMode(m).base;
    if (seen.has(base)) return false;
    seen.add(base);
    return true;
  }).map((m) => selected && models.includes(selected) && cursorMode(selected).base === cursorMode(m).base ? selected : m);
}

/** Change one dimension while retaining others where possible; every result is offered. */
export function cursorWith(models: readonly string[], model: string, change: Partial<ReturnType<typeof cursorMode>>): string | undefined {
  const wanted = { ...cursorMode(model), ...change };
  const keys = Object.keys(change) as (keyof typeof wanted)[];
  return cursorVariants(models, model).filter((m) => {
    const mode = cursorMode(m);
    if (change.effort !== undefined && (mode.thinking !== wanted.thinking || mode.fast !== wanted.fast)) return false;
    if (change.fast !== undefined && (mode.thinking !== wanted.thinking || mode.effort !== wanted.effort)) return false;
    return keys.every((k) => mode[k] === wanted[k]);
  })
    .sort((a, b) => {
      const score = (m: string) => {
        const mode = cursorMode(m);
        return Number(mode.thinking !== wanted.thinking) * 4 + Number(mode.fast !== wanted.fast) * 2 + Number(mode.effort !== wanted.effort);
      };
      return score(a) - score(b);
    })[0];
}

export type ModelReasoning =
  | { kind: "none"; tag?: undefined; activeEffort?: undefined }
  | { kind: "variants"; variants: { model: string; label: string; active: boolean }[]; tag?: string; activeEffort?: undefined }
  | { kind: "effort"; levels: { value: string; label: string }[]; activeEffort: string; tag?: string };

/**
 * Unified reasoning controls docked inside a model picker popup (Home and Session composers):
 * variant-encoded models with >1 offered sibling expose those variants as footer pills;
 * otherwise models with native effort levels expose the effort pills (including bare models
 * on `"hybrid"` plugins).
 */
export function modelReasoningOf(
  plugin: Pick<PluginInfo, "reasoning_mode" | "efforts" | "efforts_by_model"> | undefined | null,
  models: readonly string[],
  model: string | null | undefined,
  effort = "",
): ModelReasoning {
  if (!plugin) return { kind: "none" };
  if (model && usesVariantReasoning(plugin)) {
    const ordered = cursorVariantsOrdered(models, model);
    if (ordered.length > 1) {
      const mode = cursorModeLabel(model);
      return {
        kind: "variants",
        variants: ordered.map((v) => ({ model: v, label: cursorModeLabel(v), active: v === model })),
        tag: mode !== "默认" ? mode : undefined,
      };
    }
    if (isVariantsOnly(plugin)) return { kind: "none" };
  }
  const levels = effortLevels(plugin.efforts_by_model?.[model ?? ""] ?? plugin.efforts);
  if (!levels.length) return { kind: "none" };
  const activeEffort = effort && levels.some((l) => l.value === effort) ? effort : "";
  return {
    kind: "effort",
    levels,
    activeEffort,
    tag: activeEffort ? effortLabel(activeEffort) : undefined,
  };
}
