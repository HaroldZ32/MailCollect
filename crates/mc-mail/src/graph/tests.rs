//! Graph adapter tests.
//!
//! Everything runs through [`FakeHttp`] (scripted Graph/IdP responses) and
//! [`FakeAuth`] / the real [`DeviceCodeAuth`] with an injected clock and
//! sleeper. No test opens a socket, and real Graph login stays manual-only.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use futures::future::BoxFuture;
use serde_json::{Value, json};

use super::auth::{AuthOptions, DeviceCodeAuth, GraphAuth};
use super::config::{GraphConfig, MAIL_SEND_SCOPE};
use super::http::{GraphHttp, HttpMethod, HttpRequest, HttpResponse};
use super::{GraphClock, GraphOptions, GraphSleeper, GraphSource};
use crate::account::MailAccount;
use crate::errors::{MailError, MailErrorCode};
use crate::types::{
    DeleteOptions, DeviceCodeCallback, DeviceCodeNotice, FetchOptions, MailFuture, MailProvider,
    MailSearchQuery, MailSource, MessageFlagsPatch, MessageRef, SendRequest, SendTransport,
    SentCopyState, SyncCursor,
};

const BASE: &str = "https://graph.example.test/v1.0";
const TOKEN: &str = "graph-token";

/* ------------------------------- fixtures ------------------------------- */

struct TempCache {
    dir: PathBuf,
    path: PathBuf,
}

impl TempCache {
    fn new() -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("mc-graph-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("token-cache.json");
        Self { dir, path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempCache {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn account(cache: &Path) -> MailAccount {
    let config = BTreeMap::from([
        ("clientId".to_owned(), "app-123".to_owned()),
        ("cachePath".to_owned(), cache.to_string_lossy().into_owned()),
        ("baseUrl".to_owned(), BASE.to_owned()),
    ]);
    MailAccount::new(
        "acc-1",
        MailProvider::Graph,
        "alice@example.com",
        config,
        "unused-account-secret",
    )
}

type Handler = Box<dyn Fn(&HttpRequest) -> Result<HttpResponse, MailError> + Send + Sync>;

struct FakeHttp {
    handler: Handler,
    requests: Mutex<Vec<HttpRequest>>,
}

impl FakeHttp {
    fn new(
        handler: impl Fn(&HttpRequest) -> Result<HttpResponse, MailError> + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            handler: Box::new(handler),
            requests: Mutex::new(Vec::new()),
        })
    }

    fn requests(&self) -> Vec<HttpRequest> {
        self.requests.lock().expect("requests lock").clone()
    }

    fn count(&self) -> usize {
        self.requests.lock().expect("requests lock").len()
    }
}

impl GraphHttp for FakeHttp {
    fn execute<'a>(&'a self, request: HttpRequest) -> MailFuture<'a, HttpResponse> {
        self.requests
            .lock()
            .expect("requests lock")
            .push(request.clone());
        let result = (self.handler)(&request);
        Box::pin(async move { result })
    }
}

struct FakeAuth {
    token: Mutex<String>,
    extras: Mutex<Vec<Vec<String>>>,
    notice: Mutex<Option<DeviceCodeNotice>>,
    login_error: Mutex<Option<MailError>>,
    login_calls: AtomicUsize,
}

impl FakeAuth {
    fn new(token: &str) -> Arc<Self> {
        Arc::new(Self {
            token: Mutex::new(token.to_owned()),
            extras: Mutex::new(Vec::new()),
            notice: Mutex::new(None),
            login_error: Mutex::new(None),
            login_calls: AtomicUsize::new(0),
        })
    }
}

impl GraphAuth for FakeAuth {
    fn get_access_token<'a>(&'a self, extra_scopes: &'a [&'a str]) -> MailFuture<'a, String> {
        self.extras.lock().expect("extras lock").push(
            extra_scopes
                .iter()
                .map(|scope| (*scope).to_owned())
                .collect(),
        );
        let token = self.token.lock().expect("token lock").clone();
        Box::pin(async move {
            if token.is_empty() {
                Err(MailError::auth("no token"))
            } else {
                Ok(token)
            }
        })
    }

    fn login<'a>(&'a self, on_device_code: Option<DeviceCodeCallback>) -> MailFuture<'a, ()> {
        self.login_calls.fetch_add(1, Ordering::SeqCst);
        let notice = DeviceCodeNotice {
            user_code: "ABCD-EFGH".to_owned(),
            verification_uri: "https://microsoft.com/devicelogin".to_owned(),
            message: "open the page".to_owned(),
            expires_in_seconds: 900,
        };
        *self.notice.lock().expect("notice lock") = Some(notice.clone());
        if let Some(callback) = on_device_code {
            callback(notice);
        }
        let error = self.login_error.lock().expect("login error lock").clone();
        Box::pin(async move {
            if let Some(error) = error {
                Err(error)
            } else {
                Ok(())
            }
        })
    }
}

