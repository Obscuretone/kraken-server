use super::*;
use crate::codex_handoff_store::{Transfer, thread_key};
use crate::desktop_bridge::{chat_import, peer_connected};
use std::os::unix::net::UnixStream;

pub(super) const RELEASED: &str = "This Codex chat was handed off. Its history is read-only here.";

pub(super) fn thread_mutation<'a>(method: &str, params: &'a Value) -> Option<&'a str> {
    if matches!(
        method,
        "thread/read"
            | "thread/turns/list"
            | "thread/queue/list"
            | "thread/goal/get"
            | "thread/unsubscribe"
    ) {
        return None;
    }
    params.get("threadId").and_then(Value::as_str)
}

pub(super) struct WriterRelease {
    pub(super) thread: String,
    pub(super) workspace: PathBuf,
    target: ReleaseTarget,
    pub(super) expires: Instant,
    pub(super) reply: Sender<Result<(), NativeSendError>>,
    pub(super) generation: u64,
    target_turn: Option<String>,
    threads: VecDeque<String>,
}

enum ReleaseTarget {
    Local(u32),
    Review,
    Remote(Box<RemoteWriterRelease>),
}

struct RemoteWriterRelease {
    transfer: Transfer,
    peer: UnixStream,
    lease: Option<std::fs::File>,
    source: Option<chat_import::Source>,
}

pub(super) enum WriterCheck {
    Loaded,
    Thread(String),
    Queue(String),
    Goal(String),
    Interrupt,
}

pub(super) fn read_during_handoff(method: &str) -> bool {
    matches!(
        method,
        "account/read"
            | "account/rateLimits/read"
            | "thread/list"
            | "thread/loaded/list"
            | "thread/read"
            | "thread/turns/list"
            | "thread/queue/list"
            | "thread/goal/get"
            | "model/list"
            | "app/list"
            | "app/installed"
    )
}

