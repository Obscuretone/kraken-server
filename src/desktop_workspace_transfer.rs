use super::{
    Dispatcher, Operation, Reply, Request as BridgeRequest, VERSION, WorkspaceScope, connect_peer,
    peer_connected, read_frame, read_frame_from, write_frame,
};
use crate::git_view::workspace_transfer::{self, Destination, Preview};
use serde::{Deserialize, Serialize};
use std::io::{self, BufReader, Read};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const PREPARATION_TIMEOUT: Duration = Duration::from_secs(180);
const STREAM_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Deserialize, Serialize)]
#[serde(tag = "step", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    Inspect,
    Prepare { selected: Vec<String> },
    CheckDestination { name: String },
    CheckReceipt { name: String, id: String },
    OpenPublished { name: String, id: String },
    Receive { name: String, id: String },
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Confirm {
    id: String,
}

pub(super) fn serve(
    stream: &mut UnixStream,
    dispatcher: &Dispatcher,
    stopped: &AtomicBool,
    engine: &str,
    workspace: &Path,
    request: Request,
) -> Reply {
    if !dispatcher.scope.is_owner() || stopped.load(Ordering::Acquire) {
        return Reply::Unavailable;
    }
    if !dispatcher.scope.allows(workspace) {
        return Reply::WrongWorkspace;
    }
    if engine != dispatcher.epoch {
        return Reply::EngineChanged;
    }
    let result = match request {
        Request::OpenPublished { name, id } => open_published(dispatcher, workspace, &name, &id),
        request => run(stream, workspace, request, stopped),
    };
    result.unwrap_or_else(|error| Reply::TransferFailed {
        message: error.to_string(),
    })
}

fn open_published(
    dispatcher: &Dispatcher,
    workspace: &Path,
    name: &str,
    id: &str,
) -> io::Result<Reply> {
    let WorkspaceScope::Owner(_, Some(open)) = &dispatcher.scope else {
        return Ok(Reply::Unavailable);
    };
    let destination = Destination::open(workspace, name)?;
    if !destination.already_published(id)? {
        return Ok(Reply::UnknownRequest);
    }
    let path = destination.path();
    let socket = open(&path)?;
    Ok(Reply::TransferOwner { path, socket })
}

fn run(
    stream: &mut UnixStream,
    workspace: &Path,
    request: Request,
    stopped: &AtomicBool,
) -> io::Result<Reply> {
    stream.set_read_timeout(Some(PREPARATION_TIMEOUT))?;
    stream.set_write_timeout(Some(STREAM_TIMEOUT))?;
    match request {
        Request::OpenPublished { .. } => Ok(Reply::InvalidRequest),
        Request::Inspect => Ok(Reply::TransferPreview {
            preview: workspace_transfer::inspect(workspace)?,
            id: None,
            bytes: 0,
        }),
        Request::CheckDestination { name } => {
            let destination = Destination::open(workspace, &name)?;
            Ok(Reply::TransferDestination {
                path: destination.path(),
                occupied: destination.occupied()?,
            })
        }
        Request::CheckReceipt { name, id } => {
            let destination = Destination::open(workspace, &name)?;
            if destination.already_published(&id)? {
                Ok(Reply::TransferPublished {
                    path: destination.path(),
                })
            } else {
                Ok(Reply::UnknownRequest)
            }
        }
        Request::Prepare { selected } => {
            let snapshot = workspace_transfer::prepare(workspace, &selected)?;
            let id = snapshot.id();
            write_frame(
                stream,
                &Reply::TransferPreview {
                    preview: snapshot.preview().clone(),
                    id: Some(id.clone()),
                    bytes: snapshot.wire_len(),
                },
            )?;
            await_confirmation(stream, &id, stopped)?;
            snapshot.write_to(stream)?;
            Ok(Reply::Accepted)
        }
        Request::Receive { name, id } => {
            let destination = Destination::open(workspace, &name)?;
            if destination.already_published(&id)? {
                return Ok(Reply::TransferPublished {
                    path: destination.path(),
                });
            }
            write_frame(stream, &Reply::Pending)?;
            stream.set_read_timeout(Some(STREAM_TIMEOUT))?;
            let staged = destination.stage(&id, stream)?;
            write_frame(stream, &Reply::Accepted)?;
            stream.set_read_timeout(Some(PREPARATION_TIMEOUT))?;
            await_confirmation(stream, &id, stopped)?;
            Ok(Reply::TransferPublished {
                path: staged
                    .publish(|| !stopped.load(Ordering::Acquire) && peer_connected(stream))?,
            })
        }
    }
}

