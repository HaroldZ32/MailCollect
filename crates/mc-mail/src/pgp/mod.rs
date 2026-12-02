//! OpenPGP via a private GnuPG home per operation.

mod locked;
pub(crate) use locked::matches_recipient;

use jiff::Timestamp;
use mc_shared::security::{KeyScheme, KeyView, Signature};
use std::ffi::OsString;
use tempfile::TempDir;
use zeroize::Zeroizing;

use crate::security::{
    Check, CryptoError as E, Material, Result, SecretMaterial, ToolkitOutput, args, email,
    passphrase, run, temp, write,
};

struct Home(TempDir);

impl Home {
    fn new() -> Result<Self> {
        Ok(Self(temp()?))
    }

    fn command(&self, arguments: &[OsString], input: &[u8]) -> Result<ToolkitOutput> {
        let mut base = args(&[
            "--no-options",
            "--batch",
            "--no-tty",
            "--no-auto-key-retrieve",
            "--auto-key-locate",
            "local",
            "--disable-dirmngr",
            "--homedir",
        ]);
        base.push(self.0.path().as_os_str().to_owned());
        base.extend_from_slice(arguments);
        run("gpg", &base, input)
    }

    fn load(&self, bytes: &[u8]) -> Result<()> {
        self.command(&args(&["--import"]), bytes)?
            .checked(E::Invalid)?;
        Ok(())
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let mut arguments = args(&["--homedir"]);
        arguments.push(self.0.path().as_os_str().to_owned());
        arguments.extend(args(&["--kill", "gpg-agent"]));
        if !run("gpgconf", &arguments, &[]).is_ok_and(|output| output.success) {
            tracing::debug!("could not stop temporary GnuPG agent");
        }
    }
}

fn metadata(home: &Home) -> Result<KeyView> {
    let rows = home
        .command(
            &args(&[
                "--with-colons",
                "--fixed-list-mode",
                "--fingerprint",
                "--list-keys",
            ]),
            &[],
        )?
        .checked(E::Invalid)?;
    let listing = std::str::from_utf8(&rows).map_err(|_| E::Invalid)?;
    let mut primary = listing.lines().filter(|line| line.starts_with("pub:"));
    let info: Vec<_> = primary.next().ok_or(E::Invalid)?.split(':').collect();
    if primary.next().is_some() {
        return Err(E::Invalid);
    }
    let mut hex = listing.lines().filter_map(|line| {
        line.strip_prefix("fpr:")
            .and_then(|rest| rest.split(':').nth(8))
    });
    let id = hex
        .next()
        .filter(|id| matches!(id.len(), 40 | 64) && id.bytes().all(|c| c.is_ascii_hexdigit()))
        .ok_or(E::Invalid)?
        .to_ascii_uppercase();
    let expires_at = info
        .get(6)
        .and_then(|val| val.parse::<i64>().ok())
        .and_then(|stamp| Timestamp::from_second(stamp).ok())
        .map(|stamp| stamp.strftime("%Y-%m-%dT%H:%M:%S+00:00").to_string());
    let enabled = !matches!(info.get(1).copied(), Some("r" | "e" | "d" | "i"));
    let uses = info.get(11).copied().unwrap_or("");
    let mut identities = Vec::new();
    let mut label = None;
    for uid in listing.lines().filter(|line| line.starts_with("uid:")) {
        let fields: Vec<_> = uid.split(':').collect();
        if matches!(fields.get(1).copied(), Some("r" | "e" | "d" | "i")) {
            continue;
        }
        let Some(name) = fields.get(9) else {
            continue;
        };
        let raw = name
            .rsplit_once('<')
            .and_then(|(_, address)| address.strip_suffix('>'))
            .unwrap_or(name);
        if let Some(address) = email(raw) {
            identities.push(address);
        }
        if label.is_none() {
            label = Some(name.split('<').next().unwrap_or(name).trim().to_owned());
        }
    }
    identities.sort_unstable();
    identities.dedup();
    Ok(KeyView {
        id: id.clone(),
        scheme: KeyScheme::Pgp,
        identity: identities,
        label: label
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| id.clone()),
        fingerprint: id,
        has_private: false,
        can_sign: enabled && uses.contains('S'),
        can_encrypt: enabled && uses.contains('E'),
        expires_at,
    })
}

