use super::engine_codex_journal::{TurnJournal, TurnRecord};
use super::*;

const RESTART_DELAYS: [Duration; 3] = [
    Duration::from_millis(250),
    Duration::from_secs(1),
    Duration::from_secs(4),
];
const STABLE_CONNECTION: Duration = Duration::from_secs(30);

pub(super) fn recovery_notice(outcome: &str) -> &'static str {
    match outcome {
        "completed" => "Codex confirmed the turn completed",
        "stopped" => "The turn is stopped",
        "interrupted" => PROVIDER_INTERRUPTED,
        "failed" => "Codex confirmed the turn failed",
        _ => "Codex could not confirm the turn outcome",
    }
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum AccountScope {
    Local(PathBuf),
    ChatGpt(String),
}

pub(super) enum RecoveryRead {
    Account,
    Workspace,
    Turn,
    Attach,
}

struct LostTurn {
    thread: String,
    id: String,
    workspace: PathBuf,
    native: bool,
    stop_requested: bool,
    notice: Option<Outcome>,
}

#[derive(Clone, Copy, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Outcome {
    Active,
    Completed,
    Interrupted,
    Stopped,
    Failed,
    Unknown,
}

impl Outcome {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Active => "unknown",
            Self::Completed => "completed",
            Self::Interrupted => "interrupted",
            Self::Stopped => "stopped",
            Self::Failed => "failed",
            Self::Unknown => "unknown",
        }
    }

    fn read(page: &Value, id: &str) -> Self {
        let mut matching = page["data"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|row| row["id"].as_str() == Some(id));
        let status = matching.next().and_then(|row| row["status"].as_str());
        if matching.next().is_some() {
            return Self::Unknown;
        }
        Self::status(status)
    }

    pub(super) fn status(status: Option<&str>) -> Self {
        match status {
            Some("inProgress") => Self::Active,
            Some("completed") => Self::Completed,
            Some("interrupted" | "cancelled" | "canceled") => Self::Interrupted,
            Some("failed") => Self::Failed,
            _ => Self::Unknown,
        }
    }

    pub(super) fn with_stop(self, stopped: bool) -> Self {
        if self == Self::Interrupted && stopped {
            Self::Stopped
        } else {
            self
        }
    }
}

#[derive(Default)]
pub(super) struct CodexRecovery {
    pub(super) retry_at: Option<Instant>,
    pub(super) attempts: usize,
    online_since: Option<Instant>,
    account: Option<AccountScope>,
    previous_account: Option<AccountScope>,
    turns: VecDeque<LostTurn>,
    account_mode: Option<&'static str>,
    journal: Option<TurnJournal>,
    load_journal: bool,
}

impl CodexRecovery {
    pub(super) fn for_owner(path: PathBuf, workspace: &Path) -> Self {
        Self {
            journal: Some(TurnJournal::open(path, workspace)),
            load_journal: true,
            ..Self::default()
        }
    }

    pub(super) fn workspace(&self, thread: &str) -> Option<&Path> {
        self.turns
            .iter()
            .find(|turn| turn.thread == thread)
            .map(|turn| turn.workspace.as_path())
    }

    fn matches_account(&self) -> bool {
        self.account.is_some() && self.account == self.previous_account
    }
}

