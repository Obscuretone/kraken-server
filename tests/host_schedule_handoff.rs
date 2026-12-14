use kraken::engine::{Action, Engine, Event};
use kraken::schedules::{Cadence, RunPhase, RunUpdate, ScheduleBook, ScheduleSpec};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

// This is the fingerprint emitted by the disposable App Server.
const ACCOUNT: &str = "46c36bd04a83b17eb5ee31ce526432969c090c17a85f584fe754f5c5975a5520";
const SCHEDULE: &str = "host-fixture";
const NOW: i64 = 1_795_651_200;

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn spec() -> ScheduleSpec {
    ScheduleSpec {
        title: "Host handoff fixture".into(),
        prompt: "Ask for input.".into(),
        cadence: Cadence {
            timezone: "America/Toronto".into(),
            hour: 14,
            minute: 30,
            weekday: None,
        },
    }
}

#[test]
fn headless_schedule_owns_occurrences_after_desktop_handoff() {
    let scratch =
        Scratch(env::temp_dir().join(format!("kraken-host-handoff-{}", std::process::id())));
    fs::create_dir(&scratch.0).unwrap();
    let root = scratch.0.canonicalize().unwrap();
    let workspace = root.join("project");
    let foreign_workspace = root.join("unmapped");
    fs::create_dir(&workspace).unwrap();
    fs::create_dir(&foreign_workspace).unwrap();

    let desktop_file = root.join("desktop.json");
    let mut desktop = ScheduleBook::open(desktop_file.clone(), NOW).unwrap();
    desktop
        .create(
            SCHEDULE.into(),
            workspace.clone(),
            ACCOUNT.into(),
            spec(),
            NOW,
        )
        .unwrap();
    let due = desktop.next_due().unwrap();
    // The fixture imports only a quiescent schedule. The desktop disarms its
    // local timer before the host receives ownership.
    assert!(desktop.active().is_none());
    desktop.enable(SCHEDULE, false, NOW).unwrap();
    drop(desktop);

    let host_file = root.join("host.json");
    let mut host = ScheduleBook::open(host_file.clone(), NOW).unwrap();
    host.create(
        SCHEDULE.into(),
        workspace.clone(),
        ACCOUNT.into(),
        spec(),
        NOW,
    )
    .unwrap();
    host.create(
        "wrong-account".into(),
        workspace.clone(),
        "f".repeat(64),
        spec(),
        NOW,
    )
    .unwrap();
    host.create(
        "wrong-project".into(),
        foreign_workspace,
        ACCOUNT.into(),
        spec(),
        NOW,
    )
    .unwrap();
    assert_eq!(host.next_due(), Some(due));
    drop(host);
    let mut old_desktop = ScheduleBook::open(desktop_file, due - 1).unwrap();
    assert!(
        old_desktop
            .claim_due(due, Some(ACCOUNT), |_| true)
            .unwrap()
            .is_none()
    );
    drop(old_desktop);

    run_host(&root, due, "cancel");
    let host = ScheduleBook::open(host_file.clone(), due + 1).unwrap();
    let schedule = host.get(SCHEDULE).unwrap();
    assert_eq!(schedule.workspace, workspace);
    assert_eq!(schedule.spec.cadence.timezone, "America/Toronto");
    assert_eq!(schedule.history.len(), 1);
    assert_eq!(schedule.history[0].due, due);
    assert!(schedule.history[0].phase == RunPhase::Cancelled);
    assert_eq!(
        schedule.history[0].thread.as_deref(),
        Some("fixture-scheduled")
    );
    assert!(
        host.get("wrong-account").unwrap().history[0]
            .detail
            .contains("workspace")
    );
    assert!(
        host.get("wrong-project").unwrap().history[0]
            .detail
            .contains("project folder")
    );
    assert!(host.get("wrong-account").unwrap().history[0].phase == RunPhase::Missed);
    assert!(host.get("wrong-project").unwrap().history[0].phase == RunPhase::Missed);
    let second_due = schedule.next;
    drop(host);

    run_host(&root, second_due, "disconnect");
    let third_due = spec().cadence.next_after(second_due).unwrap();
    run_host(&root, third_due + 1, "recover");
    let host = ScheduleBook::open(host_file, third_due + 2).unwrap();
    let history = &host.get(SCHEDULE).unwrap().history;
    assert_eq!(history.len(), 3);
    assert_eq!(history[1].due, second_due);
    assert!(history[1].phase == RunPhase::Unknown);
    assert_eq!(history[1].thread.as_deref(), Some("fixture-scheduled"));
    assert_eq!(history[2].due, third_due);
    assert!(history[2].phase == RunPhase::Missed);
}

