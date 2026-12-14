//! Direct TLS connections for native viewers. Only the local adapters use the owner Unix socket protocol.
use crate::client_protocol::{Command, Reply, Request, ServerFrame, Version};
use crate::communication_log::Context;
use crate::sync_proto::{
    self, SUBPROTOCOL,
    owner::{self, Body},
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use futures_util::{SinkExt, StreamExt};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, pem::PemObject};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::fs::{self, OpenOptions};
use std::io::{self, Read};
use std::net::SocketAddr;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;
use subtle::ConstantTimeEq;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream, UnixListener, UnixStream};
use tokio::sync::{Semaphore, mpsc, oneshot};
use tokio_rustls::{TlsAcceptor, TlsConnector, rustls};
use tokio_tungstenite::tungstenite::{
    Error as WsError, Message,
    client::IntoClientRequest,
    handshake::server::{ErrorResponse, Request as UpgradeRequest, Response as UpgradeResponse},
    http::{StatusCode, header},
    protocol::WebSocketConfig,
};
use tokio_tungstenite::{WebSocketStream, accept_hdr_async_with_config, client_async_with_config};
use url::Url;

const SOCKET_PATH: &str = "/v1/socket";
const HANDSHAKE: Duration = Duration::from_secs(8);
const FRAME_TIMEOUT: Duration = Duration::from_secs(185);
const FRAME_LIMIT: usize = 12 * 1024 * 1024;
const CHUNK: usize = 64 * 1024;
const ID: &str = "owner";
const CHILD_HEADER: &str = "x-kraken-copied-workspace";
const INVITE_HEADER: &str = "x-kraken-pairing-invite";
const ACCESS_HEADER: &str = "x-kraken-claude-access";
const CHAT_SAFETY_HEADER: &str = "x-kraken-chat-safety";

