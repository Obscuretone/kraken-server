use super::{CAPTURE_TIMEOUT, Worktree, capture_output, git_command, output, registered_worktrees};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{Error, Result};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

const TRANSFER_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Default, PartialEq, Eq)]
struct FileChanges {
    committed: bool,
    staged: bool,
    unstaged: bool,
    untracked: bool,
}

struct CheckoutChanges {
    head: String,
    files: BTreeMap<PathBuf, FileChanges>,
    busy: bool,
    unresolved: bool,
}

struct Handoff {
    source: Worktree,
    destination: Worktree,
    source_state: CheckoutChanges,
    destination_state: CheckoutChanges,
    base: String,
}

pub struct WorktreeTransfer {
    handoff: Handoff,
    scratch: TransferDirectory,
    pub summary: String,
}

struct TransferDirectory {
    path: PathBuf,
    keep: bool,
}

impl Drop for TransferDirectory {
    fn drop(&mut self) {
        if !self.keep {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

impl WorktreeTransfer {
    pub fn source(&self) -> &Path {
        &self.handoff.source.folder
    }

    pub fn destination(&self) -> &Path {
        &self.handoff.destination.folder
    }
}

pub(super) fn preview(workspace: &Path) -> Result<String> {
    Ok(describe(&discover(workspace)?))
}

pub fn primary_checkout(workspace: &Path) -> Result<PathBuf> {
    let (_, destination) = linked_and_primary(workspace)?;
    Ok(destination.folder)
}

fn linked_and_primary(workspace: &Path) -> Result<(Worktree, Worktree)> {
    let source_root = git_path(workspace, &["--show-toplevel"])?.canonicalize()?;
    let worktrees = registered_worktrees(&source_root)?;
    let source = worktrees
        .iter()
        .find(|worktree| worktree.folder == source_root && !worktree.primary)
        .ok_or_else(|| Error::other("Open a linked worktree to use the primary checkout handoff."))?;
    let destination = worktrees
        .iter()
        .find(|worktree| worktree.primary)
        .ok_or_else(|| Error::other("Git could not find a usable primary checkout."))?;
    let common = git_path(&source.folder, &["--git-common-dir"])?.canonicalize()?;
    if git_path(&destination.folder, &["--git-common-dir"])?.canonicalize()? != common {
        return Err(Error::other(
            "The primary checkout is no longer part of this repository.",
        ));
    }
    Ok((source.clone(), destination.clone()))
}

fn discover(workspace: &Path) -> Result<Handoff> {
    let (source, destination) = linked_and_primary(workspace)?;
    let source_head = head(&source.folder)?;
    let destination_head = head(&destination.folder)?;
    let base = output(
        git_command(&source.folder).args(["merge-base", &source_head, &destination_head]),
        CAPTURE_TIMEOUT,
    )
    .map_err(|_| Error::other("Git could not find a common commit for these checkouts."))?;
    let base = base.trim_end().to_owned();
    let source_state = changes(&source.folder, source_head, &base)?;
    let destination_state = changes(&destination.folder, destination_head, &base)?;
    Ok(Handoff {
        source,
        destination,
        source_state,
        destination_state,
        base,
    })
}

fn describe(handoff: &Handoff) -> String {
    let Handoff {
        source,
        destination,
        source_state,
        destination_state,
        ..
    } = handoff;
    let destination_edits = local_edits(destination_state);
    let destination_commits: BTreeSet<_> = destination_state
        .files
        .iter()
        .filter(|(_, file)| file.committed)
        .map(|(path, _)| path.as_path())
        .collect();

    let mut text = String::new();
    describe_checkout(&mut text, "Source worktree", source, source_state);
    describe_checkout(
        &mut text,
        "Primary checkout",
        destination,
        destination_state,
    );
    let _ = writeln!(text, "\nSource changes");
    if source_state.files.is_empty() {
        let _ = writeln!(text, "No changes since the common commit.");
    }
    for (path, file) in &source_state.files {
        let flags = [
            (file.committed, "committed"),
            (file.staged, "staged"),
            (file.unstaged, "unstaged"),
            (file.untracked, "untracked"),
        ]
        .into_iter()
        .filter_map(|(present, name)| present.then_some(name))
        .collect::<Vec<_>>()
        .join(", ");
        let _ = write!(text, "{}  ({flags})", display_path(path));
        if overlaps(path, &destination_edits) {
            let _ = write!(text, "  · overlaps local edits");
        } else if overlaps(path, &destination_commits) {
            let _ = write!(text, "  · changed in both branches");
        }
        text.push('\n');
    }
    text
}

fn local_edits(state: &CheckoutChanges) -> BTreeSet<&Path> {
    state
        .files
        .iter()
        .filter(|(_, file)| file.staged || file.unstaged || file.untracked)
        .map(|(path, _)| path.as_path())
        .collect()
}

fn check_transfer(handoff: &Handoff) -> Result<()> {
    if handoff.source_state.busy
        || handoff.destination_state.busy
        || handoff.source_state.unresolved
        || handoff.destination_state.unresolved
    {
        return Err(Error::other(
            "Finish the Git operation and resolve index conflicts in both checkouts first.",
        ));
    }
    let dirty = local_edits(&handoff.destination_state);
    if let Some(path) = handoff
        .source_state
        .files
        .keys()
        .find(|path| overlaps(path, &dirty))
    {
        return Err(Error::other(format!(
            "The primary checkout has overlapping local edits at {}.",
            display_path(path)
        )));
    }
    Ok(())
}

pub fn prepare(workspace: &Path) -> Result<WorktreeTransfer> {
    let handoff = discover(workspace)?;
    check_transfer(&handoff)?;
    let git_dir = git_path(&handoff.destination.folder, &["--absolute-git-dir"])?.canonicalize()?;
    let stamp = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_err(Error::other)?
        .as_nanos();
    let temp = git_dir.join(format!("kraken-handoff-{}-{stamp}", std::process::id()));
    fs::DirBuilder::new().mode(0o700).create(&temp)?;
    let scratch = TransferDirectory {
        path: temp,
        keep: false,
    };
    let patch = scratch.path.join("changes.patch");
    snapshot_patch(&handoff, &scratch.path, &patch)?;
    if fs::metadata(&patch)?.len() == 0 {
        return Err(Error::other("There are no worktree changes to stage."));
    }
    git_apply(&handoff.destination.folder, &patch, Some(&scratch.path)).map_err(|_| {
        Error::other("Git could not apply these changes cleanly to the primary checkout.")
    })?;
    let summary = describe(&handoff);
    Ok(WorktreeTransfer {
        handoff,
        scratch,
        summary,
    })
}

pub fn apply(transfer: WorktreeTransfer) -> Result<PathBuf> {
    apply_with(transfer, |destination, patch| {
        git_apply(destination, patch, None)
    })
}

fn apply_with(
    mut transfer: WorktreeTransfer,
    write_patch: impl FnOnce(&Path, &Path) -> Result<()>,
) -> Result<PathBuf> {
    let _lock = lock_transfer(transfer.destination())?;
    let observed = discover(transfer.source())?;
    check_transfer(&observed)?;
    let planned = &transfer.handoff;
    if observed.source.folder != planned.source.folder
        || observed.destination.folder != planned.destination.folder
        || observed.source.branch != planned.source.branch
        || observed.destination.branch != planned.destination.branch
        || observed.source_state.head != planned.source_state.head
        || observed.destination_state.head != planned.destination_state.head
        || observed.source_state.files != planned.source_state.files
    {
        return Err(Error::other(
            "The worktree or primary checkout changed. Preview the handoff again.",
        ));
    }
    let patch = transfer.scratch.path.join("changes.patch");
    let current = transfer.scratch.path.join("recheck.patch");
    snapshot_patch(&observed, &transfer.scratch.path, &current)?;
    if patch_id(transfer.source(), &patch)? != patch_id(transfer.source(), &current)? {
        return Err(Error::other(
            "The worktree edits changed. Preview the handoff again.",
        ));
    }
    git_apply(transfer.destination(), &patch, Some(&transfer.scratch.path)).map_err(|_| {
        Error::other("Git can no longer apply these changes cleanly to the primary checkout.")
    })?;

    // Retain the exact patch if Git is interrupted after it begins updating files.
    // The source checkout remains the recovery copy of the original edits and index.
    let receipt = transfer.scratch.path.join("destination.txt");
    fs::write(
        &receipt,
        format!(
            "Source: {}\nPrimary checkout: {}\nOriginal primary HEAD: {}\n",
            transfer.source().display(),
            transfer.destination().display(),
            planned.destination_state.head,
        ),
    )?;
    File::open(&patch)?.sync_all()?;
    File::open(receipt)?.sync_all()?;
    File::open(&transfer.scratch.path)?.sync_all()?;
    transfer.scratch.keep = true;
    let destination = observed.destination.folder;
    match write_patch(&destination, &patch) {
        Ok(()) => {
            transfer.scratch.keep = false;
            Ok(destination)
        }
        Err(error) => Err(Error::other(format!(
            "{error} Check the primary checkout before retrying. The original worktree and recovery patch at {} are available.",
            patch.display(),
        ))),
    }
}

fn lock_transfer(destination: &Path) -> Result<File> {
    let lock =
        git_path(destination, &["--absolute-git-dir"])?.join("kraken-worktree-transfer.lock");
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(lock)?;
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == -1 {
        let error = Error::last_os_error();
        if error.kind() == std::io::ErrorKind::WouldBlock {
            return Err(Error::other(
                "Another worktree transfer is staging changes in this checkout.",
            ));
        }
        return Err(error);
    }
    Ok(file)
}

fn snapshot_patch(handoff: &Handoff, scratch: &Path, patch: &Path) -> Result<()> {
    let workspace = &handoff.source.folder;
    check_gitlinks(git_command(workspace).args([
        "-c",
        "diff.autoRefreshIndex=false",
        "diff",
        "--raw",
        "-z",
        "--no-renames",
        "--ignore-submodules=none",
        "--",
    ]))?;
    let index = scratch.join("index");
    match fs::copy(git_path(workspace, &["--git-path", "index"])?, &index) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(Error::other(
                "Git could not read the source checkout index.",
            ));
        }
        Err(error) => return Err(error),
    }
    let objects = scratch.join("objects");
    fs::create_dir_all(&objects)?;
    let original_objects = git_path(workspace, &["--git-path", "objects"])?;
    // For Git's alternates list, quote each path byte so colons and newlines are literal.
    let mut alternate = String::from("\"");
    for byte in original_objects.as_os_str().as_bytes() {
        let _ = write!(alternate, "\\{byte:03o}");
    }
    alternate.push('"');
    let command = || -> Command {
        let mut command = git_command(workspace);
        command
            .args(["-c", "core.splitIndex=false", "-c", "core.fsmonitor=false"])
            .env("GIT_INDEX_FILE", &index)
            .env("GIT_OBJECT_DIRECTORY", &objects)
            .env("GIT_ALTERNATE_OBJECT_DIRECTORIES", &alternate);
        command
    };
    output(
        command().args(["add", "--all", "--", "."]),
        TRANSFER_TIMEOUT,
    )?;
    check_gitlinks(command().args([
        "diff",
        "--cached",
        "--raw",
        "-z",
        "--no-renames",
        &handoff.base,
        "--",
    ]))?;
    output(
        command()
            .args([
                "diff",
                "--cached",
                "--binary",
                "--full-index",
                "--no-ext-diff",
                "--no-textconv",
                "--no-renames",
                "--src-prefix=a/",
                "--dst-prefix=b/",
            ])
            .arg("--output")
            .arg(patch)
            .arg(&handoff.base)
            .arg("--"),
        TRANSFER_TIMEOUT,
    )?;
    Ok(())
}

fn check_gitlinks(command: &mut Command) -> Result<()> {
    let (bytes, truncated) = capture_output(command, TRANSFER_TIMEOUT, false)?;
    if truncated {
        return Err(Error::other(
            "There are too many changed paths to stage from this worktree.",
        ));
    }
    let gitlinks = bytes.split(|&byte| byte == 0).step_by(2).any(|header| {
        let mut fields = header.split(|&byte| byte == b' ');
        fields.next() == Some(b":160000") || fields.next() == Some(b"160000")
    });
    if gitlinks {
        return Err(Error::other(
            "This transfer contains Git submodule changes. Review those changes separately.",
        ));
    }
    Ok(())
}

fn patch_id(workspace: &Path, patch: &Path) -> Result<String> {
    output(
        git_command(workspace)
            .args(["hash-object", "--no-filters", "--"])
            .arg(patch),
        TRANSFER_TIMEOUT,
    )
}

fn git_apply(workspace: &Path, patch: &Path, check_in: Option<&Path>) -> Result<()> {
    let index = if let Some(scratch) = check_in {
        // Git may refresh index metadata even when it only checks a patch.
        let index = scratch.join("destination-index");
        fs::copy(git_path(workspace, &["--git-path", "index"])?, &index)?;
        Some(index)
    } else {
        None
    };
    let git = || {
        let mut command = git_command(workspace);
        if let Some(index) = &index {
            command
                .args(["-c", "core.splitIndex=false"])
                .env("GIT_INDEX_FILE", index);
        }
        command
    };
    // Exit 1 can mean unrelated worktree files remain dirty. Refreshing only
    // updates the index stat cache and never stages those files.
    capture_output(
        git().args(["update-index", "--refresh"]),
        TRANSFER_TIMEOUT,
        true,
    )?;
    let mut command = git();
    command.args(["apply", "--index", "--whitespace=nowarn"]);
    if check_in.is_some() {
        command.arg("--check");
    }
    output(command.arg("--").arg(patch), TRANSFER_TIMEOUT)?;
    Ok(())
}

fn describe_checkout(text: &mut String, name: &str, worktree: &Worktree, state: &CheckoutChanges) {
    let branch = worktree.branch.as_deref().unwrap_or("Detached HEAD");
    let commit = state.head.get(..12).unwrap_or(&state.head);
    let _ = writeln!(
        text,
        "{name} · {branch} · {commit}\n{}",
        display_path(&worktree.folder)
    );
    if state.busy {
        let _ = writeln!(text, "An unfinished Git operation needs attention.");
    }
    if state.unresolved {
        let _ = writeln!(text, "The index contains unresolved conflicts.");
    }
    text.push('\n');
}

fn display_path(path: &Path) -> String {
    path.to_string_lossy().escape_debug().to_string()
}

fn overlaps(path: &Path, changed: &BTreeSet<&Path>) -> bool {
    path.ancestors().any(|ancestor| changed.contains(ancestor))
        || changed
            .range(path..)
            .next()
            .is_some_and(|other| other.starts_with(path))
}

fn head(workspace: &Path) -> Result<String> {
    let head = output(
        git_command(workspace).args(["rev-parse", "--verify", "HEAD"]),
        CAPTURE_TIMEOUT,
    )?;
    Ok(head.trim_end().to_owned())
}

fn git_path(workspace: &Path, arguments: &[&str]) -> Result<PathBuf> {
    let (bytes, truncated) = capture_output(
        git_command(workspace)
            .args(["rev-parse", "--path-format=absolute"])
            .args(arguments),
        CAPTURE_TIMEOUT,
        false,
    )?;
    if truncated || bytes.is_empty() {
        return Err(Error::other("Git could not identify the checkout path."));
    }
    Ok(PathBuf::from(OsString::from_vec(
        bytes.strip_suffix(b"\n").unwrap_or(&bytes).to_vec(),
    )))
}

fn changes(workspace: &Path, head: String, base: &str) -> Result<CheckoutChanges> {
    let mut files: BTreeMap<PathBuf, FileChanges> = BTreeMap::new();
    for path in diff_paths(workspace, &[base, &head])? {
        files.entry(path).or_default().committed = true;
    }
    for path in diff_paths(workspace, &["--cached", &head])? {
        files.entry(path).or_default().staged = true;
    }
    for path in diff_paths(workspace, &[])? {
        files.entry(path).or_default().unstaged = true;
    }
    for path in paths(
        workspace,
        &["ls-files", "--others", "--exclude-standard", "-z", "--"],
    )? {
        files.entry(path).or_default().untracked = true;
    }
    let git_dir = git_path(workspace, &["--absolute-git-dir"])?;
    let busy = [
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "rebase-apply",
        "rebase-merge",
        "sequencer",
    ]
    .iter()
    .any(|entry| git_dir.join(entry).exists());
    let (conflicts, _) = capture_output(
        git_command(workspace).args(["ls-files", "--unmerged", "-z"]),
        CAPTURE_TIMEOUT,
        false,
    )?;
    Ok(CheckoutChanges {
        head,
        files,
        busy,
        unresolved: !conflicts.is_empty(),
    })
}

fn diff_paths(workspace: &Path, revisions: &[&str]) -> Result<Vec<PathBuf>> {
    let unstaged = revisions.is_empty();
    let mut args = vec![
        "-c",
        "diff.autoRefreshIndex=false",
        "diff",
        if unstaged { "--numstat" } else { "--name-only" },
        "-z",
        "--no-renames",
        "--no-ext-diff",
        "--no-textconv",
        "--ignore-submodules=none",
    ];
    args.extend_from_slice(revisions);
    args.push("--");
    if !unstaged {
        return paths(workspace, &args);
    }
    // Numstat compares content, including when only the cached stat data is stale.
    let fields = path_records(workspace, &args)?;
    fields
        .into_iter()
        .map(|record| {
            record
                .splitn(3, |&byte| byte == b'\t')
                .nth(2)
                .map(|path| PathBuf::from(OsString::from_vec(path.to_vec())))
                .ok_or_else(|| Error::other("Git returned an invalid changed-path record."))
        })
        .collect()
}

fn paths(workspace: &Path, args: &[&str]) -> Result<Vec<PathBuf>> {
    Ok(path_records(workspace, args)?
        .into_iter()
        .map(|part| PathBuf::from(OsString::from_vec(part)))
        .collect())
}

fn path_records(workspace: &Path, args: &[&str]) -> Result<Vec<Vec<u8>>> {
    let (bytes, truncated) =
        capture_output(git_command(workspace).args(args), CAPTURE_TIMEOUT, false)?;
    if truncated {
        return Err(Error::other(
            "There are too many changed paths to preview this handoff.",
        ));
    }
    Ok(bytes
        .split(|&byte| byte == 0)
        .filter(|part| !part.is_empty())
        .map(<[u8]>::to_vec)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git_view::create_worktree;
    use std::fs;
    use std::time::SystemTime;

    struct Scratch(PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn git(folder: &Path, args: &[&str]) -> String {
        output(git_command(folder).args(args), CAPTURE_TIMEOUT).unwrap()
    }

    fn commit(folder: &Path, message: &str) {
        git(
            folder,
            &[
                "-c",
                "user.name=Kraken QA",
                "-c",
                "user.email=qa@example.invalid",
                "commit",
                "--no-gpg-sign",
                "-m",
                message,
            ],
        );
    }

    fn checkout_fixture() -> (Scratch, PathBuf, PathBuf) {
        let stamp = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let scratch = Scratch(
            std::env::temp_dir().join(format!("kraken-handoff:{}-{stamp}", std::process::id())),
        );
        let primary = scratch.0.join("primary");
        let source = scratch.0.join("linked checkout");
        fs::create_dir_all(&primary).unwrap();
        fs::create_dir(&source).unwrap();
        git(&primary, &["init", "--initial-branch=main"]);
        fs::write(primary.join(".gitignore"), "*.ignored\n").unwrap();
        for name in ["both.txt", "stage.txt", "local.txt"] {
            fs::write(primary.join(name), "base\n").unwrap();
        }
        git(&primary, &["add", "-A"]);
        commit(&primary, "Start fixture");
        create_worktree(&primary, &source, "fixture/source").unwrap();
        (scratch, primary, source)
    }

    #[test]
    fn stages_a_confirmed_patch_and_preserves_source_and_unrelated_destination_edits() {
        let (_scratch, primary, source) = checkout_fixture();
        fs::write(source.join("both.txt"), "source commit\n").unwrap();
        git(&source, &["add", "both.txt"]);
        commit(&source, "Commit part of the transfer");
        fs::write(source.join("stage.txt"), "source staged\n").unwrap();
        git(&source, &["add", "stage.txt"]);
        fs::write(source.join("stage.txt"), "source unstaged\n").unwrap();
        let bytes = [0, 3, 240, 0];
        fs::write(source.join("untracked file.bin"), bytes).unwrap();
        fs::write(source.join("ignore.ignored"), "leave in source\n").unwrap();
        fs::write(primary.join("local.txt"), "unrelated staged edit\n").unwrap();
        git(&primary, &["add", "local.txt"]);
        fs::write(primary.join("local.txt"), "unrelated unstaged edit\n").unwrap();

        let source_index_path = git_path(&source, &["--git-path", "index"]).unwrap();
        let destination_index_path = git_path(&primary, &["--git-path", "index"]).unwrap();
        let source_index = fs::read(&source_index_path).unwrap();
        let primary_index = fs::read(&destination_index_path).unwrap();
        let original_destination_commit = head(&primary).unwrap();
        let original_source_commit = head(&source).unwrap();
        let cancelled = prepare(&source).unwrap();
        let cancelled_folder = cancelled.scratch.path.clone();
        drop(cancelled);
        assert!(!cancelled_folder.exists());
        assert_eq!(fs::read(&destination_index_path).unwrap(), primary_index);

        let stale = prepare(&source).unwrap();
        fs::write(source.join("stage.txt"), "different bytes same status\n").unwrap();
        assert!(
            apply(stale)
                .unwrap_err()
                .to_string()
                .contains("edits changed")
        );
        fs::write(source.join("stage.txt"), "source unstaged\n").unwrap();
        assert_eq!(fs::read(&destination_index_path).unwrap(), primary_index);

        let new_overlap = prepare(&source).unwrap();
        fs::write(primary.join("stage.txt"), "local conflict\n").unwrap();
        assert!(
            apply(new_overlap)
                .unwrap_err()
                .to_string()
                .contains("overlapping local edits")
        );
        assert_eq!(
            fs::read_to_string(primary.join("stage.txt")).unwrap(),
            "local conflict\n"
        );
        assert_eq!(fs::read(&destination_index_path).unwrap(), primary_index);
        fs::write(primary.join("stage.txt"), "base\n").unwrap();

        let competing = prepare(&source).unwrap();
        let already_locked = lock_transfer(&primary).unwrap();
        assert!(
            apply(competing)
                .unwrap_err()
                .to_string()
                .contains("Another worktree transfer")
        );
        drop(already_locked);
        assert_eq!(fs::read(&destination_index_path).unwrap(), primary_index);

        let transfer = prepare(&source).unwrap();
        let success_folder = transfer.scratch.path.clone();
        assert_eq!(apply(transfer).unwrap(), primary.canonicalize().unwrap());
        assert!(!success_folder.exists());
        assert_eq!(head(&primary).unwrap(), original_destination_commit);
        assert_eq!(head(&source).unwrap(), original_source_commit);
        assert_eq!(fs::read(&source_index_path).unwrap(), source_index);
        assert_eq!(
            fs::read_to_string(source.join("stage.txt")).unwrap(),
            "source unstaged\n"
        );
        assert_eq!(
            fs::read_to_string(primary.join("stage.txt")).unwrap(),
            "source unstaged\n"
        );
        assert_eq!(fs::read(primary.join("untracked file.bin")).unwrap(), bytes);
        assert!(!primary.join("ignore.ignored").exists());
        assert_eq!(git(&primary, &["show", ":both.txt"]), "source commit\n");
        assert_eq!(git(&primary, &["show", ":stage.txt"]), "source unstaged\n");
        assert_eq!(
            git(&primary, &["show", ":local.txt"]),
            "unrelated staged edit\n"
        );
        assert_eq!(
            fs::read_to_string(primary.join("local.txt")).unwrap(),
            "unrelated unstaged edit\n"
        );
        assert!(
            prepare(&source)
                .err()
                .unwrap()
                .to_string()
                .contains("overlapping local edits")
        );
    }

    #[test]
    fn retains_the_patch_and_source_after_an_interrupted_apply() {
        let (_scratch, primary, source) = checkout_fixture();
        fs::write(source.join("stage.txt"), "intended source change\n").unwrap();
        let transfer = prepare(&source).unwrap();
        let recovery = transfer.scratch.path.clone();
        let failure = apply_with(transfer, |destination, patch| {
            assert_eq!(destination, primary.canonicalize().unwrap());
            assert_eq!(patch, recovery.join("changes.patch"));
            Err(Error::other("simulated Git interruption"))
        })
        .unwrap_err()
        .to_string();
        assert!(failure.contains(&recovery.join("changes.patch").display().to_string()));
        assert!(
            fs::read_to_string(recovery.join("destination.txt"))
                .unwrap()
                .contains("Original primary HEAD:")
        );
        assert!(
            fs::read_to_string(recovery.join("changes.patch"))
                .unwrap()
                .contains("+intended source change")
        );
        assert_eq!(
            fs::read_to_string(primary.join("stage.txt")).unwrap(),
            "base\n"
        );
        assert_eq!(
            fs::read_to_string(source.join("stage.txt")).unwrap(),
            "intended source change\n"
        );
    }

    #[test]
    fn previews_linked_changes_and_destination_overlaps_without_writing() {
        let (_scratch, primary, source) = checkout_fixture();
        fs::write(source.join("both.txt"), "source commit\n").unwrap();
        git(&source, &["add", "both.txt"]);
        commit(&source, "Commit some source changes");
        fs::write(primary.join("both.txt"), "primary commit\n").unwrap();
        git(&primary, &["add", "both.txt"]);
        commit(&primary, "Commit a different version");
        fs::write(source.join("stage.txt"), "source staged\n").unwrap();
        git(&source, &["add", "stage.txt"]);
        fs::write(source.join("stage.txt"), "source unstaged\n").unwrap();
        fs::write(primary.join("stage.txt"), "primary dirty\n").unwrap();
        fs::create_dir(source.join("folder")).unwrap();
        fs::write(source.join("folder/untracked.txt"), "source untracked\n").unwrap();
        fs::write(
            primary.join("folder"),
            "primary file occupies the directory name\n",
        )
        .unwrap();
        fs::write(source.join("do-not-carry.ignored"), "ignored\n").unwrap();

        let before_source = git(&source, &["status", "--porcelain=v1", "-z", "-uall"]);
        let before_primary = git(&primary, &["status", "--porcelain=v1", "-z", "-uall"]);
        let preview = preview(&source.join("folder")).unwrap();
        for expected in [
            "Source worktree · fixture/source",
            "Primary checkout · main",
            "both.txt  (committed)  · changed in both branches",
            "stage.txt  (staged, unstaged)  · overlaps local edits",
            "folder/untracked.txt  (untracked)  · overlaps local edits",
        ] {
            assert!(preview.contains(expected), "{preview}");
        }
        assert!(!preview.contains("do-not-carry.ignored"), "{preview}");
        assert_eq!(
            git(&source, &["status", "--porcelain=v1", "-z", "-uall"]),
            before_source
        );
        assert_eq!(
            git(&primary, &["status", "--porcelain=v1", "-z", "-uall"]),
            before_primary
        );
        assert!(
            super::preview(&primary)
                .unwrap_err()
                .to_string()
                .contains("Open a linked worktree")
        );
    }
}
