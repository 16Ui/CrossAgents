// Mobile read-only session referencing (`@会话` inline mention popup + bottom-sheet picker + chips).
// Aligned with Desktop (`apps/gui/src/sessionRef.tsx`, `apps/gui/src/mention.tsx`) and Hub
// `/v1/agents/{id}/messages` (`session_refs`).

import { useCallback, useMemo, useState, type KeyboardEvent, type RefObject } from "react";
import { AtSign, Check, Folder, MessageSquare, Search, X } from "lucide-react";
import { AgentAvatar, ModelMark, prettyModel, vendorName } from "../brands";
import { homeOf, isImeEvent, isStandaloneChat, nodeDisplayName, wsName } from "../store";
import type {
  Agent,
  HeldSessionRef,
  HubInfo,
  RemoteNodeInfo,
  SessionRef,
  SessionRefInput,
  SessionRefMode,
} from "../types";

export const MAX_SESSION_REFS = 6;

const MODE_ORDER: readonly SessionRefMode[] = ["summary", "full", "pointer"];

export const SESSION_REF_MODES: Record<SessionRefMode, { short: string; desc: string }> = {
  summary: { short: "摘要", desc: "注入最近核心对话 + 快照路径（点击切换为全文）" },
  full: { short: "全文", desc: "注入更多轮次上下文 + 快照路径（点击切换为仅定位）" },
  pointer: { short: "仅定位", desc: "仅注入会话元信息与 ID，由 Agent 按需查阅（点击切换为摘要）" },
};

export function parseScopedName(name: string): { code: string; word: string; seq: string } | null {
  const m = /^([A-Za-z\u4e00-\u9fff][A-Za-z0-9\u4e00-\u9fff]{0,5})-([A-Za-z]{2,18})-(\d+)$/.exec(name.trim());
  if (!m) return null;
  if (m[1].length === 1 && (m[1] === "w" || m[1] === "r")) return null;
  return { code: m[1], word: m[2], seq: m[3] };
}

export function ScopedNameLabel({ name }: { name: string }) {
  const parsed = parseScopedName(name);
  if (!parsed) return <>{name}</>;
  return (
    <span className="scoped-name">
      <span className="scoped-code">{parsed.code}-</span>
      <span className="scoped-word">{parsed.word}</span>
      <span className="scoped-seq">-{parsed.seq}</span>
    </span>
  );
}

export function projectOfAgent(agent: Agent): string | null {
  if (isStandaloneChat(agent)) return null;
  const raw = homeOf(agent);
  return raw ? wsName(raw) : null;
}

export function sortSessionsForMention(agents: Agent[], excludeId?: string): Agent[] {
  return agents
    .filter((a) => a.id !== excludeId)
    .slice()
    .sort((a, b) => {
      const aArch = a.archived_at ? 1 : 0;
      const bArch = b.archived_at ? 1 : 0;
      if (aArch !== bArch) return aArch - bArch;
      return (b.created_at || "").localeCompare(a.created_at || "") || a.name.localeCompare(b.name);
    });
}

function matchesSessionQuery(
  agent: Agent,
  q: string,
  nodes: RemoteNodeInfo[],
  hubInfo?: HubInfo,
  fallbackHost?: string,
): boolean {
  if (!q) return true;
  const project = projectOfAgent(agent) ?? "独立对话";
  const nodeName = nodeDisplayName(agent.node, nodes, hubInfo, fallbackHost);
  const hay = [
    agent.name,
    agent.profile?.display_name ?? "",
    agent.topic ?? "",
    project,
    agent.model ?? "",
    agent.plugin,
    nodeName,
    agent.archived_at ? "归档 archived" : "活跃 active",
  ]
    .join(" ")
    .toLowerCase();
  return hay.includes(q);
}

