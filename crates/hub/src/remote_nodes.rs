//! Registry of connected remote nodes, persistent offline snapshots, RPC dispatch,
//! remote terminal stream routing, and `crates/node` driver bridging over the hub's
//! HTTP/SSE node channel.
//!
//! Each remote machine runs `crossagents node run --hub <url> --token <cad_...>` and holds an
//! outbound SSE stream (`GET /v1/node/stream`). Two protocols multiplex cleanly on that stream:
//! - `event: call` / `POST /v1/node/results/{call_id}`: typed RPC (`NodeRpcOp`).
//! - `event: frame` / `POST /v1/node/frames`: `crates/node` JSON-line frames (`ToNode` / `ToHub`)
//!   driving real CLI sessions (`codex`, `claude`, etc.) natively on the remote machine via
//!   [`RemoteNode`] + [`SnapshotDriverInfo`].

use std::collections::HashMap;
use std::str::FromStr;
use std::sync::{Arc, Weak};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use crossagents_api_types::{
    AccountQuota, CliInfo, NodePluginInfo, NodeRpcCall, NodeRpcOp, NodeRpcReply,
    NodeSnapshotUpload, PluginInfo, RemoteNodeInfo, TerminalFrame,
};
use crossagents_core::{
    Capabilities, CoreError, DeviceKind, Driver, DriverKind, EventBus, EventKind, Store,
};
use crossagents_node::{
    HubLink, PluginSnapshot, RemoteNode, SnapshotDriverInfo, Transport, TransportError,
};
use crossagents_plugins::PluginRegistry;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, RwLock, broadcast, mpsc, oneshot, watch};

use crate::models::ModelChoice;

/// Messages pushed from the hub to a connected remote node over `GET /v1/node/stream`.
pub enum NodeStreamMsg {
    Call(NodeRpcCall),
    Frame(String),
}

/// Persisted last-known sanitized observation of a remote node so offline nodes remain visible
/// (with timestamps and last-known catalogs/quotas) across hub restarts.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PersistedNodeSnapshot {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub os: String,
    #[serde(default)]
    pub arch: String,
    #[serde(default)]
    pub hostname: String,
    #[serde(default)]
    pub shell: String,
    #[serde(default)]
    pub default_cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chats_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktrees_dir: Option<String>,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub plugins: Vec<PluginSnapshot>,
    #[serde(default)]
    pub uploaded_plugins: bool,
    #[serde(default)]
    pub plugin_versions: HashMap<String, DateTime<Utc>>,
    #[serde(default)]
    pub full_version: Option<DateTime<Utc>>,
    #[serde(default)]
    pub upload_revision: Option<(String, u64)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugins_updated_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub accounts: Vec<AccountQuota>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accounts_updated_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_connected_at: Option<DateTime<Utc>>,
}

/// Hub end of a single HTTP/SSE node control connection implementing [`Transport`].
struct HttpHubTransport {
    out_tx: mpsc::UnboundedSender<NodeStreamMsg>,
    in_rx: Mutex<mpsc::UnboundedReceiver<String>>,
    closed: watch::Receiver<bool>,
}

#[async_trait]
impl Transport for HttpHubTransport {
    async fn send_line(&self, line: String) -> Result<(), TransportError> {
        if *self.closed.borrow() {
            return Err(TransportError("remote node connection closed".into()));
        }
        self.out_tx
            .send(NodeStreamMsg::Frame(line))
            .map_err(|_| TransportError("remote node stream went away".into()))
    }

    async fn recv_line(&self) -> Option<String> {
        let mut rx = self.in_rx.lock().await;
        let mut closed = self.closed.clone();
        tokio::select! {
            line = rx.recv() => line,
            _ = closed.wait_for(|c| *c) => None,
        }
    }
}

/// Reverse [`HubLink`]: awaits inbound [`HttpHubTransport`] connections pushed when a remote node
/// opens `GET /v1/node/stream`.
struct InboundHubLink {
    accepted: Mutex<mpsc::UnboundedReceiver<Arc<dyn Transport>>>,
}

#[async_trait]
impl HubLink for InboundHubLink {
    async fn connect(&self) -> Result<Arc<dyn Transport>, TransportError> {
        self.accepted
            .lock()
            .await
            .recv()
            .await
            .ok_or_else(|| TransportError("hub node link closed".into()))
    }
}

/// Persistent per-device slot keeping [`RemoteNode`] alive across transient disconnects so
/// session routes and sequence deduplication survive brief network drops.
struct NodeSlot {
    remote: Arc<RemoteNode>,
    accept_tx: mpsc::UnboundedSender<Arc<dyn Transport>>,
}

struct ConnectedNode {
    info: RemoteNodeInfo,
    out_tx: mpsc::UnboundedSender<NodeStreamMsg>,
    in_tx: mpsc::UnboundedSender<String>,
    close_tx: watch::Sender<bool>,
    connection_id: u64,
}

struct RemoteTerminalRoute {
    device_id: String,
    tx: broadcast::Sender<TerminalFrame>,
}

/// Tracks online remote nodes, persisted snapshots, remote terminal streams, bridges
/// [`RemoteNode`] sessions, and matches in-flight RPC replies.
#[derive(Default)]
pub struct RemoteNodes {
    runtime: std::sync::OnceLock<Weak<crate::runtime::Runtime>>,
    merge_gate: Mutex<()>,
    nodes: RwLock<HashMap<String, ConnectedNode>>,
    snapshot_writer: Mutex<()>,
    snapshots: RwLock<HashMap<String, PersistedNodeSnapshot>>,
    slots: RwLock<HashMap<String, Arc<NodeSlot>>>,
    pending: RwLock<HashMap<String, oneshot::Sender<NodeRpcReply>>>,
    remote_terminals: RwLock<HashMap<String, RemoteTerminalRoute>>,
    next_conn: std::sync::atomic::AtomicU64,
    bus: std::sync::OnceLock<Weak<EventBus>>,
    store: std::sync::OnceLock<Arc<dyn Store>>,
}

/// Guard returned by [`RemoteNodes::register`]; dropping it marks the node offline and closes its
/// transport (unless a newer connection for the same device already replaced it).
pub struct NodeRegistration {
    registry: Arc<RemoteNodes>,
    device_id: String,
    connection_id: u64,
    close_tx: watch::Sender<bool>,
}

impl Drop for NodeRegistration {
    fn drop(&mut self) {
        let _ = self.close_tx.send(true);
        let registry = self.registry.clone();
        let device_id = self.device_id.clone();
        let connection_id = self.connection_id;
        tokio::spawn(async move {
            let removed = {
                let mut nodes = registry.nodes.write().await;
                if nodes
                    .get(&device_id)
                    .is_some_and(|n| n.connection_id == connection_id)
                {
                    nodes.remove(&device_id);
                    true
                } else {
                    false
                }
            };
            if removed {
                // Close any live terminal broadcast channels owned by the disconnected node.
                registry.remote_terminals.write().await.retain(|_, route| {
                    if route.device_id == device_id {
                        let _ = route.tx.send(TerminalFrame::Exit { code: None });
                        false
                    } else {
                        true
                    }
                });
                tracing::info!(node = %device_id, "remote node disconnected");
                registry.notify_changed(&device_id).await;
            }
        });
    }
}

