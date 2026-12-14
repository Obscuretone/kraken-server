#[path = "fixtures/provider_environment.rs"]
mod provider_environment;

use kraken::claude_store::new_session_id;
use kraken::desktop_bridge::{DesktopBridge, Operation, Reply, Submission, call};
use kraken::engine::{
    AccountProgress, Action, AutoCompactionUpdate, ChatPermissionsResult, Engine, Event, Followup, GoalAction, GoalLaunch, Inventory, NativeDecision, NativeGoal,
    NativeGoalChange, NativeHistoryPage, NativeInteraction, NativeRateLimit, NativeVendor, NativeView, OwnerAccountChange,
    ProjectCodexEdit, ProjectCodexValues, ProjectCodexView, ProviderAccount, QueueChange, ThreadChange, ThreadQuery, TokenCounts, TurnNotice, TurnOptions, WebSearchMode,
};
use kraken::quota::{Provider, UsageState};
use kraken::handoff::{HostedCodexProvider, ReviewedContext};
use kraken::workspace_file::FileReference;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::thread;
use std::time::{Duration, Instant};

#[track_caller]
fn wait<T>(mut poll: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        if let Some(value) = poll() {
            return value;
        }
        assert!(Instant::now() < deadline, "chat owner fixture timed out");
        thread::sleep(Duration::from_millis(20));
    }
}

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct FixtureChild(Child);

