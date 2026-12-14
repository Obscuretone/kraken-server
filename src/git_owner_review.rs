use super::*;
use crate::workspace_file::{open_entry, open_workspace_directory};
use sha2::{Digest, Sha256};
use std::ffi::CString;
use std::fs::{self, OpenOptions};
use std::io;
use std::mem::MaybeUninit;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};

const STALE: &str = "The reviewed Git state changed. Refresh before updating the index.";

pub(crate) fn owner_status(workspace: &Path) -> Result<String> {
    let repo = Repository::open(workspace)?;
    output(
        repo.source()
            .command()
            .args(["status", "--short", "--branch", "--", "."]),
        CAPTURE_TIMEOUT,
    )
}

pub(crate) fn owner_review(
    query: &ReviewQuery,
    inspection: bool,
    connected: impl Fn() -> bool,
) -> Result<ReviewSnapshot> {
    let repo = Repository::open(&query.workspace)?;
    let index_update = if let Some(update) = &query.update_index {
        let path = query
            .selected
            .as_deref()
            .filter(|path| valid_file_path(path))
            .ok_or_else(|| io::Error::other("Select an in-workspace file to update."))?;
        let stamp = query
            .reviewed
            .as_deref()
            .ok_or_else(|| io::Error::other(STALE))?;
        Some(repo.update_index(query.scope, path, stamp, update, inspection, connected)?)
    } else {
        None
    };
    match read_review(repo.source(), query, |file| {
        match repo.state(query.scope, &file.path) {
            Ok(state) => Ok(Some(state.stamp()?)),
            // Keep readable diffs available when an entry cannot safely be updated.
            Err(_) => Ok(None),
        }
    }) {
        Ok(mut snapshot) => {
            if inspection && !complete_text_diff(&snapshot.patch) {
                snapshot.reviewed = None;
            }
            snapshot.index_update = index_update;
            Ok(snapshot)
        }
        Err(error) => Err(match index_update {
            Some(message) => io::Error::other(format!("{message} Refresh failed. {error}")),
            None => error,
        }),
    }
}

fn complete_text_diff(patch: &str) -> bool {
    patch.starts_with("diff --git ")
        && patch.ends_with('\n')
        && !patch.chars().any(|value| value == '\u{fffd}'
            || (value.is_control() && !matches!(value, '\t' | '\n' | '\r')))
        && !patch.lines().any(|line| line.starts_with("Binary files ")
            || line.starts_with("GIT binary patch") || line.starts_with("Submodule "))
}

struct Repository<'a> {
    workspace: &'a Path,
    directory: File,
    root: PathBuf,
    git_dir: PathBuf,
    identity: [u64; 4],
}

impl<'a> Repository<'a> {
    fn open(workspace: &'a Path) -> Result<Self> {
        let directory = open_workspace_directory(workspace)?;
        let git = ReviewSource {
            workspace,
            directory: Some(&directory),
            index: None,
        };
        let root = git_path(git, "--show-toplevel")?;
        let git_dir = git_path(git, "--absolute-git-dir")?.canonicalize()?;
        if !workspace.starts_with(&root) || root.canonicalize()? != root {
            return Err(io::Error::other(
                "Git reported a repository outside the owner workspace.",
            ));
        }
        let worktree_stat = fs::metadata(&root)?;
        let git_stat = fs::metadata(&git_dir)?;
        let identity = [
            worktree_stat.dev(),
            worktree_stat.ino(),
            git_stat.dev(),
            git_stat.ino(),
        ];
        Ok(Self {
            workspace,
            directory,
            root,
            git_dir,
            identity,
        })
    }

