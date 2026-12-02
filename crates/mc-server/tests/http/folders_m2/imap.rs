use super::*;
use std::sync::{Mutex, atomic::AtomicUsize};

pub(super) struct Imap {
    pub(super) address: SocketAddr,
    pub(super) folders: Arc<Mutex<BTreeMap<String, u32>>>,
    stop: Arc<AtomicBool>,
    pub(super) rename_count: Arc<AtomicUsize>,
    listener: Option<thread::JoinHandle<()>>,
}

impl Imap {
    pub(super) fn start() -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("listen IMAP");
        let address = listener.local_addr().expect("IMAP address");
        listener.set_nonblocking(true).expect("nonblocking");
        let folders = Arc::new(Mutex::new(BTreeMap::from([
            ("INBOX".into(), 0),
            ("Junk".into(), 0),
            ("Projects".into(), 0),
            ("Projects.Team".into(), 0),
            ("Projects.Team.Work".into(), 0),
            ("ArchiveBox".into(), 0),
            ("Busy".into(), 1),
        ])));
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop);
        let fixture = Arc::clone(&folders);
        let rename_count = Arc::new(AtomicUsize::new(0));
        let renamed = Arc::clone(&rename_count);
        let listener = thread::spawn(move || {
            thread::scope(|sessions| {
                while !worker_stop.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((socket, _)) => {
                            sessions.spawn(|| serve(socket, &fixture, &renamed));
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(3))
                        }
                        Err(error) => panic!("fixture accept: {error}"),
                    }
                }
            });
        });
        Self {
            address,
            folders,
            stop,
            rename_count,
            listener: Some(listener),
        }
    }
}

impl Drop for Imap {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.listener
            .take()
            .expect("fixture listener")
            .join()
            .expect("join fixture listener");
    }
}

#[test]
fn fixture_discards_partial_command_when_client_closes() {
    let fixture = Imap::start();
    let mut peer = TcpStream::connect(fixture.address).expect("connect partial command peer");
    peer.write_all(b"A031 ").expect("split IMAP command tag");
    peer.shutdown(std::net::Shutdown::Write)
        .expect("close before sending verb and CRLF");
    let mut reply = String::new();
    peer.read_to_string(&mut reply)
        .expect("fixture closes after incomplete command");
    assert_eq!(reply, "* OK folders fixture\r\n");
    // The scoped listener joins here; a parser panic must fail this test.
    drop(fixture);
}

fn serve(
    mut socket: TcpStream,
    folders: &Mutex<BTreeMap<String, u32>>,
    rename_count: &AtomicUsize,
) -> std::io::Result<()> {
    socket.set_read_timeout(Some(Duration::from_secs(1)))?;
    socket.write_all(b"* OK folders fixture\r\n")?;
    let mut reader = BufReader::new(socket);
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => return Ok(()),
            Ok(_) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                return Ok(());
            }
            Err(error) => return Err(error),
        }
        // read_line returns an unterminated fragment when a peer exits mid-write.
        // It is not a complete IMAP command and has no effect on fixture state.
        if !line.ends_with('\n') {
            return Ok(());
        }
        let mut words = line.split_whitespace();
        let tag = words.next().expect("IMAP tag");
        let verb = words.next().expect("IMAP verb").to_ascii_uppercase();
        let path = words.next().unwrap_or_default().trim_matches('"');
        let output = reader.get_mut();
        let mut rows = folders.lock().expect("fixture rows");
        match verb.as_str() {
            "LOGIN" => {}
            "CAPABILITY" => output.write_all(b"* CAPABILITY IMAP4rev1\r\n")?,
            "LIST" => {
                for name in rows.keys() {
                    let attributes = if name == "Junk" { "\\Junk" } else { "" };
                    write!(output, "* LIST ({attributes}) \".\" \"{name}\"\r\n")?;
                }
            }
            "STATUS" => {
                let count = rows[path];
                write!(
                    output,
                    "* STATUS \"{path}\" (MESSAGES {count} UNSEEN 0)\r\n"
                )?;
            }
            "SELECT" | "EXAMINE" => {
                let count = rows[path];
                write!(
                    output,
                    "* FLAGS (\\Seen)\r\n* {count} EXISTS\r\n* 0 RECENT\r\n* OK [UIDVALIDITY 41] stable\r\n"
                )?;
            }
            "UID" => output.write_all(b"* SEARCH\r\n")?,
            "CREATE" => {
                rows.insert(path.to_owned(), 0);
            }
            "RENAME" => {
                rename_count.fetch_add(1, Ordering::SeqCst);
                let target = words.next().expect("rename target").trim_matches('"');
                if target == "Rejected" {
                    write!(output, "{tag} NO fixture rejected rename\r\n")?;
                    continue;
                }
                let prefix = format!("{path}.");
                let subtree: Vec<_> = rows
                    .keys()
                    .filter(|name| *name == path || name.starts_with(&prefix))
                    .cloned()
                    .collect();
                for before in subtree {
                    let suffix = before.strip_prefix(path).expect("subtree suffix");
                    let value = rows.remove(&before).expect("subtree member");
                    rows.insert(format!("{target}{suffix}"), value);
                }
                if target == "LostReply" {
                    return Ok(());
                }
            }
            "DELETE" => {
                assert_eq!(rows.remove(path), Some(0));
            }
            "LOGOUT" => {
                write!(output, "* BYE fixture closing\r\n{tag} OK LOGOUT\r\n")?;
                return Ok(());
            }
            _ => {
                write!(output, "{tag} BAD unsupported fixture command\r\n")?;
                continue;
            }
        }
        write!(output, "{tag} OK {verb} completed\r\n")?;
    }
}
