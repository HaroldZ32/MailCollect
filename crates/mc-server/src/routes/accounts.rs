//! Account configuration endpoints (API contract §4, rows 8–15).
//!
//! Secrets never leave the process: the inbound password/token is decrypted
//! only for a connection probe, `config` is never returned, and the response
//! projection is the shared [`AccountView`]. Validation mirrors §4.2 (plaintext
//! credentials in `config`, EWS/Graph required settings, SMTP pairing, length
//! caps) and every failure is the frozen error envelope.
//!
//! The adapter factory lives here until a shared one lands: `Services` already
//! carries the registry, and routes prefer an installed adapter over building a
//! throwaway one. EWS uses the mailbox adapter's connection-bound HTTPS transport.

mod graph;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use serde::Serialize;

use mc_mail::account::{MailAccount, Secret};
use mc_mail::autodiscover::{
    self, AutodiscoverOptions, AutodiscoverRequest, AutodiscoverTransport, HttpTextRequest,
    HttpTextResponse, parse_ews_url,
};
use mc_mail::errors::{MailError, redact};
use mc_mail::ews::{EwsHttpsTransport, EwsSource};
use mc_mail::graph::{GraphHttp, HttpMethod, HttpRequest, ReqwestHttp};
use mc_mail::imap::ImapSource;
use mc_mail::pop3::Pop3Source;
use mc_mail::smtp::SmtpClient;
use mc_mail::types::{
    DeviceCodeCallback, MailFuture, MailProvider as MailProviderKind, MailSource,
};
use mc_shared::api::{
    AccountSendInput, AccountView, AutodiscoverKind, AutodiscoverResponse, CreateAccountInput,
    DiscoverAccountInput, DiscoverAccountResponse, UpdateAccountInput, VerifyAccountResponse,
};
use mc_shared::domain::{
    ACCOUNT_DISPLAY_NAME_MAX_LENGTH, ACCOUNT_SIGNATURE_MAX_LENGTH, Account, AccountSendConfig,
    MailAuthMode, MailProvider,
};
use mc_shared::error::ApiErrorCode;
use mc_shared::events::{
    AccountSyncEventData, DeviceCodeEventData, DeviceLoginEventData, ServerEvent,
};
use mc_store::crypto::SecretKey;
use mc_store::repos::accounts;

use crate::error::{ApiError, ApiJson};
use crate::state::AppState;

/// Service-slot name of the cached account secret key.
const ACCOUNT_KEY_SLOT: &str = "accounts.secret-key";

/// `config` keys that would smuggle a plaintext credential (lower-cased match).
const PLAINTEXT_CREDENTIAL_KEYS: [&str; 9] = [
    "password",
    "passwd",
    "pwd",
    "smtppassword",
    "ewspassword",
    "secret",
    "clientsecret",
    "refreshtoken",
    "accesstoken",
];

/// HTTP account view with explicit nulls for unset transport and identity fields.
/// The shared view omits empty fields; the corresponding `Some(())` emits null.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct WireAccountView {
    #[serde(flatten)]
    account: AccountView,
    #[serde(skip_serializing_if = "Option::is_none")]
    send: Option<()>,
    #[serde(skip_serializing_if = "Option::is_none")]
    signature: Option<()>,
    #[serde(skip_serializing_if = "Option::is_none")]
    display_name: Option<()>,
}

impl From<AccountView> for WireAccountView {
    fn from(account: AccountView) -> Self {
        Self {
            send: account.send.is_none().then_some(()),
            signature: account.signature.is_none().then_some(()),
            display_name: account.display_name.is_none().then_some(()),
            account,
        }
    }
}

/// `POST /api/accounts` / `PATCH /api/accounts/:id` envelope.
#[derive(Debug, Serialize)]
struct AccountResponse {
    account: WireAccountView,
}

/// `GET /api/accounts` envelope.
#[derive(Debug, Serialize)]
struct AccountListResponse {
    items: Vec<WireAccountView>,
}

/// `{ok:true}` success shapes (delete, login).
#[derive(Debug, Serialize)]
struct OkResponse {
    ok: bool,
}

/// Account sub-router.
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/accounts", get(list_accounts).post(create_account))
        .route("/api/accounts/discover", post(discover_account))
        .route(
            "/api/accounts/{id}",
            patch(update_account).delete(delete_account),
        )
        .route(
            "/api/accounts/{id}/autodiscover",
            post(autodiscover_account),
        )
        .route("/api/accounts/{id}/verify", post(verify_account))
        .route("/api/accounts/{id}/login", post(login_account))
}

/* --------------------------------- handlers -------------------------------- */

async fn list_accounts(
    State(state): State<AppState>,
) -> Result<Json<AccountListResponse>, ApiError> {
    let records = state.db.read(accounts::list)?;
    Ok(Json(AccountListResponse {
        items: records
            .iter()
            .map(|record| {
                let mut view = accounts::view(record);
                state.sync_activity.update_view(&mut view);
                view.into()
            })
            .collect(),
    }))
}

async fn create_account(
    State(state): State<AppState>,
    ApiJson(mut input): ApiJson<CreateAccountInput>,
) -> Result<Response, ApiError> {
    clean_signature_config(Some(&mut input.config), input.send.as_mut())?;
    validate_create(&input)?;
    let _lifecycle = state.services.lock_mail_lifecycle();
    let key = secret_key(&state)?;
    let record = state
        .db
        .transaction(|tx| accounts::create(tx, &key, &input))?;
    // A replaced account never reuses an adapter built from older settings.
    let _ = state.services.remove_mail_source(&record.account.id);
    state.sync_activity.register(&record.account.id);
    publish_receive_change(&state, &record.account.id);
    Ok((
        StatusCode::CREATED,
        Json(AccountResponse {
            account: accounts::view(&record).into(),
        }),
    )
        .into_response())
}

async fn update_account(
    State(state): State<AppState>,
    Path(id): Path<String>,
    ApiJson(mut input): ApiJson<UpdateAccountInput>,
) -> Result<Json<AccountResponse>, ApiError> {
    let _folders = state.services.lock_folders(&id).await;
    let _lifecycle = state.services.lock_mail_lifecycle();
    let existing = state
        .db
        .read(|conn| accounts::get(conn, &id))?
        .ok_or_else(|| ApiError::new(ApiErrorCode::NotFound, "账号不存在"))?;
    clean_signature_config(input.config.as_mut(), input.send.as_mut())?;
    if let Some(config) = input.config.as_mut()
        && !config.contains_key(mc_shared::compose::SIGNATURE_HTML_KEY)
        && let Some(previous) = existing
            .account
            .config
            .get(mc_shared::compose::SIGNATURE_HTML_KEY)
    {
        config.insert(
            mc_shared::compose::SIGNATURE_HTML_KEY.to_owned(),
            previous.clone(),
        );
    }
    validate_update(&existing.account, &input)?;
    let key = secret_key(&state)?;
    let record = state.db.transaction(|tx| {
        let record = accounts::update(tx, &key, &id, &input)?;
        let changed = record.account.config != existing.account.config
            || record.account.enabled != existing.account.enabled
            || input.secret.is_some();
        if changed && mc_store::repos::folders::pending(tx, &id)? {
            return Err(mc_store::db::StoreError::Conflict(
                "目录操作等待核对，请先同步文件夹".into(),
            ));
        }
        if changed && record.account.provider == MailProvider::Graph {
            graph::revoke(&state, &id)?;
        }
        Ok(record)
    })?;
    if record.account.provider != MailProvider::Graph {
        state.services.remove_mail_source(&id);
    }
    if record.account.enabled != existing.account.enabled
        || record.account.config != existing.account.config
        || input.secret.is_some()
    {
        invalidate_receive(&state, &id);
    }
    Ok(Json(AccountResponse {
        account: accounts::view(&record).into(),
    }))
}

