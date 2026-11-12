//! IMAP connection configuration read from an account's non-secret `config` map.
//!
//! Keys keep the v1.1 spellings (`packages/core/src/mail/imap.ts`) so a stored
//! account row is read without a translation table. `starttls`, `retries`,
//! `backoffMs`, `caFile`, `sentFolder` and `idleMinutes` are the additive IMAP
//! keys this adapter understands.
//!
//! Nothing here echoes a value: a missing field is reported by NAME, and the
//! password lives in [`crate::account::Secret`], never in this struct — so
//! `ImapConfig` is safe to `Debug`-print in a log line.

use std::path::PathBuf;
use std::time::Duration;

use crate::account::MailAccount;
use crate::errors::MailError;

/// Config keys understood by the IMAP adapter.
pub struct ImapConfigKeys;

impl ImapConfigKeys {
    /// Server host name (required).
    pub const HOST: &'static str = "host";
    /// Server port; defaults to 993 (implicit TLS) or 143 (STARTTLS/plain).
    pub const PORT: &'static str = "port";
    /// Require a TLS channel; default `true`.
    pub const TLS: &'static str = "tls";
    /// Force STARTTLS on the configured port (143 by default).
    pub const STARTTLS: &'static str = "starttls";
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
    /// PEM bundle of trust anchors for TLS; default = platform bundle.
    pub const CA_FILE: &'static str = "caFile";
    /// Explicit Sent folder path; default = the server's `\Sent` mailbox.
    pub const SENT_FOLDER: &'static str = "sentFolder";
    /// Minutes between IDLE refreshes; default 25.
    pub const IDLE_MINUTES: &'static str = "idleMinutes";
}

/// Port of implicit TLS (IMAPS).
pub const IMAP_PORT_IMPLICIT_TLS: u16 = 993;
/// Port that starts in the clear and expects STARTTLS.
pub const IMAP_PORT_STARTTLS: u16 = 143;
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
/// Default IDLE refresh in minutes.
pub const DEFAULT_IDLE_MINUTES: u64 = 25;

/// Reconnect delay ceiling, however many attempts are configured.
pub const MAX_BACKOFF: Duration = Duration::from_secs(30);

/// How the TLS channel is established.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImapSecurity {
    /// TLS from the first byte (port 993).
    Implicit,
    /// Plain connection upgraded with `STARTTLS` before `LOGIN` (port 143).
    StartTls,
    /// Explicitly configured plain-text session; the credential crosses the
    /// wire unencrypted, which is why the default is TLS.
    Plain,
}

impl ImapSecurity {
    /// Stable spelling for diagnostics and tests.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Implicit => "implicit-tls",
            Self::StartTls => "starttls",
            Self::Plain => "plain",
        }
    }
}

/// Resolved connection settings of one IMAP account.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImapConfig {
    /// Server host name.
    pub host: String,
    /// Server port.
    pub port: u16,
    /// TLS mode.
    pub security: ImapSecurity,
    /// Login name sent as `LOGIN`.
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
    /// Explicit Sent folder path, when the account overrides `\Sent`.
    pub sent_folder: Option<String>,
    /// IDLE refresh interval (RFC 2177 asks for at most 29 minutes).
    pub idle_refresh: Duration,
}

impl ImapConfig {
    /// Read the configuration of `account`.
    ///
    /// Only `host` is mandatory. A blank `user` falls back to the account
    /// address, an unparsable port to the protocol default, and an unknown
    /// `tls` token to `true` — the read path never rejects a stored row, it
    /// reports the one field that is genuinely missing.
    ///
    /// # Errors
    ///
    /// [`crate::errors::MailErrorCode::NotConfigured`] names `host` or `user`
    /// when the row genuinely lacks one; the value is never echoed.
    pub fn from_account(account: &MailAccount) -> Result<Self, MailError> {
        let host = account
            .config_value(ImapConfigKeys::HOST)
            .ok_or_else(|| MailError::not_configured("IMAP", "缺少 host（IMAP 服务器地址）"))?
            .to_owned();
        let tls = account.config_bool(ImapConfigKeys::TLS, true);
        let starttls = account.config_bool(ImapConfigKeys::STARTTLS, false);
        let explicit_port = account.config_int(ImapConfigKeys::PORT, 1, i64::from(u16::MAX));
        // `starttls` is the only key that selects the upgrade path: a port
        // number alone must not silently change how the session starts, so an
        // account that wants 143 + STARTTLS says so explicitly.
        let security = if starttls {
            ImapSecurity::StartTls
        } else if !tls {
            ImapSecurity::Plain
        } else {
            ImapSecurity::Implicit
        };
        let port = explicit_port.map_or_else(
            || match security {
                ImapSecurity::Implicit => IMAP_PORT_IMPLICIT_TLS,
                ImapSecurity::StartTls | ImapSecurity::Plain => IMAP_PORT_STARTTLS,
            },
            |value| u16::try_from(value).unwrap_or(IMAP_PORT_IMPLICIT_TLS),
        );
        let user = account
            .config_value(ImapConfigKeys::USER)
            .map_or_else(|| account.email().trim(), str::trim)
            .to_owned();
        if user.is_empty() {
            return Err(MailError::not_configured(
                "IMAP",
                "缺少 user（登录名），账号地址也为空",
            ));
        }
        let fetch_limit = account
            .config_int(ImapConfigKeys::FETCH_LIMIT, 1, i64::from(u32::MAX))
            .map_or(DEFAULT_FETCH_LIMIT, |value| {
                usize::try_from(value).unwrap_or(DEFAULT_FETCH_LIMIT)
            })
            .min(MAX_FETCH_LIMIT);
        let timeout_ms = account
            .config_int(ImapConfigKeys::TIMEOUT_MS, 1, i64::from(u32::MAX))
            .map_or(DEFAULT_TIMEOUT_MS, |value| {
                u64::try_from(value).unwrap_or(DEFAULT_TIMEOUT_MS)
            });
        let retries = account
            .config_int(ImapConfigKeys::RETRIES, 0, i64::from(u32::MAX))
            .map_or(DEFAULT_RETRIES, |value| {
                u32::try_from(value).unwrap_or(DEFAULT_RETRIES)
            });
        let backoff_ms = account
            .config_int(ImapConfigKeys::BACKOFF_MS, 1, i64::from(u32::MAX))
            .map_or(DEFAULT_BACKOFF_MS, |value| {
                u64::try_from(value).unwrap_or(DEFAULT_BACKOFF_MS)
            });
        let idle_minutes = account
            .config_int(ImapConfigKeys::IDLE_MINUTES, 1, 29)
            .map_or(DEFAULT_IDLE_MINUTES, |value| {
                u64::try_from(value).unwrap_or(DEFAULT_IDLE_MINUTES)
            });
        Ok(Self {
            host,
            port,
            security,
            user,
            fetch_limit,
            timeout: Duration::from_millis(timeout_ms),
            retries,
            backoff: Duration::from_millis(backoff_ms),
            ca_file: account
                .config_value(ImapConfigKeys::CA_FILE)
                .map(PathBuf::from),
            sent_folder: account
                .config_value(ImapConfigKeys::SENT_FOLDER)
                .map(str::to_owned),
            idle_refresh: Duration::from_secs(idle_minutes * 60),
        })
    }

