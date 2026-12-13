//! Reconstruct outstanding deliveries and adopt surviving processes at startup.
use super::*;

/// One agent's unfinished business in the event log.
#[derive(Debug, Default)]
pub(super) struct Unfinished {
    /// The turn that started and did not end.
    pub(super) running: Option<MessageId>,
    /// Messages delivered that never started, in order.
    pub(super) waiting: Vec<RecoveredInput>,
}

#[derive(Debug)]
pub(super) struct RecoveredInput {
    pub(super) id: MessageId,
    pub(super) prompt: Prompt,
    pub(super) from: Option<MessageSource>,
    pub(super) priority: i64,
    pub(super) carries_notices: bool,
}

impl Runtime {
    /// Picks up where the previous hub left off, at hub start before anything else runs
    /// (docs/PROCESS-SUPERVISION.md): takes over the agent processes it left running in
    /// runtime hosts, closes the turns lost with it as `interrupted`, queues again the
    /// messages that never started, and marks every other agent stopped. `since`: the
    /// event seq to look back from (`None`: nothing to pick up but processes).
    pub async fn recover(self: &Arc<Self>, since: Option<u64>) -> Result<Recovery, CoreError> {
        let discovery = crossagents_drivers::host::discover().await;
        let unfinished = match since {
            Some(since) => self.unfinished(since).await?,
            None => HashMap::new(),
        };
        // A wake that never started is rebuilt from the table. A turn this hub takes over
        // keeps its notices, so poll does not open a second one.
        let keep: Vec<MessageId> = unfinished
            .values()
            .flat_map(|work| {
                work.running.into_iter().chain(
                    work.waiting
                        .iter()
                        .filter(|input| input.carries_notices)
                        .map(|input| input.id),
                )
            })
            .collect();
        if let Err(err) = self.store().release_stranded_notices(&keep).await {
            tracing::warn!(error = %err, "cannot release notices the previous hub left");
        }
        let mut recovery = Recovery::default();
        for agent in self.store().list_agents().await? {
            let running = unfinished.get(&agent.id).and_then(|u| u.running);
            let was_live = matches!(
                agent.status,
                AgentStatus::Idle | AgentStatus::Running | AgentStatus::Starting
            );
            let adopt = was_live
                && !is_remote_agent(&agent)
                && !discovery.live.is_empty()
                && agent.plugin != EXTERNAL_PLUGIN
                && agent.archived_at.is_none();
            if adopt {
                match self.adopt(&agent, running).await {
                    Ok(true) => {
                        recovery.adopted.push(agent.id);
                        continue;
                    }
                    Ok(false) => {}
                    Err(err) => {
                        tracing::warn!(agent = %agent.name, error = %err, "cannot take the agent over");
                    }
                }
            }
            set_status(&self.bus, agent.id, AgentStatus::Stopped).await;
            if let Some(message_id) = running {
                publish(
                    &self.bus,
                    EventKind::AgentWarning {
                        id: agent.id,
                        message: "the turn was interrupted: execution outcome unknown after hub restart; it is not run again".into(),
                    },
                )
                .await;
                publish(
                    &self.bus,
                    EventKind::AgentTurnCompleted {
                        id: agent.id,
                        message_id,
                        stop_reason: StopReason::Interrupted,
                    },
                )
                .await;
                if let Err(err) = self.store().settle_carried_notices(message_id, false).await {
                    tracing::warn!(%message_id, error = %err, "cannot release notices from an interrupted turn");
                }
                recovery.interrupted.push(agent.id);
            }
        }
        recovery.released = crossagents_drivers::host::release_unclaimed().await.len();
        // Messages that never started go back in line, in the background: their agents
        // start (or resume) as for any message.
        for (id, work) in unfinished {
            if work.waiting.is_empty() {
                continue;
            }
            let Ok(agent) = self.store().get_agent(&AgentKey::Id(id)).await else {
                continue;
            };
            if agent.archived_at.is_some() {
                continue;
            }
            let count = work.waiting.len();
            recovery.planned += count;
            if agent.plugin == EXTERNAL_PLUGIN {
                recovery.requeued += count;
                let mut external = self.external.lock().await;
                let queue = external.entry(id).or_default();
                for input in work.waiting {
                    if let Some(from) = input.from {
                        queue.push((input.id, from, input.prompt.with_references()));
                    }
                }
                continue;
            }
            let inbox = self.live.lock().await.get(&id).map(|l| l.inbox.clone());
            let queue = match inbox {
                Some(q) => q,
                None => self.carried.lock().await.entry(id).or_default().clone(),
            };
            for item in work.waiting {
                if item.from == Some(MessageSource::Human) {
                    queue.from_person.lock().unwrap().insert(item.id);
                }
                queue.push((item.id, item.prompt), false);
            }
            if is_remote_agent(&agent) {
                recovery.waiting_for_node += count;
                self.announce_delivery(id).await;
                continue;
            }
            match self.start(&AgentKey::Id(id)).await {
                Ok(_) => recovery.requeued += count,
                Err(err) => {
                    recovery.failed += count;
                    tracing::warn!(%id,%err,"waiting queue retained");
                }
            }
        }
        if let Some(nodes) = &self.remote_nodes {
            nodes.attach_runtime(Arc::downgrade(self));
        }
        tracing::info!(?recovery, "delivery recovery");
        Ok(recovery)
    }

