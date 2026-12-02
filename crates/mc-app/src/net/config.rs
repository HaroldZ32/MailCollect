//! Where the client learns the server address and its bearer token.
//!
//! The HTTP contract deliberately keeps these out of the wire protocol
//! (contract §1.1): the iced client gets them from the local handshake, which
//! in this app means the environment the server was launched with, the CLI, or
//! the address file the server writes (`MC_ADDR_FILE`). The token is never
//! persisted — it is read again on every launch (§1.3).

use std::fmt;

use crate::net::error::NetError;

/// Where the client looks when nothing overrides the address.
pub const DEFAULT_BASE_URL: &str = "http://127.0.0.1:8787";
/// Primary token variable; the name the v1.1 desktop handshake uses.
pub const TOKEN_ENV: &str = "MAILCOLLECT_TOKEN";
/// Rust-era alias for [`TOKEN_ENV`].
pub const TOKEN_ENV_ALIAS: &str = "MC_API_TOKEN";
/// Explicit base-URL override (`http://127.0.0.1:<port>`).
pub const BASE_URL_ENV: &str = "MC_API_URL";
/// File the server writes its bound `host:port` into (`mc-server`'s handshake).
pub const ADDR_FILE_ENV: &str = "MC_ADDR_FILE";

/// A bearer token that refuses to render itself.
///
/// `Debug` is the only formatting surface and it redacts; there is no `Display`
/// and no `Deref`, so a token cannot be interpolated into a log line by
/// accident (contract §1.3/§1.6).
#[derive(Clone, PartialEq, Eq)]
pub struct ApiToken(String);

impl ApiToken {
    /// Wraps a non-empty token; surrounding whitespace is ignored.
    #[must_use]
    pub fn parse(value: impl Into<String>) -> Option<Self> {
        let value = value.into();
        let trimmed = value.trim();
        (!trimmed.is_empty()).then(|| Self(trimmed.to_owned()))
    }

    /// The secret itself, for building the `Authorization` header.
    pub(crate) fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for ApiToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("ApiToken(***)")
    }
}

/// Resolved transport configuration: a base URL and an optional token.
///
/// An absent token is legal because `GET /api/health` is unauthenticated; every
/// other call fails with [`NetError::MissingToken`] until one is configured.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NetConfig {
    base_url: String,
    token: Option<ApiToken>,
}

impl NetConfig {
    /// Builds a configuration from a user-supplied base URL.
    ///
    /// # Errors
    /// [`NetError::Config`] when the URL is not an absolute `http`/`https` URL
    /// or carries a query/fragment (that would belong to a request, not a base).
    pub fn new(base_url: &str, token: Option<ApiToken>) -> Result<Self, NetError> {
        Ok(Self {
            base_url: normalize_base_url(base_url)?,
            token,
        })
    }

    /// The default loopback server (`mc-server`'s documented default bind).
    #[must_use]
    pub fn local() -> Self {
        Self {
            base_url: DEFAULT_BASE_URL.to_owned(),
            token: None,
        }
    }

    /// The normalized base URL (no trailing slash).
    #[must_use]
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// The configured token, if any.
    #[must_use]
    pub fn token(&self) -> Option<&ApiToken> {
        self.token.as_ref()
    }

    /// Whether authenticated calls can be made.
    #[must_use]
    pub fn has_token(&self) -> bool {
        self.token.is_some()
    }
}

/// Resolves the configuration from the process environment, argv and the
/// server's address file.
///
/// # Errors
/// [`NetError::Config`] when an explicit address is unusable or the handshake
/// file cannot be read.
pub fn resolve() -> Result<NetConfig, NetError> {
    let args: Vec<String> = std::env::args().collect();
    resolve_with(
        |key| std::env::var(key).ok(),
        &args,
        |path| std::fs::read_to_string(path).ok(),
    )
}

/// Pure form of [`resolve`] so the precedence rules are testable.
///
/// Precedence (first hit wins):
/// * base URL: `--api`/`--base-url`, `MC_API_URL`, `--addr-file`/`MC_ADDR_FILE`,
///   [`DEFAULT_BASE_URL`];
/// * token: `--token`, [`TOKEN_ENV`], [`TOKEN_ENV_ALIAS`].
///
/// # Errors
/// [`NetError::Config`] when a supplied value is unusable.
pub fn resolve_with(
    env: impl Fn(&str) -> Option<String>,
    args: &[String],
    read_file: impl Fn(&str) -> Option<String>,
) -> Result<NetConfig, NetError> {
    let base_url = if let Some(url) = cli_value(args, &["--api", "--base-url"]) {
        url
    } else if let Some(url) = env(BASE_URL_ENV) {
        url
    } else if let Some(path) = cli_value(args, &["--addr-file"]).or_else(|| env(ADDR_FILE_ENV)) {
        let raw = read_file(&path).ok_or_else(|| NetError::Config {
            message: format!("无法读取服务端地址文件 {path}"),
        })?;
        handshake_url(&raw)?
    } else {
        DEFAULT_BASE_URL.to_owned()
    };

    let token = cli_value(args, &["--token"])
        .and_then(ApiToken::parse)
        .or_else(|| env(TOKEN_ENV).and_then(ApiToken::parse))
        .or_else(|| env(TOKEN_ENV_ALIAS).and_then(ApiToken::parse));

    NetConfig::new(&base_url, token)
}

