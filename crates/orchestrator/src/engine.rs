//! Runs and their tasks (docs/tasks/H1.md): the hub keeps the mechanics — plans, worktrees,
//! dispatch once dependencies are merged, state, records — and the agents decide. A task's
//! issuer checks, accepts, reworks or drops it with the task tools (`tasks.rs`).
//!
//! Every state change of a run happens under that run's lock. Long work (agent turns,
//! acceptance commands) happens outside it; messages to agents are delivered in the
//! background so a slow agent start never blocks the run.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::Utc;
use crossagents_core::{
    Agent, AgentId, AgentKey, AgentStatus, Attachment, ClaimRole, CoreError, Envelope, EventBus,
    EventKind, HandoffKind, HumanItemKind, ISSUE_PREFIX, LeadPhase, LeadPlace, MessageId,
    MessageSource, NoteScope, NoticeClass, PlannedTask, Role, Run, RunConfig, RunId, RunMode,
    RunPolicy, RunStatus, StopReason, Store, Task, TaskId, TaskReport, TaskRunOutcome, TaskStatus,
    WorkspaceVcs,
};
use tokio::sync::{Mutex, OwnedMutexGuard};

use crate::brief;
use crate::host::AgentHost;
use crate::plan;
use crate::verify::Verifier;
use crate::workspace::{InPlaceWorkspaces, WorkspaceProvider, worktree_path};

pub struct OrchestratorConfig {
    /// Root for run and task worktrees.
    pub worktrees: PathBuf,
    /// Where the executor's lock files live, `<home>/locks` (docs/tasks/LOCKS.md §4.1): the
    /// checks the hub runs in a worktree hold its resources before they start (§6).
    pub locks: PathBuf,
    /// `<home>/shims/<version>`, where the hub put its shims: a run worktree's `PATH` starts
    /// with it, so `cargo` there goes through the executor (§4.6). `None` leaves `PATH` alone.
    pub shims: Option<PathBuf>,
    /// No longer used: the hub does not nudge (H1). Kept so configurations still load.
    pub max_nudges: u32,
    /// Soft budget for all build output under `worktrees` (`workspace::build_cache_size`):
    /// what nothing uses is reclaimed; what is in use is kept and only warned about.
    pub build_cache_limit: u64,
}

/// `build_cache_limit` unless the hub's configuration says otherwise.
///
/// Each worktree builds into its own directory (`<run>/targets/<tree>`), so a run at the
/// default parallelism of three holds up to four of them, where a repository used to share one.
/// Measured on this workspace with an empty target: `cargo check --workspace` takes 32s and
/// 646 MB, a full `cargo test --workspace --no-run` 68s and 10 GB (debug info and every test
/// binary). Four trees of a run are therefore up to ~40 GB, so 120 GB leaves about three runs
/// in flight before the warning, which deletes nothing that is in use.
pub const DEFAULT_BUILD_CACHE_LIMIT: u64 = 120 << 30;

/// Everything needed to start a run.
#[derive(Debug, Clone)]
pub struct NewRun {
    pub origin_chat_id: Option<AgentId>,
    pub request: String,
    pub title: Option<String>,
    pub planner: AgentId,
    pub config: RunConfig,
    /// The repository the run works in; `None` is the planner's own directory.
    pub repo: Option<PathBuf>,
    /// The branch the run's branch starts from and lands on; `None` is the repository's
    /// current branch.
    pub base_branch: Option<String>,
    /// Where the lead works (docs/tasks/LEAD.md §2). A directory outside version control
    /// gets one in place whatever this says: there is no checkout to make.
    pub lead_place: LeadPlace,
    /// Files that came with the request, already stored; they go with the lead's kickoff.
    pub attachments: Vec<Attachment>,
}

/// Why a session cannot be picked as it is. `Archived` is not a refusal: such a session
/// works once `restore` brings it back, which is what tells `can_use` apart from `reason`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotReady {
    /// Held by a run, so nothing else may take it.
    Busy,
    /// Its driver cannot resume the session in another directory, and this workspace's runs
    /// work in a worktree.
    CannotMove,
    /// Out of the lists, its conversation kept: usable with `restore`.
    Archived,
}

impl NotReady {
    pub fn word(self) -> &'static str {
        match self {
            Self::Busy => "busy",
            Self::CannotMove => "cannot_move",
            Self::Archived => "archived",
        }
    }

    /// Whether picking the session can still work. Only `Archived` can.
    pub fn can_use(self) -> bool {
        matches!(self, Self::Archived)
    }
}

/// Advisory availability of a session in a workspace.
pub struct SessionCandidate {
    pub agent: Agent,
    pub state: String,
    pub busy_with: Option<String>,
    pub last_execution: Option<String>,
    pub reason: Option<NotReady>,
}

impl SessionCandidate {
    /// Whether the session can be picked; an archived one can, with `restore`.
    pub fn can_use(&self) -> bool {
        self.reason.is_none_or(NotReady::can_use)
    }
}

/// What the person settles when approving a plan (docs/tasks/W1.md §5.2); absent fields
/// keep what the run started with.
#[derive(Debug, Clone, Default)]
pub struct Approval {
    pub policy: Option<RunPolicy>,
    pub max_parallel: Option<u32>,
    /// Who works on each task, by task key: a worker, or `None` for the run's default.
    pub assignees: Vec<(String, Option<AgentId>)>,
}

/// Locks by human card id. A plain mutex around the table, so a guard can clean up on drop.
#[derive(Default)]
pub(crate) struct CardLocks(std::sync::Mutex<HashMap<String, Arc<Mutex<()>>>>);

/// Holds a card's lock ([`Orchestrator::lock_card`]).
pub(crate) struct CardGuard<'a> {
    locks: &'a CardLocks,
    id: String,
    guard: Option<OwnedMutexGuard<()>>,
}

impl Drop for CardGuard<'_> {
    fn drop(&mut self) {
        drop(self.guard.take());
        let mut locks = self.locks.0.lock().unwrap_or_else(|e| e.into_inner());
        // Only the table holds it: nobody waits for this card. Waiters clone it under this
        // same table lock, so none can appear meanwhile.
        if locks
            .get(&self.id)
            .is_some_and(|l| Arc::strong_count(l) == 1)
        {
            locks.remove(&self.id);
        }
    }
}

pub struct Orchestrator {
    pub(crate) store: Arc<dyn Store>,
    pub(crate) bus: Arc<EventBus>,
    pub(crate) host: Arc<dyn AgentHost>,
    pub(crate) workspaces: Arc<dyn WorkspaceProvider>,
    pub(crate) node_workspaces: std::sync::OnceLock<Arc<dyn crate::workspace::NodeWorkspaceResolver>>,
    pub(crate) verifier: Arc<dyn Verifier>,
    pub(crate) config: OrchestratorConfig,
    locks: Mutex<HashMap<RunId, Arc<Mutex<()>>>>,
    /// Cards being answered or dismissed, by id ([`Self::lock_card`]).
    cards: CardLocks,
    /// Scheduled run_next requests, keyed by the work and the terminal source run.
    pub(crate) scheduled_rounds:
        std::sync::Mutex<std::collections::HashSet<(crossagents_core::WorkId, RunId)>>,
    #[cfg(test)]
    pub(crate) round_wait_limit: std::sync::Mutex<std::time::Duration>,
    #[cfg(test)]
    relay_tasks: std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>,
    pub(crate) messaging: Mutex<crate::messaging::MessagingState>,
    /// Approvals waiting for the person, by question id (docs/tasks/DOGFOOD.md §7).
    pub(crate) approvals: std::sync::Mutex<HashMap<String, tokio::sync::oneshot::Sender<bool>>>,
    /// Context tokens each agent last reported in use, for handoff cards.
    pub(crate) contexts: std::sync::Mutex<HashMap<AgentId, u64>>,
    /// Held while a directory is looked up among projects ([`Self::project_for`]).
    pub(crate) projects_lock: Mutex<()>,
    /// Leads copied for a run, to be archived once the turn that closed it ends; their
    /// checkout goes when they are (`lead_left`).
    pub(crate) leaving: std::sync::Mutex<std::collections::HashSet<AgentId>>,
    /// Landed runs whose checkout goes once their lead's turn ends (`cleanup_after_land`),
    /// by lead: a lead that lands with `run_land` is mid-turn in that very checkout.
    pub(crate) land_cleanup: std::sync::Mutex<HashMap<AgentId, RunId>>,
    /// Commands agents are running now (`crate::running`).
    pub(crate) running: std::sync::Mutex<crate::running::RunningCommands>,
    /// Stages whose batch has ended and whose wakeup the lead already got, by run
    /// (`crate::stage`, docs/research/multica.md §2.2). In memory: after a restart a stage
    /// that ended meanwhile is reported once more, never lost.
    pub(crate) stage_wakeups: std::sync::Mutex<HashMap<RunId, std::collections::HashSet<u32>>>,
    /// How often one task's work has gone back to the same step or teammate, by (task, where
    /// it went) (`crate::handoff`, docs/research/multica.md §2.12): a bounce that would go
    /// on for ever stops at [`crate::handoff::MAX_BOUNCES`]. In memory, like stage wakes.
    pub(crate) bounces: std::sync::Mutex<HashMap<(TaskId, String), u32>>,
    /// What an agent's current turn failed with, until the turn ends: the stalled notice
    /// says why, or its issuer only nudges it into the same failure.
    turn_errors: std::sync::Mutex<HashMap<AgentId, String>>,
    /// Reviews whose reviewer was already reminded to give its verdict with the tools: the
    /// task, the reviewer and the review attempt. Their next empty turn goes to the lead.
    pub(crate) review_reminders:
        std::sync::Mutex<std::collections::HashSet<(TaskId, AgentId, u32)>>,
    /// Runs extension tools (docs/EXTENSIONS.md §3); set once by the hub, after both exist.
    pub(crate) extensions: std::sync::OnceLock<Arc<dyn crate::host::ExtensionHost>>,
    /// The built-in browser's waiting requests (docs/BROWSER.md). The GUI's live event
    /// streams are counted here, so a tool call knows at once whether a window is open.
    pub(crate) browser: crate::browser::Browser,
}

/// What a run says about a lead copied for it (docs/tasks/S1.md §3.2).
pub const COPIED_LEAD_NOTE: &str = "主导是复制出来的，没带上原会话的上下文";

pub(crate) fn short(id: impl ToString) -> String {
    let s = id.to_string().replace('-', "");
    s[s.len().saturating_sub(8)..].to_owned()
}

/// The last part of a worktree's path: its tree name, which names its build directory.
pub(crate) fn tree_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// The build directories tasks being verified may still be using, by run (`short` id) and tree:
/// their checkouts can go while the checks run (a run cancelled mid-verification, say), and
/// deleting what a check is writing to breaks it.
pub(crate) async fn targets_in_use(
    store: &dyn Store,
) -> HashMap<String, std::collections::HashSet<String>> {
    let mut keep: HashMap<String, std::collections::HashSet<String>> = HashMap::new();
    let Ok(runs) = store.list_runs().await else {
        return keep;
    };
    for run in runs {
        let Ok(tasks) = store.list_tasks(run.id).await else {
            continue;
        };
        for task in tasks
            .into_iter()
            .filter(|t| t.status == TaskStatus::Verifying)
        {
            if let Some(path) = &task.worktree {
                let tree = tree_name(path);
                keep.entry(short(run.id)).or_default().insert(tree.clone());
                // A later round's checkouts live under the first round's directory.
                if let Some(dir) = path
                    .parent()
                    .and_then(|p| p.file_name())
                    .map(|n| n.to_string_lossy().into_owned())
                {
                    keep.entry(dir).or_default().insert(tree);
                }
            }
        }
    }
    keep
}

impl Orchestrator {
    pub fn new(
        store: Arc<dyn Store>,
        bus: Arc<EventBus>,
        host: Arc<dyn AgentHost>,
        workspaces: Arc<dyn WorkspaceProvider>,
        verifier: Arc<dyn Verifier>,
        config: OrchestratorConfig,
    ) -> Arc<Self> {
        Arc::new(Self {
            store,
            bus,
            host,
            workspaces,
            node_workspaces: std::sync::OnceLock::new(),
            verifier,
            config,
            locks: Mutex::default(),
            cards: CardLocks::default(),
            scheduled_rounds: std::sync::Mutex::default(),
            #[cfg(test)]
            round_wait_limit: std::sync::Mutex::new(std::time::Duration::from_secs(120)),
            #[cfg(test)]
            relay_tasks: std::sync::Mutex::new(Vec::new()),
            messaging: Mutex::default(),
            approvals: std::sync::Mutex::default(),
            contexts: std::sync::Mutex::default(),
            projects_lock: Mutex::default(),
            leaving: std::sync::Mutex::default(),
            land_cleanup: std::sync::Mutex::default(),
            running: std::sync::Mutex::default(),
            stage_wakeups: std::sync::Mutex::default(),
            bounces: std::sync::Mutex::default(),
            turn_errors: std::sync::Mutex::default(),
            review_reminders: std::sync::Mutex::default(),
            extensions: std::sync::OnceLock::new(),
            browser: crate::browser::Browser::default(),
        })
    }

