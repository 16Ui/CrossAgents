//! Local HTTP API (docs/DESIGN.md §11). All business logic lives in the hub; clients only
//! call these routes.

mod history;
use history::{tool_call_detail, transcript, turn_diff};

use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::Extension;
use axum::extract::DefaultBodyLimit;
use axum::extract::{ConnectInfo as Peer, MatchedPath, Path, Query, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use chrono::{DateTime, Utc};
use crossagents_api_types::{
    API_VERSION, AccountQuota, AccountUsageGroup, AccountUsageResponse, AgentCommandsResponse,
    AgentExecution, AgentExecutionResponse, AgentSettingsRequest, AnswerRequest, ApiError,
    ApproveRunRequest, ArchiveAgentRequest, AttachmentContent, AttachmentUpload,
    BackgroundReminder, BackgroundResponse, BackgroundWatch, ChangesResponse, CliInfo,
    CliInstallAccepted, CommitGraph, ConnectInfo, CreateAccountRequest, CreateAgentRequest,
    CreateRunRequest, CreateWorkRequest, CreateWorkRunRequest, DeleteRunResponse, DiffSide,
    EgressCandidatesResponse, ErrorCode, FEATURES, FileContentResponse, FileEntry, FileGitChange,
    FileKind, FileSearchResponse, FileStatusEntry, FileStatusResponse, FileTreeResponse,
    FinishRequest, GitBranch, GitBranchesResponse, GitCommitResponse, GitFileState, GitGraph,
    GitGraphRef, GitRefKind, GitStatusEntry, GitStatusResponse, GraphCommit, GraphRef,
    GraphRefKind, HealthResponse, HubInfo, ImageContent, InitRepoRequest, LandRequest,
    ListAccountsResponse, ListAgentsResponse, ListAvatarsResponse, ListCouncilsResponse,
    ListHistoryResponse, ListNotesResponse, ListPluginsResponse, ListQuestionsResponse,
    ListRunsResponse, ListToolsResponse, ListWorksResponse, LoginStarted, MediaContent, PluginInfo,
    QueuedReason, QuotaResponse, RejectRunRequest, RenameAgentRequest, ResolvePathsRequest,
    ResolvePathsResponse, ResolvedPath, RunCostResponse, RunDetail, RunTrace,
    SaveEgressProxyRequest, SearchSessionsResponse, SendMessageRequest, SendMessageResponse,
    SetAccountEgressRequest, SetAccountTokenRequest, SetModelRequest, SetPluginModelsRequest,
    SetTopicRequest,
    StartCouncilRequest, TaskReviewRequest, TaskTrace, ToolCallDetailResponse, Transcript,
    TurnDiffResponse,
    UpdateRunPolicyRequest, UploadAvatarsRequest, UploadAvatarsResponse, UsageGroup, UsageResponse,
    UsageSeriesGroup, UsageSeriesRange, UsageSeriesResponse, VerifyingTask, WorkDetail,
};
use crossagents_core::{
    Account, AccountStatus, Agent, AgentId, AgentKey, AgentProfile, AgentStatus, Attachment,
    AttachmentSupport, CoreError, DriverKind, Envelope, Event, EventBus, EventKind, HumanItem,
    LandMode, MessageId, MessageSource, Run, RunConfig, RunId, Store, Task, TaskId,
};
use crossagents_orchestrator::{
    Approval, DeleteRun, FileError, FilesScope, GitError, GitWorkspaces, NewRun, Orchestrator,
    files as workspace_files, gitview,
};

use crate::accounts::Accounts;
use crate::collab::AgentTokens;
use crate::runtime::{Delivery, Runtime, SteerFailure};
use futures::Stream;
use serde::Deserialize;
use tokio::sync::{broadcast, mpsc};
use tokio_stream::StreamExt;
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::sync::CancellationToken;
use tower_http::compression::CompressionLayer;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

const EVENT_PAGE: u32 = 4000;
/// A full upload of avatars, base64.
const AVATAR_BODY_LIMIT: usize =
    crossagents_api_types::MAX_AVATAR_UPLOAD * crossagents_api_types::MAX_AVATAR_BYTES / 3 * 4
        + 1024 * 1024;

/// A message with its files, base64 (a third larger than the files themselves). Also the
/// limit for starting a conversation or a run, which carry files the same way.
const MESSAGE_BODY_LIMIT: usize =
    crossagents_api_types::MAX_ATTACHMENTS_TOTAL / 3 * 4 + 1024 * 1024;

pub struct AppState {
    pub devices: crate::devices::Devices,
    pub extensions: Arc<crate::extensions::Registry>,
    /// Runs extension tools and holds the tokens issued to them.
    pub runner: Arc<crate::extensions::Runner>,
    pub bus: Arc<EventBus>,
    pub runtime: Arc<Runtime>,
    pub orchestrator: Arc<Orchestrator>,
    pub accounts: Arc<Accounts>,
    pub models: Arc<crate::models::ModelChoice>,
    pub tokens: Arc<AgentTokens>,
    pub token: String,
    /// The read-only token (`<home>/token-read`).
    pub read_token: String,
    pub home: PathBuf,
    pub started_at: DateTime<Utc>,
    pub shutdown: CancellationToken,
    /// Set: stopping the hub stops every agent too. Clear: agents in runtime hosts are
    /// left running for the next hub.
    pub stop_agents: Arc<std::sync::atomic::AtomicBool>,
    /// How agents reach the hub's tools: the MCP command and the API base URL.
    pub mcp_command: Vec<String>,
    pub url: String,
    /// Runs the description's install and upgrade commands, one job per plugin at a time.
    pub installer: Arc<crate::install::Installer>,
    /// Looks for the CLIs again and asks their versions, in the background; one probe per
    /// plugin at a time.
    pub refresher: Arc<crate::refresh::Refresher>,
    /// Snapshot & approval gate for external plugin directories (`<home>/plugins/`).
    pub plugin_trust: Arc<crate::plugin_trust::PluginTrust>,
    /// External vendor source registry (signed `index.json` sync & verified plugin installs).
    pub vendor_sources: Arc<crate::vendor_source::VendorSources>,
    /// Remote Hub self-updater (signed `hub-latest.json` check, SHA-256 download, safe handoff).
    pub hub_updater: Arc<crate::hub_update::HubUpdater>,
    /// What each CLI version did when it ran (`<home>/cli-runs.json`).
    pub cli_runs: Arc<crate::cli_runs::CliRuns>,
    /// One short session per plugin on request, to see whether its CLI still talks.
    pub self_check: Arc<crate::self_check::SelfCheck>,
    /// The person's terminals on this machine.
    pub terminals: Arc<crate::terminal::Terminals>,
    /// The built-in hole-punching entrance (docs/MULTI-NODE.md §14).
    pub link: Arc<crate::link::LinkService>,
    /// Connected remote execution nodes (`crossagents node run`).
    pub remote_nodes: Arc<crate::remote_nodes::RemoteNodes>,
    /// Free Web Push (VAPID) notifications for Home-Screen mobile PWAs.
    pub web_push: Arc<crate::web_push::WebPushService>,
    /// Pure-Rust WebRTC DataChannel P2P gateway (`POST /v1/link/webrtc/offer`).
    pub webrtc: Arc<crate::webrtc::WebRtcService>,
    /// Session-scoped background jobs owned by the hub.
    pub jobs: Arc<crate::jobs::SessionJobs>,
}

impl AppState {
    pub(crate) fn store(&self) -> &Arc<dyn Store> {
        self.bus.store()
    }
}

pub fn router(state: Arc<AppState>) -> Router {
    let authed = Router::new()
        .route("/v1/devices", get(list_devices).post(create_device))
        .route("/v1/devices/{id}", delete(revoke_device))
        .route("/v1/devices/{id}/level", post(set_device_level))
        .route("/v1/link", get(link_status).post(set_link))
        .route("/v1/link/invites", post(create_link_invite))
        .route("/v1/info", get(info))
        .route("/v1/agents", get(list_agents).post(create_agent))
        .route("/v1/session-candidates", get(session_candidates))
        .route(
            "/v1/sessions/import",
            get(crate::session_import::import_candidates)
                .post(crate::session_import::import_session),
        )
        .route(
            "/v1/agents/{key}/chat",
            post(start_chat).layer(DefaultBodyLimit::max(MESSAGE_BODY_LIMIT)),
        )
        .route("/v1/agents/{key}", get(get_agent).delete(delete_agent))
        .route("/v1/agents/{key}/start", post(start_agent))
        .route("/v1/agents/{key}/stop", post(stop_agent))
        .route("/v1/agents/{key}/cancel", post(cancel_agent))
        .route("/v1/agents/{key}/compact", post(compact_agent))
        .route("/v1/agents/{key}/commands", get(agent_commands))
        .route(
            "/v1/agents/{key}/messages",
            post(send_message).layer(DefaultBodyLimit::max(MESSAGE_BODY_LIMIT)),
        )
        .route("/v1/agents/{key}/attachments/{id}", get(get_attachment))
        .route(
            "/v1/agents/{key}/messages/{message_id}",
            delete(withdraw_message),
        )
        .route(
            "/v1/agents/{key}/messages/{message_id}/send-now",
            post(send_now_message),
        )
        .route("/v1/agents/{key}/transcript", get(transcript))
        .route("/v1/agents/{key}/tools/{tool_call_id}", get(tool_call_detail))
        .route("/v1/agents/{key}/turns/{message_id}/diff", get(turn_diff))
        .route("/v1/agents/{key}/profile", post(update_profile))
        .route("/v1/agents/{key}/settings", post(agent_settings))
        .route("/v1/agents/{key}/model", post(set_model))
        .route("/v1/agents/{key}/name", post(rename_agent))
        .route("/v1/agents/{key}/topic", post(set_topic))
        .route("/v1/agents/{key}/cwd", post(set_agent_cwd))
        .route("/v1/agents/{key}/archive", post(archive_agent))
        .route("/v1/agents/{key}/execution", get(agent_execution))
        .route(
            "/v1/agents/{key}/execution/interrupt",
            post(interrupt_execution),
        )
        .route("/v1/agents/{key}/resume-command", get(resume_command))
        .route("/v1/agents/{key}/connect", post(connect_agent))
        .route(
            "/v1/avatars",
            get(list_avatars)
                .post(upload_avatars)
                .layer(DefaultBodyLimit::max(AVATAR_BODY_LIMIT)),
        )
        .route("/v1/avatars/{id}", get(get_avatar).delete(delete_avatar))
        .route(
            "/v1/profile",
            get(get_user_profile)
                .post(set_user_profile)
                .layer(DefaultBodyLimit::max(AVATAR_BODY_LIMIT)),
        )
        .route("/v1/notes", get(list_notes))
        .route("/v1/search/sessions", get(search_sessions))
        .route("/v1/council", get(list_councils).post(start_council))
        .route("/v1/council/{id}", get(get_council))
        .route("/v1/background", get(background))
        .route("/v1/background/reminders/{id}", delete(cancel_reminder))
        .route("/v1/extensions", get(list_extensions))
        .route("/v1/extensions/{name}/logs", get(extension_logs))
        .route("/v1/extensions/{name}/enable", post(enable_extension))
        .route("/v1/extensions/{name}/disable", post(disable_extension))
        .route(
            "/v1/extensions/{name}/auto-trust",
            post(auto_trust_extension),
        )
        .route("/v1/extensions/{name}/pending/diff", get(extension_diff))
        .route(
            "/v1/extensions/{name}/tools/{tool}",
            post(call_extension_tool),
        )
        .route(
            "/v1/extensions/calls/{id}",
            get(get_extension_call).delete(cancel_extension_call),
        )
        .route("/v1/plugins", get(list_plugins))
        .route("/v1/plugins/refresh", post(refresh_plugins))
        .route("/v1/plugins/{name}/models", post(set_plugin_models))
        .route("/v1/plugins/{name}/install", post(install_plugin))
        .route("/v1/plugins/{name}/upgrade", post(upgrade_plugin))
        .route("/v1/plugins/{name}/self-check", post(self_check_plugin))
        .route("/v1/plugins/{name}/approve", post(approve_plugin))
        .route("/v1/plugins/{name}/revoke", post(revoke_plugin))
        .route("/v1/plugins/{name}/auto-trust", post(set_plugin_auto_trust))
        .route("/v1/vendor-sources", get(list_vendor_sources))
        .route("/v1/vendor-sources/sync", post(sync_vendor_sources))
        .route("/v1/vendor-sources/install", post(install_vendor_entry))
        .route("/v1/vendor-sources/uninstall", post(uninstall_vendor_entry))
        .route("/v1/vendor-sources/sources", post(save_vendor_source))
        .route(
            "/v1/vendor-sources/sources/{id}",
            delete(remove_vendor_source),
        )
        .route("/v1/hub/update", get(hub_update_status))
        .route("/v1/hub/update/check", post(hub_update_check))
        .route("/v1/hub/update/apply", post(hub_update_apply))
        .route("/v1/usage", get(usage))
        .route("/v1/usage/series", get(usage_series))
        .route("/v1/accounts", get(list_accounts).post(create_account))
        .route(
            "/v1/accounts/import",
            get(crate::account_import::import_candidates)
                .post(crate::account_import::import_account),
        )
        .route("/v1/quota", get(quota))
        .route("/v1/questions", get(list_questions))
        .route("/v1/questions/{id}/answer", post(answer_question))
        .route("/v1/questions/{id}/dismiss", post(dismiss_question))
        .route(
            "/v1/accounts/{id}",
            get(get_account).delete(delete_account_route),
        )
        .route("/v1/accounts/{id}/status", get(account_status))
        .route("/v1/accounts/{id}/usage", get(account_usage))
        .route("/v1/accounts/{id}/models", get(account_models))
        .route(
            "/v1/accounts/{id}/login",
            post(account_login).delete(account_login_cancel),
        )
        .route("/v1/accounts/{id}/egress", post(set_account_egress))
        .route("/v1/accounts/{id}/token", post(set_account_token))
        .route("/v1/egress/candidates", get(egress_candidates))
        .route("/v1/egress/proxies", post(save_egress_proxy))
        .route("/v1/works", get(list_works).post(create_work))
        .route("/v1/works/{id}", get(get_work))
        .route("/v1/works/{id}/runs", post(create_work_run))
        .route("/v1/history", get(list_history))
        .route(
            "/v1/runs",
            get(list_runs)
                .post(create_run)
                .layer(DefaultBodyLimit::max(MESSAGE_BODY_LIMIT)),
        )
        .route("/v1/runs/{key}", get(get_run).delete(delete_run))
        .route("/v1/runs/{key}/approve", post(approve_run))
        .route("/v1/runs/{key}/reject", post(reject_run))
        .route("/v1/runs/{key}/cancel", post(cancel_run))
        .route("/v1/runs/{key}/land", post(land_run))
        .route("/v1/runs/{key}/policy", post(update_run_policy))
        .route("/v1/runs/{key}/finish", post(finish_run))
        .route("/v1/runs/{key}/apply", post(apply_run))
        .route("/v1/runs/{key}/integration", get(run_integration))
        .route("/v1/runs/{key}/cleanup", post(cleanup_run))
        .route("/v1/runs/{key}/diff", get(run_diff))
        .route("/v1/runs/{key}/trace", get(run_trace))
        .route("/v1/runs/{key}/retro", get(run_retro))
        .route("/v1/runs/{key}/cost", get(run_cost))
        .route("/v1/runs/{key}/tasks/{task}/diff", get(task_diff))
        .route("/v1/runs/{key}/tasks/{task}/review", post(review_task))
        .route("/v1/agents/{key}/files/tree", get(agent_files_tree))
        .route("/v1/agents/{key}/files/content", get(agent_files_content))
        .route("/v1/agents/{key}/files/status", get(agent_files_status))
        .route("/v1/agents/{key}/files/search", get(agent_files_search))
        .route("/v1/agents/{key}/files/image", get(agent_files_image))
        .route("/v1/agents/{key}/files/media", get(agent_files_media))
        .route("/v1/agents/{key}/files/resolve", post(agent_files_resolve))
        .route("/v1/runs/{key}/files/tree", get(run_files_tree))
        .route("/v1/runs/{key}/files/content", get(run_files_content))
        .route("/v1/runs/{key}/files/status", get(run_files_status))
        .route("/v1/runs/{key}/files/search", get(run_files_search))
        .route("/v1/runs/{key}/files/resolve", post(run_files_resolve))
        .route(
            "/v1/runs/{key}/tasks/{task}/files/tree",
            get(task_files_tree),
        )
        .route(
            "/v1/runs/{key}/tasks/{task}/files/content",
            get(task_files_content),
        )
        .route(
            "/v1/runs/{key}/tasks/{task}/files/status",
            get(task_files_status),
        )
        .route(
            "/v1/runs/{key}/tasks/{task}/files/search",
            get(task_files_search),
        )
        .route(
            "/v1/runs/{key}/tasks/{task}/files/resolve",
            post(task_files_resolve),
        )
        .route("/v1/runs/{key}/graph", get(run_graph))
        .route("/v1/agents/{key}/graph", get(agent_graph))
        .route("/v1/runs/{key}/commits/{sha}/diff", get(run_commit_diff))
        .route(
            "/v1/agents/{key}/commits/{sha}/diff",
            get(agent_commit_diff),
        )
        .route("/v1/git/branches", get(git_branches))
        .route("/v1/git/status", get(git_status))
        .route("/v1/git/commits/{sha}", get(git_commit))
        .route("/v1/git/commits/{sha}/diff", get(git_commit_diff))
        .route("/v1/git/graph", get(git_graph))
        .route("/v1/repos/init", post(init_repo))
        .route("/v1/events", get(events))
        .route("/v1/shutdown", post(shutdown))
        .merge(crate::api_expertise::router())
        .merge(crate::api_projects::router())
        .merge(crate::lessons::router())
        .merge(crate::api_terminal::router())
        .merge(crate::api_nodes::control_router())
        .merge(crate::browser::router())
        .merge(crate::api_bytes::router())
        .merge(crate::web_push::router())
        .merge(crate::webrtc::router())
        .merge(crate::jobs::router())
        .route_layer(middleware::from_fn_with_state(state.clone(), require_token));
    // Routes for agents, authenticated with their per-session token.
    let me = Router::new()
        .route("/v1/me", get(me))
        .route("/v1/me/tools", get(my_tools))
        .route("/v1/me/tools/{name}", post(call_tool))
        .merge(crate::jobs::me_router())
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            require_agent_token,
        ));
    let node_channel = crate::api_nodes::node_channel_router(state.clone());
    Router::new()
        .route("/v1/health", get(health))
        .merge(authed)
        .merge(me)
        .merge(node_channel)
        .layer(CompressionLayer::new().gzip(true))
        .with_state(state)
}

// ---------------------------------------------------------------------------------------
// Errors

pub struct AppError(StatusCode, ApiError);

impl std::fmt::Display for AppError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.1.error.message)
    }
}

impl AppError {
    fn new(status: StatusCode, code: ErrorCode, message: impl Into<String>) -> Self {
        Self(status, ApiError::new(code, message))
    }

    pub(crate) fn bad_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, ErrorCode::BadRequest, message)
    }

    pub(crate) fn forbidden(message: impl Into<String>) -> Self {
        Self::new(StatusCode::FORBIDDEN, ErrorCode::Forbidden, message)
    }

    pub(crate) fn internal(message: impl Into<String>) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, ErrorCode::Internal, message)
    }

    /// The same error, saying why a message was refused (docs/tasks/DELIVERY-AUDIT.md §3).
    fn with_reason(self, reason: QueuedReason) -> Self {
        Self(self.0, self.1.with_reason(reason))
    }
}

impl From<CoreError> for AppError {
    fn from(err: CoreError) -> Self {
        let (status, code) = match &err {
            CoreError::NotFound { .. } => (StatusCode::NOT_FOUND, ErrorCode::NotFound),
            CoreError::Conflict(_) | CoreError::ConflictFiles { .. } | CoreError::Busy(_) => {
                (StatusCode::CONFLICT, ErrorCode::Conflict)
            }
            CoreError::InvalidName(_)
            | CoreError::InvalidTransition { .. }
            | CoreError::Unsupported(_) => (StatusCode::BAD_REQUEST, ErrorCode::BadRequest),
            CoreError::Agent(_) => (StatusCode::BAD_GATEWAY, ErrorCode::AgentError),
            CoreError::OutcomeUnknown(_) => {
                (StatusCode::GATEWAY_TIMEOUT, ErrorCode::OutcomeUnknown)
            }
            CoreError::Storage(_) => {
                tracing::error!(error = %err, "storage error");
                (StatusCode::INTERNAL_SERVER_ERROR, ErrorCode::Internal)
            }
        };
        let mut body = ApiError::new(code, err.to_string());
        // What is in the way, for a client that lists it (a run's checkout with changes).
        if let CoreError::ConflictFiles { files, .. } = &err {
            body.error.files = Some(files.clone());
        }
        Self(status, body)
    }
}

impl From<FileError> for AppError {
    fn from(err: FileError) -> Self {
        let (status, code) = match &err {
            // A path that leads out of the workspace is refused, not looked for.
            FileError::Outside(_) => (StatusCode::FORBIDDEN, ErrorCode::Forbidden),
            FileError::NotFound(_) => (StatusCode::NOT_FOUND, ErrorCode::NotFound),
            FileError::BadRequest(_) => (StatusCode::BAD_REQUEST, ErrorCode::BadRequest),
            FileError::Failed(_) => {
                tracing::error!(error = %err, "cannot read a workspace file");
                (StatusCode::INTERNAL_SERVER_ERROR, ErrorCode::Internal)
            }
        };
        Self::new(status, code, err.to_string())
    }
}

impl From<GitError> for AppError {
    fn from(err: GitError) -> Self {
        let (status, code) = match &err {
            // A directory the hub does not know is refused, not read.
            GitError::Outside(_) => (StatusCode::FORBIDDEN, ErrorCode::Forbidden),
            GitError::NotFound(_) => (StatusCode::NOT_FOUND, ErrorCode::NotFound),
            GitError::Conflict(_) => (StatusCode::CONFLICT, ErrorCode::Conflict),
            GitError::BadRequest(_) => (StatusCode::BAD_REQUEST, ErrorCode::BadRequest),
            GitError::Failed(_) => {
                tracing::error!(error = %err, "cannot read the git view");
                (StatusCode::INTERNAL_SERVER_ERROR, ErrorCode::Internal)
            }
        };
        Self::new(status, code, err.to_string())
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        (self.0, Json(self.1)).into_response()
    }
}

pub(crate) type ApiResult<T> = Result<T, AppError>;

// ---------------------------------------------------------------------------------------
// Auth

async fn require_token(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    mut request: Request,
    next: Next,
) -> Response {
    let presented = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    let grant = match presented {
        Some(token) => grant_of(&state, token, &headers).await,
        None => None,
    };
    let Some(grant) = grant else {
        return AppError::new(
            StatusCode::UNAUTHORIZED,
            ErrorCode::Unauthorized,
            "missing or invalid bearer token",
        )
        .into_response();
    };
    // The policy point (docs/tasks/DOGFOOD.md §7): the route's level against the grant's.
    let pattern = request
        .extensions()
        .get::<MatchedPath>()
        .map(|p| p.as_str().to_owned())
        .unwrap_or_else(|| request.uri().path().to_owned());
    // An extension's token is logged by name, so what it did can be traced to it.
    if let crate::access::Grant::Extension { name, level } = &grant {
        tracing::info!(extension = %name, ?level, method = %request.method(), route = %pattern, "extension request");
    }
    if let crate::access::Grant::Device { name, level, .. } = &grant {
        if crate::access::required(request.method(), &pattern) == crate::access::Level::Admin {
            tracing::info!(device = %name, ?level, method = %request.method(), route = %pattern, "device request");
        } else {
            tracing::debug!(device = %name, ?level, method = %request.method(), route = %pattern, "device request");
        }
    }
    let device_cancel = if let crate::access::Grant::Device { id, .. } = &grant {
        // A revoke between authentication and this lookup must refuse this request too.
        match state.devices.cancellation(id).await {
            Some(cancel) => Some(cancel),
            None => {
                return AppError::new(
                    StatusCode::UNAUTHORIZED,
                    ErrorCode::Unauthorized,
                    "device revoked",
                )
                .into_response();
            }
        }
    } else {
        None
    };
    let streaming = pattern == "/v1/events" || pattern == "/v1/terminals/{id}/output";
    match crate::access::refusal(&grant, request.method(), &pattern) {
        None => {
            // Handlers that act as the caller read who it is from here, never from the body.
            request.extensions_mut().insert(grant);
            let response = next.run(request).await;
            if streaming && let Some(cancel) = device_cancel {
                let (parts, body) = response.into_parts();
                let stream = futures::StreamExt::take_until(
                    body.into_data_stream(),
                    cancel.cancelled_owned(),
                );
                Response::from_parts(parts, axum::body::Body::from_stream(stream))
            } else {
                response
            }
        }
        Some(why) => {
            AppError::new(StatusCode::FORBIDDEN, ErrorCode::Forbidden, why).into_response()
        }
    }
}

