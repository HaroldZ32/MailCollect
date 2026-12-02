//! A fake RFC 3501 IMAP server for the adapter's tests.
//!
//! It is deliberately small and strict: it records every command line it
//! received (so a test can assert the adapter used `UID MOVE`, `BODY.PEEK[]`
//! and never `\Seen` on a read), and it owns the whole dialogue, which is what
//! makes cursors, UIDVALIDITY resets, flags, Sent APPEND, IDLE and TLS testable
//! with no network, no account and no real mailbox.
//!
//! It speaks plain TCP by default; set [`FakePlan::tls`] to serve the same
//! dialogue through a real `rustls` handshake, and [`FakePlan::starttls`] to
//! accept `STARTTLS` and upgrade the same socket.

#![allow(clippy::missing_panics_doc)]

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rustls::{ServerConfig, ServerConnection, StreamOwned};

use super::transport;

/// Test CA: the only trust anchor the TLS tests pin (`caFile`).
pub(crate) const FIXTURE_CA_PEM: &[u8] = include_bytes!("../pop3/fixtures/tls/ca.pem");
/// The leaf certificate the fake server presents (CN=localhost, SAN includes
/// `127.0.0.1`), signed by [`FIXTURE_CA_PEM`].
const FIXTURE_SERVER_CERT_PEM: &[u8] = include_bytes!("../pop3/fixtures/tls/server.pem");
/// A second, unrelated CA: trusting it must NOT make the server certificate
/// valid.
pub(crate) const FIXTURE_OTHER_CA_PEM: &[u8] = include_bytes!("../pop3/fixtures/tls/other-ca.pem");
const FIXTURE_KEY_PEM: &[u8] = include_bytes!("../pop3/fixtures/tls/server-key.pem");

/// One message the fake mailbox holds.
#[derive(Clone, Debug, Default)]
pub(crate) struct FakeMessage {
    pub(crate) uid: u32,
    pub(crate) flags: Vec<String>,
    pub(crate) internal_date: String,
    pub(crate) body: Vec<u8>,
}

/// One mailbox.
#[derive(Clone, Debug)]
pub(crate) struct FakeFolder {
    pub(crate) name: String,
    pub(crate) special_use: Option<String>,
    pub(crate) uid_validity: u32,
    pub(crate) next_uid: u32,
    pub(crate) messages: Vec<FakeMessage>,
}

impl FakeFolder {
    pub(crate) fn new(name: &str, special_use: Option<&str>, uid_validity: u32) -> Self {
        Self {
            name: name.to_owned(),
            special_use: special_use.map(str::to_owned),
            uid_validity,
            next_uid: 1,
            messages: Vec::new(),
        }
    }

    /// Append a message and return the UID it was given.
    pub(crate) fn push(&mut self, body: impl Into<Vec<u8>>, flags: &[&str]) -> u32 {
        let uid = self.next_uid;
        self.next_uid += 1;
        self.messages.push(FakeMessage {
            uid,
            flags: flags.iter().map(|flag| (*flag).to_owned()).collect(),
            internal_date: "12-Nov-2026 10:00:00 +0800".to_owned(),
            body: body.into(),
        });
        uid
    }
}

/// How the fake server should behave for one test.
pub(crate) struct FakePlan {
    pub(crate) user: String,
    pub(crate) password: String,
    pub(crate) folders: Vec<FakeFolder>,
    /// `NO` text sent for a rejected login; include the password to prove the
    /// adapter redacts it.
    pub(crate) reject_login_detail: Option<String>,
    /// Close the first N accepted connections without a greeting.
    pub(crate) drop_connections: usize,
    /// Accept the connection and stay silent until the client gives up.
    pub(crate) silent: bool,
    pub(crate) tls: Option<Arc<ServerConfig>>,
    /// Accept `STARTTLS` and upgrade the socket.
    pub(crate) starttls: bool,
    pub(crate) capabilities: Vec<&'static str>,
    /// Push `* N EXISTS` after the client enters IDLE.
    pub(crate) exists_on_idle: bool,
    /// Close the connection immediately after acknowledging IDLE.
    pub(crate) close_after_idle_continuation: bool,
    /// Commit the UID MOVE, then disconnect before sending its tagged reply.
    pub(crate) lose_move_reply: bool,
    pub(crate) lose_store_reply: bool,
}

