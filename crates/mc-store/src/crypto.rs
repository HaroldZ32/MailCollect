//! AES-256-GCM encryption of secrets at rest.
//!
//! All credentials the application stores — IMAP/POP3/SMTP passwords, EWS
//! credentials, Graph refresh tokens and LLM API keys — are sealed with
//! AES-256-GCM before they reach SQLite and are stored as a versioned text
//! envelope:
//!
//! ```text
//! v1:<nonce, base64>:<tag, base64>:<ciphertext, base64>
//! ```
//!
//! Every payload gets a fresh 96-bit nonce from the operating system CSPRNG,
//! so encrypting the same plaintext twice never produces the same envelope. A
//! database `NULL` or empty string decrypts to the empty string on purpose:
//! accounts without a password (a Graph device-code account has nothing to
//! paste) are stored empty and must not fail an account listing. That special
//! case applies only to the *whole payload*: an empty ciphertext inside an
//! otherwise well-formed envelope is authenticated like any other ciphertext, so
//! a forged or truncated envelope fails authentication instead of silently
//! becoming an empty secret. Encrypting the empty string still round-trips,
//! because AES-GCM authenticates an empty plaintext with its tag.
//!
//! # Master key
//!
//! [`SecretKey`] is either generated or loaded from `<data_dir>/secret.key`.
//! The file holds the base64 key plus a newline, is created with mode `0600`,
//! and its permissions are re-tightened on every load if group/other access was
//! granted (a stricter mode such as `0400` is left alone). A corrupt file
//! (wrong number of bytes, invalid base64, non-UTF-8) is reported as a typed
//! error rather than silently replaced — replacing it would make every stored
//! secret undecryptable.
//!
//! Writes are crash-safe: the key is written to a same-directory temporary file
//! that is fsynced and then linked or renamed into place atomically, after which
//! the parent directory is fsynced. Leftover temporaries older than a minute are
//! discarded on load. The key file is opened with `O_NOFOLLOW` and inspected,
//! read and `chmod`-ed through that handle, so a symlink swapped in after the
//! existence check cannot redirect the read.
//!
//! An OS keyring is supported as an optional *seam*: [`KeySource`] accepts any
//! [`KeyringBackend`] implementation (the desktop layer can wire Linux
//! Secret Service, macOS Keychain or the Windows Credential Manager) and always
//! keeps the `0600` key file as the fallback, which is the only option on a
//! headless Linux host where no keyring session exists. When the keyring is
//! unavailable the file is used and the failure is logged as a typed warning.
//! If the keyring and the file both exist but hold *different* keys the result
//! is [`CryptoError::KeyMismatch`]: picking one silently would orphan every
//! secret encrypted under the other.
//!
//! # Leakage rules
//!
//! Plaintext never appears in an error, in a log line or in `Debug` output.
//! [`CryptoError`] carries only a typed reason (and, for I/O, the operation and
//! the OS error — never the key or the payload), [`SecretKey`]'s `Debug` impl
//! prints `SecretKey(***)`, [`Redactor`]'s prints only the secret count, and
//! [`redact`]/[`Redactor`] scrub secret substrings — plain, base64 (standard and
//! URL-safe, padded and unpadded), percent-encoded, and base64 tokens that
//! decode to a string containing the secret, such as the `AUTHENTICATE PLAIN`
//! payload — out of protocol errors before they are shown or logged.
//!
//! # Best-effort wiping
//!
//! [`SecretKey`] zeroes its bytes on drop, and the decoded/base64 key buffers
//! used while loading are zeroed with a non-elidable write. Wiping is
//! best-effort, not a guarantee: `Aes256Gcm` cipher instances and any copies a
//! caller makes live in memory until they are dropped, and the `zeroize`
//! feature of the frozen `aes-gcm` dependency is not enabled in the workspace
//! manifest (enabling it is a manifest change outside this module). The bound
//! is therefore: this module never intentionally retains key material, but the
//! allocator, the OS page cache and third-party internals may still hold copies.

use std::fmt;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use aes_gcm::aead::{Aead, Generate, Nonce as AeadNonce};
use aes_gcm::{Aes256Gcm, KeyInit};
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};

/// Name of the master-key file inside the data directory.
pub const KEY_FILE_NAME: &str = "secret.key";

/// AES-256 key length in bytes.
pub const KEY_LEN: usize = 32;

/// Version prefix of the stored secret envelope.
pub const PAYLOAD_VERSION: &str = "v1";

/// Placeholder emitted by the redaction helpers.
pub const REDACTED: &str = "***";

/// AES-GCM nonce length in bytes (96 bits, the NIST-recommended size).
const NONCE_LEN: usize = 12;

/// AES-GCM authentication tag length in bytes.
const TAG_LEN: usize = 16;

/// Unix mode the key file must have: owner read/write, nobody else anything.
#[cfg(unix)]
const KEY_FILE_MODE: u32 = 0o600;

/// Shortest base64-looking run worth decoding during token redaction.
const MIN_ENCODED_TOKEN: usize = 8;

/// Only secrets at least this long are considered in decoded tokens; shorter
/// ones are still scrubbed in their plain/encoded forms.
const MIN_TOKEN_SECRET: usize = 3;

/// How long a temporary key file may linger before a load sweeps it.
const STALE_TEMP_AGE: Duration = Duration::from_secs(60);

#[cfg(any(target_os = "linux", target_os = "android"))]
const O_NOFOLLOW: i32 = 0o400000;

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
))]
const O_NOFOLLOW: i32 = 0x0100;

#[cfg(all(
    unix,
    not(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))
))]
const O_NOFOLLOW: i32 = 0;

