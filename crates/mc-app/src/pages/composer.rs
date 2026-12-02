//! Composer page — To/Cc/Bcc, HTML with a plain-text fallback, attachments,
//! per-account signatures, 3-second draft autosave and send/outbox status
//! (AC-M1-09, API contract §8).
//!
//! The page owns only what is being composed; everything else lives on the
//! local server: the draft row (`PUT /api/drafts`, upsert key `accountId` +
//! the client-generated `draftId`), the outbox rows and the send outcome
//! (`POST /api/send`, §8.4). The signature is never concatenated here — the
//! server appends the account's plain-text signature on send, and this page
//! only previews it and toggles `includeSignature` (§8.1).
//!
//! Each edit restarts a 3-second debounce. The timer and HTTP draft write run
//! together, while the reducer receives the final save receipt.
//!
//! Reply / forward context comes from [`SourceMessage`]: the page prefixes the
//! subject and quotes the original below the cursor, and passes
//! `replyToEmailId` so the server derives `In-Reply-To`, `References` and the
//! authoritative quoted text.
//!
//! Bcc is envelope-only: it is typed here and submitted in `OutgoingMessage`,
//! but no stored or local mirror preview renders it (the outbox row shows the
//! subject and the attempt facts only).
//!
//! `#![allow(dead_code)]` is M1-only and is removed by T87, when the shell
//! mounts this page and consumes `new` / `load` / `next_event` / `view`.

#![allow(dead_code)]

use crate::themes::render::{text, text_input};
use std::fmt;
use std::time::{Duration, Instant};

use iced::widget::text_editor::{self, TextEditor};
use iced::widget::{button, checkbox, column, container, pick_list, row, scrollable, space};
use iced::{Background, Element, Length, Task};
use mc_shared::api::{
    AccountView, DraftListResponse, SaveDraftInput, SaveDraftResponse, SendMessageInput,
    SendMessageResponse, SettingsResponse,
};
use mc_shared::domain::{
    AttachmentPayload, ComposeMode, Draft, OutboxItem, OutboxStatus, OutgoingMessage,
};
use mc_shared::events::SendEventData;
use serde::Deserialize;

use crate::net::{ApiClient, path_segment};
use crate::theme::{self, Severity};

mod draft_writes;
mod extensions;
mod recipients;
mod security;
use draft_writes::DraftWrites;
use recipients::{RecipientField, Suggestions};

/// How long the composer waits after the last keystroke before autosaving.
pub const AUTOSAVE_DEBOUNCE: Duration = Duration::from_secs(3);

/// Largest attachment this page will read into base64 (§8.1 carries bytes as
/// base64 inside JSON, so an unbounded file would become an unbounded request).
pub const MAX_ATTACHMENT_BYTES: u64 = 25 * 1024 * 1024;

/* ---------------------------------- types ---------------------------------- */

/// The original message a reply or forward is based on (from the reader lane).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceMessage {
    /// Local email id; becomes `replyToEmailId`.
    pub email_id: String,
    /// Display sender, e.g. `张三 <zhang@example.com>`.
    pub from: String,
    /// Original subject, without any Re:/Fwd: prefix added here.
    pub subject: String,
    /// RFC 3339 stamp shown in the quote header.
    pub sent_at: Option<String>,
    /// Plain-text body used for the local quote preview.
    pub body_text: String,
}

/// Draft autosave state shown next to the compose header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DraftState {
    /// Nothing to save since the last successful save.
    Clean,
    /// An edit is waiting for the debounce window.
    Pending,
    /// A save request is in flight.
    Saving,
    /// The server accepted the draft (`savedAt` is shown when known).
    Saved {
        /// Server stamp of the accepted save.
        saved_at: Option<String>,
    },
    /// The save failed; the text stays in the page.
    Failed(String),
}

impl DraftState {
    /// Short status line.
    #[must_use]
    pub fn label(&self) -> String {
        match self {
            Self::Clean => "无未保存修改".to_owned(),
            Self::Pending => "将在停输 3 秒后自动保存…".to_owned(),
            Self::Saving => "正在保存草稿…".to_owned(),
            Self::Saved { saved_at } => match saved_at {
                Some(stamp) => format!("草稿已保存（{stamp}）"),
                None => "草稿已保存".to_owned(),
            },
            Self::Failed(message) => format!("草稿保存失败：{message}"),
        }
    }

    /// Badge severity of the line.
    #[must_use]
    pub const fn severity(&self) -> Severity {
        match self {
            Self::Clean | Self::Saving => Severity::Info,
            Self::Pending => Severity::Warning,
            Self::Saved { .. } => Severity::Success,
            Self::Failed(_) => Severity::Danger,
        }
    }
}

/// The outcome of the current send, mirrored from `POST /api/send` and the
/// `send` SSE events (§8.4, §9.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendPhase {
    /// Nothing sent yet.
    Idle,
    /// The request is in flight.
    Sending,
    /// Delivered; the draft row was deleted by the server.
    Sent {
        /// Local Sent-mirror id when the server returned one.
        email_id: Option<String>,
    },
    /// Queued in the outbox (offline or retryable failure).
    Queued {
        /// The outbox row the user can watch.
        outbox_id: String,
    },
    /// The request failed; the message stays editable.
    Failed(String),
}

impl SendPhase {
    /// Short status line, or `None` while idle.
    #[must_use]
    pub fn label(&self) -> Option<String> {
        match self {
            Self::Idle => None,
            Self::Sending => Some("正在发送…".to_owned()),
            Self::Sent { email_id } => Some(match email_id {
                Some(id) => format!("已发送（本地镜像 {id}）"),
                None => "已发送".to_owned(),
            }),
            Self::Queued { outbox_id } => Some(format!("已进入发件箱（{outbox_id}），后台重试")),
            Self::Failed(message) => Some(format!("发送失败：{message}")),
        }
    }

    /// Badge severity, or `None` while idle.
    #[must_use]
    pub const fn severity(&self) -> Option<Severity> {
        match self {
            Self::Idle => None,
            Self::Sending => Some(Severity::Info),
            Self::Sent { .. } => Some(Severity::Success),
            Self::Queued { .. } => Some(Severity::Warning),
            Self::Failed(_) => Some(Severity::Danger),
        }
    }
}

/// What the composer asks the shell to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComposerEvent {
    /// The message left the composer; the shell may close the compose pane.
    Sent {
        /// Local Sent-mirror id when delivery was immediate.
        email_id: Option<String>,
    },
}

/// Draft autosave bookkeeping.
#[derive(Debug)]
struct Autosave {
    generation: u64,
    dirty: bool,
    saving: bool,
    state: DraftState,
}

impl Default for Autosave {
    fn default() -> Self {
        Self {
            generation: 0,
            dirty: false,
            saving: false,
            state: DraftState::Clean,
        }
    }
}

impl Autosave {
    /// Records an edit and returns the generation its wake-up must carry.
    fn mark_dirty(&mut self) -> u64 {
        self.generation = self.generation.saturating_add(1);
        self.dirty = true;
        self.saving = false;
        self.state = DraftState::Pending;
        self.generation
    }

    /// Whether a wake-up for `generation` is the latest one and still needed.
    fn due(&self, generation: u64) -> bool {
        self.dirty && generation == self.generation
    }

    /// A save request started.
    fn begin(&mut self) {
        self.dirty = false;
        self.saving = true;
        self.state = DraftState::Saving;
    }

    /// The save landed.
    fn saved(&mut self, saved_at: Option<String>) {
        self.saving = false;
        self.state = if self.dirty {
            DraftState::Pending
        } else {
            DraftState::Saved { saved_at }
        };
    }

    /// The save failed; the next edit schedules another attempt.
    fn failed(&mut self, message: String) {
        self.saving = false;
        self.dirty = true;
        self.state = DraftState::Failed(message);
    }

    /// The message was sent; there is nothing left to autosave.
    fn sent(&mut self) {
        self.dirty = false;
        self.state = DraftState::Clean;
    }
}

/// A user-facing outcome line (composer-local so this page depends on no other
/// page's types — the shell may wrap either).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Notice {
    /// Neutral information.
    Info(String),
    /// A write landed.
    Success(String),
    /// A write, send or read failed.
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

/// The sending account as a `pick_list` option.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountChoice(pub AccountView);

impl fmt::Display for AccountChoice {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{} <{}>", self.0.label, self.0.email)
    }
}

/* --------------------------------- messages -------------------------------- */

/// Everything the composer reacts to.
#[derive(Debug, Clone)]
pub enum Message {
    Extension(extensions::Action),
    /// Load accounts and the compose defaults; the shell calls this on mount.
    Load,
    /// Accounts arrived.
    AccountsLoaded(Result<AccountList, String>),
    /// Settings arrived (only `htmlComposeDefault` is used).
    SettingsLoaded(Result<SettingsResponse, String>),
    /// The sender changed.
    AccountSelected(AccountChoice),
    /// Show / hide the Cc row.
    ShowCcToggled,
    /// Show / hide the Bcc row.
    ShowBccToggled,
    /// To changed.
    ToChanged(String),
    /// Cc changed.
    CcChanged(String),
    /// Bcc changed.
    BccChanged(String),
    /// The asynchronous local address-book lookup finished.
    RecipientSuggestions(u64, Result<Vec<mc_shared::contacts::Suggestion>, ()>),
    /// Insert the exact addresses shown in a suggestion.
    RecipientSuggestionPicked(u64, usize),
    /// Subject changed.
    SubjectChanged(String),
    /// The body editor performed an action.
    BodyEdited(text_editor::Action),
    /// Plain text ↔ HTML.
    #[cfg(test)]
    FormatToggled,
    FormatSelected(bool),
    PreviewToggled,
    /// Include the account signature on send.
    SignatureToggled(bool),
    Security(security::Event),
    /// Enqueue without attempting delivery.
    QueueOnlyToggled(bool),
    /// Attachment path field changed.
    AttachmentPathChanged(String),
    /// Read the typed path into an attachment.
    AttachRequested,
    /// The attachment read settled.
    Attached(Result<AttachmentPayload, String>),
    /// Remove the attachment at this index.
    AttachmentRemoved(usize),
    /// A draft save settled.
    DraftSaved(u64, Result<SaveDraftResponse, String>),
    /// Save now, skipping the debounce.
    DraftSaveRequested,
    /// Stored drafts arrived.
    DraftsLoaded(Result<DraftListResponse, String>),
    /// Restore a saved draft from the list.
    DraftSelected(String),
    /// Start with an empty editor after the current draft has been saved.
    DraftNew,
    /// Send now.
    SendRequested,
    /// The send request settled.
    SendFinished(Result<SendMessageResponse, String>),
    /// A `send` SSE event arrived (the shell forwards it to this reducer).
    SendEvent(SendEventData),
    /// Refresh the outbox list.
    OutboxRefresh,
    /// The outbox list arrived.
    OutboxLoaded(Result<OutboxList, String>),
    /// Retry one failed outbox row.
    OutboxRetry(String),
    /// The retry settled.
    OutboxRetried(Result<OutboxEnvelope, String>),
}

