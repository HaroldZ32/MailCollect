//! Send dispatch: route one composed message to the owning transport, write the
//! local Sent mirror, and (for IMAP) APPEND the server Sent copy.
//!
//! ## Routing (C2 / AC-M1-05)
//!
//! | account provider | transport | Sent copy |
//! |---|---|---|
//! | `graph` | `POST /me/sendMail` | server (Graph saves it); local mirror too |
//! | `ews` | EWS `CreateItem` | server; local mirror too |
//! | `imap` | SMTP submission | local mirror + APPEND to the server Sent folder |
//! | `pop3` | SMTP submission | local mirror only (POP3 has no server Sent) |
//!
//! A failed send returns `SendResult::Failed` with a typed [`MailError`] — the
//! dispatcher never panics and never claims delivery it did not observe. A
//! failed APPEND after a successful SMTP delivery still reports `Sent` with
//! `saved_to_sent = Local` (the already-sent fact is not lost) and a readable
//! warning in `detail`. A failed local mirror is the same shape with
//! `saved_to_sent = None` unless the server copy exists.
//!
//! ## Outbox state machine
//!
//! Persistence lives in `mc-store`'s frozen outbox repository; the policy
//! functions here are the normative rules the server worker applies:
//!
//! * claimable states are `queued` and `failed`; claiming moves to `sending`;
//! * a retryable failure is `failed` with a 30 s, 60 s, 120 s … backoff capped
//!   at 30 min; a non-retryable failure is parked (365 days) for a manual retry;
//! * the only success terminal is `sent`;
//! * on restart a leftover `sending` row returns to `queued`.

use jiff::Timestamp;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use mc_shared::domain::OutboxStatus;

use crate::account::MailAccount;
use crate::errors::MailError;
use crate::mime::normalize_message_id;
use crate::mime_build::{BuiltMessage, OutgoingMessage, build_message};
use crate::sent_mirror::{SentMirrorInput, SentMirrorPort, mirror_sent_message};
use crate::smtp::{SmtpClient, SmtpEnvelope, SmtpReceipt};
use crate::types::{
    MailFuture, MailProvider, MailSource, SendRequest, SendResult, SendTransport, SentCopyState,
};

/// Minimum outbox retry delay (30 seconds).
pub const OUTBOX_MIN_BACKOFF_MS: u64 = 30_000;
/// Outbox backoff ceiling (30 minutes).
pub const OUTBOX_MAX_BACKOFF_MS: u64 = 30 * 60_000;
/// Delay used for a non-retryable failure (one year ≈ "parked").
pub const OUTBOX_PARKED_RETRY_MS: u64 = 365 * 24 * 60 * 60 * 1000;

/// SMTP submission seam; production is [`SmtpClient`], tests a recording fake.
pub trait SmtpSubmitter: Send + Sync {
    /// Submit one envelope.
    fn submit<'a>(&'a self, envelope: SmtpEnvelope) -> MailFuture<'a, SmtpReceipt>;
}

impl SmtpSubmitter for SmtpClient {
    fn submit<'a>(&'a self, envelope: SmtpEnvelope) -> MailFuture<'a, SmtpReceipt> {
        Box::pin(self.submit_async(envelope))
    }
}

/// Which transport carries one message; decided from the account provider.
#[must_use]
pub fn resolve_send_channel(account: &MailAccount) -> SendTransport {
    match account.provider() {
        MailProvider::Graph => SendTransport::Graph,
        MailProvider::Ews => SendTransport::Ews,
        MailProvider::Imap | MailProvider::Pop3 => SendTransport::Smtp,
    }
}

/// Everything one dispatch needs.
///
/// `message.from` is overwritten with the account address (From is fixed per
/// account); `message.from_name` falls back to the account's display name.
#[derive(Clone)]
pub struct DispatchSendInput {
    pub account: MailAccount,
    pub source: Arc<dyn MailSource>,
    pub mirror: Arc<dyn SentMirrorPort>,
    pub message: OutgoingMessage,
    /// Parent message id for reply threading (angle brackets optional).
    pub in_reply_to: Option<String>,
    /// Ancestor ids for reply threading.
    pub references: Vec<String>,
    pub thread_id: Option<String>,
    /// Explicit server Sent folder; `None` lets the IMAP adapter resolve it.
    pub sent_folder_id: Option<String>,
    /// Test/integration seam; production builds [`SmtpClient`] from the account.
    pub smtp: Option<Arc<dyn SmtpSubmitter>>,
    /// Mirror timestamp; defaults to "now".
    pub sent_at: Option<Timestamp>,
}

/// Delivery outcome: the factual transport result, the local mirror id and the
/// client Message-ID (all failures are values, not panics).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DispatchOutcome {
    pub result: SendResult,
    pub email_id: Option<String>,
    /// Normalised client Message-ID (no angle brackets), when MIME was built.
    pub message_id: Option<String>,
}

/// Build MIME, route it and mirror the result.
pub async fn dispatch_send(input: DispatchSendInput) -> DispatchOutcome {
    dispatch_with(input, None).await
}

pub type MimeProtection = Box<dyn FnOnce(Vec<u8>) -> crate::security::Result<Vec<u8>> + Send>;

