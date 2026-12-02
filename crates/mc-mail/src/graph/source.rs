//! `MailSource` implementation over Microsoft Graph.
//!
//! Wire behaviour follows the v1.1 reference:
//! - delta sync uses the absolute `@odata.nextLink` / `@odata.deltaLink` URL as
//!   the cursor, and only URLs below the configured endpoint are accepted (a
//!   tampered cursor must never receive the bearer token);
//! - the media-type list uses `$select` so a first sync does not enumerate the
//!   whole mailbox;
//! - `/me/sendMail` receives the caller-built MIME bytes as base64 with
//!   `Content-Type: text/plain`, which is Graph's documented MIME send shape.

use jiff::Timestamp;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::GraphOptions;
use super::auth::GraphAuth;
use super::config::{GraphConfig, MAIL_READ_WRITE_SCOPE, MAIL_SEND_SCOPE};
use super::http::{GraphHttp, HttpMethod, HttpRequest, HttpResponse, encode_component};
use super::json::{
    GraphAttachment, GraphDeltaPage, GraphErrorBody, GraphFolder, GraphMessage, GraphMoveResult,
    GraphPage, GraphSearchHit,
};
use crate::account::MailAccount;
use crate::errors::{MailError, MailErrorCode};
use crate::mime::{pick_headers, stable_message_id};
use crate::types::{
    AttachmentData, AttachmentInfo, DeleteOptions, DeviceCodeCallback, DeviceCodeNotice,
    FetchOptions, FetchResult, FolderInfo, FolderRole, MailFuture, MailProvider, MailSearchHit,
    MailSearchQuery, MailSource, MessageBody, MessageFlagsPatch, MessageRef, RawEmail, SendRequest,
    SendResult, SendTransport, SentCopyState, ServerSearchHit, ServerSearchQuery,
    ServerSearchResult, SyncCursor, VerifyOutcome,
};

const GRAPH_SELECT_FIELDS: [&str; 13] = [
    "id",
    "internetMessageId",
    "conversationId",
    "subject",
    "receivedDateTime",
    "sentDateTime",
    "hasAttachments",
    "body",
    "bodyPreview",
    "from",
    "toRecipients",
    "ccRecipients",
    "internetMessageHeaders",
];

const MESSAGE_DETAIL_SELECT: &str = "id,parentFolderId,subject,from,toRecipients,ccRecipients,receivedDateTime,sentDateTime,body,bodyPreview,isRead,hasAttachments";
const FOLDER_SELECT: &str = "id,displayName,wellKnownName,unreadItemCount";
const SEARCH_LIMIT_DEFAULT: usize = 25;
const SEARCH_LIMIT_MAX: usize = 200;

/// The five roles Graph may hide from the folder list but the contract requires.
const REQUIRED_FOLDERS: [(FolderRole, &str); 5] = [
    (FolderRole::Inbox, "inbox"),
    (FolderRole::Sent, "sentitems"),
    (FolderRole::Drafts, "drafts"),
    (FolderRole::Trash, "deleteditems"),
    (FolderRole::Archive, "archive"),
];

/// A connected Graph mailbox.
pub struct GraphSource {
    account: MailAccount,
    config: GraphConfig,
    http: Arc<dyn GraphHttp>,
    auth: Arc<dyn GraphAuth>,
    closed: AtomicBool,
    last_notice: Arc<Mutex<Option<DeviceCodeNotice>>>,
}

