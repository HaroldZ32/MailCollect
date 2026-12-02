//! The [`MailSource`] implementation behind the IMAP adapter (AC-M1-04).
//!
//! Ports the v1.1 behaviour reference (`packages/core/src/mail/imap.ts`, imapflow)
//! onto [`MailSource`], on top of `async-imap` and `rustls`:
//!
//! * **TLS is the default.** Implicit TLS on 993; an explicitly configured
//!   non-993 port (143 and friends) negotiates `STARTTLS` before `LOGIN`, and
//!   `tls:false` is the only way to ask for a clear-text session.
//! * **UIDVALIDITY + UID cursor.** [`crate::types::SyncCursor`] holds
//!   `"uidvalidity:lastUid"`. A changed UIDVALIDITY means the old UID space is
//!   meaningless, so the pass restarts from the first message instead of
//!   skipping mail. A first sync starts at the oldest message and stops at the
//!   fetch limit, so `has_more` is honest and the cursor never jumps over mail.
//! * **Folder operations.** list (special-use folded into [`FolderRole`],
//!   unread counts from `STATUS`), read, flags, move (`MOVE`, or
//!   `COPY`+`STORE \\Deleted`+`UID EXPUNGE`), delete (Trash when the server has a
//!   `\\Trash` mailbox; a soft delete with no resolvable Trash is REFUSED with a
//!   typed error instead of silently expunging mail), server `SEARCH`, and
//!   `APPEND` into Sent.
//! * **IDLE** is a real subscription (see [`super::idle`]): one dedicated
//!   connection, re-armed after every notification and refreshed before the
//!   29-minute deadline.
//! * **Reconnect.** Every call opens its own session; a retryable failure is
//!   retried with the configured exponential backoff, while an authentication
//!   or protocol rejection is reported immediately.
//! * **Duplicate-safe incremental sync.** The adapter reports the server UID and
//!   the parsed `Message-ID`; a message the store already holds is skipped by
//!   the store's `(account, message-id)` key, and this adapter never re-fetches
//!   a UID at or below its cursor.
//! * **Credentials.** The password arrives as [`Secret`], is revealed exactly
//!   once to write the `LOGIN` line, and every error leaving the module is
//!   re-redacted against it — a server echoing the credential in a `NO` line
//!   cannot leak it.

use std::collections::BTreeMap;
use std::sync::Arc;

use async_imap::types::{Fetch, NameAttribute};
use futures::TryStreamExt;
use rustls::ClientConfig;

use super::client;
use super::config::ImapConfig;
mod proxy_search;

use super::decode;
use super::idle;
use super::transport;
use crate::account::{MailAccount, Secret};
use crate::errors::MailError;
use crate::types::{
    AttachmentData, DeleteOptions, FetchOptions, FetchResult, FolderEntry, FolderInfo,
    FolderMutation, FolderMutationResult, FolderRole, MailFuture, MailProvider, MailSearchHit,
    MailSearchQuery, MailSource, MessageBody, MessageFlagsPatch, MessageRef, SendRequest,
    SendResult, SendTransport, SentCopyState, ServerSearchHit, ServerSearchQuery,
    ServerSearchResult, SyncCursor, VerifyOutcome, WatchCallback, WatchHandle,
};

/// The one mailbox every IMAP account has.
pub const IMAP_INBOX: &str = "INBOX";

/// Fallback Sent path when the server advertises no `\Sent` mailbox.
pub const IMAP_SENT_FALLBACK: &str = "Sent";

/// UIDs per `UID FETCH` command; large enough to amortise round trips, small
/// enough that one command's response fits comfortably in memory.
const FETCH_CHUNK: usize = 100;

/// The fetch query: UID and flags for the record, arrival time for the
/// timestamp, and `BODY.PEEK[]` so reading never sets `\Seen`.
const FETCH_QUERY: &str = "(UID FLAGS INTERNALDATE BODY.PEEK[])";

/// One IMAP account.
///
/// Construction validates the configuration and builds the TLS client once
/// (the trust anchors do not change during a session), failing with a typed,
/// value-free error instead of deferring the problem to the first poll.
pub struct ImapSource {
    account_id: String,
    email: String,
    config: ImapConfig,
    password: Secret,
    tls: Option<Arc<ClientConfig>>,
}

impl ImapSource {
    /// Build the adapter for `account`.
    ///
    /// # Errors
    ///
    /// [`crate::errors::MailErrorCode::NotConfigured`] when the account lacks
    /// `host`/`user` or asks for TLS without a usable CA bundle, and
    /// [`crate::errors::MailErrorCode::Protocol`] when the TLS client
    /// configuration cannot be built. No value is ever echoed back.
    pub fn new(account: MailAccount) -> Result<Self, MailError> {
        let config = ImapConfig::from_account(&account)?;
        let tls = match config.security {
            super::config::ImapSecurity::Plain => None,
            super::config::ImapSecurity::Implicit | super::config::ImapSecurity::StartTls => {
                Some(transport::tls_client_config(config.ca_file.as_deref())?)
            }
        };
        Ok(Self {
            account_id: account.id().to_owned(),
            email: account.email().to_owned(),
            config,
            password: account.secret().clone(),
            tls,
        })
    }

    /// The account address, used to label the session in `verify`.
    #[must_use]
    pub fn email(&self) -> &str {
        &self.email
    }

