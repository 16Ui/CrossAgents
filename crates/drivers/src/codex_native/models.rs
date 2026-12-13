//! Codex's on-disk catalog and its app-server picker describe the same models with
//! different field names. Only the CLI decides which models are visible to this login.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use chrono::{DateTime, Utc};
use crossagents_core::{CoreError, ModelInfo};
use serde_json::{Value, json};

use super::{AppServer, method};

#[derive(Default)]
pub struct ModelCatalog {
    pub client_version: Option<String>,
    pub fetched_at: Option<DateTime<Utc>>,
    pub models: Vec<ModelInfo>,
    // A manually pinned model can have effort metadata even if the picker hides it.
    hidden_efforts: HashMap<String, Vec<String>>,
}

impl ModelCatalog {
    pub fn read(home: &Path) -> Self {
        let Ok(bytes) = std::fs::read(home.join("models_cache.json")) else {
            return Self::default();
        };
        let Ok(cache) = serde_json::from_slice::<Value>(&bytes) else {
            return Self::default();
        };
        let mut catalog = Self {
            client_version: cache["client_version"].as_str().map(str::to_owned),
            fetched_at: cache["fetched_at"].as_str().and_then(|s| s.parse().ok()),
            ..Self::default()
        };
        let mut entries: Vec<_> = cache["models"].as_array().into_iter().flatten().collect();
        entries.sort_by_key(|m| m["priority"].as_i64().unwrap_or(i64::MAX));
        let mut seen = HashSet::new();
        for entry in entries {
            let Some(id) = nonempty(&entry["slug"]) else {
                continue;
            };
            if entry["visibility"] != "list" {
                if let Some(levels) = parse_model_efforts(entry) {
                    catalog.hidden_efforts.insert(id.to_owned(), levels);
                }
            } else if seen.insert(id) {
                catalog.models.push(model_info(id, entry));
            }
        }
        catalog
    }

    pub(super) fn ids(&self) -> Vec<String> {
        self.models.iter().map(|m| m.id.clone()).collect()
    }

    pub(super) fn efforts(&self, id: &str) -> Option<Vec<String>> {
        match self.models.iter().find(|m| m.id == id) {
            Some(model) => model.efforts.clone(),
            None => self.hidden_efforts.get(id).cloned(),
        }
    }
}

/// One file parse for the whole picker, including its per-model effort lookups.
#[derive(Default)]
pub(super) struct DiskCache {
    stamp: Option<(PathBuf, SystemTime, u64)>,
    catalog: ModelCatalog,
}

impl DiskCache {
    pub(super) fn read(&mut self, home: &Path) -> &ModelCatalog {
        let stamp = std::fs::metadata(home.join("models_cache.json"))
            .ok()
            .and_then(|m| Some((home.to_owned(), m.modified().ok()?, m.len())));
        if stamp.is_none() || stamp != self.stamp {
            self.catalog = ModelCatalog::read(home);
            self.stamp = stamp;
        }
        &self.catalog
    }
}

pub fn cached_models(home: &Path) -> Vec<String> {
    ModelCatalog::read(home).ids()
}

pub fn cached_model_efforts(home: &Path, model: &str) -> Option<Vec<String>> {
    ModelCatalog::read(home).efforts(model)
}

fn nonempty(value: &Value) -> Option<&str> {
    value.as_str().map(str::trim).filter(|s| !s.is_empty())
}

/// An explicit empty list means no effort is supported. Missing metadata uses the profile default.
pub fn parse_model_efforts(entry: &Value) -> Option<Vec<String>> {
    let items = entry["supportedReasoningEfforts"]
        .as_array()
        .or_else(|| entry["supported_reasoning_levels"].as_array())?;
    let mut levels = Vec::new();
    for item in items {
        if let Some(level) =
            nonempty(&item["reasoningEffort"]).or_else(|| nonempty(&item["effort"]))
        {
            let level = level.to_ascii_lowercase();
            if !levels.contains(&level) {
                levels.push(level);
            }
        }
    }
    Some(levels)
}

fn model_info(id: &str, entry: &Value) -> ModelInfo {
    ModelInfo {
        id: id.to_owned(),
        name: nonempty(&entry["displayName"])
            .or_else(|| nonempty(&entry["display_name"]))
            .unwrap_or(id)
            .to_owned(),
        description: nonempty(&entry["description"]).map(str::to_owned),
        context_window: entry["contextWindow"]
            .as_u64()
            .or_else(|| entry["context_window"].as_u64()),
        credit_multiplier: None,
        efforts: parse_model_efforts(entry),
    }
}

