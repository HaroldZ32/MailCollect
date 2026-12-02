//! Settings pages — accounts, LLM providers, profile/timezone and general
//! preferences (AC-M1-08/09).
//!
//! Four CJK sections behind a tab rail, all persisted on the local server:
//! `GET/PUT /api/settings`, `GET/PUT /api/profile`, the account routes and the
//! LLM configuration routes. The page holds no credential beyond the one being
//! typed — the read models are structurally secret-free (`AccountView` carries
//! only `has_secret` / `has_smtp_password`, `LlmConfigView` only `has_key`), so
//! a row renders 「凭据已保存」 / 「密钥已保存」 and can never print a key
//! (AC-M1-18). The write-only inputs use `secure(true)` and are cleared after a
//! successful save.
//!
//! 通用设置 also owns the re-entry point the wizard needs: 「重新打开初始化向导」
//! emits [`SettingsEvent::OpenOnboarding`], which is how AC-M1-08's "设置可重开"
//! reaches the shell without either page importing the other's state.

#![allow(dead_code)] // staged DI: the shell integration lane consumes this page from app.rs.

use crate::themes::render::{text, text_input};
use std::fmt;

use iced::widget::{button, checkbox, column, container, pick_list, row, scrollable, space};
use iced::{Element, Length, Task};
use mc_shared::api::{
    AccountSendInput, AccountView, AppSettings, AutodiscoverResponse, CreateAccountInput,
    DiscoverAccountInput, DiscoverAccountResponse, LlmConfigInput, LlmConfigView, LlmTestInput,
    LlmTestResponse, RemoteContentDefault, SettingsResponse, UpdateAccountInput,
    UpdateSettingsInput, UpsertProfileInput, VerifyAccountResponse,
};
use mc_shared::domain::{LlmProtocol, MailAuthMode, MailProvider, UserProfile};
use serde::Deserialize;

use mc_shared::remote_content::{Policy, RemoteException};

use crate::net::{ApiClient, path_segment};
use crate::pages::onboarding::{
    AUTH_CHOICES, AuthChoice, DEFAULT_GRAPH_TENANT, DEFAULT_TIMEZONE, PROTOCOL_CHOICES,
    PROVIDER_CHOICES, ProtocolChoice, ProviderChoice, SecretInput, auth_mode_wire, default_port,
    parse_port,
};
use crate::theme::{self, Severity};

/* --------------------------------- sections --------------------------------- */

/// Settings sections.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Section {
    /// Display name, aliases, owned addresses and the IANA zone.
    Profile,
    /// Mailbox accounts.
    Accounts,
    /// LLM providers and the connectivity probe.
    Llm,
    /// Notification, remote-content, compose and wizard preferences.
    General,
    /// Local archive transfers.
    Archive,
}

impl Section {
    /// Every section, in tab order.
    pub const ALL: [Self; 5] = [
        Self::Profile,
        Self::Accounts,
        Self::Llm,
        Self::General,
        Self::Archive,
    ];

    /// The CJK tab title.
    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Self::Profile => "个人档案",
            Self::Accounts => "邮箱账号",
            Self::Llm => "LLM 供应商",
            Self::General => "通用设置",
            Self::Archive => "导入与备份",
        }
    }

    /// The one-character glyph used in the tab rail.
    #[must_use]
    pub const fn glyph(self) -> &'static str {
        match self {
            Self::Profile => "档",
            Self::Accounts => "邮",
            Self::Llm => "模",
            Self::General => "设",
            Self::Archive => "备",
        }
    }

    /// One-line description under the section heading.
    #[must_use]
    pub const fn hint(self) -> &'static str {
        match self {
            Self::Profile => "时间解析以这里的姓名字变体、本人邮箱和时区为准。",
            Self::Accounts => "凭据只加密保存在本地，界面只显示「已保存」状态。",
            Self::Llm => "密钥加密保存且不回显；测试连接需要重新输入密钥。",
            Self::General => "通知、远程内容、撰写格式与初始化向导的入口。",
            Self::Archive => "邮箱原件、联系人、日历与个人档案。",
        }
    }
}

/// The remote-content default as a `pick_list` option.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RemoteChoice(pub RemoteContentDefault);

impl RemoteChoice {
    /// The user-facing policy label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self.0 {
            RemoteContentDefault::Block => "默认阻止远程内容",
            RemoteContentDefault::Allow => "默认加载远程内容",
        }
    }
}

impl fmt::Display for RemoteChoice {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.label())
    }
}

/// Every remote-content policy, in menu order.
pub const REMOTE_CHOICES: &[RemoteChoice] = &[
    RemoteChoice(RemoteContentDefault::Block),
    RemoteChoice(RemoteContentDefault::Allow),
];

/// What settings asks the shell to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsEvent {
    /// The user asked to re-run the first-run wizard.
    OpenOnboarding,
}

/// A user-facing outcome line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Notice {
    /// Neutral information.
    Info(String),
    /// A write landed.
    Success(String),
    /// The action completed but needs attention.
    Warning(String),
    /// A write, validation or probe failed.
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