/* --------------------------------- envelopes -------------------------------- */

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountList {
    items: Vec<AccountView>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OutboxList {
    items: Vec<OutboxItem>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct OutboxEnvelope {
    item: OutboxItem,
}

/* ----------------------------------- page ----------------------------------- */

/// The composer state.
pub struct ComposerPage {
    client: Option<ApiClient>,
    mode: ComposeMode,
    draft_id: String,
    reply_to_email_id: Option<String>,
    accounts: Vec<AccountView>,
    account_id: Option<String>,
    to: String,
    /// `to` was prefilled from the replied-to sender and may be cleared as a
    /// self-address once the account list is known.
    auto_to: bool,
    cc: String,
    bcc: String,
    recipient_suggestions: Suggestions,
    show_cc: bool,
    show_bcc: bool,
    subject: String,
    body: text_editor::Content,
    last_body: String,
    restored_body: Option<(String, Option<String>)>,
    html_mode: bool,
    preview: bool,
    format_touched: bool,
    include_signature: bool,
    security: Option<mc_shared::security::OutgoingSecurity>,
    security_keys: Vec<mc_shared::security::KeyView>,
    queue_only: bool,
    attachment_path: String,
    attachments: Vec<AttachmentPayload>,
    autosave: Autosave,
    draft_writes: DraftWrites,
    extensions: extensions::State,
    send_phase: SendPhase,
    outbox: Vec<OutboxItem>,
    drafts: Vec<Draft>,
    notice: Option<Notice>,
    events: Vec<ComposerEvent>,
}

impl ComposerPage {
    /// A fresh message for `client` (`None` = the local service is not up).
    pub fn new(client: Option<ApiClient>) -> Self {
        Self {
            client,
            mode: ComposeMode::New,
            draft_id: new_draft_id(),
            reply_to_email_id: None,
            accounts: Vec::new(),
            account_id: None,
            to: String::new(),
            auto_to: false,
            cc: String::new(),
            bcc: String::new(),
            recipient_suggestions: Suggestions::default(),
            show_cc: false,
            show_bcc: false,
            subject: String::new(),
            body: text_editor::Content::with_text(""),
            last_body: String::new(),
            restored_body: None,
            html_mode: false,
            preview: false,
            format_touched: false,
            include_signature: true,
            security: None,
            security_keys: Vec::new(),
            queue_only: false,
            attachment_path: String::new(),
            attachments: Vec::new(),
            autosave: Autosave::default(),
            draft_writes: DraftWrites::default(),
            extensions: extensions::State::default(),
            send_phase: SendPhase::Idle,
            outbox: Vec::new(),
            drafts: Vec::new(),
            notice: None,
            events: Vec::new(),
        }
    }

    /// A reply to `source` from `account_id`.
    pub fn reply(
        client: Option<ApiClient>,
        account_id: impl Into<String>,
        source: &SourceMessage,
    ) -> Self {
        let mut page = Self::new(client);
        page.account_id = Some(account_id.into());
        page.mode = ComposeMode::Reply;
        page.reply_to_email_id = Some(source.email_id.clone());
        page.subject = prefixed_subject("Re", &source.subject);
        // Thunderbird-style prefill: replying addresses the original sender.
        page.to = source.from.clone();
        page.auto_to = true;
        let text = reply_body(source);
        page.last_body = text.clone();
        page.body = text_editor::Content::with_text(&text);
        page
    }

    /// A forward of `source` from `account_id`.
    pub fn forward(
        client: Option<ApiClient>,
        account_id: impl Into<String>,
        source: &SourceMessage,
    ) -> Self {
        let mut page = Self::new(client);
        page.account_id = Some(account_id.into());
        page.mode = ComposeMode::Forward;
        page.reply_to_email_id = Some(source.email_id.clone());
        page.subject = prefixed_subject("Fwd", &source.subject);
        let text = forward_body(source);
        page.last_body = text.clone();
        page.body = text_editor::Content::with_text(&text);
        page
    }

    /// Resumes a stored draft (§8.2).
    pub fn from_draft(client: Option<ApiClient>, draft: Draft) -> Self {
        let mut page = Self::new(client);
        page.mode = draft.message.mode;
        page.draft_id = draft.id;
        page.account_id = Some(draft.account_id);
        page.reply_to_email_id = draft.message.reply_to_email_id.clone();
        page.to = draft.message.to.join(", ");
        page.cc = draft.message.cc.join(", ");
        page.bcc = draft.message.bcc.join(", ");
        page.show_cc = !draft.message.cc.is_empty();
        page.show_bcc = !draft.message.bcc.is_empty();
        page.subject = draft.message.subject.clone();
        page.html_mode = draft.message.body_html.is_some();
        page.restored_body = Some((
            draft.message.body_text.clone(),
            draft.message.body_html.clone(),
        ));
        page.last_body = draft.message.body_html.unwrap_or(draft.message.body_text);
        page.body = text_editor::Content::with_text(&page.last_body);
        page.last_body = page.body.text();
        page.format_touched = true;
        page.include_signature = draft.message.include_signature;
        page.security = draft.message.security;
        page.attachments = draft.message.attachments;
        page.autosave.state = DraftState::Saved {
            saved_at: Some(draft.saved_at),
        };
        page
    }

    /// Loads accounts and the compose defaults.
    pub fn load(&self) -> Task<Message> {
        match self.client.clone() {
            Some(client) => Task::batch([
                Task::perform(fetch_accounts(client.clone()), Message::AccountsLoaded),
                Task::perform(fetch_settings(client.clone()), Message::SettingsLoaded),
                Task::perform(
                    fetch_outbox(client.clone(), "/api/outbox".to_owned()),
                    Message::OutboxLoaded,
                ),
                Task::perform(fetch_drafts(client), Message::DraftsLoaded),
                self.security
                    .as_ref()
                    .map_or_else(Task::none, |value| self.load_keys(value.scheme)),
            ]),
            None => Task::none(),
        }
    }

    /// The page reducer.
    pub fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::Extension(action) => return self.update_extension(action),
            Message::Load => return self.load(),
            Message::AccountsLoaded(Ok(list)) => {
                self.accounts = list.items;
                if self.account_id.is_none() {
                    self.account_id = self
                        .accounts
                        .iter()
                        .find(|account| account.enabled)
                        .or_else(|| self.accounts.first())
                        .map(|account| account.id.clone());
                }
                self.drop_self_recipient();
            }
            Message::AccountsLoaded(Err(error)) => self.fail(error),
            Message::SettingsLoaded(Ok(response)) => {
                if !self.format_touched {
                    self.html_mode = response.settings.html_compose_default;
                }
            }
            Message::SettingsLoaded(Err(error)) => self.fail(error),
            Message::AccountSelected(choice) => {
                if self.account_id.as_deref() != Some(choice.0.id.as_str()) {
                    // An existing draft key belongs to its original account.
                    self.draft_id = new_draft_id();
                }
                self.account_id = Some(choice.0.id);
                self.drop_self_recipient();
                return self.edited();
            }
            Message::ShowCcToggled => self.show_cc = !self.show_cc,
            Message::ShowBccToggled => self.show_bcc = !self.show_bcc,
            Message::ToChanged(value) => return self.change_recipient(RecipientField::To, value),
            Message::CcChanged(value) => return self.change_recipient(RecipientField::Cc, value),
            Message::BccChanged(value) => return self.change_recipient(RecipientField::Bcc, value),
            Message::RecipientSuggestions(generation, result) => {
                self.recipient_suggestions.complete(generation, result);
            }
            Message::RecipientSuggestionPicked(generation, index) => {
                return self.insert_suggestion(generation, index);
            }
            Message::SubjectChanged(value) => {
                self.recipient_suggestions.clear();
                self.subject = value;
                return self.edited();
            }
            Message::BodyEdited(action) => {
                self.body.perform(action);
                let text = self.body.text();
                if text != self.last_body {
                    self.last_body = text;
                    self.restored_body = None;
                    return self.edited();
                }
            }
            Message::PreviewToggled => self.preview = !self.preview,
            #[cfg(test)]
            Message::FormatToggled => return self.select_format(!self.html_mode),
            Message::FormatSelected(html) => return self.select_format(html),
            Message::Security(event) => return self.update_security(event),
            Message::SignatureToggled(include) => {
                self.include_signature = include;
                return self.edited();
            }
            Message::QueueOnlyToggled(queue_only) => self.queue_only = queue_only,
            Message::AttachmentPathChanged(path) => self.attachment_path = path,
            Message::AttachRequested => {
                let path = self.attachment_path.trim().to_owned();
                if path.is_empty() {
                    self.fail("请填写附件路径。".to_owned());
                    return Task::none();
                }
                self.notice = None;
                return Task::perform(read_attachment(path), Message::Attached);
            }
            Message::Attached(Ok(payload)) => {
                self.attachments.push(payload);
                self.attachment_path.clear();
                return self.edited();
            }
            Message::Attached(Err(error)) => self.fail(error),
            Message::AttachmentRemoved(index) => {
                if index < self.attachments.len() {
                    self.attachments.remove(index);
                    return self.edited();
                }
            }
            Message::DraftSaveRequested => {
                let generation = self.autosave.mark_dirty();
                return self.begin_save(generation);
            }
            Message::DraftSaved(generation, Ok(response))
                if generation == self.autosave.generation =>
            {
                self.autosave.dirty = false;
                self.draft_id = response.draft.id.clone();
                self.autosave.saved(Some(response.draft.saved_at.clone()));
                self.drafts.retain(|draft| draft.id != self.draft_id);
                self.drafts.insert(0, response.draft);
                self.notice = Some(Notice::Success("草稿已保存。".to_owned()));
            }
            Message::DraftSaved(generation, Err(error))
                if generation == self.autosave.generation =>
            {
                self.autosave.failed(error.clone());
                self.fail(format!("草稿保存失败：{error}"));
            }
            Message::DraftSaved(..) => {}
            Message::DraftsLoaded(Ok(response)) => self.drafts = response.items,
            Message::DraftsLoaded(Err(error)) => self.fail(error),
            Message::DraftSelected(id) => {
                if id != self.draft_id
                    && !self.has_unsaved_work()
                    && let Some(draft) = self.drafts.iter().find(|draft| draft.id == id).cloned()
                {
                    self.replace_editor(Self::from_draft(self.client.clone(), draft));
                }
            }
            Message::DraftNew => {
                if !self.has_unsaved_work() {
                    self.replace_editor(Self::new(self.client.clone()));
                }
            }
            Message::SendRequested => return self.submit_send(),
            Message::SendFinished(Ok(response)) => return self.send_settled(response),
            Message::SendFinished(Err(error)) => {
                self.send_phase = SendPhase::Failed(error.clone());
                self.fail(format!("发送失败：{error}"));
                let save = if self.autosave.dirty {
                    self.edited()
                } else {
                    Task::none()
                };
                return Task::batch([self.refresh_outbox(), save]);
            }
            Message::SendEvent(event) => self.apply_send_event(&event),
            Message::OutboxRefresh => return self.refresh_outbox(),
            Message::OutboxLoaded(Ok(list)) => self.outbox = list.items,
            Message::OutboxLoaded(Err(error)) => self.fail(error),
            Message::OutboxRetry(id) => {
                let Some(client) = self.client.clone() else {
                    self.fail("本地服务未连接，无法重试。".to_owned());
                    return Task::none();
                };
                return Task::perform(retry_outbox(client, id), Message::OutboxRetried);
            }
            Message::OutboxRetried(Ok(envelope)) => {
                if let Some(index) = self
                    .outbox
                    .iter()
                    .position(|item| item.id == envelope.item.id)
                {
                    self.outbox[index] = envelope.item;
                } else {
                    self.outbox.push(envelope.item);
                }
                self.notice = Some(Notice::Success("已重新排队。".to_owned()));
            }
            Message::OutboxRetried(Err(error)) => self.fail(error),
        }
        Task::none()
    }

    /* ---------------------------------- state --------------------------------- */

    /// The compose mode this page was opened with.
    #[must_use]
    pub const fn mode(&self) -> ComposeMode {
        self.mode
    }

    /// The stable draft identity sent on every autosave.
    #[must_use]
    pub fn draft_id(&self) -> &str {
        &self.draft_id
    }

    /// The selected sending account.
    #[must_use]
    pub fn account_id(&self) -> Option<&str> {
        self.account_id.as_deref()
    }

    /// Replaces the `To` line (address book pick, shell prefill) and schedules
    /// the draft autosave.
    pub fn set_to(&mut self, to: impl Into<String>) -> Task<Message> {
        self.to = to.into();
        self.auto_to = false;
        self.edited()
    }

    pub(crate) fn set_reply_recipients(&mut self, to: &[String], cc: &[String]) {
        self.to = to.join(", ");
        self.cc = cc.join(", ");
        self.auto_to = false;
        self.show_cc = !cc.is_empty();
    }

    pub(crate) fn has_unsaved_work(&self) -> bool {
        matches!(self.send_phase, SendPhase::Sending)
            || (self.has_content()
                && (self.autosave.dirty
                    || matches!(
                        self.autosave.state,
                        DraftState::Pending | DraftState::Saving | DraftState::Failed(_)
                    )))
    }

    pub(crate) fn replace_editor(&mut self, mut editor: Self) {
        editor.accounts = std::mem::take(&mut self.accounts);
        if editor.account_id.is_none() {
            editor.account_id = self.account_id.clone();
        }
        if !editor.format_touched {
            editor.html_mode = self.html_mode;
        }
        editor.outbox = std::mem::take(&mut self.outbox);
        editor.drafts = std::mem::take(&mut self.drafts);
        editor.autosave.generation = self.autosave.generation;
        editor.recipient_suggestions.generation =
            self.recipient_suggestions.generation.wrapping_add(1);
        *self = editor;
    }

    /// The application-supplied focus for the first recipient field.
    #[must_use]
    pub fn subject(&self) -> &str {
        &self.subject
    }

    /// The body text as currently edited.
    #[must_use]
    pub fn body_text(&self) -> String {
        if let Some((text, _)) = &self.restored_body {
            return text.clone();
        }
        let source = self.body.text();
        if self.html_mode {
            mc_shared::compose::plain_fallback(&mc_shared::compose::clean_html(&source))
        } else {
            source
        }
    }

    /// Whether the body is treated as HTML.
    #[must_use]
    pub const fn html_mode(&self) -> bool {
        self.html_mode
    }

    /// Whether the server should append the account signature.
    #[must_use]
    pub const fn include_signature(&self) -> bool {
        self.include_signature
    }

    /// The selected account's plain-text signature, if it has one.
    #[must_use]
    fn html_signature(&self) -> Option<&str> {
        self.accounts
            .iter()
            .find(|account| Some(account.id.as_str()) == self.account_id())
            .and_then(|account| account.signature_html.as_deref())
    }

    pub fn signature(&self) -> Option<&str> {
        self.accounts
            .iter()
            .find(|account| Some(account.id.as_str()) == self.account_id())
            .and_then(|account| account.signature.as_deref())
            .filter(|signature| !signature.trim().is_empty())
    }

    /// The attachments chosen so far.
    #[must_use]
    pub fn attachments(&self) -> &[AttachmentPayload] {
        &self.attachments
    }

    /// The latest outbox rows.
    #[must_use]
    pub fn outbox(&self) -> &[OutboxItem] {
        &self.outbox
    }

    /// The current draft autosave state.
    #[must_use]
    pub fn draft_state(&self) -> &DraftState {
        &self.autosave.state
    }

    /// The current send outcome.
    #[must_use]
    pub const fn send_phase(&self) -> &SendPhase {
        &self.send_phase
    }

    /// The last outcome line.
    #[must_use]
    pub fn notice(&self) -> Option<&Notice> {
        self.notice.as_ref()
    }

    /// Pops the next shell hand-off, if one is pending.
    pub fn next_event(&mut self) -> Option<ComposerEvent> {
        if self.events.is_empty() {
            None
        } else {
            Some(self.events.remove(0))
        }
    }

    /// Merges one `send` SSE event into the outbox rows and the send phase.
    ///
    /// A failed attempt is retryable, not terminal (§9.3): only `sent` ends the
    /// lifecycle, so a `failed` event leaves the queued phase in place. A row
    /// that has not been fetched yet is left to the following outbox read.
    pub fn apply_send_event(&mut self, event: &SendEventData) {
        if let Some(item) = self
            .outbox
            .iter_mut()
            .find(|item| item.id == event.outbox_id)
        {
            item.status = event.status;
            if event.error.is_some() {
                item.last_error = event.error.clone();
            }
            if event.status == OutboxStatus::Sent && item.sent_at.is_none() {
                item.sent_at = Some(now_stamp());
            }
        }
        let phase = self.send_phase.clone();
        let ended = match phase {
            SendPhase::Queued { outbox_id } => {
                outbox_id == event.outbox_id && event.status == OutboxStatus::Sent
            }
            SendPhase::Sending
            | SendPhase::Idle
            | SendPhase::Sent { .. }
            | SendPhase::Failed(_) => false,
        };
        if ended {
            self.send_phase = SendPhase::Sent {
                email_id: event.email_id.clone(),
            };
        }
    }

    /* ---------------------------------- wiring -------------------------------- */

    fn select_format(&mut self, html: bool) -> Task<Message> {
        self.format_touched = true;
        if self.html_mode == html {
            return Task::none();
        }
        let current = self.body.text();
        let converted = if html {
            mc_shared::compose::escape_text(&current).replace('\n', "<br>")
        } else {
            mc_shared::compose::plain_fallback(&mc_shared::compose::clean_html(&current))
        };
        self.body = text_editor::Content::with_text(&converted);
        self.last_body = self.body.text();
        self.restored_body = None;
        self.html_mode = html;
        self.edited()
    }

    fn edited(&mut self) -> Task<Message> {
        self.clear_extension_preview();
        let generation = self.autosave.mark_dirty();
        self.schedule_save(generation, AUTOSAVE_DEBOUNCE)
    }

    fn begin_save(&mut self, generation: u64) -> Task<Message> {
        self.schedule_save(generation, Duration::ZERO)
    }

    fn schedule_save(&mut self, generation: u64, delay: Duration) -> Task<Message> {
        if !self.autosave.due(generation) {
            return Task::none();
        }
        self.draft_writes.invalidate(generation);
        if matches!(self.send_phase, SendPhase::Sending) {
            return Task::none();
        }
        if !self.has_content() {
            self.autosave.sent();
            return Task::none();
        }
        let Some(client) = self.client.clone() else {
            self.autosave.failed("本地服务未连接".to_owned());
            return Task::none();
        };
        let input = match self.draft_input() {
            Ok(input) => input,
            Err(error) => {
                self.autosave.failed(error);
                return Task::none();
            }
        };
        if delay.is_zero() {
            self.autosave.begin();
        }
        self.draft_writes
            .save(generation, Instant::now() + delay, client, input)
    }

    fn submit_send(&mut self) -> Task<Message> {
        if self.autosave.saving || matches!(self.send_phase, SendPhase::Sending) {
            return Task::none();
        }
        let input = match self.send_input() {
            Ok(input) => input,
            Err(error) => {
                self.fail(error);
                return Task::none();
            }
        };
        let Some(client) = self.client.clone() else {
            self.fail("本地服务未连接，无法发送。".to_owned());
            return Task::none();
        };
        self.autosave.generation = self.autosave.generation.wrapping_add(1);
        self.draft_writes.invalidate(self.autosave.generation);
        self.send_phase = SendPhase::Sending;
        self.notice = None;
        Task::perform(self.draft_writes.send(client, input), Message::SendFinished)
    }

    fn send_settled(&mut self, response: SendMessageResponse) -> Task<Message> {
        match response.status {
            mc_shared::api::SendStatus::Sent => {
                self.send_phase = SendPhase::Sent {
                    email_id: response.email_id.clone(),
                };
                self.autosave.sent();
                self.drafts.retain(|draft| draft.id != self.draft_id);
                // The draft key died with the send (§8.2); continuing to type
                // starts a fresh draft instead of resurrecting that row, and
                // the reply context is consumed exactly once.
                self.draft_id = new_draft_id();
                self.mode = ComposeMode::New;
                self.reply_to_email_id = None;
                self.events.push(ComposerEvent::Sent {
                    email_id: response.email_id,
                });
                self.notice = Some(Notice::Success("已发送。".to_owned()));
                Task::none()
            }
            mc_shared::api::SendStatus::Queued => {
                let outbox_id = response.outbox_id.unwrap_or_default();
                self.send_phase = SendPhase::Queued {
                    outbox_id: outbox_id.clone(),
                };
                self.autosave.sent();
                self.drafts.retain(|draft| draft.id != self.draft_id);
                self.draft_id = new_draft_id();
                self.mode = ComposeMode::New;
                self.reply_to_email_id = None;
                self.notice = Some(Notice::Info("已进入发件箱，后台会继续投递。".to_owned()));
                self.refresh_outbox()
            }
            mc_shared::api::SendStatus::Failed => {
                self.send_phase = SendPhase::Failed(
                    response
                        .error
                        .unwrap_or_else(|| "服务端报告发送失败。".to_owned()),
                );
                self.refresh_outbox()
            }
        }
    }

    fn refresh_outbox(&mut self) -> Task<Message> {
        let Some(client) = self.client.clone() else {
            return Task::none();
        };
        let path = match self.account_id() {
            Some(account) => format!("/api/outbox?accountId={}", path_segment(account)),
            None => "/api/outbox".to_owned(),
        };
        Task::perform(fetch_outbox(client, path), Message::OutboxLoaded)
    }

    fn fail(&mut self, message: String) {
        self.notice = Some(Notice::Error(message));
    }

    /// Clears the reply prefill when the message came from the sending account
    /// itself (`from` name may be anything; only the address decides).
    fn drop_self_recipient(&mut self) {
        if !self.auto_to {
            return;
        }
        let Some(account_id) = self.account_id.as_deref() else {
            return;
        };
        let Some(account) = self
            .accounts
            .iter()
            .find(|account| account.id == account_id)
        else {
            return;
        };
        if self
            .to
            .to_ascii_lowercase()
            .contains(&account.email.to_ascii_lowercase())
        {
            self.to.clear();
            self.auto_to = false;
        }
    }

    fn has_content(&self) -> bool {
        !self.subject.trim().is_empty()
            || !self.last_body.trim().is_empty()
            || !self.to.trim().is_empty()
            || !self.cc.trim().is_empty()
            || !self.bcc.trim().is_empty()
            || !self.attachments.is_empty()
    }

    /// The message as it would be persisted or sent (§8.1).
    fn outgoing(&self) -> OutgoingMessage {
        let text = self.body.text();
        let (body_text, body_html) = if let Some(restored) = &self.restored_body {
            restored.clone()
        } else if self.html_mode {
            let html = mc_shared::compose::clean_html(&text);
            (mc_shared::compose::plain_fallback(&html), Some(html))
        } else {
            (text, None)
        };
        OutgoingMessage {
            mode: self.mode,
            to: split_recipients(&self.to),
            cc: split_recipients(&self.cc),
            bcc: split_recipients(&self.bcc),
            subject: self.subject.clone(),
            body_text,
            body_html,
            attachments: self.attachments.clone(),
            include_signature: self.include_signature,
            reply_to_email_id: self.reply_to_email_id.clone(),
            security: self.outgoing_security(),
        }
    }

    fn draft_input(&self) -> Result<SaveDraftInput, String> {
        let account_id = self
            .account_id
            .clone()
            .ok_or_else(|| "请选择发件账号后再保存草稿。".to_owned())?;
        Ok(SaveDraftInput {
            account_id,
            draft_id: Some(self.draft_id.clone()),
            message: self.outgoing(),
        })
    }

    fn send_input(&self) -> Result<SendMessageInput, String> {
        let account_id = self
            .account_id
            .clone()
            .ok_or_else(|| "请选择发件账号。".to_owned())?;
        let message = self.outgoing();
        validate_recipients(&message)?;
        Ok(SendMessageInput {
            account_id,
            message,
            draft_id: Some(self.draft_id.clone()),
            queue_only: self.queue_only.then_some(true),
            idempotency_key: None,
        })
    }

    /* ----------------------------------- view --------------------------------- */

    /// The Elm view.
    fn themed_editor(&self) -> Element<'_, Message> {
        let selected = theme::current();
        let editor = TextEditor::new(&self.body)
            .height(Length::Fixed(260.0))
            .padding(12)
            .placeholder(if self.html_mode {
                "<p>你好，……</p>"
            } else {
                "你好，……"
            })
            .on_action(Message::BodyEdited);
        if selected.builtin {
            return editor.into();
        }
        let font = if self.html_mode {
            selected.mono
        } else {
            selected.ui
        };
        editor
            .font(font)
            .size(f32::from(selected.size))
            .style(move |iced_theme, status| {
                let mut style = text_editor::default(iced_theme, status);
                style.border.radius = selected.tokens.radii.control.into();
                style
            })
            .into()
    }

    pub fn view(&self) -> Element<'_, Message> {
        let header = row![
            column![
                text("撰写")
                    .size(theme::text_size(20.0))
                    .color(theme::tokens().text),
                text("收件人、抄送与密送、HTML/纯文本、附件与每账号签名；停输 3 秒自动存草稿。")
                    .size(theme::text_size(12.0))
                    .color(theme::tokens().text_muted),
            ]
            .spacing(4),
            space::horizontal(),
            self.draft_badge(),
        ]
        .align_y(iced::Center);

        let editor = column![
            self.draft_picker(),
            self.account_line(),
            self.recipient_lines(),
            self.security_panel(),
            field(
                "主题",
                text_input("主题", &self.subject)
                    .padding([9, 12])
                    .width(Length::Fill)
                    .on_input(Message::SubjectChanged)
                    .into(),
            ),
            self.format_line(),
            self.extension_panel(),
            self.preview_panel(),
            field(
                if self.html_mode {
                    "正文（HTML 源码）"
                } else {
                    "正文"
                },
                self.themed_editor(),
            ),
            self.signature_panel(),
            self.attachment_panel(),
            self.send_bar(),
        ]
        .spacing(10);

        container(
            column![
                header,
                self.notice_line(),
                scrollable(column![editor, self.outbox_panel()].spacing(14)).height(Length::Fill),
            ]
            .spacing(14),
        )
        .width(Length::Fill)
        .height(Length::Fill)
        .padding(24)
        .style(theme::card_style)
        .into()
    }

    fn draft_picker(&self) -> Element<'_, Message> {
        let editable = !self.has_unsaved_work();
        let choices: Vec<_> = self
            .drafts
            .iter()
            .filter(|_| editable)
            .map(DraftChoice::from)
            .collect();
        let selected = choices
            .iter()
            .find(|choice| choice.id == self.draft_id)
            .cloned();
        let placeholder = if editable {
            "打开草稿"
        } else {
            "保存当前草稿后可切换"
        };
        let picker = pick_list(choices, selected, |choice| {
            Message::DraftSelected(choice.id)
        })
        .placeholder(placeholder);
        row![
            ghost("新建邮件", editable.then_some(Message::DraftNew)),
            picker
        ]
        .spacing(8)
        .align_y(iced::Center)
        .into()
    }

    fn account_line(&self) -> Element<'_, Message> {
        let choices: Vec<AccountChoice> =
            self.accounts.iter().cloned().map(AccountChoice).collect();
        let selected = self
            .accounts
            .iter()
            .find(|account| Some(account.id.as_str()) == self.account_id())
            .cloned()
            .map(AccountChoice);
        let has_accounts = !choices.is_empty();

        let signature_state = if self.signature().is_some() || self.html_signature().is_some() {
            "该账号已配置签名"
        } else if self.accounts.is_empty() {
            "尚未读取账号"
        } else {
            "该账号未设置签名"
        };

        let offline = self.client.is_none().then(|| {
            container(
                text("本地服务未连接：草稿不会保存，发送不可用。").size(theme::text_size(12.0)),
            )
            .padding([6, 10])
            .style(|theme| theme::badge_style(Severity::Warning, theme))
        });

        let mut line = column![
            field(
                "发件账号",
                pick_list(choices, selected, Message::AccountSelected)
                    .style(move |theme, status| {
                        let mut style = iced::widget::pick_list::default(theme, status);
                        // A newly selectable field must repaint its whole background.
                        if !has_accounts {
                            style.background = Background::Color(theme::tokens().surface_sunken);
                        }
                        style
                    })
                    .padding([9, 12])
                    .width(Length::Fill)
                    .into(),
            ),
            text(signature_state)
                .size(theme::text_size(11.0))
                .color(theme::tokens().text_faint),
        ]
        .spacing(4);
        if let Some(banner) = offline {
            line = line.push(banner);
        }
        line.into()
    }

    fn recipient_lines(&self) -> Element<'_, Message> {
        let mut lines = column![
            row![
                self.recipient_field(
                    RecipientField::To,
                    "收件人（To）",
                    "a@example.com, b@example.com",
                    &self.to
                ),
                column![
                    space::vertical().height(Length::Fixed(18.0)),
                    row![
                        ghost("抄送", Some(Message::ShowCcToggled)),
                        ghost("密送", Some(Message::ShowBccToggled)),
                    ]
                    .spacing(4),
                ]
                .width(Length::Fixed(140.0)),
            ]
            .spacing(8)
            .align_y(iced::Center)
        ]
        .spacing(8);

        if self.show_cc {
            lines = lines.push(self.recipient_field(
                RecipientField::Cc,
                "抄送（Cc）",
                "cc@example.com",
                &self.cc,
            ));
        }
        if self.show_bcc {
            lines = lines.push(self.recipient_field(
                RecipientField::Bcc,
                "密送（Bcc）",
                "bcc@example.com",
                &self.bcc,
            ));
        }
        lines.into()
    }

    fn format_line(&self) -> Element<'_, Message> {
        let plain_active = !self.html_mode;
        row![
            button(text("纯文本").size(theme::text_size(12.0)))
                .padding([6, 12])
                .style(move |theme, status| theme::nav_item_style(plain_active, theme, status))
                .on_press(Message::FormatSelected(false)),
            button(text("HTML").size(theme::text_size(12.0)))
                .padding([6, 12])
                .style(move |theme, status| theme::nav_item_style(!plain_active, theme, status))
                .on_press(Message::FormatSelected(true)),
            text(if self.html_mode {
                "发送时带 HTML，纯文本回退由本地剥离标签生成。"
            } else {
                "只发送纯文本。"
            })
            .size(theme::text_size(11.0))
            .color(theme::tokens().text_faint),
        ]
        .spacing(8)
        .align_y(iced::Center)
        .into()
    }

    fn preview_panel(&self) -> Element<'_, Message> {
        let toggle = button(if self.preview {
            "关闭预览"
        } else {
            "预览正文"
        })
        .style(theme::ghost_button)
        .on_press(Message::PreviewToggled);
        if !self.preview {
            return toggle.into();
        }
        let signed = mc_shared::compose::with_signature(
            &self.outgoing(),
            self.signature(),
            self.html_signature(),
        );
        let content = signed
            .body_html
            .as_deref()
            .map(mc_shared::compose::plain_fallback)
            .unwrap_or(signed.body_text);
        column![
            toggle,
            text("安全正文预览").size(theme::text_size(12.0)),
            text(content).size(theme::text_size(14.0))
        ]
        .spacing(6)
        .into()
    }

    fn signature_panel(&self) -> Element<'_, Message> {
        let signed = mc_shared::compose::with_signature(
            &OutgoingMessage {
                body_html: self.html_mode.then(String::new),
                include_signature: true,
                ..Default::default()
            },
            self.signature(),
            self.html_signature(),
        );
        if self.signature().is_some() || self.html_signature().is_some() {
            let preview = signed
                .body_html
                .as_deref()
                .map(mc_shared::compose::plain_fallback)
                .unwrap_or(signed.body_text);
            container(
                column![
                    row![
                        text("签名")
                            .size(theme::text_size(12.0))
                            .color(theme::tokens().text_muted),
                        space::horizontal(),
                        checkbox(self.include_signature)
                            .label("随信附带")
                            .text_size(12)
                            .on_toggle(Message::SignatureToggled),
                    ]
                    .align_y(iced::Center),
                    text(if self.include_signature {
                        preview
                    } else {
                        "本封邮件不附带签名。".to_owned()
                    })
                    .size(theme::text_size(12.0))
                    .color(theme::tokens().text),
                    text("签名由发件账号决定，发送时附加。")
                        .size(theme::text_size(11.0))
                        .color(theme::tokens().text_faint),
                ]
                .spacing(4),
            )
            .width(Length::Fill)
            .padding(12)
            .style(theme::sunken_style)
            .into()
        } else {
            container(
                text("当前账号没有签名。")
                    .size(theme::text_size(11.0))
                    .color(theme::tokens().text_faint),
            )
            .width(Length::Fill)
            .padding([6, 12])
            .style(theme::sunken_style)
            .into()
        }
    }

    fn attachment_panel(&self) -> Element<'_, Message> {
        let mut list = column![].spacing(4);
        for (index, attachment) in self.attachments.iter().enumerate() {
            list = list.push(
                row![
                    text(&attachment.filename)
                        .size(theme::text_size(12.0))
                        .color(theme::tokens().text),
                    text(format!(
                        "{} · {}",
                        format_size(attachment.size),
                        attachment.mime_type
                    ))
                    .size(theme::text_size(11.0))
                    .color(theme::tokens().text_faint),
                    space::horizontal(),
                    ghost("移除", Some(Message::AttachmentRemoved(index))),
                ]
                .spacing(8)
                .align_y(iced::Center),
            );
        }

        column![
            field(
                "附件路径",
                row![
                    text_input("例如 /home/me/报告.pdf", &self.attachment_path)
                        .padding([9, 12])
                        .width(Length::Fill)
                        .on_input(Message::AttachmentPathChanged),
                    primary(
                        "添加附件",
                        (!self.attachment_path.trim().is_empty())
                            .then_some(Message::AttachRequested),
                    ),
                ]
                .spacing(8)
                .align_y(iced::Center)
                .into(),
            ),
            text(format!(
                "附件以 base64 随草稿/发送提交，单个上限 {}。",
                format_size(MAX_ATTACHMENT_BYTES)
            ))
            .size(theme::text_size(11.0))
            .color(theme::tokens().text_faint),
            list,
        ]
        .spacing(6)
        .into()
    }

    fn send_bar(&self) -> Element<'_, Message> {
        let mut actions = row![
            primary(
                "发送",
                (!self.autosave.saving && !matches!(self.send_phase, SendPhase::Sending))
                    .then_some(Message::SendRequested),
            ),
            ghost("立即保存草稿", Some(Message::DraftSaveRequested)),
            ghost("刷新发件箱", Some(Message::OutboxRefresh)),
            checkbox(self.queue_only)
                .label("离线入队")
                .text_size(12)
                .on_toggle(Message::QueueOnlyToggled),
        ]
        .spacing(10)
        .align_y(iced::Center);

        if let Some(line) = self.send_line() {
            actions = actions.push(space::horizontal()).push(line);
        }
        actions.into()
    }

    fn send_line(&self) -> Option<Element<'_, Message>> {
        let label = self.send_phase.label()?;
        let severity = self.send_phase.severity()?;
        Some(
            container(text(label).size(theme::text_size(12.0)))
                .padding([6, 10])
                .style(move |theme| theme::badge_style(severity, theme))
                .into(),
        )
    }

    fn draft_badge(&self) -> Element<'_, Message> {
        container(text(self.autosave.state.label()).size(theme::text_size(11.0)))
            .padding([6, 10])
            .style(|theme| theme::badge_style(self.autosave.state.severity(), theme))
            .into()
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

    fn outbox_panel(&self) -> Element<'_, Message> {
        let mut rows = column![].spacing(6);
        for item in &self.outbox {
            let severity = status_severity(item.status);
            let facts = match (&item.last_error, item.attempts) {
                (Some(error), attempts) => format!("尝试 {attempts} 次 · {error}"),
                (None, attempts) => format!("尝试 {attempts} 次"),
            };
            rows = rows.push(
                container(
                    row![
                        container(text(status_label(item.status)).size(theme::text_size(11.0)))
                            .padding([2, 8])
                            .style(move |theme| theme::badge_style(severity, theme)),
                        text(&item.message.subject)
                            .size(theme::text_size(12.0))
                            .color(theme::tokens().text),
                        text(facts)
                            .size(theme::text_size(11.0))
                            .color(theme::tokens().text_faint),
                        space::horizontal(),
                        ghost("重试", retry_target(item)),
                    ]
                    .spacing(10)
                    .align_y(iced::Center),
                )
                .width(Length::Fill)
                .padding([8, 12])
                .style(theme::sunken_style),
            );
        }

        let empty: Element<'_, Message> = container(
            text("发件箱为空。")
                .size(theme::text_size(12.0))
                .color(theme::tokens().text_faint),
        )
        .padding([8, 12])
        .style(theme::sunken_style)
        .into();
        let listing: Element<'_, Message> = if self.outbox.is_empty() {
            empty
        } else {
            rows.into()
        };

        column![
            row![
                text("发件箱")
                    .size(theme::text_size(14.0))
                    .color(theme::tokens().text),
                text("失败可手动重试；后台按退避自动重试。")
                    .size(theme::text_size(11.0))
                    .color(theme::tokens().text_faint),
            ]
            .spacing(8)
            .align_y(iced::Center),
            listing,
        ]
        .spacing(8)
        .into()
    }
}

