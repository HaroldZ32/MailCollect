//! Blocking SMTP submission session: connect, TLS, AUTH, transaction.
//!
//! The client is deliberately blocking: a submission is a short dialogue and
//! the async face ([`SmtpClient::submit_async`]) hands the whole session to
//! [`tokio::task::spawn_blocking`]. This keeps STARTTLS upgrades and rustls'
//! blocking `StreamOwned` in one place instead of a hand-rolled async state
//! machine.

use std::fmt;
use std::io::{Read, Write};
use std::sync::Arc;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use rustls::{ClientConfig, StreamOwned};

use crate::account::{MailAccount, Secret};
use crate::errors::{MailError, redact};

use super::config::{SmtpConfig, SmtpSecurity};
use super::transport::{self, Stream};

/// Longest accepted server reply line (RFC 5321 §4.5.3.1.6: 512 octets for a
/// reply line; this bound is generous because servers fold long diagnostics).
const MAX_REPLY_LINE: usize = 8192;

/// One submission: envelope addresses plus the RFC 5322 payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SmtpEnvelope {
    /// `MAIL FROM` address (the envelope sender, not necessarily the header one).
    pub from: String,
    /// `RCPT TO` addresses: To + Cc + Bcc, Bcc included here and only here.
    pub recipients: Vec<String>,
    /// The complete RFC 5322 message, CRLF line endings.
    pub message: Vec<u8>,
}

/// A recipient the server refused; the message is already redacted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SmtpRejection {
    /// The rejected recipient address.
    pub recipient: String,
    /// SMTP reply code (4xx transient, 5xx permanent).
    pub code: u16,
    /// Redacted server reply text.
    pub message: String,
}

/// Result of a successful DATA transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SmtpReceipt {
    /// Recipients the server accepted (it received DATA for all of them).
    pub accepted: Vec<String>,
    /// Recipients the server refused before DATA.
    pub rejected: Vec<SmtpRejection>,
    /// Final server reply text (redacted), e.g. `250 2.0.0 Ok: queued as ...`.
    pub response: String,
}

/// One configured submission client; cloneable and safe behind an `Arc`.
#[derive(Clone)]
pub struct SmtpClient {
    config: SmtpConfig,
    password: Secret,
    tls: Arc<ClientConfig>,
}

impl SmtpClient {
    /// Build the client for `account`.
    ///
    /// # Errors
    ///
    /// Propagates [`SmtpConfig::from_account`] failures and a typed
    /// `not_configured` error when no TLS trust anchor can be loaded.
    pub fn from_account(account: &MailAccount) -> Result<Self, MailError> {
        let config = SmtpConfig::from_account(account)?;
        let tls = transport::tls_client_config(config.ca_file.as_deref())?;
        Ok(Self {
            config,
            password: account.secret().clone(),
            tls,
        })
    }

    /// The resolved connection settings (never contains the password).
    #[must_use]
    pub fn config(&self) -> &SmtpConfig {
        &self.config
    }

    /// Connect, greet, upgrade if required, authenticate and quit.
    ///
    /// Used by the account "test connection" path; it sends no mail.
    ///
    /// # Errors
    ///
    /// Any typed connection, TLS, protocol or authentication failure.
    pub fn verify(&self) -> Result<(), MailError> {
        let mut session = Session::open(self)?;
        session.quit();
        Ok(())
    }

    /// The async face of [`SmtpClient::verify`].
    ///
    /// # Errors
    ///
    /// Same taxonomy as [`SmtpClient::verify`].
    pub async fn verify_async(&self) -> Result<(), MailError> {
        let client = self.clone();
        tokio::task::spawn_blocking(move || client.verify())
            .await
            .map_err(|error| MailError::network(format!("SMTP 验证任务失败：{error}")))?
    }

    /// Submit one message through a fresh authenticated session.
    ///
    /// `Ok` means the server accepted the message with a 250 reply (for the
    /// recipients listed in [`SmtpReceipt::accepted`]); refused recipients are
    /// reported in [`SmtpReceipt::rejected`]. If every recipient is refused
    /// nothing is transmitted and a typed `protocol` error is returned.
    ///
    /// # Errors
    ///
    /// Connection/timeout (`network`), TLS/protocol (`protocol`), credential
    /// rejection (`auth`) or missing configuration (`not_configured`).
    pub fn submit(&self, envelope: &SmtpEnvelope) -> Result<SmtpReceipt, MailError> {
        validate_envelope(envelope)?;
        let mut session = Session::open(self)?;
        let receipt = session.transaction(envelope)?;
        session.quit();
        Ok(receipt)
    }

