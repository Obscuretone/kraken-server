use super::*;
use crate::desktop_bridge;
use crate::projects::RemoteProject;
use serde::Serialize;
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::time::{SystemTime, UNIX_EPOCH};

const PREFIX: &str = "kraken1:";
const INVITE_LIFETIME: u64 = 600;
pub const CODE_LIMIT: usize = 8192;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Route {
    endpoint: Url,
    installation_id: String,
    pin: [u8; 32],
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PairingCode {
    route: Route,
    workspace: PathBuf,
    invite: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct SavedDevice {
    route: Route,
    token: String,
}

impl Route {
    fn client(self, token: String, copied_workspace: Option<&Path>) -> io::Result<Client> {
        Client::new(
            self.endpoint,
            self.installation_id,
            self.pin,
            token,
            copied_workspace,
        )
    }
}

impl ServerConfig {
    pub(super) fn devices(&self) -> io::Result<PathBuf> {
        let mut name = self
            .token_file
            .file_name()
            .ok_or_else(|| other("Invalid owner token path."))?
            .to_os_string();
        name.push(format!(".{}.devices", self.installation_id));
        std::path::absolute(self.token_file.with_file_name(name))
    }
}

pub fn administer_devices(config: &Path, args: &[String]) -> io::Result<()> {
    let config: ServerConfig = serde_json::from_slice(&fs::read(config)?)?;
    if !crate::claude_store::is_uuid(&config.installation_id) || !config.token_file.is_absolute() {
        return Err(other("Invalid pairing profile."));
    }
    let dir = config.devices()?;
    private_directory(&dir)?;
    crate::device_access::administer(&dir, false, args)
}

pub fn create_pairing_code(
    config: &Path,
    workspace: &Path,
    address: Option<&str>,
) -> io::Result<String> {
    create_named_code(config, workspace, address, None)
}

pub fn create_named_code(
    config: &Path, workspace: &Path, address: Option<&str>, name: Option<&str>,
) -> io::Result<String> {
    let config: ServerConfig = serde_json::from_slice(&fs::read(config)?)?;
    let mut endpoint = Url::parse(&format!("wss://{}{SOCKET_PATH}", config.bind)).map_err(other)?;
    if let Some(host) = address {
        endpoint
            .set_host(Some(host))
            .map_err(|_| other("Enter the hostname or IP address viewers can reach."))?;
    } else if config.bind.ip().is_unspecified() {
        return Err(other(
            "The owner listens on all interfaces. Supply its hostname or IP with --address.",
        ));
    }
    if config.bind.port() == 0 {
        return Err(other("Pairing needs a configured listener port."));
    }
    validate_endpoint(&endpoint, &config.installation_id)?;
    let certificate = CertificateDer::from_pem_file(&config.certificate).map_err(other)?;
    let workspace = workspace.canonicalize()?;
    if !workspace.is_dir() || !crate::projects::absolute_path(&workspace) {
        return Err(other("Pairing requires a canonical workspace folder."));
    }
    let devices = config.devices()?;
    read_token(&config.token_file)?;
    private_directory(&devices)?;
    let invite = secret()?;
    let code = PairingCode {
        route: Route {
            endpoint,
            installation_id: config.installation_id,
            pin: Sha256::digest(certificate.as_ref()).into(),
        },
        workspace,
        invite,
    };
    let encoded = format!(
        "{PREFIX}{}",
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(&code)?)
    );
    if encoded.len() > CODE_LIMIT {
        return Err(other(
            "The advertised address or workspace path is too long for a pairing code.",
        ));
    }
    if let Some(name) = name {
        crate::device_access::label(&devices, &hash(&code.invite), name)?;
    }
    let expires = (unix_seconds()? + INVITE_LIFETIME).to_string();
    write_private(
        &devices.join(hash(&code.invite)).with_extension("invite"),
        expires.as_bytes(),
    )?;
    Ok(encoded)
}

impl PairingCode {
    pub fn parse(value: &str) -> io::Result<Self> {
        let value = value.trim();
        let code = value
            .strip_prefix(PREFIX)
            .filter(|_| value.len() <= CODE_LIMIT)
            .and_then(|encoded| URL_SAFE_NO_PAD.decode(encoded).ok())
            .and_then(|decoded| serde_json::from_slice::<Self>(&decoded).ok())
            .filter(|code| {
                valid_token(&code.invite) && crate::projects::absolute_path(&code.workspace)
            })
            .ok_or_else(|| other("Paste the complete Kraken pairing code."))?;
        validate_endpoint(&code.route.endpoint, &code.route.installation_id)?;
        Ok(code)
    }

    /// Public details for the trust review. Never display the one-use invitation.
    pub fn destination(&self) -> String {
        format!("{}\n{}\n{}", self.route.endpoint, self.route.installation_id,
            self.workspace.to_string_lossy().escape_debug())
    }

    pub fn matches_pin(&self, supplied: &str) -> bool {
        let pin: String = self.route.pin.iter().map(|byte| format!("{byte:02x}")).collect();
        pin.eq_ignore_ascii_case(supplied.trim())
    }

    pub fn redeem(self, directory: &Path) -> io::Result<RemoteProject> {
        if !directory.is_absolute() {
            return Err(other(
                "Choose an absolute directory for saved Kraken links.",
            ));
        }
        private_directory(directory)?;
        let token = format!("{}.{}", hash(&self.invite), secret()?);
        let config = directory.join(format!("{}.json", crate::claude_store::new_session_id()?));
        let saved = SavedDevice {
            route: self.route,
            token,
        };
        let data = serde_json::to_vec(&saved)?;
        write_private(&config, &data)?;
        let result = Self::verify(saved, &self.invite, self.workspace, config.clone());
        if result.is_err() {
            let _ = fs::remove_file(&config);
        }
        result
    }

    fn verify(
        saved: SavedDevice,
        invite: &str,
        workspace: PathBuf,
        config: PathBuf,
    ) -> io::Result<RemoteProject> {
        let id = saved.route.installation_id.clone();
        let client = saved.route.client(saved.token, None)?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let host = runtime.block_on(async {
            let (mut socket, name, _) = client.open_with_invite(Some(invite)).await.map_err(|error| {
                if error.kind() == io::ErrorKind::PermissionDenied {
                    other("The installation rejected this code. Generate a fresh code and try again.")
                } else {
                    error
                }
            })?;
            let request = desktop_bridge::Request {
                version: desktop_bridge::VERSION,
                operation: desktop_bridge::Operation::OwnerHello { workspace: workspace.clone() },
            };
            send_body(&mut socket, ID, Body::Request(serde_json::to_value(request)?)).await?;
            let frame = timed(HANDSHAKE, read_binary(&mut socket)).await?;
            let Some((_, Body::Reply(reply))) = owner::decode(&frame).filter(|(id, _)| id == ID) else {
                return Err(invalid_frame());
            };
            match serde_json::from_value(reply)? {
                desktop_bridge::Reply::Hello { .. } => Ok(name),
                desktop_bridge::Reply::WrongWorkspace => Err(other("The installation does not serve the workspace in this code.")),
                _ => Err(other("The code could not be claimed. Generate a fresh code and try again.")),
            }
        })?;
        let project = RemoteProject {
            host,
            workspace,
            config,
            installation_id: id,
            copied: false,
        };
        project.validate()?;
        Ok(project)
    }
}

pub(super) fn saved_installation_id(path: &Path) -> io::Result<String> {
    let saved: SavedDevice = serde_json::from_slice(&read_private(path)?)?;
    Ok(saved.route.installation_id)
}

pub(super) fn read_device(path: &Path, copied_workspace: Option<&Path>) -> io::Result<Client> {
    let saved: SavedDevice = serde_json::from_slice(&read_private(path)?)?;
    if device_id(&saved.token).is_none() {
        return Err(other("The saved device credential is invalid."));
    }
    saved.route.client(saved.token, copied_workspace)
}

fn pending_invite<'a>(directory: &Path, invite: &str, token: &'a str) -> io::Result<&'a str> {
    let denied = || {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Pairing code is invalid, expired or used.",
        )
    };
    let id = device_id(token).ok_or_else(denied)?;
    if !valid_token(invite) || id != hash(invite) || !crate::device_access::not_revoked(directory, id) {
        return Err(denied());
    }
    let expires = read_private(&directory.join(id).with_extension("invite"))?;
    let expires = std::str::from_utf8(&expires)
        .ok()
        .and_then(|seconds| seconds.parse::<u64>().ok());
    let now = unix_seconds()?;
    if expires.is_none_or(|expires| expires <= now) {
        return Err(denied());
    }
    Ok(id)
}