    fn source(&self) -> ReviewSource<'_> {
        ReviewSource {
            workspace: self.workspace,
            directory: Some(&self.directory),
            index: None,
        }
    }

    fn state<'b>(&'b self, scope: ReviewScope, path: &'b str) -> Result<FileState<'b>> {
        if !valid_file_path(path) {
            return Err(io::Error::other("Choose a path inside this workspace."));
        }
        let git = self.source();
        let head = git_value(
            git.command()
                .args(["rev-parse", "--verify", "--quiet", "HEAD"]),
        )
        .ok();
        let branch = git_value(git.command().args(["symbolic-ref", "--quiet", "HEAD"])).ok();
        let index = index_record(git, path)?;
        let worktree = if scope == ReviewScope::Unstaged {
            read_worktree(git, path, &index)?
        } else {
            // A staged change can be unstaged while its working copy is edited independently.
            let parent = Path::new(path).parent().unwrap_or_else(|| Path::new(""));
            scoped_parent(self.workspace, parent)?;
            None
        };
        Ok(FileState {
            workspace: self.workspace,
            root: &self.root,
            git_dir: &self.git_dir,
            identity: self.identity,
            head,
            branch,
            scope,
            path,
            index,
            worktree,
        })
    }

    fn update_index(
        &self,
        scope: ReviewScope,
        path: &str,
        stamp: &str,
        update: &IndexUpdate,
        inspection: bool,
        connected: impl Fn() -> bool,
    ) -> Result<String> {
        if !connected() {
            return Err(io::Error::other(
                "The remote viewer disconnected before updating Git.",
            ));
        }
        let mut transaction = IndexTransaction::begin(&self.git_dir)?;
        // The live index is held while Git edits a private copy. Concurrent changes to other
        // files that finished before the lock was acquired are already in that copy.
        let observed = self.state(scope, path)?;
        let state = observed.stamp()?;
        let patch = if scope == ReviewScope::Unstaged && observed.index.is_empty() {
            untracked_diff(self.source(), path)?
        } else {
            let (patch, truncated) = tracked_patch(self.source(), scope, path)?;
            display_output(&patch, truncated)
        };
        if inspection && !complete_text_diff(&patch) {
            return Err(io::Error::other("Managed Git changes require a complete text diff."));
        }
        if bind_review(&state, &patch) != stamp {
            return Err(io::Error::other(STALE));
        }
        let scratch = ReviewSource {
            index: Some(&transaction.scratch),
            ..self.source()
        };
        let result = match update {
            IndexUpdate::File => update_file(scratch, &observed)?,
            IndexUpdate::Hunk { index, preview } => {
                apply_hunk(scratch, scope, path, *index, preview)?
            }
        };
        transaction.prepare()?;
        let actual = Repository::open(self.workspace)?;
        if actual.state(scope, path)?.stamp()? != state {
            return Err(io::Error::other(STALE));
        }
        if !connected() {
            return Err(io::Error::other(
                "The remote viewer disconnected before updating Git.",
            ));
        }
        transaction.publish()?;
        Ok(result)
    }
}

#[derive(Serialize)]
struct FileState<'a> {
    workspace: &'a Path,
    root: &'a Path,
    git_dir: &'a Path,
    identity: [u64; 4],
    head: Option<String>,
    branch: Option<String>,
    scope: ReviewScope,
    path: &'a str,
    index: Vec<u8>,
    worktree: Option<GitBlob>,
}

impl FileState<'_> {
    fn stamp(&self) -> Result<String> {
        let bytes = serde_json::to_vec(self)?;
        Ok(format!("{:x}", Sha256::digest(bytes)))
    }
}

#[derive(PartialEq, Eq, Serialize)]
struct GitBlob {
    mode: String,
    object: String,
}

fn git_bytes(command: &mut Command) -> Result<Vec<u8>> {
    let (bytes, truncated) = capture_output(command, CAPTURE_TIMEOUT, false)?;
    if truncated {
        return Err(io::Error::other("Git returned more data than expected."));
    }
    Ok(bytes)
}

fn git_value(command: &mut Command) -> Result<String> {
    let bytes = git_bytes(command)?;
    String::from_utf8(bytes.strip_suffix(b"\n").unwrap_or(&bytes).to_vec())
        .map_err(|_| io::Error::other("Git returned invalid repository metadata."))
}

