//! Production HTTP transport for the Graph adapter.
//!
//! The client is built once and shared; each request carries its own timeout.
//! Transport failures are mapped to typed [`MailError`]s before they reach the
//! adapter, and no request URL or header value is ever logged.

use reqwest::{Client, Method};

use super::http::{GraphHttp, HttpMethod, HttpRequest, HttpResponse};
use crate::errors::MailError;
use crate::types::MailFuture;

/// `reqwest`-backed transport (rustls only; never native-tls).
pub struct ReqwestHttp {
    client: Client,
    search_client: Option<Client>,
}

impl std::fmt::Debug for ReqwestHttp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ReqwestHttp")
    }
}

impl ReqwestHttp {
    /// Build the client.
    ///
    /// # Errors
    ///
    /// A typed `protocol` error when the TLS/HTTP client cannot be built (for
    /// example, no usable crypto provider on the host).
    pub fn new() -> Result<Self, MailError> {
        Ok(Self {
            client: build_client(Client::builder())?,
            search_client: None,
        })
    }

    pub(super) fn for_graph() -> Result<Self, MailError> {
        Ok(Self {
            client: build_client(Client::builder())?,
            search_client: Some(build_client(
                Client::builder().redirect(reqwest::redirect::Policy::none()),
            )?),
        })
    }
}

impl GraphHttp for ReqwestHttp {
    fn capture_original_on_sync(&self) -> bool {
        true
    }

    fn execute<'a>(&'a self, request: HttpRequest) -> MailFuture<'a, HttpResponse> {
        Box::pin(async move {
            let response = send(&self.client, request).await?;
            let status = response.status().as_u16();
            let body = response
                .bytes()
                .await
                .map_err(|error| transport_error(&error))?;
            Ok(HttpResponse {
                status,
                body: body.to_vec(),
            })
        })
    }

    fn execute_search(&self, request: HttpRequest) -> MailFuture<'_, Option<HttpResponse>> {
        Box::pin(async move {
            const MAX_BYTES: usize = 2 * 1024 * 1024;
            let client = self
                .search_client
                .as_ref()
                .ok_or_else(|| MailError::protocol("Graph 搜索传输不可用"))?;
            let mut response = send(client, request).await?;
            let status = response.status().as_u16();
            if response
                .content_length()
                .is_some_and(|length| length > MAX_BYTES as u64)
            {
                return Ok(None);
            }
            let mut body = Vec::new();
            while let Some(chunk) = response
                .chunk()
                .await
                .map_err(|error| transport_error(&error))?
            {
                if chunk.len() > MAX_BYTES - body.len() {
                    return Ok(None);
                }
                body.extend_from_slice(&chunk);
            }
            Ok(Some(HttpResponse { status, body }))
        })
    }
}

fn build_client(builder: reqwest::ClientBuilder) -> Result<Client, MailError> {
    builder
        .build()
        .map_err(|_| MailError::protocol("Graph HTTP 客户端初始化失败（TLS/运行时配置不可用）"))
}

async fn send(client: &Client, request: HttpRequest) -> Result<reqwest::Response, MailError> {
    let method = match request.method {
        HttpMethod::Get => Method::GET,
        HttpMethod::Post => Method::POST,
        HttpMethod::Patch => Method::PATCH,
        HttpMethod::Delete => Method::DELETE,
    };
    let mut builder = client
        .request(method, &request.url)
        .timeout(request.timeout);
    for (name, value) in &request.headers {
        builder = builder.header(name, value);
    }
    if let Some(body) = request.body {
        builder = builder.body(body);
    }
    builder
        .send()
        .await
        .map_err(|error| transport_error(&error))
}

/// Map a `reqwest` failure onto the frozen mail error taxonomy.
fn transport_error(error: &reqwest::Error) -> MailError {
    if error.is_timeout() {
        return MailError::timeout("Graph 请求", None);
    }
    if error.is_builder() {
        return MailError::protocol("Graph HTTP 请求构造失败");
    }
    if error.is_connect() {
        return MailError::network("连接 Microsoft Graph 失败：网络不可达或 DNS 解析失败")
            .with_retryable(true);
    }
    MailError::network("Graph 请求失败：网络层错误").with_retryable(true)
}
