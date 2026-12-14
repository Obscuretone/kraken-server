//! First-use review metadata for an explicit Codex skill reference.
use super::{Event, NativeSkillRequest, Pending, RunKey, Session, config_read_params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::io::{self, Read};
use std::ops::Range;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;

pub(super) type ReviewReply = Sender<Result<SkillConsentReview, String>>;

#[derive(Clone)]
pub(super) struct SkillConsentRead {
    workspace: PathBuf,
    references: Vec<SkillReference>,
    target: SkillConsentTarget,
    generation: u64,
}

#[derive(Clone)]
enum SkillConsentTarget {
    Composer {
        request: u64,
        reply: Option<ReviewReply>,
    },
    Schedule(RunKey),
    Native(Box<NativeSkillRequest>),
}

pub(super) enum SkillConsentStep {
    Catalog,
    Config(Vec<Candidate>, Vec<SkillReference>),
}

impl Session<'_> {
    pub(super) fn start_skill_consent(
        &mut self,
        workspace: PathBuf,
        references: Vec<SkillReference>,
        request: u64,
        reply: Option<ReviewReply>,
    ) -> io::Result<()> {
        self.request_skill_consent(
            workspace,
            references,
            SkillConsentTarget::Composer { request, reply },
        )
    }

    pub(super) fn start_schedule_skill_consent(
        &mut self,
        key: RunKey,
        workspace: PathBuf,
        references: Vec<SkillReference>,
    ) -> io::Result<()> {
        self.request_skill_consent(workspace, references, SkillConsentTarget::Schedule(key))
    }

    pub(super) fn start_native_skill_consent(
        &mut self,
        workspace: PathBuf,
        references: Vec<SkillReference>,
        request: NativeSkillRequest,
    ) -> io::Result<()> {
        self.request_skill_consent(
            workspace,
            references,
            SkillConsentTarget::Native(Box::new(request)),
        )
    }

    fn request_skill_consent(
        &mut self,
        workspace: PathBuf,
        references: Vec<SkillReference>,
        target: SkillConsentTarget,
    ) -> io::Result<()> {
        let read = SkillConsentRead {
            workspace,
            references,
            target,
            generation: self.account_generation,
        };
        if !self.skill_consent_scope_current(&read)
            || read.references.is_empty()
            || read.references.len() > SKILL_REVIEW_LIMIT
            || read
                .references
                .iter()
                .any(|reference| !reference.is_valid())
        {
            return self.finish_skill_consent(
                read,
                Err("Kraken could not verify these skill references.".into()),
            );
        }
        let params = serde_json::json!({"cwds": [read.workspace], "forceReload": true});
        self.request(
            Pending::SkillConsent(read, SkillConsentStep::Catalog),
            "skills/list",
            params,
        )
    }

    fn skill_consent_scope_current(&self, read: &SkillConsentRead) -> bool {
        read.workspace.is_absolute()
            && read.generation == self.account_generation
            && match &read.target {
                SkillConsentTarget::Composer { reply: None, .. } => true,
                SkillConsentTarget::Composer { .. } => {
                    self.allows_native_workspace(&read.workspace)
                }
                SkillConsentTarget::Schedule(key) => self.scheduled.as_ref().is_some_and(|job| {
                    job.key() == key && job.workspace() == read.workspace && job.uses_codex()
                }),
                SkillConsentTarget::Native(_) => self.allows_native_workspace(&read.workspace),
            }
    }

    pub(super) fn skill_consent_response(
        &mut self,
        read: SkillConsentRead,
        step: SkillConsentStep,
        value: &Value,
    ) -> io::Result<()> {
        if !self.skill_consent_scope_current(&read) {
            return self.finish_skill_consent(
                read,
                Err("The Codex skill review is no longer current.".into()),
            );
        }
        let reviewed = match step {
            SkillConsentStep::Catalog => {
                match consent_candidates(value, &read.workspace, &read.references) {
                    Ok((candidates, unavailable)) if candidates.is_empty() => {
                        Ok(SkillConsentReview {
                            disclosures: Vec::new(),
                            unavailable,
                        })
                    }
                    Ok((candidates, unavailable)) => {
                        let params = config_read_params(&read.workspace);
                        return self.request(
                            Pending::SkillConsent(
                                read,
                                SkillConsentStep::Config(candidates, unavailable),
                            ),
                            "config/read",
                            params,
                        );
                    }
                    Err(error) => Err(error),
                }
            }
            SkillConsentStep::Config(candidates, unavailable) => Ok(consent_review(
                candidates,
                unavailable,
                &read.workspace,
                value,
            )),
        };
        self.finish_skill_consent(read, reviewed)
    }

    pub(super) fn finish_skill_consent(
        &mut self,
        read: SkillConsentRead,
        result: Result<SkillConsentReview, String>,
    ) -> io::Result<()> {
        match read.target {
            SkillConsentTarget::Composer {
                reply: Some(reply), ..
            } => {
                let _ = reply.send(result);
                Ok(())
            }
            SkillConsentTarget::Composer { request, .. } => {
                self.event(Event::SkillConsent { request, result })
            }
            SkillConsentTarget::Schedule(key) => self.schedule_skill_consent(&key, result),
            SkillConsentTarget::Native(request) => {
                self.native_skill_consent_checked(*request, result)
            }
        }
    }
}

