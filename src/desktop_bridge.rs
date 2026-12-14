//! Owner-local entry point into the desktop's one provider engine.
use crate::{chat_control, claude_store, cloud_inventory};
use crate::engine::{
    ATTACHMENT_LIMIT, Action, ChatSafety, ChatPermissionsResult, DispatchError, Followup, INPUT_LIMIT, Inventory, NativeDecision, NativeGoal, SHELL_LIMIT,
    NativeGoalChange, NativeHistoryPage, NativeModel, NativeModelCatalog, NativeSendError, NativeVendor, QueueChange,
    NativeView, OwnerAccountChange, OwnerAccountView, OwnerThreadChangeResult, ProjectCodexEdit, ProjectCodexResult, Prompt, SkillConsentReview, SkillReference, ThreadChange, ThreadPage, ThreadQuery, TurnOptions,
};
use crate::engine::{AppInventoryQuery, AppInventoryResult, AppInventoryScope, McpLoginCommand, McpLoginResult, McpLoginScope, PluginCommand, PluginResult};
use crate::handoff::ReviewedContext;
use crate::{managed_file_edits, managed_jobs};
use crate::git_view::{self, ReviewQuery, ReviewSnapshot};
use crate::owner_terminal::{self, Terminal};
use crate::projects::is_saved_project;
use crate::quota::OwnerQuota;
use crate::schedules::RunKey;
use crate::schedules::management;
use crate::workspace_file::{self, FileReference, WorkspacePreview};
use crate::engine::{NativeSkillAnswer, NativeSkillDraft, NativeSkillReview, SKILL_REVIEW_LIMIT};
use crate::engine::{ManagedSkillsResult, OwnerSkillsCommand};
use crate::skill_library::OWNER_PACKAGE_FRAME;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::fs;
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

pub(crate) const VERSION: u8 = 1;
// Reviewed continuations carry two bounded strings. JSON escaping can use
// six wire bytes per input byte.
const MAX_FRAME: u64 = (INPUT_LIMIT * 12 + 64 * 1024) as u64;
const MAX_CONNECTIONS: usize = 8;
const RECEIPT_LIMIT: usize = 1024;
const IO_TIMEOUT: Duration = Duration::from_secs(3);
const ENGINE_TIMEOUT: Duration = Duration::from_secs(2);
const MODEL_TIMEOUT: Duration = Duration::from_secs(6);
const HISTORY_TIMEOUT: Duration = Duration::from_secs(8);
const CODEX_RELEASE_TIMEOUT: Duration = Duration::from_secs(30);
const GIT_REVIEW_TIMEOUT: Duration = Duration::from_secs(55);
const MCP_LOGIN_TIMEOUT: Duration = Duration::from_secs(18);
const CODEX_SKILLS_TIMEOUT: Duration = Duration::from_secs(32);
const NATIVE_SKILL_REVIEW_TIMEOUT: Duration = Duration::from_secs(9);
const APP_INVENTORY_TIMEOUT: Duration = Duration::from_secs(58);
const APP_ACTIVATION_TIMEOUT: Duration = Duration::from_secs(70);
const PLUGIN_TIMEOUT: Duration = Duration::from_secs(42);
const PROJECT_PLUGINS_TIMEOUT: Duration = Duration::from_secs(88);
const POLL_DELAY: Duration = Duration::from_millis(20);

#[path = "desktop_chat_import.rs"]
pub mod chat_import;
#[path = "desktop_workspace_transfer.rs"]
pub mod workspace_transfer;
#[path = "desktop_attachment.rs"]
pub mod attachment;

