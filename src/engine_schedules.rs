use super::{
    ApprovalTarget, Dispatch, Event, NativeInteraction, Pending, PendingApproval, Question, RunKey,
    RunPhase, RunUpdate, Session, SkillConsentReview, SkillReference, TurnOrigin, thread_id,
    valid_id,
};
use crate::quota::Provider;
use crate::schedules::{InputKind, ProviderDecision, ScheduleProvider};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::io;
use std::path::PathBuf;

pub(super) struct ScheduledTurn {
    work: Dispatch,
    generation: u64,
    thread: Option<String>,
    cancelling: bool,
    provider: Provider,
    next_choice: usize,
    submitted: bool,
    skill_review: Option<SkillConsentReview>,
    skill_answers: Option<Vec<(String, String)>>,
}

impl ScheduledTurn {
    pub(super) fn key(&self) -> &RunKey {
        &self.work.key
    }

    pub(super) fn workspace(&self) -> &std::path::Path {
        &self.work.workspace
    }

    pub(super) fn owns_thread(&self, thread: &str) -> bool {
        self.thread.as_deref() == Some(thread)
    }

    pub(super) fn uses_codex(&self) -> bool {
        self.provider == Provider::Codex
    }

    pub(super) fn waiting_to_submit(&self, thread: &str) -> bool {
        self.uses_codex() && self.owns_thread(thread) && !self.submitted
    }
}

fn skill_grants_file(project_catalog: Option<&std::path::Path>) -> Option<PathBuf> {
    if let Some(catalog) = project_catalog {
        return Some(catalog.with_extension("scheduled-skill-consent.json"));
    }
    let file = std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".codex")))?;
    file.is_absolute()
        .then(|| file.join("kraken-schedule-skill-consent.json"))
}

fn schedule_grant(account: &str, version: &str) -> String {
    format!("{:x}", Sha256::digest(format!("{account}\n{version}")))
}