impl std::fmt::Debug for GraphSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GraphSource")
            .field("account", &self.account.id())
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl GraphSource {
    /// Build a source with production defaults (`reqwest` transport, device-code
    /// auth, system clock and a real sleeper).
    ///
    /// # Errors
    ///
    /// A typed `not_configured` when `clientId`/`cachePath`/`baseUrl`/`tenant`
    /// is missing or invalid, or a typed failure when the HTTP client cannot be
    /// built. No socket is opened here.
    pub fn new(account: MailAccount) -> Result<Self, MailError> {
        Self::with_options(account, GraphOptions::default())
    }

    /// Build a source with injected transport/auth/clock/sleeper (tests use this
    /// with fake IdP and Graph fixtures, never the network).
    ///
    /// # Errors
    ///
    /// Same as [`GraphSource::new`].
    pub fn with_options(account: MailAccount, options: GraphOptions) -> Result<Self, MailError> {
        let config = GraphConfig::from_account(&account)?;
        let http = match options.http.clone() {
            Some(http) => http,
            None => Arc::new(super::reqwest_http::ReqwestHttp::for_graph()?),
        };
        let auth = match options.auth.clone() {
            Some(auth) => auth,
            None => {
                let auth_options = super::auth::AuthOptions {
                    auth_base_url: options.auth_base_url.clone(),
                    clock: options.clock.clone(),
                    sleeper: options.sleeper.clone(),
                    on_device_code: options.on_device_code.clone(),
                };
                Arc::new(super::auth::DeviceCodeAuth::with_cache_cipher(
                    config.clone(),
                    http.clone(),
                    auth_options,
                    options.cache_cipher,
                ))
            }
        };
        Ok(Self {
            account,
            config,
            http,
            auth,
            closed: AtomicBool::new(false),
            last_notice: Arc::new(Mutex::new(None)),
        })
    }

    /// The resolved configuration (readable; never contains a token).
    #[must_use]
    pub fn config(&self) -> &GraphConfig {
        &self.config
    }

    /// The most recent device-code prompt, for a UI that missed the callback.
    #[must_use]
    pub fn last_device_code_notice(&self) -> Option<DeviceCodeNotice> {
        self.last_notice
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone()
    }

    fn secrets(&self) -> [&str; 1] {
        [self.account.secret().expose()]
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    /// Revoke credentials after an account is reconfigured or removed. A pending
    /// device-code exchange can no longer store tokens for this source.
    ///
    /// # Errors
    /// Returns an error if the on-disk cache cannot be removed.
    pub fn revoke_credentials(&self) -> std::io::Result<()> {
        self.auth.revoke_cache()?;
        self.closed.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn closed_error() -> MailError {
        MailError::protocol("Graph 适配器已关闭")
    }

    fn http_error(&self, response: &HttpResponse, operation: &str) -> MailError {
        let text = serde_json::from_slice::<GraphErrorBody>(&response.body)
            .map_or_else(|_| response.text(), |body| body.readable());
        MailError::http_status(
            response.status,
            operation,
            Some(&self.config.host),
            &text,
            &self.secrets(),
        )
    }

    fn parse_json<T: DeserializeOwned>(
        response: &HttpResponse,
        operation: &str,
    ) -> Result<T, MailError> {
        serde_json::from_slice(&response.body)
            .map_err(|_| MailError::protocol(format!("{operation}：Graph 返回的结构无法识别")))
    }

    async fn execute(
        &self,
        method: HttpMethod,
        url: String,
        token: &str,
        body: Option<Vec<u8>>,
        content_type: Option<&str>,
        extra_headers: Vec<(String, String)>,
    ) -> Result<HttpResponse, MailError> {
        if self.is_closed() {
            return Err(Self::closed_error());
        }
        let mut headers = vec![("Authorization".to_owned(), format!("Bearer {token}"))];
        if !extra_headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("accept"))
        {
            headers.push(("Accept".to_owned(), "application/json".to_owned()));
        }
        if let Some(content_type) = content_type {
            headers.push(("Content-Type".to_owned(), content_type.to_owned()));
        }
        headers.extend(extra_headers);
        let mut response = self
            .http
            .execute(HttpRequest {
                method,
                url,
                headers,
                body,
                timeout: Duration::from_millis(self.config.timeout_ms),
            })
            .await?;
        if !response.is_success() {
            response.body = crate::errors::redact(&response.text(), &[token]).into_bytes();
        }
        Ok(response)
    }

    async fn request_json<T: DeserializeOwned>(
        &self,
        method: HttpMethod,
        url: String,
        extra_scopes: &[&str],
        body: Option<Vec<u8>>,
        content_type: Option<&str>,
        operation: &str,
    ) -> Result<T, MailError> {
        let token = self.auth.get_access_token(extra_scopes).await?;
        let response = self
            .execute(method, url, &token, body, content_type, Vec::new())
            .await?;
        if !response.is_success() {
            return Err(self.http_error(&response, operation));
        }
        Self::parse_json(&response, operation)
    }

    fn start_url(&self, folder_id: Option<&str>, limit: Option<usize>) -> String {
        let top = limit
            .unwrap_or(self.config.initial_limit)
            .clamp(1, self.config.initial_limit);
        let collection = match folder_id.map(str::trim).filter(|value| !value.is_empty()) {
            Some(folder) => format!(
                "/me/mailFolders/{}/messages/delta",
                encode_component(folder)
            ),
            None => "/me/messages/delta".to_owned(),
        };
        format!(
            "{}{}?$select={}&$top={top}",
            self.config.base_url,
            collection,
            GRAPH_SELECT_FIELDS.join(",")
        )
    }

    fn cursor_url(&self, cursor: &str) -> Result<String, MailError> {
        let prefix = format!("{}/", self.config.base_url);
        if cursor.starts_with(&prefix) {
            Ok(cursor.to_owned())
        } else {
            Err(MailError::protocol(
                "Graph 游标 URL 不属于配置的端点，拒绝带令牌请求",
            ))
        }
    }

    fn raw_email(&self, message: &GraphMessage) -> RawEmail {
        let (from_name, from_email) = sender(message);
        let message_id = message
            .internet_message_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map_or_else(
                || stable_message_id(self.account.id(), &message.id),
                str::to_owned,
            );
        RawEmail {
            uid: message.id.clone(),
            message_id,
            thread_id: message.conversation_id.clone(),
            from_name,
            from_email,
            to: addresses(&message.to_recipients),
            cc: addresses(&message.cc_recipients),
            subject: message.subject.clone().unwrap_or_default(),
            sent_at: sent_at(message),
            body_text: body_text(message),
            has_attachments: message.has_attachments.unwrap_or(false),
            headers: pick_headers(
                message
                    .internet_message_headers
                    .iter()
                    .filter_map(|header| Some((header.name.as_deref()?, header.value.as_deref()?))),
            ),
        }
    }

    fn message_body(
        &self,
        message: &GraphMessage,
        attachments: Vec<AttachmentInfo>,
    ) -> MessageBody {
        let (from_name, from_email) = sender(message);
        MessageBody {
            id: message.id.clone(),
            folder_id: message.parent_folder_id.clone(),
            subject: message.subject.clone().unwrap_or_default(),
            from_name,
            from_email,
            to: addresses(&message.to_recipients),
            cc: addresses(&message.cc_recipients),
            sent_at: sent_at(message),
            received_at: parse_date(message.received_date_time.as_deref()),
            is_read: message.is_read.unwrap_or(false),
            attachments,
            text: body_text(message),
            html: html_body(message),
        }
    }

    async fn list_attachments(
        &self,
        message_id: &str,
        token: &str,
    ) -> Result<Vec<AttachmentInfo>, MailError> {
        let url = format!(
            "{}/me/messages/{}/attachments?$select=id,name,contentType,size,isInline",
            self.config.base_url,
            encode_component(message_id)
        );
        let response = self
            .execute(HttpMethod::Get, url, token, None, None, Vec::new())
            .await?;
        if !response.is_success() {
            return Err(self.http_error(&response, "Graph 读取附件列表"));
        }
        let page: GraphPage<Value> = Self::parse_json(&response, "Graph 读取附件列表")?;
        let mut attachments = Vec::new();
        for item in page.value {
            if let Ok(meta) = serde_json::from_value::<GraphAttachment>(item) {
                attachments.push(attachment_info(&meta));
            }
        }
        Ok(attachments)
    }
}

impl MailSource for GraphSource {
    fn provider(&self) -> MailProvider {
        MailProvider::Graph
    }

    fn verify<'a>(&'a self) -> MailFuture<'a, VerifyOutcome> {
        Box::pin(async move {
            if self.is_closed() {
                return Err(Self::closed_error());
            }
            let url = format!("{}/me/messages?$top=1&$select=id", self.config.base_url);
            let token = self.auth.get_access_token(&[]).await?;
            let response = self
                .execute(HttpMethod::Get, url, &token, None, None, Vec::new())
                .await?;
            if !response.is_success() {
                return Err(self.http_error(&response, "Graph 验证连接"));
            }
            Ok(VerifyOutcome::new(format!(
                "Graph 已连接：{}",
                self.account.email()
            )))
        })
    }

    fn fetch<'a>(&'a self, options: FetchOptions) -> MailFuture<'a, FetchResult> {
        Box::pin(async move {
            if self.is_closed() {
                return Err(Self::closed_error());
            }
            let token = self.auth.get_access_token(&[]).await?;
            let url = match options.since {
                Some(cursor) => self.cursor_url(&cursor.value)?,
                None => self.start_url(options.folder_id.as_deref(), options.limit),
            };
            let response = self
                .execute(HttpMethod::Get, url, &token, None, None, Vec::new())
                .await?;
            if !response.is_success() {
                return Err(self.http_error(&response, "Graph 增量同步"));
            }
            let page: GraphDeltaPage = Self::parse_json(&response, "Graph 增量同步")?;
            let mut emails = Vec::new();
            let mut received = std::collections::BTreeMap::new();
            let mut originals = std::collections::BTreeMap::new();
            for item in page.value {
                if item.get("@removed").is_some() {
                    continue;
                }
                let Ok(message) = serde_json::from_value::<GraphMessage>(item) else {
                    continue;
                };
                let email = self.raw_email(&message);
                if let Some(received_at) = parse_date(message.received_date_time.as_deref()) {
                    received.insert(email.uid.clone(), received_at);
                }
                if self.http.capture_original_on_sync()
                    && let Ok(raw) = self
                        .get_raw_message(MessageRef::new(&email.uid), None)
                        .await
                {
                    originals.insert(email.uid.clone(), crate::types::OriginalMime(raw));
                }
                emails.push(email);
            }
            let has_more = page.delta_link.is_none();
            let next = page
                .delta_link
                .or(page.next_link)
                .ok_or_else(|| MailError::protocol("Graph 增量响应缺少 deltaLink/nextLink"))?;
            Ok(FetchResult {
                emails,
                cursor: Some(SyncCursor::new(next)),
                has_more,
                received_at_by_uid: received,
                raw_mime_by_uid: originals,
            })
        })
    }

    fn list_folders<'a>(&'a self) -> MailFuture<'a, Vec<FolderInfo>> {
        Box::pin(async move {
            if self.is_closed() {
                return Err(Self::closed_error());
            }
            let token = self.auth.get_access_token(&[]).await?;
            let url = format!(
                "{}/me/mailFolders?$top=100&$select={FOLDER_SELECT}",
                self.config.base_url
            );
            let response = self
                .execute(HttpMethod::Get, url, &token, None, None, Vec::new())
                .await?;
            if !response.is_success() {
                return Err(self.http_error(&response, "Graph 读取文件夹"));
            }
            let page: GraphPage<Value> = Self::parse_json(&response, "Graph 读取文件夹")?;
            let mut folders: Vec<FolderInfo> = Vec::new();
            let mut seen = std::collections::BTreeSet::new();
            for item in page.value {
                if let Ok(folder) = serde_json::from_value::<GraphFolder>(item) {
                    push_folder(&mut folders, &mut seen, &folder, &folder.id);
                }
            }
            for (role, well_known) in REQUIRED_FOLDERS {
                if folders.iter().any(|folder| folder.role == role) {
                    continue;
                }
                let url = format!(
                    "{}/me/mailFolders/{}?$select={FOLDER_SELECT}",
                    self.config.base_url, well_known
                );
                let response = self
                    .execute(HttpMethod::Get, url, &token, None, None, Vec::new())
                    .await?;
                if response.status == 404 {
                    continue;
                }
                if !response.is_success() {
                    return Err(self.http_error(&response, "Graph 读取文件夹"));
                }
                let folder: GraphFolder = Self::parse_json(&response, "Graph 读取文件夹")?;
                push_folder(&mut folders, &mut seen, &folder, well_known);
            }
            Ok(folders)
        })
    }

    fn get_raw_message<'a>(
        &'a self,
        reference: MessageRef,
        _expected_uid_validity: Option<u32>,
    ) -> MailFuture<'a, Vec<u8>> {
        Box::pin(async move {
            let token = self.auth.get_access_token(&[]).await?;
            let url = self.config.url(&format!(
                "/me/messages/{}/$value",
                encode_component(&reference.id)
            ));
            let response = self
                .execute(
                    HttpMethod::Get,
                    url,
                    &token,
                    None,
                    None,
                    vec![("Accept".into(), "message/rfc822".into())],
                )
                .await?;
            if !response.is_success() {
                return Err(self.http_error(&response, "Graph 邮件原件"));
            }
            crate::mime::parse_message(&response.body)?;
            Ok(response.body)
        })
    }

    fn get_message<'a>(&'a self, reference: MessageRef) -> MailFuture<'a, MessageBody> {
        Box::pin(async move {
            if self.is_closed() {
                return Err(Self::closed_error());
            }
            let token = self.auth.get_access_token(&[]).await?;
            let url = format!(
                "{}/me/messages/{}?$select={MESSAGE_DETAIL_SELECT}",
                self.config.base_url,
                encode_component(&reference.id)
            );
            let response = self
                .execute(HttpMethod::Get, url, &token, None, None, Vec::new())
                .await?;
            if !response.is_success() {
                return Err(self.http_error(&response, "Graph 读取邮件"));
            }
            let message: GraphMessage = Self::parse_json(&response, "Graph 读取邮件")?;
            let attachments = if message.has_attachments.unwrap_or(false) {
                self.list_attachments(&message.id, &token).await?
            } else {
                Vec::new()
            };
            Ok(self.message_body(&message, attachments))
        })
    }

    fn get_attachment<'a>(
        &'a self,
        reference: MessageRef,
        attachment_id: &str,
    ) -> MailFuture<'a, AttachmentData> {
        let attachment_id = attachment_id.to_owned();
        Box::pin(async move {
            if self.is_closed() {
                return Err(Self::closed_error());
            }
            let token = self.auth.get_access_token(&[]).await?;
            let url = format!(
                "{}/me/messages/{}/attachments/{}?$select=id,name,contentType,size,isInline,contentBytes",
                self.config.base_url,
                encode_component(&reference.id),
                encode_component(&attachment_id)
            );
            let response = self
                .execute(HttpMethod::Get, url, &token, None, None, Vec::new())
                .await?;
            if !response.is_success() {
                return Err(self.http_error(&response, "Graph 下载附件"));
            }
            let attachment: GraphAttachment = Self::parse_json(&response, "Graph 下载附件")?;
            let Some(encoded) = attachment
                .content_bytes
                .as_deref()
                .filter(|value| !value.is_empty())
            else {
                return Err(MailError::unsupported(
                    "Graph 附件下载",
                    "该附件不是文件附件（Graph 不提供字节流）",
                ));
            };
            let content = BASE64
                .decode(encoded)
                .map_err(|_| MailError::protocol("Graph 附件内容不是合法的 base64"))?;
            Ok(AttachmentData {
                info: attachment_info(&attachment),
                content,
            })
        })
    }

    fn set_flags<'a>(
        &'a self,
        reference: MessageRef,
        patch: MessageFlagsPatch,
    ) -> MailFuture<'a, ()> {
        Box::pin(async move {
            if self.is_closed() {
                return Err(Self::closed_error());
            }
            if patch.is_empty() {
                return Ok(());
            }
            let mut payload = serde_json::Map::new();
            if let Some(read) = patch.read {
                payload.insert("isRead".to_owned(), Value::Bool(read));
            }
            if let Some(flagged) = patch.flagged {
                payload.insert(
                    "flag".to_owned(),
                    json!({ "flagStatus": if flagged { "flagged" } else { "notFlagged" } }),
                );
            }
            let body = serde_json::to_vec(&Value::Object(payload))
                .map_err(|_| MailError::protocol("Graph 旗标请求序列化失败"))?;
            let url = format!(
                "{}/me/messages/{}",
                self.config.base_url,
                encode_component(&reference.id)
            );
            let token = self.auth.get_access_token(&[MAIL_READ_WRITE_SCOPE]).await?;
            let response = self
                .execute(
                    HttpMethod::Patch,
                    url,
                    &token,
                    Some(body),
                    Some("application/json"),
                    Vec::new(),
                )
                .await?;
            if !response.is_success() {
                return Err(self.http_error(&response, "Graph 更新旗标"));
            }
            Ok(())
        })
    }

    fn move_message<'a>(
        &'a self,
        reference: MessageRef,
        target_folder_id: &str,
    ) -> MailFuture<'a, Option<MessageRef>> {
        let target_folder_id = target_folder_id.to_owned();
        Box::pin(async move {
            if self.is_closed() {
                return Err(Self::closed_error());
            }
            let url = format!(
                "{}/me/messages/{}/move",
                self.config.base_url,
                encode_component(&reference.id)
            );
            let body = serde_json::to_vec(&json!({ "destinationId": target_folder_id }))
                .map_err(|_| MailError::protocol("Graph 移动请求序列化失败"))?;
            let moved: GraphMoveResult = self
                .request_json(
                    HttpMethod::Post,
                    url,
                    &[MAIL_READ_WRITE_SCOPE],
                    Some(body),
                    Some("application/json"),
                    "Graph 移动邮件",
                )
                .await?;
            let folder = moved
                .parent_folder_id
                .unwrap_or_else(|| target_folder_id.to_owned());
            Ok(Some(MessageRef::in_folder(moved.id, folder)))
        })
    }

    fn delete<'a>(&'a self, reference: MessageRef, options: DeleteOptions) -> MailFuture<'a, ()> {
        Box::pin(async move {
            if self.is_closed() {
                return Err(Self::closed_error());
            }
            let token = self.auth.get_access_token(&[MAIL_READ_WRITE_SCOPE]).await?;
            let url = format!(
                "{}/me/messages/{}",
                self.config.base_url,
                encode_component(&reference.id)
            );
            let response = if options.permanent {
                self.execute(HttpMethod::Delete, url, &token, None, None, Vec::new())
                    .await?
            } else {
                let body = serde_json::to_vec(&json!({ "destinationId": "deleteditems" }))
                    .map_err(|_| MailError::protocol("Graph 删除请求序列化失败"))?;
                self.execute(
                    HttpMethod::Post,
                    format!("{url}/move"),
                    &token,
                    Some(body),
                    Some("application/json"),
                    Vec::new(),
                )
                .await?
            };
            if !response.is_success() {
                return Err(self.http_error(&response, "Graph 删除邮件"));
            }
            Ok(())
        })
    }

    fn server_search(&self, query: ServerSearchQuery) -> MailFuture<'_, ServerSearchResult> {
        Box::pin(self.search_candidates(query))
    }

    fn search<'a>(&'a self, query: MailSearchQuery) -> MailFuture<'a, Vec<MailSearchHit>> {
        Box::pin(async move {
            if self.is_closed() {
                return Err(Self::closed_error());
            }
            let token = self.auth.get_access_token(&[]).await?;
            let url = self.search_url(&query);
            let response = self
                .execute(HttpMethod::Get, url, &token, None, None, Vec::new())
                .await?;
            if !response.is_success() {
                if matches!(response.status, 400 | 415 | 501) {
                    return Err(MailError::unsupported(
                        "Graph 搜索",
                        format!("服务器不接受 $search 查询（HTTP {}）", response.status),
                    ));
                }
                return Err(self.http_error(&response, "Graph 搜索"));
            }
            let page: GraphPage<GraphSearchHit> = Self::parse_json(&response, "Graph 搜索")?;
            Ok(page
                .value
                .into_iter()
                .map(|hit| MailSearchHit {
                    folder_id: hit.parent_folder_id.or_else(|| {
                        query
                            .folder_id
                            .as_deref()
                            .map(str::trim)
                            .filter(|value| !value.is_empty())
                            .map(str::to_owned)
                    }),
                    id: hit.id,
                })
                .collect())
        })
    }

    fn send_via_graph<'a>(&'a self, request: SendRequest) -> MailFuture<'a, SendResult> {
        Box::pin(async move {
            if self.is_closed() {
                return Ok(self.send_failure(Self::closed_error()));
            }
            let token = match self.auth.get_access_token(&[MAIL_SEND_SCOPE]).await {
                Ok(token) => token,
                Err(error) => return Ok(self.send_failure(self.send_error(error))),
            };
            let body = BASE64.encode(&request.mime).into_bytes();
            let url = format!("{}/me/sendMail", self.config.base_url);
            let response = self
                .execute(
                    HttpMethod::Post,
                    url,
                    &token,
                    Some(body),
                    Some("text/plain"),
                    vec![("Content-Transfer-Encoding".to_owned(), "base64".to_owned())],
                )
                .await;
            match response {
                Ok(response) if response.is_success() => {
                    let recipients = request.to.len() + request.cc.len() + request.bcc.len();
                    Ok(SendResult::sent(
                        SendTransport::Graph,
                        None,
                        SentCopyState::Server,
                        format!("Graph 已发送（{recipients} 个收件人，服务端保存到 Sent）"),
                    ))
                }
                Ok(response) => Ok(self
                    .send_failure(self.send_error(self.http_error(&response, "Graph 发送邮件")))),
                Err(error) => Ok(self.send_failure(self.send_error(error))),
            }
        })
    }

    fn login<'a>(
        &'a self,
        on_device_code: Option<DeviceCodeCallback>,
    ) -> MailFuture<'a, VerifyOutcome> {
        Box::pin(async move {
            if self.is_closed() {
                return Err(Self::closed_error());
            }
            let slot = Arc::clone(&self.last_notice);
            let callback: DeviceCodeCallback = Arc::new(move |notice| {
                *slot.lock().unwrap_or_else(|poison| poison.into_inner()) = Some(notice.clone());
                if let Some(user_callback) = &on_device_code {
                    user_callback(notice);
                }
            });
            self.auth.login(Some(callback)).await?;
            self.verify().await
        })
    }

    fn close<'a>(&'a self) -> MailFuture<'a, ()> {
        Box::pin(async move {
            self.closed.store(true, Ordering::SeqCst);
            Ok(())
        })
    }
}

