//! `crossagents node`: run a lightweight cross-platform execution node (Windows/macOS/Linux)
//! connected to a hub, or inspect and control connected remote nodes from the command line.

use std::collections::HashMap;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use async_trait::async_trait;
use chrono::Utc;
use clap::Subcommand;
use crossagents_api_types::{
    CliInstallAccepted, EgressCandidatesResponse, ListNodesResponse, ListTerminalsResponse,
    NodeChatWorktreeResponse, NodeCheckSpec, NodeEditFileRequest, NodeEditFileResponse,
    NodeExecRequest, NodeExecResponse, NodeFileEntry, NodeListFilesRequest, NodeListFilesResponse,
    NodePluginInfo, NodeReadFileRequest, NodeReadFileResponse, NodeRpcCall, NodeRpcOp,
    NodeRpcReply, NodeRunChecksConfig, NodeSearchFilesRequest, NodeSearchFilesResponse,
    NodeSearchMatch, NodeSnapshotUpload, NodeTerminalAttachResponse, NodeWorkspaceOp,
    NodeWorkspaceSynced, NodeWriteFileRequest, NodeWriteFileResponse, TerminalFrame,
    TerminalInputResponse,
};
use crossagents_core::process::NoWindow;
use crossagents_core::{CoreError, Driver, EventBus, SessionSpec, Store};
use crossagents_hub::accounts::Accounts;
use crossagents_hub::cli_runs::CliRuns;
use crossagents_hub::install::{Action as InstallAction, Installer, JobSpec};
use crossagents_hub::self_check::SelfCheck;
use crossagents_hub::terminal::Terminals;
use crossagents_hub::{HubConfig, Paths};
use crossagents_node::{
    CAPABILITY_ACCOUNT_BINDING, CAPABILITY_ACCOUNTS, CAPABILITY_PLUGIN_OPS, CAPABILITY_TERMINAL,
    CAPABILITY_WORKSPACES, DriverSource, NodeService, PluginSnapshot, RegisterInfo, SpecPreparer,
    Transport, TransportError, TransportServer,
};
use crossagents_orchestrator::workspace::{GitWorkspaces, Synced, WorkspaceProvider};
use crossagents_plugins::{PluginRegistry, VendorContext, VendorRegistry};
use crossagents_store_sqlite::SqliteStore;
use futures::StreamExt;
use tokio::process::Command;
use tokio::sync::{Mutex, broadcast, mpsc, watch};

use super::Context;
use crate::output::{print_json, print_table};

const MAX_OUTPUT_BYTES: usize = 256 * 1024;
const MAX_READ_BYTES: usize = 256 * 1024;
const MAX_SEARCH_FILE_BYTES: u64 = 1024 * 1024;
const BACKOFF_SECS: &[u64] = &[1, 2, 5, 10, 30];

#[derive(Debug, Subcommand)]
pub enum NodeCommand {
    /// Connect this machine to a CrossAgents hub as a remote execution node.
    Run {
        /// Hub base URL (e.g. `http://127.0.0.1:8321` over SSH/iroh tunnel, or a LAN URL).
        #[arg(long, env = "CROSSAGENTS_HUB_URL")]
        hub: String,
        /// Node device token (`crossagents device add <name> --kind node`).
        #[arg(long, env = "CROSSAGENTS_NODE_TOKEN")]
        token: String,
        /// Default working directory for relative paths and commands (defaults to current dir).
        #[arg(long)]
        cwd: Option<PathBuf>,
    },
    /// List online nodes connected to the hub.
    List,
    /// Run a shell command on a connected remote node.
    Exec {
        /// Remote node name, id, or hostname.
        node: String,
        /// Working directory on the remote node.
        #[arg(long)]
        cwd: Option<String>,
        /// Timeout in seconds (1-120, default 60).
        #[arg(long)]
        timeout: Option<u64>,
        /// Command to run on the remote node.
        #[arg(required = true, num_args = 1.., trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
    /// Read a UTF-8 file on a connected remote node.
    Read {
        node: String,
        path: String,
        #[arg(long)]
        start: Option<u32>,
        #[arg(long)]
        end: Option<u32>,
    },
    /// Write a UTF-8 file on a connected remote node (reads stdin if `--content` is omitted).
    Write {
        node: String,
        path: String,
        #[arg(long)]
        content: Option<String>,
        #[arg(long, default_value_t = true)]
        create_dirs: bool,
    },
    /// Find and replace exact text in a file on a connected remote node.
    Edit {
        node: String,
        path: String,
        #[arg(long)]
        target: String,
        #[arg(long)]
        replacement: String,
        #[arg(long, default_value_t = false)]
        all: bool,
    },
    /// List files in a directory on a connected remote node.
    Ls {
        node: String,
        #[arg(default_value = "")]
        path: String,
        #[arg(long)]
        max: Option<u32>,
    },
    /// Search for text in files on a connected remote node.
    Search {
        node: String,
        pattern: String,
        #[arg(default_value = "")]
        path: String,
        #[arg(long)]
        max: Option<u32>,
    },
}

pub async fn run(ctx: &Context, cmd: NodeCommand) -> Result<()> {
    match cmd {
        NodeCommand::Run { hub, token, cwd } => run_daemon(&hub, &token, cwd).await,
        NodeCommand::List => {
            let client = ctx.client()?;
            let list: ListNodesResponse = client.get("/v1/nodes").await?;
            if ctx.json {
                return print_json(&list);
            }
            let rows: Vec<Vec<String>> = list
                .nodes
                .iter()
                .map(|n| {
                    let plugins: Vec<&str> = n
                        .plugins
                        .iter()
                        .filter(|p| p.installed)
                        .map(|p| p.name.as_str())
                        .collect();
                    vec![
                        n.name.clone(),
                        if n.local {
                            "local".into()
                        } else if n.online {
                            "online".into()
                        } else {
                            "offline".into()
                        },
                        format!("{}/{}", n.os, n.arch),
                        if plugins.is_empty() {
                            "-".into()
                        } else {
                            plugins.join(",")
                        },
                        n.hostname.clone(),
                        n.default_cwd.clone(),
                    ]
                })
                .collect();
            print_table(
                &["NAME", "STATE", "PLATFORM", "PLUGINS", "HOST", "CWD"],
                &rows,
            );
            Ok(())
        }
        NodeCommand::Exec {
            node,
            cwd,
            timeout,
            command,
        } => {
            let client = ctx.client()?;
            let req = NodeExecRequest {
                command: command.join(" "),
                cwd,
                timeout_secs: timeout,
            };
            let resp: NodeExecResponse = client
                .post(&format!("/v1/nodes/{node}/exec"), &req)
                .await?;
            if ctx.json {
                return print_json(&resp);
            }
            if !resp.stdout.is_empty() {
                print!("{}", resp.stdout);
            }
            if !resp.stderr.is_empty() {
                eprint!("{}", resp.stderr);
            }
            if resp.timed_out {
                bail!("remote command timed out after {}ms", resp.duration_ms);
            }
            if let Some(code) = resp.exit_code
                && code != 0
            {
                bail!("remote command exited with status {code}");
            }
            Ok(())
        }
        NodeCommand::Read {
            node,
            path,
            start,
            end,
        } => {
            let client = ctx.client()?;
            let req = NodeReadFileRequest {
                path,
                start_line: start,
                end_line: end,
            };
            let resp: NodeReadFileResponse = client
                .post(&format!("/v1/nodes/{node}/files/read"), &req)
                .await?;
            if ctx.json {
                return print_json(&resp);
            }
            print!("{}", resp.content);
            Ok(())
        }
        NodeCommand::Write {
            node,
            path,
            content,
            create_dirs,
        } => {
            let client = ctx.client()?;
            let content = match content {
                Some(c) => c,
                None => {
                    let mut buf = String::new();
                    std::io::stdin()
                        .read_to_string(&mut buf)
                        .context("cannot read file content from stdin")?;
                    buf
                }
            };
            let req = NodeWriteFileRequest {
                path,
                content,
                create_dirs: Some(create_dirs),
            };
            let resp: NodeWriteFileResponse = client
                .post(&format!("/v1/nodes/{node}/files/write"), &req)
                .await?;
            if ctx.json {
                return print_json(&resp);
            }
            println!("wrote {} bytes to {}", resp.bytes, resp.path);
            Ok(())
        }
        NodeCommand::Edit {
            node,
            path,
            target,
            replacement,
            all,
        } => {
            let client = ctx.client()?;
            let req = NodeEditFileRequest {
                path,
                target,
                replacement,
                replace_all: Some(all),
            };
            let resp: NodeEditFileResponse = client
                .post(&format!("/v1/nodes/{node}/files/edit"), &req)
                .await?;
            if ctx.json {
                return print_json(&resp);
            }
            println!(
                "replaced {} occurrence(s) in {}",
                resp.replacements, resp.path
            );
            Ok(())
        }
        NodeCommand::Ls { node, path, max } => {
            let client = ctx.client()?;
            let req = NodeListFilesRequest {
                path,
                max_entries: max,
            };
            let resp: NodeListFilesResponse = client
                .post(&format!("/v1/nodes/{node}/files/list"), &req)
                .await?;
            if ctx.json {
                return print_json(&resp);
            }
            let rows: Vec<Vec<String>> = resp
                .entries
                .iter()
                .map(|e| {
                    vec![
                        if e.is_dir { "dir".into() } else { "file".into() },
                        e.size.to_string(),
                        e.name.clone(),
                    ]
                })
                .collect();
            print_table(&["TYPE", "SIZE", "NAME"], &rows);
            Ok(())
        }
        NodeCommand::Search {
            node,
            pattern,
            path,
            max,
        } => {
            let client = ctx.client()?;
            let req = NodeSearchFilesRequest {
                path,
                pattern,
                max_matches: max,
            };
            let resp: NodeSearchFilesResponse = client
                .post(&format!("/v1/nodes/{node}/files/search"), &req)
                .await?;
            if ctx.json {
                return print_json(&resp);
            }
            for m in &resp.matches {
                println!("{}:{}: {}", m.path, m.line, m.text);
            }
            Ok(())
        }
    }
}

struct LocalRegistrySource(Arc<PluginRegistry>);

impl DriverSource for LocalRegistrySource {
    fn driver(&self, plugin: &str, driver: Option<&str>) -> Result<Arc<dyn Driver>, CoreError> {
        self.0.local_driver(plugin, driver)
    }
}

/// Shared execution-node runtime context backed by the machine's local store, accounts,
/// plugins, terminals, and git workspace provider.
struct NodeRuntime {
    epoch:String,
    revision:std::sync::atomic::AtomicU64,
    default_cwd: PathBuf,
    paths: Paths,
    plugins: Arc<PluginRegistry>,
    accounts: Arc<Accounts>,
    bus: Arc<EventBus>,
    terminals: Arc<Terminals>,
    terminal_streams: Arc<Mutex<HashMap<(String, String), tokio::task::JoinHandle<()>>>>,
    installer: Arc<Installer>,
    self_check: Arc<SelfCheck>,
    cli_runs: Arc<CliRuns>,
    http: reqwest::Client,
    hub_base: String,
    token: String,
}

/// Enforces local account binding, version gates, egress proxy policy, and exit fingerprint checks
/// directly on the execution node right before launching any driver session (`Open`, `Resume`,
/// `Adopt`, `Fork`). Never falls back silently when an explicit account binding or mandatory proxy
/// cannot be satisfied.
struct NodeSpecPreparer {
    plugins: Arc<PluginRegistry>,
    accounts: Arc<Accounts>,
}

#[async_trait]
impl SpecPreparer for NodeSpecPreparer {
    async fn validate_model(
        &self,
        agent: &crossagents_core::Agent,
        model: &str,
        effort: Option<&str>,
    ) -> Result<(), CoreError> {
        let models=self.accounts.models_for_agent(agent).await?;
        let catalog=crossagents_hub::models::ModelCatalog{agent,login:models.as_deref(),pinned:self.plugins.models_pinned(&agent.plugin)};
        let driver=self.plugins.driver(&agent.plugin,agent.driver.as_deref()).ok();
        if let Some(levels)=catalog.levels(model,driver.as_ref().map(|d|d.driver.as_ref()))?
            && let Some(target) = effort.filter(|e| !e.is_empty())
            && !levels.iter().any(|e| e.eq_ignore_ascii_case(target))
        {
            return Err(CoreError::Unsupported(format!(
                "model {model} does not support effort {target}"
            )));
        }
        Ok(())
    }

