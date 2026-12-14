pub(super) mod wakeup_tool;

use kraken::{claude_store, desktop_bridge::DesktopBridge};
use kraken::engine::{Action, Engine, Event, NativeSendError, NativeView};
use kraken::projects::ProjectBook;
use kraken::schedules::management::{Command, Denial, PendingWakeup, Reply, Request};
use kraken::schedules::{self, RunKey, RunPhase, RunUpdate, ScheduleBook, ScheduleProvider, WAKEUP_PROVIDER, Wakeup};
use serde::Deserialize;
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::fs::OpenOptions;
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

const POLL: Duration = Duration::from_millis(100);
const RETRY: Duration = Duration::from_secs(10);
const MANAGEMENT_TIMEOUT: Duration = Duration::from_secs(2);

struct Control {
    request: Request,
    reply: mpsc::Sender<ControlResult>,
}

enum ControlResult {
    Immediate(Reply),
    WakeupDetails(Wakeup),
    Submitted(mpsc::Receiver<Result<(), NativeSendError>>, Reply),
    Inspecting(mpsc::Receiver<Result<NativeView, NativeSendError>>, Option<u64>),
}

impl From<Reply> for ControlResult {
    fn from(reply: Reply) -> Self {
        Self::Immediate(reply)
    }
}

pub(super) struct HostSchedules {
    book: ScheduleBook,
    host: String,
    workspace: PathBuf,
    projects: Option<PathBuf>,
    provider_access: Option<PathBuf>,
    socket: Option<PathBuf>,
    agent_wakeups: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkspaceProviders {
    workspace: PathBuf,
    providers: Vec<ScheduleProvider>,
}

impl HostSchedules {
    pub(super) fn open(
        file: PathBuf,
        host: String,
        workspace: PathBuf,
        projects: Option<PathBuf>,
        provider_access: Option<PathBuf>,
        socket: Option<PathBuf>,
    ) -> io::Result<Self> {
        if [&file]
            .into_iter()
            .chain(projects.iter())
            .chain(provider_access.iter())
            .chain(socket.iter())
            .any(|path| !path.is_absolute())
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Use absolute paths for schedule state, project catalog, provider access and control socket.",
            ));
        }
        allowed_workspaces(&workspace, projects.as_deref())?;
        let agent_wakeups = allowed_providers(provider_access.as_deref())?
            .iter()
            .any(|entry| entry.providers.contains(&WAKEUP_PROVIDER));
        let book = ScheduleBook::open_for_host(file, schedules::now(), &host)?;
        let runner = Self {
            book,
            host,
            workspace,
            projects,
            provider_access,
            socket,
            agent_wakeups,
        };
        Ok(runner)
    }

    pub(super) fn run(mut self, engine: &Engine, stop: &AtomicBool) -> io::Result<()> {
        let (control, inbox) = mpsc::sync_channel(8);
        let _bridge = self
            .socket
            .as_deref()
            .map(|path| {
                DesktopBridge::bind_with_management(
                    path,
                    engine.remote_sender(),
                    Some(Box::new(move |request| submit_control(&control, request))),
                )
            })
            .transpose()?;
        if self.agent_wakeups
            && let Some(socket) = &self.socket
            && let Ok(program) = std::env::current_exe()
        {
            engine
                .send(Action::EnableAgentWakeups {
                    program,
                    socket: socket.clone(),
                    host: self.host.clone(),
                })
                .map_err(io::Error::other)?;
        }
        println!(
            "{}",
            json!({"event":"schedule_host_ready","host":self.host})
        );

        let mut account = None;
        let mut checked_account = false;
        let mut reconnect = None::<Instant>;
        let mut active_claude = HashSet::new();
        let mut monitor_sources = HashMap::new();
        while !stop.load(Ordering::Relaxed) {
            match engine.events.recv_timeout(POLL) {
                Ok(Event::Account { .. }) => {
                    account = None;
                    reconnect = None;
                    checked_account = false;
                    engine
                        .send(Action::ResolveScheduleAccount)
                        .map_err(io::Error::other)?;
                }
                Ok(Event::QuotaCleared) => {
                    account = None;
                    checked_account = false;
                }
                Ok(Event::ScheduleAccount(fingerprint)) => {
                    checked_account = true;
                    account = fingerprint;
                }
                Ok(Event::CodexDown(_)) => {
                    account = None;
                    checked_account = false;
                    reconnect = Some(Instant::now() + RETRY);
                    eprintln!(
                        "{}",
                        json!({"event":"schedule_provider_unavailable","provider":"codex"})
                    );
                }
                Ok(Event::ScheduledRun { key, update }) => {
                    let phase = update.announced_phase();
                    self.book.update(&key, update)?;
                    if let Some(phase) = phase {
                        log_run(&key, phase);
                    }
                }
                Ok(Event::TurnAccepted { thread }) if kraken::claude_store::is_thread(&thread) => {
                    active_claude.insert(thread);
                }
                Ok(Event::TurnFinished { thread, .. }) => {
                    active_claude.remove(&thread);
                }
                Ok(Event::ClaudeAgentWakeup { request, reply }) => {
                    let monitor_id = match &request.command {
                        Command::CreateMonitorWakeupAfter { id, .. } => Some(id.clone()),
                        _ => None,
                    };
                    // Persist registration before processing any subsequent provider result.
                    if let ControlResult::Immediate(result) =
                        self.manage(engine, request, account.as_deref(), schedules::now())
                    {
                        if let Some(id) = monitor_id {
                            let expires = match &result {
                                Reply::WakeupChanged { wakeup } if wakeup.run.is_none() => Some(wakeup.spec.due),
                                _ => None,
                            };
                            engine.send(Action::UpdateClaudeMonitorWatch { id, expires }).map_err(io::Error::other)?;
                        }
                        let _ = reply.send(Ok(result));
                    }
                }
                Ok(Event::ClaudeMonitorFinished { workspace, thread, monitor, outcome, source }) => {
                    self.book.resolve_wakeup_monitor(&workspace, &thread, &monitor, outcome, schedules::now())?;
                    if let Some(id) = source
                        && self.book.wakeups(&workspace).any(|entry| {
                            entry.id == id && entry.run.is_none()
                                && entry.monitor.as_ref().is_some_and(|wait| wait.completed_at.is_some())
                        })
                    {
                        monitor_sources.insert(thread, id);
                    }
                }
                Ok(Event::ClaudeMonitorSourceEnded { id, workspace, thread, completed }) => {
                    if !completed {
                        self.book.lose_wakeup_monitor(&workspace, &id)?;
                    }
                    if monitor_sources.get(&thread) == Some(&id) {
                        monitor_sources.remove(&thread);
                    }
                }
                Ok(Event::Failure(_)) | Err(RecvTimeoutError::Disconnected) => {
                    return Err(io::Error::other("The schedule engine disconnected."));
                }
                _ => {}
            }
            if reconnect.is_some_and(|due| due <= Instant::now()) {
                let _ = engine.send(Action::RestartCodex);
                reconnect = Some(Instant::now() + RETRY);
            }

            if stop.load(Ordering::Relaxed) {
                break;
            }
            let now = schedules::now();
            if let Ok(Control { request, reply }) = inbox.try_recv() {
                let _ = reply.send(self.manage(engine, request, account.as_deref(), now));
            }
            let recurring = (checked_account
                || reconnect.is_some()
                || now.saturating_sub(self.book.next_recurring_due().unwrap_or(now))
                    > schedules::MISSED_GRACE)
                .then_some(checked_account);
            let can_resume = |thread: &str| {
                !active_claude.contains(thread) && !monitor_sources.contains_key(thread)
            };
            if self.book.host_due_when(now, recurring, can_resume) {
                self.dispatch(engine, now, account.as_deref(), recurring, can_resume)?;
            }
        }
        Ok(())
    }

    fn manage(
        &mut self,
        engine: &Engine,
        request: Request,
        account: Option<&str>,
        now: i64,
    ) -> ControlResult {
        let denied = |code| ControlResult::Immediate(Reply::Denied { code });
        if request.host != self.host {
            return denied(Denial::WrongHost);
        }
        let workspace = request.workspace;
        let Ok(known) = allowed_workspaces(&self.workspace, self.projects.as_deref()) else {
            return denied(Denial::Unavailable);
        };
        if !known.contains(&workspace)
            || workspace.canonicalize().ok().as_ref() != Some(&workspace)
            || !workspace.is_dir()
        {
            return denied(Denial::WrongWorkspace);
        }
        if let Some((schedule, due)) = request.command.occurrence() {
            if !self.book.owns_run(schedule, &workspace) {
                return denied(Denial::NotFound);
            }
            let key = RunKey { schedule: schedule.into(), due };
            let Some(run) = self.book.run(&key).filter(|run| run.phase.active()) else {
                return denied(Denial::Busy);
            };
            let (action, result) = match request.command {
                Command::Stop { .. } => {
                    let (reply, receiver) = mpsc::channel();
                    (
                        Action::StopScheduledRun {
                            key,
                            reply,
                        },
                        ControlResult::Submitted(receiver, Reply::StopAccepted),
                    )
                }
                command => {
                    let Some(thread) = run.thread.clone() else {
                        return denied(Denial::Busy);
                    };
                    match command {
                        Command::InspectRun { .. } => {
                            let (reply, receiver) = mpsc::channel();
                            (
                                Action::InspectNativeThread {
                                    thread,
                                    workspace,
                                    reply,
                                },
                                ControlResult::Inspecting(receiver, run.pending_input()),
                            )
                        }
                        Command::ResolveRun {
                            request, decision, ..
                        } => {
                            if run.pending_input() != Some(request) {
                                return denied(Denial::Busy);
                            }
                            let (reply, receiver) = mpsc::channel();
                            (
                                Action::ResolveNativeInteraction {
                                    thread,
                                    workspace,
                                    request,
                                    decision,
                                    reply,
                                },
                                ControlResult::Submitted(receiver, Reply::InputAccepted),
                            )
                        }
                        _ => unreachable!(),
                    }
                }
            };
            return if engine.send(action).is_ok() {
                result
            } else {
                denied(Denial::Busy)
            };
        }
        match request.command {
            Command::ListWakeups => Reply::Wakeups {
                wakeups: self.book.wakeups(&workspace).cloned().collect(),
            }
            .into(),
            Command::ListPendingWakeups => Reply::PendingWakeups {
                wakeups: self
                    .book
                    .wakeups(&workspace)
                    .filter(|entry| entry.run.is_none())
                    .map(|entry| PendingWakeup {
                        id: entry.id.clone(),
                        due: entry.spec.due,
                        reason: entry.spec.reason.clone(),
                        monitor: entry.monitor.as_ref().map(|wait| wait.target.clone()),
                    })
                    .collect(),
            }
            .into(),
            Command::ReadWakeup { id } => {
                match self.book.wakeups(&workspace).find(|entry| entry.id == id) {
                    Some(entry) if entry.run.is_none() => ControlResult::WakeupDetails(entry.clone()),
                    Some(_) => denied(Denial::Busy),
                    None => denied(Denial::NotFound),
                }
            }
            Command::CancelWakeup { id } => match self.book.cancel_wakeup(&workspace, &id) {
                Ok(wakeup) => {
                    if wakeup.monitor.is_some() {
                        let _ = engine.send(Action::UpdateClaudeMonitorWatch { id, expires: None });
                    }
                    Reply::WakeupChanged { wakeup }.into()
                }
                Err(error) => Reply::from(error).into(),
            },
            Command::Read { schedule } => self
                .book
                .read_managed(&self.host, &workspace, &schedule)
                .into(),
            command => {
                let Ok(providers) = allowed_providers(self.provider_access.as_deref()) else {
                    return denied(Denial::Unavailable);
                };
                let mut allowed = Vec::new();
                for choice in providers
                    .into_iter()
                    .filter(|rule| rule.workspace == workspace)
                    .flat_map(|rule| rule.providers)
                {
                    if !allowed.contains(&choice) {
                        allowed.push(choice);
                    }
                }
                match command {
                    Command::CreateWakeup { id, spec } => {
                        if !allowed.contains(&WAKEUP_PROVIDER) {
                            return denied(Denial::WrongProvider);
                        }
                        self.book
                            .queue_wakeup(&workspace, id, spec, now)
                            .map(|wakeup| Reply::WakeupChanged { wakeup })
                            .unwrap_or_else(Reply::from)
                            .into()
                    }
                    Command::CreateMonitorWakeup { id, spec, monitor } => {
                        if !allowed.contains(&WAKEUP_PROVIDER) {
                            return denied(Denial::WrongProvider);
                        }
                        self.book
                            .queue_monitor_wakeup(&workspace, id, spec, monitor, now)
                            .map(|wakeup| Reply::WakeupChanged { wakeup })
                            .unwrap_or_else(Reply::from)
                            .into()
                    }
                    Command::CreateWakeupAfter { id, thread, request } => {
                        if !allowed.contains(&WAKEUP_PROVIDER) {
                            return denied(Denial::WrongProvider);
                        }
                        self.book
                            .queue_wakeup_after(&workspace, id, thread, request, now)
                            .map(|wakeup| Reply::WakeupChanged { wakeup })
                            .unwrap_or_else(Reply::from)
                            .into()
                    }
                    Command::CreateMonitorWakeupAfter { id, thread, request, monitor } => {
                        if !allowed.contains(&WAKEUP_PROVIDER) {
                            return denied(Denial::WrongProvider);
                        }
                        self.book
                            .queue_monitor_wakeup_after(&workspace, id, thread, request, monitor, now)
                            .map(|wakeup| Reply::WakeupChanged { wakeup })
                            .unwrap_or_else(Reply::from)
                            .into()
                    }
                    Command::List => self
                        .book
                        .list_managed(&self.host, &workspace, allowed)
                        .into(),
                    Command::Change {
                        mutation_id,
                        change,
                    } => self
                        .book
                        .change_managed(&workspace, account, &allowed, mutation_id, change, now)
                        .into(),
                    _ => unreachable!(),
                }
            }
        }
    }

    fn dispatch(
        &mut self,
        engine: &Engine,
        now: i64,
        account: Option<&str>,
        recurring: Option<bool>,
        can_resume: impl Fn(&str) -> bool,
    ) -> io::Result<()> {
        let allowed = match allowed_workspaces(&self.workspace, self.projects.as_deref()) {
            Ok(allowed) => allowed,
            Err(_) => {
                eprintln!(
                    "{}",
                    json!({"event":"schedule_workspace_catalog_unavailable"})
                );
                Vec::new()
            }
        };
        let providers = match allowed_providers(self.provider_access.as_deref()) {
            Ok(providers) => providers,
            Err(_) => {
                eprintln!(
                    "{}",
                    json!({"event":"schedule_provider_access_unavailable"})
                );
                Vec::new()
            }
        };
        let work = self.book.claim_due_for_host_when(
            now,
            account,
            recurring,
            |folder| allowed.iter().any(|workspace| workspace == folder),
            |folder, choice| {
                providers
                    .iter()
                    .any(|rule| rule.workspace == folder && rule.providers.contains(choice))
            },
            can_resume,
        )?;
        let Some(work) = work else { return Ok(()) };
        let key = work.key.clone();
        log_run(&key, RunPhase::Starting);
        if engine.send(Action::RunSchedule(work)).is_err() {
            self.book.update(
                &key,
                RunUpdate::Phase(
                    RunPhase::Failed,
                    "The engine did not receive the scheduled occurrence.".into(),
                ),
            )?;
            log_run(&key, RunPhase::Failed);
        }
        Ok(())
    }
}

