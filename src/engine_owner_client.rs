use super::*;
use crate::desktop_bridge::{Operation, Reply, Submission, call};
use crate::owner_terminal;
use std::hash::{DefaultHasher, Hash, Hasher};

const POLL: Duration = Duration::from_millis(700);
const HISTORY_POLL: Duration = Duration::from_millis(1400);
const IDLE_HISTORY_POLL: Duration = Duration::from_secs(8);
const GOAL_POLL: Duration = Duration::from_secs(3);
const QUOTA_POLL: Duration = Duration::from_secs(2);
const ACCOUNT_POLL: Duration = Duration::from_secs(2);
const CATALOG_POLL: Duration = Duration::from_secs(2);

pub(super) fn supports(action: &Action) -> bool {
    if let Action::ContinueWithModel { review, .. } = action {
        return review.hosted.is_some() || review.targets_local_ollama() || review.switches_hosted_providers();
    }
    matches!(
        action,
        Action::List(_)
            | Action::ReadSkillConsent { reply: None, .. }
            | Action::ChangeThread { .. }
            | Action::ListModels
            | Action::ReadQuota
            | Action::BeginLogin
            | Action::CancelLogin
            | Action::Logout
            | Action::RestartCodex
            | Action::ClaudeAccount(_)
            | Action::New
            | Action::Resume(_)
            | Action::OlderHistory { .. }
            | Action::ContinuationHistory { .. }
            | Action::QuoteChat { .. }
            | Action::FindSubagent { reply: None, .. }
            | Action::PreviewFile { .. }
            | Action::ReadGit { view: GitView::Status, .. }
            | Action::GitReview(_)
            | Action::OpenShell { .. }
            | Action::WriteShell { .. }
            | Action::ResizeShell { .. }
            | Action::StopShell(_)
            | Action::CompactChat { .. }
            | Action::DraftFollowUp { recipient: FollowUpRecipient::Window(_), .. }
            | Action::SetAutoCompactionPercent(_)
            | Action::ReadOwnerAutoCompaction { .. }
            | Action::ReadCompactionThreshold { .. }
            | Action::InspectInventory { kind: Inventory::Settings | Inventory::ManagedPolicy | Inventory::Mcp | Inventory::Plugins | Inventory::ChooseSkill, .. }
            | Action::McpLogin { reply: None, .. }
            | Action::ManageSkills(_)
            | Action::SetSkillEnabled { .. }
            | Action::OwnerSkills { reply: None, .. }
            | Action::AppInventory { reply: None, .. }
            | Action::Plugins { reply: None, .. }
            | Action::ChatPermissions { reply: None, .. }
            | Action::ProjectCodexSettings { reply: None, .. }
            | Action::Send { .. }
            | Action::Followup { .. }
            | Action::ListQueue(_)
            | Action::RunQueued { .. }
            | Action::RemoveQueued { .. }
            | Action::Interrupt
            | Action::InterruptForFollowup
            | Action::Safety { .. }
            | Action::OwnerSafety { .. }
            | Action::Approval { .. }
            | Action::ApprovalForSession { .. }
            | Action::AnswerQuestions { .. }
            | Action::AnswerMcpElicitation { .. }
            | Action::PermissionDecision { .. }
            | Action::ProjectChatApproval { .. }
            | Action::LaunchGoal(_)
            | Action::Goal {
                change: GoalAction::Read { .. } | GoalAction::Pause | GoalAction::Resume,
                ..
            }
            | Action::Shutdown
    )
}

pub(super) fn supports_inspection(action: &Action) -> bool {
    matches!(action,
        Action::List(_) | Action::New | Action::Resume(_)
        | Action::OlderHistory { .. } | Action::ContinuationHistory { .. }
        | Action::QuoteChat { .. } | Action::FindSubagent { reply: None, .. }
        | Action::PreviewFile { .. } | Action::ReadGit { view: GitView::Status, .. }
        | Action::GitReview(_) | Action::Goal { change: GoalAction::Read { .. }, .. }
        | Action::Shutdown
    )
}

impl OwnerStopEndpoint {
    pub(super) fn stop(&self, workspace: PathBuf, target: OwnerTurnTarget) -> Result<(), &'static str> {
        if self.pending.swap(true, Ordering::AcqRel) {
            return Err("Kraken is still confirming Stop.");
        }
        let path = self.path.clone();
        let output = self.output.clone();
        let pending = Arc::clone(&self.pending);
        let spawn = thread::Builder::new().name("kraken-owner-stop".into()).spawn(move || {
            let reply = (|| {
                let id = claude_store::new_session_id()?;
                let key = crate::chat_control::Key::local()?;
                let mut reply = crate::desktop_bridge::call_from(&path, &key, Operation::Stop {
                    engine: target.engine.clone(), request_id: id.clone(), workspace,
                    thread: target.thread, turn_id: target.turn_id,
                });
                let deadline = Instant::now() + Duration::from_secs(4);
                while matches!(reply, Ok(Reply::Pending) | Err(_)) && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(50));
                    reply = call(&path, Operation::Receipt { engine: target.engine.clone(), request_id: id.clone() });
                }
                reply
            })();
            pending.store(false, Ordering::Release);
            if !matches!(reply, Ok(Reply::Accepted)) {
                let message = match reply {
                    Ok(Reply::Busy | Reply::EngineChanged) => "The turn changed before Stop reached its owner.".into(),
                    reply => failure("stop the displayed turn", reply),
                };
                let _ = output.send(Event::Finished(message));
            }
        });
        if spawn.is_err() {
            self.pending.store(false, Ordering::Release);
            return Err("Kraken couldn’t dispatch Stop.");
        }
        Ok(())
    }
}

pub(super) fn attach(path: PathBuf, workspace: PathBuf, remote: bool) -> io::Result<Engine> {
    let (epoch, inspection) = match hello(&path, &workspace) {
        Ok((epoch, inspection)) => (Some(epoch), inspection),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound
                    | io::ErrorKind::ConnectionRefused
                    | io::ErrorKind::TimedOut
                    | io::ErrorKind::WouldBlock
            ) =>
        {
            (None, false)
        }
        Err(error) => return Err(error),
    };
    let (commands, inbox) = mpsc::channel();
    let (action_slots, actions_taken) = mpsc::sync_channel(ACTIONS_IN_FLIGHT);
    let (output, events) = mpsc::sync_channel(24);
    let wake = Arc::new(Mutex::new(None));
    let output = Delivery {
        output,
        wake: Arc::clone(&wake),
    };
    let stop = OwnerStopEndpoint {
        path: path.clone(), output: output.clone(), pending: Arc::new(AtomicBool::new(false)),
    };
    let allowed = workspace.clone();
    let inspection = Arc::new(AtomicBool::new(inspection));
    let owner_inspection = Arc::clone(&inspection);
    let worker = thread::Builder::new()
        .name("kraken-owner-viewer".into())
        .spawn(move || {
            let mut client = Client {
                path,
                workspace: allowed,
                remote,
                epoch,
                inspection,
                output,
                selection: None,
                terminals: HashMap::new(),
                git_job: None,
                background_turns: HashMap::new(),
                selection_id: 0,
                history_job: None,
                requested_history: None,
                compaction: None,
                thread_change: None,
                plugin_job: None,
                project_settings_job: None,
                apps_job: None,
                catalog_revision: 0,
                legacy_sidebar: false,
                next_catalog_read: Instant::now(),
                next_goal_read: Instant::now(),
                next_quota_read: Instant::now(),
                quota: None,
                account_status: None,
                codex_account: None,
                claude_account: None,
                next_account_read: Instant::now(),
                safety: Some(ChatSafety::ASK_FIRST),
            };
            let _ = client.run(inbox, actions_taken);
        })?;
    Ok(Engine {
        commands,
        action_slots,
        events,
        wake,
        worker: Some(worker),
        popup_explainer: PopupExplainer::new(None),
        group: Arc::new(Mutex::new(None)),
        owner_workspace: Some(workspace),
        owner_inspection: Some(owner_inspection),
        owner_stop: Some(stop),
    })
}

struct Client {
    path: PathBuf,
    workspace: PathBuf,
    remote: bool,
    epoch: Option<String>,
    inspection: Arc<AtomicBool>,
    output: Delivery,
    selection: Option<Selection>,
    terminals: HashMap<String, OwnerShell>,
    git_job: Option<(GitRequestKind, Receiver<io::Result<Reply>>)>,
    background_turns: HashMap<String, String>,
    selection_id: u64,
    history_job: Option<HistoryJob>,
    requested_history: Option<HistoryQuery>,
    compaction: Option<CompactionJob>,
    thread_change: Option<ThreadChangeJob>,
    plugin_job: Option<(String, Receiver<io::Result<Reply>>)>,
    project_settings_job: Option<(String, Receiver<io::Result<Reply>>)>,
    apps_job: Option<AppInventoryJob>,
    catalog_revision: u64,
    legacy_sidebar: bool,
    next_catalog_read: Instant,
    next_goal_read: Instant,
    next_quota_read: Instant,
    quota: Option<Result<OwnerQuota, ()>>,
    account_status: Option<OwnerAccountStatus>,
    codex_account: Option<AccountRequest>,
    claude_account: Option<AccountRequest>,
    next_account_read: Instant,
    /// The window's YOLO and guard choice, applied on the owner to each chat
    /// this viewer drives.
    safety: Option<ChatSafety>,
}

struct OwnerShell {
    input: SyncSender<String>,
    size: Arc<Mutex<Option<(u16, u16)>>>,
    finished: Arc<AtomicBool>,
}

enum GitRequestKind {
    Status,
    Review,
}

impl GitRequestKind {
    fn event(&self, result: io::Result<Reply>) -> Event {
        let error = |reply| match reply {
            Ok(Reply::WrongWorkspace) => "The remote owner does not serve this workspace.".into(),
            Ok(Reply::EngineChanged) => "The remote owner changed. Refresh the Git review.".into(),
            Ok(Reply::Busy) => "The workspace owner is busy. Refresh before trying again.".into(),
            _ => "The remote Git request did not complete. Refresh before retrying.".into(),
        };
        match self {
            Self::Status => Event::Git {
                view: GitView::Status,
                result: match result {
                    Ok(Reply::GitStatus { result }) => result,
                    other => Err(error(other)),
                },
            },
            Self::Review => Event::GitReview(match result {
                Ok(Reply::GitReview { result }) => result,
                other => Err(error(other)),
            }),
        }
    }
}

struct AccountRequest {
    id: String,
    last: Option<AccountProgress>,
}

struct Selection {
    thread: String,
    view: Option<NativeView>,
    goal: Option<NativeGoal>,
    ready: bool,
    submitted: bool,
    history_hash: Option<u64>,
    next_history_read: Instant,
}

struct HistoryQuery {
    selection_id: u64,
    thread: String,
    cursor: Option<String>,
    older: bool,
}

struct HistoryJob {
    query: HistoryQuery,
    result: Receiver<io::Result<Reply>>,
}

struct CompactionJob {
    thread: String,
    request: String,
}

struct ThreadChangeJob {
    thread: String,
    change: ThreadChange,
    epoch: String,
    request: String,
    selection_id: u64,
}

struct AppInventoryJob {
    scope: AppInventoryScope,
    epoch: String,
    selection: u64,
    response: Receiver<io::Result<Reply>>,
}

impl Client {
    fn start_git(
        &mut self, workspace: &Path, kind: GitRequestKind, operation: impl FnOnce(String) -> Operation,
    ) -> io::Result<()> {
        let Some(epoch) = self.epoch.clone().filter(|_| self.remote && workspace == self.workspace && self.git_job.is_none()) else {
            return self.output.send(kind.event(Ok(Reply::Unavailable)));
        };
        let operation = operation(epoch);
        let socket = self.path.clone();
        let (reply, response) = mpsc::channel();
        if thread::Builder::new().name("kraken-remote-git".into()).spawn(move || {
            let _ = reply.send(call(&socket, operation));
        }).is_err() {
            return self.output.send(kind.event(Ok(Reply::Unavailable)));
        }
        self.git_job = Some((kind, response));
        Ok(())
    }

