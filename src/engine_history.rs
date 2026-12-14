use super::*;
use super::engine_claude::ClaudeHistoryRead;
use crate::transcript::HistoryEntry;
use history_archive::{Archive, Checkpoint};

const TURNS_PER_PAGE: usize = 4;
const LOCAL_CURSOR: &str = "kraken-transcript:";

#[derive(Deserialize, Serialize)]
pub(super) enum Cursor {
    Provider { next: String, after: String },
    Checkpoint { after: Option<String> },
}

pub(super) enum PageSource {
    Provider(Value),
    Cursor(Cursor),
    Fallback(String),
    Claude(ClaudeHistoryRead),
}

pub(super) enum ReadHistory {
    Page(Transcript, Option<String>),
    Fetch(String),
    OpenClaude {
        session: String,
        workspace: PathBuf,
        page: Transcript,
        next: Option<String>,
        edit: Option<super::engine_claude::EditDraft>,
    },
}

#[derive(Clone, Debug, Deserialize, Hash, PartialEq, Eq, Serialize)]
pub struct NativeHistoryPage {
    pub entries: Vec<HistoryEntry>,
    pub next: Option<String>,
}

pub(super) struct NativeHistoryRead {
    pub(super) thread: String,
    pub(super) workspace: PathBuf,
    pub(super) cursor: Option<String>,
    pub(super) generation: u64,
    pub(super) reply: Sender<Result<NativeHistoryPage, NativeSendError>>,
}

impl NativeHistoryRead {
    pub(super) fn reject(self, error: NativeSendError) {
        let _ = self.reply.send(Err(error));
    }
}

impl Session<'_> {
    pub(super) fn start_native_history(&mut self, read: NativeHistoryRead) -> io::Result<()> {
        if let Err(error) = self.native_view(&read.thread, &read.workspace) {
            read.reject(error);
            return Ok(());
        }
        if claude_store::is_thread(&read.thread) {
            return self.read_native_claude_history(read);
        }
        if self.turns.contains_key(&read.thread) || self.native_draft_workspace(&read.thread).is_some() {
            return self.native_history_page(read);
        }
        let params = json!({"threadId":read.thread,"includeTurns":false});
        self.request(Pending::NativeHistory { read, check_workspace: true }, "thread/read", params)
    }

    pub(super) fn native_history_response(
        &mut self,
        read: NativeHistoryRead,
        check_workspace: bool,
        result: Value,
    ) -> io::Result<()> {
        if read.generation != self.account_generation {
            read.reject(NativeSendError::Unavailable);
            return Ok(());
        }
        if !check_workspace {
            return self.build_native_history(read, PageSource::Provider(result));
        }
        let row = &result["thread"];
        if row["id"].as_str() != Some(&read.thread)
            || row["ephemeral"] != false
            || row["cwd"].as_str().is_none_or(|cwd| !native_workspace_matches(Path::new(cwd), &read.workspace))
        {
            read.reject(NativeSendError::WrongWorkspace);
            return Ok(());
        }
        self.native_history_page(read)
    }

    fn native_history_page(&mut self, read: NativeHistoryRead) -> io::Result<()> {
        if let Some(cursor) = read.cursor.as_deref().and_then(Cursor::decode) {
            return self.build_native_history(read, PageSource::Cursor(cursor));
        }
        let params = history_params(&read.thread, read.cursor.as_deref());
        self.request(Pending::NativeHistory { read, check_workspace: false }, "thread/turns/list", params)
    }

    pub(super) fn native_history_ready(
        &mut self,
        read: NativeHistoryRead,
        result: io::Result<ReadHistory>,
    ) -> io::Result<()> {
        if !claude_store::is_thread(&read.thread) && read.generation != self.account_generation {
            read.reject(NativeSendError::Unavailable);
            return Ok(());
        }
        match result {
            Ok(ReadHistory::Fetch(cursor)) => {
                let params = history_params(&read.thread, Some(&cursor));
                self.request(Pending::NativeHistory { read, check_workspace: false }, "thread/turns/list", params)
            }
            Ok(ReadHistory::Page(page, next) | ReadHistory::OpenClaude { page, next, .. }) => {
                let _ = read.reply.send(Ok(NativeHistoryPage { entries: page.into_history_entries(), next }));
                Ok(())
            }
            Err(_) => {
                read.reject(NativeSendError::Unavailable);
                Ok(())
            }
        }
    }
}