#[path = "owner_pairing.rs"]
mod pairing;
pub use pairing::{CODE_LIMIT, PairingCode, administer_devices, create_named_code, create_pairing_code};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ViewerConfig {
    endpoint: Url,
    certificate: PathBuf,
    token_file: PathBuf,
    installation_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ServerConfig {
    bind: SocketAddr,
    certificate: PathBuf,
    private_key: PathBuf,
    #[serde(default)]
    device_only: bool,
    token_file: PathBuf,
    installation_id: String,
}

/// Read the saved installation ID to key the native workspace independently of its route.
pub fn paired_installation_id(pairing: &Path) -> io::Result<String> {
    let id = match serde_json::from_slice::<ViewerConfig>(&fs::read(pairing)?) {
        Ok(config) => config.installation_id,
        Err(_) => pairing::saved_installation_id(pairing)?,
    };
    if !crate::claude_store::is_uuid(&id) {
        return Err(other("The saved link needs an installation UUID."));
    }
    Ok(id)
}

struct Client {
    endpoint: Url,
    child: Option<String>,
    expected_id: String,
    token: String,
    tls: TlsConnector,
}

struct OwnerFeatures {
    #[cfg(target_os = "macos")]
    claude_access: bool,
    chat_safety: bool,
}

pub struct Link {
    directory: PathBuf,
    socket: PathBuf,
    installation_id: String,
    hostname: String,
    stop: Option<oneshot::Sender<()>>,
    worker: Option<JoinHandle<()>>,
    reconnect: mpsc::Sender<Box<dyn FnOnce(io::Result<()>) + Send>>,
}

impl Link {
    pub fn connect(config: &Path, copied_workspace: Option<&Path>) -> io::Result<Self> {
        Self::connect_viewer(config, copied_workspace, false)
    }

    #[cfg(target_os = "macos")]
    pub fn connect_from_mac(config: &Path, copied_workspace: Option<&Path>) -> io::Result<Self> {
        Self::connect_viewer(config, copied_workspace, true)
    }

    fn connect_viewer(config: &Path, copied_workspace: Option<&Path>, share_claude: bool) -> io::Result<Self> {
        let client = Arc::new(Client::read(config, copied_workspace).inspect_err(|error| {
            Context::default().error("paired_viewer", "read_pairing", error);
        })?);
        let directory = fs::canonicalize("/tmp")?.join(format!(
            "kraken-link-{}",
            crate::claude_store::new_session_id()?
        ));
        fs::DirBuilder::new().mode(0o700).create(&directory)?;
        let socket = directory.join("owner.sock");
        let (stop, stopped) = oneshot::channel();
        let (status, ready) = std::sync::mpsc::sync_channel(1);
        let (reconnect, probes) = mpsc::channel(1);
        let mut link = Self {
            directory,
            socket: socket.clone(),
            installation_id: client.expected_id.clone(),
            hostname: String::new(),
            stop: Some(stop),
            worker: None,
            reconnect,
        };
        link.worker = Some(
            std::thread::Builder::new()
                .name("kraken-protobuf-viewer".into())
                .spawn(move || {
                    let runtime = match tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                    {
                        Ok(runtime) => runtime,
                        Err(error) => {
                            let _ = status.send(Err(error));
                            return;
                        }
                    };
                    runtime.block_on(run_viewer(client, socket, status, probes, stopped, share_claude));
                })?,
        );
        link.hostname = ready.recv().map_err(other)??;
        Ok(link)
    }

    pub fn socket(&self) -> &Path {
        &self.socket
    }
    pub fn hostname(&self) -> &str {
        &self.hostname
    }
    pub fn installation_id(&self) -> &str {
        &self.installation_id
    }

    pub fn reconnect(&self, complete: impl FnOnce(io::Result<()>) + Send + 'static) -> bool {
        self.reconnect.try_send(Box::new(complete)).is_ok()
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        let _ = fs::remove_file(&self.socket);
        let _ = fs::remove_dir(&self.directory);
    }
}

type Probe = Box<dyn FnOnce(io::Result<()>) + Send>;

async fn run_viewer(
    client: Arc<Client>,
    socket: PathBuf,
    status: std::sync::mpsc::SyncSender<io::Result<String>>,
    mut probes: mpsc::Receiver<Probe>,
    mut stop: oneshot::Receiver<()>,
    share_claude: bool,
) {
    let start = async {
        let (_, hostname, _) = client.open().await?;
        let listener = UnixListener::bind(&socket)?;
        fs::set_permissions(&socket, fs::Permissions::from_mode(0o600))?;
        Ok::<_, io::Error>((listener, hostname))
    }
    .await;
    let (listener, hostname) = match start {
        Ok(start) => start,
        Err(error) => {
            let _ = status.send(Err(error));
            return;
        }
    };
    if status.send(Ok(hostname)).is_err() {
        return;
    }
    let slots = Arc::new(Semaphore::new(16));
    loop {
        tokio::select! {
            _ = &mut stop => break,
            Some(probe) = probes.recv() => {
                let client = client.clone();
                tokio::spawn(async move { probe(client.open().await.map(|_| ())); });
            }
            accepted = listener.accept() => {
                let (stream, _) = match accepted {
                    Ok(peer) => peer,
                    Err(error) => { Context::default().error("paired_viewer", "accept_local", &error); break; }
                };
                let Ok(slot) = slots.clone().try_acquire_owned() else {
                    Context::default().record("paired_viewer", "accept_local", "busy");
                    continue;
                };
                let client = client.clone();
                tokio::spawn(async move {
                    let _slot = slot;
                    let _ = viewer_session(&client, stream, share_claude).await;
                });
            }
        }
    }
}

impl Client {
    fn read(path: &Path, copied_workspace: Option<&Path>) -> io::Result<Self> {
        let data = fs::read(path)?;
        if let Ok(config) = serde_json::from_slice::<ViewerConfig>(&data) {
            let certificate = CertificateDer::from_pem_file(config.certificate).map_err(other)?;
            return Self::new(config.endpoint, config.installation_id, Sha256::digest(certificate.as_ref()).into(), read_token(&config.token_file)?, copied_workspace);
        }
        pairing::read_device(path, copied_workspace)
    }

    fn new(endpoint: Url, expected_id: String, fingerprint: [u8; 32], token: String, copied_workspace: Option<&Path>) -> io::Result<Self> {
        validate_endpoint(&endpoint, &expected_id)?;
        let builder = rustls::ClientConfig::builder();
        let algorithms = builder.crypto_provider().signature_verification_algorithms;
        let tls = builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(Pinned { fingerprint, algorithms }))
            .with_no_client_auth();
        Ok(Self {
            endpoint,
            child: copied_workspace
                .map(|path| URL_SAFE_NO_PAD.encode(path.as_os_str().as_encoded_bytes())),
            expected_id,
            token,
            tls: TlsConnector::from(Arc::new(tls)),
        })
    }

    async fn open(&self) -> io::Result<(WebSocketStream<tokio_rustls::client::TlsStream<TcpStream>>, String, OwnerFeatures)> {
        self.open_with_invite(None).await
    }

    async fn open_with_invite(
        &self,
        invite: Option<&str>,
    ) -> io::Result<(
        WebSocketStream<tokio_rustls::client::TlsStream<TcpStream>>,
        String,
        OwnerFeatures,
    )> {
        let mut stage = "tcp_connect";
        let result = timed(HANDSHAKE, async {
            let host = self
                .endpoint
                .host()
                .expect("validated endpoint")
                .to_string();
            let host = host.trim_matches(['[', ']']);
            let port = self.endpoint.port_or_known_default().expect("wss port");
            let tcp = TcpStream::connect((host, port)).await?;
            stage = "tls_handshake";
            tcp.set_nodelay(true)?;
            let tls = self
                .tls
                .connect(ServerName::try_from(host.to_owned()).map_err(other)?, tcp)
                .await?;
            stage = "websocket_upgrade";
            let mut request = self
                .endpoint
                .as_str()
                .into_client_request()
                .map_err(other)?;
            request.headers_mut().insert(
                header::SEC_WEBSOCKET_PROTOCOL,
                SUBPROTOCOL.parse().expect("protocol"),
            );
            request.headers_mut().insert(
                header::AUTHORIZATION,
                format!("Bearer {}", self.token).parse().map_err(other)?,
            );
            if let Some(invite) = invite {
                request.headers_mut().insert(INVITE_HEADER, invite.parse().map_err(other)?);
            }
            if let Some(child) = &self.child {
                request
                    .headers_mut()
                    .insert(CHILD_HEADER, child.parse().map_err(other)?);
            }
            let (mut socket, response) = client_async_with_config(request, tls, Some(ws_config()))
                .await
                .map_err(upgrade_error)?;
            if response
                .headers()
                .get(header::SEC_WEBSOCKET_PROTOCOL)
                .and_then(|value| value.to_str().ok())
                != Some(SUBPROTOCOL)
            {
                return Err(other(
                    "The installation did not negotiate the Kraken Protobuf protocol.",
                ));
            }
            let request = Request {
                version: Version::V1,
                request_id: "installation".into(),
                command: Command::DescribeInstallation,
            };
            stage = "installation_presence";
            socket
                .send(Message::Binary(sync_proto::encode_request(&request).into()))
                .await
                .map_err(other)?;
            let frame = read_binary(&mut socket).await?;
            let Some(ServerFrame::Reply {
                request_id,
                result:
                    Reply::Installation {
                        installation_id,
                        name,
                        online,
                    },
                ..
            }) = sync_proto::decode_server_frame(&frame)
            else {
                return Err(other("The remote installation identity is unavailable."));
            };
            if request_id != "installation" || installation_id != self.expected_id {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "The remote installation does not match the pairing.",
                ));
            }
            if !online {
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionRefused,
                    "The remote Kraken backend is offline.",
                ));
            }
            let supported = |header| response.headers().get(header).is_some_and(|value| value == "1");
            Ok((socket, name, OwnerFeatures {
                #[cfg(target_os = "macos")]
                claude_access: supported(ACCESS_HEADER),
                chat_safety: supported(CHAT_SAFETY_HEADER),
            }))
        })
        .await;
        result.inspect_err(|error| Context::default().error("paired_viewer", stage, error))
    }
}

