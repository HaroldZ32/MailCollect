//! Send endpoint and the direct-delivery pipeline (API contract §8.4, AC-M1-09).
//!
//! `POST /api/send` is the single entry point for compose, reply and forward.
//! The frozen contract splits its outcomes three ways, and the code follows it
//! literally:
//!
//! * **delivered** → `{status:"sent", outboxId:<audit row>, emailId, error:null}`
//!   plus one `send` (`sent`) event; the draft is deleted. The audit row is
//!   written synchronously (`enqueue` → `mark_sent`) so the worker can never
//!   claim and re-deliver it;
//! * **retryable failure** (network, rate limit) → the message is queued
//!   (`status:"queued"`), one `send` (`queued`) event, the draft is deleted;
//! * **non-retryable failure** (auth, protocol, configuration) → a `failed`
//!   outbox row is parked with the redacted reason, one `send` (`failed`) event,
//!   and the request answers the error envelope: 401 for auth, 502 otherwise.
//!
//! `queueOnly:true` skips delivery entirely. Nothing is sent twice: the
//! idempotency ledger (`(accountId, idempotencyKey ?? draftId)`, process-local,
//! 10-minute TTL, 200 entries) reuses a previous sent/queued result or re-queues
//! the same outbox row; a changed message reuses a never-delivered row and is
//! refused when the old row is already sent or sending (§10 D4).
//!
//! The account's text signature is appended at dispatch time only
//! (`includeSignature` defaults to true); drafts and outbox rows keep the
//! original snapshot, and the signature is never appended twice.
//!
//! Secrets: the inbound credential and the dedicated SMTP/EWS password are
//! decrypted for the duration of one dispatch and never logged; every outbound
//! text is passed through `mc_mail::errors::redact` with both values. The
//! dedicated SMTP password wins for delivery, falling back to the inbound
//! secret (the SMTP client reads its password from the account record).

use jiff::Timestamp;
use std::collections::VecDeque;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use axum::extract::State;
use axum::routing::post;
use axum::{Json, Router};

use mc_mail::account::MailAccount;
use mc_mail::dispatch::{DispatchSendInput, OUTBOX_PARKED_RETRY_MS};
use mc_mail::errors::{MailError, MailErrorCode, redact};
use mc_mail::mime_build::{OutgoingAttachment, OutgoingMessage as MimeMessage};
use mc_mail::sent_mirror::{SentMirrorPort, SentMirrorRecord, sent_mirror_uid};
use mc_mail::types::RawEmail as MirrorEmail;
use mc_mail::types::{MailSource, SendResult};
use mc_shared::api::{SendMessageInput, SendMessageResponse, SendStatus};
use mc_shared::domain::{
    Account, ComposeMode, Folder, FolderRole, OutboxItem, OutboxStatus, OutgoingMessage,
};
use mc_shared::error::ApiErrorCode;
use mc_shared::events::{SendEventData, ServerEvent};
use mc_store::crypto::SecretKey;
#[cfg(test)]
use mc_store::db::Db;
use mc_store::repos::{accounts, drafts, folders, mail, outbox};

use crate::error::{ApiError, ApiJson};
use crate::routes::accounts::{mail_account, source_for_account};
use crate::state::AppState;

/// Idempotency entries live this long (§8.4).
const LEDGER_TTL: Duration = Duration::from_secs(10 * 60);

/// Upper bound on remembered idempotency keys.
const LEDGER_MAX: usize = 200;

/// Send sub-router.
pub fn router() -> Router<AppState> {
    Router::new().route("/api/send", post(send_message))
}

/// The reply/forward context derived from the local parent message.
#[derive(Debug, Clone, Default)]
struct ReplyContext {
    in_reply_to: Option<String>,
    references: Vec<String>,
    thread_id: Option<String>,
}

#[derive(Debug, Clone)]
struct LedgerEntry {
    status: SendStatus,
    outbox_id: Option<String>,
    email_id: Option<String>,
    message_json: String,
    at: Instant,
}

static LEDGER: OnceLock<Mutex<VecDeque<(String, LedgerEntry)>>> = OnceLock::new();
static SEND_KEYS: [tokio::sync::Mutex<()>; 64] = [const { tokio::sync::Mutex::const_new(()) }; 64];

async fn lock_send_key(key: &str) -> tokio::sync::MutexGuard<'static, ()> {
    let mut hasher = DefaultHasher::new();
    key.hash(&mut hasher);
    let index = usize::try_from(hasher.finish() % 64).unwrap_or(0);
    SEND_KEYS[index].lock().await
}

fn ledger() -> MutexGuard<'static, VecDeque<(String, LedgerEntry)>> {
    LEDGER
        .get_or_init(|| Mutex::new(VecDeque::new()))
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

fn prune_ledger(entries: &mut VecDeque<(String, LedgerEntry)>) {
    let now = Instant::now();
    entries.retain(|(_, entry)| now.duration_since(entry.at) <= LEDGER_TTL);
    while entries.len() > LEDGER_MAX {
        entries.pop_front();
    }
}

fn ledger_get(key: &str) -> Option<LedgerEntry> {
    let mut entries = ledger();
    prune_ledger(&mut entries);
    entries
        .iter()
        .find(|(stored, _)| stored == key)
        .map(|(_, entry)| entry.clone())
}

fn ledger_remember(key: Option<&str>, entry: LedgerEntry) {
    let Some(key) = key else {
        return;
    };
    let mut entries = ledger();
    entries.retain(|(stored, _)| stored != key);
    entries.push_back((key.to_owned(), entry));
    prune_ledger(&mut entries);
}

fn ledger_forget(key: &str) {
    let mut entries = ledger();
    entries.retain(|(stored, _)| stored != key);
}

/// Current UTC time in the store's timestamp format.
pub(crate) fn now_iso() -> String {
    format!("{:.3}", Timestamp::now())
}

fn internal_error() -> ApiError {
    ApiError::new(ApiErrorCode::Internal, "服务端内部错误")
}

/// Loads one account or answers 404 (shared with the draft/outbox routes).
pub(crate) fn require_account(state: &AppState, account_id: &str) -> Result<Account, ApiError> {
    let account = state
        .db
        .read(|conn| accounts::get(conn, account_id))
        .map_err(ApiError::from)?
        .map(|record| record.account);
    account.ok_or_else(|| ApiError::new(ApiErrorCode::NotFound, "账号不存在"))
}