#[path = "desktop_chat_handoff.rs"]
pub mod chat_handoff;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub version: u8,
    pub operation: Operation,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Operation {
    Hello,
    FromFrontend { key: chat_control::Key, command: Box<Operation> },
    WithChatSafety { safety: ChatSafety, command: Box<Operation> },
    WithClaudeAccess { access: crate::claude_access::Access, command: Box<Operation> },
    ChatControl { engine: String, workspace: PathBuf, thread: String, name: String, change: chat_control::Change },
    CheckChatControl { engine: String, workspace: PathBuf, thread: String },
    DraftFollowUp { engine: String, workspace: PathBuf, thread: String, excerpt: String },
    SkillConsent { engine: String, workspace: PathBuf, references: Vec<SkillReference> },
    ReviewNativeSkills { engine: String, viewer: String, draft: NativeSkillDraft },
    SubmitReviewedNativeSkills {
        engine: String, viewer: String, draft: NativeSkillDraft, token: String,
        request_id: String, answers: Vec<NativeSkillAnswer>,
    },
    ReleaseCodexWriter { thread: String, workspace: PathBuf, holder: u32 },
    OwnerHello { workspace: PathBuf },
    ReadWorkspaceFile { engine: String, workspace: PathBuf, reference: FileReference },
    GitStatus { engine: String, workspace: PathBuf },
    GitReview { engine: String, query: ReviewQuery },
    ApplyReviewedGit { engine: String, query: ReviewQuery },
    ManagedJob { engine: String, workspace: PathBuf, key: String, job: managed_jobs::Request },
    ManagedEdit { engine: String, workspace: PathBuf, key: String, edit: managed_file_edits::Request },
    CloudInventory { engine: String, workspace: PathBuf },
    WorkspaceTransfer { engine: String, workspace: PathBuf, transfer: workspace_transfer::Request },
    Attachment { engine: String, workspace: PathBuf, transfer: attachment::Transfer },
    ShareProfile { engine: String, workspace: PathBuf, bytes: u64 },
    ExportSharedProfile { engine: String, workspace: PathBuf, include_project: bool },
    StageCodexChat { engine: String, workspace: PathBuf, manifest: chat_import::Import, #[serde(default, skip_serializing_if = "Option::is_none")] source: Option<chat_import::SourceBinding> },
    DiscardCodexChatStage { engine: String, workspace: PathBuf, stage: String },
    ConfirmCodexChatStage { engine: String, workspace: PathBuf, stage: String },
    ExportCodexChat { engine: String, workspace: PathBuf, thread: String },
    CheckCodexChatSource { engine: String, workspace: PathBuf, thread: String },
    CodexChatDestinationProvider { engine: String, workspace: PathBuf },
    CodexChatReleaseKey { engine: String, workspace: PathBuf },
    ClaudeChatReleaseKey { engine: String, workspace: PathBuf },
    CodexChatReturnKey { engine: String, workspace: PathBuf },
    CodexChatReleaseProof { engine: String, workspace: PathBuf, transfer: crate::codex_handoff_store::Transfer },
    PublishCodexChat { engine: String, workspace: PathBuf, stage: String, proof: crate::codex_handoff_store::ReleaseProof },
    OpenTransferredCodexChat { engine: String, workspace: PathBuf, chat: chat_handoff::OpenChat },
    CodexChatReleaseStatus { engine: String, workspace: PathBuf, transfer: crate::codex_handoff_store::Transfer },
    CommitCodexChatRelease { engine: String, workspace: PathBuf, transfer: crate::codex_handoff_store::Transfer },
    OpenTerminal { engine: String, workspace: PathBuf, rows: u16, cols: u16 },
    Submit {
        engine: String,
        submission: Submission,
    },
    SubmitPrompt {
        engine: String,
        submission: Submission,
        attachments: Vec<PathBuf>,
    },
    Catalog { engine: String, query: ThreadQuery },
    CatalogRevision { engine: String, workspace: PathBuf },
    OwnerSidebar { engine: String, workspace: PathBuf },
    ChangeThread {
        engine: String,
        request_id: String,
        thread: String,
        workspace: PathBuf,
        change: ThreadChange,
    },
    Receipt {
        engine: String,
        request_id: String,
    },
    Inspect {
        engine: String,
        thread: String,
        workspace: PathBuf,
    },
    History {
        engine: String,
        thread: String,
        workspace: PathBuf,
        cursor: Option<String>,
    },
    QuoteChat {
        engine: String,
        thread: String,
        workspace: PathBuf,
    },
    FindSubagent { engine: String, query: crate::engine::SubagentQuery },
    OwnerAutoCompaction {
        engine: String,
        workspace: PathBuf,
        update: Option<crate::engine::AutoCompactionUpdate>,
    },
    CompactionThreshold {
        engine: String,
        workspace: PathBuf,
    },
    EffectiveSettings {
        engine: String,
        workspace: PathBuf,
    },
    ManagedPolicy {
        engine: String,
        workspace: PathBuf,
    },
    McpServers {
        engine: String,
        workspace: PathBuf,
        thread: Option<String>,
    },
    McpLogin { engine: String, scope: McpLoginScope, command: McpLoginCommand },
    CodexSkills { engine: String, workspace: PathBuf, command: OwnerSkillsCommand },
    AppInventory { engine: String, scope: AppInventoryScope, query: AppInventoryQuery },
    Plugins { engine: String, workspace: PathBuf, command: PluginCommand },
    WorkspacePlugins { engine: String, workspace: PathBuf },
    ChatPermissions {
        engine: String,
        workspace: PathBuf,
        thread: String,
        profile: Option<String>,
    },
    /// YOLO and guard settings from the client controlling `thread`.
    ChatSafety {
        engine: String,
        workspace: PathBuf,
        thread: String,
        auto_approve: bool,
        guard: bool,
    },
    SetTurnSafety {
        engine: String,
        workspace: PathBuf,
        thread: String,
        turn_id: String,
        safety: ChatSafety,
    },
    ProjectCodexSettings {
        engine: String,
        workspace: PathBuf,
        edit: Option<ProjectCodexEdit>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        include_mcp: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        include_mcp_setup: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        include_plugins: bool,
    },
    OwnerQuota {
        engine: String,
        workspace: PathBuf,
        refresh: bool,
    },
    OwnerAccounts {
        engine: String,
        workspace: PathBuf,
        codex_request: Option<String>,
        claude_request: Option<String>,
    },
    ChangeOwnerAccount {
        engine: String,
        workspace: PathBuf,
        request_id: String,
        change: OwnerAccountChange,
    },
    Compact {
        engine: String,
        request_id: String,
        thread: String,
        workspace: PathBuf,
    },
    Goal {
        engine: String,
        thread: String,
        workspace: PathBuf,
        change: Option<NativeGoalChange>,
    },
    CreateGoalChat {
        engine: String,
        request_id: String,
        workspace: PathBuf,
        objective: String,
        budget: Option<i64>,
        model: Option<String>,
    },
    Models {
        engine: String,
        thread: String,
        workspace: PathBuf,
    },
    ModelsForProvider {
        engine: String,
        workspace: PathBuf,
        vendor: NativeVendor,
    },
    LocalOllamaModels {
        engine: String,
        workspace: PathBuf,
    },
    Create {
        engine: String,
        request_id: String,
        workspace: PathBuf,
        vendor: NativeVendor,
    },
    CreateLocalOllama {
        engine: String,
        request_id: String,
        workspace: PathBuf,
        model: String,
    },
    ContinueLocalWithHosted {
        engine: String,
        request_id: String,
        review: ReviewedContext,
        text: String,
        attachments: Vec<PathBuf>,
        effort: Option<String>,
        service_tier: Option<String>,
    },
    ContinueWithLocalOllama {
        engine: String,
        request_id: String,
        review: ReviewedContext,
        text: String,
        attachments: Vec<PathBuf>,
    },
    ContinueWithHostedProvider {
        engine: String,
        request_id: String,
        review: ReviewedContext,
        text: String,
        attachments: Vec<PathBuf>,
        effort: Option<String>,
        service_tier: Option<String>,
    },
    Followup {
        engine: String,
        request_id: String,
        thread: String,
        workspace: PathBuf,
        turn_id: String,
        text: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<PathBuf>,
        mode: Followup,
    },
    ChangeQueue {
        engine: String,
        request_id: String,
        thread: String,
        workspace: PathBuf,
        item: String,
        change: QueueChange,
    },
    Stop {
        engine: String,
        request_id: String,
        thread: String,
        workspace: PathBuf,
        turn_id: String,
    },
    StopSchedule {
        engine: String,
        schedule: String,
        due: i64,
    },
    Automation {
        engine: String,
        request: management::Request,
    },
    AgentWakeup {
        capability: String,
        wakeup: management::AgentWakeup,
    },
    AgentMonitorWakeup {
        capability: String,
        wakeup: management::AgentMonitorWakeup,
    },
    Resolve {
        engine: String,
        thread: String,
        workspace: PathBuf,
        request: u64,
        decision: NativeDecision,
    },
}

impl Operation {
    pub(crate) fn communication_context(&self) -> crate::communication_log::Context {
        let (operation, id) = match self {
            Self::FromFrontend { command, .. } | Self::WithClaudeAccess { command, .. }
            | Self::WithChatSafety { command, .. } => return command.communication_context(),
            Self::Hello | Self::OwnerHello { .. } => ("owner_hello", None),
            Self::Inspect { .. } => ("inspect", None),
            Self::History { .. } => ("history", None),
            Self::Catalog { .. } => ("catalog", None),
            Self::CatalogRevision { .. } | Self::OwnerSidebar { .. } => ("owner_sidebar", None),
            Self::Submit { submission, .. } | Self::SubmitPrompt { submission, .. } => ("submit", Some(&submission.request_id)),
            Self::SubmitReviewedNativeSkills { request_id, .. } => ("submit", Some(request_id)),
            Self::Create { request_id, .. } | Self::CreateLocalOllama { request_id, .. }
            | Self::CreateGoalChat { request_id, .. } => ("create_chat", Some(request_id)),
            Self::Followup { request_id, .. } => ("followup", Some(request_id)),
            Self::Compact { request_id, .. } => ("compact", Some(request_id)),
            Self::ChangeQueue { request_id, .. } => ("change_queue", Some(request_id)),
            Self::ChangeThread { request_id, .. } => ("change_thread", Some(request_id)),
            Self::Stop { request_id, .. } => ("stop", Some(request_id)),
            Self::Resolve { .. } => ("resolve", None),
            Self::Receipt { request_id, .. } => ("receipt", Some(request_id)),
            Self::ChatControl { .. } | Self::CheckChatControl { .. } | Self::ChatSafety { .. } => ("chat_control", None),
            Self::OpenTerminal { .. } => ("open_terminal", None),
            _ => ("owner_request", None),
        };
        crate::communication_log::Context::new(operation, id.map(String::as_str))
    }

    pub(crate) fn claude_submission_engine(&self) -> Option<&str> {
        let (engine, thread) = match self {
            Self::WithChatSafety { command, .. } => return command.claude_submission_engine(),
            Self::Submit { engine, submission } | Self::SubmitPrompt { engine, submission, .. } =>
                (engine, &submission.thread),
            Self::SubmitReviewedNativeSkills { engine, draft, .. } => (engine, &draft.thread),
            Self::Followup { engine, thread, .. } | Self::ChangeQueue { engine, thread, change: QueueChange::Run, .. } => (engine, thread),
            Self::ContinueWithHostedProvider { engine, review, .. }
                if review.model.starts_with(crate::engine::CLAUDE_MODEL_PREFIX)
                    && review.switches_hosted_providers() => return Some(engine),
            _ => return None,
        };
        claude_store::is_thread(thread).then_some(engine)
    }

    pub(crate) fn controlled_chat(&self) -> Option<(&Path, &str)> {
        let (workspace, thread) = match self {
            Self::WithChatSafety { command, .. } => return command.controlled_chat(),
            Self::Submit { submission, .. } | Self::SubmitPrompt { submission, .. } =>
                (&submission.workspace, &submission.thread),
            Self::ReviewNativeSkills { draft, .. } | Self::SubmitReviewedNativeSkills { draft, .. } =>
                (&draft.workspace, &draft.thread),
            Self::CommitCodexChatRelease { workspace, transfer, .. } => (workspace, &transfer.thread),
            Self::ContinueLocalWithHosted { review, .. } | Self::ContinueWithLocalOllama { review, .. }
            | Self::ContinueWithHostedProvider { review, .. } => (&review.workspace, &review.source),
            Self::DraftFollowUp { workspace, thread, .. } | Self::ChangeThread { workspace, thread, .. }
            | Self::Compact { workspace, thread, .. } | Self::Followup { workspace, thread, .. }
            | Self::ChangeQueue { workspace, thread, .. } | Self::Stop { workspace, thread, .. }
            | Self::Resolve { workspace, thread, .. } | Self::Goal { workspace, thread, change: Some(_), .. }
            | Self::CheckChatControl { workspace, thread, .. }
            | Self::ChatSafety { workspace, thread, .. } | Self::SetTurnSafety { workspace, thread, .. }
            | Self::ChatPermissions { workspace, thread, profile: Some(_), .. } => (workspace, thread),
            _ => return None,
        };
        Some((workspace, thread))
    }

    fn carries_skill_package(&self) -> bool {
        match self {
            Self::FromFrontend { command, .. } => matches!(**command, Self::CodexSkills { command: OwnerSkillsCommand::AddPackage { .. }, .. }),
            _ => matches!(self, Self::CodexSkills { command: OwnerSkillsCommand::AddPackage { .. }, .. }),
        }
    }

    fn workspace(&self) -> Option<&Path> {
        match self {
            Self::Submit { submission, .. } | Self::SubmitPrompt { submission, .. } => Some(&submission.workspace),
            Self::ReviewNativeSkills { draft, .. } | Self::SubmitReviewedNativeSkills { draft, .. } => Some(&draft.workspace),
            Self::Catalog { query, .. } => Some(&query.workspace),
            Self::GitReview { query, .. } | Self::ApplyReviewedGit { query, .. } => Some(&query.workspace),
            Self::ContinueLocalWithHosted { review, .. }
            | Self::ContinueWithLocalOllama { review, .. }
            | Self::ContinueWithHostedProvider { review, .. } => Some(&review.workspace),
            Self::FindSubagent { query, .. } => Some(&query.workspace),
            Self::OwnerHello { workspace } => Some(workspace),
            Self::McpLogin { scope, .. } => Some(&scope.workspace),
            Self::AppInventory { scope, .. } => Some(&scope.workspace),
            Self::Inspect { workspace, .. }
            | Self::GitStatus { workspace, .. }
            | Self::ReadWorkspaceFile { workspace, .. }
            | Self::OpenTerminal { workspace, .. }
            | Self::ManagedJob { workspace, .. }
            | Self::ManagedEdit { workspace, .. }
            | Self::CloudInventory { workspace, .. }
            | Self::DraftFollowUp { workspace, .. }
            | Self::WorkspaceTransfer { workspace, .. }
            | Self::Attachment { workspace, .. }
            | Self::ShareProfile { workspace, .. }
            | Self::ExportSharedProfile { workspace, .. }
            | Self::StageCodexChat { workspace, .. }
            | Self::DiscardCodexChatStage { workspace, .. }
            | Self::ConfirmCodexChatStage { workspace, .. }
            | Self::ExportCodexChat { workspace, .. }
            | Self::CheckCodexChatSource { workspace, .. }
            | Self::CodexChatDestinationProvider { workspace, .. }
            | Self::CodexChatReleaseKey { workspace, .. }
            | Self::ClaudeChatReleaseKey { workspace, .. }
            | Self::CodexChatReturnKey { workspace, .. }
            | Self::CodexChatReleaseProof { workspace, .. }
            | Self::PublishCodexChat { workspace, .. }
            | Self::OpenTransferredCodexChat { workspace, .. }
            | Self::CodexChatReleaseStatus { workspace, .. }
            | Self::CommitCodexChatRelease { workspace, .. }
            | Self::SkillConsent { workspace, .. }
            | Self::ReleaseCodexWriter { workspace, .. }
            | Self::CatalogRevision { workspace, .. }
            | Self::OwnerSidebar { workspace, .. }
            | Self::ChangeThread { workspace, .. }
            | Self::History { workspace, .. }
            | Self::QuoteChat { workspace, .. }
            | Self::OwnerAutoCompaction { workspace, .. }
            | Self::CompactionThreshold { workspace, .. }
            | Self::EffectiveSettings { workspace, .. }
            | Self::ManagedPolicy { workspace, .. }
            | Self::McpServers { workspace, .. }
            | Self::CodexSkills { workspace, .. }
            | Self::Plugins { workspace, .. }
            | Self::WorkspacePlugins { workspace, .. }
            | Self::ChatPermissions { workspace, .. }
            | Self::ChatSafety { workspace, .. } | Self::SetTurnSafety { workspace, .. }
            | Self::ProjectCodexSettings { workspace, .. }
            | Self::OwnerQuota { workspace, .. }
            | Self::OwnerAccounts { workspace, .. }
            | Self::ChangeOwnerAccount { workspace, .. }
            | Self::Compact { workspace, .. }
            | Self::Goal { workspace, .. }
            | Self::CreateGoalChat { workspace, .. }
            | Self::Models { workspace, .. }
            | Self::ModelsForProvider { workspace, .. }
            | Self::LocalOllamaModels { workspace, .. }
            | Self::Create { workspace, .. }
            | Self::CreateLocalOllama { workspace, .. }
            | Self::Followup { workspace, .. }
            | Self::ChangeQueue { workspace, .. }
            | Self::Stop { workspace, .. }
            | Self::Resolve { workspace, .. } => Some(workspace),
            Self::Automation { request, .. } => Some(&request.workspace),
            Self::FromFrontend { command, .. } | Self::WithClaudeAccess { command, .. }
            | Self::WithChatSafety { command, .. } => command.workspace(),
            Self::ChatControl { workspace, .. } | Self::CheckChatControl { workspace, .. } => Some(workspace),
            Self::Hello | Self::Receipt { .. } | Self::StopSchedule { .. }
            | Self::AgentWakeup { .. } | Self::AgentMonitorWakeup { .. } => None,
        }
    }
}

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Submission {
    pub request_id: String,
    pub workspace: PathBuf,
    pub thread: String,
    pub text: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_tier: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Reply {
    ChatControl { status: chat_control::Status },
    ChatControlDenied,
    ChatSafetyUnsupported,
    FollowUpDraft { text: String },
    LocalOllamaCatalog {
        models: Vec<NativeModel>,
        hosted: Option<crate::handoff::HostedCodexProvider>,
    },
    Hello { engine: String },
    InspectionOwner { engine: String },
    InspectionOnly,
    ManagedJob { result: Result<managed_jobs::Response, String> },
    ManagedJobDenied,
    ManagedEdit { result: Result<managed_file_edits::Response, String> },
    CloudInventory { result: Result<cloud_inventory::Inventory, String> },
    Pending,
    Accepted,
    Created { thread: String },
    GoalChatCreated { thread: String, goal: NativeGoal },
    InvalidRequest,
    WrongWorkspace,
    WrongProvider,
    Busy,
    Unavailable,
    RequestFailed { message: String },
    OwnerLinkFailed { message: String },
    EngineChanged,
    UnknownRequest,
    SkillReviewExpired,
    NativeView { view: NativeView },
    History { page: NativeHistoryPage },
    WorkspaceFile { result: Result<WorkspacePreview, String> },
    GitStatus { result: Result<String, String> },
    GitReview { result: Result<ReviewSnapshot, String> },
    TransferPreview { preview: git_view::workspace_transfer::Preview, id: Option<String>, bytes: u64 },
    TransferDestination { path: PathBuf, occupied: bool },
    TransferPublished { path: PathBuf },
    TransferOwner { path: PathBuf, socket: PathBuf },
    TransferFailed { message: String },
    AttachmentStored { path: PathBuf },
    AttachmentDownload { bytes: u64 },
    SharedProfile { report: crate::profile_sync::Report },
    SharedProfileBytes { bytes: u64 },
    ChatStaged { id: String },
    ChatExport { manifest: chat_import::Import },
    CodexChatDestinationProvider { provider: String },
    CodexChatReleaseKey { key: [u8; 32] },
    CodexChatReleaseProof { proof: crate::codex_handoff_store::ReleaseProof },
    ChatPublished { thread: String },
    CodexChatReleased { receipt: crate::codex_handoff_store::ReleaseReceipt },
    TerminalFailed { message: String },
    SkillConsent { result: Result<SkillConsentReview, String> },
    NativeSkillReview { review: Option<NativeSkillReview> },
    ChatQuote { title: String, excerpt: String },
    Subagent { navigation: crate::engine::SubagentNavigation },
    OwnerAutoCompaction { percent: u8 },
    CompactionThreshold { tokens: Option<i64> },
    EffectiveSettings { text: String },
    ManagedPolicy { text: String },
    McpServers { text: String },
    McpLogin { result: McpLoginResult },
    CodexSkills { result: ManagedSkillsResult },
    AppInventory { result: AppInventoryResult },
    Plugins { result: PluginResult },
    WorkspacePlugins { text: String },
    ChatPermissions { result: ChatPermissionsResult },
    ProjectCodexSettings { result: ProjectCodexResult },
    OwnerQuota { snapshot: OwnerQuota },
    OwnerAccounts { view: OwnerAccountView },
    Catalog { page: ThreadPage },
    CatalogRevision { revision: u64 },
    OwnerSidebar { revision: u64, running: Vec<String> },
    ThreadChangeRejected { message: String },
    Goal { goal: Option<NativeGoal> },
    Models {
        models: Vec<NativeModel>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        incomplete: bool,
    },
    Automation { result: management::Reply },
}

type Submit = dyn Fn(Action) -> Result<(), DispatchError> + Send + Sync;
type Automations = dyn Fn(management::Request) -> management::Reply + Send + Sync;
type Response<T> = mpsc::Receiver<Result<T, NativeSendError>>;

pub struct DesktopBridge {
    path: PathBuf,
    device: u64,
    inode: u64,
    stopped: Arc<AtomicBool>,
    terminals: Arc<AtomicUsize>,
    listener: Option<JoinHandle<()>>,
}

struct Dispatcher {
    epoch: String,
    dispatch: Box<Submit>,
    receipts: Mutex<Receipts>,
    automations: Option<Box<Automations>>,
    scope: WorkspaceScope,
    chat_staging: PathBuf,
    catalog_publications: AtomicU64,
}

type OpenCopiedWorkspace = dyn Fn(&Path) -> io::Result<PathBuf> + Send + Sync;

enum WorkspaceScope {
    EngineManaged,
    WriterHandoff,
    Owner(PathBuf, Option<Box<OpenCopiedWorkspace>>),
    ManagedOwner {
        workspace: PathBuf,
        jobs: Option<Arc<managed_jobs::Service>>,
        inventory: Option<Arc<cloud_inventory::Service>>,
    },
    ProjectCatalog(PathBuf),
    LocalChatHandoff(PathBuf),
}

impl WorkspaceScope {
    fn allows(&self, target: &Path) -> bool {
        match self {
            Self::EngineManaged | Self::WriterHandoff => true,
            Self::Owner(workspace, _) | Self::ManagedOwner { workspace, .. } => target == workspace,
            Self::ProjectCatalog(file) | Self::LocalChatHandoff(file) => is_saved_project(file, target),
        }
    }

    fn is_owner(&self) -> bool {
        matches!(self, Self::Owner(..) | Self::ManagedOwner { .. } | Self::LocalChatHandoff(_))
    }

    fn can_receive_codex_chat(&self) -> bool {
        matches!(self, Self::Owner(..) | Self::LocalChatHandoff(_))
    }

    /// The Mac-local endpoint can also give a saved project's chat to another owner.
    fn can_release_codex_chat(&self) -> bool {
        matches!(self, Self::Owner(..) | Self::LocalChatHandoff(_))
    }

    fn supports_native_skill_review(&self) -> bool {
        matches!(self, Self::Owner(..) | Self::ProjectCatalog(_) | Self::LocalChatHandoff(_))
    }

    fn inspection_only(&self) -> bool {
        matches!(self, Self::ManagedOwner { .. })
    }

    fn allows_operation(&self, operation: &Operation) -> bool {
        if !self.inspection_only() {
            return !matches!(operation, Operation::ApplyReviewedGit { .. } | Operation::ManagedJob { .. } | Operation::ManagedEdit { .. } | Operation::CloudInventory { .. });
        }
        match operation {
            Operation::Hello | Operation::OwnerHello { .. }
            | Operation::ReadWorkspaceFile { .. } | Operation::GitStatus { .. }
            | Operation::Catalog { .. } | Operation::CatalogRevision { .. }
            | Operation::OwnerSidebar { .. } | Operation::Inspect { .. }
            | Operation::History { .. } | Operation::QuoteChat { .. }
            | Operation::FindSubagent { .. } | Operation::Goal { change: None, .. }
            | Operation::CloudInventory { .. } => true,
            Operation::ManagedJob { .. } | Operation::ManagedEdit { .. } => matches!(self, Self::ManagedOwner { jobs: Some(_), .. }),
            Operation::GitReview { query, .. } => query.update_index.is_none(),
            Operation::ApplyReviewedGit { query, .. } => {
                query.update_index.is_some() && query.selected.is_some() && query.reviewed.is_some()
            }
            _ => false,
        }
    }
}

#[derive(Default)]
struct Receipts {
    entries: HashMap<String, Entry>,
    sequence: VecDeque<String>,
}

struct Entry {
    fingerprint: [u8; 32],
    state: Receipt,
    project: Option<PathBuf>,
}

enum Receipt {
    PendingSend(Response<()>),
    PendingCreate(Response<String>),
    PendingThreadChange(Response<OwnerThreadChangeResult>),
    PendingGoalChat(Response<(String, NativeGoal)>),
    Completed(Reply),
}

impl Entry {
    fn reply(&mut self) -> Reply {
        let reply = match &mut self.state {
            Receipt::Completed(reply) => return reply.clone(),
            Receipt::PendingSend(receiver) => poll_receipt(receiver, |()| Reply::Accepted),
            Receipt::PendingCreate(receiver) => {
                poll_receipt(receiver, |thread| Reply::Created { thread })
            }
            Receipt::PendingThreadChange(receiver) => poll_receipt(receiver, |result| match result {
                OwnerThreadChangeResult::Changed => Reply::Accepted,
                OwnerThreadChangeResult::Forked(thread) => Reply::Created { thread },
                OwnerThreadChangeResult::Rejected(message) => Reply::ThreadChangeRejected { message },
            }),
            Receipt::PendingGoalChat(receiver) => {
                poll_receipt(receiver, |(thread, goal)| Reply::GoalChatCreated { thread, goal })
            }
        };
        let Some(reply) = reply else {
            return Reply::Pending;
        };
        self.state = Receipt::Completed(reply.clone());
        reply
    }
}

fn poll_receipt<T>(receiver: &Response<T>, success: impl FnOnce(T) -> Reply) -> Option<Reply> {
    match receiver.try_recv() {
        Ok(Ok(value)) => Some(success(value)),
        Ok(Err(error)) => Some(error_reply(error)),
        Err(mpsc::TryRecvError::Disconnected) => Some(Reply::Unavailable),
        Err(mpsc::TryRecvError::Empty) => None,
    }
}

impl DesktopBridge {
    /// Hold the workspace owner's lease from before engine startup until shutdown.
    pub fn claim_workspace_owner(path: &Path) -> io::Result<fs::File> {
        check_parent(path)?;
        let lock = fs::OpenOptions::new()
            .read(true).write(true).create(true).mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path.with_added_extension("owner.lock"))?;
        let metadata = lock.metadata()?;
        if !metadata.is_file() || metadata.uid() != uid() || metadata.mode() & 0o077 != 0 {
            return Err(denied());
        }
        // Lock the existing inode. Leave the file in place for the next owner.
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(io::Error::last_os_error());
        }
        match UnixStream::connect(path) {
            Ok(_) => return Err(io::Error::new(io::ErrorKind::AddrInUse, "A workspace owner is already running.")),
            Err(error) if matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused) => {}
            Err(error) => return Err(error),
        }
        Ok(lock)
    }

    pub fn bind(
        path: &Path,
        dispatch: impl Fn(Action) -> Result<(), DispatchError> + Send + Sync + 'static,
    ) -> io::Result<Self> {
        Self::bind_with_management(path, dispatch, None)
    }

    pub fn bind_with_management(
        path: &Path,
        dispatch: impl Fn(Action) -> Result<(), DispatchError> + Send + Sync + 'static,
        automations: Option<Box<Automations>>,
    ) -> io::Result<Self> {
        Self::start(path, dispatch, automations, WorkspaceScope::EngineManaged)
    }

    pub fn bind_for_workspace(
        path: &Path,
        workspace: PathBuf,
        dispatch: impl Fn(Action) -> Result<(), DispatchError> + Send + Sync + 'static,
    ) -> io::Result<Self> {
        Self::start(path, dispatch, None, WorkspaceScope::Owner(workspace, None))
    }

    pub fn bind_for_workspace_with_copies(
        path: &Path,
        workspace: PathBuf,
        dispatch: impl Fn(Action) -> Result<(), DispatchError> + Send + Sync + 'static,
        open_copied_workspace: impl Fn(&Path) -> io::Result<PathBuf> + Send + Sync + 'static,
    ) -> io::Result<Self> {
        Self::start(path, dispatch, None, WorkspaceScope::Owner(workspace, Some(Box::new(open_copied_workspace))))
    }

    pub fn bind_for_managed_workspace(
        path: &Path,
        workspace: PathBuf,
        dispatch: impl Fn(Action) -> Result<(), DispatchError> + Send + Sync + 'static,
        jobs: Option<Arc<managed_jobs::Service>>,
        inventory: Option<Arc<cloud_inventory::Service>>,
    ) -> io::Result<Self> {
        Self::start(path, dispatch, None, WorkspaceScope::ManagedOwner { workspace, jobs, inventory })
    }

    pub fn bind_for_project_catalog(
        path: &Path,
        projects: PathBuf,
        dispatch: impl Fn(Action) -> Result<(), DispatchError> + Send + Sync + 'static,
    ) -> io::Result<Self> {
        Self::start(path, dispatch, None, WorkspaceScope::ProjectCatalog(projects))
    }

    /// A separate private desktop endpoint. The phone bridge does not gain import access.
    pub fn bind_for_local_chat_handoff(
        path: &Path,
        projects: PathBuf,
        dispatch: impl Fn(Action) -> Result<(), DispatchError> + Send + Sync + 'static,
    ) -> io::Result<Self> {
        Self::start(path, dispatch, None, WorkspaceScope::LocalChatHandoff(projects))
    }

    #[cfg(target_os = "macos")]
    pub fn bind_writer_handoff(
        dispatch: impl Fn(Action) -> Result<(), DispatchError> + Send + Sync + 'static,
    ) -> io::Result<Self> {
        use std::os::unix::fs::DirBuilderExt;
        let path = writer_handoff_path(std::process::id());
        let dir = path.parent().expect("writer handoff directory");
        match fs::DirBuilder::new().mode(0o700).create(dir) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        Self::start(&path, dispatch, None, WorkspaceScope::WriterHandoff)
    }

    fn start(
        path: &Path,
        dispatch: impl Fn(Action) -> Result<(), DispatchError> + Send + Sync + 'static,
        automations: Option<Box<Automations>>,
        scope: WorkspaceScope,
    ) -> io::Result<Self> {
        check_parent(path)?;
        // The local socket is in temporary storage. A confirmed stage must outlive it.
        let chat_staging = match &scope {
            WorkspaceScope::LocalChatHandoff(projects) => projects.with_extension("chat-staging"),
            _ => path.with_extension("chat-staging"),
        };
        let dispatcher = Arc::new(Dispatcher {
            epoch: claude_store::new_session_id()?,
            dispatch: Box::new(dispatch),
            receipts: Mutex::new(Receipts::default()),
            automations,
            scope,
            chat_staging,
            catalog_publications: AtomicU64::new(0),
        });
        let listener = bind_endpoint(path)?;
        let started = (|| {
            fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
            let endpoint = fs::symlink_metadata(path)?;
            listener.set_nonblocking(true)?;
            let stopped = Arc::new(AtomicBool::new(false));
            let signal = Arc::clone(&stopped);
            let terminals = Arc::new(AtomicUsize::new(0));
            let terminal_count = Arc::clone(&terminals);
            let worker = thread::Builder::new()
                .name("kraken-desktop-bridge".into())
                .spawn(move || {
                    let result = accept(
                        || listener.accept().map(|(stream, _)| stream),
                        dispatcher,
                        &signal,
                        &terminal_count,
                    );
                    if let Err(error) = result {
                        eprintln!("Kraken owner IPC listener stopped: {error}");
                    }
                })?;
            Ok(Self {
                path: path.to_owned(),
                device: endpoint.dev(),
                inode: endpoint.ino(),
                stopped,
                terminals,
                listener: Some(worker),
            })
        })();
        if started.is_err() {
            let _ = fs::remove_file(path);
        }
        started
    }
}