fn validate_endpoint(endpoint: &Url, installation_id: &str) -> io::Result<()> {
    if endpoint.scheme() != "wss"
        || endpoint.path() != SOCKET_PATH
        || !endpoint.username().is_empty()
        || endpoint.password().is_some()
        || endpoint.query().is_some()
        || endpoint.fragment().is_some()
        || endpoint.host().is_none()
        || !crate::claude_store::is_uuid(installation_id)
    {
        return Err(other("Expected a paired wss:// address ending in /v1/socket and an installation UUID."));
    }
    Ok(())
}

/// Owns the native network listener and its connections in the chat owner process.
pub struct OwnerListener {
    stop: Option<oneshot::Sender<()>>,
    worker: Option<JoinHandle<io::Result<()>>>,
}

impl OwnerListener {
    pub fn bind(config: &Path, owner_socket: &Path, allow_copies: bool) -> io::Result<Self> {
        let config: ServerConfig = serde_json::from_slice(&fs::read(config)?)?;
        if !crate::claude_store::is_uuid(&config.installation_id) || !owner_socket.is_absolute() {
            return Err(other(
                "Configure a stable installation UUID and absolute owner socket path.",
            ));
        }
        let certs = CertificateDer::pem_file_iter(&config.certificate)
            .map_err(other)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(other)?;
        let key =
            PrivateKeyDer::from_pem_slice(&read_private(&config.private_key)?).map_err(other)?;
        let tls = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .map_err(other)?;
        let token_hash = Sha256::digest(read_token(&config.token_file)?.as_bytes()).into();
        let devices = config.devices()?;
        let server = Arc::new(OwnerEndpoint {
            owner_socket: owner_socket.to_owned(),
            allow_copies,
            hostname: hostname()?,
            installation_id: config.installation_id,
            tls: TlsAcceptor::from(Arc::new(tls)),
            token_hash: (!config.device_only).then_some(token_hash),
            devices,
        });
        let listener = std::net::TcpListener::bind(config.bind)?;
        listener.set_nonblocking(true)?;
        let address = listener.local_addr()?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let (stop, stopped) = oneshot::channel();
        let worker = std::thread::Builder::new()
            .name("kraken-protobuf-owner".into())
            .spawn(move || runtime.block_on(accept_owner_connections(listener, server, stopped)))?;
        println!("Kraken Protobuf listening on {address}");
        Ok(Self {
            stop: Some(stop),
            worker: Some(worker),
        })
    }

