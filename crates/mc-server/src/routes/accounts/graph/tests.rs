mod conversations;

use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::time::Duration;

use axum::extract::{Path as ApiPath, State};
use futures::future::BoxFuture;
use mc_mail::graph::{GraphClock, GraphHttp, GraphSleeper, HttpRequest, HttpResponse};
use mc_mail::types::{FetchOptions, MailFuture, SyncCursor};
use mc_shared::api::{CreateAccountInput, UpdateAccountInput};
use mc_shared::domain::MailProvider;
use mc_shared::events::{DeviceLoginEventData, ServerEvent};
use mc_store::{db::Db, repos::accounts};
use serde_json::json;
use tokio::sync::Semaphore;
use tokio::time::timeout;

use super::super::{delete_account, login_account, secret_key, source_for_account, update_account};
use super::*;
use crate::auth::ApiToken;
use crate::error::ApiJson;

const GRAPH: &str = "https://graph.example.test/v1.0";
const CURSOR: &str =
    "https://graph.example.test/v1.0/me/mailFolders/inbox/messages/delta?$deltatoken=fixture";
const ACCESS: &str = "synthetic-access-value";
const REFRESH: &str = "synthetic-refresh-value";

#[derive(Default)]
struct Clock(AtomicI64);

impl GraphClock for Clock {
    fn now_ms(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }
}

struct NoSleep;

impl GraphSleeper for NoSleep {
    fn sleep(&self, _duration: Duration) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

#[derive(Default)]
struct Fixture {
    device_codes: AtomicUsize,
    refreshes: AtomicUsize,
    deltas: AtomicUsize,
    hold_poll: Option<(Arc<Semaphore>, Arc<Semaphore>)>,
}

impl GraphHttp for Fixture {
    fn execute(&self, request: HttpRequest) -> MailFuture<'_, HttpResponse> {
        Box::pin(async move {
            let body = if request.url.ends_with("/devicecode") {
                self.device_codes.fetch_add(1, Ordering::SeqCst);
                json!({"user_code":"FICT-CODE","device_code":"internal-device-fixture",
                    "verification_uri":"https://idp.example.test/device","expires_in":900,"interval":1})
            } else if request.url.ends_with("/token") {
                let form = String::from_utf8_lossy(request.body.as_deref().expect("OAuth form"));
                if form.contains("grant_type=refresh_token") {
                    assert!(form.contains(REFRESH));
                    self.refreshes.fetch_add(1, Ordering::SeqCst);
                    json!({"access_token":ACCESS,"scope":"Mail.ReadWrite Mail.Send","expires_in":3600})
                } else {
                    assert!(form.contains("internal-device-fixture"));
                    if let Some((entered, resume)) = &self.hold_poll {
                        entered.add_permits(1);
                        resume.acquire().await.expect("resume poll").forget();
                    }
                    json!({"access_token":ACCESS,"refresh_token":REFRESH,
                           "scope":"Mail.ReadWrite Mail.Send","expires_in":3600})
                }
            } else {
                assert!(request.url.starts_with(GRAPH));
                assert!(request.headers.iter().any(|(key, value)| {
                    key == "Authorization" && value.strip_prefix("Bearer ") == Some(ACCESS)
                }));
                if request.url.contains("/messages/delta") {
                    self.deltas.fetch_add(1, Ordering::SeqCst);
                    json!({"value":[],"@odata.deltaLink":CURSOR})
                } else if request.url.contains("/me/mailFolders?") {
                    let folders = ["inbox", "sentitems", "drafts", "deleteditems", "archive"]
                        .map(|id| json!({"id":id,"displayName":id,"wellKnownName":id}));
                    json!({"value":folders})
                } else {
                    assert!(request.url.contains("/me/messages?"));
                    json!({"value":[]})
                }
            };
            Ok(HttpResponse {
                status: 200,
                body: body.to_string().into_bytes(),
            })
        })
    }
}

fn state(fixture: Arc<Fixture>, clock: Arc<Clock>) -> AppState {
    let dir = std::env::temp_dir().join(format!("mc-graph-fixture-{}", Uuid::new_v4()));
    let state = AppState::new(
        dir.clone(),
        Db::open(dir.join("fixture.sqlite")).expect("fixture database"),
        ApiToken::new("fixture-api"),
    );
    install_fixture(&state, fixture, clock);
    state
}

fn install_fixture(state: &AppState, fixture: Arc<Fixture>, clock: Arc<Clock>) {
    state.services.install(
        GRAPH_OPTIONS_SLOT,
        Arc::new(GraphOptions {
            http: Some(fixture),
            auth_base_url: "https://idp.example.test".to_owned(),
            clock,
            sleeper: Arc::new(NoSleep),
            ..GraphOptions::default()
        }),
    );
}

fn seed_account(state: &AppState) -> String {
    let config = json!({"clientId":"fixture-client", "baseUrl":GRAPH});
    let input = CreateAccountInput {
        provider: MailProvider::Graph,
        label: "Fixture".to_owned(),
        email: "fixture@example.test".to_owned(),
        config: serde_json::from_value(config).expect("fixture config"),
        secret: String::new(),
        send: None,
    };
    let key = secret_key(state).expect("fixture key");
    state
        .db
        .transaction(|tx| accounts::create(tx, &key, &input))
        .expect("seed Graph account")
        .account
        .id
}