impl Drop for DesktopBridge {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        if let Some(worker) = self.listener.take() {
            let _ = worker.join();
        }
        let deadline = Instant::now() + IO_TIMEOUT + Duration::from_secs(1);
        while self.terminals.load(Ordering::Acquire) > 0 && Instant::now() < deadline {
            thread::sleep(POLL_DELAY);
        }
        if fs::symlink_metadata(&self.path).is_ok_and(|entry| {
            entry.file_type().is_socket() && entry.dev() == self.device && entry.ino() == self.inode
        }) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

pub fn call(path: &Path, operation: Operation) -> io::Result<Reply> {
    call_peer(path, operation, None)
}

pub fn call_from(path: &Path, key: &chat_control::Key, command: Operation) -> io::Result<Reply> {
    call(path, Operation::FromFrontend { key: key.clone(), command: Box::new(command) })
}

#[cfg(target_os = "macos")]
fn writer_handoff_path(pid: u32) -> PathBuf {
    Path::new("/private/tmp").join(format!("kraken-writer-{}", uid())).join(format!("{pid}.sock"))
}

#[cfg(target_os = "macos")]
pub(super) fn release_codex_writer(owner: u32, operation: Operation) -> io::Result<Reply> {
    call_peer(&writer_handoff_path(owner), operation, Some(owner))
}

pub fn copied_owner_socket(parent: &Path, workspace: &Path) -> PathBuf {
    let digest = format!("{:x}", Sha256::digest(workspace.as_os_str().as_encoded_bytes()));
    parent.with_file_name(format!("w-{}.sock", &digest[..20]))
}

pub(crate) fn connect_peer(path: &Path) -> io::Result<UnixStream> {
    check_parent(path)?;
    let endpoint = fs::symlink_metadata(path)?;
    if !endpoint.file_type().is_socket() || endpoint.uid() != uid() || endpoint.mode() & 0o077 != 0
    {
        return Err(denied());
    }
    let stream = UnixStream::connect(path)?;
    prepare(&stream)?;
    Ok(stream)
}

pub(crate) fn open_terminal(
    path: &Path, engine: String, workspace: PathBuf, rows: u16, cols: u16,
) -> io::Result<BufReader<UnixStream>> {
    let mut peer = connect_peer(path)?;
    let operation = Operation::OpenTerminal { engine, workspace, rows, cols };
    write_frame(&mut peer, &Request { version: VERSION, operation })?;
    let mut reader = BufReader::new(peer);
    match read_frame_from(&mut reader)? {
        Reply::Accepted => Ok(reader),
        Reply::Busy => Err(io::Error::other("The workspace owner has no free terminal slots.")),
        Reply::TerminalFailed { message } => Err(io::Error::other(message)),
        Reply::WrongWorkspace => Err(io::Error::other("The remote owner does not serve this workspace.")),
        Reply::EngineChanged => Err(io::Error::other("The workspace owner changed. Open a new terminal.")),
        _ => Err(io::Error::other("This workspace owner could not open a remote terminal.")),
    }
}

fn call_peer(path: &Path, operation: Operation, expected_pid: Option<u32>) -> io::Result<Reply> {
    let context = operation.communication_context();
    let mut stage = "connect";
    let result = call_peer_inner(path, operation, expected_pid, &mut stage);
    match &result {
        Ok(Reply::OwnerLinkFailed { .. }) => context.record("owner_ipc_client", "reply", "owner_link_failed"),
        Ok(Reply::EngineChanged) => context.record("owner_ipc_client", "reply", "owner_changed"),
        Ok(Reply::UnknownRequest) => context.record("owner_ipc_client", "reply", "unknown_request"),
        Ok(Reply::Unavailable) => context.record("owner_ipc_client", "reply", "unavailable"),
        Ok(Reply::Busy) => context.record("owner_ipc_client", "reply", "busy"),
        Ok(Reply::RequestFailed { .. }) => context.record("owner_ipc_client", "reply", "request_failed"),
        Err(error) => context.error("owner_ipc_client", stage, error),
        _ => {}
    }
    match result? {
        Reply::OwnerLinkFailed { message } => Err(io::Error::other(message)),
        reply => Ok(reply),
    }
}

fn call_peer_inner(path: &Path, operation: Operation, expected_pid: Option<u32>, stage: &mut &'static str) -> io::Result<Reply> {
    let mut stream = connect_peer(path)?;
    *stage = "prepare";
    if let Some(pid) = expected_pid {
        #[cfg(target_os = "macos")]
        {
            let mut peer: libc::pid_t = 0;
            let mut length = std::mem::size_of_val(&peer) as libc::socklen_t;
            let result = unsafe {
                libc::getsockopt(stream.as_raw_fd(), libc::SOL_LOCAL, libc::LOCAL_PEERPID,
                    (&mut peer as *mut libc::pid_t).cast(), &mut length)
            };
            if result != 0 || length as usize != std::mem::size_of_val(&peer) || peer as u32 != pid {
                return Err(denied());
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = pid;
            return Err(denied());
        }
    }
    // Keep the frontend identity on the wire, but use the command's deadline and reply format.
    let command = match &operation {
        Operation::FromFrontend { command, .. } => command.as_ref(),
        command => command,
    };
    let command = match command {
        Operation::WithChatSafety { command, .. } => command.as_ref(),
        command => command,
    };
    let history = matches!(command, Operation::History { .. });
    if cfg!(target_os = "macos") && command.claude_submission_engine().is_some() {
        stream.set_read_timeout(Some(Duration::from_secs(26)))?;
    } else if history {
        stream.set_read_timeout(Some(HISTORY_TIMEOUT + Duration::from_secs(1)))?;
    } else if matches!(command, Operation::DraftFollowUp { .. }) {
        stream.set_read_timeout(Some(crate::engine::FOLLOW_UP_TIMEOUT + Duration::from_secs(6)))?;
    } else if matches!(command, Operation::GitStatus { .. } | Operation::GitReview { .. } | Operation::ApplyReviewedGit { .. }) {
        stream.set_read_timeout(Some(GIT_REVIEW_TIMEOUT + Duration::from_secs(1)))?;
    } else if matches!(command, Operation::ReviewNativeSkills { .. }) {
        stream.set_read_timeout(Some(NATIVE_SKILL_REVIEW_TIMEOUT + Duration::from_secs(1)))?;
    } else if matches!(command, Operation::CloudInventory { .. }) {
        stream.set_read_timeout(Some(cloud_inventory::REQUEST_TIMEOUT))?;
    } else if matches!(command, Operation::McpLogin { .. }) {
        stream.set_read_timeout(Some(MCP_LOGIN_TIMEOUT + Duration::from_secs(1)))?;
    } else if matches!(command, Operation::CodexSkills { .. }) {
        stream.set_read_timeout(Some(CODEX_SKILLS_TIMEOUT + Duration::from_secs(1)))?;
    } else if let Operation::AppInventory { query, .. } = command {
        let timeout = if query.activation.is_some() { APP_ACTIVATION_TIMEOUT } else { APP_INVENTORY_TIMEOUT };
        stream.set_read_timeout(Some(timeout + Duration::from_secs(1)))?;
    } else if matches!(command, Operation::Plugins { .. }) {
        stream.set_read_timeout(Some(PLUGIN_TIMEOUT + Duration::from_secs(1)))?;
    } else if matches!(command, Operation::ProjectCodexSettings { include_plugins: true, .. }) {
        stream.set_read_timeout(Some(PROJECT_PLUGINS_TIMEOUT + Duration::from_secs(1)))?;
    } else if matches!(command, Operation::WorkspacePlugins { .. }) {
        stream.set_read_timeout(Some(MODEL_TIMEOUT + Duration::from_secs(1)))?;
    } else if matches!(command, Operation::QuoteChat { .. } | Operation::SkillConsent { .. } | Operation::CodexChatDestinationProvider { .. }) {
        stream.set_read_timeout(Some(MODEL_TIMEOUT + Duration::from_secs(1)))?;
    } else if matches!(command, Operation::ReleaseCodexWriter { .. }) {
        stream.set_read_timeout(Some(HISTORY_TIMEOUT + Duration::from_secs(1)))?;
    } else if matches!(command, Operation::CommitCodexChatRelease { .. } | Operation::PublishCodexChat { .. } | Operation::OpenTransferredCodexChat { .. } | Operation::CheckCodexChatSource { .. }) {
        stream.set_read_timeout(Some(CODEX_RELEASE_TIMEOUT + Duration::from_secs(1)))?;
    }
    let limit = if operation.carries_skill_package() { OWNER_PACKAGE_FRAME } else { MAX_FRAME };
    *stage = "write_request";
    write_frame_with_limit(
        &mut stream,
        &Request {
            version: VERSION,
            operation,
        },
        limit,
    )?;
    *stage = "read_reply";
    if history {
        // The owner closes this one-request socket after the page. Decode it
        // directly so large tool output does not also occupy a wire buffer.
        serde_json::from_reader(BufReader::new(stream)).map_err(io::Error::other)
    } else {
        read_frame(&mut stream)
    }
}

fn accept(
    mut next: impl FnMut() -> io::Result<UnixStream>,
    dispatcher: Arc<Dispatcher>,
    stopped: &Arc<AtomicBool>,
    terminals: &Arc<AtomicUsize>,
) -> io::Result<()> {
    let active = Arc::new(AtomicUsize::new(0));
    while !stopped.load(Ordering::Acquire) {
        let mut stream = match next() {
            Ok(stream) => stream,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) if recoverable_accept_error(&error) => {
                thread::sleep(POLL_DELAY);
                continue;
            }
            Err(error) => return Err(error),
        };
        if prepare(&stream).is_err() {
            continue;
        }
        if active.fetch_add(1, Ordering::AcqRel) >= MAX_CONNECTIONS {
            active.fetch_sub(1, Ordering::AcqRel);
            let _ = write_frame(&mut stream, &Reply::Busy);
            continue;
        }
        let conn_count = Arc::clone(&active);
        let dispatcher = Arc::clone(&dispatcher);
        let stopped = Arc::clone(stopped);
        let terminals = Arc::clone(terminals);
        if thread::Builder::new()
            .name("kraken-desktop-request".into())
            .spawn(move || {
                let _slot = ConnectionSlot(conn_count);
                let mut frontend = None;
                let request = read_request(&mut stream, dispatcher.scope.is_owner() && !dispatcher.scope.inspection_only())
                    .and_then(|request| match request.operation {
                        Operation::FromFrontend { key, command } if !matches!(*command, Operation::FromFrontend { .. }) => {
                            key.id()?;
                            frontend = Some(key);
                            Ok(Request { operation: *command, ..request })
                        }
                        Operation::FromFrontend { .. } => Err(denied()),
                        _ => Ok(request),
                    });
                let reply = match request {
                    Ok(Request { version: VERSION, ref operation }) if !dispatcher.scope.allows_operation(operation) => {
                        if dispatcher.scope.inspection_only() { Reply::InspectionOnly } else { Reply::InvalidRequest }
                    }
                    Ok(Request { version: VERSION, operation: Operation::OpenTerminal { engine, workspace, rows, cols } }) => {
                        serve_terminal(stream, &dispatcher, &stopped, terminals, engine, workspace, (rows, cols));
                        return;
                    }
                    Ok(Request { version: VERSION, operation: Operation::GitReview { engine, query } | Operation::ApplyReviewedGit { engine, query } }) => {
                        dispatcher.review_git(engine, query, &stream, &stopped)
                    }
                    Ok(Request { version: VERSION, operation: Operation::WorkspaceTransfer { engine, workspace, transfer } }) => {
                        workspace_transfer::serve(&mut stream, &dispatcher, &stopped, &engine, &workspace, transfer)
                    }
                    Ok(Request { version: VERSION, operation: Operation::Attachment { engine, workspace, transfer } }) => {
                        attachment::serve(&mut stream, &dispatcher, &stopped, &engine, &workspace, transfer);
                        return;
                    }
                    Ok(Request { version: VERSION, operation: Operation::ShareProfile { engine, workspace, bytes } }) => {
                        if !dispatcher.scope.is_owner() || stopped.load(Ordering::Acquire) {
                            Reply::Unavailable
                        } else if !dispatcher.scope.allows(&workspace) {
                            Reply::WrongWorkspace
                        } else if engine != dispatcher.epoch {
                            Reply::EngineChanged
                        } else {
                            match crate::profile_sync::serve(&mut stream, &workspace, bytes) {
                                Ok(mut report) => {
                                    let (reply, received) = mpsc::channel();
                                    if !report.connections.is_empty() && ((dispatcher.dispatch)(Action::ReloadSharedMcp { workspace, reply }).is_err()
                                        || !received.recv_timeout(MODEL_TIMEOUT).is_ok_and(|result| result.is_ok())) {
                                        report.attention.push("Configuration saved. Codex did not confirm a live reload.".into());
                                    }
                                    Reply::SharedProfile { report }
                                }
                                Err(error) => Reply::TransferFailed { message: error.to_string() },
                            }
                        }
                    }
                    Ok(Request { version: VERSION, operation: Operation::ExportSharedProfile { engine, workspace, include_project } }) => {
                        if !dispatcher.scope.is_owner() || stopped.load(Ordering::Acquire) {
                            Reply::Unavailable
                        } else if !dispatcher.scope.allows(&workspace) {
                            Reply::WrongWorkspace
                        } else if engine != dispatcher.epoch {
                            Reply::EngineChanged
                        } else {
                            crate::profile_sync::serve_export(&mut stream, include_project.then_some(workspace.as_path()));
                            return;
                        }
                    }
                    Ok(Request { version: VERSION, operation: Operation::StageCodexChat { engine, workspace, manifest, source } }) => {
                        chat_import::serve(&mut stream, &dispatcher, &stopped, &engine, &workspace, manifest, source);
                        return;
                    }
                    Ok(Request { version: VERSION, operation: Operation::PublishCodexChat { engine, workspace, stage, proof } }) => {
                        chat_import::publish_chat(&dispatcher, &stopped, &engine, &workspace, &stage, &proof)
                    }
                    Ok(Request { version: VERSION, operation: Operation::DiscardCodexChatStage { engine, workspace, stage } }) => {
                        chat_import::update_stage(&dispatcher, &engine, &workspace, &stage, false)
                    }
                    Ok(Request { version: VERSION, operation: Operation::ConfirmCodexChatStage { engine, workspace, stage } }) => {
                        chat_import::update_stage(&dispatcher, &engine, &workspace, &stage, true)
                    }
                    Ok(Request { version: VERSION, operation: Operation::ExportCodexChat { engine, workspace, thread } }) => {
                        chat_import::serve_export(&mut stream, &dispatcher, &stopped, &engine, workspace, thread);
                        return;
                    }
                    Ok(Request { version: VERSION, operation: Operation::CommitCodexChatRelease { engine, workspace, transfer } }) => {
                        dispatcher.commit_codex_chat_release(&stream, &stopped, &engine, &workspace, transfer)
                    }
                    Ok(Request { version: VERSION, operation: Operation::ChatControl { engine, workspace, thread, name, change } }) => {
                        dispatcher.chat_control(frontend.as_ref(), &engine, &workspace, &thread, name, change)
                    }
                    Ok(request) if request.version == VERSION => {
                        dispatcher.handle(request.operation, &stopped, None)
                    }
                    _ => Reply::InvalidRequest,
                };
                if matches!(&reply, Reply::History { .. }) {
                    let mut output = BufWriter::new(&mut stream);
                    if serde_json::to_writer(&mut output, &reply).is_ok() {
                        let _ = output.write_all(b"\n").and_then(|()| output.flush());
                    }
                } else {
                    let _ = write_frame(&mut stream, &reply);
                }
            })
            .is_err()
        {
            active.fetch_sub(1, Ordering::AcqRel);
        }
    }
    Ok(())
}

fn serve_terminal(
    mut stream: UnixStream, dispatcher: &Dispatcher, stopped: &AtomicBool,
    count: Arc<AtomicUsize>, engine: String, workspace: PathBuf, (rows, cols): (u16, u16),
) {
    let reply = if !dispatcher.scope.is_owner() || stopped.load(Ordering::Acquire) {
        Reply::Unavailable
    } else if !dispatcher.scope.allows(&workspace) {
        Reply::WrongWorkspace
    } else if engine != dispatcher.epoch {
        Reply::EngineChanged
    } else if !owner_terminal::valid_grid(rows, cols) {
        Reply::InvalidRequest
    } else {
        let open = count.fetch_add(1, Ordering::AcqRel);
        let _terminal_slot = ConnectionSlot(count);
        if open >= SHELL_LIMIT {
            Reply::Busy
        } else {
            match Terminal::open(&workspace, rows, cols) {
                Ok(terminal) => {
                    if write_frame(&mut stream, &Reply::Accepted).is_ok() {
                        let _ = terminal.serve(stream, stopped);
                    }
                    return;
                }
                Err(error) => Reply::TerminalFailed { message: format!("Could not start the remote shell: {error}") },
            }
        }
    };
    let _ = write_frame(&mut stream, &reply);
}

fn recoverable_accept_error(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::ConnectionAborted | io::ErrorKind::ConnectionReset
    ) || matches!(
        error.raw_os_error(),
        Some(libc::EMFILE | libc::ENFILE | libc::ENOBUFS | libc::ENOMEM)
    )
}

