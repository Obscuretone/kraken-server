use super::{CAPTURE_TIMEOUT, capture_output, git_command, output};
use std::fmt::Write as _;
use std::io::{Error, Result};
use std::path::{Path, PathBuf};
use std::process::Command;

const ORIGIN_PREFIX: &str = "refs/remotes/origin/";
const BRANCH_LIMIT: usize = 240;

pub struct PullRequestQuery {
    pub workspace: PathBuf,
    pub base: Option<String>,
}

pub struct PullRequestPreview {
    pub repository: String,
    pub head: String,
    pub base: String,
    pub bases: Vec<String>,
    pub commits: String,
    pub files: String,
    pub draft: String,
    pub url: Option<String>,
    pub status: String,
}

pub fn prepare_pull_request(query: &PullRequestQuery) -> Result<PullRequestPreview> {
    let workspace = &query.workspace;
    let remote = read(workspace, &["remote", "get-url", "origin"])
        .map_err(|_| Error::other("Configure a GitHub origin to prepare a pull request."))?;
    let repository = github_repository(remote.trim()).ok_or_else(|| {
        Error::other("Pull request preparation supports github.com origin remotes.")
    })?;
    let named_head = read(workspace, &["symbolic-ref", "--quiet", "HEAD"])
        .map_err(|_| Error::other("Check out a named branch before preparing a pull request."))?;
    let head = named_head
        .trim_end()
        .strip_prefix("refs/heads/")
        .ok_or_else(|| Error::other("Check out a named branch before preparing a pull request."))?;
    let head_commit = read(workspace, &["rev-parse", "--verify", "HEAD^{commit}"])
        .map_err(|_| Error::other("Create a local commit before preparing a pull request."))?;
    let head_commit = head_commit.trim();
    let (refs, _) = capture_output(
        local_git(workspace).args([
            "for-each-ref",
            "--format=%(objectname)%09%(refname)",
            "--",
            ORIGIN_PREFIX,
        ]),
        CAPTURE_TIMEOUT,
        false,
    )?;
    let refs = String::from_utf8_lossy(&refs);
    let branches = refs.lines().filter_map(|line| {
        let (commit, name) = line.split_once('\t')?;
        let name = name.strip_prefix(ORIGIN_PREFIX)?;
        (name != "HEAD" && valid_oid(commit)).then_some((name, commit))
    });
    let mut bases: Vec<String> = branches
        .filter_map(|(name, _)| (name != head).then(|| name.to_owned()))
        .take(BRANCH_LIMIT)
        .collect();
    if bases.is_empty() {
        return Err(Error::other(
            "Fetch origin to make its base branches available.",
        ));
    }
    let upstream_default = read(
        workspace,
        &["symbolic-ref", "--quiet", "refs/remotes/origin/HEAD"],
    )
    .ok();
    let preferred = upstream_default
        .as_deref()
        .and_then(|value| value.trim_end().strip_prefix(ORIGIN_PREFIX));
    if let Some(index) = preferred
        .into_iter()
        .chain(["main", "master"])
        .find_map(|name| bases.iter().position(|branch| branch == name))
    {
        let default = bases.remove(index);
        bases.insert(0, default);
    }
    let base = match &query.base {
        Some(base) if bases.contains(base) => base.clone(),
        Some(_) => {
            return Err(Error::other(
                "That base branch is unavailable. Reopen the comparison to select another.",
            ));
        }
        None => bases[0].clone(),
    };
    let base_ref = format!("{ORIGIN_PREFIX}{base}^{{commit}}");
    let base_commit = read(workspace, &["rev-parse", "--verify", &base_ref])?;
    let base_commit = base_commit.trim();
    if !valid_oid(head_commit) || !valid_oid(base_commit) {
        return Err(Error::other("Git returned an unexpected commit ID."));
    }
    let merge_base = read(workspace, &["merge-base", base_commit, head_commit]).map_err(|_| {
        Error::other("Git could not find a shared history. Fetch the branches and try again.")
    })?;
    let merge_base = merge_base.trim();
    if !valid_oid(merge_base) {
        return Err(Error::other("Git returned an unexpected merge-base ID."));
    }
    let range = format!("{merge_base}..{head_commit}");
    let commits = read(
        workspace,
        &["log", "--max-count=25", "--format=%h  %s", &range, "--"],
    )?;
    let files = read(
        workspace,
        &[
            "diff",
            "--stat=90,60,60",
            "--compact-summary",
            "--no-ext-diff",
            "--no-textconv",
            "--no-relative",
            "--color=never",
            merge_base,
            head_commit,
            "--",
        ],
    )?;
    let head_ref = format!("{ORIGIN_PREFIX}{head}^{{commit}}");
    let last_fetched_head = read(workspace, &["rev-parse", "--verify", "--quiet", &head_ref]).ok();
    let (url, status) = if merge_base == head_commit {
        (None, format!("No local commits ahead of {base}."))
    } else if last_fetched_head
        .as_deref()
        .is_some_and(|id| id.trim() == head_commit)
    {
        (
            Some(compare_url(&repository, &base, head)),
            "Matches the last fetched origin branch.".into(),
        )
    } else {
        (
            None,
            "Local HEAD differs from the last fetched origin branch. Push or fetch, then refresh."
                .into(),
        )
    };
    let draft = if merge_base == head_commit {
        String::new()
    } else {
        draft_text(head, &commits)
    };
    Ok(PullRequestPreview {
        repository,
        head: head.into(),
        base,
        bases,
        commits: if merge_base == head_commit {
            "No commits to compare.".into()
        } else {
            commits
        },
        files,
        draft,
        url,
        status,
    })
}