fn options(http: Arc<FakeHttp>, auth: Arc<FakeAuth>) -> GraphOptions {
    let http: Arc<dyn GraphHttp> = http;
    let auth: Arc<dyn GraphAuth> = auth;
    GraphOptions {
        http: Some(http),
        auth: Some(auth),
        ..GraphOptions::default()
    }
}

fn source(cache: &Path, http: Arc<FakeHttp>, auth: Arc<FakeAuth>) -> GraphSource {
    GraphSource::with_options(account(cache), options(http, auth)).expect("valid source")
}

fn response(status: u16, body: Value) -> HttpResponse {
    HttpResponse {
        status,
        body: serde_json::to_vec(&body).expect("json"),
    }
}

fn ok_json(body: Value) -> HttpResponse {
    response(200, body)
}

fn error_body(code: &str, message: &str) -> Value {
    json!({ "error": { "code": code, "message": message } })
}

/* ------------------------------ request helpers ------------------------------ */

fn decode_form(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' if index + 2 < bytes.len() => {
                if let Ok(byte) = u8::from_str_radix(&value[index + 1..index + 3], 16) {
                    out.push(byte);
                    index += 3;
                } else {
                    out.push(bytes[index]);
                    index += 1;
                }
            }
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn field(body: &[u8], key: &str) -> Option<String> {
    let text = String::from_utf8_lossy(body);
    text.split('&').find_map(|pair| {
        let (name, value) = pair.split_once('=')?;
        (name == key).then(|| decode_form(value))
    })
}

fn form_fields(body: &[u8]) -> Vec<(String, String)> {
    String::from_utf8_lossy(body)
        .split('&')
        .filter_map(|pair| {
            let (name, value) = pair.split_once('=')?;
            Some((name.to_owned(), decode_form(value)))
        })
        .collect()
}

fn message_json() -> Value {
    json!({
        "id": "m1",
        "internetMessageId": "<m1@example.com>",
        "conversationId": "c1",
        "subject": "Quarterly report",
        "from": { "emailAddress": { "name": "Ann", "address": "ann@example.com" } },
        "toRecipients": [{ "emailAddress": { "address": "alice@example.com" } }],
        "ccRecipients": [{ "emailAddress": { "address": "bob@example.com" } }],
        "sentDateTime": "2026-11-12T03:04:05.1234567Z",
        "receivedDateTime": "2026-11-12T03:04:06Z",
        "hasAttachments": false,
        "isRead": false,
        "body": { "contentType": "html", "content": "<p>Hello</p><blockquote>old</blockquote>" },
        "bodyPreview": "Hello",
        "internetMessageHeaders": [
            { "name": "List-Id", "value": "<list.example>" },
            { "name": "X-Other", "value": "drop me" }
        ]
    })
}

/* --------------------------------- source --------------------------------- */

#[test]
fn source_is_send_and_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<GraphSource>();
}

#[test]
fn missing_client_id_is_typed_before_any_request() {
    let cache = TempCache::new();
    let http = FakeHttp::new(|_| panic!("no request may be sent"));
    let auth = FakeAuth::new(TOKEN);
    let config = BTreeMap::from([
        (
            "cachePath".to_owned(),
            cache.path().to_string_lossy().into_owned(),
        ),
        ("baseUrl".to_owned(), BASE.to_owned()),
    ]);
    let account = MailAccount::new(
        "acc-1",
        MailProvider::Graph,
        "alice@example.com",
        config,
        "s",
    );
    let error = GraphSource::with_options(account, options(http.clone(), auth))
        .expect_err("missing clientId");
    assert_eq!(error.code(), MailErrorCode::NotConfigured);
    assert!(error.message().contains("clientId"));
    assert!(http.requests().is_empty());
}

#[test]
fn production_defaults_build_a_source_without_network() {
    let cache = TempCache::new();
    let source = GraphSource::new(account(cache.path())).expect("default source");
    assert_eq!(source.provider(), MailProvider::Graph);
    assert!(source.config().cache_path.ends_with("token-cache.json"));
}

#[test]
fn verify_checks_a_message_read() {
    let cache = TempCache::new();
    let http = FakeHttp::new(|request| {
        assert_eq!(request.method, HttpMethod::Get);
        assert_eq!(request.url, format!("{BASE}/me/messages?$top=1&$select=id"));
        Ok(ok_json(json!({ "value": [] })))
    });
    let source = source(cache.path(), http.clone(), FakeAuth::new(TOKEN));
    let outcome = block_on(source.verify()).expect("verify");
    assert!(outcome.detail.contains("alice@example.com"));
    assert_eq!(http.count(), 1);
}