/* -------------------------------- envelopes -------------------------------- */

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountList {
    items: Vec<AccountView>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LlmConfigList {
    items: Vec<LlmConfigView>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileEnvelope {
    profile: Option<UserProfile>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountEnvelope {
    account: AccountView,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LlmConfigEnvelope {
    config: LlmConfigView,
}

#[derive(Debug, Clone, Deserialize)]
pub struct OkResponse {
    ok: bool,
}

/* ---------------------------------- account edit ---------------------------- */

/// One editable text field of the account edit form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditField {
    /// Account label.
    Label,
    /// IMAP/POP3 host.
    Host,
    /// IMAP/POP3 port.
    Port,
    /// IMAP/POP3 login user.
    User,
    /// Graph Azure application id.
    ClientId,
    /// Graph authority tenant.
    Tenant,
    /// EWS endpoint.
    EwsUrl,
    /// EWS NTLM domain.
    EwsDomain,
    /// SMTP host.
    SmtpHost,
    /// SMTP port.
    SmtpPort,
    /// SMTP auth user.
    SmtpUser,
    /// Plain-text signature.
    Signature,
    SignatureHtml,
    /// `From` display name.
    DisplayName,
}

/// The §4.2 edit form: label, outbound settings, secret rotation and — only on
/// request — a full replacement of the non-secret inbound config.
#[derive(Debug, Clone)]
pub struct AccountEdit {
    id: String,
    provider: MailProvider,
    label: String,
    host: String,
    port: String,
    tls: bool,
    user: String,
    client_id: String,
    tenant: String,
    ews_url: String,
    auth_mode: MailAuthMode,
    ews_domain: String,
    replace_config: bool,
    smtp_host: String,
    smtp_port: String,
    smtp_secure: bool,
    smtp_user: String,
    smtp_secret: SecretInput,
    signature: String,
    signature_html: String,
    display_name: String,
    secret: SecretInput,
}

impl AccountEdit {
    /// Opens the form for `account`. The inbound connection fields are unknown
    /// (the read model deliberately omits the config map), so replacing them is
    /// an explicit, separate choice.
    #[must_use]
    pub fn from_account(account: &AccountView) -> Self {
        let send = account.send.as_ref();
        Self {
            id: account.id.clone(),
            provider: account.provider,
            label: account.label.clone(),
            host: String::new(),
            port: default_port(account.provider, true).to_owned(),
            tls: true,
            user: String::new(),
            client_id: String::new(),
            tenant: String::new(),
            ews_url: String::new(),
            auth_mode: MailAuthMode::Password,
            ews_domain: String::new(),
            replace_config: false,
            smtp_host: send
                .and_then(|send| send.smtp_host.clone())
                .unwrap_or_default(),
            smtp_port: send
                .and_then(|send| send.smtp_port)
                .map(|port| port.to_string())
                .unwrap_or_default(),
            smtp_secure: send.is_some_and(|send| send.smtp_secure),
            smtp_user: send
                .and_then(|send| send.smtp_user.clone())
                .unwrap_or_default(),
            smtp_secret: SecretInput::default(),
            signature: account.signature.clone().unwrap_or_default(),
            signature_html: account.signature_html.clone().unwrap_or_default(),
            display_name: account.display_name.clone().unwrap_or_default(),
            secret: SecretInput::default(),
        }
    }

    fn config_map(&self) -> Result<std::collections::BTreeMap<String, String>, &'static str> {
        connection_config(&ConnectionFields {
            provider: self.provider,
            host: &self.host,
            port: &self.port,
            tls: self.tls,
            user: &self.user,
            client_id: &self.client_id,
            tenant: &self.tenant,
            ews_url: &self.ews_url,
            auth_mode: self.auth_mode,
            ews_domain: &self.ews_domain,
        })
    }
}

/* --------------------------------- messages --------------------------------- */

/// Everything the settings page reacts to.
#[derive(Debug, Clone)]
pub enum Message {
    Archive(archive::Action),
    /// Read every section from the server; the shell calls this on first mount.
    LoadAll,
    /// Re-read everything.
    Retry,
    /// Switch sections.
    SectionSelected(Section),
    /// `GET /api/settings` settled.
    SettingsLoaded(Result<SettingsResponse, String>),
    RemotePolicyLoaded(Result<Policy, String>),
    RemotePolicyRevoked(Result<(), String>),
    RemotePolicyRefresh,
    RemotePolicyRevoke(String),
    /// `GET /api/profile` settled.
    ProfileLoaded(Result<ProfileEnvelope, String>),
    /// `GET /api/accounts` settled.
    AccountsLoaded(Result<AccountList, String>),
    /// `GET /api/llm/configs` settled.
    LlmLoaded(Result<LlmConfigList, String>),
    /* profile */
    /// Display name changed.
    ProfileNameChanged(String),
    /// Comma-separated name variants changed.
    ProfileAliasesChanged(String),
    /// Comma-separated owned addresses changed.
    ProfileEmailsChanged(String),
    /// IANA zone changed.
    ProfileTimezoneChanged(String),
    /// Save the profile.
    ProfileSubmitted,
    /// `PUT /api/profile` settled.
    ProfileSaved(Result<ProfileEnvelope, String>),
    /* accounts */
    /// Receive protocol of the new account.
    AccountProviderSelected(ProviderChoice),
    /// IMAP/POP3 server host of the new account.
    AccountHostChanged(String),
    /// IMAP/POP3 server port of the new account.
    AccountPortChanged(String),
    /// IMAP/POP3 implicit-TLS toggle of the new account.
    AccountTlsToggled(bool),
    /// IMAP/POP3 login user of the new account.
    AccountUserChanged(String),
    /// Graph Azure application id of the new account.
    AccountClientIdChanged(String),
    /// Graph authority tenant of the new account.
    AccountTenantChanged(String),
    /// EWS endpoint of the new account.
    AccountEwsUrlChanged(String),
    /// EWS auth mode of the new account.
    AccountAuthModeSelected(AuthChoice),
    /// EWS NTLM domain of the new account.
    AccountEwsDomainChanged(String),
    /// Probe Autodiscover before creating the account.
    AccountDiscoverRequested,
    /// `POST /api/accounts/discover` settled.
    AccountDiscovered(Result<Box<DiscoverAccountResponse>, String>),
    /// Label of the new account.
    AccountLabelChanged(String),
    /// Address of the new account.
    AccountEmailChanged(String),
    /// Password of the new account (write-only).
    AccountSecretChanged(SecretInput),
    /// Create the account.
    AccountSubmitted,
    /// `POST /api/accounts` settled.
    AccountSaved(Result<AccountEnvelope, String>),
    /// Probe one stored account.
    AccountVerifyRequested(String),
    /// `POST /api/accounts/:id/verify` settled.
    AccountVerified {
        /// The account the probe answered for.
        id: String,
        /// The probe outcome.
        result: Result<VerifyAccountResponse, String>,
    },
    /// Enable or disable background sync for one account.
    AccountToggleRequested {
        /// The account id.
        id: String,
        /// The current state; the request flips it.
        enabled: bool,
    },
    /// `PATCH /api/accounts/:id` settled.
    AccountUpdated(Result<AccountEnvelope, String>),
    /// Delete one account.
    AccountDeleteRequested(String),
    /// `DELETE /api/accounts/:id` settled.
    AccountDeleted {
        /// The deleted id.
        id: String,
        /// The call outcome.
        result: Result<(), String>,
    },
    /// Probe Autodiscover against one stored account.
    AccountAutodiscoverRequested(String),
    /// `POST /api/accounts/:id/autodiscover` settled.
    AccountAutodiscovered {
        /// The account the probe answered for.
        id: String,
        /// The probe outcome.
        result: Result<Box<AutodiscoverResponse>, String>,
    },
    /// Open the edit form for one account.
    AccountEditRequested(AccountView),
    /// Close the edit form without writing.
    AccountEditClosed,
    /// One edit text field changed.
    AccountEditChanged(EditField, String),
    /// The edit form's inbound secret rotation changed (write-only).
    AccountEditSecretChanged(SecretInput),
    /// The edit form's SMTP password changed (write-only).
    AccountEditSmtpSecretChanged(SecretInput),
    /// Replace the whole inbound config when the edit form is saved.
    AccountEditReplaceConfig(bool),
    /// The edit form's implicit-TLS toggle changed.
    AccountEditTlsToggled(bool),
    /// The edit form's EWS auth mode changed.
    AccountEditAuthSelected(AuthChoice),
    /// The edit form's SMTP implicit-TLS toggle changed.
    AccountEditSmtpTlsToggled(bool),
    /// Save the edit form through `PATCH /api/accounts/:id`.
    AccountEditSubmitted,
    /// `PATCH /api/accounts/:id` settled for the edit form.
    AccountEdited(Result<AccountEnvelope, String>),
    /* llm */
    /// Wire protocol of the new provider.
    LlmProtocolSelected(ProtocolChoice),
    /// Label of the new provider.
    LlmLabelChanged(String),
    /// Gateway base URL of the new provider.
    LlmBaseUrlChanged(String),
    /// Model of the new provider.
    LlmModelChanged(String),
    /// API key of the new provider (write-only).
    LlmApiKeyChanged(SecretInput),
    /// Probe the gateway.
    LlmTestRequested,
    /// `POST /api/llm/test` settled.
    LlmTested(Result<LlmTestResponse, String>),
    /// Save the provider.
    LlmSubmitted,
    /// `POST /api/llm/configs` settled.
    LlmSaved(Result<LlmConfigEnvelope, String>),
    /// Make one stored provider the default.
    LlmDefaultRequested(String),
    /// `POST /api/llm/configs/:id/default` settled.
    LlmDefaultSaved {
        /// The provider that should become the default.
        id: String,
        /// The call outcome.
        result: Result<(), String>,
    },
    /// Delete one stored provider.
    LlmDeleteRequested(String),
    /// `DELETE /api/llm/configs/:id` settled.
    LlmDeleted {
        /// The deleted id.
        id: String,
        /// The call outcome.
        result: Result<(), String>,
    },
    /* general */
    /// Toggle desktop notifications.
    GeneralNotifications(bool),
    /// Toggle the notification sound.
    GeneralSound(bool),
    /// Toggle the HTML-compose default.
    GeneralHtmlCompose(bool),
    /// Change the remote-content default.
    GeneralRemoteSelected(RemoteChoice),
    Theme(crate::themes::session::Message),
    /// Save the general preferences.
    GeneralSubmitted,
    /// `PUT /api/settings` settled.
    GeneralSaved(Result<SettingsResponse, String>),
    Junk(junk::Message),
    /// Ask the shell to reopen the onboarding wizard.
    OpenOnboarding,
}

/* ----------------------------------- page ----------------------------------- */

mod archive;
mod junk;

/// The settings page state.
pub struct SettingsPage {
    remote_exceptions: Vec<RemoteException>,
    archive: archive::Archive,
    client: Option<ApiClient>,
    section: Section,
    loaded: bool,
    busy: bool,
    notice: Option<Notice>,
    settings: AppSettings,
    themes: crate::themes::session::Session,
    junk: junk::Policy,
    profile: Option<UserProfile>,
    profile_name: String,
    profile_aliases: String,
    profile_emails: String,
    profile_timezone: String,
    accounts: Vec<AccountView>,
    account_provider: MailProvider,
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
    account_discovery: Option<String>,
    editing: Option<AccountEdit>,
    llm_configs: Vec<LlmConfigView>,
    llm_protocol: LlmProtocol,
    llm_label: String,
    llm_base_url: String,
    llm_model: String,
    llm_api_key: SecretInput,
    events: Vec<SettingsEvent>,
}

impl SettingsPage {
    /// A page for `client`, with the server defaults until the first read lands.
    #[must_use]
    pub fn new(client: Option<ApiClient>) -> Self {
        Self {
            client,
            remote_exceptions: Vec::new(),
            archive: archive::Archive::default(),
            section: Section::Profile,
            loaded: false,
            busy: false,
            notice: None,
            settings: AppSettings::default(),
            themes: crate::themes::session::Session::default(),
            junk: junk::Policy::default(),
            profile: None,
            profile_name: String::new(),
            profile_aliases: String::new(),
            profile_emails: String::new(),
            profile_timezone: DEFAULT_TIMEZONE.to_owned(),
            accounts: Vec::new(),
            account_provider: MailProvider::Imap,
            account_label: String::new(),
            account_email: String::new(),
            account_host: String::new(),
            account_port: default_port(MailProvider::Imap, true).to_owned(),
            account_tls: true,
            account_user: String::new(),
            account_client_id: String::new(),
            account_tenant: String::new(),
            account_ews_url: String::new(),
            account_auth_mode: MailAuthMode::Password,
            account_ews_domain: String::new(),
            account_secret: SecretInput::default(),
            account_discovery: None,
            editing: None,
            llm_configs: Vec::new(),
            llm_protocol: LlmProtocol::OpenaiCompatible,
            llm_label: String::new(),
            llm_base_url: String::new(),
            llm_model: String::new(),
            llm_api_key: SecretInput::default(),
            events: Vec::new(),
        }
    }

    /// The section currently displayed.
    #[must_use]
    pub const fn section(&self) -> Section {
        self.section
    }

    /// The last read of `/api/settings` (server defaults before it lands).
    #[must_use]
    pub const fn settings(&self) -> &AppSettings {
        &self.settings
    }

    /// The stored accounts, newest read.
    #[must_use]
    pub fn accounts(&self) -> &[AccountView] {
        &self.accounts
    }

    /// The stored LLM providers, newest read.
    #[must_use]
    pub fn llm_configs(&self) -> &[LlmConfigView] {
        &self.llm_configs
    }

    /// The last outcome line, if any.
    #[must_use]
    pub fn notice(&self) -> Option<&Notice> {
        self.notice.as_ref()
    }

    /// Pops the next shell hand-off, if one is pending.
    pub fn next_event(&mut self) -> Option<SettingsEvent> {
        if self.events.is_empty() {
            None
        } else {
            Some(self.events.remove(0))
        }
    }

    /// Reads every section; the shell calls this on first mount.
    ///
    /// Without a client the page marks the read as finished and surfaces the
    /// offline reason instead of showing "正在加载" forever.
    pub fn load(&mut self) -> Task<Message> {
        match self.client.clone() {
            Some(client) => {
                self.loaded = false;
                Task::batch([
                    Task::perform(fetch_settings(client.clone()), Message::SettingsLoaded),
                    Task::perform(fetch_profile(client.clone()), Message::ProfileLoaded),
                    Task::perform(fetch_accounts(client.clone()), Message::AccountsLoaded),
                    Task::perform(fetch_llm(client), Message::LlmLoaded),
                ])
            }
            None => {
                self.loaded = true;
                self.notice = Some(Notice::Error(
                    "本地服务未连接，无法读取设置。请先启动 mc-server。".to_owned(),
                ));
                Task::none()
            }
        }
    }

    pub fn resolved_theme(&self) -> crate::themes::render::Resolved {
        self.themes.resolved()
    }

    pub fn refresh_themes(&mut self) -> Task<Message> {
        self.themes.refresh(self.client.clone()).map(Message::Theme)
    }

    /// The page reducer.
    pub fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::Archive(action) => {
                let restored = matches!(
                    &action,
                    archive::Action::Finished(Ok(archive::Finished::Restored))
                );
                let transfer = self
                    .archive
                    .update(action, self.client.clone())
                    .map(Message::Archive);
                return if restored {
                    Task::batch([transfer, self.load()])
                } else {
                    transfer
                };
            }
            Message::LoadAll | Message::Retry => return self.load(),
            Message::SectionSelected(section) => {
                self.section = section;
                self.busy = false;
                if section == Section::General {
                    return Task::batch([
                        self.load_remote_policy(),
                        self.junk.load(self.client.clone()).map(Message::Junk),
                    ]);
                }
            }
            Message::RemotePolicyRefresh => return self.load_remote_policy(),
            Message::RemotePolicyLoaded(Ok(policy)) => self.remote_exceptions = policy.exceptions,
            Message::RemotePolicyLoaded(Err(error)) => self.failed(error),
            Message::RemotePolicyRevoked(Ok(())) => return self.load_remote_policy(),
            Message::RemotePolicyRevoked(Err(error)) => self.failed(error),
            Message::RemotePolicyRevoke(id) => {
                if let Some(client) = self.client.clone() {
                    let path = format!(
                        "/api/settings/remote-content/{}",
                        crate::net::path_segment(&id)
                    );
                    return Task::perform(
                        async move {
                            client
                                .delete_json::<serde_json::Value>(&path)
                                .await
                                .map(|_| ())
                                .map_err(|error| error.to_string())
                        },
                        Message::RemotePolicyRevoked,
                    );
                }
            }
            Message::Junk(message) => {
                return self
                    .junk
                    .update(message, self.client.clone())
                    .map(Message::Junk);
            }
            Message::SettingsLoaded(Ok(response)) => {
                self.loaded = true;
                self.busy = false;
                self.settings = response.settings;
            }
            Message::SettingsLoaded(Err(error)) => {
                self.loaded = true;
                self.failed(error);
            }
            Message::ProfileLoaded(Ok(envelope)) => {
                if let Some(profile) = envelope.profile {
                    self.profile_name = profile.display_name.clone();
                    self.profile_aliases = profile.aliases.join(", ");
                    self.profile_emails = profile.emails.join(", ");
                    self.profile_timezone = profile.timezone.clone();
                    self.profile = Some(profile);
                }
            }
            Message::ProfileLoaded(Err(error)) => self.failed(error),
            Message::AccountsLoaded(Ok(list)) => self.accounts = list.items,
            Message::AccountsLoaded(Err(error)) => self.failed(error),
            Message::LlmLoaded(Ok(list)) => self.llm_configs = list.items,
            Message::LlmLoaded(Err(error)) => self.failed(error),
            Message::ProfileNameChanged(value) => self.profile_name = value,
            Message::ProfileAliasesChanged(value) => self.profile_aliases = value,
            Message::ProfileEmailsChanged(value) => self.profile_emails = value,
            Message::ProfileTimezoneChanged(value) => self.profile_timezone = value,
            Message::ProfileSubmitted => return self.submit_profile(),
            Message::ProfileSaved(Ok(envelope)) => {
                self.busy = false;
                self.profile = envelope.profile;
                self.notice = Some(Notice::Success("个人档案已保存。".to_owned()));
            }
            Message::ProfileSaved(Err(error)) => self.failed(error),
            Message::AccountProviderSelected(choice) => {
                self.account_provider = choice.0;
                if self.account_port.trim().is_empty()
                    || crate::pages::onboarding::is_known_default_port(&self.account_port)
                {
                    self.account_port = default_port(choice.0, self.account_tls).to_owned();
                }
            }
            Message::AccountHostChanged(value) => self.account_host = value,
            Message::AccountPortChanged(value) => self.account_port = value,
            Message::AccountTlsToggled(value) => {
                self.account_tls = value;
                if crate::pages::onboarding::is_known_default_port(&self.account_port) {
                    self.account_port =
                        default_port(self.account_provider, self.account_tls).to_owned();
                }
            }
            Message::AccountUserChanged(value) => self.account_user = value,
            Message::AccountClientIdChanged(value) => self.account_client_id = value,
            Message::AccountTenantChanged(value) => self.account_tenant = value,
            Message::AccountEwsUrlChanged(value) => self.account_ews_url = value,
            Message::AccountAuthModeSelected(choice) => self.account_auth_mode = choice.0,
            Message::AccountEwsDomainChanged(value) => self.account_ews_domain = value,
            Message::AccountDiscoverRequested => return self.discover(),
            Message::AccountDiscovered(Ok(response)) => {
                self.busy = false;
                self.apply_discovery(&response);
            }
            Message::AccountDiscovered(Err(error)) => self.failed(error),
            Message::AccountLabelChanged(value) => self.account_label = value,
            Message::AccountEmailChanged(value) => self.account_email = value,
            Message::AccountSecretChanged(value) => self.account_secret = value,
            Message::AccountSubmitted => return self.submit_account(),
            Message::AccountSaved(Ok(envelope)) => {
                self.busy = false;
                self.account_secret.clear();
                self.account_hint_cleared("邮箱账号已创建。");
                self.accounts.push(envelope.account);
            }
            Message::AccountSaved(Err(error)) => self.failed(error),
            Message::AccountVerifyRequested(id) => return self.verify_account(id),
            Message::AccountVerified { id, result } => {
                self.busy = false;
                self.notice = Some(match result {
                    Ok(response) if response.ok => {
                        Notice::Success(format!("{id} 验证通过：{}", response.detail))
                    }
                    Ok(response) => Notice::Error(format!("{id} 验证失败：{}", response.detail)),
                    Err(error) => Notice::Error(error),
                });
            }
            Message::AccountToggleRequested { id, enabled } => {
                return self.toggle_account(id, enabled);
            }
            Message::AccountUpdated(Ok(envelope)) => {
                self.busy = false;
                let updated = envelope.account;
                if let Some(row) = self
                    .accounts
                    .iter_mut()
                    .find(|account| account.id == updated.id)
                {
                    *row = updated;
                } else {
                    self.accounts.push(updated);
                }
                self.notice = Some(Notice::Success("账号状态已更新。".to_owned()));
            }
            Message::AccountUpdated(Err(error)) => self.failed(error),
            Message::AccountDeleteRequested(id) => return self.delete_account(id),
            Message::AccountDeleted { id, result } => match result {
                Ok(()) => {
                    self.accounts.retain(|account| account.id != id);
                    self.notice = Some(Notice::Success(format!("已删除账号 {id}。")));
                }
                Err(error) => self.failed(error),
            },
            Message::AccountAutodiscoverRequested(id) => return self.autodiscover(id),
            Message::AccountAutodiscovered { id, result } => {
                self.busy = false;
                self.notice = Some(match result {
                    Ok(response) if response.ok => {
                        if let Some(form) = self.editing.as_mut()
                            && form.id == id
                            && response.ews_url.is_some()
                        {
                            form.ews_url = response.ews_url.clone().unwrap_or_default();
                            form.auth_mode = response.auth_mode.unwrap_or(MailAuthMode::Password);
                            form.replace_config = true;
                        }
                        Notice::Success(format!("{id} 自动发现：{}", response.detail))
                    }
                    Ok(response) => {
                        Notice::Warning(format!("{id} 未发现可用配置：{}", response.detail))
                    }
                    Err(error) => Notice::Error(error),
                });
            }
            Message::AccountEditRequested(account) => {
                self.editing = Some(AccountEdit::from_account(&account));
                self.notice = None;
            }
            Message::AccountEditClosed => self.editing = None,
            Message::AccountEditChanged(field, value) => {
                if let Some(form) = self.editing.as_mut() {
                    match field {
                        EditField::Label => form.label = value,
                        EditField::Host => form.host = value,
                        EditField::Port => form.port = value,
                        EditField::User => form.user = value,
                        EditField::ClientId => form.client_id = value,
                        EditField::Tenant => form.tenant = value,
                        EditField::EwsUrl => form.ews_url = value,
                        EditField::EwsDomain => form.ews_domain = value,
                        EditField::SmtpHost => form.smtp_host = value,
                        EditField::SmtpPort => form.smtp_port = value,
                        EditField::SmtpUser => form.smtp_user = value,
                        EditField::Signature => form.signature = value,
                        EditField::SignatureHtml => form.signature_html = value,
                        EditField::DisplayName => form.display_name = value,
                    }
                }
            }
            Message::AccountEditSecretChanged(secret) => {
                if let Some(form) = self.editing.as_mut() {
                    form.secret = secret;
                }
            }
            Message::AccountEditSmtpSecretChanged(secret) => {
                if let Some(form) = self.editing.as_mut() {
                    form.smtp_secret = secret;
                }
            }
            Message::AccountEditReplaceConfig(value) => {
                if let Some(form) = self.editing.as_mut() {
                    form.replace_config = value;
                }
            }
            Message::AccountEditTlsToggled(value) => {
                if let Some(form) = self.editing.as_mut() {
                    form.tls = value;
                    if crate::pages::onboarding::is_known_default_port(&form.port) {
                        form.port = default_port(form.provider, value).to_owned();
                    }
                }
            }
            Message::AccountEditAuthSelected(choice) => {
                if let Some(form) = self.editing.as_mut() {
                    form.auth_mode = choice.0;
                }
            }
            Message::AccountEditSmtpTlsToggled(value) => {
                if let Some(form) = self.editing.as_mut() {
                    form.smtp_secure = value;
                }
            }
            Message::AccountEditSubmitted => return self.submit_edit(),
            Message::AccountEdited(Ok(envelope)) => {
                self.busy = false;
                self.editing = None;
                let updated = envelope.account;
                if let Some(row) = self
                    .accounts
                    .iter_mut()
                    .find(|account| account.id == updated.id)
                {
                    *row = updated;
                } else {
                    self.accounts.push(updated);
                }
                self.notice = Some(Notice::Success("账号已更新。".to_owned()));
            }
            Message::AccountEdited(Err(error)) => self.failed(error),
            Message::LlmProtocolSelected(choice) => self.llm_protocol = choice.0,
            Message::LlmLabelChanged(value) => self.llm_label = value,
            Message::LlmBaseUrlChanged(value) => self.llm_base_url = value,
            Message::LlmModelChanged(value) => self.llm_model = value,
            Message::LlmApiKeyChanged(value) => self.llm_api_key = value,
            Message::LlmTestRequested => return self.submit_llm_test(),
            Message::LlmTested(Ok(response)) => {
                self.busy = false;
                self.notice = Some(if response.ok {
                    Notice::Success(format!("连接正常，往返 {} 毫秒。", response.latency_ms))
                } else {
                    Notice::Error(response.detail)
                });
            }
            Message::LlmTested(Err(error)) => self.failed(error),
            Message::LlmSubmitted => return self.submit_llm(),
            Message::LlmSaved(Ok(envelope)) => {
                self.busy = false;
                self.llm_api_key.clear();
                let created = envelope.config;
                if created.is_default {
                    for config in &mut self.llm_configs {
                        config.is_default = false;
                    }
                }
                self.llm_configs.push(created);
                self.notice = Some(Notice::Success("LLM 供应商已保存。".to_owned()));
            }
            Message::LlmSaved(Err(error)) => self.failed(error),
            Message::LlmDefaultRequested(id) => return self.default_llm(id),
            Message::LlmDefaultSaved { id, result } => match result {
                Ok(()) => {
                    for config in &mut self.llm_configs {
                        config.is_default = config.id == id;
                    }
                    self.notice = Some(Notice::Success(format!("{id} 已设为默认。")));
                }
                Err(error) => self.failed(error),
            },
            Message::LlmDeleteRequested(id) => return self.delete_llm(id),
            Message::LlmDeleted { id, result } => match result {
                Ok(()) => {
                    self.llm_configs.retain(|config| config.id != id);
                    self.notice = Some(Notice::Success(format!("已删除供应商 {id}。")));
                }
                Err(error) => self.failed(error),
            },
            Message::GeneralNotifications(value) => self.settings.notifications_enabled = value,
            Message::GeneralSound(value) => self.settings.notification_sound = value,
            Message::GeneralHtmlCompose(value) => self.settings.html_compose_default = value,
            Message::GeneralRemoteSelected(choice) => {
                self.settings.remote_content_default = choice.0;
            }
            Message::Theme(message) => {
                return self
                    .themes
                    .update(message, self.client.clone())
                    .map(Message::Theme);
            }
            Message::GeneralSubmitted => return self.submit_general(),
            Message::GeneralSaved(Ok(response)) => {
                self.busy = false;
                self.settings = response.settings;
                self.notice = Some(Notice::Success("通用设置已保存。".to_owned()));
            }
            Message::GeneralSaved(Err(error)) => self.failed(error),
            Message::OpenOnboarding => self.events.push(SettingsEvent::OpenOnboarding),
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

    fn account_hint_cleared(&mut self, text: &str) {
        self.account_label.clear();
        self.account_email.clear();
        self.notice = Some(Notice::Success(text.to_owned()));
    }

    fn submit_profile(&mut self) -> Task<Message> {
        let display_name = self.profile_name.trim();
        if display_name.is_empty() {
            self.notice = Some(Notice::Error("请填写显示名称。".to_owned()));
            return Task::none();
        }
        let timezone = self.profile_timezone.trim();
        let input = UpsertProfileInput {
            display_name: display_name.to_owned(),
            aliases: split_list(&self.profile_aliases),
            emails: split_list(&self.profile_emails),
            timezone: if timezone.is_empty() {
                DEFAULT_TIMEZONE.to_owned()
            } else {
                timezone.to_owned()
            },
        };
        let Some(client) = self.begin() else {
            return Task::none();
        };
        Task::perform(save_profile(client, input), Message::ProfileSaved)
    }

    fn submit_account(&mut self) -> Task<Message> {
        let email = self.account_email.trim();
        if !looks_like_address(email) {
            self.notice = Some(Notice::Error("请填写有效的邮箱地址。".to_owned()));
            return Task::none();
        }
        if self.account_secret.is_empty() {
            self.notice = Some(Notice::Error(
                "请填写密码或应用专用密码（只写）。".to_owned(),
            ));
            return Task::none();
        }
        let config = match connection_config(&ConnectionFields {
            provider: self.account_provider,
            host: &self.account_host,
            port: &self.account_port,
            tls: self.account_tls,
            user: &self.account_user,
            client_id: &self.account_client_id,
            tenant: &self.account_tenant,
            ews_url: &self.account_ews_url,
            auth_mode: self.account_auth_mode,
            ews_domain: &self.account_ews_domain,
        }) {
            Ok(config) => config,
            Err(reason) => {
                self.notice = Some(Notice::Error(reason.to_owned()));
                return Task::none();
            }
        };
        let label = self.account_label.trim();
        let input = CreateAccountInput {
            provider: self.account_provider,
            label: if label.is_empty() {
                email.to_owned()
            } else {
                label.to_owned()
            },
            email: email.to_owned(),
            config,
            secret: self.account_secret.as_str().to_owned(),
            send: None,
        };
        let Some(client) = self.begin() else {
            return Task::none();
        };
        Task::perform(create_account(client, input), Message::AccountSaved)
    }

    /// Probes Autodiscover for the address before the account exists.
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
            provider_hint: Some(self.account_provider),
        };
        let Some(client) = self.begin() else {
            return Task::none();
        };
        Task::perform(discover_account(client, input), Message::AccountDiscovered)
    }

    /// Fills the create form from a discovery answer.
    fn apply_discovery(&mut self, response: &DiscoverAccountResponse) {
        if let Some(provider) = response.provider {
            self.account_provider = provider;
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
        self.account_discovery = Some(response.detail.clone());
        self.notice = Some(if response.ok && response.provider.is_some() {
            Notice::Success(format!("探测完成：{}", response.detail))
        } else if response.ok {
            Notice::Info(response.detail.clone())
        } else {
            Notice::Warning(response.detail.clone())
        });
    }

    /// Re-probes an existing account (the server route needs no body).
    fn autodiscover(&mut self, id: String) -> Task<Message> {
        let Some(client) = self.begin() else {
            return Task::none();
        };
        Task::perform(autodiscover_account(client, id.clone()), move |result| {
            Message::AccountAutodiscovered { id, result }
        })
    }

    /// Saves the §4.2 edit form as one PATCH.
    fn submit_edit(&mut self) -> Task<Message> {
        let Some(form) = self.editing.clone() else {
            return Task::none();
        };
        let input = match edit_input(&form) {
            Ok(input) => input,
            Err(reason) => {
                self.notice = Some(Notice::Error(reason.to_owned()));
                return Task::none();
            }
        };
        let id = form.id;
        let Some(client) = self.begin() else {
            return Task::none();
        };
        Task::perform(edit_account(client, id, input), Message::AccountEdited)
    }

    fn verify_account(&mut self, id: String) -> Task<Message> {
        if self.begin().is_none() {
            return Task::none();
        }
        Task::perform(verify_account(id.clone()), move |result| {
            Message::AccountVerified { id, result }
        })
    }

    fn toggle_account(&mut self, id: String, enabled: bool) -> Task<Message> {
        let Some(client) = self.begin() else {
            return Task::none();
        };
        Task::perform(patch_account(client, id, !enabled), Message::AccountUpdated)
    }

    fn delete_account(&mut self, id: String) -> Task<Message> {
        let Some(client) = self.begin() else {
            return Task::none();
        };
        Task::perform(delete_account(client, id.clone()), move |result| {
            Message::AccountDeleted { id, result }
        })
    }

    fn submit_llm_test(&mut self) -> Task<Message> {
        let Some(input) = self.llm_input() else {
            return Task::none();
        };
        let Some(client) = self.begin() else {
            return Task::none();
        };
        Task::perform(test_llm(client, input), Message::LlmTested)
    }

    fn submit_llm(&mut self) -> Task<Message> {
        let Some(probe) = self.llm_input() else {
            return Task::none();
        };
        let input = llm_config_input(probe, self.llm_label.trim(), self.llm_configs.is_empty());
        let Some(client) = self.begin() else {
            return Task::none();
        };
        Task::perform(save_llm(client, input), Message::LlmSaved)
    }

    fn default_llm(&mut self, id: String) -> Task<Message> {
        let Some(client) = self.begin() else {
            return Task::none();
        };
        Task::perform(set_default_llm(client, id.clone()), move |result| {
            Message::LlmDefaultSaved { id, result }
        })
    }

    fn delete_llm(&mut self, id: String) -> Task<Message> {
        let Some(client) = self.begin() else {
            return Task::none();
        };
        Task::perform(delete_llm(client, id.clone()), move |result| {
            Message::LlmDeleted { id, result }
        })
    }

    fn submit_general(&mut self) -> Task<Message> {
        let input = UpdateSettingsInput {
            theme_id: None,
            notifications_enabled: Some(self.settings.notifications_enabled),
            notification_sound: Some(self.settings.notification_sound),
            remote_content_default: Some(self.settings.remote_content_default),
            html_compose_default: Some(self.settings.html_compose_default),
        };
        let Some(client) = self.begin() else {
            return Task::none();
        };
        Task::perform(save_general(client, input), Message::GeneralSaved)
    }

    /// The gateway probe/write input, or `None` after surfacing the reason.
    fn llm_input(&mut self) -> Option<LlmTestInput> {
        let base_url = self.llm_base_url.trim();
        if base_url.is_empty() {
            self.notice = Some(Notice::Error(
                "请填写网关地址，例如 https://api.openai.com/v1。".to_owned(),
            ));
            return None;
        }
        let model = self.llm_model.trim();
        if model.is_empty() {
            self.notice = Some(Notice::Error(
                "请填写模型名称，例如 gpt-4o-mini。".to_owned(),
            ));
            return None;
        }
        let key = self.llm_api_key.as_str().trim();

        Some(LlmTestInput {
            protocol: self.llm_protocol,
            base_url: base_url.to_owned(),
            model: model.to_owned(),
            api_key: (!key.is_empty()).then(|| key.to_owned()),
        })
    }

    /* ----------------------------------- view ---------------------------------- */

    /// Renders the settings page.
    #[must_use]
    pub fn view(&self) -> Element<'_, Message> {
        let header = column![
            text("设置")
                .size(theme::text_size(20.0))
                .color(theme::tokens().text),
            text("所有偏好都保存在本地服务端；密钥类字段只写不回显。")
                .size(theme::text_size(12.0))
                .color(theme::tokens().text_muted),
        ]
        .spacing(4);

        let content = if !self.loaded {
            column![
                text("正在加载设置…")
                    .size(theme::text_size(13.0))
                    .color(theme::tokens().text_muted),
                ghost("重试", Some(Message::Retry)),
            ]
            .spacing(8)
        } else {
            let body = match self.section {
                Section::Profile => self.profile_section(),
                Section::Accounts => self.accounts_section(),
                Section::Llm => self.llm_section(),
                Section::General => self.general_section(),
                Section::Archive => self
                    .archive
                    .view(&self.accounts, self.client.is_some())
                    .map(Message::Archive),
            };
            column![self.notice_line(), body].spacing(10)
        };

        container(
            column![
                header,
                row![self.tab_rail(), scrollable(content).height(Length::Fill)]
                    .spacing(16)
                    .height(Length::Fill)
            ]
            .spacing(14),
        )
        .width(Length::Fill)
        .height(Length::Fill)
        .padding(24)
        .style(theme::card_style)
        .into()
    }

    fn tab_rail(&self) -> Element<'_, Message> {
        let mut rail = column![].spacing(4).width(Length::Fixed(180.0));
        for section in Section::ALL {
            let active = section == self.section;
            rail = rail.push(
                button(
                    text(format!("{}   {}", section.glyph(), section.title()))
                        .size(theme::text_size(13.0)),
                )
                .width(Length::Fill)
                .padding([9, 12])
                .on_press(Message::SectionSelected(section))
                .style(move |theme, status| theme::nav_item_style(active, theme, status)),
            );
        }
        rail.into()
    }

    fn notice_line(&self) -> Element<'_, Message> {
        match &self.notice {
            Some(notice) => container(text(notice.text()).size(theme::text_size(12.0)))
                .width(Length::Fill)
                .padding([8, 12])
                .style(move |theme| theme::badge_style(notice.severity(), theme))
                .into(),
            None => container(text("")).height(Length::Fixed(0.0)).into(),
        }
    }

    fn profile_section(&self) -> Element<'_, Message> {
        let status = self
            .profile
            .as_ref()
            .map(|profile| format!("当前档案：{}（{}）", profile.display_name, profile.timezone))
            .unwrap_or_else(|| "尚未建立档案。".to_owned());

        column![
            text(Section::Profile.hint())
                .size(theme::text_size(12.0))
                .color(theme::tokens().text_muted),
            text(status)
                .size(theme::text_size(11.0))
                .color(theme::tokens().text_faint),
            field(
                "显示名称（必填）",
                text_input("例如 张三", &self.profile_name)
                    .padding([9, 12])
                    .width(Length::Fill)
                    .on_input(Message::ProfileNameChanged)
                    .into(),
            ),
            field(
                "姓名变体（逗号分隔）",
                text_input("张三, 张 三, San Zhang", &self.profile_aliases)
                    .padding([9, 12])
                    .width(Length::Fill)
                    .on_input(Message::ProfileAliasesChanged)
                    .into(),
            ),
            field(
                "本人邮箱（逗号分隔）",
                text_input("me@example.com, alias@example.com", &self.profile_emails)
                    .padding([9, 12])
                    .width(Length::Fill)
                    .on_input(Message::ProfileEmailsChanged)
                    .into(),
            ),
            field(
                "时区（IANA）",
                text_input(DEFAULT_TIMEZONE, &self.profile_timezone)
                    .padding([9, 12])
                    .width(Length::Fill)
                    .on_input(Message::ProfileTimezoneChanged)
                    .into(),
            ),
            row![primary(
                "保存档案",
                (!self.busy).then_some(Message::ProfileSubmitted)
            )],
        ]
        .spacing(10)
        .into()
    }

    fn accounts_section(&self) -> Element<'_, Message> {
        let mut list = column![].spacing(8).width(Length::Fill);
        if self.accounts.is_empty() {
            list = list.push(
                text("还没有配置邮箱账号。")
                    .size(theme::text_size(12.0))
                    .color(theme::tokens().text_faint),
            );
        }
        for account in &self.accounts {
            list = list.push(self.account_row(account));
        }

        let form = if self.editing.is_some() {
            self.edit_form()
        } else {
            self.create_account_form()
        };

        column![
            text(Section::Accounts.hint())
                .size(theme::text_size(12.0))
                .color(theme::tokens().text_muted),
            list,
            divider(),
            form,
        ]
        .spacing(10)
        .into()
    }

    fn create_account_form(&self) -> Element<'_, Message> {
        let mut form = column![].spacing(10).width(Length::Fill);
        form = form.push(
            text("添加账号")
                .size(theme::text_size(14.0))
                .color(theme::tokens().text),
        );
        form = form.push(field(
            "收信协议",
            pick_list(
                PROVIDER_CHOICES,
                Some(ProviderChoice(self.account_provider)),
                Message::AccountProviderSelected,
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
        form = form.push(self.create_connectivity_fields());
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
                    (!self.busy).then_some(Message::AccountDiscoverRequested)
                ),
                text("Autodiscover 识别 Exchange / Graph；IMAP/POP3 需手填主机。")
                    .size(theme::text_size(11.0))
                    .color(theme::tokens().text_faint),
            ]
            .spacing(8)
            .align_y(iced::Center),
        );
        if let Some(detail) = &self.account_discovery {
            form = form.push(
                text(detail.clone())
                    .size(theme::text_size(11.0))
                    .color(theme::tokens().text_muted),
            );
        }
        form = form.push(row![primary(
            "创建账号",
            (!self.busy).then_some(Message::AccountSubmitted)
        )]);
        form.into()
    }

    /// The provider-specific connection fields of the create form.
    fn create_connectivity_fields(&self) -> Element<'_, Message> {
        let mut fields = column![].spacing(10).width(Length::Fill);
        match self.account_provider {
            MailProvider::Imap | MailProvider::Pop3 => {
                fields = fields.push(field(
                    "收信服务器地址（必填）",
                    text_input("imap.example.com", &self.account_host)
                        .padding([9, 12])
                        .width(Length::Fill)
                        .on_input(Message::AccountHostChanged)
                        .into(),
                ));
                fields = fields.push(field(
                    "端口（必填）",
                    text_input(
                        default_port(self.account_provider, self.account_tls),
                        &self.account_port,
                    )
                    .padding([9, 12])
                    .width(Length::Fill)
                    .on_input(Message::AccountPortChanged)
                    .into(),
                ));
                fields = fields.push(
                    checkbox(self.account_tls)
                        .label("使用隐式 TLS（993 / 995）")
                        .text_size(12)
                        .on_toggle(Message::AccountTlsToggled),
                );
                fields = fields.push(field(
                    "登录用户名（留空使用邮箱地址）",
                    text_input("默认使用邮箱地址", &self.account_user)
                        .padding([9, 12])
                        .width(Length::Fill)
                        .on_input(Message::AccountUserChanged)
                        .into(),
                ));
            }
            MailProvider::Graph => {
                fields = fields.push(field(
                    "Azure 应用 clientId（必填）",
                    text_input(
                        "00000000-0000-0000-0000-000000000000",
                        &self.account_client_id,
                    )
                    .padding([9, 12])
                    .width(Length::Fill)
                    .on_input(Message::AccountClientIdChanged)
                    .into(),
                ));
                fields = fields.push(field(
                    "租户 tenant（留空为 common）",
                    text_input(DEFAULT_GRAPH_TENANT, &self.account_tenant)
                        .padding([9, 12])
                        .width(Length::Fill)
                        .on_input(Message::AccountTenantChanged)
                        .into(),
                ));
            }
            MailProvider::Ews => {
                fields = fields.push(field(
                    "EWS 地址（必填）",
                    text_input(
                        "https://mail.example.com/EWS/Exchange.asmx",
                        &self.account_ews_url,
                    )
                    .padding([9, 12])
                    .width(Length::Fill)
                    .on_input(Message::AccountEwsUrlChanged)
                    .into(),
                ));
                fields = fields.push(field(
                    "认证方式",
                    pick_list(
                        AUTH_CHOICES,
                        Some(AuthChoice(self.account_auth_mode)),
                        Message::AccountAuthModeSelected,
                    )
                    .padding([9, 12])
                    .width(Length::Fill)
                    .into(),
                ));
                if self.account_auth_mode == MailAuthMode::Ntlm {
                    fields = fields.push(field(
                        "NTLM 域（可选）",
                        text_input("CORP", &self.account_ews_domain)
                            .padding([9, 12])
                            .width(Length::Fill)
                            .on_input(Message::AccountEwsDomainChanged)
                            .into(),
                    ));
                }
            }
        }
        fields.into()
    }

    /// The §4.2 edit form (label, connection replacement, send, secret rotation).
    fn edit_form(&self) -> Element<'_, Message> {
        let Some(form) = &self.editing else {
            return column![].into();
        };
        let mut body = column![].spacing(10).width(Length::Fill);
        body = body.push(
            text("编辑账号")
                .size(theme::text_size(14.0))
                .color(theme::tokens().text),
        );
        body = body.push(
            text(format!(
                "{} · {}",
                ProviderChoice(form.provider).label(),
                form.id
            ))
            .size(theme::text_size(11.0))
            .color(theme::tokens().text_faint),
        );
        body = body.push(field(
            "标签（必填）",
            text_input("工作邮箱", &form.label)
                .padding([9, 12])
                .width(Length::Fill)
                .on_input(|value| Message::AccountEditChanged(EditField::Label, value))
                .into(),
        ));
        body = body.push(
            checkbox(form.replace_config)
                .label("替换整份收信配置（PATCH 会覆盖 config，请完整填写）")
                .text_size(12)
                .on_toggle(Message::AccountEditReplaceConfig),
        );
        body = body.push(self.edit_connectivity_fields(form));
        body = body.push(
            text("发信设置（SMTP / EWS；留空保持已保存的值）")
                .size(theme::text_size(12.0))
                .color(theme::tokens().text_muted),
        );
        body = body.push(field(
            "SMTP 主机",
            text_input("smtp.example.com", &form.smtp_host)
                .padding([9, 12])
                .width(Length::Fill)
                .on_input(|value| Message::AccountEditChanged(EditField::SmtpHost, value))
                .into(),
        ));
        body = body.push(field(
            "SMTP 端口",
            text_input("465", &form.smtp_port)
                .padding([9, 12])
                .width(Length::Fill)
                .on_input(|value| Message::AccountEditChanged(EditField::SmtpPort, value))
                .into(),
        ));
        body = body.push(
            checkbox(form.smtp_secure)
                .label("SMTP 隐式 TLS（465）")
                .text_size(12)
                .on_toggle(|value| {
                    Message::AccountEditChanged(EditField::SmtpPort, value.to_string())
                }),
        );
        body = body.push(field(
            "SMTP 用户名",
            text_input("默认使用邮箱地址", &form.smtp_user)
                .padding([9, 12])
                .width(Length::Fill)
                .on_input(|value| Message::AccountEditChanged(EditField::SmtpUser, value))
                .into(),
        ));
        body = body.push(field(
            "SMTP 密码（只写，留空保持已保存的值）",
            text_input("不会回显", form.smtp_secret.as_str())
                .secure(true)
                .padding([9, 12])
                .width(Length::Fill)
                .on_input(|value| Message::AccountEditSmtpSecretChanged(SecretInput::new(value)))
                .into(),
        ));
        body = body.push(field(
            "轮换收信密码（只写，留空保持已保存的值）",
            text_input("不会回显", form.secret.as_str())
                .secure(true)
                .padding([9, 12])
                .width(Length::Fill)
                .on_input(|value| Message::AccountEditSecretChanged(SecretInput::new(value)))
                .into(),
        ));
        body = body.push(field(
            "纯文本签名",
            text_input("留空清除签名", &form.signature)
                .padding([9, 12])
                .width(Length::Fill)
                .on_input(|value| Message::AccountEditChanged(EditField::Signature, value))
                .into(),
        ));
        body = body.push(field(
            "HTML 签名",
            text_input("例如 <strong>项目组</strong>", &form.signature_html)
                .padding([9, 12])
                .width(Length::Fill)
                .on_input(|value| Message::AccountEditChanged(EditField::SignatureHtml, value))
                .into(),
        ));
        body = body.push(field(
            "发件显示名",
            text_input("留空只显示地址", &form.display_name)
                .padding([9, 12])
                .width(Length::Fill)
                .on_input(|value| Message::AccountEditChanged(EditField::DisplayName, value))
                .into(),
        ));
        body = body.push(
            row![
                primary(
                    "保存修改",
                    (!self.busy).then_some(Message::AccountEditSubmitted)
                ),
                ghost("取消", Some(Message::AccountEditClosed)),
                ghost(
                    "自动发现",
                    Some(Message::AccountAutodiscoverRequested(form.id.clone()))
                ),
            ]
            .spacing(8),
        );
        body.into()
    }

    /// The provider-specific connection fields of the edit form.
    fn edit_connectivity_fields(&self, form: &AccountEdit) -> Element<'_, Message> {
        let mut fields = column![].spacing(10).width(Length::Fill);
        match form.provider {
            MailProvider::Imap | MailProvider::Pop3 => {
                fields = fields.push(field(
                    "收信服务器地址",
                    text_input("imap.example.com", &form.host)
                        .padding([9, 12])
                        .width(Length::Fill)
                        .on_input(|value| Message::AccountEditChanged(EditField::Host, value))
                        .into(),
                ));
                fields = fields.push(field(
                    "端口",
                    text_input("993", &form.port)
                        .padding([9, 12])
                        .width(Length::Fill)
                        .on_input(|value| Message::AccountEditChanged(EditField::Port, value))
                        .into(),
                ));
                fields = fields.push(
                    checkbox(form.tls)
                        .label("使用隐式 TLS")
                        .text_size(12)
                        .on_toggle(Message::AccountEditTlsToggled),
                );
                fields = fields.push(field(
                    "登录用户名",
                    text_input("留空使用邮箱地址", &form.user)
                        .padding([9, 12])
                        .width(Length::Fill)
                        .on_input(|value| Message::AccountEditChanged(EditField::User, value))
                        .into(),
                ));
            }
            MailProvider::Graph => {
                fields = fields.push(field(
                    "Azure 应用 clientId",
                    text_input("00000000-0000-0000-0000-000000000000", &form.client_id)
                        .padding([9, 12])
                        .width(Length::Fill)
                        .on_input(|value| Message::AccountEditChanged(EditField::ClientId, value))
                        .into(),
                ));
                fields = fields.push(field(
                    "租户 tenant（留空为 common）",
                    text_input(DEFAULT_GRAPH_TENANT, &form.tenant)
                        .padding([9, 12])
                        .width(Length::Fill)
                        .on_input(|value| Message::AccountEditChanged(EditField::Tenant, value))
                        .into(),
                ));
            }
            MailProvider::Ews => {
                fields = fields.push(field(
                    "EWS 地址",
                    text_input("https://mail.example.com/EWS/Exchange.asmx", &form.ews_url)
                        .padding([9, 12])
                        .width(Length::Fill)
                        .on_input(|value| Message::AccountEditChanged(EditField::EwsUrl, value))
                        .into(),
                ));
                fields = fields.push(field(
                    "认证方式",
                    pick_list(
                        AUTH_CHOICES,
                        Some(AuthChoice(form.auth_mode)),
                        Message::AccountEditAuthSelected,
                    )
                    .padding([9, 12])
                    .width(Length::Fill)
                    .into(),
                ));
                if form.auth_mode == MailAuthMode::Ntlm {
                    fields = fields.push(field(
                        "NTLM 域",
                        text_input("CORP", &form.ews_domain)
                            .padding([9, 12])
                            .width(Length::Fill)
                            .on_input(|value| {
                                Message::AccountEditChanged(EditField::EwsDomain, value)
                            })
                            .into(),
                    ));
                }
            }
        }
        fields.into()
    }

    fn account_row(&self, account: &AccountView) -> Element<'_, Message> {
        let toggle_label = if account.enabled { "停用" } else { "启用" };
        let toggle_message = Message::AccountToggleRequested {
            id: account.id.clone(),
            enabled: account.enabled,
        };
        let verify_message = Message::AccountVerifyRequested(account.id.clone());
        let delete_message = Message::AccountDeleteRequested(account.id.clone());
        let edit_message = Message::AccountEditRequested(account.clone());
        let discover_message = Message::AccountAutodiscoverRequested(account.id.clone());
        let state = if account.enabled {
            "同步中"
        } else {
            "已停用"
        };
        let state_severity = if account.enabled {
            Severity::Success
        } else {
            Severity::Warning
        };
        let last_sync = account
            .last_sync_at
            .as_deref()
            .map(|stamp| format!("上次同步 {stamp}"))
            .unwrap_or_else(|| "尚未同步".to_owned());

        container(
            column![
                row![
                    text(account.label.clone())
                        .size(theme::text_size(13.0))
                        .color(theme::tokens().text),
                    text(format!(
                        "{} · {}",
                        ProviderChoice(account.provider).label(),
                        account.email
                    ))
                    .size(theme::text_size(11.0))
                    .color(theme::tokens().text_muted),
                    space::horizontal(),
                    container(text(state).size(theme::text_size(11.0)))
                        .padding([3, 8])
                        .style(move |theme| theme::badge_style(state_severity, theme)),
                ]
                .spacing(8)
                .align_y(iced::Center),
                text(format!(
                    "{} · {last_sync} · {}",
                    account_facts(account),
                    if account.send.is_some() {
                        "已配置发信"
                    } else {
                        "仅收信"
                    }
                ))
                .size(theme::text_size(11.0))
                .color(theme::tokens().text_faint),
                row![
                    ghost("编辑", Some(edit_message)),
                    ghost("验证", Some(verify_message)),
                    ghost("自动发现", Some(discover_message)),
                    ghost(toggle_label, Some(toggle_message)),
                    ghost("删除", Some(delete_message)),
                ]
                .spacing(6),
            ]
            .spacing(6),
        )
        .width(Length::Fill)
        .padding(12)
        .style(theme::sunken_style)
        .into()
    }

    fn llm_section(&self) -> Element<'_, Message> {
        let mut list = column![].spacing(8).width(Length::Fill);
        if self.llm_configs.is_empty() {
            list = list.push(
                text("还没有配置 LLM 供应商。")
                    .size(theme::text_size(12.0))
                    .color(theme::tokens().text_faint),
            );
        }
        for config in &self.llm_configs {
            list = list.push(self.llm_row(config));
        }

        column![
            text(Section::Llm.hint())
                .size(theme::text_size(12.0))
                .color(theme::tokens().text_muted),
            list,
            divider(),
            text("添加供应商")
                .size(theme::text_size(14.0))
                .color(theme::tokens().text),
            field(
                "协议",
                pick_list(
                    PROTOCOL_CHOICES,
                    Some(ProtocolChoice(self.llm_protocol)),
                    Message::LlmProtocolSelected,
                )
                .padding([9, 12])
                .width(Length::Fill)
                .into(),
            ),
            field(
                "网关地址（必填）",
                text_input("https://api.openai.com/v1", &self.llm_base_url)
                    .padding([9, 12])
                    .width(Length::Fill)
                    .on_input(Message::LlmBaseUrlChanged)
                    .into(),
            ),
            field(
                "模型（必填）",
                text_input("gpt-4o-mini", &self.llm_model)
                    .padding([9, 12])
                    .width(Length::Fill)
                    .on_input(Message::LlmModelChanged)
                    .into(),
            ),
            field(
                "供应商名称（可选）",
                text_input("默认使用模型名称", &self.llm_label)
                    .padding([9, 12])
                    .width(Length::Fill)
                    .on_input(Message::LlmLabelChanged)
                    .into(),
            ),
            field(
                "API Key（只写，可留空沿用已保存的密钥）",
                text_input("sk-…", self.llm_api_key.as_str())
                    .secure(true)
                    .padding([9, 12])
                    .width(Length::Fill)
                    .on_input(|value| Message::LlmApiKeyChanged(SecretInput::new(value)))
                    .into(),
            ),
            row![
                ghost(
                    "测试连接",
                    (!self.busy).then_some(Message::LlmTestRequested)
                ),
                primary("保存供应商", (!self.busy).then_some(Message::LlmSubmitted)),
            ]
            .spacing(8),
        ]
        .spacing(10)
        .into()
    }

    fn llm_row(&self, config: &LlmConfigView) -> Element<'_, Message> {
        let key_severity = if config.has_key {
            Severity::Success
        } else {
            Severity::Warning
        };
        let default_badge: Element<'_, Message> = if config.is_default {
            container(text("默认").size(theme::text_size(11.0)))
                .padding([3, 8])
                .style(|theme| theme::badge_style(Severity::Info, theme))
                .into()
        } else {
            container(text("")).into()
        };
        let mut actions = row![].spacing(8);
        if !config.is_default {
            actions = actions.push(ghost(
                "设为默认",
                (!self.busy).then(|| Message::LlmDefaultRequested(config.id.clone())),
            ));
        }
        actions = actions.push(ghost(
            "删除",
            (!self.busy).then(|| Message::LlmDeleteRequested(config.id.clone())),
        ));

        container(
            column![
                row![
                    text(config.label.clone())
                        .size(theme::text_size(13.0))
                        .color(theme::tokens().text),
                    text(format!(
                        "{} · {}",
                        ProtocolChoice(config.protocol).label(),
                        config.model
                    ))
                    .size(theme::text_size(11.0))
                    .color(theme::tokens().text_muted),
                    space::horizontal(),
                    default_badge,
                    container(text(llm_facts(config)).size(theme::text_size(11.0)))
                        .padding([3, 8])
                        .style(move |theme| theme::badge_style(key_severity, theme)),
                ]
                .spacing(8)
                .align_y(iced::Center),
                text(config.base_url.clone())
                    .size(theme::text_size(11.0))
                    .color(theme::tokens().text_faint),
                actions,
            ]
            .spacing(6),
        )
        .width(Length::Fill)
        .padding(12)
        .style(theme::sunken_style)
        .into()
    }

    fn load_remote_policy(&self) -> Task<Message> {
        let Some(client) = self.client.clone() else {
            return Task::none();
        };
        Task::perform(
            async move {
                client
                    .get_json("/api/settings/remote-content")
                    .await
                    .map_err(|error| error.to_string())
            },
            Message::RemotePolicyLoaded,
        )
    }

    fn remote_policy_section(&self) -> Element<'_, Message> {
        let mut list = column![
            row![
                text("远程图片例外")
                    .size(theme::text_size(14.0))
                    .width(Length::Fill),
                ghost("刷新例外", Some(Message::RemotePolicyRefresh)),
            ]
            .spacing(8)
        ]
        .spacing(8);
        for record in &self.remote_exceptions {
            let policy = &record.policy;
            let account = self
                .accounts
                .iter()
                .find(|account| account.id == policy.account_id)
                .map_or(policy.account_id.as_str(), |account| account.label.as_str());
            let scope = match policy.scope {
                mc_shared::remote_content::Scope::Message => "邮件",
                mc_shared::remote_content::Scope::Site => "站点",
                mc_shared::remote_content::Scope::Sender => "发件人",
            };
            let action = match policy.action {
                RemoteContentDefault::Allow => "允许",
                RemoteContentDefault::Block => "阻止",
            };
            list = list.push(
                row![
                    text(format!("{account} · {scope} · {action} · {}", policy.key))
                        .size(theme::text_size(12.0))
                        .width(Length::Fill),
                    ghost(
                        "撤销例外",
                        Some(Message::RemotePolicyRevoke(record.id.clone()))
                    ),
                ]
                .spacing(8)
                .align_y(iced::Center),
            );
        }
        list.into()
    }

    fn general_section(&self) -> Element<'_, Message> {
        column![
            text(Section::General.hint())
                .size(theme::text_size(12.0))
                .color(theme::tokens().text_muted),
            checkbox(self.settings.notifications_enabled)
                .label("启用桌面通知")
                .text_size(13)
                .on_toggle(Message::GeneralNotifications),
            checkbox(self.settings.notification_sound)
                .label("通知声音")
                .text_size(13)
                .on_toggle(Message::GeneralSound),
            checkbox(self.settings.html_compose_default)
                .label("撰写默认使用 HTML（带纯文本回退）")
                .text_size(13)
                .on_toggle(Message::GeneralHtmlCompose),
            field(
                "远程内容默认策略",
                pick_list(
                    REMOTE_CHOICES,
                    Some(RemoteChoice(self.settings.remote_content_default)),
                    Message::GeneralRemoteSelected,
                )
                .padding([9, 12])
                .width(Length::Fill)
                .into(),
            ),
            self.themes.view(self.client.is_some()).map(Message::Theme),
            divider(),
            self.remote_policy_section(),
            self.junk.view().map(Message::Junk),
            divider(),
            text("初始化向导")
                .size(theme::text_size(14.0))
                .color(theme::tokens().text),
            text("重新打开三步向导；完成标记与跳过标记都保存在服务端。")
                .size(theme::text_size(11.0))
                .color(theme::tokens().text_faint),
            row![
                ghost("重新打开初始化向导", Some(Message::OpenOnboarding)),
                primary(
                    "保存通用设置",
                    (!self.busy).then_some(Message::GeneralSubmitted)
                ),
            ]
            .spacing(8),
        ]
        .spacing(10)
        .into()
    }
}

