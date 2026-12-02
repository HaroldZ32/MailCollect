//! Core domain entities: accounts, folders, messages, threads and tasks.
//!
//! Ported 1:1 from `packages/shared/src/domain.ts` (FROZEN CONTRACT). Rust
//! fields are snake_case; `#[serde(rename_all = "camelCase")]` keeps the wire
//! spelling camelCase. Enums serialize exactly the frozen literals, and no
//! business logic lives here.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::rules::RuleNode;

/// Account signature length cap (characters). Shared by UI and server
/// validation so the bound is declared once.
pub const ACCOUNT_SIGNATURE_MAX_LENGTH: usize = 2000;

/// Account `From` display-name length cap (characters).
pub const ACCOUNT_DISPLAY_NAME_MAX_LENGTH: usize = 200;

/// Sentinel id of the computed "uncategorized" bucket; never persisted.
pub const UNCATEGORIZED_ID: &str = "__uncategorized__";

/// Display name of the computed "uncategorized" bucket (「未分类」).
pub const UNCATEGORIZED_NAME: &str = "未分类";

/// Wire protocol used to talk to a mailbox. v1.1 adds on-prem Exchange (EWS).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MailProvider {
    /// IMAP receive + SMTP send.
    Imap,
    /// POP3 receive (read-only, inbox only) + SMTP send.
    Pop3,
    /// Microsoft Graph (device code, delta).
    Graph,
    /// On-prem Exchange 2016+ over EWS (Basic / NTLMv2).
    Ews,
}

/// Wire protocol used to talk to an LLM provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LlmProtocol {
    /// OpenAI `/v1/chat/completions` compatible gateways.
    OpenaiCompatible,
    /// Anthropic Messages API.
    AnthropicMessages,
}

/// Outbound authentication mode for SMTP / EWS.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MailAuthMode {
    /// Plain password over TLS.
    Password,
    /// NTLMv2 handshake (on-prem Exchange).
    Ntlm,
    /// OAuth2 bearer token (Graph).
    Oauth2,
    /// Microsoft device-code flow.
    DeviceCode,
}

/// The single local user profile (name variants, owned addresses, IANA zone).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserProfile {
    /// Stable id.
    pub id: String,
    /// Primary display name, e.g. "张三".
    pub display_name: String,
    /// Name variants that may appear in email bodies: "张三", "张 三", "San Zhang".
    pub aliases: Vec<String>,
    /// Every mailbox address that belongs to this person.
    pub emails: Vec<String>,
    /// IANA zone, e.g. "Asia/Shanghai". Time resolution is anchored here.
    pub timezone: String,
    /// ISO 8601 creation stamp.
    pub created_at: String,
    /// ISO 8601 update stamp.
    pub updated_at: String,
}

/// A configured mailbox account. Secrets live only in the encrypted store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Account {
    /// Stable id.
    pub id: String,
    /// Receive protocol.
    pub provider: MailProvider,
    /// User-facing label.
    pub label: String,
    /// Mailbox address.
    pub email: String,
    /// Non-secret connection settings (host/port/tls/user/mailbox/signature…).
    pub config: BTreeMap<String, String>,
    /// Whether background sync is enabled.
    pub enabled: bool,
    /// ISO 8601 creation stamp.
    pub created_at: String,
    /// Parsed outbound settings (SMTP / EWS); absent on legacy rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub send: Option<AccountSendConfig>,
}

/// Non-secret outbound settings; passwords/tokens stay in the secret store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountSendConfig {
    /// SMTP host, or `None` for receive-only accounts.
    pub smtp_host: Option<String>,
    /// SMTP port.
    pub smtp_port: Option<u16>,
    /// Implicit TLS (usually port 465); otherwise STARTTLS.
    pub smtp_secure: bool,
    /// SMTP auth user.
    pub smtp_user: Option<String>,
    /// EWS endpoint URL for on-prem Exchange.
    pub ews_url: Option<String>,
    /// Authentication mode used for SMTP / EWS.
    pub auth_mode: MailAuthMode,
    /// Plain-text signature appended on send (`None` = no signature).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    /// `From` display name (`None` = address only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
}

