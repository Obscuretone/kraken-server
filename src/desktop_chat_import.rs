//! Receive a selected Codex chat into private, non-provider staging.

use super::{
    Dispatcher, Operation, Reply, Request, connect_peer, peer_connected,
    read_frame, write_frame,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const CODEX_VERSION: &str = "0.170.0";
const MAX_BYTES: u64 = 8 * 1024 * 1024 * 1024;
const MAX_RECORD: u64 = 32 * 1024 * 1024;
const MAX_PARTS: usize = 1024;
const STREAM_TIMEOUT: Duration = Duration::from_secs(30);

#[path = "desktop_chat_export.rs"]
mod export;
#[path = "desktop_chat_publish.rs"]
mod publish;
pub(super) use export::serve_export;
pub(crate) use export::snapshot_digest;
pub use export::{Export, Source, export_chat};
pub(super) use publish::{is_published, publish_chat, update_stage};

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Import {
    pub thread: String,
    pub provider: String,
    pub source: PathBuf,
    pub rollout: Part,
    /// Wire order is the rollout, checkpoints in read order, then images.
    pub checkpoints: Vec<Part>,
    pub images: Vec<Image>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub claude_workspace_aliases: BTreeMap<PathBuf, PathBuf>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Part {
    pub bytes: u64,
    pub sha256: [u8; 32],
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Image {
    pub source_path: PathBuf,
    pub part: Part,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stored_extension: Option<String>,
}

impl Image {
    fn extension(&self) -> io::Result<&str> {
        let suffix = self
            .stored_extension
            .as_deref()
            .or_else(|| self.source_path.extension()?.to_str());
        suffix
            .filter(|suffix| crate::workspace_file::is_image_extension(suffix))
            .ok_or_else(|| invalid("Invalid staged image extension."))
    }
}

/// The coordinator obtains the key over the saved trusted source connection.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SourceBinding {
    pub key: [u8; 32],
    pub epoch: String,
    pub destination_owner: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destination_key: Option<[u8; 32]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control: Option<crate::chat_control::Handoff>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Ready {
    destination: PathBuf,
    destination_epoch: String,
    source: Option<SourceBinding>,
    manifest: Import,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    previous_release: Option<String>,
}

pub fn stage_chat(
    socket: &Path,
    engine: String,
    workspace: PathBuf,
    manifest: Import,
    input: impl Read,
) -> io::Result<Reply> {
    stage_chat_from(socket, engine, workspace, manifest, None, input)
}

pub fn stage_chat_from(
    socket: &Path,
    engine: String,
    workspace: PathBuf,
    manifest: Import,
    source: Option<SourceBinding>,
    input: impl Read,
) -> io::Result<Reply> {
    let bytes = manifest.validate()?;
    let mut stream = connect_peer(socket)?;
    stream.set_read_timeout(Some(STREAM_TIMEOUT))?;
    stream.set_write_timeout(Some(STREAM_TIMEOUT))?;
    write_frame(
        &mut stream,
        &Request {
            version: super::VERSION,
            operation: Operation::StageCodexChat {
                engine,
                workspace,
                manifest,
                source,
            },
        },
    )?;
    let reply = read_frame(&mut stream)?;
    if reply != Reply::Pending {
        return Ok(reply);
    }
    if io::copy(&mut input.take(bytes), &mut stream)? != bytes {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    read_frame(&mut stream)
}

pub(super) fn serve(
    stream: &mut UnixStream,
    owner: &Dispatcher,
    stopped: &AtomicBool,
    engine: &str,
    workspace: &Path,
    manifest: Import,
    source: Option<SourceBinding>,
) {
    if let Err(reply) = serve_request(stream, owner, stopped, engine, workspace, manifest, source) {
        let _ = write_frame(stream, &reply);
    }
}

fn serve_request(
    stream: &mut UnixStream,
    owner: &Dispatcher,
    stopped: &AtomicBool,
    engine: &str,
    workspace: &Path,
    manifest: Import,
    source: Option<SourceBinding>,
) -> Result<(), Reply> {
    if !owner.scope.can_receive_codex_chat() || stopped.load(Ordering::Acquire) {
        return Err(Reply::Unavailable);
    }
    if !owner.scope.allows(workspace) {
        return Err(Reply::WrongWorkspace);
    }
    if engine != owner.epoch {
        return Err(Reply::EngineChanged);
    }
    let result = (|| {
        manifest.validate()?;
        if manifest.images.iter().any(|file| managed_relative(&manifest.source, &file.source_path).is_some()) {
            super::attachment::validate_destination(workspace)?;
        }
        if source.as_ref().is_some_and(|binding| {
            !crate::claude_store::is_uuid(&binding.epoch)
                || binding.destination_owner.is_empty()
                || binding.destination_owner.len() > 256
                || binding.destination_owner.chars().any(char::is_control)
                || binding.control.as_ref().is_some_and(|control| control.validate().is_err())
        }) {
            return Err(invalid("Invalid source owner binding."));
        }
        let previous_release = if let Some(source) = &source {
            let profile = owner.handoff_profile(workspace, crate::claude_store::is_thread(&manifest.thread))?;
            if let Some(key) = source.destination_key
                && crate::codex_handoff_store::Fences::for_profile(&profile).release_key()? != key
            {
                return Err(invalid("The destination release key changed."));
            }
            let release = publish::returning(&profile, &manifest.thread, &manifest.source, &source.key)?;
            if release.is_none() {
                if crate::engine::import_root(&profile).join(&manifest.thread).try_exists()? {
                    return Err(invalid("The destination already prepared this chat."));
                }
                publish::refuse_existing_chat(&profile, workspace, &manifest.thread)?;
            }
            release
        } else {
            None
        };
        stream.set_read_timeout(Some(STREAM_TIMEOUT))?;
        stream.set_write_timeout(Some(STREAM_TIMEOUT))?;
        write_frame(stream, &Reply::Pending)?;
        let mut staged = stage(&owner.chat_staging, &manifest, &mut *stream)?;
        if stopped.load(Ordering::Acquire) || !peer_connected(stream) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "Chat staging cancelled.",
            ));
        }
        let mut ready = private_file(&staged.path.join("ready.json"))?;
        serde_json::to_writer(
            &mut ready,
            &Ready {
                destination: workspace.into(),
                destination_epoch: engine.into(),
                source,
                manifest,
                previous_release,
            },
        )?;
        ready.sync_all()?;
        File::open(&staged.path)?.sync_all()?;
        File::open(&owner.chat_staging)?.sync_all()?;
        File::open(
            owner
                .chat_staging
                .parent()
                .ok_or_else(|| invalid("Invalid stage path."))?,
        )?
        .sync_all()?;
        write_frame(
            stream,
            &Reply::ChatStaged {
                id: staged.id.clone(),
            },
        )?;
        staged.keep = true;
        Ok(())
    })();
    result.map_err(|error: io::Error| Reply::TransferFailed {
        message: error.to_string(),
    })
}

impl Import {
    pub fn digest(&self) -> io::Result<[u8; 32]> {
        self.validate()?;
        Ok(Sha256::digest(serde_json::to_vec(self)?).into())
    }
    fn validate(&self) -> io::Result<u64> {
        let claude = crate::claude_store::is_thread(&self.thread);
        if !(claude || crate::claude_store::is_uuid(&self.thread))
            || claude && (self.provider != "anthropic" || !self.images.is_empty())
            || !claude && !self.claude_workspace_aliases.is_empty()
            || self.claude_workspace_aliases.len() > 64
            || self.claude_workspace_aliases.iter().any(|(alias, canonical)| {
                !absolute(alias) || !absolute(canonical) || !canonical.starts_with(&self.source)
            })
            || !absolute(&self.source)
            || self.provider.is_empty()
            || self.provider.len() > 96
            || !self
                .provider
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_-.".contains(&byte))
            || self.checkpoints.len().saturating_add(self.images.len()) > MAX_PARTS
        {
            return Err(invalid("Invalid selected chat manifest."));
        }
        let mut paths = BTreeSet::new();
        for image in &self.images {
            if !absolute(&image.source_path) || !paths.insert(&image.source_path) {
                return Err(invalid("Invalid or duplicate chat attachment path."));
            }
            if let Some(relative) = managed_relative(&self.source, &image.source_path) {
                let (digest, name) = super::attachment::managed_path(relative)?;
                if digest != format!("{:x}", sha2::digest::Output::<Sha256>::from(image.part.sha256)) {
                    return Err(invalid("Invalid chat attachment checksum."));
                }
                if image.stored_extension.is_some() || image.part.bytes > super::attachment::size_limit(name.as_ref()) {
                    return Err(invalid("Invalid chat attachment format or size."));
                }
            } else {
                if !crate::workspace_file::is_image_path(&image.source_path) || image.part.bytes == 0 {
                    return Err(invalid("Invalid chat image path or size."));
                }
                image.extension()?;
            }
        }
        let total = std::iter::once(&self.rollout)
            .chain(&self.checkpoints)
            .chain(self.images.iter().map(|image| &image.part))
            .try_fold(0_u64, |total, part| total.checked_add(part.bytes).filter(|&bytes| bytes <= MAX_BYTES));
        if self.rollout.bytes == 0 || self.checkpoints.iter().any(|part| part.bytes == 0) {
            return Err(invalid("Empty chat history part."));
        }
        total.ok_or_else(|| invalid("Invalid size for selected chat data."))
    }
}

fn managed_relative<'a>(workspace: &Path, path: &'a Path) -> Option<&'a Path> {
    let relative = path.strip_prefix(workspace).ok()?;
    super::attachment::managed_path(relative).ok()?;
    Some(relative)
}

