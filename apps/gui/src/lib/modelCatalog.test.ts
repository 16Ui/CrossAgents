import assert from "node:assert/strict";
import test from "node:test";
import { sessionCatalog } from "../../../shared/modelCatalog.ts";

test("model and effort metadata never leak across nodes or logins", () => {
  const plugin = { models: ["a", "b"], efforts_by_model: { a: ["high"] } };
  const agent = { name: "lead", plugin: "codex", node: "mac" };
  const accounts = [
    { node: "local", account: { provider: "codex", id: "work" }, agents: [], models: [{ id: "a", efforts: ["high"] }] },
    { node: "mac", account: { provider: "codex", id: "home" }, agents: [], models: [{ id: "b" }] },
    { node: "mac", account: { provider: "codex", id: "work" }, agents: ["lead"], models: [{ id: "a", efforts: [] }] },
  ];
  for (const login of ["work", undefined]) {
    assert.deepEqual(sessionCatalog(plugin, agent, login, accounts), { models: ["a"], efforts_by_model: { a: [] } });
  }
  assert.deepEqual(sessionCatalog(plugin, agent, "home", accounts), { models: ["b"], efforts_by_model: {} });
  assert.deepEqual(sessionCatalog(plugin, agent, "unknown", accounts)?.efforts_by_model, {});
});