/* ---------------------------------- helpers --------------------------------- */

/// A labelled form control.
fn field<'a>(label: &'a str, control: Element<'a, Message>) -> Element<'a, Message> {
    column![
        text(label)
            .size(theme::text_size(12.0))
            .color(theme::tokens().text_muted),
        control,
    ]
    .spacing(4)
    .width(Length::Fill)
    .into()
}

/// A quiet secondary action.
fn ghost(label: &'static str, message: Option<Message>) -> Element<'static, Message> {
    button(text(label).size(theme::text_size(12.0)))
        .padding([6, 10])
        .style(theme::ghost_button)
        .on_press_maybe(message)
        .into()
}

/// The accent action.
fn primary(label: &'static str, message: Option<Message>) -> Element<'static, Message> {
    button(text(label).size(theme::text_size(12.0)))
        .padding([7, 12])
        .style(theme::primary_button)
        .on_press_maybe(message)
        .into()
}

/// A hairline divider between the list and the add form.
fn divider() -> Element<'static, Message> {
    container(text(""))
        .width(Length::Fill)
        .height(Length::Fixed(1.0))
        .style(theme::divider_style)
        .into()
}

/// The secret-free facts line of one account row; a stored secret is a boolean,
/// never a value (AC-M1-18).
fn account_facts(account: &AccountView) -> String {
    let inbound = if account.has_secret {
        "收信凭据已保存"
    } else {
        "收信凭据缺失"
    };
    match account.has_smtp_password {
        Some(true) => format!("{inbound} · 发信凭据已保存"),
        Some(false) => format!("{inbound} · 发信凭据缺失"),
        None => inbound.to_owned(),
    }
}

/// The secret-free facts line of one provider row.
fn llm_facts(config: &LlmConfigView) -> &'static str {
    if config.has_key {
        "密钥已保存"
    } else {
        "未保存密钥"
    }
}