/// What a presented token may do: the hub's token everything, the read-only token read,
/// an agent's session token nothing here, an extension's token what its call was issued for.
/// A device token's request may report the device's system (`x-crossagents-client-os`).
async fn grant_of(
    state: &AppState,
    token: &str,
    headers: &HeaderMap,
) -> Option<crate::access::Grant> {
    use crate::access::{Grant, Level};
    if constant_time_eq(token.as_bytes(), state.token.as_bytes()) {
        Some(Grant::Level(Level::Admin))
    } else if constant_time_eq(token.as_bytes(), state.read_token.as_bytes()) {
        Some(Grant::Level(Level::Read))
    } else if state.tokens.agent(token).await.is_some() {
        Some(Grant::Agent)
    } else if let Some((name, level)) = state.runner.token(token) {
        Some(Grant::Extension { name, level })
    } else if token.starts_with("cad_") {
        match state
            .devices
            .authenticate_reporting(state.store().as_ref(), token, reported_os(headers))
            .await
        {
            Ok(Some((d, _))) => Some(Grant::Device {
                id: d.id,
                name: d.name,
                kind: d.kind,
                level: d.level,
            }),
            Ok(None) => None,
            Err(error) => {
                tracing::error!(%error, "device authentication failed");
                None
            }
        }
    } else {
        None
    }
}

/// The system a client reported in `x-crossagents-client-os`; empty or missing is none.
fn reported_os(headers: &HeaderMap) -> Option<crossagents_core::DeviceOs> {
    headers
        .get(crossagents_core::DeviceOs::HEADER)
        .and_then(|v| v.to_str().ok())
        .and_then(crossagents_core::DeviceOs::parse_reported)
}

/// Resolves the agent behind a per-session token and passes it on as an extension.
async fn require_agent_token(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    mut request: Request,
    next: Next,
) -> Response {
    let presented = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    let agent = match presented {
        Some(token) => match state.tokens.agent(token).await {
            Some(id) => state.store().get_agent(&AgentKey::Id(id)).await.ok(),
            None => None,
        },
        None => None,
    };
    // A node credential is valid, but no existing HTTP channel is its node channel.
    if agent.is_none()
        && let Some(token) = presented
        && let Some(crate::access::Grant::Device {
            kind: crossagents_core::DeviceKind::Node,
            ..
        }) = grant_of(&state, token, &headers).await
    {
        return AppError::new(
            StatusCode::FORBIDDEN,
            ErrorCode::Forbidden,
            "node tokens only use the node channel (B1)",
        )
        .into_response();
    }
    match agent {
        Some(agent) => {
            request.extensions_mut().insert(agent);
            next.run(request).await
        }
        None => AppError::new(
            StatusCode::UNAUTHORIZED,
            ErrorCode::Unauthorized,
            "missing or invalid agent token",
        )
        .into_response(),
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

// ---------------------------------------------------------------------------------------
// Handlers

async fn health() -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "ok".into(),
        api: API_VERSION.into(),
    })
}

async fn info(State(state): State<Arc<AppState>>) -> Json<HubInfo> {
    Json(HubInfo {
        version: VERSION.into(),
        commit: option_env!("CROSSAGENTS_COMMIT").map(str::to_owned),
        debug: cfg!(debug_assertions),
        api: API_VERSION.into(),
        pid: std::process::id(),
        home: state.home.display().to_string(),
        started_at: state.started_at,
        features: FEATURES.iter().map(|f| (*f).to_owned()).collect(),
        machine: Some(crossagents_api_types::HubMachine {
            os: crossagents_core::DeviceOs::current(),
            hostname: hostname(),
        }),
    })
}

/// This machine's host name, or an empty string when it cannot be read.
fn hostname() -> String {
    let from_env = std::env::var(if cfg!(windows) {
        "COMPUTERNAME"
    } else {
        "HOSTNAME"
    })
    .ok()
    .map(|v| v.trim().to_owned())
    .filter(|v| !v.is_empty());
    from_env
        .or_else(|| {
            use crossagents_core::process::NoWindow;
            let mut cmd = std::process::Command::new("hostname");
            cmd.no_window();
            cmd.output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
                .filter(|v| !v.is_empty())
        })
        .unwrap_or_default()
}

#[derive(Deserialize)]
struct ListAgentsQuery {
    #[serde(default)]
    run: Option<String>,
}

async fn agent_target_os(state: &AppState, agent: &Agent) -> crossagents_core::DeviceOs {
    if let Some(node) = agent
        .node
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty() && !n.eq_ignore_ascii_case(crate::builtin_node::LOCAL))
    {
        if let Some(info) = state.remote_nodes.resolve_online(node).await {
            return crossagents_core::DeviceOs::parse_reported(&info.os)
                .unwrap_or(crossagents_core::DeviceOs::Other);
        }
        return crossagents_core::DeviceOs::Other;
    }
    crossagents_core::DeviceOs::current()
}

async fn list_agents(
    State(state): State<Arc<AppState>>,
    Query(query): Query<ListAgentsQuery>,
) -> ApiResult<Json<ListAgentsResponse>> {
    let policy = if let Some(id) = query.run {
        let run = state
            .store()
            .list_runs()
            .await?
            .into_iter()
            .find(|r| r.id.to_string() == id)
            .ok_or_else(|| crossagents_core::CoreError::Conflict("no such run".into()))?;
        Some(run.config.policy)
    } else {
        None
    };
    let agents = state.store().list_agents().await?;
    let mut unusable = Vec::new();
    let mut unguarded = Vec::new();
    for agent in &agents {
        unguarded.push(crossagents_orchestrator::approval::unguarded(
            agent,
            policy.as_ref(),
        ));
        let target_os = agent_target_os(&state, agent).await;
        let effective =
            crossagents_orchestrator::approval::effective_permission(agent, policy.as_ref());
        let constraint = state
            .runtime
            .permission_constraint_for_os(&agent.plugin, target_os, effective);
        unusable.push(
            crossagents_orchestrator::approval::unusable_for_with_constraint(
                state.store().as_ref(),
                agent,
                policy.as_ref(),
                constraint,
            )
            .await?,
        );
    }
    // Who each one is now: its claim, the teammate a session came from, its strengths.
    let relations =
        crossagents_orchestrator::relations::Relations::of(state.store().as_ref(), &agents).await?;
    let now = agents
        .iter()
        .map(|a| relations.now.get(&a.id).cloned())
        .collect();
    let session_of = agents
        .iter()
        .map(|a| relations.session_of.get(&a.id).cloned())
        .collect();
    let strengths = agents
        .iter()
        .map(|a| relations.strengths_of(a.id).to_vec())
        .collect();
    Ok(Json(ListAgentsResponse {
        agents,
        unusable,
        unguarded,
        now,
        session_of,
        strengths,
    }))
}

#[derive(Deserialize)]
struct SessionCandidatesQuery {
    /// The workspace; absent: the standalone chats, each in its own `<home>/chats/<id>`.
    #[serde(default)]
    repo: Option<String>,
    /// Select a run when a workspace has more than one plan awaiting approval.
    #[serde(default)]
    run: Option<String>,
}

async fn session_candidates(
    State(state): State<Arc<AppState>>,
    Query(query): Query<SessionCandidatesQuery>,
) -> ApiResult<Json<crossagents_api_types::ListSessionCandidatesResponse>> {
    let candidates = match query.repo.as_deref().filter(|r| !r.is_empty()) {
        Some(repo) => {
            state
                .orchestrator
                .session_candidates(std::path::Path::new(repo))
                .await?
        }
        None => {
            state
                .orchestrator
                .chat_candidates(&state.home.join("chats"))
                .await?
        }
    };
    // PlanDock currently asks by workspace. If exactly one plan there awaits approval,
    // its policy is the context in which these candidates would be assigned.
    let policy = if let Some(repo) = query.repo.as_deref().filter(|r| !r.is_empty()) {
        let runs: Vec<_> = state
            .store()
            .list_runs()
            .await?
            .into_iter()
            .filter(|r| {
                r.repo == std::path::Path::new(repo)
                    && r.status == crossagents_core::RunStatus::AwaitingApproval
                    && query.run.as_ref().is_none_or(|id| r.id.to_string() == *id)
            })
            .collect();
        if query.run.is_some() && runs.is_empty() {
            return Err(crossagents_core::CoreError::Conflict(
                "no matching plan awaiting approval in this workspace".into(),
            )
            .into());
        }
        if runs
            .iter()
            .skip(1)
            .any(|r| r.config.policy.approvals != runs[0].config.policy.approvals)
        {
            // A workspace-only request cannot identify which plan the GUI is showing.
            // Keep it working with chat context until it can supply the run identifier.
            None
        } else {
            runs.into_iter().next().map(|r| r.config.policy)
        }
    } else {
        None
    };
    let mut sessions = Vec::new();
    for candidate in candidates {
        let target_os = agent_target_os(&state, &candidate.agent).await;
        let effective = crossagents_orchestrator::approval::effective_permission(
            &candidate.agent,
            policy.as_ref(),
        );
        let constraint = state.runtime.permission_constraint_for_os(
            &candidate.agent.plugin,
            target_os,
            effective,
        );
        let unusable = crossagents_orchestrator::approval::unusable_for_with_constraint(
            state.store().as_ref(),
            &candidate.agent,
            policy.as_ref(),
            constraint,
        )
        .await?;
        sessions.push(crossagents_api_types::SessionCandidate {
            can_use: candidate.can_use(),
            unguarded: crossagents_orchestrator::approval::unguarded(
                &candidate.agent,
                policy.as_ref(),
            ),
            reason: candidate.reason.map(|r| r.word().to_owned()),
            unusable,
            agent: candidate.agent,
            state: candidate.state,
            busy_with: candidate.busy_with,
            last_execution: candidate.last_execution,
        });
    }
    Ok(Json(crossagents_api_types::ListSessionCandidatesResponse {
        sessions,
    }))
}

/// The claim lookup is advisory: a run may claim after it; only claim_agent excludes
/// competing runs atomically. Chat itself does not claim.
async fn start_chat(
    State(state): State<Arc<AppState>>,
    Path(key): Path<String>,
    Json(req): Json<crossagents_api_types::StartChatRequest>,
) -> ApiResult<(StatusCode, Json<SendMessageResponse>)> {
    let uploads = req.attachments.unwrap_or_default();
    let ref_inputs = req.session_refs.unwrap_or_default();
    if req.text.trim().is_empty() && uploads.is_empty() && ref_inputs.is_empty() {
        return Err(
            AppError::bad_request("text must not be empty").with_reason(QueuedReason::Empty)
        );
    }
    let key = AgentKey::parse(&key);
    let agent = state.store().get_agent(&key).await?;
    state.orchestrator.chat_available(&agent).await?;
    if agent.archived_at.is_some() {
        if !req.restore {
            return Err(AppError::new(
                StatusCode::CONFLICT,
                ErrorCode::Conflict,
                format!(
                    "{} is archived: restore it first with restore: true",
                    agent.name
                ),
            )
            .with_reason(QueuedReason::Archived));
        }
        state.runtime.archive(&key, false).await?;
    }
    let text = req.text;
    let mut attachments = store_uploads(&state, &key, uploads).await?;
    let (session_refs, session_context) = crate::session_refs::resolve_for_delivery(
        state.store().as_ref(),
        &state.home,
        &ref_inputs,
        crate::runtime::is_remote_agent(&agent).then_some((agent.id, &mut attachments)),
    )
    .await?;
    let envelope = Envelope {
        attachments,
        session_refs,
        session_context,
        ..Envelope::new(MessageSource::Human, text.clone())
    };
    let delivery = state.runtime.send_envelope(&key, envelope).await?;
    // Files or bare greetings alone leave the topic as it was; a real request distills a short title.
    if let Some(topic) = crossagents_core::names::semantic_topic(&text) {
        state.runtime.set_topic(&key, Some(topic)).await?;
    }
    Ok((StatusCode::ACCEPTED, Json(message_response(delivery))))
}

async fn create_agent(
    State(state): State<Arc<AppState>>,
    Json(req): Json<CreateAgentRequest>,
) -> ApiResult<(StatusCode, Json<Agent>)> {
    let target_node = req
        .node
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty() && !n.eq_ignore_ascii_case(crate::builtin_node::LOCAL));
    let remote_node = match target_node {
        Some(node_key) => Some(
            state
                .remote_nodes
                .resolve_online(node_key)
                .await
                .ok_or_else(|| {
                    AppError::bad_request(format!(
                        "远程节点 {node_key:?} 当前不在线或不存在；请先在该机器上运行 `crossagents node run`"
                    ))
                })?,
        ),
        None => None,
    };
    let target_os = remote_node
        .as_ref()
        .map(|n| {
            crossagents_core::DeviceOs::parse_reported(&n.os)
                .unwrap_or(crossagents_core::DeviceOs::Other)
        })
        .unwrap_or_else(crossagents_core::DeviceOs::current);
    let requested_permission = req
        .config
        .get("permission")
        .and_then(|v| serde_json::from_value::<crossagents_core::PermissionPolicy>(v.clone()).ok());
    if requested_permission == Some(crossagents_core::PermissionPolicy::Guard)
        && let Some(reason) = state
            .runtime
            .plugins()
            .config(&req.plugin)
            .and_then(|c| c.bypass_only_reason_for(target_os).map(str::to_owned))
    {
        return Err(AppError::bad_request(reason));
    }
    let chats_dir = state.home.join("chats");
    let name_dir: Option<PathBuf> = {
        let raw = req.cwd.trim();
        if !raw.is_empty() {
            Some(PathBuf::from(raw))
        } else if let Some(node) = &remote_node {
            if node.chats_dir.as_deref().is_some_and(|s| !s.is_empty()) {
                None
            } else {
                let d = node.default_cwd.trim();
                (!d.is_empty()).then(|| PathBuf::from(d))
            }
        } else {
            None
        }
    };
    let (name, name_source) = crate::identity::free_name_in(
        state.store().as_ref(),
        req.name.as_deref(),
        false,
        &crate::identity::denied_words(state.runtime.plugins()),
        name_dir.as_deref(),
        Some(&chats_dir),
    )
    .await?;
    if let Some(node) = &remote_node {
        if req.plugin != crossagents_core::EXTERNAL_PLUGIN
            && !node.plugins.is_empty()
            && !node
                .plugins
                .iter()
                .any(|p| p.name == req.plugin && p.installed)
        {
            let available: Vec<&str> = node
                .plugins
                .iter()
                .filter(|p| p.installed)
                .map(|p| p.name.as_str())
                .collect();
            return Err(AppError::bad_request(format!(
                "节点 {:?} 上未安装插件 {:?}（已安装：{}）",
                node.name,
                req.plugin,
                if available.is_empty() {
                    "无".to_owned()
                } else {
                    available.join(", ")
                }
            )));
        }
    } else {
        if req.plugin != crossagents_core::EXTERNAL_PLUGIN
            && !state.runtime.plugins().contains(&req.plugin)
        {
            return Err(AppError::bad_request(format!(
                "unknown plugin {:?} (available: {})",
                req.plugin,
                state.runtime.plugins().names().join(", ")
            )));
        }
        // A CLI older than the description's minimum does not register an agent
        // (docs/research/multica.md §2.9). A CLI that has not answered its version yet is
        // started as before: unknown is not too old.
        if req.plugin != crossagents_core::EXTERNAL_PLUGIN
            && let Some(driver) = state.runtime.plugins().get(&req.plugin)
            && let Some(status) = driver.cli_status().await
        {
            let version = status
                .located
                .as_ref()
                .and_then(|located| located.version.clone());
            if let Some(config) = state.runtime.plugins().config(&req.plugin)
                && config.too_old(version.as_deref())
            {
                return Err(AppError::bad_request(format!(
                    "the {} CLI on this machine is too old (version {}, needs {} or newer): \
                     upgrade it on the Agents page",
                    req.plugin,
                    version.as_deref().unwrap_or("unknown"),
                    config.min_version.as_deref().unwrap_or(""),
                )));
            }
        }
    }
    if let Some(driver) = &req.driver {
        driver.parse::<DriverKind>()?;
        if remote_node.is_none() && !state.runtime.plugins().has_driver(driver) {
            let known: Vec<String> = state
                .runtime
                .plugins()
                .driver_kinds()
                .into_iter()
                .map(|k| k.as_str().to_owned())
                .collect();
            return Err(CoreError::Unsupported(format!(
                "driver {driver:?} (registered: {})",
                known.join(", ")
            ))
            .into());
        }
    }
    let mut profile = req.profile.normalized()?;
    crate::avatars::assign_new(&state.home, state.store(), &mut profile).await?;
    if let Some(node) = &remote_node
        && let Some(account) = req
            .config
            .get("account")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        if !state
            .remote_nodes
            .has_capability(&node.id, crossagents_node::CAPABILITY_ACCOUNT_BINDING)
            .await
        {
            return Err(AppError::bad_request(format!(
                "节点 {} 版本较旧，不支持多账号隔离绑定（账号 {account:?}）；请先升级该节点，或清除账号绑定使用默认登录",
                node.name
            )));
        }
        if let Some(existing) = state.remote_nodes.find_account(&node.id, account).await
            && existing.account.provider != req.plugin
        {
            return Err(AppError::bad_request(format!(
                "节点 {} 上的账号 {account:?} 属于 {}，不能绑定到 {}",
                node.name, existing.account.provider, req.plugin
            )));
        }
    } else if remote_node.is_none()
        && let Some(account) = req.config.get("account").and_then(|v| v.as_str())
    {
        state.accounts.check_binding(&req.plugin, account).await?;
    }
    let id = AgentId::new();
    let mut config = req.config;
    let cwd = if let Some(node) = &remote_node {
        let raw = req.cwd.trim();
        if req.worktree == Some(true) {
            if raw.is_empty() {
                return Err(AppError::bad_request(
                    "创建远程独立 Git worktree 需要先指定仓库目录",
                ));
            }
            if !state
                .remote_nodes
                .has_capability(&node.id, crossagents_node::CAPABILITY_WORKSPACES)
                .await
            {
                return Err(AppError::bad_request(format!(
                    "节点 {} 版本较旧，暂不支持远程创建独立 Git worktree（请升级该节点后重试）",
                    node.name
                )));
            }
            let short = id.to_string().chars().take(8).collect::<String>();
            let resp: crossagents_api_types::NodeChatWorktreeResponse = state
                .remote_nodes
                .call(
                    &node.id,
                    crossagents_api_types::NodeRpcOp::Workspace(
                        crossagents_api_types::NodeWorkspaceOp::ChatWorktreeCreate {
                            repo: raw.to_owned(),
                            short_id: short,
                        },
                    ),
                    Duration::from_secs(60),
                )
                .await?;
            if let Some(obj) = config.as_object_mut() {
                obj.insert(
                    "worktree".into(),
                    serde_json::json!({
                        "repo": resp.repo,
                        "branch": resp.branch,
                        "path": resp.path,
                    }),
                );
            }
            PathBuf::from(resp.path)
        } else if raw.is_empty() {
            if let Some(chats) = node.chats_dir.as_deref().filter(|s| !s.is_empty()) {
                let sep = if node.os.eq_ignore_ascii_case("windows") {
                    '\\'
                } else {
                    '/'
                };
                PathBuf::from(format!("{}{sep}{id}", chats.trim_end_matches(['/', '\\'])))
            } else if !node.default_cwd.trim().is_empty() {
                PathBuf::from(node.default_cwd.trim())
            } else {
                PathBuf::from(".")
            }
        } else {
            PathBuf::from(raw)
        }
    } else {
        // No directory: a chat outside any project gets its own under the hub home (by id: the
        // name can change).
        let dir = if req.cwd.trim().is_empty() {
            let dir = state.home.join("chats").join(id.to_string());
            std::fs::create_dir_all(&dir).map_err(|e| {
                AppError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    ErrorCode::Internal,
                    format!("creating {}: {e}", dir.display()),
                )
            })?;
            dir
        } else if req.worktree == Some(true) {
            let base = dunce::canonicalize(&req.cwd)
                .map_err(|e| AppError::bad_request(format!("cwd {:?}: {e}", req.cwd)))?;
            if !base.is_dir() {
                return Err(AppError::bad_request(format!(
                    "cwd {:?} is not a directory",
                    req.cwd
                )));
            }
            let short = id.to_string().chars().take(8).collect::<String>();
            let branch = format!("ca/chat-{short}");
            let wt_root = state.home.join("worktrees");
            let wt_dir = wt_root.join(format!("chat-{short}"));
            let base_clone = base.clone();
            let wt_clone = wt_dir.clone();
            let branch_clone = branch.clone();
            let repo_root = tokio::task::spawn_blocking(move || -> Result<String, String> {
                let rev = std::process::Command::new("git")
                    .args([
                        "-C",
                        &base_clone.to_string_lossy(),
                        "rev-parse",
                        "--show-toplevel",
                    ])
                    .output()
                    .map_err(|e| format!("running git: {e}"))?;
                if !rev.status.success() {
                    return Err("该目录不是 Git 仓库，无法创建独立 worktree".into());
                }
                let top = String::from_utf8_lossy(&rev.stdout).trim().to_owned();
                if let Some(parent) = wt_clone.parent() {
                    std::fs::create_dir_all(parent)
                        .map_err(|e| format!("creating worktree dir: {e}"))?;
                }
                let add = std::process::Command::new("git")
                    .args([
                        "-C",
                        &top,
                        "worktree",
                        "add",
                        "-b",
                        &branch_clone,
                        &wt_clone.to_string_lossy(),
                        "HEAD",
                    ])
                    .output()
                    .map_err(|e| format!("running git worktree add: {e}"))?;
                if !add.status.success() {
                    let stderr = String::from_utf8_lossy(&add.stderr).trim().to_owned();
                    return Err(format!("创建 Git worktree 失败：{stderr}"));
                }
                Ok(top)
            })
            .await
            .map_err(|e| {
                AppError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    ErrorCode::Internal,
                    format!("worktree task: {e}"),
                )
            })?
            .map_err(AppError::bad_request)?;
            if let Some(obj) = config.as_object_mut() {
                obj.insert("worktree_repo".into(), serde_json::Value::String(repo_root));
                obj.insert("worktree_branch".into(), serde_json::Value::String(branch));
            }
            wt_dir
        } else {
            req.cwd.clone().into()
        };
        let cwd = dunce::canonicalize(&dir)
            .map_err(|e| AppError::bad_request(format!("cwd {:?}: {e}", req.cwd)))?;
        if !cwd.is_dir() {
            return Err(AppError::bad_request(format!(
                "cwd {:?} is not a directory",
                req.cwd
            )));
        }
        cwd
    };
    let topic = req
        .topic
        .map(|t| t.trim().chars().take(120).collect::<String>())
        .filter(|t| !t.is_empty());
    let agent = Agent {
        node: remote_node.map(|n| n.id),
        id,
        name_source,
        topic,
        archived_at: None,
        home: cwd.clone(),
        name,
        plugin: req.plugin,
        driver: req.driver,
        model: req.model,
        role: req.role.unwrap_or_default(),
        cwd,
        config,
        status: AgentStatus::Stopped,
        created_at: Utc::now(),
        profile,
    };
    state.store().insert_agent(&agent).await?;
    state
        .bus
        .publish(EventKind::AgentCreated {
            agent: agent.clone(),
        })
        .await?;
    Ok((StatusCode::CREATED, Json(agent)))
}