impl Cursor {
    pub(super) fn encode(&self) -> String {
        format!(
            "{LOCAL_CURSOR}{}",
            serde_json::to_string(self).expect("history cursor")
        )
    }

    pub(super) fn decode(value: &str) -> Option<Self> {
        serde_json::from_str(value.strip_prefix(LOCAL_CURSOR)?).ok()
    }
}

enum AfterCheckpoint {
    Compact(Option<super::NativeSendReply>),
    ActiveGoal,
    Goal {
        pending: Box<Pending>,
        method: &'static str,
        params: Value,
    },
    Turn {
        pending: Box<Pending>,
        method: &'static str,
        params: Value,
    },
}

// A capture holds this worker while it requests pages so its transaction cannot
// race a later save for the same chat. The engine submits work without blocking.
const CHECKPOINT_QUEUE_LIMIT: usize = 8;

type CheckpointTask = Box<dyn FnOnce() + Send>;

struct CheckpointWorker {
    sender: SyncSender<CheckpointTask>,
    thread: thread::JoinHandle<()>,
}

#[derive(Default)]
pub(super) struct CheckpointWork {
    worker: Option<CheckpointWorker>,
    pub(super) captures: HashMap<u64, CaptureHistory>,
    goal_saves: HashMap<String, usize>,
    next: u64,
}

impl CheckpointWork {
    pub(super) fn queue(&mut self, task: impl FnOnce() + Send + 'static) -> io::Result<()> {
        if self.worker.is_none() {
            let (sender, jobs) = mpsc::sync_channel::<CheckpointTask>(CHECKPOINT_QUEUE_LIMIT);
            let thread = thread::Builder::new()
                .name("kraken-codex-checkpoints".into())
                .spawn(move || {
                    while let Ok(job) = jobs.recv() {
                        job();
                    }
                })?;
            self.worker = Some(CheckpointWorker { sender, thread });
        }
        self.worker.as_ref().expect("checkpoint worker").sender.try_send(Box::new(task))
            .map_err(|error| match error {
                mpsc::TrySendError::Full(_) => io::Error::other("Codex transcript checkpoint queue is busy"),
                mpsc::TrySendError::Disconnected(_) => io::Error::other("Codex transcript checkpoint worker stopped"),
            })
    }

    pub(super) fn saving_goal(&self, thread: &str) -> bool {
        self.goal_saves.contains_key(thread)
    }

    pub(super) fn for_thread(&self, thread: &str) -> Option<&CaptureHistory> {
        self.captures.values().find(|capture| capture.thread == thread)
    }

    pub(super) fn take_turn_request(&mut self, id: u64) -> Option<Pending> {
        if matches!(self.captures.get(&id)?.after, AfterCheckpoint::Turn { .. })
            && let Some(CaptureHistory { after: AfterCheckpoint::Turn { pending, .. }, .. }) = self.captures.remove(&id)
        {
            return Some(*pending);
        }
        None
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        self.captures.values().filter_map(CaptureHistory::disk_deadline).min()
    }
}

impl Drop for CheckpointWork {
    fn drop(&mut self) {
        self.captures.clear();
        if let Some(CheckpointWorker { sender, thread }) = self.worker.take() {
            drop(sender);
            // Give already completed goal turns a chance to become durable
            // during normal shutdown, even when the window closes immediately.
            if !self.goal_saves.is_empty() {
                let deadline = Instant::now() + Duration::from_millis(200);
                while !thread.is_finished() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        }
    }
}

pub(super) enum CaptureProgress {
    Page(Option<String>),
    Finished(io::Result<()>),
}

pub(super) struct CaptureHistory {
    thread: String,
    workspace: PathBuf,
    generation: u64,
    after: AfterCheckpoint,
    work: CaptureHandle,
    deadline: Option<Instant>,
}

struct CaptureHandle {
    pages: SyncSender<Value>,
    state: Arc<CaptureState>,
}

#[derive(Default)]
struct CaptureState {
    cancelled: AtomicBool,
    ready: AtomicBool,
}

impl Drop for CaptureHandle {
    fn drop(&mut self) {
        self.state.cancelled.store(true, Ordering::Release);
    }
}

struct CaptureFiles {
    checkpoint: Checkpoint,
    previous: Option<Archive>,
    cursors: HashSet<String>,
    written: HashSet<String>,
}

impl CaptureHistory {
    fn disk_deadline(&self) -> Option<Instant> {
        self.deadline.filter(|_| !self.work.state.ready.load(Ordering::Acquire))
    }

