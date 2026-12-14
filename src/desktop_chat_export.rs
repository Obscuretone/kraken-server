use super::{
    Image, Import, Part, STREAM_TIMEOUT, absolute, claude_workspace_aliases, invalid, verify_checkpoint,
    verify_image, verify_rollout,
};
use super::managed_relative;
use crate::desktop_bridge::{
    Dispatcher, HISTORY_TIMEOUT, Operation, Reply, Request, VERSION, connect_peer, dispatch_reply,
    error_reply, peer_connected, read_frame_from, write_frame,
};
use crate::engine::{Action, history_archive::ArchiveStore};
use crate::workspace_file::{open_entry, open_workspace_directory};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{self, BufReader, Read, Seek};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;

#[path = "codex_rollout_images.rs"]
mod embedded;

/// Source paths come from the active workspace owner's verified thread/read.
pub struct Source {
    pub(crate) thread: String,
    pub(crate) workspace: PathBuf,
    pub(crate) profile: PathBuf,
    pub(crate) rollout: PathBuf,
    pub(crate) provider: String,
    pub(crate) archive: ArchiveStore,
}

pub struct Export {
    pub manifest: Import,
    stream: io::Take<BufReader<UnixStream>>,
}

impl Read for Export {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.stream.read(bytes)
    }
}

pub fn export_chat(
    socket: &Path,
    engine: String,
    workspace: PathBuf,
    thread: String,
) -> io::Result<Export> {
    let mut stream = connect_peer(socket)?;
    stream.set_read_timeout(Some(STREAM_TIMEOUT))?;
    write_frame(
        &mut stream,
        &Request {
            version: VERSION,
            operation: Operation::ExportCodexChat {
                engine,
                workspace,
                thread,
            },
        },
    )?;
    let mut reader = BufReader::new(stream);
    let manifest = match read_frame_from(&mut reader)? {
        Reply::ChatExport { manifest } => manifest,
        Reply::TransferFailed { message } => return Err(io::Error::other(message)),
        reply => {
            return Err(io::Error::other(format!(
                "Cannot export this chat ({reply:?})."
            )));
        }
    };
    let bytes = manifest.validate()?;
    Ok(Export {
        manifest,
        stream: reader.take(bytes),
    })
}

pub(in crate::desktop_bridge) fn serve_export(
    stream: &mut UnixStream,
    owner: &Dispatcher,
    stopped: &AtomicBool,
    engine: &str,
    workspace: PathBuf,
    thread: String,
) {
    let result = prepare(owner, stopped, engine, workspace, thread).and_then(|source| {
        Snapshot::open(source).map_err(|error| Reply::TransferFailed {
            message: error.to_string(),
        })
    });
    match result {
        Ok(snapshot) if !stopped.load(Ordering::Acquire) && peer_connected(stream) => {
            let _ = snapshot.send(stream);
        }
        Ok(_) => {}
        Err(reply) => {
            let _ = write_frame(stream, &reply);
        }
    }
}

fn prepare(
    owner: &Dispatcher,
    stopped: &AtomicBool,
    engine: &str,
    workspace: PathBuf,
    thread: String,
) -> Result<Source, Reply> {
    if !owner.scope.can_release_codex_chat() || stopped.load(Ordering::Acquire) {
        return Err(Reply::Unavailable);
    }
    if !owner.scope.allows(&workspace) {
        return Err(Reply::WrongWorkspace);
    }
    if engine != owner.epoch {
        return Err(Reply::EngineChanged);
    }
    let (reply, result) = mpsc::channel();
    (owner.dispatch)(Action::PrepareCodexChatExport {
        thread,
        workspace,
        reply,
    })
    .map_err(dispatch_reply)?;
    result
        .recv_timeout(HISTORY_TIMEOUT)
        .map_err(|_| Reply::Unavailable)?
        .map_err(error_reply)
}

struct Snapshot {
    manifest: Import,
    rollout: File,
    parts: Vec<SnapshotPart>,
}