    /// The resolved connection settings (safe to print: no credential).
    #[must_use]
    pub fn config(&self) -> &ImapConfig {
        &self.config
    }

    /// Create a mailbox (RFC 3501 `CREATE`).
    ///
    /// `MailSource` is frozen and has no folder-mutation ports, so these three
    /// operations live on the concrete adapter; a caller that needs them holds
    /// `ImapSource`, not `dyn MailSource`.
    pub fn create_folder(&self, path: &str) -> MailFuture<'_, ()> {
        let config = self.config.clone();
        let path = path.to_owned();
        self.run("IMAP 创建文件夹", move |session| {
            futures::executor::block_on(async {
                session
                    .create(&path)
                    .await
                    .map_err(|error| client::map_error(&config, "IMAP 创建文件夹", &error, false))
            })
        })
    }

    /// Rename a mailbox (RFC 3501 `RENAME`).
    pub fn rename_folder(&self, from: &str, to: &str) -> MailFuture<'_, ()> {
        let config = self.config.clone();
        let from = from.to_owned();
        let to = to.to_owned();
        self.run("IMAP 重命名文件夹", move |session| {
            futures::executor::block_on(async {
                session
                    .rename(&from, &to)
                    .await
                    .map_err(|error| client::map_error(&config, "IMAP 重命名文件夹", &error, false))
            })
        })
    }

    /// Delete a mailbox (RFC 3501 `DELETE`).
    pub fn delete_folder(&self, path: &str) -> MailFuture<'_, ()> {
        let config = self.config.clone();
        let path = path.to_owned();
        self.run("IMAP 删除文件夹", move |session| {
            futures::executor::block_on(async {
                session
                    .delete(&path)
                    .await
                    .map_err(|error| client::map_error(&config, "IMAP 删除文件夹", &error, false))
            })
        })
    }

    /// Run one operation on a fresh session, with reconnect/backoff.
    fn run<T: Send + 'static>(
        &self,
        operation: &'static str,
        job: impl FnMut(&mut client::ImapSession) -> Result<T, MailError> + Send + 'static,
    ) -> MailFuture<'_, T> {
        client::run(
            &self.config,
            &self.password,
            self.tls.clone(),
            operation,
            job,
        )
    }
}

impl std::fmt::Debug for ImapSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ImapSource")
            .field("account_id", &self.account_id)
            .field("email", &self.email)
            .field("config", &self.config)
            .finish()
    }
}

impl MailSource for ImapSource {
    fn provider(&self) -> MailProvider {
        MailProvider::Imap
    }