    pub(crate) async fn node_ready(&self, node: &str) {
        let waiting: Vec<_> = self
            .carried
            .lock()
            .await
            .iter()
            .filter(|(_, q)| q.has_waiting())
            .map(|(id, _)| *id)
            .collect();
        for id in waiting {
            let key = AgentKey::Id(id);
            let Ok(agent) = self.store().get_agent(&key).await else {
                continue;
            };
            if agent.archived_at.is_some() {
                continue;
            }
            let Some(key_name) = agent.node.as_deref() else {
                continue;
            };
            if key_name != node {
                let Some(nodes) = &self.remote_nodes else {
                    continue;
                };
                if !nodes
                    .resolve_online(key_name)
                    .await
                    .is_some_and(|info| info.id == node)
                {
                    continue;
                }
            }
            let lock = self.agent_lock(id).await;
            let _guard = lock.lock().await;
            if !self.is_live(id).await && self.carried_waiting(id).await {
                if let Err(err) = self.open(&agent, false).await {
                    tracing::warn!(%id,%err,"reconnect retained pending messages");
                }
            }
        }
    }

    /// What every agent left unfinished in the events after `since`: a turn that started
    /// and did not end, messages that never started.
    pub(super) async fn unfinished(
        &self,
        since: u64,
    ) -> Result<HashMap<AgentId, Unfinished>, CoreError> {
        let mut out: HashMap<AgentId, Unfinished> = HashMap::new();
        let mut after = since;
        loop {
            let page = self.store().events_since(after, 500).await?;
            let Some(last) = page.last().map(|e| e.seq) else {
                // Only fetch private state for inputs which actually survived the replay.
                for work in out.values_mut() {
                    for input in &mut work.waiting {
                        let (text, priority) = self.store().waiting_prompt(input.id).await?;
                        if let Some(text) = text {
                            input.prompt.text = text;
                        } else {
                            // Legacy events have no prompt snapshot. Release their notices.
                            input.carries_notices = false;
                        }
                        input.priority = priority;
                    }
                    work.waiting
                        .sort_by_key(|input| std::cmp::Reverse(input.priority));
                }
                return Ok(out);
            };
            after = last;
            for event in page {
                match event.kind {
                    EventKind::AgentInput {
                        id,
                        message_id,
                        text,
                        attachments,
                        from,
                        notices,
                        ..
                    } => {
                        // A notice wake is rebuilt from the pending table, which survives
                        // restart. Requeueing the message as well would deliver it twice.
                        if from == Some(MessageSource::Notice) {
                            continue;
                        }
                        out.entry(id).or_default().waiting.push(RecoveredInput {
                            id: message_id,
                            prompt: Prompt { text, attachments },
                            from,
                            priority: 0,
                            carries_notices: !notices.is_empty(),
                        });
                    }
                    EventKind::AgentInputUpdated {
                        id,
                        message_id,
                        text,
                    } => {
                        if let Some(waiting) = out
                            .get_mut(&id)
                            .and_then(|u| u.waiting.iter_mut().find(|m| m.id == message_id))
                        {
                            waiting.prompt.text = text;
                        }
                    }
                    EventKind::AgentInputWithdrawn { id, message_id } => {
                        if let Some(u) = out.get_mut(&id) {
                            u.waiting.retain(|m| m.id != message_id);
                        }
                    }
                    EventKind::AgentTurnStarted { id, message_id } => {
                        let u = out.entry(id).or_default();
                        u.waiting.retain(|m| m.id != message_id);
                        u.running = Some(message_id);
                    }
                    EventKind::AgentTurnCompleted { id, message_id, .. } => {
                        if let Some(u) = out.get_mut(&id) {
                            u.waiting.retain(|m| m.id != message_id);
                            if u.running == Some(message_id) {
                                u.running = None;
                            }
                        }
                    }
                    EventKind::AgentRemoved { id, .. } => {
                        out.remove(&id);
                    }
                    _ => {}
                }
            }
        }
    }