/// A typed failure from the secret store.
///
/// No variant carries key bytes, ciphertext or plaintext: the values are only
/// lengths, operations and OS error kinds. This makes every variant safe to log
/// and safe to return over the API.
#[derive(Debug, thiserror::Error)]
pub enum CryptoError {
    /// The key file decoded to a number of bytes other than [`KEY_LEN`].
    #[error("secret key file is corrupt ({found} bytes, expected {KEY_LEN})")]
    CorruptKey {
        /// Number of bytes the file decoded to.
        found: usize,
    },
    /// The key file path exists but is not a regular file (a directory or a
    /// symlink), which is treated as tampering.
    #[error("secret key file is not a regular file")]
    KeyFileNotRegular,
    /// The key file is not valid UTF-8 or does not contain valid base64.
    #[error("secret key file does not contain valid base64")]
    KeyFileEncoding,
    /// The key file vanished between the existence check and the re-read.
    #[error("secret key file disappeared while it was being created")]
    KeyFileVanished,
    /// The optional OS keyring and the fallback key file hold different keys.
    #[error("the OS keyring and the key file hold different master keys")]
    KeyMismatch,
    /// A key was not exactly [`KEY_LEN`] bytes long.
    #[error("master key has an invalid length")]
    InvalidKey,
    /// The operating system CSPRNG could not produce randomness.
    #[error("secure random generation failed")]
    Randomness,
    /// The payload does not have the `v1:<nonce>:<tag>:<ciphertext>` shape.
    #[error("secret payload is malformed")]
    MalformedPayload,
    /// The payload version is not [`PAYLOAD_VERSION`].
    #[error("unsupported secret payload version")]
    UnsupportedVersion,
    /// Authentication failed: wrong key, or the payload was modified.
    #[error("secret payload failed authentication")]
    Authentication,
    /// The decrypted bytes are not valid UTF-8.
    #[error("secret payload is not valid UTF-8")]
    PlaintextEncoding,
    /// The AEAD library refused to encrypt the plaintext.
    #[error("secret encryption failed")]
    Encryption,
    /// A file-system operation on the key file failed.
    ///
    /// Only the operation and the OS error are kept; neither can contain key
    /// material or plaintext.
    #[error("secret key I/O failed while trying to {op}: {source}")]
    Io {
        /// What was being attempted, e.g. `read key file`.
        op: &'static str,
        /// The underlying operating-system error.
        #[source]
        source: std::io::Error,
    },
}

/// A 256-bit master key.
///
/// The bytes never appear in `Debug` output, and are overwritten with zeros when
/// the key is dropped. The only way to observe the material is [`SecretKey::ct_eq`]
/// (a constant-time comparison used by the keyring/file reconciliation) or by
/// using the key itself through [`SecretKey::encrypt`]/[`SecretKey::decrypt`].
pub struct SecretKey([u8; KEY_LEN]);

impl SecretKey {
    /// Generate a fresh key from the operating system CSPRNG.
    ///
    /// # Errors
    ///
    /// Returns [`CryptoError::Randomness`] if the system RNG is unavailable.
    pub fn generate() -> Result<Self, CryptoError> {
        let mut bytes = <[u8; KEY_LEN]>::try_generate().map_err(|_| CryptoError::Randomness)?;
        let key = Self(bytes);
        wipe_bytes(&mut bytes);
        Ok(key)
    }

    /// Wrap exactly [`KEY_LEN`] bytes as a master key.
    #[must_use]
    pub fn from_bytes(bytes: [u8; KEY_LEN]) -> Self {
        Self(bytes)
    }

    /// Wrap a slice as a master key.
    ///
    /// # Errors
    ///
    /// Returns [`CryptoError::CorruptKey`] when the slice is not [`KEY_LEN`]
    /// bytes long. The error reports only the length.
    pub fn try_from_slice(bytes: &[u8]) -> Result<Self, CryptoError> {
        let array = <[u8; KEY_LEN]>::try_from(bytes)
            .map_err(|_| CryptoError::CorruptKey { found: bytes.len() })?;
        Ok(Self(array))
    }

    /// Load the key from `<data_dir>/secret.key`, creating it (mode `0600`) on
    /// first use.
    ///
    /// # Errors
    ///
    /// Returns a typed [`CryptoError`] when the file exists but is corrupt, is
    /// not a regular file, or cannot be read or written.
    pub fn load_or_create(data_dir: impl AsRef<Path>) -> Result<Self, CryptoError> {
        load_or_create_key(data_dir)
    }

    /// Encrypt a plaintext secret into a `v1:<nonce>:<tag>:<ciphertext>`
    /// envelope.
    ///
    /// # Errors
    ///
    /// Returns [`CryptoError::Encryption`] if the AEAD library refuses the
    /// plaintext (for example when it exceeds the GCM message-size limit).
    pub fn encrypt(&self, plaintext: &str) -> Result<String, CryptoError> {
        let cipher = self.cipher()?;
        let nonce = AeadNonce::<Aes256Gcm>::try_generate().map_err(|_| CryptoError::Randomness)?;
        let mut sealed = cipher
            .encrypt(&nonce, plaintext.as_bytes())
            .map_err(|_| CryptoError::Encryption)?;
        if sealed.len() < TAG_LEN {
            return Err(CryptoError::Encryption);
        }
        let tag = sealed.split_off(sealed.len() - TAG_LEN);
        Ok(format!(
            "{PAYLOAD_VERSION}:{}:{}:{}",
            STANDARD.encode(nonce.as_slice()),
            STANDARD.encode(&tag),
            STANDARD.encode(&sealed),
        ))
    }

    /// Decrypt a `v1:<nonce>:<tag>:<ciphertext>` envelope.
    ///
    /// An empty *payload* decrypts to an empty string, matching the account
    /// rows that legitimately have no stored secret. An envelope whose
    /// ciphertext part is empty but whose tag is present is authenticated like
    /// any other: it succeeds only when the tag really covers the empty
    /// plaintext, otherwise the result is [`CryptoError::Authentication`].
    ///
    /// # Errors
    ///
    /// Returns [`CryptoError::Authentication`] for a wrong key or a modified,
    /// truncated or forged payload, and a typed shape error for a payload that
    /// does not parse.
    pub fn decrypt(&self, payload: &str) -> Result<String, CryptoError> {
        if payload.is_empty() {
            return Ok(String::new());
        }
        let mut parts = payload.split(':');
        let Some(version) = parts.next() else {
            return Err(CryptoError::MalformedPayload);
        };
        if version != PAYLOAD_VERSION {
            return Err(CryptoError::UnsupportedVersion);
        }
        let Some(iv) = parts.next() else {
            return Err(CryptoError::MalformedPayload);
        };
        let Some(tag) = parts.next() else {
            return Err(CryptoError::MalformedPayload);
        };
        let Some(data) = parts.next() else {
            return Err(CryptoError::MalformedPayload);
        };
        if parts.next().is_some() {
            return Err(CryptoError::MalformedPayload);
        }

        let iv = decode_base64(iv)?;
        if iv.len() != NONCE_LEN {
            return Err(CryptoError::MalformedPayload);
        }
        let tag = decode_base64(tag)?;
        if tag.len() != TAG_LEN {
            return Err(CryptoError::MalformedPayload);
        }
        let mut sealed = decode_base64(data)?;
        sealed.extend_from_slice(&tag);

        let nonce = AeadNonce::<Aes256Gcm>::try_from(iv.as_slice())
            .map_err(|_| CryptoError::MalformedPayload)?;
        let cipher = self.cipher()?;
        let plaintext = cipher
            .decrypt(&nonce, sealed.as_slice())
            .map_err(|_| CryptoError::Authentication)?;
        String::from_utf8(plaintext).map_err(|_| CryptoError::PlaintextEncoding)
    }

