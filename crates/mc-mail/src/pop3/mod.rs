//! POP3 client backend (AC-M1-05).
//!
//! Ports the v1.1 behaviour reference (`packages/core/src/mail/pop3.ts`) onto
//! [`MailSource`]: a strictly read-only RFC 1939 client that talks to a single
//! mailbox through implicit TLS.
//!
//! ## What this adapter does, and what it refuses
//!
//! * **Read-only.** The only commands it ever sends are `USER`, `PASS`, `STAT`,
//!   `UIDL`, `RETR` and `QUIT`. No `DELE`, no `TOP`, no `STLS`: nothing on the
//!   server is deleted, marked or moved, so a mailbox survives a bad poll
//!   untouched.
//! * **Inbox only.** POP3 has exactly one mailbox. [`MailSource::fetch`] ignores
//!   `options.folder_id` (any folder name means "the mailbox", never an error
//!   and never a filter), and [`MailSource::list_folders`] reports one `INBOX`
//!   without touching the network.
//! * **No flags, folders, search, move, delete or server Sent.** Those
//!   capabilities keep the trait defaults, which are typed
//!   [`MailError::unsupported`] answers — absence of a protocol command is
//!   reported as such, not as a failure. Read state, search, moves and deletes
//!   are local operations against the store.
//! * **Local Sent.** POP3 has no `APPEND`, so a message this account sends is
//!   kept in the local Sent mirror and never on the server; the send dispatcher
//!   sees [`MailSource::append_sent`] refuse and records
//!   [`crate::types::SentCopyState::Local`].
//! * **Single-message read.** [`MailSource::get_message`] and
//!   [`MailSource::get_attachment`] re-resolve the UIDL through `UIDL` and
//!   `RETR` it (message numbers shift after a delete, so they are never
//!   trusted across calls). Nothing is marked read: `is_read` is always
//!   `false` and read state lives in the store.
//! * **No push.** [`MailSource::watch`] keeps the default `Ok(None)`: POP3 has
//!   no IDLE equivalent, so the caller polls `fetch`.
//! * **No server arrival time.** POP3 does not report one, so
//!   `FetchResult::received_at_by_uid` is empty and `sent_at` comes from the
//!   `Date` header only (see the `decode` module).
//!
//! ## Dedupe
//!
//! [`FetchResult::cursor`] is the set of UIDLs already imported
//! (`v1:["…"]`); each pass lists every UIDL and retrieves only the unseen ones,
//! newest message number first. Message numbers are positions and shift after a
//! delete, which is why they are never used as identity.
//!
//! ## Reconnect
//!
//! Every call opens its own session, and a retryable failure (dropped socket,
//! timeout) is retried with an exponential backoff (`retries` × `backoffMs`,
//! each capped at [`MAX_BACKOFF`]). Authentication and protocol rejections are
//! reported immediately — a second identical attempt cannot change them.
//!
//! ## Credentials
//!
//! The password arrives as [`Secret`] and is revealed exactly once, to write the
//! `PASS` line. It never enters an error message, a log line or a `Debug`
//! output: every error leaving this module is re-redacted against it as a last
//! line of defence.

mod client;
mod config;
mod decode;
mod proto;
mod transport;

#[cfg(test)]
mod fake;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use crate::account::{MailAccount, Secret};
use crate::errors::{MailError, redact};
use crate::types::{
    AttachmentData, FetchOptions, FetchResult, FolderInfo, FolderRole, MailFuture, MailProvider,
    MailSource, MessageBody, MessageRef, SyncCursor, VerifyOutcome,
};

pub use config::{
    DEFAULT_BACKOFF_MS, DEFAULT_FETCH_LIMIT, DEFAULT_RETRIES, DEFAULT_TIMEOUT_MS, MAX_BACKOFF,
    MAX_FETCH_LIMIT, POP3_PORT_IMPLICIT_TLS, POP3_PORT_PLAIN, Pop3Config, Pop3ConfigKeys,
};
pub use proto::{CURSOR_PREFIX, UidlEntry};

use transport::TcpConnector;

/// The `INBOX` identifier this adapter reports and accepts.
pub const POP3_INBOX_ID: &str = "INBOX";

/// One POP3 account, spoken to through a fresh session per call.
///
/// Construction validates the account configuration (a missing `host`, or TLS
/// asked for with no usable trust anchor) and fails with a typed, value-free
/// error instead of deferring the problem to the first poll.
pub struct Pop3Source {
    account_id: String,
    email: String,
    config: Pop3Config,
    password: Secret,
    connector: Arc<dyn transport::Connector>,
}

