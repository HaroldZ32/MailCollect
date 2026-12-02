//! Scripted fake SMTP server used only by this module's tests.
//!
//! It speaks just enough RFC 5321 for the client: greeting, EHLO capabilities,
//! implicit TLS or STARTTLS, AUTH PLAIN/LOGIN, MAIL/RCPT/DATA/QUIT, and
//! scripted failures (rejected recipients, MAIL FROM failure, credential
//! rejection with the password echoed back so redaction is testable). The
//! captured DATA bodies prove what actually went over the wire.

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use rustls::{ServerConfig, ServerConnection, StreamOwned};

use super::transport;

const CERT_PEM: &str = include_str!("testdata/server.pem");
const KEY_PEM: &str = include_str!("testdata/server-key.pem");

/// The test-only CA file the client config points its `caFile` at.
pub(super) fn test_ca_file() -> std::path::PathBuf {
    std::path::PathBuf::from(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/src/smtp/testdata/ca.pem"
    ))
}

/// What the fixture does with the first byte of the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
    /// TLS from the first byte (port 465 behaviour).
    ImplicitTls,
    /// Plain greeting, STARTTLS upgrade when advertised.
    StartTls,
    /// Accept the TCP connection and stay silent, so the client read times out.
    Silent,
}

/// Knobs for one fixture.
#[derive(Debug, Clone)]
pub(super) struct Behaviour {
    pub mode: Mode,
    pub username: String,
    pub password: String,
    pub auth_mechanisms: Vec<&'static str>,
    pub offer_starttls: bool,
    pub reject_recipients: Vec<(String, u16)>,
    pub fail_mail_from: Option<u16>,
    pub fail_auth: Option<u16>,
    pub final_data_failures: VecDeque<u16>,
    pub echo_password_on_auth_failure: bool,
}

impl Default for Behaviour {
    fn default() -> Self {
        Self {
            mode: Mode::ImplicitTls,
            username: "user@example.com".to_owned(),
            password: "hunter2".to_owned(),
            auth_mechanisms: vec!["PLAIN", "LOGIN"],
            offer_starttls: true,
            reject_recipients: Vec::new(),
            fail_mail_from: None,
            fail_auth: None,
            final_data_failures: VecDeque::new(),
            echo_password_on_auth_failure: false,
        }
    }
}

/// A listening fake server; dropping it shuts the listener down.
pub(super) struct Fixture {
    addr: SocketAddr,
    /// Every DATA body the server accepted, in order, with dot-stuffing undone.
    pub captured: Arc<Mutex<Vec<Vec<u8>>>>,
    /// AUTH mechanisms the client actually used.
    pub auth_used: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Fixture {
    pub(super) fn start(behaviour: Behaviour) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind fake smtp");
        listener
            .set_nonblocking(true)
            .expect("nonblocking listener");
        let addr = listener.local_addr().expect("fixture address");
        let captured = Arc::new(Mutex::new(Vec::new()));
        let auth_used = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));

        let handle = {
            let captured = Arc::clone(&captured);
            let auth_used = Arc::clone(&auth_used);
            let stop = Arc::clone(&stop);
            thread::spawn(move || {
                let mut held = Vec::new();
                let mut behaviour = behaviour;
                while !stop.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((socket, _)) => {
                            let _ = socket.set_nodelay(true);
                            if behaviour.mode == Mode::Silent {
                                held.push(socket);
                                continue;
                            }
                            serve(socket, &mut behaviour, &captured, &auth_used);
                        }
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            })
        };

        Self {
            addr,
            captured,
            auth_used,
            stop,
            handle: Some(handle),
        }
    }

    pub(super) fn port(&self) -> u16 {
        self.addr.port()
    }

    pub(super) fn captured_messages(&self) -> Vec<Vec<u8>> {
        self.captured
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(super) fn used_mechanisms(&self) -> Vec<String> {
        self.auth_used
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Wake a possibly blocked state; the nonblocking accept loop notices
        // the flag within a few milliseconds either way.
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(100));
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

enum FakeStream {
    Plain(TcpStream),
    Tls(Box<StreamOwned<ServerConnection, TcpStream>>),
    Closed,
}

impl Read for FakeStream {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(socket) => socket.read(buffer),
            Self::Tls(stream) => stream.read(buffer),
            Self::Closed => Err(io::Error::from(io::ErrorKind::NotConnected)),
        }
    }
}

impl Write for FakeStream {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        match self {
            Self::Plain(socket) => socket.write(buffer),
            Self::Tls(stream) => stream.write(buffer),
            Self::Closed => Err(io::Error::from(io::ErrorKind::NotConnected)),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Plain(socket) => socket.flush(),
            Self::Tls(stream) => stream.flush(),
            Self::Closed => Ok(()),
        }
    }
}

