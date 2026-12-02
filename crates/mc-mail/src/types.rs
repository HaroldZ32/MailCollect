//! Protocol-neutral mail types: addresses, envelopes and flags.
//!
//! This module is the frozen capability contract every adapter in this crate
//! implements or consumes (v1.1 `MailSource`, AC-M1-04/05/06/07). It carries
//! the protocol-layer shapes only: persistence identity (`id`, `account_id`,
//! `created_at`) belongs to `mc-store`, and the JSON wire spellings of the
//! enums are mirrored by `mc-shared` (same strings, see [`MailProvider::as_str`]
//! and friends) so `mc-server` can map without guessing.
//!
//! The trait is object-safe on purpose: the send dispatcher and the workers
//! hold `Arc<dyn MailSource>` and pick a route by [`MailSource::provider`].
//! Every method returns [`MailFuture`] (a boxed, `Send` future) so an
//! implementation never needs an `async-trait` dependency.

use jiff::Timestamp;
use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use futures::future::BoxFuture;

use crate::errors::MailError;

/// Boxed future returned by every [`MailSource`] method.
///
/// Adapters write `Box::pin(async move { … })`; the alias keeps the signatures
/// readable and lets the trait stay object-safe without `async-trait`.
pub type MailFuture<'a, T> = BoxFuture<'a, Result<T, MailError>>;

/// Wire protocol used to talk to a mailbox.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum MailProvider {
    Imap,
    Pop3,
    Graph,
    Ews,
}

impl MailProvider {
    /// Every supported protocol, in the order the onboarding wizard lists them.
    pub const ALL: [Self; 4] = [Self::Imap, Self::Pop3, Self::Graph, Self::Ews];

    /// Stable wire spelling (`imap`/`pop3`/`graph`/`ews`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Imap => "imap",
            Self::Pop3 => "pop3",
            Self::Graph => "graph",
            Self::Ews => "ews",
        }
    }

    /// Parse a persisted/HTTP protocol name; unknown spellings return `None`
    /// instead of silently defaulting (the caller reports `not_configured`).
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "imap" => Some(Self::Imap),
            "pop3" => Some(Self::Pop3),
            "graph" => Some(Self::Graph),
            "ews" => Some(Self::Ews),
            _ => None,
        }
    }

    /// Whether the protocol exposes server-side folders (POP3 does not).
    #[must_use]
    pub const fn has_folders(self) -> bool {
        !matches!(self, Self::Pop3)
    }

    /// Whether the protocol can synchronise incrementally by folder cursor.
    #[must_use]
    pub const fn has_folder_cursors(self) -> bool {
        matches!(self, Self::Imap | Self::Graph)
    }
}

impl fmt::Display for MailProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Authentication mode of an account's outbound configuration.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum MailAuthMode {
    #[default]
    Password,
    Ntlm,
    Oauth2,
    DeviceCode,
}

impl MailAuthMode {
    /// Every accepted spelling.
    pub const ALL: [Self; 4] = [Self::Password, Self::Ntlm, Self::Oauth2, Self::DeviceCode];

    /// Stable wire spelling; `DeviceCode` is the only kebab-case one.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Password => "password",
            Self::Ntlm => "ntlm",
            Self::Oauth2 => "oauth2",
            Self::DeviceCode => "device-code",
        }
    }

    /// Parse a persisted configuration value; unknown spellings return `None`.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "password" => Some(Self::Password),
            "ntlm" => Some(Self::Ntlm),
            "oauth2" => Some(Self::Oauth2),
            "device-code" => Some(Self::DeviceCode),
            _ => None,
        }
    }
}

impl fmt::Display for MailAuthMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Canonical folder role. Every adapter folds its native special-use or
/// well-known marker into one of these; anything unrecognised is `Other`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum FolderRole {
    Inbox,
    Sent,
    Drafts,
    Trash,
    Archive,
    Junk,
    #[default]
    Other,
}

impl FolderRole {
    /// Every role, `Inbox` first.
    pub const ALL: [Self; 7] = [
        Self::Inbox,
        Self::Sent,
        Self::Drafts,
        Self::Trash,
        Self::Archive,
        Self::Junk,
        Self::Other,
    ];

