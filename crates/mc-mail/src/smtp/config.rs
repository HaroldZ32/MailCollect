//! SMTP connection settings parsed from a [`MailAccount`].
//!
//! Only non-secret values live here: the password stays in
//! [`crate::account::Secret`] and is handed to exactly one AUTH command. The
//! parser is total for optional values (a malformed timeout falls back to the
//! default) and reports only what makes a submission impossible.

use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

use crate::account::{MailAccount, SendConfigKeys};
use crate::errors::MailError;
use crate::types::MailAuthMode;

/// Default socket read/write timeout for one SMTP command.
pub const DEFAULT_SMTP_TIMEOUT_MS: u64 = 30_000;

/// Upper bound accepted for `timeoutMs`.
pub const MAX_SMTP_TIMEOUT_MS: u64 = 300_000;

/// The `MailAccount.config` keys that make up the SMTP submission settings.
pub struct SmtpConfigKeys;

impl SmtpConfigKeys {
    /// SMTP server host (required).
    pub const HOST: &'static str = SendConfigKeys::SMTP_HOST;
    /// SMTP port; defaults to 465 (implicit TLS) or 587 (STARTTLS).
    pub const PORT: &'static str = SendConfigKeys::SMTP_PORT;
    /// Implicit-TLS switch; defaults from the port.
    pub const SECURE: &'static str = SendConfigKeys::SMTP_SECURE;
    /// Login name; defaults to the account address.
    pub const USER: &'static str = SendConfigKeys::SMTP_USER;
    /// Socket timeout in milliseconds; default 30 000.
    pub const TIMEOUT_MS: &'static str = "timeoutMs";
    /// PEM bundle of extra trust anchors for TLS; default = platform bundle.
    pub const CA_FILE: &'static str = "caFile";
    /// HELO/EHLO domain; default `localhost`.
    pub const HELO_DOMAIN: &'static str = "heloDomain";
}

/// How the submission channel is secured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SmtpSecurity {
    /// TLS starts before the server greeting (SMTPS, default port 465).
    ImplicitTls,
    /// Plain connect, then mandatory STARTTLS upgrade (ports 587/25).
    StartTls,
}

impl SmtpSecurity {
    /// The default port for this security mode.
    #[must_use]
    pub const fn default_port(self) -> u16 {
        match self {
            Self::ImplicitTls => crate::account::SMTP_PORT_IMPLICIT_TLS,
            Self::StartTls => crate::account::SMTP_PORT_STARTTLS,
        }
    }

    /// Stable spelling for diagnostics.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ImplicitTls => "implicit-tls",
            Self::StartTls => "starttls",
        }
    }
}

/// One resolved SMTP submission configuration (never contains the password).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SmtpConfig {
    /// SMTP server host.
    pub host: String,
    /// SMTP server port.
    pub port: u16,
    /// TLS mode.
    pub security: SmtpSecurity,
    /// Login name sent by AUTH (defaults to the account address).
    pub username: String,
    /// Display name used for the `From` header when the UI did not override it.
    pub display_name: Option<String>,
    /// Socket read/write timeout.
    pub timeout: Duration,
    /// Optional PEM trust bundle.
    pub ca_file: Option<PathBuf>,
    /// EHLO domain.
    pub helo_domain: String,
}

impl SmtpConfig {
    /// Parse the submission configuration of `account`.
    ///
    /// # Errors
    ///
    /// * [`MailError`] `not_configured` when `smtpHost` is missing or the
    ///   login/password pair is incomplete.
    /// * [`MailError`] `unsupported` for OAuth2 / device-code / NTLM accounts:
    ///   XOAUTH2 is an extension point this build does not promise.
    pub fn from_account(account: &MailAccount) -> Result<Self, MailError> {
        let send = account.send_config();
        match send.auth_mode {
            MailAuthMode::Password => {}
            MailAuthMode::Oauth2 | MailAuthMode::DeviceCode => {
                return Err(MailError::unsupported(
                    "SMTP XOAUTH2",
                    "当前版本只支持 AUTH PLAIN/LOGIN；XOAUTH2 是后续扩展点",
                ));
            }
            MailAuthMode::Ntlm => {
                return Err(MailError::unsupported(
                    "SMTP NTLM",
                    "当前版本只支持 AUTH PLAIN/LOGIN",
                ));
            }
        }

        let host = send
            .smtp_host
            .as_deref()
            .map(str::trim)
            .filter(|host| !host.is_empty())
            .ok_or_else(|| {
                MailError::not_configured("SMTP", "账号配置缺少 smtpHost（发件服务器地址）")
            })?;
        if host.contains(['\r', '\n']) {
            return Err(MailError::not_configured(
                "SMTP",
                "smtpHost 含有非法控制字符",
            ));
        }

        let port = send.resolve_smtp_port();
        if port == 0 {
            return Err(MailError::not_configured("SMTP", "smtpPort 不合法"));
        }
        let security = if send.smtp_secure {
            SmtpSecurity::ImplicitTls
        } else {
            SmtpSecurity::StartTls
        };

        let username = send
            .smtp_user
            .as_deref()
            .map(str::trim)
            .filter(|user| !user.is_empty())
            .unwrap_or_else(|| account.email())
            .to_owned();

        let timeout_ms = account
            .config_int(SmtpConfigKeys::TIMEOUT_MS, 1, MAX_SMTP_TIMEOUT_MS as i64)
            .map_or(DEFAULT_SMTP_TIMEOUT_MS, |value| value as u64);

        let ca_file = account
            .config_value(SmtpConfigKeys::CA_FILE)
            .map(PathBuf::from);

        let helo_domain = account
            .config_value(SmtpConfigKeys::HELO_DOMAIN)
            .map(str::to_owned)
            .unwrap_or_else(|| "localhost".to_owned());

        Ok(Self {
            host: host.to_owned(),
            port,
            security,
            username,
            display_name: send.display_name,
            timeout: Duration::from_millis(timeout_ms),
            ca_file,
            helo_domain,
        })
    }