async fn delete_account(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<OkResponse>, ApiError> {
    let _folders = state.services.lock_folders(&id).await;
    let _lifecycle = state.services.lock_mail_lifecycle();
    let deleted = state.db.transaction(|tx| {
        let existing = accounts::get(tx, &id)?;
        let deleted = accounts::delete(tx, &id)?;
        if deleted && existing.is_some_and(|record| record.account.provider == MailProvider::Graph)
        {
            graph::revoke(&state, &id)?;
        }
        Ok(deleted)
    })?;
    if !deleted {
        return Err(ApiError::new(ApiErrorCode::NotFound, "账号不存在"));
    }
    state.services.remove_mail_source(&id);
    invalidate_receive(&state, &id);
    Ok(Json(OkResponse { ok: true }))
}

fn invalidate_receive(state: &AppState, account_id: &str) {
    state.sync_activity.reset(account_id);
    publish_receive_change(state, account_id);
}

fn publish_receive_change(state: &AppState, account_id: &str) {
    state
        .events
        .publish(ServerEvent::AccountSync(AccountSyncEventData {
            account_id: account_id.to_owned(),
        }));
}

/// `POST /api/accounts/discover` — a pre-creation probe; business failure is
/// still 200 with `ok:false` (API contract §1.4.1 / §4.3).
async fn discover_account(
    ApiJson(input): ApiJson<DiscoverAccountInput>,
) -> Result<Json<DiscoverAccountResponse>, ApiError> {
    let email = input.email.trim();
    if email.is_empty() || !email.contains('@') {
        return Err(ApiError::new(ApiErrorCode::InvalidInput, "email 必填"));
    }

    match input.provider_hint {
        Some(MailProvider::Imap | MailProvider::Pop3) => Ok(Json(DiscoverAccountResponse {
            ok: false,
            kind: AutodiscoverKind::Unknown,
            provider: input.provider_hint,
            config: BTreeMap::new(),
            send: None,
            detail: "IMAP/POP3 没有标准发现协议，请手工填写服务器地址、端口与加密方式".to_owned(),
        })),
        Some(MailProvider::Graph) => Ok(Json(DiscoverAccountResponse {
            ok: true,
            kind: AutodiscoverKind::ExchangeOnline,
            provider: Some(MailProvider::Graph),
            config: BTreeMap::new(),
            send: Some(graph_send_config()),
            detail: "按 Microsoft Graph 设备码登录配置（需要自备 Azure clientId）".to_owned(),
        })),
        Some(MailProvider::Ews) | None => {
            Ok(Json(probe_discover(email, input.secret.as_deref()).await))
        }
    }
}

async fn autodiscover_account(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<AutodiscoverResponse>, ApiError> {
    let key = secret_key(&state)?;
    let Some((account, secret)) = state
        .db
        .read(|conn| accounts::get_with_secret(conn, &key, &id))?
    else {
        return Err(ApiError::new(ApiErrorCode::NotFound, "账号不存在"));
    };
    let mail_account = mail_account(&account, &secret);
    let transport = ServerAutodiscoverTransport::new()?;
    let result = autodiscover::autodiscover_for_account(
        &transport,
        &mail_account,
        &AutodiscoverOptions::default(),
    )
    .await;
    Ok(Json(match result {
        Ok(result) => to_autodiscover_response(&result, &account),
        Err(error) => AutodiscoverResponse {
            ok: false,
            kind: AutodiscoverKind::Unknown,
            ews_url: None,
            auth_mode: None,
            detail: error.message().to_owned(),
        },
    }))
}

/// `POST /api/accounts/:id/verify` — business failure is 400 with the body
/// shape, never the error envelope; a missing account keeps the v1 semantics
/// (400 `{ok:false}`), per §4.3.
async fn verify_account(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let key = secret_key(&state)?;
    let credentials = state.db.read(|conn| {
        let Some((account, inbound)) = accounts::get_with_secret(conn, &key, &id)? else {
            return Ok(None);
        };
        let smtp = if account.send.is_some()
            && matches!(account.provider, MailProvider::Imap | MailProvider::Pop3)
        {
            accounts::get_with_smtp_secret(conn, &key, &id)?
                .map(|(_, password)| password)
                .filter(|password| !password.is_empty())
        } else {
            None
        };
        Ok(Some((account, inbound, smtp)))
    })?;
    let Some((account, inbound, smtp)) = credentials else {
        return Ok((
            StatusCode::BAD_REQUEST,
            Json(VerifyAccountResponse {
                ok: false,
                detail: "账号不存在".to_owned(),
            }),
        )
            .into_response());
    };
    let smtp_password = smtp.as_deref().unwrap_or(&inbound);
    let (ok, detail) = verify_connection(&state, &account, smtp_password).await;
    let detail = redact(&detail, &[smtp_password, &inbound]);
    let status = if ok {
        StatusCode::OK
    } else {
        StatusCode::BAD_REQUEST
    };
    Ok((status, Json(VerifyAccountResponse { ok, detail })).into_response())
}

/// `POST /api/accounts/:id/login` — 202 immediately; the outcome arrives only
/// as `device-code` / `device-login` SSE events (§4.3).
async fn login_account(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let account = state
        .db
        .read(|conn| accounts::get(conn, &id))?
        .ok_or_else(|| ApiError::new(ApiErrorCode::NotFound, "账号不存在"))?
        .account;
    let events = state.events.clone();
    let account_id = account.id;
    let provider = account.provider;
    tokio::spawn(async move {
        if provider != MailProvider::Graph {
            events.publish(ServerEvent::DeviceLogin(DeviceLoginEventData {
                account_id,
                ok: false,
                detail: "该账号类型不支持交互式登录：IMAP/POP3/EWS 使用密码验证".to_owned(),
            }));
            return;
        }
        let source = match source_for_account(&state, &account_id) {
            Ok(source) => source,
            Err(error) => {
                events.publish(ServerEvent::DeviceLogin(DeviceLoginEventData {
                    account_id,
                    ok: false,
                    detail: error.message().to_owned(),
                }));
                return;
            }
        };
        let code_account = account_id.clone();
        let code_events = events.clone();
        let callback: DeviceCodeCallback = Arc::new(move |notice| {
            code_events.publish(ServerEvent::DeviceCode(DeviceCodeEventData {
                account_id: code_account.clone(),
                user_code: notice.user_code,
                verification_uri: notice.verification_uri,
                message: notice.message,
                expires_in_seconds: notice.expires_in_seconds,
            }));
        });
        let result = source.login(Some(callback)).await;
        let _lifecycle = state.services.lock_mail_lifecycle();
        let current = state.services.mail_source(&account_id);
        let (ok, detail) = match result {
            Ok(outcome) if current.is_some_and(|current| Arc::ptr_eq(&source, &current)) => {
                (true, outcome.detail)
            }
            Ok(_) => (
                false,
                "账号设置已变更，请重新登录 Microsoft Graph".to_owned(),
            ),
            Err(error) => (false, error.message().to_owned()),
        };
        events.publish(ServerEvent::DeviceLogin(DeviceLoginEventData {
            account_id,
            ok,
            detail,
        }));
    });
    Ok((StatusCode::ACCEPTED, Json(OkResponse { ok: true })).into_response())
}

/* -------------------------------- discovery -------------------------------- */

async fn probe_discover(email: &str, secret: Option<&str>) -> DiscoverAccountResponse {
    let transport = match ServerAutodiscoverTransport::new() {
        Ok(transport) => transport,
        Err(error) => {
            return DiscoverAccountResponse {
                ok: false,
                kind: AutodiscoverKind::Unknown,
                provider: None,
                config: BTreeMap::new(),
                send: None,
                detail: error.message().to_owned(),
            };
        }
    };
    let secret = secret.filter(|value| !value.is_empty()).map(Secret::new);
    let request = AutodiscoverRequest {
        email,
        secret: secret.as_ref(),
    };
    match autodiscover::discover(&transport, request, &AutodiscoverOptions::default()).await {
        Ok(result) => match result.kind {
            autodiscover::AutodiscoverKind::Ews => {
                let url = result.ews_url.clone().unwrap_or_default();
                let mut config = BTreeMap::new();
                if !url.is_empty() {
                    config.insert("ewsUrl".to_owned(), url.clone());
                }
                DiscoverAccountResponse {
                    ok: true,
                    kind: AutodiscoverKind::ExchangeOnprem,
                    provider: Some(MailProvider::Ews),
                    config,
                    send: Some(ews_send_config(&url)),
                    detail: result.detail,
                }
            }
            autodiscover::AutodiscoverKind::Graph => DiscoverAccountResponse {
                ok: true,
                kind: AutodiscoverKind::ExchangeOnline,
                provider: Some(MailProvider::Graph),
                config: BTreeMap::new(),
                send: Some(graph_send_config()),
                detail: result.detail,
            },
        },
        Err(error) => DiscoverAccountResponse {
            ok: false,
            kind: AutodiscoverKind::Unknown,
            provider: None,
            config: BTreeMap::new(),
            send: None,
            detail: error.message().to_owned(),
        },
    }
}

fn to_autodiscover_response(
    result: &autodiscover::AutodiscoverResult,
    account: &Account,
) -> AutodiscoverResponse {
    match result.kind {
        autodiscover::AutodiscoverKind::Ews => AutodiscoverResponse {
            ok: true,
            kind: AutodiscoverKind::ExchangeOnprem,
            ews_url: result.ews_url.clone(),
            auth_mode: Some(effective_ews_auth_mode(account).unwrap_or(MailAuthMode::Password)),
            detail: result.detail.clone(),
        },
        autodiscover::AutodiscoverKind::Graph => AutodiscoverResponse {
            ok: true,
            kind: AutodiscoverKind::ExchangeOnline,
            ews_url: None,
            auth_mode: None,
            detail: result.detail.clone(),
        },
    }
}

fn graph_send_config() -> AccountSendConfig {
    AccountSendConfig {
        smtp_host: None,
        smtp_port: None,
        smtp_secure: false,
        smtp_user: None,
        ews_url: None,
        auth_mode: MailAuthMode::DeviceCode,
        signature: None,
        display_name: None,
    }
}

fn ews_send_config(url: &str) -> AccountSendConfig {
    AccountSendConfig {
        smtp_host: None,
        smtp_port: None,
        smtp_secure: false,
        smtp_user: None,
        ews_url: (!url.is_empty()).then(|| url.to_owned()),
        auth_mode: MailAuthMode::Password,
        signature: None,
        display_name: None,
    }
}

/* ------------------------------ verification ------------------------------- */

async fn verify_connection(
    state: &AppState,
    account: &Account,
    smtp_password: &str,
) -> (bool, String) {
    let mut parts: Vec<String> = Vec::new();
    let mut ok = true;

    match source_for_account(state, &account.id) {
        Ok(source) => match source.verify().await {
            Ok(outcome) => parts.push(format!("收信：{}", outcome.detail)),
            Err(error) => {
                ok = false;
                parts.push(format!("收信：{}", error.message()));
            }
        },
        Err(error) => {
            ok = false;
            parts.push(format!("收信：{}", error.message()));
        }
    }

    if account.send.is_some() {
        match account.provider {
            MailProvider::Imap | MailProvider::Pop3 => {
                let outbound = mail_account(account, smtp_password);
                match SmtpClient::from_account(&outbound) {
                    Ok(client) => match client.verify_async().await {
                        Ok(()) => parts.push("发信：SMTP 连接成功".to_owned()),
                        Err(error) => {
                            ok = false;
                            parts.push(format!("发信：{}", error.message()));
                        }
                    },
                    Err(error) => {
                        ok = false;
                        parts.push(format!("发信：{}", error.message()));
                    }
                }
            }
            MailProvider::Ews => parts.push("发信：随 EWS 通道验证".to_owned()),
            MailProvider::Graph => {
                parts.push("发信：Graph 发送需要 Mail.Send 权限（设备码登录时一并授权）".to_owned())
            }
        }
    }

    (ok, parts.join("；"))
}

/* ------------------------------ adapter factory ---------------------------- */

/// Builds a `MailAccount` for the adapters from a stored account + its secret.
#[must_use]
pub(crate) fn mail_account(account: &Account, secret: &str) -> MailAccount {
    MailAccount::new(
        account.id.clone(),
        provider_kind(account.provider),
        account.email.clone(),
        account.config.clone(),
        Secret::new(secret),
    )
}

fn provider_kind(provider: MailProvider) -> MailProviderKind {
    match provider {
        MailProvider::Imap => MailProviderKind::Imap,
        MailProvider::Pop3 => MailProviderKind::Pop3,
        MailProvider::Graph => MailProviderKind::Graph,
        MailProvider::Ews => MailProviderKind::Ews,
    }
}

/// The adapter serving an account: an installed one wins, otherwise a
/// throwaway adapter is built from the account's current settings.
pub(crate) fn source_for_account(
    state: &AppState,
    account_id: &str,
) -> Result<Arc<dyn MailSource>, ApiError> {
    let _lifecycle = state.services.lock_mail_lifecycle();
    if let Some(source) = state.services.mail_source(account_id) {
        return Ok(source);
    }
    let key = secret_key(state)?;
    let Some((account, secret)) = state
        .db
        .read(|conn| accounts::get_with_secret(conn, &key, account_id))?
    else {
        return Err(ApiError::new(ApiErrorCode::NotFound, "账号不存在"));
    };
    Ok(build_source_result(state, &account, &secret, key)?)
}

fn build_source_result(
    state: &AppState,
    account: &Account,
    secret: &str,
    key: Arc<SecretKey>,
) -> Result<Arc<dyn MailSource>, MailError> {
    let mail_account = mail_account(account, secret);
    let source: Arc<dyn MailSource> = match account.provider {
        MailProvider::Imap => Arc::new(ImapSource::new(mail_account)?),
        MailProvider::Pop3 => Arc::new(Pop3Source::new(mail_account)?),
        MailProvider::Graph => graph::build_source(state, account, key)?,
        MailProvider::Ews => Arc::new(EwsSource::new(
            mail_account,
            Arc::new(EwsHttpsTransport::new()?),
        )?),
    };
    Ok(source)
}

fn effective_ews_auth_mode(account: &Account) -> Option<MailAuthMode> {
    if let Some(send) = &account.send {
        return Some(send.auth_mode);
    }
    account
        .config
        .get("authMode")
        .and_then(|raw| match raw.as_str() {
            "password" => Some(MailAuthMode::Password),
            "ntlm" => Some(MailAuthMode::Ntlm),
            _ => None,
        })
}

/// The cached AES key for account secrets, installed on first use.
fn secret_key(state: &AppState) -> Result<Arc<SecretKey>, ApiError> {
    if let Some(key) = state.services.service::<SecretKey>(ACCOUNT_KEY_SLOT) {
        return Ok(key);
    }
    let key = Arc::new(SecretKey::load_or_create(&state.data_dir).map_err(|error| {
        tracing::error!(error = %error, "cannot load the account secret key");
        ApiError::new(ApiErrorCode::Internal, "服务端内部错误")
    })?);
    let _ = state.services.install(ACCOUNT_KEY_SLOT, Arc::clone(&key));
    Ok(key)
}

/* ------------------------------- transports -------------------------------- */

/// `reqwest` transport for the Autodiscover probe (`status` + `body` suffice).
struct ServerAutodiscoverTransport {
    http: Arc<ReqwestHttp>,
}

impl ServerAutodiscoverTransport {
    fn new() -> Result<Self, MailError> {
        Ok(Self {
            http: Arc::new(ReqwestHttp::new()?),
        })
    }
}

impl AutodiscoverTransport for ServerAutodiscoverTransport {
    fn post<'a>(&'a self, request: HttpTextRequest) -> MailFuture<'a, HttpTextResponse> {
        Box::pin(async move {
            let response = self
                .http
                .execute(HttpRequest {
                    method: HttpMethod::Post,
                    url: request.url,
                    headers: request.headers,
                    body: Some(request.body.into_bytes()),
                    timeout: Duration::from_millis(request.timeout_ms.unwrap_or(15_000)),
                })
                .await?;
            Ok(HttpTextResponse {
                status: response.status,
                body: response.text(),
            })
        })
    }
}

