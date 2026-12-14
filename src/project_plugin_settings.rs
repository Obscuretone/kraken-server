use super::*;
use crate::engine::engine_plugins::unique_plugin;
use crate::engine::{LocalPlugin, PluginResult, PluginSelection};

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectPluginMode {
    Inherit,
    Enabled,
    Disabled,
}

impl ProjectPluginMode {
    pub(super) fn enabled(self) -> Option<bool> {
        match self {
            Self::Inherit => None,
            Self::Enabled => Some(true),
            Self::Disabled => Some(false),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectPluginChange {
    pub selection: PluginSelection,
    pub mode: ProjectPluginMode,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ProjectPlugin {
    pub selection: PluginSelection,
    pub workspace: Option<bool>,
    pub inherited: Option<bool>,
    pub effective: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ProjectPluginView {
    pub plugins: Vec<ProjectPlugin>,
    pub notice: Option<String>,
}

pub(super) const UNCONFIRMED: &str =
    "Saved the workspace settings. Codex did not confirm the effective plugin setting.";
const STALE: &str =
    "The installed plugin or its source changed. Reopen the workspace editor before saving.";
const UNKNOWN_POLICY: &str = "Codex could not confirm managed plugin policy.";

pub(super) fn installed_selection<'a>(
    catalogue: Option<&'a PluginResult>,
    change: &ProjectPluginChange,
) -> Option<&'a LocalPlugin> {
    let catalogue = catalogue?.as_ref().ok()?;
    unique_plugin(catalogue, &change.selection.id).filter(|plugin| plugin.installed)
}

pub(super) fn check_selection(
    catalogue: Option<&PluginResult>,
    change: &ProjectPluginChange,
) -> Result<(), &'static str> {
    if !matches!(catalogue, Some(Ok(_))) {
        return Err("The local Codex plugin catalogue is unavailable.");
    }
    installed_selection(catalogue, change)
        .filter(|plugin| plugin.selection == change.selection)
        .map(|_| ())
        .ok_or(STALE)
}

pub(super) fn provider_policy(value: &Value) -> Result<Option<bool>, &'static str> {
    let requirements = value.get("requirements").ok_or(UNKNOWN_POLICY)?;
    if !requirements.is_object() && !requirements.is_null() {
        return Err(UNKNOWN_POLICY);
    }
    let features = &requirements["featureRequirements"];
    if !features.is_null() && !features.is_object() {
        return Err(UNKNOWN_POLICY);
    }
    match &features["plugins"] {
        Value::Null => Ok(None),
        Value::Bool(enabled) => Ok(Some(*enabled)),
        _ => Err(UNKNOWN_POLICY),
    }
}

pub(super) fn editable(
    config: &Value,
    policy: Result<Option<bool>, &'static str>,
) -> Result<(), &'static str> {
    let managed = policy?;
    if managed == Some(false) {
        return Err("Managed policy disables Codex plugins.");
    }
    if managed.is_none()
        && config
            .pointer("/config/features/plugins")
            .and_then(Value::as_bool)
            == Some(false)
    {
        return Err("Codex plugins are disabled in this workspace.");
    }
    Ok(())
}

pub(super) fn capture_config(response: &Value) -> Value {
    let activation = |config: &Value| {
        let fields: serde_json::Map<String, Value> = config["plugins"]
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(id, value)| {
                Some((id.clone(), json!({"enabled":value["enabled"].as_bool()?})))
            })
            .collect();
        json!({"plugins":fields,"features":{"plugins":config["features"]["plugins"].as_bool()}})
    };
    let layers: Vec<_> = response["layers"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|layer| {
            json!({
                "name": {
                    "type":layer["name"]["type"].as_str(),
                    "dotCodexFolder":layer["name"]["dotCodexFolder"].as_str(),
                },
                "disabledReason":(!layer["disabledReason"].is_null()).then_some(true),
                "config":activation(&layer["config"]),
            })
        })
        .collect();
    json!({"config":activation(&response["config"]),"layers":layers})
}

