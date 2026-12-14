use super::{
    CAPTURE_TIMEOUT, ReviewSource, capture_child_bounded, capture_output, capture_with_input,
};
use crate::workspace_file::{open_entry, open_workspace_directory};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{CString, OsStr, OsString};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

const GIT_TIMEOUT: Duration = Duration::from_secs(120);
const MANIFEST_LIMIT: usize = 4 * 1024 * 1024;
const TRANSFER_LIMIT: u64 = 8 * 1024 * 1024 * 1024;
const RECEIPT: &str = "kraken-transfer";
const STAGING_PREFIX: &str = ".kraken-transfer-";
const LEASE: &str = "owner.lock";

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct Preview {
    pub branch: Option<String>,
    pub commit: String,
    pub staged: Vec<String>,
    pub unstaged: Vec<String>,
    pub untracked: Vec<String>,
}

#[derive(Deserialize, Serialize)]
struct Manifest {
    preview: Preview,
    index_tree: String,
    object_format: String,
    git_config: BTreeMap<String, String>,
    pack: Part,
    files: BTreeMap<String, WorkingFile>,
}

#[derive(Deserialize, Serialize, PartialEq, Eq)]
struct Part {
    size: u64,
    sha256: [u8; 32],
}

#[derive(Deserialize, Serialize, PartialEq, Eq)]
struct WorkingFile {
    kind: FileKind,
    part: Part,
}

#[derive(Deserialize, Serialize, PartialEq, Eq)]
enum FileKind {
    Regular,
    Executable,
    Symlink,
}

pub struct Prepared {
    scratch: PrivateDirectory,
    manifest: Manifest,
    header: Vec<u8>,
}

impl Prepared {
    pub fn preview(&self) -> &Preview {
        &self.manifest.preview
    }

    pub fn id(&self) -> String {
        transfer_id(&self.header)
    }

    pub fn wire_len(&self) -> u64 {
        8 + self.header.len() as u64
            + self.manifest.pack.size
            + self
                .manifest
                .files
                .values()
                .map(|file| file.part.size)
                .sum::<u64>()
    }

    pub fn write_to(&self, writer: &mut impl Write) -> io::Result<()> {
        writer.write_all(b"KWT1")?;
        writer.write_all(&(self.header.len() as u32).to_be_bytes())?;
        writer.write_all(&self.header)?;
        for part in ["history.pack", "working-files"] {
            io::copy(&mut File::open(self.scratch.path.join(part))?, writer)?;
        }
        Ok(())
    }
}

pub fn inspect(workspace: &Path) -> io::Result<Preview> {
    let directory = open_workspace_directory(workspace)?;
    let source = source(workspace, &directory);
    let git = || source.command();
    source_index(&git, workspace)?;
    preview(&git)
}

