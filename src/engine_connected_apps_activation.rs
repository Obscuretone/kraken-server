use super::*;

const REVIEW_TTL: Duration = Duration::from_secs(90);
const REVIEW_LIMIT: usize = 16;
const UNAVAILABLE: &str = "Codex could not confirm that this app can be changed in the profile.";
const STALE: &str = "The app or Codex profile changed. Review the app again before saving.";
const WRITE_UNKNOWN: &str =
    "Codex could not confirm the write. Reopen Connected Apps to check the profile.";
const SAVED_UNVERIFIED: &str =
    "Codex saved the profile setting. The effective app state could not be confirmed.";

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum AppActivationCommand {
    Review { id: String },
    Apply { review: String },
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AppActivationView {
    Review {
        token: String,
        id: String,
        name: String,
        enable: bool,
    },
    Applied {
        name: String,
        profile: AppRuntimeState,
        chat: Option<AppRuntimeState>,
    },
}

#[derive(Clone, Eq, PartialEq)]
pub(in crate::engine) struct AppProfile {
    file: PathBuf,
    version: String,
    local_enabled: Option<bool>,
    effective_enabled: Option<bool>,
}

#[derive(Clone)]
pub(in crate::engine) struct AppActivationReview {
    id: String,
    scope: AppInventoryScope,
    generation: u64,
    view: u64,
    attached: bool,
    expires: Instant,
    name: String,
    runtime: AppRuntimeState,
    config: AppProfile,
}

#[derive(Clone)]
pub(in crate::engine) enum ActivationWork {
    Review(String),
    Apply(AppActivationReview),
}

impl ActivationWork {
    fn id(&self) -> &str {
        match self {
            Self::Review(id) => id,
            Self::Apply(review) => &review.id,
        }
    }
}

#[derive(Clone)]
pub(in crate::engine) enum AppActivationStep {
    Policy(ActivationWork),
    Config(ActivationWork, bool),
    Runtime(ActivationWork, AppProfile),
    Write(AppActivationReview),
    VerifyConfig(AppActivationReview, String),
    VerifyProfile(AppActivationReview),
    VerifyChat(AppActivationReview, AppRuntimeState),
}

impl AppActivationStep {
    pub(super) fn failure_message(&self) -> &'static str {
        match self {
            Self::Write(_) => WRITE_UNKNOWN,
            Self::VerifyConfig(..) | Self::VerifyProfile(_) | Self::VerifyChat(..) => {
                SAVED_UNVERIFIED
            }
            _ => UNAVAILABLE,
        }
    }

    pub(super) fn scope_changed_message(&self) -> &'static str {
        match self {
            Self::Write(_) => WRITE_UNKNOWN,
            Self::VerifyConfig(..) | Self::VerifyProfile(_) | Self::VerifyChat(..) => {
                SAVED_UNVERIFIED
            }
            _ => SCOPE_CHANGED,
        }
    }
}

