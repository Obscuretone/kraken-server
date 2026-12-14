//! A single remote chat backed by Kraken's private provider engine.
//!
//! Run one adapter on a worker and serialize commands with event consumption.
//! The caller owns authentication, chat IDs, sequence allocation, and replay.

use crate::client_protocol::{
    Approval, ApprovalDecision, ApprovalResolution, ChatUpdate, ErrorCode, Item, ItemKind, Turn,
    TurnStatus,
};
use crate::engine::{
    Action, CLAUDE_MODEL_PREFIX, ClaudeSetup, Engine, Event, Prompt, TurnOptions,
    claude_auth_status,
};
use crate::transcript::{Role, Update};
use std::collections::HashMap;
use std::io;
use std::path::PathBuf;
use std::sync::mpsc::{RecvTimeoutError, TryRecvError};
use std::time::{Duration, Instant};

const MESSAGE_LIMIT: usize = 8 * 1024;
const TURN_OUTPUT_LIMIT: usize = 32 * 1024;
const REPLY_LIMIT: usize = 16;
const APPROVAL_LIMIT: usize = 8 * 1024;
const APPROVAL_LIFETIME: Duration = Duration::from_secs(120);

pub enum ChatProvider {
    /// An explicit model keeps the engine from switching providers if the
    /// Codex App Server disconnects before a Send reaches its worker.
    Codex {
        model: String,
        effort: Option<String>,
    },
    Claude,
}