impl GraphSource {
    fn send_error(&self, error: MailError) -> MailError {
        if error.code() == MailErrorCode::Auth {
            MailError::auth("缺少 Mail.Send 权限或授权已失效：请重新进行设备码登录并同意 Mail.Send")
        } else {
            error
        }
    }

    fn send_failure(&self, error: MailError) -> SendResult {
        SendResult::failed(
            SendTransport::Graph,
            SentCopyState::None,
            format!("{}: {}", error.code(), error.message()),
            error,
        )
    }

    async fn search_candidates(
        &self,
        query: ServerSearchQuery,
    ) -> Result<ServerSearchResult, MailError> {
        const GRAPH_SEARCH_LIMIT: usize = 1000;
        if self.is_closed() {
            return Err(Self::closed_error());
        }
        let token = self.auth.get_access_token(&[]).await?;
        let collection = match query.folder_id.as_deref() {
            Some(folder) => format!("/me/mailFolders/{}/messages", encode_component(folder)),
            None => "/me/messages".to_owned(),
        };
        let encoded = encode_component(&format!("\"{}\"", escape_search_value(&query.text)));
        let mut url = format!(
            "{}{collection}?$search={encoded}&$select=id,parentFolderId&$top=200",
            self.config.base_url
        );
        let initial =
            reqwest::Url::parse(&url).map_err(|_| MailError::protocol("Graph 搜索地址无效"))?;
        let mut visited = std::collections::HashSet::new();
        let mut candidates = Vec::new();
        loop {
            if visited.len() >= GRAPH_SEARCH_LIMIT || !visited.insert(url.clone()) {
                return Ok(ServerSearchResult::Incomplete);
            }
            if self.is_closed() {
                return Err(Self::closed_error());
            }
            let timeout = Duration::from_millis(self.config.timeout_ms);
            let Some(response) = self
                .http
                .execute_search(HttpRequest {
                    method: HttpMethod::Get,
                    url,
                    timeout,
                    headers: vec![
                        ("Authorization".to_owned(), format!("Bearer {token}")),
                        ("Accept".to_owned(), "application/json".to_owned()),
                    ],
                    body: None,
                })
                .await?
            else {
                return Ok(ServerSearchResult::Incomplete);
            };
            if matches!(response.status, 415 | 501) {
                return Ok(ServerSearchResult::Unsupported);
            }
            if !response.is_success() {
                return Err(MailError::network("Graph 未能完成服务器搜索"));
            }
            let page: ProxySearchPage = match Self::parse_json(&response, "Graph 搜索") {
                Ok(page) => page,
                Err(_) => return Ok(ServerSearchResult::Incomplete),
            };
            if page.value.len() > query.limit.saturating_sub(candidates.len()) {
                return Ok(ServerSearchResult::Incomplete);
            }
            candidates.extend(page.value.into_iter().map(|hit| ServerSearchHit::Graph {
                id: hit.id,
                folder: hit.parent_folder_id.or_else(|| query.folder_id.clone()),
            }));
            let Some(next) = page.next else {
                if candidates.len() >= GRAPH_SEARCH_LIMIT {
                    return Ok(ServerSearchResult::Incomplete);
                }
                return Ok(ServerSearchResult::Complete(candidates));
            };
            let Ok(next) = reqwest::Url::parse(&next) else {
                return Ok(ServerSearchResult::Incomplete);
            };
            if next.origin() != initial.origin()
                || next.path() != initial.path()
                || !next.username().is_empty()
                || next.password().is_some()
                || next.fragment().is_some()
            {
                return Ok(ServerSearchResult::Incomplete);
            }
            url = next.into();
        }
    }