    /// Constant-time comparison of two keys.
    ///
    /// The length is fixed, so only the bytes are compared. Used to reconcile
    /// the optional keyring with the key file without leaking a prefix through
    /// an early return.
    #[must_use]
    pub fn ct_eq(&self, other: &Self) -> bool {
        let mut difference = 0_u8;
        for (left, right) in self.0.iter().zip(other.0.iter()) {
            difference |= left ^ right;
        }
        difference == 0
    }

    fn cipher(&self) -> Result<Aes256Gcm, CryptoError> {
        Aes256Gcm::new_from_slice(&self.0).map_err(|_| CryptoError::InvalidKey)
    }

    fn expose(&self) -> &[u8; KEY_LEN] {
        &self.0
    }
}

impl Drop for SecretKey {
    fn drop(&mut self) {
        wipe_bytes(&mut self.0);
    }
}

impl fmt::Debug for SecretKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretKey(***)")
    }
}

/// Overwrite a byte buffer and stop the compiler from eliding the write.
fn wipe_bytes(bytes: &mut [u8]) {
    bytes.fill(0);
    std::hint::black_box(bytes);
}

/// Load the master key from `<data_dir>/secret.key`, creating it (mode `0600`)
/// when it does not exist yet.
///
/// # Errors
///
/// Returns a typed [`CryptoError`] when the file exists but is corrupt, is not
/// a regular file, or cannot be read or written.
pub fn load_or_create_key(data_dir: impl AsRef<Path>) -> Result<SecretKey, CryptoError> {
    let path = key_file_path(data_dir.as_ref());
    discard_stale_key_temps(&path, STALE_TEMP_AGE);
    if let Some(key) = read_key_file(&path)? {
        return Ok(key);
    }
    ensure_parent_dir(&path)?;
    let key = SecretKey::generate()?;
    if try_install_key_file(&path, &key)? {
        Ok(key)
    } else {
        // Another process won the first-use race; its key is authoritative.
        read_settled_key(&path)
    }
}

/// Resolve the key file path inside a data directory.
#[must_use]
pub fn key_file_path(data_dir: impl AsRef<Path>) -> PathBuf {
    data_dir.as_ref().join(KEY_FILE_NAME)
}

/// A pluggable OS keyring backend.
///
/// The store never depends on a specific keyring crate: the desktop layer wires
/// Secret Service / Keychain / Credential Manager here. The `0600` key file is
/// always present as the fallback, so a host without a keyring session (headless
/// Linux) still works.
pub trait KeyringBackend: Send + Sync {
    /// A short backend name used in diagnostics; never a secret.
    fn name(&self) -> &'static str;

    /// Read the master key from the keyring, `None` when nothing is stored.
    ///
    /// # Errors
    ///
    /// Any failure is treated as "keyring unavailable" and the file fallback is
    /// used; the error is logged as a typed warning.
    fn load(&self) -> Result<Option<SecretKey>, CryptoError>;

    /// Persist the master key in the keyring.
    ///
    /// # Errors
    ///
    /// A failure is logged as a typed warning and does not fail the load,
    /// because the key file remains the fallback.
    fn store(&self, key: &SecretKey) -> Result<(), CryptoError>;
}

/// Resolves the master key from an optional OS keyring, with the `0600` key file
/// as the mandatory fallback.
///
/// Precedence and consistency:
///
/// 1. If the keyring answers with a key, it is authoritative; the file is
///    created from it when missing, and a *different* file key is a
///    [`CryptoError::KeyMismatch`] rather than a silent overwrite.
/// 2. If the keyring has nothing or fails, the file is loaded or created and the
///    resulting key is mirrored into the keyring on a best-effort basis.
pub struct KeySource {
    data_dir: PathBuf,
    keyring: Option<Box<dyn KeyringBackend>>,
}

impl KeySource {
    /// Use only the `0600` key file (always available, including headless Linux).
    #[must_use]
    pub fn file_only(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            data_dir: data_dir.into(),
            keyring: None,
        }
    }

    /// Prefer an OS keyring, falling back to the `0600` key file.
    #[must_use]
    pub fn with_keyring(
        data_dir: impl Into<PathBuf>,
        backend: impl KeyringBackend + 'static,
    ) -> Self {
        Self {
            data_dir: data_dir.into(),
            keyring: Some(Box::new(backend)),
        }
    }

    /// Resolve the master key, creating it on first use.
    ///
    /// # Errors
    ///
    /// Returns a typed [`CryptoError`] when the key file is corrupt or
    /// unreadable, or [`CryptoError::KeyMismatch`] when the keyring and the file
    /// disagree.
    pub fn load_or_create(&self) -> Result<SecretKey, CryptoError> {
        let path = key_file_path(&self.data_dir);
        if let Some(backend) = self.keyring.as_deref() {
            match backend.load() {
                Ok(Some(key)) => {
                    sync_key_file(&path, &key)?;
                    return Ok(key);
                }
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(
                        backend = backend.name(),
                        %error,
                        "OS keyring unavailable; using the 0600 key file fallback"
                    );
                }
            }
        }

        let key = load_or_create_key(&self.data_dir)?;
        if let Some(backend) = self.keyring.as_deref()
            && let Err(error) = backend.store(&key)
        {
            tracing::warn!(
                backend = backend.name(),
                %error,
                "could not mirror the master key into the OS keyring; the 0600 key file remains the fallback"
            );
        }
        Ok(key)
    }
}

/// Build a redactor from any list of secret strings.
#[must_use]
pub fn redactor<S: AsRef<str>>(secrets: &[S]) -> Redactor {
    Redactor::new(secrets.iter().map(AsRef::as_ref))
}

/// Replace every occurrence of every secret in `text` with `***`.
///
/// Secrets are matched verbatim (no escaping, no word boundaries), together with
/// their base64 (standard/URL-safe, padded/unpadded) and percent-encoded forms,
/// and any base64 token that decodes to a string containing the secret. The
/// longest form is replaced first, so a secret that contains another secret is
/// still fully removed. Empty secrets are ignored.
#[must_use]
pub fn redact<S: AsRef<str>>(text: &str, secrets: &[S]) -> String {
    Redactor::new(secrets.iter().map(AsRef::as_ref)).redact(text)
}