/** Composer hook holding read-only referenced sessions attached to the next message. */
export function useSessionRefs(onError?: (why: string | undefined) => void, initial: HeldSessionRef[] = []) {
  const [held, setHeld] = useState<HeldSessionRef[]>(initial);

  const add = useCallback(
    (agent: Agent) => {
      setHeld((prev) => {
        if (prev.some((x) => x.agentId === agent.id)) return prev;
        if (prev.length >= MAX_SESSION_REFS) {
          onError?.(`每条消息最多引用 ${MAX_SESSION_REFS} 个会话`);
          return prev;
        }
        onError?.(undefined);
        return [
          ...prev,
          {
            agentId: agent.id,
            name: agent.name,
            topic: agent.topic,
            project: projectOfAgent(agent),
            archived: Boolean(agent.archived_at),
            mode: "summary",
          },
        ];
      });
    },
    [onError],
  );

  const remove = useCallback((agentId: string) => {
    setHeld((prev) => prev.filter((x) => x.agentId !== agentId));
  }, []);

  const toggle = useCallback(
    (agent: Agent) => {
      setHeld((prev) => {
        if (prev.some((x) => x.agentId === agent.id)) {
          onError?.(undefined);
          return prev.filter((x) => x.agentId !== agent.id);
        }
        if (prev.length >= MAX_SESSION_REFS) {
          onError?.(`每条消息最多引用 ${MAX_SESSION_REFS} 个会话`);
          return prev;
        }
        onError?.(undefined);
        return [
          ...prev,
          {
            agentId: agent.id,
            name: agent.name,
            topic: agent.topic,
            project: projectOfAgent(agent),
            archived: Boolean(agent.archived_at),
            mode: "summary",
          },
        ];
      });
    },
    [onError],
  );

  const cycleMode = useCallback((agentId: string) => {
    setHeld((prev) =>
      prev.map((x) => {
        if (x.agentId !== agentId) return x;
        const idx = MODE_ORDER.indexOf(x.mode);
        const next = MODE_ORDER[(idx + 1) % MODE_ORDER.length];
        return { ...x, mode: next };
      }),
    );
  }, []);

  const clear = useCallback(() => setHeld([]), []);

  const toInputs = useCallback(
    (): SessionRefInput[] => held.map((x) => ({ agent: x.agentId, mode: x.mode })),
    [held],
  );

  return { held, add, remove, toggle, cycleMode, clear, toInputs };
}

const POPUP_LIMIT = 10;

/**
 * Inline `@` session mention trigger for mobile textareas.
 * Works after whitespace or Chinese punctuation/characters (while avoiding email addresses).
 */