struct ConnectionSlot(Arc<AtomicUsize>);

impl Drop for ConnectionSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

impl Dispatcher {
    fn catalog_revision(&self, engine_revision: u64) -> u64 {
        engine_revision.wrapping_add(self.catalog_publications.load(Ordering::Acquire))
    }

    fn handoff_profile(&self, workspace: &Path, claude: bool) -> io::Result<PathBuf> {
        let unavailable = || io::Error::other("The workspace owner's provider profile is unavailable.");
        if !claude {
            return crate::engine::codex_profile(workspace).ok_or_else(unavailable);
        }
        let (reply, received) = mpsc::channel();
        (self.dispatch)(Action::ReadClaudeHandoffProfile { workspace: workspace.to_owned(), reply })
            .map_err(|_| unavailable())?;
        received.recv_timeout(MODEL_TIMEOUT).map_err(|_| unavailable())?.map_err(|_| unavailable())
    }

    fn chat_control(&self, key: Option<&chat_control::Key>, engine: &str, workspace: &Path, thread: &str, name: String, change: chat_control::Change) -> Reply {
        if engine != self.epoch { return Reply::EngineChanged; }
        if !self.scope.allows(workspace) { return Reply::WrongWorkspace; }
        let Some(key) = key else { return Reply::ChatControlDenied };
        let Ok(frontend) = chat_control::Frontend::new(key, name) else { return Reply::InvalidRequest };
        let result = (|| {
            let store = chat_control::for_chat(workspace, thread, true)?.ok_or_else(denied)?;
            store.register(&frontend)?;
            if let chat_control::Change::Assign { expected, to } = change {
                let profile = self.handoff_profile(workspace, claude_store::is_thread(thread))?;
                if crate::codex_handoff_store::Fences::for_profile(&profile).released(thread)?
                {
                    return Err(io::Error::new(io::ErrorKind::PermissionDenied, "The chat runs on another execution owner."));
                }
                store.assign(&frontend, expected.as_deref(), &to)?;
            }
            store.status(frontend)
        })();
        match result {
            Ok(status) => Reply::ChatControl { status },
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => Reply::ChatControlDenied,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => Reply::Busy,
            Err(error) => Reply::TransferFailed { message: error.to_string() },
        }
    }

    fn commit_codex_chat_release(
        &self, stream: &UnixStream, stopped: &AtomicBool, engine: &str, workspace: &Path,
        transfer: crate::codex_handoff_store::Transfer,
    ) -> Reply {
        if !self.scope.can_release_codex_chat() || stopped.load(Ordering::Acquire) {
            return Reply::Unavailable;
        }
        if !self.scope.allows(workspace) || workspace != transfer.source_workspace {
            return Reply::WrongWorkspace;
        }
        if self.epoch != engine {
            return Reply::EngineChanged;
        }
        let claude = crate::claude_store::is_thread(&transfer.thread);
        let Ok(profile) = self.handoff_profile(workspace, claude) else { return Reply::Unavailable };
        let store = crate::codex_handoff_store::Fences::for_profile(&profile);
        match store.receipt(&transfer) {
            Ok(Some(receipt)) => return Reply::CodexChatReleased { receipt },
            Ok(None) => {}
            Err(_) => return Reply::Unavailable,
        }
        if self.epoch != transfer.source_epoch {
            return Reply::EngineChanged;
        }
        let control = match chat_control::for_chat(workspace, &transfer.thread, true) {
            Ok(control) => control,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Reply::Busy,
            Err(_) => return Reply::Unavailable,
        };
        let assignment = match control.as_ref().map(chat_control::Store::read).transpose() {
            Ok(assignment) => assignment.flatten(),
            Err(_) => return Reply::Unavailable,
        };
        if assignment.as_ref() != transfer.control.as_ref().map(|handoff| &handoff.before) {
            return Reply::TransferFailed { message: "The chat changed during the move. Reopen the move review and try again.".into() };
        }
        let Ok(peer) = stream.try_clone() else { return Reply::Unavailable };
        self.query(CODEX_RELEASE_TIMEOUT, |reply| Action::CommitCodexChatRelease {
            transfer: transfer.clone(), peer, expires: Instant::now() + CODEX_RELEASE_TIMEOUT, reply,
        }, |()| match store.receipt(&transfer) {
            Ok(Some(receipt)) => {
                if claude { self.catalog_publications.fetch_add(1, Ordering::Release); }
                Reply::CodexChatReleased { receipt }
            },
            _ => Reply::Unavailable,
        })
    }

    fn review_git(&self, engine: String, query: ReviewQuery, stream: &UnixStream, stopped: &AtomicBool) -> Reply {
        if !self.scope.is_owner() || stopped.load(Ordering::Acquire) {
            return Reply::Unavailable;
        }
        if !self.scope.allows(&query.workspace) {
            return Reply::WrongWorkspace;
        }
        if engine != self.epoch {
            return Reply::EngineChanged;
        }
        let Ok(peer) = stream.try_clone() else { return Reply::Unavailable };
        let (reply, result) = mpsc::channel();
        let inspection = self.scope.inspection_only();
        if let Err(error) = (self.dispatch)(Action::ReviewOwnerGit { query, inspection, peer, reply }) {
            return dispatch_reply(error);
        }
        result.recv_timeout(GIT_REVIEW_TIMEOUT).map_or(Reply::Unavailable, |result| Reply::GitReview { result })
    }

