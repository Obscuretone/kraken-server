use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::ffi::OsString;
use std::fs::File;
use std::io::{Read, Result, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

#[path = "git_pull_request.rs"]
mod pull_request;
pub use pull_request::{PullRequestPreview, PullRequestQuery, prepare_pull_request};
#[path = "git_worktree_handoff.rs"]
mod worktree_handoff;
pub use worktree_handoff::{
    WorktreeTransfer, apply as apply_worktree_transfer, prepare as prepare_worktree_transfer,
    primary_checkout,
};
#[path = "git_owner_review.rs"]
mod owner_review;
pub(crate) use owner_review::{owner_review, owner_status};
#[path = "git_workspace_transfer.rs"]
pub mod workspace_transfer;

pub enum WorktreeTransferUpdate {
    Prepared(WorktreeTransfer),
    Applied(PathBuf),
}

const DISPLAY_LIMIT: usize = 80 * 1024;
const REVIEW_FILE_LIMIT: usize = 240;
const CAPTURE_TIMEOUT: Duration = Duration::from_secs(6);
const COMMIT_TIMEOUT: Duration = Duration::from_secs(120);
pub const COMMIT_MESSAGE_LIMIT: usize = 16 * 1024;

pub enum CommitAction {
    Prepare(PathBuf),
    Create {
        preview: CommitPreview,
        message: String,
    },
}

pub enum CommitUpdate {
    Prepared(CommitPreview),
    Created(String),
    Failed(String),
}

#[derive(Clone)]
pub struct CommitPreview {
    pub root: PathBuf,
    pub branch_label: String,
    pub summary: String,
    state: CommitState,
}

#[derive(Clone, PartialEq, Eq)]
struct CommitState {
    branch: Option<String>,
    head: Option<String>,
    tree: String,
}

pub fn commit(action: CommitAction) -> CommitUpdate {
    let result = match action {
        CommitAction::Prepare(workspace) => prepare_commit(&workspace).map(CommitUpdate::Prepared),
        CommitAction::Create { preview, message } => {
            create_commit(&preview, &message).map(CommitUpdate::Created)
        }
    };
    result.unwrap_or_else(|error| CommitUpdate::Failed(error.to_string()))
}

fn prepare_commit(workspace: &Path) -> Result<CommitPreview> {
    let (root, truncated) = capture_output(
        git_command(workspace).args(["rev-parse", "--show-toplevel"]),
        CAPTURE_TIMEOUT,
        false,
    )?;
    if truncated || root.is_empty() {
        return Err(std::io::Error::other(
            "Git could not identify this repository’s root.",
        ));
    }
    let root = PathBuf::from(OsString::from_vec(
        root.strip_suffix(b"\n").unwrap_or(&root).to_vec(),
    ));
    let state = commit_state(&root)?;
    let parent = match &state.head {
        Some(head) => head.clone(),
        None => output(git_command(&root).arg("mktree"), CAPTURE_TIMEOUT)?
            .trim()
            .to_owned(),
    };
    let summary = output(
        git_command(&root).args([
            "diff",
            "--stat=86,56,40",
            "--compact-summary",
            "--no-ext-diff",
            "--no-textconv",
            "--color=never",
            &parent,
            &state.tree,
            "--",
        ]),
        CAPTURE_TIMEOUT,
    )?;
    if summary == "No changes." {
        return Err(std::io::Error::other(
            "Stage changes before creating a commit.",
        ));
    }
    let branch_label = match (&state.branch, &state.head) {
        (Some(branch), _) => branch.strip_prefix("refs/heads/").unwrap_or(branch).into(),
        (None, Some(head)) => format!("Detached HEAD · {}", head.get(..8).unwrap_or(head)),
        _ => return Err(std::io::Error::other("Git did not report a commit target.")),
    };
    Ok(CommitPreview {
        root,
        branch_label,
        summary,
        state,
    })
}

fn commit_state(root: &Path) -> Result<CommitState> {
    let branch = output(
        git_command(root).args(["symbolic-ref", "--quiet", "HEAD"]),
        CAPTURE_TIMEOUT,
    )
    .ok()
    .map(|name| name.trim_end_matches('\n').to_owned());
    let head = output(
        git_command(root).args(["rev-parse", "--verify", "--quiet", "HEAD"]),
        CAPTURE_TIMEOUT,
    )
    .ok()
    .map(|id| id.trim().to_owned());
    let tree = output(git_command(root).arg("write-tree"), CAPTURE_TIMEOUT)
        .map_err(|_| {
            std::io::Error::other(
                "Git could not snapshot the index. Check for conflicts or another Git operation.",
            )
        })?
        .trim()
        .to_owned();
    Ok(CommitState { branch, head, tree })
}

fn create_commit(preview: &CommitPreview, message: &str) -> Result<String> {
    if message.trim().is_empty() || message.len() > COMMIT_MESSAGE_LIMIT || message.contains('\0') {
        return Err(std::io::Error::other(
            "Enter a commit message up to 16 KiB.",
        ));
    }
    if commit_state(&preview.root)? != preview.state {
        return Err(std::io::Error::other(
            "The staged changes or branch changed. Refresh the commit preview.",
        ));
    }
    // The explicit Create Commit action runs Git with the user's configured commit hooks and signing.
    let mut command = repository_git(&preview.root);
    command
        .args(["commit", "--quiet", "--cleanup=whitespace", "--file=-"])
        .env("GIT_EDITOR", ":");
    let result = capture_with_input(
        &mut command,
        COMMIT_TIMEOUT,
        false,
        Some(message.as_bytes()),
    );
    if !result.is_ok_and(|(_, truncated)| !truncated) {
        return Err(std::io::Error::other(
            "Git did not confirm the commit. Refresh before retrying. Check your Git identity, hooks, and signing settings.",
        ));
    }
    let id = output(
        git_command(&preview.root).args(["rev-parse", "--short", "HEAD"]),
        CAPTURE_TIMEOUT,
    )
    .map_err(|_| std::io::Error::other("Git created the commit. Refresh to see the new HEAD."))?;
    Ok(id.trim().to_owned())
}

pub enum GitChange {
    SwitchBranch(String),
    Stage(String),
    Unstage(String),
}

impl GitChange {
    pub fn title(&self) -> &'static str {
        match self {
            Self::SwitchBranch(_) => "Switch Git Branch",
            Self::Stage(_) => "Stage File",
            Self::Unstage(_) => "Unstage File",
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub enum GitView {
    Status,
    Worktrees,
    Branches,
    WorktreeHandoff,
}

impl GitView {
    pub fn title(self) -> &'static str {
        match self {
            Self::Status => "Working tree",
            Self::Worktrees => "Worktrees",
            Self::Branches => "Local branches",
            Self::WorktreeHandoff => "Worktree Handoff Preview",
        }
    }

    fn args(self) -> Option<&'static [&'static str]> {
        Some(match self {
            Self::Status => &["status", "--short", "--branch"],
            Self::Worktrees => &["worktree", "list"],
            Self::Branches => &[
                "branch",
                "--list",
                "--no-color",
                "--format=%(HEAD) %(refname:short)",
            ],
            Self::WorktreeHandoff => return None,
        })
    }
}

pub fn inspect(workspace: &Path, view: GitView) -> Result<String> {
    let Some(args) = view.args() else {
        return worktree_handoff::preview(workspace);
    };
    let mut command = git_command(workspace);
    command.args(args);
    output(&mut command, CAPTURE_TIMEOUT)
}

#[derive(Clone)]
pub struct Worktree {
    pub folder: PathBuf,
    pub branch: Option<String>,
    primary: bool,
}

pub fn other_worktrees(workspace: &Path) -> Result<Vec<Worktree>> {
    let current = worktree_scope(workspace);
    let mut worktrees = registered_worktrees(workspace)?;
    worktrees.retain(|worktree| worktree.folder != current);
    Ok(worktrees)
}

fn registered_worktrees(workspace: &Path) -> Result<Vec<Worktree>> {
    let (bytes, truncated) = capture_output(
        git_command(workspace).args(["worktree", "list", "--porcelain", "-z"]),
        CAPTURE_TIMEOUT,
        false,
    )?;
    if truncated {
        return Err(std::io::Error::other("The Git worktree list is too large to display."));
    }
    let fields: Vec<_> = bytes.split(|&byte| byte == 0).collect();
    let mut worktrees = Vec::new();
    for (index, record) in fields.split(|field| field.is_empty()).enumerate() {
        let Some(path) = record.first().and_then(|field| field.strip_prefix(b"worktree ")) else {
            continue;
        };
        if record.iter().any(|field| {
            *field == b"bare" || *field == b"prunable" || field.starts_with(b"prunable ")
        }) {
            continue;
        }
        let Ok(folder) = Path::new(&OsString::from_vec(path.to_vec())).canonicalize() else {
            continue;
        };
        if folder.to_str().is_none() || !folder.join(".git").exists() {
            continue;
        }
        let branch = record
            .iter()
            .find_map(|field| field.strip_prefix(b"branch refs/heads/"))
            .map(|name| String::from_utf8_lossy(name).into_owned());
        worktrees.push(Worktree { folder, branch, primary: index == 0 });
    }
    Ok(worktrees)
}

pub(crate) fn worktree_scope(workspace: &Path) -> PathBuf {
    let workspace = workspace
        .canonicalize()
        .unwrap_or_else(|_| workspace.to_owned());
    // A linked worktree has its own .git file and index. Resolve the working
    // tree here without running a Git subprocess on the engine thread.
    workspace
        .ancestors()
        .find(|folder| folder.join(".git").exists())
        .map(Path::to_owned)
        .unwrap_or(workspace)
}

#[derive(Clone, Copy, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewScope {
    Unstaged,
    Staged,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewQuery {
    pub workspace: PathBuf,
    pub scope: ReviewScope,
    pub selected: Option<String>,
    pub update_index: Option<IndexUpdate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewed: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum IndexUpdate {
    File,
    Hunk { index: usize, preview: String },
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct ReviewHunk {
    pub offset: usize,
    pub header: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct ReviewFile {
    pub path: String,
    pub status: char,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct ReviewSnapshot {
    pub files: Vec<ReviewFile>,
    pub selected: Option<usize>,
    pub patch: String,
    pub hunks: Vec<ReviewHunk>,
    pub list_limited: bool,
    pub index_update: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewed: Option<String>,
}

#[derive(Clone, Copy)]
struct ReviewSource<'a> {
    workspace: &'a Path,
    directory: Option<&'a File>,
    index: Option<&'a Path>,
}

impl<'a> ReviewSource<'a> {
    fn local(workspace: &'a Path) -> Self {
        Self { workspace, directory: None, index: None }
    }

    fn command(self) -> Command {
        let Some(directory) = self.directory else { return git_command(self.workspace) };
        let mut command = base_git();
        command.args(["-c", "core.hooksPath=/dev/null"]);
        for (name, _) in std::env::vars_os().filter(|(name, _)| name.as_encoded_bytes().starts_with(b"GIT_")) {
            command.env_remove(name);
        }
        command.env("GIT_OPTIONAL_LOCKS", "0").env("GIT_TERMINAL_PROMPT", "0");
        if let Some(index) = self.index {
            command.env("GIT_INDEX_FILE", index);
        }
        let fd = directory.as_raw_fd();
        // Git starts in the exact directory admitted by the workspace owner.
        unsafe {
            command.pre_exec(move || {
                if libc::fchdir(fd) == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) }
            });
        }
        command
    }
}

pub fn review(query: &ReviewQuery) -> Result<ReviewSnapshot> {
    let source = ReviewSource::local(&query.workspace);
    let index_update = if let Some(update) = &query.update_index {
        let file = query
            .selected
            .as_deref()
            .ok_or_else(|| std::io::Error::other("Select a file first."))?;
        Some(match update {
            IndexUpdate::File => {
                let operation = match query.scope {
                    ReviewScope::Staged => GitChange::Unstage(file.into()),
                    ReviewScope::Unstaged => GitChange::Stage(file.into()),
                };
                change(&query.workspace, operation)?
            }
            IndexUpdate::Hunk { index, preview } => apply_hunk(source, query.scope, file, *index, preview)?,
        })
    } else {
        None
    };
    match read_review(source, query, |_| Ok(None)) {
        Ok(mut snapshot) => {
            snapshot.index_update = index_update;
            Ok(snapshot)
        }
        Err(error) => Err(match index_update {
            Some(message) => std::io::Error::other(format!("{message} Refresh failed. {error}")),
            None => error,
        }),
    }
}

fn read_review(
    source: ReviewSource<'_>, query: &ReviewQuery, seal: impl Fn(&ReviewFile) -> Result<Option<String>>,
) -> Result<ReviewSnapshot> {
    let (tracked, mut list_limited) = capture_output(
        review_diff(source, query.scope).args(["--name-status", "-z", "--", "."]),
        CAPTURE_TIMEOUT,
        false,
    )?;
    let mut entries = nul_records(&tracked);
    let mut files = Vec::new();
    while let (Some(status), Some(path)) = (entries.next(), entries.next()) {
        let Some(path) = review_path(path) else {
            list_limited = true;
            continue;
        };
        files.push(ReviewFile {
            path: path.into(),
            status: status.first().map_or('?', |byte| char::from(*byte)),
        });
        if files.len() >= REVIEW_FILE_LIMIT {
            list_limited |= entries.next().is_some() || query.scope == ReviewScope::Unstaged;
            break;
        }
    }
    if query.scope == ReviewScope::Unstaged && files.len() < REVIEW_FILE_LIMIT {
        let (untracked, truncated) = capture_output(
            source.command().args([
                "ls-files",
                "--others",
                "--exclude-standard",
                "-z",
                "--",
                ".",
            ]),
            CAPTURE_TIMEOUT,
            false,
        )?;
        list_limited |= truncated;
        let mut entries = nul_records(&untracked);
        while let Some(path) = entries.next() {
            let Some(path) = review_path(path) else {
                list_limited = true;
                continue;
            };
            files.push(ReviewFile {
                path: path.into(),
                status: '?',
            });
            if files.len() >= REVIEW_FILE_LIMIT {
                list_limited |= entries.next().is_some();
                break;
            }
        }
    }
    let selected = query
        .selected
        .as_ref()
        .and_then(|path| files.iter().position(|file| file.path == *path))
        .or_else(|| (!files.is_empty()).then_some(0));
    let mut hunks = Vec::new();
    let file = selected.map(|index| &files[index]);
    let reviewed = file.map(&seal).transpose()?.flatten();
    let patch = match file {
        Some(file) if file.status == '?' => untracked_diff(source, &file.path),
        Some(file) => {
            tracked_patch(source, query.scope, &file.path).map(|(bytes, truncated)| {
                if file.status == 'M' && !truncated {
                    if let Ok(text) = std::str::from_utf8(&bytes) {
                        hunks = review_hunks(text);
                    }
                }
                display_output(&bytes, truncated)
            })
        }
        None => Ok(String::new()),
    };
    let reviewed = if patch.is_ok() && reviewed.is_some() {
        file.map(seal).transpose()?.flatten().filter(|after| reviewed.as_ref() == Some(after))
    } else {
        None
    };
    let patch = patch.unwrap_or_else(|error| format!("Unable to preview this diff. {error}"));
    let reviewed = reviewed.map(|state| bind_review(&state, &patch));
    Ok(ReviewSnapshot {
        files,
        selected,
        patch,
        hunks,
        list_limited,
        index_update: None,
        reviewed,
    })
}

fn bind_review(state: &str, patch: &str) -> String {
    let mut hash = Sha256::new();
    hash.update(state.as_bytes());
    hash.update(patch.as_bytes());
    format!("{hash:x}", hash = hash.finalize())
}

fn tracked_patch(source: ReviewSource<'_>, scope: ReviewScope, path: &str) -> Result<(Vec<u8>, bool)> {
    capture_output(
        review_diff(source, scope).args([
            "--patch",
            "--full-index",
            "--unified=3",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            "--line-prefix=",
            "--output-indicator-new=+",
            "--output-indicator-old=-",
            "--output-indicator-context= ",
            "--",
            path,
        ]),
        CAPTURE_TIMEOUT,
        false,
    )
}

fn review_hunks(patch: &str) -> Vec<ReviewHunk> {
    if !patch.ends_with('\n') || !patch.starts_with("diff --git ") {
        return Vec::new();
    }
    let mut hunks = Vec::new();
    let mut offset = 0;
    let mut regular_file = false;
    for line in patch.split_inclusive('\n') {
        if hunk_starts(line).is_some() {
            hunks.push(ReviewHunk {
                offset,
                header: line.trim_end_matches('\n').into(),
            });
        } else if hunks.is_empty() {
            if let Some(index) = line.strip_prefix("index ") {
                regular_file = matches!(index.split_whitespace().last(), Some("100644" | "100755"));
            } else if !(line.starts_with("--- ") || line.starts_with("+++ ") || offset == 0) {
                return Vec::new();
            }
        } else if !matches!(line.as_bytes().first(), Some(b' ' | b'+' | b'-' | b'\\')) {
            // One ordinary file patch is the only form accepted for an index update.
            return Vec::new();
        }
        offset += line.len();
    }
    if regular_file { hunks } else { Vec::new() }
}

fn apply_hunk(source: ReviewSource<'_>, scope: ReviewScope, file: &str, index: usize, preview: &str) -> Result<String> {
    if !valid_file_path(file) || preview.len() > DISPLAY_LIMIT {
        return Err(std::io::Error::other(
            "Select a hunk from a complete file preview.",
        ));
    }
    let (patch, truncated) = tracked_patch(source, scope, file)?;
    if truncated || patch != preview.as_bytes() {
        return Err(std::io::Error::other(
            "This file’s diff changed. Refresh before applying a hunk.",
        ));
    }
    let hunks = review_hunks(preview);
    let Some(hunk) = hunks.get(index) else {
        return Err(std::io::Error::other(
            "This diff has no matching editable hunk.",
        ));
    };
    let end = hunks
        .get(index + 1)
        .map_or(preview.len(), |next| next.offset);
    let mut selected = String::with_capacity(hunks[0].offset + end - hunk.offset);
    selected.push_str(&preview[..hunks[0].offset]);
    selected.push_str(&preview[hunk.offset..end]);
    let (prefix, truncated) = capture_output(
        source.command().args(["rev-parse", "--show-prefix"]),
        CAPTURE_TIMEOUT,
        false,
    )?;
    if truncated {
        return Err(std::io::Error::other("The project’s Git path is too long."));
    }
    let prefix = prefix.strip_suffix(b"\n").unwrap_or(&prefix);
    let mut command = source.command();
    command.args([
        "-c",
        "apply.ignoreWhitespace=no",
        "apply",
        "--cached",
        "--whitespace=nowarn",
    ]);
    if scope == ReviewScope::Staged {
        command.arg("--reverse");
    }
    if !prefix.is_empty() {
        let mut directory = b"--directory=".to_vec();
        directory.extend_from_slice(prefix);
        command.arg(OsString::from_vec(directory));
    }
    command.arg("-");
    capture_with_input(
        &mut command,
        CAPTURE_TIMEOUT,
        false,
        Some(selected.as_bytes()),
    )
    .map_err(|_| {
        std::io::Error::other("Git could not apply that hunk to the index. Refresh and try again.")
    })?;
    Ok(format!(
        "{} hunk {}.",
        if scope == ReviewScope::Staged {
            "Unstaged"
        } else {
            "Staged"
        },
        index + 1
    ))
}

fn nul_records(bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    bytes
        .split_inclusive(|byte| *byte == 0)
        .filter_map(|record| record.strip_suffix(&[0]))
}

fn review_path(bytes: &[u8]) -> Option<&str> {
    let path = std::str::from_utf8(bytes).ok()?;
    valid_file_path(path).then_some(path)
}

fn review_diff(source: ReviewSource<'_>, scope: ReviewScope) -> Command {
    let mut command = source.command();
    command.args([
        "--literal-pathspecs",
        "diff",
        "--relative",
        "--no-renames",
        "--no-ext-diff",
        "--no-textconv",
        "--color=never",
    ]);
    if scope == ReviewScope::Staged {
        command.arg("--cached");
    }
    command
}

fn untracked_diff(source: ReviewSource<'_>, file: &str) -> Result<String> {
    let workspace = source.workspace;
    let path = workspace.join(file);
    let kind = path.symlink_metadata()?.file_type();
    if !kind.is_file() && !kind.is_symlink() {
        return Ok("This untracked entry has no file diff.".into());
    }
    // Preview a symlink as a link. A regular file must resolve inside this workspace.
    let root = workspace.canonicalize()?;
    if !path.parent().is_some_and(|parent| {
        parent
            .canonicalize()
            .is_ok_and(|parent| parent.starts_with(&root))
    }) || (kind.is_file() && !path.canonicalize()?.starts_with(&root))
    {
        return Err(std::io::Error::other(
            "The file resolves outside this workspace.",
        ));
    }
    let (bytes, truncated) = capture_output(
        source.command().args([
            "diff",
            "--no-index",
            "--no-ext-diff",
            "--no-textconv",
            "--color=never",
            "--",
            "/dev/null",
            &format!("./{file}"),
        ]),
        CAPTURE_TIMEOUT,
        true,
    )?;
    Ok(display_output(&bytes, truncated))
}

pub fn change(workspace: &Path, change: GitChange) -> Result<String> {
    match change {
        GitChange::SwitchBranch(branch) => switch_branch(workspace, &branch),
        GitChange::Stage(file) => update_index(workspace, &file, true),
        GitChange::Unstage(file) => update_index(workspace, &file, false),
    }
}

fn update_index(workspace: &Path, file: &str, stage: bool) -> Result<String> {
    let relative = Path::new(file);
    if !valid_file_path(file) {
        return Err(std::io::Error::other(
            "Enter a file path relative to this project.",
        ));
    }
    let head_entry = format!("HEAD:./{file}");
    let tracked_in_head = output(
        git_command(workspace).args(["cat-file", "-t", "--", &head_entry]),
        CAPTURE_TIMEOUT,
    )
    .is_ok_and(|kind| kind.trim() == "blob");
    let in_index = || {
        output(
            git_command(workspace).args(["--literal-pathspecs", "ls-files", "-z", "--", file]),
            CAPTURE_TIMEOUT,
        )
        .is_ok_and(|paths| paths.split('\0').any(|path| path == file))
    };
    let current_file = workspace.join(relative).symlink_metadata().ok();
    if current_file.as_ref().is_some_and(|entry| {
        let file_type = entry.file_type();
        !file_type.is_file() && !file_type.is_symlink()
    }) || (current_file.is_none() && !tracked_in_head && !in_index())
    {
        return Err(std::io::Error::other(
            "Choose a single file tracked by Git or present in the project.",
        ));
    }
    let mut command = git_command(workspace);
    command.arg("--literal-pathspecs");
    if stage {
        command.args(["add", "--", file]);
    } else if output(
        git_command(workspace).args(["rev-parse", "--verify", "HEAD"]),
        CAPTURE_TIMEOUT,
    )
    .is_ok()
    {
        command.args(["restore", "--staged", "--", file]);
    } else {
        command.args(["rm", "--cached", "--force", "--ignore-unmatch", "--", file]);
    }
    output(&mut command, CAPTURE_TIMEOUT).map_err(|_| {
        std::io::Error::other(if stage {
            "Git could not stage that file. Check its path and ignore rules."
        } else {
            "Git could not unstage that file. Check its path and index state."
        })
    })?;
    Ok(format!(
        "{} {file}.",
        if stage { "Staged" } else { "Unstaged" }
    ))
}

fn valid_file_path(file: &str) -> bool {
    !file.is_empty()
        && file.len() <= 4096
        && !file.chars().any(char::is_control)
        && Path::new(file).components().all(
            |part| matches!(part, Component::Normal(name) if !name.eq_ignore_ascii_case(".git")),
        )
}

pub fn create_worktree(workspace: &Path, folder: &Path, branch: &str) -> Result<PathBuf> {
    let folder = folder.canonicalize()?;
    let workspace = workspace.canonicalize()?;
    if !folder.is_dir()
        || folder == workspace
        || folder.starts_with(&workspace)
        || folder.read_dir()?.next().is_some()
    {
        return Err(std::io::Error::other(
            "Choose an empty folder outside the current workspace.",
        ));
    }
    let branch = branch.trim();
    if branch.is_empty()
        || branch.len() > 128
        || branch.starts_with('-')
        || branch.chars().any(char::is_control)
    {
        return Err(std::io::Error::other("Enter a valid new branch name."));
    }
    let mut command = git_command(&workspace);
    command
        .env("GIT_LFS_SKIP_SMUDGE", "1")
        .args(["worktree", "add", "-b", branch, "--"])
        .arg(&folder)
        .arg("HEAD");
    output(&mut command, Duration::from_secs(120))?;
    Ok(folder)
}

pub fn switch_branch(workspace: &Path, branch: &str) -> Result<String> {
    let branch = branch.trim();
    if branch.is_empty()
        || branch.len() > 255
        || branch.starts_with('-')
        || branch.starts_with("@{")
        || branch
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return Err(std::io::Error::other("Enter a valid local branch name."));
    }
    output(
        git_command(workspace)
            .env("GIT_LFS_SKIP_SMUDGE", "1")
            .args(["switch", "--no-guess", "--no-recurse-submodules", "--", branch]),
        Duration::from_secs(30),
    ).map_err(|_| std::io::Error::other(
        "Git could not switch branches. Check for conflicting edits, the branch name, or another worktree using it.",
    ))?;
    Ok(format!("Switched to {branch}."))
}

fn git_command(workspace: &Path) -> Command {
    let mut command = repository_git(workspace);
    command.args(["-c", "core.hooksPath=/dev/null"]);
    command
}

fn repository_git(workspace: &Path) -> Command {
    let mut command = base_git();
    command.arg("-C").arg(workspace);
    command
}

fn base_git() -> Command {
    let mut command = Command::new("/usr/bin/git");
    command
        .args(["--no-pager", "-c", "core.fsmonitor=false"])
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env_remove("GIT_EXTERNAL_DIFF")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped());
    command
}

