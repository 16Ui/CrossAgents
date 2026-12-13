// Model and reasoning effort in a conversation's composer: switch either between turns,
// with favorite models hoisted to the top and reasoning effort docked inside the model popup
// (plus Ctrl+Shift+M / Cmd+Shift+M to open the picker from anywhere in the session).

import { sessionCatalog } from "../../shared/modelCatalog";
import { useEffect, useState } from "react";
import type { Agent } from "@bindings/Agent";
import { api, errorText } from "./api";
import { VendorMark } from "./components";
import { accountNodeId, useNodePlugins } from "./nodes";
import { favoriteKey, toggleFavorite, useModelFavorites } from "./lib/modelFavorites";
import { accountOf, effortOf, prettyModel } from "./lib/models";
import { modelDisplay } from "./lib/modelDisplay";
import { cursorMode, modelReasoningOf, reasoningModels, usesVariantReasoning } from "./lib/reasoning";
import { useQuota } from "./views/Quota";
import { ChipMenu, type MenuItem } from "./menu";

export function ModelEffortPicks({ agent }: { agent: Agent }) {
  const plugins = useNodePlugins(agent.node);
  const [error, setError] = useState<string>();
  const [openSignal, setOpenSignal] = useState(0);
  const favorites = useModelFavorites();
  const quota = useQuota();
  const agentNode = accountNodeId(agent);
  const nodeAccounts = (quota.data?.accounts ?? []).filter((a) => accountNodeId(a) === agentNode);
  const account = accountOf(agent);
  const display = (m: string) => modelDisplay(agent.plugin, m, nodeAccounts, account);
  const plugin = plugins.data?.find((p) => p.name === agent.plugin);
  const info = sessionCatalog(plugin, agent, account, nodeAccounts);
  const models = info?.models ?? [];
  const offeredModels = (agent.model && !models.includes(agent.model) ? [agent.model] : []).concat(models);
  const variantPlugin = usesVariantReasoning(info);
  const effort = effortOf(agent.config);
  const reasoning = modelReasoningOf(info, offeredModels, agent.model, effort ?? "");
  const activeEffort = reasoning.kind === "effort" ? reasoning.activeEffort : undefined;
  const label = reasoning.tag;

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if ((e.ctrlKey || e.metaKey) && e.shiftKey && e.key.toLowerCase() === "m") {
        e.preventDefault();
        setOpenSignal((n) => n + 1);
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, []);

  const apply = (model: string | null, next?: string) =>
    api.setModel(agent.id, model, next).then(
      () => setError(undefined),
      (err) => setError(errorText(err)),
    );
  const pickModel = (m: string | null) => {
    const nextLevels = info?.efforts_by_model?.[m ?? ""] ?? info?.efforts ?? [];
    const clearEffort = effort && !nextLevels.includes(effort) ? "" : undefined;
    void apply(m, clearEffort);
  };

  const list = reasoningModels(info, offeredModels, agent.model);
  const toItem = (m: string, prefix = ""): MenuItem => {
    const fkey = favoriteKey(agent.plugin, m, account);
    return {
      kind: "item",
      key: `${prefix}${m}`,
      label: variantPlugin ? prettyModel(cursorMode(m).base) : display(m).label,
      sub: m,
      searchText: display(m).description ?? undefined,
      icon: <VendorMark plugin={info ?? agent.plugin} size={14} />,
      on: agent.model === m,
      starred: favorites.has(fkey),
      onToggleStar: () => toggleFavorite(fkey),
      onPick: () => pickModel(m),
    };
  };
  const favModels = list.filter((m) => favorites.has(favoriteKey(agent.plugin, m, account)));
  const modelItems: MenuItem[] = [
    ...(favModels.length > 0 ? [{ kind: "header", key: "h-fav", label: "常用模型" } satisfies MenuItem, ...favModels.map((m) => toItem(m, "fav/"))] : []),
    ...(favModels.length > 0 ? [{ kind: "header", key: "h-all", label: "全部模型" } satisfies MenuItem] : []),
    ...list.map((m) => toItem(m)),
    { kind: "item", key: "", label: "插件默认", sub: "由 CLI 自己决定", on: !agent.model, onPick: () => pickModel(null) },
  ];

  const effortFooter =
    reasoning.kind === "variants" ? (
      <>
        <span className="menu-footer-label">推理强度</span>
        <div className="effort-pills">
          {reasoning.variants.map((v) => (
            <button
              key={v.model}
              type="button"
              className={`effort-pill ${v.active ? "on" : ""}`}
              title={v.model}
              onClick={() => void apply(v.model, "")}
            >
              {v.label}
            </button>
          ))}
        </div>
      </>
    ) : reasoning.kind === "effort" ? (
      <>
        <span className="menu-footer-label">推理强度</span>
        <div className="effort-pills">
          <button type="button" className={`effort-pill ${!activeEffort ? "on" : ""}`} onClick={() => void apply(agent.model, "")}>
            默认
          </button>
          {reasoning.levels.map((l) => (
            <button
              key={l.value}
              type="button"
              className={`effort-pill ${activeEffort === l.value ? "on" : ""}`}
              onClick={() => void apply(agent.model, l.value)}
            >
              {l.label}
            </button>
          ))}
        </div>
      </>
    ) : undefined;

  const modelLabel = agent.model
    ? variantPlugin
      ? prettyModel(cursorMode(agent.model).base)
      : display(agent.model).label
    : "插件默认";

  return (
    <>
      <ChipMenu
        icon={<VendorMark plugin={info ?? agent.plugin} size={13} />}
        label={label ? `${modelLabel} · ${label}` : modelLabel}
        title={`模型：${agent.model ?? "插件默认"}${label ? ` · 推理 ${label}` : ""} · 下一轮起生效（Ctrl+Shift+M）`}
        items={modelItems}
        searchable
        footer={effortFooter}
        openSignal={openSignal}
        up
      />
      {error && (
        <span className="chip danger" title={error}>
          切换失败
        </span>
      )}
    </>
  );
}
