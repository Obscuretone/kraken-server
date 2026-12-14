//! Local transcript checkpoints. Provider context never reads these files.

use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

#[derive(Clone)]
pub(crate) struct ArchiveStore(
    pub(super) Option<PathBuf>,
    pub(super) Option<PathBuf>,
    pub(super) Option<PathBuf>,
);

pub(crate) fn import_root(profile: &Path) -> PathBuf {
    profile.join(".kraken-chat-imports")
}

impl ArchiveStore {
    fn path(&self, thread: &str) -> Option<PathBuf> {
        let digest = Sha256::digest(thread.as_bytes());
        Some(self.0.as_ref()?.join(format!("{digest:x}.history")))
    }

    pub(crate) fn files(&self, thread: &str) -> io::Result<Vec<PathBuf>> {
        let mut files = Vec::new();
        if let Some(path) = self.path(thread) {
            files.extend(
                parts(&path.with_extension("history.d"))?
                    .into_iter()
                    .map(|(_, file)| file),
            );
            if path.try_exists()? {
                files.push(path);
            }
        }
        if let Some(folder) = self.imported(thread)
            && folder.join("published").try_exists()?
        {
            files.extend(
                parts(&folder.join("history"))?
                    .into_iter()
                    .map(|(_, file)| file),
            );
        }
        Ok(files)
    }

    pub(super) fn read(&self, thread: &str) -> io::Result<Option<Archive>> {
        let files = self.files(thread)?;
        if files.is_empty() {
            Ok(None)
        } else {
            Archive::open(files).map(Some)
        }
    }

    pub(super) fn begin(&self, thread: &str) -> io::Result<Option<Checkpoint>> {
        let Some(path) = self.path(thread) else {
            return Ok(None);
        };
        let folder = path.with_extension("history.d");
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&folder)?;
        let index = parts(&folder)?.first().map_or(0, |(index, _)| *index + 1);
        let staging = folder.join(crate::claude_store::new_session_id()?);
        Checkpoint::new(folder.join(format!("{index:016x}.part")), staging).map(Some)
    }

    pub(super) fn remove(&self, thread: &str) -> io::Result<()> {
        if let Some(path) = self.path(thread) {
            absent_ok(fs::remove_file(&path))?;
            absent_ok(fs::remove_dir_all(path.with_extension("history.d")))?;
        }
        if let Some(folder) = self.imported(thread)
            && folder.join("published").try_exists()?
        {
            absent_ok(fs::remove_dir_all(folder.join("history")))?;
            absent_ok(fs::remove_dir_all(folder.join("images")))?;
            absent_ok(fs::remove_file(folder.join("rollout.jsonl")))?;
        }
        Ok(())
    }

    fn imported(&self, thread: &str) -> Option<PathBuf> {
        if crate::claude_store::is_thread(thread) {
            return self.2.as_ref().map(|root| root.join(thread));
        }
        let root = self.1.as_ref()?;
        crate::claude_store::is_uuid(thread).then(|| root.join(thread))
    }
}

fn absent_ok(result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn parts(folder: &Path) -> io::Result<Vec<(u64, PathBuf)>> {
    let entries = match fs::read_dir(folder) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut files = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if path.extension().and_then(|value| value.to_str()) != Some("part") {
            continue;
        }
        let number = path
            .file_stem()
            .and_then(|value| value.to_str())
            .and_then(|value| u64::from_str_radix(value, 16).ok())
            .filter(|number| *number < u64::MAX)
            .ok_or_else(invalid_archive)?;
        files.push((number, path));
    }
    files.sort_unstable_by(|a, b| b.0.cmp(&a.0));
    Ok(files)
}

/// The index reads past each payload with a seek. A wide tool result is only
/// decoded when its page is displayed.
pub(super) struct Archive {
    files: Vec<PathBuf>,
    turns: Vec<Entry>,
    positions: HashMap<String, usize>,
}

struct Entry {
    id: String,
    file: usize,
    offset: u64,
    length: u64,
}

