use std::{
    fs,
    net::SocketAddr,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use mc_shared::{api::CreateAccountInput, domain::MailProvider};
use mc_store::{crypto::SecretKey, db::Db, repos::accounts};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpSocket, TcpStream},
    process::{Child, Command},
    time::{sleep, timeout},
};
use uuid::Uuid;

const TOKEN: &str = "offline-sse-test-token";
const PASSWORD: &str = "offline-imap-test-credential";
const CACHED_TEXT: &str = "Cached text survives an offline mailbox.\n第二行";
const STAMP: &str = "2026-11-12T09:00:00.000Z";
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(5);

struct TestDirectory(PathBuf);

impl TestDirectory {
    fn create() -> Self {
        let path = std::env::temp_dir().join(format!("mc-fallback-sse-{}", Uuid::new_v4()));
        fs::create_dir(&path).expect("create temporary data directory");
        Self(path)
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_dir_all(&self.0) {
            eprintln!("could not remove test data directory: {error}");
        }
    }
}

fn seed(data_dir: &Path, upstream: SocketAddr) {
    let db = Db::open(data_dir.join("mailcollect.sqlite")).expect("temporary SQLite store");
    let key = SecretKey::load_or_create(data_dir).expect("test encryption key");
    db.transaction(|tx| {
        let account = accounts::create(
            tx,
            &key,
            &CreateAccountInput {
                provider: MailProvider::Imap,
                label: "Offline fixture".into(),
                email: "mailbox@example.test".into(),
                config: [
                    ("host".into(), upstream.ip().to_string()),
                    ("port".into(), upstream.port().to_string()),
                    ("tls".into(), "false".into()),
                    ("timeoutMs".into(), "500".into()),
                    ("retries".into(), "0".into()),
                ]
                .into(),
                secret: PASSWORD.into(),
                send: None,
            },
        )?;
        let account_id = &account.account.id;
        tx.execute(
            "UPDATE accounts SET enabled = 0 WHERE id = ?1",
            [account_id],
        )?;
        tx.execute(
            "INSERT INTO folders (id, account_id, path, name, role, created_at, updated_at)
             VALUES ('inbox', ?1, 'INBOX', 'INBOX', 'inbox', ?2, ?2)",
            (account_id, STAMP),
        )?;
        tx.execute(
            r#"INSERT INTO messages (id, account_id, folder_id, remote_key, uid, uidvalidity,
                                     subject, body_text, body_html, sent_at, created_at, updated_at)
              VALUES ('cached', ?1, 'inbox', 'imap:INBOX:7:11', '11', 7, 'Offline fixture',
                      ?2, '<img src="https://example.test/tracker">', ?3, ?3, ?3)"#,
            (account_id, CACHED_TEXT, STAMP),
        )?;
        Ok(())
    })
    .expect("seed one offline message");
}

async fn start(data_dir: &Path) -> (Child, SocketAddr) {
    let address_file = data_dir.join("listen.addr");
    let mut child = Command::new(env!("CARGO_BIN_EXE_mc-server"))
        .env("MC_BIND", "127.0.0.1:0")
        .env("MC_DATA_DIR", data_dir)
        .env("MC_ADDR_FILE", &address_file)
        .env("MAILCOLLECT_TOKEN", TOKEN)
        .stdout(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("start mc-server");
    let address = timeout(RESPONSE_TIMEOUT, async {
        loop {
            if let Ok(address) = fs::read_to_string(&address_file)
                && let Ok(address) = address.trim().parse::<SocketAddr>()
            {
                return address;
            }
            assert!(child.try_wait().expect("server status").is_none());
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("server writes its listener address");
    (child, address)
}

async fn request(address: SocketAddr, path: &str) -> BufReader<TcpStream> {
    let mut stream = TcpStream::connect(address)
        .await
        .expect("connect to mc-server");
    stream
        .write_all(
            format!(
                "GET {path} HTTP/1.0\r\nHost: localhost\r\nAuthorization: Bearer {TOKEN}\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .expect("send authenticated request");
    BufReader::new(stream)
}

async fn read_block(reader: &mut BufReader<TcpStream>) -> String {
    let mut block = String::new();
    timeout(RESPONSE_TIMEOUT, async {
        loop {
            let mut line = String::new();
            assert!(reader.read_line(&mut line).await.expect("read HTTP line") > 0);
            if line == "\r\n" || line == "\n" {
                return;
            }
            block.push_str(&line);
        }
    })
    .await
    .expect("complete HTTP header or SSE frame");
    block
}

#[tokio::test]
async fn offline_detail_returns_cached_text_and_publishes_a_sanitized_sse_error() {
    let data_dir = TestDirectory::create();
    // Keep the port bound without listening so all upstream connects fail locally.
    let offline = TcpSocket::new_v4().expect("upstream fixture socket");
    offline
        .bind("127.0.0.1:0".parse().expect("loopback address"))
        .expect("reserve offline upstream port");
    seed(
        &data_dir.0,
        offline.local_addr().expect("offline upstream address"),
    );
    let (mut server, address) = start(&data_dir.0).await;

    let mut sse = request(address, "/api/events").await;
    let headers = read_block(&mut sse).await.to_ascii_lowercase();
    assert!(headers.starts_with("http/1.0 200 "), "{headers}");
    assert!(headers.contains("content-type: text/event-stream"));
    assert_eq!(read_block(&mut sse).await, "retry: 3000\n");
    let ready = read_block(&mut sse).await;
    assert!(ready.lines().any(|line| line == "event: ready"));
    assert!(ready.lines().any(|line| line == "data: {}"));
    assert!(!ready.lines().any(|line| line.starts_with("id:")));

    let mut detail = request(address, "/api/messages/cached").await;
    let headers = read_block(&mut detail).await;
    assert!(headers.starts_with("HTTP/1.0 200 "), "{headers}");
    let mut body = Vec::new();
    timeout(RESPONSE_TIMEOUT, detail.read_to_end(&mut body))
        .await
        .expect("detail response body")
        .expect("read cached detail");
    let response: Value = serde_json::from_slice(&body).expect("detail JSON");
    assert_eq!(response["message"]["id"], "cached");
    assert_eq!(response["body"], json!({"text": CACHED_TEXT, "html": null}));
    assert_eq!(response["attachments"], json!([]));

    let frame = read_block(&mut sse).await;
    assert!(frame.lines().any(|line| line == "event: error"));
    let id = frame
        .lines()
        .find_map(|line| line.strip_prefix("id: "))
        .expect("business event ID");
    let (epoch, sequence) = id.split_once(':').expect("epoch and sequence");
    assert!(Uuid::parse_str(epoch).is_ok());
    assert_eq!(sequence, "1");
    let data = frame
        .lines()
        .find_map(|line| line.strip_prefix("data: "))
        .expect("SSE error payload");
    assert_eq!(
        serde_json::from_str::<Value>(data).expect("event JSON"),
        json!({"message": "邮件服务器操作失败"})
    );
    for forbidden in [PASSWORD, TOKEN, "Cached text survives", "tracker"] {
        assert!(!frame.contains(forbidden));
    }
    server.kill().await.expect("stop fixture server");
}
