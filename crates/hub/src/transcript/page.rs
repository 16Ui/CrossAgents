//! Select bodies by input order, while routing output in execution order.
use std::collections::{HashMap, HashSet};

use crossagents_api_types::TranscriptItem;
use crossagents_core::{AgentId, CoreError, MessageId, Store, store::TranscriptEntry};

use super::Fold;

pub(crate) enum Selection<'a> {
    Page {
        limit: Option<usize>,
        before: Option<MessageId>,
        slim: bool,
    },
    Tool(&'a str),
    Diff(MessageId),
}

#[derive(Default)]
struct Tool {
    turn: usize,
    call: u64,
    output: bool,
    detail: bool,
}

struct Plan {
    rows: Vec<u64>,
    summary: HashSet<u64>,
    details: HashSet<u64>,
    total: usize,
    more: bool,
}

impl Selection<'_> {
    pub(crate) async fn read(
        &self,
        store: &dyn Store,
        agent: AgentId,
        head: u64,
    ) -> Result<Option<(Fold, usize, bool)>, CoreError> {
        let tool = match self {
            Self::Tool(id) => Some(*id),
            _ => None,
        };
        let (limit, before, target) = match self {
            Self::Page { limit, before, .. } => (limit.unwrap_or(usize::MAX), *before, None),
            Self::Diff(msg) => (1, None, Some(*msg)),
            Self::Tool(_) => (1, None, None),
        };
        let window = store
            .transcript_window(agent, head, limit, before, target, tool)
            .await?;
        let mut bounds = None;
        let entries = if let Some((entries, total, more)) = window {
            bounds = Some((total, more));
            entries
        } else if let Some(entries) = store.transcript_index(agent, head, tool).await? {
            entries
        } else {
            return Ok(None);
        };
        let Plan {
            rows,
            summary,
            details,
            total,
            more,
        } = match (self, bounds) {
            (Self::Page { slim, .. }, Some(_)) => Self::Page {
                limit: None,
                before: None,
                slim: *slim,
            }
            .plan(&entries),
            _ => self.plan(&entries),
        };
        let (total, more) = bounds.unwrap_or((total, more));
        let mut fold = Fold::default();
        for chunk in rows.chunks(500) {
            for event in store.events_by_seq(chunk).await? {
                fold.push_selected(&event, summary.contains(&event.seq));
                if details.contains(&event.seq)
                    && let Some(TranscriptItem::ToolCall { has_detail, .. }) =
                        fold.active_items().and_then(|items| items.last_mut())
                {
                    *has_detail = Some(true);
                }
            }
        }
        Ok(Some((fold, total, more)))
    }

    fn plan(&self, entries: &[TranscriptEntry]) -> Plan {
        let inputs: HashMap<_, _> = entries
            .iter()
            .filter(|e| e.kind == "agent.input")
            .filter_map(|e| e.reference.as_deref())
            .enumerate()
            .map(|(i, id)| (id, i))
            .collect();
        let total = inputs.len();
        let (start, end, slim) = match self {
            Self::Page {
                limit,
                before,
                slim,
            } => {
                let end = before.map_or(total, |id| {
                    inputs.get(id.to_string().as_str()).copied().unwrap_or(0)
                });
                (end.saturating_sub(limit.unwrap_or(end)), end, *slim)
            }
            Self::Diff(id) => {
                let index = inputs
                    .get(id.to_string().as_str())
                    .copied()
                    .unwrap_or(total);
                (index, index + 1, false)
            }
            Self::Tool(_) => (0, total, false),
        };
        let mut details = HashSet::new();
        let mut rows = Vec::new();
        let mut summary = HashSet::new();
        let mut tools: HashMap<&str, Tool> = HashMap::new();
        let mut steered = HashMap::new();
        let mut reads = Vec::new();
        let mut current = None;
        let mut latest = None;
        let mut first_usage = None;
        let mut last_usage = None;
        let mut context = None;
        let mut diffs = HashMap::new();
        for event in entries {
            let kind = event.kind.as_str();
            let key = event.reference.as_deref().unwrap_or_default();
            let input = inputs.get(key).copied();
            // Fold uses the running turn, then the newest input that ever started.
            let active = current.or(latest);
            let turn = match kind {
                "agent.input" | "agent.input_updated" | "agent.input_withdrawn" => input,
                "agent.turn_started" => {
                    current = input;
                    latest = latest.max(input);
                    input
                }
                "agent.turn_completed" => {
                    if current == input {
                        current = None;
                    }
                    input
                }
                "agent.turn_diff" => {
                    if let Some(turn) =
                        input.or_else(|| event.reference.is_none().then_some(active).flatten())
                    {
                        diffs.insert(turn, event.seq);
                    }
                    continue;
                }
                "agent.tool_call" => {
                    if let Some(turn) = active {
                        // call_mut searches newest inputs first, then the first call with that id.
                        if tools.get(key).is_none_or(|tool| tool.turn < turn) {
                            if let Some(previous) = tools.get(key)
                                && (previous.output || previous.detail)
                            {
                                details.insert(previous.call);
                            }
                            tools.insert(
                                key,
                                Tool {
                                    turn,
                                    call: event.seq,
                                    ..Tool::default()
                                },
                            );
                        }
                    }
                    active
                }
                "agent.tool_call_updated" | "agent.tool_detail" | "agent.tool_output" => {
                    let Some(tool) = tools.get_mut(key) else {
                        continue;
                    };
                    if slim && kind != "agent.tool_call_updated" {
                        if kind == "agent.tool_output" {
                            tool.output |= event.has_payload;
                        } else {
                            tool.detail = event.has_payload;
                        }
                        continue;
                    }
                    Some(tool.turn)
                }
                "agent.usage" => {
                    first_usage.get_or_insert(event.seq);
                    last_usage = Some(event.seq);
                    continue;
                }
                "agent.context" => {
                    context = Some(event.seq);
                    continue;
                }
                "agent.model_changed" | "agent.exited" => None,
                "agent.steer_read" => {
                    reads.push((event.seq, key));
                    continue;
                }
                "agent.steered" => {
                    steered.insert(key, active);
                    active
                }
                "summary.error" => {
                    summary.insert(event.seq);
                    None
                }
                "agent.error" => {
                    if !active.is_some_and(|i| (start..end).contains(&i)) {
                        summary.insert(event.seq);
                    }
                    None
                }
                "agent.output" | "agent.warning" | "agent.adopted" | "agent.permission" => active,
                _ => continue,
            };
            if matches!(self, Self::Diff(_))
                && !matches!(
                    kind,
                    "agent.input" | "agent.turn_started" | "agent.turn_completed"
                )
            {
                continue;
            }
            if turn.is_none_or(|i| (start..end).contains(&i)) {
                rows.push((event.seq, turn));
            }
        }
        let selected = match self {
            Self::Tool(id) => tools.get(id).map(|t| t.turn..t.turn + 1).unwrap_or(0..0),
            _ => start..end,
        };
        let mut seqs: Vec<_> = rows
            .into_iter()
            .filter(|(_, turn)| turn.is_none_or(|i| selected.contains(&i)))
            .map(|(seq, _)| seq)
            .collect();
        seqs.extend(
            diffs
                .into_iter()
                .filter(|(turn, _)| selected.contains(turn))
                .map(|(_, seq)| seq),
        );
        if matches!(self, Self::Page { .. }) {
            // A read for a steer outside this page is already settled. Only
            // unmatched reads and those belonging to a selected turn are relevant.
            seqs.extend(
                reads
                    .into_iter()
                    .filter_map(|(seq, key)| match steered.get(key) {
                        Some(Some(i)) if !selected.contains(i) => None,
                        _ => Some(seq),
                    }),
            );
            seqs.extend([first_usage, last_usage, context].into_iter().flatten());
        }
        seqs.sort_unstable();
        seqs.dedup();
        details.extend(
            tools
                .into_values()
                .filter(|t| t.output || t.detail)
                .map(|t| t.call),
        );
        Plan {
            rows: seqs,
            summary,
            details,
            total,
            more: start > 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossagents_core::{EventKind::*, OutputStream, StopReason, ToolStatus};
    use crossagents_store_sqlite::SqliteStore;

    #[test]
    fn shared_client_fixture_matches_fold() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../apps/ios/CrossAgentsTests/tool-reuse.json"
        ))
        .unwrap();
        let mut fold = Fold::default();
        for event in fixture["events"].as_array().unwrap() {
            fold.push(&serde_json::from_value(event.clone()).unwrap());
        }
        let titles: Vec<_> = fold
            .turns
            .iter()
            .map(|turn| match &turn.items[0] {
                TranscriptItem::ToolCall { title, .. } => title,
                _ => panic!("expected a tool call"),
            })
            .collect();
        assert_eq!(serde_json::json!(titles), fixture["expected"]);
    }

    #[tokio::test]
    async fn history_window_scales_to_100k() {
        use crossagents_store_sqlite::sqlx;
        use std::time::Instant;
        let agent = AgentId::new();
        for projected in [false, true] {
            let store = SqliteStore::open_in_memory().await.unwrap();
            if !projected {
                sqlx::query("DROP TRIGGER history_append")
                    .execute(store.pool())
                    .await
                    .unwrap();
            }
            let mut written = 0;
            for head in [1000_u64, 10000, 100000] {
                let timer = Instant::now();
                sqlx::query("WITH RECURSIVE nums(i) AS (SELECT ?1 UNION ALL SELECT i+1 FROM nums WHERE i<?2)
                   INSERT INTO events(id,ts,schema,type,data)
                   SELECT printf('00000000-0000-4000-8000-%012d',i),'2026-01-01T00:00:00Z',1,
                   CASE i%4 WHEN 1 THEN 'agent.input' WHEN 2 THEN 'agent.turn_started' WHEN 3 THEN 'agent.output' ELSE 'agent.turn_completed' END,
                   json_object('id',?3,'message_id',printf('00000000-0000-4000-8000-%012d',(i+3)/4),'text','sample','stream','text','queued',json('false'),'stop_reason','end_turn') FROM nums")
                    .bind(written+1).bind(head as i64).bind(agent.to_string()).execute(store.pool()).await.unwrap();
                let write = timer.elapsed();
                let bytes = sqlx::query_scalar::<_, i64>(
                    "SELECT page_count*page_size FROM pragma_page_count,pragma_page_size",
                )
                .fetch_one(store.pool())
                .await
                .unwrap();
                let selection = Selection::Page {
                    limit: Some(12),
                    before: None,
                    slim: true,
                };
                let mut times = vec![];
                let mut count = 0;
                for _ in 0..5 {
                    let timer = Instant::now();
                    let entries = if projected {
                        store
                            .transcript_window(agent, head, 12, None, None, None)
                            .await
                            .unwrap()
                            .unwrap()
                            .0
                    } else {
                        store
                            .transcript_index(agent, head, None)
                            .await
                            .unwrap()
                            .unwrap()
                    };
                    count = entries.len();
                    let plan = selection.plan(&entries);
                    let mut fold = Fold::default();
                    for e in store.events_by_seq(&plan.rows).await.unwrap() {
                        fold.push(&e);
                    }
                    assert_eq!(fold.turns.len(), 12);
                    times.push(timer.elapsed());
                }
                times.sort();
                println!(
                    "projected={projected} head={head} headers={count} median={:?} write={write:?} bytes={bytes}",
                    times[2]
                );
                if projected {
                    assert_eq!(count, 48);
                }
                written = head as i64;
            }
        }
    }

    #[tokio::test]
    async fn indexed_pages_match_full_fold_when_priority_reverses_execution_order() {
        let store = SqliteStore::open_in_memory().await.unwrap();
        let id = AgentId::new();
        let (a, b) = (MessageId::new(), MessageId::new());
        let input = |message_id: MessageId| AgentInput {
            id,
            message_id,
            text: message_id.to_string(),
            queued: true,
            from: None,
            reply_to: None,
            thread: None,
            reply_excerpt: None,
            attachments: vec![],
            session_refs: vec![],
            notices: vec![],
            queued_reason: None,
        };
        let steer = MessageId::new();
        let early = MessageId::new();
        let mut events = vec![];
        for kind in [
            input(a),
            input(b),
            AgentTurnStarted { id, message_id: b },
            AgentSteerRead {
                id,
                message_id: early,
            },
            AgentSteerRead {
                id,
                message_id: steer,
            },
            AgentSteered {
                id,
                message_id: steer,
                text: "read".into(),
                from: None,
                attachments: vec![],
            },
            AgentOutput {
                id,
                stream: OutputStream::Text,
                text: "priority".into(),
            },
            AgentToolCall {
                id,
                tool_call_id: "tool".into(),
                title: "check".into(),
                kind: None,
                status: ToolStatus::Completed,
            },
            AgentTurnCompleted {
                id,
                message_id: b,
                stop_reason: StopReason::EndTurn,
            },
            AgentUsage {
                id,
                used: 1,
                size: 100,
                cost_usd: Some(1.),
                tokens: None,
            },
            AgentContext { id, parts: vec![] },
            AgentTurnStarted { id, message_id: a },
            AgentError {
                id,
                message: "only in earlier input".into(),
            },
            AgentOutput {
                id,
                stream: OutputStream::Text,
                text: "ordinary".into(),
            },
            AgentToolOutput {
                id,
                tool_call_id: "tool".into(),
                text: "late tool output".into(),
            },
            AgentTurnCompleted {
                id,
                message_id: a,
                stop_reason: StopReason::EndTurn,
            },
            AgentTurnDiff {
                id,
                message_id: None,
                diff: "diff --git a/a b/a\n--- a/a\n+++ b/a\n@@ -0,0 +1 @@\n+a\n".into(),
                source: None,
            },
            AgentUsage {
                id,
                used: 2,
                size: 100,
                cost_usd: Some(2.),
                tokens: None,
            },
        ] {
            events.push(store.append_event(kind).await.unwrap());
        }
        let head = store.latest_event_seq().await.unwrap();
        for (limit, before) in [
            (Some(1), None),
            (Some(1), Some(b)),
            (None, Some(MessageId::new())),
            (Some(0), None),
            (None, None),
        ] {
            for slim in [true, false] {
                let mut full = Fold::default();
                events.iter().for_each(|e| full.push(e));
                let expected = full.slice_turns(limit, before, slim);
                let selection = Selection::Page {
                    limit,
                    before,
                    slim,
                };
                let (page, total, more) = selection.read(&store, id, head).await.unwrap().unwrap();
                assert_eq!((total, more), expected);
                assert_eq!(page.turns, full.turns);
                assert_eq!(page.read_early, full.read_early);
                assert_eq!(page.usage, full.usage);
                assert_eq!(page.last_error, full.last_error);
            }
        }
        let (mut tool, _, _) = Selection::Tool("tool")
            .read(&store, id, head)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            tool.take_tool_call("tool").unwrap().0.as_deref(),
            Some("late tool output")
        );
        let (diff, _, _) = Selection::Diff(b)
            .read(&store, id, head)
            .await
            .unwrap()
            .unwrap();
        assert!(diff.diffs.contains_key(&b));
    }
}
