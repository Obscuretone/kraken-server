//! Local, bounded communication diagnostics. Wire values are never logged verbatim.

use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const CAPACITY: u64 = 2 * 1024 * 1024;
static SENDER: OnceLock<Option<SyncSender<WriteRequest>>> = OnceLock::new();
static DROPPED: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Default)]
pub struct Context {
    operation: Option<&'static str>,
    request: Option<String>,
}

impl Context {
    pub fn new(operation: &'static str, request: Option<&str>) -> Self {
        Self {
            operation: Some(operation),
            request: request
                .filter(|id| !id.is_empty() && id.len() <= 128)
                .map(|id| format!("{:x}", Sha256::digest(id.as_bytes()))[..24].to_owned()),
        }
    }

    pub fn owner_request(mut operation: &Value) -> Self {
        // The wrappers carry identities and credentials. Only inspect their command.
        for _ in 0..3 {
            if matches!(
                operation["type"].as_str(),
                Some("from_frontend" | "with_claude_access" | "with_chat_safety")
            ) {
                operation = &operation["command"];
            }
        }
        let name = match operation["type"].as_str() {
            Some("hello" | "owner_hello") => "owner_hello",
            Some("inspect") => "inspect",
            Some("history") => "history",
            Some("catalog") => "catalog",
            Some("catalog_revision" | "owner_sidebar") => "owner_sidebar",
            Some("submit" | "submit_prompt") => "submit",
            Some("create" | "create_chat" | "create_native_chat" | "create_native") => {
                "create_chat"
            }
            Some("followup") => "followup",
            Some("change_queue") => "change_queue",
            Some("change_thread") => "change_thread",
            Some("stop") => "stop",
            Some("resolve") => "resolve",
            Some("compact") => "compact",
            Some("receipt") => "receipt",
            Some("chat_safety" | "check_chat_control" | "chat_control") => "chat_control",
            Some("open_terminal") => "open_terminal",
            _ => "owner_request",
        };
        let request = operation["request_id"]
            .as_str()
            .or_else(|| operation["submission"]["request_id"].as_str());
        Self::new(name, request)
    }

    pub fn error(&self, component: &'static str, stage: &'static str, error: &io::Error) {
        let kind = error
            .get_ref()
            .and_then(|cause| cause.downcast_ref::<serde_json::Error>())
            .map_or(error.kind(), |json| {
                json.io_error_kind().unwrap_or(io::ErrorKind::InvalidData)
            });
        let reason = match kind {
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => "timeout",
            io::ErrorKind::ConnectionRefused => "connection_refused",
            io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::NotConnected
            | io::ErrorKind::UnexpectedEof => "disconnected",
            io::ErrorKind::NotFound => "endpoint_missing",
            io::ErrorKind::PermissionDenied => "permission_denied",
            io::ErrorKind::InvalidData | io::ErrorKind::InvalidInput => "invalid_data",
            _ => "io_error",
        };
        self.record(component, stage, reason);
    }