    /// Log in and report the server identity; no mailbox is selected.
    fn verify<'a>(&'a self) -> MailFuture<'a, VerifyOutcome> {
        let config = self.config.clone();
        let email = self.email.clone();
        let endpoint = self.config.endpoint();
        let security = self.config.security.as_str();
        self.run("IMAP 连接校验", move |session| {
            let capabilities = futures::executor::block_on(session.capabilities())
                .map_err(|error| client::map_error(&config, "IMAP 连接校验", &error, false))?;
            let mut names = Vec::new();
            if capabilities.has_str("IMAP4rev1") {
                names.push("IMAP4rev1");
            }
            for extension in ["IDLE", "MOVE", "UIDPLUS"] {
                if capabilities.has_str(extension) {
                    names.push(extension);
                }
            }
            Ok(VerifyOutcome {
                detail: format!("已登录 {email}（{endpoint}，{security}）"),
                server: Some(format!("IMAP [{}]", names.join(" "))),
            })
        })
    }

    /// Fetch new messages for one folder (INBOX by default).
    fn fetch<'a>(&'a self, options: FetchOptions) -> MailFuture<'a, FetchResult> {
        let config = self.config.clone();
        let account_id = self.account_id.clone();
        let folder = options.folder_id.unwrap_or_else(|| IMAP_INBOX.to_owned());
        let limit = options
            .limit
            .unwrap_or(self.config.fetch_limit)
            .min(super::MAX_FETCH_LIMIT);
        let since = options.since;
        self.run("IMAP 拉取邮件", move |session| {
            futures::executor::block_on(async {
                let mailbox = session
                    .select(&folder)
                    .await
                    .map_err(|error| client::map_error(&config, "IMAP 拉取邮件", &error, false))?;
                let uid_validity = mailbox.uid_validity.unwrap_or(0);
                let last = resume_uid(since.as_ref(), uid_validity);
                let query = if last == 0 {
                    "ALL".to_owned()
                } else {
                    format!("UID {}:*", last.saturating_add(1))
                };
                let uids = session.uid_search(&query).await.map_err(|error| {
                    client::map_error(&config, "IMAP 搜索新邮件", &error, false)
                })?;
                let mut sorted: Vec<u32> = uids.into_iter().filter(|uid| *uid > last).collect();
                sorted.sort_unstable();
                let has_more = sorted.len() > limit;
                sorted.truncate(limit);

                let mut emails = Vec::new();
                let mut received_at_by_uid = BTreeMap::new();
                let mut raw_mime_by_uid = BTreeMap::new();
                let mut highest = last;
                for chunk in sorted.chunks(FETCH_CHUNK) {
                    let set = chunk
                        .iter()
                        .map(u32::to_string)
                        .collect::<Vec<_>>()
                        .join(",");
                    let mut stream =
                        session
                            .uid_fetch(&set, FETCH_QUERY)
                            .await
                            .map_err(|error| {
                                client::map_error(&config, "IMAP 拉取邮件", &error, false)
                            })?;
                    while let Some(item) = stream.try_next().await.map_err(|error| {
                        client::map_error(&config, "IMAP 读取邮件", &error, false)
                    })? {
                        let Some(uid) = item.uid else {
                            return Err(MailError::protocol(
                                "【IMAP 拉取邮件】服务器返回的 FETCH 没有 UID",
                            ));
                        };
                        let Some(body) = item.body() else {
                            return Err(MailError::protocol(format!(
                                "【IMAP 拉取邮件】UID {uid} 的 FETCH 没有正文"
                            )));
                        };
                        let arrival = item
                            .internal_date_raw()
                            .and_then(super::internal_date::parse);
                        let email = decode::raw_email(&account_id, uid, body, arrival)?;
                        raw_mime_by_uid
                            .insert(email.uid.clone(), crate::types::OriginalMime(body.to_vec()));
                        if let Some(arrival) = arrival {
                            received_at_by_uid.insert(uid.to_string(), arrival);
                        }
                        highest = highest.max(uid);
                        emails.push(email);
                    }
                }
                Ok(FetchResult {
                    emails,
                    cursor: Some(SyncCursor::new(format!("{uid_validity}:{highest}"))),
                    has_more,
                    received_at_by_uid,
                    raw_mime_by_uid,
                })
            })
        })
    }

    /// List every selectable mailbox, its role and unread count.
    fn list_folders<'a>(&'a self) -> MailFuture<'a, Vec<FolderInfo>> {
        Box::pin(async move {
            Ok(self
                .folder_tree()
                .await?
                .into_iter()
                .map(|mut entry| {
                    entry.info.name = display_name(&entry.info.id);
                    entry.info
                })
                .collect())
        })
    }

    fn folder_tree(&self) -> MailFuture<'_, Vec<FolderEntry>> {
        let config = self.config.clone();
        self.run("IMAP 列出文件夹", move |session| {
            futures::executor::block_on(async {
                let mut names = session.list(None, Some("*")).await.map_err(|error| {
                    client::map_error(&config, "IMAP 列出文件夹", &error, false)
                })?;
                let mut folders = Vec::new();
                while let Some(name) = names.try_next().await.map_err(|error| {
                    client::map_error(&config, "IMAP 列出文件夹", &error, false)
                })? {
                    if has_attribute(name.attributes(), |attribute| {
                        matches!(attribute, NameAttribute::NoSelect)
                    }) {
                        continue;
                    }
                    folders.push((name.name().to_owned(), role_of(name.attributes(), name.name()), name.delimiter().map(str::to_owned)));
                }
                drop(names);
                let mut reported = Vec::with_capacity(folders.len());
                for (path, role, delimiter) in folders {
                    let unread = match session.status(&path, "(MESSAGES UNSEEN)").await {
                        Ok(mailbox) => mailbox.unseen.unwrap_or(0),
                        Err(error) => {
                            tracing::debug!(folder = path, %error, "IMAP STATUS 失败，未读数按 0 处理");
                            0
                        }
                    };
                    let (parent_path, name) = delimiter.as_deref()
                        .and_then(|delimiter| path.rsplit_once(delimiter))
                        .map_or((None, path.clone()), |(parent, name)| (Some(parent.to_owned()), name.to_owned()));
                    reported.push(FolderEntry {
                        info: FolderInfo { name, id: path, role, unread_count: unread },
                        parent_path,
                        delimiter,
                    });
                }
                reported.sort_by(|left, right| left.info.id.cmp(&right.info.id));
                Ok(reported)
            })
        })
    }

    fn supports_folder_writes(&self) -> bool {
        true
    }

    fn mutate_folder(&self, mutation: FolderMutation) -> MailFuture<'_, FolderMutationResult> {
        let mut config = self.config.clone();
        config.retries = 0;
        let errors = config.clone();
        let operation = "IMAP 管理文件夹";
        Box::pin(async move {
            client::run(
                &config,
                &self.password,
                self.tls.clone(),
                operation,
                move |session| {
                    futures::executor::block_on(async {
                        let result = match &mutation {
                            FolderMutation::Create(path) => session.create(path).await,
                            FolderMutation::Rename { from, to } => session.rename(from, to).await,
                            FolderMutation::DeleteEmpty(path) => {
                                let mailbox = session.examine(path).await.map_err(|error| {
                                    client::map_error(&errors, operation, &error, false)
                                })?;
                                if mailbox.exists != 0 {
                                    return Ok(FolderMutationResult::NotEmpty);
                                }
                                session.delete(path).await
                            }
                        };
                        match result {
                            Ok(()) => Ok(FolderMutationResult::Applied),
                            Err(
                                async_imap::error::Error::No(_) | async_imap::error::Error::Bad(_),
                            ) => Ok(FolderMutationResult::Rejected),
                            Err(error) => Err(client::map_error(&errors, operation, &error, false)),
                        }
                    })
                },
            )
            .await
        })
    }

    fn get_raw_message<'a>(
        &'a self,
        reference: MessageRef,
        expected_uid_validity: Option<u32>,
    ) -> MailFuture<'a, Vec<u8>> {
        let config = self.config.clone();
        let folder = reference.folder_id.unwrap_or_else(|| IMAP_INBOX.to_owned());
        let uid = match parse_uid(&reference.id) {
            Ok(uid) => uid,
            Err(error) => return Box::pin(async move { Err(error) }),
        };
        self.run("IMAP 读取邮件原件", move |session| {
            futures::executor::block_on(async {
                let mailbox = session.select(&folder).await.map_err(|error| {
                    client::map_error(&config, "IMAP 读取邮件原件", &error, false)
                })?;
                if expected_uid_validity.is_none() || mailbox.uid_validity != expected_uid_validity
                {
                    return Err(MailError::protocol(
                        "IMAP 邮件的 UIDVALIDITY 已变化或不可验证",
                    ));
                }
                let item = fetch_one(session, &config, uid, "IMAP 读取邮件原件").await?;
                item.body()
                    .map(<[u8]>::to_vec)
                    .ok_or_else(|| MailError::protocol("IMAP 邮件原件缺失"))
            })
        })
    }

    /// Read one message: both bodies and attachment metadata.
    fn get_message<'a>(&'a self, reference: MessageRef) -> MailFuture<'a, MessageBody> {
        let config = self.config.clone();
        let folder = reference.folder_id.unwrap_or_else(|| IMAP_INBOX.to_owned());
        let uid = match parse_uid(&reference.id) {
            Ok(uid) => uid,
            Err(error) => return Box::pin(async move { Err(error) }),
        };
        self.run("IMAP 读取邮件", move |session| {
            futures::executor::block_on(async {
                session
                    .select(&folder)
                    .await
                    .map_err(|error| client::map_error(&config, "IMAP 读取邮件", &error, false))?;
                let item = fetch_one(session, &config, uid, "IMAP 读取邮件").await?;
                let read = item.flags().any(decode::is_read);
                let arrival = item
                    .internal_date_raw()
                    .and_then(super::internal_date::parse);
                let body = item.body().ok_or_else(|| {
                    MailError::protocol(format!("【IMAP 读取邮件】UID {uid} 没有正文"))
                })?;
                decode::message_body(uid, &folder, body, arrival, read)
            })
        })
    }

    /// Fetch one attachment's bytes; the id is the position reported by
    /// [`MailSource::get_message`].
    fn get_attachment<'a>(
        &'a self,
        reference: MessageRef,
        attachment_id: &str,
    ) -> MailFuture<'a, AttachmentData> {
        let config = self.config.clone();
        let folder = reference.folder_id.unwrap_or_else(|| IMAP_INBOX.to_owned());
        let uid = match parse_uid(&reference.id) {
            Ok(uid) => uid,
            Err(error) => return Box::pin(async move { Err(error) }),
        };
        let attachment_id = attachment_id.to_owned();
        self.run("IMAP 取附件", move |session| {
            futures::executor::block_on(async {
                session
                    .select(&folder)
                    .await
                    .map_err(|error| client::map_error(&config, "IMAP 取附件", &error, false))?;
                let item = fetch_one(session, &config, uid, "IMAP 取附件").await?;
                let body = item.body().ok_or_else(|| {
                    MailError::protocol(format!("【IMAP 取附件】UID {uid} 没有正文"))
                })?;
                decode::attachment_at(uid, &folder, body, &attachment_id)
            })
        })
    }

    /// Change the read/flagged flags; fields left `None` keep their value.
    fn set_flags<'a>(
        &'a self,
        reference: MessageRef,
        patch: MessageFlagsPatch,
    ) -> MailFuture<'a, ()> {
        let config = self.config.clone();
        let folder = match scoped_folder(&reference, "修改旗标") {
            Ok(folder) => folder,
            Err(error) => return Box::pin(async move { Err(error) }),
        };
        let uid = match parse_uid(&reference.id) {
            Ok(uid) => uid,
            Err(error) => return Box::pin(async move { Err(error) }),
        };
        if patch.is_empty() {
            return Box::pin(async { Ok(()) });
        }
        self.run("IMAP 修改旗标", move |session| {
            futures::executor::block_on(async {
                session
                    .select(&folder)
                    .await
                    .map_err(|error| client::map_error(&config, "IMAP 修改旗标", &error, false))?;
                let mut operations = Vec::new();
                if let Some(read) = patch.read {
                    operations.push(flag_op(read, "\\Seen"));
                }
                if let Some(flagged) = patch.flagged {
                    operations.push(flag_op(flagged, "\\Flagged"));
                }
                for operation in operations {
                    checked_uid_store(session, &config, uid, &operation, "IMAP 修改旗标").await?;
                }
                Ok(())
            })
        })
    }

    /// Move a message; the new UID is resolved only when the server reports
    /// `COPYUID`, which `async-imap` does not expose, so the answer is `None`
    /// and the caller resyncs the target folder (the trait's documented
    /// contract for a server without UIDPLUS).
    fn move_message<'a>(
        &'a self,
        reference: MessageRef,
        target_folder_id: &str,
    ) -> MailFuture<'a, Option<MessageRef>> {
        let config = self.config.clone();
        let folder = match scoped_folder(&reference, "移动邮件") {
            Ok(folder) => folder,
            Err(error) => return Box::pin(async move { Err(error) }),
        };
        let uid = match parse_uid(&reference.id) {
            Ok(uid) => uid,
            Err(error) => return Box::pin(async move { Err(error) }),
        };
        let target = target_folder_id.to_owned();
        self.run("IMAP 移动邮件", move |session| {
            futures::executor::block_on(async {
                session
                    .select(&folder)
                    .await
                    .map_err(|error| client::map_error(&config, "IMAP 移动邮件", &error, false))?;
                move_in_session(session, &config, uid, &target).await?;
                Ok(None)
            })
        })
    }

    /// Delete a message; the default moves to Trash and `permanent` deletes for
    /// good.
    ///
    /// A soft delete is REFUSED with `not_configured` when no `\\Trash` mailbox
    /// can be resolved: the recoverable operation must never silently become a
    /// permanent one. `permanent: true` still expunges such a server.
    fn delete<'a>(&'a self, reference: MessageRef, options: DeleteOptions) -> MailFuture<'a, ()> {
        let config = self.config.clone();
        let folder = match scoped_folder(&reference, "删除邮件") {
            Ok(folder) => folder,
            Err(error) => return Box::pin(async move { Err(error) }),
        };
        let uid = match parse_uid(&reference.id) {
            Ok(uid) => uid,
            Err(error) => return Box::pin(async move { Err(error) }),
        };
        self.run("IMAP 删除邮件", move |session| {
            futures::executor::block_on(async {
                session
                    .select(&folder)
                    .await
                    .map_err(|error| client::map_error(&config, "IMAP 删除邮件", &error, false))?;
                if !options.permanent {
                    let trash = trash_folder(session, &config).await?;
                    match trash {
                        Some(trash) if !same_folder(&trash, &folder) => {
                            move_in_session(session, &config, uid, &trash).await?;
                            return Ok(());
                        }
                        _ => {
                            // Never turn "move to Trash" into a permanent
                            // delete: the caller asked for the recoverable
                            // operation, so the missing folder is the honest
                            // answer.
                            return Err(MailError::not_configured(
                                "IMAP 删除邮件",
                                "服务器上没有可用的回收站（\\Trash），已拒绝永久删除；请显式请求永久删除",
                            ));
                        }
                    }
                }
                expunge_uid(session, &config, uid).await
            })
        })
    }

    fn server_search(&self, query: ServerSearchQuery) -> MailFuture<'_, ServerSearchResult> {
        self.search_candidates(query)
    }

    /// Server-side search over one folder (INBOX by default).
    fn search<'a>(&'a self, query: MailSearchQuery) -> MailFuture<'a, Vec<MailSearchHit>> {
        let config = self.config.clone();
        let folder = query
            .folder_id
            .clone()
            .unwrap_or_else(|| IMAP_INBOX.to_owned());
        let limit = query.limit.unwrap_or(self.config.fetch_limit);
        let criteria = match search_criteria(&query) {
            Ok(criteria) => criteria,
            Err(error) => return Box::pin(async move { Err(error) }),
        };
        self.run("IMAP 搜索邮件", move |session| {
            futures::executor::block_on(async {
                session
                    .select(&folder)
                    .await
                    .map_err(|error| client::map_error(&config, "IMAP 搜索邮件", &error, false))?;
                let found = session
                    .uid_search(&criteria)
                    .await
                    .map_err(|error| client::map_error(&config, "IMAP 搜索邮件", &error, false))?;
                let mut uids: Vec<u32> = found.into_iter().collect();
                uids.sort_unstable();
                uids.truncate(limit);
                Ok(uids
                    .into_iter()
                    .map(|uid| MailSearchHit {
                        id: uid.to_string(),
                        folder_id: Some(folder.clone()),
                    })
                    .collect())
            })
        })
    }

    /// APPEND an already-built message into the server's Sent folder.
    ///
    /// A failure to write the copy is a `SendResult::Failed`, not an error, so
    /// the caller keeps the local mirror and still tells the user.
    fn append_sent<'a>(&'a self, request: SendRequest) -> MailFuture<'a, SendResult> {
        let config = self.config.clone();
        let configured = self.config.sent_folder.clone();
        self.run("IMAP 写已发送副本", move |session| {
            futures::executor::block_on(async {
                let folder = match resolve_sent(
                    session,
                    &config,
                    request.sent_folder_id.as_deref(),
                    configured.as_deref(),
                )
                .await
                {
                    Ok(folder) => folder,
                    Err(error) => {
                        return Ok(SendResult::failed(
                            SendTransport::Imap,
                            SentCopyState::Local,
                            "已发送副本未写入服务器：找不到 Sent 文件夹",
                            error,
                        ));
                    }
                };
                let message_id = crate::mime::parse_message(&request.mime)
                    .ok()
                    .and_then(|parsed| parsed.message_id().map(str::to_owned));
                match session
                    .append(&folder, Some("(\\Seen)"), None, &request.mime)
                    .await
                {
                    Ok(()) => Ok(SendResult::sent(
                        SendTransport::Imap,
                        message_id,
                        SentCopyState::Server,
                        format!("已写入服务器 Sent 文件夹（{folder}）"),
                    )),
                    Err(error) => {
                        let error = client::map_error(&config, "IMAP 写已发送副本", &error, false);
                        Ok(SendResult::failed(
                            SendTransport::Imap,
                            SentCopyState::Local,
                            format!("已发送副本未写入服务器（{folder}）"),
                            error,
                        ))
                    }
                }
            })
        })
    }

    /// Real IDLE subscription; `Ok(None)` only when the server does not
    /// advertise IDLE, which is "no push capability", not a failure.
    fn watch<'a>(&'a self, on_new: WatchCallback) -> MailFuture<'a, Option<WatchHandle>> {
        let config = self.config.clone();
        let password = self.password.clone();
        let tls = self.tls.clone();
        Box::pin(async move {
            if !idle::supports_idle(&config, &password, tls.clone()).await? {
                tracing::debug!(
                    endpoint = %config.endpoint(),
                    "IMAP 服务器未声明 IDLE，watch 返回 None"
                );
                return Ok(None);
            }
            Ok(Some(idle::spawn(config, password, tls, on_new)))
        })
    }

    fn watch_supervised<'a>(
        &'a self,
        on_new: WatchCallback,
        on_lost: WatchCallback,
    ) -> MailFuture<'a, Option<WatchHandle>> {
        let config = self.config.clone();
        let password = self.password.clone();
        let tls = self.tls.clone();
        Box::pin(async move {
            if !idle::supports_idle(&config, &password, tls.clone()).await? {
                return Ok(None);
            }
            idle::spawn_supervised(config, password, tls, on_new, on_lost).map(Some)
        })
    }

    /// Nothing to release: a session lives exactly as long as one call, and the
    /// IDLE thread stops through its own [`WatchHandle`].
    fn close<'a>(&'a self) -> MailFuture<'a, ()> {
        Box::pin(async { Ok(()) })
    }
}

