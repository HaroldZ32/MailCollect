//! RFC 3156 and S/MIME entity framing shared by send and open.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use mail_parser::{MessageParser, MessagePart};
use mc_shared::security::{Encryption, KeyScheme, MailSecurity, Signature};
use zeroize::Zeroizing;

use super::{CryptoError as E, MAX_PROTECTED_BYTES, Result, SecretMaterial};

pub struct Protect<'a> {
    pub scheme: KeyScheme,
    pub signer: Option<SecretMaterial<'a>>,
    pub recipients: &'a [Vec<u8>],
}

pub struct Protection {
    pub state: MailSecurity,
    pub clear: Option<Zeroizing<Vec<u8>>>,
}

enum Kind {
    Signed(KeyScheme),
    Encrypted(KeyScheme),
    OpaqueSmime,
}

fn kind(part: &MessagePart<'_>) -> Option<Kind> {
    let mime = part.content_type()?;
    let primary = mime.ctype().to_ascii_lowercase();
    let sub = mime.subtype()?.to_ascii_lowercase();
    let protocol = mime
        .attribute("protocol")
        .unwrap_or("")
        .to_ascii_lowercase();
    match (primary.as_str(), sub.as_str(), protocol.as_str()) {
        ("multipart", "signed", "application/pgp-signature") => Some(Kind::Signed(KeyScheme::Pgp)),
        (
            "multipart",
            "signed",
            "application/pkcs7-signature" | "application/x-pkcs7-signature",
        ) => Some(Kind::Signed(KeyScheme::Smime)),
        ("multipart", "encrypted", "application/pgp-encrypted") => {
            Some(Kind::Encrypted(KeyScheme::Pgp))
        }
        ("application", "pkcs7-mime" | "x-pkcs7-mime", _) => match mime.attribute("smime-type") {
            Some(value) if value.eq_ignore_ascii_case("signed-data") => Some(Kind::OpaqueSmime),
            _ => Some(Kind::Encrypted(KeyScheme::Smime)),
        },
        _ => None,
    }
}

pub fn inspect(raw: &[u8]) -> MailSecurity {
    let Some(message) = MessageParser::new().parse(raw) else {
        return MailSecurity::default();
    };
    match kind(&message.root_part()) {
        Some(Kind::Signed(scheme)) => MailSecurity {
            scheme: scheme.into(),
            signature: Signature::UnknownSigner,
            ..MailSecurity::default()
        },
        Some(Kind::Encrypted(scheme)) => MailSecurity {
            scheme: scheme.into(),
            encryption: Encryption::Locked,
            ..MailSecurity::default()
        },
        Some(Kind::OpaqueSmime) => MailSecurity {
            scheme: KeyScheme::Smime.into(),
            signature: Signature::UnknownSigner,
            ..MailSecurity::default()
        },
        None => MailSecurity::default(),
    }
}

pub fn protect(raw: &[u8], plan: &Protect<'_>) -> Result<Vec<u8>> {
    if raw.len() > MAX_PROTECTED_BYTES || (plan.signer.is_none() && plan.recipients.is_empty()) {
        return Err(E::Policy);
    }
    let (headers, content) = split(raw)?;
    let mut entity = Zeroizing::new(content);
    if let Some(signer) = plan.signer.as_ref() {
        let signature = match plan.scheme {
            KeyScheme::Pgp => crate::pgp::sign(&entity, signer)?,
            KeyScheme::Smime => crate::smime::sign(&entity, signer)?,
        };
        entity = Zeroizing::new(signed(plan.scheme, &entity, &signature));
    }
    if !plan.recipients.is_empty() {
        let ciphertext = match plan.scheme {
            KeyScheme::Pgp => crate::pgp::encrypt(&entity, plan.recipients)?,
            KeyScheme::Smime => crate::smime::encrypt(&entity, plan.recipients)?,
        };
        entity = Zeroizing::new(encrypted(plan.scheme, &ciphertext));
    }
    let mut result = headers;
    result.extend_from_slice(b"MIME-Version: 1.0\r\n");
    result.extend_from_slice(&entity);
    Ok(result)
}

fn split(raw: &[u8]) -> Result<(Vec<u8>, Vec<u8>)> {
    let end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or(E::Invalid)?;
    let head = raw.get(..end).ok_or(E::Invalid)?;
    let body = raw.get(end + 4..).ok_or(E::Invalid)?;
    let mut outer = Vec::new();
    let mut entity = Vec::new();
    let mut content_header = false;
    for line in head.split(|byte| *byte == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if !matches!(line.first(), Some(b' ' | b'\t')) {
            content_header = line
                .get(..8)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"content-"));
            if line
                .get(..13)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"mime-version:"))
            {
                continue;
            }
        }
        let dst = if content_header {
            &mut entity
        } else {
            &mut outer
        };
        dst.extend_from_slice(line);
        dst.extend_from_slice(b"\r\n");
    }
    entity.extend_from_slice(b"\r\n");
    entity.extend_from_slice(body);
    Ok((outer, entity))
}

fn append_base64(out: &mut Vec<u8>, bytes: &[u8]) {
    let b64 = STANDARD.encode(bytes);
    for line in b64.as_bytes().chunks(64) {
        out.extend_from_slice(line);
        out.extend_from_slice(b"\r\n");
    }
}