/// Render `context: error` and redact every known secret from the result.
///
/// This is the helper protocol errors go through before they are logged,
/// returned in an API response or written to evidence.
#[must_use]
pub fn redact_error<S, E>(context: &str, error: &E, secrets: &[S]) -> String
where
    S: AsRef<str>,
    E: fmt::Display + ?Sized,
{
    Redactor::new(secrets.iter().map(AsRef::as_ref)).redact_error(context, error)
}

/// A reusable redactor that owns a sorted copy of the secret list and every
/// encoded form it must remove.
///
/// Sort order is longest-needle-first so that overlapping forms are scrubbed
/// completely; empty secrets are dropped. The redactor never stores the
/// plaintext it scrubs, only the secrets it must remove, and its `Debug` output
/// prints only the secret count.
#[derive(Default)]
pub struct Redactor {
    secrets: Vec<String>,
    needles: Vec<String>,
}

impl fmt::Debug for Redactor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Redactor(secrets: {})", self.secrets.len())
    }
}

impl Redactor {
    /// Build a redactor from an iterator of secret strings.
    #[must_use]
    pub fn new<I, S>(secrets: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut secrets: Vec<String> = secrets
            .into_iter()
            .map(|secret| secret.as_ref().to_owned())
            .filter(|secret| !secret.is_empty())
            .collect();
        secrets.sort_unstable();
        secrets.dedup();

        let mut needles = Vec::with_capacity(secrets.len() * 7);
        for secret in &secrets {
            push_encoded_variants(&mut needles, secret);
        }
        needles.retain(|needle| !needle.is_empty());
        needles.sort_unstable();
        needles.dedup();
        needles.sort_by_key(|needle| std::cmp::Reverse(needle.len()));

        Self { secrets, needles }
    }

    /// Replace every plain, base64 and percent-encoded occurrence of every
    /// secret with [`REDACTED`], plus every base64 token that decodes to a
    /// string containing one.
    #[must_use]
    pub fn redact(&self, text: &str) -> String {
        let mut safe = self.redact_encoded_tokens(text);
        for needle in &self.needles {
            if safe.contains(needle.as_str()) {
                safe = safe.replace(needle.as_str(), REDACTED);
            }
        }
        safe
    }

    /// Render `context: error` and redact the rendered text.
    #[must_use]
    pub fn redact_error<E: fmt::Display + ?Sized>(&self, context: &str, error: &E) -> String {
        self.redact(&format!("{context}: {error}"))
    }

    fn redact_encoded_tokens(&self, text: &str) -> String {
        if self.secrets.is_empty() {
            return text.to_owned();
        }
        let bytes = text.as_bytes();
        let mut out = String::with_capacity(text.len());
        let mut index = 0;
        while index < bytes.len() {
            if is_encoded_char(bytes[index]) {
                let start = index;
                while index < bytes.len() && is_encoded_char(bytes[index]) {
                    index += 1;
                }
                let run = &text[start..index];
                if run.len() >= MIN_ENCODED_TOKEN && self.run_contains_secret(run) {
                    out.push_str(REDACTED);
                } else {
                    out.push_str(run);
                }
            } else {
                let Some(ch) = text[index..].chars().next() else {
                    break;
                };
                out.push(ch);
                index += ch.len_utf8();
            }
        }
        out
    }

    fn run_contains_secret(&self, run: &str) -> bool {
        for engine in [&STANDARD, &STANDARD_NO_PAD, &URL_SAFE, &URL_SAFE_NO_PAD] {
            let Ok(decoded) = engine.decode(run) else {
                continue;
            };
            if self.secrets.iter().any(|secret| {
                secret.len() >= MIN_TOKEN_SECRET && contains_bytes(&decoded, secret.as_bytes())
            }) {
                return true;
            }
        }
        false
    }
}

fn push_encoded_variants(needles: &mut Vec<String>, secret: &str) {
    let bytes = secret.as_bytes();
    needles.push(secret.to_owned());
    needles.push(STANDARD.encode(bytes));
    needles.push(STANDARD_NO_PAD.encode(bytes));
    needles.push(URL_SAFE.encode(bytes));
    needles.push(URL_SAFE_NO_PAD.encode(bytes));
    needles.push(percent_encode(bytes, true));
    needles.push(percent_encode(bytes, false));
}

fn percent_encode(bytes: &[u8], uppercase: bool) -> String {
    const HEX_UPPER: [u8; 16] = *b"0123456789ABCDEF";
    const HEX_LOWER: [u8; 16] = *b"0123456789abcdef";
    let hex = if uppercase { &HEX_UPPER } else { &HEX_LOWER };
    let mut out = String::with_capacity(bytes.len() * 3);
    for &byte in bytes {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push(hex[usize::from(byte >> 4)] as char);
            out.push(hex[usize::from(byte & 0x0f)] as char);
        }
    }
    out
}

fn is_encoded_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'=' | b'-' | b'_')
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|window| window == needle)
}

fn decode_base64(value: &str) -> Result<Vec<u8>, CryptoError> {
    STANDARD
        .decode(value)
        .map_err(|_| CryptoError::MalformedPayload)
}

fn read_key_file(path: &Path) -> Result<Option<SecretKey>, CryptoError> {
    let mut file = match open_key_file(path) {
        Ok(file) => file,
        Err(CryptoError::Io { source, .. }) if source.kind() == ErrorKind::NotFound => {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    let metadata = file.metadata().map_err(|source| CryptoError::Io {
        op: "inspect the open key file",
        source,
    })?;
    if !metadata.is_file() {
        return Err(CryptoError::KeyFileNotRegular);
    }
    // Defence in depth for targets without O_NOFOLLOW: refuse a path that is a
    // symlink even though the handle itself was opened.
    if fs::symlink_metadata(path)
        .map(|meta| meta.file_type().is_symlink())
        .unwrap_or(false)
    {
        return Err(CryptoError::KeyFileNotRegular);
    }
    tighten_key_file_permissions(&file, &metadata)?;

    let mut raw = Vec::new();
    file.read_to_end(&mut raw)
        .map_err(|source| CryptoError::Io {
            op: "read the key file",
            source,
        })?;
    let key = decode_key_bytes(&raw);
    wipe_bytes(&mut raw);
    key.map(Some)
}

fn open_key_file(path: &Path) -> Result<File, CryptoError> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(O_NOFOLLOW);
    }
    options.open(path).map_err(|source| {
        // `ErrorKind::FilesystemLoop` is still unstable on the frozen toolchain,
        // so recognise the refused symlink through lstat instead.
        if fs::symlink_metadata(path)
            .map(|meta| meta.file_type().is_symlink())
            .unwrap_or(false)
        {
            CryptoError::KeyFileNotRegular
        } else {
            CryptoError::Io {
                op: "open the key file",
                source,
            }
        }
    })
}

