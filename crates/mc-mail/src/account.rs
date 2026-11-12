//! Account connection settings and credential references.
//!
//! Ports the v1.1 behaviour reference (`packages/core/src/mail/account.ts`):
//!
//! - a mailbox account is a provider, an address, a non-secret `config` map and
//!   one [`Secret`];
//! - the secret is only ever passed through [`Secret::expose`] to the protocol
//!   adapter — it never reaches [`std::fmt::Debug`], an error message or a log;
//! - configuration readers are total: a blank value is "missing", an
//!   unparsable value is the caller's default, and only
//!   [`validate_send_config`] reports problems (it never echoes a value).

use std::collections::BTreeMap;
use std::fmt;

use crate::types::{MailAuthMode, MailProvider};

/// SMTP ports the defaults are derived from.
pub const SMTP_PORT_IMPLICIT_TLS: u16 = 465;
/// STARTTLS submission port.
pub const SMTP_PORT_STARTTLS: u16 = 587;
/// Plain/STARTTLS fallback port.
pub const SMTP_PORT_PLAIN: u16 = 25;
/// Lowest accepted explicit port.
pub const SMTP_PORT_MIN: u16 = 1;
/// Highest accepted explicit port.
pub const SMTP_PORT_MAX: u16 = 65_535;

/// The `Account.config` keys that make up the outbound configuration.
///
/// Same spellings as the v1.1 `AccountSendConfig` and the stored rows, so a
/// persisted old value can be read without a translation table.
pub struct SendConfigKeys;

impl SendConfigKeys {
    pub const SMTP_HOST: &'static str = "smtpHost";
    pub const SMTP_PORT: &'static str = "smtpPort";
    pub const SMTP_SECURE: &'static str = "smtpSecure";
    pub const SMTP_USER: &'static str = "smtpUser";
    pub const EWS_URL: &'static str = "ewsUrl";
    pub const AUTH_MODE: &'static str = "authMode";
    pub const SIGNATURE: &'static str = "signature";
    pub const DISPLAY_NAME: &'static str = "displayName";
}

/// Field names that must never appear in the non-secret `config` map.
///
/// Validation only names the offending key; the value is never read back or
/// echoed, because the same map is returned to the UI.
pub const PLAINTEXT_SECRET_KEYS: [&str; 9] = [
    "password",
    "passwd",
    "pwd",
    "smtpPassword",
    "ewsPassword",
    "secret",
    "clientSecret",
    "refreshToken",
    "accessToken",
];

/// A credential that exists only to be handed to one adapter.
///
/// The wrapper exists for its `Debug` and its API shape: there is no `Display`,
/// no `AsRef<str>` and no `Deref`, so a `{:?}` in a log line prints `***` and a
/// caller must write `expose()` to get the value.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// The credential itself. Every call site is a deliberate reveal.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl From<String> for Secret {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for Secret {
    fn from(value: &str) -> Self {
        Self(value.to_owned())
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(***)")
    }
}

/// One mailbox account, as the adapters receive it.
///
/// The factory signature is `(account) -> adapter`: the adapter reads
/// [`MailAccount::config_value`], and the secret only through
/// [`MailAccount::secret`].
#[derive(Clone, PartialEq, Eq)]
pub struct MailAccount {
    id: String,
    provider: MailProvider,
    email: String,
    config: BTreeMap<String, String>,
    secret: Secret,
}

impl MailAccount {
    /// Build an account. `config` carries non-secret settings only.
    #[must_use]
    pub fn new(
        id: impl Into<String>,
        provider: MailProvider,
        email: impl Into<String>,
        config: BTreeMap<String, String>,
        secret: impl Into<Secret>,
    ) -> Self {
        Self {
            id: id.into(),
            provider,
            email: email.into(),
            config,
            secret: secret.into(),
        }
    }

    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    #[must_use]
    pub fn provider(&self) -> MailProvider {
        self.provider
    }

    #[must_use]
    pub fn email(&self) -> &str {
        &self.email
    }

    /// The whole non-secret configuration map.
    #[must_use]
    pub fn config(&self) -> &BTreeMap<String, String> {
        &self.config
    }

