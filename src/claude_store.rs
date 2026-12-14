//! Read-only access to the session files Claude Code keeps under
//! `~/.claude/projects`. Kraken never writes to them.

use crate::transcript::{Attribution, Role, SavedPrompt, Transcript};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

/// Kraken thread IDs for Claude chats are this prefix plus the session UUID.
pub const PREFIX: &str = "claude-";
const LIST_FILES: usize = 40;
const TAIL_BYTES: u64 = 64 * 1024;
pub(crate) const HISTORY_TURNS: usize = 4;
const HISTORY_READ_BLOCK: usize = 32 * 1024;
const PROJECT_DIRS: usize = 512;
const WRAPPERS: [&str; 7] = [
    "<system-reminder>",
    "<command-",
    "<local-command-",
    "<bash-",
    "<user-prompt-submit-hook>",
    "Caveat: The messages below",
    crate::handoff::PROVIDER_CONTEXT_START,
];

pub struct SessionRow {
    pub session: String,
    pub title: String,
    pub updated: i64,
}

pub fn thread_id(session: &str) -> String {
    format!("{PREFIX}{session}")
}

pub fn is_thread(thread: &str) -> bool {
    session_id(thread).is_some()
}

pub fn session_id(thread: &str) -> Option<&str> {
    thread.strip_prefix(PREFIX).filter(|id| is_uuid(id))
}

pub fn is_uuid(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}

pub fn new_session_id() -> io::Result<String> {
    let mut bytes = [0_u8; 16];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    ))
}

/// The folder Claude Code uses for session files, honouring `CLAUDE_CONFIG_DIR`.
pub fn default_projects() -> Option<PathBuf> {
    env::var_os("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".claude")))
        .map(|config| config.join("projects"))
}

/// Claude Code names each project folder after its path with every
/// character other than an ASCII letter or digit replaced by `-`.
pub fn project_dir(projects: &Path, workspace: &Path) -> PathBuf {
    let name: String = workspace
        .to_string_lossy()
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '-' })
        .collect();
    projects.join(name)
}

pub fn session_file(projects: &Path, workspace: &Path, session: &str) -> PathBuf {
    project_dir(projects, workspace).join(format!("{session}.jsonl"))
}

/// Recent sessions for a workspace, newest first, filtered by title.
pub fn list(projects: &Path, workspace: &Path, search: &str, limit: usize) -> Vec<SessionRow> {
    list_filtered(projects, workspace, search, limit, |_| true)
}

pub(crate) fn list_filtered(
    projects: &Path,
    workspace: &Path,
    search: &str,
    limit: usize,
    include: impl Fn(&str) -> bool,
) -> Vec<SessionRow> {
    let Ok(entries) = fs::read_dir(project_dir(projects, workspace)) else {
        return Vec::new();
    };
    let mut files: Vec<(i64, String, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            let session = path.file_stem()?.to_str()?.to_owned();
            if path.extension()? != "jsonl" || !is_uuid(&session) || !include(&session) {
                return None;
            }
            let metadata = entry.metadata().ok().filter(fs::Metadata::is_file)?;
            let updated = metadata
                .modified()
                .ok()?
                .duration_since(UNIX_EPOCH)
                .ok()?
                .as_secs();
            Some((i64::try_from(updated).ok()?, session, path))
        })
        .collect();
    files.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let needle = search.trim().to_lowercase();
    files
        .into_iter()
        .take(LIST_FILES)
        .filter_map(|(updated, session, path)| {
            // The encoded project directory can be shared by distinct paths.
            if session_workspace(&path).as_deref() != Some(workspace)
                && !session_has_workspace(&path, &session, workspace)
            {
                return None;
            }
            let title = title(&path)?;
            (needle.is_empty() || title.to_lowercase().contains(&needle)).then_some(SessionRow {
                session,
                title,
                updated,
            })
        })
        .take(limit)
        .collect()
}

/// Finds a session in any project and returns its file and working folder.
pub fn find(projects: &Path, session: &str) -> Option<(PathBuf, PathBuf)> {
    if !is_uuid(session) {
        return None;
    }
    let name = format!("{session}.jsonl");
    fs::read_dir(projects)
        .ok()?
        .flatten()
        .take(PROJECT_DIRS)
        .map(|entry| entry.path().join(&name))
        .find(|file| file.is_file())
        .and_then(|file| {
            let cwd = session_workspace(&file)?;
            Some((file, cwd))
        })
}

pub(crate) fn session_workspace(file: &Path) -> Option<PathBuf> {
    session_entries(file)?.find_map(|line| line["cwd"].as_str().map(PathBuf::from))
}