pub async fn dispatch_with(
    mut input: DispatchSendInput,
    protection: Option<MimeProtection>,
) -> DispatchOutcome {
    let transport = resolve_send_channel(&input.account);
    input.message.from = input.account.email().to_owned();
    if input.message.from_name.is_none() {
        input.message.from_name = input.account.send_config().display_name;
    }

    let built = match build_message(&input.message) {
        Ok(built) => built,
        Err(error) => return failure(transport, error, None),
    };
    let mut prepared = match prepare(built, &input) {
        Ok(prepared) => prepared,
        Err(error) => return failure(transport, error, None),
    };
    if let Some(protect) = protection {
        let mime = std::mem::take(&mut prepared.mime);
        match tokio::task::spawn_blocking(move || protect(mime)).await {
            Ok(Ok(protected)) => {
                prepared.mime_with_bcc = inject_bcc(&protected, &input.message.bcc);
                prepared.mime = protected;
                if crate::security::inspect(&prepared.mime).encryption
                    != mc_shared::security::Encryption::None
                {
                    input.message.text_body.clear();
                }
            }
            _ => {
                return failure(
                    transport,
                    MailError::protocol("无法保护邮件，未进行投递"),
                    Some(prepared.message_id),
                );
            }
        }
    }

    match transport {
        SendTransport::Graph | SendTransport::Ews => {
            dispatch_to_adapter(&input, &prepared, transport).await
        }
        SendTransport::Smtp => dispatch_to_smtp(&input, &prepared).await,
        SendTransport::Imap => failure(
            transport,
            MailError::protocol("【发信】IMAP 通道不应直接承载投递"),
            Some(prepared.message_id),
        ),
    }
}

/// A validated MIME message plus the routing metadata it was built from.
struct Prepared {
    /// MIME without a Bcc header (SMTP DATA and the IMAP Sent copy).
    mime: Vec<u8>,
    /// MIME with Bcc for Graph/EWS, which take recipients from the MIME headers.
    mime_with_bcc: Vec<u8>,
    envelope_from: String,
    envelope_to: Vec<String>,
    message_id: String,
    in_reply_to: Option<String>,
    references: Vec<String>,
}

fn prepare(built: BuiltMessage, input: &DispatchSendInput) -> Result<Prepared, MailError> {
    let in_reply_to = match input.in_reply_to.as_deref().map(str::trim) {
        Some(raw) if !raw.is_empty() => Some(
            normalize_message_id(raw)
                .ok_or_else(|| MailError::protocol("【发信】In-Reply-To 不是合法的 Message-ID"))?,
        ),
        _ => None,
    };
    let mut references = Vec::with_capacity(input.references.len());
    for reference in &input.references {
        let reference = reference.trim();
        if reference.is_empty() {
            continue;
        }
        references
            .push(normalize_message_id(reference).ok_or_else(|| {
                MailError::protocol("【发信】References 含有不合法的 Message-ID")
            })?);
    }

    let parsed = crate::mime::parse_message(&built.raw)
        .map_err(|_| MailError::protocol("【发信】MIME 构建结果无法解析"))?;
    let (message_id, inject_message_id) = match parsed.message_id() {
        Some(id) => (id.to_owned(), false),
        None => (generate_message_id(), true),
    };
    let mime = inject_threading_headers(
        &built.raw,
        in_reply_to.as_deref(),
        &references,
        inject_message_id.then_some(message_id.as_str()),
    );
    let mime_with_bcc = inject_bcc(&mime, &input.message.bcc);
    Ok(Prepared {
        mime,
        mime_with_bcc,
        envelope_from: built.envelope_from,
        envelope_to: built.envelope_to,
        message_id,
        in_reply_to,
        references,
    })
}

/// Prepend `In-Reply-To` / `References` (and a Message-ID when mail-builder did
/// not supply one). Header values are normalised ids, so CR/LF injection cannot
/// reach the wire.
/// Graph/EWS take the recipient list from the MIME headers, so their copy must
/// include Bcc. SMTP DATA and the IMAP Sent copy use the Bcc-free bytes: Bcc is
/// envelope-only there, and a server-side sent copy must not leak blind
/// recipients.
fn inject_bcc(raw: &[u8], bcc: &[String]) -> Vec<u8> {
    let recipients: Vec<&str> = bcc
        .iter()
        .map(|address| address.trim())
        .filter(|address| !address.is_empty())
        .collect();
    if recipients.is_empty() {
        return raw.to_vec();
    }
    let mut out = format!("Bcc: {}\r\n", recipients.join(", ")).into_bytes();
    out.extend_from_slice(raw);
    out
}

fn inject_threading_headers(
    raw: &[u8],
    in_reply_to: Option<&str>,
    references: &[String],
    message_id: Option<&str>,
) -> Vec<u8> {
    let mut prefix = String::new();
    if let Some(id) = message_id {
        prefix.push_str(&format!("Message-ID: <{id}>\r\n"));
    }
    if let Some(id) = in_reply_to {
        prefix.push_str(&format!("In-Reply-To: <{id}>\r\n"));
    }
    if !references.is_empty() {
        let list: Vec<String> = references.iter().map(|id| format!("<{id}>")).collect();
        prefix.push_str(&format!("References: {}\r\n", list.join(" ")));
    }
    if prefix.is_empty() {
        return raw.to_vec();
    }
    let mut out = prefix.into_bytes();
    out.extend_from_slice(raw);
    out
}

/// Client Message-ID fallback when the builder omitted one (local uniqueness
/// only; no network or secret involved).
fn generate_message_id() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!(
        "mc.{}.{counter}@mailcollect.local",
        Timestamp::now().as_millisecond()
    )
}

async fn dispatch_to_adapter(
    input: &DispatchSendInput,
    prepared: &Prepared,
    transport: SendTransport,
) -> DispatchOutcome {
    let request = send_request(input, prepared);
    let result = match transport {
        SendTransport::Graph => input.source.send_via_graph(request).await,
        SendTransport::Ews => input.source.send_via_ews(request).await,
        SendTransport::Smtp | SendTransport::Imap => unreachable!("adapter path only"),
    };
    match result {
        Ok(SendResult::Sent {
            transport,
            message_id,
            saved_to_sent,
            detail,
        }) => {
            let mirrored = mirror_safely(input, prepared);
            let detail = match &mirrored.warning {
                Some(warning) => format!("{detail}；{warning}"),
                None => detail,
            };
            DispatchOutcome {
                result: SendResult::sent(transport, message_id, saved_to_sent, detail),
                email_id: mirrored.email_id,
                message_id: Some(prepared.message_id.clone()),
            }
        }
        Ok(failed @ SendResult::Failed { .. }) => DispatchOutcome {
            result: failed,
            email_id: None,
            message_id: Some(prepared.message_id.clone()),
        },
        Err(error) => failure(transport, error, Some(prepared.message_id.clone())),
    }
}

