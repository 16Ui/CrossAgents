//! Which models the GUI offers per plugin, chosen on the settings page and kept in
//! `<home>/models.json`.
//!
//! Supports both the legacy allow-list format (`{ "<plugin>": ["<model id>", …] }`) and the
//! multi-node incremental hidden-set format (`{ "<plugin>": { "hidden": ["<model id>", …] } }`).
//! Incremental edits add/remove specific model IDs in `hidden` so toggling a model on a node
//! with a smaller CLI model catalog never silently disables models unique to another node.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::RwLock;

use crossagents_core::CoreError;
use crossagents_plugins::PluginRegistry;
use serde::{Deserialize, Serialize};

use crate::accounts::Accounts;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
enum PluginModelRule {
    /// Legacy allow-list: only listed models are shown.
    Allow(Vec<String>),
    /// Multi-node incremental rule: newly discovered models are shown by default; listed ones are hidden.
    Hide { hidden: Vec<String> },
}

pub struct ModelChoice {
    path: PathBuf,
    rules: RwLock<BTreeMap<String, PluginModelRule>>,
}

impl ModelChoice {
    /// Reads `path`; a missing or unreadable file means every model is offered.
    pub fn load(path: PathBuf) -> Self {
        let rules = match std::fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str(&text).unwrap_or_else(|err| {
                tracing::warn!("ignoring {}: {err}", path.display());
                BTreeMap::new()
            }),
            Err(_) => BTreeMap::new(),
        };
        Self {
            path,
            rules: RwLock::new(rules),
        }
    }

    fn persist(
        &self,
        next: &BTreeMap<String, PluginModelRule>,
    ) -> Result<(), CoreError> {
        let text =
            serde_json::to_string_pretty(next).map_err(|e| CoreError::Storage(e.to_string()))?;
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, text)
            .and_then(|()| std::fs::rename(&tmp, &self.path))
            .map_err(|e| {
                CoreError::Storage(format!("cannot write {}: {e}", self.path.display()))
            })?;
        Ok(())
    }

    /// Legacy accessor: the explicit allow-list picked for `plugin`, or `None` when unfiltered
    /// or using incremental hidden rules. Prefer [`Self::shown_for`] when `all` is known.
    pub fn shown(&self, plugin: &str) -> Option<Vec<String>> {
        match self.rules.read().unwrap().get(plugin) {
            Some(PluginModelRule::Allow(list)) => Some(list.clone()),
            _ => None,
        }
    }

    /// Effective `shown` value for `PluginInfo` given `all` models currently reported for `plugin`:
    /// `None` when unfiltered (every model is offered), or `Some(enabled)` when any filter is active.
    pub fn shown_for(&self, plugin: &str, all: &[String]) -> Option<Vec<String>> {
        match self.rules.read().unwrap().get(plugin) {
            None => None,
            Some(PluginModelRule::Allow(list)) => Some(list.clone()),
            Some(PluginModelRule::Hide { hidden }) => {
                if hidden.is_empty() {
                    None
                } else {
                    let kept: Vec<String> = all
                        .iter()
                        .filter(|m| !hidden.iter().any(|h| h == *m))
                        .cloned()
                        .collect();
                    Some(if kept.is_empty() { all.to_vec() } else { kept })
                }
            }
        }
    }

    /// Offers only `models` of `plugin` from now on (legacy full-replacement); `None` offers all again.
    pub fn set(&self, plugin: &str, models: Option<Vec<String>>) -> Result<(), CoreError> {
        let mut rules = self.rules.write().unwrap();
        let mut next = rules.clone();
        match models {
            Some(models) if models.is_empty() => {
                return Err(CoreError::Conflict(
                    "pick at least one model, or show them all".into(),
                ));
            }
            Some(mut models) => {
                let mut seen = std::collections::HashSet::new();
                models.retain(|m| seen.insert(m.clone()));
                next.insert(plugin.to_owned(), PluginModelRule::Allow(models));
            }
            None => {
                next.remove(plugin);
            }
        }
        self.persist(&next)?;
        *rules = next;
        Ok(())
    }

    /// Clears all model filters for `plugin` so every model is offered again.
    pub fn reset(&self, plugin: &str) -> Result<(), CoreError> {
        self.set(plugin, None)
    }

    /// Incrementally enables and/or disables specific models for `plugin` without affecting
    /// unseen models reported by other nodes.
    ///
    /// When migrating from a legacy allow-list, only models present in `visible_all` that were
    /// unchecked become hidden; models from other nodes that are absent from `visible_all` are
    /// never guessed to be disabled.
    pub fn patch(
        &self,
        plugin: &str,
        enable: &[String],
        disable: &[String],
        visible_all: Option<&[String]>,
    ) -> Result<(), CoreError> {
        let mut rules = self.rules.write().unwrap();
        let mut next = rules.clone();

        let mut hidden: BTreeSet<String> = match next.get(plugin) {
            None => BTreeSet::new(),
            Some(PluginModelRule::Hide { hidden }) => hidden.iter().cloned().collect(),
            Some(PluginModelRule::Allow(allow)) => {
                if let Some(all) = visible_all {
                    all.iter()
                        .filter(|m| !allow.iter().any(|a| a == *m))
                        .cloned()
                        .collect()
                } else {
                    BTreeSet::new()
                }
            }
        };

        for m in disable {
            let trimmed = m.trim();
            if !trimmed.is_empty() {
                hidden.insert(trimmed.to_owned());
            }
        }
        for m in enable {
            let trimmed = m.trim();
            if !trimmed.is_empty() {
                hidden.remove(trimmed);
            }
        }

        if let Some(all) = visible_all
            && !all.is_empty()
            && all.iter().all(|m| hidden.contains(m))
        {
            return Err(CoreError::Conflict(
                "pick at least one model, or show them all".into(),
            ));
        }

        if hidden.is_empty() {
            next.remove(plugin);
        } else {
            next.insert(
                plugin.to_owned(),
                PluginModelRule::Hide {
                    hidden: hidden.into_iter().collect(),
                },
            );
        }
        self.persist(&next)?;
        *rules = next;
        Ok(())
    }

    /// `all` narrowed to the models picked for `plugin`, in `all`'s order. Everything when
    /// none are picked, or when none of the picked ones is in `all` any more (a login that
    /// changed its models must not leave the plugin with nothing to run).
    pub fn filter(&self, plugin: &str, all: Vec<String>) -> Vec<String> {
        let guard = self.rules.read().unwrap();
        let Some(rule) = guard.get(plugin) else {
            return all;
        };
        let kept: Vec<String> = match rule {
            PluginModelRule::Allow(shown) => all
                .iter()
                .filter(|m| shown.contains(m))
                .cloned()
                .collect(),
            PluginModelRule::Hide { hidden } => all
                .iter()
                .filter(|m| !hidden.contains(m))
                .cloned()
                .collect(),
        };
        if kept.is_empty() { all } else { kept }
    }
}