async fn get_agent(
    State(state): State<Arc<AppState>>,
    Path(key): Path<String>,
) -> ApiResult<Json<Agent>> {
    Ok(Json(state.store().get_agent(&AgentKey::parse(&key)).await?))
}

/// Replaces the agent's card. A new persona reaches the agent when its next session opens.
async fn update_profile(
    State(state): State<Arc<AppState>>,
    Path(key): Path<String>,
    Json(profile): Json<AgentProfile>,
) -> ApiResult<Json<Agent>> {
    let profile = profile.normalized()?;
    let mut agent = state.store().get_agent(&AgentKey::parse(&key)).await?;
    state
        .store()
        .update_agent_profile(agent.id, &profile)
        .await?;
    agent.profile = profile;
    state
        .bus
        .publish(EventKind::AgentUpdated {
            agent: agent.clone(),
        })
        .await?;
    Ok(Json(agent))
}

/// `POST /v1/agents/{key}/settings`: which of Claude Code's settings the agent loads, and
/// whether their hooks may run (docs/tasks/DOGFOOD.md §6, SELF.md §B5). The CLI reads both
/// only at launch, so an idle session is stopped and resumes with them on the next message; a
/// busy one keeps the old ones until it next starts.
async fn agent_settings(
    State(state): State<Arc<AppState>>,
    Path(key): Path<String>,
    Json(req): Json<AgentSettingsRequest>,
) -> ApiResult<Json<Agent>> {
    let mut agent = state.store().get_agent(&AgentKey::parse(&key)).await?;
    if !agent.config.is_object() {
        agent.config = serde_json::json!({});
    }
    let before = agent.config.get("setting_sources").cloned();
    let hooks_before = agent.config.get("allow_hooks").cloned();
    let permission_before = agent.config.get("permission").cloned();
    let proxy_before = agent.config.get("proxy").cloned();
    if let Some(proxy) = req.proxy {
        match proxy.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(raw) => {
                let normalized = crossagents_drivers::process::normalize_proxy_url(raw)
                    .ok_or_else(|| {
                        AppError::bad_request(format!(
                            "invalid proxy address {raw:?} (expected \"direct\", http://host:port or socks5://host:port)"
                        ))
                    })?;
                agent.config["proxy"] = normalized.into();
            }
            None => {
                agent.config.as_object_mut().unwrap().remove("proxy");
            }
        }
    }
    if let Some(permission) = req.permission {
        if permission == Some(crossagents_core::PermissionPolicy::Guard) {
            let target_os = agent_target_os(&state, &agent).await;
            if let Some(reason) = state
                .runtime
                .plugins()
                .config(&agent.plugin)
                .and_then(|c| c.bypass_only_reason_for(target_os).map(str::to_owned))
            {
                return Err(AppError::bad_request(reason));
            }
        }
        match permission {
            Some(p) => {
                agent.config["permission"] = serde_json::to_value(p).expect("permission serializes")
            }
            None => {
                agent.config.as_object_mut().unwrap().remove("permission");
            }
        }
    }
    // Off is the default, so it is stored as absence: one shape for "never chose".
    if let Some(allow) = req.allow_hooks {
        if allow {
            agent.config["allow_hooks"] = true.into();
        } else {
            agent.config.as_object_mut().unwrap().remove("allow_hooks");
        }
    }
    match req.setting_sources {
        None => {
            agent
                .config
                .as_object_mut()
                .unwrap()
                .remove("setting_sources");
        }
        Some(sources) => {
            let sources: Vec<&str> = sources
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect();
            if let Some(bad) = sources
                .iter()
                .find(|s| !["user", "project", "local"].contains(s))
            {
                return Err(AppError::bad_request(format!(
                    "unknown setting source {bad:?} (user, project, local)"
                )));
            }
            agent.config["setting_sources"] = sources.join(",").into();
        }
    }
    state
        .store()
        .update_agent_config(agent.id, &agent.config)
        .await?;
    if (agent.config.get("setting_sources").cloned() != before
        || agent.config.get("allow_hooks").cloned() != hooks_before
        || agent.config.get("permission").cloned() != permission_before
        || agent.config.get("proxy").cloned() != proxy_before)
        && agent.status == AgentStatus::Idle
    {
        state.runtime.stop(&AgentKey::Id(agent.id)).await?;
        agent.status = AgentStatus::Stopped;
    }
    state
        .bus
        .publish(EventKind::AgentUpdated {
            agent: agent.clone(),
        })
        .await?;
    Ok(Json(agent))
}

async fn delete_agent(
    State(state): State<Arc<AppState>>,
    Path(key): Path<String>,
) -> ApiResult<StatusCode> {
    let agent = state.store().get_agent(&AgentKey::parse(&key)).await?;
    state.runtime.stop(&AgentKey::Id(agent.id)).await?;
    // A lead keeping an ended run's checkout: the checkout goes with it.
    if let Err(err) = state.orchestrator.lead_left(&agent).await {
        tracing::warn!(agent = %agent.name, error = %err, "cannot remove the run checkout");
    }
    state.store().delete_agent(agent.id).await?;
    state.runtime.forget_agent(agent.id).await;
    if let Err(err) = crate::attachments::remove(&state.home, agent.id) {
        tracing::warn!(agent = %agent.name, error = %err, "cannot remove the agent's attachments");
    }
    state
        .bus
        .publish(EventKind::AgentRemoved {
            id: agent.id,
            name: agent.name,
        })
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn start_agent(
    State(state): State<Arc<AppState>>,
    Path(key): Path<String>,
) -> ApiResult<Json<Agent>> {
    let agent = state.runtime.start(&AgentKey::parse(&key)).await?;
    Ok(Json(
        state.store().get_agent(&AgentKey::Id(agent.id)).await?,
    ))
}

async fn rename_agent(
    State(state): State<Arc<AppState>>,
    Path(key): Path<String>,
    Json(req): Json<RenameAgentRequest>,
) -> ApiResult<Json<Agent>> {
    let parsed_key = AgentKey::parse(&key);
    if req.random == Some(true) {
        let agent = state.store().get_agent(&parsed_key).await?;
        let chats_dir = state.home.join("chats");
        let (name, _) = crate::identity::free_name_in(
            state.store().as_ref(),
            None,
            true,
            &crate::identity::denied_words(state.runtime.plugins()),
            Some(agent.home()),
            Some(&chats_dir),
        )
        .await?;
        return Ok(Json(
            state
                .runtime
                .rename_with_source(&parsed_key, &name, crossagents_core::NameSource::Generated)
                .await?,
        ));
    }
    Ok(Json(state.runtime.rename(&parsed_key, &req.name).await?))
}

async fn set_topic(
    State(state): State<Arc<AppState>>,
    Path(key): Path<String>,
    Json(req): Json<SetTopicRequest>,
) -> ApiResult<Json<Agent>> {
    Ok(Json(
        state
            .runtime
            .set_topic(&AgentKey::parse(&key), req.topic)
            .await?,
    ))
}

/// Moves a session to another working directory (rehoming a chat into a project).
async fn set_agent_cwd(
    State(state): State<Arc<AppState>>,
    Path(key): Path<String>,
    Json(req): Json<crossagents_api_types::SetCwdRequest>,
) -> ApiResult<Json<Agent>> {
    let raw = req.cwd.trim();
    if raw.is_empty() {
        return Err(AppError::bad_request("cwd must not be empty"));
    }
    let parsed_key = AgentKey::parse(&key);
    let existing = state.store().get_agent(&parsed_key).await?;
    let cwd = if crate::runtime::is_remote_agent(&existing) {
        PathBuf::from(raw)
    } else {
        let cwd = dunce::canonicalize(raw)
            .map_err(|e| AppError::bad_request(format!("cwd {raw:?}: {e}")))?;
        if !cwd.is_dir() {
            return Err(AppError::bad_request(format!(
                "cwd {raw:?} is not a directory"
            )));
        }
        cwd
    };
    Ok(Json(state.runtime.place(&parsed_key, &cwd, false).await?))
}

/// What the session works on for a run now (docs/tasks/S1.md §3.3).
async fn agent_execution(
    State(state): State<Arc<AppState>>,
    Path(key): Path<String>,
) -> ApiResult<Json<AgentExecutionResponse>> {
    let agent = state.store().get_agent(&AgentKey::parse(&key)).await?;
    let execution = state
        .orchestrator
        .execution_of(agent.id)
        .await?
        .map(|e| AgentExecution {
            run_id: e.claim.run_id,
            run_title: e.run_title,
            task_id: e.claim.task_id,
            task_key: e.task_key,
            role: e.claim.role,
            fresh: e.claim.fresh,
            since: e.claim.since,
        });
    Ok(Json(AgentExecutionResponse { execution }))
}

/// The command that carries the session on in its own CLI (docs/TODO.md §十五). Always 200
/// for a known agent: why it cannot be done is part of the answer.
async fn resume_command(
    State(state): State<Arc<AppState>>,
    Path(key): Path<String>,
) -> ApiResult<Json<crossagents_api_types::ResumeCommandResponse>> {
    Ok(Json(
        state.runtime.resume_command(&AgentKey::parse(&key)).await?,
    ))
}

/// The person stops what the session does on a task: the execution ends as interrupted, the
/// session goes back to its workspace (or is archived, an execution session), and the task's
/// issuer is told. Returns the task.
async fn interrupt_execution(
    State(state): State<Arc<AppState>>,
    Path(key): Path<String>,
) -> ApiResult<Json<Task>> {
    let agent = state.store().get_agent(&AgentKey::parse(&key)).await?;
    Ok(Json(
        state.orchestrator.interrupt_execution(agent.id).await?,
    ))
}

async fn archive_agent(
    State(state): State<Arc<AppState>>,
    Path(key): Path<String>,
    Json(req): Json<ArchiveAgentRequest>,
) -> ApiResult<Json<Agent>> {
    let agent = state
        .runtime
        .archive(&AgentKey::parse(&key), req.archived)
        .await?;
    // A lead keeping an ended run's checkout gives it up while archived (docs/tasks/W1.md §11).
    let checkout = if req.archived {
        state.orchestrator.lead_left(&agent).await
    } else {
        state.orchestrator.lead_returned(&agent).await
    };
    if let Err(err) = checkout {
        tracing::warn!(agent = %agent.name, error = %err, "cannot update the run checkout");
    }
    Ok(Json(agent))
}

async fn set_model(
    State(state): State<Arc<AppState>>,
    Path(key): Path<String>,
    Json(req): Json<SetModelRequest>,
) -> ApiResult<Json<Agent>> {
    let model = req
        .model
        .map(|m| m.trim().to_owned())
        .filter(|m| !m.is_empty());
    let effort = req.effort.map(|e| e.trim().to_owned());
    Ok(Json(
        state
            .runtime
            .set_model(&AgentKey::parse(&key), model, effort)
            .await?,
    ))
}

/// Lets an agent that runs outside the hub join: a fresh token (the previous one stops
/// working) and the MCP configuration to paste into it.
async fn connect_agent(
    State(state): State<Arc<AppState>>,
    Path(key): Path<String>,
) -> ApiResult<Json<ConnectInfo>> {
    let agent = state.store().get_agent(&AgentKey::parse(&key)).await?;
    if agent.plugin != crossagents_core::EXTERNAL_PLUGIN {
        return Err(AppError::bad_request(format!(
            "{} is run by the hub; only external agents connect themselves",
            agent.name
        )));
    }
    let token = state.tokens.issue(agent.id).await;
    let (command, args) = state
        .mcp_command
        .split_first()
        .map(|(c, a)| (c.clone(), a.to_vec()))
        .unwrap_or_default();
    let env = serde_json::json!({
        crate::collab::URL_ENV: state.url,
        crate::collab::TOKEN_ENV: token,
    });
    let json_config = serde_json::to_string_pretty(&serde_json::json!({
        "mcpServers": { "crossagents": { "command": command, "args": args, "env": env } }
    }))
    .unwrap_or_default();
    let toml_args = args
        .iter()
        .map(|a| format!("{a:?}"))
        .collect::<Vec<_>>()
        .join(", ");
    let toml_config = format!(
        "[mcp_servers.crossagents]\ncommand = {command:?}\nargs = [{toml_args}]\nenv = {{ {} = {:?}, {} = {:?} }}\n",
        crate::collab::URL_ENV,
        state.url,
        crate::collab::TOKEN_ENV,
        token
    );
    Ok(Json(ConnectInfo {
        agent: agent.name,
        token,
        json_config,
        toml_config,
        instructions: crossagents_orchestrator::protocol::guide(agent.role),
    }))
}

#[derive(Debug, Deserialize)]
struct NotesQuery {
    #[serde(default)]
    scope: crossagents_core::NoteScope,
    #[serde(default)]
    run: Option<String>,
}

async fn list_notes(
    State(state): State<Arc<AppState>>,
    Query(query): Query<NotesQuery>,
) -> ApiResult<Json<ListNotesResponse>> {
    let run_id = match (&query.scope, &query.run) {
        (crossagents_core::NoteScope::Run, Some(key)) => Some(resolve_run(&state, key).await?),
        _ => None,
    };
    Ok(Json(ListNotesResponse {
        notes: state.store().list_notes(query.scope, run_id, "").await?,
    }))
}

#[derive(Deserialize)]
struct SearchSessionsQuery {
    #[serde(default)]
    q: String,
    #[serde(default)]
    agent: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    archived: bool,
    #[serde(default)]
    limit: Option<usize>,
}

/// `GET /v1/search/sessions`: full-text search across past conversations (inputs, replies, topics).
async fn search_sessions(
    State(state): State<Arc<AppState>>,
    Query(query): Query<SearchSessionsQuery>,
) -> ApiResult<Json<SearchSessionsResponse>> {
    let q = query.q.trim().to_owned();
    if q.is_empty() {
        return Ok(Json(SearchSessionsResponse {
            query: q,
            hits: Vec::new(),
        }));
    }
    let agent = match query
        .agent
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(key) => Some(state.store().get_agent(&AgentKey::parse(key)).await?.id),
        None => None,
    };
    let hits = state
        .store()
        .search_sessions(&crossagents_core::SessionSearchQuery {
            query: q.clone(),
            agent,
            cwd: query
                .cwd
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned),
            include_archived: query.archived,
            limit: query.limit.unwrap_or(20).clamp(1, 50),
        })
        .await?;
    Ok(Json(SearchSessionsResponse { query: q, hits }))
}

#[derive(Deserialize)]
struct CouncilListQuery {
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(Deserialize)]
struct StartCouncilQuery {
    /// When `false` (default for GUI live polling), returns the initial `Running` record at once
    /// while seats execute in the background. When `true` (default), waits until completion.
    #[serde(default = "default_wait_true")]
    wait: bool,
}

fn default_wait_true() -> bool {
    true
}

/// `GET /v1/council`: list recent multi-model council consultations, newest first.
async fn list_councils(
    State(state): State<Arc<AppState>>,
    Query(query): Query<CouncilListQuery>,
) -> ApiResult<Json<ListCouncilsResponse>> {
    let councils = state
        .store()
        .list_councils(query.limit.unwrap_or(25).clamp(1, 100))
        .await?;
    Ok(Json(ListCouncilsResponse { councils }))
}