    /// Stable wire spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Inbox => "inbox",
            Self::Sent => "sent",
            Self::Drafts => "drafts",
            Self::Trash => "trash",
            Self::Archive => "archive",
            Self::Junk => "junk",
            Self::Other => "other",
        }
    }

    /// Parse a persisted role; unknown spellings return `None`.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "inbox" => Some(Self::Inbox),
            "sent" => Some(Self::Sent),
            "drafts" => Some(Self::Drafts),
            "trash" => Some(Self::Trash),
            "archive" => Some(Self::Archive),
            "junk" => Some(Self::Junk),
            "other" => Some(Self::Other),
            _ => None,
        }
    }

    /// Fold an RFC 6154 IMAP special-use flag (`\Sent`, `\Junk`, …) into a role.
    ///
    /// Unrecognised flags (`\All`, `\Flagged`, …) fall back to `Other`; only the
    /// `INBOX` *path* is special-cased by the adapter, never a translated display
    /// name.
    #[must_use]
    pub fn from_imap_special_use(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "\\inbox" => Self::Inbox,
            "\\sent" => Self::Sent,
            "\\drafts" => Self::Drafts,
            "\\trash" => Self::Trash,
            "\\junk" | "\\spam" => Self::Junk,
            "\\archive" => Self::Archive,
            _ => Self::Other,
        }
    }

    /// Fold a Microsoft Graph `wellKnownName` into a role.
    #[must_use]
    pub fn from_graph_well_known(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "inbox" => Self::Inbox,
            "sentitems" => Self::Sent,
            "drafts" => Self::Drafts,
            "deleteditems" => Self::Trash,
            "archive" => Self::Archive,
            "junkemail" => Self::Junk,
            _ => Self::Other,
        }
    }
}

impl fmt::Display for FolderRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A message's server-side location.
///
/// An IMAP UID is mailbox-scoped: the same UID in two folders is two different
/// messages, so every mutating call must carry `folder_id`. POP3/Graph/EWS may
/// leave it `None`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MessageRef {
    /// Server-side identity: IMAP UID, Graph message id, EWS item id.
    pub id: String,
    /// Server folder id/path; required for IMAP mutations.
    pub folder_id: Option<String>,
}

impl MessageRef {
    /// A reference with no folder scope (Graph/EWS/POP3).
    #[must_use]
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            folder_id: None,
        }
    }

    /// A folder-scoped reference (IMAP).
    #[must_use]
    pub fn in_folder(id: impl Into<String>, folder_id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            folder_id: Some(folder_id.into()),
        }
    }
}

/// A folder as the adapter reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FolderInfo {
    /// Provider-native id: IMAP path, Graph folder id, EWS folder id.
    pub id: String,
    /// Display name, untranslated.
    pub name: String,
    /// Canonical role; unrecognised folders are [`FolderRole::Other`].
    pub role: FolderRole,
    /// Server-reported unread count; `0` when the protocol does not report one.
    pub unread_count: u32,
}

/// Provider folder and its native parent and delimiter, when known.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FolderEntry {
    pub info: FolderInfo,
    pub parent_path: Option<String>,
    pub delimiter: Option<String>,
}

/// Folder writes the adapter must confirm on the remote server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FolderMutation {
    Create(String),
    Rename { from: String, to: String },
    DeleteEmpty(String),
}

/// Native result of a folder operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FolderMutationResult {
    Applied,
    Rejected,
    NotEmpty,
}

/// Attachment metadata without bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttachmentMeta {
    pub id: String,
    pub filename: String,
    pub mime_type: String,
    pub size: u64,
}

/// Attachment metadata plus the inline/related marker.
///
/// Inline resources (images referenced by the HTML body) do not belong in the
/// attachment list the composer renders.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttachmentInfo {
    pub id: String,
    pub filename: String,
    pub mime_type: String,
    pub size: u64,
    pub inline: bool,
}

impl AttachmentInfo {
    /// The metadata half, without the inline marker.
    #[must_use]
    pub fn meta(&self) -> AttachmentMeta {
        AttachmentMeta {
            id: self.id.clone(),
            filename: self.filename.clone(),
            mime_type: self.mime_type.clone(),
            size: self.size,
        }
    }
}

/// Raw attachment bytes; never decoded, never parsed.
#[derive(Clone, PartialEq, Eq)]
pub struct AttachmentData {
    pub info: AttachmentInfo,
    pub content: Vec<u8>,
}

impl fmt::Debug for AttachmentData {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AttachmentData")
            .field("info", &self.info)
            .field("content", &format_args!("<{} bytes>", self.content.len()))
            .finish()
    }
}

/// A message's full content: plain text, raw HTML and attachment metadata.
///
/// `html` is unsanitised: the server sanitises once, at the API boundary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MessageBody {
    /// Server-side identity (IMAP UID / Graph message id).
    pub id: String,
    /// Owning folder; `None` for POP3.
    pub folder_id: Option<String>,
    pub subject: String,
    pub from_name: Option<String>,
    pub from_email: String,
    pub to: Vec<String>,
    pub cc: Vec<String>,
    /// The sender-declared `Date` header. When the header is missing the
    /// adapter falls back to the server timestamp — that is a fallback, not
    /// the semantics.
    pub sent_at: Timestamp,
    /// The server-recorded arrival time (IMAP `INTERNALDATE`, Graph
    /// `receivedDateTime`, EWS `DateTimeReceived`). POP3 never has one.
    pub received_at: Option<Timestamp>,
    pub is_read: bool,
    pub attachments: Vec<AttachmentInfo>,
    pub text: String,
    pub html: Option<String>,
}