impl RemoteNodes {
    pub(crate) fn attach_runtime(&self, runtime: Weak<crate::runtime::Runtime>) {
        let _ = self.runtime.set(runtime);
    }
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_bus(bus: Weak<EventBus>) -> Self {
        let this = Self::default();
        let _ = this.bus.set(bus);
        this
    }

    pub fn with_bus_and_store(bus: Weak<EventBus>, store: Arc<dyn Store>) -> Self {
        let this = Self::default();
        let _ = this.bus.set(bus);
        let _ = this.store.set(store);
        this
    }

    /// Loads persisted snapshots from the store at hub startup so offline nodes show their last
    /// known plugins, capabilities, and sanitized account quotas immediately.
    pub async fn hydrate_snapshots(&self) {
        let Some(store) = self.store.get() else {
            return;
        };
        let Ok(rows) = store.list_node_snapshots().await else {
            return;
        };
        let mut map = self.snapshots.write().await;
        for (device_id, _updated_at, raw) in rows {
            match serde_json::from_str::<PersistedNodeSnapshot>(&raw) {
                Ok(snap) => {
                    map.insert(device_id, snap);
                }
                Err(err) => {
                    tracing::warn!(node = %device_id, error = %err, "ignoring corrupt persisted node snapshot");
                }
            }
        }
    }

    async fn persist_snapshot(&self, device_id: &str) {
        // Serialize disk writes and always take the latest merged image after waiting.
        let _writer = self.snapshot_writer.lock().await;
        let Some(snap) = self.snapshots.read().await.get(device_id).cloned() else {
            return;
        };
        let Some(store) = self.store.get() else {
            return;
        };
        let Ok(raw) = serde_json::to_string(&snap) else {
            return;
        };
        if let Err(err) = store
            .upsert_node_snapshot(device_id, Utc::now(), &raw)
            .await
        {
            tracing::warn!(node = %device_id, error = %err, "cannot persist node snapshot");
        }
    }

    /// Removes all in-memory and persisted state for a revoked device.
    pub async fn forget_device(&self, device_id: &str) {
        let _writer = self.snapshot_writer.lock().await;
        self.snapshots.write().await.remove(device_id);
        self.slots.write().await.remove(device_id);
        self.remote_terminals
            .write()
            .await
            .retain(|_, route| route.device_id != device_id);
        if let Some(store) = self.store.get() {
            let _ = store.delete_node_snapshot(device_id).await;
        }
        self.notify_changed(device_id).await;
    }

    async fn notify_changed(&self, device_id: &str) {
        if let Some(bus) = self.bus.get().and_then(Weak::upgrade) {
            let _ = bus
                .publish(EventKind::NodeChanged {
                    id: device_id.to_owned(),
                })
                .await;
        }
    }

    async fn slot_for(&self, device_id: &str) -> Arc<NodeSlot> {
        if let Some(slot) = self.slots.read().await.get(device_id).cloned() {
            return slot;
        }
        let mut slots = self.slots.write().await;
        slots
            .entry(device_id.to_owned())
            .or_insert_with(|| {
                let (accept_tx, accepted) = mpsc::unbounded_channel();
                let link = Arc::new(InboundHubLink {
                    accepted: Mutex::new(accepted),
                });
                let remote = Arc::new(RemoteNode::new(link));
                Arc::new(NodeSlot { remote, accept_tx })
            })
            .clone()
    }

