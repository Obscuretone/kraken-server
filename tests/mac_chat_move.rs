//! The Mac-local endpoint gives a saved project's Codex chat to a
//! remote owner, and the Mac stops writing it. Its own binary: the in-process
//! Mac engine reads CODEX_HOME from this process's environment.

#[path = "fixtures/provider_environment.rs"]
mod provider_environment;

use kraken::claude_store::new_session_id;
use kraken::chat_control::{Change, Key};
use kraken::desktop_bridge::workspace_transfer::Owner;
use kraken::desktop_bridge::{DesktopBridge, Operation, Reply, Submission, attachment, call, call_from, chat_handoff};
use kraken::engine::{CodexCatalogHandoff, Engine, ThreadQuery};
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::thread;
use std::time::{Duration, Instant};

const DEVICE_NOTICE: &str = "This chat was moved to a different device.";

#[track_caller]
fn wait<T>(mut poll: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(value) = poll() {
            return value;
        }
        assert!(Instant::now() < deadline, "chat move fixture timed out");
        thread::sleep(Duration::from_millis(20));
    }
}

struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Server(Child);
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn walk(path: &Path) -> Vec<PathBuf> {
    match fs::read_dir(path) {
        Ok(entries) => entries.flatten().flat_map(|entry| walk(&entry.path())).collect(),
        Err(_) => vec![path.to_owned()],
    }
}

fn hello(socket: &Path, workspace: &Path) -> Option<String> {
    match call(socket, Operation::OwnerHello { workspace: workspace.to_owned() }).ok()? {
        Reply::Hello { engine } => Some(engine),
        _ => None,
    }
}

fn settled(socket: &Path, engine: &str, id: &str, mut reply: Reply) -> Reply {
    while reply == Reply::Pending {
        thread::sleep(Duration::from_millis(20));
        reply = call(socket, Operation::Receipt { engine: engine.into(), request_id: id.into() }).unwrap();
    }
    reply
}

fn submit(owner: &Owner<'_>, thread: &str, key: Option<&Key>) -> io::Result<Reply> {
    let id = new_session_id()?;
    let operation = Operation::Submit {
        engine: owner.engine.into(),
        submission: Submission {
            request_id: id.clone(), workspace: owner.workspace.into(), thread: thread.into(),
            text: "A turn on the active owner".into(), model: None, effort: None, service_tier: None,
        },
    };
    let reply = match key {
        Some(key) => call_from(owner.socket, key, operation),
        None => call(owner.socket, operation),
    }?;
    Ok(settled(owner.socket, owner.engine, &id, reply))
}

fn wait_completed(owner: &Owner<'_>, thread: &str) {
    wait(|| match call(owner.socket, Operation::Inspect {
        engine: owner.engine.into(), workspace: owner.workspace.into(), thread: thread.into(),
    }) {
        Ok(Reply::NativeView { view }) if view.outcome.as_deref() == Some("completed") && !view.running => Some(()),
        _ => None,
    });
}

fn catalog_handoff(owner: &Owner<'_>, thread: &str) -> io::Result<Option<CodexCatalogHandoff>> {
    let reply = call(owner.socket, Operation::Catalog {
        engine: owner.engine.into(),
        query: ThreadQuery {
            workspace: owner.workspace.into(), search: String::new(), archived: false,
            pinned_only: false, cursor: None,
        },
    })?;
    let Reply::Catalog { page } = reply else { panic!("expected a chat catalog, got {reply:?}") };
    Ok(page.codex_handoffs.get(thread).copied())
}

fn catalog_revision(owner: &Owner<'_>) -> io::Result<u64> {
    let reply = call(owner.socket, Operation::CatalogRevision {
        engine: owner.engine.into(), workspace: owner.workspace.into(),
    })?;
    let Reply::CatalogRevision { revision } = reply else { panic!("expected a catalog revision, got {reply:?}") };
    let sidebar = call(owner.socket, Operation::OwnerSidebar {
        engine: owner.engine.into(), workspace: owner.workspace.into(),
    })?;
    assert!(matches!(sidebar, Reply::OwnerSidebar { revision: current, .. } if current == revision));
    Ok(revision)
}

