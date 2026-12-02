//! Socket transport for SMTP: plain TCP plus implicit and negotiated TLS
//! through `rustls`.
//!
//! The trust-anchor policy mirrors the POP3 adapter: the account's `caFile`
//! when set, otherwise the first usable platform PEM bundle. "No trust anchor"
//! is a typed `not_configured` error, never a silent "accept everything".
//!
//! A NOTE ON DUPLICATION (declared bound): the POP3 adapter keeps an equivalent
//! client/TLS helper in `pop3/transport.rs`, but that module is private to its
//! adapter and the shared transport module it would take is a `mc-mail`-level
//! decision outside this lane's write scope. The two copies must be folded
//! together when a `mc-mail::net` module lands.

use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use rustls::pki_types::{CertificateDer, ServerName};
use rustls::{ClientConfig, ClientConnection, RootCertStore};

use crate::errors::MailError;

/// PEM bundles a POSIX host keeps its trust anchors in, most specific first.
const PLATFORM_CA_BUNDLES: [&str; 4] = [
    "/etc/ssl/certs/ca-certificates.crt",
    "/etc/pki/tls/certs/ca-bundle.crt",
    "/etc/ssl/cert.pem",
    "/usr/local/etc/openssl/cert.pem",
];

const CERT_BEGIN: &str = "-----BEGIN CERTIFICATE-----";
const CERT_END: &str = "-----END CERTIFICATE-----";
#[cfg(test)]
const KEY_BEGIN: &str = "-----BEGIN PRIVATE KEY-----";
#[cfg(test)]
const KEY_END: &str = "-----END PRIVATE KEY-----";

/// A bidirectional byte stream: a plain socket or a TLS session over one.
pub(super) trait Stream: Read + Write + Send {}

impl<T: Read + Write + Send> Stream for T {}

/// Connect a TCP socket with the configured timeout, trying every resolved
/// address.
pub(super) fn connect_tcp(
    host: &str,
    port: u16,
    timeout: Duration,
    endpoint: &str,
) -> Result<TcpStream, MailError> {
    let addresses = (host, port).to_socket_addrs().map_err(|error| {
        MailError::network(format!(
            "【连接 SMTP】无法解析服务器地址（{endpoint}）：{error}"
        ))
    })?;
    let mut last_error: Option<io::Error> = None;
    for address in addresses {
        match TcpStream::connect_timeout(&address, timeout) {
            Ok(socket) => {
                socket
                    .set_read_timeout(Some(timeout))
                    .map_err(|error| io_error("连接 SMTP", endpoint, &error))?;
                socket
                    .set_write_timeout(Some(timeout))
                    .map_err(|error| io_error("连接 SMTP", endpoint, &error))?;
                // Submission is an interactive command/reply dialogue; Nagle
                // would add latency to every round trip for no gain.
                socket
                    .set_nodelay(true)
                    .map_err(|error| io_error("连接 SMTP", endpoint, &error))?;
                return Ok(socket);
            }
            Err(error) => last_error = Some(error),
        }
    }
    Err(match last_error {
        Some(error)
            if matches!(
                error.kind(),
                io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
            ) =>
        {
            MailError::timeout("连接 SMTP", Some(endpoint))
        }
        Some(error) => io_error("连接 SMTP", endpoint, &error),
        None => MailError::network(format!("【连接 SMTP】{endpoint} 没有可用的网络地址")),
    })
}

/// Wrap a socket in a TLS client session for `host`.
pub(super) fn tls_connection(
    tls: &Arc<ClientConfig>,
    host: &str,
) -> Result<ClientConnection, MailError> {
    let server_name = ServerName::try_from(host.to_owned()).map_err(|_| {
        MailError::not_configured("SMTP TLS", format!("服务器名无法用于证书校验：{host}"))
    })?;
    ClientConnection::new(Arc::clone(tls), server_name)
        .map_err(|error| MailError::protocol(format!("TLS 客户端初始化失败：{error}")))
}

