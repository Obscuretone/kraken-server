//! A verified import exposes the rollout only after its display data is durable.

use super::{MAX_RECORD, Ready, absolute, copy_claude_rollout, copy_part, file_references, invalid, managed_relative, move_claude_checkpoint, private_file, record};
use crate::codex_handoff_store::{Fences, ReleaseProof};
use crate::desktop_bridge::{Dispatcher, MAX_FRAME, Reply, uid};
use crate::workspace_file::{open_entry, open_workspace_directory};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs::{self, DirBuilder, File};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

pub(in crate::desktop_bridge) fn publish_chat(
    owner: &Dispatcher,
    stopped: &AtomicBool,
    engine: &str,
    workspace: &Path,
    stage: &str,
    proof: &ReleaseProof,
) -> Reply {
    if !owner.scope.can_receive_codex_chat() || stopped.load(Ordering::Acquire) {
        return Reply::Unavailable;
    }
    if !owner.scope.allows(workspace) {
        return Reply::WrongWorkspace;
    }
    if engine != owner.epoch {
        return Reply::EngineChanged;
    }
    if !crate::claude_store::is_uuid(stage) {
        return Reply::InvalidRequest;
    }
    let Ok(profile) = owner.handoff_profile(workspace, crate::claude_store::is_thread(&proof.receipt.transfer.thread)) else {
        return Reply::Unavailable;
    };
    publish(
        &owner.chat_staging.join(stage),
        &profile,
        workspace,
        stage,
        proof,
    )
    .map(|(thread, changed)| {
        if changed {
            owner.catalog_publications.fetch_add(1, Ordering::Release);
        }
        Reply::ChatPublished { thread }
    })
    .unwrap_or_else(|error| Reply::TransferFailed {
        message: error.to_string(),
    })
}

