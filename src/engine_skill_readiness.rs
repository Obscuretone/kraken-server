use super::{ManagedSkill, ManagedSkillsUpdate, clean};
use crate::workspace_file::{FileReference, read_preview};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const OVERLAP_FILE: &str = ".kraken-skill-overlaps.json";

fn project_catalog<'a>(value: &'a Value, workspace: &Path) -> Option<&'a Value> {
    value["data"]
        .as_array()?
        .iter()
        .find(|entry| entry["cwd"].as_str().map(Path::new) == Some(workspace))
}

pub(super) fn catalog_has_skill_path(value: &Value, workspace: &Path, path: &Path) -> bool {
    project_catalog(value, workspace).and_then(|entry| entry["skills"].as_array())
        .is_some_and(|skills| skills.iter().any(|skill| skill["path"].as_str().map(Path::new) == Some(path)))
}

pub(super) fn catalog_has_mcp_bindings(value: &Value, workspace: &Path) -> bool {
    project_catalog(value, workspace)
        .and_then(|entry| entry["skills"].as_array())
        .into_iter()
        .flatten()
        .filter_map(|skill| skill.pointer("/dependencies/tools")?.as_array())
        .flatten()
        .any(|tool| is_mcp(tool) && McpBinding::read(tool).is_ok())
}