    fn search_url(&self, query: &MailSearchQuery) -> String {
        let limit = query
            .limit
            .unwrap_or(SEARCH_LIMIT_DEFAULT)
            .clamp(1, SEARCH_LIMIT_MAX);
        let mut params = vec![
            format!("$top={limit}"),
            "$select=id,parentFolderId".to_owned(),
        ];
        if let Some(expression) = search_expression(query) {
            params.push(format!(
                "$search={}",
                encode_component(&format!("\"{expression}\""))
            ));
        }
        if let Some(filter) = search_filter(query) {
            params.push(format!("$filter={}", encode_component(&filter)));
        }
        let folder = query
            .folder_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let collection = match folder {
            Some(folder) => format!("/me/mailFolders/{}/messages", encode_component(folder)),
            None => "/me/messages".to_owned(),
        };
        format!(
            "{}{}?{}",
            self.config.base_url,
            collection,
            params.join("&")
        )
    }
}

#[derive(serde::Deserialize)]
struct ProxySearchPage {
    value: Vec<GraphSearchHit>,
    #[serde(rename = "@odata.nextLink")]
    next: Option<String>,
}

/// Display name plus address of the sender.
fn sender(message: &GraphMessage) -> (Option<String>, String) {
    let Some(address) = message
        .from
        .as_ref()
        .and_then(|recipient| recipient.email_address.as_ref())
    else {
        return (None, String::new());
    };
    let name = address
        .name
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    (
        name,
        address.address.as_deref().unwrap_or("").trim().to_owned(),
    )
}

