//! Length-aware PKCS#12 authenticated safe and shrouded key bags.

use cms::spki::AlgorithmIdentifierOwned;
use cms::{content_info::ContentInfo, encrypted_data::EncryptedData};
use der::{
    AnyRef, Decode, Encode, Sequence,
    asn1::{Any, ObjectIdentifier, OctetString, OctetStringRef},
};
use pkcs8::{
    PrivateKeyInfoRef,
    pkcs5::{self, pbes2},
};
use pkcs12::{
    AuthenticatedSafe, CertBag, DigestInfo, MacData, PKCS_12_CERT_BAG_OID, PKCS_12_KEY_BAG_OID,
    PKCS_12_PKCS8_KEY_BAG_OID, PKCS_12_X509_CERT_OID, Pfx, pfx::Version,
};
use rand::{RngCore, rngs::OsRng};
use x509_cert::attr::Attributes;
use zeroize::Zeroizing;

use super::mac;
use crate::security::{CryptoError as E, Result};

const DATA: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.113549.1.7.1");
const ENCRYPTED_DATA: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.113549.1.7.6");
const WORK: u32 = 120_000;

#[derive(Sequence)]
struct Bag<'a> {
    id: ObjectIdentifier,
    #[asn1(context_specific = "0", tag_mode = "EXPLICIT")]
    value: AnyRef<'a>,
    attributes: Option<Attributes>,
}

pub(super) struct Identity {
    pub cert: Vec<Vec<u8>>,
    pub private: Zeroizing<Vec<u8>>,
}

pub(super) fn kdf_parameters(rounds: u32) -> Result<pbes2::Parameters> {
    let mut salt = [0; 16];
    let mut iv = [0; 16];
    OsRng.try_fill_bytes(&mut salt).map_err(|_| E::Operation)?;
    OsRng.try_fill_bytes(&mut iv).map_err(|_| E::Operation)?;
    pbes2::Parameters::generate_pbkdf2_sha256_aes256cbc(rounds, &salt, iv).map_err(|_| E::Operation)
}

pub(super) fn protected_private(
    key: &[u8],
    password: &[u8],
    rounds: u32,
) -> Result<pkcs8::der::SecretDocument> {
    let key = PrivateKeyInfoRef::try_from(key).map_err(|_| E::Invalid)?;
    key.encrypt_with_params(kdf_parameters(rounds)?, password)
        .map_err(|_| E::Operation)
}

fn data(bytes: &[u8]) -> Result<ContentInfo> {
    Ok(ContentInfo {
        content_type: DATA,
        content: Any::encode_from(&OctetStringRef::new(bytes).map_err(|_| E::Operation)?)
            .map_err(|_| E::Operation)?,
    })
}

pub(super) fn pack(cert: &[u8], key: &[u8], pass: &str) -> Result<Zeroizing<Vec<u8>>> {
    let protected = protected_private(key, pass.as_bytes(), WORK)?;
    let cert = CertBag {
        cert_id: PKCS_12_X509_CERT_OID,
        cert_value: OctetString::new(cert).map_err(|_| E::Invalid)?,
    }
    .to_der()
    .map_err(|_| E::Operation)?;
    let bags = vec![
        Bag {
            id: PKCS_12_PKCS8_KEY_BAG_OID,
            value: AnyRef::from_der(protected.as_bytes()).map_err(|_| E::Operation)?,
            attributes: None,
        },
        Bag {
            id: PKCS_12_CERT_BAG_OID,
            value: AnyRef::from_der(&cert).map_err(|_| E::Operation)?,
            attributes: None,
        },
    ]
    .to_der()
    .map_err(|_| E::Operation)?;
    let safe = vec![data(&bags)?].to_der().map_err(|_| E::Operation)?;
    let mut salt = [0; 16];
    OsRng.try_fill_bytes(&mut salt).map_err(|_| E::Operation)?;
    let digest = mac::sha256(&safe, pass, &salt, WORK as i32)?;
    let mac_data = MacData {
        mac: DigestInfo {
            algorithm: AlgorithmIdentifierOwned {
                oid: mac::SHA256,
                parameters: Some(Any::null()),
            },
            digest: OctetString::new(digest).map_err(|_| E::Operation)?,
        },
        mac_salt: OctetString::new(salt).map_err(|_| E::Operation)?,
        iterations: WORK as i32,
    };
    Pfx {
        version: Version::V3,
        auth_safe: data(&safe)?,
        mac_data: Some(mac_data),
    }
    .to_der()
    .map(Zeroizing::new)
    .map_err(|_| E::Operation)
}