fn read(workspace: &Path, args: &[&str]) -> Result<String> {
    output(local_git(workspace).args(args), CAPTURE_TIMEOUT)
}

fn local_git(workspace: &Path) -> Command {
    let mut command = git_command(workspace);
    command.env("GIT_NO_LAZY_FETCH", "1").env("GIT_ALLOW_PROTOCOL", "");
    command
}

fn valid_oid(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn github_repository(remote: &str) -> Option<String> {
    let path = [
        "https://github.com/",
        "git@github.com:",
        "ssh://git@github.com/",
    ]
    .into_iter()
    .find_map(|prefix| remote.strip_prefix(prefix))?
    .trim_end_matches('/');
    let (owner, repo) = path.split_once('/')?;
    let repo = repo.strip_suffix(".git").unwrap_or(repo);
    if owner.is_empty()
        || repo.is_empty()
        || matches!(repo, "." | "..")
        || !owner
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        || !repo
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
    {
        return None;
    }
    Some(format!("{owner}/{repo}"))
}

fn compare_url(repository: &str, base: &str, head: &str) -> String {
    format!(
        "https://github.com/{repository}/compare/{}...{}?quick_pull=1",
        encode_branch(base),
        encode_branch(head)
    )
}

fn encode_branch(branch: &str) -> String {
    let mut encoded = String::new();
    for byte in branch.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            encoded.push(char::from(byte));
        } else {
            let _ = write!(encoded, "%{byte:02X}");
        }
    }
    encoded
}

