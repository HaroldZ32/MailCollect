//! Real-process HTTP contract, frozen in docs/rust/API_CONTRACT.md.

#[path = "http/folders_m2.rs"]
mod folders_m2;

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const TIMEOUT: Duration = Duration::from_secs(5);
const TOKEN: &str = "fixture-contract-api-token";
const SECRET: &str = "fixture-contract-mail-password";
const LLM_KEY: &str = "fixture-contract-llm-key";

struct Server {
    child: Child,
    dir: PathBuf,
}

impl Server {
    fn start() -> (Self, SocketAddr) {
        let dir = std::env::temp_dir().join(format!("mc-contract-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).expect("isolated data directory");
        let address_file = dir.join("address");
        let child = Command::new(env!("CARGO_BIN_EXE_mc-server"))
            .env("MC_DATA_DIR", dir.join("data"))
            .env("MC_BIND", "127.0.0.1:0")
            .env("MC_ADDR_FILE", &address_file)
            .env("MAILCOLLECT_TOKEN", TOKEN)
            .env("NO_PROXY", "127.0.0.1,localhost")
            .env("no_proxy", "127.0.0.1,localhost")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        let mut server = match child {
            Ok(child) => Self { child, dir },
            Err(error) => {
                std::fs::remove_dir(&dir).expect("remove unused scratch directory");
                panic!("start mc-server: {error}");
            }
        };
        let deadline = Instant::now() + TIMEOUT;
        loop {
            assert_eq!(
                server.child.try_wait().expect("server process status"),
                None
            );
            if let Ok(address) = std::fs::read_to_string(&address_file)
                && let Ok(address) = address.parse::<SocketAddr>()
            {
                assert!(address.ip().is_loopback());
                return (server, address);
            }
            assert!(
                Instant::now() < deadline,
                "no listening address from mc-server"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if self.child.try_wait().is_ok_and(|status| status.is_none()) {
            if let Err(error) = self.child.kill() {
                eprintln!("stop test server: {error}");
            }
            if let Err(error) = self.child.wait() {
                eprintln!("reap test server: {error}");
            }
        }
        if let Err(error) = std::fs::remove_dir_all(&self.dir) {
            eprintln!("remove test server scratch directory: {error}");
        }
    }
}

struct Response {
    status: u16,
    headers: BTreeMap<String, String>,
    stream: BufReader<TcpStream>,
}

fn request(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> Response {
    let mut stream = TcpStream::connect_timeout(&addr, TIMEOUT).expect("loopback connect");
    stream
        .set_read_timeout(Some(TIMEOUT))
        .expect("TCP read timeout");
    stream
        .set_write_timeout(Some(TIMEOUT))
        .expect("TCP write timeout");
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n",
        body.len()
    )
    .expect("write HTTP request");
    for (name, value) in headers {
        write!(stream, "{name}: {value}\r\n").expect("write HTTP header");
    }
    write!(stream, "\r\n{body}").expect("write HTTP body");
    let mut stream = BufReader::new(stream);
    let status = line(&mut stream)
        .split_whitespace()
        .nth(1)
        .expect("HTTP status")
        .parse()
        .expect("numeric HTTP status");
    let mut headers = BTreeMap::new();
    loop {
        let line = line(&mut stream);
        if line == "\r\n" {
            break;
        }
        let (name, value) = line.split_once(':').expect("HTTP header");
        headers.insert(name.to_ascii_lowercase(), value.trim().to_owned());
    }
    Response {
        status,
        headers,
        stream,
    }
}

fn line(reader: &mut impl BufRead) -> String {
    let mut result = String::new();
    assert!(reader.read_line(&mut result).expect("read HTTP line") > 0);
    result
}

fn auth() -> [(&'static str, &'static str); 1] {
    [("Authorization", "Bearer fixture-contract-api-token")]
}

impl Response {
    fn json(mut self, status: u16, context: &str) -> Value {
        assert_eq!(self.status, status, "{context}");
        assert_eq!(
            self.headers.get("content-type").map(String::as_str),
            Some("application/json"),
            "{context}"
        );
        let length = self.headers["content-length"]
            .parse::<usize>()
            .expect("JSON length");
        let mut body = vec![0; length];
        self.stream
            .read_exact(&mut body)
            .expect("read JSON response");
        let body = std::str::from_utf8(&body).expect("UTF-8 JSON");
        no_credentials(body);
        serde_json::from_str(body).expect("JSON response")
    }

    fn error(self, status: u16, code: &str, context: &str) {
        let body = self.json(status, context);
        let message = body["error"]["message"].as_str().expect("error message");
        assert!(!message.is_empty(), "{context}");
        assert_eq!(
            body,
            json!({"error":{"code":code,"message":message}}),
            "{context}"
        );
    }
}

fn no_credentials(payload: &str) {
    for secret in [TOKEN, SECRET, LLM_KEY] {
        assert!(
            !payload.contains(secret),
            "response leaked a fixture credential"
        );
    }
}

fn call(addr: SocketAddr, method: &str, path: &str, status: u16, body: Value) -> Value {
    let body = if body.is_null() {
        String::new()
    } else {
        body.to_string()
    };
    request(addr, method, path, &auth(), &body).json(status, path)
}

const M1_ROUTES: &[(&str, &str)] = &[
    ("GET", "/api/profile"),
    ("PUT", "/api/profile"),
    ("GET", "/api/onboarding"),
    ("PUT", "/api/onboarding"),
    ("GET", "/api/settings"),
    ("PUT", "/api/settings"),
    ("GET", "/api/accounts"),
    ("POST", "/api/accounts"),
    ("PATCH", "/api/accounts/missing"),
    ("DELETE", "/api/accounts/missing"),
    ("POST", "/api/accounts/discover"),
    ("POST", "/api/accounts/missing/autodiscover"),
    ("POST", "/api/accounts/missing/verify"),
    ("POST", "/api/accounts/missing/login"),
    ("POST", "/api/llm/test"),
    ("GET", "/api/llm/configs"),
    ("POST", "/api/llm/configs"),
    ("POST", "/api/llm/configs/missing/default"),
    ("DELETE", "/api/llm/configs/missing"),
    ("GET", "/api/folders"),
    ("GET", "/api/messages"),
    ("GET", "/api/messages/missing"),
    ("GET", "/api/messages/missing/attachments"),
    ("GET", "/api/messages/missing/attachments/missing"),
    ("PATCH", "/api/messages/missing"),
    ("POST", "/api/messages/missing/move"),
    ("DELETE", "/api/messages/missing"),
    ("GET", "/api/tasks"),
    ("PATCH", "/api/tasks/missing"),
    ("POST", "/api/tasks/bulk"),
    ("POST", "/api/sync"),
    ("POST", "/api/extract"),
    ("GET", "/api/sync/changes"),
    ("GET", "/api/categories"),
    ("POST", "/api/categories"),
    ("PATCH", "/api/categories/missing"),
    ("DELETE", "/api/categories/missing"),
    ("GET", "/api/rules"),
    ("POST", "/api/rules"),
    ("PATCH", "/api/rules/missing"),
    ("DELETE", "/api/rules/missing"),
    ("POST", "/api/rules/reorder"),
    ("POST", "/api/rules/recompute"),
    ("GET", "/api/rules/recompute/missing"),
    ("GET", "/api/drafts"),
    ("GET", "/api/drafts/missing"),
    ("PUT", "/api/drafts"),
    ("DELETE", "/api/drafts/missing"),
    ("GET", "/api/outbox"),
    ("POST", "/api/outbox"),
    ("POST", "/api/outbox/missing/retry"),
    ("DELETE", "/api/outbox/missing"),
    ("POST", "/api/send"),
    ("GET", "/api/events"),
];

#[test]
fn all_frozen_protected_methods_require_a_bearer() {
    let (_server, addr) = Server::start();
    let mut unexpected = Vec::new();
    for &(method, path) in M1_ROUTES {
        let response = request(addr, method, path, &[], "");
        let context = format!("{method} {path}");
        if response.status == 401 {
            response.error(401, "unauthorized", &context);
        } else {
            unexpected.push(format!("{context}: {}", response.status));
        }
    }
    assert!(
        unexpected.is_empty(),
        "expected 401 from every protected method:\n{}",
        unexpected.join("\n")
    );
}

#[test]
fn health_and_route_errors() {
    let (_server, addr) = Server::start();
    let health = request(addr, "GET", "/api/health", &[], "").json(200, "health");
    assert_eq!(health["ok"], true);
    assert_eq!(health["status"], "ok");
    assert_eq!(health["dbPath"], "sqlite");
    assert_eq!(health["accountCount"], 0);
    assert_eq!(health["hasProfile"], false);
    assert_eq!(health["version"], env!("CARGO_PKG_VERSION"));
    for header in ["Bearer wrong", TOKEN, "bearer fixture-contract-api-token"] {
        request(
            addr,
            "GET",
            "/api/profile",
            &[("Authorization", header)],
            "",
        )
        .error(401, "unauthorized", "wrong Authorization header");
    }
    for path in [
        format!("/api/profile?token={TOKEN}"),
        "/api/events?token=wrong".to_owned(),
    ] {
        request(addr, "GET", &path, &[], "").error(
            401,
            "unauthorized",
            "query credential rejected",
        );
    }
    request(
        addr,
        "GET",
        &format!("/api/events?token={TOKEN}"),
        &[("Authorization", "Bearer wrong")],
        "",
    )
    .error(
        401,
        "unauthorized",
        "wrong Bearer takes precedence over query credential",
    );
    for (method, path) in [
        ("GET", "/api/unknown-path"),
        ("POST", "/api/profile"),
        ("GET", "/api/emails"),
        ("GET", "/api/emails/missing"),
    ] {
        request(addr, method, path, &auth(), "").error(404, "not_found", path);
    }
    request(addr, "PUT", "/api/profile", &auth(), "{").error(
        400,
        "invalid_input",
        "malformed JSON",
    );
}

#[test]
fn profile_onboarding_and_settings() {
    let (_server, addr) = Server::start();
    assert_eq!(
        call(addr, "GET", "/api/profile", 200, Value::Null),
        json!({"profile":null})
    );
    let profile = call(
        addr,
        "PUT",
        "/api/profile",
        200,
        json!({"displayName":"测试人","aliases":[],"emails":["fixture@example.invalid"],"timezone":"Asia/Shanghai"}),
    );
    assert_eq!(profile["profile"]["displayName"], "测试人");
    assert_eq!(call(addr, "GET", "/api/profile", 200, Value::Null), profile);
    assert_eq!(
        call(addr, "GET", "/api/onboarding", 200, Value::Null),
        json!({"completed":false,"skipped":false})
    );
    call(addr, "PUT", "/api/onboarding", 200, json!({"skipped":true}));
    assert_eq!(
        call(
            addr,
            "PUT",
            "/api/onboarding",
            200,
            json!({"completed":true})
        ),
        json!({"completed":true,"skipped":true})
    );
    let mut defaults = json!({"schemaVersion":1,"themeId":"default","notificationsEnabled":true,"notificationSound":true,"remoteContentDefault":"block","htmlComposeDefault":false});
    assert_eq!(
        call(addr, "GET", "/api/settings", 200, Value::Null)["settings"],
        defaults
    );
    defaults["notificationSound"] = json!(false);
    assert_eq!(
        call(
            addr,
            "PUT",
            "/api/settings",
            200,
            json!({"notificationSound":false})
        )["settings"],
        defaults
    );
    request(addr, "PUT", "/api/settings", &auth(), r#"{"unknown":true}"#).error(
        400,
        "invalid_input",
        "unknown setting",
    );
}

fn account(addr: SocketAddr, port: u16) -> String {
    let response = call(
        addr,
        "POST",
        "/api/accounts",
        201,
        json!({
            "provider":"imap", "email":"local-fixture", "label":"contract",
            "config":{"host":"127.0.0.1", "port":port.to_string(), "tls":"false", "timeoutMs":"200", "retries":"0"},
            "secret": SECRET
        }),
    );
    let account = &response["account"];
    assert_eq!(account["hasSecret"], true);
    assert!(account.get("config").is_none());
    assert!(account.get("secret").is_none());
    account["id"].as_str().expect("account id").to_owned()
}

#[test]
fn accounts_and_llm_use_documented_business_shapes() {
    let (_server, addr) = Server::start();
    // Reserve a loopback port that accepts no upstream protocol traffic.
    let upstream = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind offline fixture");
    let id = account(addr, upstream.local_addr().expect("fixture address").port());
    let path = format!("/api/accounts/{id}");
    assert_eq!(
        call(addr, "GET", "/api/accounts", 200, Value::Null)["items"][0]["id"],
        id
    );
    assert_eq!(
        call(addr, "PATCH", &path, 200, json!({"label":"updated"}))["account"]["label"],
        "updated"
    );
    let discover = call(
        addr,
        "POST",
        "/api/accounts/discover",
        200,
        json!({"email":"fixture@localhost","secret":SECRET,"providerHint":"imap"}),
    );
    assert_eq!(discover["ok"], false);
    assert_eq!(discover["kind"], "unknown");
    assert!(discover["detail"].is_string());
    let autodiscover = call(
        addr,
        "POST",
        &format!("{path}/autodiscover"),
        200,
        Value::Null,
    );
    assert_eq!(autodiscover["ok"], false);
    assert!(autodiscover["detail"].is_string());
    for path in [
        format!("{path}/verify"),
        "/api/accounts/missing/verify".to_owned(),
    ] {
        let verify = call(addr, "POST", &path, 400, Value::Null);
        assert_eq!(verify["ok"], false);
        assert!(verify["detail"].is_string());
        assert!(verify.get("error").is_none());
    }
    assert_eq!(
        call(addr, "DELETE", &path, 200, Value::Null),
        json!({"ok":true})
    );
    request(addr, "DELETE", &path, &auth(), "").error(404, "not_found", "deleted account");

    let llm_fixture = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind LLM fixture");
    let llm_url = format!(
        "http://{}/v1",
        llm_fixture.local_addr().expect("fixture address")
    );
    let llm = json!({"protocol":"openai-compatible","baseUrl":llm_url,"model":"fixture","apiKey":LLM_KEY});
    llm_fixture
        .set_nonblocking(true)
        .expect("nonblocking fixture");
    let reject = thread::spawn(move || {
        let deadline = Instant::now() + TIMEOUT;
        let mut stream = loop {
            match llm_fixture.accept() {
                Ok((stream, _)) => break stream,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < deadline, "LLM probe never reached fixture");
                    thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("accept LLM probe: {error}"),
            }
        };
        stream
            .set_read_timeout(Some(TIMEOUT))
            .expect("fixture read timeout");
        let mut request = BufReader::new(&mut stream);
        while line(&mut request) != "\r\n" {}
        write!(
            stream,
            "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
        .expect("reject LLM probe");
    });
    let mut config_input = llm.clone();
    config_input["label"] = json!("fixture");
    let config = call(addr, "POST", "/api/llm/configs", 201, config_input);
    let config_id = config["config"]["id"].as_str().expect("config id");
    assert_eq!(config["config"]["hasKey"], true);
    assert_eq!(
        call(addr, "GET", "/api/llm/configs", 200, Value::Null)["items"][0]["id"],
        config_id
    );
    let test = call(addr, "POST", "/api/llm/test", 200, llm);
    assert_eq!(test["ok"], false);
    assert!(test["detail"].is_string());
    assert!(test["latencyMs"].is_u64());
    reject.join().expect("join LLM fixture");
    let config_path = format!("/api/llm/configs/{config_id}");
    assert_eq!(
        call(
            addr,
            "POST",
            &format!("{config_path}/default"),
            200,
            Value::Null
        ),
        json!({"ok":true})
    );
    assert_eq!(
        call(addr, "DELETE", &config_path, 200, Value::Null),
        json!({"ok":true})
    );
    request(addr, "DELETE", &config_path, &auth(), "").error(404, "not_found", "deleted config");
    request(addr, "POST", &format!("{config_path}/default"), &auth(), "").error(
        404,
        "not_found",
        "default deleted config",
    );
}

fn assert_error(addr: SocketAddr, method: &str, path: &str, status: u16, code: &str, body: &str) {
    request(addr, method, path, &auth(), body).error(status, code, &format!("{method} {path}"));
}

fn fixture_id(value: &Value) -> &str {
    let id = value.as_str().expect("opaque id string");
    assert!(!id.is_empty());
    id
}

struct Events {
    response: Response,
    pending: Vec<u8>,
    last_id: Option<(String, u64)>,
}

impl Events {
    fn open(addr: SocketAddr, cursor: Option<&str>) -> Self {
        let mut headers = Vec::new();
        if let Some(cursor) = cursor {
            headers.push(("Last-Event-ID", cursor));
        }
        let response = request(
            addr,
            "GET",
            &format!("/api/events?token={TOKEN}"),
            &headers,
            "",
        );
        assert_eq!(
            response.status, 200,
            "GET /api/events (query authorization)"
        );
        assert_eq!(response.headers["content-type"], "text/event-stream");
        assert_eq!(response.headers["cache-control"], "no-cache");
        assert_eq!(response.headers["x-accel-buffering"], "no");
        assert_eq!(response.headers["transfer-encoding"], "chunked");
        let mut stream = Self {
            response,
            pending: Vec::new(),
            last_id: None,
        };
        assert_eq!(
            stream.frame_until(Instant::now() + TIMEOUT, "retry"),
            "retry: 3000"
        );
        let (id, data) = stream.event("ready");
        assert_eq!(id, None);
        assert_eq!(data, json!({}));
        stream
    }

    fn frame_until(&mut self, deadline: Instant, expected: &str) -> String {
        loop {
            assert!(
                Instant::now() < deadline,
                "no SSE {expected} before deadline"
            );
            if let Some(end) = self.pending.windows(2).position(|pair| pair == b"\n\n") {
                let mut frame: Vec<u8> = self.pending.drain(..end + 2).collect();
                frame.truncate(end);
                let frame = String::from_utf8(frame).expect("UTF-8 SSE");
                no_credentials(&frame);
                return frame;
            }
            self.set_read_deadline(deadline, expected);
            let size = line(&mut self.response.stream);
            let size = usize::from_str_radix(size.trim(), 16).expect("SSE chunk size");
            assert!(size > 0, "SSE closed before expected frame");
            let start = self.pending.len();
            self.pending.resize(start + size, 0);
            self.set_read_deadline(deadline, expected);
            self.response
                .stream
                .read_exact(&mut self.pending[start..])
                .expect("read SSE chunk");
            self.set_read_deadline(deadline, expected);
            assert_eq!(line(&mut self.response.stream), "\r\n");
        }
    }

    fn set_read_deadline(&self, deadline: Instant, expected: &str) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero(), "no SSE {expected} before deadline");
        self.response
            .stream
            .get_ref()
            .set_read_timeout(Some(remaining))
            .expect("bound SSE read by remaining time");
    }

    fn parse_event<'a>(&mut self, frame: &'a str) -> (&'a str, Option<String>, Value) {
        let allowed = [
            "ready",
            "sync",
            "task",
            "email",
            "extract",
            "error",
            "device-code",
            "device-login",
            "classification",
            "recompute",
            "send",
            "resync",
        ];
        let mut name = None;
        let mut data = None;
        let mut id = None;
        for field in frame.lines() {
            let (key, value) = field.split_once(':').expect("SSE field");
            let value = value.trim_start();
            match key {
                "event" => assert!(name.replace(value).is_none()),
                "data" => assert!(data.replace(value).is_none(), "data is single-line JSON"),
                "id" => assert!(id.replace(value).is_none()),
                _ => panic!("unexpected SSE field"),
            }
        }
        let name = name.expect("event name");
        assert!(allowed.contains(&name), "unknown SSE event {name}");
        if matches!(name, "ready" | "resync") {
            assert_eq!(id, None, "control events have no id");
        } else {
            let (epoch, seq) = id
                .expect("business event id")
                .split_once(':')
                .expect("epoch:seq");
            assert!(!epoch.is_empty());
            let seq: u64 = seq.parse().expect("numeric event sequence");
            assert!(seq > 0);
            if let Some((old_epoch, old_seq)) = &self.last_id {
                assert_eq!(epoch, old_epoch);
                assert!(seq > *old_seq, "sequence must strictly increase");
            }
            self.last_id = Some((epoch.to_owned(), seq));
        }
        let data = serde_json::from_str(data.expect("event data")).expect("event JSON");
        (name, id.map(str::to_owned), data)
    }

    fn event(&mut self, expected: &str) -> (Option<String>, Value) {
        self.event_until(expected, Instant::now() + TIMEOUT)
    }

    fn event_until(&mut self, expected: &str, deadline: Instant) -> (Option<String>, Value) {
        loop {
            let frame = self.frame_until(deadline, expected);
            if frame.starts_with(':') {
                continue;
            }
            let (name, id, data) = self.parse_event(&frame);
            if name == expected {
                return (id, data);
            }
        }
    }

    fn heartbeat(&mut self) {
        // The contract bounds idle time. Late business frames start a new idle period.
        let idle_budget = Duration::from_secs(16);
        let overall = Instant::now() + idle_budget + TIMEOUT;
        let mut idle = Instant::now() + idle_budget;
        loop {
            let frame = self.frame_until(idle.min(overall), "heartbeat : hb");
            if frame == ": hb" {
                return;
            }
            if !frame.starts_with(':') && self.parse_event(&frame).1.is_some() {
                idle = Instant::now() + idle_budget;
            }
        }
    }
}

#[test]
fn sse_replay_control_frames_and_heartbeat() {
    let (_server, addr) = Server::start();
    let offline = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("offline fixture");
    let account_id = account(addr, offline.local_addr().expect("fixture address").port());
    let path = format!("/api/accounts/{account_id}/login");
    let login = || {
        assert_eq!(
            call(addr, "POST", &path, 202, Value::Null),
            json!({"ok":true})
        )
    };
    let mut stream = Events::open(addr, None);
    login();
    let (first_id, first) = stream.event("device-login");
    assert_eq!(first["accountId"], account_id);
    assert_eq!(first["ok"], false);
    assert!(first["detail"].is_string());
    login();
    let (second_id, second) = stream.event("device-login");
    login();
    let (third_id, third) = stream.event("device-login");
    drop(stream);
    let mut replay = Events::open(addr, first_id.as_deref());
    assert_eq!(replay.event("device-login"), (second_id, second));
    assert_eq!(replay.event("device-login"), (third_id, third));
    login();
    assert_eq!(replay.event("device-login").1["accountId"], account_id);
    drop(replay);
    let mut invalid = Events::open(addr, Some("not-an-event-id"));
    assert_eq!(invalid.event("resync"), (None, json!({"reason":"invalid"})));
    login();
    assert_eq!(invalid.event("device-login").1["accountId"], account_id);
    drop(invalid);
    call(
        addr,
        "DELETE",
        &format!("/api/accounts/{account_id}"),
        200,
        Value::Null,
    );
    let mut idle = Events::open(addr, None);
    call(addr, "POST", "/api/rules/recompute", 202, Value::Null);
    idle.heartbeat();
}

#[test]
fn sse_resyncs_after_the_replay_buffer_overflows() {
    let (_server, addr) = Server::start();
    let offline = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("offline fixture");
    let account_id = account(addr, offline.local_addr().expect("fixture address").port());
    let login_path = format!("/api/accounts/{account_id}/login");
    let mut stream = Events::open(addr, None);
    // Each IMAP login request emits one deterministic terminal event.
    let trigger_login = || call(addr, "POST", &login_path, 202, Value::Null);
    trigger_login();
    let old = stream.event("device-login").0.expect("first event id");
    for _ in 0..1025 {
        trigger_login();
        stream.event("device-login");
    }
    drop(stream);
    let mut gap = Events::open(addr, Some(&old));
    assert_eq!(gap.event("resync"), (None, json!({"reason":"gap"})));
    trigger_login();
    assert_eq!(gap.event("device-login").1["accountId"], account_id);
}

#[test]
fn categories_and_rules_validate_order_recompute_and_confirmation() {
    let (_server, addr) = Server::start();
    let category = json!({"name":"Contract todo","enterTodo":true,"broadcast":false});
    let created = call(addr, "POST", "/api/categories", 201, category.clone());
    let category_id = fixture_id(&created["category"]["id"]);
    let path = format!("/api/categories/{category_id}");
    assert_eq!(
        call(addr, "GET", "/api/categories", 200, Value::Null)["items"],
        json!([created["category"]])
    );
    assert_error(
        addr,
        "POST",
        "/api/categories",
        409,
        "invalid_input",
        &category.to_string(),
    );
    assert_error(
        addr,
        "POST",
        "/api/categories",
        400,
        "invalid_input",
        r#"{"name":"未分类"}"#,
    );
    assert_error(
        addr,
        "PATCH",
        "/api/categories/__uncategorized__",
        400,
        "invalid_input",
        "{}",
    );
    assert_eq!(
        call(
            addr,
            "PATCH",
            &path,
            200,
            json!({"name":"Updated category"})
        )["category"]["name"],
        "Updated category"
    );
    let tree = json!({"kind":"field","field":"subject","op":"contains","value":"fixture"});
    let input =
        |name: &str, id: &str, tree: Value| json!({"name":name,"categoryId":id,"tree":tree});
    let rule = call(
        addr,
        "POST",
        "/api/rules",
        201,
        input("First", category_id, tree.clone()),
    );
    let second = call(
        addr,
        "POST",
        "/api/rules",
        201,
        input("Second", category_id, tree.clone()),
    );
    let rule_id = fixture_id(&rule["rule"]["id"]);
    let second_id = fixture_id(&second["rule"]["id"]);
    assert_eq!(
        rule["rule"]["tree"], tree,
        "wire AST must not use storage envelope"
    );
    let rule_path = format!("/api/rules/{rule_id}");
    assert_eq!(
        call(addr, "PATCH", &rule_path, 200, json!({"enabled":false}))["rule"]["enabled"],
        false
    );
    call(
        addr,
        "POST",
        "/api/rules/reorder",
        200,
        json!({"ids":[second_id,rule_id,second_id]}),
    );
    let listed = call(addr, "GET", "/api/rules", 200, Value::Null);
    assert_eq!(
        listed["items"]
            .as_array()
            .expect("rules")
            .iter()
            .map(|row| fixture_id(&row["id"]))
            .collect::<Vec<_>>(),
        [second_id, rule_id]
    );
    assert_error(
        addr,
        "POST",
        "/api/rules/reorder",
        404,
        "not_found",
        r#"{"ids":["missing"]}"#,
    );
    assert_error(
        addr,
        "POST",
        "/api/rules",
        404,
        "not_found",
        &input("Unknown", "missing", tree.clone()).to_string(),
    );
    assert_error(
        addr,
        "POST",
        "/api/rules",
        400,
        "invalid_input",
        &input("Bad node", category_id, json!({"kind":"unknown"})).to_string(),
    );
    let deep = (0..9).fold(tree, |child, _| json!({"kind":"not","child":child}));
    assert_error(
        addr,
        "POST",
        "/api/rules",
        400,
        "invalid_input",
        &input("Deep", category_id, deep).to_string(),
    );
    let job = call(addr, "POST", "/api/rules/recompute", 202, Value::Null);
    let job_id = fixture_id(&job["jobId"]);
    let progress_path = format!("/api/rules/recompute/{job_id}");
    let deadline = Instant::now() + TIMEOUT;
    let mut previous_done = 0;
    loop {
        let progress = call(addr, "GET", &progress_path, 200, Value::Null);
        assert_eq!(progress["jobId"], job_id);
        let done = progress["done"].as_u64().expect("progress count");
        assert!(done >= previous_done);
        previous_done = done;
        if progress["finished"] == true {
            assert_eq!(progress["done"], progress["total"]);
            break;
        }
        assert!(Instant::now() < deadline, "recompute did not finish");
        thread::sleep(Duration::from_millis(10));
    }
    assert_error(
        addr,
        "GET",
        "/api/rules/recompute/missing",
        404,
        "not_found",
        "",
    );
    assert_error(addr, "DELETE", &path, 409, "invalid_input", "");
    assert_eq!(
        call(addr, "DELETE", &rule_path, 200, Value::Null),
        json!({"ok":true})
    );
    assert_error(addr, "PATCH", &rule_path, 404, "not_found", "{}");
    assert_eq!(
        call(
            addr,
            "DELETE",
            &format!("{path}?confirm=1"),
            200,
            Value::Null
        ),
        json!({"ok":true})
    );
    assert_eq!(
        call(addr, "GET", "/api/rules", 200, Value::Null)["items"],
        json!([])
    );
}

#[test]
fn drafts_upsert_and_send_queue_use_stable_identifiers() {
    let (_server, addr) = Server::start();
    let offline = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("offline fixture");
    let account_id = account(addr, offline.local_addr().expect("fixture address").port());
    let draft_id = "contract-draft";
    let save = |subject| json!({"accountId":account_id,"draftId":draft_id,"subject":subject});
    let saved = call(addr, "PUT", "/api/drafts", 200, save("first"));
    assert_eq!(saved["draft"]["id"], draft_id);
    assert_eq!(
        call(addr, "PUT", "/api/drafts", 200, save("updated"))["draft"]["id"],
        draft_id
    );
    let draft_path = format!("/api/drafts/{draft_id}");
    assert_eq!(
        call(addr, "GET", &draft_path, 200, Value::Null)["draft"]["subject"],
        "updated"
    );
    let another = call(
        addr,
        "PUT",
        "/api/drafts",
        200,
        json!({"accountId":account_id}),
    );
    let another_id = fixture_id(&another["draft"]["id"]);
    assert_ne!(another_id, draft_id);
    assert_eq!(
        call(
            addr,
            "DELETE",
            &format!("/api/drafts/{another_id}"),
            200,
            Value::Null
        ),
        json!({"ok":true})
    );
    assert_eq!(
        call(
            addr,
            "GET",
            &format!("/api/drafts?accountId={account_id}"),
            200,
            Value::Null
        )["items"]
            .as_array()
            .expect("draft list")
            .len(),
        1
    );
    assert_error(
        addr,
        "GET",
        "/api/drafts?accountId=missing",
        404,
        "not_found",
        "",
    );
    assert_error(
        addr,
        "PUT",
        "/api/drafts",
        404,
        "not_found",
        r#"{"accountId":"missing"}"#,
    );
    assert_error(
        addr,
        "GET",
        "/api/outbox?status=unknown",
        400,
        "invalid_input",
        "",
    );
    assert_error(
        addr,
        "GET",
        "/api/outbox?accountId=missing",
        404,
        "not_found",
        "",
    );
    assert_error(
        addr,
        "POST",
        "/api/outbox/missing/retry",
        404,
        "not_found",
        "",
    );
    let mut events = Events::open(addr, None);
    let message = json!({"to":["recipient@example.invalid"],"subject":"queued"});
    let outbox = call(
        addr,
        "POST",
        "/api/outbox",
        200,
        json!({"accountId":account_id,"message":message}),
    );
    let manual_id = fixture_id(&outbox["item"]["id"]);
    assert_eq!(outbox["item"]["status"], "queued");
    let queued = call(
        addr,
        "POST",
        "/api/send",
        200,
        json!({"accountId":account_id,"message":message,"queueOnly":true,"draftId":draft_id}),
    );
    assert_eq!(queued["status"], "queued");
    assert_eq!(queued["emailId"], Value::Null);
    assert_eq!(queued["error"], Value::Null);
    let send_id = fixture_id(&queued["outboxId"]);
    assert_ne!(send_id, manual_id);
    assert_error(addr, "GET", &draft_path, 404, "not_found", "");
    // Sending rows cannot be deleted. This account has no SMTP config, so wait for
    // the first attempt to fail permanently before checking the deletion snapshot.
    let deadline = Instant::now() + TIMEOUT;
    for expected in ["queued", "sending", "failed"] {
        loop {
            let (_, event) = events.event_until("send", deadline);
            if event["outboxId"] == manual_id {
                assert_eq!(event["status"], expected);
                break;
            }
        }
    }
    let deleted = call(
        addr,
        "DELETE",
        &format!("/api/outbox/{manual_id}"),
        200,
        Value::Null,
    );
    assert_eq!(deleted["item"]["id"], manual_id);
    assert_eq!(deleted["item"]["status"], "failed");
    assert_eq!(deleted["item"]["message"]["subject"], "queued");
    assert_error(
        addr,
        "POST",
        "/api/send",
        400,
        "invalid_input",
        &json!({"accountId":account_id,"message":{}}).to_string(),
    );
    assert_error(
        addr,
        "POST",
        "/api/send",
        502,
        "upstream_error",
        &json!({"accountId":account_id,"message":message}).to_string(),
    );
}

#[test]
fn missing_mail_and_folder_errors_and_empty_pagination() {
    let (_server, addr) = Server::start();
    assert_error(addr, "GET", "/api/folders", 400, "invalid_input", "");
    assert_error(
        addr,
        "GET",
        "/api/folders?accountId=missing",
        404,
        "not_found",
        "",
    );
    assert_eq!(
        call(addr, "GET", "/api/messages", 200, Value::Null),
        json!({"items":[],"nextCursor":null})
    );
    for (method, path, body) in [
        ("GET", "/api/messages/missing", ""),
        ("GET", "/api/messages/missing/attachments", ""),
        ("GET", "/api/messages/missing/attachments/missing", ""),
        ("PATCH", "/api/messages/missing", r#"{"isRead":true}"#),
        (
            "POST",
            "/api/messages/missing/move",
            r#"{"folder":"INBOX"}"#,
        ),
        ("DELETE", "/api/messages/missing?permanent=true", ""),
    ] {
        assert_error(addr, method, path, 404, "not_found", body);
    }
}

fn seed_messages(server: &Server, account_id: &str, count: u16) {
    let db = mc_store::db::Db::open(server.dir.join("data/mailcollect.sqlite"))
        .expect("open scratch database only");
    db.transaction(|tx| {
        tx.execute(
            "INSERT INTO folders(id, account_id, path, name, role, created_at, updated_at)
             VALUES ('fixture-inbox', ?1, 'INBOX', 'Inbox', 'inbox', '2026-11-12T00:00:00Z', '2026-11-12T00:00:00Z')",
            [account_id],
        )?;
        for index in 1..=count {
            let id = format!("fixture-{index:03}");
            let remote_key = format!("imap:INBOX:41:{index}");
            let uid = index.to_string();
            let subject = if index % 2 == 0 { "测试 Contract % report" } else { "Ordinary notice" };
            let is_read = if index % 3 == 0 { "1" } else { "0" };
            // Repeated timestamps require a secondary id sort and keyset comparison.
            let sent_at = if index <= count / 2 { "2026-11-11T00:00:00Z" } else { "2026-11-12T00:00:00Z" };
            tx.execute(
                "INSERT INTO messages(id,account_id,folder_id,remote_key,uid,uidvalidity,subject,is_read,
                                      from_email,body_text,sent_at,created_at,updated_at)
                 VALUES (?1,?2,'fixture-inbox',?3,?4,41,?5,?6,'sender@example.invalid','Fixture local text',?7,?7,?7)",
                [id.as_str(), account_id, remote_key.as_str(), uid.as_str(), subject, is_read, sent_at],
            )?;
        }
        Ok(())
    }).expect("seed isolated fixture messages");
}

#[test]
fn messages_keyset_pagination_filters_and_upstream_fallback() {
    let (server, addr) = Server::start();
    let offline = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("offline fixture");
    let account_id = account(addr, offline.local_addr().expect("fixture address").port());
    seed_messages(&server, &account_id, 205);
    let list = |extra: &str| {
        call(
            addr,
            "GET",
            &format!("/api/messages?accountId={account_id}&folder=inbox{extra}"),
            200,
            Value::Null,
        )
    };
    let first = list("");
    assert_eq!(first["items"].as_array().expect("messages").len(), 50);
    for suffix in ["&limit=0", "&limit=-1", "&limit=NaN", "&cursor=broken%21"] {
        assert_eq!(list(suffix), first);
    }
    let full = list("&limit=999");
    assert_eq!(full["items"].as_array().expect("messages").len(), 200);
    let cursor: String = fixture_id(&full["nextCursor"])
        .bytes()
        .map(|byte| format!("%{byte:02X}"))
        .collect();
    let tail = list(&format!("&limit=200&cursor={cursor}"));
    assert_eq!(tail["nextCursor"], Value::Null);
    assert_eq!(tail["items"].as_array().expect("messages").len(), 5);
    let ordered = full["items"]
        .as_array()
        .expect("first page")
        .iter()
        .chain(tail["items"].as_array().expect("tail"))
        .map(|item| fixture_id(&item["id"]))
        .collect::<Vec<_>>();
    let expected = (1..=205)
        .rev()
        .map(|i| format!("fixture-{i:03}"))
        .collect::<Vec<_>>();
    assert_eq!(ordered, expected);
    let filtered = list("&search=contract%20%25&unreadOnly=true&limit=200");
    let actual = filtered["items"]
        .as_array()
        .expect("filtered messages")
        .iter()
        .map(|item| {
            assert_eq!(item["isRead"], false);
            assert_eq!(item["folder"], "INBOX");
            fixture_id(&item["id"])
        })
        .collect::<Vec<_>>();
    let expected = (1..=205)
        .rev()
        .filter(|i| i % 2 == 0 && i % 3 != 0)
        .map(|i| format!("fixture-{i:03}"))
        .collect::<Vec<_>>();
    assert_eq!(actual, expected);
    assert_eq!(
        list("&search=%E6%B5%8B%E8%AF%95&limit=200")["items"]
            .as_array()
            .expect("CJK search result")
            .len(),
        102
    );
    let detail = call(addr, "GET", "/api/messages/fixture-205", 200, Value::Null);
    assert_eq!(detail["message"]["id"], "fixture-205");
    assert_eq!(
        detail["body"],
        json!({"text":"Fixture local text","html":null})
    );
    assert_eq!(detail["attachments"], json!([]));
    assert_eq!(detail["isRead"], false);
    assert_error(
        addr,
        "GET",
        "/api/messages/fixture-205/attachments",
        502,
        "upstream_error",
        "",
    );
    assert_error(
        addr,
        "PATCH",
        "/api/messages/fixture-205",
        400,
        "invalid_input",
        r#"{"isRead":"true"}"#,
    );
    assert_error(
        addr,
        "PATCH",
        "/api/messages/fixture-205",
        502,
        "upstream_error",
        r#"{"isRead":true}"#,
    );
    assert_error(
        addr,
        "POST",
        "/api/messages/fixture-205/move",
        400,
        "invalid_input",
        r#"{"folder":" "}"#,
    );
    assert_error(
        addr,
        "POST",
        "/api/messages/fixture-205/move",
        502,
        "upstream_error",
        r#"{"folder":"Sent"}"#,
    );
    assert_error(
        addr,
        "DELETE",
        "/api/messages/fixture-205?permanent=1",
        502,
        "upstream_error",
        "",
    );
    let unchanged = call(addr, "GET", "/api/messages/fixture-205", 200, Value::Null);
    assert_eq!(unchanged["isRead"], false);
    assert_eq!(unchanged["folder"], "INBOX");
}

#[test]
fn tasks_bulk_and_change_log_obey_filters_and_exclusive_since() {
    use mc_shared::domain::{BroadcastKind, TaskKind, TaskOwner};
    use mc_store::repos::todos::{self, NewTodo};

    let (server, addr) = Server::start();
    let offline = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("offline fixture");
    let account_id = account(addr, offline.local_addr().expect("fixture address").port());
    seed_messages(&server, &account_id, 2);
    let db = mc_store::db::Db::open(server.dir.join("data/mailcollect.sqlite"))
        .expect("open scratch database only");
    let (personal, broadcast) = db
        .transaction(|tx| {
            let create = |title: &str, origin, message_id: &str, due_at: &str| {
                todos::create(
                    tx,
                    &NewTodo {
                        title: title.to_owned(),
                        detail: None,
                        owner: TaskOwner::Me,
                        owner_name: None,
                        kind: TaskKind::Deadline,
                        origin,
                        confidence: 0.9,
                        evidence_quote: "Fixture local text".to_owned(),
                        source_message_id: message_id.to_owned(),
                        thread_id: None,
                        time_phrase: None,
                        due_at: Some(due_at.to_owned()),
                        start_at: None,
                        window_end: None,
                        timezone: None,
                        time_confidence: None,
                    },
                )
            };
            Ok((
                create(
                    "second",
                    BroadcastKind::Personal,
                    "fixture-002",
                    "2099-02-01T00:00:00Z",
                )?,
                create(
                    "first",
                    BroadcastKind::Broadcast,
                    "fixture-001",
                    "2099-01-01T00:00:00Z",
                )?,
            ))
        })
        .expect("seed isolated task rows");
    let candidates = call(addr, "GET", "/api/tasks?status=candidate", 200, Value::Null);
    assert_eq!(candidates["items"][0]["id"], broadcast.id);
    assert_eq!(candidates["items"][1]["id"], personal.id);
    let filtered = call(
        addr,
        "GET",
        "/api/tasks?status=candidate&includeBroadcast=false&from=2099-02-01T00:00:00Z&to=2099-02-01T00:00:00Z",
        200,
        Value::Null,
    );
    assert_eq!(
        filtered["items"].as_array().expect("filtered tasks").len(),
        1
    );
    assert_eq!(filtered["items"][0]["id"], personal.id);
    assert_eq!(filtered["counts"]["candidate"], 2);
    assert_error(
        addr,
        "GET",
        "/api/tasks?status=unknown",
        400,
        "invalid_input",
        "",
    );
    assert_error(addr, "PATCH", "/api/tasks/missing", 404, "not_found", "{}");
    let mut events = Events::open(addr, None);
    assert_eq!(
        call(
            addr,
            "PATCH",
            &format!("/api/tasks/{}", personal.id),
            200,
            json!({"status":"confirmed"})
        )["task"]["status"],
        "confirmed"
    );
    assert_eq!(events.event("task").1["id"], personal.id);
    let dismissed = call(
        addr,
        "POST",
        "/api/tasks/bulk",
        200,
        json!({"ids":[broadcast.id],"decision":"dismiss","listId":"fixture-list.example.invalid"}),
    );
    assert_eq!(dismissed["items"][0]["status"], "dismissed");
    assert_eq!(events.event("task").1["id"], broadcast.id);
    assert_eq!(
        call(addr, "GET", "/api/tasks?status=dismissed", 200, Value::Null)["items"],
        dismissed["items"]
    );
    let first = call(addr, "GET", "/api/sync/changes?limit=1", 200, Value::Null);
    let first_seq = first["items"][0]["seq"]
        .as_u64()
        .expect("first change sequence");
    let next = call(
        addr,
        "GET",
        &format!("/api/sync/changes?since={first_seq}&limit=9999"),
        200,
        Value::Null,
    );
    let sequences = next["items"]
        .as_array()
        .expect("change items")
        .iter()
        .map(|change| change["seq"].as_u64().expect("change sequence"))
        .collect::<Vec<_>>();
    assert!(sequences.first().is_some_and(|seq| *seq > first_seq));
    assert!(sequences.windows(2).all(|pair| pair[0] < pair[1]));
    assert_eq!(next["head"], first["head"]);
    assert_eq!(next["head"].as_u64(), sequences.last().copied());
    assert_eq!(
        call(
            addr,
            "GET",
            &format!("/api/sync/changes?since={}", next["head"]),
            200,
            Value::Null
        )["items"],
        json!([])
    );
}

struct PartialImap {
    addr: SocketAddr,
    stopped: Arc<AtomicBool>,
    rejected_scope: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}

impl PartialImap {
    fn start() -> Self {
        let listener =
            TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind partial IMAP fixture");
        let addr = listener.local_addr().expect("fixture address");
        listener
            .set_nonblocking(true)
            .expect("nonblocking fixture listener");
        let stopped = Arc::new(AtomicBool::new(false));
        let rejected_scope = Arc::new(AtomicBool::new(false));
        let shutdown = Arc::clone(&stopped);
        let rejected = Arc::clone(&rejected_scope);
        let worker = thread::spawn(move || {
            thread::scope(|sessions| {
                while !shutdown.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let rejected = &rejected;
                            sessions.spawn(move || {
                                if let Err(error) = serve_partial_imap(stream, rejected) {
                                    eprintln!("partial IMAP fixture socket: {error}");
                                }
                            });
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(error) => panic!("accept partial IMAP fixture connection: {error}"),
                    }
                }
            });
        });
        Self {
            addr,
            stopped,
            rejected_scope,
            worker: Some(worker),
        }
    }
}