    /// `host:port`, the spelling every error message uses.
    #[must_use]
    pub fn endpoint(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }

    /// Delay before reconnect attempt `attempt` (1-based).
    #[must_use]
    pub fn backoff_for(&self, attempt: u32) -> Duration {
        let factor = 1_u32.checked_shl(attempt.saturating_sub(1)).unwrap_or(u32::MAX);
        self.backoff.saturating_mul(factor).min(MAX_BACKOFF)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::types::MailProvider;

    fn account(pairs: &[(&str, &str)]) -> MailAccount {
        let config: BTreeMap<String, String> = pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect();
        MailAccount::new(
            "acc-1",
            MailProvider::Imap,
            "me@example.com",
            config,
            "hunter2",
        )
    }

    #[test]
    fn implicit_tls_is_the_default() {
        let config = ImapConfig::from_account(&account(&[("host", "imap.example.com")]))
            .expect("config");
        assert_eq!(config.port, IMAP_PORT_IMPLICIT_TLS);
        assert_eq!(config.security, ImapSecurity::Implicit);
        assert_eq!(config.user, "me@example.com");
        assert_eq!(config.endpoint(), "imap.example.com:993");
    }

    #[test]
    fn starttls_is_selected_by_its_own_key() {
        let config = ImapConfig::from_account(&account(&[
            ("host", "imap.example.com"),
            ("port", "143"),
            ("starttls", "true"),
        ]))
        .expect("config");
        assert_eq!(config.port, IMAP_PORT_STARTTLS);
        assert_eq!(config.security, ImapSecurity::StartTls);

        // A bare port keeps the implicit-TLS default: the port number alone
        // must not change how the session starts.
        let implicit = ImapConfig::from_account(&account(&[
            ("host", "imap.example.com"),
            ("port", "143"),
        ]))
        .expect("config");
        assert_eq!(implicit.security, ImapSecurity::Implicit);
    }

    #[test]
    fn explicit_starttls_and_plain_win_over_the_port_rule() {
        let starttls = ImapConfig::from_account(&account(&[
            ("host", "imap.example.com"),
            ("port", "1993"),
            ("starttls", "on"),
        ]))
        .expect("config");
        assert_eq!(starttls.security, ImapSecurity::StartTls);

        let plain = ImapConfig::from_account(&account(&[
            ("host", "imap.example.com"),
            ("tls", "false"),
        ]))
        .expect("config");
        assert_eq!(plain.security, ImapSecurity::Plain);
    }

    #[test]
    fn explicit_values_are_clamped() {
        let config = ImapConfig::from_account(&account(&[
            ("host", "  imap.example.com  "),
            ("user", " alt@example.com "),
            ("fetchLimit", "9000"),
            ("timeoutMs", "1500"),
            ("retries", "5"),
            ("backoffMs", "100"),
            ("idleMinutes", "999"),
            ("sentFolder", "Sent Items"),
        ]))
        .expect("config");
        assert_eq!(config.host, "imap.example.com");
        assert_eq!(config.user, "alt@example.com");
        assert_eq!(config.fetch_limit, MAX_FETCH_LIMIT);
        assert_eq!(config.timeout, Duration::from_millis(1500));
        assert_eq!(config.retries, 5);
        assert_eq!(config.backoff, Duration::from_millis(100));
        assert_eq!(config.idle_refresh, Duration::from_secs(29 * 60));
        assert_eq!(config.sent_folder.as_deref(), Some("Sent Items"));
    }

    #[test]
    fn missing_host_is_reported_by_name_only() {
        let error = ImapConfig::from_account(&account(&[("port", "993")])).expect_err("no host");
        assert_eq!(error.code(), crate::errors::MailErrorCode::NotConfigured);
        assert!(error.message().contains("host"), "{}", error.message());
        assert!(!error.message().contains("hunter2"));
    }

    #[test]
    fn backoff_doubles_and_caps() {
        let config = ImapConfig::from_account(&account(&[
            ("host", "imap.example.com"),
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
        let config = ImapConfig::from_account(&account(&[("host", "imap.example.com")]))
            .expect("config");
        assert!(!format!("{config:?}").contains("hunter2"));
    }
}