    /// Lets agents call the tools of enabled extensions. Takes effect once; a second call
    /// is ignored.
    pub fn set_extensions(&self, host: Arc<dyn crate::host::ExtensionHost>) {
        let _ = self.extensions.set(host);
    }

    /// Attaches a resolver so Works/Runs pinned to a remote execution node run all git,
    /// worktree, and check operations on that remote node. Takes effect once.
    pub fn set_node_workspaces(
        &self,
        resolver: Arc<dyn crate::workspace::NodeWorkspaceResolver>,
    ) {
        let _ = self.node_workspaces.set(resolver);
    }

    pub fn store(&self) -> &Arc<dyn Store> {
        &self.store
    }

    /// The browser's live viewers: the hub's event route counts each stream here, so the
    /// browser tools can answer at once that a window is needed (docs/BROWSER.md).
    pub fn viewers(&self) -> &Arc<crossagents_core::Viewers> {
        self.browser.viewers()
    }

    /// The first claim of a browser request wins; the next is a conflict (`crate::browser`).
    pub fn browser_claim(&self, id: &str, by: Option<String>) -> Result<(), CoreError> {
        self.browser.claim(id, by)
    }

    /// The GUI's answer to a browser request.
    pub fn browser_answer(
        &self,
        id: &str,
        answer: crate::browser::Answer,
    ) -> Result<(), CoreError> {
        self.browser.answer(id, answer)
    }

    /// A `browser_*` tool call: validates sensitive requests (asking the person for one-time
    /// approval when required), then records the request for the GUI and waits for its answer.
    pub(crate) async fn browser_tool(
        &self,
        caller: &Agent,
        tool: &str,
        input: serde_json::Value,
    ) -> Result<serde_json::Value, CoreError> {
        if !self.browser.has_viewer() {
            return Err(CoreError::Conflict(crate::browser::NEED_GUI.into()));
        }
        if let Some(plan) = crate::browser::approval_plan(tool, &input)? {
            if !self.ask_approval(caller, &plan.title, plan.why).await {
                return Err(CoreError::Conflict(
                    crate::browser::APPROVAL_DENIED.into(),
                ));
            }
        }
        self.browser.request(&self.bus, caller, tool, input).await
    }

    pub(crate) async fn lock(&self, run: RunId) -> OwnedMutexGuard<()> {
        let lock = self.locks.lock().await.entry(run).or_default().clone();
        lock.lock_owned().await
    }

    /// Acquires `run`'s per-run mutex so read-modify-write updates outside the orchestrator
    /// (e.g. policy updates) cannot race a concurrent continuation pass and be overwritten.
    pub async fn lock_run(&self, run: RunId) -> OwnedMutexGuard<()> {
        self.lock(run).await
    }