    pub fn check(&mut self) -> io::Result<()> {
        if self.worker.as_ref().is_some_and(JoinHandle::is_finished) {
            self.worker
                .take()
                .unwrap()
                .join()
                .map_err(|_| other("The Kraken listener failed."))??;
            return Err(other("The Kraken listener stopped."));
        }
        Ok(())
    }
}

impl Drop for OwnerListener {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

struct OwnerEndpoint {
    owner_socket: PathBuf,
    allow_copies: bool,
    hostname: String,
    installation_id: String,
    tls: TlsAcceptor,
    token_hash: Option<[u8; 32]>,
    devices: PathBuf,
}

async fn accept_owner_connections(
    listener: std::net::TcpListener,
    owner: Arc<OwnerEndpoint>,
    mut stop: oneshot::Receiver<()>,
) -> io::Result<()> {
    let listener = TcpListener::from_std(listener)?;
    let slots = Arc::new(Semaphore::new(16));
    loop {
        let (tcp, _) = tokio::select! {
            _ = &mut stop => return Ok(()),
            accepted = listener.accept() => accepted.inspect_err(|error| Context::default().error("paired_owner", "accept_tcp", error))?,
        };
        let Ok(slot) = slots.clone().try_acquire_owned() else {
            Context::default().record("paired_owner", "accept_tcp", "busy");
            continue;
        };
        let owner = Arc::clone(&owner);
        tokio::spawn(async move {
            let _slot = slot;
            let mut context = Context::default();
            let mut stage = "tcp_prepare";
            if let Err(error) = server_session(tcp, owner, &mut context, &mut stage).await {
                context.error("paired_owner", stage, &error);
            }
        });
    }
}

async fn server_session(tcp: TcpStream, owner: Arc<OwnerEndpoint>, context: &mut Context, stage: &mut &'static str) -> io::Result<()> {
    tcp.set_nodelay(true)?;
    let mut owner_socket = owner.owner_socket.clone();
    let mut enrollment = None;
    let mut device = None;
    *stage = "tls_handshake";
    let socket = timed(HANDSHAKE, async {
        let tls = owner.tls.accept(tcp).await?;
        *stage = "websocket_upgrade";
        let callback = |request: &UpgradeRequest, mut response: UpgradeResponse| {
            if request.uri().path_and_query().map(|path| path.as_str()) != Some(SOCKET_PATH)
                || request
                    .headers()
                    .get(header::SEC_WEBSOCKET_PROTOCOL)
                    .and_then(|value| value.to_str().ok())
                    != Some(SUBPROTOCOL)
            {
                return Err(reject(StatusCode::BAD_REQUEST));
            }
            let mut authorization = request.headers().get_all(header::AUTHORIZATION).iter();
            let token = authorization
                .next()
                .and_then(|header| header.to_str().ok())
                .and_then(|header| header.strip_prefix("Bearer "));
            let mut invites = request.headers().get_all(INVITE_HEADER).iter();
            let invite = invites.next();
            if authorization.next().is_some()
                || invites.next().is_some()
                || !token.is_some_and(|token| match invite {
                    Some(invite) => !request.headers().contains_key(CHILD_HEADER)
                        && invite.to_str().ok().is_some_and(|invite| {
                            if !pairing::can_claim(&owner.devices, invite, token) { return false; }
                            enrollment = Some((invite.to_owned(), token.to_owned()));
                            true
                        }),
                    None => {
                        device = pairing::grant(&owner.devices, token);
                        device.is_some() || (valid_token(token) && owner.token_hash.as_ref().is_some_and(|expected|
                            bool::from(expected.ct_eq(Sha256::digest(token.as_bytes()).as_slice()))))
                    }
                })
            {
                return Err(reject(StatusCode::UNAUTHORIZED));
            }
            if let Some(child) = request.headers().get(CHILD_HEADER) {
                if !owner.allow_copies {
                    return Err(reject(StatusCode::FORBIDDEN));
                }
                let child = URL_SAFE_NO_PAD
                    .decode(child.as_bytes())
                    .ok()
                    .filter(|value| value.len() <= 4096)
                    .and_then(|value| String::from_utf8(value).ok())
                    .map(PathBuf::from)
                    .filter(|path| path.is_absolute());
                let Some(child) = child else {
                    return Err(reject(StatusCode::BAD_REQUEST));
                };
                owner_socket =
                    crate::desktop_bridge::copied_owner_socket(&owner.owner_socket, &child);
            }
            response.headers_mut().insert(
                header::SEC_WEBSOCKET_PROTOCOL,
                SUBPROTOCOL.parse().expect("protocol"),
            );
            response.headers_mut().insert(ACCESS_HEADER, header::HeaderValue::from_static("1"));
            response.headers_mut().insert(CHAT_SAFETY_HEADER, header::HeaderValue::from_static("1"));
            Ok(response)
        };
        accept_hdr_async_with_config(tls, callback, Some(ws_config()))
            .await
            .map_err(upgrade_error)
    })
    .await?;
    let Some(grant) = device.as_ref() else {
        return serve_authorized(socket, owner, owner_socket, enrollment, None, context, stage).await;
    };
    // Cancel blocked reads, idle streams and pending writes on revocation.
    tokio::select! {
        biased;
        _ = grant.disconnected() => Err(io::ErrorKind::PermissionDenied.into()),
        result = serve_authorized(socket, owner, owner_socket, enrollment, Some(grant), context, stage) => result,
    }
}

fn check_grant(device: Option<&crate::device_access::Grant>) -> io::Result<()> {
    if device.is_some_and(|grant| !grant.valid()) { return Err(io::ErrorKind::PermissionDenied.into()); }
    Ok(())
}

async fn serve_authorized(
    mut socket: WebSocketStream<tokio_rustls::server::TlsStream<TcpStream>>,
    owner: Arc<OwnerEndpoint>, owner_socket: PathBuf, enrollment: Option<(String, String)>,
    device: Option<&crate::device_access::Grant>, context: &mut Context, stage: &mut &'static str,
) -> io::Result<()> {
    *stage = "read_presence_request";
    let frame = timed(HANDSHAKE, read_binary(&mut socket)).await?;
    let (id, command) = sync_proto::decode_request(&frame).ok_or_else(invalid_frame)?;
    if id.is_empty()
        || id.len() > 128
        || serde_json::from_value::<Command>(command)? != Command::DescribeInstallation
    {
        return Err(invalid_frame());
    }
    check_grant(device)?;
    let local = crate::desktop_bridge::connect_peer(&owner_socket);
    *stage = "write_presence_reply";
    let presence = ServerFrame::Reply {
        version: Version::V1,
        request_id: id,
        result: Reply::Installation {
            installation_id: owner.installation_id.clone(),
            name: owner.hostname.clone(),
            online: local.is_ok(),
        },
    };
    timed(HANDSHAKE, async {
        socket
            .send(Message::Binary(
                sync_proto::encode_server_frame(&presence).into(),
            ))
            .await
            .map_err(other)
    })
    .await?;
    *stage = "connect_owner_ipc";
    let local = local?;
    local.set_nonblocking(true)?;
    let mut local = BufReader::new(UnixStream::from_std(local)?);
    *stage = "read_request";
    let frame = match timed(HANDSHAKE, read_binary(&mut socket)).await {
        Err(error) if matches!(error.kind(), io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset) => return Ok(()),
        result => result?,
    };
    let (id, Body::Request(request)) = owner::decode(&frame).ok_or_else(invalid_frame)? else {
        return Err(invalid_frame());
    };
    let request: crate::desktop_bridge::Request = serde_json::from_value(request).map_err(|_| invalid_frame())?;
    *context = request.operation.communication_context();
    if enrollment.is_some() && !matches!(request.operation, crate::desktop_bridge::Operation::OwnerHello { .. }) {
        return Err(invalid_frame());
    }
    check_grant(device)?;
    *stage = "write_owner_ipc";
    write_local(&mut local, serde_json::to_value(request)?).await?;
    *stage = "read_owner_ipc";
    let reply = tokio::select! {
        reply = timed(FRAME_TIMEOUT, read_local(&mut local)) => reply?,
        _ = read_binary(&mut socket) => return Err(io::ErrorKind::ConnectionAborted.into()),
    };
    let reason = match reply["type"].as_str() {
        Some("unavailable") => Some("unavailable"),
        Some("busy") => Some("busy"),
        Some("engine_changed") => Some("owner_changed"),
        Some("unknown_request") => Some("unknown_request"),
        Some("request_failed") => Some("request_failed"),
        _ => None,
    };
    if let Some(reason) = reason {
        context.record("paired_owner", "owner_ipc_reply", reason);
    }
    if let Some((invite, token)) = enrollment {
        if matches!(serde_json::from_value::<crate::desktop_bridge::Reply>(reply.clone())?, crate::desktop_bridge::Reply::Hello { .. })
            && pairing::claim(&owner.devices, &invite, &token).is_err()
        {
            return send_body(&mut socket, &id, Body::Reply(serde_json::to_value(crate::desktop_bridge::Reply::Unavailable)?)).await;
        }
        return send_body(&mut socket, &id, Body::Reply(reply)).await;
    }
    check_grant(device)?;
    *stage = "write_reply";
    send_body(&mut socket, &id, Body::Reply(reply)).await?;
    *stage = "stream";
    relay(local, socket, id, device).await
}

async fn viewer_session(client: &Client, stream: UnixStream, _share_claude: bool) -> io::Result<()> {
    let mut local = BufReader::new(stream);
    let request = timed(HANDSHAKE, read_local(&mut local)).await.inspect_err(|error| {
        Context::default().error("paired_viewer", "read_local_request", error);
    })?;
    let context = Context::owner_request(&request["operation"]);
    let mut stage = "connect_for_request";
    let response = async {
        let (mut socket, _, features) = client.open().await?;
        if !features.chat_safety
            && ["/operation/type", "/operation/command/type"].iter().any(|path| {
                request.pointer(path).and_then(serde_json::Value::as_str) == Some("chat_safety")
            })
        {
            let reply = serde_json::to_value(crate::desktop_bridge::Reply::ChatSafetyUnsupported)?;
            write_local(&mut local, reply).await?;
            return Ok(None);
        }
        #[cfg(target_os = "macos")]
        let request = if _share_claude && features.claude_access {
            stage = "refresh_claude_access";
            let mut early = [0];
            let (selected, request) = tokio::select! {
                biased;
                _ = local.read(&mut early) => {
                    stage = "local_caller_closed";
                    return Err(invalid_frame());
                },
                prepared = async {
                    let opened = std::time::Instant::now();
                    let request = share_claude_access(request).await?;
                    // Discovery opens an owner IPC connection with a shorter deadline than renewal.
                    if opened.elapsed() >= Duration::from_secs(2) {
                        stage = "reconnect_after_refresh";
                        drop(socket);
                        let (replacement, _, features) = client.open().await?;
                        if !features.claude_access {
                            return Err(other("Claude sign-in sharing is unavailable on the paired installation."));
                        }
                        socket = replacement;
                    }
                    Ok::<_, io::Error>((socket, request))
                } => prepared?,
            };
            socket = selected;
            request
        } else {
            request
        };
        stage = "write_request";
        send_body(&mut socket, ID, Body::Request(request)).await?;
        stage = "read_reply";
        let mut early = [0];
        let frame = tokio::select! {
            reply = timed(FRAME_TIMEOUT, read_binary(&mut socket)) => reply?,
            _ = local.read(&mut early) => {
                stage = "local_caller_closed";
                return Err(invalid_frame());
            },
        };
        let (id, Body::Reply(reply)) = owner::decode(&frame).ok_or_else(invalid_frame)? else {
            return Err(invalid_frame());
        };
        if id != ID || reply["type"] == "owner_link_failed" {
            return Err(invalid_frame());
        }
        Ok::<_, io::Error>(Some((socket, id, reply)))
    }.await;
    match response {
        Ok(Some((socket, id, reply))) => {
            write_local(&mut local, reply).await.inspect_err(|error| context.error("paired_viewer", "write_local_reply", error))?;
            relay(local, socket, id, None).await.inspect_err(|error| context.error("paired_viewer", "stream", error))
        }
        Ok(None) => Ok(()),
        Err(error) => {
            if stage == "local_caller_closed" {
                context.record("paired_viewer", stage, "disconnected");
            } else {
                context.error("paired_viewer", stage, &error);
            }
            let reply = crate::desktop_bridge::Reply::OwnerLinkFailed { message: error.to_string() };
            write_local(&mut local, serde_json::to_value(reply)?).await
        }
    }
}

#[cfg(target_os = "macos")]
async fn share_claude_access(request: serde_json::Value) -> io::Result<serde_json::Value> {
    use crate::desktop_bridge::{Operation, Request};

    let mut typed = Request::deserialize(&request).map_err(|_| invalid_frame())?;
    let command = match &mut typed.operation {
        Operation::FromFrontend { command, .. } => command.as_mut(),
        command => command,
    };
    if command.claude_submission_engine().is_none() {
        return Ok(request);
    }
    let Some(access) = tokio::task::spawn_blocking(crate::claude_access::mac_access).await.map_err(other)? else {
        return Ok(request);
    };
    let original = std::mem::replace(command, Operation::Hello);
    *command = Operation::WithClaudeAccess { access, command: Box::new(original) };
    serde_json::to_value(typed).map_err(other)
}

async fn relay<S: AsyncRead + tokio::io::AsyncWrite + Unpin>(
    mut local: BufReader<UnixStream>,
    mut socket: WebSocketStream<S>,
    id: String,
    device: Option<&crate::device_access::Grant>,
) -> io::Result<()> {
    let mut chunk = vec![0; CHUNK];
    loop {
        tokio::select! {
            inbound = socket.next() => {
                match inbound.unwrap_or(Err(WsError::ConnectionClosed)).map_err(other)? {
                    Message::Binary(frame) => {
                        let (request, Body::Stream(bytes)) = owner::decode(&frame).ok_or_else(invalid_frame)? else { return Err(invalid_frame()); };
                        if request != id || bytes.is_empty() || bytes.len() > CHUNK { return Err(invalid_frame()); }
                        check_grant(device)?;
                        timed(HANDSHAKE, local.write_all(&bytes)).await?;
                    }
                    Message::Ping(_) => timed(HANDSHAKE, async { socket.flush().await.map_err(other) }).await?,
                    Message::Pong(_) => (),
                    Message::Close(_) => return Ok(()),
                    _ => return Err(invalid_frame()),
                }
            }
            local_read = local.read(&mut chunk) => {
                let bytes = local_read?;
                if bytes == 0 {
                    let _ = timed(HANDSHAKE, async { socket.close(None).await.map_err(other) }).await;
                    return Ok(());
                }
                check_grant(device)?;
                send_body(&mut socket, &id, Body::Stream(chunk[..bytes].to_vec())).await?;
            }
        }
    }
}

async fn read_local(local: &mut BufReader<UnixStream>) -> io::Result<serde_json::Value> {
    let mut bytes = Vec::new();
    local
        .take((FRAME_LIMIT + 1) as u64)
        .read_until(b'\n', &mut bytes)
        .await?;
    if bytes.len() > FRAME_LIMIT || bytes.last() != Some(&b'\n') {
        return Err(invalid_frame());
    }
    serde_json::from_slice(&bytes).map_err(|_| invalid_frame())
}

async fn write_local(
    local: &mut BufReader<UnixStream>,
    value: serde_json::Value,
) -> io::Result<()> {
    let mut bytes = serde_json::to_vec(&value)?;
    bytes.push(b'\n');
    if bytes.len() > FRAME_LIMIT {
        return Err(invalid_frame());
    }
    timed(HANDSHAKE, local.write_all(&bytes)).await
}

async fn send_body<S: AsyncRead + tokio::io::AsyncWrite + Unpin>(
    socket: &mut WebSocketStream<S>,
    id: &str,
    body: Body,
) -> io::Result<()> {
    let frame = owner::encode(id, body);
    if frame.len() > FRAME_LIMIT {
        return Err(invalid_frame());
    }
    timed(HANDSHAKE, async {
        socket
            .send(Message::Binary(frame.into()))
            .await
            .map_err(other)
    })
    .await
}

async fn read_binary<S: AsyncRead + tokio::io::AsyncWrite + Unpin>(
    socket: &mut WebSocketStream<S>,
) -> io::Result<Vec<u8>> {
    loop {
        match socket
            .next()
            .await
            .unwrap_or(Err(WsError::ConnectionClosed))
            .map_err(|error| match error {
                WsError::ConnectionClosed | WsError::AlreadyClosed
                | WsError::Protocol(tokio_tungstenite::tungstenite::error::ProtocolError::ResetWithoutClosingHandshake) => {
                    io::Error::new(io::ErrorKind::UnexpectedEof, error)
                }
                WsError::Io(error) => error,
                error => other(error),
            })?
        {
            Message::Binary(frame) => return Ok(frame.to_vec()),
            Message::Ping(_) => socket.flush().await.map_err(other)?,
            Message::Pong(_) => (),
            Message::Close(_) => return Err(io::ErrorKind::UnexpectedEof.into()),
            _ => return Err(invalid_frame()),
        }
    }
}

async fn timed<T>(timeout: Duration, future: impl Future<Output = io::Result<T>>) -> io::Result<T> {
    tokio::time::timeout(timeout, future)
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "The Kraken connection timed out."))?
}

