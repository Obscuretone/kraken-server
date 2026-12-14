//! Per-profile source fences. An accepted release is immutable across owners and restarts.

use crate::claude_store::{is_uuid, new_session_id};
use crate::engine::CodexCatalogHandoff;
use crate::workspace_file::{open_entry, open_workspace_directory};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use ed25519_compact::{KeyPair, PublicKey, Seed, Signature};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};

const DIRECTORY: &str = ".kraken-writer-fences";
const MAX_RECORD: u64 = 16 * 1024;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Transfer {
    pub thread: String,
    pub id: String,
    pub provider: String,
    pub source_workspace: PathBuf,
    pub source_epoch: String,
    pub destination_owner: String,
    pub destination_workspace: PathBuf,
    pub destination_epoch: String,
    pub manifest_sha256: [u8; 32],
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destination_key: Option<[u8; 32]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control: Option<crate::chat_control::Handoff>,
}

impl Transfer {
    fn valid(&self) -> bool {
        [
            &self.id,
            &self.source_epoch,
            &self.destination_epoch,
        ]
        .into_iter()
        .all(|id| is_uuid(id))
            && fence_key(&self.thread).as_deref() == Some(self.thread.as_str())
            && valid_path(&self.source_workspace)
            && valid_path(&self.destination_workspace)
            && !self.provider.is_empty()
            && self.provider.len() <= 96
            && self
                .provider
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_-.".contains(&byte))
            && !self.destination_owner.is_empty()
            && self.destination_owner.len() <= 256
            && !self.destination_owner.chars().any(char::is_control)
            && self.control.as_ref().is_none_or(|control| control.validate().is_ok())
    }
}

/// App Server thread IDs are UUIDs. Equivalent UUID spellings use the same fence.
pub(crate) fn thread_key(thread: &str) -> Option<Cow<'_, str>> {
    let thread = thread
        .strip_prefix("urn:uuid:")
        .or_else(|| thread.strip_prefix('{').and_then(|id| id.strip_suffix('}')))
        .unwrap_or(thread);
    if is_uuid(thread) {
        return Some(if thread.bytes().any(|byte| byte.is_ascii_uppercase()) {
            Cow::Owned(thread.to_ascii_lowercase())
        } else {
            Cow::Borrowed(thread)
        });
    }
    if thread.len() != 32 || !thread.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    Some(Cow::Owned(
        format!(
            "{}-{}-{}-{}-{}",
            &thread[..8],
            &thread[8..12],
            &thread[12..16],
            &thread[16..20],
            &thread[20..],
        )
        .to_ascii_lowercase(),
    ))
}

fn fence_key(thread: &str) -> Option<Cow<'_, str>> {
    if crate::claude_store::is_thread(thread) {
        Some(if thread.bytes().any(|byte| byte.is_ascii_uppercase()) {
            Cow::Owned(thread.to_ascii_lowercase())
        } else {
            Cow::Borrowed(thread)
        })
    } else {
        thread_key(thread)
    }
}

fn valid_path(path: &Path) -> bool {
    path.is_absolute()
        && path
            .components()
            .all(|part| matches!(part, Component::RootDir | Component::Normal(_)))
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseReceipt {
    version: u8,
    pub transfer: Transfer,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseProof {
    pub receipt: ReleaseReceipt,
    pub signature: String,
}

impl ReleaseProof {
    fn signed_bytes(receipt: &ReleaseReceipt) -> io::Result<Vec<u8>> {
        let mut bytes = if crate::claude_store::is_thread(&receipt.transfer.thread) {
            b"Kraken Claude release receipt v1\0".to_vec()
        } else {
            b"Kraken Codex release receipt v1\0".to_vec()
        };
        serde_json::to_writer(&mut bytes, receipt)?;
        Ok(bytes)
    }

    pub(crate) fn verify(&self, key: &[u8; 32]) -> io::Result<()> {
        if self.receipt.version != 1 || !self.receipt.transfer.valid() || self.signature.len() != 88
        {
            return Err(invalid());
        }
        let bytes = STANDARD.decode(&self.signature).map_err(|_| invalid())?;
        let signature = Signature::from_slice(&bytes).map_err(|_| invalid())?;
        PublicKey::from_slice(key)
            .map_err(|_| invalid())?
            .verify(Self::signed_bytes(&self.receipt)?, &signature)
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "The source release signature did not verify.",
                )
            })
    }
}

#[derive(Clone)]
pub struct Fences(PathBuf);

impl Fences {
    pub fn for_profile(profile: &Path) -> Self {
        Self(profile.join(DIRECTORY))
    }

    pub(crate) fn release_key(&self) -> io::Result<[u8; 32]> {
        Ok(*self.signing_key()?.pk)
    }