/// `GET /v1/council/{id}`: fetch one council consultation record (including live seat progress).
async fn get_council(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> ApiResult<Json<crossagents_core::CouncilRecord>> {
    let record = state.store().get_council(&id).await?;
    Ok(Json(record))
}

/// `POST /v1/council`: start a multi-model council consultation across 2..=5 seats.
async fn start_council(
    State(state): State<Arc<AppState>>,
    Query(query): Query<StartCouncilQuery>,
    Json(req): Json<StartCouncilRequest>,
) -> ApiResult<Json<crossagents_core::CouncilRecord>> {
    let (initial, handle) = crate::council::start_council(
        state.runtime.clone(),
        state.bus.clone(),
        crate::council::CouncilParams {
            question: req.question,
            context: req.context,
            mode: req.mode,
            members: req.members,
            cwd: req.cwd,
            requested_by: req.requested_by,
            home: state.home.clone(),
        },
    )
    .await?;
    if !query.wait {
        return Ok(Json(initial));
    }
    let finished = handle
        .await
        .map_err(|e| AppError::from(CoreError::Agent(format!("council task panicked: {e}"))))?;
    Ok(Json(finished))
}

/// The background board: every agent's reminders and watches, and the tasks being verified.
async fn background(State(state): State<Arc<AppState>>) -> ApiResult<Json<BackgroundResponse>> {
    use std::collections::HashMap;
    let store = state.store();
    let names: HashMap<AgentId, String> = store
        .list_agents()
        .await?
        .into_iter()
        .map(|a| (a.id, a.name))
        .collect();
    let name_of = |id: &AgentId| names.get(id).cloned().unwrap_or_else(|| id.to_string());

    let mut tasks: HashMap<TaskId, Task> = HashMap::new();
    let mut runs: HashMap<RunId, Run> = HashMap::new();
    // The run each agent works in: as a lead, a worker or a reviewer (the newest run wins).
    let mut agent_run: HashMap<AgentId, (DateTime<Utc>, RunId)> = HashMap::new();
    let mut note_agent = |agent: AgentId, at: DateTime<Utc>, run: RunId| {
        let slot = agent_run.entry(agent).or_insert((at, run));
        if at >= slot.0 {
            *slot = (at, run);
        }
    };
    for run in store.list_runs().await? {
        note_agent(run.planner, run.created_at, run.id);
        for task in store.list_tasks(run.id).await? {
            for agent in [task.assignee, task.reviewer].into_iter().flatten() {
                note_agent(agent, run.created_at, run.id);
            }
            tasks.insert(task.id, task);
        }
        runs.insert(run.id, run);
    }
    let run_of_agent = |id: &AgentId| agent_run.get(id).map(|(_, run)| *run);

    let reminders = store
        .list_reminders(None)
        .await?
        .into_iter()
        .map(|reminder| {
            let task = reminder.task.and_then(|id| tasks.get(&id));
            BackgroundReminder {
                owner_name: name_of(&reminder.owner),
                task_key: task.map(|t| t.key.clone()),
                run_id: task
                    .map(|t| t.run_id)
                    .or_else(|| run_of_agent(&reminder.owner)),
                reminder,
            }
        })
        .collect();

    let mut watches: Vec<BackgroundWatch> = store
        .list_watches(None)
        .await?
        .into_iter()
        .map(|watch| {
            let (target_name, run_id) = match &watch.target {
                crossagents_core::WatchTarget::Task { task_id } => match tasks.get(task_id) {
                    Some(t) => (format!("#{}", t.key), Some(t.run_id)),
                    None => (task_id.to_string(), None),
                },
                crossagents_core::WatchTarget::Agent { agent_id } => (name_of(agent_id), None),
            };
            BackgroundWatch {
                owner_name: name_of(&watch.owner),
                target_name,
                run_id: run_id.or_else(|| run_of_agent(&watch.owner)),
                watch,
            }
        })
        .collect();
    watches.sort_by_key(|a| std::cmp::Reverse(a.watch.created_at));

    let mut verifying: Vec<VerifyingTask> = tasks
        .values()
        .filter(|t| t.status == crossagents_core::TaskStatus::Verifying)
        .map(|t| VerifyingTask {
            task_id: t.id,
            run_id: t.run_id,
            run_title: runs
                .get(&t.run_id)
                .map(|r| r.title.clone())
                .unwrap_or_default(),
            key: t.key.clone(),
            title: t.title.clone(),
            assignee: t.assignee,
            assignee_name: t.assignee.as_ref().map(name_of),
            checks: t.spec.acceptance.len() as u32,
            since: t.updated_at,
        })
        .collect();
    verifying.sort_by_key(|a| a.since);

    Ok(Json(BackgroundResponse {
        reminders,
        watches,
        verifying,
    }))
}

/// Cancels an agent's reminder from the board, as `remind_cancel` does for its owner.
async fn cancel_reminder(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    // The same deletion `remind_cancel` makes, for any owner; an unknown id is a 404.
    state.store().delete_reminder(&id).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn stop_agent(
    State(state): State<Arc<AppState>>,
    Path(key): Path<String>,
) -> ApiResult<StatusCode> {
    state.runtime.stop(&AgentKey::parse(&key)).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn cancel_agent(
    State(state): State<Arc<AppState>>,
    Path(key): Path<String>,
) -> ApiResult<StatusCode> {
    state.runtime.cancel(&AgentKey::parse(&key)).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Has the agent summarise its history to free context.
async fn compact_agent(
    State(state): State<Arc<AppState>>,
    Path(key): Path<String>,
) -> ApiResult<StatusCode> {
    state.runtime.compact(&AgentKey::parse(&key)).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// The slash commands and skills the agent's own CLI brings, when it reports them.
async fn agent_commands(
    State(state): State<Arc<AppState>>,
    Path(key): Path<String>,
) -> ApiResult<Json<AgentCommandsResponse>> {
    Ok(Json(state.runtime.commands(&AgentKey::parse(&key)).await?))
}

/// Takes back a message that is still waiting for its turn.
async fn withdraw_message(
    State(state): State<Arc<AppState>>,
    Path((key, message_id)): Path<(String, String)>,
) -> ApiResult<StatusCode> {
    let message_id: MessageId = message_id
        .parse()
        .map_err(|_| AppError::bad_request("invalid message id"))?;
    state
        .runtime
        .withdraw(&AgentKey::parse(&key), message_id)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn send_message(
    State(state): State<Arc<AppState>>,
    Path(key): Path<String>,
    Json(req): Json<SendMessageRequest>,
) -> ApiResult<(StatusCode, Json<SendMessageResponse>)> {
    let uploads = req.attachments.unwrap_or_default();
    let ref_inputs = req.session_refs.unwrap_or_default();
    if req.text.trim().is_empty() && uploads.is_empty() && ref_inputs.is_empty() {
        return Err(
            AppError::bad_request("text must not be empty").with_reason(QueuedReason::Empty)
        );
    }
    let key = AgentKey::parse(&key);
    // Archived and refused files are said with their reason, before the message is made.
    let stored = state.store().get_agent(&key).await?;
    if stored.archived_at.is_some() {
        return Err(AppError::new(
            StatusCode::CONFLICT,
            ErrorCode::Conflict,
            format!(
                "{} is archived; its conversation has to be restored before it gets messages",
                stored.name
            ),
        )
        .with_reason(QueuedReason::Archived));
    }
    let mut attachments = store_uploads(&state, &key, uploads).await?;
    let (session_refs, session_context) = crate::session_refs::resolve_for_delivery(
        state.store().as_ref(),
        &state.home,
        &ref_inputs,
        crate::runtime::is_remote_agent(&stored).then_some((stored.id, &mut attachments)),
    )
    .await?;
    let raw_text = req.text;
    let envelope = Envelope {
        attachments,
        session_refs,
        session_context,
        ..Envelope::new(MessageSource::Human, raw_text.clone())
    };
    let client_message_id = req.client_message_id;
    let delivery = if req.now == Some(true) {
        state
            .runtime
            .send_now_envelope_from(&key, envelope, client_message_id)
            .await
            .map_err(AppError::from)?
    } else if req.steer == Some(true) {
        match state
            .runtime
            .steer_envelope_from(&key, envelope, client_message_id)
            .await
        {
            Ok(delivery) => delivery,
            Err(SteerFailure::Refused {
                reason, error: why, ..
            }) => {
                return Err(
                    AppError::new(StatusCode::BAD_GATEWAY, ErrorCode::AgentError, why)
                        .with_reason(reason),
                );
            }
            // The write timed out: it may or may not have arrived. The GUI shows this code
            // as "不确定发没发出去，先别重发" (docs/tasks/DELIVERY-AUDIT.md §3).
            Err(SteerFailure::Unknown { error: why, .. }) => {
                return Err(AppError::new(
                    StatusCode::GATEWAY_TIMEOUT,
                    ErrorCode::OutcomeUnknown,
                    why,
                ));
            }
            Err(SteerFailure::Error(err)) => return Err(err.into()),
        }
    } else {
        state
            .runtime
            .send_envelope_from(&key, envelope, client_message_id)
            .await
            .map_err(AppError::from)?
    };
    // Fill or upgrade a missing / bare-greeting topic once the person sends a real request.
    if stored
        .topic
        .as_deref()
        .is_none_or(crossagents_core::names::is_bare_greeting)
        && let Some(topic) = crossagents_core::names::semantic_topic(&raw_text)
    {
        let _ = state.runtime.set_topic(&key, Some(topic)).await;
    }
    Ok((StatusCode::ACCEPTED, Json(message_response(delivery))))
}

/// The reply for a delivered message, saying why it waits when it does.
fn message_response(delivery: Delivery) -> SendMessageResponse {
    SendMessageResponse {
        message_id: delivery.message_id,
        queued: delivery.queued,
        steered: delivery.steered,
        queued_reason: delivery.queued_reason,
    }
}

/// `POST /v1/agents/{key}/messages/{id}/send-now`: moves a waiting message to the front of
/// the line and interrupts the running turn, keeping its id
/// (docs/tasks/DELIVERY-AUDIT.md §2). A message that already started, or one nobody knows,
/// is a conflict and leaves the queue as it was.
async fn send_now_message(
    State(state): State<Arc<AppState>>,
    Path((key, message_id)): Path<(String, String)>,
) -> ApiResult<(StatusCode, Json<SendMessageResponse>)> {
    let message_id: MessageId = message_id
        .parse()
        .map_err(|_| AppError::bad_request("invalid message id"))?;
    let key = AgentKey::parse(&key);
    let stored = state.store().get_agent(&key).await?;
    if stored.archived_at.is_some() {
        return Err(AppError::new(
            StatusCode::CONFLICT,
            ErrorCode::Conflict,
            format!("{} is archived", stored.name),
        )
        .with_reason(QueuedReason::Archived));
    }
    let delivery = state
        .runtime
        .promote(&key, message_id)
        .await
        .map_err(|err| match err {
            CoreError::Conflict(why) => {
                AppError::new(StatusCode::CONFLICT, ErrorCode::Conflict, why)
                    .with_reason(QueuedReason::AlreadyStarted)
            }
            other => other.into(),
        })?;
    Ok((StatusCode::ACCEPTED, Json(message_response(delivery))))
}

/// Checks `uploads` against what the agent takes and stores them for it; nothing to do
/// without uploads.
async fn store_uploads(
    state: &AppState,
    key: &AgentKey,
    uploads: Vec<AttachmentUpload>,
) -> ApiResult<Vec<Attachment>> {
    if uploads.is_empty() {
        return Ok(Vec::new());
    }
    let agent = state.store().get_agent(key).await?;
    // Refuse a kind the agent does not take, before storing anything (docs/TODO.md §7); an
    // ACP agent declares its kinds when its session starts.
    let support = state
        .runtime
        .attachment_support(&agent)
        .await?
        .unwrap_or(AttachmentSupport::TEXT_ONLY);
    let driver = state
        .runtime
        .plugins()
        .driver(&agent.plugin, agent.driver.as_deref())
        .map(|resolved| resolved.driver.kind().as_str().to_owned())
        .unwrap_or_else(|_| "unknown".to_owned());
    crate::attachments::check_support(&uploads, support, &agent.name, &driver).map_err(
        |refused| AppError::bad_request(refused.0).with_reason(QueuedReason::AttachmentRefused),
    )?;
    crate::attachments::store(&state.home, agent.id, uploads).map_err(|refused| {
        AppError::bad_request(refused.0).with_reason(QueuedReason::AttachmentRefused)
    })
}

#[derive(Debug, Deserialize, Default)]
struct ChunkQuery {
    #[serde(default)]
    offset: Option<u64>,
    #[serde(default)]
    limit: Option<u64>,
}

/// One file sent to the agent, for clients to show (supports optional `?offset=&limit=` chunks).
async fn get_attachment(
    State(state): State<Arc<AppState>>,
    Path((key, id)): Path<(String, String)>,
    Query(chunk): Query<ChunkQuery>,
) -> ApiResult<Json<AttachmentContent>> {
    let agent = state.store().get_agent(&AgentKey::parse(&key)).await?;
    let home = state.home.clone();
    let id_for_task = id.clone();
    let content = tokio::task::spawn_blocking(move || {
        crate::attachments::read_range(&home, agent.id, &id_for_task, chunk.offset, chunk.limit)
    })
    .await
    .map_err(|e| AppError::from(CoreError::Agent(format!("attachment read failed: {e}"))))?;
    content.map(Json).ok_or_else(|| {
        CoreError::NotFound {
            kind: "attachment",
            id,
        }
        .into()
    })
}

async fn list_avatars(State(state): State<Arc<AppState>>) -> Json<ListAvatarsResponse> {
    Json(ListAvatarsResponse {
        avatars: crate::avatars::list(&state.home),
    })
}

/// Adds pictures to the gallery, then gives them to every session without an avatar.
async fn upload_avatars(
    State(state): State<Arc<AppState>>,
    Json(req): Json<UploadAvatarsRequest>,
) -> ApiResult<Json<UploadAvatarsResponse>> {
    let added = crate::avatars::store(&state.home, &req.images)
        .map_err(|refused| AppError::bad_request(refused.0))?;
    let assigned =
        crate::avatars::assign_missing(&state.home, state.store(), state.bus.as_ref()).await?;
    Ok(Json(UploadAvatarsResponse {
        added,
        assigned: assigned as u32,
    }))
}

async fn get_avatar(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> ApiResult<Json<AttachmentContent>> {
    crate::avatars::read(&state.home, &id)
        .map(Json)
        .ok_or_else(|| CoreError::NotFound { kind: "avatar", id }.into())
}

const USER_PROFILE_MAX_AVATAR_BYTES: usize = 512 * 1024;

fn normalize_user_avatar(raw: &str) -> Result<Option<String>, AppError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let b64 = match trimmed.strip_prefix("data:") {
        Some(rest) => {
            let Some((meta, payload)) = rest.split_once(',') else {
                return Err(AppError::bad_request("invalid user avatar"));
            };
            if !meta.starts_with("image/") || !meta.ends_with(";base64") {
                return Err(AppError::bad_request("invalid user avatar"));
            }
            payload.trim()
        }
        None => trimmed,
    };
    let bytes = STANDARD
        .decode(b64.as_bytes())
        .map_err(|_| AppError::bad_request("invalid user avatar"))?;
    if bytes.is_empty() || bytes.len() > USER_PROFILE_MAX_AVATAR_BYTES {
        return Err(AppError::bad_request("invalid user avatar"));
    }
    let mime = crate::attachments::sniff(&bytes);
    if !matches!(mime, "image/png" | "image/jpeg" | "image/webp") {
        return Err(AppError::bad_request("avatars must be PNG, JPEG or WebP"));
    }
    Ok(Some(format!("data:{mime};base64,{}", STANDARD.encode(&bytes))))
}

async fn get_user_profile(
    State(state): State<Arc<AppState>>,
) -> Json<crossagents_api_types::UserProfile> {
    let path = state.home.join("profile.json");
    let mut profile = std::fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<crossagents_api_types::UserProfile>(&bytes).ok())
        .unwrap_or_default();
    if let Some(raw) = profile.avatar.as_deref()
        && !raw.starts_with("data:")
        && let Ok(normalized) = normalize_user_avatar(raw)
    {
        profile.avatar = normalized;
    }
    Json(profile)
}

async fn set_user_profile(
    State(state): State<Arc<AppState>>,
    Json(mut req): Json<crossagents_api_types::UserProfile>,
) -> ApiResult<Json<crossagents_api_types::UserProfile>> {
    req.name = req.name.trim().chars().take(32).collect();
    if let Some(avatar) = req.avatar.as_deref() {
        req.avatar = normalize_user_avatar(avatar)?;
    }
    let path = state.home.join("profile.json");
    let bytes = serde_json::to_vec_pretty(&req).map_err(|e| {
        AppError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            ErrorCode::Internal,
            e.to_string(),
        )
    })?;
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    std::fs::write(&path, bytes).map_err(|e| {
        AppError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            ErrorCode::Internal,
            e.to_string(),
        )
    })?;
    let _ = state.bus.publish(EventKind::ProfileUpdated).await;
    Ok(Json(req))
}

async fn delete_avatar(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    crate::avatars::release(state.store(), state.bus.as_ref(), &id).await?;
    let removed = crate::avatars::remove(&state.home, &id).map_err(|e| {
        AppError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            ErrorCode::Internal,
            format!("removing the picture: {e}"),
        )
    })?;
    if !removed {
        return Err(CoreError::NotFound { kind: "avatar", id }.into());
    }
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize, Default)]
struct ListPluginsQuery {
    #[serde(default)]
    node: Option<String>,
}

async fn list_plugins(
    State(state): State<Arc<AppState>>,
    Query(query): Query<ListPluginsQuery>,
) -> ApiResult<Json<ListPluginsResponse>> {
    if let Some(node) = query
        .node
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty() && !n.eq_ignore_ascii_case(crate::builtin_node::LOCAL))
    {
        let plugins = state
            .remote_nodes
            .remote_plugins_with(
                node,
                Some(state.runtime.plugins()),
                Some(state.models.as_ref()),
            )
            .await?;
        return Ok(Json(ListPluginsResponse { plugins }));
    }
    let registry = state.runtime.plugins();
    let mut plugins = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for d in registry.defaults() {
        seen.insert(d.name().to_owned());
        plugins.push(plugin_info(&state, d.as_ref()).await);
    }
    for (name, cfg, trust) in state.plugin_trust.pending_only() {
        if !seen.contains(&name) {
            plugins.push(pending_plugin_info(&name, &cfg, trust));
        }
    }
    Ok(Json(ListPluginsResponse { plugins }))
}

fn pending_plugin_info(
    name: &str,
    config: &crossagents_plugins::PluginConfig,
    trust: crossagents_api_types::PluginTrustInfo,
) -> PluginInfo {
    PluginInfo {
        name: name.to_owned(),
        models: Vec::new(),
        all_models: Vec::new(),
        shown: None,
        models_pinned: !config.models.is_empty(),
        driver: config.default_driver(),
        capabilities: crossagents_core::Capabilities::default(),
        efforts: Vec::new(),
        efforts_by_model: Default::default(),
        cli: None,
        display_name: config.display_name.clone(),
        icon: config.icon.clone(),
        region: config.region,
        default_model_family: config.default_model_family.clone(),
        reasoning_mode: config.reasoning_mode,
        bypass_only_reason: config
            .bypass_only_reason_for(crossagents_core::DeviceOs::current())
            .map(str::to_owned),
        settings_control: config.settings_control.clone(),
        trust: Some(trust),
    }
}

async fn plugin_info(state: &AppState, d: &dyn crossagents_core::Driver) -> PluginInfo {
    let registry = state.runtime.plugins();
    let name = d.name();
    // What this plugin's install or upgrade is doing now, if one is running (in memory only:
    // after a restart nothing is, so this is `None`).
    let installing = state
        .installer
        .installing(name)
        .await
        .map(|action| action.as_str().to_owned());
    let status = d.cli_status().await;
    let found = status
        .as_ref()
        .and_then(|status| status.located.as_ref())
        .and_then(|located| located.version.clone());
    let config = registry.config(name);
    let config = config.as_ref();
    // A CLI older than the description's minimum is not registered: no models are offered
    // for it, and the row says why (docs/research/multica.md §2.9).
    let below_minimum = config.is_some_and(|config| config.too_old(found.as_deref()));
    let all = match below_minimum {
        true => Vec::new(),
        false => crate::models::available(registry, &state.accounts, name).await,
    };
    // A CLI this machine does not have runs nothing: offer none of its models.
    let models = if d.installed() && !below_minimum {
        state.models.filter(name, all.clone())
    } else {
        Vec::new()
    };
    // What this version did when it ran here; the description's verified series only seeds
    // it (docs/DESIGN.md §9.4).
    let standing = status
        .as_ref()
        .and_then(|status| status.located.as_ref())
        .zip(found.as_deref())
        .map(|(located, version)| {
            let verified = config.is_some_and(|config| {
                !config.verified.is_empty() && !config.is_unverified(Some(version))
            });
            state
                .cli_runs
                .standing(name, &located.path.display().to_string(), version, verified)
        });
    let self_checking = state.self_check.running(name).await;
    let cli = status.map(|status| {
        let deprecation_notice = config.and_then(|config| {
            status
                .installed_via
                .as_deref()
                .and_then(|via| config.install.deprecated_via.get(via))
                .cloned()
        });
        CliInfo {
            installed: status.located.is_some(),
            probing: status.probing,
            path: status
                .located
                .as_ref()
                .map(|located| located.path.display().to_string()),
            source: status
                .located
                .as_ref()
                .map(|located| located.source.as_str().to_owned()),
            version: found.clone(),
            install_hint: status.install_hint,
            docs: status.docs,
            installed_via: status.installed_via,
            install_command: status.install_command,
            upgrade_command: status.upgrade_command,
            can_upgrade: status.can_upgrade,
            installing,
            described_by: status.described_by,
            min_version: config.and_then(|config| config.min_version.clone()),
            below_minimum,
            verified: config
                .map(|config| config.verified.clone())
                .filter(|series| !series.is_empty()),
            unverified: config.is_some_and(|config| config.is_unverified(found.as_deref())),
            version_status: standing.as_ref().map(|s| s.status.to_owned()),
            last_ok_at: standing.as_ref().and_then(|s| s.last_ok_at),
            last_protocol_fail_at: standing.as_ref().and_then(|s| s.last_protocol_fail_at),
            protocol_fail_message: standing.as_ref().and_then(|s| s.fail_message.clone()),
            last_good_version: standing.and_then(|s| s.last_good_version),
            self_checking,
            deprecation_notice,
        }
    });
    PluginInfo {
        name: name.to_owned(),
        models,
        all_models: all.clone(),
        shown: state.models.shown_for(name, &all),
        models_pinned: registry.models_pinned(name),
        driver: d.kind(),
        capabilities: d.capabilities(),
        efforts: config.map(|c| c.efforts.clone()).unwrap_or_default(),
        efforts_by_model: crate::models::efforts_for(d, Some(&state.accounts), &all).await,
        cli,
        display_name: config.and_then(|c| c.display_name.clone()),
        icon: config.and_then(|c| c.icon.clone()),
        region: config.and_then(|c| c.region),
        default_model_family: config.and_then(|c| c.default_model_family.clone()),
        reasoning_mode: config.map(|c| c.reasoning_mode).unwrap_or_default(),
        bypass_only_reason: config
            .and_then(|c| c.bypass_only_reason_for(crossagents_core::DeviceOs::current()))
            .map(str::to_owned),
        settings_control: config.and_then(|c| c.settings_control.clone()),
        trust: state.plugin_trust.info(name),
    }
}

#[derive(Debug, Default, Deserialize)]
struct NodeQuery {
    #[serde(default)]
    node: Option<String>,
}

fn remote_node_param(raw: Option<&str>) -> Option<&str> {
    raw.map(str::trim)
        .filter(|n| !n.is_empty() && !n.eq_ignore_ascii_case(crate::builtin_node::LOCAL))
}

async fn refresh_remote_accounts_snapshot(state: &AppState, node_id: &str) {
    if let Ok(accounts) = state
        .remote_nodes
        .call::<Vec<AccountQuota>>(
            node_id,
            crossagents_api_types::NodeRpcOp::AccountQuotaSnapshot { refresh: true },
            Duration::from_secs(30),
        )
        .await
    {
        let _ = state
            .remote_nodes
            .record_snapshot(
                node_id,
                crossagents_api_types::NodeSnapshotUpload {
                    accounts: Some(accounts),
                    observed_at: Some(Utc::now()),
                    ..Default::default()
                },
            )
            .await;
    }
}

/// Picks the models a plugin offers (the settings page): supports incremental `enable`/`disable`,
/// `reset: true`, or legacy full-list `shown` (`null` offers them all), and optional target `node`.
async fn set_plugin_models(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    Query(query): Query<NodeQuery>,
    Json(req): Json<SetPluginModelsRequest>,
) -> ApiResult<Json<PluginInfo>> {
    let target_node = remote_node_param(req.node.as_deref().or(query.node.as_deref())).map(str::to_owned);
    let registry = state.runtime.plugins();

    let visible_all: Vec<String> = if let Some(node) = target_node.as_deref() {
        let remote_list = state
            .remote_nodes
            .remote_plugins_with(node, Some(registry), Some(state.models.as_ref()))
            .await?;
        let found = remote_list
            .into_iter()
            .find(|p| p.name == name)
            .ok_or_else(|| CoreError::NotFound {
                kind: "plugin",
                id: name.clone(),
            })?;
        found.all_models
    } else {
        let _driver = registry.get(&name).ok_or_else(|| CoreError::NotFound {
            kind: "plugin",
            id: name.clone(),
        })?;
        crate::models::available(registry, &state.accounts, &name).await
    };

    if req.reset == Some(true) {
        state.models.reset(&name)?;
    } else if req.enable.is_some() || req.disable.is_some() {
        let enable = req.enable.unwrap_or_default();
        let disable = req.disable.unwrap_or_default();
        state
            .models
            .patch(&name, &enable, &disable, Some(&visible_all))?;
    } else {
        state.models.set(&name, req.shown)?;
    }

    state
        .bus
        .publish(EventKind::PluginChanged { name: name.clone() })
        .await?;

    if let Some(node) = target_node.as_deref() {
        let remote_list = state
            .remote_nodes
            .remote_plugins_with(node, Some(registry), Some(state.models.as_ref()))
            .await?;
        let updated = remote_list
            .into_iter()
            .find(|p| p.name == name)
            .ok_or_else(|| CoreError::NotFound {
                kind: "plugin",
                id: name.clone(),
            })?;
        return Ok(Json(updated));
    }

    let driver = registry.get(&name).ok_or_else(|| CoreError::NotFound {
        kind: "plugin",
        id: name.clone(),
    })?;
    Ok(Json(plugin_info(&state, driver.as_ref()).await))
}

/// `POST /v1/plugins/refresh`: looks for the CLIs again and asks each its version, in the
/// background (docs/DESIGN.md §9.3). `202` at once, never waiting for a subprocess; every
/// probe that ends publishes `plugin.changed`, so a client re-reads `GET /v1/plugins` and
/// its rows turn into what the machine has now. `?plugin=<name>` looks for just that one,
/// and `?node=<id>` targets a connected remote node.
///
/// Admin: it runs the CLIs' version commands on the target machine.
async fn refresh_plugins(
    State(state): State<Arc<AppState>>,
    Query(query): Query<RefreshPluginsQuery>,
) -> ApiResult<StatusCode> {
    if let Some(node) = remote_node_param(query.node.as_deref()) {
        let info = state
            .remote_nodes
            .resolve_online(node)
            .await
            .ok_or_else(|| CoreError::Agent(format!("节点 {node:?} 当前离线，无法刷新插件")))?;
        if !state
            .remote_nodes
            .has_capability(&info.id, crossagents_node::CAPABILITY_PLUGIN_OPS)
            .await
        {
            return Err(CoreError::Unsupported(format!(
                "节点 {} 版本较旧，暂不支持远程刷新插件",
                info.name
            ))
            .into());
        }
        let state_bg = state.clone();
        let node_id = info.id.clone();
        let plugin_filter = query.plugin.clone();
        tokio::spawn(async move {
            if let Ok(plugins) = state_bg
                .remote_nodes
                .call::<Vec<crossagents_api_types::NodePluginInfo>>(
                    &node_id,
                    crossagents_api_types::NodeRpcOp::PluginRefresh {
                        plugin: plugin_filter.clone(),
                    },
                    Duration::from_secs(45),
                )
                .await
            {
                let _ = state_bg
                    .remote_nodes
                    .merge_snapshot(
                        &node_id,
                        crossagents_api_types::NodeSnapshotUpload {
                            plugins: Some(plugins),
                            observed_at: Some(Utc::now()),
                            ..Default::default()
                        },
                        plugin_filter.as_deref(),
                    )
                    .await;
                if let Some(name) = plugin_filter {
                    let _ = state_bg.bus.publish(EventKind::PluginChanged { name }).await;
                }
            }
        });
        return Ok(StatusCode::ACCEPTED);
    }
    let registry = state.runtime.plugins();
    let (changed, warnings) = {
        let trust = state.plugin_trust.clone();
        let registry = registry.clone();
        let accounts = state.accounts.clone();
        tokio::task::spawn_blocking(move || trust.apply_reload(&registry, &accounts))
            .await
            .map_err(|e| CoreError::Storage(e.to_string()))?
    };
    for warning in warnings {
        tracing::warn!("plugin refresh warning: {warning}");
    }
    for name in changed {
        let _ = state.bus.publish(EventKind::PluginChanged { name }).await;
    }
    let drivers = match &query.plugin {
        Some(name) => vec![registry.get(name).ok_or_else(|| CoreError::NotFound {
            kind: "plugin",
            id: name.clone(),
        })?],
        None => registry.defaults(),
    };
    for driver in drivers {
        state.refresher.start(state.bus.clone(), driver).await;
    }
    Ok(StatusCode::ACCEPTED)
}

fn require_person_grant(grant: &crate::access::Grant, action: &str) -> Result<(), AppError> {
    if !grant.is_person() {
        return Err(AppError::new(
            StatusCode::FORBIDDEN,
            ErrorCode::Forbidden,
            format!("only a person's admin credential may {action}"),
        ));
    }
    Ok(())
}

/// `POST /v1/plugins/{name}/approve`: approves an exact snapshot fingerprint of an external
/// plugin directory, hot-reloads the plugin registry and external account providers, and
/// returns the updated [`PluginInfo`].
async fn approve_plugin(
    State(state): State<Arc<AppState>>,
    axum::Extension(grant): axum::Extension<crate::access::Grant>,
    Path(name): Path<String>,
    Json(req): Json<crossagents_api_types::ApprovePluginRequest>,
) -> ApiResult<Json<PluginInfo>> {
    require_person_grant(&grant, "approve an external plugin")?;
    let trust = state.plugin_trust.clone();
    let registry = state.runtime.plugins().clone();
    let accounts = state.accounts.clone();
    let name_for_task = name.clone();
    let (trust_info, changed) = tokio::task::spawn_blocking(move || {
        let info = trust.approve(&name_for_task, &req.fingerprint)?;
        let (changed, _) = trust.apply_reload(&registry, &accounts);
        Ok::<_, CoreError>((info, changed))
    })
    .await
    .map_err(|e| CoreError::Storage(e.to_string()))??;

    let mut published = std::collections::HashSet::new();
    for changed_name in changed {
        published.insert(changed_name.clone());
        let _ = state
            .bus
            .publish(EventKind::PluginChanged { name: changed_name })
            .await;
    }
    if published.insert(name.clone()) {
        let _ = state
            .bus
            .publish(EventKind::PluginChanged { name: name.clone() })
            .await;
    }
    if let Some(driver) = state.runtime.plugins().get(&name) {
        state.refresher.start(state.bus.clone(), driver.clone()).await;
        return Ok(Json(plugin_info(&state, driver.as_ref()).await));
    }
    let fallback_cfg = state
        .plugin_trust
        .pending_only()
        .into_iter()
        .find(|(n, _, _)| n == &name)
        .map(|(_, cfg, _)| cfg)
        .unwrap_or_default();
    Ok(Json(pending_plugin_info(&name, &fallback_cfg, trust_info)))
}

