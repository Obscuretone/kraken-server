//! Local reply metadata and image attachments recovered from saved history.

use crate::claude_store::{self, TaskNotice};
use crate::transcript::Attribution;
use crate::workspace_file::{IMAGE_PREVIEW_LIMIT, image_extension};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use super::engine_ollama::{Binding, model_name};

const TASK_NOTICE_LIMIT: usize = 16;
const TASK_NOTICE_FILE_LIMIT: u64 = 64 * 1024;

#[derive(Clone, Default)]
pub struct ReplyStore(pub Option<PathBuf>, Option<PathBuf>);

impl ReplyStore {
    pub(super) fn new(root: Option<PathBuf>) -> Self {
        Self(root, None)
    }

    pub(crate) fn schedule_task_notices(ledger: &Path) -> Self {
        Self(None, Some(ledger.with_added_extension("task-notices")))
    }

    pub(crate) fn claude_task_notices(&self, thread: &str) -> Vec<TaskNotice> {
        self.task_notices_path(thread)
            .and_then(|path| read_task_notices(&path).ok())
            .unwrap_or_default()
    }

    pub(crate) fn remember_claude_task_notice(
        &self, thread: &str, notice: TaskNotice,
    ) -> io::Result<bool> {
        let Some(path) = self.task_notices_path(thread) else {
            return Ok(true);
        };
        let directory = path.parent().expect("task notice directory");
        private_directory(directory).ok_or_else(|| io::Error::other("Invalid task notice directory"))?;
        let lock = OpenOptions::new().write(true).create(true).truncate(false).mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path.with_extension("lock"))?;
        lock.lock()?;
        let mut notices = read_task_notices(&path)?;
        if notices.iter().any(|entry| entry.id == notice.id) {
            return Ok(false);
        }
        if notices.len() == TASK_NOTICE_LIMIT {
            notices.remove(0);
        }
        notices.push(notice);
        write_atomic(&path, |file| {
            serde_json::to_writer(&mut *file, &notices)?;
            file.sync_all()
        })?;
        Ok(true)
    }

    fn task_notices_path(&self, thread: &str) -> Option<PathBuf> {
        let root = self.1.as_deref().or(self.0.as_deref())?;
        Self::path_in(root, thread, None, "claude-task-notices")
    }

    pub(super) fn local_ollama_binding(&self, thread: &str) -> io::Result<Option<Binding>> {
        let Some(path) = self.path(thread, None, "local-ollama-route") else { return Ok(None) };
        let file = match OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let info = file.metadata()?;
        if !info.is_file() || info.len() > 8192 {
            return Err(io::Error::other("Invalid saved Ollama route."));
        }
        let route: Binding = serde_json::from_reader(file.take(8192))?;
        if !route.workspace.is_absolute() || model_name(&route.model_id()).is_none() {
            return Err(io::Error::other("Invalid saved Ollama route."));
        }
        Ok(Some(route))
    }

    pub(super) fn save_local_ollama_binding(&self, thread: &str, binding: &Binding) -> io::Result<()> {
        let path = self.path(thread, None, "local-ollama-route")
            .ok_or_else(|| io::Error::other("No private storage for the local model choice."))?;
        let parent = path.parent().expect("saved route directory");
        private_directory(parent).ok_or_else(|| io::Error::other("No private storage for the local model choice."))?;
        write_atomic(&path, |file| serde_json::to_writer(file, binding).map_err(io::Error::from))
    }

    pub fn read(&self, thread: &str, turn: Option<&str>, item: &str) -> Attribution {
        let record = (|| {
            let mut bytes = Vec::new();
            File::open(self.path(thread, turn, item)?)
                .ok()?
                .take(1024)
                .read_to_end(&mut bytes)
                .ok()?;
            let record: Attribution = serde_json::from_slice(&bytes).ok()?;
            Some(Attribution::new(
                record.model.as_deref(),
                record.effort.as_deref(),
            ))
        })();
        record.unwrap_or_default()
    }

    pub fn write(&self, thread: &str, turn: Option<&str>, item: &str, record: &Attribution) {
        if record == &Attribution::default() {
            return;
        }
        let Some(path) = self.path(thread, turn, item) else {
            return;
        };
        let Some(parent) = path.parent() else { return };
        if fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)
            .is_err()
        {
            return;
        }
        let _ = write_atomic(&path, |file| {
            serde_json::to_writer(file, record).map_err(io::Error::from)
        });
    }

    /// Keep a stable, private copy so a reopened draft can attach the same image.
    pub fn inline_image(&self, url: &str) -> Option<PathBuf> {
        let root = std::path::absolute(self.0.as_deref()?).ok()?;
        let (mime, encoded) = url.strip_prefix("data:")?.split_once(";base64,")?;
        let extension = match mime {
            "image/png" => "png",
            "image/jpeg" => "jpg",
            "image/gif" => "gif",
            "image/webp" => "webp",
            _ => return None,
        };
        if encoded.len() > (IMAGE_PREVIEW_LIMIT as usize).div_ceil(3) * 4 {
            return None;
        }
        let bytes = STANDARD.decode(encoded).ok()?;
        if bytes.len() as u64 > IMAGE_PREVIEW_LIMIT || image_extension(&bytes) != Some(extension) {
            return None;
        }

        let cache = root.join("inline-images");
        private_directory(&cache)?;
        let image = cache.join(format!("{:x}", Sha256::digest(&bytes)));
        private_directory(&image)?;
        let path = image.join(format!("Attached image.{extension}"));
        match fs::symlink_metadata(&path) {
            Ok(info)
                if info.is_file()
                    && info.len() == bytes.len() as u64
                    && info.permissions().mode() & 0o077 == 0 => {}
            Ok(_) => return None,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                write_atomic(&path, |file| file.write_all(&bytes)).ok()?;
            }
            Err(_) => return None,
        }
        Some(path)
    }

    fn path(&self, thread: &str, turn: Option<&str>, item: &str) -> Option<PathBuf> {
        Self::path_in(self.0.as_deref()?, thread, turn, item)
    }

    fn path_in(root: &Path, thread: &str, turn: Option<&str>, item: &str) -> Option<PathBuf> {
        let safe = |id: &str| {
            !id.is_empty()
                && id.len() <= 128
                && id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
        };
        if !safe(thread) || !safe(item) || turn.is_some_and(|turn| !safe(turn)) {
            return None;
        }
        let mut path = root.join(thread);
        if let Some(turn) = turn {
            path.push(turn);
        }
        Some(path.join(format!("{item}.json")))
    }
}

