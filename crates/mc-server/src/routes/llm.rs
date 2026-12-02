//! LLM provider configuration endpoints (API contract §4.4, AC-M1-15).
//!
//! A configuration is persisted through the settings store seam, because the
//! Rust schema has no dedicated provider table and settings is the one generic
//! key/value store (each write appends its `change_log` row, AC-M1-21):
//!
//! * [`CONFIGS_KEY`] holds the JSON array of [`LlmConfig`] records in creation
//!   order — the public projection, with no key material;
//! * [`SECRET_PREFIX`]`<config id>` holds one API key as an AES-256-GCM
//!   ciphertext string (`v1:<nonce>:<tag>:<ciphertext>`), sealed with the same
//!   `0600` master key as mailbox credentials. The record's `apiKeyRef` points at
//!   that settings key, which is what the extraction lane resolves when it needs
//!   to call a provider.
//!
//! Properties the contract pins:
//!
//! * the API key is **write-only**: [`LlmConfigView`] carries `hasKey`, no
//!   response type carries the key, and a blank/absent `apiKey` stores nothing;
//! * every call creates a **new** configuration (there is no PATCH; changing a
//!   provider means delete + create);
//! * the first configuration becomes the default automatically, and
//!   `isDefault:true` clears every other default;
//! * the stored request timeout is fixed at [`FIXED_TIMEOUT_MS`] (it is not an
//!   input field);
//! * `POST /api/llm/test` uses a supplied key for exactly one probe and never
//!   persists it; provider/auth/timeout failures come back as `ok:false` data
//!   with HTTP 200, and only a malformed body is a 400.

use std::path::Path;

use axum::extract::{Path as UrlPath, State, rejection::JsonRejection};
use axum::http::StatusCode;
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use uuid::Uuid;

use mc_llm::{endpoint::parse_provider_url, port::LlmPort};
use mc_shared::api::{LlmConfigInput, LlmConfigView, LlmTestInput, LlmTestResponse};
use mc_shared::domain::LlmConfig;
use mc_shared::error::ApiErrorCode;
use mc_store::crypto::{CryptoError, SecretKey};
use mc_store::db::{Db, Result as StoreResult, StoreError};
use mc_store::repos::settings;

use crate::error::ApiError;
use crate::state::AppState;

/// Settings key holding the persisted configuration array (creation order).
pub const CONFIGS_KEY: &str = "llm.configs";

/// Prefix of the settings key holding one configuration's encrypted API key.
pub const SECRET_PREFIX: &str = "llm.secret.";

/// Request timeout stored with every configuration (§4.4: fixed, not an input).
const FIXED_TIMEOUT_MS: u64 = 60_000;

/// Sampling temperature when the request omits one.
const DEFAULT_TEMPERATURE: f64 = 0.2;

/// Response token cap when the request omits one.
const DEFAULT_MAX_TOKENS: u32 = 2048;

/// LLM sub-router.
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/llm/test", post(test_connection))
        .route("/api/llm/configs", get(list_configs).post(create_config))
        .route("/api/llm/configs/{id}/default", post(set_default))
        .route("/api/llm/configs/{id}", delete(delete_config))
}

/// `GET /api/llm/configs` body.
#[derive(Debug, Serialize)]
struct ConfigListBody {
    items: Vec<LlmConfigView>,
}

/// `POST /api/llm/configs` body.
#[derive(Debug, Serialize)]
struct ConfigBody {
    config: LlmConfigView,
}

/// `{ok:true}` response used by the default/delete endpoints.
#[derive(Debug, Serialize)]
struct OkBody {
    ok: bool,
}

/// A stored configuration plus whether its secret row still holds ciphertext.
struct StoredConfig {
    config: LlmConfig,
    has_key: bool,
}

impl StoredConfig {
    /// The wire projection; it never carries the key itself.
    fn view(&self) -> LlmConfigView {
        LlmConfigView {
            id: self.config.id.clone(),
            label: self.config.label.clone(),
            protocol: self.config.protocol,
            base_url: public_base_url(&self.config.base_url).to_owned(),
            model: self.config.model.clone(),
            has_key: self.has_key,
            is_default: self.config.is_default,
        }
    }
}

fn internal_error() -> ApiError {
    ApiError::new(ApiErrorCode::Internal, "服务端内部错误")
}