impl Session<'_> {
    pub(super) fn start_app_activation(&mut self, read: AppInventoryRequest) -> io::Result<()> {
        let now = Instant::now();
        self.app_reviews.retain(|_, review| {
            review.expires > now && review.generation == self.account_generation
        });
        let work = match &read.query.activation {
            Some(AppActivationCommand::Review { id }) if valid_app_id(id) && id != "_default" => {
                if self.app_reviews.len() >= REVIEW_LIMIT {
                    return self.finish_app_inventory(
                        read,
                        Err("Close outstanding app reviews or wait for them to expire.".into()),
                    );
                }
                ActivationWork::Review(id.clone())
            }
            Some(AppActivationCommand::Apply { review }) if claude_store::is_uuid(review) => {
                let Some(checked) = self.app_reviews.get(review).filter(|checked| {
                    checked.scope == read.scope
                        && checked.generation == read.generation
                        && checked.attached == read.reply.is_some()
                        && (checked.attached || checked.view == read.view)
                }) else {
                    return self.finish_app_inventory(read, Err(STALE.into()));
                };
                let work = ActivationWork::Apply(checked.clone());
                self.app_reviews.remove(review);
                work
            }
            _ => return self.finish_app_inventory(read, Err(UNAVAILABLE.into())),
        };
        self.request_app_activation(
            read,
            AppActivationStep::Policy(work),
            "configRequirements/read",
            json!({}),
        )
    }

    fn request_app_activation(
        &mut self,
        read: AppInventoryRequest,
        step: AppActivationStep,
        method: &str,
        params: Value,
    ) -> io::Result<()> {
        self.request(
            Pending::ConnectedApps(read, AppInventoryStep::Activation(step)),
            method,
            params,
        )
    }

    pub(super) fn app_activation_response(
        &mut self,
        read: AppInventoryRequest,
        step: AppActivationStep,
        value: &Value,
    ) -> io::Result<()> {
        match step {
            AppActivationStep::Policy(work) => match app_policy(value) {
                Ok(managed) => self.request_app_activation(
                    read,
                    AppActivationStep::Config(work, managed),
                    "config/read",
                    json!({"includeLayers":true}),
                ),
                Err(error) => self.finish_app_inventory(read, Err(error.into())),
            },
            AppActivationStep::Config(work, managed) => {
                if !managed
                    && value
                        .pointer("/config/features/apps")
                        .and_then(Value::as_bool)
                        == Some(false)
                {
                    return self.finish_app_inventory(
                        read,
                        Err("Apps are disabled in the Codex profile.".into()),
                    );
                }
                if is_pinned(value, work.id()) {
                    return self.finish_app_inventory(
                        read,
                        Err("Codex policy controls this app's enabled setting.".into()),
                    );
                }
                let Some(config) = profile_config(value, work.id(), None) else {
                    return self.finish_app_inventory(read, Err(UNAVAILABLE.into()));
                };
                if let ActivationWork::Apply(review) = &work
                    && config != review.config
                {
                    return self.finish_app_inventory(read, Err(STALE.into()));
                }
                self.request_app_activation(
                    read,
                    AppActivationStep::Runtime(work, config),
                    "app/installed",
                    json!({"forceRefresh":false}),
                )
            }
            AppActivationStep::Runtime(work, config) => {
                let Some((name, runtime)) = target_runtime(value, work.id()) else {
                    return self.finish_app_inventory(
                        read,
                        Err(
                            "Codex did not confirm this app in the installed profile runtime."
                                .into(),
                        ),
                    );
                };
                if config
                    .effective_enabled
                    .is_some_and(|enabled| enabled != runtime.enabled)
                {
                    return self.finish_app_inventory(read, Err("The profile setting and installed runtime disagree. Reopen Connected Apps before changing this app.".into()));
                }
                match work {
                    ActivationWork::Review(id) => {
                        let Ok(token) = claude_store::new_session_id() else {
                            return self.finish_app_inventory(read, Err(UNAVAILABLE.into()));
                        };
                        if self.app_reviews.len() >= REVIEW_LIMIT {
                            return self.finish_app_inventory(
                                read,
                                Err("Close outstanding app reviews or wait for them to expire."
                                    .into()),
                            );
                        }
                        let enable = !runtime.enabled;
                        self.app_reviews.insert(
                            token.clone(),
                            AppActivationReview {
                                id: id.clone(),
                                scope: read.scope.clone(),
                                generation: read.generation,
                                view: read.view,
                                attached: read.reply.is_some(),
                                expires: Instant::now() + REVIEW_TTL,
                                name: name.clone(),
                                runtime,
                                config,
                            },
                        );
                        self.finish_app_inventory(
                            read,
                            Ok(activation_view(AppActivationView::Review {
                                token,
                                id,
                                name,
                                enable,
                            })),
                        )
                    }
                    ActivationWork::Apply(review) => {
                        if review.expires <= Instant::now()
                            || review.name != name
                            || review.runtime != runtime
                        {
                            return self.finish_app_inventory(read, Err(STALE.into()));
                        }
                        let key = app_config_key(&review.id);
                        let args = json!({
                            "edits":[{"keyPath":key,"value":!review.runtime.enabled,"mergeStrategy":"replace"}],
                            "expectedVersion":review.config.version, "filePath":review.config.file,
                            "reloadUserConfig":true,
                        });
                        self.request_app_activation(
                            read,
                            AppActivationStep::Write(review),
                            "config/batchWrite",
                            args,
                        )
                    }
                }
            }
            AppActivationStep::Write(review) => {
                if value["status"].as_str() == Some("okOverridden") {
                    return self.finish_app_inventory(read, Err("Codex saved the profile setting. A higher-priority setting overrides it.".into()));
                }
                let Some(version) = value["version"]
                    .as_str()
                    .filter(|value| valid_version(value))
                else {
                    return self.finish_app_inventory(read, Err(WRITE_UNKNOWN.into()));
                };
                if value["status"].as_str() != Some("ok")
                    || value["filePath"].as_str().map(Path::new)
                        != Some(review.config.file.as_path())
                {
                    return self.finish_app_inventory(read, Err(WRITE_UNKNOWN.into()));
                }
                self.request_app_activation(
                    read,
                    AppActivationStep::VerifyConfig(review, version.into()),
                    "config/read",
                    json!({"includeLayers":true}),
                )
            }
            AppActivationStep::VerifyConfig(review, version) => {
                let requested = !review.runtime.enabled;
                let confirmed = profile_config(value, &review.id, Some(&review.config.file))
                    .is_some_and(|profile| {
                        profile.version == version
                            && profile.local_enabled == Some(requested)
                            && profile.effective_enabled == Some(requested)
                    });
                if !confirmed {
                    return self.finish_app_inventory(read, Err(SAVED_UNVERIFIED.into()));
                }
                self.request_app_activation(
                    read,
                    AppActivationStep::VerifyProfile(review),
                    "app/installed",
                    json!({"forceRefresh":true}),
                )
            }
            AppActivationStep::VerifyProfile(review) => {
                let Some((_, profile)) = target_runtime(value, &review.id)
                    .filter(|(_, runtime)| runtime.enabled != review.runtime.enabled)
                else {
                    return self.finish_app_inventory(read, Err(SAVED_UNVERIFIED.into()));
                };
                if let Some(thread) = &read.scope.thread {
                    let params = json!({"threadId":thread,"forceRefresh":true});
                    return self.request_app_activation(
                        read,
                        AppActivationStep::VerifyChat(review, profile),
                        "app/installed",
                        params,
                    );
                }
                self.finish_app_inventory(
                    read,
                    Ok(activation_view(AppActivationView::Applied {
                        name: review.name,
                        profile,
                        chat: None,
                    })),
                )
            }
            AppActivationStep::VerifyChat(review, profile) => {
                let chat = target_runtime(value, &review.id).map(|(_, runtime)| runtime);
                self.finish_app_inventory(
                    read,
                    Ok(activation_view(AppActivationView::Applied {
                        name: review.name,
                        profile,
                        chat,
                    })),
                )
            }
        }
    }
}