/// `POST /v1/plugins/{name}/revoke`: revokes approval (and auto-trust) for an external
/// plugin directory and hot-reloads the registry so built-ins are restored immediately.
async fn revoke_plugin(
    State(state): State<Arc<AppState>>,
    axum::Extension(grant): axum::Extension<crate::access::Grant>,
    Path(name): Path<String>,
) -> ApiResult<Json<PluginInfo>> {
    require_person_grant(&grant, "revoke an external plugin")?;
    let trust = state.plugin_trust.clone();
    let registry = state.runtime.plugins().clone();
    let accounts = state.accounts.clone();
    let name_for_task = name.clone();
    let (trust_info, changed) = tokio::task::spawn_blocking(move || {
        let info = trust.revoke(&name_for_task)?;
        let (changed, _) = trust.apply_reload(&registry, &accounts);
        Ok::<_, CoreError>((info, changed))
    })
    .await
    .map_err(|e| CoreError::Storage(e.to_string()))??;

    let mut published = std::collections::HashSet::new();
    for changed_name in changed {
        published.insert(changed_name.clone());
        let _ = state
            .bus
            .publish(EventKind::PluginChanged { name: changed_name })
            .await;
    }
    if published.insert(name.clone()) {
        let _ = state
            .bus
            .publish(EventKind::PluginChanged { name: name.clone() })
            .await;
    }
    if let Some(driver) = state.runtime.plugins().get(&name) {
        return Ok(Json(plugin_info(&state, driver.as_ref()).await));
    }
    if let Some((_, cfg, pending_info)) = state
        .plugin_trust
        .pending_only()
        .into_iter()
        .find(|(n, _, _)| n == &name)
    {
        return Ok(Json(pending_plugin_info(&name, &cfg, pending_info)));
    }
    let info = trust_info.unwrap_or(crossagents_api_types::PluginTrustInfo {
        status: crossagents_api_types::PluginTrustStatus::Pending,
        fingerprint: None,
        pending_fingerprint: None,
        auto_trust: false,
        overrides_builtin: false,
        error: None,
    });
    Ok(Json(pending_plugin_info(&name, &Default::default(), info)))
}

/// `POST /v1/plugins/{name}/auto-trust`: enables or disables automatic snapshot approval on
/// future changes to an external plugin directory.
async fn set_plugin_auto_trust(
    State(state): State<Arc<AppState>>,
    axum::Extension(grant): axum::Extension<crate::access::Grant>,
    Path(name): Path<String>,
    Json(req): Json<crossagents_api_types::SetPluginAutoTrustRequest>,
) -> ApiResult<Json<PluginInfo>> {
    require_person_grant(&grant, "change auto-trust for an external plugin")?;
    let trust = state.plugin_trust.clone();
    let registry = state.runtime.plugins().clone();
    let accounts = state.accounts.clone();
    let name_for_task = name.clone();
    let (trust_info, changed) = tokio::task::spawn_blocking(move || {
        let info = trust.set_auto_trust(&name_for_task, req.auto_trust)?;
        let (changed, _) = trust.apply_reload(&registry, &accounts);
        Ok::<_, CoreError>((info, changed))
    })
    .await
    .map_err(|e| CoreError::Storage(e.to_string()))??;

    let mut published = std::collections::HashSet::new();
    for changed_name in changed {
        published.insert(changed_name.clone());
        let _ = state
            .bus
            .publish(EventKind::PluginChanged { name: changed_name })
            .await;
    }
    if published.insert(name.clone()) {
        let _ = state
            .bus
            .publish(EventKind::PluginChanged { name: name.clone() })
            .await;
    }
    if let Some(driver) = state.runtime.plugins().get(&name) {
        return Ok(Json(plugin_info(&state, driver.as_ref()).await));
    }
    let fallback_cfg = state
        .plugin_trust
        .pending_only()
        .into_iter()
        .find(|(n, _, _)| n == &name)
        .map(|(_, cfg, _)| cfg)
        .unwrap_or_default();
    Ok(Json(pending_plugin_info(&name, &fallback_cfg, trust_info)))
}

/// `GET /v1/vendor-sources`: returns configured external vendor sources and their cached catalog.
async fn list_vendor_sources(
    State(state): State<Arc<AppState>>,
) -> Json<crossagents_api_types::VendorSourcesResponse> {
    Json(state.vendor_sources.snapshot(&state.plugin_trust))
}

/// `POST /v1/vendor-sources/sync`: fetches and verifies `index.json` (+ `.sig`) for one or all
/// enabled external vendor sources.
async fn sync_vendor_sources(
    State(state): State<Arc<AppState>>,
    axum::Extension(grant): axum::Extension<crate::access::Grant>,
    body: Option<Json<crossagents_api_types::SyncVendorSourcesRequest>>,
) -> ApiResult<Json<crossagents_api_types::VendorSourcesResponse>> {
    require_person_grant(&grant, "sync external vendor sources")?;
    let source_id = body.and_then(|Json(req)| req.source_id);
    let resp = state
        .vendor_sources
        .sync(source_id.as_deref(), &state.plugin_trust)
        .await?;
    Ok(Json(resp))
}

/// `POST /v1/vendor-sources/install`: downloads, verifies SHA-256, installs, and hot-reloads
/// one vendor entry from a synced vendor source.
async fn install_vendor_entry(
    State(state): State<Arc<AppState>>,
    axum::Extension(grant): axum::Extension<crate::access::Grant>,
    Json(req): Json<crossagents_api_types::InstallVendorRequest>,
) -> ApiResult<Json<crossagents_api_types::VendorSourcesResponse>> {
    require_person_grant(&grant, "install a vendor from an external source")?;
    let resp = state
        .vendor_sources
        .install(
            &req.source_id,
            &req.name,
            &state.plugin_trust,
            state.runtime.plugins(),
            &state.accounts,
            &state.bus,
        )
        .await?;
    Ok(Json(resp))
}

/// `POST /v1/vendor-sources/uninstall`: removes an installed external vendor or overlay
/// directory and hot-reloads plugins.
async fn uninstall_vendor_entry(
    State(state): State<Arc<AppState>>,
    axum::Extension(grant): axum::Extension<crate::access::Grant>,
    Json(req): Json<crossagents_api_types::UninstallVendorRequest>,
) -> ApiResult<Json<crossagents_api_types::VendorSourcesResponse>> {
    require_person_grant(&grant, "uninstall an external vendor plugin")?;
    let resp = state
        .vendor_sources
        .uninstall(
            &req.name,
            &state.plugin_trust,
            state.runtime.plugins(),
            &state.accounts,
            &state.bus,
        )
        .await?;
    Ok(Json(resp))
}

/// `POST /v1/vendor-sources/sources`: adds or updates a custom vendor source.
async fn save_vendor_source(
    State(state): State<Arc<AppState>>,
    axum::Extension(grant): axum::Extension<crate::access::Grant>,
    Json(req): Json<crossagents_api_types::SaveVendorSourceRequest>,
) -> ApiResult<Json<crossagents_api_types::VendorSourcesResponse>> {
    require_person_grant(&grant, "configure external vendor sources")?;
    let resp = state.vendor_sources.save_source(req, &state.plugin_trust)?;
    Ok(Json(resp))
}

/// `DELETE /v1/vendor-sources/sources/{id}`: removes a custom vendor source.
async fn remove_vendor_source(
    State(state): State<Arc<AppState>>,
    axum::Extension(grant): axum::Extension<crate::access::Grant>,
    Path(id): Path<String>,
) -> ApiResult<Json<crossagents_api_types::VendorSourcesResponse>> {
    require_person_grant(&grant, "remove an external vendor source")?;
    let resp = state
        .vendor_sources
        .remove_source(&id, &state.plugin_trust)?;
    Ok(Json(resp))
}

/// `GET /v1/hub/update`: current Hub self-update state and download progress.
async fn hub_update_status(
    State(state): State<Arc<AppState>>,
) -> Json<crossagents_api_types::HubUpdateStatus> {
    Json(state.hub_updater.status())
}

/// `POST /v1/hub/update/check`: fetches & Minisign-verifies `hub-latest.json`.
async fn hub_update_check(
    State(state): State<Arc<AppState>>,
    axum::Extension(grant): axum::Extension<crate::access::Grant>,
) -> ApiResult<Json<crossagents_api_types::HubUpdateStatus>> {
    require_person_grant(&grant, "check for hub updates")?;
    let status = state.hub_updater.check().await?;
    Ok(Json(status))
}

/// `POST /v1/hub/update/apply`: downloads, SHA-256 verifies, preflights, and hands off to the new Hub.
async fn hub_update_apply(
    State(state): State<Arc<AppState>>,
    axum::Extension(grant): axum::Extension<crate::access::Grant>,
) -> ApiResult<(StatusCode, Json<crossagents_api_types::HubUpdateStatus>)> {
    require_person_grant(&grant, "apply a hub update")?;
    let status = state.hub_updater.start_apply().await?;
    Ok((StatusCode::ACCEPTED, Json(status)))
}

/// `POST /v1/plugins/{name}/self-check`: one short session on the plugin's CLI, in the
/// background, to see whether this version still talks with CrossAgents. `202` at once;
/// `plugin.changed` says when it started and when it ended, and `GET /v1/plugins` then
/// reports what it found (`version_status`). `409` while one is running or when the CLI
/// reports no version.
///
/// Admin: it runs the CLI here and spends a little of its quota.
async fn self_check_plugin(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    Query(query): Query<NodeQuery>,
) -> ApiResult<StatusCode> {
    if let Some(node) = remote_node_param(query.node.as_deref()) {
        let info = state
            .remote_nodes
            .resolve_online(node)
            .await
            .ok_or_else(|| CoreError::Agent(format!("节点 {node:?} 当前离线，无法执行自检")))?;
        if !state
            .remote_nodes
            .has_capability(&info.id, crossagents_node::CAPABILITY_PLUGIN_OPS)
            .await
        {
            return Err(CoreError::Unsupported(format!(
                "节点 {} 版本较旧，暂不支持远程插件自检",
                info.name
            ))
            .into());
        }
        let state_bg = state.clone();
        let node_id = info.id.clone();
        let plugin_name = name.clone();
        tokio::spawn(async move {
            let _ = state_bg
                .remote_nodes
                .call::<serde_json::Value>(
                    &node_id,
                    crossagents_api_types::NodeRpcOp::PluginSelfCheck {
                        plugin: plugin_name.clone(),
                    },
                    Duration::from_secs(90),
                )
                .await;
            let _ = state_bg
                .bus
                .publish(EventKind::PluginChanged { name: plugin_name })
                .await;
        });
        return Ok(StatusCode::ACCEPTED);
    }
    let registry = state.runtime.plugins();
    let driver = registry.get(&name).ok_or_else(|| CoreError::NotFound {
        kind: "plugin",
        id: name.clone(),
    })?;
    // The cheapest model it offers here, else whatever the CLI picks by itself.
    let model = state
        .models
        .filter(
            &name,
            crate::models::available(registry, &state.accounts, &name).await,
        )
        .into_iter()
        .find(|model| model.contains("haiku") || model.contains("mini"));
    let started = state
        .self_check
        .start(state.bus.clone(), state.cli_runs.clone(), driver, model)
        .await;
    if !started {
        return Err(CoreError::Conflict(format!(
            "{name} cannot be checked now: a check is running, or its CLI reports no version"
        ))
        .into());
    }
    Ok(StatusCode::ACCEPTED)
}

#[derive(Debug, Deserialize)]
struct RefreshPluginsQuery {
    /// One plugin to look for again; every plugin when absent.
    plugin: Option<String>,
    /// Target remote node id/name; local hub when absent.
    #[serde(default)]
    node: Option<String>,
}

/// `POST /v1/plugins/{name}/install`: runs the description's install command on the target machine
/// (admin: it executes a program there). `202` once it starts; the event stream says how it
/// went (docs/DESIGN.md §9.3).
async fn install_plugin(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    Query(query): Query<NodeQuery>,
) -> ApiResult<(StatusCode, Json<CliInstallAccepted>)> {
    if let Some(node) = remote_node_param(query.node.as_deref()) {
        return run_remote_cli_job(&state, node, &name, false).await;
    }
    run_cli_job(&state, &name, crate::install::Action::Install).await
}

/// `POST /v1/plugins/{name}/upgrade`: the same for the upgrade command, when the description
/// has one and the CLI is one of its own installs.
async fn upgrade_plugin(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    Query(query): Query<NodeQuery>,
) -> ApiResult<(StatusCode, Json<CliInstallAccepted>)> {
    if let Some(node) = remote_node_param(query.node.as_deref()) {
        return run_remote_cli_job(&state, node, &name, true).await;
    }
    run_cli_job(&state, &name, crate::install::Action::Upgrade).await
}

async fn run_remote_cli_job(
    state: &AppState,
    node: &str,
    name: &str,
    upgrade: bool,
) -> ApiResult<(StatusCode, Json<CliInstallAccepted>)> {
    let info = state
        .remote_nodes
        .resolve_online(node)
        .await
        .ok_or_else(|| CoreError::Agent(format!("节点 {node:?} 当前离线，无法安装或升级插件")))?;
    if !state
        .remote_nodes
        .has_capability(&info.id, crossagents_node::CAPABILITY_PLUGIN_OPS)
        .await
    {
        return Err(CoreError::Unsupported(format!(
            "节点 {} 版本较旧，暂不支持远程安装/升级插件",
            info.name
        ))
        .into());
    }
    let accepted: CliInstallAccepted = state
        .remote_nodes
        .call(
            &info.id,
            crossagents_api_types::NodeRpcOp::PluginInstall {
                plugin: name.to_owned(),
                upgrade,
            },
            Duration::from_secs(180),
        )
        .await?;
    let _ = state
        .bus
        .publish(EventKind::PluginChanged {
            name: name.to_owned(),
        })
        .await;
    Ok((StatusCode::ACCEPTED, Json(accepted)))
}

async fn run_cli_job(
    state: &AppState,
    name: &str,
    action: crate::install::Action,
) -> ApiResult<(StatusCode, Json<CliInstallAccepted>)> {
    let registry = state.runtime.plugins();
    let not_found = || CoreError::NotFound {
        kind: "plugin",
        id: name.to_owned(),
    };
    let config = registry.config(name).ok_or_else(not_found)?;
    let driver = registry.get(name).ok_or_else(not_found)?;
    let status = driver.cli_status().await.ok_or_else(|| {
        AppError::bad_request(format!("{name} launches no CLI that this machine installs"))
    })?;
    let argv = match action {
        crate::install::Action::Install => status.install_command.clone(),
        crate::install::Action::Upgrade => status.upgrade_command.clone(),
    }
    .ok_or_else(|| match action {
        crate::install::Action::Install => AppError::bad_request(format!(
            "the description of {name} says no way to install it on this machine"
        )),
        crate::install::Action::Upgrade => AppError::from(CoreError::Conflict(format!(
            "{name} cannot be upgraded here: {}",
            why_not_upgradable(&status)
        ))),
    })?;
    let job = crate::install::JobSpec {
        plugin: name.to_owned(),
        action,
        argv: argv.clone(),
        described_by: config.described_by.clone(),
    };
    state
        .installer
        .start(state.bus.clone(), driver.clone(), job)
        .await?;
    Ok((
        StatusCode::ACCEPTED,
        Json(CliInstallAccepted {
            plugin: name.to_owned(),
            action: action.as_str().to_owned(),
            argv,
        }),
    ))
}

/// Why the GUI (and this API) does not offer an upgrade for what was found.
fn why_not_upgradable(status: &crossagents_core::CliStatus) -> String {
    match status.located.as_ref().map(|found| found.source.as_str()) {
        Some("bundled") => {
            "it is the copy the desktop app ships; update the desktop app instead".to_owned()
        }
        Some("config") | Some("env") => {
            "it is the program your configuration names, so the hub does not touch it".to_owned()
        }
        _ => "no install method in its description matches where it was found".to_owned(),
    }
}

// ---------------------------------------------------------------------------------------
// Runs

/// A run by full id, or by a unique prefix or suffix of it (the suffix appears in branch
/// names).
pub(crate) async fn resolve_run(state: &AppState, key: &str) -> ApiResult<RunId> {
    if let Ok(id) = key.parse::<RunId>() {
        return Ok(id);
    }
    let key = key.trim().to_lowercase().replace('-', "");
    if key.len() < 4 {
        return Err(AppError::bad_request(
            "give at least 4 characters of the run id",
        ));
    }
    let matches: Vec<RunId> = state
        .store()
        .list_runs()
        .await?
        .into_iter()
        .map(|r| r.id)
        .filter(|id| {
            let hex = id.to_string().replace('-', "");
            hex.starts_with(&key) || hex.ends_with(&key)
        })
        .collect();
    match matches.as_slice() {
        [id] => Ok(*id),
        [] => Err(CoreError::NotFound {
            kind: "run",
            id: key,
        }
        .into()),
        _ => Err(AppError::bad_request(format!(
            "{key:?} matches several runs"
        ))),
    }
}

async fn agent_id(state: &AppState, key: &str) -> ApiResult<AgentId> {
    Ok(state.store().get_agent(&AgentKey::parse(key)).await?.id)
}

async fn create_work(
    State(state): State<Arc<AppState>>,
    Json(req): Json<CreateWorkRequest>,
) -> ApiResult<(StatusCode, Json<crossagents_core::Work>)> {
    if req.title.trim().is_empty() {
        return Err(CoreError::Conflict("the work title is empty".into()).into());
    }
    let lead = state.store().get_agent(&AgentKey::parse(&req.lead)).await?;
    let work = state
        .orchestrator
        .create_work_group(&req.title, lead.home().to_path_buf(), lead.id)
        .await?;
    Ok((StatusCode::CREATED, Json(work)))
}

async fn list_works(State(state): State<Arc<AppState>>) -> ApiResult<Json<ListWorksResponse>> {
    Ok(Json(ListWorksResponse {
        works: state.store().list_works().await?,
    }))
}

async fn get_work(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> ApiResult<Json<WorkDetail>> {
    let id = id
        .parse::<crossagents_core::WorkId>()
        .map_err(|_| CoreError::Conflict("invalid work id".into()))?;
    let work = state.store().get_work(id).await?;
    let runs = state
        .store()
        .list_runs()
        .await?
        .into_iter()
        .filter(|r| r.work_id == Some(id))
        .collect();
    // Its rounds that ended, including the ones since deleted: what the group did outlives
    // the runs in it.
    let history = state
        .store()
        .list_run_history(None)
        .await?
        .into_iter()
        .filter(|entry| entry.work_id == Some(id))
        .collect();
    Ok(Json(WorkDetail {
        work,
        runs,
        history,
    }))
}

/// `GET /v1/history?repo=<path>`: what runs left in a workspace, the deleted ones too. Without
/// `repo`, every workspace's.
#[derive(Debug, Deserialize)]
struct HistoryQuery {
    #[serde(default)]
    repo: Option<String>,
}

async fn list_history(
    State(state): State<Arc<AppState>>,
    Query(q): Query<HistoryQuery>,
) -> ApiResult<Json<ListHistoryResponse>> {
    let repo = q
        .repo
        .map(|repo| repo.trim().to_owned())
        .filter(|repo| !repo.is_empty())
        .map(PathBuf::from);
    Ok(Json(ListHistoryResponse {
        history: state.store().list_run_history(repo.as_deref()).await?,
    }))
}

async fn create_work_run(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(req): Json<CreateWorkRunRequest>,
) -> ApiResult<(StatusCode, Json<Run>)> {
    let id = id
        .parse::<crossagents_core::WorkId>()
        .map_err(|_| CoreError::Conflict("invalid work id".into()))?;
    let run = state
        .orchestrator
        .create_work_round(id, req.request, req.title, req.from.as_deref())
        .await?;
    Ok((StatusCode::CREATED, Json(run)))
}

async fn create_run(
    State(state): State<Arc<AppState>>,
    Json(req): Json<CreateRunRequest>,
) -> ApiResult<(StatusCode, Json<Run>)> {
    let escalate = match &req.escalate {
        Some(key) => Some(agent_id(&state, key).await?),
        None => None,
    };
    let reviewer = match &req.reviewer {
        Some(key) => Some(agent_id(&state, key).await?),
        None => None,
    };
    let mut team = Vec::new();
    for name in req.team.iter().flatten() {
        team.push(agent_id(&state, name).await?);
    }
    let planner = agent_id(&state, &req.planner).await?;
    let worker = match &req.worker {
        Some(key) => agent_id(&state, key).await?,
        None => planner,
    };
    // The planner's workspace, wherever it works now (an ended run's checkout, say), from
    // the branch it is on (docs/tasks/S1.md §3.2).
    let planner_agent = state.store().get_agent(&AgentKey::Id(planner)).await?;
    let (repo, base_branch) = (planner_agent.home().to_path_buf(), None);
    let attachments = store_uploads(
        &state,
        &AgentKey::Id(planner),
        req.attachments.unwrap_or_default(),
    )
    .await?;
    let new = NewRun {
        attachments,
        origin_chat_id: None,
        request: req.request,
        title: req.title,
        planner,
        repo: Some(repo),
        base_branch,
        lead_place: req
            .lead_place
            .unwrap_or(crossagents_core::LeadPlace::Worktree),
        config: RunConfig {
            worker,
            escalate,
            reviewer,
            auto_approve: req.auto_approve,
            max_parallel: req.max_parallel.unwrap_or(RunConfig::DEFAULT_MAX_PARALLEL),
            max_attempts: req.max_attempts.unwrap_or(RunConfig::DEFAULT_MAX_ATTEMPTS),
            team,
            policy: req.policy.unwrap_or_default(),
        },
    };
    let mut run = state
        .orchestrator
        .create_run_with_choice(new, req.fresh, req.restore)
        .await?;
    // Every run belongs to a work group: its next round continues from this one.
    state.orchestrator.work_of_run(&mut run).await?;
    Ok((StatusCode::CREATED, Json(run)))
}

async fn list_runs(State(state): State<Arc<AppState>>) -> ApiResult<Json<ListRunsResponse>> {
    Ok(Json(ListRunsResponse {
        runs: state.store().list_runs().await?,
    }))
}

async fn run_detail(state: &AppState, id: RunId) -> ApiResult<Json<RunDetail>> {
    Ok(Json(RunDetail {
        run: state.store().get_run(id).await?,
        tasks: state.store().list_tasks(id).await?,
    }))
}

async fn get_run(
    State(state): State<Arc<AppState>>,
    Path(key): Path<String>,
) -> ApiResult<Json<RunDetail>> {
    let id = resolve_run(&state, &key).await?;
    run_detail(&state, id).await
}

async fn approve_run(
    State(state): State<Arc<AppState>>,
    Path(key): Path<String>,
    req: Option<Json<ApproveRunRequest>>,
) -> ApiResult<Json<RunDetail>> {
    let id = resolve_run(&state, &key).await?;
    let req = req.map(|Json(r)| r).unwrap_or_default();
    let mut assignees = Vec::new();
    for (task, worker) in req.assignees.into_iter().flatten() {
        let worker = match worker {
            Some(key) => Some(agent_id(&state, &key).await?),
            None => None,
        };
        assignees.push((task, worker));
    }
    let approval = Approval {
        policy: req.policy,
        max_parallel: req.max_parallel,
        assignees,
    };
    state.orchestrator.approve(id, approval).await?;
    run_detail(&state, id).await
}

async fn reject_run(
    State(state): State<Arc<AppState>>,
    Path(key): Path<String>,
    Json(req): Json<RejectRunRequest>,
) -> ApiResult<Json<RunDetail>> {
    let id = resolve_run(&state, &key).await?;
    state.orchestrator.reject(id, req.reason).await?;
    run_detail(&state, id).await
}

async fn cancel_run(
    State(state): State<Arc<AppState>>,
    Path(key): Path<String>,
) -> ApiResult<Json<RunDetail>> {
    let id = resolve_run(&state, &key).await?;
    state.orchestrator.cancel(id).await?;
    run_detail(&state, id).await
}

/// What `DELETE /v1/runs/{key}` takes: delete the run's branches too, and delete it even with
/// uncommitted work in its checkout (docs/tasks/R1.md §3.2).
#[derive(Debug, Default, Deserialize)]
struct DeleteRunQuery {
    #[serde(default)]
    branches: bool,
    #[serde(default)]
    force: bool,
}

/// Deletes a run that ended: its row, its tasks, the agents it started, its working copies
/// and, by choice, its branches. A checkout with unlanded work answers 409 with the files.
async fn delete_run(
    State(state): State<Arc<AppState>>,
    Path(key): Path<String>,
    Query(q): Query<DeleteRunQuery>,
) -> ApiResult<Json<DeleteRunResponse>> {
    let id = resolve_run(&state, &key).await?;
    let done = state
        .orchestrator
        .delete_run(
            id,
            DeleteRun {
                branches: q.branches,
                force: q.force,
            },
        )
        .await?;
    Ok(Json(DeleteRunResponse {
        agents: crossagents_api_types::DeletedRunAgents {
            returned: done.agents.returned,
            archived: done.agents.archived,
        },
        worktrees: done.worktrees,
        branches: done.branches,
        warnings: done.warnings,
    }))
}

/// The person lands a run (whatever the run's policy says about the lead).
async fn land_run(
    State(state): State<Arc<AppState>>,
    Path(key): Path<String>,
    Json(req): Json<LandRequest>,
) -> ApiResult<Json<RunDetail>> {
    let id = resolve_run(&state, &key).await?;
    state
        .orchestrator
        .land(id, req.mode.unwrap_or(LandMode::Merge), "person", None)
        .await?;
    run_detail(&state, id).await
}

/// The person changes how a run that is already going continues by itself, and may hand its
/// allowance out again (a run whose wakeups ran out otherwise stays where it is until the
/// person writes to the lead). The clock reads the policy back on every tick, so the write
/// is all it takes; `null` on `continuation` in the run is what the clock checks.
async fn update_run_policy(
    State(state): State<Arc<AppState>>,
    Path(key): Path<String>,
    Json(req): Json<UpdateRunPolicyRequest>,
) -> ApiResult<Json<RunDetail>> {
    if req.continuation.is_none() && !req.reset_attempts && req.lead_models.is_none() {
        return Err(AppError::bad_request(
            "say what to change: continuation (on or off, with its limits), lead_models, or reset_attempts",
        ));
    }
    let id = resolve_run(&state, &key).await?;
    let continuation_to_publish = {
        let _guard = state.orchestrator.lock_run(id).await;
        let mut run = state.store().get_run(id).await?;
        if let Some(lead_models_update) = req.lead_models {
            run.config.policy.lead_models = lead_models_update.and_then(|mut m| {
                m.plan = m.plan.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty());
                m.coordinate = m
                    .coordinate
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty());
                m.verify = m
                    .verify
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty());
                m.is_set().then_some(m)
            });
        }
        if let Some(update) = req.continuation {
            if update.enabled {
                // Kept as a value and edited field by field: a limit the request does not
                // mention keeps what the run had (or the default when it had no policy), and a
                // limit added to the policy later does not have to be named here.
                let mut policy = run.config.policy.continuation.take().unwrap_or_default();
                if let Some(max_attempts) = update.max_attempts {
                    policy.max_attempts = max_attempts;
                }
                if let Some(interval_seconds) = update.interval_seconds {
                    policy.interval_seconds = interval_seconds;
                }
                // Stated or not is the question here: `null` turns the stuck report off, while
                // saying nothing about it keeps the run's own setting.
                if let Some(stuck_minutes) = update.stuck_minutes {
                    policy.stuck_minutes = stuck_minutes;
                }
                run.config.policy.continuation = Some(policy);
            } else {
                // Off leaves nothing behind for the clock (or a client) to read as still on.
                run.config.policy.continuation = None;
                run.continuation = None;
            }
        }
        if req.reset_attempts
            && let Some(mut continuation) = run.continuation.take()
        {
            // A fresh allowance: the cap is counted from zero, and the fact that the person
            // was told the old one ran out is forgotten, so the next exhaustion tells again.
            continuation.attempts = 0;
            continuation.exhausted_notified = false;
            // Re-arming also lifts a pause the automation breaker set: the person has looked at
            // the failing stretch and asked for it to run again, so the counts start over.
            continuation.health = Default::default();
            // The clock arms the next wakeup from the interval it reads; it does not fire
            // one immediately.
            continuation.next_at = None;
            run.continuation = Some(continuation);
        }
        run.updated_at = Utc::now();
        state.store().update_run(&run).await?;
        run.continuation.as_deref().cloned()
    };
    if let Some(continuation) = continuation_to_publish
        && let Err(error) = state
            .bus
            .publish(EventKind::RunContinuationChanged {
                id,
                state: continuation,
            })
            .await
    {
        tracing::error!(%error, run = %id, "cannot publish a policy change");
    }
    run_detail(&state, id).await
}

