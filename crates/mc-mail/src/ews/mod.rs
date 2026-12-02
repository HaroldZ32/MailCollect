//! On-prem Exchange (EWS) receive/send adapter.
//!
//! Scope (C2, AC-M1-07):
//! - **on-prem Exchange 2016+ only**. Microsoft 365 retired EWS in 2026-10 and
//!   is a documented non-goal: an Office 365 host is refused at construction
//!   time with a typed `not_configured` pointing at the Graph device-code flow,
//!   so this adapter can never send M365 EWS traffic.
//! - SOAP 1.1 over HTTPS; requests are built as XML strings and parsed with
//!   `crate::autodiscover::parse_xml_document` (`quick-xml`). No SOAP crate, no
//!   WSDL codegen.
//! - Authentication: HTTP Basic (`authMode=password`) or the hand-written
//!   NTLMv2 three-step handshake in [`crate::ntlm`] (`authMode=ntlm`). Both
//!   carry the credential only in the `Authorization` header; error text is
//!   redacted and never contains the secret.
//! - Operations: `GetFolder`, `FindItem` (paged polling delta), `GetItem`
//!   (MIME + field fallback), `GetAttachment`, `UpdateItem`, `MoveItem`,
//!   `DeleteItem`, `FindItem` search and `CreateItem(SendAndSaveCopy)`.
//!
//! [`EwsTransport`] opens one session per SOAP operation. The production
//! [`EwsHttpsTransport`] owns its TLS connection for the entire session, so
//! every round of connection-bound NTLM authentication reaches the same peer.

mod https;
mod item;
mod soap;

pub use https::EwsHttpsTransport;
#[cfg(test)]
mod tests;

use jiff::Timestamp;
use std::collections::HashSet;
use std::fmt;
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;

use crate::account::{MailAccount, ParsedHttpUrl};
use crate::autodiscover::{
    XmlElement, is_office365_host, parse_ews_url, parse_xml_document, xml_attr, xml_first, xml_text,
};
use crate::errors::MailError;
use crate::ntlm::{NtlmChallenge, NtlmClient, NtlmOptions, parse_challenge};
use crate::types::{
    AttachmentData, DeleteOptions, FetchOptions, FetchResult, FolderInfo, MailFuture, MailProvider,
    MailSearchHit, MailSearchQuery, MailSource, MessageBody, MessageFlagsPatch, MessageRef,
    RawEmail, SendRequest, SendResult, SendTransport, SentCopyState, SyncCursor, VerifyOutcome,
};

/// Default time budget for the HTTPS connection, authentication and response body.
pub const DEFAULT_TIMEOUT_MS: u64 = 30_000;

/// Default page size for `FindItem` (`ewsPageSize` overrides, 1..=200).
pub const DEFAULT_PAGE_SIZE: usize = 50;

/// Hard cap on one fetch pass.
pub const MAX_FETCH_LIMIT: usize = 500;

/// `GetItem` batch size: Exchange caps the ids per call at 100, 20 leaves room.
pub const GET_ITEM_BATCH: usize = 20;

/// Overlap window for the timestamp cursor: messages sharing a timestamp are
/// re-fetched and deduped by uid upstream instead of being skipped.
pub const CURSOR_OVERLAP_MS: i64 = 5 * 60 * 1000;

/* -------------------------------- transport -------------------------------- */

/// One SOAP request; the transport owns connection pooling and TLS.
#[derive(Clone, PartialEq, Eq)]
pub struct EwsRequest {
    /// Absolute HTTPS endpoint (`.../EWS/Exchange.asmx`).
    pub url: String,
    /// Complete SOAP envelope.
    pub body: String,
    /// Header pairs in send order (`Authorization` is added by the adapter).
    pub headers: Vec<(String, String)>,
    /// Caller-declared timeout; the transport enforces it.
    pub timeout_ms: Option<u64>,
}

impl EwsRequest {
    fn authorized(mut self, value: String) -> Self {
        self.headers.push(("Authorization".to_owned(), value));
        self
    }
}

impl fmt::Debug for EwsRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EwsRequest")
            .field("body_len", &self.body.len())
            .field("timeout_ms", &self.timeout_ms)
            .finish_non_exhaustive()
    }
}

/// One SOAP response: status, headers (the NTLM challenge lives there) and the
/// body text.
#[derive(Clone, PartialEq, Eq)]
pub struct EwsResponse {
    /// HTTP status code.
    pub status: u16,
    /// Response headers, case-insensitive lookup.
    pub headers: Vec<(String, String)>,
    /// Response body (SOAP XML or an error page).
    pub body: String,
}

