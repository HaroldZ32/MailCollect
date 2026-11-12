//! RFC 8628 device-code flow and the on-disk token cache.
//!
//! This is the production authentication path: no MSAL, no hidden state. One
//! POST creates the device code, a bounded polling loop exchanges it for an
//! access + refresh token, and the cache file (mode 0600) lets later process
//! starts refresh silently. Tokens never appear in a message, a `Debug` impl or
//! a log line; [`DeviceCodeAuth`] has no logging at all.

use std::fmt;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::config::{DEFAULT_AUTH_BASE_URL, GraphConfig, MAIL_READ_WRITE_SCOPE, MAIL_SEND_SCOPE};
use super::http::{GraphHttp, HttpMethod, HttpRequest, HttpResponse, form_encode};
use super::{GraphClock, GraphSleeper};
use crate::errors::MailError;
use crate::types::{DeviceCodeCallback, DeviceCodeNotice, MailFuture};

/// Cache-file schema version.
const CACHE_VERSION: u32 = 1;
/// Refresh the access token a minute before Graph expires it.
const EXPIRY_SKEW_MS: i64 = 60_000;
/// Device-code lifetime when Graph omits `expires_in`.
const DEFAULT_DEVICE_CODE_SECONDS: u64 = 900;
/// Poll interval when Graph omits `interval`.
const DEFAULT_POLL_SECONDS: u64 = 5;
/// Extra seconds requested after `slow_down` (RFC 8628 §3.5).
const SLOW_DOWN_STEP_SECONDS: u64 = 5;

/// Construction-time knobs that tests and the server both inject.
#[derive(Clone)]
pub struct AuthOptions {
    /// Authority base URL (`https://login.microsoftonline.com` in production).
    pub auth_base_url: String,
    /// Clock used for token expiry and the device-code deadline.
    pub clock: Arc<dyn GraphClock>,
    /// Sleeper used between device-code polls.
    pub sleeper: Arc<dyn GraphSleeper>,
    /// Optional callback stored on the auth object (the `login` argument wins).
    pub on_device_code: Option<DeviceCodeCallback>,
}

impl Default for AuthOptions {
    fn default() -> Self {
        Self {
            auth_base_url: DEFAULT_AUTH_BASE_URL.to_owned(),
            clock: Arc::new(super::SystemClock),
            sleeper: Arc::new(super::TokioSleeper),
            on_device_code: None,
        }
    }
}

/// The authentication port the Graph source calls.
pub trait GraphAuth: Send + Sync {
    /// A valid access token covering `extra_scopes` on top of the configured
    /// scopes. Refreshes silently; a missing/expired refresh token is a typed
    /// `auth` error that tells the user to sign in again.
    fn get_access_token<'a>(&'a self, extra_scopes: &'a [&'a str]) -> MailFuture<'a, String>;

    /// Run the interactive device-code flow, invoking `on_device_code` with the
    /// user code and verification URI before polling starts.
    fn login<'a>(&'a self, on_device_code: Option<DeviceCodeCallback>) -> MailFuture<'a, ()>;
}

/// A token triple kept in memory and mirrored to the cache file.
#[derive(Clone, PartialEq, Eq)]
struct CachedToken {
    access_token: String,
    refresh_token: Option<String>,
    expires_at_ms: i64,
    scopes: Vec<String>,
}

impl fmt::Debug for CachedToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CachedToken")
            .field("access_token", &"***")
            .field("refresh_token", &self.refresh_token.as_ref().map(|_| "***"))
            .field("expires_at_ms", &self.expires_at_ms)
            .field("scopes", &self.scopes)
            .finish()
    }
}

/// On-disk representation. Never `Debug`-printed.
#[derive(Serialize, Deserialize)]
struct TokenCacheFile {
    version: u32,
    client_id: String,
    tenant: String,
    #[serde(default)]
    access_token: Option<String>,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_at_ms: i64,
    #[serde(default)]
    scopes: Vec<String>,
}

#[derive(Deserialize)]
struct DeviceCodeResponse {
    user_code: String,
    device_code: String,
    verification_uri: String,
    #[serde(default = "default_device_code_seconds")]
    expires_in: u64,
    #[serde(default = "default_poll_seconds")]
    interval: u64,
    #[serde(default)]
    message: String,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default = "default_token_seconds")]
    expires_in: i64,
    #[serde(default)]
    scope: Option<String>,
}

#[derive(Deserialize)]
struct OAuthErrorBody {
    error: String,
    #[serde(default)]
    error_description: String,
}

enum PollOutcome {
    Token(TokenResponse),
    Pending,
    SlowDown,
}

