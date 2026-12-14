mod copied_workspaces;

use kraken::desktop_bridge::DesktopBridge;
use kraken::engine::{ClaudeSetup, Engine, Event};
use kraken::{cloud_inventory, managed_jobs};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::RecvTimeoutError;

pub(super) struct ManagedConfig {
    pub(super) jobs: Option<PathBuf>,
    pub(super) inventory: Option<PathBuf>,
}

pub(super) fn run(
    codex: PathBuf,
    claude: Option<ClaudeSetup>,
    workspace: PathBuf,
    socket: PathBuf,
    managed: Option<ManagedConfig>,
    owner_link: Option<&Path>,
    stop: &AtomicBool,
) -> io::Result<()> {
    if !socket.is_absolute() {
        return Err(io::Error::other("Use an absolute control socket path."));
    }
    let codex_configured = !codex.as_os_str().is_empty();
    if !codex_configured && claude.is_none() {
        return Err(io::Error::other(
            "Configure at least one provider for the chat owner.",
        ));
    }
    let _lease = DesktopBridge::claim_workspace_owner(&socket)?;
    let jobs = managed.as_ref().and_then(|config| config.jobs.as_deref())
        .map(|config| managed_jobs::Service::open(&workspace, &socket, config))
        .transpose()?
        .map(Arc::new);
    let inventory = managed.as_ref().and_then(|config| config.inventory.as_deref())
        .map(|config| cloud_inventory::Service::open(config, &workspace)).transpose()?.map(Arc::new);
    let copies = managed.is_none().then(|| {
        Arc::new(copied_workspaces::Owners::new(
            socket.clone(),
            codex.clone(),
            claude.as_ref().map(|setup| setup.binary.clone()),
        ))
    });
    let engine = Engine::launch_chat_owner(codex, workspace.clone(), claude, &socket)?;
    let result = serve(&engine, workspace, &socket, stop, copies, jobs, inventory, owner_link);
    engine.stop();
    result
}

fn serve(
    engine: &Engine,
    workspace: PathBuf,
    socket: &Path,
    stop: &AtomicBool,
    copies: Option<Arc<copied_workspaces::Owners>>,
    jobs: Option<Arc<managed_jobs::Service>>,
    inventory: Option<Arc<cloud_inventory::Service>>,
    #[cfg_attr(not(feature = "owner-link"), allow(unused_variables))] owner_link: Option<&Path>,
) -> io::Result<()> {
    let mut bridge = None;
    #[cfg(feature = "owner-link")]
    let mut listener: Option<kraken::owner_link::OwnerListener> = None;
    while !stop.load(Ordering::Relaxed) {
        #[cfg(feature = "owner-link")]
        if let Some(listener) = &mut listener {
            listener.check()?;
        }
        let provider_checked = match engine.events.recv_timeout(super::POLL) {
            Ok(Event::Account { .. } | Event::CodexDown(_)) => true,
            Ok(Event::Failure(message)) => return Err(io::Error::other(message)),
            Err(RecvTimeoutError::Disconnected) => {
                return Err(io::Error::other("The chat engine disconnected."));
            }
            _ => false,
        };
        if provider_checked && bridge.is_none() && !stop.load(Ordering::Relaxed) {
            bridge = Some(if let Some(copies) = &copies {
                let copies = Arc::clone(copies);
                DesktopBridge::bind_for_workspace_with_copies(
                    socket,
                    workspace.clone(),
                    engine.remote_sender(),
                    move |workspace| copies.open(workspace),
                )?
            } else {
                DesktopBridge::bind_for_managed_workspace(
                    socket,
                    workspace.clone(),
                    engine.remote_sender(),
                    jobs.clone(),
                    inventory.clone(),
                )?
            });
            #[cfg(feature = "owner-link")]
            if let Some(config) = owner_link {
                listener = Some(kraken::owner_link::OwnerListener::bind(config, socket, copies.is_some())?);
            }
            println!("Kraken chat owner ready");
        }
    }
    Ok(())
}