enum SnapshotPart {
    File(File, u64),
    Embedded(embedded::EmbeddedImage),
}

pub(crate) fn snapshot_digest(source: Source) -> io::Result<[u8; 32]> {
    Snapshot::open(source)?.manifest.digest()
}

impl Snapshot {
    fn open(source: Source) -> io::Result<Self> {
        let Source {
            thread,
            workspace,
            profile,
            rollout,
            provider,
            archive,
        } = source;
        let name = rollout
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        let claude = crate::claude_store::session_id(&thread);
        let roots = if let Some(session) = claude {
            let projects = profile.join("projects");
            if rollout != crate::claude_store::session_file(&projects, &workspace, session) {
                return Err(invalid("The selected chat is outside this Claude workspace."));
            }
            vec![projects]
        } else {
            if !name.starts_with("rollout-") || !name.ends_with(&format!("-{thread}.jsonl")) {
                return Err(invalid("The selected Codex rollout has the wrong identity."));
            }
            vec![profile.join("sessions"), profile.join("archived_sessions")]
        };
        let root = roots.iter().find(|root| rollout.starts_with(root))
            .ok_or_else(|| invalid("The selected chat is outside its owner profile."))?;
        let mut parts = Vec::new();
        let mut remaining = super::MAX_BYTES;
        let mut rollout = open_scoped(root, &rollout)?;
        if claude.is_some() && rollout.metadata()?.mode() & 0o022 != 0 {
            return Err(invalid("The selected Claude session is writable by another account."));
        }
        let part = describe(&mut rollout, &mut remaining)?;
        let aliases = if claude.is_some() {
            let aliases = claude_workspace_aliases((&mut rollout).take(part.bytes), &workspace)?;
            rollout.rewind()?;
            aliases
        } else {
            BTreeMap::new()
        };
        let mut manifest = Import {
            thread,
            source: workspace,
            provider,
            rollout: part,
            checkpoints: Vec::new(),
            images: Vec::new(),
            claude_workspace_aliases: aliases,
        };
        let mut references = BTreeSet::new();
        verify_rollout(
            (&mut rollout).take(manifest.rollout.bytes),
            &manifest,
            &mut references,
        )?;
        let checkpoints = archive.files(&manifest.thread)?;
        if checkpoints.len() > super::MAX_PARTS {
            return Err(invalid("Too many saved transcript checkpoints."));
        }
        for path in checkpoints {
            let parent = path
                .parent()
                .ok_or_else(|| invalid("Invalid transcript checkpoint path."))?;
            let mut file = open_scoped(parent, &path)?;
            let part = describe(&mut file, &mut remaining)?;
            verify_checkpoint((&mut file).take(part.bytes), &manifest, &mut references)?;
            parts.push(SnapshotPart::File(file, part.bytes));
            manifest.checkpoints.push(part);
        }
        if references.len().saturating_add(manifest.checkpoints.len()) > super::MAX_PARTS {
            return Err(invalid("Too many selected chat parts."));
        }
        let imported = crate::engine::import_root(&profile)
            .join(&manifest.thread)
            .join("images");
        let mut attachments = Vec::with_capacity(references.len());
        let mut needed = BTreeSet::new();
        for path in references {
            if let Some(relative) = managed_relative(&manifest.source, &path) {
                let file = crate::desktop_bridge::attachment::open(&manifest.source, relative)?;
                attachments.push((path, Some(file)));
                continue;
            }
            let root = [&imported, &manifest.source]
                .into_iter()
                .find(|root| path.starts_with(root));
            let file = match root.map(|root| open_scoped(root, &path)) {
                Some(Ok(file)) => Some(file),
                Some(Err(error)) if error.kind() != io::ErrorKind::NotFound => return Err(error),
                _ => {
                    needed.insert(path.clone());
                    None
                }
            };
            attachments.push((path, file));
        }
        let mut embedded = embedded::find(
            &mut rollout,
            manifest.rollout.bytes,
            &manifest.thread,
            &needed,
        )?;
        for (path, file) in attachments {
            if managed_relative(&manifest.source, &path).is_some() {
                let mut file = file.ok_or_else(|| invalid("A saved attachment is missing."))?;
                let part = describe(&mut file, &mut remaining)?;
                parts.push(SnapshotPart::File(file, part.bytes));
                manifest.images.push(Image { source_path: path, part, stored_extension: None });
                continue;
            }
            let suffix = path
                .extension()
                .and_then(|suffix| suffix.to_str())
                .ok_or_else(|| invalid("Unsupported chat image filename."))?;
            let (part, stored_extension) = if let Some(mut file) = file {
                let part = describe(&mut file, &mut remaining)?;
                verify_image(&mut file, suffix)?;
                parts.push(SnapshotPart::File(file, part.bytes));
                (part, None)
            } else {
                let image = embedded.remove(&path).ok_or_else(|| invalid("The selected chat does not contain a verified copy of an unavailable image."))?;
                remaining = remaining
                    .checked_sub(image.part.bytes)
                    .ok_or_else(|| invalid("Invalid size for selected chat data."))?;
                let part = image.part.clone();
                let extension = (!suffix.eq_ignore_ascii_case(image.extension)
                    && !(image.extension == "jpg" && suffix.eq_ignore_ascii_case("jpeg")))
                .then(|| image.extension.to_owned());
                parts.push(SnapshotPart::Embedded(image));
                (part, extension)
            };
            manifest.images.push(Image {
                source_path: path,
                part,
                stored_extension,
            });
        }
        manifest.validate()?;
        Ok(Self {
            manifest,
            rollout,
            parts,
        })
    }