    fn handle(&self, operation: Operation, stopped: &AtomicBool, safety: Option<ChatSafety>) -> Reply {
        if matches!(self.scope, WorkspaceScope::WriterHandoff) {
            let Operation::ReleaseCodexWriter { thread, workspace, holder } = operation else {
                return Reply::Unavailable;
            };
            if !claude_store::is_uuid(&thread) || !workspace.is_absolute() || holder <= 1 {
                return Reply::InvalidRequest;
            }
            return self.query(HISTORY_TIMEOUT, |reply| {
                Action::ReleaseCodexWriter { thread, workspace, holder, expires: Instant::now() + Duration::from_secs(6), reply }
            }, |()| Reply::Accepted);
        }
        if matches!(&operation, Operation::ReleaseCodexWriter { .. }) {
            return Reply::Unavailable;
        }
        if operation.workspace().is_some_and(|target| !self.scope.allows(target)) {
            return Reply::WrongWorkspace;
        }
        match operation {
            Operation::WithChatSafety { safety, command } if self.scope.is_owner()
                && matches!(*command, Operation::SubmitPrompt { .. } | Operation::Followup { .. }
                    | Operation::ChangeQueue { change: QueueChange::Run, .. }
                    | Operation::ContinueLocalWithHosted { .. } | Operation::ContinueWithLocalOllama { .. }
                    | Operation::ContinueWithHostedProvider { .. }) =>
            {
                self.handle(*command, stopped, Some(safety))
            }
            Operation::WithClaudeAccess { access, command }
                if self.scope.is_owner() && !stopped.load(Ordering::Acquire)
                    && command.claude_submission_engine() == Some(self.epoch.as_str()) =>
            {
                let installed = claude_store::default_projects()
                    .and_then(|projects| projects.parent().map(Path::to_owned))
                    .is_some_and(|profile| crate::claude_access::install(&profile, access).is_ok());
                if !installed {
                    return Reply::TransferFailed { message: "Kraken could not apply the Mac’s Claude sign-in on this machine.".into() };
                }
                self.handle(*command, stopped, safety)
            }
            Operation::CheckChatControl { engine, .. } if engine == self.epoch => Reply::Accepted,
            Operation::Hello => Reply::Hello {
                engine: self.epoch.clone(),
            },
            Operation::OwnerHello { .. } => {
                if self.scope.inspection_only() {
                    Reply::InspectionOwner { engine: self.epoch.clone() }
                } else if self.scope.is_owner() {
                    Reply::Hello { engine: self.epoch.clone() }
                } else {
                    Reply::Unavailable
                }
            }
            Operation::CodexChatReleaseKey { engine, workspace } | Operation::CodexChatReturnKey { engine, workspace } if engine == self.epoch => {
                if !self.scope.can_release_codex_chat() || !self.scope.allows(&workspace) { return Reply::Unavailable; }
                let Some(profile) = crate::engine::codex_profile(&workspace) else { return Reply::Unavailable };
                match crate::codex_handoff_store::Fences::for_profile(&profile).release_key() {
                    Ok(key) => Reply::CodexChatReleaseKey { key },
                    Err(_) => Reply::Unavailable,
                }
            }
            Operation::ClaudeChatReleaseKey { engine, workspace } if engine == self.epoch => {
                if !self.scope.can_release_codex_chat() { return Reply::Unavailable; }
                let Ok(profile) = self.handoff_profile(&workspace, true) else { return Reply::Unavailable };
                match crate::codex_handoff_store::Fences::for_profile(&profile).release_key() {
                    Ok(key) => Reply::CodexChatReleaseKey { key },
                    Err(_) => Reply::Unavailable,
                }
            }
            Operation::CheckCodexChatSource { engine, workspace, thread } if engine == self.epoch => {
                if !self.scope.can_release_codex_chat() || !self.scope.allows(&workspace) { return Reply::Unavailable; }
                if !claude_store::is_uuid(&thread) && !claude_store::is_thread(&thread) { return Reply::InvalidRequest; }
                self.query(CODEX_RELEASE_TIMEOUT, |reply| Action::CheckCodexHandoffSource {
                    workspace, thread, expires: Instant::now() + CODEX_RELEASE_TIMEOUT, reply,
                }, |()| Reply::Accepted)
            }
            Operation::CodexChatDestinationProvider { engine, workspace } if engine == self.epoch => {
                if !self.scope.can_receive_codex_chat() { return Reply::Unavailable; }
                self.query(MODEL_TIMEOUT, |reply| Action::ReadCodexHandoffProvider { workspace, reply },
                    |provider| Reply::CodexChatDestinationProvider { provider })
            }
            Operation::OpenTransferredCodexChat { engine, workspace, chat } if engine == self.epoch => {
                if !matches!(self.scope, WorkspaceScope::LocalChatHandoff(_)) { return Reply::Unavailable; }
                if !chat.valid() { return Reply::InvalidRequest; }
                let Ok(profile) = self.handoff_profile(&workspace, claude_store::is_thread(&chat.thread)) else { return Reply::Unavailable };
                if !chat_import::is_published(&profile, &workspace, &chat.thread, &chat.stage) { return Reply::UnknownRequest; }
                self.query(CODEX_RELEASE_TIMEOUT, |reply| Action::OpenTransferredCodexChat { workspace, chat, reply },
                    |()| Reply::Accepted)
            }
            Operation::CodexChatReleaseProof { engine, workspace, transfer } if engine == self.epoch => {
                if !self.scope.can_release_codex_chat() || !self.scope.allows(&workspace) { return Reply::Unavailable; }
                if workspace != transfer.source_workspace { return Reply::WrongWorkspace; }
                let Ok(profile) = self.handoff_profile(&workspace, claude_store::is_thread(&transfer.thread)) else { return Reply::Unavailable };
                match crate::codex_handoff_store::Fences::for_profile(&profile).release_proof(&transfer) {
                    Ok(Some(proof)) => Reply::CodexChatReleaseProof { proof },
                    Ok(None) => Reply::UnknownRequest,
                    Err(_) => Reply::Unavailable,
                }
            }
            Operation::CodexChatReleaseStatus { engine, workspace, transfer } if engine == self.epoch => {
                if !self.scope.can_release_codex_chat() || !self.scope.allows(&workspace) {
                    return Reply::Unavailable;
                }
                if workspace != transfer.source_workspace {
                    return Reply::WrongWorkspace;
                }
                let Ok(profile) = self.handoff_profile(&workspace, claude_store::is_thread(&transfer.thread)) else {
                    return Reply::Unavailable;
                };
                match crate::codex_handoff_store::Fences::for_profile(&profile).receipt(&transfer) {
                    Ok(Some(receipt)) => Reply::CodexChatReleased { receipt },
                    Ok(None) => Reply::UnknownRequest,
                    Err(_) => Reply::Unavailable,
                }
            }
            Operation::ReadWorkspaceFile { engine, workspace, reference } if engine == self.epoch => {
                if !self.scope.is_owner() {
                    return Reply::Unavailable;
                }
                if workspace_file::is_image_path(&reference.path) {
                    return Reply::WorkspaceFile { result: Err("Remote workspace previews support UTF-8 text files.".into()) };
                }
                Reply::WorkspaceFile {
                    result: workspace_file::read_owner_preview(&workspace, reference).map_err(|error| error.to_string()),
                }
            }
            Operation::ManagedJob { engine, key, job, .. } if engine == self.epoch => {
                let WorkspaceScope::ManagedOwner { jobs: Some(service), .. } = &self.scope else {
                    return Reply::Unavailable;
                };
                match service.request(&key, job) {
                    Err(error) if error.kind() == io::ErrorKind::PermissionDenied => Reply::ManagedJobDenied,
                    result => Reply::ManagedJob { result: result.map_err(|error| error.to_string()) },
                }
            }
            Operation::ManagedEdit { engine, key, edit, .. } if engine == self.epoch => {
                let WorkspaceScope::ManagedOwner { jobs: Some(service), .. } = &self.scope else {
                    return Reply::Unavailable;
                };
                if service.authorize(&key).is_err() {
                    return Reply::ManagedJobDenied;
                }
                Reply::ManagedEdit { result: service.edit(edit).map_err(|error| error.to_string()) }
            }
            Operation::CloudInventory { engine, .. } if engine == self.epoch => {
                let WorkspaceScope::ManagedOwner { inventory: Some(service), .. } = &self.scope else {
                    return Reply::CloudInventory { result: Err("Cloud inventory is not configured on this workspace owner.".into()) };
                };
                Reply::CloudInventory { result: service.inventory(stopped).map_err(|error| error.to_string()) }
            }
            Operation::GitStatus { engine, workspace } if engine == self.epoch => {
                if !self.scope.is_owner() {
                    return Reply::Unavailable;
                }
                Reply::GitStatus { result: git_view::owner_status(&workspace).map_err(|error| error.to_string()) }
            }
            Operation::Receipt { engine, request_id } if engine == self.epoch => {
                if !claude_store::is_uuid(&request_id) {
                    return Reply::InvalidRequest;
                }
                let Ok(mut receipts) = self.receipts.lock() else {
                    return Reply::Unavailable;
                };
                match receipts.entries.get_mut(&request_id) {
                    Some(entry) if entry.project.as_deref().is_some_and(|project| !self.scope.allows(project)) => {
                        Reply::WrongWorkspace
                    }
                    Some(entry) => entry.reply(),
                    None => Reply::UnknownRequest,
                }
            }
            Operation::Submit { engine, submission } if engine == self.epoch => {
                self.submit(submission, Vec::new(), None)
            }
            Operation::SubmitPrompt { engine, submission, attachments } if engine == self.epoch => {
                self.submit(submission, attachments, safety)
            }
            Operation::ReviewNativeSkills { engine, viewer, draft } if engine == self.epoch => {
                if !self.scope.supports_native_skill_review() { return Reply::Unavailable; }
                if !claude_store::is_uuid(&viewer) || !draft.valid() { return Reply::InvalidRequest; }
                self.query(NATIVE_SKILL_REVIEW_TIMEOUT,
                    |reply| Action::ReviewNativeSkills { draft, viewer, reply },
                    |review| Reply::NativeSkillReview { review })
            }
            Operation::SubmitReviewedNativeSkills { engine, viewer, draft, token, request_id, answers } if engine == self.epoch => {
                if !self.scope.supports_native_skill_review() { return Reply::Unavailable; }
                if !claude_store::is_uuid(&viewer) || !claude_store::is_uuid(&token)
                    || !claude_store::is_uuid(&request_id) || !draft.valid() || answers.len() > SKILL_REVIEW_LIMIT
                { return Reply::InvalidRequest; }
                let id = request_id.clone();
                self.enqueue(request_id, "reviewed_native_skills", self.receipt_project(&draft.workspace),
                    (draft, viewer, token, answers), |(draft, viewer, token, answers)| {
                        let (reply, receiver) = mpsc::channel();
                        (Action::SubmitReviewedNativeSkills { draft, viewer, token, id, answers, reply }, Receipt::PendingSend(receiver))
                    })
            }
            Operation::Catalog { engine, query } if engine == self.epoch => {
                if !query.workspace.is_absolute() || query.search.len() > INPUT_LIMIT {
                    return Reply::InvalidRequest;
                }
                self.query(
                    MODEL_TIMEOUT,
                    |reply| Action::ListNativeThreads { query, reply },
                    |page| Reply::Catalog { page },
                )
            }
            Operation::CatalogRevision { engine, .. } if engine == self.epoch => {
                if !self.scope.is_owner() {
                    return Reply::Unavailable;
                }
                self.query(ENGINE_TIMEOUT, |reply| Action::ReadCatalogRevision { reply },
                    |revision| Reply::CatalogRevision { revision: self.catalog_revision(revision) })
            }
            Operation::OwnerSidebar { engine, workspace } if engine == self.epoch => {
                if !self.scope.is_owner() {
                    return Reply::Unavailable;
                }
                self.query(ENGINE_TIMEOUT, |reply| Action::ReadOwnerSidebar { workspace, reply },
                    |(revision, running)| Reply::OwnerSidebar { revision: self.catalog_revision(revision), running })
            }
            Operation::ChangeThread { engine, request_id, thread, workspace, change }
                if engine == self.epoch =>
            {
                if !self.scope.is_owner() {
                    return Reply::Unavailable;
                }
                if !claude_store::is_uuid(&request_id) || !valid_target(&thread, &workspace) {
                    return Reply::InvalidRequest;
                }
                self.enqueue(request_id, "change_thread", None, (thread, workspace, change),
                    |(id, workspace, change)| {
                        let (reply, receiver) = mpsc::channel();
                        (Action::ChangeNativeThread { id, workspace, change, reply },
                            Receipt::PendingThreadChange(receiver))
                    })
            }
            Operation::Inspect {
                engine,
                thread,
                workspace,
            } if engine == self.epoch => {
                if !valid_target(&thread, &workspace) {
                    return Reply::InvalidRequest;
                }
                self.query(
                    ENGINE_TIMEOUT,
                    |reply| Action::InspectNativeThread {
                        thread,
                        workspace,
                        reply,
                    },
                    |view| Reply::NativeView { view },
                )
            }
            Operation::History { engine, thread, workspace, cursor } if engine == self.epoch => {
                if !valid_target(&thread, &workspace)
                    || cursor.as_ref().is_some_and(String::is_empty)
                {
                    return Reply::InvalidRequest;
                }
                self.query(
                    HISTORY_TIMEOUT,
                    |reply| Action::ReadNativeHistory { thread, workspace, cursor, reply },
                    |page| Reply::History { page },
                )
            }
            Operation::FindSubagent { engine, query } if engine == self.epoch => self.query(
                ENGINE_TIMEOUT,
                |reply| Action::FindSubagent { query, reply: Some(reply) },
                |navigation| Reply::Subagent { navigation },
            ),
            Operation::QuoteChat { engine, thread, workspace } if engine == self.epoch => {
                if !self.scope.is_owner() {
                    return Reply::Unavailable;
                }
                if !valid_target(&thread, &workspace) {
                    return Reply::InvalidRequest;
                }
                self.query(
                    MODEL_TIMEOUT,
                    |reply| Action::ReadNativeChatQuote { id: thread, workspace, reply },
                    |(title, excerpt)| Reply::ChatQuote { title, excerpt },
                )
            }
            Operation::SkillConsent { engine, workspace, references } if engine == self.epoch => {
                if !self.scope.is_owner() {
                    return Reply::Unavailable;
                }
                let (reply, response) = mpsc::channel();
                if let Err(error) = (self.dispatch)(Action::ReadSkillConsent {
                    workspace, references, request: 0, reply: Some(reply),
                }) {
                    return dispatch_reply(error);
                }
                match response.recv_timeout(MODEL_TIMEOUT) {
                    Ok(result) => Reply::SkillConsent { result },
                    Err(_) => Reply::Unavailable,
                }
            }
            Operation::OwnerAutoCompaction { engine, workspace, update } if engine == self.epoch => {
                if !self.scope.is_owner() {
                    return Reply::Unavailable;
                }
                self.query(ENGINE_TIMEOUT, |reply| Action::OwnerAutoCompaction { workspace, update, reply },
                    |percent| Reply::OwnerAutoCompaction { percent })
            }
            Operation::CompactionThreshold { engine, workspace } if engine == self.epoch => {
                if !self.scope.is_owner() {
                    return Reply::Unavailable;
                }
                self.query(
                    ENGINE_TIMEOUT,
                    |reply| Action::ReadNativeCompactionThreshold { workspace, reply },
                    |tokens| Reply::CompactionThreshold { tokens },
                )
            }
            Operation::EffectiveSettings { engine, workspace } if engine == self.epoch => {
                if !self.scope.is_owner() {
                    return Reply::Unavailable;
                }
                self.query(
                    ENGINE_TIMEOUT,
                    |reply| Action::ReadNativeConfiguration { workspace, kind: Inventory::Settings, reply },
                    |text| Reply::EffectiveSettings { text },
                )
            }
            Operation::ManagedPolicy { engine, workspace } if engine == self.epoch => {
                if !self.scope.is_owner() {
                    return Reply::Unavailable;
                }
                self.query(
                    ENGINE_TIMEOUT,
                    |reply| Action::ReadNativeConfiguration { workspace, kind: Inventory::ManagedPolicy, reply },
                    |text| Reply::ManagedPolicy { text },
                )
            }
            Operation::McpServers { engine, workspace, thread } if engine == self.epoch => {
                if !self.scope.is_owner() {
                    return Reply::Unavailable;
                }
                if let Some(thread) = &thread {
                    if !valid_target(thread, &workspace) {
                        return Reply::InvalidRequest;
                    }
                    if claude_store::is_thread(thread) {
                        return Reply::WrongProvider;
                    }
                }
                self.query(
                    MODEL_TIMEOUT,
                    |reply| Action::ReadNativeMcp { workspace, thread, reply },
                    |text| Reply::McpServers { text },
                )
            }
            Operation::McpLogin { engine, scope, command } if engine == self.epoch => {
                if !self.scope.is_owner() {
                    return Reply::Unavailable;
                }
                if let Some(thread) = &scope.thread {
                    if !valid_target(thread, &scope.workspace) { return Reply::InvalidRequest; }
                    if claude_store::is_thread(thread) { return Reply::WrongProvider; }
                }
                let (reply, response) = mpsc::channel();
                if let Err(error) = (self.dispatch)(Action::McpLogin { scope, command, reply: Some(reply) }) {
                    return dispatch_reply(error);
                }
                response.recv_timeout(MCP_LOGIN_TIMEOUT).map_or(Reply::Unavailable, |result| Reply::McpLogin { result })
            }
            Operation::CodexSkills { engine, workspace, command } if engine == self.epoch => {
                if !self.scope.is_owner() {
                    return Reply::Unavailable;
                }
                let (reply, response) = mpsc::channel();
                if let Err(error) = (self.dispatch)(Action::OwnerSkills { workspace, command, reply: Some(reply) }) {
                    return dispatch_reply(error);
                }
                response.recv_timeout(CODEX_SKILLS_TIMEOUT).map_or(Reply::Unavailable, |result| Reply::CodexSkills { result })
            }
            Operation::AppInventory { engine, scope, query } if engine == self.epoch => {
                if !self.scope.is_owner() {
                    return Reply::Unavailable;
                }
                if let Some(thread) = &scope.thread {
                    if !valid_target(thread, &scope.workspace) {
                        return Reply::InvalidRequest;
                    }
                    if claude_store::is_thread(thread) {
                        return Reply::WrongProvider;
                    }
                }
                let timeout = if query.activation.is_some() { APP_ACTIVATION_TIMEOUT } else { APP_INVENTORY_TIMEOUT };
                let (reply, response) = mpsc::channel();
                if let Err(error) = (self.dispatch)(Action::AppInventory { scope, query, reply: Some(reply) }) {
                    return dispatch_reply(error);
                }
                response.recv_timeout(timeout).map_or(Reply::Unavailable, |result| Reply::AppInventory { result })
            }
            Operation::Plugins { engine, workspace, command } if engine == self.epoch => {
                if !self.scope.is_owner() {
                    return Reply::Unavailable;
                }
                let (reply, response) = mpsc::channel();
                if let Err(error) = (self.dispatch)(Action::Plugins { workspace, command, reply: Some(reply) }) {
                    return dispatch_reply(error);
                }
                response.recv_timeout(PLUGIN_TIMEOUT).map_or(Reply::Unavailable, |result| Reply::Plugins { result })
            }
            Operation::WorkspacePlugins { engine, workspace } if engine == self.epoch => {
                if !self.scope.is_owner() {
                    return Reply::Unavailable;
                }
                self.query(
                    MODEL_TIMEOUT,
                    |reply| Action::ReadNativeConfiguration { workspace, kind: Inventory::Plugins, reply },
                    |text| Reply::WorkspacePlugins { text },
                )
            }
            Operation::ChatPermissions { engine, workspace, thread, profile } if engine == self.epoch => {
                if !self.scope.is_owner() {
                    return Reply::Unavailable;
                }
                if !valid_target(&thread, &workspace) {
                    return Reply::InvalidRequest;
                }
                self.query(
                    ENGINE_TIMEOUT,
                    |reply| Action::ChatPermissions { workspace, thread, profile, reply: Some(reply) },
                    |result| Reply::ChatPermissions { result },
                )
            }
            Operation::ProjectCodexSettings { engine, workspace, edit, include_mcp, include_mcp_setup, include_plugins } if engine == self.epoch => {
                if !self.scope.is_owner() {
                    return Reply::Unavailable;
                }
                if edit.as_ref().is_some_and(|edit| !include_mcp && edit.mcp.is_some()
                    || !include_mcp_setup && edit.mcp_setup.is_some() || !include_plugins && edit.plugin.is_some()) {
                    return Reply::InvalidRequest;
                }
                self.query(
                    if include_plugins { PROJECT_PLUGINS_TIMEOUT } else { ENGINE_TIMEOUT },
                    |reply| Action::ProjectCodexSettings { workspace, edit, include_plugins, reply: Some(reply) },
                    |result| Reply::ProjectCodexSettings { result: result.map(|mut view| {
                        if !include_mcp {
                            view.mcp_servers = None;
                        }
                        if !include_mcp_setup {
                            view.mcp_setup_available = false;
                            view.mcp_added = None;
                        }
                        view
                    }) },
                )
            }
            Operation::OwnerQuota { engine, workspace, refresh } if engine == self.epoch => {
                if !self.scope.is_owner() {
                    return Reply::Unavailable;
                }
                self.query(
                    ENGINE_TIMEOUT,
                    |reply| Action::ReadOwnerQuota { workspace, refresh, reply },
                    |snapshot| Reply::OwnerQuota { snapshot },
                )
            }
            Operation::OwnerAccounts { engine, workspace, codex_request, claude_request } if engine == self.epoch => {
                if !self.scope.is_owner() {
                    return Reply::Unavailable;
                }
                if [codex_request.as_deref(), claude_request.as_deref()].into_iter().flatten()
                    .any(|id| !claude_store::is_uuid(id))
                {
                    return Reply::InvalidRequest;
                }
                self.query(
                    ENGINE_TIMEOUT,
                    |reply| Action::ReadOwnerAccounts { workspace, codex_request, claude_request, reply },
                    |view| Reply::OwnerAccounts { view },
                )
            }
            Operation::ChangeOwnerAccount { engine, workspace, request_id, change } if engine == self.epoch => {
                if !self.scope.is_owner() {
                    return Reply::Unavailable;
                }
                if !claude_store::is_uuid(&request_id)
                    || change.cancellation().is_some_and(|id| !claude_store::is_uuid(id))
                {
                    return Reply::InvalidRequest;
                }
                self.enqueue(request_id.clone(), "account", None, (workspace, change), |(workspace, change)| {
                    let (reply, receiver) = mpsc::channel();
                    (Action::ChangeOwnerAccount { workspace, request: request_id, change, reply }, Receipt::PendingSend(receiver))
                })
            }
            Operation::DraftFollowUp { engine, workspace, thread, excerpt } if engine == self.epoch => {
                if !self.scope.is_owner() {
                    return Reply::Unavailable;
                }
                if !valid_target(&thread, &workspace) || excerpt.len() > crate::engine::FOLLOW_UP_CONTEXT_LIMIT {
                    return Reply::InvalidRequest;
                }
                self.query(
                    crate::engine::FOLLOW_UP_TIMEOUT + Duration::from_secs(5),
                    |reply| Action::DraftFollowUp {
                        thread, workspace, excerpt, recipient: crate::engine::FollowUpRecipient::Owner(reply),
                    },
                    |text| Reply::FollowUpDraft { text },
                )
            }
            Operation::Compact { engine, request_id, thread, workspace } if engine == self.epoch => {
                if !claude_store::is_uuid(&request_id) || !valid_target(&thread, &workspace) {
                    return Reply::InvalidRequest;
                }
                let project = self.receipt_project(&workspace);
                self.enqueue(request_id, "compact", project, (thread, workspace), |(thread, workspace)| {
                    let (reply, receiver) = mpsc::channel();
                    (Action::CompactNativeChat { thread, workspace, reply }, Receipt::PendingSend(receiver))
                })
            }
            Operation::Goal { engine, thread, workspace, change } if engine == self.epoch => {
                if matches!(change, Some(NativeGoalChange::Start { .. })) && !self.scope.is_owner() {
                    return Reply::Unavailable;
                }
                if !valid_target(&thread, &workspace) {
                    return Reply::InvalidRequest;
                }
                self.query(
                    MODEL_TIMEOUT,
                    |reply| Action::NativeGoal { thread, workspace, change, reply },
                    |goal| Reply::Goal { goal },
                )
            }
            Operation::CreateGoalChat { engine, request_id, workspace, objective, budget, model }
                if engine == self.epoch =>
            {
                if !self.scope.is_owner() {
                    return Reply::Unavailable;
                }
                if !claude_store::is_uuid(&request_id) || !workspace.is_absolute() {
                    return Reply::InvalidRequest;
                }
                self.enqueue(
                    request_id,
                    "create_goal_chat",
                    None,
                    (workspace, objective, budget, model),
                    |(workspace, objective, budget, model)| {
                        let (reply, receiver) = mpsc::channel();
                        (
                            Action::CreateNativeGoalChat { workspace, objective, budget, model, reply },
                            Receipt::PendingGoalChat(receiver),
                        )
                    },
                )
            }
            Operation::Models {
                engine,
                thread,
                workspace,
            } if engine == self.epoch => {
                if !valid_target(&thread, &workspace) {
                    return Reply::InvalidRequest;
                }
                self.query(
                    MODEL_TIMEOUT,
                    |reply| Action::ListNativeModels {
                        thread,
                        workspace,
                        reply,
                    },
                    model_reply,
                )
            }
            Operation::ModelsForProvider {
                engine,
                workspace,
                vendor,
            } if engine == self.epoch => {
                if !workspace.is_absolute() {
                    return Reply::InvalidRequest;
                }
                self.query(
                    MODEL_TIMEOUT,
                    |reply| Action::ListNativeProviderModels {
                        workspace,
                        vendor,
                        reply,
                    },
                    model_reply,
                )
            }
            Operation::LocalOllamaModels { engine, workspace } if engine == self.epoch => {
                self.query(MODEL_TIMEOUT, |reply| Action::ListNativeLocalOllamaModels { workspace, reply },
                    |catalog| Reply::LocalOllamaCatalog { models: catalog.models, hosted: catalog.hosted })
            }
            Operation::Create {
                engine,
                request_id,
                workspace,
                vendor,
            } if engine == self.epoch => {
                self.create(request_id, workspace, vendor, None)
            }
            Operation::CreateLocalOllama { engine, request_id, workspace, model } if engine == self.epoch => {
                if !valid_target(&model, &workspace) || !crate::engine::is_local_ollama_model(&model) {
                    return Reply::InvalidRequest;
                }
                self.create(request_id, workspace, NativeVendor::OpenAI, Some(model))
            }
            Operation::ContinueLocalWithHosted { engine, request_id, review, text, attachments, effort, service_tier }
                if engine == self.epoch => {
                if review.hosted.is_none() { return Reply::InvalidRequest; }
                self.continue_reviewed(request_id, review, Prompt { text, attachments }, effort, service_tier, safety)
            }
            Operation::ContinueWithLocalOllama { engine, request_id, review, text, attachments }
                if engine == self.epoch => {
                if !review.targets_local_ollama() { return Reply::InvalidRequest; }
                self.continue_reviewed(request_id, review, Prompt { text, attachments }, None, None, safety)
            }
            Operation::ContinueWithHostedProvider { engine, request_id, review, text, attachments, effort, service_tier }
                if engine == self.epoch => {
                if !review.switches_hosted_providers() { return Reply::InvalidRequest; }
                self.continue_reviewed(request_id, review, Prompt { text, attachments }, effort, service_tier, safety)
            }
            Operation::Followup {
                engine,
                request_id,
                thread,
                workspace,
                turn_id,
                text,
                attachments,
                mode,
            } if engine == self.epoch => {
                if !claude_store::is_uuid(&request_id)
                    || !valid_target(&thread, &workspace)
                    || !valid_target(&turn_id, &workspace)
                    || (text.trim().is_empty() && attachments.is_empty())
                    || text.len() > INPUT_LIMIT
                    || attachments.len() > ATTACHMENT_LIMIT
                    || attachments.iter().any(|file| !file.is_absolute())
                {
                    return Reply::InvalidRequest;
                }
                let id = request_id.clone();
                self.enqueue(
                    request_id,
                    "followup",
                    self.receipt_project(&workspace),
                    (thread, workspace, turn_id, text, attachments, mode, safety),
                    |(thread, workspace, turn_id, text, attachments, mode, safety)| {
                        let (reply, receiver) = mpsc::channel();
                        (
                            Action::FollowupNativeThread {
                                thread,
                                workspace,
                                turn_id,
                                prompt: Prompt { text, attachments },
                                mode,
                                id,
                                safety,
                                reply,
                            },
                            Receipt::PendingSend(receiver),
                        )
                    },
                )
            }
            Operation::ChangeQueue { engine, request_id, thread, workspace, item, change }
                if engine == self.epoch =>
            {
                if !self.scope.is_owner() {
                    return Reply::Unavailable;
                }
                if !claude_store::is_uuid(&request_id)
                    || !valid_target(&thread, &workspace)
                    || !valid_target(&item, &workspace)
                {
                    return Reply::InvalidRequest;
                }
                self.enqueue(request_id, "change_queue", None, (thread, workspace, item, change, safety),
                    |(thread, workspace, item, change, safety)| {
                        let (reply, receiver) = mpsc::channel();
                        (
                            Action::ChangeNativeQueue { thread, workspace, item, change, safety, reply },
                            Receipt::PendingSend(receiver),
                        )
                    })
            }
            Operation::Stop {
                engine,
                request_id,
                thread,
                workspace,
                turn_id,
            } if engine == self.epoch => {
                if !claude_store::is_uuid(&request_id)
                    || !valid_target(&thread, &workspace)
                    || !valid_target(&turn_id, &workspace)
                {
                    return Reply::InvalidRequest;
                }
                self.enqueue(
                    request_id,
                    "stop",
                    self.receipt_project(&workspace),
                    (thread, workspace, turn_id),
                    |(thread, workspace, turn_id)| {
                        let (reply, receiver) = mpsc::channel();
                        (
                            Action::StopNativeThread { thread, workspace, turn_id, reply },
                            Receipt::PendingSend(receiver),
                        )
                    },
                )
            }
            Operation::StopSchedule { engine, schedule, due } if engine == self.epoch => {
                if schedule.trim().is_empty() || schedule.len() > 80
                    || schedule.chars().any(char::is_control) || due <= 0
                {
                    return Reply::InvalidRequest;
                }
                self.query(
                    ENGINE_TIMEOUT,
                    |reply| Action::StopScheduledRun { key: RunKey { schedule, due }, reply },
                    |()| Reply::Accepted,
                )
            }
            Operation::Automation { engine, request } if engine == self.epoch => {
                match &self.automations {
                    Some(automations) => Reply::Automation { result: automations(request) },
                    None => Reply::Unavailable,
                }
            }
            Operation::AgentWakeup { capability, wakeup } => {
                self.schedule_agent_wakeup(capability, management::AgentWakeupRequest::Timer(wakeup))
            }
            Operation::AgentMonitorWakeup { capability, wakeup } => {
                self.schedule_agent_wakeup(capability, management::AgentWakeupRequest::Monitor(wakeup))
            }
            Operation::ChatSafety { engine, .. } if engine == self.epoch => Reply::ChatSafetyUnsupported,
            Operation::SetTurnSafety { engine, workspace, thread, turn_id, safety } if engine == self.epoch => {
                if !self.scope.is_owner() {
                    return Reply::Unavailable;
                }
                if !valid_target(&thread, &workspace) || !valid_target(&turn_id, &workspace) {
                    return Reply::InvalidRequest;
                }
                self.query(
                    ENGINE_TIMEOUT,
                    |reply| Action::ChatSafety { workspace, thread, turn_id,
                        auto_approve: safety.auto_approve, guard: safety.guard, reply },
                    |()| Reply::Accepted,
                )
            }
            Operation::Resolve {
                engine,
                thread,
                workspace,
                request,
                decision,
            } if engine == self.epoch => {
                if !valid_target(&thread, &workspace) || request == 0 {
                    return Reply::InvalidRequest;
                }
                self.query(
                    ENGINE_TIMEOUT,
                    |reply| Action::ResolveNativeInteraction {
                        thread,
                        workspace,
                        request,
                        decision,
                        reply,
                    },
                    |()| Reply::Accepted,
                )
            }
            _ => Reply::EngineChanged,
        }
    }