pub const SKILL_REVIEW_LIMIT: usize = 60;
const SKILL_BYTES: u64 = 4 * 1024 * 1024;
const SKILL_ENTRIES: usize = 256;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SkillReference {
    name: String,
    path: Option<PathBuf>,
}

impl SkillReference {
    pub(super) fn is_valid(&self) -> bool {
        (1..=100).contains(&self.name.len())
            && self.name.bytes().all(skill_name_byte)
            && self.path.as_deref().is_none_or(valid_skill_path)
    }
}

fn valid_skill_path(path: &Path) -> bool {
    path.is_absolute()
        && path.file_name().is_some_and(|name| name == "SKILL.md")
        && path
            .to_str()
            .is_some_and(|path| path.len() <= 2048 && !path.chars().any(char::is_control))
}

fn skill_name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b':')
}

pub struct SkillMention {
    pub reference: SkillReference,
    pub span: Range<usize>,
}

/// Recognize Codex's composer link and bare `$name` invocation syntax.
pub fn skill_mentions(text: &str) -> Vec<SkillMention> {
    let mut mentions = Vec::new();
    let mut cursor = 0;
    while let Some(offset) = text[cursor..].find('$') {
        let dollar = cursor + offset;
        let name_start = dollar + 1;
        let len = text[name_start..]
            .bytes()
            .take_while(|byte| skill_name_byte(*byte))
            .count();
        let name_end = name_start + len;
        cursor = name_end;
        let Some(name) = text
            .get(name_start..name_end)
            .filter(|name| !name.is_empty())
        else {
            continue;
        };
        let before = dollar
            .checked_sub(1)
            .and_then(|index| text.as_bytes().get(index))
            .copied();
        let link = (before == Some(b'['))
            .then(|| {
                let tail = text[name_end..].strip_prefix("](")?;
                let end = tail.find(')')?;
                Some((PathBuf::from(&tail[..end]), name_end + 2 + end + 1))
            })
            .flatten();
        let (path, span) = match link {
            Some((path, end)) if valid_skill_path(&path) => (Some(path), dollar - 1..end),
            _ => (None, dollar..name_end),
        };
        let reference = SkillReference {
            name: name.into(),
            path,
        };
        if reference.is_valid() {
            cursor = span.end;
            mentions.push(SkillMention { reference, span });
        }
    }
    mentions
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SkillDisclosure {
    pub references: BTreeSet<SkillReference>,
    pub name: String,
    pub connections: Vec<String>,
    /// An opaque digest. No path, tool input, endpoint or credential is stored in a grant.
    pub version: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SkillConsentReview {
    pub disclosures: Vec<SkillDisclosure>,
    pub unavailable: Vec<SkillReference>,
}

pub(super) struct Candidate {
    name: String,
    references: BTreeSet<SkillReference>,
    path: PathBuf,
    tools: Vec<Value>,
}

/// Only the App Server's enabled catalog can authorize reading a selected path.
pub(super) fn consent_candidates(
    catalog: &Value,
    workspace: &Path,
    references: &[SkillReference],
) -> Result<(Vec<Candidate>, Vec<SkillReference>), String> {
    let skills = catalog["data"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|row| row["cwd"].as_str().map(Path::new) == Some(workspace))
        .and_then(|row| row["skills"].as_array())
        .ok_or("Codex could not verify the skills for this project.")?;
    let mut candidates: Vec<Candidate> = Vec::new();
    let mut unavailable = Vec::new();
    for reference in references {
        let matches: Vec<_> = skills
            .iter()
            .filter(|row| {
                row["enabled"].as_bool() == Some(true)
                    && row["name"].as_str() == Some(reference.name.as_str())
                    && row["path"].as_str().is_some_and(|path| {
                        Path::new(path).is_absolute()
                            && reference
                                .path
                                .as_deref()
                                .is_none_or(|selected| selected == Path::new(path))
                    })
            })
            .collect();
        if matches.iter().any(|row| {
            !row["dependencies"].is_null()
                && row
                    .pointer("/dependencies/tools")
                    .and_then(Value::as_array)
                    .is_none_or(|tools| tools.iter().any(|tool| !tool["type"].is_string()))
        }) {
            return Err(format!(
                "Codex returned incomplete dependency details for {}.",
                reference.name
            ));
        }
        let selected = matches.iter().find(|row| {
            row.pointer("/dependencies/tools")
                .and_then(Value::as_array)
                .is_some_and(|tools| tools.iter().any(super::engine_skill_readiness::is_mcp))
        });
        if selected.is_some() && matches.len() > 1 {
            return Err(format!(
                "More than one enabled skill is named {}. Choose its exact path from Use a Skill.",
                reference.name
            ));
        }
        let Some(row) = selected else {
            if matches.is_empty() && reference.path.is_some() {
                unavailable.push(reference.clone());
            }
            continue;
        };
        let path = PathBuf::from(row["path"].as_str().expect("validated catalog path"));
        if let Some(candidate) = candidates
            .iter_mut()
            .find(|candidate| candidate.path == path)
        {
            candidate.references.insert(reference.clone());
            continue;
        }
        candidates.push(Candidate {
            name: reference.name.clone(),
            references: BTreeSet::from([reference.clone()]),
            path,
            tools: row["dependencies"]["tools"]
                .as_array()
                .expect("verified MCP dependency")
                .clone(),
        });
    }
    Ok((candidates, unavailable))
}

pub(super) fn consent_review(
    candidates: Vec<Candidate>,
    unavailable: Vec<SkillReference>,
    workspace: &Path,
    config: &Value,
) -> SkillConsentReview {
    let disclosures = candidates
        .into_iter()
        .map(|candidate| {
            let (connections, revision_inputs) =
                super::engine_skill_readiness::describe_skill_connections(&candidate.tools, config);
            let version = revision_inputs.and_then(|bindings| {
                skill_version(workspace, &candidate.path, &candidate.tools, &bindings)
            });
            SkillDisclosure {
                name: candidate.name,
                references: candidate.references,
                connections,
                version,
            }
        })
        .collect();
    SkillConsentReview {
        disclosures,
        unavailable,
    }
}

fn skill_version(
    workspace: &Path,
    path: &Path,
    tools: &[Value],
    bindings: &Value,
) -> Option<String> {
    let root = path.parent()?;
    if path.file_name().is_none_or(|name| name != "SKILL.md")
        || !fs::symlink_metadata(path).ok()?.is_file()
        || !fs::symlink_metadata(root).ok()?.is_dir()
    {
        return None;
    }
    let mut digest = Sha256::new();
    digest.update(serde_json::to_vec(&(workspace, path, tools, bindings)).ok()?);
    let mut remaining = SKILL_BYTES;
    let mut seen = 0;
    let mut pending = vec![root.to_owned()];
    while let Some(entry) = pending.pop() {
        seen += 1;
        if seen > SKILL_ENTRIES {
            return None;
        }
        let meta = fs::symlink_metadata(&entry).ok()?;
        if meta.is_dir() {
            let mut children: Vec<_> = fs::read_dir(&entry)
                .ok()?
                .take(SKILL_ENTRIES + 1)
                .map(|child| child.map(|child| child.path()))
                .collect::<Result<_, _>>()
                .ok()?;
            if children.len() + pending.len() + seen > SKILL_ENTRIES {
                return None;
            }
            children.sort();
            pending.extend(children.into_iter().rev());
        } else if meta.is_file() && meta.len() <= remaining {
            let file = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(&entry)
                .ok()?;
            if !file.metadata().ok()?.is_file() {
                return None;
            }
            let mut bytes = Vec::new();
            file.take(remaining + 1).read_to_end(&mut bytes).ok()?;
            remaining = remaining.checked_sub(bytes.len() as u64)?;
            digest.update(serde_json::to_vec(&(entry.strip_prefix(root).ok()?, bytes.len())).ok()?);
            digest.update(bytes);
        } else {
            return None;
        }
    }
    Some(format!("{:x}", digest.finalize()))
}

const REMEMBERED_LIMIT: usize = 2048;

pub fn remembered_skill_versions(path: &Path) -> BTreeSet<String> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path);
    let mut bytes = Vec::new();
    if let Ok(file) = file
        && file.metadata().is_ok_and(|meta| private_grant_file(&meta))
        && file.take(160 * 1024).read_to_end(&mut bytes).is_ok()
        && let Ok(mut remembered) = serde_json::from_slice::<BTreeSet<String>>(&bytes)
    {
        remembered.retain(|entry| is_digest(entry));
        return remembered.into_iter().take(REMEMBERED_LIMIT).collect();
    }
    BTreeSet::new()
}

