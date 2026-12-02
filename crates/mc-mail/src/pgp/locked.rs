use pgp::{
    Cert, Packet,
    cert::{CertBuilder, prelude::*},
    crypto::{Password, SessionKey},
    packet::{
        PKESK, SKESK,
        key::{KeyRole, SecretParts},
    },
    parse::{
        Parse,
        stream::{DecryptionHelper, DecryptorBuilder, MessageStructure, VerificationHelper},
    },
    policy::StandardPolicy,
    serialize::SerializeInto,
    types::{HashAlgorithm, SignatureType, SymmetricAlgorithm},
};
use sequoia_openpgp as pgp;
use std::io::{Read, Write};
use zeroize::Zeroizing;

use crate::security::{CryptoError as E, MAX_PROTECTED_BYTES, Result};

pub(super) fn generate(uid: String, pass: &str) -> Result<Zeroizing<Vec<u8>>> {
    let (cert, _) = CertBuilder::new()
        .add_userid(uid)
        .set_primary_key_flags(
            pgp::types::KeyFlags::empty()
                .set_certification()
                .set_signing(),
        )
        .add_transport_encryption_subkey()
        .set_password(Some(Password::from(pass.as_bytes())))
        .generate()
        .map_err(|_| E::Operation)?;
    armored_secret(&cert)
}

fn armored_secret(cert: &Cert) -> Result<Zeroizing<Vec<u8>>> {
    cert.as_tsk()
        .armored()
        .to_vec()
        .map(Zeroizing::new)
        .map_err(|_| E::Operation)
}

fn unlock_key<R: KeyRole>(
    key: pgp::packet::Key<SecretParts, R>,
    password: &Password,
) -> Result<pgp::packet::Key<SecretParts, R>> {
    if key.secret().is_encrypted() {
        key.decrypt_secret(password).map_err(|_| E::Locked)
    } else {
        Ok(key)
    }
}

