//! PKCS#12 MAC uses a length-delimited UTF-16BE password plus a final terminator.

use der::asn1::ObjectIdentifier;
use hmac::{Hmac, KeyInit, Mac};
use pkcs12::{
    MacData,
    kdf::{Pkcs12KeyType, derive_key},
};
use sha1::Sha1;
use sha2::{Sha224, Sha256, Sha384, Sha512};
use zeroize::Zeroizing;

use crate::security::{CryptoError as E, Result};

const SHA1: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.3.14.3.2.26");
pub(super) const SHA256: ObjectIdentifier = ObjectIdentifier::new_unwrap("2.16.840.1.101.3.4.2.1");
const SHA384: ObjectIdentifier = ObjectIdentifier::new_unwrap("2.16.840.1.101.3.4.2.2");
const SHA512: ObjectIdentifier = ObjectIdentifier::new_unwrap("2.16.840.1.101.3.4.2.3");
const SHA224: ObjectIdentifier = ObjectIdentifier::new_unwrap("2.16.840.1.101.3.4.2.4");

pub(super) fn password_bytes(pass: &str) -> Zeroizing<Vec<u8>> {
    Zeroizing::new(
        pass.encode_utf16()
            .chain(std::iter::once(0))
            .flat_map(u16::to_be_bytes)
            .collect(),
    )
}

pub(super) fn sha256(data: &[u8], pass: &str, salt: &[u8], rounds: i32) -> Result<Vec<u8>> {
    let key = Zeroizing::new(
        derive_key::<Sha256>(&password_bytes(pass), salt, Pkcs12KeyType::Mac, rounds, 32)
            .map_err(|_| E::Operation)?,
    );
    let mut mac = Hmac::<Sha256>::new_from_slice(&key).map_err(|_| E::Operation)?;
    mac.update(data);
    Ok(mac.finalize().into_bytes().to_vec())
}

pub(super) fn verify(data: &[u8], pass: &str, mac: &MacData) -> Result<()> {
    let rounds = mac.iterations;
    let salt = mac.mac_salt.as_bytes();
    if !(1..=2_000_000).contains(&rounds) || salt.len() > 1024 {
        return Err(E::Policy);
    }
    let pass = password_bytes(pass);
    let signature = mac.mac.digest.as_bytes();
    macro_rules! check {
        ($hash:ty,$len:literal) => {{
            let key = Zeroizing::new(
                derive_key::<$hash>(&pass, salt, Pkcs12KeyType::Mac, rounds, $len)
                    .map_err(|_| E::Invalid)?,
            );
            let mut mac = Hmac::<$hash>::new_from_slice(&key).map_err(|_| E::Invalid)?;
            mac.update(data);
            mac.verify_slice(signature).map_err(|_| E::Locked)
        }};
    }
    match mac.mac.algorithm.oid {
        SHA1 => check!(Sha1, 20),
        SHA224 => check!(Sha224, 28),
        SHA256 => check!(Sha256, 32),
        SHA384 => check!(Sha384, 48),
        SHA512 => check!(Sha512, 64),
        _ => Err(E::Policy),
    }
}