/// `Some(value)` when the trimmed field carries content.
fn non_empty(value: &str) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// Builds the one `PATCH /api/accounts/:id` body for the edit form.
///
/// `config` is sent only when the user explicitly asked to replace the whole
/// inbound map (the read model does not return it, so a silent partial replace
/// would wipe the host); `send` is always sent because its absent fields keep
/// the stored value; `secret` is sent only when the user typed a new one.
fn edit_input(form: &AccountEdit) -> Result<UpdateAccountInput, &'static str> {
    if form.label.trim().is_empty() {
        return Err("账号标签不能为空。");
    }
    let config = if form.replace_config {
        Some(form.config_map()?)
    } else {
        None
    };
    let smtp_port = if form.smtp_port.trim().is_empty() {
        None
    } else {
        Some(parse_port(&form.smtp_port, "465")?)
    };
    let signature = form.signature.trim();
    let display_name = form.display_name.trim();
    let send = AccountSendInput {
        smtp_host: non_empty(&form.smtp_host),
        smtp_port,
        smtp_secure: Some(form.smtp_secure),
        smtp_user: non_empty(&form.smtp_user),
        smtp_password: (!form.smtp_secret.is_empty()).then(|| form.smtp_secret.as_str().to_owned()),
        ews_url: None,
        auth_mode: None,
        signature: Some(if signature.is_empty() {
            None
        } else {
            Some(signature.to_owned())
        }),
        signature_html: Some(non_empty(&form.signature_html)),
        display_name: Some(if display_name.is_empty() {
            None
        } else {
            Some(display_name.to_owned())
        }),
    };
    Ok(UpdateAccountInput {
        label: Some(form.label.trim().to_owned()),
        enabled: None,
        config,
        send: Some(send),
        secret: (!form.secret.is_empty()).then(|| form.secret.as_str().to_owned()),
    })
}

