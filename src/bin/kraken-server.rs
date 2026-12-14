mod chat_owner;
mod host_schedules;

use kraken::engine::{ClaudeSetup, Engine, Event, claude_auth_status};
use kraken::providers::{find_claude, find_on_path, is_executable};
use std::env;
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::time::{Duration, Instant};

static STOPPING: AtomicBool = AtomicBool::new(false);
const POLL: Duration = Duration::from_millis(100);

fn main() -> ExitCode {
    if env::args_os().nth(1).is_some_and(|arg| arg == "--build-revision") {
        println!("{}", option_env!("KRAKEN_BUILD_REVISION").unwrap_or("unrecorded"));
        return ExitCode::SUCCESS;
    }
    let result = run();
    kraken::communication_log::flush();
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("kraken-server: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> io::Result<()> {
    if env::args_os().nth(1).is_some_and(|arg| arg == "chat-devices") {
        let mut args = env::args_os().skip(2);
        let workspace = next_path(&mut args, "workspace")?;
        let socket = next_path(&mut args, "socket")?;
        return kraken::chat_control::administer_chats(&workspace, &socket, &env::args().skip(4).collect::<Vec<_>>());
    }
    #[cfg(feature = "owner-link")]
    if env::args_os().nth(1).is_some_and(|arg| arg == "devices") {
        let config = env::args_os().nth(2).ok_or_else(|| io::Error::other("Use devices OWNER_CONFIG list | disown ID"))?;
        return kraken::owner_link::administer_devices(&PathBuf::from(config), &env::args().skip(3).collect::<Vec<_>>());
    }
    let mut device_name = None;
    let mut doctor = false;
    let mut export_configuration = None;
    let mut apply_configuration = false;
    let mut sync_pairing = None;
    let mut pair_code = false;
    let mut pair_with = None;
    let mut address = None;
    let mut local_workspace = None;
    let mut codex = None;
    let mut claude = None;
    let mut workspace = None;
    let mut schedule_state = None;
    let mut host_id = None;
    let mut projects = None;
    let mut provider_access = None;
    let mut control_socket = None;
    let mut owner_link = None;
    let mut managed_workspace = false;
    let mut managed_jobs = None;
    let mut cloud_inventory = None;
    let mut args = env::args_os().skip(1).peekable();
    if args.peek().is_some_and(|argument| argument == "--agent-wakeup-tool") {
        args.next();
        let socket = next_path(&mut args, "--agent-wakeup-tool")?;
        let capability = args
            .next()
            .and_then(|argument| argument.into_string().ok())
            .ok_or_else(|| io::Error::other("Missing wakeup capability."))?;
        if args.next().is_some() {
            return Err(io::Error::other("Unexpected wakeup tool argument."));
        }
        return host_schedules::wakeup_tool::run(&socket, &capability);
    }
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--doctor") => doctor = true,
            Some("--export-shared-config") => export_configuration = Some(next_path(&mut args, "--export-shared-config")?),
            Some("--apply-shared-config") => apply_configuration = true,
            Some("--sync-configuration") => sync_pairing = Some(next_path(&mut args, "--sync-configuration")?),
            Some("--pair-code") => pair_code = true,
            Some("--device-name") => device_name = Some(args.next().and_then(|s| s.into_string().ok())
                .ok_or_else(|| io::Error::other("Provide a device name."))?),
            Some("--pair-with") => pair_with = Some(next_path(&mut args, "--pair-with")?),
            Some("--address") => address = Some(args.next().and_then(|arg| arg.into_string().ok())
                .ok_or_else(|| io::Error::other("--address requires a hostname or IP address."))?),
            Some("--local-workspace") => local_workspace = Some(next_path(&mut args, "--local-workspace")?),
            Some("--codex") => codex = Some(next_path(&mut args, "--codex")?),
            Some("--claude") => claude = Some(next_path(&mut args, "--claude")?),
            Some("--workspace") => workspace = Some(next_path(&mut args, "--workspace")?),
            Some("--schedule-state") => {
                schedule_state = Some(next_path(&mut args, "--schedule-state")?)
            }
            Some("--host-id") => {
                host_id = Some(
                    args.next()
                        .and_then(|arg| arg.into_string().ok())
                        .ok_or_else(|| io::Error::other("--host-id requires a host ID."))?,
                );
            }
            Some("--projects") => projects = Some(next_path(&mut args, "--projects")?),
            Some("--schedule-provider-access") => {
                provider_access = Some(next_path(&mut args, "--schedule-provider-access")?)
            }
            Some("--control-socket") => {
                control_socket = Some(next_path(&mut args, "--control-socket")?)
            }
            Some("--owner-link") => owner_link = Some(next_path(&mut args, "--owner-link")?),
            Some("--managed-workspace") => managed_workspace = true,
            Some("--managed-jobs") => managed_jobs = Some(next_path(&mut args, "--managed-jobs")?),
            Some("--cloud-inventory") => cloud_inventory = Some(next_path(&mut args, "--cloud-inventory")?),
            Some("--help" | "-h") => {
                println!(concat!(
                    "Shared configuration: kraken-server --export-shared-config PRIVATE_FILE [--workspace SOURCE]\n",
                    "Shared configuration: kraken-server --apply-shared-config --workspace DESTINATION < PRIVATE_FILE\n",
                    "Paired sync: kraken-server --sync-configuration PAIRING --workspace REMOTE [--local-workspace LOCAL]\n",
                    "Create a code: kraken-server --pair-code --owner-link PRIVATE_TLS_CONFIG --workspace DIR [--address HOST] [--device-name NAME]\n",
                    "Lost device: kraken-server devices PRIVATE_TLS_CONFIG list | disown DEVICE_ID\n",
                    "Chat assignment: kraken-server chat-devices WORKSPACE SOCKET list | disown THREAD REVISION\n",
                    "Pair from a terminal: kraken-server --pair-with PRIVATE_LINK_DIRECTORY < CODE\n",
                    "Usage: kraken-server [--doctor] [--workspace DIR] [--codex ABSOLUTE_PATH] [--claude ABSOLUTE_PATH]\n",
                    "Chat owner: kraken-server --workspace DIR --control-socket PATH ",
                    "[--owner-link PRIVATE_TLS_CONFIG] [--managed-workspace [--managed-jobs PRIVATE_CONFIG] [--cloud-inventory PRIVATE_CONFIG]] ",
                    "[--codex ABSOLUTE_PATH] [--claude ABSOLUTE_PATH]\n",
                    "Schedule host: kraken-server --workspace DIR --schedule-state FILE --host-id ID ",
                    "[--projects FILE] [--schedule-provider-access FILE] ",
                    "[--control-socket PATH] [--codex ABSOLUTE_PATH] [--claude ABSOLUTE_PATH]",
                ));
                return Ok(());
            }
            _ => return Err(io::Error::other("Unknown argument. Run with --help.")),
        }
    }

    if device_name.is_some() && !pair_code {
        return Err(io::Error::other("--device-name needs --pair-code."));
    }
    if pair_code || pair_with.is_some() {
        if control_socket.is_some() || schedule_state.is_some() || doctor || sync_pairing.is_some()
            || export_configuration.is_some() || apply_configuration || local_workspace.is_some()
        {
            return Err(io::Error::other("Run pairing as a separate command."));
        }
        if let Some(directory) = pair_with {
            if pair_code || address.is_some() || owner_link.is_some() || workspace.is_some() {
                return Err(io::Error::other("--pair-with reads the code and its workspace from standard input."));
            }
            return pair_from_stdin(&directory);
        }
        let config = owner_link.ok_or_else(|| io::Error::other("--pair-code requires the running owner's --owner-link config."))?;
        let workspace = workspace.ok_or_else(|| io::Error::other("--pair-code requires the running owner's --workspace path."))?;
        return print_pairing_code(&config, &workspace, address.as_deref(), device_name.as_deref());
    }
    if address.is_some() {
        return Err(io::Error::other("--address requires --pair-code."));
    }

    if let Some(pairing) = sync_pairing {
        if export_configuration.is_some() || apply_configuration || control_socket.is_some() || schedule_state.is_some() || doctor {
            return Err(io::Error::other("Run paired configuration sync as a separate command."));
        }
        let workspace = workspace.ok_or_else(|| io::Error::other("--sync-configuration requires --workspace"))?;
        return sync_to_installation(&pairing, &workspace, local_workspace.as_deref());
    }
    if local_workspace.is_some() {
        return Err(io::Error::other("--local-workspace requires --sync-configuration"));
    }
    if export_configuration.is_some() || apply_configuration {
        if control_socket.is_some() || schedule_state.is_some() || doctor || export_configuration.is_some() && apply_configuration {
            return Err(io::Error::other("Run shared configuration export or import as a separate command."));
        }
        if let Some(path) = export_configuration {
            let folder = workspace.as_deref().map(std::fs::canonicalize).transpose()?;
            let mut data = Vec::new();
            kraken::profile_sync::export(folder.as_deref(), &mut data)?;
            let mut file = std::fs::OpenOptions::new().create_new(true).write(true).mode(0o600).open(path)?;
            use std::io::Write;
            file.write_all(&data)?;
            return file.sync_all();
        }
        let folder = workspace.ok_or_else(|| io::Error::other("--apply-shared-config requires --workspace"))?;
        let report = kraken::profile_sync::install(io::stdin().lock(), &folder)?;
        serde_json::to_writer_pretty(io::stdout().lock(), &report)?;
        println!();
        return Ok(());
    }
    let chat_owner = control_socket.is_some() && schedule_state.is_none();
    if owner_link.is_some() && (!chat_owner || !cfg!(feature = "owner-link")) {
        return Err(io::Error::other("--owner-link requires a chat owner built with the owner-link feature."));
    }
    if managed_jobs.is_some() && !managed_workspace {
        return Err(io::Error::other("--managed-jobs requires --managed-workspace."));
    }
    if cloud_inventory.is_some() && !managed_workspace {
        return Err(io::Error::other("--cloud-inventory requires --managed-workspace."));
    }
    if managed_workspace && !chat_owner {
        return Err(io::Error::other("--managed-workspace requires a chat owner control socket."));
    }
    let codex = match codex.or_else(|| find_on_path("codex")) {
        Some(path) if is_executable(&path) || provider_access.is_some() && path.is_absolute() => {
            path
        }
        None if provider_access.is_some() || chat_owner => PathBuf::new(),
        _ => {
            return Err(io::Error::other(
                "Codex CLI not found. Use --codex with an absolute executable path.",
            ));
        }
    };
    let claude = match claude {
        Some(path) if is_executable(&path) || provider_access.is_some() && path.is_absolute() => {
            Some(path)
        }
        Some(_) => {
            return Err(io::Error::other(
                "--claude requires an absolute executable path.",
            ));
        }
        None => find_claude(),
    };
    if schedule_state.is_some() && (doctor || workspace.is_none() || host_id.is_none())
        || schedule_state.is_none()
            && (host_id.is_some() || projects.is_some() || provider_access.is_some())
    {
        return Err(io::Error::other(
            "A schedule host requires --schedule-state, --host-id and --workspace. Run --doctor separately.",
        ));
    }
    if chat_owner && (doctor || workspace.is_none()) {
        return Err(io::Error::other(
            "A chat owner requires --workspace with --control-socket. Run --doctor separately.",
        ));
    }
    let workspace = match workspace {
        Some(folder) => folder,
        None => env::current_dir()?,
    }
    .canonicalize()?;
    if !workspace.is_dir() || workspace.to_str().is_none() {
        return Err(io::Error::other(
            "Workspace must be a folder with a valid UTF-8 path.",
        ));
    }

    install_signal_handlers()?;
    let setup = claude.map(|binary| ClaudeSetup {
        binary,
        config_dir: None,
    });
    if let Some(file) = schedule_state {
        let runner = host_schedules::HostSchedules::open(
            file.clone(),
            host_id.expect("validated schedule host"),
            workspace.clone(),
            projects,
            provider_access,
            control_socket,
        )?;
        let engine = Engine::launch_schedule_host(codex, workspace, setup, &file)?;
        let result = runner.run(&engine, &STOPPING);
        engine.stop();
        return result;
    }

    if let Some(socket) = control_socket {
        let managed = managed_workspace.then_some(chat_owner::ManagedConfig { jobs: managed_jobs, inventory: cloud_inventory });
        return chat_owner::run(codex, setup, workspace, socket, managed, owner_link.as_deref(), &STOPPING);
    }

    let setup = setup.ok_or_else(|| {
        io::Error::other("Claude Code not found. Use --claude with an absolute executable path.")
    })?;
    let claude_status = match claude_auth_status(&setup) {
        Ok((true, method)) => {
            println!("Claude Code signed in ({method})");
            Ok(())
        }
        Ok((false, _)) => Err(io::Error::other("Claude Code is signed out.")),
        Err(error) => Err(io::Error::other(format!(
            "Claude Code auth status failed: {error}"
        ))),
    };
    if STOPPING.load(Ordering::Relaxed) {
        return Ok(());
    }

    // Claude Code starts a stream-json subprocess per chat through this same
    // engine. Startup checks its auth state without opening a chat.
    let engine = Engine::launch_with_claude(codex, workspace, Some(setup))?;
    let codex_status = wait_for_codex(&engine);
    let result = match (codex_status, claude_status) {
        (Err(codex), Err(claude)) => Err(io::Error::other(format!("{codex} {claude}"))),
        (codex, claude) => codex.and(claude),
    };
    let result = if result.is_ok() && !doctor && !STOPPING.load(Ordering::Relaxed) {
        println!("Kraken engine ready");
        run_engine(&engine)
    } else {
        result
    };
    engine.stop();
    result
}