/// §8.1 recipient/field normalisation: trim every address and drop the empty
/// ones, turn an empty `replyToEmailId` into `null`.
pub(crate) fn normalize_message(message: &mut OutgoingMessage) {
    for list in [&mut message.to, &mut message.cc, &mut message.bcc] {
        list.retain_mut(|address| {
            let trimmed = address.trim();
            if trimmed.is_empty() {
                false
            } else {
                *address = trimmed.to_owned();
                true
            }
        });
    }
    if let Some(reply_to) = message.reply_to_email_id.as_mut() {
        let trimmed = reply_to.trim();
        if trimmed.is_empty() {
            message.reply_to_email_id = None;
        } else {
            *reply_to = trimmed.to_owned();
        }
    }
}

/// §8.1 send-time narrowing: at least one recipient, each address containing
/// `@`, and no CR/LF that could smuggle a header.
pub(crate) fn validate_for_send(message: &OutgoingMessage) -> Result<(), ApiError> {
    let recipients = message.to.iter().chain(&message.cc).chain(&message.bcc);
    let mut count = 0;
    for address in recipients {
        count += 1;
        if !address.contains('@') {
            return Err(ApiError::new(
                ApiErrorCode::InvalidInput,
                format!("收件人地址不合法：{address}"),
            ));
        }
        if address.contains(['\r', '\n']) {
            return Err(ApiError::new(
                ApiErrorCode::InvalidInput,
                "地址不能包含换行",
            ));
        }
    }
    if count == 0 {
        return Err(ApiError::new(
            ApiErrorCode::InvalidInput,
            "To/Cc/Bcc 至少需要一个收件人",
        ));
    }
    Ok(())
}

/// Publishes one `send` SSE event for an outbox row.
pub(crate) fn announce(
    state: &AppState,
    item: &OutboxItem,
    email_id: Option<String>,
    error: Option<String>,
) {
    state.events.publish(ServerEvent::Send(SendEventData {
        outbox_id: item.id.clone(),
        account_id: item.account_id.clone(),
        status: item.status,
        email_id,
        error,
    }));
}

/// The `queued` response shape.
pub(crate) fn queued_response(item: &OutboxItem) -> SendMessageResponse {
    SendMessageResponse {
        status: SendStatus::Queued,
        outbox_id: Some(item.id.clone()),
        email_id: None,
        error: None,
    }
}

/// Queues one snapshot (`POST /api/outbox` and the queue paths of `/api/send`).
pub(crate) fn enqueue_message(
    state: &AppState,
    account_id: &str,
    message: &OutgoingMessage,
) -> Result<OutboxItem, ApiError> {
    let account = require_account(state, account_id)?;
    let mut selected = message.clone();
    let _protection = super::keys::send::resolve(state, &account, &mut selected)?;
    state
        .db
        .transaction(|tx| outbox::enqueue(tx, account_id, &selected))
        .map_err(ApiError::from)
}

/// Deletes one draft, ignoring the "already gone" case.
fn delete_draft(state: &AppState, draft_id: Option<&str>) -> Result<(), ApiError> {
    let Some(draft_id) = draft_id else {
        return Ok(());
    };
    state
        .db
        .transaction(|tx| drafts::delete(tx, draft_id))
        .map_err(ApiError::from)?;
    Ok(())
}

/// Compose the signature for the selected account without changing the stored body.
fn prepare_outgoing(account: &Account, message: &OutgoingMessage) -> OutgoingMessage {
    let plain = account
        .config
        .get("signature")
        .map(String::as_str)
        .or_else(|| {
            account
                .send
                .as_ref()
                .and_then(|send| send.signature.as_deref())
        });
    let html = account
        .config
        .get(mc_shared::compose::SIGNATURE_HTML_KEY)
        .map(String::as_str);
    mc_shared::compose::with_signature(message, plain, html)
}

/// Resolves the parent message for reply/forward (404 when it is gone).
fn reply_context(state: &AppState, message: &OutgoingMessage) -> Result<ReplyContext, ApiError> {
    if message.mode == ComposeMode::New {
        return Ok(ReplyContext::default());
    }
    let Some(reply_to) = message.reply_to_email_id.as_deref() else {
        return Ok(ReplyContext::default());
    };
    let parent = state
        .db
        .read(|conn| mail::get(conn, reply_to))
        .map_err(ApiError::from)?;
    let Some(parent) = parent else {
        return Err(ApiError::new(
            ApiErrorCode::NotFound,
            "被回复/转发的邮件不存在",
        ));
    };
    let mut references = parent.references.clone();
    if !parent.message_id.is_empty() {
        references.push(parent.message_id.clone());
    }
    Ok(ReplyContext {
        in_reply_to: (!parent.message_id.is_empty()).then_some(parent.message_id),
        references,
        thread_id: parent.thread_id,
    })
}

/// `POST /api/send`.
async fn send_message(
    State(state): State<AppState>,
    ApiJson(input): ApiJson<SendMessageInput>,
) -> Result<Json<SendMessageResponse>, ApiError> {
    Ok(Json(deliver(&state, input).await?))
}