    fn finish_git(&mut self) -> io::Result<()> {
        let Some((_, receiver)) = &self.git_job else { return Ok(()) };
        let result = match receiver.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return Ok(()),
            Err(mpsc::TryRecvError::Disconnected) => Ok(Reply::Unavailable),
        };
        let (kind, _) = self.git_job.take().expect("a Git request is pending");
        self.output.send(kind.event(result))
    }

    fn open_shell(&mut self, id: String, workspace: PathBuf, (rows, cols): (u16, u16)) -> io::Result<()> {
        self.terminals.retain(|_, shell| !shell.finished.load(Ordering::Acquire));
        let Some(epoch) = self.epoch.clone().filter(|_| {
            self.remote && self.workspace == workspace && valid_id(&id)
                && self.terminals.len() < SHELL_LIMIT && !self.terminals.contains_key(&id)
                && owner_terminal::valid_grid(rows, cols)
        }) else {
            return self.output.send(Event::ShellClosed {
                id, message: "The remote workspace cannot open this terminal.".into(),
            });
        };
        let (input, inbox) = mpsc::sync_channel(8);
        let size = Arc::new(Mutex::new(None));
        let finished = Arc::new(AtomicBool::new(false));
        let dimensions = Arc::clone(&size);
        let ended = Arc::clone(&finished);
        let socket = self.path.clone();
        let output = self.output.clone();
        let terminal = id.clone();
        match thread::Builder::new().name("kraken-remote-terminal".into()).spawn(move || {
            let message = match crate::desktop_bridge::open_terminal(&socket, epoch, workspace, rows, cols) {
                Ok(stream) => owner_terminal::view(stream, inbox, &dimensions, |bytes| {
                    output.send(Event::ShellData { id: terminal.clone(), bytes })
                }).unwrap_or_else(|_| "Remote terminal disconnected.".into()),
                Err(error) => error.to_string(),
            };
            ended.store(true, Ordering::Release);
            let _ = output.send(Event::ShellClosed { id: terminal, message });
        }) {
            Ok(_) => {
                self.terminals.insert(id, OwnerShell { input, size, finished });
                Ok(())
            }
            Err(error) => self.output.send(Event::ShellClosed { id, message: error.to_string() }),
        }
    }

    fn run(&mut self, inbox: Receiver<Input>, actions_taken: Receiver<()>) -> io::Result<()> {
        if self.epoch.is_some() {
            self.connected()?;
        } else {
            self.output.send(Event::OwnerDisconnected)?;
        }
        let mut next_poll = Instant::now() + POLL;
        loop {
            match inbox.recv_timeout(Duration::from_millis(100)) {
                Ok(Input::Action(Action::Shutdown)) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Ok(());
                }
                Ok(Input::Action(action)) => {
                    let _ = actions_taken.try_recv();
                    self.action(action)?;
                }
                Ok(_) | Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            self.finish_history()?;
            self.finish_git()?;
            self.finish_plugins()?;
            self.finish_project_settings()?;
            self.finish_app_inventory()?;
            if Instant::now() >= next_poll {
                self.poll()?;
                if self.epoch.is_some() && Instant::now() >= self.next_account_read {
                    self.read_accounts()?;
                }
                if self.epoch.is_some() && Instant::now() >= self.next_catalog_read {
                    self.read_sidebar()?;
                }
                next_poll = Instant::now() + POLL;
            }
            self.start_history()?;
        }
    }

    fn connected(&self) -> io::Result<()> {
        self.output.send(Event::Account {
            mode: if self.inspection.load(Ordering::Acquire) { "Workspace inspection" } else { "Workspace owner" },
            pid: 0,
        })
    }

    fn request(&self, operation: impl FnOnce(String) -> Operation) -> io::Result<Reply> {
        let epoch = self
            .epoch
            .clone()
            .ok_or_else(|| io::Error::other("The Kraken backend is disconnected."))?;
        let operation = operation(epoch);
        if operation.controlled_chat().is_some() || matches!(&operation, Operation::ChatControl { .. }) {
            crate::desktop_bridge::call_from(&self.path, &crate::chat_control::Key::local()?, operation)
        } else {
            call(&self.path, operation)
        }
    }

    fn owner_skills(&mut self, workspace: PathBuf, command: OwnerSkillsCommand, choose: bool) -> io::Result<()> {
        let result = if workspace != self.workspace {
            Err("Choose the connected owner workspace to manage its skills.".into())
        } else {
            match self.request(|engine| Operation::CodexSkills { engine, workspace: workspace.clone(), command }) {
                Ok(Reply::CodexSkills { result }) => result,
                Ok(Reply::InvalidRequest) => Err("Update the workspace owner to manage its Codex skills.".into()),
                Ok(Reply::EngineChanged) => {
                    self.disconnected()?;
                    Err("The workspace owner restarted. Reload skills after it reconnects.".into())
                }
                _ => Err("The workspace owner could not confirm the Codex skill settings.".into()),
            }
        };
        if choose {
            return self.output.send(match result {
                Ok(ManagedSkillsUpdate::Catalog { skills, .. }) => Event::SkillChoices(skills.iter()
                    .filter(|skill| skill.enabled)
                    .filter_map(|skill| selectable_skill(&skill.provider_name, skill.path.to_str()?, &skill.scope))
                    .take(60).collect()),
                Err(message) => Event::Finished(message),
                _ => Event::Finished("The workspace owner did not return the skill catalog.".into()),
            });
        }
        self.output.send(Event::ManagedSkills { workspace, result })
    }

    fn start_plugins(&mut self, workspace: PathBuf, command: PluginCommand) -> io::Result<()> {
        if workspace != self.workspace || self.epoch.is_none() || self.plugin_job.is_some() {
            return self.output.send(Event::Plugins {
                workspace,
                result: Err("Choose the connected owner workspace and wait for any plugin command to finish.".into()),
            });
        }
        let epoch = self.epoch.clone().expect("owner epoch checked");
        let path = self.path.clone();
        let operation = Operation::Plugins { engine: epoch.clone(), workspace: workspace.clone(), command };
        let (result, response) = mpsc::channel();
        if thread::Builder::new().name("kraken-owner-plugins".into()).spawn(move || {
            let _ = result.send(call(&path, operation));
        }).is_err() {
            return self.output.send(Event::Plugins {
                workspace, result: Err("Kraken could not start the Codex plugin command.".into()),
            });
        }
        self.plugin_job = Some((epoch, response));
        Ok(())
    }

    fn finish_plugins(&mut self) -> io::Result<()> {
        let Some((epoch, response)) = &self.plugin_job else { return Ok(()) };
        let result = match response.try_recv() {
            Ok(Ok(Reply::Plugins { result })) if self.epoch.as_ref() == Some(epoch) => result,
            Ok(Ok(Reply::InvalidRequest)) => Err("Update the workspace owner to manage Codex plugins.".into()),
            Ok(Ok(Reply::Busy)) => Err("The workspace owner is busy. Try again.".into()),
            Err(mpsc::TryRecvError::Empty) => return Ok(()),
            _ => Err("The workspace owner could not confirm the plugin command. Reopen Codex Plugins to check.".into()),
        };
        self.plugin_job = None;
        self.output.send(Event::Plugins { workspace: self.workspace.clone(), result })
    }

    fn start_project_settings(&mut self, workspace: PathBuf, edit: Option<ProjectCodexEdit>, include_plugins: bool) -> io::Result<()> {
        let Some(epoch) = self.epoch.clone().filter(|_| workspace == self.workspace && self.project_settings_job.is_none()) else {
            return self.output.send(Event::ProjectCodexSettings {
                workspace, result: Err("Choose the connected owner workspace and wait for any settings request to finish.".into()),
            });
        };
        let path = self.path.clone();
        let working_folder = workspace.clone();
        let owner = epoch.clone();
        let (result, response) = mpsc::channel();
        if thread::Builder::new().name("kraken-owner-project-settings".into()).spawn(move || {
            let request = |include_plugins, include_mcp, include_mcp_setup| call(&path, Operation::ProjectCodexSettings {
                engine: owner.clone(), workspace: working_folder.clone(), edit: edit.clone(),
                include_plugins, include_mcp, include_mcp_setup,
            });
            let mut reply = request(include_plugins, true, true);
            if matches!(reply, Ok(Reply::InvalidRequest)) && edit.as_ref().is_none_or(|edit| edit.plugin.is_none()) {
                if include_plugins {
                    reply = request(false, true, true);
                }
                if matches!(reply, Ok(Reply::InvalidRequest)) && edit.as_ref().is_none_or(|edit| edit.mcp_setup.is_none()) {
                    reply = request(false, true, false);
                    if matches!(reply, Ok(Reply::InvalidRequest)) && edit.as_ref().is_none_or(|edit| edit.mcp.is_none()) {
                        reply = request(false, false, false);
                    }
                }
            }
            let _ = result.send(reply);
        }).is_err() {
            return self.output.send(Event::ProjectCodexSettings {
                workspace, result: Err("Kraken could not start the workspace settings request.".into()),
            });
        }
        self.project_settings_job = Some((epoch, response));
        Ok(())
    }

    fn finish_project_settings(&mut self) -> io::Result<()> {
        let Some((epoch, response)) = &self.project_settings_job else { return Ok(()) };
        let reply = match response.try_recv() {
            Ok(reply) => reply,
            Err(mpsc::TryRecvError::Empty) => return Ok(()),
            Err(mpsc::TryRecvError::Disconnected) => Ok(Reply::Unavailable),
        };
        let epoch_matches = self.epoch.as_ref() == Some(epoch);
        self.project_settings_job = None;
        let result = match reply {
            _ if !epoch_matches => Err("The workspace owner changed. Reopen the editor when it reconnects.".into()),
            Ok(Reply::ProjectCodexSettings { result }) => result,
            Ok(Reply::EngineChanged) => {
                self.disconnected()?;
                Err("The workspace owner restarted. Try again when it reconnects.".into())
            }
            reply => Err(failure("load Codex project settings", reply)),
        };
        self.output.send(Event::ProjectCodexSettings { workspace: self.workspace.clone(), result })
    }

    fn start_app_inventory(&mut self, scope: AppInventoryScope, query: AppInventoryQuery) -> io::Result<()> {
        let thread = self.selected_thread().filter(|thread| !claude_store::is_thread(thread));
        let current = scope.workspace == self.workspace && scope.thread.as_deref() == thread && self.apps_job.is_none();
        let Some(epoch) = self.epoch.clone().filter(|_| current) else {
            return self.output.send(Event::AppInventory {
                scope, result: Err("Choose the connected workspace and chat before opening Connected Apps.".into()),
            });
        };
        let operation = Operation::AppInventory { engine: epoch.clone(), scope: scope.clone(), query };
        let path = self.path.clone();
        let (reply, response) = mpsc::channel();
        if thread::Builder::new().name("kraken-owner-apps".into()).spawn(move || {
            let _ = reply.send(call(&path, operation));
        }).is_err() {
            return self.output.send(Event::AppInventory {
                scope, result: Err("Kraken could not start the Connected Apps request.".into()),
            });
        }
        self.apps_job = Some(AppInventoryJob { scope, epoch, selection: self.selection_id, response });
        Ok(())
    }

    fn finish_app_inventory(&mut self) -> io::Result<()> {
        let Some(job) = &self.apps_job else { return Ok(()) };
        let reply = match job.response.try_recv() {
            Ok(reply) => reply,
            Err(mpsc::TryRecvError::Empty) => return Ok(()),
            Err(mpsc::TryRecvError::Disconnected) => Ok(Reply::Unavailable),
        };
        let job = self.apps_job.take().expect("checked Connected Apps request");
        let result = match reply {
            _ if self.epoch.as_ref() != Some(&job.epoch) || self.selection_id != job.selection =>
                Err("The workspace owner or selected chat changed. Reopen Connected Apps.".into()),
            Ok(Reply::AppInventory { result }) => result,
            Ok(Reply::InvalidRequest) => Err("Update the workspace owner to use Connected Apps in this window.".into()),
            Ok(Reply::EngineChanged) => {
                self.disconnected()?;
                Err("The workspace owner restarted. Reopen Connected Apps after it reconnects.".into())
            }
            reply => Err(failure("open Connected Apps", reply)),
        };
        self.output.send(Event::AppInventory { scope: job.scope, result })
    }

    fn action(&mut self, action: Action) -> io::Result<()> {
        let outcome = match action {
            Action::DraftFollowUp { thread, workspace, excerpt, recipient: FollowUpRecipient::Window(request) } => {
                let current = workspace == self.workspace && self.selected_thread() == Some(thread.as_str());
                let Some(epoch) = self.epoch.clone().filter(|_| current) else {
                    return self.output.send(Event::FollowUpDraft { request, result: Err(NativeSendError::Unavailable) });
                };
                let path = self.path.clone();
                let output = self.output.clone();
                let worker = thread::Builder::new().name("kraken-owner-follow-up".into()).spawn(move || {
                    let result = match call(&path, Operation::DraftFollowUp { engine: epoch, workspace, thread, excerpt }) {
                        Ok(Reply::FollowUpDraft { text }) => engine_follow_up_draft::draft(&text),
                        _ => Err(NativeSendError::Unavailable),
                    };
                    let _ = output.send(Event::FollowUpDraft { request, result });
                });
                if worker.is_err() {
                    return self.output.send(Event::FollowUpDraft { request, result: Err(NativeSendError::Unavailable) });
                }
                return Ok(());
            }
            Action::ReadSkillConsent { workspace, references, request, reply: None } => {
                let result = if workspace == self.workspace {
                    match self.request(|engine| Operation::SkillConsent { engine, workspace, references }) {
                        Ok(Reply::SkillConsent { result }) => result,
                        Ok(Reply::EngineChanged) => {
                            self.disconnected()?;
                            Err("The workspace owner restarted. Try again when it reconnects.".into())
                        }
                        _ => Err("The workspace owner could not verify these Codex skills.".into()),
                    }
                } else {
                    Err("This project is outside the attached workspace.".into())
                };
                return self.output.send(Event::SkillConsent { request, result });
            }
            Action::List(query) => {
                match self.request(|engine| Operation::Catalog { engine, query }) {
                    Ok(Reply::Catalog { page }) => return self.output.send(Event::Threads(page)),
                    reply => failure("list chats", reply),
                }
            }
            Action::ListModels => return self.models(),
            Action::ReadQuota => return self.read_quota(true),
            Action::BeginLogin => return self.change_account(OwnerAccountChange::BeginCodexLogin),
            Action::CancelLogin => {
                if let Some(job) = &self.codex_account {
                    return self.change_account(OwnerAccountChange::CancelCodexLogin { login: job.id.clone() });
                }
                return self.output.send(Event::LoginState { message: "No Codex sign-in is open in this window.".into(), pending: false });
            }
            Action::Logout => return self.change_account(OwnerAccountChange::SignOutCodex),
            Action::RestartCodex => return self.change_account(OwnerAccountChange::RestartCodex),
            Action::ClaudeAccount(change) => {
                let action = match change {
                    ClaudeAccountChange::Status => OwnerAccountChange::ClaudeStatus,
                    ClaudeAccountChange::SignOut => OwnerAccountChange::SignOutClaude,
                    ClaudeAccountChange::SignIn => {
                        if let Some(job) = &self.claude_account
                            && self.account_status.is_some_and(|status| status.can_cancel_claude)
                        {
                            OwnerAccountChange::CancelClaudeLogin { login: job.id.clone() }
                        } else {
                            OwnerAccountChange::SignInClaude
                        }
                    }
                };
                return self.change_account(action);
            }
            Action::ReadOwnerAutoCompaction { initialize } => {
                return self.auto_compaction(initialize.map(|percent| AutoCompactionUpdate::Initialize { percent }));
            }
            Action::SetAutoCompactionPercent(percent) => {
                return self.auto_compaction(Some(AutoCompactionUpdate::Set { percent }));
            }
            Action::ReadCompactionThreshold { workspace, request } => {
                let result = if workspace == self.workspace {
                    match self.request(|engine| Operation::CompactionThreshold { engine, workspace }) {
                        Ok(Reply::CompactionThreshold { tokens }) => Ok(tokens),
                        Ok(Reply::EngineChanged) => {
                            self.disconnected()?;
                            Err(())
                        }
                        _ => Err(()),
                    }
                } else {
                    Err(())
                };
                return self.output.send(Event::CompactionThreshold { request, result });
            }
            Action::InspectInventory { workspace, kind: kind @ (Inventory::Settings | Inventory::ManagedPolicy) } => {
                let managed = matches!(kind, Inventory::ManagedPolicy);
                let result = if workspace != self.workspace {
                    Err("This project is outside the attached workspace.".into())
                } else {
                    match self.request(|engine| if managed {
                        Operation::ManagedPolicy { engine, workspace }
                    } else {
                        Operation::EffectiveSettings { engine, workspace }
                    }) {
                        Ok(Reply::EffectiveSettings { text }) if !managed => Ok(text),
                        Ok(Reply::ManagedPolicy { text }) if managed => Ok(text),
                        Ok(Reply::EngineChanged) => {
                            self.disconnected()?;
                            Err("The workspace owner restarted. Try again when it reconnects.".into())
                        }
                        Ok(Reply::Busy) => Err("The workspace owner is busy. Try again.".into()),
                        _ if managed => Err("The workspace owner could not read managed Codex policy.".into()),
                        _ => Err("The workspace owner could not read effective Codex settings.".into()),
                    }
                };
                return self.output.send(Event::Preview {
                    title: kind.title().into(),
                    result,
                });
            }
            Action::InspectInventory { workspace, kind: Inventory::Mcp } => {
                let result = if workspace != self.workspace {
                    Err("This project is outside the attached workspace.".into())
                } else {
                    let thread = self.selected_thread()
                        .filter(|thread| !claude_store::is_thread(thread))
                        .map(str::to_owned);
                    match self.request(|engine| Operation::McpServers { engine, workspace, thread }) {
                        Ok(Reply::McpServers { text }) => Ok(text),
                        Ok(Reply::EngineChanged) => {
                            self.disconnected()?;
                            Err("The workspace owner restarted. Try again when it reconnects.".into())
                        }
                        Ok(Reply::Busy) => Err("The workspace owner is busy. Try again.".into()),
                        _ => Err("The workspace owner could not read the Codex MCP servers.".into()),
                    }
                };
                return self.output.send(Event::Preview { title: Inventory::Mcp.title().into(), result });
            }
            Action::InspectInventory { workspace, kind: Inventory::Plugins } => {
                let result = if workspace != self.workspace {
                    Err("This project is outside the attached workspace.".into())
                } else {
                    match self.request(|engine| Operation::WorkspacePlugins { engine, workspace }) {
                        Ok(Reply::WorkspacePlugins { text }) => Ok(text),
                        Ok(Reply::InvalidRequest) => Err("Update the workspace owner to read its plugin catalogue.".into()),
                        _ => Err("The workspace owner could not read the workspace plugin catalogue.".into()),
                    }
                };
                return self.output.send(Event::Preview { title: "Workspace Plugin Catalogue".into(), result });
            }
            Action::Plugins { workspace, command, reply: None } => {
                return self.start_plugins(workspace, command);
            }
            Action::InspectInventory { workspace, kind: Inventory::ChooseSkill } => {
                return self.owner_skills(workspace, OwnerSkillsCommand::Catalog, true);
            }
            Action::ManageSkills(workspace) => return self.owner_skills(workspace, OwnerSkillsCommand::Catalog, false),
            Action::SetSkillEnabled { workspace, path, enabled } => {
                return self.owner_skills(workspace, OwnerSkillsCommand::Toggle { path, enabled }, false);
            }
            Action::OwnerSkills { workspace, command, reply: None } => return self.owner_skills(workspace, command, false),
            Action::McpLogin { scope, command, reply: None } => {
                let thread = self.selected_thread().filter(|thread| !claude_store::is_thread(thread));
                let result = if scope.workspace != self.workspace
                    || !matches!(command, McpLoginCommand::Forget { .. }) && scope.thread.as_deref() != thread
                {
                    Err("Open this Codex chat before checking its MCP servers.".into())
                } else {
                    match self.request(|engine| Operation::McpLogin { engine, scope: scope.clone(), command: command.clone() }) {
                        Ok(Reply::McpLogin { result }) => result,
                        Ok(Reply::InvalidRequest) if matches!(command, McpLoginCommand::Inventory) => {
                            match self.request(|engine| Operation::McpServers { engine, workspace: scope.workspace.clone(), thread: scope.thread.clone() }) {
                                Ok(Reply::McpServers { text }) => Ok(McpLoginReply::Inventory { text, servers: Vec::new(), needs_load: false }),
                                _ => Err("The workspace owner could not read the Codex MCP servers.".into()),
                            }
                        }
                        Ok(Reply::EngineChanged) => {
                            self.disconnected()?;
                            Err("The workspace owner restarted. Reopen MCP Servers after it reconnects.".into())
                        }
                        _ => Err("The workspace owner could not confirm the MCP sign-in.".into()),
                    }
                };
                return self.output.send(Event::McpLogin { scope, command, result });
            }
            Action::AppInventory { scope, query, reply: None } =>
                return self.start_app_inventory(scope, query),
            Action::ChatPermissions { workspace, thread, profile, reply: None } => {
                let result = if workspace != self.workspace {
                    Err(NativeSendError::WrongWorkspace)
                } else if !self.selection.as_ref().is_some_and(|selected| selected.thread == thread && selected.ready) {
                    Err(NativeSendError::Unavailable)
                } else {
                    match self.request(|engine| Operation::ChatPermissions {
                        engine, workspace: workspace.clone(), thread: thread.clone(), profile,
                    }) {
                        Ok(Reply::ChatPermissions { result }) => Ok(result),
                        Ok(Reply::InvalidRequest) => Err(NativeSendError::InvalidInput),
                        Ok(Reply::WrongWorkspace) => Err(NativeSendError::WrongWorkspace),
                        Ok(Reply::WrongProvider) => Err(NativeSendError::WrongProvider),
                        Ok(Reply::Busy) => Err(NativeSendError::Busy),
                        Ok(Reply::EngineChanged) => {
                            self.disconnected()?;
                            Err(NativeSendError::Unavailable)
                        }
                        _ => Err(NativeSendError::Unavailable),
                    }
                };
                return self.output.send(Event::ChatPermissions { workspace, thread, result });
            }
            Action::ProjectCodexSettings { workspace, edit, include_plugins, reply: None } =>
                return self.start_project_settings(workspace, edit, include_plugins),
            Action::New => return self.select(None, false),
            Action::Resume(thread) => return self.select(Some(thread), false),
            Action::ChangeThread { id, workspace, change } if workspace == self.workspace => {
                return self.change_thread(id, change);
            }
            Action::FindSubagent { query, reply: None } => {
                let result = if query.workspace != self.workspace
                    || self.selected_thread() != Some(query.origin())
                {
                    Err(NativeSendError::WrongWorkspace)
                } else {
                    match self.request(|engine| Operation::FindSubagent { engine, query: query.clone() }) {
                        Ok(Reply::Subagent { navigation }) => Ok(navigation),
                        Ok(Reply::WrongWorkspace) => Err(NativeSendError::WrongWorkspace),
                        Ok(Reply::Busy) => Err(NativeSendError::Busy),
                        Ok(Reply::EngineChanged) => {
                            self.disconnected()?;
                            Err(NativeSendError::Unavailable)
                        }
                        _ => Err(NativeSendError::Unavailable),
                    }
                };
                return self.output.send(Event::SubagentFound { query, result });
            }
            Action::QuoteChat { id, workspace } => {
                if workspace != self.workspace || self.selected_thread() == Some(id.as_str()) {
                    return self.output.send(Event::ChatQuoteUnavailable);
                }
                let event = match self.request(|engine| Operation::QuoteChat {
                    engine, thread: id, workspace,
                }) {
                    Ok(Reply::ChatQuote { title, excerpt }) => Event::ChatQuote { title, excerpt },
                    Ok(Reply::EngineChanged) => {
                        self.disconnected()?;
                        Event::ChatQuoteUnavailable
                    }
                    _ => Event::ChatQuoteUnavailable,
                };
                return self.output.send(event);
            }
            Action::ListQueue(_) => return Ok(()), // Inspect already refreshes the owner's queue.
            Action::OlderHistory { thread, cursor } => {
                self.requested_history = Some(HistoryQuery {
                    selection_id: self.selection_id,
                    thread,
                    cursor: Some(cursor),
                    older: true,
                });
                return Ok(());
            }
            Action::ContinuationHistory {
                active,
                thread,
                workspace,
                cursor,
            } if workspace == self.workspace && self.selected_thread() == Some(active.as_str()) => {
                self.requested_history = Some(HistoryQuery {
                    selection_id: self.selection_id,
                    thread,
                    cursor,
                    older: true,
                });
                return Ok(());
            }
            Action::PreviewFile { workspace, reference } => {
                if workspace != self.workspace {
                    return self.output.send(Event::WorkspaceFile(Err(
                        "Choose a file inside this workspace.".into(),
                    )));
                }
                if self.remote {
                    let result = match self.request(|engine| Operation::ReadWorkspaceFile { engine, workspace, reference }) {
                        Ok(Reply::WorkspaceFile { result }) => result,
                        Ok(Reply::EngineChanged) => {
                            self.disconnected()?;
                            Err("The remote workspace owner changed. Reopen the file after reconnecting.".into())
                        }
                        _ => Err("The remote workspace owner could not read this file.".into()),
                    };
                    return self.output.send(Event::WorkspaceFile(result));
                }
                return self.output.preview_workspace_file(workspace, reference);
            }
            Action::ReadGit { workspace, view: GitView::Status } => {
                let target = workspace.clone();
                return self.start_git(&workspace, GitRequestKind::Status, |engine| {
                    Operation::GitStatus { engine, workspace: target }
                });
            }
            Action::GitReview(query) => {
                let workspace = query.workspace.clone();
                let apply = self.inspection.load(Ordering::Acquire) && query.update_index.is_some();
                return self.start_git(&workspace, GitRequestKind::Review, |engine| {
                    if apply { Operation::ApplyReviewedGit { engine, query } } else { Operation::GitReview { engine, query } }
                });
            }
            Action::OpenShell { id, workspace, size } => return self.open_shell(id, workspace, size),
            Action::WriteShell { id, text } => {
                if let Some(shell) = self.terminals.get(&id)
                    && !text.is_empty() && text.len() <= SHELL_WRITE_LIMIT
                    && let Err(mpsc::TrySendError::Full(_)) = shell.input.try_send(text)
                {
                    return self.output.send(Event::ShellData {
                        id, bytes: b"\r\nTerminal input buffer is full. Try again in a moment.\r\n".to_vec(),
                    });
                }
                return Ok(());
            }
            Action::ResizeShell { id, rows, cols } => {
                if let Some(shell) = self.terminals.get(&id) && owner_terminal::valid_grid(rows, cols) {
                    *shell.size.lock().expect("terminal size lock") = Some((rows, cols));
                }
                return Ok(());
            }
            Action::StopShell(id) => {
                self.terminals.remove(&id);
                return Ok(());
            }
            Action::CompactChat { thread, workspace }
                if workspace == self.workspace && self.selected_thread() == Some(thread.as_str()) =>
            {
                return self.compact(thread);
            }
            Action::Send {
                workspace,
                prompt,
                options,
            } if workspace == self.workspace => return self.send_prompt(prompt, options),
            Action::ContinueWithModel { review, prompt, options } => {
                return self.continue_with_provider(review, prompt, options);
            }
            Action::Followup {
                thread,
                prompt,
                mode,
                id,
            } if self.selected_thread() == Some(thread.as_str()) => {
                return self.followup(thread, prompt, mode, id);
            }
            Action::RunQueued { thread, workspace, item }
                if workspace == self.workspace && self.selected_thread() == Some(thread.as_str()) =>
            {
                return self.change_queue(thread, item, QueueChange::Run);
            }
            Action::RemoveQueued { thread, item } if self.selected_thread() == Some(thread.as_str()) => {
                return self.change_queue(thread, item, QueueChange::Remove);
            }
            Action::Interrupt | Action::InterruptForFollowup => return self.interrupt(),
            Action::Safety { auto_approve, guard } => {
                self.safety = Some(ChatSafety { auto_approve, guard });
                return Ok(());
            }
            Action::OwnerSafety { safety, target } => {
                self.safety = Some(safety);
                if let Some(OwnerTurnTarget { engine, thread, turn_id }) = target {
                    if self.epoch.as_deref() != Some(&engine) {
                        return self.output.send(Event::Finished(
                            "The owner changed before the turn’s tool approval setting could be updated.".into(),
                        ));
                    }
                    let result = self.request(|engine| Operation::SetTurnSafety {
                        engine, workspace: self.workspace.clone(), thread, turn_id, safety,
                    });
                    if !matches!(result, Ok(Reply::Accepted)) {
                        self.output.send(Event::Finished(failure("change the active turn’s tool approval setting", result)))?;
                    }
                }
                return Ok(());
            }
            Action::Approval { request, accepted } => {
                return self.resolve(request, NativeDecision::Command { accepted });
            }
            Action::ApprovalForSession { request } => {
                return self.resolve(request, NativeDecision::CommandForSession);
            }
            Action::AnswerQuestions { request, answers } => {
                return self.resolve(request, NativeDecision::Questions { answers });
            }
            Action::AnswerMcpElicitation { request, response } => {
                return self.resolve(request, NativeDecision::McpElicitation { response });
            }
            Action::PermissionDecision {
                request,
                filesystem,
                network,
                scope,
            } => {
                return self.resolve(
                    request,
                    NativeDecision::Permissions {
                        filesystem,
                        network,
                        scope,
                    },
                );
            }
            Action::ProjectChatApproval { request, decision } => {
                return self.resolve(request, NativeDecision::ProjectChat { decision });
            }
            Action::LaunchGoal(launch) => return self.launch_goal(launch),
            Action::Goal { thread, change } if self.selected_thread() == Some(thread.as_str()) => {
                return self.goal(change);
            }
            _ => "Select the workspace served by this owner.".into(),
        };
        self.output.send(Event::Finished(outcome))
    }

    fn selected_thread(&self) -> Option<&str> {
        self.selection
            .as_ref()
            .map(|selection| selection.thread.as_str())
    }

    fn change_account(&mut self, change: OwnerAccountChange) -> io::Result<()> {
        let claude = change.is_claude();
        let id = claude_store::new_session_id()?;
        let tracked_id = change.cancellation().unwrap_or(&id).to_owned();
        let response = self.request(|engine| Operation::ChangeOwnerAccount {
            engine, workspace: self.workspace.clone(), request_id: id.clone(), change,
        });
        let reply = self.confirm(&id, response);
        if matches!(reply, Ok(Reply::EngineChanged)) {
            return self.disconnected();
        }
        if !matches!(reply, Ok(Reply::Accepted)) {
            let message = failure(if claude { "complete the Claude account action" } else { "complete the Codex account action" }, reply);
            let event = if claude {
                Event::ClaudeAccount { signed_in: None, pending: false, message }
            } else {
                Event::LoginState {
                    message,
                    pending: self.account_status.is_some_and(|status| status.can_cancel_codex),
                }
            };
            return self.output.send(event);
        }
        let request = AccountRequest { id: tracked_id, last: None };
        if claude {
            self.claude_account = Some(request);
        } else {
            self.codex_account = Some(request);
        }
        self.read_accounts()
    }

    fn read_accounts(&mut self) -> io::Result<()> {
        if self.inspection.load(Ordering::Acquire) {
            self.next_account_read = Instant::now() + ACCOUNT_POLL;
            return Ok(());
        }
        let response = self.request(|engine| Operation::OwnerAccounts {
            engine,
            workspace: self.workspace.clone(),
            codex_request: self.codex_account.as_ref().map(|request| request.id.clone()),
            claude_request: self.claude_account.as_ref().map(|request| request.id.clone()),
        });
        self.next_account_read = Instant::now() + ACCOUNT_POLL;
        let view = match response {
            Ok(Reply::OwnerAccounts { view }) => view,
            Ok(Reply::EngineChanged) => return self.disconnected(),
            _ => return Ok(()),
        };
        let changed_provider = self.account_status.is_some_and(|status| {
            status.codex != view.status.codex || status.claude != view.status.claude
        });
        if self.account_status != Some(view.status) {
            self.account_status = Some(view.status);
            self.output.send(Event::OwnerAccounts(view.status))?;
        }
        if changed_provider {
            self.read_quota(false)?;
            if self.epoch.is_none() {
                return Ok(());
            }
        }
        for (request, progress, claude) in [
            (&mut self.codex_account, view.codex, false),
            (&mut self.claude_account, view.claude, true),
        ] {
            let Some(active) = request.as_mut() else { continue };
            let progress = progress.unwrap_or_else(|| AccountProgress::Status {
                message: "The account request is no longer current.".into(), pending: false,
            });
            if active.last.as_ref() == Some(&progress) {
                continue;
            }
            active.last = Some(progress.clone());
            let (event, done) = match progress {
                AccountProgress::Working => continue,
                AccountProgress::Browser { url } if trusted_login_url(&url) => (Event::LoginUrl(url), false),
                AccountProgress::Browser { .. } => (Event::LoginState {
                    message: "The owner did not provide a trusted sign-in link.".into(), pending: true,
                }, false),
                AccountProgress::Status { message, pending } => {
                    let event = if claude {
                        Event::ClaudeAccount { signed_in: None, pending, message }
                    } else {
                        Event::LoginState { message, pending }
                    };
                    (event, !pending)
                }
            };
            if done {
                *request = None;
            }
            self.output.send(event)?;
        }
        if view.status.codex_busy || view.status.claude_busy {
            self.next_account_read = Instant::now();
        }
        Ok(())
    }

    fn read_quota(&mut self, refresh: bool) -> io::Result<()> {
        if self.inspection.load(Ordering::Acquire) {
            return Ok(());
        }
        self.next_quota_read = Instant::now() + QUOTA_POLL;
        let response = self.request(|engine| Operation::OwnerQuota {
            engine, workspace: self.workspace.clone(), refresh,
        });
        match response {
            Ok(Reply::OwnerQuota { snapshot }) => {
                if refresh || self.quota.as_ref().and_then(|quota| quota.as_ref().ok()) != Some(&snapshot) {
                    self.quota = Some(Ok(snapshot.clone()));
                    self.output.send(Event::OwnerQuota(snapshot))?;
                }
            }
            Ok(Reply::EngineChanged) => self.disconnected()?,
            _ if refresh || self.quota.is_none() => {
                self.quota.get_or_insert(Err(()));
                self.output.send(Event::QuotaUnavailable)?;
            }
            _ => {}
        }
        Ok(())
    }

    fn auto_compaction(&self, update: Option<AutoCompactionUpdate>) -> io::Result<()> {
        let reply = self.request(|engine| Operation::OwnerAutoCompaction {
            engine, workspace: self.workspace.clone(), update,
        });
        let result = match reply {
            Ok(Reply::OwnerAutoCompaction { percent }) => Ok(percent),
            reply => Err(failure("access the automatic compaction setting", reply)),
        };
        self.output.send(Event::OwnerAutoCompaction(result))
    }

    fn select(&mut self, thread: Option<String>, ready: bool) -> io::Result<()> {
        self.dismiss_current()?;
        self.output.send(Event::OwnerTurnTarget(None))?;
        if let Some(previous) = &self.selection
            && thread.as_ref() != Some(&previous.thread)
            && self.compaction.is_none()
            && let Some(view) = previous.view.as_ref().filter(|view| view.running && !view.recovering)
            && let Some(turn_id) = &view.turn_id
        {
            self.background_turns.insert(previous.thread.clone(), turn_id.clone());
        }
        if let Some(thread) = &thread {
            self.background_turns.remove(thread);
        }
        self.selection_id += 1;
        self.requested_history = None;
        self.compaction = None;
        self.next_goal_read = Instant::now();
        self.selection = thread.map(|thread| Selection {
            thread,
            view: None,
            goal: None,
            submitted: false,
            ready,
            history_hash: None,
            next_history_read: Instant::now(),
        });
        Ok(())
    }

    fn dismiss_current(&self) -> io::Result<()> {
        if let Some(request) = self
            .selection
            .as_ref()
            .and_then(|selection| selection.view.as_ref())
            .and_then(|view| view.interaction.as_ref())
            .map(NativeInteraction::request_id)
        {
            self.output
                .send(Event::NativeInteractionResolved { request })?;
        }
        Ok(())
    }

    fn disconnected(&mut self) -> io::Result<()> {
        if self.epoch.take().is_some() {
            self.terminals.clear();
            if let Some((kind, _)) = self.git_job.take() {
                self.output.send(kind.event(Ok(Reply::Unavailable)))?;
            }
            self.dismiss_current()?;
            self.background_turns.clear();
            self.selection_id += 1;
            self.requested_history = None;
            self.compaction = None;
            self.quota = None;
            self.account_status = None;
            self.codex_account = None;
            self.claude_account = None;
            self.next_account_read = Instant::now();
            if let Some(selection) = &mut self.selection {
                selection.ready = false;
                selection.view = None;
                selection.goal = None;
                selection.submitted = false;
                selection.history_hash = None;
            }
            self.output.send(Event::OwnerDisconnected)?;
        }
        Ok(())
    }

    fn poll(&mut self) -> io::Result<()> {
        if self.epoch.is_none() {
            if let Ok((epoch, inspection)) = hello(&self.path, &self.workspace) {
                self.inspection.store(inspection, Ordering::Release);
                self.epoch = Some(epoch);
                self.legacy_sidebar = false;
                self.next_goal_read = Instant::now();
                self.next_catalog_read = Instant::now();
                if let Some(selection) = &mut self.selection {
                    selection.next_history_read = Instant::now();
                }
                self.connected()?;
                self.read_quota(false)?;
            }
            return Ok(());
        }
        self.poll_thread_change()?;
        if self.epoch.is_none() {
            return Ok(());
        }
        let Some(thread) = self
            .selection
            .as_ref()
            .filter(|selection| selection.ready)
            .map(|selection| selection.thread.clone())
        else {
            if hello(&self.path, &self.workspace).ok().map(|(epoch, _)| epoch).as_ref() != self.epoch.as_ref() {
                self.disconnected()?;
            } else if Instant::now() >= self.next_quota_read {
                self.read_quota(false)?;
            }
            return Ok(());
        };
        let reply = self.request(|engine| Operation::Inspect {
            engine,
            thread: thread.clone(),
            workspace: self.workspace.clone(),
        });
        match reply {
            Ok(Reply::NativeView { view }) => self.update_view(&thread, view)?,
            Ok(Reply::EngineChanged) | Err(_) => return self.disconnected(),
            _ => return Ok(()),
        }
        self.poll_compaction()?;
        if Instant::now() >= self.next_quota_read {
            self.read_quota(false)?;
        }
        if Instant::now() >= self.next_goal_read && !claude_store::is_thread(&thread) {
            self.next_goal_read = Instant::now() + GOAL_POLL;
            self.goal(GoalAction::Read { show: false })?;
        }
        Ok(())
    }

    fn update_view(&mut self, thread: &str, view: NativeView) -> io::Result<()> {
        let compacting = self.compaction.as_ref().is_some_and(|job| job.thread == thread);
        let Some(selection) = self.selection.as_mut() else {
            return Ok(());
        };
        let old = selection.view.replace(view);
        let view = selection.view.as_ref().expect("updated owner view");
        if let Some(model) = &view.local_ollama_model
            && old.as_ref().and_then(|prior| prior.local_ollama_model.as_ref()) != Some(model)
        {
            self.output.send(Event::LocalOllamaChoice {
                thread: thread.to_owned(), workspace: self.workspace.clone(), model: model.clone(),
            })?;
        }
        let vendor = NativeVendor::for_thread(thread);
        let claude = vendor == NativeVendor::Anthropic;
        let previous_turn = old
            .as_ref()
            .and_then(|previous| previous.turn_id.as_deref());
        let old_running = old.as_ref().is_some_and(|previous| previous.running);
        let was_recovering = old.as_ref().is_some_and(|previous| previous.recovering);
        if !self.inspection.load(Ordering::Acquire)
            && (view.running != old_running || view.recovering != was_recovering || view.turn_id.as_deref() != previous_turn)
        {
            let target = if view.running && !view.recovering {
                self.epoch.as_ref().zip(view.turn_id.as_ref()).map(|(engine, turn_id)| OwnerTurnTarget {
                    thread: thread.to_owned(), engine: engine.clone(), turn_id: turn_id.clone(),
                })
            } else {
                None
            };
            self.output.send(Event::OwnerTurnTarget(target))?;
        }
        let previous_limit = old.as_ref().and_then(|previous| previous.rate_limit);
        if view.recovering != was_recovering || view.rate_limit != previous_limit {
            let status = match (view.recovering, claude, view.rate_limit) {
                (true, true, _) => super::engine_claude::OWNER_RECOVERING,
                (true, false, _) => super::CODEX_RECONNECTING,
                (_, _, Some(NativeRateLimit::Retrying)) => NativeRateLimit::Retrying.notice(vendor),
                (_, _, Some(limit)) if !old_running && !selection.submitted => limit.notice(vendor),
                _ => "Idle",
            };
            self.output.send(Event::ProviderStatus {
                thread: thread.into(),
                status: status.into(),
            })?;
        }
        let turn_changed =
            view.running && !view.recovering && (!old_running || previous_turn != view.turn_id.as_deref());
        if turn_changed && !selection.submitted && !compacting {
            self.output.send(Event::TurnAccepted {
                thread: thread.into(),
            })?;
            if was_recovering || view.recovered {
                self.output.send(Event::TurnRecoveryNotice {
                    thread: thread.into(), status: "Reattached to the running Codex turn",
                })?;
            }
        }
        if !view.running && (old_running || selection.submitted) && !compacting {
            let status = match view.outcome.as_deref() {
                Some("completed") => "Ready",
                Some("stopped") => "Interrupted",
                Some("interrupted") => PROVIDER_INTERRUPTED,
                Some("failed") => view.rate_limit.map(|limit| limit.notice(vendor)).unwrap_or(if claude {
                    "Claude Code reported that the turn failed."
                } else {
                    "Codex reported that the turn failed."
                }),
                Some("unknown") if claude => super::engine_claude::OUTCOME_UNKNOWN,
                _ => "The Kraken backend couldn’t confirm the turn outcome.",
            };
            self.output.send(Event::TurnFinished {
                thread: thread.into(),
                status: status.into(),
                notice: view.settled_notice.as_ref().filter(|notice| {
                    previous_turn.map_or(selection.submitted, |turn| turn == notice.turn_id)
                        && old.as_ref().and_then(|prior| prior.settled_notice.as_ref()) != Some(*notice)
                }).map(|notice| notice.kind),
            })?;
        }
        if !view.running && !compacting && view.recovered
            && let Some(outcome) = view.outcome.as_deref()
            && old.as_ref().is_none_or(|prior| !prior.recovered || prior.outcome != view.outcome)
        {
            self.output.send(Event::TurnRecoveryNotice {
                thread: thread.into(),
                status: if claude {
                    super::engine_claude::recovery_notice(outcome)
                } else {
                    super::engine_codex_recovery::recovery_notice(outcome)
                },
            })?;
        }
        if old.as_ref().is_none_or(|previous| previous.turn_usage != view.turn_usage) {
            self.output.send(Event::TurnUsage { thread: thread.into(), usage: view.turn_usage })?;
        }
        selection.submitted = false;
        if turn_changed || (old_running && !view.running) {
            selection.next_history_read = Instant::now();
        }
        if turn_changed
            || old
                .as_ref()
                .is_none_or(|previous| previous.plan != view.plan)
        {
            self.output.send(Event::Plan {
                thread: thread.into(),
                text: view.plan.clone().unwrap_or_default(),
            })?;
        }
        if old
            .as_ref()
            .is_none_or(|previous| previous.queue != view.queue)
        {
            let items = view
                .queue
                .as_ref()
                .map(|queue| queue.items.clone())
                .unwrap_or_default();
            self.output.send(Event::Queue {
                thread: thread.into(),
                items,
            })?;
        }
        let prior = old
            .as_ref()
            .and_then(|previous| previous.interaction.as_ref());
        if prior != view.interaction.as_ref() {
            if let Some(prior) = prior {
                self.output.send(Event::NativeInteractionResolved {
                    request: prior.request_id(),
                })?;
            }
            if let Some(interaction) = &view.interaction && !self.inspection.load(Ordering::Acquire) {
                self.output
                    .send(interaction_event(thread, interaction.clone()))?;
            }
        }
        Ok(())
    }

    fn compact(&mut self, thread: String) -> io::Result<()> {
        if self.compaction.is_some() {
            return Ok(());
        }
        let request = claude_store::new_session_id()?;
        let reply = self.request(|engine| Operation::Compact {
            engine,
            request_id: request.clone(),
            thread: thread.clone(),
            workspace: self.workspace.clone(),
        });
        if matches!(reply, Ok(Reply::Pending) | Err(_)) {
            self.compaction = Some(CompactionJob { thread, request });
            return Ok(());
        }
        self.compaction_result(reply)
    }

    fn change_thread(&mut self, thread: String, change: ThreadChange) -> io::Result<()> {
        let Some(epoch) = self.epoch.clone() else {
            return self.output.send(Event::Finished("The Kraken backend is disconnected.".into()));
        };
        if self.thread_change.is_some() {
            return self.output.send(Event::Finished("Wait for the previous chat change to finish.".into()));
        }
        let request = claude_store::new_session_id()?;
        let reply = self.request(|engine| Operation::ChangeThread {
            engine,
            workspace: self.workspace.clone(),
            thread: thread.clone(),
            change: change.clone(),
            request_id: request.clone(),
        });
        self.thread_change = Some(ThreadChangeJob { thread, change, epoch, request, selection_id: self.selection_id });
        self.thread_change_result(reply)
    }

    fn poll_thread_change(&mut self) -> io::Result<()> {
        let Some(job) = &self.thread_change else { return Ok(()) };
        if self.epoch.as_ref() != Some(&job.epoch) {
            self.thread_change = None;
            return self.output.send(Event::Finished("The Kraken backend restarted before confirming the chat change.".into()));
        }
        let reply = self.request(|engine| Operation::Receipt { engine, request_id: job.request.clone() });
        self.thread_change_result(reply)
    }

    fn thread_change_result(&mut self, reply: io::Result<Reply>) -> io::Result<()> {
        match reply {
            Ok(Reply::Pending) => return Ok(()),
            Ok(Reply::EngineChanged) | Err(_) => return self.disconnected(),
            _ => {}
        }
        let job = self.thread_change.take().expect("submitted chat change");
        match reply {
            Ok(Reply::Accepted) if !matches!(job.change, ThreadChange::Fork | ThreadChange::ForkBefore(_)) => {
                let detached = job.change.removes_from_inbox() && self.selected_thread() == Some(job.thread.as_str());
                if detached {
                    self.select(None, false)?;
                }
                self.output.send(Event::ThreadChanged { detached, status: job.change.status() })
            }
            Ok(Reply::Created { thread }) if job.change == ThreadChange::Fork => {
                if job.selection_id == self.selection_id {
                    self.output.send(Event::OwnerThreadForked(thread))
                } else {
                    self.output.send(Event::Finished(job.change.status().into()))
                }
            }
            Ok(Reply::Created { thread }) if matches!(job.change, ThreadChange::ForkBefore(_)) => {
                if let ThreadChange::ForkBefore(turn) = job.change
                    && job.selection_id == self.selection_id
                {
                    self.output.send(Event::ThreadForkedBefore { source: job.thread, turn, thread })
                } else {
                    self.output.send(Event::Finished("Thread forked".into()))
                }
            }
            Ok(Reply::ThreadChangeRejected { message }) => self.output.send(Event::Finished(message)),
            _ => self.output.send(Event::Finished(failure("change the chat", reply))),
        }
    }

    fn read_sidebar(&mut self) -> io::Result<()> {
        self.next_catalog_read = Instant::now() + CATALOG_POLL;
        let workspace = &self.workspace;
        if !self.legacy_sidebar {
            match self.request(|engine| Operation::OwnerSidebar { engine, workspace: workspace.clone() }) {
                Ok(Reply::OwnerSidebar { revision, mut running }) => {
                    self.notify_background_turns(&running)?;
                    if self.epoch.is_none() {
                        return Ok(());
                    }
                    if let Some(selection) = &self.selection
                        && self.compaction.is_none()
                        && (selection.submitted || selection.view.as_ref().is_some_and(|view| view.running))
                        && !running.contains(&selection.thread)
                    {
                        running.push(selection.thread.clone());
                    }
                    self.output.send(Event::OwnerRunningChats(running))?;
                    return self.update_catalog_revision(revision);
                }
                Ok(Reply::InvalidRequest) => self.legacy_sidebar = true,
                Ok(Reply::EngineChanged) => return self.disconnected(),
                _ => return Ok(()),
            }
        }
        if let Ok(Reply::CatalogRevision { revision }) = self.request(|engine| {
            Operation::CatalogRevision { engine, workspace: workspace.clone() }
        }) {
            self.update_catalog_revision(revision)?;
        }
        Ok(())
    }

    fn notify_background_turns(&mut self, running: &[String]) -> io::Result<()> {
        let settled: Vec<_> = self.background_turns.keys().filter(|thread| !running.contains(thread))
            .take(4).cloned().collect();
        for thread in settled {
            let reply = self.request(|engine| Operation::Inspect {
                engine, thread: thread.clone(), workspace: self.workspace.clone(),
            });
            match reply {
                Ok(Reply::NativeView { view }) if view.running => {}
                Ok(Reply::NativeView { view }) => {
                    if let Some(turn_id) = self.background_turns.remove(&thread)
                        && let Some(notice) = view.settled_notice.filter(|notice| notice.turn_id == turn_id)
                    {
                        self.output.send(Event::BackgroundTurnNotice { thread, notice: notice.kind })?;
                    }
                }
                Ok(Reply::EngineChanged) => return self.disconnected(),
                Err(_) => {}
                _ => { self.background_turns.remove(&thread); }
            }
        }
        Ok(())
    }

    fn update_catalog_revision(&mut self, revision: u64) -> io::Result<()> {
        if std::mem::replace(&mut self.catalog_revision, revision) != revision {
            self.output.send(Event::OwnerCatalogChanged)?;
        }
        Ok(())
    }

    fn poll_compaction(&mut self) -> io::Result<()> {
        let Some(job) = &self.compaction else { return Ok(()) };
        match self.request(|engine| Operation::Receipt { engine, request_id: job.request.clone() }) {
            Ok(Reply::Pending) => Ok(()),
            Ok(Reply::EngineChanged) | Err(_) => self.disconnected(),
            reply => {
                self.compaction = None;
                self.compaction_result(reply)
            }
        }
    }

    fn compaction_result(&mut self, reply: io::Result<Reply>) -> io::Result<()> {
        let completed = matches!(reply, Ok(Reply::Accepted));
        if let Some(selection) = &mut self.selection {
            selection.next_history_read = Instant::now();
            // The receipt may settle between Inspect and Receipt in the same poll.
            // A later idle Inspect must not report the compaction as an ordinary turn.
            if completed && let Some(view) = &mut selection.view {
                view.running = false;
                view.turn_id = None;
            }
        }
        let status = if completed {
            "Chat context compacted".into()
        } else {
            failure("compact chat context", reply)
        };
        self.output.send(Event::Finished(status))
    }

    fn start_history(&mut self) -> io::Result<()> {
        let Some(epoch) = self.epoch.clone() else {
            return Ok(());
        };
        if self.history_job.is_some() {
            return Ok(());
        }
        let query = self.requested_history.take().or_else(|| {
            let selection = self.selection.as_mut()?;
            if Instant::now() < selection.next_history_read {
                return None;
            }
            let interval = if selection.view.as_ref().is_some_and(|view| view.running) {
                HISTORY_POLL
            } else {
                IDLE_HISTORY_POLL
            };
            selection.next_history_read = Instant::now() + interval;
            Some(HistoryQuery {
                selection_id: self.selection_id,
                thread: selection.thread.clone(),
                cursor: None,
                older: false,
            })
        });
        let Some(query) = query else { return Ok(()) };
        let operation = Operation::History {
            engine: epoch,
            workspace: self.workspace.clone(),
            thread: query.thread.clone(),
            cursor: query.cursor.clone(),
        };
        let path = self.path.clone();
        let (send, result) = mpsc::channel();
        match thread::Builder::new()
            .name("kraken-owner-history".into())
            .spawn(move || {
                let _ = send.send(call(&path, operation));
            }) {
            Ok(_) => self.history_job = Some(HistoryJob { query, result }),
            Err(_) => self.output.send(Event::Finished(
                "Could not request the owner's transcript.".into(),
            ))?,
        }
        Ok(())
    }

    fn finish_history(&mut self) -> io::Result<()> {
        let Some(job) = self.history_job.as_ref() else {
            return Ok(());
        };
        let reply = match job.result.try_recv() {
            Ok(reply) => reply,
            Err(mpsc::TryRecvError::Empty) => return Ok(()),
            Err(mpsc::TryRecvError::Disconnected) => {
                Err(io::Error::other("The owner history reader stopped."))
            }
        };
        let query = self
            .history_job
            .take()
            .expect("completed history job")
            .query;
        if query.selection_id != self.selection_id {
            return Ok(());
        }
        let Some(selection) = &mut self.selection else {
            return Ok(());
        };
        let page = match reply {
            Ok(Reply::History { page }) => page,
            Ok(Reply::EngineChanged) => return self.disconnected(),
            reply if query.older || !selection.ready => {
                selection.next_history_read = Instant::now() + GOAL_POLL;
                return self.output.send(Event::Finished(failure("load chat history", reply)));
            }
            _ => return Ok(()),
        };
        if query.older {
            return self.output.send(Event::History {
                thread: query.thread,
                page: Transcript::from_history_entries(page.entries),
                next: page.next,
                older: true,
            });
        }
        let mut hash = DefaultHasher::new();
        page.hash(&mut hash);
        let key = hash.finish();
        if selection.history_hash == Some(key) {
            return Ok(());
        }
        let initial = !selection.ready;
        selection.ready = true;
        selection.history_hash = Some(key);
        let page_text = Transcript::from_history_entries(page.entries);
        if initial {
            let model = match self.request(|engine| Operation::Inspect {
                engine, thread: query.thread.clone(), workspace: self.workspace.clone(),
            }) {
                Ok(Reply::NativeView { view }) => view.local_ollama_model,
                Ok(Reply::EngineChanged) | Err(_) => return self.disconnected(),
                _ => None,
            };
            self.output.send(Event::Attached(query.thread.clone()))?;
            if let Some(model) = model {
                self.output.send(Event::LocalOllamaChoice {
                    thread: query.thread.clone(), workspace: self.workspace.clone(), model,
                })?;
            }
            self.output.send(Event::History {
                thread: query.thread,
                page: page_text,
                next: page.next,
                older: false,
            })?;
            self.poll()?;
        } else {
            self.output.send(Event::OwnerHistory {
                thread: query.thread,
                page: page_text,
                next: page.next,
            })?;
        }
        Ok(())
    }

    fn models(&self) -> io::Result<()> {
        let mut choices = Vec::new();
        for vendor in [NativeVendor::OpenAI, NativeVendor::Anthropic] {
            if let Ok(Reply::Models { models, .. }) =
                self.request(|engine| Operation::ModelsForProvider {
                    engine,
                    workspace: self.workspace.clone(),
                    vendor,
                })
            {
                choices.extend(models.into_iter().map(|model| {
                    let (id, name) = match vendor {
                        NativeVendor::Anthropic => (
                            format!("{}{}", engine_claude::MODEL_PREFIX, model.id),
                            format!("Claude · {}", model.label),
                        ),
                        NativeVendor::OpenAI => (model.id, model.label),
                    };
                    ModelChoice {
                        id,
                        name,
                        efforts: model.efforts,
                        service_tiers: model.service_tiers,
                    }
                }));
            }
        }
        let local_catalog = self.request(|engine| Operation::LocalOllamaModels { engine, workspace: self.workspace.clone() });
        let local_catalog_received = matches!(&local_catalog, Ok(Reply::LocalOllamaCatalog { .. }));
        let mut hosted = None;
        if let Ok(Reply::LocalOllamaCatalog { models, hosted: provider }) = local_catalog {
            hosted = provider;
            choices.extend(models.into_iter()
                .filter(|model| is_local_ollama_model(&model.id))
                .map(|model| ModelChoice {
                    id: model.id, name: model.label, efforts: model.efforts, service_tiers: model.service_tiers,
                }));
        }
        self.output.send(Event::HostedCodexProvider(hosted))?;
        if choices.is_empty() && !local_catalog_received {
            self.output.send(Event::ModelsUnavailable)
        } else {
            self.output.send(Event::Models(choices))
        }
    }

    fn send_prompt(&mut self, prompt: Prompt, options: TurnOptions) -> io::Result<()> {
        let local_model = options.model.as_ref().filter(|model| is_local_ollama_model(model));
        let vendor = if options
            .model
            .as_deref()
            .is_some_and(engine_claude::is_model)
        {
            NativeVendor::Anthropic
        } else {
            NativeVendor::OpenAI
        };
        let thread = if let Some(thread) = self.selected_thread() {
            thread.to_owned()
        } else {
            let id = claude_store::new_session_id()?;
            let reply = self.request(|engine| {
                let workspace = self.workspace.clone();
                match local_model {
                    Some(model) => Operation::CreateLocalOllama { engine, request_id: id.clone(), workspace, model: model.clone() },
                    None => Operation::Create { engine, request_id: id.clone(), workspace, vendor },
                }
            });
            let reply = self.confirm(&id, reply);
            let Ok(Reply::Created { thread }) = reply else {
                if local_model.is_some() && matches!(reply, Ok(Reply::WrongProvider | Reply::InvalidRequest | Reply::Unavailable)) {
                    return self.output.send(Event::Finished(engine_ollama::UNAVAILABLE.into()));
                }
                return self.output.send(Event::Finished(failure("create the chat", reply)));
            };
            self.select(Some(thread.clone()), true)?;
            self.output.send(Event::Attached(thread.clone()))?;
            thread
        };
        let local = local_model.is_some() || self.selection.as_ref().and_then(|selection| selection.view.as_ref())
            .is_some_and(|view| view.local_ollama_model.is_some());
        let id = claude_store::new_session_id()?;
        let reply = self.request(|engine| self.with_safety(Operation::SubmitPrompt {
            engine,
            submission: Submission {
                request_id: id.clone(),
                workspace: self.workspace.clone(),
                thread: thread.clone(),
                text: prompt.text,
                model: options.model,
                effort: options.effort,
                service_tier: options.service_tier,
            },
            attachments: prompt.attachments,
        }));
        let reply = self.confirm(&id, reply);
        if !matches!(reply, Ok(Reply::Accepted)) {
            let message = if local && matches!(reply, Ok(Reply::WrongProvider | Reply::Unavailable)) {
                engine_ollama::UNAVAILABLE.into()
            } else {
                failure("send the message", reply)
            };
            return self.output.send(Event::TurnStartFailed {
                thread,
                message,
            });
        }
        if let Some(selection) = &mut self.selection {
            selection.submitted = true;
            selection.next_history_read = Instant::now();
        }
        self.output.send(Event::TurnAccepted { thread })?;
        self.poll()
    }

    fn continue_with_provider(
        &mut self, review: crate::handoff::ReviewedContext, prompt: Prompt, options: TurnOptions,
    ) -> io::Result<()> {
        let local = review.targets_local_ollama();
        let hosted_switch = review.switches_hosted_providers();
        if self.selected_thread() != Some(review.source.as_str())
            || review.workspace != self.workspace || (review.hosted.is_none() && !local && !hosted_switch)
            || options.model.as_ref() != Some(&review.model)
        {
            return self.output.send(Event::Finished(engine_provider_continuation::REFUSED.into()));
        }
        let id = claude_store::new_session_id()?;
        let reply = self.request(|engine| self.with_safety(
            if local {
                Operation::ContinueWithLocalOllama {
                    engine, request_id: id.clone(), review, text: prompt.text, attachments: prompt.attachments,
                }
            } else if hosted_switch {
                Operation::ContinueWithHostedProvider {
                    engine, request_id: id.clone(), review, text: prompt.text, attachments: prompt.attachments,
                    effort: options.effort, service_tier: options.service_tier,
                }
            } else {
                Operation::ContinueLocalWithHosted {
                    engine, request_id: id.clone(), review, text: prompt.text, attachments: prompt.attachments,
                    effort: options.effort, service_tier: options.service_tier,
                }
            }
        ));
        let reply = self.confirm_for(&id, reply,
            engine_provider_continuation::PREFLIGHT_TIMEOUT + RESPONSE_TIMEOUT + Duration::from_secs(4));
        let Ok(Reply::Created { thread }) = reply else {
            let message = match reply {
                Ok(Reply::Busy) if hosted_switch =>
                    "The workspace owner is busy. Your draft is still here.".into(),
                Ok(Reply::InvalidRequest) if hosted_switch =>
                    "The workspace owner rejected the model switch. Make sure it is running an updated Kraken. Your draft is still here.".into(),
                Ok(Reply::InvalidRequest | Reply::WrongProvider | Reply::WrongWorkspace | Reply::Unavailable | Reply::Busy) =>
                    engine_provider_continuation::REFUSED.into(),
                reply => failure("switch models", reply),
            };
            return self.output.send(Event::Finished(message));
        };
        self.select(Some(thread.clone()), true)?;
        if let Some(selection) = &mut self.selection {
            selection.submitted = true;
            selection.next_history_read = Instant::now();
        }
        self.output.send(Event::Attached(thread.clone()))?;
        self.output.send(Event::TurnAccepted { thread })?;
        self.poll()
    }

    fn with_safety(&self, command: Operation) -> Operation {
        match self.safety {
            Some(safety) => Operation::WithChatSafety { safety, command: Box::new(command) },
            None => command,
        }
    }

    fn confirm(&self, id: &str, reply: io::Result<Reply>) -> io::Result<Reply> {
        self.confirm_for(id, reply, Duration::from_secs(4))
    }

    fn confirm_for(&self, id: &str, mut reply: io::Result<Reply>, timeout: Duration) -> io::Result<Reply> {
        let deadline = Instant::now() + timeout;
        let mut first_error = None;
        while matches!(reply, Ok(Reply::Pending) | Err(_)) && Instant::now() < deadline {
            if let Err(error) = &reply
                && first_error.is_none()
            {
                first_error = Some(clean(&error.to_string(), 400));
            }
            thread::sleep(Duration::from_millis(50));
            reply = self.request(|engine| Operation::Receipt {
                engine,
                request_id: id.to_owned(),
            });
        }
        let context = crate::communication_log::Context::new("receipt", Some(id));
        match &reply {
            Ok(Reply::Pending) => context.record("owner_client", "confirm", "receipt_pending"),
            Ok(Reply::UnknownRequest) => context.record("owner_client", "confirm", "unknown_request"),
            Ok(Reply::EngineChanged) => context.record("owner_client", "confirm", "owner_changed"),
            Err(error) => context.error("owner_client", "confirm", error),
            Ok(_) if first_error.is_some() => context.record("owner_client", "confirm", "receipt_recovered"),
            _ => {}
        }
        match (reply, first_error) {
            (Err(error), first_error) => {
                let error_message = clean(&error.to_string(), 400);
                let detail = match first_error {
                    Some(first) if first != error_message => format!("{first} Receipt check: {error_message}"),
                    _ => error_message,
                };
                Err(io::Error::new(error.kind(), format!("{UNCONFIRMED} {detail}")))
            }
            (Ok(reply @ (Reply::Pending | Reply::UnknownRequest)), Some(error)) => {
                let reason = uncertain_receipt(&reply);
                Err(io::Error::other(format!("{reason} {UNCONFIRMED} {error}")))
            }
            (reply, _) => reply,
        }
    }

    fn followup(
        &mut self,
        thread: String,
        prompt: Prompt,
        mode: Followup,
        id: String,
    ) -> io::Result<()> {
        let Some(turn_id) = self.turn_id() else {
            self.output.send(Event::Finished(
                "Kraken couldn’t find an active turn for this follow-up. Your draft is in the composer.".into(),
            ))?;
            return self.poll();
        };
        let reply = self.request(|engine| self.with_safety(Operation::Followup {
            engine,
            request_id: id.clone(),
            workspace: self.workspace.clone(),
            thread: thread.clone(),
            turn_id,
            text: prompt.text,
            attachments: prompt.attachments,
            mode,
        }));
        let reply = self.confirm(&id, reply);
        if matches!(reply, Ok(Reply::Accepted)) {
            self.output.send(Event::FollowupAccepted { thread, mode })?;
        } else {
            let action = match mode {
                Followup::Queue => "queue the message",
                Followup::Steer => "steer the turn",
            };
            self.output.send(Event::Finished(failure(action, reply)))?;
        }
        self.poll()
    }

    fn turn_id(&self) -> Option<String> {
        self.selection.as_ref()?.view.as_ref()?.turn_id.clone()
    }

    fn change_queue(&mut self, thread: String, item: String, change: QueueChange) -> io::Result<()> {
        let id = claude_store::new_session_id()?;
        let reply = self.request(|engine| {
            let command = Operation::ChangeQueue {
                engine,
                request_id: id.clone(),
                thread: thread.clone(),
                workspace: self.workspace.clone(),
                item,
                change,
            };
            if matches!(change, QueueChange::Run) { self.with_safety(command) } else { command }
        });
        let reply = self.confirm(&id, reply);
        if matches!(reply, Ok(Reply::EngineChanged)) {
            return self.disconnected();
        }
        let action = match change {
            QueueChange::Run => "start the queued message",
            QueueChange::Remove => "remove the queued message",
        };
        let status = match (reply, change) {
            (Ok(Reply::Accepted), QueueChange::Run) => {
                if let Some(selection) = &mut self.selection {
                    selection.next_history_read = Instant::now();
                }
                "Queued message started".into()
            }
            (Ok(Reply::Accepted), QueueChange::Remove) => "Queued message removed".into(),
            (Ok(Reply::InvalidRequest), _) => "Couldn’t use that queued message. Check the queue and any attachments.".into(),
            (reply, _) => failure(action, reply),
        };
        self.output.send(Event::QueueActionFinished { thread, status })?;
        self.poll()
    }

    fn interrupt(&mut self) -> io::Result<()> {
        let Some((thread, turn_id)) = self.selected_thread().zip(self.turn_id()) else {
            return Ok(());
        };
        let thread = thread.to_owned();
        let id = claude_store::new_session_id()?;
        let reply = self.request(|engine| Operation::Stop {
            engine,
            request_id: id.clone(),
            workspace: self.workspace.clone(),
            thread,
            turn_id,
        });
        let reply = self.confirm(&id, reply);
        if matches!(reply, Ok(Reply::Accepted)) {
            self.poll()
        } else {
            self.output.send(Event::Finished(failure("stop the turn", reply)))
        }
    }

    fn resolve(&mut self, request: u64, decision: NativeDecision) -> io::Result<()> {
        let Some(selection) = &self.selection else {
            return Ok(());
        };
        let interaction = selection
            .view
            .as_ref()
            .and_then(|view| view.interaction.as_ref());
        if interaction.map(NativeInteraction::request_id) != Some(request) {
            return self.output.send(Event::Finished(
                "That approval is no longer pending.".into(),
            ));
        }
        let reply = self.request(|engine| Operation::Resolve {
            engine,
            request,
            workspace: self.workspace.clone(),
            thread: selection.thread.clone(),
            decision,
        });
        if matches!(reply, Ok(Reply::Accepted)) {
            self.poll()
        } else {
            self.output.send(Event::Finished(failure("submit the approval response", reply)))?;
            if let Some(interaction) = interaction.cloned() {
                self.output
                    .send(interaction_event(&selection.thread, interaction))?;
            }
            Ok(())
        }
    }

    fn launch_goal(&mut self, launch: GoalLaunch) -> io::Result<()> {
        if launch.workspace == self.workspace && launch.thread.is_none() && self.selection.is_none() {
            return self.launch_new_goal(launch);
        }
        let Some(thread) = launch.thread.filter(|thread| {
            self.selected_thread() == Some(thread) && !claude_store::is_thread(thread)
                && launch.workspace == self.workspace
        }) else {
            return self.output.send(Event::GoalLaunchFailed(
                "Open an idle Codex chat in this workspace to start a goal.".into(),
            ));
        };
        self.start_goal_in_thread(thread, launch.objective, launch.budget)
    }

    fn start_goal_in_thread(&mut self, thread: String, objective: String, budget: Option<i64>) -> io::Result<()> {
        let reply = self.request(|engine| Operation::Goal {
            engine,
            workspace: self.workspace.clone(),
            thread: thread.clone(),
            change: Some(NativeGoalChange::Start { objective, budget }),
        });
        match reply {
            Ok(Reply::Goal { goal: Some(goal) }) => self.goal_launched(thread, goal),
            reply => self.goal_launch_failed(reply),
        }
    }

    fn launch_new_goal(&mut self, launch: GoalLaunch) -> io::Result<()> {
        if launch.options.model.as_deref().is_some_and(engine_claude::is_model) {
            return self.output.send(Event::GoalLaunchFailed(
                "Choose a Codex model to start a goal.".into(),
            ));
        }
        let id = claude_store::new_session_id()?;
        if let Some(model) = launch.options.model.as_ref().filter(|id| is_local_ollama_model(id)).cloned() {
            let reply = self.request(|engine| Operation::CreateLocalOllama {
                engine, request_id: id.clone(), workspace: self.workspace.clone(), model,
            });
            let reply = self.confirm(&id, reply);
            let Ok(Reply::Created { thread }) = reply else {
                return self.goal_launch_failed(reply);
            };
            self.select(Some(thread.clone()), true)?;
            self.output.send(Event::Attached(thread.clone()))?;
            return self.start_goal_in_thread(thread, launch.objective, launch.budget);
        }
        let reply = self.request(|engine| Operation::CreateGoalChat {
            engine,
            request_id: id.clone(),
            workspace: launch.workspace,
            objective: launch.objective,
            budget: launch.budget,
            model: launch.options.model,
        });
        match self.confirm_for(&id, reply, engine_native_goal::NATIVE_GOAL_TIMEOUT + Duration::from_secs(1)) {
            Ok(Reply::GoalChatCreated { thread, goal }) => {
                self.select(Some(thread.clone()), true)?;
                self.output.send(Event::Attached(thread.clone()))?;
                self.goal_launched(thread, goal)
            }
            reply => self.goal_launch_failed(reply),
        }
    }

    fn goal_launched(&mut self, thread: String, goal: NativeGoal) -> io::Result<()> {
        self.selection.as_mut().expect("selected owner chat").goal = Some(goal.clone());
        self.output.send(Event::GoalLaunched {
            thread,
            goal: Goal {
                objective: goal.objective, status: goal.status,
                tokens: goal.tokens, budget: goal.budget,
            },
        })
    }

    fn goal_launch_failed(&mut self, reply: io::Result<Reply>) -> io::Result<()> {
        match reply {
            Ok(Reply::Busy) => self.output.send(Event::GoalLaunchFailed(
                "Start in an idle chat without a goal, or pause an active goal to free a slot.".into(),
            )),
            Ok(Reply::EngineChanged) => {
                self.disconnected()?;
                self.output.send(Event::GoalLaunchFailed("The workspace owner restarted. Try again after it reconnects.".into()))
            }
            reply => self.output.send(Event::GoalLaunchFailed(failure("start the goal", reply))),
        }
    }

    fn goal(&mut self, change: GoalAction) -> io::Result<()> {
        let Some(selection) = self.selection.as_ref() else {
            return Ok(());
        };
        let thread = selection.thread.clone();
        let show = matches!(change, GoalAction::Read { show: true });
        if claude_store::is_thread(&thread) {
            return self.output.send(Event::Goal {
                thread,
                goal: None,
                show,
            });
        }
        let mutation = matches!(change, GoalAction::Pause | GoalAction::Resume);
        let action = match change {
            GoalAction::Pause => "pause the goal",
            GoalAction::Resume => "resume the goal",
            _ => "read the goal",
        };
        let change = if mutation {
            let Some(revision) = selection
                .goal
                .as_ref()
                .and_then(|goal| goal.revision.clone())
            else {
                return self.output.send(Event::Finished(
                    "The owner has not confirmed this goal.".into(),
                ));
            };
            Some(if matches!(change, GoalAction::Resume) {
                NativeGoalChange::Resume { revision }
            } else {
                NativeGoalChange::Pause { revision }
            })
        } else {
            None
        };
        let reply = self.request(|engine| Operation::Goal {
            engine,
            workspace: self.workspace.clone(),
            thread: thread.clone(),
            change,
        });
        let Ok(Reply::Goal { goal }) = reply else {
            return if mutation || show {
                self.output.send(Event::Finished(failure(action, reply)))
            } else {
                Ok(())
            };
        };
        let selection = self.selection.as_mut().expect("selected owner chat");
        if !show && !mutation && selection.goal == goal {
            return Ok(());
        }
        selection.goal = goal.clone();
        self.output.send(Event::Goal {
            thread,
            show: show || mutation,
            goal: goal.map(|goal| Goal {
                objective: goal.objective,
                status: goal.status,
                tokens: goal.tokens,
                budget: goal.budget,
            }),
        })
    }
}

