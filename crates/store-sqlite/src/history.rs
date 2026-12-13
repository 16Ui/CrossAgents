//! Bounded turn selection. The ordinal and ownership projection is maintained by 0026.
use super::*;
use crossagents_core::store::TranscriptEntry;

impl SqliteStore {
    pub(super) async fn history_window(
        &self,
        agent: AgentId,
        head: u64,
        limit: usize,
        before: Option<MessageId>,
        target: Option<MessageId>,
        tool: Option<&str>,
    ) -> Result<(Vec<TranscriptEntry>, usize, bool), CoreError> {
        let start = std::time::Instant::now();
        let agent = agent.to_string();
        let head = head as i64;
        let total = sqlx::query_scalar::<_, i64>(
            "SELECT ordinal FROM history_turns WHERE agent=? AND seq<=? ORDER BY seq DESC LIMIT 1",
        )
        .bind(&agent)
        .bind(head)
        .fetch_optional(&self.pool)
        .await
        .map_err(storage)?
        .unwrap_or(0);
        let end = if let Some(msg) = target.or(before) {
            sqlx::query_scalar::<_, i64>(
                "SELECT ordinal FROM history_turns WHERE agent=? AND message=? AND seq<=?",
            )
            .bind(&agent)
            .bind(msg.to_string())
            .bind(head)
            .fetch_optional(&self.pool)
            .await
            .map_err(storage)?
            .map_or(0, |i| i - i64::from(target.is_none()))
        } else if let Some(tool) = tool {
            sqlx::query_scalar::<_,i64>("SELECT coalesce(max(t.ordinal),0) FROM events AS e INDEXED BY events_agent_kind CROSS JOIN history_links l ON l.seq=e.seq CROSS JOIN history_turns t ON t.seq=l.owner WHERE e.event_agent=? AND e.type='agent.tool_call' AND e.event_ref=? AND e.seq<=?").bind(&agent).bind(tool).bind(head).fetch_one(&self.pool).await.map_err(storage)?
        } else {
            total
        };
        let lower = end
            .saturating_sub(i64::try_from(limit).unwrap_or(i64::MAX))
            .max(0);
        let mut rows = sqlx::query(
            "SELECT e.seq,e.type,e.event_ref,e.tool_payload FROM history_turns t
            CROSS JOIN history_links l ON l.owner=t.seq CROSS JOIN events e ON e.seq=l.seq
            WHERE t.agent=? AND t.ordinal>? AND t.ordinal<=? AND l.seq<=?",
        )
        .bind(&agent)
        .bind(lower)
        .bind(end)
        .bind(head)
        .fetch_all(&self.pool)
        .await
        .map_err(storage)?;
        if target.is_none() && tool.is_none() {
            // First/last usage and global headers are independent of the page boundary.
            rows.extend(sqlx::query("SELECT seq,CASE WHEN type='agent.error' AND NOT EXISTS(SELECT 1 FROM history_links l JOIN history_turns t ON t.seq=l.owner WHERE l.seq=events.seq AND t.ordinal>?3 AND t.ordinal<=?4) THEN 'summary.error' ELSE type END AS type,event_ref,tool_payload FROM events WHERE seq IN (
                SELECT min(seq) FROM events INDEXED BY events_agent_kind WHERE event_agent=?1 AND type='agent.usage' AND event_ref IS NULL AND seq<=?2
                UNION SELECT max(seq) FROM events INDEXED BY events_agent_kind WHERE event_agent=?1 AND type='agent.usage' AND event_ref IS NULL AND seq<=?2
                UNION SELECT max(seq) FROM events INDEXED BY events_agent_kind WHERE event_agent=?1 AND type='agent.context' AND event_ref IS NULL AND seq<=?2
                UNION SELECT max(seq) FROM events INDEXED BY events_agent_kind WHERE event_agent=?1 AND type='agent.error' AND event_ref IS NULL AND seq<=?2
                UNION SELECT max(seq) FROM events INDEXED BY events_agent_kind WHERE event_agent=?1 AND type='agent.exited' AND event_ref IS NULL AND seq<=?2
                UNION SELECT seq FROM events INDEXED BY events_agent_kind WHERE event_agent=?1 AND type='agent.model_changed' AND seq<=?2
                UNION SELECT r.seq FROM events r INDEXED BY events_agent_kind WHERE r.event_agent=?1 AND r.type='agent.steer_read' AND r.seq<=?2 AND NOT EXISTS(
                 SELECT 1 FROM events s INDEXED BY events_agent_kind JOIN history_links l ON s.seq=l.seq JOIN history_turns t ON t.seq=l.owner WHERE s.event_agent=?1 AND s.type='agent.steered' AND s.event_ref=r.event_ref AND s.seq<=?2 AND NOT(t.ordinal>?3 AND t.ordinal<=?4)))")
                .bind(&agent).bind(head).bind(lower).bind(end).fetch_all(&self.pool).await.map_err(storage)?);
        }
        let mut entries = Vec::with_capacity(rows.len());
        for row in rows {
            entries.push(TranscriptEntry {
                seq: row.try_get::<i64, _>("seq").map_err(storage)? as u64,
                kind: row.try_get("type").map_err(storage)?,
                reference: row.try_get("event_ref").map_err(storage)?,
                has_payload: row
                    .try_get::<Option<bool>, _>("tool_payload")
                    .map_err(storage)?
                    .unwrap_or(false),
            });
        }
        entries.sort_unstable_by_key(|e| e.seq);
        entries.dedup_by_key(|e| e.seq);
        tracing::debug!(%agent,rows=entries.len(),total,elapsed_us=start.elapsed().as_micros(),"transcript headers");
        Ok((entries, total as usize, lower > 0))
    }
}
