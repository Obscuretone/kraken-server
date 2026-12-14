use kraken::client_protocol::*;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeSet;

#[derive(Deserialize, Serialize)]
#[serde(untagged)]
enum Frame {
    Client(Request),
    Server(ServerFrame),
}

#[test]
fn recorded_turn_replays_after_approval_without_duplicate_text() {
    let mut requests = BTreeSet::new();
    let mut events = Vec::new();
    let mut opened = None;
    for (index, line) in include_str!("fixtures/client-protocol-v1.jsonl")
        .lines()
        .enumerate()
    {
        let wire: Value = serde_json::from_str(line).unwrap();
        let frame: Frame = serde_json::from_str(line)
            .unwrap_or_else(|error| panic!("recording line {}: {error}", index + 1));
        assert_eq!(serde_json::to_value(&frame).unwrap(), wire);
        match frame {
            Frame::Client(request) => assert!(requests.insert(request.request_id)),
            Frame::Server(ServerFrame::Reply {
                request_id, result, ..
            }) => {
                assert!(requests.remove(&request_id));
                if let Reply::Opened {
                    chat_id,
                    through,
                    sync: OpenSync::Snapshot(snapshot),
                } = result
                {
                    assert_eq!(chat_id, snapshot.chat.chat_id);
                    assert!(opened.replace((through, snapshot)).is_none());
                }
            }
            Frame::Server(ServerFrame::Event { event, .. }) => events.push(event),
            Frame::Server(ServerFrame::Error { .. }) => panic!("unexpected error in recording"),
        }
    }
    assert!(requests.is_empty());

    let (mut through, mut snapshot) = opened.unwrap();
    let mut events = events.into_iter();
    let apply = |snapshot: &mut ChatSnapshot, through: &mut Position, event: ChatEvent| {
        assert_eq!(event.chat_id, snapshot.chat.chat_id);
        assert_eq!(event.position.stream_id, through.stream_id);
        if event.position.sequence <= through.sequence {
            return;
        }
        assert_eq!(
            u64::from(event.position.sequence),
            u64::from(through.sequence) + 1
        );
        match event.update {
            ChatUpdate::ItemUpserted { item } => {
                if let Some(existing) = snapshot
                    .items
                    .iter_mut()
                    .find(|row| row.item_id == item.item_id)
                {
                    *existing = item;
                } else {
                    snapshot.items.push(item);
                }
            }
            ChatUpdate::TextDelta { item_id, append } => {
                let item = snapshot
                    .items
                    .iter_mut()
                    .find(|row| row.item_id == item_id)
                    .unwrap();
                item.text.push_str(&append);
            }
            ChatUpdate::TurnChanged { turn } => snapshot.turn = Some(turn),
            ChatUpdate::QuotaChanged { quota } => snapshot.quota = quota,
            ChatUpdate::ApprovalRequested { approval } => snapshot.pending_approvals.push(approval),
            ChatUpdate::ApprovalResolved {
                approval_id,
                resolution,
            } => {
                assert_eq!(resolution, ApprovalResolution::Denied);
                assert_eq!(
                    snapshot.pending_approvals.pop().unwrap().approval_id,
                    approval_id
                );
            }
            other => panic!("unexpected update in recording: {other:?}"),
        }
        *through = event.position;
    };

    for event in events.by_ref().take(6) {
        apply(&mut snapshot, &mut through, event);
    }
    assert_eq!(snapshot.items[3].text, "Streaming works.");
    assert_eq!(
        snapshot.pending_approvals[0].command.as_deref(),
        Some("pwd")
    );
    assert_eq!(snapshot.turn.as_ref().unwrap().status, TurnStatus::Running);
    assert_eq!(snapshot.quota[0].used_percent, 24);

    let reconnect = Request {
        version: Version::V1,
        request_id: "reopen-1".into(),
        command: Command::OpenChat {
            chat_id: snapshot.chat.chat_id.clone(),
            after: Some(through.clone()),
        },
    };
    assert_eq!(
        serde_json::to_value(reconnect).unwrap(),
        json!({
            "version": 1, "request_id": "reopen-1",
            "command": {"type": "open_chat", "chat_id": "chat-a", "after": {"stream_id":"stream-a", "sequence":6}}
        })
    );
    let ServerFrame::Reply { request_id, result: Reply::Opened { through: replay_through, sync: OpenSync::Replay, .. }, .. } = serde_json::from_value(json!({
        "version":1,"type":"reply","request_id":"reopen-1",
        "result":{"type":"opened","chat_id":"chat-a","through":{"stream_id":"stream-a","sequence":9},"sync":{"type":"replay"}}
    })).unwrap() else {
        panic!("replay response expected");
    };
    assert_eq!(request_id, "reopen-1");

    for event in events {
        let wire = serde_json::to_vec(&event).unwrap();
        apply(&mut snapshot, &mut through, event);
        apply(
            &mut snapshot,
            &mut through,
            serde_json::from_slice(&wire).unwrap(),
        );
    }
    assert_eq!(through, replay_through);
    assert!(snapshot.pending_approvals.is_empty());
    assert_eq!(snapshot.turn.unwrap().status, TurnStatus::Completed);
    assert_eq!(snapshot.items[2].text, "Synthetic prompt\nSecond line");
    assert_eq!(
        snapshot.items[3].text,
        "Streaming works.\nApproval response: decline."
    );
}