async fn deliver(
    state: &AppState,
    input: SendMessageInput,
) -> Result<SendMessageResponse, ApiError> {
    let mut message = input.message;
    normalize_message(&mut message);
    validate_for_send(&message)?;
    let account_id = input.account_id.trim().to_owned();
    if account_id.is_empty() {
        return Err(ApiError::new(ApiErrorCode::InvalidInput, "accountId 必填"));
    }
    let account = require_account(state, &account_id)?;
    let reply = reply_context(state, &message)?;

    let draft_id = input
        .draft_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let idempotency = input
        .idempotency_key
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or(draft_id);
    let key = idempotency.map(|idempotency| format!("{account_id}::{idempotency}"));
    let _request = match key.as_deref() {
        Some(key) => Some(lock_send_key(key).await),
        None => None,
    };
    let message_json = serde_json::to_string(&message).map_err(|_| internal_error())?;

    if let Some(key) = key.as_deref()
        && let Some(response) = resume_ledger(state, key, &message_json, draft_id)?
    {
        return Ok(response);
    }

    let mut queued_snapshot = message.clone();
    drop(super::keys::send::resolve(
        state,
        &account,
        &mut queued_snapshot,
    )?);
    let queue = || -> Result<SendMessageResponse, ApiError> {
        let _transition = state
            .outbox_transition
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let item = state
            .db
            .transaction(|tx| {
                let item = outbox::enqueue(tx, &account_id, &queued_snapshot)?;
                if let Some(draft_id) = draft_id {
                    drafts::delete(tx, draft_id)?;
                }
                Ok(item)
            })
            .map_err(ApiError::from)?;
        announce(state, &item, None, None);
        ledger_remember(
            key.as_deref(),
            LedgerEntry {
                status: SendStatus::Queued,
                outbox_id: Some(item.id.clone()),
                email_id: None,
                message_json: message_json.clone(),
                at: Instant::now(),
            },
        );
        state.outbox_ready.notify_one();
        Ok(queued_response(&item))
    };

    if input.queue_only.unwrap_or(false) {
        return queue();
    }

    // Delivery needs both credentials and an adapter; a construction failure
    // happened before any delivery, so it is an error envelope without an
    // outbox row (the reference behaviour).
    let (source, mail_account, secrets) = match prepare_delivery(state, &account) {
        Ok(prepared) => prepared,
        Err(error) => return Err(error),
    };
    let outcome = dispatch_message(
        state,
        &account,
        &queued_snapshot,
        reply,
        source,
        mail_account,
        None,
    )
    .await?;

    match outcome.result {
        SendResult::Sent { .. } => {
            // The audit row exists for the outbox UI; enqueue+mark_sent happen
            // in one transaction so the worker can never claim it.
            let audit = state
                .db
                .transaction(|tx| {
                    let item = outbox::enqueue(tx, &account_id, &queued_snapshot)?;
                    let sent = outbox::mark_sent(tx, &item.id, &now_iso())?;
                    if let Some(draft_id) = draft_id {
                        drafts::delete(tx, draft_id)?;
                    }
                    Ok(sent)
                })
                .map_err(ApiError::from)?;
            announce(state, &audit, outcome.email_id.clone(), None);
            ledger_remember(
                key.as_deref(),
                LedgerEntry {
                    status: SendStatus::Sent,
                    outbox_id: Some(audit.id.clone()),
                    email_id: outcome.email_id.clone(),
                    message_json: message_json.clone(),
                    at: Instant::now(),
                },
            );
            Ok(SendMessageResponse {
                status: SendStatus::Sent,
                outbox_id: Some(audit.id),
                email_id: outcome.email_id,
                error: None,
            })
        }
        SendResult::Failed { error, .. } => {
            let detail = redact(error.message(), &secret_refs(&secrets));
            if error.retryable() {
                return queue();
            }
            // Non-retryable: park the row so the user can inspect and retry.
            let parked = state
                .db
                .transaction(|tx| {
                    let item = outbox::enqueue(tx, &account_id, &queued_snapshot)?;
                    outbox::mark_failed(
                        tx,
                        &item.id,
                        &detail,
                        Some(OUTBOX_PARKED_RETRY_MS),
                        &now_iso(),
                    )
                })
                .map_err(ApiError::from)?;
            announce(state, &parked, None, Some(detail.clone()));
            ledger_remember(
                key.as_deref(),
                LedgerEntry {
                    status: SendStatus::Failed,
                    outbox_id: Some(parked.id.clone()),
                    email_id: None,
                    message_json,
                    at: Instant::now(),
                },
            );
            Err(send_failure(&error, &secrets))
        }
    }
}

async fn dispatch_message(
    state: &AppState,
    account: &Account,
    message: &OutgoingMessage,
    reply: ReplyContext,
    source: std::sync::Arc<dyn MailSource>,
    mail_account: MailAccount,
    outbox_id: Option<&str>,
) -> Result<mc_mail::dispatch::DispatchOutcome, ApiError> {
    let signed = prepare_outgoing(account, message);
    let message = to_mime_message(account, &signed)?;
    let mirror = std::sync::Arc::new(StoreSentMirror {
        state: state.clone(),
        account_id: account.id.clone(),
        outbox_id: outbox_id.map(str::to_owned),
    });
    let mut selected = signed;
    let protection = super::keys::send::resolve(state, account, &mut selected)?;
    Ok(mc_mail::dispatch::dispatch_with(
        DispatchSendInput {
            account: mail_account,
            source,
            mirror,
            message,
            in_reply_to: reply.in_reply_to,
            references: reply.references,
            thread_id: reply.thread_id,
            sent_folder_id: None,
            smtp: None,
            sent_at: None,
        },
        protection,
    )
    .await)
}

pub(crate) async fn deliver_queued(
    state: &AppState,
    item: &OutboxItem,
) -> Result<Option<String>, DeliveryFailure> {
    let account = require_account(state, &item.account_id).map_err(DeliveryFailure::setup)?;
    let (source, mail_account, secrets) =
        prepare_delivery(state, &account).map_err(DeliveryFailure::setup)?;
    let reply = match reply_context(state, &item.message) {
        Ok(reply) => reply,
        Err(error) if error.code() == ApiErrorCode::NotFound => ReplyContext::default(),
        Err(error) => return Err(DeliveryFailure::setup(error)),
    };
    let outcome = dispatch_message(
        state,
        &account,
        &item.message,
        reply,
        source,
        mail_account,
        Some(&item.id),
    )
    .await
    .map_err(DeliveryFailure::setup)?;
    match outcome.result {
        SendResult::Sent { .. } => Ok(outcome.email_id),
        SendResult::Failed { error, .. } => Err(DeliveryFailure {
            message: redact(error.message(), &secret_refs(&secrets)),
            retryable: error.retryable(),
        }),
    }
}

pub(crate) struct DeliveryFailure {
    pub message: String,
    pub retryable: bool,
}

impl DeliveryFailure {
    fn setup(error: ApiError) -> Self {
        Self {
            message: "无法准备邮件投递，请检查账号或邮件设置".to_owned(),
            retryable: error.code() == ApiErrorCode::Internal,
        }
    }
}

pub(crate) fn remember_delivery(id: &str, email_id: Option<String>) {
    let mut ledger = ledger();
    for (_, entry) in ledger
        .iter_mut()
        .filter(|(_, entry)| entry.outbox_id.as_deref() == Some(id))
    {
        entry.status = SendStatus::Sent;
        entry.email_id.clone_from(&email_id);
    }
}