fn hello(path: &Path, workspace: &Path) -> io::Result<(String, bool)> {
    match call(
        path,
        Operation::OwnerHello {
            workspace: workspace.to_owned(),
        },
    )? {
        Reply::Hello { engine } => Ok((engine, false)),
        Reply::InspectionOwner { engine } => Ok((engine, true)),
        Reply::WrongWorkspace => Err(io::Error::other(
            "The owner socket belongs to another workspace.",
        )),
        _ => Err(io::Error::other("This socket is not a workspace owner.")),
    }
}

const UNCONFIRMED: &str = "Kraken couldn’t confirm whether the backend accepted the request. Check the chat before retrying.";

fn uncertain_receipt(reply: &Reply) -> &'static str {
    match reply {
        Reply::EngineChanged => "The Kraken backend restarted.",
        Reply::UnknownRequest => "The Kraken backend has no receipt for the request.",
        Reply::Pending => "The Kraken backend still reports the request as pending.",
        _ => unreachable!("only uncertain receipts have an uncertainty reason"),
    }
}

fn failure(action: &str, reply: io::Result<Reply>) -> String {
    let reason = match reply {
        Ok(Reply::RequestFailed { message } | Reply::TransferFailed { message }) => clean(&message, 1200),
        Ok(Reply::InspectionOnly) => "This Kraken backend requires inspection or a reviewed Git change.".into(),
        Ok(Reply::WrongWorkspace) => "The chat or request is outside the Kraken backend’s workspace.".into(),
        Ok(reply @ (Reply::EngineChanged | Reply::UnknownRequest | Reply::Pending)) => {
            format!("{} {UNCONFIRMED}", uncertain_receipt(&reply))
        }
        Ok(Reply::Busy) => "The chat changed or the Kraken backend is busy. Try again.".into(),
        Ok(Reply::ChatControlDenied) => "Update Kraken on the device running this chat, then retry.".into(),
        Ok(Reply::InvalidRequest) => "The Kraken backend rejected the request as invalid.".into(),
        Ok(Reply::WrongProvider) => "The chat uses a different provider.".into(),
        Ok(Reply::Unavailable) => "The Kraken backend says this operation is unavailable.".into(),
        Ok(Reply::SkillReviewExpired) => "The skill review expired. Review the skills again.".into(),
        Ok(_) => "The Kraken backend returned an unexpected reply.".into(),
        Err(error) => clean(&error.to_string(), 1200),
    };
    format!("Couldn’t {action}. {reason}")
}

