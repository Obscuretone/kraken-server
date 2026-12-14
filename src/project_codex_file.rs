use std::collections::BTreeMap;
use std::ffi::{CString, OsStr};
use std::fs::{File, Permissions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;

use sha2::{Digest, Sha256};
use toml_edit::{Array, DocumentMut, Item, Table, TableLike, Value};

use super::{ProjectCodexEdit, ProjectCodexValues, ProjectMcpChange, ProjectMcpSetup, ProjectMcpTransport, ProjectPluginChange, WebSearchMode};
use crate::workspace_file::{open_entry, open_workspace_directory};

const CONFIG_LIMIT: u64 = 1024 * 1024;
const READ_ERROR: &str = "Could not read the workspace’s .codex/config.toml.";
const SAVE_ERROR: &str = "Could not save the workspace’s .codex/config.toml.";
const CONFLICT: &str = "The workspace configuration changed. Reopen the editor before saving.";

struct Source {
    text: String,
    mode: Option<u32>,
    owner: Option<u32>,
}

impl Source {
    fn revision(&self) -> String {
        let mut hash = Sha256::new();
        hash.update([u8::from(self.mode.is_some())]);
        hash.update(self.mode.unwrap_or_default().to_be_bytes());
        hash.update(self.owner.unwrap_or_default().to_be_bytes());
        hash.update(self.text.as_bytes());
        format!("{:x}", hash.finalize())
    }

    fn document(&self) -> Result<DocumentMut, &'static str> {
        self.text.parse().map_err(|_| "Fix the TOML syntax in .codex/config.toml before editing it.")
    }
}

pub(super) fn read(workspace: &Path) -> Result<(String, ProjectCodexValues, BTreeMap<String, bool>, BTreeMap<String, bool>), &'static str> {
    let root = open_workspace_directory(workspace).map_err(|_| READ_ERROR)?;
    let source = source(config_dir(&root).map_err(|_| READ_ERROR)?.as_ref()).map_err(|_| READ_ERROR)?;
    let document = source.document()?;
    Ok((source.revision(), values(&document)?, enabled_overrides(&document, "mcp_servers"), enabled_overrides(&document, "plugins")))
}