impl Default for FakePlan {
    fn default() -> Self {
        Self {
            user: "me@example.com".to_owned(),
            password: "hunter2".to_owned(),
            folders: Vec::new(),
            reject_login_detail: None,
            drop_connections: 0,
            silent: false,
            tls: None,
            starttls: false,
            capabilities: vec!["IMAP4rev1", "UIDPLUS", "MOVE", "IDLE"],
            exists_on_idle: false,
            close_after_idle_continuation: false,
            lose_move_reply: false,
            lose_store_reply: false,
        }
    }
}

impl FakePlan {
    pub(crate) fn with_folders(folders: Vec<FakeFolder>) -> Self {
        Self {
            folders,
            ..Self::default()
        }
    }
}

/// A running fake server; drop it to stop accepting.
pub(crate) struct FakeImap {
    addr: SocketAddr,
    commands: Arc<Mutex<Vec<String>>>,
    connections: Arc<AtomicUsize>,
    folders: Arc<Mutex<BTreeMap<String, FakeFolder>>>,
    shutdown: Arc<AtomicBool>,
    accept: Option<JoinHandle<()>>,
}

impl FakeImap {
    /// Bind a random loopback port and start serving.
    pub(crate) fn start(plan: FakePlan) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind fake IMAP");
        let addr = listener.local_addr().expect("fake addr");
        let commands = Arc::new(Mutex::new(Vec::new()));
        let connections = Arc::new(AtomicUsize::new(0));
        let shutdown = Arc::new(AtomicBool::new(false));
        let folders = Arc::new(Mutex::new(
            plan.folders
                .iter()
                .map(|folder| (folder.name.clone(), folder.clone()))
                .collect::<BTreeMap<_, _>>(),
        ));
        let plan = Arc::new(plan);
        let accept = {
            let commands = Arc::clone(&commands);
            let connections = Arc::clone(&connections);
            let folders = Arc::clone(&folders);
            let shutdown = Arc::clone(&shutdown);
            thread::spawn(move || {
                for stream in listener.incoming() {
                    if shutdown.load(Ordering::SeqCst) {
                        break;
                    }
                    let Ok(stream) = stream else { break };
                    let index = connections.fetch_add(1, Ordering::SeqCst);
                    if index < plan.drop_connections {
                        drop(stream);
                        continue;
                    }
                    let plan = Arc::clone(&plan);
                    let commands = Arc::clone(&commands);
                    let folders = Arc::clone(&folders);
                    thread::spawn(move || {
                        serve(stream, &plan, &commands, &folders);
                    });
                }
            })
        };
        Self {
            addr,
            commands,
            connections,
            folders,
            shutdown,
            accept: Some(accept),
        }
    }

    pub(crate) fn port(&self) -> u16 {
        self.addr.port()
    }

    /// Every command line received so far, in order.
    pub(crate) fn commands(&self) -> Vec<String> {
        self.commands.lock().expect("commands lock").clone()
    }

    pub(crate) fn connections(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }

    /// The flags currently set on `uid` in `folder`.
    pub(crate) fn flags(&self, folder: &str, uid: u32) -> Option<Vec<String>> {
        let folders = self.folders.lock().expect("folders lock");
        folders
            .get(folder)?
            .messages
            .iter()
            .find(|message| message.uid == uid)
            .map(|message| message.flags.clone())
    }

    /// The number of messages in `folder` (0 when it does not exist).
    pub(crate) fn len(&self, folder: &str) -> usize {
        self.folders
            .lock()
            .expect("folders lock")
            .get(folder)
            .map_or(0, |folder| folder.messages.len())
    }

    /// Append a message to `folder`, returning its UID (0 when missing).
    pub(crate) fn push(&self, folder: &str, body: impl Into<Vec<u8>>, flags: &[&str]) -> u32 {
        let mut folders = self.folders.lock().expect("folders lock");
        folders
            .get_mut(folder)
            .map_or(0, |folder| folder.push(body, flags))
    }

    /// Change a folder's UIDVALIDITY, simulating a server that renumbered it.
    pub(crate) fn set_uid_validity(&self, folder: &str, uid_validity: u32) {
        if let Some(folder) = self.folders.lock().expect("folders lock").get_mut(folder) {
            folder.uid_validity = uid_validity;
        }
    }
}

impl Drop for FakeImap {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.addr);
        if let Some(handle) = self.accept.take() {
            let _ = handle.join();
        }
    }
}