#[test]
fn only_the_current_owner_can_write_a_chat_before_during_and_after_a_round_trip() -> io::Result<()> {
    let scratch = Scratch(Path::new("/tmp").canonicalize()?.join(format!("km-{}", new_session_id()?)));
    fs::DirBuilder::new().mode(0o700).create(&scratch.0)?;
    let (mac, remote) = (scratch.0.join("mac"), scratch.0.join("remote"));
    let (mac_profile, mac_socket) = (scratch.0.join("mac-profile"), scratch.0.join("mac.sock"));
    let remote_socket = scratch.0.join("remote.sock");
    let catalog = scratch.0.join("projects.json");
    fs::create_dir(&mac)?;
    fs::create_dir(&remote)?;
    fs::create_dir_all(mac_profile.join("sessions"))?;
    fs::create_dir(scratch.0.join("remote-profile"))?;
    fs::write(&catalog, serde_json::to_vec(&serde_json::json!({
        "projects": [{"folder": mac, "name": "mac"}], "selected": mac,
    }))?)?;

    // The Mac side: a real engine behind the Mac-local handoff endpoint.
    let thread = new_session_id()?;
    fs::write(mac.join("recovery-case"), "confirmed-release")?;
    fs::write(remote.join("recovery-case"), "confirmed-release")?;
    let rollout = mac_profile.join("sessions").join(format!("rollout-fixture-{thread}.jsonl"));
    let header = serde_json::json!({"ordinal": 0, "type": "session_meta", "payload": {
        "id": thread, "timestamp": "2026-12-07T23:00:00.000Z", "model_provider": "openai", "cwd": mac, "cli_version": "0.170.0",
    }});
    let transcript = "transferred fixture text ".repeat(8192);
    let item = serde_json::json!({"ordinal": 1, "type": "response_item", "payload": {"type": "message", "role": "user",
        "content": [{"type": "input_text", "text": transcript}]}});
    fs::write(&rollout, format!("{header}\n{item}\n"))?;
    unsafe {
        std::env::set_var("CODEX_HOME", &mac_profile);
        std::env::set_var("KRAKEN_FIXTURE_THREAD_ID", &thread);
        std::env::set_var("KRAKEN_FIXTURE_CATALOG", "1");
    }
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let engine = Engine::launch_with_project_catalog(
        fixtures.join("fixtures/codex_recovery.py"), mac.clone(), None, None, None, Some(catalog.clone()),
    )?;
    let _bridge = DesktopBridge::bind_for_local_chat_handoff(&mac_socket, catalog, engine.remote_sender())?;

    // The remote side: an ordinary workspace owner, on another machine.
    let mut server = Command::new(env!("CARGO_BIN_EXE_kraken-server"));
    server.arg("--workspace").arg(&remote).arg("--control-socket").arg(&remote_socket)
            .arg("--codex").arg(fixtures.join("fixtures/codex_recovery.py"))
            .env("CODEX_HOME", scratch.0.join("remote-profile"))
            .env("KRAKEN_FIXTURE_FIND_IMPORTED", "1");
    #[cfg(feature = "owner-link")]
    let pairing = {
        let pairing = scratch.0.join("pairing");
        let setup = Command::new("python3").arg("-B")
            .arg(fixtures.join("fixtures/protobuf_pairing.py"))
            .arg(&pairing).status()?;
        assert!(setup.success(), "generate a disposable TLS pairing");
        server.arg("--owner-link").arg(pairing.join("server.json"));
        pairing
    };
    provider_environment::require_isolation(&mut server, &remote)?;
    let _server = Server(server.spawn()?);

    let mac_epoch = wait(|| hello(&mac_socket, &mac));
    let remote_epoch = wait(|| hello(&remote_socket, &remote));
    #[cfg(feature = "owner-link")]
    let link = {
        let link = wait(|| kraken::owner_link::Link::connect(&pairing.join("viewer.json"), None).ok());
        drop(kraken::owner_link::Link::connect(&pairing.join("other-address.json"), None)
            .expect("the pinned certificate is trusted at any address"));
        for fixture in ["wrong-token", "wrong-identity", "wrong-certificate", "plaintext"] {
            assert!(kraken::owner_link::Link::connect(&pairing.join(fixture).with_extension("json"), None).is_err(),
                "the pairing must reject {fixture}");
        }
        assert_eq!(hello(link.socket(), &remote).as_deref(), Some(remote_epoch.as_str()));
        let code = Command::new(env!("CARGO_BIN_EXE_kraken-server"))
            .arg("--pair-code").arg("--owner-link").arg(pairing.join("server.json"))
            .arg("--workspace").arg(&remote).arg("--address").arg("localhost").output()?;
        assert!(code.status.success(), "{}", String::from_utf8_lossy(&code.stderr));
        let code = std::str::from_utf8(&code.stdout).unwrap();
        let directory = pairing.join("admitted");
        let saved = kraken::owner_link::PairingCode::parse(code)?.redeem(&directory)?;
        assert_eq!(saved.installation_id, link.installation_id());
        assert_eq!(saved.workspace, remote);
        assert_eq!(kraken::owner_link::paired_installation_id(&saved.config)?, saved.installation_id);
        assert!(kraken::owner_link::PairingCode::parse(code)?.redeem(&directory).is_err());
        let paired = kraken::owner_link::Link::connect(&saved.config, None)?;
        assert_eq!(hello(paired.socket(), &remote).as_deref(), Some(remote_epoch.as_str()));
        paired
    };
    #[cfg(feature = "owner-link")]
    let remote_socket = link.socket().to_owned();
    #[cfg(feature = "owner-link")]
    let installation = link.installation_id();
    #[cfg(not(feature = "owner-link"))]
    let installation = "fixture";

    let upload_path = scratch.0.join("Notes λ.txt");
    let upload_bytes = "remote attachment fixture\n".repeat(24_000);
    fs::write(&upload_path, &upload_bytes)?;
    let interrupted = attachment::upload(&remote_socket, &remote, &remote_epoch, &upload_path, |sent, _| {
        if sent > 0 { Err(io::ErrorKind::Interrupted.into()) } else { Ok(()) }
    });
    assert_eq!(interrupted.unwrap_err().kind(), io::ErrorKind::Interrupted);
    assert!(attachment::upload(&remote_socket, &mac, &remote_epoch, &upload_path, |_, _| Ok(())).is_err());
    let mut progress = Vec::new();
    let uploaded = attachment::upload(&remote_socket, &remote, &remote_epoch, &upload_path, |sent, total| {
        assert_eq!(total, upload_bytes.len() as u64);
        progress.push(sent);
        Ok(())
    })?;
    assert_eq!(progress.first(), Some(&0));
    assert_eq!(progress.last(), Some(&(upload_bytes.len() as u64)));
    assert!(progress.len() > 2);
    assert_eq!(attachment::download(&remote_socket, &remote, &uploaded)?, upload_bytes.as_bytes());
    assert_eq!(attachment::upload(&remote_socket, &remote, &remote_epoch, &upload_path, |_, _| Ok(()))?, uploaded);
    assert!(attachment::download(&remote_socket, &remote, &upload_path).is_err());

    let previous_file = attachment::upload(&mac_socket, &mac, &mac_epoch, &upload_path, |_, _| Ok(()))?;
    let message = format!("Attached local files: {}", serde_json::json!([previous_file]));
    writeln!(fs::OpenOptions::new().append(true).open(&rollout)?, "{}", serde_json::json!({
        "ordinal": 2, "type": "response_item", "payload": { "type": "message", "role": "user",
            "content": [{"type": "input_text", "text": message}] }
    }))?;

    let source = Owner { socket: &mac_socket, workspace: &mac, engine: &mac_epoch };
    let destination = Owner { socket: &remote_socket, workspace: &remote, engine: &remote_epoch };
    assert_eq!(catalog_handoff(&source, &thread)?, Some(CodexCatalogHandoff::Local));
    assert_eq!(catalog_handoff(&destination, &thread)?, None);
    let mac_key: Key = serde_json::from_value(serde_json::json!("a".repeat(64)))?;
    let phone_key: Key = serde_json::from_value(serde_json::json!("b".repeat(64)))?;
    let mac_frontend = chat_handoff::Controller { key: &mac_key, name: "Mac" };
    let phone = chat_handoff::Controller { key: &phone_key, name: "Phone" };
    let mac_id = mac_key.id()?;
    let phone_id = phone_key.id()?;
    let fixed = mac_frontend.control(&source, &thread, Change::Assign { expected: None, to: mac_id.clone() })?
        .assignment.expect("Mac controls the chat");
    assert!(phone.control(&source, &thread, Change::Read)?.shared);
    assert!(phone.control(&source, &thread, Change::Assign {
        expected: Some(fixed.revision.clone()), to: phone_id.clone(),
    }).is_err());
    assert_eq!(submit(&source, &thread, None)?, Reply::Accepted);
    wait_completed(&source, &thread);
    assert_eq!(submit(&source, &thread, Some(&mac_key))?, Reply::Accepted);
    wait_completed(&source, &thread);
    let submit_phone = |owner| submit(owner, &thread, Some(&phone_key));
    assert_eq!(submit_phone(&source)?, Reply::Accepted, "a second frontend can send without changing the saved assignment");
    wait_completed(&source, &thread);
    assert!(!fs::read_to_string(&rollout)?.contains(DEVICE_NOTICE), "switching the frontend does not move execution");
    assert_eq!(phone.control(&source, &thread, Change::Read)?.assignment.as_ref(), Some(&fixed));
    mac_frontend.control(&source, &thread, Change::Assign { expected: Some(fixed.revision), to: phone_id.clone() })?;

    let wrong_workspace = scratch.0.join("not-served");
    let unavailable = Owner { workspace: &wrong_workspace, ..destination };
    let prepare = |dest| chat_handoff::prepare_move(&source, dest, &thread, installation, Some(&phone), None);
    assert!(prepare(&unavailable).is_err());
    let abandoned = prepare(&destination)?;
    let missing_socket = scratch.0.join("offline.sock");
    let offline = Owner { socket: &missing_socket, ..destination };
    assert!(chat_handoff::finish_move(&source, &offline, &abandoned.transfer, Some(&phone_key)).is_err());
    assert_eq!(submit_phone(&source)?, Reply::Accepted, "the source stays writable before release");
    wait_completed(&source, &thread);
    chat_handoff::cancel(&destination, abandoned)?;

    let source_revision = catalog_revision(&source)?;
    let destination_revision = catalog_revision(&destination)?;
    let staged = prepare(&destination)?;
    assert_eq!(call(destination.socket, Operation::ConfirmCodexChatStage {
        engine: remote_epoch.clone(), workspace: remote.clone(), stage: staged.transfer.id.clone(),
    })?, Reply::Accepted);
    // Until publication the destination provider has no thread.
    // preserves that precise refusal. A released source still has a write fence.
    let unpublished = Reply::RequestFailed { message: "Thread not found".into() };
    assert_eq!(submit_phone(&destination)?, unpublished, "confirmation alone cannot give the destination write access");
    let release = call_from(source.socket, &phone_key, Operation::CommitCodexChatRelease {
        engine: mac_epoch.clone(), workspace: mac.clone(), transfer: staged.transfer.clone(),
    })?;
    assert!(matches!(release, Reply::CodexChatReleased { receipt } if receipt.transfer == staged.transfer));
    assert_eq!(submit_phone(&source)?, Reply::Unavailable, "the source is fenced once it releases");
    assert_eq!(submit_phone(&destination)?, unpublished, "the destination stays fenced until publication");
    assert_eq!(catalog_handoff(&source, &thread)?, Some(CodexCatalogHandoff::Released));
    assert_eq!(catalog_handoff(&destination, &thread)?, None);
    assert_eq!(catalog_revision(&source)?, source_revision + 1);
    assert_eq!(catalog_revision(&destination)?, destination_revision);
    chat_handoff::finish_move(&source, &destination, &staged.transfer, Some(&phone_key))?;

    assert_eq!(catalog_handoff(&source, &thread)?, Some(CodexCatalogHandoff::Released));
    assert_eq!(catalog_handoff(&destination, &thread)?, Some(CodexCatalogHandoff::Local));
    assert_eq!(catalog_revision(&source)?, source_revision + 1);
    assert_eq!(catalog_revision(&destination)?, destination_revision + 1);
    assert_eq!(submit_phone(&source)?, Reply::Unavailable, "the Mac must not write a moved chat");
    assert_eq!(submit(&destination, &thread, Some(&mac_key))?, Reply::Accepted);
    wait_completed(&destination, &thread);
    assert_eq!(submit_phone(&destination)?, Reply::Accepted, "both frontends can use the published destination");
    wait_completed(&destination, &thread);
    // The fixture does not record its turns, so inspect the published rollout directly.
    let published = fs::read_dir(scratch.0.join("remote-profile/sessions"))?.flatten()
        .flat_map(|entry| walk(&entry.path())).find(|path| path.to_string_lossy().contains(&thread));
    let remote_rollout = published.expect("published rollout");
    let published = fs::read_to_string(&remote_rollout)?;
    assert!(published.contains(&thread) && published.contains(remote.to_str().unwrap()));
    assert!(published.contains(&transcript), "the full multi-frame history reached the destination");
    assert!(published.contains(uploaded.to_str().unwrap()), "the file reference moved into the destination workspace");
    assert!(!published.contains(previous_file.to_str().unwrap()));
    let last: serde_json::Value = serde_json::from_str(published.lines().last().expect("destination context"))?;
    assert_eq!(last["type"], "response_item");
    assert_eq!(last["ordinal"], 3);
    assert_eq!(last["payload"]["role"], "developer");
    assert!(last["payload"]["content"][0]["text"].as_str().unwrap().starts_with(DEVICE_NOTICE));
    assert_eq!(published.matches(DEVICE_NOTICE).count(), 1);
    assert!(!fs::read_to_string(&rollout)?.contains(DEVICE_NOTICE), "the former owner's copy stays unchanged");
    let updated = serde_json::json!({
        "ordinal": 4, "type": "response_item", "payload": {"type": "message", "role": "assistant",
            "content": [{"type": "output_text", "text": "A turn on the remote owner"}]}
    });
    writeln!(fs::OpenOptions::new().append(true).open(&remote_rollout)?, "{updated}")?;
    assert!(chat_handoff::prepare_move(&destination, &source, &thread, "mac-fixture", Some(&phone), Some(&mac_id)).is_err());
    mac_frontend.control(&destination, &thread, Change::Read)?;
    let returned = chat_handoff::prepare_move(&destination, &source, &thread, "mac-fixture", Some(&phone), Some(&mac_id))?;
    chat_handoff::finish_move(&destination, &source, &returned.transfer, Some(&phone_key))?;
    assert_eq!(catalog_revision(&source)?, source_revision + 2);
    assert_eq!(catalog_revision(&destination)?, destination_revision + 2);
    chat_handoff::finish_move(&source, &destination, &staged.transfer, Some(&phone_key))?;
    assert_eq!(catalog_revision(&source)?, source_revision + 2);
    assert_eq!(catalog_revision(&destination)?, destination_revision + 2);
    assert_eq!(catalog_handoff(&source, &thread)?, Some(CodexCatalogHandoff::Local));
    assert_eq!(catalog_handoff(&destination, &thread)?, Some(CodexCatalogHandoff::Released));
    assert_eq!(submit(&source, &thread, Some(&mac_key))?, Reply::Accepted);
    wait_completed(&source, &thread);
    assert_eq!(submit_phone(&source)?, Reply::Accepted, "the phone can send to the current execution owner after return");
    wait_completed(&source, &thread);
    assert_eq!(submit_phone(&destination)?, Reply::Unavailable, "retrying the old move must leave the former owner read-only");
    let returned = fs::read_to_string(&rollout)?;
    assert!(returned.contains("A turn on the remote owner"));
    assert!(returned.contains(previous_file.to_str().unwrap()));
    let last: serde_json::Value = serde_json::from_str(returned.lines().last().expect("return context"))?;
    assert_eq!(last["ordinal"], 5);
    assert!(last["payload"]["content"][0]["text"].as_str().unwrap().starts_with(DEVICE_NOTICE));
    assert_eq!(returned.matches(DEVICE_NOTICE).count(), 2, "one notice per move, even after replaying the old receipt");
    assert_eq!(fs::read_to_string(&remote_rollout)?.matches(DEVICE_NOTICE).count(), 1);
    Ok(())
}
