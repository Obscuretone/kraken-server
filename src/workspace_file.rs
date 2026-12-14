use serde::{Deserialize, Serialize};
use std::ffi::{CString, OsStr};
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};

const PREVIEW_LIMIT: usize = 80 * 1024;
pub(crate) const IMAGE_PREVIEW_LIMIT: u64 = 10 * 1024 * 1024;

pub fn is_image_path(path: &Path) -> bool {
    path.extension()
        .and_then(OsStr::to_str)
        .is_some_and(is_image_extension)
}

pub(crate) fn is_image_extension(extension: &str) -> bool {
    matches!(extension.to_ascii_lowercase().as_str(), "png" | "jpg" | "jpeg" | "gif" | "webp")
}

pub fn image_extension(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("png")
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        Some("jpg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("gif")
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        Some("webp")
    } else {
        None
    }
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct FileReference {
    pub path: PathBuf,
    pub line: Option<usize>,
}

impl FileReference {
    pub fn parse(target: &str) -> Option<Self> {
        if target.is_empty() || target.len() > 4096 || target.starts_with("//") {
            return None;
        }
        let (path, line) = if let Some((path, anchor)) = target.rsplit_once('#') {
            (path, Some(line_number(anchor.strip_prefix('L')?)?))
        } else if let Some((path, suffix)) = target.rsplit_once(':') {
            let number = line_number(suffix)?;
            let (path, line) = match path.rsplit_once(':') {
                Some((path, line)) => (path, line_number(line)?),
                None => (path, number),
            };
            if !path.contains(['/', '.']) {
                return None;
            }
            (path, Some(line))
        } else {
            (target, None)
        };
        if path.contains([':', '#', '?', '\\']) {
            return None;
        }
        let path = decode_path(path)?;
        if path.starts_with("//") || path.contains('\\') || path.chars().any(char::is_control) {
            return None;
        }
        let path = PathBuf::from(path);
        if path.file_name().is_none() || path.components().any(|part| part == Component::ParentDir)
        {
            return None;
        }
        Some(Self { path, line })
    }
}

fn line_number(value: &str) -> Option<usize> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    value.parse().ok().filter(|number| *number != 0)
}

fn decode_path(path: &str) -> Option<String> {
    let mut decoded = Vec::with_capacity(path.len());
    let mut bytes = path.bytes();
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let high = char::from(bytes.next()?).to_digit(16)?;
            let low = char::from(bytes.next()?).to_digit(16)?;
            decoded.push((high * 16 + low) as u8);
        } else {
            decoded.push(byte);
        }
    }
    String::from_utf8(decoded).ok()
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WorkspacePreview {
    pub path: PathBuf,
    pub text: String,
    pub truncated: bool,
    pub line: Option<usize>,
}

impl WorkspacePreview {
    pub fn line_range(&self) -> Option<(usize, usize)> {
        let mut lines = self.text.split('\n');
        let line = self.line?;
        let mut offset = 0;
        for _ in 1..line {
            offset += lines.next()?.encode_utf16().count() + 1;
        }
        let line = lines.next()?;
        if self.truncated && lines.next().is_none() {
            return None;
        }
        Some((offset, line.trim_end_matches('\r').encode_utf16().count()))
    }
}

pub fn read_preview(workspace: &Path, reference: FileReference) -> io::Result<WorkspacePreview> {
    read_owner_preview(&workspace.canonicalize()?, reference)
}

pub(crate) fn read_owner_preview(workspace: &Path, reference: FileReference) -> io::Result<WorkspacePreview> {
    // The owner pinned its canonical workspace at startup. Do not follow a replacement root symlink.
    let (file, path) = open_workspace_file_at(workspace, &reference.path)?;
    let mut content = Vec::new();
    file.take(PREVIEW_LIMIT as u64 + 1)
        .read_to_end(&mut content)?;
    let truncated = content.len() > PREVIEW_LIMIT;
    content.truncate(PREVIEW_LIMIT);
    if content.contains(&0) {
        return Err(io::Error::other("This preview supports UTF-8 text files."));
    }
    let text = match String::from_utf8(content) {
        Ok(text) => text,
        Err(error) if truncated && error.utf8_error().error_len().is_none() => {
            let end = error.utf8_error().valid_up_to();
            let mut bytes = error.into_bytes();
            bytes.truncate(end);
            String::from_utf8(bytes).expect("UTF-8 prefix was already validated")
        }
        Err(_) => return Err(io::Error::other("This preview supports UTF-8 text files.")),
    };
    Ok(WorkspacePreview {
        path,
        text,
        truncated,
        line: reference.line,
    })
}