pub(super) fn unpack(bytes: &[u8], pass: &str) -> Result<Identity> {
    let pfx = Pfx::from_der(bytes).map_err(|_| E::Invalid)?;
    if pfx.auth_safe.content_type != DATA {
        return Err(E::Invalid);
    }
    let safe: &OctetStringRef = pfx.auth_safe.content.decode_as().map_err(|_| E::Invalid)?;
    if let Some(integrity) = &pfx.mac_data {
        mac::verify(safe.as_bytes(), pass, integrity)?;
    }
    let groups = AuthenticatedSafe::from_der(safe.as_bytes()).map_err(|_| E::Invalid)?;
    if groups.len() > 32 {
        return Err(E::Policy);
    }
    let mut keys = Vec::new();
    let mut cert = Vec::new();
    for group in groups {
        match group.content_type {
            DATA => {
                let bag: &OctetStringRef = group.content.decode_as().map_err(|_| E::Invalid)?;
                read_bags(bag.as_bytes(), pass, &mut keys, &mut cert)?;
            }
            ENCRYPTED_DATA => {
                let data: EncryptedData = group.content.decode_as().map_err(|_| E::Invalid)?;
                let content = data.enc_content_info;
                if content.content_type != DATA {
                    return Err(E::Invalid);
                }
                let ciphertext = content.encrypted_content.ok_or(E::Invalid)?;
                let clear = decrypt_bag(&content.content_enc_alg, pass, ciphertext.as_bytes())?;
                read_bags(&clear, pass, &mut keys, &mut cert)?;
            }
            _ => return Err(E::Policy),
        }
    }
    let private = keys.pop().ok_or(E::Invalid)?;
    if !keys.is_empty() || cert.is_empty() {
        return Err(E::Invalid);
    }
    Ok(Identity { private, cert })
}

fn read_bags(
    bytes: &[u8],
    pass: &str,
    keys: &mut Vec<Zeroizing<Vec<u8>>>,
    cert: &mut Vec<Vec<u8>>,
) -> Result<()> {
    let bags = Vec::<Bag<'_>>::from_der(bytes).map_err(|_| E::Invalid)?;
    if bags.len() > 64 {
        return Err(E::Policy);
    }
    for bag in bags {
        match bag.id {
            PKCS_12_CERT_BAG_OID => {
                let parsed: CertBag = bag.value.decode_as().map_err(|_| E::Invalid)?;
                if parsed.cert_id == PKCS_12_X509_CERT_OID {
                    cert.push(parsed.cert_value.into_bytes().into());
                }
            }
            PKCS_12_PKCS8_KEY_BAG_OID => {
                let parsed: EncryptedBag<'_> = bag.value.decode_as().map_err(|_| E::Invalid)?;
                let key = decrypt_bag(&parsed.algorithm, pass, parsed.ciphertext.as_bytes())?;
                PrivateKeyInfoRef::try_from(key.as_slice()).map_err(|_| E::Locked)?;
                keys.push(key);
            }
            PKCS_12_KEY_BAG_OID => {
                let key: PrivateKeyInfoRef<'_> = bag.value.decode_as().map_err(|_| E::Invalid)?;
                keys.push(Zeroizing::new(key.to_der().map_err(|_| E::Invalid)?));
            }
            _ => {}
        }
    }
    Ok(())
}

#[derive(Sequence)]
struct EncryptedBag<'a> {
    algorithm: AlgorithmIdentifierOwned,
    ciphertext: &'a OctetStringRef,
}

fn decrypt_bag(
    algorithm: &AlgorithmIdentifierOwned,
    pass: &str,
    cipher: &[u8],
) -> Result<Zeroizing<Vec<u8>>> {
    if let Some(clear) = super::legacy::decrypt(algorithm, pass, cipher)? {
        return Ok(clear);
    }
    let der = algorithm.to_der().map_err(|_| E::Invalid)?;
    let scheme = pkcs5::EncryptionScheme::try_from(der.as_slice()).map_err(|_| E::Policy)?;
    check_pbe(&scheme)?;
    scheme
        .decrypt(pass.as_bytes(), cipher)
        .map(Zeroizing::new)
        .map_err(|_| E::Locked)
}

pub(super) fn check_pbe(scheme: &pkcs5::EncryptionScheme) -> Result<()> {
    let pkcs5::EncryptionScheme::Pbes2(parameters) = scheme else {
        return Err(E::Policy);
    };
    if let Some(kdf) = parameters.kdf.pbkdf2() {
        return (1..=2_000_000)
            .contains(&kdf.iteration_count)
            .then_some(())
            .ok_or(E::Policy);
    }
    if let Some(kdf) = parameters.kdf.scrypt() {
        let cost = kdf.cost_parameter;
        let block = u64::from(kdf.block_size);
        let threads = u64::from(kdf.parallelization);
        if (2..=1 << 20).contains(&cost)
            && (1..=32).contains(&block)
            && (1..=8).contains(&threads)
            && cost * block * 128 <= 128 * 1024 * 1024
            && cost * block * threads <= 1 << 21
        {
            return Ok(());
        }
    }
    Err(E::Policy)
}