fn submit_control(control: &mpsc::SyncSender<Control>, request: Request) -> Reply {
    let (reply, receiver) = mpsc::channel();
    if control.try_send(Control { request, reply }).is_err() {
        return Denial::Busy.into();
    }
    let started = Instant::now();
    match receiver.recv_timeout(MANAGEMENT_TIMEOUT) {
        Ok(ControlResult::Immediate(result)) => result,
        Ok(ControlResult::WakeupDetails(wakeup)) => {
            // Read provider history on the control connection, outside the scheduler loop.
            let chat_title = claude_store::session_id(&wakeup.spec.thread)
                .zip(claude_store::default_projects())
                .and_then(|(session, projects)| claude_store::find(&projects, session))
                .filter(|(_, workspace)| *workspace == wakeup.workspace)
                .and_then(|(file, _)| claude_store::title(&file));
            Reply::WakeupDetails { wakeup, chat_title }
        }
        Ok(ControlResult::Submitted(result, accepted)) => {
            finish_control(result, started, |()| accepted)
        }
        Ok(ControlResult::Inspecting(result, request)) => {
            finish_control(result, started, |mut view| {
                view.interaction.take_if(|input| Some(input.request_id()) != request);
                Reply::RunView { view }
            })
        }
        Err(_) => Denial::Unavailable.into(),
    }
}