#[test]
fn delta_fetch_maps_messages_and_resumes_from_the_cursor() {
    let cache = TempCache::new();
    let next_link = format!("{BASE}/me/messages/delta?$skiptoken=2");
    let delta_link = format!("{BASE}/me/messages/delta?$deltatoken=1");
    let calls = Arc::new(AtomicUsize::new(0));
    let next_link_clone = next_link.clone();
    let delta_link_clone = delta_link.clone();
    let http = FakeHttp::new(move |request| {
        assert_eq!(request.method, HttpMethod::Get);
        let call = calls.fetch_add(1, Ordering::SeqCst);
        if call == 0 {
            assert!(request.url.contains("/me/messages/delta?$select="));
            assert!(request.url.contains("internetMessageHeaders"));
            assert!(request.url.contains("&$top=50"));
            Ok(ok_json(json!({
                "value": [message_json()],
                "@odata.nextLink": next_link_clone,
            })))
        } else {
            assert_eq!(request.url, next_link_clone);
            Ok(ok_json(json!({
                "value": [],
                "@odata.deltaLink": delta_link_clone,
            })))
        }
    });
    let source = source(cache.path(), http.clone(), FakeAuth::new(TOKEN));

    let first = block_on(source.fetch(FetchOptions::default())).expect("first page");
    assert_eq!(first.emails.len(), 1);
    assert!(first.has_more);
    let email = &first.emails[0];
    assert_eq!(email.uid, "m1");
    assert_eq!(email.message_id, "<m1@example.com>");
    assert_eq!(email.thread_id.as_deref(), Some("c1"));
    assert_eq!(email.from_email, "ann@example.com");
    assert_eq!(email.from_name.as_deref(), Some("Ann"));
    assert_eq!(email.to, vec!["alice@example.com"]);
    assert_eq!(email.cc, vec!["bob@example.com"]);
    assert_eq!(email.subject, "Quarterly report");
    assert!(email.body_text.contains("Hello"));
    assert_eq!(
        email.headers.get("list-id").map(String::as_str),
        Some("<list.example>")
    );
    assert!(!email.headers.contains_key("x-other"));
    assert_eq!(
        first.received_at_by_uid.get("m1").map(|d| d.to_rfc3339()),
        Some("2026-11-12T03:04:06+00:00".to_owned())
    );
    let cursor = first.cursor.clone().expect("cursor");
    assert_eq!(cursor.value, next_link);

    let second = block_on(source.fetch(FetchOptions {
        since: Some(cursor),
        ..FetchOptions::default()
    }))
    .expect("second page");
    assert!(!second.has_more);
    assert_eq!(second.cursor.expect("delta cursor").value, delta_link);
    assert_eq!(http.count(), 2);
}

#[test]
fn foreign_delta_cursor_is_refused_before_any_request() {
    let cache = TempCache::new();
    let http = FakeHttp::new(|_| panic!("no request may be sent"));
    let source = source(cache.path(), http.clone(), FakeAuth::new(TOKEN));
    let error = block_on(source.fetch(FetchOptions {
        since: Some(SyncCursor::new("https://evil.example/steal")),
        ..FetchOptions::default()
    }))
    .expect_err("foreign cursor");
    assert_eq!(error.code(), MailErrorCode::Protocol);
    assert!(error.message().contains("不属于配置的端点"));
    assert!(http.requests().is_empty());
}

#[test]
fn delta_skips_removed_and_malformed_items() {
    let cache = TempCache::new();
    let http = FakeHttp::new(|_| {
        Ok(ok_json(json!({
            "value": [
                { "@removed": { "reason": "deleted" } },
                { "unrelated": true },
                { "id": "ok-1", "subject": "kept" }
            ],
            "@odata.deltaLink": format!("{BASE}/me/messages/delta?$deltatoken=9")
        })))
    });
    let source = source(cache.path(), http.clone(), FakeAuth::new(TOKEN));
    let result = block_on(source.fetch(FetchOptions::default())).expect("fetch");
    assert_eq!(result.emails.len(), 1);
    assert_eq!(result.emails[0].uid, "ok-1");
    assert!(!result.has_more);
}