pub(super) fn save(
    workspace: &Path,
    edit: &ProjectCodexEdit,
    allowed_web: &[WebSearchMode],
) -> Result<String, &'static str> {
    let revision = &edit.revision;
    let requested = &edit.values;
    let root = open_workspace_directory(workspace).map_err(|_| SAVE_ERROR)?;
    if unsafe { libc::flock(root.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err("Another editor is saving settings for this workspace. Try again.");
    }
    let mut directory = config_dir(&root).map_err(|_| SAVE_ERROR)?;
    let before = source(directory.as_ref()).map_err(|_| READ_ERROR)?;
    if before.revision() != *revision {
        return Err(CONFLICT);
    }
    if before.owner.is_some_and(|uid| uid != unsafe { libc::geteuid() })
        || before.mode.is_some_and(|mode| mode & 0o200 == 0)
    {
        return Err("The workspace configuration is read-only for this owner.");
    }
    let mut document = before.document()?;
    let current = values(&document)?;
    let change_mcp = edit.mcp.as_ref().filter(|change| enabled_overrides(&document, "mcp_servers").get(&change.server) != Some(&change.enabled));
    let plugin_changed = edit.plugin.as_ref().map(|change| set_plugin_enabled(&mut document, change)).transpose()?.unwrap_or(false);
    if current == *requested && change_mcp.is_none() && edit.mcp_setup.is_none() && !plugin_changed {
        return Ok(revision.clone());
    }
    if requested.web_search != current.web_search
        && requested.web_search.is_some_and(|mode| !allowed_web.contains(&mode))
    {
        return Err("Managed policy blocks that Web search mode.");
    }
    if let Some(change) = change_mcp {
        set_mcp_enabled(&mut document, change)?;
    }
    if let Some(setup) = &edit.mcp_setup {
        add_mcp_server(&mut document, setup)?;
    }
    if directory.is_none() {
        if unsafe { libc::mkdirat(root.as_raw_fd(), c".codex".as_ptr(), 0o700) } != 0 {
            return Err(SAVE_ERROR);
        }
        directory = config_dir(&root).map_err(|_| SAVE_ERROR)?;
    }
    let directory = directory.ok_or(SAVE_ERROR)?;
    set(&mut document, "model", requested.model.as_deref().map(Value::from));
    set(&mut document, "web_search", requested.web_search.map(|mode| Value::from(mode.name())));
    set(&mut document, "model_auto_compact_token_limit", requested.compaction_tokens.map(Value::from));
    let text = document.to_string();
    if text.len() as u64 > CONFIG_LIMIT {
        return Err(SAVE_ERROR);
    }
    let unique = crate::claude_store::new_session_id().map_err(|_| SAVE_ERROR)?;
    let temporary = CString::new(format!(".kraken-{unique}.tmp")).map_err(|_| SAVE_ERROR)?;
    let fd = unsafe { libc::openat(directory.as_raw_fd(), temporary.as_ptr(),
        libc::O_WRONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_EXCL | libc::O_CREAT, 0o600) };
    if fd < 0 {
        return Err(SAVE_ERROR);
    }
    let mut file = unsafe { File::from_raw_fd(fd) };
    let result = (|| {
        file.write_all(text.as_bytes()).map_err(|_| SAVE_ERROR)?;
        if let Some(mode) = before.mode {
            file.set_permissions(Permissions::from_mode(mode & 0o777)).map_err(|_| SAVE_ERROR)?;
        }
        file.sync_all().map_err(|_| SAVE_ERROR)?;
        let meta = file.metadata().map_err(|_| SAVE_ERROR)?;
        let current_directory = config_dir(&root).map_err(|_| SAVE_ERROR)?.ok_or(CONFLICT)?;
        let metadata = |folder: &File| folder.metadata().map(|meta| (meta.dev(), meta.ino()));
        if metadata(&directory).map_err(|_| SAVE_ERROR)? != metadata(&current_directory).map_err(|_| SAVE_ERROR)?
            || source(Some(&current_directory)).map_err(|_| SAVE_ERROR)?.revision() != *revision
        {
            return Err(CONFLICT);
        }
        let folder = directory.as_raw_fd();
        if unsafe { libc::renameat(folder, temporary.as_ptr(), folder, c"config.toml".as_ptr()) } != 0 {
            return Err(SAVE_ERROR);
        }
        Ok(Source { text, mode: Some(meta.mode()), owner: Some(meta.uid()) }.revision())
    })();
    if result.is_err() {
        unsafe { libc::unlinkat(directory.as_raw_fd(), temporary.as_ptr(), 0) };
    }
    result
}

fn config_dir(root: &File) -> io::Result<Option<File>> {
    optional(open_entry(root, OsStr::new(".codex"), libc::O_DIRECTORY))
}

fn source(directory: Option<&File>) -> io::Result<Source> {
    let mut text = String::new();
    let file = directory.map(|dir| optional(open_entry(dir, OsStr::new("config.toml"), libc::O_NONBLOCK)))
        .transpose()?.flatten();
    let Some(file) = file else { return Ok(Source { text, mode: None, owner: None }); };
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() > CONFIG_LIMIT {
        return Err(io::Error::other("Invalid project config file"));
    }
    file.take(CONFIG_LIMIT + 1).read_to_string(&mut text)?;
    if text.len() as u64 > CONFIG_LIMIT {
        return Err(io::Error::other("Project config file is too large"));
    }
    Ok(Source { text, mode: Some(meta.mode()), owner: Some(meta.uid()) })
}

