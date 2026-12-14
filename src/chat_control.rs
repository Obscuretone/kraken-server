//! Frontend identity and legacy controller metadata for chat handoffs.
mod operator;
pub use operator::administer_chats;
use crate::claude_store::new_session_id;
use crate::workspace_file::{open_entry, open_workspace_directory};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

#[derive(Clone, Deserialize, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct Key(String);

impl std::fmt::Debug for Key {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("FrontendKey([redacted])")
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Identity {
    pub key: Key,
    pub name: String,
}

pub fn local_name() -> String {
    #[cfg(feature = "owner-link")]
    if let Ok(name) = crate::owner_link::hostname() {
        return name;
    }
    "Mac app".into()
}

impl Identity {
    /// Keep the hosted enrollment key at the authenticated gateway. Workspace
    /// owners receive a stable, domain-separated frontend identity instead.
    pub fn for_workspace_owner(mut self) -> Self {
        self.key = Key(digest(format!("kraken-owner-frontend-v1:{}", self.key.0).as_bytes()));
        self
    }

    pub fn frontend(&self) -> io::Result<Frontend> {
        Frontend::new(&self.key, self.name.clone())
    }
}

impl Key {
    pub fn id(&self) -> io::Result<String> {
        if !valid_id(&self.0) {
            return Err(invalid());
        }
        Ok(digest(self.0.as_bytes()))
    }