    async fn prepare(&self, spec: &mut SessionSpec) -> Result<(), CoreError> {
        let agent = &spec.agent;
        // 1. Validate explicit account binding on this machine before spawning.
        if let Some(account_id) = agent
            .config
            .get("account")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            self.accounts.check_binding(&agent.plugin, account_id).await?;
        }
        // 2. Resolve local account home, site, proxy, and egress policy.
        let agent_env = self.accounts.agent_env(agent).await?;
        // 3. Enforce CLI version floor on this execution machine.
        crossagents_hub::version_gate::check(agent, &self.plugins).await?;
        // 4. Enforce egress policy (refuse direct connection when ProxyOnly and no proxy is set).
        if crossagents_drivers::process::effective_proxy_url(&agent_env).is_none() {
            let policy = crossagents_core::EgressPolicy::from_env(&agent_env).unwrap_or_else(|| {
                self.plugins
                    .config(&agent.plugin)
                    .and_then(|c| c.default_egress)
                    .unwrap_or_else(|| self.accounts.default_egress_for(&agent.plugin))
            });
            crossagents_drivers::process::check_proxy(&agent_env, None, policy).await?;
        }
        // 5. Enforce account egress fingerprint / country-change guard.
        self.accounts.check_fingerprint(agent, &agent_env).await?;

        // Merge resolved local account environment into `spec.env` (preserving any keys already
        // injected by `rewrite_remote_spec` such as enriched PATH).
        for (k, v) in agent_env {
            if let Some(existing) = spec.env.iter_mut().find(|(ek, _)| ek.eq_ignore_ascii_case(&k))
            {
                existing.1 = v;
            } else {
                spec.env.push((k, v));
            }
        }
        Ok(())
    }
}

fn node_capabilities() -> Vec<String> {
    vec![
        CAPABILITY_ACCOUNTS.into(),
        crossagents_node::CAPABILITY_ATTACHMENTS.into(),
        CAPABILITY_ACCOUNT_BINDING.into(),
        CAPABILITY_PLUGIN_OPS.into(),
        CAPABILITY_TERMINAL.into(),
        CAPABILITY_WORKSPACES.into(),
    ]
}

