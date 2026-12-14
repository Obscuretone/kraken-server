//! Portable skill packages stored outside provider discovery until selected for a project.

use crate::workspace_file::{open_entry, open_workspace_directory, rename_exclusive};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::ffi::{CString, OsStr};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

const FORMAT: u8 = 1;
const EXTENSION: &str = "krakenskill";
const DATA_LIMIT: u64 = 4 * 1024 * 1024;
const ARCHIVE_LIMIT: u64 = 6 * 1024 * 1024;
pub(crate) const OWNER_PACKAGE_FRAME: u64 = ARCHIVE_LIMIT + 16 * 1024;
const ENTRY_LIMIT: usize = 256;
const RECEIPT: &str = ".kraken-skill-package.json";

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SkillPackageId {
    pub name: String,
    pub version: String,
}

impl SkillPackageId {
    fn filename(&self) -> io::Result<String> {
        if !portable_id(&self.name, false) || !portable_id(&self.version, true) {
            return Err(invalid(
                "Use a lowercase package name and a version such as 1.0.0.",
            ));
        }
        Ok(format!("{}@{}.{}", self.name, self.version, EXTENSION))
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SkillPackageInfo {
    pub id: SkillPackageId,
    pub source: String,
}

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct PackagedFile {
    data: String,
    executable: bool,
}

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SkillPackage {
    format: u8,
    info: SkillPackageInfo,
    files: BTreeMap<String, PackagedFile>,
}

impl SkillPackage {
    pub fn pack(folder: &Path, info: SkillPackageInfo) -> io::Result<Self> {
        info.id.filename()?;
        if !fs::symlink_metadata(folder)?.is_dir() {
            return Err(invalid("Choose a skill folder containing SKILL.md."));
        }
        let folder = folder.canonicalize()?;
        let mut pending = vec![folder.clone()];
        let mut files = BTreeMap::new();
        let mut seen = 0;
        let mut remaining = DATA_LIMIT;
        while let Some(path) = pending.pop() {
            seen += 1;
            if path.canonicalize()? != path {
                return Err(invalid("Skill packages cannot include symbolic links."));
            }
            let meta = fs::symlink_metadata(&path)?;
            if meta.is_dir() {
                for entry in fs::read_dir(&path)? {
                    pending.push(entry?.path());
                    if pending.len() + seen > ENTRY_LIMIT {
                        return Err(invalid("The skill package contains too many entries."));
                    }
                }
            } else if meta.is_file() {
                let relative = path
                    .strip_prefix(&folder)
                    .ok()
                    .and_then(Path::to_str)
                    .filter(|name| portable_path(name))
                    .ok_or_else(|| invalid("A skill file has a nonportable path."))?;
                if relative == RECEIPT {
                    continue;
                }
                let (bytes, opened) = read_regular(&path, remaining)?;
                remaining -= bytes.len() as u64;
                files.insert(
                    relative.into(),
                    PackagedFile {
                        data: STANDARD.encode(bytes),
                        executable: opened.permissions().mode() & 0o111 != 0,
                    },
                );
            } else {
                return Err(invalid(
                    "Skill packages can only contain regular files and directories.",
                ));
            }
        }
        let package = Self {
            format: FORMAT,
            info,
            files,
        };
        package.validate()?;
        Ok(package)
    }

    pub fn read(path: &Path) -> io::Result<Self> {
        let (bytes, _) = read_regular(path, ARCHIVE_LIMIT)?;
        let package: Self = serde_json::from_slice(&bytes)?;
        package.validate()?;
        Ok(package)
    }

    pub fn info(&self) -> &SkillPackageInfo {
        &self.info
    }

    pub fn digest(&self) -> io::Result<String> {
        Ok(format!("{:x}", Sha256::digest(serde_json::to_vec(self)?)))
    }

    pub fn export(&self, destination: &Path) -> io::Result<()> {
        publish(destination, &serde_json::to_vec(self)?)
    }

    fn validate(&self) -> io::Result<()> {
        self.info.id.filename()?;
        if self.format != FORMAT
            || self.files.len() > ENTRY_LIMIT
            || self.info.source.trim().is_empty()
            || self.info.source.len() > 512
            || self.info.source.chars().any(char::is_control)
        {
            return Err(invalid("Invalid or unsupported skill package."));
        }
        let mut remaining = DATA_LIMIT;
        for (path, file) in &self.files {
            if path.split('/').next() == Some(RECEIPT)
                || !portable_path(path)
                || path.rsplit_once('/').is_some_and(|(parent, _)| {
                    Path::new(parent)
                        .ancestors()
                        .filter_map(Path::to_str)
                        .any(|part| self.files.contains_key(part))
                })
            {
                return Err(invalid("Invalid or conflicting path in the skill package."));
            }
            let bytes = STANDARD.decode(&file.data).map_err(io::Error::other)?;
            remaining = remaining
                .checked_sub(bytes.len() as u64)
                .ok_or_else(|| invalid("The skill package exceeds the size limit."))?;
            if path == "SKILL.md"
                && std::str::from_utf8(&bytes).map_or(true, |text| text.trim().is_empty())
            {
                return Err(invalid("SKILL.md must contain UTF-8 text."));
            }
        }
        if !self.files.contains_key("SKILL.md") {
            return Err(invalid("The package is missing SKILL.md."));
        }
        Ok(())
    }
}

pub struct SkillLibrary {
    root: PathBuf,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectSkillPackage {
    pub info: SkillPackageInfo,
    pub digest: String,
}

impl SkillLibrary {
    pub fn machine() -> io::Result<Self> {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .ok_or_else(|| invalid("The machine skill library is unavailable."))?;
        #[cfg(target_os = "macos")]
        let root = home.join("Library/Application Support/Kraken/Skill Library");
        #[cfg(not(target_os = "macos"))]
        let root = std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .unwrap_or_else(|| home.join(".local/share"))
            .join("kraken/skill-library");
        Self::open(root)
    }

    pub fn open(root: PathBuf) -> io::Result<Self> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&root)?;
        if !fs::symlink_metadata(&root)?.is_dir() {
            return Err(invalid("The skill library must be a regular directory."));
        }
        Ok(Self { root })
    }

    pub fn get(&self, id: &SkillPackageId) -> io::Result<SkillPackage> {
        let package = SkillPackage::read(&self.root.join(id.filename()?))?;
        if &package.info.id != id {
            return Err(invalid(
                "The stored skill package has the wrong name or version.",
            ));
        }
        Ok(package)
    }

    pub fn list(&self) -> io::Result<Vec<SkillPackageInfo>> {
        let mut packages = Vec::new();
        for entry in fs::read_dir(&self.root)? {
            let path = entry?.path();
            if path.extension().and_then(|extension| extension.to_str()) == Some(EXTENSION) {
                let package = SkillPackage::read(&path)?;
                if path.file_name().and_then(|name| name.to_str())
                    != Some(&package.info.id.filename()?)
                {
                    return Err(invalid("The stored skill package has the wrong filename."));
                }
                packages.push(package.info);
            }
        }
        packages.sort_by(|left, right| left.id.cmp(&right.id));
        Ok(packages)
    }

    pub fn install(&self, package: &SkillPackage) -> io::Result<SkillPackageInfo> {
        package.validate()?;
        let id = &package.info.id;
        match package.export(&self.root.join(id.filename()?)) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                if self.get(id)? != *package {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        format!(
                            "{} {} is already in the library from a different source or with different contents.",
                            id.name, id.version
                        ),
                    ));
                }
            }
            Err(error) => return Err(error),
        }
        Ok(package.info.clone())
    }

    pub fn select(&self, workspace: &Path, id: &SkillPackageId) -> io::Result<PathBuf> {
        let package = self.get(id)?;
        let workspace = workspace.canonicalize()?;
        let repo = open_workspace_directory(&workspace)?;
        let agents = directory(&repo, OsStr::new(".agents"), false)?;
        let skills = directory(&agents, OsStr::new("skills"), false)?;
        let name = format!("kraken-{}@{}", id.name, id.version);
        let destination = workspace.join(".agents/skills").join(&name);
        let receipt = ProjectSkillPackage {
            info: package.info.clone(),
            digest: package.digest()?,
        };
        match open_entry(&skills, OsStr::new(&name), libc::O_DIRECTORY) {
            Ok(_) => return confirm_selection(&receipt, &destination),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }

        // Codex scans `.agents/skills`. Prepare the complete tree beside it,
        // then expose it with a single no-replace publish.
        let nonce = format!(".kraken-skill-{}", crate::claude_store::new_session_id()?);
        let scratch = directory(&agents, OsStr::new(&nonce), true)?;
        let result = (|| {
            let payload = directory(&scratch, OsStr::new("payload"), true)?;
            for (path, file) in &package.files {
                let bytes = STANDARD.decode(&file.data).map_err(io::Error::other)?;
                write_member(&payload, Path::new(path), &bytes, file.executable)?;
            }
            write_member(
                &payload,
                Path::new(RECEIPT),
                &serde_json::to_vec(&receipt)?,
                false,
            )?;
            match rename_exclusive(&scratch, c"payload", &skills, OsStr::new(&name)) {
                Ok(()) => Ok(destination.join("SKILL.md")),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    confirm_selection(&receipt, &destination)
                }
                Err(error) => Err(error),
            }
        })();
        let scratch_path = workspace.join(".agents").join(nonce);
        if let Ok(expected) = scratch.metadata()
            && let Ok(actual) = fs::symlink_metadata(&scratch_path)
            && (actual.dev(), actual.ino()) == (expected.dev(), expected.ino())
        {
            let _ = fs::remove_dir_all(scratch_path);
        }
        result
    }
}

