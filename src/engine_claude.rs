//! Claude chats driven through the official `claude` CLI over stdio.
//!
//! Each active chat runs one `claude -p` process in stream-json mode, the same
//! interface the Claude desktop app uses. Claude Code owns sign-in and stores
//! the conversation. Kraken removes API-key variables from the child
//! environment so turns use the signed-in plan.

use super::ChatSafety;
use super::claude_organization::Organization;
use super::engine_claude_journal::{self, Journal, Receipt, Recovered};
use super::engine_guard::{AutoDecision, Deferred};
use super::engine_titles::{TITLE_TIMEOUT, TitleSuggestion, suggested_title, title_excerpt};
use super::engine_writer::{ProviderWriter, WriteReceipt};
use super::history_archive::ArchiveStore;
use super::engine_history::PageSource;
use super::{
    ATTACHMENT_LIMIT, Action, ApprovalTarget, CHAT_HARNESS_CONTEXT, ContextUsage, Event, Followup,
    GoalAction, INPUT_LIMIT, Input, JsonFrame, ModelChoice, ModelServiceTier, NativeModel, NativeModelCatalog, NativeModelsReply,
    NativeRateLimit, NativeSendError, NativeSendReply, NativeTurnReceipt, PendingApproval,
    Prompt, PROVIDER_INTERRUPTED,
    QueueChange, QueuedPrompt, RESPONSE_TIMEOUT, TokenCounts,
    Session, THREAD_PAGE_LIMIT, ThreadChange, ThreadMutation, ThreadQuery, ThreadSummary, TurnOptions, TurnOrigin, clean,
    kill_group, model_failure_message, model_switch_note, native_workspace_matches, read_json_frame,
    valid_id,
};
use crate::claude_store;
use crate::quota::{Quota, UsageState};
use crate::schedules::management::{self, AgentWakeupRequest};
use crate::schedules::{MonitorOutcome, MonitorRun, RunKey, RunPhase};
use crate::transcript::{Attribution, Role as TranscriptRole, Update as TranscriptUpdate};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::env;
use std::io::{self, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Sender, SyncSender};
use std::thread;
use std::time::{Duration, Instant};

#[path = "engine_claude_history.rs"]
mod saved_history;
pub(super) use saved_history::ClaudeHistoryRead;
#[path = "engine_claude_edit.rs"]
mod edited_messages;
pub(super) use edited_messages::EditDraft;
use super::reply_store::ReplyStore;

/// Model IDs in Kraken's menu that belong to Claude start with this prefix.
pub const MODEL_PREFIX: &str = "claude/";
const FAST_TIER: &str = "fast";
const LIVE_LIMIT: usize = 4;
const CHAT_LIMIT: usize = 16;
const QUEUE_LIMIT: usize = 12;
const STREAMED_LIMIT: usize = 8;
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const NATIVE_MODEL_WAITER_LIMIT: usize = 16;
const CATALOG_REQUEST: &str = "kraken-catalog";
const USAGE_REQUEST: &str = "kraken-usage";
/// After a turn, plan usage is read again at most this often. A manual
/// refresh always reads it.
const USAGE_INTERVAL: Duration = Duration::from_secs(60);
const LOGIN_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const SIGNED_OUT: &str =
    "Claude Code isn't signed in. Choose Account › Sign In to Claude…, then try again.";
pub(super) const OUTCOME_UNKNOWN: &str = "Claude Code could not confirm the turn outcome.";
pub const OWNER_RECOVERING: &str = "Waiting for Claude session recovery…";
pub(super) fn recovery_notice(outcome: &str) -> &'static str {
    match outcome {
        "completed" => "Claude Code confirmed the turn completed",
        "stopped" => "The Claude turn is stopped",
        "interrupted" => PROVIDER_INTERRUPTED,
        "failed" => "Claude Code confirmed the turn failed",
        _ => OUTCOME_UNKNOWN,
    }
}
const REPLY_STOP_HOOK: &str = "kraken-reply-stop";
const REPLY_TOOL_HOOK: &str = "kraken-reply-tool";

#[derive(Clone, Copy)]
pub(super) enum ClaudeStop {
    User,
    RemoteUser,
    Followup,
    Guard,
}

impl ClaudeStop {
    fn label(self) -> &'static str {
        match self {
            Self::User => "user_stop",
            Self::RemoteUser => "remote_user_stop",
            Self::Followup => "user_followup",
            Self::Guard => "injection_guard",
        }
    }
}

pub(super) enum ClaudeToolDecision<'a> {
    Allow,
    UserRejected,
    ApprovalPending,
    NoActiveTurn,
    Guard(&'a str),
}