pub fn import(bytes: &[u8], pass: Option<&str>) -> Result<Material> {
    let home = Home::new()?;
    let private = locked::rewrap(bytes, pass, pass.unwrap_or("mailcollect-local-container"))?;
    if let Some(secret) = &private {
        home.load(&locked::certificate_for(secret)?)?;
    } else {
        home.load(&locked::public_only(bytes)?)?;
    }
    let mut view = metadata(&home)?;
    view.has_private = private.is_some();
    let public = home
        .command(&args(&["--armor", "--export", &view.id]), &[])?
        .checked(E::Invalid)?
        .to_vec();
    Ok(Material {
        view,
        public,
        private,
        initially_unprotected: pass.is_none(),
    })
}

pub fn generate(label: &str, identity: &str, pass: &str) -> Result<Material> {
    let address = email(identity).ok_or(E::Invalid)?;
    let label = label.trim();
    if label.is_empty()
        || label.chars().count() > 200
        || label
            .chars()
            .any(|c| c.is_control() || matches!(c, '<' | '>'))
    {
        return Err(E::Invalid);
    }
    let uid = format!("{label} <{address}>");
    passphrase(pass)?;
    let private = locked::generate(uid, pass)?;
    let home = Home::new()?;
    home.load(&locked::certificate_for(&private)?)?;
    let mut view = metadata(&home)?;
    view.has_private = true;
    let public = home
        .command(&args(&["--armor", "--export", &view.id]), &[])?
        .checked(E::Invalid)?
        .to_vec();
    Ok(Material {
        view,
        public,
        private: Some(private),
        initially_unprotected: false,
    })
}

pub fn unlock(secret: &SecretMaterial<'_>) -> Result<()> {
    locked::rewrap(
        secret.private,
        Some(effective_pass(secret.passphrase)),
        effective_pass(secret.passphrase),
    )?
    .ok_or(E::Locked)?;
    Ok(())
}

pub fn export_private(secret: &SecretMaterial<'_>, new_pass: &str) -> Result<Zeroizing<Vec<u8>>> {
    if new_pass.is_empty() || new_pass.len() > 1024 {
        return Err(E::Invalid);
    }
    locked::rewrap(
        secret.private,
        Some(effective_pass(secret.passphrase)),
        new_pass,
    )?
    .ok_or(E::Locked)
}

pub(crate) fn sign(bytes: &[u8], secret: &SecretMaterial<'_>) -> Result<Zeroizing<Vec<u8>>> {
    locked::sign(bytes, secret.private, effective_pass(secret.passphrase))
}

pub(crate) fn encrypt(bytes: &[u8], recipients: &[Vec<u8>]) -> Result<Zeroizing<Vec<u8>>> {
    let home = Home::new()?;
    let mut command = args(&[
        "--trust-model",
        "always",
        "--armor",
        "--output",
        "-",
        "--encrypt",
    ]);
    let mut ids = Vec::new();
    for public in recipients {
        let isolated = Home::new()?;
        isolated.load(public)?;
        ids.push(metadata(&isolated)?.id);
        home.load(public)?;
    }
    ids.sort_unstable();
    ids.dedup();
    for id in ids {
        command.extend(args(&["--recipient", &id]));
    }
    home.command(&command, bytes)?.checked(E::Operation)
}

pub(crate) fn decrypt(bytes: &[u8], secret: &SecretMaterial<'_>) -> Result<Zeroizing<Vec<u8>>> {
    locked::decrypt(bytes, secret.private, effective_pass(secret.passphrase))
}

pub(crate) fn verify(bytes: &[u8], signature: &[u8], public: &[Vec<u8>]) -> Result<Check> {
    let home = Home::new()?;
    for material in public {
        home.load(material)?;
    }
    let sig = write(home.0.path(), "signature", signature)?;
    let entity = write(home.0.path(), "entity", bytes)?;
    let mut command = args(&["--status-fd", "2", "--verify"]);
    command.extend([sig, entity]);
    let result = home.command(&command, &[])?;
    let status = String::from_utf8_lossy(&result.status);
    let fingerprint = status
        .lines()
        .find_map(|line| {
            line.strip_prefix("[GNUPG:] VALIDSIG ")?
                .split_ascii_whitespace()
                .next()
        })
        .filter(|value| {
            matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
        })
        .map(str::to_owned);
    let signature = if result.success && fingerprint.is_some() {
        Signature::Valid
    } else if status.contains("[GNUPG:] NO_PUBKEY ") {
        Signature::UnknownSigner
    } else {
        Signature::Invalid
    };
    Ok(Check {
        signature,
        fingerprint,
    })
}

fn effective_pass(pass: &str) -> &str {
    if pass.is_empty() {
        "mailcollect-local-container"
    } else {
        pass
    }
}
