//! IMAP client backend (AC-M1-04).
//!
//! See [`source`] for the [`crate::types::MailSource`] implementation,
//! [`config`] for the account keys, [`idle`] for the push subscription and
//! [`client`] for session/retry/error handling.

mod client;
mod config;
mod decode;
mod idle;
mod internal_date;
mod source;
mod transport;

#[cfg(test)]
mod fake;
#[cfg(test)]
mod tests;

pub use config::{
    DEFAULT_BACKOFF_MS, DEFAULT_FETCH_LIMIT, DEFAULT_IDLE_MINUTES, DEFAULT_RETRIES,
    DEFAULT_TIMEOUT_MS, IMAP_PORT_IMPLICIT_TLS, IMAP_PORT_STARTTLS, ImapConfig, ImapConfigKeys,
    ImapSecurity, MAX_BACKOFF, MAX_FETCH_LIMIT,
};
pub use source::{IMAP_INBOX, IMAP_SENT_FALLBACK, ImapSource};