/// A configured LLM provider. The API key itself is never part of this type.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LlmConfig {
    /// Stable id.
    pub id: String,
    /// User-facing label.
    pub label: String,
    /// Wire protocol.
    pub protocol: LlmProtocol,
    /// Gateway base URL, e.g. `https://api.deepseek.com/v1`.
    pub base_url: String,
    /// Model name.
    pub model: String,
    /// Reference into the encrypted secret store; never the key itself.
    pub api_key_ref: Option<String>,
    /// Sampling temperature.
    pub temperature: f64,
    /// Response token cap.
    pub max_tokens: u32,
    /// Per-request timeout in milliseconds.
    pub timeout_ms: u64,
    /// Whether this is the default provider.
    pub is_default: bool,
}

/// A message as stored locally, already normalised.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RawEmail {
    /// Stable local id.
    pub id: String,
    /// Owning account id.
    pub account_id: String,
    /// Server-side identity: IMAP uid / POP3 UIDL / Graph message id.
    pub uid: String,
    /// RFC 5322 `Message-ID`.
    pub message_id: String,
    /// Local thread id, if threading has run.
    pub thread_id: Option<String>,
    /// Sender display name, if present.
    pub from_name: Option<String>,
    /// Sender address.
    pub from_email: String,
    /// `To` addresses.
    pub to: Vec<String>,
    /// `Cc` addresses.
    pub cc: Vec<String>,
    /// Subject, normalised.
    pub subject: String,
    /// ISO 8601 with offset, taken from the `Date` header.
    pub sent_at: String,
    /// Plain text with quoted history and signature REMOVED.
    pub body_text: String,
    /// Whether the message carried attachments.
    pub has_attachments: bool,
    /// Only the headers the pipeline is allowed to reason about.
    pub headers: BTreeMap<String, String>,
    /// ISO 8601 local insertion stamp.
    pub created_at: String,
}

/// Opaque incremental-sync position, provider specific.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncCursor {
    /// Owning account id.
    pub account_id: String,
    /// `uidvalidity:lastUid` | POP3 UIDL set hash | Graph deltaLink | EWS sync state.
    pub value: String,
    /// ISO 8601 update stamp.
    pub updated_at: String,
}

/// How a message was addressed: one person, a broadcast list, or unclear.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BroadcastKind {
    /// Addressed to the user personally.
    Personal,
    /// Sent to a list / many recipients.
    Broadcast,
    /// Heuristics disagree.
    Uncertain,
}

/// The deterministic broadcast classifier's verdict.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BroadcastVerdict {
    /// One of personal / broadcast / uncertain.
    pub kind: BroadcastKind,
    /// Machine-readable reasons, e.g. "header:list-id", "to-count:>=10".
    pub signals: Vec<String>,
}

/// Who is supposed to act. Only `me` becomes a TODO automatically.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskOwner {
    /// Explicitly asked of the user.
    Me,
    /// Asked of somebody else.
    Other,
    /// No owner named.
    Unassigned,
    /// Addressed to everyone (broadcast reminder card).
    Everyone,
}

/// action = plain to-do; deadline = hard due date; window = a time range.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskKind {
    /// No time bound.
    Action,
    /// Hard due date.
    Deadline,
    /// A start/end window.
    Window,
}

/// Lifecycle of a candidate task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskStatus {
    /// Extracted, awaiting review.
    Candidate,
    /// Accepted by the user.
    Confirmed,
    /// Rejected by the user.
    Dismissed,
    /// Completed.
    Done,
}

/// Deterministically resolved time of a task.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskTime {
    /// The literal phrase the model found, e.g. "周五下班前".
    pub phrase: Option<String>,
    /// Resolved from the phrase + email Date + IANA zone.
    pub due_at: Option<String>,
    /// Window start (ISO 8601), when `kind = window`.
    pub window_start: Option<String>,
    /// Window end (ISO 8601), when `kind = window`.
    pub window_end: Option<String>,
    /// IANA zone the phrase was resolved in.
    pub timezone: String,
    /// Resolver confidence, 0..=1.
    pub confidence: f64,
}

/// One extracted TODO item.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Task {
    /// Stable id.
    pub id: String,
    /// Owning user profile id.
    pub user_id: String,
    /// One-line imperative title.
    pub title: String,
    /// Optional detail (cleared when `null`).
    pub detail: Option<String>,
    /// Who is supposed to act.
    pub owner: TaskOwner,
    /// Name of the owner when `owner = other`.
    pub owner_name: Option<String>,
    /// Time shape.
    pub kind: TaskKind,
    /// Lifecycle status.
    pub status: TaskStatus,
    /// Where the task came from — drives the "this is a broadcast" reminder.
    pub origin: BroadcastKind,
    /// Extraction confidence, 0..=1.
    pub confidence: f64,
    /// Verbatim sentence from the email that justifies this task.
    pub evidence_quote: String,
    /// Local id of the email the task was extracted from.
    pub source_email_id: String,
    /// Thread of the source email, when known.
    pub thread_id: Option<String>,
    /// Resolved time, or `None` for undated tasks.
    pub time: Option<TaskTime>,
    /// ISO 8601 creation stamp.
    pub created_at: String,
    /// ISO 8601 update stamp.
    pub updated_at: String,
}

