use kraken::desktop_bridge::{self, Operation, Reply as BridgeReply};
use kraken::engine::{NativeDecision, NativeInteraction};
use kraken::quota::Provider;
use kraken::schedules::management::{Change, Command, Denial, Receipt, Reply, Request, Summary};
use kraken::schedules::{self, Cadence, RunPhase, ScheduleBook, ScheduleProvider, ScheduleSpec};
use serde_json::{Value, json};
use std::fs;
use std::io::Write;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command as Process, Stdio};
use std::sync::Barrier;
use std::time::{Duration, Instant};

const HOST: &str = "managed-fixture";
const ACCOUNT: &str = "46c36bd04a83b17eb5ee31ce526432969c090c17a85f584fe754f5c5975a5520";

fn spec(title: &str) -> ScheduleSpec {
    ScheduleSpec {
        title: title.into(),
        prompt: "Ask for input.".into(),
        cadence: Cadence {
            timezone: "America/Toronto".into(),
            hour: 14,
            minute: 30,
            weekday: None,
        },
    }
}

fn codex() -> ScheduleProvider {
    ScheduleProvider {
        provider: Provider::Codex,
        model: None,
    }
}

fn change(id: u8, change: Change) -> Command {
    Command::Change {
        mutation_id: format!("12345678-1234-4234-8234-{id:012}"),
        change,
    }
}

fn changed(reply: Reply) -> Receipt {
    let Reply::Changed { receipt } = reply else {
        panic!("mutation failed: {reply:?}")
    };
    receipt
}

fn list(reply: Reply) -> (u64, Vec<Summary>) {
    let Reply::Listed {
        revision,
        schedules,
        ..
    } = reply
    else {
        panic!("list failed: {reply:?}")
    };
    (revision, schedules)
}

#[track_caller]
fn wait<T>(mut poll: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        if let Some(value) = poll() {
            return value;
        }
        assert!(Instant::now() < deadline, "host condition timed out");
        std::thread::sleep(Duration::from_millis(25));
    }
}

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Service(Child);

impl Service {
    fn stop(&mut self) {
        assert_eq!(unsafe { libc::kill(self.0.id() as i32, libc::SIGTERM) }, 0);
        assert!(wait(|| self.0.try_wait().unwrap()).success());
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        if self.0.try_wait().is_ok_and(|status| status.is_none()) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

struct Client<'a> {
    socket: &'a Path,
    workspace: &'a Path,
    engine: String,
}

impl Client<'_> {
    fn operation(&self, host: &str, workspace: &Path, command: Command) -> Operation {
        Operation::Automation {
            engine: self.engine.clone(),
            request: Request {
                host: host.into(),
                workspace: workspace.into(),
                command,
            },
        }
    }

    fn call(&self, host: &str, workspace: &Path, command: Command) -> Reply {
        let result =
            desktop_bridge::call(self.socket, self.operation(host, workspace, command)).unwrap();
        let BridgeReply::Automation { result } = result else {
            panic!("unexpected bridge reply: {result:?}")
        };
        result
    }

    fn send(&self, command: Command) -> Reply {
        self.call(HOST, self.workspace, command)
    }
}