pub(crate) fn session_has_workspace(file: &Path, session: &str, workspace: &Path) -> bool {
    let Ok(workspace) = workspace.canonicalize() else { return false };
    let Ok(file) = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(file) else {
        return false;
    };
    if !file.metadata().is_ok_and(|metadata| metadata.is_file()
        && metadata.uid() == unsafe { libc::geteuid() } && metadata.mode() & 0o022 == 0) { return false; }
    BufReader::new(file).split(b'\n').map_while(Result::ok).any(|line| {
        let Ok(row) = serde_json::from_slice::<Value>(&line) else { return false };
        matches!(row["type"].as_str(), Some("user" | "assistant"))
            && row["sessionId"].as_str() == Some(session)
            && row["cwd"].as_str().map(Path::new).is_some_and(|cwd| {
                cwd == workspace || cwd.canonicalize().is_ok_and(|path| path.starts_with(&workspace))
            })
    })
}

pub fn reply_attribution(frame: &Value) -> Attribution {
    let message = &frame["message"];
    let effort = match frame.get("perTurnEffort") {
        Some(effective) => effective.as_str(),
        None => frame["effort"]
            .as_str()
            .or_else(|| message["effort"].as_str()),
    };
    Attribution::new(message["model"].as_str(), effort)
}

/// The last few turns, also used for the title suggestion excerpt.
pub fn history(file: &Path, observed: impl Fn(&str) -> Attribution) -> Option<Transcript> {
    history_page(file, None, observed).ok().map(|(page, _)| page)
}

/// Reads a page before an exclusive byte offset, or the latest page at EOF.
/// The next cursor points to a record boundary and stays valid as Claude appends.
pub fn history_page(
    file: &Path,
    before: Option<u64>,
    observed: impl Fn(&str) -> Attribution,
) -> io::Result<(Transcript, Option<u64>)> {
    let (records, next) = history_raw_page(file, before)?;
    Ok((history_records(records.into_iter().rev().map(|(_, record)| record), observed), next))
}

pub(crate) struct EditPoint {
    pub(crate) offset: u64,
    pub(crate) parent: Option<String>,
}

/// Resolve the selected live prompt's predecessor from the provider's chain.
pub(crate) fn edit_point(path: &Path, selected: &str) -> io::Result<Option<EditPoint>> {
    let file = OpenOptions::new().read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || !is_uuid(selected) {
        return Ok(None);
    }
    let mut reader = ReverseLines::new(file, metadata.len());
    let mut point: Option<EditPoint> = None;
    let mut cutoff = 0;
    while let Some((offset, bytes)) = reader.previous()? {
        let before = std::mem::replace(&mut cutoff, offset);
        let Ok(line) = serde_json::from_slice::<Value>(&bytes) else { continue };
        if line["isSidechain"] == true || !line["parent_tool_use_id"].is_null() {
            continue;
        }
        if let Some(found) = &point {
            if let Some(parent) = &found.parent {
                if line["uuid"].as_str() == Some(parent.as_str()) {
                    return Ok(Some(EditPoint { offset: before, parent: found.parent.clone() }));
                }
            } else if is_prompt(&line) || line["isCompactSummary"] == true {
                return Ok(None);
            }
        } else if line["uuid"].as_str() == Some(selected) {
            let parent = match line.get("parentUuid") {
                Some(Value::Null) => None,
                Some(Value::String(id)) if is_uuid(id) && id != selected => Some(id.clone()),
                _ => return Ok(None),
            };
            if prompt_edit(&line).is_none() {
                return Ok(None);
            }
            point = Some(EditPoint { offset, parent });
        }
    }
    Ok(point.filter(|point| point.parent.is_none()))
}

fn history_raw_page(file: &Path, before: Option<u64>) -> io::Result<(Vec<(u64, Value)>, Option<u64>)> {
    let mut file = File::open(file)?;
    let length = file.metadata()?.len();
    let end = before.unwrap_or(length);
    if before.is_some() && (end == 0 || end > length || !is_record_start(&mut file, end)?) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "Claude history cursor is stale"));
    }
    let mut reader = ReverseLines::new(file, end);
    let mut records = Vec::new();
    let mut prompts = 0;
    let mut first_prompt = None;
    let mut next = None;
    while let Some((start, bytes)) = reader.previous()? {
        let Ok(line) = serde_json::from_slice::<Value>(&bytes) else {
            continue;
        };
        if line["isSidechain"] == true || !line["parent_tool_use_id"].is_null() {
            continue;
        }
        if is_prompt(&line) {
            if prompts == HISTORY_TURNS {
                if let Some((offset, keep)) = first_prompt {
                    records.truncate(keep);
                    next = Some(offset);
                }
                break;
            }
            prompts += 1;
            first_prompt = Some((start, records.len() + 1));
        }
        if matches!(line["type"].as_str(), Some("user" | "assistant"))
            || task_failure_label(&line).is_some()
        {
            records.push((start, line));
        }
    }
    Ok((records, next))
}