/// Bare addresses from a recipient list.
fn addresses(list: &[super::json::GraphRecipient]) -> Vec<String> {
    list.iter()
        .filter_map(|recipient| recipient.email_address.as_ref())
        .filter_map(|address| address.address.as_deref())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .collect()
}

/// `sentDateTime` (the Date-header equivalent), falling back to the arrival
/// time and only then to "now" — never inventing a date when Graph gave one.
fn sent_at(message: &GraphMessage) -> Timestamp {
    parse_date(message.sent_date_time.as_deref())
        .or_else(|| parse_date(message.received_date_time.as_deref()))
        .unwrap_or_else(Timestamp::now)
}

/// Graph ISO 8601 → fixed-offset date; empty/invalid returns `None`.
fn parse_date(raw: Option<&str>) -> Option<Timestamp> {
    let raw = raw?.trim();
    if raw.is_empty() {
        return None;
    }
    mc_shared::time::parse_instant(raw).ok()
}

/// Plain text of the message: text body directly, HTML through the parser,
/// `bodyPreview` when no body object was returned.
fn body_text(message: &GraphMessage) -> String {
    let Some(body) = &message.body else {
        return message.body_preview.clone().unwrap_or_default();
    };
    let content = body.content.as_deref().unwrap_or("");
    if is_html(message) {
        mail_parser::html_to_text(content)
    } else {
        content.to_owned()
    }
}

