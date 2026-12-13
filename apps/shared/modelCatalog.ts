// Account ids are local to a node. A plugin catalog can contain models from several logins.
type Catalog = {
  models: string[];
  models_pinned?: boolean;
  efforts_by_model: Record<string, string[]>;
};
type Login = {
  node?: string | null;
  account: { provider: string; id: string };
  models?: { id: string; efforts?: string[] | null }[];
  agents: string[];
};
const machine = (node?: string | null) => node?.trim() || "local";

export function sessionCatalog<T extends Catalog>(
  plugin: T | undefined,
  agent: { name: string; plugin: string; node?: string | null },
  account: string | undefined,
  accounts: readonly Login[] = [],
): T | undefined {
  if (!plugin) return;
  const logins = accounts.filter(q => machine(q.node) === machine(agent.node) && q.account.provider === agent.plugin);
  const bound = account ? logins.find(q => q.account.id === account)
    : logins.find(q => q.agents.includes(agent.name)) ?? (logins.length === 1 ? logins[0] : undefined);
  if (!account && !logins.length) return plugin;
  const models = bound?.models ?? [];
  const ids = new Set(models.map(m => m.id));
  return {
    ...plugin,
    models: ids.size && !plugin.models_pinned ? plugin.models.filter(id => ids.has(id)) : plugin.models,
    // A missing entry falls back to plugin-wide levels. [] means no effort flag.
    efforts_by_model: Object.fromEntries(models.flatMap(m => m.efforts ? [[m.id, m.efforts]] : [])),
  };
}