    pub(super) fn thread(&self) -> &str {
        &self.thread
    }

    pub(super) fn workspace(&self) -> &Path {
        &self.workspace
    }

    pub(super) fn starts_turn(&self) -> bool {
        matches!(self.after, AfterCheckpoint::Turn { .. })
    }

    pub(super) fn observes_active_goal(&self) -> bool {
        matches!(self.after, AfterCheckpoint::ActiveGoal)
    }

    pub(super) fn goal_request(&self) -> Option<&Pending> {
        match &self.after {
            AfterCheckpoint::Goal { pending, .. } => Some(pending),
            _ => None,
        }
    }
}

/// Completed items arrive even if Codex starts the next goal turn before
/// another history request would be able to read the preceding turn.
#[derive(Default)]
pub(super) struct GoalTurnHistory {
    items: Vec<Option<Value>>,
    positions: HashMap<String, usize>,
}

impl GoalTurnHistory {
    pub(super) fn observe(&mut self, item: &Value, completed: bool) {
        if !matches!(
            item["type"].as_str(),
            Some(
                "userMessage"
                    | "agentMessage"
                    | "plan"
                    | "exitedReviewMode"
                    | "subAgentActivity"
                    | "collabAgentToolCall"
                    | "commandExecution"
                    | "fileChange"
                    | "mcpToolCall"
                    | "contextCompaction"
            )
        ) {
            return;
        }
        let Some(id) = item["id"].as_str().filter(|id| valid_id(id)) else {
            return;
        };
        let position = *self.positions.entry(id.to_owned()).or_insert_with(|| {
            self.items.push(None);
            self.items.len() - 1
        });
        if completed {
            self.items[position] = Some(item.clone());
        }
    }

    fn into_items(mut self, turn: &Value) -> Option<Vec<Value>> {
        if !matches!(turn["itemsView"].as_str(), Some("notLoaded" | "summary")) {
            for item in turn["items"].as_array().into_iter().flatten() {
                self.observe(item, true);
            }
        }
        // A partial reply or incomplete tool result must not hide a fuller
        // provider turn while the provider can still return it.
        self.items.into_iter().collect()
    }
}

impl Session<'_> {
    pub(super) fn save_goal_turn_history(
        &mut self,
        thread: &str,
        turn: &Value,
        observed: GoalTurnHistory,
    ) -> io::Result<()> {
        if self.history_archive.0.is_none() {
            return Ok(());
        }
        let owner = thread.to_owned();
        let turn = turn.clone();
        let store = self.history_archive.clone();
        let inbox = self.inbox.clone();
        let generation = self.account_generation;
        let queued = self.checkpoint_work.queue(move || {
            let result = save_goal_checkpoint(&store, &owner, turn, observed);
            let _ = inbox.send(Input::CodexGoalCheckpointSaved { generation, thread: owner, result });
        });
        if let Err(error) = queued {
            return self.report_codex_checkpoint_error(thread, Some(error.to_string()));
        }
        *self.checkpoint_work.goal_saves.entry(thread.to_owned()).or_default() += 1;
        Ok(())
    }