impl fmt::Debug for EwsResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EwsResponse")
            .field("status", &self.status)
            .field("body_len", &self.body.len())
            .finish_non_exhaustive()
    }
}

impl EwsResponse {
    /// One response header, case-insensitively.
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    fn ntlm_challenge(&self) -> NtlmChallenge {
        let mut offer = parse_challenge(None);
        for (name, value) in &self.headers {
            if !name.eq_ignore_ascii_case("www-authenticate") {
                continue;
            }
            let challenge = parse_challenge(Some(value));
            if challenge.token.is_some() {
                return challenge;
            }
            offer.offered |= challenge.offered;
        }
        offer
    }
}

/// Opens a dedicated connection for a SOAP operation, including its authentication.
pub trait EwsTransport: Send + Sync {
    /// Open a session to the configured HTTPS endpoint within the operation's time budget.
    fn open<'a>(
        &'a self,
        url: &'a str,
        timeout_ms: u64,
    ) -> MailFuture<'a, Box<dyn EwsSession + 'a>>;
}

/// One SOAP operation on one connection. A dropped connection ends the session.
pub trait EwsSession: Send {
    /// POST one SOAP envelope and read the complete response before another POST.
    fn post(&mut self, request: EwsRequest) -> MailFuture<'_, EwsResponse>;
}

/* ---------------------------------- config --------------------------------- */

/// Authentication mode understood by Exchange 2016+.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EwsAuthMode {
    /// HTTP Basic.
    Password,
    /// NTLMv2 (`NTLMSSP`) handshake.
    Ntlm,
}

impl EwsAuthMode {
    /// Stable wire spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Password => "password",
            Self::Ntlm => "ntlm",
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "password" => Some(Self::Password),
            "ntlm" => Some(Self::Ntlm),
            _ => None,
        }
    }
}

/// Resolved, validated EWS configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EwsConfig {
    /// Endpoint URL (userinfo-free, https).
    pub url: String,
    /// Host, for readable errors.
    pub host: String,
    /// Basic or NTLM.
    pub auth_mode: EwsAuthMode,
    /// Login user (`ewsUser`, default: the account address), normalized for NTLM.
    pub user: String,
    /// NTLM domain, taken from `DOMAIN\user` or `ewsDomain` for a bare user.
    pub domain: String,
    /// Time budget for one SOAP operation, including authentication.
    pub timeout_ms: u64,
    /// `FindItem` page size.
    pub page_size: usize,
}

impl EwsConfig {
    /// Read + validate the configuration out of an account.
    ///
    /// Every failure is a typed `not_configured` whose text is actionable and
    /// never echoes the URL's userinfo or the secret.
    pub fn from_account(account: &MailAccount, options: &EwsOptions) -> Result<Self, MailError> {
        let parsed = parse_on_prem_endpoint(account.config_value("ewsUrl"))?;
        let auth_raw = account.config_value("authMode").unwrap_or("password");
        let auth_mode = EwsAuthMode::parse(auth_raw).ok_or_else(|| {
            MailError::not_configured(
                "ews",
                format!(
                    "EWS 只支持 password/ntlm 认证（收到 authMode={auth_raw}）；Kerberos/OAuth 不在本版承诺内"
                ),
            )
        })?;
        let user = account
            .config_value("ewsUser")
            .unwrap_or_else(|| account.email());
        let domain = account.config_value("ewsDomain").unwrap_or("");
        let (user, domain) = match auth_mode {
            EwsAuthMode::Password => (user, domain),
            EwsAuthMode::Ntlm => match user.split_once('\\') {
                Some((prefix, user)) => (user, if prefix.is_empty() { domain } else { prefix }),
                None if user.contains('@') => (user, ""),
                None => (user, domain),
            },
        };
        let timeout_ms = options
            .timeout_ms
            .or_else(|| {
                account
                    .config_int("ewsTimeoutMs", 1_000, 120_000)
                    .and_then(|value| u64::try_from(value).ok())
            })
            .unwrap_or(DEFAULT_TIMEOUT_MS);
        let page_size = options
            .page_size
            .or_else(|| {
                account
                    .config_int("ewsPageSize", 1, 200)
                    .and_then(|value| usize::try_from(value).ok())
            })
            .unwrap_or(DEFAULT_PAGE_SIZE)
            .clamp(1, 200);
        Ok(Self {
            url: parsed.without_credentials(),
            host: parsed.host().to_owned(),
            auth_mode,
            user: user.to_owned(),
            domain: domain.to_owned(),
            timeout_ms,
            page_size,
        })
    }
}

