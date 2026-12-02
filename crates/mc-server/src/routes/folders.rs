//! Folder reads and native management (API contract §5.1 and §15.5).
//!
//! The default GET uses the M1 projection and the committed snapshot. Detailed
//! reads also return stable ids, metadata, and per-folder preferences.

mod management;

use std::collections::HashMap;

use axum::extract::{Query, State};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde::Serialize;

use mc_mail::types::{FolderInfo, FolderRole as AdapterFolderRole};
use mc_shared::domain::{Folder, FolderRole};
use mc_shared::error::ApiErrorCode;
use mc_store::repos::{accounts, folders};

use crate::error::ApiError;
use crate::state::AppState;

/// `GET /api/folders` envelope.
#[derive(Debug, Serialize)]
struct FolderListResponse {
    items: Vec<Folder>,
}

/// Folder sub-router.
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/folders", get(read_folders).post(management::create))
        .route(
            "/api/folders/{id}",
            axum::routing::patch(management::change).delete(management::delete),
        )
        .route(
            "/api/folders/{id}/preferences",
            axum::routing::patch(management::preferences),
        )
}

async fn read_folders(
    State(state): State<AppState>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Response, ApiError> {
    if query.get("details").is_some_and(|value| value == "1") {
        let id = required_account(&query)?;
        return Ok(management::details(&state, id).await?.into_response());
    }
    Ok(list_folders(State(state), Query(query))
        .await?
        .into_response())
}

fn required_account(query: &HashMap<String, String>) -> Result<&str, ApiError> {
    query
        .get("accountId")
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| ApiError::new(ApiErrorCode::InvalidInput, "accountId 必填"))
}

pub(crate) fn folder_catalog(
    account_id: &str,
    entries: Vec<mc_mail::types::FolderEntry>,
) -> Vec<folders::CatalogFolder> {
    entries
        .into_iter()
        .map(|entry| folders::CatalogFolder {
            folder: folder_from_info(account_id, &entry.info),
            name: entry.info.name,
            parent_path: entry.parent_path,
            delimiter: entry.delimiter,
        })
        .collect()
}

pub(crate) fn persist_catalog(
    state: &AppState,
    account: &str,
    entries: &[folders::CatalogFolder],
) -> mc_store::db::Result<Vec<folders::FolderRecord>> {
    state
        .db
        .transaction(|tx| folders::reconcile_catalog(tx, account, entries))
}

/// `GET /api/folders?accountId=` — stored snapshot first, adapter on a miss.
///
/// `Query<HashMap<..>>` is used instead of a `Query<FolderQuery>` struct on
/// purpose: a struct extractor's rejection is a plain-text 400, which would
/// break the frozen error envelope (§1.4). The map extraction is infallible, so
/// every failure below is ours and carries the envelope.
async fn list_folders(
    State(state): State<AppState>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<FolderListResponse>, ApiError> {
    let account_id = query
        .get("accountId")
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| ApiError::new(ApiErrorCode::InvalidInput, "accountId 必填"))?;

    if state
        .db
        .read(|conn| accounts::get(conn, account_id))?
        .is_none()
    {
        return Err(ApiError::new(ApiErrorCode::NotFound, "账号不存在"));
    }

    let mut items = state.db.read(|conn| folders::list(conn, account_id))?;
    if items.is_empty() {
        let _guard = state.services.lock_folders(account_id).await;
        items = state.db.read(|conn| folders::list(conn, account_id))?;
        if !items.is_empty() {
            return Ok(Json(FolderListResponse { items }));
        }
        let source = super::accounts::source_for_account(&state, account_id)?;
        let fetched = source.list_folders().await?;
        let snapshot: Vec<Folder> = fetched
            .iter()
            .map(|info| folder_from_info(account_id, info))
            .collect();
        items = state
            .db
            .transaction(|tx| folders::replace(tx, account_id, &snapshot))?;
    }
    Ok(Json(FolderListResponse { items }))
}

/// Folds one adapter folder into the frozen wire DTO.
///
/// `path` is the provider-native folder id/path (IMAP path, Graph folder id,
/// EWS folder id), which is the natural key the store and the sync lane use.
pub(crate) fn folder_from_info(account_id: &str, info: &FolderInfo) -> Folder {
    Folder {
        account_id: account_id.to_owned(),
        path: info.id.clone(),
        role: folder_role(info.role),
        unread: info.unread_count,
    }
}

