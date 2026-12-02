//! S/MIME CMS operations implemented by the local OpenSSL 3 toolkit.

mod container;
mod legacy;
mod mac;
mod recipient;

use jiff::Timestamp;
use mc_shared::security::{KeyScheme, KeyView, Signature};
use std::{ffi::OsString, path::Path};
use zeroize::Zeroizing;

use crate::security::{
    Check, CryptoError as E, Material, Result, SecretMaterial, ToolkitOutput, args, email,
    passphrase, run, temp, write,
};

fn command(base: &[&str], paths: &[OsString], input: &[u8]) -> Result<ToolkitOutput> {
    let mut arguments = args(base);
    arguments.extend_from_slice(paths);
    run("openssl", &arguments, input)
}

fn pem_block(bytes: &[u8], label: &str) -> Option<Zeroizing<Vec<u8>>> {
    let text = std::str::from_utf8(bytes).ok()?;
    let begin = format!("-----BEGIN {label}-----");
    let end = format!("-----END {label}-----");
    let from = text.find(&begin)?;
    let rest = text.get(from..)?;
    let end = rest.find(&end)? + end.len();
    let mut out = Zeroizing::new(rest.get(..end)?.as_bytes().to_vec());
    out.push(b'\n');
    Some(out)
}

fn private_block(bytes: &[u8]) -> Option<Zeroizing<Vec<u8>>> {
    [
        "PRIVATE KEY",
        "ENCRYPTED PRIVATE KEY",
        "RSA PRIVATE KEY",
        "EC PRIVATE KEY",
    ]
    .iter()
    .find_map(|label| pem_block(bytes, label))
}

pub fn import(bytes: &[u8], pass: Option<&str>) -> Result<Material> {
    let password = pass.unwrap_or_default();
    let (public, secret) = if let Some(cert) = pem_block(bytes, "CERTIFICATE") {
        let public = command(&["x509", "-outform", "DER"], &[], &cert)?
            .checked(E::Invalid)?
            .to_vec();
        let secret = private_block(bytes)
            .map(|key| decode_pem_key(&key, pass))
            .transpose()?;
        (public, secret)
    } else {
        let der = command(&["x509", "-inform", "DER", "-outform", "DER"], &[], bytes)?;
        if der.success {
            (der.stdout.to_vec(), None)
        } else {
            let identity = container::unpack(bytes, password)?;
            let mut own = None;
            for cert in identity.cert {
                if validate_pair(&pem_cert(&cert)?, &identity.private).is_ok()
                    && own.replace(cert).is_some()
                {
                    return Err(E::Invalid);
                }
            }
            (own.ok_or(E::Invalid)?, Some(identity.private))
        }
    };
    let certificate = pem_cert(&public)?;
    let mut view = metadata(&certificate)?;
    let private = match secret {
        Some(key) => {
            validate_pair(&certificate, &key)?;
            view.has_private = true;
            Some(container::pack(&public, &key, password)?)
        }
        None => None,
    };
    Ok(Material {
        view,
        public,
        private,
        initially_unprotected: pass.is_none(),
    })
}

fn pem_der(bytes: &[u8]) -> Result<Zeroizing<Vec<u8>>> {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    let text = std::str::from_utf8(bytes).map_err(|_| E::Invalid)?;
    let payload = Zeroizing::new(
        text.lines()
            .filter(|line| !line.starts_with("-----"))
            .collect::<String>(),
    );
    STANDARD
        .decode(payload.as_bytes())
        .map(Zeroizing::new)
        .map_err(|_| E::Invalid)
}

fn decode_pem_key(bytes: &[u8], pass: Option<&str>) -> Result<Zeroizing<Vec<u8>>> {
    let text = std::str::from_utf8(bytes).map_err(|_| E::Invalid)?;
    let der = if text.starts_with("-----BEGIN ENCRYPTED PRIVATE KEY-----") {
        let input = pem_der(bytes)?;
        let encrypted = pkcs8::EncryptedPrivateKeyInfoRef::try_from(input.as_slice())
            .map_err(|_| E::Invalid)?;
        container::check_pbe(&encrypted.encryption_algorithm)?;
        return encrypted
            .decrypt(pass.unwrap_or_default())
            .map(|clear| Zeroizing::new(clear.as_bytes().to_vec()))
            .map_err(|_| E::Locked);
    } else if text.contains("Proc-Type:") {
        return Err(E::Policy);
    } else {
        command(
            &["pkcs8", "-topk8", "-nocrypt", "-outform", "DER"],
            &[],
            bytes,
        )?
        .checked(E::Invalid)?
    };
    Ok(der)
}

