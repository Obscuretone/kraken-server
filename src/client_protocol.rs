//! Kraken-owned v1 client messages. Provider IDs and stdio payloads stay in the engine.

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(try_from = "u32", into = "u32")]
pub enum Version {
    V1,
}

impl TryFrom<u32> for Version {
    type Error = &'static str;

    fn try_from(value: u32) -> Result<Self, Self::Error> {
        match value {
            1 => Ok(Self::V1),
            _ => Err("unsupported Kraken client protocol version"),
        }
    }
}

impl From<Version> for u32 {
    fn from(Version::V1: Version) -> Self {
        1
    }
}

/// Zero means no events have been applied. Values are exact in browser JavaScript.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(try_from = "u64", into = "u64")]
pub struct Sequence(u64);

impl Sequence {
    pub const ZERO: Self = Self(0);
    pub const MAX: u64 = (1 << 53) - 1;
}

impl TryFrom<u64> for Sequence {
    type Error = &'static str;

    fn try_from(value: u64) -> Result<Self, Self::Error> {
        (value <= Self::MAX)
            .then_some(Self(value))
            .ok_or("Kraken event sequence is outside the JSON safe integer range")
    }
}

impl From<Sequence> for u64 {
    fn from(value: Sequence) -> Self {
        value.0
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Position {
    pub stream_id: String,
    pub sequence: Sequence,
}

/// One allocator per chat. A caller restoring a stream supplies its last assigned position.
pub struct ChatSequence {
    chat_id: String,
    through: Position,
}

impl ChatSequence {
    pub fn new(chat_id: String, through: Position) -> Self {
        Self { chat_id, through }
    }

    pub fn position(&self) -> &Position {
        &self.through
    }

    /// Returns `None` at exhaustion, leaving the last position intact.
    pub fn next_event(&mut self, update: ChatUpdate) -> Option<ChatEvent> {
        self.through.sequence = Sequence::try_from(self.through.sequence.0 + 1).ok()?;
        Some(ChatEvent {
            chat_id: self.chat_id.clone(),
            position: self.through.clone(),
            update,
        })
    }
}

#[derive(Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Request {
    pub version: Version,
    pub request_id: String,
    pub command: Command,
}

#[derive(Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Command {
    DescribeInstallation,
    IdentifyFrontend { identity: crate::chat_control::Identity },
    ChatControl { chat_id: String, change: crate::chat_control::Change },
    OperationWindow,
    ExecuteOnce {
        window: String,
        operation_id: String,
        command: Box<Command>,
    },
    PushSettings {
        endpoint: Option<PushEndpoint>,
    },
    SubscribePush {
        subscription: PushSubscription,
    },
    UnsubscribePush {
        endpoint: PushEndpoint,
    },
    ListProjects,
    ListChats {
        project_id: String,
        cursor: Option<String>,
    },
    ListProjectModels {
        project_id: String,
    },
    CreateChat {
        project_id: String,
        vendor: ChatVendor,
    },
    ListChatHistory {
        chat_id: String,
        before: Option<String>,
    },
    OpenChat {
        chat_id: String,
        after: Option<Position>,
    },
    ListChatMoveTargets { chat_id: String },
    ReviewChatMove { chat_id: String, destination_project_id: String },
    ConfirmChatMove { chat_id: String, review_id: String },
    CancelChatMove { chat_id: String, review_id: String },
    ListModels {
        chat_id: String,
    },
    ReadGoal {
        chat_id: String,
    },
    ChangeGoal {
        chat_id: String,
        change: GoalChange,
    },
    BeginAttachments {
        chat_id: String,
    },
    UploadAttachment {
        chat_id: String,
        id: String,
        name: String,
        size: u64,
        offset: u64,
        data: String,
    },
    Send {
        chat_id: String,
        text: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<String>,
    },
    Stop {
        chat_id: String,
        turn_id: String,
    },
    Queue {
        chat_id: String,
        text: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<String>,
    },
    Steer {
        chat_id: String,
        turn_id: String,
        text: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<String>,
    },
    ReviewNativeSkills {
        chat_id: String,
        text: String,
        action: NativeSkillAction,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<String>,
    },
    SubmitReviewedSkills {
        chat_id: String,
        challenge: String,
        text: String,
        answers: Vec<NativeSkillAnswer>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<String>,
    },
    CancelSkillReview {
        chat_id: String,
        challenge: String,
    },
    AnswerApproval {
        chat_id: String,
        approval_id: String,
        decision: ApprovalDecision,
    },
    AnswerNativeInteraction {
        chat_id: String,
        request: u64,
        #[serde(default)]
        interaction_id: String,
        decision: NativeDecision,
    },
    ChangeModel {
        chat_id: String,
        model: ModelSelection,
    },
}

#[derive(Clone, Deserialize, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct PushEndpoint(pub String);

