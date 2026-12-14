use kraken::claude_store::new_session_id;
use kraken::desktop_bridge::{DesktopBridge, Operation, Reply, Submission, call};
use kraken::engine::{
    Engine, Event, NativeSkillAnswer, NativeSkillChoice, NativeSkillDraft, NativeSkillOperation,
    NativeSkillReview,
};
use serde_json::{Value, json};
use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use std::{fs, io, thread};

struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn native_skill_review_binds_the_viewer_draft_workspace_and_turn() -> io::Result<()> {
    exercise_native_skill_review(false)
}

#[test]
fn workspace_owner_uses_the_same_native_skill_review() -> io::Result<()> {
    exercise_native_skill_review(true)
}

fn exercise_native_skill_review(workspace_owner: bool) -> io::Result<()> {
    let parent = if cfg!(target_os = "macos") {
        "/private/tmp"
    } else {
        "/tmp"
    };
    let root = Scratch(PathBuf::from(parent).join(new_session_id()?));
    fs::DirBuilder::new().mode(0o700).create(&root.0)?;
    let workspace = root.0.join("project");
    let foreign = root.0.join("foreign");
    fs::create_dir(&workspace)?;
    fs::create_dir(&foreign)?;
    fs::write(workspace.join(".phone-skill-fixture"), "")?;
    let skill = workspace.join("schedule-skill/SKILL.md");
    fs::create_dir(skill.parent().unwrap())?;
    fs::write(&skill, "Version 1")?;
    let catalog = root.0.join("projects.json");
    fs::write(&catalog, json!({"selected":workspace,"projects":[{"folder":workspace,"name":"Phone skill fixture"}]}).to_string())?;
    let provider = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fake_server.py");
    let socket = root.0.join("owner.sock");
    let engine = if workspace_owner {
        Engine::launch_chat_owner(provider, workspace.clone(), None, &socket)?
    } else {
        Engine::launch_with_project_catalog(
            provider,
            workspace.clone(),
            None,
            Some(root.0.join("replies.json")),
            None,
            Some(catalog.clone()),
        )?
    };
    let _bridge = if workspace_owner {
        DesktopBridge::bind_for_workspace(&socket, workspace.clone(), engine.remote_sender())?
    } else {
        DesktopBridge::bind_for_project_catalog(&socket, catalog, engine.remote_sender())?
    };
    let Reply::Hello { engine: epoch } = call(&socket, Operation::Hello)? else {
        panic!("owner epoch")
    };
    let viewer = new_session_id()?;
    let reconnected = new_session_id()?;
    let prepare = |draft: NativeSkillDraft, viewer: &str| {
        call(
            &socket,
            Operation::ReviewNativeSkills {
                engine: epoch.clone(),
                viewer: viewer.into(),
                draft,
            },
        )
    };
    let review = |draft: &NativeSkillDraft| -> NativeSkillReview {
        let response = prepare(draft.clone(), &viewer).unwrap();
        let Reply::NativeSkillReview {
            review: Some(review),
        } = response
        else {
            panic!("expected skill review, received {response:?}");
        };
        review
    };
    let confirm = |first: Reply, id: &str| -> io::Result<Reply> {
        let deadline = Instant::now() + Duration::from_secs(6);
        let mut current = first;
        while current == Reply::Pending && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(15));
            current = call(
                &socket,
                Operation::Receipt {
                    engine: epoch.clone(),
                    request_id: id.into(),
                },
            )?;
        }
        Ok(current)
    };
    let submit = |draft: NativeSkillDraft,
                  viewer: &str,
                  token: &str,
                  id: &str,
                  answers: Vec<NativeSkillAnswer>| {
        let first = call(
            &socket,
            Operation::SubmitReviewedNativeSkills {
                engine: epoch.clone(),
                draft,
                viewer: viewer.into(),
                token: token.into(),
                request_id: id.into(),
                answers,
            },
        )?;
        confirm(first, id)
    };
    let wait_finished = || {
        loop {
            if matches!(engine.events.recv_timeout(Duration::from_secs(5)).expect("owner event"),
                Event::TurnFinished { thread, .. } if thread == "fixture-thread")
            {
                break;
            }
        }
    };
    let ask = |choice| vec![NativeSkillAnswer { id: 0, choice }];
    let send = NativeSkillDraft {
        thread: "fixture-thread".into(),
        workspace: workspace.clone(),
        text: "Phone skill send. $schedule-skill".into(),
        attachments: Vec::new(),
        operation: NativeSkillOperation::Send {
            model: None,
            effort: None,
        },
    };
    let audit = workspace.join("phone-skill-audit.jsonl");
    assert_eq!(
        prepare(
            NativeSkillDraft {
                workspace: foreign,
                ..send.clone()
            },
            &viewer
        )?,
        Reply::WrongWorkspace
    );
    assert_eq!(
        prepare(
            NativeSkillDraft {
                text: "Plain draft".into(),
                ..send.clone()
            },
            &viewer
        )?,
        Reply::NativeSkillReview { review: None }
    );
    let first = review(&send);
    assert_eq!(first.skills.len(), 1);
    assert_eq!(first.skills[0].name, "schedule-skill");
    assert!(first.skills[0].connections[0].contains("https://example.invalid"));
    assert!(first.skills[0].can_remember);
    assert!(!audit.exists());
    let changed_draft = NativeSkillDraft {
        text: "Phone skill changed. $schedule-skill".into(),
        ..send.clone()
    };
    assert_eq!(
        submit(
            changed_draft,
            &viewer,
            &first.token,
            &new_session_id()?,
            ask(NativeSkillChoice::AllowOnce)
        )?,
        Reply::SkillReviewExpired
    );
    assert_eq!(
        submit(
            send.clone(),
            &reconnected,
            &first.token,
            &new_session_id()?,
            ask(NativeSkillChoice::AllowOnce)
        )?,
        Reply::SkillReviewExpired
    );
    assert_eq!(
        submit(
            send.clone(),
            &viewer,
            &first.token,
            &new_session_id()?,
            ask(NativeSkillChoice::Skip)
                .into_iter()
                .chain(ask(NativeSkillChoice::AllowOnce))
                .collect()
        )?,
        Reply::InvalidRequest
    );
    let moved = workspace.join(".phone-skill-moved");
    fs::write(&moved, "")?;
    assert_eq!(
        submit(
            send.clone(),
            &viewer,
            &first.token,
            &new_session_id()?,
            ask(NativeSkillChoice::AllowOnce)
        )?,
        Reply::WrongWorkspace
    );
    fs::remove_file(moved)?;
    for (marker, change) in [
        (".phone-skill-binding", "updated"),
        (".phone-skill-account", "fixture-other-account"),
    ] {
        let before = review(&send);
        let path = workspace.join(marker);
        fs::write(&path, change)?;
        assert_eq!(
            submit(
                send.clone(),
                &viewer,
                &before.token,
                &new_session_id()?,
                ask(NativeSkillChoice::AllowOnce)
            )?,
            Reply::SkillReviewExpired
        );
        fs::remove_file(path)?;
    }
    let before_change = review(&send);
    fs::write(&skill, "Version 2")?;
    assert_eq!(
        submit(
            send.clone(),
            &viewer,
            &before_change.token,
            &new_session_id()?,
            ask(NativeSkillChoice::Remember)
        )?,
        Reply::SkillReviewExpired
    );
    let removed_review = review(&send);
    let removed = workspace.join(".phone-skill-removed");
    fs::write(&removed, "")?;
    assert_eq!(
        submit(
            send.clone(),
            &viewer,
            &removed_review.token,
            &new_session_id()?,
            ask(NativeSkillChoice::AllowOnce)
        )?,
        Reply::WrongWorkspace
    );
    fs::remove_file(removed)?;
    assert!(!audit.exists());

    let superseded = review(&send);
    let skip = review(&send);
    assert_eq!(
        submit(
            send.clone(),
            &viewer,
            &superseded.token,
            &new_session_id()?,
            ask(NativeSkillChoice::AllowOnce)
        )?,
        Reply::SkillReviewExpired
    );
    let request = new_session_id()?;
    assert_eq!(
        call(
            &socket,
            Operation::SubmitReviewedNativeSkills {
                engine: "stale-owner".into(),
                draft: send.clone(),
                viewer: viewer.clone(),
                token: skip.token.clone(),
                request_id: request.clone(),
                answers: ask(NativeSkillChoice::Skip)
            }
        )?,
        Reply::EngineChanged
    );
    assert_eq!(
        submit(
            send.clone(),
            &viewer,
            &skip.token,
            &request,
            ask(NativeSkillChoice::Skip)
        )?,
        Reply::Accepted
    );
    wait_finished();
    assert_eq!(
        submit(
            send.clone(),
            &viewer,
            &skip.token,
            &request,
            ask(NativeSkillChoice::Skip)
        )?,
        Reply::Accepted
    );
    assert_eq!(
        submit(
            send.clone(),
            &viewer,
            &skip.token,
            &new_session_id()?,
            ask(NativeSkillChoice::Skip)
        )?,
        Reply::SkillReviewExpired
    );

    let begin = new_session_id()?;
    assert_eq!(
        confirm(
            call(
                &socket,
                Operation::SubmitPrompt {
                    engine: epoch.clone(),
                    attachments: Vec::new(),
                    submission: Submission {
                        request_id: begin.clone(),
                        workspace: workspace.clone(),
                        thread: send.thread.clone(),
                        text: "Phone skill base.".into(),
                        model: None,
                        effort: None,
                        service_tier: None
                    }
                }
            )?,
            &begin
        )?,
        Reply::Accepted
    );
    let queue = NativeSkillDraft {
        text: "Phone skill queue. $schedule-skill".into(),
        operation: NativeSkillOperation::Queue {
            turn: "phone-skill-active".into(),
        },
        ..send.clone()
    };
    let steer = NativeSkillDraft {
        text: "Phone skill steer. $schedule-skill".into(),
        operation: NativeSkillOperation::Steer {
            turn: "phone-skill-active".into(),
        },
        ..send.clone()
    };
    let queue_review = review(&queue);
    assert_eq!(
        submit(
            steer.clone(),
            &viewer,
            &queue_review.token,
            &new_session_id()?,
            ask(NativeSkillChoice::AllowOnce)
        )?,
        Reply::SkillReviewExpired
    );
    assert_eq!(
        submit(
            queue,
            &viewer,
            &queue_review.token,
            &new_session_id()?,
            ask(NativeSkillChoice::Remember)
        )?,
        Reply::Accepted
    );
    let switched_account = workspace.join(".phone-skill-account");
    fs::write(&switched_account, "fixture-other-account")?;
    assert_eq!(
        review(&steer).skills.len(),
        1,
        "another account inherited the remembered grant"
    );
    fs::remove_file(switched_account)?;
    let steer_review = review(&steer);
    assert!(steer_review.skills.is_empty());
    assert_eq!(
        submit(
            steer.clone(),
            &viewer,
            &steer_review.token,
            &new_session_id()?,
            Vec::new()
        )?,
        Reply::Accepted
    );
    wait_finished();
    assert_eq!(prepare(steer, &viewer)?, Reply::Busy);
    let entries: Vec<Value> = fs::read_to_string(audit)?
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        entries[0]["text"].as_str().unwrap().trim(),
        "Phone skill send."
    );
    assert_eq!(
        entries[1],
        json!({"method":"turn/start","text":"Phone skill base."})
    );
    assert_eq!(
        entries[2],
        json!({"method":"thread/queue/add","text":"Phone skill queue. $schedule-skill"})
    );
    assert_eq!(
        entries[3],
        json!({"method":"turn/steer","text":"Phone skill steer. $schedule-skill"})
    );
    assert_eq!(entries.len(), 4);
    engine.stop();
    Ok(())
}