pub(super) struct SkillConnectionCheck {
    pub workspace: PathBuf,
    pub thread: String,
    pub generation: u64,
    pub catalog: Arc<Value>,
    pub config: Arc<Value>,
    pub servers: VecDeque<String>,
    results: HashMap<String, (Option<String>, &'static str)>,
}

impl SkillConnectionCheck {
    pub(super) fn new(
        workspace: PathBuf,
        thread: String,
        generation: u64,
        catalog: Arc<Value>,
        config: &Value,
    ) -> Self {
        let settings = mcp_settings(config);
        let servers = project_catalog(&catalog, &workspace)
            .and_then(|entry| entry["skills"].as_array())
            .into_iter()
            .flatten()
            .filter_map(|skill| skill.pointer("/dependencies/tools")?.as_array())
            .flatten()
            .filter(|tool| is_mcp(tool))
            .filter_map(|tool| McpBinding::read(tool).ok())
            .flat_map(|binding| matching_enabled_servers(binding, settings))
            .map(|(name, _)| name.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        Self {
            workspace,
            thread,
            generation,
            catalog,
            config: Arc::new(serde_json::json!({"config":{"mcp_servers":settings}})),
            servers,
            results: HashMap::new(),
        }
    }

    pub(super) fn record(&mut self, name: String, value: &Value) {
        let Some([row]) = value["data"].as_array().map(Vec::as_slice) else {
            return;
        };
        if row["name"].as_str() != Some(name.as_str()) || !row["pluginId"].is_null() {
            return;
        }
        let origin = match row.get("httpOrigin") {
            Some(Value::Null) => None,
            Some(Value::String(origin)) => Some(origin.clone()),
            _ => return,
        };
        let status = match row["runtimeStatus"].as_str() {
            Some("connected") if row["toolsError"].as_str().is_some() => {
                "connected, tools unavailable"
            }
            Some("connected") => "connected",
            Some("failed") => "failed · Check MCP Servers",
            Some("authenticationRequired") => "sign-in required · Open MCP Servers",
            Some("starting") => "starting",
            Some("notStarted") => "has not started",
            Some("disabled") => "disabled in this chat",
            Some("cancelled") => "connection cancelled",
            _ => return,
        };
        self.results.insert(name, (origin, status));
    }

    pub(super) fn finish(&self, config: &Value) -> Result<ManagedSkillsUpdate, String> {
        let settings = mcp_settings(config);
        let verified = settings.is_some() && settings == mcp_settings(&self.config);
        catalog_with_check(
            &self.catalog,
            &self.workspace,
            config,
            verified.then_some(self),
        )
    }

    fn runtime_label(&self, tool: &Value, settings: Option<&Map<String, Value>>) -> Option<String> {
        if !is_mcp(tool) {
            return None;
        }
        let dependency = single_line(tool["value"].as_str()?, 100);
        let binding = McpBinding::read(tool).ok()?;
        let mut labels = Vec::new();
        for (name, _) in matching_enabled_servers(binding, settings) {
            let Some((origin, status)) = self.results.get(name) else {
                continue;
            };
            if !binding.matches_runtime_origin(origin.as_deref()) {
                continue;
            }
            // Codex reports the chat's named connection, not its full URL or command.
            labels.push(format!("{} {status}", single_line(name, 100)));
        }
        (!labels.is_empty()).then(|| format!("MCP {dependency} · {}", labels.join(" / ")))
    }
}

fn mcp_settings(config: &Value) -> Option<&Map<String, Value>> {
    config
        .pointer("/config/mcp_servers")
        .and_then(Value::as_object)
}

fn matching_enabled_servers<'a>(
    binding: McpBinding<'a>,
    settings: Option<&'a Map<String, Value>>,
) -> impl Iterator<Item = (&'a String, &'a Value)> {
    settings.into_iter().flatten().filter(move |(_, server)| {
        server["enabled"].as_bool() == Some(true) && binding.matches(server)
    })
}

pub(super) fn managed_catalog(
    value: &Value,
    workspace: &Path,
    config: &Value,
) -> Result<ManagedSkillsUpdate, String> {
    catalog_with_check(value, workspace, config, None)
}

fn catalog_with_check(
    value: &Value,
    workspace: &Path,
    config: &Value,
    check: Option<&SkillConnectionCheck>,
) -> Result<ManagedSkillsUpdate, String> {
    let entry = project_catalog(value, workspace)
        .ok_or("Codex did not return the skill catalog for this project.")?;
    let entries = entry["skills"]
        .as_array()
        .ok_or("Invalid Codex skill catalog.")?;
    let mut paths = HashSet::new();
    let mut unreadable = entry["errors"].as_array().map_or(0, Vec::len);
    let (groups, overlaps_unreadable) = match declared_overlaps(workspace) {
        Ok(groups) => (groups, false),
        Err(()) => (BTreeMap::new(), true),
    };
    let settings = mcp_settings(config);
    let mut skills = Vec::new();
    for entry in entries {
        let Some(mut skill) = managed_skill(entry, &groups, settings, check) else {
            unreadable += 1;
            continue;
        };
        if paths.insert(skill.path.clone()) {
            if skill.path.parent().and_then(Path::parent) == Some(workspace.join(".agents/skills").as_path())
                && let Ok(package) = crate::skill_library::project_skill_package(&skill.path)
            {
                skill.scope = format!("Shared skill {} · {}", package.info.id.version, single_line(&package.info.source, 160));
            }
            skills.push(skill);
        }
    }
    Ok(ManagedSkillsUpdate::Catalog {
        skills,
        unreadable,
        overlaps_unreadable,
        checked_thread: check.map(|check| check.thread.clone()),
    })
}

fn managed_skill(
    value: &Value,
    groups: &BTreeMap<String, Vec<String>>,
    settings: Option<&Map<String, Value>>,
    check: Option<&SkillConnectionCheck>,
) -> Option<ManagedSkill> {
    let path = PathBuf::from(value["path"].as_str()?);
    if !path.is_absolute() {
        return None;
    }
    let name = value["name"]
        .as_str()
        .filter(|name| !name.trim().is_empty())?;
    let description = value
        .pointer("/interface/shortDescription")
        .and_then(Value::as_str)
        .or_else(|| value["shortDescription"].as_str())
        .or_else(|| value["description"].as_str())
        .unwrap_or_default();
    let scope = match value["scope"].as_str() {
        Some("repo") => "Project",
        Some("user") => "User",
        Some("system") => "System",
        Some("admin") => "Managed",
        _ => "Unknown source",
    };
    let declaration = &value["dependencies"];
    let tools = declaration["tools"].as_array();
    let dependencies = match tools {
        Some(tools) => tools
            .iter()
            .map(|tool| skill_dependency_status(tool, settings))
            .collect(),
        None if declaration.is_null() => Vec::new(),
        None => vec!["Dependency status unknown (incomplete Codex metadata)".into()],
    };
    let checked_dependencies = check.zip(tools).and_then(|(check, tools)| {
        let checked: Vec<_> = tools
            .iter()
            .zip(&dependencies)
            .map(|(tool, fallback)| {
                check
                    .runtime_label(tool, settings)
                    .unwrap_or_else(|| fallback.clone())
            })
            .collect();
        (checked != dependencies).then_some(checked)
    });
    Some(ManagedSkill {
        name: single_line(name, 100),
        path,
        scope: scope.into(),
        description: clean(description, 320),
        enabled: value["enabled"].as_bool()?,
        dependencies,
        checked_dependencies,
        provider_name: name.into(),
        overlap_groups: groups
            .iter()
            .filter(|(_, names)| names.iter().any(|member| member == name))
            .map(|(group, _)| group.clone())
            .collect(),
    })
}

fn single_line(value: &str, length: usize) -> String {
    clean(value, length).replace(['\n', '\t'], " ")
}

fn declared_overlaps(workspace: &Path) -> Result<BTreeMap<String, Vec<String>>, ()> {
    let reference = FileReference {
        path: OVERLAP_FILE.into(),
        line: None,
    };
    let preview = match read_preview(workspace, reference) {
        Ok(preview) => preview,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(_) => return Err(()),
    };
    if preview.truncated {
        return Err(());
    }
    let groups: BTreeMap<String, Vec<String>> =
        serde_json::from_str(&preview.text).map_err(|_| ())?;
    let valid_text = |text: &str| {
        !text.is_empty()
            && text.len() <= 128
            && text.trim() == text
            && !text.chars().any(char::is_control)
    };
    if groups.iter().any(|(label, names)| {
        !valid_text(label)
            || names.iter().any(|name| !valid_text(name))
            || names.iter().collect::<HashSet<_>>().len() < 2
    }) {
        return Err(());
    }
    Ok(groups)
}

/// Each string belongs to the corresponding catalog row. Only enabled
/// paths take part, and declared overlaps require two different skill names.
pub fn active_skill_overlaps<'a>(
    skills: impl IntoIterator<Item = &'a ManagedSkill>,
) -> Vec<String> {
    let skills: Vec<_> = skills.into_iter().collect();
    let mut names = HashMap::new();
    let mut groups: HashMap<&str, HashSet<&str>> = HashMap::new();
    for skill in skills.iter().copied().filter(|skill| skill.enabled) {
        *names.entry(skill.provider_name.as_str()).or_insert(0) += 1;
        for group in &skill.overlap_groups {
            groups
                .entry(group)
                .or_default()
                .insert(&skill.provider_name);
        }
    }
    skills
        .into_iter()
        .map(|skill| {
            if !skill.enabled {
                return String::new();
            }
            let mut labels = Vec::new();
            if names[skill.provider_name.as_str()] > 1 {
                labels.push("Multiple enabled skills share this name".into());
            }
            for group in &skill.overlap_groups {
                if groups[group.as_str()].len() > 1 {
                    labels.push(format!("Declared overlap: {group}"));
                }
            }
            labels.join("  •  ")
        })
        .collect()
}