    /// One answer or dismissal of card `id` at a time: deciding a Work card starts a run,
    /// which takes seconds, and two decisions must not both act. The entry goes when the
    /// last holder or waiter lets go.
    pub(crate) async fn lock_card(&self, id: &str) -> CardGuard<'_> {
        let lock = self
            .cards
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(id.to_owned())
            .or_default()
            .clone();
        CardGuard {
            locks: &self.cards,
            id: id.to_owned(),
            guard: Some(lock.lock_owned().await),
        }
    }

    /// Where a task's work goes: the branch it starts from and is compared with, and the
    /// working copy it merges into — its parent task's, else the run's.
    pub(crate) async fn base_of(
        &self,
        run: &Run,
        task: &Task,
    ) -> Result<(String, PathBuf), CoreError> {
        if !run.versioned() {
            return Ok((String::new(), run.repo.clone()));
        }
        if let Some(parent) = task.parent {
            let parent = self.store.get_task(parent).await?;
            if let (Some(branch), Some(dir)) = (parent.branch, parent.worktree) {
                return Ok((branch, dir));
            }
            return Err(CoreError::Conflict(format!(
                "the parent task #{} has no worktree any more",
                parent.key
            )));
        }
        // A lead in place gathers results in the hub's integration worktree, never in the
        // person's own directory (docs/tasks/LEAD.md §5, §6).
        if run.leads_in_place() {
            let Some((branch, dir)) = self.inplace_base(run).await? else {
                return Err(CoreError::Conflict(format!(
                    "run {} has no integration workspace yet: no worker was dispatched, or it \
                     was removed",
                    run.id
                )));
            };
            return Ok((branch, dir));
        }
        Ok((run.branch.clone(), self.integration_path(run)))
    }

    pub(crate) fn worktrees_root_for<'a>(&'a self, run: &'a Run) -> &'a Path {
        run.worktrees_root
            .as_deref()
            .unwrap_or(&self.config.worktrees)
    }

    pub(crate) fn integration_path(&self, run: &Run) -> PathBuf {
        if run.leads_in_place() {
            // There is no checkout of the hub's: the directory the lead works in is the one
            // the run is about (the person's, or a directory outside version control).
            return run.repo.clone();
        }
        worktree_path(
            self.worktrees_root_for(run),
            &self.integration_key(run),
            "integration",
        )
    }

    /// Continuation branch names retain the first checkout's key across hub restarts.
    /// The first round keeps the existing crossagents/<run> branch and directory layout.
    pub(crate) fn integration_key(&self, run: &Run) -> String {
        run.branch
            .strip_prefix("crossagents/")
            .and_then(|name| name.split_once("-round-"))
            .map(|(key, _)| key.to_owned())
            .unwrap_or_else(|| short(run.id))
    }

    /// Walk only this group's branch chain. The last base is the actual landing target.
    pub(crate) async fn round_base(&self, run: &Run) -> Result<(String, Vec<Run>), CoreError> {
        if run.leads_in_place() {
            return Ok((run.base_branch.clone(), Vec::new()));
        }
        let rounds = self.store.list_runs().await?;
        let mut base = run.base_branch.clone();
        let mut parents = Vec::new();
        while let Some(parent) = rounds.iter().find(|r| {
            run.work_id.is_some() && r.work_id == run.work_id && r.branch == base && r.id != run.id
        }) {
            if parents.iter().any(|r: &Run| r.id == parent.id) {
                return Err(CoreError::Conflict("cyclic round branches".into()));
            }
            base = parent.base_branch.clone();
            parents.push(parent.clone());
        }
        Ok((base, parents))
    }

    async fn switch_round(
        &self,
        ws: &dyn WorkspaceProvider,
        path: &Path,
        branch: &str,
        base: &str,
    ) -> Result<(), CoreError> {
        if !ws.uncommitted(path).await?.is_empty() {
            return Err(CoreError::Conflict("the retained checkout has uncommitted changes; commit them on the previous round before starting the next round".into()));
        }
        ws.create_branch(path, branch, base).await
    }

    /// Returns the workspace provider for `node` (`None` / `"local"` = hub local git workspaces).
    pub(crate) fn ws_for_node(&self, node: Option<&str>) -> Arc<dyn WorkspaceProvider> {
        if let Some(node_id) = node
            .map(str::trim)
            .filter(|n| !n.is_empty() && !n.eq_ignore_ascii_case("local"))
            && let Some(resolver) = self.node_workspaces.get()
        {
            return resolver.workspace_for(node_id);
        }
        self.workspaces.clone()
    }

    /// Where `run`'s tasks work: git worktrees (on local hub or pinned remote node), or in-place.
    pub(crate) fn ws_for(&self, run: &Run) -> Arc<dyn WorkspaceProvider> {
        if run.versioned() {
            self.ws_for_node(run.node.as_deref())
        } else {
            Arc::new(InPlaceWorkspaces)
        }
    }

    pub(crate) async fn publish(&self, kind: EventKind) {
        if let Err(err) = self.bus.publish(kind).await {
            tracing::error!(error = %err, "cannot publish event");
        }
    }

    /// Relays what `from` wrote to `to`, in the background; returns the message id.
    pub(crate) fn relay(
        &self,
        to: AgentId,
        from: AgentId,
        text: String,
        reply_to: Option<crossagents_core::MessageId>,
    ) -> crossagents_core::MessageId {
        let envelope = Envelope {
            reply_to,
            ..Envelope::new(MessageSource::Agent { agent_id: from }, text)
        };
        let id = envelope.id;
        self.send_in_background(to, envelope);
        id
    }

    /// The message [`Self::relay`] would send, built but not sent: a caller that keeps a
    /// record of it (a run's turn, `crate::attempts`) has its id before it goes.
    pub(crate) fn relay_envelope(&self, from: AgentId, text: String) -> Envelope {
        Envelope::new(MessageSource::Agent { agent_id: from }, text)
    }

    /// Sends an envelope built by [`Self::relay_envelope`], in the background: starting an
    /// agent can take minutes.
    pub(crate) fn send_in_background(&self, to: AgentId, envelope: Envelope) {
        let host = self.host.clone();
        let handle = tokio::spawn(async move {
            if let Err(err) = host.send_envelope(to, envelope, false).await {
                tracing::warn!(agent = %to, error = %err, "cannot deliver message");
            }
        });
        #[cfg(test)]
        self.relay_tasks.lock().unwrap().push(handle);
        #[cfg(not(test))]
        drop(handle);
    }

    /// Tests await every relay started before their producer's completion barrier.
    #[cfg(test)]
    pub(crate) async fn drain_relays(&self) {
        let tasks = std::mem::take(&mut *self.relay_tasks.lock().unwrap());
        for task in tasks {
            task.await.expect("relay task panicked");
        }
    }

    /// Keeps a background send started elsewhere for [`Self::drain_relays`] (tests only).
    pub(crate) fn track_relay(&self, handle: tokio::task::JoinHandle<()>) {
        #[cfg(test)]
        self.relay_tasks.lock().unwrap().push(handle);
        #[cfg(not(test))]
        drop(handle);
    }

    /// Sends in the background: starting an agent can take minutes.
    pub(crate) fn deliver(&self, agent: AgentId, from: MessageSource, text: String) {
        let host = self.host.clone();
        tokio::spawn(async move {
            if let Err(err) = host.send(agent, from, text).await {
                tracing::warn!(%agent, error = %err, "cannot deliver message");
            }
        });
    }

    pub(crate) async fn set_run_status(
        &self,
        run: &mut Run,
        to: RunStatus,
        note: Option<String>,
    ) -> Result<(), CoreError> {
        let from = run.status;
        run.status = to;
        if note.is_some() {
            run.note = note.clone();
        }
        run.updated_at = Utc::now();
        self.store.update_run(run).await?;
        // What wound up did stays in its workspace's history, where deleting the run cannot
        // take it (history.rs).
        if to.is_terminal() {
            self.record_history(run).await;
        }
        if from != to {
            if to.is_terminal() {
                self.tell_origin_later(run).await;
            }
            self.publish(EventKind::RunStatusChanged {
                id: run.id,
                from,
                to,
                note,
            })
            .await;
        }
        Ok(())
    }

    pub(crate) async fn transition(
        &self,
        task: &mut Task,
        to: TaskStatus,
    ) -> Result<(), CoreError> {
        let from = task.status;
        task.status = from.transition(to)?;
        task.updated_at = Utc::now();
        self.store.update_task(task).await?;
        self.publish(EventKind::TaskStatusChanged {
            run_id: task.run_id,
            id: task.id,
            key: task.key.clone(),
            from,
            to,
            assignee: task.assignee,
        })
        .await;
        Ok(())
    }

    // -----------------------------------------------------------------------------------
    // Runs

    pub async fn create_run(&self, new: NewRun) -> Result<Run, CoreError> {
        self.create_run_with_choice(new, None, false).await
    }

    pub async fn create_run_with_choice(
        &self,
        new: NewRun,
        fresh: Option<bool>,
        restore: bool,
    ) -> Result<Run, CoreError> {
        if new.origin_chat_id == Some(new.planner) && fresh != Some(true) {
            return Err(CoreError::Conflict(
                "a conversation's child run needs a fresh lead".into(),
            ));
        }
        self.create_run_for_work(new, fresh, restore, None).await
    }

    pub async fn create_run_for_work(
        &self,
        new: NewRun,
        fresh: Option<bool>,
        restore: bool,
        work_id: Option<crossagents_core::WorkId>,
    ) -> Result<Run, CoreError> {
        self.create_run_for_work_from(new, fresh, restore, work_id, false)
            .await
    }

    pub(crate) async fn create_run_for_work_from(
        &self,
        new: NewRun,
        fresh: Option<bool>,
        restore: bool,
        work_id: Option<crossagents_core::WorkId>,
        from_base: bool,
    ) -> Result<Run, CoreError> {
        self.create_run_for_work_from_checked(new, fresh, restore, work_id, from_base, None)
            .await
    }

    pub(crate) async fn create_run_for_work_from_checked(
        &self,
        new: NewRun,
        fresh: Option<bool>,
        restore: bool,
        work_id: Option<crossagents_core::WorkId>,
        from_base: bool,
        source: Option<(RunId, AgentId)>,
    ) -> Result<Run, CoreError> {
        let _work_guard = if let Some(id) = work_id {
            Some(self.lock_card(&format!("work:{id}")).await)
        } else {
            None
        };
        if let Some(id) = work_id {
            let work = self.store.get_work(id).await?;
            if let Some((source_id, lead)) = source {
                let runs = self.store.list_runs().await?;
                let latest = runs.iter().find(|run| run.work_id == Some(id));
                if work.lead != lead
                    || new.planner != lead
                    || !latest.is_some_and(|run| {
                        run.id == source_id && run.planner == lead && run.status.is_terminal()
                    })
                {
                    return Err(CoreError::Conflict(
                        "the source round or work lead changed while the next round was scheduled"
                            .into(),
                    ));
                }
                let agent = self.store.get_agent(&AgentKey::Id(lead)).await?;
                if agent.archived_at.is_some()
                    || !self
                        .tools_for(&agent)
                        .await
                        .iter()
                        .any(|tool| tool.name == "run_next")
                {
                    return Err(CoreError::Conflict(
                        "the lead's access changed while the next round was scheduled".into(),
                    ));
                }
            }
            if let Some(open) = self
                .store
                .list_runs()
                .await?
                .into_iter()
                .find(|r| r.work_id == Some(id) && !r.status.is_terminal())
            {
                return Err(CoreError::Conflict(format!(
                    "work {id} already has open run {} ({})",
                    open.id, open.title
                )));
            }
        }
        let previous = self
            .store
            .list_runs()
            .await?
            .into_iter()
            .find(|r| work_id.is_some() && r.work_id == work_id);
        let planner = self.store.get_agent(&AgentKey::Id(new.planner)).await?;
        self.store
            .get_agent(&AgentKey::Id(new.config.worker))
            .await?;
        for extra in [new.config.escalate, new.config.reviewer]
            .into_iter()
            .flatten()
        {
            self.store.get_agent(&AgentKey::Id(extra)).await?;
        }
        if new.request.trim().is_empty() {
            return Err(CoreError::Conflict("the request is empty".into()));
        }
        // The planner's workspace, not where it works now (a run's checkout, say).
        let repo = new
            .repo
            .clone()
            .unwrap_or_else(|| planner.home().to_path_buf());
        let run_node = planner
            .node
            .as_deref()
            .map(str::trim)
            .filter(|n| !n.is_empty() && !n.eq_ignore_ascii_case("local"))
            .map(str::to_owned);
        let run_worktrees_root = if let Some(node_id) = run_node.as_deref() {
            let resolver = self.node_workspaces.get().ok_or_else(|| {
                CoreError::Unsupported(format!(
                    "远程节点 {node_id:?} 暂未配置工作区解析器，无法启动 Work/Run"
                ))
            })?;
            Some(resolver.worktrees_root(node_id).await?)
        } else {
            None
        };
        let ws = self.ws_for_node(run_node.as_deref());
        let mut new = new;
        let team = self.gather_team(&new.config, &repo).await?;
        new.config.team = team.iter().map(|a| a.id).collect();
        // The layers one flag used to carry (docs/tasks/LEAD.md §11): a directory outside
        // version control has its lead and its work in it; a repository follows the
        // person's choice. `in_place` stays the flag runs were recorded with: a directory
        // with no branch of the hub's at all.
        let versioned = ws.versioned(&repo).await;
        let mode = if versioned {
            match new.lead_place {
                LeadPlace::InPlace => RunMode::in_place(WorkspaceVcs::Git),
                LeadPlace::Worktree => RunMode::worktree(),
            }
        } else {
            RunMode::in_place(WorkspaceVcs::None)
        };
        let in_place = mode.vcs == WorkspaceVcs::None;
        let base_branch = if let Some(old) = previous.as_ref().filter(|r| r.works_in_checkout()) {
            let tasks = self.store.list_tasks(old.id).await?;
            if !from_base
                && old.landed.is_none()
                && matches!(old.status, RunStatus::Completed | RunStatus::Failed)
                && self.has_changes(old, &tasks).await?
            {
                old.branch.clone()
            } else {
                self.round_base(old).await?.0
            }
        } else if !versioned {
            String::new()
        } else if let Some(base) = new.base_branch.clone() {
            base
        } else {
            ws.current_branch(&repo).await?
        };
        let id = RunId::new();
        let now = Utc::now();
        let mut run = Run {
            origin_chat_id: new.origin_chat_id,
            work_id,
            continuation: None,
            landed: None,
            summary: None,
            checks: Vec::new(),
            checks_state: None,
            id,
            title: new.title.unwrap_or_else(|| first_line(&new.request, 60)),
            request: new.request,
            planner: planner.id,
            status: RunStatus::Planning,
            config: new.config,
            repo: repo.clone(),
            node: run_node,
            worktrees_root: run_worktrees_root,
            base_branch: base_branch.clone(),
            branch: if !versioned || mode.lead == LeadPlace::InPlace {
                // In place, the person's own branch is the branch: the hub makes none.
                String::new()
            } else if let Some(old) = &previous {
                format!(
                    "crossagents/{}-round-{}",
                    self.integration_key(old),
                    short(id)
                )
            } else {
                format!("crossagents/{}", short(id))
            },
            in_place,
            mode: Some(mode),
            note: None,
            plan: Vec::new(),
            lead_note: previous.as_ref().and_then(|r| r.lead_note.clone()),
            checks_snapshot: None,
            created_at: now,
            updated_at: now,
        };
        if versioned && !run.branch.is_empty() {
            let original = run.branch.clone();
            let mut suffix = 2;
            while ws.has_branch(&repo, &run.branch).await {
                run.branch = format!("{original}-{suffix}");
                suffix += 1;
            }
        }
        // A directory without version control is one place, so one task at a time there. A
        // lead in place in a repository dispatches workers into worktrees of their own (P3),
        // so its tasks may run side by side as any run's do.
        run.config.max_parallel =
            if mode.lead == LeadPlace::InPlace && mode.vcs == WorkspaceVcs::None {
                1
            } else {
                run.config.max_parallel.max(1)
            };
        run.config.max_attempts = run.config.max_attempts.max(1);
        let reused = if let Some(old) = previous.as_ref().filter(|old| old.works_in_checkout()) {
            ws.dir_exists(&self.integration_path(old)).await
        } else {
            false
        };
        let previous_home = reused;
        if reused {
            // Claim the same session before touching its checkout. No place/copy is needed.
            self.lead_self(&run, &planner, restore, source.is_some())
                .await?;
            if let Err(err) = self
                .switch_round(ws.as_ref(), &self.integration_path(&run), &run.branch, &base_branch)
                .await
            {
                self.store.release_agent(planner.id, run.id).await?;
                return Err(err);
            }
        } else if mode.lead == LeadPlace::Worktree {
            self.ws_for(&run)
                .create(
                    &repo,
                    &run.branch,
                    &base_branch,
                    &self.integration_path(&run),
                )
                .await?;
        }
        // What the project says a fresh checkout needs before anyone works in it
        // (dependencies, docs/tasks/TOOLCHAIN.md §7). A reused checkout and a run whose lead
        // works in the person's own directory are not fresh: nothing to prepare, and nothing
        // of the hub's to run there (docs/tasks/LEAD.md §4).
        let setup = if mode.lead == LeadPlace::InPlace || reused || run.node.is_some() {
            None
        } else {
            Some(
                crate::setup::prepare(
                    &self.integration_path(&run),
                    &self.config.worktrees,
                    &self.config.locks,
                    self.config.shims.as_deref(),
                )
                .await,
            )
        };
        // The lead works in the run's own checkout: what it changes stays on the run branch
        // until it is landed (docs/tasks/W1.md §4.1). In place, it works where it is: the
        // agent itself, claimed as it is, no copy and no move (docs/tasks/LEAD.md §4).
        let _dir_guard = if mode.lead == LeadPlace::InPlace {
            // Read the directory's occupancy and record this run in it as one step, so that
            // a second run for the same checkout cannot find it free meanwhile.
            let guard = Some(self.dir_gate(&repo).await);
            self.dir_free(&repo, None).await?;
            guard
        } else {
            None
        };
        let lead = if mode.lead == LeadPlace::InPlace {
            self.claim_in_place(&run, &planner).await
        } else if reused {
            Ok((planner.clone(), false))
        } else if (previous.is_some() && previous_home) || fresh == Some(false) {
            self.lead_self(&run, &planner, restore, source.is_some())
                .await
        } else if fresh == Some(true) {
            self.copy_lead(&planner, run.id, &self.integration_path(&run))
                .await
        } else {
            self.lead_in(&planner, run.id, &self.integration_path(&run))
                .await
        };
        let (lead, copied) = match lead {
            Ok(lead) => lead,
            Err(err) => {
                if !in_place && !reused {
                    self.remove_integration(&run).await;
                }
                return Err(err);
            }
        };
        run.planner = lead.id;
        if copied {
            run.lead_note = Some(COPIED_LEAD_NOTE.into());
        }
        if let Err(err) = self.store.insert_run(&run).await {
            if reused {
                self.store.release_agent(planner.id, run.id).await?;
            } else {
                self.let_go_run(run.id).await;
            }
            return Err(err);
        }
        self.publish(EventKind::RunCreated {
            run: Box::new(run.clone()),
        })
        .await;
        if let Some(id) = work_id {
            let mut work = self.store.get_work(id).await?;
            work.lead = run.planner;
            work.updated_at = Utc::now();
            self.store.update_work(&work).await?;
            self.publish(EventKind::WorkUpdated { work }).await;
        }
        // The request is the person's; the roster and ids are facts the lead needs.
        let mut sessions = self.sessions_section(&run.repo, run.planner).await;
        let rounds: Vec<_> = self
            .store
            .list_runs()
            .await?
            .into_iter()
            .filter(|r| work_id.is_some() && r.work_id == work_id && r.id != run.id)
            .take(5)
            .collect();
        sessions.push_str(&brief::previous_rounds(&rounds));
        let checkout = self.integration_path(&run);
        let env = crate::workspace::worktree_run_env(&self.config.worktrees, &checkout);
        // A round the lead started itself is not a message from the person: what they said is
        // already in the conversation.
        let kickoff_from = if source.is_some() {
            MessageSource::Orchestrator {
                run_id: run.id,
                task_id: None,
            }
        } else {
            MessageSource::Human
        };
        // What each teammate did well, by its own and its sessions' merged tasks.
        let strengths = match self.store.list_agents().await {
            Ok(all) => crate::relations::strengths(self.store.as_ref(), &all)
                .await
                .unwrap_or_default(),
            Err(_) => Default::default(),
        };
        let kickoff_checks = ws.read_checks(&checkout).await;
        let mut kickoff_text = brief::kickoff(
            &run,
            &team,
            run.config.worker,
            &kickoff_checks,
            env.as_ref(),
            &sessions,
            &strengths,
        );
        // A round the lead asked for starts from its previous round's handoff: the facts a new
        // session starts from, read from the hub's records (brief::handoff).
        if let Some((previous, _)) = source {
            let handoff = match self.carryover(previous).await {
                Ok(carry) => brief::handoff(&run.request, &carry),
                Err(err) => format!(
                    "\n\nHandoff: the hub could not read round {previous}'s records ({err}); look at it before you continue."
                ),
            };
            kickoff_text.push_str(&handoff);
        }
        // A checkout the hub could not prepare says so in the kickoff, not only in a log
        // (docs/tasks/TOOLCHAIN.md §7).
        if let Some(note) = setup.as_ref().and_then(crate::setup::Prepared::note) {
            kickoff_text.push_str("\n\n");
            kickoff_text.push_str(&note);
        }
        let kickoff = Envelope {
            attachments: new.attachments,
            ..Envelope::new(kickoff_from, kickoff_text)
        };
        // If the run configures automatic phase model switching, put the lead on its planning
        // model before delivering the kickoff turn.
        self.apply_lead_phase_model(&run, LeadPhase::Plan).await;
        let host = self.host.clone();
        let lead = run.planner;
        // A round the lead asked for opens a new session. The lead is idle when the round
        // starts from a scheduled run_next; in the direct path the turn that asked is still
        // running, so the renewal waits for it. Subscribed before the spawn, so no turn end is
        // missed between the two.
        let renewal = source
            .is_some()
            .then(|| (self.bus.subscribe(), self.round_wait_limit()));
        tokio::spawn(async move {
            if let Some((events, limit)) = renewal {
                let _ = renew_for_round(host.as_ref(), events, lead, limit).await;
            }
            if let Err(err) = host.send_envelope(lead, kickoff, false).await {
                tracing::warn!(agent = %lead, error = %err, "cannot deliver the kickoff");
            }
        });
        Ok(run)
    }

    /// What a round handed on from `previous` carries (`brief::handoff`): its records, and the
    /// team's constraints as the team note holds them.
    async fn carryover(&self, previous: RunId) -> Result<brief::Carryover, CoreError> {
        let previous = self.store.get_run(previous).await?;
        let constraints = self
            .store
            .get_note(NoteScope::Team, None, brief::CONSTRAINTS_NOTE)
            .await?
            .map(|note| note.text);
        let sorted = self.store.list_triage(previous.id).await?;
        let issues = self
            .store
            .list_notes(NoteScope::Run, Some(previous.id), ISSUE_PREFIX)
            .await?
            .into_iter()
            .filter(|note| !sorted.iter().any(|t| t.issue.key == note.key))
            .map(|note| (note.key, note.text))
            .collect();
        // Open questions only: a notice is for reading, and nothing waits on it.
        let waiting = self
            .store
            .list_human_items(true)
            .await?
            .into_iter()
            .filter(|item| item.run_id == Some(previous.id) && item.kind == HumanItemKind::Question)
            .map(|item| item.text)
            .collect();
        Ok(brief::Carryover {
            previous,
            constraints,
            issues,
            waiting,
        })
    }

    /// Advisory snapshot: only claim_agent provides exclusion. Chat does not claim;
    /// availability can change between this check and delivery.
    pub async fn chat_available(&self, agent: &Agent) -> Result<(), CoreError> {
        if let Some(claim) = self.store.claim_of(agent.id).await? {
            return Err(CoreError::Conflict(self.held_by(agent, &claim).await));
        }
        Ok(())
    }

    /// Workspace sessions in recent-use order, with advisory availability for a lead.
    pub async fn session_candidates(
        &self,
        repo: &Path,
    ) -> Result<Vec<SessionCandidate>, CoreError> {
        let mut result = Vec::new();
        let needs_move = self.workspaces.versioned(repo).await;
        for s in self.workspace_sessions(repo, None).await? {
            // What blocks use comes first, so a session that is both busy and archived reads
            // as busy: restoring it would not help.
            let reason = if s.busy_with.is_some() {
                Some(NotReady::Busy)
            } else if needs_move && !self.host.can_move(&s.agent).await {
                Some(NotReady::CannotMove)
            } else if s.agent.archived_at.is_some() {
                Some(NotReady::Archived)
            } else {
                None
            };
            result.push(SessionCandidate {
                agent: s.agent,
                state: s.state.to_owned(),
                busy_with: s.busy_with,
                last_execution: s.last,
                reason,
            });
        }
        Ok(result)
    }

    /// The standalone chats, each in its own directory under `chats`, newest first: where
    /// "carry on that chat" is picked from when no workspace is chosen. A chat never moves,
    /// so only a run holding it or its archive stands in the way.
    pub async fn chat_candidates(&self, chats: &Path) -> Result<Vec<SessionCandidate>, CoreError> {
        let mut result = Vec::new();
        for agent in self.store.list_agents().await? {
            if !agent.home().starts_with(chats) {
                continue;
            }
            let claim = self.store.claim_of(agent.id).await?;
            let busy_with = match &claim {
                Some(claim) => Some(self.held_by(&agent, claim).await),
                None => None,
            };
            let (state, reason) = match (&busy_with, agent.archived_at) {
                (Some(_), _) => ("busy", Some(NotReady::Busy)),
                (None, Some(_)) => ("archived", Some(NotReady::Archived)),
                (None, None) => ("idle", None),
            };
            result.push(SessionCandidate {
                agent,
                state: state.to_owned(),
                busy_with,
                last_execution: None,
                reason,
            });
        }
        result.sort_by_key(|c| std::cmp::Reverse(c.agent.created_at));
        Ok(result)
    }

    /// The run's lead, working in `dir` (docs/tasks/S1.md §3.2): `planner` itself, held for
    /// the run and moved in with its conversation, when its driver resumes a session in
    /// another directory (or it never started one). Else a copy, which starts without that
    /// conversation: `true` then. Busy when `planner` works for another run or is answering
    /// a person.
    async fn lead_in(
        &self,
        planner: &Agent,
        run: RunId,
        dir: &Path,
    ) -> Result<(Agent, bool), CoreError> {
        let never_started = planner.status == AgentStatus::Stopped
            && self.store.last_session_id(planner.id).await?.is_none();
        if never_started || self.host.can_move(planner).await {
            self.claim(planner, run, None, ClaimRole::Lead, false)
                .await?;
            if let Err(err) = self.host.place(planner.id, dir, true).await {
                let _ = self.store.release_agent(planner.id, run).await;
                return Err(err);
            }
            let lead = self.store.get_agent(&AgentKey::Id(planner.id)).await?;
            return Ok((lead, false));
        }
        self.copy_lead(planner, run, dir).await
    }

    async fn lead_self(
        &self,
        run: &Run,
        planner: &Agent,
        restore: bool,
        allow_serving_person: bool,
    ) -> Result<(Agent, bool), CoreError> {
        let same_checkout = planner.cwd == self.integration_path(run);
        let continuing = same_checkout
            && run.work_id.is_some()
            && self.store.list_runs().await?.iter().any(|old| {
                old.work_id == run.work_id && old.planner == planner.id && old.status.is_terminal()
            });
        self.may_take_self_with_move(run, planner, restore, !run.in_place && !same_checkout)
            .await?;
        if !allow_serving_person && self.host.serving_person(planner.id).await {
            return Err(CoreError::Busy(format!(
                "{} is answering a person, or a person's message waits for it: try again later",
                planner.name
            )));
        }
        let copied_lead = continuing
            && run
                .lead_note
                .as_deref()
                .is_some_and(|n| n.contains(COPIED_LEAD_NOTE));
        self.claim(planner, run.id, None, ClaimRole::Lead, copied_lead)
            .await?;
        if planner.archived_at.is_some()
            && let Err(err) = self.host.restore_agent(planner.id).await
        {
            let _ = self.store.release_agent(planner.id, run.id).await;
            return Err(err);
        }
        if !run.in_place
            && !same_checkout
            && let Err(err) = self
                .host
                .place(planner.id, &self.integration_path(run), true)
                .await
        {
            let _ = self.store.release_agent(planner.id, run.id).await;
            let _ = self.host.send_home(planner.id).await;
            return Err(err);
        }
        Ok((
            self.store.get_agent(&AgentKey::Id(planner.id)).await?,
            false,
        ))
    }

    async fn copy_lead(
        &self,
        planner: &Agent,
        run: RunId,
        dir: &Path,
    ) -> Result<(Agent, bool), CoreError> {
        let mut config = planner.config.clone();
        // Its own execution identity, not a standalone conversation or the parent's recruit.
        if let Some(map) = config.as_object_mut() {
            map.remove("spawned_by_agent");
        }
        if !config.is_object() {
            config = serde_json::json!({});
        }
        config["spawned_by_run"] = serde_json::json!(run);
        let copy = self
            .host
            .spawn_agent(Agent {
                id: AgentId::new(),
                // A made-up person's name.
                name: String::new(),
                name_source: crossagents_core::NameSource::Generated,
                role: Role::Planner,
                cwd: dir.to_path_buf(),
                config,
                status: AgentStatus::Stopped,
                created_at: Utc::now(),
                topic: None,
                archived_at: None,
                home: planner.home().to_path_buf(),
                ..planner.clone()
            })
            .await?;
        // Made for this run: an execution session of it, archived when the run lets go.
        self.claim(&copy, run, None, ClaimRole::Lead, true).await?;
        Ok((copy, true))
    }

    /// The run's team: the given teammates, any session at all, or else the workspace's
    /// sessions made as workers or reviewers (clones live in worktrees, so they are not picked
    /// up). Chat sessions are left out of that default only to keep the roster short: the
    /// kickoff lists them as the workspace's sessions, and the lead may name any of them. The
    /// run's worker and reviewer always belong to it, first.
    async fn gather_team(&self, config: &RunConfig, repo: &Path) -> Result<Vec<Agent>, CoreError> {
        let mut team: Vec<Agent> = Vec::new();
        let mut add = |agent: Agent| {
            if !team.iter().any(|a| a.id == agent.id) {
                team.push(agent);
            }
        };
        for id in [Some(config.worker), config.reviewer].into_iter().flatten() {
            let agent = self.store.get_agent(&AgentKey::Id(id)).await?;
            // No worker was given, so tasks default to copies of the lead: it is not a
            // teammate the lead assigns to.
            if agent.role != Role::Planner {
                add(agent);
            }
        }
        if config.team.is_empty() {
            for agent in self.store.list_agents().await? {
                // The workspace's own sessions, not the executions runs started in it.
                let execution = matches!(
                    self.store.claim_of(agent.id).await?,
                    Some(claim) if claim.fresh
                );
                if agent.role != Role::Planner
                    && agent.home() == repo
                    && agent.archived_at.is_none()
                    && !execution
                {
                    add(agent);
                }
            }
        } else {
            for id in &config.team {
                add(self.store.get_agent(&AgentKey::Id(*id)).await?);
            }
        }
        Ok(team)
    }

    /// The run's teammates. Runs created before teams existed have just their worker and
    /// reviewer.
    pub(crate) async fn team_of(&self, run: &Run) -> Result<Vec<Agent>, CoreError> {
        let ids: Vec<AgentId> = if run.config.team.is_empty() {
            [Some(run.config.worker), run.config.reviewer]
                .into_iter()
                .flatten()
                .collect()
        } else {
            run.config.team.clone()
        };
        let mut team = Vec::new();
        for id in ids {
            // A teammate removed since the run started is simply no longer assignable.
            if let Ok(agent) = self.store.get_agent(&AgentKey::Id(id)).await {
                team.push(agent);
            }
        }
        Ok(team)
    }

    /// Resolves each planned task's `assignee` and `reviewer` to sessions: for a new execution
    /// session (`fresh`, the default) a teammate or any other session to copy, or, with
    /// `fresh: false`, any session of the run's workspace that may work on it itself
    /// (docs/tasks/S1.md §3.3). A session's role is how it was made, not what it may do: a
    /// chat session (a `planner`) can review or take a task like anyone.
    pub(crate) async fn resolve_assignments(
        &self,
        run: &Run,
        tasks: &[PlannedTask],
    ) -> Result<Vec<(Option<AgentId>, Option<AgentId>)>, CoreError> {
        let team = self.team_of(run).await?;
        let mut problems = Vec::new();
        let mut resolved = Vec::new();
        for t in tasks {
            let worker = self
                .pick(
                    run,
                    &team,
                    &t.key,
                    t.assignee.as_deref(),
                    Role::Worker,
                    t.fresh,
                    t.restore,
                    &mut problems,
                )
                .await;
            let reviewer = self
                .pick(
                    run,
                    &team,
                    &t.key,
                    t.reviewer.as_deref(),
                    Role::Reviewer,
                    t.reviewer_fresh,
                    false,
                    &mut problems,
                )
                .await;
            if let Ok(agent) = self
                .store
                .get_agent(&AgentKey::Id(worker.unwrap_or(run.config.worker)))
                .await
                && let Some(reason) = self
                    .unusable_agent(&agent, Some(&run.config.policy))
                    .await?
            {
                problems.push(format!("task {:?}: {}: {reason}", t.key, agent.name));
            }
            resolved.push((worker, reviewer));
        }
        if problems.is_empty() {
            Ok(resolved)
        } else {
            Err(CoreError::Conflict(format!(
                "the plan is invalid:\n{}",
                problems.join("\n")
            )))
        }
    }

    /// One assignment of [`Self::resolve_assignments`]; what is wrong goes in `problems`.
    #[allow(clippy::too_many_arguments)]
    async fn pick(
        &self,
        run: &Run,
        team: &[Agent],
        task: &str,
        name: Option<&str>,
        role: Role,
        fresh: bool,
        restore: bool,
        problems: &mut Vec<String>,
    ) -> Option<AgentId> {
        let field = if role == Role::Worker {
            "assignee"
        } else {
            "reviewer"
        };
        let Some(name) = name else {
            if !fresh {
                problems.push(format!(
                    "task {task:?}: fresh: false needs {field}: the session that works on it itself"
                ));
            }
            return None;
        };
        if fresh {
            if let Some(agent) = team.iter().find(|a| a.name == name) {
                return Some(agent.id);
            }
            // A new execution session copies the named one's model and login: any session will do.
            if let Ok(agent) = self.store.get_agent(&AgentKey::Name(name.to_owned())).await {
                return Some(agent.id);
            }
            let known: Vec<&str> = team.iter().map(|a| a.name.as_str()).collect();
            problems.push(format!(
                "task {task:?}: no session named {name:?} for {field} (team: {}; agent_list lists the rest)",
                if known.is_empty() {
                    "none".to_owned()
                } else {
                    known.join(", ")
                }
            ));
            return None;
        }
        // The session itself: any of the workspace's, archived ones too.
        match self.store.get_agent(&AgentKey::Name(name.to_owned())).await {
            Ok(agent) => match self.may_take_self(run, &agent, restore).await {
                Ok(()) => Some(agent.id),
                Err(CoreError::Conflict(why)) => {
                    problems.push(format!("task {task:?}: {why}"));
                    None
                }
                Err(err) => {
                    problems.push(format!("task {task:?}: {err}"));
                    None
                }
            },
            Err(_) => {
                problems.push(format!(
                    "task {task:?}: no session named {name:?} (agent_list lists them)"
                ));
                None
            }
        }
    }

    /// The newest run in `Planning` led by `planner`.
    async fn planning_run_of(&self, planner: AgentId) -> Result<Run, CoreError> {
        let led: Vec<Run> = self
            .store
            .list_runs()
            .await?
            .into_iter()
            .filter(|r| r.planner == planner && !r.status.is_terminal())
            .collect();
        if let Some(run) = led.iter().find(|r| r.status == RunStatus::Planning) {
            return Ok(run.clone());
        }
        if led.is_empty() {
            // A planner the person talks to in a chat.
            return Err(CoreError::Conflict(
                "you lead no run: this is a conversation with the person. Do the work here yourself or bring in teammates (agent_spawn, agent_send), or propose a Work on a branch of its own with work_start"
                    .into(),
            ));
        }
        Err(CoreError::Conflict(
            "you have no run waiting for a plan".into(),
        ))
    }

    pub(crate) async fn submit_plan(
        &self,
        caller: &Agent,
        tasks: Vec<PlannedTask>,
    ) -> Result<Run, CoreError> {
        let run = self.planning_run_of(caller.id).await?;
        let _guard = self.lock(run.id).await;
        let mut run = self.store.get_run(run.id).await?;
        if run.status != RunStatus::Planning {
            return Err(CoreError::Conflict(
                "the run is no longer waiting for a plan".into(),
            ));
        }
        plan::validate(&tasks)
            .map_err(|problems| CoreError::Conflict(format!("the plan is invalid:\n{problems}")))?;
        // A handoff that names nothing, or a step the stage gate could never release, is
        // refused here, before anything of it takes effect (multica §2.12).
        self.check_routes(&tasks)
            .await
            .map_err(|problems| CoreError::Conflict(format!("the plan is invalid:\n{problems}")))?;
        self.resolve_assignments(&run, &tasks).await?;
        let keys = tasks.iter().map(|t| t.key.clone()).collect();
        run.plan = tasks;
        run.note = None;
        self.set_run_status(&mut run, RunStatus::AwaitingApproval, None)
            .await?;
        self.publish(EventKind::RunPlanSubmitted {
            id: run.id,
            tasks: keys,
        })
        .await;
        if run.config.auto_approves() {
            self.approve_locked(&mut run, &[]).await?;
        }
        Ok(run)
    }

    pub async fn approve(&self, id: RunId, approval: Approval) -> Result<Run, CoreError> {
        let _guard = self.lock(id).await;
        let mut run = self.store.get_run(id).await?;
        if run.status != RunStatus::AwaitingApproval {
            return Err(CoreError::Conflict(format!(
                "run is {:?}, not awaiting approval",
                run.status
            )));
        }
        let changes = self.settle(&mut run, approval).await?;
        self.approve_locked(&mut run, &changes).await?;
        Ok(run)
    }

    /// Applies the person's choices to the run before its tasks are created; returns what
    /// differs from the plan and the run's settings, for the lead. A worker picked for a task
    /// joins the team, so it is assignable like the plan's own picks.
    async fn settle(&self, run: &mut Run, approval: Approval) -> Result<Vec<String>, CoreError> {
        let mut changes = Vec::new();
        if let Some(policy) = approval.policy {
            changes.extend(policy_changes(&run.config.policy, &policy));
            run.config.policy = policy;
        }
        if let Some(n) = approval.max_parallel {
            let n = if run.leads_in_place() && !run.versioned() {
                1
            } else {
                n.max(1)
            };
            if n != run.config.max_parallel {
                changes.push(format!("at most {n} task(s) run at a time"));
            }
            run.config.max_parallel = n;
        }
        for (key, worker) in approval.assignees {
            let Some(index) = run.plan.iter().position(|t| t.key == key) else {
                return Err(CoreError::Conflict(format!("the plan has no task {key:?}")));
            };
            let name = match worker {
                None => None,
                Some(id) => {
                    let agent = self.store.get_agent(&AgentKey::Id(id)).await?;
                    if run.config.team.is_empty() {
                        // Runs created before teams existed: make the implicit team explicit
                        // (a lead standing in as the default worker is no teammate).
                        for id in [Some(run.config.worker), run.config.reviewer]
                            .into_iter()
                            .flatten()
                        {
                            let mate = self.store.get_agent(&AgentKey::Id(id)).await;
                            if mate.is_ok_and(|m| m.role != Role::Planner) {
                                run.config.team.push(id);
                            }
                        }
                    }
                    if !run.config.team.contains(&agent.id) {
                        run.config.team.push(agent.id);
                    }
                    Some(agent.name)
                }
            };
            if run.plan[index].assignee != name {
                let who =
                    |n: &Option<String>| n.clone().unwrap_or_else(|| "the default worker".into());
                changes.push(format!(
                    "#{key} goes to {} (your plan said {})",
                    who(&name),
                    who(&run.plan[index].assignee)
                ));
            }
            run.plan[index].assignee = name;
        }
        Ok(changes)
    }

    /// Creates the plan's tasks and starts them. The lead hears who does each task, and
    /// `changes`: what the person changed when approving.
    async fn approve_locked(&self, run: &mut Run, changes: &[String]) -> Result<(), CoreError> {
        if run.status != RunStatus::AwaitingApproval {
            return Err(CoreError::Conflict(format!(
                "run is {:?}, not awaiting approval",
                run.status
            )));
        }
        let now = Utc::now();
        let assignments = self.resolve_assignments(run, &run.plan).await?;
        let mut who = Vec::new();
        for (planned, (worker_template, _)) in run.plan.iter().zip(&assignments) {
            let template = worker_template.unwrap_or(run.config.worker);
            let name = match self.store.get_agent(&AgentKey::Id(template)).await {
                Ok(agent) => format!(
                    "{} ({})",
                    agent.name,
                    agent.model.as_deref().unwrap_or(&agent.plugin)
                ),
                Err(_) => "the default worker".into(),
            };
            // A new execution session of the template does it, unless the plan names the
            // session itself; the session's name comes when the task is handed out.
            if planned.fresh {
                who.push(format!(
                    "#{} 由模板 {name} 派生的新执行会话执行",
                    planned.key
                ));
            } else {
                who.push(format!("#{} 由 {name} 本人执行", planned.key));
            }
        }
        for (planned, (worker_template, reviewer_template)) in run.plan.iter().zip(assignments) {
            let task = Task {
                id: TaskId::new(),
                run_id: run.id,
                key: planned.key.clone(),
                title: planned.title.clone(),
                spec: planned.spec.clone(),
                depends_on: planned.depends_on.clone(),
                assignee: None,
                reviewer: None,
                worker_template,
                reviewer_template,
                worker_fresh: planned.fresh,
                worker_restore: planned.restore,
                reviewer_fresh: planned.reviewer_fresh,
                status: TaskStatus::Pending,
                attempts: 0,
                runs: Vec::new(),
                escalated: false,
                nudges: 0,
                branch: None,
                worktree: None,
                report: TaskReport::default(),
                issuer: Some(run.planner),
                progress: None,
                handoffs: Vec::new(),
                parent: None,
                created_at: now,
                updated_at: now,
            };
            self.store.insert_task(&task).await?;
        }
        // `spec.next` says which step follows which (multica §2.12): the step it names waits
        // for the task that names it, so the plan writes the workflow once.
        self.link_next(run).await?;
        self.set_run_status(run, RunStatus::Running, None).await?;
        self.apply_lead_phase_model(run, LeadPhase::Coordinate)
            .await;
        let mut text = format!(
            "The plan of run {} was approved: {} task(s) start as their dependencies allow.
Who does each task: {}
The name of each execution session (the one to message) comes in a notice when its task is handed out.",
            run.id,
            run.plan.len(),
            who.join(", ")
        );
        if !changes.is_empty() {
            text.push_str(&format!(
                "
The person changed: {}",
                changes.join("; ")
            ));
        }
        self.notice(
            run.planner,
            &format!("run:{}", run.id),
            &text,
            NoticeClass::Decide,
        )
        .await;
        self.schedule(run).await
    }

    pub async fn reject(&self, id: RunId, reason: String) -> Result<Run, CoreError> {
        let _guard = self.lock(id).await;
        let mut run = self.store.get_run(id).await?;
        if run.status != RunStatus::AwaitingApproval {
            return Err(CoreError::Conflict(format!(
                "run is {:?}, not awaiting approval",
                run.status
            )));
        }
        run.plan.clear();
        self.set_run_status(&mut run, RunStatus::Planning, Some(reason.clone()))
            .await?;
        self.apply_lead_phase_model(&run, LeadPhase::Plan).await;
        // The person's words, as they wrote them.
        self.deliver(
            run.planner,
            MessageSource::Human,
            format!(
                "The plan of run {} was not approved:
{}",
                run.id,
                reason.trim()
            ),
        );
        Ok(run)
    }

    pub async fn cancel(&self, id: RunId) -> Result<Run, CoreError> {
        // A verification still running is using its checkout, and cancelling would pull it out
        // from under the checks (docs/TODO.md §九 ①). Read before the run's lock and return:
        // waiting for the verification to end while holding that lock would deadlock with the
        // result being written back, which needs the same lock.
        let verifying: Vec<String> = self
            .store
            .list_tasks(id)
            .await?
            .into_iter()
            .filter(|t| t.status == TaskStatus::Verifying)
            .map(|t| t.key)
            .collect();
        if !verifying.is_empty() {
            return Err(CoreError::Conflict(format!(
                "#{} is still being verified; its checks' result arrives as a message - wait for it, then cancel the run",
                verifying.join(", #")
            )));
        }
        let _guard = self.lock(id).await;
        let mut run = self.store.get_run(id).await?;
        if run.status.is_terminal() {
            return Err(CoreError::Conflict(format!(
                "run is already {:?}",
                run.status
            )));
        }
        for mut task in self.store.list_tasks(id).await? {
            if task.status.is_terminal() {
                continue;
            }
            crossagents_core::Handoff::end(
                &mut task.handoffs,
                task.assignee,
                crossagents_core::HandoffOutcome::Cancelled,
            );
            let released = self.release_agents(&mut task).await;
            self.cleanup_worktree(&run, &task, false, released.is_empty())
                .await;
            task.report.failure = Some("run cancelled".into());
            crate::attempts::close_open(
                &mut task,
                TaskRunOutcome::Cancelled,
                Some("the run was cancelled".into()),
            );
            self.transition(&mut task, TaskStatus::Cancelled).await?;
        }
        if run.work_id.is_some() {
            // Cancellation ends the work, not the group's session or checkout. Preserve
            // its edits on its own branch before a next round switches back to the base.
            self.host.stop_agent(run.planner).await?;
            self.commit_lead(&run, &format!("crossagents: {} (cancelled)", run.title))
                .await?;
            self.store.release_agent(run.planner, id).await?;
            self.let_go_run(id).await;
        } else {
            // Ungrouped runs retain their existing cancellation lifecycle.
            let (_, problems) = self.let_go_run(id).await;
            if problems.is_empty()
                && self
                    .checkout_unused(&run, &self.integration_path(&run))
                    .await?
            {
                self.remove_integration(&run).await;
            }
        }
        self.set_run_status(&mut run, RunStatus::Cancelled, Some("cancelled".into()))
            .await?;
        Ok(run)
    }

    /// Switches the run's lead to the model configured for `phase` in `run.config.policy.lead_models`,
    /// when set and different from the lead's current model. Failures are logged and noted without
    /// blocking the run transition.
    pub(crate) async fn apply_lead_phase_model(&self, run: &Run, phase: LeadPhase) {
        let Some(target) = run
            .config
            .policy
            .lead_models
            .as_ref()
            .and_then(|m| m.model_for(phase))
        else {
            return;
        };
        let current = match self.store.get_agent(&AgentKey::Id(run.planner)).await {
            Ok(agent) => agent.model,
            Err(err) => {
                tracing::warn!(run = %run.id, lead = %run.planner, error = %err, "cannot read lead before phase model switch");
                return;
            }
        };
        if current.as_deref() == Some(target) {
            return;
        }
        let phase_name = match phase {
            LeadPhase::Plan => "planning",
            LeadPhase::Coordinate => "coordination",
            LeadPhase::Verify => "verification & landing",
        };
        match self.host.set_model(run.planner, Some(target.to_owned())).await {
            Ok(_) => {
                tracing::info!(
                    run = %run.id,
                    lead = %run.planner,
                    phase = phase_name,
                    model = target,
                    "switched lead model for run phase"
                );
                let _ = self
                    .host
                    .tell_later(
                        run.planner,
                        &format!("run:{}:phase_model", run.id),
                        &format!("Lead model switched to `{target}` for {phase_name}."),
                    )
                    .await;
            }
            Err(err) => {
                tracing::warn!(
                    run = %run.id,
                    lead = %run.planner,
                    phase = phase_name,
                    model = target,
                    error = %err,
                    "phase model switch failed; keeping current lead model"
                );
                let _ = self
                    .host
                    .tell_later(
                        run.planner,
                        &format!("run:{}:phase_model", run.id),
                        &format!(
                            "Could not switch lead model to `{target}` for {phase_name} ({err}); staying on current model."
                        ),
                    )
                    .await;
            }
        }
    }

    // -----------------------------------------------------------------------------------
    // Scheduling

    /// Starts every task that can start; finishes the run when nothing is left.
    pub(crate) async fn schedule(&self, run: &mut Run) -> Result<(), CoreError> {
        self.schedule_reporting(run).await.map(|_| ())
    }

    /// [`Self::schedule`], returning the tasks that could not start because the session
    /// they name to work on them itself would not take them now (`#key: why`). Those stay
    /// pending, their issuer is told, and the next schedule tries again.
    pub(crate) async fn schedule_reporting(&self, run: &mut Run) -> Result<Vec<String>, CoreError> {
        let mut refused = Vec::new();
        if run.status != RunStatus::Running {
            return Ok(refused);
        }
        let tasks = self.store.list_tasks(run.id).await?;
        for blocked in plan::blocked_tasks(&tasks) {
            let mut task = blocked.clone();
            task.report.failure = Some("a dependency failed".into());
            self.transition(&mut task, TaskStatus::Cancelled).await?;
        }
        let tasks = self.store.list_tasks(run.id).await?;
        // A stage whose tasks have all ended wakes the lead, before the next one is
        // released (docs/research/multica.md §2.2, `crate::stage`).
        self.wake_stages(run, &tasks).await?;
        let ready: Vec<Task> = plan::ready_tasks(&tasks, run.config.max_parallel)
            .into_iter()
            .cloned()
            .collect();
        for mut task in ready {
            let itself = !task.worker_fresh && !task.escalated;
            let mut tries = 0u32;
            loop {
                let Err(err) = self.dispatch(run, &mut task).await else {
                    break;
                };
                if itself && task.status == TaskStatus::Pending {
                    refused.push(self.not_started(run, &mut task, err).await?);
                    break;
                }
                let why = format!("cannot start the task: {err}");
                // Offline, a timeout, a directory that could not be prepared: the platform's,
                // and worth another try at once (multica §2.5). Nothing was handed over yet.
                if tries < crate::attempts::MAX_INFRA_RETRIES
                    && task.assignee.is_none()
                    && crate::attempts::start_is_retryable(&why)
                {
                    tries += 1;
                    crate::attempts::record_start_failure(&mut task, &why, true);
                    continue;
                }
                crate::attempts::record_start_failure(&mut task, &why, false);
                self.fail_task(run, &mut task, why).await?;
                // fail_task schedules again.
                return Ok(refused);
            }
        }
        // Every task ended: the lead lands and closes the run (run_land, run_finish).
        let tasks = self.store.list_tasks(run.id).await?;
        if !tasks.is_empty() && tasks.iter().all(|t| t.status.is_terminal()) {
            self.apply_lead_phase_model(run, LeadPhase::Verify).await;
            let merged = tasks
                .iter()
                .filter(|t| t.status == TaskStatus::Merged)
                .count();
            self.notice(
                run.planner,
                &format!("run:{}:ended", run.id),
                &format!(
                    "All {} task(s) of run {} have ended: {merged} merged into {}.",
                    tasks.len(),
                    run.id,
                    self.task_base_branch(run)
                ),
                NoticeClass::RunDone,
            )
            .await;
        }
        Ok(refused)
    }

    /// `task` names a session to work on it itself and that session would not take it now
    /// (docs/tasks/S1.md §3.3): the task stays pending, says why, and its issuer hears it.
    async fn not_started(
        &self,
        run: &Run,
        task: &mut Task,
        err: CoreError,
    ) -> Result<String, CoreError> {
        let why = match err {
            CoreError::Conflict(why) | CoreError::Busy(why) | CoreError::Agent(why) => why,
            other => other.to_string(),
        };
        task.progress = Some(format!("not started: {why}"));
        task.updated_at = Utc::now();
        // Keeps the worktree made for it, for the next try.
        self.store.update_task(task).await?;
        self.notice(
            task.issuer_or(run.planner),
            &format!("task:{}", task.id),
            &format!(
                "Task {} did not start: {why}. It stays pending and is tried again when the run next moves on; or task_assign it (a new execution session by default, or someone else).",
                brief::task_ref(task)
            ),
            NoticeClass::Silent,
        )
        .await;
        Ok(format!("#{}: {why}", task.key))
    }

    pub(crate) async fn dispatch(&self, run: &Run, task: &mut Task) -> Result<(), CoreError> {
        // A lead in the person's directory gives work out from a snapshot and a hub-owned
        // integration worktree: the worker never writes where the lead works (LEAD §5).
        if run.leads_in_place() {
            if !run.versioned() {
                return Err(CoreError::Conflict(
                    "this run's lead works in a directory outside version control: nothing there \
                     can be snapshotted, so the hub gives no task out. Do the work yourself"
                        .into(),
                ));
            }
            self.ensure_inplace_base(run).await?;
        }
        let mut setup = None;
        if task.worktree.is_none() && !run.versioned() {
            task.worktree = Some(run.repo.clone());
        } else if task.worktree.is_none() {
            // A dropped attempt may have left its branch or checkout behind (kept while its
            // agent might still be using it): start beside them, never on top of them.
            let mut name = task.key.clone();
            let mut attempt = 1;
            let (path, branch) = loop {
                let path = worktree_path(self.worktrees_root_for(run), &short(run.id), &name);
                let branch = format!("{}-{name}", self.task_base_branch(run));
                let ws = self.ws_for(run);
                if !ws.dir_exists(&path).await && !ws.has_branch(&run.repo, &branch).await {
                    break (path, branch);
                }
                attempt += 1;
                name = format!("{}-{attempt}", task.key);
            };
            let (base, _) = self.base_of(run, task).await?;
            if base == run.branch {
                // The task starts from what the lead has done so far.
                self.commit_lead(run, &format!("crossagents: {}", run.title))
                    .await?;
            }
            self.ws_for(run)
                .create(&run.repo, &branch, &base, &path)
                .await?;
            // What the project says a fresh worktree needs, before anyone works in it
            // (dependencies, docs/tasks/TOOLCHAIN.md §7).
            setup = Some(
                crate::setup::prepare(
                    &path,
                    &self.config.worktrees,
                    &self.config.locks,
                    self.config.shims.as_deref(),
                )
                .await,
            );
            task.worktree = Some(path);
            task.branch = Some(branch);
        }
        // The teammate the planner picked, else the run's worker; escalation overrides both.
        let assigned = task.worker_template.unwrap_or(run.config.worker);
        let template = if task.escalated {
            run.config.escalate.unwrap_or(assigned)
        } else {
            assigned
        };
        let name = worker_name(run, task, template);
        let left = self.left_by_issuer(run, task).await;
        let (worker, cloned, rerouted) = if !task.worker_fresh && !task.escalated {
            // The session itself, with its conversation (docs/tasks/S1.md §3.3).
            let me = self.store.get_agent(&AgentKey::Id(template)).await?;
            if let Err(err) = self
                .take_self(run, task, &me, ClaimRole::Worker, task.worker_restore)
                .await
            {
                // It could not take its conversation there: that execution failed, and the
                // card says why (docs/tasks/S1.md §3.1).
                if let CoreError::Agent(why) = &err {
                    self.hand_off(
                        run,
                        task,
                        HandoffKind::Assign,
                        left,
                        &me,
                        None,
                        Some(why.clone()),
                    )
                    .await?;
                    if let Some(card) = task.handoffs.last_mut() {
                        card.fresh = false;
                        card.outcome = Some(crossagents_core::HandoffOutcome::Failed);
                    }
                    self.store.update_task(task).await?;
                }
                return Err(err);
            }
            task.progress = None;
            let me = self.store.get_agent(&AgentKey::Id(template)).await?;
            (me, template, None)
        } else {
            // On an account with quota left (docs/tasks/DOGFOOD.md §5).
            self.routed_worker(run, task, template, &name, None).await?
        };
        task.assignee = Some(worker.id);
        task.attempts = 1;
        task.nudges = 0;
        // A worktree the hub could not prepare is written on the task itself, not only in a
        // log line, and goes to the worker with the card (docs/tasks/TOOLCHAIN.md §7).
        let setup_note = setup.as_ref().and_then(crate::setup::Prepared::note);
        if let Some(note) = &setup_note {
            task.progress = Some(first_line(note, 200));
        }
        self.transition(task, TaskStatus::Running).await?;
        let (kind, reason) = if task.escalated {
            let why = rerouted.unwrap_or_else(|| "moved to the run's escalation teammate".into());
            (HandoffKind::Escalate, Some(why))
        } else {
            (HandoffKind::Assign, rerouted)
        };
        // A session started for the task names the teammate it came from.
        let template_name = if cloned == worker.id {
            None
        } else {
            self.name_of(cloned).await
        };
        let card = self
            .hand_off(run, task, kind, left, &worker, template_name, reason)
            .await?;
        // The task as its issuer wrote it, from the issuer.
        let issuer = task.issuer_or(run.planner);
        self.notify_dispatched(issuer, task, &card).await;
        let mut opening = brief::handover(task, &card);
        if let Some(note) = setup_note {
            opening = format!("{opening}\n\n{note}");
        }
        if let Some(pushed) = self.expertise_brief(&worker, task).await {
            opening = format!("{opening}\n\n{pushed}");
        }
        // The run this dispatch starts: the opening message is its turn, and a run that ends
        // without a report is not the task ending (multica §2.4).
        let envelope = self.relay_envelope(issuer, opening);
        crate::attempts::begin(task, Some(worker.id), Some(envelope.id));
        task.updated_at = Utc::now();
        self.store.update_task(task).await?;
        self.send_in_background(worker.id, envelope);
        Ok(())
    }

    /// Tells `to` (the task's issuer) who has the task now, by the name to message it by.
    pub(crate) async fn notify_dispatched(
        &self,
        to: AgentId,
        task: &Task,
        card: &crossagents_core::Handoff,
    ) {
        let line = match &card.template {
            Some(template) => format!(
                "#{} 已派给 {}（来自模板 {template}），给它发消息用这个名字",
                task.key, card.to_name
            ),
            None => format!(
                "#{} 已派给 {}（它本人，带着自己的对话），给它发消息用这个名字",
                task.key, card.to_name
            ),
        };
        let line = match &card.reason {
            Some(reason) => format!("{line}（{reason}）"),
            None => line,
        };
        self.notice(
            to,
            &format!("task:{}:dispatch", task.id),
            &line,
            NoticeClass::Silent,
        )
        .await;
    }

    /// An execution session cloned from a teammate is nobody's recruit: the clone copies the
    /// template's config, recruiting marks included, and those would count it among the
    /// run's or a conversation's recruits. It remembers instead the teammate it came from
    /// (the root template: a clone of a clone points past the session in between) and the
    /// task it was started for.
    pub(crate) async fn unmark_recruit(
        &self,
        mut agent: Agent,
        template: AgentId,
        task_key: &str,
    ) -> Result<Agent, CoreError> {
        use crossagents_core::model::{CLONED_FOR, CLONED_FROM};
        let root = match agent.cloned_from() {
            Some(root) => root,
            None => match self.store.get_agent(&AgentKey::Id(template)).await {
                Ok(t) => t.cloned_from().unwrap_or(t.id),
                Err(_) => template,
            },
        };
        if !agent.config.is_object() {
            agent.config = serde_json::json!({});
        }
        let Some(map) = agent.config.as_object_mut() else {
            return Ok(agent);
        };
        map.remove(crossagents_core::model::SPAWNED_BY_AGENT);
        map.remove("spawned_by_run");
        map.insert(CLONED_FROM.into(), root.to_string().into());
        map.insert(CLONED_FOR.into(), task_key.into());
        self.store
            .update_agent_config(agent.id, &agent.config)
            .await?;
        self.publish(EventKind::AgentUpdated {
            agent: agent.clone(),
        })
        .await;
        Ok(agent)
    }

    /// A new execution session of `template` for `task`, working in `cwd` and held for it
    /// (docs/tasks/S1.md §3.3). Named `name`, or `name-2`… when an earlier one (archived)
    /// has that name.
    pub(crate) async fn fresh_agent(
        &self,
        task: &Task,
        template: AgentId,
        name: &str,
        role: Role,
        cwd: &Path,
    ) -> Result<Agent, CoreError> {
        let name = self.free_name(name).await?;
        let agent = self.host.clone_agent(template, &name, role, cwd).await?;
        let agent = self.unmark_recruit(agent, template, &task.key).await?;
        let claim = if role == Role::Reviewer {
            ClaimRole::Reviewer
        } else {
            ClaimRole::Worker
        };
        self.claim(&agent, task.run_id, Some(task.id), claim, true)
            .await?;
        Ok(agent)
    }

    /// `name`, or `name-2`, `name-3`… when an agent has it: execution sessions are archived,
    /// not deleted, and keep their names.
    pub(crate) async fn free_name(&self, name: &str) -> Result<String, CoreError> {
        let mut candidate = name.to_owned();
        for n in 2..1000 {
            match self
                .store
                .get_agent(&AgentKey::Name(candidate.clone()))
                .await
            {
                Err(CoreError::NotFound { .. }) => return Ok(candidate),
                Err(err) => return Err(err),
                Ok(_) => {
                    let suffix = format!("-{n}");
                    let mut base = name.to_owned();
                    base.truncate(32 - suffix.len());
                    candidate = format!("{}{suffix}", base.trim_end_matches('-'));
                }
            }
        }
        Err(CoreError::Conflict(format!("no free name like {name:?}")))
    }

    /// The task's worker and reviewer are done with it: what the run holds for the task is
    /// let go (docs/tasks/S1.md §3.4). Execution sessions are archived, agents working on it
    /// themselves go back to their workspace; nothing is deleted. What could not be confirmed
    /// stopped is returned, by words; whoever would delete its checkout must not.
    pub(crate) async fn release_agents(&self, task: &mut Task) -> Vec<String> {
        task.assignee = None;
        task.reviewer = None;
        let (_gone, problems) = self.let_go_task(task.run_id, task.id, None).await;
        problems
    }

    /// Removes the task's checkout and branch, and then what it built in. `released` says its
    /// agents are confirmed gone: when they are not, the checkout stays (with a warning),
    /// because deleting the directory an agent still works in breaks it and any check still
    /// running there (docs/TODO.md §九 ①); its build directory stays with it.
    pub(crate) async fn cleanup_worktree(
        &self,
        run: &Run,
        task: &Task,
        delete_branch: bool,
        released: bool,
    ) {
        if !released {
            tracing::warn!(
                task = %task.key,
                "keeping the checkout and its build directory: it is not known that the agents using it stopped"
            );
            return;
        }
        let Some(path) = &task.worktree else { return };
        if !self.checkout_unused(run, path).await.unwrap_or(false) {
            tracing::warn!(task = %task.key, "keeping a checkout that is not unused and hub-owned");
            return;
        }
        let branch = task.branch.as_deref().filter(|_| delete_branch);
        match self.ws_for(run).remove(&run.repo, path, branch).await {
            Ok(()) => {
                let (root, key) = (self.config.worktrees.clone(), short(run.id));
                let tree = tree_name(path);
                tokio::task::spawn_blocking(move || {
                    for (dir, size) in crate::workspace::remove_target(&root, &key, &tree) {
                        tracing::info!(dir = %dir.display(), gb = size >> 30, "removed a worktree's build directory");
                    }
                });
                self.prune_build_cache();
            }
            Err(err) => tracing::warn!(task = %task.key, error = %err, "cannot remove worktree"),
        }
    }

    pub(crate) async fn remove_integration(&self, run: &Run) {
        if !self.owns_checkout(run, &self.integration_path(run)) {
            return;
        }
        let removed = self
            .ws_for(run)
            .remove(&run.repo, &self.integration_path(run), None)
            .await;
        let (root, key) = (self.config.worktrees.clone(), self.integration_key(run));
        match removed {
            // The run's own checkout built into `targets/integration`; only that one goes -
            // other trees may still be building in the same `targets` directory.
            Ok(()) => {
                tokio::task::spawn_blocking(move || {
                    for (dir, size) in crate::workspace::remove_target(&root, &key, "integration") {
                        tracing::info!(dir = %dir.display(), gb = size >> 30, "removed the run's build directory");
                    }
                });
            }
            Err(err) => {
                tracing::warn!(run = %run.id, error = %err, "cannot remove integration worktree")
            }
        }
        self.prune_build_cache();
    }

    /// Reclaims what a run no longer needs while it stays: the build directories whose
    /// checkout is gone, and the leftovers of a delete that could not finish. A task still
    /// being verified keeps its own, because its checks may be writing there. It never takes a
    /// tree whose checkout is still in place: a run whose lead left can still have work in it.
    /// Deleting the whole run reclaims everything at once (`workspace::remove_run_build_dirs`).
    pub(crate) async fn prune_run_build(&self, run: &Run) {
        let keep = self.run_targets_in_use(run.id).await;
        let (root, key) = (self.config.worktrees.clone(), short(run.id));
        let pruned = tokio::task::spawn_blocking(move || {
            crate::workspace::prune_run_targets(&root, &key, &keep)
        })
        .await;
        for (dir, size) in pruned.unwrap_or_default() {
            tracing::info!(dir = %dir.display(), gb = size >> 30, "removed a build directory");
        }
        self.prune_build_cache();
    }

    /// The build directories `run`'s tasks are using right now, by tree: a verification still
    /// running writes into its tree's, even after the checkout itself has gone.
    pub(crate) async fn run_targets_in_use(&self, run: RunId) -> std::collections::HashSet<String> {
        self.store
            .list_tasks(run)
            .await
            .unwrap_or_default()
            .into_iter()
            .filter(|t| t.status == TaskStatus::Verifying)
            .filter_map(|t| t.worktree.as_deref().map(tree_name))
            .collect()
    }

    /// A run that ended needs no build directory: every tree's under its `targets` goes (its
    /// own key's and, for a later round, the first round's key it builds under), except the
    /// trees of tasks still being verified, whose checks may be writing there. A key an open
    /// run builds under is left alone. Whatever cannot go now (Windows holding a file) is
    /// logged and retried by [`Self::sweep_worktrees`] at the next start.
    pub(crate) async fn remove_finished_targets(&self, run: &Run) {
        if !run.works_in_checkout() || !run.status.is_terminal() {
            return;
        }
        let runs = self.store.list_runs().await.unwrap_or_default();
        let open: std::collections::HashSet<String> = runs
            .iter()
            .filter(|r| !r.status.is_terminal() && r.works_in_checkout())
            .flat_map(|r| [short(r.id), self.integration_key(r)])
            .collect();
        let mut keys = vec![short(run.id)];
        let key = self.integration_key(run);
        if !keys.contains(&key) {
            keys.push(key);
        }
        keys.retain(|k| !open.contains(k));
        if keys.is_empty() {
            return;
        }
        let in_use = targets_in_use(self.store.as_ref()).await;
        let root = self.config.worktrees.clone();
        let removed = tokio::task::spawn_blocking(move || {
            let mut gone = Vec::new();
            for key in keys {
                let keep = in_use.get(&key).cloned().unwrap_or_default();
                gone.extend(crate::workspace::remove_run_targets_except(
                    &root, &key, &keep,
                ));
            }
            gone
        })
        .await;
        for (dir, size) in removed.unwrap_or_default() {
            tracing::info!(run = %run.id, dir = %dir.display(), gb = size >> 30, "removed a finished run's build directory");
        }
        self.prune_build_cache();
    }

    /// At startup: what an earlier cleanup could not delete (Windows holds files an agent's
    /// process had open) is tried again. Beyond what [`Self::prune_build_cache`] already
    /// reclaims, this removes
    /// - `<worktrees>/<short>` directories no run owns any more (a delete that could not
    ///   finish), unless an agent lives in one;
    /// - the build directories of runs that ended ([`Self::remove_finished_targets`]);
    /// - the checkout of a landed run that is the last of its group
    ///   ([`Self::cleanup_after_land`]), which keeps it when it has uncommitted changes.
    ///
    /// It never touches an open run, an agent's directory or home, or a tree being verified.
    pub async fn sweep_worktrees(&self) {
        let root = self.config.worktrees.clone();
        let (Ok(runs), Ok(agents)) = (self.store.list_runs().await, self.store.list_agents().await)
        else {
            return;
        };
        let known: std::collections::HashSet<String> = runs
            .iter()
            .flat_map(|r| [short(r.id), self.integration_key(r)])
            .collect();
        let entries = std::fs::read_dir(&root)
            .map(|d| d.flatten().collect::<Vec<_>>())
            .unwrap_or_default();
        let mut removed_any = false;
        for entry in entries {
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = entry.path();
            if !path.is_dir()
                || name == "targets"
                || name.starts_with('.')
                || known.contains(&name)
                || agents
                    .iter()
                    .any(|a| a.cwd.starts_with(&path) || a.home().starts_with(&path))
            {
                continue;
            }
            let gone = path.clone();
            match tokio::task::spawn_blocking(move || std::fs::remove_dir_all(&gone)).await {
                Ok(Ok(())) => {
                    removed_any = true;
                    tracing::info!(dir = %path.display(), "removed a directory no run owns");
                }
                Ok(Err(err)) => tracing::warn!(
                    dir = %path.display(),
                    error = %err,
                    "cannot remove a directory no run owns; retrying at the next startup"
                ),
                Err(_) => {}
            }
        }
        if removed_any {
            // Git still lists the working copies that were in them.
            let mut repos: Vec<&Path> = runs.iter().map(|r| r.repo.as_path()).collect();
            repos.sort();
            repos.dedup();
            for repo in repos {
                if let Err(err) = self.workspaces.prune(repo).await {
                    tracing::debug!(repo = %repo.display(), error = %err, "cannot prune worktrees");
                }
            }
        }
        for run in runs
            .iter()
            .filter(|r| r.status.is_terminal() && r.works_in_checkout())
        {
            if run.landed.is_some() {
                self.cleanup_after_land(run.id).await;
            }
            self.remove_finished_targets(run).await;
        }
    }

    /// Removes build directories nothing can be using, in the background (it walks gigabytes),
    /// then says whether what is left is over the soft budget: what is still in use is never
    /// deleted for the budget's sake, so being over it is a warning, not an action.
    /// At startup, and whenever a checkout or a run goes.
    pub fn prune_build_cache(&self) {
        let (root, limit) = (self.config.worktrees.clone(), self.config.build_cache_limit);
        let (store, bus) = (self.store.clone(), self.bus.clone());
        tokio::spawn(async move {
            let keep = targets_in_use(store.as_ref()).await;
            let pruned = tokio::task::spawn_blocking(move || {
                let mut gone = crate::workspace::prune_all_targets(&root, &keep);
                // The old layout: `<root>/targets/<repo>-<hash>` and `<run>/target`.
                gone.extend(crate::workspace::prune_shared_targets(&root, 0));
                gone.extend(crate::workspace::prune_legacy_run_targets(&root));
                let used = crate::workspace::build_cache_size(&root);
                (gone, used)
            })
            .await;
            let Ok((gone, used)) = pruned else { return };
            for (dir, size) in gone {
                tracing::info!(dir = %dir.display(), gb = size >> 30, "removed a build directory");
            }
            if used > limit {
                tracing::warn!(
                    used_gb = used >> 30,
                    limit_gb = limit >> 30,
                    "the worktrees' build cache is over its soft budget; what is in use is kept"
                );
                let _ = bus.publish(EventKind::BuildCache { used, limit }).await;
            }
        });
    }

    /// Completed when every task merged, or when some did not but the run branch changes
    /// something and the project's checks passed on it: the lead took over what the tasks
    /// left (DOGFOOD.md §10). Otherwise failed. `changed` is `has_changes`.
    pub(crate) async fn finish_run(
        &self,
        run: &mut Run,
        tasks: &[Task],
        changed: bool,
    ) -> Result<(), CoreError> {
        let merged = tasks
            .iter()
            .filter(|t| t.status == TaskStatus::Merged)
            .count();
        let missed = tasks.len() - merged;
        let checked = changed && crate::verify::all_passed(&run.checks);
        let (status, note) = match missed {
            0 => (RunStatus::Completed, None),
            _ if checked => (
                RunStatus::Completed,
                Some(format!(
                    "{missed} of {} tasks did not merge; the run branch has the rest and passed the checks",
                    tasks.len()
                )),
            ),
            _ => (
                RunStatus::Failed,
                Some(format!("{missed} of {} tasks did not merge", tasks.len())),
            ),
        };
        // Ending scheduling does not end the conversation or discard its workspace.
        // Release occupancy without moving or archiving the lead. Explicit cleanup owns
        // those operations; a future run_next can claim this session and reuse its tree.
        for claim in self.store.list_claims(Some(run.id)).await? {
            self.store.release_agent(claim.agent_id, run.id).await?;
        }
        self.set_run_status(run, status, note).await?;
        Ok(())
    }

    /// Commits what the lead left uncommitted in the run's checkout, so that branching off
    /// the run branch, merging into it and landing it see the lead's work. `false` when there
    /// was nothing (or no checkout) — and never in the person's own directory, which the hub
    /// neither commits nor stages (docs/tasks/LEAD.md §4).
    pub(crate) async fn commit_lead(&self, run: &Run, message: &str) -> Result<bool, CoreError> {
        let dir = self.integration_path(run);
        let ws = self.ws_for(run);
        if !run.works_in_checkout()
            || !ws.dir_exists(&dir).await
            || (run.work_id.is_some() && ws.current_branch(&dir).await? != run.branch)
        {
            return Ok(false);
        }
        ws.commit_all(&dir, message).await
    }

    /// Whether the run brings anything into its base: a merged task, or the lead's own
    /// commits — or, for a lead working in the person's directory, what differs there.
    pub(crate) async fn has_changes(&self, run: &Run, tasks: &[Task]) -> Result<bool, CoreError> {
        if tasks.iter().any(|t| t.status == TaskStatus::Merged) {
            return Ok(true);
        }
        if run.leads_in_place() {
            if !run.versioned() {
                return Ok(false);
            }
            let dir = self.integration_path(run);
            if !dir.exists() {
                return Ok(false);
            }
            return Ok(!self
                .ws_for(run)
                .changed_files(&dir, &run.base_branch)
                .await?
                .is_empty());
        }
        let diff = self
            .ws_for(run)
            .branch_diff(&run.repo, &run.base_branch, &run.branch)
            .await?;
        Ok(!diff.trim().is_empty())
    }

    // -----------------------------------------------------------------------------------
    // Task outcomes

    /// The task cannot go on (e.g. its worker could not start). Its issuer hears about it.
    pub(crate) async fn fail_task(
        &self,
        run: &mut Run,
        task: &mut Task,
        reason: String,
    ) -> Result<(), CoreError> {
        crossagents_core::Handoff::end(
            &mut task.handoffs,
            task.assignee,
            crossagents_core::HandoffOutcome::Failed,
        );
        let released = self.release_agents(task).await;
        // Keep the branch so the issuer or a person can inspect what was done.
        self.cleanup_worktree(run, task, false, released.is_empty())
            .await;
        task.report.failure = Some(reason.clone());
        self.transition(task, TaskStatus::Failed).await?;
        self.notice(
            task.issuer_or(run.planner),
            &format!("task:{}", task.id),
            &format!("Task {} failed: {reason}", brief::task_ref(task)),
            NoticeClass::Decide,
        )
        .await;
        Box::pin(self.schedule(run)).await
    }

    /// A line in an agent's notification digest. `class` decides whether it wakes them.
    pub(crate) async fn notice(&self, agent: AgentId, topic: &str, line: &str, class: NoticeClass) {
        if let Err(err) = self.host.notify(agent, topic, line, class).await {
            tracing::warn!(%agent, error = %err, "cannot deliver a notice");
        }
    }

    // -----------------------------------------------------------------------------------
    // Reacting to agents

    /// Follows agent events to notice assignees and reviewers that stop without reporting.
    /// Follows the commands agents run (`crate::running`, for display), handing the event on.
    fn note_running(&self, event: crossagents_core::Event) -> EventKind {
        self.running.lock().unwrap().push(&event);
        event.kind
    }

    pub fn watch(self: &Arc<Self>) {
        let this = self.clone();
        let mut events = self.bus.reliable();
        tokio::spawn(async move {
            loop {
                match events.recv().await {
                    Ok(event) => match this.note_running(event) {
                        EventKind::AgentError { id, message } => {
                            this.turn_errors.lock().unwrap().insert(id, message);
                        }
                        EventKind::AgentTurnCompleted {
                            id,
                            message_id,
                            stop_reason,
                        } => {
                            let error = this.turn_errors.lock().unwrap().remove(&id);
                            let error = error.filter(|_| stop_reason == StopReason::Error);
                            let cancelled = stop_reason == StopReason::Cancelled;
                            this.on_idle(id, Some(message_id), error, cancelled).await
                        }
                        EventKind::AgentUpdated { agent } => {
                            let this = this.clone();
                            tokio::spawn(async move {
                                let left = agent.archived_at.is_some()
                                    && this.leaving.lock().unwrap().remove(&agent.id);
                                if left && let Err(err) = this.lead_left(&agent).await {
                                    tracing::warn!(
                                        agent = %agent.name,
                                        error = %err,
                                        "cannot remove the run checkout"
                                    );
                                }
                                // A move alone leaves retained workspaces intact.
                            });
                        }
                        EventKind::AgentUsage { id, used, .. } => this.record_context(id, used),
                        // Idle is set after the turn's end is published, and only when nothing
                        // is queued: the lead is really between turns here, so its run's
                        // checkpoint is rewritten now rather than by the next clock tick.
                        // In the background: it reads every run, and must not hold up the
                        // event this one is about.
                        EventKind::AgentStatusChanged {
                            id,
                            to: AgentStatus::Idle,
                            ..
                        } => {
                            let this = this.clone();
                            tokio::spawn(async move {
                                this.settle_continuation(id).await;
                                // A landing waited for this turn to end to remove its checkout.
                                let landed = this.land_cleanup.lock().unwrap().remove(&id);
                                if let Some(run) = landed {
                                    this.cleanup_after_land(run).await;
                                }
                            });
                        }
                        EventKind::AgentStatusChanged {
                            id,
                            to: AgentStatus::Error,
                            ..
                        } => {
                            let error = this.turn_errors.lock().unwrap().remove(&id);
                            // A process that died says nothing about its turn: no id to match.
                            this.on_idle(id, None, error, false).await
                        }
                        _ => {}
                    },
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                        tracing::warn!(skipped = n, "orchestrator fell behind on events");
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                }
            }
        });
    }

    /// The task an agent is working on or reviewing, if any.
    pub(crate) async fn task_for_agent(&self, agent: AgentId) -> Option<(Run, Task)> {
        let runs = self.store.list_runs().await.ok()?;
        for run in runs.into_iter().filter(|r| r.status == RunStatus::Running) {
            let tasks = self.store.list_tasks(run.id).await.ok()?;
            if let Some(task) = tasks
                .into_iter()
                .find(|t| t.assignee == Some(agent) || t.reviewer == Some(agent))
            {
                return Some((run, task));
            }
        }
        None
    }

    /// An agent's turn ended (or it crashed) while its task still waits for its report. The
    /// run is recorded; a platform fault is retried where trying again may help, and one that
    /// a retry cannot fix (`agent_error`) stops the task and says why. The task itself never
    /// counts as done because a run ended (multica §2.4–2.5).
    async fn on_idle(
        &self,
        agent: AgentId,
        turn: Option<MessageId>,
        error: Option<String>,
        cancelled: bool,
    ) {
        let Some((run, task)) = self.task_for_agent(agent).await else {
            return;
        };
        let _guard = self.lock(run.id).await;
        let Ok(mut task) = self.store.get_task(task.id).await else {
            return;
        };
        let issuer = task.issuer_or(run.planner);
        let name = self
            .store
            .get_agent(&AgentKey::Id(agent))
            .await
            .map(|a| a.name)
            .unwrap_or_else(|_| agent.to_string());
        if task.reviewer == Some(agent) && task.status == TaskStatus::Reviewing {
            if self
                .review_turn_ended(&task, agent, issuer, cancelled)
                .await
            {
                return;
            }
            self.notice(
                issuer,
                &format!("task:{}", task.id),
                &format!(
                    "{name} ended its turn without a verdict on {} (still reviewing).",
                    brief::task_ref(&task)
                ),
                NoticeClass::Decide,
            )
            .await;
            return;
        }
        if task.assignee != Some(agent) || task.status != TaskStatus::Running {
            return;
        }
        self.turn_ended(&run, &mut task, agent, turn, error, cancelled)
            .await;
    }

    /// After a hub restart sessions resume where the driver can, but nothing is running:
    /// working tasks count as stalled until their issuer looks at them. A task left in
    /// `Verifying` was checked by a hub that is gone; its report is marked `interrupted` (as a
    /// failure: accepting it takes `force`) rather than re-checked, since checks may have side
    /// effects the person did not ask for twice. Its issuer can verify it again (`task_verify`),
    /// rework it or drop it.
    pub async fn resume(self: &Arc<Self>) -> Result<(), CoreError> {
        for run in self.store.list_runs().await? {
            if run.status != RunStatus::Running {
                continue;
            }
            for mut task in self.store.list_tasks(run.id).await? {
                // A task waiting for its review or for acceptance is not stalled: its brief or its
                // notice comes again (review.rs, `resume_waiting`).
                if matches!(task.status, TaskStatus::Reviewing | TaskStatus::Passed) {
                    self.resume_waiting(&run, &mut task).await?;
                    continue;
                }
                if !matches!(
                    task.status,
                    TaskStatus::Running
                        | TaskStatus::Verifying
                        | TaskStatus::Retrying
                        | TaskStatus::Escalated
                ) {
                    continue;
                }
                // A verification belonged to the hub that started it, and the checks ran in the
                // hub's name, not the worker's: whether that worker is busy and whether the run
                // opts into continuations say nothing about it. It is always settled here, or
                // the task would wait forever on a result that cannot come.
                if task.status == TaskStatus::Verifying {
                    task.report.interrupted = true;
                    task.report.verification = None;
                    self.transition(&mut task, TaskStatus::Passed).await?;
                    self.notice(
                        task.issuer_or(run.planner),
                        &format!("task:{}", task.id),
                        &format!(
                            "The hub restarted while task {} was being verified, so nothing verified it. Look at it, then accept it with force and a reason, verify it again (task_verify), rework it or drop it.",
                            brief::task_ref(&task)
                        ),
                        NoticeClass::Decide,
                    )
                    .await;
                    continue;
                }
                if run.config.policy.continuation.is_some()
                    && let Some(agent) = task.assignee
                    && self.host.is_busy(agent).await
                {
                    continue;
                }
                if task.status == TaskStatus::Running {
                    crate::attempts::close_open(
                        &mut task,
                        TaskRunOutcome::NoReport,
                        Some("the hub restarted while this run was going".into()),
                    );
                    self.transition(&mut task, TaskStatus::Stalled).await?;
                } else {
                    // Left over from the fixed pipeline: hand it to the issuer as done.
                    task.status = TaskStatus::Stalled;
                    task.updated_at = Utc::now();
                    self.store.update_task(&task).await?;
                }
                // Opt-in runs recover through the durable, bounded clock. Restarting
                // must not bypass the cap or enqueue another recovery notice.
                if run.config.policy.continuation.is_some() {
                    continue;
                }
                self.notice(
                    task.issuer_or(run.planner),
                    &format!("task:{}", task.id),
                    &format!(
                        "The hub restarted; task {} is stalled until you decide.",
                        brief::task_ref(&task)
                    ),
                    NoticeClass::Decide,
                )
                .await;
            }
        }
        Ok(())
    }
}