    fn schedule_agent_wakeup(&self, capability: String, wakeup: management::AgentWakeupRequest) -> Reply {
        if self.automations.is_none() {
            return Reply::Unavailable;
        }
        if !claude_store::is_uuid(&capability) || !wakeup.valid() {
            return Reply::InvalidRequest;
        }
        self.query(
            ENGINE_TIMEOUT,
            |reply| Action::ScheduleAgentWakeup { capability, wakeup, reply },
            |result| Reply::Automation { result },
        )
    }

    fn query<T>(
        &self,
        timeout: Duration,
        action: impl FnOnce(mpsc::Sender<Result<T, NativeSendError>>) -> Action,
        success: impl FnOnce(T) -> Reply,
    ) -> Reply {
        let (reply, result) = mpsc::channel();
        if let Err(error) = (self.dispatch)(action(reply)) {
            return dispatch_reply(error);
        }
        match result.recv_timeout(timeout) {
            Ok(Ok(value)) => success(value),
            Ok(Err(error)) => error_reply(error),
            Err(_) => Reply::Unavailable,
        }
    }

    fn submit(&self, request: Submission, attachments: Vec<PathBuf>, safety: Option<ChatSafety>) -> Reply {
        if !claude_store::is_uuid(&request.request_id)
            || !valid_target(&request.thread, &request.workspace)
            || (request.text.trim().is_empty() && attachments.is_empty())
            || request.text.len() > INPUT_LIMIT
            || attachments.len() > ATTACHMENT_LIMIT
            || attachments.iter().any(|file| !file.is_absolute())
            || request.service_tier.as_deref().is_some_and(|tier| {
                !self.scope.is_owner() || !valid_target(tier, &request.workspace)
            })
        {
            return Reply::InvalidRequest;
        }
        let project = self.receipt_project(&request.workspace);
        self.enqueue(request.request_id.clone(), "send", project, (request, attachments, safety), |(request, attachments, safety)| {
            let (reply, receiver) = mpsc::channel();
            let action = Action::SendToThread {
                thread: request.thread,
                workspace: request.workspace,
                prompt: Prompt {
                    text: request.text,
                    attachments,
                },
                options: TurnOptions {
                    model: request.model,
                    effort: request.effort,
                    service_tier: request.service_tier,
                },
                safety,
                reply,
            };
            (action, Receipt::PendingSend(receiver))
        })
    }

    fn create(&self, request_id: String, workspace: PathBuf, vendor: NativeVendor, local_model: Option<String>) -> Reply {
        if !claude_store::is_uuid(&request_id) || !workspace.is_absolute() {
            return Reply::InvalidRequest;
        }
        self.enqueue(
            request_id, "create", self.receipt_project(&workspace), (workspace, vendor, local_model),
            |(workspace, vendor, local_model)| {
                let (reply, receiver) = mpsc::channel();
                (Action::CreateNativeThread { workspace, vendor, local_model, reply }, Receipt::PendingCreate(receiver))
            },
        )
    }

    fn receipt_project(&self, workspace: &Path) -> Option<PathBuf> {
        matches!(self.scope, WorkspaceScope::ProjectCatalog(_) | WorkspaceScope::LocalChatHandoff(_))
            .then(|| workspace.to_owned())
    }