fn default_device_code_seconds() -> u64 {
    DEFAULT_DEVICE_CODE_SECONDS
}

fn default_poll_seconds() -> u64 {
    DEFAULT_POLL_SECONDS
}

fn default_token_seconds() -> i64 {
    3600
}

/// Production device-code authentication.
pub struct DeviceCodeAuth {
    config: GraphConfig,
    auth_base_url: String,
    http: Arc<dyn GraphHttp>,
    clock: Arc<dyn GraphClock>,
    sleeper: Arc<dyn GraphSleeper>,
    on_device_code: Option<DeviceCodeCallback>,
    state: Mutex<Option<CachedToken>>,
    /// Serialises refresh/login so two operations never race the cache file.
    lock: tokio::sync::Mutex<()>,
    last_notice: Mutex<Option<DeviceCodeNotice>>,
}

impl fmt::Debug for DeviceCodeAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceCodeAuth")
            .field("tenant", &self.config.tenant)
            .field("auth_base_url", &self.auth_base_url)
            .field("cache_path", &self.config.cache_path)
            .finish_non_exhaustive()
    }
}

impl DeviceCodeAuth {
    /// Build the auth object and load any usable cache file (read errors are
    /// treated as "no cache", never as a crash).
    #[must_use]
    pub fn new(config: GraphConfig, http: Arc<dyn GraphHttp>, options: AuthOptions) -> Self {
        let cached = load_cache(&config);
        Self {
            config,
            auth_base_url: options.auth_base_url.trim_end_matches('/').to_owned(),
            http,
            clock: options.clock,
            sleeper: options.sleeper,
            on_device_code: options.on_device_code,
            state: Mutex::new(cached),
            lock: tokio::sync::Mutex::new(()),
            last_notice: Mutex::new(None),
        }
    }

    /// The most recent device-code prompt, for a UI that missed the callback.
    #[must_use]
    pub fn last_device_code_notice(&self) -> Option<DeviceCodeNotice> {
        self.last_notice
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone()
    }

    fn token_url(&self) -> String {
        format!(
            "{}/{}/oauth2/v2.0/token",
            self.auth_base_url, self.config.tenant
        )
    }

    fn device_code_url(&self) -> String {
        format!(
            "{}/{}/oauth2/v2.0/devicecode",
            self.auth_base_url, self.config.tenant
        )
    }

    fn host(&self) -> Option<String> {
        super::config::host_of(&self.auth_base_url)
    }