/// `GET /v1/runs/{key}/retro`: the run's retro as Markdown (docs/tasks/SELF.md C1), folded
/// from its trace and its `issue/` notes. Only a run that ended has one. The caller writes
/// it where it belongs: the command line in the repository of the current directory, the
/// lead's `run_retro` in its own checkout.
async fn run_retro(
    State(state): State<Arc<AppState>>,
    Path(key): Path<String>,
) -> ApiResult<Json<serde_json::Value>> {
    let id = resolve_run(&state, &key).await?;
    let run = state.store().get_run(id).await?;
    let doc = crate::retro::document(&**state.store(), &run).await?;
    Ok(Json(serde_json::json!({
        "run": run.id,
        "markdown": doc.markdown,
        "findings": doc.findings,
        "issues": doc.issues,
    })))
}

/// What happened in a run, by task, from its events (docs/tasks/DOGFOOD.md §8).
async fn run_trace(
    State(state): State<Arc<AppState>>,
    Path(key): Path<String>,
) -> ApiResult<Json<RunTrace>> {
    let id = resolve_run(&state, &key).await?;
    let mut tracer = crate::trace::Tracer::new(id);
    let mut after = 0;
    loop {
        let page = state.store().events_since(after, EVENT_PAGE).await?;
        let Some(last) = page.last().map(|e| e.seq) else {
            break;
        };
        after = last;
        for event in &page {
            tracer.push(event);
        }
    }
    let mut trace = tracer.finish();
    // The tasks as stored: titles, the latest status, failures; and tasks with no events.
    for task in state.store().list_tasks(id).await? {
        let found = trace.tasks.iter_mut().find(|t| t.task_id == Some(task.id));
        let entry = match found {
            Some(entry) => entry,
            None => {
                trace.tasks.push(TaskTrace {
                    task_id: Some(task.id),
                    key: task.key.clone(),
                    ..TaskTrace::default()
                });
                trace.tasks.last_mut().unwrap()
            }
        };
        entry.title = Some(task.title.clone());
        entry.status = Some(task.status);
        entry.failure = task.report.failure.clone();
    }
    Ok(Json(trace))
}

/// What the run spent, split by agent and model — its cost bar
/// (docs/research/multica.md §十三).
async fn run_cost(
    State(state): State<Arc<AppState>>,
    Path(key): Path<String>,
) -> ApiResult<Json<RunCostResponse>> {
    let id = resolve_run(&state, &key).await?;
    Ok(Json(
        crate::run_cost::compute(state.store().as_ref(), id).await?,
    ))
}

/// A task of `run` by id or key (`auth` or `#auth`).
async fn resolve_task(state: &AppState, run: RunId, key: &str) -> ApiResult<TaskId> {
    if let Ok(id) = key.parse::<TaskId>() {
        return Ok(id);
    }
    let key = key.trim().trim_start_matches('#');
    state
        .store()
        .list_tasks(run)
        .await?
        .into_iter()
        .find(|t| t.key == key)
        .map(|t| t.id)
        .ok_or_else(|| {
            CoreError::NotFound {
                kind: "task",
                id: key.to_owned(),
            }
            .into()
        })
}

fn changes_response(changes: crossagents_orchestrator::Changes) -> Json<ChangesResponse> {
    Json(ChangesResponse {
        base: changes.base,
        head: changes.head,
        diff: changes.diff,
        truncated: changes.truncated,
    })
}

/// Everything a task changed, for the person's review (docs/tasks/DOGFOOD.md §2).
async fn task_diff(
    State(state): State<Arc<AppState>>,
    Path((key, task)): Path<(String, String)>,
) -> ApiResult<Json<ChangesResponse>> {
    let run = resolve_run(&state, &key).await?;
    let task = resolve_task(&state, run, &task).await?;
    Ok(changes_response(
        state.orchestrator.task_changes(run, task).await?,
    ))
}

/// What landing the run would bring into its base branch.
async fn run_diff(
    State(state): State<Arc<AppState>>,
    Path(key): Path<String>,
) -> ApiResult<Json<ChangesResponse>> {
    let run = resolve_run(&state, &key).await?;
    Ok(changes_response(state.orchestrator.run_changes(run).await?))
}

// ---------------------------------------------------------------------------------------
// Commit graph (read-only)

/// What `GET .../graph` takes: how many commits to hand out (200 when absent, at most 500).
#[derive(Debug, Default, Deserialize)]
struct GraphQuery {
    #[serde(default)]
    limit: Option<usize>,
}

fn graph_kind(kind: crossagents_orchestrator::graph::RefKind) -> GraphRefKind {
    use crossagents_orchestrator::graph::RefKind;
    match kind {
        RefKind::Base => GraphRefKind::Base,
        RefKind::Run => GraphRefKind::Run,
        RefKind::Task => GraphRefKind::Task,
        RefKind::Head => GraphRefKind::Head,
        RefKind::Other => GraphRefKind::Other,
    }
}

fn graph_response(graph: crossagents_orchestrator::Graph) -> Json<CommitGraph> {
    Json(CommitGraph {
        base_branch: graph.base_branch,
        run_branch: graph.run_branch,
        refs: graph
            .refs
            .into_iter()
            .map(|entry| GraphRef {
                name: entry.name,
                kind: graph_kind(entry.kind),
                sha: entry.sha,
                task_key: entry.task_key,
                task_title: entry.task_title,
            })
            .collect(),
        commits: graph
            .commits
            .into_iter()
            .map(|commit| GraphCommit {
                sha: commit.sha,
                parents: commit.parents,
                subject: commit.subject,
                author: commit.author,
                time: commit.time,
                refs: commit.refs,
            })
            .collect(),
        truncated: graph.truncated,
    })
}

/// The commits of a run's base, run and task branches.
async fn run_graph(
    State(state): State<Arc<AppState>>,
    Path(key): Path<String>,
    Query(q): Query<GraphQuery>,
) -> ApiResult<Json<CommitGraph>> {
    let run = resolve_run(&state, &key).await?;
    Ok(graph_response(
        state
            .orchestrator
            .run_graph(run, q.limit.unwrap_or(0))
            .await?,
    ))
}

/// The commits of the repository an agent works in: its HEAD and local branches.
async fn agent_graph(
    State(state): State<Arc<AppState>>,
    Path(key): Path<String>,
    Query(q): Query<GraphQuery>,
) -> ApiResult<Json<CommitGraph>> {
    let agent = state.store().get_agent(&AgentKey::parse(&key)).await?;
    Ok(graph_response(
        state
            .orchestrator
            .agent_graph(&agent, q.limit.unwrap_or(0))
            .await?,
    ))
}

/// A commit sha as the route carries it; anything else is refused before git sees it.
fn commit_sha(sha: &str) -> ApiResult<&str> {
    if !crossagents_orchestrator::graph::valid_sha(sha) {
        return Err(AppError::bad_request(format!(
            "{sha:?} is not a commit sha (4 to 40 lowercase hex digits)"
        )));
    }
    Ok(sha)
}

/// What one commit of a run changed.
async fn run_commit_diff(
    State(state): State<Arc<AppState>>,
    Path((key, sha)): Path<(String, String)>,
) -> ApiResult<Json<ChangesResponse>> {
    let run = resolve_run(&state, &key).await?;
    let sha = commit_sha(&sha)?;
    Ok(changes_response(
        state.orchestrator.run_commit_diff(run, sha).await?,
    ))
}

/// What one commit of an agent's repository changed.
async fn agent_commit_diff(
    State(state): State<Arc<AppState>>,
    Path((key, sha)): Path<(String, String)>,
) -> ApiResult<Json<ChangesResponse>> {
    let agent = state.store().get_agent(&AgentKey::parse(&key)).await?;
    let sha = commit_sha(&sha)?;
    Ok(changes_response(
        state.orchestrator.agent_commit_diff(&agent, sha).await?,
    ))
}

// ---------------------------------------------------------------------------------------
// Git view (read-only, docs/TODO.md §14)

/// What `GET /v1/git/*` takes: the project directory, and the graph's limit.
#[derive(Debug, Default, Deserialize)]
struct GitQuery {
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
}

impl GitQuery {
    fn path(&self) -> &str {
        self.path.as_deref().unwrap_or("")
    }
}

fn git_file_state(state: gitview::FileState) -> GitFileState {
    use gitview::FileState;
    match state {
        FileState::Unchanged => GitFileState::Unchanged,
        FileState::Modified => GitFileState::Modified,
        FileState::Added => GitFileState::Added,
        FileState::Deleted => GitFileState::Deleted,
        FileState::Renamed => GitFileState::Renamed,
        FileState::Copied => GitFileState::Copied,
        FileState::TypeChanged => GitFileState::TypeChanged,
        FileState::Unmerged => GitFileState::Unmerged,
        FileState::Unknown => GitFileState::Unknown,
    }
}

fn git_ref_kind(kind: gitview::RepoRefKind) -> GitRefKind {
    use gitview::RepoRefKind;
    match kind {
        RepoRefKind::Head => GitRefKind::Head,
        RepoRefKind::Local => GitRefKind::Local,
        RepoRefKind::Remote => GitRefKind::Remote,
        RepoRefKind::Tag => GitRefKind::Tag,
    }
}

/// The local and remote-tracking branches of a project, with their upstreams.
async fn git_branches(
    State(state): State<Arc<AppState>>,
    Query(q): Query<GitQuery>,
) -> ApiResult<Json<GitBranchesResponse>> {
    let branches = state.orchestrator.git_branches(q.path()).await?;
    Ok(Json(GitBranchesResponse {
        root: branches.root.display().to_string(),
        branches: branches
            .entries
            .into_iter()
            .map(|branch| GitBranch {
                name: branch.name,
                remote: branch.remote,
                sha: branch.sha,
                upstream: branch.upstream,
                ahead: branch.ahead,
                behind: branch.behind,
                current: branch.current,
            })
            .collect(),
        head: branches.head,
        head_sha: branches.head_sha,
    }))
}

/// The working copy status of a project.
async fn git_status(
    State(state): State<Arc<AppState>>,
    Query(q): Query<GitQuery>,
) -> ApiResult<Json<GitStatusResponse>> {
    let status = state.orchestrator.git_status(q.path()).await?;
    Ok(Json(GitStatusResponse {
        root: status.root.display().to_string(),
        head: status.head,
        branch: status.branch,
        upstream: status.upstream,
        ahead: status.ahead,
        behind: status.behind,
        entries: status
            .entries
            .into_iter()
            .map(|entry| GitStatusEntry {
                path: entry.path,
                orig_path: entry.orig_path,
                index: git_file_state(entry.index),
                worktree: git_file_state(entry.worktree),
                untracked: entry.untracked,
                conflicted: entry.conflicted,
            })
            .collect(),
    }))
}

/// One commit of a project.
async fn git_commit(
    State(state): State<Arc<AppState>>,
    Path(sha): Path<String>,
    Query(q): Query<GitQuery>,
) -> ApiResult<Json<GitCommitResponse>> {
    let sha = commit_sha(&sha)?;
    let commit = state.orchestrator.git_commit(q.path(), sha).await?;
    Ok(Json(GitCommitResponse {
        root: commit.root.display().to_string(),
        sha: commit.sha,
        parents: commit.parents,
        author: commit.author,
        author_email: commit.author_email,
        time: commit.time,
        subject: commit.subject,
        message: commit.message,
    }))
}

/// What one commit of a project changed, against its first parent.
async fn git_commit_diff(
    State(state): State<Arc<AppState>>,
    Path(sha): Path<String>,
    Query(q): Query<GitQuery>,
) -> ApiResult<Json<ChangesResponse>> {
    let sha = commit_sha(&sha)?;
    let root = state.orchestrator.git_repo(q.path()).await?;
    Ok(changes_response(
        crossagents_orchestrator::graph::commit_diff(&root, sha).await?,
    ))
}

/// The whole repository's graph (`git log --all`).
async fn git_graph(
    State(state): State<Arc<AppState>>,
    Query(q): Query<GitQuery>,
) -> ApiResult<Json<GitGraph>> {
    let graph = state
        .orchestrator
        .git_graph(q.path(), q.limit.unwrap_or(0))
        .await?;
    Ok(Json(GitGraph {
        root: graph.root.display().to_string(),
        refs: graph
            .refs
            .into_iter()
            .map(|entry| GitGraphRef {
                name: entry.name,
                kind: git_ref_kind(entry.kind),
                sha: entry.sha,
            })
            .collect(),
        commits: graph
            .commits
            .into_iter()
            .map(|commit| GraphCommit {
                sha: commit.sha,
                parents: commit.parents,
                subject: commit.subject,
                author: commit.author,
                time: commit.time,
                refs: commit.refs,
            })
            .collect(),
        truncated: graph.truncated,
    }))
}

// ---------------------------------------------------------------------------------------
// Files (read-only)

/// What `GET {scope}/files/*` takes: the directory or file, a git ref to read it at, and
/// whether to list what .gitignore hides too.
#[derive(Debug, Default, Deserialize)]
struct FilesQuery {
    #[serde(default)]
    path: Option<String>,
    /// Read at this ref instead of the working copy (`ref` in the query string).
    #[serde(default, rename = "ref")]
    git_ref: Option<String>,
    /// List what .gitignore hides too, marked ignored.
    #[serde(default)]
    all: bool,
}

impl FilesQuery {
    fn path(&self) -> &str {
        self.path.as_deref().unwrap_or("")
    }

    fn git_ref(&self) -> Option<&str> {
        self.git_ref
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
    }
}

fn file_kind(kind: crossagents_orchestrator::files::Kind) -> FileKind {
    match kind {
        crossagents_orchestrator::files::Kind::Dir => FileKind::Dir,
        crossagents_orchestrator::files::Kind::File => FileKind::File,
        crossagents_orchestrator::files::Kind::Symlink => FileKind::Symlink,
    }
}

/// What `GET {scope}/files/search` takes: the name to find, and whether to search what
/// .gitignore hides too.
#[derive(Debug, Default, Deserialize)]
struct FileSearchQuery {
    #[serde(default)]
    q: String,
    #[serde(default)]
    all: bool,
}

fn file_change(change: workspace_files::Change) -> FileGitChange {
    match change {
        workspace_files::Change::Added => FileGitChange::Added,
        workspace_files::Change::Modified => FileGitChange::Modified,
        workspace_files::Change::Deleted => FileGitChange::Deleted,
    }
}

async fn agent_files_tree(
    State(state): State<Arc<AppState>>,
    Path(key): Path<String>,
    Query(q): Query<FilesQuery>,
) -> ApiResult<Json<FileTreeResponse>> {
    let agent = state.store().get_agent(&AgentKey::parse(&key)).await?;
    if crate::runtime::is_remote_agent(&agent) {
        return crate::api_nodes::remote_agent_files_tree(&state, &agent, q.path(), q.all).await;
    }
    files_tree(&state, FilesScope::Agent(&agent), q).await
}

async fn run_files_tree(
    State(state): State<Arc<AppState>>,
    Path(key): Path<String>,
    Query(q): Query<FilesQuery>,
) -> ApiResult<Json<FileTreeResponse>> {
    let run = resolve_run(&state, &key).await?;
    files_tree(&state, FilesScope::Run(run), q).await
}

async fn task_files_tree(
    State(state): State<Arc<AppState>>,
    Path((key, task)): Path<(String, String)>,
    Query(q): Query<FilesQuery>,
) -> ApiResult<Json<FileTreeResponse>> {
    let run = resolve_run(&state, &key).await?;
    let task = resolve_task(&state, run, &task).await?;
    files_tree(&state, FilesScope::Task { run, task }, q).await
}

async fn agent_files_content(
    State(state): State<Arc<AppState>>,
    Path(key): Path<String>,
    Query(q): Query<FilesQuery>,
) -> ApiResult<Json<FileContentResponse>> {
    let agent = state.store().get_agent(&AgentKey::parse(&key)).await?;
    if crate::runtime::is_remote_agent(&agent) {
        return crate::api_nodes::remote_agent_files_content(&state, &agent, q.path()).await;
    }
    files_content(&state, FilesScope::Agent(&agent), q).await
}

/// `GET /v1/agents/{key}/files/image?path=`: an image a tool call named by path, base64 like
/// an attachment, so a client can show it as a `data:` URL (crate::image says what is
/// allowed; anything else is the usual error body with the reason).
async fn agent_files_image(
    State(state): State<Arc<AppState>>,
    Path(key): Path<String>,
    Query(q): Query<FilesQuery>,
) -> ApiResult<Json<ImageContent>> {
    let agent = state.store().get_agent(&AgentKey::parse(&key)).await?;
    let input = q.path();
    if input.trim().is_empty() {
        return Err(AppError::bad_request(
            "path is missing: `?path=<an image inside the agent's working directory or the system temp directory>`",
        ));
    }
    let root = state
        .orchestrator
        .files_root(FilesScope::Agent(&agent))
        .await?;
    crate::paths::refuse_remote(&root, input)?;
    let abs = crate::image::locate(&root, input)?;
    let (kind, bytes) = crate::image::load(&abs, input).await?;
    Ok(Json(ImageContent {
        path: abs.display().to_string(),
        mime: kind.content_type().to_owned(),
        size: bytes.len() as u64,
        data: STANDARD.encode(&bytes),
    }))
}

#[derive(Debug, Deserialize, Default)]
struct MediaQuery {
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    offset: Option<u64>,
    #[serde(default)]
    limit: Option<u64>,
}

/// `GET /v1/agents/{key}/files/media?path=&offset=&limit=`: serves images, audio (mp3/wav/m4a/ogg/flac),
/// video (mp4/webm/mov), PDFs, text files, and common documents referenced in an agent reply, with
/// chunked streaming support for mobile WebRTC/iroh and remote desktop clients.
async fn agent_files_media(
    State(state): State<Arc<AppState>>,
    Path(key): Path<String>,
    Query(q): Query<MediaQuery>,
) -> ApiResult<Json<MediaContent>> {
    let agent = state.store().get_agent(&AgentKey::parse(&key)).await?;
    let input = q.path.unwrap_or_default();
    if input.trim().is_empty() {
        return Err(AppError::bad_request(
            "path is missing: `?path=<a media or document path inside the agent's working directory or temp directory>`",
        ));
    }
    if crate::runtime::is_remote_agent(&agent) {
        return crate::api_nodes::remote_agent_files_media(
            &state,
            &agent,
            &input,
            q.offset,
            q.limit,
        )
        .await;
    }
    let root = state
        .orchestrator
        .files_root(FilesScope::Agent(&agent))
        .await?;
    let normalized = crate::media::normalize_input_path(&input);
    crate::paths::refuse_remote(&root, &normalized)?;
    let attachments_dir = state.home.join("attachments").join(agent.id.to_string());
    let abs = crate::media::locate(&root, Some(&attachments_dir), &input)?;
    let offset = q.offset;
    let limit = q.limit;
    let content = tokio::task::spawn_blocking(move || {
        crate::media::load_chunk(&abs, &input, offset, limit)
    })
    .await
    .map_err(|e| AppError::from(CoreError::Agent(format!("media read failed: {e}"))))??;
    Ok(Json(content))
}