/// Serve one accepted connection: plain, implicit TLS, or STARTTLS-capable.
fn serve(
    stream: TcpStream,
    plan: &FakePlan,
    commands: &Mutex<Vec<String>>,
    folders: &Mutex<BTreeMap<String, FakeFolder>>,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    if plan.silent {
        thread::sleep(Duration::from_secs(3));
        return;
    }
    // A STARTTLS server starts in the clear and upgrades after the command;
    // only a non-STARTTLS plan speaks TLS from the first byte.
    match &plan.tls {
        Some(config) if !plan.starttls => {
            let Ok(connection) = ServerConnection::new(Arc::clone(config)) else {
                return;
            };
            let mut conn = Conn::Tls(Box::new(StreamOwned::new(connection, stream)));
            session(&mut conn, plan, commands, folders);
        }
        _ => {
            let mut conn = Conn::Plain(stream);
            session(&mut conn, plan, commands, folders);
        }
    }
}

/// One connection's dialogue.
fn session(
    conn: &mut Conn,
    plan: &FakePlan,
    commands: &Mutex<Vec<String>>,
    folders: &Mutex<BTreeMap<String, FakeFolder>>,
) {
    let mut buffer = Vec::new();
    if write_line(conn, "* OK [CAPABILITY IMAP4rev1] fake IMAP ready").is_err() {
        return;
    }
    let mut selected: Option<String> = None;
    loop {
        let line = match read_line(conn, &mut buffer) {
            Ok(Some(line)) => line,
            Ok(None) | Err(_) => return,
        };
        let (tag, rest) = split_tag(&line);
        if tag.is_empty() {
            // An untagged line from the client is only valid inside IDLE.
            continue;
        }
        let (verb, args) = split_verb(rest);
        let verb_upper = verb.to_ascii_uppercase();
        let recorded = if verb_upper == "LOGIN" {
            format!("{tag} LOGIN <redacted>")
        } else {
            line.clone()
        };
        commands.lock().expect("commands lock").push(recorded);
        let outcome = match verb_upper.as_str() {
            "CAPABILITY" => {
                let caps = plan.capabilities.join(" ");
                let _ = write_line(conn, &format!("* CAPABILITY {caps}"));
                write_line(conn, &format!("{tag} OK CAPABILITY completed"))
            }
            "LOGIN" => login(conn, plan, tag, &args),
            "STARTTLS" if plan.starttls => {
                if write_line(conn, &format!("{tag} OK Begin TLS negotiation now")).is_err() {
                    return;
                }
                let upgraded = std::mem::replace(conn, Conn::Closed);
                match upgraded.into_tcp() {
                    Some(stream) => {
                        let Ok(connection) = ServerConnection::new(Arc::clone(
                            plan.tls.as_ref().expect("tls config"),
                        )) else {
                            return;
                        };
                        *conn = Conn::Tls(Box::new(StreamOwned::new(connection, stream)));
                        Ok(())
                    }
                    None => write_line(conn, &format!("{tag} NO already TLS")),
                }
            }
            "LIST" => list(conn, folders, tag),
            "CREATE" => create(conn, folders, &args, tag),
            "RENAME" => rename(conn, folders, &args, tag),
            "DELETE" => delete_folder(conn, folders, &args, tag),
            "SELECT" => select(conn, folders, &args, &mut selected, tag),
            "STATUS" => status(conn, folders, &args, tag),
            "UID" => uid_command(
                conn,
                plan,
                folders,
                selected.as_deref(),
                tag,
                &args,
                commands,
            ),
            "APPEND" => append(conn, folders, &args, &mut buffer, tag),
            "IDLE" => idle(conn, plan, tag),
            "NOOP" => write_line(conn, &format!("{tag} OK NOOP completed")),
            "LOGOUT" => {
                let _ = write_line(conn, "* BYE fake IMAP logging out");
                let _ = write_line(conn, &format!("{tag} OK LOGOUT completed"));
                return;
            }
            other => write_line(conn, &format!("{tag} BAD unsupported command {other}")),
        };
        if outcome.is_err() {
            return;
        }
    }
}

fn login(conn: &mut Conn, plan: &FakePlan, tag: &str, args: &str) -> std::io::Result<()> {
    let values = tokens(args);
    let ok = values.len() >= 2 && values[0] == plan.user && values[1] == plan.password;
    if ok {
        return write_line(conn, &format!("{tag} OK [READ-WRITE] LOGIN completed"));
    }
    match &plan.reject_login_detail {
        Some(detail) => write_line(conn, &format!("{tag} NO [AUTHENTICATIONFAILED] {detail}")),
        None => write_line(
            conn,
            &format!("{tag} NO [AUTHENTICATIONFAILED] invalid credentials"),
        ),
    }
}