    pub fn local() -> io::Result<Self> {
        let home = std::env::home_dir().ok_or_else(invalid)?.canonicalize()?;
        let root = home.join(".config/kraken");
        fs::create_dir_all(&root)?;
        let directory = private_directory(&root, "frontend")?;
        let read = || -> io::Result<Self> {
            let bytes = private_file(&directory, "key")?;
            let mut text = String::new();
            bytes.take(65).read_to_string(&mut text)?;
            let key = Self(text);
            key.id()?;
            Ok(key)
        };
        match read() {
            Ok(key) => Ok(key),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let mut secret = [0; 32];
                File::open("/dev/urandom")?.read_exact(&mut secret)?;
                let key = Self(secret.iter().map(|byte| format!("{byte:02x}")).collect());
                match save(
                    &directory,
                    &root.join("frontend"),
                    "key",
                    key.0.as_bytes(),
                    false,
                ) {
                    Ok(()) => Ok(key),
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => read(),
                    Err(error) => Err(error),
                }
            }
            Err(error) => Err(error),
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Frontend {
    pub id: String,
    pub name: String,
}

impl Frontend {
    pub fn new(key: &Key, name: String) -> io::Result<Self> {
        let frontend = Self {
            id: key.id()?,
            name,
        };
        frontend.validate()?;
        Ok(frontend)
    }

    pub(crate) fn validate(&self) -> io::Result<()> {
        if valid_id(&self.id)
            && !self.name.trim().is_empty()
            && self.name.len() <= 96
            && !self.name.chars().any(char::is_control)
        {
            Ok(())
        } else {
            Err(invalid())
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Assignment {
    pub frontend: Frontend,
    pub revision: String,
}

impl Assignment {
    pub(crate) fn validate(&self) -> io::Result<()> {
        self.frontend.validate()?;
        if !crate::claude_store::is_uuid(&self.revision) {
            return Err(invalid());
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Handoff {
    pub before: Assignment,
    pub after: Assignment,
}

impl Handoff {
    pub(crate) fn validate(&self) -> io::Result<()> {
        self.before.validate()?;
        self.after.validate()?;
        if self.before.revision == self.after.revision && self.before != self.after {
            return Err(invalid());
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Change {
    Read,
    Assign {
        expected: Option<String>,
        to: String,
    },
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Status {
    pub assignment: Option<Assignment>,
    pub here: Frontend,
    pub available: Vec<Frontend>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub shared: bool,
}

pub(crate) struct Store {
    directory: File,
    path: PathBuf,
    _lock: File,
}

pub(crate) fn for_chat(workspace: &Path, thread: &str, create: bool) -> io::Result<Option<Store>> {
    let Some(profile) = crate::engine::codex_profile(workspace) else {
        return Ok(None);
    };
    if !create && !profile.join(".kraken-chat-control").try_exists()? {
        return Ok(None);
    }
    if crate::codex_handoff_store::thread_key(thread).is_none()
        && !crate::claude_store::is_thread(thread)
    {
        return Ok(None);
    }
    if create {
        fs::create_dir_all(&profile)?;
    }
    Store::lock(&profile, thread).map(Some)
}

fn control_directory(thread: &str) -> io::Result<String> {
    let id = if let Some(id) = crate::codex_handoff_store::thread_key(thread) {
        id.into_owned()
    } else if crate::claude_store::is_thread(thread) {
        thread.to_ascii_lowercase()
    } else {
        return Err(invalid());
    };
    Ok(digest(id.as_bytes()))
}

impl Store {
    pub(crate) fn lock(profile: &Path, thread: &str) -> io::Result<Self> {
        let name = control_directory(thread)?;
        let root = profile.join(".kraken-chat-control");
        private_directory(profile, ".kraken-chat-control")?;
        let path = root.join(&name);
        let directory = private_directory(&root, &name)?;
        let lock = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path.join("lock"))?;
        check_private_file(&lock)?;
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            directory,
            path,
            _lock: lock,
        })
    }

    pub(crate) fn read(&self) -> io::Result<Option<Assignment>> {
        let found: Option<Assignment> = self.read_json("assignment")?;
        if let Some(found) = &found {
            found.validate()?;
        }
        Ok(found)
    }

    pub(crate) fn register(&self, frontend: &Frontend) -> io::Result<()> {
        frontend.validate()?;
        let name = format!("viewer-{}", frontend.id);
        if self.read_json::<Frontend>(&name)?.as_ref() != Some(frontend) {
            self.write_json(&name, frontend)?;
        }
        Ok(())
    }

    pub(crate) fn viewer(&self, id: &str) -> io::Result<Option<Frontend>> {
        if !valid_id(id) {
            return Err(invalid());
        }
        let frontend: Option<Frontend> = self.read_json(&format!("viewer-{id}"))?;
        if let Some(frontend) = &frontend {
            frontend.validate()?;
            if frontend.id != id {
                return Err(invalid());
            }
        }
        Ok(frontend)
    }

    pub(crate) fn status(&self, here: Frontend) -> io::Result<Status> {
        let mut available = Vec::new();
        for entry in fs::read_dir(&self.path)? {
            let entry = entry?;
            let name = entry.file_name();
            if let Some(id) = name.to_str().and_then(|name| name.strip_prefix("viewer-"))
                && let Some(frontend) = self.viewer(id)?
            {
                available.push(frontend);
            }
        }
        available.sort_by(|left, right| (&left.name, &left.id).cmp(&(&right.name, &right.id)));
        Ok(Status {
            assignment: self.read()?,
            here,
            available,
            shared: true,
        })
    }

    pub(crate) fn assign(
        &self,
        here: &Frontend,
        expected: Option<&str>,
        to: &str,
    ) -> io::Result<()> {
        let current = self.read()?;
        if current.as_ref().map(|value| value.revision.as_str()) != expected
            || current
                .as_ref()
                .map_or(here.id != to, |value| value.frontend.id != here.id)
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "The chat controller changed.",
            ));
        }
        let frontend = self
            .viewer(to)?
            .ok_or_else(|| io::Error::other("Open this chat on the destination frontend first."))?;
        self.install(&Assignment {
            frontend,
            revision: new_session_id()?,
        })
    }

    pub(crate) fn install(&self, assignment: &Assignment) -> io::Result<()> {
        assignment.validate()?;
        self.register(&assignment.frontend)?;
        self.write_json("assignment", assignment)
    }

    fn read_json<T: serde::de::DeserializeOwned>(&self, name: &str) -> io::Result<Option<T>> {
        match private_file(&self.directory, name) {
            Ok(file) => serde_json::from_reader(file.take(1024))
                .map(Some)
                .map_err(io::Error::from),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn write_json(&self, name: &str, value: &impl Serialize) -> io::Result<()> {
        save(
            &self.directory,
            &self.path,
            name,
            &serde_json::to_vec(value)?,
            true,
        )
    }
}

fn save(directory: &File, path: &Path, name: &str, data: &[u8], replace: bool) -> io::Result<()> {
    let staged = path.join(format!(".pending-{}", new_session_id()?));
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&staged)?;
    let result = (|| {
        file.write_all(data)?;
        file.sync_all()?;
        if replace {
            fs::rename(&staged, path.join(name))?;
        } else {
            fs::hard_link(&staged, path.join(name))?;
        }
        directory.sync_all()
    })();
    let _ = fs::remove_file(staged);
    result
}

fn private_directory(root: &Path, name: &str) -> io::Result<File> {
    match DirBuilder::new().mode(0o700).create(root.join(name)) {
        Ok(()) => (),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
        Err(error) => return Err(error),
    }
    let parent = open_workspace_directory(root)?;
    let dir = open_entry(&parent, name.as_ref(), libc::O_DIRECTORY)?;
    let meta = dir.metadata()?;
    if meta.uid() != unsafe { libc::getuid() } || meta.mode() & 0o077 != 0 {
        return Err(invalid());
    }
    Ok(dir)
}

fn private_file(dir: &File, name: &str) -> io::Result<File> {
    let file = open_entry(dir, name.as_ref(), libc::O_NONBLOCK)?;
    check_private_file(&file)?;
    Ok(file)
}

fn check_private_file(file: &File) -> io::Result<()> {
    let meta = file.metadata()?;
    if !meta.is_file() || meta.uid() != unsafe { libc::getuid() } || meta.mode() & 0o777 != 0o600 {
        return Err(invalid());
    }
    Ok(())
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn valid_id(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|part| part.is_ascii_digit() || (b'a'..=b'f').contains(&part))
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "Invalid Kraken chat authority data.",
    )
}