fn parse_on_prem_endpoint(raw: Option<&str>) -> Result<ParsedHttpUrl, MailError> {
    let endpoint = parse_ews_url(raw)
        .map_err(|problem| MailError::not_configured("ews", problem.message()))?;
    let host = endpoint.host().trim_end_matches('.');
    let cloud_domain = ["office365.com", "office.com", "outlook.com", "outlook.cn"];
    if is_office365_host(host)
        || cloud_domain
            .iter()
            .any(|domain| host.eq_ignore_ascii_case(domain))
    {
        return Err(MailError::not_configured(
            "ews",
            "该域名属于 Microsoft 365：Microsoft 自 2026-10 起停用 M365 EWS，请改用 Graph 设备码登录",
        ));
    }
    Ok(endpoint)
}

/// Injection points and overrides (tests use the deterministic NTLM values).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EwsOptions {
    /// Override `ewsTimeoutMs`.
    pub timeout_ms: Option<u64>,
    /// Override `ewsPageSize`.
    pub page_size: Option<usize>,
    /// Fixed FILETIME source for NTLM (tests only).
    pub now_ms: Option<u64>,
    /// Fixed NTLM client challenge (tests only).
    pub client_challenge: Option<[u8; 8]>,
}

/* -------------------------------- the source ------------------------------- */

/// One EWS mailbox connection (stateless: one HTTPS exchange per request).
pub struct EwsSource {
    account: MailAccount,
    config: EwsConfig,
    transport: Arc<dyn EwsTransport>,
    ntlm: Option<NtlmClient>,
}