#[test]
fn folders_map_roles_and_fill_the_required_set() {
    let cache = TempCache::new();
    let http = FakeHttp::new(|request| {
        assert_eq!(request.method, HttpMethod::Get);
        if request.url.contains("/me/mailFolders?") {
            return Ok(ok_json(json!({
                "value": [
                    { "id": "f-inbox", "displayName": "Inbox", "wellKnownName": "inbox", "unreadItemCount": 3 },
                    { "id": "f-projects", "displayName": "Projects", "unreadItemCount": 1 }
                ]
            })));
        }
        for (path, id, name, well_known) in [
            ("sentitems", "f-sent", "Sent Items", "sentitems"),
            ("drafts", "f-drafts", "Drafts", "drafts"),
            ("deleteditems", "f-trash", "Deleted Items", "deleteditems"),
        ] {
            if request.url.contains(&format!("/me/mailFolders/{path}?")) {
                return Ok(ok_json(json!({
                    "id": id,
                    "displayName": name,
                    "wellKnownName": well_known,
                    "unreadItemCount": 0
                })));
            }
        }
        if request.url.contains("/me/mailFolders/archive?") {
            return Ok(response(404, error_body("ErrorItemNotFound", "missing")));
        }
        panic!("unexpected URL: {}", request.url);
    });
    let source = source(cache.path(), http.clone(), FakeAuth::new(TOKEN));
    let folders = block_on(source.list_folders()).expect("folders");
    assert_eq!(folders.len(), 5);
    assert_eq!(folders[0].id, "f-inbox");
    assert_eq!(folders[0].role, crate::types::FolderRole::Inbox);
    assert_eq!(folders[0].unread_count, 3);
    assert_eq!(folders[1].name, "Projects");
    assert_eq!(folders[1].role, crate::types::FolderRole::Other);
    assert_eq!(
        folders
            .iter()
            .filter(|f| f.role == crate::types::FolderRole::Sent)
            .count(),
        1
    );
    assert!(
        folders
            .iter()
            .all(|folder| folder.role != crate::types::FolderRole::Archive)
    );
}

#[test]
fn get_message_reads_html_and_attachment_metadata() {
    let cache = TempCache::new();
    let http = FakeHttp::new(|request| {
        if request.url.contains("/attachments?") {
            return Ok(ok_json(json!({
                "value": [
                    { "id": "a1", "name": "report.pdf", "contentType": "application/pdf", "size": 5, "isInline": false },
                    { "id": "a2", "name": "logo.png", "contentType": "image/png", "size": 3, "isInline": true }
                ]
            })));
        }
        let mut message = message_json();
        message["hasAttachments"] = json!(true);
        message["isRead"] = json!(true);
        message["parentFolderId"] = json!("f-inbox");
        Ok(ok_json(message))
    });
    let source = source(cache.path(), http.clone(), FakeAuth::new(TOKEN));
    let body = block_on(source.get_message(MessageRef::new("m1"))).expect("message");
    assert_eq!(body.id, "m1");
    assert_eq!(body.folder_id.as_deref(), Some("f-inbox"));
    assert_eq!(body.subject, "Quarterly report");
    assert!(body.is_read);
    assert!(body.text.contains("Hello"));
    assert!(
        body.html
            .as_deref()
            .is_some_and(|html| html.contains("<p>Hello</p>"))
    );
    assert_eq!(body.attachments.len(), 2);
    assert!(!body.attachments[0].inline);
    assert!(body.attachments[1].inline);
    assert_eq!(body.attachments[0].mime_type, "application/pdf");
}

#[test]
fn attachment_bytes_are_base64_decoded() {
    let cache = TempCache::new();
    let http = FakeHttp::new(|_| {
        Ok(ok_json(json!({
            "id": "a1",
            "name": "hello.txt",
            "contentType": "text/plain",
            "size": 5,
            "isInline": false,
            "contentBytes": BASE64.encode(b"hello")
        })))
    });
    let source = source(cache.path(), http, FakeAuth::new(TOKEN));
    let attachment = block_on(source.get_attachment(MessageRef::new("m1"), "a1")).expect("bytes");
    assert_eq!(attachment.info.filename, "hello.txt");
    assert_eq!(attachment.content, b"hello");
}

#[test]
fn non_file_attachment_is_typed_unsupported() {
    let cache = TempCache::new();
    let http = FakeHttp::new(|_| {
        Ok(ok_json(json!({
            "id": "a1",
            "name": "embedded",
            "contentType": "application/octet-stream",
            "size": 0,
            "isInline": false
        })))
    });
    let source = source(cache.path(), http, FakeAuth::new(TOKEN));
    let error = block_on(source.get_attachment(MessageRef::new("m1"), "a1")).expect_err("no bytes");
    assert_eq!(error.code(), MailErrorCode::Unsupported);
}

#[test]
fn set_flags_patches_only_the_given_fields() {
    let cache = TempCache::new();
    let http = FakeHttp::new(|request| {
        assert_eq!(request.method, HttpMethod::Patch);
        assert_eq!(request.url, format!("{BASE}/me/messages/m1"));
        let body: Value =
            serde_json::from_slice(request.body.as_deref().expect("body")).expect("json");
        assert_eq!(
            body,
            json!({ "isRead": true, "flag": { "flagStatus": "notFlagged" } })
        );
        Ok(ok_json(json!({ "id": "m1" })))
    });
    let source = source(cache.path(), http.clone(), FakeAuth::new(TOKEN));
    block_on(source.set_flags(
        MessageRef::new("m1"),
        MessageFlagsPatch {
            read: Some(true),
            flagged: Some(false),
        },
    ))
    .expect("flags");
    assert_eq!(http.count(), 1);
}