    /// The async face of [`SmtpClient::submit`]; the session runs on the
    /// blocking pool.
    ///
    /// # Errors
    ///
    /// Same taxonomy as [`SmtpClient::submit`].
    pub async fn submit_async(&self, envelope: SmtpEnvelope) -> Result<SmtpReceipt, MailError> {
        let client = self.clone();
        tokio::task::spawn_blocking(move || client.submit(&envelope))
            .await
            .map_err(|error| MailError::network(format!("SMTP 投递任务失败：{error}")))?
    }
}

impl fmt::Debug for SmtpClient {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        // `ClientConfig` has no stable Debug contract worth printing, and the
        // password must never appear; the config alone is the useful part.
        formatter
            .debug_struct("SmtpClient")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

fn validate_envelope(envelope: &SmtpEnvelope) -> Result<(), MailError> {
    if envelope.from.trim().is_empty() {
        return Err(MailError::not_configured("SMTP 投递", "缺少发件人地址"));
    }
    if envelope.recipients.is_empty() {
        return Err(MailError::not_configured("SMTP 投递", "缺少收件人地址"));
    }
    for address in std::iter::once(&envelope.from).chain(&envelope.recipients) {
        let address = address.trim();
        if address.is_empty() || address.contains(['\r', '\n', '<', '>']) {
            return Err(MailError::protocol(format!(
                "【SMTP 投递】地址不合法：{address}"
            )));
        }
    }
    Ok(())
}

/// One SMTP reply: code plus its (possibly folded) text lines.
struct Reply {
    code: u16,
    lines: Vec<String>,
}

impl Reply {
    fn text(&self) -> String {
        self.lines.join(" / ")
    }
}

struct Session {
    endpoint: String,
    host: String,
    helo_domain: String,
    username: String,
    password: Secret,
    tls: Arc<ClientConfig>,
    security: SmtpSecurity,
    stream: Option<Box<dyn Stream>>,
    capabilities: Vec<String>,
}

impl Session {
    fn open(client: &SmtpClient) -> Result<Self, MailError> {
        let config = &client.config;
        let endpoint = config.endpoint();
        let socket = transport::connect_tcp(&config.host, config.port, config.timeout, &endpoint)?;
        let stream: Box<dyn Stream> = match config.security {
            SmtpSecurity::ImplicitTls => {
                let connection = transport::tls_connection(&client.tls, &config.host)?;
                Box::new(StreamOwned::new(connection, socket))
            }
            SmtpSecurity::StartTls => Box::new(socket),
        };

        let mut session = Self {
            endpoint,
            host: config.host.clone(),
            helo_domain: config.helo_domain.clone(),
            username: config.username.clone(),
            password: client.password.clone(),
            tls: Arc::clone(&client.tls),
            security: config.security,
            stream: Some(stream),
            capabilities: Vec::new(),
        };

        let greeting = session.read_reply("等待 SMTP 欢迎语")?;
        if greeting.code != 220 {
            return Err(session.unexpected("欢迎语", &greeting));
        }

        session.ehlo()?;
        if session.security == SmtpSecurity::StartTls {
            session.start_tls()?;
        }
        session.authenticate()?;
        Ok(session)
    }

    fn ehlo(&mut self) -> Result<(), MailError> {
        let command = format!("EHLO {}", self.helo_domain);
        self.write_line(&command)?;
        let reply = self.read_reply("EHLO")?;
        if reply.code != 250 {
            return Err(self.unexpected("EHLO", &reply));
        }
        // The first line is the server identity; the rest are capabilities.
        self.capabilities = reply.lines.iter().skip(1).cloned().collect();
        Ok(())
    }

    fn start_tls(&mut self) -> Result<(), MailError> {
        if !self.has_capability("STARTTLS") {
            return Err(MailError::protocol(format!(
                "【STARTTLS】SMTP 服务器没有公布 STARTTLS（{}）；拒绝在明文连接上投递",
                self.endpoint
            )));
        }
        self.write_line("STARTTLS")?;
        let reply = self.read_reply("STARTTLS")?;
        if reply.code != 220 {
            return Err(self.unexpected("STARTTLS", &reply));
        }

        let stream = self
            .stream
            .take()
            .ok_or_else(|| MailError::network("【STARTTLS】SMTP 连接已经关闭"))?;
        let connection = transport::tls_connection(&self.tls, &self.host)?;
        self.stream = Some(Box::new(StreamOwned::new(connection, stream)));
        self.ehlo()
    }