fn server_config() -> Arc<ServerConfig> {
    static CONFIG: OnceLock<Arc<ServerConfig>> = OnceLock::new();
    Arc::clone(CONFIG.get_or_init(|| {
        let certificates = transport::pem_certificates(CERT_PEM.as_bytes());
        let key = transport::pem_private_key(KEY_PEM.as_bytes()).expect("test private key");
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let config = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("protocol versions")
            .with_no_client_auth()
            .with_single_cert(certificates, key)
            .expect("test server certificate");
        Arc::new(config)
    }))
}

fn tls_accept(socket: TcpStream) -> Option<StreamOwned<ServerConnection, TcpStream>> {
    let connection = ServerConnection::new(server_config()).ok()?;
    Some(StreamOwned::new(connection, socket))
}

fn serve(
    socket: TcpStream,
    behaviour: &mut Behaviour,
    captured: &Mutex<Vec<Vec<u8>>>,
    auth_used: &Mutex<Vec<String>>,
) {
    let _ = socket.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = socket.set_write_timeout(Some(Duration::from_secs(10)));

    let mut stream = match behaviour.mode {
        Mode::ImplicitTls => match tls_accept(socket) {
            Some(stream) => FakeStream::Tls(Box::new(stream)),
            None => return,
        },
        _ => FakeStream::Plain(socket),
    };
    let mut tls_active = behaviour.mode == Mode::ImplicitTls;

    if write_line(&mut stream, "220 fake-smtp ready").is_err() {
        return;
    }

    let mut authenticated = false;
    loop {
        let Some(line) = read_line(&mut stream) else {
            return;
        };
        let mut parts = line.splitn(2, ' ');
        let verb = parts.next().unwrap_or("").to_ascii_uppercase();
        let rest = parts.next().unwrap_or("").trim();

        match verb.as_str() {
            "EHLO" | "HELO" => {
                write_capabilities(&mut stream, behaviour, tls_active);
            }
            "STARTTLS" => {
                if behaviour.mode == Mode::StartTls && behaviour.offer_starttls && !tls_active {
                    if write_line(&mut stream, "220 Ready to start TLS").is_err() {
                        return;
                    }
                    let taken = std::mem::replace(&mut stream, FakeStream::Closed);
                    match taken {
                        FakeStream::Plain(socket) => match tls_accept(socket) {
                            Some(tls_stream) => {
                                stream = FakeStream::Tls(Box::new(tls_stream));
                                tls_active = true;
                            }
                            None => return,
                        },
                        _ => return,
                    }
                } else {
                    let _ = write_line(&mut stream, "502 STARTTLS not offered");
                }
            }
            "AUTH" => {
                if handle_auth(&mut stream, behaviour, rest, auth_used) {
                    authenticated = true;
                }
            }
            "MAIL" => {
                if !authenticated {
                    let _ = write_line(&mut stream, "530 5.7.0 Authentication required");
                } else if let Some(code) = behaviour.fail_mail_from {
                    let _ = write_line(&mut stream, &format!("{code} 5.1.0 MAIL FROM refused"));
                } else {
                    let _ = write_line(&mut stream, "250 2.1.0 Ok");
                }
            }
            "RCPT" => {
                let recipient = extract_address(rest);
                let rejected = behaviour
                    .reject_recipients
                    .iter()
                    .find(|(rejected, _)| rejected.eq_ignore_ascii_case(&recipient));
                if let Some((_, code)) = rejected {
                    let _ = write_line(&mut stream, &format!("{code} Recipient rejected"));
                } else {
                    let _ = write_line(&mut stream, "250 2.1.5 Ok");
                }
            }
            "DATA" => {
                if write_line(&mut stream, "354 End data with <CR><LF>.<CR><LF>").is_err() {
                    return;
                }
                let Some(data) = read_data(&mut stream) else {
                    return;
                };
                if let Some(code) = behaviour.final_data_failures.pop_front() {
                    let _ = write_line(
                        &mut stream,
                        &format!("{code} DATA rejected with {}", behaviour.password),
                    );
                } else {
                    captured
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push(data);
                    let _ = write_line(&mut stream, "250 2.0.0 Ok: queued as fake-1");
                }
            }
            "QUIT" => {
                let _ = write_line(&mut stream, "221 Bye");
                return;
            }
            "RSET" | "NOOP" => {
                let _ = write_line(&mut stream, "250 Ok");
            }
            _ => {
                let _ = write_line(&mut stream, "500 5.5.2 Unknown command");
            }
        }
    }
}