fn list(
    conn: &mut Conn,
    folders: &Mutex<BTreeMap<String, FakeFolder>>,
    tag: &str,
) -> std::io::Result<()> {
    let folders = folders.lock().expect("folders lock");
    for folder in folders.values() {
        let special = folder
            .special_use
            .as_deref()
            .map_or(String::new(), |flag| format!(" {flag}"));
        write_line(
            conn,
            &format!(
                "* LIST (\\HasNoChildren{special}) \"/\" \"{}\"",
                folder.name
            ),
        )?;
    }
    drop(folders);
    write_line(conn, &format!("{tag} OK LIST completed"))
}

fn select(
    conn: &mut Conn,
    folders: &Mutex<BTreeMap<String, FakeFolder>>,
    args: &str,
    selected: &mut Option<String>,
    tag: &str,
) -> std::io::Result<()> {
    let name = tokens(args).into_iter().next().unwrap_or_default();
    let folders = folders.lock().expect("folders lock");
    let Some(folder) = folders.get(&name) else {
        return write_line(conn, &format!("{tag} NO [NONEXISTENT] no such mailbox"));
    };
    let (exists, unseen, validity, next_uid) = (
        folder.messages.len(),
        folder
            .messages
            .iter()
            .filter(|message| {
                !message
                    .flags
                    .iter()
                    .any(|flag| flag.eq_ignore_ascii_case("\\Seen"))
            })
            .count(),
        folder.uid_validity,
        folder.next_uid,
    );
    drop(folders);
    write_line(conn, &format!("* {exists} EXISTS"))?;
    write_line(conn, &format!("* {unseen} RECENT"))?;
    write_line(
        conn,
        "* FLAGS (\\Seen \\Flagged \\Deleted \\Answered \\Draft)",
    )?;
    write_line(
        conn,
        "* OK [PERMANENTFLAGS (\\Seen \\Flagged \\Deleted \\Answered \\Draft \\*)] permanent",
    )?;
    write_line(conn, &format!("* OK [UIDVALIDITY {validity}] UIDs valid"))?;
    write_line(
        conn,
        &format!("* OK [UIDNEXT {next_uid}] predicted next UID"),
    )?;
    write_line(conn, &format!("{tag} OK [READ-WRITE] SELECT completed"))?;
    *selected = Some(name);
    Ok(())
}

fn create(
    conn: &mut Conn,
    folders: &Mutex<BTreeMap<String, FakeFolder>>,
    args: &str,
    tag: &str,
) -> std::io::Result<()> {
    let name = tokens(args).into_iter().next().unwrap_or_default();
    if name.is_empty() {
        return write_line(conn, &format!("{tag} BAD CREATE without mailbox"));
    }
    let mut folders = folders.lock().expect("folders lock");
    if folders.contains_key(&name) {
        return write_line(conn, &format!("{tag} NO [ALREADYEXISTS] mailbox exists"));
    }
    folders.insert(name.clone(), FakeFolder::new(&name, None, 1));
    drop(folders);
    write_line(conn, &format!("{tag} OK CREATE completed"))
}

fn rename(
    conn: &mut Conn,
    folders: &Mutex<BTreeMap<String, FakeFolder>>,
    args: &str,
    tag: &str,
) -> std::io::Result<()> {
    let values = tokens(args);
    let Some(from) = values.first().cloned() else {
        return write_line(conn, &format!("{tag} BAD RENAME without mailbox"));
    };
    let Some(to) = values.get(1).cloned() else {
        return write_line(conn, &format!("{tag} BAD RENAME without target"));
    };
    let mut folders = folders.lock().expect("folders lock");
    let Some(mut folder) = folders.remove(&from) else {
        return write_line(conn, &format!("{tag} NO [NONEXISTENT] no such mailbox"));
    };
    folder.name = to.clone();
    folders.insert(to, folder);
    drop(folders);
    write_line(conn, &format!("{tag} OK RENAME completed"))
}

fn delete_folder(
    conn: &mut Conn,
    folders: &Mutex<BTreeMap<String, FakeFolder>>,
    args: &str,
    tag: &str,
) -> std::io::Result<()> {
    let name = tokens(args).into_iter().next().unwrap_or_default();
    let mut folders = folders.lock().expect("folders lock");
    if folders.remove(&name).is_none() {
        return write_line(conn, &format!("{tag} NO [NONEXISTENT] no such mailbox"));
    }
    drop(folders);
    write_line(conn, &format!("{tag} OK DELETE completed"))
}

