//! Autodiscover and autoconfig endpoint discovery.
//!
//! Ports the v1.1 behaviour reference (`packages/core/src/mail/autodiscover.ts`)
//! onto `quick-xml` (the frozen dependency for XML in this crate):
//!
//! - probe `https://autodiscover.<domain>/autodiscover/autodiscover.xml`, then
//!   `https://<domain>/autodiscover/autodiscover.xml`;
//! - follow at most [`MAX_AUTODISCOVER_REDIRECTS`] redirects, and only to
//!   same-origin, `autodiscover.*` or Microsoft 365 hosts — the probe carries
//!   Basic credentials and must never hand them to an arbitrary host;
//! - an Exchange Online EWS URL means "use Graph", not "use EWS": the result is
//!   `kind: Graph` with **no** EWS URL;
//! - every failure is a typed [`MailError`] whose text tells the user to fill
//!   in the endpoint manually, and whose text never contains the secret.
//!
//! The network is behind [`AutodiscoverTransport`]: this crate does not depend
//! on an HTTP client, tests use a fixture transport, and production supplies a
//! `reqwest` implementation from the server layer. No test touches a socket.

use std::collections::{BTreeMap, BTreeSet};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use quick_xml::events::Event;
use quick_xml::reader::Reader;

use crate::account::{MailAccount, ParsedHttpUrl, Secret, SendConfigKeys, parse_http_url};
use crate::errors::{MailError, redact};
use crate::types::MailFuture;

/// Autodiscover request schema (Outlook 2006).
pub const AUTODISCOVER_REQUEST_SCHEMA: &str =
    "http://schemas.microsoft.com/exchange/autodiscover/outlook/requestschema/2006";
/// Autodiscover response schema the request asks for.
pub const AUTODISCOVER_RESPONSE_SCHEMA: &str =
    "http://schemas.microsoft.com/exchange/autodiscover/outlook/responseschema/2006a";
/// Default probe timeout, handed to the transport.
pub const DEFAULT_AUTODISCOVER_TIMEOUT_MS: u64 = 15_000;
/// Redirects followed at most; more is a readable error, not a loop.
pub const MAX_AUTODISCOVER_REDIRECTS: usize = 2;

/// XML nesting cap: a malicious/corrupt document must not exhaust the stack.
const MAX_XML_DEPTH: usize = 256;

/* --------------------------------- XML ----------------------------------- */

/// A parsed element: `name` is the local name (`soap:Envelope` → `Envelope`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct XmlElement {
    /// Local name, namespace prefix removed.
    pub name: String,
    /// Attribute map, prefixes removed, entities expanded.
    pub attributes: BTreeMap<String, String>,
    /// Direct children, in document order.
    pub children: Vec<XmlElement>,
    /// Direct text (no child text), entities expanded, CDATA as-is.
    pub text: String,
}

/// Parse one XML document (exactly one root element).
///
/// Tolerates the XML declaration, comments, DOCTYPE, CDATA, namespace prefixes
/// and single/double-quoted attributes. Rejects (typed `protocol` error, never
/// a panic) unclosed or mismatched tags, multiple roots and too-deep nesting.
pub fn parse_xml_document(source: &str, context: &str) -> Result<XmlElement, MailError> {
    let source = source.trim_start_matches('\u{feff}');
    let mut reader = Reader::from_str(source);
    reader.config_mut().check_end_names = true;

    let mut stack: Vec<XmlElement> = Vec::new();
    let mut root: Option<XmlElement> = None;

    loop {
        let event = reader
            .read_event()
            .map_err(|error| malformed(context, error))?;
        match event {
            Event::Start(start) => {
                if stack.len() >= MAX_XML_DEPTH {
                    return Err(malformed(
                        context,
                        format!("元素嵌套超过 {MAX_XML_DEPTH} 层"),
                    ));
                }
                stack.push(element_from_start(&start, context)?);
            }
            Event::End(end) => {
                let element = stack
                    .pop()
                    .ok_or_else(|| malformed(context, "多余的结束标签"))?;
                let end_name = end.local_name().into_inner();
                if element.name != end_name {
                    return Err(malformed(
                        context,
                        format!("结束标签 </{end_name}> 与 <{}> 不匹配", element.name),
                    ));
                }
                match stack.last_mut() {
                    Some(parent) => parent.children.push(element),
                    None => {
                        if root.is_some() {
                            return Err(malformed(context, "存在多个根元素"));
                        }
                        root = Some(element);
                    }
                }
            }
            Event::Empty(start) => {
                let element = element_from_start(&start, context)?;
                match stack.last_mut() {
                    Some(parent) => parent.children.push(element),
                    None => {
                        if root.is_some() {
                            return Err(malformed(context, "存在多个根元素"));
                        }
                        root = Some(element);
                    }
                }
            }
            Event::Text(text) => {
                if let Some(top) = stack.last_mut() {
                    top.text.push_str(&text.into_inner());
                }
            }
            Event::CData(data) => {
                if let Some(top) = stack.last_mut() {
                    top.text.push_str(&data.into_inner());
                }
            }
            Event::GeneralRef(reference) => {
                if let Some(top) = stack.last_mut() {
                    top.text
                        .push_str(&resolve_reference(reference.into_inner().as_ref()));
                }
            }
            Event::Eof => break,
            // Declarations, comments, PIs and DOCTYPE carry nothing we need.
            _ => {}
        }
    }

    if let Some(open) = stack.last() {
        return Err(malformed(context, format!("元素 <{}> 没有闭合", open.name)));
    }
    root.ok_or_else(|| malformed(context, "没有根元素"))
}

/// First direct child with that local name.
#[must_use]
pub fn xml_child<'a>(element: &'a XmlElement, name: &str) -> Option<&'a XmlElement> {
    element.children.iter().find(|child| child.name == name)
}

/// First descendant with that local name, excluding `element` itself.
#[must_use]
pub fn xml_first<'a>(element: &'a XmlElement, name: &str) -> Option<&'a XmlElement> {
    for child in &element.children {
        if child.name == name {
            return Some(child);
        }
        if let Some(nested) = xml_first(child, name) {
            return Some(nested);
        }
    }
    None
}

