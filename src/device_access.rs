//! Local, owner-only device grants. No network admin endpoint and no raw client keys on disk.
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use subtle::ConstantTimeEq;

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "Invalid or non-private Kraken device record",
    )
}

fn safe(meta: &fs::Metadata) -> bool {
    meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o077 == 0
}

pub fn private_dir(dir: &Path) -> io::Result<()> {
    let m = dir.symlink_metadata()?;
    if !m.is_dir() || !safe(&m) {
        return Err(invalid());
    }
    Ok(())
}

pub fn prepare(dir: &Path) -> io::Result<()> {
    if !dir.is_absolute() {
        return Err(invalid());
    }
    match fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => (),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
        Err(e) => return Err(e),
    }
    private_dir(dir)
}

fn read(path: &Path) -> io::Result<Vec<u8>> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || !safe(&meta) || meta.len() > 512 {
        return Err(invalid());
    }
    let mut bytes = Vec::new();
    file.take(513).read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn write_new(path: &Path, value: &[u8]) -> io::Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(value)?;
    file.sync_all()?;
    File::open(path.parent().ok_or_else(invalid)?)?.sync_all()
}

fn validate_id(id: &str, length: usize) -> io::Result<()> {
    if id.len() != length
        || !id
            .bytes()
            .all(|ch| ch.is_ascii_hexdigit() && !ch.is_ascii_uppercase())
    {
        return Err(io::Error::other(format!(
            "Use the complete {length}-character device ID in lowercase."
        )));
    }
    Ok(())
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub fn label(dir: &Path, id: &str, text: &str) -> io::Result<()> {
    private_dir(dir)?;
    validate_id(id, 64)?;
    save_label(dir, id, text)
}

fn save_label(dir: &Path, id: &str, text: &str) -> io::Result<()> {
    if text.trim().is_empty() || text.len() > 80 || text.chars().any(char::is_control) {
        return Err(io::Error::other(
            "Choose a device name of 1 to 80 printable bytes.",
        ));
    }
    let path = dir.join(format!("{id}.name"));
    match write_new(&path, text.trim().as_bytes()) {
        Err(e)
            if e.kind() == io::ErrorKind::AlreadyExists
                && read(&path)? == text.trim().as_bytes() =>
        {
            Ok(())
        }
        result => result,
    }
}

/// Absent is the only safe result. A damaged or inaccessible registry fails closed.
pub fn not_revoked(dir: &Path, id: &str) -> bool {
    private_dir(dir).is_ok()
        && matches!(dir.join(format!("{id}.revoked")).symlink_metadata(),
        Err(e) if e.kind() == io::ErrorKind::NotFound)
}

#[derive(Clone)]
pub struct Grant {
    directory: PathBuf,
    id: String,
    expected: Vec<u8>,
}

impl Grant {
    pub(crate) fn paired(directory: &Path, id: &str, digest: &[u8]) -> io::Result<Self> {
        validate_id(id, 64)?;
        Ok(Self {
            directory: directory.to_owned(),
            id: id.to_owned(),
            expected: digest.to_vec(),
        })
    }

    /// The stored handle is a one-way digest. Only a client presenting the original
    /// random frontend key after ntka authorization can match it.
    pub fn hosted(directory: &Path, identity: &crate::chat_control::Identity) -> io::Result<Self> {
        let frontend = identity.frontend()?;
        let id = &frontend.id[..32];
        validate_id(id, 32)?;
        Ok(Self {
            directory: directory.to_owned(),
            id: id.to_owned(),
            expected: id.as_bytes().to_vec(),
        })
    }

    /// Public enrollment handle for a notification subscription, never a credential.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Recheck an already registered push destination, even after a restart.
    /// Socket admission separately requires the random key via `hosted`.
    pub fn notification_allowed(directory: &Path, id: &str) -> bool {
        validate_id(id, 32).is_ok()
            && not_revoked(directory, id)
            && read(&directory.join(format!("{id}.device")))
                .is_ok_and(|value| value == id.as_bytes())
    }

    pub fn revoked(&self) -> bool {
        !not_revoked(&self.directory, &self.id)
    }

    pub fn valid(&self) -> bool {
        !self.revoked()
            && read(&self.directory.join(format!("{}.device", self.id)))
                .is_ok_and(|value| bool::from(value.ct_eq(&self.expected)))
    }

    pub async fn disconnected(&self) {
        while self.valid() {
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    }
}

#[derive(serde::Serialize)]
struct Device {
    id: String,
    name: String,
    state: &'static str,
    updated_unix: i64,
}

fn devices(dir: &Path, length: usize) -> io::Result<Vec<Device>> {
    private_dir(dir)?;
    let mut ids = std::collections::BTreeSet::new();
    for entry in fs::read_dir(dir)? {
        let name = entry?.file_name();
        let Some((id, "device" | "invite" | "revoked")) =
            name.to_str().and_then(|s| s.split_once('.'))
        else {
            continue;
        };
        if validate_id(id, length).is_ok() {
            ids.insert(id.to_owned());
        }
    }
    let mut rows = Vec::new();
    for id in ids {
        let path = |suffix: &str| dir.join(format!("{id}.{suffix}"));
        let (state, file) = if !not_revoked(dir, &id) {
            ("revoked", path("revoked"))
        } else if !matches!(path("device").symlink_metadata(), Err(e) if e.kind() == io::ErrorKind::NotFound)
        {
            let valid = read(&path("device")).is_ok_and(|bytes| {
                if length == 32 {
                    bytes == id.as_bytes()
                } else {
                    bytes.len() == 32
                }
            });
            (if valid { "approved" } else { "invalid" }, path("device"))
        } else {
            let valid = read(&path("invite"))
                .ok()
                .and_then(|b| String::from_utf8(b).ok()?.parse::<u64>().ok())
                .is_some_and(|exp| exp > now());
            (if valid { "invited" } else { "expired" }, path("invite"))
        };
        let name = read(&path("name"))
            .ok()
            .and_then(|b| String::from_utf8(b).ok())
            .unwrap_or_else(|| "Unlabelled".to_owned());
        rows.push(Device {
            id,
            name,
            state,
            updated_unix: file.symlink_metadata()?.mtime(),
        });
    }
    Ok(rows)
}

/// Run only as the local service user. A tombstone takes precedence even if a
/// claim races the removal of the original invite, or the machine loses power.
pub fn administer(dir: &Path, hosted: bool, args: &[String]) -> io::Result<()> {
    let length = if hosted { 32 } else { 64 };
    private_dir(dir)?;
    match args {
        [verb] if verb == "list" => {
            println!("{}", serde_json::to_string_pretty(&devices(dir, length)?)?)
        }
        [verb, id, name] if hosted && verb == "approve" => {
            validate_id(id, length)?;
            if !not_revoked(dir, id) {
                return Err(io::Error::other("Revoked. Enroll a new device instead."));
            }
            save_label(dir, id, name)?;
            let file = dir.join(format!("{id}.device"));
            if read(&file).as_deref().ok() != Some(id.as_bytes()) {
                write_new(&file, id.as_bytes())?;
            }
            if !not_revoked(dir, id) {
                return Err(invalid());
            }
            println!("Approved {id}");
        }
        [verb, id] if verb == "disown" => {
            validate_id(id, length)?;
            if !devices(dir, length)?.iter().any(|row| row.id == *id) {
                return Err(io::Error::other("No matching device. List devices first."));
            }
            if not_revoked(dir, id) {
                write_new(
                    &dir.join(format!("{id}.revoked")),
                    now().to_string().as_bytes(),
                )?;
            }
            for suffix in ["invite", "device"] {
                match fs::remove_file(dir.join(format!("{id}.{suffix}"))) {
                    Ok(()) => (),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                    Err(e) => return Err(e),
                }
            }
            File::open(dir)?.sync_all()?;
            println!(
                "Revoked {id}. Existing connections will close. Owner history and accepted work are retained."
            );
        }
        _ => {
            return Err(io::Error::other(if hosted {
                "Use devices STATE list | approve DEVICE_ID NAME | disown DEVICE_ID"
            } else {
                "Use devices OWNER_CONFIG list | disown DEVICE_ID"
            }));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn hosted_approval_is_local_private_and_cannot_resurrect_a_revoked_key() -> io::Result<()> {
        let dir = std::env::temp_dir().join(crate::claude_store::new_session_id()?);
        prepare(&dir)?;
        let identity: crate::chat_control::Identity = serde_json::from_value(serde_json::json!({
            "key": "a".repeat(64), "name": "Test viewer"
        }))?;
        let id = identity.key.id()?[..32].to_owned();
        let grant = Grant::hosted(&dir, &identity)?;
        assert!(!grant.valid());
        let allow = ["approve".into(), id.clone(), "Phone".into()];
        administer(&dir, true, &allow)?;
        assert!(grant.valid());
        assert!(!Grant::hosted(&dir, &identity.for_workspace_owner())?.valid());
        let file = dir.join(format!("{id}.device"));
        assert_eq!(devices(&dir, 32)?[0].state, "approved");
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644))?;
        assert!(!grant.valid());
        assert_eq!(devices(&dir, 32)?[0].state, "invalid");
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600))?;
        assert!(grant.valid());
        administer(&dir, true, &["disown".into(), id.clone()])?;
        assert!(!grant.valid() && grant.revoked());
        assert!(administer(&dir, true, &allow).is_err());
        write_new(&file, id.as_bytes())?;
        assert!(
            !grant.valid(),
            "a delayed grant write must not undo revocation"
        );
        fs::remove_file(&file)?;
        symlink(dir.join("absent"), &file)?;
        assert!(!grant.valid());
        assert!(administer(&dir, true, &["disown".into(), "../other".into()]).is_err());
        fs::remove_dir_all(&dir)?;
        Ok(())
    }
}
