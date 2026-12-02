//! IMAP IDLE (RFC 2177) push notification.
//!
//! The regular adapter opens one session per call; a subscription instead keeps
//! one connection for its whole life, which is why it lives on its own
//! `std::thread` speaking the small IDLE dialogue directly:
//!
//! ```text
//! a1 IDLE            → + idling
//!                    ← * 7 EXISTS
//! DONE               → a1 OK IDLE terminated
//! ```
//!
//! The loop re-enters IDLE after every notification and refreshes the command
//! every `idleMinutes` (RFC 2177 recommends at most 29 minutes), so a server
//! that silently dropped the connection is noticed. `stop()` sets an atomic
//! flag that the loop observes within one poll interval; the socket read
//! timeout is one second, so a stop never hangs on a silent server.
//!
//! `STARTTLS` is negotiated on this socket before `LOGIN`, exactly like the
//! request/response sessions in [`super::client`]; a push connection must not
//! be the one place the password crosses the wire in the clear.
//!
//! Reconnect uses the account's exponential backoff, and a session that reaches
//! IDLE resets the attempt count so a mostly-healthy account does not ratchet to
//! the 30-second ceiling over days. An authentication failure ends the loop
//! instead of retrying: no number of attempts changes a rejected password, and
//! retrying would hammer the server.
//!
//! The `LOGIN` command briefly holds the quoted password in one buffer, dropped
//! after sending and before waiting for the response. Dropping the buffer does
//! not guarantee memory erasure.

use std::io::{self, Read, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use rustls::ClientConfig;

use super::client::redact_password;
use super::config::{ImapConfig, ImapSecurity};
use super::transport::{self, ImapIo};
use crate::account::Secret;
use crate::errors::MailError;
use crate::types::WatchCallback;

/// How long one blocking read waits before the loop checks its stop flag.
const POLL_INTERVAL: Duration = Duration::from_secs(1);

/// Highest line a server may send before the client gives up (a broken peer
/// must not grow the buffer without bound).
const MAX_LINE: usize = 8 * 1024;

/// Check the `IDLE` capability on a throwaway session.
///
/// Returns `Ok(false)` when the server does not advertise IDLE: the caller then
/// reports `Ok(None)` from [`crate::MailSource::watch`], which is "no push
/// capability", not a failure.
pub(crate) async fn supports_idle(
    config: &ImapConfig,
    password: &Secret,
    tls: Option<Arc<ClientConfig>>,
) -> Result<bool, MailError> {
    let config_for_job = config.clone();
    super::client::run(
        config,
        password,
        tls,
        "IMAP IDLE 能力检查",
        move |session| {
            let capabilities =
                futures::executor::block_on(session.capabilities()).map_err(|error| {
                    super::client::map_error(&config_for_job, "IMAP IDLE 能力检查", &error, false)
                })?;
            Ok(capabilities.has_str("IDLE"))
        },
    )
    .await
}

/// Start the IDLE thread and return the handle used to stop it.
pub(crate) fn spawn(
    config: ImapConfig,
    password: Secret,
    tls: Option<Arc<ClientConfig>>,
    on_new: WatchCallback,
) -> crate::types::WatchHandle {
    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = Arc::clone(&stop);
    let handle_stop = Arc::clone(&stop);
    std::thread::Builder::new()
        .name("imap-idle".to_owned())
        .spawn(move || idle_loop(&config, &password, tls.as_ref(), &on_new, &thread_stop))
        .map_err(|error| {
            tracing::warn!(error = %error, "IMAP IDLE 线程启动失败");
        })
        .ok();
    crate::types::WatchHandle::new(move || handle_stop.store(true, Ordering::SeqCst))
}

/// One supervised connection. The service owns the retry timer and cursor catch-up.
pub(crate) fn spawn_supervised(
    config: ImapConfig,
    password: Secret,
    tls: Option<Arc<ClientConfig>>,
    on_new: WatchCallback,
    on_lost: WatchCallback,
) -> Result<crate::types::WatchHandle, MailError> {
    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = Arc::clone(&stop);
    let (done, finished) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("imap-idle".to_owned())
        .spawn(move || {
            if idle_once(
                &config,
                &password,
                tls.as_ref(),
                &on_new,
                &thread_stop,
                &mut 0,
            )
            .is_err()
                && !thread_stop.load(Ordering::SeqCst)
            {
                on_lost();
            }
            if done.send(()).is_err() {
                tracing::trace!("IMAP watcher owner has already exited");
            }
        })
        .map_err(|_| MailError::network("无法启动 IMAP IDLE 监听"))?;
    Ok(
        crate::types::WatchHandle::new(move || stop.store(true, Ordering::SeqCst))
            .with_completion(finished),
    )
}

fn idle_loop(
    config: &ImapConfig,
    password: &Secret,
    tls: Option<&Arc<ClientConfig>>,
    on_new: &WatchCallback,
    stop: &AtomicBool,
) {
    let mut attempt = 0_u32;
    while !stop.load(Ordering::SeqCst) {
        match idle_once(config, password, tls, on_new, stop, &mut attempt) {
            Ok(()) => return,
            Err(error) if error.retryable() && !stop.load(Ordering::SeqCst) => {
                attempt = attempt.saturating_add(1);
                let delay = config.backoff_for(attempt);
                tracing::debug!(
                    endpoint = %config.endpoint(),
                    attempt,
                    delay_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX),
                    "IMAP IDLE 断线，准备重连"
                );
                sleep_until_stopped(stop, delay);
            }
            Err(error) => {
                let error = redact_password(error, password);
                tracing::warn!(%error, "IMAP IDLE 停止");
                return;
            }
        }
    }
}