fn snapshots_to_node_plugins(snapshots: &[PluginSnapshot]) -> Vec<NodePluginInfo> {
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

struct ChannelTransportServer {
    accepted: Mutex<mpsc::UnboundedReceiver<Arc<dyn Transport>>>,
}

#[async_trait]
impl TransportServer for ChannelTransportServer {
    async fn accept(&self) -> Option<Arc<dyn Transport>> {
        self.accepted.lock().await.recv().await
    }
}

struct HttpClientTransport {
    out_tx: mpsc::UnboundedSender<String>,
    in_rx: Mutex<mpsc::UnboundedReceiver<String>>,
    closed: watch::Receiver<bool>,
}

#[async_trait]
impl Transport for HttpClientTransport {
    async fn send_line(&self, line: String) -> Result<(), TransportError> {
        if *self.closed.borrow() {
            return Err(TransportError("node connection closed".into()));
        }
        self.out_tx
            .send(line)
            .map_err(|_| TransportError("node writer closed".into()))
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

async fn collect_plugin_snapshots(
    registry: &PluginRegistry,
    accounts: Option<&Accounts>,
    only_plugin: Option<&str>,
) -> Vec<PluginSnapshot> {
    let drivers: Vec<Arc<dyn Driver>> = match only_plugin {
        Some(name) => registry.get(name).into_iter().collect(),
        None => registry.defaults(),
    };
    let mut handles = Vec::with_capacity(drivers.len());
    for d in &drivers {
        let d = d.clone();
        handles.push(tokio::spawn(async move {
            d.refresh_cli();
            let _ = tokio::time::timeout(Duration::from_secs(6), d.probe_cli()).await;
        }));
    }
    for h in handles {
        let _ = h.await;
    }

    let mut snapshots = Vec::with_capacity(drivers.len());
    for d in drivers {
        let name = d.name().to_owned();
        let status = d.cli_status().await;
        let version = status
            .as_ref()
            .and_then(|s| s.located.as_ref())
            .and_then(|l| l.version.clone());
        let installed = d.installed();
        let models = if installed {
            match accounts {
                Some(accts) => crossagents_hub::models::available(registry, accts, &name).await,
                None => d.models(),
            }
        } else {
            Vec::new()
        };
        let efforts = registry
            .config(&name)
            .map(|c| c.efforts.clone())
            .unwrap_or_default();
        let efforts_by_model =
            crossagents_hub::models::efforts_for(d.as_ref(), accounts, &models).await;
        snapshots.push(PluginSnapshot {
            name,
            installed,
            version,
            driver: Some(d.kind().as_str().to_owned()),
            models,
            efforts,
            efforts_by_model,
            capabilities: Some(d.capabilities()),
        });
    }
    snapshots
}

/// On Unix (macOS/Linux), resolves a complete `PATH` combining the current environment, the
/// user's login/interactive shell `PATH`, and common CLI installation directories so Homebrew,
/// nvm, fnm, volta, bun, and npm-global binaries are found even when launched from a GUI app.
#[cfg(unix)]
async fn resolve_unix_path() -> Option<String> {
    const START: &str = "__CA_PATH_START__";
    const END: &str = "__CA_PATH_END__";
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".into());
    let script = format!("printf '\\n{START}%s{END}\\n' \"$PATH\"");
    let mut shell_path: Option<String> = None;
    for flag in ["-lic", "-lc"] {
        let mut cmd = Command::new(&shell);
        cmd.args([flag, &script])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        if let Ok(Ok(out)) = tokio::time::timeout(Duration::from_secs(3), cmd.output()).await
            && out.status.success()
        {
            let text = String::from_utf8_lossy(&out.stdout);
            if let Some(after) = text.split(START).nth(1)
                && let Some(raw) = after.split(END).next()
            {
                let trimmed = raw.trim();
                if !trimmed.is_empty() {
                    shell_path = Some(trimmed.to_owned());
                    break;
                }
            }
        }
    }

    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut push_dir = |p: PathBuf| {
        if !p.as_os_str().is_empty() && !dirs.iter().any(|existing| existing == &p) {
            dirs.push(p);
        }
    };
    if let Some(current) = std::env::var_os("PATH") {
        for p in std::env::split_paths(&current) {
            push_dir(p);
        }
    }
    if let Some(raw) = shell_path {
        for p in std::env::split_paths(&raw) {
            push_dir(p);
        }
    }
    for fixed in [
        "/opt/homebrew/bin",
        "/opt/homebrew/sbin",
        "/usr/local/bin",
        "/usr/local/sbin",
    ] {
        let p = PathBuf::from(fixed);
        if p.is_dir() {
            push_dir(p);
        }
    }
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        for rel in [
            ".local/bin",
            ".cargo/bin",
            ".volta/bin",
            ".bun/bin",
            ".npm-global/bin",
            ".pnpm",
            "Library/pnpm",
            ".asdf/shims",
            ".mise/shims",
            ".opencode/bin",
        ] {
            let p = home.join(rel);
            if p.is_dir() {
                push_dir(p);
            }
        }
        for (root, suffix) in [
            (home.join(".nvm/versions/node"), "bin"),
            (home.join(".fnm/node-versions"), "installation/bin"),
        ] {
            if let Ok(entries) = std::fs::read_dir(&root) {
                let mut versions: Vec<PathBuf> = entries
                    .flatten()
                    .map(|e| e.path().join(suffix))
                    .filter(|p| p.is_dir())
                    .collect();
                versions.sort();
                versions.reverse();
                for p in versions {
                    push_dir(p);
                }
            }
        }
    }
    std::env::join_paths(dirs)
        .ok()
        .and_then(|os| os.into_string().ok())
        .filter(|s| !s.is_empty())
}

#[cfg(not(unix))]
async fn resolve_unix_path() -> Option<String> {
    None
}

fn rewrite_remote_spec(
    spec: &mut SessionSpec,
    hub_base: &str,
    default_cwd: &Path,
    extra_path: Option<&str>,
) {
    // Rewrite the hub's collaboration MCP entry so the agent on this node launches THIS machine's
    // `crossagents mcp` binary pointing at the node's reachable hub URL.
    if let Ok(exe) = std::env::current_exe() {
        for mcp in &mut spec.mcp_servers {
            if mcp.name == "crossagents" {
                mcp.command = exe.clone();
                mcp.args = vec!["mcp".into()];
                mcp.env
                    .insert("CROSSAGENTS_URL".into(), hub_base.to_owned());
            }
        }
    }
    // Ensure standalone chat directories (under `.crossagents/chats/`) exist on this machine.
    let cwd_str = spec.agent.cwd.to_string_lossy();
    if cwd_str.trim().is_empty() || cwd_str.trim() == "." {
        spec.agent.cwd = default_cwd.to_path_buf();
    } else if !spec.agent.cwd.exists() {
        let norm = cwd_str.replace('\\', "/");
        if norm.contains("/.crossagents/chats/") {
            let _ = std::fs::create_dir_all(&spec.agent.cwd);
        }
    }
    if let Some(path) = extra_path
        && !spec.env.iter().any(|(k, _)| k.eq_ignore_ascii_case("PATH"))
    {
        spec.env.push(("PATH".into(), path.to_owned()));
    }
}

/// Runs the outbound node daemon loop with automatic reconnect until Ctrl+C or token revocation.
async fn run_daemon(hub: &str, token: &str, cwd: Option<PathBuf>) -> Result<()> {
    let base = hub.trim().trim_end_matches('/').to_owned();
    if base.is_empty() {
        bail!("--hub URL cannot be empty");
    }
    let default_cwd = match cwd {
        Some(dir) => dir,
        None => std::env::current_dir().context("cannot determine current directory")?,
    };
    let paths = Paths::from_env()?;
    let _ = std::fs::create_dir_all(&paths.home);
    let hub_cfg =
        HubConfig::load(paths.clone()).unwrap_or_else(|_| HubConfig::new(paths.clone(), 0));

    // Open this machine's local SQLite store so the node and any local hub share one single
    // writable account metadata source (protected by SQLite WAL + per-home OS credential locks).
    let store = Arc::new(
        SqliteStore::open(&paths.db())
            .await
            .with_context(|| format!("cannot open local node store {}", paths.db().display()))?,
    );
    let bus = Arc::new(EventBus::new(store.clone() as Arc<dyn Store>));

    let plugin_trust = crossagents_hub::plugin_trust::PluginTrust::load(
        paths.home.clone(),
        hub_cfg.plugins.clone(),
    );
    let (trusted_dir_plugins, warnings) = plugin_trust.scan();
    for w in warnings {
        eprintln!("warning: skipping plugin: {w}");
    }
    let plugins = Arc::new(PluginRegistry::from_sources(
        &hub_cfg.plugins,
        &trusted_dir_plugins,
    ));

    let login_helper = |vendor: &str| -> Option<Vec<String>> {
        let exe = std::env::current_exe()
            .ok()
            .map(|exe| exe.display().to_string())?;
        Some(vec![
            exe,
            "vendor-login".to_owned(),
            "--vendor".to_owned(),
            vendor.to_owned(),
        ])
    };
    let mut vendor_overrides = std::collections::BTreeMap::new();
    if let Some(url) = &hub_cfg.codex_usage_url {
        vendor_overrides.insert("codex.usage_url".to_owned(), url.clone());
    }
    let vendor_ctx = VendorContext {
        plugins: &plugins,
        login_helper: &login_helper,
        overrides: vendor_overrides,
    };
    let accounts = Arc::new(
        Accounts::new(
            bus.clone(),
            VendorRegistry::builtin().account_providers(&vendor_ctx),
            paths.accounts(),
        )
        .with_egress(
            hub_cfg.egress_default,
            hub_cfg.egress_by_provider.clone(),
            hub_cfg.egress_by_account.clone(),
        )
        .with_fingerprint(
            hub_cfg.egress_echo_url.clone(),
            hub_cfg.egress_history_days,
            hub_cfg.egress_block_country_change,
        ),
    );
    crossagents_hub::plugin_trust::sync_external_accounts(&plugins, &accounts);
    if let Err(err) = accounts.detect_defaults().await {
        eprintln!("warning: detecting local CLI logins failed: {err}");
    }

    eprintln!("probing local CLI plugins and accounts on this machine...");
    // Kick off initial account model reads so the initial catalog has real account-probed models.
    if let Ok(list) = store.list_accounts().await {
        let warm = list.into_iter().map(|acc| {
            let accounts = accounts.clone();
            tokio::spawn(async move {
                let _ = tokio::time::timeout(Duration::from_secs(6), accounts.models(&acc.id)).await;
            })
        });
        for h in warm {
            let _ = h.await;
        }
    }
    let snapshots = collect_plugin_snapshots(&plugins, Some(&accounts), None).await;
    let ready: Vec<String> = snapshots
        .iter()
        .filter(|p| p.installed)
        .map(|p| format!("{} ({} models)", p.name, p.models.len()))
        .collect();
    if ready.is_empty() {
        eprintln!("no local agent CLIs detected (file/exec/terminal/workspace tools still available)");
    } else {
        eprintln!("ready local CLIs: {}", ready.join(", "));
    }

    let extra_path = resolve_unix_path().await;
    let hostname = node_hostname();
    let shell = default_shell();
    let chats_dir = paths.home.join("chats");
    let worktrees_dir = paths.home.join("worktrees");
    let _ = std::fs::create_dir_all(&chats_dir);
    let _ = std::fs::create_dir_all(&worktrees_dir);

    let terminals = Terminals::new(hub_cfg.terminal_shell.clone(), hub_cfg.terminal_idle);
    let installer = Arc::new(Installer::new());
    let self_check = Arc::new(SelfCheck::new());
    let cli_runs = Arc::new(CliRuns::load(paths.cli_runs()));

    let http = reqwest::Client::builder()
        .no_proxy()
        .build()
        .context("cannot build HTTP client")?;

    let mut register = RegisterInfo::local();
    let node_rt = Arc::new(NodeRuntime {
        epoch:register.epoch.clone(),
        revision:Default::default(),
        default_cwd: default_cwd.clone(),
        paths: paths.clone(),
        plugins: plugins.clone(),
        accounts: accounts.clone(),
        bus: bus.clone(),
        terminals: terminals.clone(),
        terminal_streams: Arc::new(Mutex::new(HashMap::new())),
        installer,
        self_check,
        cli_runs,
        http: http.clone(),
        hub_base: base.clone(),
        token: token.to_owned(),
    });

    register.hostname = hostname.clone();
    register.capabilities = node_capabilities();
    register.plugins = snapshots;

    let (accept_tx, accepted_rx) = mpsc::unbounded_channel::<Arc<dyn Transport>>();
    let server = Arc::new(ChannelTransportServer {
        accepted: Mutex::new(accepted_rx),
    });
    let rewriter_base = base.clone();
    let rewriter_cwd = default_cwd.clone();
    let rewriter_path = extra_path.clone();
    let preparer = Arc::new(NodeSpecPreparer {
        plugins: plugins.clone(),
        accounts: accounts.clone(),
    });
    let service = NodeService::new(Arc::new(LocalRegistrySource(plugins)))
        .with_register(register)
        .with_spec_rewriter(Arc::new(move |spec| {
            rewrite_remote_spec(spec, &rewriter_base, &rewriter_cwd, rewriter_path.as_deref());
        }))
        .with_spec_preparer(preparer);
    let service_task = tokio::spawn(service.run(server));

    let mut attempt = 0usize;

    loop {
        let cwd_str = default_cwd.to_string_lossy();
        let chats_str = chats_dir.to_string_lossy();
        let worktrees_str = worktrees_dir.to_string_lossy();
        let query = encode_query(&[
            ("os", std::env::consts::OS),
            ("arch", std::env::consts::ARCH),
            ("hostname", hostname.as_str()),
            ("shell", shell.as_str()),
            ("cwd", cwd_str.as_ref()),
            ("chats_dir", chats_str.as_ref()),
            ("worktrees_dir", worktrees_str.as_ref()),
            ("version", env!("CARGO_PKG_VERSION")),
        ]);
        let resp = http
            .get(format!("{base}/v1/node/stream?{query}"))
            .bearer_auth(token)
            .header("x-crossagents-client-os", std::env::consts::OS)
            .send()
            .await;

        match resp {
            Ok(r) if r.status().is_success() => {
                attempt = 0;
                eprintln!(
                    "node connected to {base} ({}/{}, shell={shell}, cwd={})",
                    std::env::consts::OS,
                    std::env::consts::ARCH,
                    default_cwd.display()
                );

                // Wire this SSE connection into the persistent `NodeService`.
                let (frame_in_tx, frame_in_rx) = mpsc::unbounded_channel::<String>();
                let (frame_out_tx, mut frame_out_rx) = mpsc::unbounded_channel::<String>();
                let (close_tx, close_rx) = watch::channel(false);
                let transport: Arc<dyn Transport> = Arc::new(HttpClientTransport {
                    out_tx: frame_out_tx,
                    in_rx: Mutex::new(frame_in_rx),
                    closed: close_rx.clone(),
                });
                let _ = accept_tx.send(transport);

                // Periodic sanitized plugin + account/quota snapshot uploader.
                let snap_rt = node_rt.clone();
                let mut snap_closed = close_rx.clone();
                let snap_task = tokio::spawn(async move {
                    // Initial push right after connecting (gives `Register` a brief moment).
                    tokio::time::sleep(Duration::from_millis(400)).await;
                    push_node_snapshot(&snap_rt).await;
                    let mut interval = tokio::time::interval(Duration::from_secs(60));
                    interval.tick().await; // consume immediate tick
                    loop {
                        if *snap_closed.borrow() {
                            break;
                        }
                        let should_push = tokio::select! {
                            res = snap_closed.changed() => {
                                if res.is_err() || *snap_closed.borrow() {
                                    break;
                                }
                                false
                            }
                            _ = interval.tick() => true,
                        };
                        if should_push {
                            push_node_snapshot(&snap_rt).await;
                        }
                    }
                });

                // Ordered HTTP writer: drains queued JSON-line frames into one POST batch per RTT.
                let writer_http = http.clone();
                let writer_url = format!("{base}/v1/node/frames");
                let writer_token = token.to_owned();
                let writer_close = close_tx.clone();
                let mut writer_closed = close_rx;
                let writer_task = tokio::spawn(async move {
                    loop {
                        let first = tokio::select! {
                            _ = writer_closed.wait_for(|c| *c) => break,
                            line = frame_out_rx.recv() => match line {
                                Some(l) => l,
                                None => break,
                            }
                        };
                        let mut batch = first;
                        if !batch.ends_with('\n') {
                            batch.push('\n');
                        }
                        while batch.len() < 128 * 1024 {
                            match frame_out_rx.try_recv() {
                                Ok(next) => {
                                    batch.push_str(&next);
                                    if !batch.ends_with('\n') {
                                        batch.push('\n');
                                    }
                                }
                                Err(_) => break,
                            }
                        }
                        match writer_http
                            .post(&writer_url)
                            .bearer_auth(&writer_token)
                            .header("content-type", "text/plain; charset=utf-8")
                            .body(batch)
                            .send()
                            .await
                        {
                            Ok(resp) if resp.status().is_success() => {}
                            Ok(resp) => {
                                eprintln!("node frame post failed with {}", resp.status());
                                let _ = writer_close.send(true);
                                break;
                            }
                            Err(err) => {
                                eprintln!("node frame post error: {err}");
                                let _ = writer_close.send(true);
                                break;
                            }
                        }
                    }
                });

                let mut stream = r.bytes_stream();
                let mut buf = String::new();
                let mut current_event = String::new();
                loop {
                    tokio::select! {
                        _ = tokio::signal::ctrl_c() => {
                            let _ = close_tx.send(true);
                            snap_task.abort();
                            writer_task.abort();
                            service_task.abort();
                            node_rt.terminals.stop_all();
                            eprintln!("node shutting down");
                            return Ok(());
                        }
                        chunk = stream.next() => {
                            let Some(chunk) = chunk else { break };
                            let Ok(bytes) = chunk else { break };
                            buf.push_str(&String::from_utf8_lossy(&bytes));
                            while let Some(pos) = buf.find('\n') {
                                let line = buf[..pos].trim_end_matches('\r').to_owned();
                                buf.drain(..=pos);
                                if line.is_empty() {
                                    current_event.clear();
                                    continue;
                                }
                                if let Some(ev) = line.strip_prefix("event:") {
                                    current_event = ev.trim().to_owned();
                                    continue;
                                }
                                if let Some(data) = line.strip_prefix("data:") {
                                    let raw = data.trim().to_owned();
                                    if current_event == "call" {
                                        let rt = node_rt.clone();
                                        tokio::spawn(async move {
                                            handle_call(rt, raw).await;
                                        });
                                    } else if current_event == "frame" {
                                        let _ = frame_in_tx.send(raw);
                                    }
                                }
                            }
                        }
                    }
                }
                let _ = close_tx.send(true);
                snap_task.abort();
                writer_task.abort();
                eprintln!("disconnected from hub; reconnecting...");
            }
            Ok(r) if r.status().as_u16() == 401 || r.status().as_u16() == 403 => {
                service_task.abort();
                node_rt.terminals.stop_all();
                let status = r.status();
                let body = r.text().await.unwrap_or_default();
                bail!("hub rejected node token ({status}): {body}");
            }
            Ok(r) => {
                eprintln!("hub returned {}; retrying...", r.status());
            }
            Err(err) => {
                eprintln!("cannot reach hub {base}: {err}; retrying...");
            }
        }

        let wait = BACKOFF_SECS[attempt.min(BACKOFF_SECS.len() - 1)];
        attempt += 1;
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                service_task.abort();
                node_rt.terminals.stop_all();
                return Ok(());
            }
            _ = tokio::time::sleep(Duration::from_secs(wait)) => {}
        }
    }
}