/// Fetch one UID's body/flags/date inside a selected mailbox.
async fn fetch_one(
    session: &mut client::ImapSession,
    config: &ImapConfig,
    uid: u32,
    operation: &'static str,
) -> Result<Fetch, MailError> {
    let mut stream = session
        .uid_fetch(uid.to_string(), FETCH_QUERY)
        .await
        .map_err(|error| client::map_error(config, operation, &error, false))?;
    let mut found = None;
    while let Some(item) = stream
        .try_next()
        .await
        .map_err(|error| client::map_error(config, operation, &error, false))?
    {
        if item.uid == Some(uid) {
            found = Some(item);
            break;
        }
    }
    found
        .ok_or_else(|| MailError::protocol(format!("【{operation}】服务器上没有 UID {uid} 的邮件")))
}

/// Move one UID, preferring `MOVE` and falling back to the RFC 6851 sequence.
async fn move_in_session(
    session: &mut client::ImapSession,
    config: &ImapConfig,
    uid: u32,
    target: &str,
) -> Result<(), MailError> {
    let capabilities = session
        .capabilities()
        .await
        .map_err(|error| client::map_error(config, "IMAP 移动邮件", &error, false))?;
    if capabilities.has_str("MOVE") {
        session
            .uid_mv(uid.to_string(), target)
            .await
            // Losing the response does not establish that MOVE failed. Keep
            // the typed transport error, but do not replay the mutation here.
            .map_err(|error| {
                client::map_error(config, "IMAP 移动邮件", &error, false).with_retryable(false)
            })?;
        return Ok(());
    }
    session
        .uid_copy(uid.to_string(), target)
        .await
        .map_err(|error| {
            client::map_error(config, "IMAP 复制邮件", &error, false).with_retryable(false)
        })?;
    expunge_uid(session, config, uid)
        .await
        .map_err(|error| error.with_retryable(false))
}

