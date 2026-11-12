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
    button, column, container, pick_list, row, scrollable, space, text, text_input,
};
use iced::{Element, Length, Task};
use mc_shared::api::{
    AccountView, CreateAccountInput, LlmConfigInput, LlmConfigView, LlmTestInput, LlmTestResponse,
    UpdateOnboardingInput, UpsertProfileInput,
};
use mc_shared::domain::{InitState, LlmProtocol, MailProvider, UserProfile};
use serde::Deserialize;

use crate::net::ApiClient;
use crate::theme::{self, Severity};

/// IANA zone used when the user leaves the field blank (contract §3.2).
pub const DEFAULT_TIMEZONE: &str = "Asia/Shanghai";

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
    /// Account label changed.
    AccountLabelChanged(String),
    /// Account address changed.
    AccountEmailChanged(String),
    /// Account password / app password changed (write-only).
    AccountSecretChanged(String),
    /// LLM wire protocol changed.
    ProtocolSelected(ProtocolChoice),
    /// LLM gateway base URL changed.
    BaseUrlChanged(String),
    /// LLM model name changed.
    ModelChanged(String),
    /// LLM provider label changed.
    LlmLabelChanged(String),
    /// LLM API key changed (write-only).
    ApiKeyChanged(String),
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
    account_secret: String,
    protocol: LlmProtocol,
    base_url: String,
    model: String,
    llm_label: String,
    api_key: String,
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
            account_secret: String::new(),
            protocol: LlmProtocol::OpenaiCompatible,
            base_url: String::new(),
            model: String::new(),
            llm_label: String::new(),
            api_key: String::new(),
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
    pub fn load(&self) -> Task<Message> {
        match self.client.clone() {
            Some(client) => Task::perform(fetch_onboarding(client), Message::Loaded),
            None => Task::none(),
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
                self.init = init;
                self.loaded = true;
                self.busy = false;
            }
            Message::Loaded(Err(error)) => {
                self.loaded = true;
                self.busy = false;
                self.notice = Some(Notice::Error(error));
            }
            Message::Retry => {
                self.loaded = false;
                self.busy = true;
                return self.load();
            }
            Message::DisplayNameChanged(value) => self.display_name = value,
            Message::AliasesChanged(value) => self.aliases = value,
            Message::EmailsChanged(value) => self.emails = value,
            Message::TimezoneChanged(value) => self.timezone = value,
            Message::ProviderSelected(choice) => self.provider = choice.0,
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

    /// Builds the account write, refusing a malformed address or blank secret.
    fn account_input(&self) -> Result<CreateAccountInput, &'static str> {
        let email = self.account_email.trim();
        if !looks_like_address(email) {
            return Err("请填写有效的邮箱地址。");
        }
        if self.account_secret.is_empty() {
            return Err("请填写密码或应用专用密码（只用于本地加密保存）。");
        }
        let label = self.account_label.trim();

        Ok(CreateAccountInput {
            provider: self.provider,
            label: if label.is_empty() {
                email.to_owned()
            } else {
                label.to_owned()
            },
            email: email.to_owned(),
            config: BTreeMap::new(),
            secret: self.account_secret.clone(),
            send: None,
        })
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
            api_key: non_empty(&self.api_key),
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
            is_default: Some(true),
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
            text("初始化向导").size(20).color(theme::TOKENS.text),
            text("三步就能开始收信；每一步都可以跳过，完成标记会持久化在本地服务端。")
                .size(12)
                .color(theme::TOKENS.text_muted),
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
                .color(theme::TOKENS.text_muted),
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
            text(title).size(16).color(theme::TOKENS.success),
            text(detail).size(12).color(theme::TOKENS.text_muted),
            text("设置 → 通用设置 → 重新打开初始化向导")
                .size(12)
                .color(theme::TOKENS.text_faint),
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
            .color(theme::TOKENS.text),
            text(self.step.hint())
                .size(12)
                .color(theme::TOKENS.text_muted),
            notice,
            fields,
            space::vertical().height(Length::Fill),
            self.footer(),
        ]
        .spacing(10)
        .height(Length::Fill);

        scrollable(content).height(Length::Fill).into()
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
                .color(theme::TOKENS.text_faint),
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
        form = form.push(field(
            "密码 / 应用专用密码（必填，只写）",
            text_input("只加密保存，不会回显", &self.account_secret)
                .secure(true)
                .padding([9, 12])
                .width(Length::Fill)
                .on_input(Message::AccountSecretChanged)
                .into(),
        ));
        form.push(
            text("Graph / EWS 的交互式登录会在账号创建后于设置页完成；此处只保存凭据。")
                .size(11)
                .color(theme::TOKENS.text_faint),
        )
        .into()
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
            text_input("sk-…", &self.api_key)
                .secure(true)
                .padding([9, 12])
                .width(Length::Fill)
                .on_input(Message::ApiKeyChanged)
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
                    .color(theme::TOKENS.text_faint),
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
        text(label).size(12).color(theme::TOKENS.text_muted),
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

/// `Some(value)` when the trimmed field carries content.
fn non_empty(value: &str) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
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
        page.account_secret = "secret".to_owned();
        assert!(page.account_input().is_err());

        page.account_email = "you@example.com".to_owned();
        page.account_secret.clear();
        assert!(page.account_input().is_err());

        page.account_secret = "secret".to_owned();
        let input = page.account_input().expect("valid account");
        assert_eq!(input.label, "you@example.com");
        assert_eq!(input.secret, "secret");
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
        page.account_secret = "app-password".to_owned();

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

        let input = page.llm_input().expect("valid gateway");
        assert_eq!(input.base_url, "https://api.openai.com/v1");
        assert_eq!(input.api_key, None);
        assert_eq!(input.is_default, Some(true));

        page.api_key = " sk-test ".to_owned();
        assert_eq!(
            page.llm_input().expect("valid gateway").api_key.as_deref(),
            Some("sk-test")
        );
    }

    #[test]
    fn the_open_settings_action_reaches_the_shell() {
        let mut page = wizard();
        let _ = page.update(Message::OpenSettings);
        assert_eq!(page.next_event(), Some(WizardEvent::OpenSettings));
    }
}