pub fn prepare(workspace: &Path, selected: &[String]) -> io::Result<Prepared> {
    let directory = open_workspace_directory(workspace)?;
    let source = source(workspace, &directory);
    let original = || source.command();
    let index = source_index(&original, workspace)?;
    let temp = std::env::temp_dir().canonicalize()?;
    PrivateDirectory::reap(&temp, &open_workspace_directory(&temp)?)?;
    let scratch = PrivateDirectory::new(&temp)?;
    let shadow = scratch.path.join("index");
    let objects = scratch.path.join("objects");
    fs::copy(&index, &shadow)?;
    let original_index = part(&mut File::open(&shadow)?, &mut io::sink())?;
    fs::create_dir(&objects)?;
    let alternate = git_path(original().args([
        "rev-parse",
        "--path-format=absolute",
        "--git-path",
        "objects",
    ]))?;
    // Git treats colons as separators unless the alternate path is quoted.
    let mut quoted = String::from("\"");
    for byte in alternate.as_os_str().as_bytes() {
        use std::fmt::Write;
        let _ = write!(quoted, "\\{byte:03o}");
    }
    quoted.push('"');
    let git = || {
        let mut command = source.command();
        command
            .args([
                "-c",
                "core.splitIndex=false",
                "-c",
                "core.untrackedCache=false",
            ])
            .env("GIT_INDEX_FILE", &shadow)
            .env("GIT_OBJECT_DIRECTORY", &objects)
            .env("GIT_ALTERNATE_OBJECT_DIRECTORIES", &quoted);
        command
    };
    let mut state = preview(&git)?;
    let untracked: BTreeSet<_> = state.untracked.iter().cloned().collect();
    let chosen: BTreeSet<_> = selected.iter().cloned().collect();
    if !chosen.is_subset(&untracked) {
        return Err(io::Error::other(
            "A selected untracked file changed. Refresh the transfer preview.",
        ));
    }
    state.untracked = chosen.iter().cloned().collect();
    let object_format = git_value(git().args(["rev-parse", "--show-object-format"]))?;
    let index_tree = git_value(git().arg("write-tree"))?;
    let allowed_paths = tracked_paths(&git, &state.commit, &index_tree)?;
    let paths: BTreeSet<_> = allowed_paths
        .difference(&untracked)
        .chain(&chosen)
        .cloned()
        .collect();
    let mut spool = File::create(scratch.path.join("working-files"))?;
    let mut files = BTreeMap::new();
    let mut total: u64 = 0;
    for path in &paths {
        if let Some(file) = working_file(&directory, path, &mut spool)? {
            total = total.saturating_add(file.part.size);
            if total > TRANSFER_LIMIT {
                return Err(io::Error::other(
                    "Workspace transfer exceeds the size limit.",
                ));
            }
            files.insert(path.clone(), file);
        } else if chosen.contains(path) {
            return Err(source_changed());
        }
    }
    let pack_ids = format!("{}\n{}\n", state.commit, index_tree);
    let pack_name = git_value_with_input(
        git()
            .args(["pack-objects", "--revs"])
            .arg(scratch.path.join("history")),
        pack_ids.as_bytes(),
    )?;
    if !valid_oid(&pack_name, &object_format) {
        return Err(io::Error::other("Git did not produce a transfer pack."));
    }
    let pack_path = scratch.path.join(format!("history-{pack_name}.pack"));
    let pack = part(&mut File::open(&pack_path)?, &mut io::sink())?;
    fs::rename(pack_path, scratch.path.join("history.pack"))?;
    let git_config = transfer_config(&git);
    let mut current = preview(&original)?;
    if !chosen
        .iter()
        .all(|path| current.untracked.binary_search(path).is_ok())
    {
        return Err(source_changed());
    }
    current.untracked.clone_from(&state.untracked);
    if current != state
        || source_index(&original, workspace)? != index
        || part(&mut File::open(&index)?, &mut io::sink())? != original_index
    {
        return Err(source_changed());
    }
    for path in paths {
        if working_file(&directory, &path, &mut io::sink())?.as_ref() != files.get(&path) {
            return Err(source_changed());
        }
    }
    let manifest = Manifest {
        preview: state,
        index_tree,
        object_format,
        git_config,
        pack,
        files,
    };
    validate(&manifest)?;
    let header = serde_json::to_vec(&manifest)?;
    if header.len() > MANIFEST_LIMIT {
        return Err(io::Error::other(
            "The workspace transfer has too many paths.",
        ));
    }
    Ok(Prepared {
        scratch,
        manifest,
        header,
    })
}

pub struct Destination {
    parent: PathBuf,
    directory: File,
    name: String,
}

impl Destination {
    pub fn open(parent: &Path, name: &str) -> io::Result<Self> {
        if !parent.is_absolute() || !safe_path(name) || name.contains('/') {
            return Err(io::Error::other(
                "Choose a single new workspace folder name.",
            ));
        }
        Ok(Self {
            parent: parent.to_owned(),
            directory: open_workspace_directory(parent)?,
            name: name.into(),
        })
    }

    pub fn path(&self) -> PathBuf {
        self.parent.join(&self.name)
    }

    pub fn occupied(&self) -> io::Result<bool> {
        Ok(entry_mode(&self.directory, OsStr::new(&self.name))?.is_some())
    }

    pub fn already_published(&self, id: &str) -> io::Result<bool> {
        if !valid_oid(id, "sha256") {
            return Err(io::Error::other("Invalid workspace transfer ID."));
        }
        if !self.occupied()? {
            return Ok(false);
        }
        let receipt = open_entry(&self.directory, OsStr::new(&self.name), libc::O_DIRECTORY)
            .and_then(|directory| open_entry(&directory, OsStr::new(".git"), libc::O_DIRECTORY))
            .and_then(|git| open_entry(&git, OsStr::new(RECEIPT), libc::O_NONBLOCK));
        if let Ok(receipt) = receipt {
            let mut bytes = Vec::new();
            if receipt.metadata()?.is_file() {
                receipt.take(65).read_to_end(&mut bytes)?;
                if bytes == id.as_bytes() {
                    return Ok(true);
                }
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "The destination folder already exists.",
        ))
    }