// async-imap's UID STORE fetch stream consumes the completion tag without
// checking its status. Silent writes need an explicit acknowledgement.
async fn checked_uid_store(
    session: &mut client::ImapSession,
    config: &ImapConfig,
    uid: u32,
    operation: &str,
    label: &'static str,
) -> Result<(), MailError> {
    session
        .run_command_and_check_ok(format!("UID STORE {uid} {operation}"))
        .await
        .map_err(|error| client::map_error(config, label, &error, false).with_retryable(false))
}

/// Flag a UID `\Deleted` and expunge exactly it (whole-mailbox expunge without
/// UIDPLUS).
async fn expunge_uid(
    session: &mut client::ImapSession,
    config: &ImapConfig,
    uid: u32,
) -> Result<(), MailError> {
    const LABEL: &str = "IMAP 删除邮件";
    let capabilities = session
        .capabilities()
        .await
        .map_err(|error| client::map_error(config, LABEL, &error, false))?;
    checked_uid_store(session, config, uid, "+FLAGS.SILENT (\\Deleted)", LABEL).await?;
    let command = if capabilities.has_str("UIDPLUS") {
        format!("UID EXPUNGE {uid}")
    } else {
        "EXPUNGE".to_owned()
    };
    session
        .run_command_and_check_ok(command)
        .await
        .map_err(|error| client::map_error(config, LABEL, &error, false).with_retryable(false))
}

