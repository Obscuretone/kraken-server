use super::*;
use sha2::{Digest, Sha256};
use std::ffi::{OsStr, OsString};

const CALL_TIMEOUT: Duration = Duration::from_secs(6);
const UNAVAILABLE: &str = "Codex could not confirm the local plugin catalogue. Check that this Codex CLI supports plugin management.";
const STALE: &str = "The marketplace or plugin changed. Reopen Codex Plugins to review it.";
const UNVERIFIED: &str =
    "Codex did not confirm the change. Reopen Codex Plugins to check the current state.";

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PluginRegistration {
    pub name: String,
    pub revision: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PluginSelection {
    pub id: String,
    pub revision: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum PluginCommand {
    Catalogue,
    Register(PluginRegistration),
    Install(PluginSelection),
    Remove(PluginSelection),
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct LocalPlugin {
    pub selection: PluginSelection,
    pub marketplace: PathBuf,
    pub source: PathBuf,
    pub version: Option<String>,
    pub installed: bool,
    pub can_install: bool,
    #[serde(default)]
    pub enabled: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PluginCatalogue {
    pub plugins: Vec<LocalPlugin>,
    pub workspace_marketplace: Option<PluginRegistration>,
    pub workspace_notice: Option<String>,
    pub changed: bool,
}

pub type PluginResult = Result<PluginCatalogue, String>;
pub type PluginReply = Sender<PluginResult>;

#[derive(Clone)]
pub(super) struct PluginRequest {
    pub(super) workspace: PathBuf,
    pub(super) command: PluginCommand,
    pub(super) reply: Option<PluginReply>,
    pub(super) generation: u64,
}

struct LocalMarket {
    name: String,
    root: Option<PathBuf>,
}

struct PluginCli<'a> {
    binary: &'a Path,
    workspace: &'a Path,
    cancelled: &'a AtomicBool,
}

impl PluginCli<'_> {
    fn call(&self, args: impl IntoIterator<Item = impl AsRef<OsStr>>) -> Result<String, String> {
        if self.cancelled.load(Ordering::Relaxed)
            || !native_workspace_matches(self.workspace, self.workspace)
        {
            return Err(UNAVAILABLE.into());
        }
        let mut command = crate::providers::codex_command(self.binary);
        command
            .current_dir(self.workspace)
            .args(["plugin", "--disable", "remote_plugin"])
            .args(args);
        cloud::capture_codex_command(&mut command, None, self.cancelled, CALL_TIMEOUT)
            .map_err(|_| UNAVAILABLE.into())
    }

    fn json(&self, args: &[&str]) -> Result<Value, String> {
        serde_json::from_str(&self.call(args)?).map_err(|_| UNAVAILABLE.into())
    }

    fn marketplaces(&self) -> Result<Vec<LocalMarket>, String> {
        let value = self.json(&["marketplace", "list", "--json"])?;
        value["marketplaces"]
            .as_array()
            .ok_or(UNAVAILABLE.to_owned())?
            .iter()
            .map(|row| {
                let name = row["name"]
                    .as_str()
                    .filter(|name| valid_name(name))
                    .ok_or(UNAVAILABLE.to_owned())?;
                let root =
                    local_path(&row["marketplaceSource"], "sourceType", "source").filter(|root| {
                        row["root"]
                            .as_str()
                            .is_some_and(|configured| Path::new(configured) == root)
                    });
                Ok(LocalMarket {
                    name: name.into(),
                    root,
                })
            })
            .collect()
    }

    fn catalogue(&self, marketplaces: &[LocalMarket], changed: bool) -> PluginResult {
        let value = self.json(&["list", "--available", "--json"])?;
        let installed = value["installed"]
            .as_array()
            .ok_or(UNAVAILABLE.to_owned())?;
        let available = value["available"]
            .as_array()
            .ok_or(UNAVAILABLE.to_owned())?;
        let mut plugins: Vec<_> = installed
            .iter()
            .chain(available)
            .filter_map(|row| {
                let id = row["pluginId"].as_str()?;
                let (name, market) = id.split_once('@')?;
                if !valid_name(name)
                    || !valid_name(market)
                    || row["marketplaceName"].as_str()? != market
                    || row["name"].as_str()? != name
                {
                    return None;
                }
                let registered = unique_market(marketplaces, market)?.root.as_ref()?;
                let marketplace = local_path(&row["marketplaceSource"], "sourceType", "source")?;
                if &marketplace != registered {
                    return None;
                }
                let source = local_path(&row["source"], "source", "path")?;
                Some(LocalPlugin {
                    selection: PluginSelection {
                        id: id.to_owned(),
                        revision: digest(row.to_string().as_bytes()),
                    },
                    marketplace,
                    source,
                    version: row["version"]
                        .as_str()
                        .filter(|version| !version.chars().any(char::is_control))
                        .map(|version| version.chars().take(80).collect()),
                    installed: row["installed"].as_bool()?,
                    can_install: row["installPolicy"].as_str() == Some("AVAILABLE"),
                    enabled: row["enabled"].as_bool()?,
                })
            })
            .collect();
        plugins.sort_by(|a, b| a.selection.id.cmp(&b.selection.id));
        let (workspace_marketplace, workspace_notice) = match read_registration(self.workspace) {
            Ok(Some(candidate)) => {
                let existing: Vec<_> = marketplaces
                    .iter()
                    .filter(|market| {
                        market.name == candidate.name
                            || market.root.as_deref() == Some(self.workspace)
                    })
                    .collect();
                match existing.as_slice() {
                    [] => (Some(candidate), None),
                    [market]
                        if market.name == candidate.name
                            && market.root.as_deref() == Some(self.workspace) =>
                    {
                        (None, None)
                    }
                    _ => (
                        None,
                        Some(
                            "A marketplace name or source is already registered for this profile."
                                .into(),
                        ),
                    ),
                }
            }
            Ok(None) => (None, None),
            Err(error) => (None, Some(error)),
        };
        Ok(PluginCatalogue {
            plugins,
            workspace_marketplace,
            workspace_notice,
            changed,
        })
    }

    fn execute(&self, command: PluginCommand) -> PluginResult {
        let marketplaces = self.marketplaces()?;
        match command {
            PluginCommand::Catalogue => self.catalogue(&marketplaces, false),
            PluginCommand::Register(registration) => {
                if read_registration(self.workspace)?.as_ref() != Some(&registration)
                    || marketplaces.iter().any(|market| {
                        market.name == registration.name
                            || market.root.as_deref() == Some(self.workspace)
                    })
                {
                    return Err(STALE.into());
                }
                self.call([
                    OsString::from("marketplace"),
                    OsString::from("add"),
                    OsString::from("--"),
                    self.workspace.as_os_str().to_owned(),
                ])
                .map_err(|_| UNVERIFIED.to_owned())?;
                let after = self.marketplaces().map_err(|_| UNVERIFIED.to_owned())?;
                if unique_market(&after, &registration.name)
                    .and_then(|market| market.root.as_deref())
                    != Some(self.workspace)
                {
                    return Err(UNVERIFIED.into());
                }
                self.catalogue(&after, true).map_err(|_| UNVERIFIED.into())
            }
            PluginCommand::Install(ref selection) | PluginCommand::Remove(ref selection) => {
                let install = matches!(command, PluginCommand::Install(_));
                let catalogue = self.catalogue(&marketplaces, false)?;
                let chosen = unique_plugin(&catalogue, &selection.id).ok_or(STALE.to_owned())?;
                if &chosen.selection != selection
                    || chosen.installed == install
                    || install && !chosen.can_install
                {
                    return Err(STALE.into());
                }
                let verb = if install { "add" } else { "remove" };
                let response = self
                    .json(&[verb, "--json", "--", &selection.id])
                    .map_err(|_| UNVERIFIED.to_owned())?;
                if response["pluginId"].as_str() != Some(&selection.id) {
                    return Err(UNVERIFIED.into());
                }
                let after = self.marketplaces().map_err(|_| UNVERIFIED.to_owned())?;
                let refreshed = self
                    .catalogue(&after, true)
                    .map_err(|_| UNVERIFIED.to_owned())?;
                let expected = unique_plugin(&refreshed, &selection.id).is_some_and(|plugin| {
                    plugin.installed == install
                        && plugin.marketplace == chosen.marketplace
                        && plugin.source == chosen.source
                });
                if !expected {
                    return Err(UNVERIFIED.into());
                }
                Ok(refreshed)
            }
        }
    }
}

fn valid_name(name: &str) -> bool {
    (1..=128).contains(&name.len())
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
}

fn local_path(value: &Value, kind: &str, path: &str) -> Option<PathBuf> {
    let text = value[path].as_str()?;
    let path = Path::new(text);
    (value[kind].as_str()? == "local" && path.is_absolute() && !text.chars().any(char::is_control))
        .then(|| path.to_owned())
}

fn unique_market<'a>(marketplaces: &'a [LocalMarket], name: &str) -> Option<&'a LocalMarket> {
    let mut rows = marketplaces.iter().filter(|row| row.name == name);
    let first = rows.next()?;
    rows.next().is_none().then_some(first)
}

