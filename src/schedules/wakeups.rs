use super::management::{AgentMonitorWakeup, AgentWakeup};
use super::{Dispatch, MISSED_GRACE, Run, RunKey, RunPhase, ScheduleBook, ScheduleProvider, Store};
use crate::claude_store;
use crate::quota::Provider;
use crate::engine::ReplyStore;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

const WAKEUP_LIMIT: usize = 32;
pub const WAKEUP_PROVIDER: ScheduleProvider = ScheduleProvider {
    provider: Provider::Claude,
    model: None,
};

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WakeupSpec {
    pub thread: String,
    pub due: i64,
    pub prompt: String,
    pub reason: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Wakeup {
    pub id: String,
    pub workspace: PathBuf,
    pub spec: WakeupSpec,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub monitor: Option<MonitorWait>,
    pub run: Option<Run>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MonitorRun {
    pub task_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
}

impl MonitorRun {
    pub(crate) fn valid_id(id: &str) -> bool {
        !id.is_empty()
            && id.len() <= 128
            && id.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
    }

    pub(crate) fn valid(&self) -> bool {
        Self::valid_id(&self.task_id) && self.run_id.as_deref().is_none_or(Self::valid_id)
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MonitorWait {
    pub target: MonitorRun,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<i64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MonitorOutcome {
    Completed,
    Failed,
    Stopped,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WakeupError {
    Invalid,
    Busy,
    NotFound,
    Unavailable,
}

impl WakeupSpec {
    fn valid(&self) -> bool {
        self.due > 0
            && claude_store::session_id(&self.thread).is_some_and(canonical_uuid)
            && super::validate_text(&self.reason, &self.prompt).is_ok()
    }
}

fn canonical_uuid(id: &str) -> bool {
    claude_store::is_uuid(id) && !id.bytes().any(|byte| byte.is_ascii_uppercase())
}

impl Wakeup {
    pub(super) fn due(&self) -> Option<i64> {
        self.run.is_none().then(|| {
            self.monitor.as_ref().and_then(|wait| wait.completed_at).unwrap_or(self.spec.due)
        })
    }

    pub(super) fn waiting_for_monitor(&self) -> bool {
        self.run.is_none() && self.monitor.as_ref().is_some_and(|wait| wait.completed_at.is_none())
    }

    pub(super) fn active(&self) -> Option<RunKey> {
        let run = self.run.as_ref().filter(|run| run.phase.active())?;
        Some(RunKey {
            schedule: self.id.clone(),
            due: run.due,
        })
    }

    fn uncompleted(&self) -> bool {
        self.run.as_ref().is_none_or(|run| run.phase.active())
    }

    pub(super) fn finish_pending(&mut self, phase: RunPhase, detail: &str) {
        self.run = Some(Run::new(
            self.spec.due,
            Some(self.spec.thread.clone()),
            phase,
            detail,
        ));
    }

    pub(super) fn claimable(&self, now: i64, busy: bool) -> bool {
        self.due()
            .is_some_and(|due| {
                due <= now
                    && (self.waiting_for_monitor() || !busy || now.saturating_sub(due) > MISSED_GRACE)
            })
    }
}

impl ScheduleBook {
    pub fn wakeups(&self, workspace: &Path) -> impl Iterator<Item = &Wakeup> {
        self.state
            .wakeups
            .iter()
            .filter(move |entry| entry.workspace == workspace)
    }

    pub fn queue_wakeup(
        &mut self,
        workspace: &Path,
        id: String,
        spec: WakeupSpec,
        now: i64,
    ) -> Result<Wakeup, WakeupError> {
        self.queue_wakeup_with_monitor(workspace, id, spec, None, now)
    }

    pub fn queue_monitor_wakeup(
        &mut self,
        workspace: &Path,
        id: String,
        spec: WakeupSpec,
        monitor: MonitorRun,
        now: i64,
    ) -> Result<Wakeup, WakeupError> {
        if !monitor.valid() {
            return Err(WakeupError::Invalid);
        }
        self.queue_wakeup_with_monitor(workspace, id, spec, Some(monitor), now)
    }

    fn queue_wakeup_with_monitor(
        &mut self,
        workspace: &Path,
        id: String,
        spec: WakeupSpec,
        monitor: Option<MonitorRun>,
        now: i64,
    ) -> Result<Wakeup, WakeupError> {
        if self.state.owner_host.is_none() || !workspace.is_absolute() || !canonical_uuid(&id) {
            return Err(WakeupError::Invalid);
        }
        if let Some(entry) = self.state.wakeups.iter().find(|entry| entry.id == id) {
            return if entry.workspace == workspace
                && entry.spec == spec
                && entry.monitor.as_ref().map(|wait| &wait.target) == monitor.as_ref()
            {
                Ok(entry.clone())
            } else {
                Err(WakeupError::Invalid)
            };
        }
        if !spec.valid() || spec.due <= now || self.get(&id).is_some() {
            return Err(WakeupError::Invalid);
        }
        if self
            .state
            .wakeups
            .iter()
            .any(|entry| entry.spec.thread == spec.thread && entry.uncompleted())
        {
            return Err(WakeupError::Busy);
        }
        let entry = Wakeup {
            id,
            workspace: workspace.into(),
            spec,
            monitor: monitor.map(|target| MonitorWait { target, completed_at: None }),
            run: None,
        };
        let oldest = (self.state.wakeups.len() == WAKEUP_LIMIT)
            .then(|| {
                self.state
                    .wakeups
                    .iter()
                    .position(|entry| {
                        // A cancelled wakeup must still reject a replay while its due time is in the future.
                        entry.spec.due <= now && !entry.uncompleted()
                    })
                    .ok_or(WakeupError::Busy)
            })
            .transpose()?;
        self.edit(|state| {
            if let Some(index) = oldest {
                state.wakeups.remove(index);
            }
            state.wakeups.push(entry.clone());
            state.wakeups.sort_by_key(|entry| entry.spec.due);
            Ok(entry)
        })
        .map_err(|_| WakeupError::Unavailable)
    }

    pub fn resolve_wakeup_monitor(
        &mut self,
        workspace: &Path,
        thread: &str,
        monitor: &MonitorRun,
        outcome: MonitorOutcome,
        now: i64,
    ) -> std::io::Result<()> {
        let Some(index) = self.state.wakeups.iter().position(|entry| {
            entry.workspace == workspace
                && entry.spec.thread == thread
                && entry.run.is_none()
                && now < entry.spec.due
                && entry.monitor.as_ref().is_some_and(|wait| {
                    wait.completed_at.is_none() && wait.target == *monitor
                })
        }) else {
            return Ok(());
        };
        self.edit(|state| {
            let entry = &mut state.wakeups[index];
            match outcome {
                MonitorOutcome::Completed => {
                    entry.monitor.as_mut().expect("matching Monitor wait").completed_at = Some(now);
                }
                MonitorOutcome::Failed => {
                    entry.finish_pending(RunPhase::Failed, "Claude reported that the Monitor failed.");
                }
                MonitorOutcome::Stopped => {
                    entry.finish_pending(RunPhase::Cancelled, "Claude reported that the Monitor stopped.");
                }
            }
            Ok(())
        })
    }

    pub fn lose_wakeup_monitor(&mut self, workspace: &Path, id: &str) -> std::io::Result<()> {
        let Some(index) = self.state.wakeups.iter().position(|entry| {
            entry.workspace == workspace && entry.id == id && entry.monitor.is_some() && entry.run.is_none()
        }) else {
            return Ok(());
        };
        self.edit(|state| {
            state.wakeups[index].finish_pending(
                RunPhase::Failed, "Claude disconnected before the Monitor wakeup could resume the chat.",
            );
            Ok(())
        })
    }

    pub fn queue_wakeup_after(
        &mut self,
        workspace: &Path,
        id: String,
        thread: String,
        request: AgentWakeup,
        now: i64,
    ) -> Result<Wakeup, WakeupError> {
        if !request.valid() {
            return Err(WakeupError::Invalid);
        }
        let due = self.wakeup_deadline(workspace, &id, now, request.delay_seconds)?;
        let spec = WakeupSpec { thread, due, prompt: request.prompt, reason: request.reason };
        self.queue_wakeup(workspace, id, spec, now)
    }

    pub fn queue_monitor_wakeup_after(
        &mut self,
        workspace: &Path,
        id: String,
        thread: String,
        request: AgentMonitorWakeup,
        monitor: MonitorRun,
        now: i64,
    ) -> Result<Wakeup, WakeupError> {
        if !request.valid() || request.task_id != monitor.task_id {
            return Err(WakeupError::Invalid);
        }
        let due = self.wakeup_deadline(workspace, &id, now, request.timeout_seconds)?;
        let spec = WakeupSpec { thread, due, prompt: request.prompt, reason: request.reason };
        self.queue_monitor_wakeup(workspace, id, spec, monitor, now)
    }

    fn wakeup_deadline(&self, workspace: &Path, id: &str, now: i64, seconds: u32) -> Result<i64, WakeupError> {
        match self.wakeups(workspace).find(|entry| entry.id == id) {
            Some(entry) => Ok(entry.spec.due),
            None => now.checked_add(i64::from(seconds)).ok_or(WakeupError::Invalid),
        }
    }

    pub fn cancel_wakeup(&mut self, workspace: &Path, id: &str) -> Result<Wakeup, WakeupError> {
        let index = self
            .state
            .wakeups
            .iter()
            .position(|entry| entry.id == id && entry.workspace == workspace)
            .ok_or(WakeupError::NotFound)?;
        if let Some(run) = &self.state.wakeups[index].run {
            return if run.phase == RunPhase::Cancelled {
                Ok(self.state.wakeups[index].clone())
            } else {
                Err(WakeupError::Busy)
            };
        }
        self.edit(|state| {
            let entry = &mut state.wakeups[index];
            entry.finish_pending(RunPhase::Cancelled, "Cancelled before the wakeup was sent.");
            Ok(entry.clone())
        })
        .map_err(|_| WakeupError::Unavailable)
    }
}

pub(super) fn valid_store(store: &Store) -> bool {
    (store.wakeups.is_empty() || store.owner_host.is_some())
        && store.wakeups.len() <= WAKEUP_LIMIT
        && store.wakeups.iter().enumerate().all(|(index, wakeup)| {
            canonical_uuid(&wakeup.id)
                && wakeup.workspace.is_absolute()
                && wakeup.spec.valid()
                && wakeup.monitor.as_ref().is_none_or(|wait| {
                    wait.target.valid()
                        && wait.completed_at.is_none_or(|at| at > 0 && at < wakeup.spec.due)
                })
                && !store.schedules.iter().any(|entry| entry.id == wakeup.id)
                && !store.wakeups[..index].iter().any(|entry| {
                    entry.id == wakeup.id
                        || (entry.spec.thread == wakeup.spec.thread
                            && entry.uncompleted()
                            && wakeup.uncompleted())
                })
                && wakeup.run.as_ref().is_none_or(|run| {
                    run.due == wakeup.spec.due
                        && run.thread.as_deref() == Some(wakeup.spec.thread.as_str())
                        && run.input_history.len() <= super::INPUT_HISTORY_LIMIT
                })
        })
}

pub(super) fn claim_due(
    wakeups: &mut [Wakeup],
    now: i64,
    busy: bool,
    known: impl Fn(&Path) -> bool,
    authorize: impl Fn(&Path, &ScheduleProvider) -> bool,
    can_resume: impl Fn(&str) -> bool,
) -> Option<Dispatch> {
    let mut dispatch = None;
    for wakeup in wakeups {
        if !wakeup.claimable(
            now,
            busy || dispatch.is_some() || !can_resume(&wakeup.spec.thread),
        ) {
            continue;
        }
        if wakeup.waiting_for_monitor() {
            wakeup.finish_pending(
                RunPhase::Missed,
                "The Monitor did not complete before the wakeup expired.",
            );
        } else if wakeup.due().is_some_and(|due| now.saturating_sub(due) > MISSED_GRACE) {
            wakeup.finish_pending(
                RunPhase::Missed,
                "The host could not run the wakeup at the scheduled time.",
            );
        } else if !super::known_workspace(&wakeup.workspace, &known)
            || !authorize(&wakeup.workspace, &WAKEUP_PROVIDER)
        {
            wakeup.finish_pending(
                RunPhase::Failed,
                "The host could not use Claude in this workspace.",
            );
        } else {
            wakeup.finish_pending(RunPhase::Starting, "");
            dispatch = Some(Dispatch {
                key: RunKey {
                    schedule: wakeup.id.clone(),
                    due: wakeup.spec.due,
                },
                workspace: wakeup.workspace.clone(),
                title: wakeup.spec.reason.clone(),
                prompt: wakeup.spec.prompt.clone(),
                account: String::new(),
                providers: Some(vec![WAKEUP_PROVIDER]),
                resume_thread: Some(wakeup.spec.thread.clone()),
            });
        }
    }
    dispatch
}

const MONITOR_HOST_RESTARTED: &str = "The Monitor wakeup ended when the Kraken schedule host restarted.";

pub(super) fn record_restarted_monitors(ledger: &Path, wakeups: &[Wakeup]) {
    let replies = ReplyStore::schedule_task_notices(ledger);
    // Save notices before settling the ledger. A retry uses the same notice UUID.
    for wakeup in wakeups.iter().filter(|wakeup| wakeup.waiting_for_monitor()) {
        let notice = claude_store::TaskNotice {
            id: wakeup.id.clone(),
            failed: true,
            text: MONITOR_HOST_RESTARTED.into(),
        };
        if let Err(error) = replies.remember_claude_task_notice(&wakeup.spec.thread, notice) {
            eprintln!("Couldn't save the restarted Monitor notice: {error}");
        }
    }
}

pub(super) fn recover(wakeups: &mut [Wakeup], now: i64) {
    for wakeup in wakeups {
        if let Some(run) = wakeup.run.as_mut().filter(|run| run.phase.active()) {
            run.mark_interrupted();
        } else if wakeup.waiting_for_monitor() && now < wakeup.spec.due {
            wakeup.finish_pending(RunPhase::Failed, MONITOR_HOST_RESTARTED);
        } else if wakeup.due().is_some_and(|due| {
            due <= now && (wakeup.monitor.is_none()
                || wakeup.waiting_for_monitor()
                || now.saturating_sub(due) > MISSED_GRACE)
        }) {
            let detail = if wakeup.waiting_for_monitor() {
                "The Monitor wakeup expired while the host was closed."
            } else {
                "The host was closed at the scheduled time."
            };
            wakeup.finish_pending(
                RunPhase::Missed,
                detail,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monitor_completion_survives_restart_and_stopped_watches_do_not_run() {
        let path = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(claude_store::new_session_id().unwrap());
        let workspace = path.parent().unwrap();
        let mut book = ScheduleBook::open_for_host(path.clone(), 100, "monitor-wakeup").unwrap();
        let monitor = MonitorRun { task_id: "build-watch".into(), run_id: None };
        let create = |book: &mut ScheduleBook, n, due| {
            let thread = format!("claude-11111111-1111-4111-8111-{n:012}");
            let id = claude_store::new_session_id().unwrap();
            book.queue_monitor_wakeup(
                workspace, id,
                WakeupSpec { thread, due, prompt: "Read the build result.".into(), reason: "Build finished".into() },
                monitor.clone(), 100,
            ).unwrap()
        };
        let complete = create(&mut book, 1, 140);
        let stopped = create(&mut book, 2, 140);
        let expired = create(&mut book, 3, 121);
        let cancelled = create(&mut book, 4, 140);
        let disconnected = create(&mut book, 5, 140);
        book.cancel_wakeup(workspace, &cancelled.id).unwrap();
        assert!(!book.host_due_when(119, None, |_| true));
        book.resolve_wakeup_monitor(workspace, &stopped.spec.thread, &monitor, MonitorOutcome::Stopped, 120).unwrap();
        book.resolve_wakeup_monitor(workspace, &complete.spec.thread, &monitor, MonitorOutcome::Completed, 121).unwrap();
        book.resolve_wakeup_monitor(workspace, &cancelled.spec.thread, &monitor, MonitorOutcome::Completed, 121).unwrap();
        drop(book);
        let mut book = ScheduleBook::open_for_host(path.clone(), 122, "monitor-wakeup").unwrap();
        let dispatch = book.claim_due_for_host_when(122, None, None, |_| true, |_, _| true, |_| true)
            .unwrap().unwrap();
        assert_eq!(dispatch.key.schedule, complete.id);
        assert_eq!(dispatch.resume_thread.as_deref(), Some(complete.spec.thread.as_str()));
        assert!(book.claim_due_for_host_when(140, None, None, |_| true, |_, _| true, |_| true)
            .unwrap().is_none());
        for (entry, phase) in [
            (&stopped, RunPhase::Cancelled), (&cancelled, RunPhase::Cancelled),
            (&expired, RunPhase::Missed), (&disconnected, RunPhase::Failed),
        ] {
            let run = book.run(&RunKey { schedule: entry.id.clone(), due: entry.spec.due }).unwrap();
            assert_eq!(run.phase, phase);
        }
        let replies = ReplyStore::schedule_task_notices(&path);
        for entry in [&expired, &disconnected] {
            let notices = replies.claude_task_notices(&entry.spec.thread);
            assert_eq!(notices.len(), 1);
            assert_eq!(notices[0].id, entry.id);
            assert_eq!(notices[0].text, MONITOR_HOST_RESTARTED);
        }
        for entry in [&complete, &stopped, &cancelled] {
            assert!(replies.claude_task_notices(&entry.spec.thread).is_empty());
        }
        book.queue_wakeup(
            workspace,
            claude_store::new_session_id().unwrap(),
            WakeupSpec { due: 150, ..disconnected.spec },
            140,
        ).unwrap();
        drop(book);
        std::fs::remove_file(&path).unwrap();
        std::fs::remove_file(path.with_extension("lock")).unwrap();
        std::fs::remove_dir_all(path.with_added_extension("task-notices")).unwrap();
    }

    #[test]
    fn a_relative_wakeup_keeps_the_acknowledged_deadline_until_the_chat_is_idle() {
        use super::super::{Cadence, ScheduleSpec};

        let path = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(claude_store::new_session_id().unwrap());
        let mut book = ScheduleBook::open_for_host(path.clone(), 100, "relative-wakeup").unwrap();
        let workspace = path.parent().unwrap();
        book.create(
            "recurring".into(),
            workspace.into(),
            "a".repeat(64),
            ScheduleSpec {
                title: "Regular schedule".into(),
                prompt: "Read the fixture.".into(),
                cadence: Cadence {
                    timezone: "UTC".into(),
                    hour: 0,
                    minute: 2,
                    weekday: None,
                },
            },
            100,
        )
        .unwrap();
        let id = "2f88c1eb-71ac-45df-b23c-a17f38086566";
        let thread = claude_store::thread_id("11111111-1111-4111-8111-111111111111");
        let request = AgentWakeup {
            delay_seconds: 1,
            prompt: "Read the fixture.".into(),
            reason: "Check the fixture".into(),
        };
        let queued = book
            .queue_wakeup_after(workspace, id.into(), thread.clone(), request.clone(), 100)
            .unwrap();
        assert_eq!(queued.spec.due, 101);
        assert_eq!(
            book.queue_wakeup_after(workspace, id.into(), thread.clone(), request, 102)
                .unwrap(),
            queued
        );
        assert!(!book.host_due_when(121, None, |_| false));
        assert!(
            book.claim_due_for_host_when(121, None, None, |_| true, |_, _| true, |_| false)
                .unwrap()
                .is_none()
        );
        let dispatch = book
            .claim_due_for_host_when(121, None, None, |_| true, |_, _| true, |_| true)
            .unwrap()
            .unwrap();
        assert_eq!(dispatch.key.due, 101);
        assert_eq!(dispatch.resume_thread.as_deref(), Some(thread.as_str()));
        assert_eq!(book.next_recurring_due(), Some(120));
        assert!(book.get("recurring").unwrap().history.is_empty());
        drop(book);
        std::fs::remove_file(&path).unwrap();
        std::fs::remove_file(path.with_extension("lock")).unwrap();
    }

    #[test]
    fn a_future_cancellation_survives_history_capacity() {
        let path = std::env::temp_dir().join(claude_store::new_session_id().unwrap());
        let mut book = ScheduleBook::open_for_host(path.clone(), 100, "wakeup-capacity").unwrap();
        let workspace = path.parent().unwrap();
        let spec = WakeupSpec {
            thread: claude_store::thread_id("11111111-1111-4111-8111-111111111111"),
            due: 200,
            prompt: "Read the fixture.".into(),
            reason: "Check the fixture".into(),
        };
        let first = "00000000-0000-4000-8000-000000000000";
        for n in 0..WAKEUP_LIMIT {
            let id = format!("00000000-0000-4000-8000-{n:012}");
            book.queue_wakeup(workspace, id.clone(), spec.clone(), 100)
                .unwrap();
            book.cancel_wakeup(workspace, &id).unwrap();
        }
        let overflow = "00000000-0000-4000-8000-000000001000";
        assert_eq!(
            book.queue_wakeup(workspace, overflow.into(), spec.clone(), 100),
            Err(WakeupError::Busy)
        );
        assert_eq!(
            book.queue_wakeup(workspace, first.into(), spec.clone(), 100)
                .unwrap()
                .run
                .unwrap()
                .phase,
            RunPhase::Cancelled
        );
        assert!(
            book.queue_wakeup(
                workspace,
                overflow.into(),
                WakeupSpec {
                    due: 300,
                    ..spec.clone()
                },
                201
            )
            .is_ok()
        );
        assert_eq!(
            book.queue_wakeup(workspace, first.into(), spec, 201),
            Err(WakeupError::Invalid)
        );
        drop(book);
        std::fs::remove_file(&path).unwrap();
        std::fs::remove_file(path.with_extension("lock")).unwrap();
    }
}
