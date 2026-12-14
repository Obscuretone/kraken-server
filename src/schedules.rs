use jiff::{
    Timestamp,
    tz::{self, AmbiguousOffset},
};
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use crate::engine::INPUT_LIMIT;
use crate::projects::write_private;
use crate::quota::Provider;

pub mod management;
mod wakeups;
pub use wakeups::{MonitorOutcome, MonitorRun, MonitorWait, WAKEUP_PROVIDER, Wakeup, WakeupError, WakeupSpec};

const SCHEDULE_LIMIT: usize = 32;
const HISTORY_LIMIT: usize = 12;
const INPUT_HISTORY_LIMIT: usize = 32;
const STATE_LIMIT: u64 = 2 * 1024 * 1024;
pub const MISSED_GRACE: i64 = 90;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Cadence {
    pub timezone: String,
    pub hour: u8,
    pub minute: u8,
    /// Foundation weekday, where Sunday is 1. None means daily.
    pub weekday: Option<u8>,
}

impl Cadence {
    pub fn next_after(&self, after: i64) -> io::Result<i64> {
        if self.hour >= 24
            || self.minute >= 60
            || self.weekday.is_some_and(|day| !(1..=7).contains(&day))
            || self.timezone.is_empty()
            || self.timezone.len() > 80
            || !self
                .timezone
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"/_+-".contains(&byte))
        {
            return Err(io::Error::other(
                "Choose a valid time, weekday, and IANA time zone.",
            ));
        }
        let zone = tz::db()
            .get(&self.timezone)
            .map_err(|_| io::Error::other("The time zone was not found."))?;
        let invalid = |_| io::Error::other("Could not compute the next schedule occurrence.");
        let mut date = Timestamp::from_second(after)
            .map_err(invalid)?
            .to_zoned_datetime(zone.clone())
            .date();
        loop {
            if self.weekday.is_none_or(|day| date.weekday().to_sunday_one_offset() as u8 == day) {
                // Skip nonexistent wall-clock times. Use the first instance of
                // an ambiguous fall-back time, even when it has already passed.
                let wall_time = date.at(self.hour as i8, self.minute as i8, 0, 0);
                let occurrence = zone.to_ambiguous_timestamp(wall_time);
                if !matches!(occurrence.offset(), AmbiguousOffset::Gap { .. })
                    && let Ok(next) = occurrence.earlier()
                    && next.as_second() > after
                {
                    return Ok(next.as_second());
                }
            }
            date = date.tomorrow().map_err(invalid)?;
        }
    }

    pub fn label(&self) -> String {
        let frequency = match self.weekday {
            Some(day @ 1..=7) => [
                "Sunday",
                "Monday",
                "Tuesday",
                "Wednesday",
                "Thursday",
                "Friday",
                "Saturday",
            ][(day - 1) as usize],
            _ => "Daily",
        };
        format!(
            "{frequency} at {:02}:{:02} · {}",
            self.hour, self.minute, self.timezone
        )
    }
}