fn publish(
    stage_dir: &Path,
    profile: &Path,
    workspace: &Path,
    stage: &str,
    proof: &ReleaseProof,
) -> io::Result<(String, bool)> {
    let stage_files = lock_stage(stage_dir)?;
    private_part(&stage_files, "confirmed")?;
    let ready: Ready = read_json(&stage_files, "ready.json")?;
    let binding = ready
        .source
        .as_ref()
        .ok_or_else(|| invalid("This stage has no trusted source key."))?;
    proof.verify(&binding.key)?;
    let transfer = &proof.receipt.transfer;
    if ready.destination != workspace
        || transfer.destination_workspace != workspace
        || transfer.thread != ready.manifest.thread
        || transfer.provider != ready.manifest.provider
        || transfer.source_workspace != ready.manifest.source
        || transfer.id != stage
        || transfer.source_epoch != binding.epoch
        || transfer.destination_epoch != ready.destination_epoch
        || transfer.destination_owner != binding.destination_owner
        || transfer.destination_key != binding.destination_key
        || transfer.control != binding.control
        || transfer.manifest_sha256 != ready.manifest.digest()?
    {
        return Err(invalid(
            "The release does not match this staged chat and destination.",
        ));
    }
    let thread = &transfer.thread;
    let control_store = transfer.control.as_ref().map(|_| {
        if crate::claude_store::is_thread(thread) {
            crate::chat_control::for_chat(workspace, thread, true)?
                .ok_or_else(|| invalid("The destination could not open the chat's control state."))
        } else {
            crate::chat_control::Store::lock(profile, thread)
        }
    }).transpose()?;
    let fences = Fences::for_profile(profile);
    let _admission = fences.writer_lease(thread, true)?;
    let root = crate::engine::import_root(profile);
    secure_create(&root)?;
    let destination = root.join(thread);
    let receipt = root.join(format!(".published-{stage}"));
    if receipt.try_exists()? {
        let saved: ReleaseProof = read_json(&private_directory(&root)?, &format!(".published-{stage}"))?;
        if saved != *proof {
            return Err(invalid("The completed stage belongs to a different release."));
        }
        let rejoined = if let Some(previous) = &ready.previous_release
            && fences.released_to(thread)?.is_some_and(|record| record.transfer.id == *previous)
        {
            fences.rejoin(thread)?;
            true
        } else {
            false
        };
        remove_staged_parts(stage_dir, &stage_files, &ready);
        return Ok((thread.clone(), rejoined));
    }
    let current_release = returning(profile, thread, &transfer.source_workspace, &binding.key)?;
    if current_release != ready.previous_release {
        return Err(invalid("The previous release changed before publication."));
    }
    let returning = current_release.is_some();
    if returning
        && destination.try_exists()?
        && private_directory(&destination).and_then(|files| read_json::<ReleaseProof>(&files, "release.json")).ok().as_ref() != Some(proof)
    {
        // This profile imported the chat once before; keep that import as a record.
        fs::rename(&destination, root.join(format!(".returned-{thread}-{}", crate::claude_store::new_session_id()?)))?;
    }
    if !destination.try_exists()? {
        if !returning {
            refuse_existing_chat(profile, workspace, thread)?;
        }
        let temp = root.join(format!(
            ".pending-{}",
            crate::claude_store::new_session_id()?
        ));
        DirBuilder::new().mode(0o700).create(&temp)?;
        // Both paths are inside the same private directory and the thread lease excludes
        // other importers until the directory and its final rollout marker are durable.
        let result = prepare(&stage_files, &temp, &destination, &ready, proof).and_then(|()| {
            fs::rename(&temp, &destination)?;
            File::open(&root)?.sync_all()
        });
        if result.is_err() {
            let _ = fs::remove_dir_all(&temp);
        }
        result?;
    }
    let files = private_directory(&destination)?;
    if read_json::<ReleaseProof>(&files, "release.json")? != *proof {
        return Err(invalid(
            "The destination chat already belongs to a different import.",
        ));
    }
    if destination.join("published").try_exists()? {
        record_publication(&root, &receipt, proof)?;
        if returning {
            fences.rejoin(thread)?;
        }
        remove_staged_parts(stage_dir, &stage_files, &ready);
        return Ok((thread.clone(), true));
    }

    if let Some((store, control)) = control_store.as_ref().zip(transfer.control.as_ref()) {
        store.install(&control.after)?;
    }

    let rollout = destination.join("rollout.jsonl");
    let published = if let Some(session) = crate::claude_store::session_id(thread) {
        let path = claude_session_destination(profile, workspace, session)?;
        if returning && path.symlink_metadata().is_ok() && !same_file(&rollout, &path)? {
            let metadata = path.symlink_metadata()?;
            let previous = destination.join("previous-session.jsonl");
            if !metadata.is_file() || metadata.uid() != uid() || metadata.mode() & 0o022 != 0
                || previous.try_exists()?
            {
                return Err(invalid("The previous Claude session could not be verified."));
            }
            fs::rename(&path, &previous)?;
            files.sync_all()?;
        }
        path
    } else {
        let time = creation_time(private_part(&files, "rollout.jsonl")?)?;
        let year = format!("{:04}", time.year());
        let month = format!("{:02}", time.month());
        let day = format!("{:02}", time.day());
        let mut sessions = profile.join("sessions");
        create_sessions_dir(&sessions)?;
        for component in [year, month, day] {
            sessions.push(component);
            create_sessions_dir(&sessions)?;
        }
        let standard = sessions.join(format!("rollout-{}-{thread}.jsonl", time.strftime("%Y-%m-%dT%H-%M-%S")));
        if returning {
            // Use the path already indexed by the provider.
            set_aside_rollouts(profile, thread, &root, &rollout, &files)?.unwrap_or(standard)
        } else {
            standard
        }
    };
    if !same_file(&rollout, &published)? {
        if !returning { refuse_existing_chat(profile, workspace, thread)?; }
        fs::hard_link(&rollout, &published)?;
    }
    File::open(published.parent().ok_or_else(|| invalid("Invalid rollout path."))?)?.sync_all()?;
    private_file(&destination.join("published"))?.sync_all()?;
    files.sync_all()?;
    record_publication(&root, &receipt, proof)?;
    if returning {
        // Last, so an interrupted return stays fenced until a retry publishes it.
        fences.rejoin(thread)?;
    }
    remove_staged_parts(stage_dir, &stage_files, &ready);
    Ok((thread.clone(), true))
}