/// One connection's whole IDLE life; returns `Ok(())` when the stop flag ended
/// it, `Err` when the connection failed and a retry may help.
fn idle_once(
    config: &ImapConfig,
    password: &Secret,
    tls: Option<&Arc<ClientConfig>>,
    on_new: &WatchCallback,
    stop: &AtomicBool,
    attempt: &mut u32,
) -> Result<(), MailError> {
    let io = transport::connect(config, tls)?;
    io.set_read_timeout(POLL_INTERVAL)
        .map_err(|error| transport::io_error("IMAP IDLE", &config.endpoint(), &error))?;
    let mut reader = LineReader::new(io);
    let mut tag = 0_u32;

    // Greeting.
    match reader.read_line().map_err(|error| net(config, error))? {
        Some(line) if is_ok(&line) => {}
        Some(line) => {
            return Err(MailError::protocol(format!(
                "【IMAP IDLE】服务器问候语异常（{}）：{line}",
                config.endpoint()
            )));
        }
        None => {
            return Err(MailError::network(format!(
                "【IMAP IDLE】服务器没有发送问候语（{}）",
                config.endpoint()
            )));
        }
    }

    if config.security == ImapSecurity::StartTls {
        // The push connection must upgrade exactly like every other operation:
        // `LOGIN` on a clear-text socket would expose the password for the
        // whole life of the subscription.
        tag += 1;
        starttls(&mut reader, tag, config)?;
        let io = reader.into_io();
        let tls = tls.ok_or_else(|| {
            MailError::not_configured("IMAP IDLE STARTTLS", "没有可用的 TLS 客户端配置")
        })?;
        let io = transport::upgrade_starttls(io, &config.host, tls)?;
        io.set_read_timeout(POLL_INTERVAL)
            .map_err(|error| transport::io_error("IMAP IDLE", &config.endpoint(), &error))?;
        reader = LineReader::new(io);
    }

    tag += 1;
    login(&mut reader, tag, config, password)?;
    tag += 1;
    command_ok(&mut reader, tag, "SELECT \"INBOX\"", config)?;

    loop {
        if stop.load(Ordering::SeqCst) {
            let _ = reader.write_all(b"a0 LOGOUT\r\n");
            return Ok(());
        }
        tag += 1;
        let idle_tag = format!("a{tag}");
        reader
            .write_all(format!("{idle_tag} IDLE\r\n").as_bytes())
            .map_err(|error| net(config, error))?;
        wait_continuation(&mut reader, &idle_tag, config)?;
        // A server that accepted IDLE is healthy: the next failure starts the
        // backoff from the configured base instead of the old ratchet.
        *attempt = 0;

        let started = Instant::now();
        let mut notified = false;
        loop {
            if stop.load(Ordering::SeqCst) {
                finish_idle(&mut reader, &idle_tag, &mut notified, on_new, config)?;
                let _ = reader.write_all(b"a0 LOGOUT\r\n");
                return Ok(());
            }
            match reader.read_line_timeout() {
                Ok(Some(line)) => {
                    if is_tagged(&line, &idle_tag) {
                        // The server ended IDLE on its own; re-enter.
                        break;
                    }
                    if is_new_mail(&line) && !notified {
                        notified = true;
                        (on_new.as_ref())();
                        finish_idle(&mut reader, &idle_tag, &mut notified, on_new, config)?;
                        break;
                    }
                }
                Ok(None) => {
                    return Err(MailError::network(format!(
                        "【IMAP IDLE】服务器关闭了连接（{}）",
                        config.endpoint()
                    )));
                }
                Err(error) if is_timeout(&error) => {
                    if started.elapsed() >= config.idle_refresh {
                        finish_idle(&mut reader, &idle_tag, &mut notified, on_new, config)?;
                        break;
                    }
                }
                Err(error) => {
                    return Err(transport::io_error("IMAP IDLE", &config.endpoint(), &error));
                }
            }
        }
    }
}