async fn run_files_content(
    State(state): State<Arc<AppState>>,
    Path(key): Path<String>,
    Query(q): Query<FilesQuery>,
) -> ApiResult<Json<FileContentResponse>> {
    let run = resolve_run(&state, &key).await?;
    files_content(&state, FilesScope::Run(run), q).await
}

async fn task_files_content(
    State(state): State<Arc<AppState>>,
    Path((key, task)): Path<(String, String)>,
    Query(q): Query<FilesQuery>,
) -> ApiResult<Json<FileContentResponse>> {
    let run = resolve_run(&state, &key).await?;
    let task = resolve_task(&state, run, &task).await?;
    files_content(&state, FilesScope::Task { run, task }, q).await
}

async fn agent_files_status(
    State(state): State<Arc<AppState>>,
    Path(key): Path<String>,
) -> ApiResult<Json<FileStatusResponse>> {
    let agent = state.store().get_agent(&AgentKey::parse(&key)).await?;
    if crate::runtime::is_remote_agent(&agent) {
        return crate::api_nodes::remote_agent_files_status(&state, &agent).await;
    }
    files_status(&state, FilesScope::Agent(&agent)).await
}

async fn run_files_status(
    State(state): State<Arc<AppState>>,
    Path(key): Path<String>,
) -> ApiResult<Json<FileStatusResponse>> {
    let run = resolve_run(&state, &key).await?;
    files_status(&state, FilesScope::Run(run)).await
}

async fn task_files_status(
    State(state): State<Arc<AppState>>,
    Path((key, task)): Path<(String, String)>,
) -> ApiResult<Json<FileStatusResponse>> {
    let run = resolve_run(&state, &key).await?;
    let task = resolve_task(&state, run, &task).await?;
    files_status(&state, FilesScope::Task { run, task }).await
}

async fn agent_files_search(
    State(state): State<Arc<AppState>>,
    Path(key): Path<String>,
    Query(q): Query<FileSearchQuery>,
) -> ApiResult<Json<FileSearchResponse>> {
    let agent = state.store().get_agent(&AgentKey::parse(&key)).await?;
    if crate::runtime::is_remote_agent(&agent) {
        return crate::api_nodes::remote_agent_files_search(&state, &agent, &q.q, q.all).await;
    }
    files_search(&state, FilesScope::Agent(&agent), q).await
}

async fn run_files_search(
    State(state): State<Arc<AppState>>,
    Path(key): Path<String>,
    Query(q): Query<FileSearchQuery>,
) -> ApiResult<Json<FileSearchResponse>> {
    let run = resolve_run(&state, &key).await?;
    files_search(&state, FilesScope::Run(run), q).await
}

async fn task_files_search(
    State(state): State<Arc<AppState>>,
    Path((key, task)): Path<(String, String)>,
    Query(q): Query<FileSearchQuery>,
) -> ApiResult<Json<FileSearchResponse>> {
    let run = resolve_run(&state, &key).await?;
    let task = resolve_task(&state, run, &task).await?;
    files_search(&state, FilesScope::Task { run, task }, q).await
}

async fn agent_files_resolve(
    State(state): State<Arc<AppState>>,
    Path(key): Path<String>,
    Json(req): Json<ResolvePathsRequest>,
) -> ApiResult<Json<ResolvePathsResponse>> {
    let agent = state.store().get_agent(&AgentKey::parse(&key)).await?;
    if crate::runtime::is_remote_agent(&agent) {
        return crate::api_nodes::remote_agent_files_resolve(&state, &agent, req).await;
    }
    files_resolve(&state, FilesScope::Agent(&agent), req).await
}

async fn run_files_resolve(
    State(state): State<Arc<AppState>>,
    Path(key): Path<String>,
    Json(req): Json<ResolvePathsRequest>,
) -> ApiResult<Json<ResolvePathsResponse>> {
    let run = resolve_run(&state, &key).await?;
    files_resolve(&state, FilesScope::Run(run), req).await
}

async fn task_files_resolve(
    State(state): State<Arc<AppState>>,
    Path((key, task)): Path<(String, String)>,
    Json(req): Json<ResolvePathsRequest>,
) -> ApiResult<Json<ResolvePathsResponse>> {
    let run = resolve_run(&state, &key).await?;
    let task = resolve_task(&state, run, &task).await?;
    files_resolve(&state, FilesScope::Task { run, task }, req).await
}

async fn files_tree(
    state: &AppState,
    scope: FilesScope<'_>,
    q: FilesQuery,
) -> ApiResult<Json<FileTreeResponse>> {
    crate::paths::refuse_remote_in(&state.orchestrator, scope, q.path()).await?;
    let git_ref = q.git_ref().map(str::to_owned);
    let tree = state
        .orchestrator
        .files_tree(scope, q.path(), git_ref.as_deref(), q.all)
        .await?;
    Ok(Json(FileTreeResponse {
        root: tree.root.display().to_string(),
        path: tree.path,
        git_ref,
        entries: tree
            .entries
            .into_iter()
            .map(|entry| FileEntry {
                name: entry.name,
                path: entry.path,
                kind: file_kind(entry.kind),
                size: entry.size,
                ignored: entry.ignored,
            })
            .collect(),
    }))
}

async fn files_status(
    state: &AppState,
    scope: FilesScope<'_>,
) -> ApiResult<Json<FileStatusResponse>> {
    let (root, changes) = state.orchestrator.files_status(scope).await?;
    let git = changes.is_some();
    Ok(Json(FileStatusResponse {
        root: root.display().to_string(),
        git,
        entries: changes
            .unwrap_or_default()
            .into_iter()
            .map(|entry| FileStatusEntry {
                path: entry.path,
                change: file_change(entry.change),
            })
            .collect(),
    }))
}

async fn files_search(
    state: &AppState,
    scope: FilesScope<'_>,
    q: FileSearchQuery,
) -> ApiResult<Json<FileSearchResponse>> {
    let (root, found) = state.orchestrator.files_search(scope, &q.q, q.all).await?;
    Ok(Json(FileSearchResponse {
        root: root.display().to_string(),
        paths: found.paths,
        truncated: found.truncated,
    }))
}

async fn files_content(
    state: &AppState,
    scope: FilesScope<'_>,
    q: FilesQuery,
) -> ApiResult<Json<FileContentResponse>> {
    crate::paths::refuse_remote_in(&state.orchestrator, scope, q.path()).await?;
    let git_ref = q.git_ref().map(str::to_owned);
    let file = state
        .orchestrator
        .files_content(scope, q.path(), git_ref.as_deref())
        .await?;
    Ok(Json(FileContentResponse {
        path: file.path,
        abs_path: file.abs_path.display().to_string(),
        size: file.contents.size,
        binary: file.contents.binary,
        truncated: file.contents.truncated,
        text: file.contents.text,
        git_ref,
    }))
}

/// Which of the strings name something inside the workspace: missing and outside paths are
/// `None`, in their order, and the call itself does not fail for them.
async fn files_resolve(
    state: &AppState,
    scope: FilesScope<'_>,
    req: ResolvePathsRequest,
) -> ApiResult<Json<ResolvePathsResponse>> {
    let inputs = crate::paths::without_remote(&state.orchestrator, scope, &req.paths).await?;
    let found = state.orchestrator.files_resolve(scope, &inputs).await?;
    Ok(Json(ResolvePathsResponse {
        entries: req
            .paths
            .into_iter()
            .zip(found)
            .map(|(input, hit)| ResolvedPath {
                input,
                path: hit.as_ref().map(|found| found.path.clone()),
                abs_path: hit
                    .as_ref()
                    .map(|found| found.abs_path.display().to_string()),
                kind: hit.map(|found| file_kind(found.kind)),
            })
            .collect(),
    }))
}

/// The person's comments on a task, to its worker; optionally sends the task back.
async fn review_task(
    State(state): State<Arc<AppState>>,
    Path((key, task)): Path<(String, String)>,
    Json(req): Json<TaskReviewRequest>,
) -> ApiResult<Json<Task>> {
    let run = resolve_run(&state, &key).await?;
    let task = resolve_task(&state, run, &task).await?;
    let remarks = req
        .comments
        .into_iter()
        .map(|c| crossagents_orchestrator::Remark {
            path: c.path,
            line: c.line,
            old_side: c.side == Some(DiffSide::Old),
            text: c.text,
        })
        .collect();
    Ok(Json(
        state
            .orchestrator
            .review_task(run, task, remarks, req.note, req.rework)
            .await?,
    ))
}

/// The person puts a run's directory under git, for the runs after it.
async fn init_repo(Json(req): Json<InitRepoRequest>) -> ApiResult<Json<InitRepoRequest>> {
    GitWorkspaces.init(std::path::Path::new(&req.path)).await?;
    Ok(Json(req))
}

/// Explicitly cleans a finished run's managed workspaces while retaining its history.
async fn cleanup_run(
    State(state): State<Arc<AppState>>,
    Path(key): Path<String>,
    Query(q): Query<DeleteRunQuery>,
) -> ApiResult<Json<crossagents_orchestrator::DeletedRun>> {
    let id = resolve_run(&state, &key).await?;
    Ok(Json(state.orchestrator.cleanup_run(id, q.force).await?))
}

/// The person closes a run; open tasks are cancelled.
async fn finish_run(
    State(state): State<Arc<AppState>>,
    Path(key): Path<String>,
    Json(req): Json<FinishRequest>,
) -> ApiResult<Json<RunDetail>> {
    let id = resolve_run(&state, &key).await?;
    state.orchestrator.finish(id, req.summary, true).await?;
    run_detail(&state, id).await
}

/// `POST /v1/runs/{key}/apply` — write the workers' results into the person's own directory
/// (docs/tasks/LEAD.md §6, §10): three-way, once, and never a commit there. Safe to call
/// again: a result already applied writes nothing.
async fn apply_run(
    State(state): State<Arc<AppState>>,
    Path(key): Path<String>,
) -> ApiResult<Json<serde_json::Value>> {
    let id = resolve_run(&state, &key).await?;
    Ok(Json(state.orchestrator.apply_in_place(id).await?))
}

/// `GET /v1/runs/{key}/integration` — what the workers did, which the person's own directory
/// does not hold until an apply (docs/tasks/LEAD.md §6): the diff against the dispatch
/// snapshot, and the integration commit already applied, if any.
async fn run_integration(
    State(state): State<Arc<AppState>>,
    Path(key): Path<String>,
) -> ApiResult<Json<serde_json::Value>> {
    let id = resolve_run(&state, &key).await?;
    Ok(Json(state.orchestrator.inplace_changes(id).await?))
}

// ---------------------------------------------------------------------------------------
// Agent-facing routes

async fn me(Extension(agent): Extension<Agent>) -> Json<Agent> {
    Json(agent)
}

async fn my_tools(
    State(state): State<Arc<AppState>>,
    Extension(agent): Extension<Agent>,
) -> Json<ListToolsResponse> {
    let mut tools = state.orchestrator.tools_for(&agent).await;
    tools.extend(crate::api_nodes::mcp_tools());
    tools.extend(crate::jobs::mcp_tools());
    Json(ListToolsResponse { tools })
}

async fn call_tool(
    State(state): State<Arc<AppState>>,
    Extension(agent): Extension<Agent>,
    Path(name): Path<String>,
    body: Option<Json<serde_json::Value>>,
) -> ApiResult<Json<serde_json::Value>> {
    let input = body.map(|Json(v)| v).unwrap_or(serde_json::Value::Null);
    tracing::info!(agent = %agent.name, tool = %name, "tool call");
    // Detached: a tool may end the caller's own session (e.g. a reviewer's verdict removes
    // the reviewer), which drops this request. The state change must still finish.
    let state_for_task = state.clone();
    let orchestrator = state.orchestrator.clone();
    let bus = state.bus.clone();
    let (id, tool) = (agent.id, name.clone());
    let call = tokio::spawn(async move {
        let result =
            if let Some(res) = crate::api_nodes::call_mcp_tool(&state_for_task, &name, input.clone()).await {
                res
            } else if let Some(res) =
                crate::jobs::call_mcp_tool(&state_for_task, &agent, &name, input.clone()).await
            {
                res
            } else {
                orchestrator.call_tool(&agent, &name, input).await
            };
        // What the agent did is in its round (`agent.round`, rounds.rs). Recorded in the same
        // detached task, so a request that was dropped still counts. An external agent's calls
        // land in its next round, since the hub starts and ends its turns at the reads (rounds.rs).
        if let Err(err) = bus
            .publish(EventKind::AgentToolUsed {
                id,
                tool,
                ok: result.is_ok(),
            })
            .await
        {
            tracing::warn!(error = %err, "cannot record a tool call");
        }
        result
    });
    let result = call
        .await
        .map_err(|e| AppError::from(CoreError::Agent(format!("tool call panicked: {e}"))))?;
    Ok(Json(result?))
}

// ---------------------------------------------------------------------------------------
// Accounts

async fn list_accounts(
    State(state): State<Arc<AppState>>,
) -> ApiResult<Json<ListAccountsResponse>> {
    Ok(Json(ListAccountsResponse {
        accounts: state.store().list_accounts().await?,
    }))
}

#[derive(Debug, Deserialize)]
struct QuestionsQuery {
    /// Only what still waits for the person (default true).
    #[serde(default)]
    all: bool,
}

/// What agents put in front of the person: questions and notices.
async fn list_questions(
    State(state): State<Arc<AppState>>,
    Query(query): Query<QuestionsQuery>,
) -> ApiResult<Json<ListQuestionsResponse>> {
    Ok(Json(ListQuestionsResponse {
        items: state.store().list_human_items(!query.all).await?,
    }))
}

async fn answer_question(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(req): Json<AnswerRequest>,
) -> ApiResult<Json<HumanItem>> {
    let answer = req.answer.trim().to_owned();
    if answer.is_empty() {
        return Err(AppError::bad_request("the answer is empty"));
    }
    Ok(Json(state.orchestrator.answer_human(&id, answer).await?))
}

async fn dismiss_question(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    state.orchestrator.dismiss_human(&id).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Every account with its status, models and agents across local hub and remote nodes.
/// Optional `?node=<id>` narrows to a single machine (`local` or remote device id/name).
async fn quota(
    State(state): State<Arc<AppState>>,
    Query(query): Query<NodeQuery>,
) -> ApiResult<Json<QuotaResponse>> {
    let raw_node = query.node.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let include_local = raw_node.is_none()
        || raw_node.is_some_and(|n| n.eq_ignore_ascii_case(crate::builtin_node::LOCAL));
    let include_remote = raw_node.is_none()
        || raw_node.is_some_and(|n| !n.eq_ignore_ascii_case(crate::builtin_node::LOCAL));

    let mut views = Vec::new();
    if include_local {
        let local_name = std::env::var(if cfg!(windows) {
            "COMPUTERNAME"
        } else {
            "HOSTNAME"
        })
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "local".into());
        let now = Utc::now();
        let accounts = state.store().list_accounts().await?;
        let agents = state.store().list_agents().await?;
        let mut owners: Vec<(String, Option<String>)> = Vec::new();
        for agent in &agents {
            if !crate::runtime::is_remote_agent(agent) {
                owners.push((agent.name.clone(), state.accounts.account_for(agent).await));
            }
        }
        let local_views = futures::future::join_all(accounts.into_iter().map(|account| {
            let state = state.clone();
            let local_name = local_name.clone();
            let users: Vec<String> = owners
                .iter()
                .filter(|(_, id)| id.as_deref() == Some(account.id.as_str()))
                .map(|(name, _)| name.clone())
                .collect();
            async move {
                let status = state.accounts.status(&account.id).await?;
                let models = state.accounts.models(&account.id).await?;
                let egress = state.accounts.fingerprint(&account.id).await;
                let at_risk = state.accounts.risk_reason(&account.id);
                let egress_block = state.accounts.egress_block(&account.id);
                Ok::<_, CoreError>(AccountQuota {
                    account,
                    status,
                    models,
                    agents: users,
                    egress,
                    at_risk,
                    egress_block,
                    node: Some("local".into()),
                    node_name: Some(local_name),
                    node_online: Some(true),
                    observed_at: Some(now),
                })
            }
        }))
        .await
        .into_iter()
        .collect::<Result<Vec<_>, _>>()?;
        views.extend(local_views);
    }

    if include_remote {
        let remote_filter = remote_node_param(raw_node);
        let remote_views = state
            .remote_nodes
            .all_remote_accounts(state.store().as_ref(), remote_filter)
            .await;
        views.extend(remote_views);
    }

    Ok(Json(QuotaResponse {
        accounts: views,
        providers: state.accounts.provider_names(),
        provider_meta: state.accounts.provider_meta(),
    }))
}

async fn create_account(
    State(state): State<Arc<AppState>>,
    Query(query): Query<NodeQuery>,
    Json(req): Json<CreateAccountRequest>,
) -> ApiResult<(StatusCode, Json<Account>)> {
    if let Some(node) = remote_node_param(query.node.as_deref()) {
        let info = state
            .remote_nodes
            .resolve_online(node)
            .await
            .ok_or_else(|| CoreError::Agent(format!("节点 {node:?} 当前离线，无法添加账号")))?;
        if !state
            .remote_nodes
            .has_capability(&info.id, crossagents_node::CAPABILITY_ACCOUNTS)
            .await
        {
            return Err(CoreError::Unsupported(format!(
                "节点 {} 版本较旧，暂不支持远程管理账号",
                info.name
            ))
            .into());
        }
        let account: Account = state
            .remote_nodes
            .call(
                &info.id,
                crossagents_api_types::NodeRpcOp::AccountCreate(req),
                Duration::from_secs(30),
            )
            .await?;
        refresh_remote_accounts_snapshot(&state, &info.id).await;
        return Ok((StatusCode::CREATED, Json(account)));
    }
    Ok((StatusCode::CREATED, Json(state.accounts.create(req).await?)))
}