fn ws_config() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_message_size(Some(FRAME_LIMIT))
        .max_frame_size(Some(FRAME_LIMIT))
}

pub fn hostname() -> io::Result<String> {
    let mut bytes = [0u8; 256];
    if unsafe { libc::gethostname(bytes.as_mut_ptr().cast(), bytes.len()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let end = bytes
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(bytes.len());
    let name = std::str::from_utf8(&bytes[..end]).map_err(other)?;
    if name.is_empty() || name.chars().any(char::is_control) {
        return Err(other("The server hostname is invalid."));
    }
    Ok(name.into())
}

fn read_private(path: &Path) -> io::Result<Vec<u8>> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    use std::os::unix::fs::MetadataExt;
    if !metadata.is_file()
        || metadata.len() > 16384
        || metadata.mode() & 0o077 != 0
        || metadata.uid() != unsafe { libc::geteuid() }
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "The pairing secret or private key needs a private file owned by this account.",
        ));
    }
    let mut bytes = Vec::new();
    file.take(16385).read_to_end(&mut bytes)?;
    if bytes.len() > 16384 {
        return Err(invalid_frame());
    }
    Ok(bytes)
}

fn read_token(path: &Path) -> io::Result<String> {
    let bytes = read_private(path)?;
    let token = std::str::from_utf8(&bytes).map_err(other)?.trim();
    if !valid_token(token) {
        return Err(other("The pairing secret must be 64 hexadecimal digits."));
    }
    Ok(token.into())
}