/// Each group is one saved prompt and its replies and tools, newest first.
pub(crate) fn history_turn_page(file: &Path, before: Option<u64>) -> io::Result<(Vec<Value>, Option<u64>)> {
    let (records, next) = history_raw_page(file, before)?;
    let mut turns = Vec::new();
    let mut group = Vec::new();
    let mut start = 0;
    for (offset, record) in records {
        if record["type"] == "user" && (record["isMeta"] == true || record["isCompactSummary"] == true) {
            continue;
        }
        start = offset;
        let prompt = is_prompt(&record);
        group.push(record);
        if prompt {
            turns.push(history_turn(std::mem::take(&mut group), start));
        }
    }
    if !group.is_empty() {
        turns.push(history_turn(group, start));
    }
    Ok((turns, next))
}

fn history_turn(records: Vec<Value>, offset: u64) -> Value {
    let boundary = records.last().expect("history turn contains a record");
    let id = boundary["uuid"].as_str().filter(|id| is_uuid(id))
        .map(str::to_owned).unwrap_or_else(|| {
            use sha2::{Digest, Sha256};
            // Old imported logs may have no UUID. Keep identical repeated lines at
            // distinct offsets rather than collapsing their saved turns.
            let digest = Sha256::digest(serde_json::to_vec(boundary).expect("JSON history record"));
            format!("legacy-{offset}-{digest:x}")
        });
    serde_json::json!({"id": id, "records": records})
}

pub(crate) fn history_from_turns(
    turns: Vec<Value>,
    observed: impl Fn(&str) -> Attribution,
    task_notices: &[TaskNotice],
    latest: bool,
) -> Transcript {
    let mut recorded = HashSet::new();
    let records = turns.into_iter().rev().flat_map(|mut turn| {
        let records = match turn["records"].take() {
            Value::Array(records) => records,
            _ => Vec::new(),
        };
        records.into_iter().rev()
    }).filter(|entry| {
        let cached = task_failure_label(entry).and_then(|_| entry["uuid"].as_str())
            .is_some_and(|id| task_notices.iter().any(|notice| notice.id == id));
        if latest && cached && let Some(id) = entry["uuid"].as_str() {
            return recorded.insert(id.to_owned());
        }
        // The newest page already displays recent notices, including stream-only notices.
        !cached
    });
    let mut page = history_records(records, observed);
    if latest {
        for notice in task_notices.iter().filter(|notice| !recorded.contains(&notice.id)) {
            page.push(Role::Detail(notice.label()), notice.text.clone());
        }
    }
    page
}

fn is_record_start(file: &mut File, offset: u64) -> io::Result<bool> {
    file.seek(SeekFrom::Start(offset - 1))?;
    let mut byte = [0];
    file.read_exact(&mut byte)?;
    Ok(byte[0] == b'\n')
}

// Search backwards in fixed-size blocks. A JSONL record can span any number
// of blocks, and its leading byte offset is retained for the next page.
struct ReverseLines {
    file: File,
    block: [u8; HISTORY_READ_BLOCK],
    start: u64,
    index: usize,
}

impl ReverseLines {
    fn new(file: File, end: u64) -> Self {
        Self { file, block: [0; HISTORY_READ_BLOCK], start: end, index: 0 }
    }

    fn refill(&mut self) -> io::Result<bool> {
        if self.start == 0 {
            return Ok(false);
        }
        let end = self.start;
        self.start = end.saturating_sub(HISTORY_READ_BLOCK as u64);
        self.index = (end - self.start) as usize;
        self.file.seek(SeekFrom::Start(self.start))?;
        self.file.read_exact(&mut self.block[..self.index])?;
        Ok(true)
    }

    fn previous(&mut self) -> io::Result<Option<(u64, Vec<u8>)>> {
        if self.index == 0 && !self.refill()? {
            return Ok(None);
        }
        if self.block[self.index - 1] == b'\n' {
            self.index -= 1;
        }
        let mut bytes = Vec::new();
        loop {
            let prefix = &self.block[..self.index];
            if let Some(newline) = prefix.iter().rposition(|byte| *byte == b'\n') {
                bytes.extend(prefix[newline + 1..].iter().rev());
                self.index = newline + 1;
                bytes.reverse();
                return Ok(Some((self.start + self.index as u64, bytes)));
            }
            bytes.extend(prefix.iter().rev());
            self.index = 0;
            if !self.refill()? {
                bytes.reverse();
                return Ok(Some((0, bytes)));
            }
        }
    }
}

type HistoryEntry = (Role, String, Attribution, Vec<PathBuf>, Option<String>);