impl std::fmt::Debug for PushEndpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PushEndpoint([redacted])")
    }
}

#[derive(Clone, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PushSubscription {
    pub endpoint: PushEndpoint,
    pub p256dh: String,
    pub auth: String,
}

impl std::fmt::Debug for PushSubscription {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PushSubscription([redacted])")
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NativeSkillChoice {
    AllowOnce,
    Remember,
    Skip,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NativeSkillAnswer {
    pub id: usize,
    pub choice: NativeSkillChoice,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum NativeSkillAction {
    Send,
    Queue { turn_id: String },
    Steer { turn_id: String },
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NativeSkillQuestion {
    pub id: usize,
    pub name: String,
    pub connections: Vec<String>,
    pub can_remember: bool,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ChatVendor {
    OpenAi,
    Anthropic,
}

#[derive(Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum GoalChange {
    Pause { revision: String },
    Stop { revision: String, turn_id: String },
}

impl GoalChange {
    pub fn revision_mut(&mut self) -> &mut String {
        match self {
            Self::Pause { revision } | Self::Stop { revision, .. } => revision,
        }
    }
}

#[derive(Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct GoalView {
    pub objective: String,
    pub status: String,
    pub revision: Option<String>,
    pub turn_id: Option<String>,
}

#[derive(Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerFrame {
    Reply {
        version: Version,
        request_id: String,
        result: Reply,
    },
    Error {
        version: Version,
        request_id: String,
        code: ErrorCode,
        message: String,
    },
    Event {
        version: Version,
        event: ChatEvent,
    },
}

#[derive(Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Reply {
    ChatControl { status: crate::chat_control::Status },
    Installation {
        installation_id: String,
        name: String,
        online: bool,
    },
    OperationWindow {
        window: String,
    },
    PushSettings {
        public_key: Option<String>,
        subscribed: bool,
    },
    Projects {
        projects: Vec<Project>,
    },
    Chats {
        chats: Vec<Chat>,
        next_cursor: Option<String>,
    },
    ChatCreated {
        chat_id: String,
    },
    ChatHistory {
        items: Vec<Item>,
        next_cursor: Option<String>,
    },
    Opened {
        chat_id: String,
        through: Position,
        sync: OpenSync,
    },
    ChatMoveTargets {
        projects: Vec<Project>,
        pending: Option<ChatMoveReview>,
    },
    ChatMoveReviewed { review: ChatMoveReview },
    ChatMoved { chat_id: String, project_id: String, execution_key: String },
    Models {
        models: Vec<ModelChoice>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        incomplete: bool,
    },
    Goal {
        goal: Option<GoalView>,
    },
    TurnAccepted {
        turn_id: String,
    },
    Queued {
        queue_id: String,
    },
    SkillReview {
        challenge: String,
        skills: Vec<NativeSkillQuestion>,
    },
    Accepted,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ChatMoveReview {
    pub review_id: String,
    pub title: String,
    pub source: String,
    pub destination: String,
    pub provider: String,
    pub bytes: u64,
    pub checkpoints: usize,
    pub images: usize,
    pub confirmed: bool,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    InvalidRequest,
    NotFound,
    Conflict,
    Unsupported,
    Unavailable,
    OutcomeUnknown,
    DevicePending,
    DeviceRevoked,
    Internal,
}

#[derive(Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum OpenSync {
    Snapshot(Box<ChatSnapshot>),
    Replay,
}

#[derive(Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct ChatSnapshot {
    pub chat: Chat,
    pub items: Vec<Item>,
    pub transcript_truncated: bool,
    pub turn: Option<Turn>,
    pub pending_approvals: Vec<Approval>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_interaction: Option<BoundNativeInteraction>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    pub quota: Vec<QuotaWindow>,
    pub queue: Vec<QueueItem>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub queue_truncated: bool,
    pub model: Option<ModelSelection>,
}

#[derive(Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Project {
    pub project_id: String,
    pub title: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Chat {
    pub chat_id: String,
    pub project_id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub read_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution: Option<ChatExecution>,
}

/// An opaque Codex chat identity shared across moves. Chat IDs still address
/// the chat in the workspace that returned this row.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct ChatExecution {
    pub key: String,
    pub state: crate::engine::CodexCatalogHandoff,
}