fn valid_token(token: &str) -> bool {
    token.len() == 64 && token.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn reject(status: StatusCode) -> ErrorResponse {
    let mut response = ErrorResponse::new(None);
    *response.status_mut() = status;
    response
}

fn upgrade_error(error: tokio_tungstenite::tungstenite::Error) -> io::Error {
    use tokio_tungstenite::tungstenite::Error;
    match error {
        Error::Http(response) if response.status() == StatusCode::UNAUTHORIZED => io::Error::new(
            io::ErrorKind::PermissionDenied,
            "The installation rejected the pairing secret.",
        ),
        Error::Http(_) => other("The installation refused the Protobuf connection."),
        _ => other(error),
    }
}

fn invalid_frame() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "Invalid Kraken Protobuf frame.")
}
/// Trusts exactly the paired certificate. The pin alone identifies the installation, so the
/// address it is dialed at and its CA flag do not matter; the handshake signature still must
/// come from that certificate's key.
#[derive(Debug)]
struct Pinned {
    fingerprint: [u8; 32],
    algorithms: rustls::crypto::WebPkiSupportedAlgorithms,
}

impl rustls::client::danger::ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        if intermediates.is_empty() && self.fingerprint[..] == Sha256::digest(end_entity.as_ref())[..] {
            Ok(rustls::client::danger::ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::InvalidCertificate(rustls::CertificateError::ApplicationVerificationFailure))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, certificate, signature, &self.algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, certificate, signature, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

fn other(error: impl std::fmt::Display) -> io::Error {
    io::Error::other(error.to_string())
}
