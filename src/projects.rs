use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

const PROJECT_LIMIT: usize = 64;
const SETTINGS_LIMIT: u64 = 256 * 1024;

#[derive(Clone)]
pub struct Project {
    pub folder: PathBuf,
    pub name: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteProject {
    pub host: String,
    pub workspace: PathBuf,
    pub config: PathBuf,
    pub installation_id: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub copied: bool,
}

impl RemoteProject {
    pub fn validate(&self) -> io::Result<()> {
        if self.host.trim().is_empty() || self.host.len() > 253 || self.host.chars().any(char::is_control) {
            return Err(io::Error::other("Enter a name for this installation."));
        }
        if !absolute_path(&self.workspace) {
            return Err(io::Error::other("Enter the absolute project path on the remote installation."));
        }
        if !crate::claude_store::is_uuid(&self.installation_id) {
            return Err(io::Error::other("The pairing file needs an installation UUID."));
        }
        if !absolute_path(&self.config) {
            return Err(io::Error::other("Enter the absolute path to the local Protobuf pairing file."));
        }
        Ok(())
    }

    pub fn copied_workspace(&self) -> Option<&Path> {
        self.copied.then_some(&self.workspace)
    }
}

pub(crate) fn absolute_path(path: &Path) -> bool {
    path.is_absolute()
        && path.file_name().is_some()
        && path.components().collect::<PathBuf>().as_os_str() == path.as_os_str()
        && path.to_str().is_some_and(|text| text.len() <= 4096 && !text.chars().any(char::is_control))
}

#[derive(Clone)]
struct Catalog {
    projects: Vec<Project>,
    selected: PathBuf,
    remote_projects: Vec<RemoteProject>,
    legacy_ssh: Option<Value>,
}

pub struct ProjectBook {
    file: Option<PathBuf>,
    catalog: Catalog,
    remote_host: Option<String>,
}

impl ProjectBook {
    pub fn open(file: Option<PathBuf>, folder: PathBuf, prefer_folder: bool) -> io::Result<Self> {
        let mut catalog = match &file {
            Some(file) => load(file, &folder)?,
            None => Catalog {
                projects: Vec::new(),
                selected: folder.clone(),
                remote_projects: Vec::new(),
                legacy_ssh: None,
            },
        };
        if prefer_folder || !catalog.selected.is_dir() {
            catalog.selected = folder;
        }
        catalog.ensure_selected()?;
        Ok(Self { file, catalog, remote_host: None })
    }

    pub fn open_remote(file: Option<PathBuf>, selected: PathBuf, host: String) -> io::Result<Self> {
        let mut catalog = Catalog { projects: Vec::new(), selected, remote_projects: Vec::new(), legacy_ssh: None };
        catalog.ensure_selected()?;
        Ok(Self { file, catalog, remote_host: Some(host) })
    }

    pub fn remote_host(&self) -> Option<&str> {
        self.remote_host.as_deref()
    }

    pub fn current(&self) -> &Path {
        &self.catalog.selected
    }

    pub fn tabs_file(&self) -> Option<PathBuf> {
        self.file
            .as_ref()
            .map(|file| file.with_extension("tabs.json"))
    }

    pub fn schedules_file(&self) -> Option<PathBuf> {
        self.file
            .as_ref()
            .map(|file| file.with_extension("schedules.json"))
    }

    pub fn entries(&self) -> &[Project] {
        &self.catalog.projects
    }

    pub fn saved_local_projects(file: &Path) -> io::Result<Vec<Project>> {
        Ok(load(file, Path::new("/"))?.projects)
    }

    pub fn persist_current(&mut self) -> io::Result<()> {
        if self.file.as_ref().is_some_and(|file| !is_saved_project(file, self.current())) {
            self.change(|_| Ok(()))?;
        }
        Ok(())
    }

    pub fn remote_projects(&self) -> io::Result<Vec<RemoteProject>> {
        match &self.file {
            Some(file) => Ok(load(file, self.current())?.remote_projects),
            None => Ok(self.catalog.remote_projects.clone()),
        }
    }

    pub fn save_remote_project(&mut self, project: RemoteProject) -> io::Result<()> {
        project.validate()?;
        let selected = self.current().to_owned();
        self.change(|catalog| {
            if let Some(saved) = catalog.remote_projects.iter_mut().find(|saved| {
                saved.installation_id == project.installation_id && saved.workspace == project.workspace
            }) {
                *saved = project;
            } else {
                if catalog.remote_projects.len() >= PROJECT_LIMIT {
                    return Err(io::Error::other("Remote workspace limit reached."));
                }
                catalog.remote_projects.push(project);
            }
            Ok(())
        })?;
        self.catalog.selected = selected;
        Ok(())
    }