pub(super) fn rewrap(
    input: &[u8],
    old: Option<&str>,
    new: &str,
) -> Result<Option<Zeroizing<Vec<u8>>>> {
    let cert = Cert::from_bytes(input).map_err(|_| E::Invalid)?;
    if !cert.is_tsk() {
        return Ok(None);
    }
    let old = Password::from(old.unwrap_or_default().as_bytes());
    let new = Password::from(new.as_bytes());
    let packets = cert
        .keys()
        .secret()
        .map(|entry| {
            let key = unlock_key(entry.key().clone(), &old)?
                .encrypt_secret(&new)
                .map_err(|_| E::Operation)?;
            Ok(if entry.primary() {
                Packet::SecretKey(key.role_into_primary())
            } else {
                Packet::SecretSubkey(key.role_into_subordinate())
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let (cert, _) = cert.insert_packets(packets).map_err(|_| E::Operation)?;
    armored_secret(&cert).map(Some)
}

pub(super) fn certificate_for(input: &[u8]) -> Result<Vec<u8>> {
    Cert::from_bytes(input)
        .map_err(|_| E::Invalid)?
        .strip_secret_key_material()
        .armored()
        .to_vec()
        .map_err(|_| E::Invalid)
}

pub(super) fn public_only(input: &[u8]) -> Result<Vec<u8>> {
    let cert = Cert::from_bytes(input).map_err(|_| E::Invalid)?;
    if cert.is_tsk() {
        return Err(E::Invalid);
    }
    cert.armored().to_vec().map_err(|_| E::Invalid)
}

struct Receiver {
    cert: Cert,
    password: Password,
}

impl VerificationHelper for Receiver {
    fn get_certs(&mut self, _: &[pgp::KeyHandle]) -> pgp::Result<Vec<Cert>> {
        Ok(Vec::new())
    }
    fn check(&mut self, _: MessageStructure<'_>) -> pgp::Result<()> {
        Ok(())
    }
}

impl DecryptionHelper for Receiver {
    fn decrypt(
        &mut self,
        packets: &[PKESK],
        _: &[SKESK],
        algorithm: Option<SymmetricAlgorithm>,
        decrypt: &mut dyn FnMut(Option<SymmetricAlgorithm>, &SessionKey) -> bool,
    ) -> pgp::Result<Option<Cert>> {
        for packet in packets {
            for entry in self.cert.keys().secret() {
                if packet
                    .recipient()
                    .is_some_and(|recipient| !recipient.aliases(entry.key().key_handle()))
                {
                    continue;
                }
                if let Ok(key) = unlock_key(entry.key().clone(), &self.password)
                    && let Ok(mut pair) = key.into_keypair()
                    && packet
                        .decrypt(&mut pair, algorithm)
                        .is_some_and(|(algorithm, session)| decrypt(algorithm, &session))
                {
                    return Ok(Some(self.cert.clone()));
                }
            }
        }
        Ok(None)
    }
}

pub(super) fn decrypt(input: &[u8], secret: &[u8], pass: &str) -> Result<Zeroizing<Vec<u8>>> {
    let cert = Cert::from_bytes(secret).map_err(|_| E::Invalid)?;
    let helper = Receiver {
        cert,
        password: Password::from(pass.as_bytes()),
    };
    let policy = StandardPolicy::new();
    let mut clear = Zeroizing::new(Vec::new());
    DecryptorBuilder::from_bytes(input)
        .map_err(|_| E::Invalid)?
        .with_policy(&policy, None, helper)
        .map_err(|_| E::Locked)?
        .take((MAX_PROTECTED_BYTES + 1) as u64)
        .read_to_end(&mut clear)
        .map_err(|_| E::Locked)?;
    if clear.len() > MAX_PROTECTED_BYTES {
        return Err(E::Policy);
    }
    Ok(clear)
}

pub(super) fn sign(bytes: &[u8], secret: &[u8], pass: &str) -> Result<Zeroizing<Vec<u8>>> {
    let cert = Cert::from_bytes(secret).map_err(|_| E::Invalid)?;
    let policy = StandardPolicy::new();
    let key = cert
        .keys()
        .secret()
        .with_policy(&policy, None)
        .supported()
        .alive()
        .revoked(false)
        .for_signing()
        .next()
        .ok_or(E::Policy)?;
    let mut pair = unlock_key(key.key().clone(), &Password::from(pass.as_bytes()))?
        .into_keypair()
        .map_err(|_| E::Locked)?;
    let signature = pgp::packet::signature::SignatureBuilder::new(SignatureType::Binary)
        .set_hash_algo(HashAlgorithm::SHA256)
        .sign_message(&mut pair, bytes)
        .map_err(|_| E::Operation)?;
    let mut armor = pgp::armor::Writer::new(Vec::new(), pgp::armor::Kind::Signature)
        .map_err(|_| E::Operation)?;
    let packet = Packet::Signature(signature)
        .to_vec()
        .map_err(|_| E::Operation)?;
    armor.write_all(&packet).map_err(|_| E::Operation)?;
    armor
        .finalize()
        .map(Zeroizing::new)
        .map_err(|_| E::Operation)
}

pub(crate) fn matches_recipient(input: &[u8], public: &[u8]) -> Result<bool> {
    let cert = Cert::from_bytes(public).map_err(|_| E::Invalid)?;
    let mut packets = pgp::parse::PacketParser::from_bytes(input).map_err(|_| E::Invalid)?;
    while let pgp::parse::PacketParserResult::Some(packet) = packets {
        match &packet.packet {
            Packet::PKESK(entry) => {
                if cert.keys().any(|key| {
                    entry
                        .recipient()
                        .is_none_or(|recipient| recipient.aliases(key.key().key_handle()))
                }) {
                    return Ok(true);
                }
            }
            Packet::SKESK(_) | Packet::Marker(_) => {}
            _ => return Ok(false),
        }
        packets = packet.next().map_err(|_| E::Invalid)?.1;
    }
    Ok(false)
}