fn append_page(models: &mut Vec<ModelInfo>, page: &Value) -> Result<Option<String>, CoreError> {
    let invalid = || CoreError::Agent("invalid codex model/list response".into());
    for item in page["data"].as_array().ok_or_else(invalid)? {
        if item["hidden"] == true {
            continue;
        }
        // 'model' is sent back in turn/start, whereas 'id' can be a picker alias.
        let id = nonempty(&item["model"])
            .or_else(|| nonempty(&item["id"]))
            .ok_or_else(invalid)?;
        if !models.iter().any(|m| m.id == id) {
            models.push(model_info(id, item));
        }
    }
    match &page["nextCursor"] {
        Value::Null => Ok(None),
        Value::String(cursor) => Ok((!cursor.is_empty()).then(|| cursor.clone())),
        _ => Err(invalid()),
    }
}

/// A short-lived, unowned app-server. No thread, session, or prompt is created.
/// Dropping the server on completion, cancellation or timeout ends the child.
pub async fn list_models(
    command: Vec<String>,
    env: &[(String, String)],
) -> Result<Vec<ModelInfo>, CoreError> {
    tokio::time::timeout(Duration::from_secs(8), async {
        let server = AppServer::spawn(env, command, None).await?;
        picker(&server).await.map(|(models, _)| models)
    })
    .await
    .map_err(|_| CoreError::Agent("codex model/list timed out".into()))?
}

/// Reuse the session's server, profile and cwd. A configured model takes precedence
/// over the picker default. Omitting the model on turn/start keeps the last override.
pub(super) async fn default_model(server: &AppServer, cwd: &str) -> Result<String, CoreError> {
    tokio::time::timeout(Duration::from_secs(8), async {
        if let Ok(config) = server.request("config/read", json!({"cwd": cwd})).await
            && let Some(model) = nonempty(&config["config"]["model"])
        {
            return Ok(model.to_owned());
        }
        picker(server)
            .await?
            .1
            .ok_or_else(|| CoreError::Agent("codex did not report a default model".into()))
    })
    .await
    .map_err(|_| CoreError::Agent("codex default model lookup timed out".into()))?
}

async fn picker(server: &AppServer) -> Result<(Vec<ModelInfo>, Option<String>), CoreError> {
    let mut models = Vec::new();
    let mut default = None;
    let mut params = json!({"includeHidden": false, "limit": 100});
    let mut cursors = HashSet::new();
    loop {
        let page = server.request(method::MODEL_LIST, params.clone()).await?;
        if default.is_none() {
            default = page["data"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|m| m["isDefault"] == true && m["hidden"] != true)
                .and_then(|m| nonempty(&m["model"]).or_else(|| nonempty(&m["id"])))
                .map(str::to_owned);
        }
        let Some(cursor) = append_page(&mut models, &page)? else {
            return Ok((models, default));
        };
        if !cursors.insert(cursor.clone()) || cursors.len() > 32 {
            return Err(CoreError::Agent(
                "invalid codex model/list pagination".into(),
            ));
        }
        params["cursor"] = Value::String(cursor);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pages_preserve_picker_order_and_distinguish_fixed_from_missing_effort() {
        let mut models = vec![];
        let first = json!({"data":[
            {"id":"hidden","hidden":true},
            {"id":"alias","model":"new","displayName":"New","supportedReasoningEfforts":[
                {"reasoningEffort":" High "},{"reasoningEffort":"high"},{"reasoningEffort":"persistent"}
            ]}
        ], "nextCursor":"more"});
        assert_eq!(
            append_page(&mut models, &first).unwrap().as_deref(),
            Some("more")
        );
        let last = json!({"data":[{"id":"new"},{"id":"fixed","supportedReasoningEfforts":[]},{"id":"legacy"}]});
        assert_eq!(append_page(&mut models, &last).unwrap(), None);
        assert_eq!(models.len(), 3);
        assert_eq!(models[0].id, "new");
        assert_eq!(models[0].name, "New");
        assert_eq!(models[0].efforts.as_ref().unwrap(), &["high", "persistent"]);
        assert_eq!(models[1].efforts, Some(vec![]));
        assert_eq!(models[2].efforts, None);
        assert!(append_page(&mut models, &json!({"unexpected":true})).is_err());
    }

    #[test]
    fn disk_cache_reloads_and_keeps_only_the_first_visible_duplicate() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("models_cache.json");
        let mut cache = DiskCache::default();
        std::fs::write(&path, "{").unwrap();
        assert!(cache.read(dir.path()).models.is_empty());
        std::fs::write(
            &path,
            json!({"models":[
                {"slug":"old","visibility":"list","priority":2},
                {"slug":"old","visibility":"list","priority":1,"display_name":"Old"},
                {"slug":" ","visibility":"list"}
            ]})
            .to_string(),
        )
        .unwrap();
        assert_eq!(cache.read(dir.path()).ids(), ["old"]);
        assert_eq!(cache.read(dir.path()).models[0].name, "Old");
        std::fs::remove_file(path).unwrap();
        assert!(cache.read(dir.path()).models.is_empty());
    }
}