fn history_records(records: impl IntoIterator<Item = Value>, observed: impl Fn(&str) -> Attribution) -> Transcript {
    let mut entries: Vec<HistoryEntry> = Vec::new();
    let mut edits = Vec::new();
    let mut open_message: Option<String> = None;
    for line in records {
        match line["type"].as_str() {
            Some("user") => {
                let count = entries.len();
                user_history(&line, &mut entries);
                if entries.len() != count {
                    open_message = None;
                    if let Some(prompt) = prompt_edit(&line) {
                        edits.push((count, prompt));
                    }
                }
            }
            Some("assistant") => {
                let message = line["message"]["id"]
                    .as_str()
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned);
                let attribution = reply_attribution(&line)
                    .with_fallback(&message.as_deref().map(&observed).unwrap_or_default());
                for block in line["message"]["content"].as_array().into_iter().flatten() {
                    match block["type"].as_str() {
                        Some("text") => {
                            let Some(text) = block["text"].as_str().filter(|t| !t.trim().is_empty())
                            else {
                                continue;
                            };
                            match entries.last_mut() {
                                Some((Role::Claude, previous, previous_attribution, _, _))
                                    if message.is_some() && message == open_message =>
                                {
                                    previous.push_str("\n\n");
                                    previous.push_str(text);
                                    *previous_attribution =
                                        attribution.clone().with_fallback(previous_attribution);
                                }
                                _ => entries.push((
                                    Role::Claude,
                                    text.to_owned(),
                                    attribution.clone(),
                                    Vec::new(),
                                    None,
                                )),
                            }
                            open_message.clone_from(&message);
                        }
                        Some("tool_use") => {
                            let (role, text) = transcript_tool(block);
                            let id = transcript_tool_id(block, "id");
                            entries.push((role, text, Attribution::default(), Vec::new(), id));
                            open_message = None;
                        }
                        _ => {}
                    }
                }
            }
            Some("system") => {
                if let Some((label, text)) = task_failure(&line) {
                    entries.push((Role::Detail(label), text, Attribution::default(), Vec::new(), None));
                    open_message = None;
                }
            }
            _ => {}
        }
    }
    let mut page = Transcript::default();
    let mut edits = edits.into_iter().peekable();
    for (index, (role, text, attribution, images, tool_id)) in entries.into_iter().enumerate() {
        if role == Role::User {
            let saved = edits.next_if(|(entry, _)| *entry == index).map(|(_, prompt)| prompt);
            page.push_saved_user_message(text, images, saved);
        } else if let Some(id) = tool_id {
            page.push_tool(role, text, id);
        } else {
            page.push_attributed(role, text, attribution);
        }
    }
    page
}

fn task_failure_label(frame: &Value) -> Option<&'static str> {
    if frame["type"] != "system" || frame["subtype"] != "task_notification" {
        return None;
    }
    match frame["status"].as_str()? {
        "stopped" => Some("Background task stopped"),
        "failed" => Some("Background task failed"),
        _ => None,
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TaskNotice {
    pub(crate) id: String,
    pub(crate) failed: bool,
    pub(crate) text: String,
}

impl TaskNotice {
    fn label(&self) -> &'static str {
        if self.failed {
            "Background task failed"
        } else {
            "Background task stopped"
        }
    }
}

pub(crate) fn task_failure(frame: &Value) -> Option<(&'static str, String)> {
    let label = task_failure_label(frame)?;
    let summary = frame["summary"].as_str().and_then(|summary| {
        let end = summary.floor_char_boundary(1024.min(summary.len()));
        crate::transcript::output_text(&summary[..end])
    });
    Some((label, summary.unwrap_or_else(|| label.into())))
}

fn prompt_edit(line: &Value) -> Option<SavedPrompt> {
    let turn = line["uuid"].as_str().filter(|id| is_uuid(id))?;
    if line["isSynthetic"] == true || line.get("parentUuid").is_none() {
        return None;
    }
    let blocks = prompt_content(line)?.as_array();
    if blocks.is_some_and(|blocks| blocks.iter().any(|block| {
        !matches!(block["type"].as_str(), Some("text" | "image"))
    })) {
        return None;
    }
    let text = prompt_text(line)?;
    let image_count = blocks.into_iter().flatten().filter(|block| block["type"] == "image").count();
    let suffix = text.rsplit_once("\n\nAttached files:\n")
        .or_else(|| text.strip_prefix("Attached files:\n").map(|files| ("", files)));
    let attachments = suffix.and_then(|(_, files)| files.lines().map(|line| {
        let file = PathBuf::from(line.strip_prefix("- ")?);
        file.is_absolute().then_some(file)
    }).collect::<Option<Vec<_>>>());
    let (body, attachments) = match (suffix, attachments) {
        (Some((body, _)), Some(files)) if !files.is_empty() && files.len() <= crate::engine::ATTACHMENT_LIMIT
            && files.iter().filter(|file| crate::workspace_file::is_image_path(file)).count() == image_count => (body, files),
        _ if image_count == 0 => (text.as_str(), Vec::new()),
        _ => return None,
    };
    (body.len() <= crate::engine::INPUT_LIMIT).then(|| SavedPrompt {
        turn: turn.to_owned(), text: body.to_owned(), attachments,
    })
}