impl Drop for FixtureChild {
    fn drop(&mut self) {
        if self.0.try_wait().is_ok_and(|status| status.is_none()) {
            unsafe { libc::kill(self.0.id() as i32, libc::SIGTERM) };
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline {
                if self.0.try_wait().is_ok_and(|status| status.is_some()) {
                    return;
                }
                thread::sleep(Duration::from_millis(20));
            }
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

#[test]
fn owner_switches_between_hosted_providers_and_keeps_both_histories() -> io::Result<()> {
    let scratch = Scratch(Path::new("/tmp").canonicalize()?.join(new_session_id()?));
    fs::DirBuilder::new().mode(0o700).create(&scratch.0)?;
    let workspace = scratch.0.join("workspace");
    let socket = scratch.0.join("owner.sock");
    let claude = scratch.0.join("claude");
    fs::create_dir(&workspace)?;
    fs::create_dir(&claude)?;
    fs::write(claude.join("signed-in"), [])?;
    let switch_fixture = workspace.join(".fixture-owner-provider-switch");
    fs::write(&switch_fixture, "busy")?;
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let mut server = Command::new(env!("CARGO_BIN_EXE_kraken-server"));
    server.arg("--workspace").arg(&workspace).arg("--control-socket").arg(&socket)
        .arg("--codex").arg(fixtures.join("fake_server.py"))
        .arg("--claude").arg(fixtures.join("fake_claude.py"))
        .env("CODEX_HOME", scratch.0.join("codex")).env("CLAUDE_CONFIG_DIR", &claude);
    provider_environment::require_isolation(&mut server, &workspace)?;
    let _owner = FixtureChild(server.spawn()?);
    let epoch = wait(|| match call(&socket, Operation::Hello) {
        Ok(Reply::Hello { engine }) => Some(engine),
        _ => None,
    });
    let viewer = Engine::attach_owner(socket.clone(), workspace.clone())?;
    let send = |action| viewer.send(action).map_err(io::Error::other);
    let next = |accept: &dyn Fn(&Event) -> bool| wait(|| {
        viewer.events.try_recv().ok().filter(|event| accept(event))
    });
    send(Action::ListModels)?;
    let Event::HostedCodexProvider(Some(hosted)) = next(&|event| {
        matches!(event, Event::HostedCodexProvider(Some(_)))
    }) else { unreachable!() };
    assert_eq!(hosted.id, "openai");
    next(&|event| matches!(event, Event::Models(models) if models.iter().any(|m| m.id == "claude/haiku")));
    let codex = "fixture-thread";
    send(Action::Resume(codex.into()))?;
    next(&|event| matches!(event, Event::History { thread, older: false, .. } if thread == codex));

    let switch = |source: &str, model: &str, hosted: Option<HostedCodexProvider>, text: &str, prompt: &str| {
        send(Action::ContinueWithModel {
            review: ReviewedContext {
                source: source.into(), workspace: workspace.clone(), model: model.into(), text: text.into(), hosted,
            },
            prompt: prompt.into(),
            options: TurnOptions { model: Some(model.into()), ..TurnOptions::default() },
        })
    };
    let to_claude = "Verify the local App Server connection. Edited for Claude.";
    switch(codex, "claude/haiku", None, to_claude, "Report the model")?;
    assert!(matches!(next(&|event| matches!(event, Event::Finished(_))),
        Event::Finished(message) if message.contains("busy") && message.contains("draft")));
    assert!(kraken::claude_store::list(&claude.join("projects"), &workspace, "", 10).is_empty());

    fs::write(&switch_fixture, "ready")?;
    switch(codex, "claude/haiku", None, to_claude, "Report the model")?;
    let Event::TurnAccepted { thread: claude_thread } = next(&|event| matches!(event, Event::TurnAccepted { .. }))
        else { unreachable!() };
    let session = kraken::claude_store::session_id(&claude_thread).unwrap();
    let saved = |thread: &str| wait(|| match call(&socket, Operation::History {
        engine: epoch.clone(), workspace: workspace.clone(), thread: thread.into(), cursor: None,
    }) {
        Ok(Reply::History { page }) if page.entries.iter().any(|entry| entry.text == "Model haiku.") => Some(page),
        _ => None,
    });
    let claude_page = saved(&claude_thread);
    let records = fs::read_to_string(kraken::claude_store::session_file(&claude.join("projects"), &workspace, session))?;
    assert_eq!(records.matches("Edited for Claude.").count(), 1);
    assert!(claude_page.entries.iter().all(|entry| !entry.text.contains(to_claude)));

    let to_codex = "Model haiku. Edited for Codex.";
    let stale = HostedCodexProvider { name: "Stale provider".into(), ..hosted.clone() };
    switch(&claude_thread, "fixture-model", Some(stale), to_codex, "Continue on Codex.")?;
    assert!(matches!(next(&|event| matches!(event, Event::Finished(_))),
        Event::Finished(message) if message.contains("draft")));
    assert!(!workspace.join("owner-provider-switch.jsonl").exists());

    switch(&claude_thread, "fixture-model", Some(hosted), to_codex, "Continue on Codex.")?;
    let Event::TurnAccepted { thread: destination } = next(&|event| matches!(event, Event::TurnAccepted { .. }))
        else { unreachable!() };
    assert_eq!(destination, "fixture-provider-switch");
    let Reply::History { page } = call(&socket, Operation::History {
        engine: epoch.clone(), workspace: workspace.clone(), thread: destination.clone(), cursor: None,
    })? else { panic!("Codex destination history should be available") };
    assert!(page.entries.iter().any(|entry| entry.text == "Codex picked up the conversation."), "{:?}", page.entries);
    send(Action::ContinuationHistory {
        active: destination.clone(), thread: claude_thread.clone(), workspace: workspace.clone(), cursor: None,
    })?;
    assert!(matches!(next(&|event| matches!(event, Event::History { older: true, .. })),
        Event::History { thread, page, .. } if thread == claude_thread && page.plain_text().contains("Model haiku.")));
    send(Action::ContinuationHistory {
        active: destination, thread: codex.into(), workspace: workspace.clone(), cursor: None,
    })?;
    assert!(matches!(next(&|event| matches!(event, Event::History { older: true, .. })),
        Event::History { thread, page, .. } if thread == codex
            && page.plain_text().contains("Verify the local App Server connection.")));
    let log = fs::read_to_string(workspace.join("owner-provider-switch.jsonl"))?;
    assert_eq!(log.lines().count(), 1);
    assert!(log.contains(to_codex));
    viewer.stop();
    Ok(())
}

#[test]
fn a_restarted_source_serves_history_and_the_receipt_without_admitting_codex_writes() -> io::Result<()> {
    use kraken::codex_handoff_store::{Fences, Transfer};

    let scratch = Scratch(Path::new("/tmp").canonicalize()?.join(new_session_id()?));
    fs::DirBuilder::new().mode(0o700).create(&scratch.0)?;
    let workspace = scratch.0.join("workspace");
    let profile = scratch.0.join("profile");
    let socket = scratch.0.join("owner.sock");
    fs::create_dir(&workspace)?;
    fs::create_dir(&profile)?;
    fs::write(workspace.join("recovery-case"), "fenced-release")?;
    let thread = new_session_id()?;
    let start = || -> io::Result<FixtureChild> {
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/codex_recovery.py");
        let mut command = Command::new(env!("CARGO_BIN_EXE_kraken-server"));
        command.arg("--workspace").arg(&workspace).arg("--control-socket").arg(&socket)
            .arg("--codex").arg(fixture).env("CODEX_HOME", &profile)
            .env("KRAKEN_FIXTURE_THREAD_ID", &thread);
        provider_environment::require_isolation(&mut command, &workspace)?;
        Ok(FixtureChild(command.spawn()?))
    };
    let hello = || wait(|| match call(&socket, Operation::OwnerHello { workspace: workspace.clone() }) {
        Ok(Reply::Hello { engine }) => Some(engine),
        _ => None,
    });
    let submit = |epoch: &str| -> io::Result<Reply> {
        let id = new_session_id()?;
        let reply = call(&socket, Operation::Submit { engine: epoch.into(), submission: Submission {
            request_id: id.clone(), workspace: workspace.clone(), thread: thread.clone(),
            text: "A fixture prompt".into(), model: None, effort: None, service_tier: None,
        } })?;
        Ok(settled(&socket, epoch, &id, reply))
    };
    let mut owner = start()?;
    let original = hello();
    assert_eq!(submit(&original)?, Reply::Accepted);
    let journal = socket.with_added_extension("codex-turns.json");
    assert!(journal.exists());
    owner.0.kill()?;
    owner.0.wait()?;

    // Model a crash after the fence is durable, with an older turn journal still on disk.
    let transfer = Transfer {
        thread: thread.clone(), id: new_session_id()?, provider: "openai".into(),
        source_workspace: workspace.clone(), source_epoch: original.clone(),
        destination_owner: "fixture-destination".into(), destination_workspace: "/destination".into(),
        destination_epoch: new_session_id()?, manifest_sha256: [9; 32], destination_key: None, control: None,
    };
    let receipt = Fences::for_profile(&profile).commit(transfer.clone())?;
    let _replacement = start()?;
    let replacement = hello();
    assert_ne!(replacement, original);
    let status = |engine: String, transfer| call(&socket, Operation::CodexChatReleaseStatus {
        engine, workspace: workspace.clone(), transfer,
    });
    assert_eq!(status(original, transfer.clone())?, Reply::EngineChanged);
    assert_eq!(status(replacement.clone(), transfer.clone())?, Reply::CodexChatReleased { receipt });
    assert_eq!(status(replacement.clone(), Transfer { manifest_sha256: [8; 32], ..transfer })?, Reply::UnknownRequest);
    assert_eq!(submit(&replacement)?, Reply::Unavailable);
    assert!(matches!(call(&socket, Operation::History {
        engine: replacement, workspace, thread, cursor: None,
    })?, Reply::History { .. }));
    let log = fs::read_to_string(scratch.0.join("workspace/requests.log"))?;
    assert_eq!(log.lines().filter(|line| *line == "submit").count(), 1, "{log}");
    assert_eq!(log.lines().filter(|line| *line == "resume").count(), 1, "{log}");
    assert!(!log.contains("read-recovery") && !log.contains("attach-recovery"), "{log}");
    Ok(())
}

#[test]
fn source_checks_a_loaded_writer_before_and_after_it_takes_exclusive_admission() -> io::Result<()> {
    use kraken::codex_handoff_store::Transfer;
    use kraken::desktop_bridge::chat_import::export_chat;
    use std::io::Read;

    let scratch = Scratch(Path::new("/tmp").canonicalize()?.join(new_session_id()?));
    fs::DirBuilder::new().mode(0o700).create(&scratch.0)?;
    let workspace = scratch.0.join("workspace");
    let profile = scratch.0.join("profile");
    let socket = scratch.0.join("owner.sock");
    let thread = new_session_id()?;
    fs::create_dir(&workspace)?;
    fs::create_dir_all(profile.join("sessions"))?;
    fs::write(workspace.join("recovery-case"), "confirmed-release")?;
    fs::write(workspace.join("unrelated-thread"), new_session_id()?)?;
    let rollout = profile.join("sessions").join(format!("rollout-fixture-{thread}.jsonl"));
    let header = serde_json::json!({"type":"session_meta", "payload":{
        "id":thread, "model_provider":"openai", "cwd":workspace, "cli_version":"0.170.0",
    }});
    fs::write(&rollout, format!("{header}\n"))?;
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/codex_recovery.py");
    let mut command = Command::new(env!("CARGO_BIN_EXE_kraken-server"));
    command.arg("--workspace").arg(&workspace).arg("--control-socket").arg(&socket)
        .arg("--codex").arg(fixture).env("CODEX_HOME", &profile).env("KRAKEN_FIXTURE_THREAD_ID", &thread);
    provider_environment::require_isolation(&mut command, &workspace)?;
    let _owner = FixtureChild(command.spawn()?);
    let epoch = wait(|| match call(&socket, Operation::OwnerHello { workspace: workspace.clone() }) {
        Ok(Reply::Hello { engine }) => Some(engine),
        _ => None,
    });
    let request_id = new_session_id()?;
    let submission = call(&socket, Operation::Submit { engine: epoch.clone(), submission: Submission {
        request_id: request_id.clone(), workspace: workspace.clone(), thread: thread.clone(),
        text: "Finish the fixture turn".into(), model: None, effort: None, service_tier: None,
    } })?;
    assert_eq!(settled(&socket, &epoch, &request_id, submission), Reply::Accepted);
    wait(|| match call(&socket, Operation::Inspect { engine: epoch.clone(), workspace: workspace.clone(), thread: thread.clone() }) {
        Ok(Reply::NativeView { view }) if view.outcome.as_deref() == Some("completed") => Some(()),
        _ => None,
    });
    let mut export = export_chat(&socket, epoch.clone(), workspace.clone(), thread.clone())?;
    let mut bytes = Vec::new();
    export.read_to_end(&mut bytes)?;
    assert_eq!(bytes, fs::read(&rollout)?);
    let transfer = Transfer {
        thread, id: new_session_id()?, provider: "openai".into(), source_workspace: workspace.clone(),
        source_epoch: epoch.clone(), destination_owner: "fixture-destination".into(),
        destination_workspace: "/destination".into(), destination_epoch: new_session_id()?, manifest_sha256: export.manifest.digest()?, destination_key: None, control: None,
    };
    let commit = || call(&socket, Operation::CommitCodexChatRelease {
        engine: epoch.clone(), workspace: workspace.clone(), transfer: transfer.clone(),
    });
    let trace_path = workspace.join("requests.log");
    for state in ["selected-active", "unrelated-active", "selected-queued"] {
        let marker = workspace.join(state);
        fs::write(&marker, "")?;
        assert_eq!(commit()?, Reply::Busy, "{state}");
        assert_eq!(call(&socket, Operation::CodexChatReleaseStatus {
            engine: epoch.clone(), workspace: workspace.clone(), transfer: transfer.clone(),
        })?, Reply::UnknownRequest);
        fs::remove_file(marker)?;
    }
    let previous = fs::read_to_string(&trace_path)?.len();
    let reply = commit()?;
    let trace = fs::read_to_string(workspace.join("requests.log"))?;
    assert!(matches!(&reply, Reply::CodexChatReleased { receipt } if receipt.transfer == transfer), "{reply:?}\n{trace}");
    assert_eq!(trace[previous..].lines().filter(|line| *line == "loaded-for-release").count(), 2, "{trace}");
    Ok(())
}

#[test]
fn transferred_workspace_gets_its_own_chat_owner() -> io::Result<()> {
    use kraken::desktop_bridge::workspace_transfer::Owner;

    let scratch = Scratch(Path::new("/tmp").canonicalize()?.join(format!("kt-{}", new_session_id()?)));
    fs::DirBuilder::new().mode(0o700).create(&scratch.0)?;
    let source = scratch.0.join("source");
    let destination = scratch.0.join("destination");
    let source_socket = scratch.0.join("source.sock");
    let destination_socket = scratch.0.join("destination.sock");
    fs::create_dir(&source)?;
    fs::create_dir(&destination)?;
    let git = |args: &[&str]| {
        let output = Command::new("/usr/bin/git").current_dir(&source).args(args).output().unwrap();
        assert!(output.status.success(), "{args:?}: {}", String::from_utf8_lossy(&output.stderr));
    };
    git(&["init", "-b", "copy-fixture"]);
    fs::write(source.join("tracked"), "base\n")?;
    git(&["add", "tracked"]);
    git(&["-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid", "commit", "-m", "Base"]);
    fs::write(source.join("tracked"), "staged\n")?;
    git(&["add", "tracked"]);
    fs::write(source.join("tracked"), "working\n")?;

    let start = |workspace: &Path, socket: &Path| -> io::Result<FixtureChild> {
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
        let mut command = Command::new(env!("CARGO_BIN_EXE_kraken-server"));
        command.arg("--workspace").arg(workspace).arg("--control-socket").arg(socket)
            .arg("--codex").arg(fixtures.join("fake_server.py"))
            .arg("--claude").arg(fixtures.join("fake_claude.py"));
        provider_environment::require_isolation(&mut command, workspace)?;
        Ok(FixtureChild(command.spawn()?))
    };
    let hello = |socket: &Path, workspace: &Path| {
        match call(socket, Operation::OwnerHello { workspace: workspace.to_path_buf() }).ok()? {
            Reply::Hello { engine } => Some(engine),
            _ => None,
        }
    };
    let _source_process = start(&source, &source_socket)?;
    let destination_process = start(&destination, &destination_socket)?;
    let source_epoch = wait(|| hello(&source_socket, &source));
    let destination_epoch = wait(|| hello(&destination_socket, &destination));
    let from = Owner { socket: &source_socket, workspace: &source, engine: &source_epoch };
    let to = Owner { socket: &destination_socket, workspace: &destination, engine: &destination_epoch };
    let prepared = from.prepare(vec![])?;
    let receipt = prepared.id().to_owned();
    assert!(to.open_published("copy", &receipt).is_err());
    let copy = prepared.stage(&to, "copy")?.publish()?;
    assert!(to.open_published("copy", &"f".repeat(64)).is_err());
    let (moved, socket) = to.open_published("copy", &receipt)?;
    assert_eq!(moved, copy);
    let opened_epoch = hello(&socket, &copy).expect("copied workspace has a running owner");
    assert_ne!(opened_epoch, destination_epoch);
    assert!(hello(&socket, &destination).is_none());
    assert!(hello(&destination_socket, &copy).is_none());
    assert_eq!(hello(&source_socket, &source).as_deref(), Some(source_epoch.as_str()));
    assert_eq!(to.open_published("copy", &receipt)?, (copy.clone(), socket.clone()));
    assert!(matches!(call(&socket, Operation::GitStatus { engine: opened_epoch, workspace: copy.clone() })?,
        Reply::GitStatus { result: Ok(status) } if status.contains("MM tracked")));
    assert_eq!(fs::read_to_string(copy.join("tracked"))?, "working\n");
    assert_eq!(fs::read_to_string(source.join("tracked"))?, "working\n");
    drop(destination_process);
    wait(|| (!socket.exists()).then_some(()));
    assert_eq!(hello(&source_socket, &source).as_deref(), Some(source_epoch.as_str()));
    Ok(())
}

#[test]
fn chat_owner_reports_exact_turn_outcomes_after_switching_chats() -> io::Result<()> {
    let scratch = Scratch(Path::new("/tmp").canonicalize()?.join(format!("kraken-notice-{}", new_session_id()?)));
    fs::DirBuilder::new().mode(0o700).create(&scratch.0)?;
    let workspace = scratch.0.join("workspace");
    let config = scratch.0.join("claude");
    let socket = scratch.0.join("owner.sock");
    fs::create_dir(&workspace)?;
    fs::create_dir(&config)?;
    fs::write(config.join("signed-in"), [])?;
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let mut command = Command::new(env!("CARGO_BIN_EXE_kraken-server"));
    command.arg("--workspace").arg(&workspace).arg("--control-socket").arg(&socket)
        .arg("--codex").arg(fixtures.join("fake_server.py")).arg("--claude").arg(fixtures.join("fake_claude.py"))
        .env("CLAUDE_CONFIG_DIR", &config);
    provider_environment::require_isolation(&mut command, &workspace)?;
    let mut owner = FixtureChild(command.spawn()?);
    let epoch = wait(|| {
        assert!(owner.0.try_wait().unwrap().is_none(), "owner stopped at startup");
        match call(&socket, Operation::OwnerHello { workspace: workspace.clone() }) {
            Ok(Reply::Hello { engine }) => Some(engine),
            _ => None,
        }
    });
    let id = new_session_id()?;
    let created = call(&socket, Operation::Create {
        engine: epoch.clone(), request_id: id.clone(), workspace: workspace.clone(), vendor: NativeVendor::Anthropic,
    })?;
    let Reply::Created { thread } = settled(&socket, &epoch, &id, created) else { panic!("missing Claude chat") };
    let viewer = Engine::attach_owner(socket.clone(), workspace.clone())?;
    let resume = |chat: &str| {
        viewer.send(Action::Resume(chat.into())).unwrap();
        wait(|| match viewer.events.try_recv() {
            Ok(Event::Attached(id)) if id == chat => Some(()),
            Ok(Event::BackgroundTurnNotice { .. }) => panic!("replayed terminal notice"),
            Ok(Event::Finished(message)) => panic!("could not reopen {chat}: {message}"),
            _ => None,
        });
    };
    let release = workspace.join("release-claude-sidebar");
    for (prompt, expected) in [("Hold the Claude sidebar turn", TurnNotice::Completed),
        ("Fail the Claude sidebar turn", TurnNotice::Failed)]
    {
        let request_id = new_session_id()?;
        let reply = call(&socket, Operation::Submit { engine: epoch.clone(), submission: Submission {
            request_id: request_id.clone(), workspace: workspace.clone(), thread: thread.clone(),
            text: prompt.into(), model: None, effort: None, service_tier: None,
        } })?;
        assert_eq!(settled(&socket, &epoch, &request_id, reply), Reply::Accepted);
        resume(&thread);
        wait(|| matches!(viewer.events.try_recv(), Ok(Event::TurnAccepted { thread: id }) if id == thread).then_some(()));
        resume("fixture-thread");
        fs::write(&release, [])?;
        wait(|| match viewer.events.try_recv() {
            Ok(Event::BackgroundTurnNotice { thread: id, notice }) => {
                assert_eq!(id, thread);
                assert_eq!(notice, expected);
                Some(())
            }
            _ => None,
        });
        fs::remove_file(&release)?;
    }
    resume(&thread);
    wait(|| match viewer.events.try_recv() {
        Ok(Event::OwnerRunningChats(running)) if running.is_empty() => Some(()),
        Ok(Event::BackgroundTurnNotice { .. } | Event::TurnFinished { notice: Some(_), .. }) => {
            panic!("reported an old terminal result after reattaching")
        }
        _ => None,
    });
    viewer.stop();
    Ok(())
}

#[derive(Serialize, Deserialize)]
struct OpenChat {
    engine: String,
    submission: Submission,
    view: NativeView,
    queue_request: String,
}

impl OpenChat {
    fn inspect(&self, socket: &Path) -> NativeView {
        let reply = call(
            socket,
            Operation::Inspect {
                engine: self.engine.clone(),
                thread: self.submission.thread.clone(),
                workspace: self.submission.workspace.clone(),
            },
        )
        .unwrap();
        let Reply::NativeView { view } = reply else {
            panic!("unexpected Inspect reply: {reply:?}")
        };
        view
    }

    fn goal(&self, socket: &Path, change: Option<NativeGoalChange>) -> NativeGoal {
        let reply = call(
            socket,
            Operation::Goal {
                engine: self.engine.clone(),
                thread: self.submission.thread.clone(),
                workspace: self.submission.workspace.clone(),
                change,
            },
        )
        .unwrap();
        let Reply::Goal { goal: Some(goal) } = reply else {
            panic!("unexpected goal reply: {reply:?}")
        };
        goal
    }

    fn queue(&self, socket: &Path) -> Reply {
        let reply = call(
            socket,
            Operation::Followup {
                engine: self.engine.clone(),
                request_id: self.queue_request.clone(),
                thread: self.submission.thread.clone(),
                workspace: self.submission.workspace.clone(),
                turn_id: self.view.turn_id.clone().unwrap(),
                text: "Review the queued fixture next.".into(),
                attachments: Vec::new(),
                mode: Followup::Queue,
            },
        )
        .unwrap();
        settled(socket, &self.engine, &self.queue_request, reply)
    }
}

fn history(
    socket: &Path, engine: &str, workspace: &Path, thread: &str, cursor: Option<String>,
) -> Reply {
    call(socket, Operation::History {
        engine: engine.to_owned(),
        thread: thread.to_owned(),
        workspace: workspace.to_owned(),
        cursor,
    }).unwrap()
}

#[track_caller]
fn page(reply: Reply) -> NativeHistoryPage {
    let Reply::History { page } = reply else { panic!("unexpected history reply: {reply:?}") };
    page
}

fn settled(socket: &Path, engine: &str, id: &str, first: Reply) -> Reply {
    if first != Reply::Pending {
        return first;
    }
    wait(|| {
        let reply = call(
            socket,
            Operation::Receipt {
                engine: engine.into(),
                request_id: id.into(),
            },
        )
        .unwrap();
        (reply != Reply::Pending).then_some(reply)
    })
}

#[test]
fn owner_restores_a_stream_only_claude_task_notice_after_restart() -> io::Result<()> {
    let scratch = Scratch(Path::new("/tmp").canonicalize()?.join(new_session_id()?));
    fs::DirBuilder::new().mode(0o700).create(&scratch.0)?;
    let workspace = scratch.0.join("workspace");
    let socket = scratch.0.join("owner.sock");
    let claude = scratch.0.join("claude");
    fs::create_dir(&workspace)?;
    fs::create_dir(&claude)?;
    fs::write(claude.join("signed-in"), [])?;
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let launch = || -> io::Result<(FixtureChild, String)> {
        let mut command = Command::new(env!("CARGO_BIN_EXE_kraken-server"));
        command.arg("--workspace").arg(&workspace).arg("--control-socket").arg(&socket)
            .arg("--codex").arg(fixtures.join("fake_server.py"))
            .arg("--claude").arg(fixtures.join("fake_claude.py"))
            .env("CLAUDE_CONFIG_DIR", &claude);
        provider_environment::require_isolation(&mut command, &workspace)?;
        let owner = FixtureChild(command.spawn()?);
        let engine = wait(|| match call(&socket, Operation::Hello) {
            Ok(Reply::Hello { engine }) => Some(engine),
            _ => None,
        });
        Ok((owner, engine))
    };
    let (owner, engine) = launch()?;
    let id = new_session_id()?;
    let created = call(&socket, Operation::Create {
        engine: engine.clone(), request_id: id.clone(), workspace: workspace.clone(),
        vendor: NativeVendor::Anthropic,
    })?;
    let Reply::Created { thread } = settled(&socket, &engine, &id, created) else {
        panic!("missing Claude chat");
    };
    let id = new_session_id()?;
    let submitted = call(&socket, Operation::Submit {
        engine: engine.clone(),
        submission: Submission {
            request_id: id.clone(), thread: thread.clone(), workspace: workspace.clone(),
            text: "Check the stream-only monitor fixture.".into(),
            model: None, effort: None, service_tier: None,
        },
    })?;
    assert_eq!(settled(&socket, &engine, &id, submitted), Reply::Accepted);
    wait(|| match call(&socket, Operation::Inspect {
        engine: engine.clone(), thread: thread.clone(), workspace: workspace.clone(),
    }) {
        Ok(Reply::NativeView { view }) if !view.running && view.outcome.as_deref() == Some("completed") => Some(()),
        _ => None,
    });
    let session = kraken::claude_store::session_id(&thread).unwrap();
    let file = kraken::claude_store::session_file(&claude.join("projects"), &workspace, session);
    let notice = "The build monitor stopped when the previous session ended.";
    assert!(!fs::read_to_string(&file)?.contains(notice));
    drop(owner);

    let (_owner, restarted) = launch()?;
    assert_ne!(engine, restarted);
    let check = || {
        let saved = page(history(&socket, &restarted, &workspace, &thread, None));
        assert_eq!(saved.entries.iter().filter(|entry| {
            entry.role == "Background task stopped" && entry.text == notice
        }).count(), 1);
        assert!(saved.entries.iter().any(|entry| entry.text == "The current turn continued after the monitor stopped."));
    };
    check();
    let provider_copy = serde_json::json!({
        "type":"system", "subtype":"task_notification", "status":"stopped", "summary":notice,
        "uuid":"6f89db49-ad8e-46aa-b65e-f451e5837b34", "cwd":workspace, "sessionId": session,
    });
    use std::io::Write;
    writeln!(fs::OpenOptions::new().append(true).open(&file)?, "{provider_copy}")?;
    check();

    let viewer = Engine::attach_owner(socket.clone(), workspace.clone())?;
    viewer.send(Action::Resume(thread.clone())).unwrap();
    wait(|| match viewer.events.try_recv() {
        Ok(Event::History { thread: id, page, .. }) if id == thread => {
            assert!(page.entries().any(|entry| {
                entry.role.label() == "Background task stopped" && entry.text.as_str() == notice
            }));
            Some(())
        }
        _ => None,
    });
    viewer.stop();
    Ok(())
}

#[test]
fn chat_owner_reconciles_the_exact_codex_turn_after_worker_exit() -> io::Result<()> {
    for (case, expected) in [
        ("completed", Some("completed")),
        ("interrupted", Some("interrupted")),
        ("failed", Some("failed")),
        ("stopped", Some("stopped")),
        ("active", None),
        ("completion-race", Some("completed")),
        ("missing", Some("unknown")),
        ("conflict", Some("unknown")),
        ("notice-conflict", Some("unknown")),
        ("workspace-mismatch", Some("unknown")),
        ("account-changed", Some("unknown")),
        ("exhausted", Some("unknown")),
    ] {
        let scratch = Scratch(Path::new("/tmp").canonicalize()?.join(format!("kraken-recovery-{}", new_session_id()?)));
        fs::DirBuilder::new().mode(0o700).create(&scratch.0)?;
        let workspace = scratch.0.join("workspace");
        let socket = scratch.0.join("owner.sock");
        fs::create_dir(&workspace)?;
        fs::write(workspace.join("recovery-case"), case)?;
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/codex_recovery.py");
        let mut server = Command::new(env!("CARGO_BIN_EXE_kraken-server"));
        server.args(["--workspace", workspace.to_str().unwrap(), "--control-socket", socket.to_str().unwrap(),
            "--codex", fixture.to_str().unwrap()]);
        provider_environment::require_isolation(&mut server, &workspace)?;
        let _owner = FixtureChild(server.spawn()?);
        let epoch = wait(|| match call(&socket, Operation::OwnerHello { workspace: workspace.clone() }) {
            Ok(Reply::Hello { engine }) => Some(engine),
            _ => None,
        });
        let submit = |text: &str| -> io::Result<Reply> {
            let request_id = new_session_id()?;
            let reply = call(&socket, Operation::Submit { engine: epoch.clone(), submission: Submission {
                request_id: request_id.clone(), workspace: workspace.clone(), thread: "fixture-thread".into(),
                text: text.into(), model: None, effort: None, service_tier: None,
            } })?;
            Ok(settled(&socket, &epoch, &request_id, reply))
        };
        let inspect = || {
            let reply = call(&socket, Operation::Inspect {
                engine: epoch.clone(), thread: "fixture-thread".into(), workspace: workspace.clone(),
            }).unwrap();
            let Reply::NativeView { view } = reply else { panic!("{case}: {reply:?}") };
            view
        };
        assert_eq!(submit("Original accepted turn")?, Reply::Accepted, "{case}");
        wait(|| { let view = inspect(); (view.turn_id.as_deref() == Some("initial-turn") && view.interaction.is_some()).then_some(()) });
        if case == "stopped" {
            let id = new_session_id()?;
            let stopped = call(&socket, Operation::Stop {
                engine: epoch.clone(), request_id: id.clone(), thread: "fixture-thread".into(),
                workspace: workspace.clone(), turn_id: "initial-turn".into(),
            })?;
            assert_eq!(settled(&socket, &epoch, &id, stopped), Reply::Accepted);
            wait(|| fs::read_to_string(workspace.join("requests.log")).ok()?.contains("stop\n").then_some(()));
        }
        let workers = || -> Vec<(i32, f64)> {
            fs::read_to_string(workspace.join("workers.jsonl")).unwrap().lines()
                .map(|line| serde_json::from_str(line).unwrap()).collect()
        };
        assert_eq!(unsafe { libc::kill(workers()[0].0, libc::SIGKILL) }, 0, "{case}");
        wait(|| inspect().recovering.then_some(()));
        let recovering = inspect();
        assert!(recovering.running && recovering.interaction.is_none() && recovering.turn_id.is_none(), "{case}: {recovering:?}");
        assert_eq!(submit("Unsaved draft must stay unsent")?, Reply::Busy, "{case}");
        let settled_view = wait(|| {
            let view = inspect();
            (!view.recovering && match expected {
                Some(expected) => !view.running && view.outcome.as_deref() == Some(expected),
                None => view.running && view.turn_id.as_deref() == Some("initial-turn"),
            }).then_some(view)
        });
        assert!(settled_view.interaction.is_none(), "{case}: stale approval");
        let log = fs::read_to_string(workspace.join("requests.log"))?;
        assert_eq!(log.lines().filter(|line| *line == "submit").count(), 1, "{case}: {log}");
        assert!(!log.contains("approval-reply"), "{case}: {log}");
        if case == "exhausted" {
            let launched = workers();
            assert_eq!(launched.len(), 4);
            assert!(launched.windows(2).zip([0.20, 0.9, 3.9]).all(|(pair, delay)| pair[1].1 - pair[0].1 >= delay));
            thread::sleep(Duration::from_millis(300));
            assert_eq!(workers().len(), 4);
        } else {
            assert_eq!(workers().len(), 2, "{case}");
        }
    }
    Ok(())
}

#[test]
fn replacement_owner_recovers_the_durable_codex_turn_without_submitting_again() -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    for (case, expected) in [
        ("interrupted", Some("interrupted")),
        ("completed", Some("completed")),
        ("previously-completed", Some("completed")),
        ("previously-interrupted", Some("interrupted")),
        ("active", None),
        ("stopped", Some("stopped")),
        ("active-stopped", Some("stopped")),
        ("account-changed", Some("unknown")),
        ("wrong-thread-workspace", Some("unknown")),
        ("malformed", None),
    ] {
        let scratch = Scratch(Path::new("/tmp").canonicalize()?.join(format!("kraken-journal-{}", new_session_id()?)));
        fs::DirBuilder::new().mode(0o700).create(&scratch.0)?;
        let workspace = scratch.0.join("workspace");
        let socket = scratch.0.join("owner.sock");
        let journal = socket.with_added_extension("codex-turns.json");
        let worker_log = workspace.join("workers.jsonl");
        fs::create_dir(&workspace)?;
        fs::write(workspace.join("recovery-case"), case)?;
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/codex_recovery.py");
        let spawn = || -> io::Result<FixtureChild> {
            let mut server = Command::new(env!("CARGO_BIN_EXE_kraken-server"));
            server.arg("--workspace").arg(&workspace).arg("--control-socket").arg(&socket).arg("--codex").arg(&fixture);
            provider_environment::require_isolation(&mut server, &workspace)?;
            Ok(FixtureChild(server.spawn()?))
        };
        let hello = || wait(|| match call(&socket, Operation::OwnerHello { workspace: workspace.clone() }) {
            Ok(Reply::Hello { engine }) => Some(engine),
            _ => None,
        });
        let inspect = |epoch: &str| {
            let reply = call(&socket, Operation::Inspect { engine: epoch.into(), thread: "fixture-thread".into(),
                workspace: workspace.clone() }).unwrap();
            let Reply::NativeView { view } = reply else { panic!("{case}: {reply:?}") };
            view
        };

        let mut owner = spawn()?;
        let epoch = hello();
        if case == "interrupted" {
            let mut duplicate = spawn()?;
            assert!(!wait(|| duplicate.0.try_wait().unwrap()).success());
            assert_eq!(fs::read_to_string(&worker_log)?.lines().count(), 1);
        }
        let request = new_session_id()?;
        let reply = call(&socket, Operation::Submit { engine: epoch.clone(), submission: Submission {
            request_id: request.clone(), workspace: workspace.clone(), thread: "fixture-thread".into(),
            text: "Original accepted turn".into(), model: None, effort: None, service_tier: None,
        } })?;
        assert_eq!(settled(&socket, &epoch, &request, reply), Reply::Accepted, "{case}");
        let journal_contents = || -> serde_json::Value {
            serde_json::from_slice(&fs::read(&journal).unwrap()).unwrap()
        };
        let admitted = journal_contents();
        assert_eq!(fs::metadata(&journal)?.permissions().mode() & 0o777, 0o600);
        assert_eq!(admitted["turns"][0]["turn"], "initial-turn");
        assert!(!admitted.to_string().contains("Original accepted turn"));
        if let Some(outcome) = case.strip_prefix("previously-") {
            wait(|| (inspect(&epoch).outcome.as_deref() == Some(outcome)).then_some(()));
            assert_eq!(journal_contents()["turns"][0]["outcome"], outcome);
            assert_eq!(journal_contents()["turns"][0]["stop_requested"], false);
        } else {
            wait(|| inspect(&epoch).interaction.is_some().then_some(()));
        }
        if matches!(case, "stopped" | "active-stopped") {
            let stop_id = new_session_id()?;
            let result = call(&socket, Operation::Stop { engine: epoch.clone(), request_id: stop_id.clone(),
                thread: "fixture-thread".into(), workspace: workspace.clone(), turn_id: "initial-turn".into(),
            })?;
            assert_eq!(settled(&socket, &epoch, &stop_id, result), Reply::Accepted);
            wait(|| fs::read_to_string(workspace.join("requests.log")).ok()?.contains("stop\n").then_some(()));
            assert_eq!(journal_contents()["turns"][0]["stop_requested"], true);
        }
        owner.0.kill()?;
        assert!(!owner.0.wait()?.success());
        assert!(socket.exists(), "the killed owner must leave its stale socket");
        if case == "malformed" {
            fs::write(&journal, b"{truncated journal")?;
        }

        let _replacement = spawn()?;
        let new_epoch = hello();
        assert_ne!(new_epoch, epoch);
        assert_eq!(call(&socket, Operation::Receipt { engine: epoch, request_id: request })?, Reply::EngineChanged);
        let result = wait(|| {
            let view = inspect(&new_epoch);
            (!view.recovering && match expected {
                Some(outcome) => view.recovered && !view.running && view.outcome.as_deref() == Some(outcome),
                None if case == "active" => view.recovered && view.running && view.turn_id.as_deref() == Some("initial-turn"),
                None => !view.recovered && !view.running && view.outcome.is_none(),
            }).then_some(view)
        });
        assert!(result.interaction.is_none(), "{case}: stale approval");
        let log = fs::read_to_string(workspace.join("requests.log"))?;
        assert_eq!(log.lines().filter(|line| *line == "submit").count(), 1, "{case}: {log}");
        assert!(!log.contains("approval-reply"), "{case}: {log}");
        if case.starts_with("previously-") || matches!(case, "account-changed" | "wrong-thread-workspace" | "malformed") {
            assert!(!log.contains("read-recovery"), "{case}: {log}");
        }
        if case == "active-stopped" {
            assert_eq!(log.lines().filter(|line| *line == "stop").count(), 2);
        }
    }
    Ok(())
}

#[test]
fn chat_owner_routes_local_account_changes_and_scopes_the_browser_link() -> io::Result<()> {
    let scratch = Scratch(Path::new("/tmp").canonicalize()?.join(format!("kraken-accounts-{}", new_session_id()?)));
    fs::DirBuilder::new().mode(0o700).create(&scratch.0)?;
    let workspace = scratch.0.join("workspace");
    let claude = scratch.0.join("claude");
    let socket = scratch.0.join("owner.sock");
    fs::create_dir(&workspace)?;
    fs::create_dir(&claude)?;
    fs::write(workspace.join(".fixture-codex-signed-out"), [])?;
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let start = || -> io::Result<(FixtureChild, String)> {
        let mut server = Command::new(env!("CARGO_BIN_EXE_kraken-server"));
        server
            .arg("--workspace").arg(&workspace).arg("--control-socket").arg(&socket)
            .arg("--codex").arg(fixtures.join("fake_server.py"))
            .arg("--claude").arg(fixtures.join("fake_claude.py"))
            .env("CLAUDE_CONFIG_DIR", &claude)
            .env("KRAKEN_OWNER_ACCOUNTS_FIXTURE", "1");
        provider_environment::require_isolation(&mut server, &workspace)?;
        let owner = FixtureChild(server.spawn()?);
        let epoch = wait(|| match call(&socket, Operation::OwnerHello { workspace: workspace.clone() }) {
            Ok(Reply::Hello { engine }) => Some(engine),
            _ => None,
        });
        Ok((owner, epoch))
    };
    let (owner, epoch) = start()?;
    let view = |codex: Option<&str>, claude: Option<&str>| {
        let reply = call(&socket, Operation::OwnerAccounts {
            engine: epoch.clone(), workspace: workspace.clone(),
            codex_request: codex.map(str::to_owned), claude_request: claude.map(str::to_owned),
        }).unwrap();
        let Reply::OwnerAccounts { view } = reply else { panic!("owner account read failed") };
        view
    };
    let change = |target: &Path, id: &str, change| {
        let reply = call(&socket, Operation::ChangeOwnerAccount {
            engine: epoch.clone(), workspace: target.to_owned(), request_id: id.into(), change,
        }).unwrap();
        settled(&socket, &epoch, id, reply)
    };
    let accept = |command| {
        let id = new_session_id().unwrap();
        assert_eq!(change(&workspace, &id, command), Reply::Accepted);
        id
    };
    wait(|| {
        let status = view(None, None).status;
        (status.codex == ProviderAccount::SignedOut && status.claude == ProviderAccount::SignedOut).then_some(())
    });
    assert_eq!(change(&scratch.0, &new_session_id()?, OwnerAccountChange::BeginCodexLogin), Reply::WrongWorkspace);
    let login = accept(OwnerAccountChange::BeginCodexLogin);
    wait(|| match view(Some(&login), None).codex {
        Some(AccountProgress::Browser { url }) if url == "https://auth.openai.com/oauth/authorize?fixture=1" => Some(()),
        _ => None,
    });
    assert_eq!(change(&workspace, &login, OwnerAccountChange::BeginCodexLogin), Reply::Accepted);
    let stranger = new_session_id()?;
    let other_view = view(Some(&stranger), None);
    assert!(other_view.status.codex_browser_open && !other_view.status.can_cancel_codex);
    assert_eq!(other_view.codex, None);
    assert_eq!(change(&workspace, &new_session_id()?, OwnerAccountChange::CancelCodexLogin { login: stranger }), Reply::InvalidRequest);
    accept(OwnerAccountChange::CancelCodexLogin { login: login.clone() });
    wait(|| matches!(view(Some(&login), None).codex,
        Some(AccountProgress::Status { message, pending: false }) if message == "Sign-in canceled.").then_some(()));
    let invalid = accept(OwnerAccountChange::BeginCodexLogin);
    wait(|| matches!(view(Some(&invalid), None).codex,
        Some(AccountProgress::Status { message, pending: false }) if message == "App Server did not provide a trusted sign-in link.").then_some(()));
    accept(OwnerAccountChange::BeginCodexLogin);
    wait(|| (view(None, None).status.codex == ProviderAccount::ChatGpt).then_some(()));
    accept(OwnerAccountChange::SignOutCodex);
    wait(|| (view(None, None).status.codex == ProviderAccount::SignedOut).then_some(()));

    let status = accept(OwnerAccountChange::ClaudeStatus);
    wait(|| matches!(view(None, Some(&status)).claude,
        Some(AccountProgress::Status { message, pending: false }) if message == "Claude Code isn't signed in.").then_some(()));
    let hold = claude.join("hold-account-login");
    fs::write(&hold, [])?;
    let claude_login = accept(OwnerAccountChange::SignInClaude);
    wait(|| view(None, Some(&claude_login)).status.can_cancel_claude.then_some(()));
    let pid: i32 = wait(|| fs::read_to_string(claude.join("account-login-pid")).ok()?.parse().ok());
    assert!(pid > 1);
    accept(OwnerAccountChange::CancelClaudeLogin { login: claude_login.clone() });
    wait(|| (unsafe { libc::kill(pid, 0) } == -1).then_some(()));
    wait(|| matches!(view(None, Some(&claude_login)).claude,
        Some(AccountProgress::Status { message, pending: false }) if message == "Cancelled the open Claude sign-in.").then_some(()));
    fs::remove_file(&hold)?;
    assert!(!claude.join("signed-in").exists());
    accept(OwnerAccountChange::SignInClaude);
    wait(|| (view(None, None).status.claude == ProviderAccount::SignedIn).then_some(()));
    accept(OwnerAccountChange::SignOutClaude);
    wait(|| (view(None, None).status.claude == ProviderAccount::SignedOut).then_some(()));
    fs::write(claude.join("fail-account-status"), [])?;
    let failed = accept(OwnerAccountChange::ClaudeStatus);
    wait(|| matches!(view(None, Some(&failed)).claude,
        Some(AccountProgress::Status { message, pending: false }) if message == "Claude Code could not complete the account request.").then_some(()));
    fs::remove_file(claude.join("fail-account-status"))?;

    let pid: i32 = fs::read_to_string(workspace.join(".fixture-codex-pid"))?.parse().unwrap();
    assert!(pid > 1);
    assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
    wait(|| (view(None, None).status.codex == ProviderAccount::Unavailable).then_some(()));
    accept(OwnerAccountChange::RestartCodex);
    wait(|| (view(None, None).status.codex == ProviderAccount::SignedOut).then_some(()));

    drop(owner);
    let (restarted, new_epoch) = start()?;
    assert_ne!(epoch, new_epoch);
    let stale = call(&socket, Operation::ChangeOwnerAccount {
        engine: epoch, workspace: workspace.clone(), request_id: new_session_id()?, change: OwnerAccountChange::BeginCodexLogin,
    })?;
    assert_eq!(stale, Reply::EngineChanged);

    let verify_shutdown = |owner, epoch: String, change, hold: &str, marker: &str| -> io::Result<()> {
        fs::write(claude.join(hold), [])?;
        let id = new_session_id()?;
        let started = call(&socket, Operation::ChangeOwnerAccount {
            engine: epoch.clone(), workspace: workspace.clone(), request_id: id.clone(), change,
        })?;
        assert_eq!(settled(&socket, &epoch, &id, started), Reply::Accepted);
        let pid: i32 = wait(|| fs::read_to_string(claude.join(marker)).ok()?.trim().parse().ok());
        assert!(pid > 1);
        assert_eq!(unsafe { libc::kill(pid, 0) }, 0);
        drop(owner);
        let still_alive = unsafe { libc::kill(pid, 0) } == 0;
        if still_alive {
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
        assert!(!still_alive, "Claude {marker} survived owner shutdown");
        assert!(!socket.exists());
        Ok(())
    };
    fs::remove_file(claude.join("account-login-pid"))?;
    verify_shutdown(restarted, new_epoch, OwnerAccountChange::SignInClaude, "hold-account-login", "account-login-pid")?;
    let (restarted, new_epoch) = start()?;
    verify_shutdown(restarted, new_epoch, OwnerAccountChange::ClaudeStatus, "hold-account-status", "account-status-pid")?;
    Ok(())
}

#[test]
fn chat_owner_projects_effective_settings_and_managed_policy_to_attached_viewers() -> io::Result<()> {
    let scratch = Scratch(Path::new("/tmp").canonicalize()?.join(format!("kraken-settings-{}", new_session_id()?)));
    fs::DirBuilder::new().mode(0o700).create(&scratch.0)?;
    let workspace = scratch.0.join("workspace");
    let claude = scratch.0.join("claude");
    let socket = scratch.0.join("owner.sock");
    let behavior = workspace.join(".fixture-effective-settings");
    let policy_behavior = workspace.join(".fixture-managed-policy");
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    fs::create_dir(&workspace)?;
    fs::create_dir(&claude)?;
    let start = || -> io::Result<(FixtureChild, String)> {
        let mut command = Command::new(env!("CARGO_BIN_EXE_kraken-server"));
        command
            .arg("--workspace").arg(&workspace)
            .arg("--control-socket").arg(&socket)
            .arg("--codex").arg(fixtures.join("fake_server.py"))
            .arg("--claude").arg(fixtures.join("fake_claude.py"))
            .env("CLAUDE_CONFIG_DIR", &claude)
            .env_remove("CODEX_CLIENT_VISUAL_FIXTURE");
        provider_environment::require_isolation(&mut command, &workspace)?;
        let mut owner = FixtureChild(command.spawn()?);
        let epoch = wait(|| {
            assert!(owner.0.try_wait().unwrap().is_none(), "owner stopped at startup");
            match call(&socket, Operation::OwnerHello { workspace: workspace.clone() }) {
                Ok(Reply::Hello { engine }) => Some(engine),
                _ => None,
            }
        });
        Ok((owner, epoch))
    };
    let read = |epoch: &str, target: &Path| {
        call(&socket, Operation::EffectiveSettings { engine: epoch.into(), workspace: target.into() })
    };
    let policy = |epoch: &str, target: &Path| {
        call(&socket, Operation::ManagedPolicy { engine: epoch.into(), workspace: target.into() })
    };
    let mcp = |epoch: &str, target: &Path, thread: Option<&str>| {
        call(&socket, Operation::McpServers { engine: epoch.into(), workspace: target.into(), thread: thread.map(str::to_owned) })
    };
    let profiles = |epoch: &str, target: &Path, thread: &str, profile: Option<&str>| {
        call(&socket, Operation::ChatPermissions {
            engine: epoch.into(), workspace: target.to_owned(), thread: thread.into(), profile: profile.map(str::to_owned),
        })
    };
    let (owner, epoch) = start()?;
    let viewer = Engine::attach_owner(socket.clone(), workspace.clone())?;
    let preview = |target: &Path, kind: Inventory, expected_title: &str| {
        viewer.send(Action::InspectInventory {
            workspace: target.into(), kind,
        }).unwrap();
        wait(|| match viewer.events.try_recv() {
            Ok(Event::Preview { title, result }) => {
                assert_eq!(title, expected_title);
                Some(result)
            }
            _ => None,
        })
    };
    let expected = "Model · fixture-model\n\nApproval policy · on-request\n\nAutomatic context compaction · 42000 tokens";
    assert_eq!(read(&epoch, &workspace)?, Reply::EffectiveSettings { text: expected.into() });
    let default_mcp = "Fixture notes · Connection status unavailable\n1 tool\n\nFixture remote calendar · Connection status unavailable · Sign-in required\nTool list unavailable";
    assert_eq!(mcp(&epoch, &workspace, None)?, Reply::McpServers { text: default_mcp.into() });
    assert_eq!(preview(&workspace, Inventory::Mcp, "Codex MCP Servers").unwrap(), default_mcp);
    assert_eq!(mcp(&epoch, &scratch.0, None)?, Reply::WrongWorkspace);
    assert!(preview(&scratch.0, Inventory::Mcp, "Codex MCP Servers").is_err());
    assert_eq!(mcp(&epoch, &workspace, Some("unknown-chat"))?, Reply::Unavailable);
    let catalog = call(&socket, Operation::Catalog {
        engine: epoch.clone(),
        query: ThreadQuery { workspace: workspace.clone(), search: String::new(), archived: false, pinned_only: false, cursor: None },
    })?;
    assert!(matches!(catalog, Reply::Catalog { page } if page.rows.iter().any(|row| row.id == "fixture-thread")));
    viewer.send(Action::Resume("fixture-thread".into())).unwrap();
    let selected_mcp = "Fixture notes · Connected\n1 tool\n\nFixture remote calendar · Sign-in required\nTool list unavailable";
    assert_eq!(preview(&workspace, Inventory::Mcp, "Codex MCP Servers").unwrap(), selected_mcp);
    assert_eq!(mcp(&epoch, &workspace, Some("fixture-thread"))?, Reply::McpServers { text: selected_mcp.into() });
    let mcp_mode = workspace.join(".fixture-mcp-status");
    fs::write(&mcp_mode, "malformed")?;
    assert_eq!(mcp(&epoch, &workspace, None)?, Reply::Unavailable);
    fs::remove_file(&mcp_mode)?;
    assert_eq!(preview(&workspace, Inventory::Settings, "Effective Settings").unwrap(), expected);
    assert_eq!(read(&epoch, &scratch.0)?, Reply::WrongWorkspace);
    assert!(preview(&scratch.0, Inventory::Settings, "Effective Settings").is_err());
    for failure in ["error", "malformed"] {
        fs::write(&behavior, failure)?;
        assert_eq!(read(&epoch, &workspace)?, Reply::Unavailable);
        assert_eq!(preview(&workspace, Inventory::Settings, "Effective Settings").unwrap_err(), "The workspace owner could not read effective Codex settings.");
    }
    fs::remove_file(&behavior)?;
    assert_eq!(policy(&epoch, &workspace)?, Reply::ManagedPolicy {
        text: "Codex reports no managed policy.".into(),
    });
    fs::write(&policy_behavior, "configured")?;
    let Reply::ManagedPolicy { text: managed } = policy(&epoch, &workspace)? else {
        panic!("the attached workspace should see its managed policy");
    };
    assert!(managed.contains("Allowed approval policies · on-request, never"));
    assert!(managed.contains("Allowed sandbox modes · read-only, workspace-write"));
    assert!(managed.contains("Allowed sign-in methods · None"));
    assert!(managed.contains("fixture-write · Blocked"));
    assert!(managed.contains("fast_mode · Off"));
    assert!(!managed.contains("fixture-policy-secret"));
    assert_eq!(preview(&workspace, Inventory::ManagedPolicy, "Managed Policy").unwrap(), managed);
    assert_eq!(policy(&epoch, &scratch.0)?, Reply::WrongWorkspace);
    assert!(preview(&scratch.0, Inventory::ManagedPolicy, "Managed Policy").is_err());
    for failure in ["error", "malformed"] {
        fs::write(&policy_behavior, failure)?;
        assert_eq!(policy(&epoch, &workspace)?, Reply::Unavailable);
        assert_eq!(preview(&workspace, Inventory::ManagedPolicy, "Managed Policy").unwrap_err(),
            "The workspace owner could not read managed Codex policy.");
    }
    fs::write(&policy_behavior, "configured")?;
    let thread = "fixture-permission-profile";
    let Reply::ChatPermissions { result: ChatPermissionsResult::Profiles { profiles: catalog } } =
        profiles(&epoch, &workspace, thread, None)? else { panic!("missing profile catalog") };
    assert_eq!(catalog.iter().map(|profile| (profile.id.as_str(), profile.allowed)).collect::<Vec<_>>(),
        vec![("fixture-read", true), ("fixture-write", false)]);
    assert_eq!(profiles(&epoch, &workspace, thread, Some("fixture-write"))?, Reply::InvalidRequest);
    assert_eq!(profiles(&epoch, &scratch.0, thread, Some("fixture-read"))?, Reply::WrongWorkspace);
    assert_eq!(profiles(&epoch, &workspace, "fixture-foreign-profile", Some("fixture-read"))?, Reply::WrongWorkspace);
    assert_eq!(profiles(&epoch, &workspace, "fixture-active-profile", Some("fixture-read"))?, Reply::Busy);
    let catalog_mode = workspace.join(".fixture-permission-catalog");
    fs::write(&catalog_mode, "restricted")?;
    assert_eq!(profiles(&epoch, &workspace, thread, Some("fixture-read"))?, Reply::InvalidRequest);
    fs::write(&catalog_mode, "malformed")?;
    assert_eq!(profiles(&epoch, &workspace, thread, None)?, Reply::Unavailable);
    assert!(!workspace.join(".fixture-permission-updates").exists());
    fs::remove_file(catalog_mode)?;
    assert_eq!(profiles(&epoch, &workspace, thread, Some("fixture-read"))?,
        Reply::ChatPermissions { result: ChatPermissionsResult::Applied { profile: "fixture-read".into() } });
    assert_eq!(fs::read_to_string(workspace.join(".fixture-permission-updates"))?, "fixture-read\n");
    drop(owner);
    let (_restarted, new_epoch) = start()?;
    assert_ne!(epoch, new_epoch);
    assert_eq!(read(&epoch, &workspace)?, Reply::EngineChanged);
    assert_eq!(read(&new_epoch, &workspace)?, Reply::EffectiveSettings { text: expected.into() });
    assert_eq!(policy(&epoch, &workspace)?, Reply::EngineChanged);
    assert_eq!(mcp(&epoch, &workspace, None)?, Reply::EngineChanged);
    assert_eq!(profiles(&epoch, &workspace, thread, Some("fixture-read"))?, Reply::EngineChanged);
    assert_eq!(policy(&new_epoch, &workspace)?, Reply::ManagedPolicy { text: managed });
    let send_id = new_session_id()?;
    let sent = call(&socket, Operation::Submit {
        engine: new_epoch.clone(), submission: Submission { request_id: send_id.clone(), workspace: workspace.clone(),
            thread: thread.into(), text: "Report fixture turn usage".into(), model: None, effort: None,
 service_tier: None, },
    })?;
    assert_eq!(settled(&socket, &new_epoch, &send_id, sent), Reply::Accepted);
    assert_eq!(fs::read_to_string(workspace.join(".fixture-permission-resumes"))?, "fixture-read\nfixture-read\n");
    assert_eq!(fs::read_to_string(workspace.join(".fixture-permission-updates"))?, "fixture-read\n");
    let usage_viewer = Engine::attach_owner(socket.clone(), workspace.clone())?;
    usage_viewer.send(Action::Resume(thread.into())).unwrap();
    let usage = wait(|| match usage_viewer.events.try_recv() {
        Ok(Event::TurnUsage { thread: selected, usage: Some(usage) }) if selected == thread => Some(usage),
        _ => None,
    });
    assert_eq!(usage, TokenCounts { input: 350, cached_input: 210, output: 24 });
    usage_viewer.stop();
    let mode = workspace.join(".project-settings-fixture");
    fs::write(&mode, "trusted")?;
    let operations = |epoch: &str, target: &Path, edit| call(&socket, Operation::ProjectCodexSettings {
        engine: epoch.into(), workspace: target.to_owned(), edit, include_mcp: true, include_mcp_setup: true, include_plugins: false,
    });
    let view = |reply: Reply| -> ProjectCodexView {
        let Reply::ProjectCodexSettings { result: Ok(view) } = reply else { panic!("expected project settings: {reply:?}") };
        view
    };
    let error = |reply: Reply| -> String {
        let Reply::ProjectCodexSettings { result: Err(error) } = reply else { panic!("expected settings error: {reply:?}") };
        error
    };
    let empty = view(operations(&new_epoch, &workspace, None)?);
    assert_eq!(empty.local, ProjectCodexValues::default());
    assert_eq!(empty.effective.compaction_tokens, Some(64000));
    assert_eq!(empty.allowed_web, vec![WebSearchMode::Disabled, WebSearchMode::Cached]);
    let settings = workspace.join(".codex/config.toml");
    let requested = ProjectCodexValues { model: Some("project-model".into()), web_search: Some(WebSearchMode::Disabled), compaction_tokens: Some(42000) };
    let edit = |revision: &str, values: ProjectCodexValues| Some(ProjectCodexEdit { revision: revision.into(), values, mcp: None, mcp_setup: None, plugin: None });
    assert_eq!(operations(&epoch, &workspace, edit(&empty.revision, requested.clone()))?, Reply::EngineChanged);
    assert_eq!(operations(&new_epoch, &scratch.0, edit(&empty.revision, requested.clone()))?, Reply::WrongWorkspace);
    fs::write(&mode, "untrusted")?;
    assert!(error(operations(&new_epoch, &workspace, edit(&empty.revision, requested.clone()))?).contains("trust"));
    assert!(!settings.exists());
    fs::write(&mode, "trusted")?;
    let mut forbidden = requested.clone();
    forbidden.web_search = Some(WebSearchMode::Live);
    assert!(error(operations(&new_epoch, &workspace, edit(&empty.revision, forbidden))?).contains("policy"));
    assert!(!settings.exists());
    let saved = view(operations(&new_epoch, &workspace, edit(&empty.revision, requested.clone()))?);
    assert!(saved.saved);
    assert_eq!(saved.local, requested);
    assert_eq!(saved.effective, requested);

    let external = "# Workspace maintainer note\nmodel = 'project-model' # preserve this comment\n\n[unrelated]\nvalue = 'original'\n";
    fs::write(&settings, external)?;
    assert!(error(operations(&new_epoch, &workspace, edit(&saved.revision, requested.clone()))?).contains("changed"));
    assert_eq!(fs::read_to_string(&settings)?, external);
    let next = view(operations(&new_epoch, &workspace, None)?);
    let mut updated = requested;
    updated.model = Some("updated-model".into());
    fs::write(&mode, "shadowed")?;
    let verified = view(operations(&new_epoch, &workspace, edit(&next.revision, updated.clone()))?);
    assert_eq!(verified.local, updated);
    assert_eq!(verified.effective.model.as_deref(), Some("higher-precedence-model"));
    let text = fs::read_to_string(&settings)?;
    assert!(text.contains("# Workspace maintainer note") && text.contains("# preserve this comment"));
    assert!(text.contains("[unrelated]\nvalue = 'original'"));

    let foreign = scratch.0.join("foreign-config.toml");
    fs::rename(&settings, &foreign)?;
    std::os::unix::fs::symlink(&foreign, &settings)?;
    assert!(error(operations(&new_epoch, &workspace, edit(&verified.revision, ProjectCodexValues::default()))?).contains("config.toml"));
    assert_eq!(fs::read_to_string(&foreign)?, text);
    fs::remove_file(&settings)?;
    fs::rename(&foreign, &settings)?;
    drop(_restarted);
    let (_final_owner, final_epoch) = start()?;
    let persisted = view(operations(&final_epoch, &workspace, None)?);
    assert_eq!(persisted.local, updated);
    fs::write(&mode, "trusted")?;
    let inherited = view(operations(&final_epoch, &workspace, edit(&persisted.revision, ProjectCodexValues::default()))?);
    assert_eq!(inherited.local, ProjectCodexValues::default());
    assert_eq!(inherited.effective.model.as_deref(), Some("user-default"));
    assert_eq!(inherited.effective.compaction_tokens, Some(64000));
    let text = fs::read_to_string(&settings)?;
    assert!(text.contains("# Workspace maintainer note") && text.contains("# preserve this comment"));
    assert!(text.contains("[unrelated]\nvalue = 'original'"));
    let legacy = call(&socket, Operation::ProjectCodexSettings {
        engine: final_epoch.clone(), workspace: workspace.clone(), edit: None, include_mcp: false, include_mcp_setup: false, include_plugins: false,
    })?;
    assert!(!serde_json::to_string(&legacy)?.contains("mcp_servers"));
    assert_eq!(view(legacy).effective.model, inherited.effective.model);
    let toggle_only = call(&socket, Operation::ProjectCodexSettings {
        engine: final_epoch.clone(), workspace: workspace.clone(), edit: None, include_mcp: true, include_mcp_setup: false, include_plugins: false,
    })?;
    assert!(!serde_json::to_string(&toggle_only)?.contains("mcp_setup_available"));
    assert!(view(toggle_only).mcp_servers.is_some());
    let archive = |state: &ProjectCodexView| {
        state.mcp_servers.as_deref().unwrap().iter().find(|server| server.name == "fixture_archive").unwrap().clone()
    };
    let server = archive(&inherited);
    assert!(server.enabled);
    assert!(!format!("{inherited:?}").contains("fixture-credential"));
    let connection = |state: &ProjectCodexView, server: &str, revision: &str, enabled| {
        Some(ProjectCodexEdit {
            revision: state.revision.clone(), values: state.local.clone(),
            mcp: Some(kraken::engine::ProjectMcpChange { server: server.into(), enabled, revision: revision.into() }),
            mcp_setup: None, plugin: None,
        })
    };
    let reloads = workspace.join(".project-mcp-reloads");
    assert!(error(operations(&final_epoch, &workspace, connection(&inherited, &server.name, "stale", false))?).contains("server changed"));
    assert_eq!(fs::read_to_string(&settings)?, text);
    assert!(!reloads.exists());
    let disable = connection(&inherited, &server.name, &server.revision, false);
    let disabled = view(operations(&final_epoch, &workspace, disable)?);
    assert_eq!(disabled.mcp_saved.as_ref().map(|change| change.enabled), Some(false));
    let server = archive(&disabled);
    assert!(!server.enabled);
    let updated_text = fs::read_to_string(&settings)?;
    assert!(updated_text.contains("[mcp_servers.fixture_archive]\nenabled = false"));
    assert!(updated_text.contains("[unrelated]\nvalue = 'original'"));
    assert_eq!(fs::read_to_string(&reloads)?, "reload\n");
    fs::write(&mode, "mcp-reload-error")?;
    let failed = error(operations(&final_epoch, &workspace, connection(&disabled, &server.name, &server.revision, true))?);
    assert!(failed.contains("Saved") && failed.contains("reload") && !failed.contains("fixture-credential"));
    assert!(fs::read_to_string(&settings)?.contains("enabled = true"));
    fs::write(&mode, "trusted")?;
    let current = view(operations(&final_epoch, &workspace, None)?);
    let server = archive(&current);
    assert!(server.enabled);
    let restored = view(operations(&final_epoch, &workspace, connection(&current, &server.name, &server.revision, true))?);
    assert_eq!(restored.mcp_saved.as_ref().map(|change| change.enabled), Some(true));
    assert_eq!(fs::read_to_string(&reloads)?, "reload\nreload\nreload\n");
    fs::write(&mode, "mcp-shadowed")?;
    let server = archive(&restored);
    let mismatch = error(operations(&final_epoch, &workspace, connection(&restored, &server.name, &server.revision, false))?);
    assert!(mismatch.contains("different effective MCP setting"));
    assert!(fs::read_to_string(&settings)?.contains("enabled = false"));

    use kraken::engine::{ProjectMcpSetup, ProjectMcpTransport};
    fs::write(&mode, "trusted")?;
    let current = view(operations(&final_epoch, &workspace, None)?);
    assert!(current.mcp_setup_available);
    let original = fs::read_to_string(&settings)?;
    let setup = |state: &ProjectCodexView, name: &str, transport| Some(ProjectCodexEdit {
        revision: state.revision.clone(), values: state.local.clone(), mcp: None,
        mcp_setup: Some(ProjectMcpSetup { name: name.into(), transport }), plugin: None,
    });
    let http = |url: &str| ProjectMcpTransport::Http { url: url.into(), bearer_token_env_var: Some("FIXTURE_TOKEN".into()) };
    let endpoint = "https://fixture.example.invalid/mcp?secret=fixture-query";
    assert!(error(operations(&final_epoch, &workspace, setup(&current, "fixture_archive", http(endpoint)))?).contains("already configured"));
    assert!(error(operations(&final_epoch, &workspace, setup(&current, "probe", http("file:///tmp/fixture")))?).contains("HTTP or HTTPS"));
    assert_eq!(operations(&final_epoch, &scratch.0, setup(&current, "probe", http(endpoint)))?, Reply::WrongWorkspace);
    fs::write(&mode, "untrusted")?;
    assert!(error(operations(&final_epoch, &workspace, setup(&current, "probe", http(endpoint)))?).contains("trust"));
    assert_eq!(fs::read_to_string(&settings)?, original);
    fs::write(&mode, "trusted")?;
    let pending = setup(&current, "workspace_http", http(endpoint));
    assert!(!format!("{pending:?}").contains("fixture-query"));
    assert_eq!(call(&socket, Operation::ProjectCodexSettings {
        engine: final_epoch.clone(), workspace: workspace.clone(), edit: pending.clone(), include_mcp: true, include_mcp_setup: false, include_plugins: false,
    })?, Reply::InvalidRequest);
    let added = view(operations(&final_epoch, &workspace, pending)?);
    assert_eq!(added.mcp_added.as_deref(), Some("workspace_http"));
    assert!(!format!("{added:?}").contains("fixture-query"));
    let http_text = fs::read_to_string(&settings)?;
    assert!(http_text.contains("bearer_token_env_var = \"FIXTURE_TOKEN\""));
    assert!(http_text.contains("[unrelated]\nvalue = 'original'"));
    let local_command = || ProjectMcpTransport::Stdio {
        command: "/fixture/local command".into(), args: vec!["two words".into(), "$LITERAL;".into(), "".into()],
    };
    assert!(error(operations(&final_epoch, &workspace, setup(&current, "workspace_stdio", local_command()))?).contains("configuration changed"));
    let configured = view(operations(&final_epoch, &workspace, setup(&added, "workspace_stdio", local_command()))?);
    assert_eq!(configured.mcp_added.as_deref(), Some("workspace_stdio"));
    assert!(fs::read_to_string(&settings)?.contains("args = [\"two words\", \"$LITERAL;\", \"\"]"));
    let reloaded = fs::read_to_string(&reloads)?;
    assert_eq!(reloaded.lines().count(), 6);
    fs::write(&mode, "mcp-setup-shadowed")?;
    let setup_error = error(operations(&final_epoch, &workspace, setup(&configured, "workspace_unverified", http(endpoint)))?);
    assert!(setup_error.contains("Saved") && setup_error.contains("did not confirm the new MCP server"));
    assert!(!setup_error.contains("fixture-query"));
    assert!(fs::read_to_string(&settings)?.contains("[mcp_servers.workspace_unverified]\nenabled = true"));
    viewer.stop();
    Ok(())
}

#[test]
fn chat_owner_can_submit_an_edited_draft_after_a_provider_refusal() -> io::Result<()> {
    let scratch = Scratch(Path::new("/tmp").canonicalize()?.join(format!("kraken-retry-{}", new_session_id()?)));
    fs::DirBuilder::new().mode(0o700).create(&scratch.0)?;
    let workspace = scratch.0.join("workspace");
    fs::create_dir(&workspace)?;
    let image = workspace.join("sample.png");
    let reference = workspace.join("notes.txt");
    fs::write(&image, [])?;
    fs::write(&reference, "Disposable file reference.")?;
    let socket = scratch.0.join("owner.sock");
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let mut command = Command::new(env!("CARGO_BIN_EXE_kraken-server"));
    command
        .arg("--workspace").arg(&workspace)
        .arg("--control-socket").arg(&socket)
        .arg("--codex").arg(fixtures.join("fake_server.py"))
        .arg("--claude").arg(fixtures.join("fake_claude.py"))
        .env("CLAUDE_CONFIG_DIR", scratch.0.join("claude"))
        .env("KRAKEN_COMPOSER_RETRY_FIXTURE", "1")
        .env_remove("CODEX_CLIENT_VISUAL_FIXTURE");
    provider_environment::require_isolation(&mut command, &workspace)?;
    let mut owner = FixtureChild(command.spawn()?);
    let epoch = wait(|| {
        assert!(owner.0.try_wait().unwrap().is_none(), "owner stopped at startup");
        match call(&socket, Operation::OwnerHello { workspace: workspace.clone() }) {
            Ok(Reply::Hello { engine }) => Some(engine),
            _ => None,
        }
    });
    let thread = "fixture-thread";
    let viewer = Engine::attach_owner(socket.clone(), workspace.clone())?;
    viewer.send(Action::Resume(thread.into())).unwrap();
    wait(|| match viewer.events.try_recv() {
        Ok(Event::Attached(id)) if id == thread => Some(()),
        _ => None,
    });
    let send = |text: &str| viewer.send(Action::Send {
        workspace: workspace.clone(),
        prompt: kraken::engine::Prompt { text: text.into(), attachments: vec![image.clone(), reference.clone()] },
        options: TurnOptions::default(),
    }).unwrap();
    let requests_path = workspace.join("composer-retry-inputs.json");
    let requests = || -> Vec<serde_json::Value> {
        serde_json::from_slice(&fs::read(&requests_path).unwrap()).unwrap()
    };
    send("Review the résumé.\nKeep both files for this draft.");
    wait(|| match viewer.events.try_recv() {
        Ok(Event::TurnStartFailed { thread: id, .. }) if id == thread => Some(()),
        Ok(Event::TurnAccepted { .. }) => panic!("the refused draft started a turn"),
        _ => None,
    });
    assert!(requests_path.is_file(), "fixture did not capture the first draft");
    assert_eq!(requests().len(), 1);
    send("Review the résumé.\nRevise only the summary.");
    wait(|| match viewer.events.try_recv() {
        Ok(Event::TurnFinished { thread: id, status, .. }) if id == thread && status == "Ready" => Some(()),
        Ok(Event::TurnStartFailed { message, .. }) => panic!("{message}"),
        _ => None,
    });
    let attempts = requests();
    assert_eq!(attempts.len(), 2);
    assert_eq!(attempts[0][1], attempts[1][1]);
    assert_eq!(attempts[0][2], attempts[1][2]);
    let Reply::History { page } = call(&socket, Operation::History {
        engine: epoch, workspace, thread: thread.into(), cursor: None,
    })? else {
        panic!("missing edited chat history");
    };
    assert_eq!(page.entries.iter().filter(|entry| entry.role == "You").count(), 1);
    let edited = page.entries.iter().find(|entry| {
        entry.text == "Review the résumé.\nRevise only the summary.\nAttachments · notes.txt"
    }).expect("reopened edited prompt with its file reference");
    let saved = edited.saved_prompt.as_ref().unwrap();
    assert_eq!(saved.text, "Review the résumé.\nRevise only the summary.");
    assert_eq!(saved.attachments, [image, reference]);
    assert!(page.entries.iter().any(|entry| entry.text == "The edited draft was accepted."));
    viewer.stop();
    Ok(())
}

#[test]
fn chat_owner_preserves_claude_model_effort_and_explicit_speed() -> io::Result<()> {
    let scratch = Scratch(Path::new("/tmp").canonicalize()?.join(format!("kraken-claude-models-{}", new_session_id()?)));
    fs::DirBuilder::new().mode(0o700).create(&scratch.0)?;
    let workspace = scratch.0.join("workspace");
    let config = scratch.0.join("claude");
    let socket = scratch.0.join("owner.sock");
    fs::create_dir(&workspace)?;
    fs::create_dir(&config)?;
    fs::write(config.join("signed-in"), [])?;
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let mut command = Command::new(env!("CARGO_BIN_EXE_kraken-server"));
    command.arg("--workspace").arg(&workspace).arg("--control-socket").arg(&socket)
        .arg("--codex").arg(fixtures.join("fake_server.py"))
        .arg("--claude").arg(fixtures.join("fake_claude.py"))
        .env("CLAUDE_CONFIG_DIR", config).env_remove("CODEX_CLIENT_VISUAL_FIXTURE");
    provider_environment::require_isolation(&mut command, &workspace)?;
    let mut owner = FixtureChild(command.spawn()?);
    wait(|| {
        assert!(owner.0.try_wait().unwrap().is_none(), "owner stopped at startup");
        match call(&socket, Operation::OwnerHello { workspace: workspace.clone() }) {
            Ok(Reply::Hello { .. }) => Some(()),
            _ => None,
        }
    });
    let viewer = Engine::attach_owner(socket, workspace.clone())?;
    viewer.send(Action::ListModels).unwrap();
    let choices = wait(|| match viewer.events.try_recv() {
        Ok(Event::Models(choices)) => Some(choices),
        _ => None,
    });
    let opus = choices.iter().find(|model| model.id == "claude/opus").unwrap();
    assert_eq!(&opus.name, "Claude · Opus 5.5");
    assert_eq!(opus.efforts, ["low", "high"]);
    assert_eq!(opus.service_tiers[0].id, "fast");
    let haiku = choices.iter().find(|model| model.id == "claude/haiku").unwrap();
    assert!(haiku.service_tiers.is_empty());
    let send = |model: &str, effort: &str, tier: Option<&str>| viewer.send(Action::Send {
        workspace: workspace.clone(), prompt: "Verify the Claude composer choices.".into(),
        options: TurnOptions { model: Some(model.into()), effort: Some(effort.into()), service_tier: tier.map(str::to_owned) },
    }).unwrap();
    let finish = || wait(|| match viewer.events.try_recv() {
        Ok(Event::TurnFinished { thread, status, .. }) if status == "Ready" => Some(thread),
        Ok(Event::TurnStartFailed { message, .. }) => panic!("{message}"),
        _ => None,
    });
    send(&opus.id, "high", Some("fast"));
    let thread = finish();
    let session = kraken::claude_store::session_id(&thread).expect("the owner opened a Claude chat");
    send(&haiku.id, "low", Some("fast"));
    wait(|| match viewer.events.try_recv() {
        Ok(Event::TurnStartFailed { thread: id, .. }) if id == thread => Some(()),
        Ok(Event::TurnAccepted { .. }) => panic!("unsupported Fast was accepted"),
        _ => None,
    });
    send(&opus.id, "high", None);
    assert_eq!(finish(), thread);
    send(&opus.id, "low", Some("default"));
    assert_eq!(finish(), thread);
    send(&haiku.id, "low", None);
    assert_eq!(finish(), thread);
    let log = fs::read_to_string(workspace.join("claude-composer-choices.jsonl"))?;
    let seen: Vec<serde_json::Value> = log.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    assert_eq!(seen, [
        serde_json::json!([session, "opus", "high", {"fastMode":true}]),
        serde_json::json!([session, "opus", "high", {}]),
        serde_json::json!([session, "opus", "low", {"fastMode":false}]),
        serde_json::json!([session, "haiku", "low", {}]),
    ]);
    viewer.stop();
    Ok(())
}

#[test]
fn chat_owner_quotes_a_saved_codex_chat_from_an_older_catalog_page() -> io::Result<()> {
    let scratch = Scratch(Path::new("/tmp").canonicalize()?.join(format!("kraken-quote-{}", new_session_id()?)));
    fs::DirBuilder::new().mode(0o700).create(&scratch.0)?;
    let workspace = scratch.0.join("workspace");
    let other = scratch.0.join("other");
    fs::create_dir(&workspace)?;
    fs::create_dir(&other)?;
    let socket = scratch.0.join("owner.sock");
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let mut command = Command::new(env!("CARGO_BIN_EXE_kraken-server"));
    command
        .arg("--workspace").arg(&workspace)
        .arg("--control-socket").arg(&socket)
        .arg("--codex").arg(fixtures.join("fake_server.py"))
        .arg("--claude").arg(fixtures.join("fake_claude.py"))
        .env("CLAUDE_CONFIG_DIR", scratch.0.join("claude"))
        .env("KRAKEN_OWNER_QUOTE_FIXTURE", "1")
        .env_remove("CODEX_CLIENT_VISUAL_FIXTURE");
    provider_environment::require_isolation(&mut command, &workspace)?;
    let mut owner = FixtureChild(command.spawn()?);
    let epoch = wait(|| {
        assert!(owner.0.try_wait().unwrap().is_none(), "owner stopped at startup");
        match call(&socket, Operation::OwnerHello { workspace: workspace.clone() }) {
            Ok(Reply::Hello { engine }) => Some(engine),
            _ => None,
        }
    });
    let source = "workspace-match";
    let quote = |engine: String, thread: &str, workspace: &Path| Operation::QuoteChat {
        engine, thread: thread.into(), workspace: workspace.to_owned(),
    };
    let legacy_socket = scratch.0.join("legacy.sock");
    let _legacy = DesktopBridge::bind(&legacy_socket, |_| panic!("legacy socket received a chat quote"))?;
    let Reply::Hello { engine: legacy } = call(&legacy_socket, Operation::Hello)? else {
        panic!("missing legacy bridge handshake");
    };
    assert_eq!(call(&legacy_socket, quote(legacy, source, &workspace))?, Reply::Unavailable);
    assert_eq!(call(&socket, quote(epoch.clone(), source, &other))?, Reply::WrongWorkspace);
    assert_eq!(call(&socket, quote(epoch.clone(), source, &workspace))?, Reply::Unavailable);

    let catalog = |cursor| Operation::Catalog {
        engine: epoch.clone(),
        query: ThreadQuery {
            workspace: workspace.clone(), search: String::new(), archived: false,
            pinned_only: false, cursor,
        },
    };
    let Reply::Catalog { page } = call(&socket, catalog(None))? else {
        panic!("missing first catalog page");
    };
    assert!(page.rows.iter().all(|row| row.id != source));
    let Reply::Catalog { page } = call(&socket, catalog(Some(page.next.expect("second catalog page"))))? else {
        panic!("missing older catalog page");
    };
    assert!(page.rows.iter().any(|row| row.id == source));
    assert_eq!(call(&socket, quote(epoch.clone(), "owner-foreign-thread", &workspace))?, Reply::Unavailable);

    let viewer = Engine::attach_owner(socket, workspace.clone())?;
    viewer.send(Action::Resume("fixture-thread".into())).unwrap();
    wait(|| match viewer.events.try_recv() {
        Ok(Event::Attached(id)) if id == "fixture-thread" => Some(()),
        _ => None,
    });
    viewer.send(Action::QuoteChat { id: "fixture-thread".into(), workspace: workspace.clone() }).unwrap();
    wait(|| match viewer.events.try_recv() {
        Ok(Event::ChatQuoteUnavailable) => Some(()),
        _ => None,
    });
    viewer.send(Action::QuoteChat { id: source.into(), workspace }).unwrap();
    let (title, excerpt) = wait(|| match viewer.events.try_recv() {
        Ok(Event::ChatQuote { title, excerpt }) => Some((title, excerpt)),
        Ok(Event::ChatQuoteUnavailable) => panic!("owner rejected the same-workspace source"),
        _ => None,
    });
    assert_eq!(title, "Build notes");
    assert!(excerpt.len() <= 3200 && excerpt.starts_with('🦀'));
    assert!(excerpt.contains("What passed the release check?"));
    assert!(excerpt.contains("The build checklist passed."));
    assert!(!excerpt.contains("internal fixture"));
    viewer.stop();
    Ok(())
}

#[test]
fn chat_owner_organizes_saved_chats_and_reuses_a_fork_receipt() -> io::Result<()> {
    let scratch = Scratch(Path::new("/tmp").canonicalize()?.join(format!("kraken-organize-{}", new_session_id()?)));
    fs::DirBuilder::new().mode(0o700).create(&scratch.0)?;
    let workspace = scratch.0.join("workspace");
    let other = scratch.0.join("other");
    let socket = scratch.0.join("owner.sock");
    let config = scratch.0.join("claude");
    fs::create_dir(&workspace)?;
    fs::create_dir(&other)?;
    fs::create_dir(&config)?;
    fs::write(config.join("signed-in"), [])?;
    let claude_id = new_session_id()?;
    let claude_thread = kraken::claude_store::thread_id(&claude_id);
    let claude_file = kraken::claude_store::session_file(&config.join("projects"), &workspace, &claude_id);
    fs::create_dir_all(claude_file.parent().unwrap())?;
    let prompt = serde_json::json!({"cwd":workspace,"type":"user","uuid":new_session_id()?,
        "message":{"role":"user","content":"Organize a saved Claude chat."}});
    fs::write(&claude_file, format!("{prompt}\n"))?;
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let mut command = Command::new(env!("CARGO_BIN_EXE_kraken-server"));
    command.arg("--workspace").arg(&workspace).arg("--control-socket").arg(&socket)
        .arg("--codex").arg(fixtures.join("fake_server.py")).arg("--claude").arg(fixtures.join("fake_claude.py"))
        .env("CLAUDE_CONFIG_DIR", &config).env("KRAKEN_OWNER_ORGANIZE_FIXTURE", "1")
        .env_remove("CODEX_CLIENT_VISUAL_FIXTURE");
    provider_environment::require_isolation(&mut command, &workspace)?;
    let mut owner = FixtureChild(command.spawn()?);
    let epoch = wait(|| {
        assert!(owner.0.try_wait().unwrap().is_none(), "owner stopped at startup");
        match call(&socket, Operation::OwnerHello { workspace: workspace.clone() }) {
            Ok(Reply::Hello { engine }) => Some(engine),
            _ => None,
        }
    });
    let request = |engine: &str, request_id: &str, thread: &str, folder: &Path, change: ThreadChange| Operation::ChangeThread {
        engine: engine.into(), request_id: request_id.into(), thread: thread.into(), workspace: folder.to_owned(), change,
    };
    let change = |thread: &str, folder: &Path, update| -> io::Result<Reply> {
        let id = new_session_id()?;
        let reply = call(&socket, request(&epoch, &id, thread, folder, update))?;
        Ok(settled(&socket, &epoch, &id, reply))
    };
    let query = |archived| ThreadQuery {
        workspace: workspace.clone(), search: String::new(), archived, pinned_only: false, cursor: None,
    };
    let catalog = |archived| {
        let reply = call(&socket, Operation::Catalog { engine: epoch.clone(), query: query(archived) }).unwrap();
        let Reply::Catalog { page } = reply else { panic!("catalog failed: {reply:?}") };
        page.rows
    };
    let thread = "fixture-thread";
    assert_eq!(change(thread, &workspace, ThreadChange::Rename("Unlisted".into()))?, Reply::Unavailable);
    assert!(catalog(false).iter().any(|row| row.id == thread));
    assert_eq!(change(thread, &other, ThreadChange::Rename("Foreign workspace".into()))?, Reply::WrongWorkspace);
    assert_eq!(change("owner-foreign-thread", &workspace, ThreadChange::Delete)?, Reply::WrongWorkspace);
    assert_eq!(change("fixture-active-profile", &workspace, ThreadChange::Archive)?, Reply::Busy);
    let legacy_socket = scratch.0.join("legacy.sock");
    let _legacy = DesktopBridge::bind(&legacy_socket, |_| panic!("non-owner accepted a management action"))?;
    let Reply::Hello { engine: legacy } = call(&legacy_socket, Operation::Hello)? else { panic!("missing legacy bridge") };
    assert_eq!(call(&legacy_socket, request(&legacy, &new_session_id()?, thread, &workspace, ThreadChange::Delete))?, Reply::Unavailable);

    let viewer = Engine::attach_owner(socket.clone(), workspace.clone())?;
    let other_viewer = Engine::attach_owner(socket.clone(), workspace.clone())?;
    viewer.send(Action::ChangeThread { id: thread.into(), workspace: workspace.clone(),
        change: ThreadChange::Rename("Owner-renamed chat".into()) }).unwrap();
    wait(|| match viewer.events.try_recv() {
        Ok(Event::ThreadChanged { detached: false, status: "Thread renamed" }) => Some(()),
        Ok(Event::Finished(message)) => panic!("rename failed: {message}"),
        _ => None,
    });
    wait(|| matches!(other_viewer.events.try_recv(), Ok(Event::OwnerCatalogChanged)).then_some(()));
    other_viewer.send(Action::List(query(false))).unwrap();
    wait(|| match other_viewer.events.try_recv() {
        Ok(Event::Threads(page)) => {
            assert!(page.rows.iter().any(|row| row.id == thread && row.title == "Owner-renamed chat"));
            Some(())
        }
        _ => None,
    });
    for pin in [true, false] {
        assert_eq!(change(thread, &workspace, ThreadChange::Pin(pin))?, Reply::Accepted);
        assert!(catalog(false).iter().any(|row| row.id == thread && row.pinned == pin));
    }
    assert_eq!(change(thread, &workspace, ThreadChange::Archive)?, Reply::Accepted);
    assert!(!catalog(false).iter().any(|row| row.id == thread));
    assert!(catalog(true).iter().any(|row| row.id == thread));
    assert_eq!(change(thread, &workspace, ThreadChange::Restore)?, Reply::Accepted);
    let fork_id = new_session_id()?;
    let fork = || request(&epoch, &fork_id, thread, &workspace, ThreadChange::Fork);
    assert_eq!(call(&socket, fork())?, Reply::Pending);
    let fork_reply = settled(&socket, &epoch, &fork_id, Reply::Pending);
    assert_eq!(fork_reply, Reply::Created { thread: "fixture-fork-1".into() });
    assert_eq!(call(&socket, fork())?, fork_reply);
    assert_eq!(call(&socket, request(&epoch, &fork_id, thread, &workspace, ThreadChange::Delete))?, Reply::InvalidRequest);
    assert_eq!(fs::read_to_string(workspace.join(".fixture-fork-count"))?, "1");
    assert!(catalog(false).iter().any(|row| row.id == "fixture-fork-1"));
    assert_eq!(change(thread, &workspace, ThreadChange::Delete)?, Reply::ThreadChangeRejected {
        message: "Forked history still references this thread.".into(),
    });
    assert!(catalog(false).iter().any(|row| row.id == thread));
    assert_eq!(change("fixture-fork-1", &workspace, ThreadChange::Delete)?, Reply::Accepted);
    assert_eq!(change(thread, &workspace, ThreadChange::Delete)?, Reply::Accepted);
    assert!(!catalog(false).iter().any(|row| row.id == thread));
    assert_eq!(change(thread, &workspace, ThreadChange::Delete)?, Reply::Unavailable);

    assert_eq!(change(&claude_thread, &workspace, ThreadChange::Fork)?, Reply::WrongProvider);
    assert_eq!(change(&claude_thread, &workspace, ThreadChange::Pin(true))?, Reply::Accepted);
    assert!(catalog(false).iter().any(|row| row.id == claude_thread && row.pinned));
    assert_eq!(change(&claude_thread, &workspace, ThreadChange::Archive)?, Reply::Accepted);
    assert!(catalog(true).iter().any(|row| row.id == claude_thread));
    assert_eq!(change(&claude_thread, &workspace, ThreadChange::Restore)?, Reply::Accepted);
    assert!(catalog(false).iter().any(|row| row.id == claude_thread));
    assert_eq!(fs::read_to_string(claude_file)?, format!("{prompt}\n"));
    viewer.stop();
    other_viewer.stop();
    Ok(())
}

#[test]
fn chat_owner_forks_before_the_selected_saved_message() -> io::Result<()> {
    let root = Path::new("/tmp").canonicalize()?.join(format!("kraken-edit-{}", new_session_id()?));
    fs::DirBuilder::new().mode(0o700).create(&root)?;
    let scratch = Scratch(root);
    let workspace = scratch.0.join("workspace");
    let socket = scratch.0.join("owner.sock");
    fs::create_dir(&workspace)?;
    let mut command = Command::new(env!("CARGO_BIN_EXE_kraken-server"));
    command.arg("--workspace").arg(&workspace).arg("--control-socket").arg(&socket)
        .arg("--codex").arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake_server.py"))
        .env("KRAKEN_COMPOSER_EDIT_FIXTURE", "1").env_remove("CODEX_CLIENT_VISUAL_FIXTURE");
    provider_environment::require_isolation(&mut command, &workspace)?;
    let mut owner = FixtureChild(command.spawn()?);
    let epoch = wait(|| {
        assert!(owner.0.try_wait().unwrap().is_none(), "owner stopped at startup");
        match call(&socket, Operation::OwnerHello { workspace: workspace.clone() }) {
            Ok(Reply::Hello { engine }) => Some(engine),
            _ => None,
        }
    });
    let query = ThreadQuery { workspace: workspace.clone(), search: String::new(), archived: false,
        pinned_only: false, cursor: None };
    assert!(matches!(call(&socket, Operation::Catalog { engine: epoch.clone(), query })?, Reply::Catalog { .. }));
    let source = "fixture-thread";
    let source_page = page(history(&socket, &epoch, &workspace, source, None));
    let prompt = source_page.entries.iter().filter_map(|entry| entry.saved_prompt.as_ref())
        .find(|prompt| prompt.turn == "edit-target-turn").expect("editable saved prompt");
    assert_eq!(prompt.text, "Résumé review.\nSummarize every section.");
    assert_eq!(prompt.attachments, [workspace.join("sample.png"), workspace.join("notes.txt")]);
    let fork = |request: &str, turn: &str, folder: &Path| Operation::ChangeThread {
        engine: epoch.clone(), request_id: request.into(), thread: source.into(), workspace: folder.into(),
        change: ThreadChange::ForkBefore(turn.into()),
    };
    assert_eq!(call(&socket, fork(&new_session_id()?, &prompt.turn, &scratch.0))?, Reply::WrongWorkspace);
    let rejected = new_session_id()?;
    let reply = call(&socket, fork(&rejected, "unrelated-turn", &workspace))?;
    assert!(matches!(settled(&socket, &epoch, &rejected, reply), Reply::ThreadChangeRejected { .. }));
    let replies = socket.with_added_extension("replies");
    fs::create_dir_all(replies.join(source))?;
    fs::write(replies.join(source).join("permission-profile"), "fixture-read")?;
    fs::write(workspace.join(".fixture-edit-profile"), [])?;
    let selected = new_session_id()?;
    let reply = call(&socket, fork(&selected, &prompt.turn, &workspace))?;
    let created = settled(&socket, &epoch, &selected, reply);
    assert_eq!(created, Reply::Created { thread: "fixture-edit-fork".into() });
    assert_eq!(call(&socket, fork(&selected, &prompt.turn, &workspace))?, created);
    assert_eq!(fs::read_to_string(workspace.join(".fixture-edit-forks"))?, "1");
    assert_eq!(fs::read_to_string(replies.join("fixture-edit-fork/permission-profile"))?, "fixture-read");
    let fork_page = page(history(&socket, &epoch, &workspace, "fixture-edit-fork", None));
    assert_eq!(fork_page.entries.iter().map(|item| item.text.as_str()).collect::<Vec<_>>(),
        ["Prior saved question.", "Prior saved reply."]);
    assert_eq!(page(history(&socket, &epoch, &workspace, source, None)), source_page);
    assert!(!workspace.join(".fixture-edit-send").exists());
    Ok(())
}

#[test]
fn chat_owner_reopens_a_claude_edit_draft_and_forks_on_explicit_send() -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let scratch = Scratch(Path::new("/tmp").canonicalize()?.join(format!("kraken-claude-edit-{}", new_session_id()?)));
    fs::DirBuilder::new().mode(0o700).create(&scratch.0)?;
    let workspace = scratch.0.join("workspace");
    let other = scratch.0.join("other");
    let config = scratch.0.join("claude");
    let socket = scratch.0.join("owner.sock");
    fs::create_dir(&workspace)?;
    fs::create_dir(&other)?;
    fs::create_dir(&config)?;
    fs::write(config.join("signed-in"), [])?;
    let session = new_session_id()?;
    let thread = kraken::claude_store::thread_id(&session);
    let projects = config.join("projects");
    let file = kraken::claude_store::session_file(&projects, &workspace, &session);
    fs::create_dir_all(file.parent().unwrap())?;
    let first = new_session_id()?;
    let parent = new_session_id()?;
    let selected = new_session_id()?;
    let image = workspace.join("table.png");
    let notes = workspace.join("notes.txt");
    fs::write(&image, b"synthetic image bytes")?;
    fs::write(&notes, "Reference.")?;
    let records = [
        serde_json::json!({"type":"user","uuid":first,"parentUuid":null,"cwd":workspace,"message":{"content":"Earlier question"}}),
        serde_json::json!({"type":"assistant","uuid":parent,"message":{"content":[{"type":"text","text":"Earlier reply"}]}}),
        serde_json::json!({"type":"user","uuid":selected,"parentUuid":parent,"cwd":workspace,"message":{"content":[
            {"type":"text","text":format!("Résumé request\n\nAttached files:\n- {}\n- {}", image.display(), notes.display())},
            {"type":"image","source":{"type":"base64","data":"Zml4dHVyZQ=="}}
        ]}}),
        serde_json::json!({"type":"assistant","uuid":new_session_id()?,"message":{"content":[{"type":"text","text":"Original reply"}]}}),
    ];
    let original = records.iter().map(|row| format!("{row}\n")).collect::<String>();
    fs::write(&file, &original)?;
    let start = || -> io::Result<(FixtureChild, String)> {
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
        let mut server = Command::new(env!("CARGO_BIN_EXE_kraken-server"));
        server.arg("--workspace").arg(&workspace).arg("--control-socket").arg(&socket)
            .arg("--codex").arg(fixtures.join("fake_server.py"))
            .arg("--claude").arg(fixtures.join("fake_claude.py"))
            .env("CLAUDE_CONFIG_DIR", &config).env_remove("CODEX_CLIENT_VISUAL_FIXTURE");
        provider_environment::require_isolation(&mut server, &workspace)?;
        let mut owner = FixtureChild(server.spawn()?);
        let epoch = wait(|| {
            assert!(owner.0.try_wait().unwrap().is_none(), "owner stopped before opening its socket");
            match call(&socket, Operation::OwnerHello { workspace: workspace.clone() }) {
                Ok(Reply::Hello { engine }) => Some(engine),
                _ => None,
            }
        });
        Ok((owner, epoch))
    };
    let (owner, epoch) = start()?;
    let loaded = page(history(&socket, &epoch, &workspace, &thread, None));
    let saved = loaded.entries.iter().filter_map(|entry| entry.saved_prompt.as_ref())
        .find(|prompt| prompt.turn == selected).expect("editable Claude prompt");
    assert_eq!(saved.text, "Résumé request");
    assert_eq!(saved.attachments, [image.clone(), notes.clone()]);
    let edit = |epoch: &str, request: &str, folder: &Path, turn: &str| Operation::ChangeThread {
        engine: epoch.into(), request_id: request.into(), workspace: folder.into(), thread: thread.clone(),
        change: ThreadChange::ForkBefore(turn.into()),
    };
    let prepare = |epoch: &str, request: &str, folder: &Path, turn: &str| {
        let reply = call(&socket, edit(epoch, request, folder, turn)).unwrap();
        settled(&socket, epoch, request, reply)
    };
    assert_eq!(prepare(&epoch, &new_session_id()?, &other, &selected), Reply::WrongWorkspace);
    assert_eq!(prepare(&epoch, &new_session_id()?, &workspace, &new_session_id()?), Reply::InvalidRequest);
    let request = new_session_id()?;
    let created = prepare(&epoch, &request, &workspace, &selected);
    assert_eq!(prepare(&epoch, &request, &workspace, &selected), created);
    let Reply::Created { thread: branch } = created else { panic!("expected a Claude edit draft: {created:?}") };
    let fork = kraken::claude_store::session_id(&branch).unwrap();
    let branch_file = kraken::claude_store::session_file(&projects, &workspace, fork);
    let Reply::Created { thread: first_branch } = prepare(&epoch, &new_session_id()?, &workspace, &first) else {
        panic!("expected an empty first-message draft");
    };
    assert!(page(history(&socket, &epoch, &workspace, &first_branch, None)).entries.is_empty());
    assert!(!branch_file.exists() && !workspace.join("claude-edits.jsonl").exists());
    drop(owner);
    let (_restarted, epoch) = start()?;
    let preview = page(history(&socket, &epoch, &workspace, &branch, None));
    assert_eq!(preview.entries.iter().map(|entry| entry.text.as_str()).collect::<Vec<_>>(),
        ["Earlier question", "Earlier reply"]);
    assert_eq!(history(&socket, &epoch, &other, &branch, None), Reply::WrongWorkspace);
    let send = |request: &str| Operation::SubmitPrompt { engine: epoch.clone(), submission: Submission {
        request_id: request.into(), workspace: workspace.clone(), thread: branch.clone(),
        text: "Edited request".into(), model: None, effort: None, service_tier: None,
    }, attachments: saved.attachments.clone() };
    let marker = socket.with_added_extension("replies").join("claude-edit-drafts").join(format!("{fork}.json"));
    let claimed = fs::File::open(marker)?;
    assert_eq!(unsafe { libc::flock(claimed.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }, 0);
    let refused = new_session_id()?;
    assert_eq!(settled(&socket, &epoch, &refused, call(&socket, send(&refused))?), Reply::Busy);
    assert!(!branch_file.exists());
    drop(claimed);
    let send_id = new_session_id()?;
    assert_eq!(settled(&socket, &epoch, &send_id, call(&socket, send(&send_id))?), Reply::Accepted);
    assert_eq!(call(&socket, send(&send_id))?, Reply::Accepted);
    let sent = wait(|| {
        let serialized = fs::read_to_string(&branch_file).ok()?;
        serialized.contains("Hello from Claude.").then_some(serialized)
    });
    assert!(sent.contains("Earlier reply") && sent.contains("Edited request") && !sent.contains("Original reply"));
    let trace = fs::read_to_string(workspace.join("claude-edits.jsonl"))?;
    let [one]: [&str; 1] = trace.lines().collect::<Vec<_>>().try_into().expect("one explicit provider fork");
    let call_record: serde_json::Value = serde_json::from_str(one)?;
    assert_eq!(call_record[0], session);
    assert_eq!(call_record[1], parent);
    assert_eq!(call_record[2], fork);
    assert!(call_record[3][0]["text"].as_str().unwrap().contains("notes.txt"));
    assert_eq!(call_record[3][1]["type"], "image");
    assert_eq!(fs::read_to_string(&file)?, original);
    let first_id = new_session_id()?;
    let first_send = call(&socket, Operation::Submit { engine: epoch.clone(), submission: Submission {
        request_id: first_id.clone(), workspace: workspace.clone(), thread: first_branch.clone(),
        text: "Edited first question".into(), model: None, effort: None, service_tier: None,
    } })?;
    assert_eq!(settled(&socket, &epoch, &first_id, first_send), Reply::Accepted);
    let first_file = kraken::claude_store::session_file(&projects, &workspace,
        kraken::claude_store::session_id(&first_branch).unwrap());
    let fresh = wait(|| {
        let serialized = fs::read_to_string(&first_file).ok()?;
        serialized.contains("Hello from Claude.").then_some(serialized)
    });
    assert!(fresh.contains("Edited first question") && !fresh.contains("Earlier question"));
    assert_eq!(fs::read_to_string(workspace.join("claude-edits.jsonl"))?, trace);
    let work = new_session_id()?;
    let busy = call(&socket, Operation::Submit { engine: epoch.clone(), submission: Submission {
        request_id: work.clone(), workspace: workspace.clone(), thread: thread.clone(), text: "Wait for stop".into(),
        model: None, effort: None, service_tier: None,
    } })?;
    assert_eq!(settled(&socket, &epoch, &work, busy), Reply::Accepted);
    assert_eq!(prepare(&epoch, &new_session_id()?, &workspace, &selected), Reply::Busy);
    Ok(())
}

#[test]
fn chat_owner_sidebar_tracks_two_turns_and_exact_approvals() -> io::Result<()> {
    let root = Path::new("/tmp").canonicalize()?.join(format!("kraken-sidebar-{}", new_session_id()?));
    fs::DirBuilder::new().mode(0o700).create(&root)?;
    let scratch = Scratch(root);
    let workspace = scratch.0.join("workspace");
    let socket = scratch.0.join("owner.sock");
    fs::create_dir(&workspace)?;
    let mut command = Command::new(env!("CARGO_BIN_EXE_kraken-server"));
    command.arg("--workspace").arg(&workspace).arg("--control-socket").arg(&socket)
        .arg("--codex").arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake_server.py"))
        .env("KRAKEN_OWNER_SIDEBAR_FIXTURE", "1").env_remove("CODEX_CLIENT_VISUAL_FIXTURE");
    provider_environment::require_isolation(&mut command, &workspace)?;
    let mut owner = FixtureChild(command.spawn()?);
    let epoch = wait(|| {
        assert!(owner.0.try_wait().unwrap().is_none(), "owner stopped before binding");
        match call(&socket, Operation::OwnerHello { workspace: workspace.clone() }) {
            Ok(Reply::Hello { engine }) => Some(engine),
            _ => None,
        }
    });
    let query = ThreadQuery { workspace: workspace.clone(), search: String::new(),
        archived: false, pinned_only: false, cursor: None };
    assert!(matches!(call(&socket, Operation::Catalog { engine: epoch.clone(), query })?, Reply::Catalog { .. }));
    let alpha = "fixture-thread";
    let bravo = "fixture-older";
    for (thread, name) in [(alpha, "Alpha"), (bravo, "Bravo")] {
        let request_id = new_session_id()?;
        let submission = Submission { request_id: request_id.clone(), workspace: workspace.clone(), thread: thread.into(),
            text: format!("{name} sidebar test."), model: None, effort: None, service_tier: None };
        let reply = call(&socket, Operation::Submit { engine: epoch.clone(), submission })?;
        assert_eq!(settled(&socket, &epoch, &request_id, reply), Reply::Accepted);
    }
    let inspect = |thread: &str| {
        let reply = call(&socket, Operation::Inspect { engine: epoch.clone(), thread: thread.into(),
            workspace: workspace.clone() }).unwrap();
        let Reply::NativeView { view } = reply else { panic!("missing view: {reply:?}") };
        view
    };
    let alpha_request = wait(|| inspect(alpha).interaction.map(|item| item.request_id()));
    let bravo_request = wait(|| inspect(bravo).interaction.map(|item| item.request_id()));
    assert_ne!(alpha_request, bravo_request);
    assert_eq!(call(&socket, Operation::OwnerSidebar { engine: epoch.clone(), workspace: scratch.0.clone() })?, Reply::WrongWorkspace);
    let legacy_socket = scratch.0.join("legacy.sock");
    let _legacy = DesktopBridge::bind(&legacy_socket, |_| panic!("unexpected non-owner sidebar request"))?;
    let Reply::Hello { engine: legacy } = call(&legacy_socket, Operation::Hello)? else { panic!("missing socket epoch") };
    assert_eq!(call(&legacy_socket, Operation::OwnerSidebar { engine: legacy, workspace: workspace.clone() })?, Reply::Unavailable);
    let foreign_approval = Operation::Resolve { engine: epoch.clone(), workspace: workspace.clone(), thread: bravo.into(),
        request: alpha_request, decision: NativeDecision::Command { accepted: false } };
    assert_eq!(call(&socket, foreign_approval)?, Reply::Busy);

    let viewer = Engine::attach_owner(socket.clone(), workspace.clone())?;
    let expect_running = |expected: &[&str]| wait(|| match viewer.events.try_recv() {
        Ok(Event::OwnerRunningChats(ids)) if ids.iter().map(String::as_str).eq(expected.iter().copied()) => Some(()),
        _ => None,
    });
    expect_running(&[bravo, alpha]);
    let open = |thread: &str, expected: u64, name: &str| {
        viewer.send(Action::Resume(thread.into())).unwrap();
        wait(|| match viewer.events.try_recv() {
            Ok(Event::Approval { request, details, .. }) => {
                assert_eq!(request, expected);
                assert!(details.contains(&format!("{name} disposable approval.")));
                Some(())
            }
            _ => None,
        });
    };
    open(bravo, bravo_request, "Bravo");
    viewer.send(Action::Approval { request: bravo_request, accepted: false }).unwrap();
    expect_running(&[alpha]);
    assert!(inspect(alpha).running && inspect(alpha).interaction.is_some());
    assert!(!inspect(bravo).running && inspect(bravo).interaction.is_none());
    open(alpha, alpha_request, "Alpha");
    viewer.send(Action::Approval { request: alpha_request, accepted: true }).unwrap();
    expect_running(&[]);
    for (thread, name, decision) in [(alpha, "Alpha", "accept"), (bravo, "Bravo", "decline")] {
        let saved = page(history(&socket, &epoch, &workspace, thread, None));
        let texts: Vec<_> = saved.entries.iter().map(|entry| entry.text.as_str()).collect();
        assert_eq!(texts, [format!("{name} sidebar test."), format!("{name} finished with {decision}.")]);
    }
    assert_eq!(fs::read_to_string(workspace.join("sidebar-decisions.log"))?, "Bravo decline\nAlpha accept\n");
    viewer.stop();
    Ok(())
}

#[cfg(feature = "owner-link")]
#[test]
fn paired_owner_preserves_provider_and_connection_failure_reasons() -> io::Result<()> {
    let scratch = Scratch(Path::new("/tmp").canonicalize()?.join(new_session_id()?));
    fs::DirBuilder::new().mode(0o700).create(&scratch.0)?;
    let workspace = scratch.0.join("workspace");
    let socket = scratch.0.join("owner.sock");
    let pairing = scratch.0.join("pairing");
    fs::create_dir(&workspace)?;
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    assert!(Command::new("python3").arg("-B").arg(fixtures.join("fixtures/protobuf_pairing.py"))
        .arg(&pairing).status()?.success());
    let mut server = Command::new(env!("CARGO_BIN_EXE_kraken-server"));
    server.arg("--workspace").arg(&workspace).arg("--control-socket").arg(&socket)
        .arg("--owner-link").arg(pairing.join("server.json"))
        .arg("--codex").arg(fixtures.join("fake_server.py")).arg("--claude").arg("/usr/bin/false")
        .env("CODEX_HOME", scratch.0.join("codex"))
        .env("KRAKEN_OWNER_COMPACT_ERROR", "1").env("KRAKEN_OWNER_HISTORY_FIXTURE", "1");
    provider_environment::require_isolation(&mut server, &workspace)?;
    let mut owner = FixtureChild(server.spawn()?);
    let link = wait(|| {
        assert!(owner.0.try_wait().unwrap().is_none(), "owner exited");
        kraken::owner_link::Link::connect(&pairing.join("viewer.json"), None).ok()
    });
    let viewer = Engine::attach_remote_owner(link.socket().to_owned(), workspace.clone())?;
    let send = |action| viewer.send(action).map_err(io::Error::other);
    let next = |accept: &dyn Fn(&Event) -> bool| wait(|| {
        viewer.events.try_recv().ok().filter(|event| accept(event))
    });
    let thread = "fixture-rewritten-history";
    send(Action::Resume(thread.into()))?;
    next(&|event| matches!(event, Event::History { thread: id, .. } if id == thread));

    send(Action::CompactChat { thread: thread.into(), workspace: workspace.clone() })?;
    let Event::Finished(message) = next(&|event| matches!(event, Event::Finished(_))) else { unreachable!() };
    assert_eq!(message, "Couldn’t compact chat context. Fixture refused compaction");

    send(Action::Send {
        workspace,
        prompt: "Rejected synthetic prompt".into(),
        options: TurnOptions::default(),
    })?;
    let Event::TurnStartFailed { message, .. } = next(&|event| matches!(event, Event::TurnStartFailed { .. }))
        else { unreachable!() };
    assert_eq!(message, "Couldn’t send the message. Synthetic rejection");

    viewer.stop();
    owner.0.kill()?;
    owner.0.wait()?;
    let error = call(link.socket(), Operation::Hello).unwrap_err();
    assert!(error.to_string().contains("Connection refused"), "{error}");
    Ok(())
}

#[cfg(feature = "owner-link")]
#[test]
fn paired_owner_applies_the_viewers_approval_setting_to_both_providers() -> io::Result<()> {
    let scratch = Scratch(Path::new("/tmp").canonicalize()?.join(new_session_id()?));
    fs::DirBuilder::new().mode(0o700).create(&scratch.0)?;
    let workspace = scratch.0.join("workspace");
    let claude = scratch.0.join("claude");
    let socket = scratch.0.join("owner.sock");
    let pairing = scratch.0.join("pairing");
    fs::create_dir(&workspace)?;
    fs::create_dir(&claude)?;
    fs::write(claude.join("signed-in"), [])?;
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    assert!(Command::new("python3").arg("-B").arg(fixtures.join("fixtures/protobuf_pairing.py"))
        .arg(&pairing).status()?.success());
    let mut server = Command::new(env!("CARGO_BIN_EXE_kraken-server"));
    server.arg("--workspace").arg(&workspace).arg("--control-socket").arg(&socket)
        .arg("--owner-link").arg(pairing.join("server.json"))
        .arg("--codex").arg(fixtures.join("fake_server.py"))
        .arg("--claude").arg(fixtures.join("fake_claude.py"))
        .env("CODEX_HOME", scratch.0.join("codex")).env("CLAUDE_CONFIG_DIR", &claude);
    provider_environment::require_isolation(&mut server, &workspace)?;
    let mut owner = FixtureChild(server.spawn()?);
    let link = wait(|| {
        assert!(owner.0.try_wait().unwrap().is_none(), "owner exited");
        kraken::owner_link::Link::connect(&pairing.join("viewer.json"), None).ok()
    });
    let viewer = Engine::attach_remote_owner(link.socket().to_owned(), workspace.clone())?;
    let send = |action| viewer.send(action).map_err(io::Error::other);
    let next = |accept: &dyn Fn(&Event) -> bool| wait(|| {
        viewer.events.try_recv().ok().filter(|event| accept(event))
    });
    send(Action::Resume("fixture-thread".into()))?;
    next(&|event| matches!(event, Event::History { thread, .. } if thread == "fixture-thread"));

    for (model, prompt) in [
        (None, "Keep this approval for the next viewer."),
        (Some("claude/opus"), "Use a tool"),
    ] {
        if model.is_some() {
            send(Action::New)?;
        }
        for auto_approve in [true, false] {
            send(Action::Safety { auto_approve, guard: false })?;
            send(Action::Send {
                workspace: workspace.clone(),
                prompt: prompt.into(),
                options: TurnOptions { model: model.map(str::to_owned), ..TurnOptions::default() },
            })?;
            next(&|event| match event {
                Event::TurnStartFailed { message, .. } => panic!("{message}"),
                Event::TurnAccepted { .. } => true,
                _ => false,
            });
            let mut prompted = false;
            wait(|| match viewer.events.try_recv() {
                Ok(Event::Approval { request, .. }) => {
                    assert!(!auto_approve, "the paired viewer showed an approval for {model:?}");
                    send(Action::Approval { request, accepted: true }).unwrap();
                    prompted = true;
                    None
                }
                Ok(Event::TurnFinished { status, .. }) => {
                    assert_eq!(status, "Ready", "{model:?}");
                    Some(())
                }
                _ => None,
            });
            assert_eq!(prompted, !auto_approve, "approval mode for {model:?}");
        }
    }
    viewer.stop();
    Ok(())
}

#[test]
fn chat_owner_starts_a_goal_without_replacing_one_in_a_saved_chat() -> io::Result<()> {
    let scratch = Scratch(Path::new("/tmp").canonicalize()?.join(format!("kraken-goal-{}", new_session_id()?)));
    fs::DirBuilder::new().mode(0o700).create(&scratch.0)?;
    let workspace = scratch.0.join("workspace");
    fs::create_dir(&workspace)?;
    let socket = scratch.0.join("owner.sock");
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let mut command = Command::new(env!("CARGO_BIN_EXE_kraken-server"));
    command
        .arg("--workspace").arg(&workspace)
        .arg("--control-socket").arg(&socket)
        .arg("--codex").arg(fixtures.join("fake_server.py"))
        .arg("--claude").arg(fixtures.join("fake_claude.py"))
        .env("CLAUDE_CONFIG_DIR", scratch.0.join("claude"))
        .env("KRAKEN_OWNER_HISTORY_FIXTURE", "1")
        .env_remove("CODEX_CLIENT_VISUAL_FIXTURE");
    provider_environment::require_isolation(&mut command, &workspace)?;
    let mut owner = FixtureChild(command.spawn()?);
    let epoch = wait(|| {
        assert!(owner.0.try_wait().unwrap().is_none(), "owner stopped at startup");
        match call(&socket, Operation::OwnerHello { workspace: workspace.clone() }) {
            Ok(Reply::Hello { engine }) => Some(engine),
            _ => None,
        }
    });
    let thread = "fixture-thread";
    let other = scratch.0.join("other");
    fs::create_dir(&other)?;
    let request = |target: &Path, change| Operation::Goal {
        engine: epoch.clone(), thread: thread.into(), workspace: target.to_owned(), change,
    };
    let start = |objective: &str, budget| Some(NativeGoalChange::Start { objective: objective.into(), budget });
    let legacy_socket = scratch.0.join("legacy.sock");
    let _legacy = DesktopBridge::bind(&legacy_socket, |_| panic!("legacy socket received Start Goal"))?;
    let Reply::Hello { engine: legacy_epoch } = call(&legacy_socket, Operation::Hello)? else {
        panic!("missing legacy bridge handshake");
    };
    assert_eq!(call(&legacy_socket, Operation::Goal {
        engine: legacy_epoch, workspace: workspace.clone(), thread: thread.into(),
        change: start("Legacy route", None),
    })?, Reply::Unavailable);
    assert_eq!(call(&socket, request(&other, start("Wrong project", None)))?, Reply::WrongWorkspace);
    assert_eq!(call(&socket, request(&workspace, start(" ", Some(1))))?, Reply::InvalidRequest);
    assert_eq!(call(&socket, request(&workspace, start("Invalid budget", Some(0))))?, Reply::InvalidRequest);
    assert_eq!(call(&socket, request(&workspace, None))?, Reply::Goal { goal: None });

    let viewer = Engine::attach_owner(socket.clone(), workspace.clone())?;
    viewer.send(Action::Resume(thread.into())).unwrap();
    let selected = wait(|| match viewer.events.try_recv() {
        Ok(Event::Attached(id)) => Some(id),
        _ => None,
    });
    assert_eq!(selected, thread);
    viewer.send(Action::LaunchGoal(GoalLaunch {
        thread: Some(thread.into()),
        workspace: workspace.clone(),
        objective: "  Verify the saved owner chat.  ".into(),
        budget: Some(2500),
        options: TurnOptions::default(),
    })).unwrap();
    let launched = wait(|| match viewer.events.try_recv() {
        Ok(Event::GoalLaunched { thread, goal }) => Some((thread, goal)),
        Ok(Event::GoalLaunchFailed(message)) => panic!("{message}"),
        _ => None,
    });
    assert_eq!(launched.0, thread);
    assert_eq!(launched.1.objective, "Verify the saved owner chat.");
    assert_eq!(launched.1.status, "active");
    assert_eq!(launched.1.budget, Some(2500));
    assert_eq!(call(&socket, request(&workspace, start("Replace the goal", None)))?, Reply::Busy);
    viewer.stop();

    let reopened = Engine::attach_owner(socket, workspace)?;
    reopened.send(Action::Resume(thread.into())).unwrap();
    let restored = wait(|| match reopened.events.try_recv() {
        Ok(Event::Goal { thread: id, goal: Some(goal), .. }) if id == thread => Some(goal),
        _ => None,
    });
    assert_eq!(restored.objective, launched.1.objective);
    assert_eq!(restored.budget, launched.1.budget);
    reopened.send(Action::Goal { thread: thread.into(), change: GoalAction::Pause }).unwrap();
    let paused = wait(|| match reopened.events.try_recv() {
        Ok(Event::Goal { goal: Some(goal), show: true, .. }) => Some(goal),
        _ => None,
    });
    assert_eq!(paused.status, "paused");
    reopened.stop();
    Ok(())
}

#[test]
fn chat_owner_starts_and_continues_a_goal_from_a_new_chat() -> io::Result<()> {
    let scratch = Scratch(Path::new("/tmp").canonicalize()?.join(format!("kraken-new-goal-{}", new_session_id()?)));
    fs::DirBuilder::new().mode(0o700).create(&scratch.0)?;
    let workspace = scratch.0.join("workspace");
    fs::create_dir(&workspace)?;
    let socket = scratch.0.join("owner.sock");
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let mut command = Command::new(env!("CARGO_BIN_EXE_kraken-server"));
    command
        .arg("--workspace").arg(&workspace)
        .arg("--control-socket").arg(&socket)
        .arg("--codex").arg(fixtures.join("fake_server.py"))
        .arg("--claude").arg(fixtures.join("fake_claude.py"))
        .env("CLAUDE_CONFIG_DIR", scratch.0.join("claude"))
        .env("KRAKEN_OWNER_NEW_GOAL_FIXTURE", "1")
        .env_remove("CODEX_CLIENT_VISUAL_FIXTURE");
    provider_environment::require_isolation(&mut command, &workspace)?;
    let mut owner = FixtureChild(command.spawn()?);
    let epoch = wait(|| {
        assert!(owner.0.try_wait().unwrap().is_none(), "owner stopped at startup");
        match call(&socket, Operation::OwnerHello { workspace: workspace.clone() }) {
            Ok(Reply::Hello { engine }) => Some(engine),
            _ => None,
        }
    });
    let legacy_socket = scratch.0.join("legacy.sock");
    let _legacy = DesktopBridge::bind(&legacy_socket, |_| panic!("legacy socket received Create Goal Chat"))?;
    let Reply::Hello { engine: legacy_epoch } = call(&legacy_socket, Operation::Hello)? else {
        panic!("missing legacy bridge handshake");
    };
    let create = |engine, workspace| Operation::CreateGoalChat {
        engine, workspace, request_id: new_session_id().unwrap(),
        objective: "Verify the new owner chat.".into(), budget: Some(900), model: None,
    };
    assert_eq!(call(&legacy_socket, create(legacy_epoch, workspace.clone()))?, Reply::Unavailable);
    assert_eq!(call(&socket, create(epoch.clone(), scratch.0.clone()))?, Reply::WrongWorkspace);
    let request_id = new_session_id()?;
    let invalid = Operation::CreateGoalChat {
        engine: epoch.clone(), workspace: workspace.clone(), request_id: request_id.clone(),
        objective: " ".into(), budget: None, model: None,
    };
    let initial = call(&socket, invalid)?;
    let refused = if initial == Reply::Pending {
        wait(|| match call(&socket, Operation::Receipt {
            engine: epoch.clone(), request_id: request_id.clone(),
        }).unwrap() {
            Reply::Pending => None,
            other => Some(other),
        })
    } else {
        initial
    };
    assert_eq!(refused, Reply::InvalidRequest);
    assert!(!workspace.join(".fixture-goal-created").exists());

    let viewer = Engine::attach_owner(socket.clone(), workspace.clone())?;
    viewer.send(Action::LaunchGoal(GoalLaunch {
        thread: None,
        workspace: workspace.clone(),
        objective: "  Verify the new owner chat.  ".into(),
        budget: Some(900),
        options: TurnOptions { model: Some("fixture-model".into()), ..TurnOptions::default() },
    })).unwrap();
    let mut attached = None;
    let (thread, started) = wait(|| match viewer.events.try_recv() {
        Ok(Event::Attached(id)) => { attached = Some(id); None }
        Ok(Event::GoalLaunched { thread, goal }) => Some((thread, goal)),
        Ok(Event::GoalLaunchFailed(message)) => panic!("{message}"),
        _ => None,
    });
    assert_eq!(attached.as_deref(), Some(thread.as_str()));
    assert_eq!(started.objective, "Verify the new owner chat.");
    assert_eq!(started.status, "active");
    assert_eq!(started.budget, Some(900));
    assert_eq!(fs::read_to_string(workspace.join(".fixture-goal-created"))?, "fixture-model");
    let inspect = || call(&socket, Operation::Inspect {
        engine: epoch.clone(), workspace: workspace.clone(), thread: thread.clone(),
    }).unwrap();
    for (marker, expected_turn) in [
        (".fixture-goal-next", "owner-goal-1"),
        (".fixture-goal-finish-first", "owner-goal-2"),
    ] {
        fs::write(workspace.join(marker), [])?;
        wait(|| match inspect() {
            Reply::NativeView { view } if view.turn_id.as_deref() == Some(expected_turn) => Some(()),
            _ => None,
        });
    }
    fs::write(workspace.join(".fixture-goal-finish-second"), [])?;
    let completed = wait(|| match viewer.events.try_recv() {
        Ok(Event::Goal { thread: id, goal: Some(goal), .. }) if id == thread && goal.status == "complete" => Some(goal),
        _ => None,
    });
    assert_eq!(completed.tokens, 74);
    assert_eq!(completed.budget, Some(900));
    viewer.stop();
    Ok(())
}

#[test]
fn chat_owner_applies_and_persists_automatic_compaction_for_both_providers() -> io::Result<()> {
    let scratch = Scratch(Path::new("/tmp").canonicalize()?.join(format!("kraken-auto-owner-{}", new_session_id()?)));
    fs::DirBuilder::new().mode(0o700).create(&scratch.0)?;
    let workspace = scratch.0.join("workspace");
    let config = scratch.0.join("claude");
    let socket = scratch.0.join("owner.sock");
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    fs::create_dir(&workspace)?;
    fs::create_dir(&config)?;
    fs::write(config.join("signed-in"), [])?;
    fs::write(workspace.join(".fixture-claude-rewrite"), [])?;
    let claude_id = new_session_id()?;
    let claude_thread = kraken::claude_store::thread_id(&claude_id);
    let claude_file = kraken::claude_store::session_file(&config.join("projects"), &workspace, &claude_id);
    fs::create_dir_all(claude_file.parent().unwrap())?;
    let prompt = serde_json::json!({"cwd":workspace,"type":"user","uuid":new_session_id()?,
        "message":{"role":"user","content":"Original Claude question."}});
    let reply = serde_json::json!({"cwd":workspace,"type":"assistant","uuid":new_session_id()?,
        "message":{"role":"assistant","content":[{"type":"text","text":"Original Claude reply."}]}});
    fs::write(&claude_file, format!("{prompt}\n{reply}\n"))?;
    let codex_thread = "fixture-rewritten-history";
    let start = || -> io::Result<(FixtureChild, String)> {
        let mut owner = FixtureChild(Command::new(env!("CARGO_BIN_EXE_kraken-server"))
            .arg("--workspace").arg(&workspace).arg("--control-socket").arg(&socket)
            .arg("--codex").arg(fixtures.join("fake_server.py"))
            .arg("--claude").arg(fixtures.join("fake_claude.py"))
            .env("CLAUDE_CONFIG_DIR", &config)
            .env("KRAKEN_OWNER_HISTORY_FIXTURE", "1")
            .env("KRAKEN_OWNER_AUTO_FIXTURE", "1")
            .env("KRAKEN_OWNER_QUOTA_FIXTURE", "1")
            .env_remove("CODEX_CLIENT_VISUAL_FIXTURE")
            .spawn()?);
        let epoch = wait(|| {
            assert!(owner.0.try_wait().unwrap().is_none(), "owner stopped at startup");
            match call(&socket, Operation::OwnerHello { workspace: workspace.clone() }) {
                Ok(Reply::Hello { engine }) => Some(engine),
                _ => None,
            }
        });
        Ok((owner, epoch))
    };
    let preference = |engine: &str, update| {
        call(&socket, Operation::OwnerAutoCompaction {
            engine: engine.into(),
            workspace: workspace.clone(),
            update,
        }).unwrap()
    };
    let threshold = |engine: &str, target: &Path| {
        call(&socket, Operation::CompactionThreshold {
            engine: engine.into(),
            workspace: target.into(),
        }).unwrap()
    };
    let quota = |engine: &str, target: &Path, refresh| {
        call(&socket, Operation::OwnerQuota {
            engine: engine.into(),
            workspace: target.into(),
            refresh,
        }).unwrap()
    };
    let count = |thread: &str| {
        if thread == codex_thread {
            fs::read_to_string(workspace.join(".fixture-archive-stage")).map_or(0, |stage| stage.parse().unwrap())
        } else {
            fs::read_to_string(workspace.join("owner-auto-claude.log")).map_or(0, |log| log.lines().count())
        }
    };
    let step = |engine: &str, figures: &str, compact: bool| {
        for thread in [codex_thread, &claude_thread] {
            let before = count(thread);
            let id = new_session_id().unwrap();
            let received = call(&socket, Operation::Submit {
                engine: engine.into(),
                submission: Submission {
                    request_id: id.clone(),
                    workspace: workspace.clone(),
                    thread: thread.into(),
                    text: format!("Auto-compaction fixture: {figures}"),
                    model: None, effort: None,
                    service_tier: None,
                },
            }).unwrap();
            assert_eq!(settled(&socket, engine, &id, received), Reply::Accepted, "{thread} {figures}");
            wait(|| match call(&socket, Operation::Inspect {
                engine: engine.into(), workspace: workspace.clone(), thread: thread.into(),
            }).unwrap() {
                Reply::NativeView { view } if !view.running && view.outcome.as_deref() == Some("completed")
                    && (!compact || count(thread) > before) => Some(()),
                _ => None,
            });
            // Let the already-sent context reply be processed before asserting no dispatch or repeat.
            thread::sleep(Duration::from_millis(120));
            assert_eq!(count(thread), before + usize::from(compact), "{thread} {figures}");
        }
    };
    let (owner, epoch) = start()?;
    assert_eq!(preference(&epoch, None), Reply::OwnerAutoCompaction { percent: 40 });
    assert_eq!(threshold(&epoch, &workspace), Reply::CompactionThreshold { tokens: Some(42_000) });
    assert_eq!(threshold(&epoch, &scratch.0), Reply::WrongWorkspace);
    assert_eq!(quota(&epoch, &scratch.0, true), Reply::WrongWorkspace);
    let initial_usage = wait(|| match quota(&epoch, &workspace, false) {
        Reply::OwnerQuota { snapshot }
            if snapshot.status.codex == UsageState::Ready && snapshot.status.claude == UsageState::Ready
            => Some(snapshot.usage),
        _ => None,
    });
    for (provider, used) in [(Provider::Codex, 24), (Provider::Claude, 38)] {
        let window = initial_usage.summary_for(provider, None).unwrap().1;
        assert_eq!(window.used_percent, used);
        assert!(window.resets_at.is_some());
    }
    assert!(matches!(quota(&epoch, &workspace, true), Reply::OwnerQuota { .. }));
    let failed_usage = wait(|| match quota(&epoch, &workspace, false) {
        Reply::OwnerQuota { snapshot }
            if snapshot.status.codex == UsageState::RefreshFailed && snapshot.status.claude == UsageState::Ready
            => Some(snapshot.usage),
        _ => None,
    });
    assert_eq!(failed_usage, initial_usage);
    step(&epoch, "39999/100000", false);
    step(&epoch, "90000/unknown", false);
    step(&epoch, "40000/200000", false);
    step(&epoch, "40000/100000", true);
    let request = new_session_id()?;
    let accepted = call(&socket, Operation::Submit {
        engine: epoch.clone(), submission: Submission {
            request_id: request.clone(), workspace: workspace.clone(), thread: codex_thread.into(),
            text: "Wait for a queued auto-compaction fixture.".into(), model: None, effort: None,
            service_tier: None,
        }
    })?;
    assert_eq!(settled(&socket, &epoch, &request, accepted), Reply::Accepted);
    let turn = wait(|| match call(&socket, Operation::Inspect {
        engine: epoch.clone(), workspace: workspace.clone(), thread: codex_thread.into(),
    }).unwrap() {
        Reply::NativeView { view } if view.running => view.turn_id,
        _ => None,
    });
    let request = new_session_id()?;
    let queued = call(&socket, Operation::Followup {
        engine: epoch.clone(), request_id: request.clone(), thread: codex_thread.into(),
        workspace: workspace.clone(), turn_id: turn, text: "Queue at the compaction boundary.".into(),
        attachments: Vec::new(), mode: Followup::Queue,
    })?;
    assert_eq!(settled(&socket, &epoch, &request, queued), Reply::Accepted);
    thread::sleep(Duration::from_millis(120));
    assert_eq!(count(codex_thread), 1, "compaction overtook the queued response");
    assert_eq!(preference(&epoch, Some(AutoCompactionUpdate::Set { percent: 0 })), Reply::InvalidRequest);
    assert_eq!(preference(&epoch, Some(AutoCompactionUpdate::Initialize { percent: 55 })), Reply::OwnerAutoCompaction { percent: 55 });
    assert_eq!(preference(&epoch, Some(AutoCompactionUpdate::Set { percent: 63 })), Reply::OwnerAutoCompaction { percent: 63 });
    assert_eq!(preference(&epoch, Some(AutoCompactionUpdate::Initialize { percent: 23 })), Reply::OwnerAutoCompaction { percent: 63 });
    drop(owner);

    let (_owner, restarted) = start()?;
    assert_ne!(restarted, epoch);
    assert_eq!(preference(&epoch, None), Reply::EngineChanged);
    assert_eq!(threshold(&epoch, &workspace), Reply::EngineChanged);
    assert_eq!(quota(&epoch, &workspace, true), Reply::EngineChanged);
    assert_eq!(threshold(&restarted, &workspace), Reply::CompactionThreshold { tokens: Some(42_000) });
    assert_eq!(preference(&restarted, None), Reply::OwnerAutoCompaction { percent: 63 });
    step(&restarted, "50000/100000", false);
    step(&restarted, "126000/200000", true);
    for (thread, original) in [(codex_thread, "Original reply 1."), (&claude_thread, "Original Claude reply.")] {
        let mut cursor = None;
        let mut found = false;
        for _ in 0..6 {
            let page = page(history(&socket, &restarted, &workspace, thread, cursor));
            found |= page.entries.iter().any(|entry| entry.text == original);
            cursor = page.next;
            if cursor.is_none() {
                break;
            }
        }
        assert!(found, "{thread} lost its earlier reply");
    }
    fs::write(config.join("no-plan-usage"), [])?;
    assert!(matches!(quota(&restarted, &workspace, true), Reply::OwnerQuota { .. }));
    let usage = wait(|| match quota(&restarted, &workspace, false) {
        Reply::OwnerQuota { snapshot } if snapshot.status.claude == UsageState::Unavailable
            => Some(snapshot.usage),
        _ => None,
    });
    assert!(usage.buckets_for(Provider::Claude).next().is_none());
    Ok(())
}

#[test]
fn owner_reports_a_provider_retry_and_a_temporary_failure_for_the_same_turn() -> io::Result<()> {
    let scratch = Scratch(Path::new("/tmp").canonicalize()?.join(format!("kraken-rate-{}", new_session_id()?)));
    fs::DirBuilder::new().mode(0o700).create(&scratch.0)?;
    let workspace = scratch.0.join("project");
    let config = scratch.0.join("claude");
    let socket = scratch.0.join("owner.sock");
    fs::create_dir(&workspace)?;
    fs::create_dir(&config)?;
    fs::write(config.join("signed-in"), [])?;
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let mut server = Command::new(env!("CARGO_BIN_EXE_kraken-server"));
    server.arg("--workspace").arg(&workspace).arg("--control-socket").arg(&socket)
        .arg("--codex").arg(fixtures.join("fake_server.py"))
        .arg("--claude").arg(fixtures.join("fake_claude.py"))
        .env("CLAUDE_CONFIG_DIR", &config);
    provider_environment::require_isolation(&mut server, &workspace)?;
    let mut owner = FixtureChild(server.spawn()?);
    let epoch = wait(|| match call(&socket, Operation::OwnerHello { workspace: workspace.clone() }) {
        Ok(Reply::Hello { engine }) => Some(engine),
        _ => None,
    });
    let request = new_session_id()?;
    let created = call(&socket, Operation::Create {
        engine: epoch.clone(), request_id: request.clone(), workspace: workspace.clone(), vendor: NativeVendor::Anthropic,
    })?;
    let Reply::Created { thread: claude } = settled(&socket, &epoch, &request, created) else {
        panic!("missing Claude chat");
    };
    for (thread, provider, release) in [
        ("fixture-thread", "Codex", workspace.join("finish-codex-rate-limit")),
        (claude.as_str(), "Claude", config.join("finish-claude-rate-limit")),
    ] {
        let request = new_session_id()?;
        let submitted = call(&socket, Operation::Submit { engine: epoch.clone(), submission: Submission {
            request_id: request.clone(), thread: thread.into(), workspace: workspace.clone(),
            text: "Fixture provider throttles this turn".into(), model: None, effort: None, service_tier: None,
        } })?;
        assert_eq!(settled(&socket, &epoch, &request, submitted), Reply::Accepted);
        let inspect = || {
            let Reply::NativeView { view } = call(&socket, Operation::Inspect {
                engine: epoch.clone(), thread: thread.into(), workspace: workspace.clone(),
            }).unwrap() else { panic!("missing active turn view") };
            view
        };
        let retrying = wait(|| {
            let view = inspect();
            (view.rate_limit == Some(NativeRateLimit::Retrying)).then_some(view)
        });
        assert!(retrying.running && retrying.turn_id.is_some() && retrying.outcome.is_none());
        let viewer = Engine::attach_owner(socket.clone(), workspace.clone())?;
        viewer.send(Action::Resume(thread.into())).unwrap();
        wait(|| match viewer.events.try_recv() {
            Ok(Event::ProviderStatus { thread: id, status }) if id == thread
                && status == format!("{provider} is retrying this turn after a temporary rate limit") => Some(()),
            _ => None,
        });
        assert_eq!(inspect().turn_id, retrying.turn_id);
        fs::write(release, [])?;
        wait(|| match viewer.events.try_recv() {
            Ok(Event::TurnFinished { thread: id, status, .. }) if id == thread => {
                assert_eq!(status, format!("{provider} hit a temporary rate limit and ended the turn."));
                Some(())
            }
            _ => None,
        });
        let failed = inspect();
        assert!(!failed.running && failed.turn_id.is_none());
        assert_eq!(failed.outcome.as_deref(), Some("failed"));
        assert_eq!(failed.rate_limit, Some(NativeRateLimit::Temporary));
        viewer.stop();
    }
    assert!(owner.0.try_wait()?.is_none());
    Ok(())
}

#[test]
fn replacement_owner_recovers_claude_receipts_and_fences_the_previous_worker() -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    for (case, expected) in [
        ("before-write", Some("unknown")), ("first-prompt", Some("unknown")), ("stop", Some("stopped")),
        ("completed", Some("completed")), ("provider-interrupted", Some("interrupted")),
        ("unscoped-interruption", Some("unknown")), ("malformed", None),
        ("wrong-workspace", None), ("wrong-profile", None), ("account-changed", None),
    ] {
        let scratch = Scratch(Path::new("/tmp").canonicalize()?.join(format!("kraken-claude-journal-{}", new_session_id()?)));
        fs::DirBuilder::new().mode(0o700).create(&scratch.0)?;
        let workspace = scratch.0.join("project");
        let config = scratch.0.join("claude");
        let socket = scratch.0.join("owner.sock");
        let journal = socket.with_added_extension("claude-turns.json");
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
        fs::create_dir(&workspace)?;
        fs::create_dir(&config)?;
        fs::write(config.join("signed-in"), [])?;
        fs::write(config.join("worker-recovery-fixture"), [])?;
        fs::write(config.join("recovery-account"), "a@example.test")?;
        fs::write(config.join("hold-interrupt-result"), [])?;
        let before_write = case == "before-write";
        let missing_history = before_write || case == "first-prompt";
        if before_write {
            fs::write(config.join("hold-writer-initialize"), [])?;
        }
        let spawn = |profile: &Path| -> io::Result<FixtureChild> {
            let mut server = Command::new(env!("CARGO_BIN_EXE_kraken-server"));
            server.arg("--workspace").arg(&workspace).arg("--control-socket").arg(&socket)
                .arg("--codex").arg(fixtures.join("fake_server.py")).arg("--claude").arg(fixtures.join("fake_claude.py"))
                .env("CLAUDE_CONFIG_DIR", profile);
            provider_environment::require_isolation(&mut server, &workspace)?;
            Ok(FixtureChild(server.spawn()?))
        };
        let hello = || wait(|| match call(&socket, Operation::OwnerHello { workspace: workspace.clone() }) {
            Ok(Reply::Hello { engine }) => Some(engine),
            _ => None,
        });
        let mut first = spawn(&config)?;
        let epoch = hello();
        let request = new_session_id()?;
        let created = call(&socket, Operation::Create {
            engine: epoch.clone(), request_id: request.clone(), workspace: workspace.clone(), vendor: NativeVendor::Anthropic,
        })?;
        let Reply::Created { thread } = settled(&socket, &epoch, &request, created) else {
            panic!("{case}: missing Claude chat");
        };
        let session = kraken::claude_store::session_id(&thread).unwrap();
        let saved_chat = kraken::claude_store::session_file(&config.join("projects"), &workspace, session);
        let inspect = |engine: &str| {
            let reply = call(&socket, Operation::Inspect {
                engine: engine.into(), thread: thread.clone(), workspace: workspace.clone(),
            }).unwrap();
            let Reply::NativeView { view } = reply else { panic!("{case}: {reply:?}") };
            view
        };
        let submit = |engine: &str, text: &str| -> io::Result<Reply> {
            let id = new_session_id()?;
            let reply = call(&socket, Operation::Submit { engine: engine.into(), submission: Submission {
                request_id: id.clone(), thread: thread.clone(), workspace: workspace.clone(),
                text: text.into(), model: None, effort: None, service_tier: None,
            } })?;
            Ok(settled(&socket, engine, &id, reply))
        };
        let original = match case {
            "before-write" => "This original prompt did not reach the worker.",
            "first-prompt" => "Hold before saving the first Claude prompt",
            "stop" => "Wait for stop",
            "provider-interrupted" => "Interrupt Claude during approval",
            "unscoped-interruption" => "Report an interruption with no prompt receipt",
            _ => "Finish this Claude turn and exit",
        };
        if before_write {
            let sent = call(&socket, Operation::Submit { engine: epoch.clone(), submission: Submission {
                request_id: new_session_id()?, thread: thread.clone(), workspace: workspace.clone(),
                text: original.repeat(2_200), model: None, effort: None, service_tier: None,
            } })?;
            assert_eq!(sent, Reply::Pending);
        } else {
            assert_eq!(submit(&epoch, original)?, Reply::Accepted, "{case}");
        }
        let record = || -> serde_json::Value {
            let value: serde_json::Value = serde_json::from_slice(&fs::read(&journal).unwrap()).unwrap();
            value["turns"][0].clone()
        };
        let marker = if before_write { "writer-initialize-paused" } else { "worker-pid" };
        let pid = wait(|| fs::read_to_string(config.join(marker)).ok()?.trim().parse::<i32>().ok());
        let admission = wait(|| {
            let saved = record();
            saved["account"].as_str().is_some().then_some(saved)
        });
        assert_eq!(fs::metadata(&journal)?.permissions().mode() & 0o777, 0o600);
        assert_eq!(admission["session"], session);
        assert!(kraken::claude_store::is_uuid(admission["prompt"].as_str().unwrap()));
        assert!(!fs::read_to_string(&journal)?.contains(original));
        if case == "stop" {
            let turn_id = wait(|| inspect(&epoch).turn_id);
            let id = new_session_id()?;
            let reply = call(&socket, Operation::Stop {
                engine: epoch.clone(), request_id: id.clone(), workspace: workspace.clone(), thread: thread.clone(), turn_id,
            })?;
            assert_eq!(settled(&socket, &epoch, &id, reply), Reply::Accepted);
            assert_eq!(record()["stop_requested"], true);
        } else if !missing_history {
            let outcome = match case {
                "provider-interrupted" => "interrupted",
                "unscoped-interruption" => "unknown",
                _ => "completed",
            };
            if outcome != "completed" {
                wait(|| inspect(&epoch).interaction.is_some().then_some(()));
                fs::write(config.join("finish-interrupted-turn"), [])?;
            }
            let terminal = wait(|| {
                let view = inspect(&epoch);
                (view.outcome.as_deref() == Some(outcome)).then_some(view)
            });
            assert!(!terminal.running && terminal.interaction.is_none());
            assert_eq!(record()["receipt"], outcome);
            assert_eq!(record()["stop_requested"], false);
        } else {
            let receipt = if before_write { "sending" } else { "accepted" };
            wait(|| (record()["receipt"] == receipt).then_some(()));
            assert!(!saved_chat.exists());
        }
        first.0.kill()?;
        assert!(!first.0.wait()?.success());
        if case == "malformed" {
            fs::write(&journal, b"{garbled")?;
        } else if case == "wrong-workspace" {
            let mut value: serde_json::Value = serde_json::from_slice(&fs::read(&journal)?)?;
            value["workspace"] = serde_json::json!(scratch.0);
            fs::write(&journal, serde_json::to_vec(&value)?)?;
        } else if case == "account-changed" {
            fs::write(config.join("recovery-account"), "b@example.test")?;
        }
        let mut profile = config.clone();
        if case == "wrong-profile" {
            profile = scratch.0.join("other-profile");
            fs::create_dir(&profile)?;
            fs::write(profile.join("signed-in"), [])?;
            fs::write(profile.join("recovery-account"), "a@example.test")?;
        }
        let mut replacement = spawn(&profile)?;
        let next = hello();
        assert_ne!(next, epoch);
        if missing_history {
            assert_eq!(unsafe { libc::kill(pid, 0) }, 0, "the orphan exited before the test");
            let blocked = inspect(&next);
            assert!(blocked.recovering && blocked.turn_id.is_none() && blocked.interaction.is_none());
            assert_eq!(submit(&next, "Draft sent too soon")?, Reply::Busy);
            assert!(!saved_chat.exists());
            assert_eq!(unsafe { libc::kill(pid, libc::SIGKILL) }, 0);
            if before_write {
                fs::remove_file(config.join("hold-writer-initialize"))?;
            }
        }
        let view = wait(|| {
            let view = inspect(&next);
            (!view.running && !view.recovering && view.outcome.as_deref() == expected).then_some(view)
        });
        assert_eq!(view.recovered, expected.is_some(), "{case}");
        assert!(view.interaction.is_none());
        if missing_history {
            assert!(page(history(&socket, &next, &workspace, &thread, None)).entries.is_empty());
            assert_eq!(submit(&next, "Finish this Claude turn and exit")?, Reply::Accepted);
            wait(|| (inspect(&next).outcome.as_deref() == Some("completed")).then_some(()));
            let log = fs::read_to_string(&saved_chat)?;
            assert_eq!(log.matches("Finish this Claude turn and exit").count(), 1);
            assert!(!log.contains("Draft sent too soon") && !log.contains(original));
        } else {
            assert_eq!(fs::read_to_string(&saved_chat)?.matches(original).count(), 1, "{case}");
        }
        if case == "provider-interrupted" {
            let follow_up = "Finish this Claude turn and exit";
            assert!(!fs::read_to_string(&saved_chat)?.contains(follow_up));
            assert_eq!(submit(&next, follow_up)?, Reply::Accepted);
            wait(|| (inspect(&next).outcome.as_deref() == Some("completed")).then_some(()));
            let log = fs::read_to_string(saved_chat)?;
            assert_eq!(log.matches(follow_up).count(), 1);
            assert_eq!(log.matches(original).count(), 1);
        }
        assert!(replacement.0.try_wait()?.is_none());
    }
    Ok(())
}

#[test]
fn claude_worker_exit_keeps_the_chat_and_never_replays_an_unconfirmed_turn() -> io::Result<()> {
    let scratch = Scratch(Path::new("/tmp").canonicalize()?.join(format!("kraken-claude-loss-{}", new_session_id()?)));
    fs::DirBuilder::new().mode(0o700).create(&scratch.0)?;
    let workspace = scratch.0.join("project");
    let config = scratch.0.join("claude");
    let socket = scratch.0.join("owner.sock");
    fs::create_dir(&workspace)?;
    fs::create_dir(&config)?;
    fs::write(config.join("signed-in"), [])?;
    fs::write(config.join("worker-recovery-fixture"), [])?;
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let mut server = Command::new(env!("CARGO_BIN_EXE_kraken-server"));
    server.arg("--workspace").arg(&workspace).arg("--control-socket").arg(&socket)
        .arg("--codex").arg(fixtures.join("fake_server.py"))
        .arg("--claude").arg(fixtures.join("fake_claude.py"))
        .env("CLAUDE_CONFIG_DIR", &config);
    provider_environment::require_isolation(&mut server, &workspace)?;
    let mut owner = FixtureChild(server.spawn()?);
    let epoch = wait(|| {
        assert!(owner.0.try_wait().unwrap().is_none());
        match call(&socket, Operation::OwnerHello { workspace: workspace.clone() }) {
            Ok(Reply::Hello { engine }) => Some(engine),
            _ => None,
        }
    });
    let id = new_session_id()?;
    let created = call(&socket, Operation::Create {
        engine: epoch.clone(), request_id: id.clone(), workspace: workspace.clone(), vendor: NativeVendor::Anthropic,
    })?;
    let Reply::Created { thread } = settled(&socket, &epoch, &id, created) else { panic!("missing Claude chat") };
    let session = kraken::claude_store::session_id(&thread).unwrap();
    let archive = kraken::claude_store::session_file(&config.join("projects"), &workspace, session);
    let inspect = || {
        let Reply::NativeView { view } = call(&socket, Operation::Inspect {
            engine: epoch.clone(), thread: thread.clone(), workspace: workspace.clone(),
        }).unwrap() else { panic!("missing view") };
        view
    };
    let submit = |text: &str| -> io::Result<()> {
        let id = new_session_id()?;
        let reply = call(&socket, Operation::Submit { engine: epoch.clone(), submission: Submission {
            request_id: id.clone(), thread: thread.clone(), workspace: workspace.clone(),
            text: text.into(), model: None, effort: None, service_tier: None,
        } })?;
        assert_eq!(settled(&socket, &epoch, &id, reply), Reply::Accepted);
        Ok(())
    };
    let marker = config.join("worker-pid");
    let pid = || wait(|| fs::read_to_string(&marker).ok()?.trim().parse::<i32>().ok());
    let kill = || {
        let pid = pid();
        if unsafe { libc::kill(pid, libc::SIGKILL) } == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    };
    let outcome = |expected: &str| wait(|| {
        let view = inspect();
        (!view.running && view.outcome.as_deref() == Some(expected)).then_some(view)
    });

    submit("Hold before saving the first Claude prompt")?;
    let viewer = Engine::attach_owner(socket.clone(), workspace.clone())?;
    viewer.send(Action::Resume(thread.clone())).unwrap();
    wait(|| match viewer.events.try_recv() {
        Ok(Event::TurnAccepted { thread: id }) if id == thread => Some(()),
        _ => None,
    });
    kill()?;
    assert!(outcome("unknown").recovered);
    assert!(!archive.exists());
    wait(|| match viewer.events.try_recv() {
        Ok(Event::TurnRecoveryNotice { thread: id, status }) if id == thread => {
            assert_eq!(status, "Claude Code could not confirm the turn outcome.");
            Some(())
        }
        _ => None,
    });
    assert!(page(history(&socket, &epoch, &workspace, &thread, None)).entries.is_empty());
    fs::remove_file(&marker)?;

    submit("Finish this Claude turn and exit")?;
    assert!(!outcome("completed").recovered);
    let finished = fs::read_to_string(&archive)?;
    assert_eq!(finished.matches("Finish this Claude turn and exit").count(), 1);
    let last_pid = pid();
    wait(|| (unsafe { libc::kill(last_pid, 0) } == -1).then_some(()));
    fs::remove_file(&marker)?;

    let original = "Send a stale result before this Claude approval";
    submit(original)?;
    let approval = wait(|| match inspect().interaction {
        Some(NativeInteraction::Command { request, .. }) => Some(request),
        _ => None,
    });
    assert!(inspect().running);
    kill()?;
    let lost = outcome("unknown");
    assert!(lost.recovered && lost.interaction.is_none());
    assert_ne!(call(&socket, Operation::Resolve {
        engine: epoch.clone(), thread: thread.clone(), workspace: workspace.clone(), request: approval,
        decision: NativeDecision::Command { accepted: true },
    })?, Reply::Accepted);
    let before_followup = fs::read_to_string(&archive)?;
    assert_eq!(before_followup.matches(original).count(), 1);
    assert!(!before_followup.contains("Tool allowed."));
    assert!(!before_followup.contains("Held in the composer"));
    fs::remove_file(&marker)?;

    submit("Held in the composer and sent explicitly")?;
    outcome("completed");
    let saved = fs::read_to_string(&archive)?;
    assert_eq!(saved.matches(original).count(), 1);
    assert_eq!(saved.matches("Held in the composer and sent explicitly").count(), 1);

    fs::write(config.join("hold-interrupt-result"), [])?;
    fs::remove_file(&marker)?;
    submit("Wait for stop")?;
    let turn_id = wait(|| inspect().turn_id);
    let id = new_session_id()?;
    let reply = call(&socket, Operation::Stop {
        engine: epoch.clone(), request_id: id.clone(), workspace: workspace.clone(), thread: thread.clone(), turn_id,
    })?;
    assert_eq!(settled(&socket, &epoch, &id, reply), Reply::Accepted);
    kill()?;
    assert!(!outcome("stopped").recovered);
    viewer.stop();
    Ok(())
}

#[test]
fn chat_owner_runs_and_removes_only_the_selected_queue_item() -> io::Result<()> {
    let scratch = Scratch(Path::new("/tmp").canonicalize()?.join(format!("kraken-queue-{}", new_session_id()?)));
    fs::DirBuilder::new().mode(0o700).create(&scratch.0)?;
    let workspace = scratch.0.join("project");
    let claude = scratch.0.join("claude");
    let socket = scratch.0.join("owner.sock");
    fs::create_dir(&workspace)?;
    fs::create_dir(&claude)?;
    fs::write(claude.join("signed-in"), [])?;
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let mut server = Command::new(env!("CARGO_BIN_EXE_kraken-server"));
    server.arg("--workspace").arg(&workspace).arg("--control-socket").arg(&socket)
        .arg("--codex").arg(fixtures.join("fake_server.py"))
        .arg("--claude").arg(fixtures.join("fake_claude.py"))
        .env("CLAUDE_CONFIG_DIR", &claude)
        .env("KRAKEN_OWNER_QUEUE_FIXTURE", "1")
        .env_remove("CODEX_CLIENT_VISUAL_FIXTURE");
    provider_environment::require_isolation(&mut server, &workspace)?;
    let mut owner = FixtureChild(server.spawn()?);
    let epoch = wait(|| {
        assert!(owner.0.try_wait().unwrap().is_none(), "chat owner stopped before opening its socket");
        match call(&socket, Operation::OwnerHello { workspace: workspace.clone() }) {
            Ok(Reply::Hello { engine }) => Some(engine),
            _ => None,
        }
    });
    let id = new_session_id()?;
    let created = call(&socket, Operation::Create {
        engine: epoch.clone(), request_id: id.clone(), workspace: workspace.clone(), vendor: NativeVendor::Anthropic,
    })?;
    let Reply::Created { thread: claude_thread } = settled(&socket, &epoch, &id, created) else {
        panic!("expected a disposable Claude chat");
    };
    for (thread, prompt) in [("fixture-thread", "Hold the background turn"), (&claude_thread, "Wait for stop")] {
        let request = new_session_id()?;
        let sent = call(&socket, Operation::Submit { engine: epoch.clone(), submission: Submission {
            request_id: request.clone(), workspace: workspace.clone(), thread: thread.into(),
            text: prompt.into(), model: None, effort: None,
            service_tier: None,
        } })?;
        assert_eq!(settled(&socket, &epoch, &request, sent), Reply::Accepted);
        let inspect = || {
            let Reply::NativeView { view } = call(&socket, Operation::Inspect {
                engine: epoch.clone(), thread: thread.into(), workspace: workspace.clone(),
            }).unwrap() else { panic!("expected native view for {thread}") };
            view
        };
        let turn = wait(|| inspect().turn_id);
        let sidebar = call(&socket, Operation::OwnerSidebar { engine: epoch.clone(), workspace: workspace.clone() })?;
        assert!(matches!(sidebar, Reply::OwnerSidebar { running, .. } if running == [thread]));
        let enqueue = |text: &str| -> io::Result<String> {
            let request = new_session_id()?;
            let queued = call(&socket, Operation::Followup {
                engine: epoch.clone(), request_id: request.clone(), workspace: workspace.clone(), thread: thread.into(),
                turn_id: turn.clone(), text: text.into(), attachments: Vec::new(), mode: Followup::Queue,
            })?;
            assert_eq!(settled(&socket, &epoch, &request, queued), Reply::Accepted);
            Ok(request)
        };
        let discarded = enqueue("Queue for owner: remove this item.")?;
        let kept = enqueue("Queue for owner: execute this item once.")?;
        let list_matches = |ids: &[&str]| inspect().queue.map_or(ids.is_empty(), |queue| {
            queue.items.iter().map(|entry| entry.id.as_str()).eq(ids.iter().copied())
        });
        wait(|| list_matches(&[&discarded, &kept]).then_some(()));
        let change = |target: &str, scope: &Path, item: &str, change, id: &str| {
            let first = call(&socket, Operation::ChangeQueue {
                engine: epoch.clone(), request_id: id.into(), workspace: scope.to_owned(), thread: target.into(),
                item: item.into(), change,
            }).unwrap();
            settled(&socket, &epoch, id, first)
        };
        assert_eq!(change(thread, &scratch.0, &discarded, QueueChange::Remove, &new_session_id()?),
            Reply::WrongWorkspace);
        assert_eq!(change("unrelated-chat", &workspace, &discarded, QueueChange::Remove, &new_session_id()?),
            Reply::InvalidRequest);
        assert_eq!(change(thread, &workspace, &kept, QueueChange::Run, &new_session_id()?), Reply::Busy);
        let request = new_session_id()?;
        assert_eq!(change(thread, &workspace, &discarded, QueueChange::Remove, &request), Reply::Accepted);
        assert_eq!(change(thread, &workspace, &discarded, QueueChange::Remove, &request), Reply::Accepted);
        assert_eq!(change(thread, &workspace, &kept, QueueChange::Remove, &request), Reply::InvalidRequest);
        wait(|| list_matches(&[&kept]).then_some(()));
        assert_eq!(inspect().turn_id.as_deref(), Some(turn.as_str()));
        assert_eq!(change(thread, &workspace, &discarded, QueueChange::Remove, &new_session_id()?),
            Reply::InvalidRequest);
        let stop = new_session_id()?;
        let stopped = call(&socket, Operation::Stop {
            engine: epoch.clone(), request_id: stop.clone(), workspace: workspace.clone(),
            thread: thread.into(), turn_id: turn,
        })?;
        assert_eq!(settled(&socket, &epoch, &stop, stopped), Reply::Accepted);
        wait(|| (!inspect().running).then_some(()));
        if thread == "fixture-thread" {
            fs::write(workspace.join(".fixture-unrelated-queue-turn"), [])?;
            assert_eq!(change(thread, &workspace, &kept, QueueChange::Run, &new_session_id()?),
                Reply::RequestFailed { message: "Queue item was not started".into() });
            wait(|| (!inspect().running && list_matches(&[&kept])).then_some(()));
        }
        let request = new_session_id()?;
        assert_eq!(change(thread, &workspace, &kept, QueueChange::Run, &request), Reply::Accepted);
        assert_eq!(change(thread, &workspace, &kept, QueueChange::Run, &request), Reply::Accepted);
        wait(|| (list_matches(&[]) && inspect().outcome.as_deref() == Some("completed")).then_some(()));
        assert_eq!(change(thread, &workspace, &kept, QueueChange::Run, &new_session_id()?), Reply::InvalidRequest);
        if thread == "fixture-thread" {
            assert_eq!(fs::read_to_string(workspace.join("owner-queue.log"))?,
                format!("remove {discarded}\nrun {kept}\n"));
        } else {
            let saved = page(history(&socket, &epoch, &workspace, thread, None));
            assert_eq!(saved.entries.iter().filter(|entry| entry.text == "Queue for owner: execute this item once.").count(), 1);
            assert!(saved.entries.iter().all(|entry| entry.text != "Queue for owner: remove this item."));
        }
    }
    Ok(())
}

#[test]
fn chat_owner_keeps_the_same_turn_and_approval_after_viewer_death() -> io::Result<()> {
    let root = Path::new("/tmp")
        .canonicalize()?
        .join(format!("kraken-owner-{}", new_session_id()?));
    fs::DirBuilder::new().mode(0o700).create(&root)?;
    let scratch = Scratch(root);
    let workspace = scratch.0.join("project");
    let other = scratch.0.join("other");
    let socket = scratch.0.join("owner.sock");
    let claude = scratch.0.join("claude");
    fs::create_dir(&workspace)?;
    fs::create_dir(&other)?;
    fs::create_dir(&claude)?;
    fs::write(claude.join("signed-in"), [])?;
    let waiting_viewer = Engine::attach_owner(socket.clone(), workspace.clone())?;
    assert!(matches!(
        waiting_viewer.events.recv_timeout(Duration::from_secs(4)).unwrap(),
        Event::OwnerDisconnected
    ));
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let mut server = Command::new(env!("CARGO_BIN_EXE_kraken-server"));
    server
        .arg("--workspace")
        .arg(&workspace)
        .arg("--control-socket")
        .arg(&socket)
        .arg("--codex")
        .arg(fixtures.join("fake_server.py"))
        .arg("--claude")
        .arg(fixtures.join("fake_claude.py"))
        .env("CLAUDE_CONFIG_DIR", claude)
        .env("KRAKEN_OWNER_HISTORY_FIXTURE", "1")
        .env_remove("CODEX_CLIENT_VISUAL_FIXTURE");
    provider_environment::require_isolation(&mut server, &workspace)?;
    let mut owner = FixtureChild(server.spawn()?);
    let epoch = wait(|| {
        assert!(
            owner.0.try_wait().unwrap().is_none(),
            "owner exited before opening its socket"
        );
        match call(&socket, Operation::Hello) {
            Ok(Reply::Hello { engine }) => Some(engine),
            _ => None,
        }
    });
    assert!(matches!(
        waiting_viewer.events.recv_timeout(Duration::from_secs(4)).unwrap(),
        Event::Account { mode: "Workspace owner", .. }
    ));
    let text = "# Review notes\nFixture source line 🦀\n";
    fs::write(workspace.join("review-notes.md"), text)?;
    let outside = other.join("unrelated.md");
    fs::write(&outside, "A different workspace’s file")?;
    std::os::unix::fs::symlink(&outside, workspace.join("outside.md"))?;
    let preview = |scope: &Path, target: &str| {
        waiting_viewer.send(Action::PreviewFile {
            workspace: scope.into(),
            reference: FileReference::parse(target).unwrap(),
        }).unwrap();
        wait(|| match waiting_viewer.events.try_recv() {
            Ok(Event::WorkspaceFile(result)) => Some(result),
            _ => None,
        })
    };
    let opened = preview(&workspace, "review-notes.md#L2").unwrap();
    assert_eq!(opened.text, text);
    assert_eq!(opened.line, Some(2));
    assert!(preview(&workspace, "outside.md").is_err());
    assert!(preview(&workspace, outside.to_str().unwrap()).is_err());
    assert!(preview(&other, "unrelated.md").is_err());
    waiting_viewer.stop();
    assert_eq!(
        call(
            &socket,
            Operation::Create {
                engine: epoch.clone(),
                request_id: new_session_id()?,
                workspace: other.clone(),
                vendor: NativeVendor::OpenAI,
            }
        )?,
        Reply::WrongWorkspace
    );
    assert_eq!(
        history(&socket, &epoch, &workspace, "owner-foreign-thread", None),
        Reply::WrongWorkspace
    );
    assert!(Engine::attach_owner(socket.clone(), other.clone()).is_err());

    let viewer = |mode| -> io::Result<FixtureChild> {
        Ok(FixtureChild(
            Command::new(std::env::current_exe()?)
                .args(["--ignored", "--exact", "chat_owner_viewer_child"])
                .env("KRAKEN_CHAT_OWNER_FIXTURE_ROOT", &scratch.0)
                .env("KRAKEN_CHAT_OWNER_FIXTURE_MODE", mode)
                .spawn()?,
        ))
    };
    let mut first = viewer("open")?;
    let before: OpenChat = wait(|| {
        assert!(
            first.0.try_wait().unwrap().is_none(),
            "viewer exited before reaching approval"
        );
        fs::read(scratch.0.join("open.json"))
            .ok()
            .and_then(|data| serde_json::from_slice(&data).ok())
    });
    assert_eq!(before.engine, epoch);
    first.0.kill()?;
    assert!(!first.0.wait()?.success());
    assert!(owner.0.try_wait()?.is_none());
    assert_eq!(before.inspect(&socket), before.view);

    let mut reopened = viewer("reopen")?;
    assert!(wait(|| reopened.0.try_wait().unwrap()).success());
    assert_eq!(
        fs::read_to_string(workspace.join("owner-fixture.log"))?,
        "send\nqueue\napprove\n"
    );

    let submit = |id: &str, thread: &str, text: &str| -> io::Result<Reply> {
        let sent = call(
            &socket,
            Operation::Submit {
                engine: epoch.clone(),
                submission: Submission {
                    request_id: id.into(),
                    workspace: workspace.clone(),
                    thread: thread.into(),
                    text: text.into(),
                    model: None,
                    effort: None,
                    service_tier: None,
                },
            },
        )?;
        Ok(settled(&socket, &epoch, id, sent))
    };
    let archive = "fixture-rewritten-history";
    assert_eq!(
        submit(&new_session_id()?, archive, "Provider compacts during this turn.")?,
        Reply::Accepted
    );
    wait(|| workspace.join(".fixture-archive-stage").is_file().then_some(()));
    let read_page = |cursor| page(history(&socket, &epoch, &workspace, archive, cursor));
    let first = read_page(None);
    assert!(first.entries.iter().any(|item| item.text == "Reply after compaction 1."));
    let mut entries = first.entries;
    let mut cursor = first.next;
    for _ in 0..4 {
        let Some(next) = cursor else { break };
        let older = read_page(Some(next));
        entries.extend(older.entries);
        cursor = older.next;
    }
    assert!(cursor.is_none(), "the archived history cursor should reach the oldest page");
    assert_eq!(entries.iter().filter(|item| item.text == "Original reply 6.").count(), 1);
    assert!(entries.iter().any(|item| {
        item.text == "Original attached image." && item.images == [workspace.join("original.png")]
    }));
    assert!(entries.iter().any(|item| item.text == "Saved tool output."));

    let compact = |request: &str, thread: &str, workspace: &Path, engine: &str| {
        call(&socket, Operation::Compact {
            engine: engine.into(),
            request_id: request.into(),
            thread: thread.into(),
            workspace: workspace.into(),
        }).unwrap()
    };
    let request = new_session_id()?;
    assert_eq!(compact(&request, archive, &other, &epoch), Reply::WrongWorkspace);
    assert_eq!(compact(&request, archive, &workspace, "expired"), Reply::EngineChanged);
    let first = compact(&request, archive, &workspace, &epoch);
    assert_eq!(settled(&socket, &epoch, &request, first), Reply::Accepted);
    assert_eq!(compact(&request, archive, &workspace, &epoch), Reply::Accepted);
    assert_eq!(fs::read_to_string(workspace.join(".fixture-archive-stage"))?, "2");
    assert!(read_page(None).entries.iter().any(|entry| entry.text == "Reply after compaction 2."));

    let large = page(history(&socket, &epoch, &workspace, "fixture-large-history", None));
    assert!(large.entries.iter().any(|item| {
        item.role == "Result" && item.text.len() == "fixture output\n".len() * 1_120_000
    }));
    assert!(large.next.is_some());

    assert_eq!(
        submit(
            &new_session_id()?,
            &before.submission.thread,
            "Exit the App Server"
        )?,
        Reply::Unavailable
    );
    assert_eq!(
        call(&socket, Operation::Hello)?,
        Reply::Hello {
            engine: epoch.clone()
        }
    );
    let create = new_session_id()?;
    let created = call(
        &socket,
        Operation::Create {
            engine: epoch.clone(),
            request_id: create.clone(),
            workspace: workspace.clone(),
            vendor: NativeVendor::Anthropic,
        },
    )?;
    let Reply::Created { thread } = settled(&socket, &epoch, &create, created) else {
        panic!("Claude should be available while Codex is stopped");
    };
    assert_eq!(
        submit(&new_session_id()?, &thread, "Say hello")?,
        Reply::Accepted
    );
    wait(|| {
        match call(
            &socket,
            Operation::Inspect {
                engine: epoch.clone(),
                thread: thread.clone(),
                workspace: workspace.clone(),
            },
        )
        .unwrap()
        {
            Reply::NativeView { view } if view.outcome.as_deref() == Some("completed") => Some(()),
            _ => None,
        }
    });
    assert!(page(history(&socket, &epoch, &workspace, &thread, None))
        .entries.iter().any(|item| item.role == "Claude" && item.text == "Hello from Claude."));
    let request = new_session_id()?;
    let first = compact(&request, &thread, &workspace, &epoch);
    assert_eq!(settled(&socket, &epoch, &request, first), Reply::Accepted);
    assert_eq!(compact(&request, &thread, &workspace, &epoch), Reply::Accepted);

    assert_eq!(unsafe { libc::kill(owner.0.id() as i32, libc::SIGTERM) }, 0);
    assert!(wait(|| owner.0.try_wait().unwrap()).success());
    assert!(!socket.exists());
    Ok(())
}

#[test]
#[ignore = "subprocess driven by the chat owner lifecycle fixture"]
fn chat_owner_viewer_child() {
    let root = PathBuf::from(std::env::var_os("KRAKEN_CHAT_OWNER_FIXTURE_ROOT").unwrap());
    let workspace = root.join("project");
    let socket = root.join("owner.sock");
    let Reply::Hello { engine } = call(&socket, Operation::Hello).unwrap() else {
        unreachable!()
    };
    if std::env::var("KRAKEN_CHAT_OWNER_FIXTURE_MODE").as_deref() == Ok("open") {
        let request_id = new_session_id().unwrap();
        let created = call(
            &socket,
            Operation::Create {
                engine: engine.clone(),
                request_id: request_id.clone(),
                workspace: workspace.clone(),
                vendor: NativeVendor::OpenAI,
            },
        )
        .unwrap();
        let Reply::Created { thread } = settled(&socket, &engine, &request_id, created) else {
            panic!("chat was not created");
        };
        let submission = Submission {
            request_id: new_session_id().unwrap(),
            workspace,
            thread,
            text: "Keep this approval for the next viewer.".into(),
            model: None,
            effort: None,
            service_tier: None,
        };
        let sent = call(
            &socket,
            Operation::Submit {
                engine: engine.clone(),
                submission: submission.clone(),
            },
        )
        .unwrap();
        assert_eq!(
            settled(&socket, &engine, &submission.request_id, sent),
            Reply::Accepted
        );
        let mut opened = OpenChat {
            engine,
            submission,
            queue_request: new_session_id().unwrap(),
            view: NativeView {
                running: false,
                recovering: false,
                recovered: false,
                turn_id: None,
                outcome: None,
                settled_notice: None,
                rate_limit: None,
                turn_usage: None,
                interaction: None,
                plan: None,
                queue: None,
                local_ollama_model: None,
            },
        };
        opened.view = wait(|| {
            let view = opened.inspect(&socket);
            (matches!(&view.interaction, Some(NativeInteraction::Command { .. }))
                && view.plan.is_some())
            .then_some(view)
        });
        assert!(opened.view.running && opened.view.turn_id.is_some());
        assert_eq!(
            opened.view.plan.as_deref(),
            Some("Recovery plan\n\nDone · Open the chat\n\nIn progress · Review the request")
        );
        let active = opened.goal(&socket, None);
        assert_eq!(active.status, "active");
        let paused = opened.goal(
            &socket,
            Some(NativeGoalChange::Pause {
                revision: active.revision.unwrap(),
            }),
        );
        assert_eq!(paused.status, "paused");
        assert_eq!(opened.queue(&socket), Reply::Accepted);
        opened.view = wait(|| {
            let view = opened.inspect(&socket);
            view.queue
                .as_ref()
                .is_some_and(|queue| queue.items.iter().any(|item| item.id == "owner-queued"))
                .then_some(view)
        });
        fs::write(root.join("open.json"), serde_json::to_vec(&opened).unwrap()).unwrap();
        loop {
            thread::park();
        }
    }

    let opened: OpenChat =
        serde_json::from_slice(&fs::read(root.join("open.json")).unwrap()).unwrap();
    assert_eq!(opened.engine, engine);
    assert_eq!(opened.inspect(&socket), opened.view);
    assert_eq!(opened.goal(&socket, None).status, "paused");
    let recovered = page(history(
        &socket, &engine, &workspace, &opened.submission.thread, None,
    ));
    assert!(recovered.entries.iter().any(|item| item.role == "You" && item.text == opened.submission.text));
    assert!(recovered.entries.iter().any(|item| item.role == "Codex" && item.text == "I need approval to finish the check."));
    assert_eq!(opened.queue(&socket), Reply::Accepted);
    assert_eq!(
        call(
            &socket,
            Operation::Submit {
                engine: engine.clone(),
                submission: opened.submission.clone(),
            }
        )
        .unwrap(),
        Reply::Accepted
    );
    let Some(NativeInteraction::Command { request, .. }) = opened.view.interaction else {
        unreachable!()
    };
    let resolve = || Operation::Resolve {
        engine: engine.clone(),
        thread: opened.submission.thread.clone(),
        workspace: opened.submission.workspace.clone(),
        request,
        decision: NativeDecision::Command { accepted: true },
    };
    let viewer = Engine::attach_owner(socket.clone(), workspace.clone()).unwrap();
    assert!(matches!(viewer.events.recv_timeout(Duration::from_secs(4)).unwrap(),
        Event::Account { mode: "Workspace owner", .. }));
    viewer.send(Action::List(ThreadQuery {
        workspace, search: String::new(), archived: false, pinned_only: false, cursor: None,
    })).unwrap();
    let Event::Threads(catalog) = viewer.events.recv_timeout(Duration::from_secs(4)).unwrap() else {
        panic!("the attached viewer did not receive the owner's catalog");
    };
    let thread = opened.submission.thread.clone();
    assert!(catalog.rows.iter().any(|row| row.id == thread));
    viewer.send(Action::Resume(thread.clone())).unwrap();
    let deadline = Instant::now() + Duration::from_secs(6);
    let (mut attached, mut running, mut approval, mut goal, mut plan, mut queue) =
        (false, false, false, false, false, false);
    let mut history_cursor = None;
    while !(attached && history_cursor.is_some() && running && approval && goal && plan && queue) {
        match viewer.events.recv_timeout(deadline.saturating_duration_since(Instant::now())).unwrap() {
            Event::Attached(id) if id == thread => attached = true,
            Event::History { thread: id, page, older: false, next } if id == thread => {
                assert!(page.plain_text().contains("I need approval to finish the check."));
                history_cursor = next;
            }
            Event::TurnAccepted { thread: id } if id == thread => running = true,
            Event::Approval { request: id, .. } if id == request => approval = true,
            Event::Plan { thread: id, text } if id == thread => plan = text.contains("Recovery plan"),
            Event::Queue { thread: id, items } if id == thread => {
                queue = items.iter().any(|item| item.id == "owner-queued");
            }
            Event::Goal { thread: id, goal: Some(value), .. } if id == thread => goal = value.status == "paused",
            _ => {}
        }
    }
    viewer.send(Action::OlderHistory { thread: thread.clone(), cursor: history_cursor.unwrap() }).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Event::History { thread: id, older: true, page, .. } =
            viewer.events.recv_timeout(deadline.saturating_duration_since(Instant::now())).unwrap()
        {
            assert_eq!(id, thread);
            assert!(page.plain_text().contains("Earlier assistant answer."));
            break;
        }
    }
    viewer.send(Action::Approval { request, accepted: true }).unwrap();
    wait(|| {
        let view = opened.inspect(&socket);
        (!view.running
            && view.interaction.is_none()
            && view.outcome.as_deref() == Some("completed"))
        .then_some(())
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if matches!(viewer.events.recv_timeout(deadline.saturating_duration_since(Instant::now())).unwrap(),
            Event::NativeInteractionResolved { request: id } if id == request)
        {
            break;
        }
    }
    viewer.stop();
    assert_ne!(call(&socket, resolve()).unwrap(), Reply::Accepted);
}

#[test]
fn removing_steer_leaves_other_claude_work_queued() -> io::Result<()> {
    interrupted_claude_steer(false)
}

#[test]
fn stopping_claude_cancels_steer_dispatch() -> io::Result<()> {
    interrupted_claude_steer(true)
}

fn interrupted_claude_steer(stop: bool) -> io::Result<()> {
    let scratch = Scratch(Path::new("/tmp").canonicalize()?.join(format!("kraken-queue-{}", new_session_id()?)));
    fs::DirBuilder::new().mode(0o700).create(&scratch.0)?;
    let workspace = scratch.0.join("project");
    let claude = scratch.0.join("claude");
    let socket = scratch.0.join("owner.sock");
    fs::create_dir(&workspace)?;
    fs::create_dir(&claude)?;
    fs::write(claude.join("signed-in"), [])?;
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let mut server = Command::new(env!("CARGO_BIN_EXE_kraken-server"));
    server.arg("--workspace").arg(&workspace).arg("--control-socket").arg(&socket)
        .arg("--codex").arg(fixtures.join("fake_server.py"))
        .arg("--claude").arg(fixtures.join("fake_claude.py"))
        .env("CLAUDE_CONFIG_DIR", &claude)
        .env("KRAKEN_OWNER_QUEUE_FIXTURE", "1")
        .env_remove("CODEX_CLIENT_VISUAL_FIXTURE");
    provider_environment::require_isolation(&mut server, &workspace)?;
    let mut owner = FixtureChild(server.spawn()?);
    let epoch = wait(|| {
        assert!(owner.0.try_wait().unwrap().is_none(), "chat owner stopped before opening its socket");
        match call(&socket, Operation::OwnerHello { workspace: workspace.clone() }) {
            Ok(Reply::Hello { engine }) => Some(engine),
            _ => None,
        }
    });
    let id = new_session_id()?;
    let created = call(&socket, Operation::Create {
        engine: epoch.clone(), request_id: id.clone(), workspace: workspace.clone(), vendor: NativeVendor::Anthropic,
    })?;
    let Reply::Created { thread: claude_thread } = settled(&socket, &epoch, &id, created) else {
        panic!("expected a disposable Claude chat");
    };

    fs::write(claude.join("delay-interrupt-result"), [])?;
    let thread = claude_thread.as_str();
    let prompt = "Wait for stop";
    let request = new_session_id()?;
    let sent = call(&socket, Operation::Submit { engine: epoch.clone(), submission: Submission {
        request_id: request.clone(), workspace: workspace.clone(), thread: thread.into(),
        text: prompt.into(), model: None, effort: None,
        service_tier: None,
    } })?;
    assert_eq!(settled(&socket, &epoch, &request, sent), Reply::Accepted);
    let inspect = || {
        let Reply::NativeView { view } = call(&socket, Operation::Inspect {
            engine: epoch.clone(), thread: thread.into(), workspace: workspace.clone(),
        }).unwrap() else { panic!("expected native view for {thread}") };
        view
    };
    let turn = wait(|| inspect().turn_id);

    let send_followup = |text: &str, mode| -> io::Result<String> {
        let id = new_session_id()?;
        let result = call(&socket, Operation::Followup {
            engine: epoch.clone(), request_id: id.clone(), workspace: workspace.clone(),
            thread: thread.into(), turn_id: turn.clone(), text: text.into(), attachments: Vec::new(), mode,
        })?;
        assert_eq!(settled(&socket, &epoch, &id, result), Reply::Accepted);
        Ok(id)
    };
    let ordinary = send_followup("Ordinary queued item", Followup::Queue)?;
    let steer = send_followup("Steered prompt", Followup::Steer)?;
    wait(|| claude.join("interrupts").exists().then_some(()));
    let id = new_session_id()?;
    let op = if stop {
        Operation::Stop { engine: epoch.clone(), workspace: workspace.clone(), thread: thread.into(),
            request_id: id.clone(), turn_id: turn.clone() }
    } else {
        Operation::ChangeQueue { engine: epoch.clone(), workspace: workspace.clone(), thread: thread.into(),
            request_id: id.clone(), item: steer.clone(), change: QueueChange::Remove }
    };
    let result = call(&socket, op)?;
    assert_eq!(settled(&socket, &epoch, &id, result), Reply::Accepted);

    fs::write(claude.join("release-interrupt-result"), [])?;
    let view = wait(|| {
        let view = inspect();
        (view.outcome.as_deref() == Some("stopped")).then_some(view)
    });
    assert!(!view.running);
    let expected = if stop { vec![steer, ordinary] } else { vec![ordinary] };
    let queue = view.queue.expect("the unsent messages remain queued");
    assert_eq!(queue.items.into_iter().map(|item| item.id).collect::<Vec<_>>(), expected);
    let observed = fs::read_to_string(claude.join("observed-prompts"))?;
    assert_eq!(observed.lines().collect::<Vec<_>>(), [prompt]);
    Ok(())
}

#[cfg(all(target_os = "macos", feature = "owner-link"))]
#[test]
fn paired_claude_renews_before_submitting_once() -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let scratch = Scratch(Path::new("/tmp").canonicalize()?.join(new_session_id()?));
    fs::DirBuilder::new().mode(0o700).create(&scratch.0)?;
    let workspace = scratch.0.join("project");
    let profile = scratch.0.join("owner-claude");
    let viewer_home = scratch.0.join("viewer");
    let viewer_profile = viewer_home.join(".claude");
    let socket = scratch.0.join("owner.sock");
    let pairing = scratch.0.join("pair");
    fs::create_dir(&workspace)?;
    fs::create_dir(&profile)?;
    fs::write(profile.join("signed-in"), [])?;
    fs::create_dir_all(viewer_home.join(".local/bin"))?;
    fs::create_dir(&viewer_profile)?;
    let credentials = viewer_profile.join(".credentials.json");
    fs::write(&credentials, br#"{"claudeAiOauth":{"accessToken":"expired-fixture","expiresAt":1,"refreshToken":"fixture-refresh"}}"#)?;
    fs::set_permissions(&credentials, fs::Permissions::from_mode(0o600))?;

    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    std::os::unix::fs::symlink(fixtures.join("fake_claude.py"), viewer_home.join(".local/bin/claude"))?;
    assert!(Command::new("python3").arg("-B").arg(fixtures.join("fixtures/protobuf_pairing.py"))
        .arg(&pairing).status()?.success());
    let mut server = Command::new(env!("CARGO_BIN_EXE_kraken-server"));
    server.arg("--workspace").arg(&workspace).arg("--control-socket").arg(&socket)
        .arg("--owner-link").arg(pairing.join("server.json"))
        .arg("--codex").arg(fixtures.join("fake_server.py"))
        .arg("--claude").arg(fixtures.join("fake_claude.py"))
        .env("CODEX_HOME", scratch.0.join("codex")).env("CLAUDE_CONFIG_DIR", &profile);
    provider_environment::require_isolation(&mut server, &workspace)?;
    let mut owner = FixtureChild(server.spawn()?);
    let epoch = wait(|| {
        assert!(owner.0.try_wait().unwrap().is_none(), "fixture owner exited");
        match call(&socket, Operation::Hello) {
            Ok(Reply::Hello { engine }) => Some(engine),
            _ => None,
        }
    });
    assert!(Command::new(std::env::current_exe()?)
        .args(["--ignored", "--exact", "paired_claude_renewal_viewer_fixture"])
        .env_clear()
        .env("PATH", std::env::var_os("PATH").expect("fixture interpreter path"))
        .env("HOME", &viewer_home)
        .env("CLAUDE_CONFIG_DIR", &viewer_profile)
        .env("KRAKEN_FIXTURE_CLAUDE_RENEW_ROOT", &scratch.0)
        .status()?.success());
    let thread = fs::read_to_string(viewer_profile.join("submitted-thread"))?;
    let saved = page(history(&socket, &epoch, &workspace, &thread, None));
    assert_eq!(saved.entries.iter().filter(|entry| entry.role == "You" && entry.text == "Say hello").count(), 1);
    let installed: serde_json::Value = serde_json::from_slice(&fs::read(profile.join(".credentials.json"))?)?;
    assert_eq!(installed["claudeAiOauth"]["accessToken"], "renewed-fixture");
    assert!(installed["claudeAiOauth"].get("refreshToken").is_none());
    Ok(())
}

#[cfg(all(target_os = "macos", feature = "owner-link"))]
#[test]
#[ignore = "runs in the isolated paired Claude renewal fixture"]
fn paired_claude_renewal_viewer_fixture() -> io::Result<()> {
    use kraken::{chat_control::Key, desktop_bridge::call_from, owner_link::Link};

    let root = PathBuf::from(std::env::var_os("KRAKEN_FIXTURE_CLAUDE_RENEW_ROOT").expect("fixture root"));
    let workspace = root.join("project");
    let profile = root.join("viewer/.claude");
    let link = Link::connect_from_mac(&root.join("pair/viewer.json"), None)?;
    let socket = link.socket();
    let Reply::Hello { engine } = call(socket, Operation::Hello)? else {
        panic!("expected owner hello");
    };
    let id = new_session_id()?;
    let opened = call(socket, Operation::Create {
        engine: engine.clone(), request_id: id.clone(), workspace: workspace.clone(),
        vendor: NativeVendor::Anthropic,
    })?;
    let Reply::Created { thread } = settled(socket, &engine, &id, opened) else {
        panic!("expected a new Claude chat");
    };
    let request_id = new_session_id()?;
    let key = Key::local()?;
    let submit = || call_from(socket, &key, Operation::SubmitPrompt {
        engine: engine.clone(),
        submission: Submission {
            request_id: request_id.clone(), workspace: workspace.clone(), thread: thread.clone(),
            text: "Say hello".into(), model: None, effort: None, service_tier: None,
        },
        attachments: Vec::new(),
    });
    let started = Instant::now();
    assert_eq!(settled(socket, &engine, &request_id, submit()?), Reply::Accepted);
    assert!(started.elapsed() >= Duration::from_secs(4), "the renewal delay was not exercised");
    assert_eq!(settled(socket, &engine, &request_id, submit()?), Reply::Accepted);
    wait(|| match call(socket, Operation::Inspect {
        engine: engine.clone(), workspace: workspace.clone(), thread: thread.clone(),
    }).unwrap() {
        Reply::NativeView { view } if view.outcome.as_deref() == Some("completed") => Some(()),
        _ => None,
    });
    fs::write(profile.join("submitted-thread"), thread)
}