    pub(super) fn codex_goal_checkpoint_saved(
        &mut self, generation: u64, thread: &str, result: io::Result<()>,
    ) -> io::Result<()> {
        if let Some(pending) = self.checkpoint_work.goal_saves.get_mut(thread) {
            *pending -= 1;
            if *pending == 0 {
                self.checkpoint_work.goal_saves.remove(thread);
            }
        }
        if generation == self.account_generation {
            self.report_codex_checkpoint_error(thread, result.err().map(|error| error.to_string()))?;
        }
        Ok(())
    }

    pub(super) fn remove_codex_history(&mut self, thread: &str) -> io::Result<()> {
        if self.history_archive.0.is_none() && self.history_archive.1.is_none() {
            return Ok(());
        }
        let owner = thread.to_owned();
        let store = self.history_archive.clone();
        let inbox = self.inbox.clone();
        if let Err(error) = self.checkpoint_work.queue(move || {
            if let Err(error) = store.remove(&owner) {
                let _ = inbox.send(Input::CodexCheckpointRemovalFailed(error));
            }
        }) {
            return self.codex_checkpoint_removal_failed(error);
        }
        Ok(())
    }

    pub(super) fn codex_checkpoint_removal_failed(&self, error: io::Error) -> io::Result<()> {
        self.event(Event::Finished(format!("Couldn't remove the local Codex transcript: {error}")))
    }

    pub(super) fn protect_codex_history(
        &mut self,
        thread: String,
        workspace: PathBuf,
        reply: Option<super::NativeSendReply>,
    ) -> io::Result<()> {
        if let Err(error) = self.prepare_ollama_turn(&thread, &workspace, &mut super::TurnOptions::default()) {
            return self.refuse_ollama_work(error, reply);
        }
        self.checkpoint_before_codex(thread, workspace, AfterCheckpoint::Compact(reply))
    }

    pub(super) fn request_protected_turn(
        &mut self,
        pending: Pending,
        method: &'static str,
        params: Value,
    ) -> io::Result<()> {
        let Pending::Turn {
            thread, workspace, ..
        } = &pending
        else {
            unreachable!("only Codex turns use this history path")
        };
        if self.unstarted_chats.contains(thread) {
            return self.request(pending, method, params);
        }
        self.checkpoint_before_codex(
            thread.clone(),
            workspace.clone(),
            AfterCheckpoint::Turn {
                pending: Box::new(pending),
                method,
                params,
            },
        )
    }

    pub(super) fn request_protected_goal(
        &mut self,
        thread: String,
        workspace: PathBuf,
        has_history: bool,
        pending: Pending,
        params: Value,
    ) -> io::Result<()> {
        if self.history_archive.0.is_none() || self.codex_turn_claimed(&thread) {
            return self.request(pending, "thread/goal/set", params);
        }
        if !has_history {
            self.goal_checkpoints.insert(thread);
            return self.request(pending, "thread/goal/set", params);
        }
        self.checkpoint_before_codex(
            thread,
            workspace,
            AfterCheckpoint::Goal {
                pending: Box::new(pending),
                method: "thread/goal/set",
                params,
            },
        )
    }

    pub(super) fn request_protected_goal_read(
        &mut self, thread: String, workspace: PathBuf, pending: Pending, params: Value,
    ) -> io::Result<()> {
        if self.history_archive.0.is_none() || self.codex_turn_claimed(&thread) {
            return self.request(pending, "thread/goal/get", params);
        }
        // Check the goal revision again after saving the checkpoint.
        self.checkpoint_before_codex(thread, workspace, AfterCheckpoint::Goal {
            pending: Box::new(pending), method: "thread/goal/get", params,
        })
    }

    pub(super) fn protect_attached_goal(
        &mut self,
        thread: &str,
        workspace: PathBuf,
    ) -> io::Result<()> {
        if self.history_archive.0.is_none()
            || self.goal_checkpoints.contains(thread)
            || self.transient_requests() >= REQUEST_LIMIT
            || self.checkpoint_work.for_thread(thread).is_some()
        {
            return Ok(());
        }
        self.checkpoint_before_codex(thread.to_owned(), workspace, AfterCheckpoint::ActiveGoal)
    }