async fn push_node_snapshot(rt: &NodeRuntime) {
    let revision=rt.revision.fetch_add(1,std::sync::atomic::Ordering::Relaxed)+1;
    let observed_at = Utc::now();
    let accounts = rt.accounts.quota_snapshots().await.ok();
    let snapshots = collect_plugin_snapshots(&rt.plugins, Some(&rt.accounts), None).await;
    let plugins = snapshots_to_node_plugins(&snapshots);
    let upload = NodeSnapshotUpload {
        capabilities: Some(node_capabilities()),
        plugins: Some(plugins),
        accounts,
        observed_at: Some(observed_at),
    };
    let url = format!("{}/v1/node/snapshot", rt.hub_base);
    if let Err(err) = rt
        .http
        .post(url)
        .bearer_auth(&rt.token)
        .header("x-node-epoch",&rt.epoch)
        .header("x-node-revision",revision)
        .json(&upload)
        .send()
        .await
    {
        eprintln!("warning: failed to upload node snapshot: {err}");
    }
}

async fn handle_call(rt: Arc<NodeRuntime>, raw: String) {
    let call: NodeRpcCall = match serde_json::from_str(&raw) {
        Ok(c) => c,
        Err(err) => {
            eprintln!("ignoring malformed node call: {err}");
            return;
        }
    };
    let reply = execute_op_with_runtime(&rt, call.op).await;
    let url = format!("{}/v1/node/results/{}", rt.hub_base, call.call_id);
    if let Err(err) = rt
        .http
        .post(url)
        .bearer_auth(&rt.token)
        .json(&reply)
        .send()
        .await
    {
        eprintln!("failed to post result for {}: {err}", call.call_id);
    }
}