fn interaction_event(thread: &str, interaction: NativeInteraction) -> Event {
    match interaction {
        NativeInteraction::Command {
            request,
            details,
            command,
            choices,
        } => {
            let background = format!("Background thread: {thread}");
            let details = details
                .lines()
                .filter(|line| *line != background)
                .collect::<Vec<_>>()
                .join("\n");
            Event::Approval {
                request,
                details,
                command,
                choices,
            }
        }
        NativeInteraction::Permissions {
            request,
            details,
            filesystem,
            network,
            can_allow_for_session,
        } => Event::Permissions {
            request,
            details,
            filesystem,
            network,
            can_allow_for_session,
        },
        NativeInteraction::ProjectChat {
            request,
            details,
            prompt_start,
            can_allow_for_turn,
        } => Event::ProjectChatApproval {
            request,
            details,
            prompt_start,
            can_allow_for_turn,
        },
        NativeInteraction::McpElicitation { request, prompt } => Event::McpElicitation {
            request, thread: thread.into(), prompt,
        },
        NativeInteraction::Questions { request, questions } => Event::Questions {
            request,
            questions: questions
                .into_iter()
                .map(|question| Question {
                    id: question.id,
                    title: question.header,
                    text: question.question,
                    options: question
                        .options
                        .into_iter()
                        .map(|option| (option.label, option.description))
                        .collect(),
                    other: question.other,
                    secret: question.secret,
                })
                .collect(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_dispatches_the_displayed_turn_while_the_owner_view_is_blocked() -> io::Result<()> {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        use std::os::unix::net::UnixListener;

        let workspace = Path::new("/tmp").canonicalize()?.join(claude_store::new_session_id()?);
        std::fs::DirBuilder::new().mode(0o700).create(&workspace)?;
        let path = workspace.join("owner.sock");
        let listener = UnixListener::bind(&path)?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        let (seen, waiting) = mpsc::channel();
        let peer = thread::spawn(move || {
            let (mut inspect, _) = listener.accept().unwrap();
            let mut line = String::new();
            io::BufRead::read_line(&mut io::BufReader::new(&inspect), &mut line).unwrap();
            let packet: crate::desktop_bridge::Request = serde_json::from_str(&line).unwrap();
            assert!(matches!(packet.operation, Operation::Inspect { .. }));
            seen.send(()).unwrap();
            let (mut stop, _) = listener.accept().unwrap();
            line.clear();
            io::BufRead::read_line(&mut io::BufReader::new(&stop), &mut line).unwrap();
            let packet: crate::desktop_bridge::Request = serde_json::from_str(&line).unwrap();
            assert!(matches!(packet.operation, Operation::FromFrontend { command, .. }
                if matches!(command.as_ref(), Operation::Stop { engine, thread, turn_id, .. }
                    if engine == "fixture-owner" && thread == "fixture-chat" && turn_id == "displayed-turn")));
            io::Write::write_all(&mut stop, b"{\"type\":\"busy\"}\n").unwrap();
            io::Write::write_all(&mut inspect,
                b"{\"type\":\"native_view\",\"view\":{\"running\":true,\"turn_id\":\"successor-turn\",\"interaction\":null}}\n"
            ).unwrap();
        });
        let read_path = path.clone();
        let read_workspace = workspace.clone();
        let poll = thread::spawn(move || call(&read_path, Operation::Inspect {
            engine: "fixture-owner".into(), thread: "fixture-chat".into(), workspace: read_workspace,
        }).unwrap());
        waiting.recv_timeout(Duration::from_secs(2)).unwrap();
        let (output, events) = mpsc::sync_channel(1);
        let endpoint = OwnerStopEndpoint {
            path, output: Delivery { output, wake: Arc::new(Mutex::new(None)) },
            pending: Arc::new(AtomicBool::new(false)),
        };
        endpoint.stop(workspace.clone(), OwnerTurnTarget {
            thread: "fixture-chat".into(), engine: "fixture-owner".into(), turn_id: "displayed-turn".into(),
        }).unwrap();
        assert!(matches!(events.recv_timeout(Duration::from_secs(4)).unwrap(),
            Event::Finished(message) if message.contains("turn changed")));
        assert!(matches!(poll.join().unwrap(), Reply::NativeView { view }
            if view.turn_id.as_deref() == Some("successor-turn")));
        peer.join().unwrap();
        std::fs::remove_dir_all(workspace)
    }

    #[test]
    fn owner_failure_shows_the_action_and_preserves_the_reason() {
        let cases = [
            (Err(io::Error::new(io::ErrorKind::ConnectionRefused, "Connection refused")), "Connection refused"),
            (Ok(Reply::Unavailable), "The Kraken backend says this operation is unavailable."),
            (Ok(Reply::UnknownRequest), "has no receipt for the request"),
            (Ok(Reply::Accepted), "returned an unexpected reply"),
            (Ok(Reply::RequestFailed { message: "Codex rejected this model.".into() }), "Codex rejected this model."),
        ];
        for (reply, reason) in cases {
            let message = failure("send the message", reply);
            assert!(message.starts_with("Couldn’t send the message."), "{message}");
            assert!(message.contains(reason), "{message}");
        }
        let message = failure("stop the turn", Ok(Reply::Pending));
        assert!(message.contains("pending") && message.contains("Check the chat before retrying."), "{message}");
    }

    #[test]
    fn workspace_owner_accepts_reviewed_local_and_claude_destinations() {
        let action = |model: &str| Action::ContinueWithModel {
            review: crate::handoff::ReviewedContext {
                source: "saved-chat".into(), workspace: PathBuf::from("/workspace"),
                model: model.into(), text: "Reviewed context".into(), hosted: None,
            },
            prompt: "Continue".into(),
            options: TurnOptions { model: Some(model.into()), ..TurnOptions::default() },
        };
        assert!(supports(&action("ollama/test:latest")));
        assert!(supports(&action("claude/default")));
        assert!(!supports(&action("fixture-model")));
    }
}