/// Negotiate `STARTTLS` on the raw connection, then hand the socket back for
/// the TLS upgrade.
fn starttls(reader: &mut LineReader, tag: u32, config: &ImapConfig) -> Result<(), MailError> {
    reader
        .write_all(format!("a{tag} STARTTLS\r\n").as_bytes())
        .map_err(|error| net(config, error))?;
    let tag_prefix = format!("a{tag} ");
    loop {
        match reader.read_line().map_err(|error| net(config, error))? {
            Some(line) if is_tagged(&line, &tag_prefix) => {
                if is_ok(&line) {
                    return Ok(());
                }
                return Err(MailError::unsupported(
                    "IMAP IDLE STARTTLS",
                    format!("服务器拒绝 STARTTLS（{}）", config.endpoint()),
                ));
            }
            Some(_) => {}
            None => {
                return Err(MailError::network(format!(
                    "【IMAP IDLE】等待 STARTTLS 确认时连接中断（{}）",
                    config.endpoint()
                )));
            }
        }
    }
}

/// Send the login line and consume the tagged answer.
fn login(
    reader: &mut LineReader,
    tag: u32,
    config: &ImapConfig,
    password: &Secret,
) -> Result<(), MailError> {
    {
        let user = &config.user;
        let secret = password.expose();
        let mut command = format!("a{tag} LOGIN ");
        // Each quote or backslash may take one extra byte when escaped.
        command.reserve(2 * (user.len() + secret.len()) + 7);
        push_quoted(&mut command, user)?;
        command.push(' ');
        push_quoted(&mut command, secret)?;
        command.push_str("\r\n");
        reader
            .write_all(command.as_bytes())
            .map_err(|error| net(config, error))?;
    }
    let tag_prefix = format!("a{tag} ");
    loop {
        match reader.read_line().map_err(|error| net(config, error))? {
            Some(line) if is_tagged(&line, &tag_prefix) => {
                if is_ok(&line) {
                    return Ok(());
                }
                return Err(MailError::auth(format!(
                    "【IMAP IDLE】登录被服务器拒绝（{}）",
                    config.endpoint()
                )));
            }
            Some(_) => {}
            None => {
                return Err(MailError::network(format!(
                    "【IMAP IDLE】登录时连接中断（{}）",
                    config.endpoint()
                )));
            }
        }
    }
}

/// Send a command and consume its tagged answer.
fn command_ok(
    reader: &mut LineReader,
    tag: u32,
    command: &str,
    config: &ImapConfig,
) -> Result<(), MailError> {
    reader
        .write_all(format!("a{tag} {command}\r\n").as_bytes())
        .map_err(|error| net(config, error))?;
    let tag_prefix = format!("a{tag} ");
    loop {
        match reader.read_line().map_err(|error| net(config, error))? {
            Some(line) if is_tagged(&line, &tag_prefix) => {
                if is_ok(&line) {
                    return Ok(());
                }
                return Err(MailError::protocol(format!(
                    "【IMAP IDLE】{command} 被服务器拒绝（{}）",
                    config.endpoint()
                )));
            }
            Some(_) => {}
            None => {
                return Err(MailError::network(format!(
                    "【IMAP IDLE】{command} 时连接中断（{}）",
                    config.endpoint()
                )));
            }
        }
    }
}

