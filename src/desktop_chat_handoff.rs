//! Coordinate one reviewed move between trusted workspace owners.

use super::chat_import::{SourceBinding, export_chat, stage_chat_from};
use super::workspace_transfer::Owner;
use super::{Operation, Reply, call, call_from};
use crate::chat_control;
use crate::codex_handoff_store::{ReleaseProof, Transfer};
use serde::{Deserialize, Serialize};
use std::io;
use std::path::{Path, PathBuf};

/// The requesting Mac's draft is delivered only over the Mac-local bridge.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct OpenChat {
    pub stage: String,
    pub thread: String,
    pub title: String,
    pub text: String,
    pub attachments: Vec<PathBuf>,
}

impl OpenChat {
    pub(crate) fn valid(&self) -> bool {
        crate::claude_store::is_uuid(&self.stage)
            && (crate::claude_store::is_uuid(&self.thread) || crate::claude_store::is_thread(&self.thread))
            && self.title.len() <= 1024
            && self.text.len() <= crate::engine::INPUT_LIMIT
            && self.attachments.len() <= crate::engine::ATTACHMENT_LIMIT
            && self.attachments.iter().all(|path| path.is_absolute())
    }
}

pub struct StagedChat {
    pub transfer: Transfer,
    pub checkpoints: usize,
    pub images: usize,
    pub bytes: u64,
}

pub struct Controller<'a> {
    pub key: &'a chat_control::Key,
    pub name: &'a str,
}

impl Controller<'_> {
    pub fn control(&self, owner: &Owner<'_>, thread: &str, change: chat_control::Change) -> io::Result<chat_control::Status> {
        let reply = call_from(owner.socket, self.key, Operation::ChatControl {
            engine: owner.engine.into(), workspace: owner.workspace.into(),
            thread: thread.into(), name: self.name.into(), change,
        })?;
        match reply {
            Reply::ChatControl { status } => Ok(status),
            reply => Err(failure(reply)),
        }
    }
}

pub fn epoch(socket: &Path, workspace: &Path) -> io::Result<String> {
    let operation = Operation::OwnerHello {
        workspace: workspace.to_owned(),
    };
    match call(socket, operation)? {
        Reply::Hello { engine } => Ok(engine),
        reply => Err(failure(reply)),
    }
}

pub fn prepare(
    source: &Owner<'_>,
    destination: &Owner<'_>,
    thread: &str,
    destination_owner: &str,
) -> io::Result<StagedChat> {
    prepare_move(source, destination, thread, destination_owner, None, None)
}

pub fn prepare_move(
    source: &Owner<'_>, destination: &Owner<'_>, thread: &str, destination_owner: &str,
    actor: Option<&Controller<'_>>, next_controller: Option<&str>,
) -> io::Result<StagedChat> {
    let check = Operation::CheckCodexChatSource {
        engine: source.engine.to_owned(),
        workspace: source.workspace.to_owned(),
        thread: thread.to_owned(),
    };
    match call(source.socket, check)? {
        Reply::Accepted => (),
        reply => return Err(failure(reply)),
    }
    let claude = crate::claude_store::is_thread(thread);
    let operation = if claude {
        Operation::ClaudeChatReleaseKey { engine: source.engine.into(), workspace: source.workspace.into() }
    } else {
        Operation::CodexChatReleaseKey { engine: source.engine.into(), workspace: source.workspace.into() }
    };
    let key = match call(source.socket, operation)? {
        Reply::CodexChatReleaseKey { key } => key,
        reply => return Err(failure(reply)),
    };
    let snapshot = export_chat(
        source.socket,
        source.engine.to_owned(),
        source.workspace.to_owned(),
        thread.to_owned(),
    )?;
    let manifest = snapshot.manifest.clone();
    if manifest.thread != thread || manifest.source != source.workspace {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "The export does not match the selected chat and workspace.",
        ));
    }
    let claude_destination_key = if claude {
        if manifest.provider != "anthropic" {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "The archive is not a Claude session."));
        }
        Some(claude_key(destination)?)
    } else {
        check_provider(destination, &manifest.provider)?;
        None
    };
    let control = match actor {
        Some(actor) => {
            let mut status = actor.control(source, thread, chat_control::Change::Read)?;
            if !status.shared && status.assignment.is_none() {
                status = actor.control(source, thread, chat_control::Change::Assign {
                    expected: None, to: status.here.id.clone(),
                })?;
            }
            match status.assignment.filter(|value| status.shared || value.frontend.id == status.here.id) {
                Some(before) => {
                    let after = match next_controller.filter(|id| *id != before.frontend.id) {
                        None => before.clone(),
                        Some(id) => chat_control::Assignment {
                            frontend: status.available.into_iter().find(|device| device.id == id)
                                .ok_or_else(|| io::Error::other("Open this chat on the destination frontend first."))?,
                            revision: crate::claude_store::new_session_id()?,
                        },
                    };
                    Some(chat_control::Handoff { before, after })
                }
                None if status.shared && next_controller.is_none() => None,
                None => return Err(failure(Reply::ChatControlDenied)),
            }
        }
        None if next_controller.is_none() => None,
        None => return Err(failure(Reply::ChatControlDenied)),
    };
    let destination_key = if claude {
        claude_destination_key
    } else if return_key(source)?.is_some() {
        return_key(destination)?
    } else {
        None
    };
    let manifest_sha256 = manifest.digest()?;
    let binding = SourceBinding {
        key,
        epoch: source.engine.to_owned(),
        destination_owner: destination_owner.to_owned(),
        destination_key,
        control: control.clone(),
    };
    let staged = stage_chat_from(
        destination.socket,
        destination.engine.to_owned(),
        destination.workspace.to_owned(),
        manifest.clone(),
        Some(binding),
        snapshot,
    )?;
    let id = match staged {
        Reply::ChatStaged { id } if crate::claude_store::is_uuid(&id) => id,
        reply => return Err(failure(reply)),
    };
    Ok(StagedChat {
        transfer: Transfer {
            thread: manifest.thread,
            id,
            provider: manifest.provider,
            source_workspace: manifest.source,
            source_epoch: source.engine.to_owned(),
            destination_owner: destination_owner.to_owned(),
            destination_workspace: destination.workspace.to_owned(),
            destination_epoch: destination.engine.to_owned(),
            manifest_sha256,
            destination_key,
            control,
        },
        checkpoints: manifest.checkpoints.len(),
        images: manifest.images.len(),
        bytes: manifest.rollout.bytes
            + manifest
                .checkpoints
                .iter()
                .map(|part| part.bytes)
                .sum::<u64>()
            + manifest
                .images
                .iter()
                .map(|image| image.part.bytes)
                .sum::<u64>(),
    })
}

