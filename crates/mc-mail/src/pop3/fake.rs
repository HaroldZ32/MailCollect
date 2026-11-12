//! A fake RFC 1939 server for the adapter's tests.
//!
//! It is deliberately dumb and strict: it records every command it received (so
//! a test can assert the adapter never sent `DELE`), and it owns the whole
//! dialogue, which is what makes the dedupe, limit, backoff and TLS paths
//! testable with no network, no account and no real mailbox.
//!
//! It speaks plain TCP by default; set [`FakePlan::tls`] to serve the same
//! dialogue through a real `rustls` handshake, which is how the implicit-TLS
//! path is proven end to end.

#![allow(clippy::missing_panics_doc)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rustls::ServerConfig;

use super::transport;

/// Test CA: the only trust anchor the TLS tests pin (`caFile`).
pub(crate) const FIXTURE_CA_PEM: &[u8] = include_bytes!("fixtures/tls/ca.pem");
/// The leaf certificate the fake server presents (CN=localhost, SAN includes
/// `127.0.0.1`), signed by [`FIXTURE_CA_PEM`].
const FIXTURE_SERVER_CERT_PEM: &[u8] = include_bytes!("fixtures/tls/server.pem");
/// A second, unrelated CA: trusting it must NOT make the server certificate
/// valid.
pub(crate) const FIXTURE_OTHER_CA_PEM: &[u8] = include_bytes!("fixtures/tls/other-ca.pem");
const FIXTURE_KEY_PEM: &[u8] = include_bytes!("fixtures/tls/server-key.pem");

/// One message the fake mailbox holds.
#[derive(Clone, Debug)]
pub(crate) struct FakeMessage {
    /// The UIDL the server reports for it.
    pub(crate) uidl: String,
    /// The raw RFC 5322 bytes.
    pub(crate) body: Vec<u8>,
}

impl FakeMessage {
    pub(crate) fn new(uidl: &str, body: impl Into<Vec<u8>>) -> Self {
        Self {
            uidl: uidl.to_owned(),
            body: body.into(),
        }
    }
}

/// How the fake server should behave for one test.
#[derive(Default)]
pub(crate) struct FakePlan {
    /// The mailbox contents, in message-number order.
    pub(crate) messages: Vec<FakeMessage>,
    /// Accepted login name; empty accepts any.
    pub(crate) user: String,
    /// Accepted password; empty accepts any.
    pub(crate) password: String,
    /// When set, `PASS` answers with this exact `-ERR` line.
    pub(crate) pass_error: Option<String>,
    /// Close the first N accepted connections without a greeting.
    pub(crate) drop_connections: usize,
    /// Accept the connection and stay silent until the client gives up.
    pub(crate) silent: bool,
    /// Serve the dialogue over TLS with this configuration.
    pub(crate) tls: Option<Arc<ServerConfig>>,
}

impl FakePlan {
    /// A plan with a known login and a mailbox.
    pub(crate) fn with_messages(messages: Vec<FakeMessage>) -> Self {
        Self {
            messages,
            user: "me@example.com".to_owned(),
            password: "hunter2".to_owned(),
            ..Self::default()
        }
    }

    fn octets(&self) -> usize {
        self.messages.iter().map(|message| message.body.len()).sum()
    }
}

/// A running fake server; drop it to stop accepting.
pub(crate) struct FakePop3 {
    addr: SocketAddr,
    commands: Arc<Mutex<Vec<String>>>,
    connections: Arc<AtomicUsize>,
    shutdown: Arc<AtomicBool>,
    accept: Option<JoinHandle<()>>,
}

impl FakePop3 {
    /// Bind a random loopback port and start serving.
    pub(crate) fn start(plan: FakePlan) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind fake POP3");
        let addr = listener.local_addr().expect("fake addr");
        let commands = Arc::new(Mutex::new(Vec::new()));
        let connections = Arc::new(AtomicUsize::new(0));
        let shutdown = Arc::new(AtomicBool::new(false));
        let plan = Arc::new(plan);
        let accept = {
            let commands = Arc::clone(&commands);
            let connections = Arc::clone(&connections);
            let shutdown = Arc::clone(&shutdown);
            thread::spawn(move || {
                for stream in listener.incoming() {
                    if shutdown.load(Ordering::SeqCst) {
                        break;
                    }
                    let Ok(stream) = stream else { break };
                    let index = connections.fetch_add(1, Ordering::SeqCst);
                    if index < plan.drop_connections {
                        // Simulates a server that accepts and hangs up: the
                        // client must classify it as a retryable loss.
                        drop(stream);
                        continue;
                    }
                    let plan = Arc::clone(&plan);
                    let commands = Arc::clone(&commands);
                    thread::spawn(move || serve_stream(stream, &plan, &commands));
                }
            })
        };
        Self {
            addr,
            commands,
            connections,
            shutdown,
            accept: Some(accept),
        }
    }

    /// The port the fake server listens on.
    pub(crate) fn port(&self) -> u16 {
        self.addr.port()
    }

    /// Every command line received so far, in order.
    pub(crate) fn commands(&self) -> Vec<String> {
        self.commands.lock().expect("commands lock").clone()
    }

    /// The command verbs received so far (upper-case, first token).
    pub(crate) fn verbs(&self) -> Vec<String> {
        self.commands()
            .iter()
            .filter_map(|line| line.split_whitespace().next())
            .map(str::to_ascii_uppercase)
            .collect()
    }

    /// How many connections the listener accepted.
    pub(crate) fn connections(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }
}