    fn has_capability(&self, name: &str) -> bool {
        self.capabilities.iter().any(|line| {
            line.split_whitespace()
                .next()
                .is_some_and(|token| token.eq_ignore_ascii_case(name))
        })
    }

    fn auth_mechanisms(&self) -> Vec<String> {
        for line in &self.capabilities {
            let line = line.trim();
            let rest = line
                .strip_prefix("AUTH ")
                .or_else(|| line.strip_prefix("AUTH="))
                .or_else(|| {
                    // Some servers spell the keyword in a different case.
                    let upper = line.to_ascii_uppercase();
                    upper.starts_with("AUTH ").then(|| &line["AUTH ".len()..])
                });
            if let Some(rest) = rest {
                return rest
                    .split_whitespace()
                    .map(|mechanism| mechanism.to_ascii_uppercase())
                    .collect();
            }
        }
        Vec::new()
    }

    fn authenticate(&mut self) -> Result<(), MailError> {
        if self.username.is_empty() || self.password.is_empty() {
            return Err(MailError::not_configured(
                "SMTP 认证",
                "缺少 smtpUser 或 SMTP 密码",
            ));
        }

        let mechanisms = self.auth_mechanisms();
        let only_login = mechanisms.iter().any(|mechanism| mechanism == "LOGIN")
            && !mechanisms.iter().any(|mechanism| mechanism == "PLAIN");
        if !only_login && self.auth_plain()? {
            return Ok(());
        }
        self.auth_login()
    }

    /// Returns `Ok(false)` when the server does not support PLAIN (as opposed
    /// to rejecting the credentials, which is an error).
    fn auth_plain(&mut self) -> Result<bool, MailError> {
        let token = BASE64.encode(format!("\0{}\0{}", self.username, self.password.expose()));
        self.write_line(&format!("AUTH PLAIN {token}"))?;
        let reply = self.read_reply("AUTH PLAIN")?;
        match reply.code {
            235 => Ok(true),
            334 => {
                // A server may ask for the response as a second line.
                self.write_line(&token)?;
                let follow_up = self.read_reply("AUTH PLAIN")?;
                if follow_up.code == 235 {
                    Ok(true)
                } else if is_credential_rejection(follow_up.code) {
                    Err(self.auth_error(&follow_up))
                } else if is_mechanism_unsupported(follow_up.code) {
                    Ok(false)
                } else {
                    Err(self.unexpected("AUTH PLAIN", &follow_up))
                }
            }
            code if is_credential_rejection(code) => Err(self.auth_error(&reply)),
            code if is_mechanism_unsupported(code) => Ok(false),
            _ => Err(self.unexpected("AUTH PLAIN", &reply)),
        }
    }

    fn auth_login(&mut self) -> Result<(), MailError> {
        self.write_line("AUTH LOGIN")?;
        let reply = self.read_reply("AUTH LOGIN")?;
        if reply.code != 334 {
            if is_credential_rejection(reply.code) {
                return Err(self.auth_error(&reply));
            }
            return Err(self.unexpected("AUTH LOGIN", &reply));
        }

        self.write_line(&BASE64.encode(self.username.as_bytes()))?;
        let user_reply = self.read_reply("AUTH LOGIN 用户名")?;
        if user_reply.code != 334 {
            return Err(if is_temporary_reply(user_reply.code) {
                self.unexpected("AUTH LOGIN 用户名", &user_reply)
            } else {
                self.auth_error(&user_reply)
            });
        }

        self.write_line(&BASE64.encode(self.password.expose().as_bytes()))?;
        let pass_reply = self.read_reply("AUTH LOGIN 密码")?;
        if pass_reply.code == 235 {
            Ok(())
        } else if is_credential_rejection(pass_reply.code) {
            Err(self.auth_error(&pass_reply))
        } else {
            Err(self.unexpected("AUTH LOGIN", &pass_reply))
        }
    }