#[test]
fn empty_flag_patch_sends_nothing() {
    let cache = TempCache::new();
    let http = FakeHttp::new(|_| panic!("no request for an empty patch"));
    let source = source(cache.path(), http.clone(), FakeAuth::new(TOKEN));
    block_on(source.set_flags(MessageRef::new("m1"), MessageFlagsPatch::default())).expect("noop");
    assert_eq!(http.count(), 0);
}

#[test]
fn move_returns_the_new_location() {
    let cache = TempCache::new();
    let http = FakeHttp::new(|request| {
        assert_eq!(request.method, HttpMethod::Post);
        assert_eq!(request.url, format!("{BASE}/me/messages/m1/move"));
        let body: Value =
            serde_json::from_slice(request.body.as_deref().expect("body")).expect("json");
        assert_eq!(body, json!({ "destinationId": "f-archive" }));
        Ok(ok_json(
            json!({ "id": "m2", "parentFolderId": "f-archive" }),
        ))
    });
    let source = source(cache.path(), http, FakeAuth::new(TOKEN));
    let moved = block_on(source.move_message(MessageRef::new("m1"), "f-archive"))
        .expect("move")
        .expect("resolved location");
    assert_eq!(moved.id, "m2");
    assert_eq!(moved.folder_id.as_deref(), Some("f-archive"));
}

#[test]
fn delete_is_soft_by_default_and_permanent_on_request() {
    let cache = TempCache::new();
    let http = FakeHttp::new(|request| {
        if request.method == HttpMethod::Delete {
            return Ok(HttpResponse {
                status: 204,
                body: Vec::new(),
            });
        }
        assert_eq!(request.method, HttpMethod::Post);
        assert!(request.url.ends_with("/move"));
        let body: Value =
            serde_json::from_slice(request.body.as_deref().expect("body")).expect("json");
        assert_eq!(body, json!({ "destinationId": "deleteditems" }));
        Ok(ok_json(json!({ "id": "m2" })))
    });
    let source = source(cache.path(), http.clone(), FakeAuth::new(TOKEN));
    block_on(source.delete(MessageRef::new("m1"), DeleteOptions::default())).expect("soft delete");
    block_on(source.delete(MessageRef::new("m1"), DeleteOptions { permanent: true }))
        .expect("permanent");
    let requests = http.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].method, HttpMethod::Post);
    assert_eq!(requests[1].method, HttpMethod::Delete);
}

#[test]
fn search_builds_kql_and_filter_and_maps_hits() {
    let cache = TempCache::new();
    let http = FakeHttp::new(|request| {
        assert!(request.url.contains("/me/mailFolders/f-inbox/messages?"));
        assert!(request.url.contains("$search="));
        assert!(request.url.contains("subject%3A%22%E5%90%88%E5%90%8C%22"));
        assert!(request.url.contains("$filter="));
        assert!(request.url.contains("isRead%20eq%20false"));
        assert!(request.url.contains("receivedDateTime%20ge%20"));
        Ok(ok_json(json!({
            "value": [{ "id": "m9", "parentFolderId": "f-inbox" }]
        })))
    });
    let source = source(cache.path(), http, FakeAuth::new(TOKEN));
    let hits = block_on(source.search(MailSearchQuery {
        folder_id: Some("f-inbox".to_owned()),
        subject: Some("合同".to_owned()),
        unread_only: true,
        since: Some(chrono::DateTime::parse_from_rfc3339("2026-11-01T00:00:00Z").expect("date")),
        ..MailSearchQuery::default()
    }))
    .expect("search");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].id, "m9");
    assert_eq!(hits[0].folder_id.as_deref(), Some("f-inbox"));
}

#[test]
fn search_rejection_is_typed_unsupported() {
    let cache = TempCache::new();
    let http = FakeHttp::new(|_| Ok(response(400, error_body("BadRequest", "no search"))));
    let source = source(cache.path(), http, FakeAuth::new(TOKEN));
    let error = block_on(source.search(MailSearchQuery::default())).expect_err("unsupported");
    assert_eq!(error.code(), MailErrorCode::Unsupported);
}

#[test]
fn send_mail_posts_base64_mime() {
    let cache = TempCache::new();
    let http = FakeHttp::new(|request| {
        assert_eq!(request.method, HttpMethod::Post);
        assert_eq!(request.url, format!("{BASE}/me/sendMail"));
        assert_eq!(
            request
                .headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
                .map(|(_, value)| value.as_str()),
            Some("text/plain")
        );
        assert!(request.headers.iter().any(|(name, value)| {
            name.eq_ignore_ascii_case("content-transfer-encoding") && value == "base64"
        }));
        let body = request.body.as_deref().expect("body");
        assert_eq!(BASE64.decode(body).expect("base64"), b"From: a\r\n\r\nhi");
        Ok(HttpResponse {
            status: 202,
            body: Vec::new(),
        })
    });
    let source = source(cache.path(), http.clone(), FakeAuth::new(TOKEN));
    let result = block_on(source.send_via_graph(SendRequest {
        mime: b"From: a\r\n\r\nhi".to_vec(),
        to: vec!["b@example.com".to_owned()],
        cc: Vec::new(),
        bcc: Vec::new(),
        from: "a@example.com".to_owned(),
        sent_folder_id: None,
    }))
    .expect("send result");
    assert!(result.is_ok());
    assert_eq!(result.transport(), SendTransport::Graph);
    assert_eq!(result.saved_to_sent(), SentCopyState::Server);
    assert_eq!(http.count(), 1);
}