/// Append-only change record — the reserved cloud-sync seam.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChangeOp {
    /// Entity created.
    Insert,
    /// Entity updated.
    Update,
    /// Entity removed (payload is a tombstone).
    Delete,
}

/// One row of the append-only change log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangeLogRow {
    /// Monotonic sequence number.
    pub seq: i64,
    /// Entity table name.
    pub entity: String,
    /// Entity id.
    pub entity_id: String,
    /// Entity revision.
    pub rev: String,
    /// Device that produced the change.
    pub device_id: String,
    /// Insert / update / delete.
    pub op: ChangeOp,
    /// JSON of the changed entity (or a tombstone for delete).
    pub payload: String,
    /// ISO 8601 stamp.
    pub ts: String,
}

/// Phase of a running sync, reported over SSE.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SyncPhase {
    /// Connecting / authenticating.
    Connect,
    /// Fetching messages.
    Fetch,
    /// Writing to the local store.
    Store,
    /// Running rule classification / extraction.
    Extract,
    /// Finished successfully.
    Done,
    /// Finished with an error.
    Error,
}

/// Progress of one account sync, streamed as the `sync` SSE event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncProgress {
    /// Owning account id.
    pub account_id: String,
    /// Current phase.
    pub phase: SyncPhase,
    /// Messages fetched so far.
    pub fetched: u32,
    /// Messages stored so far.
    pub stored: u32,
    /// Optional human-readable note; never contains credentials.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// A category. Mail eligibility is decided entirely by rules → categories:
/// `enterTodo && !broadcast` enters extraction, `broadcast` only raises the
/// reminder card.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Category {
    /// Stable id.
    pub id: String,
    /// Unique name (「未分类」 is computed and cannot be created).
    pub name: String,
    /// Route matching mail into LLM extraction.
    pub enter_todo: bool,
    /// Route matching mail to the broadcast reminder card only.
    pub broadcast: bool,
}

/// One rule: name + target category + condition tree + enable flag + order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Rule {
    /// Stable id.
    pub id: String,
    /// Unique name.
    pub name: String,
    /// Target category id.
    pub category_id: String,
    /// Condition tree: the bare v1.1 node union on the wire (R15). The
    /// versioned envelope is storage-only; the server converts at the seam.
    pub tree: RuleNode,
    /// Whether the rule participates in classification.
    pub enabled: bool,
    /// Display / evaluation order; it never suppresses a match.
    pub order: i32,
}

/// Email↔category many-to-many tag produced by a rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Tag {
    /// Stable id.
    pub id: String,
    /// Local email id.
    pub email_id: String,
    /// Category id.
    pub category_id: String,
    /// Rule that produced the tag; first match wins when several hit one category.
    pub rule_id: Option<String>,
    /// ISO 8601 creation stamp.
    pub created_at: String,
}

/// Provider folder role. POP3 only ever reports `inbox`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FolderRole {
    /// Incoming mail.
    Inbox,
    /// Sent mail.
    Sent,
    /// Drafts.
    Drafts,
    /// Deleted mail.
    Trash,
    /// Archived mail.
    Archive,
    /// Spam / junk.
    Junk,
    /// Anything else.
    Other,
}

/// A folder as reported by the provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Folder {
    /// Owning account id.
    pub account_id: String,
    /// Provider-native folder path / id (display path).
    pub path: String,
    /// Role used by the UI to pin Inbox / Sent / Drafts / Trash.
    pub role: FolderRole,
    /// Server-reported unread count.
    pub unread: u32,
}

/// Attachment metadata (no bytes).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachmentMeta {
    /// Stable id.
    pub id: String,
    /// File name.
    pub filename: String,
    /// MIME type.
    pub mime_type: String,
    /// Size in bytes.
    pub size: u64,
}

/// Message body; `html` is already sanitized by the server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessageBody {
    /// Plain text body (quoted history / signature stripped).
    pub text: String,
    /// Sanitized HTML body, if the message had one.
    pub html: Option<String>,
}

