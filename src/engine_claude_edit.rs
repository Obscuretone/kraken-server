//! Local metadata for a Claude edit draft before its first explicit send.

use super::*;
use crate::engine::reply_store::ReplyStore;
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};

#[derive(Clone, Deserialize, Serialize)]
pub(in crate::engine) struct EditDraft {
    pub(super) source: String,
    pub(super) selected: String,
    pub(super) parent: Option<String>,
    pub(in crate::engine) workspace: PathBuf,
}

impl EditDraft {
    pub(super) fn source_file(&self, projects: &Path) -> PathBuf {
        claude_store::session_file(projects, &self.workspace, &self.source)
    }

    pub(super) fn point(&self, projects: &Path) -> io::Result<claude_store::EditPoint> {
        let file = self.source_file(projects);
        claude_store::edit_point(&file, &self.selected)?
            .filter(|point| point.parent == self.parent)
            .filter(|_| claude_store::session_workspace(&file).as_deref() == Some(self.workspace.as_path()))
            .ok_or_else(|| io::Error::other("The selected Claude message is no longer available."))
    }
}

impl ReplyStore {
    fn edit_root(&self) -> Option<PathBuf> {
        self.0.as_ref().map(|root| root.join("claude-edit-drafts"))
    }

    fn edit_path(&self, session: &str) -> Option<PathBuf> {
        if !claude_store::is_uuid(session) {
            return None;
        }
        Some(self.edit_root()?.join(format!("{session}.json")))
    }

    pub(in crate::engine) fn claude_edit(&self, session: &str) -> io::Result<Option<EditDraft>> {
        let Some(path) = self.edit_path(session) else { return Ok(None) };
        let file = match OpenOptions::new().read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        if !file.metadata()?.is_file() {
            return Err(io::Error::other("The Claude edit draft is unreadable."));
        }
        let draft: EditDraft = serde_json::from_reader(file.take(16 * 1024))?;
        if !claude_store::is_uuid(&draft.source) || !claude_store::is_uuid(&draft.selected)
            || draft.parent.as_deref().is_some_and(|id| !claude_store::is_uuid(id))
            || !draft.workspace.is_absolute() || draft.source == session
        {
            return Err(io::Error::other("The Claude edit draft is invalid."));
        }
        Ok(Some(draft))
    }

    pub(super) fn write_claude_edit(&self, session: &str, draft: &EditDraft) -> io::Result<()> {
        let path = self.edit_path(session).ok_or_else(|| io::Error::other("Draft storage is unavailable."))?;
        fs::DirBuilder::new().mode(0o700).recursive(true).create(path.parent().expect("draft directory"))?;
        crate::projects::write_private(&path, &serde_json::to_vec(draft)?)
    }

    pub(super) fn finish_claude_edit(&self, session: &str) {
        if let Some(path) = self.edit_path(session) {
            let _ = fs::remove_file(path);
        }
    }

    pub(super) fn claim_claude_edit(&self, session: &str) -> io::Result<File> {
        let path = self.edit_path(session).ok_or(io::ErrorKind::NotFound)?;
        let file = OpenOptions::new().read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(&path)?;
        let open = file.metadata()?;
        if !open.is_file() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        // Keep the draft claimed while its first provider process is running.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let current = path.symlink_metadata()?;
        if (open.dev(), open.ino()) != (current.dev(), current.ino()) {
            return Err(io::ErrorKind::NotFound.into());
        }
        Ok(file)
    }

    pub(super) fn claude_edits(&self, projects: &Path, workspace: &Path) -> Vec<claude_store::SessionRow> {
        let entries = self.edit_root().and_then(|dir| fs::read_dir(dir).ok());
        entries.into_iter().flatten().flatten().filter_map(|entry| {
            let path = entry.path();
            let id = path.file_stem()?.to_str()?;
            let draft = self.claude_edit(id).ok()??;
            if draft.workspace != workspace || claude_store::session_file(projects, workspace, id).is_file() {
                return None;
            }
            let updated = entry.metadata().ok()?.modified().ok()?
                .duration_since(std::time::UNIX_EPOCH).ok()?.as_secs().try_into().ok()?;
            Some(claude_store::SessionRow { session: id.to_owned(), title: "Edited Message".into(), updated })
        }).collect()
    }
}