pub fn read_image(workspace: Option<&Path>, path: &Path) -> io::Result<Vec<u8>> {
    if !is_image_path(path) {
        return Err(io::Error::other("Unsupported image format."));
    }
    let file = match workspace {
        Some(workspace) => open_workspace_file(workspace, path)?.0,
        None if path.is_absolute() => File::options()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)?,
        None => return Err(io::Error::other("An attachment requires an absolute path.")),
    };
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() > IMAGE_PREVIEW_LIMIT {
        return Err(io::Error::other("Image exceeds the preview limits."));
    }
    let mut bytes = Vec::new();
    file.take(IMAGE_PREVIEW_LIMIT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > IMAGE_PREVIEW_LIMIT {
        return Err(io::Error::other("Image exceeds the preview limits."));
    }
    Ok(bytes)
}

pub fn workspace_image_path(workspace: &Path, path: &Path) -> io::Result<PathBuf> {
    let workspace = workspace.canonicalize()?;
    let (_, relative) = open_workspace_file(&workspace, path)?;
    if !is_image_path(&relative) {
        return Err(io::Error::other("Unsupported image format."));
    }
    Ok(workspace.join(relative))
}

fn open_workspace_file(workspace: &Path, path: &Path) -> io::Result<(File, PathBuf)> {
    open_workspace_file_at(&workspace.canonicalize()?, path)
}

fn open_workspace_file_at(workspace: &Path, path: &Path) -> io::Result<(File, PathBuf)> {
    let path = workspace.join(path).canonicalize()?;
    let relative = path
        .strip_prefix(workspace)
        .map_err(|_| io::Error::other("Choose a file inside this workspace."))?;
    let mut directory = open_workspace_directory(workspace)?;
    let mut entries = relative.iter();
    let name = entries
        .next_back()
        .ok_or_else(|| io::Error::other("Choose a file inside this workspace."))?;
    for entry in entries {
        directory = open_entry(&directory, entry, libc::O_DIRECTORY)?;
    }
    let file = open_entry(&directory, name, libc::O_NONBLOCK)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other(
            "Choose a regular file inside this workspace.",
        ));
    }
    Ok((file, relative.to_owned()))
}

pub(crate) fn open_workspace_directory(workspace: &Path) -> io::Result<File> {
    let mut directory = File::open("/")?;
    for name in workspace.iter().skip(1) {
        directory = open_entry(&directory, name, libc::O_DIRECTORY)?;
    }
    Ok(directory)
}

pub(crate) fn open_entry(directory: &File, name: &OsStr, flags: i32) -> io::Result<File> {
    let name = CString::new(name.as_bytes())?;
    // Holding the directory descriptor and rejecting symlinks protects each
    // lookup from a symlink swap after canonicalization.
    let fd = unsafe {
        libc::openat(
            directory.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | flags,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_fd(fd) })
}

pub(crate) fn rename_exclusive(from: &File, source: &std::ffi::CStr, parent: &File, name: &OsStr) -> io::Result<()> {
    let name = CString::new(name.as_bytes())?;
    #[cfg(target_os = "macos")]
    let result = unsafe {
        libc::renameatx_np(from.as_raw_fd(), source.as_ptr(), parent.as_raw_fd(), name.as_ptr(), libc::RENAME_EXCL)
    };
    #[cfg(target_os = "linux")]
    let result = unsafe {
        libc::renameat2(from.as_raw_fd(), source.as_ptr(), parent.as_raw_fd(), name.as_ptr(), libc::RENAME_NOREPLACE)
    };
    if result == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_workspace_links_and_positive_line_anchors() {
        for (target, path, line) in [
            ("src/main.rs:9:3", "src/main.rs", Some(9)),
            (
                "/work/review%20notes.md#L7",
                "/work/review notes.md",
                Some(7),
            ),
            ("Makefile", "Makefile", None),
            ("./docs/Plan%23B.md", "./docs/Plan#B.md", None),
        ] {
            assert_eq!(
                FileReference::parse(target),
                Some(FileReference {
                    path: path.into(),
                    line
                })
            );
        }
        for target in [
            "file:///tmp/a",
            "javascript:1",
            "https://site/a",
            "//site/a",
            "a.md:0",
            "a.md#unknown",
            "../a.md",
            "docs/%2e%2e/a.md",
            "file%00.md",
        ] {
            assert!(FileReference::parse(target).is_none(), "{target}");
        }
    }

    #[test]
    fn preview_bounds_unicode_text_and_resolves_line_ranges() {
        let workspace =
            std::env::temp_dir().join(format!("codex-preview-text-{}", std::process::id()));
        std::fs::create_dir(&workspace).unwrap();
        let content = format!(
            "🦀 heading\r\nInspect me\n{}",
            "🦀".repeat(PREVIEW_LIMIT / 2)
        );
        std::fs::write(workspace.join("large.txt"), content).unwrap();
        std::fs::write(workspace.join("binary"), [0, 1, 2]).unwrap();
        let result =
            read_preview(&workspace, FileReference::parse("large.txt:2").unwrap()).unwrap();
        assert!(result.truncated);
        assert!(result.text.len() <= PREVIEW_LIMIT);
        assert_eq!(result.line_range(), Some((12, 10)));
        assert!(read_preview(&workspace, FileReference::parse("binary").unwrap()).is_err());
        std::fs::remove_dir_all(workspace).unwrap();
    }
}