/// Executes one remote node operation locally on this machine (stateless subset for tests).
pub async fn execute_op(default_cwd: &Path, op: NodeRpcOp) -> NodeRpcReply {
    match op {
        NodeRpcOp::Exec(req) => to_reply(exec_local(default_cwd, req).await),
        NodeRpcOp::ReadFile(req) => to_reply(read_local(default_cwd, req)),
        NodeRpcOp::ReadMedia(req) => to_reply(read_media_local(default_cwd, req)),
        NodeRpcOp::WriteFile(req) => to_reply(write_local(default_cwd, req)),
        NodeRpcOp::EditFile(req) => to_reply(edit_local(default_cwd, req)),
        NodeRpcOp::ListFiles(req) => to_reply(list_local(default_cwd, req)),
        NodeRpcOp::SearchFiles(req) => to_reply(search_local(default_cwd, req)),
        NodeRpcOp::Workspace(wop) => {
            to_reply(execute_workspace_op(default_cwd, None, wop).await)
        }
        _ => NodeRpcReply {
            ok: false,
            payload: None,
            error: Some("operation requires a full node daemon runtime".into()),
        },
    }
}

async fn execute_op_with_runtime(rt: &Arc<NodeRuntime>, op: NodeRpcOp) -> NodeRpcReply {
    match op {
        NodeRpcOp::Exec(req) => to_reply(exec_local(&rt.default_cwd, req).await),
        NodeRpcOp::ReadFile(req) => to_reply(read_local(&rt.default_cwd, req)),
        NodeRpcOp::ReadMedia(req) => to_reply(read_media_local(&rt.default_cwd, req)),
        NodeRpcOp::WriteFile(req) => to_reply(write_local(&rt.default_cwd, req)),
        NodeRpcOp::EditFile(req) => to_reply(edit_local(&rt.default_cwd, req)),
        NodeRpcOp::ListFiles(req) => to_reply(list_local(&rt.default_cwd, req)),
        NodeRpcOp::SearchFiles(req) => to_reply(search_local(&rt.default_cwd, req)),

        // --- Accounts ---
        NodeRpcOp::AccountQuotaSnapshot { refresh } => {
            if refresh {
                let _ = rt.accounts.detect_defaults().await;
            }
            to_reply(rt.accounts.quota_snapshots().await.map_err(Into::into))
        }
        NodeRpcOp::AccountCreate(req) => {
            to_reply(rt.accounts.create(req).await.map_err(Into::into))
        }
        NodeRpcOp::AccountRemove { id } => {
            to_reply(
                rt.accounts
                    .remove(&id)
                    .await
                    .map(|()| serde_json::json!({ "ok": true }))
                    .map_err(Into::into),
            )
        }
        NodeRpcOp::AccountLogin { id, local } => {
            to_reply(rt.accounts.login(&id, local).await.map_err(Into::into))
        }
        NodeRpcOp::AccountCancelLogin { id } => {
            rt.accounts.cancel_local_login(&id).await;
            to_reply(Ok(serde_json::json!({ "ok": true })))
        }
        NodeRpcOp::AccountSetEgress { id, req } => to_reply(
            rt.accounts
                .update_egress(&id, req.proxy, req.egress)
                .await
                .map_err(Into::into),
        ),
        NodeRpcOp::AccountSetToken { id, req } => to_reply(
            rt.accounts
                .set_token(&id, req.token.as_deref())
                .await
                .map_err(Into::into),
        ),
        NodeRpcOp::AccountEgressCandidates => {
            let configured: Vec<String> = rt
                .accounts
                .quota_snapshots()
                .await
                .unwrap_or_default()
                .into_iter()
                .filter_map(|q| q.account.proxy)
                .collect();
            let candidates = crossagents_hub::egress::discover_candidates(
                &rt.paths.home,
                rt.accounts.echo_url(),
                &configured,
            )
            .await;
            to_reply(Ok(EgressCandidatesResponse { candidates }))
        }

        // --- Plugins ---
        NodeRpcOp::PluginRefresh { plugin } => {
            let snapshots =
                collect_plugin_snapshots(&rt.plugins, Some(&rt.accounts), plugin.as_deref()).await;
            to_reply(Ok(snapshots_to_node_plugins(&snapshots)))
        }
        NodeRpcOp::PluginInstall { plugin, upgrade } => {
            to_reply(run_node_plugin_install(rt, &plugin, upgrade).await)
        }
        NodeRpcOp::PluginSelfCheck { plugin } => {
            to_reply(run_node_plugin_self_check(rt, &plugin).await)
        }

        // --- Terminals ---
        NodeRpcOp::TerminalCreate(req) => {
            let terminals = rt.terminals.clone();
            let res = tokio::task::spawn_blocking(move || terminals.create(&req, None))
                .await
                .map_err(|e| anyhow::anyhow!("terminal create task failed: {e}"))
                .and_then(|r| r.map_err(Into::into));
            to_reply(res)
        }
        NodeRpcOp::TerminalList {
            tier,
            include_system,
        } => to_reply(Ok(ListTerminalsResponse {
            terminals: rt.terminals.list_filtered(tier, include_system),
        })),
        NodeRpcOp::TerminalAttach { id, connection } => {
            to_reply(attach_node_terminal(rt, id, connection).await)
        }
        NodeRpcOp::TerminalDetach { id, connection } => {
            if let Some(handle) = rt.terminal_streams.lock().await.remove(&(id, connection)) {
                handle.abort();
            }
            to_reply(Ok(serde_json::json!({ "ok": true })))
        }
        NodeRpcOp::TerminalInput { id, req } => {
            let terminals = rt.terminals.clone();
            let res = tokio::task::spawn_blocking(move || {
                terminals.input(&id, &req.connection, req.seq, &req.data)
            })
            .await
            .map_err(|e| anyhow::anyhow!("terminal input task failed: {e}"))
            .and_then(|r| r.map(|acked| TerminalInputResponse { acked }).map_err(Into::into));
            to_reply(res)
        }
        NodeRpcOp::TerminalResize { id, req } => {
            let terminals = rt.terminals.clone();
            let res = tokio::task::spawn_blocking(move || {
                terminals.resize(&id, &req.connection, req.cols, req.rows)
            })
            .await
            .map_err(|e| anyhow::anyhow!("terminal resize task failed: {e}"))
            .and_then(|r| r.map(|()| serde_json::json!({ "ok": true })).map_err(Into::into));
            to_reply(res)
        }
        NodeRpcOp::TerminalTakeover { id, req } => {
            let terminals = rt.terminals.clone();
            let res = tokio::task::spawn_blocking(move || {
                terminals.takeover(&id, &req.connection)
            })
            .await
            .map_err(|e| anyhow::anyhow!("terminal takeover task failed: {e}"))
            .and_then(|r| r.map(|()| serde_json::json!({ "ok": true })).map_err(Into::into));
            to_reply(res)
        }
        NodeRpcOp::TerminalClose { id } => {
            {
                let mut streams = rt.terminal_streams.lock().await;
                streams.retain(|(tid, _), handle| {
                    if tid == &id {
                        handle.abort();
                        false
                    } else {
                        true
                    }
                });
            }
            let terminals = rt.terminals.clone();
            let res = tokio::task::spawn_blocking(move || terminals.close(&id))
                .await
                .map_err(|e| anyhow::anyhow!("terminal close task failed: {e}"))
                .and_then(|r| r.map(|()| serde_json::json!({ "ok": true })).map_err(Into::into));
            to_reply(res)
        }

        // --- Workspaces ---
        NodeRpcOp::Workspace(wop) => {
            let wt_root = rt.paths.home.join("worktrees");
            to_reply(execute_workspace_op(&rt.default_cwd, Some(&wt_root), wop).await)
        }
    }
}

