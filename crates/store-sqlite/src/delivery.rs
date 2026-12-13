//! Transactional delivery records, steer reservations and idempotency receipts.
use super::*;

#[async_trait]
impl crossagents_core::DeliveryStore for SqliteStore {
    async fn append_delivery(
        &self,
        kind: EventKind,
        record: crossagents_core::store::DeliveryRecord,
    ) -> Result<Event, CoreError> {
        let (agent, message) = match &kind {
            EventKind::AgentInput { id, message_id, .. }
            | EventKind::AgentSteered { id, message_id, .. }
            | EventKind::AgentInputRefused { id, message_id, .. } => {
                (id.to_string(), message_id.to_string())
            }
            _ => return Err(CoreError::Storage("expected a delivery event".into())),
        };
        let mut tx = self.pool.begin().await.map_err(storage)?;
        let event = insert_event(&mut *tx, kind).await?;
        sqlx::query("INSERT INTO deliveries(message, agent, client, seq, prompt_override, priority)
                     VALUES (?, ?, ?, ?, ?, CASE WHEN ? THEN (SELECT COALESCE(MAX(priority), 0)+1 FROM deliveries) ELSE 0 END)")
            .bind(&message).bind(&agent).bind(record.client.map(|id|id.to_string()))
            .bind(event.seq as i64).bind(record.prompt_override).bind(record.first)
            .execute(&mut *tx).await.map_err(storage)?;
        sqlx::query("DELETE FROM steer_intents WHERE message=?")
            .bind(&message)
            .execute(&mut *tx)
            .await
            .map_err(storage)?;
        let state = match event.kind {
            EventKind::AgentSteered { .. } => Some("completed"),
            EventKind::AgentInputRefused { .. } => Some("unknown"),
            _ => None,
        };
        if let Some(state) = state {
            sqlx::query("UPDATE deliveries SET state=? WHERE message=?")
                .bind(state)
                .bind(&message)
                .execute(&mut *tx)
                .await
                .map_err(storage)?;
        }
        for topic in record.carried_topics {
            sqlx::query("UPDATE pending_notices SET carried_by = ? WHERE agent = ? AND topic = ?")
                .bind(&message)
                .bind(&agent)
                .bind(topic)
                .execute(&mut *tx)
                .await
                .map_err(storage)?;
        }
        tx.commit().await.map_err(storage)?;
        Ok(event)
    }

    async fn reserve_steer(
        &self,
        agent: AgentId,
        message: MessageId,
        client: Option<MessageId>,
    ) -> Result<(), CoreError> {
        sqlx::query("INSERT INTO steer_intents VALUES (?,?,?)")
            .bind(message.to_string())
            .bind(agent.to_string())
            .bind(client.map(|c| c.to_string()))
            .execute(&self.pool)
            .await
            .map_err(storage)?;
        Ok(())
    }
    async fn release_steer(&self, message: MessageId) -> Result<(), CoreError> {
        sqlx::query("DELETE FROM steer_intents WHERE message=?")
            .bind(message.to_string())
            .execute(&self.pool)
            .await
            .map_err(storage)?;
        Ok(())
    }

    async fn client_delivery(
        &self,
        agent: AgentId,
        client: MessageId,
    ) -> Result<Option<EventKind>, CoreError> {
        if let Some((id,)) = sqlx::query_as::<_,(String,)>("SELECT message FROM steer_intents WHERE agent=?1 AND client=?2 UNION ALL SELECT message FROM deliveries WHERE agent=?1 AND client=?2 AND state='unknown'").bind(agent.to_string()).bind(client.to_string()).fetch_optional(&self.pool).await.map_err(storage)? {
            return Ok(Some(EventKind::AgentInputRefused { id:agent, message_id:id.parse().map_err(storage)?, text:String::new(), reason:crossagents_core::QueuedReason::OutcomeUnknown }));
        }
        sqlx::query(
            "SELECT events.* FROM deliveries JOIN events USING(seq) WHERE agent = ? AND client = ?",
        )
        .bind(agent.to_string())
        .bind(client.to_string())
        .fetch_optional(&self.pool)
        .await
        .map_err(storage)?
        .as_ref()
        .map(event_from_row)
        .transpose()
        .map(|event| event.map(|e| e.kind))
    }

    async fn waiting_prompt(&self, message: MessageId) -> Result<(Option<String>, i64), CoreError> {
        Ok(
            sqlx::query_as("SELECT prompt_override, priority FROM deliveries WHERE message = ?")
                .bind(message.to_string())
                .fetch_optional(&self.pool)
                .await
                .map_err(storage)?
                .unwrap_or_default(),
        )
    }

    async fn promote_message(&self, message: MessageId) -> Result<(), CoreError> {
        sqlx::query("UPDATE deliveries SET priority = (SELECT MAX(priority)+1 FROM deliveries) WHERE message = ?")
            .bind(message.to_string()).execute(&self.pool).await.map_err(storage)?;
        Ok(())
    }
}