fn write_capabilities(stream: &mut FakeStream, behaviour: &Behaviour, tls_active: bool) {
    let mut lines = vec!["250-fake-smtp".to_owned()];
    if !behaviour.auth_mechanisms.is_empty() {
        lines.push(format!("250-AUTH {}", behaviour.auth_mechanisms.join(" ")));
    }
    if behaviour.mode == Mode::StartTls && behaviour.offer_starttls && !tls_active {
        lines.push("250-STARTTLS".to_owned());
    }
    lines.push("250 SIZE 10485760".to_owned());
    for line in lines {
        if write_line(stream, &line).is_err() {
            return;
        }
    }
}

/// Returns `true` when the exchange authenticated successfully.
fn handle_auth(
    stream: &mut FakeStream,
    behaviour: &Behaviour,
    rest: &str,
    auth_used: &Mutex<Vec<String>>,
) -> bool {
    let mut parts = rest.splitn(2, ' ');
    let mechanism = parts.next().unwrap_or("").to_ascii_uppercase();
    let initial = parts.next().unwrap_or("").trim().to_owned();

    match mechanism.as_str() {
        "PLAIN" => {
            let payload = if initial.is_empty() {
                if write_line(stream, "334 ").is_err() {
                    return false;
                }
                match read_line(stream) {
                    Some(line) => line,
                    None => return false,
                }
            } else {
                initial
            };
            let Some((user, password)) = decode_plain(&payload) else {
                let _ = write_line(stream, "501 5.5.2 Cannot decode AUTH PLAIN");
                return false;
            };
            auth_used
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push("PLAIN".to_owned());
            finish_auth(stream, behaviour, &user, &password)
        }
        "LOGIN" => {
            if write_line(stream, "334 VXNlcm5hbWU6").is_err() {
                return false;
            }
            let Some(user) = read_line(stream).map(|line| decode_base64_text(&line)) else {
                return false;
            };
            if write_line(stream, "334 UGFzc3dvcmQ6").is_err() {
                return false;
            }
            let Some(password) = read_line(stream).map(|line| decode_base64_text(&line)) else {
                return false;
            };
            auth_used
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push("LOGIN".to_owned());
            finish_auth(stream, behaviour, &user, &password)
        }
        _ => {
            let _ = write_line(stream, "504 5.5.4 Unrecognized authentication type");
            false
        }
    }
}

fn finish_auth(stream: &mut FakeStream, behaviour: &Behaviour, user: &str, password: &str) -> bool {
    if let Some(code) = behaviour.fail_auth {
        let _ = write_line(
            stream,
            &format!("{code} Authentication unavailable for {password}"),
        );
        false
    } else if user == behaviour.username && password == behaviour.password {
        let _ = write_line(stream, "235 2.7.0 Authentication successful");
        true
    } else if behaviour.echo_password_on_auth_failure {
        let _ = write_line(
            stream,
            &format!("535 5.7.8 Authentication failed for {user} with password {password}"),
        );
        false
    } else {
        let _ = write_line(stream, "535 5.7.8 Authentication failed");
        false
    }
}

fn decode_plain(payload: &str) -> Option<(String, String)> {
    let decoded = BASE64.decode(payload).ok()?;
    let text = String::from_utf8(decoded).ok()?;
    let parts: Vec<&str> = text.split('\0').collect();
    if parts.len() < 3 {
        return None;
    }
    Some((parts[1].to_owned(), parts[2].to_owned()))
}

fn decode_base64_text(value: &str) -> String {
    BASE64
        .decode(value.trim())
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .unwrap_or_default()
}

fn extract_address(rest: &str) -> String {
    if let (Some(start), Some(end)) = (rest.find('<'), rest.rfind('>'))
        && end > start
    {
        return rest[start + 1..end].trim().to_owned();
    }
    rest.rsplit(':').next().unwrap_or(rest).trim().to_owned()
}

fn read_data(stream: &mut FakeStream) -> Option<Vec<u8>> {
    let mut data = Vec::new();
    loop {
        let line = read_line(stream)?;
        if line == "." {
            return Some(data);
        }
        // Undo RFC 5321 dot-stuffing: a leading '.' was added by the sender.
        let line = line.strip_prefix('.').unwrap_or(&line);
        data.extend_from_slice(line.as_bytes());
        data.extend_from_slice(b"\r\n");
    }
}

fn read_line(stream: &mut FakeStream) -> Option<String> {
    let mut bytes = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        match stream.read(&mut byte) {
            Ok(0) => return None,
            Ok(_) => {
                if byte[0] == b'\n' {
                    break;
                }
                if byte[0] != b'\r' {
                    bytes.push(byte[0]);
                }
                if bytes.len() > 65_536 {
                    return None;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
    String::from_utf8(bytes).ok()
}

fn write_line(stream: &mut FakeStream, line: &str) -> io::Result<()> {
    let mut payload = Vec::with_capacity(line.len() + 2);
    payload.extend_from_slice(line.as_bytes());
    payload.extend_from_slice(b"\r\n");
    stream.write_all(&payload)?;
    stream.flush()
}