    /// Registers a newly connected remote node, hooks up its [`RemoteNode`] transport, and returns
    /// its outbound SSE message receiver plus a drop guard that unregisters it on disconnect.
    pub async fn register(
        self: &Arc<Self>,
        mut info: RemoteNodeInfo,
    ) -> (mpsc::UnboundedReceiver<NodeStreamMsg>, NodeRegistration) {
        let (out_tx, out_rx) = mpsc::unbounded_channel();
        let (in_tx, in_rx) = mpsc::unbounded_channel();
        let (close_tx, close_rx) = watch::channel(false);
        let connection_id = self
            .next_conn
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            + 1;
        let device_id = info.id.clone();
        info.online = true;

        let slot = self.slot_for(&device_id).await;
        if let Some(reg) = slot.remote.register() {
            info.plugins = snapshots_to_api(&reg.plugins);
            info.capabilities = reg.capabilities.clone();
        } else if let Some(prev) = self.snapshots.read().await.get(&device_id).cloned() {
            // Preserve last known snapshot until the fresh `Register` frame arrives.
            if info.plugins.is_empty() && !prev.plugins.is_empty() {
                info.plugins = snapshots_to_api(&prev.plugins);
            }
            if info.capabilities.is_empty() && !prev.capabilities.is_empty() {
                info.capabilities = prev.capabilities;
            }
            info.plugins_updated_at = prev.plugins_updated_at;
            info.accounts_updated_at = prev.accounts_updated_at;
        }

        // Persist basic connection metadata immediately while keeping prior plugins/accounts.
        {
            let mut snaps = self.snapshots.write().await;
            let entry = snaps.entry(device_id.clone()).or_default();
            entry.name = info.name.clone();
            entry.os = info.os.clone();
            entry.arch = info.arch.clone();
            entry.hostname = info.hostname.clone();
            entry.shell = info.shell.clone();
            entry.default_cwd = info.default_cwd.clone();
            entry.chats_dir = info.chats_dir.clone();
            entry.worktrees_dir = info.worktrees_dir.clone();
            entry.version = info.version.clone();
            entry.last_connected_at = Some(info.connected_at);
            if entry.uploaded_plugins {
                info.plugins = snapshots_to_api(&entry.plugins);
                info.plugins_updated_at = entry.plugins_updated_at;
            }
        }
        self.persist_snapshot(&device_id).await;

        tracing::info!(
            node = %info.name,
            id = %device_id,
            os = %info.os,
            hostname = %info.hostname,
            "remote node connected"
        );
        {
            let mut nodes = self.nodes.write().await;
            if let Some(prev) = nodes.insert(
                device_id.clone(),
                ConnectedNode {
                    info,
                    out_tx: out_tx.clone(),
                    in_tx,
                    close_tx: close_tx.clone(),
                    connection_id,
                },
            ) {
                let _ = prev.close_tx.send(true);
            }
        }

        let transport: Arc<dyn Transport> = Arc::new(HttpHubTransport {
            out_tx,
            in_rx: Mutex::new(in_rx),
            closed: close_rx.clone(),
        });
        // Subscribe before handing off the transport, even a synchronous Register must be observed.
        tracing::info!(%device_id,connection_id,"execution node connected");
        let mut reg_rx = slot.remote.watch_register();
        let _ = slot.accept_tx.send(transport);

        // Watch for `Register` frames arriving on this connection so `GET /v1/nodes` and the GUI
        // learn the node's installed plugins/models/capabilities as soon as it finishes handshaking.
        let registry = self.clone();
        let watch_id = device_id.clone();
        let mut closed_watch = close_rx;
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    closed = closed_watch.changed() => {
                        if closed.is_err() || *closed_watch.borrow() {
                            break;
                        }
                    }
                    changed = reg_rx.changed() => {
                        if changed.is_err() {
                            break;
                        }
                        let reg = reg_rx.borrow().clone();
                        if let Some(reg) = reg {
                            let now = Utc::now();
                            let plugins = snapshots_to_api(&reg.plugins);
                            let updated = {
                                let mut nodes = registry.nodes.write().await;
                                if let Some(conn) = nodes.get_mut(&watch_id)
                                    && conn.connection_id == connection_id
                                {
                                    let mut snaps = registry.snapshots.write().await;
                                    let entry = snaps.entry(watch_id.clone()).or_default();
                                    // Register is a startup image, replayed unchanged on reconnect.
                                    if !entry.uploaded_plugins {
                                        entry.plugins = reg.plugins.clone();
                                        entry.plugins_updated_at = Some(now);
                                        conn.info.plugins = plugins;
                                        conn.info.plugins_updated_at = Some(now);
                                    } else {
                                        for p in &mut entry.plugins {
                                            if let Some(base) = reg.plugins.iter().find(|r| r.name == p.name) {
                                                p.capabilities = base.capabilities.clone();
                                            }
                                        }
                                    }
                                    entry.capabilities = reg.capabilities.clone();
                                    conn.info.capabilities = reg.capabilities.clone();
                                    if !reg.hostname.trim().is_empty() {
                                        entry.hostname = reg.hostname.clone();
                                        conn.info.hostname = reg.hostname.clone();
                                    }
                                    true
                                } else {
                                    false
                                }
                            };
                            if updated {
                                registry.persist_snapshot(&watch_id).await;
                                registry.notify_changed(&watch_id).await;
                                if let Some(runtime)=registry.runtime.get().and_then(Weak::upgrade){
                                    let id=watch_id.clone();
                                    tokio::spawn(async move {runtime.node_ready(&id).await;});
                                }
                            }
                        }
                    }
                }
            }
        });

        self.notify_changed(&device_id).await;

        (
            out_rx,
            NodeRegistration {
                registry: self.clone(),
                device_id,
                connection_id,
                close_tx,
            },
        )
    }

    /// Records a sanitized snapshot uploaded by an authenticated connected node
    /// (`POST /v1/node/snapshot`). Never accepts raw proxy credentials.
    pub async fn record_snapshot(
        &self,
        device_id: &str,
        upload: NodeSnapshotUpload,
    ) -> Result<(), CoreError> {
        self.merge_snapshot(device_id, upload, None).await
    }

    pub(crate) async fn versioned_snapshot(
        &self,
        id: &str,
        mut upload: NodeSnapshotUpload,
        epoch: &str,
        revision: u64,
    ) -> Result<(), CoreError> {
        let slot = self
            .slots
            .read()
            .await
            .get(id)
            .cloned()
            .ok_or_else(|| CoreError::Conflict("missing node registration".into()))?;
        let mut registration = slot.remote.watch_register();
        if tokio::time::timeout(
            Duration::from_secs(3),
            registration.wait_for(|r| r.as_ref().is_some_and(|r| r.epoch == epoch)),
        )
        .await
        .is_err()
        {
            return Err(CoreError::Conflict("stale node epoch".into()));
        }
        let _merge = self.merge_gate.lock().await;
        if !slot.remote.register().is_some_and(|r| r.epoch == epoch) {
            return Err(CoreError::Conflict("node replaced".into()));
        }
        upload.observed_at = Some(Utc::now());
        self.apply_snapshot(id, upload, None, Some((epoch.to_owned(), revision)))
            .await
    }

    pub(crate) async fn merge_snapshot(
        &self,
        device_id: &str,
        upload: NodeSnapshotUpload,
        only: Option<&str>,
    ) -> Result<(), CoreError> {
        let _merge = self.merge_gate.lock().await;
        self.apply_snapshot(device_id, upload, only, None).await
    }

    async fn apply_snapshot(
        &self,
        device_id: &str,
        upload: NodeSnapshotUpload,
        only: Option<&str>,
        version: Option<(String, u64)>,
    ) -> Result<(), CoreError> {
        let now = upload.observed_at.unwrap_or_else(Utc::now);
        let mut updated_accounts = false;
        let mut updated_plugins = false;

        let sanitized_accounts: Option<Vec<AccountQuota>> = upload.accounts.map(|list| {
            list.into_iter()
                .map(|q| sanitize_account_quota(q, device_id, now))
                .collect()
        });

        let snap_to_save = {
            let mut snaps = self.snapshots.write().await;
            let entry = snaps.entry(device_id.to_owned()).or_default();
            if let Some((epoch, revision)) = version {
                if entry
                    .upload_revision
                    .as_ref()
                    .is_some_and(|(e, r)| e == &epoch && *r >= revision)
                {
                    return Ok(());
                }
                if entry
                    .upload_revision
                    .as_ref()
                    .is_none_or(|(e, _)| e != &epoch)
                {
                    entry.full_version = None;
                    entry.plugin_versions.clear();
                    entry.plugins_updated_at = None;
                    entry.accounts_updated_at = None;
                }
                entry.upload_revision = Some((epoch, revision));
            }
            if let Some(caps) = &upload.capabilities
                && entry.plugins_updated_at.is_none_or(|at| at <= now)
            {
                entry.capabilities = caps.clone();
            }
            if let Some(plugins) = &upload.plugins
                && entry.full_version.is_none_or(|at| at <= now)
                && only
                    .is_none_or(|name| entry.plugin_versions.get(name).is_none_or(|at| *at <= now))
            {
                let mut next: Vec<_> = plugins
                    .iter()
                    .map(|p| {
                        let existing_caps = entry
                            .plugins
                            .iter()
                            .find(|e| e.name == p.name)
                            .and_then(|e| e.capabilities.clone());
                        PluginSnapshot {
                            name: p.name.clone(),
                            installed: p.installed,
                            version: p.version.clone(),
                            driver: p.driver.clone(),
                            models: p.models.clone(),
                            efforts: p.efforts.clone(),
                            efforts_by_model: p.efforts_by_model.clone(),
                            capabilities: existing_caps,
                        }
                    })
                    .collect();
                if let Some(name) = only {
                    entry.plugin_versions.insert(name.into(), now);
                    next.retain(|p| p.name == name);
                    next.extend(entry.plugins.iter().filter(|p| p.name != name).cloned());
                } else {
                    entry.full_version = Some(now);
                    entry.plugin_versions.retain(|_, at| *at > now);
                    next.retain(|p| !entry.plugin_versions.contains_key(&p.name));
                    next.extend(
                        entry
                            .plugins
                            .iter()
                            .filter(|p| entry.plugin_versions.contains_key(&p.name))
                            .cloned(),
                    );
                }
                entry.plugins = next;
                entry.uploaded_plugins = true;
                entry.plugins_updated_at = Some(entry.plugins_updated_at.unwrap_or(now).max(now));
                updated_plugins = true;
            }
            if let Some(accounts) = &sanitized_accounts
                && entry.accounts_updated_at.is_none_or(|at| at <= now)
            {
                entry.accounts = accounts.clone();
                entry.accounts_updated_at = Some(now);
                updated_accounts = true;
            }
            entry.clone()
        };

        {
            let mut nodes = self.nodes.write().await;
            if let Some(conn) = nodes.get_mut(device_id) {
                if upload.capabilities.is_some() {
                    conn.info.capabilities = snap_to_save.capabilities.clone();
                }
                if updated_plugins {
                    conn.info.plugins = snapshots_to_api(&snap_to_save.plugins);
                    conn.info.plugins_updated_at = snap_to_save.plugins_updated_at;
                }
                if updated_accounts {
                    conn.info.accounts_updated_at = Some(now);
                }
            }
        }

        self.persist_snapshot(device_id).await;

        if updated_plugins || updated_accounts {
            self.notify_changed(device_id).await;
        }
        if updated_accounts && let Some(bus) = self.bus.get().and_then(Weak::upgrade) {
            for q in &snap_to_save.accounts {
                let _ = bus
                    .publish(EventKind::AccountQuotaUpdated {
                        id: format!("{device_id}:{}", q.account.id),
                    })
                    .await;
            }
        }
        Ok(())
    }

    /// Feeds one or more newline-delimited `ToHub` JSON frames posted by a remote node.
    pub async fn feed_frames(&self, device_id: &str, body: &str) -> bool {
        let tx = {
            let nodes = self.nodes.read().await;
            nodes.get(device_id).map(|n| n.in_tx.clone())
        };
        let Some(tx) = tx else {
            return false;
        };
        for raw in body.lines() {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            let mut line = trimmed.to_owned();
            line.push('\n');
            if tx.send(line).is_err() {
                return false;
            }
        }
        true
    }

    /// Registers a broadcast channel for a remote terminal hosted on `device_id`.
    pub async fn register_remote_terminal(
        &self,
        terminal_id: &str,
        device_id: &str,
    ) -> broadcast::Receiver<TerminalFrame> {
        let mut map = self.remote_terminals.write().await;
        if let Some(existing) = map.get(terminal_id)
            && existing.device_id == device_id
        {
            return existing.tx.subscribe();
        }
        let (tx, rx) = broadcast::channel(512);
        map.insert(
            terminal_id.to_owned(),
            RemoteTerminalRoute {
                device_id: device_id.to_owned(),
                tx,
            },
        );
        rx
    }

    /// Returns the owning `device_id` for a remote terminal id, if known.
    pub async fn remote_terminal_owner(&self, terminal_id: &str) -> Option<String> {
        self.remote_terminals
            .read()
            .await
            .get(terminal_id)
            .map(|r| r.device_id.clone())
    }

    /// Delivers a live `TerminalFrame` pushed by `device_id` for `terminal_id`.
    pub async fn feed_terminal_frame(
        &self,
        device_id: &str,
        terminal_id: &str,
        frame: TerminalFrame,
    ) -> bool {
        let is_exit = matches!(frame, TerminalFrame::Exit { .. });
        let sent = {
            let map = self.remote_terminals.read().await;
            if let Some(route) = map.get(terminal_id)
                && route.device_id == device_id
            {
                let _ = route.tx.send(frame);
                true
            } else {
                false
            }
        };
        if is_exit && sent {
            self.remote_terminals.write().await.remove(terminal_id);
        }
        sent
    }

    /// Removes routing state for a closed remote terminal.
    pub async fn remove_remote_terminal(&self, terminal_id: &str) {
        self.remote_terminals.write().await.remove(terminal_id);
    }

    /// Best-effort synchronous OS lookup for a connected remote node by id, name, or hostname.
    pub fn online_os(&self, key: &str) -> Option<crossagents_core::DeviceOs> {
        let key = key.trim();
        if key.is_empty() || key.eq_ignore_ascii_case("local") {
            return None;
        }
        let nodes = self.nodes.try_read().ok()?;
        let found = nodes.get(key).or_else(|| {
            nodes.values().find(|n| {
                n.info.name.eq_ignore_ascii_case(key) || n.info.hostname.eq_ignore_ascii_case(key)
            })
        })?;
        crossagents_core::DeviceOs::parse_reported(&found.info.os)
    }

    /// Finds an online remote node by id, name, or hostname (case-insensitively).
    pub async fn resolve_online(&self, key: &str) -> Option<RemoteNodeInfo> {
        let key = key.trim();
        if key.is_empty() || key.eq_ignore_ascii_case("local") {
            return None;
        }
        let nodes = self.nodes.read().await;
        let found = nodes.get(key).or_else(|| {
            nodes.values().find(|n| {
                n.info.name.eq_ignore_ascii_case(key) || n.info.hostname.eq_ignore_ascii_case(key)
            })
        })?;
        let mut info = found.info.clone();
        if let Some(slot) = self.slots.read().await.get(&info.id)
            && let Some(reg) = slot.remote.register()
        {
            if info.plugins.is_empty() {
                info.plugins = snapshots_to_api(&reg.plugins);
            }
            if info.capabilities.is_empty() {
                info.capabilities = reg.capabilities.clone();
            }
        }
        if let Some(snap) = self.snapshots.read().await.get(&info.id)
            && snap.uploaded_plugins
        {
            info.plugins = snapshots_to_api(&snap.plugins);
            info.plugins_updated_at = snap.plugins_updated_at;
        }
        Some(info)
    }

    /// Resolves a remote node ID from either online nodes or persisted snapshots (for offline viewing).
    async fn resolve_any_id(&self, key: &str) -> Option<(String, Option<RemoteNodeInfo>)> {
        let key = key.trim();
        if key.is_empty() || key.eq_ignore_ascii_case("local") {
            return None;
        }
        if let Some(online) = self.resolve_online(key).await {
            return Some((online.id.clone(), Some(online)));
        }
        let snaps = self.snapshots.read().await;
        if snaps.contains_key(key) {
            return Some((key.to_owned(), None));
        }
        snaps
            .iter()
            .find(|(_, s)| s.name.eq_ignore_ascii_case(key) || s.hostname.eq_ignore_ascii_case(key))
            .map(|(id, _)| (id.clone(), None))
    }

    /// Whether the connected remote node `node_key` advertised `capability`.
    pub async fn has_capability(&self, node_key: &str, capability: &str) -> bool {
        let Some(info) = self.resolve_online(node_key).await else {
            return false;
        };
        if info.capabilities.iter().any(|c| c == capability) {
            return true;
        }
        if let Some(slot) = self.slots.read().await.get(&info.id)
            && let Some(reg) = slot.remote.register()
        {
            return reg.contains(capability);
        }
        false
    }

    pub(crate) async fn account_models(
        &self,
        node: &str,
        plugin: &str,
        account: Option<&str>,
    ) -> Result<Option<Vec<crossagents_core::ModelInfo>>, CoreError> {
        let Some((id, _)) = self.resolve_any_id(node).await else {
            return Ok(None);
        };
        let snaps = self.snapshots.read().await;
        let Some(snap) = snaps.get(&id) else {
            return Ok(None);
        };
        if let Some(account) = account {
            let Some(q) = snap.accounts.iter().find(|q| q.account.id == account) else {
                return Ok(Some(Vec::new()));
            };
            if q.account.provider != plugin {
                return Err(CoreError::Unsupported(format!(
                    "account {account:?} does not belong to {plugin}"
                )));
            }
            return Ok(Some(q.models.clone()));
        }
        let mut logins = snap
            .accounts
            .iter()
            .filter(|q| q.account.provider == plugin);
        let Some(first) = logins.next() else {
            return Ok(None);
        };
        Ok(Some(if logins.next().is_none() {
            first.models.clone()
        } else {
            Vec::new()
        }))
    }

    /// Looks up a sanitized account reported by `node_key` (online or persisted snapshot).
    pub async fn find_account(&self, node_key: &str, account_id: &str) -> Option<AccountQuota> {
        let (device_id, _) = self.resolve_any_id(node_key).await?;
        let snaps = self.snapshots.read().await;
        snaps
            .get(&device_id)?
            .accounts
            .iter()
            .find(|q| q.account.id == account_id)
            .cloned()
    }

    /// Returns all sanitized remote accounts (online and offline snapshots) enriched with node
    /// display name, online state, observation timestamp, and active agents bound to `(node, account)`.
    pub async fn all_remote_accounts(
        &self,
        store: &dyn Store,
        filter_node: Option<&str>,
    ) -> Vec<AccountQuota> {
        let online_nodes: HashMap<String, RemoteNodeInfo> = {
            let nodes = self.nodes.read().await;
            nodes
                .iter()
                .map(|(id, c)| (id.clone(), c.info.clone()))
                .collect()
        };
        let devices: HashMap<String, crossagents_core::Device> = store
            .list_devices()
            .await
            .unwrap_or_default()
            .into_iter()
            .filter(|d| d.revoked_at.is_none())
            .map(|d| (d.id.clone(), d))
            .collect();
        let agents = store.list_agents().await.unwrap_or_default();

        let filter = filter_node
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("local"));

        let snaps = self.snapshots.read().await;
        let mut out = Vec::new();
        for (device_id, snap) in snaps.iter() {
            // Skip revoked devices unless they somehow reconnected.
            if !devices.contains_key(device_id) && !online_nodes.contains_key(device_id) {
                continue;
            }
            let online = online_nodes.contains_key(device_id);
            let node_name = online_nodes
                .get(device_id)
                .map(|n| n.name.clone())
                .or_else(|| devices.get(device_id).map(|d| d.name.clone()))
                .or_else(|| (!snap.name.is_empty()).then(|| snap.name.clone()))
                .unwrap_or_else(|| device_id.clone());

            if let Some(f) = filter
                && !device_id.eq_ignore_ascii_case(f)
                && !node_name.eq_ignore_ascii_case(f)
                && !snap.hostname.eq_ignore_ascii_case(f)
            {
                continue;
            }

            for raw_q in &snap.accounts {
                let mut q = raw_q.clone();
                q.node = Some(device_id.clone());
                q.node_name = Some(node_name.clone());
                q.node_online = Some(online);
                if q.observed_at.is_none() {
                    q.observed_at = snap.accounts_updated_at;
                }
                let bound: Vec<String> = agents
                    .iter()
                    .filter(|a| {
                        a.archived_at.is_none()
                            && a.node
                                .as_deref()
                                .is_some_and(|n| n.eq_ignore_ascii_case(device_id))
                            && (a
                                .config
                                .get("account")
                                .and_then(|v| v.as_str())
                                .is_some_and(|id| id == q.account.id)
                                || (a.config.get("account").is_none()
                                    && a.plugin == q.account.provider
                                    && snap
                                        .accounts
                                        .iter()
                                        .filter(|other| other.account.provider == a.plugin)
                                        .count()
                                        == 1))
                    })
                    .map(|a| a.name.clone())
                    .collect();
                q.agents = bound;
                out.push(q);
            }
        }
        out.sort_by(|a, b| {
            b.node_online
                .unwrap_or(false)
                .cmp(&a.node_online.unwrap_or(false))
                .then_with(|| a.node_name.cmp(&b.node_name))
                .then_with(|| a.account.provider.cmp(&b.account.provider))
                .then_with(|| a.account.id.cmp(&b.account.id))
        });
        out
    }

    /// Lists all online remote node device IDs (optionally filtering by capability).
    pub async fn online_ids(&self, required_capability: Option<&str>) -> Vec<String> {
        let nodes = self.nodes.read().await;
        let slots = self.slots.read().await;
        nodes
            .iter()
            .filter(|(id, conn)| {
                let Some(cap) = required_capability else {
                    return true;
                };
                if conn.info.capabilities.iter().any(|c| c == cap) {
                    return true;
                }
                slots
                    .get(*id)
                    .and_then(|s| s.remote.register())
                    .is_some_and(|r| r.contains(cap))
            })
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// Returns a [`Driver`] executing on the connected remote node `node_key`.
    pub async fn driver(
        &self,
        node_key: &str,
        plugin: &str,
        driver_override: Option<&str>,
    ) -> Result<Arc<dyn Driver>, CoreError> {
        let info = self.resolve_online(node_key).await.ok_or_else(|| {
            CoreError::Agent(format!(
                "节点 {node_key:?} 当前离线，无法启动或连接会话。请在该机器上运行 `crossagents node run` 后重试。"
            ))
        })?;
        let slot = self
            .slots
            .read()
            .await
            .get(&info.id)
            .cloned()
            .ok_or_else(|| CoreError::Agent(format!("节点 {:?} 尚未建立会话通道", info.name)))?;

        // Give the initial `Register` frame a brief moment if the node just connected.
        if !slot.remote.is_online() {
            let mut rx = slot.remote.watch_register();
            let _ = tokio::time::timeout(Duration::from_secs(3), rx.wait_for(|reg| reg.is_some()))
                .await;
        }

        let snapshot = self
            .plugin_snapshots(&info.id)
            .await
            .into_iter()
            .find(|p| p.name == plugin)
            .unwrap_or_else(|| PluginSnapshot {
                name: plugin.to_owned(),
                installed: true,
                version: None,
                driver: driver_override.map(str::to_owned),
                models: Vec::new(),
                efforts: Vec::new(),
                efforts_by_model: Default::default(),
                capabilities: None,
            });
        let kind = driver_override
            .and_then(|d| DriverKind::from_str(d).ok())
            .or_else(|| {
                snapshot
                    .driver
                    .as_deref()
                    .and_then(|d| DriverKind::from_str(d).ok())
            });
        let driver_info = Arc::new(SnapshotDriverInfo::new(snapshot));
        Ok(Arc::new(slot.remote.driver(plugin, kind, driver_info)))
    }

    async fn plugin_snapshots(&self, device_id: &str) -> Vec<PluginSnapshot> {
        if let Some(snap) = self.snapshots.read().await.get(device_id)
            && (snap.uploaded_plugins || !snap.plugins.is_empty())
        {
            return snap.plugins.clone();
        }
        self.slots
            .read()
            .await
            .get(device_id)
            .and_then(|slot| slot.remote.register())
            .map(|r| r.plugins)
            .unwrap_or_default()
    }

    /// Returns `PluginInfo` entries reported by a remote node (online or persisted offline snapshot).
    pub async fn remote_plugins(&self, node_key: &str) -> Result<Vec<PluginInfo>, CoreError> {
        self.remote_plugins_with(node_key, None, None).await
    }

    /// Returns `PluginInfo` entries reported by a remote node (online or persisted offline snapshot),
    /// enriching them with profile metadata from `registry` and applying hub `model_choice` filters.
    pub async fn remote_plugins_with(
        &self,
        node_key: &str,
        registry: Option<&PluginRegistry>,
        model_choice: Option<&ModelChoice>,
    ) -> Result<Vec<PluginInfo>, CoreError> {
        let Some((device_id, online_info)) = self.resolve_any_id(node_key).await else {
            return Ok(Vec::new());
        };
        let persisted = self.snapshots.read().await.get(&device_id).cloned();

        let plugins = self.plugin_snapshots(&device_id).await;

        let raw_os = online_info
            .as_ref()
            .map(|i| i.os.as_str())
            .or_else(|| persisted.as_ref().map(|p| p.os.as_str()))
            .unwrap_or("unknown");
        let node_os = crossagents_core::DeviceOs::parse_reported(raw_os)
            .unwrap_or(crossagents_core::DeviceOs::Other);

        Ok(plugins
            .into_iter()
            .map(|p| snapshot_to_plugin_info(p, node_os, registry, model_choice))
            .collect())
    }

    /// Returns filtered available models for `plugin` on remote node `node_key`, applying
    /// `model_choice`. Used by orchestrator/collaboration model resolution.
    pub async fn available_models(
        &self,
        node_key: &str,
        plugin: &str,
        registry: Option<&PluginRegistry>,
        model_choice: &ModelChoice,
    ) -> Vec<String> {
        let Ok(plugins) = self
            .remote_plugins_with(node_key, registry, Some(model_choice))
            .await
        else {
            return Vec::new();
        };
        plugins
            .into_iter()
            .find(|p| p.name == plugin)
            .filter(|p| p.cli.as_ref().is_none_or(|c| c.installed))
            .map(|p| p.models)
            .unwrap_or_default()
    }

    /// Lists all known nodes: the hub's own `"local"` machine first, then connected remote nodes,
    /// then any non-revoked offline `DeviceKind::Node` / previously connected devices from store
    /// enriched with their last persisted snapshots.
    pub async fn list(
        &self,
        store: &dyn Store,
        plugins: &PluginRegistry,
        started_at: DateTime<Utc>,
        version: &str,
    ) -> Vec<RemoteNodeInfo> {
        let mut out = vec![local_node_info(plugins, started_at, version)];
        let snaps = self.snapshots.read().await.clone();
        let connected: HashMap<String, RemoteNodeInfo> = {
            let nodes = self.nodes.read().await;
            let slots = self.slots.read().await;
            nodes
                .iter()
                .map(|(id, n)| {
                    let mut info = n.info.clone();
                    if let Some(snap) = snaps.get(id) {
                        if snap.uploaded_plugins
                            || (!snap.plugins.is_empty() && info.plugins.is_empty())
                        {
                            info.plugins = snapshots_to_api(&snap.plugins);
                        }
                        if info.capabilities.is_empty() {
                            info.capabilities = snap.capabilities.clone();
                        }
                        if info.plugins_updated_at.is_none() {
                            info.plugins_updated_at = snap.plugins_updated_at;
                        }
                        if info.accounts_updated_at.is_none() {
                            info.accounts_updated_at = snap.accounts_updated_at;
                        }
                    }
                    if info.plugins.is_empty()
                        && !snaps.get(id).is_some_and(|s| s.uploaded_plugins)
                        && let Some(slot) = slots.get(id)
                        && let Some(reg) = slot.remote.register()
                    {
                        info.plugins = snapshots_to_api(&reg.plugins);
                        if info.capabilities.is_empty() {
                            info.capabilities = reg.capabilities.clone();
                        }
                    }
                    (id.clone(), info)
                })
                .collect()
        };

        let mut remote: Vec<RemoteNodeInfo> = connected.values().cloned().collect();
        let known_slots: std::collections::HashSet<String> = {
            let slots = self.slots.read().await;
            slots.keys().cloned().collect()
        };
        let agent_nodes: std::collections::HashSet<String> = store
            .list_agents()
            .await
            .unwrap_or_default()
            .into_iter()
            .filter(|a| a.archived_at.is_none())
            .filter_map(|a| a.node)
            .map(|n| n.trim().to_ascii_lowercase())
            .filter(|n| !n.is_empty() && n != "local")
            .collect();
        if let Ok(devices) = store.list_devices().await {
            for dev in devices {
                if dev.revoked_at.is_some() || connected.contains_key(&dev.id) {
                    continue;
                }
                let snap = snaps.get(&dev.id);
                let is_node_device = dev.kind == DeviceKind::Node
                    || known_slots.contains(&dev.id)
                    || snap.is_some()
                    || agent_nodes.contains(&dev.id.to_ascii_lowercase())
                    || agent_nodes.contains(&dev.name.to_ascii_lowercase());
                if !is_node_device {
                    continue;
                }
                let os = snap
                    .map(|s| s.os.clone())
                    .filter(|s| !s.is_empty() && s != "unknown")
                    .unwrap_or_else(|| {
                        dev.os
                            .map(|o| match o {
                                crossagents_core::DeviceOs::Windows => "windows",
                                crossagents_core::DeviceOs::Macos => "macos",
                                crossagents_core::DeviceOs::Linux => "linux",
                                crossagents_core::DeviceOs::Ios => "ios",
                                crossagents_core::DeviceOs::Android => "android",
                                crossagents_core::DeviceOs::Other => "unknown",
                            })
                            .unwrap_or("unknown")
                            .into()
                    });
                remote.push(RemoteNodeInfo {
                    id: dev.id,
                    name: dev.name.clone(),
                    os,
                    arch: snap.map(|s| s.arch.clone()).unwrap_or_default(),
                    hostname: snap
                        .map(|s| s.hostname.clone())
                        .filter(|h| !h.is_empty())
                        .unwrap_or(dev.name),
                    shell: snap.map(|s| s.shell.clone()).unwrap_or_default(),
                    default_cwd: snap.map(|s| s.default_cwd.clone()).unwrap_or_default(),
                    chats_dir: snap.and_then(|s| s.chats_dir.clone()),
                    worktrees_dir: snap.and_then(|s| s.worktrees_dir.clone()),
                    version: snap.map(|s| s.version.clone()).unwrap_or_default(),
                    connected_at: snap
                        .and_then(|s| s.last_connected_at)
                        .or(dev.last_seen_at)
                        .unwrap_or(dev.created_at),
                    local: false,
                    online: false,
                    capabilities: snap.map(|s| s.capabilities.clone()).unwrap_or_default(),
                    plugins: snap
                        .map(|s| snapshots_to_api(&s.plugins))
                        .unwrap_or_default(),
                    plugins_updated_at: snap.and_then(|s| s.plugins_updated_at),
                    accounts_updated_at: snap.and_then(|s| s.accounts_updated_at),
                });
            }
        }
        remote.sort_by(|a, b| {
            b.online
                .cmp(&a.online)
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
        out.extend(remote);
        out
    }

    /// Delivers a reply posted by a remote node for `call_id`. Returns `true` if a caller was
    /// waiting for it.
    pub async fn complete(&self, call_id: &str, reply: NodeRpcReply) -> bool {
        let tx = self.pending.write().await.remove(call_id);
        match tx {
            Some(tx) => tx.send(reply).is_ok(),
            None => false,
        }
    }

    /// Dispatches `op` to the connected remote node named `node_key` (matched by id, name, or
    /// hostname, case-insensitively) and decodes the typed response.
    pub async fn call<T: DeserializeOwned>(
        &self,
        node_key: &str,
        op: NodeRpcOp,
        timeout: Duration,
    ) -> Result<T, CoreError> {
        let key = node_key.trim();
        if key.is_empty() {
            return Err(CoreError::Agent("missing node name".into()));
        }
        if key.eq_ignore_ascii_case("local") {
            return Err(CoreError::Agent(
                "node \"local\" is the hub's own machine; use local tools or specify a remote node name".into(),
            ));
        }

        let (node_name, tx) = {
            let nodes = self.nodes.read().await;
            let found = nodes.get(key).or_else(|| {
                nodes.values().find(|n| {
                    n.info.name.eq_ignore_ascii_case(key)
                        || n.info.hostname.eq_ignore_ascii_case(key)
                })
            });
            match found {
                Some(n) => (n.info.name.clone(), n.out_tx.clone()),
                None => {
                    let online: Vec<&str> = nodes.values().map(|n| n.info.name.as_str()).collect();
                    let hint = if online.is_empty() {
                        "no remote nodes are currently connected (start one with `crossagents node run`)".into()
                    } else {
                        format!("online remote nodes: {}", online.join(", "))
                    };
                    return Err(CoreError::NotFound {
                        kind: "remote node",
                        id: format!("{key} ({hint})"),
                    });
                }
            }
        };

        let call_id = uuid::Uuid::now_v7().simple().to_string();
        let (reply_tx, reply_rx) = oneshot::channel();
        self.pending.write().await.insert(call_id.clone(), reply_tx);

        let send_res = tx.send(NodeStreamMsg::Call(NodeRpcCall {
            call_id: call_id.clone(),
            op,
        }));
        if send_res.is_err() {
            self.pending.write().await.remove(&call_id);
            return Err(CoreError::Agent(format!(
                "remote node {node_name:?} disconnected before receiving the command"
            )));
        }

        let reply = match tokio::time::timeout(timeout, reply_rx).await {
            Ok(Ok(reply)) => reply,
            Ok(Err(_)) => {
                self.pending.write().await.remove(&call_id);
                return Err(CoreError::Agent(format!(
                    "remote node {node_name:?} dropped the call"
                )));
            }
            Err(_) => {
                self.pending.write().await.remove(&call_id);
                return Err(CoreError::Agent(format!(
                    "remote node {node_name:?} did not answer within {}s",
                    timeout.as_secs()
                )));
            }
        };

        if !reply.ok {
            return Err(CoreError::Agent(reply.error.unwrap_or_else(|| {
                format!("remote node {node_name:?} returned an error")
            })));
        }

        let payload = reply.payload.unwrap_or(serde_json::Value::Null);
        serde_json::from_value(payload).map_err(|e| {
            CoreError::Agent(format!(
                "invalid response payload from remote node {node_name:?}: {e}"
            ))
        })
    }
}

/// Strips any embedded username/password from proxy URLs before persisting or returning remote
/// account metadata on the hub.
fn sanitize_proxy_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some((scheme, rest)) = trimmed.split_once("://")
        && let Some((_userinfo, host)) = rest.split_once('@')
    {
        return format!("{scheme}://{host}");
    }
    trimmed.to_owned()
}

fn sanitize_account_quota(
    mut q: AccountQuota,
    device_id: &str,
    observed_at: DateTime<Utc>,
) -> AccountQuota {
    if let Some(proxy) = q.account.proxy.take() {
        q.account.proxy = Some(sanitize_proxy_url(&proxy));
    }
    q.node = Some(device_id.to_owned());
    if q.observed_at.is_none() {
        q.observed_at = Some(observed_at);
    }
    q
}

fn snapshots_to_api(snapshots: &[PluginSnapshot]) -> Vec<NodePluginInfo> {
    snapshots
        .iter()
        .map(|p| NodePluginInfo {
            name: p.name.clone(),
            installed: p.installed,
            version: p.version.clone(),
            driver: p.driver.clone(),
            models: p.models.clone(),
            efforts: p.efforts.clone(),
            efforts_by_model: p.efforts_by_model.clone(),
        })
        .collect()
}

fn snapshot_to_plugin_info(
    p: PluginSnapshot,
    node_os: crossagents_core::DeviceOs,
    registry: Option<&PluginRegistry>,
    model_choice: Option<&ModelChoice>,
) -> PluginInfo {
    let config = registry
        .and_then(|r| r.config(&p.name))
        .or_else(|| crossagents_plugins::builtin::config(&p.name).cloned());
    let config = config.as_ref();
    let driver = p
        .driver
        .as_deref()
        .and_then(|d| DriverKind::from_str(d).ok())
        .unwrap_or(DriverKind::ACP_GENERIC);
    let capabilities = p.capabilities.unwrap_or(Capabilities {
        resume: true,
        interrupt: true,
        set_model: true,
        ..Capabilities::default()
    });
    let all_models = p.models;
    let shown = model_choice.and_then(|mc| mc.shown_for(&p.name, &all_models));
    let models = if p.installed {
        match model_choice {
            Some(mc) => mc.filter(&p.name, all_models.clone()),
            None => all_models.clone(),
        }
    } else {
        Vec::new()
    };
    PluginInfo {
        name: p.name,
        models,
        all_models,
        shown,
        models_pinned: false,
        driver,
        capabilities,
        efforts: p.efforts,
        efforts_by_model: p.efforts_by_model,
        cli: Some(CliInfo {
            installed: p.installed,
            probing: false,
            path: None,
            source: None,
            version: p.version,
            install_hint: None,
            docs: None,
            installed_via: None,
            install_command: None,
            upgrade_command: None,
            can_upgrade: false,
            installing: None,
            described_by: Some("remote-node".into()),
            min_version: None,
            below_minimum: false,
            verified: None,
            unverified: false,
            version_status: None,
            last_ok_at: None,
            last_protocol_fail_at: None,
            protocol_fail_message: None,
            last_good_version: None,
            self_checking: false,
            deprecation_notice: None,
        }),
        display_name: config.and_then(|c| c.display_name.clone()),
        icon: config.and_then(|c| c.icon.clone()),
        region: config.and_then(|c| c.region),
        default_model_family: config.and_then(|c| c.default_model_family.clone()),
        reasoning_mode: config.map(|c| c.reasoning_mode).unwrap_or_default(),
        bypass_only_reason: config
            .and_then(|c| c.bypass_only_reason_for(node_os))
            .map(str::to_owned),
        settings_control: config.and_then(|c| c.settings_control.clone()),
        trust: None,
    }
}

fn local_node_info(
    plugins: &PluginRegistry,
    started_at: DateTime<Utc>,
    version: &str,
) -> RemoteNodeInfo {
    let hostname = std::env::var(if cfg!(windows) {
        "COMPUTERNAME"
    } else {
        "HOSTNAME"
    })
    .ok()
    .map(|v| v.trim().to_owned())
    .filter(|v| !v.is_empty())
    .unwrap_or_else(|| "local".into());
    let default_cwd = std::env::current_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let shell = if cfg!(windows) {
        "powershell".to_owned()
    } else {
        std::env::var("SHELL")
            .ok()
            .and_then(|s| {
                std::path::Path::new(&s)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
            })
            .unwrap_or_else(|| "sh".to_owned())
    };
    let local_plugins: Vec<NodePluginInfo> = plugins
        .defaults()
        .into_iter()
        .map(|d| {
            let name = d.name().to_owned();
            let models = if d.installed() {
                d.models()
            } else {
                Vec::new()
            };
            let efforts = plugins
                .config(&name)
                .map(|c| c.efforts.clone())
                .unwrap_or_default();
            let efforts_by_model = models
                .iter()
                .filter_map(|m| d.model_efforts(m).map(|e| (m.clone(), e)))
                .collect();
            NodePluginInfo {
                name,
                installed: d.installed(),
                version: None,
                driver: Some(d.kind().as_str().to_owned()),
                models,
                efforts,
                efforts_by_model,
            }
        })
        .collect();
    RemoteNodeInfo {
        id: "local".into(),
        name: "local".into(),
        os: std::env::consts::OS.into(),
        arch: std::env::consts::ARCH.into(),
        hostname,
        shell,
        default_cwd,
        chats_dir: None,
        worktrees_dir: None,
        version: version.into(),
        connected_at: started_at,
        local: true,
        online: true,
        capabilities: vec![
            crossagents_node::CAPABILITY_ACCOUNTS.into(),
            crossagents_node::CAPABILITY_ACCOUNT_BINDING.into(),
            crossagents_node::CAPABILITY_PLUGIN_OPS.into(),
            crossagents_node::CAPABILITY_TERMINAL.into(),
            crossagents_node::CAPABILITY_WORKSPACES.into(),
        ],
        plugins: local_plugins,
        plugins_updated_at: Some(started_at),
        accounts_updated_at: None,
    }
}

#[cfg(test)]
mod snapshot_tests {
    use super::*;

    #[tokio::test]
    async fn revision_rejects_delayed_full_snapshots_and_resets_with_epoch() {
        let nodes = RemoteNodes::new();
        for (epoch, revision, name) in [
            ("old", 3, "current"),
            ("old", 2, "stale"),
            ("new", 1, "updated"),
        ] {
            let plugin =
                serde_json::from_value(serde_json::json!({"name":name,"installed":true})).unwrap();
            nodes
                .apply_snapshot(
                    "test",
                    NodeSnapshotUpload {
                        plugins: Some(vec![plugin]),
                        ..Default::default()
                    },
                    None,
                    Some((epoch.into(), revision)),
                )
                .await
                .unwrap();
            assert_eq!(
                nodes.plugin_snapshots("test").await[0].name,
                if epoch == "old" { "current" } else { "updated" }
            );
        }
    }

    #[tokio::test]
    async fn plugin_deltas_have_independent_watermarks() {
        let nodes = RemoteNodes::new();
        let now = Utc::now();
        for (name, t) in [("a", 2), ("b", 1), ("a", 0)] {
            let plugin = serde_json::from_value(
                serde_json::json!({"name":name,"installed":true,"models":[t.to_string()]}),
            )
            .unwrap();
            nodes
                .merge_snapshot(
                    "test",
                    NodeSnapshotUpload {
                        observed_at: Some(now + chrono::Duration::seconds(t)),
                        plugins: Some(vec![plugin]),
                        ..Default::default()
                    },
                    Some(name),
                )
                .await
                .unwrap();
        }
        let list = nodes.plugin_snapshots("test").await;
        assert_eq!(list.len(), 2);
        assert!(list.iter().any(|p| p.name == "a" && p.models == ["2"]));
        assert!(list.iter().any(|p| p.name == "b" && p.models == ["1"]));
    }

    #[tokio::test]
    async fn stale_upload_cannot_resurrect_removed_models() {
        let nodes = RemoteNodes::new();
        for (version, age) in [("new", 0), ("stale", 60)] {
            let plugin = NodePluginInfo {
                name: "demo".into(),
                installed: true,
                version: None,
                driver: None,
                models: vec![version.into()],
                efforts: vec![],
                efforts_by_model: Default::default(),
            };
            nodes
                .record_snapshot(
                    "test",
                    NodeSnapshotUpload {
                        observed_at: Some(Utc::now() - chrono::Duration::seconds(age)),
                        plugins: Some(vec![plugin]),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
        }
        assert_eq!(nodes.plugin_snapshots("test").await[0].models, ["new"]);
        nodes
            .record_snapshot(
                "test",
                NodeSnapshotUpload {
                    plugins: Some(vec![]),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(nodes.plugin_snapshots("test").await.is_empty());
    }
}
