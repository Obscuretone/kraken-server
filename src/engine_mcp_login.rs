use super::*;
use sha2::{Digest, Sha256};

const LOGIN_WINDOW: Duration = Duration::from_secs(90);
const LOGIN_LIMIT: usize = 16;
const UNAVAILABLE: &str =
    "Codex could not confirm the MCP sign-in. Reopen MCP Servers to try again.";

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct McpLoginScope {
    pub workspace: PathBuf,
    pub thread: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct McpLoginServer {
    pub name: String,
    revision: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum McpLoginCommand {
    Inventory,
    LoadConnections,
    Begin {
        request: String,
        server: McpLoginServer,
    },
    Status {
        request: String,
    },
    Forget {
        request: String,
    },
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(transparent)]
pub struct McpAuthorizationUrl(String);

impl std::fmt::Debug for McpAuthorizationUrl {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("McpAuthorizationUrl(<redacted>)")
    }
}

impl McpAuthorizationUrl {
    pub fn as_str(&self) -> &str {
        &self.0
    }
    pub fn is_valid(&self) -> bool {
        Self::parse(&self.0).is_some()
    }

    fn parse(input: &str) -> Option<Self> {
        if input.len() > 8192 || input.chars().any(|ch| ch.is_control() || ch == '\\') {
            return None;
        }
        let url = url::Url::parse(input).ok()?;
        if !url.username().is_empty() || url.password().is_some() || url.fragment().is_some() {
            return None;
        }
        let host = url.host()?;
        let loopback = match host {
            url::Host::Ipv4(address) => address.is_loopback(),
            url::Host::Ipv6(address) => address.is_loopback(),
            url::Host::Domain(name) => name == "localhost",
        };
        if !(url.scheme() == "https" || (url.scheme() == "http" && loopback)) {
            return None;
        }
        Some(Self(url.into()))
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum McpLoginStatus {
    Waiting,
    Authorized,
    Unsuccessful,
    Expired,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum McpLoginReply {
    Inventory {
        text: String,
        servers: Vec<McpLoginServer>,
        needs_load: bool,
    },
    Started {
        url: McpAuthorizationUrl,
    },
    Status {
        status: McpLoginStatus,
    },
}

pub type McpLoginResult = Result<McpLoginReply, String>;
pub type McpLoginSender = Sender<McpLoginResult>;

#[derive(Clone)]
pub(super) struct McpLoginRequest {
    scope: McpLoginScope,
    command: McpLoginCommand,
    reply: Option<McpLoginSender>,
    generation: u64,
}

pub(super) enum McpLoginStep {
    Thread,
    Loaded,
    Inventory,
    Config(Value),
    Begin,
    Confirm,
}

pub(super) struct McpLoginAttempt {
    scope: McpLoginScope,
    server: String,
    binding_revision: String,
    generation: u64,
    deadline: Instant,
    provider_id: Option<String>,
    status: McpLoginStatus,
    requested: bool,
    abandoned: bool,
}

impl McpLoginAttempt {
    fn accepts(&self, generation: u64, now: Instant, params: &Value) -> bool {
        self.generation == generation
            && self.status == McpLoginStatus::Waiting
            && self.deadline > now
            && self
                .provider_id
                .as_deref()
                .is_some_and(|id| params["loginId"].as_str() == Some(id))
            && params["name"].as_str() == Some(&self.server)
            && params["threadId"].as_str() == self.scope.thread.as_deref()
    }
}

impl Session<'_> {
    pub(super) fn mcp_login_request(
        &mut self,
        scope: McpLoginScope,
        command: McpLoginCommand,
        reply: Option<McpLoginSender>,
    ) -> io::Result<()> {
        let read = McpLoginRequest {
            scope,
            command,
            reply,
            generation: self.account_generation,
        };
        if !native_workspace_matches(&read.scope.workspace, &read.scope.workspace)
            || read.reply.is_some()
                && (read.scope.workspace != self.workspace
                    || !self.allows_native_workspace(&read.scope.workspace))
            || read
                .scope
                .thread
                .as_deref()
                .is_some_and(|thread| !valid_id(thread) || claude_store::is_thread(thread))
        {
            return self.mcp_login_reply(read, Err(UNAVAILABLE.into()));
        }
        let now = Instant::now();
        self.mcp_logins.retain(|_, job| job.deadline > now);
        match &read.command {
            McpLoginCommand::Status { request } | McpLoginCommand::Forget { request } => {
                let mut status = McpLoginStatus::Expired;
                if let Some(job) = self
                    .mcp_logins
                    .get_mut(request)
                    .filter(|job| job.scope == read.scope && job.generation == read.generation)
                {
                    if matches!(read.command, McpLoginCommand::Forget { .. }) {
                        job.abandoned = true;
                        if !job.requested || job.status != McpLoginStatus::Waiting {
                            self.mcp_logins.remove(request);
                        }
                    } else if !job.abandoned {
                        status = job.status;
                        if status == McpLoginStatus::Authorized {
                            let params = config_read_params(&read.scope.workspace);
                            return self.request(
                                Pending::McpLogin(read, McpLoginStep::Confirm),
                                "config/read",
                                params,
                            );
                        }
                        if status != McpLoginStatus::Waiting {
                            self.mcp_logins.remove(request);
                        }
                    }
                }
                self.mcp_login_reply(read, Ok(McpLoginReply::Status { status }))
            }
            McpLoginCommand::Inventory
            | McpLoginCommand::LoadConnections
            | McpLoginCommand::Begin { .. } => {
                if read.reply.is_none()
                    && read
                        .scope
                        .thread
                        .as_deref()
                        .is_some_and(|thread| self.thread.as_deref() != Some(thread))
                {
                    return self.mcp_login_reply(
                        read,
                        Err("Open this Codex chat before checking its MCP servers.".into()),
                    );
                }
                if let McpLoginCommand::Begin { request, server } = &read.command {
                    if read.scope.thread.is_none()
                        || !valid_id(request)
                        || !valid_server_name(&server.name)
                    {
                        return self.mcp_login_reply(read, Err(UNAVAILABLE.into()));
                    }
                    if self.mcp_logins.len() >= LOGIN_LIMIT
                        || self.mcp_logins.contains_key(request)
                        || self.mcp_logins.values().any(|job| {
                            job.scope == read.scope
                                && job.server == server.name
                                && job.status == McpLoginStatus::Waiting
                        })
                    {
                        return self.mcp_login_reply(read, Err("An MCP sign-in is already pending. Complete it in your browser or wait for it to expire.".into()));
                    }
                    self.mcp_logins.insert(
                        request.clone(),
                        McpLoginAttempt {
                            scope: read.scope.clone(),
                            server: server.name.clone(),
                            binding_revision: server.revision.clone(),
                            generation: read.generation,
                            deadline: now + LOGIN_WINDOW + RESPONSE_TIMEOUT,
                            provider_id: None,
                            status: McpLoginStatus::Waiting,
                            requested: false,
                            abandoned: false,
                        },
                    );
                }
                if let Some(thread) = &read.scope.thread {
                    let params = json!({"threadId":thread,"includeTurns":false});
                    self.request(
                        Pending::McpLogin(read, McpLoginStep::Thread),
                        "thread/read",
                        params,
                    )
                } else if matches!(read.command, McpLoginCommand::Inventory) {
                    self.read_mcp_login_inventory(read)
                } else {
                    self.mcp_login_failed(read)
                }
            }
        }
    }

    fn read_mcp_login_inventory(&mut self, read: McpLoginRequest) -> io::Result<()> {
        let mut params = mcp_inventory_params(read.scope.thread.as_deref());
        if let McpLoginCommand::Begin { server, .. } = &read.command {
            params["serverName"] = json!(server.name);
            params["limit"] = json!(1);
        }
        self.request(
            Pending::McpLogin(read, McpLoginStep::Inventory),
            "mcpServerStatus/list",
            params,
        )
    }

    pub(super) fn mcp_login_response(
        &mut self,
        read: McpLoginRequest,
        step: McpLoginStep,
        value: &Value,
    ) -> io::Result<()> {
        if read.generation != self.account_generation
            || read.reply.is_some() && !self.allows_native_workspace(&read.scope.workspace)
            || read.reply.is_none()
                && read
                    .scope
                    .thread
                    .as_deref()
                    .is_some_and(|thread| self.thread.as_deref() != Some(thread))
            || matches!(&read.command, McpLoginCommand::Begin { request, .. } if self.mcp_logins.get(request).is_none_or(|job| job.abandoned && !matches!(step, McpLoginStep::Begin)))
        {
            return self.mcp_login_failed(read);
        }
        match step {
            McpLoginStep::Thread | McpLoginStep::Loaded => {
                let row = &value["thread"];
                if row["id"].as_str() != read.scope.thread.as_deref()
                    || row["ephemeral"].as_bool() != Some(false)
                    || row["cwd"].as_str().is_none_or(|cwd| {
                        !native_workspace_matches(Path::new(cwd), &read.scope.workspace)
                    })
                {
                    return self.mcp_login_failed(read);
                }
                if matches!(step, McpLoginStep::Thread) && row["status"]["type"] == "notLoaded" {
                    if !matches!(read.command, McpLoginCommand::Begin { .. })
                        && read.scope.thread.as_deref().is_some_and(|thread| self.mcp_switching(thread))
                    {
                        return self.mcp_login_reply(read, Ok(McpLoginReply::Inventory {
                            text: "Kraken is reconnecting this chat’s MCP servers.".into(),
                            servers: Vec::new(),
                            needs_load: false,
                        }));
                    }
                    return match read.command {
                        McpLoginCommand::Inventory => self.mcp_login_reply(
                            read,
                            Ok(McpLoginReply::Inventory {
                                text: "Codex has not loaded the MCP connections for this chat."
                                    .into(),
                                servers: Vec::new(),
                                needs_load: true,
                            }),
                        ),
                        McpLoginCommand::LoadConnections => {
                            let params = json!({"threadId":read.scope.thread,"cwd":read.scope.workspace,"excludeTurns":true});
                            self.request(
                                Pending::McpLogin(read, McpLoginStep::Loaded),
                                "thread/resume",
                                params,
                            )
                        }
                        _ => self.mcp_login_failed(read),
                    };
                }
                if matches!(step, McpLoginStep::Thread)
                    && matches!(read.command, McpLoginCommand::LoadConnections)
                    && row["status"]["type"] == "idle"
                    && let Some(thread) = read.scope.thread.as_deref()
                    && self.mcp_retries_exhausted.remove(thread)
                    && !self.start_mcp_reconnect(thread, &read.scope.workspace)
                {
                    self.mcp_retries_exhausted.insert(thread.into());
                }
                self.read_mcp_login_inventory(read)
            }
            McpLoginStep::Inventory => {
                if !value["data"].is_array() {
                    return self.mcp_login_failed(read);
                }
                if read.scope.thread.is_none() {
                    return self.mcp_login_reply(
                        read,
                        Ok(McpLoginReply::Inventory {
                            text: inventory_text(Inventory::Mcp, value),
                            servers: Vec::new(),
                            needs_load: false,
                        }),
                    );
                }
                if let McpLoginCommand::Begin { server, .. } = &read.command
                    && !login_needed(value, &server.name)
                {
                    return self.mcp_login_failed(read);
                }
                let params = config_read_params(&read.scope.workspace);
                self.request(
                    Pending::McpLogin(read, McpLoginStep::Config(value.clone())),
                    "config/read",
                    params,
                )
            }
            McpLoginStep::Config(inventory) => {
                if let McpLoginCommand::Begin { server, request } = &read.command {
                    if mcp_candidate(value, &server.name).as_ref() != Some(server) {
                        return self.mcp_login_failed(read);
                    }
                    let params = json!({"name":server.name,"threadId":read.scope.thread,"timeoutSecs":LOGIN_WINDOW.as_secs()});
                    self.mcp_logins
                        .get_mut(request)
                        .expect("validated sign-in attempt")
                        .requested = true;
                    return self.request(
                        Pending::McpLogin(read, McpLoginStep::Begin),
                        "mcpServer/oauth/login",
                        params,
                    );
                }
                let servers: Vec<_> = inventory["data"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .take(30)
                    .filter_map(|row| {
                        let name = row["name"].as_str()?;
                        login_needed(&inventory, name)
                            .then(|| mcp_candidate(value, name))
                            .flatten()
                    })
                    .collect();
                let thread = read.scope.thread.as_deref();
                let inventory = mcp_current_inventory(inventory, thread.and_then(|thread| self.stale_mcp.get(thread)));
                let mut text = inventory_text(Inventory::Mcp, &inventory);
                let exhausted = thread.is_some_and(|thread| self.mcp_retries_exhausted.contains(thread));
                if exhausted {
                    text.push_str("\n\nMCP reconnect stopped after three attempts.");
                } else if thread.is_some_and(|thread| self.mcp_reconnects.contains_key(thread)) {
                    text.push_str("\n\nKraken is reconnecting this chat’s MCP servers.");
                }
                self.mcp_login_reply(
                    read,
                    Ok(McpLoginReply::Inventory {
                        text,
                        needs_load: exhausted && servers.is_empty(),
                        servers,
                    }),
                )
            }
            McpLoginStep::Begin => {
                let McpLoginCommand::Begin { request, .. } = &read.command else {
                    return self.mcp_login_failed(read);
                };
                let Some(provider_id) = value["loginId"].as_str().filter(|id| valid_id(id)) else {
                    return self.mcp_login_failed(read);
                };
                let Some(url) = value["authorizationUrl"]
                    .as_str()
                    .and_then(McpAuthorizationUrl::parse)
                else {
                    return self.mcp_login_failed(read);
                };
                let Some(job) = self.mcp_logins.get_mut(request) else {
                    return self.mcp_login_failed(read);
                };
                job.provider_id = Some(provider_id.into());
                job.deadline = Instant::now() + LOGIN_WINDOW;
                if job.abandoned {
                    return self.mcp_login_reply(read, Err(UNAVAILABLE.into()));
                }
                self.mcp_login_reply(read, Ok(McpLoginReply::Started { url }))
            }
            McpLoginStep::Confirm => {
                let McpLoginCommand::Status { request } = &read.command else {
                    return self.mcp_login_failed(read);
                };
                let finished = self.mcp_logins.get(request).is_some_and(|job| {
                    job.scope == read.scope
                        && job.generation == read.generation
                        && !job.abandoned
                        && job.deadline > Instant::now()
                        && job.status == McpLoginStatus::Authorized
                });
                let valid = finished
                    && self.mcp_logins.remove(request).is_some_and(|job| {
                        mcp_candidate(value, &job.server)
                            .is_some_and(|server| server.revision == job.binding_revision)
                    });
                if valid {
                    self.mcp_login_reply(
                        read,
                        Ok(McpLoginReply::Status {
                            status: McpLoginStatus::Authorized,
                        }),
                    )
                } else {
                    self.mcp_login_reply(read, Err("The MCP connection changed during sign-in. Reopen MCP Servers to check it.".into()))
                }
            }
        }
    }

    pub(super) fn mcp_login_completed(&mut self, params: &Value) {
        let Some(success) = params["success"].as_bool() else {
            return;
        };
        let now = Instant::now();
        if let Some(job) = self
            .mcp_logins
            .values_mut()
            .find(|job| job.accepts(self.account_generation, now, params))
        {
            job.status = if success {
                McpLoginStatus::Authorized
            } else {
                McpLoginStatus::Unsuccessful
            };
        }
    }

    pub(super) fn mcp_login_failed(&mut self, read: McpLoginRequest) -> io::Result<()> {
        if let McpLoginCommand::Begin { request, .. } = &read.command {
            if self.mcp_logins.get(request).is_some_and(|job| {
                job.scope == read.scope
                    && job.generation == read.generation
                    && !(job.abandoned && job.requested)
            }) {
                self.mcp_logins.remove(request);
            }
        }
        let message = if matches!(read.command, McpLoginCommand::LoadConnections) {
            "Codex could not load this chat’s MCP connections. Check that the chat is available in this client."
        } else {
            UNAVAILABLE
        };
        self.mcp_login_reply(read, Err(message.into()))
    }

    fn mcp_login_reply(&self, read: McpLoginRequest, result: McpLoginResult) -> io::Result<()> {
        if let Some(reply) = read.reply {
            let _ = reply.send(result);
            return Ok(());
        }
        self.event(Event::McpLogin {
            scope: read.scope,
            command: read.command,
            result,
        })
    }
}

fn mcp_current_inventory(mut inventory: Value, stale: Option<&HashSet<String>>) -> Value {
    if let Some(stale) = stale
        && let Some(rows) = inventory["data"].as_array_mut()
    {
        for row in rows {
            if row["runtimeStatus"] == "connected"
                && row["name"].as_str().is_some_and(|name| stale.contains(name))
            {
                row["runtimeStatus"] = json!("notStarted");
                row["tools"] = Value::Null;
            }
        }
    }
    inventory
}

fn valid_server_name(name: &str) -> bool {
    valid_id(name) && !name.chars().any(char::is_whitespace)
}

fn login_needed(inventory: &Value, name: &str) -> bool {
    inventory["data"]
        .as_array()
        .into_iter()
        .flatten()
        .take(30)
        .any(|row| {
            row["name"].as_str() == Some(name)
                && (row["runtimeStatus"] == "authenticationRequired"
                    || row["runtimeStatus"] == "failed"
                        && row["failureReason"] == "reauthenticationRequired")
        })
}

fn mcp_candidate(config: &Value, name: &str) -> Option<McpLoginServer> {
    if !valid_server_name(name) {
        return None;
    }
    let settings = config.pointer("/config/mcp_servers")?.get(name)?;
    if settings["enabled"].as_bool() == Some(false) || !settings["command"].is_null() {
        return None;
    }
    settings["url"]
        .as_str()
        .and_then(McpAuthorizationUrl::parse)?;
    let revision = format!("{:x}", Sha256::digest(serde_json::to_vec(settings).ok()?));
    Some(McpLoginServer {
        name: name.into(),
        revision,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_mcp_tools_are_hidden_without_affecting_other_connections() {
        let inventory = mcp_current_inventory(json!({"data": [
            {"name": "offline", "runtimeStatus": "connected", "tools": {"old": {}}},
            {"name": "working", "runtimeStatus": "connected", "tools": {"read": {}}},
            {"name": "auth", "runtimeStatus": "authenticationRequired", "tools": {"cached": {}}},
        ]}), Some(&HashSet::from(["offline".into(), "auth".into()])));
        assert!(login_needed(&inventory, "auth"));
        let text = inventory_text(Inventory::Mcp, &inventory);
        assert!(text.contains("offline · Disconnected\nTool list unavailable"));
        assert!(text.contains("working · Connected\n1 tool"));
        assert!(text.contains("auth · Sign-in required\nTool list unavailable"));
    }

    #[test]
    fn completion_is_bound_to_the_attempt_and_cannot_be_replayed() {
        let now = Instant::now();
        let mut attempt = McpLoginAttempt {
            scope: McpLoginScope {
                workspace: PathBuf::from("/fixture"),
                thread: Some("thread-one".into()),
            },
            server: "fixture".into(),
            binding_revision: "fixture-binding".into(),
            generation: 4,
            deadline: now + LOGIN_WINDOW,
            provider_id: Some("provider-login".into()),
            status: McpLoginStatus::Waiting,
            requested: true,
            abandoned: false,
        };
        let matching = json!({"loginId":"provider-login","threadId":"thread-one","name":"fixture","success":true});
        assert!(attempt.accepts(4, now, &matching));
        for (key, wrong) in [
            ("loginId", "old-login"),
            ("threadId", "sibling-thread"),
            ("name", "other-server"),
        ] {
            let mut callback = matching.clone();
            callback[key] = json!(wrong);
            assert!(!attempt.accepts(4, now, &callback));
        }
        assert!(!attempt.accepts(5, now, &matching));
        assert!(!attempt.accepts(4, now + LOGIN_WINDOW, &matching));
        attempt.status = McpLoginStatus::Authorized;
        assert!(!attempt.accepts(4, now, &matching));
    }

    #[test]
    fn only_enabled_http_bindings_get_versioned_sign_in_and_browser_secrets_stay_private() {
        let config = |enabled, url| {
            json!({"config":{"mcp_servers":{"archive":{
                "enabled":enabled,"url":url,"oauth":{"client_secret":"fixture-secret"},
            }}}})
        };
        let first = mcp_candidate(&config(true, "https://example.test/mcp"), "archive").unwrap();
        assert_ne!(
            Some(first.clone()),
            mcp_candidate(&config(true, "https://example.test/other"), "archive")
        );
        assert_eq!(
            None,
            mcp_candidate(&config(false, "https://example.test/mcp"), "archive")
        );
        assert!(
            !serde_json::to_string(&first)
                .unwrap()
                .contains("fixture-secret")
        );
        let url =
            McpAuthorizationUrl::parse("https://signin.example.test/authorize?state=fixture-state")
                .unwrap();
        assert!(!format!("{url:?}").contains("fixture-state"));
        for blocked in [
            "file:///etc/hosts",
            "http://example.test/path",
            "https://user@example.test/authorize",
            "https://example.test/#token",
        ] {
            assert!(McpAuthorizationUrl::parse(blocked).is_none());
        }
        assert!(McpAuthorizationUrl::parse("http://127.0.0.1:42000/authorize").is_some());
    }
}