/// Complete MIME is private data; diagnostic output is length-only.
#[derive(Clone, PartialEq, Eq)]
pub struct OriginalMime(pub Vec<u8>);

impl fmt::Debug for OriginalMime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "OriginalMime(<{} bytes>)", self.0.len())
    }
}

/// A partial flag update: only the fields given are changed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MessageFlagsPatch {
    pub read: Option<bool>,
    pub flagged: Option<bool>,
}

impl MessageFlagsPatch {
    /// Whether the patch changes anything.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.read.is_none() && self.flagged.is_none()
    }
}

/// Whether a delete skips the trash.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DeleteOptions {
    /// `true` = permanently delete; `false` (default) = move to Trash.
    pub permanent: bool,
}

/// Server-side search conditions. Fields are ANDed; each field is a
/// case-insensitive substring match that the adapter maps onto its own
/// server-side search dialect.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MailSearchQuery {
    /// Folder to search; `None` means the adapter's default (Inbox for IMAP,
    /// whole mailbox for Graph/EWS).
    pub folder_id: Option<String>,
    pub subject: Option<String>,
    pub from: Option<String>,
    pub body: Option<String>,
    /// Inclusive lower bound on the message date.
    pub since: Option<Timestamp>,
    /// Exclusive upper bound on the message date.
    pub before: Option<Timestamp>,
    pub unread_only: bool,
    /// Hard cap; `None` leaves the adapter's own default.
    pub limit: Option<usize>,
}

/// One search hit: the location only; the body still needs `get_message`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MailSearchHit {
    pub id: String,
    pub folder_id: Option<String>,
}

/// A native search scope and its remaining candidate budget.
#[derive(Clone, Debug)]
pub struct ServerSearchQuery {
    pub text: String,
    pub folder_id: Option<String>,
    pub limit: usize,
    pub timeout: std::time::Duration,
}

/// Native identity. IMAP requires the selected mailbox's UIDVALIDITY.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ServerSearchHit {
    Imap {
        folder: String,
        uid_validity: u32,
        uid: u32,
    },
    Graph {
        id: String,
        folder: Option<String>,
    },
}

/// A complete search, or a reason that prevents claiming completeness.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ServerSearchResult {
    Complete(Vec<ServerSearchHit>),
    Unsupported,
    Incomplete,
}

/// Which channel carries an outbound message. `Imap` only ever APPENDs a
/// already-sent copy into the server Sent folder.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SendTransport {
    Smtp,
    Graph,
    Ews,
    Imap,
}

impl SendTransport {
    /// Stable wire spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Smtp => "smtp",
            Self::Graph => "graph",
            Self::Ews => "ews",
            Self::Imap => "imap",
        }
    }
}

impl fmt::Display for SendTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Where the sent copy ended up: server, local mirror only, or nowhere.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SentCopyState {
    Server,
    Local,
    None,
}

impl SentCopyState {
    /// Stable wire spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Server => "server",
            Self::Local => "local",
            Self::None => "none",
        }
    }
}

impl fmt::Display for SentCopyState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A pending delivery: the complete MIME bytes plus the SMTP envelope.
///
/// MIME is built once by the composer and reused by all four transports, so no
/// adapter re-assembles it.
#[derive(Clone, PartialEq, Eq)]
pub struct SendRequest {
    /// Complete MIME (RFC 5322 + RFC 2045, UTF-8), headers already set.
    pub mime: Vec<u8>,
    /// Envelope recipients (bare addresses, no angle brackets).
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub bcc: Vec<String>,
    /// Envelope sender (SMTP `MAIL FROM`).
    pub from: String,
    /// Server Sent folder id; `None` lets the adapter resolve the well-known one.
    pub sent_folder_id: Option<String>,
}

impl fmt::Debug for SendRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SendRequest")
            .field("mime", &format_args!("<{} bytes>", self.mime.len()))
            .field("to", &self.to)
            .field("cc", &self.cc)
            .field("bcc", &self.bcc)
            .field("from", &self.from)
            .field("sent_folder_id", &self.sent_folder_id)
            .finish()
    }
}