/// Every descendant with that local name, in document order.
#[must_use]
pub fn xml_all<'a>(element: &'a XmlElement, name: &str) -> Vec<&'a XmlElement> {
    fn visit<'a>(node: &'a XmlElement, name: &str, found: &mut Vec<&'a XmlElement>) {
        for child in &node.children {
            if child.name == name {
                found.push(child);
            }
            visit(child, name, found);
        }
    }
    let mut found = Vec::new();
    visit(element, name, &mut found);
    found
}

/// Trimmed non-empty direct text of the first descendant with that name.
#[must_use]
pub fn xml_text(element: &XmlElement, name: &str) -> Option<String> {
    let child = xml_first(element, name)?;
    let text = child.text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

/// Trimmed direct text of the element itself.
#[must_use]
pub fn xml_value(element: &XmlElement) -> String {
    element.text.trim().to_owned()
}

/// An attribute value, if present.
#[must_use]
pub fn xml_attr<'a>(element: &'a XmlElement, name: &str) -> Option<&'a str> {
    element.attributes.get(name).map(String::as_str)
}

/// Escape text/attributes so user input can never become structure.
#[must_use]
pub fn xml_escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            other => out.push(other),
        }
    }
    out
}

fn element_from_start(
    start: &quick_xml::events::BytesStart<'_>,
    context: &str,
) -> Result<XmlElement, MailError> {
    let name = start.local_name().into_inner().to_owned();
    if name.is_empty() {
        return Err(malformed(context, "标签名称为空"));
    }
    let mut attributes = BTreeMap::new();
    for attribute in start.attributes() {
        let attribute = attribute.map_err(|error| malformed(context, error))?;
        let key = attribute.key.local_name().into_inner().to_owned();
        attributes.insert(key, unescape_xml(attribute.value.as_ref()));
    }
    Ok(XmlElement {
        name,
        attributes,
        children: Vec::new(),
        text: String::new(),
    })
}

/// Resolve one `&ref;` body (`amp`, `#65`, `#x41`). Unknown refs stay literal,
/// matching the reference behaviour of not swallowing prose.
fn resolve_reference(name: &str) -> String {
    if let Some(hex) = name.strip_prefix("#x").or_else(|| name.strip_prefix("#X")) {
        return u32::from_str_radix(hex, 16)
            .ok()
            .and_then(char::from_u32)
            .map_or_else(|| format!("&{name};"), String::from);
    }
    if let Some(decimal) = name.strip_prefix('#') {
        return decimal
            .parse::<u32>()
            .ok()
            .and_then(char::from_u32)
            .map_or_else(|| format!("&{name};"), String::from);
    }
    match name {
        "amp" => "&".to_owned(),
        "lt" => "<".to_owned(),
        "gt" => ">".to_owned(),
        "quot" => "\"".to_owned(),
        "apos" => "'".to_owned(),
        _ => format!("&{name};"),
    }
}

/// Expand the predefined and numeric references an attribute value may carry.
fn unescape_xml(raw: &str) -> String {
    if !raw.contains('&') {
        return raw.to_owned();
    }
    let bytes = raw.as_bytes();
    let mut out = String::with_capacity(raw.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'&'
            && let Some(offset) = raw[index + 1..].find(';')
        {
            let end = index + 1 + offset;
            let name = &raw[index + 1..end];
            if !name.is_empty() && name.len() <= 16 {
                out.push_str(&resolve_reference(name));
                index = end + 1;
                continue;
            }
        }
        let character = raw[index..].chars().next().expect("index is a boundary");
        out.push(character);
        index += character.len_utf8();
    }
    out
}

fn malformed(context: &str, detail: impl std::fmt::Display) -> MailError {
    MailError::protocol(format!("{context} 解析失败：{detail}"))
}

/* ------------------------------ Autodiscover ----------------------------- */

/// The probe's conclusion: on-prem Exchange (EWS) or Exchange Online (Graph).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AutodiscoverKind {
    Ews,
    Graph,
}

impl AutodiscoverKind {
    /// Stable wire spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ews => "ews",
            Self::Graph => "graph",
        }
    }
}

/// A successful Autodiscover conclusion.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AutodiscoverResult {
    pub kind: AutodiscoverKind,
    /// Present only for `kind: Ews`; Exchange Online must not get EWS traffic.
    pub ews_url: Option<String>,
    pub server: Option<String>,
    pub server_version: Option<String>,
    /// Readable conclusion for the user/wizard.
    pub detail: String,
}

/// Why an EWS URL was rejected. Every branch's user text refuses to echo the
/// URL, because the URL itself may embed a credential.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EwsUrlProblem {
    Missing,
    Invalid,
    Credentials,
}

impl EwsUrlProblem {
    /// Error message for manual configuration paths (`not_configured`).
    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::Missing => "缺少 ewsUrl（先跑 Autodiscover，或手工填写）",
            Self::Invalid => "ewsUrl 不是合法的 https 地址（Exchange 2016+ 拒绝明文 EWS）",
            Self::Credentials => "ewsUrl 不得包含用户名或密码：凭据只能走加密的 secret store",
        }
    }

    /// Error message for response/redirect paths (`protocol`).
    #[must_use]
    pub const fn probe_message(self) -> &'static str {
        match self {
            Self::Missing => "Autodiscover 响应里没有 EWS URL；可以手工填写 EWS 端点后继续",
            Self::Invalid => {
                "Autodiscover 返回的 EWS URL 不是合法的 https 地址；请手工填写 EWS 端点"
            }
            Self::Credentials => {
                "Autodiscover 返回的 EWS URL 不得包含用户名或密码：凭据只能走加密的 secret store；请手工填写不含凭据的 EWS 端点"
            }
        }
    }
}

/// Parse an EWS endpoint: an absolute **https** URL with **no** embedded
/// credentials.
///
/// Credentials are rejected rather than stripped: silently stripping would make
/// the user believe the `user:pass@` in the URL is in effect.
pub fn parse_ews_url(raw: Option<&str>) -> Result<ParsedHttpUrl, EwsUrlProblem> {
    let raw = match raw {
        Some(value) if !value.trim().is_empty() => value.trim(),
        _ => return Err(EwsUrlProblem::Missing),
    };
    let url = parse_http_url(raw).ok_or(EwsUrlProblem::Invalid)?;
    if url.scheme() != "https" {
        return Err(EwsUrlProblem::Invalid);
    }
    if url.has_credentials() {
        return Err(EwsUrlProblem::Credentials);
    }
    Ok(url)
}

