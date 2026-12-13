//! CrossAgents core: domain model, events and the traits every other crate builds on.
//!
//! This crate has no dependency on any other CrossAgents crate.

pub mod account;
pub mod attachment;
pub mod bus;
pub mod claim;
pub mod cli;
pub mod council;
pub mod device;
pub mod driver;
pub use device::{Device, DeviceKind, DeviceLevel, DeviceOs};
pub mod error;
pub mod event;
pub mod exec;
pub mod expertise;
pub mod handoff;
pub mod human;
pub mod ids;
pub mod job;
pub mod lesson;
pub mod model;
pub mod names;
pub mod note;
pub mod notify;
pub mod policy;
pub mod process;
pub mod state;
pub mod store;
pub mod tool;

pub use account::{
    Account, AccountCreateInput, AccountImportSource, AccountProvider, AccountProviderMeta,
    AccountStatus, CodebuddySite, Credits, DataSource, EGRESS_ENV, EgressPolicy, EgressRecord,
    LimitGroup, LoginCommand, ModelInfo, QuotaPolicy, RateWindow, RequestUsage, ResetCredit,
    SessionUsage, SiteOption, TokenTotals, mask_email,
};
pub use attachment::{Attachment, AttachmentKind, AttachmentSupport, Prompt};
pub use bus::EventBus;
pub use bus::{ViewerGuard, Viewers};
pub use claim::{AgentClaim, AgentNow, ClaimRole, NowKind, SessionOf};
pub use cli::{CliSource, CliStatus, Located};
pub use council::{
    CouncilMemberResponse, CouncilMemberSpec, CouncilMode, CouncilRecord, CouncilStatus,
};
pub use driver::{
    AgentCommand, AgentCommandKind, Capabilities, ContextPart, Driver, DriverKind, DriverSession,
    ExitCause, FileChange, McpServerSpec, NativeRulesConfig, OutputStream, PermissionDecision,
    PermissionHandler, PermissionPolicy, PermissionRequest, RateLimits, ReasoningMode,
    SessionEvent, SessionEventKind, SessionSpec, SettingSourcePreset, SettingsControlMeta,
    StopReason, TerminalResumeSpec, TokenUsage, ToolDetail, ToolStatus, TurnOutcome, VendorRegion,
};
pub use error::CoreError;
pub use event::{
    AccountCandidate, BrowserAgent, CarriedNotice, DeliveryState, DeliveryStatus, DiffSource,
    EVENT_SCHEMA_VERSION, Envelope, Event, EventKind, EventSink, MessageSource, QueuedReason,
    RoundNotice, RoundSource, SessionRef,
};
pub use expertise::{
    Candidate, CandidateOrigin, CandidateStatus, EntryKind, EntryStats, EntryStatus, Example,
    ExpertiseEntry, OwnerKind, PERSON_OWNER_ID, SourceRef, UsageOutcome, UsageRecord, UsageSource,
    estimate_tokens,
};
pub use handoff::{Handoff, HandoffKind, HandoffOutcome};
pub use human::{HumanAction, HumanItem, HumanItemKind, HumanItemStatus};
pub use ids::{AgentId, HandoffId, MessageId, RunId, SessionId, TaskId, WorkId};
pub use job::{SessionJob, SessionJobStatus};
pub use lesson::{
    Evidence, ISSUE_PREFIX, IssueRef, Lesson, LessonOutcome, LessonStatus, Project, ProjectPath,
    RelatedLesson, Triage, TriageRecord, TriageStep,
};
pub use model::{
    Agent, AgentProfile, AgentStatus, CONTEXT_LOST, CheckResult, ChecksState, ContinuationState,
    FindingAnswer, FindingStatus, Health, HistoryTask, LandMode, Landing, LeadPlace, NameSource,
    PlannedTask, Retention, Role, Run, RunConfig, RunHistory, RunMode, RunRecord, RunStatus, Scope,
    Task, TaskReport, TaskRun, TaskRunOutcome, TaskSpec, Work, WorkspaceOwner, WorkspaceVcs,
    validate_agent_name, validate_slug,
};
pub use note::{EXTERNAL_PLUGIN, Note, NoteScope};
pub use notify::{NoticeClass, PendingNotice, Reminder, Watch, WatchOn, WatchTarget};
pub use policy::{
    ApprovalPolicy, AskPolicy, Budget, ContinuationPolicy, DEFAULT_REWORK_NEW_SESSION_TOKENS,
    LandPolicy, LeadPhase, LeadPhaseModels, PlanApproval, RunPolicy, TaskBudget,
};
pub use state::TaskStatus;
pub use store::{AgentKey, DeliveryStore, SessionSearchHit, SessionSearchQuery, Store};
pub use tool::ToolInfo;