fn status(
    conn: &mut Conn,
    folders: &Mutex<BTreeMap<String, FakeFolder>>,
    args: &str,
    tag: &str,
) -> std::io::Result<()> {
    let values = tokens(args);
    let name = values.first().cloned().unwrap_or_default();
    let folders = folders.lock().expect("folders lock");
    let Some(folder) = folders.get(&name) else {
        return write_line(conn, &format!("{tag} NO no such mailbox"));
    };
    let unread = folder
        .messages
        .iter()
        .filter(|message| {
            !message
                .flags
                .iter()
                .any(|flag| flag.eq_ignore_ascii_case("\\Seen"))
        })
        .count();
    let messages = folder.messages.len();
    drop(folders);
    write_line(
        conn,
        &format!("* STATUS \"{name}\" (MESSAGES {messages} UNSEEN {unread})"),
    )?;
    write_line(conn, &format!("{tag} OK STATUS completed"))
}

fn uid_command(
    conn: &mut Conn,
    plan: &FakePlan,
    folders: &Mutex<BTreeMap<String, FakeFolder>>,
    selected: Option<&str>,
    tag: &str,
    args: &str,
    _commands: &Mutex<Vec<String>>,
) -> std::io::Result<()> {
    let (verb, args) = split_verb(args);
    let verb_upper = verb.to_ascii_uppercase();
    let Some(folder_name) = selected.map(str::to_owned) else {
        return write_line(conn, &format!("{tag} BAD no mailbox selected"));
    };
    match verb_upper.as_str() {
        "SEARCH" => search(conn, folders, &folder_name, &args, tag),
        "FETCH" => fetch(conn, folders, &folder_name, &args, tag),
        "STORE" => store(
            conn,
            folders,
            &folder_name,
            &args,
            tag,
            plan.lose_store_reply,
        ),
        "COPY" => copy_move(conn, folders, &folder_name, &args, tag, CopyMode::Copy),
        "MOVE" if plan.capabilities.contains(&"MOVE") => {
            let mode = if plan.lose_move_reply {
                CopyMode::MoveWithoutReply
            } else {
                CopyMode::Move
            };
            copy_move(conn, folders, &folder_name, &args, tag, mode)
        }
        "EXPUNGE" => expunge(conn, folders, &folder_name, &args, tag),
        other => write_line(conn, &format!("{tag} BAD unsupported UID command {other}")),
    }
}

fn search(
    conn: &mut Conn,
    folders: &Mutex<BTreeMap<String, FakeFolder>>,
    folder_name: &str,
    args: &str,
    tag: &str,
) -> std::io::Result<()> {
    let values = tokens(args);
    let mut index = 0;
    if values
        .get(index)
        .is_some_and(|value| value.eq_ignore_ascii_case("CHARSET"))
    {
        index += 2;
    }
    let mut uid_range: Option<(u32, Option<u32>)> = None;
    let mut subject: Option<String> = None;
    let mut from: Option<String> = None;
    let mut body: Option<String> = None;
    let mut unseen = false;
    while index < values.len() {
        let key = values[index].to_ascii_uppercase();
        index += 1;
        let value = values.get(index).cloned().unwrap_or_default();
        index += 1;
        match key.as_str() {
            "ALL" => {}
            "UID" => uid_range = parse_uid_range(&value),
            "SUBJECT" => subject = Some(value.to_ascii_lowercase()),
            "FROM" => from = Some(value.to_ascii_lowercase()),
            "BODY" => body = Some(value.to_ascii_lowercase()),
            "UNSEEN" => unseen = true,
            "SINCE" | "BEFORE" => {}
            _ => {}
        }
    }
    let folders = folders.lock().expect("folders lock");
    let Some(folder) = folders.get(folder_name) else {
        return write_line(conn, &format!("{tag} NO no such mailbox"));
    };
    let mut hits = Vec::new();
    for message in &folder.messages {
        if let Some((start, end)) = uid_range
            && !uid_in_range(message.uid, start, end)
        {
            continue;
        }
        if unseen
            && message
                .flags
                .iter()
                .any(|flag| flag.eq_ignore_ascii_case("\\Seen"))
        {
            continue;
        }
        let raw = String::from_utf8_lossy(&message.body).to_ascii_lowercase();
        if let Some(subject) = &subject
            && !raw.contains(subject)
        {
            continue;
        }
        if let Some(from) = &from
            && !raw.contains(from)
        {
            continue;
        }
        if let Some(body) = &body
            && !raw.contains(body)
        {
            continue;
        }
        hits.push(message.uid);
    }
    let joined = hits
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(" ");
    write_line(conn, &format!("* SEARCH {joined}"))?;
    write_line(conn, &format!("{tag} OK SEARCH completed"))
}