pub fn project_skill_package(skill: &Path) -> io::Result<ProjectSkillPackage> {
    let folder = skill
        .parent()
        .ok_or_else(|| invalid("Invalid project skill path."))?;
    if skill.file_name() != Some(OsStr::new("SKILL.md")) {
        return Err(invalid("Invalid project skill path."));
    }
    let (bytes, _) = read_regular(&folder.join(RECEIPT), 4096)?;
    let receipt: ProjectSkillPackage = serde_json::from_slice(&bytes)?;
    receipt.info.id.filename()?;
    let expected = format!(
        "kraken-{}@{}",
        receipt.info.id.name, receipt.info.id.version
    );
    if folder.file_name() != Some(OsStr::new(&expected)) {
        return Err(invalid(
            "The project skill path does not match its package.",
        ));
    }
    let package = SkillPackage::pack(folder, receipt.info.clone())?;
    if receipt.digest != package.digest()? {
        return Err(invalid(
            "The selected project skill differs from its package.",
        ));
    }
    Ok(receipt)
}

fn confirm_selection(receipt: &ProjectSkillPackage, destination: &Path) -> io::Result<PathBuf> {
    let skill = destination.join("SKILL.md");
    if project_skill_package(&skill).is_ok_and(|selected| selected == *receipt) {
        return Ok(skill);
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "This project already contains a different copy of that skill version.",
    ))
}