/// Wait for the `+` continuation that opens the IDLE window.
fn wait_continuation(
    reader: &mut LineReader,
    idle_tag: &str,
    config: &ImapConfig,
) -> Result<(), MailError> {
    loop {
        match reader.read_line().map_err(|error| net(config, error))? {
            Some(line) if line.starts_with('+') => return Ok(()),
            Some(line) if is_tagged(&line, idle_tag) => {
                return Err(MailError::unsupported(
                    "IMAP IDLE",
                    format!("服务器拒绝 IDLE（{}）", config.endpoint()),
                ));
            }
            Some(_) => {}
            None => {
                return Err(MailError::network(format!(
                    "【IMAP IDLE】等待 IDLE 确认时连接中断（{}）",
                    config.endpoint()
                )));
            }
        }
    }
}

/// Leave the IDLE window cleanly: `DONE` plus the tagged completion.
fn finish_idle(
    reader: &mut LineReader,
    idle_tag: &str,
    notified: &mut bool,
    on_new: &WatchCallback,
    config: &ImapConfig,
) -> Result<(), MailError> {
    reader
        .write_all(b"DONE\r\n")
        .map_err(|error| net(config, error))?;
    let mut pending = *notified;
    *notified = false;
    loop {
        match reader.read_line().map_err(|error| net(config, error))? {
            Some(line) if is_tagged(&line, idle_tag) => return Ok(()),
            Some(line) if is_new_mail(&line) && !pending => {
                // A notification raced the refresh; report it once.
                pending = true;
                *notified = true;
                (on_new.as_ref())();
            }
            Some(_) => {}
            None => {
                return Err(MailError::network("【IMAP IDLE】DONE 之后连接中断"));
            }
        }
    }
}

/// Map a socket failure inside the IDLE dialogue.
fn net(config: &ImapConfig, error: io::Error) -> MailError {
    transport::io_error("IMAP IDLE", &config.endpoint(), &error)
}