    pub fn select(&mut self, folder: &Path) -> io::Result<()> {
        if self.remote_host.is_some() {
            return if folder == self.current() { Ok(()) } else {
                Err(io::Error::other("This window is attached to one Remote workspace."))
            };
        }
        let canonical = folder.canonicalize()?;
        if !canonical.is_dir() || canonical.to_str().is_none() {
            return Err(io::Error::other("Choose a folder with a valid UTF-8 path"));
        }
        self.change(move |catalog| {
            catalog.selected = canonical;
            catalog.ensure_selected()
        })
    }

    pub fn rename(&mut self, name: &str) -> io::Result<()> {
        let name = name.trim();
        if name.is_empty() || name.len() > 120 || name.chars().any(char::is_control) {
            return Err(io::Error::other(
                "Use a project name between 1 and 120 bytes",
            ));
        }
        let selected = self.current().to_owned();
        self.change(|catalog| {
            let project = catalog
                .projects
                .iter_mut()
                .find(|p| p.folder == selected)
                .ok_or_else(|| io::Error::other("This project could not be found"))?;
            project.name = name.to_owned();
            catalog.selected = selected;
            Ok(())
        })
    }

    pub fn reorder(&mut self, delta: isize) -> io::Result<()> {
        let selected = self.current().to_owned();
        self.change(|catalog| {
            let index = catalog
                .projects
                .iter()
                .position(|p| p.folder == selected)
                .ok_or_else(|| io::Error::other("This project could not be found"))?;
            if let Some(destination) = index
                .checked_add_signed(delta)
                .filter(|i| *i < catalog.projects.len())
            {
                catalog.projects.swap(index, destination);
            }
            catalog.selected = selected;
            Ok(())
        })
    }

    fn change(&mut self, operation: impl FnOnce(&mut Catalog) -> io::Result<()>) -> io::Result<()> {
        let Some(file) = &self.file else {
            let mut next = self.catalog.clone();
            operation(&mut next)?;
            self.catalog = next;
            return Ok(());
        };
        if let Some(parent) = file
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent)?;
        }
        let lock = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(file.with_extension("lock"))?;
        // The descriptor stays open, and therefore locked, for the entire read/modify/write.
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == -1 {
            return Err(io::Error::other(
                "Another window is updating projects. Try again.",
            ));
        }
        let result = (|| {
            let mut next = load(file, self.current())?;
            next.ensure_selected()?;
            // The current process may have opened a folder that hasn't been saved yet.
            if !next.projects.iter().any(|p| p.folder == self.current()) {
                next.selected = self.current().to_owned();
                next.ensure_selected()?;
            }
            operation(&mut next)?;
            save(file, &next)?;
            Ok::<_, io::Error>(next)
        })();
        // A child being spawned can briefly inherit this descriptor before exec.
        unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_UN) };
        self.catalog = result?;
        Ok(())
    }
}

impl Catalog {
    fn ensure_selected(&mut self) -> io::Result<()> {
        if self
            .projects
            .iter()
            .any(|project| project.folder == self.selected)
        {
            return Ok(());
        }
        if self.projects.len() >= PROJECT_LIMIT {
            return Err(io::Error::other("Project limit reached"));
        }
        let name = self
            .selected
            .file_name()
            .unwrap_or(self.selected.as_os_str())
            .to_string_lossy();
        let end = name.floor_char_boundary(name.len().min(120));
        self.projects.push(Project {
            folder: self.selected.clone(),
            name: name[..end].to_owned(),
        });
        Ok(())
    }
}

fn load(file: &Path, fallback: &Path) -> io::Result<Catalog> {
    let mut data = Vec::new();
    match File::open(file) {
        Ok(file) => {
            file.take(SETTINGS_LIMIT + 1).read_to_end(&mut data)?;
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(Catalog {
                projects: Vec::new(),
                selected: fallback.to_owned(),
                remote_projects: Vec::new(),
                legacy_ssh: None,
            });
        }
        Err(error) => return Err(error),
    }
    if data.len() as u64 > SETTINGS_LIMIT {
        return Err(io::Error::other("Project settings exceed the size limit"));
    }
    let value: Value = serde_json::from_slice(&data)?;
    let rows = value["projects"]
        .as_array()
        .ok_or_else(|| io::Error::other("Invalid project settings"))?;
    if rows.len() > PROJECT_LIMIT {
        return Err(io::Error::other(
            "Project settings exceed the project limit",
        ));
    }
    let mut projects: Vec<Project> = Vec::new();
    for row in rows {
        let folder = PathBuf::from(
            row["folder"]
                .as_str()
                .ok_or_else(|| io::Error::other("Invalid saved project folder"))?,
        );
        let name = row["name"]
            .as_str()
            .filter(|name| {
                !name.is_empty() && name.len() <= 120 && !name.chars().any(char::is_control)
            })
            .ok_or_else(|| io::Error::other("Invalid saved project name"))?;
        if !folder.is_absolute() || projects.iter().any(|project| project.folder == folder) {
            return Err(io::Error::other("Invalid or repeated project folder"));
        }
        projects.push(Project {
            folder,
            name: name.to_owned(),
        });
    }
    let selected = value["selected"]
        .as_str()
        .map(PathBuf::from)
        .filter(|path| projects.iter().any(|p| p.folder == *path))
        .unwrap_or_else(|| fallback.to_owned());
    let remote_projects: Vec<RemoteProject> = match value.get("remote_workspaces") {
        None => Vec::new(),
        Some(entries) => serde_json::from_value(entries.clone())?,
    };
    if remote_projects.len() > PROJECT_LIMIT {
        return Err(io::Error::other("Remote workspace limit reached."));
    }
    for project in &remote_projects {
        project.validate()?;
    }
    Ok(Catalog { projects, selected, remote_projects, legacy_ssh: value.get("ssh_workspaces").cloned() })
}

