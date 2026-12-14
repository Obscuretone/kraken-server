//! Accepted Codex turns for a single workspace owner. No prompts or approvals.

use super::engine_codex_recovery::{AccountScope, Outcome};
use super::valid_id;
use crate::projects::write_private;
use serde::{Deserialize, Serialize};
use std::collections::{HashSet, VecDeque};
use std::fs::OpenOptions;
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

const RECORD_LIMIT: usize = super::NATIVE_OUTCOME_LIMIT;
const BYTE_LIMIT: u64 = 1024 * 1024;

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TurnRecord {
    pub thread: String,
    pub turn: String,
    pub account: Option<AccountScope>,
    pub native: bool,
    pub stop_requested: bool,
    pub outcome: Outcome,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    version: u8,
    workspace: PathBuf,
    turns: VecDeque<TurnRecord>,
}

pub(super) struct TurnJournal {
    path: PathBuf,
    snapshot: Snapshot,
}

impl TurnJournal {
    pub fn open(path: PathBuf, workspace: &Path) -> Self {
        let snapshot = read(&path, workspace).unwrap_or_else(|error| {
            if error.kind() != io::ErrorKind::NotFound {
                eprintln!("Could not load Codex turn recovery state: {error}");
            }
            Snapshot {
                version: 1,
                workspace: workspace.into(),
                turns: VecDeque::new(),
            }
        });
        Self { path, snapshot }
    }

    pub fn records(&self) -> &VecDeque<TurnRecord> {
        &self.snapshot.turns
    }

    pub fn accept(&mut self, record: TurnRecord) -> io::Result<()> {
        if self.snapshot.turns.iter().any(|saved| {
            saved.thread == record.thread
                && saved.turn == record.turn
                && saved.account == record.account
        }) {
            return Ok(());
        }
        if !valid_id(&record.thread) || !valid_id(&record.turn) {
            return Err(io::Error::other("Codex supplied an invalid turn identity"));
        }
        let records = &mut self.snapshot.turns;
        records.retain(|saved| saved.thread != record.thread);
        if records.len() >= RECORD_LIMIT {
            let index = records
                .iter()
                .position(|saved| saved.outcome != Outcome::Active)
                .ok_or_else(|| io::Error::other("Too many accepted Codex turns to save"))?;
            records.remove(index);
        }
        records.push_back(record);
        self.save()
    }

    pub fn stop(&mut self, thread: &str, turn: &str) -> io::Result<()> {
        let Some(record) = self.active(thread, turn) else {
            return Ok(());
        };
        record.stop_requested = true;
        self.save()
    }

    pub fn finish(&mut self, thread: &str, turn: &str, outcome: Outcome) -> io::Result<()> {
        let Some(record) = self.active(thread, turn) else {
            return Ok(());
        };
        record.outcome = outcome;
        self.save()
    }

    fn active(&mut self, thread: &str, turn: &str) -> Option<&mut TurnRecord> {
        self.snapshot.turns.iter_mut().find(|record| {
            record.thread == thread && record.turn == turn && record.outcome == Outcome::Active
        })
    }

    fn save(&self) -> io::Result<()> {
        let bytes = serde_json::to_vec(&self.snapshot)?;
        if bytes.len() as u64 > BYTE_LIMIT {
            return Err(io::Error::other(
                "Codex turn recovery state exceeds its size limit",
            ));
        }
        write_private(&self.path, &bytes)
    }
}

fn read(path: &Path, workspace: &Path) -> io::Result<Snapshot> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.mode() & 0o077 != 0
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.len() > BYTE_LIMIT
    {
        return Err(io::Error::other("Invalid Codex turn recovery file"));
    }
    let mut bytes = Vec::new();
    file.take(BYTE_LIMIT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > BYTE_LIMIT {
        return Err(io::Error::other(
            "Codex turn recovery state exceeds its size limit",
        ));
    }
    let snapshot: Snapshot = serde_json::from_slice(&bytes)?;
    let mut unique = HashSet::new();
    if snapshot.version != 1
        || snapshot.workspace != workspace
        || snapshot.turns.len() > RECORD_LIMIT
        || !snapshot.turns.iter().all(|record| {
            valid_id(&record.thread)
                && valid_id(&record.turn)
                && !crate::claude_store::is_thread(&record.thread)
                && unique.insert(record.thread.as_str())
        })
    {
        return Err(io::Error::other("Invalid Codex turn recovery state"));
    }
    Ok(snapshot)
}