#[test]
fn send_mail_failure_is_a_value_with_the_mail_send_hint() {
    let cache = TempCache::new();
    let http = FakeHttp::new(|_| {
        Ok(response(
            401,
            error_body("InvalidAuthenticationToken", "token expired"),
        ))
    });
    let source = source(cache.path(), http, FakeAuth::new(TOKEN));
    let result = block_on(source.send_via_graph(SendRequest {
        mime: b"From: a\r\n\r\n".to_vec(),
        to: vec!["b@example.com".to_owned()],
        cc: Vec::new(),
        bcc: Vec::new(),
        from: "a@example.com".to_owned(),
        sent_folder_id: None,
    }))
    .expect("send returns a value");
    assert!(!result.is_ok());
    assert_eq!(result.saved_to_sent(), SentCopyState::None);
    let error = result.error().expect("typed error");
    assert_eq!(error.code(), MailErrorCode::Auth);
    assert!(error.message().contains("Mail.Send"));
}

#[test]
fn login_uses_the_callback_and_then_verifies() {
    let cache = TempCache::new();
    let http = FakeHttp::new(|_| Ok(ok_json(json!({ "value": [] }))));
    let auth = FakeAuth::new(TOKEN);
    let source = source(cache.path(), http, auth.clone());
    let seen = Arc::new(Mutex::new(None));
    let slot = Arc::clone(&seen);
    let callback: DeviceCodeCallback = Arc::new(move |notice| {
        *slot.lock().expect("notice slot") = Some(notice);
    });
    let outcome = block_on(source.login(Some(callback))).expect("login");
    assert!(outcome.detail.contains("alice@example.com"));
    assert_eq!(
        seen.lock()
            .expect("seen")
            .as_ref()
            .map(|notice| notice.user_code.as_str()),
        Some("ABCD-EFGH")
    );
    assert_eq!(
        source
            .last_device_code_notice()
            .map(|notice| notice.user_code),
        Some("ABCD-EFGH".to_owned())
    );
    assert_eq!(auth.login_calls.load(Ordering::SeqCst), 1);
}

#[test]
fn login_error_is_propagated() {
    let cache = TempCache::new();
    let http = FakeHttp::new(|_| Ok(ok_json(json!({ "value": [] }))));
    let auth = FakeAuth::new(TOKEN);
    *auth.login_error.lock().expect("error slot") = Some(MailError::auth("declined"));
    let source = source(cache.path(), http, auth);
    let error = block_on(source.login(None)).expect_err("login failure");
    assert_eq!(error.code(), MailErrorCode::Auth);
}

#[test]
fn closed_source_rejects_operations() {
    let cache = TempCache::new();
    let http = FakeHttp::new(|_| panic!("no request after close"));
    let source = source(cache.path(), http.clone(), FakeAuth::new(TOKEN));
    block_on(source.close()).expect("close");
    let error = block_on(source.fetch(FetchOptions::default())).expect_err("closed");
    assert_eq!(error.code(), MailErrorCode::Protocol);
    let error = block_on(source.get_message(MessageRef::new("m1"))).expect_err("closed");
    assert_eq!(error.code(), MailErrorCode::Protocol);
    let result = block_on(source.send_via_graph(SendRequest {
        mime: Vec::new(),
        to: Vec::new(),
        cc: Vec::new(),
        bcc: Vec::new(),
        from: String::new(),
        sent_folder_id: None,
    }))
    .expect("send result");
    assert!(!result.is_ok());
    assert_eq!(http.count(), 0);
}

/* ---------------------------------- auth ---------------------------------- */

struct FixedClock(i64);

impl GraphClock for FixedClock {
    fn now_ms(&self) -> i64 {
        self.0
    }
}

struct SharedClock(Arc<AtomicI64>);

impl GraphClock for SharedClock {
    fn now_ms(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }
}

struct RecordingSleeper {
    durations: Mutex<Vec<Duration>>,
}

impl RecordingSleeper {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            durations: Mutex::new(Vec::new()),
        })
    }

    fn durations(&self) -> Vec<Duration> {
        self.durations.lock().expect("sleeper lock").clone()
    }
}