    fn cached_access(&self, requested: &[String]) -> Option<String> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let token = state.as_ref()?;
        if token.access_token.is_empty() || token.expires_at_ms <= self.clock.now_ms() {
            return None;
        }
        let covers = requested.iter().all(|scope| {
            token
                .scopes
                .iter()
                .any(|granted| granted.eq_ignore_ascii_case(scope))
        });
        covers.then(|| token.access_token.clone())
    }

    fn cached_refresh(&self) -> Option<String> {
        self.state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .as_ref()
            .and_then(|token| token.refresh_token.clone())
    }

    async fn post_form(
        &self,
        url: &str,
        pairs: &[(&str, &str)],
    ) -> Result<HttpResponse, MailError> {
        let request = HttpRequest {
            method: HttpMethod::Post,
            url: url.to_owned(),
            headers: vec![
                (
                    "Content-Type".to_owned(),
                    "application/x-www-form-urlencoded".to_owned(),
                ),
                ("Accept".to_owned(), "application/json".to_owned()),
            ],
            body: Some(form_encode(pairs)),
            timeout: Duration::from_millis(self.config.timeout_ms),
        };
        self.http.execute(request).await
    }

    fn http_failure(&self, response: &HttpResponse, operation: &str) -> MailError {
        let text = serde_json::from_slice::<super::json::GraphErrorBody>(&response.body)
            .map_or_else(|_| response.text(), |body| body.readable());
        MailError::http_status(
            response.status,
            operation,
            self.host().as_deref(),
            &text,
            &[],
        )
    }

    fn parse_json<T: serde::de::DeserializeOwned>(
        response: &HttpResponse,
        operation: &str,
    ) -> Result<T, MailError> {
        serde_json::from_slice(&response.body)
            .map_err(|_| MailError::protocol(format!("{operation}：Graph 返回的不是合法 JSON")))
    }

    async fn request_device_code(
        &self,
        scopes: &[String],
    ) -> Result<DeviceCodeResponse, MailError> {
        let scope = scopes.join(" ");
        let response = self
            .post_form(
                &self.device_code_url(),
                &[("client_id", &self.config.client_id), ("scope", &scope)],
            )
            .await?;
        if !response.is_success() {
            return Err(self.http_failure(&response, "Graph 设备码请求"));
        }
        let parsed: DeviceCodeResponse = Self::parse_json(&response, "Graph 设备码请求")?;
        if parsed.user_code.trim().is_empty()
            || parsed.device_code.trim().is_empty()
            || parsed.verification_uri.trim().is_empty()
        {
            return Err(MailError::protocol(
                "Graph 设备码响应缺少 user_code/device_code/verification_uri",
            ));
        }
        Ok(parsed)
    }

    async fn poll_token(&self, device: &DeviceCodeResponse) -> Result<TokenResponse, MailError> {
        let mut interval = device.interval.max(1);
        let mut attempts = 0_u64;
        // A hard attempt bound makes the loop terminate even with an injected
        // clock that never advances; a real clock also hits `expires_in`.
        let max_attempts = device.expires_in.max(1) / interval.max(1) + 2;
        let deadline = self.clock.now_ms() + (device.expires_in.max(1) as i64) * 1000;
        loop {
            if attempts >= max_attempts || self.clock.now_ms() >= deadline {
                return Err(MailError::auth("设备码登录已超时，请重新发起登录"));
            }
            self.sleeper.sleep(Duration::from_secs(interval)).await;
            attempts += 1;
            match self.poll_once(device).await? {
                PollOutcome::Token(token) => return Ok(token),
                PollOutcome::Pending => {}
                PollOutcome::SlowDown => {
                    interval = interval.saturating_add(SLOW_DOWN_STEP_SECONDS);
                }
            }
        }
    }

    async fn poll_once(&self, device: &DeviceCodeResponse) -> Result<PollOutcome, MailError> {
        let response = self
            .post_form(
                &self.token_url(),
                &[
                    ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                    ("client_id", &self.config.client_id),
                    ("device_code", &device.device_code),
                ],
            )
            .await?;
        if response.is_success() {
            let token: TokenResponse = Self::parse_json(&response, "Graph 设备码登录")?;
            if token.access_token.trim().is_empty() {
                return Err(MailError::protocol(
                    "Graph 设备码登录：响应缺少 access_token",
                ));
            }
            return Ok(PollOutcome::Token(token));
        }
        let oauth = serde_json::from_slice::<OAuthErrorBody>(&response.body).ok();
        match oauth.as_ref().map(|body| body.error.as_str()) {
            Some("authorization_pending") => Ok(PollOutcome::Pending),
            Some("slow_down") => Ok(PollOutcome::SlowDown),
            Some("temporarily_unavailable") => Ok(PollOutcome::Pending),
            Some("expired_token") => Err(MailError::auth("设备码已过期，请重新发起登录")),
            Some("authorization_declined") => {
                Err(MailError::auth("用户拒绝了 Microsoft Graph 授权请求"))
            }
            Some("bad_verification_code") => Err(MailError::auth("设备码无效，请重新发起登录")),
            Some(other) => {
                let description = oauth
                    .as_ref()
                    .map(|body| body.error_description.trim())
                    .filter(|value| !value.is_empty())
                    .map_or_else(
                        || format!("Graph 设备码登录失败：{other}"),
                        |detail| format!("Graph 设备码登录失败：{other}（{detail}）"),
                    );
                Err(MailError::auth(description))
            }
            None => Err(self.http_failure(&response, "Graph 设备码登录")),
        }
    }

    async fn refresh(
        &self,
        refresh_token: &str,
        requested: &[String],
    ) -> Result<String, MailError> {
        let scope = requested.join(" ");
        let response = self
            .post_form(
                &self.token_url(),
                &[
                    ("grant_type", "refresh_token"),
                    ("client_id", &self.config.client_id),
                    ("refresh_token", refresh_token),
                    ("scope", &scope),
                ],
            )
            .await?;
        if response.is_success() {
            let token: TokenResponse = Self::parse_json(&response, "Graph 刷新令牌")?;
            return self.store_token(token, requested).await;
        }
        let oauth = serde_json::from_slice::<OAuthErrorBody>(&response.body).ok();
        match oauth.as_ref().map(|body| body.error.as_str()) {
            Some("invalid_grant") => {
                self.clear_cache();
                Err(MailError::auth("登录已过期，需要重新进行设备码登录"))
            }
            Some("invalid_client") => Err(MailError::auth(
                "Graph clientId 无效，或应用未注册为公共客户端",
            )),
            _ => Err(self.http_failure(&response, "Graph 刷新令牌")),
        }
    }

    async fn store_token(
        &self,
        token: TokenResponse,
        requested: &[String],
    ) -> Result<String, MailError> {
        let expires_in = token.expires_in.max(60);
        let now = self.clock.now_ms();
        let expires_at_ms =
            (now + expires_in.saturating_mul(1000) - EXPIRY_SKEW_MS).max(now + 1000);
        let scopes = token
            .scope
            .as_deref()
            .map(|scope| {
                scope
                    .split_whitespace()
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            })
            .filter(|scopes: &Vec<String>| !scopes.is_empty())
            .unwrap_or_else(|| requested.to_vec());
        let cached = CachedToken {
            access_token: token.access_token.clone(),
            refresh_token: token.refresh_token,
            expires_at_ms,
            scopes,
        };
        self.persist(&cached)?;
        *self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = Some(cached);
        Ok(token.access_token)
    }

    fn persist(&self, token: &CachedToken) -> Result<(), MailError> {
        let file = TokenCacheFile {
            version: CACHE_VERSION,
            client_id: self.config.client_id.clone(),
            tenant: self.config.tenant.clone(),
            access_token: Some(token.access_token.clone()),
            refresh_token: token.refresh_token.clone(),
            expires_at_ms: token.expires_at_ms,
            scopes: token.scopes.clone(),
        };
        let bytes = serde_json::to_vec(&file)
            .map_err(|_| MailError::protocol("Graph 令牌缓存序列化失败"))?;
        write_private(&self.config.cache_path, &bytes)
            .map_err(|error| MailError::protocol(format!("写入 Graph 令牌缓存失败：{error}")))
    }

    fn clear_cache(&self) {
        *self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = None;
        let _ = std::fs::remove_file(&self.config.cache_path);
    }
}