/// Resolve the Sent mailbox: explicit request, configured override, the
/// server's `\Sent`, then the conventional `Sent`.
async fn resolve_sent(
    session: &mut client::ImapSession,
    config: &ImapConfig,
    requested: Option<&str>,
    configured: Option<&str>,
) -> Result<String, MailError> {
    if let Some(folder) = requested.filter(|folder| !folder.trim().is_empty()) {
        return Ok(folder.to_owned());
    }
    if let Some(folder) = configured.filter(|folder| !folder.trim().is_empty()) {
        return Ok(folder.to_owned());
    }
    if let Some(folder) = find_role(session, config, FolderRole::Sent).await? {
        return Ok(folder);
    }
    Ok(IMAP_SENT_FALLBACK.to_owned())
}

/// Find the Trash mailbox, when the server has one.
async fn trash_folder(
    session: &mut client::ImapSession,
    config: &ImapConfig,
) -> Result<Option<String>, MailError> {
    find_role(session, config, FolderRole::Trash).await
}

/// Find a mailbox by role.
async fn find_role(
    session: &mut client::ImapSession,
    config: &ImapConfig,
    wanted: FolderRole,
) -> Result<Option<String>, MailError> {
    let mut names = session
        .list(None, Some("*"))
        .await
        .map_err(|error| client::map_error(config, "IMAP 列出文件夹", &error, false))?;
    let mut found = None;
    // The whole stream is drained: stopping at the first match would leave the
    // tagged completion in the socket and the NEXT command would read it as its
    // own answer.
    while let Some(name) = names
        .try_next()
        .await
        .map_err(|error| client::map_error(config, "IMAP 列出文件夹", &error, false))?
    {
        if found.is_some() {
            continue;
        }
        if has_attribute(name.attributes(), |attribute| {
            matches!(attribute, NameAttribute::NoSelect)
        }) {
            continue;
        }
        if role_of(name.attributes(), name.name()) == wanted {
            found = Some(name.name().to_owned());
        }
    }
    Ok(found)
}