    /// The credential; log-safe until [`Secret::expose`] is called.
    #[must_use]
    pub fn secret(&self) -> &Secret {
        &self.secret
    }

    /// One trimmed, non-empty configuration value.
    #[must_use]
    pub fn config_value(&self, key: &str) -> Option<&str> {
        read_config(&self.config, key)
    }

    /// One integer configuration value, clamped to `[min, max]`.
    #[must_use]
    pub fn config_int(&self, key: &str, min: i64, max: i64) -> Option<i64> {
        read_config_int(&self.config, key, min, max)
    }

    /// One boolean configuration value; `fallback` for anything unrecognised.
    #[must_use]
    pub fn config_bool(&self, key: &str, fallback: bool) -> bool {
        read_config_bool(&self.config, key, fallback)
    }

    /// The parsed outbound configuration (never contains the secret).
    #[must_use]
    pub fn send_config(&self) -> SendConfig {
        SendConfig::from_config(&self.config)
    }

    /// Readable problems with the outbound configuration; empty means valid.
    #[must_use]
    pub fn validate_send_config(&self) -> Vec<String> {
        validate_send_config(&self.config, self.provider)
    }
}

impl fmt::Debug for MailAccount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MailAccount")
            .field("id", &self.id)
            .field("provider", &self.provider)
            .field("email", &self.email)
            // A credential mistakenly pasted into the non-secret map is still a
            // credential: its known key names render redacted.
            .field("config", &sanitized_config(&self.config))
            .field("secret", &self.secret)
            .finish()
    }
}

/// The config map with known plain-text credential keys blanked, for logs.
fn sanitized_config(config: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    config
        .iter()
        .map(|(key, value)| {
            let safe = if PLAINTEXT_SECRET_KEYS.contains(&key.as_str()) {
                "***".to_owned()
            } else {
                value.clone()
            };
            (key.clone(), safe)
        })
        .collect()
}

/// Read a non-secret configuration value; blank values count as missing.
#[must_use]
pub fn read_config<'a>(config: &'a BTreeMap<String, String>, key: &str) -> Option<&'a str> {
    let value = config.get(key)?.trim();
    (!value.is_empty()).then_some(value)
}

/// Read an integer, clamped to `[min, max]`; unparsable values return `None`
/// so the caller can apply its own default (no silent clamping of garbage).
#[must_use]
pub fn read_config_int(
    config: &BTreeMap<String, String>,
    key: &str,
    min: i64,
    max: i64,
) -> Option<i64> {
    let raw = read_config(config, key)?;
    let parsed = raw.parse::<i64>().ok()?;
    Some(parsed.clamp(min, max))
}

/// Read a boolean; only the explicit tokens count, anything else is `fallback`.
#[must_use]
pub fn read_config_bool(config: &BTreeMap<String, String>, key: &str, fallback: bool) -> bool {
    match read_config(config, key).map(str::to_ascii_lowercase) {
        Some(token) if token == "1" || token == "true" || token == "yes" || token == "on" => true,
        Some(token) if token == "0" || token == "false" || token == "no" || token == "off" => false,
        _ => fallback,
    }
}

/// The parsed outbound (send) configuration of an account.
///
/// Only non-secret fields: the SMTP password / OAuth token live in the
/// encrypted secret store, never here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SendConfig {
    pub smtp_host: Option<String>,
    pub smtp_port: Option<u16>,
    pub smtp_secure: bool,
    pub smtp_user: Option<String>,
    /// EWS endpoint with any embedded `user:pass@` stripped for output.
    pub ews_url: Option<String>,
    pub auth_mode: MailAuthMode,
    /// Per-account plain-text signature; absent means "not set".
    pub signature: Option<String>,
    /// Display name used for the `From` header; absent means "not set".
    pub display_name: Option<String>,
}

