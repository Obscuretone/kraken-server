use super::*;
#[path = "engine_connected_apps_activation.rs"]
mod activation;
pub(super) use activation::AppActivationReview;
use activation::AppActivationStep;
pub use activation::{AppActivationCommand, AppActivationView};

const UNAVAILABLE: &str = "Codex could not confirm Connected Apps for this selection.";
const SCOPE_CHANGED: &str =
    "The workspace, Codex chat, or provider account changed. Reopen Connected Apps.";
const DIRECTORY_PAGE: usize = 40;
const RUNTIME_LIMIT: usize = 512;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AppInventoryScope {
    pub workspace: PathBuf,
    pub thread: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AppInventoryQuery {
    pub cursor: Option<String>,
    pub load_chat: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activation: Option<AppActivationCommand>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<AppAccountAction>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum AppAccountAction {
    Open { id: String },
    Refresh,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AppAccountView {
    Available,
    Handoff { name: String, url: Option<String> },
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct AppDirectoryState {
    pub accessible: bool,
    pub enabled: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct AppRuntimeState {
    pub enabled: bool,
    pub callable: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ConnectedApp {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub name: String,
    pub description: String,
    pub directory: Option<AppDirectoryState>,
    pub runtime: Option<AppRuntimeState>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct AppInventory {
    pub apps: Vec<ConnectedApp>,
    pub directory_available: bool,
    pub runtime_available: bool,
    pub next_cursor: Option<String>,
    pub needs_load: bool,
    pub notice: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activation: Option<AppActivationView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<AppAccountView>,
}

pub type AppInventoryResult = Result<AppInventory, String>;
pub type AppInventoryReply = Sender<AppInventoryResult>;

#[derive(Clone)]
pub(super) struct AppInventoryRequest {
    scope: AppInventoryScope,
    query: AppInventoryQuery,
    reply: Option<AppInventoryReply>,
    generation: u64,
    view: u64,
    directory: Option<DirectoryPage>,
}

#[derive(Clone)]
struct DirectoryPage {
    apps: BTreeMap<String, ConnectedApp>,
    next_cursor: Option<String>,
}

#[derive(Clone)]
pub(super) enum AppInventoryStep {
    Thread,
    Loaded,
    Directory,
    Runtime,
    Policy(AppInventory),
    GlobalConfig(AppInventory),
    Account(AppInventory),
    AccountHandoff(AppAccountView),
    Activation(AppActivationStep),
}

impl Session<'_> {
    pub(super) fn connected_apps(
        &mut self,
        scope: AppInventoryScope,
        query: AppInventoryQuery,
        reply: Option<AppInventoryReply>,
    ) -> io::Result<()> {
        let read = AppInventoryRequest {
            scope,
            query,
            reply,
            generation: self.account_generation,
            view: self.history_reads.borrow().view,
            directory: None,
        };
        if !self.app_inventory_is_current(&read)
            || read
                .scope
                .thread
                .as_deref()
                .is_some_and(|id| !valid_id(id) || claude_store::is_thread(id))
            || read
                .query
                .cursor
                .as_deref()
                .is_some_and(|cursor| !valid_cursor(cursor))
            || read.query.load_chat && (read.scope.thread.is_none() || read.query.cursor.is_some())
            || read.query.activation.is_some()
                && (read.query.load_chat
                    || read.query.cursor.is_some()
                    || read.query.account.is_some())
            || read.query.account.is_some() && read.query.load_chat
            || matches!(&read.query.account, Some(AppAccountAction::Open { id }) if !valid_app_id(id) || id == "_default")
        {
            return self.finish_app_inventory(read, Err(SCOPE_CHANGED.into()));
        }
        if let Some(thread) = &read.scope.thread {
            let params = json!({"threadId":thread,"includeTurns":false});
            self.request(
                Pending::ConnectedApps(read, AppInventoryStep::Thread),
                "thread/read",
                params,
            )
        } else {
            self.read_connected_apps_scope(read)
        }
    }

    fn app_inventory_is_current(&self, read: &AppInventoryRequest) -> bool {
        if read.generation != self.account_generation
            || !native_workspace_matches(&read.scope.workspace, &read.scope.workspace)
        {
            return false;
        }
        if read.reply.is_some() {
            read.scope.workspace == self.workspace
                && self.allows_native_workspace(&read.scope.workspace)
        } else {
            let selected = self
                .thread
                .as_deref()
                .filter(|thread| !claude_store::is_thread(thread));
            let read_only = self
                .read_only_codex
                .as_ref()
                .filter(|opened| {
                    opened.generation == self.account_generation
                        && opened.workspace.as_ref() == Some(&read.scope.workspace)
                })
                .map(|opened| opened.thread.as_str());
            self.history_reads.borrow().view == read.view
                && selected.or(read_only) == read.scope.thread.as_deref()
        }
    }

    fn read_app_directory(&mut self, read: AppInventoryRequest) -> io::Result<()> {
        let force_refetch = read.query.account.is_some();
        let params = json!({
            "threadId":read.scope.thread, "cursor":read.query.cursor, "limit":DIRECTORY_PAGE, "forceRefetch":force_refetch,
        });
        self.request(
            Pending::ConnectedApps(read, AppInventoryStep::Directory),
            "app/list",
            params,
        )
    }

    fn read_connected_apps_scope(&mut self, read: AppInventoryRequest) -> io::Result<()> {
        if read.query.activation.is_some() {
            self.start_app_activation(read)
        } else {
            self.read_app_directory(read)
        }
    }

    pub(super) fn connected_apps_response(
        &mut self,
        mut read: AppInventoryRequest,
        step: AppInventoryStep,
        value: &Value,
    ) -> io::Result<()> {
        if !self.app_inventory_is_current(&read) {
            let message = match &step {
                AppInventoryStep::Activation(step) => step.scope_changed_message(),
                _ => SCOPE_CHANGED,
            };
            return self.finish_app_inventory(read, Err(message.into()));
        }
        match step {
            AppInventoryStep::Thread | AppInventoryStep::Loaded => {
                let row = &value["thread"];
                if row["id"].as_str() != read.scope.thread.as_deref()
                    || row["ephemeral"].as_bool() != Some(false)
                    || row["cwd"].as_str().is_none_or(|cwd| {
                        !native_workspace_matches(Path::new(cwd), &read.scope.workspace)
                    })
                {
                    return self.finish_app_inventory(read, Err("Codex could not confirm that this chat belongs to the selected workspace.".into()));
                }
                let status = row["status"]["type"].as_str();
                if status == Some("notLoaded") {
                    if read.query.activation.is_some() {
                        return self.finish_app_inventory(read, Err("Load the saved chat and reopen Connected Apps before changing this app.".into()));
                    }
                    if matches!(step, AppInventoryStep::Loaded) {
                        return self.finish_app_inventory(read, Err("Codex could not load the selected chat for Connected Apps.".into()));
                    }
                    if read.query.load_chat {
                        if read.reply.is_none()
                            && self.read_only_codex.as_ref().is_some_and(|opened| {
                                Some(opened.thread.as_str()) == read.scope.thread.as_deref()
                            })
                        {
                            return self.finish_app_inventory(read, Err("Load the saved Codex chat in its owning window to read its connected apps.".into()));
                        }
                        let params = json!({"threadId":read.scope.thread,"cwd":read.scope.workspace,"excludeTurns":true});
                        return self.request(
                            Pending::ConnectedApps(read, AppInventoryStep::Loaded),
                            "thread/resume",
                            params,
                        );
                    }
                    return self.finish_app_inventory(
                        read,
                        Ok(AppInventory {
                            apps: Vec::new(),
                            directory_available: false,
                            runtime_available: false,
                            next_cursor: None,
                            needs_load: true,
                            notice: Some(
                                "Load the saved Codex chat to read its connected apps.".into(),
                            ),
                            activation: None,
                            account: None,
                        }),
                    );
                }
                if matches!(status, Some("idle" | "active")) {
                    self.read_connected_apps_scope(read)
                } else {
                    self.finish_app_inventory(
                        read,
                        Err("Codex did not report an available state for this chat.".into()),
                    )
                }
            }
            AppInventoryStep::Directory => {
                read.directory = parse_directory(value, read.query.cursor.as_deref());
                if let Some(AppAccountAction::Open { id }) = &read.query.account {
                    let Some(app) = read.directory.as_ref().and_then(|page| page.apps.get(id))
                    else {
                        return self.finish_app_inventory(
                            read,
                            Err(
                                "Codex could not verify the selected app in this directory page."
                                    .into(),
                            ),
                        );
                    };
                    let url = value["data"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .find(|row| app_id(row) == Some(id.as_str()))
                        .and_then(|row| chatgpt_app_url(row["installUrl"].as_str()?))
                        .map(str::to_owned);
                    let handoff = AppAccountView::Handoff {
                        name: app.name.clone(),
                        url,
                    };
                    return self.request(
                        Pending::ConnectedApps(read, AppInventoryStep::AccountHandoff(handoff)),
                        "configRequirements/read",
                        json!({}),
                    );
                }
                let force_refresh = matches!(read.query.account, Some(AppAccountAction::Refresh));
                let params = json!({"threadId":read.scope.thread,"forceRefresh":force_refresh});
                self.request(
                    Pending::ConnectedApps(read, AppInventoryStep::Runtime),
                    "app/installed",
                    params,
                )
            }
            AppInventoryStep::Runtime => {
                let inventory = combine(read.directory.take(), parse_runtime(value));
                self.request(
                    Pending::ConnectedApps(read, AppInventoryStep::Policy(inventory)),
                    "configRequirements/read",
                    json!({}),
                )
            }
            AppInventoryStep::Policy(mut inventory) => {
                let managed = value
                    .pointer("/requirements/featureRequirements/apps")
                    .and_then(Value::as_bool);
                if managed == Some(false) {
                    inventory.notice = Some("Managed Codex policy disables apps.".into());
                    if inventory
                        .apps
                        .iter()
                        .any(|app| app.runtime.as_ref().is_some_and(|runtime| runtime.enabled))
                    {
                        inventory.runtime_available = false;
                        inventory.apps.retain_mut(|app| {
                            app.runtime = None;
                            app.directory.is_some()
                        });
                    }
                    return self.finish_app_inventory(read, Ok(inventory));
                }
                if !inventory.apps.is_empty()
                    || !inventory.directory_available
                    || !inventory.runtime_available
                    || read.query.cursor.is_some()
                    || inventory.next_cursor.is_some()
                {
                    return self.finish_app_inventory(read, Ok(inventory));
                }
                if read.scope.thread.is_none() && managed != Some(true) {
                    return self.request(
                        Pending::ConnectedApps(read, AppInventoryStep::GlobalConfig(inventory)),
                        "config/read",
                        json!({"includeLayers":false}),
                    );
                }
                self.read_apps_account(read, inventory)
            }
            AppInventoryStep::GlobalConfig(mut inventory) => {
                if value
                    .pointer("/config/features/apps")
                    .and_then(Value::as_bool)
                    == Some(false)
                {
                    inventory.notice = Some("Apps are disabled in the Codex profile.".into());
                    return self.finish_app_inventory(read, Ok(inventory));
                }
                self.read_apps_account(read, inventory)
            }
            AppInventoryStep::Account(mut inventory) => {
                if value.get("account").is_some_and(Value::is_null) {
                    inventory.notice = Some("Codex is signed out.".into());
                }
                self.finish_app_inventory(read, Ok(inventory))
            }
            AppInventoryStep::AccountHandoff(handoff) => {
                if let Err(error) = activation::app_policy(value) {
                    return self.finish_app_inventory(read, Err(error.into()));
                }
                let mut result = combine(None, None);
                result.account = Some(handoff);
                self.finish_app_inventory(read, Ok(result))
            }
            AppInventoryStep::Activation(step) => self.app_activation_response(read, step, value),
        }
    }

    fn read_apps_account(
        &mut self,
        read: AppInventoryRequest,
        inventory: AppInventory,
    ) -> io::Result<()> {
        self.request(
            Pending::ConnectedApps(read, AppInventoryStep::Account(inventory)),
            "account/read",
            json!({"refreshToken":false}),
        )
    }

    pub(super) fn connected_apps_failed(
        &mut self,
        read: AppInventoryRequest,
        step: AppInventoryStep,
    ) -> io::Result<()> {
        if let AppInventoryStep::Activation(step) = &step {
            if !matches!(step, AppActivationStep::VerifyChat(..)) {
                return self.finish_app_inventory(read, Err(step.failure_message().into()));
            }
        }
        // A missing directory or runtime response must not hide a healthy
        // response from the other source.
        if matches!(step, AppInventoryStep::Thread | AppInventoryStep::Loaded) {
            return self.finish_app_inventory(read, Err(UNAVAILABLE.into()));
        }
        self.connected_apps_response(read, step, &Value::Null)
    }

    fn finish_app_inventory(
        &self,
        read: AppInventoryRequest,
        result: AppInventoryResult,
    ) -> io::Result<()> {
        if let Some(reply) = read.reply {
            let _ = reply.send(result);
            return Ok(());
        }
        self.event(Event::AppInventory {
            scope: read.scope,
            result,
        })
    }
}

fn valid_cursor(cursor: &str) -> bool {
    !cursor.is_empty() && cursor.len() <= 2048 && !cursor.chars().any(char::is_control)
}

fn app_id(value: &Value) -> Option<&str> {
    let id = value["id"].as_str()?;
    valid_app_id(id).then_some(id)
}

fn valid_app_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 160 && !id.chars().any(|ch| ch.is_whitespace() || ch.is_control())
}

pub fn chatgpt_app_url(url: &str) -> Option<&str> {
    let path = url.strip_prefix("https://chatgpt.com/apps/")?;
    let path = path.strip_suffix('/').unwrap_or(path);
    let mut segments = path.split('/');
    let valid_segment = |segment: &str| {
        !segment.is_empty()
            && segment.len() <= 160
            && segment
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    };
    if !segments.next().is_some_and(valid_segment)
        || segments
            .next()
            .is_some_and(|segment| !valid_segment(segment))
        || segments.next().is_some()
    {
        return None;
    }
    Some(url)
}

fn parse_directory(value: &Value, cursor: Option<&str>) -> Option<DirectoryPage> {
    let rows = value["data"].as_array()?;
    if rows.len() > DIRECTORY_PAGE {
        return None;
    }
    let next_cursor = match &value["nextCursor"] {
        Value::Null => None,
        Value::String(next) if valid_cursor(next) && Some(next.as_str()) != cursor => {
            Some(next.clone())
        }
        _ => return None,
    };
    let mut apps = BTreeMap::new();
    for row in rows {
        let id = app_id(row)?;
        let name = clean(row["name"].as_str()?, 120).replace(['\n', '\t'], " ");
        let description = clean(row["description"].as_str().unwrap_or_default(), 240);
        let directory = AppDirectoryState {
            accessible: row["isAccessible"].as_bool()?,
            enabled: row["isEnabled"].as_bool()?,
        };
        let app = ConnectedApp {
            id: Some(id.into()),
            name,
            description,
            directory: Some(directory),
            runtime: None,
        };
        if app.name.trim().is_empty() || apps.insert(id.to_owned(), app).is_some() {
            return None;
        }
    }
    Some(DirectoryPage { apps, next_cursor })
}

type RuntimeApps = BTreeMap<String, (String, AppRuntimeState)>;

fn parse_runtime(value: &Value) -> Option<RuntimeApps> {
    let rows = value["apps"].as_array()?;
    if rows.len() > RUNTIME_LIMIT {
        return None;
    }
    let mut apps = BTreeMap::new();
    for row in rows {
        let id = app_id(row)?;
        let name = clean(row["runtimeName"].as_str().unwrap_or(id), 120).replace(['\n', '\t'], " ");
        let state = AppRuntimeState {
            enabled: row["enabled"].as_bool()?,
            callable: row["callable"].as_bool()?,
        };
        if state.callable && !state.enabled
            || apps
                .insert(
                    id.to_owned(),
                    (
                        if name.trim().is_empty() {
                            id.into()
                        } else {
                            name
                        },
                        state,
                    ),
                )
                .is_some()
        {
            return None;
        }
    }
    Some(apps)
}

fn combine(directory: Option<DirectoryPage>, runtime: Option<RuntimeApps>) -> AppInventory {
    let directory_available = directory.is_some();
    let runtime_available = runtime.is_some();
    let (mut apps, next_cursor) = directory
        .map(|page| (page.apps, page.next_cursor))
        .unwrap_or_default();
    for (id, (name, runtime)) in runtime.into_iter().flatten() {
        apps.entry(id.clone())
            .or_insert(ConnectedApp {
                id: Some(id),
                name,
                description: String::new(),
                directory: None,
                runtime: None,
            })
            .runtime = Some(runtime);
    }
    let mut apps: Vec<_> = apps.into_values().collect();
    apps.sort_by(|left, right| {
        right
            .runtime
            .is_some()
            .cmp(&left.runtime.is_some())
            .then_with(|| left.name.cmp(&right.name))
    });
    AppInventory {
        apps,
        directory_available,
        runtime_available,
        next_cursor,
        needs_load: false,
        notice: None,
        activation: None,
        account: Some(AppAccountView::Available),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_handoff_accepts_only_chatgpt_app_pages() {
        for valid in [
            "https://chatgpt.com/apps/demo-app/connector_fixture",
            "https://chatgpt.com/apps/demo-app/",
        ] {
            assert_eq!(chatgpt_app_url(valid), Some(valid));
        }
        for blocked in [
            "http://chatgpt.com/apps/demo-app",
            "https://chatgpt.com.evil.example/apps/demo-app",
            "https://user@chatgpt.com/apps/demo-app",
            "https://chatgpt.com:443/apps/demo-app",
            "https://chatgpt.com/apps/one/two/three",
            "https://chatgpt.com/apps//demo-app",
            "https://chatgpt.com/apps/demo-app/%2E%2E",
            "https://chatgpt.com/apps/demo-app?next=somewhere",
            "https://chatgpt.com/apps/demo-app#token",
            "https://chatgpt.com/apps/demo-app\n",
        ] {
            assert_eq!(chatgpt_app_url(blocked), None, "{blocked:?}");
        }
        let empty = serde_json::to_value(AppInventoryQuery::default()).unwrap();
        assert!(empty.get("account").is_none());
    }

    #[test]
    fn connected_app_status_joins_exact_ids_and_keeps_directory_and_runtime_distinct() {
        let directory = parse_directory(
            &json!({"data":[
            {"id":"installed","name":"Docs","isAccessible":true,"isEnabled":false},
            {"id":"directory","name":"Docs","isAccessible":true,"isEnabled":true}
        ],"nextCursor":"directory-page-two"}),
            None,
        );
        let runtime = parse_runtime(&json!({"apps":[
            {"id":"installed","runtimeName":"Docs runtime","enabled":true,"callable":false},
            {"id":"runtime-only","runtimeName":"Storage","enabled":true,"callable":true}
        ]}));
        let inventory = combine(directory, runtime);
        assert!(inventory.directory_available && inventory.runtime_available);
        assert_eq!(inventory.next_cursor.as_deref(), Some("directory-page-two"));
        assert_eq!(inventory.apps.len(), 3);
        assert_eq!(
            inventory
                .apps
                .iter()
                .filter(|app| app.runtime.as_ref().is_some_and(|state| state.callable))
                .count(),
            1
        );
        assert!(
            inventory
                .apps
                .iter()
                .any(|app| app.name == "Docs" && app.runtime.is_none())
        );
        assert!(inventory.apps.iter().any(|app| {
            app.name == "Docs"
                && app
                    .directory
                    .as_ref()
                    .is_some_and(|state| state.accessible && !state.enabled)
                && app
                    .runtime
                    .as_ref()
                    .is_some_and(|state| state.enabled && !state.callable)
        }));
    }

    #[test]
    fn malformed_app_reports_and_repeated_page_cursors_are_unavailable() {
        let bad_directory = json!({"data":[{"id":"bad","name":"Bad","isAccessible":true}]});
        let directory = parse_directory(&bad_directory, None);
        assert!(directory.is_none());
        assert!(
            parse_directory(
                &json!({"data":[],"nextCursor":"repeated"}),
                Some("repeated")
            )
            .is_none()
        );
        let malformed_runtime = json!({"apps":[{"id":"bad","enabled":false,"callable":true}]});
        assert!(parse_runtime(&malformed_runtime).is_none());
        let result = combine(directory, parse_runtime(&json!({"apps":[]})));
        assert!(!result.directory_available && result.runtime_available);
    }
}
