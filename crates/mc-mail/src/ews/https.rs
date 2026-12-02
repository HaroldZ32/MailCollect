//! HTTPS transport for Exchange's connection-bound authentication.

use std::sync::Arc;
use std::time::Duration;

use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::client::conn::http1;
use hyper::header::{AUTHORIZATION, HOST, HeaderName, HeaderValue};
use hyper::http::uri::{Authority, PathAndQuery};
use hyper::{Request, Uri};
use hyper_util::rt::TokioIo;
use rustls::ClientConfig;
use rustls::pki_types::ServerName;
use rustls_platform_verifier::BuilderVerifierExt;
use tokio::net::TcpStream;
use tokio::task::JoinSet;
use tokio::time::{Instant, timeout_at};
use tokio_rustls::TlsConnector;

use super::{EwsRequest, EwsResponse, EwsSession, EwsTransport, parse_on_prem_endpoint};
use crate::errors::MailError;
use crate::types::MailFuture;

/// Direct, certificate-verified HTTP/1.1 over TLS. Each SOAP operation owns
/// its connection, including all NTLM requests. The transport cannot follow
/// redirects, retry a POST, or switch connections mid-handshake.
pub struct EwsHttpsTransport {
    tls: TlsConnector,
}

impl EwsHttpsTransport {
    /// Build an EWS transport using the platform's certificate verifier.
    ///
    /// # Errors
    /// Returns a typed configuration error if TLS verification cannot be initialized.
    pub fn new() -> Result<Self, MailError> {
        let tls = ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .and_then(|builder| builder.with_platform_verifier())
        .map_err(|_| MailError::not_configured("EWS TLS", "无法初始化系统证书验证"))?
        .with_no_client_auth();
        Ok(Self {
            tls: TlsConnector::from(Arc::new(tls)),
        })
    }

    async fn connect(&self, url: &str, deadline: Instant) -> Result<HttpsSession, MailError> {
        let endpoint = parse_on_prem_endpoint(Some(url))?;
        let uri: Uri = endpoint
            .without_credentials()
            .parse()
            .map_err(|_| invalid_endpoint())?;
        let authority = uri.authority().cloned().ok_or_else(invalid_endpoint)?;
        let path = uri.path_and_query().cloned().ok_or_else(invalid_endpoint)?;
        let host = endpoint.host();
        let host = host
            .strip_prefix('[')
            .and_then(|literal| literal.strip_suffix(']'))
            .unwrap_or(host);
        let server_name = ServerName::try_from(host.to_owned()).map_err(|_| invalid_endpoint())?;
        let tcp = TcpStream::connect((host, endpoint.port().unwrap_or(443)))
            .await
            .map_err(|_| MailError::network("EWS 无法连接到服务器"))?;
        let tls = self.tls.connect(server_name, tcp).await.map_err(|_| {
            MailError::network("EWS TLS 连接失败，请检查证书信任、主机名和服务器 TLS 设置")
        })?;
        let (sender, connection) = http1::handshake(TokioIo::new(tls))
            .await
            .map_err(|_| MailError::network("EWS 无法建立 HTTP/1.1 连接"))?;
        let mut driver = JoinSet::new();
        driver.spawn(connection);
        Ok(HttpsSession {
            url: url.to_owned(),
            authority,
            path,
            deadline,
            sender,
            _driver: driver,
        })
    }
}

impl EwsTransport for EwsHttpsTransport {
    fn open<'a>(
        &'a self,
        url: &'a str,
        timeout_ms: u64,
    ) -> MailFuture<'a, Box<dyn EwsSession + 'a>> {
        Box::pin(async move {
            let deadline = Instant::now()
                .checked_add(Duration::from_millis(timeout_ms))
                .ok_or_else(|| MailError::not_configured("ews", "ewsTimeoutMs 超出支持范围"))?;
            let session = timeout_at(deadline, self.connect(url, deadline))
                .await
                .map_err(|_| operation_timeout())??;
            Ok(Box::new(session) as Box<dyn EwsSession>)
        })
    }
}

struct HttpsSession {
    url: String,
    authority: Authority,
    path: PathAndQuery,
    deadline: Instant,
    sender: http1::SendRequest<Full<Bytes>>,
    // Dropping the session aborts its connection driver, including on cancellation.
    _driver: JoinSet<Result<(), hyper::Error>>,
}

impl HttpsSession {
    async fn send(&mut self, request: EwsRequest) -> Result<EwsResponse, MailError> {
        if request.url != self.url {
            return Err(invalid_endpoint());
        }
        let mut outgoing = Request::post(self.path.as_str()).header(HOST, self.authority.as_str());
        for (name, value) in request.headers {
            let name = HeaderName::try_from(name).map_err(|_| invalid_header())?;
            let mut value = HeaderValue::try_from(value).map_err(|_| invalid_header())?;
            if name == AUTHORIZATION {
                value.set_sensitive(true);
            }
            outgoing = outgoing.header(name, value);
        }
        let outgoing = outgoing
            .body(Full::new(Bytes::from(request.body)))
            .map_err(|_| MailError::protocol("EWS HTTP 请求构造失败"))?;
        self.sender.ready().await.map_err(|_| disconnected())?;
        let response = self
            .sender
            .send_request(outgoing)
            .await
            .map_err(|_| disconnected())?;
        let (parts, body) = response.into_parts();
        let headers = parts
            .headers
            .iter()
            .filter_map(|(name, value)| Some((name.to_string(), value.to_str().ok()?.to_owned())))
            .collect();
        let body = body.collect().await.map_err(|_| disconnected())?.to_bytes();
        Ok(EwsResponse {
            status: parts.status.as_u16(),
            headers,
            body: String::from_utf8_lossy(&body).into_owned(),
        })
    }
}

impl EwsSession for HttpsSession {
    fn post(&mut self, request: EwsRequest) -> MailFuture<'_, EwsResponse> {
        Box::pin(async move {
            timeout_at(self.deadline, self.send(request))
                .await
                .map_err(|_| operation_timeout())?
        })
    }
}

fn invalid_endpoint() -> MailError {
    MailError::not_configured("ews", "EWS HTTPS 端点格式无效")
}

fn invalid_header() -> MailError {
    MailError::protocol("EWS HTTP 请求头格式无效")
}

fn disconnected() -> MailError {
    MailError::network("EWS HTTP 连接中断或响应读取失败")
}

fn operation_timeout() -> MailError {
    MailError::timeout("EWS 请求", None)
}

#[cfg(test)]
mod fixture;
#[cfg(test)]
mod tests;
