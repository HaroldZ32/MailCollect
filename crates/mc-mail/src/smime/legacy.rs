//! Import existing PKCS#12 bags encrypted with its historical 3DES schemes.

use cbc::cipher::{BlockModeDecrypt, KeyIvInit, block_padding::Pkcs7};
use cms::spki::AlgorithmIdentifierOwned;
use pkcs12::{
    PKCS_12_PBE_WITH_SHAAND2_KEY_TRIPLE_DES_CBC as TWO_KEY,
    PKCS_12_PBE_WITH_SHAAND3_KEY_TRIPLE_DES_CBC as THREE_KEY,
    kdf::{Pkcs12KeyType, derive_key},
    pbe_params::Pkcs12PbeParams,
};
use sha1::Sha1;
use zeroize::Zeroizing;

use super::mac;
use crate::security::{CryptoError as E, Result};

pub(super) fn decrypt(
    algorithm: &AlgorithmIdentifierOwned,
    pass: &str,
    cipher: &[u8],
) -> Result<Option<Zeroizing<Vec<u8>>>> {
    let length = match algorithm.oid {
        TWO_KEY => 16,
        THREE_KEY => 24,
        _ => return Ok(None),
    };
    let params: Pkcs12PbeParams = algorithm
        .parameters
        .as_ref()
        .ok_or(E::Invalid)?
        .decode_as()
        .map_err(|_| E::Invalid)?;
    let salt = params.salt.as_bytes();
    if !(1..=2_000_000).contains(&params.iterations) || salt.len() > 1024 {
        return Err(E::Policy);
    }
    let password = mac::password_bytes(pass);
    let key = Zeroizing::new(
        derive_key::<Sha1>(
            &password,
            salt,
            Pkcs12KeyType::EncryptionKey,
            params.iterations,
            length,
        )
        .map_err(|_| E::Invalid)?,
    );
    let iv = derive_key::<Sha1>(&password, salt, Pkcs12KeyType::Iv, params.iterations, 8)
        .map_err(|_| E::Invalid)?;
    let mut clear = Zeroizing::new(cipher.to_vec());
    let plaintext = if length == 16 {
        cbc::Decryptor::<des::TdesEde2>::new_from_slices(&key, &iv)
            .map_err(|_| E::Invalid)?
            .decrypt_padded::<Pkcs7>(&mut clear)
    } else {
        cbc::Decryptor::<des::TdesEde3>::new_from_slices(&key, &iv)
            .map_err(|_| E::Invalid)?
            .decrypt_padded::<Pkcs7>(&mut clear)
    }
    .map_err(|_| E::Locked)?;
    let size = plaintext.len();
    clear.truncate(size);
    Ok(Some(clear))
}
