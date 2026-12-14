//! Attachment bytes are streamed over the authenticated workspace owner connection.

use super::{Dispatcher, Operation, Reply, Request, VERSION, connect_peer, read_frame, read_frame_from, write_frame};
use crate::workspace_file::{open_entry, open_workspace_directory, rename_exclusive};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::ffi::{CString, OsStr};
use std::fs::{File, OpenOptions};
use std::io::{self, BufReader, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const DIRECTORY: &str = ".kraken-attachments";
const MAX_BYTES: u64 = 32 * 1024 * 1024;
const BUFFER: usize = 128 * 1024;
const STREAM_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Deserialize, Serialize)]
#[serde(tag = "step", rename_all = "snake_case", deny_unknown_fields)]
pub enum Transfer {
    Upload { name: String, bytes: u64 },
    Download { path: PathBuf },
}

pub fn upload(
    socket: &Path,
    workspace: &Path,
    epoch: &str,
    path: &Path,
    progress: impl FnMut(u64, u64) -> io::Result<()>,
) -> io::Result<PathBuf> {
    let name = path.file_name().and_then(OsStr::to_str).filter(|name| valid_name(name))
        .ok_or_else(|| io::Error::other("An attachment needs a valid filename."))?;
    let file = OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(path)?;
    let metadata = file.metadata()?;
    let bytes = metadata.len();
    if !metadata.is_file() || bytes > size_limit(name.as_ref()) {
        return Err(io::Error::other("Choose a regular file up to 32 MiB or an image up to 10 MiB."));
    }
    upload_reader(socket, workspace, epoch, name, bytes, file, progress)
}

pub fn upload_reader(
    socket: &Path, workspace: &Path, epoch: &str, name: &str, bytes: u64,
    input: impl Read, mut progress: impl FnMut(u64, u64) -> io::Result<()>,
) -> io::Result<PathBuf> {
    if upload_size_limit(name).is_none_or(|limit| bytes > limit) {
        return Err(io::Error::other("Invalid or oversized attachment."));
    }
    let mut peer = connect(socket, workspace, epoch, Transfer::Upload { name: name.into(), bytes })?;
    match read_frame(&mut peer)? {
        Reply::Pending => (),
        reply => return Err(failure(reply)),
    }
    progress(0, bytes)?;
    let mut sent = 0;
    let mut digest = Sha256::new();
    copy(&mut input.take(bytes), &mut peer, |chunk| {
        digest.update(chunk);
        sent += chunk.len() as u64;
        progress(sent, bytes)
    })?;
    if sent != bytes {
        return Err(io::Error::other("The attachment changed size during upload."));
    }
    let expected = workspace.join(DIRECTORY).join(format!("{:x}", digest.finalize())).join(name);
    match read_frame(&mut peer)? {
        Reply::AttachmentStored { path } if path == expected => Ok(path),
        reply => Err(failure(reply)),
    }
}

pub fn download(socket: &Path, workspace: &Path, path: &Path) -> io::Result<Vec<u8>> {
    let path = path.strip_prefix(workspace).map_err(|_| io::Error::other("Attachment is outside the workspace."))?;
    let (digest, name) = managed_path(path)?;
    let Reply::Hello { engine } = super::call(socket, Operation::OwnerHello { workspace: workspace.into() })? else {
        return Err(io::Error::other("The attachment owner is unavailable."));
    };
    let mut peer = BufReader::new(connect(socket, workspace, &engine, Transfer::Download { path: path.into() })?);
    let bytes = match read_frame_from(&mut peer)? {
        Reply::AttachmentDownload { bytes } if bytes <= size_limit(name.as_ref()) => bytes,
        reply => return Err(failure(reply)),
    };
    let mut content = vec![0; bytes as usize];
    peer.read_exact(&mut content)?;
    if format!("{:x}", Sha256::digest(&content)) != digest {
        return Err(io::Error::other("The attachment failed its integrity check."));
    }
    Ok(content)
}

pub fn read_local(workspace: &Path, path: &Path) -> io::Result<Vec<u8>> {
    let relative = path.strip_prefix(workspace).map_err(|_| io::Error::other("Attachment is outside the workspace."))?;
    let (digest, name) = managed_path(relative)?;
    let limit = size_limit(name.as_ref());
    let mut content = Vec::new();
    open(workspace, relative)?.take(limit + 1).read_to_end(&mut content)?;
    if content.len() as u64 > limit || format!("{:x}", Sha256::digest(&content)) != digest {
        return Err(io::Error::other("The attachment failed its integrity check."));
    }
    Ok(content)
}