fn await_confirmation(stream: &mut UnixStream, id: &str, stopped: &AtomicBool) -> io::Result<()> {
    let confirm: Confirm = read_frame(stream)?;
    if confirm.id == id && !stopped.load(Ordering::Acquire) && peer_connected(stream) {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "Workspace transfer cancelled.",
        ))
    }
}

pub struct Owner<'a> {
    pub socket: &'a Path,
    pub workspace: &'a Path,
    pub engine: &'a str,
}

impl Owner<'_> {
    pub fn inspect(&self) -> io::Result<Preview> {
        let mut stream = self.start(Request::Inspect)?;
        match read_frame(&mut stream)? {
            Reply::TransferPreview { preview, .. } => Ok(preview),
            reply => Err(failure(reply)),
        }
    }

    pub fn check_destination(&self, name: &str) -> io::Result<(PathBuf, bool)> {
        let mut stream = self.start(Request::CheckDestination { name: name.into() })?;
        match read_frame(&mut stream)? {
            Reply::TransferDestination { path, occupied } => Ok((path, occupied)),
            reply => Err(failure(reply)),
        }
    }

    pub fn prepare(&self, selected: Vec<String>) -> io::Result<Export> {
        let mut stream = BufReader::new(self.start(Request::Prepare { selected })?);
        match read_frame_from(&mut stream)? {
            Reply::TransferPreview {
                preview,
                id: Some(id),
                bytes,
            } => Ok(Export {
                stream,
                preview,
                id,
                bytes,
            }),
            reply => Err(failure(reply)),
        }
    }

    pub fn published(&self, name: &str, id: &str) -> io::Result<Option<PathBuf>> {
        let mut stream = self.start(Request::CheckReceipt {
            name: name.into(),
            id: id.into(),
        })?;
        match read_frame(&mut stream)? {
            Reply::TransferPublished { path } => Ok(Some(path)),
            Reply::UnknownRequest => Ok(None),
            reply => Err(failure(reply)),
        }
    }

    pub fn open_published(&self, name: &str, id: &str) -> io::Result<(PathBuf, PathBuf)> {
        let mut stream = self.start(Request::OpenPublished {
            name: name.into(),
            id: id.into(),
        })?;
        match read_frame(&mut stream)? {
            Reply::TransferOwner { path, socket } => Ok((path, socket)),
            reply => Err(failure(reply)),
        }
    }

    pub fn stage_local(
        &self,
        name: &str,
        snapshot: &workspace_transfer::Prepared,
    ) -> io::Result<Verified> {
        self.receive(name, snapshot.id(), |peer| snapshot.write_to(peer))
    }

    fn receive(
        &self,
        name: &str,
        id: String,
        send: impl FnOnce(&mut UnixStream) -> io::Result<()>,
    ) -> io::Result<Verified> {
        let mut target = self.start(Request::Receive {
            name: name.into(),
            id: id.clone(),
        })?;
        match read_frame(&mut target)? {
            Reply::TransferPublished { path } => return Ok(Verified::Published(path)),
            Reply::Pending => {}
            reply => return Err(failure(reply)),
        }
        send(&mut target)?;
        match read_frame(&mut target)? {
            Reply::Accepted => Ok(Verified::Staged { stream: target, id }),
            reply => Err(failure(reply)),
        }
    }

    fn start(&self, transfer: Request) -> io::Result<UnixStream> {
        let mut stream = connect_peer(self.socket)?;
        stream.set_read_timeout(Some(PREPARATION_TIMEOUT))?;
        stream.set_write_timeout(Some(STREAM_TIMEOUT))?;
        write_frame(
            &mut stream,
            &BridgeRequest {
                version: VERSION,
                operation: Operation::WorkspaceTransfer {
                    engine: self.engine.into(),
                    workspace: self.workspace.to_owned(),
                    transfer,
                },
            },
        )?;
        Ok(stream)
    }
}

pub struct Export {
    stream: BufReader<UnixStream>,
    pub preview: Preview,
    id: String,
    bytes: u64,
}

impl Export {
    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn stage(self, destination: &Owner<'_>, name: &str) -> io::Result<Verified> {
        let Self {
            mut stream,
            id,
            bytes,
            ..
        } = self;
        destination.receive(name, id.clone(), |target| {
            write_frame(stream.get_mut(), &Confirm { id })?;
            stream.get_ref().set_read_timeout(Some(STREAM_TIMEOUT))?;
            if io::copy(&mut stream.take(bytes), target)? != bytes {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "The source disconnected during transfer.",
                ));
            }
            Ok(())
        })
    }
}

pub enum Verified {
    Staged { stream: UnixStream, id: String },
    Published(PathBuf),
}