/* ------------------------------- validation -------------------------------- */

fn validate_create(input: &CreateAccountInput) -> Result<(), ApiError> {
    validate_email(&input.email)?;
    validate_config(&input.config)?;
    if let Some(send) = &input.send {
        validate_send(send)?;
    }
    let effective = effective_config(&input.config, input.send.as_ref());
    validate_provider_settings(input.provider, &effective)?;
    // The identity caps apply to the stored map: `config.signature` /
    // `config.displayName` are a documented direct-fill path (API §4.2).
    validate_identity_caps(&effective)?;
    Ok(())
}

fn validate_update(existing: &Account, patch: &UpdateAccountInput) -> Result<(), ApiError> {
    if let Some(label) = &patch.label
        && label.trim().is_empty()
    {
        return Err(ApiError::new(ApiErrorCode::InvalidInput, "label 不能为空"));
    }
    if let Some(config) = &patch.config {
        validate_config(config)?;
    }
    if let Some(send) = &patch.send {
        validate_send(send)?;
    }
    let mut config = patch
        .config
        .clone()
        .unwrap_or_else(|| existing.config.clone());
    if let Some(send) = &patch.send {
        merge_send_config(&mut config, send);
    }
    validate_provider_settings(existing.provider, &config)?;
    // Only validate identity caps when this patch writes the identity fields,
    // so an unrelated patch is not blocked by pre-existing stored data.
    let writes_identity = patch.config.is_some()
        || patch
            .send
            .as_ref()
            .is_some_and(|send| send.signature.is_some() || send.display_name.is_some());
    if writes_identity {
        validate_identity_caps(&config)?;
    }
    Ok(())
}