    pub fn stage(self, expected_id: &str, reader: &mut impl Read) -> io::Result<Staged> {
        if self.already_published(expected_id)? {
            return Ok(Staged {
                destination: self,
                id: expected_id.into(),
                scratch: None,
            });
        }
        let mut frame = [0; 8];
        reader.read_exact(&mut frame)?;
        let len = u32::from_be_bytes(frame[4..].try_into().unwrap()) as usize;
        if &frame[..4] != b"KWT1" || len == 0 || len > MANIFEST_LIMIT {
            return Err(io::Error::other("Invalid workspace transfer header."));
        }
        let mut header = vec![0; len];
        reader.read_exact(&mut header)?;
        if transfer_id(&header) != expected_id {
            return Err(io::Error::other(
                "The incoming workspace differs from the confirmed preview.",
            ));
        }
        let manifest: Manifest = serde_json::from_slice(&header)?;
        validate(&manifest)?;
        if !same_directory(&self.directory, &self.parent) {
            return Err(io::Error::other("The destination parent changed."));
        }
        PrivateDirectory::reap(&self.parent, &self.directory)?;
        let scratch = PrivateDirectory::new(&self.parent)?;
        let checkout = scratch.path.join("checkout");
        DirBuilder::new().mode(0o700).create(&checkout)?;
        let directory = open_workspace_directory(&checkout)?;
        let git = || source(&checkout, &directory).command();
        let pack_path = scratch.path.join("history.pack");
        copy_part(reader, &mut File::create(&pack_path)?, &manifest.pack)?;
        let template = scratch.path.join("empty-template");
        fs::create_dir(&template)?;
        git_value(
            git()
                .arg("init")
                .arg(format!("--object-format={}", manifest.object_format))
                .arg("--template")
                .arg(template),
        )?;
        for (key, value) in &manifest.git_config {
            git_value(git().args(["config", "--local", key, value]))?;
        }
        git_value(
            git()
                .args(["index-pack", "--stdin", "--strict"])
                .stdin(File::open(pack_path)?),
        )?;
        let state = &manifest.preview;
        git_value(git().args(["cat-file", "-e", &format!("{}^{{commit}}", state.commit)]))?;
        let tracked = tracked_paths(&git, &state.commit, &manifest.index_tree)?;
        let selected: BTreeSet<_> = state.untracked.iter().collect();
        if manifest
            .files
            .keys()
            .any(|path| !tracked.contains(path) && !selected.contains(path))
            || selected
                .iter()
                .any(|path| !manifest.files.contains_key(*path))
        {
            return Err(io::Error::other(
                "Received working files outside the confirmed selection.",
            ));
        }
        if let Some(branch) = &state.branch {
            git_value(git().args(["check-ref-format", branch]))?;
            git_value(git().args(["update-ref", branch, &state.commit]))?;
            git_value(git().args(["symbolic-ref", "HEAD", branch]))?;
        } else {
            git_value(git().args(["update-ref", "--no-deref", "HEAD", &state.commit]))?;
        }
        git_value(git().args(["read-tree", &manifest.index_tree]))?;
        let git_dir = fs::metadata(checkout.join(".git"))?;
        for (path, file) in &manifest.files {
            restore_file(&checkout, &git_dir, path, file, reader)?;
        }
        let actual = preview(&git)?;
        if actual.branch != state.branch
            || actual.commit != state.commit
            || actual.staged != state.staged
            || actual.unstaged != state.unstaged
            || actual.untracked != state.untracked
            || git_value(git().arg("write-tree"))? != manifest.index_tree
        {
            return Err(io::Error::other(
                "The staged destination does not match the confirmed Git state.",
            ));
        }
        fs::write(checkout.join(".git").join(RECEIPT), expected_id)?;
        Ok(Staged {
            destination: self,
            id: expected_id.into(),
            scratch: Some(scratch),
        })
    }
}

pub struct Staged {
    destination: Destination,
    id: String,
    scratch: Option<PrivateDirectory>,
}

