use super::{Event, Goal, GoalLaunch, Pending, Session, decode_goal, engine_ollama, is_local_ollama_model, thread_id};
use serde_json::{Value, json};
use std::io;

pub(super) const ACTIVE_GOAL_LIMIT: usize = 8;

pub(super) fn valid_goal_fields(objective: &str, budget: Option<i64>) -> bool {
    !objective.is_empty() && objective.chars().count() <= 4000 && budget.is_none_or(|budget| budget > 0)
}

impl Session<'_> {
    pub(super) fn launch_goal(&mut self, mut launch: GoalLaunch) -> io::Result<()> {
        let objective = launch.objective.trim();
        if !valid_goal_fields(objective, launch.budget) || !launch.workspace.is_absolute() {
            return self.event(Event::GoalLaunchFailed(
                "Enter an objective of up to 4,000 characters and a positive token budget if needed.".into(),
            ));
        }
        if launch.thread != self.thread
            || self.login.is_some()
            || self.transient_requests() + 2 >= super::REQUEST_LIMIT
        {
            return self.event(Event::GoalLaunchFailed(
                "The chat or App Server changed. Try starting the goal again.".into(),
            ));
        }
        if self.goal_workspaces.len() >= ACTIVE_GOAL_LIMIT
            && launch
                .thread
                .as_ref()
                .is_none_or(|thread| !self.goal_workspaces.contains_key(thread))
        {
            return self.event(Event::GoalLaunchFailed(
                "Pause or finish an active goal before starting another.".into(),
            ));
        }
        launch.objective = objective.to_owned();
        if let Some(thread) = launch.thread.clone() {
            return self.activate_goal(&thread, launch, true);
        }
        let mut params = self.new_thread_params(&launch.workspace, launch.options.model.as_deref());
        if launch.options.model.as_deref().is_some_and(is_local_ollama_model) {
            let Some(local) = self.can_start_local_model(&launch.workspace, &launch.options) else {
                return self.event(Event::GoalLaunchFailed(engine_ollama::UNAVAILABLE.into()));
            };
            local.apply_to_start(&mut params);
        }
        self.request(
            Pending::GoalNew {
                launch,
                generation: self.account_generation,
            },
            "thread/start",
            params,
        )
    }

    pub(super) fn attach_new_goal(
        &mut self,
        launch: GoalLaunch,
        generation: u64,
        result: &Value,
    ) -> io::Result<()> {
        let Ok(thread) = thread_id(result) else {
            return self.event(Event::GoalLaunchFailed(
                "The App Server omitted the new goal chat ID.".into(),
            ));
        };
        if self.thread.is_some() || generation != self.account_generation {
            self.unsubscribe(&thread)?;
            return self.event(Event::GoalLaunchFailed(
                "The chat or account changed before the goal was started.".into(),
            ));
        }
        if !self.confirm_new_chat_route(&thread, &launch.workspace, &launch.options, result) {
            self.unsubscribe(&thread)?;
            return self.event(Event::GoalLaunchFailed(engine_ollama::UNAVAILABLE.into()));
        }
        self.remember_chat(&thread, &launch.workspace);
        self.load_history(thread.clone())?;
        self.activate_goal(&thread, launch, false)
    }

    fn activate_goal(&mut self, thread: &str, mut launch: GoalLaunch, has_history: bool) -> io::Result<()> {
        if self.prepare_ollama_turn(thread, &launch.workspace, &mut launch.options).is_err() {
            return self.event(Event::GoalLaunchFailed(engine_ollama::UNAVAILABLE.into()));
        }
        self.remember_chat(thread, &launch.workspace);
        let added_binding = self.goal_workspaces
            .insert(thread.to_owned(), launch.workspace.clone()).is_none();
        self.request_protected_goal(
            thread.to_owned(), launch.workspace, has_history,
            Pending::GoalLaunch {
                thread: thread.to_owned(), added_binding, generation: self.account_generation,
            },
            json!({"threadId":thread,"origin":"user","status":"active",
                   "objective":launch.objective,"tokenBudget":launch.budget}),
        )
    }

    pub(super) fn goal_launched(
        &mut self,
        thread: &str,
        added_binding: bool,
        result: &Value,
    ) -> io::Result<()> {
        let Some(goal) = decode_goal(&result["goal"]) else {
            return self.goal_launch_failed(
                thread,
                added_binding,
                "The App Server omitted the new goal state.".into(),
            );
        };
        self.track_goal(thread, Some(&goal))?;
        self.event(Event::GoalLaunched {
            thread: thread.to_owned(),
            goal,
        })
    }

    pub(super) fn goal_launch_failed(
        &mut self,
        thread: &str,
        added_binding: bool,
        message: String,
    ) -> io::Result<()> {
        if added_binding && !self.turns.contains_key(thread) {
            self.release_goal(thread)?;
        }
        self.event(Event::GoalLaunchFailed(message))
    }

    pub(super) fn track_goal(&mut self, thread: &str, goal: Option<&Goal>) -> io::Result<()> {
        if !goal.is_some_and(|goal| goal.status == "active") {
            return self.release_goal(thread);
        }
        if !self.goal_workspaces.contains_key(thread)
            && self.goal_workspaces.len() < ACTIVE_GOAL_LIMIT
            && let Some(workspace) = self
                .catalog_receipts
                .iter()
                .find(|(seen, _)| seen == thread)
                .map(|(_, workspace)| workspace.clone())
        {
            self.goal_workspaces.insert(thread.to_owned(), workspace);
        }
        if let Some(workspace) = self.goal_workspaces.get(thread).cloned() {
            self.protect_attached_goal(thread, workspace)?;
        }
        Ok(())
    }

    fn release_goal(&mut self, thread: &str) -> io::Result<()> {
        self.goal_checkpoints.remove(thread);
        if self.goal_workspaces.remove(thread).is_some()
            && self.thread.as_deref() != Some(thread)
            && !self.turns.contains_key(thread)
        {
            self.unsubscribe(thread)?;
        }
        Ok(())
    }
}