export function useSessionAtMention({
  textareaRef,
  setValue,
  agents,
  excludeId,
  heldIds,
  onPickSession,
  onOpenPicker,
  nodes,
  hubInfo,
  fallbackHost,
  avatarUrls,
}: {
  textareaRef: RefObject<HTMLTextAreaElement | null>;
  setValue: (v: string) => void;
  agents: Agent[];
  excludeId?: string;
  heldIds: ReadonlySet<string>;
  onPickSession: (agent: Agent) => void;
  onOpenPicker?: () => void;
  nodes: RemoteNodeInfo[];
  hubInfo?: HubInfo;
  fallbackHost?: string;
  avatarUrls: Record<string, string>;
}) {
  const [at, setAt] = useState<{ start: number; query: string } | null>(null);
  const [cursor, setCursor] = useState(0);

  const sorted = useMemo(() => sortSessionsForMention(agents, excludeId), [agents, excludeId]);

  const sync = useCallback(
    (explicitText?: string, explicitCaret?: number) => {
      const el = textareaRef.current;
      const val = explicitText ?? el?.value ?? "";
      const pos = explicitCaret ?? el?.selectionStart ?? val.length;
      // Match `@query` at start or after non-email-username char (works cleanly after Chinese text too).
      const m = /(^|[^A-Za-z0-9._%+-])@([^\s@]*)$/.exec(val.slice(0, pos));
      if (!m) {
        setAt(null);
        return;
      }
      const query = m[2];
      const start = pos - query.length - 1;
      setAt((prev) => {
        if (!prev || prev.start !== start || prev.query !== query) setCursor(0);
        return { start, query };
      });
    },
    [textareaRef],
  );

  const close = useCallback(() => setAt(null), []);

  const matches = useMemo(() => {
    if (!at) return [];
    const q = at.query.trim().toLowerCase();
    return sorted.filter((a) => matchesSessionQuery(a, q, nodes, hubInfo, fallbackHost));
  }, [at, sorted, nodes, hubInfo, fallbackHost]);

  const shown = matches.slice(0, POPUP_LIMIT);
  const open = Boolean(at) && shown.length > 0;
  const active = shown.length > 0 ? Math.min(cursor, shown.length - 1) : 0;

  const stripAtToken = useCallback(() => {
    const el = textareaRef.current;
    if (!el || !at) return;
    const end = at.start + 1 + at.query.length;
    const before = el.value.slice(0, at.start);
    const after = el.value.slice(end).replace(/^ /, "");
    const next = before && after && !/\s$/.test(before) ? `${before} ${after}` : before + after;
    const caret = before.length;
    setValue(next);
    setAt(null);
    requestAnimationFrame(() => {
      el.focus();
      el.setSelectionRange(caret, caret);
    });
  }, [at, setValue, textareaRef]);

  const pick = useCallback(
    (agent: Agent) => {
      stripAtToken();
      onPickSession(agent);
    },
    [onPickSession, stripAtToken],
  );

  const onKeyDown = useCallback(
    (e: KeyboardEvent<HTMLTextAreaElement>): boolean => {
      if (!open || isImeEvent(e)) return false;
      if (e.key === "Escape") {
        e.preventDefault();
        e.stopPropagation();
        setAt(null);
        return true;
      }
      if (shown.length === 0) return false;
      if (e.key === "ArrowDown") {
        e.preventDefault();
        e.stopPropagation();
        setCursor((c) => (c + 1) % shown.length);
        return true;
      }
      if (e.key === "ArrowUp") {
        e.preventDefault();
        e.stopPropagation();
        setCursor((c) => (c - 1 + shown.length) % shown.length);
        return true;
      }
      if ((e.key === "Enter" && !e.shiftKey && !e.ctrlKey && !e.metaKey) || e.key === "Tab") {
        e.preventDefault();
        e.stopPropagation();
        pick(shown[active]);
        return true;
      }
      return false;
    },
    [active, open, pick, shown],
  );

  const menu = open ? (
    <div className="m-mention-menu" role="listbox" aria-label="引用会话（读取历史）">
      <div className="m-mention-head">
        <span>引用会话（只读历史）</span>
        <button
          type="button"
          className="m-mention-close"
          onMouseDown={(e) => e.preventDefault()}
          onClick={() => setAt(null)}
          aria-label="关闭引用列表"
        >
          <X size={13} />
        </button>
      </div>
      {shown.length === 0 ? (
        <div className="m-mention-empty">没有匹配「{at?.query}」的会话</div>
      ) : (
        <div className="m-mention-list">
          {shown.map((a, i) => {
            const imgUrl = a.profile?.avatar_image ? avatarUrls[a.profile.avatar_image] : undefined;
            const proj = projectOfAgent(a) ?? "独立对话";
            const selected = heldIds.has(a.id);
            return (
              <button
                key={a.id}
                type="button"
                role="option"
                aria-selected={i === active}
                className={`m-mention-item ${i === active ? "active" : ""} ${selected ? "selected" : ""}`}
                onMouseDown={(e) => e.preventDefault()}
                onClick={() => pick(a)}
              >
                <AgentAvatar agent={a} imageUrl={imgUrl} size={26} />
                <span className="m-mention-meta">
                  <span className="m-mention-top">
                    <span className="m-mention-name">
                      <ScopedNameLabel name={a.name} />
                    </span>
                    {a.archived_at && <span className="chip tiny">归档</span>}
                  </span>
                  <span className="m-mention-sub">
                    {a.topic ? `${a.topic} · ` : ""}
                    {proj}
                  </span>
                </span>
                {selected && <Check size={14} className="m-mention-check" />}
              </button>
            );
          })}
        </div>
      )}
      {onOpenPicker && matches.length > POPUP_LIMIT && (
        <button
          type="button"
          className="m-mention-more"
          onMouseDown={(e) => e.preventDefault()}
          onClick={() => {
            stripAtToken();
            onOpenPicker();
          }}
        >
          查看全部 {matches.length} 个会话…
        </button>
      )}
    </div>
  ) : null;

  return { sync, close, onKeyDown, open, menu };
}