impl SendConfig {
    /// Parse the outbound configuration.
    ///
    /// Invalid values degrade to `None`/defaults; problems are reported by
    /// [`validate_send_config`] so the read path never throws.
    #[must_use]
    pub fn from_config(config: &BTreeMap<String, String>) -> Self {
        let smtp_port = parse_port(read_config(config, SendConfigKeys::SMTP_PORT));
        let explicit_secure = read_config_bool(
            config,
            SendConfigKeys::SMTP_SECURE,
            default_smtp_secure(smtp_port),
        );
        Self {
            smtp_host: read_config(config, SendConfigKeys::SMTP_HOST).map(str::to_owned),
            smtp_port,
            // An explicit smtpSecure wins; otherwise 465 is implicit TLS and
            // 587/25 are STARTTLS, so `smtpPort=587` never means "TLS on 587".
            smtp_secure: explicit_secure,
            smtp_user: read_config(config, SendConfigKeys::SMTP_USER).map(str::to_owned),
            // Outbound redaction: a `user:pass@` embedded in a stored URL must
            // never come back through the read path.
            ews_url: ews_url_for_output(read_config(config, SendConfigKeys::EWS_URL)),
            auth_mode: read_config(config, SendConfigKeys::AUTH_MODE)
                .and_then(MailAuthMode::parse)
                .unwrap_or_default(),
            signature: read_config(config, SendConfigKeys::SIGNATURE).map(str::to_owned),
            display_name: read_config(config, SendConfigKeys::DISPLAY_NAME).map(str::to_owned),
        }
    }

    /// The port SMTP actually uses: explicit, else 465 (implicit TLS) or 587
    /// (STARTTLS).
    #[must_use]
    pub fn resolve_smtp_port(&self) -> u16 {
        self.smtp_port.unwrap_or(if self.smtp_secure {
            SMTP_PORT_IMPLICIT_TLS
        } else {
            SMTP_PORT_STARTTLS
        })
    }

    /// Whether any outbound channel is configured at all (SMTP or EWS).
    #[must_use]
    pub fn has_send_config(&self) -> bool {
        self.smtp_host.is_some() || self.ews_url.is_some()
    }
}

/// Report readable problems with the outbound configuration; empty means valid.
///
/// The contract: describe what is missing or malformed, never echo a value.
/// A plain-text credential field is reported by NAME only, and an EWS URL with
/// embedded credentials is rejected (not silently stripped) because stripping
/// would make the user believe the URL password works.
#[must_use]
pub fn validate_send_config(
    config: &BTreeMap<String, String>,
    provider: MailProvider,
) -> Vec<String> {
    let mut issues = Vec::new();

    for key in PLAINTEXT_SECRET_KEYS {
        if config.contains_key(key) {
            issues.push(format!(
                "发信配置里出现明文凭据字段「{key}」：密码/令牌必须存进加密 secret store，config 只放非敏字段"
            ));
        }
    }

    let port = read_config(config, SendConfigKeys::SMTP_PORT);
    if port.is_some() && parse_port(port).is_none() {
        issues.push(format!(
            "smtpPort 必须是 {SMTP_PORT_MIN}-{SMTP_PORT_MAX} 之间的整数"
        ));
    }

    let secure = read_config(config, SendConfigKeys::SMTP_SECURE);
    if let Some(secure) = secure
        && !is_boolean_token(secure)
    {
        issues.push("smtpSecure 只能是 true/false/1/0/yes/no/on/off".to_owned());
    }

    let auth_mode_raw = read_config(config, SendConfigKeys::AUTH_MODE);
    let auth_mode = auth_mode_raw.and_then(MailAuthMode::parse);
    if auth_mode_raw.is_some() && auth_mode.is_none() {
        issues.push(format!(
            "authMode 只能是 {}",
            MailAuthMode::ALL
                .iter()
                .map(|mode| mode.as_str())
                .collect::<Vec<_>>()
                .join("/")
        ));
    }

    let ews_url = read_config(config, SendConfigKeys::EWS_URL);
    if let Some(raw) = ews_url {
        match parse_http_url(raw) {
            None => issues.push("ewsUrl 不是合法的 http(s) URL".to_owned()),
            Some(url) => {
                if url.has_credentials() {
                    issues.push(
                        "ewsUrl 不能包含用户名或密码：凭据只能存进加密 secret store，URL 只填 https://<主机>/EWS/Exchange.asmx"
                            .to_owned(),
                    );
                }
                if url.scheme() == "http" {
                    issues.push("ewsUrl 应使用 https：Exchange 2016+ 默认拒绝明文 EWS".to_owned());
                }
            }
        }
    }

    if read_config(config, SendConfigKeys::SMTP_USER).is_some()
        && read_config(config, SendConfigKeys::SMTP_HOST).is_none()
    {
        issues.push("配置了 smtpUser 但缺少 smtpHost".to_owned());
    }

    if provider == MailProvider::Ews {
        if ews_url.is_none() {
            issues
                .push("本地 Exchange 账号缺少 ewsUrl（先跑 Autodiscover，或手工填写）".to_owned());
        }
        let mode = auth_mode.unwrap_or_default();
        if mode != MailAuthMode::Password && mode != MailAuthMode::Ntlm {
            issues.push("EWS 只支持 password/ntlm 认证（Kerberos/OAuth 未承诺）".to_owned());
        }
    }

    issues
}