fn directory(parent: &File, name: &OsStr, exclusive: bool) -> io::Result<File> {
    let c_name = CString::new(name.as_bytes())?;
    if unsafe { libc::mkdirat(parent.as_raw_fd(), c_name.as_ptr(), 0o700) } != 0 {
        let error = io::Error::last_os_error();
        if exclusive || error.kind() != io::ErrorKind::AlreadyExists {
            return Err(error);
        }
    }
    open_entry(parent, name, libc::O_DIRECTORY)
}

fn write_member(root: &File, path: &Path, bytes: &[u8], executable: bool) -> io::Result<()> {
    let mut parts = path.iter();
    let file = CString::new(
        parts
            .next_back()
            .ok_or_else(|| invalid("Missing package file name."))?
            .as_bytes(),
    )?;
    let mut parent = root.try_clone()?;
    for name in parts {
        parent = directory(&parent, name, false)?;
    }
    let mode: libc::c_int = if executable { 0o700 } else { 0o600 };
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            file.as_ptr(),
            libc::O_WRONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_CREAT | libc::O_EXCL,
            mode,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut output = unsafe { File::from_raw_fd(fd) };
    let result = output.write_all(bytes).and_then(|_| output.sync_all());
    if result.is_err() {
        unsafe { libc::unlinkat(parent.as_raw_fd(), file.as_ptr(), 0) };
    }
    result
}

fn portable_id(value: &str, version: bool) -> bool {
    (1..=64).contains(&value.len())
        && value.as_bytes()[0].is_ascii_alphanumeric()
        && value.bytes().all(|ch| {
            ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == b'-' || (version && ch == b'.')
        })
}

fn portable_path(path: &str) -> bool {
    path.len() <= 512
        && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
        && !path
            .chars()
            .any(|ch| ch.is_control() || matches!(ch, '\\' | ':'))
}

