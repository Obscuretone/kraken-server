use super::*;
use crate::engine::engine_history::{Cursor, ReadHistory};
use crate::engine::reply_store::ReplyStore;
use crate::engine::history_archive::Archive;
use crate::transcript::Transcript;
use std::collections::HashSet;

pub(super) fn checkpoint(store: &ArchiveStore, thread: &str, file: &Path) -> io::Result<()> {
    let Some(mut checkpoint) = store.begin(thread)? else {
        return Ok(());
    };
    let previous = store.read(thread)?;
    let mut before = None;
    let mut written = HashSet::new();
    loop {
        let (turns, next) = claude_store::history_turn_page(file, before)?;
        let mut joined = false;
        for turn in turns {
            let id = turn["id"].as_str().expect("Claude history turn ID");
            if previous.as_ref().is_some_and(|saved| saved.contains(id)) {
                joined = true;
                break;
            }
            if written.insert(id.to_owned()) {
                checkpoint.push(id, &turn)?;
            }
        }
        if joined || next.is_none() {
            return checkpoint.finish();
        }
        before = next;
    }
}

pub(in crate::engine) enum ClaudeHistoryRead {
    Resume {
        projects: PathBuf,
        session: String,
        workspace: Option<PathBuf>,
        organization: Organization,
    },
    Earlier {
        file: PathBuf,
        cursor: String,
    },
    Continuation {
        projects: PathBuf,
        session: String,
        workspace: PathBuf,
        cursor: Option<String>,
    },
    Edit {
        projects: PathBuf,
        session: String,
        draft: EditDraft,
        cursor: Option<String>,
    },
}

impl ClaudeHistoryRead {
    pub(in crate::engine) fn read(
        self, thread: &str, store: &ArchiveStore, replies: &ReplyStore,
    ) -> io::Result<ReadHistory> {
        match self {
            Self::Resume { projects, session, workspace, organization } => {
                let live = workspace.is_some();
                let (file, workspace) = match workspace {
                    Some(workspace) => (
                        claude_store::session_file(&projects, &workspace, &session),
                        workspace,
                    ),
                    None => claude_store::find(&projects, &session)
                        .ok_or_else(|| io::Error::other("This Claude chat is no longer on this Mac."))?,
                };
                let flags = organization.workspace(&workspace)
                    .map_err(|error| io::Error::other(format!("Couldn't open the Claude chat: {error}")))?;
                if flags.get(&session).is_some_and(|flags| flags.archived) {
                    return Err(io::Error::other("Restore the archived Claude chat to open it."));
                }
                let (page, next) = match read_claude_history(store, replies, thread, &file, None) {
                    Ok(history) => history,
                    Err(error) if live && error.kind() == io::ErrorKind::NotFound => Default::default(),
                    Err(error) => return Err(io::Error::other(format!("Couldn't open the Claude history: {error}"))),
                };
                Ok(ReadHistory::OpenClaude { session, workspace, page, next, edit: None })
            }
            Self::Earlier { file, cursor } => {
                let (page, next) = read_claude_history(store, replies, thread, &file, Some(&cursor))
                    .map_err(|error| io::Error::other(format!("Couldn't open earlier Claude history: {error}")))?;
                Ok(ReadHistory::Page(page, next))
            }
            Self::Edit { projects, session, draft, cursor } => {
                let point = draft.point(&projects)?;
                let (page, next) = if point.parent.is_some() {
                    let before = cursor.as_deref().map(parse_offset).transpose()?.unwrap_or(point.offset);
                    if before > point.offset {
                        return Err(invalid_cursor());
                    }
                    let source = claude_store::thread_id(&draft.source);
                    let (mut page, next) = claude_store::history_page(&draft.source_file(&projects), Some(before),
                        |id| replies.read(&source, None, id))?;
                    page.clear_saved_prompts();
                    (page, next.map(|offset| offset.to_string()))
                } else {
                    (Transcript::default(), None)
                };
                if cursor.is_some() {
                    Ok(ReadHistory::Page(page, next))
                } else {
                    Ok(ReadHistory::OpenClaude { session, workspace: draft.workspace.clone(), page, next, edit: Some(draft) })
                }
            }
            Self::Continuation { projects, session, workspace, cursor } => {
                let unavailable = || io::Error::other("Earlier provider history is unavailable.");
                let file = if let Some((file, _)) = claude_store::find(&projects, &session)
                    .filter(|(_, folder)| native_workspace_matches(folder, &workspace))
                {
                    file
                } else {
                    let selected = claude_store::session_file(&projects, &workspace, &session);
                    if !claude_store::session_has_workspace(&selected, &session, &workspace) {
                        return Err(unavailable());
                    }
                    selected
                };
                let (page, next) = read_claude_history(store, replies, thread, &file, cursor.as_deref())
                    .map_err(|_| unavailable())?;
                Ok(ReadHistory::Page(page, next))
            }
        }
    }
}