/// Every model `plugin` can run: what its logins report, unless `config.toml` lists them;
/// its built-in list until a login has reported. Reads return the account cache at once;
/// independent background probes publish an account update when more models arrive.
pub async fn available(
    registry: &PluginRegistry,
    accounts: &Accounts,
    plugin: &str,
) -> Vec<String> {
    if !registry.models_pinned(plugin) {
        let reported = accounts.offered_models(plugin).await;
        if !reported.is_empty() {
            return reported;
        }
    }
    registry.get(plugin).map(|d| d.models()).unwrap_or_default()
}

/// A scoped view, never the aggregate picker list. The account cache owns its
/// read ticket and the node registry owns epoch/revision invalidation.
pub struct ModelCatalog<'a> {
    pub agent: &'a crossagents_core::Agent,
    pub login: Option<&'a [crossagents_core::ModelInfo]>,
    pub pinned: bool,
}

impl ModelCatalog<'_> {
    pub fn levels(&self,model:&str,driver:Option<&dyn crossagents_core::Driver>)->Result<Option<Vec<String>>,CoreError>{
        if model.is_empty() || driver.is_some_and(|d|d.kind().is_acp()) {return Ok(None);}
        tracing::debug!(provider=%self.agent.plugin,node=?self.agent.node,account=?crate::accounts::account_of(self.agent),%model,scoped=self.login.is_some(),"model capability lookup");
        match self.login {
            Some(models)=>account_levels(model,models,self.pinned),
            None=>Ok(driver.and_then(|d|d.model_efforts(model))),
        }
    }
}

/// An unknown catalog is not a denial. A known login must never inherit another
/// login's per-model effort list, including when it reports no effort information.
pub fn account_levels(
    model: &str,
    models: &[crossagents_core::ModelInfo],
    pinned: bool,
) -> Result<Option<Vec<String>>, CoreError> {
    match models.iter().find(|m| m.id == model) {
        Some(m) => Ok(m.efforts.clone()),
        None if models.is_empty() || pinned => Ok(None),
        None => Err(CoreError::Unsupported(format!(
            "model {model:?} is not available for the bound account"
        ))),
    }
}

