//! Read-only attribution for an App Server thread writer lock.
use std::path::Path;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CodexWriter {
    #[default]
    Unknown,
    Kraken,
    ChatGpt,
    CodexDesktop,
    CodexCli,
    Released,
}

impl CodexWriter {
    pub fn notice(self) -> &'static str {
        match self {
            Self::Unknown => super::CODEX_WRITER_CONFLICT,
            Self::Kraken => "Read-only while another Kraken instance has this chat open.",
            Self::ChatGpt => "Read-only while ChatGPT has this chat open.",
            Self::CodexDesktop => "Read-only while Codex desktop has this chat open.",
            Self::CodexCli => "Read-only while a Codex CLI process has this chat open.",
            Self::Released => "Write access was handed off. Retry write access to reopen this chat.",
        }
    }
}

#[cfg_attr(not(target_os = "macos"), allow(unused_variables))]
pub(super) fn identify(profile: &Path, thread: &str) -> Option<CodexWriter> {
    #[cfg(target_os = "macos")]
    return mac::identify(profile, thread).map(|(writer, _)| writer);
    #[cfg(not(target_os = "macos"))]
    None
}

#[cfg(target_os = "macos")]
pub(super) fn kraken_holder(profile: &Path, thread: &str) -> Option<(u32, u32)> {
    match mac::identify(profile, thread)? {
        (CodexWriter::Kraken, peer) => peer,
        _ => None,
    }
}

#[cfg(target_os = "macos")]
mod mac {
    use super::*;
    use std::ffi::OsStr;
    use std::fs;
    use std::mem::{MaybeUninit, size_of};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    use std::path::PathBuf;
    use std::process::{Command, Stdio};
    use std::thread;
    use std::time::{Duration, Instant};

    pub(super) fn identify(profile: &Path, thread: &str) -> Option<(CodexWriter, Option<(u32, u32)>)> {
        if !crate::claude_store::is_uuid(thread) {
            return None;
        }
        let dir = profile.join("thread-writer-locks");
        let lock = dir.join(format!("{thread}.lock"));
        let uid = unsafe { libc::geteuid() };
        let metadata = fs::symlink_metadata(&lock).ok()?;
        if !fs::symlink_metadata(dir).ok()?.is_dir() || !metadata.is_file() || metadata.uid() != uid {
            return None;
        }
        let pid = lock_pid(&lock)?;
        let (writer, parent) = process(pid, uid)?;
        if let Some(app) = desktop_bundle(&writer) {
            return Some((app, None));
        }
        if !codex_binary(&writer) {
            return None;
        }
        let mut ancestor = parent;
        for _ in 0..3 {
            let Some((path, parent)) = process(ancestor, uid) else { break };
            if let Some(app) = desktop_bundle(&path) {
                return Some((app, (app == CodexWriter::Kraken).then_some((ancestor as u32, pid as u32))));
            }
            match path.file_name().and_then(OsStr::to_str) {
                Some("kraken" | "kraken-server") => {
                    return Some((CodexWriter::Kraken, Some((ancestor as u32, pid as u32))));
                }
                Some("node") => ancestor = parent,
                _ => break,
            }
        }
        Some((CodexWriter::CodexCli, None))
    }

    fn desktop_bundle(path: &Path) -> Option<CodexWriter> {
        path.ancestors()
            .filter(|entry| entry.extension() == Some(OsStr::new("app")))
            .filter_map(|entry| entry.file_stem()?.to_str())
            .find_map(|name| match name {
                "ChatGPT" => Some(CodexWriter::ChatGpt),
                "Codex" => Some(CodexWriter::CodexDesktop),
                "Kraken" | "Kraken Alpha" => Some(CodexWriter::Kraken),
                name if name.starts_with("Kraken-") => Some(CodexWriter::Kraken),
                _ => None,
            })
    }

    fn codex_binary(path: &Path) -> bool {
        matches!(path.file_name().and_then(OsStr::to_str),
            Some("codex" | "codex-aarch64-apple-darwin" | "codex-x86_64-apple-darwin"))
    }

    fn lock_pid(lock: &Path) -> Option<libc::pid_t> {
        let mut child = Command::new("/usr/sbin/lsof")
            .arg("-t").arg(lock)
            .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null())
            .spawn().ok()?;
        let started = Instant::now();
        loop {
            match child.try_wait() {
                Ok(Some(status)) if status.success() => break,
                Ok(Some(_)) => return None,
                Ok(None) if started.elapsed() < Duration::from_secs(2) => {
                    thread::sleep(Duration::from_millis(10));
                }
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
            }
        }
        let output = child.wait_with_output().ok()?;
        let pid: libc::pid_t = std::str::from_utf8(&output.stdout).ok()?.trim().parse().ok()?;
        (pid > 1).then_some(pid)
    }

    fn process(pid: libc::pid_t, uid: libc::uid_t) -> Option<(PathBuf, libc::pid_t)> {
        if pid <= 1 {
            return None;
        }
        let info = || {
            let mut data = MaybeUninit::<libc::proc_bsdinfo>::uninit();
            let size = size_of::<libc::proc_bsdinfo>() as libc::c_int;
            let length = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, data.as_mut_ptr().cast(), size) };
            (length == size).then(|| unsafe { data.assume_init() })
        };
        let before = info()?;
        if before.pbi_uid != uid {
            return None;
        }
        let mut path = [0; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
        let length = unsafe { libc::proc_pidpath(pid, path.as_mut_ptr().cast(), path.len() as u32) };
        let after = info()?;
        if length <= 0 || before.pbi_start_tvsec != after.pbi_start_tvsec
            || before.pbi_start_tvusec != after.pbi_start_tvusec || before.pbi_ppid != after.pbi_ppid
            || after.pbi_uid != uid
        {
            return None;
        }
        let end = path.iter().position(|byte| *byte == 0)?;
        let path = PathBuf::from(OsStr::from_bytes(&path[..end]));
        path.is_absolute().then_some((path, before.pbi_ppid as libc::pid_t))
    }
}