impl Staged {
    pub fn publish(self, connected: impl FnOnce() -> bool) -> io::Result<PathBuf> {
        if !connected() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "Workspace transfer cancelled.",
            ));
        }
        let dest = &self.destination;
        if !same_directory(&dest.directory, &dest.parent) {
            return Err(io::Error::other("The destination parent changed."));
        }
        if dest.already_published(&self.id)? {
            return Ok(dest.path());
        }
        let scratch = self
            .scratch
            .as_ref()
            .ok_or_else(|| io::Error::other("The copied workspace disappeared."))?;
        match crate::workspace_file::rename_exclusive(&scratch.directory, c"checkout", &dest.directory, OsStr::new(&dest.name)) {
            Ok(()) => Ok(dest.path()),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                if dest.already_published(&self.id)? {
                    Ok(dest.path())
                } else {
                    Err(error)
                }
            }
            Err(error) => Err(error),
        }
    }
}

struct PrivateDirectory {
    path: PathBuf,
    directory: File,
    _lease: File,
}

impl PrivateDirectory {
    fn new(parent: &Path) -> io::Result<Self> {
        let path = parent.join(format!(
            "{STAGING_PREFIX}{}",
            crate::claude_store::new_session_id()?
        ));
        DirBuilder::new().mode(0o700).create(&path)?;
        let initializing = path.join("lease-initializing");
        let opened = (|| {
            let directory = open_workspace_directory(&path)?;
            let lease = OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(&initializing)?;
            if !lock(&lease) {
                return Err(io::Error::last_os_error());
            }
            fs::rename(&initializing, path.join(LEASE))?;
            Ok((directory, lease))
        })();
        match opened {
            Ok((directory, lease)) => Ok(Self {
                path,
                directory,
                _lease: lease,
            }),
            Err(error) => {
                let _ = fs::remove_file(initializing);
                let _ = fs::remove_dir(&path);
                Err(error)
            }
        }
    }

    fn reap(parent: &Path, directory: &File) -> io::Result<()> {
        for entry in fs::read_dir(parent)? {
            let entry = entry?;
            let name = entry.file_name();
            if !name
                .to_str()
                .and_then(|name| name.strip_prefix(STAGING_PREFIX))
                .is_some_and(crate::claude_store::is_uuid)
            {
                continue;
            }
            let Ok(stage) = open_entry(directory, &name, libc::O_DIRECTORY) else {
                continue;
            };
            let metadata = stage.metadata()?;
            if metadata.uid() != unsafe { libc::geteuid() } || metadata.mode() & 0o777 != 0o700 {
                continue;
            }
            let Ok(lease) = open_entry(&stage, OsStr::new(LEASE), libc::O_NONBLOCK) else {
                continue;
            };
            let metadata = lease.metadata()?;
            if metadata.is_file()
                && metadata.uid() == unsafe { libc::geteuid() }
                && metadata.mode() & 0o777 == 0o600
                && lock(&lease)
                && same_directory(&stage, &entry.path())
            {
                fs::remove_dir_all(entry.path())?;
            }
        }
        Ok(())
    }
}

fn lock(lease: &File) -> bool {
    unsafe { libc::flock(lease.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) == 0 }
}