pub(super) fn log_cancellation(cause: &'static str, outcome: &'static str) {
    // Log fixed codes only. The CLI frames and classifier reasons may contain
    // private content. The system log also works for apps launched from Finder.
    let message = format!("Kraken Claude cancellation: cause={cause} outcome={outcome}");
    #[cfg(target_os = "macos")]
    if let Ok(message) = std::ffi::CString::new(message.as_bytes()) {
        // The format is fixed and CString keeps the argument NUL-terminated.
        unsafe { libc::syslog(libc::LOG_NOTICE, c"%s".as_ptr(), message.as_ptr()) };
    }
    eprintln!("{message}");
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClaudeAccountChange {
    SignIn,
    SignOut,
    Status,
}
/// Where to find Claude Code. `config_dir` replaces `~/.claude` (used by tests).
#[derive(Clone)]
pub struct ClaudeSetup {
    pub binary: PathBuf,
    pub config_dir: Option<PathBuf>,
}

impl ClaudeSetup {
    pub(super) fn projects(&self) -> Option<PathBuf> {
        match &self.config_dir {
            Some(dir) => Some(dir.join("projects")),
            None => claude_store::default_projects(),
        }
    }

    pub(super) fn profile(&self) -> io::Result<PathBuf> {
        let projects = self.projects().ok_or_else(|| io::Error::other("No Claude profile is configured."))?;
        let parent = projects.parent().ok_or_else(|| io::Error::other("No Claude profile is configured."))?;
        let profile = std::path::absolute(parent)?;
        Ok(profile.canonicalize().unwrap_or(profile))
    }

    fn configured_command(&self, folder: &Path) -> Command {
        let mut command = crate::providers::claude_command(&self.binary);
        command.current_dir(folder).process_group(0);
        if let Some(dir) = &self.config_dir {
            command.env("CLAUDE_CONFIG_DIR", dir);
        }
        command
    }

    fn command(&self, folder: &Path) -> Command {
        let mut command = self.configured_command(folder);
        command
            .args([
                "-p",
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
                "--verbose",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        command
    }

    /// A one-shot Claude command outside any project folder.
    pub(super) fn isolated_command(&self) -> Command {
        self.configured_command(&env::temp_dir())
    }

    /// Text-only Haiku call through the same sign-in as Claude chats.
    pub(crate) fn run_haiku(
        &self,
        system_prompt: &str,
        input: &str,
        cancelled: &AtomicBool,
        timeout: Duration,
        output_limit: usize,
    ) -> io::Result<String> {
        if cancelled.load(Ordering::Relaxed) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
        }
        let mut command = self.isolated_command();
        command.args([
            "-p",
            "--model",
            "haiku",
            "--output-format",
            "text",
            "--tools",
            "",
            "--strict-mcp-config",
            "--no-session-persistence",
            "--system-prompt",
            system_prompt,
        ]);
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let (status, output) = match haiku_exchange(&mut child, input.as_bytes(), cancelled, timeout, output_limit) {
            Ok(result) => result,
            Err(error) => {
                kill_group(child.id());
                let _ = child.wait();
                return Err(error);
            }
        };
        if !status.success() {
            return Err(io::Error::other(format!("Claude Code exited with {status}")));
        }
        String::from_utf8(output).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
    }

    fn chat_command(&self, chat: &Chat) -> Command {
        let mut command = self.command(&chat.workspace);
        command.args([
            "--include-partial-messages",
            "--permission-prompt-tool",
            "stdio",
            "--disallowedTools=AskUserQuestion",
        ]);
        if chat.scheduled {
            command.args(["--permission-mode", "default"]);
        }
        if let Some(model) = &chat.model {
            command.args(["--model", model]);
        }
        if let Some(effort) = &chat.effort {
            command.args(["--effort", effort]);
        }
        if let Some(speed) = chat.speed {
            let settings = match speed {
                ClaudeSpeed::Fast => r#"{"fastMode":true}"#,
                ClaudeSpeed::Standard => r#"{"fastMode":false}"#,
            };
            command.args(["--settings", settings]);
        }
        if let Some(draft) = &chat.edit && let Some(parent) = &draft.parent {
            command.args(["--resume", &draft.source, "--fork-session", "--resume-session-at", parent]);
            command.args(["--session-id", &chat.session, "--name", "Edited Message"]);
            return command;
        }
        if chat.edit.is_some() {
            command.args(["--name", "Edited Message"]);
        }
        if !chat.started {
            // Keep Claude Code's native system prompt and workspace skills.
            command.args(["--append-system-prompt", CHAT_HARNESS_CONTEXT]);
        }
        command.args([
            if chat.started {
                "--resume"
            } else {
                "--session-id"
            },
            &chat.session,
        ]);
        command
    }
}

/// Drain both pipes within the deadline. Keep the leader unreaped until both
/// pipes finish so cancellation can still kill the group if stdout is inherited.
fn haiku_exchange(
    child: &mut Child,
    mut input: &[u8],
    cancelled: &AtomicBool,
    timeout: Duration,
    output_limit: usize,
) -> io::Result<(ExitStatus, Vec<u8>)> {
    let mut stdin = child.stdin.take();
    let mut stdout = child.stdout.take().expect("piped Haiku output");
    set_pipe_nonblocking(stdin.as_ref().expect("piped Haiku input"))?;
    set_pipe_nonblocking(&stdout)?;
    let mut output = Vec::new();
    let mut eof = false;
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline && !cancelled.load(Ordering::Relaxed) {
        if let Some(pipe) = stdin.as_mut() {
            match pipe.write(input) {
                Ok(written) => input = &input[written..],
                Err(error) if haiku_pipe_pending(&error) => {}
                Err(error) => return Err(error),
            }
            if input.is_empty() {
                stdin = None;
            }
        }
        if !eof {
            let room = (output_limit + 1 - output.len()) as u64;
            match stdout.by_ref().take(room).read_to_end(&mut output) {
                Ok(_) => eof = true,
                Err(error) if haiku_pipe_pending(&error) => {}
                Err(error) => return Err(error),
            }
            if output.len() > output_limit {
                return Err(io::Error::other("Claude Code returned too much output"));
            }
        }
        if stdin.is_none() && eof && let Some(status) = child.try_wait()? {
            return Ok((status, output));
        }
        thread::sleep(Duration::from_millis(25));
    }
    if cancelled.load(Ordering::Relaxed) {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
    }
    Err(io::Error::new(io::ErrorKind::TimedOut, "timed out"))
}

fn haiku_pipe_pending(error: &io::Error) -> bool {
    matches!(error.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted)
}

fn set_pipe_nonblocking(pipe: &impl AsRawFd) -> io::Result<()> {
    let result = unsafe { libc::fcntl(pipe.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) };
    if result == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Reports whether Claude Code is signed in, without making a model request.
pub fn auth_status(setup: &ClaudeSetup) -> Result<(bool, String), String> {
    auth_status_until_cancelled(setup, &AtomicBool::new(false))
}

fn auth_status_until_cancelled(setup: &ClaudeSetup, cancelled: &AtomicBool) -> Result<(bool, String), String> {
    if cancelled.load(Ordering::Relaxed) {
        return Err("cancelled".into());
    }
    let mut child = setup
        .isolated_command()
        .args(["auth", "status"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| error.to_string())?;
    let (output, exit) = match read_auth_output(&mut child, cancelled) {
        Ok(output) => output,
        Err(error) => {
            kill_group(child.id());
            let _ = child.wait();
            return Err(error.to_string());
        }
    };
    let status: Value = serde_json::from_slice(&output)
        .map_err(|_| "Claude Code did not report its sign-in state".to_string())?;
    let method = status["authMethod"].as_str().unwrap_or("unknown");
    let logged_in = status["loggedIn"]
        .as_bool()
        .ok_or("Claude Code did not report its sign-in state")?;
    if logged_in && !exit.success() {
        return Err(format!("Claude Code auth status exited with {exit}"));
    }
    Ok((logged_in, clean(method, 40)))
}

fn read_auth_output(child: &mut Child, cancelled: &AtomicBool) -> io::Result<(Vec<u8>, ExitStatus)> {
    let mut stdout = child.stdout.take().expect("piped auth status output");
    // This pipe is private to the probe. Nonblocking reads bound the wait
    // even if a descendant inherits stdout or the child closes stdout early.
    set_pipe_nonblocking(&stdout)?;
    let deadline = Instant::now() + PROBE_TIMEOUT;
    let mut output = Vec::new();
    let mut chunk = [0; 4096];
    let mut eof = false;
    while Instant::now() < deadline && !cancelled.load(Ordering::Relaxed) {
        if !eof {
            match stdout.read(&mut chunk) {
                Ok(0) => eof = true,
                Ok(n) if output.len() + n <= 16 * 1024 => output.extend_from_slice(&chunk[..n]),
                Ok(_) => return Err(io::Error::other("Claude auth status output was too large")),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
        if eof && let Some(status) = child.try_wait()? {
            return Ok((output, status));
        }
        thread::sleep(Duration::from_millis(20));
    }
    if cancelled.load(Ordering::Relaxed) {
        Err(io::Error::new(io::ErrorKind::Interrupted, "Claude auth status cancelled"))
    } else {
        Err(io::Error::new(io::ErrorKind::TimedOut, "Claude auth status timed out"))
    }
}

pub fn is_model(id: &str) -> bool {
    id.starts_with(MODEL_PREFIX)
}

impl Claude {
    pub(super) fn setup(&self) -> Option<&ClaudeSetup> {
        self.setup.as_ref()
    }

    pub(super) fn has_chat(&self, thread: &str) -> bool {
        self.chats.contains_key(thread)
    }

    pub(super) fn thread_state(&self, thread: &str) -> Option<(&Path, bool)> {
        self.chats.get(thread).map(|chat| (chat.workspace.as_path(), chat.running))
    }

    pub(super) fn running_threads<'a>(&'a self, workspace: &'a Path) -> impl Iterator<Item = &'a String> {
        self.chats.iter().filter_map(move |(thread, chat)| {
            (chat.workspace == workspace && chat.running && !chat.scheduled).then_some(thread)
        })
    }

    pub(super) fn busy_workspaces(&self) -> impl Iterator<Item = &Path> {
        self.chats
            .values()
            .filter(|chat| chat.busy())
            .map(|chat| chat.workspace.as_path())
    }

    pub(super) fn turn_id(&self, thread: &str) -> Option<String> {
        let chat = self.chats.get(thread)?;
        let live = chat.live.as_ref()?;
        chat.running.then(|| format!("{}:{}", live.key, chat.turn_serial))
    }

    pub(super) fn queue_preview(&self, thread: &str) -> Option<Vec<QueuedPrompt>> {
        self.chats.get(thread).map(|chat| {
            chat.queue.iter().map(|(id, prompt, _)| QueuedPrompt {
                id: id.clone(),
                preview: clean(&prompt.summary(), 200),
            }).collect()
        })
    }
}

#[derive(Default)]
pub(super) struct Claude {
    setup: Option<ClaudeSetup>,
    agent_wakeups: Option<AgentWakeupConfig>,
    journal: Option<Journal>,
    organization: Organization,
    chats: HashMap<String, Chat>,
    next_key: u64,
    catalog: Catalog,
    catalog_generation: u64,
    native_catalog: Option<Vec<NativeModel>>,
    native_model_waiters: Vec<NativeModelsReply>,
    codex_models: Option<Vec<ModelChoice>>,
    pub(super) quota: Quota,
    usage_read: Option<Instant>,
    usage_probe: bool,
    account_job: Option<ClaudeAccountJob>,
}

struct ClaudeAccountJob {
    cancelled: Arc<AtomicBool>,
    worker: thread::JoinHandle<()>,
}

#[derive(Default)]
pub(super) struct ClaudeProbes {
    cancelled: Arc<AtomicBool>,
    workers: Vec<thread::JoinHandle<()>>,
}

impl Drop for ClaudeProbes {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }
}

#[derive(Default)]
enum Catalog {
    #[default]
    Idle,
    Loading,
    Ready(Vec<ModelChoice>),
    Failed,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ClaudeSpeed {
    Standard,
    Fast,
}

struct Chat {
    session: String,
    workspace: PathBuf,
    started: bool,
    scheduled: bool,
    live: Option<Live>,
    model: Option<String>,
    effort: Option<String>,
    speed: Option<ClaudeSpeed>,
    edit: Option<EditDraft>,
    running: bool,
    turn_serial: u64,
    prompt_id: Option<String>,
    interrupted: Option<ClaudeStop>,
    interrupt_written: Arc<AtomicBool>,
    signed_out: bool,
    rate_limit: Option<NativeRateLimit>,
    message: String,
    message_attribution: Attribution,
    stream_usage: Option<TokenCounts>,
    stream_usage_reported: bool,
    last_reply: Option<ClaudeReply>,
    streamed: Vec<String>,
    next_request: u64,
    initialization: Option<String>,
    context_request: Option<ContextRead>,
    model_request: Option<ClaudeModelChange>,
    pending_prompt_write: Option<ClaudePromptWrite>,
    /// Queued item being sent; it leaves the queue only on the provider's receipt.
    sending_queued: Option<String>,
    usage_request: Option<String>,
    compact_boundary: Option<String>,
    compacted: bool,
    compact_turn: bool,
    compaction_reply: Option<NativeSendReply>,
    history_save: Option<u64>,
    title_request: Option<(String, Instant, ClaudeTitleRequest)>,
    /// Messages waiting for the running turn, oldest first. Kraken holds
    /// them and sends the next one when a turn finishes normally.
    queue: Vec<(String, Prompt, Option<ChatSafety>)>,
    /// The exact queued item to send when this turn finishes its steer interruption.
    steer_next: Option<(String, SteerSource)>,
}

#[derive(Clone, Copy)]
enum SteerSource {
    Desktop,
    Phone,
}

struct ClaudeReply {
    id: String,
    attribution: Attribution,
    last_text: String,
    tools: Vec<String>,
}

enum ClaudePromptOrigin {
    Turn(TurnOrigin),
    Queued(String, Option<ChatSafety>),
}

struct ClaudeModelChange {
    confirmation: ClaudeReceiptId,
    deadline: Instant,
    model: Option<String>,
    message: Value,
    native: Option<NativeClaudeSend>,
    origin: ClaudePromptOrigin,
}

struct NativeClaudeSend {
    reply: NativeSendReply,
    prompt: Prompt,
    compaction: bool,
    queue_item: Option<String>,
}

struct ContextRead {
    request: String,
    after_turn: Option<u64>,
    deadline: Instant,
}

pub(super) struct ClaudeHistorySave {
    key: u64,
    thread: String,
    prompt: Prompt,
    options: TurnOptions,
    native: Option<NativeClaudeSend>,
    context: Option<String>,
    origin: ClaudePromptOrigin,
}

struct ClaudePromptWrite {
    native: Option<NativeClaudeSend>,
    origin: TurnOrigin,
}

struct ClaudeApprovalWrite {
    request: u64,
    thread: String,
    scheduled: bool,
    native: Option<NativeSendReply>,
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum ClaudeReceiptId {
    Control(String),
    Context(String),
}

type ClaudeReceiptTimes = HashMap<ClaudeReceiptId, Instant>;

impl ClaudeReceiptId {
    fn from_frame(frame: &Value, session: &str) -> Option<Self> {
        match frame["type"].as_str()? {
            "control_response" => frame.pointer("/response/request_id")?.as_str()
                .filter(|id| valid_id(id)).map(|id| Self::Control(id.to_owned())),
            "result" if frame["session_id"].as_str() == Some(session) => frame["user_message_uuid"]
                .as_str().filter(|id| valid_id(id)).map(|id| Self::Context(id.to_owned())),
            _ => None,
        }
    }

    fn is_missing_at(&self, deadline: Instant, received: &ClaudeReceiptTimes) -> bool {
        received.get(self).is_none_or(|instant| *instant > deadline)
    }
}

enum ClaudeTitleRequest {
    Generate {
        expected_name: Option<String>,
        previous: String,
    },
    Rename(String),
}

impl Chat {
    fn busy(&self) -> bool {
        self.running || self.model_request.is_some() || self.history_save.is_some()
            || self.live.as_ref().is_some_and(Live::retiring_monitor)
    }

    fn new(session: String, workspace: PathBuf, started: bool) -> Self {
        Self {
            session,
            workspace,
            started,
            scheduled: false,
            live: None,
            model: None,
            effort: None,
            speed: None,
            edit: None,
            running: false,
            turn_serial: 0,
            prompt_id: None,
            interrupted: None,
            interrupt_written: Arc::default(),
            signed_out: false,
            rate_limit: None,
            message: String::new(),
            message_attribution: Attribution::default(),
            stream_usage: None,
            stream_usage_reported: false,
            last_reply: None,
            streamed: Vec::new(),
            next_request: 0,
            initialization: None,
            context_request: None,
            model_request: None,
            pending_prompt_write: None,
            sending_queued: None,
            usage_request: None,
            compact_boundary: None,
            compacted: false,
            compact_turn: false,
            compaction_reply: None,
            history_save: None,
            title_request: None,
            queue: Vec::new(),
            steer_next: None,
        }
    }

    fn remove_queued(&mut self, item: &str) {
        self.queue.retain(|(id, _, _)| id != item);
        if self.steer_next.as_ref().is_some_and(|(id, _)| id == item) {
            self.steer_next = None;
        }
    }

    fn request_id(&mut self) -> String {
        self.next_request += 1;
        format!("kraken-{}", self.next_request)
    }

    fn waiting_for_receipt(&self, id: &ClaudeReceiptId, deadline: Instant) -> bool {
        self.live.as_ref().is_none_or(|live| {
            id.is_missing_at(deadline, &live.received.lock().expect("Claude reply receipt lock"))
        })
    }

    /// Admits one stream-json line to the provider's ordered input queue.
    fn send(&mut self, value: &Value) -> bool {
        self.live.as_ref().is_some_and(|live| live.send(value, WriteReceipt::default()))
    }

    fn control(&mut self, request: Value) -> Option<String> {
        let id = self.request_id();
        self.send(&json!({"type":"control_request","request_id":id,"request":request}))
            .then_some(id)
    }

    fn initialize(&mut self) -> bool {
        self.initialization = self.control(json!({"subtype":"initialize","hooks":{
            "Stop":[{"hookCallbackIds":[REPLY_STOP_HOOK],"timeout":1,"onFailure":"continue"}],
            "PreToolUse":[{"hookCallbackIds":[REPLY_TOOL_HOOK],"timeout":1,"onFailure":"continue"}]
        }}));
        self.initialization.is_some()
    }

    fn queue_prompt(&mut self, message: &Value, inbox: &Sender<Input>) -> bool {
        let Some(live) = &self.live else { return false };
        let key = live.key;
        let inbox = inbox.clone();
        let receipt = WriteReceipt::new(move |written| {
            if written {
                let _ = inbox.send(Input::ClaudePromptWritten(key));
            }
        });
        if !live.send(message, receipt) {
            return false;
        }
        self.running = true;
        self.turn_serial += 1;
        self.prompt_id = message["uuid"].as_str().map(str::to_owned);
        self.context_request = None;
        self.compacted = false;
        self.compact_turn = message.pointer("/message/content/0/text")
            .and_then(Value::as_str)
            .and_then(|text| text.split_whitespace().next()) == Some("/compact");
        self.interrupted = None;
        self.interrupt_written = Arc::default();
        self.signed_out = false;
        self.rate_limit = None;
        self.streamed.clear();
        self.message.clear();
        self.message_attribution = Attribution::default();
        self.stream_usage = None;
        self.stream_usage_reported = false;
        self.last_reply = None;
        true
    }
}

pub(super) enum ScheduleStart {
    Queued(String),
    NotSent(&'static str),
}

struct Live {
    key: u64,
    child: Option<Child>,
    stdin: Option<ProviderWriter>,
    inbox: Sender<Input>,
    received: Arc<Mutex<ClaudeReceiptTimes>>,
    account: Option<String>,
    imported_access: Option<[u8; 32]>,
    synthetic_context: bool,
    move_context_pending: bool,
    edit_claim: Option<std::fs::File>,
    wakeup: Option<AgentWakeupTurn>,
    monitor_watch: Option<MonitorWatch>,
}

struct MonitorWatch {
    id: String,
    workspace: PathBuf,
    thread: String,
    target: MonitorRun,
    deadline: Instant,
    completed: bool,
}

impl MonitorWatch {
    fn lost(self) -> Input {
        Input::ClaudeMonitorSourceLost { id: self.id, workspace: self.workspace, thread: self.thread }
    }
}

struct AgentWakeupConfig {
    program: String,
    socket: String,
    host: String,
}

struct AgentWakeupTurn {
    capability: String,
    id: String,
    request: Option<(AgentWakeupRequest, Option<MonitorRun>)>,
    monitor_tools: Vec<String>,
    started_tasks: Vec<(String, MonitorRun)>,
}

impl AgentWakeupTurn {
    fn monitor(&self, task_id: &str) -> Option<MonitorRun> {
        let mut matches = self.started_tasks.iter().filter(|(tool_id, run)| {
            run.task_id == task_id && self.monitor_tools.contains(tool_id)
        });
        let (_, run) = matches.next()?;
        matches.next().is_none().then(|| run.clone())
    }
}

const MONITOR_TRACK_LIMIT: usize = 32;

fn monitor_run(frame: &Value) -> Option<MonitorRun> {
    if !frame["parent_task_id"].is_null() {
        return None;
    }
    let task_id = frame["task_id"].as_str()?;
    let run_id = frame["run_id"].as_str();
    if run_id.is_none() && !frame["run_id"].is_null() {
        return None;
    }
    let run = MonitorRun { task_id: task_id.into(), run_id: run_id.map(str::to_owned) };
    run.valid().then_some(run)
}

impl Live {
    fn send(&self, value: &Value, receipt: WriteReceipt) -> bool {
        let Some(stdin) = &self.stdin else { return false };
        if let Err(error) = stdin.send_with_receipt(value, receipt) {
            if matches!(error.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::BrokenPipe) {
                let _ = self.inbox.send(Input::ClaudeWriteFailed(self.key));
            }
            return false;
        }
        true
    }

    fn retiring_monitor(&self) -> bool {
        self.stdin.is_none() && self.monitor_watch.is_some()
    }

    fn reap(&mut self, notification: Option<Input>) {
        self.stdin.take();
        let Some(mut child) = self.child.take() else {
            if let Some(notification) = notification {
                let _ = self.inbox.send(notification);
            }
            return;
        };
        let edit_claim = self.edit_claim.take();
        let inbox = self.inbox.clone();
        // Closing input lets Claude save the session before another worker opens it.
        let _ = thread::Builder::new()
            .name("kraken-claude-reaper".into())
            .spawn(move || {
                let deadline = Instant::now() + Duration::from_millis(1500);
                while !matches!(child.try_wait(), Ok(Some(_))) {
                    if Instant::now() >= deadline {
                        kill_group(child.id());
                        let _ = child.wait();
                        break;
                    }
                    thread::sleep(Duration::from_millis(25));
                }
                drop(edit_claim);
                if let Some(notification) = notification {
                    let _ = inbox.send(notification);
                }
            });
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        let notification = self.monitor_watch.take().map(MonitorWatch::lost);
        self.reap(notification);
    }
}

impl Drop for Claude {
    fn drop(&mut self) {
        if let Some(job) = self.account_job.take() {
            job.cancelled.store(true, Ordering::Release);
            let _ = job.worker.join();
        }
        let mut children: Vec<Child> = self
            .chats
            .values_mut()
            .filter_map(|chat| chat.live.take())
            .filter_map(|mut live| {
                live.stdin.take();
                live.child.take()
            })
            .collect();
        let deadline = Instant::now() + Duration::from_millis(500);
        while Instant::now() < deadline && !children.is_empty() {
            children.retain_mut(|child| !matches!(child.try_wait(), Ok(Some(_))));
            thread::sleep(Duration::from_millis(20));
        }
        for mut child in children {
            kill_group(child.id());
            let _ = child.wait();
        }
    }
}

impl Claude {
    pub(super) fn new(setup: Option<ClaudeSetup>, organization: Option<PathBuf>, journal: Option<Journal>) -> Self {
        let mut claude = Self::default();
        claude.setup = setup;
        claude.journal = journal;
        claude.organization = Organization::new(organization);
        claude
    }

    pub(super) fn recovered(&self, thread: &str) -> Option<Recovered<'_>> {
        self.journal.as_ref()?.recovered(claude_store::session_id(thread)?)
    }

    pub(super) fn retrying_rate_limit(&self, thread: &str) -> bool {
        self.chats.get(thread).is_some_and(|chat| {
            chat.running && chat.rate_limit == Some(NativeRateLimit::Retrying)
        })
    }

    fn thread_for(&self, key: u64) -> Option<String> {
        self.chats
            .iter()
            .find(|(_, chat)| chat.live.as_ref().is_some_and(|live| live.key == key))
            .map(|(thread, _)| thread.clone())
    }

    /// Stores the Codex catalog. Returns false while the Claude catalog is still
    /// loading, so the window receives one combined list instead of two.
    pub(super) fn set_codex_models(&mut self, models: Vec<ModelChoice>) -> bool {
        self.codex_models = Some(models);
        !matches!(self.catalog, Catalog::Loading)
    }

    pub(super) fn models(&self) -> Vec<ModelChoice> {
        let mut models = self.codex_models.clone().unwrap_or_default();
        if let Catalog::Ready(claude) = &self.catalog {
            models.extend(claude.iter().cloned());
        }
        models
    }

    pub(super) fn rows(
        &self,
        replies: &ReplyStore,
        query: &ThreadQuery,
        offset: usize,
    ) -> io::Result<(Vec<ThreadSummary>, Option<usize>)> {
        let Some(projects) = self.setup.as_ref().and_then(ClaudeSetup::projects) else {
            return Ok((Vec::new(), None));
        };
        let flags = self.organization.workspace(&query.workspace)?;
        let flags_for = |id: &str| flags.get(id).copied().unwrap_or_default();
        let end = offset + THREAD_PAGE_LIMIT;
        let mut sessions = claude_store::list_filtered(
            &projects,
            &query.workspace,
            &query.search,
            end + 1,
            |id| {
                let flags = flags_for(id);
                flags.archived == query.archived && (!query.pinned_only || flags.pinned)
            },
        );
        if !query.archived && !query.pinned_only && "edited message".contains(&query.search.trim().to_lowercase()) {
            sessions.extend(replies.claude_edits(&projects, &query.workspace));
            sessions.sort_by(|a, b| b.updated.cmp(&a.updated).then_with(|| a.session.cmp(&b.session)));
        }
        let next = (sessions.len() > end).then_some(end);
        let rows = sessions.into_iter().skip(offset).take(THREAD_PAGE_LIMIT).map(|row| ThreadSummary {
            id: claude_store::thread_id(&row.session),
            title: row.title,
            pinned: flags_for(&row.session).pinned,
            updated_at: Some(row.updated),
            codex_handoff: None,
        }).collect();
        Ok((rows, next))
    }

    /// Ends idle background chats that have no queued work.
    fn prune(&mut self, foreground: Option<&str>) {
        self.chats.retain(|thread, chat| {
            chat.busy() || chat.title_request.is_some()
                || chat.live.as_ref().is_some_and(|live| live.monitor_watch.is_some())
                || !chat.queue.is_empty() || foreground == Some(thread.as_str())
        });
    }
}

impl Session<'_> {
    /// Handles the parts of an action that concern Claude chats. Returns the
    /// action when the Codex App Server should handle it instead.
    pub(super) fn route_claude(&mut self, action: Action) -> io::Result<Option<Action>> {
        if matches!(&action, Action::ContinueWithModel { review, .. } if review.hosted.is_some() || review.targets_local_ollama()) {
            return Ok(Some(action));
        }
        let attached = self
            .thread
            .as_deref()
            .is_some_and(claude_store::is_thread);
        let claude = claude_store::is_thread;
        let message = match action {
            Action::Send {
                workspace,
                prompt,
                options,
            } => {
                // With Codex down, "Default model" in a new chat means Claude.
                let wants = options.model.as_deref().is_some_and(is_model)
                    || options.model.is_none()
                        && self.process.is_none()
                        && self.claude.setup.is_some();
                let codex = options.model.as_deref().is_some_and(|id| !is_model(id));
                // "Default model" in a Claude chat keeps that chat's model.
                if attached && !codex {
                    return self.claude_send(prompt, options).map(|()| None);
                }
                if attached || (wants && self.thread.is_some()) {
                    "Review a handoff before continuing with another provider."
                } else if wants {
                    return self.claude_start(workspace, prompt, options, None).map(|()| None);
                } else {
                    return Ok(Some(Action::Send {
                        workspace,
                        prompt,
                        options,
                    }));
                }
            }
            Action::ContinueWithModel { review, prompt, options } => {
                if options.model.as_ref() != Some(&review.model)
                    || !self.can_switch_provider(&review.source, &review.workspace)
                    || self.claude.chats.get(&review.source).is_some_and(|chat| chat.busy() || !chat.queue.is_empty())
                    || review.text.trim().is_empty()
                    || review.text.len() > INPUT_LIMIT
                    || options.model.as_deref().is_none_or(|model| is_model(model) == attached)
                    || !self.claude.models().iter().any(|model| Some(&model.id) == options.model.as_ref())
                {
                    "Select an available model while the chat is idle and its queue is empty."
                } else if attached {
                    return Ok(Some(Action::ContinueWithModel { review, prompt, options }));
                } else {
                    return self.claude_start(review.workspace, prompt, options, Some(review.text)).map(|()| None);
                }
            }
            Action::ContinuationHistory { active, thread, workspace, cursor } if claude(&thread) => {
                if self.thread.as_deref() == Some(&active)
                    && active != thread
                    && let Some((projects, session)) = self.claude.setup.as_ref()
                        .and_then(ClaudeSetup::projects).zip(claude_store::session_id(&thread))
                {
                    let page = PageSource::Claude(ClaudeHistoryRead::Continuation {
                        projects, session: session.to_owned(), workspace, cursor,
                    });
                    let view = self.history_reads.get_mut().view;
                    return self.build_saved_history(view, thread, true, page).map(|()| None);
                }
                "Earlier provider history is unavailable."
            }
            Action::Resume(thread) if claude(&thread) => {
                return self.claude_resume(thread).map(|()| None);
            }
            Action::Interrupt | Action::InterruptForFollowup if attached => {
                let cause = if matches!(action, Action::Interrupt) {
                    ClaudeStop::User
                } else {
                    ClaudeStop::Followup
                };
                return self.claude_interrupt(cause).map(|()| None);
            }
            Action::ListModels => {
                self.claude_catalog();
                return Ok(Some(Action::ListModels));
            }
            Action::ReadQuota if self.claude.setup.is_some() => {
                self.claude_usage(true);
                // Without a ChatGPT account, the Claude answer is the whole refresh.
                return Ok((self.quota.is_some() && self.process.is_some())
                    .then_some(Action::ReadQuota));
            }
            Action::ListQueue(thread) if claude(&thread) => {
                return self.claude_queue_event(&thread).map(|()| None);
            }
            Action::Goal {
                thread,
                change: GoalAction::Read { show: false },
            } if claude(&thread) => {
                self.event(Event::Goal {
                    thread,
                    goal: None,
                    show: false,
                })?;
                return Ok(None);
            }
            Action::Goal { thread, .. } if claude(&thread) => "Goals run in Codex chats.",
            Action::LaunchGoal(launch)
                if attached || launch.thread.as_deref().is_some_and(claude) =>
            {
                self.event(Event::GoalLaunchFailed(
                    "Goals run in Codex chats. Press ⌘N to start one.".into(),
                ))?;
                return Ok(None);
            }
            Action::Followup {
                thread,
                prompt,
                mode,
                id,
            } if claude(&thread) => {
                return self.claude_followup(thread, prompt, mode, id, SteerSource::Desktop, None).map(|()| None);
            }
            Action::RunQueued { thread, item, .. } if claude(&thread) => {
                return self.claude_run_queued(thread, Some(&item), true).map(|()| None);
            }
            Action::RemoveQueued { thread, item } if claude(&thread) => {
                if let Some(chat) = self.claude.chats.get_mut(&thread) {
                    chat.remove_queued(&item);
                }
                self.event(Event::Finished("Queued message removed".into()))?;
                return self.claude_queue_event(&thread).map(|()| None);
            }
            Action::OlderHistory { thread, cursor } if claude(&thread) => {
                return self.claude_older_history(thread, cursor).map(|()| None);
            }
            Action::CompactChat { thread, .. } if claude(&thread) => {
                if self.thread.as_deref() == Some(&thread) {
                    self.claude_send_to(
                        thread, Prompt::from("/compact"), TurnOptions::default(), TurnOrigin::Background,
                    )?;
                }
                return Ok(None);
            }
            Action::AcceptTitle { thread, suggestion } if claude(&thread) => {
                self.claude_accept_title(thread, suggestion)?;
                return Ok(None);
            }
            Action::ReviewChanges { .. } if attached => {
                "Reviews run in Codex chats. Press ⌘N, then choose Review."
            }
            Action::ChangeThread { id, workspace, change } if claude(&id) => {
                return self.claude_organize(ThreadMutation {
                    id, workspace, change, generation: self.account_generation, owner: None,
                }).map(|()| None);
            }
            Action::QuoteChat { id, .. } if claude(&id) => {
                self.event(Event::ChatQuoteUnavailable)?;
                return Ok(None);
            }
            Action::FindHandoffSource { id, workspace } if claude(&id) => {
                let source = self.claude.setup.as_ref().and_then(ClaudeSetup::projects)
                    .zip(claude_store::session_id(&id))
                    .and_then(|(projects, session)| claude_store::find(&projects, session))
                    .filter(|(_, folder)| folder == &workspace)
                    .map(|(file, _)| ThreadSummary {
                        id,
                        title: claude_store::title(&file).unwrap_or_else(|| "Saved chat".into()),
                        pinned: false,
                        updated_at: None,
                        codex_handoff: None,
                    });
                self.event(Event::HandoffSource(source))?;
                return Ok(None);
            }
            Action::ClaudeAccount(change) => return self.claude_account(change).map(|()| None),
            other => return Ok(Some(other)),
        };
        self.event(Event::Finished(message.into()))?;
        Ok(None)
    }

    fn claude_queue_event(&mut self, thread: &str) -> io::Result<()> {
        let items = self.claude.queue_preview(thread).unwrap_or_default();
        self.event(Event::Queue {
            thread: thread.to_owned(),
            items,
        })
    }

    /// Queues a message behind the running turn. Claude has no mid-turn
    /// steering over stdio, so Steer stops the turn and sends the message next.
    fn claude_followup(
        &mut self,
        thread: String,
        prompt: Prompt,
        mode: Followup,
        id: String,
        source: SteerSource,
        safety: Option<ChatSafety>,
    ) -> io::Result<()> {
        if content(&prompt).is_none() || !valid_id(&id) {
            return self.event(Event::Finished("Check the prompt and its attachments.".into()));
        }
        let Some(chat) = self.claude.chats.get_mut(&thread) else {
            return self.event(Event::Finished("Select the Claude chat again.".into()));
        };
        if !chat.running {
            return self.event(Event::Finished("The Claude turn already finished. Your draft is ready to send.".into()));
        }
        if chat.queue.len() >= QUEUE_LIMIT {
            return self.event(Event::Finished(format!(
                "Up to {QUEUE_LIMIT} messages can wait in a Claude chat."
            )));
        }
        if matches!(mode, Followup::Steer)
            && chat.interrupted.is_some_and(|cause| !matches!(cause, ClaudeStop::Followup))
        {
            return self.event(Event::Finished("The Claude turn is stopping. Your draft is ready to send.".into()));
        }
        match mode {
            Followup::Queue => chat.queue.push((id, prompt, safety)),
            Followup::Steer => {
                chat.steer_next = Some((id.clone(), source));
                chat.queue.insert(0, (id, prompt, safety));
            }
        }
        if matches!(mode, Followup::Steer) {
            self.claude_interrupt_thread(&thread, ClaudeStop::Followup)?;
        }
        if matches!(source, SteerSource::Desktop) {
            self.event(Event::FollowupAccepted {
                thread: thread.clone(),
                mode,
            })?;
        }
        self.claude_queue_event(&thread)
    }

    pub(super) fn claude_native_followup(
        &mut self,
        thread: String,
        prompt: Prompt,
        mode: Followup,
        id: String,
        reply: NativeSendReply,
    ) -> io::Result<()> {
        let Some(chat) = self.claude.chats.get(&thread) else {
            reply.finish(Err(NativeSendError::Unavailable));
            return Ok(());
        };
        if !chat.running || chat.queue.len() >= QUEUE_LIMIT
            || (matches!(mode, Followup::Steer)
                && chat.interrupted.is_some_and(|cause| !matches!(cause, ClaudeStop::Followup)))
        {
            reply.finish(Err(NativeSendError::Busy));
            return Ok(());
        }
        if content(&prompt).is_none() {
            reply.finish(Err(NativeSendError::InvalidInput));
            return Ok(());
        }
        self.claude_followup(thread, prompt, mode, id, SteerSource::Phone, reply.safety())?;
        reply.finish(Ok(()));
        Ok(())
    }

    pub(super) fn claude_change_native_queue(
        &mut self, thread: String, item: &str, change: QueueChange, reply: NativeSendReply,
    ) -> io::Result<()> {
        let Some(chat) = self.claude.chats.get_mut(&thread) else {
            reply.finish(Err(NativeSendError::Unavailable));
            return Ok(());
        };
        let Some(index) = chat.queue.iter().position(|(id, _, _)| id == item) else {
            reply.finish(Err(NativeSendError::InvalidInput));
            return Ok(());
        };
        match change {
            QueueChange::Run if chat.busy() => {
                reply.finish(Err(NativeSendError::Busy));
                Ok(())
            }
            QueueChange::Run => {
                let prompt = chat.queue[index].1.clone();
                let native = NativeClaudeSend {
                    reply: {
                        let safety = reply.safety().or(chat.queue[index].2);
                        reply.with_safety(safety)
                    },
                    prompt: prompt.clone(),
                    compaction: false,
                    queue_item: Some(item.to_owned()),
                };
                self.claude_submit(thread, prompt, TurnOptions::default(), Some(native), None, ClaudePromptOrigin::Turn(TurnOrigin::Background))
            }
            QueueChange::Remove => {
                // A history checkpoint or stdin write can still be submitting this entry.
                if chat.history_save.is_some() || chat.pending_prompt_write.as_ref()
                    .and_then(|pending| pending.native.as_ref())
                    .is_some_and(|native| native.queue_item.as_deref() == Some(item))
                {
                    reply.finish(Err(NativeSendError::Busy));
                    return Ok(());
                }
                chat.remove_queued(item);
                reply.finish(Ok(()));
                self.claude_queue_event(&thread)
            }
        }
    }

    /// Sends a queued message: `item`, or the oldest when `None`.
    fn claude_run_queued(&mut self, thread: String, item: Option<&str>, echo: bool) -> io::Result<()> {
        let Some(chat) = self.claude.chats.get_mut(&thread) else {
            return Ok(());
        };
        if chat.busy() {
            return self.event(Event::Finished("Wait for the turn to finish.".into()));
        }
        let index = match item {
            Some(item) => chat.queue.iter().position(|(id, _, _)| id == item),
            None => (!chat.queue.is_empty()).then_some(0),
        };
        let Some(index) = index else {
            return self.claude_queue_event(&thread);
        };
        let (id, prompt, safety) = chat.queue[index].clone();
        if echo && self.thread.as_deref() == Some(thread.as_str()) {
            self.event(Event::Delta {
                thread: thread.clone(),
                text: clean(&prompt.transcript_text(), INPUT_LIMIT),
                change: TranscriptUpdate::UserImages(prompt.attachments.clone()),
            })?;
        }
        self.claude_submit(thread, prompt, TurnOptions::default(), None, None, ClaudePromptOrigin::Queued(id, safety))
    }

    pub(super) fn claude_detached(&mut self, thread: &str) {
        if let Some(chat) = self.claude.chats.get_mut(thread).filter(|chat| {
            !chat.busy() && chat.title_request.is_none() && chat.context_request.is_none()
                && chat.live.as_ref().is_none_or(|live| live.monitor_watch.is_none())
        }) {
            if chat.queue.is_empty() {
                self.claude.chats.remove(thread);
            } else {
                chat.live = None;
            }
        }
    }

    fn claude_start(
        &mut self,
        workspace: PathBuf,
        prompt: Prompt,
        options: TurnOptions,
        context: Option<String>,
    ) -> io::Result<()> {
        if self.claude.setup.is_none() {
            return self.event(Event::Finished(
                "Install Claude Code and sign in with `claude auth login` to use Claude models."
                    .into(),
            ));
        }
        if content(&prompt).is_none() {
            return self.event(Event::Finished(
                "Check the prompt and its attachments.".into(),
            ));
        }
        self.claude.prune(self.thread.as_deref());
        if self.claude.chats.len() >= CHAT_LIMIT {
            return self.event(Event::Finished(
                "Too many Claude chats are running. Wait for one to finish.".into(),
            ));
        }
        let session = match claude_store::new_session_id() {
            Ok(session) => session,
            Err(error) => {
                return self.event(Event::Finished(format!(
                    "Couldn't create a Claude chat: {error}"
                )));
            }
        };
        let thread = claude_store::thread_id(&session);
        if context.is_some() {
            self.detach()?;
        }
        self.claude
            .chats
            .insert(thread.clone(), Chat::new(session, workspace, false));
        self.thread = Some(thread.clone());
        self.event(Event::Attached(thread.clone()))?;
        self.claude_submit(thread, prompt, options, None, context, ClaudePromptOrigin::Turn(TurnOrigin::UserPrompt))
    }

    pub(super) fn start_claude_schedule(
        &mut self, key: &RunKey, workspace: PathBuf, model: Option<String>, resume_thread: Option<&str>,
    ) -> ScheduleStart {
        let Some(setup) = self.claude.setup.as_ref() else {
            return ScheduleStart::NotSent("Claude Code is not installed.");
        };
        if !auth_status(setup).is_ok_and(|(signed_in, _)| signed_in) {
            return ScheduleStart::NotSent("The host’s Claude Code account is not connected.");
        }
        self.claude.prune(self.thread.as_deref());
        if self.claude.chats.len() >= CHAT_LIMIT
            || self.claude.chats.values().filter(|chat| chat.live.is_some()).count() >= LIVE_LIMIT
        {
            return ScheduleStart::NotSent("Claude Code cannot admit another chat.");
        }
        let session = match resume_thread {
            Some(thread) if self.can_continue_saved_claude(thread, &workspace)
                && self.claude.chats.get(thread).is_none_or(|chat| chat.live.is_none())
                && self.claude.recovered(thread).is_none_or(|view| !view.waiting) =>
            {
                claude_store::session_id(thread).expect("verified Claude thread").to_owned()
            }
            Some(_) => return ScheduleStart::NotSent("The saved Claude chat was busy or could not be resumed in this workspace."),
            None => match claude_store::new_session_id() {
                Ok(session) => session,
                Err(_) => return ScheduleStart::NotSent("Claude Code could not create a local session ID."),
            },
        };
        let thread = claude_store::thread_id(&session);
        let mut chat = Chat::new(session, workspace, resume_thread.is_some());
        chat.scheduled = true;
        chat.model = model;
        self.claude.next_key += 1;
        let key_id = self.claude.next_key;
        let Some(setup) = self.claude.setup.as_ref() else {
            return ScheduleStart::NotSent("Claude Code is not installed.");
        };
        let Ok(live) = spawn(setup, &chat, key_id, self.inbox, &self.frame_slots, None, None) else {
            return ScheduleStart::NotSent("Claude Code could not start a chat.");
        };
        chat.live = Some(live);
        if !chat.initialize() {
            return ScheduleStart::NotSent("Claude Code stopped before the scheduled prompt was sent.");
        }
        let Some(prompt) = self.claude_schedule_prompt(key) else {
            return ScheduleStart::NotSent("The scheduled prompt is unavailable.");
        };
        let message = json!({
            "type":"user","session_id":"","parent_tool_use_id":null,
            "message":{"role":"user","content":[{"type":"text","text":prompt}]}
        });
        if !chat.queue_prompt(&message, self.inbox) {
            return ScheduleStart::NotSent("Claude Code stopped before the scheduled prompt was queued.");
        }
        chat.pending_prompt_write = Some(ClaudePromptWrite { native: None, origin: TurnOrigin::Background });
        self.claude.chats.insert(thread.clone(), chat);
        ScheduleStart::Queued(thread)
    }

    pub(super) fn close_claude_wakeup(&mut self, thread: &str) {
        if let Some(chat) = self.claude.chats.get_mut(thread).filter(|chat| chat.scheduled) {
            chat.scheduled = false;
            chat.live.take();
        }
    }

    pub(super) fn enable_agent_wakeups(&mut self, program: PathBuf, socket: PathBuf, host: String) {
        if let (Some(program), Some(socket)) = (program.to_str(), socket.to_str()) {
            self.claude.agent_wakeups = Some(AgentWakeupConfig {
                program: program.into(), socket: socket.into(), host,
            });
        }
    }

    pub(super) fn bind_agent_wakeup(
        &mut self,
        capability: &str,
        request: AgentWakeupRequest,
    ) -> Result<management::Request, NativeSendError> {

        if !request.valid() {
            return Err(NativeSendError::InvalidInput);
        }
        let config = self.claude.agent_wakeups.as_ref().ok_or(NativeSendError::Unavailable)?;
        let (thread, workspace, live) = self.claude.chats.iter_mut().find_map(|(thread, chat)| {
            if !chat.running || chat.scheduled || chat.interrupted.is_some()
                || chat.signed_out || chat.prompt_id.is_none() || chat.pending_prompt_write.is_some()
            {
                return None;
            }
            let live = chat.live.as_mut()?;
            (live.wakeup.as_ref()?.capability == capability).then_some((thread, &chat.workspace, live))
        }).ok_or(NativeSendError::Unavailable)?;
        let turn = live.wakeup.as_mut().expect("matched wakeup capability");
        let monitor = if let Some((previous, monitor)) = &turn.request {
            if *previous != request {
                return Err(NativeSendError::Busy);
            }
            monitor.clone()
        } else {
            let monitor = match &request {
                AgentWakeupRequest::Timer(_) => None,
                AgentWakeupRequest::Monitor(request) => Some(
                    turn.monitor(&request.task_id).ok_or(NativeSendError::InvalidInput)?,
                ),
            };
            turn.request = Some((request.clone(), monitor.clone()));
            monitor
        };
        let id = turn.id.clone();
        let thread = thread.clone();
        if let Some(target) = monitor.as_ref()
            && live.monitor_watch.is_none()
            && turn.monitor(&target.task_id).as_ref() == Some(target)
        {
            // Keep the stream open while the host persists or denies registration.
            live.monitor_watch = Some(MonitorWatch {
                id: id.clone(), thread: thread.clone(), workspace: workspace.clone(),
                target: target.clone(), deadline: Instant::now() + Duration::from_secs(3), completed: false,
            });
        }
        let command = match request {
            AgentWakeupRequest::Timer(request) => management::Command::CreateWakeupAfter {
                id, thread, request,
            },
            AgentWakeupRequest::Monitor(request) => management::Command::CreateMonitorWakeupAfter {
                id, thread, request, monitor: monitor.expect("bound Monitor"),
            },
        };
        Ok(management::Request {
            host: config.host.clone(),
            workspace: workspace.clone(),
            command,
        })
    }

    pub(super) fn update_claude_monitor_watch(&mut self, id: &str, expires: Option<i64>) -> io::Result<()> {
        let Some((thread, live)) = self.claude.chats.iter_mut().find_map(|(thread, chat)| {
            let live = chat.live.as_mut()?;
            (live.monitor_watch.as_ref()?.id == id).then_some((thread, live))
        }) else {
            return Ok(());
        };
        if let Some(expires) = expires {
            let remaining = expires.saturating_sub(crate::schedules::now()).max(0) as u64;
            live.monitor_watch.as_mut().expect("matching watch").deadline =
                Instant::now() + Duration::from_secs(remaining);
        } else if !live.retiring_monitor() {
            let watch = live.monitor_watch.take().expect("matching watch");
            let thread = thread.clone();
            if self.thread.as_deref() != Some(&thread) {
                self.claude_detached(&thread);
            }
            self.event(Event::ClaudeMonitorSourceEnded {
                id: watch.id, workspace: watch.workspace, thread, completed: false,
            })?;
        }
        Ok(())
    }

    fn retire_completed_monitor(&mut self, thread: &str) {
        if let Some(chat) = self.claude.chats.get_mut(thread)
            && !chat.busy()
            && chat.pending_prompt_write.is_none()
            && let Some(live) = &mut chat.live
            && live.monitor_watch.as_ref().is_some_and(|watch| watch.completed)
        {
            chat.context_request = None;
            live.reap(Some(Input::ClaudeMonitorRetired(live.key)));
        }
    }

    pub(super) fn claude_monitor_source_lost(&self, id: String, workspace: PathBuf, thread: String) -> io::Result<()> {
        let text = "The Monitor wakeup ended when its Claude worker disconnected.";
        let notice = claude_store::TaskNotice { id: id.clone(), failed: true, text: text.into() };
        let fresh = self.replies.remember_claude_task_notice(&thread, notice).unwrap_or_else(|error| {
            eprintln!("Couldn't save the Claude task notice: {error}");
            true
        });
        if fresh && self.thread.as_deref() == Some(&thread) {
            self.event(Event::Delta {
                thread: thread.clone(), text: text.into(),
                change: TranscriptUpdate::Message(TranscriptRole::Detail("Background task failed")),
            })?;
        }
        self.event(Event::ClaudeMonitorSourceEnded { id, workspace, thread, completed: false })
    }

    pub(super) fn claude_monitor_retired(&mut self, key: u64) -> io::Result<()> {
        let Some(thread) = self.claude.thread_for(key) else {
            return Ok(());
        };
        let Some(watch) = self.claude.chats.get_mut(&thread)
            .and_then(|chat| chat.live.as_mut())
            .and_then(|live| live.monitor_watch.take())
        else {
            return Ok(());
        };
        self.claude_end(key)?;
        self.event(Event::ClaudeMonitorSourceEnded {
            id: watch.id, workspace: watch.workspace, thread, completed: true,
        })
    }

    pub(super) fn claude_move_profile(&self, workspace: &Path) -> Result<PathBuf, NativeSendError> {
        if !self.allows_native_workspace(workspace) {
            return Err(NativeSendError::WrongWorkspace);
        }
        self.claude.setup.as_ref().ok_or(NativeSendError::Unavailable)?
            .profile().map_err(|_| NativeSendError::Unavailable)
    }

    pub(super) fn claude_move_source(
        &self, thread: String, workspace: PathBuf,
    ) -> Result<crate::desktop_bridge::chat_import::Source, NativeSendError> {
        let profile = self.claude_move_profile(&workspace)?;
        let session = claude_store::session_id(&thread).ok_or(NativeSendError::InvalidInput)?;
        if crate::codex_handoff_store::Fences::for_profile(&profile).catalog_handoff(&thread).ok()
            != Some(crate::engine::CodexCatalogHandoff::Local)
        {
            return Err(NativeSendError::Unavailable);
        }
        let view = self.native_view(&thread, &workspace)?;
        if view.running
            || view.interaction.is_some()
            || view.queue.is_some_and(|queue| queue.truncated || !queue.items.is_empty())
            || self.scheduled.as_ref().is_some_and(|job| job.owns_thread(&thread))
            || self.claude.chats.get(&thread).is_some_and(|chat| {
                chat.busy() || chat.edit.is_some() || chat.title_request.is_some()
                    || chat.live.as_ref().is_some_and(|live| live.monitor_watch.is_some())
            })
        {
            return Err(NativeSendError::Busy);
        }
        let rollout = claude_store::session_file(&profile.join("projects"), &workspace, session);
        if !rollout.symlink_metadata().is_ok_and(|metadata| metadata.is_file()) {
            return Err(NativeSendError::Unavailable);
        }
        Ok(crate::desktop_bridge::chat_import::Source {
            thread, workspace, profile, rollout, provider: "anthropic".into(),
            archive: self.history_archive.clone(),
        })
    }

    pub(super) fn check_claude_move_source(
        &mut self, thread: String, workspace: PathBuf, expires: Instant,
        reply: Sender<Result<(), NativeSendError>>,
    ) -> io::Result<()> {
        let source = match self.claude_move_source(thread.clone(), workspace) {
            Ok(source) => source,
            Err(error) => { let _ = reply.send(Err(error)); return Ok(()); }
        };
        // Claude makes final session writes while closing. Review the saved archive after that worker exits.
        if let Some(chat) = self.claude.chats.get_mut(&thread) {
            chat.live = None;
        }
        thread::Builder::new().name("kraken-claude-move-review".into()).spawn(move || {
            let store = crate::codex_handoff_store::Fences::for_profile(&source.profile);
            let _ = reply.send(wait_for_move_admission(&store, &thread, expires).map(|_| ()));
        })?;
        Ok(())
    }

    pub(super) fn start_claude_writer_release(
        &mut self, transfer: crate::codex_handoff_store::Transfer,
        peer: std::os::unix::net::UnixStream, expires: Instant,
        reply: Sender<Result<(), NativeSendError>>,
    ) -> io::Result<()> {
        use crate::codex_handoff_store::Fences;
        use crate::desktop_bridge::{chat_import, peer_connected};
        let source = match self.claude_move_source(transfer.thread.clone(), transfer.source_workspace.clone()) {
            Ok(source) if source.provider == transfer.provider => source,
            Ok(_) => { let _ = reply.send(Err(NativeSendError::WrongProvider)); return Ok(()); }
            Err(error) => { let _ = reply.send(Err(error)); return Ok(()); }
        };
        // The provider holds the admission lease until it has saved the session and closed.
        if let Some(chat) = self.claude.chats.get_mut(&transfer.thread) {
            chat.live = None;
        }
        thread::Builder::new().name("kraken-claude-move-release".into()).spawn(move || {
            let result = (|| {
                let store = Fences::for_profile(&source.profile);
                let _admission = wait_for_move_admission(&store, &transfer.thread, expires)?;
                if store.catalog_handoff(&transfer.thread).ok() != Some(crate::engine::CodexCatalogHandoff::Local) {
                    return Err(NativeSendError::Unavailable);
                }
                if chat_import::snapshot_digest(source).map_err(|_| NativeSendError::Unavailable)?
                    != transfer.manifest_sha256
                {
                    return Err(NativeSendError::Busy);
                }
                store.commit_if(transfer, || Instant::now() < expires && peer_connected(&peer))
                    .map(|_| ()).map_err(|_| NativeSendError::Unavailable)
            })();
            let _ = reply.send(result);
        })?;
        Ok(())
    }

    fn claude_send(&mut self, prompt: Prompt, options: TurnOptions) -> io::Result<()> {
        let Some(thread) = self.thread.clone() else {
            return Ok(());
        };
        self.claude_send_to(thread, prompt, options, TurnOrigin::UserPrompt)
    }

    fn claude_send_to(
        &mut self, thread: String, prompt: Prompt, options: TurnOptions, origin: TurnOrigin,
    ) -> io::Result<()> {
        self.claude_submit(thread, prompt, options, None, None, ClaudePromptOrigin::Turn(origin))
    }

    pub(super) fn claude_continue_on_owner(
        &mut self, review: crate::handoff::ReviewedContext, prompt: Prompt, options: TurnOptions,
        reply: Sender<Result<String, NativeSendError>>, safety: Option<ChatSafety>,
    ) -> io::Result<()> {
        if !matches!(&self.claude.catalog, Catalog::Ready(models)
            if models.iter().any(|model| model.id == review.model))
        {
            let _ = reply.send(Err(NativeSendError::Unavailable));
            return Ok(());
        }
        let Ok(session) = claude_store::new_session_id() else {
            let _ = reply.send(Err(NativeSendError::Unavailable));
            return Ok(());
        };
        let thread = claude_store::thread_id(&session);
        self.remember_native_draft(thread.clone(), review.workspace.clone());
        let reply = NativeSendReply(Some(NativeTurnReceipt::Continuation { reply, thread: thread.clone() }), safety);
        self.claude_send_existing(thread, review.workspace, prompt, options, reply, false, Some(review.text))
    }

    pub(super) fn claude_send_existing(
        &mut self,
        thread: String,
        workspace: PathBuf,
        prompt: Prompt,
        options: TurnOptions,
        reply: NativeSendReply,
        compaction: bool,
        context: Option<String>,
    ) -> io::Result<()> {
        let Some(session) = claude_store::session_id(&thread) else {
            reply.finish(Err(NativeSendError::InvalidInput));
            return Ok(());
        };
        if self.claude.recovered(&thread).is_some_and(|view| view.waiting) {
            reply.finish(Err(NativeSendError::Busy));
            return Ok(());
        }
        let Some(projects) = self.claude.setup.as_ref().and_then(ClaudeSetup::projects) else {
            reply.finish(Err(NativeSendError::Unavailable));
            return Ok(());
        };
        let reserved = self.native_draft_workspace(&thread);
        if reserved.is_some_and(|folder| folder != workspace) {
            reply.finish(Err(NativeSendError::WrongWorkspace));
            return Ok(());
        }
        let edit = match self.pending_claude_edit(&projects, session) {
            Ok(edit) => edit,
            Err(_) => { reply.finish(Err(NativeSendError::Unavailable)); return Ok(()) }
        };
        let (cwd, saved) = if let Some(draft) = &edit {
            if !native_workspace_matches(&draft.workspace, &workspace) {
                reply.finish(Err(NativeSendError::WrongWorkspace));
                return Ok(());
            }
            if compaction {
                reply.finish(Err(NativeSendError::Unavailable));
                return Ok(());
            }
            (workspace.clone(), false)
        } else if let Some((file, cwd)) = claude_store::find(&projects, session) {
            if !file.symlink_metadata().is_ok_and(|metadata| metadata.is_file()) {
                reply.finish(Err(NativeSendError::WrongWorkspace));
                return Ok(());
            }
            if native_workspace_matches(&cwd, &workspace) {
                (cwd, true)
            } else if file == claude_store::session_file(&projects, &workspace, session)
                && claude_store::session_has_workspace(&file, session, &workspace)
            {
                (workspace.clone(), true)
            } else {
                reply.finish(Err(NativeSendError::WrongWorkspace));
                return Ok(());
            }
        } else if reserved.is_some() || self.claude_recovered_workspace(&thread, &workspace) {
            (workspace.clone(), false)
        } else {
            reply.finish(Err(NativeSendError::Unavailable));
            return Ok(());
        };
        if let Some(chat) = self.claude.chats.get(&thread) {
            if !native_workspace_matches(&chat.workspace, &workspace) {
                reply.finish(Err(NativeSendError::WrongWorkspace));
                return Ok(());
            }
            if chat.busy() || !chat.queue.is_empty() {
                reply.finish(Err(NativeSendError::Busy));
                return Ok(());
            }
        }
        let Ok(flags) = self.claude.organization.workspace(&cwd) else {
            reply.finish(Err(NativeSendError::Unavailable));
            return Ok(());
        };
        if flags.get(session).is_some_and(|flags| flags.archived) {
            reply.finish(Err(NativeSendError::Unavailable));
            return Ok(());
        }
        self.claude.prune(self.thread.as_deref());
        if !self.claude.chats.contains_key(&thread) && self.claude.chats.len() >= CHAT_LIMIT {
            reply.finish(Err(NativeSendError::Busy));
            return Ok(());
        }
        self.claude.chats.entry(thread.clone()).or_insert_with(|| {
            let mut chat = Chat::new(session.into(), cwd, saved);
            chat.edit = edit;
            chat
        });
        let native = NativeClaudeSend { reply, prompt: prompt.clone(), compaction, queue_item: None };
        let origin = if compaction { TurnOrigin::Background } else { TurnOrigin::UserPrompt };
        self.claude_submit(thread, prompt, options, Some(native), context, ClaudePromptOrigin::Turn(origin))
    }

    fn claude_submit(
        &mut self,
        thread: String,
        prompt: Prompt,
        options: TurnOptions,
        native: Option<NativeClaudeSend>,
        context: Option<String>,
        origin: ClaudePromptOrigin,
    ) -> io::Result<()> {
        if self.claude.chats.get(&thread).is_some_and(|chat| !chat.busy()) {
            self.claude_commit_edit(&thread);
        }
        if let Some(chat) = self.claude.chats.get_mut(&thread)
            && chat.edit.is_some() && chat.live.is_none()
        {
            chat.started = false;
        }
        if self.history_archive.0.is_none() {
            return self.claude_submit_prepared(thread, prompt, options, native, context, origin);
        }
        let saved = self.claude.chats.get(&thread).filter(|chat| chat.started && chat.edit.is_none())
            .zip(self.claude.setup.as_ref().and_then(ClaudeSetup::projects));
        let Some((chat, projects)) = saved else {
            return self.claude_submit_prepared(thread, prompt, options, native, context, origin);
        };
        if chat.busy() {
            return self.claude_submit_failed(native, NativeSendError::Busy, "A turn is already running.");
        }
        let file = claude_store::session_file(&projects, &chat.workspace, &chat.session);
        let store = ArchiveStore(self.history_archive.0.clone(), None, None);
        let inbox = self.inbox.clone();
        self.claude.next_key += 1;
        let key = self.claude.next_key;
        let pending = ClaudeHistorySave { key, thread: thread.clone(), prompt, options, native, context, origin };
        let _ = thread::Builder::new().name("kraken-claude-history".into()).spawn(move || {
            let result = saved_history::checkpoint(&store, &pending.thread, &file);
            let _ = inbox.send(Input::ClaudeHistorySaved { pending, result });
        })?;
        self.claude.chats.get_mut(&thread).expect("Claude compaction chat").history_save = Some(key);
        Ok(())
    }

    fn claude_commit_edit(&mut self, thread: &str) {
        let Some(chat) = self.claude.chats.get_mut(thread).filter(|chat| chat.edit.is_some()) else { return };
        let Some(projects) = self.claude.setup.as_ref().and_then(ClaudeSetup::projects) else { return };
        let file = claude_store::session_file(&projects, &chat.workspace, &chat.session);
        if file.symlink_metadata().is_ok_and(|metadata| metadata.is_file())
            && claude_store::session_workspace(&file).as_deref() == Some(chat.workspace.as_path())
        {
            let claim = chat.live.as_mut().and_then(|live| live.edit_claim.take());
            let _claim = if claim.is_some() { claim } else {
                match self.replies.claim_claude_edit(&chat.session) {
                    Ok(claim) => Some(claim),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                    Err(_) => return,
                }
            };
            chat.edit = None;
            chat.started = true;
            self.replies.finish_claude_edit(&chat.session);
            self.catalog_revision += 1;
        }
    }

    pub(super) fn claude_history_saved(&mut self, pending: ClaudeHistorySave, result: io::Result<()>) -> io::Result<()> {
        let ClaudeHistorySave { key, thread, prompt, options, native, context, origin } = pending;
        let Some(chat) = self.claude.chats.get_mut(&thread).filter(|chat| chat.history_save == Some(key)) else {
            return self.claude_submit_failed(native, NativeSendError::Unavailable, "Open the Claude chat again to compact it.");
        };
        chat.history_save = None;
        if let Err(error) = result {
            if prompt.text.split_whitespace().next() == Some("/compact") {
                return self.claude_submit_failed(native, NativeSendError::Unavailable,
                    format!("Couldn't protect the saved Claude transcript before compacting: {error}"));
            }
            self.event(Event::Delta {
                thread: thread.clone(),
                text: format!("Couldn't save a local copy of the Claude transcript: {error}"),
                change: TranscriptUpdate::Message(TranscriptRole::Detail("Notice")),
            })?;
        }
        self.claude_submit_prepared(thread, prompt, options, native, context, origin)
    }

    fn claude_submit_prepared(
        &mut self,
        thread: String,
        prompt: Prompt,
        options: TurnOptions,
        native: Option<NativeClaudeSend>,
        context: Option<String>,
        origin: ClaudePromptOrigin,
    ) -> io::Result<()> {
        let Some(mut content) = content(&prompt) else {
            return self.claude_submit_failed(native, NativeSendError::InvalidInput,
                "Check the prompt and its attachments.");
        };
        if let Some(context) = context {
            content.insert(0, json!({"type":"text", "text":crate::handoff::provider_context(&context)}));
        }
        let Some(setup) = self.claude.setup.clone() else {
            return self.claude_submit_failed(native, NativeSendError::Unavailable,
                "Claude Code is not installed.");
        };
        let others_live = self
            .claude
            .chats
            .iter()
            .filter(|(id, chat)| **id != thread && chat.live.is_some())
            .count();
        self.claude.next_key += 1;
        let key = self.claude.next_key;
        let Some(chat) = self.claude.chats.get_mut(&thread) else {
            return self.claude_submit_failed(native, NativeSendError::Unavailable,
                "Select the Claude chat again.");
        };
        if chat.busy() {
            return self.claude_submit_failed(native, NativeSendError::Busy, "A turn is already running.");
        }
        // Unset menus keep the chat's current model and effort.
        let model = match options.model.as_deref() {
            None => chat.model.clone(),
            Some(id) => id
                .strip_prefix(MODEL_PREFIX)
                .filter(|model| *model != "default")
                .map(str::to_owned),
        };
        let effort = options.effort.or_else(|| chat.effort.clone());
        // A subsequent turn without an explicit speed selection uses the CLI's
        // default. This also keeps a queued or scheduled turn from inheriting Fast.
        let speed = match options.service_tier.as_deref() {
            None => None,
            Some("default") => Some(ClaudeSpeed::Standard),
            Some(FAST_TIER) if matches!(&self.claude.catalog, Catalog::Ready(models) if models.iter().any(|choice| {
                choice.id.strip_prefix(MODEL_PREFIX) == Some(model.as_deref().unwrap_or("default"))
                    && choice.service_tiers.iter().any(|tier| tier.id == FAST_TIER)
            })) => Some(ClaudeSpeed::Fast),
            _ => return self.claude_submit_failed(native, NativeSendError::InvalidInput,
                "Choose an available Claude response speed."),
        };
        let wakeups = self.claude.agent_wakeups.as_ref()
            .filter(|_| matches!(origin, ClaudePromptOrigin::Turn(TurnOrigin::UserPrompt)));
        if let Some(live) = &chat.live {
            let different_settings = chat.effort != effort || chat.speed != speed;
            let imported_access = setup.profile().ok().and_then(|profile| crate::claude_access::imported_digest(&profile));
            let access_changed = live.imported_access != imported_access;
            if live.monitor_watch.is_some() {
                if different_settings || access_changed {
                    return self.claude_submit_failed(native, NativeSendError::Busy,
                        "Wait for the Monitor wakeup or cancel it before starting Claude with different settings or sign-in.");
                }
            } else if different_settings || access_changed || live.wakeup.is_some() != wakeups.is_some() {
                chat.live = None;
            }
        }
        let prompt_id = match claude_store::new_session_id() {
            Ok(id) => id,
            Err(error) => return self.claude_submit_failed(native, NativeSendError::Unavailable,
                format!("Couldn't create a Claude message ID: {error}")),
        };
        let message = json!({
            "type":"user","session_id":"","parent_tool_use_id":null,"uuid":prompt_id,
            "message":{"role":"user","content":content}
        });
        if chat.live.is_none() {
            if others_live >= LIVE_LIMIT {
                return self.claude_submit_failed(native, NativeSendError::Busy, format!(
                    "Up to {LIVE_LIMIT} Claude chats can run at once. Wait for one to finish."));
            }
            chat.model = model;
            chat.effort = effort;
            chat.speed = speed;
            let claim = if chat.edit.is_some() {
                match self.replies.claim_claude_edit(&chat.session) {
                    Ok(claim) => Some(claim),
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => return self.claude_submit_failed(
                        native, NativeSendError::Busy, "This Claude edit is already being sent."),
                    Err(_) => return self.claude_submit_failed(
                        native, NativeSendError::Unavailable, "Reopen this Claude edit draft and try again."),
                }
            } else { None };
            match spawn(&setup, chat, key, self.inbox, &self.frame_slots, self.claude.journal.as_ref(), wakeups) {
                Ok(mut live) => {
                    live.edit_claim = claim;
                    chat.live = Some(live);
                    chat.initialize();
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    return self.claude_submit_failed(native, NativeSendError::Busy, OWNER_RECOVERING);
                }
                Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                    return self.claude_submit_failed(native, NativeSendError::Unavailable, error.to_string());
                }
                Err(error) => {
                    return self.claude_submit_failed(native, NativeSendError::Unavailable,
                        format!("Couldn't start Claude Code: {error}"));
                }
            }
        } else if chat.model != model {
            let target = model.as_deref().unwrap_or("default");
            let Some(request) = chat.control(json!({"subtype":"set_model","model":target})) else {
                chat.live = None;
                return self.claude_submit_failed(native, NativeSendError::Unavailable,
                    "Claude Code stopped before confirming the model switch. Your message was not sent.");
            };
            chat.model_request = Some(ClaudeModelChange {
                confirmation: ClaudeReceiptId::Control(request),
                deadline: Instant::now() + RESPONSE_TIMEOUT,
                model,
                message,
                native,
                origin,
            });
            return Ok(());
        }
        self.claude_write_prompt(&thread, &message, native, origin)
    }

    fn claude_write_prompt(
        &mut self, thread: &str, message: &Value, mut native: Option<NativeClaudeSend>, origin: ClaudePromptOrigin,
    ) -> io::Result<()> {
        let Some(chat) = self.claude.chats.get_mut(thread) else {
            return self.claude_submit_failed(native, NativeSendError::Unavailable,
                "Claude Code stopped before it received the prompt.");
        };
        let prompt = message["uuid"].as_str();
        if let (Some(journal), Some(prompt)) = (&mut self.claude.journal, prompt) {
            let account = chat.live.as_ref().and_then(|live| live.account.clone());
            if let Err(error) = journal.begin(&chat.session, prompt, account) {
                return self.claude_submit_failed(native, NativeSendError::Unavailable,
                    format!("Couldn't save recovery state for the Claude prompt: {error}"));
            }
        }
        let moved_prompt = chat.live.as_ref().filter(|live| live.move_context_pending).and_then(|_| {
            let mut prompt = message.clone();
            let content = prompt.pointer_mut("/message/content")?.as_array_mut()?;
            let first_word = content.first().and_then(|part| part["text"].as_str())
                .and_then(|text| text.split_whitespace().next());
            if first_word == Some("/compact") {
                return None;
            }
            content.push(json!({
                "type": "text",
                "text": format!("{}\n{}\n</kraken-provider-context>",
                    crate::handoff::PROVIDER_CONTEXT_START, crate::handoff::EXECUTION_MOVE_CONTEXT),
            }));
            Some(prompt)
        });
        if chat.queue_prompt(moved_prompt.as_ref().unwrap_or(message), self.inbox) {
            if moved_prompt.is_some() && let Some(live) = chat.live.as_mut() {
                live.move_context_pending = false;
            }
            chat.compaction_reply = native.take_if(|request| request.compaction)
                .map(|request| request.reply);
            let mut safety = native.as_ref().and_then(|native| native.reply.safety());
            let origin = match origin {
                ClaudePromptOrigin::Turn(origin) => origin,
                ClaudePromptOrigin::Queued(item, queued_safety) => {
                    safety = queued_safety;
                    chat.sending_queued = Some(item);
                    TurnOrigin::Background
                }
            };
            chat.pending_prompt_write = Some(ClaudePromptWrite { native, origin });
            self.apply_turn_safety(thread, safety);
            return Ok(());
        }
        if let (Some(journal), Some(prompt)) = (&mut self.claude.journal, prompt) {
            journal.change(&chat.session, prompt, Some(Receipt::Unknown), None, false);
        }
        self.claude_submit_failed(native, NativeSendError::Unavailable,
            "Claude Code stopped before it received the prompt.")
    }

    pub(super) fn claude_prompt_written(&mut self, key: u64) -> io::Result<()> {
        let Some(thread) = self.claude.thread_for(key) else { return Ok(()) };
        let Some(chat) = self.claude.chats.get_mut(&thread) else { return Ok(()) };
        let Some(ClaudePromptWrite { native, origin }) = chat.pending_prompt_write.take() else {
            return Ok(());
        };
        if chat.scheduled {
            return self.claude_schedule_prompt_written(&thread);
        }
        if let (Some(journal), Some(prompt)) = (&mut self.claude.journal, chat.prompt_id.as_deref()) {
            journal.change(&chat.session, prompt, Some(Receipt::Written), None, false);
        }
        self.claude_submit_event(Event::TurnAccepted { thread }, native, origin)
    }

    fn claude_submit_failed(
        &self,
        native: Option<NativeClaudeSend>,
        error: NativeSendError,
        message: impl Into<String>,
    ) -> io::Result<()> {
        if let Some(native) = native {
            native.reply.finish(Err(error));
            Ok(())
        } else {
            self.event(Event::Finished(message.into()))
        }
    }

    fn claude_submit_event(
        &mut self, event: Event, native: Option<NativeClaudeSend>, origin: TurnOrigin,
    ) -> io::Result<()> {
        if let Event::TurnAccepted { thread } = &event
            && matches!(origin, TurnOrigin::UserPrompt)
        {
            self.guard.user_turn(thread);
        }
        let Some(native) = native else {
            return self.event(event);
        };
        if let Event::TurnAccepted { thread } = event {
            if let Some(item) = native.queue_item
                && let Some(chat) = self.claude.chats.get_mut(&thread)
            {
                chat.queue.retain(|(id, _, _)| *id != item);
                self.claude_queue_event(&thread)?;
            }
            self.publish_native_chat(&thread)?;
            self.event(Event::TurnAccepted { thread: thread.clone() })?;
            self.event(Event::Delta {
                thread,
                text: clean(&native.prompt.transcript_text(), INPUT_LIMIT),
                change: TranscriptUpdate::UserImages(native.prompt.attachments),
            })?;
            native.reply.finish(Ok(()));
        }
        Ok(())
    }

    pub(super) fn claude_organize(&mut self, mutation: ThreadMutation) -> io::Result<()> {
        if matches!(mutation.change, ThreadChange::ForkBefore(_)) {
            return self.prepare_claude_edit(mutation);
        }
        let workspace = &mutation.workspace;
        let thread = mutation.id.as_str();
        let change = &mutation.change;
        if !matches!(change, ThreadChange::Pin(_) | ThreadChange::Archive | ThreadChange::Restore) {
            return self.refuse_thread_change(mutation, NativeSendError::WrongProvider,
                "Use Claude Code to rename, fork or delete Claude chats.".into());
        }
        let session = claude_store::session_id(thread).expect("routed Claude thread");
        let folder_matches = self.claude.setup.as_ref().and_then(ClaudeSetup::projects)
            .map(|projects| claude_store::session_file(&projects, workspace, session))
            .and_then(|file| claude_store::session_workspace(&file))
            .as_deref() == Some(workspace.as_path());
        if !folder_matches {
            return self.refuse_thread_change(mutation, NativeSendError::WrongWorkspace,
                "This Claude chat isn't saved in the selected project.".into());
        }
        let archiving = *change == ThreadChange::Archive;
        if archiving && self.claude.chats.get(thread).is_some_and(|chat| {
            chat.busy() || chat.title_request.is_some() || !chat.queue.is_empty()
        }) {
            return self.refuse_thread_change(mutation, NativeSendError::Busy,
                "Finish the active or queued work before archiving this chat.".into());
        }
        let result = self.claude.organization.update(workspace, session, |flags| match change {
            ThreadChange::Pin(pinned) => flags.pinned = *pinned,
            ThreadChange::Archive => flags.archived = true,
            ThreadChange::Restore => flags.archived = false,
            _ => unreachable!(),
        });
        if let Err(error) = result {
            return self.refuse_thread_change(mutation, NativeSendError::Unavailable,
                format!("Couldn't update the Claude chat: {error}"));
        }
        if archiving && self.thread.as_deref() != Some(thread) {
            self.retire_opening_history(thread)?;
        }
        self.finish_thread_change(mutation, None)
    }

    fn claude_resume(&mut self, thread: String) -> io::Result<()> {
        let Some(projects) = self.claude.setup.as_ref().and_then(ClaudeSetup::projects) else {
            return self.event(Event::Finished(
                "Install Claude Code to open Claude chats.".into(),
            ));
        };
        let session = claude_store::session_id(&thread)
            .expect("routed Claude thread")
            .to_owned();
        let source = match self.pending_claude_edit(&projects, &session) {
            Ok(Some(draft)) => ClaudeHistoryRead::Edit { projects, session, draft, cursor: None },
            Ok(None) => ClaudeHistoryRead::Resume {
                workspace: self.claude.chats.get(&thread).map(|chat| chat.workspace.clone()).or_else(|| {
                    let file = claude_store::session_file(&projects, self.workspace, &session);
                    claude_store::session_has_workspace(&file, &session, self.workspace)
                        .then(|| self.workspace.to_owned())
                }),
                projects, session,
                organization: self.claude.organization.clone(),
            },
            Err(error) => return self.event(Event::Finished(error.to_string())),
        };
        self.retire_history_view()?;
        let view = self.history_reads.get_mut().view;
        self.build_saved_history(view, thread, false, PageSource::Claude(source))
    }

    fn pending_claude_edit(&self, projects: &Path, session: &str) -> io::Result<Option<EditDraft>> {
        let Some(draft) = self.replies.claude_edit(session)? else { return Ok(None) };
        let file = claude_store::session_file(projects, &draft.workspace, session);
        if file.symlink_metadata().is_ok_and(|metadata| metadata.is_file())
            && claude_store::session_workspace(&file).as_deref() == Some(draft.workspace.as_path())
        {
            match self.replies.claim_claude_edit(session) {
                Ok(_claim) => { self.replies.finish_claude_edit(session); return Ok(None) }
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) => return Err(error),
            }
        }
        Ok(Some(draft))
    }

    pub(super) fn can_continue_saved_claude(&self, thread: &str, workspace: &Path) -> bool {
        let Some((projects, session)) = self.claude.setup.as_ref().and_then(ClaudeSetup::projects)
            .zip(claude_store::session_id(thread)) else { return false };
        let file = claude_store::session_file(&projects, workspace, session);
        self.claude.organization.workspace(workspace).is_ok_and(|sessions| {
            sessions.get(session).is_none_or(|flags| !flags.archived)
        }) && self.claude.chats.get(thread).is_none_or(|chat| !chat.busy() && chat.queue.is_empty())
            && file.symlink_metadata().is_ok_and(|metadata| metadata.is_file())
            && claude_store::session_workspace(&file).is_some_and(|cwd| native_workspace_matches(&cwd, workspace))
    }

    pub(super) fn read_native_claude_history(&mut self, read: super::NativeHistoryRead) -> io::Result<()> {
        let Some(projects) = self.claude.setup.as_ref().and_then(ClaudeSetup::projects) else {
            read.reject(NativeSendError::Unavailable);
            return Ok(());
        };
        let session = claude_store::session_id(&read.thread).expect("routed Claude thread").to_owned();
        match self.pending_claude_edit(&projects, &session) {
            Ok(Some(draft)) => {
                if !native_workspace_matches(&draft.workspace, &read.workspace) {
                    read.reject(NativeSendError::WrongWorkspace);
                    return Ok(());
                }
                let source = ClaudeHistoryRead::Edit { projects, session, draft, cursor: read.cursor.clone() };
                return self.build_native_history(read, PageSource::Claude(source));
            }
            Err(_) => { read.reject(NativeSendError::Unavailable); return Ok(()) }
            Ok(None) => {}
        }
        let source = if self.claude.has_chat(&read.thread)
            || self.claude_recovered_workspace(&read.thread, &read.workspace)
        {
            match &read.cursor {
                Some(cursor) => ClaudeHistoryRead::Earlier {
                    file: claude_store::session_file(&projects, &read.workspace, &session),
                    cursor: cursor.clone(),
                },
                None => ClaudeHistoryRead::Resume {
                    projects,
                    session,
                    workspace: Some(read.workspace.clone()),
                    organization: self.claude.organization.clone(),
                },
            }
        } else {
            ClaudeHistoryRead::Continuation {
                projects,
                session,
                workspace: read.workspace.clone(),
                cursor: read.cursor.clone(),
            }
        };
        self.build_native_history(read, PageSource::Claude(source))
    }

    fn claude_recovered_workspace(&self, thread: &str, workspace: &Path) -> bool {
        self.claude.recovered(thread).is_some_and(|view| native_workspace_matches(view.workspace, workspace))
            || self.native_outcomes.iter().any(|outcome| outcome.thread == thread && outcome.recovered
                && native_workspace_matches(&outcome.workspace, workspace))
    }

    pub(super) fn claude_history_opened(
        &mut self,
        thread: String,
        session: String,
        workspace: PathBuf,
        page: crate::transcript::Transcript,
        next: Option<String>,
        edit: Option<EditDraft>,
    ) -> io::Result<()> {
        let released = self.claude_move_profile(&workspace).is_ok_and(|profile| {
            crate::codex_handoff_store::Fences::for_profile(&profile).catalog_handoff(&thread).ok()
                != Some(crate::engine::CodexCatalogHandoff::Local)
        });
        if self.thread.as_deref() != Some(thread.as_str()) {
            self.detach()?;
        }
        if !self.claude.chats.contains_key(&thread) {
            self.claude.prune(None);
            let mut chat = Chat::new(session, workspace, edit.is_none());
            chat.edit = edit;
            self.claude.chats.insert(thread.clone(), chat);
        }
        self.thread = Some(thread.clone());
        self.event(Event::Attached(thread.clone()))?;
        self.event(Event::History {
            thread: thread.clone(),
            page,
            older: false,
            next,
        })?;
        if self.claude.retrying_rate_limit(&thread) {
            self.show_rate_limit_retry(&thread, true)?;
        }
        if released {
            self.event(Event::CodexWriterConflict { thread, writer: crate::engine::CodexWriter::Released })?;
        }
        Ok(())
    }

    fn claude_older_history(&mut self, thread: String, cursor: String) -> io::Result<()> {
        if self.thread.as_deref() != Some(thread.as_str()) {
            return self.event(Event::Finished("Select the chat for this history page.".into()));
        }
        let Some((chat, projects)) = self.claude.chats.get(&thread)
            .zip(self.claude.setup.as_ref().and_then(ClaudeSetup::projects)) else {
            return self.event(Event::Finished("Claude history is unavailable.".into()));
        };
        let view = self.history_reads.get_mut().view;
        if self.history_reads.get_mut().loading_older(&thread) {
            return Ok(());
        }
        let source = if let Some(draft) = &chat.edit {
            ClaudeHistoryRead::Edit { projects, session: chat.session.clone(), draft: draft.clone(), cursor: Some(cursor) }
        } else {
            let file = claude_store::session_file(&projects, &chat.workspace, &chat.session);
            ClaudeHistoryRead::Earlier { file, cursor }
        };
        let page = PageSource::Claude(source);
        self.build_saved_history(view, thread, true, page)
    }

    fn claude_interrupt(&mut self, cause: ClaudeStop) -> io::Result<()> {
        let Some(thread) = self.thread.clone() else {
            return Ok(());
        };
        self.claude_interrupt_thread(&thread, cause)
    }

    /// Stops the running turn in `thread`. A repeated deliberate Stop ends it locally.
    pub(super) fn claude_interrupt_thread(
        &mut self,
        thread: &str,
        cause: ClaudeStop,
    ) -> io::Result<()> {
        self.claude_interrupt_with_reply(thread, cause, None)
    }

    pub(super) fn claude_remote_stop(&mut self, thread: &str, reply: NativeSendReply) -> io::Result<()> {
        self.claude_interrupt_with_reply(thread, ClaudeStop::RemoteUser, Some(reply))
    }

    fn claude_interrupt_with_reply(
        &mut self, thread: &str, cause: ClaudeStop, reply: Option<NativeSendReply>,
    ) -> io::Result<()> {
        let Some(chat) = self.claude.chats.get_mut(thread) else {
            return Ok(());
        };
        if !chat.running {
            return Ok(());
        }
        if !matches!(cause, ClaudeStop::Followup) {
            chat.steer_next = None;
        }
        if matches!(cause, ClaudeStop::User | ClaudeStop::RemoteUser)
            && let (Some(journal), Some(prompt)) = (&mut self.claude.journal, chat.prompt_id.as_deref())
        {
            journal.change(&chat.session, prompt, None, None, true);
        }
        let outcome = if chat.interrupted.is_some() {
            if !matches!(cause, ClaudeStop::User) {
                if let Some(reply) = reply {
                    let written = chat.interrupt_written.load(Ordering::Acquire);
                    if written && matches!(cause, ClaudeStop::RemoteUser) {
                        chat.interrupted = Some(cause);
                    }
                    reply.finish(written.then_some(()).ok_or(NativeSendError::Busy));
                }
                return Ok(());
            }
            "close_after_repeated_stop"
        } else {
            let request = chat.request_id();
            let report = Arc::clone(&chat.interrupt_written);
            let label = cause.label();
            let scheduled_thread = chat.scheduled.then(|| thread.to_owned());
            let inbox = self.inbox.clone();
            let written = WriteReceipt::new(move |sent| {
                report.store(sent, Ordering::Release);
                let _ = inbox.send(Input::ClaudeWriteLog { cause: label,
                    outcome: if sent { "interrupt_sent" } else { "interrupt_write_failed" } });
                if !sent && let Some(thread) = scheduled_thread {
                    let _ = inbox.send(Input::ClaudeScheduleStopWriteFailed(thread));
                }
                if let Some(reply) = reply {
                    reply.finish(sent.then_some(()).ok_or(NativeSendError::Unavailable));
                }
            });
            if let Some(live) = &chat.live
                && live.send(&json!({"type":"control_request","request_id":request,"request":{"subtype":"interrupt"}}), written)
            {
                chat.interrupted = Some(cause);
                return self.retire_stopping_approvals(thread);
            }
            if matches!(cause, ClaudeStop::RemoteUser) {
                return Ok(());
            }
            "close_after_interrupt_write_failed"
        };
        log_cancellation(cause.label(), outcome);
        chat.live = None;
        chat.running = false;
        chat.interrupted = None;
        if let (Some(journal), Some(prompt)) = (&mut self.claude.journal, chat.prompt_id.as_deref()) {
            journal.change(&chat.session, prompt, Some(Receipt::Stopped), None, false);
        }
        let pending = chat.pending_prompt_write.take();
        let workspace = chat.workspace.clone();
        self.clear_claude_turn(thread)?;
        self.remember_native_outcome(thread, workspace, "stopped", None)?;
        if let Some(pending) = pending {
            if pending.native.is_none() && self.thread.as_deref() == Some(thread) {
                return self.event(Event::Finished("Claude Code stopped before it received the prompt.".into()));
            }
            return Ok(());
        }
        self.event(Event::TurnFinished {
            thread: thread.to_owned(),
            status: "Interrupted".into(),
            notice: None,
        })
    }

    /// Loads the plan's model catalog and its usage with one short-lived CLI.
    pub(super) fn claude_catalog(&mut self) {
        if !matches!(self.claude.catalog, Catalog::Idle | Catalog::Failed) {
            return;
        }
        self.claude.native_catalog = None;
        let started = self.start_probe(true);
        if !started && let Some(journal) = &mut self.claude.journal {
            journal.observe_account(None);
        }
        if started {
            self.claude.usage_read = Some(Instant::now());
        }
        if let Some(status) = &mut self.owner_quota
            && status.claude != UsageState::NotConfigured
        {
            status.claude = if started { UsageState::Refreshing } else { UsageState::Unavailable };
        }
        self.claude.catalog = if started {
            Catalog::Loading
        } else {
            Catalog::Failed
        };
    }

    pub(super) fn claude_list_native_models(&mut self, reply: NativeModelsReply) {
        if self.claude.account_job.is_some() {
            reply.finish(Err(NativeSendError::Busy));
            return;
        }
        if let Some(models) = &self.claude.native_catalog {
            if !models.is_empty() {
                reply.finish(Ok(NativeModelCatalog { models: models.clone(), incomplete: false }));
                return;
            }
            if matches!(self.claude.catalog, Catalog::Loading) {
                reply.finish(Err(NativeSendError::Unavailable));
                return;
            }
        }
        self.claude_catalog();
        if !matches!(self.claude.catalog, Catalog::Loading) {
            reply.finish(Err(NativeSendError::Unavailable));
        } else if self.claude.native_model_waiters.len() >= NATIVE_MODEL_WAITER_LIMIT {
            reply.finish(Err(NativeSendError::Busy));
        } else {
            self.claude.native_model_waiters.push(reply);
        }
    }

    pub(super) fn claude_native_catalog(&mut self, generation: u64, models: &[ModelChoice]) {
        if generation != self.claude.catalog_generation {
            return;
        }
        let models: Vec<_> = models.iter().filter_map(|model| {
            Some(NativeModel {
                id: model.id.strip_prefix(MODEL_PREFIX)?.to_owned(),
                label: model.name.strip_prefix("Claude · ").unwrap_or(&model.name).to_owned(),
                efforts: model.efforts.clone(),
                service_tiers: model.service_tiers.clone(),
            })
        }).collect();
        for reply in self.claude.native_model_waiters.drain(..) {
            if models.is_empty() {
                reply.finish(Err(NativeSendError::Unavailable));
            } else {
                reply.finish(Ok(NativeModelCatalog { models: models.clone(), incomplete: false }));
            }
        }
        self.claude.native_catalog = Some(models);
    }

    /// Reads plan usage, through an idle chat's CLI when one is running and
    /// a short-lived one otherwise. Unforced reads are rate-limited.
    fn claude_usage(&mut self, force: bool) {
        if self.claude.setup.is_none()
            || !force
                && self
                    .claude
                    .usage_read
                    .is_some_and(|read| read.elapsed() < USAGE_INTERVAL)
        {
            return;
        }
        self.claude.usage_read = Some(Instant::now());
        let foreground = self.thread.clone();
        let mut idle: Vec<_> = self
            .claude
            .chats
            .iter_mut()
            .filter(|(_, chat)| chat.live.is_some() && !chat.running && chat.model_request.is_none())
            .collect();
        idle.sort_by_key(|(thread, _)| Some(thread.as_str()) != foreground.as_deref());
        if let Some((_, chat)) = idle.into_iter().next() {
            chat.usage_request =
                chat.control(json!({"subtype":"get_usage","skip_behaviors":true}));
            if chat.usage_request.is_some() {
                return;
            }
        }
        if !self.claude.usage_probe {
            self.claude.usage_probe = self.start_probe(false);
        }
    }

    pub(super) fn refresh_owner_claude_quota(&mut self) {
        let Some(status) = self.owner_quota else { return };
        if matches!(status.claude, UsageState::NotConfigured | UsageState::Refreshing) {
            return;
        }
        if !self.claude.usage_probe {
            self.claude.usage_probe = self.start_probe(false);
        }
        if let Some(status) = &mut self.owner_quota {
            status.claude = if self.claude.usage_probe {
                UsageState::Refreshing
            } else {
                UsageState::RefreshFailed
            };
        }
    }

    fn start_probe(&mut self, catalog: bool) -> bool {
        let Some(setup) = self.claude.setup.clone() else {
            return false;
        };
        let inbox = self.inbox.clone();
        let generation = self.claude.catalog_generation;
        let read_account = catalog || self.owner_quota.is_some();
        let recovery = self.claude.journal.is_some();
        let cancelled = Arc::clone(&self.claude_probes.cancelled);
        self.claude_probes.workers.retain(|worker| !worker.is_finished());
        let worker = thread::Builder::new()
            .name("kraken-claude-probe".into())
            .spawn(move || {
                let mut requests = vec![(
                    USAGE_REQUEST,
                    json!({"subtype":"get_usage","skip_behaviors":true}),
                )];
                if read_account {
                    requests.insert(
                        0,
                        (CATALOG_REQUEST, json!({"subtype":"initialize","hooks":null})),
                    );
                }
                let mut answers = probe(&setup, &requests, &cancelled, |id, answer| {
                    if catalog && id == CATALOG_REQUEST {
                        let _ = inbox.send(Input::NativeClaudeCatalog {
                            generation,
                            models: models(answer),
                        });
                    }
                });
                let initialize = answers.remove(CATALOG_REQUEST);
                let recovery_account = (catalog && recovery).then(|| {
                    initialize.as_ref().and_then(|answer| engine_claude_journal::account(&answer["account"]))
                }).flatten();
                let _ = inbox.send(Input::ClaudeProbe {
                    catalog,
                    generation,
                    recovery_account,
                    signed_in: initialize.as_ref().and_then(|answer| {
                        let source = answer["account"]["tokenSource"].as_str()?;
                        Some(!source.is_empty() && source != "none")
                    }),
                    models: initialize.map(|answer| models(&answer)),
                    usage: answers.remove(USAGE_REQUEST),
                });
            });
        match worker {
            Ok(worker) => {
                self.claude_probes.workers.push(worker);
                true
            }
            Err(_) => false,
        }
    }

    pub(super) fn claude_probe(
        &mut self,
        catalog: bool,
        generation: u64,
        signed_in: Option<bool>,
        recovery_account: Option<String>,
        models: Option<Vec<ModelChoice>>,
        usage: Option<Value>,
    ) -> io::Result<()> {
        if generation != self.claude.catalog_generation {
            return Ok(());
        }
        if !catalog {
            self.claude.usage_probe = false;
        } else if let Some(journal) = &mut self.claude.journal {
            journal.observe_account(recovery_account);
        }
        if signed_in.is_some() {
            self.event(Event::ClaudeAccount {
                signed_in,
                pending: false,
                message: String::new(),
            })?;
        }
        if let Some(status) = &mut self.owner_quota {
            status.claude = if signed_in == Some(false) {
                self.claude.quota = Quota::default();
                UsageState::SignedOut
            } else if let Some((usage, available)) = usage.as_ref().and_then(|usage| {
                usage["rate_limits_available"].as_bool().map(|available| (usage, available))
            }) {
                self.claude.quota.set_claude_usage(usage);
                if available { UsageState::Ready } else { UsageState::Unavailable }
            } else if signed_in == Some(true) || self.claude.quota.buckets().next().is_some() {
                UsageState::RefreshFailed
            } else {
                UsageState::Unavailable
            };
        } else if let Some(usage) = usage {
            self.claude.quota.set_claude_usage(&usage);
        }
        // Always answer, so a manual refresh never waits forever.
        self.quota_event()?;
        if catalog {
            if self.claude.native_catalog.is_none() {
                self.claude_native_catalog(generation, models.as_deref().unwrap_or(&[]));
            }
            self.claude.catalog = match models {
                Some(models) if !models.is_empty() => Catalog::Ready(models),
                _ => Catalog::Failed,
            };
            if matches!(self.claude.catalog, Catalog::Ready(_))
                || self.claude.codex_models.is_some()
            {
                self.event(Event::Models(self.claude.models()))?;
            }
        }
        Ok(())
    }

    /// Signs in to or out of Claude Code, or reports its state. Sign-in runs
    /// `claude auth login`, which opens the browser; Kraken never sees
    /// the credentials. Asking again while a sign-in is open cancels it.
    pub(super) fn claude_account(&mut self, change: ClaudeAccountChange) -> io::Result<()> {
        let Some(setup) = self.claude.setup.clone() else {
            return self.claude_account_message("Install Claude Code, then restart Kraken to use Claude.", false);
        };
        if let Some(job) = &self.claude.account_job {
            if change == ClaudeAccountChange::Status {
                return self.claude_account_message("A Claude sign-in is still open in your browser.", true);
            }
            job.cancelled.store(true, Ordering::Release);
            return Ok(());
        }
        if change == ClaudeAccountChange::SignOut && self.claude.chats.values().any(|c| c.running) {
            return self.claude_account_message("Wait for Claude chats to finish before signing out.", false);
        }
        let job = Arc::new(AtomicBool::new(false));
        let inbox = self.inbox.clone();
        let cancelled = Arc::clone(&job);
        let shutdown = Arc::clone(&self.claude_probes.cancelled);
        let worker = thread::Builder::new()
            .name("kraken-claude-account".into())
            .spawn(move || {
                let outcome = match change {
                    ClaudeAccountChange::SignIn => run_auth(&setup, &["login", "--claudeai"], &cancelled),
                    ClaudeAccountChange::SignOut => run_auth(&setup, &["logout"], &cancelled),
                    ClaudeAccountChange::Status => Ok(()),
                };
                let status = auth_status_until_cancelled(&setup, &shutdown);
                let _ = inbox.send(Input::ClaudeAccount {
                    job: cancelled,
                    change,
                    outcome,
                    status,
                });
            });
        let Ok(worker) = worker else {
            return self.claude_account_message("Couldn't start Claude Code.", false);
        };
        self.claude.account_job = Some(ClaudeAccountJob { cancelled: job, worker });
        if change == ClaudeAccountChange::SignIn {
            self.claude_account_message("Finish signing in to Claude in your browser…", true)?;
        }
        Ok(())
    }

    fn claude_account_message(&self, message: &'static str, pending: bool) -> io::Result<()> {
        self.owner_account_notice(true, message, pending);
        self.event(Event::ClaudeAccount { signed_in: None, pending, message: message.into() })
    }

    pub(super) fn claude_account_done(
        &mut self,
        job: &Arc<AtomicBool>,
        change: ClaudeAccountChange,
        outcome: Result<(), String>,
        status: Result<(bool, String), String>,
    ) -> io::Result<()> {
        let current = self
            .claude
            .account_job
            .as_ref()
            .is_some_and(|open| Arc::ptr_eq(&open.cancelled, job));
        if !current {
            return Ok(());
        }
        self.claude.account_job = None;
        let signed_in = status.as_ref().ok().map(|(signed_in, _)| *signed_in);
        if job.load(Ordering::Acquire) {
            let message = "Cancelled the open Claude sign-in.";
            self.owner_account_notice(true, message, false);
            return self.event(Event::ClaudeAccount { signed_in, pending: false, message: message.into() });
        }
        let message = match (&outcome, &status) {
            (_, Ok((true, method))) if change == ClaudeAccountChange::Status => {
                format!("Claude Code is signed in ({method}).")
            }
            (_, Ok((false, _))) if change == ClaudeAccountChange::Status => {
                "Claude Code isn't signed in.".into()
            }
            (_, Ok((true, method))) if change == ClaudeAccountChange::SignIn => {
                format!("Signed in to Claude ({method}).")
            }
            (_, Ok((false, _))) if change == ClaudeAccountChange::SignOut => {
                "Signed out of Claude.".into()
            }
            (Err(reason), _) => format!("Claude account change didn't finish: {reason}"),
            (Ok(()), Err(reason)) => format!("Couldn't read the Claude sign-in state: {reason}"),
            (Ok(()), Ok(_)) => "Claude account change didn't finish.".into(),
        };
        if change != ClaudeAccountChange::Status {
            if let Some(journal) = &mut self.claude.journal {
                journal.invalidate_account();
            }
            self.native_outcomes.retain(|result| !result.recovered || !claude_store::is_thread(&result.thread));
            self.clear_provider_turn_usage(true)?;
            // Chats pick up the new account when their CLI restarts; idle ones restart now.
            for chat in self.claude.chats.values_mut().filter(|chat| {
                !chat.running && chat.model_request.is_none()
            }) {
                chat.live = None;
            }
            self.claude.catalog_generation = self.claude.catalog_generation.wrapping_add(1);
            self.claude.usage_probe = false;
            if self.owner_quota.is_some() {
                self.claude.quota = Quota::default();
            }
            self.claude.native_model_waiters.clear();
            self.claude.catalog = Catalog::Idle;
            self.claude_catalog();
            if signed_in == Some(false) {
                self.claude.quota.set_claude_usage(&Value::Null);
                self.quota_event()?;
            }
        }
        if signed_in == Some(false) && let Some(status) = &mut self.owner_quota {
            status.claude = UsageState::SignedOut;
            self.claude.quota = Quota::default();
        }
        let owner_message = match (change, signed_in) {
            (ClaudeAccountChange::Status, Some(true)) => "Claude Code is signed in.",
            (ClaudeAccountChange::Status, Some(false)) => "Claude Code isn't signed in.",
            (ClaudeAccountChange::SignIn, Some(true)) => "Signed in to Claude.",
            (ClaudeAccountChange::SignOut, Some(false)) => "Signed out of Claude.",
            _ => "Claude Code could not complete the account request.",
        };
        self.owner_account_notice(true, owner_message, false);
        self.event(Event::ClaudeAccount {
            signed_in,
            pending: false,
            message,
        })
    }

    pub(super) fn claude_frame(&mut self, key: u64, frame: Value) -> io::Result<()> {
        let Some(thread) = self.claude.thread_for(key) else {
            return Ok(());
        };
        if let Some(chat) = self.claude.chats.get(&thread)
            && let Some(live) = &chat.live
            && let Some(receipt) = ClaudeReceiptId::from_frame(&frame, &chat.session)
        {
            live.received.lock().expect("Claude reply receipt lock").remove(&receipt);
        }
        let foreground = self.thread.as_deref() == Some(thread.as_str());
        let main_agent = frame["parent_tool_use_id"].is_null();
        match frame["type"].as_str() {
            Some("system") if frame["subtype"] == "init" => {
                if let Some(chat) = self.claude.chats.get_mut(&thread) {
                    chat.started = true;
                    if let Some(live) = chat.live.as_mut() {
                        live.synthetic_context =
                            supports_synthetic_context(frame["claude_code_version"].as_str());
                    }
                }
            }
            Some("system") if frame["subtype"] == "compact_boundary" && main_agent => {
                if let Some(chat) = self.claude.chats.get_mut(&thread)
                    && chat.running
                    && frame["session_id"].as_str() == Some(chat.session.as_str())
                    && let Some(id) = frame["uuid"].as_str().filter(|id| valid_id(id))
                    && chat.compact_boundary.as_deref() != Some(id)
                {
                    chat.compact_boundary = Some(id.to_owned());
                    chat.compacted = true;
                    if foreground {
                        self.event(Event::Delta {
                            thread: thread.clone(),
                            text: "Earlier chat context was compacted.".into(),
                            change: TranscriptUpdate::Message(TranscriptRole::Detail("Context")),
                        })?;
                    }
                }
            }
            Some("system") if frame["subtype"] == "task_started" && main_agent => {
                if let Some(chat) = self.claude.chats.get_mut(&thread)
                    && chat.running
                    && frame["session_id"].as_str() == Some(chat.session.as_str())
                    && let Some(turn) = chat.live.as_mut().and_then(|live| live.wakeup.as_mut())
                    && let Some(tool_id) = frame["tool_use_id"].as_str().filter(|id| valid_id(id))
                    && let Some(run) = monitor_run(&frame)
                    && turn.started_tasks.len() < MONITOR_TRACK_LIMIT
                    && !turn.started_tasks.iter().any(|(id, started)| id == tool_id && *started == run)
                {
                    turn.started_tasks.push((tool_id.into(), run));
                }
            }
            Some("system") if frame["subtype"] == "task_notification" && main_agent => {
                let released = self.claude_monitor_finished(&thread, &frame)?;
                if self.claude.chats.get(&thread).is_some_and(|chat| {
                    frame["session_id"].as_str() == Some(&chat.session)
                }) && let Some((label, text)) = claude_store::task_failure(&frame)
                {
                    let fresh = frame["uuid"].as_str().filter(|id| claude_store::is_uuid(id))
                        .is_none_or(|id| {
                            let notice = claude_store::TaskNotice {
                                id: id.to_owned(),
                                failed: frame["status"] == "failed",
                                text: text.clone(),
                            };
                            self.replies.remember_claude_task_notice(&thread, notice)
                                .unwrap_or_else(|error| {
                                    eprintln!("Couldn't save the Claude task notice: {error}");
                                    true
                                })
                        });
                    if foreground && fresh {
                        self.event(Event::Delta {
                            thread: thread.clone(),
                            text,
                            change: TranscriptUpdate::Message(TranscriptRole::Detail(label)),
                        })?;
                    }
                }
                if released && !foreground {
                    self.claude_detached(&thread);
                }
            }
            Some("system") if frame["subtype"] == "task_updated" && main_agent => {
                if self.claude_monitor_finished(&thread, &frame)? && !foreground {
                    self.claude_detached(&thread);
                }
            }
            Some("stream_event") if main_agent => {
                if frame["event"]["type"] == "message_start"
                    && let Some(chat) = self.claude.chats.get_mut(&thread)
                    && frame["session_id"].as_str() == Some(chat.session.as_str())
                    && chat.rate_limit == Some(NativeRateLimit::Retrying)
                {
                    chat.rate_limit = None;
                    self.show_rate_limit_retry(&thread, false)?;
                }
                self.claude_stream(&thread, foreground, frame["session_id"].as_str(), &frame["event"])?
            }
            Some("assistant") if main_agent => {
                self.claude_assistant(&thread, foreground, &frame)?
            }
            Some("user") if main_agent && frame["isReplay"] == true && frame["message"]["role"] == "user" => {
                if let (Some(journal), Some(chat)) = (&mut self.claude.journal, self.claude.chats.get(&thread))
                    && chat.running && frame["session_id"].as_str() == Some(chat.session.as_str())
                    && let Some(prompt) = chat.prompt_id.as_deref()
                    && frame["uuid"].as_str() == Some(prompt)
                {
                    journal.change(&chat.session, prompt, Some(Receipt::Accepted), None, false);
                }
                // The provider's receipt, not the stdin write, takes a sent item off the queue.
                if let Some(chat) = self.claude.chats.get_mut(&thread)
                    && chat.sending_queued.is_some()
                    && frame["session_id"].as_str() == Some(chat.session.as_str())
                    && chat.prompt_id.is_some() && frame["uuid"].as_str() == chat.prompt_id.as_deref()
                    && let Some(item) = chat.sending_queued.take()
                {
                    chat.queue.retain(|(id, _, _)| *id != item);
                    self.claude_queue_event(&thread)?;
                }
            }
            Some("user") => self.claude_tool_results(&thread, foreground && main_agent, &frame)?,
            Some("result") if main_agent => self.claude_result(&thread, foreground, &frame)?,
            Some("system") if frame["subtype"] == "api_retry"
                && frame["error_status"].as_u64() == Some(429) && frame["error"] == "rate_limit" =>
            {
                if let Some(chat) = self.claude.chats.get_mut(&thread)
                    && chat.running && chat.interrupted.is_none()
                    && frame["session_id"].as_str() == Some(chat.session.as_str())
                    && chat.rate_limit.replace(NativeRateLimit::Retrying) != Some(NativeRateLimit::Retrying)
                {
                    self.show_rate_limit_retry(&thread, true)?;
                }
            }
            Some("rate_limit_event") => {
                let info = &frame["rate_limit_info"];
                if let Some(chat) = self.claude.chats.get_mut(&thread)
                    && chat.running
                    && frame["session_id"].as_str() == Some(chat.session.as_str())
                    && let Some(status) = info["status"].as_str()
                {
                    let previous = chat.rate_limit;
                    chat.rate_limit = match status {
                        "rejected" => Some(match info["rateLimitType"].as_str() {
                            Some("five_hour" | "seven_day" | "seven_day_opus" | "seven_day_sonnet" | "overage") => NativeRateLimit::Usage,
                            _ => NativeRateLimit::Temporary,
                        }),
                        "allowed" | "allowed_warning" => None,
                        _ => previous,
                    };
                    if previous == Some(NativeRateLimit::Retrying) && chat.rate_limit != previous {
                        self.show_rate_limit_retry(&thread, false)?;
                    }
                }
                if self.claude.quota.update_claude(info) {
                    self.quota_event()?;
                }
            }
            Some("control_request") => self.claude_control_request(&thread, &frame)?,
            Some("control_response") => {
                self.claude_control_response(&thread, &frame["response"])?
            }
            _ => {}
        }
        Ok(())
    }

    fn claude_stream(&mut self, thread: &str, foreground: bool, session: Option<&str>, event: &Value) -> io::Result<()> {
        let Some(chat) = self.claude.chats.get_mut(thread) else {
            return Ok(());
        };
        if session.is_some_and(|id| id != chat.session) {
            return Ok(());
        }
        let track_usage = chat.running && session == Some(chat.session.as_str());
        match event["type"].as_str() {
            Some("message_start") => {
                chat.message = event["message"]["id"]
                    .as_str()
                    .filter(|id| valid_id(id))
                    .unwrap_or("")
                    .to_owned();
                chat.message_attribution = claude_store::reply_attribution(event);
                chat.stream_usage = (track_usage && !chat.message.is_empty())
                    .then(|| request_usage(&event["message"]["usage"])).flatten();
                chat.stream_usage_reported = false;
            }
            Some("message_delta") if track_usage => {
                let Some(previous) = chat.stream_usage else { return Ok(()) };
                let Some(output) = event["usage"]["output_tokens"].as_u64() else { return Ok(()) };
                if chat.stream_usage_reported && output <= previous.output {
                    return Ok(());
                }
                let usage = request_usage(&event["usage"]).unwrap_or(TokenCounts { output, ..previous });
                chat.stream_usage = Some(usage);
                chat.stream_usage_reported = true;
                self.event(Event::RequestUsage { thread: thread.into(), usage })?;
            }
            Some("content_block_delta") if event["delta"]["type"] == "text_delta" => {
                let Some(text) = event["delta"]["text"].as_str() else {
                    return Ok(());
                };
                if !chat.streamed.contains(&chat.message) {
                    if chat.streamed.len() == STREAMED_LIMIT {
                        chat.streamed.remove(0);
                    }
                    chat.streamed.push(chat.message.clone());
                }
                if foreground {
                    let change = TranscriptUpdate::Reply(
                        TranscriptRole::Claude,
                        chat.message.clone(),
                        event["index"].as_u64().unwrap_or(0),
                        chat.message_attribution.clone(),
                    );
                    self.event(Event::Delta {
                        thread: thread.to_owned(),
                        text: clean(text, text.len()),
                        change,
                    })?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn claude_monitor_finished(&mut self, thread: &str, frame: &Value) -> io::Result<bool> {
        if self.claude.agent_wakeups.is_none() {
            return Ok(false);
        }
        let Some(chat) = self.claude.chats.get_mut(thread).filter(|chat| {
            frame["session_id"].as_str() == Some(chat.session.as_str())
        }) else {
            return Ok(false);
        };
        let Some(monitor) = monitor_run(frame) else {
            return Ok(false);
        };
        let status = if frame["subtype"] == "task_updated" {
            frame["patch"]["status"].as_str()
        } else {
            frame["status"].as_str()
        };
        let outcome = match status {
            Some("completed") => MonitorOutcome::Completed,
            Some("failed") => MonitorOutcome::Failed,
            Some("stopped" | "killed") => MonitorOutcome::Stopped,
            _ => return Ok(false),
        };
        let mut source = None;
        let mut released = false;
        if let Some(live) = chat.live.as_mut() {
            if let Some(turn) = &mut live.wakeup {
                turn.started_tasks.retain(|(_, run)| *run != monitor);
            }
            if let Some(watch) = &mut live.monitor_watch
                && watch.target == monitor
                && !watch.completed
            {
                if outcome == MonitorOutcome::Completed {
                    watch.completed = true;
                    source = Some(watch.id.clone());
                } else {
                    live.monitor_watch = None;
                    released = true;
                }
            }
        }
        let workspace = chat.workspace.clone();
        self.event(Event::ClaudeMonitorFinished { workspace, thread: thread.into(), monitor, outcome, source })?;
        self.retire_completed_monitor(thread);
        Ok(released)
    }

    fn claude_assistant(&mut self, thread: &str, foreground: bool, frame: &Value) -> io::Result<()> {
        let Some(chat) = self.claude.chats.get_mut(thread) else {
            return Ok(());
        };
        if frame["error"] == "authentication_failed" {
            chat.signed_out = true;
        }
        let body = &frame["message"];
        let mut wakeup = (chat.running && frame["session_id"].as_str() == Some(chat.session.as_str()))
            .then(|| chat.live.as_mut().and_then(|live| live.wakeup.as_mut()))
            .flatten();
        let message = body["id"].as_str().filter(|id| valid_id(id)).unwrap_or("");
        // Assistant blocks can repeat the message-start usage after the final streaming count.
        let usage = (chat.running && frame["session_id"].as_str() == Some(chat.session.as_str())
            && (chat.message.is_empty() || chat.message == message && !chat.stream_usage_reported))
            .then(|| request_usage(&body["usage"]))
            .flatten();
        let streamed = chat.streamed.iter().any(|id| id == message);
        let reported = claude_store::reply_attribution(frame);
        let attribution = if !message.is_empty() && chat.message == message {
            reported.with_fallback(&chat.message_attribution)
        } else {
            reported
        };
        let mut updates = Vec::new();
        let mut last_text = None;
        let mut tools = Vec::new();
        for (index, block) in body["content"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
        {
            match block["type"].as_str() {
                Some("tool_use") => {
                    if let Some(id) = block["id"].as_str().filter(|id| valid_id(id)) {
                        tools.push(id.to_owned());
                        if block["name"] == "Monitor"
                            && let Some(turn) = wakeup.as_deref_mut()
                            && turn.monitor_tools.len() < MONITOR_TRACK_LIMIT
                            && !turn.monitor_tools.iter().any(|existing| existing == id)
                        {
                            turn.monitor_tools.push(id.into());
                        }
                    }
                    if foreground {
                        let (role, text) = claude_store::transcript_tool(block);
                        let change = claude_store::transcript_tool_id(block, "id")
                            .map_or(TranscriptUpdate::Message(role), |id| TranscriptUpdate::Tool(role, id));
                        updates.push((text, change));
                    }
                }
                Some("text") => {
                    if let Some(text) = block["text"]
                        .as_str()
                        .filter(|text| !text.trim().is_empty())
                    {
                        last_text = Some(text);
                        if foreground && !streamed {
                            updates.push((
                                clean(text, text.len()),
                                TranscriptUpdate::Reply(
                                    TranscriptRole::Claude,
                                    message.into(),
                                    index as u64,
                                    attribution.clone(),
                                ),
                            ));
                        }
                    }
                }
                _ => {}
            }
        }
        if !message.is_empty() {
            if let Some(text) = last_text {
                chat.last_reply = Some(ClaudeReply {
                    id: message.to_owned(),
                    attribution: attribution.clone(),
                    last_text: clean(text, 64 * 1024),
                    tools,
                });
                self.replies.write(thread, None, message, &attribution);
            } else if let Some(reply) = chat.last_reply.as_mut().filter(|reply| reply.id == message)
            {
                reply.tools.extend(
                    tools
                        .into_iter()
                        .take(64_usize.saturating_sub(reply.tools.len())),
                );
            }
        }
        if foreground
            && streamed
            && !message.is_empty()
            && last_text.is_some()
            && attribution != chat.message_attribution
        {
            updates.push((
                String::new(),
                TranscriptUpdate::Attribute(TranscriptRole::Claude, message.into(), attribution),
            ));
        }
        for (text, change) in updates {
            self.event(Event::Delta {
                thread: thread.to_owned(),
                text,
                change,
            })?;
        }
        if let Some(usage) = usage {
            self.event(Event::RequestUsage { thread: thread.to_owned(), usage })?;
        }
        Ok(())
    }

    /// Shows the main agent's results and screens all agents during a running turn.
    fn claude_tool_results(&mut self, thread: &str, show: bool, frame: &Value) -> io::Result<()> {
        let running = self.claude.chats.get(thread).is_some_and(|chat| chat.running);
        let results = frame["message"]["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|block| claude_store::tool_result(block).map(|result| (block, result)));
        for (block, (text, error)) in results {
            if running {
                self.screen(thread, "Claude tool result", &text)?;
            }
            if show && let Some(text) = crate::transcript::output_text(&text) {
                let role = TranscriptRole::Detail(if error { "Tool error" } else { "Result" });
                let change = claude_store::transcript_tool_id(block, "tool_use_id")
                    .map_or(TranscriptUpdate::Message(role), |id| TranscriptUpdate::Tool(role, id));
                self.event(Event::Delta {
                    thread: thread.to_owned(),
                    text,
                    change,
                })?;
            }
        }
        Ok(())
    }

    fn claude_result(&mut self, thread: &str, foreground: bool, frame: &Value) -> io::Result<()> {
        // A background-task notification can emit its own result ahead of the prompt.
        if frame["origin"]["kind"] == "task-notification"
            && frame["origin"]["subkind"].is_null()
            && frame["user_message_uuid"].is_null()
            && frame["user_message_uuids"].as_array().is_none_or(Vec::is_empty)
        {
            return Ok(());
        }
        let turn_id = self.claude.turn_id(thread);
        let Some(chat) = self.claude.chats.get_mut(thread) else {
            return Ok(());
        };
        if frame["session_id"].as_str().is_some_and(|id| id != chat.session) {
            return Ok(());
        }
        // A shouldQuery:false message has its own terminal result. Finish
        // admitting the draft only after that receipt, before real turn events.
        if let Some(ClaudeModelChange {
            confirmation: ClaudeReceiptId::Context(id), ..
        }) = chat.model_request.as_ref()
        {
            if frame["session_id"].as_str() != Some(&chat.session)
                || frame["user_message_uuid"].as_str() != Some(id)
            {
                return Ok(());
            }
            let change = chat.model_request.take().expect("matching synthetic context result");
            if frame["is_error"] == true {
                return self.claude_submit_failed(change.native, NativeSendError::Unavailable,
                    "Claude Code could not add the model-switch context. Your message was not sent.");
            }
            return self.claude_write_prompt(thread, &change.message, change.native, change.origin);
        }
        if let Some(received) = frame["user_message_uuid"].as_str()
            && let Some(expected) = chat.prompt_id.as_deref()
            && received != expected
        {
            return Ok(());
        }
        // A result for the prompt proves receipt when replay receipts are off (no journal).
        if let Some(item) = chat.sending_queued.take() {
            chat.queue.retain(|(id, _, _)| *id != item);
            self.claude_queue_event(thread)?;
        }
        let Some(chat) = self.claude.chats.get_mut(thread) else {
            return Ok(());
        };
        chat.started = true;
        let was_running = std::mem::take(&mut chat.running);
        if was_running && let Some(live) = chat.live.as_mut() {
            live.wakeup = None;
        }
        let compacted = std::mem::take(&mut chat.compacted);
        let compact_turn = std::mem::take(&mut chat.compact_turn);
        let compaction_reply = chat.compaction_reply.take();
        let exact = frame["session_id"].as_str() == Some(chat.session.as_str())
            && chat.prompt_id.as_deref().is_some_and(|prompt| frame["user_message_uuid"].as_str() == Some(prompt));
        let aborted = frame["is_error"] == true
            && matches!(frame["terminal_reason"].as_str(), Some("aborted_streaming" | "aborted_tools"));
        let interrupted = chat.interrupted.take();
        let confirmed = |receipt| if exact { receipt } else { Receipt::Unknown };
        let mut rate_limit = None;
        let (status, outcome, receipt) = if interrupted.is_some() {
            let receipt = if matches!(interrupted, Some(ClaudeStop::User | ClaudeStop::RemoteUser)) {
                Receipt::Stopped
            } else {
                confirmed(Receipt::Stopped)
            };
            ("Interrupted".into(), "stopped", receipt)
        } else if chat.signed_out {
            let receipt = if frame["is_error"] == true {
                confirmed(Receipt::Failed)
            } else {
                Receipt::Unknown
            };
            (SIGNED_OUT.into(), "failed", receipt)
        } else if aborted && exact {
            (PROVIDER_INTERRUPTED.into(), "interrupted", Receipt::Interrupted)
        } else if aborted {
            (OUTCOME_UNKNOWN.into(), "unknown", Receipt::Unknown)
        } else if frame["is_error"] == true {
            rate_limit = chat.rate_limit.filter(|state| *state != NativeRateLimit::Retrying);
            let status = model_failure_message(
                frame["result"]
                    .as_str()
                    .filter(|text| !text.trim().is_empty())
                    .unwrap_or("Claude turn failed"),
                rate_limit == Some(NativeRateLimit::Usage),
            );
            (status, "failed", confirmed(Receipt::Failed))
        } else {
            let receipt = if frame["subtype"] == "success" {
                confirmed(Receipt::Completed)
            } else {
                Receipt::Unknown
            };
            ("Ready".into(), "completed", receipt)
        };
        let steered = chat.steer_next.take()
            .filter(|_| matches!(interrupted, Some(ClaudeStop::Followup)));
        let completed = outcome == "completed";
        if was_running && !completed
            && let Some(live) = chat.live.as_mut()
            && let Some(watch) = live.monitor_watch.take()
        {
            let _ = live.inbox.send(watch.lost());
        }
        let run_next = was_running && (steered.is_some() || completed) && !chat.queue.is_empty();
        let eligible = was_running && completed && !compacted && !compact_turn && !run_next;
        if foreground || (eligible && self.owner_compaction.is_some() && !chat.scheduled) {
            chat.context_request = chat.control(json!({"subtype":"get_context_usage"}))
                .map(|request| ContextRead {
                    request,
                    after_turn: eligible.then_some(chat.turn_serial),
                    deadline: Instant::now() + RESPONSE_TIMEOUT,
                });
        }
        let workspace = was_running.then(|| chat.workspace.clone());
        let usage = (was_running && completed && frame["subtype"] == "success"
            && frame["session_id"].as_str() == Some(chat.session.as_str()))
            .then(|| request_usage(&frame["usage"])).flatten();
        if was_running
            && let (Some(journal), Some(prompt)) = (&mut self.claude.journal, chat.prompt_id.as_deref())
        {
            journal.change(&chat.session, prompt, Some(receipt), None, false);
        }
        self.claude_commit_edit(thread);
        self.clear_claude_turn(thread)?;
        if let Some(reply) = compaction_reply {
            reply.finish((was_running && compacted && completed)
                .then_some(()).ok_or(NativeSendError::Unavailable));
        }
        if let Some(workspace) = workspace {
            let (phase, detail) = match outcome {
                "completed" => (RunPhase::Completed, ""),
                "stopped" => (RunPhase::Cancelled, ""),
                _ => (RunPhase::Failed, "Claude Code reported a failed turn."),
            };
            self.finish_claude_schedule(thread, phase, detail)?;
            let usage = if compact_turn { self.last_turn_usage(thread) } else { usage };
            let notice = if compact_turn { None } else { super::TurnNotice::for_outcome(outcome) };
            let settled = notice.zip(turn_id).map(|(kind, turn_id)| super::SettledTurnNotice { turn_id, kind });
            self.record_native_outcome(thread, workspace, outcome, usage, false, rate_limit, settled)?;
            self.event(Event::TurnFinished {
                thread: thread.to_owned(),
                status,
                notice,
            })?;
        }
        if was_running && compacted {
            self.claude_title_start(thread);
        }
        if run_next {
            let item = steered.as_ref().map(|(id, _)| id.as_str());
            let echo = !matches!(steered, Some((_, SteerSource::Desktop)));
            let result = self.claude_run_queued(thread.to_owned(), item, echo);
            self.retire_completed_monitor(thread);
            return result;
        }
        self.retire_completed_monitor(thread);
        if foreground {
            self.claude_usage(false);
        } else {
            self.claude_detached(thread);
        }
        Ok(())
    }

    pub(super) fn claude_write_failed(&self, key: u64) {
        // The reader publishes the end after draining any terminal result
        // already written to stdout.
        if let Some(child) = self.claude.thread_for(key)
            .and_then(|thread| self.claude.chats.get(&thread))
            .and_then(|chat| chat.live.as_ref())
            .and_then(|live| live.child.as_ref())
        {
            kill_group(child.id());
        }
    }

    pub(super) fn claude_end(&mut self, key: u64) -> io::Result<()> {
        let Some(thread) = self.claude.thread_for(key) else {
            return Ok(());
        };
        let foreground = self.thread.as_deref() == Some(thread.as_str());
        let turn_id = self.claude.turn_id(&thread);
        let Some(chat) = self.claude.chats.get_mut(&thread) else {
            return Ok(());
        };
        // The reader can reach EOF before Claude finishes saving and releases the process.
        if chat.live.as_ref().is_some_and(Live::retiring_monitor) {
            return Ok(());
        }
        let compacting = chat.compact_turn;
        chat.live = None;
        chat.context_request = None;
        chat.usage_request = None;
        let pending_prompt = chat.pending_prompt_write.take();
        let pending_desktop_prompt = pending_prompt.as_ref().is_some_and(|pending| pending.native.is_none());
        let waiting_to_write = pending_prompt.is_some();
        drop(pending_prompt);
        let model_confirming = chat.model_request.take().is_some_and(|change| change.native.is_none());
        let renaming = matches!(
            chat.title_request.take(),
            Some((_, _, ClaudeTitleRequest::Rename(_)))
        );
        if std::mem::take(&mut chat.running) {
            let interrupted = chat.interrupted.take();
            let (status, outcome) = if chat.signed_out {
                (SIGNED_OUT, "failed")
            } else if matches!(interrupted, Some(ClaudeStop::User | ClaudeStop::RemoteUser)) {
                ("Interrupted", "stopped")
            } else {
                (OUTCOME_UNKNOWN, "unknown")
            };
            if outcome == "unknown" {
                crate::communication_log::Context::default().record("claude_worker", "read", "turn_outcome_unknown");
            }
            let recovered = outcome == "unknown" && !waiting_to_write && !chat.scheduled;
            if let (Some(journal), Some(prompt)) = (&mut self.claude.journal, chat.prompt_id.as_deref()) {
                let receipt = if outcome == "stopped" { Receipt::Stopped } else { Receipt::Unknown };
                journal.change(&chat.session, prompt, Some(receipt), None, false);
            }
            // Claude may write end_turn before its Stop hooks finish. A saved
            // reply does not turn an unconfirmed worker exit into success.
            if !chat.scheduled {
                chat.started = self.claude.setup.as_ref().and_then(ClaudeSetup::projects)
                    .map(|projects| claude_store::session_file(&projects, &chat.workspace, &chat.session))
                    .is_some_and(|file| file.symlink_metadata().is_ok_and(|metadata| metadata.is_file() && metadata.len() > 0));
            }
            let workspace = chat.workspace.clone();
            let outcome = if chat.scheduled && outcome == "unknown" { "failed" } else { outcome };
            self.claude_commit_edit(&thread);
            self.clear_claude_turn(&thread)?;
            self.finish_claude_schedule(&thread, RunPhase::Unknown,
                "Claude Code exited before confirming the scheduled outcome.")?;
            let notice = if waiting_to_write || compacting || recovered { None } else { super::TurnNotice::for_outcome(outcome) };
            let settled = notice.zip(turn_id).map(|(kind, turn_id)| super::SettledTurnNotice { turn_id, kind });
            self.record_native_outcome(&thread, workspace, outcome, None, recovered, None, settled)?;
            if !waiting_to_write {
                self.event(Event::TurnFinished {
                    thread: thread.clone(),
                    status: status.into(),
                    notice,
                })?;
                if recovered {
                    self.event(Event::TurnRecoveryNotice { thread: thread.clone(), status: OUTCOME_UNKNOWN })?;
                }
            } else if pending_desktop_prompt && foreground {
                self.event(Event::Finished("Claude Code stopped before it received the prompt.".into()))?;
            }
        }
        if !foreground {
            self.claude_detached(&thread);
        } else if model_confirming {
            self.event(Event::Finished(
                "Claude Code exited before confirming the model switch. Your message was not sent.".into(),
            ))?;
        }
        if renaming {
            self.title_failed(thread, "Claude exited before confirming the new title.")?;
        }
        Ok(())
    }

    fn claude_control_request(&mut self, thread: &str, frame: &Value) -> io::Result<()> {
        let Some(request) = frame["request_id"]
            .as_str()
            .filter(|id| valid_id(id))
            .map(str::to_owned)
        else {
            return Ok(());
        };
        if frame["request"]["subtype"] == "can_use_tool" {
            return self.claude_permission(thread, request, &frame["request"]);
        }
        let hook = &frame["request"];
        if hook["subtype"] == "hook_callback"
            && matches!(
                hook["callback_id"].as_str(),
                Some(REPLY_STOP_HOOK | REPLY_TOOL_HOOK)
            )
        {
            return self.claude_reply_hook(thread, &request, hook);
        }
        if let Some(chat) = self.claude.chats.get_mut(thread) {
            chat.send(&json!({"type":"control_response","response":{
                "subtype":"error","request_id":request,
                "error":"Kraken does not support this request"
            }}));
        }
        Ok(())
    }

    fn claude_reply_hook(&mut self, thread: &str, request: &str, hook: &Value) -> io::Result<()> {
        let Some(chat) = self.claude.chats.get_mut(thread) else {
            return Ok(());
        };
        chat.send(&json!({"type":"control_response","response":{
            "subtype":"success","request_id":request,"response":{}
        }}));
        let input = &hook["input"];
        let Some(reply) = chat
            .last_reply
            .as_mut()
            .filter(|_| chat.running && input["agent_id"].is_null())
        else {
            return Ok(());
        };
        let matched = match input["hook_event_name"].as_str() {
            Some("Stop") if hook["callback_id"] == REPLY_STOP_HOOK => {
                input["last_assistant_message"]
                    .as_str()
                    .is_some_and(|text| text.trim() == reply.last_text.trim())
            }
            Some("PreToolUse") if hook["callback_id"] == REPLY_TOOL_HOOK => hook["tool_use_id"]
                .as_str()
                .or_else(|| input["tool_use_id"].as_str())
                .is_some_and(|id| reply.tools.iter().any(|tool| tool == id)),
            _ => false,
        };
        let effort = Attribution::new(None, input["effort"]["level"].as_str()).effort;
        if !matched || effort.is_none() || reply.attribution.effort.is_some() {
            return Ok(());
        }
        reply.attribution.effort = effort;
        let attribution = reply.attribution.clone();
        let id = reply.id.clone();
        self.replies.write(thread, None, &id, &attribution);
        if self.thread.as_deref() == Some(thread) {
            self.event(Event::Delta {
                thread: thread.to_owned(),
                text: String::new(),
                change: TranscriptUpdate::Attribute(TranscriptRole::Claude, id, attribution),
            })?;
        }
        Ok(())
    }

    pub(super) fn claude_accepts_turn_safety(&self, thread: &str, turn_id: &str) -> bool {
        self.claude.chats.get(thread).is_some_and(|chat| {
            chat.running && chat.interrupted.is_none() && self.claude.turn_id(thread).as_deref() == Some(turn_id)
        })
    }

    pub(super) fn claude_permission(&mut self, thread: &str, request: String, details: &Value) -> io::Result<()> {
        let tool = details["tool_name"].as_str().unwrap_or("a tool");
        let input = details["input"].clone();
        let Some(chat) = self.claude.chats.get(thread).filter(|chat| {
            chat.running && chat.interrupted.is_none() && self.scheduled_accepts_input(thread)
        }) else {
            return self.claude_decide(thread, request, input, ClaudeToolDecision::NoActiveTurn);
        };
        if !chat.scheduled {
            match self.guard.decide(thread) {
                AutoDecision::Approve => {
                    return self.claude_decide(thread, request, input, ClaudeToolDecision::Allow);
                }
                AutoDecision::Wait => {
                    let details = details.clone();
                    self.guard.defer(thread, Deferred::Claude { request, details });
                    return Ok(());
                }
                AutoDecision::Ask => {}
            }
        }
        if self.approvals.len() >= super::APPROVAL_LIMIT {
            return self.claude_decide(thread, request, input, ClaudeToolDecision::ApprovalPending);
        }
        self.approval_serial += 1;
        let number = self.approval_serial;
        let command = (tool == "Bash").then(|| input["command"].as_str()).flatten().map(str::to_owned);
        let mut text = format!("Claude wants to use {}.", clean(tool, 80));
        if command.is_none() {
            text.push_str("\n\n");
            text.push_str(&claude_store::tool_summary(tool, &input));
        }
        if self.thread.as_deref() != Some(thread) {
            text.insert_str(0, "A background Claude chat needs approval.\n\n");
        }
        let event = Event::Approval {
            request: number,
            details: text,
            command,
            choices: Default::default(),
        };
        self.register_approval(ApprovalTarget::Claude { request, input }, thread, &event)?;
        self.event(event)
    }

    pub(super) fn claude_decide(
        &mut self,
        thread: &str,
        request: String,
        input: Value,
        decision: ClaudeToolDecision<'_>,
    ) -> io::Result<()> {
        self.claude_write_decision(thread, request, input, decision, None);
        Ok(())
    }

    pub(super) fn claude_user_approval(
        &mut self, approval: PendingApproval, accepted: bool, native: Option<NativeSendReply>,
    ) -> io::Result<()> {
        let ApprovalTarget::Claude { request, input } = approval.target else {
            unreachable!("Claude tool approval")
        };
        let accepted = accepted && self.scheduled_accepts_input(&approval.thread)
            && self.claude.chats.get(&approval.thread).is_some_and(|chat| {
                chat.running && chat.interrupted.is_none()
            });
        let scheduled = self.claude.chats.get(&approval.thread).is_some_and(|chat| chat.scheduled);
        let decision = if accepted { ClaudeToolDecision::Allow } else { ClaudeToolDecision::UserRejected };
        self.claude_write_decision(&approval.thread, request, input, decision,
            Some(ClaudeApprovalWrite {
                request: approval.request, thread: approval.thread.clone(), scheduled, native,
            }));
        Ok(())
    }

    fn claude_write_decision(
        &mut self, thread: &str, request: String, input: Value, decision: ClaudeToolDecision<'_>,
        approval: Option<ClaudeApprovalWrite>,
    ) {
        let denial = match decision {
            ClaudeToolDecision::Allow => None,
            ClaudeToolDecision::UserRejected => Some((
                "user_rejected_tool",
                "The user declined this tool call in Kraken.".into(),
            )),
            ClaudeToolDecision::ApprovalPending => Some((
                "approval_pending",
                "Too many approvals are waiting in Kraken. Try again after one is answered.".into(),
            )),
            ClaudeToolDecision::NoActiveTurn => Some((
                "no_active_turn",
                "This Claude turn is no longer running in Kraken.".into(),
            )),
            ClaudeToolDecision::Guard(reason) => Some((
                "injection_guard",
                format!("Kraken's injection guard blocked this tool call: {reason}"),
            )),
        };
        let response = match &denial {
            None => json!({"behavior":"allow","updatedInput":input}),
            Some((_, reason)) => json!({"behavior":"deny","message":reason}),
        };
        let inbox = self.inbox.clone();
        let cause = denial.map(|(cause, _)| cause);
        let scheduled_thread = self.claude.chats.get(thread)
            .is_some_and(|chat| chat.scheduled && chat.running)
            .then(|| thread.to_owned());
        let receipt = WriteReceipt::new(move |sent| {
            if let Some(cause) = cause {
                let outcome = if sent { "tool_denial_sent" } else { "tool_denial_write_failed" };
                let _ = inbox.send(Input::ClaudeWriteLog { cause, outcome });
            }
            if let Some(approval) = approval {
                let _ = inbox.send(Input::ClaudeApprovalWritten {
                    request: approval.request, thread: approval.thread, scheduled: approval.scheduled,
                    written: sent, native: approval.native,
                });
            } else if !sent && let Some(thread) = scheduled_thread {
                let _ = inbox.send(Input::ClaudeScheduleApprovalWriteFailed(thread));
            }
        });
        if let Some(live) = self.claude.chats.get(thread).and_then(|chat| chat.live.as_ref()) {
            live.send(&json!({"type":"control_response","response":{
                "subtype":"success","request_id":request,"response":response
            }}), receipt);
        }
    }

    pub(super) fn clear_failed_claude_interrupt(&mut self, thread: &str) {
        if let Some(chat) = self.claude.chats.get_mut(thread) {
            chat.interrupted = None;
        }
    }

    pub(super) fn lose_claude_schedule(&mut self, thread: &str, message: &str) -> io::Result<()> {
        if self.scheduled.as_ref().is_none_or(|job| !job.owns_thread(thread)) {
            return Ok(());
        }
        if let Some(chat) = self.claude.chats.get_mut(thread) {
            chat.running = false;
            let workspace = chat.workspace.clone();
            self.clear_claude_turn(thread)?;
            self.remember_native_outcome(thread, workspace, "failed", None)?;
            self.claude_detached(thread);
        }
        self.finish_claude_schedule(thread, RunPhase::Unknown, message)
    }

    fn clear_claude_turn(&mut self, thread: &str) -> io::Result<()> {
        if let Some(chat) = self.claude.chats.get_mut(thread) {
            chat.prompt_id = None;
            chat.steer_next = None;
            chat.sending_queued = None;
            chat.compaction_reply = None;
            if chat.rate_limit.take() == Some(NativeRateLimit::Retrying) {
                self.show_rate_limit_retry(thread, false)?;
            }
        }
        self.guard.turn_ended(thread);
        self.cancel_pending_approvals(|approval| {
            approval.thread == thread && matches!(approval.target, ApprovalTarget::Claude { .. })
        })?;
        Ok(())
    }

    fn claude_title_start(&mut self, thread: &str) {
        let Some(projects) = self.claude.setup.as_ref().and_then(ClaudeSetup::projects) else {
            return;
        };
        let Some(chat) = self.claude.chats.get_mut(thread) else {
            return;
        };
        if matches!(
            chat.title_request,
            Some((_, _, ClaudeTitleRequest::Rename(_)))
        ) {
            return;
        }
        let file = claude_store::session_file(&projects, &chat.workspace, &chat.session);
        let Ok(expected_name) = claude_store::custom_title(&file) else {
            return;
        };
        let Some(history) = claude_store::history(&file, |_| Attribution::default()) else {
            return;
        };
        let description = title_excerpt(&history);
        if description.trim().is_empty() {
            return;
        }
        if let Some(request) = chat.control(json!({
            "subtype":"generate_session_title", "description":description, "persist":false
        })) {
            let previous = expected_name
                .clone()
                .or_else(|| claude_store::first_prompt(&file))
                .unwrap_or_default();
            chat.title_request = Some((
                request,
                Instant::now() + TITLE_TIMEOUT,
                ClaudeTitleRequest::Generate {
                    expected_name,
                    previous,
                },
            ));
        }
    }

    fn claude_accept_title(
        &mut self,
        thread: String,
        suggestion: TitleSuggestion,
    ) -> io::Result<()> {
        if self.thread.as_deref() != Some(&thread)
            || suggested_title(&suggestion.title, "").is_none()
        {
            return Ok(());
        }
        let unavailable = "Could not open the Claude session to save its new title.";
        let Some(setup) = self.claude.setup.clone() else {
            return self.title_failed(thread, unavailable);
        };
        let Some(projects) = setup.projects() else {
            return self.title_failed(thread, unavailable);
        };
        let live = self
            .claude
            .chats
            .values()
            .filter(|chat| chat.live.is_some())
            .count();
        let Some(chat) = self.claude.chats.get_mut(&thread) else {
            return self.title_failed(thread, unavailable);
        };
        let file = claude_store::session_file(&projects, &chat.workspace, &chat.session);
        let Ok(current) = claude_store::custom_title(&file) else {
            return self.title_failed(thread, unavailable);
        };
        if current != suggestion.expected_name {
            return self.title_failed(
                thread,
                "The saved title changed. Reopen the chat to see its current title.",
            );
        }
        if chat.live.is_none() {
            if live >= LIVE_LIMIT {
                return self.title_failed(thread, unavailable);
            }
            self.claude.next_key += 1;
            match spawn(
                &setup,
                chat,
                self.claude.next_key,
                self.inbox,
                &self.frame_slots,
                self.claude.journal.as_ref(),
                None,
            ) {
                Ok(live) => chat.live = Some(live),
                Err(_) => return self.title_failed(thread, unavailable),
            }
        }
        if let Some(request) = chat.control(json!({
            "subtype":"rename_session", "title":suggestion.title, "source":"host"
        })) {
            chat.title_request = Some((
                request,
                Instant::now() + TITLE_TIMEOUT,
                ClaudeTitleRequest::Rename(suggestion.title),
            ));
            Ok(())
        } else {
            self.title_failed(thread, "Claude could not save the new title.")
        }
    }

    pub(super) fn claude_control_deadline(&self) -> Option<Instant> {
        self.claude
            .chats
            .values()
            .flat_map(|chat| {
                chat.title_request
                    .as_ref()
                    .filter(|(id, deadline, _)| chat.waiting_for_receipt(&ClaudeReceiptId::Control(id.clone()), *deadline))
                    .map(|(_, deadline, _)| *deadline)
                    .into_iter()
                    .chain(chat.model_request.as_ref()
                        .filter(|change| chat.waiting_for_receipt(&change.confirmation, change.deadline))
                        .map(|change| change.deadline))
                    .chain(chat.context_request.as_ref()
                        .filter(|read| chat.waiting_for_receipt(&ClaudeReceiptId::Control(read.request.clone()), read.deadline))
                        .map(|read| read.deadline))
                    .chain(chat.live.as_ref().and_then(|live| live.monitor_watch.as_ref())
                        .filter(|watch| !watch.completed)
                        .map(|watch| watch.deadline))
            })
            .min()
    }

    pub(super) fn expire_claude_controls(&mut self, now: Instant) -> io::Result<()> {
        let mut expired_switches = Vec::new();
        let mut expired_context = Vec::new();
        let mut expired_monitors = Vec::new();
        for (thread, chat) in &mut self.claude.chats {
            if let Some(live) = chat.live.as_mut()
                && live.monitor_watch.as_ref().is_some_and(|watch| !watch.completed && watch.deadline <= now)
            {
                live.monitor_watch = None;
                expired_monitors.push(thread.clone());
            }
            if chat.model_request.as_ref().is_some_and(|change| {
                change.deadline <= now && chat.waiting_for_receipt(&change.confirmation, change.deadline)
            }) {
                let desktop = chat.model_request.take().is_some_and(|change| change.native.is_none());
                // The CLI could have switched without acknowledging it.
                chat.live = None;
                expired_switches.push((thread.clone(), desktop));
            }
            if chat.context_request.as_ref().is_some_and(|read| {
                read.deadline <= now && chat.waiting_for_receipt(
                    &ClaudeReceiptId::Control(read.request.clone()), read.deadline,
                )
            }) {
                chat.context_request = None;
                expired_context.push(thread.clone());
            }
        }
        for thread in expired_monitors {
            if self.thread.as_deref() != Some(&thread) {
                self.claude_detached(&thread);
            }
        }
        for thread in expired_context {
            if self.thread.as_deref() == Some(&thread) {
                self.event(Event::ContextUsage { thread, usage: None })?;
            } else {
                self.claude_detached(&thread);
            }
        }
        for (thread, desktop) in expired_switches {
            if desktop && self.thread.as_deref() == Some(&thread) {
                self.event(Event::Finished(
                    "Claude Code timed out confirming the model switch. Your message was not sent.".into(),
                ))?;
            } else if self.thread.as_deref() != Some(&thread) {
                self.claude_detached(&thread);
            }
        }
        let expired: Vec<_> = self
            .claude
            .chats
            .iter_mut()
            .filter_map(|(thread, chat)| {
                chat.title_request
                    .as_ref()
                    .filter(|(id, deadline, _)| {
                        *deadline <= now && chat.waiting_for_receipt(&ClaudeReceiptId::Control(id.clone()), *deadline)
                    })?;
                let (_, _, request) = chat.title_request.take()?;
                Some((thread.clone(), request))
            })
            .collect();
        for (thread, request) in expired {
            if matches!(request, ClaudeTitleRequest::Rename(_)) {
                self.title_failed(thread.clone(), "Could not confirm the new Claude title.")?;
            }
            if self.thread.as_deref() != Some(&thread) {
                self.claude_detached(&thread);
            }
        }
        Ok(())
    }

    fn claude_control_response(&mut self, thread: &str, response: &Value) -> io::Result<()> {
        let Some(chat) = self.claude.chats.get_mut(thread) else {
            return Ok(());
        };
        let id = response["request_id"].as_str();
        let success = response["subtype"] == "success";
        if id.is_some() && chat.initialization.as_deref() == id {
            chat.initialization = None;
            if let (Some(journal), Some(live)) = (&mut self.claude.journal, &mut chat.live) {
                live.account = success.then(|| engine_claude_journal::account(&response["response"]["account"])).flatten();
                if let Some(prompt) = chat.prompt_id.as_deref() {
                    journal.change(&chat.session, prompt, None, live.account.clone(), false);
                }
            }
            return Ok(());
        }
        if chat
            .title_request
            .as_ref()
            .is_some_and(|(request, _, _)| Some(request.as_str()) == id)
        {
            let (_, _, request) = chat.title_request.take().expect("matching title request");
            let result = match request {
                ClaudeTitleRequest::Generate {
                    expected_name,
                    previous,
                } => {
                    if let Some(title) = response["response"]["title"]
                        .as_str()
                        .filter(|_| success)
                        .and_then(|title| suggested_title(title, &previous))
                    {
                        self.event(Event::TitleSuggested {
                            thread: thread.to_owned(),
                            suggestion: TitleSuggestion {
                                title,
                                expected_name,
                            },
                        })
                    } else {
                        Ok(())
                    }
                }
                ClaudeTitleRequest::Rename(title) if success => self.event(Event::TitleChanged {
                    thread: thread.to_owned(),
                    title,
                    accepted: true,
                }),
                ClaudeTitleRequest::Rename(_) => {
                    self.title_failed(thread.to_owned(), "Claude could not save the new title.")
                }
            };
            if self.thread.as_deref() != Some(thread) {
                self.claude_detached(thread);
            }
            return result;
        } else if chat.context_request.as_ref().is_some_and(|read| Some(read.request.as_str()) == id) {
            let read = chat.context_request.take().expect("matching context request");
            let usage = &response["response"];
            let usage = usage["totalTokens"].as_u64().and_then(|tokens| {
                let capacity = usage["maxTokens"].as_u64().filter(|max| *max > 0)?;
                Some(ContextUsage { tokens, capacity })
            });
            let usage = usage.filter(|_| success);
            let foreground = self.thread.as_deref() == Some(thread);
            let compact = read.after_turn == Some(chat.turn_serial) && !chat.busy()
                && chat.queue.is_empty()
                && (foreground || (self.owner_compaction.is_some() && !chat.scheduled))
                && usage.is_some_and(|usage| usage.reaches(self.auto_compaction_percent));
            self.event(Event::ContextUsage { thread: thread.to_owned(), usage })?;
            if compact {
                return self.claude_send_to(
                    thread.to_owned(), Prompt::from("/compact"), TurnOptions::default(), TurnOrigin::Background,
                );
            }
            if !foreground {
                self.claude_detached(thread);
            }
        } else if chat.model_request.as_ref().is_some_and(|change| {
            matches!(&change.confirmation, ClaudeReceiptId::Control(request)
                if Some(request.as_str()) == id)
        }) {
            let mut change = chat.model_request.take().expect("matching model request");
            if success {
                let note = if chat.live.as_ref().is_some_and(|live| live.synthetic_context) {
                    model_switch_note(
                        chat.model.as_deref().unwrap_or("default"),
                        change.model.as_deref().unwrap_or("default"),
                    )
                } else {
                    None
                };
                chat.model = change.model.take();
                if let Some(note) = note
                    && let Ok(uuid) = claude_store::new_session_id()
                {
                    if !chat.send(&json!({
                        "type": "user", "session_id": "", "parent_tool_use_id": null, "uuid": uuid,
                        "isSynthetic": true, "shouldQuery": false, "client_composed": true,
                        "message": {"role": "user", "content": note},
                    })) {
                        return self.claude_submit_failed(change.native, NativeSendError::Unavailable,
                            "Claude Code stopped before it received the prompt.");
                    }
                    change.confirmation = ClaudeReceiptId::Context(uuid);
                    change.deadline = Instant::now() + RESPONSE_TIMEOUT;
                    chat.model_request = Some(change);
                    return Ok(());
                }
                return self.claude_write_prompt(thread, &change.message, change.native, change.origin);
            }
            if let Some(native) = change.native {
                native.reply.finish(Err(NativeSendError::Unavailable));
                if self.thread.as_deref() != Some(thread) {
                    self.claude_detached(thread);
                }
                return Ok(());
            }
            if self.thread.as_deref() == Some(thread) {
                let reason = clean(response["error"].as_str().unwrap_or("unknown error"), 300);
                let compact = if reason.to_ascii_lowercase().contains("context") {
                    "\n\nUse Compact Chat Context and try sending again."
                } else {
                    ""
                };
                return self.event(Event::Finished(format!(
                    "Claude kept its previous model: {reason}{compact}"
                )));
            }
            self.claude_detached(thread);
        } else if id.is_some() && chat.usage_request.as_deref() == id {
            chat.usage_request = None;
            if success {
                self.claude.quota.set_claude_usage(&response["response"]);
            }
            return self.quota_event();
        }
        Ok(())
    }
}

fn supports_synthetic_context(version: Option<&str>) -> bool {
    // Require the stream protocol version verified to acknowledge the
    // synthetic message with user_message_uuid, without a model turn.
    let Some(version) = version else {
        return false;
    };
    let mut parts = version.split('.');
    let mut number = || parts.next()?.parse::<u32>().ok();
    match (number(), number(), number()) {
        (Some(major), Some(minor), Some(patch)) => (major, minor, patch) >= (2, 1, 332),
        _ => false,
    }
}

/// The user message content for a prompt. Attachments are passed as paths so
/// Claude Code reads them with its own tools and permissions.
fn content(prompt: &Prompt) -> Option<Vec<Value>> {
    if prompt.is_empty()
        || prompt.text.len() > INPUT_LIMIT
        || prompt.attachments.len() > ATTACHMENT_LIMIT
        || prompt.attachments.iter().any(|file| !file.is_absolute())
    {
        return None;
    }
    let mut text = prompt.text.trim_end().to_owned();
    let mut images = Vec::new();
    if !prompt.attachments.is_empty() {
        if !text.is_empty() {
            text.push_str("\n\n");
        }
        text.push_str("Attached files:");
        for file in &prompt.attachments {
            text.push_str("\n- ");
            text.push_str(file.to_str()?);
            // Images go inline so Claude sees them; the path stays listed so
            // it can still open the file.
            images.extend(image_block(file));
        }
    }
    let mut content = vec![json!({"type":"text","text":text})];
    content.extend(images);
    Some(content)
}

fn request_usage(value: &Value) -> Option<TokenCounts> {
    let cached_input = value["cache_read_input_tokens"].as_u64()?;
    // Claude reports fresh input separately from input written to or read from cache.
    let input = value["input_tokens"]
        .as_u64()?
        .checked_add(value["cache_creation_input_tokens"].as_u64()?)?
        .checked_add(cached_input)?;
    Some(TokenCounts { input, cached_input, output: value["output_tokens"].as_u64()? })
}

/// The API's per-image limit is 5 MB of base64, about 3.75 MB of file.
const IMAGE_BYTES_LIMIT: u64 = 3_750_000;
// Preserve eight inline images, their base64 expansion, and an escaped prompt.
const CLAUDE_FRAME_LIMIT: usize = 48 * 1024 * 1024;

/// An inline image block for a PNG, JPEG, GIF or WebP attachment small
/// enough to send. Anything else is left as a listed path.
fn image_block(file: &Path) -> Option<Value> {
    let extension = file.extension()?.to_str()?.to_ascii_lowercase();
    let media_type = match extension.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        _ => return None,
    };
    if std::fs::metadata(file).ok()?.len() > IMAGE_BYTES_LIMIT {
        return None;
    }
    let data = base64(&std::fs::read(file).ok()?);
    Some(json!({"type":"image","source":{"type":"base64","media_type":media_type,"data":data}}))
}

fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        for (index, shift) in [18, 12, 6, 0].into_iter().enumerate() {
            out.push(if index <= chunk.len() {
                char::from(ALPHABET[(n >> shift) as usize & 63])
            } else {
                '='
            });
        }
    }
    out
}

fn wait_for_move_admission(
    fences: &crate::codex_handoff_store::Fences, thread: &str, expires: Instant,
) -> Result<std::fs::File, NativeSendError> {
    let cutoff = expires.min(Instant::now() + Duration::from_secs(2));
    loop {
        match fences.writer_lease(thread, true) {
            Ok(lease) => return Ok(lease),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock && Instant::now() < cutoff => {
                thread::sleep(Duration::from_millis(25));
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Err(NativeSendError::Busy),
            Err(_) => return Err(NativeSendError::Unavailable),
        }
    }
}

fn spawn(
    setup: &ClaudeSetup,
    chat: &Chat,
    key: u64,
    inbox: &Sender<Input>,
    slots: &SyncSender<()>,
    journal: Option<&Journal>,
    wakeups: Option<&AgentWakeupConfig>,
) -> io::Result<Live> {
    let mut command = setup.chat_command(chat);
    let wakeup = if let Some(config) = wakeups {
        let capability = claude_store::new_session_id()?;
        let tool = json!({"mcpServers":{"kraken_wakeup":{
            "command":config.program, "args":["--agent-wakeup-tool", config.socket, capability]
        }}});
        command.arg("--mcp-config").arg(tool.to_string());
        Some(AgentWakeupTurn {
            capability, id: claude_store::new_session_id()?, request: None,
            monitor_tools: Vec::new(), started_tasks: Vec::new(),
        })
    } else {
        None
    };
    let profile = setup.profile()?;
    std::fs::create_dir_all(&profile)?;
    let profile = profile.canonicalize()?;
    let fences = crate::codex_handoff_store::Fences::for_profile(&profile);
    let thread = claude_store::thread_id(&chat.session);
    let admission = fences.writer_lease(&thread, false)?;
    if fences.catalog_handoff(&thread)? != crate::engine::CodexCatalogHandoff::Local {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "This chat runs on another execution machine."));
    }
    let move_context_pending = chat.started
        && crate::engine::import_root(&profile).join(&thread).join("published").try_exists()?;
    engine_claude_journal::inherit_lease(&mut command, &admission);
    let lease = journal.map(|journal| journal.claim(&chat.session)).transpose()?;
    if let Some(lease) = &lease {
        command.arg("--replay-user-messages");
        engine_claude_journal::inherit_lease(&mut command, lease);
    }
    let imported_access = setup.profile().ok().and_then(|profile| crate::claude_access::imported_digest(&profile));
    let mut child = command.spawn()?;
    drop(lease);
    drop(admission);
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("Claude Code output unavailable"))?;
    let stdin = child.stdin.take().expect("piped Claude stdin");
    let engine = inbox.clone();
    let stdin = match ProviderWriter::start(stdin, "kraken-claude-writer", CLAUDE_FRAME_LIMIT, move |_| {
        let _ = engine.send(Input::ClaudeWriteFailed(key));
    }) {
        Ok(stdin) => stdin,
        Err(error) => {
            kill_group(child.id());
            let _ = child.wait();
            return Err(error);
        }
    };
    let wire_order = stdin.wire_order();
    let received = Arc::new(Mutex::new(ClaudeReceiptTimes::new()));
    let live = Live {
        key,
        child: Some(child),
        stdin: Some(stdin),
        inbox: inbox.clone(),
        received: Arc::clone(&received),
        account: None,
        imported_access,
        synthetic_context: false,
        move_context_pending,
        edit_claim: None,
        wakeup,
        monitor_watch: None,
    };
    read_frames(stdout, key, inbox.clone(), slots.clone(), wire_order, received, chat.session.clone())?;
    Ok(live)
}

fn read_frames(
    stdout: ChildStdout,
    key: u64,
    inbox: Sender<Input>,
    slots: SyncSender<()>,
    wire_order: Arc<Mutex<()>>,
    received: Arc<Mutex<ClaudeReceiptTimes>>,
    session: String,
) -> io::Result<()> {
    thread::Builder::new()
        .name("kraken-claude-reader".into())
        .spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                match read_json_frame(&mut reader, false) {
                    Ok(Some(JsonFrame::Packet(frame))) => {
                        if let Some(receipt) = ClaudeReceiptId::from_frame(&frame, &session) {
                            received.lock().expect("Claude reply receipt lock")
                                .entry(receipt).or_insert_with(Instant::now);
                        }
                        // Shares the App Server's frame slots, so a fast Claude
                        // stream gets the same backpressure as Codex.
                        if slots.send(()).is_err() {
                            return;
                        }
                        let _wire = wire_order.lock().expect("provider wire order");
                        if inbox.send(Input::Claude { key, frame }).is_err() {
                            return;
                        }
                    }
                    Ok(Some(JsonFrame::Skipped)) => {}
                    end => {
                        if let Err(error) = end {
                            crate::communication_log::Context::default().error("claude_worker", "read", &error);
                        }
                        let _wire = wire_order.lock().expect("provider wire order");
                        let _ = inbox.send(Input::ClaudeEnd(key));
                        return;
                    }
                }
            }
        })
        .map(|_| ())
}

/// Runs `claude auth …` and waits for it. For sign-in the CLI opens the
/// browser and waits for the sign-in to complete; its input stays open so it
/// does not mistake end-of-file for a cancelled code prompt.
fn run_auth(setup: &ClaudeSetup, args: &[&str], cancelled: &AtomicBool) -> Result<(), String> {
    if cancelled.load(Ordering::Acquire) {
        return Err("cancelled".into());
    }
    let mut command = setup.isolated_command();
    command
        .arg("auth")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().map_err(|error| error.to_string())?;
    let _input = child.stdin.take();
    let mut stdout = child.stdout.take().expect("piped auth output");
    let mut stderr = child.stderr.take().expect("piped auth diagnostics");
    let deadline = Instant::now() + LOGIN_TIMEOUT;
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    let status = (|| {
        set_pipe_nonblocking(&stdout)?;
        set_pipe_nonblocking(&stderr)?;
        let mut stdout_closed = false;
        let mut stderr_closed = false;
        while Instant::now() < deadline && !cancelled.load(Ordering::Acquire) {
            if !stdout_closed {
                stdout_closed = drain_auth_tail(&mut stdout, &mut output)?;
            }
            if !stderr_closed {
                stderr_closed = drain_auth_tail(&mut stderr, &mut diagnostics)?;
            }
            // Keep custody of the group until both pipes close, even if a
            // child of the CLI still holds one open after the parent exits.
            if stdout_closed && stderr_closed && let Some(status) = child.try_wait()? {
                return Ok(Some(status));
            }
            thread::sleep(Duration::from_millis(20));
        }
        Ok::<_, io::Error>(None)
    })();
    match status {
        Ok(Some(status)) if status.success() => Ok(()),
        Ok(Some(_)) => {
            let detail = [&diagnostics, &output].into_iter().find_map(|tail| {
                let text = crate::shell_codec::strip_ansi(&String::from_utf8_lossy(tail));
                text.lines().rev().map(str::trim).find(|line| !line.is_empty())
                    .map(|line| clean(line, 300))
            });
            Err(detail.unwrap_or_else(|| "Claude Code stopped".into()))
        }
        stopped => {
            kill_group(child.id());
            let _ = child.wait();
            match stopped {
                Err(error) => Err(error.to_string()),
                _ if cancelled.load(Ordering::Acquire) => Err("cancelled".into()),
                _ => Err("the sign-in timed out".into()),
            }
        }
    }
}

fn drain_auth_tail(pipe: &mut impl Read, tail: &mut Vec<u8>) -> io::Result<bool> {
    let mut chunk = [0; 4096];
    match pipe.read(&mut chunk) {
        Ok(0) => Ok(true),
        Ok(length) => {
            tail.extend_from_slice(&chunk[..length]);
            let excess = tail.len().saturating_sub(16 * 1024);
            tail.drain(..excess);
            Ok(false)
        }
        Err(error) if haiku_pipe_pending(&error) => Ok(false),
        Err(error) => Err(error),
    }
}

/// Starts Claude Code briefly, sends control requests that make no model
/// request (`initialize`, `get_usage`), and returns the successful answers
/// by request ID.
fn probe(
    setup: &ClaudeSetup,
    requests: &[(&'static str, Value)],
    cancelled: &AtomicBool,
    mut received: impl FnMut(&str, &Value),
) -> HashMap<&'static str, Value> {
    let mut answers = HashMap::new();
    if cancelled.load(Ordering::Relaxed) {
        return answers;
    }
    let Ok(mut child) = setup.command(&env::temp_dir()).spawn() else {
        return answers;
    };
    let deadline = Instant::now() + PROBE_TIMEOUT;
    if let (Some(mut stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take())
        && set_pipe_nonblocking(&stdin).is_ok()
        && set_pipe_nonblocking(&stdout).is_ok()
    {
        let sent = requests.iter().all(|(id, request)| {
            let line = json!({"type":"control_request","request_id":id,"request":request});
            writeln!(stdin, "{line}").is_ok()
        });
        let mut reader = BufReader::new(ProbeOutput { stdout, cancelled, deadline });
        while sent && answers.len() < requests.len() && !cancelled.load(Ordering::Relaxed) {
            match read_json_frame(&mut reader, false) {
                Ok(Some(JsonFrame::Packet(frame))) if frame["type"] == "control_response" => {
                    let response = &frame["response"];
                    if let Some((id, _)) = requests
                        .iter()
                        .find(|(id, _)| response["request_id"] == *id)
                    {
                        let answer = if response["subtype"] == "success" {
                            response["response"].clone()
                        } else {
                            Value::Null
                        };
                        received(id, &answer);
                        answers.insert(*id, answer);
                    }
                }
                Ok(Some(_)) => {}
                _ => break,
            }
        }
    }
    answers.retain(|_, answer| !answer.is_null());
    // The process has not been reaped yet, so its group ID cannot be reused.
    kill_group(child.id());
    let _ = child.wait();
    answers
}

// Let the existing incremental JSON reader finish complete frames while
// bounding the wait for a missing reply or an unfinished frame.
struct ProbeOutput<'a> {
    stdout: ChildStdout,
    cancelled: &'a AtomicBool,
    deadline: Instant,
}

impl Read for ProbeOutput<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        while !self.cancelled.load(Ordering::Relaxed) && Instant::now() < self.deadline {
            match self.stdout.read(buffer) {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(25));
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                result => return result,
            }
        }
        Err(io::Error::new(io::ErrorKind::TimedOut, "Claude probe stopped"))
    }
}