async fn dispatch_to_smtp(input: &DispatchSendInput, prepared: &Prepared) -> DispatchOutcome {
    let transport = SendTransport::Smtp;
    let smtp = match &input.smtp {
        Some(smtp) => Arc::clone(smtp),
        None => match SmtpClient::from_account(&input.account) {
            Ok(client) => Arc::new(client),
            Err(error) => return failure(transport, error, Some(prepared.message_id.clone())),
        },
    };
    let envelope = SmtpEnvelope {
        from: prepared.envelope_from.clone(),
        recipients: prepared.envelope_to.clone(),
        message: prepared.mime.clone(),
    };
    let receipt = match smtp.submit(envelope).await {
        Ok(receipt) => receipt,
        Err(error) => return failure(transport, error, Some(prepared.message_id.clone())),
    };

    // Local mirror first: even if APPEND fails, the user keeps a sent record.
    let mirrored = mirror_safely(input, prepared);
    let mut saved_to_sent = if mirrored.email_id.is_some() {
        SentCopyState::Local
    } else {
        SentCopyState::None
    };
    let mut detail = smtp_detail(&receipt);
    let mut server_message_id = None;

    if input.account.provider() == MailProvider::Imap {
        match input
            .source
            .append_sent(send_request(input, prepared))
            .await
        {
            Ok(SendResult::Sent { message_id, .. }) => {
                saved_to_sent = SentCopyState::Server;
                server_message_id = message_id;
                detail.push_str("；服务器「已发送」已写入");
            }
            Ok(SendResult::Failed {
                detail: appended, ..
            }) => {
                detail.push_str(&append_warning(mirrored.email_id.is_some(), &appended));
            }
            Err(error) => {
                detail.push_str(&append_warning(
                    mirrored.email_id.is_some(),
                    error.message(),
                ));
            }
        }
    } else if input.account.provider() == MailProvider::Pop3 {
        detail.push_str("；POP3 账号只在本地「已发送」保留副本");
    }

    if let Some(warning) = mirrored.warning {
        detail.push_str(&format!("；{warning}"));
        if saved_to_sent == SentCopyState::Local {
            saved_to_sent = SentCopyState::None;
        }
    }

    DispatchOutcome {
        result: SendResult::sent(transport, server_message_id, saved_to_sent, detail),
        email_id: mirrored.email_id,
        message_id: Some(prepared.message_id.clone()),
    }
}

/// Graph/EWS read recipients from MIME headers; SMTP/APPEND must not see Bcc.
fn mime_for_transport(input: &DispatchSendInput, prepared: &Prepared) -> Vec<u8> {
    match input.account.provider() {
        MailProvider::Graph | MailProvider::Ews => prepared.mime_with_bcc.clone(),
        MailProvider::Imap | MailProvider::Pop3 => prepared.mime.clone(),
    }
}

fn send_request(input: &DispatchSendInput, prepared: &Prepared) -> SendRequest {
    SendRequest {
        mime: mime_for_transport(input, prepared),
        to: input.message.to.clone(),
        cc: input.message.cc.clone(),
        bcc: input.message.bcc.clone(),
        from: prepared.envelope_from.clone(),
        sent_folder_id: input.sent_folder_id.clone(),
    }
}

struct MirrorOutcome {
    email_id: Option<String>,
    warning: Option<String>,
}

/// Mirror failures never change the "message was sent" fact; they become a
/// readable warning on the result instead.
fn mirror_safely(input: &DispatchSendInput, prepared: &Prepared) -> MirrorOutcome {
    let record = mirror_sent_message(
        &*input.mirror,
        SentMirrorInput {
            account_id: input.account.id().to_owned(),
            from_name: input.message.from_name.clone(),
            from_email: input.message.from.clone(),
            to: input.message.to.clone(),
            cc: input.message.cc.clone(),
            subject: input.message.subject.clone(),
            body_text: input.message.text_body.clone(),
            message_id: prepared.message_id.clone(),
            thread_id: input.thread_id.clone(),
            in_reply_to: prepared.in_reply_to.clone(),
            references: prepared.references.clone(),
            has_attachments: !input.message.attachments.is_empty(),
            sent_at: input.sent_at,
            id: None,
        },
    );
    match record {
        Ok(record) => {
            let warning = if crate::security::inspect(&prepared.mime).scheme
                != mc_shared::security::MailScheme::None
            {
                input
                    .mirror
                    .remember_protected(&record.id, &prepared.mime)
                    .err()
                    .map(|_| "本地已发送邮件的加密原件保存失败".to_owned())
            } else {
                None
            };
            MirrorOutcome {
                email_id: Some(record.id),
                warning,
            }
        }
        Err(error) => MirrorOutcome {
            email_id: None,
            warning: Some(format!("本地「已发送」镜像写入失败：{}", error.message())),
        },
    }
}

fn append_warning(mirror_present: bool, reason: &str) -> String {
    if mirror_present {
        format!("已在本地「已发送」保留副本，服务器「已发送」写入失败：{reason}")
    } else {
        format!("本地「已发送」也未能写入，服务器「已发送」写入失败：{reason}")
    }
}

fn smtp_detail(receipt: &SmtpReceipt) -> String {
    let mut detail = format!("SMTP 已投递（{} 个收件人）", receipt.accepted.len());
    if !receipt.rejected.is_empty() {
        detail.push_str(&format!(
            "；{} 个收件人被服务器拒绝",
            receipt.rejected.len()
        ));
    }
    detail
}

