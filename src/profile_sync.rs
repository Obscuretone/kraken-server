//! Share provider setup through the owner's authenticated connection.
use crate::desktop_bridge::{Operation, Reply, Request};
use crate::workspace_file::{open_entry, open_workspace_directory};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::CString;
use std::fs::{self, File};
use std::io::{self, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

#[path = "profile_sync_mcp.rs"]
mod mcp;

pub(crate) const LIMIT: u64 = 24 * 1024 * 1024;
const FILE_LIMIT: u64 = 4 * 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Bundle {
    version: u8,
    origin: String,
    home: PathBuf,
    project: Option<PathBuf>,
    definitions: Vec<mcp::Definition>,
    relay: Option<String>,
    files: Vec<Asset>,
    omissions: Vec<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Area {
    Codex,
    Agents,
    Claude,
    Project,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Asset {
    area: Area,
    path: PathBuf,
    data: String,
    executable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    plugin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    previous: Option<(String, String)>,
}

impl Asset {
    fn editable_skill(&self) -> bool {
        self.plugin.is_none() && editable_skill_path(self.area, &self.path)
    }
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub struct Report {
    pub connections: Vec<String>,
    pub skills: Vec<String>,
    pub attention: Vec<String>,
}

impl Report {
    pub fn summary(&self) -> String {
        let pending = self.attention.len();
        let detail = if pending == 0 {
            String::new()
        } else {
            format!(" · {pending} need attention")
        };
        format!(
            "Shared configuration · {} connection definitions · {} skills{detail}",
            self.connections.len(),
            self.skills.len()
        )
    }
}

struct Paths {
    home: PathBuf,
    codex: PathBuf,
    claude: PathBuf,
    shared: PathBuf,
}

impl Paths {
    fn current() -> io::Result<Self> {
        let home = std::env::home_dir()
            .ok_or_else(|| problem("Home directory unavailable"))?
            .canonicalize()?;
        let codex = std::env::var_os("CODEX_HOME")
            .filter(|p| !p.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".codex"));
        let claude = std::env::var_os("CLAUDE_CONFIG_DIR")
            .filter(|p| !p.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".claude"));
        let config = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|p| Path::new(p).is_absolute())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".config"));
        Ok(Self {
            home,
            codex,
            claude,
            shared: config.join("kraken/shared"),
        })
    }

    fn root<'a>(&'a self, area: Area, workspace: Option<&'a Path>) -> Option<PathBuf> {
        match area {
            Area::Codex => Some(self.codex.clone()),
            Area::Agents => Some(self.home.join(".agents")),
            Area::Claude => Some(self.claude.clone()),
            Area::Project => workspace.map(Path::to_owned),
        }
    }
}

#[derive(Default, Deserialize, Serialize)]
struct Ledger(BTreeMap<String, (String, String)>);

impl Ledger {
    fn owned(&self, key: &str, origin: &str, value: &str) -> bool {
        self.0
            .get(key)
            .is_some_and(|(source, hash)| source == origin && hash == value)
    }

    fn mark(&mut self, key: String, origin: &str, value: String) {
        self.0.insert(key, (origin.to_owned(), value));
    }
}

pub fn collect(project: Option<&Path>) -> io::Result<Bundle> {
    collect_from(&Paths::current()?, project)
}

fn installation_origin(paths: &Paths, shared: &File) -> io::Result<String> {
    let identity = paths.shared.join("origin");
    match read_optional(&identity, 128)? {
        Some(bytes) => String::from_utf8(bytes).map_err(io::Error::other),
        None => {
            let id = crate::claude_store::new_session_id()?;
            match atomic_write(shared, "origin", id.as_bytes(), false, false) {
                Ok(()) => Ok(id),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    String::from_utf8(read_optional(&identity, 128)?.ok_or(error)?)
                        .map_err(io::Error::other)
                }
                Err(error) => Err(error),
            }
        }
    }
}

fn collect_from(paths: &Paths, project: Option<&Path>) -> io::Result<Bundle> {
    let shared = private_root(&paths.shared)?;
    let origin = installation_origin(paths, &shared)?;
    let ledger = load_ledger(&paths.shared)?;
    let mut bundle = Bundle {
        version: 1,
        origin,
        home: paths.home.clone(),
        project: project.map(Path::to_owned),
        definitions: Vec::new(),
        relay: None,
        files: Vec::new(),
        omissions: Vec::new(),
    };
    mcp::collect(paths, project, &ledger, &mut bundle)?;
    for area in [Area::Codex, Area::Agents, Area::Claude, Area::Project] {
        let Some(root) = paths.root(area, project) else {
            continue;
        };
        let instructions: &[&str] = match area {
            Area::Codex => &["AGENTS.md", "AGENTS.override.md"],
            Area::Claude => &["CLAUDE.md"],
            Area::Project => &[
                "AGENTS.md",
                "AGENTS.override.md",
                "CLAUDE.md",
                ".claude/CLAUDE.md",
            ],
            Area::Agents => &[],
        };
        for name in instructions {
            collect_file(&root, area, Path::new(name), &ledger, &mut bundle)?;
        }
        for skill_root in skill_roots(area) {
            collect_skills(&root, area, Path::new(skill_root), &ledger, &mut bundle)?;
        }
    }
    collect_plugin_skills(paths, &ledger, &mut bundle)?;
    Ok(bundle)
}

