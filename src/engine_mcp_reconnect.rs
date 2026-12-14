use super::*;

const BACKOFF: [Duration; 3] = [
    Duration::from_millis(250),
    Duration::from_secs(1),
    Duration::from_secs(4),
];
const UNLOAD_POLL: Duration = Duration::from_millis(100);
const UNLOAD_CHECKS: u8 = 5;

pub(super) struct McpReconnect {
    workspace: PathBuf,
    generation: u64,
    attempt: usize,
    next: Option<(Instant, McpReconnectStep)>,
    resume: Option<Value>,
    switching: bool,
    servers: VecDeque<String>,
}

#[derive(Clone)]
pub(super) enum McpReconnectStep {
    Read,
    Queue,
    Goal,
    ConfirmIdle,
    Unsubscribe,
    CheckUnloaded(u8),
    Resume { fresh: bool },
    Inventory(String),
}

impl Session<'_> {
    pub(super) fn start_mcp_reconnect(&mut self, thread: &str, workspace: &Path) -> bool {
        if self.mcp_reconnects.contains_key(thread) {
            return true;
        }
        if !self.stale_mcp.contains_key(thread)
            || self.mcp_retries_exhausted.contains(thread)
            || !self.can_reconnect_mcp(thread, workspace)
        {
            return false;
        }
        self.mcp_reconnects.insert(
            thread.into(),
            McpReconnect {
                workspace: workspace.into(),
                generation: self.account_generation,
                attempt: 0,
                next: Some((Instant::now() + BACKOFF[0], McpReconnectStep::Read)),
                resume: None,
                switching: false,
                servers: VecDeque::new(),
            },
        );
        true
    }

    fn can_reconnect_mcp(&self, thread: &str, workspace: &Path) -> bool {
        self.process.is_some()
            && self.codex_down.is_none()
            && !self.writer_handoff_pending()
            && !self.codex_writer_released(thread)
            && !self.goal_mutating(thread)
            && self.allows_native_workspace(workspace)
            && self.provider_source_idle(thread, workspace)
    }

    pub(super) fn mcp_switching(&self, thread: &str) -> bool {
        self.mcp_reconnects
            .get(thread)
            .is_some_and(|job| job.switching)
    }

    pub(super) fn mcp_reconnect_holds_a_chat(&self) -> bool {
        self.mcp_reconnects.values().any(|job| job.switching)
    }

    pub(super) fn mcp_reconnect_deadline(&self) -> Option<Instant> {
        self.mcp_reconnects
            .values()
            .filter_map(|job| job.next.as_ref().map(|(due, _)| *due))
            .min()
    }

    pub(super) fn poll_mcp_reconnects(&mut self, now: Instant) -> io::Result<()> {
        let due: Vec<_> = self
            .mcp_reconnects
            .iter_mut()
            .filter_map(|(thread, job)| {
                job.next
                    .take_if(|(due, _)| *due <= now)
                    .map(|(_, step)| (thread.clone(), step))
            })
            .collect();
        for (thread, step) in due {
            self.request_mcp_reconnect(&thread, step)?;
        }
        Ok(())
    }

    fn request_mcp_reconnect(&mut self, thread: &str, step: McpReconnectStep) -> io::Result<()> {
        let Some(job) = self.mcp_reconnects.get(thread) else {
            return Ok(());
        };
        if !self.mcp_reconnect_scope_current(thread, job) {
            self.mcp_reconnects.remove(thread);
            return Ok(());
        }
        use McpReconnectStep::*;
        let (method, params) = match &step {
            Read | ConfirmIdle | CheckUnloaded(_) => (
                "thread/read",
                json!({"threadId":thread,"includeTurns":false}),
            ),
            Queue => ("thread/queue/list", json!({"threadId":thread,"limit":1})),
            Goal => ("thread/goal/get", json!({"threadId":thread})),
            Unsubscribe => ("thread/unsubscribe", json!({"threadId":thread})),
            Resume { .. } => (
                "thread/resume",
                job.resume.clone().expect("verified resume parameters"),
            ),
            Inventory(server) => (
                "mcpServerStatus/list",
                json!({
                    "threadId":thread,"serverName":server,"limit":1,"detail":"toolsAndAuthOnly"
                }),
            ),
        };
        if matches!(step, ConfirmIdle | Resume { .. }) {
            self.mcp_reconnects
                .get_mut(thread)
                .expect("validated reconnect")
                .switching = true;
        }
        self.request(Pending::McpReconnect(thread.into(), step), method, params)
    }

    pub(super) fn mcp_reconnect_failed(
        &mut self,
        thread: &str,
        step: McpReconnectStep,
    ) -> io::Result<()> {
        if matches!(
            step,
            McpReconnectStep::Unsubscribe | McpReconnectStep::CheckUnloaded(_)
        ) {
            // The unsubscribe may have succeeded even when its response was lost.
            return self.request_mcp_reconnect(thread, McpReconnectStep::Resume { fresh: false });
        }
        if let Some(job) = self.mcp_reconnects.get_mut(thread) {
            job.switching = false;
            job.attempt += 1;
            if let Some(delay) = BACKOFF.get(job.attempt) {
                job.next = Some((Instant::now() + *delay, McpReconnectStep::Read));
            } else {
                self.mcp_reconnects.remove(thread);
                self.mcp_retries_exhausted.insert(thread.into());
            }
        }
        Ok(())
    }

    pub(super) fn mcp_reconnect_response(
        &mut self,
        thread: &str,
        step: McpReconnectStep,
        value: &Value,
    ) -> io::Result<()> {
        let Some(job) = self.mcp_reconnects.get(thread) else {
            return Ok(());
        };
        if !self.mcp_reconnect_scope_current(thread, job) {
            self.mcp_reconnects.remove(thread);
            return Ok(());
        }
        let row = &value["thread"];
        let same_chat = || {
            row["id"] == thread
                && row["ephemeral"] == false
                && row["cwd"]
                    .as_str()
                    .is_some_and(|cwd| native_workspace_matches(Path::new(cwd), &job.workspace))
        };
        let status = row["status"]["type"].as_str();
        use McpReconnectStep::*;
        match step {
            Read if same_chat() && matches!(status, Some("idle" | "notLoaded")) => {
                let Ok(provider) = saved_codex_provider(row) else {
                    return self.cancel_mcp_reconnect(thread);
                };
                let Ok(saved) = self.resume_params(thread) else {
                    return self.cancel_mcp_reconnect(thread);
                };
                let local = match self.replies.local_ollama_binding(thread) {
                    Ok(local) => local,
                    Err(_) => return self.cancel_mcp_reconnect(thread),
                };
                if local
                    .as_ref()
                    .is_some_and(|local| local.workspace != job.workspace)
                    || local.is_none() && provider == Some(engine_ollama::PROVIDER)
                {
                    return self.cancel_mcp_reconnect(thread);
                }
                let mut params = json!({"threadId":thread,"cwd":job.workspace,"excludeTurns":true});
                if let Some(profile) = saved.get("permissions") {
                    params["permissions"] = profile.clone();
                }
                if let Some(provider) = provider {
                    params["modelProvider"] = json!(provider);
                }
                if let Some(local) = local {
                    local.apply(&mut params);
                }
                self.mcp_reconnects
                    .get_mut(thread)
                    .expect("validated reconnect")
                    .resume = Some(params);
                let next = if status == Some("notLoaded") {
                    Resume { fresh: true }
                } else {
                    Queue
                };
                self.request_mcp_reconnect(thread, next)
            }
            Queue
                if value["data"].as_array().is_some_and(Vec::is_empty)
                    && value["nextCursor"].is_null() =>
            {
                self.request_mcp_reconnect(thread, Goal)
            }
            Goal if value.get("goal").is_some_and(|goal| {
                goal.is_null()
                    || matches!(
                        goal["status"].as_str(),
                        Some("paused" | "complete" | "blocked" | "budgetLimited" | "usageLimited")
                    )
            }) =>
            {
                self.request_mcp_reconnect(thread, ConfirmIdle)
            }
            ConfirmIdle if same_chat() && status == Some("idle") => {
                self.request_mcp_reconnect(thread, Unsubscribe)
            }
            Unsubscribe => self.wait_for_mcp_unload(thread, UNLOAD_CHECKS),
            CheckUnloaded(_) if same_chat() && status == Some("notLoaded") => {
                self.request_mcp_reconnect(thread, Resume { fresh: true })
            }
            CheckUnloaded(remaining) if same_chat() && status == Some("idle") && remaining > 1 => {
                self.wait_for_mcp_unload(thread, remaining - 1)
            }
            CheckUnloaded(_) if same_chat() => {
                self.request_mcp_reconnect(thread, Resume { fresh: false })
            }
            Resume { fresh: true }
                if same_chat()
                    && self.resume_kept_profile(thread, value)
                    && job
                        .resume
                        .as_ref()
                        .and_then(|params| params["modelProvider"].as_str())
                        .is_none_or(|provider| codex_provider_matches(value, provider)) =>
            {
                let job = self
                    .mcp_reconnects
                    .get_mut(thread)
                    .expect("validated reconnect");
                job.switching = false;
                job.servers = self
                    .stale_mcp
                    .get(thread)
                    .into_iter()
                    .flatten()
                    .cloned()
                    .collect();
                self.next_mcp_inventory(thread)
            }
            Resume { .. } => self.mcp_reconnect_failed(thread, step),
            Inventory(server) => {
                if refreshed_catalog(value, &server)
                    && let Some(stale) = self.stale_mcp.get_mut(thread)
                {
                    stale.remove(&server);
                }
                self.next_mcp_inventory(thread)
            }
            _ => self.cancel_mcp_reconnect(thread),
        }
    }

    fn wait_for_mcp_unload(&mut self, thread: &str, remaining: u8) -> io::Result<()> {
        let job = self
            .mcp_reconnects
            .get_mut(thread)
            .expect("validated reconnect");
        job.next = Some((
            Instant::now() + UNLOAD_POLL,
            McpReconnectStep::CheckUnloaded(remaining),
        ));
        Ok(())
    }

    fn mcp_reconnect_scope_current(&self, thread: &str, job: &McpReconnect) -> bool {
        job.generation == self.account_generation
            && if job.switching {
                self.process.is_some()
                    && !self.codex_writer_released(thread)
                    && self.allows_native_workspace(&job.workspace)
            } else {
                self.can_reconnect_mcp(thread, &job.workspace)
            }
    }

    fn next_mcp_inventory(&mut self, thread: &str) -> io::Result<()> {
        let job = self
            .mcp_reconnects
            .get_mut(thread)
            .expect("validated reconnect");
        if let Some(server) = job.servers.pop_front() {
            return self.request_mcp_reconnect(thread, McpReconnectStep::Inventory(server));
        }
        if self
            .stale_mcp
            .get(thread)
            .is_some_and(|servers| !servers.is_empty())
        {
            self.mcp_reconnect_failed(thread, McpReconnectStep::Read)
        } else {
            self.stale_mcp.remove(thread);
            self.mcp_retries_exhausted.remove(thread);
            self.cancel_mcp_reconnect(thread)
        }
    }

    fn cancel_mcp_reconnect(&mut self, thread: &str) -> io::Result<()> {
        self.mcp_reconnects.remove(thread);
        Ok(())
    }
}

fn refreshed_catalog(value: &Value, server: &str) -> bool {
    let Some(rows) = value["data"].as_array() else {
        return false;
    };
    if !value["nextCursor"].is_null() {
        return false;
    }
    match rows.as_slice() {
        [] => true, // Exact server selector now reports no configured server.
        [row] if row["name"] == server => match row["runtimeStatus"].as_str() {
            Some("connected") => row["tools"].is_object() && row["toolsError"].is_null(),
            Some("disabled" | "authenticationRequired") => true,
            _ => false,
        },
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refresh_must_confirm_the_selected_server_and_a_complete_catalog() {
        let mut inventory =
            json!({"data": [{"name":"other", "runtimeStatus":"connected", "tools":{}}]});
        assert!(!refreshed_catalog(&inventory, "fixture"));
        let row = &mut inventory["data"][0];
        row["name"] = json!("fixture");
        row["toolsError"] = json!("old tools from a failed connection");
        assert!(!refreshed_catalog(&inventory, "fixture"));
        inventory["data"][0]["toolsError"] = Value::Null;
        assert!(refreshed_catalog(&inventory, "fixture"));
        inventory["nextCursor"] = json!("more");
        assert!(!refreshed_catalog(&inventory, "fixture"));
    }
}