fn read_claude_history(
    store: &ArchiveStore,
    replies: &ReplyStore,
    thread: &str,
    file: &Path,
    cursor: Option<&str>,
) -> io::Result<(Transcript, Option<String>)> {
    let observed = |id: &str| replies.read(thread, None, id);
    let task_notices = replies.claude_task_notices(thread);
    let latest = cursor.is_none();
    if store.0.is_none() {
        let before = cursor.map(parse_offset).transpose()?;
        let (page, next) = if task_notices.is_empty() {
            claude_store::history_page(file, before, observed)?
        } else {
            let (turns, next) = claude_store::history_turn_page(file, before)?;
            let page = claude_store::history_from_turns(turns, observed, &task_notices, latest);
            (page, next)
        };
        return Ok((page, next.map(|offset| offset.to_string())));
    }
    let mut archive = store.read(thread)
        .ok()
        .flatten()
        .filter(|archive| !archive.is_empty());
    let before = match cursor.and_then(Cursor::decode) {
        Some(Cursor::Checkpoint { after }) => {
            let archive = archive.ok_or_else(invalid_cursor)?;
            return checkpoint_page(archive, after.as_deref(), observed, &task_notices, latest);
        }
        Some(Cursor::Provider { next, after }) => {
            if archive.as_ref().is_some_and(|saved| saved.contains(&after)) {
                return checkpoint_page(archive.take().unwrap(), Some(&after), observed, &task_notices, latest);
            }
            Some(parse_offset(&next)?)
        }
        None => cursor.map(parse_offset).transpose()?,
    };
    let (mut turns, next) = match claude_store::history_turn_page(file, before) {
        Ok(page) => page,
        Err(error) if before.is_none() && archive.is_some() => {
            if error.kind() == io::ErrorKind::NotFound {
                return checkpoint_page(archive.take().unwrap(), None, observed, &task_notices, latest);
            }
            return Err(error);
        }
        Err(error) => return Err(error),
    };
    if let Some(mut saved) = archive {
        let overlap = turns
            .iter()
            .position(|turn| turn["id"].as_str().is_some_and(|id| saved.contains(id)));
        if overlap.is_some() || next.is_none() {
            turns.truncate(overlap.unwrap_or(turns.len()));
            let remaining = claude_store::HISTORY_TURNS.saturating_sub(turns.len());
            let cursor = if remaining == 0 {
                Some(Cursor::Checkpoint { after: None }.encode())
            } else {
                let (more, after) = saved.page(None, remaining)?;
                turns.extend(more);
                after.map(|after| Cursor::Checkpoint { after: Some(after) }.encode())
            };
            let page = claude_store::history_from_turns(turns, observed, &task_notices, latest);
            return Ok((page, cursor));
        }
    }
    let cursor = next.map(|next| {
        let next = next.to_string();
        if let Some(after) = turns.last().and_then(|turn| turn["id"].as_str()) {
            Cursor::Provider {
                next,
                after: after.to_owned(),
            }
            .encode()
        } else {
            next
        }
    });
    Ok((claude_store::history_from_turns(turns, observed, &task_notices, latest), cursor))
}

fn checkpoint_page(
    mut archive: Archive,
    after: Option<&str>,
    observed: impl Fn(&str) -> Attribution,
    task_notices: &[claude_store::TaskNotice],
    latest: bool,
) -> io::Result<(Transcript, Option<String>)> {
    let (turns, next) = archive.page(after, claude_store::HISTORY_TURNS)?;
    let next = next.map(|after| Cursor::Checkpoint { after: Some(after) }.encode());
    Ok((claude_store::history_from_turns(turns, observed, task_notices, latest), next))
}

fn parse_offset(value: &str) -> io::Result<u64> {
    value.parse().map_err(|_| invalid_cursor())
}

fn invalid_cursor() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "Reopen the Claude chat to refresh its history.",
    )
}