fn flag_op(set: bool, flag: &str) -> String {
    if set {
        format!("+FLAGS.SILENT ({flag})")
    } else {
        format!("-FLAGS.SILENT ({flag})")
    }
}

fn parse_uid(raw: &str) -> Result<u32, MailError> {
    raw.trim()
        .parse::<u32>()
        .map_err(|_| MailError::protocol(format!("【IMAP】邮件 id 不是 UID：{raw:?}")))
}

fn scoped_folder(reference: &MessageRef, operation: &str) -> Result<String, MailError> {
    reference.folder_id.clone().ok_or_else(|| {
        MailError::protocol(format!(
            "【IMAP {operation}】缺少 folder_id：IMAP 的 UID 是邮箱内唯一的"
        ))
    })
}

fn same_folder(left: &str, right: &str) -> bool {
    left.eq_ignore_ascii_case(right)
}

/// Cursor parser: `"uidvalidity:lastUid"`; any other shape resumes from the
/// start rather than skipping mail.
fn resume_uid(cursor: Option<&SyncCursor>, uid_validity: u32) -> u32 {
    let Some(cursor) = cursor else {
        return 0;
    };
    let Some((validity, uid)) = cursor.as_str().split_once(':') else {
        tracing::debug!(cursor = cursor.as_str(), "IMAP 游标格式无法识别，从头同步");
        return 0;
    };
    let (Ok(validity), Ok(uid)) = (validity.trim().parse::<u32>(), uid.trim().parse::<u32>())
    else {
        tracing::debug!(cursor = cursor.as_str(), "IMAP 游标数字无法解析，从头同步");
        return 0;
    };
    if validity != uid_validity {
        tracing::info!(
            cursor = cursor.as_str(),
            uid_validity,
            "IMAP UIDVALIDITY 变化，重新同步该文件夹"
        );
        return 0;
    }
    uid
}

