//! POP3 connection configuration read from an account's non-secret `config` map.
//!
//! Keys keep the v1.1 spellings (`packages/core/src/mail/pop3.ts`) so a stored
//! account row is read without a translation table. Three keys are additive:
//! `retries`/`backoffMs` size the reconnect loop, and `caFile` pins the trust
//! anchors when a server uses a corporate CA (without it the platform bundle is
//! used).
//!
//! Nothing here ever echoes a value: a missing field is reported by NAME, and
//! the password lives in [`crate::account::Secret`], never in this struct — so
//! `Pop3Config` is safe to `Debug`-print in a log line.

use std::path::PathBuf;
use std::time::Duration;

use crate::account::MailAccount;
use crate::errors::MailError;

/// Config keys understood by the POP3 adapter.
pub struct Pop3ConfigKeys;

impl Pop3ConfigKeys {
    /// Server host name (required).
    pub const HOST: &'static str = "host";
    /// Server port; defaults to 995 (TLS) or 110 (plain).
    pub const PORT: &'static str = "port";
    /// Implicit-TLS switch; default `true`.
    pub const TLS: &'static str = "tls";
    /// Login name; defaults to the account address.
    pub const USER: &'static str = "user";
    /// Messages fetched per pass when the caller states no limit; default 200.
    pub const FETCH_LIMIT: &'static str = "fetchLimit";
    /// Socket read/write timeout in milliseconds; default 30 000.
    pub const TIMEOUT_MS: &'static str = "timeoutMs";
    /// Reconnect attempts after a retryable failure; default 3.
    pub const RETRIES: &'static str = "retries";
    /// First reconnect delay in milliseconds (doubled per attempt); default 250.
    pub const BACKOFF_MS: &'static str = "backoffMs";
    /// PEM bundle of extra trust anchors for TLS; default = platform bundle.
    pub const CA_FILE: &'static str = "caFile";
}

/// Port of implicit TLS (POP3S).
pub const POP3_PORT_IMPLICIT_TLS: u16 = 995;
/// Port of plain POP3; the server must offer STARTTLS for a private channel.
pub const POP3_PORT_PLAIN: u16 = 110;
/// Default messages per fetch pass.
pub const DEFAULT_FETCH_LIMIT: usize = 200;
/// Largest fetch limit a caller may configure.
pub const MAX_FETCH_LIMIT: usize = 5_000;
/// Default socket timeout.
pub const DEFAULT_TIMEOUT_MS: u64 = 30_000;
/// Default reconnect attempts.
pub const DEFAULT_RETRIES: u32 = 3;
/// Default first reconnect delay.
pub const DEFAULT_BACKOFF_MS: u64 = 250;

/// Resolved connection settings of one POP3 account.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pop3Config {
    /// Server host name.
    pub host: String,
    /// Server port.
    pub port: u16,
    /// Implicit TLS on the socket (POP3S); `false` is a plain-text session.
    pub tls: bool,
    /// Login name sent as `USER`.
    pub user: String,
    /// Messages per fetch pass when the caller states no limit.
    pub fetch_limit: usize,
    /// Socket read/write timeout.
    pub timeout: Duration,
    /// Reconnect attempts after a retryable failure.
    pub retries: u32,
    /// First reconnect delay; doubled per attempt, capped at [`MAX_BACKOFF`].
    pub backoff: Duration,
    /// Explicit PEM trust bundle; `None` means the platform bundle.
    pub ca_file: Option<PathBuf>,
}

/// Reconnect delay ceiling, however many attempts are configured.
pub const MAX_BACKOFF: Duration = Duration::from_secs(30);

impl Pop3Config {
    /// Read the configuration of `account`.
    ///
    /// Only `host` is mandatory. A blank `user` falls back to the account
    /// address, an unparsable port to the protocol default, and an unknown
    /// `tls` token to `true` — the read path never rejects a stored row, it
    /// reports the one field that is genuinely missing.
    pub fn from_account(account: &MailAccount) -> Result<Self, MailError> {
        let host = account
            .config_value(Pop3ConfigKeys::HOST)
            .ok_or_else(|| MailError::not_configured("POP3", "缺少 host（POP3 服务器地址）"))?
            .to_owned();
        let tls = account.config_bool(Pop3ConfigKeys::TLS, true);
        let port = account
            .config_int(Pop3ConfigKeys::PORT, 1, i64::from(u16::MAX))
            .map_or_else(
                || {
                    if tls {
                        POP3_PORT_IMPLICIT_TLS
                    } else {
                        POP3_PORT_PLAIN
                    }
                },
                |value| u16::try_from(value).unwrap_or(POP3_PORT_IMPLICIT_TLS),
            );
        let user = account
            .config_value(Pop3ConfigKeys::USER)
            .map_or_else(|| account.email().trim(), str::trim)
            .to_owned();
        if user.is_empty() {
            return Err(MailError::not_configured(
                "POP3",
                "缺少 user（登录名），账号地址也为空",
            ));
        }
        // The v1.1 `smtpUser` key is deliberately NOT a fallback: submission
        // auth and mailbox auth are separate credentials, and silently reusing
        // one would mask a misconfigured account.
        let fetch_limit = account
            .config_int(
                Pop3ConfigKeys::FETCH_LIMIT,
                1,
                i64::try_from(MAX_FETCH_LIMIT).unwrap_or(i64::MAX),
            )
            .map_or(DEFAULT_FETCH_LIMIT, |value| {
                usize::try_from(value).unwrap_or(DEFAULT_FETCH_LIMIT)
            });
        let timeout = Duration::from_millis(
            account
                .config_int(Pop3ConfigKeys::TIMEOUT_MS, 1_000, 600_000)
                .map_or(DEFAULT_TIMEOUT_MS, |value| {
                    u64::try_from(value).unwrap_or(DEFAULT_TIMEOUT_MS)
                }),
        );
        let retries = account
            .config_int(Pop3ConfigKeys::RETRIES, 0, 10)
            .map_or(DEFAULT_RETRIES, |value| u32::try_from(value).unwrap_or(0));
        let backoff = Duration::from_millis(
            account
                .config_int(Pop3ConfigKeys::BACKOFF_MS, 0, 60_000)
                .map_or(DEFAULT_BACKOFF_MS, |value| {
                    u64::try_from(value).unwrap_or(DEFAULT_BACKOFF_MS)
                }),
        )
        .min(MAX_BACKOFF);
        let ca_file = account
            .config_value(Pop3ConfigKeys::CA_FILE)
            .map(PathBuf::from);
        Ok(Self {
            host,
            port,
            tls,
            user,
            fetch_limit,
            timeout,
            retries,
            backoff,
            ca_file,
        })
    }

