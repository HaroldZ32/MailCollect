use std::{
    collections::HashMap,
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};

use axum::{
    Json, Router,
    body::Body,
    extract::{
        DefaultBodyLimit, Multipart, Path, State, multipart::MultipartRejection,
        rejection::JsonRejection,
    },
    http::{Response, StatusCode, header},
    response::IntoResponse,
    routing::{delete, get, post},
};
use mc_mail::security::{self, CryptoError};
use mc_shared::{
    error::ApiErrorCode,
    security::{KeyList, KeyResponse, KeyScheme},
};
use mc_store::{
    crypto::SecretKey,
    repos::keys::{self, StoredKey},
};
use serde::Deserialize;
use zeroize::Zeroizing;

use crate::{error::ApiError, state::AppState};

mod message;
pub(crate) mod send;

const SLOT: &str = "m3.keys.memory";
const LEASE: Duration = Duration::from_secs(300);

#[derive(Default)]
pub(super) struct KeySession {
    leases: Mutex<HashMap<(KeyScheme, String), Lease>>,
    opened: Mutex<Option<String>>,
}

struct Lease {
    password: Zeroizing<String>,
    expires: Instant,
}

pub(super) struct ReadyKey {
    key: StoredKey,
    private: Zeroizing<Vec<u8>>,
    password: Zeroizing<String>,
}

impl ReadyKey {
    pub(super) fn material(&self) -> security::SecretMaterial<'_> {
        security::SecretMaterial {
            public: &self.key.public,
            private: &self.private,
            passphrase: &self.password,
        }
    }
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/keys/pgp/generate", post(generate))
        .route("/api/keys/{scheme}", get(list))
        .route(
            "/api/keys/{scheme}/import",
            post(import).layer(DefaultBodyLimit::max(security::MAX_KEY_BYTES + 8192)),
        )
        .route(
            "/api/keys/{scheme}/{id}/export",
            get(export_public).post(export_private),
        )
        .route("/api/keys/{scheme}/{id}/unlock", post(unlock))
        .route("/api/keys/{scheme}/{id}/lock", post(lock))
        .route("/api/keys/{scheme}/{id}", delete(remove))
        .merge(message::router())
}

pub(super) fn conflict(message: &str) -> ApiError {
    ApiError::new(ApiErrorCode::InvalidInput, message).with_status(StatusCode::CONFLICT)
}

fn invalid() -> ApiError {
    ApiError::new(ApiErrorCode::InvalidInput, "密钥请求格式不合法")
}
fn missing() -> ApiError {
    ApiError::new(ApiErrorCode::NotFound, "未找到密钥")
}
fn internal() -> ApiError {
    ApiError::new(ApiErrorCode::Internal, "无法读取本地密钥存储")
}

pub(super) fn crypto_error(error: CryptoError) -> ApiError {
    match error {
        CryptoError::Unavailable => {
            ApiError::new(ApiErrorCode::UpstreamError, "本机加密工具不可用")
        }
        CryptoError::Invalid => invalid(),
        CryptoError::Locked => conflict("私钥不可用、口令不正确或密钥已锁定"),
        CryptoError::Policy => conflict("密钥算法或用途不符合策略"),
        CryptoError::Operation => ApiError::new(ApiErrorCode::UpstreamError, "本地加密操作失败"),
    }
}

pub(super) async fn operation<T: Send + 'static>(
    job: impl FnOnce() -> security::Result<T> + Send + 'static,
) -> Result<T, ApiError> {
    static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
    let permit = SLOTS
        .try_acquire()
        .map_err(|_| conflict("本地加密操作繁忙，请稍后重试"))?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        job()
    })
    .await
    .map_err(|_| internal())?
    .map_err(crypto_error)
}

fn session(state: &AppState) -> Arc<KeySession> {
    state
        .services
        .service::<KeySession>(SLOT)
        .unwrap_or_else(|| {
            // Reuse the application lifecycle lock to serialize first use only.
            let _lifecycle = state.services.lock_mail_lifecycle();
            if let Some(value) = state.services.service::<KeySession>(SLOT) {
                return value;
            }
            let installed = Arc::new(KeySession::default());
            state.services.install(SLOT, Arc::clone(&installed));
            installed
        })
}

fn scheme(value: &str) -> Result<KeyScheme, ApiError> {
    match value {
        "pgp" => Ok(KeyScheme::Pgp),
        "smime" => Ok(KeyScheme::Smime),
        _ => Err(missing()),
    }
}