fn failure(
    transport: SendTransport,
    error: MailError,
    message_id: Option<String>,
) -> DispatchOutcome {
    let detail = format!("{}: {}", error.code(), error.message());
    DispatchOutcome {
        result: SendResult::failed(transport, SentCopyState::None, detail, error),
        email_id: None,
        message_id,
    }
}

/* ------------------------------- outbox policy ------------------------------- */

/// Exponential backoff for `attempts` delivery attempts: 30 s, 60 s, 120 s …
/// capped at [`OUTBOX_MAX_BACKOFF_MS`]. Attempt 0/1 both yield the minimum.
#[must_use]
pub fn outbox_backoff_ms(attempts: u32) -> u64 {
    let exponent = attempts.saturating_sub(1).min(31);
    let factor = 1_u64.checked_shl(exponent).unwrap_or(u64::MAX);
    OUTBOX_MIN_BACKOFF_MS
        .saturating_mul(factor)
        .min(OUTBOX_MAX_BACKOFF_MS)
}

/// What the worker should do after a failed attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutboxFailureDisposition {
    /// Retryable: keep `failed` and retry after `delay_ms`.
    Retry { delay_ms: u64 },
    /// Not retryable: keep `failed` parked for a manual retry.
    Park { delay_ms: u64 },
}

/// Classify a failed attempt for the outbox policy.
#[must_use]
pub fn outbox_failure_disposition(error: &MailError, attempts: u32) -> OutboxFailureDisposition {
    if error.retryable() {
        OutboxFailureDisposition::Retry {
            delay_ms: outbox_backoff_ms(attempts),
        }
    } else {
        OutboxFailureDisposition::Park {
            delay_ms: OUTBOX_PARKED_RETRY_MS,
        }
    }
}

/// Whether a stored row may be claimed for a delivery attempt.
#[must_use]
pub fn outbox_claimable(status: OutboxStatus) -> bool {
    matches!(status, OutboxStatus::Queued | OutboxStatus::Failed)
}

/// The status a claimed row moves to.
#[must_use]
pub fn outbox_claimed(status: OutboxStatus) -> Option<OutboxStatus> {
    outbox_claimable(status).then_some(OutboxStatus::Sending)
}

/// Restart recovery: a row left `sending` by a crash returns to `queued`;
/// `queued`/`failed`/`sent` are unchanged.
#[must_use]
pub fn outbox_recover(status: OutboxStatus) -> OutboxStatus {
    match status {
        OutboxStatus::Sending => OutboxStatus::Queued,
        other => other,
    }
}

/// The only terminal success status.
#[must_use]
pub fn outbox_sent() -> OutboxStatus {
    OutboxStatus::Sent
}

