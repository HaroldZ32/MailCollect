//! Local, bounded cryptographic toolkit operations. Diagnostics are typed and never echo toolkit output.

use std::{
    ffi::OsString,
    fs,
    io::{Read, Write},
    path::Path,
    process::{Command, Stdio},
};

use mc_shared::security::{KeyScheme, KeyView, Signature};
use tempfile::{Builder, TempDir};
use zeroize::Zeroizing;

#[derive(Debug, Clone, Copy, thiserror::Error)]
pub enum CryptoError {
    #[error("本机加密工具不可用")]
    Unavailable,
    #[error("密钥、证书或邮件格式无效")]
    Invalid,
    #[error("私钥不可用、口令不正确或密钥已锁定")]
    Locked,
    #[error("密钥算法或用途不符合策略")]
    Policy,
    #[error("本地加密操作失败")]
    Operation,
}

pub type Result<T> = std::result::Result<T, CryptoError>;

pub struct Material {
    pub view: KeyView,
    pub public: Vec<u8>,
    pub private: Option<Zeroizing<Vec<u8>>>,
    pub initially_unprotected: bool,
}

pub struct SecretMaterial<'a> {
    pub public: &'a [u8],
    pub private: &'a [u8],
    pub passphrase: &'a str,
}

pub struct Check {
    pub signature: Signature,
    pub fingerprint: Option<String>,
}

pub struct ToolkitOutput {
    pub success: bool,
    pub stdout: Zeroizing<Vec<u8>>,
    pub status: Zeroizing<Vec<u8>>,
}

pub const MAX_KEY_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_PROTECTED_BYTES: usize = 32 * 1024 * 1024;

#[must_use]
pub fn email(value: &str) -> Option<String> {
    let value = value.trim();
    let (name, domain) = value.split_once('@')?;
    (!name.is_empty()
        && !domain.is_empty()
        && !domain.contains('@')
        && !value
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '<' | '>' | ',' | ';')))
    .then(|| value.to_ascii_lowercase())
}

pub fn passphrase(value: &str) -> Result<()> {
    if value.is_empty() || value.len() > 1024 {
        return Err(CryptoError::Invalid);
    }
    Ok(())
}

pub(crate) fn temp() -> Result<TempDir> {
    Builder::new()
        .prefix("mc-sec-")
        .tempdir()
        .map_err(|_| CryptoError::Operation)
}

pub(crate) fn write(dir: &Path, name: &str, content: &[u8]) -> Result<OsString> {
    let path = dir.join(name);
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&path).map_err(|_| CryptoError::Operation)?;
    file.write_all(content)
        .map_err(|_| CryptoError::Operation)?;
    Ok(path.into_os_string())
}

pub(crate) fn args(items: &[&str]) -> Vec<OsString> {
    items.iter().map(OsString::from).collect()
}

pub(crate) fn run(program: &str, arguments: &[OsString], input: &[u8]) -> Result<ToolkitOutput> {
    let mut process = Command::new(program);
    process
        .args(arguments)
        .env("LC_ALL", "C")
        .env_remove("GNUPGHOME")
        .env_remove("OPENSSL_CONF")
        .env_remove("OPENSSL_MODULES")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = process.spawn().map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => CryptoError::Unavailable,
        _ => CryptoError::Operation,
    })?;
    let stdin = child.stdin.take().ok_or(CryptoError::Operation)?;
    let stdout = child.stdout.take().ok_or(CryptoError::Operation)?;
    let stderr = child.stderr.take().ok_or(CryptoError::Operation)?;
    std::thread::scope(|scope| {
        let writer = scope.spawn(move || {
            let mut stdin = stdin;
            if stdin.write_all(input).is_err() {
                tracing::trace!("crypto tool closed input");
            }
        });
        let stdout = scope.spawn(move || bounded_output(stdout, MAX_PROTECTED_BYTES));
        let stderr = scope.spawn(move || bounded_output(stderr, MAX_KEY_BYTES));
        let start = std::time::Instant::now();
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Ok(None) if start.elapsed() < std::time::Duration::from_secs(25) => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Ok(None) | Err(_) => {
                    if child.kill().is_err() {
                        tracing::debug!("crypto process had already exited");
                    }
                    if child.wait().is_err() {
                        tracing::debug!("crypto process reap failed");
                    }
                    break Err(CryptoError::Operation);
                }
            }
        }?;
        writer.join().map_err(|_| CryptoError::Operation)?;
        Ok(ToolkitOutput {
            success: status.success(),
            stdout: stdout.join().map_err(|_| CryptoError::Operation)??,
            status: stderr.join().map_err(|_| CryptoError::Operation)??,
        })
    })
}

fn bounded_output(reader: impl Read, limit: usize) -> Result<Zeroizing<Vec<u8>>> {
    let mut bytes = Zeroizing::new(Vec::new());
    reader
        .take((limit + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| CryptoError::Operation)?;
    if bytes.len() > limit {
        return Err(CryptoError::Policy);
    }
    Ok(bytes)
}

impl ToolkitOutput {
    pub(crate) fn checked(self, error: CryptoError) -> Result<Zeroizing<Vec<u8>>> {
        if self.success {
            Ok(self.stdout)
        } else {
            Err(error)
        }
    }
}

pub fn import(scheme: KeyScheme, bytes: &[u8], pass: Option<&str>) -> Result<Material> {
    if bytes.is_empty() || bytes.len() > MAX_KEY_BYTES {
        return Err(CryptoError::Invalid);
    }
    match scheme {
        KeyScheme::Pgp => crate::pgp::import(bytes, pass),
        KeyScheme::Smime => crate::smime::import(bytes, pass),
    }
}

pub fn unlock(scheme: KeyScheme, material: &SecretMaterial<'_>) -> Result<()> {
    match scheme {
        KeyScheme::Pgp => crate::pgp::unlock(material),
        KeyScheme::Smime => crate::smime::unlock(material),
    }
}

pub fn export_private(
    scheme: KeyScheme,
    material: &SecretMaterial<'_>,
    pass: &str,
) -> Result<Zeroizing<Vec<u8>>> {
    match scheme {
        KeyScheme::Pgp => crate::pgp::export_private(material, pass),
        KeyScheme::Smime => crate::smime::export_private(material, pass),
    }
}

mod mime;
pub use mime::{Protect, Protection, inspect, open, protect};
