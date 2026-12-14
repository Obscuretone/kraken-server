use crate::transcript::{Role, Transcript};
use crate::engine::TurnOptions;
use serde::{Deserialize, Serialize};
use std::fmt::Write;
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

const CHAT_LINK_PREFIX: &str = "kraken-chat:";
const TITLE_PREFIX: &str = "Continuation of ";
const LINK_LABEL: &str = "Open source chat";
const MESSAGE_LIMIT: usize = 8;
const EXCERPT_LIMIT: usize = 1_400;
pub(crate) const PROVIDER_CONTEXT_START: &str = "<kraken-provider-context>";
pub(crate) const EXECUTION_MOVE_CONTEXT: &str = concat!(
    "This chat was moved to a different device. You are now working in the destination's local environment. ",
    "Verify the current workspace, paths, tools, permissions, and running processes before relying on ",
    "machine-local details from earlier turns."
);

pub(crate) fn provider_context(text: &str) -> String {
    format!("{PROVIDER_CONTEXT_START}\nPrior conversation for reference. Use the new user message as the current request.\n\n{text}\n</kraken-provider-context>")
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HostedCodexProvider {
    pub id: String,
    pub name: String,
    pub endpoint: Option<String>,
}

impl HostedCodexProvider {
    pub(crate) fn selected(catalog: &serde_json::Value) -> Option<Self> {
        let id = catalog["defaultProviderId"].as_str()
            .filter(|id| !id.is_empty() && id.len() <= 128
                && !id.chars().any(|c| c.is_whitespace() || c.is_control()))?;
        let provider = catalog["data"].as_array()?.iter().find(|entry| entry["id"] == id)?;
        let kind = provider["settings"]["type"].as_str()?;
        let name = provider["name"].as_str()
            .filter(|name| !name.trim().is_empty() && name.len() <= 120 && !name.chars().any(char::is_control))?;
        let endpoint = if provider["baseUrl"].is_null() {
            if id != "openai" || kind != "openai" {
                return None;
            }
            None
        } else {
            if !matches!(kind, "openai" | "customGateway" | "bedrock" | "gcp") {
                return None;
            }
            Some(hosted_endpoint(provider["baseUrl"].as_str()?)?)
        };
        Some(Self { id: id.to_owned(), name: name.to_owned(), endpoint })
    }

    pub(crate) fn matches_workspace_config(&self, response: &serde_json::Value) -> bool {
        let config = &response["config"];
        if self.id == "openai" {
            // A null catalog URL can hide a redacted override. Check the effective
            // project configuration before relying on the built-in routing.
            let default_chatgpt = config["chatgpt_base_url"].as_str().is_some_and(|endpoint| {
                endpoint.trim_end_matches('/') == "https://chatgpt.com/backend-api"
            });
            return default_chatgpt && match (&self.endpoint, &config["openai_base_url"]) {
                (None, value) => value.is_null() || value.as_str() == Some(""),
                (Some(reviewed), value) => value.as_str().and_then(hosted_endpoint).as_ref() == Some(reviewed),
            };
        }
        self.endpoint.as_ref().is_some_and(|reviewed| {
            config["model_providers"][&self.id]["base_url"].as_str()
                .and_then(hosted_endpoint).as_ref() == Some(reviewed)
        })
    }
}

fn hosted_endpoint(text: &str) -> Option<String> {
    let endpoint = url::Url::parse(text).ok()?;
    let hosted = match endpoint.host()? {
        url::Host::Domain(name) => {
            let name = name.trim_end_matches('.');
            name != "localhost" && !name.ends_with(".localhost")
        }
        url::Host::Ipv4(address) => !address.is_loopback() && !address.is_unspecified(),
        url::Host::Ipv6(address) => !address.is_loopback() && !address.is_unspecified()
            && address.to_ipv4_mapped().is_none_or(|address| !address.is_loopback() && !address.is_unspecified()),
    };
    (hosted && endpoint.scheme() == "https" && endpoint.username().is_empty()
        && endpoint.password().is_none() && endpoint.query().is_none() && endpoint.fragment().is_none()
        && endpoint.as_str().len() <= 2048).then(|| endpoint.into())
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewedContext {
    pub source: String,
    pub workspace: PathBuf,
    pub model: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hosted: Option<HostedCodexProvider>,
}

impl ReviewedContext {
    pub fn targets_local_ollama(&self) -> bool {
        self.hosted.is_none() && crate::engine::is_local_ollama_model(&self.model)
    }

    pub(crate) fn switches_hosted_providers(&self) -> bool {
        let to_claude = self.model.starts_with(crate::engine::CLAUDE_MODEL_PREFIX);
        if crate::claude_store::is_thread(&self.source) {
            self.hosted.is_some() && !to_claude && !crate::engine::is_local_ollama_model(&self.model)
        } else {
            self.hosted.is_none() && to_claude
        }
    }

    pub fn matches(&self, source: Option<&str>, workspace: &Path, model: Option<&str>) -> bool {
        source == Some(self.source.as_str())
            && workspace == self.workspace
            && model == Some(self.model.as_str())
    }
}

// Providers own their transcripts. Persist only the order of their sessions and
// the chat's display metadata so older history can still be paged on demand.
#[derive(Deserialize, Serialize)]
struct Continuation {
    workspace: PathBuf,
    sessions: Vec<String>,
    title: String,
    model: Option<String>,
    effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    service_tier: Option<String>,
}

pub struct Continuations {
    file: Option<PathBuf>,
    chats: Vec<Continuation>,
}

impl Continuations {
    pub fn open(file: Option<PathBuf>) -> io::Result<Self> {
        let chats = match file.as_ref().map(File::open).transpose() {
            Ok(Some(file)) => serde_json::from_reader(file.take(4 * 1024 * 1024))?,
            Ok(None) => Vec::new(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(error),
        };
        Ok(Self { file, chats })
    }

    fn find(&self, workspace: &Path, id: &str) -> Option<&Continuation> {
        self.chats.iter().find(|chat| chat.workspace == workspace && chat.sessions.iter().any(|session| session == id))
    }

    pub fn head<'a>(&'a self, workspace: &Path, id: &'a str) -> &'a str {
        self.find(workspace, id).and_then(|chat| chat.sessions.last()).map_or(id, String::as_str)
    }

    pub fn previous(&self, workspace: &Path, id: &str) -> Option<&str> {
        let chat = self.find(workspace, id)?;
        let index = chat.sessions.iter().position(|session| session == id)?;
        Some(&chat.sessions[index.checked_sub(1)?])
    }

    pub fn details(&self, workspace: &Path, id: &str) -> Option<(&str, TurnOptions)> {
        self.find(workspace, id).map(|chat| (chat.title.as_str(), TurnOptions {
            model: chat.model.clone(),
            effort: chat.effort.clone(),
            service_tier: chat.service_tier.clone(),
        }))
    }

    pub fn switch(
        &mut self, workspace: &Path, source: String, target: String, title: String, options: TurnOptions,
    ) -> io::Result<()> {
        if let Some(chat) = self.chats.iter_mut().find(|chat| chat.workspace == workspace && chat.sessions.last() == Some(&source)) {
            chat.sessions.push(target);
            chat.title = title;
            chat.model = options.model;
            chat.effort = options.effort;
            chat.service_tier = options.service_tier;
        } else {
            self.chats.push(Continuation {
                workspace: workspace.into(), sessions: vec![source, target], title,
                model: options.model, effort: options.effort, service_tier: options.service_tier,
            });
        }
        self.save()
    }

    pub fn rename(&mut self, workspace: &Path, id: &str, title: &str) -> io::Result<()> {
        if let Some(chat) = self.chats.iter_mut().find(|chat| {
            chat.workspace == workspace && chat.sessions.last().is_some_and(|head| head == id)
        }) && chat.title != title {
            chat.title = title.into();
            self.save()?;
        }
        Ok(())
    }

    fn save(&self) -> io::Result<()> {
        if let Some(file) = &self.file {
            let bytes = serde_json::to_vec(&self.chats)?;
            if bytes.len() > 4 * 1024 * 1024 {
                return Err(io::Error::other("Saved provider history exceeds the storage limit."));
            }
            crate::projects::write_private(file, &bytes)?;
        }
        Ok(())
    }
}

pub fn source_link(target: &str) -> Option<&str> {
    let id = target.strip_prefix(CHAT_LINK_PREFIX)?;
    (!id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')))
    .then_some(id)
}

pub fn split_handoff(text: &str) -> Option<(&str, &str, &str, &str)> {
    let (title, body) = text.split_once("\n\n")?;
    if !title.starts_with(TITLE_PREFIX) {
        return None;
    }
    let (link, body) = body.split_once('\n')?;
    let target = link
        .strip_prefix("[Open source chat](")?
        .strip_suffix(')')?;
    source_link(target)?;
    Some((title, LINK_LABEL, target, body))
}

pub fn squash(
    transcript: &Transcript,
    source_id: &str,
    title: &str,
    has_older_history: bool,
    goal: Option<&str>,
    plan: &str,
) -> Option<String> {
    let messages: Vec<_> = transcript
        .entries()
        .filter(|entry| matches!(entry.role, Role::User | Role::Assistant | Role::Claude))
        .collect();
    if messages.is_empty() {
        return None;
    }

    let link = format!("{CHAT_LINK_PREFIX}{source_id}");
    let title: String = title
        .lines()
        .next()
        .unwrap_or("Conversation")
        .chars()
        .take(100)
        .collect();
    let mut handoff = format!("{TITLE_PREFIX}{title}\n\n");
    if source_link(&link).is_some() {
        writeln!(handoff, "[{LINK_LABEL}]({link})").unwrap();
    }
    handoff.push_str("\nUse the quoted messages as background. Verify prior claims against the project when needed.\n");

    if let Some(goal) = goal.filter(|goal| !goal.trim().is_empty()) {
        append_excerpt(&mut handoff, "Source goal", goal);
    }
    if !plan.trim().is_empty() {
        append_excerpt(&mut handoff, "Last reported plan", plan);
    }

    // Keep the newest messages and preserve the newest user request even if
    // many assistant messages followed it.
    let tail = messages.len().saturating_sub(MESSAGE_LIMIT);
    let earlier_request = messages.iter().rposition(|entry| entry.role == Role::User);
    let start = if let Some(index) = earlier_request.filter(|index| *index < tail) {
        let entry = messages[index];
        append_excerpt(
            &mut handoff,
            entry.role.label(),
            &entry.text_with_image_names(),
        );
        tail + 1
    } else {
        tail
    };
    if start > 0 || has_older_history {
        handoff.push_str("\n[Earlier messages omitted]\n");
    }
    for entry in &messages[start..] {
        append_excerpt(
            &mut handoff,
            entry.role.label(),
            &entry.text_with_image_names(),
        );
    }
    Some(handoff)
}

fn append_excerpt(output: &mut String, label: &str, text: &str) {
    let text = text.trim();
    writeln!(output, "\n{label}").unwrap();
    if text.len() > EXCERPT_LIMIT {
        let midpoint = EXCERPT_LIMIT / 2;
        quote(output, &text[..text.floor_char_boundary(midpoint)]);
        output.push_str("> […]\n");
        quote(
            output,
            &text[text.ceil_char_boundary(text.len() - midpoint)..],
        );
    } else {
        quote(output, text);
    }
}

fn quote(output: &mut String, text: &str) {
    for line in text.lines() {
        writeln!(output, "> {line}").unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn hosted_review_requires_a_selected_provider_with_a_verifiable_route() {
        let mut catalog = json!({"defaultProviderId":"team", "data":[{
            "id":"team", "name":"Team gateway", "baseUrl":"https://models.example.test/v1",
            "settings":{"type":"customGateway"}
        }, {"id":"openai", "name":"OpenAI", "baseUrl":null, "settings":{"type":"openai"}}]});
        let selected = HostedCodexProvider::selected(&catalog).unwrap();
        assert_eq!(selected.id, "team");
        assert_eq!(selected.name, "Team gateway");
        let mut config = json!({"config":{"model_providers":{"team":{"base_url":"https://models.example.test/v1"}},
            "chatgpt_base_url":"https://chatgpt.com/backend-api/"}});
        assert!(selected.matches_workspace_config(&config));
        config["config"]["model_providers"]["team"]["base_url"] = json!("https://other.example.test/v1");
        assert!(!selected.matches_workspace_config(&config));
        for address in ["http://models.example.test", "https://team.localhost.", "https://127.1",
            "https://[::ffff:127.0.0.1]", "https://user@models.example.test",
            "https://models.example.test/?key=secret"]
        {
            catalog["data"][0]["baseUrl"] = json!(address);
            assert_eq!(HostedCodexProvider::selected(&catalog), None, "{address}");
        }
        catalog["defaultProviderId"] = json!("openai");
        let openai = HostedCodexProvider::selected(&catalog).unwrap();
        assert_eq!(openai.endpoint, None);
        assert!(openai.matches_workspace_config(&config));
        config["config"]["openai_base_url"] = json!("http://fixture:fixture@127.0.0.1/v1");
        assert!(!openai.matches_workspace_config(&config));
        config["config"]["openai_base_url"] = serde_json::Value::Null;
        config["config"]["chatgpt_base_url"] = json!("https://other.example.test/backend-api");
        assert!(!openai.matches_workspace_config(&config));
        catalog["defaultProviderId"] = json!("missing");
        assert_eq!(HostedCodexProvider::selected(&catalog), None);
    }

    #[test]
    fn reopens_one_chat_after_switching_providers_twice() {
        let workspace = std::env::temp_dir().join(format!("kraken-continuations-{}", std::process::id()));
        std::fs::create_dir(&workspace).unwrap();
        let file = workspace.join("continuations.json");
        let mut chats = Continuations::open(Some(file.clone())).unwrap();
        let options = TurnOptions {
            model: Some("gpt-6.2-sol".into()),
            effort: Some("high".into()),
            service_tier: Some("priority".into()),
        };
        chats.switch(&workspace, "original".into(), "claude".into(), "Connection checks".into(), TurnOptions::default()).unwrap();
        chats.switch(&workspace, "claude".into(), "codex".into(), "Connection checks".into(), options.clone()).unwrap();
        let chats = Continuations::open(Some(file)).unwrap();
        assert_eq!(chats.head(&workspace, "original"), "codex");
        assert_eq!(chats.head(&workspace, "claude"), "codex");
        assert_eq!(chats.previous(&workspace, "codex"), Some("claude"));
        assert_eq!(chats.previous(&workspace, "claude"), Some("original"));
        assert!(chats.details(&workspace, "codex").is_some_and(|details| details == ("Connection checks", options)));
        assert_eq!(chats.head(&workspace.join("another"), "original"), "original");
        std::fs::remove_dir_all(workspace).unwrap();
    }

    #[test]
    fn squashes_history_without_losing_the_latest_user_request() {
        for assistant in [Role::Assistant, Role::Claude] {
            let mut transcript = Transcript::default();
            transcript.push(Role::User, "Do not publish.".into());
            transcript.push(Role::Detail("Command"), "PRIVATE TOOL OUTPUT".into());
            for index in 0..10 {
                transcript.push(assistant, format!("Working note {index}"));
            }
            transcript.push(
                assistant,
                format!("Started {} verified", "🦀".repeat(1_000)),
            );
            let handoff = squash(
                &transcript,
                "source-123",
                "Fix the build",
                true,
                Some("Tests pass"),
                "Run tests",
            )
            .unwrap();
            assert!(handoff.contains("[Open source chat](kraken-chat:source-123)"));
            assert!(handoff.contains("> Do not publish."));
            assert!(handoff.contains("> Tests pass") && handoff.contains("> Run tests"));
            assert!(handoff.contains("> Started ") && handoff.contains(" verified"));
            assert!(handoff.contains("[Earlier messages omitted]") && handoff.contains("> […]"));
            assert!(
                !handoff.contains("PRIVATE TOOL OUTPUT") && !handoff.contains("Working note 0")
            );
            assert!(handoff.len() < 2_000);
        }
        assert_eq!(source_link("kraken-chat:source-123"), Some("source-123"));
        assert_eq!(source_link("kraken-chat:../other"), None);
        assert!(squash(&Transcript::default(), "empty", "Empty", false, None, "").is_none());
    }
}