impl Pop3Source {
    /// Build the adapter for `account`.
    ///
    /// # Errors
    ///
    /// [`crate::errors::MailErrorCode::NotConfigured`] when the account lacks
    /// `host` (or a login name) or asks for TLS without a usable CA bundle, and
    /// [`crate::errors::MailErrorCode::Protocol`] when the TLS client
    /// configuration cannot be built. No value is ever echoed back.
    pub fn new(account: MailAccount) -> Result<Self, MailError> {
        let config = Pop3Config::from_account(&account)?;
        let connector = build_connector(&config)?;
        Ok(Self {
            account_id: account.id().to_owned(),
            email: account.email().to_owned(),
            config,
            password: account.secret().clone(),
            connector,
        })
    }

    /// The resolved connection settings (never contains the password).
    #[must_use]
    pub fn config(&self) -> &Pop3Config {
        &self.config
    }

    /// The account address this adapter reports as its identity.
    #[must_use]
    pub fn email(&self) -> &str {
        &self.email
    }

    /// Run `task` on a blocking session, mapping the blocking task's failure.
    ///
    /// The password is cloned into the blocking closure (it must be revealed to
    /// write `PASS` there), and every error that comes back is redacted against
    /// it before it can reach a caller or a log.
    async fn session_run<T, F>(&self, operation: &'static str, task: F) -> Result<T, MailError>
    where
        T: Send + 'static,
        F: Fn(&mut client::Session) -> Result<T, MailError> + Send + 'static,
    {
        let connector = Arc::clone(&self.connector);
        let config = self.config.clone();
        let password = self.password.expose().to_owned();
        let scrub_against = password.clone();
        let joined = tokio::task::spawn_blocking(move || {
            client::run_with_retry(connector.as_ref(), &config, &password, operation, task)
        })
        .await;
        match joined {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(error)) => Err(scrub(error, &scrub_against)),
            Err(join_error) => Err(MailError::network(format!(
                "【{operation}】POP3 任务异常终止：{join_error}"
            ))),
        }
    }

    /// Retrieve one message's raw bytes by UIDL.
    ///
    /// `RETR` only takes a message number and numbers shift after a delete, so
    /// the UIDL is re-resolved through the same `UIDL` listing `fetch` uses
    /// instead of being trusted across calls.
    async fn retrieve_raw(
        &self,
        uidl: &str,
        operation: &'static str,
    ) -> Result<Vec<u8>, MailError> {
        let uidl = uidl.trim().to_owned();
        if uidl.is_empty() {
            return Err(MailError::protocol(format!(
                "【{operation}】需要 POP3 UIDL，收到空值"
            )));
        }
        self.session_run(operation, move |session| {
            let entries = session.uidl()?;
            let number = entries
                .iter()
                .find(|entry| entry.uidl == uidl)
                .map(|entry| entry.message_number)
                .ok_or_else(|| {
                    MailError::protocol(format!(
                        "【{operation}】邮箱里没有这封邮件（UIDL {uidl} 可能已被服务器删除，需要重新同步）"
                    ))
                })?;
            session.retr(number)
        })
        .await
    }

    /// One fetch pass: list UIDLs, retrieve what the cursor has not seen.
    async fn fetch_once(&self, options: FetchOptions) -> Result<FetchResult, MailError> {
        let limit = options.limit.unwrap_or(self.config.fetch_limit).max(1);
        if options.folder_id.is_some() {
            // Documented, not silent-by-accident: POP3 has a single mailbox, so
            // every folder name addresses it.
            tracing::debug!("POP3 只有一个邮箱：folder_id 被忽略");
        }
        let account_id = self.account_id.clone();
        let since = options.since;
        self.session_run("POP3 拉取邮件", move |session| {
            let entries = session.uidl()?;
            let mut seen = proto::decode_cursor(since.as_ref());
            let mut unseen: Vec<UidlEntry> = entries
                .into_iter()
                .filter(|entry| !seen.contains(&entry.uidl))
                .collect();
            // Newest message number first, so a first sync surfaces recent mail
            // now and back-fills the older messages over the following passes.
            unseen.sort_by_key(|entry| std::cmp::Reverse(entry.message_number));
            let has_more = unseen.len() > limit;
            let mut emails = Vec::new();
            let mut raw_mime_by_uid = BTreeMap::new();
            for entry in unseen.into_iter().take(limit) {
                let raw = session.retr(entry.message_number)?;
                // The UIDL is burned into the cursor whatever the decode says:
                // one damaged message must not be retried forever and block the
                // mailbox behind it.
                match decode::raw_email(&account_id, &entry.uidl, &raw) {
                    Ok(email) => {
                        raw_mime_by_uid.insert(email.uid.clone(), crate::types::OriginalMime(raw));
                        emails.push(email);
                    }
                    Err(error) => tracing::warn!(
                        code = error.code().as_str(),
                        uidl = entry.uidl.as_str(),
                        "POP3 跳过无法解析的邮件"
                    ),
                }
                seen.insert(entry.uidl);
            }
            Ok(FetchResult {
                emails,
                cursor: Some(SyncCursor::new(proto::encode_cursor(&seen))),
                has_more,
                // POP3 never reports a server arrival time; the map stays empty
                // rather than being filled with the `Date` header.
                received_at_by_uid: BTreeMap::new(),
                raw_mime_by_uid,
            })
        })
        .await
    }
}