impl GraphSleeper for RecordingSleeper {
    fn sleep<'a>(&'a self, duration: Duration) -> BoxFuture<'a, ()> {
        self.durations.lock().expect("sleeper lock").push(duration);
        Box::pin(async {})
    }
}

fn graph_config(cache: &Path) -> GraphConfig {
    GraphConfig::from_account(&account(cache)).expect("valid graph config")
}

fn device_code_body() -> Value {
    json!({
        "user_code": "ABCD-EFGH",
        "device_code": "device-1",
        "verification_uri": "https://microsoft.com/devicelogin",
        "expires_in": 900,
        "interval": 5,
        "message": "open the page"
    })
}

fn token_body(access: &str, refresh: &str) -> Value {
    json!({
        "access_token": access,
        "refresh_token": refresh,
        "expires_in": 3600,
        "scope": "https://graph.microsoft.com/Mail.Read https://graph.microsoft.com/Mail.ReadWrite https://graph.microsoft.com/Mail.Send offline_access"
    })
}

#[test]
fn device_code_login_handles_pending_slow_down_and_caches_the_refresh_token() {
    let cache = TempCache::new();
    let polls = Arc::new(AtomicUsize::new(0));
    let device_requests = Arc::new(Mutex::new(Vec::new()));
    let token_requests = Arc::new(Mutex::new(Vec::new()));
    let polls_handler = Arc::clone(&polls);
    let device_log = Arc::clone(&device_requests);
    let token_log = Arc::clone(&token_requests);
    let http = FakeHttp::new(move |request| {
        if request.url.ends_with("/devicecode") {
            device_log
                .lock()
                .expect("device log")
                .push(form_fields(request.body.as_deref().expect("body")));
            return Ok(ok_json(device_code_body()));
        }
        assert!(request.url.ends_with("/token"));
        let fields = form_fields(request.body.as_deref().expect("body"));
        token_log.lock().expect("token log").push(fields.clone());
        let grant = field(request.body.as_deref().expect("body"), "grant_type").expect("grant");
        assert_eq!(grant, "urn:ietf:params:oauth:grant-type:device_code");
        assert!(field(request.body.as_deref().expect("body"), "scope").is_none());
        let poll = polls_handler.fetch_add(1, Ordering::SeqCst);
        match poll {
            0 => Ok(response(400, json!({ "error": "authorization_pending" }))),
            1 => Ok(response(400, json!({ "error": "slow_down" }))),
            _ => Ok(ok_json(token_body("at-1", "rt-1"))),
        }
    });
    let sleeper = RecordingSleeper::new();
    let auth = DeviceCodeAuth::new(
        graph_config(cache.path()),
        http.clone(),
        AuthOptions {
            auth_base_url: "https://login.example.test".to_owned(),
            clock: Arc::new(FixedClock(1_000_000)),
            sleeper: sleeper.clone(),
            on_device_code: None,
        },
    );
    let seen = Arc::new(Mutex::new(None));
    let slot = Arc::clone(&seen);
    let callback: DeviceCodeCallback = Arc::new(move |notice| {
        *slot.lock().expect("notice") = Some(notice);
    });
    block_on(auth.login(Some(callback))).expect("login");
    assert_eq!(
        seen.lock()
            .expect("seen")
            .as_ref()
            .map(|notice| notice.user_code.as_str()),
        Some("ABCD-EFGH")
    );
    assert_eq!(
        sleeper.durations(),
        vec![
            Duration::from_secs(5),
            Duration::from_secs(5),
            Duration::from_secs(10)
        ]
    );
    let device = device_requests.lock().expect("device requests");
    assert_eq!(device.len(), 1);
    let scope = device[0]
        .iter()
        .find(|(name, _)| name == "scope")
        .map(|(_, value)| value.clone())
        .expect("scope");
    assert!(scope.contains("Mail.ReadWrite"));
    assert!(scope.contains("Mail.Send"));
    assert!(scope.contains("offline_access"));
    assert_eq!(token_requests.lock().expect("tokens").len(), 3);

    let raw = std::fs::read(cache.path()).expect("cache file");
    let cached: Value = serde_json::from_slice(&raw).expect("cache json");
    assert_eq!(cached["refresh_token"], "rt-1");
    assert_eq!(cached["version"], 1);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(cache.path())
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "token cache must be owner-only");
    }

    let before = http.count();
    let token = block_on(auth.get_access_token(&[])).expect("cached token");
    assert_eq!(token, "at-1");
    assert_eq!(
        http.count(),
        before,
        "a valid cached token must not hit the network"
    );
}