/// Reads `--name value` and `--name=value`; earlier names win.
fn cli_value(args: &[String], names: &[&str]) -> Option<String> {
    for (index, argument) in args.iter().enumerate() {
        for name in names {
            if argument.as_str() == *name {
                return args
                    .get(index + 1)
                    .map(|value| value.trim().to_owned())
                    .filter(|value| !value.is_empty());
            }
            if let Some(value) = argument
                .strip_prefix(name)
                .and_then(|rest| rest.strip_prefix('='))
            {
                let value = value.trim().to_owned();
                if !value.is_empty() {
                    return Some(value);
                }
            }
        }
    }
    None
}

/// Accepts either `host:port` (the address-file form) or an absolute URL.
fn handshake_url(raw: &str) -> Result<String, NetError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(NetError::Config {
            message: "服务端地址文件为空".to_owned(),
        });
    }
    if trimmed.contains("://") {
        Ok(trimmed.to_owned())
    } else {
        Ok(format!("http://{trimmed}"))
    }
}

/// Parses and canonicalizes a base URL.
fn normalize_base_url(raw: &str) -> Result<String, NetError> {
    let parsed = reqwest::Url::parse(raw.trim()).map_err(|error| NetError::Config {
        message: format!("base URL 无法解析：{error}"),
    })?;
    match parsed.scheme() {
        "http" | "https" => {}
        other => {
            return Err(NetError::Config {
                message: format!("不支持的 base URL scheme：{other}"),
            });
        }
    }
    let loopback = parsed
        .host_str()
        .and_then(|host| {
            host.trim_matches(['[', ']'])
                .parse::<std::net::IpAddr>()
                .ok()
        })
        .is_some_and(|address| address.is_loopback());
    if !loopback || !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(NetError::Config {
            message: "本地 API 地址必须使用回环 IP，且不能包含凭据。".to_owned(),
        });
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(NetError::Config {
            message: "base URL 不能携带查询串或片段".to_owned(),
        });
    }
    Ok(parsed.as_str().trim_end_matches('/').to_owned())
}

#[cfg(test)]
mod tests {
    use super::{ApiToken, DEFAULT_BASE_URL, NetConfig, resolve_with};
    use crate::net::error::NetError;

    fn no_env(_key: &str) -> Option<String> {
        None
    }

    fn no_file(_path: &str) -> Option<String> {
        None
    }

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn an_empty_environment_resolves_to_the_local_default() {
        let config = resolve_with(no_env, &args(&["mc-app"]), no_file).expect("resolves");
        assert_eq!(config.base_url(), DEFAULT_BASE_URL);
        assert!(!config.has_token());
    }

    #[test]
    fn the_cli_wins_over_the_environment_which_wins_over_the_alias() {
        let config = resolve_with(
            |key| match key {
                super::BASE_URL_ENV => Some("http://127.0.0.1:9000".to_owned()),
                super::TOKEN_ENV => Some("from-env".to_owned()),
                super::TOKEN_ENV_ALIAS => Some("from-alias".to_owned()),
                _ => None,
            },
            &args(&[
                "mc-app",
                "--api=http://127.0.0.1:9100",
                "--token",
                "from-cli",
            ]),
            no_file,
        )
        .expect("resolves");
        assert_eq!(config.base_url(), "http://127.0.0.1:9100");
        assert_eq!(config.token().map(ApiToken::expose), Some("from-cli"));
    }

    #[test]
    fn the_address_file_is_the_handshake_when_no_url_is_set() {
        let config = resolve_with(
            |key| match key {
                super::ADDR_FILE_ENV => Some("/tmp/mc.addr".to_owned()),
                _ => None,
            },
            &args(&["mc-app"]),
            |path| (path == "/tmp/mc.addr").then(|| "127.0.0.1:41234\n".to_owned()),
        )
        .expect("resolves");
        assert_eq!(config.base_url(), "http://127.0.0.1:41234");
    }

    #[test]
    fn an_unreadable_address_file_is_a_config_error() {
        let error = resolve_with(
            |key| (key == super::ADDR_FILE_ENV).then(|| "/missing".to_owned()),
            &args(&["mc-app"]),
            no_file,
        )
        .expect_err("must fail");
        assert!(matches!(error, NetError::Config { .. }));
        assert!(error.user_message().contains("/missing"));
    }

    #[test]
    fn a_trailing_slash_is_trimmed_and_a_query_is_rejected() {
        let config = NetConfig::new("http://127.0.0.1:8787/", None).expect("valid");
        assert_eq!(config.base_url(), "http://127.0.0.1:8787");
        assert!(NetConfig::new("http://127.0.0.1:8787/?token=x", None).is_err());
        assert!(NetConfig::new("ftp://127.0.0.1:8787", None).is_err());
        assert!(NetConfig::new("127.0.0.1:8787", None).is_err());
    }

    #[test]
    fn a_token_is_redacted_by_debug_and_empty_tokens_are_ignored() {
        let token = ApiToken::parse("  s3cret  ").expect("non-empty");
        assert_eq!(token.expose(), "s3cret");
        assert_eq!(format!("{token:?}"), "ApiToken(***)");
        assert_eq!(ApiToken::parse("   "), None);
        let config = NetConfig::new(DEFAULT_BASE_URL, Some(token)).expect("valid");
        let debug = format!("{config:?}");
        assert!(
            !debug.contains("s3cret"),
            "token leaked into Debug: {debug}"
        );
    }
}