/// `mc-mail` and `mc-shared` keep separate role enums on purpose; the wire
/// spelling is identical, so this is a straight mapping.
fn folder_role(role: AdapterFolderRole) -> FolderRole {
    match role {
        AdapterFolderRole::Inbox => FolderRole::Inbox,
        AdapterFolderRole::Sent => FolderRole::Sent,
        AdapterFolderRole::Drafts => FolderRole::Drafts,
        AdapterFolderRole::Trash => FolderRole::Trash,
        AdapterFolderRole::Archive => FolderRole::Archive,
        AdapterFolderRole::Junk => FolderRole::Junk,
        AdapterFolderRole::Other => FolderRole::Other,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashMap};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::extract::{Query, State};
    use mc_mail::errors::MailError;
    use mc_mail::types::{
        FetchOptions, FetchResult, FolderInfo, FolderRole as AdapterFolderRole, MailFuture,
        MailProvider as MailProviderKind, MailSource, VerifyOutcome,
    };
    use mc_shared::api::CreateAccountInput;
    use mc_shared::domain::{Folder, FolderRole, MailProvider};
    use mc_shared::error::ApiErrorCode;
    use mc_store::crypto::SecretKey;
    use mc_store::db::Db;
    use mc_store::repos::{accounts, folders};
    use serde_json::{Value, json};

    use crate::app::test_support::{TEST_TOKEN, TestServer};
    use crate::auth::ApiToken;
    use crate::error::ApiError;
    use crate::state::AppState;

    use super::list_folders;

    fn state() -> AppState {
        let data_dir =
            std::env::temp_dir().join(format!("mc-server-folders-{}", uuid::Uuid::new_v4()));
        AppState::new(
            data_dir,
            Db::open_in_memory().expect("in-memory store"),
            ApiToken::new(TEST_TOKEN),
        )
    }

    fn imap_input() -> CreateAccountInput {
        CreateAccountInput {
            provider: MailProvider::Imap,
            label: "工作".to_owned(),
            email: "user@example.com".to_owned(),
            config: BTreeMap::from([("host".to_owned(), "imap.example.com".to_owned())]),
            secret: "hunter2-secret".to_owned(),
            send: None,
        }
    }

    fn seed(state: &AppState) -> String {
        let key = SecretKey::load_or_create(&state.data_dir).expect("secret key");
        state
            .db
            .transaction(|tx| accounts::create(tx, &key, &imap_input()))
            .expect("create account")
            .account
            .id
    }

    async fn call(state: &AppState, query: &[(&str, &str)]) -> Result<Value, ApiError> {
        let query: HashMap<String, String> = query
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect();
        let response = list_folders(State(state.clone()), Query(query)).await?;
        Ok(serde_json::to_value(response.0).expect("json body"))
    }

    struct FakeSource {
        calls: Arc<AtomicUsize>,
        folders: Result<Vec<FolderInfo>, MailError>,
    }

    impl MailSource for FakeSource {
        fn provider(&self) -> MailProviderKind {
            MailProviderKind::Imap
        }

        fn verify<'a>(&'a self) -> MailFuture<'a, VerifyOutcome> {
            Box::pin(async { Ok(VerifyOutcome::new("fake")) })
        }

        fn fetch<'a>(&'a self, _options: FetchOptions) -> MailFuture<'a, FetchResult> {
            Box::pin(async { Ok(FetchResult::default()) })
        }

        fn list_folders<'a>(&'a self) -> MailFuture<'a, Vec<FolderInfo>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let folders = self.folders.clone();
            Box::pin(async move { folders })
        }

        fn close<'a>(&'a self) -> MailFuture<'a, ()> {
            Box::pin(async { Ok(()) })
        }
    }

    #[tokio::test]
    async fn missing_and_empty_account_ids_are_invalid_input() {
        let state = state();
        let queries: [&[(&str, &str)]; 3] = [&[], &[("accountId", "")], &[("accountId", "  ")]];

        for query in queries {
            let error = call(&state, query).await.expect_err("400");
            assert_eq!(error.status().as_u16(), 400, "{query:?}");
            assert_eq!(error.code(), ApiErrorCode::InvalidInput, "{query:?}");
        }
    }

    #[tokio::test]
    async fn unknown_account_is_not_found() {
        let state = state();
        let error = call(&state, &[("accountId", "missing")])
            .await
            .expect_err("404");
        assert_eq!(error.status().as_u16(), 404);
        assert_eq!(error.code(), ApiErrorCode::NotFound);
    }

    #[tokio::test]
    async fn stored_snapshot_is_returned_sorted_with_roles() {
        let state = state();
        let account_id = seed(&state);
        let snapshot = vec![
            Folder {
                account_id: account_id.clone(),
                path: "INBOX".to_owned(),
                role: FolderRole::Inbox,
                unread: 3,
            },
            Folder {
                account_id: account_id.clone(),
                path: "Trash".to_owned(),
                role: FolderRole::Trash,
                unread: 0,
            },
        ];
        state
            .db
            .transaction(|tx| folders::replace(tx, &account_id, &snapshot))
            .expect("seed folders");

        let body = call(&state, &[("accountId", &account_id)])
            .await
            .expect("200");
        let items = body["items"].as_array().expect("items");
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["path"], json!("INBOX"));
        assert_eq!(items[0]["role"], json!("inbox"));
        assert_eq!(items[0]["unread"], json!(3));
        assert_eq!(items[0]["accountId"], json!(account_id));
        assert_eq!(items[1]["path"], json!("Trash"));
        assert_eq!(items[1]["role"], json!("trash"));
    }

    #[tokio::test]
    async fn an_empty_snapshot_is_fetched_once_and_persisted() {
        let state = state();
        let account_id = seed(&state);
        let calls = Arc::new(AtomicUsize::new(0));
        state.services.install_mail_source(
            account_id.clone(),
            Arc::new(FakeSource {
                calls: Arc::clone(&calls),
                folders: Ok(vec![
                    FolderInfo {
                        id: "INBOX".to_owned(),
                        name: "Inbox".to_owned(),
                        role: AdapterFolderRole::Inbox,
                        unread_count: 7,
                    },
                    FolderInfo {
                        id: "Archive".to_owned(),
                        name: "Archive".to_owned(),
                        role: AdapterFolderRole::Archive,
                        unread_count: 0,
                    },
                ]),
            }),
        );

        let body = call(&state, &[("accountId", &account_id)])
            .await
            .expect("200");
        let items = body["items"].as_array().expect("items");
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["path"], json!("Archive"));
        assert_eq!(items[1]["path"], json!("INBOX"));
        assert_eq!(items[1]["role"], json!("inbox"));
        assert_eq!(items[1]["unread"], json!(7));
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // The second request is served from the persisted snapshot; the adapter
        // is not consulted again.
        let again = call(&state, &[("accountId", &account_id)])
            .await
            .expect("200");
        assert_eq!(again, body);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn adapter_failures_map_to_the_contract_status_codes() {
        let state = state();
        let account_id = seed(&state);

        for (error, status) in [
            (MailError::auth("认证失败"), 401),
            (MailError::protocol("服务器返回错误"), 502),
        ] {
            state.services.install_mail_source(
                account_id.clone(),
                Arc::new(FakeSource {
                    calls: Arc::new(AtomicUsize::new(0)),
                    folders: Err(error),
                }),
            );
            let error = call(&state, &[("accountId", &account_id)])
                .await
                .expect_err("adapter error");
            assert_eq!(error.status().as_u16(), status);
        }
    }

    #[tokio::test]
    async fn the_router_serves_the_frozen_error_envelope() {
        let server = TestServer::start().await;

        let missing = server
            .call("GET", "/api/folders", Some(TEST_TOKEN), None)
            .await;
        assert_eq!(missing.status, 400);
        assert_eq!(missing.json()["error"]["code"], "invalid_input");

        let empty = server
            .call("GET", "/api/folders?accountId=", Some(TEST_TOKEN), None)
            .await;
        assert_eq!(empty.status, 400);
        assert_eq!(empty.json()["error"]["code"], "invalid_input");

        let unknown = server
            .call(
                "GET",
                "/api/folders?accountId=missing",
                Some(TEST_TOKEN),
                None,
            )
            .await;
        assert_eq!(unknown.status, 404);
        assert_eq!(unknown.json()["error"]["code"], "not_found");
    }
}