fn has_attribute(
    attributes: &[NameAttribute<'_>],
    predicate: impl Fn(&NameAttribute<'_>) -> bool,
) -> bool {
    attributes.iter().any(predicate)
}

/// Fold RFC 6154 special-use attributes, then the conventional names, into a
/// canonical role.
fn role_of(attributes: &[NameAttribute<'_>], path: &str) -> FolderRole {
    for attribute in attributes {
        let role = match attribute {
            NameAttribute::Sent => FolderRole::Sent,
            NameAttribute::Drafts => FolderRole::Drafts,
            NameAttribute::Trash => FolderRole::Trash,
            NameAttribute::Archive => FolderRole::Archive,
            NameAttribute::Junk => FolderRole::Junk,
            _ => continue,
        };
        return role;
    }
    if path.eq_ignore_ascii_case(IMAP_INBOX) {
        return FolderRole::Inbox;
    }
    let segment = path
        .rsplit(['/', '.'])
        .next()
        .unwrap_or(path)
        .trim()
        .to_ascii_lowercase();
    match segment.as_str() {
        "inbox" => FolderRole::Inbox,
        "sent" | "sent items" | "sent messages" | "已发送" | "已发送邮件" => {
            FolderRole::Sent
        }
        "drafts" | "draft" | "草稿" | "草稿箱" => FolderRole::Drafts,
        "trash" | "deleted" | "deleted items" | "已删除" | "已删除邮件" => {
            FolderRole::Trash
        }
        "archive" | "archives" | "archive folders" | "归档" => FolderRole::Archive,
        "junk" | "spam" | "junk email" | "垃圾邮件" | "垃圾箱" => FolderRole::Junk,
        _ => FolderRole::Other,
    }
}

/// Display name of a mailbox path (the last hierarchy segment).
fn display_name(path: &str) -> String {
    path.rsplit(['/', '.']).next().unwrap_or(path).to_owned()
}

/// Build the `UID SEARCH` criteria from the neutral query.
fn search_criteria(query: &MailSearchQuery) -> Result<String, MailError> {
    let mut parts: Vec<String> = Vec::new();
    let mut non_ascii = false;
    if let Some(subject) = query
        .subject
        .as_deref()
        .filter(|value| !value.trim().is_empty())
    {
        non_ascii |= !subject.is_ascii();
        parts.push(format!("SUBJECT {}", search_string(subject)?));
    }
    if let Some(from) = query
        .from
        .as_deref()
        .filter(|value| !value.trim().is_empty())
    {
        non_ascii |= !from.is_ascii();
        parts.push(format!("FROM {}", search_string(from)?));
    }
    if let Some(body) = query
        .body
        .as_deref()
        .filter(|value| !value.trim().is_empty())
    {
        non_ascii |= !body.is_ascii();
        parts.push(format!("BODY {}", search_string(body)?));
    }
    if let Some(since) = query.since {
        parts.push(format!("SINCE {}", since.strftime("%d-%b-%Y")));
    }
    if let Some(before) = query.before {
        parts.push(format!("BEFORE {}", before.strftime("%d-%b-%Y")));
    }
    if query.unread_only {
        parts.push("UNSEEN".to_owned());
    }
    if parts.is_empty() {
        parts.push("ALL".to_owned());
    }
    let mut criteria = String::new();
    if non_ascii {
        criteria.push_str("CHARSET UTF-8 ");
    }
    criteria.push_str(&parts.join(" "));
    Ok(criteria)
}

/// Quote a search value, refusing CR/LF so a user string cannot inject a
/// command.
fn search_string(value: &str) -> Result<String, MailError> {
    if value.contains(['\r', '\n', '\0']) {
        return Err(MailError::protocol(
            "【IMAP 搜索】搜索条件包含控制字符，拒绝发送",
        ));
    }
    Ok(format!(
        "\"{}\"",
        value.replace('\\', "\\\\").replace('"', "\\\"")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn role_prefers_special_use_then_the_path() {
        assert_eq!(
            role_of(&[NameAttribute::Sent], "Anything"),
            FolderRole::Sent
        );
        assert_eq!(role_of(&[], "INBOX"), FolderRole::Inbox);
        assert_eq!(role_of(&[], "Archive"), FolderRole::Archive);
        assert_eq!(role_of(&[], "Archive/2026"), FolderRole::Other);
        assert_eq!(role_of(&[], "INBOX.Trash"), FolderRole::Trash);
        assert_eq!(role_of(&[], "已发送邮件"), FolderRole::Sent);
        assert_eq!(
            role_of(&[NameAttribute::All], "All Mail"),
            FolderRole::Other
        );
    }

    #[test]
    fn cursor_is_scoped_to_uidvalidity() {
        let cursor = SyncCursor::new("42:100");
        assert_eq!(resume_uid(Some(&cursor), 42), 100);
        assert_eq!(resume_uid(Some(&cursor), 43), 0);
        assert_eq!(resume_uid(Some(&SyncCursor::new("junk")), 42), 0);
        assert_eq!(resume_uid(None, 42), 0);
    }

    #[test]
    fn search_criteria_are_quoted_and_charset_is_explicit() {
        let query = MailSearchQuery {
            subject: Some("he said \"hi\"".to_owned()),
            unread_only: true,
            ..MailSearchQuery::default()
        };
        assert_eq!(
            search_criteria(&query).expect("criteria"),
            "SUBJECT \"he said \\\"hi\\\"\" UNSEEN"
        );

        let chinese = MailSearchQuery {
            subject: Some("周报".to_owned()),
            ..MailSearchQuery::default()
        };
        assert_eq!(
            search_criteria(&chinese).expect("criteria"),
            "CHARSET UTF-8 SUBJECT \"周报\""
        );

        let empty = MailSearchQuery::default();
        assert_eq!(search_criteria(&empty).expect("criteria"), "ALL");

        let injected = MailSearchQuery {
            from: Some("a\r\nB1 LOGOUT".to_owned()),
            ..MailSearchQuery::default()
        };
        assert!(search_criteria(&injected).is_err());
    }

    #[test]
    fn flag_operations_use_silent_store() {
        assert_eq!(flag_op(true, "\\Seen"), "+FLAGS.SILENT (\\Seen)");
        assert_eq!(flag_op(false, "\\Flagged"), "-FLAGS.SILENT (\\Flagged)");
    }

    #[test]
    fn display_name_strips_the_hierarchy() {
        assert_eq!(display_name("Archive/2026"), "2026");
        assert_eq!(display_name("INBOX"), "INBOX");
    }

    #[test]
    fn imap_source_is_object_safe_and_debug_safe() {
        let account = MailAccount::new(
            "acc-1",
            MailProvider::Imap,
            "me@example.com",
            [("host".to_owned(), "imap.example.com".to_owned())].into(),
            "hunter2",
        );
        let source = ImapSource::new(account).expect("plain config");
        assert_eq!(source.provider(), MailProvider::Imap);
        assert_eq!(source.email(), "me@example.com");
        assert!(!format!("{source:?}").contains("hunter2"));
        let _object: Arc<dyn MailSource> = Arc::new(source);
    }
}
