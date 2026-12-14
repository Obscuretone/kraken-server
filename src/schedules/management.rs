//! The owner-local contract for machine schedules. Run state is independent
//! of definition revisions, so a running occurrence cannot invalidate an edit.

use super::{
    Cadence, MonitorRun, Run, Schedule, ScheduleBook, ScheduleProvider, ScheduleSpec, Store, Wakeup, WakeupError,
    WakeupSpec, insert_schedule, last_occurrence, new_schedule, valid_provider_policy, validate_spec,
};
use crate::claude_store;
use crate::engine::{NativeDecision, NativeView};
use crate::quota::Provider;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

const MAX_REVISION: u64 = (1 << 53) - 1;
const RECEIPT_LIMIT: usize = 128;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AgentWakeup {
    pub delay_seconds: u32,
    pub prompt: String,
    pub reason: String,
}

impl AgentWakeup {
    pub(crate) fn valid(&self) -> bool {
        self.delay_seconds != 0 && super::validate_text(&self.reason, &self.prompt).is_ok()
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AgentMonitorWakeup {
    pub task_id: String,
    pub timeout_seconds: u32,
    pub prompt: String,
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AgentWakeupRequest {
    Timer(AgentWakeup),
    Monitor(AgentMonitorWakeup),
}

impl AgentMonitorWakeup {
    pub(crate) fn valid(&self) -> bool {
        self.timeout_seconds != 0
            && MonitorRun::valid_id(&self.task_id)
            && super::validate_text(&self.reason, &self.prompt).is_ok()
    }
}

impl AgentWakeupRequest {
    pub(crate) fn valid(&self) -> bool {
        match self {
            Self::Timer(request) => request.valid(),
            Self::Monitor(request) => request.valid(),
        }
    }
}

#[derive(Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub host: String,
    pub workspace: PathBuf,
    pub command: Command,
}

#[derive(Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Command {
    List,
    ListWakeups,
    ListPendingWakeups,
    ReadWakeup {
        id: String,
    },
    CreateWakeup {
        id: String,
        spec: WakeupSpec,
    },
    CreateMonitorWakeup {
        id: String,
        spec: WakeupSpec,
        monitor: MonitorRun,
    },
    CreateWakeupAfter {
        id: String,
        thread: String,
        request: AgentWakeup,
    },
    CreateMonitorWakeupAfter {
        id: String,
        thread: String,
        request: AgentMonitorWakeup,
        monitor: MonitorRun,
    },
    CancelWakeup {
        id: String,
    },
    Read {
        schedule: String,
    },
    Change {
        mutation_id: String,
        change: Change,
    },
    Stop {
        schedule: String,
        due: i64,
    },
    InspectRun {
        schedule: String,
        due: i64,
    },
    ResolveRun {
        schedule: String,
        due: i64,
        request: u64,
        decision: NativeDecision,
    },
}

impl Command {
    pub fn occurrence(&self) -> Option<(&str, i64)> {
        match self {
            Self::Stop { schedule, due }
            | Self::InspectRun { schedule, due }
            | Self::ResolveRun { schedule, due, .. } => Some((schedule, *due)),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Change {
    Create {
        revision: u64,
        spec: ScheduleSpec,
        providers: Vec<ScheduleProvider>,
    },
    Revise {
        schedule: String,
        revision: u64,
        spec: ScheduleSpec,
        providers: Vec<ScheduleProvider>,
    },
    SetEnabled {
        schedule: String,
        revision: u64,
        enabled: bool,
    },
    Remove {
        schedule: String,
        revision: u64,
    },
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Reply {
    Listed {
        host: String,
        workspace: PathBuf,
        revision: u64,
        allowed_providers: Vec<ScheduleProvider>,
        schedules: Vec<Summary>,
    },
    Wakeups {
        wakeups: Vec<Wakeup>,
    },
    PendingWakeups {
        wakeups: Vec<PendingWakeup>,
    },
    WakeupDetails {
        wakeup: Wakeup,
        chat_title: Option<String>,
    },
    WakeupChanged {
        wakeup: Wakeup,
    },
    Definition {
        host: String,
        schedule: Summary,
        prompt: String,
    },
    Changed {
        receipt: Receipt,
    },
    Conflict {
        revision: u64,
    },
    StopAccepted,
    RunView {
        view: NativeView,
    },
    InputAccepted,
    Denied {
        code: Denial,
    },
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PendingWakeup {
    pub id: String,
    pub due: i64,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub monitor: Option<MonitorRun>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Denial {
    InvalidRequest,
    WrongHost,
    WrongWorkspace,
    WrongProvider,
    NotFound,
    Busy,
    Unavailable,
}

impl From<Denial> for Reply {
    fn from(code: Denial) -> Self {
        Self::Denied { code }
    }
}

impl From<WakeupError> for Reply {
    fn from(error: WakeupError) -> Self {
        match error {
            WakeupError::Invalid => Denial::InvalidRequest,
            WakeupError::Busy => Denial::Busy,
            WakeupError::NotFound => Denial::NotFound,
            WakeupError::Unavailable => Denial::Unavailable,
        }
        .into()
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Summary {
    pub id: String,
    pub workspace: PathBuf,
    pub title: String,
    pub cadence: Cadence,
    pub providers: Vec<ScheduleProvider>,
    pub enabled: bool,
    pub revision: u64,
    pub next_due_utc: i64,
    pub history: Vec<Run>,
}

impl From<&Schedule> for Summary {
    fn from(entry: &Schedule) -> Self {
        Self {
            id: entry.id.clone(),
            workspace: entry.workspace.clone(),
            title: entry.spec.title.clone(),
            cadence: entry.spec.cadence.clone(),
            providers: entry.providers.clone(),
            enabled: entry.enabled,
            revision: entry.revision,
            next_due_utc: entry.next,
            history: entry.history.clone(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Receipt {
    pub schedule: String,
    pub revision: u64,
    pub removed: bool,
}

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct RecordedMutation {
    id: String,
    fingerprint: String,
    receipt: Receipt,
}

impl ScheduleBook {
    pub fn list_managed(
        &self,
        host: &str,
        workspace: &Path,
        allowed_providers: Vec<ScheduleProvider>,
    ) -> Reply {
        Reply::Listed {
            host: host.into(),
            workspace: workspace.into(),
            revision: self.state.management_revision,
            allowed_providers,
            schedules: self
                .entries()
                .iter()
                .filter(|entry| entry.workspace == workspace)
                .map(|entry| {
                    let mut summary = Summary::from(entry);
                    summary.history = entry.history.last().cloned().into_iter().collect();
                    summary
                })
                .collect(),
        }
    }

    pub fn read_managed(&self, host: &str, workspace: &Path, id: &str) -> Reply {
        match self.get(id).filter(|entry| entry.workspace == workspace) {
            Some(entry) => Reply::Definition {
                host: host.into(),
                schedule: Summary::from(entry),
                prompt: entry.spec.prompt.clone(),
            },
            None => Denial::NotFound.into(),
        }
    }

    pub fn change_managed(
        &mut self,
        workspace: &Path,
        account: Option<&str>,
        allowed: &[ScheduleProvider],
        mutation_id: String,
        change: Change,
        now: i64,
    ) -> Reply {
        if !claude_store::is_uuid(&mutation_id) {
            return Denial::InvalidRequest.into();
        }
        let Ok(body) = serde_json::to_vec(&(workspace, &change)) else {
            return Denial::InvalidRequest.into();
        };
        let fingerprint = format!("{:x}", Sha256::digest(body));
        if let Some(saved) = self
            .state
            .mutations
            .iter()
            .find(|entry| entry.id == mutation_id)
        {
            return if saved.fingerprint == fingerprint {
                Reply::Changed {
                    receipt: saved.receipt.clone(),
                }
            } else {
                Denial::InvalidRequest.into()
            };
        }
        let (schedule, expected) = change.target();
        let existing = match schedule {
            Some(id) => match self
                .entries()
                .iter()
                .position(|entry| entry.id == id && entry.workspace == workspace)
            {
                Some(index) => Some(index),
                None => return Denial::NotFound.into(),
            },
            None => None,
        };
        let entry = existing.map(|index| &self.entries()[index]);
        let actual = entry.map_or(self.state.management_revision, |entry| entry.revision);
        if expected != actual {
            return Reply::Conflict { revision: actual };
        }
        let Some(revision) = self
            .state
            .management_revision
            .checked_add(1)
            .filter(|revision| *revision <= MAX_REVISION)
        else {
            return Denial::Unavailable.into();
        };
        let prepared = self.prepare_change(workspace, account, allowed, change, entry, now);
        let (mut definition, removed) = match prepared {
            Ok(value) => value,
            Err(denial) => return denial.into(),
        };
        definition.revision = revision;
        let receipt = Receipt {
            schedule: definition.id.clone(),
            revision,
            removed,
        };
        let recorded = RecordedMutation {
            id: mutation_id,
            fingerprint,
            receipt: receipt.clone(),
        };
        let result = self.edit(|state| {
            match existing {
                None => insert_schedule(state, definition)?,
                Some(index) if removed => {
                    state.schedules.remove(index);
                }
                Some(index) => state.schedules[index] = definition,
            }
            state.management_revision = revision;
            if state.mutations.len() == RECEIPT_LIMIT {
                state.mutations.remove(0);
            }
            state.mutations.push(recorded);
            Ok(())
        });
        if result.is_ok() {
            Reply::Changed { receipt }
        } else {
            Denial::Unavailable.into()
        }
    }

    fn prepare_change(
        &self,
        workspace: &Path,
        account: Option<&str>,
        allowed: &[ScheduleProvider],
        change: Change,
        entry: Option<&Schedule>,
        now: i64,
    ) -> Result<(Schedule, bool), Denial> {
        if let Change::Create {
            spec, providers, ..
        } = change
        {
            if self.entries().len() >= super::SCHEDULE_LIMIT {
                return Err(Denial::Busy);
            }
            let account = authorize(&providers, allowed, "", account, false)?;
            let id = claude_store::new_session_id().map_err(|_| Denial::Unavailable)?;
            return new_schedule(id, workspace.into(), account, spec, providers, now)
                .map(|definition| (definition, false))
                .map_err(|_| Denial::InvalidRequest);
        }
        let mut entry = entry.ok_or(Denial::NotFound)?.clone();
        match change {
            Change::Revise {
                spec, providers, ..
            } => {
                validate_spec(&spec).map_err(|_| Denial::InvalidRequest)?;
                entry.account = authorize(
                    &providers,
                    allowed,
                    &entry.account,
                    account,
                    entry.providers.is_empty(),
                )?;
                entry.next = next_due(&spec.cadence, &entry, now)?;
                entry.spec = spec;
                entry.providers = providers;
            }
            Change::SetEnabled { enabled, .. } => {
                if enabled {
                    authorize(
                        &entry.providers,
                        allowed,
                        &entry.account,
                        account,
                        entry.providers.is_empty(),
                    )?;
                }
                if enabled && !entry.enabled {
                    entry.next = next_due(&entry.spec.cadence, &entry, now)?;
                }
                entry.enabled = enabled;
            }
            Change::Remove { .. } => {
                if entry.history.iter().any(|run| run.phase.active()) {
                    return Err(Denial::Busy);
                }
                return Ok((entry, true));
            }
            Change::Create { .. } => unreachable!(),
        }
        Ok((entry, false))
    }
}

impl Change {
    fn target(&self) -> (Option<&str>, u64) {
        match self {
            Self::Create { revision, .. } => (None, *revision),
            Self::Revise {
                schedule, revision, ..
            }
            | Self::SetEnabled {
                schedule, revision, ..
            }
            | Self::Remove { schedule, revision } => (Some(schedule), *revision),
        }
    }
}

fn next_due(cadence: &Cadence, entry: &Schedule, now: i64) -> Result<i64, Denial> {
    cadence
        .next_after(last_occurrence(entry, now))
        .map_err(|_| Denial::InvalidRequest)
}

fn authorize(
    providers: &[ScheduleProvider],
    allowed: &[ScheduleProvider],
    stored: &str,
    account: Option<&str>,
    legacy: bool,
) -> Result<String, Denial> {
    if providers.is_empty() && !legacy {
        return Err(Denial::WrongProvider);
    }
    if providers.iter().any(|choice| !allowed.contains(choice)) {
        return Err(Denial::WrongProvider);
    }
    let codex = providers.is_empty()
        || providers
            .iter()
            .any(|choice| choice.provider == Provider::Codex);
    let account = if codex {
        account
            .filter(|account| stored.is_empty() || *account == stored)
            .ok_or(Denial::WrongProvider)?
    } else {
        stored
    };
    if !valid_provider_policy(account, providers) {
        return Err(Denial::InvalidRequest);
    }
    Ok(account.into())
}

pub(super) fn valid_store(store: &Store) -> bool {
    store.management_revision <= MAX_REVISION
        && store
            .schedules
            .iter()
            .all(|entry| entry.revision <= store.management_revision)
        && store.mutations.len() <= RECEIPT_LIMIT
        && store.mutations.iter().all(|entry| {
            claude_store::is_uuid(&entry.id)
                && entry.fingerprint.len() == 64
                && entry.receipt.revision <= store.management_revision
        })
}