async fn run_node_plugin_install(
    rt: &Arc<NodeRuntime>,
    plugin: &str,
    upgrade: bool,
) -> Result<CliInstallAccepted> {
    let driver = rt
        .plugins
        .get(plugin)
        .ok_or_else(|| anyhow::anyhow!("unknown plugin {plugin:?}"))?;
    let status = driver
        .cli_status()
        .await
        .ok_or_else(|| anyhow::anyhow!("{plugin} launches no CLI that this node installs"))?;
    let action = if upgrade {
        InstallAction::Upgrade
    } else {
        InstallAction::Install
    };
    let argv = match action {
        InstallAction::Install => status.install_command.clone(),
        InstallAction::Upgrade => status.upgrade_command.clone(),
    }
    .ok_or_else(|| anyhow::anyhow!("no {} command declared for {plugin}", action.as_str()))?;
    let job = JobSpec {
        plugin: plugin.to_owned(),
        action,
        argv: argv.clone(),
        described_by: status.described_by.clone(),
    };
    rt.installer
        .start(rt.bus.clone(), driver, job)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    // Refresh node snapshot shortly after install kicks off / completes.
    let rt_bg = rt.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(10)).await;
        push_node_snapshot(&rt_bg).await;
    });
    Ok(CliInstallAccepted {
        plugin: plugin.to_owned(),
        action: action.as_str().to_owned(),
        argv,
    })
}

async fn run_node_plugin_self_check(
    rt: &Arc<NodeRuntime>,
    plugin: &str,
) -> Result<serde_json::Value> {
    let driver = rt
        .plugins
        .get(plugin)
        .ok_or_else(|| anyhow::anyhow!("unknown plugin {plugin:?}"))?;
    let model = crossagents_hub::models::available(&rt.plugins, &rt.accounts, plugin)
        .await
        .into_iter()
        .find(|m| m.contains("haiku") || m.contains("mini"));
    let started = rt
        .self_check
        .start(rt.bus.clone(), rt.cli_runs.clone(), driver, model)
        .await;
    if !started {
        bail!("{plugin} cannot be checked now: a check is running, or its CLI reports no version");
    }
    Ok(serde_json::json!({ "started": true }))
}

async fn attach_node_terminal(
    rt: &Arc<NodeRuntime>,
    id: String,
    connection: String,
) -> Result<NodeTerminalAttachResponse> {
    let terminals = rt.terminals.clone();
    let tid = id.clone();
    let conn = connection.clone();
    let attached = tokio::task::spawn_blocking(move || terminals.attach(&tid, &conn))
        .await
        .map_err(|e| anyhow::anyhow!("terminal attach task failed: {e}"))?
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let snapshot = attached.snapshot.clone();
    let exit = attached.exit.clone();

    if exit.is_none() {
        let http = rt.http.clone();
        let url = format!("{}/v1/node/terminal-frames/{}", rt.hub_base, id);
        let token = rt.token.clone();
        let mut live = attached.live;
        let terminal = attached.terminal;
        let _guard = attached.guard;
        let task = tokio::spawn(async move {
            let _keep_guard = _guard;
            loop {
                let frame = match live.recv().await {
                    Ok(frame) => frame,
                    Err(broadcast::error::RecvError::Lagged(_)) => Terminals::resnapshot(&terminal),
                    Err(broadcast::error::RecvError::Closed) => break,
                };
                let is_exit = matches!(frame, TerminalFrame::Exit { .. });
                if http
                    .post(&url)
                    .bearer_auth(&token)
                    .json(&frame)
                    .send()
                    .await
                    .is_err()
                {
                    break;
                }
                if is_exit {
                    break;
                }
            }
        });
        let mut streams = rt.terminal_streams.lock().await;
        if let Some(prev) = streams.insert((id, connection), task) {
            prev.abort();
        }
    }
    Ok(NodeTerminalAttachResponse { snapshot, exit })
}