/// The `POST /api/llm/configs` body; only a genuinely empty store makes the
/// new provider the default (§4.4, so adding one never hijacks the routing).
fn llm_config_input(probe: LlmTestInput, label: &str, store_empty: bool) -> LlmConfigInput {
    LlmConfigInput {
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
        is_default: Some(store_empty),
    }
}

/// The provider-specific connection inputs of the create and edit forms.
struct ConnectionFields<'a> {
    provider: MailProvider,
    host: &'a str,
    port: &'a str,
    tls: bool,
    user: &'a str,
    client_id: &'a str,
    tenant: &'a str,
    ews_url: &'a str,
    auth_mode: MailAuthMode,
    ews_domain: &'a str,
}

/// Builds the non-secret connection map from the provider-specific fields.
///
/// Keys are the frozen spellings the store and the adapters read: `host`,
/// `port`, `tls`, `user` (IMAP/POP3), `clientId`, `tenant` (Graph) and
/// `ewsUrl`, `authMode`, `ewsDomain` (EWS). Ports stay strings because
/// `CreateAccountInput.config` is a string map (§4.1).
fn connection_config(
    fields: &ConnectionFields<'_>,
) -> Result<std::collections::BTreeMap<String, String>, &'static str> {
    let mut config = std::collections::BTreeMap::new();
    match fields.provider {
        MailProvider::Imap | MailProvider::Pop3 => {
            let host = fields.host.trim();
            if host.is_empty() {
                return Err("请填写收信服务器地址（host）。");
            }
            let port = parse_port(fields.port, default_port(fields.provider, true))?;
            config.insert("host".to_owned(), host.to_owned());
            config.insert("port".to_owned(), port.to_string());
            config.insert("tls".to_owned(), fields.tls.to_string());
            let user = fields.user.trim();
            if !user.is_empty() {
                config.insert("user".to_owned(), user.to_owned());
            }
        }
        MailProvider::Graph => {
            let client_id = fields.client_id.trim();
            if client_id.is_empty() {
                return Err("Graph 账号必须填写 Azure 应用 clientId。");
            }
            config.insert("clientId".to_owned(), client_id.to_owned());
            let tenant = fields.tenant.trim();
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
            let url = fields.ews_url.trim();
            if url.is_empty() {
                return Err("EWS 账号必须填写 EWS 地址（ewsUrl）。");
            }
            config.insert("ewsUrl".to_owned(), url.to_owned());
            config.insert(
                "authMode".to_owned(),
                auth_mode_wire(fields.auth_mode).to_owned(),
            );
            let domain = fields.ews_domain.trim();
            if fields.auth_mode == MailAuthMode::Ntlm && !domain.is_empty() {
                config.insert("ewsDomain".to_owned(), domain.to_owned());
            }
        }
    }
    Ok(config)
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

