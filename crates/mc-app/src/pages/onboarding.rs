//! First-run onboarding wizard — three skippable steps whose completion is
//! persisted server-side (AC-M1-08).
//!
//! The shell opens this page when `GET /api/onboarding` reports
//! `{completed:false, skipped:false}`; [`Onboarding::auto_open`] is the one
//! predicate it needs. The page owns its own [`Message`] type and reports what
//! the shell must do through [`WizardEvent`] — it never reaches into
//! `crate::app`, so the page seam stays one-directional.
//!
//! Steps, each skippable on its own:
//!
//! 1. 个人档案 — `PUT /api/profile` (display name, aliases, owned addresses and
//!    the IANA zone that anchors time resolution),
//! 2. 邮箱账号 — `POST /api/accounts` (receive protocol, address and a
//!    write-only password / app password),
//! 3. LLM 供应商 — `POST /api/llm/test` then `POST /api/llm/configs`.
//!
//! The wizard persists exactly two flags besides the step data itself:
//! `PUT /api/onboarding {completed:true}` when the last step is submitted (or
//! skipped), and `{skipped:true}` for 跳过向导. The password and API-key fields
//! are write-only: they render `secure(true)`, are cleared after a successful
//! save and are never rendered back (AC-M1-18).

#![allow(dead_code)] // staged DI: the shell integration lane consumes this page from app.rs.

use std::collections::BTreeMap;
use std::fmt;

use iced::widget::{
    button, checkbox, column, container, pick_list, row, scrollable, space, text, text_input,
};
use iced::{Element, Length, Task};
use mc_shared::api::{
    AccountView, CreateAccountInput, DiscoverAccountInput, DiscoverAccountResponse, LlmConfigInput,
    LlmConfigView, LlmTestInput, LlmTestResponse, UpdateOnboardingInput, UpsertProfileInput,
};
use mc_shared::domain::{InitState, LlmProtocol, MailAuthMode, MailProvider, UserProfile};
use serde::Deserialize;

use crate::net::ApiClient;
use crate::theme::{self, Severity};

/// IANA zone used when the user leaves the field blank (contract §3.2).
pub const DEFAULT_TIMEZONE: &str = "Asia/Shanghai";
/// IMAPS port seeded for a new IMAP account.
pub const DEFAULT_IMAP_PORT: &str = "993";
/// IMAP STARTTLS port used when implicit TLS is off.
pub const DEFAULT_IMAP_STARTTLS_PORT: &str = "143";
/// POP3S port seeded for a new POP3 account.
pub const DEFAULT_POP3_PORT: &str = "995";
/// POP3 STARTTLS port used when implicit TLS is off.
pub const DEFAULT_POP3_STARTTLS_PORT: &str = "110";
/// Graph authority tenant when the user leaves the field blank.
pub const DEFAULT_GRAPH_TENANT: &str = "common";

/// The default port for a provider and TLS mode.
#[must_use]
pub const fn default_port(provider: MailProvider, tls: bool) -> &'static str {
    match (provider, tls) {
        (MailProvider::Imap, true) => DEFAULT_IMAP_PORT,
        (MailProvider::Imap, false) => DEFAULT_IMAP_STARTTLS_PORT,
        (MailProvider::Pop3, true) => DEFAULT_POP3_PORT,
        (MailProvider::Pop3, false) => DEFAULT_POP3_STARTTLS_PORT,
        (MailProvider::Graph | MailProvider::Ews, _) => "",
    }
}

/// Whether a port string is one of the defaults the form seeds itself.
#[must_use]
pub fn is_known_default_port(port: &str) -> bool {
    matches!(
        port.trim(),
        DEFAULT_IMAP_PORT
            | DEFAULT_IMAP_STARTTLS_PORT
            | DEFAULT_POP3_PORT
            | DEFAULT_POP3_STARTTLS_PORT
    )
}

/// Parses the port field, defaulting when blank and refusing out-of-range input.
pub fn parse_port(raw: &str, fallback: &str) -> Result<u16, &'static str> {
    let value = raw.trim();
    let candidate = if value.is_empty() { fallback } else { value };
    match candidate.parse::<u16>() {
        Ok(port) if port > 0 => Ok(port),
        _ => Err("端口必须是 1 到 65535 之间的数字。"),
    }
}

/// The frozen wire spelling of the EWS auth mode.
#[must_use]
pub const fn auth_mode_wire(mode: MailAuthMode) -> &'static str {
    match mode {
        MailAuthMode::Password => "password",
        MailAuthMode::Ntlm => "ntlm",
        MailAuthMode::Oauth2 => "oauth2",
        MailAuthMode::DeviceCode => "device-code",
    }
}

/* ----------------------------------- steps ---------------------------------- */

/// One of the three wizard steps, in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Step {
    /// Display name, name variants, owned addresses and timezone.
    Profile,
    /// The first mailbox account.
    Account,
    /// The default LLM provider.
    Llm,
}

impl Step {
    /// Every step, in presentation order.
    pub const ALL: [Self; 3] = [Self::Profile, Self::Account, Self::Llm];

    /// Zero-based position in [`Self::ALL`].
    #[must_use]
    pub const fn index(self) -> usize {
        match self {
            Self::Profile => 0,
            Self::Account => 1,
            Self::Llm => 2,
        }
    }

    /// The CJK step title shown in the rail and the heading.
    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Self::Profile => "个人档案",
            Self::Account => "邮箱账号",
            Self::Llm => "LLM 供应商",
        }
    }

    /// One-line explanation of what the step collects.
    #[must_use]
    pub const fn hint(self) -> &'static str {
        match self {
            Self::Profile => "告诉应用怎么称呼你，以及你拥有哪些邮箱地址。",
            Self::Account => "先接入一个邮箱；其余账号可以稍后在设置里添加。",
            Self::Llm => "配置 OpenAI 兼容网关或 Anthropic Messages 供应商。",
        }
    }

    /// The next step, or `None` on the last one.
    #[must_use]
    pub const fn next(self) -> Option<Self> {
        match self {
            Self::Profile => Some(Self::Account),
            Self::Account => Some(Self::Llm),
            Self::Llm => None,
        }
    }

    /// The previous step, or `None` on the first one.
    #[must_use]
    pub const fn previous(self) -> Option<Self> {
        match self {
            Self::Profile => None,
            Self::Account => Some(Self::Profile),
            Self::Llm => Some(Self::Account),
        }
    }
}

/* -------------------------------- selections -------------------------------- */

/// A `pick_list` option for [`MailProvider`] (which cannot implement `Display`
/// from this crate).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderChoice(pub MailProvider);

impl ProviderChoice {
    /// The user-facing protocol label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self.0 {
            MailProvider::Imap => "IMAP",
            MailProvider::Pop3 => "POP3",
            MailProvider::Graph => "Microsoft Graph",
            MailProvider::Ews => "Exchange (EWS)",
        }
    }
}

impl fmt::Display for ProviderChoice {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.label())
    }
}

/// Every receive protocol, in menu order.
pub const PROVIDER_CHOICES: &[ProviderChoice] = &[
    ProviderChoice(MailProvider::Imap),
    ProviderChoice(MailProvider::Pop3),
    ProviderChoice(MailProvider::Graph),
    ProviderChoice(MailProvider::Ews),
];

/// A `pick_list` option for [`LlmProtocol`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProtocolChoice(pub LlmProtocol);