/// Wrap a plain or TLS-capable connector around the account settings.
fn build_connector(config: &Pop3Config) -> Result<Arc<dyn transport::Connector>, MailError> {
    let tls = if config.tls {
        Some(transport::tls_client_config(config.ca_file.as_deref())?)
    } else {
        None
    };
    Ok(Arc::new(TcpConnector::new(tls)))
}

/// Replace the password in an error message, preserving classification.
fn scrub(error: MailError, password: &str) -> MailError {
    let message = redact(error.message(), &[password]);
    if message == error.message() {
        return error;
    }
    MailError::new(error.code(), message).with_retryable(error.retryable())
}

impl fmt::Debug for Pop3Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Hand-written so a future field carrying a credential is not printed by
        // accident; `Secret` prints `***` anyway.
        f.debug_struct("Pop3Source")
            .field("account_id", &self.account_id)
            .field("email", &self.email)
            .field("config", &self.config)
            .field("password", &self.password)
            .finish_non_exhaustive()
    }
}

impl MailSource for Pop3Source {
    fn provider(&self) -> MailProvider {
        MailProvider::Pop3
    }

    fn verify<'a>(&'a self) -> MailFuture<'a, VerifyOutcome> {
        Box::pin(async move {
            let endpoint = self.config.endpoint();
            let email = self.email.clone();
            let count = self
                .session_run("POP3 检查", |session| session.stat())
                .await?;
            Ok(VerifyOutcome {
                detail: format!("POP3 已连接：{email} @ {endpoint}（{count} 封）"),
                server: Some(endpoint),
            })
        })
    }

    fn fetch<'a>(&'a self, options: FetchOptions) -> MailFuture<'a, FetchResult> {
        Box::pin(async move { self.fetch_once(options).await })
    }

    fn get_raw_message<'a>(
        &'a self,
        reference: MessageRef,
        _expected_uid_validity: Option<u32>,
    ) -> MailFuture<'a, Vec<u8>> {
        Box::pin(async move { self.retrieve_raw(&reference.id, "POP3 读邮件原件").await })
    }

    /// Read one message by UIDL.
    ///
    /// `is_read` is `false` and `received_at` is `None` by protocol: POP3
    /// reports neither a read flag nor an arrival time, and neither is
    /// invented here. `html` is returned unsanitised — sanitisation belongs to
    /// the API boundary, as the type's contract states.
    fn get_message<'a>(&'a self, reference: MessageRef) -> MailFuture<'a, MessageBody> {
        Box::pin(async move {
            let raw = self.retrieve_raw(&reference.id, "POP3 读邮件").await?;
            decode::message_body(&reference.id, &raw)
        })
    }

    /// Fetch one attachment's bytes; the id is the position reported by
    /// [`MailSource::get_message`].
    fn get_attachment<'a>(
        &'a self,
        reference: MessageRef,
        attachment_id: &str,
    ) -> MailFuture<'a, AttachmentData> {
        let attachment_id = attachment_id.to_owned();
        Box::pin(async move {
            let raw = self.retrieve_raw(&reference.id, "POP3 取附件").await?;
            decode::attachment_at(&reference.id, &raw, &attachment_id)
        })
    }

    /// POP3 has one mailbox; report it without a network round trip.
    ///
    /// The role is always [`FolderRole::Inbox`] and the unread count is `0`,
    /// because POP3 reports neither a folder tree nor a read flag — unread is a
    /// purely local notion here.
    fn list_folders<'a>(&'a self) -> MailFuture<'a, Vec<FolderInfo>> {
        Box::pin(async {
            Ok(vec![FolderInfo {
                id: POP3_INBOX_ID.to_owned(),
                name: "Inbox".to_owned(),
                role: FolderRole::Inbox,
                unread_count: 0,
            }])
        })
    }

    /// Nothing to release: a session lives exactly as long as one call.
    fn close<'a>(&'a self) -> MailFuture<'a, ()> {
        Box::pin(async { Ok(()) })
    }
}

#[cfg(test)]
mod smoke {
    use super::*;

    /// The exported surface type-checks as a `MailSource` without a network.
    #[test]
    fn pop3_source_is_object_safe() {
        let account = MailAccount::new(
            "acc-1",
            MailProvider::Pop3,
            "me@example.com",
            [("host".to_owned(), "pop.example.com".to_owned())].into(),
            "hunter2",
        );
        let source = Pop3Source::new(account).expect("plain config");
        assert_eq!(source.provider(), MailProvider::Pop3);
        assert_eq!(source.email(), "me@example.com");
        assert!(!format!("{source:?}").contains("hunter2"));
        let _object: Arc<dyn MailSource> = Arc::new(source);
    }
}