#[cfg(feature = "owner-link")]
fn print_pairing_code(config: &std::path::Path, workspace: &std::path::Path, address: Option<&str>, name: Option<&str>) -> io::Result<()> {
    println!("{}", kraken::owner_link::create_named_code(config, workspace, address, name)?);
    Ok(())
}

#[cfg(feature = "owner-link")]
fn pair_from_stdin(directory: &std::path::Path) -> io::Result<()> {
    use std::io::{BufRead, BufReader, Read};
    use kraken::owner_link::{CODE_LIMIT, PairingCode};
    if io::IsTerminal::is_terminal(&io::stdin()) {
        eprintln!("Paste the Kraken pairing code and press Return.");
    }
    let mut code = String::new();
    BufReader::new(io::stdin().lock().take((CODE_LIMIT + 3) as u64)).read_line(&mut code)?;
    let project = PairingCode::parse(&code)?.redeem(&std::path::absolute(directory)?)?;
    serde_json::to_writer_pretty(io::stdout().lock(), &project)?;
    println!();
    Ok(())
}

#[cfg(not(feature = "owner-link"))]
fn print_pairing_code(_: &std::path::Path, _: &std::path::Path, _: Option<&str>, _: Option<&str>) -> io::Result<()> {
    Err(io::Error::other("This build does not include the paired owner connection"))
}