impl Session<'_> {
    pub(super) fn codex_catalog_handoff(&self, thread: &str) -> Option<CodexCatalogHandoff> {
        self.writer_fences.as_ref()?.catalog_handoff(thread).ok()
    }

    pub(super) fn codex_writer_released(&self, thread: &str) -> bool {
        self.writer_fences
            .as_ref()
            .is_some_and(|store| store.released(thread).unwrap_or(true))
    }

    pub(super) fn refuse_released_request(&mut self, pending: Pending) -> io::Result<()> {
        self.refuse_writer_admission(pending, NativeSendError::Unavailable)
    }

    pub(super) fn lease_codex_writer(&mut self, thread: &str) -> Result<(), NativeSendError> {
        let Some(thread) = thread_key(thread) else {
            return Ok(());
        };
        if let Some(store) = self.writer_fences.as_ref() {
            let process = self.process.as_mut().ok_or(NativeSendError::Unavailable)?;
            if let std::collections::hash_map::Entry::Vacant(entry) =
                process.writer_leases.entry(thread.to_string())
            {
                entry.insert(store.writer_lease(&thread, false).map_err(lease_error)?);
            }
            // Check again with the shared lock held. Another source could have committed
            // between the first check and acquiring the lease.
            if store.released(&thread).unwrap_or(true) {
                process.writer_leases.remove(thread.as_ref());
                return Err(NativeSendError::Unavailable);
            }
            if store.publication_pending(&thread).unwrap_or(true) {
                process.writer_leases.remove(thread.as_ref());
                return Err(NativeSendError::Busy);
            }
        }
        Ok(())
    }

    pub(super) fn refuse_writer_admission(
        &mut self,
        pending: Pending,
        rejection: NativeSendError,
    ) -> io::Result<()> {
        let busy = rejection == NativeSendError::Busy;
        let message = if busy {
            "Kraken is checking a writer handoff."
        } else {
            RELEASED
        };
        match pending {
            Pending::McpReconnect(thread, step) => self.mcp_reconnect_failed(&thread, step),
            Pending::Resume { thread, view, .. } if !busy => {
                self.open_codex_read_only(thread, view)
            }
            Pending::Recovery(_) => {
                self.finish_lost_codex_turn(engine_codex_recovery::Outcome::Unknown)
            }
            Pending::WorktreeChat { .. } => self.event(Event::WorktreeChat(Err(message.into()))),
            Pending::Goal { thread, show, .. } => self.event(Event::GoalFailed {
                thread,
                show,
                message: message.into(),
            }),
            Pending::GoalLaunch {
                thread,
                added_binding,
                ..
            } => self.goal_launch_failed(&thread, added_binding, message.into()),
            Pending::ChangeThread(mutation) => {
                self.refuse_thread_change(mutation, rejection, message.into())
            }
            Pending::ScheduleStart(key) => self.schedule_rejected(&key, message.into(), false),
            Pending::ScheduleInterrupt(key) => self.schedule_interrupt_failed(&key, message.into()),
            Pending::CompactChat(thread) => {
                if let Some(reply) = self.compactions.remove(&thread).and_then(|job| job.reply) {
                    reply.finish(Err(rejection));
                    return Ok(());
                }
                self.event(Event::Finished(message.into()))
            }
            Pending::Title(request) => self.title_error(request),
            Pending::DelegateTurn { delegation, .. } => {
                self.dynamic_tool_reply(&delegation.call, false, message)
            }
            Pending::Turn { .. }
            | Pending::CaptureHistory(_)
            | Pending::NativeGoal(..)
            | Pending::NativeRead(_)
            | Pending::NativeResume(_)
            | Pending::ProviderContinuation(..)
            | Pending::ChatPermissions(..)
            | Pending::Followup {
                native_reply: Some(_),
                ..
            }
            | Pending::RemoveQueued { reply: Some(_), .. }
            | Pending::ChildTurn(_) => self.request_failed(
                pending,
                io::Error::new(
                    if busy {
                        io::ErrorKind::WouldBlock
                    } else {
                        io::ErrorKind::PermissionDenied
                    },
                    message,
                ),
            ),
            _ => self.event(Event::Finished(message.into())),
        }
    }

    pub(super) fn writer_handoff_pending(&self) -> bool {
        self.remote_writer_validation
            || self.writer_stop_release.is_some()
            || self
                .requests
                .values()
                .any(|(pending, _)| matches!(pending, Pending::WriterRelease(..)))
    }

    pub(super) fn start_writer_takeover(
        &mut self,
        thread: String,
        workspace: PathBuf,
    ) -> io::Result<()> {
        if self.codex_writer_released(&thread) {
            return self.event(Event::Finished(RELEASED.into()));
        }
        if !self.read_only_codex.as_ref().is_some_and(|chat| {
            chat.thread == thread
                && chat.workspace.as_ref() == Some(&workspace)
                && chat.generation == self.account_generation
        }) {
            return self.event(Event::Finished(
                "Open the locked saved chat before requesting a handoff.".into(),
            ));
        }
        #[cfg(target_os = "macos")]
        if let Some(profile) = engine_codex_recovery::codex_profile(self.workspace) {
            let view = self.history_reads.get_mut().view;
            let generation = self.account_generation;
            let inbox = self.inbox.clone();
            if thread::Builder::new()
                .name("kraken-writer-takeover".into())
                .spawn(move || {
                    use crate::desktop_bridge::{Operation, Reply, release_codex_writer};
                    let outcome = engine_codex_writer_owner::kraken_holder(&profile, &thread)
                        .filter(|(owner, _)| *owner != std::process::id())
                        .and_then(|(owner, holder)| {
                            release_codex_writer(
                                owner,
                                Operation::ReleaseCodexWriter {
                                    thread: thread.clone(),
                                    workspace,
                                    holder,
                                },
                            )
                            .ok()
                        })
                        .map_or(Err(NativeSendError::Unavailable), |reply| match reply {
                            Reply::Accepted => Ok(()),
                            Reply::Busy => Err(NativeSendError::Busy),
                            Reply::WrongWorkspace => Err(NativeSendError::WrongWorkspace),
                            _ => Err(NativeSendError::Unavailable),
                        });
                    let _ = inbox.send(Input::WriterTakeover {
                        thread,
                        view,
                        generation,
                        outcome,
                    });
                })
                .is_ok()
            {
                return Ok(());
            }
        }
        self.event(Event::Finished(
            "The other Kraken instance could not be reached.".into(),
        ))
    }

    pub(super) fn finish_writer_takeover(
        &mut self,
        thread: String,
        view: u64,
        generation: u64,
        outcome: Result<(), NativeSendError>,
    ) -> io::Result<()> {
        if view != self.history_reads.get_mut().view || generation != self.account_generation {
            return Ok(());
        }
        match outcome {
            Ok(()) => self.action(Action::Resume(thread)),
            Err(NativeSendError::Busy) => self.event(Event::Finished(
                "The other Kraken instance still has running or queued Codex work.".into(),
            )),
            Err(_) => self.event(Event::Finished(
                "The other Kraken instance could not hand off this chat.".into(),
            )),
        }
    }

    pub(super) fn start_writer_release(
        &mut self,
        thread: String,
        workspace: PathBuf,
        holder: u32,
        expires: Instant,
        reply: Sender<Result<(), NativeSendError>>,
    ) -> io::Result<()> {
        let release = WriterRelease {
            thread,
            workspace,
            target: ReleaseTarget::Local(holder),
            expires,
            reply,
            generation: self.account_generation,
            target_turn: None,
            threads: VecDeque::new(),
        };
        if !crate::claude_store::is_uuid(&release.thread) {
            let _ = release.reply.send(Err(NativeSendError::InvalidInput));
            return Ok(());
        }
        if self.writer_handoff_pending() {
            let _ = release.reply.send(Err(NativeSendError::Busy));
            return Ok(());
        }
        let target_turn = self.turns.get(&release.thread).map(|turn| turn.id.clone());
        self.check_writer_release(
            Box::new(WriterRelease {
                target_turn,
                ..release
            }),
            WriterCheck::Loaded,
        )
    }

    pub(super) fn start_remote_writer_release(
        &mut self,
        transfer: Transfer,
        peer: UnixStream,
        expires: Instant,
        reply: Sender<Result<(), NativeSendError>>,
    ) -> io::Result<()> {
        let release = Box::new(WriterRelease {
            thread: transfer.thread.clone(),
            workspace: transfer.source_workspace.clone(),
            target: ReleaseTarget::Remote(Box::new(RemoteWriterRelease {
                transfer,
                peer,
                lease: None,
                source: None,
            })),
            expires,
            reply,
            generation: self.account_generation,
            target_turn: None,
            threads: VecDeque::new(),
        });
        let eligible = if self.writer_handoff_pending() {
            Err(NativeSendError::Busy)
        } else {
            self.writer_release_ready(&release)
        };
        if let Err(error) = eligible {
            let _ = release.reply.send(Err(error));
            return Ok(());
        }
        if self
            .process
            .as_ref()
            .is_some_and(|process| process.writer_leases.contains_key(&release.thread))
        {
            // Keep admission until the provider has confirmed this writer is idle.
            return self.check_writer_release(release, WriterCheck::Loaded);
        }
        self.lock_remote_release(release)
    }

    pub(super) fn check_remote_writer_release(
        &mut self,
        thread: String,
        workspace: PathBuf,
        expires: Instant,
        reply: Sender<Result<(), NativeSendError>>,
    ) -> io::Result<()> {
        if self.writer_handoff_pending() {
            let _ = reply.send(Err(NativeSendError::Busy));
            return Ok(());
        }
        self.check_writer_release(
            Box::new(WriterRelease {
                thread,
                workspace,
                target: ReleaseTarget::Review,
                expires,
                reply,
                generation: self.account_generation,
                target_turn: None,
                threads: VecDeque::new(),
            }),
            WriterCheck::Loaded,
        )
    }

    fn lock_remote_release(&mut self, mut release: Box<WriterRelease>) -> io::Result<()> {
        let lease = (|| {
            let store = self
                .writer_fences
                .as_ref()
                .ok_or(NativeSendError::Unavailable)?;
            let process = self.process.as_mut().ok_or(NativeSendError::Unavailable)?;
            process.writer_leases.remove(&release.thread);
            let lease = store
                .writer_lease(&release.thread, true)
                .map_err(lease_error)?;
            if store.released(&release.thread).unwrap_or(true) {
                return Err(NativeSendError::Unavailable);
            }
            Ok(lease)
        })();
        match lease {
            Ok(lease) => {
                let ReleaseTarget::Remote(remote) = &mut release.target else {
                    unreachable!()
                };
                remote.lease = Some(lease);
                remote.source = None;
                self.check_writer_release(release, WriterCheck::Loaded)
            }
            Err(error) => {
                let _ = release.reply.send(Err(error));
                Ok(())
            }
        }
    }

    fn writer_release_ready(&self, release: &WriterRelease) -> Result<(), NativeSendError> {
        if !self.allows_native_workspace(&release.workspace) {
            return Err(NativeSendError::WrongWorkspace);
        }
        let owns_writer = match &release.target {
            ReleaseTarget::Local(holder) => {
                let pid = i32::try_from(*holder).ok().filter(|pid| *pid > 1);
                self.process
                    .as_ref()
                    .zip(pid)
                    .is_some_and(|(process, pid)| {
                        (unsafe { libc::getpgid(pid) }) == process.child.id() as libc::pid_t
                    })
            }
            ReleaseTarget::Remote(remote) => {
                self.process.is_some()
                    && native_workspace_matches(self.workspace, &release.workspace)
                    && peer_connected(&remote.peer)
                    && self.codex_recovery.workspace(&release.thread).is_none()
            }
            ReleaseTarget::Review => {
                self.process.is_some()
                    && native_workspace_matches(self.workspace, &release.workspace)
                    && self.codex_recovery.workspace(&release.thread).is_none()
            }
        };
        if release.expires <= Instant::now()
            || release.generation != self.account_generation
            || !owns_writer
        {
            return Err(NativeSendError::Unavailable);
        }
        if self.turns.iter().any(|(thread, turn)| {
            thread != &release.thread || Some(&turn.id) != release.target_turn.as_ref()
        }) || self.mcp_reconnect_holds_a_chat() || !self.compactions.is_empty()
            || !self.shells.is_empty()
            || !self.goal_workspaces.is_empty()
            || !self.checkpoint_work.captures.is_empty()
            || self.scheduled.as_ref().is_some_and(|job| job.uses_codex())
            || self.approvals.values().any(|approval| {
                !matches!(approval.target, ApprovalTarget::Claude { .. })
                    && (approval.thread != release.thread || release.target_turn.is_none())
            })
            || self
                .native_drafts
                .iter()
                .any(|(thread, ..)| !claude_store::is_thread(thread))
            || self.requests.values().any(|(pending, _)| {
                !matches!(
                    pending,
                    Pending::Account(_)
                        | Pending::Quota(_)
                        | Pending::List { .. }
                        | Pending::ListModels
                        | Pending::History { .. }
                        | Pending::NativeHistory { .. }
                        | Pending::NativeModels(_)
                        | Pending::ListQueue(_)
                ) && !matches!(pending, Pending::NativeGoal(request, _) if request.change.is_none())
            })
        {
            return Err(NativeSendError::Busy);
        }
        Ok(())
    }

    fn check_writer_release(
        &mut self,
        release: Box<WriterRelease>,
        check: WriterCheck,
    ) -> io::Result<()> {
        if let Err(error) = self.writer_release_ready(&release) {
            let _ = release.reply.send(Err(error));
            return Ok(());
        }
        let (method, params) = match &check {
            WriterCheck::Loaded => ("thread/loaded/list", json!({})),
            WriterCheck::Thread(thread) => (
                "thread/read",
                json!({"threadId":thread,"includeTurns":false}),
            ),
            WriterCheck::Queue(thread) => {
                ("thread/queue/list", json!({"threadId":thread,"limit":1}))
            }
            WriterCheck::Goal(thread) => ("thread/goal/get", json!({"threadId":thread})),
            WriterCheck::Interrupt => {
                unreachable!("interrupt is sent through the existing Stop path")
            }
        };
        self.request(Pending::WriterRelease(release, check), method, params)
    }

    pub(super) fn writer_release_response(
        &mut self,
        mut release: Box<WriterRelease>,
        check: WriterCheck,
        value: &Value,
    ) -> io::Result<()> {
        match check {
            WriterCheck::Loaded => {
                let loaded = value["data"].as_array().and_then(|ids| {
                    ids.iter()
                        .map(|id| id.as_str().filter(|id| crate::claude_store::is_uuid(id)))
                        .collect::<Option<Vec<_>>>()
                });
                let remote = !matches!(release.target, ReleaseTarget::Local(_));
                if let Some(loaded) = loaded.filter(|ids| {
                    value["nextCursor"].is_null()
                        && (remote || ids.contains(&release.thread.as_str()))
                }) {
                    release.threads = loaded.into_iter().map(str::to_owned).collect();
                    if remote && !release.threads.contains(&release.thread) {
                        release.threads.push_front(release.thread.clone());
                    }
                    return self.check_next_writer_thread(release);
                }
            }
            WriterCheck::Thread(thread) => {
                let row = &value["thread"];
                if thread == release.thread
                    && (row["ephemeral"] != false
                        || !row["cwd"].as_str().is_some_and(|cwd| {
                            native_workspace_matches(Path::new(cwd), &release.workspace)
                        }))
                {
                    let _ = release.reply.send(Err(NativeSendError::WrongWorkspace));
                    return Ok(());
                }
                let state = row["status"]["type"].as_str();
                if row["id"].as_str() == Some(&thread)
                    && (state == Some("idle")
                        || state == Some("notLoaded")
                            && !matches!(release.target, ReleaseTarget::Local(_))
                        || state == Some("active")
                            && thread == release.thread
                            && release.target_turn.is_some())
                {
                    if thread == release.thread
                        && let ReleaseTarget::Remote(remote) = &mut release.target
                    {
                        let profile = engine_codex_recovery::codex_profile(self.workspace);
                        let metadata = profile
                            .zip(row["path"].as_str())
                            .filter(|_| row["modelProvider"] == remote.transfer.provider);
                        let Some((profile, path)) = metadata else {
                            let _ = release.reply.send(Err(NativeSendError::WrongProvider));
                            return Ok(());
                        };
                        remote.source = Some(chat_import::Source {
                            thread: thread.clone(),
                            workspace: release.workspace.clone(),
                            profile,
                            rollout: path.into(),
                            provider: remote.transfer.provider.clone(),
                            archive: self.history_archive.clone(),
                        });
                    }
                    return self.check_writer_release(release, WriterCheck::Queue(thread));
                }
            }
            WriterCheck::Queue(thread) => {
                if value["data"].as_array().is_some_and(Vec::is_empty)
                    && value["nextCursor"].is_null()
                {
                    return self.check_writer_release(release, WriterCheck::Goal(thread));
                }
            }
            WriterCheck::Goal(_) => {
                if value.get("goal").is_some_and(|goal| {
                    goal.is_null()
                        || matches!(
                            goal["status"].as_str(),
                            Some(
                                "paused"
                                    | "complete"
                                    | "blocked"
                                    | "budgetLimited"
                                    | "usageLimited"
                            )
                        )
                }) {
                    return self.check_next_writer_thread(release);
                }
            }
            WriterCheck::Interrupt => {
                if self.turns.contains_key(&release.thread) {
                    self.writer_stop_release = Some(release);
                    return Ok(());
                }
                return self.finish_writer_release(release);
            }
        }
        let _ = release.reply.send(Err(NativeSendError::Busy));
        Ok(())
    }

    fn check_next_writer_thread(&mut self, mut release: Box<WriterRelease>) -> io::Result<()> {
        if let Some(thread) = release.threads.pop_front() {
            return self.check_writer_release(release, WriterCheck::Thread(thread));
        }
        if let Err(error) = self.writer_release_ready(&release) {
            let _ = release.reply.send(Err(error));
            return Ok(());
        }
        if self.turns.contains_key(&release.thread) {
            let thread = release.thread.clone();
            return self.interrupt_codex_thread_with(
                &thread,
                Pending::WriterRelease(release, WriterCheck::Interrupt),
            );
        }
        self.finish_writer_release(release)
    }

    pub(super) fn finish_writer_release(
        &mut self,
        mut release: Box<WriterRelease>,
    ) -> io::Result<()> {
        if let Err(error) = self.writer_release_ready(&release) {
            let _ = release.reply.send(Err(error));
            return Ok(());
        }
        if matches!(release.target, ReleaseTarget::Review) {
            let _ = release.reply.send(Ok(()));
            return Ok(());
        }
        if let ReleaseTarget::Remote(remote) = &mut release.target {
            if remote.lease.is_none() {
                return self.lock_remote_release(release);
            }
            let Some(source) = remote.source.take() else {
                let _ = release.reply.send(Err(NativeSendError::Unavailable));
                return Ok(());
            };
            let inbox = self.inbox.clone();
            let worker = thread::Builder::new()
                .name("kraken-release-snapshot".into())
                .spawn(move || {
                    let digest = chat_import::snapshot_digest(source);
                    let _ = inbox.send(Input::RemoteWriterSnapshot { release, digest });
                });
            self.remote_writer_validation = worker.is_ok();
            return Ok(());
        }
        self.note_writer_released(&release.thread, &release.workspace)?;
        self.codex_closed(
            "write access was handed off",
            Some("Codex is restarting after handing off write access."),
        )?;
        let _ = release.reply.send(Ok(()));
        self.restart_codex()
    }

    pub(super) fn finish_remote_writer_release(
        &mut self,
        release: Box<WriterRelease>,
        digest: io::Result<[u8; 32]>,
    ) -> io::Result<()> {
        self.remote_writer_validation = false;
        let ReleaseTarget::Remote(remote) = &release.target else {
            unreachable!()
        };
        let result = self.writer_release_ready(&release).and_then(|()| {
            if !digest.is_ok_and(|actual| actual == remote.transfer.manifest_sha256) {
                return Err(NativeSendError::InvalidInput);
            }
            let store = self
                .writer_fences
                .as_ref()
                .ok_or(NativeSendError::Unavailable)?;
            store
                .commit_if(remote.transfer.clone(), || {
                    Instant::now() < release.expires && peer_connected(&remote.peer)
                })
                .map(|_| ())
                .map_err(|_| NativeSendError::Unavailable)
        });
        let committed = result.is_ok();
        if committed {
            self.catalog_revision = self.catalog_revision.wrapping_add(1);
        }
        let _ = release.reply.send(result);
        if committed {
            self.note_writer_released(&release.thread, &release.workspace)?;
            self.event(Event::OwnerCatalogChanged)?;
        }
        Ok(())
    }

    fn note_writer_released(&mut self, thread: &str, workspace: &Path) -> io::Result<()> {
        if self.thread.as_deref() == Some(thread) {
            self.read_only_codex = Some(ReadOnlyCodex {
                thread: thread.into(),
                workspace: Some(workspace.into()),
                generation: self.account_generation,
            });
            self.event(Event::CodexWriterConflict {
                thread: thread.into(),
                writer: CodexWriter::Released,
            })?;
        }
        Ok(())
    }
}

fn lease_error(error: io::Error) -> NativeSendError {
    if error.kind() == io::ErrorKind::WouldBlock {
        NativeSendError::Busy
    } else {
        NativeSendError::Unavailable
    }
}