fn record_publication(root: &Path, receipt: &Path, proof: &ReleaseProof) -> io::Result<()> {
    let temporary = root.join(format!(".receipt-{}", crate::claude_store::new_session_id()?));
    let result = (|| {
        let mut file = private_file(&temporary)?;
        serde_json::to_writer(&mut file, proof)?;
        file.sync_all()?;
        fs::rename(&temporary, receipt)?;
        File::open(root)?.sync_all()
    })();
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result
}

/// A confirmed stage must survive retries, including a source fence whose reply was lost.
pub(in crate::desktop_bridge) fn update_stage(
    owner: &Dispatcher,
    engine: &str,
    workspace: &Path,
    stage: &str,
    confirm: bool,
) -> Reply {
    if !owner.scope.can_receive_codex_chat() {
        return Reply::Unavailable;
    }
    if !owner.scope.allows(workspace) {
        return Reply::WrongWorkspace;
    }
    if engine != owner.epoch {
        return Reply::EngineChanged;
    }
    if !crate::claude_store::is_uuid(stage) {
        return Reply::InvalidRequest;
    }
    let path = owner.chat_staging.join(stage);
    let update = || -> io::Result<()> {
        let files = match lock_stage(&path) {
            Ok(files) => files,
            Err(error) if !confirm && error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        let ready: Ready = match read_json(&files, "ready.json") {
            Ok(ready) => ready,
            Err(error) if !confirm && error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        if ready.destination != workspace {
            return Err(invalid("The saved stage belongs to a different workspace."));
        }
        let confirmed = path.join("confirmed");
        if confirm {
            if !confirmed.try_exists()? {
                let binding = ready.source.as_ref().ok_or_else(|| invalid("This stage has no trusted source key."))?;
                // Check the destination before the coordinator asks the current writer to release.
                let claude = crate::claude_store::session_id(&ready.manifest.thread);
                let profile = owner.handoff_profile(workspace, claude.is_some())?;
                if returning(&profile, &ready.manifest.thread, &ready.manifest.source, &binding.key)? != ready.previous_release {
                    return Err(invalid("The previous release changed before confirmation."));
                }
                if let Some(session) = claude {
                    claude_session_destination(&profile, workspace, session)?;
                } else {
                    let time = creation_time(private_part(&files, "rollout.jsonl")?)?;
                    check_publish_folders(&profile, &time)?;
                }
                if ready.previous_release.is_none() {
                    refuse_existing_chat(&profile, workspace, &ready.manifest.thread)?;
                }
                if binding.control.is_some() {
                    crate::chat_control::for_chat(workspace, &ready.manifest.thread, true)?
                        .ok_or_else(|| invalid("The destination could not open the chat's control state."))?.read()?;
                }
                private_file(&confirmed)?.sync_all()?;
            }
            return files.sync_all();
        }
        if confirmed.try_exists()? {
            return Err(invalid("This stage has been confirmed for release."));
        }
        fs::remove_dir_all(&path)?;
        File::open(&owner.chat_staging)?.sync_all()
    };
    update().map_or_else(
        |error| Reply::TransferFailed {
            message: error.to_string(),
        },
        |()| Reply::Accepted,
    )
}

/// The folders publication will write must be private to this account or not exist yet.
fn check_publish_folders(profile: &Path, time: &jiff::ZonedDateTime) -> io::Result<()> {
    let mut sessions = profile.join("sessions");
    let days = [format!("{:04}", time.year()), format!("{:02}", time.month()), format!("{:02}", time.day())];
    for component in std::iter::once(None).chain(days.iter().map(Some)) {
        if let Some(component) = component {
            sessions.push(component);
        }
        match fs::symlink_metadata(&sessions) {
            Ok(metadata) if !metadata.is_dir() || metadata.uid() != uid() || metadata.mode() & 0o022 != 0 => {
                return Err(io::Error::new(io::ErrorKind::PermissionDenied, format!(
                    "{} is writable by other accounts. Run chmod go-w on it, then try again.",
                    sessions.display(),
                )));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn lock_stage(path: &Path) -> io::Result<File> {
    let files = private_directory(path)?;
    if unsafe { libc::flock(files.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(files)
}

pub(in crate::desktop_bridge) fn is_published(profile: &Path, workspace: &Path, thread: &str, stage: &str) -> bool {
    let path = crate::engine::import_root(profile).join(thread);
    let Ok(directory) = private_directory(&path) else {
        return false;
    };
    private_part(&directory, "published").is_ok()
        && read_json::<ReleaseProof>(&directory, "release.json").is_ok_and(|proof| {
            let transfer = proof.receipt.transfer;
            transfer.thread == thread
                && transfer.id == stage
                && transfer.destination_workspace == workspace
        })
}

fn remove_staged_parts(path: &Path, directory: &File, ready: &Ready) {
    // Preserve ready.json to authenticate retries after dropping the duplicate data.
    let _ = fs::remove_file(path.join("rollout.jsonl"));
    for index in 0..ready.manifest.checkpoints.len() {
        let _ = fs::remove_file(path.join(format!("checkpoint-{index}.part")));
    }
    for index in 0..ready.manifest.images.len() {
        let _ = fs::remove_file(path.join(format!("image-{index}")));
    }
    let _ = directory.sync_all();
}

fn prepare(
    source: &File,
    temp: &Path,
    destination: &Path,
    ready: &Ready,
    proof: &ReleaseProof,
) -> io::Result<()> {
    let images = temp.join("images");
    let history = temp.join("history");
    secure_create(&images)?;
    secure_create(&history)?;
    let mut paths = BTreeMap::new();
    for (index, image) in ready.manifest.images.iter().enumerate() {
        if let Some(relative) = managed_relative(&ready.manifest.source, &image.source_path) {
            let file = private_part(source, &format!("image-{index}"))?;
            let target = crate::desktop_bridge::attachment::import(&ready.destination, relative, image.part.bytes, file)?;
            paths.insert(image.source_path.clone(), target);
            continue;
        }
        let suffix = image.extension()?;
        let name = format!("image-{index}.{suffix}");
        copy_part(
            &mut private_part(source, &format!("image-{index}"))?,
            &image.part,
            &images.join(&name),
        )?;
        paths.insert(
            image.source_path.clone(),
            destination.join("images").join(name),
        );
    }
    for (index, part) in ready.manifest.checkpoints.iter().enumerate() {
        let name = format!("checkpoint-{index}.part");
        let input = checked(source, &name, part)?;
        // ArchiveStore reads higher part numbers first, the same order as the source stream.
        let output = history.join(format!(
            "{:016x}.part",
            ready.manifest.checkpoints.len() - index
        ));
        rewrite_checkpoint(input, &output, ready, &paths)?;
    }
    let input = checked(source, "rollout.jsonl", &ready.manifest.rollout)?;
    let rollout = temp.join("rollout.jsonl");
    if crate::claude_store::is_thread(&ready.manifest.thread) {
        let output = private_file(&rollout)?;
        copy_claude_rollout(input, &ready.manifest, Some(&ready.destination), BufWriter::new(&output))?;
        output.sync_all()?;
    } else {
        rewrite_rollout(input, &rollout, ready, &paths)?;
        creation_time(File::open(rollout)?)?;
    }
    let mut receipt = private_file(&temp.join("release.json"))?;
    serde_json::to_writer(&mut receipt, proof)?;
    receipt.sync_all()?;
    for path in [&images, &history, temp] {
        File::open(path)?.sync_all()?;
    }
    Ok(())
}

fn creation_time(input: File) -> io::Result<jiff::ZonedDateTime> {
    let header: Value = serde_json::from_slice(&record(&mut BufReader::new(input), MAX_RECORD)?)?;
    let time: jiff::Timestamp = header["payload"]["timestamp"]
        .as_str()
        .ok_or_else(|| invalid("The selected rollout has no creation timestamp."))?
        .parse()
        .map_err(|_| invalid("The selected rollout has an invalid timestamp."))?;
    Ok(time.to_zoned_datetime(jiff::tz::TimeZone::UTC))
}

fn rewrite_rollout(
    input: File,
    output: &Path,
    ready: &Ready,
    images: &BTreeMap<PathBuf, PathBuf>,
) -> io::Result<()> {
    let mut reader = BufReader::new(input);
    let mut writer = BufWriter::new(private_file(output)?);
    let mut last_ordinal = None;
    loop {
        let line = record(&mut reader, MAX_RECORD)?;
        if line.is_empty() {
            break;
        }
        let mut row: Value = serde_json::from_slice(&line)?;
        last_ordinal = row["ordinal"].as_u64();
        match row["type"].as_str() {
            Some("session_meta" | "turn_context") => {
                remap_workspace_settings(&mut row["payload"], ready);
            }
            Some("world_state") => {
                let local = row.pointer_mut("/payload/state/environments/environments/local");
                if let Some(local) = local {
                    remap_workspace_settings(local, ready);
                }
            }
            Some("event_msg") if row["payload"]["type"] == "thread_settings_applied" => {
                if let Some(settings) = row["payload"].get_mut("thread_settings") {
                    remap_workspace_settings(settings, ready);
                }
            }
            Some("event_msg") if row["payload"]["type"] == "item_completed" => {
                remap_attachment_items(&mut row["payload"]["item"], images)?;
            }
            Some("response_item") if row["payload"]["type"] == "message" && row["payload"]["role"] == "user" => {
                remap_attachment_items(&mut row["payload"], images)?;
            }
            _ => {}
        }
        serde_json::to_writer(&mut writer, &row)?;
        writer.write_all(b"\n")?;
    }
    // Codex reads this as model context without adding a user-visible turn.
    let mut notice = json!({
        "timestamp": jiff::Timestamp::now().to_string(),
        "type": "response_item",
        "payload": {
            "type": "message",
            "role": "developer",
            "content": [{"type": "input_text", "text": crate::handoff::EXECUTION_MOVE_CONTEXT}]
        }
    });
    if let Some(ordinal) = last_ordinal {
        notice["ordinal"] = json!(ordinal.checked_add(1).ok_or_else(|| invalid("The chat history ordinal is too large."))?);
    }
    serde_json::to_writer(&mut writer, &notice)?;
    writer.write_all(b"\n")?;
    writer.flush()?;
    writer.get_ref().sync_all()
}

fn remap_workspace_settings(settings: &mut Value, ready: &Ready) {
    if let Some(cwd) = settings.get_mut("cwd") {
        remap_workspace(cwd, ready);
    }
    if let Some(roots) = settings
        .get_mut("runtime_workspace_roots")
        .and_then(Value::as_array_mut)
    {
        for root in roots {
            remap_workspace(root, ready);
        }
    }
}

fn remap_workspace(value: &mut Value, ready: &Ready) {
    if let Some(relative) = value
        .as_str()
        .and_then(|path| Path::new(path).strip_prefix(&ready.manifest.source).ok())
    {
        *value = if relative.as_os_str().is_empty() {
            json!(ready.destination)
        } else {
            json!(ready.destination.join(relative))
        };
    }
}

fn rewrite_checkpoint(
    input: File,
    output: &Path,
    ready: &Ready,
    images: &BTreeMap<PathBuf, PathBuf>,
) -> io::Result<()> {
    let mut reader = BufReader::new(input);
    let mut writer = BufWriter::new(private_file(output)?);
    loop {
        let header = record(&mut reader, 256)?;
        if header.is_empty() {
            break;
        }
        let (id, bytes) = std::str::from_utf8(&header)
            .ok()
            .and_then(|line| line.strip_suffix('\n'))
            .and_then(|line| line.split_once('\t'))
            .ok_or_else(|| invalid("Invalid staged transcript header."))?;
        let bytes = bytes
            .parse::<u64>()
            .ok()
            .filter(|length| *length <= MAX_RECORD)
            .ok_or_else(|| invalid("Invalid staged transcript size."))?;
        let mut bounded = (&mut reader).take(bytes);
        let mut turn: Value = serde_json::from_reader(&mut bounded)?;
        if bounded.limit() != 0 || turn["id"] != id {
            return Err(invalid("Invalid staged transcript turn."));
        }
        if crate::claude_store::is_thread(&ready.manifest.thread) {
            move_claude_checkpoint(&mut turn, &ready.manifest, Some(&ready.destination))?;
        } else {
            let items = turn["items"].as_array_mut().ok_or_else(|| invalid("Invalid staged transcript items."))?;
            for item in items {
                remap_attachment_items(item, images)?;
            }
        }
        let encoded = serde_json::to_vec(&turn)?;
        writeln!(writer, "{id}\t{}", encoded.len())?;
        writer.write_all(&encoded)?;
    }
    writer.flush()?;
    writer.get_ref().sync_all()
}

fn remap_attachment_items(item: &mut Value, paths: &BTreeMap<PathBuf, PathBuf>) -> io::Result<()> {
    for part in item
        .get_mut("content")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
    {
        let target = part["path"].as_str().and_then(|path| paths.get(Path::new(path)));
        if let Some(target) = target {
            part["path"] = json!(target);
        } else if matches!(part["type"].as_str(), Some("localImage" | "local_image")) {
            return Err(invalid("A chat image is missing from the staged manifest."));
        }
        if let Some((prompt, mut references)) = part["text"].as_str().and_then(file_references) {
            let mut changed = false;
            for reference in &mut references {
                if let Some(target) = paths.get(reference) {
                    reference.clone_from(target);
                    changed = true;
                }
            }
            if changed {
                let separator = if prompt.is_empty() { "" } else { "\n\n" };
                part["text"] = json!(format!("{prompt}{separator}Attached local files: {}", json!(references)));
            }
        }
    }
    Ok(())
}

fn private_directory(path: &Path) -> io::Result<File> {
    if !absolute(path) {
        return Err(invalid("Invalid import directory."));
    }
    let directory = open_workspace_directory(path)?;
    let metadata = directory.metadata()?;
    if metadata.uid() != uid() || metadata.mode() & 0o077 != 0 {
        return Err(super::super::denied());
    }
    Ok(directory)
}

fn secure_create(path: &Path) -> io::Result<()> {
    create_directory(path)?;
    private_directory(path).map(|_| ())
}

fn create_directory(path: &Path) -> io::Result<()> {
    match DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {
            File::open(
                path.parent()
                    .ok_or_else(|| invalid("Invalid parent directory."))?,
            )?
            .sync_all()?;
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    Ok(())
}

fn create_sessions_dir(path: &Path) -> io::Result<()> {
    create_directory(path)?;
    let directory = open_workspace_directory(path)?;
    let metadata = directory.metadata()?;
    if metadata.uid() != uid() || metadata.mode() & 0o022 != 0 {
        return Err(super::super::denied());
    }
    Ok(())
}

fn private_part(directory: &File, name: &str) -> io::Result<File> {
    let file = open_entry(directory, name.as_ref(), libc::O_NONBLOCK)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.uid() != uid() || metadata.mode() & 0o077 != 0 {
        return Err(super::super::denied());
    }
    Ok(file)
}

fn read_json<T: DeserializeOwned>(directory: &File, name: &str) -> io::Result<T> {
    let mut bytes = Vec::new();
    private_part(directory, name)?
        .take(MAX_FRAME + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_FRAME {
        return Err(invalid("Oversized staged import metadata."));
    }
    Ok(serde_json::from_slice(&bytes)?)
}

fn checked(directory: &File, name: &str, part: &super::Part) -> io::Result<File> {
    use sha2::{Digest, Sha256};
    use std::io::Seek;
    let mut file = private_part(directory, name)?;
    let mut digest = Sha256::new();
    if io::copy(&mut (&mut file).take(part.bytes + 1), &mut digest)? != part.bytes
        || <[u8; 32]>::from(digest.finalize()) != part.sha256
    {
        return Err(invalid("Staged chat data changed after verification."));
    }
    file.rewind()?;
    Ok(file)
}

fn same_file(expected: &Path, existing: &Path) -> io::Result<bool> {
    let expected = fs::symlink_metadata(expected)?;
    match fs::symlink_metadata(existing) {
        Ok(other) => {
            Ok(other.is_file() && other.dev() == expected.dev() && other.ino() == expected.ino())
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// A chat this profile released earlier, now coming back from the workspace it went to.
pub(super) fn returning(profile: &Path, thread: &str, source_workspace: &Path, source_key: &[u8; 32]) -> io::Result<Option<String>> {
    let Some(receipt) = Fences::for_profile(profile).released_to(thread)? else { return Ok(None) };
    if receipt.transfer.destination_workspace != source_workspace || receipt.transfer.destination_key.as_ref() != Some(source_key) {
        return Err(invalid("This chat can only return from the owner named in its previous release."));
    }
    Ok(Some(receipt.transfer.id))
}

/// Moves this profile's stale copies of a returning chat aside, keeping them, and
/// returns the first path Codex knew it by. A copy that already is `rollout` stays.
fn set_aside_rollouts(profile: &Path, thread: &str, root: &Path, rollout: &Path, files: &File) -> io::Result<Option<PathBuf>> {
    let ending = format!("-{thread}.jsonl");
    let mut stale = Vec::new();
    let mut directories = vec![(profile.join("sessions"), 0), (profile.join("archived_sessions"), 0)];
    while let Some((path, depth)) = directories.pop() {
        let entries = match fs::read_dir(&path) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        for entry in entries {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_file() && entry.file_name().to_str().is_some_and(|name| name.ends_with(&ending)) {
                stale.push(entry.path());
            } else if kind.is_dir() && depth < 4 {
                directories.push((entry.path(), depth + 1));
            }
        }
    }
    stale.sort();
    let resume = rollout.with_file_name("return-target.json");
    let target = match read_json::<Option<PathBuf>>(files, "return-target.json") {
        Ok(path) => path,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let target = stale.iter().find(|path| path.starts_with(profile.join("sessions"))).cloned();
            let record = private_file(&resume)?;
            serde_json::to_writer(&record, &target)?;
            record.sync_all()?;
            files.sync_all()?;
            target
        }
        Err(error) => return Err(error),
    };
    if let Some(target) = &target {
        if target.strip_prefix(profile.join("sessions")).is_err()
            || !target.file_name().and_then(|name| name.to_str()).is_some_and(|name| name.ends_with(&ending))
        {
            return Err(invalid("The previous rollout path could not be verified."));
        }
        open_workspace_directory(target.parent().ok_or_else(|| invalid("Invalid previous rollout path."))?)?;
    }
    let mut aside = None;
    for (index, path) in stale.into_iter().enumerate() {
        if same_file(rollout, &path)? {
            continue;
        }
        let archive = match &aside {
            Some(dir) => dir,
            None => {
                let dir = root.join(format!(".replaced-{thread}-{}", crate::claude_store::new_session_id()?));
                DirBuilder::new().mode(0o700).create(&dir)?;
                File::open(root)?.sync_all()?;
                aside.insert(dir)
            }
        };
        fs::rename(&path, archive.join(format!("{index}-{}", path.file_name().unwrap().to_string_lossy())))?;
        File::open(archive)?.sync_all()?;
        File::open(path.parent().ok_or_else(|| invalid("Invalid previous rollout path."))?)?.sync_all()?;
    }
    Ok(target)
}

fn claude_session_destination(profile: &Path, workspace: &Path, session: &str) -> io::Result<PathBuf> {
    let projects = profile.join("projects");
    create_sessions_dir(&projects)?;
    let directory = crate::claude_store::project_dir(&projects, workspace);
    create_sessions_dir(&directory)?;
    Ok(directory.join(format!("{session}.jsonl")))
}

pub(super) fn refuse_existing_chat(profile: &Path, workspace: &Path, thread: &str) -> io::Result<()> {
    if let Some(session) = crate::claude_store::session_id(thread) {
        let path = crate::claude_store::session_file(&profile.join("projects"), workspace, session);
        return match path.symlink_metadata() {
            Ok(_) => Err(invalid("The destination already has this Claude session.")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        };
    }
    let ending = format!("-{thread}.jsonl");
    let mut directories = vec![
        (profile.join("sessions"), 0),
        (profile.join("archived_sessions"), 0),
    ];
    while let Some((path, depth)) = directories.pop() {
        match fs::symlink_metadata(&path) {
            Ok(stat) if stat.is_dir() => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
            _ => return Err(invalid("Invalid Codex sessions directory.")),
        }
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            let name = entry.file_name();
            if name.to_str().is_some_and(|name| name.ends_with(&ending)) {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "The destination already has this Codex chat.",
                ));
            }
            let kind = entry.file_type()?;
            if kind.is_dir() && depth < 4 {
                directories.push((entry.path(), depth + 1));
            } else if kind.is_dir() || kind.is_symlink() {
                return Err(invalid("Unexpected directory layout in the Codex profile."));
            }
        }
    }
    Ok(())
}