fn scheduled_skill_references(prompt: &str) -> Vec<SkillReference> {
    super::skill_mentions(prompt)
        .into_iter()
        .map(|mention| mention.reference)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

pub(super) fn valid_skill_answers(questions: &[Question], answers: &[(String, String)]) -> bool {
    questions.len() == answers.len()
        && questions.iter().all(|question| {
            answers
                .iter()
                .filter(|(id, answer)| {
                    id == &question.id
                        && question.options.iter().any(|(option, _)| option == answer)
                })
                .count()
                == 1
        })
}

impl Session<'_> {
    pub(super) fn scheduled_accepts_input(&self, thread: &str) -> bool {
        self.scheduled
            .as_ref()
            .filter(|job| job.owns_thread(thread))
            .is_none_or(|job| {
                !job.cancelling
                    && (job.provider == Provider::Claude
                        || job.generation == self.account_generation)
            })
    }

    pub(super) fn resolve_schedule_account(&mut self) -> io::Result<()> {
        if self.requests.values().any(|(pending, _)| {
            matches!(pending, Pending::ScheduleAccount(generation) if *generation == self.account_generation)
        }) {
            return Ok(());
        }
        if self.transient_requests() >= super::REQUEST_LIMIT {
            return self.event(Event::ScheduleAccount(None));
        }
        self.request(
            Pending::ScheduleAccount(self.account_generation),
            "accountSession/list",
            json!({"refreshWorkspaceMetadata": false}),
        )
    }

    pub(super) fn accept_schedule_account(
        &mut self,
        generation: u64,
        result: &Value,
    ) -> io::Result<()> {
        if generation != self.account_generation {
            return Ok(());
        }
        self.schedule_account = account_fingerprint(result);
        self.event(Event::ScheduleAccount(self.schedule_account.clone()))
    }

    fn schedule_event(&self, key: &RunKey, update: RunUpdate) -> io::Result<()> {
        self.event(Event::ScheduledRun {
            key: key.clone(),
            update,
        })
    }

    pub(super) fn start_schedule(&mut self, work: Dispatch) -> io::Result<()> {
        if self.scheduled.is_some()
            || !work.workspace.is_absolute()
            || work.prompt.trim().is_empty()
            || work.prompt.len() > super::INPUT_LIMIT
            || work.resume_thread.as_ref().is_some_and(|thread| {
                !crate::claude_store::is_thread(thread)
                    || work.providers.as_deref() != Some(&[crate::schedules::WAKEUP_PROVIDER])
            })
        {
            return self.schedule_event(
                &work.key,
                RunUpdate::Phase(
                    RunPhase::Failed,
                    "The scheduled occurrence could not start.".into(),
                ),
            );
        }
        let key = work.key.clone();
        self.scheduled = Some(ScheduledTurn {
            work,
            generation: self.account_generation,
            thread: None,
            cancelling: false,
            provider: Provider::Codex,
            next_choice: 0,
            submitted: false,
            skill_review: None,
            skill_answers: None,
        });
        self.next_schedule_provider(&key, "First available authorized provider.")
    }

    fn next_schedule_provider(&mut self, key: &RunKey, mut reason: &'static str) -> io::Result<()> {
        loop {
            let Some(job) = self.scheduled.as_mut().filter(|job| job.key() == key) else {
                return Ok(());
            };
            if job.cancelling {
                return self.finish_schedule(
                    key,
                    RunPhase::Cancelled,
                    "Stopped before dispatch.".into(),
                );
            }
            let explicit = job.work.providers.is_some();
            let choice = match &job.work.providers {
                Some(choices) => choices.get(job.next_choice).cloned(),
                None => (job.next_choice == 0).then_some(ScheduleProvider {
                    provider: Provider::Codex,
                    model: None,
                }),
            };
            let Some(choice) = choice else {
                let detail = if job.next_choice == 0 {
                    "No provider in this schedule is authorized for the host workspace."
                } else {
                    reason
                };
                return self.finish_schedule(key, RunPhase::Failed, detail.into());
            };
            job.next_choice += 1;
            job.provider = choice.provider;
            job.generation = self.account_generation;
            job.thread = None;
            job.submitted = false;
            job.skill_review = None;
            job.skill_answers = None;
            let workspace = job.work.workspace.clone();
            let resume_thread = job.work.resume_thread.clone();
            let pinned_account = self.schedule_account.as_deref() == Some(&job.work.account);
            let unavailable = match choice.provider {
                Provider::Codex if self.process.is_none() => Some("Codex is unavailable."),
                Provider::Codex if self.login.is_some() || !pinned_account => {
                    Some("The schedule’s ChatGPT workspace is not connected.")
                }
                Provider::Codex if self.transient_requests() >= super::REQUEST_LIMIT => {
                    Some("Codex cannot admit another request.")
                }
                Provider::Claude if self.claude.setup().is_none() => {
                    Some("Claude Code is unavailable.")
                }
                _ => None,
            };
            if let Some(unavailable) = unavailable {
                if explicit {
                    self.schedule_provider_decision(key, choice, false, unavailable)?;
                }
                reason = unavailable;
                continue;
            }
            if explicit {
                self.schedule_provider_decision(key, choice.clone(), true, reason)?;
            }
            match choice.provider {
                Provider::Codex => {
                    if !explicit {
                        return self.schedule_quota_checked(key, choice.model, &Value::Null);
                    }
                    if self
                        .request(
                            Pending::ScheduleQuota(key.clone(), choice.model.clone()),
                            "account/rateLimits/read",
                            Value::Null,
                        )
                        .is_ok()
                    {
                        return Ok(());
                    }
                    reason = "Codex could not check availability before dispatch.";
                }
                Provider::Claude => {
                    match self.start_claude_schedule(key, workspace, choice.model.clone(), resume_thread.as_deref()) {
                        super::engine_claude::ScheduleStart::Queued(thread) => {
                            if let Some(job) = self.scheduled.as_mut() {
                                job.thread = Some(thread.clone());
                                job.submitted = true;
                            }
                            return self.schedule_event(key, RunUpdate::Attached(thread));
                        }
                        super::engine_claude::ScheduleStart::NotSent(detail) => reason = detail,
                    }
                }
            }
            // A failed preflight or chat creation has not sent the task prompt.
            if explicit {
                self.schedule_provider_decision(key, choice, false, reason)?;
            }
        }
    }

    fn schedule_provider_decision(
        &self,
        key: &RunKey,
        choice: ScheduleProvider,
        selected: bool,
        reason: &str,
    ) -> io::Result<()> {
        self.schedule_event(
            key,
            RunUpdate::Provider(ProviderDecision {
                choice,
                selected,
                reason: reason.into(),
            }),
        )
    }

    pub(super) fn schedule_quota_checked(
        &mut self,
        key: &RunKey,
        model: Option<String>,
        result: &Value,
    ) -> io::Result<()> {
        let Some(job) = self
            .scheduled
            .as_ref()
            .filter(|job| job.key() == key && job.uses_codex() && !job.submitted)
        else {
            return Ok(());
        };
        if job.cancelling || job.generation != self.account_generation {
            return self.finish_schedule(
                key,
                RunPhase::Cancelled,
                "Stopped before dispatch.".into(),
            );
        }
        let quota = &result["rateLimits"];
        if quota["spendControlReached"] == true
            || matches!(
                quota["rateLimitReachedType"].as_str(),
                Some(
                    "workspace_owner_credits_depleted"
                        | "workspace_member_credits_depleted"
                        | "workspace_owner_usage_limit_reached"
                        | "workspace_member_usage_limit_reached"
                )
            )
        {
            return self.next_schedule_provider(
                key,
                "Codex reported a workspace quota or spend limit before dispatch.",
            );
        }
        let mut params = json!({
            "cwd": job.work.workspace, "sandbox": "read-only",
            "approvalPolicy": "on-request", "ephemeral": false,
        });
        if let Some(model) = model {
            params["model"] = json!(model);
        }
        match self.request(Pending::ScheduleThread(key.clone()), "thread/start", params) {
            Ok(()) => Ok(()),
            Err(error) => {
                self.next_schedule_provider(key, "Codex could not open a chat before dispatch.")?;
                Err(error)
            }
        }
    }

    pub(super) fn scheduled_codex_down(&mut self) -> io::Result<()> {
        let Some(job) = self
            .scheduled
            .as_ref()
            .filter(|job| job.provider == Provider::Codex)
        else {
            return Ok(());
        };
        let key = job.key().clone();
        if !job.submitted
            && job.thread.is_some()
            && !scheduled_skill_references(&job.work.prompt).is_empty()
        {
            return self.finish_schedule(
                &key,
                RunPhase::Failed,
                "Codex disconnected during scheduled skill review. The prompt was not sent.".into(),
            );
        }
        if job.work.providers.is_some() && !job.submitted {
            return self.next_schedule_provider(&key, "Codex disconnected before dispatch.");
        }
        self.finish_schedule(
            &key,
            RunPhase::Unknown,
            "Codex stopped before confirming the outcome. This occurrence will not be retried."
                .into(),
        )
    }

    pub(super) fn schedule_thread_started(
        &mut self,
        key: &RunKey,
        result: &Value,
    ) -> io::Result<()> {
        let id = match thread_id(result) {
            Ok(id) => id,
            Err(_) => {
                return self.schedule_rejected(
                    key,
                    "The App Server omitted the scheduled chat ID.".into(),
                    true,
                );
            }
        };
        let Some(job) = self.scheduled.as_mut().filter(|job| job.key() == key) else {
            return self.unsubscribe(&id);
        };
        job.thread = Some(id.clone());
        let cancelled = job.cancelling || job.generation != self.account_generation;
        let prompt = job.work.prompt.clone();
        let workspace = job.work.workspace.clone();
        self.schedule_event(key, RunUpdate::Attached(id.clone()))?;
        if cancelled {
            self.unsubscribe(&id)?;
            return self.finish_schedule(
                key,
                RunPhase::Cancelled,
                "The run was stopped before sending its prompt.".into(),
            );
        }
        let references = scheduled_skill_references(&prompt);
        if !references.is_empty() {
            return self.start_schedule_skill_consent(key.clone(), workspace, references);
        }
        self.send_scheduled_prompt(key, id, prompt)
    }

    pub(super) fn schedule_skill_consent(
        &mut self,
        key: &RunKey,
        result: Result<SkillConsentReview, String>,
    ) -> io::Result<()> {
        let grant_file = skill_grants_file(self.project_catalog.as_deref());
        let Some(job) = self
            .scheduled
            .as_mut()
            .filter(|job| job.key() == key && job.uses_codex() && !job.submitted)
        else {
            return Ok(());
        };
        let Some(thread) = job.thread.clone() else {
            return Ok(());
        };
        if job.cancelling || job.generation != self.account_generation {
            return self.finish_schedule_before_send(
                key,
                &thread,
                RunPhase::Cancelled,
                "The scheduled skill review expired before sending.",
            );
        }
        let review = match result {
            Ok(review) => review,
            Err(error) => {
                return self.finish_schedule_before_send(key, &thread, RunPhase::Failed, &error);
            }
        };
        let remembered = grant_file
            .as_deref()
            .map(super::remembered_skill_versions)
            .unwrap_or_default();
        let approved = (job.skill_review.as_ref() == Some(&review))
            .then(|| job.skill_answers.take())
            .flatten();
        job.skill_answers = None;
        let mut questions = Vec::new();
        let mut skipped: BTreeSet<_> = review.unavailable.iter().cloned().collect();
        let mut remember = BTreeSet::new();
        for (index, disclosure) in review.disclosures.iter().enumerate() {
            let grant = disclosure
                .version
                .as_ref()
                .map(|version| schedule_grant(&job.work.account, version));
            let id = index.to_string();
            match approved
                .as_ref()
                .and_then(|answers| answers.iter().find(|(answer_id, _)| answer_id == &id))
            {
                Some((_, answer)) if answer == "Skip" => {
                    skipped.extend(disclosure.references.iter().cloned())
                }
                Some((_, answer)) if answer == "Allow Once" => {}
                Some((_, answer))
                    if answer == "Remember This Version"
                        && grant_file.is_some()
                        && grant.is_some() =>
                {
                    remember.extend(grant);
                }
                None if grant
                    .as_ref()
                    .is_some_and(|version| remembered.contains(version)) => {}
                _ => {
                    let mut options = vec![
                        (
                            "Skip".into(),
                            "Send this occurrence without the skill.".into(),
                        ),
                        (
                            "Allow Once".into(),
                            "Allow this skill for this occurrence.".into(),
                        ),
                    ];
                    if grant_file.is_some() && grant.is_some() {
                        options.push(("Remember This Version".into(), "Allow this version for this ChatGPT workspace and project on this machine.".into()));
                    }
                    questions.push(Question { id, title: format!("Use {}?", disclosure.name),
                        text: format!("{}\n\nCodex chooses the tool arguments. They can include text from the run chat and accessible project files. Existing tool approvals still apply.", disclosure.connections.join("\n\n")),
                        options, other: false, secret: false });
                }
            }
        }
        if !questions.is_empty() {
            if self.approvals.len() >= super::APPROVAL_LIMIT {
                return self.finish_schedule_before_send(
                    key,
                    &thread,
                    RunPhase::Failed,
                    "Too many approvals are pending to review the scheduled skill.",
                );
            }
            job.skill_review = Some(review);
            self.approval_serial += 1;
            let event = Event::Questions {
                request: self.approval_serial,
                questions: questions.clone(),
            };
            return self.register_approval(
                ApprovalTarget::ScheduleSkill {
                    key: key.clone(),
                    questions,
                },
                &thread,
                &event,
            );
        }
        let mut prompt = job.work.prompt.clone();
        for mention in super::skill_mentions(&prompt).into_iter().rev() {
            if skipped.contains(&mention.reference) {
                prompt.replace_range(mention.span, " ");
            }
        }
        if prompt.trim().is_empty() {
            return self.finish_schedule_before_send(
                key,
                &thread,
                RunPhase::Cancelled,
                "The scheduled prompt was empty after removing skipped skills.",
            );
        }
        if !remember.is_empty()
            && let Some(file) = grant_file
            && super::remember_skill_versions(&file, &remember).is_err()
        {
            return self.finish_schedule_before_send(
                key,
                &thread,
                RunPhase::Failed,
                "Kraken could not save the scheduled skill choice.",
            );
        }
        self.send_scheduled_prompt(key, thread, prompt)
    }

    pub(super) fn decide_scheduled_skills(
        &mut self,
        key: &RunKey,
        answers: Vec<(String, String)>,
    ) -> io::Result<()> {
        let Some(job) = self.scheduled.as_mut().filter(|job| {
            job.key() == key
                && !job.submitted
                && !job.cancelling
                && job.generation == self.account_generation
        }) else {
            return Ok(());
        };
        job.skill_answers = Some(answers);
        let workspace = job.work.workspace.clone();
        let references = scheduled_skill_references(&job.work.prompt);
        self.start_schedule_skill_consent(key.clone(), workspace, references)
    }

    pub(super) fn review_scheduled_skills(&self, key: &RunKey) -> io::Result<()> {
        if let Some(approval) = self.approvals.values().find(|approval| {
            matches!(&approval.target, ApprovalTarget::ScheduleSkill { key: run, .. } if run == key)
        }) && let ApprovalTarget::ScheduleSkill { questions, .. } = &approval.target {
            self.event(Event::Questions { request: approval.request, questions: questions.clone() })?;
        }
        Ok(())
    }

    fn finish_schedule_before_send(
        &mut self,
        key: &RunKey,
        thread: &str,
        phase: RunPhase,
        message: &str,
    ) -> io::Result<()> {
        self.cancel_pending_approvals(|approval| matches!(&approval.target, ApprovalTarget::ScheduleSkill { key: run, .. } if run == key))?;
        if self.thread.as_deref() != Some(thread) {
            let _ = self.unsubscribe(thread);
        }
        self.finish_schedule(key, phase, message.into())
    }

    fn send_scheduled_prompt(
        &mut self,
        key: &RunKey,
        id: String,
        prompt: String,
    ) -> io::Result<()> {
        if let Some(job) = self.scheduled.as_mut() {
            job.submitted = true;
            if job.work.prompt != prompt {
                job.work.prompt.clone_from(&prompt);
            }
            job.skill_review = None;
            job.skill_answers = None;
        }
        let params = json!({"threadId":id,"input":[{"type":"text","text":prompt}],
            "additionalContext":super::codex_harness_context()});
        if let Err(error) = self.request(Pending::ScheduleStart(key.clone()), "turn/start", params)
        {
            self.finish_schedule(
                key,
                RunPhase::Unknown,
                "Codex did not confirm the scheduled prompt. This occurrence will not be retried."
                    .into(),
            )?;
            return Err(error);
        }
        Ok(())
    }

    pub(super) fn schedule_turn_started(&mut self, key: &RunKey, result: &Value) -> io::Result<()> {
        let Some(thread) = self
            .scheduled
            .as_ref()
            .filter(|job| job.key() == key)
            .and_then(|job| job.thread.clone())
        else {
            return Ok(());
        };
        let Some(turn) = result
            .pointer("/turn/id")
            .and_then(Value::as_str)
            .filter(|id| valid_id(id))
        else {
            return self.schedule_timeout(key, false);
        };
        self.accept_scheduled_notification(&thread, turn)
            .map(|_| ())
    }

    pub(super) fn accept_scheduled_notification(
        &mut self,
        thread: &str,
        turn: &str,
    ) -> io::Result<bool> {
        let Some(job) = self
            .scheduled
            .as_ref()
            .filter(|job| job.owns_thread(thread))
        else {
            return Ok(false);
        };
        if self.turns.contains_key(thread) {
            return Ok(true);
        }
        let key = job.key().clone();
        let workspace = job.work.workspace.clone();
        let generation = job.generation;
        let cancelling = job.cancelling;
        self.accept_turn(
            thread.into(),
            turn,
            workspace,
            generation,
            false,
            TurnOrigin::Background,
        )?;
        if cancelling {
            self.send_schedule_interrupt(&key, thread)?;
        } else {
            self.schedule_event(&key, RunUpdate::Phase(RunPhase::Running, "".into()))?;
        }
        Ok(true)
    }

    pub(super) fn interrupt_schedule(&mut self, key: &RunKey) -> io::Result<()> {
        let Some(job) = self
            .scheduled
            .as_mut()
            .filter(|job| job.key() == key && !job.cancelling)
        else {
            return Ok(());
        };
        job.cancelling = true;
        let thread = job.thread.clone();
        let provider = job.provider;
        let submitted = job.submitted;
        self.schedule_event(key, RunUpdate::Phase(RunPhase::Cancelling, "".into()))?;
        if provider == Provider::Claude {
            if let Some(thread) = thread
                && self
                    .claude_interrupt_thread(&thread, super::engine_claude::ClaudeStop::RemoteUser)
                    .is_err()
            {
                if self.claude.turn_id(&thread).is_none() {
                    return self.lose_claude_schedule(
                        &thread,
                        "Claude Code disconnected before confirming cancellation.",
                    );
                }
                return self.schedule_interrupt_failed(
                    key,
                    "Claude Code could not be stopped. Try again.".into(),
                );
            }
            return Ok(());
        }
        if let Some(thread) = thread {
            if !submitted {
                return self.finish_schedule_before_send(
                    key,
                    &thread,
                    RunPhase::Cancelled,
                    "Stopped before sending the scheduled prompt.",
                );
            }
            if self.turns.contains_key(&thread) {
                self.send_schedule_interrupt(key, &thread)?;
            }
        }
        Ok(())
    }

    fn send_schedule_interrupt(&mut self, key: &RunKey, thread: &str) -> io::Result<()> {
        if self.transient_requests() >= super::REQUEST_LIMIT {
            return self.schedule_interrupt_failed(
                key,
                "The App Server is busy. Try stopping again.".into(),
            );
        }
        self.interrupt_codex_thread_with(thread, Pending::ScheduleInterrupt(key.clone()))
    }

    pub(super) fn scheduled_needs_input(&self, approval: &PendingApproval) -> io::Result<()> {
        let Some(job) = self
            .scheduled
            .as_ref()
            .filter(|job| job.owns_thread(&approval.thread) && !job.cancelling)
        else {
            return Ok(());
        };
        let kind = match &approval.interaction {
            NativeInteraction::Command { .. } => InputKind::Approval,
            NativeInteraction::Questions { .. }
                if matches!(approval.target, ApprovalTarget::ScheduleSkill { .. }) =>
            {
                InputKind::SkillConsent
            }
            NativeInteraction::Questions { .. } | NativeInteraction::McpElicitation { .. } => {
                InputKind::Questions
            }
            NativeInteraction::Permissions { .. } => InputKind::Permissions,
            NativeInteraction::ProjectChat { .. } => InputKind::ProjectChat,
        };
        self.schedule_event(
            job.key(),
            RunUpdate::InputRequested {
                request: approval.request,
                provider: job.provider,
                kind,
            },
        )
    }

    pub(super) fn scheduled_input_finished(
        &self,
        thread: &str,
        request: u64,
        response_queued: bool,
    ) -> io::Result<()> {
        if let Some(job) = self
            .scheduled
            .as_ref()
            .filter(|job| job.owns_thread(thread))
        {
            self.schedule_event(
                job.key(),
                RunUpdate::InputFinished {
                    request,
                    response_queued,
                },
            )?;
        }
        Ok(())
    }

    pub(super) fn scheduled_notification_finished(
        &mut self,
        thread: &str,
        params: &Value,
        status: &str,
    ) -> io::Result<()> {
        let Some(job) = self
            .scheduled
            .as_ref()
            .filter(|job| job.owns_thread(thread))
        else {
            return Ok(());
        };
        let key = job.key().clone();
        let (phase, detail) = match params.pointer("/turn/status").and_then(Value::as_str) {
            Some("completed") => (RunPhase::Completed, String::new()),
            Some("interrupted") => (RunPhase::Cancelled, String::new()),
            _ => (RunPhase::Failed, status.to_owned()),
        };
        self.finish_schedule(&key, phase, detail)
    }

    pub(super) fn schedule_rejected(
        &mut self,
        key: &RunKey,
        detail: String,
        before_acceptance: bool,
    ) -> io::Result<()> {
        let Some(job) = self
            .scheduled
            .as_ref()
            .filter(|job| job.key() == key && job.provider == Provider::Codex)
        else {
            return Ok(());
        };
        let explicit = job.work.providers.is_some();
        if let Some(thread) = self
            .scheduled
            .as_ref()
            .filter(|job| job.key() == key)
            .and_then(|job| job.thread.clone())
        {
            if self.turns.contains_key(&thread) {
                return Ok(());
            }
            if self.thread.as_deref() != Some(&thread) {
                let _ = self.unsubscribe(&thread);
            }
        }
        if explicit {
            if before_acceptance {
                return self.next_schedule_provider(
                    key,
                    "Codex rejected the occurrence before accepting a turn.",
                );
            }
            return self.finish_schedule(
                key,
                RunPhase::Unknown,
                "Codex did not confirm whether it accepted the scheduled prompt.".into(),
            );
        }
        self.finish_schedule(key, RunPhase::Failed, detail)
    }

    pub(super) fn schedule_interrupt_failed(
        &mut self,
        key: &RunKey,
        detail: String,
    ) -> io::Result<()> {
        if let Some(job) = self.scheduled.as_mut().filter(|job| job.key() == key) {
            job.cancelling = false;
            let phase = if self
                .approvals
                .values()
                .any(|request| job.owns_thread(&request.thread))
            {
                RunPhase::NeedsInput
            } else {
                RunPhase::Running
            };
            self.schedule_event(key, RunUpdate::Phase(phase, detail))?;
        }
        Ok(())
    }

    pub(super) fn schedule_timeout(&mut self, key: &RunKey, interrupt: bool) -> io::Result<()> {
        if interrupt {
            return self.schedule_interrupt_failed(
                key,
                "The App Server did not confirm the stop request.".into(),
            );
        }
        if let Some(job) = self.scheduled.as_ref().filter(|job| job.key() == key) {
            if job.provider != Provider::Codex {
                return Ok(());
            }
            if !job.submitted && job.work.providers.is_some() {
                return self.next_schedule_provider(key, "Codex timed out before dispatch.");
            }
        }
        if let Some(thread) = self
            .scheduled
            .as_ref()
            .filter(|job| job.key() == key)
            .and_then(|job| job.thread.clone())
        {
            if self.turns.contains_key(&thread) {
                return Ok(());
            }
            if self.thread.as_deref() != Some(&thread) {
                self.unsubscribe(&thread)?;
            }
        }
        self.finish_schedule(key, RunPhase::Unknown, "The App Server did not confirm the start. This occurrence will not be retried automatically.".into())
    }

    pub(super) fn finish_schedule(
        &mut self,
        key: &RunKey,
        phase: RunPhase,
        message: String,
    ) -> io::Result<()> {
        if let Some(job) = self.scheduled.take_if(|job| job.key() == key) {
            if let Some(thread) = job.work.resume_thread.as_deref().filter(|thread| job.owns_thread(thread)) {
                self.close_claude_wakeup(thread);
            }
            self.schedule_event(key, RunUpdate::Phase(phase, message))?;
        }
        Ok(())
    }

    pub(super) fn claude_schedule_prompt_written(&self, thread: &str) -> io::Result<()> {
        if let Some(job) = self.scheduled.as_ref().filter(|job| {
            job.provider == Provider::Claude && job.owns_thread(thread) && !job.cancelling
        }) {
            self.schedule_event(
                job.key(),
                RunUpdate::Phase(RunPhase::Running, String::new()),
            )?;
        }
        Ok(())
    }

    pub(super) fn claude_schedule_stop_write_failed(&mut self, thread: &str) -> io::Result<()> {
        let Some(job) = self.scheduled.as_ref().filter(|job| {
            job.provider == Provider::Claude && job.owns_thread(thread) && job.cancelling
        }) else {
            return Ok(());
        };
        let key = job.key().clone();
        self.clear_failed_claude_interrupt(thread);
        self.schedule_interrupt_failed(&key, "Claude Code could not be stopped. Try again.".into())
    }

    pub(super) fn finish_claude_schedule(
        &mut self,
        thread: &str,
        phase: RunPhase,
        message: &str,
    ) -> io::Result<()> {
        if let Some(job) = self
            .scheduled
            .as_ref()
            .filter(|job| job.provider == Provider::Claude && job.owns_thread(thread))
        {
            let key = job.key().clone();
            self.finish_schedule(&key, phase, message.into())?;
        }
        Ok(())
    }

    pub(super) fn claude_schedule_prompt(&self, key: &RunKey) -> Option<&str> {
        self.scheduled
            .as_ref()
            .filter(|job| job.key() == key)
            .map(|job| job.work.prompt.as_str())
    }
}

pub(super) fn account_fingerprint(result: &Value) -> Option<String> {
    use sha2::{Digest, Sha256};

    let active = result["activeSessionId"]
        .as_str()
        .filter(|id| valid_id(id))?;
    let session = result["sessions"].as_array()?.iter().find(|row| {
        row["sessionId"].as_str() == Some(active) && row["isActive"].as_bool() == Some(true)
    })?;
    let user = session["userId"]
        .as_str()
        .filter(|id| valid_id(id))
        .unwrap_or(active);
    let workspace = session["selectedWorkspaceAccountId"]
        .as_str()
        .filter(|id| valid_id(id))?;
    let value = format!("{user}\0{workspace}");
    Some(format!("{:x}", Sha256::digest(value.as_bytes())))
}