async fn get_account(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> ApiResult<Json<Account>> {
    Ok(Json(state.store().get_account(&id).await?))
}

async fn delete_account_route(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(query): Query<NodeQuery>,
) -> ApiResult<StatusCode> {
    if let Some(node) = remote_node_param(query.node.as_deref()) {
        let info = state
            .remote_nodes
            .resolve_online(node)
            .await
            .ok_or_else(|| CoreError::Agent(format!("节点 {node:?} 当前离线，无法删除账号")))?;
        if !state
            .remote_nodes
            .has_capability(&info.id, crossagents_node::CAPABILITY_ACCOUNTS)
            .await
        {
            return Err(CoreError::Unsupported(format!(
                "节点 {} 版本较旧，暂不支持远程管理账号",
                info.name
            ))
            .into());
        }
        let _: serde_json::Value = state
            .remote_nodes
            .call(
                &info.id,
                crossagents_api_types::NodeRpcOp::AccountRemove { id },
                Duration::from_secs(30),
            )
            .await?;
        refresh_remote_accounts_snapshot(&state, &info.id).await;
        return Ok(StatusCode::NO_CONTENT);
    }
    state.accounts.remove(&id).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn account_status(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> ApiResult<Json<AccountStatus>> {
    Ok(Json(state.accounts.status(&id).await?))
}

#[derive(Debug, Deserialize)]
struct AccountUsageQuery {
    #[serde(default)]
    by: AccountUsageGroup,
}

async fn account_usage(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(query): Query<AccountUsageQuery>,
) -> ApiResult<Json<AccountUsageResponse>> {
    Ok(Json(state.accounts.usage(&id, query.by).await?))
}

async fn account_models(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> ApiResult<Json<Vec<crossagents_core::ModelInfo>>> {
    Ok(Json(state.accounts.models(&id).await?))
}

async fn account_login(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(query): Query<NodeQuery>,
    peer: Option<Extension<Peer<SocketAddr>>>,
    Extension(grant): Extension<crate::access::Grant>,
) -> ApiResult<Json<LoginStarted>> {
    if let Some(node) = remote_node_param(query.node.as_deref()) {
        let info = state
            .remote_nodes
            .resolve_online(node)
            .await
            .ok_or_else(|| CoreError::Agent(format!("节点 {node:?} 当前离线，无法发起登录")))?;
        if !state
            .remote_nodes
            .has_capability(&info.id, crossagents_node::CAPABILITY_ACCOUNTS)
            .await
        {
            return Err(CoreError::Unsupported(format!(
                "节点 {} 版本较旧，暂不支持远程发起登录",
                info.name
            ))
            .into());
        }
        let started: LoginStarted = state
            .remote_nodes
            .call(
                &info.id,
                crossagents_api_types::NodeRpcOp::AccountLogin { id, local: false },
                Duration::from_secs(45),
            )
            .await?;
        let state_bg = state.clone();
        let node_id = info.id.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(5)).await;
            refresh_remote_accounts_snapshot(&state_bg, &node_id).await;
        });
        return Ok(Json(started));
    }
    Ok(Json(state.accounts.login(&id, login_is_local(peer, &grant)).await?))
}

async fn account_login_cancel(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(query): Query<NodeQuery>,
    peer: Option<Extension<Peer<SocketAddr>>>,
    Extension(grant): Extension<crate::access::Grant>,
) -> ApiResult<StatusCode> {
    if let Some(node) = remote_node_param(query.node.as_deref()) {
        let info = state
            .remote_nodes
            .resolve_online(node)
            .await
            .ok_or_else(|| CoreError::Agent(format!("节点 {node:?} 当前离线，无法取消登录")))?;
        let _: serde_json::Value = state
            .remote_nodes
            .call(
                &info.id,
                crossagents_api_types::NodeRpcOp::AccountCancelLogin { id },
                Duration::from_secs(15),
            )
            .await?;
        return Ok(StatusCode::NO_CONTENT);
    }
    if !login_is_local(peer, &grant) {
        return Err(CoreError::Unsupported(
            "cancel Qoder CN sign-in on the execution machine".into(),
        )
        .into());
    }
    state.accounts.cancel_local_login(&id).await;
    Ok(StatusCode::NO_CONTENT)
}

fn login_is_local(
    peer: Option<Extension<Peer<SocketAddr>>>,
    grant: &crate::access::Grant,
) -> bool {
    matches!(grant, crate::access::Grant::Level(crate::access::Level::Admin))
        && peer.is_some_and(|Extension(Peer(addr))| addr.ip().to_canonical().is_loopback())
}

async fn set_account_egress(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(query): Query<NodeQuery>,
    Json(req): Json<SetAccountEgressRequest>,
) -> ApiResult<Json<Account>> {
    if let Some(node) = remote_node_param(query.node.as_deref()) {
        let info = state
            .remote_nodes
            .resolve_online(node)
            .await
            .ok_or_else(|| CoreError::Agent(format!("节点 {node:?} 当前离线，无法修改出口策略")))?;
        let account: Account = state
            .remote_nodes
            .call(
                &info.id,
                crossagents_api_types::NodeRpcOp::AccountSetEgress { id, req },
                Duration::from_secs(30),
            )
            .await?;
        refresh_remote_accounts_snapshot(&state, &info.id).await;
        return Ok(Json(account));
    }
    let proxy_changed = req.proxy.is_some();
    let account = state
        .accounts
        .update_egress(&id, req.proxy, req.egress)
        .await?;
    if proxy_changed && let Ok(agents) = state.store().list_agents().await {
        for mut agent in agents {
            let has_own_proxy = agent
                .config
                .get("proxy")
                .and_then(|v| v.as_str())
                .is_some_and(|s| !s.trim().is_empty());
            if !has_own_proxy
                && agent.status == AgentStatus::Idle
                && state.accounts.account_for(&agent).await.as_deref() == Some(id.as_str())
            {
                let _ = state.runtime.stop(&AgentKey::Id(agent.id)).await;
                agent.status = AgentStatus::Stopped;
                let _ = state.bus.publish(EventKind::AgentUpdated { agent }).await;
            }
        }
    }
    Ok(Json(account))
}

/// `POST /v1/accounts/{id}/token`: hand a personal access token to the account's provider,
/// which keeps it in the account's own home. The token is never stored with the account nor
/// returned.
async fn set_account_token(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(query): Query<NodeQuery>,
    Json(req): Json<SetAccountTokenRequest>,
) -> ApiResult<Json<Account>> {
    if let Some(node) = remote_node_param(query.node.as_deref()) {
        let info = state
            .remote_nodes
            .resolve_online(node)
            .await
            .ok_or_else(|| CoreError::Agent(format!("节点 {node:?} 当前离线，无法设置访问令牌")))?;
        let account: Account = state
            .remote_nodes
            .call(
                &info.id,
                crossagents_api_types::NodeRpcOp::AccountSetToken { id, req },
                Duration::from_secs(30),
            )
            .await?;
        refresh_remote_accounts_snapshot(&state, &info.id).await;
        return Ok(Json(account));
    }
    let account = state.accounts.set_token(&id, req.token.as_deref()).await?;
    Ok(Json(account))
}

async fn collect_configured_proxies(state: &AppState) -> Vec<String> {
    let mut urls = Vec::new();
    if let Ok(accounts) = state.store().list_accounts().await {
        for account in accounts {
            if let Some(proxy) = account.proxy {
                urls.push(proxy);
            }
        }
    }
    if let Ok(agents) = state.store().list_agents().await {
        for agent in agents {
            if let Some(proxy) = agent.config.get("proxy").and_then(|v| v.as_str()) {
                urls.push(proxy.to_owned());
            }
        }
    }
    urls
}

async fn egress_candidates(
    State(state): State<Arc<AppState>>,
    Query(query): Query<NodeQuery>,
) -> ApiResult<Json<EgressCandidatesResponse>> {
    if let Some(node) = remote_node_param(query.node.as_deref()) {
        let info = state
            .remote_nodes
            .resolve_online(node)
            .await
            .ok_or_else(|| CoreError::Agent(format!("节点 {node:?} 当前离线，无法探测出口代理")))?;
        let resp: EgressCandidatesResponse = state
            .remote_nodes
            .call(
                &info.id,
                crossagents_api_types::NodeRpcOp::AccountEgressCandidates,
                Duration::from_secs(30),
            )
            .await?;
        return Ok(Json(resp));
    }
    let configured = collect_configured_proxies(&state).await;
    let candidates =
        crate::egress::discover_candidates(&state.home, state.accounts.echo_url(), &configured)
            .await;
    Ok(Json(EgressCandidatesResponse { candidates }))
}

async fn save_egress_proxy(
    State(state): State<Arc<AppState>>,
    Json(req): Json<SaveEgressProxyRequest>,
) -> ApiResult<Json<EgressCandidatesResponse>> {
    crate::egress::save_proxy(&state.home, req)?;
    egress_candidates(State(state), Query(NodeQuery::default())).await
}

#[derive(Debug, Deserialize)]
struct UsageQuery {
    #[serde(default)]
    by: UsageGroup,
}

async fn usage(
    State(state): State<Arc<AppState>>,
    Query(query): Query<UsageQuery>,
) -> ApiResult<Json<UsageResponse>> {
    Ok(Json(
        crate::usage::compute(state.store().as_ref(), query.by, &state.home).await?,
    ))
}

#[derive(Debug, Deserialize)]
struct UsageSeriesParams {
    #[serde(default)]
    range: Option<String>,
    #[serde(default)]
    group: Option<String>,
    #[serde(default)]
    source: Option<String>,
}

/// `GET /v1/usage/series`: token use and cost day by day, across accounts (see
/// [`crate::usage_series`]). Defaults: the last 30 days, one total, every account.
async fn usage_series(
    State(state): State<Arc<AppState>>,
    Query(params): Query<UsageSeriesParams>,
) -> ApiResult<Json<UsageSeriesResponse>> {
    let range = match params.range.as_deref().unwrap_or("30d") {
        "7d" => UsageSeriesRange::Days7,
        "30d" => UsageSeriesRange::Days30,
        "90d" => UsageSeriesRange::Days90,
        "all" => UsageSeriesRange::All,
        other => {
            return Err(AppError::bad_request(format!(
                "range must be 7d, 30d, 90d or all, not {other:?}"
            )));
        }
    };
    let group = match params.group.as_deref().unwrap_or("total") {
        "total" => UsageSeriesGroup::Total,
        "model" => UsageSeriesGroup::Model,
        "origin" => UsageSeriesGroup::Origin,
        "agent" => UsageSeriesGroup::Agent,
        "run" => UsageSeriesGroup::Run,
        other => {
            return Err(AppError::bad_request(format!(
                "group must be total, model, origin, agent or run, not {other:?}"
            )));
        }
    };
    let query = crate::usage_series::SeriesQuery {
        range,
        group,
        source: params.source.unwrap_or_else(|| "all".into()),
    };
    Ok(Json(state.accounts.usage_series(query).await?))
}

#[derive(Debug, Default, serde::Deserialize)]
struct ShutdownQuery {
    /// Stop the agents too, instead of leaving those in runtime hosts running.
    #[serde(default)]
    stop_agents: bool,
}

async fn shutdown(
    State(state): State<Arc<AppState>>,
    Query(query): Query<ShutdownQuery>,
) -> StatusCode {
    tracing::info!(
        stop_agents = query.stop_agents,
        "shutdown requested over the API"
    );
    if query.stop_agents {
        state
            .stop_agents
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }
    state.shutdown.cancel();
    StatusCode::ACCEPTED
}

// ---------------------------------------------------------------------------------------
// Event stream

#[derive(Debug, Deserialize)]
struct EventsQuery {
    since: Option<u64>,
    /// `false` ends the stream once history has been sent. Defaults to `true`.
    follow: Option<bool>,
    /// `true` skips history and sends only events published after the response starts.
    live: Option<bool>,
    /// Only events about this agent (name or id), see `EventKind::agent_id`.
    agent: Option<String>,
}

async fn events(
    State(state): State<Arc<AppState>>,
    Query(query): Query<EventsQuery>,
    headers: HeaderMap,
) -> ApiResult<Sse<impl Stream<Item = Result<SseEvent, Infallible>>>> {
    let last_event_id = headers
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse().ok());
    let since = last_event_id.or(query.since).unwrap_or(0);
    let agent = match &query.agent {
        Some(key) => Some(state.store().get_agent(&AgentKey::parse(key)).await?.id),
        None => None,
    };

    // Subscribe before responding: once the client sees the response headers, every
    // later event is guaranteed to reach it.
    let live = state.bus.subscribe();
    let (tx, rx) = mpsc::channel(256);
    // A stream is a viewer: the browser tools answer "open a window" at once when there is
    // none, instead of waiting 30 s for a GUI that is not running (docs/BROWSER.md).
    let viewer = state.orchestrator.viewers().attach();
    let follow = query.follow.unwrap_or(true);
    if query.live.unwrap_or(false) {
        let latest = match state.store().latest_event_seq().await {
            Ok(seq) => seq,
            Err(err) => {
                tracing::error!(error = %err, "cannot read latest event");
                0
            }
        };
        tokio::spawn(stream_live(state, live, latest, tx));
    } else {
        tokio::spawn(stream_events(state, live, since, follow, tx));
    }
    let stream = ReceiverStream::new(rx)
        .filter(move |event| agent.is_none() || event.kind.agent_id() == agent)
        .map(move |event| {
            // Held for as long as this stream lives; dropped with it.
            let _ = &viewer;
            Ok(to_sse(&event))
        });
    Ok(Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(15))))
}

fn to_sse(event: &Event) -> SseEvent {
    SseEvent::default()
        .id(event.seq.to_string())
        .event(event.kind.type_name())
        .data(serde_json::to_string(event).unwrap_or_default())
}

/// Sends every event with `seq > since`, then follows live events, without gaps or
/// duplicates: subscribe first, replay history from the store, then skip broadcast events
/// already sent. If the subscriber lags behind, catch up from the store again.
async fn stream_events(
    state: Arc<AppState>,
    live: broadcast::Receiver<Event>,
    since: u64,
    follow: bool,
    tx: mpsc::Sender<Event>,
) {
    let mut last = since;
    if !replay(&state, &mut last, &tx).await || !follow {
        return;
    }
    stream_live(state, live, last, tx).await;
}

/// Forwards live events with `seq > last`, catching up from the store after lagging.
async fn stream_live(
    state: Arc<AppState>,
    mut live: broadcast::Receiver<Event>,
    mut last: u64,
    tx: mpsc::Sender<Event>,
) {
    loop {
        tokio::select! {
            _ = state.shutdown.cancelled() => return,
            _ = tx.closed() => return,
            received = live.recv() => match received {
                Ok(event) if event.seq > last => {
                    last = event.seq;
                    if tx.send(event).await.is_err() {
                        return;
                    }
                }
                Ok(_) => {}
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    if !replay(&state, &mut last, &tx).await {
                        return;
                    }
                }
                Err(broadcast::error::RecvError::Closed) => return,
            },
        }
    }
}

/// Sends stored events after `*last`. Returns `false` if the client went away.
async fn replay(state: &AppState, last: &mut u64, tx: &mpsc::Sender<Event>) -> bool {
    loop {
        let page = match state.store().events_since(*last, EVENT_PAGE).await {
            Ok(page) => page,
            Err(err) => {
                tracing::error!(error = %err, "cannot read events");
                return false;
            }
        };
        if page.is_empty() {
            return true;
        }
        for event in page {
            *last = event.seq;
            if tx.send(event).await.is_err() {
                return false;
            }
        }
    }
}

async fn list_extensions(
    State(s): State<Arc<AppState>>,
) -> Json<crossagents_api_types::ExtensionsResponse> {
    Json(crossagents_api_types::ExtensionsResponse {
        extensions: s.extensions.list(),
    })
}
async fn extension_logs(
    State(s): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> ApiResult<Json<crossagents_api_types::ExtensionLogsResponse>> {
    Ok(Json(s.runner.logs(&name)?))
}
async fn enable_extension(
    State(s): State<Arc<AppState>>,
    Path(name): Path<String>,
    Json(req): Json<crossagents_api_types::EnableExtensionRequest>,
) -> ApiResult<Json<crossagents_api_types::ExtensionInfo>> {
    let r = s.extensions.clone();
    Ok(Json(
        tokio::task::spawn_blocking(move || r.enable(&name, &req.fingerprint))
            .await
            .map_err(|e| CoreError::Storage(e.to_string()))??,
    ))
}
async fn disable_extension(
    State(s): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> ApiResult<Json<crossagents_api_types::ExtensionInfo>> {
    Ok(Json(s.extensions.disable(&name)?))
}
async fn auto_trust_extension(
    State(s): State<Arc<AppState>>,
    Path(name): Path<String>,
    Json(req): Json<crossagents_api_types::SetExtensionAutoTrustRequest>,
) -> ApiResult<Json<crossagents_api_types::ExtensionInfo>> {
    let r = s.extensions.clone();
    Ok(Json(
        tokio::task::spawn_blocking(move || r.set_auto_trust(&name, req.auto_trust))
            .await
            .map_err(|e| CoreError::Storage(e.to_string()))??,
    ))
}
async fn extension_diff(
    State(s): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> ApiResult<Json<crossagents_api_types::ExtensionDiffResponse>> {
    let r = s.extensions.clone();
    Ok(Json(
        tokio::task::spawn_blocking(move || r.pending_diff(&name))
            .await
            .map_err(|e| CoreError::Storage(e.to_string()))??,
    ))
}

fn call_error(e: crate::extensions::CallError) -> AppError {
    use crate::extensions::CallError as E;
    let (status, code) = match &e {
        E::Unknown(_) => (StatusCode::NOT_FOUND, ErrorCode::NotFound),
        E::NotEnabled(_) => (StatusCode::CONFLICT, ErrorCode::Conflict),
        E::Forbidden(_) => (StatusCode::FORBIDDEN, ErrorCode::Forbidden),
        E::InvalidInput(_) => (StatusCode::BAD_REQUEST, ErrorCode::BadRequest),
        E::Busy(_) => (StatusCode::TOO_MANY_REQUESTS, ErrorCode::Conflict),
        E::Internal(_) => (StatusCode::INTERNAL_SERVER_ERROR, ErrorCode::Internal),
    };
    AppError::new(status, code, e.to_string())
}

/// A person's GUI calls an extension tool. It answers at once with 202; the result is
/// fetched from `GET /v1/extensions/calls/{id}` (docs/EXTENSIONS.md §3).
///
/// The caller is a human, and only a person's credential is one: the policy point refuses an
/// extension's token on this route, and this checks again, because the one thing this route
/// must never do is let an extension call a `human` tool as a person.
async fn call_extension_tool(
    State(s): State<Arc<AppState>>,
    Extension(grant): Extension<crate::access::Grant>,
    Path((name, tool)): Path<(String, String)>,
    body: Option<Json<crossagents_api_types::ExtensionCallRequest>>,
) -> ApiResult<(
    StatusCode,
    Json<crossagents_api_types::ExtensionCallAccepted>,
)> {
    if !grant.is_person() {
        return Err(AppError::new(
            StatusCode::FORBIDDEN,
            ErrorCode::Forbidden,
            "only a person's credential calls an extension tool as a person",
        ));
    }
    let input = body.map(|Json(r)| r.input).unwrap_or_default();
    let accepted = s
        .runner
        .start(crate::extensions::Caller::Human, &name, &tool, input)
        .map_err(call_error)?;
    Ok((StatusCode::ACCEPTED, Json(accepted)))
}

fn no_such_call(id: &str) -> AppError {
    AppError::new(
        StatusCode::NOT_FOUND,
        ErrorCode::NotFound,
        format!("no extension call {id}: it never existed, or it ended more than ten minutes ago"),
    )
}

async fn get_extension_call(
    State(s): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> ApiResult<Json<crossagents_api_types::ExtensionCallResponse>> {
    s.runner.get(&id).map(Json).ok_or_else(|| no_such_call(&id))
}

async fn cancel_extension_call(
    State(s): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> ApiResult<Json<crossagents_api_types::ExtensionCallResponse>> {
    s.runner
        .cancel(&id)
        .await
        .map(Json)
        .ok_or_else(|| no_such_call(&id))
}

async fn list_devices(
    State(state): State<Arc<AppState>>,
) -> ApiResult<Json<crossagents_api_types::ListDevicesResponse>> {
    Ok(Json(crossagents_api_types::ListDevicesResponse {
        devices: state.store().list_devices().await?,
    }))
}
async fn create_device(
    State(state): State<Arc<AppState>>,
    Json(req): Json<crossagents_api_types::CreateDeviceRequest>,
) -> ApiResult<Json<crossagents_api_types::CreateDeviceResponse>> {
    Ok(Json(
        issue_device(
            &state,
            &req.name,
            req.kind.unwrap_or_default(),
            req.level.unwrap_or_default(),
            req.os,
        )
        .await?,
    ))
}

/// Records a new device and returns its token (shown only here). `POST /v1/devices` and a
/// redeemed pairing code (crate::link) both issue through this.
pub(crate) async fn issue_device(
    state: &AppState,
    name: &str,
    kind: crossagents_core::DeviceKind,
    level: crossagents_core::DeviceLevel,
    os: Option<crossagents_core::DeviceOs>,
) -> ApiResult<crossagents_api_types::CreateDeviceResponse> {
    let name = name.trim();
    if !(1..=64).contains(&name.chars().count()) || name.chars().any(char::is_control) {
        return Err(AppError::new(
            StatusCode::BAD_REQUEST,
            ErrorCode::BadRequest,
            "device name must contain 1–64 characters",
        ));
    }
    let device = crossagents_core::Device {
        id: uuid::Uuid::new_v4().to_string(),
        name: name.to_owned(),
        kind,
        level,
        created_at: Utc::now(),
        last_seen_at: None,
        revoked_at: None,
        os,
    };
    let token = format!(
        "cad_{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    state
        .store()
        .insert_device(&device, &crate::devices::hash(&token))
        .await?;
    tracing::info!(device = %device.name, level = ?device.level, kind = ?device.kind, "device created");
    if let Err(error) = state
        .bus
        .publish(EventKind::DeviceCreated {
            device: device.clone(),
        })
        .await
    {
        tracing::error!(device = %device.name, %error, "failed to publish device created event");
    }
    Ok(crossagents_api_types::CreateDeviceResponse { device, token })
}

/// Where the hub listens: the entrance pipes streams there.
fn hub_addr(state: &AppState) -> ApiResult<std::net::SocketAddr> {
    state
        .url
        .trim_start_matches("http://")
        .parse()
        .map_err(|_| {
            AppError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                ErrorCode::Internal,
                "the hub's own address is unknown",
            )
        })
}

async fn link_status(
    State(state): State<Arc<AppState>>,
) -> Json<crossagents_api_types::LinkStatus> {
    Json(state.link.status().await)
}

async fn set_link(
    State(state): State<Arc<AppState>>,
    Json(req): Json<crossagents_api_types::SetLinkRequest>,
) -> ApiResult<Json<crossagents_api_types::LinkStatus>> {
    let addr = hub_addr(&state)?;
    let status = state
        .link
        .set(&state, addr, req.enabled, req.relay)
        .await
        .map_err(|err| {
            AppError::new(
                StatusCode::BAD_REQUEST,
                ErrorCode::BadRequest,
                format!("{err:#}"),
            )
        })?;
    tracing::info!(enabled = req.enabled, "link: entrance switched");
    Ok(Json(status))
}

async fn create_link_invite(
    State(state): State<Arc<AppState>>,
    body: Option<Json<crossagents_api_types::CreateLinkInviteRequest>>,
) -> ApiResult<Json<crossagents_api_types::LinkInvite>> {
    let level = body
        .and_then(|Json(req)| req.level)
        .unwrap_or(crossagents_core::DeviceLevel::Write);
    let invite = state
        .link
        .invite(hostname(), level)
        .await
        .map_err(|err| {
            AppError::new(
                StatusCode::CONFLICT,
                ErrorCode::Conflict,
                format!("{err:#}"),
            )
        })?;
    tracing::info!(expires = %invite.expires_at, level = ?level, "link: pairing code made");
    Ok(Json(invite))
}

async fn set_device_level(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(req): Json<crossagents_api_types::SetDeviceLevelRequest>,
) -> ApiResult<Json<crossagents_core::Device>> {
    let device = state
        .devices
        .set_level(state.store().as_ref(), &id, req.level)
        .await?;
    if req.level < crossagents_core::DeviceLevel::Admin {
        let terminals = state.terminals.clone();
        let device_id = id.clone();
        tokio::task::spawn_blocking(move || terminals.close_device(&device_id))
            .await
            .map_err(|e| CoreError::Agent(format!("terminal task failed: {e}")))?;
    }
    tracing::info!(
        device = %device.name,
        level = ?device.level,
        kind = ?device.kind,
        "device level updated"
    );
    if let Err(error) = state
        .bus
        .publish(EventKind::DeviceUpdated {
            device: device.clone(),
        })
        .await
    {
        tracing::error!(device = %device.name, %error, "failed to publish device updated event");
    }
    Ok(Json(device))
}
async fn revoke_device(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> ApiResult<Json<crossagents_core::Device>> {
    let (device, newly_revoked) = state.devices.revoke(state.store().as_ref(), &id).await?;
    state.remote_nodes.forget_device(&id).await;
    let terminals = state.terminals.clone();
    tokio::task::spawn_blocking(move || terminals.close_device(&id))
        .await
        .map_err(|e| CoreError::Agent(format!("terminal task failed: {e}")))?;
    tracing::info!(device = %device.name, level = ?device.level, kind = ?device.kind, "device revoked");
    if newly_revoked
        && let Err(error) = state
            .bus
            .publish(EventKind::DeviceRevoked {
                device: device.clone(),
            })
            .await
    {
        tracing::error!(device = %device.name, %error, "failed to publish device revoked event");
    }
    Ok(Json(device))
}

#[cfg(test)]
mod candidate_policy_tests {
    use chrono::Utc;
    use crossagents_core::{
        Agent, AgentId, AgentStatus, ApprovalPolicy, Role, Run, RunConfig, RunId, RunPolicy,
        RunStatus,
    };

    #[tokio::test]
    async fn conflicting_plans_without_run_query_return_candidates() {
        let home = tempfile::tempdir().unwrap();
        let repo = home.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        let hub = crate::start(crate::HubConfig::new(crate::Paths::new(home.path()), 0))
            .await
            .unwrap();
        let now = Utc::now();
        let agent = Agent {
            node: None,
            id: AgentId::new(),
            name: "Cursor".into(),
            name_source: Default::default(),
            plugin: "cursor".into(),
            driver: None,
            model: None,
            role: Role::Worker,
            home: repo.clone(),
            cwd: repo.clone(),
            config: serde_json::json!({}),
            status: AgentStatus::Stopped,
            created_at: now,
            profile: Default::default(),
            topic: None,
            archived_at: None,
        };
        hub.bus.store().insert_agent(&agent).await.unwrap();
        let mut run = Run {
            origin_chat_id: None,
            work_id: None,
            node: None,
            worktrees_root: None,
            continuation: None,
            id: RunId::new(),
            title: "plan".into(),
            request: "work".into(),
            planner: agent.id,
            status: RunStatus::AwaitingApproval,
            config: RunConfig {
                worker: agent.id,
                escalate: None,
                reviewer: None,
                auto_approve: false,
                max_parallel: 1,
                max_attempts: 1,
                team: vec![agent.id],
                policy: RunPolicy::default(),
            },
            repo: repo.clone(),
            base_branch: "main".into(),
            branch: "run/test".into(),
            in_place: false,
            mode: None,
            note: None,
            plan: Vec::new(),
            lead_note: None,
            landed: None,
            summary: None,
            checks: Vec::new(),
            checks_state: None,
            checks_snapshot: None,
            created_at: now,
            updated_at: now,
        };
        hub.bus.store().insert_run(&run).await.unwrap();
        let guard_run = run.id;
        run.id = RunId::new();
        run.config.policy.approvals = ApprovalPolicy::Off;
        hub.bus.store().insert_run(&run).await.unwrap();

        let mut url =
            reqwest::Url::parse(&format!("http://{}/v1/session-candidates", hub.addr)).unwrap();
        url.query_pairs_mut()
            .append_pair("repo", repo.to_str().unwrap());
        let response = reqwest::Client::new()
            .get(url)
            .bearer_auth(&hub.token)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let body: serde_json::Value = response.json().await.unwrap();
        assert!(body.get("error").is_none(), "{body}");
        let candidates = body["sessions"].as_array().unwrap();
        assert_eq!(candidates.len(), 1);
        assert!(candidates[0].get("unusable").is_none());
        let client = reqwest::Client::new();
        let settings = format!("http://{}/v1/agents/{}/settings", hub.addr, agent.id);
        if cfg!(windows) {
            let refused = client
                .post(&settings)
                .bearer_auth(&hub.token)
                .json(&serde_json::json!({"permission":"guard"}))
                .send()
                .await
                .unwrap();
            assert_eq!(refused.status(), reqwest::StatusCode::BAD_REQUEST);
            let expected_reason = crossagents_plugins::builtin::config("cursor")
                .and_then(|c| c.bypass_only_reason_for(crossagents_core::DeviceOs::Windows))
                .expect("cursor defines a Windows bypass-only reason");
            assert!(refused.text().await.unwrap().contains(expected_reason));
        }
        let set = client
            .post(&settings)
            .bearer_auth(&hub.token)
            .json(&serde_json::json!({"permission":"bypass"}))
            .send()
            .await
            .unwrap();
        assert!(set.status().is_success());
        let mut url =
            reqwest::Url::parse(&format!("http://{}/v1/session-candidates", hub.addr)).unwrap();
        url.query_pairs_mut()
            .append_pair("repo", repo.to_str().unwrap())
            .append_pair("run", &guard_run.to_string());
        let body: serde_json::Value = client
            .get(url)
            .bearer_auth(&hub.token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(body["sessions"][0]["unguarded"], true);
        assert!(body["sessions"][0].get("unusable").is_none());
        let body: serde_json::Value = client
            .get(format!("http://{}/v1/agents?run={guard_run}", hub.addr))
            .bearer_auth(&hub.token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(body["agents"][0]["unguarded"], true);
        hub.shutdown();
        hub.wait().await.unwrap();
    }
}
