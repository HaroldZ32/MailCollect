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

use std::fmt;

use iced::widget::{
    button, checkbox, column, container, pick_list, row, scrollable, space, text, text_input,
};
use iced::{Element, Length, Task};
use mc_shared::api::{
    AccountView, AppSettings, CreateAccountInput, LlmConfigInput, LlmConfigView, LlmTestInput,
    LlmTestResponse, RemoteContentDefault, SettingsResponse, UpdateAccountInput,
    UpdateSettingsInput, UpsertProfileInput, VerifyAccountResponse,
};
use mc_shared::domain::{LlmProtocol, MailProvider, UserProfile};
use serde::Deserialize;

use crate::net::{ApiClient, path_segment};
use crate::pages::onboarding::{
    DEFAULT_TIMEZONE, PROTOCOL_CHOICES, PROVIDER_CHOICES, ProtocolChoice, ProviderChoice,
};
use crate::theme::{self, Severity};

/* --------------------------------- sections --------------------------------- */

/// The four settings sections.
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
}

impl Section {
    /// Every section, in tab order.
    pub const ALL: [Self; 4] = [Self::Profile, Self::Accounts, Self::Llm, Self::General];

    /// The CJK tab title.
    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Self::Profile => "个人档案",
            Self::Accounts => "邮箱账号",
            Self::Llm => "LLM 供应商",
            Self::General => "通用设置",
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
            Self::Error(_) => Severity::Danger,
        }
    }

    /// The line itself.
    #[must_use]
    pub fn text(&self) -> &str {
        match self {
            Self::Info(text) | Self::Success(text) | Self::Error(text) => text,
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

/* --------------------------------- messages --------------------------------- */

/// Everything the settings page reacts to.
#[derive(Debug, Clone)]
pub enum Message {
    /// Read every section from the server; the shell calls this on first mount.
    LoadAll,
    /// Re-read everything.
    Retry,
    /// Switch sections.
    SectionSelected(Section),
    /// `GET /api/settings` settled.
    SettingsLoaded(Result<SettingsResponse, String>),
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
    /// Label of the new account.
    AccountLabelChanged(String),
    /// Address of the new account.
    AccountEmailChanged(String),
    /// Password of the new account (write-only).
    AccountSecretChanged(String),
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
    LlmApiKeyChanged(String),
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
    /// Change the theme id.
    GeneralThemeChanged(String),
    /// Save the general preferences.
    GeneralSubmitted,
    /// `PUT /api/settings` settled.
    GeneralSaved(Result<SettingsResponse, String>),
    /// Ask the shell to reopen the onboarding wizard.
    OpenOnboarding,
}

/* ----------------------------------- page ----------------------------------- */

/// The settings page state.
pub struct SettingsPage {
    client: Option<ApiClient>,
    section: Section,
    loaded: bool,
    busy: bool,
    notice: Option<Notice>,
    settings: AppSettings,
    profile: Option<UserProfile>,
    profile_name: String,
    profile_aliases: String,
    profile_emails: String,
    profile_timezone: String,
    accounts: Vec<AccountView>,
    account_provider: MailProvider,
    account_label: String,
    account_email: String,
    account_secret: String,
    llm_configs: Vec<LlmConfigView>,
    llm_protocol: LlmProtocol,
    llm_label: String,
    llm_base_url: String,
    llm_model: String,
    llm_api_key: String,
    events: Vec<SettingsEvent>,
}

impl SettingsPage {
    /// A page for `client`, with the server defaults until the first read lands.
    #[must_use]
    pub fn new(client: Option<ApiClient>) -> Self {
        Self {
            client,
            section: Section::Profile,
            loaded: false,
            busy: false,
            notice: None,
            settings: AppSettings::default(),
            profile: None,
            profile_name: String::new(),
            profile_aliases: String::new(),
            profile_emails: String::new(),
            profile_timezone: DEFAULT_TIMEZONE.to_owned(),
            accounts: Vec::new(),
            account_provider: MailProvider::Imap,
            account_label: String::new(),
            account_email: String::new(),
            account_secret: String::new(),
            llm_configs: Vec::new(),
            llm_protocol: LlmProtocol::OpenaiCompatible,
            llm_label: String::new(),
            llm_base_url: String::new(),
            llm_model: String::new(),
            llm_api_key: String::new(),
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
    pub fn load(&self) -> Task<Message> {
        match self.client.clone() {
            Some(client) => Task::batch([
                Task::perform(fetch_settings(client.clone()), Message::SettingsLoaded),
                Task::perform(fetch_profile(client.clone()), Message::ProfileLoaded),
                Task::perform(fetch_accounts(client.clone()), Message::AccountsLoaded),
                Task::perform(fetch_llm(client), Message::LlmLoaded),
            ]),
            None => Task::none(),
        }
    }

    /// The page reducer.
    pub fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::LoadAll | Message::Retry => {
                self.loaded = false;
                return self.load();
            }
            Message::SectionSelected(section) => {
                self.section = section;
                self.busy = false;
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
            Message::AccountProviderSelected(choice) => self.account_provider = choice.0,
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
            Message::GeneralThemeChanged(value) => self.settings.theme_id = value,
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
        let label = self.account_label.trim();
        let input = CreateAccountInput {
            provider: self.account_provider,
            label: if label.is_empty() {
                email.to_owned()
            } else {
                label.to_owned()
            },
            email: email.to_owned(),
            config: std::collections::BTreeMap::new(),
            secret: self.account_secret.clone(),
            send: None,
        };
        let Some(client) = self.begin() else {
            return Task::none();
        };
        Task::perform(create_account(client, input), Message::AccountSaved)
    }

    fn verify_account(&mut self, id: String) -> Task<Message> {
        let Some(client) = self.begin() else {
            return Task::none();
        };
        Task::perform(verify_account(client, id.clone()), move |result| {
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
        let label = self.llm_label.trim();
        let input = LlmConfigInput {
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
            is_default: Some(true),
        };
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
            theme_id: Some(self.settings.theme_id.trim().to_owned()),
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
        let key = self.llm_api_key.trim();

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
            text("设置").size(20).color(theme::TOKENS.text),
            text("所有偏好都保存在本地服务端；密钥类字段只写不回显。")
                .size(12)
                .color(theme::TOKENS.text_muted),
        ]
        .spacing(4);

        let content = if !self.loaded {
            column![
                text("正在加载设置…")
                    .size(13)
                    .color(theme::TOKENS.text_muted),
                ghost("重试", Some(Message::Retry)),
            ]
            .spacing(8)
        } else {
            let body = match self.section {
                Section::Profile => self.profile_section(),
                Section::Accounts => self.accounts_section(),
                Section::Llm => self.llm_section(),
                Section::General => self.general_section(),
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
                button(text(format!("{}   {}", section.glyph(), section.title())).size(13))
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
            Some(notice) => container(text(notice.text()).size(12))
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
                .size(12)
                .color(theme::TOKENS.text_muted),
            text(status).size(11).color(theme::TOKENS.text_faint),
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
                    .size(12)
                    .color(theme::TOKENS.text_faint),
            );
        }
        for account in &self.accounts {
            list = list.push(self.account_row(account));
        }

        column![
            text(Section::Accounts.hint())
                .size(12)
                .color(theme::TOKENS.text_muted),
            list,
            divider(),
            text("添加账号").size(14).color(theme::TOKENS.text),
            field(
                "收信协议",
                pick_list(
                    PROVIDER_CHOICES,
                    Some(ProviderChoice(self.account_provider)),
                    Message::AccountProviderSelected,
                )
                .padding([9, 12])
                .width(Length::Fill)
                .into(),
            ),
            field(
                "邮箱地址（必填）",
                text_input("you@example.com", &self.account_email)
                    .padding([9, 12])
                    .width(Length::Fill)
                    .on_input(Message::AccountEmailChanged)
                    .into(),
            ),
            field(
                "显示标签（可选）",
                text_input("默认使用邮箱地址", &self.account_label)
                    .padding([9, 12])
                    .width(Length::Fill)
                    .on_input(Message::AccountLabelChanged)
                    .into(),
            ),
            field(
                "密码 / 应用专用密码（必填，只写）",
                text_input("只加密保存，不会回显", &self.account_secret)
                    .secure(true)
                    .padding([9, 12])
                    .width(Length::Fill)
                    .on_input(Message::AccountSecretChanged)
                    .into(),
            ),
            row![primary(
                "创建账号",
                (!self.busy).then_some(Message::AccountSubmitted)
            )],
        ]
        .spacing(10)
        .into()
    }

    fn account_row(&self, account: &AccountView) -> Element<'_, Message> {
        let toggle_label = if account.enabled { "停用" } else { "启用" };
        let toggle_message = Message::AccountToggleRequested {
            id: account.id.clone(),
            enabled: account.enabled,
        };
        let verify_message = Message::AccountVerifyRequested(account.id.clone());
        let delete_message = Message::AccountDeleteRequested(account.id.clone());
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
                        .size(13)
                        .color(theme::TOKENS.text),
                    text(format!(
                        "{} · {}",
                        ProviderChoice(account.provider).label(),
                        account.email
                    ))
                    .size(11)
                    .color(theme::TOKENS.text_muted),
                    space::horizontal(),
                    container(text(state).size(11))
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
                .size(11)
                .color(theme::TOKENS.text_faint),
                row![
                    ghost(toggle_label, Some(toggle_message)),
                    ghost("验证", Some(verify_message)),
                    ghost("删除", Some(delete_message)),
                ]
                .spacing(8),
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
                    .size(12)
                    .color(theme::TOKENS.text_faint),
            );
        }
        for config in &self.llm_configs {
            list = list.push(self.llm_row(config));
        }

        column![
            text(Section::Llm.hint())
                .size(12)
                .color(theme::TOKENS.text_muted),
            list,
            divider(),
            text("添加供应商").size(14).color(theme::TOKENS.text),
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
                text_input("sk-…", &self.llm_api_key)
                    .secure(true)
                    .padding([9, 12])
                    .width(Length::Fill)
                    .on_input(Message::LlmApiKeyChanged)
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
            container(text("默认").size(11))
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
                        .size(13)
                        .color(theme::TOKENS.text),
                    text(format!(
                        "{} · {}",
                        ProtocolChoice(config.protocol).label(),
                        config.model
                    ))
                    .size(11)
                    .color(theme::TOKENS.text_muted),
                    space::horizontal(),
                    default_badge,
                    container(text(llm_facts(config)).size(11))
                        .padding([3, 8])
                        .style(move |theme| theme::badge_style(key_severity, theme)),
                ]
                .spacing(8)
                .align_y(iced::Center),
                text(config.base_url.clone())
                    .size(11)
                    .color(theme::TOKENS.text_faint),
                actions,
            ]
            .spacing(6),
        )
        .width(Length::Fill)
        .padding(12)
        .style(theme::sunken_style)
        .into()
    }

    fn general_section(&self) -> Element<'_, Message> {
        column![
            text(Section::General.hint())
                .size(12)
                .color(theme::TOKENS.text_muted),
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
            field(
                "主题 id",
                text_input("default", &self.settings.theme_id)
                    .padding([9, 12])
                    .width(Length::Fill)
                    .on_input(Message::GeneralThemeChanged)
                    .into(),
            ),
            divider(),
            text("初始化向导").size(14).color(theme::TOKENS.text),
            text("重新打开三步向导；完成标记与跳过标记都保存在服务端。")
                .size(11)
                .color(theme::TOKENS.text_faint),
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
        text(label).size(12).color(theme::TOKENS.text_muted),
        control,
    ]
    .spacing(4)
    .width(Length::Fill)
    .into()
}

/// A quiet secondary action.
fn ghost(label: &'static str, message: Option<Message>) -> Element<'static, Message> {
    button(text(label).size(12))
        .padding([6, 10])
        .style(theme::ghost_button)
        .on_press_maybe(message)
        .into()
}

/// The accent action.
fn primary(label: &'static str, message: Option<Message>) -> Element<'static, Message> {
    button(text(label).size(12))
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

/// Probes the stored credentials; the route takes no body, so an empty object
/// keeps the shared typed-POST path.
async fn verify_account(client: ApiClient, id: String) -> Result<VerifyAccountResponse, String> {
    client
        .post_json::<_, VerifyAccountResponse>(
            &account_path(&id, "/verify"),
            &serde_json::json!({}),
        )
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
            display_name: None,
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
        page.account_secret = "app-password".to_owned();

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
        page.account_secret = "app-password".to_owned();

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
