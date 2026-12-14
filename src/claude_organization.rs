//! Kraken-local sidebar flags for Claude sessions. The provider owns its history.

use crate::projects::write_private;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

const LIMIT: u64 = 512 * 1024;

#[derive(Clone, Copy, Default, Deserialize, Serialize)]
#[serde(default)]
pub(super) struct Flags {
    pub(super) pinned: bool,
    pub(super) archived: bool,
}

pub(super) type Sessions = BTreeMap<String, Flags>;
type Workspaces = BTreeMap<PathBuf, Sessions>;

#[derive(Clone, Default)]
pub(super) struct Organization {
    file: Option<PathBuf>,
    transient: Workspaces,
}

impl Organization {
    pub(super) fn new(file: Option<PathBuf>) -> Self {
        Self {
            file,
            ..Self::default()
        }
    }

    pub(super) fn workspace(&self, workspace: &Path) -> io::Result<Sessions> {
        match &self.file {
            Some(file) => Ok(read(file)?.remove(workspace).unwrap_or_default()),
            None => Ok(self.transient.get(workspace).cloned().unwrap_or_default()),
        }
    }

    pub(super) fn update(
        &mut self,
        workspace: &Path,
        session: &str,
        edit: impl FnOnce(&mut Flags),
    ) -> io::Result<()> {
        let apply = |workspaces: &mut Workspaces| {
            let sessions = workspaces.entry(workspace.to_owned()).or_default();
            let flags = sessions.entry(session.to_owned()).or_default();
            edit(flags);
            if !flags.pinned && !flags.archived {
                sessions.remove(session);
            }
            if sessions.is_empty() {
                workspaces.remove(workspace);
            }
        };
        let Some(file) = &self.file else {
            apply(&mut self.transient);
            return Ok(());
        };
        if let Some(parent) = file.parent().filter(|path| !path.as_os_str().is_empty()) {
            fs::create_dir_all(parent)?;
        }
        let lock = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(file.with_extension("lock"))?;
        // Serialize edits by separate windows without holding the lock during
        // a provider request.
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(io::Error::other(
                "Another window is updating Claude chats. Try again.",
            ));
        }
        let result = (|| {
            let mut workspaces = read(file)?;
            apply(&mut workspaces);
            let data = serde_json::to_vec(&workspaces)?;
            if data.len() as u64 > LIMIT {
                return Err(io::Error::other(
                    "Claude chat settings exceed the size limit.",
                ));
            }
            write_private(file, &data)
        })();
        unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_UN) };
        result
    }
}

fn read(path: &Path) -> io::Result<Workspaces> {
    let file: File = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Workspaces::default()),
        Err(error) => return Err(error),
    };
    if !file.metadata()?.is_file() {
        return Err(io::Error::other(
            "Claude chat settings are not a regular file.",
        ));
    }
    let mut data = Vec::new();
    file.take(LIMIT + 1).read_to_end(&mut data)?;
    if data.len() as u64 > LIMIT {
        return Err(io::Error::other(
            "Claude chat settings exceed the size limit.",
        ));
    }
    Ok(serde_json::from_slice(&data)?)
}