#[test]
fn expired_cache_refreshes_with_rotation_and_the_requested_scope() {
    let cache = TempCache::new();
    let now = Arc::new(AtomicI64::new(1_000_000));
    let refresh_forms = Arc::new(Mutex::new(Vec::new()));
    let refresh_log = Arc::clone(&refresh_forms);
    let http = FakeHttp::new(move |request| {
        if request.url.ends_with("/devicecode") {
            return Ok(ok_json(device_code_body()));
        }
        assert!(request.url.ends_with("/token"));
        let body = request.body.as_deref().expect("body");
        let grant = field(body, "grant_type");
        if grant.as_deref() == Some("urn:ietf:params:oauth:grant-type:device_code") {
            return Ok(ok_json(token_body("at-1", "rt-1")));
        }
        assert_eq!(grant.as_deref(), Some("refresh_token"));
        refresh_log
            .lock()
            .expect("refresh log")
            .push(form_fields(body));
        Ok(ok_json(token_body("at-2", "rt-2")))
    });
    let auth = DeviceCodeAuth::new(
        graph_config(cache.path()),
        http,
        AuthOptions {
            auth_base_url: "https://login.example.test".to_owned(),
            clock: Arc::new(SharedClock(Arc::clone(&now))),
            sleeper: RecordingSleeper::new(),
            on_device_code: None,
        },
    );
    // Seed an expired cache by logging in first, then moving the clock forward.
    block_on(auth.login(None)).expect("login");
    now.fetch_add(4_000_000, Ordering::SeqCst);
    let token = block_on(auth.get_access_token(&[MAIL_SEND_SCOPE])).expect("refreshed");
    assert_eq!(token, "at-2");
    let forms = refresh_forms.lock().expect("refresh forms");
    let scope = forms[0]
        .iter()
        .find(|(name, _)| name == "scope")
        .map(|(_, value)| value.clone())
        .expect("scope");
    assert!(scope.contains("Mail.Send"));
    assert!(scope.contains("offline_access"));
}

#[test]
fn invalid_grant_forces_a_new_device_login_and_clears_the_cache() {
    let cache = TempCache::new();
    let now = Arc::new(AtomicI64::new(1_000_000));
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_handler = Arc::clone(&calls);
    let http = FakeHttp::new(move |request| {
        if request.url.ends_with("/devicecode") {
            return Ok(ok_json(device_code_body()));
        }
        let call = calls_handler.fetch_add(1, Ordering::SeqCst);
        if call == 0 {
            return Ok(ok_json(token_body("at-1", "rt-1")));
        }
        Ok(response(400, json!({ "error": "invalid_grant" })))
    });
    let auth = DeviceCodeAuth::new(
        graph_config(cache.path()),
        http,
        AuthOptions {
            auth_base_url: "https://login.example.test".to_owned(),
            clock: Arc::new(SharedClock(Arc::clone(&now))),
            sleeper: RecordingSleeper::new(),
            on_device_code: None,
        },
    );
    block_on(auth.login(None)).expect("login");
    now.fetch_add(4_000_000, Ordering::SeqCst);
    let error = block_on(auth.get_access_token(&[])).expect_err("expired refresh");
    assert_eq!(error.code(), MailErrorCode::Auth);
    assert!(!cache.path().exists(), "invalid_grant must clear the cache");
    let error = block_on(auth.get_access_token(&[])).expect_err("needs login");
    assert_eq!(error.code(), MailErrorCode::Auth);
}

#[test]
fn declined_device_code_is_a_typed_auth_failure() {
    let cache = TempCache::new();
    let http = FakeHttp::new(|request| {
        if request.url.ends_with("/devicecode") {
            return Ok(ok_json(device_code_body()));
        }
        Ok(response(
            400,
            json!({ "error": "authorization_declined", "error_description": "user said no" }),
        ))
    });
    let auth = DeviceCodeAuth::new(
        graph_config(cache.path()),
        http,
        AuthOptions {
            auth_base_url: "https://login.example.test".to_owned(),
            clock: Arc::new(FixedClock(1_000_000)),
            sleeper: RecordingSleeper::new(),
            on_device_code: None,
        },
    );
    let error = block_on(auth.login(None)).expect_err("declined");
    assert_eq!(error.code(), MailErrorCode::Auth);
    assert!(error.message().contains("拒绝"));
    assert!(!cache.path().exists());
}

#[test]
fn missing_device_code_fields_are_a_protocol_error() {
    let cache = TempCache::new();
    let http = FakeHttp::new(|_| Ok(ok_json(json!({ "user_code": "" }))));
    let auth = DeviceCodeAuth::new(
        graph_config(cache.path()),
        http,
        AuthOptions {
            auth_base_url: "https://login.example.test".to_owned(),
            clock: Arc::new(FixedClock(1_000_000)),
            sleeper: RecordingSleeper::new(),
            on_device_code: None,
        },
    );
    let error = block_on(auth.login(None)).expect_err("bad device code");
    assert_eq!(error.code(), MailErrorCode::Protocol);
}

/// Run a future to completion without pulling in a test runtime dependency.
fn block_on<F: std::future::Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
        .block_on(future)
}