#[cfg(not(feature = "owner-link"))]
fn pair_from_stdin(_: &std::path::Path) -> io::Result<()> {
    Err(io::Error::other("This build does not include the paired owner connection"))
}

#[cfg(feature = "owner-link")]
fn sync_to_installation(pairing: &std::path::Path, workspace: &std::path::Path, local: Option<&std::path::Path>) -> io::Result<()> {
    let link = kraken::owner_link::Link::connect(&pairing.canonicalize()?, None)?;
    let local = local.map(std::fs::canonicalize).transpose()?;
    let report = kraken::profile_sync::exchange(link.socket(), workspace, local.as_deref())?;
    serde_json::to_writer_pretty(io::stdout().lock(), &report)?;
    println!();
    Ok(())
}

#[cfg(not(feature = "owner-link"))]
fn sync_to_installation(_: &std::path::Path, _: &std::path::Path, _: Option<&std::path::Path>) -> io::Result<()> {
    Err(io::Error::other("This build does not include the paired owner connection"))
}

fn next_path(args: &mut impl Iterator<Item = std::ffi::OsString>, flag: &str) -> io::Result<PathBuf> {
    args.next()
        .map(PathBuf::from)
        .ok_or_else(|| io::Error::other(format!("{flag} requires a path.")))
}