/* --------------------------------- URLs ---------------------------------- */

/// A minimally parsed absolute `http`/`https` URL.
///
/// The `url` crate is not a dependency of this crate, and the only things the
/// mail layer needs are: scheme, host, port, path/query, and whether the URL
/// embeds credentials. Parsing is therefore deliberately strict — anything it
/// cannot classify with confidence is `None` (invalid), never a guess.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedHttpUrl {
    scheme: String,
    userinfo: Option<String>,
    host: String,
    port: Option<u16>,
    path: String,
    query: Option<String>,
}

impl ParsedHttpUrl {
    #[must_use]
    pub fn scheme(&self) -> &str {
        &self.scheme
    }

    /// Host without userinfo; IPv6 literals keep their brackets.
    #[must_use]
    pub fn host(&self) -> &str {
        &self.host
    }

    #[must_use]
    pub fn port(&self) -> Option<u16> {
        self.port
    }

    #[must_use]
    pub fn path(&self) -> &str {
        &self.path
    }

    /// Whether the URL embedded `user:pass@` (a credential leak if echoed).
    #[must_use]
    pub fn has_credentials(&self) -> bool {
        self.userinfo.is_some()
    }

    /// `scheme://host[:port]`, the identity used for same-origin checks.
    #[must_use]
    pub fn origin(&self) -> String {
        match self.port {
            Some(port) => format!("{}://{}:{port}", self.scheme, self.host),
            None => format!("{}://{}", self.scheme, self.host),
        }
    }

    /// The URL with any userinfo removed — safe to echo and to store.
    #[must_use]
    pub fn without_credentials(&self) -> String {
        let mut out = self.origin();
        out.push_str(&self.path);
        if let Some(query) = &self.query {
            out.push('?');
            out.push_str(query);
        }
        out
    }
}

/// Parse an absolute `http`/`https` URL; `None` when it is not one.
///
/// Credentials are *not* rejected here (callers decide: config validation
/// rejects them, the output path strips them).
#[must_use]
pub fn parse_http_url(raw: &str) -> Option<ParsedHttpUrl> {
    let raw = raw.trim();
    if raw.is_empty() || raw.chars().any(char::is_whitespace) {
        return None;
    }
    let (scheme, rest) = raw.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let (authority, remainder) = match rest.find(['/', '?', '#']) {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, ""),
    };
    if authority.is_empty() {
        return None;
    }

    let (userinfo, hostport) = match authority.rsplit_once('@') {
        Some((info, hostport)) => (Some(info.to_owned()), hostport),
        None => (None, authority),
    };

    let (host, port) = if let Some(after_bracket) = hostport.strip_prefix('[') {
        let end = after_bracket.find(']')?;
        let host = format!("[{}]", &after_bracket[..end]);
        let port_part = &after_bracket[end + 1..];
        let port = if port_part.is_empty() {
            None
        } else {
            Some(port_part.strip_prefix(':')?.parse::<u16>().ok()?)
        };
        (host, port)
    } else if let Some((host, port)) = hostport.rsplit_once(':') {
        (host.to_owned(), Some(port.parse::<u16>().ok()?))
    } else {
        (hostport.to_owned(), None)
    };
    if host.is_empty() || port == Some(0) {
        return None;
    }

    let without_fragment = remainder.split('#').next().unwrap_or("");
    let (path, query) = match without_fragment.split_once('?') {
        Some((path, query)) => (path.to_owned(), Some(query.to_owned())),
        None => (without_fragment.to_owned(), None),
    };
    let path = if path.is_empty() {
        "/".to_owned()
    } else {
        path
    };

    Some(ParsedHttpUrl {
        scheme,
        userinfo,
        host,
        port,
        path,
        query,
    })
}

