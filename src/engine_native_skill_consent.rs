//! Owner-verified explicit skill reviews for a native phone draft.
use super::*;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

const REVIEW_LIFETIME: Duration = Duration::from_secs(90);
const REVIEW_LIMIT: usize = 24;
const DRAFT_LIMIT: usize = 8192;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NativeSkillDraft {
    pub workspace: PathBuf,
    pub thread: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<PathBuf>,
    pub operation: NativeSkillOperation,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum NativeSkillOperation {
    Send {
        model: Option<String>,
        effort: Option<String>,
    },
    Queue {
        turn: String,
    },
    Steer {
        turn: String,
    },
}

impl NativeSkillDraft {
    pub(crate) fn valid(&self) -> bool {
        valid_id(&self.thread)
            && self.workspace.is_absolute()
            && !self.text.trim().is_empty()
            && self.text.len() <= DRAFT_LIMIT
            && self.attachments.len() <= ATTACHMENT_LIMIT
            && self.attachments.iter().all(|path| crate::desktop_bridge::attachment::is_stored(&self.workspace, path))
            && match &self.operation {
                NativeSkillOperation::Send { model, effort } => {
                    model.as_deref().is_none_or(valid_id) && effort.as_deref().is_none_or(valid_id)
                }
                NativeSkillOperation::Queue { turn } | NativeSkillOperation::Steer { turn } => {
                    valid_id(turn)
                }
            }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct NativeSkillReview {
    pub token: String,
    pub skills: Vec<NativeSkillQuestion>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct NativeSkillQuestion {
    pub id: usize,
    pub name: String,
    pub connections: Vec<String>,
    pub can_remember: bool,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NativeSkillChoice {
    AllowOnce,
    Remember,
    Skip,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NativeSkillAnswer {
    pub id: usize,
    pub choice: NativeSkillChoice,
}

pub type NativeSkillReviewReply = Sender<Result<Option<NativeSkillReview>, NativeSendError>>;

#[derive(Clone)]
pub(super) struct NativeSkillReviewRecord {
    fingerprint: [u8; 32],
    generation: u64,
    expires: Instant,
    account: Option<String>,
    review: SkillConsentReview,
    questions: Vec<NativeSkillQuestion>,
}

#[derive(Clone, Eq, Hash, PartialEq)]
pub(super) struct NativeSkillScope {
    viewer: String,
    workspace: PathBuf,
    thread: String,
}

impl NativeSkillScope {
    fn new(viewer: String, draft: &NativeSkillDraft) -> Self {
        Self {
            viewer,
            workspace: draft.workspace.clone(),
            thread: draft.thread.clone(),
        }
    }
}

pub(super) struct NativeSkillSlot {
    token: String,
    generation: u64,
    expires: Instant,
    record: Option<NativeSkillReviewRecord>,
}

#[derive(Clone)]
pub(super) enum NativeSkillRequest {
    Review {
        draft: NativeSkillDraft,
        scope: NativeSkillScope,
        token: String,
        reply: NativeSkillReviewReply,
    },
    Submit {
        draft: NativeSkillDraft,
        record: Box<NativeSkillReviewRecord>,
        id: String,
        answers: BTreeMap<usize, NativeSkillChoice>,
        reply: Sender<Result<(), NativeSendError>>,
    },
}

impl NativeSkillRequest {
    fn draft(&self) -> &NativeSkillDraft {
        match self {
            Self::Review { draft, .. } | Self::Submit { draft, .. } => draft,
        }
    }

    pub(super) fn reject(self, error: NativeSendError) {
        match self {
            Self::Review { reply, .. } => {
                let _ = reply.send(Err(error));
            }
            Self::Submit { reply, .. } => {
                let _ = reply.send(Err(error));
            }
        }
    }
}

impl Session<'_> {
    pub(super) fn review_native_skills(
        &mut self,
        draft: NativeSkillDraft,
        viewer: String,
        reply: NativeSkillReviewReply,
    ) -> io::Result<()> {
        self.expire_native_skill_reviews();
        let scope = NativeSkillScope::new(viewer, &draft);
        if !self.native_skill_reviews.contains_key(&scope)
            && self.native_skill_reviews.len() >= REVIEW_LIMIT
        {
            let _ = reply.send(Err(NativeSendError::Busy));
            return Ok(());
        }
        let token = claude_store::new_session_id()?;
        self.native_skill_reviews.insert(
            scope.clone(),
            NativeSkillSlot {
                token: token.clone(),
                generation: self.account_generation,
                expires: Instant::now() + REVIEW_LIFETIME,
                record: None,
            },
        );
        self.check_native_skill_scope(NativeSkillRequest::Review {
            draft,
            scope,
            token,
            reply,
        })
    }

    pub(super) fn submit_reviewed_native_skills(
        &mut self,
        draft: NativeSkillDraft,
        viewer: String,
        token: String,
        id: String,
        answers: Vec<NativeSkillAnswer>,
        reply: Sender<Result<(), NativeSendError>>,
    ) -> io::Result<()> {
        self.expire_native_skill_reviews();
        let scope = NativeSkillScope::new(viewer, &draft);
        let Some(record) = self
            .native_skill_reviews
            .get(&scope)
            .filter(|slot| slot.token == token)
            .and_then(|slot| slot.record.as_ref())
            .filter(|record| native_skill_draft_fingerprint(&draft) == Some(record.fingerprint))
        else {
            let _ = reply.send(Err(NativeSendError::SkillReviewExpired));
            return Ok(());
        };
        let choices: BTreeMap<_, _> = answers
            .iter()
            .map(|answer| (answer.id, answer.choice))
            .collect();
        if choices.len() != answers.len()
            || choices.len() != record.questions.len()
            || record
                .questions
                .iter()
                .any(|question| match choices.get(&question.id) {
                    Some(NativeSkillChoice::Remember) => !question.can_remember,
                    Some(_) => false,
                    None => true,
                })
        {
            let _ = reply.send(Err(NativeSendError::InvalidInput));
            return Ok(());
        }
        let record = self
            .native_skill_reviews
            .remove(&scope)
            .and_then(|slot| slot.record)
            .expect("matched native skill review");
        self.check_native_skill_scope(NativeSkillRequest::Submit {
            draft,
            record: Box::new(record),
            id,
            answers: choices,
            reply,
        })
    }

    pub(super) fn expire_native_skill_reviews(&mut self) {
        let now = Instant::now();
        self.native_skill_reviews.retain(|_, record| {
            record.expires > now && record.generation == self.account_generation
        });
    }

    pub(super) fn native_skill_review_deadline(&self) -> Option<Instant> {
        self.native_skill_reviews
            .values()
            .map(|slot| slot.expires)
            .min()
    }

    fn check_native_skill_scope(&mut self, read: NativeSkillRequest) -> io::Result<()> {
        let draft = read.draft();
        if !draft.valid() || !self.allows_native_workspace(&draft.workspace) {
            read.reject(NativeSendError::WrongWorkspace);
            return Ok(());
        }
        if claude_store::is_thread(&draft.thread) {
            read.reject(NativeSendError::WrongProvider);
            return Ok(());
        }
        if let Some(workspace) = self.native_draft_workspace(&draft.thread) {
            if workspace != draft.workspace {
                read.reject(NativeSendError::WrongWorkspace);
                return Ok(());
            }
            return self.read_native_skill_catalog(read);
        }
        let params = json!({"threadId":draft.thread,"includeTurns":false});
        self.request(
            Pending::NativeSkillScope(Box::new(read)),
            "thread/read",
            params,
        )
    }

    pub(super) fn native_skill_scope_response(
        &mut self,
        read: NativeSkillRequest,
        value: &Value,
    ) -> io::Result<()> {
        let draft = read.draft();
        let row = &value["thread"];
        if row["id"].as_str() != Some(&draft.thread)
            || row["ephemeral"].as_bool() != Some(false)
            || !row["cwd"]
                .as_str()
                .is_some_and(|cwd| native_workspace_matches(Path::new(cwd), &draft.workspace))
        {
            read.reject(NativeSendError::WrongWorkspace);
            return Ok(());
        }
        if matches!(draft.operation, NativeSkillOperation::Send { .. })
            && row["status"]["type"] == "active"
        {
            read.reject(NativeSendError::Busy);
            return Ok(());
        }
        self.read_native_skill_catalog(read)
    }

    fn native_skill_draft_current(&self, read: &NativeSkillRequest) -> Result<(), NativeSendError> {
        let now = Instant::now();
        let current = match read {
            NativeSkillRequest::Review { scope, token, .. } => {
                self.native_skill_reviews.get(scope).is_some_and(|slot| {
                    slot.token == *token
                        && slot.generation == self.account_generation
                        && slot.expires > now
                })
            }
            NativeSkillRequest::Submit { record, .. } => {
                record.generation == self.account_generation && record.expires > now
            }
        };
        if !current || self.process.is_none() {
            return Err(NativeSendError::SkillReviewExpired);
        }
        let draft = read.draft();
        if !self.allows_native_workspace(&draft.workspace) {
            return Err(NativeSendError::WrongWorkspace);
        }
        match &draft.operation {
            NativeSkillOperation::Send { .. } if !self.codex_turn_claimed(&draft.thread) => Ok(()),
            NativeSkillOperation::Queue { turn } | NativeSkillOperation::Steer { turn } => {
                let view = self.native_view(&draft.thread, &draft.workspace)?;
                if view.turn_id.as_deref() == Some(turn) {
                    Ok(())
                } else {
                    Err(NativeSendError::Busy)
                }
            }
            _ => Err(NativeSendError::Busy),
        }
    }

    fn read_native_skill_catalog(&mut self, read: NativeSkillRequest) -> io::Result<()> {
        if let Err(error) = self.native_skill_draft_current(&read) {
            read.reject(error);
            return Ok(());
        }
        let draft = read.draft();
        let references: BTreeSet<_> = skill_mentions(&draft.text)
            .into_iter()
            .map(|mention| mention.reference)
            .collect();
        if references.is_empty() {
            if let NativeSkillRequest::Review { scope, reply, .. } = read {
                self.native_skill_reviews.remove(&scope);
                let _ = reply.send(Ok(None));
            } else {
                read.reject(NativeSendError::SkillReviewExpired);
            }
            return Ok(());
        }
        self.start_native_skill_consent(
            draft.workspace.clone(),
            references.into_iter().collect(),
            read,
        )
    }

    pub(super) fn native_skill_consent_checked(
        &mut self,
        read: NativeSkillRequest,
        review: Result<SkillConsentReview, String>,
    ) -> io::Result<()> {
        let Ok(review) = review else {
            read.reject(NativeSendError::SkillReviewExpired);
            return Ok(());
        };
        self.request(
            Pending::NativeSkillAccount(Box::new(read), review),
            "accountSession/list",
            json!({"refreshWorkspaceMetadata":false}),
        )
    }

    pub(super) fn native_skill_account_response(
        &mut self,
        read: NativeSkillRequest,
        review: SkillConsentReview,
        account: &Value,
    ) -> io::Result<()> {
        if let Err(error) = self.native_skill_draft_current(&read) {
            read.reject(error);
            return Ok(());
        }
        let account = engine_schedules::account_fingerprint(account);
        // Only the workspace owner enables this operation; its private socket state supplies the grant path.
        let grants_file = self
            .replies
            .0
            .as_ref()
            .map(|file| file.with_extension("phone-skill-consent.json"));
        match read {
            NativeSkillRequest::Review {
                draft,
                scope,
                token,
                reply,
            } => {
                let remembered = grants_file
                    .as_deref()
                    .map(remembered_skill_versions)
                    .unwrap_or_default();
                let skills: Vec<_> = review
                    .disclosures
                    .iter()
                    .enumerate()
                    .filter_map(|(id, disclosure)| {
                        let grant =
                            native_skill_grant(account.as_deref(), disclosure.version.as_deref());
                        if grant
                            .as_ref()
                            .is_some_and(|version| remembered.contains(version))
                        {
                            return None;
                        }
                        Some(NativeSkillQuestion {
                            id,
                            name: disclosure.name.clone(),
                            connections: disclosure.connections.clone(),
                            can_remember: grants_file.is_some() && grant.is_some(),
                        })
                    })
                    .collect();
                let Some(fingerprint) = native_skill_draft_fingerprint(&draft) else {
                    let _ = reply.send(Err(NativeSendError::InvalidInput));
                    return Ok(());
                };
                let slot = self
                    .native_skill_reviews
                    .get_mut(&scope)
                    .expect("current review slot");
                slot.record = Some(NativeSkillReviewRecord {
                    fingerprint,
                    generation: slot.generation,
                    expires: slot.expires,
                    account,
                    review,
                    questions: skills.clone(),
                });
                let _ = reply.send(Ok(Some(NativeSkillReview { token, skills })));
                Ok(())
            }
            NativeSkillRequest::Submit {
                draft,
                record,
                id,
                answers,
                reply,
            } => {
                let reply = NativeSendReply::turn(reply);
                if record.account != account || record.review != review {
                    reply.finish(Err(NativeSendError::SkillReviewExpired));
                    return Ok(());
                }
                let remembered = grants_file
                    .as_deref()
                    .map(remembered_skill_versions)
                    .unwrap_or_default();
                let mut skipped: BTreeSet<_> = review.unavailable.into_iter().collect();
                let mut persist = BTreeSet::new();
                for (index, disclosure) in review.disclosures.into_iter().enumerate() {
                    let grant =
                        native_skill_grant(account.as_deref(), disclosure.version.as_deref());
                    match answers.get(&index) {
                        Some(NativeSkillChoice::Skip) => skipped.extend(disclosure.references),
                        Some(NativeSkillChoice::AllowOnce) => (),
                        Some(NativeSkillChoice::Remember)
                            if grant.is_some() && grants_file.is_some() =>
                        {
                            persist.extend(grant)
                        }
                        None if grant
                            .as_ref()
                            .is_some_and(|version| remembered.contains(version)) =>
                        {
                            ()
                        }
                        _ => {
                            reply.finish(Err(NativeSendError::SkillReviewExpired));
                            return Ok(());
                        }
                    }
                }
                let NativeSkillDraft {
                    workspace,
                    thread,
                    mut text,
                    attachments,
                    operation,
                } = draft;
                for mention in skill_mentions(&text).into_iter().rev() {
                    if skipped.contains(&mention.reference) {
                        text.replace_range(mention.span, " ");
                    }
                }
                if text.trim().is_empty() && attachments.is_empty() {
                    reply.finish(Err(NativeSendError::InvalidInput));
                    return Ok(());
                }
                if !persist.is_empty()
                    && let Some(file) = grants_file
                    && remember_skill_versions(&file, &persist).is_err()
                {
                    reply.finish(Err(NativeSendError::Unavailable));
                    return Ok(());
                }
                let prompt = Prompt { text, attachments };
                match operation {
                    NativeSkillOperation::Send { model, effort } => self.send_to_thread(
                        thread,
                        workspace,
                        prompt,
                        TurnOptions {
                            model,
                            effort,
                            service_tier: None,
                        },
                        reply,
                    ),
                    NativeSkillOperation::Queue { turn } => self.followup_native_thread(
                        thread,
                        &workspace,
                        &turn,
                        prompt,
                        Followup::Queue,
                        id,
                        reply,
                    ),
                    NativeSkillOperation::Steer { turn } => self.followup_native_thread(
                        thread,
                        &workspace,
                        &turn,
                        prompt,
                        Followup::Steer,
                        id,
                        reply,
                    ),
                }
            }
        }
    }
}

fn native_skill_grant(account: Option<&str>, version: Option<&str>) -> Option<String> {
    Some(format!(
        "{:x}",
        Sha256::digest(format!("{}\0{}", account?, version?))
    ))
}

fn native_skill_draft_fingerprint(draft: &NativeSkillDraft) -> Option<[u8; 32]> {
    Some(Sha256::digest(serde_json::to_vec(draft).ok()?).into())
}