fn invalid_input(message: &str) -> ApiError {
    ApiError::new(ApiErrorCode::InvalidInput, message)
}

fn parse_configs(value: Value) -> StoreResult<Vec<LlmConfig>> {
    serde_json::from_value(value)
        .map_err(|_| StoreError::Data("the stored LLM configuration is invalid".to_owned()))
}

fn provider_input<T: DeserializeOwned>(
    input: Result<Json<T>, JsonRejection>,
) -> Result<T, ApiError> {
    // Deserialisation diagnostics may embed an invalid field value.
    input
        .map(|Json(value)| value)
        .map_err(|_| invalid_input("请求体不合法"))
}

fn require_base_url(input: &str) -> Result<&str, ApiError> {
    let input = input.trim();
    parse_provider_url(input).map_err(|error| invalid_input(&error.to_string()))?;
    Ok(input)
}

fn require_saved_endpoint(config: &LlmConfig) -> Result<(), ApiError> {
    parse_provider_url(&config.base_url).map_err(|_| {
        invalid_input(
            "此模型配置的 baseUrl 不可用，请删除并使用不含凭据的地址和单独的 API Key 重新添加",
        )
    })?;
    Ok(())
}

fn public_base_url(input: &str) -> &str {
    if parse_provider_url(input).is_ok() {
        input
    } else {
        ""
    }
}

fn clear_invalid_endpoints(configs: &mut [LlmConfig]) {
    for config in configs {
        if public_base_url(&config.base_url).is_empty() {
            config.base_url.clear();
        }
    }
}

/// Projects only known provider fields and withholds unsafe historical URLs.
/// A malformed legacy payload has no safe public representation.
pub(super) fn public_config_changes(payload: &str) -> String {
    let Ok(mut configs) = serde_json::from_str::<Vec<LlmConfig>>(payload) else {
        return "null".to_owned();
    };
    clear_invalid_endpoints(&mut configs);
    serde_json::to_string(&configs).unwrap_or_else(|_| "null".to_owned())
}

/// The settings key holding one configuration's ciphertext.
fn secret_key(id: &str) -> String {
    format!("{SECRET_PREFIX}{id}")
}

/// Reads the array and resolves `has_key` in one read lock.
///
/// The closure form exists because `rusqlite::Connection` is not a direct
/// dependency of this crate: store calls happen inside the `Db` closure, where
/// the type is inferred, instead of being named in a helper signature.
fn read_configs<T>(
    db: &Db,
    inspect: impl FnOnce(&mut Vec<StoredConfig>) -> StoreResult<T>,
) -> StoreResult<T> {
    db.read(|conn| {
        let Some(value) = settings::get(conn, CONFIGS_KEY)? else {
            return inspect(&mut Vec::new());
        };
        let mut stored = Vec::new();
        for config in parse_configs(value)? {
            let Some(reference) = config.api_key_ref.as_deref() else {
                stored.push(StoredConfig {
                    config,
                    has_key: false,
                });
                continue;
            };
            let has_key = matches!(
                settings::get(conn, reference)?,
                Some(Value::String(cipher)) if !cipher.is_empty()
            );
            stored.push(StoredConfig { config, has_key });
        }
        inspect(&mut stored)
    })
}

/// Runs one read-modify-write over the configuration array.
///
/// `mutate` returns `None` when the request changes nothing (that answer is a
/// 404 for an unknown id), or the handler value plus the secret settings writes
/// the operation needs. Skipping the write on `None` keeps a rejected request
/// from appending a `change_log` row; when it does write, secrets and array
/// commit together in one transaction.
fn write_configs<T>(
    db: &Db,
    mutate: impl FnOnce(&mut Vec<LlmConfig>) -> Result<Option<(T, Vec<(String, Value)>)>, ApiError>,
) -> Result<Option<T>, ApiError> {
    db.transaction(|tx| {
        let mut configs = match settings::get(tx, CONFIGS_KEY)? {
            Some(value) => parse_configs(value)?,
            None => Vec::new(),
        };
        let (answer, secrets) = match mutate(&mut configs) {
            Ok(Some(mutation)) => mutation,
            Ok(None) => return Ok(Ok(None)),
            Err(error) => return Ok(Err(error)),
        };
        clear_invalid_endpoints(&mut configs);
        for (key, secret) in secrets {
            settings::set(tx, &key, &secret)?;
        }
        let value = serde_json::to_value(&configs).map_err(|error| {
            StoreError::Data(format!("LLM configuration cannot be serialised: {error}"))
        })?;
        settings::set(tx, CONFIGS_KEY, &value)?;
        Ok(Ok(Some(answer)))
    })?
}