/// A stored EWS URL with any userinfo stripped, for the read path.
///
/// Invalid URLs return `None`; [`validate_send_config`] is where the user hears
/// about it.
#[must_use]
pub fn ews_url_for_output(raw: Option<&str>) -> Option<String> {
    let raw = raw?;
    let url = parse_http_url(raw)?;
    Some(if url.has_credentials() {
        url.without_credentials()
    } else {
        raw.trim().to_owned()
    })
}

/* -------------------------------- helpers -------------------------------- */

/// Port 465 means implicit TLS; 587/25 mean STARTTLS (secure = false).
/// Unknown/absent ports fall back to the conservative implicit-TLS default
/// rather than silently downgrading to plaintext.
fn default_smtp_secure(port: Option<u16>) -> bool {
    match port {
        Some(SMTP_PORT_IMPLICIT_TLS) => true,
        Some(SMTP_PORT_STARTTLS) | Some(SMTP_PORT_PLAIN) => false,
        _ => true,
    }
}

/// Strict port parse: digits only, inside 1..=65535 (never clamped, so a typo
/// is reported instead of being read as a valid port).
fn parse_port(raw: Option<&str>) -> Option<u16> {
    let raw = raw?;
    if !raw.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    raw.parse::<u16>()
        .ok()
        .filter(|port| (SMTP_PORT_MIN..=SMTP_PORT_MAX).contains(port))
}