pub(crate) fn managed_file_diff(directory: &Path) -> Result<String> {
    let mut git = base_git();
    git.current_dir(directory).env_clear().args([
        "diff", "--no-index", "--text", "--no-ext-diff", "--no-textconv", "--no-color",
        "--", "before", "after",
    ]);
    let (bytes, truncated) =
        capture_child_bounded(&mut git, CAPTURE_TIMEOUT, true, None, 768 * 1024)?;
    if truncated {
        return Err(std::io::Error::other("The complete file diff is too large to review."));
    }
    String::from_utf8(bytes).map_err(std::io::Error::other)
}

fn output(command: &mut Command, timeout: Duration) -> Result<String> {
    let (bytes, truncated) = capture_output(command, timeout, false)?;
    Ok(display_output(&bytes, truncated))
}

fn capture_output(
    command: &mut Command,
    timeout: Duration,
    allow_difference: bool,
) -> Result<(Vec<u8>, bool)> {
    capture_with_input(command, timeout, allow_difference, None)
}

fn capture_with_input(
    command: &mut Command,
    timeout: Duration,
    allow_difference: bool,
    input: Option<&[u8]>,
) -> Result<(Vec<u8>, bool)> {
    if input.is_some() {
        command.stdin(Stdio::piped());
    }
    capture_child(command, timeout, allow_difference, input)
}

