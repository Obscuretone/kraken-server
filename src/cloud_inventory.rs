use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

const PAGE_SIZE: usize = 20;
const MAX_PAGES: usize = 5;
const COMMAND_TIMEOUT: Duration = Duration::from_secs(4);
const INVENTORY_TIMEOUT: Duration = Duration::from_secs(18);
pub(crate) const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    kubectl: PathBuf,
    kubeconfig: PathBuf,
    context: String,
    namespace: String,
    service_account: String,
}

pub struct Service(Config);

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Inventory {
    pub context: String,
    pub account: String,
    pub project: String,
    pub deployments: ResourcePage,
    pub services: ResourcePage,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct ResourcePage {
    pub names: Vec<String>,
    pub more_available: bool,
}

#[derive(Deserialize)]
struct SubjectReview {
    status: SubjectStatus,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SubjectStatus {
    user_info: SubjectAccount,
}

#[derive(Deserialize)]
struct SubjectAccount {
    username: String,
}

#[derive(Deserialize)]
struct ResourceList {
    kind: String,
    metadata: ListMetadata,
    items: Vec<ResourceItem>,
}

#[derive(Deserialize)]
struct ListMetadata {
    #[serde(rename = "continue", default)]
    next: String,
}

#[derive(Deserialize)]
struct ResourceItem {
    metadata: ItemMetadata,
}

#[derive(Deserialize)]
struct ItemMetadata {
    name: String,
    namespace: String,
}

impl Service {
    pub fn open(path: &Path, workspace: &Path) -> io::Result<Self> {
        if !path.is_absolute() {
            return Err(io::Error::other(
                "Use an absolute cloud inventory configuration path.",
            ));
        }
        outside_workspace(path, workspace)?;
        let config: Config = serde_json::from_slice(&private_bytes(path, 8192)?)
            .map_err(|_| io::Error::other("Invalid cloud inventory configuration."))?;
        if !crate::providers::is_executable(&config.kubectl)
            || !config.kubeconfig.is_absolute()
            || !valid_context(&config.context)
            || !dns_label(&config.namespace)
            || !dns_name(&config.service_account)
        {
            return Err(io::Error::other(
                "Configure kubectl, a private kubeconfig, a context, a namespace and a service account.",
            ));
        }
        outside_workspace(&config.kubeconfig, workspace)?;
        drop(private_file(&config.kubeconfig)?);
        Ok(Self(config))
    }

    pub(crate) fn inventory(&self, stopped: &AtomicBool) -> io::Result<Inventory> {
        let config = &self.0;
        let credential = private_bytes(&config.kubeconfig, 1024 * 1024)?;
        let deadline = Instant::now() + INVENTORY_TIMEOUT;
        let review: SubjectReview =
            self.query(&["auth", "whoami", "-o", "json"], stopped, deadline)?;
        let account = review.status.user_info.username;
        if account
            != format!(
                "system:serviceaccount:{}:{}",
                config.namespace, config.service_account
            )
        {
            return Err(io::Error::other(
                "Kubernetes reported a different service account for this project.",
            ));
        }
        let deployments = self.resources(
            "/apis/apps/v1",
            "deployments",
            "DeploymentList",
            stopped,
            deadline,
        )?;
        let services = self.resources("/api/v1", "services", "ServiceList", stopped, deadline)?;
        if credential != private_bytes(&config.kubeconfig, 1024 * 1024)? {
            return Err(io::Error::other(
                "The Kubernetes credentials changed during this read. Try again.",
            ));
        }
        Ok(Inventory {
            context: config.context.clone(),
            account,
            project: config.namespace.clone(),
            deployments,
            services,
        })
    }

    fn resources(
        &self,
        api: &str,
        resource: &str,
        kind: &str,
        stopped: &AtomicBool,
        deadline: Instant,
    ) -> io::Result<ResourcePage> {
        let project = &self.0.namespace;
        let mut next = String::new();
        let mut names = Vec::new();
        for _ in 0..MAX_PAGES {
            let mut query = url::form_urlencoded::Serializer::new(String::new());
            query.append_pair("limit", &PAGE_SIZE.to_string());
            if !next.is_empty() {
                query.append_pair("continue", &next);
            }
            let path = format!("{api}/namespaces/{project}/{resource}?{}", query.finish());
            let page: ResourceList = self.query(&["get", "--raw", &path], stopped, deadline)?;
            validate_page(&page, kind, project)?;
            names.extend(page.items.into_iter().map(|item| item.metadata.name));
            next = page.metadata.next;
            if next.is_empty() {
                break;
            }
        }
        names.sort_unstable();
        names.dedup();
        Ok(ResourcePage {
            names,
            more_available: !next.is_empty(),
        })
    }

    fn query<T: serde::de::DeserializeOwned>(
        &self,
        args: &[&str],
        stopped: &AtomicBool,
        deadline: Instant,
    ) -> io::Result<T> {
        let timeout = COMMAND_TIMEOUT.min(deadline.saturating_duration_since(Instant::now()));
        if timeout.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "Kubernetes inventory did not finish in time.",
            ));
        }
        let config = &self.0;
        let mut command = Command::new(&config.kubectl);
        command
            .env_clear()
            .arg("--kubeconfig")
            .arg(&config.kubeconfig)
            .arg("--context")
            .arg(&config.context)
            .arg("--cache-dir=/dev/null")
            .arg("--request-timeout=3s")
            .args(args);
        let raw = crate::cloud::capture_codex_command(&mut command, None, stopped, timeout)
            .map_err(|error| io::Error::new(error.kind(), "Kubernetes inventory request failed. Check the configured credentials and namespace access."))?;
        serde_json::from_str(&raw).map_err(|_| {
            io::Error::other("Kubernetes returned an invalid or oversized inventory response.")
        })
    }
}

fn validate_page(page: &ResourceList, kind: &str, project: &str) -> io::Result<()> {
    if page.kind != kind
        || page.items.len() > PAGE_SIZE
        || page.metadata.next.len() > 4096
        || page
            .items
            .iter()
            .any(|item| item.metadata.namespace != project || !dns_name(&item.metadata.name))
    {
        return Err(io::Error::other(
            "Kubernetes returned resources outside the configured inventory scope.",
        ));
    }
    Ok(())
}

fn valid_context(value: &str) -> bool {
    !value.trim().is_empty() && value.len() <= 256 && !value.chars().any(char::is_control)
}

fn dns_label(value: &str) -> bool {
    let edge = |value: u8| value.is_ascii_lowercase() || value.is_ascii_digit();
    let bytes = value.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 63
        && edge(bytes[0])
        && edge(bytes[bytes.len() - 1])
        && bytes.iter().all(|&byte| edge(byte) || byte == b'-')
}

fn dns_name(value: &str) -> bool {
    value.len() <= 253 && value.split('.').all(dns_label)
}

fn private_file(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o077 != 0
        || metadata.nlink() != 1
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Cloud inventory files must belong to the owner account and be private.",
        ));
    }
    Ok(file)
}

fn outside_workspace(path: &Path, workspace: &Path) -> io::Result<()> {
    if path.canonicalize()?.starts_with(workspace) {
        return Err(io::Error::other(
            "Keep cloud inventory configuration and credentials outside the inspected workspace.",
        ));
    }
    Ok(())
}

fn private_bytes(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    private_file(path)?
        .take(limit + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(io::Error::other(
            "A cloud inventory file exceeded its size limit.",
        ));
    }
    Ok(bytes)
}