impl Drop for PrivateDirectory {
    fn drop(&mut self) {
        if same_directory(&self.directory, &self.path) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

fn same_directory(directory: &File, path: &Path) -> bool {
    let stats = directory.metadata().and_then(|old| {
        let current = open_workspace_directory(path)?.metadata()?;
        Ok(old.dev() == current.dev() && old.ino() == current.ino())
    });
    stats.unwrap_or(false)
}

fn source<'a>(workspace: &'a Path, directory: &'a File) -> ReviewSource<'a> {
    ReviewSource {
        workspace,
        directory: Some(directory),
        index: None,
    }
}

fn source_index(git: &impl Fn() -> Command, workspace: &Path) -> io::Result<PathBuf> {
    if git_path(git().args(["rev-parse", "--show-toplevel"]))? != workspace {
        return Err(io::Error::other(
            "Open the repository root as the source workspace.",
        ));
    }
    let git_dir = git_path(git().args(["rev-parse", "--absolute-git-dir"]))?;
    if [
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "rebase-apply",
        "rebase-merge",
        "sequencer",
    ]
    .iter()
    .any(|name| git_dir.join(name).exists())
    {
        return Err(io::Error::other(
            "Finish the current Git operation before copying this workspace.",
        ));
    }
    git_path(git().args(["rev-parse", "--path-format=absolute", "--git-path", "index"]))
}

fn preview(git: &impl Fn() -> Command) -> io::Result<Preview> {
    let commit = git_value(git().args(["rev-parse", "--verify", "HEAD^{commit}"]))?;
    let symbolic = git_value(git().args(["symbolic-ref", "--quiet", "HEAD"])).ok();
    let unstaged = records(git().args([
        "diff",
        "--numstat",
        "-z",
        "--no-renames",
        "--no-ext-diff",
        "--no-textconv",
        "--",
    ]))?
    .into_iter()
    .map(|line| {
        let path = line.splitn(3, '\t').nth(2).ok_or_else(invalid_path)?;
        checked_path(path.to_owned())
    })
    .collect::<io::Result<BTreeSet<_>>>()?;
    Ok(Preview {
        branch: symbolic,
        commit: commit.clone(),
        staged: path_list(git().args([
            "diff",
            "--cached",
            "--name-only",
            "-z",
            "--no-renames",
            "--no-ext-diff",
            &commit,
            "--",
        ]))?,
        unstaged: unstaged.into_iter().collect(),
        untracked: path_list(git().args(["ls-files", "--others", "--exclude-standard", "-z"]))?,
    })
}

fn tracked_paths(
    git: &impl Fn() -> Command,
    commit: &str,
    index_tree: &str,
) -> io::Result<BTreeSet<String>> {
    let mut paths = BTreeSet::new();
    for tree in [commit, index_tree] {
        for line in records(git().args(["ls-tree", "-rz", tree]))? {
            let (metadata, path) = line.split_once('\t').ok_or_else(invalid_path)?;
            if !metadata.starts_with("100644 blob ")
                && !metadata.starts_with("100755 blob ")
                && !metadata.starts_with("120000 blob ")
            {
                return Err(io::Error::other(
                    "Workspace transfer requires a checkout without Git submodules.",
                ));
            }
            paths.insert(checked_path(path.to_owned())?);
        }
    }
    Ok(paths)
}

fn transfer_config(git: &impl Fn() -> Command) -> BTreeMap<String, String> {
    [
        "core.filemode",
        "core.autocrlf",
        "core.eol",
        "core.symlinks",
    ]
    .into_iter()
    .filter_map(|key| {
        git_value(git().args(["config", "--get", key]))
            .ok()
            .map(|value| (key.to_owned(), value))
    })
    .collect()
}

fn git_value(command: &mut Command) -> io::Result<String> {
    git_value_with_input(command, &[])
}

fn git_value_with_input(command: &mut Command, input: &[u8]) -> io::Result<String> {
    let (bytes, truncated) = capture_with_input(
        command
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .env("GIT_NO_LAZY_FETCH", "1"),
        GIT_TIMEOUT,
        false,
        (!input.is_empty()).then_some(input),
    )?;
    if truncated {
        return Err(io::Error::other("Git transfer output was incomplete."));
    }
    String::from_utf8(bytes)
        .map(|value| value.trim_end_matches('\n').to_owned())
        .map_err(io::Error::other)
}

fn git_path(command: &mut Command) -> io::Result<PathBuf> {
    let (bytes, truncated) = capture_output(command, CAPTURE_TIMEOUT, false)?;
    if truncated || bytes.is_empty() {
        return Err(invalid_path());
    }
    Ok(PathBuf::from(OsString::from_vec(
        bytes.strip_suffix(b"\n").unwrap_or(&bytes).to_vec(),
    )))
}

fn records(command: &mut Command) -> io::Result<Vec<String>> {
    let (bytes, truncated) = capture_child_bounded(
        command
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .env("GIT_NO_LAZY_FETCH", "1"),
        CAPTURE_TIMEOUT,
        false,
        None,
        MANIFEST_LIMIT,
    )?;
    if truncated {
        return Err(io::Error::other(
            "There are too many paths to transfer this workspace.",
        ));
    }
    bytes
        .split(|&byte| byte == 0)
        .filter(|record| !record.is_empty())
        .map(|record| String::from_utf8(record.to_vec()).map_err(|_| invalid_path()))
        .collect()
}

fn path_list(command: &mut Command) -> io::Result<Vec<String>> {
    let paths = records(command)?
        .into_iter()
        .map(checked_path)
        .collect::<io::Result<BTreeSet<_>>>()?;
    Ok(paths.into_iter().collect())
}

fn checked_path(path: String) -> io::Result<String> {
    if safe_path(&path) {
        Ok(path)
    } else {
        Err(invalid_path())
    }
}

fn safe_path(path: &str) -> bool {
    path.len() <= 4096
        && !path.chars().any(char::is_control)
        && path.split('/').all(|part| {
            !part.is_empty() && part != "." && part != ".." && !part.eq_ignore_ascii_case(".git")
        })
}

fn invalid_path() -> io::Error {
    io::Error::other("Workspace transfer contains an unsupported file path.")
}
fn source_changed() -> io::Error {
    io::Error::other("The source workspace changed during preview. Try again.")
}

fn valid_oid(oid: &str, format: &str) -> bool {
    matches!((format, oid.len()), ("sha1", 40) | ("sha256", 64))
        && oid
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

fn transfer_id(header: &[u8]) -> String {
    format!("{:x}", Sha256::digest(header))
}

fn validate(manifest: &Manifest) -> io::Result<()> {
    let state = &manifest.preview;
    let config_valid = manifest
        .git_config
        .iter()
        .all(|(key, value)| match key.as_str() {
            "core.filemode" | "core.symlinks" => matches!(value.as_str(), "true" | "false"),
            "core.autocrlf" => matches!(value.as_str(), "true" | "false" | "input"),
            "core.eol" => matches!(value.as_str(), "lf" | "crlf" | "native"),
            _ => false,
        });
    let total = manifest
        .files
        .values()
        .fold(manifest.pack.size, |total, file| {
            total.saturating_add(file.part.size)
        });
    if !config_valid
        || total > TRANSFER_LIMIT
        || manifest.pack.size == 0
        || !valid_oid(&state.commit, &manifest.object_format)
        || !valid_oid(&manifest.index_tree, &manifest.object_format)
        || state
            .branch
            .as_ref()
            .is_some_and(|name| !name.starts_with("refs/heads/") || !safe_path(name))
        || state
            .staged
            .iter()
            .chain(&state.unstaged)
            .chain(&state.untracked)
            .chain(manifest.files.keys())
            .any(|path| !safe_path(path))
        || manifest
            .files
            .values()
            .any(|file| file.kind == FileKind::Symlink && file.part.size > 4096)
    {
        return Err(io::Error::other(
            "Invalid or unsupported workspace transfer.",
        ));
    }
    Ok(())
}

fn entry_mode(directory: &File, name: &OsStr) -> io::Result<Option<libc::mode_t>> {
    let name = CString::new(name.as_bytes())?;
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    if unsafe {
        libc::fstatat(
            directory.as_raw_fd(),
            name.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } == 0
    {
        return Ok(Some(unsafe { stat.assume_init() }.st_mode));
    }
    let error = io::Error::last_os_error();
    if error.kind() == io::ErrorKind::NotFound {
        Ok(None)
    } else {
        Err(error)
    }
}

fn working_file(
    root: &File,
    path: &str,
    writer: &mut impl Write,
) -> io::Result<Option<WorkingFile>> {
    let mut directory = root.try_clone()?;
    let mut names = path.split('/').map(OsStr::new);
    let leaf = names.next_back().ok_or_else(invalid_path)?;
    for component in names {
        match entry_mode(&directory, component)? {
            Some(mode) if mode & libc::S_IFMT == libc::S_IFDIR => {
                directory = open_entry(&directory, component, libc::O_DIRECTORY)?;
            }
            _ => return Ok(None),
        }
    }
    let Some(mode) = entry_mode(&directory, leaf)? else {
        return Ok(None);
    };
    let (kind, payload) = match mode & libc::S_IFMT {
        libc::S_IFDIR => return Ok(None),
        libc::S_IFLNK => {
            let name = CString::new(leaf.as_bytes())?;
            let mut bytes = [0; 4097];
            let size = unsafe {
                libc::readlinkat(
                    directory.as_raw_fd(),
                    name.as_ptr(),
                    bytes.as_mut_ptr().cast(),
                    bytes.len(),
                )
            };
            if size < 0 {
                return Err(io::Error::last_os_error());
            }
            if size as usize == bytes.len() {
                return Err(invalid_path());
            }
            (
                FileKind::Symlink,
                part(&mut &bytes[..size as usize], writer)?,
            )
        }
        libc::S_IFREG => {
            let mut file = open_entry(&directory, leaf, libc::O_NONBLOCK)?;
            let stat = file.metadata()?;
            if !stat.is_file() {
                return Err(source_changed());
            }
            let kind = if stat.mode() & 0o111 != 0 {
                FileKind::Executable
            } else {
                FileKind::Regular
            };
            (kind, part(&mut file, writer)?)
        }
        _ => {
            return Err(io::Error::other(format!(
                "Workspace transfer cannot copy special file {path}."
            )));
        }
    };
    Ok(Some(WorkingFile {
        kind,
        part: payload,
    }))
}

fn part(reader: &mut impl Read, writer: &mut impl Write) -> io::Result<Part> {
    let mut hash = Sha256::new();
    let mut size: u64 = 0;
    let mut bytes = [0; 64 * 1024];
    loop {
        let count = reader.read(&mut bytes)?;
        if count == 0 {
            break;
        }
        size += count as u64;
        if size > TRANSFER_LIMIT {
            return Err(io::Error::other(
                "Workspace transfer exceeds the size limit.",
            ));
        }
        hash.update(&bytes[..count]);
        writer.write_all(&bytes[..count])?;
    }
    Ok(Part {
        size,
        sha256: hash.finalize().into(),
    })
}

fn copy_part(reader: &mut impl Read, writer: &mut impl Write, expected: &Part) -> io::Result<()> {
    if part(&mut reader.take(expected.size), writer)? != *expected {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "The workspace transfer was interrupted or changed.",
        ));
    }
    Ok(())
}

fn restore_file(
    root: &Path,
    git_dir: &fs::Metadata,
    path: &str,
    file: &WorkingFile,
    reader: &mut impl Read,
) -> io::Result<()> {
    let mut parent = root.to_owned();
    let mut names = path.split('/');
    let leaf = names.next_back().ok_or_else(invalid_path)?;
    for name in names {
        parent.push(name);
        match fs::create_dir(&parent) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                let entry = fs::symlink_metadata(&parent)?;
                if !entry.is_dir() || (entry.dev() == git_dir.dev() && entry.ino() == git_dir.ino())
                {
                    return Err(invalid_path());
                }
            }
            Err(error) => return Err(error),
        }
    }
    let path = parent.join(leaf);
    if file.kind == FileKind::Symlink {
        let mut target = Vec::new();
        copy_part(reader, &mut target, &file.part)?;
        return symlink(OsString::from_vec(target), path);
    }
    let mode = if file.kind == FileKind::Executable {
        0o700
    } else {
        0o600
    };
    let mut output = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(mode)
        .open(path)?;
    output.set_permissions(fs::Permissions::from_mode(mode))?;
    copy_part(reader, &mut output, &file.part)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(workspace: &Path, args: &[&str]) -> String {
        git_value(super::super::git_command(workspace).args(args)).unwrap()
    }