fn read_task_notices(path: &Path) -> io::Result<Vec<TaskNotice>> {
    let file = match OpenOptions::new().read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let info = file.metadata()?;
    let invalid = || io::Error::other("Invalid saved Claude task notices");
    if !info.is_file() || info.len() > TASK_NOTICE_FILE_LIMIT || info.permissions().mode() & 0o077 != 0 {
        return Err(invalid());
    }
    let notices: Vec<TaskNotice> = serde_json::from_reader(file.take(TASK_NOTICE_FILE_LIMIT))?;
    if notices.len() > TASK_NOTICE_LIMIT || notices.iter().any(|notice| {
        !claude_store::is_uuid(&notice.id) || notice.text.is_empty() || notice.text.len() > 1024
    }) {
        return Err(invalid());
    }
    Ok(notices)
}

fn private_directory(path: &Path) -> Option<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .ok()?;
    let info = fs::symlink_metadata(path).ok()?;
    (info.is_dir() && info.permissions().mode() & 0o077 == 0).then_some(())
}

fn write_atomic(path: &Path, write: impl FnOnce(&mut File) -> io::Result<()>) -> io::Result<()> {
    static SERIAL: AtomicU64 = AtomicU64::new(0);
    let serial = SERIAL.fetch_add(1, Ordering::Relaxed);
    let temp = path.with_file_name(format!(".{}-{serial}.tmp", std::process::id()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp)?;
    let result = write(&mut file)
        .and_then(|()| file.flush())
        .and_then(|()| fs::rename(&temp, path));
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_inline_images_do_not_create_any_cache_files() -> io::Result<()> {
        let path = std::env::temp_dir().join(crate::claude_store::new_session_id()?);
        let store = ReplyStore::new(Some(path.clone()));
        for url in [
            "https://example.com/image.png",
            "file:///tmp/image.png",
            "data:image/png;base64,!!!",
            "data:image/png;base64,R0lGODlh",
            "data:image/svg+xml;base64,PHN2Zy8+",
        ] {
            assert_eq!(store.inline_image(url), None);
        }
        let oversized = "A".repeat((IMAGE_PREVIEW_LIMIT as usize).div_ceil(3) * 4 + 4);
        assert_eq!(
            store.inline_image(&format!("data:image/png;base64,{oversized}")),
            None
        );
        assert!(!path.exists());
        Ok(())
    }
}