pub(super) fn can_claim(directory: &Path, invite: &str, token: &str) -> bool {
    pending_invite(directory, invite, token).is_ok_and(|id| {
        match read_private(&directory.join(id).with_extension("device")) {
            Ok(digest) => bool::from(digest.ct_eq(Sha256::digest(token.as_bytes()).as_slice())),
            Err(error) => error.kind() == io::ErrorKind::NotFound,
        }
    })
}

pub(super) fn claim(directory: &Path, invite: &str, token: &str) -> io::Result<()> {
    let id = pending_invite(directory, invite, token)?;
    if device_authorized(directory, token) {
        return Ok(());
    }
    // Publish the whole credential without replacing a claim from another viewer.
    let pending = directory.join(crate::claude_store::new_session_id()?);
    write_private(&pending, &Sha256::digest(token.as_bytes()))?;
    let published = fs::hard_link(&pending, directory.join(id).with_extension("device"));
    let _ = fs::remove_file(pending);
    if published.is_err() && device_authorized(directory, token) {
        return Ok(());
    }
    published?;
    if !device_authorized(directory, token) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

pub(super) fn grant(directory: &Path, token: &str) -> Option<crate::device_access::Grant> {
    let id = device_id(token)?;
    let grant = crate::device_access::Grant::paired(directory, id, &Sha256::digest(token.as_bytes())).ok()?;
    grant.valid().then_some(grant)
}

pub(super) fn device_authorized(directory: &Path, token: &str) -> bool {
    grant(directory, token).is_some()
}

fn device_id(token: &str) -> Option<&str> {
    let (id, secret) = token.split_once('.')?;
    (valid_token(id) && valid_token(secret)).then_some(id)
}

fn private_directory(directory: &Path) -> io::Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(directory)?;
    let metadata = fs::symlink_metadata(directory)?;
    if !metadata.is_dir()
        || metadata.mode() & 0o077 != 0
        || metadata.uid() != unsafe { libc::geteuid() }
    {
        return Err(other(
            "The pairing directory must be private and owned by this account.",
        ));
    }
    Ok(())
}