#[derive(Clone, PartialEq, Eq)]
struct DraftChoice {
    id: String,
    label: String,
}

impl From<&Draft> for DraftChoice {
    fn from(draft: &Draft) -> Self {
        let subject = draft.message.subject.trim();
        let label = if subject.is_empty() {
            "无主题"
        } else {
            subject
        };
        Self {
            id: draft.id.clone(),
            label: label.to_owned(),
        }
    }
}

impl fmt::Display for DraftChoice {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.label)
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

fn retry_target(item: &OutboxItem) -> Option<Message> {
    matches!(item.status, OutboxStatus::Failed | OutboxStatus::Queued)
        .then(|| Message::OutboxRetry(item.id.clone()))
}

/// Splits a recipient field on `,` / `;` / line breaks.
///
/// Whitespace is NOT a separator: `张三 <zhang@example.com>` is one recipient,
/// and a quoted display name may contain a comma (`"Doe, John" <j@x.com>`).
#[must_use]
pub fn split_recipients(raw: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut escaped = false;
    for character in raw.chars() {
        if escaped {
            current.push(character);
            escaped = false;
            continue;
        }
        match character {
            '\\' if quoted => {
                current.push(character);
                escaped = true;
            }
            '"' => {
                quoted = !quoted;
                current.push(character);
            }
            ',' | ';' | '\n' | '\r' if !quoted => push_trimmed(&mut parts, &mut current),
            _ => current.push(character),
        }
    }
    push_trimmed(&mut parts, &mut current);
    parts
}