fn collect_plugin_skills(paths: &Paths, ledger: &Ledger, bundle: &mut Bundle) -> io::Result<()> {
    for (identity, directory) in local_plugin_skills(paths)? {
        for entry in fs::read_dir(&directory)? {
            let entry = entry?;
            let filename = entry.file_name();
            let Some(name) = filename.to_str().filter(|name| public_member(name)) else {
                continue;
            };
            if !entry.file_type()?.is_dir() || !entry.path().join("SKILL.md").is_file() {
                continue;
            }
            let start = bundle.files.len();
            if let Err(error) =
                collect_tree(&directory, Area::Codex, Path::new(name), ledger, bundle, 0)
            {
                bundle.files.truncate(start);
                bundle
                    .omissions
                    .push(format!("Plug-in skill {identity}/{name}: {error}"));
                continue;
            }
            let label = identity.replace('@', "-");
            let destination = Path::new("skills").join(format!("kraken-plugin-{label}-{name}"));
            for file in &mut bundle.files[start..] {
                file.path =
                    destination.join(file.path.strip_prefix(name).expect("collected skill path"));
                file.plugin = Some(identity.clone());
                file.previous = None;
            }
        }
    }
    Ok(())
}

fn local_plugin_skills(paths: &Paths) -> io::Result<BTreeMap<String, PathBuf>> {
    let config = read_optional(&paths.codex.join("config.toml"), FILE_LIMIT)?;
    let Some(config) = config else {
        return Ok(BTreeMap::new());
    };
    let config: toml_edit::DocumentMut = std::str::from_utf8(&config)
        .map_err(io::Error::other)?
        .parse()
        .map_err(io::Error::other)?;
    let cache = paths.codex.join("plugins/cache");
    let mut installed = BTreeMap::new();
    for (name, entry) in config
        .get("plugins")
        .and_then(toml_edit::Item::as_table_like)
        .into_iter()
        .flat_map(|table| table.iter())
    {
        if entry.get("enabled").and_then(toml_edit::Item::as_bool) != Some(true) {
            continue;
        }
        let Some((plugin, marketplace)) = name.split_once('@').filter(|(plugin, marketplace)| {
            [*plugin, *marketplace]
                .into_iter()
                .all(|name| !name.is_empty() && public_member(name))
        }) else {
            continue;
        };
        let path = cache.join(marketplace).join(plugin);
        let versions = match fs::read_dir(&path) {
            Ok(versions) => versions,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let latest = path
            .join("latest")
            .canonicalize()
            .ok()
            .filter(|version| version.parent() == path.canonicalize().ok().as_deref())
            .filter(|version| version.join("skills").is_dir());
        let latest = match latest {
            Some(latest) => Some(latest),
            None => versions
                .filter_map(Result::ok)
                .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
                .filter(|entry| entry.path().join("skills").is_dir())
                .max_by_key(|entry| {
                    entry
                        .metadata()
                        .and_then(|metadata| metadata.modified())
                        .ok()
                })
                .map(|entry| entry.path()),
        };
        if let Some(latest) = latest {
            installed.insert(name.to_owned(), latest.join("skills"));
        }
    }
    Ok(installed)
}

fn skill_roots(area: Area) -> &'static [&'static str] {
    match area {
        Area::Project => &[".agents/skills", ".claude/skills"],
        _ => &["skills"],
    }
}

fn editable_skill_path(area: Area, path: &Path) -> bool {
    skill_roots(area).iter().any(|root| {
        path.strip_prefix(root).is_ok_and(|relative| {
            relative.components().count() >= 2
                && (area != Area::Codex
                    || !relative.to_string_lossy().starts_with("kraken-plugin-"))
        })
    })
}

