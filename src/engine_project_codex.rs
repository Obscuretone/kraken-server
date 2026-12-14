use super::*;
use sha2::{Digest, Sha256};

#[path = "project_codex_file.rs"]
mod project_codex_file;
#[path = "project_mcp_setup.rs"]
mod project_mcp_setup;
pub use project_mcp_setup::{ProjectMcpSetup, ProjectMcpTransport};
#[path = "project_plugin_settings.rs"]
mod project_plugin_settings;
pub use project_plugin_settings::{ProjectPlugin, ProjectPluginChange, ProjectPluginMode, ProjectPluginView};

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WebSearchMode {
    Disabled,
    Cached,
    Indexed,
    Live,
}

impl WebSearchMode {
    pub const ALL: [Self; 4] = [Self::Disabled, Self::Cached, Self::Indexed, Self::Live];

    pub fn name(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::Cached => "cached",
            Self::Indexed => "indexed",
            Self::Live => "live",
        }
    }

    pub(super) fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|mode| mode.name() == name)
    }
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectCodexValues {
    pub model: Option<String>,
    pub web_search: Option<WebSearchMode>,
    pub compaction_tokens: Option<i64>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectCodexEdit {
    pub revision: String,
    pub values: ProjectCodexValues,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp: Option<ProjectMcpChange>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_setup: Option<ProjectMcpSetup>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin: Option<ProjectPluginChange>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectMcpChange {
    pub server: String,
    pub enabled: bool,
    pub revision: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectMcpServer {
    pub name: String,
    pub enabled: bool,
    pub revision: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ProjectCodexView {
    pub revision: String,
    pub local: ProjectCodexValues,
    pub effective: ProjectCodexValues,
    pub allowed_web: Vec<WebSearchMode>,
    pub saved: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_servers: Option<Vec<ProjectMcpServer>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_saved: Option<ProjectMcpChange>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub mcp_setup_available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_added: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin_settings: Option<ProjectPluginView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin_saved: Option<ProjectPluginChange>,
}

pub type ProjectCodexResult = Result<ProjectCodexView, String>;
pub type ProjectCodexReply = Sender<Result<ProjectCodexResult, NativeSendError>>;

#[derive(Clone)]
pub(super) struct ProjectCodexRequest {
    pub(super) workspace: PathBuf,
    pub(super) edit: Option<ProjectCodexEdit>,
    pub(super) reply: Option<ProjectCodexReply>,
    pub(super) generation: u64,
    pub(super) include_plugins: bool,
    pub(super) plugin_catalogue: Option<PluginResult>,
    pub(super) plugin_policy: Result<Option<bool>, &'static str>,
}

#[derive(Clone)]
pub(super) enum ProjectCodexStep {
    Config,
    Policy(ProjectCodexValues, Vec<ProjectMcpServer>, Arc<Value>),
    ReloadMcp(Vec<WebSearchMode>, String),
    Verify(Vec<WebSearchMode>, String),
}

const CONFIG_UNAVAILABLE: &str = "Codex could not confirm the workspace settings.";
const SAVED_UNVERIFIED: &str = "Saved the workspace settings. Codex did not confirm the effective values.";
const MCP_RELOAD_UNVERIFIED: &str = "Saved the workspace settings. Codex did not confirm the MCP reload. Reopen the editor to retry.";

impl Session<'_> {
    pub(super) fn project_codex_settings(&mut self, request: ProjectCodexRequest) -> io::Result<()> {
        if !native_workspace_matches(&request.workspace, &request.workspace)
            || request.reply.is_some() && request.workspace != self.workspace
        {
            return self.finish_project_codex(request, Err("The project is outside this workspace.".into()));
        }
        if let Some(edit) = &request.edit {
            if edit.revision.len() != 64 || !edit.revision.bytes().all(|byte| byte.is_ascii_hexdigit())
                || edit.values.model.as_deref().is_some_and(|model| {
                    model.is_empty() || model.len() > 160 || model.chars().any(|ch| ch.is_whitespace() || ch.is_control())
                })
                || edit.values.compaction_tokens.is_some_and(|tokens| tokens < 1)
            {
                return self.finish_project_codex(request, Err("Enter a model ID and a positive whole token limit, or leave those fields blank.".into()));
            }
            if edit.mcp.as_ref().is_some_and(|change| !valid_mcp_server_name(&change.server)) {
                return self.finish_project_codex(request, Err("Choose a configured MCP server from the workspace editor.".into()));
            }
            if let Some(setup) = &edit.mcp_setup && let Err(error) = setup.validate() {
                return self.finish_project_codex(request, Err(error.into()));
            }
        }
        let changing_plugin = request.edit.as_ref().is_some_and(|edit| edit.plugin.is_some());
        if changing_plugin && !request.include_plugins {
            return self.finish_project_codex(request, Err("Open workspace plugin settings before saving a plugin change.".into()));
        }
        if changing_plugin || request.edit.is_none() && request.include_plugins {
            if self.plugins.is_none() {
                let cancelled = Arc::new(AtomicBool::new(false));
                self.plugins = Some(ProviderCommandJob(Arc::clone(&cancelled)));
                return self.load_project_plugin_catalogue(request, cancelled, None);
            }
            if changing_plugin {
                return self.finish_project_codex(request, Err("Wait for the current Codex plugin command before saving.".into()));
            }
        }
        self.read_project_codex_config(request)
    }

    fn read_project_codex_config(&mut self, request: ProjectCodexRequest) -> io::Result<()> {
        let params = json!({"cwd":request.workspace,"includeLayers":true});
        self.request(Pending::ProjectCodex(request, ProjectCodexStep::Config), "config/read", params)
    }

    fn load_project_plugin_catalogue(
        &mut self,
        request: ProjectCodexRequest,
        cancelled: Arc<AtomicBool>,
        saved: Option<(Vec<WebSearchMode>, String)>,
    ) -> io::Result<()> {
        let binary = self.binary.to_owned();
        let inbox = self.inbox.clone();
        let work = request.clone();
        let step = saved.clone();
        if thread::Builder::new().name("kraken-project-plugins".into()).spawn(move || {
            let result = engine_plugins::local_plugin_catalogue(&binary, &work.workspace, &cancelled);
            let _ = inbox.send(Input::ProjectPluginCatalogue { request: work, result, saved: step });
        }).is_err() {
            return self.project_plugin_catalogue_ready(request, Err("Could not start the Codex plugin catalogue.".into()), saved);
        }
        Ok(())
    }

    pub(super) fn project_plugin_catalogue_ready(
        &mut self,
        mut request: ProjectCodexRequest,
        result: PluginResult,
        saved: Option<(Vec<WebSearchMode>, String)>,
    ) -> io::Result<()> {
        let verified = saved.as_ref().and_then(|_| request.edit.as_ref()?.plugin.as_ref()).map(|change| {
            project_plugin_settings::verify_catalogue(request.plugin_catalogue.as_ref(), &result, change)
        });
        request.plugin_catalogue = Some(result);
        if request.generation != self.account_generation {
            let message = if saved.is_some() { project_plugin_settings::UNCONFIRMED } else { CONFIG_UNAVAILABLE };
            return self.finish_project_codex(request, Err(message.into()));
        }
        if let Some(Err(error)) = verified {
            return self.finish_project_codex(request, Err(error.into()));
        }
        if let Some((allowed_web, revision)) = saved {
            let params = json!({"cwd":request.workspace,"includeLayers":true});
            return self.request(Pending::ProjectCodex(request, ProjectCodexStep::Verify(allowed_web, revision)), "config/read", params);
        }
        self.read_project_codex_config(request)
    }

    fn verify_project_codex_save(&mut self, request: ProjectCodexRequest, allowed_web: Vec<WebSearchMode>, revision: String) -> io::Result<()> {
        if request.edit.as_ref().is_some_and(|edit| edit.plugin.is_some()) {
            let Some(job) = &self.plugins else {
                return self.finish_project_codex(request, Err(project_plugin_settings::UNCONFIRMED.into()));
            };
            return self.load_project_plugin_catalogue(request, Arc::clone(&job.0), Some((allowed_web, revision)));
        }
        let params = config_read_params(&request.workspace);
        self.request(Pending::ProjectCodex(request, ProjectCodexStep::Verify(allowed_web, revision)), "config/read", params)
    }

    pub(super) fn project_codex_response(
        &mut self,
        mut request: ProjectCodexRequest,
        step: ProjectCodexStep,
        value: &Value,
    ) -> io::Result<()> {
        if request.generation != self.account_generation
            || !native_workspace_matches(&request.workspace, &request.workspace)
        {
            return self.project_codex_failed(request, &step);
        }
        match step {
            ProjectCodexStep::Config => {
                if !trusted_project_layer(value, &request.workspace) {
                    return self.finish_project_codex(request, Err("Codex must trust this workspace before Kraken can edit its settings.".into()));
                }
                let Some(effective) = effective_values(value) else {
                    return self.project_codex_failed(request, &ProjectCodexStep::Config);
                };
                let servers = effective_mcp(value);
                if let Some(setup) = request.edit.as_ref().and_then(|edit| edit.mcp_setup.as_ref())
                    && value.pointer("/config/mcp_servers").and_then(|servers| servers.get(&setup.name)).is_some()
                {
                    return self.finish_project_codex(request, Err("An MCP server with that name is already configured. Choose a different name.".into()));
                }
                if let Some(change) = request.edit.as_ref().and_then(|edit| edit.mcp.as_ref())
                    && !servers.iter().any(|row| row.name == change.server && row.revision == change.revision)
                {
                    return self.finish_project_codex(request, Err("The MCP server changed. Reopen the editor before saving.".into()));
                }
                let plugin_config = if request.include_plugins { project_plugin_settings::capture_config(value) } else { Value::Null };
                self.request(Pending::ProjectCodex(request, ProjectCodexStep::Policy(effective, servers, Arc::new(plugin_config))),
                    "configRequirements/read", json!({}))
            }
            ProjectCodexStep::Policy(effective, servers, plugin_config) => {
                let Some(allowed_web) = allowed_web(value) else {
                    return self.finish_project_codex(request, Err("Codex could not confirm managed Web search policy.".into()));
                };
                request.plugin_policy = project_plugin_settings::provider_policy(value);
                if let Some(edit) = &request.edit {
                    if let Some(change) = &edit.plugin {
                        let checked = project_plugin_settings::editable(&plugin_config, request.plugin_policy)
                            .and_then(|()| project_plugin_settings::check_selection(request.plugin_catalogue.as_ref(), change));
                        if let Err(error) = checked {
                            return self.finish_project_codex(request, Err(error.into()));
                        }
                    }
                    let mcp_changed = edit.mcp.is_some() || edit.mcp_setup.is_some();
                    if mcp_changed && self.writer_handoff_pending() {
                        return self.finish_project_codex(request, Err("Wait for the Codex writer handoff before changing MCP connections.".into()));
                    }
                    let revision = match project_codex_file::save(&request.workspace, edit, &allowed_web) {
                        Ok(revision) => revision,
                        Err(error) => return self.finish_project_codex(request, Err(error.into())),
                    };
                    if mcp_changed {
                        return self.request(Pending::ProjectCodex(request, ProjectCodexStep::ReloadMcp(allowed_web, revision)),
                            "config/mcpServer/reload", json!({}));
                    }
                    return self.verify_project_codex_save(request, allowed_web, revision);
                }
                self.project_codex_view(request, effective, allowed_web, servers, &plugin_config, None)
            }
            ProjectCodexStep::ReloadMcp(allowed_web, revision) => {
                self.verify_project_codex_save(request, allowed_web, revision)
            }
            ProjectCodexStep::Verify(allowed_web, revision) => {
                let Some(effective) = effective_values(value) else {
                    return self.finish_project_codex(request, Err(SAVED_UNVERIFIED.into()));
                };
                let servers = effective_mcp(value);
                if let Some(setup) = request.edit.as_ref().and_then(|edit| edit.mcp_setup.as_ref())
                    && !setup.matches_config(value)
                {
                    return self.finish_project_codex(request, Err("Saved the workspace settings. Codex did not confirm the new MCP server configuration.".into()));
                }
                if let Some(change) = request.edit.as_ref().and_then(|edit| edit.mcp.as_ref())
                    && !servers.iter().any(|row| row.name == change.server && row.enabled == change.enabled)
                {
                    return self.finish_project_codex(request, Err("Saved the workspace settings. Codex still reports a different effective MCP setting.".into()));
                }
                if let Some(change) = request.edit.as_ref().and_then(|edit| edit.plugin.as_ref()) {
                    let checked = trusted_project_layer(value, &request.workspace)
                        && project_plugin_settings::editable(value, request.plugin_policy).is_ok()
                        && project_plugin_settings::verify_effective(value, request.plugin_catalogue.as_ref(), change).is_ok();
                    if !checked {
                        return self.finish_project_codex(request, Err(project_plugin_settings::UNCONFIRMED.into()));
                    }
                }
                self.project_codex_view(request, effective, allowed_web, servers, value, Some(&revision))
            }
        }
    }

    fn project_codex_view(
        &mut self,
        request: ProjectCodexRequest,
        effective: ProjectCodexValues,
        allowed_web: Vec<WebSearchMode>,
        mcp_servers: Vec<ProjectMcpServer>,
        plugin_config: &Value,
        saved_revision: Option<&str>,
    ) -> io::Result<()> {
        let saved = saved_revision.is_some();
        let result = project_codex_file::read(&request.workspace)
            .map_err(|error| if saved { SAVED_UNVERIFIED } else { error })
            .and_then(|(revision, local, local_mcp, local_plugins)| {
                let mcp_saved = request.edit.as_ref().and_then(|edit| edit.mcp.clone());
                let plugin_saved = request.edit.as_ref().and_then(|edit| edit.plugin.clone());
                let mcp_added = request.edit.as_ref().and_then(|edit| edit.mcp_setup.as_ref())
                    .map(|setup| setup.name.clone());
                if saved_revision.is_some_and(|expected| expected != revision)
                    || request.edit.as_ref().is_some_and(|edit| edit.values != local)
                    || mcp_saved.as_ref().is_some_and(|change| local_mcp.get(&change.server) != Some(&change.enabled))
                    || mcp_added.as_ref().is_some_and(|name| local_mcp.get(name) != Some(&true))
                    || plugin_saved.as_ref().is_some_and(|change| local_plugins.get(&change.selection.id).copied() != change.mode.enabled())
                {
                    return Err("The workspace configuration changed again. Reopen the editor to see the latest settings.");
                }
                let plugin_settings = (request.include_plugins && (!saved || plugin_saved.is_some())).then(|| {
                    project_plugin_settings::view(&request.workspace, &local_plugins, request.plugin_catalogue.as_ref(), plugin_config, request.plugin_policy)
                });
                Ok(ProjectCodexView { revision, local, effective, allowed_web, saved, mcp_servers: Some(mcp_servers), mcp_saved, mcp_setup_available: true, mcp_added, plugin_settings, plugin_saved })
            }).map_err(str::to_owned);
        self.finish_project_codex(request, result)
    }

    pub(super) fn project_codex_failed(&mut self, request: ProjectCodexRequest, step: &ProjectCodexStep) -> io::Result<()> {
        let error = match step {
            ProjectCodexStep::ReloadMcp(..) => MCP_RELOAD_UNVERIFIED,
            ProjectCodexStep::Verify(..) => SAVED_UNVERIFIED,
            _ => CONFIG_UNAVAILABLE,
        };
        self.finish_project_codex(request, Err(error.into()))
    }

    fn finish_project_codex(&mut self, request: ProjectCodexRequest, result: ProjectCodexResult) -> io::Result<()> {
        if request.plugin_catalogue.is_some() {
            self.plugins = None;
        }
        if let Some(reply) = request.reply {
            let _ = reply.send(Ok(result));
            return Ok(());
        }
        self.event(Event::ProjectCodexSettings { workspace: request.workspace, result })
    }
}

fn valid_mcp_server_name(name: &str) -> bool {
    (1..=128).contains(&name.len()) && !name.chars().any(|ch| ch.is_whitespace() || ch.is_control())
}

fn effective_mcp(value: &Value) -> Vec<ProjectMcpServer> {
    value.pointer("/config/mcp_servers").and_then(Value::as_object).into_iter()
        .flatten().filter_map(|(name, settings)| {
            if !valid_mcp_server_name(name) || !settings.is_object() {
                return None;
            }
            let enabled = match &settings["enabled"] {
                Value::Null => true,
                value => value.as_bool()?,
            };
            let revision = format!("{:x}", Sha256::digest(serde_json::to_vec(settings).ok()?));
            Some(ProjectMcpServer { name: name.clone(), enabled, revision })
        }).collect()
}

pub(super) fn trusted_project_layer(value: &Value, workspace: &Path) -> bool {
    let Some(layers) = value["layers"].as_array() else { return false };
    let folder = workspace.join(".codex");
    if let Some(layer) = layers.iter().find(|layer| {
        layer["name"]["type"] == "project"
            && layer["name"]["dotCodexFolder"].as_str().map(Path::new) == Some(folder.as_path())
    }) {
        return layer["disabledReason"].is_null();
    }
    workspace.to_str().is_some_and(|path| value["config"]["projects"][path]["trust_level"] == "trusted")
}

fn effective_values(value: &Value) -> Option<ProjectCodexValues> {
    let config = value["config"].as_object()?;
    let model = config.get("model").and_then(Value::as_str).map(|value| clean(value, 160).replace(['\n', '\t'], " "));
    let web_search = config.get("web_search").and_then(Value::as_str).and_then(WebSearchMode::parse);
    let compaction_tokens = config.get("model_auto_compact_token_limit").and_then(Value::as_i64);
    Some(ProjectCodexValues { model, web_search, compaction_tokens })
}

fn allowed_web(value: &Value) -> Option<Vec<WebSearchMode>> {
    let requirements = value.get("requirements")?;
    if !requirements.is_object() && !requirements.is_null() {
        return None;
    }
    let restriction = &requirements["allowedWebSearchModes"];
    if restriction.is_null() {
        return Some(WebSearchMode::ALL.to_vec());
    }
    let values = restriction.as_array()?;
    if !values.iter().all(Value::is_string) {
        return None;
    }
    Some(WebSearchMode::ALL.into_iter().filter(|mode| {
        *mode == WebSearchMode::Disabled || values.iter().any(|value| value.as_str() == Some(mode.name()))
    }).collect())
}