    /// Delay before reconnect attempt `attempt` (1-based): `backoff * 2^(n-1)`,
    /// capped at [`MAX_BACKOFF`].
    #[must_use]
    pub fn backoff_for(&self, attempt: u32) -> Duration {
        let shift = attempt.saturating_sub(1).min(16);
        self.backoff.saturating_mul(1_u32 << shift).min(MAX_BACKOFF)
    }

    /// The `host:port` label used in error messages.
    #[must_use]
    pub fn endpoint(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::types::MailProvider;

    fn account(config: &[(&str, &str)]) -> MailAccount {
        let map = config
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect::<BTreeMap<_, _>>();
        MailAccount::new(
            "acc-1",
            MailProvider::Pop3,
            "me@example.com",
            map,
            "hunter2",
        )
    }

    #[test]
    fn defaults_follow_the_tls_switch() {
        let secure =
            Pop3Config::from_account(&account(&[("host", "pop.example.com")])).expect("config");
        assert_eq!(secure.port, POP3_PORT_IMPLICIT_TLS);
        assert!(secure.tls);
        assert_eq!(secure.user, "me@example.com");
        assert_eq!(secure.fetch_limit, DEFAULT_FETCH_LIMIT);
        assert_eq!(secure.timeout, Duration::from_millis(DEFAULT_TIMEOUT_MS));
        assert_eq!(secure.retries, DEFAULT_RETRIES);

        let plain =
            Pop3Config::from_account(&account(&[("host", "pop.example.com"), ("tls", "false")]))
                .expect("config");
        assert_eq!(plain.port, POP3_PORT_PLAIN);
        assert!(!plain.tls);
    }

    #[test]
    fn explicit_values_win_and_are_clamped() {
        let config = Pop3Config::from_account(&account(&[
            ("host", "  pop.example.com  "),
            ("port", "1100"),
            ("tls", "on"),
            ("user", " alt@example.com "),
            ("fetchLimit", "9000"),
            ("timeoutMs", "1500"),
            ("retries", "5"),
            ("backoffMs", "100"),
        ]))
        .expect("config");
        assert_eq!(config.host, "pop.example.com");
        assert_eq!(config.port, 1100);
        assert!(config.tls);
        assert_eq!(config.user, "alt@example.com");
        assert_eq!(config.fetch_limit, MAX_FETCH_LIMIT);
        assert_eq!(config.timeout, Duration::from_millis(1500));
        assert_eq!(config.retries, 5);
        assert_eq!(config.backoff, Duration::from_millis(100));
        assert_eq!(config.endpoint(), "pop.example.com:1100");
    }

    #[test]
    fn missing_host_is_reported_by_name_only() {
        let error = Pop3Config::from_account(&account(&[("port", "995")])).expect_err("no host");
        assert_eq!(error.code(), crate::errors::MailErrorCode::NotConfigured);
        assert!(error.message().contains("host"), "{}", error.message());
        assert!(!error.message().contains("hunter2"));
    }

    #[test]
    fn backoff_doubles_and_caps() {
        let config = Pop3Config::from_account(&account(&[
            ("host", "pop.example.com"),
            ("backoffMs", "250"),
        ]))
        .expect("config");
        assert_eq!(config.backoff_for(1), Duration::from_millis(250));
        assert_eq!(config.backoff_for(2), Duration::from_millis(500));
        assert_eq!(config.backoff_for(3), Duration::from_millis(1_000));
        assert_eq!(config.backoff_for(99), MAX_BACKOFF);
    }

    #[test]
    fn config_debug_never_contains_a_secret() {
        let config =
            Pop3Config::from_account(&account(&[("host", "pop.example.com")])).expect("config");
        assert!(!format!("{config:?}").contains("hunter2"));
    }
}