impl ProtocolChoice {
    /// The wire protocol label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self.0 {
            LlmProtocol::OpenaiCompatible => "OpenAI 兼容",
            LlmProtocol::AnthropicMessages => "Anthropic Messages",
        }
    }
}

impl fmt::Display for ProtocolChoice {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.label())
    }
}

/// Every supported LLM wire protocol, in menu order.
pub const PROTOCOL_CHOICES: &[ProtocolChoice] = &[
    ProtocolChoice(LlmProtocol::OpenaiCompatible),
    ProtocolChoice(LlmProtocol::AnthropicMessages),
];

/// A `pick_list` option for the EWS outbound auth mode (password or NTLM).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuthChoice(pub MailAuthMode);

impl AuthChoice {
    /// The user-facing auth label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self.0 {
            MailAuthMode::Ntlm => "NTLMv2",
            MailAuthMode::Password | MailAuthMode::Oauth2 | MailAuthMode::DeviceCode => "密码",
        }
    }
}

impl fmt::Display for AuthChoice {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.label())
    }
}

/// The EWS auth modes the server accepts (`password` / `ntlm`, §4.1).
pub const AUTH_CHOICES: &[AuthChoice] = &[
    AuthChoice(MailAuthMode::Password),
    AuthChoice(MailAuthMode::Ntlm),
];

/* ------------------------------ write-only input ---------------------------- */

/// A form value that must never be rendered into a log line.
///
/// The wrapper exists for its `Debug` only: [`Message`] derives `Debug`, so a
/// raw `String` payload would print the typed password or API key whenever a
/// page reducer is traced. There is deliberately no `Display` and no `Deref`;
/// callers reveal the value with [`Self::as_str`] at the one place that builds
/// a request body.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct SecretInput(String);

impl SecretInput {
    /// Wraps a typed secret.
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// The value, for a request body. Every call site is a deliberate reveal.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Whether the user typed anything.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.trim().is_empty()
    }

    /// Clears the field after the secret was accepted by the server.
    pub fn clear(&mut self) {
        self.0.clear();
    }
}

impl fmt::Debug for SecretInput {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("SecretInput(***)")
    }
}

/* ------------------------------ shell hand-off ------------------------------ */

/// What the wizard asks the shell to do after a persisted write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WizardEvent {
    /// `completed` is now persisted; the shell may leave the wizard.
    Completed,
    /// `skipped` is now persisted; the shell may leave the wizard.
    Skipped,
    /// The user asked to reopen the settings page.
    OpenSettings,
}

/* ---------------------------------- notices --------------------------------- */

/// A user-facing outcome line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Notice {
    /// Neutral information.
    Info(String),
    /// A write landed.
    Success(String),
    /// The action completed but needs attention.
    Warning(String),
    /// A write or validation failed.
    Error(String),
}

impl Notice {
    /// The badge severity for the line.
    #[must_use]
    pub const fn severity(&self) -> Severity {
        match self {
            Self::Info(_) => Severity::Info,
            Self::Success(_) => Severity::Success,
            Self::Warning(_) => Severity::Warning,
            Self::Error(_) => Severity::Danger,
        }
    }

    /// The line itself.
    #[must_use]
    pub fn text(&self) -> &str {
        match self {
            Self::Info(text) | Self::Success(text) | Self::Warning(text) | Self::Error(text) => {
                text
            }
        }
    }
}

/* --------------------------------- messages --------------------------------- */

/// Everything the wizard reacts to.
#[derive(Debug, Clone)]
pub enum Message {
    /// `GET /api/onboarding` settled.
    Loaded(Result<InitState, String>),
    /// Re-read the persisted wizard state.
    Retry,
    /// Display name changed.
    DisplayNameChanged(String),
    /// Comma-separated name variants changed.
    AliasesChanged(String),
    /// Comma-separated owned addresses changed.
    EmailsChanged(String),
    /// IANA zone changed.
    TimezoneChanged(String),
    /// Receive protocol changed.
    ProviderSelected(ProviderChoice),
    /// IMAP/POP3 server host changed.
    HostChanged(String),
    /// IMAP/POP3 server port changed.
    PortChanged(String),
    /// IMAP/POP3 implicit-TLS toggle changed.
    TlsToggled(bool),
    /// IMAP/POP3 login user changed (blank means "use the address").
    UserChanged(String),
    /// Graph Azure application id changed.
    ClientIdChanged(String),
    /// Graph authority tenant changed (blank means `common`).
    TenantChanged(String),
    /// EWS endpoint changed.
    EwsUrlChanged(String),
    /// EWS auth mode changed.
    AuthModeSelected(AuthChoice),
    /// EWS NTLM domain changed.
    EwsDomainChanged(String),
    /// Probe Autodiscover before creating the account.
    DiscoverRequested,
    /// `POST /api/accounts/discover` settled.
    Discovered(Result<Box<DiscoverAccountResponse>, String>),
    /// Account label changed.
    AccountLabelChanged(String),
    /// Account address changed.
    AccountEmailChanged(String),
    /// Account password / app password changed (write-only).
    AccountSecretChanged(SecretInput),
    /// LLM wire protocol changed.
    ProtocolSelected(ProtocolChoice),
    /// LLM gateway base URL changed.
    BaseUrlChanged(String),
    /// LLM model name changed.
    ModelChanged(String),
    /// LLM provider label changed.
    LlmLabelChanged(String),
    /// LLM API key changed (write-only).
    ApiKeyChanged(SecretInput),
    /// Persist the profile step and advance.
    ProfileSubmitted,
    /// `PUT /api/profile` settled.
    ProfileSaved(Result<(), String>),
    /// Create the account and advance.
    AccountSubmitted,
    /// `POST /api/accounts` settled.
    AccountSaved(Result<(), String>),
    /// Probe the LLM gateway.
    LlmTestRequested,
    /// `POST /api/llm/test` settled.
    LlmTested(Result<LlmTestResponse, String>),
    /// Save the LLM provider and persist completion.
    LlmSubmitted,
    /// `POST /api/llm/configs` settled.
    LlmSaved(Result<(), String>),
    /// The provider count read with the wizard state (0 = the store is empty);
    /// `None` when the read failed, so the wizard never guesses "empty".
    LlmSeen(Option<usize>),
    /// `PUT /api/onboarding {completed:true}` settled.
    CompletionSaved(Result<InitState, String>),
    /// Skip the whole wizard.
    WizardSkipped,
    /// `PUT /api/onboarding {skipped:true}` settled.
    SkipSaved(Result<InitState, String>),
    /// Skip only the current step.
    StepSkipped,
    /// Go back one step without saving.
    Back,
    /// Ask the shell to open settings.
    OpenSettings,
    /// Re-show the form after the wizard was already finished.
    Reopen,
}

/* ----------------------------------- page ----------------------------------- */

/// The onboarding wizard state.
pub struct Onboarding {
    client: Option<ApiClient>,
    step: Step,
    init: InitState,
    loaded: bool,
    busy: bool,
    notice: Option<Notice>,
    reopened: bool,
    display_name: String,
    aliases: String,
    emails: String,
    timezone: String,
    provider: MailProvider,
    account_label: String,
    account_email: String,
    account_host: String,
    account_port: String,
    account_tls: bool,
    account_user: String,
    account_client_id: String,
    account_tenant: String,
    account_ews_url: String,
    account_auth_mode: MailAuthMode,
    account_ews_domain: String,
    account_secret: SecretInput,
    discovery: Option<String>,
    protocol: LlmProtocol,
    base_url: String,
    model: String,
    llm_label: String,
    api_key: SecretInput,
    llm_store_empty: Option<bool>,
    events: Vec<WizardEvent>,
}