fn activation_view(activation: AppActivationView) -> AppInventory {
    AppInventory {
        apps: Vec::new(),
        directory_available: false,
        runtime_available: false,
        next_cursor: None,
        needs_load: false,
        notice: None,
        activation: Some(activation),
        account: None,
    }
}

fn app_config_key(id: &str) -> String {
    format!("apps.{}.enabled", Value::String(id.to_owned()))
}

fn valid_version(version: &str) -> bool {
    !version.is_empty() && version.len() <= 256 && !version.chars().any(char::is_control)
}

fn target_runtime(value: &Value, id: &str) -> Option<(String, AppRuntimeState)> {
    parse_runtime(value)?.remove(id)
}

pub(super) fn app_policy(value: &Value) -> Result<bool, &'static str> {
    const UNKNOWN: &str = "Codex could not confirm the app policy.";
    let requirements = value.get("requirements").ok_or(UNKNOWN)?;
    if !requirements.is_null() && !requirements.is_object() {
        return Err(UNKNOWN);
    }
    let features = &requirements["featureRequirements"];
    if !features.is_null() && !features.is_object() {
        return Err(UNKNOWN);
    }
    match &features["apps"] {
        Value::Bool(false) => Err("Managed Codex policy disables apps."),
        Value::Bool(true) => Ok(true),
        Value::Null => Ok(false),
        _ => Err(UNKNOWN),
    }
}