    fn checkpoint_before_codex(
        &mut self,
        thread: String,
        workspace: PathBuf,
        after: AfterCheckpoint,
    ) -> io::Result<()> {
        if self.history_archive.0.is_none() {
            return self.after_codex_checkpoint(thread, workspace, after, None);
        }
        self.checkpoint_work.next += 1;
        let id = self.checkpoint_work.next;
        let store = self.history_archive.clone();
        let inbox = self.inbox.clone();
        let owner = thread.clone();
        let (sender, pages) = mpsc::sync_channel(1);
        let state = Arc::new(CaptureState::default());
        let worker = Arc::clone(&state);
        let queued = self.checkpoint_work.queue(move || {
            if worker.cancelled.load(Ordering::Acquire) {
                return;
            }
            let report = |progress| {
                worker.ready.store(true, Ordering::Release);
                inbox.send(Input::CodexCheckpointProgress { id, progress }).is_ok()
            };
            let outcome = capture_checkpoint(&store, &owner, &worker, pages, &report);
            if !worker.cancelled.load(Ordering::Acquire) {
                report(CaptureProgress::Finished(outcome));
            }
        });
        if let Err(error) = queued {
            return self.after_codex_checkpoint(thread, workspace, after, Some(error.to_string()));
        }
        self.checkpoint_work.captures.insert(id, CaptureHistory {
            thread,
            workspace,
            generation: self.account_generation,
            after,
            work: CaptureHandle { pages: sender, state },
            deadline: Some(Instant::now() + RESPONSE_TIMEOUT),
        });
        Ok(())
    }

    fn after_codex_checkpoint(
        &mut self,
        thread: String,
        workspace: PathBuf,
        after: AfterCheckpoint,
        error: Option<String>,
    ) -> io::Result<()> {
        match after {
            AfterCheckpoint::Compact(reply) => match (error, reply) {
                (Some(error), Some(reply)) => {
                    let message = format!("Couldn’t save the Codex transcript before compacting: {error}");
                    reply.finish(Err(NativeSendError::Failed(super::clean(&message, 1000))));
                    if self.thread.as_deref() != Some(&thread) {
                        self.unsubscribe(&thread)?;
                    }
                    Ok(())
                }
                (Some(_), None) if self.thread.as_deref() != Some(&thread) => self.unsubscribe(&thread),
                (Some(error), None) => self.event(Event::Finished(format!(
                    "Couldn't protect the saved Codex transcript before compacting: {error}"
                ))),
                (None, reply) => self.start_codex_compaction(thread, workspace, reply),
            },
            AfterCheckpoint::Turn {
                pending,
                method,
                params,
            } => {
                self.report_codex_checkpoint_error(&thread, error)?;
                self.request(*pending, method, params)
            }
            AfterCheckpoint::ActiveGoal => {
                if error.is_none() && self.goal_workspaces.contains_key(&thread) {
                    self.goal_checkpoints.insert(thread.clone());
                }
                self.report_codex_checkpoint_error(&thread, error)
            }
            AfterCheckpoint::Goal { pending, method, params } => {
                if error.is_none() {
                    self.goal_checkpoints.insert(thread.clone());
                }
                self.report_codex_checkpoint_error(&thread, error)?;
                self.request(*pending, method, params)
            }
        }
    }

    fn report_codex_checkpoint_error(&self, thread: &str, error: Option<String>) -> io::Result<()> {
        if let Some(error) = error {
            self.event(Event::Delta {
                thread: thread.to_owned(),
                text: format!("Couldn't save a local copy of the Codex transcript: {error}"),
                change: TranscriptUpdate::Message(TranscriptRole::Detail("Notice")),
            })?;
        }
        Ok(())
    }

    pub(super) fn cancel_codex_checkpoint(&mut self, capture: CaptureHistory) -> io::Result<()> {
        let message = String::from("The chat or account changed while saving its transcript.");
        match capture.after {
            AfterCheckpoint::Goal { pending, .. } => match *pending {
                Pending::NativeGoal(request, _) => {
                    request.reject(NativeSendError::Busy);
                    Ok(())
                }
                Pending::GoalLaunch {
                    thread,
                    added_binding,
                    ..
                } => self.goal_launch_failed(&thread, added_binding, message),
                Pending::Goal { thread, show, .. } => self.event(Event::GoalFailed {
                    thread,
                    show,
                    message,
                }),
                _ => unreachable!("goal checkpoint request"),
            },
            _ => Ok(()),
        }
    }

