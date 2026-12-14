//! Workspace-owner recovery stores identifiers and receipts, never conversation data.

use crate::claude_store;
use crate::projects::write_private;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{HashSet, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const BYTE_LIMIT: u64 = 1024 * 1024;
const RECORD_LIMIT: usize = super::NATIVE_OUTCOME_LIMIT;

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Receipt {
    Sending,
    Written,
    Accepted,
    Completed,
    Failed,
    Interrupted,
    Stopped,
    Unknown,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Turn {
    session: String,
    prompt: String,
    account: Option<String>,
    stop_requested: bool,
    receipt: Receipt,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    version: u8,
    workspace: PathBuf,
    profile: PathBuf,
    turns: VecDeque<Turn>,
}

pub(super) struct Recovered<'a> {
    pub workspace: &'a Path,
    pub waiting: bool,
    pub outcome: &'static str,
}

pub(super) struct Journal {
    file: PathBuf,
    locks: PathBuf,
    snapshot: Snapshot,
    recovered: HashSet<String>,
    account: Option<String>,
    checked_account: bool,
}

impl Journal {
    pub(super) fn open(store: &Path, workspace: &Path, projects: &Path) -> io::Result<Self> {
        let profile = std::path::absolute(projects.parent().ok_or_else(invalid)?)?;
        let profile = profile.canonicalize().unwrap_or(profile);
        let file = store.with_extension("claude-turns.json");
        let snapshot = read(&file, workspace, &profile).unwrap_or_else(|error| {
            if !matches!(error.kind(), io::ErrorKind::NotFound) {
                eprintln!("Could not load Claude turn recovery state: {error}");
            }
            Snapshot { version: 1, workspace: workspace.into(), profile, turns: VecDeque::new() }
        });
        let recovered = snapshot.turns.iter().map(|turn| turn.session.clone()).collect();
        Ok(Self {
            file,
            locks: store.with_extension("claude-worker-locks"),
            snapshot,
            recovered,
            account: None,
            checked_account: false,
        })
    }

    pub(super) fn claim(&self, session: &str) -> io::Result<File> {
        if !claude_store::is_uuid(session) {
            return Err(invalid());
        }
        match fs::DirBuilder::new().mode(0o700).create(&self.locks) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        let info = fs::symlink_metadata(&self.locks)?;
        if !info.is_dir() || info.uid() != unsafe { libc::geteuid() } || info.mode() & 0o077 != 0 {
            return Err(invalid());
        }
        let file = OpenOptions::new().read(true).write(true).create(true).truncate(false).mode(0o600)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
            .open(self.locks.join(session))?;
        if !private_file(&file.metadata()?) {
            return Err(invalid());
        }
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(file)
    }

    pub(super) fn begin(&mut self, session: &str, prompt: &str, account: Option<String>) -> io::Result<()> {
        if !claude_store::is_uuid(session) || !claude_store::is_uuid(prompt) {
            return Err(invalid());
        }
        let mut turns = self.snapshot.turns.clone();
        turns.retain(|turn| turn.session != session);
        if turns.len() >= RECORD_LIMIT {
            let Some(oldest) = turns.iter().position(|turn| {
                !matches!(turn.receipt, Receipt::Sending | Receipt::Written | Receipt::Accepted)
                    || self.recovered.contains(&turn.session) && self.claim(&turn.session).is_ok()
            }) else {
                return Err(io::Error::other("Too many unresolved Claude turns"));
            };
            turns.remove(oldest);
        }
        turns.push_back(Turn {
            session: session.into(), prompt: prompt.into(), account,
            stop_requested: false, receipt: Receipt::Sending,
        });
        let previous = std::mem::replace(&mut self.snapshot.turns, turns);
        if let Err(error) = self.save() {
            self.snapshot.turns = previous;
            return Err(error);
        }
        self.recovered.retain(|id| self.snapshot.turns.iter().any(|turn| turn.session == *id));
        self.recovered.remove(session);
        Ok(())
    }

    pub(super) fn change(
        &mut self, session: &str, prompt: &str, receipt: Option<Receipt>,
        account: Option<String>, stop: bool,
    ) {
        let Some(turn) = self.snapshot.turns.iter_mut().find(|turn| {
            turn.session == session && turn.prompt == prompt
                && matches!(turn.receipt, Receipt::Sending | Receipt::Written | Receipt::Accepted)
        }) else { return };
        if let Some(receipt) = receipt
            && !(turn.receipt == Receipt::Accepted && receipt == Receipt::Written)
        {
            turn.receipt = receipt;
        }
        if let Some(account) = account {
            turn.account = Some(account);
        }
        turn.stop_requested |= stop;
        if let Err(error) = self.save() {
            eprintln!("Could not save Claude turn recovery state: {error}");
        }
    }

    pub(super) fn observe_account(&mut self, account: Option<String>) {
        self.account = account;
        self.checked_account = true;
    }

    pub(super) fn invalidate_account(&mut self) {
        self.account = None;
        self.checked_account = false;
    }

    pub(super) fn recovered(&self, session: &str) -> Option<Recovered<'_>> {
        if !self.recovered.contains(session) {
            return None;
        }
        let turn = self.snapshot.turns.iter().find(|turn| turn.session == session)?;
        if self.checked_account && turn.account.is_some() && turn.account != self.account {
            return None;
        }
        let locked = matches!(self.claim(session), Err(error) if error.kind() == io::ErrorKind::WouldBlock);
        let matching = turn.account.is_some() && turn.account == self.account;
        let outcome = match turn.receipt {
            Receipt::Completed if matching => "completed",
            Receipt::Failed if matching => "failed",
            Receipt::Interrupted if matching => "interrupted",
            Receipt::Stopped => "stopped",
            _ if turn.stop_requested => "stopped",
            _ => "unknown",
        };
        Some(Recovered {
            workspace: &self.snapshot.workspace,
            waiting: locked || turn.account.is_some() && !self.checked_account,
            outcome,
        })
    }

    fn save(&self) -> io::Result<()> {
        let bytes = serde_json::to_vec(&self.snapshot)?;
        if bytes.len() as u64 > BYTE_LIMIT {
            return Err(invalid());
        }
        write_private(&self.file, &bytes)
    }
}