/// Outcome of a send or a Sent-copy write.
///
/// Failure is a value, not an exception, because the caller must be able to
/// distinguish "sent but the copy was not saved" from "not sent at all".
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SendResult {
    Sent {
        transport: SendTransport,
        /// Server message id; `None` when the protocol does not return one
        /// (Graph MIME send), in which case the client Message-ID is the identity.
        message_id: Option<String>,
        saved_to_sent: SentCopyState,
        /// User-facing explanation, present on the success path too.
        detail: String,
    },
    Failed {
        transport: SendTransport,
        saved_to_sent: SentCopyState,
        detail: String,
        error: MailError,
    },
}

impl SendResult {
    /// A successful delivery.
    #[must_use]
    pub fn sent(
        transport: SendTransport,
        message_id: Option<String>,
        saved_to_sent: SentCopyState,
        detail: impl Into<String>,
    ) -> Self {
        Self::Sent {
            transport,
            message_id,
            saved_to_sent,
            detail: detail.into(),
        }
    }

    /// A failed delivery that still records where the copy went.
    #[must_use]
    pub fn failed(
        transport: SendTransport,
        saved_to_sent: SentCopyState,
        detail: impl Into<String>,
        error: MailError,
    ) -> Self {
        Self::Failed {
            transport,
            saved_to_sent,
            detail: detail.into(),
            error,
        }
    }

    #[must_use]
    pub fn is_ok(&self) -> bool {
        matches!(self, Self::Sent { .. })
    }

    #[must_use]
    pub fn transport(&self) -> SendTransport {
        match self {
            Self::Sent { transport, .. } | Self::Failed { transport, .. } => *transport,
        }
    }

    #[must_use]
    pub fn saved_to_sent(&self) -> SentCopyState {
        match self {
            Self::Sent { saved_to_sent, .. } | Self::Failed { saved_to_sent, .. } => *saved_to_sent,
        }
    }

    #[must_use]
    pub fn detail(&self) -> &str {
        match self {
            Self::Sent { detail, .. } | Self::Failed { detail, .. } => detail,
        }
    }

    /// The typed error, on the failure branch only.
    #[must_use]
    pub fn error(&self) -> Option<&MailError> {
        match self {
            Self::Sent { .. } => None,
            Self::Failed { error, .. } => Some(error),
        }
    }
}

/// Device-code prompt the adapter surfaces to the user.
///
/// Not a credential, but it must never be written to a log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceCodeNotice {
    pub user_code: String,
    pub verification_uri: String,
    pub message: String,
    pub expires_in_seconds: u64,
}

/// Callback the adapter invokes with the device-code prompt.
pub type DeviceCodeCallback = Arc<dyn Fn(DeviceCodeNotice) + Send + Sync>;

/// Result of `verify` / `login`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifyOutcome {
    /// Human-readable identity/health detail ("已登录 user@example.com").
    pub detail: String,
    /// Server-reported identity when the protocol exposes one.
    pub server: Option<String>,
}

impl VerifyOutcome {
    #[must_use]
    pub fn new(detail: impl Into<String>) -> Self {
        Self {
            detail: detail.into(),
            server: None,
        }
    }
}

/// Opaque, provider-specific incremental-sync position.
///
/// The caller scopes it: with folder cursors one cursor is stored per folder
/// (see [`FetchOptions::folder_id`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyncCursor {
    /// `"uidvalidity:lastUid"` / POP3 UIDL-set hash / Graph delta link.
    pub value: String,
}

impl SyncCursor {
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self {
            value: value.into(),
        }
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.value
    }
}

/// Options for one fetch pass.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FetchOptions {
    /// Resume position; `None` means first sync and the adapter fetches a
    /// bounded window.
    pub since: Option<SyncCursor>,
    /// Fetch one folder only (protocol-native id from [`FolderInfo::id`]).
    ///
    /// POP3 ignores it (equivalent to Inbox, never an error); an adapter with
    /// no per-folder delta ignores it too — the caller must not read that as
    /// "filtered".
    pub folder_id: Option<String>,
    /// Hard cap on returned messages.
    pub limit: Option<usize>,
}

/// One fetch pass.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FetchResult {
    pub emails: Vec<RawEmail>,
    /// Next resume position; `None` when the source is exhausted.
    pub cursor: Option<SyncCursor>,
    /// `true` when the adapter stopped early because of the limit.
    pub has_more: bool,
    /// Server arrival time per `RawEmail.uid` (IMAP `INTERNALDATE`, Graph
    /// `receivedDateTime`, EWS `DateTimeReceived`). Missing for protocols that
    /// do not report it (POP3); never substituted with `sent_at`.
    pub received_at_by_uid: BTreeMap<String, Timestamp>,
    /// Original wire bytes indexed by UID; Debug prints only their sizes.
    pub raw_mime_by_uid: BTreeMap<String, OriginalMime>,
}