/// Compose mode: decides the Re:/Fwd: prefix and the quoted original.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ComposeMode {
    /// Brand new message (the default when the field is absent).
    #[default]
    New,
    /// Reply to an existing message.
    Reply,
    /// Forward an existing message.
    Forward,
}

/// Attachment bytes chosen by the user (base64 so drafts and the outbox are
/// JSON round-trippable).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachmentPayload {
    /// File name.
    pub filename: String,
    /// MIME type.
    pub mime_type: String,
    /// Size in bytes.
    pub size: u64,
    /// Base64-encoded content.
    pub data_base64: String,
}

/// The message a draft or outbox row carries before it is sent.
///
/// §8.1 makes every field optional on the wire (`mode` defaults to `new`, the
/// recipient lists to `[]`, `subject`/`bodyText` to `""`, `includeSignature` to
/// `true`), so a minimal payload deserializes instead of failing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct OutgoingMessage {
    /// New / reply / forward.
    pub mode: ComposeMode,
    /// `To` recipients.
    pub to: Vec<String>,
    /// `Cc` recipients.
    pub cc: Vec<String>,
    /// `Bcc` recipients.
    pub bcc: Vec<String>,
    /// Subject (without the Re:/Fwd: prefix).
    pub subject: String,
    /// Plain text body.
    pub body_text: String,
    /// Optional HTML body.
    pub body_html: Option<String>,
    /// Attachment payloads.
    pub attachments: Vec<AttachmentPayload>,
    /// Whether the account signature is appended on send (default true).
    pub include_signature: bool,
    /// Local email id being replied to / forwarded; the server derives
    /// In-Reply-To / References and the quoted text from it.
    pub reply_to_email_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub security: Option<crate::security::OutgoingSecurity>,
}

impl Default for OutgoingMessage {
    fn default() -> Self {
        Self {
            mode: ComposeMode::New,
            to: Vec::new(),
            cc: Vec::new(),
            bcc: Vec::new(),
            subject: String::new(),
            body_text: String::new(),
            body_html: None,
            attachments: Vec::new(),
            include_signature: true,
            reply_to_email_id: None,
            security: None,
        }
    }
}

/// A locally stored draft (autosaved while typing, cleared after send).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Draft {
    /// Draft id (client-generated stable key; see `SaveDraftInput::draft_id`).
    pub id: String,
    /// Owning account id.
    pub account_id: String,
    /// ISO 8601 last autosave stamp.
    pub saved_at: String,
    /// The message content, flattened into the same JSON object.
    #[serde(flatten)]
    pub message: OutgoingMessage,
}

/// Offline outbox state machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OutboxStatus {
    /// Waiting for the first attempt.
    Queued,
    /// Currently being delivered.
    Sending,
    /// Last attempt failed; retried with backoff.
    Failed,
    /// Accepted by the transport.
    Sent,
}

/// One offline outbox row (survives restarts without the draft row).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OutboxItem {
    /// Stable id.
    pub id: String,
    /// Owning account id.
    pub account_id: String,
    /// Full message snapshot taken at enqueue time.
    pub message: OutgoingMessage,
    /// Current state.
    pub status: OutboxStatus,
    /// Delivery attempts so far.
    pub attempts: u32,
    /// ISO 8601 earliest next attempt, or `None` while sending.
    pub next_attempt_at: Option<String>,
    /// Last failure reason; never contains credentials.
    pub last_error: Option<String>,
    /// ISO 8601 creation stamp.
    pub created_at: String,
    /// ISO 8601 update stamp.
    pub updated_at: String,
    /// ISO 8601 delivery stamp once sent.
    pub sent_at: Option<String>,
}