fn optional(result: io::Result<File>) -> io::Result<Option<File>> {
    match result {
        Ok(file) => Ok(Some(file)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn values(doc: &DocumentMut) -> Result<ProjectCodexValues, &'static str> {
    let model = doc.get("model").map(|item| item.as_str().map(str::to_owned)).map_or(Ok(None), |value| {
        value.map(Some).ok_or("The workspace model setting is not a string.")
    })?;
    let web_search = doc.get("web_search").map(|item| item.as_str().and_then(WebSearchMode::parse))
        .map_or(Ok(None), |value| value.map(Some).ok_or("The workspace Web search mode is unsupported."))?;
    let compaction_tokens = doc.get("model_auto_compact_token_limit").map(|item| item.as_integer())
        .map_or(Ok(None), |value| value.map(Some).ok_or("The workspace compaction token limit is not a whole number."))?;
    Ok(ProjectCodexValues { model, web_search, compaction_tokens })
}

fn enabled_overrides(doc: &DocumentMut, table: &str) -> BTreeMap<String, bool> {
    doc.get(table).and_then(Item::as_table_like).into_iter()
        .flat_map(TableLike::iter).filter_map(|(name, server)| {
            let enabled = server.as_table_like()?.get("enabled")?.as_bool()?;
            Some((name.to_owned(), enabled))
        }).collect()
}

fn set_plugin_enabled(doc: &mut DocumentMut, change: &ProjectPluginChange) -> Result<bool, &'static str> {
    const INVALID: &str = "The workspace plugin settings must be valid TOML tables with a Boolean enabled value.";
    let id = &change.selection.id;
    let requested = change.mode.enabled();
    let table = if requested.is_some() {
        let plugins = doc.entry("plugins").or_insert_with(|| {
            let mut table = Table::new();
            table.set_implicit(true);
            Item::Table(table)
        }).as_table_like_mut().ok_or(INVALID)?;
        plugins.entry(id).or_insert_with(|| Item::Table(Table::new()))
    } else {
        let Some(plugins) = doc.get_mut("plugins") else { return Ok(false) };
        let Some(table) = plugins.as_table_like_mut().ok_or(INVALID)?.get_mut(id) else { return Ok(false) };
        table
    }.as_table_like_mut().ok_or(INVALID)?;
    let existing = table.get("enabled").map(|value| value.as_bool().ok_or(INVALID)).transpose()?;
    if existing == requested {
        return Ok(false);
    }
    if let Some(enabled) = requested {
        if let Some(old) = table.get_mut("enabled").and_then(Item::as_value_mut) {
            let mut value = Value::from(enabled);
            *value.decor_mut() = old.decor().clone();
            *old = value;
        } else {
            table.insert("enabled", toml_edit::value(enabled));
        }
    } else if let Some((key, item)) = table.get_key_value("enabled") {
        let comments = setting_comments(key, item);
        table.remove("enabled");
        append_comments(doc, comments);
    }
    Ok(true)
}

fn mcp_tables(doc: &mut DocumentMut) -> Result<&mut dyn TableLike, &'static str> {
    doc.entry("mcp_servers").or_insert_with(|| {
        let mut table = Table::new();
        table.set_implicit(true);
        Item::Table(table)
    }).as_table_like_mut().ok_or("The workspace MCP settings are not a table.")
}

fn set_mcp_enabled(doc: &mut DocumentMut, change: &ProjectMcpChange) -> Result<(), &'static str> {
    let server = mcp_tables(doc)?.entry(&change.server).or_insert_with(|| Item::Table(Table::new()))
        .as_table_like_mut().ok_or("The workspace MCP server settings are not a table.")?;
    let mut enabled = Value::from(change.enabled);
    if let Some(old) = server.get("enabled").and_then(Item::as_value) {
        *enabled.decor_mut() = old.decor().clone();
    }
    server.insert("enabled", Item::Value(enabled));
    Ok(())
}

fn add_mcp_server(doc: &mut DocumentMut, setup: &ProjectMcpSetup) -> Result<(), &'static str> {
    let tables = mcp_tables(doc)?;
    if tables.contains_key(&setup.name) {
        return Err("An MCP server with that name is already configured. Choose a different name.");
    }
    let mut server = Table::new();
    server.insert("enabled", toml_edit::value(true));
    match &setup.transport {
        ProjectMcpTransport::Http { url, bearer_token_env_var } => {
            server.insert("url", toml_edit::value(url.as_str()));
            if let Some(name) = bearer_token_env_var {
                server.insert("bearer_token_env_var", toml_edit::value(name.as_str()));
            }
        }
        ProjectMcpTransport::Stdio { command, args } => {
            server.insert("command", toml_edit::value(command.as_str()));
            if !args.is_empty() {
                let values: Array = args.iter().map(|arg| Value::from(arg.as_str())).collect();
                server.insert("args", Item::Value(Value::Array(values)));
            }
        }
    }
    tables.insert(&setup.name, Item::Table(server));
    Ok(())
}

