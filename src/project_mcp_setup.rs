use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectMcpSetup {
    pub name: String,
    pub transport: ProjectMcpTransport,
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ProjectMcpTransport {
    Http {
        url: String,
        bearer_token_env_var: Option<String>,
    },
    Stdio {
        command: String,
        args: Vec<String>,
    },
}

impl std::fmt::Debug for ProjectMcpTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Http { .. } => "Http(<redacted>)",
            Self::Stdio { .. } => "Stdio(<redacted>)",
        })
    }
}

impl ProjectMcpSetup {
    pub fn validate(&self) -> Result<(), &'static str> {
        if !(1..=128).contains(&self.name.len())
            || !self
                .name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        {
            return Err("Enter a server name using letters, numbers, hyphens or underscores.");
        }
        match &self.transport {
            ProjectMcpTransport::Http {
                url,
                bearer_token_env_var,
            } => {
                if http_url(url).is_none() {
                    return Err(
                        "Enter an HTTP or HTTPS endpoint without embedded credentials or a fragment.",
                    );
                }
                if bearer_token_env_var
                    .as_ref()
                    .is_some_and(|name| !environment_name(name))
                {
                    return Err(
                        "Enter the name of a bearer token environment variable, or leave it blank for OAuth or no authentication.",
                    );
                }
            }
            ProjectMcpTransport::Stdio { command, args } => {
                if command.is_empty()
                    || command.trim() != command
                    || !literal(command)
                    || args.len() > 256
                    || args.iter().any(|arg| !literal(arg))
                    || command.len() + args.iter().map(String::len).sum::<usize>()
                        > crate::engine::INPUT_LIMIT
                {
                    return Err("Enter an executable name or path and one argument per line.");
                }
            }
        }
        Ok(())
    }

    pub(super) fn matches_config(&self, config: &Value) -> bool {
        let Some(row) = config
            .pointer("/config/mcp_servers")
            .and_then(|servers| servers.get(&self.name))
        else {
            return false;
        };
        if !(row["enabled"].is_null() || row["enabled"].as_bool() == Some(true)) {
            return false;
        }
        match &self.transport {
            ProjectMcpTransport::Http {
                url,
                bearer_token_env_var,
            } => {
                row["command"].is_null()
                    && row["url"].as_str().and_then(http_url) == http_url(url)
                    && row["bearer_token_env_var"].as_str() == bearer_token_env_var.as_deref()
            }
            ProjectMcpTransport::Stdio { command, args } => {
                row["url"].is_null()
                    && row["command"].as_str() == Some(command)
                    && (row["args"].is_null() && args.is_empty()
                        || row["args"].as_array().is_some_and(|values| {
                            values.len() == args.len()
                                && values
                                    .iter()
                                    .zip(args)
                                    .all(|(value, arg)| value.as_str() == Some(arg))
                        }))
            }
        }
    }
}

fn http_url(input: &str) -> Option<url::Url> {
    if input.len() > 8192 || input.chars().any(|ch| ch.is_control() || ch == '\\') {
        return None;
    }
    let url = url::Url::parse(input).ok()?;
    (matches!(url.scheme(), "http" | "https")
        && url.host().is_some()
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none())
    .then_some(url)
}

fn environment_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    name.len() <= 128
        && bytes
            .next()
            .is_some_and(|byte| byte.is_ascii_alphabetic() || byte == b'_')
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn literal(value: &str) -> bool {
    !value.chars().any(char::is_control)
}