    fn transaction(&mut self, envelope: &SmtpEnvelope) -> Result<SmtpReceipt, MailError> {
        let from = envelope.from.trim();
        self.write_line(&format!("MAIL FROM:<{from}>"))?;
        let reply = self.read_reply("MAIL FROM")?;
        if reply.code != 250 {
            return Err(self.unexpected("MAIL FROM", &reply));
        }

        let mut accepted = Vec::new();
        let mut rejected = Vec::new();
        for recipient in dedupe(&envelope.recipients) {
            self.write_line(&format!("RCPT TO:<{recipient}>"))?;
            let reply = self.read_reply("RCPT TO")?;
            if reply.code == 250 || reply.code == 251 {
                accepted.push(recipient);
            } else if reply.code == 421 {
                return Err(self.unexpected("RCPT TO", &reply));
            } else if (400..600).contains(&reply.code) {
                rejected.push(SmtpRejection {
                    recipient,
                    code: reply.code,
                    message: self.safe(&reply.text()),
                });
            } else {
                return Err(self.unexpected("RCPT TO", &reply));
            }
        }

        if accepted.is_empty() {
            let temporary = rejected
                .iter()
                .find(|rejection| is_temporary_reply(rejection.code));
            let detail = temporary
                .or_else(|| rejected.first())
                .map(|rejection| {
                    format!(
                        "{} {}（{}）",
                        rejection.code, rejection.recipient, rejection.message
                    )
                })
                .unwrap_or_else(|| "没有收件人".to_owned());
            return Err(MailError::protocol(format!(
                "【SMTP 投递】所有收件人都被服务器拒绝：{detail}"
            ))
            .with_retryable(temporary.is_some()));
        }

        self.write_line("DATA")?;
        let reply = self.read_reply("DATA")?;
        if reply.code != 354 {
            return Err(self.unexpected("DATA", &reply));
        }

        self.write_bytes(&data_payload(&envelope.message))?;
        let reply = self.read_reply("DATA 结束")?;
        if reply.code != 250 {
            return Err(self.unexpected("DATA 结束", &reply));
        }

        Ok(SmtpReceipt {
            accepted,
            rejected,
            response: self.safe(&reply.text()),
        })
    }

    fn quit(&mut self) {
        // A QUIT failure cannot change a completed transaction; ignore it.
        let _ = self.write_line("QUIT");
    }

    fn write_line(&mut self, line: &str) -> Result<(), MailError> {
        let mut payload = Vec::with_capacity(line.len() + 2);
        payload.extend_from_slice(line.as_bytes());
        payload.extend_from_slice(b"\r\n");
        self.write_bytes(&payload)
    }

    fn write_bytes(&mut self, bytes: &[u8]) -> Result<(), MailError> {
        let stream = self
            .stream
            .as_mut()
            .ok_or_else(|| MailError::network("【SMTP】连接已经关闭"))?;
        stream
            .write_all(bytes)
            .and_then(|()| stream.flush())
            .map_err(|error| transport::io_error("写入 SMTP 命令", &self.endpoint, &error))
    }

    fn read_reply(&mut self, operation: &str) -> Result<Reply, MailError> {
        let first = self.read_line(operation)?;
        let code = parse_code(&first).ok_or_else(|| {
            MailError::protocol(format!(
                "【{operation}】SMTP 响应不是合法状态码：{}",
                self.safe(&first)
            ))
        })?;

        let mut lines = vec![reply_text(&first)];
        let mut current = first;
        while is_multiline(&current) {
            let next = self.read_line(operation)?;
            if parse_code(&next) != Some(code) {
                return Err(MailError::protocol(format!(
                    "【{operation}】SMTP 多行响应状态码不一致：{}",
                    self.safe(&next)
                )));
            }
            lines.push(reply_text(&next));
            current = next;
        }

        Ok(Reply { code, lines })
    }