pub(super) fn unique_plugin<'a>(catalogue: &'a PluginCatalogue, id: &str) -> Option<&'a LocalPlugin> {
    let mut rows = catalogue
        .plugins
        .iter()
        .filter(|row| row.selection.id == id);
    let first = rows.next()?;
    rows.next().is_none().then_some(first)
}

pub(super) fn local_plugin_catalogue(binary: &Path, workspace: &Path, cancelled: &AtomicBool) -> PluginResult {
    PluginCli { binary, workspace, cancelled }.execute(PluginCommand::Catalogue)
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn read_registration(workspace: &Path) -> Result<Option<PluginRegistration>, String> {
    let file = (|| {
        let root = workspace_file::open_workspace_directory(workspace)?;
        let agents = workspace_file::open_entry(&root, OsStr::new(".agents"), libc::O_DIRECTORY)?;
        let plugins =
            workspace_file::open_entry(&agents, OsStr::new("plugins"), libc::O_DIRECTORY)?;
        workspace_file::open_entry(&plugins, OsStr::new("marketplace.json"), libc::O_NONBLOCK)
    })();
    let file = match file {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => {
            return Err("Kraken could not safely read the workspace marketplace manifest.".into());
        }
    };
    const MANIFEST_LIMIT: u64 = 512 * 1024;
    let invalid =
        "The workspace marketplace manifest must be a regular JSON file with a valid name.";
    let metadata = file.metadata().map_err(|_| invalid.to_owned())?;
    if !metadata.is_file() || metadata.len() > MANIFEST_LIMIT {
        return Err(invalid.into());
    }
    let mut bytes = Vec::new();
    file.take(MANIFEST_LIMIT + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| invalid.to_owned())?;
    if bytes.len() as u64 > MANIFEST_LIMIT {
        return Err(invalid.into());
    }
    let value: Value = serde_json::from_slice(&bytes).map_err(|_| invalid.to_owned())?;
    let name = value["name"]
        .as_str()
        .filter(|name| valid_name(name))
        .ok_or(invalid.to_owned())?;
    Ok(Some(PluginRegistration {
        name: name.into(),
        revision: digest(&bytes),
    }))
}

impl Session<'_> {
    pub(super) fn cancel_plugins(&self) {
        if let Some(job) = &self.plugins {
            job.0.store(true, Ordering::Relaxed);
        }
    }

    pub(super) fn plugin_registration_failed(&self, request: PluginRequest) -> io::Result<()> {
        self.finish_plugins(
            request,
            Err("Codex could not confirm trust for this workspace.".into()),
        )
    }

    pub(super) fn plugins(&mut self, request: PluginRequest) -> io::Result<()> {
        if !native_workspace_matches(&request.workspace, &request.workspace)
            || request.reply.is_some() && request.workspace != self.workspace
        {
            return self.finish_plugins(request, Err("Choose a project in this workspace.".into()));
        }
        if matches!(request.command, PluginCommand::Register(_)) {
            let params = json!({"cwd":request.workspace,"includeLayers":true});
            return self.request(Pending::PluginRegister(request), "config/read", params);
        }
        self.run_plugins(request)
    }

    pub(super) fn authorize_plugin_registration(
        &mut self,
        request: PluginRequest,
        value: &Value,
    ) -> io::Result<()> {
        if request.generation != self.account_generation
            || !engine_project_codex::trusted_project_layer(value, &request.workspace)
        {
            return self.finish_plugins(
                request,
                Err(
                    "Codex must trust this workspace before Kraken can register its marketplace."
                        .into(),
                ),
            );
        }
        self.run_plugins(request)
    }

    fn run_plugins(&mut self, request: PluginRequest) -> io::Result<()> {
        if self.plugins.is_some() {
            return self.finish_plugins(
                request,
                Err("A Codex plugin command is already running.".into()),
            );
        }
        let cancelled = Arc::new(AtomicBool::new(false));
        let binary = self.binary.to_owned();
        let inbox = self.inbox.clone();
        let work = request.clone();
        let cancellation = Arc::clone(&cancelled);
        if thread::Builder::new()
            .name("kraken-codex-plugins".into())
            .spawn(move || {
                let result = PluginCli {
                    binary: &binary,
                    workspace: &work.workspace,
                    cancelled: &cancellation,
                }
                .execute(work.command.clone());
                let _ = inbox.send(Input::Plugins {
                    request: work,
                    result,
                });
            })
            .is_err()
        {
            return self.finish_plugins(request, Err(UNAVAILABLE.into()));
        }
        self.plugins = Some(ProviderCommandJob(cancelled));
        Ok(())
    }

    pub(super) fn finish_plugins(
        &self,
        request: PluginRequest,
        result: PluginResult,
    ) -> io::Result<()> {
        let result = if request.generation == self.account_generation {
            result
        } else {
            Err(UNVERIFIED.into())
        };
        if let Some(reply) = request.reply {
            let _ = reply.send(result);
            return Ok(());
        }
        self.event(Event::Plugins {
            workspace: request.workspace,
            result,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_registration_revisions_detect_edits_and_reject_symlinks() {
        let workspace = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(claude_store::new_session_id().unwrap());
        let folder = workspace.join(".agents/plugins");
        std::fs::create_dir_all(&folder).unwrap();
        let manifest = folder.join("marketplace.json");
        assert_eq!(read_registration(&workspace).unwrap(), None);
        std::fs::write(&manifest, r#"{"name":"test-market","plugins":[]}"#).unwrap();
        let original = read_registration(&workspace).unwrap().unwrap();
        assert_eq!(original.name, "test-market");
        std::fs::write(&manifest, r#"{"name": "test-market", "plugins": []}"#).unwrap();
        assert_ne!(read_registration(&workspace).unwrap().unwrap(), original);
        let copy = workspace.join("manifest.json");
        std::fs::rename(&manifest, &copy).unwrap();
        std::os::unix::fs::symlink(copy, manifest).unwrap();
        assert!(read_registration(&workspace).is_err());
        std::fs::remove_dir_all(workspace).unwrap();
    }
}