fn models(response: &Value) -> Vec<ModelChoice> {
    let mut models: Vec<ModelChoice> = Vec::new();
    for model in response["models"].as_array().into_iter().flatten().take(24) {
        let Some(value) = model["value"].as_str().filter(|value| {
            !value.is_empty()
                && value.len() <= 80
                && !value.chars().any(|ch| ch.is_control() || ch.is_whitespace())
        }) else {
            continue;
        };
        let id = format!("{MODEL_PREFIX}{value}");
        if models.iter().any(|existing| existing.id == id) {
            continue;
        }
        let display = model["displayName"].as_str().unwrap_or(value);
        let description = model["description"].as_str().unwrap_or("");
        let version = description
            .split(" · ")
            .next()
            .filter(|first| {
                !first.is_empty() && first.len() <= 40 && first.starts_with(display)
            });
        // The default entry names the model it resolves to, so the usage
        // meter can match that model's weekly window.
        let current = description
            .split_once("(currently ")
            .and_then(|(_, rest)| rest.split_once(')'))
            .map(|(name, _)| name)
            .filter(|name| !name.is_empty() && name.len() <= 40);
        let name = match (value, current) {
            ("default", Some(current)) => format!("Default ({current})"),
            ("default", None) => "Default".to_owned(),
            _ => version.unwrap_or(display).to_owned(),
        };
        let efforts = model["supportedEffortLevels"]
            .as_array()
            .into_iter()
            .flatten()
            .take(12)
            .filter_map(|effort| {
                effort
                    .as_str()
                    .filter(|e| !e.is_empty() && e.len() <= 32 && !e.chars().any(char::is_control))
                    .map(str::to_owned)
            })
            .collect();
        let service_tiers = (model["supportsFastMode"] == true).then(|| ModelServiceTier {
            id: FAST_TIER.to_owned(),
            name: "Fast (extra usage)".to_owned(),
            description: "Requests Claude Fast mode, which uses premium usage when available.".to_owned(),
        }).into_iter().collect();
        models.push(ModelChoice {
            id,
            name: format!("Claude · {}", clean(&name, 100)),
            efforts,
            service_tiers,
        });
    }
    models
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_control_receipt_keeps_its_decode_time_while_the_engine_catches_up() -> io::Result<()> {
        let workspace = env::temp_dir().join(format!("kraken-claude-receipt-{}", claude_store::new_session_id()?));
        std::fs::create_dir(&workspace)?;
        let setup = ClaudeSetup {
            binary: Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake_claude.py"),
            config_dir: Some(workspace.clone()),
        };
        let chat = Chat::new(claude_store::new_session_id()?, workspace.clone(), false);
        let (engine, inbox) = std::sync::mpsc::channel();
        let (slots, frames) = std::sync::mpsc::sync_channel(0);
        let live = spawn(&setup, &chat, 1, &engine, &slots, None, None)?;
        let id = ClaudeReceiptId::Control("fixture-receipt".into());
        assert!(live.send(&json!({"type":"control_request","request_id":"fixture-receipt","request":{"subtype":"initialize"}}), WriteReceipt::default()));
        let until = Instant::now() + Duration::from_secs(4);
        let (actual, received) = loop {
            let received = live.received.lock().unwrap().clone();
            if let Some(&actual) = received.get(&id) {
                break (actual, received);
            }
            assert!(Instant::now() < until, "the Claude reader did not record the blocked reply");
            thread::sleep(Duration::from_millis(1));
        };
        assert!(!id.is_missing_at(actual, &received));
        assert!(id.is_missing_at(actual - Duration::from_millis(1), &received));
        assert!(matches!(inbox.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty)));
        assert!(ClaudeReceiptId::from_frame(&json!({
            "type":"result", "session_id":"different-session", "user_message_uuid":"fixture-receipt",
        }), &chat.session).is_none());
        frames.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(matches!(inbox.recv_timeout(Duration::from_secs(2)),
            Ok(Input::Claude { key: 1, frame }) if ClaudeReceiptId::from_frame(&frame, &chat.session) == Some(id)));
        drop(live);
        std::fs::remove_dir_all(workspace)
    }

    #[test]
    fn routes_older_history_to_the_selected_saved_claude_chat() {
        let scratch = env::temp_dir().join(format!("kraken-claude-paging-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&scratch);
        std::fs::create_dir_all(&scratch).unwrap();
        let workspace = scratch.canonicalize().unwrap();
        let config = workspace.join("claude-config");
        let session = "11111111-1111-4111-8111-111111111111";
        let thread = claude_store::thread_id(session);
        let history = claude_store::session_file(&config.join("projects"), &workspace, session);
        std::fs::create_dir_all(history.parent().unwrap()).unwrap();
        let mut file = std::fs::File::create(history).unwrap();
        for index in 1..=5 {
            writeln!(file, "{}", json!({"type":"user","cwd":workspace,
                "message":{"content":format!("Claude prompt {index}")}})).unwrap();
        }

        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
        let engine = super::super::Engine::launch_with_claude(
            fixtures.join("fake_server.py"),
            workspace,
            Some(ClaudeSetup {
                binary: fixtures.join("fake_claude.py"),
                config_dir: Some(config),
            }),
        ).unwrap();
        let next_page = || loop {
            let event = engine.events.recv_timeout(Duration::from_secs(5)).unwrap();
            match event {
                Event::History { thread: actual, page, older, next } => {
                    assert_eq!(actual, thread);
                    break (page.plain_text(), older, next);
                }
                Event::Finished(message) | Event::CodexDown(message) | Event::Failure(message) => {
                    panic!("Claude history request failed: {message}");
                }
                _ => {}
            }
        };
        engine.send(Action::Resume(thread.clone())).unwrap();
        let (latest, older, cursor) = next_page();
        assert!(!older && latest.contains("Claude prompt 5") && !latest.contains("Claude prompt 1"));
        engine.send(Action::OlderHistory { thread: thread.clone(), cursor: cursor.unwrap() }).unwrap();
        let (earliest, older, cursor) = next_page();
        assert!(older && earliest.contains("Claude prompt 1") && cursor.is_none());
        engine.stop();
        std::fs::remove_dir_all(scratch).unwrap();
    }

    #[test]
    fn base64_matches_the_standard_alphabet_and_padding() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
        assert_eq!(base64(&[0xff, 0xfe, 0xfd]), "//79");
    }

    #[test]
    fn supported_image_attachments_reach_both_providers() {
        let folder = std::env::temp_dir().join(format!("kraken-image-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let images = [
            ("shot.PNG", "image/png"),
            ("header.jpg", "image/jpeg"),
            ("colors.gif", "image/gif"),
            ("theme.webp", "image/webp"),
        ];
        let mut attachments = Vec::new();
        for (name, _) in images {
            let path = folder.join(name);
            std::fs::write(&path, b"image bytes").unwrap();
            attachments.push(path);
        }
        let notes = folder.join("notes.txt");
        std::fs::write(&notes, b"text").unwrap();
        attachments.push(notes.clone());
        let prompt = Prompt {
            text: "Look".into(),
            attachments,
        };
        let claude = content(&prompt).unwrap();
        let codex = prompt.input().unwrap();
        assert_eq!(claude.len(), 5);
        assert_eq!(codex.len(), 6);
        let text = claude[0]["text"].as_str().unwrap();
        for (index, (_, media_type)) in images.into_iter().enumerate() {
            let path = prompt.attachments[index].to_str().unwrap();
            assert!(text.contains(path));
            assert_eq!(claude[index + 1]["type"], "image");
            assert_eq!(claude[index + 1]["source"]["media_type"], media_type);
            assert_eq!(claude[index + 1]["source"]["data"], "aW1hZ2UgYnl0ZXM=");
            assert_eq!(codex[index + 1], json!({"type":"localImage","path":path}));
        }
        assert!(text.contains(notes.to_str().unwrap()));
        assert_eq!(codex[0]["text"], format!("Look\n\nAttached local files: {}", json!([notes])));
        assert_eq!(codex[5]["type"], "mention");
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn chat_command_scrubs_api_keys_and_selects_the_session() {
        let setup = ClaudeSetup {
            binary: "/usr/bin/true".into(),
            config_dir: None,
        };
        let mut chat = Chat::new(
            "11111111-1111-4111-8111-111111111111".into(),
            "/tmp".into(),
            false,
        );
        chat.model = Some("opus".into());
        chat.effort = Some("high".into());
        let command = setup.chat_command(&chat);
        let args: Vec<_> = command.get_args().map(|a| a.to_str().unwrap()).collect();
        let joined = args.join(" ");
        assert!(joined.contains("--input-format stream-json --output-format stream-json"));
        assert!(joined.contains("--permission-prompt-tool stdio"));
        assert!(joined.contains("--model opus --effort high"));
        assert_eq!(
            args.windows(2).find(|args| args[0] == "--append-system-prompt"),
            Some(["--append-system-prompt", CHAT_HARNESS_CONTEXT].as_slice())
        );
        assert!(joined.ends_with("--session-id 11111111-1111-4111-8111-111111111111"));
        let removed: Vec<_> = command
            .get_envs()
            .filter(|(_, value)| value.is_none())
            .map(|(key, _)| key.to_str().unwrap().to_owned())
            .collect();
        for name in [
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "OPENAI_API_KEY",
            "OPENAI_ADMIN_KEY",
            "OPENAI_EXECUTOR_API_KEY",
            "CODEX_API_KEY",
            "CLAUDECODE",
            "CLAUDE_CODE_ENTRYPOINT",
        ] {
            assert!(removed.iter().any(|key| key == name), "{name} must be removed");
        }
        assert!(!removed.iter().any(|key| key == "CLAUDE_CODE_OAUTH_TOKEN"));
        chat.started = true;
        chat.speed = Some(ClaudeSpeed::Fast);
        let resumed: Vec<_> = setup
            .chat_command(&chat)
            .get_args()
            .map(|a| a.to_str().unwrap().to_owned())
            .collect();
        assert_eq!(resumed[resumed.len() - 2], "--resume");
        assert!(!resumed.iter().any(|arg| arg == "--append-system-prompt"));
        assert!(resumed.windows(2).any(|args| args == ["--settings", r#"{"fastMode":true}"#]));
    }

    #[test]
    fn catalog_names_claude_models_by_version_with_their_efforts() {
        let models = models(&json!({"models":[
            {"value":"default","displayName":"Default (recommended)","description":"Use the default model (currently Opus 5.5)","supportedEffortLevels":["low","high"]},
            {"value":"opus","displayName":"Opus","description":"Opus 5.5 · Best for everyday, complex tasks","supportedEffortLevels":["low","xhigh"],"supportsFastMode":true},
            {"value":"bad value","displayName":"Bad"},
            {"value":"opus","displayName":"Duplicate"}
        ]}));
        let names: Vec<_> = models.iter().map(|m| (m.id.as_str(), m.name.as_str())).collect();
        assert_eq!(names, [
            ("claude/default", "Claude · Default (Opus 5.5)"),
            ("claude/opus", "Claude · Opus 5.5"),
        ]);
        assert_eq!(models[1].efforts, ["low", "xhigh"]);
        assert!(models[0].service_tiers.is_empty());
        assert_eq!(models[1].service_tiers[0].id, FAST_TIER);
    }

    #[test]
    fn claude_stream_reads_large_records_and_skips_diagnostic_lines() {
        let text = "🦀".repeat(1_200_000);
        let data = format!("unexpected stdout diagnostic\n{}\n{{\"type\":\"result\"}}",
            json!({"type":"assistant","text":text}));
        let mut reader = io::Cursor::new(data);
        assert!(matches!(read_json_frame(&mut reader, false).unwrap(), Some(JsonFrame::Skipped)));
        assert!(matches!(
            read_json_frame(&mut reader, false).unwrap(),
            Some(JsonFrame::Packet(frame)) if frame["text"].as_str() == Some(text.as_str())
        ));
        assert!(matches!(
            read_json_frame(&mut reader, false).unwrap(),
            Some(JsonFrame::Packet(frame)) if frame["type"] == "result"
        ));
        assert!(read_json_frame(&mut reader, false).unwrap().is_none());
    }
}