/// What a new worker's name starts with: `e` on the run's escalation teammate, `w` on any
/// other worker.
pub(crate) fn worker_prefix(run: &Run, task: &Task, template: AgentId) -> &'static str {
    if task.escalated || run.config.escalate == Some(template) {
        "e"
    } else {
        "w"
    }
}

/// `w-<run>-<task key>`, within the 32-character agent name limit.
pub(crate) fn agent_name(prefix: &str, run: &Run, task: &Task) -> String {
    let mut name = format!("{prefix}-{}-{}", &short(run.id)[..6], task.key);
    name.truncate(32);
    name.trim_end_matches('-').to_owned()
}

/// The name of the session of `template` that works on `task`: `e-…` on an escalated task or
/// the run's escalation teammate (`worker_prefix`), `w-…` otherwise, so the name says what the
/// session is. Every place that names a worker goes through this, or the prefix drifts apart
/// between them.
pub(crate) fn worker_name(run: &Run, task: &Task, template: AgentId) -> String {
    agent_name(worker_prefix(run, task, template), run, task)
}

/// What a person's new policy changes, in words the lead acts on.
fn policy_changes(old: &RunPolicy, new: &RunPolicy) -> Vec<String> {
    use crossagents_core::{AskPolicy, LandPolicy};
    let mut out = Vec::new();
    if old.land != new.land {
        out.push(
            match new.land {
                LandPolicy::Manual => "the person lands the result; do not land it yourself",
                LandPolicy::Auto => "you may land the result yourself (run_land)",
                LandPolicy::Pr => "you may open a pull request for the result (run_land)",
            }
            .to_owned(),
        );
    }
    if old.human_ask != new.human_ask {
        out.push(match new.human_ask {
            AskPolicy::Allow => "questions to the person wait for the answer".to_owned(),
            AskPolicy::Timeout => format!(
                "questions to the person fall back to their default after {} minutes",
                new.ask_timeout_minutes
            ),
            AskPolicy::Deny => "do not ask the person; decide yourself".to_owned(),
        });
    }
    if old.budget != new.budget {
        let b = &new.budget;
        let caps: Vec<String> = [
            b.max_usd.map(|v| format!("${v}")),
            b.max_tokens.map(|v| format!("{v} tokens")),
            b.max_minutes.map(|v| format!("{v} minutes")),
        ]
        .into_iter()
        .flatten()
        .collect();
        out.push(if caps.is_empty() {
            "the run has no budget cap".to_owned()
        } else {
            format!("budget: {}", caps.join(", "))
        });
    }
    out
}