/// Whether the host belongs to Microsoft 365 / Exchange Online.
///
/// Hitting one of these means "use Microsoft Graph device code", never EWS:
/// Microsoft turns off EWS for M365 in 2026-10.
#[must_use]
pub fn is_office365_host(host: &str) -> bool {
    let host = host.trim().to_ascii_lowercase();
    host == "outlook.office365.com"
        || host == "outlook.office.com"
        || host == "partner.outlook.cn"
        || host.ends_with(".office365.com")
        || host.ends_with(".office.com")
        || host.ends_with(".outlook.com")
        || host.ends_with(".outlook.cn")
}

/// The standard probe order: `autodiscover.<domain>` first, then the bare domain.
pub fn autodiscover_endpoints(email: &str) -> Result<Vec<String>, MailError> {
    let email = email.trim();
    let at = email
        .rfind('@')
        .filter(|index| *index > 0 && index + 1 < email.len());
    let domain = at
        .map(|index| email[index + 1..].trim().to_ascii_lowercase())
        .filter(|domain| !domain.is_empty())
        .ok_or_else(|| {
            MailError::not_configured(
                "ews",
                "Autodiscover 需要一个完整邮箱地址（形如 user@example.com）",
            )
        })?;
    Ok(vec![
        format!("https://autodiscover.{domain}/autodiscover/autodiscover.xml"),
        format!("https://{domain}/autodiscover/autodiscover.xml"),
    ])
}

/// The standard Outlook Autodiscover request body (email escaped).
#[must_use]
pub fn build_autodiscover_request_xml(email: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n\
         <Autodiscover xmlns=\"{AUTODISCOVER_REQUEST_SCHEMA}\">\n  \
         <Request>\n    \
         <EMailAddress>{}</EMailAddress>\n    \
         <AcceptableResponseSchema>{AUTODISCOVER_RESPONSE_SCHEMA}</AcceptableResponseSchema>\n  \
         </Request>\n\
         </Autodiscover>",
        xml_escape(email)
    )
}

/// One probe request, fully assembled for transport.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpTextRequest {
    pub url: String,
    /// POST body.
    pub body: String,
    /// Header pairs in send order; carries `Authorization: Basic` only when a
    /// secret was supplied.
    pub headers: Vec<(String, String)>,
    /// Caller-declared timeout; the transport enforces it (and maps a timeout
    /// onto a retryable `network` error).
    pub timeout_ms: Option<u64>,
}

/// One probe response: status plus raw body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpTextResponse {
    pub status: u16,
    pub body: String,
}

/// The network seam: production supplies a `reqwest` implementation, tests a
/// fixture. This crate never opens a socket itself.
pub trait AutodiscoverTransport: Send + Sync {
    /// POST one Autodiscover request.
    fn post<'a>(&'a self, request: HttpTextRequest) -> MailFuture<'a, HttpTextResponse>;
}

/// A probe input.
#[derive(Clone, Copy, Debug)]
pub struct AutodiscoverRequest<'a> {
    pub email: &'a str,
    /// Only ever used for `Authorization: Basic`; error text is redacted.
    pub secret: Option<&'a Secret>,
}

/// Probe tuning knobs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AutodiscoverOptions {
    /// Override the derived endpoints (tests / unusual deployments).
    pub endpoints: Option<Vec<String>>,
    /// Timeout handed to the transport.
    pub timeout_ms: Option<u64>,
}

/// Probe Autodiscover for an address and return an EWS endpoint or the
/// "use Graph" conclusion.
///
/// Any failure is a readable typed error whose text points at manual
/// configuration, so the wizard can always fall back to hand-entered values.
pub async fn discover<A: AutodiscoverTransport + ?Sized>(
    transport: &A,
    request: AutodiscoverRequest<'_>,
    options: &AutodiscoverOptions,
) -> Result<AutodiscoverResult, MailError> {
    let email = request.email.trim();
    let endpoints = match &options.endpoints {
        Some(endpoints) => endpoints.clone(),
        None => autodiscover_endpoints(email)?,
    };
    let secret = request
        .secret
        .map(Secret::expose)
        .filter(|value| !value.is_empty());
    let secrets: Vec<&str> = secret.into_iter().collect();
    let body = build_autodiscover_request_xml(email);
    let mut headers = vec![
        (
            "Content-Type".to_owned(),
            "text/xml; charset=utf-8".to_owned(),
        ),
        ("Accept".to_owned(), "text/xml".to_owned()),
    ];
    if let Some(secret) = secret {
        let credentials = BASE64.encode(format!("{email}:{secret}").as_bytes());
        headers.push(("Authorization".to_owned(), format!("Basic {credentials}")));
    }

    let mut visited: BTreeSet<String> = BTreeSet::new();
    let mut last_error: Option<MailError> = None;

    for endpoint in endpoints {
        let mut target = Some(endpoint);
        let mut redirects = 0usize;
        while let Some(url) = target {
            if !visited.insert(url.clone()) {
                target = None;
                continue;
            }
            let response = transport
                .post(HttpTextRequest {
                    url: url.clone(),
                    body: body.clone(),
                    headers: headers.clone(),
                    timeout_ms: options.timeout_ms,
                })
                .await;
            let response = match response {
                Ok(response) => response,
                Err(error) => {
                    last_error = Some(error);
                    target = None;
                    continue;
                }
            };

            if !(200..300).contains(&response.status) {
                last_error = Some(status_error(&url, response.status));
                target = None;
                continue;
            }

            let outcome = match parse_autodiscover_response(&response.body, &secrets) {
                Ok(outcome) => outcome,
                Err(error) => {
                    last_error = Some(error);
                    target = None;
                    continue;
                }
            };
            if let Some(result) = outcome.result {
                return Ok(result);
            }
            let Some(redirect) = outcome.redirect else {
                last_error = Some(MailError::protocol(
                    "Autodiscover 响应无法识别（既不是结果也不是重定向）；可以手工填写 EWS URL 后继续",
                ));
                target = None;
                continue;
            };
            if redirects >= MAX_AUTODISCOVER_REDIRECTS {
                last_error = Some(MailError::protocol(format!(
                    "Autodiscover 重定向超过 {MAX_AUTODISCOVER_REDIRECTS} 跳；可以手工填写 EWS URL 后继续"
                )));
                target = None;
                continue;
            }
            let redirect_url = match parse_ews_url(Some(&redirect)) {
                Ok(url) => url,
                Err(problem) => {
                    last_error = Some(MailError::protocol(format!(
                        "{}；可以手工填写 EWS URL 后继续",
                        problem.probe_message()
                    )));
                    target = None;
                    continue;
                }
            };
            if !is_allowed_redirect(&url, &redirect_url) {
                last_error = Some(MailError::protocol(
                    "Autodiscover 重定向目标不在允许的主机列表内（只允许同源、autodiscover.* 或 Microsoft 365 主机）；可以手工填写 EWS URL 后继续",
                ));
                target = None;
                continue;
            }
            redirects += 1;
            target = Some(redirect_url.without_credentials());
        }
    }

    let fallback = last_error.unwrap_or_else(|| {
        MailError::protocol("Autodiscover 没有可用结果；请手工填写 EWS URL 后继续")
    });
    Err(MailError::new(
        fallback.code(),
        format!(
            "{}；自动探测失败，请手工填写 EWS URL（并选择 password/ntlm 认证）后继续",
            fallback.message()
        ),
    )
    .with_retryable(fallback.retryable()))
}