    fn continue_reviewed(&self, request_id: String, review: ReviewedContext, prompt: Prompt,
        effort: Option<String>, service_tier: Option<String>, safety: Option<ChatSafety>,
    ) -> Reply {
        let Prompt { text, attachments } = prompt;
        if !self.scope.is_owner() || !claude_store::is_uuid(&request_id)
            || !valid_target(&review.source, &review.workspace) || !valid_target(&review.model, &review.workspace)
            || review.text.trim().is_empty() || review.text.len() > INPUT_LIMIT
            || (text.trim().is_empty() && attachments.is_empty()) || text.len() > INPUT_LIMIT
            || attachments.len() > ATTACHMENT_LIMIT || attachments.iter().any(|path| !path.is_absolute())
            || effort.as_ref().is_some_and(|value| !valid_target(value, &review.workspace))
            || service_tier.as_ref().is_some_and(|value| !valid_target(value, &review.workspace))
        {
            return Reply::InvalidRequest;
        }
        let kind = if review.switches_hosted_providers() {
            "continue_between_hosted_providers"
        } else if review.targets_local_ollama() {
            "continue_ollama"
        } else {
            "continue_hosted"
        };
        self.enqueue(request_id, kind, self.receipt_project(&review.workspace),
            (review, text, attachments, effort, service_tier, safety),
            |(review, text, attachments, effort, service_tier, safety)| {
                let (reply, receiver) = mpsc::channel();
                let options = TurnOptions { model: Some(review.model.clone()), effort, service_tier };
                let prompt = Prompt { text, attachments };
                (Action::ContinueReviewedOnOwner { review, prompt, options, safety, reply }, Receipt::PendingCreate(receiver))
            })
    }

    fn enqueue<T: Serialize>(
        &self,
        request_id: String,
        kind: &'static str,
        project: Option<PathBuf>,
        request: T,
        action: impl FnOnce(T) -> (Action, Receipt),
    ) -> Reply {
        let Ok(mut receipts) = self.receipts.lock() else {
            return Reply::Unavailable;
        };
        let Ok(encoded) = serde_json::to_vec(&(kind, &request)) else {
            return Reply::InvalidRequest;
        };
        let fingerprint: [u8; 32] = Sha256::digest(encoded).into();
        if let Some(entry) = receipts.entries.get_mut(&request_id) {
            return if entry.fingerprint == fingerprint {
                entry.reply()
            } else {
                Reply::InvalidRequest
            };
        }
        if receipts.entries.len() >= RECEIPT_LIMIT {
            // Retire the oldest resolved entries, keeping unresolved submissions.
            let Receipts { entries, sequence } = &mut *receipts;
            let expired = sequence.iter().find_map(|key| {
                let entry = entries.get_mut(key)?;
                (entry.reply() != Reply::Pending).then(|| key.clone())
            });
            if let Some(expired) = expired {
                receipts.entries.remove(&expired);
                receipts.sequence.retain(|key| key != &expired);
            } else {
                return Reply::Busy;
            }
        }
        let (action, state) = action(request);
        if let Err(error) = (self.dispatch)(action) {
            return dispatch_reply(error);
        }
        receipts.sequence.push_back(request_id.clone());
        receipts
            .entries
            .insert(request_id, Entry { fingerprint, state, project });
        Reply::Pending
    }
}

fn valid_target(thread: &str, workspace: &Path) -> bool {
    workspace.is_absolute()
        && !thread.is_empty()
        && thread.len() <= 128
        && !thread.chars().any(char::is_control)
}

fn dispatch_reply(error: DispatchError) -> Reply {
    match error {
        DispatchError::Busy => Reply::Busy,
        DispatchError::Unavailable => Reply::Unavailable,
    }
}

fn model_reply(catalog: NativeModelCatalog) -> Reply {
    Reply::Models { models: catalog.models, incomplete: catalog.incomplete }
}

fn error_reply(error: NativeSendError) -> Reply {
    match error {
        NativeSendError::InvalidInput => Reply::InvalidRequest,
        NativeSendError::WrongWorkspace => Reply::WrongWorkspace,
        NativeSendError::WrongProvider => Reply::WrongProvider,
        NativeSendError::Busy => Reply::Busy,
        NativeSendError::Unavailable => Reply::Unavailable,
        NativeSendError::Failed(message) => Reply::RequestFailed { message },
        NativeSendError::SkillReviewExpired => Reply::SkillReviewExpired,
    }
}

fn bind_endpoint(path: &Path) -> io::Result<UnixListener> {
    match UnixListener::bind(path) {
        Err(error) if error.kind() == io::ErrorKind::AddrInUse => {
            let original = fs::symlink_metadata(path)?;
            if !original.file_type().is_socket()
                || original.uid() != uid()
                || original.mode() & 0o077 != 0
            {
                return Err(error);
            }
            if !UnixStream::connect(path)
                .is_err_and(|probe| probe.kind() == io::ErrorKind::ConnectionRefused)
            {
                return Err(error);
            }
            let current = fs::symlink_metadata(path)?;
            if current.dev() != original.dev() || current.ino() != original.ino() {
                return Err(error);
            }
            fs::remove_file(path)?;
            UnixListener::bind(path)
        }
        result => result,
    }
}

fn check_parent(path: &Path) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|dir| dir.is_absolute())
        .ok_or_else(denied)?;
    let metadata = fs::symlink_metadata(parent)?;
    if !metadata.is_dir()
        || metadata.uid() != uid()
        || metadata.mode() & 0o077 != 0
        || parent.canonicalize()? != parent
    {
        return Err(denied());
    }
    Ok(())
}

fn prepare(stream: &UnixStream) -> io::Result<()> {
    if peer_uid(stream)? != uid() {
        return Err(denied());
    }
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(IO_TIMEOUT))?;
    stream.set_write_timeout(Some(IO_TIMEOUT))
}

pub(crate) fn peer_connected(stream: &UnixStream) -> bool {
    let mut byte = 0_u8;
    let received = unsafe {
        libc::recv(stream.as_raw_fd(), (&mut byte as *mut u8).cast(), 1, libc::MSG_PEEK | libc::MSG_DONTWAIT)
    };
    received > 0 || (received < 0 && io::Error::last_os_error().kind() == io::ErrorKind::WouldBlock)
}

#[cfg(target_os = "macos")]
fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    let mut peer = 0;
    let mut group = 0;
    if unsafe { libc::getpeereid(stream.as_raw_fd(), &mut peer, &mut group) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(peer)
}

#[cfg(target_os = "linux")]
fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    let mut credentials = std::mem::MaybeUninit::<libc::ucred>::uninit();
    let mut length = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let result = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            credentials.as_mut_ptr().cast(),
            &mut length,
        )
    };
    if result != 0 || length as usize != std::mem::size_of::<libc::ucred>() {
        return Err(denied());
    }
    Ok(unsafe { credentials.assume_init() }.uid)
}

fn uid() -> u32 {
    unsafe { libc::geteuid() }
}

fn denied() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "Kraken desktop bridge requires the owning account",
    )
}

pub(crate) fn read_frame<T: for<'a> Deserialize<'a>>(stream: &mut UnixStream) -> io::Result<T> {
    read_frame_from(&mut BufReader::new(stream))
}

pub(crate) fn read_frame_from<T: for<'a> Deserialize<'a>>(reader: &mut impl BufRead) -> io::Result<T> {
    decode_frame(&read_frame_bytes(reader, MAX_FRAME)?)
}

fn read_request(stream: &mut UnixStream, packages_allowed: bool) -> io::Result<Request> {
    let limit = if packages_allowed { OWNER_PACKAGE_FRAME } else { MAX_FRAME };
    let bytes = read_frame_bytes(&mut BufReader::new(stream), limit)?;
    let request: Request = decode_frame(&bytes)?;
    if bytes.len() as u64 > MAX_FRAME && !request.operation.carries_skill_package() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "Invalid Kraken desktop request"));
    }
    Ok(request)
}

fn read_frame_bytes(reader: &mut impl BufRead, limit: u64) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let count = reader.take(limit + 1).read_until(b'\n', &mut bytes)?;
    if count == 0 {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "The Kraken desktop bridge closed before sending a frame"));
    }
    if count as u64 > limit || bytes.last() != Some(&b'\n') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid Kraken desktop frame",
        ));
    }
    Ok(bytes)
}

fn decode_frame<T: for<'a> Deserialize<'a>>(bytes: &[u8]) -> io::Result<T> {
    serde_json::from_slice(bytes).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "Could not decode Kraken desktop frame",
        )
    })
}

pub(crate) fn write_frame<T: Serialize>(stream: &mut UnixStream, value: &T) -> io::Result<()> {
    write_frame_with_limit(stream, value, MAX_FRAME)
}