fn draft_text(head: &str, commits: &str) -> String {
    let subjects: Vec<_> = commits
        .lines()
        .filter_map(|line| {
            let (id, subject) = line.split_once("  ")?;
            if id.is_empty() || !id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return None;
            }
            let subject: String = subject
                .chars()
                .filter(|ch| !ch.is_control())
                .take(280)
                .collect();
            (!subject.trim().is_empty()).then_some(subject)
        })
        .collect();
    let title = subjects.first().map_or(head, String::as_str);
    let mut draft = format!("{title}\n\n## Summary");
    for subject in subjects.iter().rev() {
        let _ = write!(draft, "\n- {subject}");
    }
    draft
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct Repo(PathBuf);

    impl Drop for Repo {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn previews_committed_feature_work_from_the_merge_base() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let repo = Repo(
            std::env::temp_dir().join(format!("codex-pr-preview-{}-{stamp}", std::process::id())),
        );
        fs::create_dir(&repo.0).unwrap();
        let git = |args: &[&str]| read(&repo.0, args).unwrap();
        git(&["init", "-q", "-b", "main"]);
        git(&["config", "user.name", "Fixture"]);
        git(&["config", "user.email", "fixture@example.invalid"]);
        git(&["config", "commit.gpgSign", "false"]);
        git(&[
            "remote",
            "add",
            "origin",
            "https://github.com/example-org/checkout-tools.git",
        ]);
        fs::write(repo.0.join("base.md"), "Initial branch\n").unwrap();
        git(&["add", "--", "."]);
        git(&["commit", "-qm", "Initial branch"]);
        git(&["update-ref", "refs/remotes/origin/stable", "HEAD"]);
        git(&["switch", "-qc", "feature/review"]);
        fs::write(repo.0.join("feature.md"), "Feature changes\n").unwrap();
        git(&["add", "--", "feature.md"]);
        git(&["commit", "-qm", "Explain checkout review"]);
        git(&["switch", "-q", "main"]);
        fs::write(repo.0.join("base-only.md"), "Main branch change\n").unwrap();
        git(&["add", "--", "base-only.md"]);
        git(&["commit", "-qm", "Main branch work"]);
        git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
        git(&[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ]);
        git(&["switch", "-q", "feature/review"]);
        fs::write(repo.0.join("staged-only.md"), "Stage without committing\n").unwrap();
        git(&["add", "--", "staged-only.md"]);
        git(&["config", "diff.relative", "true"]);
        let subfolder = repo.0.join("nested project");
        fs::create_dir(&subfolder).unwrap();
        let mut query = PullRequestQuery {
            workspace: subfolder,
            base: None,
        };
        let preview = prepare_pull_request(&query).unwrap();
        assert_eq!(
            (
                preview.repository.as_str(),
                preview.base.as_str(),
                preview.head.as_str()
            ),
            ("example-org/checkout-tools", "main", "feature/review")
        );
        assert!(preview.commits.contains("Explain checkout review"));
        assert!(!preview.commits.contains("Main branch work"));
        assert!(preview.files.contains("feature.md"));
        assert!(
            !preview.files.contains("base-only.md") && !preview.files.contains("staged-only.md")
        );
        assert!(preview.url.is_none());
        git(&["update-ref", "refs/remotes/origin/feature/review", "HEAD"]);
        query.base = Some("stable".into());
        let preview = prepare_pull_request(&query).unwrap();
        assert_eq!(
            preview.url.as_deref(),
            Some(
                "https://github.com/example-org/checkout-tools/compare/stable...feature%2Freview?quick_pull=1"
            )
        );
        assert!(
            preview
                .draft
                .starts_with("Explain checkout review\n\n## Summary")
        );
        git(&["update-ref", "refs/remotes/origin/release", "HEAD"]);
        query.base = Some("release".into());
        let same_commit = prepare_pull_request(&query).unwrap();
        assert!(same_commit.url.is_none() && same_commit.draft.is_empty());
        query.base = Some("--output=/tmp/unrelated".into());
        assert!(prepare_pull_request(&query).is_err());
    }

    #[test]
    fn compare_links_use_only_github_repository_paths_and_encode_branches() {
        for url in [
            "https://github.com/owner/project.git",
            "git@github.com:owner/project.git",
            "ssh://git@github.com/owner/project.git",
        ] {
            assert_eq!(github_repository(url).as_deref(), Some("owner/project"));
        }
        for url in [
            "https://github.com.example.net/owner/project.git",
            "https://secret@github.com/owner/project.git",
            "https://github.com/owner/project.git?token=secret",
            "https://github.com/owner/..",
            "git@github.com:owner/project/extra",
        ] {
            assert!(github_repository(url).is_none());
        }
        assert_eq!(
            encode_branch("topic/mañana#2&x"),
            "topic%2Fma%C3%B1ana%232%26x"
        );
    }
}