/// Pushes the trimmed value of `current` when it is not empty, then clears it.
fn push_trimmed(parts: &mut Vec<String>, current: &mut String) {
    let trimmed = current.trim();
    if !trimmed.is_empty() {
        parts.push(trimmed.to_owned());
    }
    current.clear();
}

/// Send-side validation (§8.1): at least one recipient, each containing `@`.
fn validate_recipients(message: &OutgoingMessage) -> Result<(), String> {
    let all = message
        .to
        .iter()
        .chain(&message.cc)
        .chain(&message.bcc)
        .collect::<Vec<_>>();
    if all.is_empty() {
        return Err("至少需要一个收件人（To/Cc/Bcc）。".to_owned());
    }
    match all.iter().find(|address| !address.contains('@')) {
        Some(address) => Err(format!("收件人地址无效：{address}")),
        None => Ok(()),
    }
}

/// `Re:` / `Fwd:` without duplicating an existing prefix.
#[must_use]
pub fn prefixed_subject(prefix: &str, subject: &str) -> String {
    let trimmed = subject.trim();
    let head = format!("{prefix}:");
    if trimmed
        .to_ascii_lowercase()
        .starts_with(&head.to_ascii_lowercase())
    {
        return trimmed.to_owned();
    }
    format!("{prefix}: {trimmed}").trim_end().to_owned()
}

