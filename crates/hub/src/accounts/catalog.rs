//! Per-login discovery, request coalescing and plugin picker aggregation.
use super::*;

impl Accounts {
    /// Start one read per login. The picker uses the previous snapshot immediately.
    /// Explicit account reads join the same request, including when a client disconnects.
    fn read_models(
        &self,
        mut account: Account,
        provider: Arc<dyn AccountProvider>,
        refresh: bool,
    ) -> (Vec<ModelInfo>, Option<watch::Receiver<Vec<ModelInfo>>>) {
        let identity = model_identity(&account);
        let blocked = self.is_at_risk(&account.id) || self.egress_block(&account.id).is_some();
        let mut reads = self.model_reads.lock().unwrap();
        let mut previous = Vec::new();
        if let Some(read) = reads.entries.get(&account.id)
            && read.identity == identity
        {
            previous = read.models.clone();
            if blocked {
                return (previous, None);
            }
            if read.loading.is_some() || (!refresh && read.at.elapsed() < STATUS_TTL) {
                return (previous, read.loading.clone());
            }
        }
        if blocked {
            return (previous, None);
        }
        let (tx, rx) = watch::channel(Vec::new());
        reads.next += 1;
        let ticket = reads.next;
        reads.entries.insert(
            account.id.clone(),
            ModelRead {
                identity,
                ticket,
                at: Instant::now(),
                loading: Some(rx.clone()),
                models: previous.clone(),
            },
        );
        drop(reads);

        account.egress = Some(self.egress_for(&account));
        let cache = self.model_reads.clone();
        let bus = self.bus.clone();
        tokio::spawn(async move {
            let result =
                tokio::time::timeout(Duration::from_secs(30), provider.models(&account)).await;
            let changed = {
                let mut reads = cache.lock().unwrap();
                let Some(read) = reads
                    .entries
                    .get_mut(&account.id)
                    .filter(|r| r.ticket == ticket)
                else {
                    // Removed account, changed login or plugin reload. Do not publish stale data.
                    return;
                };
                read.loading = None;
                read.at = Instant::now();
                let Ok(models) = result else { return };
                let changed = !read
                    .models
                    .iter()
                    .map(|m| (&m.id, &m.efforts))
                    .eq(models.iter().map(|m| (&m.id, &m.efforts)));
                read.models = models.clone();
                let _ = tx.send(models);
                changed
            };
            if changed {
                let _ = bus
                    .publish(EventKind::AccountQuotaUpdated { id: account.id })
                    .await;
            }
        });
        (previous, Some(rx))
    }

    pub async fn models(&self, id: &str) -> Result<Vec<ModelInfo>, CoreError> {
        let account = self.store().get_account(id).await?;
        let provider = self.provider(&account.provider)?;
        let (previous, pending) = self.read_models(account.clone(), provider, true);
        let Some(mut pending) = pending else {
            return Ok(previous);
        };
        if pending.changed().await.is_err() {
            return Ok(previous);
        }
        let models = pending.borrow().clone();
        for model in &models {
            self.store()
                .clear_unavailable_model(&account.provider, &account.id, &model.id)
                .await?;
        }
        Ok(models)
    }

    /// The model ids the plugin's logins report, each once, in first-seen order.
    pub async fn offered_models(&self, plugin: &str) -> Vec<String> {
        let Ok(provider) = self.provider(plugin) else {
            return Vec::new();
        };
        let Ok(accounts) = self.store().list_accounts().await else {
            return Vec::new();
        };
        let mut models = Vec::new();
        let mut seen = HashSet::new();
        for account in accounts.into_iter().filter(|a| a.provider == plugin) {
            let (cached, _) = self.read_models(account, provider.clone(), false);
            for model in cached {
                if seen.insert(model.id.clone()) {
                    models.push(model.id);
                }
            }
        }
        models
    }

    /// Resolve the same login as agent_env, never the union used by the plugin picker.
    pub async fn models_for_agent(
        &self,
        agent: &Agent,
    ) -> Result<Option<Vec<ModelInfo>>, CoreError> {
        let Some(id) = self.account_for(agent).await else {
            return Ok(None);
        };
        let account = self.store().get_account(&id).await?;
        check_account_provider(&agent.plugin, &account)?;
        let Some(provider) = self.get_provider(&agent.plugin) else {
            return Ok(Some(Vec::new()));
        };
        let (mut models, pending) = self.read_models(account, provider, false);
        if models.is_empty()
            && let Some(mut pending) = pending
            && let Ok(Ok(())) =
                tokio::time::timeout(Duration::from_secs(3), pending.changed()).await
        {
            models = pending.borrow().clone();
        }
        Ok(Some(models))
    }

    /// Per-model reasoning effort levels reported by `plugin`'s cached account model lists.
    /// Non-blocking: reads what `offered_models` already cached; first account to report a
    /// model wins.
    pub async fn offered_model_efforts(
        &self,
        plugin: &str,
    ) -> std::collections::BTreeMap<String, Vec<String>> {
        let Ok(accounts) = self.store().list_accounts().await else {
            return std::collections::BTreeMap::new();
        };
        let reads = self.model_reads.lock().unwrap();
        let mut by_model = std::collections::BTreeMap::new();
        for account in accounts.into_iter().filter(|a| a.provider == plugin) {
            let identity = model_identity(&account);
            let Some(read) = reads
                .entries
                .get(&account.id)
                .filter(|r| r.identity == identity)
            else {
                continue;
            };
            for model in &read.models {
                if let Some(levels) = &model.efforts {
                    by_model
                        .entry(model.id.clone())
                        .or_insert_with(|| levels.clone());
                }
            }
        }
        by_model
    }
}