pub(crate) fn default_port(state: &AppState) -> Result<Option<LlmPort>, ApiError> {
    if let Some(port) = state.services.service::<LlmPort>(crate::state::LLM_SLOT) {
        return Ok(Some(port.as_ref().clone()));
    }
    let selected = state
        .db
        .read(|conn| {
            let Some(configs) = settings::get(conn, CONFIGS_KEY)? else {
                return Ok(None);
            };
            let Some(config) = parse_configs(configs)?
                .into_iter()
                .min_by_key(|config| !config.is_default)
            else {
                return Ok(None);
            };
            let ciphertext = match config.api_key_ref.as_deref() {
                Some(reference) => match settings::get(conn, reference)? {
                    Some(Value::String(value)) if !value.is_empty() => Some(value),
                    _ => return Err(StoreError::Data("default LLM key is missing".into())),
                },
                None => None,
            };
            Ok(Some((config, ciphertext)))
        })
        .map_err(|_| internal_error())?;
    let Some((config, ciphertext)) = selected else {
        return Ok(None);
    };
    require_saved_endpoint(&config)?;
    let api_key = match ciphertext {
        Some(ciphertext) => Some(
            load_master_key(&state.data_dir)?
                .decrypt(&ciphertext)
                .map_err(|_| internal_error())?,
        ),
        None => None,
    };
    LlmPort::new(config, api_key.as_deref())
        .map(Some)
        .map_err(|_| internal_error())
}

fn load_master_key(data_dir: &Path) -> Result<SecretKey, ApiError> {
    SecretKey::load_or_create(data_dir).map_err(|error: CryptoError| {
        tracing::error!(%error, "could not load the master key for the LLM configuration");
        internal_error()
    })
}

/// Seals one non-blank API key; `None` when the request sent no key.
fn seal_key(data_dir: &Path, api_key: Option<&str>) -> Result<Option<String>, ApiError> {
    let Some(api_key) = api_key.map(str::trim).filter(|key| !key.is_empty()) else {
        return Ok(None);
    };
    let master = load_master_key(data_dir)?;
    master.encrypt(api_key).map(Some).map_err(|error| {
        tracing::error!(%error, "could not encrypt the LLM API key");
        internal_error()
    })
}

async fn list_configs(State(state): State<AppState>) -> Result<Json<ConfigListBody>, ApiError> {
    let items = read_configs(&state.db, |stored| {
        // §4.4: default first, then creation order (the array order is stable).
        stored.sort_by_key(|stored| std::cmp::Reverse(stored.config.is_default));
        Ok(stored.iter().map(StoredConfig::view).collect::<Vec<_>>())
    })?;
    Ok(Json(ConfigListBody { items }))
}

async fn create_config(
    State(state): State<AppState>,
    input: Result<Json<LlmConfigInput>, JsonRejection>,
) -> Result<(StatusCode, Json<ConfigBody>), ApiError> {
    let input = provider_input(input)?;
    let base_url = require_base_url(&input.base_url)?;
    let model = input.model.trim();
    if model.is_empty() {
        return Err(invalid_input("model 必填"));
    }
    let cipher = seal_key(&state.data_dir, input.api_key.as_deref())?;
    let id = Uuid::new_v4().to_string();
    let reference = cipher.as_ref().map(|_| secret_key(&id));

    let created = write_configs(&state.db, |configs| {
        let is_default = input.is_default.unwrap_or(configs.is_empty());
        if is_default {
            for existing in configs.iter_mut() {
                existing.is_default = false;
            }
        }
        configs.push(LlmConfig {
            id: id.clone(),
            label: input.label.trim().to_owned(),
            protocol: input.protocol,
            base_url: base_url.to_owned(),
            model: model.to_owned(),
            api_key_ref: reference.clone(),
            temperature: input.temperature.unwrap_or(DEFAULT_TEMPERATURE),
            max_tokens: input.max_tokens.unwrap_or(DEFAULT_MAX_TOKENS),
            timeout_ms: FIXED_TIMEOUT_MS,
            is_default,
        });
        let secrets = match (&reference, &cipher) {
            (Some(reference), Some(cipher)) => {
                vec![(reference.clone(), Value::String(cipher.clone()))]
            }
            _ => Vec::new(),
        };
        Ok(Some((id.clone(), secrets)))
    })?;
    let Some(created) = created else {
        return Err(internal_error());
    };

    let config = read_configs(&state.db, |stored| {
        stored
            .iter()
            .find(|stored| stored.config.id == created)
            .map(StoredConfig::view)
            .ok_or_else(|| StoreError::Data("the created LLM configuration disappeared".to_owned()))
    })?;
    Ok((StatusCode::CREATED, Json(ConfigBody { config })))
}