impl Session<'_> {
    pub(super) fn journal_codex_acceptance(
        &mut self,
        thread: &str,
        turn: &str,
        workspace: &Path,
        native: bool,
    ) -> io::Result<()> {
        if workspace != self.workspace
            || self.compactions.contains_key(thread)
            || self
                .scheduled
                .as_ref()
                .is_some_and(|job| job.owns_thread(thread))
        {
            return Ok(());
        }
        let recovery = &mut self.codex_recovery;
        if let Some(journal) = &mut recovery.journal {
            journal.accept(TurnRecord {
                thread: thread.into(),
                turn: turn.into(),
                account: recovery.account.clone(),
                native,
                stop_requested: false,
                outcome: Outcome::Active,
            })?;
        }
        Ok(())
    }

    pub(super) fn journal_codex_stop(&mut self, thread: &str, turn: &str) {
        if let Some(journal) = &mut self.codex_recovery.journal
            && let Err(error) = journal.stop(thread, turn)
        {
            eprintln!("Could not save Codex Stop intent: {error}");
        }
    }

    pub(super) fn journal_codex_outcome(&mut self, thread: &str, turn: &str, outcome: Outcome) {
        if let Some(journal) = &mut self.codex_recovery.journal
            && let Err(error) = journal.finish(thread, turn, outcome)
        {
            eprintln!("Could not save the confirmed Codex turn outcome: {error}");
        }
    }

    fn load_owner_codex_turns(&mut self) -> io::Result<()> {
        if !std::mem::take(&mut self.codex_recovery.load_journal) {
            return Ok(());
        }
        let records = self
            .codex_recovery
            .journal
            .as_ref()
            .expect("owner recovery journal")
            .records()
            .clone();
        let account = self.codex_recovery.account.clone();
        for record in records {
            let matching = account.is_some() && record.account == account;
            if matching && record.outcome == Outcome::Active {
                self.codex_recovery.turns.push_back(LostTurn {
                    thread: record.thread,
                    id: record.turn,
                    workspace: self.workspace.into(),
                    native: record.native,
                    stop_requested: record.stop_requested,
                    notice: None,
                });
            } else if matching || record.outcome == Outcome::Active {
                let outcome = if matching {
                    record.outcome
                } else {
                    Outcome::Unknown
                };
                self.remember_recovered_codex_outcome(
                    &record.thread,
                    self.workspace.into(),
                    outcome.name(),
                )?;
            }
        }
        if !self.codex_recovery.turns.is_empty() {
            self.codex_recovery.previous_account = account;
        }
        Ok(())
    }

    pub(super) fn begin_codex_outage(&mut self) {
        let recovery = &mut self.codex_recovery;
        if recovery
            .online_since
            .take()
            .is_some_and(|since| since.elapsed() >= STABLE_CONNECTION)
        {
            recovery.attempts = 0;
        }
        if recovery.turns.is_empty() {
            recovery.previous_account = recovery.account.take();
        }
        for lost in &mut recovery.turns {
            lost.notice = None;
        }
        recovery.account = None;
        recovery.account_mode = None;
    }

    pub(super) fn track_lost_codex_turn(
        &mut self,
        thread: String,
        turn: ActiveTurn,
    ) -> io::Result<()> {
        let lost = LostTurn {
            thread,
            id: turn.id,
            workspace: turn.workspace,
            native: turn.native,
            stop_requested: turn.stop_requested,
            notice: None,
        };
        if self.codex_recovery.previous_account.is_none()
            || turn.generation != self.account_generation
        {
            return self.report_codex_recovery(lost, Outcome::Unknown);
        }
        self.codex_recovery.turns.push_back(lost);
        Ok(())
    }

    pub(super) fn schedule_codex_restart(&mut self) -> io::Result<()> {
        let recovery = &mut self.codex_recovery;
        if self.binary.as_os_str().is_empty()
            || (recovery.turns.is_empty() && self.owner_accounts.is_none())
        {
            return Ok(());
        }
        recovery.retry_at = RESTART_DELAYS
            .get(recovery.attempts)
            .map(|delay| Instant::now() + *delay);
        if recovery.retry_at.is_none() {
            self.abandon_codex_recovery()?;
        }
        Ok(())
    }

    pub(super) fn restart_codex_if_due(&mut self) -> io::Result<()> {
        if self
            .codex_recovery
            .retry_at
            .is_some_and(|due| due <= Instant::now())
        {
            self.codex_recovery.retry_at = None;
            self.codex_recovery.attempts += 1;
            return self.restart_codex();
        }
        Ok(())
    }

    pub(super) fn account_for_codex_recovery(
        &mut self,
        mode: &'static str,
        result: &Value,
    ) -> io::Result<()> {
        self.codex_recovery.account_mode = Some(mode);
        if mode == "ChatGPT" {
            return self.request(
                Pending::Recovery(RecoveryRead::Account),
                "accountSession/list",
                json!({"refreshWorkspaceMetadata": false}),
            );
        }
        // Local saved history can be checked while signed out. An API key's
        // type alone does not identify the account behind it.
        self.codex_recovery.account = if result.get("account") == Some(&Value::Null) {
            codex_profile(self.workspace).map(AccountScope::Local)
        } else {
            None
        };
        self.load_owner_codex_turns()?;
        self.recover_next_codex_turn()
    }

    pub(super) fn codex_recovery_response(
        &mut self,
        step: RecoveryRead,
        value: &Value,
    ) -> io::Result<()> {
        if matches!(step, RecoveryRead::Account) {
            self.codex_recovery.account =
                super::engine_schedules::account_fingerprint(value).map(AccountScope::ChatGpt);
            self.load_owner_codex_turns()?;
            return self.recover_next_codex_turn();
        }
        let Some(lost) = self.codex_recovery.turns.front() else {
            return Ok(());
        };
        if matches!(step, RecoveryRead::Workspace) {
            let thread = &value["thread"];
            if thread["id"].as_str() != Some(&lost.thread)
                || thread["ephemeral"] != false
                || !thread["cwd"]
                    .as_str()
                    .is_some_and(|cwd| native_workspace_matches(Path::new(cwd), &lost.workspace))
            {
                return self.finish_lost_codex_turn(Outcome::Unknown);
            }
            return self.request(
                Pending::Recovery(RecoveryRead::Turn),
                "thread/turns/list",
                json!({
                    "threadId":lost.thread, "limit":8, "itemsView":"summary"
                }),
            );
        }
        let saved = match step {
            RecoveryRead::Turn => Outcome::read(value, &lost.id),
            RecoveryRead::Attach => {
                let thread = &value["thread"];
                if thread["id"].as_str() != Some(&lost.thread)
                    || !thread["cwd"].as_str().is_some_and(|cwd| {
                        native_workspace_matches(Path::new(cwd), &lost.workspace)
                    })
                    || !self.resume_kept_profile(&lost.thread, value)
                {
                    return self.finish_lost_codex_turn(Outcome::Unknown);
                }
                match Outcome::read(&value["initialTurnsPage"], &lost.id) {
                    Outcome::Active
                        if thread.pointer("/status/type").and_then(Value::as_str)
                            != Some("active") =>
                    {
                        Outcome::Unknown
                    }
                    outcome => outcome,
                }
            }
            RecoveryRead::Account | RecoveryRead::Workspace => unreachable!(),
        };
        let outcome = match lost.notice {
            None => saved,
            Some(notice) if saved == Outcome::Active || saved == notice => notice,
            Some(_) => Outcome::Unknown,
        };
        if matches!(outcome, Outcome::Active) && matches!(step, RecoveryRead::Turn) {
            return self.request(
                Pending::Recovery(RecoveryRead::Attach),
                "thread/resume",
                json!({
                    "threadId":lost.thread, "excludeTurns":true, "initialTurnsPage":{"limit":8}
                }),
            );
        }
        self.finish_lost_codex_turn(outcome)
    }

    pub(super) fn finish_lost_codex_turn(&mut self, outcome: Outcome) -> io::Result<()> {
        let lost = self
            .codex_recovery
            .turns
            .pop_front()
            .expect("matching recovery request");
        if matches!(outcome, Outcome::Active) {
            self.accept_turn(
                lost.thread.clone(),
                &lost.id,
                lost.workspace,
                self.account_generation,
                lost.native,
                TurnOrigin::Background,
            )?;
            if let Some(turn) = self.turns.get_mut(&lost.thread) {
                turn.recovered = true;
            }
            self.event(Event::TurnRecoveryNotice {
                thread: lost.thread.clone(),
                status: "Reattached to the running Codex turn",
            })?;
            if lost.stop_requested {
                self.interrupt_codex_thread(&lost.thread)?;
            }
        } else {
            self.report_codex_recovery(lost, outcome)?;
        }
        self.recover_next_codex_turn()
    }

    pub(super) fn notice_codex_recovery(&mut self, thread: &str, value: &Value) {
        if !self.codex_recovery.matches_account() {
            return;
        }
        let status = Outcome::status(value["status"].as_str());
        if matches!(
            status,
            Outcome::Completed | Outcome::Failed | Outcome::Interrupted
        ) && let Some(lost) = self
            .codex_recovery
            .turns
            .iter_mut()
            .find(|lost| lost.thread == thread && value["id"].as_str() == Some(&lost.id))
        {
            lost.notice = Some(match lost.notice {
                Some(reported) if reported != status => Outcome::Unknown,
                _ => status,
            });
        }
    }

    fn recover_next_codex_turn(&mut self) -> io::Result<()> {
        if !self.codex_recovery.matches_account() {
            self.abandon_codex_recovery()?;
        }
        while self
            .codex_recovery
            .turns
            .front()
            .is_some_and(|lost| self.codex_writer_released(&lost.thread))
        {
            let lost = self
                .codex_recovery
                .turns
                .pop_front()
                .expect("released recovery turn");
            self.report_codex_recovery(lost, Outcome::Unknown)?;
        }
        if let Some(lost) = self.codex_recovery.turns.front() {
            return self.request(
                Pending::Recovery(RecoveryRead::Workspace),
                "thread/read",
                json!({"threadId":lost.thread, "includeTurns":false}),
            );
        }
        self.codex_recovery.previous_account = None;
        if let Some(mode) = self.codex_recovery.account_mode.take() {
            self.codex_recovery.online_since = Some(Instant::now());
            self.codex_down = None;
            self.announce_codex_account(mode)?;
        }
        Ok(())
    }

    pub(super) fn abandon_codex_recovery(&mut self) -> io::Result<()> {
        self.codex_recovery.previous_account = None;
        for lost in std::mem::take(&mut self.codex_recovery.turns) {
            self.report_codex_recovery(lost, Outcome::Unknown)?;
        }
        Ok(())
    }

    pub(super) fn codex_recovery_account_changed(&mut self) -> io::Result<()> {
        self.codex_recovery.account = None;
        self.codex_recovery.account_mode = None;
        self.abandon_codex_recovery()
    }

    fn announce_codex_account(&mut self, mode: &'static str) -> io::Result<()> {
        self.quota = (mode == "ChatGPT").then(Quota::default);
        self.event(Event::Account {
            mode,
            pid: self
                .process
                .as_ref()
                .map_or(0, |process| process.child.id()),
        })?;
        if let Some(status) = &mut self.owner_quota {
            status.codex = match mode {
                "ChatGPT" => UsageState::Ready,
                "Signed out" => UsageState::SignedOut,
                _ => UsageState::NoPlan,
            };
            if self.quota.is_some() {
                self.read_quota()?;
            }
        }
        Ok(())
    }

    fn report_codex_recovery(&mut self, lost: LostTurn, outcome: Outcome) -> io::Result<()> {
        let outcome = outcome.with_stop(lost.stop_requested);
        let status = match outcome {
            Outcome::Completed => "Ready",
            Outcome::Stopped => "Interrupted",
            _ => recovery_notice(outcome.name()),
        };
        self.journal_codex_outcome(&lost.thread, &lost.id, outcome);
        self.remember_recovered_codex_outcome(&lost.thread, lost.workspace, outcome.name())?;
        self.event(Event::TurnFinished {
            thread: lost.thread.clone(),
            status: status.into(),
            notice: None,
        })?;
        self.event(Event::TurnRecoveryNotice {
            thread: lost.thread,
            status: recovery_notice(outcome.name()),
        })
    }
}

pub(crate) fn codex_profile(workspace: &Path) -> Option<PathBuf> {
    let path = std::env::var_os("CODEX_HOME")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::home_dir().map(|home| home.join(".codex")))?;
    let path = workspace.join(path);
    Some(path.canonicalize().unwrap_or(path))
}