fn decode_key_bytes(raw: &[u8]) -> Result<SecretKey, CryptoError> {
    let text = std::str::from_utf8(raw).map_err(|_| CryptoError::KeyFileEncoding)?;
    let mut bytes = STANDARD
        .decode(text.trim())
        .map_err(|_| CryptoError::KeyFileEncoding)?;
    let result = if bytes.len() == KEY_LEN {
        SecretKey::try_from_slice(&bytes)
    } else {
        Err(CryptoError::CorruptKey { found: bytes.len() })
    };
    wipe_bytes(&mut bytes);
    result
}

fn parent_dir(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

fn write_temp_key_file(path: &Path, key: &SecretKey) -> Result<PathBuf, CryptoError> {
    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);
    let temp = parent_dir(path).join(format!(
        ".{KEY_FILE_NAME}.tmp-{}-{}",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(KEY_FILE_MODE);
    }
    let mut file = options.open(&temp).map_err(|source| CryptoError::Io {
        op: "create a temporary key file",
        source,
    })?;

    let mut text = STANDARD.encode(key.expose()).into_bytes();
    text.push(b'\n');
    let written = file.write_all(&text).and_then(|()| file.sync_all());
    wipe_bytes(&mut text);
    if let Err(source) = written {
        drop(file);
        let _ = fs::remove_file(&temp);
        return Err(CryptoError::Io {
            op: "write a temporary key file",
            source,
        });
    }
    Ok(temp)
}

/// Install the key file from a fully written, fsynced temporary file.
///
/// Returns `Ok(true)` when this call installed the key, `Ok(false)` when the
/// path already exists (a concurrent first run won). The hard link is atomic and
/// exclusive, so no reader can ever observe a partially written key file; a
/// filesystem without hard links falls back to an exclusive claim followed by an
/// atomic rename.
fn try_install_key_file(path: &Path, key: &SecretKey) -> Result<bool, CryptoError> {
    ensure_parent_dir(path)?;
    let temp = write_temp_key_file(path, key)?;
    match fs::hard_link(&temp, path) {
        Ok(()) => {
            let _ = fs::remove_file(&temp);
            sync_parent_dir(path)?;
            Ok(true)
        }
        Err(source) if source.kind() == ErrorKind::AlreadyExists => {
            let _ = fs::remove_file(&temp);
            Ok(false)
        }
        Err(source)
            if matches!(
                source.kind(),
                ErrorKind::Unsupported | ErrorKind::PermissionDenied
            ) =>
        {
            install_by_rename(path, &temp)
        }
        Err(source) => {
            let _ = fs::remove_file(&temp);
            Err(CryptoError::Io {
                op: "link the key file into place",
                source,
            })
        }
    }
}

fn install_by_rename(path: &Path, temp: &Path) -> Result<bool, CryptoError> {
    let claimed = match OpenOptions::new().write(true).create_new(true).open(path) {
        Ok(file) => {
            drop(file);
            true
        }
        Err(source) if source.kind() == ErrorKind::AlreadyExists => false,
        Err(source) => {
            let _ = fs::remove_file(temp);
            return Err(CryptoError::Io {
                op: "claim the key file",
                source,
            });
        }
    };
    if !claimed {
        let _ = fs::remove_file(temp);
        return Ok(false);
    }
    if let Err(source) = fs::rename(temp, path) {
        let _ = fs::remove_file(temp);
        let _ = fs::remove_file(path);
        return Err(CryptoError::Io {
            op: "rename the key file into place",
            source,
        });
    }
    sync_parent_dir(path)?;
    Ok(true)
}

#[cfg(unix)]
fn sync_parent_dir(path: &Path) -> Result<(), CryptoError> {
    File::open(parent_dir(path))
        .and_then(|dir| dir.sync_all())
        .map_err(|source| CryptoError::Io {
            op: "flush the data directory",
            source,
        })
}

#[cfg(not(unix))]
fn sync_parent_dir(_path: &Path) -> Result<(), CryptoError> {
    Ok(())
}

/// Read the key a concurrent creator installed, retrying briefly through the
/// sub-millisecond window in which the fallback rename path holds its claim.
fn read_settled_key(path: &Path) -> Result<SecretKey, CryptoError> {
    let mut last = CryptoError::KeyFileVanished;
    for _ in 0..25 {
        match read_key_file(path) {
            Ok(Some(key)) => return Ok(key),
            Ok(None) => {}
            Err(error) => last = error,
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Err(last)
}

/// Remove abandoned temporary key files older than `max_age`.
fn discard_stale_key_temps(path: &Path, max_age: Duration) {
    let Ok(entries) = fs::read_dir(parent_dir(path)) else {
        return;
    };
    let prefix = format!(".{KEY_FILE_NAME}.tmp-");
    for entry in entries.flatten() {
        if !entry.file_name().to_string_lossy().starts_with(&prefix) {
            continue;
        }
        let stale = entry
            .metadata()
            .ok()
            .and_then(|meta| meta.modified().ok())
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age >= max_age);
        if stale {
            let _ = fs::remove_file(entry.path());
        }
    }
}

fn sync_key_file(path: &Path, key: &SecretKey) -> Result<(), CryptoError> {
    discard_stale_key_temps(path, STALE_TEMP_AGE);
    if let Some(existing) = read_key_file(path)? {
        return if existing.ct_eq(key) {
            Ok(())
        } else {
            Err(CryptoError::KeyMismatch)
        };
    }
    ensure_parent_dir(path)?;
    if try_install_key_file(path, key)? {
        return Ok(());
    }
    let existing = read_settled_key(path)?;
    if existing.ct_eq(key) {
        Ok(())
    } else {
        Err(CryptoError::KeyMismatch)
    }
}

fn ensure_parent_dir(path: &Path) -> Result<(), CryptoError> {
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    if parent.as_os_str().is_empty() {
        return Ok(());
    }
    fs::create_dir_all(parent).map_err(|source| CryptoError::Io {
        op: "create the data directory",
        source,
    })
}

#[cfg(unix)]
fn tighten_key_file_permissions(file: &File, metadata: &Metadata) -> Result<(), CryptoError> {
    use std::os::unix::fs::PermissionsExt as _;
    // Only group/other access is a defect; a stricter mode (e.g. 0400) is kept
    // as-is so a read-only key file on a read-only mount still loads.
    if metadata.permissions().mode() & 0o077 == 0 {
        return Ok(());
    }
    let mut permissions = metadata.permissions();
    permissions.set_mode(KEY_FILE_MODE);
    file.set_permissions(permissions)
        .map_err(|source| CryptoError::Io {
            op: "tighten the key file permissions",
            source,
        })
}

#[cfg(not(unix))]
fn tighten_key_file_permissions(_file: &File, _metadata: &Metadata) -> Result<(), CryptoError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static COUNTER: AtomicU32 = AtomicU32::new(0);
            let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir()
                .join(format!("mc-store-crypto-{}-{unique}", std::process::id()));
            fs::create_dir_all(&dir).expect("create the temp directory");
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn key() -> SecretKey {
        SecretKey::from_bytes([7; KEY_LEN])
    }

    #[test]
    fn round_trips_secrets() {
        let key = key();
        let long = "x".repeat(4096);
        for plaintext in ["", "hunter2", "密码-🔐 and spaces", long.as_str()] {
            let payload = key.encrypt(plaintext).expect("encrypt");
            assert_eq!(key.decrypt(&payload).expect("decrypt"), plaintext);
        }
    }

    #[test]
    fn every_payload_uses_a_fresh_nonce() {
        let key = key();
        let first = key.encrypt("same secret").expect("encrypt");
        let second = key.encrypt("same secret").expect("encrypt");
        assert_ne!(first, second, "nonce reuse would make the envelopes equal");
        assert_eq!(key.decrypt(&first).expect("decrypt"), "same secret");
        assert_eq!(key.decrypt(&second).expect("decrypt"), "same secret");
    }

    #[test]
    fn payload_has_the_versioned_shape_and_hides_the_plaintext() {
        let plaintext = "s3cr3t-token-value";
        let payload = key().encrypt(plaintext).expect("encrypt");
        assert!(payload.starts_with("v1:"));
        assert_eq!(payload.split(':').count(), 4);
        assert!(!payload.contains(plaintext));
        assert!(!format!("{:?}", key()).contains(plaintext));
    }

    #[test]
    fn empty_payload_decrypts_to_empty() {
        let key = key();
        assert_eq!(key.decrypt("").expect("empty payload"), "");
    }

    #[test]
    fn forged_empty_ciphertext_is_rejected() {
        let key = key();
        let payload = key.encrypt("smtp-password").expect("encrypt");
        let parts: Vec<&str> = payload.split(':').collect();
        let forged = format!("{}:{}:{}:", parts[0], parts[1], parts[2]);
        assert!(matches!(
            key.decrypt(&forged).expect_err("forged empty ciphertext"),
            CryptoError::Authentication
        ));
    }

    #[test]
    fn truncated_ciphertext_is_rejected() {
        let key = key();
        let payload = key.encrypt("smtp-password").expect("encrypt");
        let parts: Vec<&str> = payload.split(':').collect();
        let mut data = STANDARD.decode(parts[3]).expect("data base64");
        data.truncate(data.len() - 1);
        let truncated = format!(
            "{}:{}:{}:{}",
            parts[0],
            parts[1],
            parts[2],
            STANDARD.encode(&data)
        );
        assert!(matches!(
            key.decrypt(&truncated).expect_err("truncated ciphertext"),
            CryptoError::Authentication
        ));
    }

    #[test]
    fn tampered_payload_fails_authentication() {
        let key = key();
        let plaintext = "smtp-password";
        let payload = key.encrypt(plaintext).expect("encrypt");

        let parts: Vec<&str> = payload.split(':').collect();
        let mut data = STANDARD.decode(parts[3]).expect("data base64");
        data[0] ^= 0b0000_0001;
        let tampered = format!(
            "{}:{}:{}:{}",
            parts[0],
            parts[1],
            parts[2],
            STANDARD.encode(&data)
        );

        let error = key.decrypt(&tampered).expect_err("tampered payload");
        assert!(matches!(error, CryptoError::Authentication));
        assert!(!error.to_string().contains(plaintext));

        let mut tag = STANDARD.decode(parts[2]).expect("tag base64");
        tag[0] ^= 0b0000_0001;
        let tampered_tag = format!(
            "{}:{}:{}:{}",
            parts[0],
            parts[1],
            STANDARD.encode(&tag),
            parts[3]
        );
        assert!(matches!(
            key.decrypt(&tampered_tag).expect_err("tampered tag"),
            CryptoError::Authentication
        ));
    }

    #[test]
    fn wrong_key_is_rejected() {
        let payload = key().encrypt("secret").expect("encrypt");
        let other = SecretKey::from_bytes([9; KEY_LEN]);
        assert!(matches!(
            other.decrypt(&payload).expect_err("wrong key"),
            CryptoError::Authentication
        ));
    }

    #[test]
    fn malformed_payloads_are_rejected_with_typed_errors() {
        let key = key();
        let nonce = STANDARD.encode([0_u8; NONCE_LEN]);
        let tag = STANDARD.encode([0_u8; TAG_LEN]);

        let unknown_version = format!("v2:{nonce}:{tag}:AAAA");
        assert!(matches!(
            key.decrypt(&unknown_version).expect_err("version"),
            CryptoError::UnsupportedVersion
        ));

        let extra = format!("v1:{nonce}:{tag}:AAAA:extra");
        for payload in [
            "v1",
            "v1:AAAA",
            "v1:AAAA:BBBB",
            extra.as_str(),
            "v1:!!!!:BBBB:CCCC",
            "v1::BBBB:CCCC",
            "v1:AAAA:BBBB:CCCC",
        ] {
            assert!(
                matches!(
                    key.decrypt(payload).expect_err("malformed payload"),
                    CryptoError::MalformedPayload
                ),
                "payload {payload:?} should be rejected as malformed"
            );
        }

        let short_nonce = STANDARD.encode([0_u8; NONCE_LEN - 1]);
        assert!(matches!(
            key.decrypt(&format!("v1:{short_nonce}:{tag}:AAAA"))
                .expect_err("short nonce"),
            CryptoError::MalformedPayload
        ));
        let short_tag = STANDARD.encode([0_u8; TAG_LEN - 1]);
        assert!(matches!(
            key.decrypt(&format!("v1:{nonce}:{short_tag}:AAAA"))
                .expect_err("short tag"),
            CryptoError::MalformedPayload
        ));
    }

    #[test]
    fn key_file_is_created_with_mode_0600() {
        let dir = TempDir::new();
        let key = SecretKey::load_or_create(dir.path()).expect("create key");
        let path = key_file_path(dir.path());
        let mode = fs::metadata(&path)
            .expect("key metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);

        let reloaded = load_or_create_key(dir.path()).expect("reload key");
        assert!(
            reloaded.ct_eq(&key),
            "the same key file must load the same key"
        );
    }

    #[test]
    fn loose_key_file_permissions_are_tightened() {
        let dir = TempDir::new();
        let key = SecretKey::load_or_create(dir.path()).expect("create key");
        let path = key_file_path(dir.path());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).expect("loosen");
        let reloaded = load_or_create_key(dir.path()).expect("reload key");
        assert!(reloaded.ct_eq(&key));
        let mode = fs::metadata(&path)
            .expect("key metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn stricter_key_file_modes_are_accepted() {
        let dir = TempDir::new();
        let key = SecretKey::load_or_create(dir.path()).expect("create key");
        let path = key_file_path(dir.path());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o400)).expect("restrict");
        let reloaded = load_or_create_key(dir.path()).expect("reload key");
        assert!(reloaded.ct_eq(&key));
        let mode = fs::metadata(&path)
            .expect("key metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o400, "a stricter mode must be left untouched");
    }

    #[test]
    fn corrupt_key_file_is_reported_not_replaced() {
        let dir = TempDir::new();
        let path = key_file_path(dir.path());
        fs::write(&path, STANDARD.encode([0_u8; KEY_LEN - 1])).expect("write short key");
        assert!(matches!(
            load_or_create_key(dir.path()).expect_err("short key"),
            CryptoError::CorruptKey { found: 31 }
        ));

        fs::write(&path, "not base64 at all").expect("write garbage");
        assert!(matches!(
            load_or_create_key(dir.path()).expect_err("garbage"),
            CryptoError::KeyFileEncoding
        ));
    }

    #[test]
    fn non_utf8_key_file_is_reported_as_encoding() {
        let dir = TempDir::new();
        let path = key_file_path(dir.path());
        fs::write(&path, [0xff, 0xfe, 0x00, 0x01]).expect("write non-utf8 bytes");
        assert!(matches!(
            load_or_create_key(dir.path()).expect_err("non-utf8"),
            CryptoError::KeyFileEncoding
        ));
    }

    #[test]
    fn key_file_must_be_a_regular_file() {
        let dir = TempDir::new();
        let path = key_file_path(dir.path());
        fs::create_dir(&path).expect("create directory at key path");
        assert!(matches!(
            load_or_create_key(dir.path()).expect_err("directory"),
            CryptoError::KeyFileNotRegular
        ));
    }

    #[test]
    fn symlinked_key_file_is_refused() {
        let dir = TempDir::new();
        let real = dir.path().join("elsewhere.key");
        fs::write(&real, STANDARD.encode([1_u8; KEY_LEN])).expect("write real key");
        std::os::unix::fs::symlink(&real, key_file_path(dir.path())).expect("create symlink");
        assert!(matches!(
            load_or_create_key(dir.path()).expect_err("symlink"),
            CryptoError::KeyFileNotRegular
        ));
    }

    #[test]
    fn key_length_is_enforced() {
        assert!(matches!(
            SecretKey::try_from_slice(&[0_u8; KEY_LEN - 1]).expect_err("short"),
            CryptoError::CorruptKey { found: 31 }
        ));
        assert!(SecretKey::try_from_slice(&[0_u8; KEY_LEN]).is_ok());
    }

    #[test]
    fn debug_output_does_not_leak_key_material() {
        let key = SecretKey::from_bytes([7; KEY_LEN]);
        let rendered = format!("{key:?}");
        assert_eq!(rendered, "SecretKey(***)");
        assert!(!rendered.contains(&STANDARD.encode([7_u8; KEY_LEN])));
    }

    #[test]
    fn redactor_debug_never_prints_secrets() {
        let redactor = Redactor::new(["hunter2", "p@ssw0rd"]);
        let rendered = format!("{redactor:?}");
        assert_eq!(rendered, "Redactor(secrets: 2)");
        assert!(!rendered.contains("hunter2"));
        assert!(!rendered.contains("p@ssw0rd"));

        let empty = Redactor::new(Vec::<&str>::new());
        assert_eq!(format!("{empty:?}"), "Redactor(secrets: 0)");
    }

    #[test]
    fn key_install_is_exclusive_and_leaves_no_temp() {
        let dir = TempDir::new();
        let path = key_file_path(dir.path());
        assert!(
            try_install_key_file(&path, &SecretKey::from_bytes([1; KEY_LEN])).expect("install"),
            "the first install must win"
        );
        assert!(
            !try_install_key_file(&path, &SecretKey::from_bytes([2; KEY_LEN])).expect("second"),
            "an existing key must never be replaced"
        );
        let loaded = load_or_create_key(dir.path()).expect("load");
        assert!(loaded.ct_eq(&SecretKey::from_bytes([1; KEY_LEN])));

        let prefix = format!(".{KEY_FILE_NAME}.tmp-");
        let temps: Vec<_> = fs::read_dir(dir.path())
            .expect("read data dir")
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(&prefix))
            .collect();
        assert!(temps.is_empty(), "temporary key files must not linger");
    }

    #[test]
    fn stale_temp_key_files_are_discarded() {
        let dir = TempDir::new();
        let stale = dir.path().join(format!(".{KEY_FILE_NAME}.tmp-123-0"));
        let keep = dir.path().join("keep.txt");
        fs::write(&stale, b"abandoned").expect("write stale temp");
        fs::write(&keep, b"unrelated").expect("write unrelated file");

        discard_stale_key_temps(&key_file_path(dir.path()), Duration::ZERO);

        assert!(!stale.exists(), "an abandoned temp file must be swept");
        assert!(keep.exists(), "unrelated files must never be touched");
    }

    #[test]
    fn fresh_temp_key_files_are_kept() {
        let dir = TempDir::new();
        let fresh = dir.path().join(format!(".{KEY_FILE_NAME}.tmp-456-0"));
        fs::write(&fresh, b"in progress").expect("write fresh temp");

        discard_stale_key_temps(&key_file_path(dir.path()), STALE_TEMP_AGE);

        assert!(
            fresh.exists(),
            "a fresh temp file may belong to a live writer"
        );
    }

    struct FakeKeyring {
        stored: Mutex<Option<[u8; KEY_LEN]>>,
        load_fails: bool,
    }

    impl FakeKeyring {
        fn new(stored: Option<[u8; KEY_LEN]>) -> Self {
            Self {
                stored: Mutex::new(stored),
                load_fails: false,
            }
        }

        fn failing() -> Self {
            Self {
                stored: Mutex::new(None),
                load_fails: true,
            }
        }
    }

    impl KeyringBackend for FakeKeyring {
        fn name(&self) -> &'static str {
            "fake"
        }

        fn load(&self) -> Result<Option<SecretKey>, CryptoError> {
            if self.load_fails {
                return Err(CryptoError::Randomness);
            }
            Ok(self.stored.lock().expect("lock").map(SecretKey::from_bytes))
        }

        fn store(&self, key: &SecretKey) -> Result<(), CryptoError> {
            *self.stored.lock().expect("lock") = Some(*key.expose());
            Ok(())
        }
    }

    #[test]
    fn keyring_key_is_authoritative_and_backfills_the_file() {
        let dir = TempDir::new();
        let source = KeySource::with_keyring(dir.path(), FakeKeyring::new(Some([3; KEY_LEN])));
        let key = source.load_or_create().expect("keyring load");
        assert!(key.ct_eq(&SecretKey::from_bytes([3; KEY_LEN])));

        let file_key = load_or_create_key(dir.path()).expect("file fallback exists");
        assert!(
            file_key.ct_eq(&key),
            "the file must be backfilled with the keyring key"
        );
        let mode = fs::metadata(key_file_path(dir.path()))
            .expect("key metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn keyring_failure_falls_back_to_the_file() {
        let dir = TempDir::new();
        let source = KeySource::with_keyring(dir.path(), FakeKeyring::failing());
        let key = source.load_or_create().expect("file fallback");
        let reloaded = load_or_create_key(dir.path()).expect("reload");
        assert!(reloaded.ct_eq(&key));
    }

    #[test]
    fn an_existing_file_key_is_mirrored_into_an_empty_keyring() {
        let dir = TempDir::new();
        let file_key = load_or_create_key(dir.path()).expect("create file key");
        let source = KeySource::with_keyring(dir.path(), FakeKeyring::new(None));
        let key = source.load_or_create().expect("load");
        assert!(key.ct_eq(&file_key));
    }

    #[test]
    fn disagreeing_keyring_and_file_is_refused() {
        let dir = TempDir::new();
        let file_key = load_or_create_key(dir.path()).expect("create file key");
        let other = if file_key.ct_eq(&SecretKey::from_bytes([1; KEY_LEN])) {
            [2; KEY_LEN]
        } else {
            [1; KEY_LEN]
        };
        let source = KeySource::with_keyring(dir.path(), FakeKeyring::new(Some(other)));
        assert!(matches!(
            source.load_or_create().expect_err("mismatch"),
            CryptoError::KeyMismatch
        ));
        let unchanged = load_or_create_key(dir.path()).expect("file untouched");
        assert!(
            unchanged.ct_eq(&file_key),
            "a mismatch must not overwrite the file"
        );
    }

    #[test]
    fn a_fresh_key_is_mirrored_into_the_keyring() {
        let dir = TempDir::new();
        let source = KeySource::with_keyring(dir.path(), FakeKeyring::new(None));
        let key = source.load_or_create().expect("create");
        let stored = source
            .keyring
            .as_deref()
            .expect("keyring")
            .load()
            .expect("load")
            .expect("stored");
        assert!(stored.ct_eq(&key));
    }

    #[test]
    fn redact_removes_every_occurrence_and_short_secrets() {
        assert_eq!(redact("pin=123 rejected", &["123"]), "pin=*** rejected");
        assert_eq!(redact("pw=ab", &["ab"]), "pw=***");
        assert_eq!(redact("x", &["x"]), "***");
        assert_eq!(
            redact("a1 and b2 and s3cret-token", &["a1", "b2", "s3cret-token"]),
            "*** and *** and ***"
        );
        assert_eq!(redact("abc", &[""]), "abc");
        let empty: [&str; 0] = [];
        assert_eq!(redact("abc", &empty), "abc");
    }

    #[test]
    fn redact_scrubs_base64_and_percent_encoded_echoes() {
        let secret = "p@ss/w:rd";
        let forms = [
            STANDARD.encode(secret),
            STANDARD_NO_PAD.encode(secret),
            URL_SAFE.encode(secret),
            URL_SAFE_NO_PAD.encode(secret),
            String::from("p%40ss%2Fw%3Ard"),
            String::from("p%40ss%2fw%3ard"),
        ];
        for form in forms {
            let message = format!("server echoed {form} in the error");
            let safe = redact(&message, &[secret]);
            assert!(
                !safe.contains(&form),
                "encoded form {form:?} leaked: {safe}"
            );
        }
    }

    #[test]
    fn redact_scrubs_imap_authenticate_plain_token() {
        let password = "hunter2";
        let token = STANDARD.encode("\0alice@example.com\0hunter2");
        let line = format!("IMAP: AUTHENTICATE PLAIN {token} rejected (tag 3)");
        let safe = Redactor::new([password]).redact(&line);
        assert!(!safe.contains(password), "password leaked: {safe}");
        assert!(!safe.contains(&token), "base64 token leaked: {safe}");
        assert!(safe.contains("AUTHENTICATE PLAIN"));
    }

    #[test]
    fn redaction_prefers_the_longest_secret() {
        assert_eq!(redact("token=abcdef", &["abc", "abcdef"]), "token=***");
        assert_eq!(redact("abcdef", &["abcdef", "abc"]), "***");
    }

    #[test]
    fn redactor_scrubs_protocol_errors() {
        let redactor = Redactor::new(["hunter2", "password"]);
        let message = redactor.redact_error(
            "imap login failed",
            &std::io::Error::other("hunter2 rejected by the host"),
        );
        assert_eq!(message, "imap login failed: *** rejected by the host");
        assert!(!message.contains("hunter2"));
    }

    #[test]
    fn free_redact_error_helper_scrubs_secrets() {
        let message = redact_error(
            "smtp auth failed",
            "535 password hunter2 incorrect",
            &["hunter2"],
        );
        assert_eq!(message, "smtp auth failed: 535 password *** incorrect");
    }
}