/// A message as fetched, normalised for storage but not yet persisted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawEmail {
    /// Server-side identity: IMAP UID / POP3 UIDL / Graph message id.
    pub uid: String,
    pub message_id: String,
    /// Upstream conversation identifier or RFC reply hint, resolved at persistence.
    pub thread_id: Option<String>,
    pub from_name: Option<String>,
    pub from_email: String,
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub subject: String,
    /// ISO 8601 with offset, taken from the `Date` header.
    pub sent_at: Timestamp,
    /// Plain text with quoted history and signature removed.
    pub body_text: String,
    pub has_attachments: bool,
    /// Only the headers the pipeline may reason about.
    pub headers: BTreeMap<String, String>,
}

/// Callback fired when the server pushes a new-mail notification.
pub type WatchCallback = Arc<dyn Fn() + Send + Sync>;

/// Handle returned by a push subscription; dropping it does not stop the
/// subscription (an adapter cannot rely on `Drop`), so callers use
/// [`WatchHandle::stop`].
pub struct WatchHandle {
    stop: Option<Box<dyn FnOnce() + Send + Sync>>,
    finished: Option<tokio::sync::oneshot::Receiver<()>>,
}

impl WatchHandle {
    #[must_use]
    pub fn new(stop: impl FnOnce() + Send + Sync + 'static) -> Self {
        Self {
            stop: Some(Box::new(stop)),
            finished: None,
        }
    }

    /// A supervised watcher acknowledges after its connection has closed.
    pub(crate) fn with_completion(mut self, finished: tokio::sync::oneshot::Receiver<()>) -> Self {
        self.finished = Some(finished);
        self
    }

    pub async fn stop_and_wait(mut self) {
        self.stop();
        if let Some(finished) = self.finished.take()
            && finished.await.is_err()
        {
            tracing::debug!("mail watcher exited without a stop acknowledgement");
        }
    }

    /// Stop the subscription; idempotent.
    pub fn stop(&mut self) {
        if let Some(stop) = self.stop.take() {
            stop();
        }
    }
}

impl fmt::Debug for WatchHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WatchHandle")
            .field("active", &self.stop.is_some())
            .finish()
    }
}

/// One mailbox, one adapter (AC-M1-04…07).
///
/// Contract-name → method mapping (the v1.1 capability port keeps its
/// camelCase names; Rust spells them snake_case):
/// `fetch` → [`MailSource::fetch`], `fetchFolder` → [`MailSource::fetch_folder`],
/// `listFolders` → [`MailSource::list_folders`], `getMessage` →
/// [`MailSource::get_message`], `getAttachment` → [`MailSource::get_attachment`],
/// `setFlags` → [`MailSource::set_flags`], `move` → [`MailSource::move_message`],
/// `delete` → [`MailSource::delete`], `search` → [`MailSource::search`],
/// `appendSent` → [`MailSource::append_sent`], `sendViaGraph` →
/// [`MailSource::send_via_graph`], `sendViaEws` → [`MailSource::send_via_ews`],
/// `login` → [`MailSource::login`]. `verify`, `close` and `watch` are the
/// transport-lifecycle ports (IDLE for AC-M1-04) the adapters also need.
///
/// Required methods are the three every protocol has (`verify`, `fetch`,
/// `close`); every other capability has a default implementation that raises a
/// typed [`MailError::unsupported`], so POP3 never has to stub folder,
/// flag or search operations by hand and the failure stays diagnosable.
pub trait MailSource: Send + Sync {
    /// The protocol this source speaks.
    fn provider(&self) -> MailProvider;