fn private_grant_file(meta: &fs::Metadata) -> bool {
    meta.is_file() && meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o077 == 0
}

fn is_digest(entry: &str) -> bool {
    entry.len() == 64
        && entry
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

pub fn remember_skill_versions(path: &Path, versions: &BTreeSet<String>) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path.with_added_extension("lock"))?;
    if !private_grant_file(&lock.metadata()?)
        || unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0
    {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "Skill choices are being updated in another window.",
        ));
    }
    let mut remembered = remembered_skill_versions(path);
    remembered.extend(
        versions
            .iter()
            .filter(|version| is_digest(version))
            .cloned(),
    );
    if remembered.len() > REMEMBERED_LIMIT {
        return Err(io::Error::other(
            "Kraken's remembered skill choices are full.",
        ));
    }
    crate::projects::write_private(path, &serde_json::to_vec(&remembered)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reads_bare_and_linked_mentions_including_escaped_and_adjacent_references() {
        let draft = "Review $actual, [$archive](/fixture skills/SKILL.md), \\$escaped, a$adjacent and [$fallback](/bad\nfolder/SKILL.md).";
        let mentions = skill_mentions(draft);
        assert_eq!(
            mentions
                .iter()
                .map(|item| &draft[item.span.clone()])
                .collect::<Vec<_>>(),
            [
                "$actual",
                "[$archive](/fixture skills/SKILL.md)",
                "$escaped",
                "$adjacent",
                "$fallback"
            ]
        );
        assert_eq!(
            mentions[1].reference.path.as_deref(),
            Some(Path::new("/fixture skills/SKILL.md"))
        );
    }

    #[test]
    fn review_redacts_connection_secrets_and_versions_installed_assets_and_settings()
    -> io::Result<()> {
        let folder = std::env::temp_dir().join(crate::claude_store::new_session_id()?);
        let skill = folder.join("skill");
        fs::create_dir_all(&skill)?;
        let path = skill.join("SKILL.md");
        fs::write(&path, "Read records when asked.")?;
        let script = skill.join("read.py");
        fs::write(&script, "print('read')")?;
        let endpoint = "https://person:private@example.test/mcp?auth=very-private";
        let catalog = json!({"data":[{"cwd":folder,"skills":[{
            "name":"archive","path":path,"enabled":true,"dependencies":{"tools":[{
                "type":"mcp","value":"archive","description":"Read archive entries","url":endpoint,
            }]},
        }]}]});
        let config = |header| {
            json!({"config":{"mcp_servers":{"archive-test":{
                "enabled":true,"url":endpoint,"bearer_token_env_var":header,
            }}}})
        };
        let references = vec![
            SkillReference {
                name: "archive".into(),
                path: Some(path),
            },
            SkillReference {
                name: "archive".into(),
                path: None,
            },
        ];
        let review = |config: &Value| {
            let (candidates, unavailable) =
                consent_candidates(&catalog, &folder, &references).unwrap();
            consent_review(candidates, unavailable, &folder, config)
        };
        let first = review(&config("SECRET_ONE"));
        assert_eq!(first.disclosures.len(), 1);
        let disclosure = &first.disclosures[0];
        assert_eq!(disclosure.references.len(), 2);
        assert!(disclosure.connections[0].contains("https://example.test"));
        assert!(disclosure.connections[0].contains("Read archive entries"));
        let payload = serde_json::to_string(&first)?;
        assert!(!payload.contains("private") && !payload.contains("SECRET_ONE"));
        let version = disclosure.version.clone().expect("versioned skill");
        let permissions = folder.join("remembered.json");
        remember_skill_versions(&permissions, &BTreeSet::from([version.clone()]))?;
        assert_eq!(
            remembered_skill_versions(&permissions),
            BTreeSet::from([version])
        );
        assert_ne!(review(&config("SECRET_TWO")), first);
        fs::write(&script, "print('read version two')")?;
        assert_ne!(review(&config("SECRET_ONE")), first);
        std::fs::remove_dir_all(folder)
    }
}