fn return_key(owner: &Owner<'_>) -> io::Result<Option<[u8; 32]>> {
    match call(owner.socket, Operation::CodexChatReturnKey {
        engine: owner.engine.into(), workspace: owner.workspace.into(),
    }) {
        Ok(Reply::CodexChatReleaseKey { key }) => Ok(Some(key)),
        Ok(Reply::InvalidRequest) => Ok(None),
        Err(error) if matches!(error.kind(), io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof) => {
            // A legacy paired gateway closes a command whose operation it cannot decode.
            match call(owner.socket, Operation::CodexChatReleaseKey {
                engine: owner.engine.into(), workspace: owner.workspace.into(),
            })? {
                Reply::CodexChatReleaseKey { .. } => Ok(None),
                reply => Err(failure(reply)),
            }
        }
        Ok(reply) => Err(failure(reply)),
        Err(error) => Err(error),
    }
}

fn claude_key(owner: &Owner<'_>) -> io::Result<[u8; 32]> {
    match call(owner.socket, Operation::ClaudeChatReleaseKey {
        engine: owner.engine.into(), workspace: owner.workspace.into(),
    })? {
        Reply::CodexChatReleaseKey { key } => Ok(key),
        reply => Err(failure(reply)),
    }
}

pub fn cancel(destination: &Owner<'_>, staged: StagedChat) -> io::Result<()> {
    let operation = Operation::DiscardCodexChatStage {
        engine: destination.engine.to_owned(),
        workspace: destination.workspace.to_owned(),
        stage: staged.transfer.id,
    };
    match call(destination.socket, operation)? {
        Reply::Accepted => Ok(()),
        reply => Err(failure(reply)),
    }
}

/// A signed release must keep its reviewed snapshot. Before release, a changed
/// source needs a fresh review even if the destination still has the old stage.
pub fn move_needs_review(source: &Owner<'_>, transfer: &Transfer) -> io::Result<bool> {
    if proof(source, transfer)?.is_some() {
        return Ok(false);
    }
    if source.engine != transfer.source_epoch {
        return Ok(true);
    }
    let snapshot = export_chat(
        source.socket,
        source.engine.to_owned(),
        source.workspace.to_owned(),
        transfer.thread.clone(),
    )?;
    Ok(snapshot.manifest.digest()? != transfer.manifest_sha256)
}

/// Look for a durable receipt first. A missing receipt on a new source
/// epoch cannot authorize a fresh release of a previously reviewed snapshot.
pub fn finish(source: &Owner<'_>, destination: &Owner<'_>, transfer: &Transfer) -> io::Result<()> {
    finish_move(source, destination, transfer, None)
}