/// The body a reply starts with: a quote header plus the quoted original.
#[must_use]
pub fn reply_body(source: &SourceMessage) -> String {
    let when = source
        .sent_at
        .as_deref()
        .map(|stamp| format!("{stamp}，"))
        .unwrap_or_default();
    format!(
        "\n\n在 {when}{} 写道：\n{}",
        source.from,
        quote_lines(&source.body_text)
    )
}

/// The body a forward starts with: a header block plus the original.
#[must_use]
pub fn forward_body(source: &SourceMessage) -> String {
    let when = source.sent_at.as_deref().unwrap_or("未知时间");
    format!(
        "\n\n---------- 转发的邮件 ----------\n发件人：{}\n主题：{}\n时间：{when}\n\n{}",
        source.from, source.subject, source.body_text
    )
}

/// Prefixes every line with `> ` for the reply quote.
fn quote_lines(body: &str) -> String {
    body.lines()
        .map(|line| format!("> {line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Renders HTML as the plain-text fallback (§8.1 `bodyText`).
#[must_use]
#[cfg(test)]
fn html_to_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut tag = String::new();
    let mut in_tag = false;
    for character in html.chars() {
        match character {
            '<' => {
                in_tag = true;
                tag.clear();
            }
            '>' if in_tag => {
                in_tag = false;
                let name = tag
                    .trim()
                    .trim_start_matches('/')
                    .trim_end_matches('/')
                    .trim()
                    .to_ascii_lowercase();
                let name = name.split_whitespace().next().unwrap_or_default();
                if matches!(
                    name,
                    "br" | "p" | "div" | "li" | "tr" | "h1" | "h2" | "h3" | "blockquote"
                ) {
                    out.push('\n');
                }
            }
            _ if in_tag => tag.push(character),
            _ => out.push(character),
        }
    }
    let text = decode_entities(&out);
    // `</div><p>` would otherwise leave a blank line for every nesting pair;
    // a fallback body only needs one newline per block boundary.
    let mut compact = String::with_capacity(text.len());
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        if !compact.is_empty() {
            compact.push('\n');
        }
        compact.push_str(line);
    }
    compact
}

/// Decodes the entities a composer can plausibly emit, `&amp;` last.
fn decode_entities(text: &str) -> String {
    text.replace("&nbsp;", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// Standard base64 (RFC 4648 §4) with padding.
#[must_use]
pub fn base64_encode(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let first = chunk.first().copied().unwrap_or(0);
        let second = chunk.get(1).copied().unwrap_or(0);
        let third = chunk.get(2).copied().unwrap_or(0);
        out.push(char::from(ALPHABET[usize::from(first >> 2)]));
        out.push(char::from(
            ALPHABET[usize::from(((first & 0b11) << 4) | (second >> 4))],
        ));
        if chunk.len() > 1 {
            out.push(char::from(
                ALPHABET[usize::from(((second & 0b1111) << 2) | (third >> 6))],
            ));
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(char::from(ALPHABET[usize::from(third & 0b11_1111)]));
        } else {
            out.push('=');
        }
    }
    out
}

/// The rejection line for an attachment over [`MAX_ATTACHMENT_BYTES`].
fn oversize_attachment(size: u64) -> String {
    format!(
        "附件 {} 超过上限 {}。",
        format_size(size),
        format_size(MAX_ATTACHMENT_BYTES)
    )
}

/// A best-effort MIME type from the file name (`application/octet-stream`).
#[must_use]
pub fn mime_for_path(filename: &str) -> &'static str {
    let extension = filename
        .rsplit_once('.')
        .map(|(_, extension)| extension.to_ascii_lowercase())
        .unwrap_or_default();
    match extension.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "pdf" => "application/pdf",
        "txt" | "log" => "text/plain",
        "csv" => "text/csv",
        "html" | "htm" => "text/html",
        "json" => "application/json",
        "eml" => "message/rfc822",
        "zip" => "application/zip",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "ppt" => "application/vnd.ms-powerpoint",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        _ => "application/octet-stream",
    }
}

