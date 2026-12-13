//! SQLite implementation of [`crossagents_core::Store`].

#[doc(hidden)]
pub use sqlx;

use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use crossagents_core::{
    Account, Agent, AgentClaim, AgentId, AgentKey, AgentProfile, AgentStatus, Candidate,
    CandidateStatus, CoreError, CouncilRecord, EVENT_SCHEMA_VERSION, Event, EventKind,
    ExpertiseEntry, HumanItem, IssueRef, Lesson, LessonStatus, MessageId, NameSource, Note,
    NoteScope, NoticeClass, OutputStream, OwnerKind, PendingNotice, Project, Reminder, Run, RunId,
    SessionSearchHit, SessionSearchQuery, Store, Task, TaskId, Triage, TriageRecord, TriageStep,
    UsageOutcome, UsageRecord, Watch,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use sqlx::sqlite::{
    SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteRow, SqliteSynchronous,
};
use sqlx::{Row, Sqlite, SqlitePool, Transaction};
use uuid::Uuid;

mod delivery;
mod history;
static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("./migrations");

pub struct SqliteStore {
    pool: SqlitePool,
}

impl SqliteStore {
    /// Runs `sql` (`UPDATE agents SET <column> = ? WHERE id = ?`) for one agent.
    async fn update_column(
        &self,
        id: AgentId,
        sql: &'static str,
        value: Option<String>,
    ) -> Result<(), CoreError> {
        let result = sqlx::query(sql)
            .bind(value)
            .bind(id.to_string())
            .execute(&self.pool)
            .await
            .map_err(storage)?;
        if result.rows_affected() == 0 {
            return Err(not_found(&AgentKey::Id(id)));
        }
        Ok(())
    }

    /// Opens (creating if needed) the database file and applies pending migrations.
    pub async fn open(path: &Path) -> Result<Self, CoreError> {
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal)
            .busy_timeout(Duration::from_secs(15))
            .foreign_keys(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(4)
            .connect_with(options)
            .await
            .map_err(storage)?;
        Self::migrate(pool).await
    }

    /// A private in-memory database, for tests.
    pub async fn open_in_memory() -> Result<Self, CoreError> {
        let options = SqliteConnectOptions::from_str("sqlite::memory:")
            .map_err(storage)?
            .foreign_keys(true);
        // Every connection to `:memory:` is a separate database, so use exactly one.
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .map_err(storage)?;
        Self::migrate(pool).await
    }

    async fn migrate(pool: SqlitePool) -> Result<Self, CoreError> {
        MIGRATOR.run(&pool).await.map_err(migration_failed)?;
        apply_data_migrations(&pool).await?;
        Ok(Self { pool })
    }

    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    pub async fn close(&self) {
        self.pool.close().await;
    }
}

/// A migration that failed because the database carries one this build does not know: the file
/// was written by a newer CrossAgents (a dev hub, or an upgraded install). Said plainly, because
/// `hub start` runs the hub with stderr discarded: this sentence is all the user gets in
/// `hub.log` and on the GUI's offline page.
fn migration_failed(err: sqlx::migrate::MigrateError) -> CoreError {
    match err {
        sqlx::migrate::MigrateError::VersionMissing(version) => CoreError::Storage(format!(
            "the database comes from a newer CrossAgents (it has migration {version}, this build \
             knows up to {}); upgrade CrossAgents to open it",
            known_migration()
        )),
        other => storage(other),
    }
}

/// The highest migration this build ships.
fn known_migration() -> i64 {
    MIGRATOR
        .migrations
        .iter()
        .map(|m| m.version)
        .max()
        .unwrap_or(0)
}

/// One-off data migrations, run after the schema migrations. Each name is recorded in
/// `applied_migrations` in the same transaction as its change, so it runs exactly once per
/// database: an upgrade runs what is missing, a fresh install runs it on an empty database
/// (where it changes nothing) and then leaves it alone.
const DATA_MIGRATIONS: &[&str] = &[HOOKS_ON];

/// Hooks became opt-in in B5 (docs/tasks/SELF.md §B5): a session passes `disableAllHooks`
/// unless `config.allow_hooks` is `true`. That silently turned off hooks for everyone who
/// already had them on, so this writes `allow_hooks: true` for the agents that never chose.
///
/// Every agent in the database when this runs was made before this build; agents made after
/// the switch and before this upgrade cannot be told apart from older ones (both have no
/// `allow_hooks` key), so they are enabled too. New agents are made after the mark is set and
/// stay off by default, which is what the switch promises.
const HOOKS_ON: &str = "hooks_on_for_agents_from_before_the_switch";

async fn apply_data_migrations(pool: &SqlitePool) -> Result<(), CoreError> {
    for name in DATA_MIGRATIONS {
        // Reserve the writer before reading: this migration may update the rows it reads.
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.map_err(storage)?;
        let applied: Option<i64> =
            sqlx::query_scalar("SELECT 1 FROM applied_migrations WHERE name = ?")
                .bind(name)
                .fetch_optional(&mut *tx)
                .await
                .map_err(storage)?;
        if applied.is_some() {
            tx.rollback().await.map_err(storage)?;
            continue;
        }
        match *name {
            HOOKS_ON => hooks_on_for_agents_that_never_chose(&mut tx).await?,
            other => {
                return Err(storage(format!(
                    "unknown data migration {other:?}: this database comes from a newer build"
                )));
            }
        }
        // Ignore a mark another process wrote meanwhile: the change above is the same one.
        sqlx::query("INSERT OR IGNORE INTO applied_migrations (name, applied_at) VALUES (?, ?)")
            .bind(name)
            .bind(Utc::now().to_rfc3339())
            .execute(&mut *tx)
            .await
            .map_err(storage)?;
        tx.commit().await.map_err(storage)?;
    }
    Ok(())
}

/// [`HOOKS_ON`]: claude agents whose config has no `allow_hooks` key keep the hooks they had.
/// Any other plugin never ran hooks through this switch, and an agent that chose (even
/// `false`) is left as it is.
async fn hooks_on_for_agents_that_never_chose(
    tx: &mut Transaction<'_, Sqlite>,
) -> Result<(), CoreError> {
    let rows = sqlx::query("SELECT id, config FROM agents WHERE plugin = 'claude'")
        .fetch_all(&mut **tx)
        .await
        .map_err(storage)?;
    for row in rows {
        let id: String = row.try_get("id").map_err(storage)?;
        let raw: String = row.try_get("config").map_err(storage)?;
        let mut config: serde_json::Value =
            serde_json::from_str(&raw).unwrap_or(serde_json::Value::Null);
        if !config.is_object() {
            // The same shape the settings API gives a config it cannot use.
            config = serde_json::json!({});
        }
        let object = config
            .as_object_mut()
            .expect("config was made an object just above");
        if object.contains_key("allow_hooks") {
            continue;
        }
        object.insert("allow_hooks".into(), true.into());
        sqlx::query("UPDATE agents SET config = ? WHERE id = ?")
            .bind(config.to_string())
            .bind(&id)
            .execute(&mut **tx)
            .await
            .map_err(storage)?;
    }
    Ok(())
}

fn storage(err: impl std::fmt::Display) -> CoreError {
    CoreError::Storage(err.to_string())
}

/// Serializes a unit-like serde enum (e.g. `Role`) to its string form.
fn enum_str<T: Serialize>(value: &T) -> Result<String, CoreError> {
    match serde_json::to_value(value).map_err(storage)? {
        serde_json::Value::String(s) => Ok(s),
        other => Err(storage(format!("expected string enum, got {other}"))),
    }
}

fn enum_from<T: DeserializeOwned>(s: &str) -> Result<T, CoreError> {
    serde_json::from_value(serde_json::Value::String(s.to_owned())).map_err(storage)
}

fn carried_by_from(value: Option<String>) -> Option<MessageId> {
    value.and_then(|text| text.parse().ok())
}

fn wake_tries_from(value: i64) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

fn time_from(s: &str) -> Result<DateTime<Utc>, CoreError> {
    DateTime::parse_from_rfc3339(s)
        .map(|t| t.with_timezone(&Utc))
        .map_err(storage)
}

fn agent_from_row(row: &SqliteRow) -> Result<Agent, CoreError> {
    let get = |col: &str| row.try_get::<String, _>(col).map_err(storage);
    let get_opt = |col: &str| row.try_get::<Option<String>, _>(col).map_err(storage);
    Ok(Agent {
        id: get("id")?.parse().map_err(storage)?,
        name: get("name")?,
        name_source: enum_from(&get("name_source")?)?,
        plugin: get("plugin")?,
        driver: get_opt("driver")?,
        model: get_opt("model")?,
        role: enum_from(&get("role")?)?,
        // NULL only in a row written by something that predates the column.
        home: PathBuf::from(get_opt("home")?.map_or_else(|| get("cwd"), Ok)?),
        cwd: PathBuf::from(get("cwd")?),
        config: serde_json::from_str(&get("config")?).map_err(storage)?,
        status: enum_from(&get("status")?)?,
        created_at: time_from(&get("created_at")?)?,
        profile: serde_json::from_str(&get("profile")?).map_err(storage)?,
        topic: get_opt("topic")?,
        archived_at: get_opt("archived_at")?
            .as_deref()
            .map(time_from)
            .transpose()?,
        // NULL: the hub's built-in node (rows from before nodes are not migrated).
        node: get_opt("node")?,
    })
}

fn claim_from_row(row: &SqliteRow) -> Result<AgentClaim, CoreError> {
    let get = |col: &str| row.try_get::<String, _>(col).map_err(storage);
    Ok(AgentClaim {
        agent_id: get("agent_id")?.parse().map_err(storage)?,
        run_id: get("run_id")?.parse().map_err(storage)?,
        task_id: row
            .try_get::<Option<String>, _>("task_id")
            .map_err(storage)?
            .map(|t| t.parse().map_err(storage))
            .transpose()?,
        role: enum_from(&get("role")?)?,
        fresh: row.try_get::<bool, _>("fresh").map_err(storage)?,
        since: time_from(&get("since")?)?,
    })
}

async fn insert_event(
    executor: impl sqlx::Executor<'_, Database = Sqlite>,
    kind: EventKind,
) -> Result<Event, CoreError> {
    let id = Uuid::now_v7();
    let ts = Utc::now();
    let mut tagged = serde_json::to_value(&kind).map_err(storage)?;
    let data = tagged
        .get_mut("data")
        .map(serde_json::Value::take)
        .unwrap_or(serde_json::Value::Null);
    let seq: i64 = sqlx::query_scalar(
        "INSERT INTO events (id, ts, schema, type, data) VALUES (?, ?, ?, ?, ?) RETURNING seq",
    )
    .bind(id.to_string())
    .bind(ts.to_rfc3339())
    .bind(i64::from(EVENT_SCHEMA_VERSION))
    .bind(kind.type_name())
    .bind(data.to_string())
    .fetch_one(executor)
    .await
    .map_err(storage)?;
    Ok(Event {
        seq: seq as u64,
        id,
        ts,
        schema: EVENT_SCHEMA_VERSION,
        kind,
    })
}

fn event_from_row(row: &SqliteRow) -> Result<Event, CoreError> {
    let get = |col: &str| row.try_get::<String, _>(col).map_err(storage);
    let data: serde_json::Value = serde_json::from_str(&get("data")?).map_err(storage)?;
    let mut tagged = serde_json::json!({ "type": get("type")? });
    if !data.is_null() {
        tagged["data"] = data;
    }
    Ok(Event {
        seq: row.try_get::<i64, _>("seq").map_err(storage)? as u64,
        id: Uuid::parse_str(&get("id")?).map_err(storage)?,
        ts: time_from(&get("ts")?)?,
        schema: row.try_get::<i64, _>("schema").map_err(storage)? as u32,
        kind: serde_json::from_value(tagged).map_err(storage)?,
    })
}

/// Writes a lesson and its search entry; `new` inserts, else replaces the stored one.
async fn insert_lesson(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    lesson: &Lesson,
    new: bool,
) -> Result<(), CoreError> {
    let status = match lesson.status {
        LessonStatus::Active => "active",
        LessonStatus::Review => "review",
        LessonStatus::Superseded => "superseded",
    };
    let data = serde_json::to_string(lesson).map_err(storage)?;
    let sql = if new {
        "INSERT INTO lessons (id, project_id, status, created_at, data) VALUES (?1, ?2, ?3, ?4, ?5)"
    } else {
        "UPDATE lessons SET project_id = ?2, status = ?3, created_at = ?4, data = ?5 WHERE id = ?1"
    };
    sqlx::query(sql)
        .bind(&lesson.id)
        .bind(&lesson.project_id)
        .bind(status)
        .bind(lesson.created_at.to_rfc3339())
        .bind(data)
        .execute(&mut **tx)
        .await
        .map_err(storage)?;
    sqlx::query("DELETE FROM lessons_fts WHERE id = ?")
        .bind(&lesson.id)
        .execute(&mut **tx)
        .await
        .map_err(storage)?;
    sqlx::query(
        "INSERT INTO lessons_fts (id, title, symptom, keywords, resolution)
         VALUES (?1, ?2, ?3, ?4, ?5)",
    )
    .bind(&lesson.id)
    .bind(&lesson.title)
    .bind(&lesson.symptom)
    .bind(lesson.keywords.join(" "))
    .bind(&lesson.resolution)
    .execute(&mut **tx)
    .await
    .map_err(storage)?;
    Ok(())
}

/// Writes an expertise entry and its search entry, replacing the stored one by id.
async fn insert_expertise(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    entry: &ExpertiseEntry,
) -> Result<(), CoreError> {
    let status = enum_str(&entry.status)?;
    let data = serde_json::to_string(entry).map_err(storage)?;
    sqlx::query(
        "INSERT INTO expertise_entries (id, owner_kind, owner_id, domain, kind, status, updated_at, data)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT(id) DO UPDATE SET owner_kind = ?2, owner_id = ?3, domain = ?4, kind = ?5,
             status = ?6, updated_at = ?7, data = ?8",
    )
    .bind(&entry.id)
    .bind(enum_str(&entry.owner_kind)?)
    .bind(&entry.owner_id)
    .bind(&entry.domain)
    .bind(enum_str(&entry.kind)?)
    .bind(status)
    .bind(entry.updated_at.to_rfc3339())
    .bind(data)
    .execute(&mut **tx)
    .await
    .map_err(storage)?;
    sqlx::query("DELETE FROM expertise_fts WHERE id = ?")
        .bind(&entry.id)
        .execute(&mut **tx)
        .await
        .map_err(storage)?;
    sqlx::query(
        "INSERT INTO expertise_fts (id, title, domain, applies_when, text)
         VALUES (?1, ?2, ?3, ?4, ?5)",
    )
    .bind(&entry.id)
    .bind(&entry.title)
    .bind(&entry.domain)
    .bind(&entry.applies_when)
    .bind(&entry.text)
    .execute(&mut **tx)
    .await
    .map_err(storage)?;
    Ok(())
}

fn not_found(key: &AgentKey) -> CoreError {
    let id = match key {
        AgentKey::Id(id) => id.to_string(),
        AgentKey::Name(name) => name.clone(),
    };
    CoreError::NotFound { kind: "agent", id }
}

#[async_trait]
impl Store for SqliteStore {
    async fn unavailable_model(
        &self,
        plugin: &str,
        account: &str,
        model: &str,
    ) -> Result<Option<String>, CoreError> {
        sqlx::query_scalar(
            "SELECT error FROM unavailable_models WHERE plugin = ? AND account = ? AND model = ?",
        )
        .bind(plugin)
        .bind(account)
        .bind(model)
        .fetch_optional(&self.pool)
        .await
        .map_err(storage)
    }
    async fn record_unavailable_model(
        &self,
        plugin: &str,
        account: &str,
        model: &str,
        error: &str,
    ) -> Result<(), CoreError> {
        sqlx::query("INSERT INTO unavailable_models (plugin, account, model, observed_at, error) VALUES (?, ?, ?, ?, ?) ON CONFLICT(plugin, account, model) DO UPDATE SET observed_at = excluded.observed_at, error = excluded.error")
            .bind(plugin).bind(account).bind(model).bind(Utc::now().to_rfc3339()).bind(error).execute(&self.pool).await.map_err(storage)?;
        Ok(())
    }
    async fn clear_unavailable_model(
        &self,
        plugin: &str,
        account: &str,
        model: &str,
    ) -> Result<(), CoreError> {
        // Avoid acquiring SQLite's exclusive write lock on every model refresh when no row exists
        // (the common case when accounts report dozens of healthy models).
        let exists: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM unavailable_models WHERE plugin = ? AND account = ? AND model = ? LIMIT 1",
        )
        .bind(plugin)
        .bind(account)
        .bind(model)
        .fetch_optional(&self.pool)
        .await
        .map_err(storage)?;
        if exists.is_none() {
            return Ok(());
        }
        sqlx::query(
            "DELETE FROM unavailable_models WHERE plugin = ? AND account = ? AND model = ?",
        )
        .bind(plugin)
        .bind(account)
        .bind(model)
        .execute(&self.pool)
        .await
        .map_err(storage)?;
        Ok(())
    }

    async fn insert_agent(&self, agent: &Agent) -> Result<(), CoreError> {
        let result = sqlx::query(
            "INSERT INTO agents (id, name, plugin, driver, model, role, cwd, config, status, created_at, profile, name_source, topic, archived_at, home, node)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(agent.id.to_string())
        .bind(&agent.name)
        .bind(&agent.plugin)
        .bind(&agent.driver)
        .bind(&agent.model)
        .bind(enum_str(&agent.role)?)
        .bind(agent.cwd.to_string_lossy().into_owned())
        .bind(serde_json::to_string(&agent.config).map_err(storage)?)
        .bind(enum_str(&agent.status)?)
        .bind(agent.created_at.to_rfc3339())
        .bind(serde_json::to_string(&agent.profile).map_err(storage)?)
        .bind(enum_str(&agent.name_source)?)
        .bind(&agent.topic)
        .bind(agent.archived_at.map(|t| t.to_rfc3339()))
        .bind(agent.home().to_string_lossy().into_owned())
        .bind(&agent.node)
        .execute(&self.pool)
        .await;
        match result {
            Ok(_) => Ok(()),
            Err(sqlx::Error::Database(e)) if e.is_unique_violation() => Err(CoreError::Conflict(
                format!("agent name {:?} is already taken", agent.name),
            )),
            Err(e) => Err(storage(e)),
        }
    }

    async fn get_agent(&self, key: &AgentKey) -> Result<Agent, CoreError> {
        let query = match key {
            AgentKey::Id(id) => {
                sqlx::query("SELECT * FROM agents WHERE id = ?").bind(id.to_string())
            }
            AgentKey::Name(name) => {
                sqlx::query("SELECT * FROM agents WHERE name = ? COLLATE NOCASE").bind(name.clone())
            }
        };
        let row = query.fetch_optional(&self.pool).await.map_err(storage)?;
        row.as_ref()
            .map(agent_from_row)
            .unwrap_or_else(|| Err(not_found(key)))
    }

    async fn list_agents(&self) -> Result<Vec<Agent>, CoreError> {
        sqlx::query("SELECT * FROM agents ORDER BY name")
            .fetch_all(&self.pool)
            .await
            .map_err(storage)?
            .iter()
            .map(agent_from_row)
            .collect()
    }

    async fn delete_agent(&self, id: AgentId) -> Result<(), CoreError> {
        let result = sqlx::query("DELETE FROM agents WHERE id = ?")
            .bind(id.to_string())
            .execute(&self.pool)
            .await
            .map_err(storage)?;
        if result.rows_affected() == 0 {
            return Err(not_found(&AgentKey::Id(id)));
        }
        sqlx::query("DELETE FROM agent_claims WHERE agent_id = ?")
            .bind(id.to_string())
            .execute(&self.pool)
            .await
            .map_err(storage)?;
        sqlx::query("DELETE FROM pending_notices WHERE agent = ?")
            .bind(id.to_string())
            .execute(&self.pool)
            .await
            .map_err(storage)?;
        sqlx::query(
            "DELETE FROM session_search_fts WHERE id IN (SELECT id FROM session_search_docs WHERE agent_id = ?)",
        )
        .bind(id.to_string())
        .execute(&self.pool)
        .await
        .map_err(storage)?;
        sqlx::query("DELETE FROM session_search_docs WHERE agent_id = ?")
            .bind(id.to_string())
            .execute(&self.pool)
            .await
            .map_err(storage)?;
        Ok(())
    }

    async fn update_agent_home(&self, id: AgentId, home: &Path) -> Result<(), CoreError> {
        self.update_column(
            id,
            "UPDATE agents SET home = ? WHERE id = ?",
            Some(home.to_string_lossy().into_owned()),
        )
        .await
    }

    async fn claim_agent(&self, claim: &AgentClaim) -> Result<Option<AgentClaim>, CoreError> {
        // One statement: the primary key decides between two runs taking the agent at once.
        let result = sqlx::query(
            "INSERT INTO agent_claims (agent_id, run_id, task_id, role, fresh, since)
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(claim.agent_id.to_string())
        .bind(claim.run_id.to_string())
        .bind(claim.task_id.map(|t| t.to_string()))
        .bind(enum_str(&claim.role)?)
        .bind(claim.fresh)
        .bind(claim.since.to_rfc3339())
        .execute(&self.pool)
        .await;
        match result {
            Ok(_) => Ok(None),
            Err(sqlx::Error::Database(e)) if e.is_unique_violation() => {
                match self.claim_of(claim.agent_id).await? {
                    Some(holder) => Ok(Some(holder)),
                    // Let go between the insert and this read: say so rather than retry.
                    None => Err(CoreError::Busy(
                        "the agent was just let go by another run; try again".into(),
                    )),
                }
            }
            Err(e) => Err(storage(e)),
        }
    }

    async fn release_agent(&self, agent: AgentId, run: RunId) -> Result<bool, CoreError> {
        let result = sqlx::query("DELETE FROM agent_claims WHERE agent_id = ? AND run_id = ?")
            .bind(agent.to_string())
            .bind(run.to_string())
            .execute(&self.pool)
            .await
            .map_err(storage)?;
        Ok(result.rows_affected() > 0)
    }

    async fn claim_of(&self, agent: AgentId) -> Result<Option<AgentClaim>, CoreError> {
        sqlx::query("SELECT * FROM agent_claims WHERE agent_id = ?")
            .bind(agent.to_string())
            .fetch_optional(&self.pool)
            .await
            .map_err(storage)?
            .as_ref()
            .map(claim_from_row)
            .transpose()
    }

    async fn list_claims(&self, run: Option<RunId>) -> Result<Vec<AgentClaim>, CoreError> {
        let rows = match run {
            Some(run) => {
                sqlx::query("SELECT * FROM agent_claims WHERE run_id = ? ORDER BY since, agent_id")
                    .bind(run.to_string())
                    .fetch_all(&self.pool)
                    .await
            }
            None => {
                sqlx::query("SELECT * FROM agent_claims ORDER BY since, agent_id")
                    .fetch_all(&self.pool)
                    .await
            }
        }
        .map_err(storage)?;
        rows.iter().map(claim_from_row).collect()
    }

    async fn rename_agent(
        &self,
        id: AgentId,
        name: &str,
        source: NameSource,
    ) -> Result<(), CoreError> {
        let result = sqlx::query("UPDATE agents SET name = ?, name_source = ? WHERE id = ?")
            .bind(name)
            .bind(enum_str(&source)?)
            .bind(id.to_string())
            .execute(&self.pool)
            .await;
        match result {
            Ok(r) if r.rows_affected() == 0 => Err(not_found(&AgentKey::Id(id))),
            Ok(_) => Ok(()),
            Err(sqlx::Error::Database(e)) if e.is_unique_violation() => Err(CoreError::Conflict(
                format!("agent name {name:?} is already taken"),
            )),
            Err(e) => Err(storage(e)),
        }
    }

    async fn update_agent_topic(&self, id: AgentId, topic: Option<&str>) -> Result<(), CoreError> {
        self.update_column(
            id,
            "UPDATE agents SET topic = ? WHERE id = ?",
            topic.map(str::to_owned),
        )
        .await
    }

    async fn set_agent_archived(
        &self,
        id: AgentId,
        at: Option<DateTime<Utc>>,
    ) -> Result<(), CoreError> {
        self.update_column(
            id,
            "UPDATE agents SET archived_at = ? WHERE id = ?",
            at.map(|t| t.to_rfc3339()),
        )
        .await
    }

    async fn update_agent_profile(
        &self,
        id: AgentId,
        profile: &AgentProfile,
    ) -> Result<(), CoreError> {
        let result = sqlx::query("UPDATE agents SET profile = ? WHERE id = ?")
            .bind(serde_json::to_string(profile).map_err(storage)?)
            .bind(id.to_string())
            .execute(&self.pool)
            .await
            .map_err(storage)?;
        if result.rows_affected() == 0 {
            return Err(not_found(&AgentKey::Id(id)));
        }
        Ok(())
    }

    async fn update_agent_model(&self, id: AgentId, model: Option<&str>) -> Result<(), CoreError> {
        self.update_agent_model_settings(id, model, None).await
    }

    async fn update_agent_model_settings(
        &self,
        id: AgentId,
        model: Option<&str>,
        config: Option<&serde_json::Value>,
    ) -> Result<(), CoreError> {
        let result =
            sqlx::query("UPDATE agents SET model = ?, config = COALESCE(?, config) WHERE id = ?")
                .bind(model)
                .bind(
                    config
                        .map(serde_json::to_string)
                        .transpose()
                        .map_err(storage)?,
                )
                .bind(id.to_string())
                .execute(&self.pool)
                .await
                .map_err(storage)?;
        if result.rows_affected() == 0 {
            return Err(not_found(&AgentKey::Id(id)));
        }
        Ok(())
    }

    async fn update_agent_cwd(&self, id: AgentId, cwd: &std::path::Path) -> Result<(), CoreError> {
        let result = sqlx::query("UPDATE agents SET cwd = ? WHERE id = ?")
            .bind(cwd.to_string_lossy().into_owned())
            .bind(id.to_string())
            .execute(&self.pool)
            .await
            .map_err(storage)?;
        if result.rows_affected() == 0 {
            return Err(not_found(&AgentKey::Id(id)));
        }
        Ok(())
    }

    async fn update_agent_config(
        &self,
        id: AgentId,
        config: &serde_json::Value,
    ) -> Result<(), CoreError> {
        let result = sqlx::query("UPDATE agents SET config = ? WHERE id = ?")
            .bind(serde_json::to_string(config).map_err(storage)?)
            .bind(id.to_string())
            .execute(&self.pool)
            .await
            .map_err(storage)?;
        if result.rows_affected() == 0 {
            return Err(not_found(&AgentKey::Id(id)));
        }
        Ok(())
    }

    async fn update_agent_status(&self, id: AgentId, status: AgentStatus) -> Result<(), CoreError> {
        let result = sqlx::query("UPDATE agents SET status = ? WHERE id = ?")
            .bind(enum_str(&status)?)
            .bind(id.to_string())
            .execute(&self.pool)
            .await
            .map_err(storage)?;
        if result.rows_affected() == 0 {
            return Err(not_found(&AgentKey::Id(id)));
        }
        Ok(())
    }

    async fn append_event(&self, kind: EventKind) -> Result<Event, CoreError> {
        insert_event(&self.pool, kind).await
    }

    async fn latest_event_seq(&self) -> Result<u64, CoreError> {
        let seq: Option<i64> = sqlx::query_scalar("SELECT MAX(seq) FROM events")
            .fetch_one(&self.pool)
            .await
            .map_err(storage)?;
        Ok(seq.unwrap_or(0) as u64)
    }

    async fn events_since(&self, after: u64, limit: u32) -> Result<Vec<Event>, CoreError> {
        sqlx::query(
            "SELECT seq,id,ts,schema,type,data FROM events WHERE seq > ? ORDER BY seq LIMIT ?",
        )
        .bind(after as i64)
        .bind(i64::from(limit))
        .fetch_all(&self.pool)
        .await
        .map_err(storage)?
        .iter()
        .map(event_from_row)
        .collect()
    }

    async fn insert_reminder(&self, reminder: &Reminder) -> Result<(), CoreError> {
        sqlx::query("INSERT INTO reminders (id, owner, due_at, data) VALUES (?, ?, ?, ?)")
            .bind(&reminder.id)
            .bind(reminder.owner.to_string())
            .bind(reminder.due_at.to_rfc3339())
            .bind(serde_json::to_string(reminder).map_err(storage)?)
            .execute(&self.pool)
            .await
            .map_err(storage)?;
        Ok(())
    }

    async fn list_reminders(&self, owner: Option<AgentId>) -> Result<Vec<Reminder>, CoreError> {
        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT data FROM reminders WHERE ?1 IS NULL OR owner = ?1 ORDER BY due_at",
        )
        .bind(owner.map(|o| o.to_string()))
        .fetch_all(&self.pool)
        .await
        .map_err(storage)?;
        rows.iter()
            .map(|d| serde_json::from_str(d).map_err(storage))
            .collect()
    }

    async fn delete_reminder(&self, id: &str) -> Result<(), CoreError> {
        let result = sqlx::query("DELETE FROM reminders WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await
            .map_err(storage)?;
        if result.rows_affected() == 0 {
            return Err(CoreError::NotFound {
                kind: "reminder",
                id: id.to_owned(),
            });
        }
        Ok(())
    }

    async fn upsert_pending_notice(
        &self,
        notice: &PendingNotice,
    ) -> Result<PendingNotice, CoreError> {
        sqlx::query(
            "INSERT INTO pending_notices (agent, topic, line, class, first_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(agent, topic) DO UPDATE SET
                line = excluded.line,
                class = excluded.class,
                updated_at = excluded.updated_at,
                carried_by = NULL,
                wake_tries = 0",
        )
        .bind(notice.agent.to_string())
        .bind(&notice.topic)
        .bind(&notice.line)
        .bind(notice.class.as_str())
        .bind(notice.first_at.to_rfc3339())
        .bind(notice.updated_at.to_rfc3339())
        .execute(&self.pool)
        .await
        .map_err(storage)?;
        let row: (String, String, String, String, Option<String>, i64) = sqlx::query_as(
            "SELECT line, class, first_at, updated_at, carried_by, wake_tries FROM pending_notices
             WHERE agent = ?1 AND topic = ?2",
        )
        .bind(notice.agent.to_string())
        .bind(&notice.topic)
        .fetch_one(&self.pool)
        .await
        .map_err(storage)?;
        Ok(PendingNotice {
            agent: notice.agent,
            topic: notice.topic.clone(),
            line: row.0,
            class: row.1.parse().map_err(storage)?,
            first_at: time_from(&row.2)?,
            updated_at: time_from(&row.3)?,
            carried_by: carried_by_from(row.4),
            wake_tries: wake_tries_from(row.5),
        })
    }

    async fn list_pending_notices(
        &self,
        agent: Option<AgentId>,
    ) -> Result<Vec<PendingNotice>, CoreError> {
        let rows: Vec<(
            String,
            String,
            String,
            String,
            String,
            String,
            Option<String>,
            i64,
        )> = sqlx::query_as(
            "SELECT agent, topic, line, class, first_at, updated_at, carried_by, wake_tries
                 FROM pending_notices
                 WHERE ?1 IS NULL OR agent = ?1
                 ORDER BY updated_at, topic",
        )
        .bind(agent.map(|id| id.to_string()))
        .fetch_all(&self.pool)
        .await
        .map_err(storage)?;
        rows.into_iter()
            .map(
                |(agent, topic, line, class, first_at, updated_at, carried_by, wake_tries)| {
                    Ok(PendingNotice {
                        agent: agent.parse().map_err(storage)?,
                        topic,
                        line,
                        class: class.parse::<NoticeClass>().map_err(storage)?,
                        first_at: time_from(&first_at)?,
                        updated_at: time_from(&updated_at)?,
                        carried_by: carried_by_from(carried_by),
                        wake_tries: wake_tries_from(wake_tries),
                    })
                },
            )
            .collect()
    }

    async fn delete_pending_versions(
        &self,
        agent: AgentId,
        versions: &[(String, chrono::DateTime<chrono::Utc>)],
    ) -> Result<(), CoreError> {
        for (topic, updated_at) in versions {
            sqlx::query(
                "DELETE FROM pending_notices WHERE agent = ?1 AND topic = ?2 AND updated_at = ?3",
            )
            .bind(agent.to_string())
            .bind(topic)
            .bind(updated_at.to_rfc3339())
            .execute(&self.pool)
            .await
            .map_err(storage)?;
        }
        Ok(())
    }

    async fn mark_notices_carried(
        &self,
        agent: AgentId,
        versions: &[(String, chrono::DateTime<chrono::Utc>)],
        message: MessageId,
    ) -> Result<(), CoreError> {
        for (topic, _) in versions {
            sqlx::query(
                "UPDATE pending_notices SET carried_by = ?1
                 WHERE agent = ?2 AND topic = ?3",
            )
            .bind(message.to_string())
            .bind(agent.to_string())
            .bind(topic)
            .execute(&self.pool)
            .await
            .map_err(storage)?;
        }
        Ok(())
    }

    async fn settle_carried_notices(
        &self,
        message: MessageId,
        success: bool,
    ) -> Result<(), CoreError> {
        let message = message.to_string();
        let sql = if success {
            "DELETE FROM pending_notices WHERE carried_by = ?1"
        } else {
            "UPDATE pending_notices
             SET wake_tries = wake_tries + 1, carried_by = NULL
             WHERE carried_by = ?1"
        };
        sqlx::query(sql)
            .bind(message)
            .execute(&self.pool)
            .await
            .map_err(storage)?;
        Ok(())
    }

    async fn release_stranded_notices(&self, keep: &[MessageId]) -> Result<(), CoreError> {
        let rows: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT agent, topic, carried_by FROM pending_notices WHERE carried_by IS NOT NULL",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(storage)?;
        for (agent, topic, carried) in rows {
            let Ok(message) = carried.parse::<MessageId>() else {
                continue;
            };
            if keep.contains(&message) {
                continue;
            }
            sqlx::query(
                "UPDATE pending_notices SET carried_by = NULL WHERE agent = ?1 AND topic = ?2",
            )
            .bind(agent)
            .bind(topic)
            .execute(&self.pool)
            .await
            .map_err(storage)?;
        }
        Ok(())
    }

    async fn insert_watch(&self, watch: &Watch) -> Result<(), CoreError> {
        sqlx::query("INSERT INTO watches (id, owner, data) VALUES (?, ?, ?)")
            .bind(&watch.id)
            .bind(watch.owner.to_string())
            .bind(serde_json::to_string(watch).map_err(storage)?)
            .execute(&self.pool)
            .await
            .map_err(storage)?;
        Ok(())
    }

    async fn list_watches(&self, owner: Option<AgentId>) -> Result<Vec<Watch>, CoreError> {
        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT data FROM watches WHERE ?1 IS NULL OR owner = ?1 ORDER BY id",
        )
        .bind(owner.map(|o| o.to_string()))
        .fetch_all(&self.pool)
        .await
        .map_err(storage)?;
        rows.iter()
            .map(|d| serde_json::from_str(d).map_err(storage))
            .collect()
    }

    async fn delete_watch(&self, id: &str) -> Result<(), CoreError> {
        let result = sqlx::query("DELETE FROM watches WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await
            .map_err(storage)?;
        if result.rows_affected() == 0 {
            return Err(CoreError::NotFound {
                kind: "watch",
                id: id.to_owned(),
            });
        }
        Ok(())
    }

    async fn update_watch(&self, watch: &Watch) -> Result<(), CoreError> {
        let result = sqlx::query("UPDATE watches SET owner = ?, data = ? WHERE id = ?")
            .bind(watch.owner.to_string())
            .bind(serde_json::to_string(watch).map_err(storage)?)
            .bind(&watch.id)
            .execute(&self.pool)
            .await
            .map_err(storage)?;
        if result.rows_affected() == 0 {
            return Err(CoreError::NotFound {
                kind: "watch",
                id: watch.id.clone(),
            });
        }
        Ok(())
    }

    async fn put_note(&self, note: &Note) -> Result<(), CoreError> {
        sqlx::query(
            "INSERT INTO notes (scope, run_id, key, data) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(scope, run_id, key) DO UPDATE SET data = ?4",
        )
        .bind(scope_name(note.scope))
        .bind(note.run_id.map(|r| r.to_string()).unwrap_or_default())
        .bind(&note.key)
        .bind(serde_json::to_string(note).map_err(storage)?)
        .execute(&self.pool)
        .await
        .map_err(storage)?;
        Ok(())
    }

    async fn get_note(
        &self,
        scope: NoteScope,
        run_id: Option<RunId>,
        key: &str,
    ) -> Result<Option<Note>, CoreError> {
        let data: Option<String> = sqlx::query_scalar(
            "SELECT data FROM notes WHERE scope = ?1 AND run_id = ?2 AND key = ?3",
        )
        .bind(scope_name(scope))
        .bind(run_id.map(|r| r.to_string()).unwrap_or_default())
        .bind(key)
        .fetch_optional(&self.pool)
        .await
        .map_err(storage)?;
        data.map(|d| serde_json::from_str(&d).map_err(storage))
            .transpose()
    }

    async fn list_notes(
        &self,
        scope: NoteScope,
        run_id: Option<RunId>,
        prefix: &str,
    ) -> Result<Vec<Note>, CoreError> {
        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT data FROM notes WHERE scope = ?1 AND run_id = ?2 AND substr(key, 1, length(?3)) = ?3 ORDER BY key",
        )
        .bind(scope_name(scope))
        .bind(run_id.map(|r| r.to_string()).unwrap_or_default())
        .bind(prefix)
        .fetch_all(&self.pool)
        .await
        .map_err(storage)?;
        rows.iter()
            .map(|d| serde_json::from_str(d).map_err(storage))
            .collect()
    }

    async fn delete_note(
        &self,
        scope: NoteScope,
        run_id: Option<RunId>,
        key: &str,
    ) -> Result<(), CoreError> {
        sqlx::query("DELETE FROM notes WHERE scope = ?1 AND run_id = ?2 AND key = ?3")
            .bind(scope_name(scope))
            .bind(run_id.map(|r| r.to_string()).unwrap_or_default())
            .bind(key)
            .execute(&self.pool)
            .await
            .map_err(storage)?;
        Ok(())
    }

    async fn put_project(&self, project: &Project) -> Result<(), CoreError> {
        sqlx::query(
            "INSERT INTO projects (id, data) VALUES (?1, ?2)
             ON CONFLICT(id) DO UPDATE SET data = ?2",
        )
        .bind(&project.id)
        .bind(serde_json::to_string(project).map_err(storage)?)
        .execute(&self.pool)
        .await
        .map_err(storage)?;
        Ok(())
    }

    async fn list_projects(&self) -> Result<Vec<Project>, CoreError> {
        let rows: Vec<String> = sqlx::query_scalar("SELECT data FROM projects ORDER BY id")
            .fetch_all(&self.pool)
            .await
            .map_err(storage)?;
        rows.iter()
            .map(|d| serde_json::from_str(d).map_err(storage))
            .collect()
    }

    async fn triage(
        &self,
        issues: &[IssueRef],
        step: TriageStep,
        by: AgentId,
    ) -> Result<(Vec<TriageRecord>, Option<Lesson>), CoreError> {
        // Write lock first, as in `delete_run`: this reads, then writes.
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(storage)?;
        let mut records = Vec::with_capacity(issues.len());
        let mut fresh: Vec<IssueRef> = Vec::new();
        for issue in issues {
            let earlier: Option<String> =
                sqlx::query_scalar("SELECT data FROM issue_triage WHERE run_id = ?1 AND key = ?2")
                    .bind(issue.run_id.to_string())
                    .bind(&issue.key)
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(storage)?;
            match earlier {
                Some(data) => records.push(serde_json::from_str(&data).map_err(storage)?),
                None if !fresh.contains(issue) => fresh.push(issue.clone()),
                None => {}
            }
        }
        if fresh.is_empty() {
            // A retry of a step that went through: hand back what it did.
            tx.rollback().await.map_err(storage)?;
            let lesson = match records.first().map(|r: &TriageRecord| &r.triage) {
                Some(Triage::Lesson { lesson_id } | Triage::Merged { lesson_id }) => {
                    Some(self.get_lesson(lesson_id).await?)
                }
                _ => None,
            };
            return Ok((records, lesson));
        }
        let (triage, lesson) = match step {
            TriageStep::Create(mut lesson) => {
                lesson.sources = fresh.clone();
                insert_lesson(&mut tx, &lesson, true).await?;
                let triage = Triage::Lesson {
                    lesson_id: lesson.id.clone(),
                };
                (triage, Some(lesson))
            }
            TriageStep::Merge(mut lesson) => {
                let stored: Option<String> =
                    sqlx::query_scalar("SELECT id FROM lessons WHERE id = ?")
                        .bind(&lesson.id)
                        .fetch_optional(&mut *tx)
                        .await
                        .map_err(storage)?;
                if stored.is_none() {
                    return Err(CoreError::NotFound {
                        kind: "lesson",
                        id: lesson.id,
                    });
                }
                for issue in &fresh {
                    if !lesson.sources.contains(issue) {
                        lesson.sources.push(issue.clone());
                    }
                }
                insert_lesson(&mut tx, &lesson, false).await?;
                let triage = Triage::Merged {
                    lesson_id: lesson.id.clone(),
                };
                (triage, Some(lesson))
            }
            TriageStep::Keep { why } => (Triage::Kept { why }, None),
        };
        let at = Utc::now();
        for issue in fresh {
            let record = TriageRecord {
                issue,
                triage: triage.clone(),
                by,
                at,
            };
            sqlx::query("INSERT INTO issue_triage (run_id, key, data) VALUES (?1, ?2, ?3)")
                .bind(record.issue.run_id.to_string())
                .bind(&record.issue.key)
                .bind(serde_json::to_string(&record).map_err(storage)?)
                .execute(&mut *tx)
                .await
                .map_err(storage)?;
            records.push(record);
        }
        tx.commit().await.map_err(storage)?;
        Ok((records, lesson))
    }

    async fn list_triage(&self, run: RunId) -> Result<Vec<TriageRecord>, CoreError> {
        let rows: Vec<String> =
            sqlx::query_scalar("SELECT data FROM issue_triage WHERE run_id = ? ORDER BY key")
                .bind(run.to_string())
                .fetch_all(&self.pool)
                .await
                .map_err(storage)?;
        rows.iter()
            .map(|d| serde_json::from_str(d).map_err(storage))
            .collect()
    }

    async fn get_lesson(&self, id: &str) -> Result<Lesson, CoreError> {
        let data: Option<String> = sqlx::query_scalar("SELECT data FROM lessons WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await
            .map_err(storage)?;
        match data {
            Some(d) => serde_json::from_str(&d).map_err(storage),
            None => Err(CoreError::NotFound {
                kind: "lesson",
                id: id.to_owned(),
            }),
        }
    }

    async fn update_lesson(&self, lesson: &Lesson) -> Result<(), CoreError> {
        // Acquire the write lock before reading, avoiding a failed WAL snapshot upgrade.
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(storage)?;
        let stored: Option<String> = sqlx::query_scalar("SELECT id FROM lessons WHERE id = ?")
            .bind(&lesson.id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(storage)?;
        if stored.is_none() {
            return Err(CoreError::NotFound {
                kind: "lesson",
                id: lesson.id.clone(),
            });
        }
        insert_lesson(&mut tx, lesson, false).await?;
        tx.commit().await.map_err(storage)
    }

    async fn list_lessons(&self, project: &str) -> Result<Vec<Lesson>, CoreError> {
        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT data FROM lessons WHERE project_id = ? ORDER BY created_at DESC",
        )
        .bind(project)
        .fetch_all(&self.pool)
        .await
        .map_err(storage)?;
        rows.iter()
            .map(|d| serde_json::from_str(d).map_err(storage))
            .collect()
    }

    async fn search_lessons(
        &self,
        project: &str,
        terms: &[String],
        superseded: bool,
        limit: usize,
    ) -> Result<Vec<Lesson>, CoreError> {
        let terms: Vec<&str> = terms
            .iter()
            .map(|t| t.trim())
            .filter(|t| !t.is_empty())
            .collect();
        if terms.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        // Trigrams need three characters; shorter terms ("代理") are looked up as substrings.
        let (long, short): (Vec<&str>, Vec<&str>) =
            terms.into_iter().partition(|t| t.chars().count() >= 3);
        let mut found: Vec<String> = Vec::new();
        if !long.is_empty() {
            let query = long
                .iter()
                .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
                .collect::<Vec<_>>()
                .join(" OR ");
            let rows: Vec<String> = sqlx::query_scalar(
                "SELECT l.data FROM lessons_fts f JOIN lessons l ON l.id = f.id
                 WHERE lessons_fts MATCH ?1 AND l.project_id = ?2
                   AND (l.status != 'superseded' OR ?4)
                 ORDER BY bm25(lessons_fts) LIMIT ?3",
            )
            .bind(query)
            .bind(project)
            .bind(limit as i64)
            .bind(superseded)
            .fetch_all(&self.pool)
            .await
            .map_err(storage)?;
            found.extend(rows);
        }
        for term in short {
            if found.len() >= limit {
                break;
            }
            let pattern = format!(
                "%{}%",
                term.replace('\\', "\\\\")
                    .replace('%', "\\%")
                    .replace('_', "\\_")
            );
            let rows: Vec<String> = sqlx::query_scalar(
                "SELECT l.data FROM lessons_fts f JOIN lessons l ON l.id = f.id
                 WHERE l.project_id = ?1 AND (l.status != 'superseded' OR ?4)
                   AND (f.title LIKE ?2 ESCAPE '\\' OR f.symptom LIKE ?2 ESCAPE '\\'
                        OR f.keywords LIKE ?2 ESCAPE '\\' OR f.resolution LIKE ?2 ESCAPE '\\')
                 ORDER BY l.created_at DESC LIMIT ?3",
            )
            .bind(project)
            .bind(pattern)
            .bind(limit as i64)
            .bind(superseded)
            .fetch_all(&self.pool)
            .await
            .map_err(storage)?;
            for row in rows {
                if !found.contains(&row) {
                    found.push(row);
                }
            }
        }
        found.truncate(limit);
        found
            .iter()
            .map(|d| serde_json::from_str(d).map_err(storage))
            .collect()
    }

    async fn expertise_put(&self, entry: &ExpertiseEntry) -> Result<(), CoreError> {
        let mut tx = self.pool.begin().await.map_err(storage)?;
        insert_expertise(&mut tx, entry).await?;
        tx.commit().await.map_err(storage)
    }

    async fn expertise_get(&self, id: &str) -> Result<ExpertiseEntry, CoreError> {
        let data: Option<String> =
            sqlx::query_scalar("SELECT data FROM expertise_entries WHERE id = ?")
                .bind(id)
                .fetch_optional(&self.pool)
                .await
                .map_err(storage)?;
        match data {
            Some(d) => serde_json::from_str(&d).map_err(storage),
            None => Err(CoreError::NotFound {
                kind: "expertise entry",
                id: id.to_owned(),
            }),
        }
    }

    async fn expertise_list(
        &self,
        owner_kind: OwnerKind,
        owner_id: &str,
        domain: Option<&str>,
    ) -> Result<Vec<ExpertiseEntry>, CoreError> {
        let rows: Vec<String> = match domain {
            Some(domain) => sqlx::query_scalar(
                "SELECT data FROM expertise_entries
                     WHERE owner_kind = ?1 AND owner_id = ?2 AND domain = ?3
                     ORDER BY updated_at DESC",
            )
            .bind(enum_str(&owner_kind)?)
            .bind(owner_id)
            .bind(domain)
            .fetch_all(&self.pool)
            .await
            .map_err(storage)?,
            None => sqlx::query_scalar(
                "SELECT data FROM expertise_entries
                 WHERE owner_kind = ?1 AND owner_id = ?2 ORDER BY updated_at DESC",
            )
            .bind(enum_str(&owner_kind)?)
            .bind(owner_id)
            .fetch_all(&self.pool)
            .await
            .map_err(storage)?,
        };
        rows.iter()
            .map(|d| serde_json::from_str(d).map_err(storage))
            .collect()
    }

    async fn expertise_search(
        &self,
        owners: &[(OwnerKind, String)],
        terms: &[String],
        limit: usize,
    ) -> Result<Vec<ExpertiseEntry>, CoreError> {
        let terms: Vec<&str> = terms
            .iter()
            .map(|t| t.trim())
            .filter(|t| !t.is_empty())
            .collect();
        if terms.is_empty() || limit == 0 || owners.is_empty() {
            return Ok(Vec::new());
        }
        // Only entries of these owners; history (superseded) is not searched.
        let owner_clause = owners
            .iter()
            .enumerate()
            .map(|(i, _)| {
                let kind = 2 + i * 2;
                format!("(e.owner_kind = ?{kind} AND e.owner_id = ?{})", kind + 1)
            })
            .collect::<Vec<_>>()
            .join(" OR ");
        let limit_at = 2 + owners.len() * 2;
        // Trigrams need three characters; shorter terms ("代理") are looked up as substrings.
        let (long, short): (Vec<&str>, Vec<&str>) =
            terms.into_iter().partition(|t| t.chars().count() >= 3);
        let mut found: Vec<String> = Vec::new();
        if !long.is_empty() {
            let query = long
                .iter()
                .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
                .collect::<Vec<_>>()
                .join(" OR ");
            let sql = format!(
                "SELECT e.data FROM expertise_fts f JOIN expertise_entries e ON e.id = f.id
                 WHERE expertise_fts MATCH ?1 AND e.status != 'superseded' AND ({owner_clause})
                 ORDER BY bm25(expertise_fts) LIMIT ?{limit_at}"
            );
            let mut q = sqlx::query_scalar(sqlx::AssertSqlSafe(sql.as_str())).bind(query);
            for (kind, owner_id) in owners {
                q = q.bind(enum_str(kind)?).bind(owner_id);
            }
            let rows: Vec<String> = q
                .bind(limit as i64)
                .fetch_all(&self.pool)
                .await
                .map_err(storage)?;
            found.extend(rows);
        }
        for term in short {
            if found.len() >= limit {
                break;
            }
            let pattern = format!(
                "%{}%",
                term.replace('\\', "\\\\")
                    .replace('%', "\\%")
                    .replace('_', "\\_")
            );
            let sql = format!(
                "SELECT e.data FROM expertise_fts f JOIN expertise_entries e ON e.id = f.id
                 WHERE e.status != 'superseded' AND ({owner_clause})
                   AND (f.title LIKE ?1 ESCAPE '\\' OR f.domain LIKE ?1 ESCAPE '\\'
                        OR f.applies_when LIKE ?1 ESCAPE '\\' OR f.text LIKE ?1 ESCAPE '\\')
                 ORDER BY e.updated_at DESC LIMIT ?{limit_at}"
            );
            let mut q = sqlx::query_scalar(sqlx::AssertSqlSafe(sql.as_str())).bind(pattern);
            for (kind, owner_id) in owners {
                q = q.bind(enum_str(kind)?).bind(owner_id);
            }
            let rows: Vec<String> = q
                .bind(limit as i64)
                .fetch_all(&self.pool)
                .await
                .map_err(storage)?;
            for row in rows {
                if !found.contains(&row) {
                    found.push(row);
                }
            }
        }
        found.truncate(limit);
        found
            .iter()
            .map(|d| serde_json::from_str(d).map_err(storage))
            .collect()
    }

    async fn expertise_delete(&self, id: &str) -> Result<(), CoreError> {
        let mut tx = self.pool.begin().await.map_err(storage)?;
        let result = sqlx::query("DELETE FROM expertise_entries WHERE id = ?")
            .bind(id)
            .execute(&mut *tx)
            .await
            .map_err(storage)?;
        if result.rows_affected() == 0 {
            return Err(CoreError::NotFound {
                kind: "expertise entry",
                id: id.to_owned(),
            });
        }
        sqlx::query("DELETE FROM expertise_fts WHERE id = ?")
            .bind(id)
            .execute(&mut *tx)
            .await
            .map_err(storage)?;
        tx.commit().await.map_err(storage)
    }

    async fn candidate_put(&self, candidate: &Candidate) -> Result<(), CoreError> {
        let status = enum_str(&candidate.status)?;
        sqlx::query(
            "INSERT INTO expertise_candidates (id, owner_kind, owner_id, status, created_at, data)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(id) DO UPDATE SET owner_kind = ?2, owner_id = ?3, status = ?4,
                 created_at = ?5, data = ?6",
        )
        .bind(&candidate.id)
        .bind(enum_str(&candidate.owner_kind)?)
        .bind(&candidate.owner_id)
        .bind(status)
        .bind(candidate.created_at.to_rfc3339())
        .bind(serde_json::to_string(candidate).map_err(storage)?)
        .execute(&self.pool)
        .await
        .map_err(storage)?;
        Ok(())
    }

    async fn candidate_list(
        &self,
        owner: Option<(OwnerKind, String)>,
        status: Option<CandidateStatus>,
    ) -> Result<Vec<Candidate>, CoreError> {
        let mut sql = String::from("SELECT data FROM expertise_candidates WHERE 1 = 1");
        let mut at = 1;
        if owner.is_some() {
            sql.push_str(&format!(
                " AND owner_kind = ?{} AND owner_id = ?{}",
                at,
                at + 1
            ));
            at += 2;
        }
        if status.is_some() {
            sql.push_str(&format!(" AND status = ?{at}"));
        }
        sql.push_str(" ORDER BY created_at");

        let mut q = sqlx::query_scalar(sqlx::AssertSqlSafe(sql.as_str()));
        if let Some((kind, id)) = &owner {
            q = q.bind(enum_str(kind)?).bind(id);
        }
        if let Some(status) = status {
            q = q.bind(enum_str(&status)?);
        }
        let rows: Vec<String> = q.fetch_all(&self.pool).await.map_err(storage)?;
        rows.iter()
            .map(|d| serde_json::from_str(d).map_err(storage))
            .collect()
    }

    async fn candidate_set_status(
        &self,
        id: &str,
        status: CandidateStatus,
    ) -> Result<(), CoreError> {
        let data: Option<String> =
            sqlx::query_scalar("SELECT data FROM expertise_candidates WHERE id = ?")
                .bind(id)
                .fetch_optional(&self.pool)
                .await
                .map_err(storage)?;
        let Some(data) = data else {
            return Err(CoreError::NotFound {
                kind: "expertise candidate",
                id: id.to_owned(),
            });
        };
        let mut candidate: Candidate = serde_json::from_str(&data).map_err(storage)?;
        candidate.status = status;
        if status != CandidateStatus::Pending {
            candidate.decided_at = Some(Utc::now());
        }
        sqlx::query("UPDATE expertise_candidates SET status = ?2, data = ?3 WHERE id = ?1")
            .bind(id)
            .bind(enum_str(&status)?)
            .bind(serde_json::to_string(&candidate).map_err(storage)?)
            .execute(&self.pool)
            .await
            .map_err(storage)?;
        Ok(())
    }

    async fn usage_record(&self, usage: &UsageRecord) -> Result<(), CoreError> {
        let outcome = match usage.outcome {
            Some(o) => Some(enum_str(&o)?),
            None => None,
        };
        sqlx::query(
            "INSERT INTO expertise_usage (id, entry_id, task_id, outcome, at, data)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(id) DO UPDATE SET entry_id = ?2, task_id = ?3, outcome = ?4, at = ?5,
                 data = ?6",
        )
        .bind(&usage.id)
        .bind(&usage.entry_id)
        .bind(usage.task_id.map(|t| t.to_string()).unwrap_or_default())
        .bind(outcome)
        .bind(usage.at.to_rfc3339())
        .bind(serde_json::to_string(usage).map_err(storage)?)
        .execute(&self.pool)
        .await
        .map_err(storage)?;
        Ok(())
    }

    async fn usage_set_outcome(
        &self,
        task: TaskId,
        outcome: UsageOutcome,
    ) -> Result<usize, CoreError> {
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(storage)?;
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT id, data FROM expertise_usage WHERE task_id = ?1 AND outcome IS NULL",
        )
        .bind(task.to_string())
        .fetch_all(&mut *tx)
        .await
        .map_err(storage)?;
        for (id, data) in &rows {
            let mut usage: UsageRecord = serde_json::from_str(data).map_err(storage)?;
            usage.outcome = Some(outcome);
            sqlx::query("UPDATE expertise_usage SET outcome = ?2, data = ?3 WHERE id = ?1")
                .bind(id)
                .bind(enum_str(&outcome)?)
                .bind(serde_json::to_string(&usage).map_err(storage)?)
                .execute(&mut *tx)
                .await
                .map_err(storage)?;
        }
        tx.commit().await.map_err(storage)?;
        Ok(rows.len())
    }

    async fn usage_merged_domains(&self) -> Result<Vec<(AgentId, String, u32)>, CoreError> {
        let rows: Vec<(String, String, i64)> = sqlx::query_as(
            "SELECT json_extract(u.data, '$.agent') AS agent, e.domain, COUNT(DISTINCT u.task_id)
             FROM expertise_usage u JOIN expertise_entries e ON e.id = u.entry_id
             WHERE u.outcome = 'merged_first_try' AND json_extract(u.data, '$.agent') IS NOT NULL
             GROUP BY agent, e.domain",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(storage)?;
        Ok(rows
            .into_iter()
            .filter_map(|(agent, domain, n)| Some((agent.parse().ok()?, domain, n as u32)))
            .collect())
    }

    async fn usage_list(
        &self,
        entry: Option<&str>,
        task: Option<TaskId>,
    ) -> Result<Vec<UsageRecord>, CoreError> {
        let mut sql = String::from("SELECT data FROM expertise_usage WHERE 1 = 1");
        let mut at = 1;
        if entry.is_some() {
            sql.push_str(&format!(" AND entry_id = ?{at}"));
            at += 1;
        }
        if task.is_some() {
            sql.push_str(&format!(" AND task_id = ?{at}"));
        }
        sql.push_str(" ORDER BY at");
        let mut q = sqlx::query_scalar(sqlx::AssertSqlSafe(sql.as_str()));
        if let Some(entry) = entry {
            q = q.bind(entry);
        }
        if let Some(task) = task {
            q = q.bind(task.to_string());
        }
        let rows: Vec<String> = q.fetch_all(&self.pool).await.map_err(storage)?;
        rows.iter()
            .map(|d| serde_json::from_str(d).map_err(storage))
            .collect()
    }

    async fn put_human_item(&self, item: &HumanItem) -> Result<(), CoreError> {
        sqlx::query(
            "INSERT INTO human_items (id, status, created_at, data) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(id) DO UPDATE SET status = ?2, data = ?4",
        )
        .bind(&item.id)
        .bind(
            serde_json::to_value(item.status)
                .map_err(storage)?
                .as_str()
                .unwrap_or_default()
                .to_owned(),
        )
        .bind(item.created_at.to_rfc3339())
        .bind(serde_json::to_string(item).map_err(storage)?)
        .execute(&self.pool)
        .await
        .map_err(storage)?;
        Ok(())
    }

    async fn get_human_item(&self, id: &str) -> Result<HumanItem, CoreError> {
        let data: Option<String> = sqlx::query_scalar("SELECT data FROM human_items WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await
            .map_err(storage)?;
        match data {
            Some(d) => serde_json::from_str(&d).map_err(storage),
            None => Err(CoreError::NotFound {
                kind: "question",
                id: id.to_owned(),
            }),
        }
    }

    async fn list_human_items(&self, open_only: bool) -> Result<Vec<HumanItem>, CoreError> {
        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT data FROM human_items WHERE ?1 = 0 OR status = 'open' ORDER BY created_at DESC LIMIT 500",
        )
        .bind(open_only)
        .fetch_all(&self.pool)
        .await
        .map_err(storage)?;
        rows.iter()
            .map(|d| serde_json::from_str(d).map_err(storage))
            .collect()
    }

    async fn find_message(
        &self,
        id: MessageId,
    ) -> Result<Option<(Option<MessageId>, String)>, CoreError> {
        let row: Option<(Option<String>, String)> = sqlx::query_as(
            "SELECT json_extract(data, '$.thread'), json_extract(data, '$.text') FROM events
             WHERE type = 'agent.input' AND json_extract(data, '$.message_id') = ?1
             ORDER BY seq DESC LIMIT 1",
        )
        .bind(id.to_string())
        .fetch_optional(&self.pool)
        .await
        .map_err(storage)?;
        Ok(row.map(|(thread, text)| (thread.and_then(|t| t.parse().ok()), text)))
    }

    async fn last_session_id(&self, agent: AgentId) -> Result<Option<String>, CoreError> {
        let row: Option<(String,)> = sqlx::query_as(
            "SELECT json_extract(data, '$.session_id') FROM events
             WHERE type = 'agent.session_started' AND json_extract(data, '$.id') = ?1
             ORDER BY seq DESC LIMIT 1",
        )
        .bind(agent.to_string())
        .fetch_optional(&self.pool)
        .await
        .map_err(storage)?;
        Ok(row.map(|(id,)| id))
    }

    async fn agent_events(
        &self,
        agent: AgentId,
        after: u64,
        limit: u32,
    ) -> Result<Vec<Event>, CoreError> {
        sqlx::query("SELECT seq,id,ts,schema,type,data FROM events WHERE seq > ?1 AND event_agent = ?2 ORDER BY seq LIMIT ?3")
        .bind(after as i64)
        .bind(agent.to_string())
        .bind(i64::from(limit))
        .fetch_all(&self.pool)
        .await
        .map_err(storage)?
        .iter()
        .map(event_from_row)
        .collect()
    }

    async fn active_window(&self,agent:AgentId)->Result<usize,CoreError>{
        let depth=sqlx::query_scalar::<_,i64>("SELECT (SELECT max(ordinal) FROM history_turns WHERE agent=c.agent)-t.ordinal+1 FROM history_cursor c JOIN history_turns t ON c.running=t.seq WHERE c.agent=?").bind(agent.to_string()).fetch_optional(&self.pool).await.map_err(storage)?;
        Ok(depth.unwrap_or(0) as usize)
    }

    async fn transcript_window(&self,agent:AgentId,head:u64,limit:usize,before:Option<MessageId>,target:Option<MessageId>,tool:Option<&str>) -> Result<Option<(Vec<crossagents_core::store::TranscriptEntry>,usize,bool)>,CoreError>{
        self.history_window(agent,head,limit,before,target,tool).await.map(Some)
    }
    async fn transcript_index(
        &self,
        agent: AgentId,
        head: u64,
        tool: Option<&str>,
    ) -> Result<Option<Vec<crossagents_core::store::TranscriptEntry>>, CoreError> {
        let rows = match tool {
            // Otherwise SQLite can favor ORDER BY seq and walk the entire session
            // twice. Sort just the boundaries and the matching tool's headers.
            Some(tool) => sqlx::query(
                "SELECT seq,type,event_ref,NULL AS tool_payload FROM events INDEXED BY events_agent_kind
                   WHERE event_agent = ?1 AND seq <= ?2 AND type IN ('agent.input','agent.turn_started','agent.turn_completed')
                 UNION ALL
                 SELECT seq,type,event_ref,NULL AS tool_payload FROM events INDEXED BY events_agent_kind
                   WHERE event_agent = ?1 AND seq <= ?2 AND type IN ('agent.tool_call','agent.tool_output','agent.tool_detail') AND event_ref = ?3
                 ORDER BY seq")
                .bind(agent.to_string()).bind(head as i64).bind(tool).fetch_all(&self.pool).await,
            None => sqlx::query("SELECT seq,type,event_ref,tool_payload FROM events
                                  WHERE event_agent = ? AND seq <= ? ORDER BY seq")
                .bind(agent.to_string()).bind(head as i64).fetch_all(&self.pool).await,
        }.map_err(storage)?;
        rows.into_iter()
            .map(|row| {
                Ok(crossagents_core::store::TranscriptEntry {
                    seq: row.try_get::<i64, _>("seq").map_err(storage)? as u64,
                    kind: row.try_get("type").map_err(storage)?,
                    reference: row.try_get("event_ref").map_err(storage)?,
                    has_payload: row
                        .try_get::<Option<bool>, _>("tool_payload")
                        .map_err(storage)?
                        .unwrap_or(false),
                })
            })
            .collect::<Result<Vec<_>, CoreError>>()
            .map(Some)
    }

    async fn events_by_seq(&self, seqs: &[u64]) -> Result<Vec<Event>, CoreError> {
        sqlx::query(
            "SELECT seq,id,ts,schema,type,data FROM events
                     WHERE seq IN (SELECT value FROM json_each(?)) ORDER BY seq",
        )
        .bind(serde_json::to_string(seqs).map_err(storage)?)
        .fetch_all(&self.pool)
        .await
        .map_err(storage)?
        .iter()
        .map(event_from_row)
        .collect()
    }

    async fn latest_agent_usage(&self, agent: AgentId) -> Result<Option<Event>, CoreError> {
        sqlx::query("SELECT seq,id,ts,schema,type,data FROM events WHERE event_agent = ? AND type = 'agent.usage' AND event_ref IS NULL ORDER BY seq DESC LIMIT 1")
            .bind(agent.to_string()).fetch_optional(&self.pool).await.map_err(storage)?.as_ref().map(event_from_row).transpose()
    }

    async fn insert_work(&self, work: &crossagents_core::Work) -> Result<(), CoreError> {
        sqlx::query("INSERT INTO works (id, created_at, updated_at, data) VALUES (?, ?, ?, ?)")
            .bind(work.id.to_string())
            .bind(work.created_at.to_rfc3339())
            .bind(work.updated_at.to_rfc3339())
            .bind(serde_json::to_string(work).map_err(storage)?)
            .execute(&self.pool)
            .await
            .map_err(storage)?;
        Ok(())
    }

    async fn get_work(
        &self,
        id: crossagents_core::WorkId,
    ) -> Result<crossagents_core::Work, CoreError> {
        let data: Option<String> = sqlx::query_scalar("SELECT data FROM works WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&self.pool)
            .await
            .map_err(storage)?;
        let data = data.ok_or_else(|| CoreError::NotFound {
            kind: "work",
            id: id.to_string(),
        })?;
        serde_json::from_str(&data).map_err(storage)
    }

    async fn list_works(&self) -> Result<Vec<crossagents_core::Work>, CoreError> {
        let rows: Vec<String> =
            sqlx::query_scalar("SELECT data FROM works ORDER BY updated_at DESC, id DESC")
                .fetch_all(&self.pool)
                .await
                .map_err(storage)?;
        rows.iter()
            .map(|d| serde_json::from_str(d).map_err(storage))
            .collect()
    }

    async fn update_work(&self, work: &crossagents_core::Work) -> Result<(), CoreError> {
        let result = sqlx::query("UPDATE works SET updated_at = ?, data = ? WHERE id = ?")
            .bind(work.updated_at.to_rfc3339())
            .bind(serde_json::to_string(work).map_err(storage)?)
            .bind(work.id.to_string())
            .execute(&self.pool)
            .await
            .map_err(storage)?;
        if result.rows_affected() == 0 {
            return Err(CoreError::NotFound {
                kind: "work",
                id: work.id.to_string(),
            });
        }
        Ok(())
    }

    async fn insert_run(&self, run: &Run) -> Result<(), CoreError> {
        sqlx::query(
            "INSERT INTO runs (id, status, created_at, updated_at, data) VALUES (?, ?, ?, ?, ?)",
        )
        .bind(run.id.to_string())
        .bind(enum_str(&run.status)?)
        .bind(run.created_at.to_rfc3339())
        .bind(run.updated_at.to_rfc3339())
        .bind(serde_json::to_string(run).map_err(storage)?)
        .execute(&self.pool)
        .await
        .map_err(storage)?;
        Ok(())
    }

    async fn get_run(&self, id: RunId) -> Result<Run, CoreError> {
        let data: Option<String> = sqlx::query_scalar("SELECT data FROM runs WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&self.pool)
            .await
            .map_err(storage)?;
        let data = data.ok_or_else(|| CoreError::NotFound {
            kind: "run",
            id: id.to_string(),
        })?;
        serde_json::from_str(&data).map_err(storage)
    }

    async fn list_runs(&self) -> Result<Vec<Run>, CoreError> {
        let rows: Vec<String> =
            sqlx::query_scalar("SELECT data FROM runs ORDER BY created_at DESC, id DESC")
                .fetch_all(&self.pool)
                .await
                .map_err(storage)?;
        rows.iter()
            .map(|d| serde_json::from_str(d).map_err(storage))
            .collect()
    }

    async fn update_run(&self, run: &Run) -> Result<(), CoreError> {
        let result =
            sqlx::query("UPDATE runs SET status = ?, updated_at = ?, data = ? WHERE id = ?")
                .bind(enum_str(&run.status)?)
                .bind(run.updated_at.to_rfc3339())
                .bind(serde_json::to_string(run).map_err(storage)?)
                .bind(run.id.to_string())
                .execute(&self.pool)
                .await
                .map_err(storage)?;
        if result.rows_affected() == 0 {
            return Err(CoreError::NotFound {
                kind: "run",
                id: run.id.to_string(),
            });
        }
        Ok(())
    }

    /// Deletes the run, its tasks, and the human items and notes that name it, in one
    /// transaction (docs/tasks/R1.md §3.3). Its `run_history` row stays, marked deleted: the
    /// workspace's history outlives the run. `tasks` are deleted explicitly rather than by
    /// `ON DELETE CASCADE`: a connection need not have `foreign_keys` on. Events stay.
    async fn delete_run(&self, id: RunId) -> Result<(), CoreError> {
        // Takes the write lock first: a deferred transaction that reads and then writes is
        // refused outright (SQLITE_BUSY_SNAPSHOT) when another connection wrote in between,
        // as an agent let go just before the delete does.
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(storage)?;
        let exists: Option<String> = sqlx::query_scalar("SELECT id FROM runs WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&mut *tx)
            .await
            .map_err(storage)?;
        if exists.is_none() {
            return Err(CoreError::NotFound {
                kind: "run",
                id: id.to_string(),
            });
        }
        // human_items has no run column; the record is JSON.
        sqlx::query("DELETE FROM human_items WHERE json_extract(data, '$.run_id') = ?")
            .bind(id.to_string())
            .execute(&mut *tx)
            .await
            .map_err(storage)?;
        // How its issues were sorted goes with them; lessons made of them stay.
        sqlx::query("DELETE FROM issue_triage WHERE run_id = ?")
            .bind(id.to_string())
            .execute(&mut *tx)
            .await
            .map_err(storage)?;
        // '' is a team note, so it never matches a run id.
        sqlx::query("DELETE FROM notes WHERE run_id = ?")
            .bind(id.to_string())
            .execute(&mut *tx)
            .await
            .map_err(storage)?;
        // The run's own claims; another run's on the same agents are not touched.
        sqlx::query("DELETE FROM agent_claims WHERE run_id = ?")
            .bind(id.to_string())
            .execute(&mut *tx)
            .await
            .map_err(storage)?;
        sqlx::query("DELETE FROM tasks WHERE run_id = ?")
            .bind(id.to_string())
            .execute(&mut *tx)
            .await
            .map_err(storage)?;
        // What the run did in its workspace stays, marked as a run that is gone.
        sqlx::query("UPDATE run_history SET deleted = 1 WHERE run_id = ?")
            .bind(id.to_string())
            .execute(&mut *tx)
            .await
            .map_err(storage)?;
        sqlx::query("DELETE FROM runs WHERE id = ?")
            .bind(id.to_string())
            .execute(&mut *tx)
            .await
            .map_err(storage)?;
        tx.commit().await.map_err(storage)?;
        Ok(())
    }

    async fn upsert_run_history(
        &self,
        history: &crossagents_core::RunHistory,
    ) -> Result<(), CoreError> {
        // The deleted flag is the store's, not the record's: a later write never brings a
        // deleted run back. `ended_at` keeps the first time the run ended.
        sqlx::query(
            "INSERT INTO run_history (run_id, work_id, repo, status, deleted, created_at, ended_at, data)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(run_id) DO UPDATE SET
                 work_id = excluded.work_id,
                 repo = excluded.repo,
                 status = excluded.status,
                 created_at = excluded.created_at,
                 ended_at = COALESCE(run_history.ended_at, excluded.ended_at),
                 data = excluded.data",
        )
        .bind(history.run_id.to_string())
        .bind(history.work_id.map(|id| id.to_string()))
        .bind(history.repo.to_string_lossy().into_owned())
        .bind(enum_str(&history.status)?)
        .bind(i64::from(history.deleted))
        .bind(history.created_at.to_rfc3339())
        .bind(history.ended_at.map(|t| t.to_rfc3339()))
        .bind(serde_json::to_string(history).map_err(storage)?)
        .execute(&self.pool)
        .await
        .map_err(storage)?;
        Ok(())
    }

    async fn list_run_history(
        &self,
        repo: Option<&Path>,
    ) -> Result<Vec<crossagents_core::RunHistory>, CoreError> {
        let rows: Vec<(String, i64, Option<String>)> = match repo {
            Some(repo) => {
                sqlx::query_as(
                    "SELECT data, deleted, ended_at FROM run_history WHERE repo = ?
                     ORDER BY created_at DESC, run_id DESC",
                )
                .bind(repo.to_string_lossy().into_owned())
                .fetch_all(&self.pool)
                .await
            }
            None => {
                sqlx::query_as(
                    "SELECT data, deleted, ended_at FROM run_history
                     ORDER BY created_at DESC, run_id DESC",
                )
                .fetch_all(&self.pool)
                .await
            }
        }
        .map_err(storage)?;
        // The columns, not the JSON, say whether the run is gone and when it first ended:
        // later writes leave both alone.
        rows.iter()
            .map(|(data, deleted, ended_at)| {
                let mut history: crossagents_core::RunHistory =
                    serde_json::from_str(data).map_err(storage)?;
                history.deleted = *deleted != 0;
                history.ended_at = match ended_at {
                    Some(ended) => Some(time_from(ended)?),
                    None => None,
                };
                Ok(history)
            })
            .collect()
    }

    async fn insert_task(&self, task: &Task) -> Result<(), CoreError> {
        sqlx::query(
            "INSERT INTO tasks (id, run_id, status, created_at, updated_at, data)
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(task.id.to_string())
        .bind(task.run_id.to_string())
        .bind(enum_str(&task.status)?)
        .bind(task.created_at.to_rfc3339())
        .bind(task.updated_at.to_rfc3339())
        .bind(serde_json::to_string(task).map_err(storage)?)
        .execute(&self.pool)
        .await
        .map_err(storage)?;
        Ok(())
    }

    async fn get_task(&self, id: TaskId) -> Result<Task, CoreError> {
        let data: Option<String> = sqlx::query_scalar("SELECT data FROM tasks WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&self.pool)
            .await
            .map_err(storage)?;
        let data = data.ok_or_else(|| CoreError::NotFound {
            kind: "task",
            id: id.to_string(),
        })?;
        serde_json::from_str(&data).map_err(storage)
    }

    async fn list_tasks(&self, run_id: RunId) -> Result<Vec<Task>, CoreError> {
        // Ids are UUID v7, so ordering by id is creation order.
        let rows: Vec<String> =
            sqlx::query_scalar("SELECT data FROM tasks WHERE run_id = ? ORDER BY id")
                .bind(run_id.to_string())
                .fetch_all(&self.pool)
                .await
                .map_err(storage)?;
        rows.iter()
            .map(|d| serde_json::from_str(d).map_err(storage))
            .collect()
    }

    async fn update_task(&self, task: &Task) -> Result<(), CoreError> {
        let result =
            sqlx::query("UPDATE tasks SET status = ?, updated_at = ?, data = ? WHERE id = ?")
                .bind(enum_str(&task.status)?)
                .bind(task.updated_at.to_rfc3339())
                .bind(serde_json::to_string(task).map_err(storage)?)
                .bind(task.id.to_string())
                .execute(&self.pool)
                .await
                .map_err(storage)?;
        if result.rows_affected() == 0 {
            return Err(CoreError::NotFound {
                kind: "task",
                id: task.id.to_string(),
            });
        }
        Ok(())
    }

    async fn insert_device(
        &self,
        d: &crossagents_core::Device,
        hash: &str,
    ) -> Result<(), CoreError> {
        let result = sqlx::query(
            "INSERT INTO devices (id,name,kind,level,token_hash,created_at,os) VALUES (?,?,?,?,?,?,?)",
        )
        .bind(&d.id)
        .bind(&d.name)
        .bind(
            serde_json::to_value(d.kind)
                .map_err(storage)?
                .as_str()
                .unwrap(),
        )
        .bind(
            serde_json::to_value(d.level)
                .map_err(storage)?
                .as_str()
                .unwrap(),
        )
        .bind(hash)
        .bind(d.created_at.to_rfc3339())
        .bind(d.os.map(|os| os.word()))
        .execute(&self.pool)
        .await;
        match result {
            Ok(_) => Ok(()),
            Err(sqlx::Error::Database(e)) if e.is_unique_violation() => Err(CoreError::Conflict(
                if e.message().contains("devices.token_hash") {
                    "device token hash already exists".into()
                } else if e.message().contains("devices.name") {
                    format!("device name {:?} already exists", d.name)
                } else {
                    format!("device id {:?} already exists", d.id)
                },
            )),
            Err(e) => Err(storage(e)),
        }
    }
    async fn list_devices(&self) -> Result<Vec<crossagents_core::Device>, CoreError> {
        sqlx::query("SELECT * FROM devices ORDER BY created_at, id")
            .fetch_all(&self.pool)
            .await
            .map_err(storage)?
            .into_iter()
            .map(device_row)
            .collect()
    }
    async fn device_by_hash(
        &self,
        hash: &str,
    ) -> Result<Option<crossagents_core::Device>, CoreError> {
        sqlx::query("SELECT * FROM devices WHERE token_hash = ? AND revoked_at IS NULL")
            .bind(hash)
            .fetch_optional(&self.pool)
            .await
            .map_err(storage)?
            .map(device_row)
            .transpose()
    }
    async fn revoke_device(&self, id: &str) -> Result<(crossagents_core::Device, bool), CoreError> {
        let row = sqlx::query(
            "UPDATE devices SET revoked_at = ? WHERE id = ? AND revoked_at IS NULL RETURNING *",
        )
        .bind(Utc::now().to_rfc3339())
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(storage)?;
        if let Some(row) = row {
            let _ = sqlx::query("DELETE FROM node_snapshots WHERE device_id = ?")
                .bind(id)
                .execute(&self.pool)
                .await;
            return Ok((device_row(row)?, true));
        }
        let row = sqlx::query("SELECT * FROM devices WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await
            .map_err(storage)?
            .ok_or_else(|| CoreError::NotFound {
                kind: "device",
                id: id.into(),
            })?;
        Ok((device_row(row)?, false))
    }
    async fn touch_device(&self, id: &str) -> Result<(), CoreError> {
        let now = Utc::now();
        sqlx::query("UPDATE devices SET last_seen_at = ? WHERE id = ? AND revoked_at IS NULL AND (last_seen_at IS NULL OR julianday(last_seen_at) <= julianday(?))").bind(now.to_rfc3339()).bind(id).bind((now - chrono::Duration::minutes(1)).to_rfc3339()).execute(&self.pool).await.map_err(storage)?;
        Ok(())
    }
    async fn set_device_os(
        &self,
        id: &str,
        os: crossagents_core::DeviceOs,
    ) -> Result<(), CoreError> {
        sqlx::query("UPDATE devices SET os = ? WHERE id = ? AND revoked_at IS NULL AND (os IS NULL OR os <> ?)")
            .bind(os.word())
            .bind(id)
            .bind(os.word())
            .execute(&self.pool)
            .await
            .map_err(storage)?;
        Ok(())
    }
    async fn set_device_level(
        &self,
        id: &str,
        level: crossagents_core::DeviceLevel,
    ) -> Result<crossagents_core::Device, CoreError> {
        let row = sqlx::query(
            "UPDATE devices SET level = ? WHERE id = ? AND revoked_at IS NULL RETURNING *",
        )
        .bind(level.word())
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(storage)?;
        if let Some(row) = row {
            return device_row(row);
        }
        let existing = sqlx::query("SELECT * FROM devices WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await
            .map_err(storage)?;
        if existing.is_some() {
            return Err(CoreError::Conflict(format!("device {id} is revoked")));
        }
        Err(CoreError::NotFound {
            kind: "device",
            id: id.into(),
        })
    }
    async fn upsert_node_snapshot(
        &self,
        device_id: &str,
        updated_at: DateTime<Utc>,
        data: &str,
    ) -> Result<(), CoreError> {
        sqlx::query(
            "INSERT INTO node_snapshots (device_id, updated_at, data) VALUES (?, ?, ?) \
             ON CONFLICT(device_id) DO UPDATE SET updated_at = excluded.updated_at, data = excluded.data",
        )
        .bind(device_id)
        .bind(updated_at.to_rfc3339())
        .bind(data)
        .execute(&self.pool)
        .await
        .map_err(storage)?;
        Ok(())
    }
    async fn list_node_snapshots(&self) -> Result<Vec<(String, DateTime<Utc>, String)>, CoreError> {
        let rows = sqlx::query(
            "SELECT device_id, updated_at, data FROM node_snapshots ORDER BY updated_at DESC",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(storage)?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let device_id: String = row.try_get("device_id").map_err(storage)?;
            let ts: String = row.try_get("updated_at").map_err(storage)?;
            let data: String = row.try_get("data").map_err(storage)?;
            let updated_at = DateTime::parse_from_rfc3339(&ts)
                .map(|dt| dt.with_timezone(&Utc))
                .unwrap_or_else(|_| Utc::now());
            out.push((device_id, updated_at, data));
        }
        Ok(out)
    }
    async fn delete_node_snapshot(&self, device_id: &str) -> Result<(), CoreError> {
        sqlx::query("DELETE FROM node_snapshots WHERE device_id = ?")
            .bind(device_id)
            .execute(&self.pool)
            .await
            .map_err(storage)?;
        Ok(())
    }
    async fn insert_account(&self, account: &Account) -> Result<(), CoreError> {
        let result = sqlx::query(
            "INSERT INTO accounts (id, provider, created_at, data) VALUES (?, ?, ?, ?)",
        )
        .bind(account.id.clone())
        .bind(account.provider.clone())
        .bind(account.created_at.to_rfc3339())
        .bind(serde_json::to_string(account).map_err(storage)?)
        .execute(&self.pool)
        .await;
        match result {
            Ok(_) => Ok(()),
            Err(sqlx::Error::Database(e)) if e.is_unique_violation() => Err(CoreError::Conflict(
                format!("account {:?} already exists", account.id),
            )),
            Err(e) => Err(storage(e)),
        }
    }

    async fn update_account(&self, account: &Account) -> Result<(), CoreError> {
        let result = sqlx::query("UPDATE accounts SET data = ? WHERE id = ?")
            .bind(serde_json::to_string(account).map_err(storage)?)
            .bind(account.id.clone())
            .execute(&self.pool)
            .await
            .map_err(storage)?;
        if result.rows_affected() == 0 {
            return Err(CoreError::NotFound {
                kind: "account",
                id: account.id.clone(),
            });
        }
        Ok(())
    }

    async fn get_account(&self, id: &str) -> Result<Account, CoreError> {
        let data: Option<String> = sqlx::query_scalar("SELECT data FROM accounts WHERE id = ?")
            .bind(id.to_owned())
            .fetch_optional(&self.pool)
            .await
            .map_err(storage)?;
        let data = data.ok_or_else(|| CoreError::NotFound {
            kind: "account",
            id: id.to_owned(),
        })?;
        serde_json::from_str(&data).map_err(storage)
    }

    async fn list_accounts(&self) -> Result<Vec<Account>, CoreError> {
        let rows: Vec<String> = sqlx::query_scalar("SELECT data FROM accounts ORDER BY id")
            .fetch_all(&self.pool)
            .await
            .map_err(storage)?;
        rows.iter()
            .map(|d| serde_json::from_str(d).map_err(storage))
            .collect()
    }

    async fn delete_account(&self, id: &str) -> Result<(), CoreError> {
        let result = sqlx::query("DELETE FROM accounts WHERE id = ?")
            .bind(id.to_owned())
            .execute(&self.pool)
            .await
            .map_err(storage)?;
        if result.rows_affected() == 0 {
            return Err(CoreError::NotFound {
                kind: "account",
                id: id.to_owned(),
            });
        }
        Ok(())
    }

    async fn insert_egress_record(
        &self,
        record: &crossagents_core::EgressRecord,
    ) -> Result<(), CoreError> {
        sqlx::query("INSERT INTO egress_records (account, egress_ip, asn, country, at) VALUES (?, ?, ?, ?, ?)")
            .bind(&record.account).bind(&record.egress_ip).bind(&record.asn)
            .bind(&record.country).bind(record.at.to_rfc3339())
            .execute(&self.pool).await.map_err(storage)?;
        Ok(())
    }

    async fn list_egress_records(
        &self,
        account: &str,
    ) -> Result<Vec<crossagents_core::EgressRecord>, CoreError> {
        let rows = sqlx::query("SELECT account, egress_ip, asn, country, at FROM egress_records WHERE account = ? ORDER BY julianday(at), rowid")
            .bind(account).fetch_all(&self.pool).await.map_err(storage)?;
        rows.into_iter()
            .map(|row| {
                let at: String = row.try_get("at").map_err(storage)?;
                Ok(crossagents_core::EgressRecord {
                    account: row.try_get("account").map_err(storage)?,
                    egress_ip: row.try_get("egress_ip").map_err(storage)?,
                    asn: row.try_get("asn").map_err(storage)?,
                    country: row.try_get("country").map_err(storage)?,
                    at: DateTime::parse_from_rfc3339(&at)
                        .map_err(storage)?
                        .with_timezone(&Utc),
                })
            })
            .collect()
    }

    async fn search_sessions(
        &self,
        query: &SessionSearchQuery,
    ) -> Result<Vec<SessionSearchHit>, CoreError> {
        let trimmed = query.query.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        self.sync_session_search_index().await?;

        let terms: Vec<String> = trimmed
            .split_whitespace()
            .map(|t| t.trim().to_owned())
            .filter(|t| !t.is_empty())
            .take(8)
            .collect();
        if terms.is_empty() {
            return Ok(Vec::new());
        }
        let limit = query.limit.clamp(1, 50);
        // Fetch extra candidates so post-filtering (cwd normalization / secondary terms) still yields `limit`.
        let fetch_limit = (limit * 4).min(200) as i64;
        let agent_filter = query.agent.map(|id| id.to_string());
        let archived_sql = if query.include_archived {
            ""
        } else {
            " AND a.archived_at IS NULL"
        };
        let cwd_norm = query.cwd.as_deref().map(normalize_path_for_match);

        let (long, short): (Vec<&str>, Vec<&str>) = terms
            .iter()
            .map(String::as_str)
            .partition(|t| t.chars().count() >= 3);

        let mut rows: Vec<SqliteRow> = Vec::new();
        if !long.is_empty() {
            let fts_and = long
                .iter()
                .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
                .collect::<Vec<_>>()
                .join(" AND ");
            let sql = format!(
                "SELECT d.id, d.agent_id, d.message_id, d.seq, d.role, d.ts, d.text,
                        a.name AS agent_name, a.topic AS agent_topic, a.cwd AS agent_cwd, a.archived_at AS agent_archived
                 FROM session_search_fts f
                 JOIN session_search_docs d ON d.id = f.id
                 JOIN agents a ON a.id = d.agent_id
                 WHERE session_search_fts MATCH ?1
                   AND (?2 IS NULL OR d.agent_id = ?2){archived_sql}
                 ORDER BY bm25(session_search_fts), d.seq DESC
                 LIMIT ?3"
            );
            rows = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
                .bind(&fts_and)
                .bind(&agent_filter)
                .bind(fetch_limit)
                .fetch_all(&self.pool)
                .await
                .map_err(storage)?;

            if rows.is_empty() && long.len() > 1 {
                let fts_or = long
                    .iter()
                    .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
                    .collect::<Vec<_>>()
                    .join(" OR ");
                rows = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
                    .bind(&fts_or)
                    .bind(&agent_filter)
                    .bind(fetch_limit)
                    .fetch_all(&self.pool)
                    .await
                    .map_err(storage)?;
            }
        } else if let Some(first_short) = short.first() {
            let pattern = like_pattern(first_short);
            let sql = format!(
                "SELECT d.id, d.agent_id, d.message_id, d.seq, d.role, d.ts, d.text,
                        a.name AS agent_name, a.topic AS agent_topic, a.cwd AS agent_cwd, a.archived_at AS agent_archived
                 FROM session_search_docs d
                 JOIN agents a ON a.id = d.agent_id
                 WHERE d.text LIKE ?1 ESCAPE '\\'
                   AND (?2 IS NULL OR d.agent_id = ?2){archived_sql}
                 ORDER BY d.seq DESC
                 LIMIT ?3"
            );
            rows = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
                .bind(&pattern)
                .bind(&agent_filter)
                .bind(fetch_limit)
                .fetch_all(&self.pool)
                .await
                .map_err(storage)?;
        }

        let term_refs: Vec<&str> = terms.iter().map(String::as_str).collect();
        let short_lower: Vec<String> = short.iter().map(|s| s.to_lowercase()).collect();
        let mut hits = Vec::new();
        for row in rows {
            if hits.len() >= limit {
                break;
            }
            let text: String = row.try_get("text").map_err(storage)?;
            if !short_lower.is_empty() {
                let lower = text.to_lowercase();
                if !short_lower.iter().all(|s| lower.contains(s.as_str())) {
                    continue;
                }
            }
            let agent_cwd: String = row.try_get("agent_cwd").map_err(storage)?;
            if let Some(ref want_cwd) = cwd_norm {
                let norm = normalize_path_for_match(&agent_cwd);
                if norm != *want_cwd && !norm.starts_with(&format!("{want_cwd}/")) {
                    continue;
                }
            }
            let agent_id_raw: String = row.try_get("agent_id").map_err(storage)?;
            let Ok(agent_id) = agent_id_raw.parse::<AgentId>() else {
                continue;
            };
            let message_id: Option<MessageId> = row
                .try_get::<Option<String>, _>("message_id")
                .map_err(storage)?
                .and_then(|s| s.parse().ok());
            let ts_raw: String = row.try_get("ts").map_err(storage)?;
            let ts = DateTime::parse_from_rfc3339(&ts_raw)
                .map(|t| t.with_timezone(&Utc))
                .unwrap_or_else(|_| Utc::now());
            let seq: i64 = row.try_get("seq").map_err(storage)?;
            let role: String = row.try_get("role").map_err(storage)?;
            let agent_name: String = row.try_get("agent_name").map_err(storage)?;
            let topic: Option<String> = row.try_get("agent_topic").map_err(storage)?;
            let archived: bool = row
                .try_get::<Option<String>, _>("agent_archived")
                .map_err(storage)?
                .is_some();

            hits.push(SessionSearchHit {
                agent_id,
                agent_name,
                topic,
                cwd: agent_cwd,
                archived,
                message_id,
                role,
                snippet: extract_snippet(&text, &term_refs, 180),
                ts,
                seq: seq.max(0) as u64,
            });
        }
        Ok(hits)
    }

    async fn upsert_council(&self, council: &CouncilRecord) -> Result<(), CoreError> {
        let data = serde_json::to_string(council).map_err(storage)?;
        sqlx::query(
            "INSERT INTO councils (id, created_at, updated_at, data) VALUES (?, ?, ?, ?)
             ON CONFLICT(id) DO UPDATE SET updated_at = excluded.updated_at, data = excluded.data",
        )
        .bind(&council.id)
        .bind(council.created_at.to_rfc3339())
        .bind(council.updated_at.to_rfc3339())
        .bind(data)
        .execute(&self.pool)
        .await
        .map_err(storage)?;
        Ok(())
    }

    async fn get_council(&self, id: &str) -> Result<CouncilRecord, CoreError> {
        let row: Option<String> = sqlx::query_scalar("SELECT data FROM councils WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await
            .map_err(storage)?;
        let Some(data) = row else {
            return Err(CoreError::NotFound {
                kind: "council",
                id: id.to_owned(),
            });
        };
        serde_json::from_str(&data).map_err(storage)
    }

    async fn list_councils(&self, limit: usize) -> Result<Vec<CouncilRecord>, CoreError> {
        let limit = limit.clamp(1, 100) as i64;
        let rows: Vec<String> =
            sqlx::query_scalar("SELECT data FROM councils ORDER BY created_at DESC LIMIT ?")
                .bind(limit)
                .fetch_all(&self.pool)
                .await
                .map_err(storage)?;
        rows.iter()
            .map(|d| serde_json::from_str(d).map_err(storage))
            .collect()
    }
}

const MAX_INDEXED_DOC_BYTES: usize = 128 * 1024;

impl SqliteStore {
    /// Incrementally brings `session_search_docs` and `session_search_fts` up to date with the
    /// latest `events.seq`. Batches streaming `agent.output` chunks per message in memory so
    /// catching up even thousands of chunks takes a single transaction and zero overhead on writes.
    async fn sync_session_search_index(&self) -> Result<(), CoreError> {
        let last_seq: i64 = sqlx::query_scalar(
            "SELECT CAST(value AS INTEGER) FROM session_search_meta WHERE key = 'last_seq'",
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(storage)?
        .unwrap_or(0);
        let max_seq: i64 = sqlx::query_scalar("SELECT COALESCE(MAX(seq), 0) FROM events")
            .fetch_one(&self.pool)
            .await
            .map_err(storage)?;
        if last_seq >= max_seq {
            return Ok(());
        }

        // Seed the active turn's message_id per agent so output chunks arriving after `last_seq`
        // attach to the right turn even when `agent.turn_started` was in an earlier sync.
        let mut active_turn: std::collections::HashMap<AgentId, MessageId> =
            std::collections::HashMap::new();
        if last_seq > 0 {
            let prev_turns = sqlx::query(
                "SELECT data FROM events
                 WHERE seq IN (
                     SELECT MAX(seq) FROM events
                     WHERE seq <= ?1 AND type IN ('agent.turn_started', 'agent.input')
                     GROUP BY json_extract(data, '$.id')
                 )",
            )
            .bind(last_seq)
            .fetch_all(&self.pool)
            .await
            .map_err(storage)?;
            for row in prev_turns {
                let raw: String = row.try_get("data").map_err(storage)?;
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw)
                    && let (Some(aid), Some(mid)) = (
                        v.get("id").and_then(|x| x.as_str()).and_then(|s| s.parse().ok()),
                        v.get("message_id")
                            .and_then(|x| x.as_str())
                            .and_then(|s| s.parse().ok()),
                    )
                {
                    active_turn.insert(aid, mid);
                }
            }
        }

        let mut cursor = last_seq;
        while cursor < max_seq {
            let batch = sqlx::query(
                "SELECT seq, ts, type, data FROM events
                 WHERE seq > ?1 AND seq <= ?2
                 ORDER BY seq LIMIT 4000",
            )
            .bind(cursor)
            .bind(max_seq)
            .fetch_all(&self.pool)
            .await
            .map_err(storage)?;
            if batch.is_empty() {
                break;
            }
            let batch_end: i64 = batch.last().unwrap().try_get("seq").map_err(storage)?;

            struct DocDelta {
                agent_id: String,
                message_id: Option<String>,
                seq: i64,
                role: &'static str,
                ts: String,
                text: String,
                append: bool,
            }

            let mut deltas: std::collections::HashMap<String, DocDelta> =
                std::collections::HashMap::new();
            for row in batch {
                let event_type: String = row.try_get("type").map_err(storage)?;
                if event_type != "agent.input"
                    && event_type != "agent.turn_started"
                    && event_type != "agent.output"
                    && event_type != "agent.updated"
                {
                    continue;
                }
                let seq: i64 = row.try_get("seq").map_err(storage)?;
                let ts: String = row.try_get("ts").map_err(storage)?;
                let raw_data: String = row.try_get("data").map_err(storage)?;
                let Ok(data) = serde_json::from_str::<serde_json::Value>(&raw_data) else {
                    continue;
                };
                let wrapped = serde_json::json!({ "type": event_type, "data": data });
                let Ok(kind) = serde_json::from_value::<EventKind>(wrapped) else {
                    continue;
                };
                match kind {
                    EventKind::AgentTurnStarted { id, message_id } => {
                        active_turn.insert(id, message_id);
                    }
                    EventKind::AgentInput {
                        id,
                        message_id,
                        text,
                        ..
                    } => {
                        active_turn.entry(id).or_insert(message_id);
                        if text.trim().is_empty() {
                            continue;
                        }
                        let doc_id = format!("in:{id}:{message_id}");
                        deltas.insert(
                            doc_id,
                            DocDelta {
                                agent_id: id.to_string(),
                                message_id: Some(message_id.to_string()),
                                seq,
                                role: "user",
                                ts,
                                text: truncate_utf8(&text, MAX_INDEXED_DOC_BYTES).to_owned(),
                                append: false,
                            },
                        );
                    }
                    EventKind::AgentOutput {
                        id,
                        stream: OutputStream::Text,
                        text,
                    } => {
                        if text.is_empty() {
                            continue;
                        }
                        let msg_id = active_turn.get(&id).copied();
                        let doc_id = match msg_id {
                            Some(mid) => format!("out:{id}:{mid}"),
                            None => format!("out:{id}:unattributed"),
                        };
                        deltas
                            .entry(doc_id)
                            .and_modify(|d| {
                                if d.text.len() < MAX_INDEXED_DOC_BYTES {
                                    let room = MAX_INDEXED_DOC_BYTES - d.text.len();
                                    d.text.push_str(truncate_utf8(&text, room));
                                }
                                d.seq = seq;
                                d.ts = ts.clone();
                            })
                            .or_insert_with(|| DocDelta {
                                agent_id: id.to_string(),
                                message_id: msg_id.map(|m| m.to_string()),
                                seq,
                                role: "assistant",
                                ts,
                                text: truncate_utf8(&text, MAX_INDEXED_DOC_BYTES).to_owned(),
                                append: true,
                            });
                    }
                    EventKind::AgentUpdated { agent } => {
                        if let Some(topic) = agent.topic.as_deref()
                            && !topic.trim().is_empty()
                        {
                            let doc_id = format!("topic:{}", agent.id);
                            deltas.insert(
                                doc_id,
                                DocDelta {
                                    agent_id: agent.id.to_string(),
                                    message_id: None,
                                    seq,
                                    role: "topic",
                                    ts,
                                    text: truncate_utf8(topic, 2048).to_owned(),
                                    append: false,
                                },
                            );
                        }
                    }
                    _ => {}
                }
            }

            let mut tx = self.pool.begin().await.map_err(storage)?;
            for (doc_id, delta) in deltas {
                let final_text = if delta.append {
                    let prev: Option<String> =
                        sqlx::query_scalar("SELECT text FROM session_search_docs WHERE id = ?")
                            .bind(&doc_id)
                            .fetch_optional(&mut *tx)
                            .await
                            .map_err(storage)?;
                    if let Some(mut existing) = prev {
                        if existing.len() < MAX_INDEXED_DOC_BYTES {
                            let room = MAX_INDEXED_DOC_BYTES - existing.len();
                            existing.push_str(truncate_utf8(&delta.text, room));
                        }
                        existing
                    } else {
                        delta.text
                    }
                } else {
                    delta.text
                };

                sqlx::query(
                    "INSERT INTO session_search_docs (id, agent_id, message_id, seq, role, ts, text)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                     ON CONFLICT(id) DO UPDATE SET
                       seq = excluded.seq,
                       ts = excluded.ts,
                       text = excluded.text",
                )
                .bind(&doc_id)
                .bind(&delta.agent_id)
                .bind(&delta.message_id)
                .bind(delta.seq)
                .bind(delta.role)
                .bind(&delta.ts)
                .bind(&final_text)
                .execute(&mut *tx)
                .await
                .map_err(storage)?;

                sqlx::query("DELETE FROM session_search_fts WHERE id = ?")
                    .bind(&doc_id)
                    .execute(&mut *tx)
                    .await
                    .map_err(storage)?;
                sqlx::query("INSERT INTO session_search_fts (id, text) VALUES (?, ?)")
                    .bind(&doc_id)
                    .bind(&final_text)
                    .execute(&mut *tx)
                    .await
                    .map_err(storage)?;
            }

            sqlx::query(
                "INSERT INTO session_search_meta (key, value) VALUES ('last_seq', ?)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            )
            .bind(batch_end.to_string())
            .execute(&mut *tx)
            .await
            .map_err(storage)?;
            tx.commit().await.map_err(storage)?;
            cursor = batch_end;
        }
        Ok(())
    }
}

fn like_pattern(term: &str) -> String {
    format!(
        "%{}%",
        term.replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_")
    )
}

fn normalize_path_for_match(p: &str) -> String {
    p.replace('\\', "/").trim_end_matches('/').to_lowercase()
}

fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn extract_snippet(text: &str, terms: &[&str], max_chars: usize) -> String {
    // Collapse whitespace so multi-line messages read cleanly in search results.
    let collapsed: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let chars: Vec<char> = collapsed.chars().collect();
    if chars.len() <= max_chars {
        return collapsed;
    }
    let lower_chars: Vec<char> = collapsed.to_lowercase().chars().collect();
    let mut hit_pos: Option<usize> = None;
    for term in terms {
        let needle: Vec<char> = term.to_lowercase().chars().collect();
        if needle.is_empty() || needle.len() > lower_chars.len() {
            continue;
        }
        if let Some(pos) = lower_chars.windows(needle.len()).position(|w| w == needle.as_slice()) {
            hit_pos = Some(match hit_pos {
                Some(prev) => prev.min(pos),
                None => pos,
            });
        }
    }
    let anchor = hit_pos.unwrap_or(0);
    let half = max_chars / 2;
    let start = anchor.saturating_sub(half);
    let end = (start + max_chars).min(chars.len());
    let start = end.saturating_sub(max_chars);
    let mut out = String::new();
    if start > 0 {
        out.push('…');
    }
    out.extend(&chars[start..end]);
    if end < chars.len() {
        out.push('…');
    }
    out
}

fn device_row(row: sqlx::sqlite::SqliteRow) -> Result<crossagents_core::Device, CoreError> {
    use sqlx::Row;
    let parse = |key: &str| -> Result<chrono::DateTime<Utc>, CoreError> {
        let value: String = row.try_get(key).map_err(storage)?;
        Ok(chrono::DateTime::parse_from_rfc3339(&value)
            .map_err(storage)?
            .with_timezone(&Utc))
    };
    let optional = |key: &str| -> Result<Option<chrono::DateTime<Utc>>, CoreError> {
        let value: Option<String> = row.try_get(key).map_err(storage)?;
        value
            .map(|v| {
                chrono::DateTime::parse_from_rfc3339(&v)
                    .map(|t| t.with_timezone(&Utc))
                    .map_err(storage)
            })
            .transpose()
    };
    Ok(crossagents_core::Device {
        id: row.try_get("id").map_err(storage)?,
        name: row.try_get("name").map_err(storage)?,
        kind: serde_json::from_value(serde_json::Value::String(
            row.try_get("kind").map_err(storage)?,
        ))
        .map_err(storage)?,
        level: serde_json::from_value(serde_json::Value::String(
            row.try_get("level").map_err(storage)?,
        ))
        .map_err(storage)?,
        created_at: parse("created_at")?,
        last_seen_at: optional("last_seen_at")?,
        revoked_at: optional("revoked_at")?,
        os: row
            .try_get::<Option<String>, _>("os")
            .map_err(storage)?
            .and_then(|v| crossagents_core::DeviceOs::parse_reported(&v)),
    })
}

fn scope_name(scope: NoteScope) -> &'static str {
    match scope {
        NoteScope::Run => "run",
        NoteScope::Team => "team",
    }
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn egress_records_survive_reopening_and_are_account_scoped() {
        use super::*;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("egress.db");
        let store = SqliteStore::open(&path).await.unwrap();
        let record = crossagents_core::EgressRecord {
            account: "work".into(),
            egress_ip: Some("192.0.2.1".into()),
            asn: Some("AS1".into()),
            country: Some("US".into()),
            at: Utc::now(),
        };
        store.insert_egress_record(&record).await.unwrap();
        store.close().await;
        let reopened = SqliteStore::open(&path).await.unwrap();
        assert_eq!(
            reopened.list_egress_records("work").await.unwrap(),
            vec![record]
        );
        assert!(
            reopened
                .list_egress_records("other")
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn unavailable_model_survives_reopening() {
        use super::*;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        let store = SqliteStore::open(&path).await.unwrap();
        store
            .record_unavailable_model("plugin", "account", "model", "original error")
            .await
            .unwrap();
        store.close().await;
        let store = SqliteStore::open(&path).await.unwrap();
        assert_eq!(
            store
                .unavailable_model("plugin", "account", "model")
                .await
                .unwrap()
                .as_deref(),
            Some("original error")
        );
        assert_eq!(
            store
                .unavailable_model("plugin", "other", "model")
                .await
                .unwrap(),
            None
        );
        store
            .clear_unavailable_model("plugin", "account", "model")
            .await
            .unwrap();
        assert_eq!(
            store
                .unavailable_model("plugin", "account", "model")
                .await
                .unwrap(),
            None
        );
    }
    use crossagents_core::{
        ClaimRole, Role, RunConfig, RunStatus, TaskId, TaskReport, TaskRun, TaskRunOutcome,
        TaskSpec, TaskStatus,
    };

    #[tokio::test]
    async fn accounts_round_trip() {
        let store = SqliteStore::open_in_memory().await.unwrap();
        let account = Account {
            codebuddy_site: None,
            egress: None,
            proxy: None,
            id: "codex-main".into(),
            provider: "codex".into(),
            label: "main".into(),
            home: PathBuf::from("/home/u/.codex"),
            created_at: time_from(&Utc::now().to_rfc3339()).unwrap(),
        };
        store.insert_account(&account).await.unwrap();
        assert!(matches!(
            store.insert_account(&account).await,
            Err(CoreError::Conflict(_))
        ));
        assert_eq!(store.get_account("codex-main").await.unwrap(), account);
        assert_eq!(store.list_accounts().await.unwrap(), vec![account]);
        store.delete_account("codex-main").await.unwrap();
        assert!(matches!(
            store.get_account("codex-main").await,
            Err(CoreError::NotFound { .. })
        ));
    }

    #[tokio::test]
    async fn runs_and_tasks_round_trip() {
        let store = SqliteStore::open_in_memory().await.unwrap();
        let now = time_from(&Utc::now().to_rfc3339()).unwrap();
        let mut run = Run {
            origin_chat_id: Some(AgentId::new()),
            work_id: None,
            node: None,
            worktrees_root: None,
            continuation: None,
            landed: None,
            lead_note: None,
            summary: None,
            checks: Vec::new(),
            checks_state: None,
            id: RunId::new(),
            title: "t".into(),
            request: "do things".into(),
            planner: AgentId::new(),
            status: RunStatus::Planning,
            config: RunConfig {
                worker: AgentId::new(),
                escalate: None,
                reviewer: None,
                auto_approve: false,
                max_parallel: 3,
                max_attempts: 3,
                team: vec![],
                policy: Default::default(),
            },
            repo: PathBuf::from("/repo"),
            base_branch: "main".into(),
            branch: "crossagents/x".into(),
            in_place: false,
            mode: None,
            note: None,
            plan: vec![],
            checks_snapshot: None,
            created_at: now,
            updated_at: now,
        };
        store.insert_run(&run).await.unwrap();
        run.status = RunStatus::Running;
        store.update_run(&run).await.unwrap();
        assert_eq!(store.get_run(run.id).await.unwrap(), run);
        assert_eq!(store.list_runs().await.unwrap(), vec![run.clone()]);

        // Older JSON has no source field; no schema migration is required.
        let mut old = serde_json::to_value(&run).unwrap();
        old.as_object_mut().unwrap().remove("origin_chat_id");
        sqlx::query("UPDATE runs SET data = ? WHERE id = ?")
            .bind(old.to_string())
            .bind(run.id.to_string())
            .execute(store.pool())
            .await
            .unwrap();
        assert_eq!(store.get_run(run.id).await.unwrap().origin_chat_id, None);

        let mut tasks = Vec::new();
        for key in ["a", "b"] {
            let task = Task {
                issuer: None,
                progress: None,
                handoffs: Vec::new(),
                parent: None,
                id: TaskId::new(),
                run_id: run.id,
                key: key.into(),
                title: key.into(),
                spec: TaskSpec {
                    goal: "g".into(),
                    ..Default::default()
                },
                depends_on: vec![],
                assignee: None,
                reviewer: None,
                worker_template: None,
                reviewer_template: None,
                worker_fresh: true,
                worker_restore: false,
                reviewer_fresh: true,
                status: TaskStatus::Pending,
                attempts: 0,
                runs: Vec::new(),
                escalated: false,
                nudges: 0,
                branch: None,
                worktree: None,
                report: TaskReport::default(),
                created_at: now,
                updated_at: now,
            };
            store.insert_task(&task).await.unwrap();
            tasks.push(task);
        }
        tasks[1].status = TaskStatus::Running;
        store.update_task(&tasks[1]).await.unwrap();
        assert_eq!(store.list_tasks(run.id).await.unwrap(), tasks);
        assert_eq!(store.get_task(tasks[1].id).await.unwrap(), tasks[1]);
        assert!(matches!(
            store.get_task(TaskId::new()).await,
            Err(CoreError::NotFound { .. })
        ));

        // A task's runs are part of its record: when each started, ended and how it went
        // (multica §2.4). They survive the round trip without a schema change.
        let mut with_runs = tasks[0].clone();
        with_runs.runs.push(TaskRun {
            index: 1,
            started_at: now,
            ended_at: Some(now),
            outcome: TaskRunOutcome::Infrastructure,
            agent: Some(AgentId::new()),
            message: None,
            note: Some("request timed out".into()),
            retried: true,
        });
        store.update_task(&with_runs).await.unwrap();
        assert_eq!(store.get_task(with_runs.id).await.unwrap(), with_runs);

        // Older JSON has no runs: it reads as none, and no migration is needed.
        let mut old = serde_json::to_value(&tasks[1]).unwrap();
        old.as_object_mut().unwrap().remove("runs");
        sqlx::query("UPDATE tasks SET data = ? WHERE id = ?")
            .bind(old.to_string())
            .bind(tasks[1].id.to_string())
            .execute(store.pool())
            .await
            .unwrap();
        assert!(store.get_task(tasks[1].id).await.unwrap().runs.is_empty());
    }

    /// docs/tasks/R1.md §3.4: what the run owned goes with it; the log and other runs' things
    /// stay; deleting it again says it is not there.
    #[tokio::test]
    async fn deleting_a_run_takes_its_tasks_items_and_notes() {
        let store = SqliteStore::open_in_memory().await.unwrap();
        let now = time_from(&Utc::now().to_rfc3339()).unwrap();
        let run = Run {
            origin_chat_id: None,
            work_id: None,
            node: None,
            worktrees_root: None,
            continuation: None,
            landed: None,
            lead_note: None,
            summary: None,
            checks: Vec::new(),
            checks_state: None,
            id: RunId::new(),
            title: "t".into(),
            request: "do things".into(),
            planner: AgentId::new(),
            status: RunStatus::Completed,
            config: RunConfig {
                worker: AgentId::new(),
                escalate: None,
                reviewer: None,
                auto_approve: false,
                max_parallel: 3,
                max_attempts: 3,
                team: vec![],
                policy: Default::default(),
            },
            repo: PathBuf::from("/repo"),
            base_branch: "main".into(),
            branch: "crossagents/x".into(),
            in_place: false,
            mode: None,
            note: None,
            plan: vec![],
            checks_snapshot: None,
            created_at: now,
            updated_at: now,
        };
        store.insert_run(&run).await.unwrap();
        let task = Task {
            issuer: None,
            progress: None,
            handoffs: Vec::new(),
            parent: None,
            id: TaskId::new(),
            run_id: run.id,
            key: "a".into(),
            title: "a".into(),
            spec: TaskSpec {
                goal: "g".into(),
                ..Default::default()
            },
            depends_on: vec![],
            assignee: None,
            reviewer: None,
            worker_template: None,
            reviewer_template: None,
            worker_fresh: true,
            worker_restore: false,
            reviewer_fresh: true,
            status: TaskStatus::Merged,
            attempts: 0,
            runs: Vec::new(),
            escalated: false,
            nudges: 0,
            branch: None,
            worktree: None,
            report: TaskReport::default(),
            created_at: now,
            updated_at: now,
        };
        store.insert_task(&task).await.unwrap();
        let item = |id: &str, run_id: Option<RunId>| HumanItem {
            id: id.into(),
            kind: crossagents_core::HumanItemKind::Notice,
            from: run.planner,
            run_id,
            task_id: None,
            text: id.into(),
            detail: None,
            options: vec![],
            default: None,
            timeout_at: None,
            status: crossagents_core::HumanItemStatus::Open,
            answer: None,
            answered_at: None,
            action: None,
            created_at: now,
        };
        store
            .put_human_item(&item("about-the-run", Some(run.id)))
            .await
            .unwrap();
        store
            .put_human_item(&item("about-something-else", None))
            .await
            .unwrap();
        let note = |scope: NoteScope, run_id: Option<RunId>, key: &str| Note {
            scope,
            run_id,
            key: key.into(),
            text: key.into(),
            author: run.planner,
            updated_at: now,
        };
        store
            .put_note(&note(NoteScope::Run, Some(run.id), "progress"))
            .await
            .unwrap();
        store
            .put_note(&note(NoteScope::Team, None, "conventions"))
            .await
            .unwrap();

        store.delete_run(run.id).await.unwrap();

        assert!(matches!(
            store.get_run(run.id).await,
            Err(CoreError::NotFound { .. })
        ));
        assert!(store.list_tasks(run.id).await.unwrap().is_empty());
        let items = store.list_human_items(true).await.unwrap();
        assert_eq!(
            items.iter().map(|i| i.id.as_str()).collect::<Vec<_>>(),
            vec!["about-something-else"],
            "{items:?}"
        );
        assert!(
            store
                .list_notes(NoteScope::Run, Some(run.id), "")
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            store
                .list_notes(NoteScope::Team, None, "")
                .await
                .unwrap()
                .len(),
            1,
            "a team note is not the run's"
        );
        // A run that is not there any more: NotFound, not a silent success.
        assert!(matches!(
            store.delete_run(run.id).await,
            Err(CoreError::NotFound { .. })
        ));
    }

    use super::*;
    use crossagents_core::{CandidateOrigin, EntryKind, EntryStats, EntryStatus, UsageSource};

    fn agent(name: &str) -> Agent {
        Agent {
            node: None,
            id: AgentId::new(),
            name_source: crossagents_core::NameSource::Chosen,
            topic: None,
            archived_at: None,
            home: PathBuf::from("/tmp/work"),
            name: name.into(),
            plugin: "claude".into(),
            driver: None,
            model: Some("haiku".into()),
            role: Role::Worker,
            cwd: PathBuf::from("/tmp/work"),
            config: serde_json::json!({ "k": 1 }),
            status: AgentStatus::Stopped,
            created_at: time_from(&Utc::now().to_rfc3339()).unwrap(),
            profile: AgentProfile {
                display_name: Some("Ada".into()),
                title: Some("设计师".into()),
                ..AgentProfile::default()
            },
        }
    }

    #[tokio::test]
    async fn agent_node_round_trips() {
        let store = SqliteStore::open_in_memory().await.unwrap();
        let mut remote = agent("remote");
        remote.node = Some("device-7".into());
        store.insert_agent(&remote).await.unwrap();
        store.insert_agent(&agent("local")).await.unwrap();

        let back = store
            .get_agent(&AgentKey::Name("remote".into()))
            .await
            .unwrap();
        assert_eq!(back.node.as_deref(), Some("device-7"));
        assert_eq!(back, remote);
        let local = store
            .get_agent(&AgentKey::Name("local".into()))
            .await
            .unwrap();
        assert_eq!(local.node, None);
    }

    #[tokio::test]
    async fn agent_crud() {
        let store = SqliteStore::open_in_memory().await.unwrap();
        let alice = agent("alice");
        store.insert_agent(&alice).await.unwrap();
        store.insert_agent(&agent("bob")).await.unwrap();

        assert_eq!(
            store.get_agent(&AgentKey::Id(alice.id)).await.unwrap(),
            alice
        );
        assert_eq!(
            store
                .get_agent(&AgentKey::Name("alice".into()))
                .await
                .unwrap(),
            alice
        );
        let names: Vec<_> = store
            .list_agents()
            .await
            .unwrap()
            .into_iter()
            .map(|a| a.name)
            .collect();
        assert_eq!(names, ["alice", "bob"]);

        let card = AgentProfile {
            avatar: Some("🎨".into()),
            color: Some("rose".into()),
            persona: Some("Loves whitespace.".into()),
            ..alice.profile.clone()
        };
        store.update_agent_profile(alice.id, &card).await.unwrap();
        let carded = store.get_agent(&AgentKey::Id(alice.id)).await.unwrap();
        assert_eq!(carded.profile, card);
        assert!(matches!(
            store.update_agent_profile(AgentId::new(), &card).await,
            Err(CoreError::NotFound { .. })
        ));

        store
            .update_agent_status(alice.id, AgentStatus::Idle)
            .await
            .unwrap();
        let updated = store.get_agent(&AgentKey::Id(alice.id)).await.unwrap();
        assert_eq!(updated.status, AgentStatus::Idle);

        store.delete_agent(alice.id).await.unwrap();
        assert!(matches!(
            store.get_agent(&AgentKey::Id(alice.id)).await,
            Err(CoreError::NotFound { .. })
        ));
        assert!(matches!(
            store.delete_agent(alice.id).await,
            Err(CoreError::NotFound { .. })
        ));
    }

    #[tokio::test]
    async fn duplicate_name_conflicts() {
        let store = SqliteStore::open_in_memory().await.unwrap();
        store.insert_agent(&agent("alice")).await.unwrap();
        assert!(matches!(
            store.insert_agent(&agent("alice")).await,
            Err(CoreError::Conflict(_))
        ));
    }

    fn with_config(mut agent: Agent, config: serde_json::Value) -> Agent {
        agent.config = config;
        agent
    }

    async fn config_of(store: &SqliteStore, name: &str) -> serde_json::Value {
        store
            .get_agent(&AgentKey::Name(name.into()))
            .await
            .unwrap()
            .config
    }

    /// The migration ran when the store opened, on an empty database. Clearing its mark is
    /// what an upgrade from a build without it looks like, with agents already in place.
    async fn unmark_hooks_migration(store: &SqliteStore) {
        sqlx::query("DELETE FROM applied_migrations WHERE name = ?")
            .bind(HOOKS_ON)
            .execute(store.pool())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn upgrading_keeps_hooks_on_for_claude_agents_that_never_chose() {
        let store = SqliteStore::open_in_memory().await.unwrap();
        let chose_off = with_config(agent("chose"), serde_json::json!({ "allow_hooks": false }));
        let codex = {
            let mut a = with_config(agent("codex"), serde_json::json!({}));
            a.plugin = "codex".into();
            a
        };
        store.insert_agent(&agent("old")).await.unwrap();
        store.insert_agent(&chose_off).await.unwrap();
        store.insert_agent(&codex).await.unwrap();

        unmark_hooks_migration(&store).await;
        apply_data_migrations(store.pool()).await.unwrap();

        // An agent made before the switch, whose config never named the key, keeps its hooks.
        assert_eq!(
            config_of(&store, "old").await,
            serde_json::json!({ "k": 1, "allow_hooks": true })
        );
        // Someone who chose (even "off") is left alone, and another plugin is not ours.
        assert_eq!(
            config_of(&store, "chose").await,
            serde_json::json!({ "allow_hooks": false })
        );
        assert_eq!(config_of(&store, "codex").await, serde_json::json!({}));
    }

    #[tokio::test]
    async fn the_hooks_migration_runs_once_and_new_agents_stay_off() {
        let store = SqliteStore::open_in_memory().await.unwrap();
        // A fresh database: the mark is already there, and nothing was turned on.
        let marked: Option<i64> =
            sqlx::query_scalar("SELECT 1 FROM applied_migrations WHERE name = ?")
                .bind(HOOKS_ON)
                .fetch_optional(store.pool())
                .await
                .unwrap();
        assert!(marked.is_some());

        // Agents made after it are new agents: off unless they turn it on themselves.
        store.insert_agent(&agent("new")).await.unwrap();
        apply_data_migrations(store.pool()).await.unwrap();
        assert_eq!(
            config_of(&store, "new").await,
            serde_json::json!({ "k": 1 })
        );

        // Running it again does not reach back and enable anything either.
        unmark_hooks_migration(&store).await;
        apply_data_migrations(store.pool()).await.unwrap();
        assert_eq!(
            config_of(&store, "new").await,
            serde_json::json!({ "k": 1, "allow_hooks": true }),
            "a database that never ran the migration treats every agent in it as old"
        );
    }

    #[tokio::test]
    async fn upgrade_indexes_existing_agent_events_and_preserves_cursors() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        MIGRATOR.run_to(22, &pool).await.unwrap();
        let owner = agent("owner");
        let id = owner.id;
        let mut expected = Vec::new();
        for kind in [
            EventKind::AgentCreated {
                agent: owner.clone(),
            },
            EventKind::AgentWarning {
                id: AgentId::new(),
                message: "other".into(),
            },
            EventKind::TaskReviewer {
                run_id: RunId::new(),
                id: TaskId::new(),
                key: "review".into(),
                reviewer: id,
            },
            EventKind::HubStopping,
            EventKind::NoticeCarried {
                id,
                message_id: MessageId::new(),
                notices: vec![],
            },
            EventKind::AgentUpdated { agent: owner },
            EventKind::AgentWarning {
                id,
                message: "here".into(),
            },
        ] {
            let event = insert_event(&pool, kind).await.unwrap();
            if event.kind.agent_id() == Some(id) {
                expected.push(event);
            }
        }
        let store = SqliteStore::migrate(pool).await.unwrap();
        assert_eq!(store.agent_events(id, 0, 20).await.unwrap(), expected);
        assert_eq!(
            store.agent_events(id, expected[0].seq, 2).await.unwrap(),
            expected[1..3]
        );
        assert!(store.agent_events(id, 0, 0).await.unwrap().is_empty());
        let plan = sqlx::query("EXPLAIN QUERY PLAN SELECT seq,id,ts,schema,type,data FROM events WHERE seq > ?1 AND event_agent = ?2 ORDER BY seq LIMIT ?3")
            .bind(0).bind(id.to_string()).bind(10).fetch_all(store.pool()).await.unwrap();
        let details: Vec<String> = plan.iter().map(|row| row.get("detail")).collect();
        assert!(
            details.iter().any(|line| line.contains("events_agent_seq")),
            "{details:?}"
        );
    }

    #[tokio::test]
    async fn events_are_sequenced_and_paged() {
        let store = SqliteStore::open_in_memory().await.unwrap();
        let mut seqs = Vec::new();
        for i in 0..5 {
            let kind = if i % 2 == 0 {
                EventKind::HubStopping
            } else {
                EventKind::HubStarted {
                    version: i.to_string(),
                }
            };
            seqs.push(store.append_event(kind).await.unwrap().seq);
        }
        assert!(seqs.windows(2).all(|w| w[0] < w[1]));
        assert_eq!(store.latest_event_seq().await.unwrap(), seqs[4]);

        let page = store.events_since(seqs[1], 2).await.unwrap();
        assert_eq!(page.iter().map(|e| e.seq).collect::<Vec<_>>(), &seqs[2..4]);
        assert_eq!(page[0].kind, EventKind::HubStopping);
        assert_eq!(
            page[1].kind,
            EventKind::HubStarted {
                version: "3".into()
            }
        );
    }

    #[tokio::test]
    async fn one_claim_per_agent_and_runs_only_release_their_own() {
        let store = SqliteStore::open_in_memory().await.unwrap();
        let rex = AgentId::new();
        let (run_a, run_b) = (RunId::new(), RunId::new());
        let task = TaskId::new();
        let held = AgentClaim::new(rex, run_a, Some(task), ClaimRole::Worker, false);
        assert_eq!(store.claim_agent(&held).await.unwrap(), None);
        // Another run cannot take it, and learns who has it.
        let other = AgentClaim::new(rex, run_b, None, ClaimRole::Lead, false);
        let holder = store.claim_agent(&other).await.unwrap().unwrap();
        assert_eq!(holder.run_id, run_a);
        assert_eq!(holder.task_id, Some(task));
        assert_eq!(holder.role, ClaimRole::Worker);
        // Run B letting go of it touches nothing: the row is run A's.
        assert!(!store.release_agent(rex, run_b).await.unwrap());
        assert_eq!(store.claim_of(rex).await.unwrap().unwrap().run_id, run_a);
        assert_eq!(store.list_claims(Some(run_b)).await.unwrap(), vec![]);
        assert!(store.release_agent(rex, run_a).await.unwrap());
        assert_eq!(store.claim_of(rex).await.unwrap(), None);
        assert_eq!(store.claim_agent(&other).await.unwrap(), None);
        assert_eq!(store.list_claims(Some(run_b)).await.unwrap(), vec![other]);
    }

    #[tokio::test]
    async fn two_runs_claiming_at_once_only_one_wins() {
        let dir = tempfile::tempdir().unwrap();
        // A file, so the two claims go over separate connections.
        let store = SqliteStore::open(&dir.path().join("state.db"))
            .await
            .unwrap();
        let rex = AgentId::new();
        let (a, b) = (
            AgentClaim::new(rex, RunId::new(), None, ClaimRole::Worker, false),
            AgentClaim::new(rex, RunId::new(), None, ClaimRole::Worker, false),
        );
        let (ra, rb) = tokio::join!(store.claim_agent(&a), store.claim_agent(&b));
        let (ra, rb) = (ra.unwrap(), rb.unwrap());
        assert!(ra.is_none() ^ rb.is_none(), "{ra:?} {rb:?}");
        let winner = if ra.is_none() { &a } else { &b };
        assert_eq!(ra.or(rb).unwrap().run_id, winner.run_id);
        store.close().await;
    }

    #[tokio::test]
    async fn agents_from_before_homes_get_their_cwd_as_home() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        let options = SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(true);
        let pool = SqlitePoolOptions::new()
            .connect_with(options)
            .await
            .unwrap();
        MIGRATOR.run_to(8, &pool).await.unwrap();
        let id = AgentId::new();
        sqlx::query(
            "INSERT INTO agents (id, name, plugin, role, cwd, status, created_at, profile)
             VALUES (?, 'old', 'claude', 'worker', '/w/repo', 'stopped', ?, '{}')",
        )
        .bind(id.to_string())
        .bind(Utc::now().to_rfc3339())
        .execute(&pool)
        .await
        .unwrap();
        pool.close().await;
        // The next hub opens the database it left and migrates it.
        let store = SqliteStore::open(&path).await.unwrap();
        let old = store.get_agent(&AgentKey::Id(id)).await.unwrap();
        assert_eq!(old.home, PathBuf::from("/w/repo"));
        store
            .update_agent_home(id, Path::new("/w/other"))
            .await
            .unwrap();
        let old = store.get_agent(&AgentKey::Id(id)).await.unwrap();
        assert_eq!((old.home, old.cwd), ("/w/other".into(), "/w/repo".into()));
        store.close().await;
    }

    /// docs/TODO.md §一: a database written by a newer build says so, instead of refusing to
    /// open with "migration 11 was previously applied but is missing".
    #[tokio::test]
    async fn a_database_from_a_newer_build_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        // A migration this build does not ship, as a newer hub leaves behind.
        {
            let options = SqliteConnectOptions::new()
                .filename(&path)
                .create_if_missing(true);
            let pool = SqlitePoolOptions::new()
                .connect_with(options)
                .await
                .unwrap();
            MIGRATOR.run(&pool).await.unwrap();
            sqlx::query(
                "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time)
                 VALUES (?, 'from a newer build', TRUE, X'00', 0)",
            )
            .bind(known_migration() + 1)
            .execute(&pool)
            .await
            .unwrap();
            pool.close().await;
        }
        let err = match SqliteStore::open(&path).await {
            Ok(_) => panic!("a database from a newer build must not open"),
            Err(err) => err.to_string(),
        };
        assert!(err.contains("comes from a newer CrossAgents"), "{err}");
        assert!(err.contains("upgrade"), "{err}");
    }

    #[tokio::test]
    async fn data_survives_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        let alice = agent("alice");
        {
            let store = SqliteStore::open(&path).await.unwrap();
            store.insert_agent(&alice).await.unwrap();
            store
                .append_event(EventKind::AgentCreated {
                    agent: alice.clone(),
                })
                .await
                .unwrap();
            store.close().await;
        }
        let store = SqliteStore::open(&path).await.unwrap();
        assert_eq!(store.list_agents().await.unwrap(), vec![alice.clone()]);
        let events = store.events_since(0, 10).await.unwrap();
        assert_eq!(events[0].kind, EventKind::AgentCreated { agent: alice });
        store.close().await;
    }

    fn run_for(id: RunId) -> Run {
        let now = Utc::now();
        Run {
            origin_chat_id: None,
            work_id: None,
            node: None,
            worktrees_root: None,
            continuation: None,
            landed: None,
            lead_note: None,
            summary: None,
            checks: Vec::new(),
            checks_state: None,
            id,
            title: "t".into(),
            request: "do things".into(),
            planner: AgentId::new(),
            status: RunStatus::Completed,
            config: RunConfig {
                worker: AgentId::new(),
                escalate: None,
                reviewer: None,
                auto_approve: false,
                max_parallel: 3,
                max_attempts: 3,
                team: vec![],
                policy: Default::default(),
            },
            repo: PathBuf::from("/repo"),
            base_branch: "main".into(),
            branch: "crossagents/x".into(),
            in_place: false,
            mode: None,
            note: None,
            plan: vec![],
            checks_snapshot: None,
            created_at: now,
            updated_at: now,
        }
    }

    fn lesson(id: &str, project: &str, title: &str, symptom: &str) -> Lesson {
        let now = Utc::now();
        Lesson {
            id: id.into(),
            project_id: project.into(),
            title: title.into(),
            symptom: symptom.into(),
            keywords: Vec::new(),
            conditions: String::new(),
            files: Vec::new(),
            resolution: "use node".into(),
            outcome: crossagents_core::LessonOutcome::Workaround,
            status: LessonStatus::Active,
            superseded_by: None,
            evidence: Vec::new(),
            sources: Vec::new(),
            created_at: now,
            updated_at: now,
        }
    }

    #[tokio::test]
    async fn lesson_update_waits_for_another_writer() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(&dir.path().join("store.db"))
            .await
            .unwrap();
        let mut record = lesson("l1", "p", "original", "symptom");
        let mut tx = store.pool.begin().await.unwrap();
        insert_lesson(&mut tx, &record, true).await.unwrap();
        tx.commit().await.unwrap();

        let mut writer = store.pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
        sqlx::query("UPDATE lessons SET status = status WHERE id = 'l1'")
            .execute(&mut *writer)
            .await
            .unwrap();
        record.title = "updated".into();
        let update = store.update_lesson(&record);
        tokio::pin!(update);
        // A deferred transaction reads while the writer holds the lock, then fails
        // immediately when it attempts to upgrade. An immediate one waits here.
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(200), &mut update)
                .await
                .is_err()
        );
        writer.commit().await.unwrap();
        update.await.unwrap();
        assert_eq!(store.get_lesson("l1").await.unwrap().title, "updated");
    }

    /// Sorting is one transaction and safe to repeat: a retry writes nothing new, and only
    /// the issues not sorted yet go into a step (docs/tasks/LESSONS.md §4.3).
    #[tokio::test]
    async fn sorting_issues_twice_stores_the_lesson_once() {
        let store = SqliteStore::open_in_memory().await.unwrap();
        let run = RunId::new();
        let by = AgentId::new();
        let issue = |k: &str| IssueRef {
            run_id: run,
            key: format!("issue/t/{k}"),
        };
        let step = || TriageStep::Create(lesson("l1", "p", "python is a stub", "exit 9009"));
        let (records, made) = store
            .triage(&[issue("a"), issue("b")], step(), by)
            .await
            .unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(made.unwrap().sources, vec![issue("a"), issue("b")]);
        // The same call again, as after a crash: the same answer, nothing added.
        let (again, made) = store
            .triage(&[issue("a"), issue("b")], step(), by)
            .await
            .unwrap();
        assert_eq!(again, records);
        assert_eq!(made.unwrap().id, "l1");
        assert_eq!(store.list_lessons("p").await.unwrap().len(), 1);
        // A step over one sorted and one new issue only takes the new one.
        let (mixed, _) = store
            .triage(
                &[issue("a"), issue("c")],
                TriageStep::Keep {
                    why: "one-off".into(),
                },
                by,
            )
            .await
            .unwrap();
        assert!(matches!(mixed[0].triage, Triage::Lesson { .. }));
        assert!(matches!(mixed[1].triage, Triage::Kept { .. }));
        assert_eq!(store.list_triage(run).await.unwrap().len(), 3);
        // Merging into a lesson that is not there writes nothing.
        let missing = store
            .triage(
                &[issue("d")],
                TriageStep::Merge(lesson("nope", "p", "x", "x")),
                by,
            )
            .await;
        assert!(matches!(missing, Err(CoreError::NotFound { .. })));
        assert_eq!(store.list_triage(run).await.unwrap().len(), 3);
        // Deleting the run takes its sorting records; the lesson stays.
        store.insert_run(&run_for(run)).await.unwrap();
        store.delete_run(run).await.unwrap();
        assert!(store.list_triage(run).await.unwrap().is_empty());
        assert_eq!(store.list_lessons("p").await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn lessons_are_searched_within_their_project() {
        let store = SqliteStore::open_in_memory().await.unwrap();
        let by = AgentId::new();
        let run = RunId::new();
        let mut python = lesson(
            "l1",
            "p",
            "python 是 Windows Store 的占位程序",
            "python exited with 9009",
        );
        python.keywords = vec!["9009".into(), "WindowsApps".into()];
        let proxy = lesson("l2", "p", "claude.com 要走代理", "connect ETIMEDOUT");
        let other = lesson("l3", "q", "python stub elsewhere", "9009");
        for (i, l) in [python, proxy, other].into_iter().enumerate() {
            let issue = IssueRef {
                run_id: run,
                key: format!("issue/t/{i}"),
            };
            store
                .triage(&[issue], TriageStep::Create(l), by)
                .await
                .unwrap();
        }
        let ids = |ls: Vec<Lesson>| ls.into_iter().map(|l| l.id).collect::<Vec<_>>();
        let search = |terms: &[&str], superseded: bool| {
            let terms: Vec<String> = terms.iter().map(|t| t.to_string()).collect();
            let store = &store;
            async move {
                ids(store
                    .search_lessons("p", &terms, superseded, 5)
                    .await
                    .unwrap())
            }
        };
        // Inside longer words, either language; another project's lesson never shows.
        assert_eq!(search(&["9009"], false).await, vec!["l1"]);
        assert_eq!(search(&["占位程序"], false).await, vec!["l1"]);
        assert_eq!(search(&["TIMEDOUT"], false).await, vec!["l2"]);
        // Shorter than a trigram: looked up as a substring.
        assert_eq!(search(&["代理"], false).await, vec!["l2"]);
        assert!(search(&["nothing like it"], false).await.is_empty());
        // Quotes and FTS syntax in what an agent pastes are taken as text.
        assert!(
            search(&["\"; DROP TABLE lessons; --"], false)
                .await
                .is_empty()
        );
        assert!(search(&["9009 OR NEAR(x"], false).await.is_empty());
        // Superseded lessons only when asked for.
        let mut old = store.get_lesson("l1").await.unwrap();
        old.status = LessonStatus::Superseded;
        store.update_lesson(&old).await.unwrap();
        assert!(search(&["9009"], false).await.is_empty());
        assert_eq!(search(&["9009"], true).await, vec!["l1"]);
    }

    fn entry(
        id: &str,
        owner: (OwnerKind, &str),
        domain: &str,
        kind: EntryKind,
        title: &str,
        text: &str,
    ) -> ExpertiseEntry {
        let now = Utc::now();
        ExpertiseEntry {
            id: id.into(),
            owner_kind: owner.0,
            owner_id: owner.1.into(),
            domain: domain.into(),
            kind,
            title: title.into(),
            text: text.into(),
            example: None,
            applies_when: String::new(),
            evidence: 1,
            last_confirmed_at: Some(now),
            status: EntryStatus::Active,
            superseded_by: None,
            stats: EntryStats::default(),
            sources: Vec::new(),
            created_at: now,
            updated_at: now,
        }
    }

    /// Entries of one owner and domain are listed; searches see the owners asked for, in
    /// either language, and never history.
    #[tokio::test]
    async fn expertise_entries_are_listed_and_searched_by_owner() {
        let store = SqliteStore::open_in_memory().await.unwrap();
        let me = (OwnerKind::Person, "me");
        let project = (OwnerKind::Project, "p1");
        let entries = [
            entry(
                "e1",
                me,
                "rust",
                EntryKind::Judgment,
                "提交前先跑单元测试",
                "一个会先失败的测试比事后补的更有用",
            ),
            entry(
                "e2",
                me,
                "gui",
                EntryKind::Example,
                "窄屏下拉到单列",
                "表格在 800px 以下改成卡片",
            ),
            entry(
                "e3",
                project,
                "rust",
                EntryKind::Limit,
                "不要给 windows 加软链",
                "软链在 windows 上要管理员权限",
            ),
        ];
        for e in &entries {
            store.expertise_put(e).await.unwrap();
        }
        store
            .expertise_put(&entry(
                "e4",
                me,
                "rust",
                EntryKind::Judgment,
                "旧判断",
                "已被替代",
            ))
            .await
            .unwrap();
        let mut old = store.expertise_get("e4").await.unwrap();
        old.status = EntryStatus::Superseded;
        old.superseded_by = Some("e1".into());
        store.expertise_put(&old).await.unwrap();

        let ids = |es: Vec<ExpertiseEntry>| es.into_iter().map(|e| e.id).collect::<Vec<_>>();
        // Listing is per owner (and domain), newest first, history included.
        let mut mine = ids(store
            .expertise_list(OwnerKind::Person, "me", None)
            .await
            .unwrap());
        mine.sort();
        assert_eq!(mine, vec!["e1", "e2", "e4"]);
        assert_eq!(
            ids(store
                .expertise_list(OwnerKind::Person, "me", Some("gui"))
                .await
                .unwrap()),
            vec!["e2"]
        );
        assert_eq!(
            ids(store
                .expertise_list(OwnerKind::Project, "p1", None)
                .await
                .unwrap()),
            vec!["e3"]
        );

        let search = |owners: &[(OwnerKind, String)], terms: &[&str]| {
            let owners = owners.to_vec();
            let terms: Vec<String> = terms.iter().map(|t| t.to_string()).collect();
            let store = &store;
            async move { ids(store.expertise_search(&owners, &terms, 5).await.unwrap()) }
        };
        let both = [me, project].map(|(k, id)| (k, id.to_string()));
        // Chinese with no spaces, matched inside a longer sentence.
        assert_eq!(search(&both, &["单元测试"]).await, vec!["e1"]);
        // Shorter than a trigram: looked up as a substring.
        assert_eq!(search(&both, &["软链"]).await, vec!["e3"]);
        // Only the owners asked for.
        assert!(
            search(&[(me.0, me.1.to_string())], &["软链"])
                .await
                .is_empty()
        );
        assert_eq!(
            search(&[(me.0, me.1.to_string())], &["卡片"]).await,
            vec!["e2"]
        );
        // Superseded entries are history: not searched, still listed.
        assert!(search(&both, &["旧判断"]).await.is_empty());
        assert!(search(&both, &["nothing like it"]).await.is_empty());
        // FTS syntax in what an agent types is taken as text.
        assert!(search(&both, &["\" OR x"]).await.is_empty());

        // Deleting takes the search entry with it.
        store.expertise_delete("e1").await.unwrap();
        assert!(search(&both, &["单元测试"]).await.is_empty());
        assert!(matches!(
            store.expertise_get("e1").await,
            Err(CoreError::NotFound { .. })
        ));
        assert!(matches!(
            store.expertise_delete("e1").await,
            Err(CoreError::NotFound { .. })
        ));
    }

    fn candidate(id: &str, owner: (OwnerKind, &str), status: CandidateStatus) -> Candidate {
        let now = Utc::now();
        Candidate {
            id: id.into(),
            owner_kind: owner.0,
            owner_id: owner.1.into(),
            domain: "rust".into(),
            proposed: entry(
                "proposed",
                owner,
                "rust",
                EntryKind::Judgment,
                "先写测试",
                "再写实现",
            ),
            conflicts_with: vec!["e1".into()],
            origin: CandidateOrigin::Rework,
            status,
            suggested_by_lead: false,
            note: "返工两次都是没先写测试".into(),
            sources: Vec::new(),
            created_at: now,
            decided_at: None,
        }
    }

    /// Candidates wait for a decision; usage records follow a task and get its outcome once.
    #[tokio::test]
    async fn candidates_wait_for_a_decision_and_usage_follows_the_task() {
        let store = SqliteStore::open_in_memory().await.unwrap();
        let me = (OwnerKind::Person, "me");
        let project = (OwnerKind::Project, "p1");
        store
            .candidate_put(&candidate("c1", me, CandidateStatus::Pending))
            .await
            .unwrap();
        store
            .candidate_put(&candidate("c2", project, CandidateStatus::Pending))
            .await
            .unwrap();
        let ids = |cs: Vec<Candidate>| cs.into_iter().map(|c| c.id).collect::<Vec<_>>();
        assert_eq!(
            ids(store.candidate_list(None, None).await.unwrap()),
            vec!["c1", "c2"]
        );
        assert_eq!(
            ids(store
                .candidate_list(Some((OwnerKind::Person, "me".into())), None)
                .await
                .unwrap()),
            vec!["c1"]
        );
        assert_eq!(
            ids(store
                .candidate_list(None, Some(CandidateStatus::Pending))
                .await
                .unwrap()),
            vec!["c1", "c2"]
        );
        // Accepting is not overwriting: the conflict it names stays for the person to settle.
        store
            .candidate_set_status("c1", CandidateStatus::Accepted)
            .await
            .unwrap();
        let accepted = store
            .candidate_list(Some((OwnerKind::Person, "me".into())), None)
            .await
            .unwrap();
        assert_eq!(accepted[0].status, CandidateStatus::Accepted);
        assert!(accepted[0].decided_at.is_some());
        assert_eq!(accepted[0].conflicts_with, vec!["e1"]);
        assert_eq!(
            ids(store
                .candidate_list(None, Some(CandidateStatus::Pending))
                .await
                .unwrap()),
            vec!["c2"]
        );
        assert!(matches!(
            store
                .candidate_set_status("nope", CandidateStatus::Rejected)
                .await,
            Err(CoreError::NotFound { .. })
        ));

        // Usage: two entries used by one task, one pulled by another.
        let task = TaskId::new();
        let run = RunId::new();
        let agent = AgentId::new();
        let usage = |id: &str, entry: &str, task: Option<TaskId>| UsageRecord {
            id: id.into(),
            entry_id: entry.into(),
            run_id: Some(run),
            task_id: task,
            agent: Some(agent),
            source: UsageSource::Declared,
            outcome: None,
            at: Utc::now(),
        };
        for record in [
            usage("u1", "e1", Some(task)),
            usage("u2", "e2", Some(task)),
            usage("u3", "e1", None),
        ] {
            store.usage_record(&record).await.unwrap();
        }
        assert_eq!(store.usage_list(Some("e1"), None).await.unwrap().len(), 2);
        assert_eq!(store.usage_list(None, Some(task)).await.unwrap().len(), 2);
        // Deciding the task settles both of its records, once.
        assert_eq!(
            store
                .usage_set_outcome(task, UsageOutcome::MergedFirstTry)
                .await
                .unwrap(),
            2
        );
        assert_eq!(
            store
                .usage_set_outcome(task, UsageOutcome::Dropped)
                .await
                .unwrap(),
            0
        );
        let settled = store.usage_list(None, Some(task)).await.unwrap();
        assert!(
            settled
                .iter()
                .all(|u| u.outcome == Some(UsageOutcome::MergedFirstTry))
        );
        // The one with no task keeps no outcome until its own task ends.
        assert!(
            store
                .usage_list(Some("e1"), None)
                .await
                .unwrap()
                .iter()
                .find(|u| u.id == "u3")
                .unwrap()
                .outcome
                .is_none()
        );
    }

    /// A run to hang a history record on; only the fields the record reads matter here.
    fn finished_run() -> Run {
        let now = time_from(&Utc::now().to_rfc3339()).unwrap();
        Run {
            origin_chat_id: None,
            work_id: None,
            node: None,
            worktrees_root: None,
            continuation: None,
            landed: None,
            lead_note: None,
            summary: None,
            checks: Vec::new(),
            checks_state: None,
            id: RunId::new(),
            title: "登录页改版".into(),
            request: "登录页改版：布局和错误提示文案。".into(),
            planner: AgentId::new(),
            status: RunStatus::Completed,
            config: RunConfig {
                worker: AgentId::new(),
                escalate: None,
                reviewer: None,
                auto_approve: false,
                max_parallel: 3,
                max_attempts: 3,
                team: vec![],
                policy: Default::default(),
            },
            repo: PathBuf::from("/repo"),
            base_branch: "main".into(),
            branch: "crossagents/login".into(),
            in_place: false,
            mode: None,
            note: None,
            plan: vec![],
            checks_snapshot: None,
            created_at: now,
            updated_at: now,
        }
    }

    fn history_of(run: &Run) -> crossagents_core::RunHistory {
        crossagents_core::RunHistory {
            run_id: run.id,
            work_id: run.work_id,
            repo: run.repo.clone(),
            title: run.title.clone(),
            request: run.request.clone(),
            status: run.status,
            summary: None,
            note: None,
            base_branch: run.base_branch.clone(),
            branch: run.branch.clone(),
            landed: None,
            tasks: vec![crossagents_core::HistoryTask {
                key: "a".into(),
                title: "布局与按钮".into(),
                assignee: Some("Rex".into()),
                model: Some("claude-haiku-4-5".into()),
                status: TaskStatus::Merged,
            }],
            merged_commits: vec!["c0ffee1".into()],
            created_at: run.created_at,
            ended_at: Some(run.updated_at),
            deleted: false,
        }
    }

    #[tokio::test]
    async fn run_history_round_trip() {
        let store = SqliteStore::open_in_memory().await.unwrap();
        let run = finished_run();
        let mut history = history_of(&run);
        store.upsert_run_history(&history).await.unwrap();
        // Idempotent: the same run writes its record again, in place, with what it now says.
        history.summary = Some("两个按钮加好了。".into());
        let ended = history.ended_at.unwrap();
        history.ended_at = Some(ended + chrono::Duration::hours(1));
        store.upsert_run_history(&history).await.unwrap();

        let stored = store.list_run_history(None).await.unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].summary.as_deref(), Some("两个按钮加好了。"));
        assert_eq!(stored[0].tasks, history.tasks);
        assert_eq!(stored[0].merged_commits, vec!["c0ffee1".to_owned()]);
        // The first time it ended is the one kept.
        assert_eq!(stored[0].ended_at, Some(ended));
        assert!(!stored[0].deleted);
        assert_eq!(
            store
                .list_run_history(Some(Path::new("/repo")))
                .await
                .unwrap()
                .len(),
            1
        );
        assert!(
            store
                .list_run_history(Some(Path::new("/elsewhere")))
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn deleting_a_run_keeps_its_history() {
        let store = SqliteStore::open_in_memory().await.unwrap();
        let run = finished_run();
        store.insert_run(&run).await.unwrap();
        store.upsert_run_history(&history_of(&run)).await.unwrap();

        store.delete_run(run.id).await.unwrap();
        assert!(matches!(
            store.get_run(run.id).await,
            Err(CoreError::NotFound { .. })
        ));
        let history = store
            .list_run_history(Some(Path::new("/repo")))
            .await
            .unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].run_id, run.id);
        assert_eq!(history[0].title, run.title);
        assert!(history[0].deleted, "the run is gone, its record says so");
        // A write after the delete does not bring the run back.
        store.upsert_run_history(&history_of(&run)).await.unwrap();
        assert!(store.list_run_history(None).await.unwrap()[0].deleted);
    }

    #[tokio::test]
    async fn session_search_indexes_english_cjk_streaming_chunks_and_filters() {
        use crossagents_core::{
            CouncilMemberResponse, CouncilMode, CouncilRecord, CouncilStatus, MessageId,
            MessageSource, OutputStream, Role,
        };
        let store = SqliteStore::open_in_memory().await.unwrap();
        let now = Utc::now();
        let make_agent = |name: &str, cwd: &str, archived: bool| Agent {
            id: AgentId::new(),
            name: name.into(),
            name_source: NameSource::Chosen,
            plugin: "codex-native".into(),
            driver: None,
            model: Some("gpt-5.4".into()),
            role: Role::Worker,
            cwd: PathBuf::from(cwd),
            home: PathBuf::from(cwd),
            node: None,
            status: AgentStatus::Idle,
            config: serde_json::Value::Null,
            profile: AgentProfile::default(),
            topic: None,
            archived_at: archived.then_some(now),
            created_at: now,
        };
        let a1 = make_agent("alpha", "C:\\work\\proj-a", false);
        let a2 = make_agent("beta", "C:\\work\\proj-b", true);
        store.insert_agent(&a1).await.unwrap();
        store.insert_agent(&a2).await.unwrap();

        let m1 = MessageId::new();
        let m2 = MessageId::new();
        store
            .append_event(EventKind::AgentInput {
                id: a1.id,
                message_id: m1,
                text: "请帮我检查 WebRTC 分块传输音频的逻辑".into(),
                queued: false,
                queued_reason: None,
                from: Some(MessageSource::Human),
                reply_to: None,
                thread: None,
                reply_excerpt: None,
                attachments: Vec::new(),
                session_refs: Vec::new(),
                notices: Vec::new(),
            })
            .await
            .unwrap();
        store
            .append_event(EventKind::AgentTurnStarted {
                id: a1.id,
                message_id: m1,
            })
            .await
            .unwrap();
        // Streamed output chunks should merge into one searchable document.
        store
            .append_event(EventKind::AgentOutput {
                id: a1.id,
                stream: OutputStream::Text,
                text: "已生成语音回复，路径是 ".into(),
            })
            .await
            .unwrap();
        store
            .append_event(EventKind::AgentOutput {
                id: a1.id,
                stream: OutputStream::Text,
                text: "out/tts_demo.mp3，可以直接播放。".into(),
            })
            .await
            .unwrap();
        store
            .append_event(EventKind::AgentInput {
                id: a2.id,
                message_id: m2,
                text: "archived WebRTC note".into(),
                queued: false,
                queued_reason: None,
                from: Some(MessageSource::Human),
                reply_to: None,
                thread: None,
                reply_excerpt: None,
                attachments: Vec::new(),
                session_refs: Vec::new(),
                notices: Vec::new(),
            })
            .await
            .unwrap();

        // English FTS5 trigram match
        let hits = store
            .search_sessions(&SessionSearchQuery {
                query: "WebRTC".into(),
                include_archived: false,
                limit: 10,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].agent_id, a1.id);
        assert_eq!(hits[0].message_id, Some(m1));
        assert_eq!(hits[0].role, "user");

        // Short 2-char Chinese substring match across merged streaming chunks
        let hits = store
            .search_sessions(&SessionSearchQuery {
                query: "语音".into(),
                include_archived: false,
                limit: 10,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].role, "assistant");
        assert!(hits[0].snippet.contains("tts_demo.mp3"));

        // Include archived returns both sessions
        let hits = store
            .search_sessions(&SessionSearchQuery {
                query: "WebRTC".into(),
                include_archived: true,
                limit: 10,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(hits.len(), 2);

        // CWD filter matches normalized slash paths
        let hits = store
            .search_sessions(&SessionSearchQuery {
                query: "WebRTC".into(),
                cwd: Some("C:/work/proj-b".into()),
                include_archived: true,
                limit: 10,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].agent_id, a2.id);

        // Special characters never break FTS5 syntax
        let hits = store
            .search_sessions(&SessionSearchQuery {
                query: "\"tts_demo.mp3\" (OR)".into(),
                include_archived: true,
                limit: 10,
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(hits.len() <= 1);

        // Deleting an agent cleans up its search index rows
        store.delete_agent(a1.id).await.unwrap();
        let hits = store
            .search_sessions(&SessionSearchQuery {
                query: "tts_demo".into(),
                include_archived: true,
                limit: 10,
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(hits.is_empty());

        // Councils round-trip in SQLite
        let council = CouncilRecord {
            id: "cnc-1".into(),
            question: "Should we use SQLite FTS5 trigram?".into(),
            context: None,
            mode: CouncilMode::Independent,
            status: CouncilStatus::Completed,
            requested_by: None,
            cwd: Some("/repo".into()),
            members: vec![CouncilMemberResponse {
                seat: "A".into(),
                label: "Claude".into(),
                plugin: "claude-native".into(),
                model: Some("claude-opus-4-6".into()),
                agent_id: None,
                status: "ok".into(),
                round1: Some("Yes, trigram handles CJK cleanly.".into()),
                round2: None,
                error: None,
                duration_ms: Some(1200),
            }],
            summary: None,
            created_at: now,
            updated_at: now,
        };
        store.upsert_council(&council).await.unwrap();
        assert_eq!(store.get_council("cnc-1").await.unwrap(), council);
        assert_eq!(store.list_councils(10).await.unwrap().len(), 1);
    }
}
