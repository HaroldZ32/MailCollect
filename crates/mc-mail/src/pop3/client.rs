//! One POP3 session and the reconnect loop that opens it.
//!
//! A session is *not* shared: every adapter call opens a connection, runs its
//! `USER`/`PASS` dialogue, does its work and `QUIT`s. POP3 has no push channel
//! and no server-side state worth keeping (no flags, no folder, no read
//! cursor), so a long-lived socket would buy nothing and would need
//! synchronisation to stay sound under `&self`. The client is polled, so one
//! connection per poll is the natural shape — and the reconnect requirement
//! becomes exactly "open it again with a backoff".

use std::io::{BufRead, BufReader, Write};

use super::config::Pop3Config;
use super::proto::{self, Status, UidlEntry};
use super::transport::{self, Connector, Stream};
use crate::errors::MailError;

/// A live, authenticated POP3 session.
///
/// Deliberately not `Debug`: it carries no secret, but a command loop that
/// prints its state is one refactor away from printing a `PASS` line.
pub(crate) struct Session {
    stream: BufReader<Box<dyn Stream>>,
    endpoint: String,
}

impl Session {
    /// Connect, read the greeting and authenticate.
    pub(crate) fn open(
        connector: &dyn Connector,
        config: &Pop3Config,
        password: &str,
    ) -> Result<Self, MailError> {
        let stream = connector.connect(config)?;
        let mut session = Self {
            stream: BufReader::new(stream),
            endpoint: config.endpoint(),
        };
        session.read_greeting()?;
        session.authenticate(&config.user, password)?;
        Ok(session)
    }

    /// `+OK` greeting; anything else is a server that refuses the session.
    fn read_greeting(&mut self) -> Result<(), MailError> {
        match self.read_status("POP3 连接")? {
            Status::Ok(_) => Ok(()),
            Status::Err(text) => Err(MailError::protocol(format!(
                "【POP3 连接】服务器拒绝连接（{}）：{text}",
                self.endpoint
            ))),
        }
    }

    /// `USER` then `PASS`.
    ///
    /// A `-ERR` on either command is [`MailError::auth`]: the user must fix a
    /// credential and retrying cannot help. A rejected login NAME is a login
    /// problem, not a protocol violation, so it must not surface as "无法识别的
    /// 响应". OAuth2/`AUTH` is out of scope (the v1.1 adapter supported the same
    /// two commands).
    fn authenticate(&mut self, user: &str, password: &str) -> Result<(), MailError> {
        self.send(&format!("USER {user}"), "POP3 认证")?;
        self.expect_login_ok()?;
        // The password goes on the wire exactly once and is never formatted into
        // an error, a log line or a `Debug` output.
        self.send(&format!("PASS {password}"), "POP3 认证")?;
        self.expect_login_ok()
    }

    /// Require a `+OK` for one login step, classifying a refusal as `Auth`.
    fn expect_login_ok(&mut self) -> Result<(), MailError> {
        match self.read_status("POP3 认证")? {
            Status::Ok(_) => Ok(()),
            Status::Err(text) => Err(MailError::auth(format!(
                "【POP3 认证】服务器拒绝登录（{}）：{text}",
                self.endpoint
            ))),
        }
    }

    /// `STAT` → the mailbox message count.
    pub(crate) fn stat(&mut self) -> Result<u32, MailError> {
        self.send("STAT", "POP3 检查")?;
        let text = self.expect_ok("POP3 检查")?;
        proto::stat_count(&text).ok_or_else(|| {
            MailError::protocol(format!(
                "【POP3 检查】无法识别的 STAT 响应（{}）：{text}",
                self.endpoint
            ))
        })
    }

    /// `UIDL` → every message's persistent identifier.
    pub(crate) fn uidl(&mut self) -> Result<Vec<UidlEntry>, MailError> {
        self.send("UIDL", "POP3 列出邮件")?;
        self.expect_ok("POP3 列出邮件")?;
        let payload = self.read_payload("POP3 列出邮件")?;
        Ok(proto::uidl_entries(&payload))
    }

    /// `RETR n` → the message bytes with byte-stuffing removed.
    pub(crate) fn retr(&mut self, message_number: u32) -> Result<Vec<u8>, MailError> {
        self.send(&format!("RETR {message_number}"), "POP3 拉取邮件")?;
        self.expect_ok("POP3 拉取邮件")?;
        self.read_payload("POP3 拉取邮件")
    }