fn signed(scheme: KeyScheme, entity: &[u8], signature: &[u8]) -> Vec<u8> {
    let boundary = uuid::Uuid::new_v4().simple();
    let (protocol, micalg, transfer) = match scheme {
        KeyScheme::Pgp => ("application/pgp-signature", "pgp-sha256", "7bit"),
        KeyScheme::Smime => ("application/pkcs7-signature", "sha-256", "base64"),
    };
    let mut out = format!("Content-Type: multipart/signed; protocol=\"{protocol}\"; micalg={micalg}; boundary=\"{boundary}\"\r\n\r\n--{boundary}\r\n").into_bytes();
    out.extend_from_slice(entity);
    out.extend_from_slice(format!("\r\n--{boundary}\r\nContent-Type: {protocol}\r\nContent-Transfer-Encoding: {transfer}\r\n\r\n").as_bytes());
    if scheme == KeyScheme::Smime {
        append_base64(&mut out, signature);
    } else {
        out.extend_from_slice(signature);
    }
    out.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    out
}

fn encrypted(scheme: KeyScheme, ciphertext: &[u8]) -> Vec<u8> {
    match scheme {
        KeyScheme::Pgp => {
            let boundary = uuid::Uuid::new_v4().simple();
            let mut out = format!("Content-Type: multipart/encrypted; protocol=\"application/pgp-encrypted\"; boundary=\"{boundary}\"\r\n\r\n--{boundary}\r\nContent-Type: application/pgp-encrypted\r\n\r\nVersion: 1\r\n\r\n--{boundary}\r\nContent-Type: application/octet-stream\r\n\r\n").into_bytes();
            out.extend_from_slice(ciphertext);
            out.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
            out
        }
        KeyScheme::Smime => {
            let mut out = b"Content-Type: application/pkcs7-mime; smime-type=enveloped-data; name=smime.p7m\r\nContent-Transfer-Encoding: base64\r\nContent-Disposition: attachment; filename=smime.p7m\r\n\r\n".to_vec();
            append_base64(&mut out, ciphertext);
            out
        }
    }
}

pub fn open(
    raw: &[u8],
    public: &[Vec<u8>],
    unlocked: &[SecretMaterial<'_>],
    private: &[Vec<u8>],
) -> Result<Protection> {
    if raw.len() > MAX_PROTECTED_BYTES {
        return Err(E::Policy);
    }
    open_inner(raw, public, unlocked, private, true)
}

fn open_inner(
    raw: &[u8],
    public: &[Vec<u8>],
    unlocked: &[SecretMaterial<'_>],
    private: &[Vec<u8>],
    may_decrypt: bool,
) -> Result<Protection> {
    let message = MessageParser::new().parse(raw).ok_or(E::Invalid)?;
    let root = message.root_part();
    let mut state = inspect(raw);
    let clear = match kind(&root) {
        None => Some(Zeroizing::new(raw.to_vec())),
        Some(Kind::Signed(scheme)) => {
            let mut parts = root.children();
            let entity = parts.next().ok_or(E::Invalid)?.raw();
            let signature = parts.next().ok_or(E::Invalid)?.decoded();
            let check = match scheme {
                KeyScheme::Pgp => crate::pgp::verify(entity, &signature, public)?,
                KeyScheme::Smime => crate::smime::verify(&signature, Some(entity), public)?.0,
            };
            state.signature = check.signature;
            state.signer_fingerprint = check.fingerprint;
            Some(Zeroizing::new(entity.to_vec()))
        }
        Some(Kind::OpaqueSmime) => {
            let (check, clear) = crate::smime::verify(&root.decoded(), None, public)?;
            state.signature = check.signature;
            state.signer_fingerprint = check.fingerprint;
            clear
        }
        Some(Kind::Encrypted(scheme)) if may_decrypt => {
            let cipher = match scheme {
                KeyScheme::Pgp => {
                    let part = root.children().nth(1).ok_or(E::Invalid)?;
                    if part.content_transfer_encoding().is_none() {
                        std::borrow::Cow::Borrowed(part.raw_body())
                    } else {
                        part.decoded()
                    }
                }
                KeyScheme::Smime => root.decoded(),
            };
            let has_private = match scheme {
                KeyScheme::Pgp => private.iter().try_fold(false, |matched, key| {
                    if matched {
                        Ok(true)
                    } else {
                        crate::pgp::matches_recipient(&cipher, key)
                    }
                })?,
                KeyScheme::Smime => crate::smime::matches_recipient(&cipher, private)?,
            };
            state.encryption = if has_private {
                Encryption::Locked
            } else {
                Encryption::MissingKey
            };
            if !has_private || unlocked.is_empty() {
                return Ok(Protection { state, clear: None });
            }
            let mut attempted = false;
            for secret in unlocked {
                let matching = match scheme {
                    KeyScheme::Pgp => crate::pgp::matches_recipient(&cipher, secret.public)?,
                    KeyScheme::Smime => {
                        crate::smime::matches_recipient(&cipher, &[secret.public.to_vec()])?
                    }
                };
                if !matching {
                    continue;
                }
                attempted = true;
                let result = match scheme {
                    KeyScheme::Pgp => crate::pgp::decrypt(&cipher, secret),
                    KeyScheme::Smime => crate::smime::decrypt(&cipher, secret),
                };
                match result {
                    Ok(content) => {
                        let mut opened = open_inner(&content, public, &[], &[], false)?;
                        opened.state.scheme = scheme.into();
                        opened.state.encryption = Encryption::Decrypted;
                        return Ok(opened);
                    }
                    Err(E::Locked) => continue,
                    Err(error) => return Err(error),
                }
            }
            if attempted {
                state.encryption = Encryption::Failed;
            }
            None
        }
        Some(Kind::Encrypted(_)) => None,
    };
    Ok(Protection { state, clear })
}
