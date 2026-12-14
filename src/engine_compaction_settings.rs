use super::{DEFAULT_AUTO_COMPACTION_PERCENT, NativeSendError};
use serde::{Deserialize, Serialize};
use std::fs::OpenOptions;
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum AutoCompactionUpdate {
    Initialize { percent: u8 },
    Set { percent: u8 },
}

#[derive(Deserialize, Serialize)]
struct SavedPreference {
    workspace: PathBuf,
    percent: u8,
}

pub(super) struct OwnerCompactionSettings {
    file: PathBuf,
    saved: Option<u8>,
}

impl OwnerCompactionSettings {
    pub(super) fn open(file: PathBuf, workspace: &Path) -> Self {
        let saved = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&file)
            .and_then(|file| {
                let metadata = file.metadata()?;
                if !metadata.is_file()
                    || metadata.mode() & 0o077 != 0
                    || metadata.uid() != unsafe { libc::geteuid() }
                    || metadata.len() > 8192
                {
                    return Err(io::Error::other("Invalid owner compaction settings file"));
                }
                let mut bytes = Vec::new();
                file.take(8193).read_to_end(&mut bytes)?;
                let saved: SavedPreference =
                    serde_json::from_slice(&bytes).map_err(io::Error::other)?;
                Ok(
                    (saved.workspace == workspace && valid_percent(saved.percent))
                        .then_some(saved.percent),
                )
            })
            .unwrap_or_else(|error| {
                if error.kind() != io::ErrorKind::NotFound {
                    eprintln!("Could not load workspace auto-compaction preference: {error}");
                }
                None
            });
        Self { file, saved }
    }

    pub(super) fn percent(&self) -> u8 {
        self.saved.unwrap_or(DEFAULT_AUTO_COMPACTION_PERCENT)
    }

    pub(super) fn update(
        &mut self,
        workspace: &Path,
        update: Option<AutoCompactionUpdate>,
    ) -> Result<u8, NativeSendError> {
        let percent = match update {
            Some(AutoCompactionUpdate::Initialize { percent }) if self.saved.is_none() => percent,
            Some(AutoCompactionUpdate::Set { percent }) => percent,
            _ => return Ok(self.percent()),
        };
        if !valid_percent(percent) {
            return Err(NativeSendError::InvalidInput);
        }
        if self.saved != Some(percent) {
            let saved = SavedPreference {
                workspace: workspace.into(),
                percent,
            };
            let bytes = serde_json::to_vec(&saved).map_err(|_| NativeSendError::Unavailable)?;
            crate::projects::write_private(&self.file, &bytes)
                .map_err(|_| NativeSendError::Unavailable)?;
            self.saved = Some(percent);
        }
        Ok(percent)
    }
}

fn valid_percent(percent: u8) -> bool {
    (1..=100).contains(&percent)
}