pub fn is_stored(workspace: &Path, path: &Path) -> bool {
    path.strip_prefix(workspace).is_ok_and(|relative| managed_path(relative).is_ok())
}

pub(crate) fn is_attachment_path(path: &Path) -> bool {
    let Some(root) = path.ancestors().nth(3) else { return false };
    path.is_absolute() && is_stored(root, path)
}

fn connect(socket: &Path, workspace: &Path, epoch: &str, transfer: Transfer) -> io::Result<UnixStream> {
    let mut peer = connect_peer(socket)?;
    peer.set_read_timeout(Some(STREAM_TIMEOUT))?;
    peer.set_write_timeout(Some(STREAM_TIMEOUT))?;
    write_frame(&mut peer, &Request {
        version: VERSION,
        operation: Operation::Attachment { engine: epoch.into(), workspace: workspace.into(), transfer },
    })?;
    Ok(peer)
}

pub(super) fn serve(
    peer: &mut UnixStream, owner: &Dispatcher, stopped: &AtomicBool,
    engine: &str, workspace: &Path, transfer: Transfer,
) {
    let reply = if !owner.scope.is_owner() || stopped.load(Ordering::Acquire) {
        Err(Reply::Unavailable)
    } else if !owner.scope.allows(workspace) {
        Err(Reply::WrongWorkspace)
    } else if engine != owner.epoch {
        Err(Reply::EngineChanged)
    } else {
        run(peer, workspace, transfer).map_err(|error| Reply::TransferFailed { message: error.to_string() })
    };
    match reply {
        Ok(Some(reply)) | Err(reply) => { let _ = write_frame(peer, &reply); }
        Ok(None) => (),
    }
}

fn run(peer: &mut UnixStream, workspace: &Path, transfer: Transfer) -> io::Result<Option<Reply>> {
    peer.set_read_timeout(Some(STREAM_TIMEOUT))?;
    peer.set_write_timeout(Some(STREAM_TIMEOUT))?;
    let workspace_dir = open_workspace_directory(workspace)?;
    match transfer {
        Transfer::Upload { name, bytes } => {
            if !valid_name(&name) || bytes > size_limit(name.as_ref()) {
                return Err(io::Error::other("Invalid attachment name or size."));
            }
            let root = directory(&workspace_dir, DIRECTORY, true)?;
            write_frame(peer, &Reply::Pending)?;
            let path = store(&root, &name, bytes, None, peer)?;
            Ok(Some(Reply::AttachmentStored { path: workspace.join(path) }))
        }
        Transfer::Download { path } => {
            let (digest, name) = managed_path(&path)?;
            let root = directory(&workspace_dir, DIRECTORY, false)?;
            let target = directory(&root, digest, false)?;
            let file = open_file(&target, name)?;
            let bytes = file.metadata()?.len();
            if bytes > size_limit(name.as_ref()) {
                return Err(io::Error::other("Attachment exceeds the download limit."));
            }
            write_frame(peer, &Reply::AttachmentDownload { bytes })?;
            io::copy(&mut file.take(bytes), peer)?;
            Ok(None)
        }
    }
}

fn store(root: &File, name: &str, bytes: u64, expected: Option<&str>, input: impl Read) -> io::Result<PathBuf> {
    let staging = CString::new(crate::claude_store::new_session_id()?)?;
    let result = (|| {
        let mut file = temporary(root, &staging)?;
        let mut digest = Sha256::new();
        let actual = copy(&mut input.take(bytes), &mut file, |chunk| { digest.update(chunk); Ok(()) })?;
        if actual != bytes {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        let digest = format!("{:x}", digest.finalize());
        if expected.is_some_and(|expected| expected != digest) {
            return Err(io::Error::other("The attachment failed its integrity check."));
        }
        file.sync_all()?;
        let target = directory(root, &digest, true)?;
        match rename_exclusive(root, &staging, &target, name.as_ref()) {
            Ok(()) => target.sync_all()?,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                let existing = open_file(&target, name)?;
                let mut current = Sha256::new();
                let read = io::copy(&mut existing.take(bytes + 1), &mut current)?;
                if read != bytes || format!("{:x}", current.finalize()) != digest {
                    return Err(io::Error::other("An existing attachment did not match the upload."));
                }
            }
            Err(error) => return Err(error),
        }
        root.sync_all()?;
        Ok(Path::new(DIRECTORY).join(digest).join(name))
    })();
    unsafe { libc::unlinkat(root.as_raw_fd(), staging.as_ptr(), 0) };
    result
}