impl Onboarding {
    /// A fresh wizard; `client` is `None` while the local server is unreachable.
    #[must_use]
    pub fn new(client: Option<ApiClient>) -> Self {
        Self {
            client,
            step: Step::Profile,
            init: InitState {
                completed: false,
                skipped: false,
            },
            loaded: false,
            busy: false,
            notice: None,
            reopened: false,
            display_name: String::new(),
            aliases: String::new(),
            emails: String::new(),
            timezone: DEFAULT_TIMEZONE.to_owned(),
            provider: MailProvider::Imap,
            account_label: String::new(),
            account_email: String::new(),
            account_host: String::new(),
            account_port: DEFAULT_IMAP_PORT.to_owned(),
            account_tls: true,
            account_user: String::new(),
            account_client_id: String::new(),
            account_tenant: String::new(),
            account_ews_url: String::new(),
            account_auth_mode: MailAuthMode::Password,
            account_ews_domain: String::new(),
            account_secret: SecretInput::default(),
            discovery: None,
            protocol: LlmProtocol::OpenaiCompatible,
            base_url: String::new(),
            model: String::new(),
            llm_label: String::new(),
            api_key: SecretInput::default(),
            llm_store_empty: None,
            events: Vec::new(),
        }
    }

    /// Whether the shell must open the wizard on boot.
    ///
    /// `completed` and `skipped` are both terminal (contract §3.3), so a
    /// restart never re-opens it once either flag is persisted.
    #[must_use]
    pub const fn auto_open(init: &InitState) -> bool {
        !init.completed && !init.skipped
    }

    /// The persisted wizard state last read from the server.
    #[must_use]
    pub const fn init(&self) -> InitState {
        self.init
    }

    /// The step currently displayed.
    #[must_use]
    pub const fn step(&self) -> Step {
        self.step
    }

    /// True when the last read of the persisted state has not landed yet.
    #[must_use]
    pub const fn is_loading(&self) -> bool {
        !self.loaded
    }

    /// The last outcome line, if any.
    #[must_use]
    pub fn notice(&self) -> Option<&Notice> {
        self.notice.as_ref()
    }

    /// Pops the next shell hand-off, if one is pending.
    pub fn next_event(&mut self) -> Option<WizardEvent> {
        if self.events.is_empty() {
            None
        } else {
            Some(self.events.remove(0))
        }
    }

    /// Reads the persisted wizard state; the shell calls this on first mount.
    ///
    /// Without a client the page does not pretend to be loading: it marks the
    /// read as finished and surfaces the same offline notice the write path
    /// uses, so the form is reachable and the reason is visible.
    pub fn load(&mut self) -> Task<Message> {
        match self.client.clone() {
            Some(client) => {
                self.loaded = false;
                Task::batch([
                    Task::perform(fetch_onboarding(client.clone()), Message::Loaded),
                    Task::perform(fetch_llm_count(client), Message::LlmSeen),
                ])
            }
            None => {
                self.loaded = true;
                self.notice = Some(Notice::Error(
                    "本地服务未连接，无法读取初始化状态。请先启动 mc-server。".to_owned(),
                ));
                Task::none()
            }
        }
    }

    /// Re-opens the form locally after the wizard was already finished.
    pub fn reopen(&mut self) {
        self.reopened = true;
        self.step = Step::Profile;
        self.notice = None;
    }

