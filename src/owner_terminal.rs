//! A private owner connection carries exactly one PTY. Dropping it closes the PTY.
use crate::engine::{SHELL_WRITE_LIMIT, kill_group};
use crate::workspace_file::open_workspace_directory;
use std::ffi::{CStr, OsStr, OsString};
use std::fs::{File, OpenOptions};
use std::io::{self, BufReader, Read, Write};
use std::net::Shutdown;
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

const INPUT: u8 = 1;
const RESIZE: u8 = 2;
const PING: u8 = 3;
const OUTPUT: u8 = 4;
const CLOSED: u8 = 5;
const CHUNK: usize = 8192;
const POLL: Duration = Duration::from_millis(50);
const HEARTBEAT: Duration = Duration::from_secs(2);
const PEER_TIMEOUT: Duration = Duration::from_secs(8);

fn packet(stream: &mut impl Write, kind: u8, bytes: &[u8]) -> io::Result<()> {
    let [high, low] = (bytes.len() as u16).to_be_bytes();
    stream.write_all(&[kind, high, low])?;
    stream.write_all(bytes)
}

fn read_packet(stream: &mut impl Read) -> io::Result<(u8, Vec<u8>)> {
    let mut header = [0; 3];
    stream.read_exact(&mut header)?;
    let length = u16::from_be_bytes([header[1], header[2]]) as usize;
    if length > CHUNK {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Terminal frame is too large.",
        ));
    }
    let mut bytes = vec![0; length];
    stream.read_exact(&mut bytes)?;
    Ok((header[0], bytes))
}

pub(crate) fn valid_grid(rows: u16, cols: u16) -> bool {
    (5..=120).contains(&rows) && (16..=240).contains(&cols)
}

pub(crate) fn view(
    mut stream: BufReader<UnixStream>,
    input: Receiver<String>,
    size: &Mutex<Option<(u16, u16)>>,
    mut output: impl FnMut(Vec<u8>) -> io::Result<()>,
) -> io::Result<String> {
    stream.get_ref().set_read_timeout(None)?;
    let mut writer = stream.get_ref().try_clone()?;
    let ended = AtomicBool::new(false);
    thread::scope(|scope| {
        let done = &ended;
        scope.spawn(move || {
            let mut heartbeat = Instant::now() + HEARTBEAT;
            while !done.load(Ordering::Acquire) {
                let resize = size.lock().expect("terminal size lock").take();
                let result = if let Some((rows, cols)) = resize {
                    let [a, b] = rows.to_be_bytes();
                    let [c, d] = cols.to_be_bytes();
                    packet(&mut writer, RESIZE, &[a, b, c, d])
                } else {
                    match input.recv_timeout(POLL) {
                        Ok(text) => packet(&mut writer, INPUT, text.as_bytes()),
                        Err(RecvTimeoutError::Disconnected) => break,
                        Err(RecvTimeoutError::Timeout) if Instant::now() >= heartbeat => {
                            packet(&mut writer, PING, &[])
                        }
                        Err(RecvTimeoutError::Timeout) => continue,
                    }
                };
                if result.is_err() {
                    break;
                }
                heartbeat = Instant::now() + HEARTBEAT;
            }
            let _ = writer.shutdown(Shutdown::Both);
        });
        let outcome = (|| loop {
            let (kind, bytes) = read_packet(&mut stream)?;
            match kind {
                OUTPUT => output(bytes)?,
                CLOSED => return Ok(String::from_utf8_lossy(&bytes).into_owned()),
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "Invalid terminal output.",
                    ));
                }
            }
        })();
        ended.store(true, Ordering::Release);
        let _ = stream.get_ref().shutdown(Shutdown::Both);
        outcome
    })
}

pub(crate) struct Terminal {
    master: File,
    child: Child,
}