fn fetch(
    conn: &mut Conn,
    folders: &Mutex<BTreeMap<String, FakeFolder>>,
    folder_name: &str,
    args: &str,
    tag: &str,
) -> std::io::Result<()> {
    let values = tokens(args);
    let set = values.first().cloned().unwrap_or_default();
    let range = parse_set(&set);
    let folders = folders.lock().expect("folders lock");
    let Some(folder) = folders.get(folder_name) else {
        return write_line(conn, &format!("{tag} NO no such mailbox"));
    };
    let mut responses: Vec<(usize, FakeMessage)> = Vec::new();
    for (index, message) in folder.messages.iter().enumerate() {
        if uid_in_set(message.uid, &range) {
            responses.push((index + 1, message.clone()));
        }
    }
    drop(folders);
    for (sequence, message) in responses {
        let flags = message.flags.join(" ");
        write!(
            conn,
            "* {sequence} FETCH (UID {} FLAGS ({flags}) INTERNALDATE \"{}\" BODY[] {{{}}}\r\n",
            message.uid,
            message.internal_date,
            message.body.len()
        )?;
        conn.write_all(&message.body)?;
        write_line(conn, ")")?;
    }
    write_line(conn, &format!("{tag} OK FETCH completed"))
}

fn store(
    conn: &mut Conn,
    folders: &Mutex<BTreeMap<String, FakeFolder>>,
    folder_name: &str,
    args: &str,
    tag: &str,
    lose_reply: bool,
) -> std::io::Result<()> {
    let values = tokens(args);
    let set = values.first().cloned().unwrap_or_default();
    let operation = values
        .get(1)
        .cloned()
        .unwrap_or_default()
        .to_ascii_uppercase();
    let flag_text = values.get(2).cloned().unwrap_or_default();
    let add = operation.starts_with('+');
    let range = parse_set(&set);
    let mut folders = folders.lock().expect("folders lock");
    let Some(folder) = folders.get_mut(folder_name) else {
        return write_line(conn, &format!("{tag} NO no such mailbox"));
    };
    for message in &mut folder.messages {
        if !uid_in_set(message.uid, &range) {
            continue;
        }
        for flag in tokens(&flag_text) {
            let flag = flag.trim_matches(['(', ')']).to_owned();
            if flag.is_empty() {
                continue;
            }
            if add {
                if !message
                    .flags
                    .iter()
                    .any(|held| held.eq_ignore_ascii_case(&flag))
                {
                    message.flags.push(flag);
                }
            } else {
                message
                    .flags
                    .retain(|held| !held.eq_ignore_ascii_case(&flag));
            }
        }
    }
    drop(folders);
    if lose_reply {
        return Err(std::io::Error::new(
            std::io::ErrorKind::ConnectionAborted,
            "fixture dropped STORE reply",
        ));
    }
    write_line(conn, &format!("{tag} OK STORE completed"))
}

#[derive(PartialEq, Eq)]
enum CopyMode {
    Copy,
    Move,
    MoveWithoutReply,
}

fn copy_move(
    conn: &mut Conn,
    folders: &Mutex<BTreeMap<String, FakeFolder>>,
    folder_name: &str,
    args: &str,
    tag: &str,
    mode: CopyMode,
) -> std::io::Result<()> {
    let values = tokens(args);
    let set = values.first().cloned().unwrap_or_default();
    let target = values.get(1).cloned().unwrap_or_default();
    let range = parse_set(&set);
    let mut folders = folders.lock().expect("folders lock");
    let source = folders.get(folder_name).cloned();
    let Some(source) = source else {
        return write_line(conn, &format!("{tag} NO no such mailbox"));
    };
    if !folders.contains_key(&target) {
        return write_line(conn, &format!("{tag} NO [TRYCREATE] no such mailbox"));
    }
    let moving: Vec<FakeMessage> = source
        .messages
        .iter()
        .filter(|message| uid_in_set(message.uid, &range))
        .cloned()
        .collect();
    if let Some(destination) = folders.get_mut(&target) {
        for mut message in moving {
            message.uid = destination.next_uid;
            destination.next_uid += 1;
            destination.messages.push(message);
        }
    }
    if mode != CopyMode::Copy
        && let Some(source) = folders.get_mut(folder_name)
    {
        source
            .messages
            .retain(|message| !uid_in_set(message.uid, &range));
    }
    drop(folders);
    if mode == CopyMode::MoveWithoutReply {
        return Err(std::io::Error::new(
            std::io::ErrorKind::ConnectionAborted,
            "fixture dropped MOVE reply",
        ));
    }
    write_line(conn, &format!("{tag} OK completed"))
}

