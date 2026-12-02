//! Socket transport: plain TCP and implicit TLS through `rustls`.
//!
//! The adapter speaks POP3 over a blocking socket driven from
//! [`tokio::task::spawn_blocking`]: RFC 1939 is a strict command/reply dialogue
//! with no server push, so a blocking session is simpler to reason about than a
//! hand-rolled async state machine, and `rustls::StreamOwned` gives TLS over it
//! without a second runtime bridge.
//!
//! ## Trust anchors
//!
//! `tls = true` builds its client configuration from a PEM bundle: the account's
//! `caFile` when set, otherwise the platform bundle (Linux
//! `/etc/ssl/certs/ca-certificates.crt` &c., macOS `/etc/ssl/cert.pem`). No
//! trust anchors found is a typed `not_configured` naming `caFile`, never a
//! silent "accept everything" downgrade. **Declared bound:** Windows ships no
//! PEM bundle, so on Windows a `caFile` is required until a
//! `rustls-platform-verifier` dependency is added (a `Cargo.toml` decision
//! outside this module's scope).
//!
//! No plain-text fallback exists: `tls = false` means the caller explicitly
//! configured a plain POP3 port, and STARTTLS (`STLS`) is not implemented (the
//! v1.1 adapter did not implement it either).

use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::Path;
use std::sync::Arc;

use base64::Engine;
use rustls::pki_types::{CertificateDer, ServerName};
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};

use super::config::Pop3Config;
use crate::errors::MailError;

/// PEM bundles a POSIX host keeps its trust anchors in, most specific first.
///
/// Windows has no equivalent file; see the module documentation.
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
pub(crate) trait Stream: Read + Write + Send {}

impl<T: Read + Write + Send> Stream for T {}

/// Opens one transport connection.
///
/// A trait rather than a fixed function so the client logic can be exercised
/// against a fake socket, and so a future STARTTLS implementation can wrap the
/// same session loop.
pub(crate) trait Connector: Send + Sync {
    /// Open a connection; every failure is already typed.
    fn connect(&self, config: &Pop3Config) -> Result<Box<dyn Stream>, MailError>;
}

/// The production connector: TCP, optionally wrapped in implicit TLS.
pub(crate) struct TcpConnector {
    /// `Some` for implicit TLS (POP3S); `None` for a plain session.
    tls: Option<Arc<ClientConfig>>,
}

impl TcpConnector {
    pub(crate) const fn new(tls: Option<Arc<ClientConfig>>) -> Self {
        Self { tls }
    }
}

impl Connector for TcpConnector {
    fn connect(&self, config: &Pop3Config) -> Result<Box<dyn Stream>, MailError> {
        let socket = connect_tcp(config)?;
        match &self.tls {
            None => Ok(Box::new(socket)),
            Some(tls) => {
                let connection = tls_connection(tls, &config.host)?;
                Ok(Box::new(StreamOwned::new(connection, socket)))
            }
        }
    }
}

/// Connect a TCP socket with the configured timeout, trying every resolved
/// address.
fn connect_tcp(config: &Pop3Config) -> Result<TcpStream, MailError> {
    let endpoint = config.endpoint();
    let addresses = (config.host.as_str(), config.port)
        .to_socket_addrs()
        .map_err(|error| {
            MailError::network(format!(
                "【连接 POP3】无法解析服务器地址（{endpoint}）：{error}"
            ))
        })?;
    let mut last_error: Option<io::Error> = None;
    for address in addresses {
        match TcpStream::connect_timeout(&address, config.timeout) {
            Ok(socket) => {
                socket
                    .set_read_timeout(Some(config.timeout))
                    .map_err(|error| io_error("连接 POP3", &endpoint, &error))?;
                socket
                    .set_write_timeout(Some(config.timeout))
                    .map_err(|error| io_error("连接 POP3", &endpoint, &error))?;
                // Interactive command/reply traffic: Nagle would add latency to
                // every round trip for no bandwidth gain.
                socket
                    .set_nodelay(true)
                    .map_err(|error| io_error("连接 POP3", &endpoint, &error))?;
                return Ok(socket);
            }
            Err(error) => last_error = Some(error),
        }
    }
    Err(match last_error {
        Some(error) => io_error("连接 POP3", &endpoint, &error),
        None => MailError::network(format!("【连接 POP3】{endpoint} 没有可用的网络地址")),
    })
}

/// Wrap a socket in a TLS client session for `host`.
fn tls_connection(tls: &Arc<ClientConfig>, host: &str) -> Result<ClientConnection, MailError> {
    let server_name = ServerName::try_from(host.to_owned()).map_err(|_| {
        MailError::not_configured("POP3 TLS", format!("服务器名无法用于证书校验：{host}"))
    })?;
    ClientConnection::new(Arc::clone(tls), server_name)
        .map_err(|error| MailError::protocol(format!("TLS 客户端初始化失败：{error}")))
}