fn key(state: &AppState, scheme: KeyScheme, id: &str) -> Result<StoredKey, ApiError> {
    state
        .db
        .read(|conn| keys::get(conn, scheme, id))?
        .ok_or_else(missing)
}

fn master(state: &AppState) -> Result<SecretKey, ApiError> {
    SecretKey::load_or_create(&state.data_dir).map_err(|_| internal())
}

pub(super) fn ready(state: &AppState, key: StoredKey) -> Result<ReadyKey, ApiError> {
    let current = session(state);
    let now = Instant::now();
    let mut leases = current
        .leases
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    leases.retain(|_, entry| entry.expires > now);
    let lease = leases
        .get_mut(&(key.view.scheme, key.view.id.clone()))
        .ok_or_else(|| conflict("请先在密钥管理器解锁私钥"))?;
    let private = key
        .private(&master(state)?)?
        .ok_or_else(|| conflict("缺少可用私钥"))?;
    lease.expires = now + LEASE;
    Ok(ReadyKey {
        key,
        private: Zeroizing::new(private),
        password: lease.password.clone(),
    })
}

async fn list(
    State(state): State<AppState>,
    Path(raw): Path<String>,
) -> Result<Json<KeyList>, ApiError> {
    let scheme = scheme(&raw)?;
    let items = state
        .db
        .read(|conn| keys::list(conn, scheme))?
        .into_iter()
        .map(|stored| stored.view)
        .collect();
    Ok(Json(KeyList { items }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Generate {
    label: String,
    email: String,
    passphrase: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Password {
    passphrase: String,
}

fn read_password(
    input: Result<Json<Password>, JsonRejection>,
) -> Result<Zeroizing<String>, ApiError> {
    let Json(Password { passphrase }) = input.map_err(|_| invalid())?;
    let pass = Zeroizing::new(passphrase);
    security::passphrase(&pass).map_err(crypto_error)?;
    Ok(pass)
}

async fn generate(
    State(state): State<AppState>,
    input: Result<Json<Generate>, JsonRejection>,
) -> Result<(StatusCode, Json<KeyResponse>), ApiError> {
    let Json(Generate {
        label,
        email,
        passphrase,
    }) = input.map_err(|_| invalid())?;
    let passphrase = Zeroizing::new(passphrase);
    let material = operation(move || mc_mail::pgp::generate(&label, &email, &passphrase)).await?;
    save(&state, material)
}

async fn import(
    State(state): State<AppState>,
    Path(raw): Path<String>,
    input: Result<Multipart, MultipartRejection>,
) -> Result<(StatusCode, Json<KeyResponse>), ApiError> {
    let scheme = scheme(&raw)?;
    let mut multipart = input.map_err(|_| invalid())?;
    let mut file = None;
    let mut password = None;
    while let Some(field) = multipart.next_field().await.map_err(|_| invalid())? {
        match field.name() {
            Some("file") if file.is_none() => {
                let bytes = field.bytes().await.map_err(|_| invalid())?;
                if bytes.is_empty() || bytes.len() > security::MAX_KEY_BYTES {
                    return Err(invalid());
                }
                file = Some(Zeroizing::new(bytes.to_vec()));
            }
            Some("passphrase") if password.is_none() => {
                let bytes = field.bytes().await.map_err(|_| invalid())?;
                let pass = std::str::from_utf8(&bytes).map_err(|_| invalid())?;
                let pass = Zeroizing::new(pass.to_owned());
                security::passphrase(&pass).map_err(crypto_error)?;
                password = Some(pass);
            }
            _ => return Err(invalid()),
        }
    }
    let file = file.ok_or_else(invalid)?;
    let material =
        operation(move || security::import(scheme, &file, password.as_deref().map(String::as_str)))
            .await?;
    save(&state, material)
}

fn save(
    state: &AppState,
    material: security::Material,
) -> Result<(StatusCode, Json<KeyResponse>), ApiError> {
    let master = master(state)?;
    let (key, created) = state.db.transaction(|tx| {
        keys::insert(
            tx,
            &master,
            &material.view,
            &material.public,
            material.private.as_ref().map(|bytes| bytes.as_slice()),
            material.initially_unprotected,
        )
    })?;
    Ok((
        if created {
            StatusCode::CREATED
        } else {
            StatusCode::OK
        },
        Json(KeyResponse { key }),
    ))
}

async fn export_public(
    State(state): State<AppState>,
    Path((raw, id)): Path<(String, String)>,
) -> Result<Response<Body>, ApiError> {
    let scheme = scheme(&raw)?;
    let stored = key(&state, scheme, &id)?;
    let mime = match scheme {
        KeyScheme::Pgp => "application/pgp-keys",
        KeyScheme::Smime => "application/pkix-cert",
    };
    download(stored.public, mime)
}

async fn export_private(
    State(state): State<AppState>,
    Path((raw, id)): Path<(String, String)>,
    input: Result<Json<Password>, JsonRejection>,
) -> Result<Response<Body>, ApiError> {
    let scheme = scheme(&raw)?;
    let password = read_password(input)?;
    let material = ready(&state, key(&state, scheme, &id)?)?;
    let bytes =
        operation(move || security::export_private(scheme, &material.material(), &password))
            .await?;
    let mime = match scheme {
        KeyScheme::Pgp => "application/pgp-keys",
        KeyScheme::Smime => "application/x-pkcs12",
    };
    download(bytes.to_vec(), mime)
}

fn download(bytes: Vec<u8>, mime: &'static str) -> Result<Response<Body>, ApiError> {
    Response::builder()
        .header(header::CONTENT_TYPE, mime)
        .header(header::CONTENT_DISPOSITION, "attachment")
        .header(header::CACHE_CONTROL, "no-store")
        .header("x-content-type-options", "nosniff")
        .body(Body::from(bytes))
        .map_err(|_| internal())
}

async fn unlock(
    State(state): State<AppState>,
    Path((raw, id)): Path<(String, String)>,
    input: Result<Json<Password>, JsonRejection>,
) -> Result<impl IntoResponse, ApiError> {
    let scheme = scheme(&raw)?;
    let password = read_password(input)?;
    let stored = key(&state, scheme, &id)?;
    let private = Zeroizing::new(
        stored
            .private(&master(&state)?)?
            .ok_or_else(|| conflict("缺少可用私钥"))?,
    );
    let (password, new_material) = operation(move || {
        let verified = security::SecretMaterial {
            public: &stored.public,
            private: &private,
            passphrase: if stored.needs_passphrase {
                ""
            } else {
                &password
            },
        };
        let updated = if stored.needs_passphrase {
            Some(security::export_private(scheme, &verified, &password)?)
        } else {
            security::unlock(scheme, &verified)?;
            None
        };
        Ok((password, updated))
    })
    .await?;
    if let Some(material) = new_material {
        let master = master(&state)?;
        if !state
            .db
            .transaction(|tx| keys::set_first_passphrase(tx, &master, scheme, &id, &material))?
        {
            return Err(conflict("口令已由其他请求设置，请重新解锁"));
        }
    }
    let current = session(&state);
    let mut leases = current
        .leases
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    key(&state, scheme, &id)?;
    let identity = (scheme, id);
    leases.insert(
        identity.clone(),
        Lease {
            password,
            expires: Instant::now() + LEASE,
        },
    );
    drop(leases);
    expire(current, identity);
    Ok(Json(serde_json::json!({"ok":true})))
}

fn expire(session: Arc<KeySession>, identity: (KeyScheme, String)) {
    let session = Arc::downgrade(&session);
    tokio::spawn(async move {
        let mut wait = LEASE;
        loop {
            tokio::time::sleep(wait).await;
            let Some(session) = session.upgrade() else {
                return;
            };
            let mut leases = session
                .leases
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let Some(lease) = leases.get(&identity) else {
                return;
            };
            wait = lease.expires.saturating_duration_since(Instant::now());
            if wait.is_zero() {
                leases.remove(&identity);
                return;
            }
        }
    });
}

async fn lock(
    State(state): State<AppState>,
    Path((raw, id)): Path<(String, String)>,
) -> Result<impl IntoResponse, ApiError> {
    let scheme = scheme(&raw)?;
    key(&state, scheme, &id)?;
    let session = session(&state);
    session
        .leases
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(&(scheme, id));
    session
        .opened
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
    Ok(Json(serde_json::json!({"ok":true})))
}

async fn remove(
    State(state): State<AppState>,
    Path((raw, id)): Path<(String, String)>,
) -> Result<impl IntoResponse, ApiError> {
    let scheme = scheme(&raw)?;
    if !state.db.transaction(|tx| keys::delete(tx, scheme, &id))? {
        return Err(missing());
    }
    let session = session(&state);
    session
        .leases
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(&(scheme, id));
    session
        .opened
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
    Ok(Json(serde_json::json!({"ok":true})))
}