pub(crate) fn is_saved_project(file: &Path, workspace: &Path) -> bool {
    workspace.is_dir()
        && workspace.canonicalize().ok().as_deref() == Some(workspace)
        && load(file, workspace).is_ok_and(|catalog| {
            catalog.projects.iter().any(|project| project.folder == workspace)
        })
}

fn save(path: &Path, catalog: &Catalog) -> io::Result<()> {
    let projects: Vec<Value> = catalog
        .projects
        .iter()
        .map(|p| json!({"folder":p.folder,"name":p.name}))
        .collect();
    let mut state = json!({
        "selected":catalog.selected, "projects":projects, "remote_workspaces":catalog.remote_projects,
    });
    if let Some(legacy) = &catalog.legacy_ssh {
        state["ssh_workspaces"] = legacy.clone();
    }
    let bytes = serde_json::to_vec(&state)?;
    if bytes.len() as u64 > SETTINGS_LIMIT {
        return Err(io::Error::other("Project settings exceed the size limit"));
    }
    write_private(path, &bytes)
}

pub fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let temp = path.with_extension(format!("tmp.{}", std::process::id()));
    let write = || -> io::Result<()> {
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&temp)?;
        let result = file
            .write_all(bytes)
            .and_then(|_| file.sync_all())
            .and_then(|_| fs::rename(&temp, path));
        if result.is_err() {
            let _ = fs::remove_file(&temp);
        }
        result
    };
    write()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;

    #[test]
    fn keeps_project_names_order_and_last_selection_across_relaunch() {
        let scratch =
            env::temp_dir().join(format!("codex-client-project-book-{}", std::process::id()));
        fs::create_dir(&scratch).unwrap();
        let a = scratch.join("A");
        let b = scratch.join("B");
        fs::create_dir(&a).unwrap();
        fs::create_dir(&b).unwrap();
        let a = a.canonicalize().unwrap();
        let b = b.canonicalize().unwrap();
        let file = scratch.join("projects.json");
        let mut book = ProjectBook::open(Some(file.clone()), a.clone(), true).unwrap();
        book.select(&b).unwrap();
        book.rename("Renamed B").unwrap();
        book.reorder(-1).unwrap();
        let reopened = ProjectBook::open(Some(file), a.clone(), false).unwrap();
        assert_eq!(reopened.current(), b);
        assert_eq!(reopened.entries()[0].name, "Renamed B");
        assert_eq!(reopened.entries()[1].folder, a);
        fs::remove_dir_all(scratch).unwrap();
    }

    #[test]
    fn remote_workspaces_are_separate_from_local_selection() -> io::Result<()> {
        let scratch = env::temp_dir().join(format!("kraken-paired-book-{}", std::process::id()));
        fs::create_dir(&scratch)?;
        let scratch = scratch.canonicalize()?;
        let file = scratch.join("projects.json");
        let mut book = ProjectBook::open(Some(file.clone()), scratch.clone(), true)?;
        let first = RemoteProject {
            host: "fixture-one".into(),
            workspace: "/remote/project".into(),
            config: "/local/paired-node2.json".into(),
            installation_id: "c1121ac2-430a-44f3-a4e7-a17f7956e2a8".into(),
            copied: false,
        };
        let mut second = first.clone();
        second.host = "fixture-two".into();
        second.installation_id = "3e223598-c53a-4544-a218-495f3dd60bff".into();
        book.save_remote_project(first.clone())?;
        book.save_remote_project(second.clone())?;
        book.save_remote_project(second.clone())?;
        let reopened = ProjectBook::open(Some(file.clone()), scratch.clone(), false)?;
        assert_eq!(reopened.current(), scratch);
        assert_eq!(reopened.remote_projects()?, [first.clone(), second]);
        assert!(!is_saved_project(&file, &first.workspace));
        fs::remove_dir_all(scratch)?;
        Ok(())
    }
}