fn read_regular(path: &Path, limit: u64) -> io::Result<(Vec<u8>, fs::Metadata)> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() > limit {
        return Err(invalid(
            "The skill file is unsupported or exceeds the size limit.",
        ));
    }
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(invalid("The skill file exceeds the size limit."));
    }
    Ok((bytes, meta))
}

fn publish(destination: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = destination
        .parent()
        .ok_or_else(|| invalid("Choose an export directory."))?;
    let scratch_name = format!(".kraken-skill-{}", crate::claude_store::new_session_id()?);
    let from = CString::new(scratch_name.as_bytes())?;
    let name = destination
        .file_name()
        .ok_or_else(|| invalid("Choose an export filename."))?;
    let directory = open_workspace_directory(&parent.canonicalize()?)?;
    write_member(&directory, Path::new(&scratch_name), bytes, false)?;
    let result = rename_exclusive(&directory, &from, &directory, name);
    if result.is_err() {
        unsafe { libc::unlinkat(directory.as_raw_fd(), from.as_ptr(), 0) };
    }
    result
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn skill_library_round_trips_resources_and_refuses_a_version_collision() -> io::Result<()> {
        let scratch = std::env::temp_dir().join(crate::claude_store::new_session_id()?);
        let source = scratch.join("source");
        fs::create_dir_all(source.join("scripts"))?;
        fs::write(source.join("SKILL.md"), "Synthetic skill")?;
        let executable = source.join("scripts/helper");
        fs::write(&executable, [0, 98, 255])?;
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o755))?;
        let info = SkillPackageInfo {
            id: SkillPackageId {
                name: "fixture-skill".into(),
                version: "1.0.0".into(),
            },
            source: "Synthetic source".into(),
        };
        let package = SkillPackage::pack(&source, info.clone())?;
        assert!(package.files["scripts/helper"].executable);
        let first = SkillLibrary::open(scratch.join("first-machine"))?;
        let second = SkillLibrary::open(scratch.join("second-machine"))?;
        first.install(&package)?;
        let transfer = scratch.join("fixture.krakenskill");
        first.get(&info.id)?.export(&transfer)?;
        let imported = SkillPackage::read(&transfer)?;
        assert_eq!(package.digest()?, imported.digest()?);
        second.install(&imported)?;
        second.install(&imported)?;
        assert_eq!(second.list()?, [info.clone()]);
        assert_eq!(second.get(&info.id)?, package);
        let alpha = scratch.join("project-alpha");
        let beta = scratch.join("project-beta");
        let foreign = scratch.join("not-a-project");
        for directory in [&alpha, &beta, &foreign] {
            fs::create_dir(directory)?;
        }
        let alpha_skill = second.select(&alpha, &info.id)?;
        assert_eq!(second.select(&alpha, &info.id)?, alpha_skill);
        assert_eq!(project_skill_package(&alpha_skill)?.info, info);
        let installed_executable = alpha_skill.with_file_name("scripts").join("helper");
        assert_eq!(fs::read(&installed_executable)?, [0, 98, 255]);
        assert!(fs::metadata(installed_executable)?.permissions().mode() & 0o100 != 0);
        assert!(!beta.join(".agents").exists());
        symlink(&foreign, beta.join(".agents"))?;
        assert!(second.select(&beta, &info.id).is_err());
        assert!(!foreign.join("skills").exists());
        fs::remove_file(beta.join(".agents"))?;
        assert_eq!(
            imported.export(&transfer).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        fs::write(source.join("SKILL.md"), "Different content")?;
        let conflict = SkillPackage::pack(&source, info.clone())?;
        assert_eq!(
            second.install(&conflict).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(second.get(&info.id)?, imported);
        let mut next = info.clone();
        next.id.version = "2.0.0".into();
        second.install(&SkillPackage::pack(&source, next.clone())?)?;
        let beta_skill = second.select(&beta, &next.id)?;
        assert_eq!(project_skill_package(&beta_skill)?.info, next);
        assert_eq!(fs::read_to_string(&alpha_skill)?, "Synthetic skill");
        fs::write(&alpha_skill, "Local edits")?;
        assert_eq!(
            second.select(&alpha, &info.id).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(fs::read_to_string(&alpha_skill)?, "Local edits");
        symlink(&executable, source.join("another-file"))?;
        assert!(SkillPackage::pack(&source, info).is_err());
        fs::remove_dir_all(scratch)
    }
}