    /// Takes over the agent's process left running by the previous hub; `false` when there
    /// is none to take over.
    async fn adopt(&self, agent: &Agent, running: Option<MessageId>) -> Result<bool, CoreError> {
        let Ok(resolved) = self.resolve_driver(agent).await else {
            return Ok(false);
        };
        let Some(session_id) = self.store().last_session_id(agent.id).await? else {
            return Ok(false);
        };
        // The same environment as at its start: it names the process to take over.
        let env = match &self.setup {
            Some(setup) => setup.environment(agent).await?,
            None => Vec::new(),
        };
        let (permission, permissions) = match &self.setup {
            Some(setup) => setup.permissions(agent).await,
            None => (None, None),
        };
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let (control_tx, control_rx) = mpsc::unbounded_channel();
        let generation = self.generation.fetch_add(1, Ordering::Relaxed);
        let spec = SessionSpec {
            agent: agent.clone(),
            mcp_servers: Vec::new(),
            permission: permission.unwrap_or_else(|| permission_of(agent)),
            permissions,
            command: command_of(agent),
            instructions: None,
            env,
            events: events_tx,
        };
        let Some(session) = resolved
            .driver
            .adopt(&session_id, running.is_some(), spec)
            .await?
        else {
            return Ok(false);
        };
        let diff_dir = (!is_remote_agent(agent) && !resolved.driver.capabilities().structured_diff)
            .then(|| agent.cwd.clone());
        self.install(
            agent.id,
            Arc::from(session),
            Channels {
                events: events_rx,
                control_tx,
                control_rx,
                generation,
            },
            diff_dir,
            running,
            resolved.driver.capabilities().steer,
        )
        .await;
        let status = if running.is_some() {
            AgentStatus::Running
        } else {
            AgentStatus::Idle
        };
        set_status(&self.bus, agent.id, status).await;
        publish(
            &self.bus,
            EventKind::AgentAdopted {
                id: agent.id,
                message_id: running,
            },
        )
        .await;
        Ok(true)
    }

    /// Puts messages delivered before the hub restarted back in the agent's line (they
    /// were announced then; they are not announced again).
    #[cfg(test)]
    pub(super) async fn requeue(
        &self,
        id: AgentId,
        waiting: Vec<RecoveredInput>,
    ) -> Result<(), CoreError> {
        let agent = self.start(&AgentKey::Id(id)).await?;
        let live = self
            .live
            .lock()
            .await
            .get(&agent.id)
            .cloned()
            .filter(|l| !l.inbox.is_closed())
            .ok_or_else(|| CoreError::Agent(format!("agent {} stopped", agent.name)))?;
        {
            let mut queue = live.inbox.waiting.lock().unwrap();
            let mut people = live.inbox.from_person.lock().unwrap();
            for input in waiting.into_iter().rev() {
                if input.from == Some(MessageSource::Human) {
                    people.insert(input.id);
                }
                queue.push_front((input.id, input.prompt));
            }
        }
        live.inbox.notify.notify_one();
        self.announce_delivery(agent.id).await;
        Ok(())
    }
}