pub fn finish_move(source: &Owner<'_>, destination: &Owner<'_>, transfer: &Transfer, actor: Option<&chat_control::Key>) -> io::Result<()> {
    if source.workspace != transfer.source_workspace
        || destination.workspace != transfer.destination_workspace
    {
        return Err(failure(Reply::WrongWorkspace));
    }
    if crate::claude_store::is_thread(&transfer.thread) {
        if transfer.destination_key != Some(claude_key(destination)?) {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "The destination Claude profile changed."));
        }
    } else {
        check_provider(destination, &transfer.provider)?;
    }
    let confirm = Operation::ConfirmCodexChatStage {
        engine: destination.engine.to_owned(),
        workspace: destination.workspace.to_owned(),
        stage: transfer.id.clone(),
    };
    match call(destination.socket, confirm)? {
        Reply::Accepted => (),
        reply => return Err(failure(reply)),
    }
    let receipt = match proof(source, transfer)? {
        Some(proof) => proof,
        None if source.engine == transfer.source_epoch => {
            let operation = Operation::CommitCodexChatRelease {
                engine: source.engine.to_owned(),
                workspace: source.workspace.to_owned(),
                transfer: transfer.clone(),
            };
            let result = if let Some(key) = actor {
                call_from(source.socket, key, operation)
            } else {
                call(source.socket, operation)
            };
            let error = match result {
                Ok(Reply::CodexChatReleased { receipt }) if receipt.transfer == *transfer => {
                    io::Error::other(
                        "The source released the chat, but its signed receipt could not be read. Finish Take Over to retry.",
                    )
                }
                Ok(reply) => failure(reply),
                Err(error) => error,
            };
            proof(source, transfer)?.ok_or(error)?
        }
        None => return Err(failure(Reply::EngineChanged)),
    };
    let operation = Operation::PublishCodexChat {
        engine: destination.engine.to_owned(),
        workspace: destination.workspace.to_owned(),
        stage: transfer.id.clone(),
        proof: receipt,
    };
    match call(destination.socket, operation)? {
        Reply::ChatPublished { thread } if thread == transfer.thread => Ok(()),
        reply => Err(failure(reply)),
    }
}

pub fn open_local(destination: &Owner<'_>, chat: OpenChat) -> io::Result<()> {
    let operation = Operation::OpenTransferredCodexChat {
        engine: destination.engine.to_owned(),
        workspace: destination.workspace.to_owned(),
        chat,
    };
    match call(destination.socket, operation)? {
        Reply::Accepted => Ok(()),
        reply => Err(failure(reply)),
    }
}

fn check_provider(destination: &Owner<'_>, expected: &str) -> io::Result<()> {
    let operation = Operation::CodexChatDestinationProvider {
        engine: destination.engine.to_owned(),
        workspace: destination.workspace.to_owned(),
    };
    let reply = call(destination.socket, operation).map_err(|error| {
        io::Error::new(error.kind(), "The destination did not respond. Check its connection and try again.")
    })?;
    match reply {
        Reply::CodexChatDestinationProvider { provider } if provider == expected => Ok(()),
        Reply::CodexChatDestinationProvider { provider } => Err(io::Error::other(format!(
            "The destination uses Codex provider {provider}. This chat requires {expected}."
        ))),
        reply => Err(failure(reply)),
    }
}

fn proof(source: &Owner<'_>, transfer: &Transfer) -> io::Result<Option<ReleaseProof>> {
    let operation = Operation::CodexChatReleaseProof {
        engine: source.engine.to_owned(),
        workspace: source.workspace.to_owned(),
        transfer: transfer.clone(),
    };
    match call(source.socket, operation)? {
        Reply::CodexChatReleaseProof { proof } if proof.receipt.transfer == *transfer => {
            Ok(Some(proof))
        }
        Reply::UnknownRequest => Ok(None),
        reply => Err(failure(reply)),
    }
}

fn failure(reply: Reply) -> io::Error {
    match reply {
        Reply::Busy => io::Error::new(
            io::ErrorKind::WouldBlock,
            "The owner still has running or queued work. Try again when it is idle.",
        ),
        Reply::InspectionOnly | Reply::InspectionOwner { .. } => io::Error::new(
            io::ErrorKind::PermissionDenied,
            "An inspection-only workspace cannot release a chat.",
        ),
        Reply::ChatControlDenied => io::Error::new(io::ErrorKind::PermissionDenied, "Update Kraken on the device running this chat, then retry."),
        Reply::EngineChanged => io::Error::other(
            "The workspace owner restarted. Check it before continuing the handoff.",
        ),
        Reply::WrongWorkspace => {
            io::Error::other("The owner does not serve the selected workspace.")
        }
        Reply::TransferFailed { message } => io::Error::other(message),
        _ => io::Error::other("The workspace owner could not complete the chat handoff."),
    }
}
