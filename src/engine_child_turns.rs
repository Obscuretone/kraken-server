use super::{
    APPROVAL_LIMIT, Attribution, INPUT_LIMIT, McpResponse, Pending, Session, TurnOrigin,
    codex_approval_denial, native_workspace_matches, valid_id,
};
use serde_json::{Value, json};
use std::io;
use std::path::Path;

pub(super) struct ChildTurn {
    thread: String,
    turn: String,
    generation: u64,
    attribution: Attribution,
    pub(super) deferred: Vec<Value>,
    deferred_bytes: usize,
    finished: Option<Value>,
}

impl Session<'_> {
    pub(super) fn read_child_turn(&mut self, thread: &str, turn: &Value) -> io::Result<()> {
        let Some(id) = turn["id"].as_str().filter(|id| valid_id(id)) else {
            return Ok(());
        };
        if turn["status"] != "inProgress"
            || !valid_id(thread)
            || self.turns.is_empty() && self.codex_work.is_empty()
            || self.requests.values().any(|(pending, _)| {
                matches!(pending, Pending::ChildTurn(probe) if probe.thread == thread && probe.turn == id)
            })
        {
            return Ok(());
        }
        self.request(
            Pending::ChildTurn(Box::new(ChildTurn {
                thread: thread.into(),
                turn: id.into(),
                generation: self.account_generation,
                attribution: Attribution::from_metadata(turn),
                deferred: Vec::new(),
                deferred_bytes: 0,
                finished: None,
            })),
            "thread/read",
            json!({"threadId": thread, "includeTurns": false}),
        )
    }

    pub(super) fn buffer_child_event(&mut self, frame: &Value) -> bool {
        let params = &frame["params"];
        let Some(thread) = params["threadId"].as_str() else {
            return false;
        };
        let method = frame["method"].as_str().unwrap_or_default();
        let turn = if method == "turn/completed" {
            params["turn"]["id"].as_str()
        } else {
            params["turnId"].as_str()
        };
        let Some(probe) = self
            .requests
            .values_mut()
            .find_map(|(pending, _)| match pending {
                Pending::ChildTurn(probe)
                    if probe.generation == self.account_generation
                        && probe.thread == thread
                        && (turn == Some(probe.turn.as_str())
                            || method == "serverRequest/resolved"
                                && probe.deferred.iter().any(|queued| {
                                    queued
                                        .get("id")
                                        .is_some_and(|id| id == &params["requestId"])
                                })) =>
                {
                    Some(probe)
                }
                _ => None,
            })
        else {
            return false;
        };
        if method == "turn/completed" && params["turn"]["status"] != "inProgress" {
            // A full item buffer must not hide the end of the turn.
            probe.finished = Some(json!({
                "method": "turn/completed",
                "params": {
                    "threadId": thread,
                    "turn": {
                        "id": probe.turn,
                        "status": params["turn"]["status"],
                        "error": params["turn"]["error"],
                    }
                }
            }));
            return true;
        }
        if !matches!(
            method,
            "item/commandExecution/requestApproval"
                | "item/fileChange/requestApproval"
                | "item/permissions/requestApproval"
                | "item/tool/requestUserInput"
                | "mcpServer/elicitation/request"
                | "serverRequest/resolved"
        ) && !(matches!(method, "item/started" | "item/completed")
            && params["item"]["type"] == "fileChange")
        {
            return false;
        }
        if method == "serverRequest/resolved" {
            probe
                .deferred
                .retain(|queued| queued.get("id") != Some(&params["requestId"]));
            return true;
        }
        if probe.finished.is_some() || probe.deferred.len() >= APPROVAL_LIMIT {
            return false;
        }
        let bytes = frame.to_string().len();
        if probe.deferred_bytes + bytes > INPUT_LIMIT {
            return false;
        }
        probe.deferred.push(frame.clone());
        probe.deferred_bytes += bytes;
        true
    }

    pub(super) fn confirm_child_turn(&mut self, child: ChildTurn, row: &Value) -> io::Result<()> {
        let parent = row["parentThreadId"]
            .as_str()
            .filter(|parent| valid_id(parent) && *parent != child.thread);
        let workspace = parent.and_then(|parent| {
            self.turns
                .get(parent)
                .filter(|turn| turn.generation == child.generation)
                .map(|turn| &turn.workspace)
                .or_else(|| {
                    self.codex_work
                        .iter()
                        .find(|work| work.thread == parent)
                        .map(|work| &work.workspace)
                })
        });
        let verified = workspace
            .zip(row["cwd"].as_str())
            .is_some_and(|(workspace, cwd)| {
                child.generation == self.account_generation
                    && row["id"].as_str() == Some(&child.thread)
                    && native_workspace_matches(Path::new(cwd), workspace)
                    && self
                        .turns
                        .get(&child.thread)
                        .is_none_or(|active| active.id == child.turn)
            });
        if !verified {
            return self.reject_child_requests(child.deferred);
        }
        let workspace = workspace.expect("verified workspace").clone();
        self.accept_turn(
            child.thread.clone(),
            &child.turn,
            workspace,
            child.generation,
            false,
            TurnOrigin::Background,
        )?;
        let Some(active) = self
            .turns
            .get_mut(&child.thread)
            .filter(|active| active.id == child.turn)
        else {
            return self.reject_child_requests(child.deferred);
        };
        active.parent = parent.map(str::to_owned);
        if active.replies.is_empty() {
            active.attribution = child.attribution;
        }
        if let Some(finished) = child.finished {
            self.frame(finished)?;
            self.reject_child_requests(child.deferred)?;
        } else {
            for frame in child.deferred {
                self.frame(frame)?;
            }
        }
        Ok(())
    }

    pub(super) fn reject_child_requests(&mut self, frames: Vec<Value>) -> io::Result<()> {
        let Some(process) = &mut self.process else {
            return Ok(());
        };
        for frame in frames {
            let Some(id) = frame.get("id") else { continue };
            let result = match frame["method"].as_str() {
                Some(
                    "item/commandExecution/requestApproval" | "item/fileChange/requestApproval",
                ) => {
                    json!({"decision": codex_approval_denial(&frame["params"]["availableDecisions"])})
                }
                Some("item/tool/requestUserInput") => json!({"answers": {}}),
                Some("item/permissions/requestApproval") => {
                    json!({"permissions": {}, "scope": "turn"})
                }
                Some("mcpServer/elicitation/request") => McpResponse::Cancel.wire(),
                _ => continue,
            };
            process.send(json!({"id": id, "result": result}))?;
        }
        Ok(())
    }
}
