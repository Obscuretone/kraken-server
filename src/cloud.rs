use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

const OUTPUT_LIMIT: usize = 80 * 1024;

pub enum CloudAction {
    List,
    Status(String),
    Diff(String),
    Submit { environment: String, prompt: String },
    Apply(String),
}

impl CloudAction {
    pub fn title(&self) -> &'static str {
        match self {
            Self::List => "Recent Cloud Tasks",
            Self::Status(_) => "Cloud Task Status",
            Self::Diff(_) => "Cloud Task Patch",
            Self::Submit { .. } => "Cloud Task Submitted",
            Self::Apply(_) => "Apply Cloud Task Patch",
        }
    }
}

pub fn run(
    binary: &Path,
    workspace: &Path,
    action: CloudAction,
    cancelled: &AtomicBool,
) -> io::Result<String> {
    let mut command = crate::providers::codex_command(binary);
    command
        .arg("cloud")
        .current_dir(workspace)
        .env("NO_COLOR", "1")
        .env("GIT_TERMINAL_PROMPT", "0");
    let input = match &action {
        CloudAction::List => {
            command.args(["list", "--limit", "12", "--json"]);
            None
        }
        CloudAction::Status(id) | CloudAction::Diff(id) | CloudAction::Apply(id) => {
            let verb = match &action {
                CloudAction::Status(_) => "status",
                CloudAction::Diff(_) => "diff",
                _ => "apply",
            };
            if matches!(action, CloudAction::Apply(_)) {
                require_repo_root(workspace)?;
            }
            command.args([verb, "--", identifier(id)?]);
            None
        }
        CloudAction::Submit {
            environment,
            prompt,
        } => {
            if prompt.trim().is_empty() || prompt.len() > crate::engine::INPUT_LIMIT {
                return Err(io::Error::other("Enter a task prompt of up to 256 KiB."));
            }
            command.args(["exec", "--env", identifier(environment)?, "--", "-"]);
            Some(prompt.as_str())
        }
    };
    let result = capture_codex_command(&mut command, input, cancelled, Duration::from_secs(60)).map_err(|error| {
        if error.kind() == io::ErrorKind::TimedOut && matches!(action, CloudAction::Submit { .. }) {
            return io::Error::other(
                "Submission timed out. Check Recent Cloud Tasks before retrying.",
            );
        }
        error
    })?;
    match action {
        CloudAction::List => format_list(&result),
        _ => Ok(result),
    }
}

fn identifier(value: &str) -> io::Result<&str> {
    let value = value.trim();
    if value.is_empty()
        || value.len() > 160
        || value.starts_with('-')
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    {
        return Err(io::Error::other("Enter an exact task or environment ID."));
    }
    Ok(value)
}

pub fn task_url(task_id: &str) -> io::Result<String> {
    let task_id = identifier(task_id)?;
    if !task_id.strip_prefix("task_").is_some_and(|suffix| !suffix.is_empty()) {
        return Err(io::Error::other("Enter a Codex Cloud task ID beginning with task_."));
    }
    Ok(format!("https://chatgpt.com/codex/tasks/{task_id}"))
}

fn require_repo_root(workspace: &Path) -> io::Result<()> {
    if workspace.join(".git").exists() {
        return Ok(());
    }
    Err(io::Error::other(
        "Open the Git repository root before applying a cloud patch.",
    ))
}

fn format_list(raw: &str) -> io::Result<String> {
    let result: Value = serde_json::from_str(raw)?;
    let tasks = result["tasks"]
        .as_array()
        .ok_or_else(|| io::Error::other("The CLI returned an unfamiliar cloud task list."))?;
    if tasks.is_empty() {
        return Ok("No recent cloud tasks.".into());
    }
    let mut list = String::new();
    for task in tasks.iter().take(12) {
        let id = task["id"].as_str().unwrap_or_default();
        if identifier(id).is_err() {
            continue;
        }
        let title = visible_label(&task["title"], "Untitled task", 150);
        let status = visible_label(&task["status"], "unknown status", 50);
        let environment = visible_label(&task["environment_label"], "unknown environment", 80);
        list.push_str(&format!("{title}\n{status} · {environment}\n{id}\n"));
        if let Some(environment_id) = task["environment_id"].as_str().and_then(|value| identifier(value).ok()) {
            list.push_str(&format!("Environment ID: {environment_id}\n"));
        }
        list.push('\n');
    }
    if list.is_empty() {
        return Err(io::Error::other(
            "The CLI returned no recognized cloud task IDs.",
        ));
    }
    Ok(list)
}