impl Terminal {
    pub(crate) fn open(workspace: &Path, rows: u16, cols: u16) -> io::Result<Self> {
        let directory = open_workspace_directory(workspace)?;
        let fd = unsafe {
            libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC | libc::O_NONBLOCK)
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let master = unsafe { File::from_raw_fd(fd) };
        if unsafe { libc::grantpt(fd) } < 0 || unsafe { libc::unlockpt(fd) } < 0 {
            return Err(io::Error::last_os_error());
        }
        let slave = open_slave(fd)?;
        resize(&slave, rows, cols)?;
        let shell = std::env::var_os("SHELL")
            .filter(|shell| Path::new(shell).is_absolute())
            .unwrap_or_else(|| OsString::from("/bin/sh"));
        let mut command = Command::new(shell);
        crate::providers::remove_terminal_credentials(&mut command);
        command
            .arg("-i")
            .env("TERM", "xterm-256color")
            .stdin(Stdio::from(slave.try_clone()?))
            .stdout(Stdio::from(slave.try_clone()?))
            .stderr(Stdio::from(slave));
        let cwd = directory.as_raw_fd();
        // Give this shell its own session and controlling terminal, with a pinned working directory.
        unsafe {
            command.pre_exec(move || {
                if libc::fchdir(cwd) < 0
                    || libc::setsid() < 0
                    || libc::ioctl(libc::STDIN_FILENO, libc::TIOCSCTTY as _, 0) < 0
                {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = command.spawn()?;
        Ok(Self { master, child })
    }

    pub(crate) fn serve(mut self, mut socket: UnixStream, stopped: &AtomicBool) -> io::Result<()> {
        socket.set_read_timeout(Some(PEER_TIMEOUT))?;
        let mut reader = socket.try_clone()?;
        let mut input = self.master.try_clone()?;
        let ended = AtomicBool::new(false);
        thread::scope(|scope| {
            scope.spawn(|| {
                let _ = read_controls(&mut reader, &mut input, &ended);
                ended.store(true, Ordering::Release);
            });
            let outcome = self.read_output(&mut socket, &ended, stopped);
            ended.store(true, Ordering::Release);
            let _ = socket.shutdown(Shutdown::Both);
            outcome
        })
    }

    fn read_output(
        &mut self,
        socket: &mut UnixStream,
        ended: &AtomicBool,
        stopped: &AtomicBool,
    ) -> io::Result<()> {
        let mut buffer = [0; CHUNK];
        while !ended.load(Ordering::Acquire) && !stopped.load(Ordering::Acquire) {
            let eof = match self.master.read(&mut buffer) {
                Ok(0) => true,
                Ok(count) => {
                    packet(socket, OUTPUT, &buffer[..count])?;
                    continue;
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => false,
                // Unix PTY masters can report EIO when the last slave is closed.
                Err(error) if error.raw_os_error() == Some(libc::EIO) => true,
                Err(error) => return Err(error),
            };
            if let Some(status) = self.child.try_wait()? {
                return packet(
                    socket,
                    CLOSED,
                    format!("Remote shell exited with {status}.").as_bytes(),
                );
            }
            if eof {
                return packet(socket, CLOSED, b"Remote terminal closed.");
            }
            wait_fd(self.master.as_raw_fd(), libc::POLLIN)?;
        }
        Ok(())
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let session = self.child.id() as libc::pid_t;
        let foreground = unsafe { libc::tcgetpgrp(self.master.as_raw_fd()) };
        if foreground > 0 && foreground != session && unsafe { libc::getsid(foreground) } == session
        {
            unsafe { libc::kill(-foreground, libc::SIGHUP) };
        }
        if matches!(self.child.try_wait(), Ok(None)) {
            unsafe { libc::kill(-session, libc::SIGHUP) };
            let deadline = Instant::now() + Duration::from_millis(300);
            while Instant::now() < deadline {
                if !matches!(self.child.try_wait(), Ok(None)) {
                    break;
                }
                thread::sleep(POLL);
            }
            if matches!(self.child.try_wait(), Ok(None)) {
                kill_group(self.child.id());
                let _ = self.child.wait();
            }
        }
        if foreground > 0 && foreground != session && unsafe { libc::getsid(foreground) } == session
        {
            kill_group(foreground as u32);
        }
    }
}

fn open_slave(master: RawFd) -> io::Result<File> {
    let mut name = [0 as libc::c_char; 128];
    #[cfg(target_os = "macos")]
    if unsafe { libc::ioctl(master, libc::TIOCPTYGNAME as _, name.as_mut_ptr()) } < 0 {
        return Err(io::Error::last_os_error());
    }
    #[cfg(target_os = "linux")]
    {
        let error = unsafe { libc::ptsname_r(master, name.as_mut_ptr(), name.len()) };
        if error != 0 {
            return Err(io::Error::from_raw_os_error(error));
        }
    }
    let path = unsafe { CStr::from_ptr(name.as_ptr()) };
    OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY)
        .open(OsStr::from_bytes(path.to_bytes()))
}

fn resize(pty: &File, rows: u16, cols: u16) -> io::Result<()> {
    let size = libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    if unsafe { libc::ioctl(pty.as_raw_fd(), libc::TIOCSWINSZ, &size) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn read_controls(socket: &mut UnixStream, pty: &mut File, ended: &AtomicBool) -> io::Result<()> {
    while !ended.load(Ordering::Acquire) {
        let (kind, bytes) = read_packet(socket)?;
        match (kind, bytes.as_slice()) {
            (INPUT, text) if !text.is_empty() && text.len() <= SHELL_WRITE_LIMIT => {
                write_input(pty, text, ended)?
            }
            (RESIZE, [a, b, c, d]) => {
                let rows = u16::from_be_bytes([*a, *b]);
                let cols = u16::from_be_bytes([*c, *d]);
                if !valid_grid(rows, cols) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "Invalid terminal size.",
                    ));
                }
                resize(pty, rows, cols)?;
            }
            (PING, []) => {}
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Invalid terminal control.",
                ));
            }
        }
    }
    Ok(())
}

fn write_input(pty: &mut File, mut data: &[u8], ended: &AtomicBool) -> io::Result<()> {
    let deadline = Instant::now() + HEARTBEAT;
    while !data.is_empty() && !ended.load(Ordering::Acquire) {
        match pty.write(data) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(count) => data = &data[count..],
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error)
                if error.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline =>
            {
                wait_fd(pty.as_raw_fd(), libc::POLLOUT)?
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn wait_fd(fd: RawFd, events: libc::c_short) -> io::Result<()> {
    let mut poll = libc::pollfd {
        fd,
        events,
        revents: 0,
    };
    if unsafe { libc::poll(&mut poll, 1, POLL.as_millis() as libc::c_int) } < 0 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
    Ok(())
}