    pub(super) fn expire_codex_checkpoints(&mut self, now: Instant) -> io::Result<()> {
        let expired: Vec<_> = self.checkpoint_work.captures.iter()
            .filter_map(|(id, capture)| capture.disk_deadline().filter(|deadline| *deadline <= now).map(|_| *id))
            .collect();
        for id in expired {
            self.finish_codex_checkpoint(id, Some("the local checkpoint timed out".into()))?;
        }
        Ok(())
    }

    pub(super) fn finish_codex_checkpoint(&mut self, id: u64, error: Option<String>) -> io::Result<()> {
        let Some(capture) = self.checkpoint_work.captures.remove(&id) else {
            return Ok(());
        };
        if !self.codex_capture_is_current(&capture) {
            return self.cancel_codex_checkpoint(capture);
        }
        let CaptureHistory { thread, workspace, after, work, .. } = capture;
        drop(work);
        self.after_codex_checkpoint(thread, workspace, after, error)
    }

    fn codex_capture_is_current(&self, capture: &CaptureHistory) -> bool {
        capture.generation == self.account_generation
            && if capture.observes_active_goal() {
                self.goal_workspaces.contains_key(&capture.thread)
            } else {
                !self.codex_turn_claimed_without_checkpoint(&capture.thread)
            }
    }

    pub(super) fn codex_checkpoint_progress(
        &mut self, id: u64, progress: CaptureProgress,
    ) -> io::Result<()> {
        let cursor = match progress {
            CaptureProgress::Finished(result) => {
                return self.finish_codex_checkpoint(id, result.err().map(|error| error.to_string()));
            }
            CaptureProgress::Page(cursor) => cursor,
        };
        let Some(capture) = self.checkpoint_work.captures.get(&id) else {
            return Ok(());
        };
        if !self.codex_capture_is_current(capture) {
            let capture = self.checkpoint_work.captures.remove(&id).expect("open checkpoint");
            return self.cancel_codex_checkpoint(capture);
        }
        let params = history_params(&capture.thread, cursor.as_deref());
        self.checkpoint_work.captures.get_mut(&id).expect("open checkpoint").deadline = None;
        if let Err(error) = self.request(Pending::CaptureHistory(id), "thread/turns/list", params) {
            return self.finish_codex_checkpoint(id, Some(error.to_string()));
        }
        Ok(())
    }

    pub(super) fn captured_codex_history(&mut self, id: u64, value: Value) -> io::Result<()> {
        let Some(capture) = self.checkpoint_work.captures.get(&id) else {
            return Ok(());
        };
        if !self.codex_capture_is_current(capture) {
            let capture = self.checkpoint_work.captures.remove(&id).expect("open checkpoint");
            return self.cancel_codex_checkpoint(capture);
        }
        let capture = self.checkpoint_work.captures.get_mut(&id).expect("open checkpoint");
        capture.work.state.ready.store(false, Ordering::Release);
        capture.deadline = Some(Instant::now() + RESPONSE_TIMEOUT);
        if capture.work.pages.try_send(value).is_err() {
            return self.finish_codex_checkpoint(id, Some("the checkpoint stopped accepting history".into()));
        }
        Ok(())
    }

    pub(super) fn load_history(&mut self, id: String) -> io::Result<()> {
        self.retire_history_view()?;
        self.thread = Some(id.clone());
        self.event(Event::Attached(id.clone()))?;
        let view = self.history_reads.get_mut().view;
        self.request_codex_history(id, false, view, None)
    }