/// Ends an agent's session so that the next message opens a new one: the lead's for a round
/// it asked for, a worker's for rework over the context threshold (`crate::rework`). While a
/// turn of the agent runs, this waits for the turn's end on the bus (no polling), for at most
/// `limit`: a turn that asked for the round is one such turn. `false` when the session stays
/// (past the limit, or the host keeps it): the message goes to the session the agent has, and
/// the hub says so in its log.
pub(crate) async fn renew_for_round(
    host: &dyn AgentHost,
    mut events: tokio::sync::broadcast::Receiver<crossagents_core::Event>,
    lead: AgentId,
    limit: std::time::Duration,
) -> bool {
    let deadline = tokio::time::Instant::now() + limit;
    loop {
        match host.renew_session(lead).await {
            Ok(renewed) => return renewed,
            Err(CoreError::Busy(_)) => {}
            Err(err) => {
                tracing::warn!(agent = %lead, error = %err, "cannot end the agent's session for a new one");
                return false;
            }
        }
        let ended = tokio::time::timeout_at(deadline, async {
            loop {
                match events.recv().await {
                    Ok(event)
                        if matches!(event.kind, EventKind::AgentTurnCompleted { id, .. } if id == lead) =>
                    {
                        return true;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return false,
                    // Events were missed, the turn's end may be one of them: look again now.
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => return true,
                    _ => {}
                }
            }
        })
        .await;
        if ended != Ok(true) {
            tracing::warn!(agent = %lead, "the agent stayed busy past the wait; the message goes to its current session");
            return false;
        }
    }
}

pub(crate) fn first_line(text: &str, max: usize) -> String {
    let line = text
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim();
    if line.chars().count() > max {
        format!("{}…", line.chars().take(max).collect::<String>())
    } else {
        line.to_owned()
    }
}