fn absolute(path: &Path) -> bool {
    path.is_absolute()
        && path
            .components()
            .all(|item| matches!(item, Component::RootDir | Component::Normal(_)))
}

struct Stage {
    path: PathBuf,
    id: String,
    keep: bool,
}

impl Drop for Stage {
    fn drop(&mut self) {
        if !self.keep {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

fn stage(root: &Path, manifest: &Import, input: &mut impl Read) -> io::Result<Stage> {
    match DirBuilder::new().mode(0o700).create(root) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    let directory = crate::workspace_file::open_workspace_directory(root)?;
    let metadata = directory.metadata()?;
    if metadata.uid() != super::uid() || metadata.mode() & 0o777 != 0o700 {
        return Err(super::denied());
    }
    let id = crate::claude_store::new_session_id()?;
    let path = root.join(&id);
    DirBuilder::new().mode(0o700).create(&path)?;
    let staged = Stage {
        path,
        id,
        keep: false,
    };
    let rollout = staged.path.join("rollout.jsonl");
    copy_part(input, &manifest.rollout, &rollout)?;
    let mut references = BTreeSet::new();
    verify_rollout(File::open(&rollout)?, manifest, &mut references)?;
    for (index, part) in manifest.checkpoints.iter().enumerate() {
        let path = staged.path.join(format!("checkpoint-{index}.part"));
        copy_part(input, part, &path)?;
        verify_checkpoint(File::open(&path)?, manifest, &mut references)?;
    }
    let supplied: BTreeSet<_> = manifest
        .images
        .iter()
        .map(|image| image.source_path.clone())
        .collect();
    if supplied != references {
        return Err(invalid(
            "The staged images do not match the selected chat history.",
        ));
    }
    for (index, image) in manifest.images.iter().enumerate() {
        let path = staged.path.join(format!("image-{index}"));
        copy_part(input, &image.part, &path)?;
        if crate::workspace_file::is_image_path(&image.source_path) {
            verify_image(File::open(path)?, image.extension()?)?;
        }
    }
    Ok(staged)
}

fn private_file(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

fn copy_part(input: &mut impl Read, part: &Part, path: &Path) -> io::Result<()> {
    let mut file = private_file(path)?;
    let mut digest = Sha256::new();
    let mut input = input.take(part.bytes);
    let mut buffer = [0; 64 * 1024];
    loop {
        let count = input.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        file.write_all(&buffer[..count])?;
        digest.update(&buffer[..count]);
    }
    if input.limit() != 0 || <[u8; 32]>::from(digest.finalize()) != part.sha256 {
        return Err(invalid(
            "The chat transfer was truncated or failed its integrity check.",
        ));
    }
    file.sync_all()
}

fn verify_rollout(
    input: impl Read,
    manifest: &Import,
    references: &mut BTreeSet<PathBuf>,
) -> io::Result<()> {
    if crate::claude_store::is_thread(&manifest.thread) {
        return copy_claude_rollout(input, manifest, None, io::sink());
    }
    let mut reader = BufReader::new(input);
    let header: Value = serde_json::from_slice(&record(&mut reader, MAX_RECORD)?)?;
    let session = &header["payload"];
    if header["type"] != "session_meta"
        || session["id"] != manifest.thread
        || session["model_provider"] != manifest.provider
        || session["cli_version"] != CODEX_VERSION
        || session["cwd"].as_str().map(Path::new) != Some(manifest.source.as_path())
    {
        return Err(invalid(
            "The rollout does not match the selected Codex chat and workspace.",
        ));
    }
    loop {
        let line = record(&mut reader, MAX_RECORD)?;
        if line.is_empty() {
            return Ok(());
        }
        let row: Value = serde_json::from_slice(&line)?;
        let item_type = row["type"]
            .as_str()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| invalid("Invalid chat history record type."))?;
        if item_type == "session_meta" {
            return Err(invalid("The rollout contains another session header."));
        }
        let event = &row["payload"];
        if !event.is_object() {
            return Err(invalid("Invalid chat history record payload."));
        }
        if item_type == "event_msg" && event["type"] == "item_completed" {
            if event["thread_id"] != manifest.thread {
                return Err(invalid("The rollout contains another chat's events."));
            }
            attachment_paths(&event["item"], &manifest.source, references)?;
        }
        if item_type == "response_item" && event["type"] == "message" && event["role"] == "user" {
            attachment_paths(event, &manifest.source, references)?;
        }
    }
}

fn copy_claude_rollout(
    input: impl Read,
    manifest: &Import,
    destination: Option<&Path>,
    mut output: impl Write,
) -> io::Result<()> {
    let mut reader = BufReader::new(input);
    let mut scoped = false;
    loop {
        let line = record(&mut reader, MAX_RECORD)?;
        if line.is_empty() {
            break;
        }
        if line.iter().all(u8::is_ascii_whitespace) { continue; }
        let mut row: Value = serde_json::from_slice(&line)?;
        scoped |= move_claude_record(&mut row, manifest, destination)?;
        if destination.is_some() {
            serde_json::to_writer(&mut output, &row)?;
            output.write_all(b"\n")?;
        }
    }
    if !scoped {
        return Err(invalid("No messages bind this Claude archive to its workspace."));
    }
    output.flush()
}

fn claude_workspace_aliases(input: impl Read, workspace: &Path) -> io::Result<BTreeMap<PathBuf, PathBuf>> {
    let mut reader = BufReader::new(input);
    let mut aliases = BTreeMap::new();
    let mut checked = BTreeSet::new();
    loop {
        let line = record(&mut reader, MAX_RECORD)?;
        if line.is_empty() { break; }
        if line.iter().all(u8::is_ascii_whitespace) { continue; }
        let row: Value = serde_json::from_slice(&line)?;
        if let Some(cwd) = row["cwd"].as_str().map(Path::new).filter(|cwd| absolute(cwd))
            && !cwd.starts_with(workspace) && checked.insert(cwd.to_owned())
        {
            if checked.len() > 64 { return Err(invalid("Too many working directories in the selected Claude chat.")); }
            if let Ok(canonical) = cwd.canonicalize() && canonical.starts_with(workspace) {
                aliases.insert(cwd.to_owned(), canonical);
            }
        }
    }
    Ok(aliases)
}

fn move_claude_record(row: &mut Value, manifest: &Import, destination: Option<&Path>) -> io::Result<bool> {
    let session = crate::claude_store::session_id(&manifest.thread)
        .ok_or_else(|| invalid("Invalid Claude chat identity."))?;
    let kind = row["type"].as_str().ok_or_else(|| invalid("Invalid Claude session record."))?;
    let message = matches!(kind, "user" | "assistant");
    if (message || row.get("sessionId").is_some()) && row["sessionId"].as_str() != Some(session) {
        return Err(invalid("The archive contains a different Claude session."));
    }
    if let Some(cwd) = row.get("cwd") {
        let cwd = cwd.as_str().map(Path::new).filter(|cwd| absolute(cwd))
            .ok_or_else(|| invalid("A Claude archive record has an invalid workspace path."))?;
        let scoped = manifest.claude_workspace_aliases.get(cwd).map_or(cwd, PathBuf::as_path)
            .strip_prefix(&manifest.source).ok();
        let bound = message && scoped.is_some();
        if let Some(destination) = destination {
            // The provider resumes the saved session from its first recorded working directory.
            let cwd = scoped.filter(|path| !path.as_os_str().is_empty())
                .map_or_else(|| destination.to_owned(), |relative| destination.join(relative));
            row["cwd"] = serde_json::to_value(cwd)?;
        }
        Ok(bound)
    } else if message {
        Err(invalid("A Claude message has no workspace identity."))
    } else {
        Ok(false)
    }
}

fn move_claude_checkpoint(turn: &mut Value, manifest: &Import, destination: Option<&Path>) -> io::Result<()> {
    let records = turn["records"].as_array_mut().ok_or_else(|| invalid("Invalid Claude transcript checkpoint."))?;
    let mut message = false;
    for record in records {
        message |= matches!(record["type"].as_str(), Some("user" | "assistant"));
        move_claude_record(record, manifest, destination)?;
    }
    if !message {
        return Err(invalid("The Claude checkpoint has no messages."));
    }
    Ok(())
}

fn verify_checkpoint(input: impl Read, manifest: &Import, references: &mut BTreeSet<PathBuf>) -> io::Result<()> {
    let mut reader = BufReader::new(input);
    loop {
        let line = record(&mut reader, 256)?;
        if line.is_empty() {
            return Ok(());
        }
        let header =
            std::str::from_utf8(&line).map_err(|_| invalid("Invalid transcript header."))?;
        let (id, bytes) = header
            .strip_suffix('\n')
            .and_then(|line| line.split_once('\t'))
            .ok_or_else(|| invalid("Invalid transcript header."))?;
        let length: u64 = bytes
            .parse()
            .map_err(|_| invalid("Invalid transcript size."))?;
        if length == 0 || length > MAX_RECORD || !crate::engine::history_archive::valid_key(id) {
            return Err(invalid("Invalid transcript checkpoint entry."));
        }
        let mut input = (&mut reader).take(length);
        let mut turn: Value = serde_json::from_reader(&mut input)?;
        if input.limit() != 0 || turn["id"] != id {
            return Err(invalid("Invalid checkpoint turn identity or length."));
        }
        if crate::claude_store::is_thread(&manifest.thread) {
            move_claude_checkpoint(&mut turn, manifest, None)?;
            continue;
        }
        let items = turn["items"]
            .as_array()
            .ok_or_else(|| invalid("Invalid checkpoint turn items."))?;
        for item in items {
            attachment_paths(item, &manifest.source, references)?;
        }
    }
}

fn verify_image(input: impl Read, suffix: &str) -> io::Result<()> {
    let mut header = Vec::new();
    input.take(12).read_to_end(&mut header)?;
    let extension = crate::workspace_file::image_extension(&header)
        .ok_or_else(|| invalid("The attachment is not a supported image."))?;
    if !(suffix.eq_ignore_ascii_case(extension)
        || (extension == "jpg" && suffix.eq_ignore_ascii_case("jpeg")))
    {
        return Err(invalid("The image format does not match its filename."));
    }
    Ok(())
}

fn attachment_paths(item: &Value, workspace: &Path, references: &mut BTreeSet<PathBuf>) -> io::Result<()> {
    for part in item["content"].as_array().into_iter().flatten() {
        if matches!(part["type"].as_str(), Some("localImage" | "local_image")) {
            let path = part["path"]
                .as_str()
                .map(Path::new)
                .filter(|path| absolute(path))
                .ok_or_else(|| invalid("Invalid local image reference in chat history."))?;
            references.insert(path.to_owned());
        }
        if part["type"] == "mention" && let Some(path) = part["path"].as_str().map(Path::new)
            && managed_relative(workspace, path).is_some() {
            references.insert(path.to_owned());
        }
        if let Some((_, paths)) = part["text"].as_str().and_then(file_references) {
            references.extend(paths.into_iter().filter(|path| managed_relative(workspace, path).is_some()));
        }
    }
    Ok(())
}

fn file_references(text: &str) -> Option<(&str, Vec<PathBuf>)> {
    const PREFIX: &str = "Attached local files: ";
    let (prompt, list) = if let Some(list) = text.strip_prefix(PREFIX) {
        ("", list)
    } else {
        text.rsplit_once("\n\nAttached local files: ")?
    };
    Some((prompt, serde_json::from_str(list).ok()?))
}

fn record(reader: &mut impl BufRead, limit: u64) -> io::Result<Vec<u8>> {
    let mut line = Vec::new();
    reader.take(limit + 1).read_until(b'\n', &mut line)?;
    if !line.is_empty() && (line.len() as u64 > limit || !line.ends_with(b"\n")) {
        return Err(invalid("Oversized or truncated chat history record."));
    }
    Ok(line)
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop_bridge::{DesktopBridge, call};
    use serde_json::json;

    const THREAD: &str = "b985f368-63d9-4430-b703-8f0145e3220f";
    const SIBLING: &str = "b985f368-63d9-4430-b703-8f0145e3220e";

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> io::Result<Self> {
            let path = Path::new("/tmp")
                .canonicalize()?
                .join(crate::claude_store::new_session_id()?);
            DirBuilder::new().mode(0o700).create(&path)?;
            Ok(Self(path))
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    struct Fixture {
        manifest: Import,
        rollout: Vec<u8>,
        checkpoint: Vec<u8>,
        image: Vec<u8>,
    }

    fn part(data: &[u8]) -> Part {
        Part {
            bytes: data.len() as u64,
            sha256: Sha256::digest(data).into(),
        }
    }

    impl Fixture {
        fn new(event_thread: &str) -> io::Result<Self> {
            let image_path = PathBuf::from("/source-private/images/prompt.png");
            let source = PathBuf::from("/source/workspace");
            let item = json!({
                "type": "userMessage", "content": [{"type": "localImage", "path": image_path}],
            });
            let mut rollout = Vec::new();
            for row in [
                json!({"type": "session_meta", "payload": {
                    "id": THREAD, "model_provider": "openai", "cwd": source, "cli_version": CODEX_VERSION,
                    "timestamp": "2026-12-07T18:00:00Z",
                }}),
                json!({"type": "event_msg", "payload": {
                    "type": "item_completed", "thread_id": event_thread, "item": item,
                }}),
            ] {
                writeln!(rollout, "{row}")?;
            }
            let turn = serde_json::to_vec(&json!({"id":"older-turn", "items":[item]}))?;
            let mut checkpoint = format!("older-turn\t{}\n", turn.len()).into_bytes();
            checkpoint.extend(turn);
            let image = b"\x89PNG\r\n\x1a\nsynthetic prompt".to_vec();
            let manifest = Import {
                thread: THREAD.into(),
                provider: "openai".into(),
                source,
                rollout: part(&rollout),
                checkpoints: vec![part(&checkpoint)],
                images: vec![Image {
                    source_path: image_path,
                    part: part(&image),
                    stored_extension: None,
                }],
                claude_workspace_aliases: BTreeMap::new(),
            };
            Ok(Self {
                manifest,
                rollout,
                checkpoint,
                image,
            })
        }

        fn bytes(&self) -> Vec<u8> {
            [&self.rollout[..], &self.checkpoint, &self.image].concat()
        }
    }

    #[test]
    fn claude_move_binds_records_to_the_selected_workspace_and_session() -> io::Result<()> {
        let source = PathBuf::from("/source/workspace");
        let destination = Path::new("/destination/workspace");
        let user = json!({"type":"user","cwd":source,"sessionId":THREAD,
            "message":{"role":"user","content":"Saved prompt"}});
        let rollout = format!("{user}\n");
        let manifest = Import {
            thread: crate::claude_store::thread_id(THREAD),
            provider: "anthropic".into(),
            source: source.clone(),
            rollout: part(rollout.as_bytes()),
            checkpoints: Vec::new(),
            images: Vec::new(),
            claude_workspace_aliases: BTreeMap::new(),
        };
        let mut output = Vec::new();
        copy_claude_rollout(rollout.as_bytes(), &manifest, Some(destination), &mut output)?;
        let row: Value = serde_json::from_slice(&output)?;
        assert_eq!(row["cwd"], json!(destination));
        assert_eq!(row["sessionId"], THREAD);
        assert_eq!(row["message"], user["message"]);

        let mut wrong_workspace = user.clone();
        wrong_workspace["cwd"] = json!("/source/workspace/../another");
        let mut wrong_session = user.clone();
        wrong_session["sessionId"] = json!("fcde1f5b-d8a7-47c3-8e88-9ab300f231fc");
        let mut unidentified = user;
        unidentified.as_object_mut().unwrap().remove("sessionId");
        for row in [wrong_workspace, wrong_session, unidentified] {
            let mut checkpoint = json!({"id":"turn","records":[row.clone()]});
            assert!(move_claude_checkpoint(&mut checkpoint, &manifest, Some(destination)).is_err());
            assert!(copy_claude_rollout(format!("{row}\n").as_bytes(), &manifest, None, io::sink()).is_err());
        }
        Ok(())
    }

    #[test]
    fn claude_move_resumes_history_with_an_older_directory_and_a_verified_alias() -> io::Result<()> {
        let old = json!({"type":"user","cwd":"/former/workspace","sessionId":THREAD});
        let current = json!({"type":"assistant","cwd":"/temporary/alias/tools","sessionId":THREAD});
        let input = format!("{old}\n\n{current}\n");
        let manifest = Import {
            thread: crate::claude_store::thread_id(THREAD),
            provider: "anthropic".into(),
            source: "/source/workspace".into(),
            rollout: part(input.as_bytes()),
            checkpoints: Vec::new(),
            images: Vec::new(),
            claude_workspace_aliases: BTreeMap::from([
                ("/temporary/alias/tools".into(), "/source/workspace/tools".into()),
            ]),
        };
        let mut output = Vec::new();
        copy_claude_rollout(input.as_bytes(), &manifest, Some(Path::new("/destination/workspace")), &mut output)?;
        let rows = BufReader::new(output.as_slice()).lines()
            .map(|line| serde_json::from_str::<Value>(&line?).map_err(io::Error::other))
            .collect::<io::Result<Vec<_>>>()?;
        assert_eq!(rows[0]["cwd"], "/destination/workspace");
        assert_eq!(rows[1]["cwd"], "/destination/workspace/tools");
        assert!(rows.iter().all(|row| row["sessionId"] == THREAD));
        Ok(())
    }

    #[test]
    fn owner_scope_is_required_and_only_private_staging_changes() -> io::Result<()> {
        let scratch = Scratch::new()?;
        let workspace = scratch.0.join("destination");
        let profile = scratch.0.join("codex");
        fs::create_dir(&workspace)?;
        fs::create_dir(&profile)?;
        let socket = scratch.0.join("owner.sock");
        let _owner = DesktopBridge::bind_for_workspace(&socket, workspace.clone(), |_| {
            panic!("staging must not dispatch to the provider")
        })?;
        let Reply::Hello { engine } = call(
            &socket,
            Operation::OwnerHello {
                workspace: workspace.clone(),
            },
        )?
        else {
            panic!("workspace owner did not report its epoch");
        };
        let fixture = Fixture::new(THREAD)?;
        let submit = |epoch: &str, scope: PathBuf| {
            stage_chat(
                &socket,
                epoch.into(),
                scope,
                fixture.manifest.clone(),
                &fixture.bytes()[..],
            )
        };
        assert_eq!(
            submit(&engine, scratch.0.join("another"))?,
            Reply::WrongWorkspace
        );
        assert_eq!(submit("stale", workspace.clone())?, Reply::EngineChanged);
        let inspection = scratch.0.join("inspect.sock");
        let _inspection = DesktopBridge::bind_for_managed_workspace(
            &inspection,
            workspace.clone(),
            |_| panic!("inspection-only owner must never stage a chat"),
            None,
            None,
        )?;
        assert_eq!(
            stage_chat(
                &inspection,
                engine.clone(),
                workspace.clone(),
                fixture.manifest.clone(),
                &[][..]
            )?,
            Reply::InspectionOnly
        );
        assert!(!socket.with_extension("chat-staging").exists());

        let Reply::ChatStaged { id } = submit(&engine, workspace.clone())? else {
            panic!("private staging failed");
        };
        let stage = socket.with_extension("chat-staging").join(&id);
        assert_eq!(fs::metadata(&stage)?.mode() & 0o777, 0o700);
        for (name, expected) in [
            ("rollout.jsonl", fixture.rollout),
            ("checkpoint-0.part", fixture.checkpoint),
            ("image-0", fixture.image),
        ] {
            let path = stage.join(name);
            assert_eq!(fs::metadata(&path)?.mode() & 0o777, 0o600);
            assert_eq!(fs::read(path)?, expected);
        }
        let ready: Value = serde_json::from_reader(File::open(stage.join("ready.json"))?)?;
        assert_eq!(ready["destination"], json!(workspace));
        assert_eq!(ready["manifest"]["thread"], THREAD);
        assert!(fs::read_dir(profile)?.next().is_none());
        assert!(fs::read_dir(&workspace)?.next().is_none());
        let cancel = || Operation::DiscardCodexChatStage {
            engine: engine.clone(),
            workspace: workspace.clone(),
            stage: id.clone(),
        };
        assert_eq!(call(&socket, cancel())?, Reply::Accepted);
        assert!(!stage.exists());
        assert_eq!(call(&socket, cancel())?, Reply::Accepted);
        Ok(())
    }

    #[test]
    fn confirmed_stage_survives_cancellation_on_the_local_owner() -> io::Result<()> {
        let scratch = Scratch::new()?;
        let workspace = scratch.0.join("destination");
        fs::create_dir(&workspace)?;
        let catalog = scratch.0.join("projects.json");
        fs::write(
            &catalog,
            serde_json::to_vec(&json!({
                "selected": workspace, "projects": [{ "folder": workspace, "name": "Destination" }],
            }))?,
        )?;
        let socket = scratch.0.join("owner.sock");
        let _owner = DesktopBridge::bind_for_local_chat_handoff(&socket, catalog.clone(), |_| {
            panic!("staging and confirming must not dispatch to the provider")
        })?;
        let engine = crate::desktop_bridge::chat_handoff::epoch(&socket, &workspace)?;
        let fixture = Fixture::new(THREAD)?;
        let Reply::ChatStaged { id } = stage_chat_from(
            &socket,
            engine.clone(),
            workspace.clone(),
            fixture.manifest.clone(),
            Some(SourceBinding {
                key: [0; 32],
                epoch: engine.clone(),
                destination_owner: "fixture".into(),
                destination_key: None,
                control: None,
            }),
            &fixture.bytes()[..],
        )?
        else {
            panic!("local desktop stage failed")
        };
        let confirm = || Operation::ConfirmCodexChatStage {
            engine: engine.clone(),
            workspace: workspace.clone(),
            stage: id.clone(),
        };
        assert_eq!(call(&socket, confirm())?, Reply::Accepted);
        assert_eq!(call(&socket, confirm())?, Reply::Accepted);
        assert!(matches!(
            call(
                &socket,
                Operation::DiscardCodexChatStage {
                    engine,
                    workspace: workspace.clone(),
                    stage: id.clone(),
                }
            )?,
            Reply::TransferFailed { .. }
        ));
        assert!(
            catalog
                .with_extension("chat-staging")
                .join(&id)
                .join("rollout.jsonl")
                .is_file()
        );
        let phone = scratch.0.join("phone.sock");
        let _phone = DesktopBridge::bind_for_project_catalog(&phone, catalog, |_| {
            panic!("the phone bridge must not dispatch chat imports")
        })?;
        let Reply::Hello { engine } = call(&phone, Operation::Hello)? else {
            panic!("phone bridge unavailable")
        };
        assert_eq!(
            stage_chat(
                &phone,
                engine,
                workspace,
                fixture.manifest.clone(),
                &fixture.bytes()[..]
            )?,
            Reply::Unavailable
        );
        Ok(())
    }

    #[test]
    fn invalid_snapshot_leaves_no_stage() -> io::Result<()> {
        let scratch = Scratch::new()?;
        let root = scratch.0.join("staging");
        let fixture = Fixture::new(THREAD)?;
        let mut data = fixture.bytes();
        data.pop();
        assert!(stage(&root, &fixture.manifest, &mut &data[..]).is_err());
        data.push(0);
        assert!(stage(&root, &fixture.manifest, &mut &data[..]).is_err());
        let wrong_chat = Fixture::new(SIBLING)?;
        assert!(stage(&root, &wrong_chat.manifest, &mut &wrong_chat.bytes()[..]).is_err());
        let mut wrong_source = fixture.manifest.clone();
        wrong_source.source = PathBuf::from("/other/workspace");
        assert!(stage(&root, &wrong_source, &mut &fixture.bytes()[..]).is_err());
        let mut missing_image = fixture.manifest.clone();
        missing_image.images.clear();
        assert!(stage(&root, &missing_image, &mut &fixture.bytes()[..]).is_err());
        let mut invalid_record = Fixture::new(THREAD)?;
        invalid_record.rollout.extend(b"null\n");
        invalid_record.manifest.rollout = part(&invalid_record.rollout);
        assert!(
            stage(
                &root,
                &invalid_record.manifest,
                &mut &invalid_record.bytes()[..]
            )
            .is_err()
        );
        let mut wrong_format = Fixture::new(THREAD)?;
        wrong_format.image = b"GIF89a supported format, wrong filename".to_vec();
        wrong_format.manifest.images[0].part = part(&wrong_format.image);
        assert!(
            stage(
                &root,
                &wrong_format.manifest,
                &mut &wrong_format.bytes()[..]
            )
            .is_err()
        );
        assert!(fs::read_dir(root)?.next().is_none());
        Ok(())
    }
}