/// Build the TLS client configuration for `ca_file` (or the platform bundle).
pub(super) fn tls_client_config(ca_file: Option<&Path>) -> Result<Arc<ClientConfig>, MailError> {
    let pem = match ca_file {
        Some(path) => std::fs::read(path).map_err(|error| {
            MailError::not_configured(
                "SMTP TLS",
                format!("无法读取 caFile {}：{error}", path.display()),
            )
        })?,
        None => read_platform_bundle()?,
    };
    let certificates = pem_certificates(&pem);
    if certificates.is_empty() {
        return Err(MailError::not_configured(
            "SMTP TLS",
            "证书文件里没有可用的 CERTIFICATE 段",
        ));
    }
    let mut roots = RootCertStore::empty();
    let (added, ignored) = roots.add_parsable_certificates(certificates);
    if added == 0 {
        return Err(MailError::not_configured(
            "SMTP TLS",
            format!("证书文件里没有可用作信任锚的证书（忽略 {ignored} 张）"),
        ));
    }
    // The provider is named explicitly instead of using `ClientConfig::builder`:
    // a process that installs a global provider must not change how this
    // adapter negotiates.
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|error| MailError::protocol(format!("TLS 协议版本配置失败：{error}")))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(config))
}

/// Read the first platform CA bundle that exists and holds a certificate.
fn read_platform_bundle() -> Result<Vec<u8>, MailError> {
    for path in PLATFORM_CA_BUNDLES {
        if let Ok(bytes) = std::fs::read(path)
            && !pem_certificates(&bytes).is_empty()
        {
            tracing::debug!(bundle = path, "SMTP TLS 使用系统证书包");
            return Ok(bytes);
        }
    }
    Err(MailError::not_configured(
        "SMTP TLS",
        "找不到系统 CA 证书包；请在账号配置的 caFile 中指定 PEM 文件",
    ))
}

/// Decode every `CERTIFICATE` block of a PEM document.
pub(super) fn pem_certificates(pem: &[u8]) -> Vec<CertificateDer<'static>> {
    let text = String::from_utf8_lossy(pem);
    let mut certificates = Vec::new();
    let mut rest = text.as_ref();
    while let Some(begin) = rest.find(CERT_BEGIN) {
        let body_start = begin + CERT_BEGIN.len();
        let after_begin = &rest[body_start..];
        let Some(end) = after_begin.find(CERT_END) else {
            break;
        };
        if let Some(der) = decode_pem_body(&after_begin[..end]) {
            certificates.push(CertificateDer::from(der));
        }
        rest = &after_begin[end + CERT_END.len()..];
    }
    certificates
}

/// Decode one PEM body; whitespace is insignificant and an unreadable block is
/// skipped.
fn decode_pem_body(body: &str) -> Option<Vec<u8>> {
    let compact: String = body.chars().filter(|ch| !ch.is_whitespace()).collect();
    if compact.is_empty() {
        return None;
    }
    base64::engine::general_purpose::STANDARD
        .decode(compact.as_bytes())
        .ok()
}

/// Decode a PKCS#8 private key from a PEM document (test fixture server only).
#[cfg(test)]
pub(super) fn pem_private_key(pem: &[u8]) -> Option<rustls::pki_types::PrivateKeyDer<'static>> {
    let text = String::from_utf8_lossy(pem);
    let begin = text.find(KEY_BEGIN)? + KEY_BEGIN.len();
    let after_begin = &text[begin..];
    let end = after_begin.find(KEY_END)?;
    let der = decode_pem_body(&after_begin[..end])?;
    Some(rustls::pki_types::PrivatePkcs8KeyDer::from(der).into())
}

/// Map a socket-level I/O error onto the typed taxonomy.
pub(super) fn io_error(operation: &str, endpoint: &str, error: &io::Error) -> MailError {
    match error.kind() {
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => {
            MailError::timeout(operation, Some(endpoint))
        }
        io::ErrorKind::UnexpectedEof => {
            MailError::network(format!("【{operation}】服务器关闭了连接（{endpoint}）"))
        }
        io::ErrorKind::InvalidData => MailError::protocol(format!(
            "【{operation}】TLS 握手或证书校验失败（{endpoint}）：{error}"
        )),
        _ => MailError::io(operation, Some(endpoint), error),
    }
}