    fn send(mut self, stream: &mut UnixStream) -> io::Result<()> {
        stream.set_write_timeout(Some(STREAM_TIMEOUT))?;
        let rollout_bytes = self.manifest.rollout.bytes;
        write_frame(
            stream,
            &Reply::ChatExport {
                manifest: self.manifest,
            },
        )?;
        send_file(&mut self.rollout, rollout_bytes, stream)?;
        for part in self.parts {
            match part {
                SnapshotPart::File(mut file, bytes) => send_file(&mut file, bytes, stream)?,
                SnapshotPart::Embedded(image) => {
                    use std::io::Write;
                    stream.write_all(&image.bytes(&mut self.rollout)?)?;
                }
            }
        }
        Ok(())
    }
}

fn send_file(file: &mut File, bytes: u64, stream: &mut UnixStream) -> io::Result<()> {
    file.rewind()?;
    if io::copy(&mut file.take(bytes), stream)? != bytes {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(())
}

fn open_scoped(root: &Path, path: &Path) -> io::Result<File> {
    if !absolute(root) || !absolute(path) {
        return Err(invalid("Invalid path for a selected chat part."));
    }
    let relative = path
        .strip_prefix(root)
        .map_err(|_| invalid("A selected chat part is outside its authorized directory."))?;
    let mut entries = relative.iter();
    let name = entries
        .next_back()
        .ok_or_else(|| invalid("Expected a selected chat file."))?;
    let mut dir = open_workspace_directory(root)?;
    for component in entries {
        dir = open_entry(&dir, component, libc::O_DIRECTORY)?;
    }
    let file = open_entry(&dir, name, libc::O_NONBLOCK)?;
    let stat = file.metadata()?;
    if !stat.is_file() || stat.uid() != crate::desktop_bridge::uid() {
        return Err(invalid(
            "Expected a regular file owned by the workspace owner.",
        ));
    }
    Ok(file)
}

fn describe(file: &mut File, remaining: &mut u64) -> io::Result<Part> {
    let bytes = file.metadata()?.len();
    *remaining = remaining
        .checked_sub(bytes)
        .ok_or_else(|| invalid("Invalid size for selected chat data."))?;
    let mut digest = Sha256::new();
    if io::copy(&mut (&mut *file).take(bytes), &mut digest)? != bytes {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    file.rewind()?;
    Ok(Part {
        bytes,
        sha256: digest.finalize().into(),
    })
}