fn git_path(git: ReviewSource<'_>, flag: &str) -> Result<PathBuf> {
    let path = PathBuf::from(git_value(git.command().args(["rev-parse", flag]))?);
    if !path.is_absolute() {
        return Err(io::Error::other("Git returned an invalid repository path."));
    }
    Ok(path)
}

fn index_record(git: ReviewSource<'_>, path: &str) -> Result<Vec<u8>> {
    git_bytes(git.command().args([
        "--literal-pathspecs",
        "ls-files",
        "--stage",
        "-z",
        "--",
        path,
    ]))
}

fn index_blob(record: &[u8]) -> Option<GitBlob> {
    let entry = record.strip_suffix(&[0])?;
    if entry.contains(&0) {
        return None;
    }
    let entry = entry.split(|byte| *byte == b'\t').next()?;
    let mut fields = std::str::from_utf8(entry).ok()?.split(' ');
    let mode = fields.next()?;
    let object = fields.next()?;
    (fields.next() == Some("0")).then(|| GitBlob {
        mode: mode.into(),
        object: object.into(),
    })
}

fn scoped_parent(workspace: &Path, parent: &Path) -> Result<Option<File>> {
    match open_workspace_directory(&workspace.join(parent)) {
        Ok(directory) => Ok(Some(directory)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(io::Error::other(
            "The file path leaves the selected workspace.",
        )),
    }
}

fn read_worktree(git: ReviewSource<'_>, path: &str, index: &[u8]) -> Result<Option<GitBlob>> {
    let relative = Path::new(path);
    let parent = relative.parent().unwrap_or_else(|| Path::new(""));
    let Some(directory) = scoped_parent(git.workspace, parent)? else {
        return Ok(None);
    };
    let name = relative
        .file_name()
        .ok_or_else(|| io::Error::other("Choose a regular file."))?;
    let leaf = CString::new(name.as_bytes())?;
    let mut stat = MaybeUninit::<libc::stat>::uninit();
    if unsafe {
        libc::fstatat(
            directory.as_raw_fd(),
            leaf.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } < 0
    {
        let error = io::Error::last_os_error();
        return if error.kind() == io::ErrorKind::NotFound {
            Ok(None)
        } else {
            Err(error)
        };
    }
    let stat = unsafe { stat.assume_init() };
    let (mode, object) = match stat.st_mode & libc::S_IFMT {
        libc::S_IFREG => {
            let file = open_entry(&directory, name, libc::O_NONBLOCK)?;
            let metadata = file.metadata()?;
            if !metadata.is_file() {
                return Err(io::Error::other(STALE));
            }
            let filemode = git_value(git.command().args([
                "config",
                "--type=bool",
                "--default=true",
                "--get",
                "core.filemode",
            ]))
            .is_ok_and(|value| value == "true");
            let executable = if filemode {
                metadata.mode() & u32::from(libc::S_IXUSR) != 0
            } else {
                index_blob(index).is_some_and(|blob| blob.mode == "100755")
            };
            let (bytes, capped) = capture_child(
                git.command()
                    .args(["hash-object", &format!("--path={path}"), "--stdin"])
                    .stdin(file),
                CAPTURE_TIMEOUT,
                false,
                None,
            )?;
            (
                if executable { "100755" } else { "100644" },
                object_name(&bytes, capped)?,
            )
        }
        libc::S_IFLNK => {
            let mut target = [0_u8; 4096];
            let count = unsafe {
                libc::readlinkat(
                    directory.as_raw_fd(),
                    leaf.as_ptr(),
                    target.as_mut_ptr().cast(),
                    target.len(),
                )
            };
            if count < 0 {
                return Err(io::Error::last_os_error());
            }
            if count as usize == target.len() {
                return Err(io::Error::other("The symbolic link is too long."));
            }
            let (bytes, capped) = capture_with_input(
                git.command().args(["hash-object", "--stdin"]),
                CAPTURE_TIMEOUT,
                false,
                Some(&target[..count as usize]),
            )?;
            ("120000", object_name(&bytes, capped)?)
        }
        _ => return Err(io::Error::other("Choose a single file to update.")),
    };
    Ok(Some(GitBlob {
        mode: mode.into(),
        object,
    }))
}

fn object_name(bytes: &[u8], capped: bool) -> Result<String> {
    let name = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    if capped || !matches!(name.len(), 40 | 64) || !name.iter().all(u8::is_ascii_hexdigit) {
        return Err(io::Error::other(
            "Git could not identify the reviewed file contents.",
        ));
    }
    Ok(String::from_utf8_lossy(name).into_owned())
}

fn update_file(git: ReviewSource<'_>, before: &FileState<'_>) -> Result<String> {
    let mut command = git.command();
    command.arg("--literal-pathspecs");
    match (before.scope, &before.head) {
        (ReviewScope::Unstaged, _) => command.args(["add", "--"]),
        (ReviewScope::Staged, Some(head)) => command.args(["reset", head, "--"]),
        (ReviewScope::Staged, None) => {
            command.args(["rm", "--cached", "--force", "--ignore-unmatch", "--"])
        }
    };
    output(command.arg(before.path), CAPTURE_TIMEOUT)?;
    if before.scope == ReviewScope::Unstaged {
        let updated = index_record(git, before.path)?;
        let expected = match &before.worktree {
            Some(blob) => index_blob(&updated).as_ref() == Some(blob),
            None => updated.is_empty(),
        };
        if !expected {
            return Err(io::Error::other(STALE));
        }
    }
    Ok(format!(
        "{} {}.",
        if before.scope == ReviewScope::Staged {
            "Unstaged"
        } else {
            "Staged"
        },
        before.path
    ))
}

struct IndexTransaction {
    index: PathBuf,
    lock: PathBuf,
    file: File,
    temporary: Option<PathBuf>,
    scratch: PathBuf,
    published: bool,
}

impl IndexTransaction {
    fn begin(git_dir: &Path) -> Result<Self> {
        let index = git_dir.join("index");
        let lock = git_dir.join("index.lock");
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&lock)
            .map_err(|error| {
                if error.kind() == io::ErrorKind::AlreadyExists {
                    io::Error::other(
                        "Git is updating this repository’s index. Refresh before trying again.",
                    )
                } else {
                    error
                }
            })?;
        let mut guard = Self {
            index,
            lock,
            file,
            temporary: None,
            scratch: PathBuf::new(),
            published: false,
        };
        let temporary = git_dir.join(format!(
            ".kraken-index-{}",
            crate::claude_store::new_session_id()?
        ));
        fs::DirBuilder::new().mode(0o700).create(&temporary)?;
        guard.scratch = temporary.join("index");
        guard.temporary = Some(temporary);
        match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&guard.index)
        {
            Ok(mut existing) if existing.metadata()?.is_file() => {
                let mut scratch = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&guard.scratch)?;
                io::copy(&mut existing, &mut scratch)?;
                guard
                    .file
                    .set_permissions(existing.metadata()?.permissions())?;
            }
            Ok(_) => return Err(io::Error::other("Git reported an invalid index file.")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        Ok(guard)
    }

    fn prepare(&mut self) -> Result<()> {
        io::copy(&mut File::open(&self.scratch)?, &mut self.file)?;
        self.file.sync_all()
    }

    fn publish(&mut self) -> Result<()> {
        fs::rename(&self.lock, &self.index)?;
        self.published = true;
        Ok(())
    }
}

impl Drop for IndexTransaction {
    fn drop(&mut self) {
        if !self.published {
            let _ = fs::remove_file(&self.lock);
        }
        if let Some(temporary) = &self.temporary {
            let _ = fs::remove_dir_all(temporary);
        }
    }
}
