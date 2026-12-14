use kraken::client_protocol::{ChatUpdate, ErrorCode, ItemKind, TurnStatus};
use kraken::engine::ClaudeSetup;
use kraken::sync_engine::{ChatProvider, EngineChat};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "kraken-sync-engine-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        fs::create_dir(&path).unwrap();
        fs::write(path.join("signed-in"), "fixture").unwrap();
        Self(path)
    }

    fn chat(&self, provider: ChatProvider) -> EngineChat {
        let tests = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests");
        EngineChat::launch(
            tests.join("fake_server.py"),
            self.0.clone(),
            ClaudeSetup {
                binary: tests.join("fake_claude.py"),
                config_dir: Some(self.0.clone()),
            },
            provider,
        )
        .unwrap()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn codex() -> ChatProvider {
    ChatProvider::Codex {
        model: "fixture-model".into(),
        effort: Some("high".into()),
    }
}

fn send(chat: &mut EngineChat, id: &str, text: &str) {
    let [running, user] = chat.send(id.into(), text.into()).unwrap();
    assert!(matches!(running, ChatUpdate::TurnChanged { turn }
        if turn.turn_id == id && turn.status == TurnStatus::Running));
    assert!(matches!(user, ChatUpdate::ItemUpserted { item }
        if item.turn_id == id && item.kind == ItemKind::User && item.text == text));
}

fn finish(chat: &mut EngineChat, id: &str) -> (TurnStatus, String) {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut output = String::new();
    let mut item_ids = Vec::new();
    loop {
        let next = chat
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap();
        match next {
            ChatUpdate::ItemUpserted { item } => {
                assert_eq!(item.kind, ItemKind::Assistant);
                assert_eq!(item.turn_id, id);
                assert!(!item_ids.contains(&item.item_id));
                assert!(item.item_id.starts_with(&format!("{id}/assistant/")));
                item_ids.push(item.item_id);
                output.push_str(&item.text);
            }
            ChatUpdate::TextDelta { item_id, append } => {
                assert!(
                    item_ids.contains(&item_id),
                    "a delta requires its public item"
                );
                output.push_str(&append);
            }
            ChatUpdate::TurnChanged { turn } => {
                assert_eq!(turn.turn_id, id);
                return (turn.status, output);
            }
            other => panic!("unexpected update: {other:?}"),
        }
    }
}

#[test]
fn codex_streams_through_the_engine_and_stops_a_pending_turn() {
    let scratch = Scratch::new();
    let mut chat = scratch.chat(codex());

    send(&mut chat, "web-1", "Check the fixture.");
    assert!(matches!(
        chat.send("web-2".into(), "Too early".into()),
        Err((ErrorCode::Conflict, _))
    ));
    assert!(matches!(
        chat.stop("old-turn"),
        Err((ErrorCode::Conflict, _))
    ));
    let (status, text) = finish(&mut chat, "web-1");
    assert_eq!(status, TurnStatus::Completed);
    assert_eq!(text, "Streaming works.\nApproval response: decline.");

    send(&mut chat, "web-2", "Flood the fixture stream");
    chat.stop("web-2").unwrap();
    chat.stop("web-2").unwrap();
    let (status, _) = finish(&mut chat, "web-2");
    assert_eq!(status, TurnStatus::Stopped);
    assert!(matches!(chat.stop("web-2"), Err((ErrorCode::Conflict, _))));
}

#[test]
fn claude_streams_and_stops_in_the_same_engine_chat() {
    let scratch = Scratch::new();
    let mut chat = scratch.chat(ChatProvider::Claude);

    send(&mut chat, "phone-1", "Say hello");
    assert_eq!(
        finish(&mut chat, "phone-1"),
        (TurnStatus::Completed, "Hello from Claude.".into())
    );

    send(&mut chat, "phone-2", "Wait for stop");
    chat.stop("phone-2").unwrap();
    assert_eq!(
        finish(&mut chat, "phone-2"),
        (TurnStatus::Stopped, "Working".into())
    );
    assert_eq!(
        fs::read_to_string(scratch.0.join("interrupts")).unwrap(),
        "2\n"
    );

    send(&mut chat, "phone-3", "Use a tool");
    assert_eq!(
        finish(&mut chat, "phone-3"),
        (TurnStatus::Completed, "Tool denied.".into())
    );
}

#[test]
fn rejected_send_and_provider_exit_fail_the_matching_public_turn() {
    let scratch = Scratch::new();
    let mut chat = scratch.chat(codex());
    send(&mut chat, "reject", "Rejected synthetic prompt");
    assert_eq!(
        finish(&mut chat, "reject"),
        (TurnStatus::Failed, String::new())
    );

    send(&mut chat, "crash", "Exit the App Server");
    assert_eq!(
        finish(&mut chat, "crash"),
        (TurnStatus::Failed, String::new())
    );
    assert!(matches!(
        chat.send("after-crash".into(), "Hello".into()),
        Err((ErrorCode::Unavailable, _))
    ));
}