fn user_history(line: &Value, entries: &mut Vec<HistoryEntry>) {
    if line["isMeta"] == true || line["isCompactSummary"] == true {
        return;
    }
    let push_prompt = |entries: &mut Vec<HistoryEntry>, prompt: String| {
        let images = attached_image_paths(line, &prompt);
        entries.push((Role::User, prompt, Attribution::default(), images, None));
    };
    let content = &line["message"]["content"];
    if let Some(text) = content.as_str().and_then(visible_text) {
        push_prompt(entries, text.to_owned());
    }
    let Some(blocks) = content.as_array() else {
        return;
    };
    let mut parts = Vec::new();
    for block in blocks {
        if let Some(text) = visible_block(block) {
            parts.push(text);
        } else if let Some((text, error)) = tool_result(block) {
            if !parts.is_empty() {
                push_prompt(entries, parts.join("\n\n"));
                parts.clear();
            }
            if let Some(text) = crate::transcript::output_text(&text) {
                let label = if error { "Tool error" } else { "Result" };
                let id = transcript_tool_id(block, "tool_use_id");
                entries.push((Role::Detail(label), text, Attribution::default(), Vec::new(), id));
            }
        }
    }
    if !parts.is_empty() {
        push_prompt(entries, parts.join("\n\n"));
    }
}

fn attached_image_paths(line: &Value, prompt: &str) -> Vec<PathBuf> {
    let image_count = line["message"]["content"].as_array().into_iter().flatten()
        .filter(|block| block["type"] == "image")
        .count();
    if image_count == 0 {
        return Vec::new();
    }
    let attachments = prompt.rsplit_once("\n\nAttached files:\n")
        .map(|(_, files)| files)
        .or_else(|| prompt.strip_prefix("Attached files:\n"))
        .unwrap_or_default();
    attachments.lines()
        .filter_map(|line| line.strip_prefix("- "))
        .map(PathBuf::from)
        .filter(|path| path.is_absolute() && crate::workspace_file::is_image_path(path))
        .take(image_count.min(crate::engine::ATTACHMENT_LIMIT))
        .collect()
}

pub fn transcript_tool(block: &Value) -> (Role, String) {
    let name = block["name"].as_str().unwrap_or("Tool");
    if name == "Bash"
        && let Some(command) = block["input"]["command"].as_str()
        && !command.trim().is_empty()
    {
        (Role::Detail("Command"), crate::transcript::shell_command_text(command))
    } else {
        let input = &block["input"];
        let mut description = tool_summary(name, input);
        if input.as_object().is_some_and(|object| !object.is_empty())
            && let Ok(arguments) = serde_json::to_string_pretty(input)
        {
            description.push_str("\n\n");
            description.push_str(&arguments);
        }
        (Role::Detail("Tool"), description)
    }
}

pub(crate) fn transcript_tool_id(block: &Value, key: &str) -> Option<String> {
    block[key].as_str().filter(|id| !id.is_empty() && id.len() <= 256).map(str::to_owned)
}

pub fn tool_result(block: &Value) -> Option<(String, bool)> {
    if block["type"] != "tool_result" {
        return None;
    }
    let text = match &block["content"] {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts.iter()
            .filter_map(|part| part["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => return None,
    };
    Some((text, block["is_error"] == true))
}

/// A one-line description of a tool call, such as `Bash · cargo test`.
pub fn tool_summary(name: &str, input: &Value) -> String {
    let detail = ["command", "file_path", "pattern", "url", "query", "description"]
        .into_iter()
        .find_map(|key| input[key].as_str())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            if input.as_object().is_some_and(|object| !object.is_empty()) {
                input.to_string()
            } else {
                String::new()
            }
        });
    let name = clip(name, 80);
    if detail.trim().is_empty() {
        name
    } else {
        format!("{name} · {}", clip(detail.trim(), 600))
    }
}

pub fn title(file: &Path) -> Option<String> {
    let title = custom_title(file).ok().flatten().or_else(|| first_prompt(file))?;
    Some(clip(title.trim_start().lines().next().unwrap_or_default().trim(), 120))
}

pub fn first_prompt(file: &Path) -> Option<String> {
    session_entries(file)?
        .filter(|line| line["isSidechain"] != true && line["parent_tool_use_id"].is_null())
        .find_map(|line| prompt_text(&line))
}