    pub(super) fn older_codex_history(&mut self, thread: String, cursor: String) -> io::Result<()> {
        let read_only = self.read_only_codex.as_ref().is_some_and(|chat| {
            chat.thread == thread && chat.generation == self.account_generation
                && chat.workspace.as_ref().is_some_and(|workspace| self.allows_native_workspace(workspace))
        });
        if (self.thread.as_deref() != Some(&thread) && !read_only) || cursor.is_empty() {
            return self.event(Event::Finished(
                "Select the chat for this history page.".into(),
            ));
        }
        let view = self.history_reads.get_mut().view;
        if self.history_reads.get_mut().loading_older(&thread)
            || self.requests.values().any(|(pending, _)| {
                matches!(pending, Pending::History { thread: owner, older: true, view: pending_view }
                    if owner == &thread && *pending_view == view)
            })
        {
            return Ok(());
        }
        self.load_earlier_chat(thread, Some(cursor))
    }

    pub(super) fn load_earlier_chat(
        &mut self,
        thread: String,
        cursor: Option<String>,
    ) -> io::Result<()> {
        let view = self.history_reads.get_mut().view;
        if let Some(local) = cursor.as_deref().and_then(Cursor::decode) {
            self.build_saved_history(view, thread, true, PageSource::Cursor(local))
        } else {
            self.request_codex_history(thread, true, view, cursor.as_deref())
        }
    }

    pub(super) fn request_codex_history(
        &mut self,
        thread: String,
        older: bool,
        view: u64,
        cursor: Option<&str>,
    ) -> io::Result<()> {
        let params = history_params(&thread, cursor);
        self.request(
            Pending::History {
                thread,
                older,
                view,
            },
            "thread/turns/list",
            params,
        )
    }
}

fn save_goal_checkpoint(
    store: &ArchiveStore, thread: &str, mut turn: Value, observed: GoalTurnHistory,
) -> io::Result<()> {
    let Some(id) = turn["id"].as_str().map(str::to_owned) else {
        return Ok(());
    };
    let Some(items) = observed.into_items(&turn).filter(|items| !items.is_empty()) else {
        return Ok(());
    };
    turn["items"] = Value::Array(items);
    turn["itemsView"] = json!("full");
    let Some(mut checkpoint) = store.begin(thread)? else {
        return Ok(());
    };
    checkpoint.push(&id, &turn)?;
    checkpoint.finish()
}

fn capture_checkpoint(
    store: &ArchiveStore,
    thread: &str,
    state: &CaptureState,
    pages: Receiver<Value>,
    report: impl Fn(CaptureProgress) -> bool,
) -> io::Result<()> {
    let Some(checkpoint) = store.begin(thread)? else {
        return Ok(());
    };
    let mut capture = CaptureFiles {
        checkpoint,
        previous: store.read(thread)?,
        cursors: HashSet::new(),
        written: HashSet::new(),
    };
    let mut cursor = None;
    while !state.cancelled.load(Ordering::Acquire) && report(CaptureProgress::Page(cursor)) {
        let Ok(page) = pages.recv() else {
            return Ok(());
        };
        if state.cancelled.load(Ordering::Acquire) {
            return Ok(());
        }
        cursor = capture.push_page(&page)?.map(str::to_owned);
        if cursor.is_none() {
            if state.cancelled.load(Ordering::Acquire) {
                return Ok(());
            }
            return capture.checkpoint.finish();
        }
    }
    Ok(())
}

impl CaptureFiles {
    fn push_page<'a>(
        &mut self,
        value: &'a Value,
    ) -> io::Result<Option<&'a str>> {
        let turns = history_turns(value)?;
        let mut joins_previous = false;
        for turn in turns {
            if matches!(turn["status"].as_str(), Some("inProgress" | "notStarted")) {
                continue;
            }
            let Some(id) = turn["id"].as_str() else {
                if turn["items"].as_array().is_some_and(Vec::is_empty) {
                    continue;
                }
                return Err(history_error());
            };
            if self.previous
                .as_ref()
                .is_some_and(|previous| previous.contains(id))
            {
                joins_previous = true;
                break;
            }
            if self.written.insert(id.to_owned()) {
                self.checkpoint.push(id, turn)?;
            }
        }
        if !joins_previous && let Some(next) = provider_cursor(value) {
            if !self.cursors.insert(next.to_owned()) {
                return Err(history_error());
            }
            return Ok(Some(next));
        }
        Ok(None)
    }

}