fn expunge(
    conn: &mut Conn,
    folders: &Mutex<BTreeMap<String, FakeFolder>>,
    folder_name: &str,
    args: &str,
    tag: &str,
) -> std::io::Result<()> {
    let values = tokens(args);
    let range = values.first().map_or(SetRange::All, |set| parse_set(set));
    let mut folders = folders.lock().expect("folders lock");
    let Some(folder) = folders.get_mut(folder_name) else {
        return write_line(conn, &format!("{tag} NO no such mailbox"));
    };
    let before = folder.messages.len();
    if matches!(range, SetRange::All) {
        folder.messages.retain(|message| {
            !message
                .flags
                .iter()
                .any(|flag| flag.eq_ignore_ascii_case("\\Deleted"))
        });
    } else {
        folder
            .messages
            .retain(|message| !uid_in_set(message.uid, &range));
    }
    let removed = before - folder.messages.len();
    drop(folders);
    for _ in 0..removed {
        write_line(conn, "* 1 EXPUNGE")?;
    }
    write_line(conn, &format!("{tag} OK EXPUNGE completed"))
}

fn append(
    conn: &mut Conn,
    folders: &Mutex<BTreeMap<String, FakeFolder>>,
    args: &str,
    buffer: &mut Vec<u8>,
    tag: &str,
) -> std::io::Result<()> {
    let values = tokens(args);
    let Some(name) = values.first().cloned() else {
        return write_line(conn, &format!("{tag} BAD APPEND without mailbox"));
    };
    let size = values
        .iter()
        .rev()
        .find_map(|value| value.strip_prefix('{').and_then(|v| v.strip_suffix('}')))
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    write_line(conn, "+ Ready for literal data")?;
    let mut body = vec![0_u8; size];
    read_exact_buffered(conn, buffer, &mut body)?;
    let mut crlf = [0_u8; 2];
    read_exact_buffered(conn, buffer, &mut crlf)?;
    let mut folders = folders.lock().expect("folders lock");
    let Some(folder) = folders.get_mut(&name) else {
        return write_line(conn, &format!("{tag} NO no such mailbox"));
    };
    let uid = folder.push(body, &["\\Seen"]);
    let validity = folder.uid_validity;
    drop(folders);
    write_line(
        conn,
        &format!("{tag} OK [APPENDUID {validity} {uid}] APPEND completed"),
    )
}

fn idle(conn: &mut Conn, plan: &FakePlan, tag: &str) -> std::io::Result<()> {
    if !plan.capabilities.contains(&"IDLE") {
        return write_line(conn, &format!("{tag} BAD IDLE not supported"));
    }
    write_line(conn, "+ idling")?;
    if plan.close_after_idle_continuation {
        return Err(std::io::ErrorKind::ConnectionAborted.into());
    }
    let started = Instant::now();
    let mut buffer = Vec::new();
    if plan.exists_on_idle {
        // The notification is queued before the read blocks: the client must
        // see it while it is in the IDLE window, not only at the next poll.
        std::thread::sleep(Duration::from_millis(100));
        write_line(conn, "* 1 EXISTS")?;
    }
    // Wait for DONE.
    loop {
        match read_line(conn, &mut buffer) {
            Ok(Some(line)) if line.trim().eq_ignore_ascii_case("DONE") => {
                return write_line(conn, &format!("{tag} OK IDLE terminated"));
            }
            Ok(Some(_)) => {}
            Ok(None) => return Ok(()),
            Err(_) => {
                if started.elapsed() > Duration::from_secs(5) {
                    return write_line(conn, &format!("{tag} OK IDLE terminated"));
                }
            }
        }
    }
}

/// The connection, plain or TLS.
enum Conn {
    Plain(TcpStream),
    Tls(Box<StreamOwned<ServerConnection, TcpStream>>),
    /// Placeholder left behind while a connection is upgraded; never read.
    Closed,
}

impl Conn {
    fn into_tcp(self) -> Option<TcpStream> {
        match self {
            Self::Plain(stream) => Some(stream),
            Self::Tls(stream) => Some(stream.get_ref().try_clone().ok()?),
            Self::Closed => None,
        }
    }
}

impl Read for Conn {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Plain(stream) => stream.read(buf),
            Self::Tls(stream) => stream.read(buf),
            Self::Closed => Ok(0),
        }
    }
}

impl Write for Conn {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Self::Plain(stream) => stream.write(buf),
            Self::Tls(stream) => stream.write(buf),
            Self::Closed => Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe)),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::Plain(stream) => stream.flush(),
            Self::Tls(stream) => stream.flush(),
            Self::Closed => Ok(()),
        }
    }
}