pub(super) fn view(
    workspace: &Path,
    local: &BTreeMap<String, bool>,
    catalogue: Option<&PluginResult>,
    config: &Value,
    policy: Result<Option<bool>, &'static str>,
) -> ProjectPluginView {
    if let Err(notice) = editable(config, policy) {
        return ProjectPluginView {
            plugins: Vec::new(),
            notice: Some(notice.into()),
        };
    }
    let Some(Ok(catalogue)) = catalogue else {
        return ProjectPluginView {
            plugins: Vec::new(),
            notice: Some("The local Codex plugin catalogue is unavailable.".into()),
        };
    };
    let plugins = catalogue
        .plugins
        .iter()
        .filter_map(|plugin| {
            let id = &plugin.selection.id;
            if !plugin.installed || unique_plugin(catalogue, id).is_none() {
                return None;
            }
            let workspace_override = local.get(id).copied();
            Some(ProjectPlugin {
                selection: plugin.selection.clone(),
                workspace: workspace_override,
                inherited: if workspace_override.is_none() {
                    Some(plugin.enabled)
                } else {
                    inherited(config, workspace, id)
                },
                effective: plugin.enabled,
            })
        })
        .collect();
    ProjectPluginView {
        plugins,
        notice: None,
    }
}

fn inherited(response: &Value, workspace: &Path, plugin: &str) -> Option<bool> {
    let folder = workspace.join(".codex");
    // Codex returns enabled layers in precedence order. Only the selected
    // project's individual override is removed when the user chooses Inherit.
    response["layers"]
        .as_array()?
        .iter()
        .filter(|layer| {
            layer["disabledReason"].is_null()
                && (layer["name"]["type"] != "project"
                    || layer["name"]["dotCodexFolder"].as_str().map(Path::new) != Some(&folder))
        })
        .find_map(|layer| layer["config"]["plugins"][plugin]["enabled"].as_bool())
        .or_else(|| response["config"]["plugins"]["_default"]["enabled"].as_bool())
}

pub(super) fn verify_catalogue(
    before: Option<&PluginResult>,
    after: &PluginResult,
    change: &ProjectPluginChange,
) -> Result<(), &'static str> {
    let before = installed_selection(before, change).ok_or(UNCONFIRMED)?;
    let after = installed_selection(Some(after), change).ok_or(UNCONFIRMED)?;
    if before.marketplace != after.marketplace
        || before.source != after.source
        || before.version != after.version
        || change
            .mode
            .enabled()
            .is_some_and(|enabled| after.enabled != enabled)
    {
        return Err(UNCONFIRMED);
    }
    Ok(())
}

pub(super) fn verify_effective(
    value: &Value,
    catalogue: Option<&PluginResult>,
    change: &ProjectPluginChange,
) -> Result<(), &'static str> {
    let installed = installed_selection(catalogue, change).ok_or(UNCONFIRMED)?;
    let plugins = &value["config"]["plugins"];
    if plugins[&change.selection.id]["enabled"]
        .as_bool()
        .or_else(|| plugins["_default"]["enabled"].as_bool())
        .is_some_and(|enabled| enabled != installed.enabled)
    {
        return Err(UNCONFIRMED);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn managed_policy_blocks_plugins_and_missing_policy_stays_unavailable() {
        let config = json!({"config":{"features":{"plugins":false}}});
        let force = |value: Value| {
            provider_policy(&json!({"requirements":{"featureRequirements":{"plugins":value}}}))
        };
        assert_eq!(editable(&config, force(json!(true))), Ok(()));
        assert_eq!(
            editable(&config, force(json!(false))),
            Err("Managed policy disables Codex plugins.")
        );
        assert_eq!(editable(&config, force(json!("false"))), Err(UNKNOWN_POLICY));
        assert_eq!(
            editable(&config, provider_policy(&json!({}))),
            Err(UNKNOWN_POLICY)
        );
        assert_eq!(
            editable(&config, provider_policy(&json!({"requirements":null}))),
            Err("Codex plugins are disabled in this workspace.")
        );
    }
}
