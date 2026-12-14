use crate::claude_store::new_session_id;
use crate::managed_file_edits;
use crate::projects::write_private;
use crate::workspace_file::open_workspace_directory;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const MAX_CONFIG_BYTES: u64 = 64 * 1024;
const MAX_JOURNAL_BYTES: u64 = 4 * 1024 * 1024;
const MAX_OUTPUT: usize = 16 * 1024;
const MAX_HISTORY: usize = 32;
const MAX_OFFERS: usize = 32;
const MAX_PARALLEL: usize = 2;
const OFFER_TTL: Duration = Duration::from_secs(180);
const POLL: Duration = Duration::from_millis(35);

#[derive(Deserialize, Serialize)]
#[serde(tag = "step", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    List,
    Prepare { profile: String },
    Approve { id: String },
    Read { id: String },
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Response {
    Jobs {
        profiles: Vec<ProfileName>,
        recent: Vec<Summary>,
    },
    Review {
        review: Review,
    },
    Run {
        job: Run,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ProfileName {
    pub id: String,
    pub label: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Review {
    pub id: String,
    pub profile: ProfileName,
    pub workspace: PathBuf,
    pub argv: Vec<String>,
    pub timeout_seconds: u64,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Running,
    Succeeded,
    Failed,
    TimedOut,
    Interrupted,
    Unknown,
}

impl Status {
    pub fn label(self) -> &'static str {
        match self {
            Self::Running => "Running",
            Self::Succeeded => "Succeeded",
            Self::Failed => "Failed",
            Self::TimedOut => "Timed out",
            Self::Interrupted => "Interrupted",
            Self::Unknown => "Outcome unknown",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Summary {
    pub id: String,
    pub label: String,
    pub status: Status,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Run {
    pub review: Review,
    pub status: Status,
    pub exit_code: Option<i32>,
    pub output: String,
    pub truncated: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    key_sha256: String,
    #[serde(default)]
    jobs: BTreeMap<String, Profile>,
    #[serde(default)]
    allow_file_edits: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Profile {
    label: String,
    argv: Vec<String>,
    timeout_seconds: u64,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct History {
    workspace: PathBuf,
    runs: VecDeque<Run>,
}

struct Offer {
    review: Review,
    expires: Instant,
    executable: Identity,
}

struct State {
    offers: BTreeMap<String, Offer>,
    history: History,
}

struct Execution {
    journal: PathBuf,
    state: Mutex<State>,
    stopping: AtomicBool,
}

pub struct Service {
    config: Config,
    workspace: PathBuf,
    directory: File,
    execution: Arc<Execution>,
    workers: Mutex<Vec<JoinHandle<()>>>,
    editor: Option<managed_file_edits::Editor>,
}

impl Service {
    pub fn open(workspace: &Path, socket: &Path, config: &Path) -> io::Result<Self> {
        if !config.is_absolute()
            || config.canonicalize()? != config
            || config.starts_with(workspace)
            || socket.starts_with(workspace)
        {
            return Err(io::Error::other(
                "Put the managed job configuration and control socket outside the workspace.",
            ));
        }
        let config: Config = serde_json::from_slice(&private_bytes(config, MAX_CONFIG_BYTES)?)?;
        if !hex_key(&config.key_sha256)
            || (config.jobs.is_empty() && !config.allow_file_edits)
            || config.jobs.len() > 32
            || config
                .jobs
                .iter()
                .any(|(id, profile)| !valid_profile(id, profile))
        {
            return Err(io::Error::other(
                "The managed job configuration is invalid.",
            ));
        }
        let journal = socket.with_added_extension("managed-runs.json");
        let editor = config
            .allow_file_edits
            .then(|| {
                managed_file_edits::Editor::open(
                    workspace,
                    socket.parent().expect("absolute socket path"),
                )
            })
            .transpose()?;
        let mut history = match private_bytes(&journal, MAX_JOURNAL_BYTES) {
            Ok(bytes) => serde_json::from_slice::<History>(&bytes)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => History {
                workspace: workspace.to_owned(),
                runs: VecDeque::new(),
            },
            Err(error) => return Err(error),
        };
        if history.workspace != workspace
            || history.runs.len() > MAX_HISTORY
            || history
                .runs
                .iter()
                .any(|run| run.review.workspace != workspace)
        {
            return Err(io::Error::other(
                "The managed job history belongs to another workspace or is invalid.",
            ));
        }
        let interrupted = history
            .runs
            .iter_mut()
            .filter(|run| run.status == Status::Running)
            .map(|run| run.status = Status::Unknown)
            .count();
        if interrupted != 0 {
            save(&journal, &history)?;
        }
        Ok(Self {
            config,
            workspace: workspace.to_owned(),
            directory: open_workspace_directory(workspace)?,
            execution: Arc::new(Execution {
                journal,
                state: Mutex::new(State {
                    offers: BTreeMap::new(),
                    history,
                }),
                stopping: AtomicBool::new(false),
            }),
            workers: Mutex::new(Vec::new()),
            editor,
        })
    }

    pub(crate) fn authorize(&self, key: &str) -> io::Result<()> {
        if !hex_key(key) {
            return Err(denied());
        }
        let digest = format!("{:x}", Sha256::digest(key.as_bytes()));
        if digest
            .bytes()
            .zip(self.config.key_sha256.bytes())
            .fold(0, |diff, (a, b)| diff | (a ^ b))
            != 0
        {
            return Err(denied());
        }
        Ok(())
    }

    pub(crate) fn edit(
        &self,
        request: managed_file_edits::Request,
    ) -> io::Result<managed_file_edits::Response> {
        self.editor
            .as_ref()
            .ok_or_else(|| io::Error::other("File edits are disabled on this workspace owner."))?
            .request(request)
    }

    pub fn request(&self, key: &str, request: Request) -> io::Result<Response> {
        self.authorize(key)?;
        let mut state = self.execution.state.lock().map_err(|_| unavailable())?;
        match request {
            Request::List => Ok(Response::Jobs {
                profiles: self
                    .config
                    .jobs
                    .iter()
                    .map(|(id, profile)| ProfileName {
                        id: id.clone(),
                        label: profile.label.clone(),
                    })
                    .collect(),
                recent: state
                    .history
                    .runs
                    .iter()
                    .rev()
                    .map(|run| Summary {
                        id: run.review.id.clone(),
                        label: run.review.profile.label.clone(),
                        status: run.status,
                    })
                    .collect(),
            }),
            Request::Read { id } => state
                .history
                .runs
                .iter()
                .find(|run| run.review.id == id)
                .cloned()
                .map(|job| Response::Run { job })
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::NotFound,
                        "Job unavailable on this workspace owner.",
                    )
                }),
            Request::Prepare { profile } => {
                let definition = self.config.jobs.get(&profile).ok_or_else(|| {
                    io::Error::other("Choose a job configured on this workspace owner.")
                })?;
                let executable = executable(&definition.argv[0])?;
                let now = Instant::now();
                state.offers.retain(|_, item| item.expires > now);
                if state.offers.len() >= MAX_OFFERS {
                    return Err(io::Error::other(
                        "There are too many job reviews waiting for a decision.",
                    ));
                }
                let review = Review {
                    id: new_session_id()?,
                    profile: ProfileName {
                        id: profile,
                        label: definition.label.clone(),
                    },
                    workspace: self.workspace.clone(),
                    argv: definition.argv.clone(),
                    timeout_seconds: definition.timeout_seconds,
                };
                state.offers.insert(
                    review.id.clone(),
                    Offer {
                        review: review.clone(),
                        expires: now + OFFER_TTL,
                        executable,
                    },
                );
                Ok(Response::Review { review })
            }
            Request::Approve { id } => self.start(&mut state, &id),
        }
    }

    fn start(&self, state: &mut State, id: &str) -> io::Result<Response> {
        if let Some(job) = state.history.runs.iter().find(|run| run.review.id == id) {
            return Ok(Response::Run { job: job.clone() });
        }
        let offer = state
            .offers
            .get(id)
            .filter(|offer| offer.expires > Instant::now())
            .ok_or_else(stale)?;
        if self.execution.stopping.load(Ordering::Acquire) {
            return Err(unavailable());
        }
        if state
            .history
            .runs
            .iter()
            .filter(|run| run.status == Status::Running)
            .count()
            >= MAX_PARALLEL
        {
            return Err(io::Error::other(
                "This workspace owner is already running the maximum number of jobs.",
            ));
        }
        let directory = open_workspace_directory(&self.workspace)?;
        let stat = directory.metadata()?;
        let pinned = self.directory.metadata()?;
        if (stat.dev(), stat.ino()) != (pinned.dev(), pinned.ino())
            || executable(&offer.review.argv[0])? != offer.executable
        {
            return Err(stale());
        }
        let mut workers = self.workers.lock().map_err(|_| unavailable())?;
        workers.retain(|worker| !worker.is_finished());
        let job = Run {
            review: offer.review.clone(),
            status: Status::Running,
            exit_code: None,
            output: String::new(),
            truncated: false,
        };
        let expected_executable = offer.executable;
        let discarded = if state.history.runs.len() >= MAX_HISTORY {
            let index = state
                .history
                .runs
                .iter()
                .position(|job| job.status != Status::Running)
                .expect("at most two jobs are running");
            state.history.runs.remove(index).map(|run| (index, run))
        } else {
            None
        };
        // Commit the receipt before scheduling any process. A lost response is a lookup.
        state.history.runs.push_back(job.clone());
        if let Err(error) = save(&self.execution.journal, &state.history) {
            state.history.runs.pop_back();
            if let Some((index, previous)) = discarded {
                state.history.runs.insert(index, previous);
            }
            return Err(error);
        }
        state.offers.remove(id);
        let execution = Arc::clone(&self.execution);
        let reviewed = job.review.clone();
        match thread::Builder::new()
            .name("kraken-managed-job".into())
            .spawn(move || execution.run(reviewed, directory, expected_executable))
        {
            Ok(worker) => workers.push(worker),
            Err(error) => {
                let job = state.history.runs.back_mut().expect("accepted job");
                job.status = Status::Failed;
                job.output = format!("Unable to start the job worker. {error}");
                let result = job.clone();
                save(&self.execution.journal, &state.history)?;
                return Ok(Response::Run { job: result });
            }
        }
        Ok(Response::Run { job })
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        self.execution.stopping.store(true, Ordering::Release);
        if let Ok(workers) = self.workers.get_mut() {
            for worker in workers.drain(..) {
                let _ = worker.join();
            }
        }
    }
}

impl Execution {
    fn run(&self, review: Review, directory: File, expected_executable: Identity) {
        let result = run_process(&review, &directory, expected_executable, &self.stopping);
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        let Some(job) = state
            .history
            .runs
            .iter_mut()
            .find(|run| run.review.id == review.id)
        else {
            return;
        };
        match result {
            Ok(result) => {
                job.status = result.status;
                job.exit_code = result.exit_code;
                job.output = String::from_utf8_lossy(&result.output).into_owned();
                job.truncated = result.truncated;
            }
            Err(error) => {
                job.status = Status::Failed;
                job.output = format!("Unable to run the configured command. {error}");
            }
        }
        if let Err(error) = save(&self.journal, &state.history) {
            eprintln!("Could not persist a managed job result: {error}");
        }
    }
}

struct ProcessResult {
    status: Status,
    exit_code: Option<i32>,
    output: Vec<u8>,
    truncated: bool,
}

fn run_process(
    review: &Review,
    directory: &File,
    expected_executable: Identity,
    stopping: &AtomicBool,
) -> io::Result<ProcessResult> {
    let mut result = ProcessResult {
        status: Status::Interrupted,
        exit_code: None,
        output: Vec::new(),
        truncated: false,
    };
    if stopping.load(Ordering::Acquire) {
        return Ok(result);
    }
    let (mut reader, writer) = UnixStream::pair()?;
    reader.set_nonblocking(true)?;
    let stdout = Stdio::from(OwnedFd::from(writer.try_clone()?));
    let stderr = Stdio::from(OwnedFd::from(writer));
    let mut command = Command::new(&review.argv[0]);
    command
        .args(&review.argv[1..])
        .env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(stderr)
        .process_group(0);
    let fd = directory.as_raw_fd();
    // Start in the admitted directory even if the workspace path was renamed.
    unsafe {
        command.pre_exec(move || {
            libc::umask(0o077);
            if libc::fchdir(fd) == 0 {
                Ok(())
            } else {
                Err(io::Error::last_os_error())
            }
        });
    }
    if executable(&review.argv[0])? != expected_executable {
        return Err(stale());
    }
    let mut child = command.spawn()?;
    drop(command);
    let deadline = Instant::now() + Duration::from_secs(review.timeout_seconds);
    loop {
        if let Err(error) = drain(&mut reader, &mut result) {
            let _ = stop_process(&mut child);
            return Err(error);
        }
        if let Some(exit) = child.try_wait()? {
            // Collect bytes already queued by a child that exited between the drain and poll.
            drain(&mut reader, &mut result)?;
            result.status = if exit.success() {
                Status::Succeeded
            } else {
                Status::Failed
            };
            result.exit_code = exit.code();
            return Ok(result);
        }
        if stopping.load(Ordering::Acquire) || Instant::now() >= deadline {
            result.status = if stopping.load(Ordering::Acquire) {
                Status::Interrupted
            } else {
                Status::TimedOut
            };
            result.exit_code = stop_process(&mut child)?.code();
            drain(&mut reader, &mut result)?;
            return Ok(result);
        }
        thread::sleep(POLL);
    }
}

fn drain(reader: &mut UnixStream, result: &mut ProcessResult) -> io::Result<()> {
    let mut buffer = [0; 8192];
    // Bound work per poll so a noisy child cannot prevent the deadline check.
    for _ in 0..16 {
        match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => {
                let use_count = count.min(MAX_OUTPUT - result.output.len());
                result.output.extend_from_slice(&buffer[..use_count]);
                result.truncated |= use_count < count;
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn stop_process(child: &mut Child) -> io::Result<ExitStatus> {
    unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL) };
    child.wait()
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Identity {
    device: u64,
    inode: u64,
    size: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

fn executable(path: &str) -> io::Result<Identity> {
    let path = Path::new(path);
    if !path.is_absolute() || path.canonicalize()? != path {
        return Err(io::Error::other(
            "The configured job executable must use its canonical absolute path.",
        ));
    }
    let stat = fs::metadata(path)?;
    if !stat.is_file() || stat.mode() & 0o111 == 0 {
        return Err(io::Error::other(
            "The configured job executable is unavailable.",
        ));
    }
    Ok(Identity {
        device: stat.dev(),
        inode: stat.ino(),
        size: stat.len(),
        modified: (stat.mtime(), stat.mtime_nsec()),
        changed: (stat.ctime(), stat.ctime_nsec()),
    })
}

fn valid_profile(id: &str, profile: &Profile) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
        && !profile.label.trim().is_empty()
        && profile.label.len() <= 120
        && !profile.label.chars().any(char::is_control)
        && !profile.argv.is_empty()
        && profile.argv.len() <= 32
        && profile
            .argv
            .iter()
            .all(|arg| arg.len() <= 2048 && !arg.chars().any(char::is_control))
        && profile.argv.iter().map(String::len).sum::<usize>() <= 4096
        && Path::new(&profile.argv[0]).is_absolute()
        && (1..=3600).contains(&profile.timeout_seconds)
}

fn hex_key(key: &str) -> bool {
    key.len() == 64
        && key
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

pub fn read_key(path: &Path) -> io::Result<String> {
    let contents = String::from_utf8(private_bytes(path, 128)?).map_err(io::Error::other)?;
    let key = contents.trim_end_matches(['\r', '\n']);
    if !hex_key(key) {
        return Err(io::Error::other(
            "The job key must contain 64 lowercase hexadecimal characters.",
        ));
    }
    Ok(key.to_owned())
}

fn private_bytes(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let stat = file.metadata()?;
    if !stat.is_file() || stat.uid() != unsafe { libc::geteuid() } || stat.mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Job files must belong to this account and be private.",
        ));
    }
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(io::Error::other(
            "A managed job file exceeds its size limit.",
        ));
    }
    Ok(bytes)
}

fn save(path: &Path, history: &History) -> io::Result<()> {
    let bytes = serde_json::to_vec(history)?;
    if bytes.len() as u64 > MAX_JOURNAL_BYTES {
        return Err(io::Error::other(
            "The managed job history exceeds its size limit.",
        ));
    }
    write_private(path, &bytes)
}

fn denied() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "This job key is not authorized for the workspace owner.",
    )
}
fn unavailable() -> io::Error {
    io::Error::other("Managed jobs are unavailable on this workspace owner.")
}
fn stale() -> io::Error {
    io::Error::other("The job review is stale. Review the command again.")
}