    pub(crate) fn release_proof(&self, transfer: &Transfer) -> io::Result<Option<ReleaseProof>> {
        let Some(receipt) = self.receipt(transfer)? else {
            return Ok(None);
        };
        let signature = self
            .signing_key()?
            .sk
            .sign(ReleaseProof::signed_bytes(&receipt)?, None);
        Ok(Some(ReleaseProof {
            receipt,
            signature: STANDARD.encode(signature.as_ref()),
        }))
    }

    fn signing_key(&self) -> io::Result<KeyPair> {
        let directory = self.create_directory()?;
        let read = || {
            let mut file = open_entry(&directory, "release.key".as_ref(), libc::O_NONBLOCK)?;
            let metadata = file.metadata()?;
            if !metadata.is_file()
                || metadata.uid() != uid()
                || metadata.mode() & 0o777 != 0o600
                || metadata.len() != 32
            {
                return Err(invalid());
            }
            let mut bytes = [0; 32];
            file.read_exact(&mut bytes)?;
            Ok(bytes)
        };
        let bytes = match read() {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                use std::io::Write;
                let mut seed = [0; 32];
                File::open("/dev/urandom")?.read_exact(&mut seed)?;
                let path = self.0.join(format!(".key-{}", new_session_id()?));
                let mut temporary = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&path)?;
                let written = (|| {
                    temporary.write_all(&seed)?;
                    temporary.sync_all()?;
                    match fs::hard_link(&path, self.0.join("release.key")) {
                        Ok(()) => Ok(()),
                        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
                        Err(error) => Err(error),
                    }
                })();
                let _ = fs::remove_file(path);
                written?;
                read()?
            }
            Err(error) => return Err(error),
        };
        self.sync(&directory)?;
        KeyPair::try_from_seed(Seed::new(bytes)).map_err(|_| invalid())
    }

    pub(crate) fn writer_lease(&self, thread: &str, exclusive: bool) -> io::Result<File> {
        let thread = fence_key(thread).ok_or_else(invalid)?;
        self.create_directory()?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(self.0.join(format!("{thread}.admission")))?;
        let metadata = lock.metadata()?;
        if !metadata.is_file() || metadata.uid() != uid() || metadata.mode() & 0o777 != 0o600 {
            return Err(invalid());
        }
        let kind = if exclusive {
            libc::LOCK_EX
        } else {
            libc::LOCK_SH
        };
        if unsafe { libc::flock(lock.as_raw_fd(), kind | libc::LOCK_NB) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(lock)
    }

    pub(crate) fn publication_pending(&self, thread: &str) -> io::Result<bool> {
        let Some(thread) = fence_key(thread) else {
            return Ok(false);
        };
        let profile = self.0.parent().ok_or_else(invalid)?;
        let target = crate::engine::import_root(profile).join(thread.as_ref());
        Ok(target.try_exists()? && !target.join("published").try_exists()?)
    }

    pub fn catalog_handoff(&self, thread: &str) -> io::Result<CodexCatalogHandoff> {
        let thread = fence_key(thread).ok_or_else(invalid)?;
        if self.released(&thread)? {
            Ok(CodexCatalogHandoff::Released)
        } else if self.publication_pending(&thread)? {
            Ok(CodexCatalogHandoff::PendingPublication)
        } else {
            Ok(CodexCatalogHandoff::Local)
        }
    }

    /// Presence is enough to refuse writes. A corrupt or inaccessible record
    /// must never make a previously handed-off chat writable.
    pub fn released(&self, thread: &str) -> io::Result<bool> {
        let Some(thread) = fence_key(thread) else {
            return Ok(false);
        };
        let Some(directory) = self.directory()? else {
            return Ok(false);
        };
        self.read(&directory, &thread)
            .map(|receipt| receipt.is_some())
    }

    /// The receipt this profile wrote when it gave `thread` away, if any.
    pub(crate) fn released_to(&self, thread: &str) -> io::Result<Option<ReleaseReceipt>> {
        let thread = fence_key(thread).ok_or_else(invalid)?;
        let Some(directory) = self.directory()? else {
            return Ok(None);
        };
        self.read(&directory, &thread)
    }

    /// Call only after a returning chat is durably published here. The old
    /// receipt stays beside the fence as a record of the earlier release.
    pub(crate) fn rejoin(&self, thread: &str) -> io::Result<()> {
        let thread = fence_key(thread).ok_or_else(invalid)?;
        let directory = self.directory()?.ok_or_else(invalid)?;
        if let Some(receipt) = self.read(&directory, &thread)? {
            fs::rename(self.0.join(thread.as_ref()), self.0.join(format!("{thread}.returned-{}", receipt.transfer.id)))?;
        }
        self.sync(&directory)
    }

    /// Recover the exact receipt on the trusted source connection. A newly
    /// started owner may recover a release committed under the old epoch.
    pub fn receipt(&self, transfer: &Transfer) -> io::Result<Option<ReleaseReceipt>> {
        if !transfer.valid() {
            return Err(invalid());
        }
        let Some(directory) = self.directory()? else {
            return Ok(None);
        };
        let current = self.read(&directory, &transfer.thread)?;
        let receipt = if current.as_ref().is_some_and(|receipt| &receipt.transfer == transfer) {
            current
        } else {
            self.read_named(&directory, &transfer.thread, &format!("{}.returned-{}", transfer.thread, transfer.id))?
        };
        if let Some(released) = receipt.filter(|receipt| &receipt.transfer == transfer) {
            self.sync(&directory)?;
            return Ok(Some(released));
        }
        Ok(None)
    }

    /// Call only after the current source owner has held write admission and
    /// rechecked quiescence and the selected manifest. A competing release
    /// cannot replace this record, even across processes.
    pub fn commit(&self, transfer: Transfer) -> io::Result<ReleaseReceipt> {
        self.commit_if(transfer, || true)
    }

    pub(crate) fn commit_if(
        &self,
        transfer: Transfer,
        confirmed: impl FnOnce() -> bool,
    ) -> io::Result<ReleaseReceipt> {
        if !transfer.valid() {
            return Err(invalid());
        }
        let directory = self.create_directory()?;
        let receipt = ReleaseReceipt {
            version: 1,
            transfer,
        };
        let bytes = serde_json::to_vec(&receipt)?;
        if bytes.len() as u64 > MAX_RECORD {
            return Err(invalid());
        }
        let path = self.0.join(format!(".pending-{}", new_session_id()?));
        let mut pending = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        let result = (|| {
            use std::io::Write;
            pending.write_all(&bytes)?;
            pending.sync_all()?;
            if !confirmed() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            match fs::hard_link(&path, self.0.join(&receipt.transfer.thread)) {
                Ok(()) => {
                    self.sync(&directory)?;
                    Ok(receipt)
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    self.receipt(&receipt.transfer)?.ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::AlreadyExists,
                            "The source chat already has a different release.",
                        )
                    })
                }
                Err(error) => Err(error),
            }
        })();
        let _ = fs::remove_file(path);
        result
    }

    fn create_directory(&self) -> io::Result<File> {
        if !valid_path(&self.0) {
            return Err(invalid());
        }
        open_workspace_directory(self.0.parent().ok_or_else(invalid)?)?;
        match DirBuilder::new().mode(0o700).create(&self.0) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        self.directory()?.ok_or_else(invalid)
    }

    fn directory(&self) -> io::Result<Option<File>> {
        if !valid_path(&self.0) {
            return Err(invalid());
        }
        match open_workspace_directory(&self.0) {
            Ok(directory) => {
                let metadata = directory.metadata()?;
                if metadata.uid() != uid() || metadata.mode() & 0o777 != 0o700 {
                    return Err(invalid());
                }
                Ok(Some(directory))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn read(&self, directory: &File, thread: &str) -> io::Result<Option<ReleaseReceipt>> {
        self.read_named(directory, thread, thread)
    }

    fn read_named(&self, directory: &File, thread: &str, name: &str) -> io::Result<Option<ReleaseReceipt>> {
        let file = match open_entry(directory, name.as_ref(), libc::O_NONBLOCK) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.uid() != uid() || metadata.mode() & 0o777 != 0o600 {
            return Err(invalid());
        }
        let mut bytes = Vec::new();
        file.take(MAX_RECORD + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_RECORD {
            return Err(invalid());
        }
        let receipt: ReleaseReceipt = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
        if receipt.version != 1 || receipt.transfer.thread != thread || !receipt.transfer.valid() {
            return Err(invalid());
        }
        Ok(Some(receipt))
    }

    fn sync(&self, directory: &File) -> io::Result<()> {
        directory.sync_all()?;
        open_workspace_directory(self.0.parent().ok_or_else(invalid)?)?.sync_all()
    }
}

fn uid() -> u32 {
    unsafe { libc::geteuid() }
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "Invalid Codex writer release record.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Profile(PathBuf);

    impl Drop for Profile {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_returned_chat_is_writable_again_and_keeps_its_old_receipt() -> io::Result<()> {
        let profile = Profile(Path::new("/tmp").canonicalize()?.join(new_session_id()?));
        DirBuilder::new().mode(0o700).create(&profile.0)?;
        let store = Fences::for_profile(&profile.0);
        let transfer = Transfer {
            thread: new_session_id()?, id: new_session_id()?, provider: "openai".into(),
            source_workspace: "/mac".into(), source_epoch: new_session_id()?,
            destination_owner: "paired:fixture".into(), destination_workspace: "/remote".into(),
            destination_epoch: new_session_id()?, manifest_sha256: [1; 32], destination_key: None, control: None,
        };
        assert!(store.released_to(&transfer.thread)?.is_none());
        store.commit(transfer.clone())?;
        assert!(store.released(&transfer.thread)?);
        assert_eq!(store.released_to(&transfer.thread)?.map(|receipt| receipt.transfer), Some(transfer.clone()));
        store.rejoin(&transfer.thread)?;
        assert!(!store.released(&transfer.thread)?);
        assert_eq!(store.receipt(&transfer)?.map(|receipt| receipt.transfer), Some(transfer.clone()));
        store.rejoin(&transfer.thread)?;
        let kept = fs::read_dir(&store.0)?.flatten()
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(&format!("{}.returned-", transfer.thread)))
            .count();
        assert_eq!(kept, 1);
        Ok(())
    }

    #[test]
    fn interrupted_release_and_competing_receipts_never_replace_the_first_commit() -> io::Result<()>
    {
        let profile = Profile(Path::new("/tmp").canonicalize()?.join(new_session_id()?));
        DirBuilder::new().mode(0o700).create(&profile.0)?;
        let store = Fences::for_profile(&profile.0);
        let transfer = Transfer {
            thread: new_session_id()?,
            id: new_session_id()?,
            provider: "openai".into(),
            source_workspace: "/source".into(),
            source_epoch: new_session_id()?,
            destination_owner: "fixture-destination".into(),
            destination_workspace: "/destination".into(),
            destination_epoch: new_session_id()?,
            manifest_sha256: [7; 32],
            destination_key: None,
            control: None,
        };
        assert!(!store.released(&transfer.thread)?);
        DirBuilder::new().mode(0o700).create(&store.0)?;
        fs::write(store.0.join(".pending-interrupted"), b"partial")?;
        assert!(!store.released(&transfer.thread)?);
        assert_eq!(store.receipt(&transfer)?, None);

        let shared = store.writer_lease(&transfer.thread, false)?;
        let simple = transfer.thread.replace('-', "");
        assert_eq!(
            store.writer_lease(&simple, true).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        let unrelated = store.writer_lease(&new_session_id()?, true)?;
        drop((shared, unrelated));
        let exclusive = store.writer_lease(&transfer.thread, true)?;
        assert_eq!(
            store
                .writer_lease(&transfer.thread, false)
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        assert_eq!(
            store
                .commit_if(transfer.clone(), || false)
                .unwrap_err()
                .kind(),
            io::ErrorKind::Interrupted
        );
        assert!(!store.released(&transfer.thread)?);
        drop(exclusive);

        let other = Transfer {
            id: new_session_id()?,
            ..transfer.clone()
        };
        let (first, second) = std::thread::scope(|scope| {
            let first = scope.spawn(|| store.commit(transfer.clone()));
            let second = scope.spawn(|| store.commit(other.clone()));
            (first.join().unwrap(), second.join().unwrap())
        });
        let (winner, loser) = match (first, second) {
            (Ok(receipt), Err(error)) if error.kind() == io::ErrorKind::AlreadyExists => {
                (receipt, other)
            }
            (Err(error), Ok(receipt)) if error.kind() == io::ErrorKind::AlreadyExists => {
                (receipt, transfer)
            }
            pair => panic!("expected exactly one durable release, got {pair:?}"),
        };
        let restarted = Fences::for_profile(&profile.0);
        let key = store.release_key()?;
        assert_eq!(restarted.release_key()?, key);
        let proof = restarted
            .release_proof(&winner.transfer)?
            .expect("committed signed release");
        proof.verify(&key)?;
        let mut different_key = key;
        different_key[0] ^= 1;
        assert!(proof.verify(&different_key).is_err());
        let mut forged = proof.clone();
        forged.receipt.transfer.destination_epoch = new_session_id()?;
        assert!(forged.verify(&key).is_err());
        assert!(restarted.released(&winner.transfer.thread)?);
        assert!(restarted.released(&format!(
            "urn:uuid:{}",
            winner.transfer.thread.to_ascii_uppercase()
        ))?);
        assert!(restarted.released(&format!("{{{}}}", winner.transfer.thread))?);
        assert_eq!(restarted.receipt(&winner.transfer)?, Some(winner.clone()));
        assert_eq!(restarted.commit(winner.transfer.clone())?, winner);
        assert_eq!(restarted.receipt(&loser)?, None);
        assert!(!restarted.released(&new_session_id()?)?);
        fs::write(restarted.0.join(&winner.transfer.thread), b"invalid")?;
        assert!(restarted.released(&winner.transfer.thread).is_err());
        assert!(restarted.receipt(&winner.transfer).is_err());
        Ok(())
    }
}
