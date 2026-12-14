use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_FILE: u64 = 64 * 1024;
static WRITE: Mutex<()> = Mutex::new(());

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Access {
    access_token: String,
    expires_at: u64,
    #[serde(default)]
    scopes: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    subscription_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rate_limit_tier: Option<String>,
}

impl Access {
    fn valid_at(&self, now: u64) -> bool {
        self.expires_at > now
            && !self.access_token.is_empty()
            && self.access_token.len() <= 4096
            && self
                .access_token
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
            && self.scopes.len() <= 32
            && self.scopes.iter().all(|scope| scope.len() <= 128)
            && self
                .subscription_type
                .as_ref()
                .is_none_or(|value| value.len() <= 128)
            && self
                .rate_limit_tier
                .as_ref()
                .is_none_or(|value| value.len() <= 128)
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn read_private(path: &Path) -> io::Result<serde_json::Value> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let info = file.metadata()?;
    if !info.is_file()
        || info.uid() != unsafe { libc::geteuid() }
        || info.mode() & 0o077 != 0
        || info.len() > MAX_FILE
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Claude credential storage is not private",
        ));
    }
    serde_json::from_reader(file.take(MAX_FILE + 1))
        .map_err(|_| io::Error::other("Invalid Claude credential storage"))
}

pub(crate) fn install(profile: &Path, access: Access) -> io::Result<()> {
    if !access.valid_at(now_ms()) {
        return Err(io::Error::other("Invalid or expired Claude access"));
    }
    let _guard = WRITE
        .lock()
        .map_err(|_| io::Error::other("Claude access is unavailable"))?;
    let path = profile.join(".credentials.json");
    let mut saved = match read_private(&path) {
        Ok(value) if value.is_object() => value,
        Ok(_) => return Err(io::Error::other("Invalid Claude credential storage")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => serde_json::json!({}),
        Err(error) => return Err(error),
    };
    let oauth = &saved["claudeAiOauth"];
    if oauth["refreshToken"]
        .as_str()
        .is_some_and(|token| !token.is_empty())
        || oauth["accessToken"].as_str() == Some(&access.access_token)
        || oauth["expiresAt"]
            .as_u64()
            .is_some_and(|expires| expires > access.expires_at)
    {
        return Ok(());
    }
    saved["claudeAiOauth"] = serde_json::to_value(access)?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(profile)?;
    let temp = profile.join(format!(
        ".kraken-claude-access-{}",
        crate::claude_store::new_session_id()?
    ));
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp)?;
    let result = (|| {
        serde_json::to_writer(&mut output, &saved)?;
        output.flush()?;
        output.sync_all()?;
        fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

pub(crate) fn imported_digest(profile: &Path) -> Option<[u8; 32]> {
    let saved = read_private(&profile.join(".credentials.json")).ok()?;
    let oauth = saved.get("claudeAiOauth")?;
    if oauth["refreshToken"]
        .as_str()
        .is_some_and(|token| !token.is_empty())
    {
        return None;
    }
    Some(Sha256::digest(oauth["accessToken"].as_str()?.as_bytes()).into())
}

#[cfg(all(target_os = "macos", feature = "owner-link"))]
pub(crate) fn mac_access() -> Option<Access> {
    use std::process::Command;
    use std::time::{Duration, Instant};

    static RENEW: Mutex<()> = Mutex::new(());
    fn read() -> Option<Access> {
        let mut oauth = if let Some(profile) = std::env::var_os("CLAUDE_CONFIG_DIR") {
            read_private(&Path::new(&profile).join(".credentials.json")).ok()?
        } else {
            let mut child = Command::new("/usr/bin/security")
                .args([
                    "find-generic-password",
                    "-s",
                    "Claude Code-credentials",
                    "-w",
                ])
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .spawn()
                .ok()?;
            let deadline = Instant::now() + Duration::from_secs(1);
            loop {
                if let Ok(Some(status)) = child.try_wait() {
                    if !status.success() {
                        return None;
                    }
                    break;
                }
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            serde_json::from_reader(child.stdout.take()?.take(MAX_FILE + 1)).ok()?
        };
        let values = oauth.get_mut("claudeAiOauth")?.as_object_mut()?;
        if !values
            .get("refreshToken")?
            .as_str()
            .is_some_and(|token| !token.is_empty())
        {
            return None;
        }
        values.retain(|key, _| {
            matches!(
                key.as_str(),
                "accessToken" | "expiresAt" | "scopes" | "subscriptionType" | "rateLimitTier"
            )
        });
        serde_json::from_value(oauth.get_mut("claudeAiOauth")?.take()).ok()
    }

    let access = read()?;
    if access.valid_at(now_ms() + 60_000) {
        return Some(access);
    }
    let _renew = RENEW.lock().ok()?;
    let access = read()?;
    if access.valid_at(now_ms() + 60_000) {
        return Some(access);
    }
    let setup = crate::engine::ClaudeSetup {
        binary: crate::providers::find_claude()?,
        config_dir: None,
    };
    // The native CLI owns refresh and its storage. Run a tool-free check only when a paired turn needs renewal.
    let _ = setup.run_haiku(
        "Reply with OK.",
        "OK",
        &Default::default(),
        Duration::from_secs(12),
        32,
    );
    read().filter(|access| access.valid_at(now_ms() + 5_000))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn imported_access_rotates_and_preserves_an_independent_sign_in() -> io::Result<()> {
        let profile = std::env::temp_dir().join(crate::claude_store::new_session_id()?);
        let credentials = profile.join(".credentials.json");
        let expires = now_ms() + 60_000;
        let access = |token: &str, expires_at| Access {
            access_token: token.into(),
            expires_at,
            scopes: vec!["user:inference".into()],
            subscription_type: None,
            rate_limit_tier: None,
        };
        install(&profile, access("first-token", expires))?;
        assert_eq!(credentials.metadata()?.mode() & 0o777, 0o600);
        let first = imported_digest(&profile).unwrap();
        install(&profile, access("newer-token", expires + 1000))?;
        let newer = imported_digest(&profile).unwrap();
        assert_ne!(first, newer);
        install(&profile, access("out-of-order-token", expires))?;
        assert_eq!(imported_digest(&profile), Some(newer));
        assert!(install(&profile, access("expired-token", 0)).is_err());
        let own = serde_json::json!({"claudeAiOauth":{"refreshToken":"independent","accessToken":"local"}});
        fs::write(&credentials, serde_json::to_vec(&own)?)?;
        install(&profile, access("from-mac", expires + 2000))?;
        assert_eq!(read_private(&credentials)?, own);
        assert_eq!(imported_digest(&profile), None);
        fs::remove_dir_all(profile)
    }
}