#[test]
fn management_is_scoped_revisioned_and_replayable_on_the_running_host() {
    let scratch =
        Scratch(std::env::temp_dir().join(format!("kraken-manage-{}", std::process::id())));
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&scratch.0)
        .unwrap();
    let root = scratch.0.canonicalize().unwrap();
    let workspace = root.join("project");
    let other = root.join("other");
    let unknown = root.join("unknown");
    for path in [&workspace, &other, &unknown] {
        fs::create_dir(path).unwrap();
    }
    let state = root.join("s.json");
    let socket = root.join("c.sock");
    let access = root.join("access.json");
    let projects = root.join("projects.json");
    let before = schedules::now();
    let mut legacy = ScheduleBook::open(state.clone(), before).unwrap();
    legacy
        .create(
            "legacy".into(),
            other.clone(),
            ACCOUNT.into(),
            spec("Existing schedule"),
            before,
        )
        .unwrap();
    drop(legacy);
    // Remove the fields a previous release would never have written.
    let mut previous: Value = serde_json::from_slice(&fs::read(&state).unwrap()).unwrap();
    previous
        .as_object_mut()
        .unwrap()
        .remove("management_revision");
    previous["schedules"][0]
        .as_object_mut()
        .unwrap()
        .remove("revision");
    fs::write(&state, serde_json::to_vec(&previous).unwrap()).unwrap();
    fs::write(
        &access,
        json!([{ "workspace":workspace, "providers":[codex()] }]).to_string(),
    )
    .unwrap();
    fs::write(
        &projects,
        json!({"selected":workspace, "projects":[
            {"folder":workspace,"name":"Primary"}, {"folder":other,"name":"Other"}
        ]})
        .to_string(),
    )
    .unwrap();
    let launch = || {
        Service(
            Process::new(env!("CARGO_BIN_EXE_kraken-server"))
                .args(["--host-id", HOST])
                .arg("--control-socket")
                .arg(&socket)
                .arg("--schedule-state")
                .arg(&state)
                .arg("--workspace")
                .arg(&workspace)
                .arg("--projects")
                .arg(&projects)
                .arg("--schedule-provider-access")
                .arg(&access)
                .arg("--codex")
                .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake_server.py"))
                .env_remove("CODEX_CLIENT_VISUAL_FIXTURE")
                .stdout(Stdio::null())
                .spawn()
                .unwrap(),
        )
    };
    let connect = || {
        wait(|| match desktop_bridge::call(&socket, Operation::Hello) {
            Ok(BridgeReply::Hello { engine }) => Some(Client {
                socket: &socket,
                workspace: &workspace,
                engine,
            }),
            _ => None,
        })
    };
    let mut host = launch();
    let a = connect();
    let b = connect();
    assert_eq!(
        a.send(Command::List),
        Reply::Listed {
            host: HOST.into(),
            workspace: workspace.clone(),
            revision: 0,
            allowed_providers: vec![codex()],
            schedules: vec![],
        }
    );
    let (revision, existing) = list(b.call(HOST, &other, Command::List));
    assert_eq!((revision, existing[0].revision), (0, 0));
    assert_eq!(existing[0].id, "legacy");
    assert_eq!(
        a.call("different-host", &workspace, Command::List),
        Denial::WrongHost.into()
    );
    assert_eq!(
        a.call(HOST, &unknown, Command::List),
        Denial::WrongWorkspace.into()
    );
    assert_eq!(
        a.send(Command::Read {
            schedule: "legacy".into()
        }),
        Denial::NotFound.into()
    );

    assert_eq!(
        a.send(change(
            1,
            Change::Create {
                revision: 0,
                spec: spec("Wrong model"),
                providers: vec![ScheduleProvider {
                    provider: Provider::Codex,
                    model: Some("wrong".into())
                }],
            }
        )),
        Denial::WrongProvider.into()
    );
    let create = || {
        change(
            2,
            Change::Create {
                revision: 0,
                spec: spec("Shared automation"),
                providers: vec![codex()],
            },
        )
    };
    let mut dropped = UnixStream::connect(&socket).unwrap();
    serde_json::to_writer(
        &mut dropped,
        &desktop_bridge::Request {
            version: 1,
            operation: a.operation(HOST, &workspace, create()),
        },
    )
    .unwrap();
    dropped.write_all(b"\n").unwrap();
    let saved = wait(|| list(b.send(Command::List)).1.into_iter().next());
    drop(dropped);
    let original = changed(a.send(create()));
    assert_eq!(saved.id, original.schedule);
    assert_eq!(original.revision, 1);
    assert_eq!(
        a.send(change(
            2,
            Change::Create {
                revision: 0,
                spec: spec("Changed on retry"),
                providers: vec![codex()],
            }
        )),
        Denial::InvalidRequest.into()
    );
    assert_eq!(
        b.send(change(
            3,
            Change::Create {
                revision: 0,
                spec: spec("Stale create"),
                providers: vec![codex()],
            }
        )),
        Reply::Conflict { revision: 1 }
    );

    let barrier = Barrier::new(2);
    let schedule = &original.schedule;
    let edit = |id, title, client: &Client<'_>| {
        barrier.wait();
        client.send(change(
            id,
            Change::Revise {
                schedule: schedule.clone(),
                revision: 1,
                spec: spec(title),
                providers: vec![codex()],
            },
        ))
    };
    let results = std::thread::scope(|scope| {
        let first = scope.spawn(|| edit(4, "First edit", &a));
        let second = scope.spawn(|| edit(5, "Second edit", &b));
        [first.join().unwrap(), second.join().unwrap()]
    });
    assert_eq!(
        results
            .iter()
            .filter(|r| matches!(r, Reply::Changed { receipt } if receipt.revision == 2))
            .count(),
        1
    );
    assert_eq!(
        results
            .iter()
            .filter(|r| **r == Reply::Conflict { revision: 2 })
            .count(),
        1
    );
    let get = || Command::Read {
        schedule: schedule.clone(),
    };
    let Reply::Definition {
        host: name,
        schedule: definition,
        prompt,
    } = b.send(get())
    else {
        panic!("second client did not get the saved definition");
    };
    assert_eq!(name, HOST);
    assert_eq!(definition.workspace, workspace);
    assert_eq!(definition.cadence.timezone, "America/Toronto");
    assert_eq!(definition.providers, [codex()]);
    assert_eq!(prompt, "Ask for input.");
    assert!(definition.next_due_utc > before);
    let set_enabled = |id, revision, enabled| {
        change(
            id,
            Change::SetEnabled {
                schedule: schedule.clone(),
                revision,
                enabled,
            },
        )
    };
    assert_eq!(changed(b.send(set_enabled(6, 2, false))).revision, 3);
    assert!(!list(a.send(Command::List)).1[0].enabled);
    assert_eq!(changed(a.send(set_enabled(7, 3, true))).revision, 4);
    host.stop();

    let arm = || {
        let mut saved: Value = serde_json::from_slice(&fs::read(&state).unwrap()).unwrap();
        let due = schedules::now() + 2;
        saved["schedules"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|entry| entry["id"] == *schedule)
            .unwrap()["next"] = due.into();
        fs::write(&state, serde_json::to_vec(&saved).unwrap()).unwrap();
        due
    };
    let due = arm();
    let mut host = launch();
    let c = connect();
    assert_ne!(a.engine, c.engine);
    assert_eq!(
        desktop_bridge::call(&socket, a.operation(HOST, &workspace, Command::List)).unwrap(),
        BridgeReply::EngineChanged
    );
    assert_eq!(changed(c.send(create())), original);
    assert_eq!(list(c.send(Command::List)).1.len(), 1);
    let awaiting = |client: &Client<'_>| {
        wait(|| {
            list(client.send(Command::List)).1[0]
                .history
                .first()
                .filter(|run| run.phase == RunPhase::NeedsInput)
                .cloned()
        })
    };
    let active = awaiting(&c);
    assert_eq!(active.due, due);
    let inspect = c.send(Command::InspectRun {
        schedule: schedule.clone(),
        due,
    });
    let Reply::RunView { view } = inspect else {
        panic!("run inspection failed: {inspect:?}")
    };
    assert!(view.running);
    let Some(NativeInteraction::Questions { request, .. }) = view.interaction else {
        panic!("the scheduled question was missing");
    };
    assert_eq!(active.pending_input(), Some(request));
    let resolve = |request| Command::ResolveRun {
        schedule: schedule.clone(),
        due,
        request,
        decision: NativeDecision::Questions {
            answers: vec![("fixture-choice".into(), "Continue".into())],
        },
    };
    assert_eq!(c.send(resolve(request + 1)), Denial::Busy.into());
    assert_eq!(c.send(resolve(request)), Reply::InputAccepted);
    let completed = wait(|| {
        list(c.send(Command::List)).1[0].history.first()
            .filter(|run| run.phase == RunPhase::Completed)
            .cloned()
    });
    assert_eq!(completed.input_history[0].request, request);
    assert_eq!(completed.input_history[0].state, schedules::InputState::ResponseQueued);
    host.stop();
    let next = arm();
    let mut host = launch();
    let c = connect();
    assert_eq!(awaiting(&c).due, next);
    let stop = |due| Command::Stop {
        schedule: schedule.clone(),
        due,
    };
    let remove = || {
        change(
            8,
            Change::Remove {
                schedule: schedule.clone(),
                revision: 4,
            },
        )
    };
    assert_eq!(c.send(remove()), Denial::Busy.into());
    assert_eq!(c.call(HOST, &other, stop(next)), Denial::NotFound.into());
    assert_eq!(c.send(stop(due)), Denial::Busy.into());
    assert_eq!(c.send(stop(next)), Reply::StopAccepted);
    wait(|| {
        (list(c.send(Command::List)).1[0].history[0].phase == RunPhase::Cancelled).then_some(())
    });
    let deleted = changed(c.send(remove()));
    assert!(deleted.removed);
    assert_eq!(deleted.revision, 5);
    assert!(list(c.send(Command::List)).1.is_empty());
    host.stop();
    let mut restarted = launch();
    let d = connect();
    assert_eq!(changed(d.send(remove())), deleted);
    assert!(list(d.send(Command::List)).1.is_empty());
    assert_eq!(changed(d.send(create())), original);
    restarted.stop();
    println!(
        "Two clients raced revision 1. One edit won. A dropped create and a delete both replayed after restart without another mutation."
    );
    println!(
        "Unknown host, workspace and model were refused. Native input resolved one run. Only the matching later occurrence accepted Stop."
    );
}
