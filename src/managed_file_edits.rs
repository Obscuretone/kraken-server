use crate::claude_store::new_session_id;
use crate::git_view::managed_file_diff;
use crate::workspace_file::{open_entry, open_workspace_directory};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, VecDeque};
use std::ffi::{CStr, CString, OsStr};
use std::fs::{self, DirBuilder, File, Metadata};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const FILE_LIMIT: usize = 96 * 1024;
const ATTRIBUTE_LIMIT: usize = 256 * 1024;
const MAX_OFFERS: usize = 32;
const MAX_RECEIPTS: usize = 64;
const REFRESH: &str =
    "The file or its workspace changed. Reopen the file before approving an edit.";
const STAGED_FILE: &CStr = c"file";

#[derive(Deserialize, Serialize)]
#[serde(tag = "step", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    Read {
        path: String,
    },
    Prepare {
        path: String,
        revision: String,
        text: String,
    },
    Approve {
        id: String,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Response {
    File {
        text: Option<String>,
        revision: String,
    },
    Preview {
        edit: Preview,
    },
    Applied {
        path: String,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Preview {
    pub id: String,
    pub path: String,
    pub create: bool,
    pub diff: String,
}

struct Offer {
    path: String,
    revision: String,
    text: String,
    expires: Instant,
}

#[derive(Default)]
struct State {
    offers: BTreeMap<String, Offer>,
    receipts: VecDeque<(String, String)>,
}

pub(crate) struct Editor {
    workspace: PathBuf,
    root: File,
    scratch: PathBuf,
    state: Mutex<State>,
}

impl Editor {
    pub(crate) fn open(workspace: &Path, scratch: &Path) -> io::Result<Self> {
        Ok(Self {
            workspace: workspace.to_owned(),
            root: open_workspace_directory(workspace)?,
            scratch: scratch.to_owned(),
            state: Mutex::default(),
        })
    }

    pub(crate) fn request(&self, request: Request) -> io::Result<Response> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| io::Error::other("File editing is unavailable."))?;
        match request {
            Request::Read { path } => {
                let (site, file) = self.current(&path)?;
                Ok(Response::File {
                    revision: site.revision(file.as_ref())?,
                    text: file.map(|file| file.text),
                })
            }
            Request::Prepare {
                path,
                revision,
                text,
            } => {
                validate_text(&text)?;
                let (site, file) = self.current(&path)?;
                if site.revision(file.as_ref())? != revision {
                    return changed();
                }
                if file.as_ref().is_some_and(|file| file.text == text) {
                    return Err(io::Error::other("The file has no changes to review."));
                }
                let now = Instant::now();
                state.offers.retain(|_, offer| offer.expires > now);
                if state.offers.len() >= MAX_OFFERS {
                    return Err(io::Error::other(
                        "Too many workspace edits are waiting for a decision.",
                    ));
                }
                let before = file.as_ref().map(|file| file.text.as_str());
                let diff = self.diff(before, &text)?;
                let id = new_session_id()?;
                let edit = Preview {
                    id: id.clone(),
                    path: path.clone(),
                    create: file.is_none(),
                    diff,
                };
                state.offers.insert(
                    id,
                    Offer {
                        path,
                        revision,
                        text,
                        expires: now + Duration::from_secs(180),
                    },
                );
                Ok(Response::Preview { edit })
            }
            Request::Approve { id } => {
                if let Some((_, path)) = state.receipts.iter().find(|(saved, _)| saved == &id) {
                    return Ok(Response::Applied { path: path.clone() });
                }
                let offer = state
                    .offers
                    .remove(&id)
                    .filter(|offer| offer.expires > Instant::now())
                    .ok_or_else(|| {
                        io::Error::other("This file review expired. Review the change again.")
                    })?;
                self.apply(&offer, || {})?;
                state.receipts.push_back((id, offer.path.clone()));
                if state.receipts.len() > MAX_RECEIPTS {
                    state.receipts.pop_front();
                }
                Ok(Response::Applied { path: offer.path })
            }
        }
    }

    fn current(&self, path: &str) -> io::Result<(Site, Option<Current>)> {
        let site = self.site(path)?;
        let current = read_current(&site.parent, &site.leaf)?;
        Ok((site, current))
    }

    fn site(&self, path: &str) -> io::Result<Site> {
        if path.len() > 4096
            || path.chars().any(char::is_control)
            || path.split('/').any(|part| {
                part.is_empty()
                    || part == "."
                    || part == ".."
                    || part.eq_ignore_ascii_case(".git")
                    || part.starts_with(".kraken-edit-")
            })
        {
            return Err(io::Error::other(
                "Choose a relative file path inside this workspace.",
            ));
        }
        let workspace = open_workspace_directory(&self.workspace)?;
        if identity(&workspace)? != identity(&self.root)? {
            return changed();
        }
        let mut parent = workspace;
        let mut components = path.split('/').map(OsStr::new);
        let leaf = components
            .next_back()
            .expect("validated relative file path")
            .to_owned();
        for component in components {
            let next = open_entry(&parent, component, libc::O_DIRECTORY)?;
            refuse_git_alias(&parent, &next)?;
            parent = next;
        }
        Ok(Site { parent, leaf })
    }

    fn diff(&self, before: Option<&str>, after: &str) -> io::Result<String> {
        if before.is_none() && after.is_empty() {
            return Ok("Create an empty file.".into());
        }
        let path = self
            .scratch
            .join(format!(".kraken-edit-{}", new_session_id()?));
        DirBuilder::new().mode(0o700).create(&path)?;
        let temp = PreviewDirectory(path);
        fs::write(temp.0.join("before"), before.unwrap_or_default())?;
        fs::write(temp.0.join("after"), after)?;
        managed_file_diff(&temp.0)
    }

    fn apply(&self, offer: &Offer, before_switch: impl FnOnce()) -> io::Result<()> {
        let (site, original) = self.current(&offer.path)?;
        if site.revision(original.as_ref())? != offer.revision {
            return changed();
        }
        let mut stage = Staged::open(&site.parent)?;
        let mut candidate = stage.write(&offer.text)?;
        if let Some(file) = &original {
            copy_metadata(file, &candidate)?;
        }
        candidate.flush()?;
        candidate.sync_all()?;
        let prepared = read_current(&stage.directory, OsStr::new("file"))?
            .ok_or_else(|| io::Error::other("The staged workspace edit disappeared."))?;
        if prepared.text != offer.text {
            return changed();
        }
        let (latest_site, latest) = self.current(&offer.path)?;
        if identity(&latest_site.parent)? != identity(&site.parent)?
            || latest_site.revision(latest.as_ref())? != offer.revision
        {
            return changed();
        }
        let leaf = CString::new(site.leaf.as_encoded_bytes())?;
        before_switch();
        let Some(original) = original else {
            // A hard link publishes a new file atomically and refuses any name collision.
            let result = unsafe {
                libc::linkat(
                    stage.directory.as_raw_fd(),
                    STAGED_FILE.as_ptr(),
                    site.parent.as_raw_fd(),
                    leaf.as_ptr(),
                    0,
                )
            };
            return syscall(result).map_err(conflict);
        };
        exchange(&stage.directory, STAGED_FILE, &site.parent, &leaf).map_err(conflict)?;
        stage.retain = true;
        // Check the inode actually displaced by the exchange. A pre-check alone misses
        // a concurrent rename between validation and publication.
        let original_parent = identity(&site.parent);
        if matches_current(&stage.directory, OsStr::new("file"), &original)
            && self
                .site(&offer.path)
                .and_then(|fresh| identity(&fresh.parent))
                .is_ok_and(|latest| original_parent.is_ok_and(|expected| expected == latest))
        {
            stage.retain = false;
            return Ok(());
        }
        if matches_current(&site.parent, &site.leaf, &prepared)
            && exchange(&stage.directory, STAGED_FILE, &site.parent, &leaf).is_ok()
            && matches_current(&stage.directory, OsStr::new("file"), &prepared)
        {
            stage.retain = false;
            return changed();
        }
        let recovery = Path::new(&offer.path)
            .with_file_name(&stage.name)
            .join("file");
        Err(io::Error::other(format!(
            "A concurrent replacement prevented automatic recovery. The displaced file is stored at {}.",
            recovery.display()
        )))
    }
}

struct Site {
    parent: File,
    leaf: std::ffi::OsString,
}

impl Site {
    fn revision(&self, file: Option<&Current>) -> io::Result<String> {
        let hash = Sha256::digest(serde_json::to_vec(&(
            identity(&self.parent)?,
            file.map(|file| &file.stamp),
        ))?);
        Ok(format!("{hash:x}"))
    }
}

struct Current {
    file: File,
    text: String,
    stamp: Stamp,
}

#[derive(Serialize, PartialEq, Eq)]
struct Stamp {
    inode: (u64, u64),
    mode: u32,
    uid: u32,
    gid: u32,
    size: u64,
    modified: (i64, i64),
    changed: (i64, i64),
    checksum: [u8; 32],
    attributes: [u8; 32],
}

impl Stamp {
    fn from(metadata: &Metadata, text: &str, attributes: [u8; 32]) -> Self {
        Self {
            inode: (metadata.dev(), metadata.ino()),
            mode: metadata.mode(),
            uid: metadata.uid(),
            gid: metadata.gid(),
            size: metadata.len(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
            checksum: Sha256::digest(text.as_bytes()).into(),
            attributes,
        }
    }
}

fn identity(file: &File) -> io::Result<(u64, u64)> {
    let stat = file.metadata()?;
    Ok((stat.dev(), stat.ino()))
}

fn refuse_git_alias(parent: &File, file: &File) -> io::Result<()> {
    if let Ok(git) = open_entry(parent, OsStr::new(".git"), libc::O_NONBLOCK)
        && identity(&git)? == identity(file)?
    {
        return Err(io::Error::other(
            "Git metadata cannot be edited from a managed workspace.",
        ));
    }
    Ok(())
}

fn read_current(parent: &File, name: &OsStr) -> io::Result<Option<Current>> {
    let mut file = match open_entry(parent, name, libc::O_NONBLOCK) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    refuse_git_alias(parent, &file)?;
    let before = file.metadata()?;
    if !before.is_file()
        || before.nlink() != 1
        || before.uid() != unsafe { libc::geteuid() }
        || before.mode() & 0o7000 != 0
        || before.mode() & 0o200 == 0
    {
        return Err(io::Error::other(
            "Choose a writable regular file owned by the workspace owner.",
        ));
    }
    let mut text = String::new();
    (&mut file)
        .take(FILE_LIMIT as u64 + 1)
        .read_to_string(&mut text)
        .map_err(|error| {
            if error.kind() == io::ErrorKind::InvalidData {
                io::Error::other("Managed edits support readable UTF-8 text files.")
            } else {
                error
            }
        })?;
    validate_text(&text)?;
    let attrs = attribute_digest(&file)?;
    let stamp = Stamp::from(&before, &text, attrs);
    let after = file.metadata()?;
    if before.nlink() != after.nlink()
        || stamp != Stamp::from(&after, &text, attrs)
        || after.len() != text.len() as u64
    {
        return changed();
    }
    Ok(Some(Current { file, text, stamp }))
}

fn matches_current(parent: &File, name: &OsStr, expected: &Current) -> bool {
    let Ok(Some(mut result)) = read_current(parent, name) else {
        return false;
    };
    // Renaming an inode can advance its change time while leaving its data intact.
    result.stamp.changed = expected.stamp.changed;
    result.stamp == expected.stamp
}

fn validate_text(text: &str) -> io::Result<()> {
    if text.len() > FILE_LIMIT
        || text
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
    {
        return Err(io::Error::other("Use readable UTF-8 text up to 96 KiB."));
    }
    Ok(())
}

struct PreviewDirectory(PathBuf);

impl Drop for PreviewDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Staged<'a> {
    parent: &'a File,
    name: String,
    directory: File,
    retain: bool,
}

impl<'a> Staged<'a> {
    fn open(parent: &'a File) -> io::Result<Self> {
        let name = format!(".kraken-edit-{}", new_session_id()?);
        let entry = CString::new(name.as_bytes())?;
        syscall(unsafe { libc::mkdirat(parent.as_raw_fd(), entry.as_ptr(), 0o700) })?;
        let directory = match open_entry(parent, OsStr::new(&name), libc::O_DIRECTORY) {
            Ok(directory) => directory,
            Err(error) => {
                unsafe { libc::unlinkat(parent.as_raw_fd(), entry.as_ptr(), libc::AT_REMOVEDIR) };
                return Err(error);
            }
        };
        Ok(Self {
            parent,
            name,
            directory,
            retain: false,
        })
    }

    fn write(&self, text: &str) -> io::Result<File> {
        let fd = unsafe {
            libc::openat(
                self.directory.as_raw_fd(),
                STAGED_FILE.as_ptr(),
                libc::O_WRONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_CREAT | libc::O_EXCL,
                0o600,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut file = unsafe { File::from_raw_fd(fd) };
        file.write_all(text.as_bytes())?;
        Ok(file)
    }
}

impl Drop for Staged<'_> {
    fn drop(&mut self) {
        if self.retain {
            return;
        }
        if let Ok(name) = CString::new(self.name.as_bytes()) {
            unsafe {
                libc::unlinkat(self.directory.as_raw_fd(), STAGED_FILE.as_ptr(), 0);
                libc::unlinkat(self.parent.as_raw_fd(), name.as_ptr(), libc::AT_REMOVEDIR);
            }
        }
    }
}

fn exchange(from: &File, old: &CStr, to: &File, new: &CStr) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    let result = unsafe {
        libc::renameatx_np(
            from.as_raw_fd(),
            old.as_ptr(),
            to.as_raw_fd(),
            new.as_ptr(),
            libc::RENAME_SWAP,
        )
    };
    #[cfg(target_os = "linux")]
    let result = unsafe {
        libc::renameat2(
            from.as_raw_fd(),
            old.as_ptr(),
            to.as_raw_fd(),
            new.as_ptr(),
            libc::RENAME_EXCHANGE,
        )
    };
    syscall(result)
}

fn syscall(result: libc::c_int) -> io::Result<()> {
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn changed<T>() -> io::Result<T> {
    Err(io::Error::other(REFRESH))
}

fn conflict(error: io::Error) -> io::Error {
    if matches!(
        error.kind(),
        io::ErrorKind::AlreadyExists | io::ErrorKind::NotFound
    ) {
        io::Error::other(REFRESH)
    } else {
        error
    }
}

type Attributes = BTreeMap<Vec<u8>, Vec<u8>>;

fn attribute_digest(file: &File) -> io::Result<[u8; 32]> {
    let mut digest = Sha256::new();
    for (name, value) in attributes(file)? {
        digest.update(name.len().to_be_bytes());
        digest.update(name);
        digest.update(value.len().to_be_bytes());
        digest.update(value);
    }
    Ok(digest.finalize().into())
}

fn attributes(file: &File) -> io::Result<Attributes> {
    let fd = file.as_raw_fd();
    let mut names = vec![0; 64 * 1024];
    let length = unsafe {
        #[cfg(target_os = "macos")]
        {
            libc::flistxattr(fd, names.as_mut_ptr().cast(), names.len(), 0)
        }
        #[cfg(target_os = "linux")]
        {
            libc::flistxattr(fd, names.as_mut_ptr().cast(), names.len())
        }
    };
    if length < 0 {
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::Unsupported {
            return Ok(BTreeMap::new());
        }
        return Err(error);
    }
    names.truncate(length as usize);
    let mut attributes = BTreeMap::new();
    let mut total = names.len();
    for name in names.split_inclusive(|&byte| byte == 0) {
        let key = CStr::from_bytes_with_nul(name).map_err(io::Error::other)?;
        let mut value = vec![0; 64 * 1024];
        let length = unsafe {
            #[cfg(target_os = "macos")]
            {
                libc::fgetxattr(
                    fd,
                    key.as_ptr(),
                    value.as_mut_ptr().cast(),
                    value.len(),
                    0,
                    0,
                )
            }
            #[cfg(target_os = "linux")]
            {
                libc::fgetxattr(fd, key.as_ptr(), value.as_mut_ptr().cast(), value.len())
            }
        };
        if length < 0 {
            return Err(io::Error::last_os_error());
        }
        total += length as usize;
        if total > ATTRIBUTE_LIMIT {
            return Err(io::Error::other(
                "The file has too much metadata to preserve.",
            ));
        }
        value.truncate(length as usize);
        value.shrink_to_fit();
        attributes.insert(name.to_vec(), value);
    }
    Ok(attributes)
}

fn copy_metadata(original: &Current, copy: &File) -> io::Result<()> {
    let fd = copy.as_raw_fd();
    if copy.metadata()?.gid() != original.stamp.gid {
        syscall(unsafe { libc::fchown(fd, original.stamp.uid, original.stamp.gid) })?;
    }
    syscall(unsafe { libc::fchmod(fd, (original.stamp.mode & 0o777) as libc::mode_t) })?;
    #[cfg(target_os = "macos")]
    syscall(unsafe {
        libc::fcopyfile(
            original.file.as_raw_fd(),
            fd,
            std::ptr::null_mut(),
            libc::COPYFILE_METADATA,
        )
    })?;
    #[cfg(target_os = "linux")]
    {
        let previous = attributes(&original.file)?;
        let staged = attributes(copy)?;
        for name in staged.keys().filter(|name| !previous.contains_key(*name)) {
            let name = CStr::from_bytes_with_nul(name).map_err(io::Error::other)?;
            syscall(unsafe { libc::fremovexattr(fd, name.as_ptr()) })?;
        }
        for (name, value) in previous
            .iter()
            .filter(|(name, value)| staged.get(*name) != Some(*value))
        {
            let name = CStr::from_bytes_with_nul(name).map_err(io::Error::other)?;
            syscall(unsafe {
                libc::fsetxattr(fd, name.as_ptr(), value.as_ptr().cast(), value.len(), 0)
            })?;
        }
    }
    let metadata = copy.metadata()?;
    let attrs = attribute_digest(copy)?;
    if metadata.mode() != original.stamp.mode
        || metadata.uid() != original.stamp.uid
        || metadata.gid() != original.stamp.gid
        || attrs != original.stamp.attributes
    {
        return Err(io::Error::other(
            "The workspace owner could not preserve the file metadata.",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replacement_at_publication_is_restored_without_losing_the_concurrent_file() -> io::Result<()>
    {
        let root = std::env::temp_dir()
            .canonicalize()?
            .join(format!("kraken-edit-test-{}", new_session_id()?));
        DirBuilder::new().mode(0o700).create(&root)?;
        let _cleanup = PreviewDirectory(root.clone());
        let workspace = root.join("workspace");
        fs::create_dir(&workspace)?;
        let path = workspace.join("notes.txt");
        fs::write(&path, "original\n")?;
        let service = Editor::open(&workspace, &root)?;
        let (site, before) = service.current("notes.txt")?;
        let offer = Offer {
            path: "notes.txt".into(),
            revision: site.revision(before.as_ref())?,
            text: "reviewed\n".into(),
            expires: Instant::now() + Duration::from_secs(60),
        };
        let concurrent = workspace.join("concurrent");
        fs::write(&concurrent, "replacement from another writer\n")?;
        let error = service
            .apply(&offer, || fs::rename(&concurrent, &path).unwrap())
            .unwrap_err();
        assert_eq!(error.to_string(), REFRESH);
        assert_eq!(
            fs::read_to_string(&path)?,
            "replacement from another writer\n"
        );
        assert_eq!(fs::read_dir(&workspace)?.count(), 1);
        Ok(())
    }
}
