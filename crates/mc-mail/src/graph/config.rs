//! Validated Graph account configuration.
//!
//! Everything here is pure: no socket is opened and no file is read. The
//! client id and the token-cache path are required, so a misconfigured account
//! fails with a typed [`crate::errors::MailError`] before any network call —
//! that is the "no crash, no hang" half of AC-M1-06.

use std::path::PathBuf;

use crate::account::MailAccount;
use crate::errors::MailError;

/// Default Microsoft Graph v1.0 endpoint.
pub const DEFAULT_GRAPH_BASE_URL: &str = "https://graph.microsoft.com/v1.0";
/// Default authority (the `common` tenant accepts personal accounts).
pub const DEFAULT_AUTH_BASE_URL: &str = "https://login.microsoftonline.com";
/// Tenant used when the account config leaves it empty.
pub const DEFAULT_TENANT: &str = "common";
/// Messages fetched by the first delta page when `initialLimit` is absent.
pub const DEFAULT_INITIAL_LIMIT: usize = 50;
/// Graph caps `$top` at 200 for message collections.
pub const MAX_INITIAL_LIMIT: usize = 200;
/// Per-request HTTP timeout when the account does not set one.
pub const DEFAULT_TIMEOUT_MS: u64 = 30_000;
/// Lowest accepted per-request timeout.
pub const MIN_TIMEOUT_MS: u64 = 1_000;
/// Highest accepted per-request timeout.
pub const MAX_TIMEOUT_MS: u64 = 120_000;

/// Delegated scope needed to read mail.
pub const MAIL_READ_SCOPE: &str = "https://graph.microsoft.com/Mail.Read";
/// Delegated scope needed for flags, move and delete.
pub const MAIL_READ_WRITE_SCOPE: &str = "https://graph.microsoft.com/Mail.ReadWrite";
/// Delegated scope needed for `/me/sendMail`.
pub const MAIL_SEND_SCOPE: &str = "https://graph.microsoft.com/Mail.Send";
/// Refresh-token scope; without it the cache cannot survive a restart.
pub const OFFLINE_ACCESS_SCOPE: &str = "offline_access";

/// Resolved, validated Graph account configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GraphConfig {
    /// Azure application (client) id.
    pub client_id: String,
    /// Authority tenant: `common`, `organizations`, `consumers`, a domain or a GUID.
    pub tenant: String,
    /// Token-cache file; its parent directory is created on first write.
    pub cache_path: PathBuf,
    /// Delegated scopes requested silently (always contains `offline_access`).
    pub scopes: Vec<String>,
    /// Graph base URL without a trailing slash.
    pub base_url: String,
    /// Host used only for readable errors.
    pub host: String,
    /// First-page `$top` for delta and folder listings.
    pub initial_limit: usize,
    /// Per-request timeout.
    pub timeout_ms: u64,
}

impl GraphConfig {
    /// Read and validate the configuration out of an account.
    ///
    /// # Errors
    ///
    /// A typed `not_configured` for a missing/invalid `clientId`, `cachePath`,
    /// `tenant`, `baseUrl`, `initialLimit` or `timeoutMs`; the message names the
    /// field and never echoes the account secret.
    pub fn from_account(account: &MailAccount) -> Result<Self, MailError> {
        let client_id = required(
            account,
            "clientId",
            "缺少 clientId（在 Azure 应用注册里获取后填入账号 config）",
        )?;
        let cache_path = PathBuf::from(required(
            account,
            "cachePath",
            "缺少 cachePath（令牌缓存文件路径必须由调用方指定）",
        )?);
        let tenant = parse_tenant(account.config_value("tenant"))?;
        let base_url = parse_base_url(account.config_value("baseUrl"))?;
        let host = host_of(&base_url).unwrap_or_else(|| "graph.microsoft.com".to_owned());
        let initial_limit = account
            .config_int("initialLimit", 1, MAX_INITIAL_LIMIT as i64)
            .unwrap_or(DEFAULT_INITIAL_LIMIT as i64) as usize;
        let timeout_ms = account
            .config_int("timeoutMs", MIN_TIMEOUT_MS as i64, MAX_TIMEOUT_MS as i64)
            .unwrap_or(DEFAULT_TIMEOUT_MS as i64) as u64;

        Ok(Self {
            client_id,
            tenant,
            cache_path,
            scopes: parse_scopes(account.config_value("scopes")),
            base_url,
            host,
            initial_limit,
            timeout_ms,
        })
    }

    /// Merge the configured scopes with per-operation extras (deduplicated,
    /// order-preserving) and guarantee `offline_access`.
    #[must_use]
    pub fn merged_scopes(&self, extra: &[&str]) -> Vec<String> {
        let mut merged = self.scopes.clone();
        for scope in extra {
            push_scope(&mut merged, scope);
        }
        push_scope(&mut merged, OFFLINE_ACCESS_SCOPE);
        merged
    }

    /// The URL of one Graph collection/entity below the configured base.
    #[must_use]
    pub fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
    }
}

/// One required, non-blank config value.
fn required(account: &MailAccount, key: &str, detail: &str) -> Result<String, MailError> {
    account
        .config_value(key)
        .map(str::to_owned)
        .ok_or_else(|| MailError::not_configured("graph", detail))
}

/// Tenant names are interpolated into the authority URL, so reject anything
/// that could escape the path segment.
fn parse_tenant(raw: Option<&str>) -> Result<String, MailError> {
    let tenant = raw
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(DEFAULT_TENANT);
    if !tenant
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '.' | '_'))
    {
        return Err(MailError::not_configured(
            "graph",
            "tenant 只能是域名、GUID、common、organizations 或 consumers",
        ));
    }
    Ok(tenant.to_ascii_lowercase())
}