async fn start_login(state: &AppState, id: &str) {
    let response = login_account(State(state.clone()), ApiPath(id.to_owned()))
        .await
        .expect("login route");
    assert_eq!(response.status(), 202);
}

async fn login_outcome(state: &AppState) -> DeviceLoginEventData {
    let mut events = state.events.subscribe();
    timeout(Duration::from_secs(3), async {
        loop {
            if let Some(data) =
                state
                    .events
                    .replay_since(0)
                    .iter()
                    .find_map(|event| match event.event() {
                        ServerEvent::DeviceLogin(data) => Some(data.clone()),
                        _ => None,
                    })
            {
                return data;
            }
            events.recv().await.expect("next login event");
        }
    })
    .await
    .expect("device-login completion")
}

async fn sync_round(state: &AppState, id: &str, since: Option<SyncCursor>) -> SyncCursor {
    let source = source_for_account(state, id).expect("sync source");
    let folders = source.list_folders().await.expect("list Graph folders");
    assert!(folders.iter().any(|folder| folder.id == "inbox"));
    let result = source
        .fetch_folder(
            "inbox",
            FetchOptions {
                since,
                ..FetchOptions::default()
            },
        )
        .await
        .expect("fetch Graph delta");
    assert!(!result.has_more);
    result.cursor.expect("provider cursor")
}

#[tokio::test]
async fn graph_login_reuses_session_for_sync_and_refreshes_after_restart() {
    let fixture = Arc::new(Fixture::default());
    let clock = Arc::new(Clock::default());
    let state = state(Arc::clone(&fixture), Arc::clone(&clock));
    let id = seed_account(&state);
    let before = source_for_account(&state, &id).expect("source without client cachePath");
    assert!(before.verify().await.is_err());
    start_login(&state, &id).await;
    let outcome = login_outcome(&state).await;
    assert!(outcome.ok);
    assert!(!outcome.detail.contains(ACCESS) && !outcome.detail.contains(REFRESH));
    assert!(Arc::ptr_eq(
        &before,
        &source_for_account(&state, &id).expect("shared source")
    ));
    let cursor = sync_round(&state, &id, None).await;
    let cursor = sync_round(&state, &id, Some(cursor)).await;
    assert_eq!(fixture.refreshes.load(Ordering::SeqCst), 0);

    let path = cache_path(&state.data_dir, &id).expect("owned cache path");
    let contents = std::fs::read_to_string(&path).expect("sealed token cache");
    assert!(!contents.contains(ACCESS) && !contents.contains(REFRESH));
    assert!(contents.starts_with("v1:"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(
            std::fs::metadata(&path)
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }

    let dir = state.data_dir.clone();
    drop(before);
    drop(state);
    let restarted = AppState::new(
        dir.clone(),
        Db::open(dir.join("fixture.sqlite")).expect("reopen Graph fixture database"),
        ApiToken::new("restart-fixture"),
    );
    install_fixture(&restarted, Arc::clone(&fixture), Arc::clone(&clock));
    clock.0.store(3_600_000, Ordering::SeqCst);
    let cursor = sync_round(&restarted, &id, Some(cursor)).await;
    clock.0.store(7_200_000, Ordering::SeqCst);
    sync_round(&restarted, &id, Some(cursor)).await;
    assert_eq!(fixture.device_codes.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.refreshes.load(Ordering::SeqCst), 2);
    assert_eq!(fixture.deltas.load(Ordering::SeqCst), 4);

    let deleted = delete_account(State(restarted.clone()), ApiPath(id.clone()))
        .await
        .expect("delete Graph account");
    assert!(deleted.0.ok);
    assert!(!path.exists());
    assert!(source_for_account(&restarted, &id).is_err());
}

#[tokio::test]
async fn changing_graph_config_revokes_a_pending_login() {
    let entered = Arc::new(Semaphore::new(0));
    let resume = Arc::new(Semaphore::new(0));
    let fixture = Arc::new(Fixture {
        hold_poll: Some((Arc::clone(&entered), Arc::clone(&resume))),
        ..Fixture::default()
    });
    let state = state(fixture, Arc::new(Clock::default()));
    let id = seed_account(&state);
    start_login(&state, &id).await;
    timeout(Duration::from_secs(3), entered.acquire())
        .await
        .expect("poll started")
        .expect("poll gate")
        .forget();
    let source = source_for_account(&state, &id).expect("source during login");
    let error = timeout(Duration::from_millis(200), source.verify())
        .await
        .expect("verification should not wait for interactive login")
        .expect_err("login is pending");
    assert_eq!(error.code(), mc_mail::errors::MailErrorCode::Auth);
    let patch: UpdateAccountInput = serde_json::from_value::<UpdateAccountInput>(
        json!({"config":{"clientId":"updated-fixture", "baseUrl": GRAPH}}),
    )
    .expect("patch");
    let updated = update_account(State(state.clone()), ApiPath(id.clone()), ApiJson(patch))
        .await
        .expect("reconfigure");
    assert_eq!(updated.0.account.account.id, id);
    resume.add_permits(1);
    assert!(!login_outcome(&state).await.ok);
    let path = cache_path(&state.data_dir, &id).expect("owned cache path");
    assert!(!path.exists());
    assert!(
        source_for_account(&state, &id)
            .expect("new source")
            .verify()
            .await
            .is_err()
    );
}