fn capture_child(
    command: &mut Command, timeout: Duration, allow_difference: bool, input: Option<&[u8]>,
) -> Result<(Vec<u8>, bool)> {
    capture_child_bounded(command, timeout, allow_difference, input, DISPLAY_LIMIT)
}

fn capture_child_bounded(
    command: &mut Command, timeout: Duration, allow_difference: bool, input: Option<&[u8]>,
    limit: usize,
) -> Result<(Vec<u8>, bool)> {
    let mut child = command.process_group(0).spawn()?;
    let mut stdout = child.stdout.take().expect("piped Git output");
    let deadline = Instant::now() + timeout;
    thread::scope(|scope| {
        let writer = input
            .zip(child.stdin.take())
            .map(|(input, mut stdin)| scope.spawn(move || stdin.write_all(input)));
        let captured = read_preview(&mut stdout, deadline, limit);
        let status = if matches!(&captured, Ok((_, false))) {
            loop {
                if let Some(status) = child.try_wait()? {
                    break status;
                }
                if Instant::now() >= deadline {
                    // EOF can precede process exit when a hook closes or redirects stdout.
                    unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
                    child.wait()?;
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "Git command timed out.",
                    ));
                }
                thread::sleep(Duration::from_millis(14));
            }
        } else {
            // Kill only the group just created for this Git command, including hooks holding the pipe.
            unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
            child.wait()?
        };
        let (bytes, truncated) = captured?;
        if !truncated && !(status.success() || (allow_difference && status.code() == Some(1))) {
            return Err(std::io::Error::other(
                "Git could not inspect this workspace.",
            ));
        }
        if let Some(writer) = writer {
            writer
                .join()
                .map_err(|_| std::io::Error::other("Unable to send input to Git."))??;
        }
        Ok((bytes, truncated))
    })
}