fn validate_email(email: &str) -> Result<(), ApiError> {
    if email.trim().is_empty() {
        return Err(ApiError::new(ApiErrorCode::InvalidInput, "email 必填"));
    }
    Ok(())
}

fn validate_config(config: &BTreeMap<String, String>) -> Result<(), ApiError> {
    for key in config.keys() {
        let lowered = key.to_ascii_lowercase();
        if PLAINTEXT_CREDENTIAL_KEYS.contains(&lowered.as_str()) {
            return Err(ApiError::new(
                ApiErrorCode::InvalidInput,
                "config 不得包含明文凭据：密码/令牌只能走 secret 或 send.smtpPassword",
            ));
        }
    }
    Ok(())
}

fn validate_send(send: &AccountSendInput) -> Result<(), ApiError> {
    if let Some(port) = send.smtp_port
        && port == 0
    {
        return Err(ApiError::new(
            ApiErrorCode::InvalidInput,
            "smtpPort 必须在 1..65535",
        ));
    }
    if let Some(Some(url)) = &send.signature
        && url.chars().count() > ACCOUNT_SIGNATURE_MAX_LENGTH
    {
        return Err(ApiError::new(
            ApiErrorCode::InvalidInput,
            format!("签名最长 {ACCOUNT_SIGNATURE_MAX_LENGTH} 个字符"),
        ));
    }
    if let Some(Some(name)) = &send.display_name
        && name.chars().count() > ACCOUNT_DISPLAY_NAME_MAX_LENGTH
    {
        return Err(ApiError::new(
            ApiErrorCode::InvalidInput,
            format!("显示名最长 {ACCOUNT_DISPLAY_NAME_MAX_LENGTH} 个字符"),
        ));
    }
    if let Some(url) = &send.ews_url {
        validate_ews_url(url)?;
    }
    Ok(())
}

fn validate_provider_settings(
    provider: MailProvider,
    config: &BTreeMap<String, String>,
) -> Result<(), ApiError> {
    if let Some(url) = config.get("ewsUrl") {
        validate_ews_url(url)?;
    }
    let non_blank = |key: &str| {
        config
            .get(key)
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
    };
    if non_blank("smtpUser").is_some() && non_blank("smtpHost").is_none() {
        return Err(ApiError::new(
            ApiErrorCode::InvalidInput,
            "配置了 smtpUser 就必须配置 smtpHost",
        ));
    }
    match provider {
        MailProvider::Ews => {
            let url = config
                .get("ewsUrl")
                .filter(|value| !value.trim().is_empty());
            if url.is_none() {
                return Err(ApiError::new(
                    ApiErrorCode::InvalidInput,
                    "EWS 账号必须填写 config.ewsUrl",
                ));
            }
            match config.get("authMode").map(String::as_str) {
                None | Some("password" | "ntlm") => {}
                Some(_) => {
                    return Err(ApiError::new(
                        ApiErrorCode::InvalidInput,
                        "EWS 只支持 password/ntlm 认证",
                    ));
                }
            }
        }
        MailProvider::Graph => {
            let client_id = config
                .get("clientId")
                .map(|value| value.trim())
                .filter(|value| !value.is_empty());
            if client_id.is_none() {
                return Err(ApiError::new(
                    ApiErrorCode::InvalidInput,
                    "Graph 账号必须填写 config.clientId（用户自备 Azure 应用 ID）",
                ));
            }
        }
        MailProvider::Imap | MailProvider::Pop3 => {}
    }
    Ok(())
}

