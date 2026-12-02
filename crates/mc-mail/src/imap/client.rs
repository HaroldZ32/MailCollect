//! One IMAP session per operation, with reconnect/backoff and error mapping.
//!
//! The dialogue runs on a `spawn_blocking` thread: [`async_imap::Client`] is
//! driven with `futures::executor::block_on` over the blocking [`ImapIo`] from
//! [`super::transport`], so a socket read never occupies a tokio worker and the
//! adapter needs no second TLS stack (`tokio-rustls`).
//!
//! Retry policy: only a [`MailError::retryable`] failure is retried, up to the
//! account's `retries`, with the configured exponential backoff; an
//! authentication or protocol rejection is reported immediately because a
//! second identical attempt cannot change it. Every message leaving this module
//! is re-redacted against the login name and password as a last line of defence
//! — a server that echoes `LOGIN` arguments inside a `NO` line cannot leak them.
//!
//! **Declared bound (credential lifetime):** the password is borrowed, not
//! copied here, but `async-imap` formats the `LOGIN` command into its request
//! buffer, and Rust offers no guaranteed memory wipe for a dropped `String`.
//! That copy therefore dies with the request buffer, not with a `zeroize` call;
//! the transport is the protection (TLS by default), and no credential reaches
//! a log, error or `Debug` output.

use std::sync::Arc;

use async_imap::Session;
use rustls::ClientConfig;

use super::config::{ImapConfig, ImapSecurity};
use super::transport::{self, ImapIo};
use crate::account::Secret;
use crate::errors::{MailError, redact};
use crate::types::MailFuture;

/// A logged-in session over this adapter's transport.
pub(crate) type ImapSession = Session<ImapIo>;

/// Run `job` against a fresh logged-in session, retrying retryable failures.
///
/// The closure executes synchronously on the blocking thread; it calls
/// `futures::executor::block_on` for the commands it needs.
pub(crate) fn run<'a, T: Send + 'static>(
    config: &'a ImapConfig,
    password: &'a Secret,
    tls: Option<Arc<ClientConfig>>,
    operation: &'static str,
    mut job: impl FnMut(&mut ImapSession) -> Result<T, MailError> + Send + 'static,
) -> MailFuture<'a, T> {
    let config = config.clone();
    let password = password.clone();
    Box::pin(async move {
        tokio::task::spawn_blocking(move || {
            let mut attempt = 0_u32;
            loop {
                let outcome = open_session(&config, &password, tls.as_ref(), operation).and_then(
                    |mut session| {
                        let result = job(&mut session);
                        // Best effort: a mailbox that refuses LOGOUT has still
                        // served the command, so its failure is not surfaced.
                        let _ = futures::executor::block_on(session.logout());
                        result
                    },
                );
                match outcome {
                    Ok(value) => return Ok(value),
                    Err(error) if error.retryable() && attempt < config.retries => {
                        attempt += 1;
                        tracing::debug!(operation, attempt, "IMAP 可重试失败，按退避重连");
                        std::thread::sleep(config.backoff_for(attempt));
                    }
                    Err(error) => return Err(redact_password(error, &password)),
                }
            }
        })
        .await
        .map_err(|error| {
            MailError::network(format!("【{operation}】IMAP 会话线程失败：{error}"))
                .with_retryable(false)
        })?
    })
}

/// Connect, optionally negotiate `STARTTLS`, and log in.
fn open_session(
    config: &ImapConfig,
    password: &Secret,
    tls: Option<&Arc<ClientConfig>>,
    operation: &'static str,
) -> Result<ImapSession, MailError> {
    let io = transport::connect(config, tls)?;
    let mut client = async_imap::Client::new(io);
    let greeting = futures::executor::block_on(client.read_response())
        .map_err(|error| transport::io_error(operation, &config.endpoint(), &error))?;
    let Some(greeting) = greeting else {
        return Err(MailError::network(format!(
            "【{operation}】服务器没有发送 IMAP 问候语（{}）",
            config.endpoint()
        )));
    };
    tracing::trace!(?greeting, "IMAP 问候语");

    if config.security == ImapSecurity::StartTls {
        // The command is sent unconditionally: RFC 3501 servers that cannot
        // upgrade answer `NO`, and no `LOGIN` follows on that socket.
        futures::executor::block_on(client.run_command_and_check_ok("STARTTLS", None))
            .map_err(|error| map_error(config, operation, &error, false))?;
        let io = client.into_inner();
        let tls = tls.ok_or_else(|| {
            MailError::not_configured("IMAP STARTTLS", "没有可用的 TLS 客户端配置")
        })?;
        let io = transport::upgrade_starttls(io, &config.host, tls)?;
        client = async_imap::Client::new(io);
    }

    let user = config.user.clone();
    match futures::executor::block_on(client.login(&user, password.expose())) {
        Ok(session) => Ok(session),
        Err((error, _client)) => Err(map_error(config, operation, &error, true)),
    }
}

/// Map an `async_imap` failure onto the typed taxonomy and redact it.
pub(crate) fn map_error(
    config: &ImapConfig,
    operation: &'static str,
    error: &async_imap::error::Error,
    auth_phase: bool,
) -> MailError {
    use async_imap::error::Error;

    let endpoint = config.endpoint();
    let mapped = match error {
        Error::Io(io) => transport::io_error(operation, &endpoint, io),
        Error::ConnectionLost => MailError::network(format!(
            "【{operation}】IMAP 服务器断开了连接（{endpoint}）"
        )),
        Error::Bad(text) if auth_phase => MailError::auth(format!(
            "【{operation}】登录被服务器拒绝（{endpoint}）：{text}"
        )),
        Error::No(text) if auth_phase => MailError::auth(format!(
            "【{operation}】登录被服务器拒绝（{endpoint}）：{text}"
        )),
        // A non-authentication NO reports a rejected operation. Capabilities,
        // not free-form response text, govern any unsupported fallback.
        Error::Bad(text) | Error::No(text) => MailError::protocol(format!(
            "【{operation}】服务器拒绝该命令（{endpoint}）：{text}"
        )),
        Error::Parse(parse) => MailError::protocol(format!(
            "【{operation}】无法解析服务器响应（{endpoint}）：{parse}"
        )),
        Error::Validate(bad) => MailError::protocol(format!(
            "【{operation}】命令参数不合法（{endpoint}）：{bad}"
        )),
        Error::Append => MailError::protocol(format!(
            "【{operation}】服务器拒绝写入已发送副本（{endpoint}）"
        )),
        other => MailError::protocol(format!("【{operation}】IMAP 失败（{endpoint}）：{other}")),
    };
    redacted(config, mapped)
}

/// Re-build the error with every credential occurrence replaced.
fn redacted(config: &ImapConfig, error: MailError) -> MailError {
    let safe = redact(error.message(), &[config.user.as_str()]);
    if safe == error.message() {
        return error;
    }
    let code = error.code();
    MailError::new(code, safe).with_retryable(error.retryable())
}

/// Redact the password out of an already-built error.
///
/// `map_error` cannot see the password (it never enters a `MapError` path on
/// purpose), so the session-opening caller applies this last pass.
pub(crate) fn redact_password(mut error: MailError, password: &Secret) -> MailError {
    if password.is_empty() {
        return error;
    }
    let safe = redact(error.message(), &[password.expose()]);
    if safe != error.message() {
        let code = error.code();
        error = MailError::new(code, safe).with_retryable(error.retryable());
    }
    error
}