    /// `host:port`, safe to print (no credentials).
    #[must_use]
    pub fn endpoint(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }
}

impl fmt::Display for SmtpConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{} ({}, user {})",
            self.endpoint(),
            self.security.as_str(),
            self.username
        )
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use crate::account::MailAccount;
    use crate::errors::MailErrorCode;
    use crate::types::MailProvider;

    use super::{DEFAULT_SMTP_TIMEOUT_MS, SmtpConfig, SmtpSecurity};

    fn account(pairs: &[(&str, &str)]) -> MailAccount {
        let config: BTreeMap<String, String> = pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect();
        MailAccount::new(
            "acc-1",
            MailProvider::Imap,
            "user@example.com",
            config,
            "hunter2",
        )
    }

    #[test]
    fn ports_select_the_security_mode() {
        let implicit = SmtpConfig::from_account(&account(&[("smtpHost", "smtp.example.com")]))
            .expect("implicit default");
        assert_eq!(implicit.port, 465);
        assert_eq!(implicit.security, SmtpSecurity::ImplicitTls);
        assert_eq!(implicit.username, "user@example.com");
        assert_eq!(
            implicit.timeout.as_millis(),
            DEFAULT_SMTP_TIMEOUT_MS as u128
        );

        let starttls = SmtpConfig::from_account(&account(&[
            ("smtpHost", "smtp.example.com"),
            ("smtpPort", "587"),
        ]))
        .expect("starttls default");
        assert_eq!(starttls.port, 587);
        assert_eq!(starttls.security, SmtpSecurity::StartTls);

        let plain_port = SmtpConfig::from_account(&account(&[
            ("smtpHost", "smtp.example.com"),
            ("smtpPort", "25"),
        ]))
        .expect("port 25");
        assert_eq!(plain_port.security, SmtpSecurity::StartTls);
    }

    #[test]
    fn missing_host_is_a_typed_configuration_error() {
        let error =
            SmtpConfig::from_account(&account(&[("smtpHost", "   ")])).expect_err("no host");
        assert_eq!(error.code(), MailErrorCode::NotConfigured);
        assert!(!error.message().contains("smtp.example.com"));
    }

    #[test]
    fn oauth_and_ntlm_are_explicitly_unsupported() {
        for mode in ["oauth2", "device-code", "ntlm"] {
            let error = SmtpConfig::from_account(&account(&[
                ("smtpHost", "smtp.example.com"),
                ("authMode", mode),
            ]))
            .expect_err("unsupported auth mode");
            assert_eq!(error.code(), MailErrorCode::Unsupported, "{mode}");
            assert!(!error.retryable(), "{mode}");
        }
    }

    #[test]
    fn timeout_is_clamped_and_ca_file_is_read() {
        let config = SmtpConfig::from_account(&account(&[
            ("smtpHost", "smtp.example.com"),
            ("timeoutMs", "999999"),
            ("caFile", "/tmp/ca.pem"),
        ]))
        .expect("config");
        assert_eq!(
            config.timeout.as_millis(),
            super::MAX_SMTP_TIMEOUT_MS as u128
        );
        assert_eq!(
            config.ca_file.as_deref(),
            Some(std::path::Path::new("/tmp/ca.pem"))
        );
    }

    #[test]
    fn the_endpoint_never_contains_the_password() {
        let config = SmtpConfig::from_account(&account(&[("smtpHost", "smtp.example.com")]))
            .expect("config");
        assert!(!format!("{config:?}").contains("hunter2"));
        assert!(!config.to_string().contains("hunter2"));
    }
}