/// Local and remote pickers use the same precedence. An explicit empty list from a login
/// suppresses the driver fallback. Never look up models outside the current picker.
pub async fn efforts_for(
    driver: &dyn crossagents_core::Driver,
    accounts: Option<&Accounts>,
    models: &[String],
) -> BTreeMap<String, Vec<String>> {
    if models.is_empty() || driver.kind().is_acp() {
        return BTreeMap::new();
    }
    let mut reported = match accounts {
        Some(accounts) => accounts.offered_model_efforts(driver.name()).await,
        None => BTreeMap::new(),
    };
    models
        .iter()
        .filter_map(|id| {
            let levels = reported.remove(id).or_else(|| driver.model_efforts(id))?;
            Some((id.clone(), levels))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_are_kept_on_disk_and_narrow_the_list() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("models.json");
        let all = || vec!["a".to_owned(), "b".to_owned(), "c".to_owned()];

        let choice = ModelChoice::load(path.clone());
        assert_eq!(choice.filter("codebuddy", all()), all());
        choice
            .set("codebuddy", Some(vec!["c".into(), "a".into(), "a".into()]))
            .unwrap();
        // The list's own order, not the order picked.
        assert_eq!(choice.filter("codebuddy", all()), ["a", "c"]);
        assert_eq!(choice.filter("codex", all()), all());

        let again = ModelChoice::load(path.clone());
        assert_eq!(again.shown("codebuddy").unwrap(), ["c", "a"]);
        // Picks that no longer exist fall back to everything.
        assert_eq!(again.filter("codebuddy", vec!["x".into()]), ["x"]);

        assert!(again.set("codebuddy", Some(Vec::new())).is_err());
        again.set("codebuddy", None).unwrap();
        assert_eq!(ModelChoice::load(path).shown("codebuddy"), None);
    }

    #[test]
    fn incremental_patch_preserves_unseen_models_on_other_nodes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("models.json");
        let mac_models = vec!["a".to_owned(), "b".to_owned()];
        let win_models = vec![
            "a".to_owned(),
            "b".to_owned(),
            "c".to_owned(),
            "d".to_owned(),
        ];

        let choice = ModelChoice::load(path.clone());
        // Disable `b` while viewing Mac's smaller catalog.
        choice
            .patch("codex", &[], &["b".into()], Some(&mac_models))
            .unwrap();
        assert_eq!(choice.filter("codex", mac_models.clone()), vec!["a"]);
        // Windows' unique models `c` and `d` stay enabled!
        assert_eq!(
            choice.filter("codex", win_models.clone()),
            vec!["a", "c", "d"]
        );

        // Persists across reload.
        let reloaded = ModelChoice::load(path.clone());
        assert_eq!(
            reloaded.filter("codex", win_models.clone()),
            vec!["a", "c", "d"]
        );
        assert_eq!(
            reloaded.shown_for("codex", &win_models),
            Some(vec!["a".into(), "c".into(), "d".into()])
        );

        // Refuses disabling the last visible model on Mac.
        assert!(
            reloaded
                .patch("codex", &[], &["a".into()], Some(&mac_models))
                .is_err()
        );

        // Re-enabling `b` clears the filter completely.
        reloaded
            .patch("codex", &["b".into()], &[], Some(&mac_models))
            .unwrap();
        assert_eq!(reloaded.shown_for("codex", &win_models), None);
        assert_eq!(reloaded.filter("codex", win_models), vec!["a", "b", "c", "d"]);
    }

    #[test]
    fn patch_migrates_legacy_allow_without_hiding_unseen_models() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("models.json");
        std::fs::write(&path, r#"{"claude":["opus","sonnet"]}"#).unwrap();

        let choice = ModelChoice::load(path);
        let mac = vec!["opus".to_owned(), "sonnet".to_owned(), "haiku".to_owned()];
        let win = vec![
            "opus".to_owned(),
            "sonnet".to_owned(),
            "haiku".to_owned(),
            "claude-opus-5".to_owned(),
        ];
        // On Mac, toggle `sonnet` off. Only `haiku` (unchecked in `mac`) and `sonnet` become hidden;
        // `claude-opus-5` (unseen on Mac) is NOT guessed to be hidden.
        choice
            .patch("claude", &[], &["sonnet".into()], Some(&mac))
            .unwrap();
        assert_eq!(choice.filter("claude", mac), vec!["opus"]);
        assert_eq!(choice.filter("claude", win), vec!["opus", "claude-opus-5"]);
    }
}

#[test]
fn login_catalog_controls_model_and_explicit_empty_efforts() {
    let models = serde_json::from_str::<Vec<crossagents_core::ModelInfo>>(
        r#"[{"id":"a","efforts":[]},{"id":"b","efforts":["high"]}]"#,
    )
    .unwrap();
    assert_eq!(account_levels("a", &models, false).unwrap(), Some(vec![]));
    assert_eq!(
        account_levels("b", &models, false).unwrap(),
        Some(vec!["high".into()])
    );
    assert!(account_levels("other", &models, false).is_err());
    assert!(account_levels("other", &[], false).unwrap().is_none());
}