fn is_pinned(value: &Value, id: &str) -> bool {
    let plain = format!("apps.{id}.enabled");
    let quoted = app_config_key(id);
    [plain.as_str(), quoted.as_str()].into_iter().any(|key| {
        matches!(
            value["origins"][key]["name"]["type"].as_str(),
            Some(
                "mdm"
                    | "legacyManagedConfigTomlFromFile"
                    | "legacyManagedConfigTomlFromMdm"
                    | "sessionFlags"
            )
        )
    })
}

fn profile_config(value: &Value, id: &str, file: Option<&Path>) -> Option<AppProfile> {
    let layer = value["layers"].as_array()?.iter().find(|layer| {
        layer["name"]["type"].as_str() == Some("user")
            && layer["disabledReason"].is_null()
            && file.is_none_or(|file| layer["name"]["file"].as_str().map(Path::new) == Some(file))
    })?;
    let path = Path::new(layer["name"]["file"].as_str()?);
    if !path.is_absolute() {
        return None;
    }
    let version = layer["version"]
        .as_str()
        .filter(|version| valid_version(version))?;
    let effective = value["config"].as_object()?.get("apps");
    Some(AppProfile {
        file: path.to_owned(),
        version: version.into(),
        local_enabled: layer["config"]["apps"][id]["enabled"].as_bool(),
        effective_enabled: effective.and_then(|apps| {
            apps[id]["enabled"]
                .as_bool()
                .or_else(|| apps["_default"]["enabled"].as_bool())
        }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn activation_quotes_the_app_id_as_one_config_key_segment() {
        assert_eq!(
            app_config_key("notes.v2\"local"),
            r#"apps."notes.v2\"local".enabled"#
        );
    }

    #[test]
    fn app_activation_requires_a_user_layer_and_an_authoritative_policy_reply() {
        let config = json!({
            "config": {"apps":{"archive":{"enabled":false}}},
            "layers":[
                {"name":{"type":"project","dotCodexFolder":"/fixture/.codex"},"version":"workspace"},
                {"name":{"type":"user","file":"/profile/config.toml"},"version":"profile",
                 "config":{"apps":{"archive":{"enabled":false}}}}
            ]
        });
        let profile =
            profile_config(&config, "archive", Some(Path::new("/profile/config.toml"))).unwrap();
        assert_eq!(profile.version, "profile");
        assert_eq!(profile.local_enabled, Some(false));
        assert_eq!(profile.effective_enabled, Some(false));
        assert!(
            profile_config(
                &config,
                "archive",
                Some(Path::new("/fixture/.codex/config.toml"))
            )
            .is_none()
        );
        assert!(app_policy(&json!({})).is_err());
        assert!(
            app_policy(&json!({"requirements":{"featureRequirements":{"apps":false}}})).is_err()
        );
        assert_eq!(app_policy(&json!({"requirements":null})), Ok(false));
        assert!(is_pinned(
            &json!({"origins":{"apps.archive.enabled":{"name":{"type":"mdm"}}}}),
            "archive"
        ));
    }
}