impl Drop for PartialImap {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Relaxed);
        if let Some(worker) = self.worker.take()
            && worker.join().is_err()
        {
            eprintln!("partial IMAP fixture worker failed");
        }
    }
}

fn serve_partial_imap(mut stream: TcpStream, rejected: &AtomicBool) -> std::io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(1)))?;
    stream.set_write_timeout(Some(Duration::from_secs(1)))?;
    stream.write_all(b"* OK loopback IMAP fixture\r\n")?;
    let mut reader = BufReader::new(stream);
    let mut command = String::new();
    loop {
        command.clear();
        match reader.read_line(&mut command) {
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
        let Some((tag, request)) = command.trim_end().split_once(' ') else {
            continue;
        };
        let mut words = request.split_whitespace();
        let verb = words.next().unwrap_or_default().to_ascii_uppercase();
        let output = reader.get_mut();
        match verb.as_str() {
            "CAPABILITY" => output.write_all(b"* CAPABILITY IMAP4rev1\r\n")?,
            "LOGIN" => {}
            "LIST" => output.write_all(b"* LIST (\\HasNoChildren) \"/\" \"INBOX\"\r\n* LIST (\\HasNoChildren) \"/\" \"Unavailable\"\r\n")?,
            "STATUS" => write!(output, "* STATUS {} (MESSAGES 0 UNSEEN 0)\r\n", words.next().expect("STATUS mailbox"))?,
            "SELECT" => {
                if words.next().expect("SELECT mailbox").trim_matches('"') == "Unavailable" {
                    rejected.store(true, Ordering::Relaxed);
                    write!(output, "{tag} NO [NONEXISTENT] fixture folder unavailable\r\n")?;
                    continue;
                }
                output.write_all(b"* FLAGS (\\Seen)\r\n* 0 EXISTS\r\n* 0 RECENT\r\n* OK [UIDVALIDITY 41] steady UID validity\r\n")?;
                write!(output, "{tag} OK [READ-WRITE] SELECT completed\r\n")?;
                continue;
            }
            "UID" if words.next().is_some_and(|word| word.eq_ignore_ascii_case("SEARCH")) => {
                output.write_all(b"* SEARCH\r\n")?;
            }
            "LOGOUT" => {
                write!(output, "* BYE fixture closing\r\n{tag} OK LOGOUT completed\r\n")?;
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

#[test]
fn sync_and_extract_report_progress_over_sse() {
    let (_server, addr) = Server::start();
    assert_error(
        addr,
        "POST",
        "/api/sync",
        404,
        "not_found",
        r#"{"accountId":"missing"}"#,
    );
    let imap = PartialImap::start();
    let account_id = account(addr, imap.addr.port());
    call(
        addr,
        "PATCH",
        &format!("/api/accounts/{account_id}"),
        200,
        json!({"enabled":false}),
    );
    let mut events = Events::open(addr, None);
    let sync = call(
        addr,
        "POST",
        "/api/sync",
        200,
        json!({"accountId":account_id,"full":true}),
    );
    fixture_id(&sync["jobId"]);
    let (_, first) = events.event("sync");
    assert_eq!(first["accountId"], account_id);
    assert_eq!(first["phase"], "connect");
    let mut phases = Vec::new();
    let mut fetched = first["fetched"].as_u64().expect("initial fetched count");
    let mut stored = first["stored"].as_u64().expect("initial stored count");
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let (_, progress) = events.event_until("sync", deadline);
        assert_eq!(progress["accountId"], account_id);
        let next_fetched = progress["fetched"].as_u64().expect("fetched count");
        let next_stored = progress["stored"].as_u64().expect("stored count");
        assert!(next_fetched >= fetched && next_stored >= stored);
        fetched = next_fetched;
        stored = next_stored;
        match progress["phase"].as_str().expect("sync phase") {
            "done" => break,
            "fetch" => phases.push("fetch"),
            "store" => phases.push("store"),
            "error" => {
                assert!(
                    progress["message"]
                        .as_str()
                        .is_some_and(|message| !message.is_empty())
                );
                phases.push("error");
            }
            phase => panic!("unexpected sync phase {phase}"),
        }
    }
    assert!(
        imap.rejected_scope.load(Ordering::Relaxed),
        "adapter must attempt the unavailable scope"
    );
    assert_eq!(
        phases.iter().filter(|&&phase| phase == "error").count(),
        1,
        "one scope error before done"
    );
    assert_eq!(
        phases
            .into_iter()
            .filter(|&phase| phase != "error")
            .collect::<Vec<_>>(),
        ["fetch", "store"],
        "successful scope fetched and stored before done"
    );
    assert_eq!(
        call(addr, "POST", "/api/extract", 200, Value::Null),
        json!({"ok":true})
    );
    let (_, finished) = events.event("extract");
    assert_eq!(finished["done"], 0);
    assert_eq!(finished["total"], 0);
}