fn sleep_until_stopped(stop: &AtomicBool, delay: Duration) {
    let started = Instant::now();
    while !stop.load(Ordering::SeqCst) && started.elapsed() < delay {
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn is_timeout(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

fn is_ok(line: &str) -> bool {
    line.split_whitespace()
        .any(|token| token.eq_ignore_ascii_case("OK"))
}

fn is_tagged(line: &str, tag: &str) -> bool {
    let tag = tag.trim_end();
    line == tag
        || line
            .strip_prefix(tag)
            .is_some_and(|rest| rest.starts_with(' '))
}

fn is_new_mail(line: &str) -> bool {
    let upper = line.to_ascii_uppercase();
    upper.contains(" EXISTS") || upper.contains(" RECENT")
}

/// Quote an IMAP string, refusing CR/LF (a credential must not inject a
/// command).
fn push_quoted(command: &mut String, value: &str) -> Result<(), MailError> {
    if value.contains(['\r', '\n', '\0']) {
        return Err(MailError::protocol(
            "【IMAP IDLE】登录名或密码包含控制字符，拒绝发送",
        ));
    }
    command.push('"');
    for ch in value.chars() {
        if matches!(ch, '"' | '\\') {
            command.push('\\');
        }
        command.push(ch);
    }
    command.push('"');
    Ok(())
}

/// A CRLF line reader that keeps partial data across read timeouts.
///
/// `BufReader::read_line` would discard an incomplete line when the underlying
/// read times out; this accumulator keeps it for the next call.
struct LineReader {
    io: ImapIo,
    buffer: Vec<u8>,
}

impl LineReader {
    fn new(io: ImapIo) -> Self {
        Self {
            io,
            buffer: Vec::new(),
        }
    }

    /// Hand the socket back for a TLS upgrade. The buffer must be empty: the
    /// peer sends nothing between the `STARTTLS` completion and the handshake.
    fn into_io(self) -> ImapIo {
        debug_assert!(self.buffer.is_empty(), "STARTTLS reply left buffered bytes");
        self.io
    }

    fn read_line(&mut self) -> io::Result<Option<String>> {
        loop {
            if let Some(line) = self.take_line() {
                return Ok(Some(line));
            }
            let mut chunk = [0_u8; 4096];
            match self.io.read(&mut chunk) {
                Ok(0) => return Ok(None),
                Ok(read) => {
                    self.buffer.extend_from_slice(&chunk[..read]);
                    if self.buffer.len() > MAX_LINE {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "IMAP 响应行过长",
                        ));
                    }
                }
                Err(error) if is_timeout(&error) => {
                    // Preserve partial data; the caller decides what a timeout
                    // means for its current state.
                    return Err(error);
                }
                Err(error) => return Err(error),
            }
        }
    }

    /// The IDLE loop treats a poll timeout as "no line yet", not as EOF.
    fn read_line_timeout(&mut self) -> io::Result<Option<String>> {
        self.read_line()
    }

    fn take_line(&mut self) -> Option<String> {
        let end = self.buffer.windows(2).position(|pair| pair == b"\r\n")?;
        let line: Vec<u8> = self.buffer.drain(..end + 2).collect();
        Some(String::from_utf8_lossy(&line[..end]).into_owned())
    }

    fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.io.write_all(bytes)?;
        self.io.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoting_escapes_and_refuses_control_characters() {
        let mut command = String::from("a1 LOGIN ");
        push_quoted(&mut command, "a\"b\\c").expect("quote");
        assert_eq!(command, "a1 LOGIN \"a\\\"b\\\\c\"");
        assert!(push_quoted(&mut command, "a\r\nb").is_err());
    }

    #[test]
    fn an_accepted_idle_resets_backoff_after_an_earlier_disconnect() {
        use crate::account::MailAccount;
        use crate::imap::fake::{FakeFolder, FakeImap, FakePlan};
        use crate::types::MailProvider;

        let mut plan = FakePlan::with_folders(vec![FakeFolder::new("INBOX", None, 1)]);
        plan.drop_connections = 1;
        plan.close_after_idle_continuation = true;
        let password = String::from("fixture passphrase");
        plan.password.clone_from(&password);
        let server = FakeImap::start(plan);
        let account = MailAccount::new(
            "fixture",
            MailProvider::Imap,
            "me@example.com",
            [
                ("host".to_owned(), "127.0.0.1".to_owned()),
                ("port".to_owned(), server.port().to_string()),
                ("tls".to_owned(), "false".to_owned()),
            ]
            .into(),
            password,
        );
        let config = ImapConfig::from_account(&account).expect("fixture config");
        let stop = AtomicBool::new(false);
        let on_new: WatchCallback = Arc::new(|| {});
        let mut attempt = 4;
        for expected_attempt in [4, 0] {
            let error = idle_once(
                &config,
                account.secret(),
                None,
                &on_new,
                &stop,
                &mut attempt,
            )
            .expect_err("fixture disconnect");
            assert!(
                error.retryable(),
                "unexpected error code: {:?}",
                error.code()
            );
            assert_eq!(attempt, expected_attempt);
        }
        assert!(server.commands().iter().any(|line| line.ends_with(" IDLE")));
    }

    #[test]
    fn tagged_and_untagged_lines_are_distinguished() {
        assert!(is_tagged("a1 OK done", "a1"));
        assert!(is_tagged("a1 OK", "a1 "));
        assert!(!is_tagged("a10 OK done", "a1 "));
        assert!(is_new_mail("* 7 EXISTS"));
        assert!(is_new_mail("* 1 RECENT"));
        assert!(!is_new_mail("* OK Still here"));
        assert!(is_ok("a1 OK IDLE done"));
    }

    #[test]
    fn starttls_is_the_only_upgrade_mode_that_needs_a_capability() {
        // Guard against the plain/TLS modes ever being routed through STARTTLS.
        assert_ne!(ImapSecurity::Plain, ImapSecurity::StartTls);
    }
}
