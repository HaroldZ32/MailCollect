//! SMTP submission backend (AC-M1-05).
//!
//! Ports the v1.1 submission path onto a blocking RFC 5321 session driven from
//! [`tokio::task::spawn_blocking`], the same shape as the POP3 adapter: a
//! submission is a short command/reply dialogue with no server push, so a
//! blocking session is simpler to audit than an async state machine and
//! `rustls::StreamOwned` supplies TLS without a second runtime bridge.
//!
//! ## Transport security
//!
//! * **Implicit TLS** (`smtpSecure = true`, default port 465) starts TLS before
//!   the greeting is read.
//! * **STARTTLS** (`smtpSecure = false`, ports 587/25) requires the server to
//!   advertise `STARTTLS` and refuses to continue in plain text otherwise —
//!   there is no silent downgrade.
//! * Trust anchors come from the account's `caFile` when configured, else the
//!   platform PEM bundle; TLS with no usable trust anchor is a typed
//!   `not_configured` error, never "accept anything". (Windows ships no PEM
//!   bundle, so a `caFile` is required there until a platform verifier becomes
//!   an allowed dependency — a `Cargo.toml` decision outside this module.)
//!
//! ## Authentication
//!
//! `AUTH PLAIN` and `AUTH LOGIN` only, chosen from the EHLO capability list
//! (PLAIN preferred). XOAUTH2 is an explicit extension point: an account whose
//! `authMode` is `oauth2`, `device-code` or `ntlm` gets a typed `unsupported`
//! error, never an attempt with a password.
//!
//! ## Errors and secrets
//!
//! Every failure is a [`crate::errors::MailError`]: connection/timeout
//! (`network`), credential rejection (`auth`), protocol violation (`protocol`)
//! or missing configuration (`not_configured`). The password is revealed only
//! when writing the AUTH line, and every message leaving this module is
//! re-redacted against it.
//!
//! ## What it does not do
//!
//! No XOAUTH2, no NTLM, no pipelining, no DSN and no queueing: retries, the
//! outbox and the Sent mirror belong to the send dispatcher and the workers.

mod client;
mod config;
mod transport;

#[cfg(test)]
mod fake;
#[cfg(test)]
mod tests;

pub use client::{SmtpClient, SmtpEnvelope, SmtpReceipt, SmtpRejection};
pub use config::{
    DEFAULT_SMTP_TIMEOUT_MS, MAX_SMTP_TIMEOUT_MS, SmtpConfig, SmtpConfigKeys, SmtpSecurity,
};