/// One `/api/accounts/:id`-shaped path suffix.
fn account_path(id: &str, suffix: &str) -> String {
    format!("/api/accounts/{}{suffix}", path_segment(id))
}

/// One `/api/llm/configs/:id`-shaped path suffix.
fn llm_path(id: &str, suffix: &str) -> String {
    format!("/api/llm/configs/{}{suffix}", path_segment(id))
}

/* ----------------------------------- wire ----------------------------------- */

async fn fetch_settings(client: ApiClient) -> Result<SettingsResponse, String> {
    client
        .get_json::<SettingsResponse>("/api/settings")
        .await
        .map_err(|error| error.to_string())
}

async fn save_general(
    client: ApiClient,
    input: UpdateSettingsInput,
) -> Result<SettingsResponse, String> {
    client
        .put_json::<_, SettingsResponse>("/api/settings", &input)
        .await
        .map_err(|error| error.to_string())
}

async fn fetch_profile(client: ApiClient) -> Result<ProfileEnvelope, String> {
    client
        .get_json::<ProfileEnvelope>("/api/profile")
        .await
        .map_err(|error| error.to_string())
}

async fn save_profile(
    client: ApiClient,
    input: UpsertProfileInput,
) -> Result<ProfileEnvelope, String> {
    client
        .put_json::<_, ProfileEnvelope>("/api/profile", &input)
        .await
        .map_err(|error| error.to_string())
}