impl GraphAuth for DeviceCodeAuth {
    fn get_access_token<'a>(&'a self, extra_scopes: &'a [&'a str]) -> MailFuture<'a, String> {
        Box::pin(async move {
            let requested = self.config.merged_scopes(extra_scopes);
            let _guard = self.lock.lock().await;
            if let Some(token) = self.cached_access(&requested) {
                return Ok(token);
            }
            let Some(refresh) = self.cached_refresh() else {
                return Err(MailError::auth(
                    "需要设备码登录（尚未登录 Microsoft Graph）",
                ));
            };
            self.refresh(&refresh, &requested).await
        })
    }

    fn login<'a>(&'a self, on_device_code: Option<DeviceCodeCallback>) -> MailFuture<'a, ()> {
        Box::pin(async move {
            let _guard = self.lock.lock().await;
            let scopes = self
                .config
                .merged_scopes(&[MAIL_READ_WRITE_SCOPE, MAIL_SEND_SCOPE]);
            let device = self.request_device_code(&scopes).await?;
            let notice = DeviceCodeNotice {
                user_code: device.user_code.clone(),
                verification_uri: device.verification_uri.clone(),
                message: if device.message.trim().is_empty() {
                    format!(
                        "打开 {} 并输入代码 {}",
                        device.verification_uri, device.user_code
                    )
                } else {
                    device.message.clone()
                },
                expires_in_seconds: device.expires_in.max(1),
            };
            *self
                .last_notice
                .lock()
                .unwrap_or_else(|poison| poison.into_inner()) = Some(notice.clone());
            if let Some(callback) = on_device_code.or_else(|| self.on_device_code.clone()) {
                callback(notice);
            }
            let token = self.poll_token(&device).await?;
            let _ = self.store_token(token, &scopes).await?;
            Ok(())
        })
    }
}

/// Load and validate a cache file; any problem means "no cache".
fn load_cache(config: &GraphConfig) -> Option<CachedToken> {
    let bytes = std::fs::read(&config.cache_path).ok()?;
    let file: TokenCacheFile = serde_json::from_slice(&bytes).ok()?;
    if file.version != CACHE_VERSION
        || file.client_id != config.client_id
        || file.tenant != config.tenant
    {
        return None;
    }
    let access_token = file.access_token.unwrap_or_default();
    if access_token.is_empty() && file.refresh_token.is_none() {
        return None;
    }
    Some(CachedToken {
        access_token,
        refresh_token: file.refresh_token,
        expires_at_ms: file.expires_at_ms,
        scopes: file.scopes,
    })
}

/// Write the cache atomically with mode 0600 (owner-only on Unix).
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;

    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("json.tmp-{}", std::process::id()));
    #[cfg(unix)]
    let mut file = {
        use std::os::unix::fs::OpenOptionsExt as _;
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?
    };
    #[cfg(not(unix))]
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(windows)]
    {
        let _ = std::fs::remove_file(path);
    }
    std::fs::rename(&tmp, path)
}