/// Human-readable byte size.
#[must_use]
pub fn format_size(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    let bytes_float = bytes as f64;
    if bytes_float < KIB {
        format!("{bytes} B")
    } else if bytes_float < KIB * KIB {
        format!("{:.1} KB", bytes_float / KIB)
    } else {
        format!("{:.1} MB", bytes_float / (KIB * KIB))
    }
}

fn status_label(status: OutboxStatus) -> &'static str {
    match status {
        OutboxStatus::Queued => "排队中",
        OutboxStatus::Sending => "发送中",
        OutboxStatus::Failed => "失败",
        OutboxStatus::Sent => "已发送",
    }
}

const fn status_severity(status: OutboxStatus) -> Severity {
    match status {
        OutboxStatus::Queued => Severity::Warning,
        OutboxStatus::Sending => Severity::Info,
        OutboxStatus::Failed => Severity::Danger,
        OutboxStatus::Sent => Severity::Success,
    }
}

/// A fresh client-generated draft identity (§8.2 upsert key).
fn new_draft_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// UTC RFC 3339 stamp for events that arrive without one.
fn now_stamp() -> String {
    format!(
        "{}",
        jiff::Timestamp::now().display_with_offset(jiff::tz::Offset::UTC)
    )
}

/* ----------------------------------- wire ----------------------------------- */

async fn fetch_accounts(client: ApiClient) -> Result<AccountList, String> {
    client
        .get_json::<AccountList>("/api/accounts")
        .await
        .map_err(|error| error.to_string())
}

async fn fetch_settings(client: ApiClient) -> Result<SettingsResponse, String> {
    client
        .get_json::<SettingsResponse>("/api/settings")
        .await
        .map_err(|error| error.to_string())
}

async fn fetch_drafts(client: ApiClient) -> Result<DraftListResponse, String> {
    client
        .get_json::<DraftListResponse>("/api/drafts")
        .await
        .map_err(|error| error.to_string())
}

async fn save_draft(client: ApiClient, input: SaveDraftInput) -> Result<SaveDraftResponse, String> {
    client
        .put_json::<_, SaveDraftResponse>("/api/drafts", &input)
        .await
        .map_err(|error| error.to_string())
}

async fn send_message(
    client: ApiClient,
    input: SendMessageInput,
) -> Result<SendMessageResponse, String> {
    client
        .post_json::<_, SendMessageResponse>("/api/send", &input)
        .await
        .map_err(|error| error.to_string())
}

async fn fetch_outbox(client: ApiClient, path: String) -> Result<OutboxList, String> {
    client
        .get_json::<OutboxList>(&path)
        .await
        .map_err(|error| error.to_string())
}

async fn retry_outbox(client: ApiClient, id: String) -> Result<OutboxEnvelope, String> {
    client
        .post_json::<_, OutboxEnvelope>(
            &format!("/api/outbox/{}/retry", path_segment(&id)),
            &serde_json::json!({}),
        )
        .await
        .map_err(|error| error.to_string())
}

async fn read_attachment(path: String) -> Result<AttachmentPayload, String> {
    // Stat first: a multi-GB path must be rejected without allocating it.
    let size = tokio::fs::metadata(&path)
        .await
        .map_err(|error| format!("无法读取 {path}：{error}"))?
        .len();
    if size > MAX_ATTACHMENT_BYTES {
        return Err(oversize_attachment(size));
    }
    let bytes = tokio::fs::read(&path)
        .await
        .map_err(|error| format!("无法读取 {path}：{error}"))?;
    // The file may have grown between the stat and the read; keep the bound.
    let size = bytes.len() as u64;
    if size > MAX_ATTACHMENT_BYTES {
        return Err(oversize_attachment(size));
    }
    let filename = std::path::Path::new(&path)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("attachment")
        .to_owned();
    let mime_type = mime_for_path(&filename);
    Ok(AttachmentPayload {
        filename,
        mime_type: mime_type.to_owned(),
        size,
        data_base64: base64_encode(&bytes),
    })
}

