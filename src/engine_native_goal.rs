use super::*;
use super::engine_goal_launch::{ACTIVE_GOAL_LIMIT, valid_goal_fields};
use sha2::{Digest, Sha256};

pub(crate) const NATIVE_GOAL_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct NativeGoal {
    pub objective: String,
    pub status: String,
    #[serde(default)]
    pub tokens: i64,
    #[serde(default)]
    pub budget: Option<i64>,
    pub revision: Option<String>,
    pub turn_id: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum NativeGoalChange {
    Start { objective: String, budget: Option<i64> },
    Pause { revision: String },
    Resume { revision: String },
    Stop { revision: String, turn_id: String },
}

impl NativeGoalChange {
    fn turn(&self) -> Option<&str> {
        match self {
            Self::Start { .. } | Self::Pause { .. } | Self::Resume { .. } => None,
            Self::Stop { turn_id, .. } => Some(turn_id),
        }
    }

    fn transition(&self) -> Option<(&str, &'static str, &'static str)> {
        match self {
            Self::Start { .. } => None,
            Self::Resume { revision } => Some((revision, "paused", "active")),
            Self::Pause { revision } | Self::Stop { revision, .. } => Some((revision, "active", "paused")),
        }
    }
}

pub(super) enum GoalStep {
    Create,
    VerifyWorkspace,
    ResumeLocal(engine_ollama::Binding),
    Read,
    RecheckActivation,
    Started,
    Changed,
    Interrupted(NativeGoal),
}

pub(super) struct NativeGoalRequest {
    pub(super) thread: String,
    pub(super) change: Option<NativeGoalChange>,
    workspace: PathBuf,
    account_generation: u64,
    deadline: Instant,
    reply: GoalReply,
}

enum GoalReply {
    View(Sender<Result<Option<NativeGoal>, NativeSendError>>),
    Created(Sender<Result<(String, NativeGoal), NativeSendError>>),
}

impl NativeGoalRequest {
    pub(super) fn reject(self, error: NativeSendError) {
        self.finish(Err(error));
    }

    fn finish(self, result: Result<Option<NativeGoal>, NativeSendError>) {
        match self.reply {
            GoalReply::View(reply) => { let _ = reply.send(result); }
            GoalReply::Created(reply) => {
                let _ = reply.send(result.and_then(|goal| {
                    goal.map(|goal| (self.thread, goal)).ok_or(NativeSendError::Unavailable)
                }));
            }
        }
    }
}

impl Session<'_> {
    pub(super) fn create_native_goal_chat(
        &mut self,
        workspace: PathBuf,
        objective: String,
        budget: Option<i64>,
        model: Option<String>,
        reply: Sender<Result<(String, NativeGoal), NativeSendError>>,
    ) -> io::Result<()> {
        let objective = objective.trim();
        let refusal = if !native_workspace_matches(&workspace, &workspace) {
            Some(NativeSendError::WrongWorkspace)
        } else if !valid_goal_fields(objective, budget) {
            Some(NativeSendError::InvalidInput)
        } else if model.as_deref().is_some_and(|id| engine_claude::is_model(id) || is_local_ollama_model(id)) {
            Some(NativeSendError::WrongProvider)
        } else if self.process.is_none() {
            Some(NativeSendError::Unavailable)
        } else if self.login.is_some() || self.transient_requests() >= REQUEST_LIMIT
            || self.native_goal_capacity_reached()
        {
            Some(NativeSendError::Busy)
        } else {
            None
        };
        if let Some(error) = refusal {
            let _ = reply.send(Err(error));
            return Ok(());
        }
        let mut params = self.new_thread_params(&workspace, model.as_deref());
        params["ephemeral"] = json!(false);
        let request = NativeGoalRequest {
            thread: String::new(),
            change: Some(NativeGoalChange::Start { objective: objective.into(), budget }),
            workspace,
            account_generation: self.account_generation,
            deadline: Instant::now() + NATIVE_GOAL_TIMEOUT,
            reply: GoalReply::Created(reply),
        };
        self.request(Pending::NativeGoal(request, GoalStep::Create), "thread/start", params)
    }

    pub(super) fn native_goal_request(
        &mut self,
        thread: String,
        workspace: PathBuf,
        mut change: Option<NativeGoalChange>,
        reply: Sender<Result<Option<NativeGoal>, NativeSendError>>,
    ) -> io::Result<()> {
        let refusal = if !valid_id(&thread) {
            Some(NativeSendError::InvalidInput)
        } else if claude_store::is_thread(&thread) {
            Some(NativeSendError::WrongProvider)
        } else if !native_workspace_matches(&workspace, &workspace) {
            Some(NativeSendError::WrongWorkspace)
        } else if self.process.is_none() {
            Some(NativeSendError::Unavailable)
        } else if self.transient_requests() >= REQUEST_LIMIT
            || change.as_ref().is_some_and(|_| self.goal_mutating(&thread))
        {
            Some(NativeSendError::Busy)
        } else {
            None
        };
        if let Some(error) = refusal {
            let _ = reply.send(Err(error));
            return Ok(());
        }
        if let Some(NativeGoalChange::Start { objective, budget }) = &mut change {
            *objective = objective.trim().to_owned();
            if !valid_goal_fields(objective, *budget) {
                let _ = reply.send(Err(NativeSendError::InvalidInput));
                return Ok(());
            }
        }
        // A thread opened by this owner has a verified workspace before its first turn is saved.
        let is_draft = self.unstarted_chats.contains(&thread)
            && self.native_draft_workspace(&thread).is_some_and(|bound| bound == workspace);
        let params = if is_draft {
            json!({"threadId":thread})
        } else {
            json!({"threadId":thread,"includeTurns":false})
        };
        let request = NativeGoalRequest {
            thread,
            workspace,
            change,
            account_generation: self.account_generation,
            deadline: Instant::now() + NATIVE_GOAL_TIMEOUT,
            reply: GoalReply::View(reply),
        };
        if is_draft {
            self.request(Pending::NativeGoal(request, GoalStep::Read), "thread/goal/get", params)
        } else {
            self.request(
                Pending::NativeGoal(request, GoalStep::VerifyWorkspace),
                "thread/read",
                params,
            )
        }
    }

    pub(super) fn goal_mutating(&self, thread: &str) -> bool {
        self.checkpoint_work.for_thread(thread).is_some_and(|capture| capture.goal_request().is_some())
            || self.requests.values().any(|(pending, _)| match pending {
            Pending::NativeGoal(request, _) => request.thread == thread && request.change.is_some(),
            Pending::Goal {
                thread: pending,
                show,
                ..
            } => pending == thread && *show,
            Pending::GoalLaunch {
                thread: pending, ..
            } => pending == thread,
            _ => false,
        })
    }

    pub(super) fn native_goal_response(
        &mut self,
        mut request: NativeGoalRequest,
        step: GoalStep,
        value: &Value,
    ) -> io::Result<()> {
        if request.account_generation != self.account_generation
            || request.deadline <= Instant::now()
        {
            request.reject(NativeSendError::Unavailable);
            return Ok(());
        }
        let thread = request.thread.as_str();
        let active_turn = self.turns.get(thread).map(|turn| turn.id.as_str());
        match step {
            GoalStep::Create => {
                let row = &value["thread"];
                if self.login.is_some()
                    || row["ephemeral"] != false
                    || row["archived"] == true
                    || !row["cwd"].as_str().is_some_and(|cwd| {
                        native_workspace_matches(Path::new(cwd), &request.workspace)
                    })
                {
                    request.reject(NativeSendError::Unavailable);
                    return Ok(());
                }
                match self.register_native_codex_chat(request.workspace.clone(), None, value) {
                    Ok(thread) => {
                        request.thread = thread;
                        self.activate_native_goal(request, true)
                    }
                    Err(error) => {
                        request.reject(error);
                        Ok(())
                    }
                }
            }
            GoalStep::VerifyWorkspace => {
                let row = &value["thread"];
                if row["id"].as_str() != Some(thread)
                    || row["ephemeral"] != false
                    || row["archived"] == true
                    || !row["cwd"].as_str().is_some_and(|cwd| {
                        native_workspace_matches(Path::new(cwd), &request.workspace)
                    })
                {
                    request.reject(NativeSendError::WrongWorkspace);
                    return Ok(());
                }
                if matches!(request.change.as_ref(), Some(NativeGoalChange::Start { .. } | NativeGoalChange::Resume { .. })) {
                    match self.replies.local_ollama_binding(thread) {
                        Ok(Some(binding)) if binding.workspace == request.workspace => {
                            let Ok(mut params) = self.resume_params(thread) else {
                                request.reject(NativeSendError::Unavailable);
                                return Ok(());
                            };
                            binding.apply(&mut params);
                            return self.request(
                                Pending::NativeGoal(request, GoalStep::ResumeLocal(binding)), "thread/resume", params,
                            );
                        }
                        Ok(None) if row["modelProvider"] != engine_ollama::PROVIDER => {}
                        _ => {
                            request.reject(NativeSendError::WrongProvider);
                            return Ok(());
                        }
                    }
                }
                let params = json!({"threadId":thread});
                self.request(
                    Pending::NativeGoal(request, GoalStep::Read),
                    "thread/goal/get",
                    params,
                )
            }
            GoalStep::ResumeLocal(binding) => {
                if !binding.confirms(value, thread) || !self.resume_kept_profile(thread, value) {
                    request.reject(NativeSendError::WrongProvider);
                    return Ok(());
                }
                self.mark_local_ollama_thread(thread);
                let params = json!({"threadId":thread});
                self.request(Pending::NativeGoal(request, GoalStep::Read), "thread/goal/get", params)
            }
            GoalStep::Read | GoalStep::RecheckActivation => {
                let goal = goal_view(&value["goal"], thread, active_turn);
                let Some(change) = request.change.as_ref() else {
                    request.finish(Ok(goal));
                    return Ok(());
                };
                let Some((revision, before, after)) = change.transition() else {
                    return self.start_native_goal(request, step, value);
                };
                if goal.as_ref().is_none_or(|goal| {
                    goal.revision.as_deref() != Some(revision)
                        || goal.status != before
                        || change
                            .turn()
                            .is_some_and(|expected| active_turn != Some(expected))
                }) {
                    request.reject(NativeSendError::Busy);
                    return Ok(());
                }
                if matches!(change, NativeGoalChange::Resume { .. })
                    && matches!(step, GoalStep::Read)
                    && !self.unstarted_chats.contains(thread)
                {
                    let thread = request.thread.clone();
                    let workspace = request.workspace.clone();
                    let params = json!({"threadId":thread});
                    return self.request_protected_goal_read(
                        thread, workspace, Pending::NativeGoal(request, GoalStep::RecheckActivation), params,
                    );
                }
                let params = json!({"threadId":thread,"status":after,"origin":"user"});
                if after == "active" {
                    if let Err(error) = self.prepare_ollama_turn(thread, &request.workspace, &mut TurnOptions::default()) {
                        request.reject(error);
                        return Ok(());
                    }
                    self.remember_chat(&request.thread, &request.workspace);
                }
                self.request(
                    Pending::NativeGoal(request, GoalStep::Changed),
                    "thread/goal/set",
                    params,
                )
            }
            GoalStep::Started => {
                let Some(NativeGoalChange::Start { objective, budget }) = request.change.as_ref() else {
                    unreachable!("only Start can await a newly started goal");
                };
                let value = &value["goal"];
                let Some(goal) = goal_view(value, thread, active_turn).filter(|goal| {
                    value["objective"].as_str() == Some(objective)
                        && budget.is_none_or(|budget| goal.budget == Some(budget))
                }) else {
                    request.reject(NativeSendError::Unavailable);
                    return Ok(());
                };
                self.track_goal(thread, decode_goal(value).as_ref())?;
                request.finish(Ok(Some(goal)));
                Ok(())
            }
            GoalStep::Changed => {
                let goal = goal_view(&value["goal"], thread, active_turn);
                let Some(goal) = goal.filter(|goal| {
                    request.change.as_ref().and_then(NativeGoalChange::transition).is_some_and(|(revision, _, after)| {
                        goal.status == after && goal.revision.as_deref() == Some(revision)
                    })
                }) else {
                    request.reject(NativeSendError::Busy);
                    return Ok(());
                };
                let stop = request
                    .change
                    .as_ref()
                    .and_then(NativeGoalChange::turn)
                    .filter(|expected| active_turn == Some(*expected))
                    .map(str::to_owned);
                let desktop_goal = decode_goal(&value["goal"]);
                self.track_goal(thread, desktop_goal.as_ref())?;
                self.event(Event::Goal {
                    thread: thread.to_owned(),
                    goal: desktop_goal,
                    show: false,
                })?;
                if stop.is_some() {
                    let thread = thread.to_owned();
                    self.interrupt_codex_thread_with(
                        &thread,
                        Pending::NativeGoal(request, GoalStep::Interrupted(goal)),
                    )
                } else {
                    request.finish(Ok(Some(goal)));
                    Ok(())
                }
            }
            GoalStep::Interrupted(goal) => {
                request.finish(Ok(Some(goal)));
                Ok(())
            }
        }
    }

    fn start_native_goal(
        &mut self, request: NativeGoalRequest, step: GoalStep, value: &Value,
    ) -> io::Result<()> {
        let thread = request.thread.clone();
        if !value.get("goal").is_some_and(Value::is_null) || self.codex_turn_claimed(&thread) {
            request.reject(NativeSendError::Busy);
            return Ok(());
        }
        let empty = self.unstarted_chats.contains(&thread);
        if !empty && matches!(step, GoalStep::Read) {
            let workspace = request.workspace.clone();
            let params = json!({"threadId":thread});
            return self.request_protected_goal_read(
                thread, workspace, Pending::NativeGoal(request, GoalStep::RecheckActivation), params,
            );
        }
        self.activate_native_goal(request, empty)
    }

    fn native_goal_capacity_reached(&self) -> bool {
        let starting = self.requests.values().filter(|(pending, _)| {
            matches!(pending, Pending::NativeGoal(_, GoalStep::Create | GoalStep::Started))
        }).count();
        self.goal_workspaces.len() + starting >= ACTIVE_GOAL_LIMIT
    }

    fn activate_native_goal(&mut self, request: NativeGoalRequest, empty: bool) -> io::Result<()> {
        if self.native_goal_capacity_reached() {
            request.reject(NativeSendError::Busy);
            return Ok(());
        }
        let Some(NativeGoalChange::Start { objective, budget }) = request.change.as_ref() else {
            unreachable!("a new goal needs an objective");
        };
        let thread = request.thread.clone();
        if let Err(error) = self.prepare_ollama_turn(&thread, &request.workspace, &mut TurnOptions::default()) {
            request.reject(error);
            return Ok(());
        }
        let params = json!({"threadId":thread,"origin":"user","status":"active",
                           "objective":objective,"tokenBudget":budget});
        self.remember_chat(&thread, &request.workspace);
        if empty {
            self.request_protected_goal(
                thread, request.workspace.clone(), false,
                Pending::NativeGoal(request, GoalStep::Started), params,
            )
        } else {
            self.request(Pending::NativeGoal(request, GoalStep::Started), "thread/goal/set", params)
        }
    }
}

fn goal_view(value: &Value, thread: &str, turn_id: Option<&str>) -> Option<NativeGoal> {
    if value["threadId"].as_str()? != thread {
        return None;
    }
    let goal = decode_goal(value)?;
    let revision = value["createdAt"].as_i64().map(|created| {
        let mut hash = Sha256::new();
        hash.update((thread.len() as u64).to_be_bytes());
        hash.update(thread.as_bytes());
        hash.update(created.to_be_bytes());
        hash.update(value["objective"].as_str().unwrap_or_default().as_bytes());
        format!("{:x}", hash.finalize())
    });
    Some(NativeGoal {
        objective: goal.objective,
        status: goal.status,
        tokens: goal.tokens,
        budget: goal.budget,
        revision,
        turn_id: turn_id.map(str::to_owned),
    })
}