async fn set_default(
    State(state): State<AppState>,
    UrlPath(id): UrlPath<String>,
) -> Result<Json<OkBody>, ApiError> {
    let found = write_configs(&state.db, |configs| {
        let Some(selected) = configs.iter().find(|config| config.id == id) else {
            return Ok(None);
        };
        require_saved_endpoint(selected)?;
        for config in configs.iter_mut() {
            config.is_default = config.id == id;
        }
        Ok(Some(((), Vec::new())))
    })?;
    if found.is_none() {
        return Err(ApiError::new(ApiErrorCode::NotFound, "配置不存在"));
    }
    Ok(Json(OkBody { ok: true }))
}

async fn delete_config(
    State(state): State<AppState>,
    UrlPath(id): UrlPath<String>,
) -> Result<Json<OkBody>, ApiError> {
    let removed = write_configs(&state.db, |configs| {
        let Some(index) = configs.iter().position(|config| config.id == id) else {
            return Ok(None);
        };
        let removed = configs.remove(index);
        let secrets = match removed.api_key_ref {
            // Overwrite the ciphertext: a deleted configuration must not leave
            // usable secret material behind (settings has no delete verb).
            Some(reference) => vec![(reference, Value::Null)],
            None => Vec::new(),
        };
        Ok(Some(((), secrets)))
    })?;
    if removed.is_none() {
        return Err(ApiError::new(ApiErrorCode::NotFound, "配置不存在"));
    }
    Ok(Json(OkBody { ok: true }))
}

