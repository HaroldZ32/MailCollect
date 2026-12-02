use std::sync::{Arc, Mutex};

use mc_mail::errors::MailError;
use mc_mail::types::{
    AttachmentData, AttachmentInfo, DeleteOptions, FetchOptions, FetchResult, MailFuture,
    MailProvider, MailSource, MessageBody, MessageFlagsPatch, MessageRef, VerifyOutcome,
};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

use crate::app::test_support::{TEST_TOKEN, state};
use crate::state::AppState;

pub(super) const STAMP: &str = "2026-11-12T09:00:00.000Z";
pub(super) const LOCAL_TEXT: &str = "Local text\n\t季度 report 75%_confirmed";
pub(super) const BYTES: &[u8] = &[0, 255, 127, 10];
const CONTENTS: [(&str, &str, &str, bool); 3] = [
    ("file-a", "报告.svg", "image/svg+xml", false),
    (
        "file-pdf",
        "receipt.pdf",
        "Application/PDF; charset=utf-8",
        false,
    ),
    ("inline-a", "inline.png", "image/png", true),
];

#[derive(Default)]
pub(super) struct Fake {
    pub error: Option<MailError>,
    pub moved: Option<MessageRef>,
    pub references: Mutex<Vec<MessageRef>>,
    pub operation: Mutex<Vec<String>>,
}

impl Fake {
    fn record(&self, reference: MessageRef, operation: String) -> Result<(), MailError> {
        self.references.lock().expect("references").push(reference);
        self.operation.lock().expect("operations").push(operation);
        self.error.clone().map_or(Ok(()), Err)
    }
}

impl MailSource for Fake {
    fn provider(&self) -> MailProvider {
        MailProvider::Imap
    }

    fn verify(&self) -> MailFuture<'_, VerifyOutcome> {
        Box::pin(async { Ok(VerifyOutcome::new("offline fixture")) })
    }

    fn fetch(&self, _: FetchOptions) -> MailFuture<'_, FetchResult> {
        Box::pin(async { Ok(FetchResult::default()) })
    }

    fn close(&self) -> MailFuture<'_, ()> {
        Box::pin(async { panic!("route must not close the shared source") })
    }

    fn get_message(&self, reference: MessageRef) -> MailFuture<'_, MessageBody> {
        Box::pin(async move {
            let attachments = if reference.id == "22" {
                Vec::new()
            } else {
                infos()
            };
            self.record(reference.clone(), "detail".to_owned())?;
            Ok(MessageBody {
                id: reference.id,
                folder_id: reference.folder_id,
                subject: "remote subject".to_owned(),
                from_name: None,
                from_email: "alice@example.test".to_owned(),
                to: Vec::new(), cc: Vec::new(),
                sent_at: mc_shared::time::parse_instant(STAMP).expect("fixed stamp"),
                received_at: None,
                is_read: true,
                attachments,
                text: "remote body".to_owned(),
                html: Some("<p id='bad' class='evil' onclick='run()'>safe</p><svg>bad-svg</svg><script>bad-js</script><a href='javascript:run()'>bad link</a>".to_owned()),
            })
        })
    }

    fn get_attachment(
        &self,
        reference: MessageRef,
        attachment_id: &str,
    ) -> MailFuture<'_, AttachmentData> {
        let info = infos()
            .into_iter()
            .find(|info| info.id == attachment_id)
            .expect("known attachment");
        Box::pin(async move {
            self.record(reference, format!("download:{}", info.id))?;
            Ok(AttachmentData {
                info,
                content: BYTES.to_vec(),
            })
        })
    }

    fn set_flags(&self, reference: MessageRef, patch: MessageFlagsPatch) -> MailFuture<'_, ()> {
        Box::pin(async move { self.record(reference, format!("read:{:?}", patch.read)) })
    }

    fn move_message(
        &self,
        reference: MessageRef,
        target: &str,
    ) -> MailFuture<'_, Option<MessageRef>> {
        let operation = format!("move:{target}");
        Box::pin(async move {
            self.record(reference, operation)?;
            Ok(self.moved.clone())
        })
    }

    fn delete(&self, reference: MessageRef, options: DeleteOptions) -> MailFuture<'_, ()> {
        Box::pin(async move { self.record(reference, format!("delete:{}", options.permanent)) })
    }
}

fn infos() -> Vec<AttachmentInfo> {
    CONTENTS
        .into_iter()
        .map(|(id, filename, mime_type, inline)| AttachmentInfo {
            id: id.to_owned(),
            filename: filename.to_owned(),
            mime_type: mime_type.to_owned(),
            size: 912,
            inline,
        })
        .collect()
}

