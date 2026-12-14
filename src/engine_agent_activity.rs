use super::{Attribution, TranscriptRole, clean, valid_id};
use crate::transcript::output_text;
use serde_json::Value;
use std::collections::BTreeSet;

pub(super) fn subagents(item: &Value) -> Vec<String> {
    if item["type"] == "subAgentActivity" {
        return item["agentThreadId"].as_str().filter(|id| valid_id(id))
            .map(str::to_owned).into_iter().collect();
    }
    collaboration_agents(item).into_iter().take(32).map(str::to_owned).collect()
}

fn collaboration_agents(item: &Value) -> BTreeSet<&str> {
    let recipients = item["receiverThreadIds"].as_array().into_iter().flatten().filter_map(Value::as_str);
    let reported = item["agentsStates"].as_object().into_iter().flat_map(|states| states.keys().map(String::as_str));
    recipients.chain(reported).filter(|id| valid_id(id)).collect()
}

pub(super) fn activity(item: &Value) -> Option<String> {
    let thread = item["agentThreadId"].as_str().filter(|id| valid_id(id))?;
    let status = match item["kind"].as_str()? {
        "started" => "Started",
        "interacted" => "Received a message",
        "interrupted" => "Interrupted",
        "completed" => "Completed",
        _ => return None,
    };
    let name = item["agentPath"].as_str()
        .and_then(|path| path.lines().next())
        .map(|path| clean(path.trim(), 160))
        .filter(|path| !path.is_empty());
    let mut text = if let Some(name) = name {
        format!("{name} · {status}\nThread {thread}")
    } else {
        format!("{thread} · {status}")
    };
    if let Some(model) = Attribution::from_metadata(item).caption(TranscriptRole::Assistant) {
        text.push('\n');
        text.push_str(&model);
    }
    Some(text)
}

pub(super) fn collaboration(item: &Value) -> Option<String> {
    let action = match item["tool"].as_str()? {
        "spawnAgent" => "Start agent",
        "sendInput" | "sendMessage" => "Send message",
        "resumeAgent" => "Resume agent",
        "followupTask" => "Follow up with agent",
        "wait" => "Wait for agents",
        "closeAgent" => "Close agent",
        "interruptAgent" => "Interrupt agent",
        "listAgents" => "List agents",
        _ => return None,
    };
    let status = match item["status"].as_str()? {
        "inProgress" => "In progress",
        "completed" => "Completed",
        "failed" => "Failed",
        "interrupted" => "Interrupted",
        _ => return None,
    };
    let states = &item["agentsStates"];
    let mut text = format!("{action} · {status}");
    for agent in collaboration_agents(item) {
        let state = &states[agent];
        let description = match state["status"].as_str() {
            Some("pendingInit") => "Starting",
            Some("running") => "Running",
            Some("interrupted") => "Interrupted",
            Some("completed") => "Completed",
            Some("errored") => "Failed",
            Some("shutdown") => "Closed",
            Some("notFound") => "Unavailable",
            _ => "Status unavailable",
        };
        text.push_str(&format!("\n{agent} · {description}"));
        if let Some(result) = state["message"].as_str().and_then(output_text) {
            text.push('\n');
            text.push_str(result.trim_end());
        }
    }
    Some(text)
}