/// The Graph base URL must be HTTPS; loopback HTTP is allowed for fixtures.
fn parse_base_url(raw: Option<&str>) -> Result<String, MailError> {
    let url = raw
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(DEFAULT_GRAPH_BASE_URL)
        .trim_end_matches('/')
        .to_owned();
    if host_of(&url).is_none() {
        return Err(MailError::not_configured(
            "graph",
            "baseUrl 不是合法的 http(s) URL",
        ));
    }
    let lower = url.to_ascii_lowercase();
    let loopback = lower.starts_with("http://127.0.0.1")
        || lower.starts_with("http://localhost")
        || lower.starts_with("http://[::1]");
    if !lower.starts_with("https://") && !loopback {
        return Err(MailError::not_configured(
            "graph",
            "baseUrl 必须使用 https（本机 fixture 允许 http://127.0.0.1 或 http://localhost）",
        ));
    }
    Ok(url)
}

/// Host part of an absolute URL, used only in readable errors.
#[must_use]
pub(crate) fn host_of(url: &str) -> Option<String> {
    let (_, rest) = url.split_once("://")?;
    let authority = rest.split('/').next()?;
    if authority.is_empty() {
        return None;
    }
    if let Some(stripped) = authority.strip_prefix('[') {
        let (host, _) = stripped.split_once(']')?;
        return (!host.is_empty()).then(|| host.to_owned());
    }
    let host = authority.split(':').next().unwrap_or(authority);
    (!host.is_empty()).then(|| host.to_owned())
}

/// Parse the comma-separated scope override and guarantee `offline_access`.
fn parse_scopes(raw: Option<&str>) -> Vec<String> {
    let mut scopes = Vec::new();
    if let Some(raw) = raw {
        for part in raw.split(',') {
            push_scope(&mut scopes, part);
        }
    }
    if scopes.is_empty() {
        push_scope(&mut scopes, MAIL_READ_SCOPE);
    }
    push_scope(&mut scopes, OFFLINE_ACCESS_SCOPE);
    scopes
}

/// Append one trimmed, non-empty scope unless an equivalent one is present.
fn push_scope(scopes: &mut Vec<String>, scope: &str) {
    let scope = scope.trim();
    if scope.is_empty()
        || scopes
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(scope))
    {
        return;
    }
    scopes.push(scope.to_owned());
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::types::MailProvider;

    fn account(config: &[(&str, &str)]) -> MailAccount {
        MailAccount::new(
            "acc-1",
            MailProvider::Graph,
            "alice@example.com",
            config
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect::<BTreeMap<_, _>>(),
            "unused",
        )
    }

    #[test]
    fn requires_client_id_before_any_network() {
        let error = GraphConfig::from_account(&account(&[("cachePath", "/tmp/cache.json")]))
            .expect_err("missing clientId");
        assert_eq!(error.code(), crate::errors::MailErrorCode::NotConfigured);
        assert!(error.message().contains("clientId"));
    }

    #[test]
    fn requires_cache_path() {
        let error = GraphConfig::from_account(&account(&[("clientId", "app-1")]))
            .expect_err("missing cache");
        assert_eq!(error.code(), crate::errors::MailErrorCode::NotConfigured);
        assert!(error.message().contains("cachePath"));
    }

    #[test]
    fn defaults_match_the_reference() {
        let config = GraphConfig::from_account(&account(&[
            ("clientId", "app-1"),
            ("cachePath", "/tmp/cache.json"),
        ]))
        .expect("valid config");
        assert_eq!(config.tenant, "common");
        assert_eq!(config.base_url, DEFAULT_GRAPH_BASE_URL);
        assert_eq!(config.initial_limit, DEFAULT_INITIAL_LIMIT);
        assert_eq!(config.timeout_ms, DEFAULT_TIMEOUT_MS);
        assert_eq!(config.scopes, vec![MAIL_READ_SCOPE, OFFLINE_ACCESS_SCOPE]);
    }

    #[test]
    fn rejects_tenant_path_escape_and_plain_http() {
        let tenant = GraphConfig::from_account(&account(&[
            ("clientId", "app-1"),
            ("cachePath", "/tmp/cache.json"),
            ("tenant", "../../evil"),
        ]))
        .expect_err("tenant traversal");
        assert_eq!(tenant.code(), crate::errors::MailErrorCode::NotConfigured);

        let http = GraphConfig::from_account(&account(&[
            ("clientId", "app-1"),
            ("cachePath", "/tmp/cache.json"),
            ("baseUrl", "http://graph.example.com/v1.0"),
        ]))
        .expect_err("plain http");
        assert_eq!(http.code(), crate::errors::MailErrorCode::NotConfigured);
    }

    #[test]
    fn merges_extra_scopes_once() {
        let config = GraphConfig::from_account(&account(&[
            ("clientId", "app-1"),
            ("cachePath", "/tmp/cache.json"),
            (
                "scopes",
                "https://graph.microsoft.com/Mail.Read, offline_access",
            ),
        ]))
        .expect("valid config");
        let merged = config.merged_scopes(&[MAIL_SEND_SCOPE, MAIL_READ_SCOPE]);
        assert_eq!(
            merged,
            vec![MAIL_READ_SCOPE, OFFLINE_ACCESS_SCOPE, MAIL_SEND_SCOPE]
        );
    }
}