    /// Validate the credentials and report the server identity; fetches nothing.
    fn verify<'a>(&'a self) -> MailFuture<'a, VerifyOutcome>;

    /// Fetch new messages since `options.since`.
    fn fetch<'a>(&'a self, options: FetchOptions) -> MailFuture<'a, FetchResult>;

    /// Fetch one folder explicitly.
    ///
    /// Default: delegate to [`MailSource::fetch`] with `folder_id` filled in;
    /// an adapter that ignores folder scoping (POP3) therefore keeps the same
    /// "ignored, not an error" semantics.
    fn fetch_folder<'a>(
        &'a self,
        folder_id: &'a str,
        mut options: FetchOptions,
    ) -> MailFuture<'a, FetchResult> {
        options.folder_id = Some(folder_id.to_owned());
        self.fetch(options)
    }

    /// List folders with their canonical roles and unread counts.
    fn list_folders<'a>(&'a self) -> MailFuture<'a, Vec<FolderInfo>> {
        Box::pin(async {
            Err(MailError::unsupported(
                "列出文件夹",
                "该账号协议没有文件夹概念",
            ))
        })
    }

    /// List folders with provider-reported hierarchy metadata when available.
    fn folder_tree(&self) -> MailFuture<'_, Vec<FolderEntry>> {
        Box::pin(async move {
            Ok(self
                .list_folders()
                .await?
                .into_iter()
                .map(|info| FolderEntry {
                    info,
                    parent_path: None,
                    delimiter: None,
                })
                .collect())
        })
    }

    /// Whether this adapter implements native folder writes.
    fn supports_folder_writes(&self) -> bool {
        false
    }

    /// Perform a native folder write. Rename must preserve the whole subtree;
    /// delete must refuse a nonempty mailbox. Uncertain writes are never retried.
    fn mutate_folder(&self, _mutation: FolderMutation) -> MailFuture<'_, FolderMutationResult> {
        Box::pin(async {
            Err(MailError::unsupported(
                "管理文件夹",
                "该协议未提供可确认的文件夹操作",
            ))
        })
    }

    /// Read the complete original RFC 5322 bytes when supported by the provider.
    fn get_raw_message<'a>(
        &'a self,
        _reference: MessageRef,
        _expected_uid_validity: Option<u32>,
    ) -> MailFuture<'a, Vec<u8>> {
        Box::pin(async {
            Err(MailError::unsupported(
                "读取邮件原件",
                "该账号协议不提供完整 MIME",
            ))
        })
    }

    /// Read one message: both bodies and attachment metadata.
    fn get_message<'a>(&'a self, _reference: MessageRef) -> MailFuture<'a, MessageBody> {
        Box::pin(async {
            Err(MailError::unsupported(
                "读取邮件",
                "该账号协议不提供单封读取",
            ))
        })
    }

    /// Fetch raw attachment bytes by attachment id.
    fn get_attachment<'a>(
        &'a self,
        _reference: MessageRef,
        _attachment_id: &str,
    ) -> MailFuture<'a, AttachmentData> {
        Box::pin(async {
            Err(MailError::unsupported(
                "读取附件",
                "该账号协议不提供附件下载",
            ))
        })
    }

    /// Change the read/flagged flags; fields left `None` keep their value.
    fn set_flags<'a>(
        &'a self,
        _reference: MessageRef,
        _patch: MessageFlagsPatch,
    ) -> MailFuture<'a, ()> {
        Box::pin(async {
            Err(MailError::unsupported("修改旗标", "该账号协议不支持旗标"))
        })
    }

    /// Move a message; returns its new location in the target folder.
    ///
    /// `Ok(None)` means "moved, but the new reference could not be resolved"
    /// (IMAP without UIDPLUS); the caller must resync the folder and must not
    /// reuse the old reference, whose UID may now point at another message.
    fn move_message<'a>(
        &'a self,
        _reference: MessageRef,
        _target_folder_id: &str,
    ) -> MailFuture<'a, Option<MessageRef>> {
        Box::pin(async {
            Err(MailError::unsupported("移动邮件", "该账号协议不支持移动"))
        })
    }

    /// Delete a message; default moves to Trash, `permanent` deletes for good.
    fn delete<'a>(&'a self, _reference: MessageRef, _options: DeleteOptions) -> MailFuture<'a, ()> {
        Box::pin(async {
            Err(MailError::unsupported("删除邮件", "该账号协议不支持删除"))
        })
    }

    /// Fetch a complete candidate set, without returning a silently truncated page.
    fn server_search(&self, _query: ServerSearchQuery) -> MailFuture<'_, ServerSearchResult> {
        Box::pin(async { Ok(ServerSearchResult::Unsupported) })
    }

    /// Server-side search.
    fn search<'a>(&'a self, _query: MailSearchQuery) -> MailFuture<'a, Vec<MailSearchHit>> {
        Box::pin(async {
            Err(MailError::unsupported("搜索", "该账号协议不支持服务器搜索"))
        })
    }

    /// APPEND an already-built message into the server's Sent folder (IMAP).
    ///
    /// Failure is a `SendResult::Failed`, not an error, so the caller keeps the
    /// local mirror and still tells the user.
    fn append_sent<'a>(&'a self, _request: SendRequest) -> MailFuture<'a, SendResult> {
        Box::pin(async {
            Err(MailError::unsupported(
                "写已发送副本",
                "该账号协议不支持 APPEND",
            ))
        })
    }

    /// Graph `POST /me/sendMail` (MIME built by the caller).
    fn send_via_graph<'a>(&'a self, _request: SendRequest) -> MailFuture<'a, SendResult> {
        Box::pin(async {
            Err(MailError::unsupported(
                "Graph 发信",
                "该账号不是 Graph 账号",
            ))
        })
    }

    /// EWS `CreateItem` plus the Sent copy (MIME built by the caller).
    fn send_via_ews<'a>(&'a self, _request: SendRequest) -> MailFuture<'a, SendResult> {
        Box::pin(async { Err(MailError::unsupported("EWS 发信", "该账号不是 EWS 账号")) })
    }

    /// Interactive login (Graph device code). Adapters that need no gesture
    /// leave the default, which is a typed `unsupported`.
    fn login<'a>(
        &'a self,
        _on_device_code: Option<DeviceCodeCallback>,
    ) -> MailFuture<'a, VerifyOutcome> {
        Box::pin(async {
            Err(MailError::unsupported(
                "交互式登录",
                "该账号协议不需要交互式登录",
            ))
        })
    }

    /// Push notification (IMAP IDLE). `Ok(None)` means the provider has no
    /// push capability (POP3), which is not a failure.
    fn watch<'a>(&'a self, _on_new: WatchCallback) -> MailFuture<'a, Option<WatchHandle>> {
        Box::pin(async { Ok(None) })
    }

    /// Supervised watch. A lost connection ends the watch, so the caller can
    /// catch up from its persisted cursor before creating a replacement.
    fn watch_supervised<'a>(
        &'a self,
        on_new: WatchCallback,
        _on_lost: WatchCallback,
    ) -> MailFuture<'a, Option<WatchHandle>> {
        self.watch(on_new)
    }

    /// Release the connection / background tasks.
    fn close<'a>(&'a self) -> MailFuture<'a, ()>;
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::errors::MailErrorCode;

    /// Implements only the three required methods; everything else must come
    /// from the trait defaults.
    struct MinimalSource {
        fetched_folder_id: Mutex<Option<String>>,
    }

    impl MailSource for MinimalSource {
        fn provider(&self) -> MailProvider {
            MailProvider::Pop3
        }

        fn verify<'a>(&'a self) -> MailFuture<'a, VerifyOutcome> {
            Box::pin(async { Ok(VerifyOutcome::new("ok")) })
        }

        fn fetch<'a>(&'a self, options: FetchOptions) -> MailFuture<'a, FetchResult> {
            *self.fetched_folder_id.lock().expect("lock") = options.folder_id;
            Box::pin(async {
                Ok(FetchResult {
                    emails: Vec::new(),
                    cursor: None,
                    has_more: false,
                    received_at_by_uid: BTreeMap::new(),
                    raw_mime_by_uid: BTreeMap::new(),
                })
            })
        }

        fn close<'a>(&'a self) -> MailFuture<'a, ()> {
            Box::pin(async { Ok(()) })
        }
    }

    fn source() -> MinimalSource {
        MinimalSource {
            fetched_folder_id: Mutex::new(None),
        }
    }

    #[test]
    fn enum_spellings_round_trip() {
        for provider in MailProvider::ALL {
            assert_eq!(MailProvider::parse(provider.as_str()), Some(provider));
        }
        assert_eq!(MailProvider::parse(" IMAP "), Some(MailProvider::Imap));
        assert_eq!(MailProvider::parse("nntp"), None);

        for mode in MailAuthMode::ALL {
            assert_eq!(MailAuthMode::parse(mode.as_str()), Some(mode));
        }
        assert_eq!(
            MailAuthMode::parse("DEVICE-CODE"),
            Some(MailAuthMode::DeviceCode)
        );
        assert_eq!(MailAuthMode::parse("kerberos"), None);
        assert_eq!(MailAuthMode::default(), MailAuthMode::Password);

        for role in FolderRole::ALL {
            assert_eq!(FolderRole::parse(role.as_str()), Some(role));
        }
        assert_eq!(FolderRole::default(), FolderRole::Other);
    }

    #[test]
    fn provider_capabilities_match_the_requirements() {
        assert!(MailProvider::Imap.has_folders());
        assert!(!MailProvider::Pop3.has_folders());
        assert!(MailProvider::Graph.has_folder_cursors());
        assert!(!MailProvider::Pop3.has_folder_cursors());
        assert!(!MailProvider::Ews.has_folder_cursors());
    }

    #[test]
    fn folder_roles_fold_native_markers() {
        assert_eq!(
            FolderRole::from_imap_special_use("\\Sent"),
            FolderRole::Sent
        );
        assert_eq!(
            FolderRole::from_imap_special_use("\\Spam"),
            FolderRole::Junk
        );
        assert_eq!(
            FolderRole::from_imap_special_use("\\All"),
            FolderRole::Other
        );
        assert_eq!(FolderRole::from_imap_special_use(""), FolderRole::Other);

        assert_eq!(
            FolderRole::from_graph_well_known("sentitems"),
            FolderRole::Sent
        );
        assert_eq!(
            FolderRole::from_graph_well_known("deleteditems"),
            FolderRole::Trash
        );
        assert_eq!(
            FolderRole::from_graph_well_known("junkemail"),
            FolderRole::Junk
        );
        assert_eq!(
            FolderRole::from_graph_well_known("Inbox"),
            FolderRole::Inbox
        );
        assert_eq!(
            FolderRole::from_graph_well_known("recoverableitemsdeletions"),
            FolderRole::Other
        );
    }

    #[test]
    fn message_ref_carries_folder_scope_only_when_asked() {
        let bare = MessageRef::new("42");
        assert_eq!(bare.folder_id, None);
        let scoped = MessageRef::in_folder("42", "INBOX");
        assert_eq!(scoped.folder_id.as_deref(), Some("INBOX"));
    }

    #[test]
    fn defaults_are_typed_unsupported_errors() {
        let source = source();
        let error = futures::executor::block_on(source.list_folders()).expect_err("no folders");
        assert_eq!(error.code(), MailErrorCode::Unsupported);
        assert!(!error.retryable());

        let error = futures::executor::block_on(source.get_message(MessageRef::new("1")))
            .expect_err("no single read");
        assert_eq!(error.code(), MailErrorCode::Unsupported);

        let error = futures::executor::block_on(source.search(MailSearchQuery::default()))
            .expect_err("no search");
        assert_eq!(error.code(), MailErrorCode::Unsupported);

        let error = futures::executor::block_on(source.login(None)).expect_err("no login");
        assert_eq!(error.code(), MailErrorCode::Unsupported);

        // watch is the one capability whose absence is not an error.
        let watch = futures::executor::block_on(source.watch(Arc::new(|| {}))).expect("no push");
        assert!(watch.is_none());
    }

    #[test]
    fn fetch_folder_fills_the_folder_scope() {
        let source = source();
        let _ =
            futures::executor::block_on(source.fetch_folder("Archive", FetchOptions::default()))
                .expect("fetch");
        assert_eq!(
            source.fetched_folder_id.lock().expect("lock").as_deref(),
            Some("Archive")
        );
    }

    #[test]
    fn send_result_helpers_expose_both_branches() {
        let sent = SendResult::sent(SendTransport::Graph, None, SentCopyState::Server, "ok");
        assert!(sent.is_ok());
        assert_eq!(sent.transport(), SendTransport::Graph);
        assert_eq!(sent.saved_to_sent(), SentCopyState::Server);
        assert_eq!(sent.detail(), "ok");
        assert!(sent.error().is_none());

        let failed = SendResult::failed(
            SendTransport::Smtp,
            SentCopyState::Local,
            "副本未写入服务器",
            MailError::network("smtp down"),
        );
        assert!(!failed.is_ok());
        assert_eq!(failed.transport(), SendTransport::Smtp);
        assert_eq!(failed.saved_to_sent(), SentCopyState::Local);
        assert_eq!(
            failed.error().map(MailError::code),
            Some(MailErrorCode::Network)
        );
    }

    #[test]
    fn large_byte_payloads_stay_out_of_debug_output() {
        let request = SendRequest {
            mime: b"Subject: secret-plan".to_vec(),
            to: vec!["a@example.com".to_owned()],
            cc: Vec::new(),
            bcc: Vec::new(),
            from: "me@example.com".to_owned(),
            sent_folder_id: None,
        };
        let debug = format!("{request:?}");
        assert!(debug.contains("<20 bytes>"));
        assert!(!debug.contains("secret-plan"));

        let data = AttachmentData {
            info: AttachmentInfo {
                id: "1".to_owned(),
                filename: "a.txt".to_owned(),
                mime_type: "text/plain".to_owned(),
                size: 3,
                inline: false,
            },
            content: b"abc".to_vec(),
        };
        assert!(format!("{data:?}").contains("<3 bytes>"));
        assert_eq!(data.info.meta().size, 3);
    }

    #[test]
    fn watch_handle_stops_once() {
        let hits = Arc::new(Mutex::new(0));
        let counter = Arc::clone(&hits);
        let mut handle = WatchHandle::new(move || {
            *counter.lock().expect("lock") += 1;
        });
        assert!(format!("{handle:?}").contains("active: true"));
        handle.stop();
        handle.stop();
        assert_eq!(*hits.lock().expect("lock"), 1);
        assert!(format!("{handle:?}").contains("active: false"));
    }
}