fn finish_control<T>(
    result: mpsc::Receiver<Result<T, NativeSendError>>,
    started: Instant,
    accepted: impl FnOnce(T) -> Reply,
) -> Reply {
    match result.recv_timeout(MANAGEMENT_TIMEOUT.saturating_sub(started.elapsed())) {
        Ok(Ok(value)) => accepted(value),
        Ok(Err(NativeSendError::Busy)) => Denial::Busy.into(),
        Ok(Err(NativeSendError::InvalidInput)) => Denial::InvalidRequest.into(),
        Ok(Err(NativeSendError::WrongWorkspace)) => Denial::WrongWorkspace.into(),
        _ => Denial::Unavailable.into(),
    }
}

fn allowed_providers(path: Option<&Path>) -> io::Result<Vec<WorkspaceProviders>> {
    let Some(path) = path else {
        return Ok(Vec::new());
    };
    const LIMIT: u64 = 65_536;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.mode() & 0o022 != 0
        || metadata.uid() != unsafe { libc::geteuid() }
    {
        return Err(io::Error::other(
            "Provider access must be a regular file writable only by the host account.",
        ));
    }
    let mut data = Vec::new();
    file.take(LIMIT + 1).read_to_end(&mut data)?;
    if data.len() as u64 > LIMIT {
        return Err(io::Error::other("Provider access is too large."));
    }
    let rules: Vec<WorkspaceProviders> = serde_json::from_slice(&data)?;
    if rules.iter().any(|rule| {
        !rule.workspace.is_absolute() || rule.providers.iter().any(|choice| !choice.valid())
    }) {
        return Err(io::Error::other(
            "Provider access contains an invalid workspace or model.",
        ));
    }
    Ok(rules)
}

fn allowed_workspaces(workspace: &Path, projects: Option<&Path>) -> io::Result<Vec<PathBuf>> {
    let Some(file) = projects else {
        return Ok(vec![workspace.to_owned()]);
    };
    if !file.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "The host's project catalog is missing.",
        ));
    }
    let book = ProjectBook::open(Some(file.to_owned()), workspace.to_owned(), true)?;
    Ok(book
        .entries()
        .iter()
        .map(|project| project.folder.clone())
        .collect())
}

fn log_run(key: &schedules::RunKey, phase: RunPhase) {
    println!(
        "{}",
        json!({"event":"schedule_run","schedule":key.schedule,"due":key.due,"phase":phase})
    );
}