fn collect_skills(
    root: &Path,
    area: Area,
    relative: &Path,
    ledger: &Ledger,
    bundle: &mut Bundle,
) -> io::Result<()> {
    let directory = root.join(relative);
    let entries = match fs::read_dir(&directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if fs::symlink_metadata(&directory)?.file_type().is_symlink() {
        bundle.omissions.push(format!(
            "{} uses a symlink on the source",
            relative.display()
        ));
        return Ok(());
    }
    for entry in entries {
        let entry = entry?;
        let Some(name) = entry
            .file_name()
            .into_string()
            .ok()
            .filter(|name| public_member(name))
        else {
            continue;
        };
        let path = relative.join(&name);
        if area == Area::Codex && name.starts_with("kraken-plugin-") {
            continue;
        }
        let kind = entry.file_type()?;
        if kind.is_symlink() {
            bundle
                .omissions
                .push(format!("Skill {name} uses a symlink on the source"));
        } else if kind.is_dir() {
            // Claude's account-managed collection has group directories above each skill.
            if name == "synced" && area == Area::Claude {
                for group in fs::read_dir(entry.path())? {
                    let group = group?;
                    if group.file_type()?.is_dir()
                        && group.file_name().to_str().is_some_and(public_member)
                    {
                        collect_skills(root, area, &path.join(group.file_name()), ledger, bundle)?;
                    }
                }
            } else if entry.path().join("SKILL.md").is_file() {
                if let Err(error) = collect_tree(root, area, &path, ledger, bundle, 0) {
                    bundle.omissions.push(format!("Skill {name}: {error}"));
                }
            }
        }
    }
    Ok(())
}

fn collect_tree(
    root: &Path,
    area: Area,
    tree: &Path,
    ledger: &Ledger,
    bundle: &mut Bundle,
    depth: u8,
) -> io::Result<()> {
    if depth >= 12 {
        return Err(problem("skill resources are nested too deeply"));
    }
    let mut entries = fs::read_dir(root.join(tree))?.collect::<io::Result<Vec<_>>>()?;
    // Install the entry point after its resources are present.
    entries.sort_by_key(|entry| (entry.file_name() == "SKILL.md", entry.file_name()));
    for entry in entries {
        let Some(name) = entry
            .file_name()
            .into_string()
            .ok()
            .filter(|name| public_member(name))
        else {
            continue;
        };
        let path = tree.join(name);
        let kind = entry.file_type()?;
        if kind.is_dir() {
            collect_tree(root, area, &path, ledger, bundle, depth + 1)?;
        } else if kind.is_file() {
            collect_file(root, area, &path, ledger, bundle)?;
        } else {
            bundle.omissions.push(format!(
                "{} is not a regular skill resource",
                path.display()
            ));
        }
    }
    Ok(())
}

fn collect_file(
    root: &Path,
    area: Area,
    path: &Path,
    ledger: &Ledger,
    bundle: &mut Bundle,
) -> io::Result<()> {
    let absolute = root.join(path);
    if let Some(data) = read_optional(&absolute, FILE_LIMIT)? {
        let key = absolute.to_string_lossy();
        let hash = digest(&data);
        let previous = ledger.0.get(key.as_ref());
        if previous.is_some_and(|(_, imported)| imported == &hash) {
            return Ok(());
        }
        if bundle.files.len() >= 2000 {
            return Err(problem("Too many shared files"));
        }
        let executable = fs::symlink_metadata(&absolute)?.permissions().mode() & 0o111 != 0;
        bundle.files.push(Asset {
            area,
            path: path.to_owned(),
            data: STANDARD.encode(data),
            executable,
            plugin: None,
            previous: previous
                .filter(|_| editable_skill_path(area, path))
                .cloned(),
        });
    }
    Ok(())
}

pub fn install(input: impl Read, workspace: &Path) -> io::Result<Report> {
    let mut bytes = Vec::new();
    input.take(LIMIT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > LIMIT {
        return Err(problem("Shared configuration exceeds its size limit"));
    }
    let bundle: Bundle = serde_json::from_slice(&bytes)?;
    install_bundle(&Paths::current()?, &bundle, workspace)
}

pub fn export(project: Option<&Path>, output: impl Write) -> io::Result<()> {
    let bundle = collect(project)?;
    let bytes = serde_json::to_vec(&bundle)?;
    if bytes.len() as u64 > LIMIT {
        return Err(problem("Shared configuration exceeds its size limit"));
    }
    let mut output = output;
    output.write_all(&bytes)
}

fn install_bundle(paths: &Paths, bundle: &Bundle, workspace: &Path) -> io::Result<Report> {
    if bundle.version != 1
        || !crate::claude_store::is_uuid(&bundle.origin)
        || !bundle.home.is_absolute()
        || bundle.project.as_ref().is_some_and(|p| !p.is_absolute())
        || bundle.files.len() > 2000
        || bundle.definitions.len() > 256
    {
        return Err(problem("Invalid shared configuration"));
    }
    let workspace = workspace.canonicalize()?;
    let shared = private_root(&paths.shared)?;
    if unsafe { libc::flock(shared.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let origin = installation_origin(paths, &shared)?;
    let mut ledger = load_ledger(&paths.shared)?;
    let mut report = Report {
        attention: bundle.omissions.clone(),
        ..Report::default()
    };
    // Validate the complete set of paths and file sizes before applying any of them.
    for asset in &bundle.files {
        validate_asset(asset)?;
    }
    mcp::install(paths, bundle, &workspace, &mut ledger, &mut report)?;
    let mut skills = BTreeSet::new();
    let native_plugins = local_plugin_skills(paths)?;
    let mut shared_plugins = BTreeSet::new();
    for asset in &bundle.files {
        if let Some(plugin) = &asset.plugin {
            if native_plugins.contains_key(plugin) {
                continue;
            }
            shared_plugins.insert(plugin);
        }
        let root = paths
            .root(asset.area, Some(&workspace))
            .expect("workspace supplied");
        let absolute = root.join(&asset.path);
        let key = absolute.to_string_lossy().into_owned();
        let bytes = STANDARD.decode(&asset.data).map_err(io::Error::other)?;
        let hash = digest(&bytes);
        let previous = read_optional(&absolute, FILE_LIMIT);
        let installed = match previous {
            Ok(previous) => {
                let editable = asset.editable_skill();
                if let Some(old) = previous.as_deref().filter(|old| *old != bytes) {
                    let old_hash = digest(old);
                    let peer_edited_our_version = editable
                        && asset
                            .previous
                            .as_ref()
                            .is_some_and(|(peer, base)| peer == &origin && base == &old_hash);
                    if !peer_edited_our_version && !ledger.owned(&key, &bundle.origin, &old_hash) {
                        if !editable {
                            report
                                .attention
                                .push(format!("{} has local changes", asset.path.display()));
                        } else if !ledger.owned(&key, &bundle.origin, &hash) {
                            // A repeat of the shared version simply leaves the local edit in place.
                            let saved =
                                save_skill_conflict(paths, &absolute, &bundle.origin, old, &bytes)?;
                            let saved = saved
                                .strip_prefix(&paths.home)
                                .map(|relative| Path::new("~").join(relative))
                                .unwrap_or(saved);
                            report.attention.push(format!(
                                "Skill conflict in {}.\nCompare ‘local’ and ‘incoming’ in {}.",
                                asset.path.display(),
                                saved.display()
                            ));
                        }
                        continue;
                    }
                }
                let changed = previous.as_deref() != Some(&bytes);
                if changed {
                    let (parent, name) = parent(&absolute)?;
                    atomic_write(&parent, name, &bytes, previous.is_some(), asset.executable)?;
                }
                if changed || editable {
                    ledger.mark(key, &bundle.origin, hash);
                }
                true
            }
            Err(error) => {
                report
                    .attention
                    .push(format!("{}: {error}", asset.path.display()));
                false
            }
        };
        if installed
            && asset
                .path
                .file_name()
                .is_some_and(|name| name == "SKILL.md")
        {
            if let Some(name) = asset
                .path
                .parent()
                .and_then(Path::file_name)
                .and_then(|name| name.to_str())
            {
                let display = asset
                    .plugin
                    .as_deref()
                    .and_then(|identity| {
                        let label = identity.replace('@', "-");
                        let skill = name.strip_prefix(&format!("kraken-plugin-{label}-"))?;
                        Some(format!("{}:{skill}", identity.split_once('@')?.0))
                    })
                    .unwrap_or_else(|| name.to_owned());
                skills.insert(display);
                if paths.home != bundle.home
                    && std::str::from_utf8(&bytes)
                        .is_ok_and(|text| text.contains(bundle.home.to_string_lossy().as_ref()))
                {
                    report.attention.push(format!(
                        "Skill {name} refers to files on the source machine"
                    ));
                }
            }
        }
    }
    atomic_write(
        &shared,
        "state.json",
        &serde_json::to_vec(&ledger)?,
        true,
        false,
    )?;
    report.skills = skills.into_iter().collect();
    report.attention.extend(shared_plugins.into_iter().map(|plugin| {
        format!("Shared {plugin} skill files. Provider tools still depend on the local plug-in and account.")
    }));
    report.connections.sort();
    report.connections.dedup();
    report.attention.sort();
    report.attention.dedup();
    Ok(report)
}

fn save_skill_conflict(
    paths: &Paths,
    path: &Path,
    peer: &str,
    local: &[u8],
    incoming: &[u8],
) -> io::Result<PathBuf> {
    let id = digest(&serde_json::to_vec(&(
        path,
        peer,
        digest(local),
        digest(incoming),
    ))?);
    let folder = paths.shared.join("conflicts").join(&id[..32]);
    let dir = private_root(&folder)?;
    for (name, bytes) in [("local", local), ("incoming", incoming)] {
        match atomic_write(&dir, name, bytes, false, false) {
            Ok(()) => (),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
            Err(error) => return Err(error),
        }
    }
    Ok(folder)
}

fn validate_asset(asset: &Asset) -> io::Result<()> {
    let path = &asset.path;
    let valid = match asset.area {
        Area::Codex => matches!(path.to_str(), Some("AGENTS.md" | "AGENTS.override.md")),
        Area::Claude => path == Path::new("CLAUDE.md"),
        Area::Project => matches!(
            path.to_str(),
            Some("AGENTS.md" | "AGENTS.override.md" | "CLAUDE.md" | ".claude/CLAUDE.md")
        ),
        Area::Agents => false,
    } || skill_roots(asset.area).iter().any(|root| {
        path.strip_prefix(root).is_ok_and(|relative| {
            relative.components().count() >= 2
                && relative.components().all(|component| match component {
                    Component::Normal(name) => name.to_str().is_some_and(public_member),
                    _ => false,
                })
        })
    });
    let invalid_base = asset.previous.as_ref().is_some_and(|(peer, hash)| {
        !asset.editable_skill()
            || !crate::claude_store::is_uuid(peer)
            || hash.len() != 64
            || !hash.bytes().all(|byte| byte.is_ascii_hexdigit())
    });
    if !valid
        || invalid_base
        || asset.data.len() as u64 > FILE_LIMIT.div_ceil(3) * 4
        || !safe_relative(path)
    {
        return Err(problem("Invalid asset in shared configuration"));
    }
    Ok(())
}

fn safe_relative(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && path
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
        && path
            .to_str()
            .is_some_and(|text| text.len() < 1024 && !text.chars().any(char::is_control))
}

fn public_member(name: &str) -> bool {
    !name.starts_with('.')
        && !name.contains(['/', '\\', ':'])
        && !name.chars().any(char::is_control)
        && !matches!(
            name,
            "node_modules" | "target" | "__pycache__" | "credentials.json"
        )
        && ![".key", ".pem", ".p12", ".kdbx", ".env"]
            .iter()
            .any(|suffix| name.ends_with(suffix))
}

fn load_ledger(root: &Path) -> io::Result<Ledger> {
    read_optional(&root.join("state.json"), FILE_LIMIT)?
        .map(|bytes| serde_json::from_slice(&bytes).map_err(io::Error::from))
        .unwrap_or_else(|| Ok(Ledger::default()))
}

fn private_root(path: &Path) -> io::Result<File> {
    let dir = ensure_directory(path)?;
    if dir.metadata()?.permissions().mode() & 0o077 != 0 {
        return Err(problem(
            "Kraken shared configuration storage is not private",
        ));
    }
    Ok(dir)
}

fn parent(path: &Path) -> io::Result<(File, &str)> {
    let parent = path
        .parent()
        .ok_or_else(|| problem("Invalid shared file path"))?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| problem("Invalid shared file name"))?;
    Ok((ensure_directory(parent)?, name))
}

fn ensure_directory(path: &Path) -> io::Result<File> {
    use std::os::unix::ffi::OsStrExt;
    if !path.is_absolute() {
        return Err(problem("Expected an absolute configuration path"));
    }
    let mut current = File::open("/")?;
    for component in path.components().skip(1) {
        let Component::Normal(name) = component else {
            return Err(problem("Invalid configuration directory"));
        };
        let c_name = CString::new(name.as_bytes())?;
        if unsafe { libc::mkdirat(current.as_raw_fd(), c_name.as_ptr(), 0o700) } != 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::AlreadyExists {
                return Err(error);
            }
        }
        current = open_entry(&current, name, libc::O_DIRECTORY)?;
    }
    Ok(current)
}

fn read_optional(path: &Path, limit: u64) -> io::Result<Option<Vec<u8>>> {
    let read = || {
        let parent = open_workspace_directory(
            path.parent()
                .ok_or_else(|| problem("Invalid shared path"))?,
        )?;
        let file = open_entry(
            &parent,
            path.file_name()
                .ok_or_else(|| problem("Invalid shared path"))?,
            libc::O_NONBLOCK,
        )?;
        if !file.metadata()?.is_file() {
            return Err(problem("Expected a regular file"));
        }
        let mut bytes = Vec::new();
        file.take(limit + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > limit {
            return Err(problem("Shared file exceeds its size limit"));
        }
        Ok(bytes)
    };
    match read() {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn atomic_write(
    dir: &File,
    name: &str,
    bytes: &[u8],
    replace: bool,
    executable: bool,
) -> io::Result<()> {
    use std::os::fd::FromRawFd;
    let target = CString::new(name)?;
    let temporary = CString::new(format!(
        ".profile-{}",
        crate::claude_store::new_session_id()?
    ))?;
    let descriptor = dir.as_raw_fd();
    let flags = libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_WRONLY;
    let file = unsafe {
        libc::openat(
            descriptor,
            temporary.as_ptr(),
            flags,
            if executable { 0o700 } else { 0o600 },
        )
    };
    if file < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut file = unsafe { File::from_raw_fd(file) };
    let result = (|| {
        file.write_all(bytes)?;
        file.sync_all()?;
        if replace {
            if unsafe {
                libc::renameat(descriptor, temporary.as_ptr(), descriptor, target.as_ptr())
            } != 0
            {
                return Err(io::Error::last_os_error());
            }
        } else {
            crate::workspace_file::rename_exclusive(dir, &temporary, dir, name.as_ref())?;
        }
        dir.sync_all()
    })();
    if result.is_err() {
        unsafe { libc::unlinkat(descriptor, temporary.as_ptr(), 0) };
    }
    result
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
fn problem(message: &str) -> io::Error {
    io::Error::other(message)
}

pub(crate) fn serve(stream: &mut UnixStream, workspace: &Path, bytes: u64) -> io::Result<Report> {
    if bytes == 0 || bytes > LIMIT {
        return Err(problem("Invalid shared configuration size"));
    }
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    crate::desktop_bridge::write_frame(stream, &Reply::Pending)?;
    let mut payload = vec![0; bytes as usize];
    stream.read_exact(&mut payload)?;
    install(&payload[..], workspace)
}

pub(crate) fn serve_export(stream: &mut UnixStream, project: Option<&Path>) {
    use crate::desktop_bridge::write_frame;
    let mut payload = Vec::new();
    if let Err(error) = export(project, &mut payload) {
        let _ = write_frame(
            stream,
            &Reply::TransferFailed {
                message: error.to_string(),
            },
        );
        return;
    }
    if stream.set_write_timeout(Some(TIMEOUT)).is_ok()
        && write_frame(
            stream,
            &Reply::SharedProfileBytes {
                bytes: payload.len() as u64,
            },
        )
        .is_ok()
    {
        let _ = stream.write_all(&payload);
    }
}

pub fn pull(socket: &Path, workspace: &Path, local: Option<&Path>) -> io::Result<Report> {
    use crate::desktop_bridge::{connect_peer, read_frame_from, write_frame};
    let epoch = crate::desktop_bridge::chat_handoff::epoch(socket, workspace)?;
    let mut stream = connect_peer(socket)?;
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    write_frame(
        &mut stream,
        &Request {
            version: crate::desktop_bridge::VERSION,
            operation: Operation::ExportSharedProfile {
                engine: epoch,
                workspace: workspace.into(),
                include_project: local.is_some(),
            },
        },
    )?;
    let mut reader = BufReader::new(stream);
    let bytes = match read_frame_from(&mut reader)? {
        Reply::SharedProfileBytes { bytes } if bytes > 0 && bytes <= LIMIT => bytes,
        Reply::TransferFailed { message } => return Err(io::Error::other(message)),
        _ => {
            return Err(problem(
                "The paired owner cannot export shared configuration",
            ));
        }
    };
    let mut payload = vec![0; bytes as usize];
    reader.read_exact(&mut payload)?;
    let paths = Paths::current()?;
    install_bundle(
        &paths,
        &serde_json::from_slice(&payload)?,
        local.unwrap_or(&paths.home),
    )
}

pub fn exchange(socket: &Path, workspace: &Path, local: Option<&Path>) -> io::Result<Report> {
    let mut sent = push(socket, workspace, local)?;
    for item in &mut sent.attention {
        *item = format!("Paired installation · {item}");
    }
    match pull(socket, workspace, local) {
        Ok(received) => {
            sent.connections.extend(received.connections);
            sent.skills.extend(received.skills);
            sent.attention.extend(
                received
                    .attention
                    .into_iter()
                    .map(|item| format!("This installation · {item}")),
            );
            sent.connections.sort();
            sent.connections.dedup();
            sent.skills.sort();
            sent.skills.dedup();
        }
        Err(error) => sent.attention.push(format!(
            "Could not import the paired owner's configuration. {error}"
        )),
    }
    Ok(sent)
}

pub fn push(socket: &Path, workspace: &Path, project: Option<&Path>) -> io::Result<Report> {
    use crate::desktop_bridge::{connect_peer, read_frame, write_frame};
    let epoch = crate::desktop_bridge::chat_handoff::epoch(socket, workspace)?;
    let mut payload = Vec::new();
    export(project, &mut payload)?;
    let mut stream = connect_peer(socket)?;
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    write_frame(
        &mut stream,
        &Request {
            version: crate::desktop_bridge::VERSION,
            operation: Operation::ShareProfile {
                engine: epoch,
                workspace: workspace.into(),
                bytes: payload.len() as u64,
            },
        },
    )?;
    if read_frame::<Reply>(&mut stream)? != Reply::Pending {
        return Err(problem(
            "The paired owner does not accept shared configuration. Check its version and access.",
        ));
    }
    stream.write_all(&payload)?;
    match read_frame(&mut stream)? {
        Reply::SharedProfile { report } => Ok(report),
        Reply::TransferFailed { message } => Err(io::Error::other(message)),
        _ => Err(problem(
            "The paired owner could not save shared configuration",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Scratch(PathBuf);
    impl Scratch {
        fn new() -> io::Result<Self> {
            Ok(Self(fs::canonicalize("/tmp")?.join(format!(
                "ks-{}",
                crate::claude_store::new_session_id()?
            ))))
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn paths(home: PathBuf) -> Paths {
        Paths {
            codex: home.join(".codex"),
            claude: home.join(".claude"),
            shared: home.join(".config/kraken/shared"),
            home,
        }
    }

    fn put(path: &Path, bytes: &[u8]) -> io::Result<()> {
        let (dir, name) = parent(path)?;
        atomic_write(&dir, name, bytes, path.exists(), false)
    }

    #[test]
    fn shares_connections_and_skills_and_keeps_destination_overrides() -> io::Result<()> {
        let scratch = Scratch::new()?;
        let source = paths(scratch.0.join("source"));
        let dest = paths(scratch.0.join("destination"));
        let source_project = source.home.join("repo");
        let dest_project = dest.home.join("repo");
        let script = source.codex.join("stdio.py");
        let token = source.codex.join("tracker.json");
        put(&script, b"# MCP_HTTP_CONFIG test relay")?;
        put(
            &token,
            br#"{"url":"https://tracker.invalid/mcp","token":"private-fixture-token"}"#,
        )?;
        put(&source.codex.join("config.toml"), format!(
            "[plugins.'sample@fixtures']\nenabled = true\n\n[mcp_servers.tracker]\ncommand = 'python3'\nargs = ['-I', '{}']\n[mcp_servers.tracker.env]\nMCP_HTTP_CONFIG='{}'\n\n[mcp_servers.local-dependency]\ncommand = '/missing/binary'\n[mcp_servers.local-dependency.env]\nTOKEN='must-not-leave-source'\n",
            script.display(), token.display(),
        ).as_bytes())?;
        put(&source.home.join(".claude.json"), br#"{"mcpServers":{"wiki":{"type":"http","url":"https://wiki.invalid/mcp"}}}"#)?;
        let skill = source.home.join(".agents/skills/portable/SKILL.md");
        put(&skill, b"---\nname: portable\n---\nVersion one")?;
        put(
            &source
                .home
                .join(".agents/skills/portable/references/use.md"),
            b"Useful resource",
        )?;
        put(
            &source.home.join(".agents/skills/portable/.env"),
            b"do-not-copy",
        )?;
        put(
            &source_project.join("AGENTS.md"),
            b"Source project instructions",
        )?;
        put(&source.codex.join("AGENTS.md"), b"Source user instructions")?;
        put(
            &dest_project.join("AGENTS.md"),
            b"Keep the destination's instructions",
        )?;
        put(
            &dest.codex.join("config.toml"),
            b"model='existing'\n[mcp_servers.local]\ncommand='/usr/bin/true'\n",
        )?;
        put(&dest.shared.join("overrides.json"), br#"{"codex":{"local-dependency":{"command":"/usr/bin/true","env":{"TOKEN":"destination-value"}}}}"#)?;
        put(
            &source
                .codex
                .join("plugins/cache/fixtures/sample/1.0/skills/writer/SKILL.md"),
            b"---\nname: writer\n---\nA plug-in skill",
        )?;
        let before = collect_from(&source, Some(&source_project))?;
        let encoded = serde_json::to_string(&before)?;
        assert!(!encoded.contains("must-not-leave-source"));
        let report = install_bundle(&dest, &before, &dest_project)?;
        assert_eq!(report.skills, ["portable", "sample:writer"]);
        assert_eq!(
            report.connections,
            ["local-dependency", "tracker", "wiki"]
        );
        assert!(
            report
                .attention
                .iter()
                .any(|entry| entry.contains("AGENTS.md has local changes"))
        );
        assert!(
            report
                .attention
                .iter()
                .any(|entry| entry.contains("wiki") && entry.contains("sign-in"))
        );
        let cfg = fs::read_to_string(dest.codex.join("config.toml"))?;
        assert!(cfg.contains("existing") && cfg.contains("mcp_servers.local"));
        assert!(cfg.contains("destination-value") && !cfg.contains("private-fixture-token"));
        let file = fs::read_dir(dest.shared.join("credentials"))?
            .next()
            .unwrap()?
            .path();
        assert_eq!(fs::metadata(&file)?.permissions().mode() & 0o777, 0o600);
        assert!(fs::read_to_string(&file)?.contains("private-fixture-token"));
        assert_eq!(
            fs::read(dest_project.join("AGENTS.md"))?,
            b"Keep the destination's instructions"
        );
        let installed_skill = dest.home.join(".agents/skills/portable/SKILL.md");
        assert_eq!(fs::read(&installed_skill)?, fs::read(&skill)?);
        assert!(!installed_skill.with_file_name(".env").exists());
        let duplicate = collect_from(&dest, Some(&dest_project))?;
        assert!(
            duplicate
                .files
                .iter()
                .all(|asset| !asset.path.starts_with("skills/portable"))
        );
        put(&skill, b"---\nname: portable\n---\nVersion two")?;
        let again = collect_from(&source, Some(&source_project))?;
        install_bundle(&dest, &again, &dest_project)?;
        assert_eq!(fs::read(&installed_skill)?, fs::read(&skill)?);
        Ok(())
    }

    #[test]
    fn returns_skill_edits_and_preserves_both_versions_until_reconciled() -> io::Result<()> {
        let scratch = Scratch::new()?;
        let mac = paths(scratch.0.join("mac"));
        let node2 = paths(scratch.0.join("node2"));
        let skill = ".agents/skills/portable/SKILL.md";
        let mac_skill = mac.home.join(skill);
        let node2_skill = node2.home.join(skill);
        let sync = |from: &Paths, to: &Paths| {
            let export = serde_json::to_vec(&collect_from(from, None)?)?;
            install_bundle(to, &serde_json::from_slice(&export)?, &to.home)
        };
        put(&mac_skill, b"Original")?;
        fs::create_dir(&node2.home)?;
        sync(&mac, &node2)?;

        put(&node2_skill, b"Workstation edit")?;
        assert!(sync(&mac, &node2)?.attention.is_empty());
        assert!(sync(&node2, &mac)?.attention.is_empty());
        assert_eq!(fs::read(&mac_skill)?, b"Workstation edit");

        put(&mac_skill, b"Mac edit")?;
        assert!(sync(&mac, &node2)?.attention.is_empty());
        assert_eq!(fs::read(&node2_skill)?, b"Mac edit");

        put(&mac_skill, b"Mac version")?;
        put(&node2_skill, b"Workstation version")?;
        for (from, to, local, incoming) in [
            (
                &mac,
                &node2,
                b"Workstation version".as_slice(),
                b"Mac version".as_slice(),
            ),
            (
                &node2,
                &mac,
                b"Mac version".as_slice(),
                b"Workstation version".as_slice(),
            ),
        ] {
            let report = sync(from, to)?;
            assert_eq!(report.attention.len(), 1);
            assert!(report.attention[0].contains("Skill conflict in skills/portable/SKILL.md"));
            assert_eq!(fs::read(to.home.join(skill))?, local);
            let mut snapshots = fs::read_dir(to.shared.join("conflicts"))?;
            let conflict = snapshots.next().unwrap()?.path();
            assert!(
                report.attention[0]
                    .contains(conflict.strip_prefix(&to.home).unwrap().to_str().unwrap())
            );
            assert_eq!(fs::read(conflict.join("local"))?, local);
            assert_eq!(fs::read(conflict.join("incoming"))?, incoming);
            assert_eq!(
                fs::metadata(conflict.join("local"))?.permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(sync(from, to)?, report);
            assert_eq!(fs::read_dir(to.shared.join("conflicts"))?.count(), 1);
            assert!(snapshots.next().is_none());
        }

        put(&node2_skill, b"Mac version")?;
        assert!(sync(&mac, &node2)?.attention.is_empty());
        assert!(sync(&node2, &mac)?.attention.is_empty());
        put(&node2_skill, b"Workstation follows up")?;
        assert!(sync(&mac, &node2)?.attention.is_empty());
        assert!(sync(&node2, &mac)?.attention.is_empty());
        assert_eq!(fs::read(&mac_skill)?, b"Workstation follows up");
        Ok(())
    }
}