fn metadata(certificate: &[u8]) -> Result<KeyView> {
    let result = command(
        &[
            "x509",
            "-noout",
            "-fingerprint",
            "-sha256",
            "-email",
            "-purpose",
            "-enddate",
            "-dateopt",
            "iso_8601",
            "-text",
        ],
        &[],
        certificate,
    )?
    .checked(E::Invalid)?;
    let output = std::str::from_utf8(&result).map_err(|_| E::Invalid)?;
    let fingerprint = output
        .lines()
        .find_map(|line| {
            let (head, value) = line.split_once('=')?;
            head.to_ascii_lowercase()
                .contains("fingerprint")
                .then(|| value.replace(':', "").to_ascii_uppercase())
        })
        .filter(|value| value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or(E::Invalid)?;
    let mut identity: Vec<String> = output.lines().filter_map(email).collect();
    identity.sort_unstable();
    identity.dedup();
    let expiry = output
        .lines()
        .find_map(|line| line.strip_prefix("notAfter="))
        .and_then(|line| {
            line.replacen(' ', "T", 1)
                .replace(" Z", "Z")
                .parse::<Timestamp>()
                .ok()
        });
    let expires_at = expiry.map(|time| time.strftime("%Y-%m-%dT%H:%M:%S+00:00").to_string());
    let purpose = |kind| output.lines().any(|line| line == kind);
    let allowed_signature = output
        .lines()
        .filter(|line| line.contains("Signature Algorithm:"))
        .all(|line| {
            let line = line.to_ascii_lowercase();
            !line.contains("sha1") && !line.contains("md5") && !line.contains("md2")
        });
    let enabled = allowed_signature && expiry.is_some_and(|end| end > Timestamp::now());
    let label = identity
        .first()
        .cloned()
        .unwrap_or_else(|| fingerprint.clone());
    Ok(KeyView {
        id: fingerprint.clone(),
        scheme: KeyScheme::Smime,
        identity,
        fingerprint,
        label,
        has_private: false,
        can_sign: enabled && purpose("S/MIME signing : Yes"),
        can_encrypt: enabled && purpose("S/MIME encryption : Yes"),
        expires_at,
    })
}

fn validate_pair(cert: &[u8], key: &[u8]) -> Result<()> {
    let a = command(&["x509", "-noout", "-pubkey"], &[], cert)?.checked(E::Invalid)?;
    let b = command(&["pkey", "-inform", "DER", "-pubout"], &[], key)?.checked(E::Invalid)?;
    if a.as_slice() == b.as_slice() {
        Ok(())
    } else {
        Err(E::Invalid)
    }
}

fn key_file(dir: &Path, key: &[u8]) -> Result<(OsString, Zeroizing<String>)> {
    let phrase = Zeroizing::new(format!("{}{}", uuid::Uuid::new_v4(), uuid::Uuid::new_v4()));
    // The derived scratch password has more than 200 bits from the OS generator.
    let protected = container::protected_private(key, phrase.as_bytes(), 2048)?;
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    let mut pem = b"-----BEGIN ENCRYPTED PRIVATE KEY-----\n".to_vec();
    for line in STANDARD.encode(protected.as_bytes()).as_bytes().chunks(64) {
        pem.extend_from_slice(line);
        pem.push(b'\n');
    }
    pem.extend_from_slice(b"-----END ENCRYPTED PRIVATE KEY-----\n");
    let file = write(dir, "protected-key.pem", &pem)?;
    Ok((file, phrase))
}

fn extract_key(secret: &SecretMaterial<'_>) -> Result<Zeroizing<Vec<u8>>> {
    container::unpack(secret.private, secret.passphrase).map(|identity| identity.private)
}

// The external CMS process only receives a fresh ephemeral password, never the user value.
fn scratch_password(value: &str) -> Zeroizing<Vec<u8>> {
    let mut line = Zeroizing::new(value.as_bytes().to_vec());
    line.push(b'\n');
    line
}

fn pem_cert(bytes: &[u8]) -> Result<Zeroizing<Vec<u8>>> {
    command(&["x509", "-inform", "DER", "-outform", "PEM"], &[], bytes)?.checked(E::Invalid)
}

pub fn unlock(secret: &SecretMaterial<'_>) -> Result<()> {
    extract_key(secret).map(|_| ())
}

pub fn export_private(secret: &SecretMaterial<'_>, pass: &str) -> Result<Zeroizing<Vec<u8>>> {
    passphrase(pass)?;
    let key = extract_key(secret)?;
    container::pack(secret.public, &key, pass)
}

pub(crate) fn sign(bytes: &[u8], secret: &SecretMaterial<'_>) -> Result<Zeroizing<Vec<u8>>> {
    let dir = temp()?;
    let (private, phrase) = key_file(dir.path(), &extract_key(secret)?)?;
    let entity = write(dir.path(), "entity.mime", bytes)?;
    let mut argv = args(&["-in"]);
    argv.push(entity);
    argv.extend(args(&["-signer"]));
    argv.push(write(dir.path(), "cert.pem", &pem_cert(secret.public)?)?);
    argv.extend(args(&["-inkey"]));
    argv.push(private);
    command(
        &[
            "cms", "-sign", "-binary", "-outform", "DER", "-md", "sha256", "-passin", "stdin",
        ],
        &argv,
        &scratch_password(&phrase),
    )?
    .checked(E::Operation)
}

pub(crate) fn encrypt(bytes: &[u8], recipients: &[Vec<u8>]) -> Result<Zeroizing<Vec<u8>>> {
    let dir = temp()?;
    let mut files = Vec::new();
    for (index, cert) in recipients.iter().enumerate() {
        files.push(write(
            dir.path(),
            &format!("recipient-{index}.pem"),
            &pem_cert(cert)?,
        )?);
    }
    command(
        &["cms", "-encrypt", "-binary", "-aes256", "-outform", "DER"],
        &files,
        bytes,
    )?
    .checked(E::Operation)
}

pub(crate) fn decrypt(bytes: &[u8], secret: &SecretMaterial<'_>) -> Result<Zeroizing<Vec<u8>>> {
    let dir = temp()?;
    let (private, phrase) = key_file(dir.path(), &extract_key(secret)?)?;
    let ciphertext = write(dir.path(), "cms.der", bytes)?;
    let mut argv = args(&["-in"]);
    argv.push(ciphertext);
    argv.extend(args(&["-recip"]));
    argv.push(write(dir.path(), "cert.pem", &pem_cert(secret.public)?)?);
    argv.extend(args(&["-inkey"]));
    argv.push(private);
    command(
        &[
            "cms", "-decrypt", "-binary", "-inform", "DER", "-passin", "stdin",
        ],
        &argv,
        &scratch_password(&phrase),
    )?
    .checked(E::Locked)
}

pub(crate) fn matches_recipient(cipher: &[u8], certs: &[Vec<u8>]) -> Result<bool> {
    recipient::matches(cipher, certs)
}

fn digest_allowed(signature: &[u8]) -> Result<bool> {
    let output = command(
        &["cms", "-cmsout", "-print", "-inform", "DER"],
        &[],
        signature,
    )?
    .checked(E::Invalid)?;
    let text = String::from_utf8_lossy(&output);
    let mut digest = false;
    for line in text
        .lines()
        .filter_map(|line| line.trim().strip_prefix("algorithm: "))
    {
        let name = line.split_ascii_whitespace().next().unwrap_or("");
        if name == "md5" || name == "sha1" || name.contains("WithMD5") || name.contains("WithSHA1")
        {
            return Ok(false);
        }
        digest |= matches!(
            name,
            "sha256" | "sha384" | "sha512" | "sha224" | "sha3-256" | "sha3-384" | "sha3-512"
        );
    }
    Ok(digest)
}

pub(crate) fn verify(
    signature: &[u8],
    entity: Option<&[u8]>,
    public: &[Vec<u8>],
) -> Result<(Check, Option<Zeroizing<Vec<u8>>>)> {
    if !digest_allowed(signature)? {
        return Ok((
            Check {
                signature: Signature::RejectedAlgorithm,
                fingerprint: None,
            },
            None,
        ));
    }
    let dir = temp()?;
    let mut command_args = args(&["cms", "-verify", "-binary", "-inform", "DER", "-noverify"]);
    if let Some(entity) = entity {
        command_args.extend(args(&["-content"]));
        command_args.push(write(dir.path(), "signed", entity)?);
    }
    let verified = run("openssl", &command_args, signature)?;
    if !verified.success {
        return Ok((
            Check {
                signature: Signature::Invalid,
                fingerprint: None,
            },
            None,
        ));
    }
    for cert in public {
        let pem = pem_cert(cert)?;
        let mut known = command_args.clone();
        known.extend(args(&["-nointern", "-certfile"]));
        let candidate = temp()?;
        known.push(write(candidate.path(), "signer.pem", &pem)?);
        if run("openssl", &known, signature)?.success {
            return Ok((
                Check {
                    signature: Signature::Valid,
                    fingerprint: Some(metadata(&pem)?.fingerprint),
                },
                Some(verified.stdout),
            ));
        }
    }
    Ok((
        Check {
            signature: Signature::UnknownSigner,
            fingerprint: None,
        },
        Some(verified.stdout),
    ))
}