/// Build the TLS client configuration for `ca_file` (or the platform bundle).
pub(crate) fn tls_client_config(ca_file: Option<&Path>) -> Result<Arc<ClientConfig>, MailError> {
    let pem = match ca_file {
        Some(path) => std::fs::read(path).map_err(|error| {
            MailError::not_configured(
                "POP3 TLS",
                format!("无法读取 caFile {}：{error}", path.display()),
            )
        })?,
        None => read_platform_bundle()?,
    };
    let certificates = pem_certificates(&pem);
    if certificates.is_empty() {
        return Err(MailError::not_configured(
            "POP3 TLS",
            "证书文件里没有可用的 CERTIFICATE 段",
        ));
    }
    let mut roots = RootCertStore::empty();
    let (added, ignored) = roots.add_parsable_certificates(certificates);
    if added == 0 {
        return Err(MailError::not_configured(
            "POP3 TLS",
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

/// Read the first platform CA bundle that exists and holds at least one
/// certificate.
fn read_platform_bundle() -> Result<Vec<u8>, MailError> {
    for path in PLATFORM_CA_BUNDLES {
        if let Ok(bytes) = std::fs::read(path)
            && !pem_certificates(&bytes).is_empty()
        {
            tracing::debug!(bundle = path, "POP3 TLS 使用系统证书包");
            return Ok(bytes);
        }
    }
    Err(MailError::not_configured(
        "POP3 TLS",
        "找不到系统 CA 证书包；请在账号配置的 caFile 中指定 PEM 文件",
    ))
}

/// Decode every `CERTIFICATE` block of a PEM document.
#[must_use]
pub(crate) fn pem_certificates(pem: &[u8]) -> Vec<CertificateDer<'static>> {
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

/// Decode one PEM body: whitespace is not significant, and an unreadable block
/// is skipped (a bundle may hold annotations this decoder does not know).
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
#[must_use]
pub(crate) fn pem_private_key(pem: &[u8]) -> Option<rustls::pki_types::PrivateKeyDer<'static>> {
    let text = String::from_utf8_lossy(pem);
    let begin = text.find(KEY_BEGIN)? + KEY_BEGIN.len();
    let after_begin = &text[begin..];
    let end = after_begin.find(KEY_END)?;
    let der = decode_pem_body(&after_begin[..end])?;
    Some(rustls::pki_types::PrivatePkcs8KeyDer::from(der).into())
}

/// Map a socket-level I/O error onto the typed taxonomy.
///
/// [`MailError::io`] already covers the common kinds; two TLS-specific ones are
/// refined here: a peer that closes without `close_notify` is a retryable
/// network loss, and `InvalidData` is how `rustls` reports a rejected
/// certificate (a configuration problem the user must fix, never retried).
pub(crate) fn io_error(operation: &str, endpoint: &str, error: &io::Error) -> MailError {
    match error.kind() {
        io::ErrorKind::UnexpectedEof => MailError::network(format!(
            "【{operation}】服务器关闭了连接（{endpoint}）：{error}"
        )),
        io::ErrorKind::InvalidData => MailError::protocol(format!(
            "【{operation}】TLS 握手或证书校验失败（{endpoint}）：{error}"
        )),
        _ => MailError::io(operation, Some(endpoint), error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pem_blocks_decode_and_garbage_is_skipped() {
        // One real DER payload (the fixture CA) plus a broken block.
        let pem = "\n# comment\n-----BEGIN CERTIFICATE-----\n\
                   MIIB\n-----END CERTIFICATE-----\n\
                   -----BEGIN CERTIFICATE-----\nnot base64!!\n-----END CERTIFICATE-----\n";
        let certificates = pem_certificates(pem.as_bytes());
        assert_eq!(certificates.len(), 1);
        assert!(!certificates[0].as_ref().is_empty());
    }

    #[test]
    fn empty_pem_has_no_certificates() {
        assert!(pem_certificates(b"").is_empty());
        assert!(pem_certificates(b"-----BEGIN CERTIFICATE-----\n").is_empty());
    }

    #[test]
    fn unexpected_eof_is_retryable_and_certificate_errors_are_not() {
        let eof = io::Error::from(io::ErrorKind::UnexpectedEof);
        let mapped = io_error("读取响应", "pop.example.com:995", &eof);
        assert_eq!(mapped.code(), crate::errors::MailErrorCode::Network);
        assert!(mapped.retryable());

        let certificate = io::Error::from(io::ErrorKind::InvalidData);
        let mapped = io_error("读取响应", "pop.example.com:995", &certificate);
        assert_eq!(mapped.code(), crate::errors::MailErrorCode::Protocol);
        assert!(!mapped.retryable());
        assert!(mapped.message().contains("TLS"));
    }
}