fn set(document: &mut DocumentMut, key: &str, value: Option<Value>) {
    if let Some(mut value) = value {
        if let Some(existing) = document.get_mut(key).and_then(|item| item.as_value_mut()) {
            if existing.as_str().is_some_and(|old| value.as_str() == Some(old))
                || existing.as_integer().is_some_and(|old| value.as_integer() == Some(old))
            {
                return;
            }
            *value.decor_mut() = existing.decor().clone();
            *existing = value;
        } else {
            document.insert(key, toml_edit::Item::Value(value));
        }
    } else if let Some((key, item)) = document.remove_entry(key) {
        append_comments(document, setting_comments(&key, &item));
    }
}

fn setting_comments(key: &toml_edit::Key, item: &Item) -> Vec<String> {
    let prefix = key.leaf_decor().prefix();
    let suffix = item.as_value().and_then(|value| value.decor().suffix());
    [prefix, suffix].into_iter().flatten().filter_map(toml_edit::RawString::as_str)
        .flat_map(str::lines).map(str::trim_start).filter(|line| line.starts_with('#'))
        .map(str::to_owned).collect()
}

fn append_comments(document: &mut DocumentMut, lines: Vec<String>) {
    let mut comments = document.trailing().as_str().unwrap_or_default().to_owned();
    for line in lines {
        if !comments.ends_with('\n') {
            comments.push('\n');
        }
        comments.push_str(&line);
        comments.push('\n');
    }
    document.set_trailing(comments);
}

#[cfg(test)]
mod plugin_tests {
    use super::*;
    use crate::engine::{PluginSelection, ProjectPluginMode};

    const PLUGIN: &str = "fixture@local";

    fn change(mode: ProjectPluginMode) -> ProjectPluginChange {
        ProjectPluginChange {
            selection: PluginSelection { id: PLUGIN.into(), revision: "fixture".into() },
            mode,
        }
    }

    #[test]
    fn plugin_reset_preserves_other_plugin_settings_and_comments() {
        let config = r#"# Workspace settings
web_search = "disabled"
[plugins."fixture@local"]
# Workspace activation
enabled = true # Keep this activation note
[plugins."fixture@local".mcp_servers.notes]
enabled = false # Keep this server setting
[plugins."other@local"]
enabled = true
"#;
        let mut doc: DocumentMut = config.parse().unwrap();
        assert!(set_plugin_enabled(&mut doc, &change(ProjectPluginMode::Disabled)).unwrap());
        assert!(doc.to_string().contains("enabled = false # Keep this activation note"));
        assert!(set_plugin_enabled(&mut doc, &change(ProjectPluginMode::Inherit)).unwrap());
        assert!(!set_plugin_enabled(&mut doc, &change(ProjectPluginMode::Inherit)).unwrap());
        assert_eq!(enabled_overrides(&doc, "plugins"), BTreeMap::from([("other@local".into(), true)]));
        let text = doc.to_string();
        for retained in ["# Workspace settings", "# Workspace activation", "# Keep this activation note",
            "enabled = false # Keep this server setting", "[plugins.\"other@local\"]\nenabled = true"] {
            assert!(text.contains(retained), "{retained} missing from {text}");
        }
    }

    #[test]
    fn plugin_activation_supports_inline_tables_and_rejects_malformed_values() {
        let mut inline: DocumentMut = r#"plugins = { "fixture@local" = { mcp_servers = {} } }"#.parse().unwrap();
        assert!(set_plugin_enabled(&mut inline, &change(ProjectPluginMode::Enabled)).unwrap());
        assert_eq!(enabled_overrides(&inline, "plugins").get(PLUGIN), Some(&true));
        assert!(set_plugin_enabled(&mut inline, &change(ProjectPluginMode::Inherit)).unwrap());
        assert!(inline.to_string().contains("mcp_servers = {}"));
        let malformed = r#"plugins = { "fixture@local" = { enabled = "wrong" } }"#;
        let mut doc: DocumentMut = malformed.parse().unwrap();
        let original = doc.to_string();
        assert!(set_plugin_enabled(&mut doc, &change(ProjectPluginMode::Disabled)).is_err());
        assert_eq!(doc.to_string(), original);
    }
}