    fn read_line(&mut self, operation: &str) -> Result<String, MailError> {
        let stream = self
            .stream
            .as_mut()
            .ok_or_else(|| MailError::network("【SMTP】连接已经关闭"))?;
        let mut bytes = Vec::new();
        let mut byte = [0u8; 1];
        loop {
            match stream.read(&mut byte) {
                Ok(0) => {
                    return Err(MailError::network(format!(
                        "【{operation}】服务器关闭了连接（{}）",
                        self.endpoint
                    )));
                }
                Ok(_) => {
                    if byte[0] == b'\n' {
                        break;
                    }
                    if byte[0] != b'\r' {
                        bytes.push(byte[0]);
                    }
                    if bytes.len() > MAX_REPLY_LINE {
                        return Err(MailError::protocol(format!(
                            "【{operation}】SMTP 响应行超过 {MAX_REPLY_LINE} 字节"
                        )));
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    return Err(transport::io_error(operation, &self.endpoint, &error));
                }
            }
        }
        String::from_utf8(bytes).map_err(|_| {
            MailError::protocol(format!(
                "【{operation}】SMTP 服务器返回了非 UTF-8 文本（{}）",
                self.endpoint
            ))
        })
    }

    fn unexpected(&self, step: &str, reply: &Reply) -> MailError {
        MailError::protocol(format!(
            "【{step}】SMTP 服务器返回 {}：{}（{}）",
            reply.code,
            self.safe(&reply.text()),
            self.endpoint
        ))
        .with_retryable(is_temporary_reply(reply.code))
    }

    fn auth_error(&self, reply: &Reply) -> MailError {
        MailError::auth(format!(
            "【SMTP 认证】服务器拒绝凭据（{}）：{}",
            self.endpoint,
            self.safe(&reply.text())
        ))
    }

    /// Redact the account password (and any secret-looking reply echo) from
    /// text leaving this module.
    fn safe(&self, text: &str) -> String {
        redact(text, &[self.password.expose()])
    }
}

const fn is_temporary_reply(code: u16) -> bool {
    matches!(code, 400..=499)
}

/// Permanent authentication rejections distinct from temporary AUTH failures.
fn is_credential_rejection(code: u16) -> bool {
    matches!(code, 530 | 534 | 535)
}

/// `5xx` replies that mean "this AUTH mechanism is not available here".
fn is_mechanism_unsupported(code: u16) -> bool {
    matches!(code, 500 | 501 | 502 | 504)
}

fn parse_code(line: &str) -> Option<u16> {
    let code = line.get(..3)?;
    if !code.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    code.parse().ok()
}

fn is_multiline(line: &str) -> bool {
    line.as_bytes().get(3) == Some(&b'-')
}

fn reply_text(line: &str) -> String {
    line.get(4..).unwrap_or("").trim_end().to_owned()
}

/// RFC 5321 DATA payload: normalise lone LF to CRLF, dot-stuff the body and
/// append the `<CRLF>.<CRLF>` terminator.
fn data_payload(message: &[u8]) -> Vec<u8> {
    let mut normalized = Vec::with_capacity(message.len() + message.len() / 32 + 8);
    let mut previous = 0u8;
    for &byte in message {
        if byte == b'\n' && previous != b'\r' {
            normalized.push(b'\r');
        }
        normalized.push(byte);
        previous = byte;
    }

    let mut payload = Vec::with_capacity(normalized.len() + 8);
    let mut at_line_start = true;
    for byte in normalized {
        if at_line_start && byte == b'.' {
            payload.push(b'.');
        }
        payload.push(byte);
        at_line_start = byte == b'\n';
    }
    if !payload.ends_with(b"\r\n") {
        payload.extend_from_slice(b"\r\n");
    }
    payload.extend_from_slice(b".\r\n");
    payload
}

fn dedupe(recipients: &[String]) -> Vec<String> {
    let mut seen = Vec::new();
    for recipient in recipients {
        let recipient = recipient.trim().to_owned();
        if !recipient.is_empty() && !seen.contains(&recipient) {
            seen.push(recipient);
        }
    }
    seen
}

#[cfg(test)]
mod tests {
    use super::{data_payload, dedupe, is_multiline, parse_code, reply_text};

    #[test]
    fn reply_lines_parse_and_fold() {
        assert_eq!(parse_code("250 OK"), Some(250));
        assert_eq!(parse_code("250-OK"), Some(250));
        assert_eq!(parse_code("bad"), None);
        assert!(is_multiline("250-first"));
        assert!(!is_multiline("250 last"));
        assert_eq!(reply_text("250-第一行"), "第一行");
        assert_eq!(reply_text("250"), "");
    }

    #[test]
    fn data_payload_normalises_crlf_and_stuffs_dots() {
        let payload = data_payload(b"Subject: x\n\n.leading dot\nbody");
        let text = String::from_utf8(payload).expect("ascii");
        assert!(text.contains("\r\n..leading dot\r\n"));
        assert!(text.ends_with("\r\n.\r\n"));
    }

    #[test]
    fn already_crlf_payload_is_not_doubled() {
        let payload = data_payload(b"A: b\r\n\r\nbody\r\n");
        let text = String::from_utf8(payload).expect("ascii");
        assert_eq!(text, "A: b\r\n\r\nbody\r\n.\r\n");
    }

    #[test]
    fn recipients_are_deduped_and_trimmed() {
        let recipients = vec![
            " a@example.com ".to_owned(),
            "b@example.com".to_owned(),
            "a@example.com".to_owned(),
            "  ".to_owned(),
        ];
        assert_eq!(
            dedupe(&recipients),
            vec!["a@example.com".to_owned(), "b@example.com".to_owned()]
        );
    }
}