    /// Say goodbye; failures are swallowed because the work is already done.
    pub(crate) fn quit(&mut self) {
        if self.send("QUIT", "POP3 收尾").is_ok() {
            let _ = self.read_status("POP3 收尾");
        }
    }

    /// Write one command line.
    fn send(&mut self, command: &str, operation: &str) -> Result<(), MailError> {
        let stream = self.stream.get_mut();
        stream
            .write_all(command.as_bytes())
            .and_then(|()| stream.write_all(b"\r\n"))
            .and_then(|()| stream.flush())
            .map_err(|error| transport::io_error(operation, &self.endpoint, &error))
    }

    /// Read one status line.
    fn read_status(&mut self, operation: &str) -> Result<Status, MailError> {
        let mut buffer = Vec::with_capacity(128);
        self.read_into(&mut buffer, operation)?;
        proto::parse_status(&buffer).ok_or_else(|| {
            MailError::protocol(format!(
                "【{operation}】无法识别的服务器响应（{}）：{}",
                self.endpoint,
                String::from_utf8_lossy(proto::trim_line(&buffer)).trim()
            ))
        })
    }

    /// Read a status line and require `+OK`, returning its text.
    fn expect_ok(&mut self, operation: &str) -> Result<String, MailError> {
        match self.read_status(operation)? {
            Status::Ok(text) => Ok(text),
            Status::Err(text) => Err(MailError::protocol(format!(
                "【{operation}】服务器返回错误（{}）：{text}",
                self.endpoint
            ))),
        }
    }

    /// Read a multi-line payload up to the terminating `.` line.
    ///
    /// The bytes are returned exactly as the server sent them (CRLF preserved)
    /// with RFC 1939 byte-stuffing undone, which is what the MIME parser
    /// expects.
    fn read_payload(&mut self, operation: &str) -> Result<Vec<u8>, MailError> {
        let mut payload = Vec::new();
        let mut line = Vec::with_capacity(1024);
        loop {
            self.read_into(&mut line, operation)?;
            if proto::trim_line(&line) == b"." {
                break;
            }
            payload.extend_from_slice(proto::unstuff_line(&line));
        }
        Ok(payload)
    }

    /// Read one CRLF-terminated line.
    fn read_into(&mut self, buffer: &mut Vec<u8>, operation: &str) -> Result<(), MailError> {
        buffer.clear();
        let read = self
            .stream
            .read_until(b'\n', buffer)
            .map_err(|error| transport::io_error(operation, &self.endpoint, &error))?;
        if read == 0 {
            return Err(MailError::network(format!(
                "【{operation}】连接被服务器关闭（{}）",
                self.endpoint
            )));
        }
        Ok(())
    }
}

/// Open a session, run `task` on it, and reconnect with an exponential backoff
/// while the failure is retryable.
///
/// Only a retryable failure is retried (network loss, timeout, a rate-limited
/// reply): an authentication or protocol rejection is reported at once, because
/// a second identical attempt cannot change it. `task` must be idempotent —
/// every method of the adapter is a read, so it is.
pub(crate) fn run_with_retry<T>(
    connector: &dyn Connector,
    config: &Pop3Config,
    password: &str,
    operation: &str,
    task: impl Fn(&mut Session) -> Result<T, MailError>,
) -> Result<T, MailError> {
    let mut attempt = 0_u32;
    loop {
        match run_once(connector, config, password, &task) {
            Ok(value) => return Ok(value),
            Err(error) => {
                if !error.retryable() || attempt >= config.retries {
                    return Err(error);
                }
                attempt += 1;
                // Only the classification is logged: the message itself may
                // quote the server, and a secret must never reach a log file.
                tracing::debug!(
                    operation,
                    attempt,
                    code = error.code().as_str(),
                    "POP3 失败，等待后重连"
                );
                std::thread::sleep(config.backoff_for(attempt));
            }
        }
    }
}

/// One attempt: open, run, `QUIT` on success.
fn run_once<T>(
    connector: &dyn Connector,
    config: &Pop3Config,
    password: &str,
    task: &impl Fn(&mut Session) -> Result<T, MailError>,
) -> Result<T, MailError> {
    let mut session = Session::open(connector, config, password)?;
    match task(&mut session) {
        Ok(value) => {
            session.quit();
            Ok(value)
        }
        // No `QUIT` after a failure: the session is already unusable, a cleanup
        // error would mask the real cause, and a `QUIT` is the only command that
        // could make a server commit a state change.
        Err(error) => Err(error),
    }
}