fn write_private(path: &Path, data: &[u8]) -> io::Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    let result = file.write_all(data).and_then(|()| file.sync_all());
    if result.is_err() {
        let _ = fs::remove_file(path);
    }
    result
}

fn unix_seconds() -> io::Result<u64> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(other)?
        .as_secs())
}

fn hash(data: &str) -> String {
    format!("{:x}", Sha256::digest(data.as_bytes()))
}

fn secret() -> io::Result<String> {
    let mut bytes = [0_u8; 32];
    fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn review_requires_a_complete_matching_fingerprint_and_keeps_the_invite_private() {
        let code = PairingCode {
            route: Route {
                endpoint: Url::parse("wss://127.0.0.1:8788/v1/socket").unwrap(),
                installation_id: crate::claude_store::new_session_id().unwrap(),
                pin: [0xab; 32],
            },
            workspace: "/example".into(),
            invite: secret().unwrap(),
        };
        assert!(code.matches_pin(&"AB".repeat(32)));
        assert!(!code.matches_pin(&"ab".repeat(31)));
        assert!(!code.matches_pin(&"af".repeat(32)));
        assert!(!code.matches_pin(""));
        assert!(code.destination().contains("/example"));
        assert!(!code.destination().contains(&code.invite));
    }

    #[test]
    fn expired_code_cannot_bind_a_device() -> io::Result<()> {
        let directory = std::env::temp_dir().join(crate::claude_store::new_session_id()?);
        private_directory(&directory)?;
        let invite = "1".repeat(64);
        let id = hash(&invite);
        let token = format!("{id}.{}", "2".repeat(64));
        write_private(&directory.join(format!("{id}.invite")), b"0")?;
        let accepted = can_claim(&directory, &invite, &token);
        let claimed = claim(&directory, &invite, &token);
        fs::remove_dir_all(directory)?;
        assert!(!accepted);
        assert_eq!(claimed.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        Ok(())
    }
}