fn session_entries(file: &Path) -> Option<impl Iterator<Item = Value>> {
    Some(BufReader::new(File::open(file).ok()?)
        .split(b'\n')
        .map_while(Result::ok)
        .filter_map(|line| serde_json::from_slice(&line).ok()))
}

fn title_entry(line: &str) -> Option<Option<String>> {
    if !line.contains("\"custom-title\"") {
        return None;
    }
    let entry: Value = serde_json::from_str(line).ok()?;
    if entry["type"] != "custom-title" {
        return None;
    }
    let name = entry["customTitle"].as_str()?;
    Some((!name.trim().is_empty()).then(|| name.to_owned()))
}

/// Checks the recent suffix first, then looks for older custom titles if necessary.
pub fn custom_title(file: &Path) -> io::Result<Option<String>> {
    let length = fs::metadata(file)?.len();
    let tail = read_tail(file, TAIL_BYTES)
        .ok_or_else(|| io::Error::other("Claude session is unreadable"))?;
    if let Some(latest) = tail.lines().rev().find_map(title_entry) {
        return Ok(latest);
    }
    if length <= TAIL_BYTES {
        return Ok(None);
    }
    let mut reader = BufReader::new(File::open(file)?);
    let mut title = None;
    let mut line = Vec::new();
    while reader.read_until(b'\n', &mut line)? != 0 {
        if let Ok(line) = std::str::from_utf8(&line)
            && let Some(name) = title_entry(line)
        {
            title = name;
        }
        line.clear();
    }
    Ok(title)
}

fn prompt_content(line: &Value) -> Option<&Value> {
    if line["type"] != "user" || line["isMeta"] == true || line["isCompactSummary"] == true {
        None
    } else {
        Some(&line["message"]["content"])
    }
}

fn visible_text(text: &str) -> Option<&str> {
    let start = text.trim_start();
    (!start.is_empty() && !WRAPPERS.iter().any(|tag| start.starts_with(tag))).then_some(text)
}

fn visible_block(block: &Value) -> Option<&str> {
    (block["type"] == "text")
        .then(|| block["text"].as_str().and_then(visible_text))
        .flatten()
}

fn is_prompt(line: &Value) -> bool {
    match prompt_content(line) {
        Some(Value::String(text)) => visible_text(text).is_some(),
        Some(Value::Array(blocks)) => blocks.iter().any(|block| visible_block(block).is_some()),
        _ => false,
    }
}

fn prompt_text(line: &Value) -> Option<String> {
    match prompt_content(line)? {
        Value::String(text) => visible_text(text).map(str::to_owned),
        Value::Array(blocks) => {
            let parts: Vec<_> = blocks.iter().filter_map(visible_block).collect();
            (!parts.is_empty()).then(|| parts.join("\n\n"))
        }
        _ => None,
    }
}

/// Reads a recent suffix for the title lookup, which falls back to a full scan.
fn read_tail(file: &Path, limit: u64) -> Option<String> {
    let mut handle = File::open(file).ok()?;
    let length = handle.metadata().ok()?.len();
    let start = length.saturating_sub(limit);
    handle.seek(SeekFrom::Start(start)).ok()?;
    let mut bytes = Vec::new();
    handle.take(limit).read_to_end(&mut bytes).ok()?;
    let mut text = String::from_utf8_lossy(&bytes).into_owned();
    if start > 0 {
        let cut = text.find('\n').map_or(text.len(), |index| index + 1);
        text.drain(..cut);
    }
    Some(text)
}

