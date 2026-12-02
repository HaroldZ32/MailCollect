use super::*;
use jiff::Timestamp;
use mc_shared::api::{AccountView, FolderListResponse};
use serde::Deserialize;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinHandle,
    time::{Instant, timeout},
};

use crate::app;

struct Http {
    address: std::net::SocketAddr,
    task: JoinHandle<()>,
}

impl Http {
    async fn start(state: AppState) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("local server");
        let address = listener.local_addr().expect("address");
        let task = tokio::spawn(async move {
            axum::serve(listener, app::router(state))
                .await
                .expect("serve");
        });
        Self { address, task }
    }

    async fn request(&self, method: &str, path: &str, body: &str) -> serde_json::Value {
        self.request_status(method, path, body, 200).await
    }

    async fn request_status(
        &self,
        method: &str,
        path: &str,
        body: &str,
        expected: u16,
    ) -> serde_json::Value {
        let mut socket = TcpStream::connect(self.address).await.expect("connect");
        let request = format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer test-token\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        socket.write_all(request.as_bytes()).await.expect("write");
        let mut buffer = String::new();
        socket.read_to_string(&mut buffer).await.expect("read HTTP");
        let (header, body) = buffer.split_once("\r\n\r\n").expect("HTTP envelope");
        assert!(header.starts_with(&format!("HTTP/1.1 {expected} ")));
        serde_json::from_str(body).expect("HTTP JSON")
    }

    async fn account(&self) -> AccountView {
        #[derive(Deserialize)]
        struct List {
            items: Vec<AccountView>,
        }
        let value = self.request("GET", "/api/accounts", "").await;
        serde_json::from_value::<List>(value)
            .expect("accounts")
            .items
            .pop()
            .expect("fixture account")
    }
}

impl Drop for Http {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[tokio::test]
async fn new_account_manual_sync_can_start_before_its_first_background_poll() {
    let mut state = state();
    let data_dir = std::env::temp_dir().join(format!("mc-first-receive-{}", uuid::Uuid::new_v4()));
    state.data_dir.clone_from(&data_dir);
    let http = Http::start(state.clone()).await;
    let tasks = workers::start(&state).expect("start workers");
    let mut earlier = state.events.subscribe();
    let created = http
        .request_status(
            "POST",
            "/api/accounts",
            r#"{
        "provider":"imap","email":"fixture@example.test","label":"Fixture",
        "config":{"host":"127.0.0.1","port":"1","tls":"false","retries":"0"},"secret":"synthetic"
    }"#,
            201,
        )
        .await;
    let account = created["account"]["id"].as_str().expect("account id");
    assert!(matches!(
        earlier.recv().await.expect("account event").event(),
        ServerEvent::AccountSync(_)
    ));
    let source = Arc::new(FakeImap::default());
    state.services.install_mail_source(account, source.clone());
    assert!(
        timeout(Duration::from_millis(150), earlier.recv())
            .await
            .is_err()
    );

    let mut client = state.events.subscribe();
    let accepted = http
        .request(
            "POST",
            "/api/sync",
            &serde_json::json!({"accountId": account}).to_string(),
        )
        .await;
    assert!(
        accepted["jobId"]
            .as_str()
            .is_some_and(|value| !value.is_empty())
    );
    let phases = completed(&mut client, account).await;
    assert_eq!(
        phases.first().expect("first phase").phase,
        SyncPhase::Connect
    );
    assert_eq!(phases.last().expect("terminal phase").stored, 2);
    timeout(Duration::from_secs(3), source.watching.notified())
        .await
        .expect("watch after first round");
    state.shutdown.send_replace(true);
    workers::stop(tasks).await;
    std::fs::remove_dir_all(&data_dir).expect("remove private account key");
}

#[tokio::test]
async fn watcher_disconnection_reports_backoff_then_catches_up_and_stops_on_disable() {
    let state = state();
    let account = seed(&state);
    let source = Arc::new(FakeImap::default());
    state.services.install_mail_source(&account, source.clone());
    let mut events = state.events.subscribe();
    let tasks = workers::start(&state).expect("start workers");
    let http = Http::start(state.clone()).await;
    completed(&mut events, &account).await;
    timeout(Duration::from_secs(3), source.watching.notified())
        .await
        .expect("initial watch ready");
    let initial = state.events.replay_since(0);
    let initial_mail: Vec<_> = initial
        .iter()
        .filter_map(|event| match event.event() {
            ServerEvent::Email(mail) => Some(mail),
            _ => None,
        })
        .collect();
    assert_eq!(initial_mail.len(), 2);
    assert!(initial_mail.iter().all(|mail| mail.notify.is_none()));
    assert_eq!(
        http.account().await.sync_state,
        Some(mc_shared::api::AccountSyncState::Idle)
    );

    source.arrivals.store(1, Ordering::Relaxed);
    source
        .disconnect
        .lock()
        .expect("disconnect")
        .as_ref()
        .expect("callback")();
    timeout(Duration::from_secs(1), async {
        loop {
            if matches!(events.recv().await.expect("event").event(), ServerEvent::Sync(progress) if progress.phase == SyncPhase::Error) { break; }
        }
    }).await.expect("offline transition");
    let offline = http.account().await;
    assert_eq!(
        offline.sync_state,
        Some(mc_shared::api::AccountSyncState::Offline)
    );
    assert!(
        mc_shared::time::parse_instant(offline.retry_at.as_deref().expect("retryAt"))
            .expect("date")
            > Timestamp::now()
    );
    let started = Instant::now();
    let done = completed(&mut events, &account).await;
    assert!(started.elapsed() >= Duration::from_millis(1_750));
    assert_eq!(done.last().expect("done").stored, 1);
    timeout(Duration::from_secs(3), source.watching.notified())
        .await
        .expect("watch reconnected after catch-up");
    let after = http.account().await;
    assert_eq!(
        after.sync_state,
        Some(mc_shared::api::AccountSyncState::Idle)
    );
    assert_eq!(after.retry_at, None);
    let folders: FolderListResponse = serde_json::from_value(
        http.request("GET", &format!("/api/folders?accountId={account}"), "")
            .await,
    )
    .expect("folders");
    assert_eq!(folders.items[0].unread, 3);
    workers::queue_sync(&state, account.clone(), true).expect("full re-fetch");
    completed(&mut events, &account).await;
    let notices = state.events.replay_since(0);
    let eligible: Vec<_> = notices
        .iter()
        .filter_map(|frame| match frame.event() {
            ServerEvent::Email(mail) if mail.notify == Some(true) => Some(mail),
            _ => None,
        })
        .collect();
    assert_eq!(eligible.len(), 1);
    assert_eq!(
        eligible[0].from_email.as_deref(),
        Some("sender@example.test")
    );
    assert_eq!(eligible[0].subject, "Fixture 3");

    timeout(Duration::from_secs(1), source.stopped.notified())
        .await
        .expect("lost watch stopped");
    http.request(
        "PATCH",
        &format!("/api/accounts/{account}"),
        r#"{"enabled":false}"#,
    )
    .await;
    timeout(Duration::from_secs(3), source.stopped.notified())
        .await
        .expect("new watch stopped on disable");
    assert_eq!(
        http.account().await.sync_state,
        Some(mc_shared::api::AccountSyncState::Stopped)
    );
    state.shutdown.send_replace(true);
    workers::stop(tasks).await;
}