fn write_frame_with_limit<T: Serialize>(stream: &mut UnixStream, value: &T, limit: u64) -> io::Result<()> {
    let mut bytes = serde_json::to_vec(value)?;
    bytes.push(b'\n');
    if bytes.len() as u64 > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Kraken desktop frame exceeds limit",
        ));
    }
    stream.write_all(&bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::DirBuilderExt;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> io::Result<Self> {
            let path = Path::new("/tmp")
                .canonicalize()?
                .join(format!("kraken-bridge-{}", claude_store::new_session_id()?));
            fs::DirBuilder::new().mode(0o700).create(&path)?;
            Ok(Self(path))
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn paired_claude_submission_keeps_its_read_timeout() -> io::Result<()> {
        let work = Scratch::new()?;
        let path = work.0.join("engine.sock");
        let listener = UnixListener::bind(&path)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        let key: chat_control::Key = serde_json::from_value(serde_json::json!("a".repeat(64)))?;
        let peer = thread::spawn(move || -> io::Result<()> {
            let (mut stream, _) = listener.accept()?;
            let request: Request = read_frame(&mut stream)?;
            assert!(matches!(request.operation, Operation::FromFrontend { command, .. }
                if matches!(*command, Operation::SubmitPrompt { .. })));
            thread::sleep(IO_TIMEOUT + Duration::from_millis(500));
            write_frame(&mut stream, &Reply::Accepted)
        });
        let result = call_from(&path, &key, Operation::SubmitPrompt {
            engine: "fixture".into(),
            submission: Submission {
                request_id: claude_store::new_session_id()?,
                workspace: work.0.clone(),
                thread: claude_store::thread_id(&claude_store::new_session_id()?),
                text: "Fixture prompt".into(),
                model: None,
                effort: None,
                service_tier: None,
            },
            attachments: Vec::new(),
        });
        let replied = peer.join().expect("fixture peer");
        assert_eq!(result?, Reply::Accepted);
        replied
    }

    #[test]
    fn retries_observe_the_original_engine_call() -> io::Result<()> {
        let work = Scratch::new()?;
        let path = work.0.join("engine.sock");
        let (sent, expected) = mpsc::sync_channel(1);
        let bridge = DesktopBridge::bind(&path, move |action| {
            sent.try_send(action).map_err(|_| DispatchError::Busy)
        })?;
        let Reply::Hello { engine } = call(&path, Operation::Hello)? else {
            panic!("missing engine handshake")
        };
        let submission = Submission {
            request_id: claude_store::new_session_id()?,
            workspace: work.0.clone(),
            thread: "test-native-thread".into(),
            text: "Continue this chat".into(),
            model: None,
            effort: None,
            service_tier: None,
        };
        let send = || Operation::Submit {
            engine: engine.clone(),
            submission: submission.clone(),
        };
        assert_eq!(call(&path, send())?, Reply::Pending);
        assert_eq!(call(&path, send())?, Reply::Pending);

        let Action::SendToThread {
            thread,
            workspace,
            prompt,
            reply,
            ..
        } = expected.recv_timeout(Duration::from_secs(1)).unwrap()
        else {
            panic!("wrong action")
        };
        assert_eq!(thread, submission.thread);
        assert_eq!(workspace, submission.workspace);
        assert_eq!(prompt.text, submission.text);
        reply.send(Ok(())).unwrap();
        assert_eq!(
            call(
                &path,
                Operation::Receipt {
                    engine: engine.clone(),
                    request_id: submission.request_id.clone()
                }
            )?,
            Reply::Accepted
        );
        assert_eq!(call(&path, send())?, Reply::Accepted);
        assert!(expected.try_recv().is_err());

        let mut changed = submission.clone();
        changed.text = "Different text".into();
        assert_eq!(
            call(
                &path,
                Operation::Submit {
                    engine: engine.clone(),
                    submission: changed
                }
            )?,
            Reply::InvalidRequest
        );
        drop(bridge);
        assert!(!path.exists());
        let _replacement = DesktopBridge::bind(&path, |_| panic!("unmatched engine generation"))?;
        assert_eq!(call(&path, send())?, Reply::EngineChanged);
        Ok(())
    }

    #[test]
    fn stop_retries_keep_the_exact_turn_and_share_a_receipt() -> io::Result<()> {
        let work = Scratch::new()?;
        let path = work.0.join("engine.sock");
        let (sent, actions) = mpsc::sync_channel(2);
        let _bridge = DesktopBridge::bind(&path, move |action| {
            sent.try_send(action).map_err(|_| DispatchError::Busy)
        })?;
        let Reply::Hello { engine } = call(&path, Operation::Hello)? else {
            panic!("missing engine handshake")
        };
        let request_id = claude_store::new_session_id()?;
        let stop = |turn: &str| Operation::Stop {
            engine: engine.clone(),
            request_id: request_id.clone(),
            thread: "fixture-thread".into(),
            workspace: work.0.clone(),
            turn_id: turn.into(),
        };
        assert_eq!(call(&path, stop("original-turn"))?, Reply::Pending);
        assert_eq!(call(&path, stop("original-turn"))?, Reply::Pending);
        assert_eq!(call(&path, stop("replacement-turn"))?, Reply::InvalidRequest);
        let Action::StopNativeThread { turn_id, reply, .. } =
            actions.recv_timeout(Duration::from_secs(1)).unwrap()
        else {
            panic!("wrong action")
        };
        assert_eq!(turn_id, "original-turn");
        reply.send(Ok(())).unwrap();
        assert_eq!(call(&path, stop("original-turn"))?, Reply::Accepted);
        assert!(actions.try_recv().is_err());
        Ok(())
    }

    #[test]
    fn create_receipt_has_one_provider_thread_per_request() -> io::Result<()> {
        let work = Scratch::new()?;
        let path = work.0.join("engine.sock");
        let (send, actions) = mpsc::sync_channel(1);
        let _bridge = DesktopBridge::bind(&path, move |action| {
            send.try_send(action).map_err(|_| DispatchError::Busy)
        })?;
        let Reply::Hello { engine } = call(&path, Operation::Hello)? else {
            panic!("missing engine handshake")
        };
        let request_id = claude_store::new_session_id()?;
        let create = |vendor| Operation::Create {
            engine: engine.clone(),
            request_id: request_id.clone(),
            workspace: work.0.clone(),
            vendor,
        };
        assert_eq!(call(&path, create(NativeVendor::OpenAI))?, Reply::Pending);
        assert_eq!(call(&path, create(NativeVendor::OpenAI))?, Reply::Pending);
        assert_eq!(
            call(&path, create(NativeVendor::Anthropic))?,
            Reply::InvalidRequest
        );
        let Action::CreateNativeThread {
            workspace,
            vendor,
            local_model,
            reply,
        } = actions.recv_timeout(Duration::from_secs(1)).unwrap()
        else {
            panic!("expected to dispatch a provider creation")
        };
        assert!(local_model.is_none());
        assert_eq!(workspace, work.0);
        assert_eq!(vendor, NativeVendor::OpenAI);
        reply.send(Ok("one-native-thread".into())).unwrap();
        let completed = Reply::Created {
            thread: "one-native-thread".into(),
        };
        assert_eq!(
            call(
                &path,
                Operation::Receipt {
                    engine: engine.clone(),
                    request_id: request_id.clone(),
                }
            )?,
            completed
        );
        assert_eq!(call(&path, create(NativeVendor::OpenAI))?, completed);
        let create_local = |request_id, model: &str| Operation::CreateLocalOllama {
            engine: engine.clone(), request_id, workspace: work.0.clone(), model: model.into(),
        };
        let model = "ollama/qwen2.5:0.5b";
        assert_eq!(call(&path, create_local(request_id, model))?, Reply::InvalidRequest);
        let local_id = claude_store::new_session_id()?;
        assert_eq!(call(&path, create_local(local_id.clone(), model))?, Reply::Pending);
        assert_eq!(call(&path, create_local(local_id.clone(), model))?, Reply::Pending);
        assert_eq!(call(&path, create_local(local_id.clone(), "ollama/different"))?, Reply::InvalidRequest);
        let Action::CreateNativeThread { workspace, vendor, local_model, reply } =
            actions.recv_timeout(Duration::from_secs(1)).unwrap() else { panic!("missing local creation") };
        assert_eq!(workspace, work.0);
        assert_eq!(vendor, NativeVendor::OpenAI);
        assert_eq!(local_model.as_deref(), Some(model));
        reply.send(Ok("one-local-thread".into())).unwrap();
        assert_eq!(call(&path, create_local(local_id, model))?, Reply::Created { thread: "one-local-thread".into() });
        assert_eq!(
            call(
                &path,
                Operation::Create {
                    engine,
                    request_id: claude_store::new_session_id()?,
                    workspace: "relative/path".into(),
                    vendor: NativeVendor::OpenAI,
                }
            )?,
            Reply::InvalidRequest
        );
        assert!(actions.try_recv().is_err());
        Ok(())
    }

    #[test]
    fn refuses_shared_parent_and_unrelated_endpoints() -> io::Result<()> {
        let work = Scratch::new()?;
        let public = work.0.join("public");
        fs::DirBuilder::new().mode(0o755).create(&public)?;
        assert_eq!(
            DesktopBridge::bind(&public.join("engine.sock"), |_| Ok(()))
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        let file = work.0.join("engine.sock");
        fs::write(&file, "different service")?;
        assert_eq!(
            call(&file, Operation::Hello).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        Ok(())
    }

    #[test]
    fn interrupted_accepts_recover_and_terminal_errors_escape() -> io::Result<()> {
        let work = Scratch::new()?;
        let path = work.0.join("engine.sock");
        let listener = UnixListener::bind(&path)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        listener.set_nonblocking(true)?;
        let (fatal, fail) = mpsc::channel();
        let dispatcher = Arc::new(Dispatcher {
            epoch: "fixture-engine".into(),
            dispatch: Box::new(|_| panic!("hello needs no engine action")),
            receipts: Mutex::new(Receipts::default()),
            automations: None,
            scope: WorkspaceScope::EngineManaged,
            chat_staging: path.with_extension("chat-staging"),
            catalog_publications: AtomicU64::new(0),
        });
        let worker = thread::spawn(move || {
            let mut errors = [libc::EINTR, libc::ECONNABORTED, libc::ENOBUFS].into_iter();
            accept(
                || {
                    if let Some(errno) = errors.next() {
                        return Err(io::Error::from_raw_os_error(errno));
                    }
                    if !matches!(fail.try_recv(), Err(mpsc::TryRecvError::Empty)) {
                        return Err(io::Error::from_raw_os_error(libc::EINVAL));
                    }
                    listener.accept().map(|(stream, _)| stream)
                },
                dispatcher,
                &Arc::new(AtomicBool::new(false)),
                &Arc::new(AtomicUsize::new(0)),
            )
        });
        assert_eq!(
            call(&path, Operation::Hello)?,
            Reply::Hello { engine: "fixture-engine".into() }
        );
        fatal.send(()).unwrap();
        assert_eq!(
            worker.join().unwrap().unwrap_err().raw_os_error(),
            Some(libc::EINVAL)
        );
        Ok(())
    }

    #[test]
    fn full_dispatch_and_disconnected_engine_have_distinct_replies() -> io::Result<()> {
        use crate::engine::Engine;

        let work = Scratch::new()?;
        let path = work.0.join("engine.sock");
        let provider = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake_server.py");
        let engine = Engine::launch(provider, work.0.clone())?;
        let remote = engine.remote_sender();
        let queue_full = Arc::new(AtomicBool::new(true));
        let full = Arc::clone(&queue_full);
        let _bridge = DesktopBridge::bind(&path, move |action| {
            if full.load(Ordering::Acquire) {
                Err(DispatchError::Busy)
            } else {
                remote(action)
            }
        })?;
        let Reply::Hello { engine: epoch } = call(&path, Operation::Hello)? else {
            panic!("missing engine handshake")
        };
        let request_id = claude_store::new_session_id()?;
        let inspect = || Operation::Inspect {
            engine: epoch.clone(),
            thread: "fixture-thread".into(),
            workspace: work.0.clone(),
        };
        let stop = || Operation::Stop {
            engine: epoch.clone(),
            request_id: request_id.clone(),
            thread: "fixture-thread".into(),
            workspace: work.0.clone(),
            turn_id: "fixture-turn".into(),
        };
        assert_eq!(call(&path, inspect())?, Reply::Busy);
        assert_eq!(call(&path, stop())?, Reply::Busy);
        engine.stop();
        queue_full.store(false, Ordering::Release);
        assert_eq!(call(&path, inspect())?, Reply::Unavailable);
        assert_eq!(call(&path, stop())?, Reply::Unavailable);
        assert_eq!(
            call(&path, Operation::Receipt { engine: epoch, request_id })?,
            Reply::UnknownRequest
        );
        Ok(())
    }

    #[test]
    fn saturated_phone_request_does_not_cancel_a_pending_desktop_prompt() -> io::Result<()> {
        use crate::engine::{Engine, Event};
        use std::time::Instant;

        let work = Scratch::new()?;
        let provider = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake_server.py");
        let engine = Engine::launch(provider, work.0.clone())?;
        let path = work.0.join("engine.sock");
        let _bridge = DesktopBridge::bind(&path, engine.remote_sender())?;
        engine.send(Action::Resume("fixture-older".into())).unwrap();
        loop {
            match engine.events.recv_timeout(Duration::from_secs(5)).unwrap() {
                Event::History { thread, .. } if thread == "fixture-older" => break,
                Event::Finished(message) | Event::Failure(message) => panic!("{message}"),
                _ => {}
            }
        }
        engine.send(Action::Send {
            workspace: work.0.clone(),
            prompt: "Hold the desktop acknowledgement.".into(),
            options: TurnOptions::default(),
        }).unwrap();
        for _ in 0..7 {
            engine.send(Action::ListModels).unwrap();
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while !work.0.join("requests-held").exists() {
            assert!(Instant::now() < deadline, "fixture did not saturate the App Server queue");
            thread::sleep(POLL_DELAY);
        }
        let Reply::Hello { engine: epoch } = call(&path, Operation::Hello)? else {
            panic!("missing engine handshake")
        };
        let request_id = claude_store::new_session_id()?;
        let mut reply = call(&path, Operation::Submit {
            engine: epoch.clone(),
            submission: Submission {
                request_id: request_id.clone(), workspace: work.0.clone(),
                thread: "fixture-thread".into(), text: "Send from the phone.".into(),
                model: None, effort: None,
                service_tier: None,
            },
        })?;
        while reply == Reply::Pending {
            assert!(Instant::now() < deadline, "phone receipt stayed pending");
            reply = call(&path, Operation::Receipt {
                engine: epoch.clone(), request_id: request_id.clone(),
            })?;
        }
        assert_eq!(reply, Reply::Busy);
        fs::write(work.0.join("release-requests"), [])?;
        let mut accepted = false;
        let mut replied = false;
        loop {
            match engine.events.recv_timeout(Duration::from_secs(5)).unwrap() {
                Event::Finished(message) | Event::TurnStartFailed { message, .. } => {
                    panic!("phone rejection reached the desktop composer: {message}");
                }
                Event::TurnAccepted { thread } if thread == "fixture-older" => accepted = true,
                Event::Delta { thread, text, .. } if thread == "fixture-older" => {
                    replied |= text == "The original desktop request finished.";
                }
                Event::TurnFinished { thread, status, .. } if thread == "fixture-older" => {
                    assert_eq!(status, "Ready");
                    break;
                }
                _ => {}
            }
        }
        assert!(accepted && replied);
        engine.stop();
        Ok(())
    }

    #[test]
    fn catalog_preserves_pages_and_marks_incomplete_results() -> io::Result<()> {
        use crate::engine::Engine;

        let work = Scratch::new()?;
        let provider = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake_server.py");
        for (case, count, expected_incomplete) in [
            ("catalog-limit", 4, true), ("catalog-repeat", 2, true), ("catalog-terminal", 4, false),
        ] {
            let workspace = work.0.join(case);
            fs::create_dir(&workspace)?;
            let engine = Engine::launch(provider.clone(), workspace.clone())?;
            let path = work.0.join(format!("{case}.sock"));
            let _bridge = DesktopBridge::bind(&path, engine.remote_sender())?;
            let Reply::Hello { engine: epoch } = call(&path, Operation::Hello)? else {
                panic!("missing engine handshake")
            };
            let Reply::Models { models, incomplete } = call(&path, Operation::ModelsForProvider {
                engine: epoch, workspace, vendor: NativeVendor::OpenAI,
            })? else {
                panic!("missing {case} model catalog");
            };
            assert_eq!(incomplete, expected_incomplete, "{case}");
            assert_eq!(models.into_iter().map(|model| model.id).collect::<Vec<_>>(),
                (1..=count).map(|page| format!("fixture-{page}")).collect::<Vec<_>>(), "{case}");
            engine.stop();
        }
        Ok(())
    }

    #[test]
    fn desktop_bridge_follows_the_saved_project_catalog() -> io::Result<()> {
        use crate::engine::{ClaudeSetup, Engine};
        use crate::projects::{ProjectBook, write_private};
        use std::time::Instant;

        let work = Scratch::new()?;
        let primary = work.0.join("primary");
        let added = work.0.join("added");
        let alias = work.0.join("alias");
        let claude = work.0.join("claude");
        for folder in [&primary, &added, &claude] {
            fs::create_dir(folder)?;
        }
        std::os::unix::fs::symlink(&primary, &alias)?;
        let projects = work.0.join("projects.json");
        let mut book = ProjectBook::open(Some(projects.clone()), primary.clone(), true)?;
        book.select(&primary)?;
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
        let engine = Engine::launch_with_project_catalog(
            fixtures.join("fake_server.py"), primary.clone(),
            Some(ClaudeSetup {
                binary: fixtures.join("fake_claude.py"),
                config_dir: Some(claude),
            }),
            None,
            None,
            Some(projects.clone()),
        )?;
        let path = work.0.join("engine.sock");
        let _bridge = DesktopBridge::bind_for_project_catalog(&path, projects.clone(), engine.remote_sender())?;
        let Reply::Hello { engine: epoch } = call(&path, Operation::Hello)? else {
            panic!("missing engine handshake");
        };
        let catalog = |workspace: &Path| {
            call(&path, Operation::Catalog {
                engine: epoch.clone(),
                query: ThreadQuery {
                    workspace: workspace.to_owned(),
                    search: String::new(),
                    archived: false,
                    pinned_only: false,
                    cursor: None,
                },
            })
        };
        let create = |workspace: &Path, vendor, request_id: &str| {
            call(&path, Operation::Create {
                engine: epoch.clone(), request_id: request_id.into(),
                workspace: workspace.to_owned(), vendor,
            })
        };
        let receipt = |request_id: &str| {
            call(&path, Operation::Receipt { engine: epoch.clone(), request_id: request_id.into() })
        };
        let inspect = |workspace: &Path, thread: &str| {
            call(&path, Operation::Inspect {
                engine: epoch.clone(), thread: thread.into(), workspace: workspace.to_owned(),
            })
        };
        assert!(matches!(catalog(&primary)?, Reply::Catalog { .. }));
        assert_eq!(catalog(&added)?, Reply::WrongWorkspace);
        assert_eq!(catalog(&alias)?, Reply::WrongWorkspace);
        assert_eq!(call(&path, Operation::OwnerHello { workspace: primary.clone() })?, Reply::Unavailable);
        assert_eq!(call(&path, Operation::ChatPermissions {
            engine: epoch.clone(), workspace: primary.clone(),
            thread: "fixture-thread".into(), profile: None,
        })?, Reply::Unavailable);
        assert_eq!(call(&path, Operation::ProjectCodexSettings {
            engine: epoch.clone(), workspace: primary.clone(), edit: None, include_mcp: true, include_plugins: false, include_mcp_setup: true,
        })?, Reply::Unavailable);
        for vendor in [NativeVendor::OpenAI, NativeVendor::Anthropic] {
            assert_eq!(create(&added, vendor, &claude_store::new_session_id()?)?, Reply::WrongWorkspace);
        }

        book.select(&added)?;
        let mut admitted = Vec::new();
        for vendor in [NativeVendor::OpenAI, NativeVendor::Anthropic] {
            let id = claude_store::new_session_id()?;
            assert_eq!(create(&added, vendor, &id)?, Reply::Pending);
            let deadline = Instant::now() + Duration::from_secs(5);
            let thread = loop {
                match receipt(&id)? {
                    Reply::Created { thread } => break thread,
                    Reply::Pending if Instant::now() < deadline => thread::sleep(POLL_DELAY),
                    reply => panic!("could not create a chat in the saved project: {reply:?}"),
                }
            };
            assert_eq!(claude_store::is_thread(&thread), vendor == NativeVendor::Anthropic);
            assert!(matches!(inspect(&added, &thread)?, Reply::NativeView { .. }));
            assert_eq!(inspect(&primary, &thread)?, Reply::WrongWorkspace);
            admitted.push((id, thread));
        }

        let (reply, result) = mpsc::channel();
        engine.send(Action::SendToThread {
            thread: "fixture-project-authorization".into(), workspace: primary.clone(),
            prompt: "Review the saved project.".into(), options: TurnOptions::default(), safety: None, reply,
        }).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !primary.join(".fixture-authorization-read").exists() {
            assert!(Instant::now() < deadline, "provider did not start the thread read");
            thread::sleep(POLL_DELAY);
        }
        write_private(&projects, &serde_json::to_vec(&serde_json::json!({
            "selected": added, "projects": [{"folder": added, "name": "Added"}],
        }))?)?;
        fs::write(primary.join(".fixture-authorization-resume"), [])?;
        assert_eq!(result.recv_timeout(Duration::from_secs(5)).unwrap(), Err(NativeSendError::WrongWorkspace));

        write_private(&projects, &serde_json::to_vec(&serde_json::json!({
            "selected": primary, "projects": [{"folder": primary, "name": "Primary"}],
        }))?)?;
        for (id, thread) in admitted {
            assert_eq!(inspect(&added, &thread)?, Reply::WrongWorkspace);
            assert_eq!(receipt(&id)?, Reply::WrongWorkspace);
        }
        assert!(matches!(catalog(&primary)?, Reply::Catalog { .. }));
        fs::remove_file(&projects)?;
        assert_eq!(catalog(&primary)?, Reply::WrongWorkspace);
        engine.stop();
        Ok(())
    }

    #[test]
    fn a_connected_peer_can_write_after_accept() -> io::Result<()> {
        let work = Scratch::new()?;
        let path = work.0.join("engine.sock");
        let _bridge = DesktopBridge::bind(&path, |_| Ok(()))?;
        let mut stream = UnixStream::connect(&path)?;
        thread::sleep(POLL_DELAY * 4);
        write_frame(
            &mut stream,
            &Request {
                version: VERSION,
                operation: Operation::Hello,
            },
        )?;
        assert!(matches!(
            read_frame::<Reply>(&mut stream)?,
            Reply::Hello { .. }
        ));
        Ok(())
    }
}