impl std::fmt::Debug for EwsSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EwsSource")
            .field("account", &self.account.id())
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl EwsSource {
    /// Build a source with the default options.
    pub fn new(account: MailAccount, transport: Arc<dyn EwsTransport>) -> Result<Self, MailError> {
        Self::with_options(account, transport, &EwsOptions::default())
    }

    /// Build a source, overriding timeout/page size and the test NTLM hooks.
    pub fn with_options(
        account: MailAccount,
        transport: Arc<dyn EwsTransport>,
        options: &EwsOptions,
    ) -> Result<Self, MailError> {
        let config = EwsConfig::from_account(&account, options)?;
        let ntlm = (config.auth_mode == EwsAuthMode::Ntlm).then(|| {
            NtlmClient::new(
                config.user.clone(),
                account.secret().expose().to_owned(),
                NtlmOptions {
                    domain: config.domain.clone(),
                    workstation: String::new(),
                    now_ms: options.now_ms,
                    client_challenge: options.client_challenge,
                },
            )
        });
        Ok(Self {
            account,
            config,
            transport,
            ntlm,
        })
    }

    /// The resolved configuration (readable; never contains the secret).
    #[must_use]
    pub fn config(&self) -> &EwsConfig {
        &self.config
    }

    /* ------------------------------ transport ------------------------------ */

    fn secrets(&self) -> [&str; 1] {
        [self.account.secret().expose()]
    }

    fn basic_header(&self) -> String {
        let credentials = format!("{}:{}", self.config.user, self.account.secret().expose());
        format!("Basic {}", BASE64.encode(credentials))
    }

    fn code_error(&self, code: &str, detail: &str) -> MailError {
        soap::code_error(code, detail, &self.secrets())
    }

    /// One SOAP operation: authenticate, POST, map HTTP/SOAP failures, parse.
    async fn soap(&self, operation: &str, body: &str) -> Result<XmlElement, MailError> {
        let headers = vec![
            (
                "Content-Type".to_owned(),
                "text/xml; charset=utf-8".to_owned(),
            ),
            ("Accept".to_owned(), "text/xml".to_owned()),
            (
                "SOAPAction".to_owned(),
                format!("\"{}{operation}\"", soap::SOAP_ACTION_PREFIX),
            ),
        ];
        let request = EwsRequest {
            url: self.config.url.clone(),
            body: soap::envelope(body),
            headers,
            timeout_ms: Some(self.config.timeout_ms),
        };
        let response = {
            let mut session = self
                .transport
                .open(&self.config.url, self.config.timeout_ms)
                .await?;
            match self.config.auth_mode {
                EwsAuthMode::Ntlm => self.ntlm_exchange(session.as_mut(), request).await?,
                EwsAuthMode::Password => {
                    session
                        .post(request.authorized(self.basic_header()))
                        .await?
                }
            }
        };
        if !(200..300).contains(&response.status) {
            return Err(self.http_error(&response));
        }
        let context = format!("EWS {operation} 响应");
        let xml = parse_xml_document(&response.body, &context)?;
        self.assert_no_fault(&xml)?;
        Ok(xml)
    }

    /// NTLMv2 three-step handshake: anonymous → Type 1 → Type 3.
    async fn ntlm_exchange(
        &self,
        session: &mut dyn EwsSession,
        request: EwsRequest,
    ) -> Result<EwsResponse, MailError> {
        let client = self
            .ntlm
            .as_ref()
            .ok_or_else(|| MailError::not_configured("ews", "NTLM 客户端没有初始化（内部错误）"))?;
        let mut response = session.post(request.clone()).await?;
        if response.status != 401 {
            return Ok(response);
        }
        let first = response.ntlm_challenge();
        if !first.offered {
            return Ok(response);
        }
        let mut challenge = first.token;
        if challenge.is_none() {
            let type1 = client.negotiate();
            response = session
                .post(request.clone().authorized(format!("NTLM {type1}")))
                .await?;
            if response.status != 401 {
                return Ok(response);
            }
            challenge = response.ntlm_challenge().token;
            if challenge.is_none() {
                return Ok(response);
            }
        }
        let Some(challenge) = challenge.as_deref() else {
            return Ok(response);
        };
        let type3 = client.authenticate(challenge)?;
        session
            .post(request.authorized(format!("NTLM {type3}")))
            .await
    }

    fn http_error(&self, response: &EwsResponse) -> MailError {
        if let Some(code) = soap::scan_response_code(&response.body) {
            let detail = soap::scan_fault_string(&response.body).unwrap_or_default();
            return self.code_error(&code, &detail);
        }
        if let Some(fault) = soap::scan_fault_string(&response.body) {
            let detail = crate::errors::redact(&fault, &self.secrets());
            return MailError::protocol(format!("EWS 返回 SOAP 错误：{detail}"));
        }
        let detail = format!(
            "EWS 请求失败：HTTP {}（{}）",
            response.status, self.config.host
        );
        match response.status {
            401 | 403 => MailError::auth(format!(
                "{detail}；请检查用户名/密码与认证方式（password/ntlm）"
            )),
            429 => MailError::rate_limited(format!("{detail}，请稍后重试")),
            404 => MailError::protocol(format!(
                "{detail}；请检查 ewsUrl 是否指向 .../EWS/Exchange.asmx"
            )),
            500..=599 => MailError::network(detail),
            _ => MailError::protocol(detail),
        }
    }

    fn assert_no_fault(&self, root: &XmlElement) -> Result<(), MailError> {
        let Some(fault) = xml_first(root, "Fault") else {
            return Ok(());
        };
        let response_code = xml_first(fault, "ResponseCode")
            .map(|element| element.text.trim().to_owned())
            .filter(|value| !value.is_empty());
        let fault_string = xml_text(fault, "faultstring").unwrap_or_default();
        if let Some(code) = response_code {
            return Err(self.code_error(&code, &fault_string));
        }
        let fault_code = xml_text(fault, "faultcode").unwrap_or_else(|| "SOAP Fault".to_owned());
        let detail = crate::errors::redact(&fault_string, &self.secrets());
        Err(MailError::protocol(format!(
            "EWS 返回 SOAP 错误（{fault_code}）：{detail}"
        )))
    }

    /* ------------------------------ operations ----------------------------- */

    async fn verify_inner(&self) -> Result<VerifyOutcome, MailError> {
        let response = self.soap("GetFolder", &soap::get_folder_inbox()).await?;
        soap::single_response(&response, "GetFolderResponse", "GetFolder", &self.secrets())?;
        let version = xml_first(&response, "ServerVersionInfo").and_then(|element| {
            if let Some(major) = xml_attr(element, "MajorVersion").filter(|value| !value.is_empty())
            {
                let minor = xml_attr(element, "MinorVersion")
                    .filter(|value| !value.is_empty())
                    .unwrap_or("0");
                return Some(format!("{major}.{minor}"));
            }
            xml_attr(element, "Version")
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        });
        let suffix = version.as_deref().map_or_else(String::new, |value| {
            if value.starts_with("Exchange") {
                format!("（{value}）")
            } else {
                format!("（Exchange {value}）")
            }
        });
        Ok(VerifyOutcome {
            detail: format!(
                "EWS 已连接：{} @ {}{suffix}",
                self.account.email(),
                self.config.host
            ),
            server: version,
        })
    }

    async fn list_folders_inner(&self) -> Result<Vec<FolderInfo>, MailError> {
        let response = self.soap("GetFolder", &soap::get_folder_list()).await?;
        let messages = soap::response_messages(&response, "GetFolderResponse");
        let mut folders = Vec::new();
        for (index, message) in messages.iter().enumerate() {
            let Some((_, role)) = soap::WELL_KNOWN_FOLDERS.get(index) else {
                continue;
            };
            // A deployment without an archive/junk folder answers
            // ErrorFolderNotFound for that well-known id: skip it, do not fail.
            if soap::message_code(message).is_some_and(|code| code != "NoError") {
                continue;
            }
            let Some(container) = xml_first(message, "Folders") else {
                continue;
            };
            let Some(folder) = container
                .children
                .iter()
                .find(|child| child.name == "Folder")
            else {
                continue;
            };
            let Some(id) =
                xml_first(folder, "FolderId").and_then(|element| xml_attr(element, "Id"))
            else {
                continue;
            };
            folders.push(FolderInfo {
                id: id.to_owned(),
                name: xml_text(folder, "DisplayName").unwrap_or_else(|| role.as_str().to_owned()),
                role: *role,
                unread_count: u32::try_from(soap::parse_integer(xml_text(folder, "UnreadCount")))
                    .unwrap_or(u32::MAX),
            });
        }
        Ok(folders)
    }

    async fn get_message_inner(&self, reference: MessageRef) -> Result<MessageBody, MailError> {
        let id = require_id(&reference.id, "EWS 读邮件")?;
        let response = self
            .soap(
                "GetItem",
                &soap::get_items(std::slice::from_ref(&id), false),
            )
            .await?;
        let message =
            soap::single_response(&response, "GetItemResponse", "GetItem", &self.secrets())?;
        let item = soap::items_of(message).first().copied().ok_or_else(|| {
            MailError::protocol(format!(
                "EWS 找不到这封邮件：{id}（可能已被移动或删除，需要重新同步）"
            ))
        })?;
        Ok(item::message_body_from_item(item, &id, reference.folder_id))
    }

    async fn get_attachment_inner(
        &self,
        reference: MessageRef,
        attachment_id: &str,
    ) -> Result<AttachmentData, MailError> {
        require_id(&reference.id, "EWS 取附件")?;
        let attachment_id = attachment_id.trim();
        if attachment_id.is_empty() {
            return Err(MailError::protocol("EWS 取附件需要非空的 AttachmentId"));
        }
        let response = self
            .soap("GetAttachment", &soap::get_attachment(attachment_id))
            .await?;
        let message = soap::single_response(
            &response,
            "GetAttachmentResponse",
            "GetAttachment",
            &self.secrets(),
        )?;
        let Some(container) = xml_first(message, "Attachments") else {
            return Err(MailError::protocol(
                "EWS GetAttachment 响应缺少 Attachments",
            ));
        };
        let Some(attachment) = xml_first(container, "FileAttachment") else {
            return Err(MailError::unsupported(
                "EWS 下载附件",
                "只支持 FileAttachment；内嵌的 ItemAttachment 需要先在 Outlook 里打开",
            ));
        };
        let encoded: String = xml_first(attachment, "Content")
            .map(|element| element.text.split_whitespace().collect())
            .unwrap_or_default();
        if encoded.is_empty() {
            return Err(MailError::protocol("EWS 返回的附件内容为空"));
        }
        let content = BASE64
            .decode(&encoded)
            .map_err(|_| MailError::protocol("EWS 返回的附件内容不是合法 base64"))?;
        let info = item::attachment_info(attachment)
            .ok_or_else(|| MailError::protocol("EWS 附件缺少 AttachmentId"))?;
        Ok(AttachmentData { info, content })
    }

    async fn set_flags_inner(
        &self,
        reference: MessageRef,
        patch: MessageFlagsPatch,
    ) -> Result<(), MailError> {
        let id = require_id(&reference.id, "EWS 设置旗标")?;
        if patch.is_empty() {
            return Ok(());
        }
        let response = self
            .soap("UpdateItem", &soap::update_flags(&id, patch))
            .await?;
        soap::single_response(
            &response,
            "UpdateItemResponse",
            "UpdateItem",
            &self.secrets(),
        )?;
        Ok(())
    }

    async fn move_message_inner(
        &self,
        reference: MessageRef,
        target_folder_id: &str,
    ) -> Result<Option<MessageRef>, MailError> {
        let id = require_id(&reference.id, "EWS 移动邮件")?;
        let target = target_folder_id.trim();
        if target.is_empty() {
            return Err(MailError::protocol("EWS 移动邮件需要目标文件夹 id"));
        }
        let response = self.soap("MoveItem", &soap::move_item(&id, target)).await?;
        let message =
            soap::single_response(&response, "MoveItemResponse", "MoveItem", &self.secrets())?;
        let moved = soap::items_of(message)
            .first()
            .and_then(|item| soap::item_id(item));
        Ok(Some(MessageRef {
            id: moved.map_or(id, str::to_owned),
            folder_id: Some(target.to_owned()),
        }))
    }

    async fn delete_inner(
        &self,
        reference: MessageRef,
        options: DeleteOptions,
    ) -> Result<(), MailError> {
        let id = require_id(&reference.id, "EWS 删除邮件")?;
        let response = self
            .soap("DeleteItem", &soap::delete_item(&id, options.permanent))
            .await?;
        soap::single_response(
            &response,
            "DeleteItemResponse",
            "DeleteItem",
            &self.secrets(),
        )?;
        Ok(())
    }

    async fn search_inner(&self, query: MailSearchQuery) -> Result<Vec<MailSearchHit>, MailError> {
        let limit = query
            .limit
            .unwrap_or(self.config.page_size)
            .clamp(1, MAX_FETCH_LIMIT);
        let folder_id = query
            .folder_id
            .clone()
            .filter(|value| !value.trim().is_empty());
        let response = self.soap("FindItem", &soap::search(&query, limit)).await?;
        let message =
            soap::single_response(&response, "FindItemResponse", "FindItem", &self.secrets())?;
        let Some(root) = xml_first(message, "RootFolder") else {
            return Ok(Vec::new());
        };
        let Some(container) = xml_first(root, "Items") else {
            return Ok(Vec::new());
        };
        Ok(container
            .children
            .iter()
            .filter_map(soap::item_id)
            .map(|id| MailSearchHit {
                id: id.to_owned(),
                folder_id: folder_id.clone(),
            })
            .collect())
    }

    async fn send_inner(&self, request: SendRequest) -> SendResult {
        let outcome = async {
            if request.mime.is_empty() {
                return Err(MailError::protocol("EWS 发信需要完整 MIME 内容"));
            }
            let mime = BASE64.encode(&request.mime);
            let response = self
                .soap("CreateItem", &soap::send(&request, &mime))
                .await?;
            let message = soap::single_response(
                &response,
                "CreateItemResponse",
                "CreateItem",
                &self.secrets(),
            )?;
            Ok::<Option<String>, MailError>(
                soap::items_of(message)
                    .first()
                    .and_then(|item| soap::item_id(item))
                    .map(str::to_owned),
            )
        }
        .await;
        match outcome {
            Ok(message_id) => SendResult::sent(
                SendTransport::Ews,
                message_id,
                SentCopyState::Server,
                "已通过 EWS 发送，并在服务器「已发送」保存副本",
            ),
            Err(error) => {
                let detail = error.message().to_owned();
                SendResult::failed(SendTransport::Ews, SentCopyState::None, detail, error)
            }
        }
    }

    /* -------------------------------- delta -------------------------------- */

    async fn find_page_inner(
        &self,
        since: Option<Timestamp>,
        offset: usize,
        max: usize,
        folder_id: Option<&str>,
    ) -> Result<FindPage, MailError> {
        let widened = since.map(soap::overlap_since);
        let response = self
            .soap(
                "FindItem",
                &soap::find_page(widened, offset, max, folder_id),
            )
            .await?;
        let message =
            soap::single_response(&response, "FindItemResponse", "FindItem", &self.secrets())?;
        let root = xml_first(message, "RootFolder")
            .ok_or_else(|| MailError::protocol("EWS FindItem 响应缺少 RootFolder"))?;
        let includes_last = xml_attr(root, "IncludesLastItemInRange")
            .map(|value| value.eq_ignore_ascii_case("true"))
            .unwrap_or(true);
        let items = xml_first(root, "Items")
            .map(|container| {
                container
                    .children
                    .iter()
                    .filter_map(|element| {
                        let id = soap::item_id(element)?;
                        let received_at = soap::parse_date(xml_text(element, "DateTimeReceived"));
                        Some(FindEntry {
                            id: id.to_owned(),
                            received_at,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        Ok(FindPage {
            items,
            includes_last,
        })
    }

    async fn get_items_inner(
        &self,
        ids: &[String],
        tolerate_errors: bool,
    ) -> Result<Vec<XmlElement>, MailError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let response = self.soap("GetItem", &soap::get_items(ids, true)).await?;
        let messages = soap::response_messages(&response, "GetItemResponse");
        let mut items = Vec::new();
        let mut first_error: Option<MailError> = None;
        for message in messages {
            if let Some(code) = soap::message_code(message).filter(|code| code != "NoError") {
                if first_error.is_none() {
                    first_error = Some(
                        self.code_error(&code, &soap::message_text(message).unwrap_or_default()),
                    );
                }
                continue;
            }
            items.extend(soap::items_of(message).into_iter().cloned());
        }
        // The sync path tolerates one item that vanished between FindItem and
        // GetItem, but a batch that yielded nothing is a real failure.
        if let Some(error) = first_error.filter(|_| items.is_empty() || !tolerate_errors) {
            return Err(error);
        }
        Ok(items)
    }

    fn item_to_raw_email(&self, item: &XmlElement) -> Option<FetchedItem> {
        let uid = soap::item_id(item)?;
        let received_at = soap::parse_date(xml_text(item, "DateTimeReceived"));
        if let Some(bytes) = original_mime(item)
            && let Some(email) =
                item::raw_email_from_mime(self.account.id(), uid, &bytes, received_at)
        {
            return Some(FetchedItem {
                email,
                received_at,
                original: Some(crate::types::OriginalMime(bytes)),
            });
        }
        let email = item::raw_email_from_item(self.account.id(), uid, item, received_at);
        Some(FetchedItem {
            email,
            received_at,
            original: None,
        })
    }

    async fn fetch_inner(&self, options: FetchOptions) -> Result<FetchResult, MailError> {
        let since = options
            .since
            .as_ref()
            .and_then(|cursor| parse_cursor(cursor.as_str()));
        let limit = options
            .limit
            .unwrap_or(self.config.page_size)
            .clamp(1, MAX_FETCH_LIMIT);
        let folder_id = options
            .folder_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());

        let mut found: Vec<FindEntry> = Vec::new();
        let mut offset = 0usize;
        let mut includes_last = true;
        loop {
            let want = self.config.page_size.min(limit.saturating_sub(found.len()));
            if want == 0 {
                break;
            }
            let page = self.find_page_inner(since, offset, want, folder_id).await?;
            let page_len = page.items.len();
            offset += page_len;
            found.extend(page.items);
            includes_last = page.includes_last;
            if page_len == 0 || includes_last {
                break;
            }
        }

        let capped = &found[..found.len().min(limit)];
        let has_more = !includes_last && capped.len() >= limit;
        let mut emails = Vec::new();
        let mut received_at_by_uid = std::collections::BTreeMap::new();
        let mut raw_mime_by_uid = std::collections::BTreeMap::new();
        let mut fetched_ids: HashSet<String> = HashSet::new();
        let mut batch_start = 0;
        while batch_start < capped.len() {
            let batch_end = (batch_start + GET_ITEM_BATCH).min(capped.len());
            let ids: Vec<String> = capped[batch_start..batch_end]
                .iter()
                .map(|entry| entry.id.clone())
                .collect();
            batch_start = batch_end;
            for item in self.get_items_inner(&ids, true).await? {
                let Some(FetchedItem {
                    email,
                    received_at,
                    original,
                }) = self.item_to_raw_email(&item)
                else {
                    continue;
                };
                if let Some(received_at) = received_at {
                    received_at_by_uid.insert(email.uid.clone(), received_at);
                }
                if let Some(id) = soap::item_id(&item) {
                    fetched_ids.insert(id.to_owned());
                }
                if let Some(bytes) = original {
                    raw_mime_by_uid.insert(email.uid.clone(), bytes);
                }
                emails.push(email);
            }
        }

        // Advance the cursor only over the contiguous, successfully fetched
        // prefix: a transient GetItem failure must retry on the next pass. An
        // item at or before the previous cursor was already stored, so a
        // vanished duplicate cannot pin the cursor forever.
        let mut cursor_at = since;
        for entry in capped {
            let succeeded = fetched_ids.contains(&entry.id);
            let already_synced = match (since, entry.received_at) {
                (Some(since), Some(received_at)) => received_at <= since,
                _ => false,
            };
            if !succeeded && !already_synced {
                break;
            }
            if succeeded
                && let Some(received_at) = entry.received_at
                && cursor_at.is_none_or(|current| received_at > current)
            {
                cursor_at = Some(received_at);
            }
        }

        Ok(FetchResult {
            emails,
            cursor: cursor_at.map(|at| SyncCursor::new(soap::format_iso(at))),
            has_more,
            received_at_by_uid,
            raw_mime_by_uid,
        })
    }
}

/// One `FindItem` hit used by the sync path.
struct FindEntry {
    id: String,
    received_at: Option<Timestamp>,
}

/// One `FindItem` page.
struct FindPage {
    items: Vec<FindEntry>,
    includes_last: bool,
}

fn require_id(raw: &str, operation: &str) -> Result<String, MailError> {
    let id = raw.trim();
    if id.is_empty() {
        return Err(MailError::protocol(format!(
            "{operation}需要非空的 EWS ItemId"
        )));
    }
    Ok(id.to_owned())
}

/// Parse a stored ISO cursor; an unparsable cursor means "first sync".
fn parse_cursor(raw: &str) -> Option<Timestamp> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    mc_shared::time::parse_instant(raw).ok()
}

impl MailSource for EwsSource {
    fn provider(&self) -> MailProvider {
        MailProvider::Ews
    }

    fn verify<'a>(&'a self) -> MailFuture<'a, VerifyOutcome> {
        Box::pin(async move { self.verify_inner().await })
    }

    fn fetch<'a>(&'a self, options: FetchOptions) -> MailFuture<'a, FetchResult> {
        Box::pin(async move { self.fetch_inner(options).await })
    }

    fn list_folders<'a>(&'a self) -> MailFuture<'a, Vec<FolderInfo>> {
        Box::pin(async move { self.list_folders_inner().await })
    }

    fn get_raw_message<'a>(
        &'a self,
        reference: MessageRef,
        _expected_uid_validity: Option<u32>,
    ) -> MailFuture<'a, Vec<u8>> {
        Box::pin(async move {
            let items = self.get_items_inner(&[reference.id], false).await?;
            let raw = items.first().and_then(original_mime).ok_or_else(|| {
                MailError::unsupported("读取邮件原件", "EWS 不提供该邮件的完整 MIME")
            })?;
            crate::mime::parse_message(&raw)?;
            Ok(raw)
        })
    }

    fn get_message<'a>(&'a self, reference: MessageRef) -> MailFuture<'a, MessageBody> {
        Box::pin(async move { self.get_message_inner(reference).await })
    }

    fn get_attachment<'a>(
        &'a self,
        reference: MessageRef,
        attachment_id: &str,
    ) -> MailFuture<'a, AttachmentData> {
        let attachment_id = attachment_id.to_owned();
        Box::pin(async move { self.get_attachment_inner(reference, &attachment_id).await })
    }

    fn set_flags<'a>(
        &'a self,
        reference: MessageRef,
        patch: MessageFlagsPatch,
    ) -> MailFuture<'a, ()> {
        Box::pin(async move { self.set_flags_inner(reference, patch).await })
    }

    fn move_message<'a>(
        &'a self,
        reference: MessageRef,
        target_folder_id: &str,
    ) -> MailFuture<'a, Option<MessageRef>> {
        let target_folder_id = target_folder_id.to_owned();
        Box::pin(async move { self.move_message_inner(reference, &target_folder_id).await })
    }

    fn delete<'a>(&'a self, reference: MessageRef, options: DeleteOptions) -> MailFuture<'a, ()> {
        Box::pin(async move { self.delete_inner(reference, options).await })
    }

    fn search<'a>(&'a self, query: MailSearchQuery) -> MailFuture<'a, Vec<MailSearchHit>> {
        Box::pin(async move { self.search_inner(query).await })
    }

    fn send_via_ews<'a>(&'a self, request: SendRequest) -> MailFuture<'a, SendResult> {
        Box::pin(async move { Ok(self.send_inner(request).await) })
    }

    fn close<'a>(&'a self) -> MailFuture<'a, ()> {
        // Stateless: one HTTPS exchange per request, nothing to release.
        Box::pin(async move { Ok(()) })
    }
}

fn original_mime(item: &XmlElement) -> Option<Vec<u8>> {
    let encoded: String = xml_first(item, "MimeContent")?
        .text
        .split_whitespace()
        .collect();
    let decoded = BASE64.decode(encoded).ok()?;
    (!decoded.is_empty()).then_some(decoded)
}

struct FetchedItem {
    email: RawEmail,
    received_at: Option<Timestamp>,
    original: Option<crate::types::OriginalMime>,
}