pub(super) struct Server {
    pub state: AppState,
    address: std::net::SocketAddr,
    task: JoinHandle<()>,
}

impl Server {
    pub async fn start(adapter: Arc<Fake>) -> Self {
        let state = state();
        assert!(
            state
                .services
                .install_mail_source("work", adapter)
                .is_none()
        );
        seed(&state);
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind fixture");
        let address = listener.local_addr().expect("fixture address");
        let router = crate::app::router(state.clone());
        let task =
            tokio::spawn(
                async move { axum::serve(listener, router).await.expect("serve fixture") },
            );
        Self {
            state,
            address,
            task,
        }
    }

    pub async fn call(&self, method: &str, path: &str, body: &str) -> Response {
        let mut stream = TcpStream::connect(self.address)
            .await
            .expect("connect fixture");
        let request = format!(
            "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nAuthorization: Bearer {TEST_TOKEN}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        stream
            .write_all(request.as_bytes())
            .await
            .expect("write request");
        let mut bytes = Vec::new();
        stream.read_to_end(&mut bytes).await.expect("read response");
        let end = bytes
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .expect("header end");
        let headers = std::str::from_utf8(&bytes[..end])
            .expect("UTF-8 headers")
            .to_owned();
        let status = headers
            .split_whitespace()
            .nth(1)
            .expect("status")
            .parse()
            .expect("numeric status");
        Response {
            status,
            headers,
            body: bytes.split_off(end + 4),
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub(super) struct Response {
    pub status: u16,
    pub body: Vec<u8>,
    headers: String,
}

impl Response {
    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).expect("JSON response")
    }

    pub fn header(&self, wanted: &str) -> Option<&str> {
        self.headers
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find_map(|(name, value)| name.eq_ignore_ascii_case(wanted).then(|| value.trim()))
    }

    pub fn assert_error(&self, status: u16, code: &str) {
        assert_eq!(self.status, status);
        assert_eq!(self.json()["error"]["code"], code);
    }
}

fn seed(state: &AppState) {
    state.db.transaction(|tx| {
        tx.execute("INSERT INTO accounts (id, provider, label, email, config_json, created_at, updated_at)
            VALUES ('work', 'imap', 'Work', 'me@example.test', '{}', ?1, ?1),
                   ('home', 'imap', 'Home', 'home@example.test', '{}', ?1, ?1)", [STAMP])?;
        tx.execute("INSERT INTO folders (id, account_id, path, name, role, unread_count, created_at, updated_at)
            VALUES ('inbox', 'work', 'INBOX', 'INBOX', 'inbox', 2, ?1, ?1),
                   ('archive', 'work', 'Localised Archive', 'Archive', 'archive', 0, ?1, ?1),
                   ('trash', 'work', 'Recycling', 'Trash', 'trash', 0, ?1, ?1),
                   ('other-inbox', 'home', 'INBOX', 'INBOX', 'inbox', 1, ?1, ?1)", [STAMP])?;
        tx.execute("INSERT INTO categories (id, name, created_at, updated_at)
            VALUES ('cat-a', 'A', ?1, ?1), ('cat-b', 'B', ?1, ?1)", [STAMP])?;
        for (id, account, folder, path, uid, is_read) in [
            ("a", "work", "inbox", "INBOX", "11", false),
            ("b", "work", "inbox", "INBOX", "22", false),
            ("c", "work", "archive", "Localised Archive", "33", false),
            ("d", "home", "other-inbox", "INBOX", "44", true),
        ] {
            tx.execute("INSERT INTO messages (id, account_id, folder_id, remote_key, uid, uidvalidity,
                        message_id, subject, from_email, body_text, body_html, sent_at, is_read, created_at, updated_at)
                VALUES (?1, ?2, ?3, ?4, ?5, 7, ?1, 'Invoice', 'alice@example.test', ?6, '<p>cached</p>', ?7, ?8, ?7, ?7)",
                (id, account, folder, format!("imap:{path}:7:{uid}"), uid, LOCAL_TEXT, STAMP, is_read))?;
        }
        tx.execute("INSERT INTO mail_categories (message_id, category_id, rule_id, created_at)
            VALUES ('a', 'cat-a', 'test', ?1), ('b', 'cat-b', 'test', ?1)", [STAMP])?;
        Ok(())
    }).expect("seed fixture");
}