pub(super) fn is_mcp(tool: &Value) -> bool {
    tool["type"]
        .as_str()
        .is_some_and(|kind| kind.eq_ignore_ascii_case("mcp"))
}

pub(super) fn describe_skill_connections(tools: &[Value], config: &Value) -> (Vec<String>, Option<Value>) {
    let settings = mcp_settings(config);
    let mut complete = settings.is_some();
    let mut selected = BTreeMap::new();
    let mut labels = Vec::new();
    for tool in tools.iter().filter(|tool| is_mcp(tool)) {
        let dependency = single_line(tool["value"].as_str().unwrap_or("Unnamed MCP server"), 100);
        let capability = tool["description"].as_str().map(str::trim).filter(|text| !text.is_empty())
            .map(|text| single_line(text, 240))
            .unwrap_or_else(|| "The skill does not describe the available tools.".into());
        let binding = McpBinding::read(tool).ok();
        let destination = match binding {
            Some(McpBinding::Http(endpoint)) => url::Url::parse(endpoint).ok()
                .filter(|url| matches!(url.scheme(), "http" | "https"))
                .map(|url| url.origin().ascii_serialization()),
            Some(McpBinding::Stdio(_)) => Some("stdio process on the Codex host".into()),
            None => None,
        };
        let enabled = binding.into_iter().flat_map(|binding| matching_enabled_servers(binding, settings))
            .collect::<Vec<_>>();
        complete &= destination.is_some() && !enabled.is_empty();
        let names = enabled.iter().map(|(name, server)| {
                selected.insert((*name).clone(), (*server).clone());
                single_line(name, 100)
            }).collect::<Vec<_>>();
        let name = match names.as_slice() {
            [] => format!("{dependency} · No verified matching server"),
            [server] if server == &dependency => dependency,
            _ => format!("{dependency} · {}", names.join(", ")),
        };
        labels.push(format!(
            "{name} · {}\n{capability}",
            destination.unwrap_or_else(|| "Destination unavailable".into())
        ));
    }
    (labels, complete.then(|| serde_json::json!(selected)))
}