/* ---------------------------------- tests ----------------------------------- */

#[cfg(test)]
mod tests {
    #[test]
    fn selecting_a_saved_html_draft_restores_source_for_the_next_save() {
        let mut page = page();
        let draft = Draft {
            id: "persisted-draft".to_owned(),
            account_id: "acc-1".to_owned(),
            saved_at: "2026-11-12T01:00:00Z".to_owned(),
            message: OutgoingMessage {
                body_text: "Paragraph".to_owned(),
                body_html: Some("<p>Paragraph</p>".to_owned()),
                ..page.outgoing()
            },
        };
        let _ = page.update(Message::DraftsLoaded(Ok(DraftListResponse {
            items: vec![draft],
        })));
        let _ = page.update(Message::DraftSelected("persisted-draft".to_owned()));
        assert_eq!(page.draft_id(), "persisted-draft");
        assert_eq!(
            page.outgoing().body_html.as_deref(),
            Some("<p>Paragraph</p>")
        );
        assert_eq!(page.outgoing().body_text, "Paragraph");
    }

    use super::*;
    use crate::net::NetConfig;
    use mc_shared::api::SendStatus;
    use mc_shared::domain::OutboxStatus;

    fn source() -> SourceMessage {
        SourceMessage {
            email_id: "mail-1".to_owned(),
            from: "张三 <zhang@example.com>".to_owned(),
            subject: "季度报告".to_owned(),
            sent_at: Some("2026-11-01T08:00:00Z".to_owned()),
            body_text: "第一行\n第二行".to_owned(),
        }
    }

    fn page() -> ComposerPage {
        let mut page = ComposerPage::new(None);
        page.account_id = Some("acc-1".to_owned());
        page.to = "a@example.com".to_owned();
        page
    }

    #[test]
    fn a_new_page_is_a_plain_text_new_message_with_a_stable_draft_id() {
        let page = ComposerPage::new(None);
        assert_eq!(page.mode(), ComposeMode::New);
        assert_eq!(page.draft_id().len(), 32);
        assert!(!page.html_mode());
        assert!(page.include_signature());
        assert_eq!(page.draft_state(), &DraftState::Clean);
        assert_eq!(page.send_phase(), &SendPhase::Idle);
    }

    #[test]
    fn reply_prefixes_the_subject_once_and_quotes_the_original() {
        let page = ComposerPage::reply(None, "acc-1", &source());
        assert_eq!(page.mode(), ComposeMode::Reply);
        assert_eq!(page.subject(), "Re: 季度报告");
        assert!(page.body_text().contains("在 2026-11-01T08:00:00Z，张三"));
        assert!(page.body_text().contains("> 第一行\n> 第二行"));
        let message = page.outgoing();
        assert_eq!(message.reply_to_email_id.as_deref(), Some("mail-1"));
    }

    #[test]
    fn prefixed_subject_never_duplicates_an_existing_prefix() {
        assert_eq!(prefixed_subject("Re", "Re: 报告"), "Re: 报告");
        assert_eq!(prefixed_subject("Re", "re: 报告"), "re: 报告");
        assert_eq!(prefixed_subject("Fwd", "报告"), "Fwd: 报告");
        assert_eq!(prefixed_subject("Fwd", "Fwd: 报告"), "Fwd: 报告");
        assert_eq!(prefixed_subject("Re", ""), "Re:");
    }

    #[test]
    fn a_reply_prefills_the_sender_and_is_immediately_sendable() {
        let page = ComposerPage::reply(None, "acc-1", &source());
        assert_eq!(
            page.outgoing().to,
            vec!["张三 <zhang@example.com>".to_owned()]
        );
        assert!(
            page.send_input().is_ok(),
            "a reply must not need retyping To"
        );
    }

    #[test]
    fn a_reply_from_your_own_account_does_not_prefill_itself() {
        let mut own = source();
        own.from = "我 <work@example.com>".to_owned();
        let mut page = ComposerPage::reply(None, "acc-1", &own);
        assert_eq!(page.outgoing().to, vec!["我 <work@example.com>".to_owned()]);
        let _ = page.update(Message::AccountsLoaded(Ok(AccountList {
            items: vec![account("acc-1", None)],
        })));
        assert!(
            page.outgoing().to.is_empty(),
            "the account address must not be autofilled as a reply recipient"
        );
    }

    #[test]
    fn a_reply_to_someone_else_keeps_the_prefill_after_accounts_load() {
        let mut page = ComposerPage::reply(None, "acc-1", &source());
        let _ = page.update(Message::AccountsLoaded(Ok(AccountList {
            items: vec![account("acc-1", None)],
        })));
        assert_eq!(
            page.outgoing().to,
            vec!["张三 <zhang@example.com>".to_owned()]
        );
        assert!(page.send_input().is_ok());
    }

    #[test]
    fn a_forward_starts_without_recipients() {
        let page = ComposerPage::forward(None, "acc-1", &source());
        assert!(page.outgoing().to.is_empty());
    }