async fn execute_workspace_op(
    default_cwd: &Path,
    worktrees_root: Option<&Path>,
    op: NodeWorkspaceOp,
) -> Result<serde_json::Value> {
    let ws = GitWorkspaces;
    match op {
        NodeWorkspaceOp::Versioned { dir } => {
            Ok(serde_json::to_value(ws.versioned(Path::new(&dir)).await)?)
        }
        NodeWorkspaceOp::CurrentBranch { repo } => {
            Ok(serde_json::to_value(ws.current_branch(Path::new(&repo)).await?)?)
        }
        NodeWorkspaceOp::CreateBranch { path, branch, base } => {
            ws.create_branch(Path::new(&path), &branch, &base).await?;
            Ok(serde_json::json!({ "ok": true }))
        }
        NodeWorkspaceOp::Create {
            repo,
            branch,
            base,
            path,
        } => {
            ws.create(Path::new(&repo), &branch, &base, Path::new(&path))
                .await?;
            Ok(serde_json::json!({ "ok": true }))
        }
        NodeWorkspaceOp::Checkout { repo, branch, path } => {
            ws.checkout(Path::new(&repo), &branch, Path::new(&path))
                .await?;
            Ok(serde_json::json!({ "ok": true }))
        }
        NodeWorkspaceOp::CommitAll { path, message } => Ok(serde_json::to_value(
            ws.commit_all(Path::new(&path), &message).await?,
        )?),
        NodeWorkspaceOp::DiffStat { path, base } => Ok(serde_json::to_value(
            ws.diff_stat(Path::new(&path), &base).await?,
        )?),
        NodeWorkspaceOp::Diff { path, base, paths } => Ok(serde_json::to_value(
            ws.diff(Path::new(&path), &base, &paths).await?,
        )?),
        NodeWorkspaceOp::BranchDiff { repo, base, branch } => Ok(serde_json::to_value(
            ws.branch_diff(Path::new(&repo), &base, &branch).await?,
        )?),
        NodeWorkspaceOp::Merge {
            into,
            branch,
            message,
        } => {
            ws.merge(Path::new(&into), &branch, &message).await?;
            Ok(serde_json::json!({ "ok": true }))
        }
        NodeWorkspaceOp::Land {
            repo,
            base,
            branch,
            mode,
            message,
        } => Ok(serde_json::to_value(
            ws.land(Path::new(&repo), &base, &branch, mode, &message)
                .await?,
        )?),
        NodeWorkspaceOp::SyncBase { into, base } => {
            let synced = ws.sync_base(Path::new(&into), &base).await?;
            let wire = match synced {
                Synced::UpToDate => NodeWorkspaceSynced::UpToDate,
                Synced::Merged => NodeWorkspaceSynced::Merged,
                Synced::Conflicts { files, detail } => {
                    NodeWorkspaceSynced::Conflicts { files, detail }
                }
            };
            Ok(serde_json::to_value(wire)?)
        }
        NodeWorkspaceOp::Remove { repo, path, branch } => {
            ws.remove(Path::new(&repo), Path::new(&path), branch.as_deref())
                .await?;
            Ok(serde_json::json!({ "ok": true }))
        }
        NodeWorkspaceOp::DeleteBranch { repo, branch } => {
            ws.delete_branch(Path::new(&repo), &branch).await?;
            Ok(serde_json::json!({ "ok": true }))
        }
        NodeWorkspaceOp::HasBranch { repo, branch } => Ok(serde_json::to_value(
            ws.has_branch(Path::new(&repo), &branch).await,
        )?),
        NodeWorkspaceOp::Uncommitted { path } => {
            Ok(serde_json::to_value(ws.uncommitted(Path::new(&path)).await?)?)
        }
        NodeWorkspaceOp::ChangedFiles { path, base } => Ok(serde_json::to_value(
            ws.changed_files(Path::new(&path), &base).await?,
        )?),
        NodeWorkspaceOp::Head { path } => {
            Ok(serde_json::to_value(ws.head(Path::new(&path)).await?)?)
        }
        NodeWorkspaceOp::Remote { repo } => {
            Ok(serde_json::to_value(ws.remote(Path::new(&repo)).await)?)
        }
        NodeWorkspaceOp::Prune { repo } => {
            ws.prune(Path::new(&repo)).await?;
            Ok(serde_json::json!({ "ok": true }))
        }
        NodeWorkspaceOp::RunChecksConfig { dir } => {
            let cfg = crossagents_orchestrator::project::run_checks(Path::new(&dir))
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            let wire = NodeRunChecksConfig {
                setup: Vec::new(),
                checks: cfg
                    .checks
                    .into_iter()
                    .map(|c| NodeCheckSpec {
                        command: c.command,
                        dir: None,
                        paths: c.paths,
                    })
                    .collect(),
                timeout_secs: cfg.timeout.as_secs(),
            };
            Ok(serde_json::to_value(wire)?)
        }
        NodeWorkspaceOp::ExecCheck {
            dir,
            command,
            timeout_secs,
        } => {
            let cwd = resolve_path(default_cwd, &dir);
            let timeout = Duration::from_secs(timeout_secs.clamp(1, 3600));
            let mut cmd = if cfg!(windows) {
                let mut c = Command::new("cmd");
                c.args(["/C", &command]);
                c
            } else {
                let mut c = Command::new("sh");
                c.args(["-c", &command]);
                c
            };
            cmd.current_dir(&cwd)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .kill_on_drop(true);
            cmd.no_window();
            let start = Instant::now();
            let child = cmd
                .spawn()
                .with_context(|| format!("cannot spawn check command in {}", cwd.display()))?;
            let resp = match tokio::time::timeout(timeout, child.wait_with_output()).await {
                Ok(Ok(output)) => NodeExecResponse {
                    exit_code: output.status.code(),
                    stdout: clamp_utf8(&output.stdout, MAX_OUTPUT_BYTES),
                    stderr: clamp_utf8(&output.stderr, MAX_OUTPUT_BYTES),
                    timed_out: false,
                    duration_ms: start.elapsed().as_millis() as u64,
                },
                Ok(Err(err)) => return Err(err.into()),
                Err(_) => NodeExecResponse {
                    exit_code: None,
                    stdout: String::new(),
                    stderr: format!("check timed out after {}s", timeout.as_secs()),
                    timed_out: true,
                    duration_ms: start.elapsed().as_millis() as u64,
                },
            };
            Ok(serde_json::to_value(resp)?)
        }
        NodeWorkspaceOp::ChatWorktreeCreate { repo, short_id } => {
            let base = dunce::canonicalize(Path::new(&repo))
                .with_context(|| format!("repo {repo:?} does not exist on this node"))?;
            if !base.is_dir() {
                bail!("repo {repo:?} is not a directory");
            }
            let branch = format!("ca/chat-{short_id}");
            let wt_root = match worktrees_root {
                Some(r) => r.to_path_buf(),
                None => Paths::from_env()?.home.join("worktrees"),
            };
            let _ = std::fs::create_dir_all(&wt_root);
            let wt_dir = wt_root.join(format!("chat-{short_id}"));
            let base_branch = ws.current_branch(&base).await?;
            ws.create(&base, &branch, &base_branch, &wt_dir).await?;
            Ok(serde_json::to_value(NodeChatWorktreeResponse {
                repo: base.to_string_lossy().into_owned(),
                path: wt_dir.to_string_lossy().into_owned(),
                branch,
            })?)
        }
    }
}

fn read_media_local(
    default_cwd: &Path,
    req: crossagents_api_types::NodeReadMediaRequest,
) -> Result<crossagents_api_types::MediaContent> {
    let root = if req.cwd.trim().is_empty() {
        default_cwd.to_path_buf()
    } else {
        resolve_path(default_cwd, &req.cwd)
    };
    let normalized = crossagents_hub::media::normalize_input_path(&req.path);
    crossagents_hub::paths::refuse_remote(&root, &normalized)
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let abs = crossagents_hub::media::locate(&root, None, &req.path)
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    crossagents_hub::media::load_chunk(&abs, &req.path, req.offset, req.limit)
        .map_err(|e| anyhow::anyhow!("{e}"))
}

fn to_reply<T: serde::Serialize>(res: Result<T>) -> NodeRpcReply {
    match res {
        Ok(val) => match serde_json::to_value(val) {
            Ok(payload) => NodeRpcReply {
                ok: true,
                payload: Some(payload),
                error: None,
            },
            Err(err) => NodeRpcReply {
                ok: false,
                payload: None,
                error: Some(err.to_string()),
            },
        },
        Err(err) => NodeRpcReply {
            ok: false,
            payload: None,
            error: Some(err.to_string()),
        },
    }
}

fn resolve_path(default_cwd: &Path, raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return default_cwd.to_path_buf();
    }
    let p = PathBuf::from(trimmed);
    if p.is_absolute() {
        p
    } else {
        default_cwd.join(p)
    }
}

async fn exec_local(default_cwd: &Path, req: NodeExecRequest) -> Result<NodeExecResponse> {
    let cwd = match req.cwd.as_deref() {
        Some(dir) if !dir.trim().is_empty() => resolve_path(default_cwd, dir),
        _ => default_cwd.to_path_buf(),
    };
    let timeout = Duration::from_secs(req.timeout_secs.unwrap_or(60).clamp(1, 120));
    let mut cmd = if cfg!(windows) {
        let mut c = Command::new("powershell");
        c.args(["-NoProfile", "-NonInteractive", "-Command", &req.command]);
        c
    } else {
        let mut c = Command::new("sh");
        c.args(["-c", &req.command]);
        c
    };
    cmd.current_dir(&cwd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    cmd.no_window();

    let start = Instant::now();
    let child = cmd
        .spawn()
        .with_context(|| format!("cannot spawn command in {}", cwd.display()))?;
    match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Ok(Ok(output)) => Ok(NodeExecResponse {
            exit_code: output.status.code(),
            stdout: clamp_utf8(&output.stdout, MAX_OUTPUT_BYTES),
            stderr: clamp_utf8(&output.stderr, MAX_OUTPUT_BYTES),
            timed_out: false,
            duration_ms: start.elapsed().as_millis() as u64,
        }),
        Ok(Err(err)) => Err(err.into()),
        Err(_) => Ok(NodeExecResponse {
            exit_code: None,
            stdout: String::new(),
            stderr: format!("command timed out after {}s", timeout.as_secs()),
            timed_out: true,
            duration_ms: start.elapsed().as_millis() as u64,
        }),
    }
}