    #[test]
    fn transfers_a_dirty_checkout_only_after_the_destination_is_verified() -> io::Result<()> {
        let scratch = PrivateDirectory::new(&std::env::temp_dir().canonicalize()?)?;
        let source = scratch.path.join("source");
        let parent = scratch.path.join("owner-destination");
        fs::create_dir(&source)?;
        fs::create_dir(&parent)?;
        git(&source, &["init", "-b", "work/topic"]);
        git(&source, &["config", "user.name", "Kraken Fixture"]);
        git(&source, &["config", "user.email", "kraken@example.invalid"]);
        for name in ["mixed", "deleted", "tracked"] {
            fs::write(source.join(name), b"base\n")?;
        }
        git(&source, &["add", "."]);
        git(&source, &["commit", "-m", "Base"]);
        let commit = git(&source, &["rev-parse", "HEAD"]);
        fs::write(source.join("mixed"), b"staged\n")?;
        fs::write(source.join("binary"), [0, 255, 2])?;
        fs::set_permissions(source.join("binary"), fs::Permissions::from_mode(0o700))?;
        git(&source, &["add", "mixed", "binary"]);
        git(&source, &["rm", "tracked"]);
        fs::write(source.join("mixed"), b"working\n")?;
        fs::remove_file(source.join("deleted"))?;
        fs::write(source.join("selected"), b"chosen\n")?;
        symlink("selected", source.join("link"))?;
        fs::write(source.join("secret"), b"excluded\n")?;
        fs::write(
            source.join("tracked"),
            b"recreated after staging a deletion\n",
        )?;

        let offered = inspect(&source)?;
        assert_eq!(offered.untracked, ["link", "secret", "selected", "tracked"]);
        let before = git(&source, &["status", "--porcelain=v1"]);
        let prepared = prepare(&source, &["selected".into(), "link".into()])?;
        let preview = prepared.preview();
        assert_eq!(preview.branch.as_deref(), Some("refs/heads/work/topic"));
        assert_eq!(preview.commit, commit);
        assert_eq!(preview.staged, ["binary", "mixed", "tracked"]);
        assert_eq!(preview.unstaged, ["deleted", "mixed"]);
        assert_eq!(preview.untracked, ["link", "selected"]);
        let id = prepared.id();
        let mut bytes = Vec::new();
        prepared.write_to(&mut bytes)?;
        let receive = || Destination::open(&parent, "moved");
        assert!(!receive()?.occupied()?);
        let abandoned = parent.join(format!(
            "{STAGING_PREFIX}{}",
            crate::claude_store::new_session_id()?
        ));
        DirBuilder::new().mode(0o700).create(&abandoned)?;
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(abandoned.join(LEASE))?;
        fs::write(abandoned.join("partial-pack"), b"interrupted by owner exit")?;
        let active = PrivateDirectory::new(&parent)?;
        PrivateDirectory::reap(&parent, &open_workspace_directory(&parent)?)?;
        assert!(!abandoned.exists());
        assert!(active.path.exists());
        drop(active);
        assert!(
            receive()?
                .stage(&id, &mut &bytes[..bytes.len() - 1])
                .is_err()
        );
        assert_eq!(fs::read_dir(&parent)?.count(), 0);
        let interrupted = receive()?.stage(&id, &mut bytes.as_slice())?;
        assert!(!parent.join("moved").exists());
        assert_eq!(
            interrupted.publish(|| false).unwrap_err().kind(),
            io::ErrorKind::Interrupted
        );
        assert_eq!(fs::read_dir(&parent)?.count(), 0);

        let colliding = receive()?.stage(&id, &mut bytes.as_slice())?;
        fs::create_dir(parent.join("moved"))?;
        assert_eq!(
            colliding.publish(|| true).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert!(receive()?.occupied()?);
        assert_eq!(fs::read_dir(&parent)?.count(), 1);
        assert_eq!(fs::read_dir(parent.join("moved"))?.count(), 0);
        fs::remove_dir(parent.join("moved"))?;

        let moved = receive()?
            .stage(&id, &mut bytes.as_slice())?
            .publish(|| true)?;
        assert_eq!(fs::metadata(&moved)?.mode() & 0o777, 0o700);
        assert_eq!(inspect(&moved)?, *preview);
        assert_eq!(git(&moved, &["show", ":mixed"]), "staged");
        assert_eq!(fs::read(moved.join("mixed"))?, b"working\n");
        assert_eq!(fs::read(moved.join("binary"))?, [0, 255, 2]);
        assert_ne!(fs::metadata(moved.join("binary"))?.mode() & 0o100, 0);
        assert_eq!(fs::read_link(moved.join("link"))?, Path::new("selected"));
        assert_eq!(fs::read(moved.join("selected"))?, b"chosen\n");
        for omitted in ["secret", "deleted", "tracked"] {
            assert!(!moved.join(omitted).exists());
        }
        assert_eq!(git(&source, &["status", "--porcelain=v1"]), before);
        assert_eq!(
            prepare(&source, &["link".into(), "selected".into()])?.id(),
            id
        );
        fs::write(moved.join("mixed"), b"new destination edit\n")?;
        assert_eq!(
            receive()?.stage(&id, &mut io::empty())?.publish(|| true)?,
            moved
        );
        assert_eq!(fs::read(moved.join("mixed"))?, b"new destination edit\n");
        assert_eq!(fs::read_dir(&parent)?.count(), 1);
        Ok(())
    }
}