    #[tokio::test]
    async fn an_oversized_attachment_is_rejected_before_reading_it() {
        let dir =
            std::env::temp_dir().join(format!("mc-composer-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("huge.bin");
        let file = tokio::fs::File::create(&path).await.expect("sparse file");
        file.set_len(MAX_ATTACHMENT_BYTES + 1)
            .await
            .expect("sparse length");
        drop(file);

        let error = read_attachment(path.to_string_lossy().into_owned())
            .await
            .expect_err("must reject an oversized attachment");
        assert!(error.contains("超过上限"), "unexpected error: {error}");

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[test]
    fn forward_keeps_the_original_header_block() {
        let page = ComposerPage::forward(None, "acc-1", &source());
        assert_eq!(page.mode(), ComposeMode::Forward);
        assert_eq!(page.subject(), "Fwd: 季度报告");
        assert!(
            page.body_text()
                .contains("---------- 转发的邮件 ----------")
        );
        assert!(
            page.body_text()
                .contains("发件人：张三 <zhang@example.com>")
        );
        assert!(page.body_text().contains("第一行\n第二行"));
    }

    #[test]
    fn recipients_split_on_separators_only() {
        assert_eq!(
            split_recipients(" a@x.com, b@x.com;c@x.com\n d@x.com\r\n"),
            vec!["a@x.com", "b@x.com", "c@x.com", "d@x.com"]
        );
        assert!(split_recipients("  , ;  ").is_empty());
    }

    #[test]
    fn display_name_recipients_are_one_recipient_and_sendable() {
        let raw =
            "张三 <zhang@example.com>, \"Doe, John\" <john@example.com>; 李四 <li@example.com>";
        assert_eq!(
            split_recipients(raw),
            vec![
                "张三 <zhang@example.com>",
                "\"Doe, John\" <john@example.com>",
                "李四 <li@example.com>",
            ]
        );
        let mut page = page();
        page.to = "张三 <zhang@example.com>".to_owned();
        assert!(
            page.send_input().is_ok(),
            "a standard display-name recipient must be sendable"
        );
    }

    #[test]
    fn a_quoted_comma_inside_a_display_name_does_not_split() {
        assert_eq!(
            split_recipients("\"Doe, John\" <john@example.com>"),
            vec!["\"Doe, John\" <john@example.com>"]
        );
        assert_eq!(
            split_recipients("\"a, b, c\" <x@example.com>"),
            vec!["\"a, b, c\" <x@example.com>"]
        );
    }

    #[test]
    fn sending_requires_at_least_one_valid_recipient() {
        let mut page = page();
        page.to.clear();
        let error = page.send_input().expect_err("no recipients");
        assert!(error.contains("收件人"));
        page.to = "not-an-address".to_owned();
        assert!(page.send_input().is_err());
        page.to = "ok@example.com".to_owned();
        assert!(page.send_input().is_ok());
    }

    #[test]
    fn html_mode_sends_html_plus_a_stripped_plain_fallback() {
        let mut page = page();
        page.html_mode = true;
        page.body = text_editor::Content::with_text("<p>你好 &amp; 再见<br>第二行</p>");
        let message = page.outgoing();
        assert_eq!(
            message.body_html.as_deref(),
            Some("<p>你好 &amp; 再见<br>第二行</p>")
        );
        assert_eq!(message.body_text, "你好 & 再见\n第二行");
    }

    #[test]
    fn plain_mode_sends_no_html() {
        let mut page = page();
        page.body = text_editor::Content::with_text("<b>x</b>");
        let message = page.outgoing();
        assert!(message.body_html.is_none());
        assert_eq!(message.body_text, "<b>x</b>");
    }

    #[test]
    fn html_to_text_strips_tags_and_decodes_entities() {
        assert_eq!(
            html_to_text("<div>a &lt; b</div><p>c&nbsp;d</p>"),
            "a < b\nc d"
        );
        assert_eq!(html_to_text("plain"), "plain");
        assert_eq!(html_to_text("a<br/>b"), "a\nb");
    }

    #[test]
    fn base64_matches_the_rfc_4648_vectors() {
        let cases = [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ];
        for (raw, expected) in cases {
            assert_eq!(base64_encode(raw.as_bytes()), expected);
        }
        assert_eq!(base64_encode(&[0xff, 0x00, 0x10]), "/wAQ");
    }

    #[test]
    fn mime_guessing_prefers_the_known_extension() {
        assert_eq!(mime_for_path("report.PDF"), "application/pdf");
        assert_eq!(mime_for_path("photo.jpeg"), "image/jpeg");
        assert_eq!(mime_for_path("archive.tar"), "application/octet-stream");
        assert_eq!(mime_for_path("no-extension"), "application/octet-stream");
    }

    #[test]
    fn sizes_render_in_human_units() {
        assert_eq!(format_size(512), "512 B");
        assert_eq!(format_size(2048), "2.0 KB");
        assert_eq!(format_size(5 * 1024 * 1024), "5.0 MB");
    }

    #[test]
    fn autosave_only_saves_the_latest_generation() {
        let mut autosave = Autosave::default();
        let first = autosave.mark_dirty();
        assert_eq!(autosave.state, DraftState::Pending);
        let second = autosave.mark_dirty();
        assert!(!autosave.due(first), "a stale wake-up must be ignored");
        assert!(autosave.due(second));
        autosave.begin();
        assert!(!autosave.dirty);
        autosave.saved(Some("2026-11-12T00:00:00Z".to_owned()));
        assert!(matches!(autosave.state, DraftState::Saved { .. }));
    }

    #[test]
    fn an_edit_during_a_save_keeps_the_draft_pending() {
        let mut autosave = Autosave::default();
        let _ = autosave.mark_dirty();
        autosave.begin();
        let _ = autosave.mark_dirty();
        autosave.saved(Some("t".to_owned()));
        assert_eq!(autosave.state, DraftState::Pending);
    }

    #[test]
    fn a_draft_save_keeps_the_client_side_id_and_the_account() {
        let mut page = page();
        page.subject = "草稿".to_owned();
        let input = page.draft_input().expect("account selected");
        assert_eq!(input.account_id, "acc-1");
        assert_eq!(input.draft_id.as_deref(), Some(page.draft_id()));
        assert_eq!(input.message.subject, "草稿");
        page.account_id = None;
        assert!(page.draft_input().is_err());
    }

    #[test]
    fn saving_a_draft_response_adopts_the_server_id_without_losing_the_text() {
        let mut page = page();
        page.body = text_editor::Content::with_text("正文");
        let draft = Draft {
            id: "server-id".to_owned(),
            account_id: "acc-1".to_owned(),
            saved_at: "2026-11-12T01:00:00Z".to_owned(),
            message: page.outgoing(),
        };
        let _ = page.update(Message::DraftSaved(
            page.autosave.generation,
            Ok(SaveDraftResponse { draft }),
        ));
        assert_eq!(page.draft_id(), "server-id");
        assert!(matches!(page.draft_state(), DraftState::Saved { .. }));
    }

    #[test]
    fn send_success_records_sent_and_queues_the_shell_event() {
        let mut page = page();
        let before = page.draft_id().to_owned();
        let _ = page.update(Message::SendFinished(Ok(SendMessageResponse {
            status: SendStatus::Sent,
            outbox_id: Some("out-1".to_owned()),
            email_id: Some("mirror-1".to_owned()),
            error: None,
        })));
        assert_eq!(
            page.send_phase(),
            &SendPhase::Sent {
                email_id: Some("mirror-1".to_owned())
            }
        );
        assert_eq!(
            page.next_event(),
            Some(ComposerEvent::Sent {
                email_id: Some("mirror-1".to_owned())
            })
        );
        assert_eq!(page.draft_state(), &DraftState::Clean);
        // A sent draft key is dead (§8.2); the page is a fresh message again.
        assert_ne!(page.draft_id(), before);
        assert_eq!(page.mode(), ComposeMode::New);
    }

    #[test]
    fn a_queued_send_shows_the_outbox_row_id() {
        let mut page = page();
        let _ = page.update(Message::SendFinished(Ok(SendMessageResponse {
            status: SendStatus::Queued,
            outbox_id: Some("out-1".to_owned()),
            email_id: None,
            error: None,
        })));
        assert_eq!(
            page.send_phase(),
            &SendPhase::Queued {
                outbox_id: "out-1".to_owned()
            }
        );
    }

    #[test]
    fn a_send_failure_stays_editable_and_surfaces_the_reason() {
        let mut page = page();
        let _ = page.update(Message::SendFinished(Err("上游不可用".to_owned())));
        assert_eq!(
            page.send_phase(),
            &SendPhase::Failed("上游不可用".to_owned())
        );
        assert_eq!(page.notice().map(Notice::severity), Some(Severity::Danger));
    }

    #[test]
    fn a_send_event_merges_by_outbox_id_and_ends_a_queued_phase() {
        let mut page = page();
        page.send_phase = SendPhase::Queued {
            outbox_id: "out-1".to_owned(),
        };
        page.outbox = vec![outbox("out-1", OutboxStatus::Queued)];
        page.apply_send_event(&SendEventData {
            outbox_id: "out-1".to_owned(),
            account_id: "acc-1".to_owned(),
            status: OutboxStatus::Sent,
            email_id: Some("mirror-1".to_owned()),
            error: None,
        });
        assert_eq!(page.outbox()[0].status, OutboxStatus::Sent);
        assert_eq!(
            page.send_phase(),
            &SendPhase::Sent {
                email_id: Some("mirror-1".to_owned())
            }
        );
    }

    #[test]
    fn a_failed_attempt_does_not_end_the_queued_phase() {
        let mut page = page();
        page.send_phase = SendPhase::Queued {
            outbox_id: "out-1".to_owned(),
        };
        page.outbox = vec![outbox("out-1", OutboxStatus::Sending)];
        page.apply_send_event(&SendEventData {
            outbox_id: "out-1".to_owned(),
            account_id: "acc-1".to_owned(),
            status: OutboxStatus::Failed,
            email_id: None,
            error: Some("稍后重试".to_owned()),
        });
        assert_eq!(page.outbox()[0].status, OutboxStatus::Failed);
        assert_eq!(page.outbox()[0].last_error.as_deref(), Some("稍后重试"));
        assert!(matches!(page.send_phase(), SendPhase::Queued { .. }));
    }

    #[test]
    fn resuming_a_draft_restores_every_field() {
        let draft = Draft {
            id: "draft-1".to_owned(),
            account_id: "acc-1".to_owned(),
            saved_at: "2026-11-12T01:00:00Z".to_owned(),
            message: OutgoingMessage {
                mode: ComposeMode::Forward,
                to: vec!["a@example.com".to_owned()],
                cc: vec!["c@example.com".to_owned()],
                bcc: Vec::new(),
                subject: "Fwd: 报告".to_owned(),
                body_text: "正文".to_owned(),
                body_html: Some("<p>正文</p>".to_owned()),
                attachments: Vec::new(),
                include_signature: false,
                reply_to_email_id: Some("mail-1".to_owned()),
                security: None,
            },
        };
        let page = ComposerPage::from_draft(None, draft);
        assert_eq!(page.draft_id(), "draft-1");
        assert_eq!(page.mode(), ComposeMode::Forward);
        assert_eq!(page.subject(), "Fwd: 报告");
        assert_eq!(page.body_text(), "正文");
        assert!(page.html_mode());
        assert!(!page.include_signature());
        assert!(matches!(page.draft_state(), DraftState::Saved { .. }));
    }

    #[test]
    fn the_signature_is_previewed_only_when_the_account_has_one() {
        let mut page = ComposerPage::new(None);
        assert!(page.signature().is_none());
        page.accounts = vec![account("acc-1", Some("张三\n研发部"))];
        page.account_id = Some("acc-1".to_owned());
        assert_eq!(page.signature(), Some("张三\n研发部"));
        page.accounts = vec![account("acc-1", Some("   "))];
        assert!(page.signature().is_none());
    }

    fn online_page() -> ComposerPage {
        let client =
            ApiClient::new(NetConfig::new("http://127.0.0.1:8787", None).expect("valid config"))
                .expect("client builds");
        let mut page = ComposerPage::new(Some(client));
        page.account_id = Some("acc-1".to_owned());
        page.to = "a@example.com".to_owned();
        page
    }

    #[test]
    fn attachment_and_format_edits_schedule_an_autosave() {
        let mut page = online_page();
        page.queue_only = false;
        let _ = page.update(Message::Attached(Ok(AttachmentPayload {
            filename: "a.txt".to_owned(),
            mime_type: "text/plain".to_owned(),
            size: 3,
            data_base64: "YWJj".to_owned(),
        })));
        assert_eq!(page.attachments().len(), 1);
        assert_eq!(page.draft_state(), &DraftState::Pending);
        let _ = page.update(Message::AttachmentRemoved(0));
        assert!(page.attachments().is_empty());
        let _ = page.update(Message::FormatToggled);
        assert!(page.html_mode());
        let _ = page.update(Message::SignatureToggled(false));
        assert!(!page.include_signature());
    }

    #[test]
    fn an_offline_page_reports_that_the_draft_cannot_be_saved() {
        let mut page = page();
        let _ = page.update(Message::SubjectChanged("离线草稿".to_owned()));
        assert_eq!(
            page.draft_state(),
            &DraftState::Failed("本地服务未连接".to_owned())
        );
        assert!(page.notice().is_none(), "the banner is not an error toast");
    }

    #[test]
    fn an_empty_page_has_nothing_to_autosave() {
        let mut page = ComposerPage::new(None);
        page.account_id = Some("acc-1".to_owned());
        let generation = page.autosave.mark_dirty();
        let _ = page.begin_save(generation);
        assert_eq!(page.draft_state(), &DraftState::Clean);
    }

    fn account(id: &str, signature: Option<&str>) -> AccountView {
        AccountView {
            id: id.to_owned(),
            provider: mc_shared::domain::MailProvider::Imap,
            label: "工作邮箱".to_owned(),
            email: "work@example.com".to_owned(),
            enabled: true,
            has_secret: true,
            last_sync_at: None,
            created_at: "2026-01-01T00:00:00Z".to_owned(),
            send: None,
            has_smtp_password: Some(true),
            signature: signature.map(str::to_owned),
            signature_html: None,
            display_name: None,
            sync_state: None,
            retry_at: None,
        }
    }

    fn outbox(id: &str, status: OutboxStatus) -> OutboxItem {
        OutboxItem {
            id: id.to_owned(),
            account_id: "acc-1".to_owned(),
            message: OutgoingMessage::default(),
            status,
            attempts: 1,
            next_attempt_at: None,
            last_error: None,
            created_at: "2026-11-12T01:00:00Z".to_owned(),
            updated_at: "2026-11-12T01:00:00Z".to_owned(),
            sent_at: None,
        }
    }
}