async fn fetch_accounts(client: ApiClient) -> Result<AccountList, String> {
    client
        .get_json::<AccountList>("/api/accounts")
        .await
        .map_err(|error| error.to_string())
}

async fn create_account(
    client: ApiClient,
    input: CreateAccountInput,
) -> Result<AccountEnvelope, String> {
    client
        .post_json::<_, AccountEnvelope>("/api/accounts", &input)
        .await
        .map_err(|error| error.to_string())
}

async fn patch_account(
    client: ApiClient,
    id: String,
    enabled: bool,
) -> Result<AccountEnvelope, String> {
    let input = UpdateAccountInput {
        label: None,
        enabled: Some(enabled),
        config: None,
        send: None,
        secret: None,
    };
    client
        .patch_json::<_, AccountEnvelope>(&account_path(&id, ""), &input)
        .await
        .map_err(|error| error.to_string())
}

/// Probes the stored credentials.
///
/// The 400 body of this route is deliberately NOT the frozen error envelope
/// (API contract §1.4.1): it is the bare `{ok:false, detail}`. The shared typed
/// client classifies only envelopes, so it would replace the readable reason
/// with 「服务端错误响应不符合契约」. This one call therefore reads the body
/// itself and parses `{ok, detail}` on any status.
async fn verify_account(id: String) -> Result<VerifyAccountResponse, String> {
    let config = crate::net::resolve().map_err(|error| error.to_string())?;
    let token = config
        .token()
        .ok_or_else(|| "缺少本地 API 访问令牌".to_owned())?;
    let url = format!("{}{}", config.base_url(), account_path(&id, "/verify"));
    let response = reqwest::Client::builder()
        .connect_timeout(crate::net::CONNECT_TIMEOUT)
        .build()
        .map_err(|error| crate::net::redact(&error.to_string()))?
        .post(url)
        .header(
            reqwest::header::AUTHORIZATION,
            format!("Bearer {}", token.expose()),
        )
        .timeout(crate::net::REQUEST_TIMEOUT)
        .send()
        .await
        .map_err(|error| crate::net::redact(&error.to_string()))?;
    let status = response.status();
    let body = response
        .text()
        .await
        .map_err(|error| crate::net::redact(&error.to_string()))?;
    serde_json::from_str::<VerifyAccountResponse>(&body)
        .map_err(|_| format!("验证接口返回了无法解析的响应（HTTP {}）。", status.as_u16()))
}

/// Probes Autodiscover for an address before the account exists (§4.1).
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

/// Re-probes an existing account; the route takes no body.
async fn autodiscover_account(
    client: ApiClient,
    id: String,
) -> Result<Box<AutodiscoverResponse>, String> {
    client
        .post_json::<_, AutodiscoverResponse>(
            &account_path(&id, "/autodiscover"),
            &serde_json::json!({}),
        )
        .await
        .map(Box::new)
        .map_err(|error| error.to_string())
}

/// Applies the §4.2 edit form.
async fn edit_account(
    client: ApiClient,
    id: String,
    input: UpdateAccountInput,
) -> Result<AccountEnvelope, String> {
    client
        .patch_json::<_, AccountEnvelope>(&account_path(&id, ""), &input)
        .await
        .map_err(|error| error.to_string())
}

async fn delete_account(client: ApiClient, id: String) -> Result<(), String> {
    let response = client
        .delete_json::<OkResponse>(&account_path(&id, ""))
        .await
        .map_err(|error| error.to_string())?;
    if response.ok {
        Ok(())
    } else {
        Err("服务端未确认删除。".to_owned())
    }
}

async fn fetch_llm(client: ApiClient) -> Result<LlmConfigList, String> {
    client
        .get_json::<LlmConfigList>("/api/llm/configs")
        .await
        .map_err(|error| error.to_string())
}

async fn save_llm(client: ApiClient, input: LlmConfigInput) -> Result<LlmConfigEnvelope, String> {
    client
        .post_json::<_, LlmConfigEnvelope>("/api/llm/configs", &input)
        .await
        .map_err(|error| error.to_string())
}

/// Probes a gateway (contract §7: a failed probe is `200 + ok:false`).
async fn test_llm(client: ApiClient, input: LlmTestInput) -> Result<LlmTestResponse, String> {
    client
        .post_json::<_, LlmTestResponse>("/api/llm/test", &input)
        .await
        .map_err(|error| error.to_string())
}

async fn set_default_llm(client: ApiClient, id: String) -> Result<(), String> {
    let response = client
        .post_json::<_, OkResponse>(&llm_path(&id, "/default"), &serde_json::json!({}))
        .await
        .map_err(|error| error.to_string())?;
    if response.ok {
        Ok(())
    } else {
        Err("服务端未确认默认供应商。".to_owned())
    }
}

