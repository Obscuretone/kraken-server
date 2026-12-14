use std::env;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const ANTHROPIC_API_CREDENTIALS: [&str; 2] = [
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
];
const OPENAI_CREDENTIALS: [&str; 4] = [
    "OPENAI_API_KEY",
    "OPENAI_ADMIN_KEY",
    "OPENAI_EXECUTOR_API_KEY",
    "CODEX_API_KEY",
];

pub(crate) fn remove_terminal_credentials(command: &mut Command) {
    for name in OPENAI_CREDENTIALS.into_iter().chain(ANTHROPIC_API_CREDENTIALS)
        .chain(["CLAUDE_CODE_OAUTH_TOKEN", "CLAUDECODE", "CLAUDE_CODE_ENTRYPOINT"])
    {
        command.env_remove(name);
    }
}

pub(crate) fn codex_command(binary: &Path) -> Command {
    let mut command = Command::new(binary);
    for name in ANTHROPIC_API_CREDENTIALS.into_iter().chain(["CLAUDE_CODE_OAUTH_TOKEN"]) {
        command.env_remove(name);
    }
    command
}

pub(crate) fn claude_command(binary: &Path) -> Command {
    let mut command = Command::new(binary);
    // Use Claude's subscription sign-in and launch a fresh CLI session.
    for name in OPENAI_CREDENTIALS.into_iter().chain(ANTHROPIC_API_CREDENTIALS)
        .chain(["CLAUDECODE", "CLAUDE_CODE_ENTRYPOINT"])
    {
        command.env_remove(name);
    }
    command
}

pub fn is_executable(path: &Path) -> bool {
    path.is_absolute()
        && path
            .metadata()
            .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

pub fn find_on_path(name: &str) -> Option<PathBuf> {
    env::split_paths(&env::var_os("PATH")?)
        .filter_map(|folder| std::path::absolute(folder.join(name)).ok())
        .find(|path| is_executable(path))
}

/// Finds the standalone CLI, with the desktop bundle as a macOS fallback.
pub fn find_claude() -> Option<PathBuf> {
    let home = env::var_os("HOME").map(PathBuf::from);
    let local = home.iter().flat_map(|home| {
        [
            home.join(".local/bin/claude"),
            home.join(".claude/local/claude"),
        ]
    });
    #[cfg(target_os = "macos")]
    let local =
        local.chain(["/opt/homebrew/bin/claude", "/usr/local/bin/claude"].map(PathBuf::from));
    let found = local
        .into_iter()
        .find(|path| is_executable(path))
        .or_else(|| find_on_path("claude"));
    #[cfg(target_os = "macos")]
    let found = found.or_else(|| home.as_deref().and_then(desktop_claude));
    found
}

/// Follow desktop Claude Code updates when the owner's configured bundle version disappears.
pub fn configured_claude_executable(
    path: &Path,
    #[cfg_attr(not(target_os = "macos"), allow(unused_variables))] owner_home: &Path,
) -> Option<PathBuf> {
    if is_executable(path) {
        return Some(path.to_owned());
    }
    #[cfg(target_os = "macos")]
    {
        use std::path::Component;

        let root = desktop_claude_root(owner_home);
        let mut parts = path.strip_prefix(&root).ok()?.components();
        let Some(Component::Normal(version)) = parts.next() else {
            return None;
        };
        desktop_claude_version(version.to_str()?)?;
        if !matches!(parts.next(), Some(Component::Normal(_)))
            || parts.as_path() != Path::new("claude.app/Contents/MacOS/claude")
        {
            return None;
        }
        let current = desktop_claude(owner_home)?.canonicalize().ok()?;
        current.starts_with(root.canonicalize().ok()?).then_some(current)
    }
    #[cfg(not(target_os = "macos"))]
    None
}

#[cfg(target_os = "macos")]
fn desktop_claude_root(home: &Path) -> PathBuf {
    home.join("Library/Application Support/Claude/claude-code")
}

#[cfg(target_os = "macos")]
fn desktop_claude_version(version: &str) -> Option<Vec<u64>> {
    version.split('.').map(|part| part.parse().ok()).collect()
}

/// The Claude Code CLI that the Claude desktop app keeps up to date, newest
/// version first: `claude-code/<version>/<build>/claude.app/Contents/MacOS/claude`.
#[cfg(target_os = "macos")]
fn desktop_claude(home: &Path) -> Option<PathBuf> {
    let root = desktop_claude_root(home);
    let mut versions: Vec<(Vec<u64>, PathBuf)> = std::fs::read_dir(&root)
        .ok()?
        .flatten()
        .filter_map(|entry| Some((desktop_claude_version(entry.file_name().to_str()?)?, entry.path())))
        .collect();
    versions.sort();
    versions.into_iter().rev().find_map(|(_, folder)| {
        std::fs::read_dir(folder)
            .ok()?
            .flatten()
            .map(|build| build.path().join("claude.app/Contents/MacOS/claude"))
            .find(|path| is_executable(path))
    })
}