/// The boolean spellings configuration accepts; anything else is not a token.
fn is_boolean_token(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "1" | "0" | "true" | "false" | "yes" | "no" | "on" | "off"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect()
    }

    fn account(pairs: &[(&str, &str)], secret: &str) -> MailAccount {
        MailAccount::new(
            "acc-1",
            MailProvider::Ews,
            "user@corp.example.com",
            config(pairs),
            Secret::new(secret),
        )
    }

    #[test]
    fn config_readers_are_total() {
        let map = config(&[("host", "  imap.example.com "), ("blank", "   ")]);
        assert_eq!(read_config(&map, "host"), Some("imap.example.com"));
        assert_eq!(read_config(&map, "blank"), None);
        assert_eq!(read_config(&map, "missing"), None);

        let map = config(&[("limit", "500"), ("big", "999999"), ("bad", "12x")]);
        assert_eq!(read_config_int(&map, "limit", 1, 1000), Some(500));
        assert_eq!(read_config_int(&map, "big", 1, 1000), Some(1000));
        assert_eq!(read_config_int(&map, "bad", 1, 1000), None);
        assert_eq!(read_config_int(&map, "missing", 1, 1000), None);

        let map = config(&[
            ("yes", "YES"),
            ("no", "off"),
            ("garbage", "maybe"),
            ("one", "1"),
        ]);
        assert!(read_config_bool(&map, "yes", false));
        assert!(!read_config_bool(&map, "no", true));
        assert!(read_config_bool(&map, "garbage", true));
        assert!(read_config_bool(&map, "one", false));
        assert!(!read_config_bool(&map, "missing", false));
    }

    #[test]
    fn secret_never_renders_in_debug() {
        let secret = Secret::new("hunter2");
        assert_eq!(format!("{secret:?}"), "Secret(***)");
        assert!(!format!("{secret:?}").contains("hunter2"));
        assert_eq!(secret.expose(), "hunter2");
        assert!(Secret::new("").is_empty());

        let account = account(&[("password", "pasted-secret")], "hunter2");
        let debug = format!("{account:?}");
        assert!(!debug.contains("hunter2"));
        assert!(
            !debug.contains("pasted-secret"),
            "config secret leaked: {debug}"
        );
        assert!(debug.contains("Secret(***)"));
        assert_eq!(account.secret().expose(), "hunter2");
        assert_eq!(account.provider(), MailProvider::Ews);
        assert_eq!(account.email(), "user@corp.example.com");
        assert_eq!(account.id(), "acc-1");
    }

    #[test]
    fn send_config_infers_tls_from_the_port() {
        let implicit = SendConfig::from_config(&config(&[("smtpPort", "465")]));
        assert!(implicit.smtp_secure);
        assert_eq!(implicit.resolve_smtp_port(), 465);

        let starttls = SendConfig::from_config(&config(&[("smtpPort", "587")]));
        assert!(!starttls.smtp_secure);
        assert_eq!(starttls.resolve_smtp_port(), 587);

        let plain = SendConfig::from_config(&config(&[("smtpPort", "25")]));
        assert!(!plain.smtp_secure);

        let unknown_port = SendConfig::from_config(&config(&[("smtpPort", "2525")]));
        assert!(unknown_port.smtp_secure, "unknown ports stay conservative");
        assert_eq!(unknown_port.resolve_smtp_port(), 2525);

        let no_port = SendConfig::from_config(&BTreeMap::new());
        assert!(no_port.smtp_secure);
        assert_eq!(no_port.resolve_smtp_port(), 465);

        let explicit =
            SendConfig::from_config(&config(&[("smtpPort", "587"), ("smtpSecure", "true")]));
        assert!(
            explicit.smtp_secure,
            "explicit smtpSecure wins over the port"
        );
        assert_eq!(explicit.resolve_smtp_port(), 587);
    }

    #[test]
    fn send_config_defaults_and_optional_identity() {
        let empty = SendConfig::from_config(&BTreeMap::new());
        assert_eq!(empty.smtp_host, None);
        assert_eq!(empty.auth_mode, MailAuthMode::Password);
        assert_eq!(empty.signature, None);
        assert_eq!(empty.display_name, None);
        assert!(!empty.has_send_config());

        let full = SendConfig::from_config(&config(&[
            ("smtpHost", "smtp.example.com"),
            ("smtpUser", "user"),
            ("signature", "-- \n张三"),
            ("displayName", "张三"),
            ("authMode", "NTLM"),
        ]));
        assert_eq!(full.smtp_host.as_deref(), Some("smtp.example.com"));
        assert_eq!(full.auth_mode, MailAuthMode::Ntlm);
        assert_eq!(full.signature.as_deref(), Some("-- \n张三"));
        assert_eq!(full.display_name.as_deref(), Some("张三"));
        assert!(full.has_send_config());
    }

    #[test]
    fn ews_url_output_strips_credentials() {
        let cfg = SendConfig::from_config(&config(&[
            ("ewsUrl", "https://user:pass@mail.corp/EWS/Exchange.asmx"),
            ("authMode", "ntlm"),
        ]));
        let url = cfg.ews_url.expect("url");
        assert_eq!(url, "https://mail.corp/EWS/Exchange.asmx");
        assert!(!url.contains("user"));
        assert!(!url.contains("pass"));

        assert_eq!(
            ews_url_for_output(Some(" https://mail.corp/EWS/Exchange.asmx ")).as_deref(),
            Some("https://mail.corp/EWS/Exchange.asmx")
        );
        assert_eq!(ews_url_for_output(Some("not a url")), None);
        assert_eq!(ews_url_for_output(None), None);
    }

    #[test]
    fn clean_send_config_validates() {
        let issues = validate_send_config(
            &config(&[
                ("smtpHost", "smtp.example.com"),
                ("smtpPort", "587"),
                ("smtpSecure", "false"),
                ("smtpUser", "user"),
                ("authMode", "password"),
                ("signature", "张三"),
            ]),
            MailProvider::Imap,
        );
        assert!(issues.is_empty(), "{issues:?}");

        let ews = validate_send_config(
            &config(&[
                ("ewsUrl", "https://mail.corp/EWS/Exchange.asmx"),
                ("authMode", "ntlm"),
            ]),
            MailProvider::Ews,
        );
        assert!(ews.is_empty(), "{ews:?}");
    }

    #[test]
    fn validation_names_fields_without_echoing_values() {
        let issues = validate_send_config(
            &config(&[
                ("password", "hunter2"),
                ("smtpPort", "seventy"),
                ("smtpSecure", "perhaps"),
                ("authMode", "kerberos"),
                ("smtpUser", "user"),
            ]),
            MailProvider::Imap,
        );
        let joined = issues.join(" | ");
        assert!(joined.contains("password"), "{joined}");
        assert!(!joined.contains("hunter2"), "secret value leaked: {joined}");
        assert!(joined.contains("smtpPort"));
        assert!(joined.contains("smtpSecure"));
        assert!(joined.contains("authMode"));
        assert!(joined.contains("smtpHost"));
    }

    #[test]
    fn ews_url_validation_rejects_credentials_and_plaintext() {
        let insecure = validate_send_config(
            &config(&[("ewsUrl", "http://mail.corp/EWS/Exchange.asmx")]),
            MailProvider::Ews,
        );
        assert!(
            insecure.iter().any(|issue| issue.contains("https")),
            "{insecure:?}"
        );

        let credentials = validate_send_config(
            &config(&[("ewsUrl", "https://user:hunter2@mail.corp/EWS/Exchange.asmx")]),
            MailProvider::Ews,
        );
        let joined = credentials.join(" | ");
        assert!(joined.contains("不能包含用户名或密码"), "{joined}");
        assert!(!joined.contains("hunter2"), "credential leaked: {joined}");
        assert!(!joined.contains("mail.corp"), "URL echoed: {joined}");

        let malformed =
            validate_send_config(&config(&[("ewsUrl", "mail.corp/EWS")]), MailProvider::Ews);
        assert!(
            malformed
                .iter()
                .any(|issue| issue.contains("不是合法的 http(s) URL")),
            "{malformed:?}"
        );
    }

    #[test]
    fn ews_requires_url_and_password_or_ntlm() {
        let missing = validate_send_config(&BTreeMap::new(), MailProvider::Ews);
        assert!(
            missing.iter().any(|issue| issue.contains("缺少 ewsUrl")),
            "{missing:?}"
        );

        let oauth = validate_send_config(
            &config(&[
                ("ewsUrl", "https://mail.corp/EWS/Exchange.asmx"),
                ("authMode", "device-code"),
            ]),
            MailProvider::Ews,
        );
        assert!(
            oauth
                .iter()
                .any(|issue| issue.contains("只支持 password/ntlm")),
            "{oauth:?}"
        );
    }

    #[test]
    fn http_url_parsing_is_strict() {
        let url = parse_http_url("https://user:pass@mail.corp:8443/EWS/Exchange.asmx?wsdl=1#frag")
            .expect("valid url");
        assert_eq!(url.scheme(), "https");
        assert_eq!(url.host(), "mail.corp");
        assert_eq!(url.port(), Some(8443));
        assert_eq!(url.path(), "/EWS/Exchange.asmx");
        assert_eq!(url.origin(), "https://mail.corp:8443");
        assert!(url.has_credentials());
        assert_eq!(
            url.without_credentials(),
            "https://mail.corp:8443/EWS/Exchange.asmx?wsdl=1"
        );

        let bare_host = parse_http_url("http://example.com").expect("valid url");
        assert_eq!(bare_host.path(), "/");
        assert_eq!(bare_host.origin(), "http://example.com");
        assert!(!bare_host.has_credentials());

        let ipv6 = parse_http_url("https://[::1]:443/EWS").expect("ipv6 url");
        assert_eq!(ipv6.host(), "[::1]");
        assert_eq!(ipv6.port(), Some(443));

        for invalid in [
            "",
            "   ",
            "not a url",
            "mail.corp/EWS",
            "ftp://mail.corp/x",
            "https://",
            "https://mail.corp:0/x",
            "https://mail.corp:port/x",
            "https://mail corp/x",
        ] {
            assert_eq!(
                parse_http_url(invalid),
                None,
                "{invalid:?} should be invalid"
            );
        }
    }

    #[test]
    fn account_accessors_delegate_to_the_readers() {
        let account = account(
            &[
                ("smtpHost", "smtp.example.com"),
                ("smtpPort", "465"),
                ("smtpSecure", "true"),
                ("ewsUrl", "https://mail.corp/EWS/Exchange.asmx"),
            ],
            "hunter2",
        );
        assert_eq!(account.config_value("smtpHost"), Some("smtp.example.com"));
        assert_eq!(account.config_int("smtpPort", 1, 65_535), Some(465));
        assert!(account.send_config().has_send_config());
        assert!(account.validate_send_config().is_empty());
    }
}