fn display_output(bytes: &[u8], truncated: bool) -> String {
    let mut output = String::from_utf8_lossy(bytes).into_owned();
    if truncated {
        output.push_str("\n\n… Preview truncated at 80 KiB.");
    } else if output.is_empty() {
        output.push_str("No changes.");
    }
    output
}

fn read_preview(
    stdout: &mut std::process::ChildStdout,
    deadline: Instant,
    limit: usize,
) -> Result<(Vec<u8>, bool)> {
    let fd = stdout.as_raw_fd();
    // The pipe belongs exclusively to this reader. Nonblocking reads make the deadline enforceable.
    if unsafe { libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK) } == -1 {
        return Err(std::io::Error::last_os_error());
    }
    let mut output = Vec::new();
    let mut buffer = [0; 8192];
    loop {
        if Instant::now() > deadline {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "Git preview timed out.",
            ));
        }
        match stdout.read(&mut buffer) {
            Ok(0) => return Ok((output, false)),
            Ok(count) => {
                let remaining = limit - output.len();
                output.extend_from_slice(&buffer[..count.min(remaining)]);
                if count > remaining {
                    return Ok((output, true));
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(14));
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

#[derive(Clone, Copy)]
pub enum DiffLineKind {
    Context,
    Addition,
    Deletion,
    Heading,
}

pub struct DiffLine {
    pub number: Option<usize>,
    pub text: String,
    pub kind: DiffLineKind,
}

pub struct SplitRow {
    pub before: Option<DiffLine>,
    pub after: Option<DiffLine>,
}

#[derive(Clone, Copy)]
pub enum ReviewSide {
    Before,
    After,
}

pub struct ReviewLine {
    pub side: ReviewSide,
    pub number: usize,
    pub excerpt: String,
}

impl ReviewLine {
    fn new(side: ReviewSide, number: usize, text: &str) -> Option<Self> {
        if number == 0 {
            return None;
        }
        let mut chars = text.chars().filter(|ch| !ch.is_control() || *ch == '\t');
        let mut excerpt: String = chars.by_ref().take(320).collect();
        if chars.next().is_some() {
            excerpt.push('…');
        }
        Some(Self {
            side,
            number,
            excerpt,
        })
    }

    pub fn label(&self, scope: ReviewScope) -> String {
        let revision = match (scope, self.side) {
            (ReviewScope::Staged, ReviewSide::Before) => "HEAD",
            (ReviewScope::Unstaged, ReviewSide::After) => "Working tree",
            _ => "Index",
        };
        format!("{revision} line {}", self.number)
    }
}

impl SplitRow {
    pub fn review_line(&self, side: ReviewSide) -> Option<ReviewLine> {
        let line = match side {
            ReviewSide::Before => self.before.as_ref()?,
            ReviewSide::After => self.after.as_ref()?,
        };
        ReviewLine::new(side, line.number?, &line.text)
    }
}

pub fn unified_review_lines(patch: &str, location: usize) -> Vec<ReviewLine> {
    let mut offset = 0;
    let mut position = None;
    for raw in patch.split_inclusive('\n') {
        let end = offset + raw.encode_utf16().count();
        let selected = location >= offset && location < end;
        let line = raw.trim_end_matches(['\n', '\r']);
        if let Some(starts) = hunk_starts(line) {
            position = Some(starts);
            if selected {
                break;
            }
        } else if let Some((before, after)) = position.as_mut() {
            let (old, new) = advance_diff_position(line, before, after);
            if selected {
                let excerpt = line.get(1..).unwrap_or("");
                return [(ReviewSide::After, new), (ReviewSide::Before, old)]
                    .into_iter()
                    .filter_map(|(side, number)| ReviewLine::new(side, number?, excerpt))
                    .collect();
            }
        } else if selected {
            break;
        }
        offset = end;
    }
    Vec::new()
}

fn advance_diff_position(
    line: &str,
    before: &mut usize,
    after: &mut usize,
) -> (Option<usize>, Option<usize>) {
    let old = matches!(line.as_bytes().first(), Some(b' ' | b'-')).then_some(*before);
    let new = matches!(line.as_bytes().first(), Some(b' ' | b'+')).then_some(*after);
    *before = before.saturating_add(usize::from(old.is_some()));
    *after = after.saturating_add(usize::from(new.is_some()));
    (old, new)
}

pub fn split_patch(patch: &str) -> Vec<SplitRow> {
    const ROW_LIMIT: usize = 2500;
    let mut rows = Vec::new();
    let mut deleted = VecDeque::new();
    let mut added = VecDeque::new();
    let mut numbers = None;
    let has_hunks = patch.lines().any(|line| line.starts_with("@@ "));
    let mut limited = false;
    for line in patch.lines() {
        if rows.len() + deleted.len().max(added.len()) >= ROW_LIMIT {
            limited = true;
            break;
        }
        if let Some(starts) = hunk_starts(line) {
            append_replacements(&mut rows, &mut deleted, &mut added);
            rows.push(heading_row(line));
            numbers = Some(starts);
            continue;
        }
        let Some((before, after)) = numbers.as_mut() else {
            if !has_hunks {
                rows.push(heading_row(line));
            }
            continue;
        };
        let body = line.get(1..).unwrap_or("");
        match advance_diff_position(line, before, after) {
            (Some(number), None) => {
                deleted.push_back(numbered_line(number, body, DiffLineKind::Deletion))
            }
            (None, Some(number)) => {
                added.push_back(numbered_line(number, body, DiffLineKind::Addition))
            }
            (Some(before), Some(after)) => {
                append_replacements(&mut rows, &mut deleted, &mut added);
                rows.push(SplitRow {
                    before: Some(numbered_line(before, body, DiffLineKind::Context)),
                    after: Some(numbered_line(after, body, DiffLineKind::Context)),
                });
            }
            _ if !line.is_empty() && !line.starts_with('\\') => {
                append_replacements(&mut rows, &mut deleted, &mut added);
                rows.push(heading_row(line));
            }
            _ => {}
        }
    }
    append_replacements(&mut rows, &mut deleted, &mut added);
    if limited {
        rows.push(heading_row(
            "Split view limited to 2,500 rows. Open Unified for the full preview.",
        ));
    }
    rows
}

fn hunk_starts(line: &str) -> Option<(usize, usize)> {
    let mut fields = line.strip_prefix("@@ ")?.split_whitespace();
    let before = fields
        .next()?
        .strip_prefix('-')?
        .split(',')
        .next()?
        .parse()
        .ok()?;
    let after = fields
        .next()?
        .strip_prefix('+')?
        .split(',')
        .next()?
        .parse()
        .ok()?;
    Some((before, after))
}

fn numbered_line(number: usize, text: &str, kind: DiffLineKind) -> DiffLine {
    DiffLine {
        number: Some(number),
        text: text.into(),
        kind,
    }
}

fn heading_row(text: &str) -> SplitRow {
    SplitRow {
        before: Some(DiffLine {
            number: None,
            text: text.into(),
            kind: DiffLineKind::Heading,
        }),
        after: None,
    }
}

fn append_replacements(
    rows: &mut Vec<SplitRow>,
    deleted: &mut VecDeque<DiffLine>,
    added: &mut VecDeque<DiffLine>,
) {
    while !deleted.is_empty() || !added.is_empty() {
        rows.push(SplitRow {
            before: deleted.pop_front(),
            after: added.pop_front(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::SystemTime;

    fn review_patch(workspace: &Path, scope: ReviewScope) -> String {
        review(&ReviewQuery {
            workspace: workspace.to_owned(),
            scope,
            selected: None,
            update_index: None,
            reviewed: None,
        })
        .unwrap()
        .patch
    }

    struct Scratch(PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn review_selection_is_scoped_and_stages_only_the_chosen_file() {
        let stamp = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let scratch = Scratch(std::env::temp_dir().join(format!(
            "codex-review-selection-{}-{stamp}",
            std::process::id()
        )));
        let workspace = scratch.0.join("nested");
        fs::create_dir_all(&workspace).unwrap();
        output(
            git_command(&scratch.0).args(["init", "-q"]),
            CAPTURE_TIMEOUT,
        )
        .unwrap();
        fs::write(scratch.0.join("outside.md"), "outside project\n").unwrap();
        fs::write(workspace.join("build[1].md"), "staged seed\n").unwrap();
        output(
            git_command(&scratch.0).args(["add", "nested/build[1].md"]),
            CAPTURE_TIMEOUT,
        )
        .unwrap();
        fs::write(workspace.join("build[1].md"), "working change\n").unwrap();
        fs::write(workspace.join("delivery notes.md"), "draft for review\n").unwrap();
        let mut query = ReviewQuery {
            workspace: workspace.clone(),
            scope: ReviewScope::Unstaged,
            selected: Some("delivery notes.md".into()),
            update_index: None,
            reviewed: None,
        };
        let snapshot = review(&query).unwrap();
        assert_eq!(snapshot.files.len(), 2);
        assert_eq!(
            snapshot.files[snapshot.selected.unwrap()].path,
            "delivery notes.md"
        );
        assert!(snapshot.patch.contains("+draft for review"));
        assert!(!snapshot.patch.contains("working change"));
        let rows = split_patch(&snapshot.patch);
        assert_eq!(rows[1].before.as_ref().map(|line| line.text.as_str()), None);
        assert_eq!(rows[1].after.as_ref().unwrap().number, Some(1));

        query.update_index = Some(IndexUpdate::File);
        let snapshot = review(&query).unwrap();
        assert_eq!(snapshot.files.len(), 1);
        assert_eq!(snapshot.files[0].path, "build[1].md");
        query.scope = ReviewScope::Staged;
        query.update_index = None;
        let snapshot = review(&query).unwrap();
        assert_eq!(
            snapshot.files[snapshot.selected.unwrap()].path,
            "delivery notes.md"
        );
        assert!(snapshot.patch.contains("+draft for review"));
        query.update_index = Some(IndexUpdate::File);
        review(&query).unwrap();
        assert_eq!(
            fs::read_to_string(workspace.join("delivery notes.md")).unwrap(),
            "draft for review\n"
        );
    }

    #[test]
    fn stages_and_unstages_a_single_hunk_and_refuses_a_stale_preview() {
        let stamp = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let scratch = Scratch(
            std::env::temp_dir().join(format!("codex-review-hunk-{}-{stamp}", std::process::id())),
        );
        let workspace = scratch.0.join("nested project");
        fs::create_dir_all(&workspace).unwrap();
        output(
            git_command(&scratch.0).args(["init", "-q"]),
            CAPTURE_TIMEOUT,
        )
        .unwrap();
        let file = "module[1] file.txt";
        let path = workspace.join(file);
        let seed: String = (1..=35).map(|n| format!("row {n}\n")).collect();
        fs::write(&path, &seed).unwrap();
        let git =
            |args: &[&str]| output(git_command(&scratch.0).args(args), CAPTURE_TIMEOUT).unwrap();
        git(&["add", "--", "."]);
        git(&[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "--quiet",
            "--no-gpg-sign",
            "-m",
            "Seed text for hunk review",
        ]);
        let working = seed
            .replace("row 2\n", "unselected change\nnew row\n")
            .replace("row 28\n", "selected change\n");
        fs::write(&path, &working).unwrap();
        let mut query = ReviewQuery {
            workspace: workspace.clone(),
            scope: ReviewScope::Unstaged,
            selected: Some(file.into()),
            update_index: None,
            reviewed: None,
        };
        let snapshot = review(&query).unwrap();
        assert_eq!(snapshot.hunks.len(), 2);
        query.update_index = Some(IndexUpdate::Hunk {
            index: 1,
            preview: snapshot.patch,
        });
        let unstaged = review(&query).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), working);
        assert!(
            unstaged.patch.contains("+unselected change")
                && !unstaged.patch.contains("+selected change")
        );
        query.scope = ReviewScope::Staged;
        query.update_index = None;
        let staged = review(&query).unwrap();
        assert!(
            staged.patch.contains("+selected change")
                && !staged.patch.contains("+unselected change")
        );

        let changed = working.replace("unselected change", "later edit");
        fs::write(&path, &changed).unwrap();
        query.scope = ReviewScope::Unstaged;
        query.update_index = Some(IndexUpdate::Hunk {
            index: 0,
            preview: unstaged.patch,
        });
        assert!(
            review(&query)
                .err()
                .unwrap()
                .to_string()
                .contains("diff changed")
        );
        query.scope = ReviewScope::Staged;
        query.update_index = Some(IndexUpdate::Hunk {
            index: 0,
            preview: staged.patch,
        });
        assert!(review(&query).unwrap().files.is_empty());
        assert_eq!(fs::read_to_string(&path).unwrap(), changed);
    }

    #[test]
    fn git_capture_times_out_even_if_stdout_closes_before_exit() {
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", "exec 1>&-; sleep 3"])
            .stdout(Stdio::piped());
        let error = capture_output(&mut command, Duration::from_millis(80), false).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
    }

    #[test]
    fn local_commit_from_a_subfolder_uses_the_reviewed_repo_index_and_hooks() {
        use std::os::unix::fs::PermissionsExt;

        let stamp = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let scratch = Scratch(std::env::temp_dir().join(format!(
            "codex-commit-snapshot-{}-{stamp}",
            std::process::id()
        )));
        let root = &scratch.0;
        let folder = root.join("nested project");
        fs::create_dir_all(&folder).unwrap();
        let git = |args: &[&str]| output(git_command(root).args(args), CAPTURE_TIMEOUT).unwrap();
        git(&["init", "-q", "-b", "fixture-commit"]);
        git(&["config", "user.name", "Fixture"]);
        git(&["config", "user.email", "fixture@example.invalid"]);
        git(&["config", "commit.gpgSign", "false"]);
        git(&["config", "core.hooksPath", ".git/hooks"]);
        let hook = root.join(".git/hooks/pre-commit");
        fs::write(&hook, "#!/bin/sh\nprintf ran > .git/fixture-hook-result\n").unwrap();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o700)).unwrap();
        let staged_file = folder.join("notes.md");
        fs::write(&staged_file, "version staged\n").unwrap();
        fs::write(root.join("outside.txt"), "sibling staged\n").unwrap();
        git(&["add", "--", "."]);
        fs::write(&staged_file, "unstaged version\n").unwrap();
        fs::write(folder.join("untracked.txt"), "untracked data\n").unwrap();

        let preview = prepare_commit(&folder).unwrap();
        assert_eq!(preview.root, root.canonicalize().unwrap());
        assert_eq!(preview.branch_label, "fixture-commit");
        assert!(preview.state.head.is_none());
        assert!(preview.summary.contains("notes.md") && preview.summary.contains("outside.txt"));
        assert!(!preview.summary.contains("untracked.txt"));
        let id = create_commit(&preview, "Review staged files\n\nKeep unstaged edits.").unwrap();
        assert_eq!(id, git(&["rev-parse", "--short", "HEAD"]).trim());
        assert_eq!(
            git(&["show", "HEAD:nested project/notes.md"]),
            "version staged\n"
        );
        assert_eq!(git(&["show", "HEAD:outside.txt"]), "sibling staged\n");
        assert_eq!(
            fs::read_to_string(&staged_file).unwrap(),
            "unstaged version\n"
        );
        assert!(git(&["log", "-1", "--format=%B"]).contains("Keep unstaged edits."));
        assert_eq!(
            fs::read_to_string(root.join(".git/fixture-hook-result")).unwrap(),
            "ran"
        );
        assert!(prepare_commit(root).is_err());
    }

    #[test]
    fn local_commit_refuses_a_stale_index_and_keeps_staging_when_signing_fails() {
        let stamp = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let scratch = Scratch(
            std::env::temp_dir().join(format!("codex-commit-stale-{}-{stamp}", std::process::id())),
        );
        let root = &scratch.0;
        fs::create_dir(root).unwrap();
        let git = |args: &[&str]| output(git_command(root).args(args), CAPTURE_TIMEOUT).unwrap();
        git(&["init", "-q", "-b", "fixture-commit"]);
        git(&["config", "user.name", "Fixture"]);
        git(&["config", "user.email", "fixture@example.invalid"]);
        git(&["config", "commit.gpgSign", "false"]);
        let file = root.join("notes.md");
        fs::write(&file, "first staged snapshot\n").unwrap();
        git(&["add", "--", "notes.md"]);
        let stale = prepare_commit(root).unwrap();
        fs::write(&file, "later staged snapshot\n").unwrap();
        git(&["add", "--", "notes.md"]);
        assert!(
            create_commit(&stale, "Stale draft")
                .unwrap_err()
                .to_string()
                .contains("changed")
        );
        let current = prepare_commit(root).unwrap();
        assert!(current.state.head.is_none());
        git(&["symbolic-ref", "HEAD", "refs/heads/alternate-commit"]);
        assert!(
            create_commit(&current, "Moved branch")
                .unwrap_err()
                .to_string()
                .contains("branch changed")
        );
        git(&["symbolic-ref", "HEAD", "refs/heads/fixture-commit"]);
        git(&["config", "commit.gpgSign", "true"]);
        git(&["config", "gpg.format", "openpgp"]);
        git(&["config", "gpg.program", "/usr/bin/false"]);
        assert!(create_commit(&current, "Signing should fail").is_err());
        assert_eq!(git(&["show", ":notes.md"]), "later staged snapshot\n");
        assert!(prepare_commit(root).unwrap().state.head.is_none());
    }

    #[test]
    fn review_comments_follow_utf16_selection_and_preserve_both_line_numbers() {
        let patch = "diff --git a/file b/file\n@@ -18,2 +27,2 @@\n-old 🪴\n+new 🦀\n both 🧪\n";
        let locate = |needle: &str| {
            let offset = patch.find(needle).unwrap();
            unified_review_lines(patch, patch[..offset].encode_utf16().count())
        };
        let before = locate("old");
        assert_eq!(before.len(), 1);
        assert_eq!(before[0].label(ReviewScope::Staged), "HEAD line 18");
        assert_eq!(before[0].excerpt, "old 🪴");
        let after = locate("new");
        assert_eq!(
            after[0].label(ReviewScope::Unstaged),
            "Working tree line 27"
        );
        let context = locate("both");
        assert_eq!(context.len(), 2);
        assert_eq!(context[0].number, 28);
        assert_eq!(context[1].number, 19);
        assert!(locate("@@").is_empty());
        let rows = split_patch(patch);
        assert_eq!(rows[1].review_line(ReviewSide::Before).unwrap().number, 18);
        assert_eq!(rows[1].review_line(ReviewSide::After).unwrap().number, 27);
        assert!(rows[0].review_line(ReviewSide::Before).is_none());
    }

    #[test]
    fn split_diff_aligns_unequal_replacements_and_restarts_at_each_hunk() {
        let rows = split_patch(
            "@@ -4,4 +8,3 @@\n line\n-old 1\n-old 2\n+new 1\n end\n@@ -20,0 +27 @@\n+insert\n",
        );
        assert_eq!(rows[1].before.as_ref().unwrap().number, Some(4));
        assert_eq!(rows[1].after.as_ref().unwrap().number, Some(8));
        assert_eq!(rows[2].before.as_ref().unwrap().text, "old 1");
        assert_eq!(rows[2].after.as_ref().unwrap().text, "new 1");
        assert!(rows[3].after.is_none());
        assert_eq!(rows[4].before.as_ref().unwrap().number, Some(7));
        assert_eq!(rows[4].after.as_ref().unwrap().number, Some(10));
        assert!(rows[6].before.is_none());
        assert_eq!(rows[6].after.as_ref().unwrap().number, Some(27));
    }

    #[test]
    fn separates_staged_and_unstaged_changes_in_a_disposable_repository() {
        let stamp = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let scratch = Scratch(
            std::env::temp_dir().join(format!("codex-git-preview-{}-{stamp}", std::process::id())),
        );
        fs::create_dir(&scratch.0).unwrap();
        let git = |args: &[&str]| {
            assert!(
                Command::new("/usr/bin/git")
                    .args(["-C"])
                    .arg(&scratch.0)
                    .args(args)
                    .output()
                    .unwrap()
                    .status
                    .success()
            );
        };
        git(&["init", "-q"]);
        let file = scratch.0.join("example.txt");
        fs::write(&file, "staged line\n").unwrap();
        git(&["add", "example.txt"]);
        fs::write(&file, "working line\n").unwrap();
        let staged = review_patch(&scratch.0, ReviewScope::Staged);
        let working = review_patch(&scratch.0, ReviewScope::Unstaged);
        assert!(staged.contains("+staged line") && !staged.contains("working line"));
        assert!(working.contains("+working line"));
        assert!(
            inspect(&scratch.0, GitView::Status)
                .unwrap()
                .contains("AM example.txt")
        );
        assert!(
            inspect(&scratch.0, GitView::Worktrees)
                .unwrap()
                .contains("codex-git-preview")
        );
    }
    #[test]
    fn stage_and_unstage_are_literal_and_preserve_working_files() {
        let stamp = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let scratch = Scratch(
            std::env::temp_dir().join(format!("codex-git-index-{}-{stamp}", std::process::id())),
        );
        fs::create_dir(&scratch.0).unwrap();
        let workspace = &scratch.0;
        output(git_command(workspace).args(["init", "-q"]), CAPTURE_TIMEOUT).unwrap();
        let file = "notes[1].txt";
        let working = workspace.join(file);
        fs::write(&working, "selected note\n").unwrap();
        fs::write(workspace.join("notes1.txt"), "unselected note\n").unwrap();
        assert!(change(workspace, GitChange::Stage("..".into())).is_err());
        change(workspace, GitChange::Stage(file.into())).unwrap();
        let staged = review_patch(workspace, ReviewScope::Staged);
        assert!(staged.contains("selected note") && !staged.contains("unselected note"));
        change(workspace, GitChange::Unstage(file.into())).unwrap();
        assert_eq!(fs::read_to_string(&working).unwrap(), "selected note\n");
        assert_eq!(review_patch(workspace, ReviewScope::Staged), "");
        change(workspace, GitChange::Stage(file.into())).unwrap();
        output(
            git_command(workspace).args([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "--quiet",
                "--no-gpg-sign",
                "-m",
                "Create fixture note",
            ]),
            CAPTURE_TIMEOUT,
        )
        .unwrap();
        fs::remove_file(&working).unwrap();
        change(workspace, GitChange::Stage(file.into())).unwrap();
        assert!(review_patch(workspace, ReviewScope::Staged).contains("deleted file mode"));
        change(workspace, GitChange::Unstage(file.into())).unwrap();
        assert!(!working.exists());
        assert!(review_patch(workspace, ReviewScope::Unstaged).contains("deleted file mode"));
    }

    #[test]
    fn creates_a_separate_worktree_at_a_new_branch() {
        let stamp = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let scratch = Scratch(std::env::temp_dir().join(format!(
            "codex-worktree-fixture-{}-{stamp}",
            std::process::id()
        )));
        fs::create_dir(&scratch.0).unwrap();
        let main = scratch.0.join("main");
        let separate = scratch.0.join("separate café\ncheckout");
        fs::create_dir(&main).unwrap();
        fs::create_dir(&separate).unwrap();
        output(git_command(&main).args(["init", "-q"]), CAPTURE_TIMEOUT).unwrap();
        fs::write(main.join("example.txt"), "original").unwrap();
        output(
            git_command(&main).args(["add", "example.txt"]),
            CAPTURE_TIMEOUT,
        )
        .unwrap();
        output(
            git_command(&main).args([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "--quiet",
                "--no-gpg-sign",
                "-m",
                "Create fixture",
            ]),
            CAPTURE_TIMEOUT,
        )
        .unwrap();
        let worktree = create_worktree(&main, &separate, "fixture/isolation").unwrap();
        let available = other_worktrees(&main).unwrap();
        assert_eq!(available.len(), 1);
        assert_eq!(available[0].folder, worktree);
        assert_eq!(available[0].branch.as_deref(), Some("fixture/isolation"));
        let nested = worktree.join("nested");
        fs::create_dir(&nested).unwrap();
        let available = other_worktrees(&nested).unwrap();
        assert_eq!(available.len(), 1);
        assert_eq!(available[0].folder, main.canonicalize().unwrap());
        assert_eq!(
            fs::read_to_string(worktree.join("example.txt")).unwrap(),
            "original"
        );
        fs::write(worktree.join("example.txt"), "worktree-only").unwrap();
        assert_eq!(
            fs::read_to_string(main.join("example.txt")).unwrap(),
            "original"
        );
        assert!(
            inspect(&worktree, GitView::Status)
                .unwrap()
                .contains("fixture/isolation")
        );
        assert!(create_worktree(&main, &separate, "fixture/blocked").is_err());
        assert!(switch_branch(&main, "fixture/isolation").is_err());
        assert!(
            inspect(&main, GitView::Branches)
                .unwrap()
                .contains("fixture/isolation")
        );
        output(
            git_command(&main).args(["branch", "fixture/switch"]),
            CAPTURE_TIMEOUT,
        )
        .unwrap();
        let initial_branch = output(
            git_command(&main).args(["branch", "--show-current"]),
            CAPTURE_TIMEOUT,
        )
        .unwrap();
        switch_branch(&main, "fixture/switch").unwrap();
        fs::write(main.join("example.txt"), "branch change").unwrap();
        output(
            git_command(&main).args(["add", "example.txt"]),
            CAPTURE_TIMEOUT,
        )
        .unwrap();
        output(
            git_command(&main).args([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "--quiet",
                "--no-gpg-sign",
                "-m",
                "Change on branch",
            ]),
            CAPTURE_TIMEOUT,
        )
        .unwrap();
        fs::write(main.join("example.txt"), "dirty work must survive").unwrap();
        assert!(switch_branch(&main, initial_branch.trim()).is_err());
        assert_eq!(
            fs::read_to_string(main.join("example.txt")).unwrap(),
            "dirty work must survive"
        );
        assert!(
            inspect(&main, GitView::Branches)
                .unwrap()
                .contains("* fixture/switch")
        );
        let detached = scratch.0.join("detached");
        output(
            git_command(&main)
                .args(["worktree", "add", "--detach", "--"])
                .arg(&detached)
                .arg("HEAD"),
            CAPTURE_TIMEOUT,
        )
        .unwrap();
        fs::rename(worktree, scratch.0.join("relocated before refresh")).unwrap();
        let available = other_worktrees(&main).unwrap();
        assert_eq!(available.len(), 1);
        assert_eq!(available[0].folder, detached.canonicalize().unwrap());
        assert!(available[0].branch.is_none());
    }
}