/// Keep the same flock alive in Claude itself, even if Kraken is killed.
pub(super) fn inherit_lease(command: &mut Command, lease: &File) {
    let fd = lease.as_raw_fd();
    // The parent keeps lease open through spawn, then drops its copy.
    unsafe {
        command.pre_exec(move || {
            if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

/// Use only the account reported by the running CLI or its confirmed OAuth
/// environment source. Persist a fingerprint, never an email or token.
pub(super) fn account(info: &Value) -> Option<String> {
    let source = info["tokenSource"].as_str().filter(|source| *source != "none")?;
    let mut hash = Sha256::new();
    hash.update(b"kraken-claude-owner-account-v1\0");
    hash.update(source.as_bytes());
    hash.update([0]);
    if source == "CLAUDE_CODE_OAUTH_TOKEN" {
        let token = std::env::var_os(source).filter(|token| !token.is_empty())?;
        hash.update(token.as_bytes());
    } else {
        let identity = ["accountUuid", "email"].into_iter().find_map(|field| {
            info[field].as_str().filter(|value| !value.is_empty() && value.len() <= 512)
        })?;
        hash.update(identity.as_bytes());
        hash.update([0]);
        if let Some(organization) = info["organization"].as_str() {
            hash.update(organization.as_bytes());
        }
    }
    hash.update([0]);
    if let Some(endpoint) = std::env::var_os("ANTHROPIC_BASE_URL") {
        hash.update(endpoint.as_bytes());
    }
    Some(format!("{:x}", hash.finalize()))
}

fn read(path: &Path, workspace: &Path, profile: &Path) -> io::Result<Snapshot> {
    let file = OpenOptions::new().read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path)?;
    let metadata = file.metadata()?;
    if !private_file(&metadata) || metadata.len() > BYTE_LIMIT {
        return Err(invalid());
    }
    let mut bytes = Vec::new();
    file.take(BYTE_LIMIT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > BYTE_LIMIT {
        return Err(invalid());
    }
    let snapshot: Snapshot = serde_json::from_slice(&bytes)?;
    let mut sessions = HashSet::new();
    if snapshot.version != 1 || snapshot.workspace != workspace || snapshot.profile != profile
        || snapshot.turns.len() > RECORD_LIMIT || !snapshot.turns.iter().all(|turn| {
            claude_store::is_uuid(&turn.session) && claude_store::is_uuid(&turn.prompt)
                && sessions.insert(&turn.session)
                && turn.account.as_deref().is_none_or(|account| {
                    account.len() == 64 && account.bytes().all(|byte| byte.is_ascii_hexdigit())
                })
        })
    {
        return Err(invalid());
    }
    Ok(snapshot)
}

fn private_file(info: &fs::Metadata) -> bool {
    info.is_file() && info.uid() == unsafe { libc::geteuid() } && info.mode() & 0o077 == 0
}

fn invalid() -> io::Error {
    io::Error::other("Invalid Claude turn recovery state")
}