/** Held session reference chips rendered above the composer textarea. */
export function HeldSessionRefs({
  refs,
  onRemove,
  onCycleMode,
}: {
  refs: HeldSessionRef[];
  onRemove: (agentId: string) => void;
  onCycleMode: (agentId: string) => void;
}) {
  if (!refs.length) return null;
  return (
    <div className="m-held-sessions" aria-label="已引用的会话">
      {refs.map((r) => {
        const meta = SESSION_REF_MODES[r.mode];
        return (
          <span key={r.agentId} className="m-session-ref-chip">
            <MessageSquare size={12} className="m-session-ref-ico" />
            <span className="m-session-ref-label">
              <ScopedNameLabel name={r.name} />
              {r.topic && <span className="m-session-ref-topic">{r.topic}</span>}
            </span>
            <button
              type="button"
              className="m-session-ref-mode"
              onClick={() => onCycleMode(r.agentId)}
              title={meta.desc}
            >
              {meta.short}
            </button>
            <button
              type="button"
              className="m-session-ref-del"
              onClick={() => onRemove(r.agentId)}
              aria-label={`移除引用 ${r.name}`}
            >
              <X size={12} />
            </button>
          </span>
        );
      })}
    </div>
  );
}

/** Clickable session reference pills rendered on a sent user message turn. */
export function TurnSessionRefs({
  refs,
  onOpenAgent,
}: {
  refs?: SessionRef[];
  onOpenAgent?: (agentId: string) => void;
}) {
  if (!refs?.length) return null;
  return (
    <div className="m-turn-session-refs" aria-label="引用的会话">
      {refs.map((r) => {
        const mode = (r.mode as SessionRefMode | null | undefined) ?? "summary";
        const modeLabel = SESSION_REF_MODES[mode]?.short ?? "摘要";
        return (
          <button
            key={r.agent_id}
            type="button"
            className="m-turn-session-pill"
            onClick={() => onOpenAgent?.(r.agent_id)}
            title={`打开引用会话 ${r.name}${r.project ? `（${r.project}）` : ""}${r.topic ? `：${r.topic}` : ""}`}
          >
            <MessageSquare size={11} className="m-session-ref-ico" />
            <span className="m-turn-session-name">
              <ScopedNameLabel name={r.name} />
            </span>
            {r.topic && <span className="m-turn-session-topic">{r.topic}</span>}
            <span className="m-turn-session-mode">{modeLabel}</span>
          </button>
        );
      })}
    </div>
  );
}