pub(super) fn validate_destination(workspace: &Path) -> io::Result<()> {
    directory(&open_workspace_directory(workspace)?, DIRECTORY, true)?.sync_all()
}

pub fn upload_size_limit(name: &str) -> Option<u64> {
    valid_name(name).then(|| size_limit(name.as_ref()))
}

pub fn store_uploaded(workspace: &Path, name: &str, bytes: u64, input: File) -> io::Result<PathBuf> {
    if upload_size_limit(name).is_none_or(|limit| bytes > limit) {
        return Err(io::Error::other("Invalid attachment name or size."));
    }
    let root = directory(&open_workspace_directory(workspace)?, DIRECTORY, true)?;
    store(&root, name, bytes, None, input).map(|path| workspace.join(path))
}

pub(super) fn import(workspace: &Path, relative: &Path, bytes: u64, input: File) -> io::Result<PathBuf> {
    let (digest, name) = managed_path(relative)?;
    if bytes > size_limit(name.as_ref()) {
        return Err(io::Error::other("Attachment exceeds the transfer limit."));
    }
    let root = directory(&open_workspace_directory(workspace)?, DIRECTORY, true)?;
    store(&root, name, bytes, Some(digest), input).map(|path| workspace.join(path))
}

pub(super) fn open(workspace: &Path, relative: &Path) -> io::Result<File> {
    let (digest, name) = managed_path(relative)?;
    let root = directory(&open_workspace_directory(workspace)?, DIRECTORY, false)?;
    open_file(&directory(&root, digest, false)?, name)
}

pub(super) fn size_limit(name: &Path) -> u64 {
    if crate::workspace_file::is_image_path(name) { crate::workspace_file::IMAGE_PREVIEW_LIMIT } else { MAX_BYTES }
}

fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 255 && name != "." && name != ".."
        && !name.contains(['/', '\\']) && !name.chars().any(char::is_control)
}

pub(crate) fn managed_path(path: &Path) -> io::Result<(&str, &str)> {
    let mut entries = path.components();
    let (Some(Component::Normal(root)), Some(Component::Normal(digest)), Some(Component::Normal(name)), None) =
        (entries.next(), entries.next(), entries.next(), entries.next()) else {
        return Err(io::Error::other("Invalid attachment path."));
    };
    let (digest, name) = (digest.to_str().unwrap_or_default(), name.to_str().unwrap_or_default());
    if root != DIRECTORY || digest.len() != 64 || !digest.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')) || !valid_name(name) {
        return Err(io::Error::other("Invalid attachment path."));
    }
    Ok((digest, name))
}

fn directory(parent: &File, name: &str, create: bool) -> io::Result<File> {
    if create {
        let name = CString::new(name)?;
        if unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o700) } != 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::AlreadyExists { return Err(error); }
        }
    }
    let dir = open_entry(parent, name.as_ref(), libc::O_DIRECTORY)?;
    let metadata = dir.metadata()?;
    if metadata.uid() != super::uid() || metadata.mode() & 0o077 != 0 {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "Attachment directories must be private."));
    }
    Ok(dir)
}

fn open_file(parent: &File, name: &str) -> io::Result<File> {
    let file = open_entry(parent, name.as_ref(), libc::O_NONBLOCK)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.uid() != super::uid() || metadata.mode() & 0o077 != 0 {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "Attachments must be private regular files."));
    }
    Ok(file)
}

fn temporary(root: &File, name: &CString) -> io::Result<File> {
    let descriptor = unsafe {
        libc::openat(root.as_raw_fd(), name.as_ptr(), libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC, 0o600)
    };
    if descriptor < 0 { return Err(io::Error::last_os_error()); }
    Ok(unsafe { File::from_raw_fd(descriptor) })
}

fn copy(input: &mut impl Read, output: &mut impl Write, mut wrote: impl FnMut(&[u8]) -> io::Result<()>) -> io::Result<u64> {
    let mut buffer = vec![0; BUFFER];
    let mut total = 0;
    loop {
        let count = input.read(&mut buffer)?;
        if count == 0 { return Ok(total); }
        output.write_all(&buffer[..count])?;
        wrote(&buffer[..count])?;
        total += count as u64;
    }
}

fn failure(reply: Reply) -> io::Error {
    io::Error::other(match reply {
        Reply::TransferFailed { message } => message,
        Reply::WrongWorkspace => "The attachment owner does not serve this workspace.".into(),
        Reply::EngineChanged => "The attachment owner changed. Try again.".into(),
        _ => "The owner could not transfer the attachment. Check the connection and owner version.".into(),
    })
}