impl PageSource {
    pub(super) fn read(
        self,
        thread: &str,
        archive_store: &ArchiveStore,
        replies: &ReplyStore,
    ) -> io::Result<ReadHistory> {
        match self {
            Self::Claude(read) => read.read(thread, archive_store, replies),
            Self::Provider(value) => provider_page(&value, thread, archive_store, replies),
            Self::Cursor(Cursor::Provider { next, after }) => {
                if let Some(archive) = archive_store
                    .read(thread)
                    .ok()
                    .flatten()
                    .filter(|archive| archive.contains(&after))
                {
                    checkpoint_page(thread, replies, archive, Some(&after))
                } else {
                    Ok(ReadHistory::Fetch(next))
                }
            }
            Self::Cursor(Cursor::Checkpoint { after }) => {
                let archive = archive_store.read(thread)?.ok_or_else(history_error)?;
                checkpoint_page(thread, replies, archive, after.as_deref())
            }
            Self::Fallback(error) => {
                let archive = archive_store
                    .read(thread)?
                    .ok_or_else(|| io::Error::other(error))?;
                checkpoint_page(thread, replies, archive, None)
            }
        }
    }
}

fn provider_page(
    value: &Value,
    thread: &str,
    archive_store: &ArchiveStore,
    replies: &ReplyStore,
) -> io::Result<ReadHistory> {
    let turns = history_turns(value)?;
    let next = provider_cursor(value);
    let archive = archive_store
        .read(thread)
        .ok()
        .flatten()
        .filter(|archive| !archive.is_empty());
    let overlaps = archive.as_ref().and_then(|archive| {
        turns
            .iter()
            .position(|turn| turn["id"].as_str().is_some_and(|id| archive.contains(id)))
    });
    if let Some(mut archive) = archive.filter(|_| overlaps.is_some() || next.is_none()) {
        let keep = overlaps.unwrap_or(turns.len());
        let mut page = turns[..keep].to_vec();
        let remaining = TURNS_PER_PAGE.saturating_sub(keep);
        let next = if remaining == 0 {
            Some(Cursor::Checkpoint { after: None }.encode())
        } else {
            let (more, after) = archive.page(None, remaining)?;
            page.extend(more);
            after.map(|after| Cursor::Checkpoint { after: Some(after) }.encode())
        };
        let page = history_from_turns(&page, true, Some((replies, thread)));
        return Ok(ReadHistory::Page(page, next));
    }
    let next = next.map(|next| {
        if archive_store.0.is_some()
            && let Some(after) = turns.last().and_then(|turn| turn["id"].as_str())
        {
            Cursor::Provider {
                next: next.to_owned(),
                after: after.to_owned(),
            }
            .encode()
        } else {
            next.to_owned()
        }
    });
    let page = history_from_turns(turns, true, Some((replies, thread)));
    Ok(ReadHistory::Page(page, next))
}

fn checkpoint_page(
    thread: &str,
    replies: &ReplyStore,
    mut archive: Archive,
    after: Option<&str>,
) -> io::Result<ReadHistory> {
    let (turns, next) = archive.page(after, TURNS_PER_PAGE)?;
    let page = history_from_turns(&turns, true, Some((replies, thread)));
    let next = next.map(|after| Cursor::Checkpoint { after: Some(after) }.encode());
    Ok(ReadHistory::Page(page, next))
}

fn history_params(thread: &str, cursor: Option<&str>) -> Value {
    let mut params = json!({
        "threadId":thread,"limit":TURNS_PER_PAGE,"sortDirection":"desc","itemsView":"full",
    });
    if let Some(cursor) = cursor {
        params["cursor"] = json!(cursor);
    }
    params
}

fn history_turns(value: &Value) -> io::Result<&[Value]> {
    value["data"]
        .as_array()
        .map(Vec::as_slice)
        .ok_or_else(history_error)
}

fn provider_cursor(value: &Value) -> Option<&str> {
    value["nextCursor"]
        .as_str()
        .filter(|cursor| !cursor.is_empty())
}

fn history_error() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "Couldn't save or open the full Codex transcript.",
    )
}