/// Replays a request that carries a key we have already seen (§10 D4).
///
/// `Ok(Some(response))` answers without delivering; `Ok(None)` means "continue
/// as a fresh send" (the stale entry was dropped).
fn resume_ledger(
    state: &AppState,
    key: &str,
    message_json: &str,
    draft_id: Option<&str>,
) -> Result<Option<SendMessageResponse>, ApiError> {
    let _transition = state
        .outbox_transition
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let Some(entry) = ledger_get(key) else {
        return Ok(None);
    };
    let item = match entry.outbox_id.as_deref() {
        Some(id) => state
            .db
            .read(|conn| outbox::get(conn, id))
            .map_err(ApiError::from)?,
        None => None,
    };
    if entry.message_json != message_json {
        if let Some(item) = &item {
            match item.status {
                OutboxStatus::Sent => {
                    return Err(ApiError::new(
                        ApiErrorCode::InvalidInput,
                        "上一封邮件已由后台发送完成；请新建一封再发送修改后的内容",
                    ));
                }
                OutboxStatus::Sending => {
                    return Err(ApiError::new(
                        ApiErrorCode::UpstreamError,
                        "上一封正在发送中，请稍后重试",
                    ));
                }
                OutboxStatus::Queued | OutboxStatus::Failed => {
                    state
                        .db
                        .transaction(|tx| outbox::delete(tx, &item.id))
                        .map_err(ApiError::from)?;
                }
            }
        }
        ledger_forget(key);
        return Ok(None);
    }

    if entry.status == SendStatus::Sent {
        return Ok(Some(SendMessageResponse {
            status: SendStatus::Sent,
            outbox_id: item.map(|item| item.id),
            email_id: entry.email_id.clone(),
            error: None,
        }));
    }

    if let Some(item) = item {
        if item.status == OutboxStatus::Sent {
            return Ok(Some(SendMessageResponse {
                status: SendStatus::Sent,
                outbox_id: Some(item.id.clone()),
                email_id: entry.email_id.clone(),
                error: None,
            }));
        }
        let item = if item.status == OutboxStatus::Sending {
            item
        } else {
            let queued = state
                .db
                .transaction(|tx| outbox::retry(tx, &item.id, &now_iso()))?;
            announce(state, &queued, None, None);
            state.outbox_ready.notify_one();
            queued
        };
        delete_draft(state, draft_id)?;
        ledger_remember(
            Some(key),
            LedgerEntry {
                status: SendStatus::Queued,
                outbox_id: Some(item.id.clone()),
                email_id: None,
                message_json: message_json.to_owned(),
                at: Instant::now(),
            },
        );
        return Ok(Some(queued_response(&item)));
    }

    // The outbox row was deleted by the user: the key is free again.
    ledger_forget(key);
    Ok(None)
}

/// Adapter, account record and the secrets to scrub, for one delivery.
type DeliverySetup = (std::sync::Arc<dyn MailSource>, MailAccount, Vec<String>);

/// Loads the adapter and credentials for one delivery.
fn prepare_delivery(state: &AppState, account: &Account) -> Result<DeliverySetup, ApiError> {
    let key = SecretKey::load_or_create(&state.data_dir).map_err(|error| {
        tracing::error!(error = %error, "cannot load the account secret key");
        internal_error()
    })?;
    let inbound = state
        .db
        .read(|conn| accounts::get_with_secret(conn, &key, &account.id))
        .map_err(ApiError::from)?
        .map(|(_, secret)| secret);
    let Some(inbound) = inbound else {
        return Err(ApiError::new(
            ApiErrorCode::UpstreamError,
            "账号凭据不可用，请重新登录",
        ));
    };
    let smtp_password = state
        .db
        .read(|conn| accounts::get_with_smtp_secret(conn, &key, &account.id))
        .map_err(ApiError::from)?
        .map(|(_, password)| password)
        .unwrap_or_default();
    // The SMTP client reads its password from the account record: the dedicated
    // outbound password wins, an empty one falls back to the inbound secret.
    let delivery_secret = if smtp_password.is_empty() {
        inbound.clone()
    } else {
        smtp_password
    };
    let source = source_for_account(state, &account.id).map_err(|error| {
        tracing::warn!(status = %error.status(), "cannot build the sending adapter");
        match error.code() {
            ApiErrorCode::Unauthorized => {
                ApiError::new(ApiErrorCode::Unauthorized, "账号凭据已失效，请重新登录")
            }
            _ => ApiError::new(ApiErrorCode::UpstreamError, "邮件通道不可用"),
        }
    })?;
    let mut secrets = vec![inbound];
    secrets.push(delivery_secret.clone());
    Ok((source, mail_account(account, &delivery_secret), secrets))
}

/// Maps a delivery failure onto the frozen error envelope (§8.4).
fn send_failure(error: &MailError, secrets: &[String]) -> ApiError {
    let text = format!("发送失败：{}", error.message());
    let message = redact(&text, &secret_refs(secrets));
    match error.code() {
        MailErrorCode::Auth => ApiError::new(ApiErrorCode::Unauthorized, message),
        _ => ApiError::new(ApiErrorCode::UpstreamError, message),
    }
}

/// Borrow the secrets the redactor needs.
fn secret_refs(secrets: &[String]) -> Vec<&str> {
    secrets.iter().map(String::as_str).collect()
}

/// Converts the wire message into the MIME builder's shape (raw attachment
/// bytes, `From` fixed to the account address).
fn to_mime_message(account: &Account, message: &OutgoingMessage) -> Result<MimeMessage, ApiError> {
    let mut attachments = Vec::with_capacity(message.attachments.len());
    for attachment in &message.attachments {
        attachments.push(OutgoingAttachment {
            filename: attachment.filename.clone(),
            mime_type: attachment.mime_type.clone(),
            data: decode_base64(&attachment.data_base64)?,
        });
    }
    Ok(MimeMessage {
        from: account.email.clone(),
        from_name: account
            .send
            .as_ref()
            .and_then(|send| send.display_name.clone()),
        to: message.to.clone(),
        cc: message.cc.clone(),
        bcc: message.bcc.clone(),
        subject: message.subject.clone(),
        text_body: message.body_text.clone(),
        html_body: message.body_html.clone(),
        attachments,
    })
}