pub type CommandError = (ErrorCode, &'static str);

pub struct EngineChat {
    engine: Option<Engine>,
    workspace: PathBuf,
    provider: ChatProvider,
    thread: Option<String>,
    turn: Option<ActiveTurn>,
    available: bool,
    approval: Option<PendingApproval>,
    terminal_update: Option<ChatUpdate>,
    request_approval: bool,
}

struct PendingApproval {
    public: Approval,
    request: u64,
    expires: Instant,
}

struct ActiveTurn {
    id: String,
    acknowledged: bool,
    stop_requested: bool,
    replies: HashMap<(String, u64), String>,
    output_bytes: usize,
}

impl EngineChat {
    /// Starts a fresh chat using configured provider executables. This blocks
    /// until the account checks pass. Claude also supplies the injection guard.
    pub fn launch(
        codex: PathBuf,
        workspace: PathBuf,
        claude: ClaudeSetup,
        provider: ChatProvider,
    ) -> io::Result<Self> {
        let workspace = workspace.canonicalize()?;
        if !workspace.is_dir() || workspace.to_str().is_none() {
            return Err(io::Error::other("A UTF-8 workspace directory is required"));
        }
        if matches!(&provider, ChatProvider::Codex { model, .. }
            if model.trim().is_empty() || model.starts_with(CLAUDE_MODEL_PREFIX))
        {
            return Err(io::Error::other("A Codex model ID is required"));
        }
        if !claude_auth_status(&claude).map_err(io::Error::other)?.0 {
            return Err(io::Error::other("Claude Code is signed out"));
        }
        let engine = Engine::launch_with_claude(codex, workspace.clone(), Some(claude))?;
        let chat = Self {
            engine: Some(engine),
            workspace,
            provider,
            thread: None,
            turn: None,
            available: true,
            approval: None,
            terminal_update: None,
            request_approval: false,
        };
        let deadline = Instant::now() + Duration::from_secs(17);
        loop {
            match chat
                .engine()
                .events
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            {
                Ok(Event::Account {
                    mode: "Signed out", ..
                }) => {
                    return Err(io::Error::other("Codex App Server is signed out"));
                }
                Ok(Event::Account { .. }) => break,
                Ok(Event::CodexDown(_) | Event::Failure(_)) => {
                    return Err(io::Error::other("Codex App Server could not start"));
                }
                Err(error) => return Err(io::Error::other(error)),
                _ => {}
            }
        }
        chat.engine()
            .send(Action::Safety {
                auto_approve: false,
                guard: true,
            })
            .map_err(io::Error::other)?;
        Ok(chat)
    }

    /// Enable explicit per-request decisions for an authenticated, audited host.
    pub fn enable_approvals(&mut self) {
        self.request_approval = true;
    }

    pub fn pending_approval(&self) -> Option<&Approval> {
        self.approval.as_ref().map(|pending| &pending.public)
    }

    /// The caller holds the chat lock and records the decision durably before
    /// invoking the provider action. An expired or stale ID cannot be reused.
    pub fn answer_approval(
        &mut self,
        approval_id: &str,
        decision: ApprovalDecision,
        record: impl FnOnce(&Approval, ApprovalDecision) -> io::Result<()>,
    ) -> Result<ChatUpdate, CommandError> {
        let pending = self.approval.as_ref().filter(|pending| {
            pending.public.approval_id == approval_id
                && pending.expires > Instant::now()
                && self.turn.as_ref().is_some_and(|turn| !turn.stop_requested)
        });
        let Some(pending) = pending else {
            return Err((ErrorCode::Conflict, "This approval is no longer pending"));
        };
        record(&pending.public, decision).map_err(|_| {
            (
                ErrorCode::Unavailable,
                "The approval audit could not be written",
            )
        })?;
        let accepted = decision == ApprovalDecision::Approve;
        let pending = self.approval.take().expect("matching approval");
        if self
            .engine()
            .send(Action::Approval {
                request: pending.request,
                accepted,
            })
            .is_err()
        {
            self.terminal_update = self.unavailable_update();
            return Ok(expired(pending));
        }
        Ok(ChatUpdate::ApprovalResolved {
            approval_id: pending.public.approval_id,
            resolution: if accepted {
                ApprovalResolution::Approved
            } else {
                ApprovalResolution::Denied
            },
        })
    }

    /// Queue a prompt using the caller's fresh public turn ID. Publish these
    /// two updates before the updates received from the worker.
    pub fn send(&mut self, turn_id: String, text: String) -> Result<[ChatUpdate; 2], CommandError> {
        if !self.available {
            return Err(unavailable());
        }
        if self.turn.is_some() {
            return Err((ErrorCode::Conflict, "A turn is already running"));
        }
        if turn_id.is_empty()
            || turn_id.len() > 128
            || text.trim().is_empty()
            || text.len() > MESSAGE_LIMIT
        {
            return Err((
                ErrorCode::InvalidRequest,
                "A turn ID and message up to 8 KiB are required",
            ));
        }
        let options = match &self.provider {
            ChatProvider::Codex { model, effort } => TurnOptions {
                model: Some(model.clone()),
                effort: effort.clone(),
                service_tier: None,
            },
            ChatProvider::Claude => TurnOptions {
                model: Some(format!("{CLAUDE_MODEL_PREFIX}default")),
                effort: None,
                service_tier: None,
            },
        };
        self.engine()
            .send(Action::Send {
                workspace: self.workspace.clone(),
                prompt: Prompt {
                    text: text.clone(),
                    attachments: Vec::new(),
                },
                options,
            })
            .map_err(|_| unavailable())?;
        self.turn = Some(ActiveTurn {
            id: turn_id.clone(),
            acknowledged: false,
            stop_requested: false,
            replies: HashMap::new(),
            output_bytes: 0,
        });
        Ok([
            turn_update(turn_id.clone(), TurnStatus::Running, None),
            ChatUpdate::ItemUpserted {
                item: Item {
                    item_id: format!("{turn_id}/user"),
                    turn_id,
                    kind: ItemKind::User,
                    tool_call_id: None,
                    text,
                },
            },
        ])
    }

    /// Request an interrupt of the matching turn. If the provider has not yet
    /// acknowledged Send, apply the interrupt when its active turn exists.
    pub fn stop(&mut self, turn_id: &str) -> Result<(), CommandError> {
        let Some(turn) = self.turn.as_ref().filter(|turn| turn.id == turn_id) else {
            return Err((ErrorCode::Conflict, "The turn is no longer running"));
        };
        if turn.stop_requested {
            return Ok(());
        }
        if turn.acknowledged {
            self.engine()
                .send(Action::Interrupt)
                .map_err(|_| unavailable())?;
        }
        self.turn.as_mut().expect("matching turn").stop_requested = true;
        Ok(())
    }

    /// Poll available events without blocking the caller's worker.
    pub fn try_update(&mut self) -> Result<ChatUpdate, TryRecvError> {
        self.recv_timeout(Duration::ZERO)
            .map_err(|error| match error {
                RecvTimeoutError::Timeout => TryRecvError::Empty,
                RecvTimeoutError::Disconnected => TryRecvError::Disconnected,
            })
    }

    /// Wait for a public update without exceeding the caller's timeout. A zero
    /// timeout polls available events. Each call processes up to 64 engine events.
    pub fn recv_timeout(&mut self, timeout: Duration) -> Result<ChatUpdate, RecvTimeoutError> {
        if let Some(update) = self.terminal_update.take() {
            return Ok(update);
        }
        if self
            .approval
            .as_ref()
            .is_some_and(|pending| pending.expires <= Instant::now())
        {
            let pending = self.approval.take().expect("expired approval");
            if self
                .engine()
                .send(Action::Approval {
                    request: pending.request,
                    accepted: false,
                })
                .is_err()
            {
                self.terminal_update = self.unavailable_update();
            }
            return Ok(expired(pending));
        }
        let started = Instant::now();
        for _ in 0..64 {
            match self
                .engine()
                .events
                .recv_timeout(timeout.saturating_sub(started.elapsed()))
            {
                Ok(event) => {
                    if let Some(update) = self.handle(event) {
                        return Ok(update);
                    }
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return self
                        .unavailable_update()
                        .ok_or(RecvTimeoutError::Disconnected);
                }
                Err(error) => return Err(error),
            }
            if !timeout.is_zero() && started.elapsed() >= timeout {
                break;
            }
        }
        Err(RecvTimeoutError::Timeout)
    }

    fn engine(&self) -> &Engine {
        self.engine
            .as_ref()
            .expect("the chat owns its engine until drop")
    }

    fn handle(&mut self, event: Event) -> Option<ChatUpdate> {
        match event {
            Event::Attached(thread) if self.thread.is_none() && self.turn.is_some() => {
                self.thread = Some(thread);
            }
            Event::TurnAccepted { thread } if self.thread.as_ref() == Some(&thread) => {
                if let Some(turn) = &mut self.turn {
                    turn.acknowledged = true;
                    if turn.stop_requested && self.engine().send(Action::Interrupt).is_err() {
                        return self.unavailable_update();
                    }
                }
            }
            Event::Delta {
                thread,
                text,
                change: Update::Reply(Role::Assistant | Role::Claude, item, block, _),
            } if self.thread.as_ref() == Some(&thread) => {
                return self.turn.as_mut()?.reply(item, block, &text);
            }
            Event::TurnFinished { thread, status, .. } if self.thread.as_ref() == Some(&thread) => {
                let (status, message) = match status.as_str() {
                    "Ready" => (TurnStatus::Completed, None),
                    "Interrupted" => (TurnStatus::Stopped, None),
                    "Codex stopped" => return self.unavailable_update(),
                    _ => (
                        TurnStatus::Failed,
                        Some("The provider could not complete the turn"),
                    ),
                };
                return self.finish(status, message);
            }
            Event::Finished(_) | Event::TurnStartFailed { .. }
                if self.turn.as_ref().is_some_and(|turn| !turn.acknowledged) =>
            {
                return self.finish(
                    TurnStatus::Failed,
                    Some("The provider could not start the turn"),
                );
            }
            Event::CodexDown(_)
            | Event::Account {
                mode: "Signed out", ..
            } if matches!(self.provider, ChatProvider::Codex { .. }) => {
                return self.unavailable_update();
            }
            Event::Failure(_) => return self.unavailable_update(),
            Event::Approval {
                request,
                details,
                command,
                ..
            } => {
                // Present the complete request or decline it. A clipped
                // command or a stopping turn cannot receive an approval.
                if self.request_approval
                    && self.approval.is_none()
                    && command.as_ref().is_some_and(|command| {
                        !command.trim().is_empty()
                            && details.len() + command.len() <= APPROVAL_LIMIT
                            && command.chars().all(|ch| {
                                !matches!(ch, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
                                    && (!ch.is_control() || matches!(ch, '\n' | '\t'))
                            })
                    })
                    && let Some(turn) = self.turn.as_ref().filter(|turn| !turn.stop_requested)
                {
                    let approval = Approval {
                        approval_id: format!("{}/{request}", turn.id),
                        turn_id: turn.id.clone(),
                        summary: details,
                        command,
                    };
                    self.approval = Some(PendingApproval {
                        public: approval.clone(),
                        request,
                        expires: Instant::now() + APPROVAL_LIFETIME,
                    });
                    return Some(ChatUpdate::ApprovalRequested { approval });
                }
                return self.reject(Action::Approval {
                    request,
                    accepted: false,
                });
            }
            Event::Permissions { request, .. } => {
                return self.reject(Action::PermissionDecision {
                    request,
                    filesystem: false,
                    network: false,
                    scope: None,
                });
            }
            Event::Questions { request, .. } => {
                return self.reject(Action::AnswerQuestions {
                    request,
                    answers: Vec::new(),
                });
            }
            _ => {}
        }
        None
    }

    fn reject(&mut self, action: Action) -> Option<ChatUpdate> {
        if self.engine().send(action).is_err() {
            return self.unavailable_update();
        }
        None
    }

    fn unavailable_update(&mut self) -> Option<ChatUpdate> {
        self.available = false;
        self.finish(TurnStatus::Failed, Some("The chat engine is unavailable"))
    }

    fn finish(&mut self, status: TurnStatus, message: Option<&str>) -> Option<ChatUpdate> {
        let terminal = turn_update(self.turn.take()?.id, status, message);
        if let Some(pending) = self.approval.take() {
            self.terminal_update = Some(terminal);
            return Some(expired(pending));
        }
        Some(terminal)
    }
}

fn expired(pending: PendingApproval) -> ChatUpdate {
    ChatUpdate::ApprovalResolved {
        approval_id: pending.public.approval_id,
        resolution: ApprovalResolution::Expired,
    }
}

impl Drop for EngineChat {
    fn drop(&mut self) {
        if let Some(engine) = self.engine.take() {
            engine.stop();
        }
    }
}

impl ActiveTurn {
    fn reply(&mut self, source: String, block: u64, text: &str) -> Option<ChatUpdate> {
        let mut end = text
            .len()
            .min(MESSAGE_LIMIT)
            .min(TURN_OUTPUT_LIMIT - self.output_bytes);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        if end == 0 {
            return None;
        }
        let key = (source, block);
        let append = text[..end].to_owned();
        if let Some(item_id) = self.replies.get(&key) {
            self.output_bytes += end;
            return Some(ChatUpdate::TextDelta {
                item_id: item_id.clone(),
                append,
            });
        }
        if self.replies.len() >= REPLY_LIMIT {
            return None;
        }
        let item_id = format!("{}/assistant/{}", self.id, self.replies.len() + 1);
        self.replies.insert(key, item_id.clone());
        self.output_bytes += end;
        Some(ChatUpdate::ItemUpserted {
            item: Item {
                item_id,
                turn_id: self.id.clone(),
                kind: ItemKind::Assistant,
                tool_call_id: None,
                text: append,
            },
        })
    }
}

fn turn_update(turn_id: String, status: TurnStatus, message: Option<&str>) -> ChatUpdate {
    ChatUpdate::TurnChanged {
        turn: Turn {
            turn_id,
            status,
            message: message.map(str::to_owned),
        },
    }
}

fn unavailable() -> CommandError {
    (ErrorCode::Unavailable, "The chat engine is unavailable")
}