/** Mobile bottom-sheet picker for browsing & multi-selecting sessions to reference. */
export function SessionRefPickerSheet({
  agents,
  excludeId,
  held,
  nodes,
  hubInfo,
  fallbackHost,
  avatarUrls,
  onToggle,
  onCycleMode,
  onRemove,
  onClose,
}: {
  agents: Agent[];
  excludeId?: string;
  held: HeldSessionRef[];
  nodes: RemoteNodeInfo[];
  hubInfo?: HubInfo;
  fallbackHost?: string;
  avatarUrls: Record<string, string>;
  onToggle: (agent: Agent) => void;
  onCycleMode: (agentId: string) => void;
  onRemove: (agentId: string) => void;
  onClose: () => void;
}) {
  const [query, setQuery] = useState("");
  const [tab, setTab] = useState<"all" | "active" | "archived">("all");

  const heldIds = useMemo(() => new Set(held.map((r) => r.agentId)), [held]);
  const sorted = useMemo(() => sortSessionsForMention(agents, excludeId), [agents, excludeId]);

  const counts = useMemo(() => {
    let active = 0;
    let archived = 0;
    for (const a of sorted) {
      if (a.archived_at) archived++;
      else active++;
    }
    return { all: sorted.length, active, archived };
  }, [sorted]);

  const filtered = useMemo(() => {
    const q = query.trim().toLowerCase();
    return sorted.filter((a) => {
      if (tab === "active" && a.archived_at) return false;
      if (tab === "archived" && !a.archived_at) return false;
      return matchesSessionQuery(a, q, nodes, hubInfo, fallbackHost);
    });
  }, [sorted, tab, query, nodes, hubInfo, fallbackHost]);

  return (
    <div className="sheet-backdrop" onClick={onClose}>
      <div className="sheet-panel m-ref-sheet" onClick={(e) => e.stopPropagation()}>
        <div className="sheet-head">
          <div style={{ display: "flex", alignItems: "center", gap: 7 }}>
            <AtSign size={16} style={{ color: "var(--accent)" }} />
            <strong>引用会话（只读上下文）</strong>
            <span className="chip tiny">
              {held.length}/{MAX_SESSION_REFS}
            </span>
          </div>
          <button type="button" className="icon-btn" onClick={onClose} aria-label="关闭">
            <X size={17} />
          </button>
        </div>

        <div className="m-ref-sheet-controls">
          <div className="search-bar">
            <Search size={14} />
            <input
              placeholder="搜索会话名、主题、项目或模型…"
              value={query}
              onChange={(e) => setQuery(e.target.value)}
            />
            {query && (
              <button
                type="button"
                className="icon-btn"
                style={{ width: 24, height: 24 }}
                onClick={() => setQuery("")}
                aria-label="清空搜索"
              >
                <X size={13} />
              </button>
            )}
          </div>

          <div className="segmented">
            <button type="button" className={tab === "all" ? "active" : ""} onClick={() => setTab("all")}>
              全部 ({counts.all})
            </button>
            <button type="button" className={tab === "active" ? "active" : ""} onClick={() => setTab("active")}>
              活跃 ({counts.active})
            </button>
            <button type="button" className={tab === "archived" ? "active" : ""} onClick={() => setTab("archived")}>
              归档 ({counts.archived})
            </button>
          </div>

          {held.length > 0 && (
            <div className="m-ref-sheet-selected">
              <HeldSessionRefs refs={held} onRemove={onRemove} onCycleMode={onCycleMode} />
              <div className="m-ref-mode-hint">点标签上的「摘要 / 全文 / 仅定位」可切换注入深度</div>
            </div>
          )}
        </div>

        <div className="sheet-body m-ref-sheet-list">
          {filtered.length === 0 ? (
            <div className="empty-state" style={{ padding: "28px 16px" }}>
              <h3>{query ? "没有匹配的会话" : "暂无可引用的其他会话"}</h3>
              <p>{query ? "换个关键词试试，或切换筛选分组。" : "创建或打开更多对话后，即可在这里引用其历史上下文。"}</p>
            </div>
          ) : (
            <div className="agent-list">
              {filtered.map((a) => {
                const selected = heldIds.has(a.id);
                const disabled = !selected && held.length >= MAX_SESSION_REFS;
                const imgUrl = a.profile?.avatar_image ? avatarUrls[a.profile.avatar_image] : undefined;
                const proj = projectOfAgent(a) ?? "独立对话";
                const modelLabel = a.model ? prettyModel(a.model) : vendorName(a.plugin);
                return (
                  <button
                    key={a.id}
                    type="button"
                    className={`agent-row m-ref-row ${selected ? "selected" : ""}`}
                    disabled={disabled}
                    onClick={() => onToggle(a)}
                  >
                    <AgentAvatar agent={a} imageUrl={imgUrl} size={34} />
                    <div className="agent-meta">
                      <div className="agent-row-top">
                        <span className="agent-name">
                          <ScopedNameLabel name={a.name} />
                        </span>
                        {a.archived_at && <span className="chip tiny">归档</span>}
                      </div>
                      {a.topic && <div className="agent-topic">{a.topic}</div>}
                      <div className="agent-sub">
                        <span className="agent-model-inline">
                          <ModelMark plugin={a.plugin} model={a.model} size={11} />
                          <span>{modelLabel}</span>
                        </span>
                        <span style={{ opacity: 0.45 }}>·</span>
                        <span className="agent-ws-inline">
                          <Folder size={11} style={{ flex: "none" }} />
                          <span style={{ overflow: "hidden", textOverflow: "ellipsis" }}>{proj}</span>
                        </span>
                      </div>
                    </div>
                    <span className={`m-ref-check-box ${selected ? "checked" : ""}`} aria-hidden="true">
                      {selected && <Check size={13} strokeWidth={2.5} />}
                    </span>
                  </button>
                );
              })}
            </div>
          )}
        </div>

        <div className="m-ref-sheet-foot">
          <button type="button" className="primary-btn" onClick={onClose}>
            {held.length > 0 ? `完成（已引用 ${held.length} 个会话）` : "完成"}
          </button>
        </div>
      </div>
    </div>
  );
}