/// Strict standard-alphabet base64 decoder.
///
/// `base64` is not a direct dependency of this crate (the HTTP layer cannot add
/// one), so the one place that needs to decode attachment bytes carries its own
/// small decoder. ASCII whitespace is ignored; anything else outside the
/// alphabet, a bad length or bad padding is a 400.
fn decode_base64(input: &str) -> Result<Vec<u8>, ApiError> {
    fn value(byte: u8) -> Option<u8> {
        match byte {
            b'A'..=b'Z' => Some(byte - b'A'),
            b'a'..=b'z' => Some(byte - b'a' + 26),
            b'0'..=b'9' => Some(byte - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let invalid = || ApiError::new(ApiErrorCode::InvalidInput, "附件内容不是合法 base64");
    let mut quartet = [0u8; 4];
    let mut index = 0;
    let mut padding = 0;
    let mut out = Vec::with_capacity(input.len() / 4 * 3);
    for byte in input.bytes() {
        if byte.is_ascii_whitespace() {
            continue;
        }
        if byte == b'=' {
            padding += 1;
            quartet[index] = 0;
        } else {
            if padding > 0 {
                return Err(invalid());
            }
            quartet[index] = value(byte).ok_or_else(invalid)?;
        }
        index += 1;
        if index == 4 {
            let bits = (u32::from(quartet[0]) << 18)
                | (u32::from(quartet[1]) << 12)
                | (u32::from(quartet[2]) << 6)
                | u32::from(quartet[3]);
            out.push((bits >> 16) as u8);
            if padding < 2 {
                out.push((bits >> 8) as u8);
            }
            if padding == 0 {
                out.push(bits as u8);
            }
            if padding > 0 && index != 4 {
                return Err(invalid());
            }
            quartet = [0u8; 4];
            index = 0;
        }
    }
    if index != 0 || padding > 2 {
        return Err(invalid());
    }
    Ok(out)
}

/// The production `SentMirrorPort`: writes the local `Sent` copy through the
/// store so the row (and its `change_log` entry) land in one transaction.
///
/// The port is built per account so it can select that account's Sent folder.
struct StoreSentMirror {
    state: AppState,
    account_id: String,
    outbox_id: Option<String>,
}

impl SentMirrorPort for StoreSentMirror {
    fn remember_protected(&self, id: &str, mime: &[u8]) -> Result<(), MailError> {
        self.state
            .db
            .transaction(|tx| mc_store::repos::eml::remember_raw(tx, id, mime))
            .map_err(|_| MailError::protocol("无法保存加密邮件原件"))
    }

    fn upsert_sent(
        &self,
        proposed_id: String,
        email: MirrorEmail,
    ) -> Result<SentMirrorRecord, MailError> {
        let uid = sent_mirror_uid(&email.message_id);
        let references = email
            .headers
            .get("references")
            .map(|references| parse_message_ids(references))
            .unwrap_or_default();
        let in_reply_to = email
            .headers
            .get("in-reply-to")
            .and_then(|value| parse_message_ids(value).into_iter().next());
        let sent_at = format!("{:.3}", email.sent_at);
        let account_id = self.account_id.clone();
        let _transition = self.outbox_id.as_ref().map(|_| {
            self.state
                .outbox_transition
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
        });
        let (outcome, sent) = self
            .state
            .db
            .transaction(|tx| {
                let folder_id = match folders::list_records(tx, &account_id)?
                    .into_iter()
                    .find(|folder| folder.role == FolderRole::Sent)
                {
                    Some(folder) => folder.id,
                    None => {
                        folders::upsert(
                            tx,
                            &Folder {
                                account_id: account_id.clone(),
                                path: "Sent".into(),
                                role: FolderRole::Sent,
                                unread: 0,
                            },
                        )?
                        .id
                    }
                };
                let outcome = mail::upsert(
                    tx,
                    &mail::NewMessage {
                        id: proposed_id,
                        account_id: account_id.clone(),
                        folder_id: Some(folder_id),
                        thread_id: email.thread_id.clone(),
                        remote_key: mail::sent_remote_key(&uid),
                        uid: None,
                        uid_validity: None,
                        pop3_uidl: None,
                        provider_ref: None,
                        message_id: email.message_id.clone(),
                        in_reply_to,
                        references,
                        from_name: email.from_name.clone(),
                        from_email: email.from_email.clone(),
                        to: email.to.clone(),
                        cc: email.cc.clone(),
                        bcc: Vec::new(),
                        reply_to: Vec::new(),
                        subject: email.subject.clone(),
                        snippet: None,
                        body_text: email.body_text.clone(),
                        body_html: None,
                        keywords: Vec::new(),
                        has_attachments: email.has_attachments,
                        is_read: true,
                        is_starred: false,
                        is_junk: false,
                        is_draft: false,
                        is_answered: false,
                        is_forwarded: false,
                        size_bytes: None,
                        headers: email.headers.clone(),
                        sent_at,
                        received_at: None,
                    },
                )?;
                // Commit accepted delivery before a potentially slow IMAP APPEND.
                let sent = self
                    .outbox_id
                    .as_deref()
                    .map(|id| outbox::mark_sent(tx, id, &now_iso()))
                    .transpose()?;
                Ok((outcome, sent))
            })
            .map_err(|_| {
                tracing::warn!("could not persist the local Sent copy");
                MailError::not_configured("已发送副本", "本地 Sent 副本写入失败")
            })?;
        let email_id = outcome.message.id;
        if let Some(sent) = sent {
            remember_delivery(&sent.id, Some(email_id.clone()));
            announce(&self.state, &sent, Some(email_id.clone()), None);
        }
        Ok(SentMirrorRecord {
            email,
            inserted: outcome.inserted,
            id: email_id,
        })
    }
}

/// Splits a `References`/`In-Reply-To` header into bare message ids.
pub(crate) fn parse_message_ids(raw: &str) -> Vec<String> {
    raw.split_whitespace()
        .map(|value| {
            value
                .trim()
                .trim_start_matches('<')
                .trim_end_matches('>')
                .to_owned()
        })
        .filter(|value| !value.is_empty())
        .collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;
    use tokio::task::JoinHandle;

    use super::*;
    use crate::app::test_support::TEST_TOKEN;
    use crate::auth::ApiToken;
    use mc_mail::mime::parse_message;
    use mc_mail::sent_mirror::{SentMirrorInput, mirror_sent_message};
    use mc_mail::types::{
        FetchOptions, FetchResult, MailFuture, MailProvider as ProviderKind, SendRequest,
        SendTransport, SentCopyState, VerifyOutcome,
    };
    use mc_shared::api::CreateAccountInput;
    use mc_shared::domain::MailProvider;

    pub(crate) struct TestResponse {
        pub(crate) status: u16,
        pub(crate) body: String,
    }

    impl TestResponse {
        pub(crate) fn json(&self) -> serde_json::Value {
            serde_json::from_str(&self.body).expect("JSON response")
        }
    }

    pub(crate) struct TestServer {
        address: String,
        state: AppState,
        handle: JoinHandle<()>,
        data_dir: PathBuf,
    }

    impl TestServer {
        pub(crate) async fn start() -> Self {
            let data_dir =
                std::env::temp_dir().join(format!("mc-send-route-{}", uuid::Uuid::new_v4()));
            let db = Db::open_in_memory().expect("in-memory store");
            let state = AppState::new(data_dir.clone(), db, ApiToken::new(TEST_TOKEN));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind ephemeral port");
            let address = listener.local_addr().expect("listener address").to_string();
            let router = crate::app::router(state.clone());
            let handle = tokio::spawn(async move {
                let _ = axum::serve(listener, router).await;
            });
            Self {
                address,
                state,
                handle,
                data_dir,
            }
        }

        pub(crate) fn db(&self) -> &Db {
            &self.state.db
        }

        pub(crate) fn data_dir(&self) -> &Path {
            &self.data_dir
        }

        pub(crate) fn events(&self) -> &crate::state::EventBus {
            &self.state.events
        }

        pub(crate) async fn call(
            &self,
            method: &str,
            path: &str,
            body: Option<&str>,
        ) -> TestResponse {
            let mut stream = TcpStream::connect(&self.address).await.expect("connect");
            let body = body.unwrap_or("");
            let content_type = if body.is_empty() {
                ""
            } else {
                "Content-Type: application/json\r\n"
            };
            let request = format!(
                "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\
                 Authorization: Bearer {TEST_TOKEN}\r\n{content_type}\
                 Content-Length: {length}\r\n\r\n{body}",
                length = body.len()
            );
            stream.write_all(request.as_bytes()).await.expect("write");
            let mut raw = Vec::new();
            stream.read_to_end(&mut raw).await.expect("read");
            let text = String::from_utf8(raw).expect("UTF-8 response");
            let (head, body) = text.split_once("\r\n\r\n").expect("response head");
            let status = head
                .split_whitespace()
                .nth(1)
                .and_then(|value| value.parse().ok())
                .expect("status code");
            TestResponse {
                status,
                body: body.to_owned(),
            }
        }
    }

    impl Drop for TestServer {
        fn drop(&mut self) {
            self.handle.abort();
            let _ = std::fs::remove_dir_all(&self.data_dir);
        }
    }

    fn message(to: &[&str]) -> serde_json::Value {
        serde_json::json!({
            "mode": "new",
            "to": to,
            "cc": [],
            "bcc": [],
            "subject": "你好",
            "bodyText": "正文",
            "bodyHtml": null,
            "attachments": [],
            "includeSignature": false,
            "replyToEmailId": null,
        })
    }

    fn account_config(smtp: bool) -> BTreeMap<String, String> {
        let mut config = BTreeMap::from([("host".to_owned(), "127.0.0.1".to_owned())]);
        if smtp {
            config.insert("smtpHost".to_owned(), "127.0.0.1".to_owned());
            config.insert("smtpPort".to_owned(), "1".to_owned());
            config.insert("smtpUser".to_owned(), "me@example.com".to_owned());
        }
        config
    }

    fn seed_account(server: &TestServer, config: BTreeMap<String, String>) -> String {
        seed_account_with_provider(server, config, MailProvider::Imap)
    }

    fn seed_account_with_provider(
        server: &TestServer,
        config: BTreeMap<String, String>,
        provider: MailProvider,
    ) -> String {
        let key = SecretKey::load_or_create(server.data_dir()).expect("master key");
        let email = format!(
            "me-{}@example.com",
            &uuid::Uuid::new_v4().simple().to_string()[..8]
        );
        server
            .db()
            .transaction(|tx| {
                accounts::create(
                    tx,
                    &key,
                    &CreateAccountInput {
                        provider,
                        label: "work".to_owned(),
                        email,
                        config,
                        secret: "imap-password".to_owned(),
                        send: None,
                    },
                )
            })
            .expect("seed account")
            .account
            .id
    }

    impl TestServer {
        pub(crate) fn address(&self) -> &str {
            &self.address
        }
    }

    /// Seeds one IMAP account with no SMTP settings (enough for drafts/outbox).
    pub(crate) fn seed_account_default(server: &TestServer) -> String {
        seed_account(server, account_config(false))
    }

    #[allow(dead_code)]
    fn keep_send_result_import(_: &SendResult) {}

    fn outbox_rows(server: &TestServer) -> Vec<OutboxItem> {
        server
            .db()
            .read(|conn| outbox::list(conn, None, None))
            .expect("outbox rows")
    }

    #[tokio::test]
    async fn send_validates_recipients_account_and_reply_target() {
        let server = TestServer::start().await;
        let account_id = seed_account(&server, account_config(false));

        for body in [
            serde_json::json!({"accountId": account_id, "message": message(&[])}),
            serde_json::json!({"accountId": account_id, "message": message(&["no-at-sign"])}),
            serde_json::json!({"message": message(&["a@example.com"])}),
            serde_json::json!({"accountId": "", "message": message(&["a@example.com"])}),
        ] {
            let response = server
                .call("POST", "/api/send", Some(&body.to_string()))
                .await;
            assert_eq!(response.status, 400, "{body}");
            assert_eq!(response.json()["error"]["code"], "invalid_input", "{body}");
        }

        let unknown = serde_json::json!({
            "accountId": "missing",
            "message": message(&["a@example.com"])
        });
        let response = server
            .call("POST", "/api/send", Some(&unknown.to_string()))
            .await;
        assert_eq!(response.status, 404);

        let mut reply = message(&["a@example.com"]);
        reply["mode"] = serde_json::json!("reply");
        reply["replyToEmailId"] = serde_json::json!("missing-email");
        let response = server
            .call(
                "POST",
                "/api/send",
                Some(&serde_json::json!({"accountId": account_id, "message": reply}).to_string()),
            )
            .await;
        assert_eq!(response.status, 404, "the replied-to email must exist");
    }

    #[tokio::test]
    async fn queue_only_enqueues_announces_and_deletes_the_draft() {
        let server = TestServer::start().await;
        let account_id = seed_account(&server, account_config(false));
        let draft = server
            .call(
                "PUT",
                "/api/drafts",
                Some(
                    &serde_json::json!({
                        "accountId": account_id,
                        "draftId": "draft-1",
                        "to": ["a@example.com"],
                        "subject": "草稿",
                        "bodyText": "正文"
                    })
                    .to_string(),
                ),
            )
            .await;
        assert_eq!(draft.status, 200);

        let mut events = server.events().subscribe();
        let response = server
            .call(
                "POST",
                "/api/send",
                Some(
                    &serde_json::json!({
                        "accountId": account_id,
                        "draftId": "draft-1",
                        "queueOnly": true,
                        "message": message(&["a@example.com"])
                    })
                    .to_string(),
                ),
            )
            .await;
        assert_eq!(response.status, 200);
        let body = response.json();
        assert_eq!(body["status"], serde_json::json!("queued"));
        assert!(body["outboxId"].is_string());
        assert_eq!(body["emailId"], serde_json::Value::Null);

        let envelope = events.try_recv().expect("send event");
        assert_eq!(envelope.event().event_name(), "send");

        assert_eq!(outbox_rows(&server).len(), 1);
        let draft_after = server.call("GET", "/api/drafts/draft-1", None).await;
        assert_eq!(draft_after.status, 404, "a queued send clears the draft");
    }

    #[tokio::test]
    async fn a_retryable_delivery_failure_is_queued_not_reported_as_an_error() {
        let server = TestServer::start().await;
        let account_id = seed_account(&server, account_config(true));
        let mut events = server.events().subscribe();

        let response = server
            .call(
                "POST",
                "/api/send",
                Some(
                    &serde_json::json!({
                        "accountId": account_id,
                        "message": message(&["a@example.com"])
                    })
                    .to_string(),
                ),
            )
            .await;
        assert_eq!(
            response.status, 200,
            "a connection failure is queued, not a 502: {}",
            response.body
        );
        let body = response.json();
        assert_eq!(body["status"], serde_json::json!("queued"));
        assert!(body["outboxId"].is_string());
        let rows = outbox_rows(&server);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, OutboxStatus::Queued);

        let envelope = events.try_recv().expect("send event");
        assert_eq!(envelope.event().event_name(), "send");
    }

    #[tokio::test]
    async fn a_non_retryable_delivery_failure_parks_a_row_and_answers_502() {
        let server = TestServer::start().await;
        // No smtpHost: the SMTP config cannot be built, which is a
        // configuration failure and never retryable.
        let account_id = seed_account(&server, account_config(false));
        let mut events = server.events().subscribe();

        let response = server
            .call(
                "POST",
                "/api/send",
                Some(
                    &serde_json::json!({
                        "accountId": account_id,
                        "message": message(&["a@example.com"])
                    })
                    .to_string(),
                ),
            )
            .await;
        assert_eq!(response.status, 502, "{}", response.body);
        assert_eq!(response.json()["error"]["code"], "upstream_error");

        let rows = outbox_rows(&server);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, OutboxStatus::Failed);
        assert!(rows[0].last_error.is_some());

        let envelope = events.try_recv().expect("send event");
        match envelope.event() {
            ServerEvent::Send(data) => {
                assert_eq!(data.status, OutboxStatus::Failed);
                assert!(data.error.is_some());
            }
            other => panic!("expected a send event, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn the_idempotency_ledger_reuses_the_same_row_and_never_double_enqueues() {
        let server = TestServer::start().await;
        let account_id = seed_account(&server, account_config(false));
        let body = serde_json::json!({
            "accountId": account_id,
            "idempotencyKey": "key-replay-1",
            "queueOnly": true,
            "message": message(&["a@example.com"])
        });

        let first = server
            .call("POST", "/api/send", Some(&body.to_string()))
            .await;
        assert_eq!(first.status, 200);
        let first_id = first.json()["outboxId"].as_str().expect("id").to_owned();

        let second = server
            .call("POST", "/api/send", Some(&body.to_string()))
            .await;
        assert_eq!(second.status, 200);
        assert_eq!(
            second.json()["outboxId"].as_str(),
            Some(first_id.as_str()),
            "the same key reuses the queued row"
        );
        assert_eq!(outbox_rows(&server).len(), 1, "no duplicate row");

        // A changed message with a never-delivered row replaces it.
        let mut changed = body.clone();
        changed["message"]["subject"] = serde_json::json!("改过的主题");
        let third = server
            .call("POST", "/api/send", Some(&changed.to_string()))
            .await;
        assert_eq!(third.status, 200);
        let third_id = third.json()["outboxId"].as_str().expect("id").to_owned();
        assert_ne!(third_id, first_id);
        assert_eq!(outbox_rows(&server).len(), 1, "the old row was replaced");
    }

    #[tokio::test]
    async fn concurrent_requests_with_the_same_key_share_the_queue_row() {
        let server = TestServer::start().await;
        let account_id = seed_account(&server, account_config(false));
        let body = serde_json::json!({
            "accountId": account_id,
            "idempotencyKey": "concurrent-queue",
            "queueOnly": true,
            "message": message(&["a@example.com"]),
        })
        .to_string();
        let (first, second) = tokio::join!(
            server.call("POST", "/api/send", Some(&body)),
            server.call("POST", "/api/send", Some(&body)),
        );
        assert_eq!((first.status, second.status), (200, 200));
        assert_eq!(first.json()["outboxId"], second.json()["outboxId"]);
        assert_eq!(outbox_rows(&server).len(), 1);
    }

    const STORED_SENT_ID: &str = "existing-sent-row";

    struct GraphWithExistingSent {
        mirror: StoreSentMirror,
        sends: AtomicUsize,
    }

    impl MailSource for GraphWithExistingSent {
        fn provider(&self) -> ProviderKind {
            ProviderKind::Graph
        }

        fn verify(&self) -> MailFuture<'_, VerifyOutcome> {
            Box::pin(async { unreachable!("send fixture does not verify") })
        }

        fn fetch(&self, _: FetchOptions) -> MailFuture<'_, FetchResult> {
            Box::pin(async { unreachable!("send fixture does not fetch") })
        }

        fn close(&self) -> MailFuture<'_, ()> {
            Box::pin(async { Ok(()) })
        }

        fn send_via_graph(&self, request: SendRequest) -> MailFuture<'_, SendResult> {
            Box::pin(async move {
                self.sends.fetch_add(1, Ordering::Relaxed);
                let parsed = parse_message(&request.mime)?;
                // Use the actual MIME Message-ID to reproduce the duplicate.
                let message_id = parsed
                    .message_id()
                    .expect("dispatch MIME Message-ID")
                    .to_owned();
                let existing = mirror_sent_message(
                    &self.mirror,
                    SentMirrorInput {
                        account_id: self.mirror.account_id.clone(),
                        from_name: None,
                        from_email: request.from,
                        to: request.to,
                        cc: request.cc,
                        subject: parsed.subject,
                        body_text: String::new(),
                        message_id,
                        thread_id: None,
                        in_reply_to: None,
                        references: Vec::new(),
                        has_attachments: false,
                        sent_at: None,
                        id: Some(STORED_SENT_ID.to_owned()),
                    },
                )?;
                assert!(existing.inserted);
                assert_eq!(existing.id, STORED_SENT_ID);
                Ok(SendResult::sent(
                    SendTransport::Graph,
                    None,
                    SentCopyState::Server,
                    "fake Graph accepted",
                ))
            })
        }
    }

    #[tokio::test]
    async fn direct_and_queued_send_report_the_stored_mirror_id_on_replay() {
        for queue_only in [false, true] {
            let server = TestServer::start().await;
            let account_id =
                seed_account_with_provider(&server, BTreeMap::new(), MailProvider::Graph);
            let source = Arc::new(GraphWithExistingSent {
                mirror: StoreSentMirror {
                    state: server.state.clone().with_services(Default::default()),
                    account_id: account_id.clone(),
                    outbox_id: None,
                },
                sends: AtomicUsize::new(0),
            });
            server
                .state
                .services
                .install_mail_source(&account_id, source.clone());
            let mut events = server.events().subscribe();
            let body = serde_json::json!({
                "accountId": account_id,
                "idempotencyKey": "stored-id-replay",
                "queueOnly": queue_only,
                "message": message(&["a@example.com"]),
            })
            .to_string();

            let first = server.call("POST", "/api/send", Some(&body)).await;
            assert_eq!(first.status, 200, "{}", first.body);
            let accepted = first.json();
            if queue_only {
                assert_eq!(accepted["status"], "queued");
                assert!(events.try_recv().is_ok(), "queued event");
                let claimed = server
                    .db()
                    .transaction(|tx| outbox::claim_next(tx, &now_iso()))
                    .expect("claim next")
                    .expect("outbox item");
                assert_eq!(
                    deliver_queued(&server.state, &claimed)
                        .await
                        .unwrap_or_else(|error| panic!("queued delivery failed: {}", error.message))
                        .as_deref(),
                    Some(STORED_SENT_ID),
                );
            } else {
                assert_eq!(accepted["status"], "sent");
                assert_eq!(accepted["emailId"], STORED_SENT_ID);
            }

            let envelope = events.try_recv().expect("sent event");
            let ServerEvent::Send(sent) = envelope.event() else {
                panic!("expected a send event");
            };
            assert_eq!(sent.status, OutboxStatus::Sent);
            assert_eq!(sent.email_id.as_deref(), Some(STORED_SENT_ID));
            assert_eq!(accepted["outboxId"], sent.outbox_id);
            let replay = server.call("POST", "/api/send", Some(&body)).await;
            assert_eq!(replay.status, 200, "{}", replay.body);
            let replay = replay.json();
            assert_eq!(replay["status"], "sent");
            assert_eq!(replay["emailId"], STORED_SENT_ID);
            assert_eq!(replay["outboxId"], accepted["outboxId"]);
            assert_eq!(source.sends.load(Ordering::Relaxed), 1);
            assert_eq!(outbox_rows(&server).len(), 1);
            assert!(
                events.try_recv().is_err(),
                "replay must not emit another event"
            );
        }
    }

    #[tokio::test]
    async fn a_changed_message_over_a_sent_audit_row_is_refused() {
        let server = TestServer::start().await;
        let account_id = seed_account(&server, account_config(false));
        let key = "key-sent-1";
        let body = serde_json::json!({
            "accountId": account_id,
            "idempotencyKey": key,
            "queueOnly": true,
            "message": message(&["a@example.com"])
        });
        let first = server
            .call("POST", "/api/send", Some(&body.to_string()))
            .await;
        let outbox_id = first.json()["outboxId"].as_str().expect("id").to_owned();
        // Simulate the background worker delivering the queued row.
        server
            .db()
            .transaction(|tx| outbox::mark_sent(tx, &outbox_id, &now_iso()))
            .expect("mark sent");

        let mut changed = body.clone();
        changed["message"]["subject"] = serde_json::json!("改过的主题");
        let response = server
            .call("POST", "/api/send", Some(&changed.to_string()))
            .await;
        assert_eq!(response.status, 400, "{}", response.body);
        assert_eq!(response.json()["error"]["code"], "invalid_input");

        // The identical message still replays as sent, without a new delivery.
        let replay = server
            .call("POST", "/api/send", Some(&body.to_string()))
            .await;
        assert_eq!(replay.status, 200);
        assert_eq!(replay.json()["status"], serde_json::json!("sent"));
        assert_eq!(replay.json()["outboxId"], serde_json::json!(outbox_id));
        assert_eq!(outbox_rows(&server).len(), 1);
    }

    #[tokio::test]
    async fn invalid_base64_attachments_are_invalid_input() {
        let server = TestServer::start().await;
        let account_id = seed_account(&server, account_config(true));
        let mut with_attachment = message(&["a@example.com"]);
        with_attachment["attachments"] = serde_json::json!([{
            "filename": "a.txt",
            "mimeType": "text/plain",
            "size": 3,
            "dataBase64": "!!!"
        }]);
        let response = server
            .call(
                "POST",
                "/api/send",
                Some(
                    &serde_json::json!({"accountId": account_id, "message": with_attachment})
                        .to_string(),
                ),
            )
            .await;
        assert_eq!(response.status, 400);
        assert_eq!(response.json()["error"]["code"], "invalid_input");
    }

    #[test]
    fn the_decoder_round_trips_standard_base64() {
        assert_eq!(decode_base64("").expect("empty"), Vec::<u8>::new());
        assert_eq!(decode_base64("aGVsbG8=").expect("hello"), b"hello");
        assert_eq!(decode_base64("aGVs bG8=").expect("whitespace"), b"hello");
        assert_eq!(decode_base64("aGk=").expect("hi"), b"hi");
        for broken in ["a", "aGVsbG8", "aGVsbG8==", "!!!!", "aGV=s"] {
            assert!(
                matches!(decode_base64(broken), Err(ApiError { .. })),
                "`{broken}` must be rejected"
            );
        }
    }

    #[test]
    fn signature_is_appended_once_and_can_be_disabled() {
        let mut account = Account {
            id: "a".to_owned(),
            provider: MailProvider::Imap,
            label: "work".to_owned(),
            email: "me@example.com".to_owned(),
            config: BTreeMap::new(),
            enabled: true,
            created_at: "2026-11-12T00:00:00.000Z".to_owned(),
            send: None,
        };
        account.send = Some(mc_shared::domain::AccountSendConfig {
            smtp_host: None,
            smtp_port: None,
            smtp_secure: true,
            smtp_user: None,
            ews_url: None,
            auth_mode: mc_shared::domain::MailAuthMode::Password,
            signature: Some("-- \n张三".to_owned()),
            display_name: Some("张三".to_owned()),
        });
        let mut message = OutgoingMessage {
            subject: "hi".to_owned(),
            body_text: "正文".to_owned(),
            ..OutgoingMessage::default()
        };
        let signed = prepare_outgoing(&account, &message);
        assert_eq!(signed.body_text, "正文\r\n\r\n-- \n张三");
        message.include_signature = false;
        assert_eq!(prepare_outgoing(&account, &message).body_text, "正文");
    }

    #[tokio::test]
    async fn send_requires_the_bearer_token() {
        let server = TestServer::start().await;
        let mut stream = TcpStream::connect(&server.address).await.expect("connect");
        stream
            .write_all(b"POST /api/send HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
            .await
            .expect("write");
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).await.expect("read");
        let text = String::from_utf8(raw).expect("UTF-8");
        assert!(text.starts_with("HTTP/1.1 401"), "{text}");
    }
}