/// Fill `out` from the connection's already-buffered bytes first, then the
/// socket; a literal may arrive in the same packet as its command line.
fn read_exact_buffered(
    conn: &mut Conn,
    buffer: &mut Vec<u8>,
    out: &mut [u8],
) -> std::io::Result<()> {
    let take = buffer.len().min(out.len());
    out[..take].copy_from_slice(&buffer[..take]);
    buffer.drain(..take);
    if take < out.len() {
        conn.read_exact(&mut out[take..])?;
    }
    Ok(())
}

fn read_line(conn: &mut Conn, buffer: &mut Vec<u8>) -> std::io::Result<Option<String>> {
    loop {
        if let Some(end) = buffer.windows(2).position(|pair| pair == b"\r\n") {
            let line: Vec<u8> = buffer.drain(..end + 2).collect();
            return Ok(Some(String::from_utf8_lossy(&line[..end]).into_owned()));
        }
        let mut chunk = [0_u8; 4096];
        match conn.read(&mut chunk) {
            Ok(0) => return Ok(None),
            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
            Err(error) => return Err(error),
        }
    }
}

fn write_line(conn: &mut Conn, line: &str) -> std::io::Result<()> {
    conn.write_all(line.as_bytes())?;
    conn.write_all(b"\r\n")?;
    conn.flush()
}

/// Split `tag rest` from a command line.
fn split_tag(line: &str) -> (&str, &str) {
    match line.split_once(' ') {
        Some((tag, rest)) => (tag, rest),
        None => (line, ""),
    }
}

/// Split `verb rest` from a command's arguments.
fn split_verb(line: &str) -> (String, String) {
    match line.split_once(' ') {
        Some((verb, rest)) => (verb.to_owned(), rest.to_owned()),
        None => (line.to_owned(), String::new()),
    }
}

/// Tokenise IMAP arguments: quoted strings unquote, parenthesised groups stay
/// one token, and atom tokens stay as-is.
fn tokens(input: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut parens = 0_u32;
    for ch in input.chars() {
        match ch {
            '"' if parens == 0 => quoted = !quoted,
            '(' if !quoted => {
                parens += 1;
                current.push(ch);
            }
            ')' if !quoted && parens > 0 => {
                parens -= 1;
                current.push(ch);
            }
            ' ' if !quoted && parens == 0 => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            _ => current.push(ch),
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

/// A UID set as understood by the fake server.
#[derive(Clone, Debug)]
enum SetRange {
    All,
    Values(Vec<(u32, Option<u32>)>),
}

fn parse_set(raw: &str) -> SetRange {
    if raw.trim().is_empty() {
        return SetRange::All;
    }
    let mut values = Vec::new();
    for part in raw.split(',') {
        if part.trim().is_empty() {
            continue;
        }
        if let Some((start, end)) = part.split_once(':') {
            let start_uid = parse_uid_or_max(start);
            let end_uid = parse_uid_or_max(end);
            values.push((start_uid, Some(end_uid)));
        } else {
            let uid = parse_uid_or_max(part);
            values.push((uid, Some(uid)));
        }
    }
    SetRange::Values(values)
}

fn parse_uid_range(raw: &str) -> Option<(u32, Option<u32>)> {
    let (start, end) = raw.split_once(':')?;
    Some((parse_uid_or_max(start), Some(parse_uid_or_max(end))))
}

fn parse_uid_or_max(raw: &str) -> u32 {
    raw.trim().parse::<u32>().unwrap_or(u32::MAX)
}

fn uid_in_range(uid: u32, start: u32, end: Option<u32>) -> bool {
    let end = end.unwrap_or(u32::MAX);
    let (low, high) = if start <= end {
        (start, end)
    } else {
        (end, start)
    };
    uid >= low && uid <= high
}

fn uid_in_set(uid: u32, set: &SetRange) -> bool {
    match set {
        SetRange::All => true,
        SetRange::Values(values) => values
            .iter()
            .any(|(start, end)| uid_in_range(uid, *start, *end)),
    }
}

/// Build the TLS server configuration the fixture certificate needs.
pub(crate) fn tls_server_config() -> Arc<ServerConfig> {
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
pub(crate) fn write_ca(tag: &str, pem: &[u8]) -> PathBuf {
    let path = std::env::temp_dir().join(format!("mc-imap-{tag}-{}.pem", std::process::id()));
    std::fs::write(&path, pem).expect("write CA fixture");
    path
}