fn clip(text: &str, max_chars: usize) -> String {
    let clean: String = text.chars().filter(|ch| !ch.is_control() || *ch == '\n').collect();
    if clean.chars().count() <= max_chars {
        clean
    } else {
        let mut clipped: String = clean.chars().take(max_chars - 1).collect();
        clipped.push('…');
        clipped
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Write;

    struct Scratch(PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn scratch(name: &str) -> Scratch {
        let path = env::temp_dir().join(format!("kraken-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Scratch(path)
    }

    fn write_session(projects: &Path, workspace: &Path, session: &str, lines: &[Value]) {
        let file = session_file(projects, workspace, session);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
        fs::write(file, text).unwrap();
    }

    #[test]
    fn session_ids_and_project_folders_match_claude_code() {
        let id = new_session_id().unwrap();
        assert!(is_uuid(&id) && id.as_bytes()[14] == b'4');
        assert!(is_thread(&thread_id(&id)));
        assert!(!is_thread("claude-not-a-session") && !is_thread(&id));
        assert_eq!(
            project_dir(Path::new("/p"), Path::new("/Users/me/Library/Application Support/x.y")),
            Path::new("/p/-Users-me-Library-Application-Support-x-y")
        );
    }

    #[test]
    fn lists_titles_and_reads_recent_turns_without_hidden_lines() {
        let root = scratch("claude-store");
        let projects = root.0.join("projects");
        let workspace = Path::new("/synthetic/work space");
        let first = "11111111-1111-4111-8111-111111111111";
        let second = "22222222-2222-4222-8222-222222222222";
        write_session(&projects, workspace, first, &[
            json!({"type":"user","cwd":"/synthetic/work space","message":{"role":"user","content":[
                {"type":"text","text":"<system-reminder>hidden</system-reminder>"},
                {"type":"text","text":"Fix the parser\nwith details"}]}}),
            json!({"type":"assistant","message":{"id":"m1","content":[{"type":"text","text":"Looking."}]}}),
            json!({"type":"assistant","message":{"id":"m1","content":[{"type":"tool_use","name":"Bash","input":{"command":"cargo test"}}]}}),
            json!({"type":"user","message":{"content":[{"type":"tool_result","content":"ok"}]}}),
            json!({"type":"user","isMeta":true,"message":{"content":"meta"}}),
            json!({"type":"assistant","isSidechain":true,"message":{"id":"s","content":[{"type":"text","text":"subagent"}]}}),
            json!({"type":"assistant","message":{"id":"m2","content":[{"type":"text","text":"Fixed."}]}}),
            json!({"type":"assistant","message":{"id":"m2","content":[{"type":"text","text":"Tests pass."}]}}),
        ]);
        write_session(&projects, workspace, second, &[
            json!({"type":"user","cwd":workspace,"message":{"content":"Untitled prompt"}}),
            json!({"type":"custom-title","customTitle":"Release notes"}),
        ]);
        let collision = Path::new("/synthetic/work-space");
        write_session(&projects, collision, "44444444-4444-4444-8444-444444444444", &[
            json!({"type":"user","cwd":collision,"message":{"content":"Release elsewhere"}}),
        ]);
        fs::write(project_dir(&projects, workspace).join("notes.txt"), "ignored").unwrap();

        let rows = list(&projects, workspace, "", 10);
        let titles: Vec<_> = rows.iter().map(|row| row.title.as_str()).collect();
        assert!(titles.contains(&"Fix the parser") && titles.contains(&"Release notes"));
        let found = list(&projects, workspace, "release", 10);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].session, second);
        assert!(list(&projects, Path::new("/elsewhere"), "", 10).is_empty());

        let (file, cwd) = find(&projects, first).unwrap();
        assert_eq!(cwd, workspace);
        let page = history(&file, |_| Attribution::default()).unwrap();
        let entries: Vec<_> = page.entries().map(|e| (e.role, e.text.as_str())).collect();
        assert_eq!(entries, [
            (Role::User, "Fix the parser\nwith details"),
            (Role::Claude, "Looking."),
            (Role::Detail("Command"), "cargo test"),
            (Role::Detail("Result"), "ok"),
            (Role::Claude, "Fixed.\n\nTests pass."),
        ]);
        assert!(find(&projects, "33333333-3333-4333-8333-333333333333").is_none());
    }

    #[test]
    fn saved_parallel_tool_calls_open_their_own_result() {
        let page = history_records([
            json!({"type":"assistant","message":{"content":[
                {"type":"tool_use","id":"tool-a","name":"Read","input":{"file_path":"first.txt"}},
                {"type":"tool_use","id":"tool-b","name":"Read","input":{"file_path":"second.txt"}}
            ]}}),
            json!({"type":"user","message":{"content":[
                {"type":"tool_result","tool_use_id":"tool-b","content":"Second result"},
                {"type":"tool_result","tool_use_id":"tool-a","content":"First result"}
            ]}}),
        ], |_| Attribution::default());
        let transferred = Transcript::from_history_entries(page.clone().into_history_entries());
        for view in [&page, &transferred] {
            let collapsed = crate::transcript::render(view).text;
            assert!(collapsed.contains("▸ Read · first.txt"));
            assert!(collapsed.contains("▸ Read · second.txt"));
            assert!(!collapsed.contains("First result") && !collapsed.contains("Second result"));
            view.toggle_tool_group(0).unwrap();
            let first = crate::transcript::render(view).text;
            assert!(first.contains("First result") && !first.contains("Second result"));
            view.toggle_tool_group(0).unwrap();
            view.toggle_tool_group(2).unwrap();
            let second = crate::transcript::render(view).text;
            assert!(second.contains("Second result") && !second.contains("First result"));
        }
    }

    #[test]
    fn pages_saved_history_across_compaction_without_losing_large_records() {
        let root = scratch("claude-history-pages");
        let projects = root.0.join("projects");
        let workspace = Path::new("/synthetic/paged history");
        let session = "11111111-1111-4111-8111-111111111111";
        let mut records = vec![json!({"type":"assistant","message":{"content":[
            {"type":"text","text":"Before the first prompt"}
        ]}})];
        let attachment = workspace.join("original.png");
        let original_prompt = format!("  Prompt 0\n\nAttached files:\n- {}", attachment.display());
        for index in 0..10 {
            let input = format!("  Prompt {index}\n");
            let mut row = json!({"type":"user","cwd":workspace,"message":{"content":input}});
            if index == 0 {
                row["message"]["content"] = json!([
                    {"type":"text","text":original_prompt},
                    {"type":"image","source":{"type":"base64","media_type":"image/png","data":"fixture"}},
                ]);
            }
            if index == 0 || index == 9 {
                row["padding"] = json!("界".repeat(400_000));
            }
            records.push(row);
            if index == 0 {
                records.push(json!({"type":"assistant","message":{"content":[
                    {"type":"tool_use","id":"tool-first","name":"Bash","input":{"command":"pwd"}}
                ]}}));
                records.push(json!({"type":"user","message":{"content":[
                    {"type":"tool_result","tool_use_id":"tool-first","content":"Original tool output"}
                ]}}));
            }
            records.push(json!({"type":"assistant","message":{"content":[
                {"type":"text","text":format!("Reply {index}")}
            ]}}));
        }
        write_session(&projects, workspace, session, &records);
        let file = session_file(&projects, workspace, session);
        assert_eq!(find(&projects, session), Some((file.clone(), workspace.into())));
        assert_eq!(title(&file).as_deref(), Some("Prompt 0"));

        let (latest, next) = history_page(&file, None, |_| Attribution::default()).unwrap();
        let first = next.unwrap();
        assert_eq!(
            latest.entries().filter(|entry| entry.role == Role::User)
                .map(|entry| entry.text.as_str()).collect::<Vec<_>>(),
            ["  Prompt 6\n", "  Prompt 7\n", "  Prompt 8\n", "  Prompt 9\n"],
        );
        assert!(latest.plain_text().ends_with("Reply 9\n\n"));
        // Claude appends a boundary and a model-only summary to the existing log.
        let mut writer = File::options().append(true).open(&file).unwrap();
        writeln!(writer, "{}", json!({"type":"system","subtype":"compact_boundary",
            "compactMetadata":{"trigger":"manual","preTokens":8000}})).unwrap();
        writeln!(writer, "{}", json!({"type":"user","isCompactSummary":true,
            "message":{"content":"Only the model gets this summary"}})).unwrap();
        writeln!(writer, "{}", json!({"type":"user","message":{"content":"New prompt"}})).unwrap();
        let (reopened, cursor) = history_page(&file, None, |_| Attribution::default()).unwrap();
        assert!(cursor.is_some());
        assert!(reopened.plain_text().contains("New prompt"));
        assert!(!reopened.plain_text().contains("Only the model gets this summary"));
        let (middle, next) = history_page(&file, Some(first), |_| Attribution::default()).unwrap();
        let next = next.unwrap();
        assert!(next < first);
        assert_eq!(
            middle.entries().filter(|entry| entry.role == Role::User)
                .map(|entry| entry.text.as_str()).collect::<Vec<_>>(),
            ["  Prompt 2\n", "  Prompt 3\n", "  Prompt 4\n", "  Prompt 5\n"],
        );
        assert!(middle.plain_text().ends_with("Reply 5\n\n"));
        let (earliest, cursor) = history_page(&file, Some(next), |_| Attribution::default()).unwrap();
        assert!(cursor.is_none());
        assert_eq!(
            earliest.entries().map(|entry| entry.text.as_str()).collect::<Vec<_>>(),
            ["Before the first prompt", original_prompt.as_str(), "pwd", "Original tool output",
             "Reply 0", "  Prompt 1\n", "Reply 1"],
        );
        assert_eq!(earliest.entries().nth(1).unwrap().images, [attachment]);
        assert!(history_page(&file, Some(next - 1), |_| Attribution::default()).is_err());
    }

    #[test]
    fn keeps_visible_user_text_around_tool_results() {
        let root = scratch("claude-mixed-user-history");
        let file = root.0.join("mixed.jsonl");
        let row = json!({"type":"user","message":{"content":[
            {"type":"text","text":"  User text before result\n"},
            {"type":"tool_result","content":"Tool output"},
            {"type":"text","text":"User text after result  "},
        ]}});
        // JSONL may end with a valid record even before a writer appends its newline.
        fs::write(&file, row.to_string()).unwrap();
        let (page, cursor) = history_page(&file, None, |_| Attribution::default()).unwrap();
        assert!(cursor.is_none());
        assert_eq!(
            page.entries().map(|entry| (entry.role, entry.text.as_str())).collect::<Vec<_>>(),
            [
                (Role::User, "  User text before result\n"),
                (Role::Detail("Result"), "Tool output"),
                (Role::User, "User text after result  "),
            ],
        );
    }
}
