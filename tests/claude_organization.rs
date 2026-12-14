use kraken::claude_store;
use kraken::engine::{Action, ClaudeSetup, Engine, Event, ThreadChange, ThreadPage, ThreadQuery};
use serde_json::json;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn event(engine: &Engine, matches: impl Fn(&Event) -> bool) -> Event {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let event = engine
            .events
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap();
        if matches(&event) {
            return event;
        }
    }
}

fn list(engine: &Engine, workspace: &Path, archived: bool, pinned_only: bool) -> ThreadPage {
    engine
        .send(Action::List(ThreadQuery {
            workspace: workspace.to_owned(),
            search: String::new(),
            archived,
            pinned_only,
            cursor: None,
        }))
        .unwrap();
    let Event::Threads(page) = event(engine, |event| matches!(event, Event::Threads(_))) else {
        unreachable!()
    };
    page
}

#[test]
fn claude_sidebar_flags_survive_restart_without_editing_history() {
    let scratch = Scratch(
        std::env::temp_dir().join(format!("kraken-claude-organization-{}", std::process::id())),
    );
    fs::create_dir(&scratch.0).unwrap();
    let base = scratch.0.canonicalize().unwrap();
    let workspace = base.join("example/project");
    let collision = base.join("example-project");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir(&collision).unwrap();
    let config = base.join("claude");
    let state = base.join("kraken/projects.claude-chats.json");
    let session = "55b9bd17-a613-4850-9006-ce920143fe33";
    let thread = claude_store::thread_id(session);
    let history = claude_store::session_file(&config.join("projects"), &workspace, session);
    assert_eq!(
        history,
        claude_store::session_file(&config.join("projects"), &collision, session)
    );
    fs::create_dir_all(history.parent().unwrap()).unwrap();
    let original = format!(
        "{}\n",
        json!({
            "cwd": workspace, "sessionId": session, "type": "user",
            "message": {"role": "user", "content": "Disposable sidebar chat"}
        })
    );
    fs::write(&history, &original).unwrap();

    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let launch = || {
        let engine = Engine::launch_with_storage(
            fixtures.join("fake_server.py"),
            workspace.clone(),
            Some(ClaudeSetup {
                binary: fixtures.join("fake_claude.py"),
                config_dir: Some(config.clone()),
            }),
            None,
            Some(state.clone()),
        )
        .unwrap();
        event(&engine, |event| matches!(event, Event::Account { .. }));
        engine
    };
    let request = |engine: &Engine, folder: &Path, change| {
        engine
            .send(Action::ChangeThread {
                id: thread.clone(),
                workspace: folder.to_owned(),
                change,
            })
            .unwrap();
        event(engine, |event| {
            matches!(event, Event::ThreadChanged { .. } | Event::Finished(_))
        })
    };

    let engine = launch();
    assert!(list(&engine, &workspace, false, true).rows.is_empty());
    assert!(
        !list(&engine, &workspace, false, false)
            .rows
            .iter()
            .find(|row| row.id == thread)
            .unwrap()
            .pinned
    );
    assert!(matches!(
        request(&engine, &collision, ThreadChange::Pin(true)),
        Event::Finished(_)
    ));
    assert!(!state.exists());
    assert!(matches!(
        request(&engine, &workspace, ThreadChange::Pin(true)),
        Event::ThreadChanged {
            status: "Thread pinned",
            detached: false
        }
    ));
    let pinned = list(&engine, &workspace, false, true).rows;
    assert_eq!(pinned.len(), 1);
    assert_eq!(pinned[0].id, thread);
    assert!(pinned[0].pinned);
    assert!(list(&engine, &collision, false, true).rows.is_empty());
    engine.send(Action::Resume(thread.clone())).unwrap();
    event(&engine, |event| matches!(event, Event::History { .. }));
    assert!(matches!(
        request(&engine, &workspace, ThreadChange::Archive),
        Event::ThreadChanged {
            status: "Thread archived",
            detached: true
        }
    ));
    assert!(
        list(&engine, &workspace, false, false)
            .rows
            .iter()
            .all(|row| row.id != thread)
    );
    assert_eq!(
        fs::metadata(&state).unwrap().permissions().mode() & 0o777,
        0o600
    );
    engine.stop();

    let engine = launch();
    assert!(list(&engine, &workspace, false, true).rows.is_empty());
    let archives = list(&engine, &workspace, true, false).rows;
    assert_eq!(archives.len(), 1);
    assert_eq!(archives[0].id, thread);
    assert!(archives[0].pinned);
    engine.send(Action::Resume(thread.clone())).unwrap();
    assert!(matches!(
        event(&engine, |event| matches!(event, Event::Finished(_) | Event::Attached(_))),
        Event::Finished(message) if message.contains("Restore")
    ));
    assert!(matches!(
        request(&engine, &workspace, ThreadChange::Restore),
        Event::ThreadChanged {
            status: "Thread restored",
            detached: false
        }
    ));
    assert!(list(&engine, &workspace, true, false).rows.is_empty());
    assert_eq!(list(&engine, &workspace, false, true).rows[0].id, thread);
    assert!(matches!(
        request(&engine, &workspace, ThreadChange::Pin(false)),
        Event::ThreadChanged {
            status: "Thread unpinned",
            detached: false
        }
    ));
    assert!(list(&engine, &workspace, false, true).rows.is_empty());
    engine.send(Action::Resume(thread)).unwrap();
    assert!(matches!(
        event(&engine, |event| matches!(event, Event::History { .. })),
        Event::History { page, .. } if page.plain_text().contains("Disposable sidebar chat")
    ));
    engine.stop();
    assert_eq!(fs::read_to_string(history).unwrap(), original);
}