/// The raw HTML body, when the message has one (unsanitised by contract).
fn html_body(message: &GraphMessage) -> Option<String> {
    if !is_html(message) {
        return None;
    }
    message.body.as_ref().and_then(|body| body.content.clone())
}

/// Whether the body declares HTML.
fn is_html(message: &GraphMessage) -> bool {
    message
        .body
        .as_ref()
        .and_then(|body| body.content_type.as_deref())
        .is_some_and(|content_type| content_type.eq_ignore_ascii_case("html"))
}

/// Graph attachment metadata → the protocol-neutral shape.
fn attachment_info(attachment: &GraphAttachment) -> AttachmentInfo {
    AttachmentInfo {
        id: attachment.id.clone(),
        filename: attachment.name.as_deref().unwrap_or("").trim().to_owned(),
        mime_type: attachment
            .content_type
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("application/octet-stream")
            .to_owned(),
        size: attachment.size.unwrap_or(0),
        inline: attachment.is_inline.unwrap_or(false),
    }
}

/// Append a folder once, folding `wellKnownName` / display name into a role.
fn push_folder(
    folders: &mut Vec<FolderInfo>,
    seen: &mut std::collections::BTreeSet<String>,
    folder: &GraphFolder,
    fallback_name: &str,
) {
    if !seen.insert(folder.id.clone()) {
        return;
    }
    let display = folder
        .display_name
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(fallback_name);
    folders.push(FolderInfo {
        id: folder.id.clone(),
        name: display.to_owned(),
        role: folder_role(folder),
        unread_count: folder
            .unread_item_count
            .unwrap_or(0)
            .max(0)
            .try_into()
            .unwrap_or(u32::MAX),
    });
}

