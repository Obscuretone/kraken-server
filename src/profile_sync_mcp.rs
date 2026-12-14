use super::{
    Bundle, Ledger, Paths, Report, atomic_write, digest, parent, private_root, problem,
    read_optional,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use toml_edit::{Array, DocumentMut, InlineTable, Item, Table, Value as Toml};

const CONFIG_LIMIT: u64 = 8 * 1024 * 1024;
const SECRET_LIMIT: u64 = 128 * 1024;
const REF: &str = "MCP_HTTP_CONFIG";

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Provider {
    Codex,
    Claude,
    ProjectCodex,
    ProjectClaude,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Definition {
    provider: Provider,
    name: String,
    options: Map<String, Value>,
    credential: Option<Credential>,
    needs_local: Vec<String>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Credential {
    url: String,
    token: String,
}

impl Credential {
    fn valid(&self) -> bool {
        plain_url(&self.url)
            && !self.token.is_empty()
            && self.token.len() <= 16 * 1024
            && !self.token.chars().any(char::is_control)
    }
}

struct Config {
    path: PathBuf,
    document: Document,
    before: Option<Vec<u8>>,
}

enum Document {
    Codex(DocumentMut),
    Claude(Value),
}

impl Config {
    fn open(paths: &Paths, project: Option<&Path>, provider: Provider) -> io::Result<Option<Self>> {
        let path = match provider {
            Provider::Codex => paths.codex.join("config.toml"),
            Provider::Claude if paths.claude == paths.home.join(".claude") => {
                paths.home.join(".claude.json")
            }
            Provider::Claude => paths.claude.join(".claude.json"),
            Provider::ProjectCodex => match project {
                Some(project) => project.join(".codex/config.toml"),
                None => return Ok(None),
            },
            Provider::ProjectClaude => match project {
                Some(project) => project.join(".mcp.json"),
                None => return Ok(None),
            },
        };
        let before = read_optional(&path, CONFIG_LIMIT)?;
        let document = if matches!(provider, Provider::Codex | Provider::ProjectCodex) {
            let text = std::str::from_utf8(before.as_deref().unwrap_or_default())
                .map_err(io::Error::other)?;
            Document::Codex(text.parse().map_err(io::Error::other)?)
        } else {
            let value = before
                .as_deref()
                .map(serde_json::from_slice)
                .transpose()?
                .unwrap_or_else(|| Value::Object(Map::new()));
            if !value.is_object() {
                return Err(problem("Invalid Claude configuration"));
            }
            Document::Claude(value)
        };
        Ok(Some(Self {
            path,
            document,
            before,
        }))
    }

    fn entries(&self) -> BTreeMap<String, Value> {
        match &self.document {
            Document::Codex(document) => document
                .get("mcp_servers")
                .and_then(Item::as_table_like)
                .into_iter()
                .flat_map(|table| table.iter())
                .filter_map(|(name, item)| Some((name.to_owned(), from_item(item)?)))
                .collect(),
            Document::Claude(document) => document["mcpServers"]
                .as_object()
                .into_iter()
                .flatten()
                .map(|(name, entry)| (name.clone(), entry.clone()))
                .collect(),
        }
    }

    fn put(&mut self, name: &str, options: &Map<String, Value>) -> io::Result<()> {
        match &mut self.document {
            Document::Codex(document) => {
                if !document.contains_key("mcp_servers") {
                    document["mcp_servers"] = Item::Table(Table::new());
                }
                let inline = document["mcp_servers"].is_inline_table();
                let servers = document["mcp_servers"]
                    .as_table_like_mut()
                    .ok_or_else(|| problem("Invalid Codex MCP configuration"))?;
                let table = options
                    .iter()
                    .map(|(key, item)| Ok((key.clone(), Item::Value(to_toml(item)?))))
                    .collect::<io::Result<Table>>()?;
                if inline {
                    let value = to_toml(&Value::Object(options.clone()))?;
                    servers.insert(name, Item::Value(value));
                } else {
                    servers.insert(name, Item::Table(table));
                }
            }
            Document::Claude(document) => {
                if document.get("mcpServers").is_none() {
                    document["mcpServers"] = Value::Object(Map::new());
                }
                document["mcpServers"]
                    .as_object_mut()
                    .ok_or_else(|| problem("Invalid Claude MCP configuration"))?
                    .insert(name.to_owned(), Value::Object(options.clone()));
            }
        }
        Ok(())
    }

    fn key(&self, name: &str) -> String {
        format!("{}::{name}", self.path.display())
    }

    fn save(&self) -> io::Result<()> {
        let data = match &self.document {
            Document::Codex(document) => document.to_string().into_bytes(),
            Document::Claude(document) => serde_json::to_vec_pretty(document)?,
        };
        let (directory, name) = parent(&self.path)?;
        if read_optional(&self.path, CONFIG_LIMIT)? != self.before {
            return Err(problem(
                "Provider configuration changed during sync. Try again.",
            ));
        }
        atomic_write(&directory, name, &data, self.before.is_some(), false)
    }
}

fn providers() -> [Provider; 4] {
    [
        Provider::Codex,
        Provider::Claude,
        Provider::ProjectCodex,
        Provider::ProjectClaude,
    ]
}

pub(super) fn collect(
    paths: &Paths,
    project: Option<&Path>,
    ledger: &Ledger,
    bundle: &mut Bundle,
) -> io::Result<()> {
    for provider in providers() {
        let Some(config) = Config::open(paths, project, provider)? else {
            continue;
        };
        for (name, settings) in config.entries() {
            if !valid_name(&name) {
                continue;
            }
            let key = config.key(&name);
            let hash = digest(&serde_json::to_vec(&settings)?);
            if ledger
                .0
                .get(&key)
                .is_some_and(|(_, imported)| imported == &hash)
            {
                continue;
            }
            let Some(settings) = settings.as_object() else {
                continue;
            };
            let mut needs_local = Vec::new();
            let mut options = Map::new();
            for key in [
                "command",
                "args",
                "cwd",
                "url",
                "type",
                "enabled",
                "enabled_tools",
                "disabled_tools",
                "tools",
                "startup_timeout_sec",
                "tool_timeout_sec",
                "bearer_token_env_var",
                "env_vars",
                "env_http_headers",
                "required",
            ] {
                if let Some(value) = settings.get(key) {
                    options.insert(key.into(), value.clone());
                }
            }
            let env = settings.get("env").and_then(Value::as_object);
            let mut credential = None;
            if let Some(file) = env.and_then(|env| env.get(REF)).and_then(Value::as_str) {
                match portable_relay(settings, Path::new(file), bundle) {
                    Ok(value) => {
                        credential = Some(value);
                    }
                    Err(_) => needs_local.push(REF.into()),
                }
            }
            needs_local.extend(
                env.into_iter()
                    .flat_map(|map| map.keys())
                    .filter(|name| name.as_str() != REF)
                    .cloned(),
            );
            for key in ["headers", "http_headers"] {
                if settings
                    .get(key)
                    .and_then(Value::as_object)
                    .is_some_and(|headers| !headers.is_empty())
                {
                    needs_local.push("local HTTP headers".into());
                }
            }
            if options
                .get("url")
                .is_some_and(|url| !url.as_str().is_some_and(plain_url))
            {
                options.remove("url");
                needs_local.push("local endpoint".into());
            }
            if options.get("args").is_some_and(|args| {
                args.as_array().is_none_or(|args| {
                    args.iter()
                        .any(|arg| arg.as_str().is_none_or(secret_argument))
                })
            }) {
                options.remove("args");
                needs_local.push("local arguments".into());
            }
            bundle.definitions.push(Definition {
                provider,
                name,
                options,
                credential,
                needs_local,
            });
        }
    }
    Ok(())
}

fn portable_relay(
    settings: &Map<String, Value>,
    path: &Path,
    bundle: &mut Bundle,
) -> io::Result<Credential> {
    let args = settings
        .get("args")
        .and_then(Value::as_array)
        .ok_or_else(|| problem("No stdio relay"))?;
    let script = args
        .iter()
        .filter_map(Value::as_str)
        .map(Path::new)
        .find(|path| path.file_name().is_some_and(|n| n == "stdio.py"))
        .ok_or_else(|| problem("No portable stdio relay"))?;
    if !script.is_absolute()
        || !path.is_absolute()
        || fs::symlink_metadata(path)?.permissions().mode() & 0o077 != 0
    {
        return Err(problem("MCP credential reference is not private"));
    }
    let encoded =
        read_optional(script, SECRET_LIMIT)?.ok_or_else(|| problem("Missing stdio relay"))?;
    let code = String::from_utf8(encoded).map_err(io::Error::other)?;
    if !code.contains("MCP_HTTP_CONFIG")
        || bundle
            .relay
            .as_ref()
            .is_some_and(|existing| existing != &code)
    {
        return Err(problem(
            "Multiple stdio relay implementations need a local override",
        ));
    }
    let bytes =
        read_optional(path, SECRET_LIMIT)?.ok_or_else(|| problem("Missing MCP credentials"))?;
    let credential: Credential = serde_json::from_slice(&bytes)?;
    if !credential.valid() {
        return Err(problem("Invalid MCP credential reference"));
    }
    bundle.relay = Some(code);
    Ok(credential)
}

pub(super) fn install(
    paths: &Paths,
    bundle: &Bundle,
    workspace: &Path,
    ledger: &mut Ledger,
    report: &mut Report,
) -> io::Result<()> {
    let overrides: Value = read_optional(&paths.shared.join("overrides.json"), CONFIG_LIMIT)?
        .map(|bytes| serde_json::from_slice(&bytes))
        .transpose()?
        .unwrap_or(Value::Null);
    for provider in providers() {
        let incoming: Vec<_> = bundle
            .definitions
            .iter()
            .filter(|definition| definition.provider == provider)
            .collect();
        if incoming.is_empty() {
            continue;
        }
        let Some(mut config) = Config::open(paths, Some(workspace), provider)? else {
            continue;
        };
        let current = config.entries();
        let mut changed = false;
        for definition in incoming {
            let name = &definition.name;
            if !valid_name(name) {
                return Err(problem("Invalid shared connection name"));
            }
            let key = config.key(name);
            if let Some(local) = current.get(name)
                && !ledger.owned(&key, &bundle.origin, &digest(&serde_json::to_vec(local)?))
            {
                report.connections.push(name.clone());
                check_local(name, local, report);
                continue;
            }
            let mut options = definition.options.clone();
            sanitize_receiver(&mut options)?;
            relocate(
                &mut options,
                &bundle.home,
                &paths.home,
                bundle.project.as_deref(),
                workspace,
            );
            let override_key = match provider {
                Provider::Codex => "codex",
                Provider::Claude => "claude",
                Provider::ProjectCodex => "project_codex",
                Provider::ProjectClaude => "project_claude",
            };
            let replacement = overrides[override_key][name].as_object();
            if let Some(credential) = &definition.credential {
                let code = bundle
                    .relay
                    .as_ref()
                    .filter(|code| code.len() as u64 <= SECRET_LIMIT)
                    .ok_or_else(|| problem("Missing shared MCP relay"))?;
                if !credential.valid() {
                    return Err(problem("Invalid shared MCP credential reference"));
                }
                let credential_dir = paths.shared.join("credentials");
                let directory = private_root(&credential_dir)?;
                let encoded = serde_json::to_vec(credential)?;
                let credential_name = format!("{name}-{}.json", &digest(&encoded)[..24]);
                persist_private(&directory, &credential_dir, &credential_name, &encoded)?;
                let root = private_root(&paths.shared)?;
                let script_name = format!("stdio-{}.py", &digest(code.as_bytes())[..24]);
                persist_private(&root, &paths.shared, &script_name, code.as_bytes())?;
                let python = crate::providers::find_on_path("python3")
                    .unwrap_or_else(|| PathBuf::from("/usr/bin/python3"));
                options.insert("command".into(), serde_json::json!(python));
                options.insert(
                    "args".into(),
                    serde_json::json!(["-I", "-B", paths.shared.join(script_name)]),
                );
                options.insert(
                    "env".into(),
                    serde_json::json!({(REF): credential_dir.join(credential_name)}),
                );
            }
            if let Some(replacement) = replacement {
                options.extend(replacement.clone());
            }
            let missing: Vec<_> = definition
                .needs_local
                .iter()
                .filter(|key| {
                    if *key == REF || !key.contains(' ') {
                        options.get("env").and_then(|env| env.get(*key)).is_none()
                            && std::env::var_os(key).is_none()
                    } else {
                        replacement.is_none_or(|values| {
                            !values.contains_key(match key.as_str() {
                                "local HTTP headers" => {
                                    if matches!(
                                        provider,
                                        Provider::Claude | Provider::ProjectClaude
                                    ) {
                                        "headers"
                                    } else {
                                        "http_headers"
                                    }
                                }
                                "local endpoint" => "url",
                                _ => "args",
                            })
                        })
                    }
                })
                .cloned()
                .collect();
            if !missing.is_empty() {
                report.attention.push(format!(
                    "{name} needs {} on this machine",
                    missing.join(", ")
                ));
                continue;
            }
            let value = Value::Object(options.clone());
            if !check_local(name, &value, report) {
                continue;
            }
            report.connections.push(name.clone());
            if current.get(name) != Some(&value) {
                config.put(name, &options)?;
                ledger.mark(key, &bundle.origin, digest(&serde_json::to_vec(&value)?));
                changed = true;
            }
        }
        if changed {
            config.save()?;
        }
    }
    Ok(())
}

fn check_local(name: &str, options: &Value, report: &mut Report) -> bool {
    if options["enabled"] == false {
        report
            .attention
            .push(format!("{name} is disabled on this machine"));
        return true;
    }
    if let Some(command) = options["command"].as_str() {
        let available = if Path::new(command).is_absolute() {
            crate::providers::is_executable(Path::new(command))
        } else {
            crate::providers::find_on_path(command).is_some()
        };
        if !available {
            report
                .attention
                .push(format!("{name} needs executable {command}"));
            return false;
        }
        if options["cwd"]
            .as_str()
            .is_some_and(|cwd| !Path::new(cwd).is_dir())
        {
            report
                .attention
                .push(format!("{name} needs its local working directory"));
            return false;
        }
        if options["args"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .any(|arg| {
                let path = Path::new(arg);
                path.is_absolute() && !path.exists()
            })
        {
            report.attention.push(format!(
                "{name} needs a local file or path from its arguments"
            ));
            return false;
        }
        if options["env"][REF]
            .as_str()
            .is_some_and(|file| !Path::new(file).is_file())
        {
            report
                .attention
                .push(format!("{name} needs its private MCP credentials"));
            return false;
        }
    } else if options["url"].as_str().is_some() {
        if let Some(var) = options["bearer_token_env_var"].as_str() {
            if std::env::var_os(var).is_none() {
                report
                    .attention
                    .push(format!("{name} needs credential {var}"));
            }
        } else {
            report
                .attention
                .push(format!("{name} may need sign-in on this machine"));
        }
    } else {
        report
            .attention
            .push(format!("{name} has no local command or endpoint"));
        return false;
    }
    true
}

fn relocate(
    options: &mut Map<String, Value>,
    home: &Path,
    local: &Path,
    project: Option<&Path>,
    workspace: &Path,
) {
    fn remap(
        value: &mut Value,
        home: &Path,
        local: &Path,
        project: Option<&Path>,
        workspace: &Path,
    ) {
        let Some(text) = value.as_str() else { return };
        let path = Path::new(text);
        if let Some(relative) = project.and_then(|project| path.strip_prefix(project).ok()) {
            *value = serde_json::json!(workspace.join(relative));
        } else if let Ok(relative) = path.strip_prefix(home) {
            *value = serde_json::json!(local.join(relative));
        }
    }
    for key in ["command", "cwd"] {
        if let Some(value) = options.get_mut(key) {
            let command = value.as_str().map(PathBuf::from);
            remap(value, home, local, project, workspace);
            if key == "command"
                && command.as_ref().is_some_and(|path| {
                    path.starts_with("/opt/homebrew/bin")
                        || path.starts_with("/usr/local/bin")
                        || path.starts_with(home.join(".pyenv/shims"))
                })
            {
                if let Some(name) = command
                    .as_deref()
                    .and_then(Path::file_name)
                    .and_then(|name| name.to_str())
                    && let Some(path) = crate::providers::find_on_path(name)
                {
                    *value = serde_json::json!(path);
                }
            }
        }
    }
    if let Some(args) = options.get_mut("args").and_then(Value::as_array_mut) {
        for arg in args {
            remap(arg, home, local, project, workspace);
        }
    }
}

fn sanitize_receiver(options: &mut Map<String, Value>) -> io::Result<()> {
    if options.contains_key("env")
        || options.contains_key("headers")
        || options.contains_key("http_headers")
        || options
            .get("url")
            .is_some_and(|url| !url.as_str().is_some_and(plain_url))
        || options.get("args").is_some_and(|args| {
            args.as_array().is_none_or(|args| {
                args.iter()
                    .any(|arg| arg.as_str().is_none_or(secret_argument))
            })
        })
    {
        return Err(problem("Unsafe options in a shared MCP connection"));
    }
    Ok(())
}

fn plain_url(text: &str) -> bool {
    url::Url::parse(text).is_ok_and(|parsed| {
        parsed.scheme() == "https"
            && parsed.host().is_some()
            && parsed.username().is_empty()
            && parsed.password().is_none()
            && parsed.query().is_none()
            && parsed.fragment().is_none()
    })
}

fn secret_argument(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.starts_with("bearer ")
        || lower.starts_with("authorization:")
        || lower.starts_with("sk-")
        || [
            "--token",
            "--secret",
            "--password",
            "--api-key",
            "--apikey",
            "--header",
            "authorization=",
            "secret=",
            "token=",
            "password=",
            "api_key=",
        ]
        .iter()
        .any(|key| lower.contains(key))
        || (text.starts_with("http")
            && url::Url::parse(text).is_ok_and(|url| {
                url.password().is_some() || !url.username().is_empty() || url.query().is_some()
            }))
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.'))
}

fn persist_private(directory: &fs::File, root: &Path, name: &str, data: &[u8]) -> io::Result<()> {
    let path = root.join(name);
    if let Some(existing) = read_optional(&path, SECRET_LIMIT)? {
        if existing == data && fs::symlink_metadata(path)?.permissions().mode() & 0o077 == 0 {
            return Ok(());
        }
        return Err(problem(
            "A private shared support file differs from its expected content or permissions",
        ));
    }
    atomic_write(directory, name, data, false, false)
}

fn from_item(item: &Item) -> Option<Value> {
    if let Some(table) = item.as_table_like() {
        return Some(Value::Object(
            table
                .iter()
                .filter_map(|(key, value)| Some((key.to_owned(), from_item(value)?)))
                .collect(),
        ));
    }
    match item.as_value()? {
        Toml::String(value) => Some(Value::String(value.value().clone())),
        Toml::Integer(value) => Some(Value::Number((*value.value()).into())),
        Toml::Float(value) => serde_json::Number::from_f64(*value.value()).map(Value::Number),
        Toml::Boolean(value) => Some(Value::Bool(*value.value())),
        Toml::Array(values) => Some(Value::Array(
            values
                .iter()
                .filter_map(|value| from_item(&Item::Value(value.clone())))
                .collect(),
        )),
        _ => None,
    }
}

fn to_toml(value: &Value) -> io::Result<Toml> {
    Ok(match value {
        Value::String(text) => Toml::from(text.as_str()),
        Value::Bool(value) => Toml::from(*value),
        Value::Number(value) if value.is_i64() => Toml::from(value.as_i64().unwrap()),
        Value::Number(value) => Toml::from(
            value
                .as_f64()
                .ok_or_else(|| problem("Invalid TOML number"))?,
        ),
        Value::Array(values) => {
            Toml::Array(values.iter().map(to_toml).collect::<io::Result<Array>>()?)
        }
        Value::Object(values) => Toml::InlineTable(
            values
                .iter()
                .map(|(key, value)| Ok((key.clone(), to_toml(value)?)))
                .collect::<io::Result<InlineTable>>()?,
        ),
        Value::Null => return Err(problem("Null is not a provider configuration value")),
    })
}