    /// The page reducer.
    pub fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::Loaded(Ok(init)) => {
                self.notice = None;
                self.init = init;
                self.loaded = true;
                self.busy = false;
            }
            Message::Loaded(Err(error)) => {
                self.loaded = true;
                self.busy = false;
                self.notice = Some(Notice::Error(error));
            }
            Message::Retry => return self.load(),
            Message::DisplayNameChanged(value) => self.display_name = value,
            Message::AliasesChanged(value) => self.aliases = value,
            Message::EmailsChanged(value) => self.emails = value,
            Message::TimezoneChanged(value) => self.timezone = value,
            Message::ProviderSelected(choice) => self.select_provider(choice.0),
            Message::HostChanged(value) => self.account_host = value,
            Message::PortChanged(value) => self.account_port = value,
            Message::TlsToggled(value) => {
                self.account_tls = value;
                self.sync_port_for_tls();
            }
            Message::UserChanged(value) => self.account_user = value,
            Message::ClientIdChanged(value) => self.account_client_id = value,
            Message::TenantChanged(value) => self.account_tenant = value,
            Message::EwsUrlChanged(value) => self.account_ews_url = value,
            Message::AuthModeSelected(choice) => self.account_auth_mode = choice.0,
            Message::EwsDomainChanged(value) => self.account_ews_domain = value,
            Message::DiscoverRequested => return self.discover(),
            Message::Discovered(Ok(response)) => {
                self.busy = false;
                self.apply_discovery(&response);
            }
            Message::Discovered(Err(error)) => self.failed(error),
            Message::AccountLabelChanged(value) => self.account_label = value,
            Message::AccountEmailChanged(value) => self.account_email = value,
            Message::AccountSecretChanged(value) => self.account_secret = value,
            Message::ProtocolSelected(choice) => self.protocol = choice.0,
            Message::BaseUrlChanged(value) => self.base_url = value,
            Message::ModelChanged(value) => self.model = value,
            Message::LlmLabelChanged(value) => self.llm_label = value,
            Message::ApiKeyChanged(value) => self.api_key = value,
            Message::ProfileSubmitted => return self.submit_profile(),
            Message::ProfileSaved(Ok(())) => {
                self.busy = false;
                self.notice = Some(Notice::Success("个人档案已保存。".to_owned()));
                self.step = Step::Account;
            }
            Message::ProfileSaved(Err(error)) => self.failed(error),
            Message::AccountSubmitted => return self.submit_account(),
            Message::AccountSaved(Ok(())) => {
                self.busy = false;
                self.account_secret.clear();
                self.notice = Some(Notice::Success("邮箱账号已创建。".to_owned()));
                self.step = Step::Llm;
            }
            Message::AccountSaved(Err(error)) => self.failed(error),
            Message::LlmTestRequested => return self.submit_llm_test(),
            Message::LlmTested(Ok(response)) => {
                self.busy = false;
                self.notice = Some(if response.ok {
                    Notice::Success(format!("连接正常，往返 {} 毫秒。", response.latency_ms))
                } else {
                    Notice::Error(response.detail)
                });
            }
            Message::LlmTested(Err(error)) => {
                self.busy = false;
                self.notice = Some(Notice::Error(error));
            }
            Message::LlmSubmitted => return self.submit_llm(),
            Message::LlmSaved(Ok(())) => {
                self.api_key.clear();
                return self.persist_completion();
            }
            Message::LlmSaved(Err(error)) => self.failed(error),
            Message::LlmSeen(count) => self.llm_store_empty = count.map(|count| count == 0),
            Message::CompletionSaved(Ok(init)) => {
                self.init = init;
                self.busy = false;
                self.notice = Some(Notice::Success("初始化完成。".to_owned()));
                self.events.push(WizardEvent::Completed);
            }
            Message::CompletionSaved(Err(error)) => {
                self.busy = false;
                self.notice = Some(Notice::Error(format!(
                    "配置已保存，但完成标记未能持久化：{error}"
                )));
            }
            Message::WizardSkipped => return self.skip_wizard(),
            Message::SkipSaved(Ok(init)) => {
                self.init = init;
                self.busy = false;
                self.notice = Some(Notice::Info(
                    "已跳过初始化，可随时在设置里重新打开向导。".to_owned(),
                ));
                self.events.push(WizardEvent::Skipped);
            }
            Message::SkipSaved(Err(error)) => self.failed(error),
            Message::StepSkipped => return self.skip_step(),
            Message::Back => {
                if let Some(previous) = self.step.previous() {
                    self.step = previous;
                    self.notice = None;
                }
            }
            Message::OpenSettings => self.events.push(WizardEvent::OpenSettings),
            Message::Reopen => self.reopen(),
        }

        Task::none()
    }

    fn failed(&mut self, error: String) {
        self.busy = false;
        self.notice = Some(Notice::Error(error));
    }

    /// Marks the page busy and hands back a client, or surfaces "offline".
    fn begin(&mut self) -> Option<ApiClient> {
        match self.client.clone() {
            Some(client) => {
                self.busy = true;
                self.notice = None;
                Some(client)
            }
            None => {
                self.busy = false;
                self.notice = Some(Notice::Error(
                    "本地服务未连接，无法保存。请先启动 mc-server。".to_owned(),
                ));
                None
            }
        }
    }

    fn submit_profile(&mut self) -> Task<Message> {
        let input = match self.profile_input() {
            Ok(input) => input,
            Err(reason) => {
                self.notice = Some(Notice::Error(reason.to_owned()));
                return Task::none();
            }
        };
        let Some(client) = self.begin() else {
            return Task::none();
        };
        Task::perform(save_profile(client, input), Message::ProfileSaved)
    }

    fn submit_account(&mut self) -> Task<Message> {
        let input = match self.account_input() {
            Ok(input) => input,
            Err(reason) => {
                self.notice = Some(Notice::Error(reason.to_owned()));
                return Task::none();
            }
        };
        let Some(client) = self.begin() else {
            return Task::none();
        };
        Task::perform(create_account(client, input), Message::AccountSaved)
    }

    fn submit_llm_test(&mut self) -> Task<Message> {
        let input = match self.llm_test_input() {
            Ok(input) => input,
            Err(reason) => {
                self.notice = Some(Notice::Error(reason.to_owned()));
                return Task::none();
            }
        };
        let Some(client) = self.begin() else {
            return Task::none();
        };
        Task::perform(test_llm(client, input), Message::LlmTested)
    }

    fn submit_llm(&mut self) -> Task<Message> {
        let input = match self.llm_input() {
            Ok(input) => input,
            Err(reason) => {
                self.notice = Some(Notice::Error(reason.to_owned()));
                return Task::none();
            }
        };
        let Some(client) = self.begin() else {
            return Task::none();
        };
        Task::perform(save_llm(client, input), Message::LlmSaved)
    }

    fn persist_completion(&mut self) -> Task<Message> {
        let Some(client) = self.begin() else {
            return Task::none();
        };
        let input = UpdateOnboardingInput {
            completed: Some(true),
            skipped: None,
        };
        Task::perform(save_onboarding(client, input), Message::CompletionSaved)
    }

    fn skip_wizard(&mut self) -> Task<Message> {
        let Some(client) = self.begin() else {
            return Task::none();
        };
        let input = UpdateOnboardingInput {
            completed: None,
            skipped: Some(true),
        };
        Task::perform(save_onboarding(client, input), Message::SkipSaved)
    }

    fn skip_step(&mut self) -> Task<Message> {
        match self.step.next() {
            Some(next) => {
                self.step = next;
                self.notice = None;
                Task::none()
            }
            None => self.persist_completion(),
        }
    }

    /* ------------------------------ provider form ------------------------------ */

    /// Switches the receive protocol and seeds its default port the first time.
    fn select_provider(&mut self, provider: MailProvider) {
        self.provider = provider;
        if self.account_port.trim().is_empty() || is_known_default_port(&self.account_port) {
            self.account_port = default_port(provider, self.account_tls).to_owned();
        }
    }

    /// Keeps the port aligned with the TLS toggle while it is still a default.
    fn sync_port_for_tls(&mut self) {
        if is_known_default_port(&self.account_port) {
            self.account_port = default_port(self.provider, self.account_tls).to_owned();
        }
    }

    /// Probes Autodiscover / provider hints before the account exists.
    fn discover(&mut self) -> Task<Message> {
        let email = self.account_email.trim();
        if !looks_like_address(email) {
            self.notice = Some(Notice::Error("先填写邮箱地址，再探测服务器。".to_owned()));
            return Task::none();
        }
        let input = DiscoverAccountInput {
            email: email.to_owned(),
            secret: (!self.account_secret.is_empty())
                .then(|| self.account_secret.as_str().to_owned()),
            provider_hint: Some(self.provider),
        };
        let Some(client) = self.begin() else {
            return Task::none();
        };
        Task::perform(discover_account(client, input), Message::Discovered)
    }

    /// Fills the provider fields from a discovery answer and states what it found.
    fn apply_discovery(&mut self, response: &DiscoverAccountResponse) {
        if let Some(provider) = response.provider {
            self.provider = provider;
        }
        if let Some(url) = response.config.get("ewsUrl") {
            self.account_ews_url.clone_from(url);
        }
        if let Some(client_id) = response.config.get("clientId") {
            self.account_client_id.clone_from(client_id);
        }
        if let Some(host) = response.config.get("host") {
            self.account_host.clone_from(host);
        }
        if let Some(port) = response.config.get("port") {
            self.account_port.clone_from(port);
        }
        self.discovery = Some(response.detail.clone());
        self.notice = Some(if response.ok && response.provider.is_some() {
            Notice::Success(format!("探测完成：{}", response.detail))
        } else if response.ok {
            Notice::Info(response.detail.clone())
        } else {
            Notice::Warning(response.detail.clone())
        });
    }

    /* -------------------------------- validation ------------------------------- */

    /// Builds the profile write, refusing a blank display name (§3.2).
    fn profile_input(&self) -> Result<UpsertProfileInput, &'static str> {
        let display_name = self.display_name.trim();
        if display_name.is_empty() {
            return Err("请填写显示名称，用于识别「点名给我」的邮件。");
        }
        let timezone = self.timezone.trim();

        Ok(UpsertProfileInput {
            display_name: display_name.to_owned(),
            aliases: split_list(&self.aliases),
            emails: split_list(&self.emails),
            timezone: if timezone.is_empty() {
                DEFAULT_TIMEZONE.to_owned()
            } else {
                timezone.to_owned()
            },
        })
    }

    /// Builds the account write with the provider-specific, secret-free config
    /// map the store and the adapters read (`host`/`port`/`tls`/`user`,
    /// `clientId`/`tenant`, `ewsUrl`/`authMode`/`ewsDomain`).
    fn account_input(&self) -> Result<CreateAccountInput, &'static str> {
        let email = self.account_email.trim();
        if !looks_like_address(email) {
            return Err("请填写有效的邮箱地址。");
        }
        if self.account_secret.is_empty() {
            return Err("请填写密码或应用专用密码（只用于本地加密保存）。");
        }
        let config = self.account_config()?;
        let label = self.account_label.trim();

        Ok(CreateAccountInput {
            provider: self.provider,
            label: if label.is_empty() {
                email.to_owned()
            } else {
                label.to_owned()
            },
            email: email.to_owned(),
            config,
            secret: self.account_secret.as_str().to_owned(),
            send: None,
        })
    }

    /// The non-secret connection map for the selected provider.
    fn account_config(&self) -> Result<BTreeMap<String, String>, &'static str> {
        let mut config = BTreeMap::new();
        match self.provider {
            MailProvider::Imap | MailProvider::Pop3 => {
                let host = self.account_host.trim();
                if host.is_empty() {
                    return Err("请填写收信服务器地址（host）。");
                }
                let port = parse_port(&self.account_port, default_port(self.provider, true))?;
                config.insert("host".to_owned(), host.to_owned());
                config.insert("port".to_owned(), port.to_string());
                config.insert("tls".to_owned(), self.account_tls.to_string());
                let user = self.account_user.trim();
                if !user.is_empty() {
                    config.insert("user".to_owned(), user.to_owned());
                }
            }
            MailProvider::Graph => {
                let client_id = self.account_client_id.trim();
                if client_id.is_empty() {
                    return Err("Graph 账号必须填写 Azure 应用 clientId。");
                }
                config.insert("clientId".to_owned(), client_id.to_owned());
                let tenant = self.account_tenant.trim();
                config.insert(
                    "tenant".to_owned(),
                    if tenant.is_empty() {
                        DEFAULT_GRAPH_TENANT.to_owned()
                    } else {
                        tenant.to_owned()
                    },
                );
            }
            MailProvider::Ews => {
                let url = self.account_ews_url.trim();
                if url.is_empty() {
                    return Err("EWS 账号必须填写 EWS 地址（ewsUrl）。");
                }
                config.insert("ewsUrl".to_owned(), url.to_owned());
                config.insert(
                    "authMode".to_owned(),
                    auth_mode_wire(self.account_auth_mode).to_owned(),
                );
                let domain = self.account_ews_domain.trim();
                if self.account_auth_mode == MailAuthMode::Ntlm && !domain.is_empty() {
                    config.insert("ewsDomain".to_owned(), domain.to_owned());
                }
            }
        }
        Ok(config)
    }

    /// Builds the gateway probe; the key is sent only when the user typed one.
    fn llm_test_input(&self) -> Result<LlmTestInput, &'static str> {
        let base_url = self.base_url.trim();
        if base_url.is_empty() {
            return Err("请填写网关地址，例如 https://api.openai.com/v1。");
        }
        let model = self.model.trim();
        if model.is_empty() {
            return Err("请填写模型名称，例如 gpt-4o-mini。");
        }

        Ok(LlmTestInput {
            protocol: self.protocol,
            base_url: base_url.to_owned(),
            model: model.to_owned(),
            api_key: (!self.api_key.is_empty()).then(|| self.api_key.as_str().to_owned()),
        })
    }

    /// Builds the provider write; an empty key means "keep whatever is stored".
    fn llm_input(&self) -> Result<LlmConfigInput, &'static str> {
        let probe = self.llm_test_input()?;
        let label = self.llm_label.trim();

        Ok(LlmConfigInput {
            label: if label.is_empty() {
                probe.model.clone()
            } else {
                label.to_owned()
            },
            protocol: probe.protocol,
            base_url: probe.base_url,
            model: probe.model,
            api_key: probe.api_key,
            temperature: None,
            max_tokens: None,
            is_default: Some(self.llm_store_empty == Some(true)),
        })
    }

    /* ----------------------------------- view ---------------------------------- */

    /// True while the persisted flags hide the form.
    fn show_finished(&self) -> bool {
        (self.init.completed || self.init.skipped) && !self.reopened
    }

    /// Renders the wizard.
    #[must_use]
    pub fn view(&self) -> Element<'_, Message> {
        let header = column![
            text("初始化向导").size(20).color(theme::tokens().text),
            text("三步就能开始收信；每一步都可以跳过，完成标记会持久化在本地服务端。")
                .size(12)
                .color(theme::tokens().text_muted),
        ]
        .spacing(4);

        let body = if !self.loaded {
            self.loading_body()
        } else if self.show_finished() {
            self.finished_body()
        } else {
            self.form_body()
        };

        container(column![header, self.step_rail(), body].spacing(14))
            .width(Length::Fill)
            .height(Length::Fill)
            .padding(24)
            .style(theme::card_style)
            .into()
    }

    fn loading_body(&self) -> Element<'_, Message> {
        column![
            text("正在读取初始化状态…")
                .size(13)
                .color(theme::tokens().text_muted),
            ghost("重试", Some(Message::Retry)),
        ]
        .spacing(8)
        .into()
    }

    fn finished_body(&self) -> Element<'_, Message> {
        let title = if self.init.completed {
            "初始化已完成"
        } else {
            "已跳过初始化"
        };
        let detail = if self.init.completed {
            "重启后不会再自动打开向导；需要修改时从设置进入。"
        } else {
            "跳过标记已保存，重启后不会再自动打开向导；可随时重新打开。"
        };

        column![
            text(title).size(16).color(theme::tokens().success),
            text(detail).size(12).color(theme::tokens().text_muted),
            text("设置 → 通用设置 → 重新打开初始化向导")
                .size(12)
                .color(theme::tokens().text_faint),
            row![
                primary("打开设置", Some(Message::OpenSettings)),
                ghost("重新查看向导", Some(Message::Reopen)),
            ]
            .spacing(8),
        ]
        .spacing(10)
        .into()
    }

    fn step_rail(&self) -> Element<'_, Message> {
        let mut rail = row![].spacing(8).align_y(iced::Center);
        for step in Step::ALL {
            let active = step == self.step && !self.show_finished();
            let label = format!("{}. {}", step.index() + 1, step.title());
            rail = rail.push(container(text(label).size(12)).padding([6, 12]).style(
                move |theme| {
                    if active {
                        theme::badge_style(Severity::Info, theme)
                    } else {
                        theme::sunken_style(theme)
                    }
                },
            ));
        }
        rail.into()
    }

    fn form_body(&self) -> Element<'_, Message> {
        let fields: Element<'_, Message> = match self.step {
            Step::Profile => self.profile_form(),
            Step::Account => self.account_form(),
            Step::Llm => self.llm_form(),
        };

        let notice: Element<'_, Message> = match &self.notice {
            Some(notice) => container(text(notice.text()).size(12))
                .width(Length::Fill)
                .padding([8, 12])
                .style(move |theme| theme::badge_style(notice.severity(), theme))
                .into(),
            None => container(text("")).height(Length::Fixed(0.0)).into(),
        };

        let content = column![
            text(format!(
                "第 {} 步 · {}",
                self.step.index() + 1,
                self.step.title()
            ))
            .size(16)
            .color(theme::tokens().text),
            text(self.step.hint())
                .size(12)
                .color(theme::tokens().text_muted),
            notice,
            fields,
        ]
        .spacing(10)
        .width(Length::Fill);

        column![scrollable(content).height(Length::Fill), self.footer()]
            .spacing(10)
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
    }

    fn profile_form(&self) -> Element<'_, Message> {
        let mut form = column![].spacing(10).width(Length::Fill);

        form = form.push(field(
            "显示名称（必填）",
            text_input("例如 张三", &self.display_name)
                .padding([9, 12])
                .width(Length::Fill)
                .on_input(Message::DisplayNameChanged)
                .into(),
        ));
        form = form.push(field(
            "姓名变体（逗号分隔）",
            text_input("张三, 张 三, San Zhang", &self.aliases)
                .padding([9, 12])
                .width(Length::Fill)
                .on_input(Message::AliasesChanged)
                .into(),
        ));
        form = form.push(field(
            "本人邮箱（逗号分隔）",
            text_input("me@example.com, alias@example.com", &self.emails)
                .padding([9, 12])
                .width(Length::Fill)
                .on_input(Message::EmailsChanged)
                .into(),
        ));
        form = form.push(field(
            "时区（IANA）",
            text_input(DEFAULT_TIMEZONE, &self.timezone)
                .padding([9, 12])
                .width(Length::Fill)
                .on_input(Message::TimezoneChanged)
                .into(),
        ));
        form.push(
            text("时间解析以这个时区为准；留空则使用 Asia/Shanghai。")
                .size(11)
                .color(theme::tokens().text_faint),
        )
        .into()
    }

    fn account_form(&self) -> Element<'_, Message> {
        let mut form = column![].spacing(10).width(Length::Fill);

        form = form.push(field(
            "收信协议",
            pick_list(
                PROVIDER_CHOICES,
                Some(ProviderChoice(self.provider)),
                Message::ProviderSelected,
            )
            .padding([9, 12])
            .width(Length::Fill)
            .into(),
        ));
        form = form.push(field(
            "邮箱地址（必填）",
            text_input("you@example.com", &self.account_email)
                .padding([9, 12])
                .width(Length::Fill)
                .on_input(Message::AccountEmailChanged)
                .into(),
        ));
        form = form.push(field(
            "显示标签（可选）",
            text_input("默认使用邮箱地址", &self.account_label)
                .padding([9, 12])
                .width(Length::Fill)
                .on_input(Message::AccountLabelChanged)
                .into(),
        ));

        match self.provider {
            MailProvider::Imap | MailProvider::Pop3 => {
                let label = if self.provider == MailProvider::Imap {
                    "IMAP 服务器地址（必填）"
                } else {
                    "POP3 服务器地址（必填）"
                };
                form = form.push(field(
                    label,
                    text_input("imap.example.com", &self.account_host)
                        .padding([9, 12])
                        .width(Length::Fill)
                        .on_input(Message::HostChanged)
                        .into(),
                ));
                form = form.push(field(
                    "端口（必填）",
                    text_input(
                        default_port(self.provider, self.account_tls),
                        &self.account_port,
                    )
                    .padding([9, 12])
                    .width(Length::Fill)
                    .on_input(Message::PortChanged)
                    .into(),
                ));
                form = form.push(
                    checkbox(self.account_tls)
                        .label("使用隐式 TLS（993 / 995）")
                        .text_size(12)
                        .on_toggle(Message::TlsToggled),
                );
                form = form.push(field(
                    "登录用户名（留空使用邮箱地址）",
                    text_input("默认使用邮箱地址", &self.account_user)
                        .padding([9, 12])
                        .width(Length::Fill)
                        .on_input(Message::UserChanged)
                        .into(),
                ));
            }
            MailProvider::Graph => {
                form = form.push(field(
                    "Azure 应用 clientId（必填）",
                    text_input(
                        "00000000-0000-0000-0000-000000000000",
                        &self.account_client_id,
                    )
                    .padding([9, 12])
                    .width(Length::Fill)
                    .on_input(Message::ClientIdChanged)
                    .into(),
                ));
                form = form.push(field(
                    "租户 tenant（留空为 common）",
                    text_input(DEFAULT_GRAPH_TENANT, &self.account_tenant)
                        .padding([9, 12])
                        .width(Length::Fill)
                        .on_input(Message::TenantChanged)
                        .into(),
                ));
            }
            MailProvider::Ews => {
                form = form.push(field(
                    "EWS 地址（必填）",
                    text_input(
                        "https://mail.example.com/EWS/Exchange.asmx",
                        &self.account_ews_url,
                    )
                    .padding([9, 12])
                    .width(Length::Fill)
                    .on_input(Message::EwsUrlChanged)
                    .into(),
                ));
                form = form.push(field(
                    "认证方式",
                    pick_list(
                        AUTH_CHOICES,
                        Some(AuthChoice(self.account_auth_mode)),
                        Message::AuthModeSelected,
                    )
                    .padding([9, 12])
                    .width(Length::Fill)
                    .into(),
                ));
                if self.account_auth_mode == MailAuthMode::Ntlm {
                    form = form.push(field(
                        "NTLM 域（可选）",
                        text_input("CORP", &self.account_ews_domain)
                            .padding([9, 12])
                            .width(Length::Fill)
                            .on_input(Message::EwsDomainChanged)
                            .into(),
                    ));
                }
            }
        }

        form = form.push(field(
            "密码 / 应用专用密码（必填，只写）",
            text_input("只加密保存，不会回显", self.account_secret.as_str())
                .secure(true)
                .padding([9, 12])
                .width(Length::Fill)
                .on_input(|value| Message::AccountSecretChanged(SecretInput::new(value)))
                .into(),
        ));
        form = form.push(
            row![
                ghost(
                    "探测服务器",
                    (!self.busy).then_some(Message::DiscoverRequested)
                ),
                text("Autodiscover 只能识别 Exchange / Graph；IMAP/POP3 需手填主机。")
                    .size(11)
                    .color(theme::tokens().text_faint),
            ]
            .spacing(8)
            .align_y(iced::Center),
        );
        if let Some(discovery) = &self.discovery {
            form = form.push(
                text(discovery.clone())
                    .size(11)
                    .color(theme::tokens().text_muted),
            );
        }
        form.into()
    }

    fn llm_form(&self) -> Element<'_, Message> {
        let mut form = column![].spacing(10).width(Length::Fill);

        form = form.push(field(
            "协议",
            pick_list(
                PROTOCOL_CHOICES,
                Some(ProtocolChoice(self.protocol)),
                Message::ProtocolSelected,
            )
            .padding([9, 12])
            .width(Length::Fill)
            .into(),
        ));
        form = form.push(field(
            "网关地址（必填）",
            text_input("https://api.openai.com/v1", &self.base_url)
                .padding([9, 12])
                .width(Length::Fill)
                .on_input(Message::BaseUrlChanged)
                .into(),
        ));
        form = form.push(field(
            "模型（必填）",
            text_input("gpt-4o-mini", &self.model)
                .padding([9, 12])
                .width(Length::Fill)
                .on_input(Message::ModelChanged)
                .into(),
        ));
        form = form.push(field(
            "供应商名称（可选）",
            text_input("默认使用模型名称", &self.llm_label)
                .padding([9, 12])
                .width(Length::Fill)
                .on_input(Message::LlmLabelChanged)
                .into(),
        ));
        form = form.push(field(
            "API Key（只写，可留空沿用已保存的密钥）",
            text_input("sk-…", self.api_key.as_str())
                .secure(true)
                .padding([9, 12])
                .width(Length::Fill)
                .on_input(|value| Message::ApiKeyChanged(SecretInput::new(value)))
                .into(),
        ));
        form = form.push(
            row![
                ghost(
                    "测试连接",
                    (!self.busy).then_some(Message::LlmTestRequested)
                ),
                text("失败只显示服务端给出的可读原因，不会回显密钥。")
                    .size(11)
                    .color(theme::tokens().text_faint),
            ]
            .spacing(8)
            .align_y(iced::Center),
        );
        form.into()
    }

    fn footer(&self) -> Element<'_, Message> {
        let mut bar = row![].spacing(8).align_y(iced::Center);

        if self.step.previous().is_some() {
            bar = bar.push(ghost("上一步", (!self.busy).then_some(Message::Back)));
        }
        bar = bar.push(ghost(
            "跳过此步",
            (!self.busy).then_some(Message::StepSkipped),
        ));
        bar = bar.push(space::horizontal());
        bar = bar.push(ghost(
            "跳过向导",
            (!self.busy).then_some(Message::WizardSkipped),
        ));

        let (label, message) = match self.step {
            Step::Profile => ("保存并继续", Message::ProfileSubmitted),
            Step::Account => ("创建账号并继续", Message::AccountSubmitted),
            Step::Llm => ("保存并完成", Message::LlmSubmitted),
        };
        let label = if self.busy { "正在保存…" } else { label };
        bar = bar.push(primary(label, (!self.busy).then_some(message)));

        bar.into()
    }
}