#[cfg(test)]
#[test]
fn writable_chat_preserves_the_v1_wire_shape() {
    let old_wire = serde_json::json!({
        "chat_id": "chat-id",
        "project_id": "project-id",
        "title": "Chat"
    });
    let mut chat: Chat = serde_json::from_value(old_wire.clone()).unwrap();
    assert!(!chat.read_only);
    assert_eq!(serde_json::to_value(&chat).unwrap(), old_wire);
    chat.read_only = true;
    assert_eq!(serde_json::to_value(&chat).unwrap()["read_only"], true);
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct ModelChoice {
    pub model_id: String,
    pub label: String,
    pub provider_label: String,
    pub efforts: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct ModelSelection {
    pub model_id: String,
    pub effort: Option<String>,
}

#[derive(Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct ChatEvent {
    pub chat_id: String,
    #[serde(deserialize_with = "event_position")]
    pub position: Position,
    pub update: ChatUpdate,
}

fn event_position<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Position, D::Error> {
    let position = Position::deserialize(deserializer)?;
    if position.sequence == Sequence::ZERO {
        return Err(serde::de::Error::custom(
            "Kraken event sequence starts at 1",
        ));
    }
    Ok(position)
}

#[derive(Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ChatUpdate {
    ChatTitleChanged {
        title: String,
    },
    ChatExecutionChanged {
        read_only: bool,
        execution: ChatExecution,
    },
    ItemUpserted {
        item: Item,
    },
    TextDelta {
        item_id: String,
        append: String,
    },
    TurnChanged {
        turn: Turn,
    },
    ApprovalRequested {
        approval: Approval,
    },
    ApprovalResolved {
        approval_id: String,
        resolution: ApprovalResolution,
    },
    NativeInteractionChanged {
        interaction: Option<BoundNativeInteraction>,
    },
    QuotaChanged {
        quota: Vec<QuotaWindow>,
    },
    QueueChanged {
        queue: Vec<QueueItem>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        truncated: bool,
    },
    PlanChanged {
        plan: Option<String>,
    },
    ModelChanged {
        model: ModelSelection,
    },
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct BoundNativeInteraction {
    pub interaction_id: String,
    #[serde(flatten)]
    pub prompt: NativeInteraction,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum NativeInteraction {
    Command {
        request: u64,
        details: String,
        command: Option<String>,
        #[serde(default)]
        choices: CommandApprovalChoices,
    },
    Questions {
        request: u64,
        questions: Vec<NativeQuestion>,
    },
    McpElicitation {
        request: u64,
        prompt: serde_json::Value,
    },
    Permissions {
        request: u64,
        details: String,
        filesystem: bool,
        network: bool,
        #[serde(default)]
        can_allow_for_session: bool,
    },
    ProjectChat {
        request: u64,
        details: String,
        can_allow_for_turn: bool,
    },
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct CommandApprovalChoices {
    pub once: bool,
    pub session: bool,
}

impl Default for CommandApprovalChoices {
    fn default() -> Self {
        Self { once: true, session: false }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct NativeQuestion {
    pub id: String,
    pub header: String,
    pub question: String,
    pub secret: bool,
    #[serde(default)]
    pub other: bool,
    pub options: Vec<NativeQuestionOption>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct NativeQuestionOption {
    pub label: String,
    pub description: String,
}

#[derive(Clone, Deserialize, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum NativeDecision {
    Command { accepted: bool },
    CommandForSession,
    Questions { answers: Vec<(String, String)> },
    McpElicitation { response: serde_json::Value },
    Permissions {
        filesystem: bool,
        network: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scope: Option<PermissionScope>,
    },
    ProjectChat { decision: NativeProjectDecision },
}

impl std::fmt::Debug for NativeDecision {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Command { accepted } => f
                .debug_struct("Command")
                .field("accepted", accepted)
                .finish(),
            Self::CommandForSession => f.write_str("CommandForSession"),
            Self::Questions { .. } => f.write_str("Questions { answers: [redacted] }"),
            Self::McpElicitation { .. } => f.write_str("McpElicitation { response: [redacted] }"),
            Self::Permissions {
                filesystem,
                network,
                scope,
            } => f
                .debug_struct("Permissions")
                .field("filesystem", filesystem)
                .field("network", network)
                .field("scope", scope)
                .finish(),
            Self::ProjectChat { decision } => f
                .debug_struct("ProjectChat")
                .field("decision", decision)
                .finish(),
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionScope {
    Turn,
    Session,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NativeProjectDecision {
    Deny,
    AllowOnce,
    AllowForTurn,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Item {
    pub item_id: String,
    pub turn_id: String,
    pub kind: ItemKind,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemKind {
    User,
    Assistant,
    Tool,
    ToolResult,
    Status,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Turn {
    pub turn_id: String,
    pub status: TurnStatus,
    pub message: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnStatus {
    Running,
    Completed,
    Stopped,
    Failed,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Approval {
    pub approval_id: String,
    pub turn_id: String,
    pub summary: String,
    pub command: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalDecision {
    Approve,
    Deny,
}

#[derive(Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalResolution {
    Approved,
    Denied,
    Expired,
}

#[derive(Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct QuotaWindow {
    pub label: String,
    pub used_percent: u8,
    pub window_minutes: Option<u32>,
    pub resets_at_unix: Option<i64>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct QueueItem {
    pub queue_id: String,
    pub preview: String,
}