fn visible_label(value: &Value, fallback: &str, limit: usize) -> String {
    value
        .as_str()
        .unwrap_or(fallback)
        .chars()
        .filter(|ch| !ch.is_control())
        .take(limit)
        .collect()
}

pub(crate) fn capture_codex_command(
    command: &mut Command,
    input: Option<&str>,
    cancelled: &AtomicBool,
    timeout: Duration,
) -> io::Result<String> {
    let mut child = command
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()?;
    let mut stdout = child.stdout.take().expect("piped cloud output");
    let pid = child.id() as i32;
    let result = thread::scope(|scope| {
        let writer = input
            .zip(child.stdin.take())
            .map(|(input, mut stdin)| scope.spawn(move || stdin.write_all(input.as_bytes())));
        let result = (|| {
            let fd = stdout.as_raw_fd();
            // This reader owns the pipe. Nonblocking reads keep cancellation and deadlines enforceable.
            if unsafe { libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK) } == -1 {
                return Err(io::Error::last_os_error());
            }
            let deadline = Instant::now() + timeout;
            let mut bytes = Vec::new();
            let mut truncated = false;
            let mut eof = false;
            let mut buffer = [0; 8192];
            loop {
                if cancelled.load(Ordering::Relaxed) || Instant::now() >= deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "The Codex Cloud command timed out.",
                    ));
                }
                match stdout.read(&mut buffer) {
                    Ok(0) => eof = true,
                    Ok(count) => {
                        let remaining = OUTPUT_LIMIT - bytes.len();
                        bytes.extend_from_slice(&buffer[..count.min(remaining)]);
                        truncated |= count > remaining;
                        continue;
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                    Err(error) => return Err(error),
                }
                if eof {
                    if let Some(status) = child.try_wait()? {
                        if !status.success() {
                            return Err(io::Error::other(
                                "The Codex Cloud command failed. Check the signed-in account, environment, or task ID.",
                            ));
                        }
                        break;
                    }
                }
                thread::sleep(Duration::from_millis(15));
            }
            let mut output = String::from_utf8_lossy(&bytes).into_owned();
            if truncated {
                output.push_str("\n\n… Preview truncated at 80 KiB.");
            } else if output.trim().is_empty() {
                output = "No output from Codex Cloud.".into();
            }
            Ok(output)
        })();
        if result.is_err() && child.try_wait().ok().flatten().is_none() {
            // The negative PID addresses only the newly created child process group.
            unsafe { libc::kill(-pid, libc::SIGKILL) };
            let _ = child.wait();
        }
        if let Some(writer) = writer
            && result.is_ok()
        {
            writer
                .join()
                .map_err(|_| io::Error::other("Failed to send the cloud task prompt."))??;
        }
        result
    });
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_handoff_builds_only_an_official_task_url() {
        assert_eq!(task_url(" task_fixture ").unwrap(), "https://chatgpt.com/codex/tasks/task_fixture");
        for input in ["", "task_", "env_fixture", "--help", "task_a/b", "task_a?x=1", "https://example.test/task_a"] {
            assert!(task_url(input).is_err(), "accepted {input}");
        }
    }

    #[test]
    fn apply_requires_a_repository_root_and_passes_the_exact_task_id() {
        let workspace = Path::new(env!("CARGO_MANIFEST_DIR"));
        let binary = workspace.join("tests/fake_server.py");
        let cancelled = AtomicBool::new(false);
        assert!(
            run(
                &binary,
                &workspace.join("src"),
                CloudAction::Apply("task_fixture".into()),
                &cancelled
            )
            .is_err()
        );
        if workspace.join(".git").exists() {
            let outcome = run(
                &binary,
                workspace,
                CloudAction::Apply("task_fixture".into()),
                &cancelled,
            )
            .unwrap();
            assert_eq!(outcome.trim(), "Applied fixture patch");
        }
    }
}