#[test]
fn chat_sequences_are_independent_and_do_not_wrap() {
    let stream = |id: &str, sequence| Position {
        stream_id: id.into(),
        sequence,
    };
    let mut a = ChatSequence::new("chat-a".into(), stream("stream-a", Sequence::ZERO));
    let mut b = ChatSequence::new("chat-b".into(), stream("stream-b", Sequence::ZERO));
    let update = || ChatUpdate::QueueChanged { queue: Vec::new(), truncated: false };
    for (chat, chat_id, stream_id, sequence) in [
        (&mut a, "chat-a", "stream-a", 1),
        (&mut b, "chat-b", "stream-b", 1),
    ] {
        let event = chat.next_event(update()).unwrap();
        assert_eq!(event.chat_id, chat_id);
        assert_eq!(
            event.position,
            stream(stream_id, Sequence::try_from(sequence).unwrap())
        );
    }
    assert_eq!(
        u64::from(a.next_event(update()).unwrap().position.sequence),
        2
    );
    assert_eq!(u64::from(b.position().sequence), 1);

    let end = stream("stream-end", Sequence::try_from(Sequence::MAX).unwrap());
    let mut restored = ChatSequence::new(
        "chat-a".into(),
        stream("stream-end", Sequence::try_from(Sequence::MAX - 1).unwrap()),
    );
    assert_eq!(restored.next_event(update()).unwrap().position, end);
    assert!(restored.next_event(update()).is_none());
    assert_eq!(*restored.position(), end);
    assert!(serde_json::from_str::<Sequence>("9007199254740992").is_err());
    assert!(serde_json::from_str::<Sequence>("-1").is_err());
    assert!(
        serde_json::from_value::<ChatEvent>(json!({
            "chat_id":"chat-a", "position":{"stream_id":"stream-a","sequence":0},
            "update":{"type":"queue_changed","queue":[]}
        }))
        .is_err()
    );
}

#[test]
fn each_command_has_a_v1_wire_shape() {
    let commands = [
        json!({"type":"list_projects"}),
        json!({"type":"list_chats","project_id":"project-a","cursor":"page-2"}),
        json!({"type":"list_project_models","project_id":"project-a"}),
        json!({"type":"create_chat","project_id":"project-a","vendor":"openai"}),
        json!({"type":"create_chat","project_id":"project-a","vendor":"anthropic"}),
        json!({"type":"list_chat_history","chat_id":"chat-a","before":"history-cursor"}),
        json!({"type":"open_chat","chat_id":"chat-a","after":null}),
        json!({"type":"list_models","chat_id":"chat-a"}),
        json!({"type":"send","chat_id":"chat-a","text":"Hello"}),
        json!({"type":"stop","chat_id":"chat-a","turn_id":"turn-a"}),
        json!({"type":"queue","chat_id":"chat-a","text":"Follow up"}),
        json!({"type":"steer","chat_id":"chat-a","turn_id":"turn-a","text":"Check the output"}),
        json!({"type":"answer_approval","chat_id":"chat-a","approval_id":"approval-a","decision":"deny"}),
        json!({"type":"change_model","chat_id":"chat-a","model":{"model_id":"model-a","effort":"high"}}),
    ];
    for command in commands {
        let mut wire = json!({"version":1,"request_id":"call-1","command":command});
        let request: Request = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(serde_json::to_value(request).unwrap(), wire);
        wire["version"] = json!(2);
        assert!(serde_json::from_value::<Request>(wire).is_err());
    }
    let mut error = json!({"version":1,"type":"error","request_id":"call-1","code":"conflict","message":"Turn already finished"});
    let frame: ServerFrame = serde_json::from_value(error.clone()).unwrap();
    assert_eq!(serde_json::to_value(frame).unwrap(), error);
    error["version"] = json!(2);
    assert!(serde_json::from_value::<ServerFrame>(error).is_err());
}
