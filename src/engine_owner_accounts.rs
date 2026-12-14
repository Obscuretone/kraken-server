use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderAccount {
    NotConfigured,
    Unavailable,
    SignedOut,
    ChatGpt,
    ApiKey,
    Configured,
    SignedIn,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct OwnerAccountStatus {
    pub codex: ProviderAccount,
    pub claude: ProviderAccount,
    pub codex_busy: bool,
    pub claude_busy: bool,
    pub codex_browser_open: bool,
    pub claude_browser_open: bool,
    pub can_cancel_codex: bool,
    pub can_cancel_claude: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum OwnerAccountChange {
    BeginCodexLogin,
    CancelCodexLogin { login: String },
    SignOutCodex,
    RestartCodex,
    ClaudeStatus,
    SignInClaude,
    CancelClaudeLogin { login: String },
    SignOutClaude,
}

impl OwnerAccountChange {
    pub(super) fn is_claude(&self) -> bool {
        matches!(self, Self::ClaudeStatus | Self::SignInClaude | Self::CancelClaudeLogin { .. } | Self::SignOutClaude)
    }

    pub(crate) fn cancellation(&self) -> Option<&str> {
        match self {
            Self::CancelCodexLogin { login } | Self::CancelClaudeLogin { login } => Some(login),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum AccountProgress {
    Working,
    Browser { url: String },
    Status { message: String, pending: bool },
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct OwnerAccountView {
    pub status: OwnerAccountStatus,
    pub codex: Option<AccountProgress>,
    pub claude: Option<AccountProgress>,
}

pub(super) struct OwnerAccounts {
    codex: ProviderAccount,
    claude: ProviderAccount,
    codex_job: Option<AccountJob>,
    claude_job: Option<AccountJob>,
    codex_browser_open: bool,
    claude_browser_open: bool,
}

struct AccountJob {
    request: String,
    progress: AccountProgress,
}

impl OwnerAccounts {
    pub(super) fn new(codex: bool, claude: bool) -> Self {
        let initial = |configured| if configured { ProviderAccount::Unavailable } else { ProviderAccount::NotConfigured };
        Self {
            codex: initial(codex),
            claude: initial(claude),
            codex_job: None,
            claude_job: None,
            codex_browser_open: false,
            claude_browser_open: false,
        }
    }

    pub(super) fn view(&self, codex_request: Option<&str>, claude_request: Option<&str>) -> OwnerAccountView {
        let codex = matching_progress(&self.codex_job, codex_request);
        let claude = matching_progress(&self.claude_job, claude_request);
        OwnerAccountView {
            status: OwnerAccountStatus {
                codex: self.codex,
                claude: self.claude,
                codex_busy: working(&self.codex_job),
                claude_busy: working(&self.claude_job),
                codex_browser_open: self.codex_browser_open,
                claude_browser_open: self.claude_browser_open,
                can_cancel_codex: self.codex_browser_open && codex.is_some(),
                can_cancel_claude: self.claude_browser_open && claude.is_some(),
            },
            codex,
            claude,
        }
    }

    fn start(&mut self, request: String, change: &OwnerAccountChange) -> Result<(), NativeSendError> {
        let (job, browser_open) = if change.is_claude() {
            (&mut self.claude_job, self.claude_browser_open)
        } else {
            (&mut self.codex_job, self.codex_browser_open)
        };
        if working(job) {
            return Err(NativeSendError::Busy);
        }
        if let Some(login) = change.cancellation() {
            let current = job.as_mut().filter(|current| browser_open && current.request == login)
                .ok_or(NativeSendError::InvalidInput)?;
            current.progress = AccountProgress::Working;
            return Ok(());
        }
        if browser_open {
            return Err(NativeSendError::Busy);
        }
        let available = match change {
            OwnerAccountChange::BeginCodexLogin => self.codex == ProviderAccount::SignedOut,
            OwnerAccountChange::SignOutCodex => matches!(self.codex, ProviderAccount::ChatGpt | ProviderAccount::ApiKey | ProviderAccount::Configured),
            OwnerAccountChange::RestartCodex => self.codex == ProviderAccount::Unavailable,
            OwnerAccountChange::ClaudeStatus | OwnerAccountChange::SignInClaude => self.claude != ProviderAccount::NotConfigured,
            OwnerAccountChange::SignOutClaude => matches!(self.claude, ProviderAccount::SignedIn | ProviderAccount::Unavailable),
            OwnerAccountChange::CancelCodexLogin { .. } | OwnerAccountChange::CancelClaudeLogin { .. } => unreachable!(),
        };
        if !available {
            return Err(NativeSendError::Unavailable);
        }
        *job = Some(AccountJob { request, progress: AccountProgress::Working });
        Ok(())
    }

    pub(super) fn notice(&mut self, claude: bool, message: &str, pending: bool) {
        let (job, browser_open) = if claude {
            (&mut self.claude_job, &mut self.claude_browser_open)
        } else {
            (&mut self.codex_job, &mut self.codex_browser_open)
        };
        if let Some(job) = job {
            *browser_open = pending;
            job.progress = AccountProgress::Status { message: message.into(), pending };
        }
    }

    pub(super) fn observe(&mut self, event: &Event) {
        match event {
            Event::Account { mode, .. } => {
                self.codex = match *mode {
                    "ChatGPT" => ProviderAccount::ChatGpt,
                    "API key" => ProviderAccount::ApiKey,
                    "Configured provider" => ProviderAccount::Configured,
                    "Signed out" => ProviderAccount::SignedOut,
                    _ => ProviderAccount::Unavailable,
                };
            }
            Event::CodexDown(_) if self.codex != ProviderAccount::NotConfigured => {
                self.codex = ProviderAccount::Unavailable;
                if working(&self.codex_job) || self.codex_browser_open {
                    self.notice(false, "Codex is unavailable.", false);
                }
            }
            Event::LoginUrl(url) => {
                if let Some(job) = &mut self.codex_job {
                    self.codex_browser_open = true;
                    job.progress = AccountProgress::Browser { url: url.clone() };
                }
            }
            Event::ClaudeAccount { signed_in: Some(signed_in), .. } => {
                self.claude = if *signed_in { ProviderAccount::SignedIn } else { ProviderAccount::SignedOut };
            }
            _ => {}
        }
    }
}

fn matching_progress(job: &Option<AccountJob>, request: Option<&str>) -> Option<AccountProgress> {
    let job = job.as_ref().filter(|job| Some(job.request.as_str()) == request)?;
    Some(job.progress.clone())
}

fn working(job: &Option<AccountJob>) -> bool {
    job.as_ref().is_some_and(|job| job.progress == AccountProgress::Working)
}

impl Session<'_> {
    pub(super) fn change_owner_account(
        &mut self,
        workspace: PathBuf,
        request: String,
        change: OwnerAccountChange,
    ) -> Result<(), NativeSendError> {
        if workspace != self.workspace {
            return Err(NativeSendError::WrongWorkspace);
        }
        let accounts = self.owner_accounts.as_mut().ok_or(NativeSendError::Unavailable)?;
        accounts.get_mut().start(request, &change)?;
        let claude = change.is_claude();
        let restart = change == OwnerAccountChange::RestartCodex;
        let action = match change {
            OwnerAccountChange::BeginCodexLogin => Action::BeginLogin,
            OwnerAccountChange::CancelCodexLogin { .. } => Action::CancelLogin,
            OwnerAccountChange::SignOutCodex => Action::Logout,
            OwnerAccountChange::RestartCodex => Action::RestartCodex,
            OwnerAccountChange::ClaudeStatus => Action::ClaudeAccount(ClaudeAccountChange::Status),
            OwnerAccountChange::SignInClaude | OwnerAccountChange::CancelClaudeLogin { .. } =>
                Action::ClaudeAccount(ClaudeAccountChange::SignIn),
            OwnerAccountChange::SignOutClaude => Action::ClaudeAccount(ClaudeAccountChange::SignOut),
        };
        let result = self.action(action);
        if result.is_err() {
            self.owner_account_notice(claude, "The provider could not complete the account request.", !claude && self.login.is_some());
            return Err(NativeSendError::Unavailable);
        }
        if restart && self.process.is_some() {
            self.owner_account_notice(false, "Restarting Codex…", false);
        }
        Ok(())
    }

    pub(super) fn owner_account_notice(&self, claude: bool, message: &str, pending: bool) {
        if let Some(accounts) = &self.owner_accounts {
            accounts.borrow_mut().notice(claude, message, pending);
        }
    }
}