/// `wellKnownName` first; the localized display name is only a fallback.
fn folder_role(folder: &GraphFolder) -> FolderRole {
    if let Some(well_known) = folder
        .well_known_name
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let role = FolderRole::from_graph_well_known(well_known);
        if role != FolderRole::Other {
            return role;
        }
    }
    let name = folder
        .display_name
        .as_deref()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    match name.as_str() {
        "inbox" => FolderRole::Inbox,
        "sent items" | "sent" => FolderRole::Sent,
        "drafts" => FolderRole::Drafts,
        "deleted items" | "trash" => FolderRole::Trash,
        "archive" => FolderRole::Archive,
        "junk email" | "junk" => FolderRole::Junk,
        _ => FolderRole::Other,
    }
}

/// KQL value escaping: a backslash or quote must not break `subject:"…"`.
fn escape_search_value(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Text conditions become `$search`; `None` when there is no text condition.
fn search_expression(query: &MailSearchQuery) -> Option<String> {
    let mut terms = Vec::new();
    if let Some(subject) = query
        .subject
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        terms.push(format!("subject:\"{}\"", escape_search_value(subject)));
    }
    if let Some(from) = query
        .from
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        terms.push(format!("from:\"{}\"", escape_search_value(from)));
    }
    if let Some(body) = query
        .body
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        terms.push(format!("body:\"{}\"", escape_search_value(body)));
    }
    (!terms.is_empty()).then(|| terms.join(" "))
}

/// Non-text conditions become `$filter` (UTC, second precision).
fn search_filter(query: &MailSearchQuery) -> Option<String> {
    let mut filters = Vec::new();
    if query.unread_only {
        filters.push("isRead eq false".to_owned());
    }
    if let Some(since) = query.since {
        filters.push(format!("receivedDateTime ge {since:.0}"));
    }
    if let Some(before) = query.before {
        filters.push(format!("receivedDateTime lt {before:.0}"));
    }
    (!filters.is_empty()).then(|| filters.join(" and "))
}