fn run_host(root: &Path, clock: i64, mode: &str) {
    let output = Command::new(env::current_exe().unwrap())
        .args(["--ignored", "--exact", "host_schedule_child", "--nocapture"])
        .env("KRAKEN_HOST_SCHEDULE_ROOT", root)
        .env("KRAKEN_HOST_SCHEDULE_CLOCK", clock.to_string())
        .env("KRAKEN_HOST_SCHEDULE_MODE", mode)
        .env_remove("CODEX_CLIENT_VISUAL_FIXTURE")
        .output()
        .unwrap();
    assert!(
        output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
#[ignore = "child process driven by the disposable host handoff fixture"]
fn host_schedule_child() {
    let root = PathBuf::from(env::var_os("KRAKEN_HOST_SCHEDULE_ROOT").unwrap());
    let clock: i64 = env::var("KRAKEN_HOST_SCHEDULE_CLOCK")
        .unwrap()
        .parse()
        .unwrap();
    let mode = env::var("KRAKEN_HOST_SCHEDULE_MODE").unwrap();
    let workspace = root.join("project");
    let file = root.join("host.json");
    if mode == "recover" {
        let mut host = ScheduleBook::open(file, clock).unwrap();
        assert!(host.active().is_none());
        assert!(
            host.claim_due(clock, Some(ACCOUNT), |_| true)
                .unwrap()
                .is_none()
        );
        return;
    }

    let mut host = ScheduleBook::open(file.clone(), clock - 1).unwrap();
    assert!(ScheduleBook::open(file, clock - 1).is_err());
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake_server.py");
    let engine = Engine::launch(fixture, workspace.clone()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let event = || {
        engine
            .events
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap()
    };
    assert!(matches!(
        event(),
        Event::Account {
            mode: "ChatGPT",
            ..
        }
    ));
    engine.send(Action::ResolveScheduleAccount).unwrap();
    let Event::ScheduleAccount(Some(account)) = event() else {
        panic!("the fixture provider did not supply an account");
    };
    assert_eq!(account, ACCOUNT);
    let work = host
        .claim_due(clock, Some(&account), |folder| folder == workspace)
        .unwrap()
        .unwrap();
    let key = work.key.clone();
    assert_eq!(key.schedule, SCHEDULE);
    assert_eq!(key.due, clock);
    assert!(
        host.claim_due(clock, Some(&account), |_| true)
            .unwrap()
            .is_none()
    );
    engine.send(Action::RunSchedule(work)).unwrap();

    let mut pending_question = None;
    loop {
        match event() {
            Event::ScheduledRun {
                key: received,
                update,
            } => {
                assert_eq!(received, key);
                let cancelled = matches!(update, RunUpdate::Phase(RunPhase::Cancelled, _));
                host.update(&key, update).unwrap();
                if cancelled {
                    break;
                }
            }
            Event::Questions { request, questions } => {
                assert_eq!(questions[0].id, "fixture-choice");
                pending_question = Some(request);
                let current = host.get(SCHEDULE).unwrap().history.last().unwrap();
                assert!(current.phase == RunPhase::NeedsInput);
                assert_eq!(current.thread.as_deref(), Some("fixture-scheduled"));
                if mode == "disconnect" {
                    break;
                }
                assert_eq!(mode, "cancel");
                engine.send(Action::StopSchedule(key.clone())).unwrap();
            }
            Event::NativeInteractionResolved { request } => {
                assert_eq!(pending_question.take(), Some(request));
            }
            Event::TurnAccepted { thread } => assert_eq!(thread, "fixture-scheduled"),
            _ => panic!("unexpected schedule event"),
        }
    }
    engine.stop();
}

#[test]
fn production_server_persists_claims_input_cancellation_and_restart() {
    use kraken::desktop_bridge::{Operation, Reply, call};
    use kraken::engine::{NativeDecision, NativeInteraction};
    use kraken::schedules;
    use kraken::schedules::management::{self, Denial};
    use serde_json::{Value, json};
    use std::os::unix::fs::DirBuilderExt;
    use std::process::Stdio;

    let scratch = Scratch(env::temp_dir().join(format!(
        "kraken-svc-{}",
        &kraken::claude_store::new_session_id().unwrap()[..16]
    )));
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&scratch.0)
        .unwrap();
    let root = scratch.0.canonicalize().unwrap();
    let workspace = root.join("project");
    let foreign = root.join("unmapped");
    fs::create_dir(&workspace).unwrap();
    fs::create_dir(&foreign).unwrap();
    let state = root.join("host.json");
    let socket = root.join("svc.sock");
    let codex = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake_server.py");
    let now = schedules::now();
    let mut ledger = ScheduleBook::open(state.clone(), now).unwrap();
    ledger
        .create(
            SCHEDULE.into(),
            workspace.clone(),
            ACCOUNT.into(),
            spec(),
            now,
        )
        .unwrap();
    ledger
        .create(
            "wrong-account".into(),
            workspace.clone(),
            "f".repeat(64),
            spec(),
            now,
        )
        .unwrap();
    ledger
        .create("wrong-project".into(), foreign, ACCOUNT.into(), spec(), now)
        .unwrap();
    drop(ledger);

    let read = || serde_json::from_slice::<Value>(&fs::read(&state).unwrap()).unwrap();
    let arm_due = |all: bool| {
        let mut data = read();
        let due = schedules::now() + 2;
        for entry in data["schedules"].as_array_mut().unwrap() {
            if all || entry["id"] == SCHEDULE {
                entry["next"] = due.into();
            }
        }
        fs::write(&state, serde_json::to_vec(&data).unwrap()).unwrap();
        due
    };
    let command = |host: &str| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_kraken-server"));
        cmd.arg("--workspace")
            .arg(&workspace)
            .arg("--codex")
            .arg(&codex)
            .arg("--schedule-state")
            .arg(&state)
            .arg("--host-id")
            .arg(host)
            .arg("--control-socket")
            .arg(&socket)
            .env_remove("CODEX_CLIENT_VISUAL_FIXTURE");
        cmd
    };
    let launch = |label: &str| {
        let stdout = fs::File::create(root.join(format!("{label}.log"))).unwrap();
        HostProcess(
            command("fixture-machine")
                .stdout(Stdio::from(stdout))
                .spawn()
                .unwrap(),
        )
    };
    let wait = |mut condition: Box<dyn FnMut() -> bool + '_>| {
        let deadline = Instant::now() + Duration::from_secs(8);
        while !condition() {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for host state: {}",
                read()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let current = || {
        read()["schedules"][0]["history"]
            .as_array()
            .unwrap()
            .last()
            .cloned()
    };
    let in_phase = |phase: &str| current().is_some_and(|run| run["phase"] == phase);
    let occurrence = arm_due(true);
    let mut host = launch("cancel");
    wait(Box::new(|| in_phase("needs_input")));
    let running = current().unwrap();
    assert_eq!(running["due"], occurrence);
    assert_eq!(running["thread"], "fixture-scheduled");
    assert_eq!(read()["owner_host"], "fixture-machine");

    let competing = command("fixture-machine").output().unwrap();
    assert!(!competing.status.success());
    assert!(String::from_utf8_lossy(&competing.stderr).contains("owns this schedule ledger"));

    let Reply::Hello { engine } = call(&socket, Operation::Hello).unwrap() else {
        panic!("headless control interface did not identify its engine");
    };
    let reply = call(
        &socket,
        Operation::Inspect {
            engine: engine.clone(),
            thread: "fixture-scheduled".into(),
            workspace: workspace.clone(),
        },
    )
    .unwrap();
    assert!(
        matches!(reply, Reply::NativeView { view } if view.running && view.interaction.is_some())
    );
    let cancel = |engine: &str, due| {
        call(
            &socket,
            Operation::StopSchedule {
                engine: engine.into(),
                schedule: SCHEDULE.into(),
                due,
            },
        )
        .unwrap()
    };
    assert_eq!(cancel(&engine, occurrence - 1), Reply::Busy);
    assert!(in_phase("needs_input"));
    assert_eq!(cancel(&engine, occurrence), Reply::Accepted);
    wait(Box::new(|| in_phase("cancelled")));
    assert_eq!(current().unwrap()["input_history"][0]["state"], "closed");
    host.stop();

    let saved = read();
    for (index, reason) in [(1, "ChatGPT workspace"), (2, "project folder")] {
        let history = &saved["schedules"][index]["history"][0];
        assert_eq!(history["phase"], "missed");
        assert!(history["detail"].as_str().unwrap().contains(reason));
    }
    let wrong_host = command("another-machine").output().unwrap();
    assert!(!wrong_host.status.success());
    assert!(String::from_utf8_lossy(&wrong_host.stderr).contains("belongs to another host"));
    assert!(ScheduleBook::open(state.clone(), schedules::now()).is_err());

    let second = arm_due(false);
    let mut data = read();
    data["schedules"][0]["spec"]["prompt"] = "Request scheduled approval.".into();
    fs::write(&state, serde_json::to_vec(&data).unwrap()).unwrap();
    let mut host = launch("disconnect");
    wait(Box::new(|| in_phase("needs_input")));
    assert_eq!(current().unwrap()["due"], second);
    let Reply::Hello { engine: epoch } = call(&socket, Operation::Hello).unwrap() else {
        panic!("restarted host did not identify its engine");
    };
    let automation = |engine: &str, command| {
        call(
            &socket,
            Operation::Automation {
                engine: engine.into(),
                request: management::Request {
                    host: "fixture-machine".into(),
                    workspace: workspace.clone(),
                    command,
                },
            },
        )
        .unwrap()
    };
    let inspect = || management::Command::InspectRun { schedule: SCHEDULE.into(), due: second };
    let Reply::Automation { result: management::Reply::RunView { view } } =
        automation(&epoch, inspect())
    else {
        panic!("missing live view of the scheduled occurrence");
    };
    let Some(NativeInteraction::Command { request, .. }) = view.interaction else {
        panic!("missing live approval on the scheduled occurrence");
    };
    assert_eq!(current().unwrap()["input_history"], json!([
        {"request": request, "provider": "codex", "kind": "approval", "state": "pending"}
    ]));
    assert_eq!(cancel(&epoch, occurrence), Reply::Busy);
    host.0.kill().unwrap();
    host.0.wait().unwrap();

    let mut recovered = launch("restart");
    wait(Box::new(|| {
        in_phase("unknown") && call(&socket, Operation::Hello).is_ok()
    }));
    let history = read()["schedules"][0]["history"].clone();
    assert_eq!(history.as_array().unwrap().len(), 2);
    assert_eq!(history[1]["due"], second);
    assert_eq!(history[1]["thread"], "fixture-scheduled");
    assert_eq!(history[1]["last_confirmed_phase"], "needs_input");
    assert_eq!(history[1]["input_history"], json!([
        {"request": request, "provider": "codex", "kind": "approval", "state": "interrupted"}
    ]));
    assert!(read()["schedules"][0]["next"].as_i64().unwrap() > second);
    let Reply::Hello { engine: new_epoch } = call(&socket, Operation::Hello).unwrap() else {
        panic!("recovered host did not identify its engine");
    };
    assert_ne!(epoch, new_epoch);
    let resolve = || management::Command::ResolveRun {
        schedule: SCHEDULE.into(),
        due: second,
        request,
        decision: NativeDecision::Command { accepted: true },
    };
    assert_eq!(automation(&epoch, resolve()), Reply::EngineChanged);
    for command in [inspect(), resolve()] {
        assert_eq!(
            automation(&new_epoch, command),
            Reply::Automation { result: Denial::Busy.into() }
        );
    }
    recovered.stop();
    let first_log = fs::read_to_string(root.join("cancel.log")).unwrap();
    assert!(
        first_log.contains("schedule_host_ready") && first_log.contains("\"phase\":\"cancelled\"")
    );
    assert!(!first_log.contains("Ask for input.") && !first_log.contains("fixture-choice"));
    let restart_log = fs::read_to_string(root.join("restart.log")).unwrap();
    assert!(restart_log.contains("schedule_host_ready") && !restart_log.contains("schedule_run"));

    let mut data = read();
    data["schedules"][0]["spec"]["prompt"] = "Disconnect during the scheduled run.".into();
    fs::write(&state, serde_json::to_vec(&data).unwrap()).unwrap();
    let third = arm_due(false);
    let mut interrupted_provider = launch("provider-exit");
    wait(Box::new(|| {
        current().is_some_and(|run| run["due"] == third && run["phase"] == "unknown")
    }));
    assert_eq!(current().unwrap()["last_confirmed_phase"], "running");
    assert!(matches!(
        call(&socket, Operation::Hello).unwrap(),
        Reply::Hello { .. }
    ));
    interrupted_provider.stop();
    let provider_exit_log = fs::read_to_string(root.join("provider-exit.log")).unwrap();
    assert!(provider_exit_log.contains("\"phase\":\"unknown\""));
    println!("{}", first_log.trim_end());
    println!("{}", restart_log.trim_end());
    println!(
        "Restart preserved occurrence {second} as unknown with approval {request} interrupted. Stale approval rejected."
    );
    println!("{}", provider_exit_log.trim_end());
}

#[test]
fn production_schedule_fallback_is_authorized_and_preserves_uncertain_outcomes() {
    use kraken::desktop_bridge::{Operation, Reply, call};
    use kraken::schedules;
    use serde_json::{Value, json};
    use std::os::unix::fs::DirBuilderExt;

    let scratch = Scratch(env::temp_dir().join(format!("kraken-fallback-{}", std::process::id())));
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&scratch.0)
        .unwrap();
    let root = scratch.0.canonicalize().unwrap();
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let codex = json!({"provider":"codex"});
    let claude = json!({"provider":"claude","model":"haiku"});
    let preferred = json!([codex, claude]);
    let reverse = json!([claude, codex]);
    for (name, prompt, requested, authorized, signed_in, codex_present, expected) in [
        (
            "quota",
            "Use Claude after Codex quota.",
            preferred.clone(),
            preferred.clone(),
            true,
            true,
            "needs_input",
        ),
        (
            "quota-preflight",
            "Report the model",
            preferred.clone(),
            preferred.clone(),
            true,
            true,
            "completed",
        ),
        (
            "missing",
            "Report the model",
            preferred.clone(),
            preferred.clone(),
            true,
            false,
            "completed",
        ),
        (
            "ambiguous",
            "Lose the scheduled acknowledgement.",
            preferred.clone(),
            preferred.clone(),
            true,
            true,
            "unknown",
        ),
        (
            "accepted",
            "Disconnect during the scheduled run.",
            preferred.clone(),
            preferred.clone(),
            true,
            true,
            "unknown",
        ),
        (
            "no-access",
            "Report the model",
            preferred.clone(),
            json!([]),
            true,
            true,
            "failed",
        ),
        (
            "no-eligible-provider",
            "Report the model",
            preferred.clone(),
            json!([claude]),
            false,
            true,
            "failed",
        ),
        (
            "claude-only",
            "Report the model",
            json!([claude]),
            json!([claude]),
            true,
            false,
            "completed",
        ),
        (
            "claude-disconnected",
            "Lose the scheduled Claude acknowledgement.",
            reverse.clone(),
            preferred.clone(),
            true,
            true,
            "unknown",
        ),
        (
            "claude-unavailable",
            "The scheduled Codex request is over quota.",
            reverse,
            preferred,
            false,
            true,
            "failed",
        ),
    ] {
        let workspace = root.join(name);
        fs::create_dir(&workspace).unwrap();
        let config = workspace.join("claude-config");
        fs::create_dir(&config).unwrap();
        if signed_in {
            fs::write(config.join("signed-in"), "").unwrap();
        }
        let state = workspace.join("state.json");
        let access = workspace.join("access.json");
        let socket = root.join("c.sock");
        let now = schedules::now();
        let mut ledger = ScheduleBook::open(state.clone(), now).unwrap();
        let mut schedule = spec();
        schedule.prompt = prompt.into();
        ledger
            .create_with_providers(
                SCHEDULE.into(),
                workspace.clone(),
                if name == "claude-only" {
                    String::new()
                } else {
                    ACCOUNT.into()
                },
                schedule,
                serde_json::from_value(requested).unwrap(),
                now,
            )
            .unwrap();
        drop(ledger);
        let read = || serde_json::from_slice::<Value>(&fs::read(&state).unwrap()).unwrap();
        let mut data = read();
        let due = schedules::now() + 2;
        data["schedules"][0]["next"] = due.into();
        fs::write(&state, serde_json::to_vec(&data).unwrap()).unwrap();
        fs::write(
            &access,
            serde_json::to_vec(&json!([
                {"workspace": workspace, "providers": authorized},
                {"workspace": root.join("another-project"), "providers": [claude]}
            ]))
            .unwrap(),
        )
        .unwrap();
        let codex_bin = if codex_present {
            fixtures.join("fake_server.py")
        } else {
            workspace.join("missing-codex")
        };
        let mut service = HostProcess(
            Command::new(env!("CARGO_BIN_EXE_kraken-server"))
                .arg("--workspace")
                .arg(&workspace)
                .arg("--codex")
                .arg(codex_bin)
                .arg("--claude")
                .arg(fixtures.join("fake_claude.py"))
                .arg("--schedule-state")
                .arg(&state)
                .arg("--host-id")
                .arg("fallback-fixture")
                .arg("--schedule-provider-access")
                .arg(&access)
                .arg("--control-socket")
                .arg(&socket)
                .env("CLAUDE_CONFIG_DIR", &config)
                .env_remove("CODEX_CLIENT_VISUAL_FIXTURE")
                .spawn()
                .unwrap(),
        );
        let wait = |phase: &str| {
            let deadline = Instant::now() + Duration::from_secs(8);
            loop {
                let state = read();
                let history = &state["schedules"][0]["history"];
                if history[0]["phase"] == phase {
                    assert_eq!(history.as_array().unwrap().len(), 1);
                    assert_eq!(history[0]["due"], due);
                    return history[0].clone();
                }
                assert!(
                    Instant::now() < deadline,
                    "{name} waiting for {phase}: {state}"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        let run = wait(expected);
        let decisions = run["provider_history"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        let selected: Vec<_> = decisions
            .iter()
            .filter(|decision| decision["selected"] == true)
            .map(|decision| decision["choice"]["provider"].as_str().unwrap())
            .collect();
        match name {
            "quota" => {
                assert_eq!(selected, ["codex", "claude"]);
                assert!(
                    decisions.last().unwrap()["reason"]
                        .as_str()
                        .unwrap()
                        .contains("rejected")
                );
                let thread = run["thread"].as_str().unwrap();
                assert!(thread.starts_with("claude-"));
                let audit = &run["input_history"][0];
                assert!(audit["request"].as_u64().unwrap() > 0);
                assert_eq!(audit["provider"], "claude");
                assert_eq!(audit["kind"], "approval");
                assert_eq!(audit["state"], "pending");
                let Reply::Hello { engine } = call(&socket, Operation::Hello).unwrap() else {
                    panic!("host did not return its engine epoch");
                };
                let view = call(
                    &socket,
                    Operation::Inspect {
                        engine: engine.clone(),
                        workspace: workspace.clone(),
                        thread: thread.into(),
                    },
                )
                .unwrap();
                assert!(
                    matches!(view, Reply::NativeView { view } if view.running && view.interaction.is_some())
                );
                let cancel = |due| {
                    call(
                        &socket,
                        Operation::StopSchedule {
                            engine: engine.clone(),
                            schedule: SCHEDULE.into(),
                            due,
                        },
                    )
                    .unwrap()
                };
                assert_eq!(cancel(due - 1), Reply::Busy);
                assert_eq!(cancel(due), Reply::Accepted);
                assert_eq!(wait("cancelled")["thread"], thread);
                assert_eq!(
                    fs::read_to_string(config.join("interrupts"))
                        .unwrap()
                        .trim(),
                    "1"
                );
            }
            "missing" | "quota-preflight" => {
                let (expected, reason): (&[&str], _) = if name == "missing" {
                    (&["claude"], "unavailable")
                } else {
                    (&["codex", "claude"], "limit before dispatch")
                };
                assert_eq!(selected, expected);
                assert!(
                    decisions.last().unwrap()["reason"]
                        .as_str()
                        .unwrap()
                        .contains(reason)
                );
                assert!(run["thread"].as_str().unwrap().starts_with("claude-"));
            }
            "claude-only" | "claude-disconnected" => {
                assert_eq!(selected, ["claude"]);
                assert!(run["thread"].as_str().unwrap().starts_with("claude-"));
            }
            "ambiguous" | "accepted" => {
                assert_eq!(selected, ["codex"]);
                assert_eq!(
                    run["last_confirmed_phase"],
                    if name == "accepted" {
                        "running"
                    } else {
                        "starting"
                    }
                );
                assert!(!config.join("projects").exists());
            }
            "no-access" => {
                assert!(selected.is_empty());
                assert!(run["detail"].as_str().unwrap().contains("authorized"));
                assert!(!config.join("projects").exists());
            }
            "no-eligible-provider" => {
                assert!(!selected.contains(&"codex"));
                assert!(
                    run["detail"]
                        .as_str()
                        .unwrap()
                        .contains("Claude Code account")
                );
                assert!(!config.join("projects").exists());
            }
            "claude-unavailable" => {
                assert_eq!(selected.last(), Some(&"codex"));
                assert!(run["detail"].as_str().unwrap().contains("rejected"));
                assert!(!config.join("projects").exists());
            }
            _ => unreachable!(),
        }
        service.stop();
        println!("{name}: {expected}, provider selections {selected:?}");
    }
}

#[test]
fn a_headless_wakeup_returns_to_the_same_saved_claude_chat_once() {
    use kraken::claude_store::{new_session_id, session_file, session_id};
    use kraken::desktop_bridge::{Operation, Reply, Submission, call};
    use kraken::engine::NativeVendor;
    use kraken::schedules::management::{self as api, Denial};
    use kraken::schedules::{MonitorRun, WakeupSpec, now};
    use serde_json::{Value, json};
    use std::os::unix::fs::DirBuilderExt;
    use std::process::Stdio;

    let nonce = new_session_id().unwrap();
    let scratch = Scratch(Path::new("/tmp").join(format!("kraken-wake-{}", &nonce[..16])));
    fs::DirBuilder::new().mode(0o700).create(&scratch.0).unwrap();
    let root = scratch.0.canonicalize().unwrap();
    let workspace = root.join("project");
    let config = root.join("claude-profile");
    fs::create_dir(&workspace).unwrap();
    fs::create_dir(&config).unwrap();
    fs::write(config.join("signed-in"), b"").unwrap();
    let state = root.join("schedules.json");
    let socket = root.join("wake.sock");
    let provider_access = root.join("provider-access.json");
    fs::write(&provider_access, json!([{
        "workspace": workspace, "providers": [{"provider":"claude"}]
    }]).to_string()).unwrap();
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let launch = || HostProcess(Command::new(env!("CARGO_BIN_EXE_kraken-server"))
        .arg("--workspace").arg(&workspace)
        .arg("--codex").arg(fixtures.join("fake_server.py"))
        .arg("--claude").arg(fixtures.join("fake_claude.py"))
        .arg("--schedule-state").arg(&state)
        .arg("--host-id").arg("wakeup-fixture")
        .arg("--schedule-provider-access").arg(&provider_access)
        .arg("--control-socket").arg(&socket)
        .env("CLAUDE_CONFIG_DIR", &config)
        .env("CODEX_HOME", root.join("codex-profile"))
        .env_remove("CODEX_CLIENT_VISUAL_FIXTURE")
        .stdout(Stdio::null()).spawn().unwrap());
    let wait = |label: &str, predicate: &mut dyn FnMut() -> bool| {
        let deadline = Instant::now() + Duration::from_secs(12);
        while !predicate() {
            assert!(Instant::now() < deadline, "waiting for {label}");
            std::thread::sleep(Duration::from_millis(25));
        }
    };
    let epoch = || {
        let mut epoch = None;
        wait("the isolated headless owner", &mut || {
            if let Ok(Reply::Hello { engine }) = call(&socket, Operation::Hello) {
                epoch = Some(engine);
                true
            } else {
                false
            }
        });
        epoch.unwrap()
    };
    let automation = |engine: &str, command| {
        let reply = call(&socket, Operation::Automation {
            engine: engine.into(),
            request: api::Request { host: "wakeup-fixture".into(), workspace: workspace.clone(), command },
        }).unwrap();
        let Reply::Automation { result } = reply else { panic!("unexpected reply {reply:?}") };
        result
    };
    let mut original = launch();
    let engine = epoch();
    let settle = |request_id: &str, mut reply| {
        wait("the native operation receipt", &mut || {
            if !matches!(reply, Reply::Pending) {
                return true;
            }
            reply = call(&socket, Operation::Receipt {
                engine: engine.clone(), request_id: request_id.into(),
            }).unwrap();
            !matches!(reply, Reply::Pending)
        });
        reply
    };
    let request_id = new_session_id().unwrap();
    let created = call(&socket, Operation::Create {
        engine: engine.clone(), request_id: request_id.clone(), workspace: workspace.clone(),
        vendor: NativeVendor::Anthropic,
    }).unwrap();
    let Reply::Created { thread } = settle(&request_id, created)
        else { panic!("missing original Claude chat") };
    let old_message = "Original fixture conversation";
    let submission = Submission {
        request_id: new_session_id().unwrap(), thread: thread.clone(), workspace: workspace.clone(),
        text: old_message.into(), model: None, effort: None, service_tier: None,
    };
    let request_id = submission.request_id.clone();
    let receipt = call(&socket, Operation::Submit { engine: engine.clone(), submission }).unwrap();
    assert_eq!(settle(&request_id, receipt), Reply::Accepted);
    let transcript = session_file(&config.join("projects"), &workspace, session_id(&thread).unwrap());
    wait("the original turn and its saved reply", &mut || {
        fs::read_to_string(&transcript).is_ok_and(|saved| saved.contains("Hello from Claude."))
            && matches!(call(&socket, Operation::Inspect {
                engine: engine.clone(), thread: thread.clone(), workspace: workspace.clone(),
            }), Ok(Reply::NativeView { view }) if !view.running)
    });

    let due = now() + 5;
    let spec = WakeupSpec {
        thread: thread.clone(),
        due,
        prompt: "Report the model".into(),
        reason: "Check the fixture later".into(),
    };
    let cancelled = new_session_id().unwrap();
    let create = |id: &str| api::Command::CreateWakeup { id: id.into(), spec: spec.clone() };
    assert!(matches!(automation(&engine, create(&cancelled)), api::Reply::WakeupChanged { .. }));
    assert!(matches!(
        automation(&engine, api::Command::CancelWakeup { id: cancelled.clone() }),
        api::Reply::WakeupChanged { wakeup } if wakeup.run.as_ref().is_some_and(|run| run.phase == RunPhase::Cancelled)
    ));
    let pending = new_session_id().unwrap();
    let queued = automation(&engine, create(&pending));
    assert!(matches!(&queued, api::Reply::WakeupChanged { wakeup } if wakeup.run.is_none()));
    assert_eq!(
        automation(&engine, api::Command::ListPendingWakeups),
        api::Reply::PendingWakeups {
            wakeups: vec![api::PendingWakeup {
                id: pending.clone(),
                due,
                reason: spec.reason.clone(),
                monitor: None,
            }],
        },
    );
    assert!(matches!(
        automation(&engine, api::Command::ReadWakeup { id: pending.clone() }),
        api::Reply::WakeupDetails { wakeup, chat_title }
            if wakeup.id == pending && wakeup.spec == spec && chat_title.as_deref() == Some(old_message)
    ));
    assert_eq!(
        automation(&engine, api::Command::ReadWakeup { id: cancelled.clone() }),
        api::Reply::Denied { code: Denial::Busy },
    );
    assert_eq!(
        automation(&engine, api::Command::ReadWakeup { id: new_session_id().unwrap() }),
        api::Reply::Denied { code: Denial::NotFound },
    );
    let other = root.join("other-project");
    fs::create_dir(&other).unwrap();
    assert!(matches!(
        call(&socket, Operation::Automation {
            engine: engine.clone(),
            request: api::Request {
                host: "wakeup-fixture".into(), workspace: other,
                command: api::Command::ReadWakeup { id: pending.clone() },
            },
        }),
        Ok(Reply::Automation { result: api::Reply::Denied { code: Denial::WrongWorkspace } })
    ));
    assert_eq!(automation(&engine, create(&pending)), queued);
    assert_eq!(automation(&engine, create(&new_session_id().unwrap())), api::Reply::Denied { code: Denial::Busy });
    assert!(!fs::read_to_string(&transcript).unwrap().contains("Report the model"));
    original.stop();
    assert!(now() < due, "fixture must restart before the wakeup is due");

    let mut owner = launch();
    let current = epoch();
    assert!(matches!(
        automation(&current, api::Command::ListWakeups),
        api::Reply::Wakeups { wakeups } if wakeups.len() == 2
    ));
    wait("the autonomous wakeup", &mut || {
        let data: Value = serde_json::from_slice(&fs::read(&state).unwrap()).unwrap();
        data["wakeups"][1]["run"]["phase"] == "completed"
    });

    let received = call(&socket, Operation::Submit {
        engine: current.clone(),
        submission: Submission {
            request_id: new_session_id().unwrap(), thread: thread.clone(), workspace: workspace.clone(),
            text: "Another ordinary turn".into(), model: None, effort: None, service_tier: None,
        },
    }).unwrap();
    assert!(matches!(received, Reply::Pending | Reply::Accepted));
    wait("another ordinary turn to finish on the same owner", &mut || {
        fs::read_to_string(&transcript).unwrap().matches("Hello from Claude.").count() == 2
            && matches!(call(&socket, Operation::Inspect {
                engine: current.clone(), thread: thread.clone(), workspace: workspace.clone(),
            }), Ok(Reply::NativeView { view }) if !view.running)
    });
    let continuous = new_session_id().unwrap();
    let later = WakeupSpec {
        due: now() + 2,
        prompt: "Report the retained model".into(),
        ..spec.clone()
    };
    assert!(matches!(automation(&current, api::Command::CreateWakeup {
        id: continuous.clone(), spec: later,
    }), api::Reply::WakeupChanged { wakeup } if wakeup.run.is_none()));
    wait("a continuous host to deliver the next wakeup with both viewers closed", &mut || {
        let data: Value = serde_json::from_slice(&fs::read(&state).unwrap()).unwrap();
        data["wakeups"][2]["run"]["phase"] == "completed"
    });
    assert_eq!(epoch(), current);
    let received = call(&socket, Operation::Submit {
        engine: current.clone(),
        submission: Submission {
            request_id: new_session_id().unwrap(), thread: thread.clone(), workspace: workspace.clone(),
            text: "Schedule the fixture wakeup.".into(), model: None, effort: None, service_tier: None,
        },
    }).unwrap();
    assert!(matches!(received, Reply::Pending | Reply::Accepted));
    let receipt = config.join("agent-wakeup-receipt");
    wait("the Claude fixture's MCP wakeup receipt", &mut || receipt.is_file());
    let receipt: Value = serde_json::from_slice(&fs::read(receipt).unwrap()).unwrap();
    let tool_id = receipt["id"].as_str().unwrap();
    let due = receipt["due_unix_seconds"].as_i64().unwrap();
    let agent_operation = |capability: String| Operation::AgentWakeup {
        capability,
        wakeup: api::AgentWakeup {
            delay_seconds: 2,
            prompt: "Report the delayed fixture.".into(),
            reason: "Check back in the original conversation".into(),
        },
    };
    assert_eq!(call(&socket, agent_operation(new_session_id().unwrap())).unwrap(), Reply::Unavailable);
    wait("the requested time during the still-running turn", &mut || now() > due);
    assert!(matches!(automation(&current, api::Command::ListWakeups),
        api::Reply::Wakeups { wakeups } if wakeups.iter().any(|entry|
            entry.id == tool_id && entry.spec.thread == thread && entry.run.is_none())));
    assert!(!fs::read_to_string(&transcript).unwrap().contains("Report the delayed fixture."));
    fs::write(config.join("finish-agent-wakeup-turn"), b"").unwrap();
    wait("the agent-created wakeup in the original chat", &mut || {
        let data: Value = serde_json::from_slice(&fs::read(&state).unwrap()).unwrap();
        data["wakeups"].as_array().unwrap().iter().any(|entry|
            entry["id"] == tool_id && entry["run"]["phase"] == "completed")
    });
    let expired = receipt["capability"].as_str().unwrap().to_owned();
    assert_eq!(call(&socket, agent_operation(expired)).unwrap(), Reply::Unavailable);
    owner.stop();
    let saved = fs::read_to_string(&transcript).unwrap();
    assert_eq!(saved.matches(old_message).count(), 1);
    for prompt in ["Report the model", "Another ordinary turn", "Report the retained model"] {
        assert_eq!(saved.matches(prompt).count(), 1);
    }
    assert_eq!(saved.matches("Model default.").count(), 2);
    assert_eq!(saved.matches("The wakeup checked the fixture.").count(), 1);
    assert_eq!(saved.matches("Report the delayed fixture.").count(), 1);
    assert_eq!(fs::read_dir(transcript.parent().unwrap()).unwrap().count(), 1);
    let notice = "The build monitor stopped when the previous session ended.";
    assert!(!saved.contains(notice));

    let mut restarted = launch();
    let mut replay_epoch = epoch();
    let history = call(&socket, Operation::History {
        engine: replay_epoch.clone(), thread: thread.clone(), workspace: workspace.clone(),
        cursor: None,
    }).unwrap();
    let Reply::History { page } = history else { panic!("missing original chat history: {history:?}") };
    assert_eq!(page.entries.iter().filter(|entry| {
        entry.role == "Background task stopped" && entry.text == notice
    }).count(), 1);
    assert!(page.entries.iter().any(|entry| entry.text == "The wakeup checked the fixture."));
    let api::Reply::WakeupChanged { wakeup: replayed } = automation(&replay_epoch, create(&pending))
        else { panic!("the wakeup's recorded result was unavailable") };
    assert_eq!(replayed.run.unwrap().phase, RunPhase::Completed);
    let missing_id = new_session_id().unwrap();
    let missing_thread = kraken::claude_store::thread_id(&new_session_id().unwrap());
    let missing = WakeupSpec { thread: missing_thread, due: now() + 2, ..spec };
    assert!(matches!(
        automation(&replay_epoch, api::Command::CreateWakeup { id: missing_id.clone(), spec: missing }),
        api::Reply::WakeupChanged { .. }
    ));
    wait("the absent saved chat to be refused", &mut || {
        let data: Value = serde_json::from_slice(&fs::read(&state).unwrap()).unwrap();
        data["wakeups"].as_array().unwrap().iter().any(|entry|
            entry["id"] == missing_id && entry["run"]["phase"] == "failed")
    });
    assert_eq!(fs::read_to_string(&transcript).unwrap(), saved);
    let monitor_prompt = "Report the completed Monitor fixture.";
    for (index, (scenario, phase)) in [
        ("early", "completed"), ("late", "completed"), ("lost", "failed"), ("cancelled", "cancelled"), ("restart", "failed"),
    ].into_iter().enumerate() {
        for marker in ["monitor-wakeup-receipt", "emit-unrelated-monitor-events", "unrelated-monitor-events-sent",
            "emit-monitor-completion", "finish-monitor-origination", "disconnect-monitor-source", "monitor-worker-drained"]
        {
            if config.join(marker).is_file() {
                fs::remove_file(config.join(marker)).unwrap();
            }
        }
        let received = call(&socket, Operation::Submit {
            engine: replay_epoch.clone(),
            submission: Submission {
                request_id: new_session_id().unwrap(), thread: thread.clone(), workspace: workspace.clone(),
                text: format!("Wait for the Monitor fixture: {scenario}"), model: None, effort: None, service_tier: None,
            },
        }).unwrap();
        assert!(matches!(received, Reply::Pending | Reply::Accepted));
        let receipt = config.join("monitor-wakeup-receipt");
        wait("the Claude fixture's MCP Monitor receipt", &mut || receipt.is_file());
        let receipt: Value = serde_json::from_slice(&fs::read(receipt).unwrap()).unwrap();
        let monitor_id = receipt["id"].as_str().unwrap().to_owned();
        let expiry = receipt["expires_unix_seconds"].as_i64().unwrap();
        let monitor = MonitorRun { task_id: "build-monitor".into(), run_id: Some("fixture-run".into()) };
        let create_monitor = || api::Command::CreateMonitorWakeup {
            id: monitor_id.clone(),
            spec: WakeupSpec {
                thread: thread.clone(), due: expiry, prompt: monitor_prompt.into(),
                reason: "Check the build after the Monitor completes".into(),
            },
            monitor: monitor.clone(),
        };
        assert!(matches!(automation(&replay_epoch, create_monitor()), api::Reply::WakeupChanged { wakeup }
            if wakeup.spec.thread == thread && wakeup.run.is_none()
                && wakeup.monitor.as_ref().is_some_and(|wait| wait.target == monitor)));
        let read_monitor = || automation(&replay_epoch, api::Command::ReadWakeup { id: monitor_id.clone() });
        let still_waiting = || matches!(read_monitor(), api::Reply::WakeupDetails { wakeup, .. }
            if wakeup.monitor.as_ref().is_some_and(|wait| wait.completed_at.is_none()));
        fs::write(config.join("emit-unrelated-monitor-events"), b"").unwrap();
        wait("the unrelated Monitor notifications", &mut || config.join("unrelated-monitor-events-sent").is_file());
        assert!(still_waiting());

        if scenario == "early" {
            fs::write(config.join("emit-monitor-completion"), b"").unwrap();
            wait("the matching event to persist while the original turn runs", &mut || matches!(
                read_monitor(),
                api::Reply::WakeupDetails { wakeup, .. }
                    if wakeup.monitor.as_ref().is_some_and(|wait| wait.completed_at.is_some())
            ));
        }
        assert_eq!(fs::read_to_string(&transcript).unwrap().matches(monitor_prompt).count(), index.min(2));
        fs::write(config.join("finish-monitor-origination"), b"").unwrap();
        if scenario != "early" {
            wait("the original Monitor turn to finish", &mut || matches!(
                call(&socket, Operation::Inspect {
                    engine: replay_epoch.clone(), thread: thread.clone(), workspace: workspace.clone(),
                }),
                Ok(Reply::NativeView { view }) if !view.running
            ));
            assert!(still_waiting(), "the wakeup changed before the late provider event");
            let stale_monitor = Operation::AgentMonitorWakeup {
                capability: receipt["capability"].as_str().unwrap().into(),
                wakeup: api::AgentMonitorWakeup {
                    task_id: monitor.task_id.clone(), timeout_seconds: 60, prompt: monitor_prompt.into(),
                    reason: "Check the build after the Monitor completes".into(),
                },
            };
            assert_eq!(call(&socket, stale_monitor).unwrap(), Reply::Unavailable);
            match scenario {
                "late" => fs::write(config.join("emit-monitor-completion"), b"").unwrap(),
                "lost" => fs::write(config.join("disconnect-monitor-source"), b"").unwrap(),
                "cancelled" => {
                    assert!(matches!(
                        automation(&replay_epoch, api::Command::CancelWakeup { id: monitor_id.clone() }),
                        api::Reply::WakeupChanged { wakeup }
                            if wakeup.run.as_ref().is_some_and(|run| run.phase == RunPhase::Cancelled)));
                    wait("the cancelled Monitor worker to close", &mut || config.join("monitor-worker-drained").is_file());
                }
                "restart" => {
                    restarted.stop();
                    assert!(config.join("monitor-worker-drained").is_file());
                    restarted = launch();
                    replay_epoch = epoch();
                    assert!(now() < expiry, "the owner must recover without waiting for expiry");
                }
                _ => unreachable!(),
            }
        }
        wait("the Monitor wakeup to reach its expected result", &mut || {
            let data: Value = serde_json::from_slice(&fs::read(&state).unwrap()).unwrap();
            data["wakeups"].as_array().unwrap().iter().any(|entry|
                entry["id"] == monitor_id && entry["run"]["phase"] == phase)
        });
        if phase == "failed" {
            let data: Value = serde_json::from_slice(&fs::read(&state).unwrap()).unwrap();
            let entry = data["wakeups"].as_array().unwrap().iter().find(|entry| entry["id"] == monitor_id).unwrap();
            let detail = entry["run"]["detail"].as_str().unwrap();
            if scenario == "restart" {
                assert!(detail.contains("schedule host restarted"));
                assert!(matches!(automation(&replay_epoch, create_monitor()), api::Reply::WakeupChanged { wakeup }
                    if wakeup.run.as_ref().is_some_and(|run| run.phase == RunPhase::Failed)));
                restarted.stop();
                restarted = launch();
                replay_epoch = epoch();
            } else {
                assert!(detail.contains("Claude disconnected"));
            }
        }
    }
    let history = call(&socket, Operation::History {
        engine: replay_epoch, thread: thread.clone(), workspace: workspace.clone(), cursor: None,
    }).unwrap();
    let Reply::History { page } = history else { panic!("missing Monitor chat history: {history:?}") };
    assert_eq!(page.entries.iter().filter(|entry| {
        entry.role == "Background task failed"
            && entry.text == "The Monitor wakeup ended when its Claude worker disconnected."
    }).count(), 1);
    assert_eq!(page.entries.iter().filter(|entry| {
        entry.role == "Background task failed"
            && entry.text == "The Monitor wakeup ended when the Kraken schedule host restarted."
    }).count(), 1);
    restarted.stop();
    let saved = fs::read_to_string(&transcript).unwrap();
    assert_eq!(saved.matches("Wait for the Monitor fixture: restart").count(), 1);
    assert_eq!(saved.matches(monitor_prompt).count(), 2);
    assert_eq!(saved.matches("The Monitor completion woke this conversation.").count(), 2);
    assert!(!saved.contains("The disposable build finished."));
    assert_eq!(fs::read_dir(transcript.parent().unwrap()).unwrap().count(), 1);
    println!("Each one-shot wakeup appended one answer to the original Claude transcript. One survived a host restart and one ran with both viewers closed while the host stayed running. Cancellation and retry sent no prompts. A missing chat did not create a replacement.");
    println!("The Claude MCP tool registered one real wakeup. The host waited for the original turn to finish, resumed its saved transcript, and denied forged targets and stale or unrelated turn capabilities.");
    println!("The reopened chat showed one stopped-monitor notice from the wakeup's stream, alongside the wakeup's reply, after the schedule host restarted.");
    println!("Claude registered its active Monitor through MCP. Unknown, completed, Bash, child and foreign tasks were denied. One matching completion before the reply and one after it each produced exactly one follow-up in the original chat after the old worker drained. A disconnected worker recorded a failure and cancellation closed the idle worker. Neither sent a prompt.");
    println!("Restarting the disposable schedule host closed the pending Monitor wait before its deadline. The original chat showed one saved failure notice through a second restart, and the new owner sent no follow-up.");
}

struct HostProcess(std::process::Child);

impl HostProcess {
    fn stop(&mut self) {
        if self.0.try_wait().unwrap().is_none() {
            let pid = i32::try_from(self.0.id()).unwrap();
            assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
            let deadline = Instant::now() + Duration::from_secs(4);
            while self.0.try_wait().unwrap().is_none() {
                assert!(Instant::now() < deadline, "the service did not shut down");
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        assert!(self.0.wait().unwrap().success());
    }
}

impl Drop for HostProcess {
    fn drop(&mut self) {
        if self.0.try_wait().is_ok_and(|status| status.is_none()) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}