    pub fn record(&self, component: &'static str, stage: &'static str, reason: &'static str) {
        let entry = Entry {
            unix_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64,
            pid: std::process::id(),
            component,
            stage,
            operation: self.operation,
            request: self.request.clone(),
            reason,
            dropped: None,
        };
        if let Some(sender) = SENDER.get_or_init(start_writer) {
            if sender.try_send(WriteRequest::Record(entry)).is_err() {
                DROPPED.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

enum WriteRequest {
    Record(Entry),
    Flush(SyncSender<()>),
}

/// Give records already queued a bounded chance to reach storage on exit.
pub fn flush() {
    let Some(Some(sender)) = SENDER.get() else {
        return;
    };
    let (complete, done) = mpsc::sync_channel(1);
    if sender.try_send(WriteRequest::Flush(complete)).is_ok() {
        let _ = done.recv_timeout(Duration::from_millis(250));
    }
}

#[derive(Serialize)]
struct Entry {
    unix_ms: u64,
    pid: u32,
    component: &'static str,
    stage: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    operation: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    request: Option<String>,
    reason: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    dropped: Option<u64>,
}

fn start_writer() -> Option<SyncSender<WriteRequest>> {
    let (sender, receiver) = mpsc::sync_channel::<WriteRequest>(256);
    std::thread::Builder::new()
        .name("kraken-communication-log".into())
        .spawn(move || {
            let directory = log_directory();
            while let Ok(request) = receiver.recv() {
                let mut entry = match request {
                    WriteRequest::Record(entry) => entry,
                    WriteRequest::Flush(complete) => {
                        let _ = complete.try_send(());
                        continue;
                    }
                };
                let dropped = DROPPED.swap(0, Ordering::Relaxed);
                entry.dropped = (dropped != 0).then_some(dropped);
                let mut line = serde_json::to_vec(&entry).expect("diagnostic fields serialize");
                line.push(b'\n');
                if directory
                    .as_ref()
                    .is_none_or(|dir| append(dir, &line).is_err())
                {
                    let _ = io::stderr().write_all(&line);
                }
            }
        })
        .ok()?;
    Some(sender)
}

fn log_directory() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("KRAKEN_COMMUNICATION_LOG_DIR")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
    {
        return Some(path);
    }
    let home = std::env::home_dir()?;
    if cfg!(target_os = "macos") {
        Some(home.join("Library/Logs/Kraken"))
    } else {
        let state = std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute());
        Some(
            state
                .unwrap_or_else(|| home.join(".local/state"))
                .join("kraken"),
        )
    }
}

fn append(directory: &std::path::Path, line: &[u8]) -> io::Result<()> {
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(directory)?;
    let metadata = fs::symlink_metadata(directory)?;
    if !metadata.is_dir()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o077 != 0
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let lock = private_file(directory.join("communication.lock"))?;
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let path = directory.join("communication.jsonl");
    let mut file = private_file(path.clone())?;
    if file.metadata()?.len().saturating_add(line.len() as u64) > CAPACITY {
        fs::rename(&path, directory.join("communication.jsonl.1"))?;
        file = private_file(path)?;
    }
    file.write_all(line)
}

fn private_file(path: PathBuf) -> io::Result<File> {
    let file = OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.nlink() != 1
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o077 != 0
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn communication_context_uses_an_allowlist_and_a_correlatable_digest() {
        let raw = serde_json::json!({
            "type": "from_frontend", "key": "private-key", "command": {
                "type": "with_claude_access", "access": "private-token", "command": {
                    "type": "with_chat_safety", "safety": {}, "command": {
                        "type": "stop", "request_id": "safe-fixture-id", "text": "private-text"
                    }
                }
            }
        });
        let context = Context::owner_request(&raw);
        assert_eq!(context.operation, Some("stop"));
        assert_eq!(
            context.request,
            Context::new("receipt", Some("safe-fixture-id")).request
        );
        assert_eq!(context.request.as_deref().unwrap().len(), 24);
        assert_eq!(
            Context::owner_request(&serde_json::json!({"type": "private-operation"})).operation,
            Some("owner_request")
        );
    }

    #[test]
    fn communication_log_rotates_and_rejects_linked_files() -> io::Result<()> {
        let directory = std::env::temp_dir().join(crate::claude_store::new_session_id()?);
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(directory.clone());
        let path = directory.join("communication.jsonl");
        append(&directory, &vec![b'a'; CAPACITY as usize])?;
        append(&directory, b"next record\n")?;
        assert_eq!(fs::read(&path)?, b"next record\n");
        assert_eq!(
            fs::metadata(directory.join("communication.jsonl.1"))?.len(),
            CAPACITY
        );
        assert_eq!(fs::metadata(&path)?.mode() & 0o777, 0o600);

        fs::rename(&path, directory.join("actual"))?;
        std::os::unix::fs::symlink(directory.join("actual"), &path)?;
        assert!(append(&directory, b"do not follow\n").is_err());
        assert_eq!(fs::read(directory.join("actual"))?, b"next record\n");
        Ok(())
    }
}