fn wait_for_codex(engine: &Engine) -> io::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(17);
    while !STOPPING.load(Ordering::Relaxed) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::other("Codex App Server handshake timed out."));
        }
        match engine.events.recv_timeout(remaining.min(POLL)) {
            Ok(Event::Account {
                mode: "Signed out", ..
            }) => {
                return Err(io::Error::other("Codex App Server is signed out."));
            }
            Ok(Event::Account { mode, pid }) => {
                println!("Codex App Server ready ({mode}, PID {pid})");
                return Ok(());
            }
            event => check_backend(event)?,
        }
    }
    Ok(())
}

fn run_engine(engine: &Engine) -> io::Result<()> {
    while !STOPPING.load(Ordering::Relaxed) {
        check_backend(engine.events.recv_timeout(POLL))?;
    }
    Ok(())
}

fn check_backend(event: Result<Event, RecvTimeoutError>) -> io::Result<()> {
    match event {
        Ok(Event::CodexDown(message) | Event::Failure(message)) => {
            Err(io::Error::other(format!("Codex App Server: {message}")))
        }
        Err(RecvTimeoutError::Disconnected) => Err(io::Error::other("Kraken engine disconnected.")),
        _ => Ok(()),
    }
}

extern "C" fn stop(_: libc::c_int) {
    STOPPING.store(true, Ordering::Relaxed);
}

fn install_signal_handlers() -> io::Result<()> {
    // The handler only updates a lock-free atomic. Shutdown runs on the main thread.
    for signal in [libc::SIGINT, libc::SIGTERM] {
        if unsafe { libc::signal(signal, stop as *const () as libc::sighandler_t) } == libc::SIG_ERR
        {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}