impl Drop for FakePop3 {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        // Unblock `accept` so the thread can observe the flag and exit.
        let _ = TcpStream::connect(self.addr);
        if let Some(accept) = self.accept.take() {
            let _ = accept.join();
        }
    }
}

/// Build the TLS server configuration from the committed fixture.
pub(crate) fn tls_server_config() -> Arc<ServerConfig> {
    // Leaf first, then the issuing CA: the chain a real server would present.
    let mut certificates = transport::pem_certificates(FIXTURE_SERVER_CERT_PEM);
    certificates.extend(transport::pem_certificates(FIXTURE_CA_PEM));
    let key = transport::pem_private_key(FIXTURE_KEY_PEM).expect("fixture private key");
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("tls versions")
        .with_no_client_auth()
        .with_single_cert(certificates, key)
        .expect("tls certificate");
    Arc::new(config)
}

/// Write a fixture PEM to a per-process temp file and return its path, which is
/// what an account's `caFile` points at.
///
/// A temp file rather than a path into the source tree: the test then works from
/// any working directory and never depends on where the crate was checked out.
pub(crate) fn write_ca(tag: &str, pem: &[u8]) -> PathBuf {
    let path = std::env::temp_dir().join(format!("mc-pop3-{tag}-{}.pem", std::process::id()));
    std::fs::write(&path, pem).expect("write CA fixture");
    path
}

/// Serve one accepted connection.
fn serve_stream(stream: TcpStream, plan: &FakePlan, commands: &Mutex<Vec<String>>) {
    if plan.silent {
        // Hold the socket open without a greeting: the client must time out.
        thread::sleep(Duration::from_secs(3));
        return;
    }
    match &plan.tls {
        None => serve(&mut BufReader::new(stream), plan, commands),
        Some(config) => {
            let Ok(connection) = rustls::ServerConnection::new(Arc::clone(config)) else {
                return;
            };
            let mut session = rustls::StreamOwned::new(connection, stream);
            serve(&mut BufReader::new(&mut session), plan, commands);
            // Send the TLS close_notify so the client sees a clean end.
            session.conn.send_close_notify();
        }
    }
}

/// The POP3 dialogue itself, over any byte stream.
fn serve<S: Read + Write>(
    stream: &mut BufReader<S>,
    plan: &FakePlan,
    commands: &Mutex<Vec<String>>,
) {
    if reply(stream.get_mut(), "+OK fake POP3 ready").is_err() {
        return;
    }
    let mut line = String::new();
    loop {
        line.clear();
        match stream.read_line(&mut line) {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        let command = line.trim_end().to_owned();
        commands
            .lock()
            .expect("commands lock")
            .push(command.clone());
        let mut fields = command.splitn(2, ' ');
        let verb = fields.next().unwrap_or_default().to_ascii_uppercase();
        let argument = fields.next().unwrap_or_default().trim();
        let out = stream.get_mut();
        let outcome = match verb.as_str() {
            "USER" => {
                if plan.user.is_empty() || argument == plan.user {
                    reply(out, "+OK user accepted")
                } else {
                    reply(out, "-ERR [AUTH] unknown user")
                }
            }
            "PASS" => {
                if let Some(error) = &plan.pass_error {
                    reply(out, error)
                } else if plan.password.is_empty() || argument == plan.password {
                    reply(out, "+OK mailbox ready")
                } else {
                    reply(out, "-ERR [AUTH] invalid password")
                }
            }
            "STAT" => reply(
                out,
                &format!("+OK {} {}", plan.messages.len(), plan.octets()),
            ),
            "UIDL" => send_uidl(stream, plan),
            "RETR" => send_retr(stream, plan, argument),
            "QUIT" => {
                let _ = reply(out, "+OK bye");
                return;
            }
            other => reply(out, &format!("-ERR unknown command {other}")),
        };
        if outcome.is_err() {
            return;
        }
    }
}

fn send_uidl<S: Read + Write>(stream: &mut BufReader<S>, plan: &FakePlan) -> std::io::Result<()> {
    let out = stream.get_mut();
    reply(out, "+OK uidl follows")?;
    for (index, message) in plan.messages.iter().enumerate() {
        out.write_all(format!("{} {}\r\n", index + 1, message.uidl).as_bytes())?;
    }
    reply(out, ".")
}

fn send_retr<S: Read + Write>(
    stream: &mut BufReader<S>,
    plan: &FakePlan,
    argument: &str,
) -> std::io::Result<()> {
    let number = argument.parse::<usize>().unwrap_or(0);
    let out = stream.get_mut();
    let Some(message) = number
        .checked_sub(1)
        .and_then(|index| plan.messages.get(index))
    else {
        return reply(out, "-ERR no such message");
    };
    reply(out, &format!("+OK {} octets", message.body.len()))?;
    // Byte-stuff every line that begins with a dot, exactly as a real server
    // would, so the client's unstuffing is exercised rather than assumed.
    let body = message.body.strip_suffix(b"\r\n").unwrap_or(&message.body);
    for line in body.split(|byte| *byte == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.starts_with(b".") {
            out.write_all(b".")?;
        }
        out.write_all(line)?;
        out.write_all(b"\r\n")?;
    }
    reply(out, ".")
}

fn reply(out: &mut impl Write, line: &str) -> std::io::Result<()> {
    out.write_all(line.as_bytes())?;
    out.write_all(b"\r\n")?;
    out.flush()
}