impl Archive {
    fn open(files: Vec<PathBuf>) -> io::Result<Self> {
        let mut turns = Vec::new();
        let mut positions = HashMap::new();
        let mut header = String::new();
        for (index, path) in files.iter().enumerate() {
            let file = File::open(path)?;
            let length = file.metadata()?.len();
            let mut file = BufReader::new(file);
            while file.stream_position()? < length {
                header.clear();
                (&mut file).take(256).read_line(&mut header)?;
                let (id, bytes) = header
                    .strip_suffix('\n')
                    .and_then(|line| line.split_once('\t'))
                    .ok_or_else(invalid_archive)?;
                let bytes: u64 = bytes.parse().map_err(|_| invalid_archive())?;
                let offset = file.stream_position()?;
                let end = offset
                    .checked_add(bytes)
                    .filter(|end| *end <= length)
                    .ok_or_else(invalid_archive)?;
                if !valid_key(id) {
                    return Err(invalid_archive());
                }
                if !positions.contains_key(id) {
                    positions.insert(id.to_owned(), turns.len());
                    turns.push(Entry {
                        id: id.to_owned(),
                        file: index,
                        offset,
                        length: bytes,
                    });
                }
                file.seek_relative(i64::try_from(end - offset).map_err(|_| invalid_archive())?)?;
            }
        }
        Ok(Self {
            files,
            turns,
            positions,
        })
    }

    pub(super) fn contains(&self, id: &str) -> bool {
        self.positions.contains_key(id)
    }

    pub(super) fn is_empty(&self) -> bool {
        self.turns.is_empty()
    }

    pub(super) fn page(
        &mut self,
        after: Option<&str>,
        limit: usize,
    ) -> io::Result<(Vec<Value>, Option<String>)> {
        let start = match after {
            Some(id) => self
                .positions
                .get(id)
                .map(|index| index + 1)
                .ok_or_else(invalid_archive)?,
            None => 0,
        };
        let end = (start + limit).min(self.turns.len());
        let mut data = Vec::with_capacity(end - start);
        let mut opened = None;
        for entry in &self.turns[start..end] {
            if opened
                .as_ref()
                .is_none_or(|(index, _)| *index != entry.file)
            {
                opened = Some((
                    entry.file,
                    BufReader::new(File::open(&self.files[entry.file])?),
                ));
            }
            let (_, file) = opened.as_mut().expect("opened transcript file");
            file.seek(SeekFrom::Start(entry.offset))?;
            let mut input = file.take(entry.length);
            data.push(serde_json::from_reader(&mut input)?);
        }
        let next = (end < self.turns.len()).then(|| self.turns[end - 1].id.clone());
        Ok((data, next))
    }
}

pub(super) struct Checkpoint {
    file: File,
    path: PathBuf,
    staging: PathBuf,
}

impl Checkpoint {
    fn new(path: PathBuf, staging: PathBuf) -> io::Result<Self> {
        let file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&staging)?;
        Ok(Self {
            file,
            path,
            staging,
        })
    }

    pub(super) fn push(&mut self, id: &str, turn: &Value) -> io::Result<()> {
        if !valid_key(id) {
            return Err(invalid_archive());
        }
        let data = serde_json::to_vec(turn)?;
        writeln!(self.file, "{id}\t{}", data.len())?;
        self.file.write_all(&data)
    }

    pub(super) fn finish(self) -> io::Result<()> {
        if self.file.metadata()?.len() == 0 {
            return Ok(());
        }
        self.file.sync_all()?;
        // Publish the new turns at once without overwriting any concurrent writer.
        fs::hard_link(&self.staging, &self.path)?;
        File::open(self.path.parent().expect("archive folder"))?.sync_all()
    }
}

impl Drop for Checkpoint {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.staging);
    }
}

pub(crate) fn valid_key(key: &str) -> bool {
    !key.is_empty() && key.len() <= 128 && !key.chars().any(char::is_control)
}

fn invalid_archive() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid saved transcript checkpoint",
    )
}