#[derive(Clone, Copy)]
enum McpBinding<'a> {
    Http(&'a str),
    Stdio(&'a str),
}

impl<'a> McpBinding<'a> {
    fn read(tool: &'a Value) -> Result<Self, &'static str> {
        let transport = match &tool["transport"] {
            Value::Null => "streamable_http",
            Value::String(transport) => transport,
            _ => return Err("Unknown · Incomplete Codex metadata"),
        };
        let field = |key: &str| {
            tool[key]
                .as_str()
                .map(str::trim)
                .filter(|text| !text.is_empty())
        };
        if transport.eq_ignore_ascii_case("streamable_http") {
            field("url")
                .map(Self::Http)
                .ok_or("Endpoint missing · Fix skill declaration")
        } else if transport.eq_ignore_ascii_case("stdio") {
            field("command")
                .map(Self::Stdio)
                .ok_or("Command missing · Fix skill declaration")
        } else {
            Err("Unsupported transport · Fix skill declaration")
        }
    }

    fn matches(self, server: &Value) -> bool {
        // Codex compares the full trimmed URL or command, independent of the server name.
        let (key, other, value) = match self {
            Self::Http(url) => ("url", "command", url),
            Self::Stdio(command) => ("command", "url", command),
        };
        server[other].is_null() && server[key].as_str().map(str::trim) == Some(value)
    }

    fn matches_runtime_origin(self, origin: Option<&str>) -> bool {
        match self {
            Self::Http(endpoint) => url::Url::parse(endpoint)
                .ok()
                .is_some_and(|url| origin == Some(url.origin().ascii_serialization().as_str())),
            Self::Stdio(_) => origin.is_none(),
        }
    }
}

fn skill_dependency_status(tool: &Value, settings: Option<&Map<String, Value>>) -> String {
    let (Some(kind), Some(name)) = (tool["type"].as_str(), tool["value"].as_str()) else {
        return "Dependency status unknown (incomplete Codex metadata)".into();
    };
    let name = single_line(name, 100);
    if !is_mcp(tool) {
        return format!(
            "{} {name} · Unknown (unsupported dependency type)",
            single_line(kind, 30)
        );
    }
    let readiness = McpBinding::read(tool)
        .map(|binding| mcp_readiness(binding, settings))
        .unwrap_or_else(|reason| reason);
    format!("MCP {name} · {readiness}")
}

fn mcp_readiness(binding: McpBinding<'_>, settings: Option<&Map<String, Value>>) -> &'static str {
    if let Some(settings) = settings {
        let mut matching = settings
            .values()
            .filter(|server| binding.matches(server))
            .peekable();
        if matching.peek().is_none() {
            if let McpBinding::Stdio(command) = binding
                && let Some(problem) = local_command_problem(command)
            {
                return problem;
            }
            return "No matching server in Codex settings · Check MCP Servers";
        }
        let mut enabled = false;
        let mut local = true;
        let mut unknown = false;
        for server in matching {
            match server["enabled"].as_bool() {
                Some(true) => {
                    enabled = true;
                    local &= server["environment_id"].as_str() == Some("local");
                }
                Some(false) => {}
                None => unknown = true,
            }
        }
        if enabled {
            if local
                && let McpBinding::Stdio(command) = binding
                && let Some(problem) = local_command_problem(command)
            {
                return problem;
            }
            return "Matching server configured · Connection unverified";
        }
        if !unknown {
            return "Matching server disabled · Check MCP Servers";
        }
    }
    if let McpBinding::Stdio(command) = binding
        && let Some(problem) = local_command_problem(command)
    {
        return problem;
    }
    "Unknown (connection unverified)"
}

fn local_command_problem(command: &str) -> Option<&'static str> {
    let command = Path::new(command);
    if !command.is_absolute() {
        return None;
    }
    match std::fs::metadata(command) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            Some("Local command missing · Install or correct path")
        }
        Ok(file) if !file.is_file() || file.permissions().mode() & 0o111 == 0 => {
            Some("Local command cannot run · Check file permissions")
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;

    #[test]
    fn skill_dependencies_report_exact_configuration_and_keep_runtime_unknown() {
        let declaration = json!({
            "type": "MCP", "value": "notes", "url": "https://example.invalid/a?secret=fixture"
        });
        let servers = json!({
            "notes": {"url": "https://example.invalid/b", "enabled": true},
            "other": {"url": "https://example.invalid/a?secret=fixture", "enabled": false}
        });
        assert_eq!(
            skill_dependency_status(&declaration, None),
            "MCP notes · Unknown (connection unverified)"
        );
        assert_eq!(
            skill_dependency_status(&declaration, servers.as_object()),
            "MCP notes · Matching server disabled · Check MCP Servers"
        );
        let mut servers = servers;
        servers["other"]["enabled"] = true.into();
        assert_eq!(
            skill_dependency_status(&declaration, servers.as_object()),
            "MCP notes · Matching server configured · Connection unverified"
        );
        servers.as_object_mut().unwrap().remove("other");
        assert_eq!(
            skill_dependency_status(&declaration, servers.as_object()),
            "MCP notes · No matching server in Codex settings · Check MCP Servers"
        );
        assert_eq!(
            skill_dependency_status(&json!({"type":"env_var", "value":"TOKEN"}), None),
            "env_var TOKEN · Unknown (unsupported dependency type)"
        );
    }

    #[test]
    fn skill_stdio_readiness_checks_only_metadata_for_absolute_local_paths() {
        let root =
            std::env::temp_dir().join(format!("kraken-skill-readiness-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let program = root.join("private-command");
        let declaration =
            json!({"type":"mcp", "value":"archive", "transport":"stdio", "command":program});
        assert_eq!(
            skill_dependency_status(&declaration, None),
            "MCP archive · Local command missing · Install or correct path"
        );
        let mut config =
            json!({"fixture": {"command":program, "enabled":true, "environment_id":"remote"}});
        assert_eq!(
            skill_dependency_status(&declaration, config.as_object()),
            "MCP archive · Matching server configured · Connection unverified"
        );
        config["fixture"]["environment_id"] = "local".into();
        fs::write(&program, "disposable fixture").unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(
            skill_dependency_status(&declaration, config.as_object()),
            "MCP archive · Local command cannot run · Check file permissions"
        );
        fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(
            skill_dependency_status(&declaration, config.as_object()),
            "MCP archive · Matching server configured · Connection unverified"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn skill_connection_status_requires_the_same_enabled_binding_and_a_named_runtime_result() {
        let workspace = PathBuf::from("/project");
        let catalog = Arc::new(json!({"data":[{"cwd":workspace,"skills":[{
            "name":"layout","path":"/project/layout/SKILL.md","enabled":true,
            "dependencies":{"tools":[
                {"type":"mcp","value":"design","url":"https://example.invalid/design"},
                {"type":"mcp","value":"alternate","url":"https://example.invalid/alternate"}
            ]}
        }]}]}));
        let config = json!({"config":{"mcp_servers":{
            "renamed": {"url":"https://example.invalid/design","enabled":true},
            "disabled": {"url":"https://example.invalid/alternate","enabled":false},
            "unrelated": {"url":"https://example.invalid/elsewhere","enabled":true}
        }}});
        let mut check =
            SkillConnectionCheck::new(workspace, "selected".into(), 1, catalog, &config);
        assert_eq!(check.servers, ["renamed"]);
        let state = |check: &SkillConnectionCheck, config: &Value| {
            let ManagedSkillsUpdate::Catalog {
                mut skills,
                checked_thread,
                ..
            } = check.finish(config).unwrap()
            else {
                panic!("expected a catalog");
            };
            (skills.remove(0).checked_dependencies, checked_thread)
        };
        for (name, origin, plugin, runtime) in [
            (
                "unrelated",
                "https://example.invalid",
                Value::Null,
                json!("connected"),
            ),
            (
                "renamed",
                "https://wrong.invalid",
                Value::Null,
                json!("connected"),
            ),
            (
                "renamed",
                "https://example.invalid",
                json!("plugin"),
                json!("connected"),
            ),
            (
                "renamed",
                "https://example.invalid",
                Value::Null,
                Value::Null,
            ),
        ] {
            check.results.clear();
            check.record("renamed".into(), &json!({"data":[{"name":name,
                "httpOrigin":origin,"pluginId":plugin,"runtimeStatus":runtime,"authStatus":"oAuth"
            }]}));
            assert_eq!(state(&check, &config), (None, Some("selected".into())));
        }
        check.record(
            "renamed".into(),
            &json!({"data":[{"name":"renamed","httpOrigin":"https://example.invalid",
                "pluginId":null,"runtimeStatus":"connected"
            }]}),
        );
        let (labels, thread) = state(&check, &config);
        assert_eq!(thread.as_deref(), Some("selected"));
        assert_eq!(
            labels.unwrap(),
            [
                "MCP design · renamed connected",
                "MCP alternate · Matching server disabled · Check MCP Servers",
            ]
        );

        let mut updated = config.clone();
        updated["config"]["mcp_servers"]["renamed"]["url"] =
            json!("https://example.invalid/different");
        assert_eq!(state(&check, &updated), (None, None));
    }

    #[test]
    fn skill_overlap_declarations_keep_toggles_and_duplicate_paths_independent() {
        let root =
            std::env::temp_dir().join(format!("kraken-skill-overlap-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        fs::write(
            root.join(OVERLAP_FILE),
            r#"{"Design guidance":["layout","typography","uninstalled"]}"#,
        )
        .unwrap();
        let row = |name, path, enabled| json!({"name":name,"path":path,"enabled":enabled});
        let catalog = json!({"data":[{"cwd":root,"skills":[
            row("layout", "/repo/layout/SKILL.md", true),
            row("layout", "/user/layout/SKILL.md", true),
            row("layout", "/user/layout/SKILL.md", true),
            row("typography", "/user/typography/SKILL.md", false)
        ]}]});
        let ManagedSkillsUpdate::Catalog {
            mut skills,
            unreadable: 0,
            overlaps_unreadable: false,
            ..
        } = managed_catalog(&catalog, &root, &Value::Null).unwrap()
        else {
            panic!("expected catalog with valid declarations")
        };
        let duplicate = "Multiple enabled skills share this name";
        assert_eq!(active_skill_overlaps(&skills), [duplicate, duplicate, ""]);
        skills[1].enabled = false;
        skills[2].enabled = true;
        let declared = "Declared overlap: Design guidance";
        assert_eq!(active_skill_overlaps(&skills), [declared, "", declared]);
        skills[0].enabled = false;
        assert_eq!(active_skill_overlaps(&skills), ["", "", ""]);

        fs::write(
            root.join(OVERLAP_FILE),
            r#"{"Invalid":["layout","layout"]}"#,
        )
        .unwrap();
        assert!(
            matches!(managed_catalog(&catalog, &root, &Value::Null).unwrap(),
                ManagedSkillsUpdate::Catalog { skills, overlaps_unreadable: true, .. }
                    if active_skill_overlaps(&skills) == [duplicate, duplicate, ""]
            )
        );
        fs::remove_dir_all(root).unwrap();
    }
}