fn read_local(default_cwd: &Path, req: NodeReadFileRequest) -> Result<NodeReadFileResponse> {
    let path = resolve_path(default_cwd, &req.path);
    let raw = std::fs::read(&path)
        .with_context(|| format!("cannot read {}", path.display()))?;
    let text = String::from_utf8(raw)
        .with_context(|| format!("{} is not valid UTF-8 text", path.display()))?;
    let all_lines: Vec<&str> = text.lines().collect();
    let total_lines = all_lines.len() as u32;
    let start = req.start_line.unwrap_or(1).max(1) as usize;
    let end = req
        .end_line
        .map(|e| (e as usize).min(all_lines.len()))
        .unwrap_or(all_lines.len());
    let mut out = if start <= end && start <= all_lines.len() {
        all_lines[start - 1..end].join("\n")
    } else {
        String::new()
    };
    let mut truncated = false;
    if out.len() > MAX_READ_BYTES {
        let mut cut = MAX_READ_BYTES;
        while !out.is_char_boundary(cut) {
            cut -= 1;
        }
        out.truncate(cut);
        truncated = true;
    }
    Ok(NodeReadFileResponse {
        path: path.to_string_lossy().into_owned(),
        content: out,
        total_lines,
        truncated,
    })
}

fn write_local(default_cwd: &Path, req: NodeWriteFileRequest) -> Result<NodeWriteFileResponse> {
    let path = resolve_path(default_cwd, &req.path);
    if req.create_dirs.unwrap_or(true)
        && let Some(parent) = path.parent()
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("cannot create directory {}", parent.display()))?;
    }
    let bytes = req.content.len() as u64;
    std::fs::write(&path, req.content.as_bytes())
        .with_context(|| format!("cannot write {}", path.display()))?;
    Ok(NodeWriteFileResponse {
        path: path.to_string_lossy().into_owned(),
        bytes,
    })
}

fn edit_local(default_cwd: &Path, req: NodeEditFileRequest) -> Result<NodeEditFileResponse> {
    if req.target.is_empty() {
        bail!("edit target cannot be empty");
    }
    let path = resolve_path(default_cwd, &req.path);
    let text = std::fs::read_to_string(&path)
        .with_context(|| format!("cannot read {}", path.display()))?;
    let (next, count) = if req.replace_all.unwrap_or(false) {
        let count = text.matches(&req.target).count() as u32;
        (text.replace(&req.target, &req.replacement), count)
    } else if text.contains(&req.target) {
        (text.replacen(&req.target, &req.replacement, 1), 1)
    } else {
        (text, 0)
    };
    if count == 0 {
        bail!("target text not found in {}", path.display());
    }
    std::fs::write(&path, next.as_bytes())
        .with_context(|| format!("cannot write {}", path.display()))?;
    Ok(NodeEditFileResponse {
        path: path.to_string_lossy().into_owned(),
        replacements: count,
    })
}

fn list_local(default_cwd: &Path, req: NodeListFilesRequest) -> Result<NodeListFilesResponse> {
    let path = resolve_path(default_cwd, &req.path);
    let max_entries = req.max_entries.unwrap_or(200).clamp(1, 2000) as usize;
    let mut entries = Vec::new();
    for entry in std::fs::read_dir(&path)
        .with_context(|| format!("cannot list {}", path.display()))?
    {
        let entry = entry?;
        let meta = entry.metadata()?;
        entries.push(NodeFileEntry {
            name: entry.file_name().to_string_lossy().into_owned(),
            is_dir: meta.is_dir(),
            size: if meta.is_dir() { 0 } else { meta.len() },
        });
    }
    entries.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    let truncated = entries.len() > max_entries;
    entries.truncate(max_entries);
    Ok(NodeListFilesResponse {
        path: path.to_string_lossy().into_owned(),
        entries,
        truncated,
    })
}

fn search_local(default_cwd: &Path, req: NodeSearchFilesRequest) -> Result<NodeSearchFilesResponse> {
    if req.pattern.is_empty() {
        bail!("search pattern cannot be empty");
    }
    let root = resolve_path(default_cwd, &req.path);
    let max_matches = req.max_matches.unwrap_or(100).clamp(1, 500) as usize;
    let mut matches = Vec::new();
    let mut truncated = false;
    search_walk(&root, &root, &req.pattern, max_matches, &mut matches, &mut truncated);
    Ok(NodeSearchFilesResponse {
        path: root.to_string_lossy().into_owned(),
        matches,
        truncated,
    })
}

fn search_walk(
    root: &Path,
    dir: &Path,
    pattern: &str,
    max_matches: usize,
    out: &mut Vec<NodeSearchMatch>,
    truncated: &mut bool,
) {
    if out.len() >= max_matches {
        *truncated = true;
        return;
    }
    if dir.is_file() {
        search_file(root, dir, pattern, max_matches, out, truncated);
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|e| e.path())).collect();
    paths.sort();
    for p in paths {
        if out.len() >= max_matches {
            *truncated = true;
            return;
        }
        let name = p
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        if p.is_dir() {
            if matches!(name, ".git" | "node_modules" | "target" | ".next" | "dist") {
                continue;
            }
            search_walk(root, &p, pattern, max_matches, out, truncated);
        } else if p.is_file() {
            search_file(root, &p, pattern, max_matches, out, truncated);
        }
    }
}

fn search_file(
    root: &Path,
    file: &Path,
    pattern: &str,
    max_matches: usize,
    out: &mut Vec<NodeSearchMatch>,
    truncated: &mut bool,
) {
    let Ok(meta) = std::fs::metadata(file) else {
        return;
    };
    if meta.len() > MAX_SEARCH_FILE_BYTES {
        return;
    }
    let Ok(text) = std::fs::read_to_string(file) else {
        return;
    };
    let rel = file
        .strip_prefix(root)
        .unwrap_or(file)
        .to_string_lossy()
        .replace('\\', "/");
    for (idx, line) in text.lines().enumerate() {
        if line.contains(pattern) {
            if out.len() >= max_matches {
                *truncated = true;
                return;
            }
            out.push(NodeSearchMatch {
                path: rel.clone(),
                line: (idx + 1) as u32,
                text: line.chars().take(240).collect(),
            });
        }
    }
}

fn encode_query(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", pct_encode(k), pct_encode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

fn pct_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn clamp_utf8(bytes: &[u8], max: usize) -> String {
    if bytes.len() <= max {
        String::from_utf8_lossy(bytes).into_owned()
    } else {
        let mut s = String::from_utf8_lossy(&bytes[..max]).into_owned();
        s.push_str("\n... [output truncated]");
        s
    }
}

fn node_hostname() -> String {
    if let Ok(v) = std::env::var(if cfg!(windows) {
        "COMPUTERNAME"
    } else {
        "HOSTNAME"
    }) {
        let trimmed = v.trim();
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    #[cfg(target_os = "macos")]
    if let Ok(out) = std::process::Command::new("scutil")
        .args(["--get", "LocalHostName"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        && out.status.success()
    {
        let s = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        if !s.is_empty() {
            return s;
        }
    }
    #[cfg(unix)]
    if let Ok(out) = std::process::Command::new("hostname")
        .arg("-s")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        && out.status.success()
    {
        let s = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        if !s.is_empty() {
            return s;
        }
    }
    "node".into()
}

fn default_shell() -> String {
    if cfg!(windows) {
        "powershell".into()
    } else {
        std::env::var("SHELL")
            .ok()
            .and_then(|s| {
                Path::new(&s)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
            })
            .unwrap_or_else(|| "sh".into())
    }
}