fn validate_identity_caps(config: &BTreeMap<String, String>) -> Result<(), ApiError> {
    if let Some(signature) = config.get("signature")
        && signature.chars().count() > ACCOUNT_SIGNATURE_MAX_LENGTH
    {
        return Err(ApiError::new(
            ApiErrorCode::InvalidInput,
            format!("签名最长 {ACCOUNT_SIGNATURE_MAX_LENGTH} 个字符"),
        ));
    }
    if let Some(display_name) = config.get("displayName")
        && display_name.chars().count() > ACCOUNT_DISPLAY_NAME_MAX_LENGTH
    {
        return Err(ApiError::new(
            ApiErrorCode::InvalidInput,
            format!("显示名最长 {ACCOUNT_DISPLAY_NAME_MAX_LENGTH} 个字符"),
        ));
    }
    Ok(())
}

fn clean_signature_config(
    config: Option<&mut BTreeMap<String, String>>,
    send: Option<&mut AccountSendInput>,
) -> Result<(), ApiError> {
    let invalid = |_| ApiError::new(ApiErrorCode::InvalidInput, "HTML 签名大小不能超过 16 KiB");
    if let Some(value) =
        config.and_then(|config| config.get_mut(mc_shared::compose::SIGNATURE_HTML_KEY))
    {
        *value = mc_shared::compose::clean_signature(value).map_err(invalid)?;
    }
    if let Some(value) = send
        .and_then(|send| send.signature_html.as_mut())
        .and_then(Option::as_mut)
    {
        *value = mc_shared::compose::clean_signature(value).map_err(invalid)?;
    }
    Ok(())
}

fn validate_ews_url(url: &str) -> Result<(), ApiError> {
    parse_ews_url(Some(url))
        .map(|_| ())
        .map_err(|problem| ApiError::new(ApiErrorCode::InvalidInput, problem.message()))
}

/// The config map the store will hold after applying `send` (send wins).
fn effective_config(
    config: &BTreeMap<String, String>,
    send: Option<&AccountSendInput>,
) -> BTreeMap<String, String> {
    let mut effective = config.clone();
    if let Some(send) = send {
        merge_send_config(&mut effective, send);
    }
    effective
}

fn merge_send_config(config: &mut BTreeMap<String, String>, send: &AccountSendInput) {
    if let Some(host) = &send.smtp_host {
        merge_validation_field(config, "smtpHost", host);
    }
    if let Some(port) = send.smtp_port {
        config.insert("smtpPort".to_owned(), port.to_string());
    }
    if let Some(secure) = send.smtp_secure {
        config.insert(
            "smtpSecure".to_owned(),
            if secure { "1" } else { "0" }.to_owned(),
        );
    }
    if let Some(user) = &send.smtp_user {
        merge_validation_field(config, "smtpUser", user);
    }
    if let Some(url) = &send.ews_url {
        merge_validation_field(config, "ewsUrl", url);
    }
    if let Some(auth_mode) = send.auth_mode {
        let spelling = match auth_mode {
            MailAuthMode::Password => "password",
            MailAuthMode::Ntlm => "ntlm",
            MailAuthMode::Oauth2 => "oauth2",
            MailAuthMode::DeviceCode => "device-code",
        };
        config.insert("authMode".to_owned(), spelling.to_owned());
    }
    match &send.signature {
        Some(Some(signature)) => {
            config.insert("signature".to_owned(), signature.clone());
        }
        Some(None) => {
            config.remove("signature");
        }
        None => {}
    }
    match &send.display_name {
        Some(Some(display_name)) => {
            config.insert("displayName".to_owned(), display_name.clone());
        }
        Some(None) => {
            config.remove("displayName");
        }
        None => {}
    }
}