/// The failure status (retryable or parked alike).
#[must_use]
pub fn outbox_failed() -> OutboxStatus {
    OutboxStatus::Failed
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    use super::*;
    use crate::mime_build::OutgoingMessage;
    use crate::types::{FetchOptions, FetchResult, MailFuture, VerifyOutcome};

    const ACCOUNT_ID: &str = "acc-1";

    #[derive(Clone)]
    enum Reply {
        Ok(SendResult),
        Err(MailError),
    }

    impl Reply {
        fn ok(result: SendResult) -> Self {
            Self::Ok(result)
        }

        fn err(error: MailError) -> Self {
            Self::Err(error)
        }

        fn value(&self) -> Result<SendResult, MailError> {
            match self {
                Self::Ok(result) => Ok(result.clone()),
                Self::Err(error) => Err(error.clone()),
            }
        }
    }

    struct FakeSource {
        provider: MailProvider,
        graph_requests: Mutex<Vec<SendRequest>>,
        ews_requests: Mutex<Vec<SendRequest>>,
        append_requests: Mutex<Vec<SendRequest>>,
        graph_reply: Reply,
        ews_reply: Reply,
        append_reply: Reply,
    }

    impl FakeSource {
        fn new(provider: MailProvider) -> Arc<Self> {
            Arc::new(Self {
                provider,
                graph_requests: Mutex::new(Vec::new()),
                ews_requests: Mutex::new(Vec::new()),
                append_requests: Mutex::new(Vec::new()),
                graph_reply: Reply::err(MailError::unsupported("Graph 发信", "not wired")),
                ews_reply: Reply::err(MailError::unsupported("EWS 发信", "not wired")),
                append_reply: Reply::err(MailError::unsupported("APPEND", "not wired")),
            })
        }

        fn graph_reply(self: &Arc<Self>, reply: Reply) -> Arc<Self> {
            let mut next = Self::new(self.provider);
            Arc::get_mut(&mut next).expect("unique").graph_reply = reply;
            next
        }

        fn ews_reply(self: &Arc<Self>, reply: Reply) -> Arc<Self> {
            let mut next = Self::new(self.provider);
            Arc::get_mut(&mut next).expect("unique").ews_reply = reply;
            next
        }

        fn append_reply(self: &Arc<Self>, reply: Reply) -> Arc<Self> {
            let mut next = Self::new(self.provider);
            Arc::get_mut(&mut next).expect("unique").append_reply = reply;
            next
        }
    }

    impl MailSource for FakeSource {
        fn provider(&self) -> MailProvider {
            self.provider
        }

        fn verify<'a>(&'a self) -> MailFuture<'a, VerifyOutcome> {
            Box::pin(async { Ok(VerifyOutcome::new("fake")) })
        }

        fn fetch<'a>(&'a self, _options: FetchOptions) -> MailFuture<'a, FetchResult> {
            Box::pin(async { Err(MailError::unsupported("同步", "fake")) })
        }

        fn close<'a>(&'a self) -> MailFuture<'a, ()> {
            Box::pin(async { Ok(()) })
        }

        fn send_via_graph<'a>(&'a self, request: SendRequest) -> MailFuture<'a, SendResult> {
            self.graph_requests
                .lock()
                .expect("graph requests")
                .push(request);
            let reply = self.graph_reply.value();
            Box::pin(async move { reply })
        }

        fn send_via_ews<'a>(&'a self, request: SendRequest) -> MailFuture<'a, SendResult> {
            self.ews_requests
                .lock()
                .expect("ews requests")
                .push(request);
            let reply = self.ews_reply.value();
            Box::pin(async move { reply })
        }

        fn append_sent<'a>(&'a self, request: SendRequest) -> MailFuture<'a, SendResult> {
            self.append_requests
                .lock()
                .expect("append requests")
                .push(request);
            let reply = self.append_reply.value();
            Box::pin(async move { reply })
        }
    }

    enum MirrorReply {
        Inserted,
        Existing(String),
        Err(MailError),
    }

    struct FakeMirror {
        calls: Mutex<Vec<crate::types::RawEmail>>,
        reply: MirrorReply,
    }

    impl FakeMirror {
        fn ok() -> Arc<Self> {
            Arc::new(Self {
                calls: Mutex::new(Vec::new()),
                reply: MirrorReply::Inserted,
            })
        }

        fn existing(id: &str) -> Arc<Self> {
            Arc::new(Self {
                calls: Mutex::new(Vec::new()),
                reply: MirrorReply::Existing(id.to_owned()),
            })
        }

        fn failing(error: MailError) -> Arc<Self> {
            Arc::new(Self {
                calls: Mutex::new(Vec::new()),
                reply: MirrorReply::Err(error),
            })
        }

        fn calls(&self) -> Vec<crate::types::RawEmail> {
            self.calls.lock().expect("mirror calls").clone()
        }
    }

    impl SentMirrorPort for FakeMirror {
        fn upsert_sent(
            &self,
            proposed_id: String,
            email: crate::types::RawEmail,
        ) -> Result<crate::sent_mirror::SentMirrorRecord, MailError> {
            self.calls.lock().expect("mirror calls").push(email.clone());
            match &self.reply {
                MirrorReply::Inserted => Ok(crate::sent_mirror::SentMirrorRecord {
                    id: proposed_id,
                    email,
                    inserted: true,
                }),
                MirrorReply::Existing(id) => Ok(crate::sent_mirror::SentMirrorRecord {
                    id: id.clone(),
                    email,
                    inserted: false,
                }),
                MirrorReply::Err(error) => Err(error.clone()),
            }
        }
    }

    struct FakeSmtp {
        envelopes: Mutex<Vec<SmtpEnvelope>>,
        reply: Result<SmtpReceipt, MailError>,
    }

    impl FakeSmtp {
        fn ok() -> Arc<Self> {
            Arc::new(Self {
                envelopes: Mutex::new(Vec::new()),
                reply: Ok(SmtpReceipt {
                    accepted: vec!["bob@example.com".to_owned(), "blind@example.com".to_owned()],
                    rejected: Vec::new(),
                    response: "250 2.0.0 Ok".to_owned(),
                }),
            })
        }

        fn failing(error: MailError) -> Arc<Self> {
            Arc::new(Self {
                envelopes: Mutex::new(Vec::new()),
                reply: Err(error),
            })
        }

        fn envelopes(&self) -> Vec<SmtpEnvelope> {
            self.envelopes.lock().expect("envelopes").clone()
        }
    }

    impl SmtpSubmitter for FakeSmtp {
        fn submit<'a>(&'a self, envelope: SmtpEnvelope) -> MailFuture<'a, SmtpReceipt> {
            self.envelopes.lock().expect("envelopes").push(envelope);
            let reply = self.reply.clone();
            Box::pin(async move { reply })
        }
    }

    fn account(provider: MailProvider) -> MailAccount {
        MailAccount::new(
            ACCOUNT_ID,
            provider,
            "ann@example.com",
            BTreeMap::new(),
            "receive-secret",
        )
    }

    fn account_with_display_name(provider: MailProvider) -> MailAccount {
        MailAccount::new(
            ACCOUNT_ID,
            provider,
            "ann@example.com",
            BTreeMap::from([("displayName".to_owned(), "张三".to_owned())]),
            "receive-secret",
        )
    }

    fn message() -> OutgoingMessage {
        OutgoingMessage {
            from: "wrong@example.com".to_owned(),
            from_name: None,
            to: vec!["bob@example.com".to_owned()],
            cc: vec!["cc@example.com".to_owned()],
            bcc: vec!["blind@example.com".to_owned()],
            subject: "Hello".to_owned(),
            text_body: "body".to_owned(),
            html_body: None,
            attachments: Vec::new(),
        }
    }

    fn input(
        account: MailAccount,
        source: Arc<FakeSource>,
        mirror: Arc<FakeMirror>,
        smtp: Option<Arc<FakeSmtp>>,
    ) -> DispatchSendInput {
        let smtp: Option<Arc<dyn SmtpSubmitter>> = smtp.map(|smtp| smtp as Arc<dyn SmtpSubmitter>);
        DispatchSendInput {
            account,
            source,
            mirror,
            message: message(),
            in_reply_to: None,
            references: Vec::new(),
            thread_id: None,
            sent_folder_id: None,
            smtp,
            sent_at: Some(mc_shared::time::parse_instant("2026-11-12T03:04:05Z").expect("date")),
        }
    }

    fn sent_graph(message_id: Option<&str>, detail: &str) -> SendResult {
        SendResult::sent(
            SendTransport::Graph,
            message_id.map(str::to_owned),
            SentCopyState::Server,
            detail,
        )
    }

    fn block_on<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
            .block_on(future)
    }

    #[test]
    fn routing_follows_the_account_provider() {
        assert_eq!(
            resolve_send_channel(&account(MailProvider::Graph)),
            SendTransport::Graph
        );
        assert_eq!(
            resolve_send_channel(&account(MailProvider::Ews)),
            SendTransport::Ews
        );
        assert_eq!(
            resolve_send_channel(&account(MailProvider::Imap)),
            SendTransport::Smtp
        );
        assert_eq!(
            resolve_send_channel(&account(MailProvider::Pop3)),
            SendTransport::Smtp
        );
    }

    #[test]
    fn graph_send_mirrors_locally_and_keeps_the_server_copy() {
        let source = FakeSource::new(MailProvider::Graph);
        let source = source.graph_reply(Reply::ok(sent_graph(None, "graph sent")));
        let mirror = FakeMirror::ok();
        let outcome = block_on(dispatch_send(input(
            account(MailProvider::Graph),
            source.clone(),
            mirror.clone(),
            None,
        )));

        assert!(outcome.result.is_ok());
        assert_eq!(outcome.result.transport(), SendTransport::Graph);
        assert_eq!(outcome.result.saved_to_sent(), SentCopyState::Server);
        assert!(outcome.result.detail().contains("graph sent"));
        let message_id = outcome.message_id.expect("client message id");
        assert!(!message_id.starts_with('<'));
        assert_eq!(
            outcome.email_id.as_deref(),
            Some(format!("{ACCOUNT_ID}:sent:{message_id}").as_str())
        );

        let requests = source.graph_requests.lock().expect("graph requests");
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].from, "ann@example.com");
        assert_eq!(requests[0].to, vec!["bob@example.com"]);
        assert_eq!(requests[0].cc, vec!["cc@example.com"]);
        assert_eq!(requests[0].bcc, vec!["blind@example.com"]);
        let parsed = crate::mime::parse_message(&requests[0].mime).expect("mime parses");
        assert_eq!(parsed.to, vec!["bob@example.com"]);
        assert_eq!(parsed.cc, vec!["cc@example.com"]);
        assert_eq!(parsed.subject, "Hello");
        // Graph reads the recipient list from the MIME headers, so the blind
        // recipient MUST be present there (frozen legacy behaviour:
        // `dispatch.test.ts` — "Graph 路径保留 Bcc 头（服务端靠 MIME 头投递盲抄）").
        let mime = String::from_utf8_lossy(&requests[0].mime);
        assert_eq!(
            mime.to_ascii_lowercase().matches("bcc:").count(),
            1,
            "Graph MIME must carry exactly one Bcc header: {mime}"
        );
        assert!(
            mime.contains("Bcc: blind@example.com"),
            "the blind recipient must be in the Graph MIME envelope: {mime}"
        );

        let calls = mirror.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].from_email, "ann@example.com");
        assert_eq!(calls[0].to, vec!["bob@example.com"]);
        assert_eq!(calls[0].cc, vec!["cc@example.com"]);
        assert!(!calls[0].body_text.contains("blind@example.com"));
        assert!(
            !calls[0].headers.contains_key("bcc"),
            "the local mirror must never store blind recipients"
        );
        assert_eq!(calls[0].uid, message_id);
    }

    #[test]
    fn graph_failure_is_typed_and_does_not_mirror() {
        let source = FakeSource::new(MailProvider::Graph);
        let source = source.graph_reply(Reply::ok(SendResult::failed(
            SendTransport::Graph,
            SentCopyState::None,
            "graph exploded",
            MailError::network("graph down"),
        )));
        let mirror = FakeMirror::ok();
        let outcome = block_on(dispatch_send(input(
            account(MailProvider::Graph),
            source,
            mirror.clone(),
            None,
        )));
        assert!(!outcome.result.is_ok());
        assert_eq!(outcome.email_id, None);
        assert!(outcome.message_id.is_some());
        assert!(mirror.calls().is_empty());
    }

    #[test]
    fn ews_routes_to_the_ews_port_only() {
        let source = FakeSource::new(MailProvider::Ews);
        let source = source.ews_reply(Reply::ok(SendResult::sent(
            SendTransport::Ews,
            Some("ews-id".to_owned()),
            SentCopyState::Server,
            "ews sent",
        )));
        let mirror = FakeMirror::ok();
        let outcome = block_on(dispatch_send(input(
            account(MailProvider::Ews),
            source.clone(),
            mirror.clone(),
            None,
        )));
        assert!(outcome.result.is_ok());
        assert_eq!(outcome.result.transport(), SendTransport::Ews);
        assert_eq!(source.ews_requests.lock().expect("ews").len(), 1);
        assert!(source.graph_requests.lock().expect("graph").is_empty());
        let ews = source.ews_requests.lock().expect("ews");
        assert!(
            String::from_utf8_lossy(&ews[0].mime).contains("Bcc: blind@example.com"),
            "EWS CreateItem takes recipients from the MIME headers and keeps Bcc"
        );
        assert_eq!(mirror.calls().len(), 1);
    }

    #[test]
    fn smtp_dispatch_returns_the_existing_mirror_id_after_deduplication() {
        let smtp = FakeSmtp::ok();
        let mirror = FakeMirror::existing("existing-sent-row");
        let outcome = block_on(dispatch_send(input(
            account(MailProvider::Pop3),
            FakeSource::new(MailProvider::Pop3),
            mirror.clone(),
            Some(smtp.clone()),
        )));

        assert!(outcome.result.is_ok());
        assert_eq!(outcome.result.saved_to_sent(), SentCopyState::Local);
        assert_eq!(outcome.email_id.as_deref(), Some("existing-sent-row"));
        assert_eq!(smtp.envelopes().len(), 1);
        assert_eq!(mirror.calls().len(), 1);
    }

    #[test]
    fn smtp_appends_to_imap_and_reports_the_server_copy() {
        let source = FakeSource::new(MailProvider::Imap);
        let source = source.append_reply(Reply::ok(SendResult::sent(
            SendTransport::Imap,
            Some("server-id".to_owned()),
            SentCopyState::Server,
            "appended",
        )));
        let mirror = FakeMirror::ok();
        let smtp = FakeSmtp::ok();
        let outcome = block_on(dispatch_send(input(
            account(MailProvider::Imap),
            source.clone(),
            mirror.clone(),
            Some(smtp.clone()),
        )));

        assert!(outcome.result.is_ok());
        assert_eq!(outcome.result.transport(), SendTransport::Smtp);
        assert_eq!(outcome.result.saved_to_sent(), SentCopyState::Server);
        assert!(outcome.result.detail().contains("服务器「已发送」已写入"));
        assert!(outcome.email_id.is_some());

        let envelopes = smtp.envelopes();
        assert_eq!(envelopes.len(), 1);
        assert_eq!(envelopes[0].from, "ann@example.com");
        assert_eq!(
            envelopes[0].recipients,
            vec!["bob@example.com", "cc@example.com", "blind@example.com"]
        );
        let data = String::from_utf8_lossy(&envelopes[0].message);
        assert!(data.contains("Subject: Hello"));
        // SMTP DATA is the only channel that hands the MIME straight to a relay:
        // Bcc stays in the envelope RCPT list and must not be a header.
        assert!(
            !data.to_ascii_lowercase().contains("bcc:"),
            "SMTP DATA must not carry a Bcc header"
        );
        assert!(!data.contains("blind@example.com"));

        let appends = source.append_requests.lock().expect("appends");
        assert_eq!(appends.len(), 1);
        assert_eq!(appends[0].from, "ann@example.com");
        assert_eq!(appends[0].mime, envelopes[0].message);
        assert_eq!(mirror.calls().len(), 1);
    }

    #[test]
    fn imap_append_failure_keeps_the_local_copy_and_warns() {
        let source = FakeSource::new(MailProvider::Imap);
        let source = source.append_reply(Reply::ok(SendResult::failed(
            SendTransport::Imap,
            SentCopyState::Local,
            "append failed",
            MailError::protocol("append failed"),
        )));
        let mirror = FakeMirror::ok();
        let outcome = block_on(dispatch_send(input(
            account(MailProvider::Imap),
            source,
            mirror.clone(),
            Some(FakeSmtp::ok()),
        )));
        assert!(outcome.result.is_ok());
        assert_eq!(outcome.result.saved_to_sent(), SentCopyState::Local);
        assert!(outcome.result.detail().contains("服务器「已发送」写入失败"));
        assert!(outcome.result.detail().contains("本地「已发送」保留副本"));
        assert!(outcome.email_id.is_some());
        assert_eq!(mirror.calls().len(), 1);
    }

    #[test]
    fn imap_append_error_keeps_the_local_copy_and_warns() {
        let source = FakeSource::new(MailProvider::Imap);
        let source = source.append_reply(Reply::err(MailError::network("append reset")));
        let mirror = FakeMirror::ok();
        let outcome = block_on(dispatch_send(input(
            account(MailProvider::Imap),
            source,
            mirror,
            Some(FakeSmtp::ok()),
        )));
        assert!(outcome.result.is_ok());
        assert_eq!(outcome.result.saved_to_sent(), SentCopyState::Local);
        assert!(outcome.result.detail().contains("append reset"));
    }

    #[test]
    fn pop3_sends_via_smtp_and_keeps_only_the_local_copy() {
        let source = FakeSource::new(MailProvider::Pop3);
        let mirror = FakeMirror::ok();
        let smtp = FakeSmtp::ok();
        let outcome = block_on(dispatch_send(input(
            account(MailProvider::Pop3),
            source.clone(),
            mirror.clone(),
            Some(smtp),
        )));
        assert!(outcome.result.is_ok());
        assert_eq!(outcome.result.transport(), SendTransport::Smtp);
        assert_eq!(outcome.result.saved_to_sent(), SentCopyState::Local);
        assert!(outcome.result.detail().contains("POP3 账号只在本地"));
        assert!(outcome.email_id.is_some());
        assert!(
            source.append_requests.lock().expect("appends").is_empty(),
            "POP3 has no server Sent folder"
        );
        assert_eq!(mirror.calls().len(), 1);
    }

    #[test]
    fn mirror_failure_does_not_change_the_sent_fact() {
        let source = FakeSource::new(MailProvider::Pop3);
        let mirror = FakeMirror::failing(MailError::protocol("disk full"));
        let outcome = block_on(dispatch_send(input(
            account(MailProvider::Pop3),
            source,
            mirror,
            Some(FakeSmtp::ok()),
        )));
        assert!(outcome.result.is_ok());
        assert_eq!(outcome.result.saved_to_sent(), SentCopyState::None);
        assert!(
            outcome
                .result
                .detail()
                .contains("本地「已发送」镜像写入失败")
        );
        assert_eq!(outcome.email_id, None);
    }

    #[test]
    fn smtp_submission_failure_is_a_typed_value() {
        let source = FakeSource::new(MailProvider::Imap);
        let mirror = FakeMirror::ok();
        let smtp = FakeSmtp::failing(MailError::auth("bad credentials"));
        let outcome = block_on(dispatch_send(input(
            account(MailProvider::Imap),
            source.clone(),
            mirror.clone(),
            Some(smtp),
        )));
        assert!(!outcome.result.is_ok());
        assert_eq!(
            outcome.result.error().expect("error").code(),
            crate::errors::MailErrorCode::Auth
        );
        assert!(outcome.email_id.is_none());
        assert!(mirror.calls().is_empty());
        assert!(source.append_requests.lock().expect("appends").is_empty());
    }

    #[test]
    fn pop3_never_appends_and_keeps_only_the_local_copy() {
        let source = FakeSource::new(MailProvider::Pop3);
        let mirror = FakeMirror::ok();
        let outcome = block_on(dispatch_send(input(
            account(MailProvider::Pop3),
            source.clone(),
            mirror.clone(),
            Some(FakeSmtp::ok()),
        )));
        assert!(outcome.result.is_ok());
        assert_eq!(outcome.result.saved_to_sent(), SentCopyState::Local);
        assert!(outcome.result.detail().contains("POP3"));
        assert!(source.append_requests.lock().expect("appends").is_empty());
        assert_eq!(mirror.calls().len(), 1);
    }

    #[test]
    fn reply_headers_reach_the_wire_and_the_mirror() {
        let source = FakeSource::new(MailProvider::Graph);
        let source = source.graph_reply(Reply::ok(sent_graph(None, "sent")));
        let mirror = FakeMirror::ok();
        let mut dispatch_input = input(
            account(MailProvider::Graph),
            source.clone(),
            mirror.clone(),
            None,
        );
        dispatch_input.in_reply_to = Some("parent@example.com".to_owned());
        dispatch_input.references = vec!["root@example.com".to_owned()];
        dispatch_input.thread_id = Some("thread-1".to_owned());
        let outcome = block_on(dispatch_send(dispatch_input));
        assert!(outcome.result.is_ok());

        let requests = source.graph_requests.lock().expect("graph requests");
        let mime = String::from_utf8_lossy(&requests[0].mime);
        assert!(mime.contains("In-Reply-To: <parent@example.com>"));
        assert!(mime.contains("References: <root@example.com>"));
        let calls = mirror.calls();
        assert_eq!(
            calls[0].headers.get("in-reply-to").map(String::as_str),
            Some("<parent@example.com>")
        );
        assert_eq!(
            calls[0].headers.get("references").map(String::as_str),
            Some("<root@example.com>")
        );
        assert_eq!(calls[0].thread_id.as_deref(), Some("thread-1"));
    }

    #[test]
    fn invalid_threading_id_fails_before_any_send() {
        let source = FakeSource::new(MailProvider::Graph);
        let source = source.graph_reply(Reply::ok(sent_graph(None, "sent")));
        let mirror = FakeMirror::ok();
        let mut dispatch_input = input(
            account(MailProvider::Graph),
            source.clone(),
            mirror.clone(),
            None,
        );
        dispatch_input.in_reply_to = Some("bad\nid".to_owned());
        let outcome = block_on(dispatch_send(dispatch_input));
        assert!(!outcome.result.is_ok());
        assert!(outcome.result.detail().contains("In-Reply-To"));
        assert!(mirror.calls().is_empty());
        assert!(source.graph_requests.lock().expect("graph").is_empty());
    }

    #[test]
    fn from_is_forced_to_the_account_and_display_name_is_applied() {
        let source = FakeSource::new(MailProvider::Graph);
        let source = source.graph_reply(Reply::ok(sent_graph(None, "sent")));
        let mirror = FakeMirror::ok();
        let outcome = block_on(dispatch_send(input(
            account_with_display_name(MailProvider::Graph),
            source,
            mirror.clone(),
            None,
        )));
        assert!(outcome.result.is_ok());
        let calls = mirror.calls();
        assert_eq!(calls[0].from_email, "ann@example.com");
        assert_eq!(calls[0].from_name.as_deref(), Some("张三"));
    }

    #[test]
    fn outbox_backoff_is_thirty_seconds_doubling_to_the_cap() {
        assert_eq!(outbox_backoff_ms(0), OUTBOX_MIN_BACKOFF_MS);
        assert_eq!(outbox_backoff_ms(1), OUTBOX_MIN_BACKOFF_MS);
        assert_eq!(outbox_backoff_ms(2), OUTBOX_MIN_BACKOFF_MS * 2);
        assert_eq!(outbox_backoff_ms(3), OUTBOX_MIN_BACKOFF_MS * 4);
        assert_eq!(outbox_backoff_ms(100), OUTBOX_MAX_BACKOFF_MS);
    }

    #[test]
    fn outbox_failure_policy_separates_retryable_from_parked() {
        let retryable = MailError::network("temporary");
        assert_eq!(
            outbox_failure_disposition(&retryable, 2),
            OutboxFailureDisposition::Retry {
                delay_ms: OUTBOX_MIN_BACKOFF_MS * 2
            }
        );
        let permanent = MailError::auth("bad password");
        assert_eq!(
            outbox_failure_disposition(&permanent, 9),
            OutboxFailureDisposition::Park {
                delay_ms: OUTBOX_PARKED_RETRY_MS
            }
        );
    }

    #[test]
    fn outbox_claim_and_restart_recovery_match_the_store_state_machine() {
        assert!(outbox_claimable(OutboxStatus::Queued));
        assert!(outbox_claimable(OutboxStatus::Failed));
        assert!(!outbox_claimable(OutboxStatus::Sending));
        assert!(!outbox_claimable(OutboxStatus::Sent));
        assert_eq!(
            outbox_claimed(OutboxStatus::Queued),
            Some(OutboxStatus::Sending)
        );
        assert_eq!(outbox_claimed(OutboxStatus::Sent), None);
        assert_eq!(outbox_recover(OutboxStatus::Sending), OutboxStatus::Queued);
        assert_eq!(outbox_recover(OutboxStatus::Queued), OutboxStatus::Queued);
        assert_eq!(outbox_recover(OutboxStatus::Failed), OutboxStatus::Failed);
        assert_eq!(outbox_recover(OutboxStatus::Sent), OutboxStatus::Sent);
        assert_eq!(outbox_sent(), OutboxStatus::Sent);
        assert_eq!(outbox_failed(), OutboxStatus::Failed);
    }
}
