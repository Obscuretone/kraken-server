use kraken::desktop_bridge::{self, Operation, Reply};
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub(super) struct Owners {
    parent_socket: PathBuf,
    codex: PathBuf,
    claude: Option<PathBuf>,
    children: Mutex<BTreeMap<PathBuf, Child>>,
}

impl Owners {
    pub(super) fn new(parent_socket: PathBuf, codex: PathBuf, claude: Option<PathBuf>) -> Self {
        Self {
            parent_socket,
            codex,
            claude,
            children: Mutex::new(BTreeMap::new()),
        }
    }

    pub(super) fn open(&self, workspace: &Path) -> io::Result<PathBuf> {
        if workspace.canonicalize()? != workspace {
            return Err(io::Error::other("The copied workspace path changed."));
        }
        let socket = desktop_bridge::copied_owner_socket(&self.parent_socket, workspace);
        let mut children = self
            .children
            .lock()
            .map_err(|_| io::Error::other("Copied workspace owners are unavailable."))?;
        if ready(&socket, workspace) {
            return Ok(socket);
        }
        children.retain(|_, child| !matches!(child.try_wait(), Ok(Some(_))));
        if children.contains_key(&socket) {
            return Err(io::Error::other(
                "The copied workspace owner has not become ready.",
            ));
        }
        let mut command = Command::new(std::env::current_exe()?);
        command
            .arg("--workspace")
            .arg(workspace)
            .arg("--control-socket")
            .arg(&socket)
            .stdin(Stdio::null())
            .stdout(Stdio::null());
        if !self.codex.as_os_str().is_empty() {
            command.arg("--codex").arg(&self.codex);
        }
        if let Some(claude) = &self.claude {
            command.arg("--claude").arg(claude);
        }
        let mut child = command.spawn()?;
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if ready(&socket, workspace) {
                if child.try_wait()?.is_none() {
                    children.insert(socket.clone(), child);
                }
                return Ok(socket);
            }
            if child.try_wait()?.is_some() {
                return Err(io::Error::other(
                    "The copied workspace owner exited before it was ready.",
                ));
            }
            if Instant::now() >= deadline {
                stop(&mut child);
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "The copied workspace owner did not become ready.",
                ));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for Owners {
    fn drop(&mut self) {
        if let Ok(children) = self.children.get_mut() {
            for child in children.values_mut() {
                stop(child);
            }
        }
    }
}

fn ready(socket: &Path, workspace: &Path) -> bool {
    matches!(
        desktop_bridge::call(
            socket,
            Operation::OwnerHello {
                workspace: workspace.to_path_buf()
            }
        ),
        Ok(Reply::Hello { .. })
    )
}

fn stop(child: &mut Child) {
    if !matches!(child.try_wait(), Ok(None)) {
        return;
    }
    unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if !matches!(child.try_wait(), Ok(None)) {
            return;
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    let _ = child.kill();
    let _ = child.wait();
}