/// Probe starting from an account: a manually configured `ewsUrl` short-circuits
/// the network entirely.
///
/// This is the single path the wizard and the settings page share, so "auto"
/// and "manual" can never diverge.
pub async fn autodiscover_for_account<A: AutodiscoverTransport + ?Sized>(
    transport: &A,
    account: &MailAccount,
    options: &AutodiscoverOptions,
) -> Result<AutodiscoverResult, MailError> {
    if let Some(configured) = account.config_value(SendConfigKeys::EWS_URL) {
        let url = parse_ews_url(Some(configured))
            .map_err(|problem| MailError::not_configured("ews", problem.message()))?;
        let host = url.host();
        if is_office365_host(host) {
            return Ok(AutodiscoverResult {
                kind: AutodiscoverKind::Graph,
                ews_url: None,
                server: None,
                server_version: None,
                detail: format!(
                    "手工填写的 EWS URL 指向 Exchange Online（{host}）：请改用 Microsoft Graph 设备码登录"
                ),
            });
        }
        let endpoint = url.without_credentials();
        return Ok(AutodiscoverResult {
            kind: AutodiscoverKind::Ews,
            ews_url: Some(endpoint.clone()),
            server: Some(host.to_owned()),
            server_version: None,
            detail: format!("使用手工填写的 EWS 端点：{endpoint}"),
        });
    }
    discover(
        transport,
        AutodiscoverRequest {
            email: account.email(),
            secret: Some(account.secret()),
        },
        options,
    )
    .await
}

/* ------------------------------- internals ------------------------------- */

struct ProbeOutcome {
    result: Option<AutodiscoverResult>,
    /// Redirect target to follow; `None` means "no redirect".
    redirect: Option<String>,
}

/// Parse one Autodiscover response: Redirect → Error → Protocol (Type=EXCH).
fn parse_autodiscover_response(text: &str, secrets: &[&str]) -> Result<ProbeOutcome, MailError> {
    let xml = parse_xml_document(text, "Autodiscover 响应")?;

    if let Some(redirect) = xml_first(&xml, "Redirect") {
        let target = xml_value(redirect);
        if target.is_empty() {
            return Err(MailError::protocol("Autodiscover 返回了空的重定向地址"));
        }
        return Ok(ProbeOutcome {
            result: None,
            redirect: Some(target),
        });
    }

    if let Some(error) = xml_first(&xml, "Error") {
        let code = xml_attr(error, "ErrorCode").unwrap_or("未知");
        let message = xml_attr(error, "Message")
            .map(str::to_owned)
            .unwrap_or_else(|| xml_value(error));
        let detail = redact(&message, secrets);
        let detail = if detail.trim().is_empty() {
            String::new()
        } else {
            format!("：{}", detail.trim())
        };
        return Err(MailError::protocol(format!(
            "Autodiscover 返回错误（{code}）{detail}；可以手工填写 EWS URL、认证方式与 SMTP 参数后继续"
        )));
    }

    let protocols = xml_all(&xml, "Protocol");
    if protocols.is_empty() {
        return Err(MailError::protocol(
            "Autodiscover 响应里没有 Protocol 节点；可以手工填写 EWS URL 后继续",
        ));
    }
    let exchange: &XmlElement = protocols
        .iter()
        .find(|protocol| {
            xml_text(protocol, "Type")
                .or_else(|| xml_attr(protocol, "Type").map(str::to_owned))
                .is_some_and(|kind| kind.eq_ignore_ascii_case("EXCH"))
        })
        .copied()
        .unwrap_or(protocols[0]);

    let server = xml_text(exchange, "Server");
    let server_version = xml_text(exchange, "ServerVersion");
    let ews_url_text = xml_text(exchange, "EwsUrl")
        .or_else(|| xml_text(exchange, "ExternalEwsUrl"))
        .or_else(|| xml_text(exchange, "InternalEwsUrl"));
    let ews_url = parse_ews_url(ews_url_text.as_deref())
        .map_err(|problem| MailError::protocol(problem.probe_message()))?;
    let host = ews_url.host();

    if is_office365_host(host) {
        return Ok(ProbeOutcome {
            result: Some(AutodiscoverResult {
                kind: AutodiscoverKind::Graph,
                ews_url: None,
                server,
                server_version,
                detail: format!(
                    "识别到 Exchange Online（{host}）：请改用 Microsoft Graph 设备码登录，不要走 EWS"
                ),
            }),
            redirect: None,
        });
    }

    let endpoint = ews_url.without_credentials();
    Ok(ProbeOutcome {
        result: Some(AutodiscoverResult {
            kind: AutodiscoverKind::Ews,
            ews_url: Some(endpoint.clone()),
            server,
            server_version,
            detail: format!("已找到本地 Exchange EWS 端点：{endpoint}"),
        }),
        redirect: None,
    })
}