/// Persisted state of the first-run onboarding wizard.
/// Skipping one step is not persisted separately.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InitState {
    /// Whether the wizard was completed.
    pub completed: bool,
    /// Whether the user explicitly skipped it.
    pub skipped: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn wire(value: &impl Serialize) -> Value {
        serde_json::to_value(value).expect("serializes to JSON")
    }

    #[test]
    fn enums_use_the_frozen_wire_spellings() {
        assert_eq!(wire(&MailProvider::Ews), json!("ews"));
        assert_eq!(
            wire(&LlmProtocol::OpenaiCompatible),
            json!("openai-compatible")
        );
        assert_eq!(
            wire(&LlmProtocol::AnthropicMessages),
            json!("anthropic-messages")
        );
        assert_eq!(wire(&MailAuthMode::DeviceCode), json!("device-code"));
        assert_eq!(wire(&BroadcastKind::Broadcast), json!("broadcast"));
        assert_eq!(wire(&TaskOwner::Unassigned), json!("unassigned"));
        assert_eq!(wire(&TaskKind::Window), json!("window"));
        assert_eq!(wire(&TaskStatus::Dismissed), json!("dismissed"));
        assert_eq!(wire(&ChangeOp::Delete), json!("delete"));
        assert_eq!(wire(&SyncPhase::Store), json!("store"));
        assert_eq!(wire(&FolderRole::Junk), json!("junk"));
        assert_eq!(wire(&ComposeMode::Forward), json!("forward"));
        assert_eq!(wire(&OutboxStatus::Sending), json!("sending"));
    }

    #[test]
    fn outgoing_message_fields_are_flattened_into_a_draft() {
        let draft = Draft {
            id: "d1".into(),
            account_id: "a1".into(),
            saved_at: "2026-11-12T00:00:00Z".into(),
            message: OutgoingMessage {
                mode: ComposeMode::Reply,
                to: vec!["bob@example.com".into()],
                cc: Vec::new(),
                bcc: Vec::new(),
                subject: "Re: hi".into(),
                body_text: "hello".into(),
                body_html: None,
                attachments: Vec::new(),
                include_signature: true,
                reply_to_email_id: Some("m1".into()),
                security: None,
            },
        };
        let value = wire(&draft);
        for key in [
            "id",
            "accountId",
            "savedAt",
            "mode",
            "to",
            "cc",
            "bcc",
            "subject",
            "bodyText",
            "bodyHtml",
            "attachments",
            "includeSignature",
            "replyToEmailId",
        ] {
            assert!(value.get(key).is_some(), "draft must expose `{key}`");
        }
        assert_eq!(value["mode"], json!("reply"));
        assert_eq!(value["includeSignature"], json!(true));
        assert_eq!(value["bodyHtml"], Value::Null);
    }

    #[test]
    fn raw_email_round_trips_with_a_header_map() {
        let mut headers = BTreeMap::new();
        headers.insert("list-id".to_string(), "news.example.com".to_string());
        let email = RawEmail {
            id: "e1".into(),
            account_id: "a1".into(),
            uid: "42".into(),
            message_id: "<m1@example.com>".into(),
            thread_id: None,
            from_name: Some("张三".into()),
            from_email: "zhang@example.com".into(),
            to: vec!["me@example.com".into()],
            cc: Vec::new(),
            subject: "周会".into(),
            sent_at: "2026-11-12T09:00:00+08:00".into(),
            body_text: "请".into(),
            has_attachments: false,
            headers,
            created_at: "2026-11-12T09:00:01+08:00".into(),
        };
        let parsed: RawEmail = serde_json::from_value(wire(&email)).expect("raw email round-trips");
        assert_eq!(parsed, email);
    }

    #[test]
    fn outgoing_message_fills_the_documented_defaults() {
        let parsed: OutgoingMessage =
            serde_json::from_value(json!({ "bodyText": "hi" })).expect("minimal message parses");
        assert_eq!(parsed.mode, ComposeMode::New);
        assert!(parsed.to.is_empty() && parsed.cc.is_empty() && parsed.bcc.is_empty());
        assert_eq!(parsed.subject, "");
        assert_eq!(parsed.body_text, "hi");
        assert_eq!(parsed.body_html, None);
        assert!(parsed.attachments.is_empty());
        assert!(parsed.include_signature);
        assert_eq!(parsed.reply_to_email_id, None);

        // The same defaults apply through the flattened Draft representation.
        let draft: Draft = serde_json::from_value(json!({
            "id": "d1",
            "accountId": "a1",
            "savedAt": "2026-11-12T00:00:00Z",
            "subject": "hi"
        }))
        .expect("minimal draft parses");
        assert_eq!(draft.message.mode, ComposeMode::New);
        assert!(draft.message.include_signature);
        assert_eq!(draft.message.to, Vec::<String>::new());
    }

    #[test]
    fn account_send_is_optional_and_skipped_when_absent() {
        let account = Account {
            id: "a1".into(),
            provider: MailProvider::Imap,
            label: "公司邮箱".into(),
            email: "me@example.com".into(),
            config: BTreeMap::new(),
            enabled: true,
            created_at: "2026-11-12T00:00:00Z".into(),
            send: None,
        };
        let value = wire(&account);
        assert!(value.get("send").is_none(), "absent send must be omitted");
        let parsed: Account = serde_json::from_value(value).expect("account round-trips");
        assert_eq!(parsed, account);
    }
}