/* ---------------------------------- helpers --------------------------------- */

/// A labelled form control.
fn field<'a>(label: &'a str, control: Element<'a, Message>) -> Element<'a, Message> {
    column![
        text(label).size(12).color(theme::tokens().text_muted),
        control,
    ]
    .spacing(4)
    .width(Length::Fill)
    .into()
}

/// A quiet secondary action.
fn ghost(label: &'static str, message: Option<Message>) -> Element<'static, Message> {
    button(text(label).size(13))
        .padding([8, 14])
        .style(theme::ghost_button)
        .on_press_maybe(message)
        .into()
}

/// The accent action.
fn primary(label: &'static str, message: Option<Message>) -> Element<'static, Message> {
    button(text(label).size(13))
        .padding([8, 14])
        .style(theme::primary_button)
        .on_press_maybe(message)
        .into()
}

/// Splits a comma-separated human list, trimming and dropping blanks.
fn split_list(raw: &str) -> Vec<String> {
    raw.split([',', '，'])
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_owned)
        .collect()
}

/// The smallest address shape the UI accepts; the server owns full validation.
fn looks_like_address(value: &str) -> bool {
    let mut parts = value.split('@');
    let local = parts.next().unwrap_or_default();
    let domain = parts.next().unwrap_or_default();
    !local.is_empty() && domain.len() >= 3 && domain.contains('.') && parts.next().is_none()
}

/* ----------------------------------- wire ----------------------------------- */

#[derive(Debug, Deserialize)]
struct ProfileEnvelope {
    #[allow(dead_code)] // decoded to prove the wire shape, not read by this page.
    profile: UserProfile,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AccountEnvelope {
    #[allow(dead_code)]
    account: AccountView,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LlmConfigList {
    items: Vec<LlmConfigView>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LlmConfigEnvelope {
    #[allow(dead_code)]
    config: LlmConfigView,
}

async fn fetch_onboarding(client: ApiClient) -> Result<InitState, String> {
    client
        .get_json::<InitState>("/api/onboarding")
        .await
        .map_err(|error| error.to_string())
}

async fn save_onboarding(
    client: ApiClient,
    input: UpdateOnboardingInput,
) -> Result<InitState, String> {
    client
        .put_json::<_, InitState>("/api/onboarding", &input)
        .await
        .map_err(|error| error.to_string())
}

async fn save_profile(client: ApiClient, input: UpsertProfileInput) -> Result<(), String> {
    client
        .put_json::<_, ProfileEnvelope>("/api/profile", &input)
        .await
        .map(|_profile| ())
        .map_err(|error| error.to_string())
}

async fn create_account(client: ApiClient, input: CreateAccountInput) -> Result<(), String> {
    client
        .post_json::<_, AccountEnvelope>("/api/accounts", &input)
        .await
        .map(|_account| ())
        .map_err(|error| error.to_string())
}

/// Reads how many providers exist, so the wizard only claims the default on a
/// genuinely empty store (§4.4).
async fn fetch_llm_count(client: ApiClient) -> Option<usize> {
    client
        .get_json::<LlmConfigList>("/api/llm/configs")
        .await
        .map(|list| list.items.len())
        .ok()
}

/// Probes Autodiscover for the address (§4.1); failure is a readable `ok:false`.
async fn discover_account(
    client: ApiClient,
    input: DiscoverAccountInput,
) -> Result<Box<DiscoverAccountResponse>, String> {
    client
        .post_json::<_, DiscoverAccountResponse>("/api/accounts/discover", &input)
        .await
        .map(Box::new)
        .map_err(|error| error.to_string())
}

/// Probes the gateway (contract §7: a failed probe is `200 + ok:false`).
async fn test_llm(client: ApiClient, input: LlmTestInput) -> Result<LlmTestResponse, String> {
    client
        .post_json::<_, LlmTestResponse>("/api/llm/test", &input)
        .await
        .map_err(|error| error.to_string())
}

async fn save_llm(client: ApiClient, input: LlmConfigInput) -> Result<(), String> {
    client
        .post_json::<_, LlmConfigEnvelope>("/api/llm/configs", &input)
        .await
        .map(|_config| ())
        .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn init(completed: bool, skipped: bool) -> InitState {
        InitState { completed, skipped }
    }

    fn wizard() -> Onboarding {
        Onboarding::new(None)
    }

    #[test]
    fn the_three_steps_are_ordered_and_reversible() {
        assert_eq!(Step::ALL.len(), 3);
        assert_eq!(Step::Profile.next(), Some(Step::Account));
        assert_eq!(Step::Account.next(), Some(Step::Llm));
        assert_eq!(Step::Llm.next(), None);
        assert_eq!(Step::Account.previous(), Some(Step::Profile));
        assert_eq!(Step::Llm.index(), 2);
    }

    #[test]
    fn the_wizard_opens_only_before_completion_or_skip() {
        assert!(Onboarding::auto_open(&init(false, false)));
        assert!(!Onboarding::auto_open(&init(true, false)));
        assert!(!Onboarding::auto_open(&init(false, true)));
        assert!(!Onboarding::auto_open(&init(true, true)));
    }

    #[test]
    fn a_blank_display_name_is_refused_and_keeps_the_step() {
        let mut page = wizard();
        page.display_name = "   ".to_owned();

        let _ = page.update(Message::ProfileSubmitted);

        assert_eq!(page.step(), Step::Profile);
        assert_eq!(page.notice().map(Notice::severity), Some(Severity::Danger));
        assert!(page.profile_input().is_err());
    }

    #[test]
    fn the_profile_trims_lists_and_defaults_the_timezone() {
        let mut page = wizard();
        page.display_name = " 张三 ".to_owned();
        page.aliases = "张三, 张 三，".to_owned();
        page.emails = "me@example.com, , alias@example.com".to_owned();
        page.timezone = "  ".to_owned();

        let input = page.profile_input().expect("valid profile");

        assert_eq!(input.display_name, "张三");
        assert_eq!(input.aliases, vec!["张三", "张 三"]);
        assert_eq!(input.emails, vec!["me@example.com", "alias@example.com"]);
        assert_eq!(input.timezone, DEFAULT_TIMEZONE);
    }

    #[test]
    fn the_account_form_requires_an_address_and_a_secret() {
        let mut page = wizard();
        page.account_email = "not-an-address".to_owned();
        page.account_secret = SecretInput::new("secret");
        assert!(page.account_input().is_err());

        page.account_email = "you@example.com".to_owned();
        page.account_secret.clear();
        assert!(page.account_input().is_err());

        page.account_secret = SecretInput::new("secret");
        page.account_host = "imap.example.com".to_owned();
        let input = page.account_input().expect("valid account");
        assert_eq!(input.label, "you@example.com");
        assert_eq!(input.secret, "secret");
        assert_eq!(
            input.config.get("host").map(String::as_str),
            Some("imap.example.com")
        );
    }

    #[test]
    fn a_skipped_step_moves_on_without_writing() {
        let mut page = wizard();
        let _ = page.update(Message::StepSkipped);
        assert_eq!(page.step(), Step::Account);
        assert_eq!(page.notice(), None);
    }

    #[test]
    fn the_secret_is_cleared_after_the_account_is_saved() {
        let mut page = wizard();
        page.account_secret = SecretInput::new("app-password");

        let _ = page.update(Message::AccountSaved(Ok(())));

        assert!(page.account_secret.is_empty());
        assert_eq!(page.step(), Step::Llm);
    }

    #[test]
    fn a_successful_completion_is_announced_to_the_shell() {
        let mut page = wizard();

        let _ = page.update(Message::CompletionSaved(Ok(init(true, false))));

        assert_eq!(page.next_event(), Some(WizardEvent::Completed));
        assert!(page.init().completed);
        assert_eq!(page.next_event(), None);
    }

    #[test]
    fn a_failed_llm_probe_is_a_danger_notice_with_the_server_detail() {
        let mut page = wizard();

        let _ = page.update(Message::LlmTested(Ok(LlmTestResponse {
            ok: false,
            latency_ms: 0,
            detail: "鉴权失败".to_owned(),
        })));

        let notice = page.notice().expect("notice");
        assert_eq!(notice.severity(), Severity::Danger);
        assert_eq!(notice.text(), "鉴权失败");
    }

    #[test]
    fn the_llm_form_sends_the_key_only_when_typed() {
        let mut page = wizard();
        page.base_url = " https://api.openai.com/v1 ".to_owned();
        page.model = "gpt-4o-mini".to_owned();
        page.llm_store_empty = Some(true);

        let input = page.llm_input().expect("valid gateway");
        assert_eq!(input.base_url, "https://api.openai.com/v1");
        assert_eq!(input.api_key, None);
        assert_eq!(input.is_default, Some(true));

        page.api_key = SecretInput::new("sk-test");
        assert_eq!(
            page.llm_input().expect("valid gateway").api_key.as_deref(),
            Some("sk-test")
        );
    }

    #[test]
    fn a_second_provider_does_not_hijack_the_default() {
        let mut page = wizard();
        page.base_url = "https://api.example.com/v1".to_owned();
        page.model = "m".to_owned();
        page.llm_store_empty = Some(false);

        assert_eq!(
            page.llm_input().expect("valid gateway").is_default,
            Some(false)
        );
    }

    #[test]
    fn an_imap_account_carries_host_port_tls_and_user() {
        let mut page = wizard();
        page.account_email = "me@example.com".to_owned();
        page.account_secret = SecretInput::new("secret");
        page.account_host = " imap.example.com ".to_owned();
        page.account_port = " 993 ".to_owned();
        page.account_user = " me@example.com ".to_owned();

        let config = page.account_input().expect("valid imap").config;

        assert_eq!(
            config.get("host").map(String::as_str),
            Some("imap.example.com")
        );
        assert_eq!(config.get("port").map(String::as_str), Some("993"));
        assert_eq!(config.get("tls").map(String::as_str), Some("true"));
        assert_eq!(
            config.get("user").map(String::as_str),
            Some("me@example.com")
        );
    }

    #[test]
    fn a_pop3_account_defaults_its_tls_port_from_the_toggle() {
        let mut page = wizard();
        page.account_email = "me@example.com".to_owned();
        page.account_secret = SecretInput::new("secret");
        page.account_host = "pop.example.com".to_owned();
        let _ = page.update(Message::ProviderSelected(ProviderChoice(
            MailProvider::Pop3,
        )));
        let _ = page.update(Message::TlsToggled(false));

        let config = page.account_input().expect("valid pop3").config;

        assert_eq!(config.get("port").map(String::as_str), Some("110"));
        assert_eq!(config.get("tls").map(String::as_str), Some("false"));
    }

    #[test]
    fn a_graph_account_requires_client_id_and_defaults_tenant() {
        let mut page = wizard();
        page.account_email = "me@example.com".to_owned();
        page.account_secret = SecretInput::new("refresh-token-placeholder");
        page.provider = MailProvider::Graph;
        assert!(page.account_input().is_err());

        page.account_client_id = "app-id".to_owned();
        let config = page.account_input().expect("valid graph").config;

        assert_eq!(config.get("clientId").map(String::as_str), Some("app-id"));
        assert_eq!(
            config.get("tenant").map(String::as_str),
            Some(DEFAULT_GRAPH_TENANT)
        );
    }

    #[test]
    fn an_ews_account_requires_the_endpoint_and_writes_the_auth_mode() {
        let mut page = wizard();
        page.account_email = "me@example.com".to_owned();
        page.account_secret = SecretInput::new("secret");
        page.provider = MailProvider::Ews;
        assert!(page.account_input().is_err());

        page.account_ews_url = " https://mail.corp/EWS/Exchange.asmx ".to_owned();
        page.account_auth_mode = MailAuthMode::Ntlm;
        page.account_ews_domain = "CORP".to_owned();
        let config = page.account_input().expect("valid ews").config;

        assert_eq!(
            config.get("ewsUrl").map(String::as_str),
            Some("https://mail.corp/EWS/Exchange.asmx")
        );
        assert_eq!(config.get("authMode").map(String::as_str), Some("ntlm"));
        assert_eq!(config.get("ewsDomain").map(String::as_str), Some("CORP"));
    }

    #[test]
    fn discovery_prefills_the_endpoint_the_server_found() {
        let mut page = wizard();
        page.account_email = "me@corp.example".to_owned();

        let _ = page.update(Message::Discovered(Ok(Box::new(DiscoverAccountResponse {
            ok: true,
            kind: mc_shared::api::AutodiscoverKind::ExchangeOnprem,
            provider: Some(MailProvider::Ews),
            config: [(
                "ewsUrl".to_owned(),
                "https://mail.corp/EWS/Exchange.asmx".to_owned(),
            )]
            .into(),
            send: None,
            detail: "发现本地 Exchange".to_owned(),
        }))));

        assert_eq!(page.provider, MailProvider::Ews);
        assert_eq!(page.account_ews_url, "https://mail.corp/EWS/Exchange.asmx");
        assert_eq!(page.notice().map(Notice::severity), Some(Severity::Success));
    }

    #[test]
    fn an_offline_load_shows_the_reason_instead_of_loading_forever() {
        let mut page = wizard();
        let _ = page.load();

        assert!(!page.is_loading());
        assert_eq!(page.notice().map(Notice::severity), Some(Severity::Danger));
    }

    #[test]
    fn a_typed_secret_is_masked_in_the_message_debug() {
        let message = Message::AccountSecretChanged(SecretInput::new("hunter2"));
        let rendered = format!("{message:?}");
        assert!(!rendered.contains("hunter2"));
        assert!(rendered.contains("***"));

        let api = format!("{:?}", Message::ApiKeyChanged(SecretInput::new("sk-live")));
        assert!(!api.contains("sk-live"));
    }

    #[test]
    fn the_open_settings_action_reaches_the_shell() {
        let mut page = wizard();
        let _ = page.update(Message::OpenSettings);
        assert_eq!(page.next_event(), Some(WizardEvent::OpenSettings));
    }
}