pub fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs() as i64)
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct ScheduleSpec {
    pub title: String,
    pub prompt: String,
    pub cadence: Cadence,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Schedule {
    pub id: String,
    pub workspace: PathBuf,
    pub account: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub providers: Vec<ScheduleProvider>,
    pub spec: ScheduleSpec,
    pub enabled: bool,
    #[serde(default)]
    pub revision: u64,
    pub next: i64,
    pub history: Vec<Run>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ScheduleProvider {
    pub provider: Provider,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

impl ScheduleProvider {
    pub fn valid(&self) -> bool {
        self.model.as_ref().is_none_or(|model| {
            !model.is_empty()
                && model.len() <= 120
                && model
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
        })
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct ProviderDecision {
    pub choice: ScheduleProvider,
    pub selected: bool,
    pub reason: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Run {
    pub due: i64,
    pub thread: Option<String>,
    pub phase: RunPhase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_confirmed_phase: Option<RunPhase>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub provider_history: Vec<ProviderDecision>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub input_history: Vec<RunInput>,
    pub detail: String,
}

impl Run {
    fn new(due: i64, thread: Option<String>, phase: RunPhase, detail: &str) -> Self {
        Self {
            due,
            thread,
            phase,
            last_confirmed_phase: None,
            provider_history: Vec::new(),
            input_history: Vec::new(),
            detail: detail.into(),
        }
    }

    fn mark_interrupted(&mut self) {
        self.last_confirmed_phase = Some(self.phase);
        self.phase = RunPhase::Unknown;
        self.finish_pending_input(InputState::Interrupted);
        self.detail = "The schedule runner closed before it confirmed the outcome.".into();
    }

    pub fn pending_input(&self) -> Option<u64> {
        self.pending_input_record().map(|input| input.request)
    }

    pub fn pending_input_kind(&self) -> Option<InputKind> {
        self.pending_input_record().map(|input| {
            if input.skill_consent { InputKind::SkillConsent } else { input.kind }
        })
    }

    fn pending_input_record(&self) -> Option<&RunInput> {
        self.input_history
            .iter()
            .find(|input| self.phase == RunPhase::NeedsInput && input.state == InputState::Pending)
    }

    fn finish_pending_input(&mut self, state: InputState) {
        for input in self
            .input_history
            .iter_mut()
            .filter(|input| input.state == InputState::Pending)
        {
            input.state = state;
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct RunInput {
    pub request: u64,
    pub provider: Provider,
    pub kind: InputKind,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub skill_consent: bool,
    pub state: InputState,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InputKind {
    Approval,
    Questions,
    SkillConsent,
    Permissions,
    ProjectChat,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InputState {
    Pending,
    ResponseQueued,
    Closed,
    Interrupted,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RunPhase {
    Starting,
    Running,
    NeedsInput,
    Cancelling,
    Completed,
    Failed,
    Cancelled,
    Missed,
    Unknown,
}

impl RunPhase {
    pub fn label(self) -> &'static str {
        match self {
            Self::Starting => "Starting",
            Self::Running => "Running",
            Self::NeedsInput => "Needs input",
            Self::Cancelling => "Stopping",
            Self::Completed => "Completed",
            Self::Failed => "Failed",
            Self::Cancelled => "Cancelled",
            Self::Missed => "Missed",
            Self::Unknown => "Interrupted · result unknown",
        }
    }

    pub fn active(self) -> bool {
        matches!(
            self,
            Self::Starting | Self::Running | Self::NeedsInput | Self::Cancelling
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunKey {
    pub schedule: String,
    pub due: i64,
}

pub enum RunUpdate {
    Attached(String),
    Phase(RunPhase, String),
    Provider(ProviderDecision),
    InputRequested {
        request: u64,
        provider: Provider,
        kind: InputKind,
    },
    InputFinished {
        request: u64,
        response_queued: bool,
    },
}

impl RunUpdate {
    pub fn announced_phase(&self) -> Option<RunPhase> {
        match self {
            Self::Phase(phase, _) => Some(*phase),
            Self::InputRequested { .. } => Some(RunPhase::NeedsInput),
            Self::Attached(_) | Self::Provider(_) | Self::InputFinished { .. } => None,
        }
    }
}

pub struct Dispatch {
    pub key: RunKey,
    pub account: String,
    pub workspace: PathBuf,
    pub title: String,
    pub prompt: String,
    /// None is the previous, account-pinned Codex behavior. An explicit policy
    /// contains only the choices authorized by the owner for this workspace.
    pub providers: Option<Vec<ScheduleProvider>>,
    /// A one-shot wakeup resumes this exact saved chat.
    pub resume_thread: Option<String>,
}

#[derive(Clone, Default, Deserialize, Serialize)]
struct Store {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    owner_host: Option<String>,
    schedules: Vec<Schedule>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    wakeups: Vec<Wakeup>,
    #[serde(default)]
    management_revision: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    mutations: Vec<management::RecordedMutation>,
}

pub struct ScheduleBook {
    file: PathBuf,
    _lock: File,
    state: Store,
}

impl Drop for ScheduleBook {
    fn drop(&mut self) {
        // Release ownership even if a concurrently spawned child briefly
        // inherited the close-on-exec descriptor before calling exec.
        unsafe { libc::flock(self._lock.as_raw_fd(), libc::LOCK_UN) };
    }
}

impl ScheduleBook {
    pub fn open(file: PathBuf, now: i64) -> io::Result<Self> {
        Self::open_owned(file, now, None)
    }

    pub fn open_for_host(file: PathBuf, now: i64, host: &str) -> io::Result<Self> {
        if !valid_host(host) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Choose a stable host ID of up to 80 letters, numbers, dots, dashes or underscores.",
            ));
        }
        Self::open_owned(file, now, Some(host))
    }

    fn open_owned(file: PathBuf, now: i64, host: Option<&str>) -> io::Result<Self> {
        if let Some(parent) = file
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent)?;
        }
        let lock = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(file.with_extension("lock"))?;
        // One app instance owns scheduling for this state file until it exits.
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(io::Error::other(
                "Another Kraken process owns this schedule ledger.",
            ));
        }
        let state = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&file)
        {
            Ok(file) => {
                if !file.metadata()?.is_file() {
                    return Err(io::Error::other(
                        "The schedule state is not a regular file.",
                    ));
                }
                let mut data = Vec::new();
                file.take(STATE_LIMIT + 1).read_to_end(&mut data)?;
                if data.len() as u64 > STATE_LIMIT {
                    return Err(io::Error::other(
                        "The schedule file exceeds its size limit.",
                    ));
                }
                let state: Store = serde_json::from_slice(&data)?;
                validate_store(&state)?;
                state
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => Store::default(),
            Err(err) => return Err(err),
        };
        if state
            .owner_host
            .as_deref()
            .is_some_and(|owner| Some(owner) != host)
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "This schedule ledger belongs to another host service.",
            ));
        }
        let bind_host = host.filter(|_| state.owner_host.is_none());
        let mut book = Self {
            file,
            _lock: lock,
            state,
        };
        if bind_host.is_some()
            || book.state.schedules.iter().any(|s| {
                (s.enabled && s.next <= now) || s.history.iter().any(|run| run.phase.active())
            })
            || book.state.wakeups.iter().any(|w| w.active().is_some()
                || w.waiting_for_monitor() || w.due().is_some_and(|due| due <= now))
        {
            wakeups::record_restarted_monitors(&book.file, &book.state.wakeups);
            book.edit(|state| {
                if let Some(host) = bind_host {
                    state.owner_host = Some(host.to_owned());
                }
                for schedule in &mut state.schedules {
                    for run in &mut schedule.history {
                        if run.phase.active() {
                            run.mark_interrupted();
                        }
                    }
                    if schedule.enabled && schedule.next <= now {
                        advance(
                            schedule,
                            now,
                            RunPhase::Missed,
                            "The schedule runner was closed at the scheduled time.",
                        )?;
                    }
                }
                wakeups::recover(&mut state.wakeups, now);
                Ok(())
            })?;
        }
        Ok(book)
    }

    pub fn entries(&self) -> &[Schedule] {
        &self.state.schedules
    }

    pub fn get(&self, id: &str) -> Option<&Schedule> {
        self.entries().iter().find(|entry| entry.id == id)
    }

    pub fn owns_run(&self, id: &str, workspace: &Path) -> bool {
        self.get(id).is_some_and(|entry| entry.workspace == workspace)
            || self.wakeups(workspace).any(|entry| entry.id == id)
    }

    pub fn run(&self, key: &RunKey) -> Option<&Run> {
        if let Some(entry) = self.get(&key.schedule) {
            return entry.history.iter().find(|run| run.due == key.due);
        }
        self.state.wakeups.iter().find(|entry| entry.id == key.schedule)?
            .run.as_ref().filter(|run| run.due == key.due)
    }

    pub fn next_due(&self) -> Option<i64> {
        self.next_recurring_due()
            .into_iter()
            .chain(self.state.wakeups.iter().filter_map(Wakeup::due))
            .min()
    }

    pub fn next_recurring_due(&self) -> Option<i64> {
        self.entries()
            .iter()
            .filter(|s| s.enabled)
            .map(|s| s.next)
            .min()
    }

    pub fn host_due(&self, now: i64, codex_checked: bool) -> bool {
        self.host_due_when(now, Some(codex_checked), |_| true)
    }

    /// An absent recurring account check still allows a Claude wakeup.
    pub fn host_due_when(
        &self, now: i64, recurring: Option<bool>, can_resume: impl Fn(&str) -> bool,
    ) -> bool {
        let recurring_due = recurring.is_some_and(|codex_checked| {
            self.entries()
                .iter()
                .any(|s| s.enabled && s.next <= now && can_claim(s, now, codex_checked))
        });
        let busy = self.active().is_some();
        recurring_due || self.state.wakeups.iter().any(|w| w.claimable(now, busy || !can_resume(&w.spec.thread)))
    }

    pub fn active(&self) -> Option<RunKey> {
        self.entries()
            .iter()
            .find_map(|s| {
                s.history
                    .iter()
                    .find(|run| run.phase.active())
                    .map(|run| RunKey { schedule: s.id.clone(), due: run.due })
            })
            .or_else(|| self.state.wakeups.iter().find_map(Wakeup::active))
    }

    pub fn create(
        &mut self,
        id: String,
        workspace: PathBuf,
        account: String,
        spec: ScheduleSpec,
        now: i64,
    ) -> io::Result<()> {
        self.create_with_providers(id, workspace, account, spec, Vec::new(), now)
    }

    pub fn create_with_providers(
        &mut self,
        id: String,
        workspace: PathBuf,
        account: String,
        spec: ScheduleSpec,
        providers: Vec<ScheduleProvider>,
        now: i64,
    ) -> io::Result<()> {
        let schedule = new_schedule(id, workspace, account, spec, providers, now)?;
        self.edit(|state| insert_schedule(state, schedule))
    }

    pub fn revise(&mut self, id: &str, spec: ScheduleSpec, now: i64) -> io::Result<()> {
        validate_spec(&spec)?;
        self.edit(|state| {
            let entry = find_mut(state, id)?;
            let next = spec.cadence.next_after(last_occurrence(entry, now))?;
            entry.spec = spec;
            entry.next = next;
            Ok(())
        })
    }

    pub fn enable(&mut self, id: &str, enabled: bool, now: i64) -> io::Result<()> {
        self.edit(|state| {
            let entry = find_mut(state, id)?;
            if enabled {
                entry.next = entry.spec.cadence.next_after(last_occurrence(entry, now))?;
            }
            entry.enabled = enabled;
            Ok(())
        })
    }

    pub fn remove(&mut self, id: &str) -> io::Result<()> {
        self.edit(|state| {
            if find_mut(state, id)?
                .history
                .iter()
                .any(|run| run.phase.active())
            {
                return Err(io::Error::other(
                    "Stop or finish the active run before removing its schedule.",
                ));
            }
            state.schedules.retain(|entry| entry.id != id);
            Ok(())
        })
    }

    pub fn claim_due(
        &mut self,
        now: i64,
        account: Option<&str>,
        known: impl Fn(&Path) -> bool,
    ) -> io::Result<Option<Dispatch>> {
        self.claim_due_for_host(now, account, true, known, |_, _| false)
    }

    pub fn claim_due_for_host(
        &mut self,
        now: i64,
        account: Option<&str>,
        codex_checked: bool,
        known: impl Fn(&Path) -> bool,
        authorize: impl Fn(&Path, &ScheduleProvider) -> bool,
    ) -> io::Result<Option<Dispatch>> {
        self.claim_due_for_host_when(now, account, Some(codex_checked), known, authorize, |_| true)
    }

    pub fn claim_due_for_host_when(
        &mut self,
        now: i64,
        account: Option<&str>,
        recurring: Option<bool>,
        known: impl Fn(&Path) -> bool,
        authorize: impl Fn(&Path, &ScheduleProvider) -> bool,
        can_resume: impl Fn(&str) -> bool,
    ) -> io::Result<Option<Dispatch>> {
        if !self.host_due_when(now, recurring, &can_resume) {
            return Ok(None);
        }
        let mut busy = self.active().is_some();
        self.edit(|state| {
            let mut pick = None;
            for entry in &mut state.schedules {
                if !entry.enabled || entry.next > now
                    || !recurring.is_some_and(|codex_checked| can_claim(entry, now, codex_checked))
                {
                    continue;
                }
                let missed = if now.saturating_sub(entry.next) > MISSED_GRACE {
                    Some("The app was unavailable at the scheduled time.")
                } else if entry.providers.is_empty() && account != Some(entry.account.as_str()) {
                    Some("The schedule’s ChatGPT workspace was not connected.")
                } else if !known_workspace(&entry.workspace, &known) {
                    Some("The scheduled project folder was unavailable.")
                } else if busy {
                    Some("Another scheduled run was still active.")
                } else {
                    None
                };
                if let Some(reason) = missed {
                    advance(entry, now, RunPhase::Missed, reason)?;
                } else {
                    pick = Some(Dispatch {
                        key: RunKey {
                            schedule: entry.id.clone(),
                            due: entry.next,
                        },
                        account: entry.account.clone(),
                        workspace: entry.workspace.clone(),
                        title: entry.spec.title.clone(),
                        prompt: entry.spec.prompt.clone(),
                        providers: (!entry.providers.is_empty()).then(|| {
                            entry
                                .providers
                                .iter()
                                .filter(|choice| authorize(&entry.workspace, choice))
                                .cloned()
                                .collect()
                        }),
                        resume_thread: None,
                    });
                    advance(entry, now, RunPhase::Starting, "")?;
                    busy = true;
                }
            }
            let due_wakeup = wakeups::claim_due(&mut state.wakeups, now, busy, known, authorize, can_resume);
            Ok(pick.or(due_wakeup))
        })
    }

    pub fn update(&mut self, key: &RunKey, update: RunUpdate) -> io::Result<()> {
        if !self.run(key).is_some_and(|run| run.phase.active()) {
            return Ok(());
        }
        self.edit(|state| {
            let (run, target) = match state.wakeups.iter_mut().find(|entry| entry.id == key.schedule) {
                Some(wakeup) => (wakeup.run.as_mut(), Some(wakeup.spec.thread.as_str())),
                None => (find_mut(state, &key.schedule)?.history.iter_mut()
                    .find(|run| run.due == key.due), None),
            };
            let run = run.ok_or_else(|| io::Error::other("The scheduled run is missing."))?;
            match update {
                RunUpdate::Attached(id) if target.is_none_or(|thread| thread == id) => run.thread = Some(id),
                RunUpdate::Attached(_) => return Ok(()),
                RunUpdate::Provider(decision) => {
                    if decision.selected && target.is_none() {
                        run.thread = None;
                    }
                    run.provider_history.push(decision);
                }
                RunUpdate::Phase(phase, detail) => {
                    if phase == RunPhase::Running && run.pending_input().is_some() {
                        return Ok(());
                    }
                    if phase == RunPhase::Unknown {
                        run.last_confirmed_phase = Some(run.phase);
                        run.finish_pending_input(InputState::Interrupted);
                    } else if !phase.active()
                        || (run.phase == RunPhase::Cancelling && phase == RunPhase::Running)
                    {
                        run.finish_pending_input(InputState::Closed);
                    }
                    run.phase = phase;
                    run.detail = detail.chars().take(500).collect();
                }
                RunUpdate::InputRequested {
                    request,
                    provider,
                    kind,
                } => {
                    if run.phase == RunPhase::Cancelling
                        || run
                            .input_history
                            .last()
                            .is_some_and(|input| input.request >= request)
                    {
                        return Ok(());
                    }
                    if run.input_history.len() == INPUT_HISTORY_LIMIT {
                        let Some(oldest) = run.input_history.iter().position(|input| input.state != InputState::Pending)
                        else { return Ok(()) };
                        run.input_history.remove(oldest);
                    }
                    let skill_consent = kind == InputKind::SkillConsent;
                    run.input_history.push(RunInput {
                        request,
                        provider,
                        kind: if skill_consent { InputKind::Questions } else { kind },
                        skill_consent,
                        state: InputState::Pending,
                    });
                    run.phase = RunPhase::NeedsInput;
                    run.detail = if kind == InputKind::SkillConsent {
                        "Review the skill before Kraken sends the scheduled prompt."
                    } else {
                        "The provider is waiting for a response."
                    }.into();
                }
                RunUpdate::InputFinished {
                    request,
                    response_queued,
                } => {
                    if let Some(input) = run.input_history.iter_mut().find(|input| {
                        input.request == request && input.state == InputState::Pending
                    }) {
                        let skill_consent = input.skill_consent;
                        input.state = if response_queued {
                            InputState::ResponseQueued
                        } else {
                            InputState::Closed
                        };
                        if run.phase == RunPhase::NeedsInput && run.pending_input().is_none() {
                            run.phase = if skill_consent { RunPhase::Starting } else { RunPhase::Running };
                            run.detail.clear();
                        }
                    }
                }
            }
            Ok(())
        })
    }

    fn edit<T>(&mut self, edit: impl FnOnce(&mut Store) -> io::Result<T>) -> io::Result<T> {
        let mut updated = self.state.clone();
        let value = edit(&mut updated)?;
        let data = serde_json::to_vec(&updated)?;
        if data.len() as u64 > STATE_LIMIT {
            return Err(io::Error::other(
                "The schedule file exceeds its size limit.",
            ));
        }
        write_private(&self.file, &data)?;
        self.state = updated;
        Ok(value)
    }
}

fn new_schedule(
    id: String,
    workspace: PathBuf,
    account: String,
    spec: ScheduleSpec,
    providers: Vec<ScheduleProvider>,
    now: i64,
) -> io::Result<Schedule> {
    validate_spec(&spec)?;
    if !valid_provider_policy(&account, &providers) {
        return Err(io::Error::other(
            "Choose distinct supported providers and a scope for Codex.",
        ));
    }
    let next = spec.cadence.next_after(now)?;
    Ok(Schedule {
        id,
        workspace,
        account,
        providers,
        spec,
        enabled: true,
        revision: 0,
        next,
        history: Vec::new(),
    })
}

fn insert_schedule(state: &mut Store, schedule: Schedule) -> io::Result<()> {
    if state.schedules.len() >= SCHEDULE_LIMIT {
        return Err(io::Error::other("The local schedule limit is 32."));
    }
    if state.schedules.iter().any(|entry| entry.id == schedule.id)
        || state.wakeups.iter().any(|entry| entry.id == schedule.id) {
        return Err(io::Error::other("That schedule already exists."));
    }
    state.schedules.push(schedule);
    Ok(())
}

fn can_claim(schedule: &Schedule, now: i64, codex_checked: bool) -> bool {
    codex_checked
        || !schedule.providers.is_empty()
        || now.saturating_sub(schedule.next) > MISSED_GRACE
}

fn known_workspace(workspace: &Path, known: impl Fn(&Path) -> bool) -> bool {
    known(workspace) && workspace.canonicalize().ok().as_deref() == Some(workspace) && workspace.is_dir()
}

fn find_mut<'a>(data: &'a mut Store, id: &str) -> io::Result<&'a mut Schedule> {
    data.schedules
        .iter_mut()
        .find(|entry| entry.id == id)
        .ok_or_else(|| io::Error::other("That schedule is no longer present."))
}

fn advance(schedule: &mut Schedule, now: i64, phase: RunPhase, detail: &str) -> io::Result<()> {
    let due = schedule.next;
    schedule.next = schedule
        .spec
        .cadence
        .next_after(last_occurrence(schedule, now))?;
    if schedule.history.iter().any(|run| run.due == due) {
        return Err(io::Error::other(
            "That schedule occurrence was already recorded.",
        ));
    }
    if schedule.history.len() == HISTORY_LIMIT {
        let at = schedule
            .history
            .iter()
            .position(|run| !run.phase.active())
            .ok_or_else(|| io::Error::other("The schedule has too many active runs."))?;
        schedule.history.remove(at);
    }
    schedule.history.push(Run::new(due, None, phase, detail));
    Ok(())
}

fn last_occurrence(schedule: &Schedule, now: i64) -> i64 {
    schedule
        .history
        .iter()
        .map(|run| run.due)
        .fold(now, i64::max)
}

pub fn validate_spec(spec: &ScheduleSpec) -> io::Result<()> {
    validate_text(&spec.title, &spec.prompt)
}

fn validate_text(title: &str, prompt: &str) -> io::Result<()> {
    if title.trim().is_empty() || title.len() > 120 || title.chars().any(char::is_control)
    {
        return Err(io::Error::other(
            "Enter a schedule name of up to 120 bytes.",
        ));
    }
    if prompt.trim().is_empty() || prompt.len() > INPUT_LIMIT {
        return Err(io::Error::other(
            "Enter task instructions of up to 256 KiB.",
        ));
    }
    Ok(())
}

fn valid_host(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 80
        && host
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b".-_".contains(&byte))
}

fn valid_provider_policy(account: &str, choices: &[ScheduleProvider]) -> bool {
    let codex = choices.is_empty()
        || choices
            .iter()
            .any(|choice| choice.provider == Provider::Codex);
    let scoped = (!codex && account.is_empty())
        || (account.len() == 64 && account.bytes().all(|ch| ch.is_ascii_hexdigit()));
    scoped
        && choices.iter().enumerate().all(|(index, choice)| {
            choice.valid()
                && !choices[..index]
                    .iter()
                    .any(|earlier| earlier.provider == choice.provider)
        })
}

fn validate_store(state: &Store) -> io::Result<()> {
    let mut ids = std::collections::HashSet::new();
    if state
        .owner_host
        .as_deref()
        .is_some_and(|owner| !valid_host(owner))
        || !management::valid_store(state)
        || !wakeups::valid_store(state)
        || state.schedules.len() > SCHEDULE_LIMIT
        || state.schedules.iter().any(|s| {
            s.id.is_empty()
                || s.id.len() > 80
                || !ids.insert(&s.id)
                || !s.workspace.is_absolute()
                || !valid_provider_policy(&s.account, &s.providers)
                || s.history.len() > HISTORY_LIMIT
                || s.history
                    .iter()
                    .any(|run| run.input_history.len() > INPUT_HISTORY_LIMIT)
                || s.next <= 0
                || validate_spec(&s.spec).is_err()
        })
    {
        return Err(io::Error::other("The schedule file is invalid."));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct Scratch(PathBuf);

    impl Scratch {
        fn create() -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "codex-scheduler-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            Self(path.canonicalize().unwrap())
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const ACCOUNT: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn fixture() -> ScheduleSpec {
        ScheduleSpec {
            title: "Fixture local schedule".into(),
            prompt: "Read the disposable fixture.".into(),
            cadence: Cadence {
                timezone: "UTC".into(),
                hour: 9,
                minute: 0,
                weekday: None,
            },
        }
    }

    #[test]
    fn an_interrupted_wakeup_keeps_its_saved_thread_and_cannot_replay() -> io::Result<()> {
        let root = Scratch::create();
        let file = root.0.join("wakeup.json");
        let now = 1_795_651_200;
        let id = "2f88c1eb-71ac-45df-b23c-a17f38086566";
        let thread = crate::claude_store::thread_id("11111111-1111-4111-8111-111111111111");
        let spec = WakeupSpec {
            thread: thread.clone(),
            due: now + 30,
            prompt: "Read the saved fixture.".into(),
            reason: "Check the fixture".into(),
        };
        let key = RunKey { schedule: id.into(), due: spec.due };
        let mut host = ScheduleBook::open_for_host(file.clone(), now, "wakeup-host")?;
        assert!(host.queue_wakeup(&root.0, id.into(), spec.clone(), now).is_ok());
        assert_eq!(host.cancel_wakeup(&root.0.join("other"), id), Err(WakeupError::NotFound));
        assert!(host.claim_due_for_host(now, None, false, |_| true, |_, _| true)?.is_none());
        let dispatch = host.claim_due_for_host(spec.due, None, false, |_| true, |_, provider| {
            provider == &WAKEUP_PROVIDER
        })?.expect("wakeup due");
        assert_eq!(dispatch.key, key);
        assert_eq!(dispatch.resume_thread.as_deref(), Some(thread.as_str()));
        host.update(&key, RunUpdate::Attached("unexpected replacement".into()))?;
        host.update(&key, RunUpdate::Phase(RunPhase::Running, String::new()))?;
        drop(host);

        let mut restarted = ScheduleBook::open_for_host(file, spec.due + 1, "wakeup-host")?;
        let run = restarted.run(&key).expect("interrupted wakeup");
        assert_eq!(run.thread.as_deref(), Some(thread.as_str()));
        assert_eq!(run.phase, RunPhase::Unknown);
        assert_eq!(run.last_confirmed_phase, Some(RunPhase::Running));
        assert!(restarted.queue_wakeup(&root.0, id.into(), spec.clone(), spec.due + 1).is_ok());
        assert!(restarted.claim_due_for_host(spec.due + 1, None, false, |_| true, |_, _| true)?.is_none());
        Ok(())
    }

    #[test]
    fn a_wakeup_rechecks_provider_access_at_dispatch() -> io::Result<()> {
        let root = Scratch::create();
        let mut book = ScheduleBook::open_for_host(root.0.join("wakeup.json"), 100, "wakeup-host")?;
        let id = "2f88c1eb-71ac-45df-b23c-a17f38086566";
        let spec = WakeupSpec {
            thread: crate::claude_store::thread_id("11111111-1111-4111-8111-111111111111"),
            due: 150,
            prompt: "Read the saved fixture.".into(),
            reason: "Check the fixture".into(),
        };
        assert!(book.queue_wakeup(&root.0, id.into(), spec, 100).is_ok());
        assert!(book.claim_due_for_host(150, None, true, |_| true, |_, _| false)?.is_none());
        let run = book.run(&RunKey { schedule: id.into(), due: 150 }).unwrap();
        assert_eq!(run.phase, RunPhase::Failed);
        assert!(book.next_due().is_none());
        Ok(())
    }

    #[test]
    fn uses_wall_time_and_skips_nonexistent_or_repeated_dst_occurrences() {
        let mut cadence = Cadence {
            timezone: "America/Toronto".into(),
            hour: 2,
            minute: 30,
            weekday: None,
        };
        assert_eq!(cadence.next_after(1_772_946_000).unwrap(), 1_773_037_800);
        cadence.weekday = Some(1);
        assert_eq!(cadence.next_after(1_772_946_000).unwrap(), 1_773_556_200);
        cadence.weekday = None;
        cadence.hour = 1;
        let first = cadence.next_after(1_793_505_600).unwrap();
        assert_eq!(first, 1_793_511_000);
        assert_eq!(cadence.next_after(first).unwrap(), 1_793_601_000);
        assert_eq!(cadence.next_after(first + 1800).unwrap(), 1_793_601_000);
    }

    #[test]
    fn keeps_utc_and_foundation_weekdays_in_saved_cadences() {
        let mut cadence = fixture().cadence;
        assert_eq!(cadence.next_after(0).unwrap(), 9 * 3600);
        cadence.weekday = Some(1);
        assert_eq!(cadence.next_after(0).unwrap(), 3 * 86400 + 9 * 3600);
        cadence.timezone = "Asia/Kathmandu".into();
        cadence.weekday = None;
        let midnight = "2026-12-04T00:00:00Z"
            .parse::<Timestamp>()
            .unwrap()
            .as_second();
        assert_eq!(
            cadence.next_after(midnight).unwrap(),
            midnight + 3 * 3600 + 15 * 60
        );
        assert!(cadence.next_after(i64::MAX).is_err());
    }

    #[test]
    fn durable_claim_and_lock_survive_an_interrupted_session() {
        let scratch = Scratch::create();
        let state = scratch.0.join("schedules.json");
        let now = 1_795_651_200;
        let mut book = ScheduleBook::open(state.clone(), now).unwrap();
        book.create(
            "first".into(),
            scratch.0.clone(),
            ACCOUNT.into(),
            fixture(),
            now,
        )
        .unwrap();
        let due = book.next_due().unwrap();
        assert!(ScheduleBook::open(state.clone(), now).is_err());
        assert_eq!(
            fs::metadata(&state).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(
            book.claim_due(due - 1, Some(ACCOUNT), |_| true)
                .unwrap()
                .is_none()
        );
        let run = book
            .claim_due(due, Some(ACCOUNT), |_| true)
            .unwrap()
            .unwrap();
        assert_eq!(run.key.due, due);
        assert!(
            book.claim_due(due, Some(ACCOUNT), |_| true)
                .unwrap()
                .is_none()
        );
        book.update(&run.key, RunUpdate::Attached("fixture-chat".into()))
            .unwrap();
        assert!(book.remove("first").is_err());
        drop(book);
        let mut restarted = ScheduleBook::open(state, due + 2).unwrap();
        let recovered = &restarted.entries()[0].history[0];
        assert!(recovered.phase == RunPhase::Unknown);
        assert_eq!(recovered.thread.as_deref(), Some("fixture-chat"));
        assert!(
            restarted
                .claim_due(due + 2, Some(ACCOUNT), |_| true)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn scheduled_responses_settle_only_the_matching_pending_prompt() -> io::Result<()> {
        let scratch = Scratch::create();
        let now = 1_795_651_200;
        let mut book = ScheduleBook::open(scratch.0.join("schedules.json"), now)?;
        book.create("first".into(), scratch.0.clone(), ACCOUNT.into(), fixture(), now)?;
        let run = book.claim_due(book.next_due().unwrap(), Some(ACCOUNT), |_| true)?.unwrap();
        book.update(&run.key, RunUpdate::Attached("fixture-chat".into()))?;
        for request in [10, 11] {
            book.update(&run.key, RunUpdate::InputRequested {
                request, provider: Provider::Codex, kind: InputKind::Approval,
            })?;
        }
        let active = |book: &ScheduleBook| book.entries()[0].history[0].clone();
        assert_eq!(active(&book).pending_input(), Some(10));
        book.update(&run.key, RunUpdate::InputFinished { request: 11, response_queued: true })?;
        assert_eq!(active(&book).pending_input(), Some(10));
        book.update(&run.key, RunUpdate::InputFinished { request: 10, response_queued: false })?;
        let finished = active(&book);
        assert_eq!(finished.phase, RunPhase::Running);
        assert_eq!(finished.input_history.iter().map(|entry| entry.state).collect::<Vec<_>>(),
                   [InputState::Closed, InputState::ResponseQueued]);
        Ok(())
    }

    #[test]
    fn missed_occurrences_and_workspace_scope_preserve_active_job_history() {
        let scratch = Scratch::create();
        let path = scratch.0.join("schedules.json");
        let now = 1_795_651_200;
        let mut book = ScheduleBook::open(path.clone(), now).unwrap();
        book.create(
            "first".into(),
            scratch.0.clone(),
            ACCOUNT.into(),
            fixture(),
            now,
        )
        .unwrap();
        let due = book.next_due().unwrap();
        assert!(book.claim_due(due, None, |_| true).unwrap().is_none());
        assert!(book.entries()[0].history[0].phase == RunPhase::Missed);
        let next = book.next_due().unwrap();
        let active = book
            .claim_due(next, Some(ACCOUNT), |_| true)
            .unwrap()
            .unwrap();
        assert!(
            book.claim_due(book.next_due().unwrap(), Some(ACCOUNT), |_| true)
                .unwrap()
                .is_none()
        );
        book.update(
            &active.key,
            RunUpdate::Phase(RunPhase::Completed, "finished".into()),
        )
        .unwrap();
        assert!(book.entries()[0].history[1].phase == RunPhase::Completed);
        assert!(book.entries()[0].history[2].phase == RunPhase::Missed);
        let future = book.next_due().unwrap();
        drop(book);
        let mut book = ScheduleBook::open(path, future + 1).unwrap();
        assert!(
            book.entries()[0]
                .history
                .last()
                .unwrap()
                .detail
                .contains("closed")
        );
        book.enable("first", false, future + 1).unwrap();
        assert!(book.next_due().is_none());
        book.enable("first", true, future + 100).unwrap();
        assert!(book.next_due().unwrap() > future + 100);
        book.remove("first").unwrap();
        assert!(book.entries().is_empty());
    }
}
