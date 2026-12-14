use super::{
    Event, NativeSendError, Pending, Session, ThreadSummary, claude_store, clean,
    native_workspace_matches, valid_id,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SubagentQuery {
    pub parent: String,
    pub child: String,
    pub workspace: PathBuf,
    #[serde(default)]
    pub returning: bool,
}

impl SubagentQuery {
    pub fn origin(&self) -> &str {
        if self.returning {
            &self.child
        } else {
            &self.parent
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct SubagentNavigation {
    pub parent: ThreadSummary,
    pub child: ThreadSummary,
}

pub type SubagentResult = Result<SubagentNavigation, NativeSendError>;

#[derive(Clone)]
pub(super) struct SubagentLookup {
    query: SubagentQuery,
    generation: u64,
    reply: Option<Sender<SubagentResult>>,
    child: Option<ThreadSummary>,
}

impl Session<'_> {
    pub(super) fn find_subagent(
        &mut self,
        query: SubagentQuery,
        reply: Option<Sender<SubagentResult>>,
    ) -> io::Result<()> {
        let lookup = SubagentLookup {
            query,
            generation: self.account_generation,
            reply,
            child: None,
        };
        let query = &lookup.query;
        if query.parent == query.child
            || [&query.parent, &query.child]
                .iter()
                .any(|id| !valid_id(id) || claude_store::is_thread(id))
        {
            return self.finish_subagent_lookup(lookup, Err(NativeSendError::InvalidInput));
        }
        if !lookup.is_current(self) {
            return self.finish_subagent_lookup(lookup, Err(NativeSendError::Unavailable));
        }
        let params = json!({"threadId": query.child, "includeTurns": false});
        self.request(Pending::SubagentLookup(lookup), "thread/read", params)
    }

    pub(super) fn subagent_metadata(
        &mut self,
        mut lookup: SubagentLookup,
        row: &Value,
    ) -> io::Result<()> {
        if !lookup.is_current(self) {
            return self.finish_subagent_lookup(lookup, Err(NativeSendError::Unavailable));
        }
        let query = &lookup.query;
        let id = if lookup.child.is_some() {
            &query.parent
        } else {
            &query.child
        };
        if row["id"].as_str() != Some(id)
            || row["ephemeral"] != false
            || row["cwd"]
                .as_str()
                .is_none_or(|cwd| !native_workspace_matches(Path::new(cwd), &query.workspace))
        {
            return self.finish_subagent_lookup(lookup, Err(NativeSendError::WrongWorkspace));
        }
        let fallback = if lookup.child.is_some() {
            "Parent chat"
        } else {
            "Codex subagent"
        };
        let summary = ThreadSummary {
            id: id.clone(),
            title: ["name", "agentNickname", "preview"]
                .into_iter()
                .find_map(|key| row[key].as_str().filter(|text| !text.trim().is_empty()))
                .map_or_else(|| fallback.to_owned(), |value| clean(value, 100)),
            pinned: false,
            updated_at: row["updatedAt"].as_i64(),
            codex_handoff: None,
        };
        if let Some(child) = lookup.child.take() {
            return self.finish_subagent_lookup(
                lookup,
                Ok(SubagentNavigation {
                    parent: summary,
                    child,
                }),
            );
        }
        if row["parentThreadId"].as_str() != Some(&query.parent) {
            return self.finish_subagent_lookup(lookup, Err(NativeSendError::Unavailable));
        }
        let params = json!({"threadId": query.parent, "includeTurns": false});
        lookup.child = Some(summary);
        self.request(Pending::SubagentLookup(lookup), "thread/read", params)
    }

    pub(super) fn finish_subagent_lookup(
        &self,
        lookup: SubagentLookup,
        result: SubagentResult,
    ) -> io::Result<()> {
        if let Some(reply) = lookup.reply {
            let _ = reply.send(result);
            Ok(())
        } else {
            self.event(Event::SubagentFound {
                query: lookup.query,
                result,
            })
        }
    }
}

impl SubagentLookup {
    fn is_current(&self, session: &Session<'_>) -> bool {
        self.generation == session.account_generation
            && (self.reply.is_some() || session.thread.as_deref() == Some(self.query.origin()))
    }
}