async fn test_connection(
    input: Result<Json<LlmTestInput>, JsonRejection>,
) -> Result<Json<LlmTestResponse>, ApiError> {
    let input = provider_input(input)?;
    let base_url = require_base_url(&input.base_url)?;
    let model = input.model.trim();
    if model.is_empty() {
        return Err(invalid_input("model 必填"));
    }
    let api_key = input
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|key| !key.is_empty());
    let config = LlmConfig {
        id: String::new(),
        label: String::new(),
        protocol: input.protocol,
        base_url: base_url.to_owned(),
        model: model.to_owned(),
        api_key_ref: None,
        temperature: DEFAULT_TEMPERATURE,
        max_tokens: DEFAULT_MAX_TOKENS,
        timeout_ms: FIXED_TIMEOUT_MS,
        is_default: false,
    };
    // A provider failure is data (§4.4), so a port that cannot even be built is
    // reported the same way instead of turning into a 502.
    let response = match LlmPort::new(config, api_key) {
        Ok(port) => port.ping().await,
        Err(error) => LlmTestResponse {
            ok: false,
            latency_ms: 0,
            detail: format!("[{}] {}", error.code.as_str(), error.message),
        },
    };
    Ok(Json(response))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;
    use tokio::task::JoinHandle;

    use super::*;
    use crate::app::test_support::TEST_TOKEN;
    use crate::auth::ApiToken;

    mod endpoint_security;

    struct TestResponse {
        status: u16,
        body: String,
    }

    impl TestResponse {
        fn json(&self) -> serde_json::Value {
            serde_json::from_str(&self.body).expect("JSON response")
        }
    }

    /// A real listener on an ephemeral port serving the real router for one
    /// hand-built state, so a test can inspect the store behind it.
    struct TestServer {
        address: String,
        state: AppState,
        handle: JoinHandle<()>,
        data_dir: PathBuf,
    }

    impl TestServer {
        async fn start() -> Self {
            let data_dir = std::env::temp_dir().join(format!("mc-llm-route-{}", Uuid::new_v4()));
            let db = Db::open_in_memory().expect("in-memory store");
            let state = AppState::new(data_dir.clone(), db, ApiToken::new(TEST_TOKEN));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind ephemeral port");
            let address = listener.local_addr().expect("listener address").to_string();
            let router = crate::app::router(state.clone());
            let handle = tokio::spawn(async move {
                let _ = axum::serve(listener, router).await;
            });
            Self {
                address,
                state,
                handle,
                data_dir,
            }
        }

        fn db(&self) -> &Db {
            &self.state.db
        }

        fn data_dir(&self) -> &Path {
            &self.data_dir
        }

        async fn call(&self, method: &str, path: &str, body: Option<&str>) -> TestResponse {
            let mut stream = TcpStream::connect(&self.address).await.expect("connect");
            let body = body.unwrap_or("");
            let content_type = if body.is_empty() {
                ""
            } else {
                "Content-Type: application/json\r\n"
            };
            let request = format!(
                "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\
                 Authorization: Bearer {TEST_TOKEN}\r\n{content_type}\
                 Content-Length: {length}\r\n\r\n{body}",
                length = body.len()
            );
            stream.write_all(request.as_bytes()).await.expect("write");
            let mut raw = Vec::new();
            stream.read_to_end(&mut raw).await.expect("read");
            let text = String::from_utf8(raw).expect("UTF-8 response");
            let (head, body) = text.split_once("\r\n\r\n").expect("response head");
            let status = head
                .split_whitespace()
                .nth(1)
                .and_then(|value| value.parse().ok())
                .expect("status code");
            TestResponse {
                status,
                body: body.to_owned(),
            }
        }
    }

    impl Drop for TestServer {
        fn drop(&mut self) {
            self.handle.abort();
            let _ = std::fs::remove_dir_all(&self.data_dir);
        }
    }

    fn input(api_key: Option<&str>) -> serde_json::Value {
        serde_json::json!({
            "label": "DeepSeek",
            "protocol": "openai-compatible",
            "baseUrl": "https://api.deepseek.com/v1",
            "model": "deepseek-chat",
            "apiKey": api_key,
        })
    }

    #[test]
    fn the_secret_key_name_is_derived_from_the_config_id() {
        assert_eq!(secret_key("abc"), "llm.secret.abc");
        assert!(secret_key("abc").starts_with(SECRET_PREFIX));
    }

    #[tokio::test]
    async fn an_empty_store_lists_no_configurations() {
        let server = TestServer::start().await;
        let response = server.call("GET", "/api/llm/configs", None).await;

        assert_eq!(response.status, 200);
        assert_eq!(response.json(), serde_json::json!({ "items": [] }));
    }

    #[tokio::test]
    async fn create_requires_base_url_and_model() {
        let server = TestServer::start().await;
        for body in [
            serde_json::json!({"label":"x","protocol":"openai-compatible","baseUrl":"","model":"m"}),
            serde_json::json!({"label":"x","protocol":"openai-compatible","baseUrl":"https://x","model":"  "}),
            serde_json::json!({"label":"x","protocol":"openai-compatible","model":"m"}),
            serde_json::json!({"label":"x","protocol":"openai-compatible","baseUrl":"https://x"}),
        ] {
            let response = server
                .call("POST", "/api/llm/configs", Some(&body.to_string()))
                .await;
            assert_eq!(response.status, 400, "{body}");
            assert_eq!(response.json()["error"]["code"], "invalid_input", "{body}");
        }
    }

    #[tokio::test]
    async fn the_first_configuration_becomes_the_default_and_the_key_is_hidden() {
        let server = TestServer::start().await;
        let response = server
            .call(
                "POST",
                "/api/llm/configs",
                Some(&input(Some("sk-live-secret")).to_string()),
            )
            .await;

        assert_eq!(response.status, 201);
        let body = response.json();
        assert_eq!(body["config"]["isDefault"], serde_json::json!(true));
        assert_eq!(body["config"]["hasKey"], serde_json::json!(true));
        assert_eq!(
            body["config"]["protocol"],
            serde_json::json!("openai-compatible")
        );
        assert!(
            !response.body.contains("sk-live-secret"),
            "the key must never be echoed: {}",
            response.body
        );

        // At rest: the public record carries only a reference; the reference
        // holds an AES-256-GCM envelope that decrypts back to the key.
        let stored = server
            .db()
            .read(|conn| settings::get(conn, CONFIGS_KEY))
            .expect("stored configs")
            .expect("configs row");
        let reference = stored[0]["apiKeyRef"]
            .as_str()
            .expect("api key ref")
            .to_owned();
        assert!(reference.starts_with(SECRET_PREFIX));
        let cipher = server
            .db()
            .read(|conn| settings::get(conn, &reference))
            .expect("secret row")
            .and_then(|value| value.as_str().map(str::to_owned))
            .expect("ciphertext");
        assert!(cipher.starts_with("v1:"), "encrypted envelope: {cipher}");
        let master = SecretKey::load_or_create(server.data_dir()).expect("master key");
        assert_eq!(master.decrypt(&cipher).expect("decrypts"), "sk-live-secret");

        let listed = server.call("GET", "/api/llm/configs", None).await;
        assert_eq!(listed.status, 200);
        assert!(!listed.body.contains("sk-live-secret"));
        assert_eq!(listed.json()["items"].as_array().expect("items").len(), 1);
    }

    #[tokio::test]
    async fn a_blank_key_stores_nothing_and_the_second_config_is_not_default() {
        let server = TestServer::start().await;
        let first = server
            .call(
                "POST",
                "/api/llm/configs",
                Some(&input(Some("sk-first")).to_string()),
            )
            .await;
        assert_eq!(first.status, 201);

        let second = server
            .call(
                "POST",
                "/api/llm/configs",
                Some(&input(Some("   ")).to_string()),
            )
            .await;
        assert_eq!(second.status, 201);
        assert_eq!(
            second.json()["config"]["isDefault"],
            serde_json::json!(false)
        );
        assert_eq!(
            second.json()["config"]["hasKey"],
            serde_json::json!(false),
            "a blank key stores no ciphertext"
        );

        let listed = server.call("GET", "/api/llm/configs", None).await;
        let items = listed.json()["items"].as_array().expect("items").clone();
        assert_eq!(items.len(), 2);
        assert_eq!(
            items[0]["isDefault"],
            serde_json::json!(true),
            "default first"
        );
        assert_eq!(items[1]["isDefault"], serde_json::json!(false));
        assert_eq!(
            items[1]["id"],
            second.json()["config"]["id"],
            "creation order within the same default state"
        );
    }

    #[tokio::test]
    async fn creating_a_config_as_default_clears_the_previous_default() {
        let server = TestServer::start().await;
        server
            .call(
                "POST",
                "/api/llm/configs",
                Some(&input(Some("sk-first")).to_string()),
            )
            .await;
        let mut body = input(None);
        body["isDefault"] = serde_json::json!(true);
        let created = server
            .call("POST", "/api/llm/configs", Some(&body.to_string()))
            .await;

        assert_eq!(created.status, 201);
        assert_eq!(
            created.json()["config"]["isDefault"],
            serde_json::json!(true)
        );

        let listed = server.call("GET", "/api/llm/configs", None).await;
        let items = listed.json()["items"].as_array().expect("items").clone();
        assert_eq!(items[0]["id"], created.json()["config"]["id"]);
        let defaults = items
            .iter()
            .filter(|item| item["isDefault"].as_bool() == Some(true))
            .count();
        assert_eq!(defaults, 1, "exactly one default");
    }

    #[tokio::test]
    async fn setting_a_default_moves_the_flag_or_is_a_404() {
        let server = TestServer::start().await;
        let first = server
            .call("POST", "/api/llm/configs", Some(&input(None).to_string()))
            .await;
        let second = server
            .call("POST", "/api/llm/configs", Some(&input(None).to_string()))
            .await;
        let second_id = second.json()["config"]["id"]
            .as_str()
            .expect("id")
            .to_owned();

        let response = server
            .call(
                "POST",
                &format!("/api/llm/configs/{second_id}/default"),
                None,
            )
            .await;
        assert_eq!(response.status, 200);
        assert_eq!(response.json(), serde_json::json!({ "ok": true }));

        let listed = server.call("GET", "/api/llm/configs", None).await;
        assert_eq!(listed.json()["items"][0]["id"], second_id);

        let missing = server
            .call("POST", "/api/llm/configs/not-a-config/default", None)
            .await;
        assert_eq!(missing.status, 404);
        assert_eq!(missing.json()["error"]["code"], "not_found");

        assert_ne!(
            first.json()["config"]["id"],
            second_id,
            "two distinct configurations"
        );
    }

    #[tokio::test]
    async fn deleting_a_configuration_removes_its_secret_and_answers_404_when_unknown() {
        let server = TestServer::start().await;
        let created = server
            .call(
                "POST",
                "/api/llm/configs",
                Some(&input(Some("sk-delete-me")).to_string()),
            )
            .await;
        let id = created.json()["config"]["id"]
            .as_str()
            .expect("id")
            .to_owned();
        let reference = server
            .db()
            .read(|conn| settings::get(conn, CONFIGS_KEY))
            .expect("configs")
            .expect("row")[0]["apiKeyRef"]
            .as_str()
            .expect("ref")
            .to_owned();

        let deleted = server
            .call("DELETE", &format!("/api/llm/configs/{id}"), None)
            .await;
        assert_eq!(deleted.status, 200);
        assert_eq!(deleted.json(), serde_json::json!({ "ok": true }));

        let listed = server.call("GET", "/api/llm/configs", None).await;
        assert_eq!(listed.json()["items"], serde_json::json!([]));
        let scrubbed = server
            .db()
            .read(|conn| settings::get(conn, &reference))
            .expect("secret row");
        assert!(
            !matches!(&scrubbed, Some(Value::String(cipher)) if !cipher.is_empty()),
            "the ciphertext is overwritten on delete"
        );

        let missing = server
            .call("DELETE", &format!("/api/llm/configs/{id}"), None)
            .await;
        assert_eq!(missing.status, 404);
        assert_eq!(missing.json()["error"]["code"], "not_found");
    }

    #[tokio::test]
    async fn the_probe_reports_provider_failures_as_data_and_rejects_bad_bodies() {
        let server = TestServer::start().await;

        // The native Anthropic protocol is not implemented by the port: that is
        // a provider-level failure, so 200 with ok:false (never a 502).
        let anthropic = serde_json::json!({
            "protocol": "anthropic-messages",
            "baseUrl": "https://api.anthropic.com",
            "model": "claude-sonnet-4",
            "apiKey": "sk-ant-secret"
        });
        let response = server
            .call("POST", "/api/llm/test", Some(&anthropic.to_string()))
            .await;
        assert_eq!(response.status, 200);
        assert_eq!(response.json()["ok"], serde_json::json!(false));
        assert!(
            !response.body.contains("sk-ant-secret"),
            "the probe must not echo the key: {}",
            response.body
        );

        // An unreachable gateway is a connection failure, reported as data.
        let unreachable = serde_json::json!({
            "protocol": "openai-compatible",
            "baseUrl": "http://127.0.0.1:1",
            "model": "any",
            "apiKey": "sk-never-echoed"
        });
        let response = server
            .call("POST", "/api/llm/test", Some(&unreachable.to_string()))
            .await;
        assert_eq!(response.status, 200);
        let body = response.json();
        assert_eq!(body["ok"], serde_json::json!(false));
        assert!(body["latencyMs"].is_u64());
        assert!(
            body["detail"]
                .as_str()
                .is_some_and(|detail| !detail.is_empty()),
            "a provider failure explains itself"
        );
        assert!(!response.body.contains("sk-never-echoed"));

        // Only a malformed request is a 400.
        let invalid = serde_json::json!({"protocol": "openai-compatible", "baseUrl": ""});
        let response = server
            .call("POST", "/api/llm/test", Some(&invalid.to_string()))
            .await;
        assert_eq!(response.status, 400);
        assert_eq!(response.json()["error"]["code"], "invalid_input");
    }

    #[tokio::test]
    async fn configuration_routes_require_the_bearer_token() {
        let server = TestServer::start().await;
        let mut stream = TcpStream::connect(&server.address).await.expect("connect");
        stream
            .write_all(b"GET /api/llm/configs HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
            .await
            .expect("write");
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).await.expect("read");
        let text = String::from_utf8(raw).expect("UTF-8");
        assert!(
            text.starts_with("HTTP/1.1 401"),
            "missing token must be 401: {text}"
        );
    }
}