/// Mirrors the store's `set_field`: an empty send value clears the key, so a
/// blank `smtpHost` cannot satisfy the cross-field check for `smtpUser`.
fn merge_validation_field(config: &mut BTreeMap<String, String>, key: &str, value: &str) {
    if value.trim().is_empty() {
        config.remove(key);
    } else {
        config.insert(key.to_owned(), value.to_owned());
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use std::time::Duration;

    use axum::extract::{Path, State};
    use axum::response::Response;
    use mc_mail::errors::MailError;
    use mc_mail::types::{
        FetchOptions, FetchResult, MailFuture, MailProvider as MailProviderKind, MailSource,
        VerifyOutcome,
    };
    use mc_shared::api::CreateAccountInput;
    use mc_shared::domain::{
        ACCOUNT_DISPLAY_NAME_MAX_LENGTH, ACCOUNT_SIGNATURE_MAX_LENGTH, MailProvider,
    };
    use mc_shared::events::ServerEvent;
    use mc_store::crypto::SecretKey;
    use mc_store::db::Db;
    use mc_store::repos::accounts;
    use serde_json::{Value, json};

    use crate::app::test_support::{TEST_TOKEN, TestServer};
    use crate::auth::ApiToken;
    use crate::state::AppState;

    use super::{autodiscover_account, login_account, verify_account};

    fn state() -> AppState {
        let data_dir =
            std::env::temp_dir().join(format!("mc-server-accounts-{}", uuid::Uuid::new_v4()));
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
            config: BTreeMap::from([
                ("host".to_owned(), "imap.example.com".to_owned()),
                ("port".to_owned(), "993".to_owned()),
            ]),
            secret: "hunter2-secret".to_owned(),
            send: None,
        }
    }

    fn imap_body() -> Value {
        json!({
            "provider": "imap",
            "label": "工作",
            "email": "user@example.com",
            "config": {"host": "imap.example.com", "port": "993", "tls": "1"},
            "secret": "hunter2-secret"
        })
    }

    fn seed(state: &AppState, input: CreateAccountInput) -> String {
        let key = SecretKey::load_or_create(&state.data_dir).expect("secret key");
        state
            .db
            .transaction(|tx| accounts::create(tx, &key, &input))
            .expect("create account")
            .account
            .id
    }

    async fn post(server: &TestServer, body: &Value) -> crate::app::test_support::TestResponse {
        server
            .call(
                "POST",
                "/api/accounts",
                Some(TEST_TOKEN),
                Some(&body.to_string()),
            )
            .await
    }

    async fn assert_invalid_input(server: &TestServer, body: Value, case: &str) {
        let response = post(server, &body).await;
        assert_eq!(response.status, 400, "{case}: {}", response.body);
        assert_eq!(
            response.json()["error"]["code"],
            json!("invalid_input"),
            "{case}"
        );
    }

    async fn response_json(response: Response) -> Value {
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .expect("response body");
        serde_json::from_slice(&bytes).expect("json body")
    }

    async fn call_verify(state: &AppState, id: &str) -> (u16, Value) {
        match verify_account(State(state.clone()), Path(id.to_owned())).await {
            Ok(response) => (response.status().as_u16(), response_json(response).await),
            Err(error) => (
                error.status().as_u16(),
                serde_json::to_value(error.body()).expect("error body"),
            ),
        }
    }

    /// Adapter whose only meaningful answer is `verify`.
    struct FakeSource {
        verify: Result<VerifyOutcome, MailError>,
    }

    impl MailSource for FakeSource {
        fn provider(&self) -> MailProviderKind {
            MailProviderKind::Imap
        }

        fn verify<'a>(&'a self) -> MailFuture<'a, VerifyOutcome> {
            let result = self.verify.clone();
            Box::pin(async move { result })
        }

        fn fetch<'a>(&'a self, _options: FetchOptions) -> MailFuture<'a, FetchResult> {
            Box::pin(async { Ok(FetchResult::default()) })
        }

        fn close<'a>(&'a self) -> MailFuture<'a, ()> {
            Box::pin(async { Ok(()) })
        }
    }

    #[tokio::test]
    async fn crud_happy_path_never_returns_the_secret() {
        let server = TestServer::start().await;

        let created = post(&server, &imap_body()).await;
        assert_eq!(created.status, 201, "{}", created.body);
        let body = created.json();
        let id = body["account"]["id"].as_str().expect("id").to_owned();
        assert_eq!(body["account"]["email"], json!("user@example.com"));
        assert_eq!(body["account"]["provider"], json!("imap"));
        assert_eq!(body["account"]["hasSecret"], json!(true));
        assert!(!created.body.contains("hunter2-secret"));
        assert!(body["account"].get("secret").is_none());
        assert!(body["account"].get("config").is_none());
        assert!(body.get("secret").is_none());

        let listed = server
            .call("GET", "/api/accounts", Some(TEST_TOKEN), None)
            .await;
        assert_eq!(listed.status, 200);
        let body = listed.json();
        let items = body["items"].as_array().expect("items");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["id"], json!(id));
        assert!(!listed.body.contains("hunter2-secret"));

        let patch = json!({"label": "新标签"}).to_string();
        let patched = server
            .call(
                "PATCH",
                &format!("/api/accounts/{id}"),
                Some(TEST_TOKEN),
                Some(&patch),
            )
            .await;
        assert_eq!(patched.status, 200, "{}", patched.body);
        assert_eq!(patched.json()["account"]["label"], json!("新标签"));
        assert_eq!(patched.json()["account"]["hasSecret"], json!(true));
        assert!(!patched.body.contains("hunter2-secret"));

        let deleted = server
            .call(
                "DELETE",
                &format!("/api/accounts/{id}"),
                Some(TEST_TOKEN),
                None,
            )
            .await;
        assert_eq!(deleted.status, 200);
        assert_eq!(deleted.json(), json!({"ok": true}));
        let listed = server
            .call("GET", "/api/accounts", Some(TEST_TOKEN), None)
            .await;
        assert_eq!(listed.json()["items"], json!([]));
    }

    #[tokio::test]
    async fn receive_only_identity_persists_without_an_outbound_connection() {
        let server = TestServer::start().await;
        let display_name = "名".repeat(ACCOUNT_DISPLAY_NAME_MAX_LENGTH);
        let mut input = imap_body();
        input["config"]["signature"] = json!("  签名\n第二行  ");
        input["config"]["displayName"] = json!("配置名称");
        input["send"] = json!({"displayName": display_name});
        let created = post(&server, &input).await;
        assert_eq!(created.status, 201, "{}", created.body);
        let account = &created.json()["account"];
        assert_receive_only_identity(account, json!("  签名\n第二行  "), json!(display_name));
        let id = account["id"].as_str().expect("account id");
        let path = format!("/api/accounts/{id}");

        for (patch, signature, name) in [
            (
                json!({"label": "新标签"}),
                json!("  签名\n第二行  "),
                json!(display_name),
            ),
            (
                json!({"config": {"signature": "直接替换", "displayName": "配置名称"}}),
                json!("直接替换"),
                json!("配置名称"),
            ),
            (
                json!({"send": {"signature": "新签名"}}),
                json!("新签名"),
                json!("配置名称"),
            ),
            (
                json!({"send": {"displayName": null}}),
                json!("新签名"),
                Value::Null,
            ),
            (
                json!({"send": {"signature": null}}),
                Value::Null,
                Value::Null,
            ),
        ] {
            let patched = server
                .call("PATCH", &path, Some(TEST_TOKEN), Some(&patch.to_string()))
                .await;
            assert_eq!(patched.status, 200, "{}", patched.body);
            assert_receive_only_identity(
                &patched.json()["account"],
                signature.clone(),
                name.clone(),
            );
            let listed = server
                .call("GET", "/api/accounts", Some(TEST_TOKEN), None)
                .await;
            assert_eq!(listed.status, 200);
            assert_receive_only_identity(&listed.json()["items"][0], signature, name);
        }
    }

    fn assert_receive_only_identity(account: &Value, signature: Value, display_name: Value) {
        assert_eq!(account.get("signature"), Some(&signature));
        assert_eq!(account.get("displayName"), Some(&display_name));
        assert_eq!(account.get("send"), Some(&Value::Null));
        assert_eq!(account["hasSecret"], true);
        assert_eq!(account["hasSmtpPassword"], false);
        assert!(account.get("config").is_none());
        assert!(account.get("secret").is_none());
        assert!(!account.to_string().contains("hunter2-secret"));
    }

    #[tokio::test]
    async fn forbidden_plaintext_credential_keys_are_rejected() {
        let server = TestServer::start().await;

        for key in [
            "password",
            "passwd",
            "pwd",
            "smtpPassword",
            "ewsPassword",
            "secret",
            "clientSecret",
            "refreshToken",
            "accessToken",
        ] {
            let mut body = imap_body();
            body["config"] = json!({
                "host": "imap.example.com",
                key: "should-not-be-echoed"
            });
            let response = post(&server, &body).await;
            assert_eq!(response.status, 400, "{key}: {}", response.body);
            assert_eq!(
                response.json()["error"]["code"],
                json!("invalid_input"),
                "{key}"
            );
            assert!(
                !response.body.contains("should-not-be-echoed"),
                "{key} was echoed back"
            );
        }
    }

    #[tokio::test]
    async fn account_validation_mirrors_the_frozen_rules() {
        let server = TestServer::start().await;

        let mut empty_email = imap_body();
        empty_email["email"] = json!("  ");
        assert_invalid_input(&server, empty_email, "empty email").await;

        let smtp_user_without_host = json!({
            "provider": "imap",
            "label": "工作",
            "email": "user@example.com",
            "config": {},
            "secret": "pw",
            "send": {"smtpUser": "user@example.com"}
        });
        assert_invalid_input(&server, smtp_user_without_host, "smtpUser without smtpHost").await;

        let ews_without_url = json!({
            "provider": "ews",
            "label": "Exchange",
            "email": "ops@corp.example",
            "config": {},
            "secret": "pw"
        });
        assert_invalid_input(&server, ews_without_url, "ews without ewsUrl").await;

        for (case, url) in [
            ("http ews url", "http://mail.corp.example/EWS/Exchange.asmx"),
            (
                "ews url with credentials",
                "https://user:pass@mail.corp.example/EWS/Exchange.asmx",
            ),
        ] {
            let body = json!({
                "provider": "ews",
                "label": "Exchange",
                "email": "ops@corp.example",
                "config": {"ewsUrl": url},
                "secret": "pw"
            });
            assert_invalid_input(&server, body, case).await;
        }

        let ews_bad_auth_mode = json!({
            "provider": "ews",
            "label": "Exchange",
            "email": "ops@corp.example",
            "config": {
                "ewsUrl": "https://mail.corp.example/EWS/Exchange.asmx",
                "authMode": "oauth2"
            },
            "secret": "pw"
        });
        assert_invalid_input(&server, ews_bad_auth_mode, "ews oauth2").await;

        let graph_without_client_id = json!({
            "provider": "graph",
            "label": "Microsoft 365",
            "email": "user@contoso.example",
            "config": {},
            "secret": ""
        });
        assert_invalid_input(&server, graph_without_client_id, "graph without clientId").await;

        let zero_port = json!({
            "provider": "imap",
            "label": "工作",
            "email": "user@example.com",
            "config": {},
            "secret": "pw",
            "send": {"smtpPort": 0}
        });
        assert_invalid_input(&server, zero_port, "smtpPort 0").await;

        let long_signature = json!({
            "provider": "imap",
            "label": "工作",
            "email": "user@example.com",
            "config": {},
            "secret": "pw",
            "send": {"signature": "x".repeat(ACCOUNT_SIGNATURE_MAX_LENGTH + 1)}
        });
        assert_invalid_input(&server, long_signature, "signature too long").await;

        let long_display_name = json!({
            "provider": "imap",
            "label": "工作",
            "email": "user@example.com",
            "config": {},
            "secret": "pw",
            "send": {"displayName": "名".repeat(ACCOUNT_DISPLAY_NAME_MAX_LENGTH + 1)}
        });
        assert_invalid_input(&server, long_display_name, "displayName too long").await;

        // Valid EWS (password mode) and Graph settings are accepted without any
        // network traffic: creation only stores the configuration.
        let ews_ok = json!({
            "provider": "ews",
            "label": "Exchange",
            "email": "ops@corp.example",
            "config": {"ewsUrl": "https://mail.corp.example/EWS/Exchange.asmx"},
            "secret": "pw"
        });
        assert_eq!(
            post(&server, &ews_ok).await.status,
            201,
            "valid ews settings"
        );

        let graph_ok = json!({
            "provider": "graph",
            "label": "Microsoft 365",
            "email": "user@contoso.example",
            "config": {"clientId": "00000000-0000-0000-0000-000000000000"},
            "secret": ""
        });
        assert_eq!(
            post(&server, &graph_ok).await.status,
            201,
            "valid graph settings"
        );

        let created = post(&server, &imap_body()).await;
        let id = created.json()["account"]["id"]
            .as_str()
            .expect("id")
            .to_owned();
        let patch = json!({"label": "  "}).to_string();
        let response = server
            .call(
                "PATCH",
                &format!("/api/accounts/{id}"),
                Some(TEST_TOKEN),
                Some(&patch),
            )
            .await;
        assert_eq!(response.status, 400, "{}", response.body);
        assert_eq!(response.json()["error"]["code"], json!("invalid_input"));
    }

    #[tokio::test]
    async fn config_identity_caps_apply_on_create_and_update() {
        let server = TestServer::start().await;

        for (field, value) in [
            ("signature", "x".repeat(ACCOUNT_SIGNATURE_MAX_LENGTH + 1)),
            (
                "displayName",
                "名".repeat(ACCOUNT_DISPLAY_NAME_MAX_LENGTH + 1),
            ),
        ] {
            let body = json!({
                "provider": "imap",
                "label": "工作",
                "email": "user@example.com",
                "config": { (field): value },
                "secret": "pw"
            });
            assert_invalid_input(&server, body, "config identity cap on create").await;
        }

        let created = post(&server, &imap_body()).await;
        assert_eq!(created.status, 201, "{}", created.body);
        let id = created.json()["account"]["id"]
            .as_str()
            .expect("id")
            .to_owned();

        for (field, value) in [
            ("signature", "x".repeat(ACCOUNT_SIGNATURE_MAX_LENGTH + 1)),
            (
                "displayName",
                "名".repeat(ACCOUNT_DISPLAY_NAME_MAX_LENGTH + 1),
            ),
        ] {
            let patch = json!({ "config": { (field): value } }).to_string();
            let response = server
                .call(
                    "PATCH",
                    &format!("/api/accounts/{id}"),
                    Some(TEST_TOKEN),
                    Some(&patch),
                )
                .await;
            assert_eq!(
                response.status, 400,
                "config {field} on update: {}",
                response.body
            );
            assert_eq!(response.json()["error"]["code"], json!("invalid_input"));
        }

        // At the documented limit the value is accepted and stored.
        let patch = json!({
            "config": {"signature": "x".repeat(ACCOUNT_SIGNATURE_MAX_LENGTH)}
        })
        .to_string();
        let response = server
            .call(
                "PATCH",
                &format!("/api/accounts/{id}"),
                Some(TEST_TOKEN),
                Some(&patch),
            )
            .await;
        assert_eq!(response.status, 200, "{}", response.body);
    }

    #[tokio::test]
    async fn blank_send_values_cannot_bypass_the_smtp_pair() {
        let server = TestServer::start().await;

        for host in ["", "   "] {
            let body = json!({
                "provider": "imap",
                "label": "工作",
                "email": "user@example.com",
                "config": {},
                "secret": "pw",
                "send": {"smtpHost": host, "smtpUser": "user@example.com"}
            });
            assert_invalid_input(&server, body, "blank smtpHost with smtpUser").await;
        }

        let created = post(&server, &imap_body()).await;
        assert_eq!(created.status, 201, "{}", created.body);
        let id = created.json()["account"]["id"]
            .as_str()
            .expect("id")
            .to_owned();
        let patch = json!({"send": {"smtpHost": "", "smtpUser": "user@example.com"}}).to_string();
        let response = server
            .call(
                "PATCH",
                &format!("/api/accounts/{id}"),
                Some(TEST_TOKEN),
                Some(&patch),
            )
            .await;
        assert_eq!(response.status, 400, "{}", response.body);
        assert_eq!(response.json()["error"]["code"], json!("invalid_input"));
    }

    #[tokio::test]
    async fn omitted_label_and_config_use_the_documented_defaults() {
        let server = TestServer::start().await;
        // §4.1: label defaults to the email, config defaults to {}.
        let body = json!({
            "provider": "imap",
            "email": "user@example.com",
            "secret": "pw"
        });
        let response = post(&server, &body).await;
        assert_eq!(response.status, 201, "{}", response.body);
        assert_eq!(
            response.json()["account"]["label"],
            json!("user@example.com")
        );
        assert_eq!(
            response.json()["account"]["email"],
            json!("user@example.com")
        );
    }

    #[tokio::test]
    async fn verify_missing_account_uses_the_body_shape_not_the_envelope() {
        let server = TestServer::start().await;
        let response = server
            .call(
                "POST",
                "/api/accounts/missing/verify",
                Some(TEST_TOKEN),
                None,
            )
            .await;

        assert_eq!(response.status, 400);
        let body = response.json();
        assert_eq!(body["ok"], json!(false));
        assert_eq!(body["detail"], json!("账号不存在"));
        assert!(body.get("error").is_none());
    }

    #[tokio::test]
    async fn verify_reports_the_adapter_outcome_without_the_secret() {
        let state = state();
        let account_id = seed(&state, imap_input());

        state.services.install_mail_source(
            account_id.clone(),
            Arc::new(FakeSource {
                verify: Ok(VerifyOutcome::new("已登录 user@example.com")),
            }),
        );
        let (status, body) = call_verify(&state, &account_id).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["ok"], json!(true));
        assert!(
            body["detail"]
                .as_str()
                .expect("detail")
                .contains("收信：已登录 user@example.com")
        );
        assert!(!body.to_string().contains("hunter2-secret"));

        state.services.install_mail_source(
            account_id.clone(),
            Arc::new(FakeSource {
                verify: Err(MailError::auth("用户名或密码错误")),
            }),
        );
        let (status, body) = call_verify(&state, &account_id).await;
        assert_eq!(status, 400, "{body}");
        assert_eq!(body["ok"], json!(false));
        assert!(
            body["detail"]
                .as_str()
                .expect("detail")
                .contains("收信：用户名或密码错误")
        );
        assert!(body.get("error").is_none());
        assert!(!body.to_string().contains("hunter2-secret"));
    }

    #[tokio::test]
    async fn login_returns_202_and_publishes_a_device_login_failure_for_non_graph() {
        let state = state();
        let account_id = seed(&state, imap_input());

        let response = login_account(State(state.clone()), Path(account_id.clone()))
            .await
            .expect("202 response");
        assert_eq!(response.status().as_u16(), 202);
        assert_eq!(response_json(response).await, json!({"ok": true}));

        let mut events = Vec::new();
        for _ in 0..200 {
            events = state.events.replay_since(0);
            if !events.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event().event_name(), "device-login");
        match events[0].event() {
            ServerEvent::DeviceLogin(data) => {
                assert_eq!(data.account_id, account_id);
                assert!(!data.ok);
                assert!(data.detail.contains("不支持"));
                assert!(!data.detail.contains("hunter2-secret"));
            }
            other => panic!("unexpected event: {other:?}"),
        }

        let server = TestServer::start().await;
        let unknown = server
            .call(
                "POST",
                "/api/accounts/missing/login",
                Some(TEST_TOKEN),
                None,
            )
            .await;
        assert_eq!(unknown.status, 404);
        assert_eq!(unknown.json()["error"]["code"], json!("not_found"));
    }

    #[tokio::test]
    async fn discover_hint_branches_stay_off_the_network() {
        let server = TestServer::start().await;

        for hint in ["imap", "pop3"] {
            let body = json!({
                "email": "user@example.com",
                "providerHint": hint,
                "secret": "probe-secret"
            })
            .to_string();
            let response = server
                .call(
                    "POST",
                    "/api/accounts/discover",
                    Some(TEST_TOKEN),
                    Some(&body),
                )
                .await;
            assert_eq!(response.status, 200, "{hint}: {}", response.body);
            let json = response.json();
            assert_eq!(json["ok"], json!(false), "{hint}");
            assert_eq!(json["kind"], json!("unknown"), "{hint}");
            assert_eq!(json["provider"], json!(hint), "{hint}");
            assert!(
                json["detail"].as_str().expect("detail").contains("手工"),
                "{hint}"
            );
            assert!(!response.body.contains("probe-secret"), "{hint}");
        }

        let body = json!({"email": "user@example.com", "providerHint": "graph"}).to_string();
        let response = server
            .call(
                "POST",
                "/api/accounts/discover",
                Some(TEST_TOKEN),
                Some(&body),
            )
            .await;
        assert_eq!(response.status, 200);
        let json = response.json();
        assert_eq!(json["ok"], json!(true));
        assert_eq!(json["kind"], json!("exchange-online"));
        assert_eq!(json["provider"], json!("graph"));
        assert_eq!(json["send"]["authMode"], json!("device-code"));

        let body = json!({"email": "  "}).to_string();
        let response = server
            .call(
                "POST",
                "/api/accounts/discover",
                Some(TEST_TOKEN),
                Some(&body),
            )
            .await;
        assert_eq!(response.status, 400);
        assert_eq!(response.json()["error"]["code"], json!("invalid_input"));
    }

    #[tokio::test]
    async fn autodiscover_is_200_for_a_known_account_and_404_for_an_unknown_one() {
        let server = TestServer::start().await;
        let unknown = server
            .call(
                "POST",
                "/api/accounts/missing/autodiscover",
                Some(TEST_TOKEN),
                None,
            )
            .await;
        assert_eq!(unknown.status, 404);
        assert_eq!(unknown.json()["error"]["code"], json!("not_found"));

        // A manually configured EWS URL short-circuits the probe, so this case
        // needs no network (mc-mail `autodiscover_for_account`).
        let state = state();
        let mut input = imap_input();
        input.provider = MailProvider::Ews;
        input.email = "ops@corp.example".to_owned();
        input.config = BTreeMap::from([
            (
                "ewsUrl".to_owned(),
                "https://mail.corp.example/EWS/Exchange.asmx".to_owned(),
            ),
            ("authMode".to_owned(), "password".to_owned()),
        ]);
        let account_id = seed(&state, input);

        let response = autodiscover_account(State(state), Path(account_id))
            .await
            .expect("200 response");
        let body = serde_json::to_value(response.0).expect("json body");
        assert_eq!(body["ok"], json!(true));
        assert_eq!(body["kind"], json!("exchange-onprem"));
        assert_eq!(
            body["ewsUrl"],
            json!("https://mail.corp.example/EWS/Exchange.asmx")
        );
        assert_eq!(body["authMode"], json!("password"));
        assert!(!body.to_string().contains("hunter2-secret"));
    }

    #[test]
    fn graph_adapter_uses_a_server_owned_cache_without_a_client_path() {
        let state = state();
        let mut input = imap_input();
        input.provider = MailProvider::Graph;
        input.config = BTreeMap::from([("clientId".to_owned(), "fixture-client".to_owned())]);
        input.secret.clear();
        let account_id = seed(&state, input);
        let source = super::source_for_account(&state, &account_id).expect("Graph adapter");
        assert_eq!(source.provider(), MailProviderKind::Graph);
    }

    #[test]
    fn the_stored_account_factory_accepts_on_prem_ews_ntlm() {
        let state = state();
        let mut input = imap_input();
        input.provider = MailProvider::Ews;
        input.email = "ops@corp.example".to_owned();
        input.config = BTreeMap::from([
            (
                "ewsUrl".to_owned(),
                "https://mail.corp.example/EWS/Exchange.asmx".to_owned(),
            ),
            ("authMode".to_owned(), "ntlm".to_owned()),
        ]);
        let account_id = seed(&state, input);

        // The same factory is used by verification, folders and sync.
        let source = super::source_for_account(&state, &account_id).expect("on-prem EWS adapter");
        assert_eq!(source.provider(), MailProviderKind::Ews);
    }
}