impl Session<'_> {
    pub(super) fn prepare_claude_edit(&mut self, mutation: ThreadMutation) -> io::Result<()> {
        let ThreadChange::ForkBefore(selected) = &mutation.change else { unreachable!() };
        if !claude_store::is_uuid(selected) {
            return self.refuse_thread_change(mutation, NativeSendError::InvalidInput,
                "This saved Claude message cannot be edited.".into());
        }
        if mutation.owner.is_none() && self.thread.as_deref() != Some(&mutation.id) {
            return self.refuse_thread_change(mutation, NativeSendError::WrongWorkspace,
                "Open the saved Claude chat before editing a message.".into());
        }
        let Some(projects) = self.claude.setup.as_ref().and_then(ClaudeSetup::projects) else {
            return self.refuse_thread_change(mutation, NativeSendError::Unavailable,
                "Install Claude Code to edit messages in a separate chat.".into());
        };
        if self.claude_edit_source_busy(&mutation.id) {
            return self.refuse_thread_change(mutation, NativeSendError::Busy,
                "Finish the active or queued work before editing this chat.".into());
        }
        let source = claude_store::session_id(&mutation.id).expect("Claude chat").to_owned();
        let workspace = mutation.workspace.clone();
        let file = claude_store::session_file(&projects, &workspace, &source);
        let selected = selected.clone();
        let organization = self.claude.organization.clone();
        let inbox = self.inbox.clone();
        thread::Builder::new().name("kraken-claude-edit".into()).spawn(move || {
            let result = (|| {
                if !native_workspace_matches(&workspace, &workspace)
                    || claude_store::session_workspace(&file).as_deref() != Some(workspace.as_path())
                {
                    return Err(NativeSendError::WrongWorkspace);
                }
                let flags = organization.workspace(&workspace).map_err(|_| NativeSendError::Unavailable)?;
                if flags.get(&source).is_some_and(|flags| flags.archived) {
                    return Err(NativeSendError::Unavailable);
                }
                let point = claude_store::edit_point(&file, &selected)
                    .map_err(|_| NativeSendError::Unavailable)?.ok_or(NativeSendError::InvalidInput)?;
                Ok(EditDraft { source, selected, parent: point.parent, workspace })
            })();
            let _ = inbox.send(Input::ClaudeEditPrepared { mutation, result });
        })?;
        Ok(())
    }

    fn claude_edit_source_busy(&self, thread: &str) -> bool {
        self.claude.chats.get(thread).is_some_and(|chat| chat.busy() || !chat.queue.is_empty())
    }

    pub(in crate::engine) fn claude_edit_prepared(&mut self, mutation: ThreadMutation, result: Result<EditDraft, NativeSendError>) -> io::Result<()> {
        let draft = match result {
            Ok(draft) => draft,
            Err(error) => return self.refuse_thread_change(mutation, error,
                "This saved Claude message is no longer available to edit.".into()),
        };
        if self.claude_edit_source_busy(&mutation.id) {
            return self.refuse_thread_change(mutation, NativeSendError::Busy,
                "Finish the active or queued work before editing this chat.".into());
        }
        if mutation.owner.is_none() && self.thread.as_deref() != Some(&mutation.id) {
            return self.refuse_thread_change(mutation, NativeSendError::InvalidInput,
                "The selected Claude chat changed before its draft was ready.".into());
        }
        let session = claude_store::new_session_id()?;
        if self.replies.write_claude_edit(&session, &draft).is_err() {
            return self.refuse_thread_change(mutation, NativeSendError::Unavailable,
                "Couldn't save the new Claude edit draft.".into());
        }
        self.finish_thread_change(mutation, Some(claude_store::thread_id(&session)))
    }
}