/// Redirect allowlist: same origin, or an `autodiscover.*` / Microsoft 365
/// host. The probe carries Basic credentials, so an arbitrary https host is
/// refused and the user is told to enter the endpoint by hand.
fn is_allowed_redirect(source: &str, target: &ParsedHttpUrl) -> bool {
    let Some(source_url) = parse_http_url(source) else {
        return false;
    };
    if source_url.origin() == target.origin() {
        return true;
    }
    let host = target.host().to_ascii_lowercase();
    host.starts_with("autodiscover.") || is_office365_host(&host)
}

fn status_error(url: &str, status: u16) -> MailError {
    let host = parse_http_url(url).map(|parsed| parsed.host().to_owned());
    let host_suffix = host
        .as_deref()
        .map(|host| format!("，{host}"))
        .unwrap_or_default();
    match status {
        401 | 403 => MailError::auth(format!(
            "Autodiscover 拒绝认证（HTTP {status}{host_suffix}）：请检查邮箱地址与密码，或手工填写 EWS URL 后继续"
        )),
        500..=599 => MailError::network(format!(
            "Autodiscover 服务器暂时不可用（HTTP {status}{host_suffix}）：可以手工填写 EWS URL 后继续"
        )),
        _ => MailError::protocol(format!(
            "Autodiscover 端点返回 HTTP {status}{host_suffix}；可以手工填写 EWS URL 后继续"
        )),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;

    use super::*;
    use crate::types::MailProvider;

    const SECRET: &str = "s3cret-autodiscover-pass";

    struct FixtureTransport {
        responses: Mutex<VecDeque<Result<HttpTextResponse, MailError>>>,
        requests: Mutex<Vec<HttpTextRequest>>,
    }

    impl FixtureTransport {
        fn new(responses: Vec<Result<HttpTextResponse, MailError>>) -> Self {
            Self {
                responses: Mutex::new(responses.into()),
                requests: Mutex::new(Vec::new()),
            }
        }

        fn requests(&self) -> Vec<HttpTextRequest> {
            self.requests.lock().expect("lock").clone()
        }
    }

    impl AutodiscoverTransport for FixtureTransport {
        fn post<'a>(&'a self, request: HttpTextRequest) -> MailFuture<'a, HttpTextResponse> {
            self.requests.lock().expect("lock").push(request);
            let next = self
                .responses
                .lock()
                .expect("lock")
                .pop_front()
                .unwrap_or_else(|| Err(MailError::protocol("fixture 响应已用尽")));
            Box::pin(async move { next })
        }
    }

    fn ok(body: &str) -> Result<HttpTextResponse, MailError> {
        Ok(HttpTextResponse {
            status: 200,
            body: body.to_owned(),
        })
    }

    fn failed(status: u16) -> Result<HttpTextResponse, MailError> {
        Ok(HttpTextResponse {
            status,
            body: String::new(),
        })
    }

    fn autodiscover_xml(protocol: &str) -> String {
        format!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
             <Autodiscover xmlns=\"http://schemas.microsoft.com/exchange/autodiscover/responseschema/2006\">\
             <Response xmlns=\"http://schemas.microsoft.com/exchange/autodiscover/outlook/responseschema/2006a\">\
             {protocol}\
             </Response></Autodiscover>"
        )
    }

    fn exch_protocol(ews_url: &str, server: &str) -> String {
        format!(
            "<Account><AccountType>email</AccountType><Action>settings</Action>\
             <Protocol><Type>EXCH</Type><Server>{server}</Server>\
             <ServerVersion>15.1.2507.6</ServerVersion><EwsUrl>{ews_url}</EwsUrl></Protocol></Account>"
        )
    }

    fn exch_response(ews_url: &str, server: &str) -> String {
        autodiscover_xml(&exch_protocol(ews_url, server))
    }

    fn email() -> AutodiscoverRequest<'static> {
        AutodiscoverRequest {
            email: "user@example.com",
            secret: None,
        }
    }

    fn with_secret(secret: &Secret) -> AutodiscoverRequest<'_> {
        AutodiscoverRequest {
            email: "user@example.com",
            secret: Some(secret),
        }
    }

    async fn run(transport: &FixtureTransport) -> Result<AutodiscoverResult, MailError> {
        discover(transport, email(), &AutodiscoverOptions::default()).await
    }

    #[test]
    fn endpoints_follow_the_outlook_order() {
        let endpoints = autodiscover_endpoints(" User@Corp.Example.COM ").expect("endpoints");
        assert_eq!(
            endpoints,
            vec![
                "https://autodiscover.corp.example.com/autodiscover/autodiscover.xml".to_owned(),
                "https://corp.example.com/autodiscover/autodiscover.xml".to_owned(),
            ]
        );
        for invalid in ["not-an-email", "user@", "@example.com", ""] {
            let error = autodiscover_endpoints(invalid).expect_err("invalid email");
            assert_eq!(error.code(), crate::errors::MailErrorCode::NotConfigured);
        }
    }

    #[test]
    fn request_xml_is_standard_and_escaped() {
        let xml = build_autodiscover_request_xml("a&b@example.com");
        assert!(xml.contains("<EMailAddress>a&amp;b@example.com</EMailAddress>"));
        assert!(xml.contains(AUTODISCOVER_REQUEST_SCHEMA));
        assert!(xml.contains(AUTODISCOVER_RESPONSE_SCHEMA));
        let parsed = parse_xml_document(&xml, "请求").expect("request parses");
        assert_eq!(parsed.name, "Autodiscover");
        assert_eq!(
            xml_text(&parsed, "EMailAddress").as_deref(),
            Some("a&b@example.com")
        );
    }

    #[tokio::test]
    async fn probe_sends_basic_auth_only_with_a_secret() {
        let secret = Secret::new(SECRET);
        let transport = FixtureTransport::new(vec![ok(&exch_response(
            "https://mail.example.com/EWS/Exchange.asmx",
            "mail.example.com",
        ))]);
        discover(
            &transport,
            with_secret(&secret),
            &AutodiscoverOptions::default(),
        )
        .await
        .expect("probe");
        let requests = transport.requests();
        let request = requests.first().expect("request");
        assert_eq!(
            request.url,
            "https://autodiscover.example.com/autodiscover/autodiscover.xml"
        );
        let authorization = request
            .headers
            .iter()
            .find(|(name, _)| name == "Authorization")
            .map(|(_, value)| value.as_str());
        let expected = format!(
            "Basic {}",
            BASE64.encode(format!("user@example.com:{SECRET}"))
        );
        assert_eq!(authorization, Some(expected.as_str()));
        assert!(request.body.contains("user@example.com"));

        let transport = FixtureTransport::new(vec![ok(&exch_response(
            "https://mail.example.com/EWS/Exchange.asmx",
            "mail.example.com",
        ))]);
        discover(&transport, email(), &AutodiscoverOptions::default())
            .await
            .expect("probe");
        assert!(
            !transport.requests()[0]
                .headers
                .iter()
                .any(|(name, _)| name == "Authorization")
        );
    }

    #[tokio::test]
    async fn local_exchange_returns_the_ews_endpoint() {
        let transport = FixtureTransport::new(vec![ok(&exch_response(
            "https://mail.example.com/EWS/Exchange.asmx",
            "mail.example.com",
        ))]);
        let result = run(&transport).await.expect("result");
        assert_eq!(result.kind, AutodiscoverKind::Ews);
        assert_eq!(
            result.ews_url.as_deref(),
            Some("https://mail.example.com/EWS/Exchange.asmx")
        );
        assert_eq!(result.server.as_deref(), Some("mail.example.com"));
        assert_eq!(result.server_version.as_deref(), Some("15.1.2507.6"));
        assert!(result.detail.contains("EWS 端点"));
    }

    #[tokio::test]
    async fn office365_is_reported_as_graph_without_an_ews_url() {
        let transport = FixtureTransport::new(vec![ok(&exch_response(
            "https://outlook.office365.com/EWS/Exchange.asmx",
            "outlook.office365.com",
        ))]);
        let result = run(&transport).await.expect("result");
        assert_eq!(result.kind, AutodiscoverKind::Graph);
        assert_eq!(result.ews_url, None);
        assert!(result.detail.contains("Graph"));
    }

    #[tokio::test]
    async fn external_and_internal_ews_url_are_accepted() {
        for element in ["ExternalEwsUrl", "InternalEwsUrl"] {
            let protocol = format!(
                "<Protocol><Type>EXCH</Type><Server>mail.example.com</Server>\
                 <{element}>https://mail.example.com/EWS/Exchange.asmx</{element}></Protocol>"
            );
            let transport = FixtureTransport::new(vec![ok(&autodiscover_xml(&protocol))]);
            let result = run(&transport).await.expect("result");
            assert_eq!(
                result.ews_url.as_deref(),
                Some("https://mail.example.com/EWS/Exchange.asmx"),
                "{element}"
            );
        }
    }

    #[tokio::test]
    async fn redirects_are_followed_up_to_the_limit() {
        let redirect = autodiscover_xml(
            "<Redirect>https://autodiscover.contoso.example.net/autodiscover/autodiscover.xml</Redirect>",
        );
        let transport = FixtureTransport::new(vec![
            ok(&redirect),
            ok(&exch_response(
                "https://mail.contoso.example.net/EWS/Exchange.asmx",
                "mail.contoso.example.net",
            )),
        ]);
        let result = run(&transport).await.expect("result");
        assert!(result.ews_url.is_some());
        assert_eq!(transport.requests().len(), 2);
        assert_eq!(
            transport.requests()[1].url,
            "https://autodiscover.contoso.example.net/autodiscover/autodiscover.xml"
        );
    }

    #[tokio::test]
    async fn redirect_loops_are_cut_and_reported() {
        let redirect = autodiscover_xml(
            "<Redirect>https://autodiscover.example.com/autodiscover/autodiscover.xml</Redirect>",
        );
        let transport = FixtureTransport::new(vec![ok(&redirect)]);
        let error = discover(
            &transport,
            email(),
            &AutodiscoverOptions {
                endpoints: Some(vec![
                    "https://autodiscover.example.com/autodiscover/autodiscover.xml".to_owned(),
                ]),
                timeout_ms: None,
            },
        )
        .await
        .expect_err("loop");
        assert_eq!(transport.requests().len(), 1);
        assert!(error.message().contains("手工填写"));
    }

    #[tokio::test]
    async fn too_many_redirects_is_a_protocol_error() {
        fn redirect_to(url: &str) -> String {
            autodiscover_xml(&format!("<Redirect>{url}</Redirect>"))
        }
        let transport = FixtureTransport::new(vec![
            ok(&redirect_to("https://autodiscover.a.example.com/x")),
            ok(&redirect_to("https://autodiscover.b.example.com/x")),
            ok(&redirect_to("https://autodiscover.c.example.com/x")),
        ]);
        let error = discover(
            &transport,
            email(),
            &AutodiscoverOptions {
                endpoints: Some(vec![
                    "https://autodiscover.example.com/autodiscover/autodiscover.xml".to_owned(),
                ]),
                timeout_ms: None,
            },
        )
        .await
        .expect_err("too many redirects");
        assert_eq!(error.code(), crate::errors::MailErrorCode::Protocol);
        assert!(error.message().contains("重定向超过"));
        assert_eq!(transport.requests().len(), 3);
    }

    #[tokio::test]
    async fn redirect_to_an_unlisted_host_is_refused() {
        let redirect = autodiscover_xml(
            "<Redirect>https://evil.example.net/autodiscover/autodiscover.xml</Redirect>",
        );
        let transport = FixtureTransport::new(vec![ok(&redirect)]);
        let error = discover(
            &transport,
            email(),
            &AutodiscoverOptions {
                endpoints: Some(vec![
                    "https://autodiscover.example.com/autodiscover/autodiscover.xml".to_owned(),
                ]),
                timeout_ms: None,
            },
        )
        .await
        .expect_err("refused");
        assert_eq!(transport.requests().len(), 1);
        assert!(error.message().contains("不在允许的主机列表内"));
    }

    #[tokio::test]
    async fn redirect_with_credentials_is_refused_without_echoing_them() {
        let redirect = autodiscover_xml(
            "<Redirect>https://user:hunter2@autodiscover.example.com/x</Redirect>",
        );
        let transport = FixtureTransport::new(vec![ok(&redirect)]);
        let error = discover(
            &transport,
            email(),
            &AutodiscoverOptions {
                endpoints: Some(vec![
                    "https://autodiscover.example.com/autodiscover/autodiscover.xml".to_owned(),
                ]),
                timeout_ms: None,
            },
        )
        .await
        .expect_err("refused");
        assert!(error.message().contains("不得包含用户名或密码"));
        assert!(!error.message().contains("hunter2"));
        assert!(!error.message().contains("user:"));
    }

    #[tokio::test]
    async fn http_statuses_map_onto_typed_errors() {
        let cases = [
            (401, crate::errors::MailErrorCode::Auth, false),
            (403, crate::errors::MailErrorCode::Auth, false),
            (500, crate::errors::MailErrorCode::Network, true),
            (400, crate::errors::MailErrorCode::Protocol, false),
        ];
        for (status, code, retryable) in cases {
            let transport = FixtureTransport::new(vec![failed(status)]);
            let error = discover(
                &transport,
                email(),
                &AutodiscoverOptions {
                    endpoints: Some(vec!["https://autodiscover.example.com/x".to_owned()]),
                    timeout_ms: None,
                },
            )
            .await
            .expect_err("status error");
            assert_eq!(error.code(), code, "HTTP {status}");
            assert_eq!(error.retryable(), retryable, "HTTP {status}");
            assert!(error.message().contains("手工填写"));
        }
    }

    #[tokio::test]
    async fn transport_timeout_stays_retryable_and_points_at_manual_config() {
        let transport = FixtureTransport::new(vec![Err(MailError::timeout(
            "Autodiscover",
            Some("autodiscover.example.com"),
        ))]);
        let error = discover(
            &transport,
            email(),
            &AutodiscoverOptions {
                endpoints: Some(vec!["https://autodiscover.example.com/x".to_owned()]),
                timeout_ms: None,
            },
        )
        .await
        .expect_err("timeout");
        assert_eq!(error.code(), crate::errors::MailErrorCode::Network);
        assert!(error.retryable());
        assert!(error.message().contains("超时"));
        assert!(error.message().contains("手工填写"));
    }

    #[tokio::test]
    async fn malformed_xml_is_a_protocol_error() {
        let transport = FixtureTransport::new(vec![ok("<Autodiscover><a></Autodiscover>")]);
        let error = discover(
            &transport,
            email(),
            &AutodiscoverOptions {
                endpoints: Some(vec!["https://autodiscover.example.com/x".to_owned()]),
                timeout_ms: None,
            },
        )
        .await
        .expect_err("malformed");
        assert_eq!(error.code(), crate::errors::MailErrorCode::Protocol);
        assert!(error.message().contains("解析失败"));
    }

    #[tokio::test]
    async fn error_node_is_redacted_and_hints_at_manual_config() {
        let secret = Secret::new(SECRET);
        let body = autodiscover_xml(&format!(
            "<Error ErrorCode=\"600\" Message=\"invalid credentials {SECRET}\"/>"
        ));
        let transport = FixtureTransport::new(vec![ok(&body)]);
        let error = discover(
            &transport,
            with_secret(&secret),
            &AutodiscoverOptions {
                endpoints: Some(vec!["https://autodiscover.example.com/x".to_owned()]),
                timeout_ms: None,
            },
        )
        .await
        .expect_err("error node");
        assert!(error.message().contains("600"));
        assert!(!error.message().contains(SECRET));
        assert!(error.message().contains("***"));
        assert!(error.message().contains("手工填写"));
    }

    #[tokio::test]
    async fn missing_ews_url_hints_at_manual_config() {
        let body = autodiscover_xml(
            "<Protocol><Type>EXCH</Type><Server>mail.example.com</Server></Protocol>",
        );
        let transport = FixtureTransport::new(vec![ok(&body)]);
        let error = discover(
            &transport,
            email(),
            &AutodiscoverOptions {
                endpoints: Some(vec!["https://autodiscover.example.com/x".to_owned()]),
                timeout_ms: None,
            },
        )
        .await
        .expect_err("missing url");
        assert!(error.message().contains("没有 EWS URL"));
    }

    #[tokio::test]
    async fn non_exch_protocol_falls_back_to_the_first_protocol() {
        let body = autodiscover_xml(
            "<Protocol><Type>AUTOD</Type><Server>mail.example.com</Server>\
             <EwsUrl>https://mail.example.com/EWS/Exchange.asmx</EwsUrl></Protocol>",
        );
        let transport = FixtureTransport::new(vec![ok(&body)]);
        let result = run(&transport).await.expect("result");
        assert_eq!(result.kind, AutodiscoverKind::Ews);
    }

    #[test]
    fn ews_url_parsing_rejects_http_and_credentials() {
        assert_eq!(parse_ews_url(None).unwrap_err(), EwsUrlProblem::Missing);
        assert_eq!(
            parse_ews_url(Some("  ")).unwrap_err(),
            EwsUrlProblem::Missing
        );
        assert_eq!(
            parse_ews_url(Some("http://mail.corp/EWS")).unwrap_err(),
            EwsUrlProblem::Invalid
        );
        assert_eq!(
            parse_ews_url(Some("mail.corp/EWS")).unwrap_err(),
            EwsUrlProblem::Invalid
        );
        assert_eq!(
            parse_ews_url(Some("https://user:pass@mail.corp/EWS")).unwrap_err(),
            EwsUrlProblem::Credentials
        );
        let url = parse_ews_url(Some("https://mail.corp/EWS/Exchange.asmx")).expect("url");
        assert_eq!(url.host(), "mail.corp");
        assert_eq!(
            url.without_credentials(),
            "https://mail.corp/EWS/Exchange.asmx"
        );
    }

    #[test]
    fn office365_host_detection_covers_the_families() {
        for host in [
            "outlook.office365.com",
            "outlook.office.com",
            "partner.outlook.cn",
            "pod51000.outlook.com",
            "MAIL.OFFICE365.COM",
        ] {
            assert!(is_office365_host(host), "{host}");
        }
        for host in [
            "mail.corp",
            "office365.com.evil.example",
            "outlook.com.evil.example",
        ] {
            assert!(!is_office365_host(host), "{host}");
        }
    }

    fn account_with(pairs: &[(&str, &str)], secret: &str) -> MailAccount {
        let config = pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect();
        MailAccount::new(
            "acc-1",
            MailProvider::Ews,
            "user@corp.example.com",
            config,
            Secret::new(secret),
        )
    }

    #[tokio::test]
    async fn manual_ews_url_short_circuits_the_network() {
        let transport = FixtureTransport::new(Vec::new());
        let account = account_with(&[("ewsUrl", "https://mail.corp/EWS/Exchange.asmx")], SECRET);
        let result =
            autodiscover_for_account(&transport, &account, &AutodiscoverOptions::default())
                .await
                .expect("manual");
        assert_eq!(result.kind, AutodiscoverKind::Ews);
        assert_eq!(
            result.ews_url.as_deref(),
            Some("https://mail.corp/EWS/Exchange.asmx")
        );
        assert_eq!(result.server.as_deref(), Some("mail.corp"));
        assert!(transport.requests().is_empty());
    }

    #[tokio::test]
    async fn manual_office365_url_points_at_graph() {
        let transport = FixtureTransport::new(Vec::new());
        let account = account_with(
            &[("ewsUrl", "https://outlook.office365.com/EWS/Exchange.asmx")],
            SECRET,
        );
        let result =
            autodiscover_for_account(&transport, &account, &AutodiscoverOptions::default())
                .await
                .expect("manual");
        assert_eq!(result.kind, AutodiscoverKind::Graph);
        assert_eq!(result.ews_url, None);
        assert!(transport.requests().is_empty());
    }

    #[tokio::test]
    async fn manual_ews_url_problems_are_not_configured() {
        for (raw, needle) in [
            ("http://mail.corp/EWS", "https"),
            ("https://user:hunter2@mail.corp/EWS", "secret store"),
        ] {
            let transport = FixtureTransport::new(Vec::new());
            let account = account_with(&[("ewsUrl", raw)], SECRET);
            let error =
                autodiscover_for_account(&transport, &account, &AutodiscoverOptions::default())
                    .await
                    .expect_err("manual problem");
            assert_eq!(error.code(), crate::errors::MailErrorCode::NotConfigured);
            assert!(error.message().contains(needle), "{}", error.message());
            assert!(!error.message().contains("hunter2"));
        }
    }

    #[tokio::test]
    async fn account_without_manual_url_probes_with_its_email_and_secret() {
        let transport = FixtureTransport::new(vec![ok(&exch_response(
            "https://mail.corp/EWS/Exchange.asmx",
            "mail.corp",
        ))]);
        let account = account_with(&[], SECRET);
        let result =
            autodiscover_for_account(&transport, &account, &AutodiscoverOptions::default())
                .await
                .expect("probe");
        assert_eq!(result.kind, AutodiscoverKind::Ews);
        let requests = transport.requests();
        assert_eq!(
            requests[0].url,
            "https://autodiscover.corp.example.com/autodiscover/autodiscover.xml"
        );
        assert!(
            requests[0]
                .headers
                .iter()
                .any(|(name, _)| name == "Authorization")
        );
        assert!(requests[0].body.contains("user@corp.example.com"));
    }

    #[test]
    fn xml_parser_handles_the_document_shapes_autodiscover_uses() {
        let xml = parse_xml_document(
            "<?xml version=\"1.0\"?><!-- c --><soap:Envelope xmlns:soap=\"http://x\">\
             <t:Body BodyType=\"HTML\">&lt;p&gt;Hi &amp;amp; bye&lt;/p&gt;<![CDATA[<raw>]]></t:Body>\
             </soap:Envelope>",
            "测试",
        )
        .expect("namespace document");
        assert_eq!(xml.name, "Envelope");
        let body = xml_first(&xml, "Body").expect("Body");
        assert_eq!(xml_attr(body, "BodyType"), Some("HTML"));
        assert_eq!(body.text, "<p>Hi &amp; bye</p><raw>");

        let xml = parse_xml_document("<root><empty/><text>&#20320;&#x597d;</text></root>", "测试")
            .expect("self closing");
        assert!(xml_child(&xml, "empty").is_some());
        assert_eq!(xml_text(&xml, "text").as_deref(), Some("你好"));

        let xml = parse_xml_document(r#"<r a="x &amp; y &lt;z&gt;" b="&unknown;">t</r>"#, "测试")
            .expect("attribute entities");
        assert_eq!(xml_attr(&xml, "a"), Some("x & y <z>"));
        assert_eq!(xml_attr(&xml, "b"), Some("&unknown;"));

        for malformed_source in ["<root><a></root>", "<root>", "not xml at all", "<a/><b/>"] {
            let error = parse_xml_document(malformed_source, "测试").expect_err("malformed");
            assert_eq!(error.code(), crate::errors::MailErrorCode::Protocol);
            assert!(error.message().contains("测试 解析失败"));
        }

        let deep = format!(
            "{}{}",
            "<a>".repeat(MAX_XML_DEPTH + 1),
            "</a>".repeat(MAX_XML_DEPTH + 1)
        );
        let error = parse_xml_document(&deep, "测试").expect_err("too deep");
        assert!(error.message().contains("层"));
    }

    #[test]
    fn xml_helpers_keep_document_order() {
        let xml = parse_xml_document(
            "<r><Protocol><Type>A</Type></Protocol><Protocol><Type>B</Type></Protocol></r>",
            "测试",
        )
        .expect("document");
        let protocols = xml_all(&xml, "Protocol");
        assert_eq!(protocols.len(), 2);
        assert_eq!(xml_text(protocols[0], "Type").as_deref(), Some("A"));
        assert_eq!(xml_text(protocols[1], "Type").as_deref(), Some("B"));
        assert_eq!(xml_escape("<a&b>\"'"), "&lt;a&amp;b&gt;&quot;&apos;");
    }
}