impl Verified {
    pub fn publish(self) -> io::Result<PathBuf> {
        match self {
            Self::Published(path) => Ok(path),
            Self::Staged { mut stream, id } => {
                write_frame(&mut stream, &Confirm { id })?;
                match read_frame(&mut stream)? {
                    Reply::TransferPublished { path } => Ok(path),
                    reply => Err(failure(reply)),
                }
            }
        }
    }
}

fn failure(reply: Reply) -> io::Error {
    let message = match reply {
        Reply::TransferFailed { message } => message,
        Reply::WrongWorkspace => "This owner does not serve the requested workspace.".into(),
        Reply::EngineChanged => "The workspace owner changed. Refresh the preview.".into(),
        Reply::Busy => "The workspace owner is busy.".into(),
        _ => "The workspace owner did not accept the transfer.".into(),
    };
    io::Error::other(message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop_bridge::{DesktopBridge, call};
    use crate::engine::DispatchError;
    use std::fs;
    use std::os::unix::fs::DirBuilderExt;
    use std::process::Command;
    use std::time::Instant;

    #[test]
    fn two_workspace_owners_reject_wrong_scope_and_recover_a_cancelled_transfer() -> io::Result<()>
    {
        let root = std::env::temp_dir()
            .canonicalize()?
            .join(format!("kt-{}", crate::claude_store::new_session_id()?));
        fs::DirBuilder::new().mode(0o700).create(&root)?;
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(root.clone());
        let from = root.join("source");
        let to = root.join("destination");
        fs::create_dir(&from)?;
        fs::create_dir(&to)?;
        let git = |args: &[&str]| {
            let output = Command::new("/usr/bin/git")
                .current_dir(&from)
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{args:?}: {:?}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&["init", "-b", "fixture"]);
        fs::write(from.join("tracked"), "base\n")?;
        git(&["add", "tracked"]);
        git(&[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "-m",
            "Base",
        ]);
        fs::write(from.join("tracked"), "staged\n")?;
        git(&["add", "tracked"]);
        fs::write(from.join("tracked"), "working\n")?;
        fs::write(from.join("selected"), "selected\n")?;
        let from_socket = root.join("s");
        let to_socket = root.join("d");
        let _source_bridge = DesktopBridge::bind_for_workspace(&from_socket, from.clone(), |_| {
            Err(DispatchError::Unavailable)
        })?;
        let _destination_bridge =
            DesktopBridge::bind_for_workspace(&to_socket, to.clone(), |_| {
                Err(DispatchError::Unavailable)
            })?;
        let hello = |socket, workspace: &Path| -> io::Result<String> {
            match call(
                socket,
                Operation::OwnerHello {
                    workspace: workspace.to_path_buf(),
                },
            )? {
                Reply::Hello { engine } => Ok(engine),
                reply => Err(failure(reply)),
            }
        };
        let from_id = hello(&from_socket, &from)?;
        let to_id = hello(&to_socket, &to)?;
        let source = Owner {
            socket: &from_socket,
            workspace: &from,
            engine: &from_id,
        };
        let destination = Owner {
            socket: &to_socket,
            workspace: &to,
            engine: &to_id,
        };
        assert!(
            Owner {
                workspace: &from,
                ..destination
            }
            .check_destination("copy")
            .is_err()
        );
        assert!(
            Owner {
                engine: &from_id,
                ..destination
            }
            .check_destination("copy")
            .is_err()
        );
        assert!(destination.check_destination("../escape").is_err());
        assert_eq!(
            destination.check_destination("copy")?,
            (to.join("copy"), false)
        );
        let offer = source.prepare(vec!["selected".into()])?;
        assert_eq!(offer.preview.staged, ["tracked"]);
        assert_eq!(offer.preview.unstaged, ["tracked"]);
        let cancelled = offer.stage(&destination, "copy")?;
        assert!(!to.join("copy").exists());
        drop(cancelled);
        let deadline = Instant::now() + Duration::from_secs(5);
        while fs::read_dir(&to)?.count() > 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(15));
        }
        assert_eq!(fs::read_dir(&to)?.count(), 0);
        let offer = source.prepare(vec!["selected".into()])?;
        let receipt = offer.id().to_owned();
        assert!(destination.published("copy", &receipt)?.is_none());
        let completed = offer.stage(&destination, "copy")?.publish()?;
        assert_eq!(
            destination.published("copy", &receipt)?.as_ref(),
            Some(&completed)
        );
        assert_eq!(
            destination.check_destination("copy")?,
            (completed.clone(), true)
        );
        assert_eq!(fs::read_to_string(completed.join("tracked"))?, "working\n");
        assert_eq!(
            fs::read_to_string(completed.join("selected"))?,
            "selected\n"
        );
        assert_eq!(source.inspect()?.staged, ["tracked"]);
        Ok(())
    }
}
