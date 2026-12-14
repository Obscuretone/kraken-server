use super::*;
use std::fs::{self, OpenOptions};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct PermissionProfile {
    pub id: String,
    pub allowed: bool,
    pub description: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ChatPermissionsResult {
    Profiles { profiles: Vec<PermissionProfile> },
    Applied { profile: String },
}

#[derive(Clone)]
pub(super) struct ChatPermissionsRequest {
    pub(super) workspace: PathBuf,
    pub(super) thread: String,
    pub(super) profile: Option<String>,
    pub(super) reply: Option<Sender<Result<ChatPermissionsResult, NativeSendError>>>,
    pub(super) generation: u64,
}

pub(super) enum ProfileStep {
    Catalog,
    Read,
    Resume,
    Apply,
}

impl Session<'_> {
    pub(super) fn chat_permissions(&mut self, request: ChatPermissionsRequest) -> io::Result<()> {
        let invalid = if !valid_id(&request.thread)
            || request.profile.as_deref().is_some_and(|id| !valid_id(id))
        {
            Some(NativeSendError::InvalidInput)
        } else if claude_store::is_thread(&request.thread) {
            Some(NativeSendError::WrongProvider)
        } else if !native_workspace_matches(&request.workspace, &request.workspace)
            || request.reply.is_some() && request.workspace != self.workspace
        {
            Some(NativeSendError::WrongWorkspace)
        } else {
            None
        };
        if let Some(error) = invalid {
            return self.finish_chat_permissions(request, Err(error));
        }
        if request.profile.is_some() && !self.profile_path(&request.thread).is_some_and(|path| {
            fs::DirBuilder::new().recursive(true).mode(0o700).create(path.parent().unwrap()).is_ok()
        }) {
            return self.finish_chat_permissions(request, Err(NativeSendError::Unavailable));
        }
        let params = json!({"cwd":request.workspace});
        self.request(Pending::ChatPermissions(request, ProfileStep::Catalog), "permissionProfile/list", params)
    }

    pub(super) fn chat_permissions_reply(
        &mut self,
        request: ChatPermissionsRequest,
        step: ProfileStep,
        value: &Value,
    ) -> io::Result<()> {
        if request.generation != self.account_generation {
            return self.finish_chat_permissions(request, Err(NativeSendError::Unavailable));
        }
        if let ProfileStep::Apply = step {
            let result = request.profile.as_ref().filter(|_| value.is_object()).and_then(|profile| {
                crate::projects::write_private(&self.profile_path(&request.thread)?, profile.as_bytes()).ok()?;
                Some(ChatPermissionsResult::Applied { profile: profile.clone() })
            }).ok_or(NativeSendError::Unavailable);
            return self.finish_chat_permissions(request, result);
        }
        if matches!(step, ProfileStep::Catalog) && request.profile.is_none() {
            let result = permission_profiles(value)
                .map(|profiles| ChatPermissionsResult::Profiles { profiles });
            return self.finish_chat_permissions(request, result);
        }
        let thread = request.thread.as_str();
        let view = match self.native_view(thread, &request.workspace) {
            Ok(view) => view,
            Err(error) => return self.finish_chat_permissions(request, Err(error)),
        };
        if view.running || view.queue.is_some_and(|queue| !queue.items.is_empty())
            || self.codex_turn_claimed(thread) || self.goal_workspaces.contains_key(thread)
            || self.scheduled.as_ref().is_some_and(|job| job.owns_thread(thread))
            || self.approval_for_thread(thread).is_some()
        {
            return self.finish_chat_permissions(request, Err(NativeSendError::Busy));
        }
        if matches!(step, ProfileStep::Catalog) {
            let profiles = match permission_profiles(value) {
                Ok(profiles) => profiles,
                Err(error) => return self.finish_chat_permissions(request, Err(error)),
            };
            if !profiles.iter().any(|profile| profile.allowed && Some(&profile.id) == request.profile.as_ref()) {
                return self.finish_chat_permissions(request, Err(NativeSendError::InvalidInput));
            }
            if self.native_draft_workspace(thread) != Some(request.workspace.as_path()) {
                let params = json!({"threadId":thread,"includeTurns":false});
                return self.request(Pending::ChatPermissions(request, ProfileStep::Read), "thread/read", params);
            }
        } else {
            let row = &value["thread"];
            let cwd = row["cwd"].as_str().or_else(|| value["cwd"].as_str());
            if row["id"].as_str() != Some(thread) || row["ephemeral"] != false
                || !cwd.is_some_and(|cwd| native_workspace_matches(Path::new(cwd), &request.workspace))
            {
                return self.finish_chat_permissions(request, Err(NativeSendError::WrongWorkspace));
            }
            if row["status"]["type"] == "active" {
                return self.finish_chat_permissions(request, Err(NativeSendError::Busy));
            }
            if matches!(step, ProfileStep::Resume)
                && value["activePermissionProfile"]["id"].as_str() != request.profile.as_deref()
            {
                return self.finish_chat_permissions(request, Err(NativeSendError::Unavailable));
            }
            if matches!(step, ProfileStep::Read) && self.thread.as_deref() != Some(thread) {
                let params = json!({"threadId":thread,"excludeTurns":true,"approvalPolicy":"on-request","permissions":request.profile});
                return self.request(Pending::ChatPermissions(request, ProfileStep::Resume), "thread/resume", params);
            }
        }
        let params = json!({"threadId":thread,"permissions":request.profile});
        self.request(Pending::ChatPermissions(request, ProfileStep::Apply), "thread/settings/update", params)
    }

    pub(super) fn resume_params(&self, thread: &str) -> io::Result<Value> {
        let mut params = json!({"threadId":thread,"excludeTurns":true,"approvalPolicy":"on-request"});
        // App Server's legacy sandbox argument replaces a persisted named profile on first resume.
        if let Some(profile) = self.saved_profile(thread)? {
            params["permissions"] = json!(profile);
        } else {
            params["sandbox"] = json!("workspace-write");
        }
        Ok(params)
    }

    pub(super) fn resume_kept_profile(&self, thread: &str, result: &Value) -> bool {
        self.saved_profile(thread).is_ok_and(|profile| {
            profile.is_none() || result["activePermissionProfile"]["id"].as_str() == profile.as_deref()
        })
    }

    pub(super) fn inherit_edit_fork_profile(&self, source: &str, fork: &str, result: &Value) -> io::Result<()> {
        let Some(profile) = self.saved_profile(source)? else { return Ok(()) };
        if result["activePermissionProfile"]["id"].as_str() != Some(profile.as_str()) {
            return Err(io::Error::other("Codex did not set the source permission profile on the fork."));
        }
        let path = self.profile_path(fork).ok_or_else(|| io::Error::other("Invalid fork permission profile path."))?;
        std::fs::create_dir_all(path.parent().expect("profile directory"))?;
        crate::projects::write_private(&path, profile.as_bytes())
    }

    fn saved_profile(&self, thread: &str) -> io::Result<Option<String>> {
        let Some(path) = self.profile_path(thread) else { return Ok(None) };
        let file = OpenOptions::new().read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path);
        let file = match file {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let mut id = String::new();
        if file.metadata()?.is_file() {
            file.take(129).read_to_string(&mut id)?;
        }
        valid_id(&id).then_some(Some(id)).ok_or_else(|| io::Error::other("Invalid saved permission profile"))
    }

    fn profile_path(&self, thread: &str) -> Option<PathBuf> {
        if !valid_id(thread) || !thread.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte)) {
            return None;
        }
        Some(self.replies.0.as_ref()?.join(thread).join("permission-profile"))
    }

    pub(super) fn finish_chat_permissions(
        &self,
        request: ChatPermissionsRequest,
        result: Result<ChatPermissionsResult, NativeSendError>,
    ) -> io::Result<()> {
        if let Some(reply) = request.reply {
            let _ = reply.send(result);
            return Ok(());
        }
        self.event(Event::ChatPermissions { workspace: request.workspace, thread: request.thread, result })
    }
}

fn permission_profiles(value: &Value) -> Result<Vec<PermissionProfile>, NativeSendError> {
    // Without a limit, App Server returns the full catalog in one response.
    if !value["nextCursor"].is_null() {
        return Err(NativeSendError::Unavailable);
    }
    let mut seen = HashSet::new();
    value["data"].as_array().ok_or(NativeSendError::Unavailable)?.iter().map(|item| {
        let id = item["id"].as_str().filter(|id| valid_id(id) && seen.insert(*id))
            .ok_or(NativeSendError::Unavailable)?;
        let allowed = item["allowed"].as_bool().ok_or(NativeSendError::Unavailable)?;
        let description = item["description"].as_str().map(|text| clean(text, 240));
        Ok(PermissionProfile { id: id.to_owned(), allowed, description })
    }).collect()
}