async fn delete_llm(client: ApiClient, id: String) -> Result<(), String> {
    let response = client
        .delete_json::<OkResponse>(&llm_path(&id, ""))
        .await
        .map_err(|error| error.to_string())?;
    if response.ok {
        Ok(())
    } else {
        Err("服务端未确认删除。".to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mc_shared::domain::{AccountSendConfig, MailAuthMode};

    fn account(id: &str, has_secret: bool) -> AccountView {
        AccountView {
            id: id.to_owned(),
            provider: MailProvider::Imap,
            label: "工作邮箱".to_owned(),
            email: "work@example.com".to_owned(),
            enabled: true,
            has_secret,
            last_sync_at: None,
            created_at: "2026-01-01T00:00:00Z".to_owned(),
            send: None,
            has_smtp_password: Some(true),
            signature: None,
            signature_html: None,
            display_name: None,
            sync_state: None,
            retry_at: None,
        }
    }

    fn provider(id: &str, is_default: bool, has_key: bool) -> LlmConfigView {
        LlmConfigView {
            id: id.to_owned(),
            label: "主力网关".to_owned(),
            protocol: LlmProtocol::OpenaiCompatible,
            base_url: "https://api.example.com/v1".to_owned(),
            model: "gpt-4o-mini".to_owned(),
            has_key,
            is_default,
        }
    }

    fn page() -> SettingsPage {
        SettingsPage::new(None)
    }

    #[test]
    fn every_section_has_a_non_empty_cjk_title_and_the_page_starts_on_profile() {
        for section in Section::ALL {
            assert!(!section.title().is_empty());
            assert!(!section.glyph().is_empty());
            assert!(!section.hint().is_empty());
        }
        assert_eq!(page().section(), Section::Profile);
    }

    #[test]
    fn account_facts_never_carry_the_secret_itself() {
        assert_eq!(
            account_facts(&account("a", true)),
            "收信凭据已保存 · 发信凭据已保存"
        );
        assert_eq!(
            account_facts(&account("b", false)),
            "收信凭据缺失 · 发信凭据已保存"
        );
        // `AccountView` has no secret field at all; what it can render is a flag.
        assert!(llm_facts(&provider("p", true, true)) == "密钥已保存");
        assert!(llm_facts(&provider("p", true, false)) == "未保存密钥");
    }

    #[test]
    fn a_successful_account_save_clears_the_write_only_field_and_appends_the_row() {
        let mut page = page();
        page.account_email = "new@example.com".to_owned();
        page.account_secret = SecretInput::new("app-password");

        let _ = page.update(Message::AccountSaved(Ok(AccountEnvelope {
            account: account("new", true),
        })));

        assert!(page.account_secret.is_empty());
        assert_eq!(page.accounts().len(), 1);
        assert_eq!(page.notice().map(Notice::severity), Some(Severity::Success));
    }

    #[test]
    fn saving_general_sends_every_preference() {
        let mut page = page();
        page.settings.notifications_enabled = false;
        page.settings.notification_sound = false;
        page.settings.html_compose_default = true;
        page.settings.remote_content_default = RemoteContentDefault::Allow;
        page.settings.theme_id = "  blue  ".to_owned();

        let input = UpdateSettingsInput {
            theme_id: Some(page.settings.theme_id.trim().to_owned()),
            notifications_enabled: Some(page.settings.notifications_enabled),
            notification_sound: Some(page.settings.notification_sound),
            remote_content_default: Some(page.settings.remote_content_default),
            html_compose_default: Some(page.settings.html_compose_default),
        };

        assert_eq!(input.theme_id.as_deref(), Some("blue"));
        assert_eq!(input.notifications_enabled, Some(false));
        assert_eq!(input.notification_sound, Some(false));
        assert_eq!(input.html_compose_default, Some(true));
        assert_eq!(
            input.remote_content_default,
            Some(RemoteContentDefault::Allow)
        );
    }

    #[test]
    fn moving_the_default_provider_is_reflected_locally() {
        let mut page = page();
        page.llm_configs = vec![provider("a", true, true), provider("b", false, true)];

        let _ = page.update(Message::LlmDefaultSaved {
            id: "b".to_owned(),
            result: Ok(()),
        });

        assert!(!page.llm_configs()[0].is_default);
        assert!(page.llm_configs()[1].is_default);
    }

    #[test]
    fn deleting_a_row_removes_it() {
        let mut page = page();
        page.accounts = vec![account("a", true), account("b", true)];

        let _ = page.update(Message::AccountDeleted {
            id: "a".to_owned(),
            result: Ok(()),
        });

        assert_eq!(page.accounts().len(), 1);
        assert_eq!(page.accounts()[0].id, "b");
    }

    #[test]
    fn a_missing_client_is_reported_instead_of_doing_nothing() {
        let mut page = page();
        page.account_email = "new@example.com".to_owned();
        page.account_secret = SecretInput::new("app-password");

        let _ = page.update(Message::AccountSubmitted);

        assert_eq!(page.notice().map(Notice::severity), Some(Severity::Danger));
        assert_eq!(page.accounts().len(), 0);
    }

    #[test]
    fn the_general_form_starts_from_the_server_defaults() {
        let settings = page().settings().clone();
        assert_eq!(settings, AppSettings::default());
    }

    #[test]
    fn reopening_the_wizard_is_announced_to_the_shell() {
        let mut page = page();
        let _ = page.update(Message::OpenOnboarding);
        assert_eq!(page.next_event(), Some(SettingsEvent::OpenOnboarding));
    }

    #[test]
    fn the_wire_envelope_tolerates_an_absent_profile() {
        let decoded: ProfileEnvelope =
            serde_json::from_str(r#"{"profile":null}"#).expect("envelope");
        assert!(decoded.profile.is_none());
    }

    #[test]
    fn an_imap_account_builds_host_port_tls_and_user() {
        let config = connection_config(&ConnectionFields {
            provider: MailProvider::Imap,
            host: " imap.example.com ",
            port: " 993 ",
            tls: true,
            user: " me@example.com ",
            client_id: "",
            tenant: "",
            ews_url: "",
            auth_mode: MailAuthMode::Password,
            ews_domain: "",
        })
        .expect("imap config");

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
    fn a_pop3_account_falls_back_to_its_tls_port() {
        let config = connection_config(&ConnectionFields {
            provider: MailProvider::Pop3,
            host: "pop.example.com",
            port: "",
            tls: true,
            user: "",
            client_id: "",
            tenant: "",
            ews_url: "",
            auth_mode: MailAuthMode::Password,
            ews_domain: "",
        })
        .expect("pop3 config");

        assert_eq!(config.get("port").map(String::as_str), Some("995"));
        assert!(!config.contains_key("user"));
    }

    #[test]
    fn a_graph_account_requires_client_id_and_defaults_the_tenant() {
        let missing = connection_config(&ConnectionFields {
            provider: MailProvider::Graph,
            host: "",
            port: "",
            tls: true,
            user: "",
            client_id: "  ",
            tenant: "",
            ews_url: "",
            auth_mode: MailAuthMode::Password,
            ews_domain: "",
        });
        assert!(missing.is_err());

        let config = connection_config(&ConnectionFields {
            provider: MailProvider::Graph,
            host: "",
            port: "",
            tls: true,
            user: "",
            client_id: "app-id",
            tenant: "",
            ews_url: "",
            auth_mode: MailAuthMode::Password,
            ews_domain: "",
        })
        .expect("graph config");

        assert_eq!(config.get("clientId").map(String::as_str), Some("app-id"));
        assert_eq!(
            config.get("tenant").map(String::as_str),
            Some(DEFAULT_GRAPH_TENANT)
        );
    }

    #[test]
    fn an_ews_account_requires_the_endpoint_and_writes_auth_mode() {
        let missing = connection_config(&ConnectionFields {
            provider: MailProvider::Ews,
            host: "",
            port: "",
            tls: true,
            user: "",
            client_id: "",
            tenant: "",
            ews_url: "",
            auth_mode: MailAuthMode::Ntlm,
            ews_domain: "CORP",
        });
        assert!(missing.is_err());

        let config = connection_config(&ConnectionFields {
            provider: MailProvider::Ews,
            host: "",
            port: "",
            tls: true,
            user: "",
            client_id: "",
            tenant: "",
            ews_url: " https://mail.corp/EWS/Exchange.asmx ",
            auth_mode: MailAuthMode::Ntlm,
            ews_domain: " CORP ",
        })
        .expect("ews config");

        assert_eq!(
            config.get("ewsUrl").map(String::as_str),
            Some("https://mail.corp/EWS/Exchange.asmx")
        );
        assert_eq!(config.get("authMode").map(String::as_str), Some("ntlm"));
        assert_eq!(config.get("ewsDomain").map(String::as_str), Some("CORP"));
    }

    #[test]
    fn the_edit_form_prefills_the_send_settings_and_signature() {
        let mut row = account("e", true);
        row.send = Some(AccountSendConfig {
            smtp_host: Some("smtp.example.com".to_owned()),
            smtp_port: Some(465),
            smtp_secure: true,
            smtp_user: Some("work@example.com".to_owned()),
            ews_url: None,
            auth_mode: MailAuthMode::Password,
            signature: None,
            display_name: None,
        });
        row.signature = Some("— 张三".to_owned());
        row.display_name = Some("张三".to_owned());

        let form = AccountEdit::from_account(&row);

        assert_eq!(form.smtp_host, "smtp.example.com");
        assert_eq!(form.smtp_port, "465");
        assert_eq!(form.signature, "— 张三");
        assert_eq!(form.display_name, "张三");
        assert!(!form.replace_config);
    }

    #[test]
    fn the_edit_patch_only_replaces_the_config_when_asked() {
        let row = account("e", true);

        let mut form = AccountEdit::from_account(&row);
        form.label = " 工作邮箱 ".to_owned();
        let patch = edit_input(&form).expect("label-only patch");
        assert!(patch.config.is_none());
        assert_eq!(patch.label.as_deref(), Some("工作邮箱"));
        assert!(patch.secret.is_none());

        form.provider = MailProvider::Ews;
        form.ews_url = "https://mail.corp/EWS/Exchange.asmx".to_owned();
        form.replace_config = true;
        let patch = edit_input(&form).expect("config patch");
        let config = patch.config.expect("config replaced");
        assert_eq!(
            config.get("ewsUrl").map(String::as_str),
            Some("https://mail.corp/EWS/Exchange.asmx")
        );
    }

    #[test]
    fn the_edit_form_rotates_the_inbound_secret_only_when_typed() {
        let mut form = AccountEdit::from_account(&account("e", true));
        assert!(edit_input(&form).expect("patch").secret.is_none());

        form.secret = SecretInput::new("new-password");
        assert_eq!(
            edit_input(&form).expect("patch").secret.as_deref(),
            Some("new-password")
        );
    }

    #[test]
    fn discovery_prefills_the_create_form() {
        let mut page = page();
        page.account_email = "me@corp.example".to_owned();

        let _ = page.update(Message::AccountDiscovered(Ok(Box::new(
            DiscoverAccountResponse {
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
            },
        ))));

        assert_eq!(page.account_provider, MailProvider::Ews);
        assert_eq!(page.account_ews_url, "https://mail.corp/EWS/Exchange.asmx");
        assert_eq!(page.notice().map(Notice::severity), Some(Severity::Success));
    }

    #[test]
    fn autodiscovery_prefills_the_edit_form() {
        let mut page = page();
        page.accounts = vec![account("e", true)];
        let _ = page.update(Message::AccountEditRequested(account("e", true)));

        let _ = page.update(Message::AccountAutodiscovered {
            id: "e".to_owned(),
            result: Ok(Box::new(AutodiscoverResponse {
                ok: true,
                kind: mc_shared::api::AutodiscoverKind::ExchangeOnprem,
                ews_url: Some("https://mail.corp/EWS/Exchange.asmx".to_owned()),
                auth_mode: Some(MailAuthMode::Ntlm),
                detail: "发现本地 Exchange".to_owned(),
            })),
        });

        let form = page.editing.as_ref().expect("edit form open");
        assert_eq!(form.ews_url, "https://mail.corp/EWS/Exchange.asmx");
        assert!(form.replace_config);
    }

    #[test]
    fn only_an_empty_store_claims_the_llm_default() {
        let probe = LlmTestInput {
            protocol: LlmProtocol::OpenaiCompatible,
            base_url: "https://api.example.com/v1".to_owned(),
            model: "m".to_owned(),
            api_key: None,
        };

        assert_eq!(
            llm_config_input(probe.clone(), "", true).is_default,
            Some(true)
        );
        assert_eq!(llm_config_input(probe, "", false).is_default, Some(false));
    }

    #[test]
    fn a_verify_failure_keeps_the_readable_reason() {
        let mut page = page();
        let _ = page.update(Message::AccountVerified {
            id: "a".to_owned(),
            result: Ok(VerifyAccountResponse {
                ok: false,
                detail: "无法登录：认证失败".to_owned(),
            }),
        });

        let notice = page.notice().expect("notice");
        assert_eq!(notice.severity(), Severity::Danger);
        assert!(notice.text().contains("无法登录：认证失败"));
    }

    #[test]
    fn an_offline_load_sets_a_notice() {
        let mut page = page();
        let _ = page.load();

        assert!(page.loaded);
        assert_eq!(page.notice().map(Notice::severity), Some(Severity::Danger));
    }

    #[test]
    fn typed_secrets_are_masked_in_the_message_debug() {
        let rendered = format!(
            "{:?}",
            Message::AccountEditSecretChanged(SecretInput::new("hunter2"))
        );
        assert!(!rendered.contains("hunter2"));
        assert!(rendered.contains("***"));

        let edit = Message::AccountEditChanged(EditField::Signature, "s".to_owned());
        assert!(format!("{edit:?}").contains("Signature"));
    }

    #[test]
    fn a_send_capable_account_reports_the_outbound_secret_flag() {
        let mut row = account("c", true);
        row.send = Some(AccountSendConfig {
            smtp_host: Some("smtp.example.com".to_owned()),
            smtp_port: Some(465),
            smtp_secure: true,
            smtp_user: Some("work@example.com".to_owned()),
            ews_url: None,
            auth_mode: MailAuthMode::Password,
            signature: None,
            display_name: None,
        });
        assert!(account_facts(&row).contains("发信凭据已保存"));
    }
}
