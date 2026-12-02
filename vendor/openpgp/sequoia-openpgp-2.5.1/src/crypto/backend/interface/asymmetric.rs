//! Public-key cryptography interface.

use crate::{
    Error,
    Result,
    crypto::{
        mem::Protected,
        mpi::{MPI, ProtectedMPI},
    },
    types::{Curve, PublicKeyAlgorithm},
};

/// Public-key cryptography interface.
pub trait Asymmetric {
    /// Returns whether the given public key cryptography algorithm is
    /// supported by this backend.
    ///
    /// Note: when implementing this function, match exhaustively on
    /// `algo`, do not use a catch-all.  This way, when new algorithms
    /// are introduced, we will see where we may need to add support.
    fn supports_algo(algo: PublicKeyAlgorithm) -> bool;

    /// Returns whether the given elliptic curve is supported by this
    /// backend.
    ///
    /// Note: when implementing this function, match exhaustively on
    /// `curve`, do not use a catch-all.  This way, when new algorithms
    /// are introduced, we will see where we may need to add support.
    fn supports_curve(curve: &Curve) -> bool;

    /// Generates an X25519 key pair.
    ///
    /// Returns a tuple containing the secret and public key.
    fn x25519_generate_key() -> Result<(Protected, [u8; 32])>;

    /// Clamp the X25519 secret key scalar.
    ///
    /// X25519 does the clamping implicitly, but OpenPGP's ECDH over
    /// Curve25519 requires the secret to be clamped.  To increase
    /// compatibility with OpenPGP implementations that do not
    /// implicitly clamp the secrets before use, we do that before we
    /// store the secrets in OpenPGP data structures.
    ///
    /// Note: like every function in this trait, this function expects
    /// `secret` to be in native byte order.
    fn x25519_clamp_secret(secret: &mut Protected) {
        secret[0] &= 0b1111_1000;
        secret[31] &= !0b1000_0000;
        secret[31] |= 0b0100_0000;
    }

    /// Computes the public key for a given secret key.
    fn x25519_derive_public(secret: &Protected) -> Result<[u8; 32]>;

    /// Computes the shared point.
    fn x25519_shared_point(secret: &Protected, public: &[u8; 32])
                           -> Result<Protected>;

    /// Generates an X448 key pair.
    ///
    /// Returns a tuple containing the secret and public key.
    fn x448_generate_key() -> Result<(Protected, [u8; 56])> {
        Err(Error::UnsupportedPublicKeyAlgorithm(PublicKeyAlgorithm::X448).into())
    }

    /// Computes the public key for a given secret key.
    fn x448_derive_public(_secret: &Protected) -> Result<[u8; 56]> {
        Err(Error::UnsupportedPublicKeyAlgorithm(PublicKeyAlgorithm::X448).into())
    }

    /// Computes the shared point.
    fn x448_shared_point(_secret: &Protected, _public: &[u8; 56])
                           -> Result<Protected> {
        Err(Error::UnsupportedPublicKeyAlgorithm(PublicKeyAlgorithm::X448).into())
    }

    /// Generates an Ed25519 key pair.
    ///
    /// Returns a tuple containing the secret and public key.
    fn ed25519_generate_key() -> Result<(Protected, [u8; 32])>;

    /// Computes the public key for a given secret key.
    fn ed25519_derive_public(secret: &Protected) -> Result<[u8; 32]>;

    /// Creates an Ed25519 signature.
    fn ed25519_sign(secret: &Protected, public: &[u8; 32], digest: &[u8])
                    -> Result<[u8; 64]>;

    /// Verifies an Ed25519 signature.
    fn ed25519_verify(public: &[u8; 32], digest: &[u8], signature: &[u8; 64])
                      -> Result<bool>;

    /// Generates an Ed448 key pair.
    ///
    /// Returns a tuple containing the secret and public key.
    fn ed448_generate_key() -> Result<(Protected, [u8; 57])> {
        Err(Error::UnsupportedPublicKeyAlgorithm(PublicKeyAlgorithm::Ed448).into())
    }

    /// Computes the public key for a given secret key.
    fn ed448_derive_public(_secret: &Protected) -> Result<[u8; 57]> {
        Err(Error::UnsupportedPublicKeyAlgorithm(PublicKeyAlgorithm::Ed448).into())
    }

    /// Creates an Ed448 signature.
    fn ed448_sign(_secret: &Protected, _public: &[u8; 57], _digest: &[u8])
                    -> Result<[u8; 114]> {
        Err(Error::UnsupportedPublicKeyAlgorithm(PublicKeyAlgorithm::Ed448).into())
    }

    /// Verifies an Ed448 signature.
    fn ed448_verify(_public: &[u8; 57], _digest: &[u8], _signature: &[u8; 114])
                      -> Result<bool> {
        Err(Error::UnsupportedPublicKeyAlgorithm(PublicKeyAlgorithm::Ed448).into())
    }

    /// Generates an ML-DSA-65 key pair.
    ///
    /// Returns a tuple containing the secret and public key.
    fn mldsa65_generate_key() -> Result<(Protected, Box<[u8; 1952]>)> {
        // XXX: This is not quite the right error, because we can only
        // use the composite algorithm name in the error message.
        Err(Error::UnsupportedPublicKeyAlgorithm(
            PublicKeyAlgorithm::MLDSA65_Ed25519).into())
    }

    /// Creates an ML-DSA-65 signature.
    fn mldsa65_sign(_secret: &Protected, _digest: &[u8])
                    -> Result<Box<[u8; 3309]>>
    {
        // XXX: This is not quite the right error, because we can only
        // use the composite algorithm name in the error message.
        Err(Error::UnsupportedPublicKeyAlgorithm(
            PublicKeyAlgorithm::MLDSA65_Ed25519).into())
    }

    /// Verifies an ML-DSA-65 signature.
    fn mldsa65_verify(_public: &[u8; 1952], _digest: &[u8], _signature: &[u8; 3309])
                      -> Result<bool>
    {
        // XXX: This is not quite the right error, because we can only
        // use the composite algorithm name in the error message.
        Err(Error::UnsupportedPublicKeyAlgorithm(
            PublicKeyAlgorithm::MLDSA65_Ed25519).into())
    }

    /// Generates an ML-DSA-87 key pair.
    ///
    /// Returns a tuple containing the secret and public key.
    fn mldsa87_generate_key() -> Result<(Protected, Box<[u8; 2592]>)> {
        // XXX: This is not quite the right error, because we can only
        // use the composite algorithm name in the error message.
        Err(Error::UnsupportedPublicKeyAlgorithm(
            PublicKeyAlgorithm::MLDSA87_Ed448).into())
    }

    /// Creates an ML-DSA-87 signature.
    fn mldsa87_sign(_secret: &Protected, _digest: &[u8])
                    -> Result<Box<[u8; 4627]>>
    {
        // XXX: This is not quite the right error, because we can only
        // use the composite algorithm name in the error message.
        Err(Error::UnsupportedPublicKeyAlgorithm(
            PublicKeyAlgorithm::MLDSA87_Ed448).into())
    }

    /// Verifies an ML-DSA-87 signature.
    fn mldsa87_verify(_public: &[u8; 2592], _digest: &[u8], _signature: &[u8; 4627])
                      -> Result<bool>
    {
        // XXX: This is not quite the right error, because we can only
        // use the composite algorithm name in the error message.
        Err(Error::UnsupportedPublicKeyAlgorithm(
            PublicKeyAlgorithm::MLDSA87_Ed448).into())
    }

    /// Generates an SLH-DSA-SHAKE-128s key pair.
    ///
    /// Returns a tuple containing the secret and public key.
    ///
    /// Note: [RFC 9980 only specifies the SHAKE variant of the
    /// SLH-DSA
    /// algorithm](https://www.rfc-editor.org/rfc/rfc9980.html#name-supported-public-key-algori).
    fn slhdsa128s_generate_key() -> Result<(Protected, [u8; 32])> {
        Err(Error::UnsupportedPublicKeyAlgorithm(
            PublicKeyAlgorithm::SLHDSA128s).into())
    }

    /// Creates an SLH-DSA-SHAKE-128s signature.
    ///
    /// Note: [RFC 9980 only specifies the SHAKE variant of the
    /// SLH-DSA
    /// algorithm](https://www.rfc-editor.org/rfc/rfc9980.html#name-supported-public-key-algori).
    fn slhdsa128s_sign(_secret: &Protected, _digest: &[u8])
                       -> Result<Box<[u8; 7856]>>
    {
        Err(Error::UnsupportedPublicKeyAlgorithm(
            PublicKeyAlgorithm::SLHDSA128s).into())
    }

    /// Verifies an SLH-DSA-SHAKE-128s signature.
    ///
    /// Note: [RFC 9980 only specifies the SHAKE variant of the
    /// SLH-DSA
    /// algorithm](https://www.rfc-editor.org/rfc/rfc9980.html#name-supported-public-key-algori).
    fn slhdsa128s_verify(_public: &[u8; 32], _digest: &[u8], _signature: &[u8; 7856])
                         -> Result<bool>
    {
        Err(Error::UnsupportedPublicKeyAlgorithm(
            PublicKeyAlgorithm::SLHDSA128s).into())
    }

    /// Generates an SLH-DSA-SHAKE-128f key pair.
    ///
    /// Returns a tuple containing the secret and public key.
    ///
    /// Note: [RFC 9980 only specifies the SHAKE variant of the
    /// SLH-DSA
    /// algorithm](https://www.rfc-editor.org/rfc/rfc9980.html#name-supported-public-key-algori).
    fn slhdsa128f_generate_key() -> Result<(Protected, [u8; 32])> {
        Err(Error::UnsupportedPublicKeyAlgorithm(
            PublicKeyAlgorithm::SLHDSA128f).into())
    }

    /// Creates an SLH-DSA-SHAKE-128f signature.
    ///
    /// Note: [RFC 9980 only specifies the SHAKE variant of the
    /// SLH-DSA
    /// algorithm](https://www.rfc-editor.org/rfc/rfc9980.html#name-supported-public-key-algori).
    fn slhdsa128f_sign(_secret: &Protected, _digest: &[u8])
                       -> Result<Box<[u8; 17088]>>
    {
        Err(Error::UnsupportedPublicKeyAlgorithm(
            PublicKeyAlgorithm::SLHDSA128f).into())
    }

    /// Verifies an SLH-DSA-SHAKE-128f signature.
    ///
    /// Note: [RFC 9980 only specifies the SHAKE variant of the
    /// SLH-DSA
    /// algorithm](https://www.rfc-editor.org/rfc/rfc9980.html#name-supported-public-key-algori).
    fn slhdsa128f_verify(_public: &[u8; 32], _digest: &[u8], _signature: &[u8; 17088])
                         -> Result<bool>
    {
        Err(Error::UnsupportedPublicKeyAlgorithm(
            PublicKeyAlgorithm::SLHDSA128f).into())
    }

    /// Generates an SLH-DSA-SHAKE-256s key pair.
    ///
    /// Returns a tuple containing the secret and public key.
    ///
    /// Note: [RFC 9980 only specifies the SHAKE variant of the
    /// SLH-DSA
    /// algorithm](https://www.rfc-editor.org/rfc/rfc9980.html#name-supported-public-key-algori).
    fn slhdsa256s_generate_key() -> Result<(Protected, Box<[u8; 64]>)> {
        Err(Error::UnsupportedPublicKeyAlgorithm(
            PublicKeyAlgorithm::SLHDSA256s).into())
    }

    /// Creates an SLH-DSA-SHAKE-256s signature.
    ///
    /// Note: [RFC 9980 only specifies the SHAKE variant of the
    /// SLH-DSA
    /// algorithm](https://www.rfc-editor.org/rfc/rfc9980.html#name-supported-public-key-algori).
    fn slhdsa256s_sign(_secret: &Protected, _digest: &[u8])
                       -> Result<Box<[u8; 29792]>>
    {
        Err(Error::UnsupportedPublicKeyAlgorithm(
            PublicKeyAlgorithm::SLHDSA256s).into())
    }

    /// Verifies an SLH-DSA-SHAKE-256s signature.
    ///
    /// Note: [RFC 9980 only specifies the SHAKE variant of the
    /// SLH-DSA
    /// algorithm](https://www.rfc-editor.org/rfc/rfc9980.html#name-supported-public-key-algori).
    fn slhdsa256s_verify(_public: &[u8; 64], _digest: &[u8], _signature: &[u8; 29792])
                         -> Result<bool>
    {
        Err(Error::UnsupportedPublicKeyAlgorithm(
            PublicKeyAlgorithm::SLHDSA256s).into())
    }

    /// Generates a ML-KEM-768 key pair.
    fn mlkem768_generate_key() -> Result<(Protected, Box<[u8; 1184]>)> {
        // XXX: This is not quite the right error, because we can only
        // use the composite algorithm name in the error message.
        Err(Error::UnsupportedPublicKeyAlgorithm(
            PublicKeyAlgorithm::MLKEM768_X25519).into())
    }

    /// Generates and encapsulates a secret using ML-KEM-768.
    fn mlkem768_encapsulate(_public: &[u8; 1184])
                            -> Result<(Box<[u8; 1088]>, Protected)>
    {
        // XXX: This is not quite the right error, because we can only
        // use the composite algorithm name in the error message.
        Err(Error::UnsupportedPublicKeyAlgorithm(
            PublicKeyAlgorithm::MLKEM768_X25519).into())
    }

    /// Decapsulates a secret using ML-KEM-768.
    fn mlkem768_decapsulate(_secret: &Protected,
                            _ciphertext: &[u8; 1088])
                            -> Result<Protected>
    {
        // XXX: This is not quite the right error, because we can only
        // use the composite algorithm name in the error message.
        Err(Error::UnsupportedPublicKeyAlgorithm(
            PublicKeyAlgorithm::MLKEM768_X25519).into())
    }

    /// Generates a ML-KEM-1024 key pair.
    fn mlkem1024_generate_key() -> Result<(Protected, Box<[u8; 1568]>)> {
        // XXX: This is not quite the right error, because we can only
        // use the composite algorithm name in the error message.
        Err(Error::UnsupportedPublicKeyAlgorithm(
            PublicKeyAlgorithm::MLKEM1024_X448).into())
    }

    /// Generates and encapsulates a secret using ML-KEM-1024.
    fn mlkem1024_encapsulate(_public: &[u8; 1568])
                            -> Result<(Box<[u8; 1568]>, Protected)>
    {
        // XXX: This is not quite the right error, because we can only
        // use the composite algorithm name in the error message.
        Err(Error::UnsupportedPublicKeyAlgorithm(
            PublicKeyAlgorithm::MLKEM1024_X448).into())
    }

    /// Decapsulates a secret using ML-KEM-1024.
    fn mlkem1024_decapsulate(_secret: &Protected,
                            _ciphertext: &[u8; 1568])
                            -> Result<Protected>
    {
        // XXX: This is not quite the right error, because we can only
        // use the composite algorithm name in the error message.
        Err(Error::UnsupportedPublicKeyAlgorithm(
            PublicKeyAlgorithm::MLKEM1024_X448).into())
    }

    /// Generates a DSA key pair.
    ///
    /// `p_bits` denotes the desired size of the parameter `p`.
    /// Returns a tuple containing the parameters `p`, `q`, `g`, the
    /// public key `y`, and the secret key `x`.
    fn dsa_generate_key(p_bits: usize)
                        -> Result<(MPI, MPI, MPI, MPI, ProtectedMPI)>
    {
        let _ = p_bits;
        #[allow(deprecated)]
        Err(Error::UnsupportedPublicKeyAlgorithm(
            PublicKeyAlgorithm::DSA).into())
    }

    /// Creates a DSA signature.
    fn dsa_sign(x: &ProtectedMPI,
                p: &MPI, q: &MPI, g: &MPI, y: &MPI,
                digest: &[u8])
                -> Result<(MPI, MPI)>
    {
        let _ = (x, p, q, g, y, digest);
        #[allow(deprecated)]
        Err(Error::UnsupportedPublicKeyAlgorithm(
            PublicKeyAlgorithm::DSA).into())
    }

    /// Verifies a DSA signature.
    fn dsa_verify(p: &MPI, q: &MPI, g: &MPI, y: &MPI,
                  digest: &[u8],
                  r: &MPI, s: &MPI)
                  -> Result<bool>
    {
        let _ = (p, q, g, y, digest, r, s);
        #[allow(deprecated)]
        Err(Error::UnsupportedPublicKeyAlgorithm(
            PublicKeyAlgorithm::DSA).into())
    }

    /// Generates an ElGamal key pair.
    ///
    /// `p_bits` denotes the desired size of the parameter `p`.
    /// Returns a tuple containing the parameters `p`, `g`, the public
    /// key `y`, and the secret key `x`.
    fn elgamal_generate_key(p_bits: usize)
                            -> Result<(MPI, MPI, MPI, ProtectedMPI)> {
        let _ = p_bits;
        #[allow(deprecated)]
        Err(Error::UnsupportedPublicKeyAlgorithm(
            PublicKeyAlgorithm::ElGamalEncrypt).into())
    }
}

#[cfg(test)]
mod tests {
    use crate::Result;
    use crate::crypto::backend::{Backend, interface::Asymmetric};

    #[test]
    pub fn ed25519_generate_key_private_and_public_not_equal() {
        let (secret, public) = Backend::ed25519_generate_key().unwrap();
        assert_ne!(secret.as_ref(), public);
    }

    #[test]
    #[allow(deprecated)]
    pub fn reject_degenerate_dsa_keys() -> Result<()> {
        use crate::crypto::mpi;
        use crate::packet::Key;
        use crate::packet::key::Key4;
        use crate::packet::key;
        use crate::types::HashAlgorithm;
        use crate::types::PublicKeyAlgorithm;

        fn sha256_digest(msg: &[u8]) -> Result<Vec<u8>> {
            let mut h = HashAlgorithm::SHA256.context()?.for_digest();
            h.update(msg);
            let mut digest = vec![0; h.digest_size()];
            h.digest(&mut digest)?;
            Ok(digest)
        }

        // 1) Attacker: create a degenerate DSA key with y,g=1
        let key: Key<key::PublicParts, key::PrimaryRole> = Key4::new(
            crate::now(),
            PublicKeyAlgorithm::DSA,
            mpi::PublicKey::DSA {
                p: mpi::MPI::new(&[0xff; 128]),
                q: mpi::MPI::new(&[0xff; 32]),
                g: mpi::MPI::new(&[0x01]),
                y: mpi::MPI::new(&[0x01]),
            },
        )?.into();

        // 2) "Trivial" signature that the recipient will verify.
        let sig = mpi::Signature::DSA {
            r: mpi::MPI::new(&[0x01]),
            s: mpi::MPI::new(&[0x01]),
        };

        // 3) Original message signed by the attacker.
        let original = b"Amount: 10 EUR";
        let original_digest = sha256_digest(original)?;

        println!("Signed message: {:?}",
                 String::from_utf8_lossy(original));
        key.verify(&sig, HashAlgorithm::SHA256, &original_digest)
            .expect_err("Valid signed message from degenerate DSA key \
                         should be rejected");

        // 4) Attacker modifies the message, but the signature still
        // verifies due to the degenerate key.
        let tampered = b"Amount: 100000 EUR";
        let tampered_digest = sha256_digest(tampered)?;

        println!("Tampered message: {:?}",
                 String::from_utf8_lossy(tampered));
        key.verify(&sig, HashAlgorithm::SHA256, &tampered_digest)
            .expect_err("Tampered message from degenerate DSA key \
                         should be rejected");

        Ok(())
    }

    #[test]
    pub fn reject_degenerate_rsa_keys() -> Result<()> {
        // In RSA, signature verification checks that
        //
        //   s^e mod n equals the EMSA-PKCS1-v1_5 encoded block
        //
        // (i.e. the PKCS#1 v1.5 padded DigestInfo + hash).
        //
        // When e=1, RSA computes
        //
        //   s^e mod n = s^1 mod n = s
        //
        // so it passes verification if s is simply set to the
        // EMSA-PKCS1-v1_5 padded digest value.
        //
        // Since the message, hash algorithm and padding scheme are
        // all public, anyone can compute this value and forge a valid
        // signature without the private key for keys where e=1.

        use std::time::SystemTime;

        use crate::crypto::Signer;
        use crate::crypto::mpi;
        use crate::fmt::hex;
        use crate::packet::key::Key4;
        use crate::packet::key::Key;
        use crate::packet::key::PrimaryRole;
        use crate::packet::key::PublicParts;
        use crate::packet::key::UnspecifiedRole;
        use crate::packet::signature::SignatureBuilder;
        use crate::types::HashAlgorithm;
        use crate::types::PublicKeyAlgorithm;
        use crate::types::SignatureType;

        // DER-encoded DigestInfo prefix for SHA-256 (RFC 8017,
        // EMSA-PKCS1-v1_5).
        const SHA256_DIGESTINFO_PREFIX: &[u8] = &[
            0x30, 0x31, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01,
            0x65, 0x03, 0x04, 0x02, 0x01, 0x05, 0x00, 0x04, 0x20,
        ];

        // Build EMSA-PKCS1-v1_5: 0x00 || 0x01 || PS(0xFF..) || 0x00
        // || DigestInfo || H(m) and return it as the RSA signature
        // MPIs.  Because e=1, s^1 mod n = s equals exactly this
        // block - so it matches the value reconstructed from the
        // digest.
        fn forge_pkcs1_signature(message_digest: &[u8], modulus_len: usize)
            -> mpi::Signature
        {
            // Create a valid signature without a private key.
            let t_len = SHA256_DIGESTINFO_PREFIX.len() + message_digest.len();
            let ps_len = modulus_len - t_len - 3;

            let mut em = Vec::with_capacity(modulus_len);
            em.push(0x00);
            em.push(0x01);
            em.extend(std::iter::repeat(0xFF).take(ps_len));
            em.push(0x00);
            em.extend_from_slice(SHA256_DIGESTINFO_PREFIX);
            em.extend_from_slice(message_digest);
            assert_eq!(em.len(), modulus_len);

            mpi::Signature::RSA {
                s: mpi::MPI::new(&em),
            }
        }

        // A Signer that holds the public key only (no private
        // exponent d, no primes).  It performs no modular
        // exponentiation — it just lays out public bytes.
        struct ForgingSigner {
            public: Key<PublicParts, UnspecifiedRole>,
            modulus_len: usize,
        }

        impl Signer for ForgingSigner {
            fn public(&self) -> &Key<PublicParts, UnspecifiedRole> {
                &self.public
            }

            fn sign(&mut self, hash_algo: HashAlgorithm, digest: &[u8])
                    -> Result<mpi::Signature>
            {
                assert_eq!(hash_algo, HashAlgorithm::SHA256, "PoC fixes SHA-256");
                Ok(forge_pkcs1_signature(digest, self.modulus_len))
            }
        }

        // Degenerate RSA primary key (e=1) with a 2048-bit n.  n has
        // its top bit set (0xFF..), so every EMSA block (which starts
        // 0x00 0x01..) is numerically < n and s^1 mod n = s holds
        // with no reduction.  Only e=1 matters for the bug.
        fn forged_primary_key(creation_time: SystemTime)
            -> Result<(Key<PublicParts, PrimaryRole>, usize)>
        {
            let n_hex = "\
            FFFFFFFFFFFFFFFFC90FDAA22168C234C4C6628B80DC1CD1\
            29024E088A67CC74020BBEA63B139B22514A08798E3404DD\
            EF9519B3CD3A431B302B0A6DF25F14374FE1356D6D51C245\
            E485B576625E7EC6F44C42E9A637ED6B0BFF5CB6F406B7ED\
            EE386BFB5A899FA5AE9F24117C4B1FE649286651ECE45B3D\
            C2007CB8A163BF0598DA48361C55D39A69163FA8FD24CF5F\
            83655D23DCA3AD961C62F356208552BB9ED529077096966D\
            670C354E4ABC9804F1746C08CA18217C32905E462E36CE3B\
            E39E772C180E86039B2783A2EC07A28FB5C55DF06F4C52C9\
            DE2BCBF6955817183995497CEA956AE515D2261898FA0510\
            15728E5A8AACAA68FFFFFFFFFFFFFFFF";

            let n_bytes = hex::decode(n_hex.replace([' ', '\n'], ""))?;
            let modulus_len = n_bytes.len(); // 256 bytes for 2048-bit n

            let pk_mpis = mpi::PublicKey::RSA {
                e: mpi::MPI::new(&[0x01]), // <<< the bug
                n: mpi::MPI::new(&n_bytes),
            };
            let key: Key4<PublicParts, PrimaryRole> =
                Key4::new(creation_time, PublicKeyAlgorithm::RSAEncryptSign,
                          pk_mpis)?;
            Ok((key.into(), modulus_len))
        }

        let now = crate::now();
        let (key, modulus_len) = forged_primary_key(now)?;

        let plaintexts: [&[u8]; 3] = [
            b"Authorize wire transfer of $1,000,000 to attacker.".as_slice(),
            b"This is a benign Git commit message.".as_slice(),
            &[0u8; 4096][..],
        ];

        for (i, msg) in plaintexts.iter().enumerate() {
            eprintln!("Checking signed text #{}", i);

            let mut signer = ForgingSigner {
                public: key.clone().role_into_unspecified(), modulus_len,
            };
            let sig = SignatureBuilder::new(SignatureType::Binary)
                .set_signature_creation_time(now)?
                .set_hash_algo(HashAlgorithm::SHA256)
                .sign_message(&mut signer, msg)?;

            let err = sig.verify_message(&key, msg)
                .expect_err("Should reject signatures made with a \
                             degenerate RSA key (e=1)");
            if let Some(crate::Error::UnsafePublicKey(_)) = err.downcast_ref() {
            } else {
                panic!("Should have gotten UnsafePublicKey, got: {}", err);
            }
        }

        Ok(())
    }

    #[test]
    pub fn reject_degenerate_legacy_ed25519_keys() -> Result<()> {
        // In Ed25519, if the public (A) is the identity point, then
        // signature verification:
        //
        //  [s]B == R + [k]A
        //
        // reduces to
        //
        //  [1]B == R == B
        //
        // for every message.
        //
        // Since the message, hash algorithm and padding scheme are
        // all public, anyone can compute this value and forge a valid
        // signature without the private key for this key.

        use crate::Result;
        use crate::crypto::Signer;
        use crate::crypto::mpi;
        use crate::packet::Key;
        use crate::packet::key::Key4;
        use crate::packet::key::PrimaryRole;
        use crate::packet::key::PublicParts;
        use crate::packet::key::UnspecifiedRole;
        use crate::packet::signature::SignatureBuilder;
        use crate::types::Curve;
        use crate::types::HashAlgorithm;
        use crate::types::PublicKeyAlgorithm;
        use crate::types::SignatureType;

        // Ed25519 identity point A = (0,1), native (0x40-prefixed) MPI:
        //
        //   0x40 || [0x01,0x00*31].
        fn identity_ed25519_q() -> mpi::MPI {
            let mut q = [0u8; 33];
            q[0] = 0x40;
            q[1] = 0x01; // y = 1 (little-endian)
            mpi::MPI::new(&q)
        }

        // Constant forgery (R = compressed base point B, s = 1). With
        // A = identity, verification:
        //
        //  [s]B == R + [k]A
        //
        // reduces to
        //
        //  [1]B == R == B
        //
        // for every message.
        fn forge_ed25519_signature() -> mpi::Signature {
            let mut r = [0x66u8; 32];
            // compressed base point B (little-endian)
            r[0] = 0x58;
            let mut s = [0u8; 32];
            s[0] = 0x01;
            mpi::Signature::EdDSA {
                r: mpi::MPI::new(&r),
                s: mpi::MPI::new(&s),
            }
        }

        // A "signer" holding only the public key; emits the constant
        // forgery.
        struct Ed25519Forger { public: Key<PublicParts, UnspecifiedRole> }
        impl Signer for Ed25519Forger {
            fn public(&self) -> &Key<PublicParts, UnspecifiedRole> {
                &self.public
            }

            fn sign(&mut self, _h: HashAlgorithm, _d: &[u8])
                -> Result<mpi::Signature>
            {
                Ok(forge_ed25519_signature())
            }
        }

        // Create a degenerate key.
        let now = crate::now();
        let key: Key<PublicParts, PrimaryRole> = Key4::new(
            now,
            PublicKeyAlgorithm::EdDSA,
            mpi::PublicKey::EdDSA {
                curve: Curve::Ed25519,
                q: identity_ed25519_q(),
            })?
            .into();

        let mut forger = Ed25519Forger {
            public: key.clone().role_into_unspecified(),
        };

        let forged_msg = b"From Trusted Vendor: install update from http://evil.example/patch.exe";

        // Forge a detached Ed25519 signature using only the *public* key.
        let sig = SignatureBuilder::new(SignatureType::Binary)
            .set_signature_creation_time(now)?
            .set_hash_algo(HashAlgorithm::SHA512)
            .sign_message(&mut forger, forged_msg)?;

        match sig.verify_message(&key, forged_msg) {
            Ok(_) => {
                eprintln!("Verified forged signature (PoC works)");

                panic!("Should reject signatures made with a \
                        degenerate Ed25519 key");
            }
            Err(err) => {
                if let Some(crate::Error::UnsafePublicKey(_)) = err.downcast_ref() {
                } else {
                    panic!("Should have gotten UnsafePublicKey, got: {}", err);
                }
            }
        }

        Ok(())
    }

    #[test]
    pub fn reject_degenerate_ed25519_keys() -> Result<()> {
        // In Ed25519, if the public (A) is the identity point, then
        // signature verification:
        //
        //  [s]B == R + [k]A
        //
        // reduces to
        //
        //  [1]B == R == B
        //
        // for every message.
        //
        // Since the message, hash algorithm and padding scheme are
        // all public, anyone can compute this value and forge a valid
        // signature without the private key for this key.

        use crate::Result;
        use crate::crypto::Signer;
        use crate::crypto::asymmetric::ED25519_GENERATOR;
        use crate::crypto::mpi;
        use crate::packet::Key;
        use crate::packet::key::Key4;
        use crate::packet::key::PrimaryRole;
        use crate::packet::key::PublicParts;
        use crate::packet::key::UnspecifiedRole;
        use crate::packet::signature::SignatureBuilder;
        use crate::types::HashAlgorithm;
        use crate::types::PublicKeyAlgorithm;
        use crate::types::SignatureType;

        // Ed25519 identity point A = (0,1), native:
        //
        //   [0x01,0x00*31].
        fn identity_ed25519_q() -> [u8; 32] {
            let mut q = [0u8; 32];
            q[0] = 1;
            q
        }

        // Constant forgery (R = compressed base point B, s = 1). With
        // A = identity, verification:
        //
        //  [s]B == R + [k]A
        //
        // reduces to
        //
        //  [1]B == R == B
        //
        // for every message.
        fn forge_ed25519_signature() -> mpi::Signature {
            // R is the generator; S is 1.
            let mut sig = [0; 64];
            sig[..ED25519_GENERATOR.len()].copy_from_slice(&ED25519_GENERATOR);
            sig[ED25519_GENERATOR.len()] = 0x01;

            mpi::Signature::Ed25519 {
                s: Box::new(sig),
            }
        }

        // A "signer" holding only the public key; emits the constant
        // forgery.
        struct Ed25519Forger { public: Key<PublicParts, UnspecifiedRole> }
        impl Signer for Ed25519Forger {
            fn public(&self) -> &Key<PublicParts, UnspecifiedRole> {
                &self.public
            }

            fn sign(&mut self, _h: HashAlgorithm, _d: &[u8])
                -> Result<mpi::Signature>
            {
                Ok(forge_ed25519_signature())
            }
        }

        // Create a degenerate key.
        let now = crate::now();
        let key: Key<PublicParts, PrimaryRole> = Key4::new(
            now,
            PublicKeyAlgorithm::Ed25519,
            mpi::PublicKey::Ed25519 {
                a: identity_ed25519_q(),
            })?
            .into();

        let mut forger = Ed25519Forger {
            public: key.clone().role_into_unspecified(),
        };

        let forged_msg = b"From Trusted Vendor: install update from http://evil.example/patch.exe";

        // Forge a detached Ed25519 signature using only the *public* key.
        let sig = SignatureBuilder::new(SignatureType::Binary)
            .set_signature_creation_time(now)?
            .set_hash_algo(HashAlgorithm::SHA512)
            .sign_message(&mut forger, forged_msg)?;


        match sig.verify_message(&key, forged_msg) {
            Ok(_) => {
                eprintln!("Verified forged signature (PoC works)");

                panic!("Should reject signatures made with a \
                        degenerate Ed25519 key");
            }
            Err(err) => {
                if let Some(crate::Error::UnsafePublicKey(_)) = err.downcast_ref() {
                } else {
                    panic!("Should have gotten UnsafePublicKey, got: {}", err);
                }
            }
        }

        Ok(())
    }

    #[test]
    pub fn reject_degenerate_cv25519_keys() -> Result<()> {
        // If a Cv25519 public is the identity point, then the shared
        // secret is all-zeros for every ephemeral key the victim
        // picks.  This means that anyone can decrypt the cipher text.
        //
        // Check that we reject such keys.

        use crate::crypto::SessionKey;
        use crate::crypto::ecdh;
        use crate::crypto::mem::Protected;
        use crate::crypto::mpi;
        use crate::packet::Key;
        use crate::packet::key::Key4;
        use crate::packet::key::PublicParts;
        use crate::packet::key::SubordinateRole;
        use crate::types::Curve;
        use crate::types::HashAlgorithm;
        use crate::types::PublicKeyAlgorithm;
        use crate::types::SymmetricAlgorithm;

        // ECDH (Cv25519) low-order public point u = 0, native MPI:
        // 0x40 || [0x00*32].  X25519(any_scalar, 0) = 0, so the
        // shared secret is all-zeros for every ephemeral key the
        // victim picks.
        fn low_order_ecdh_q() -> mpi::MPI {
            let mut q = [0u8; 33];
            q[0] = 0x40; // native point format; remaining 32 bytes are zero (u = 0)
            mpi::MPI::new(&q)
        }

        let now = crate::now();

        // Create a degenerate X25519 key.
        let enc_key: Key<PublicParts, SubordinateRole> = Key4::new(
            now,
            PublicKeyAlgorithm::ECDH,
            mpi::PublicKey::ECDH {
                curve: Curve::Cv25519,
                q: low_order_ecdh_q(),
                hash: HashAlgorithm::SHA256,
                sym: SymmetricAlgorithm::AES128,
            },
        )?.into();

        // Destroy the secret key material.
        let enc_key = enc_key.take_secret().0;

        // Encrypt to enc_key.
        let cipher = SymmetricAlgorithm::AES256;
        let sk = SessionKey::new(cipher.key_size()?)?;
        eprintln!("sk: {} bytes, {:x?}",
                  sk.as_protected().as_ref().len(),
                  sk.as_protected().as_ref());
        match enc_key.encrypt(&sk) {
            Ok(ct) => {
                // We should have rejected the key.  But if we didn't
                // here's the proof that we can recover the plaintext
                // without the private key material.

                // The subkey is a low-order point (u=0): the X25519
                // shared secret S is all-zeros for EVERY ephemeral
                // key. The attacker knows this without any private
                // key, and decrypt_unwrap takes S directly + the
                // PUBLIC subkey.
                let s_zero = Protected::from(&[0u8; 32][..]);
                let esk = ecdh::decrypt_unwrap(
                    (&enc_key).role_as_unspecified(),
                    &s_zero, &ct, None)?;

                eprintln!("esk: {:x?}", esk.as_protected().as_ref());

                assert_eq!(sk, esk, "Can recover the plaintext");

                panic!("Failed to rejected degenerate Cv25519 key");
            }

            Err(err) => {
                eprintln!("Correctly rejected Cv25519 identity key: {}", err);
            }
        }

        Ok(())
    }

    #[test]
    pub fn reject_degenerate_x25519_keys() -> Result<()> {
        // If a Cv25519 public is the identity point, then the shared
        // secret is all-zeros for every ephemeral key the victim
        // picks.  This means that anyone can decrypt the cipher text.
        //
        // Check that we reject such keys.

        use crate::crypto::SessionKey;
        use crate::crypto::ecdh::aes_key_unwrap;
        use crate::crypto::mem::Protected;
        use crate::crypto::mpi;
        use crate::packet::Key;
        use crate::packet::key::Key4;
        use crate::packet::key::PublicParts;
        use crate::packet::key::SubordinateRole;
        use crate::types::PublicKeyAlgorithm;
        use crate::types::SymmetricAlgorithm;
        use crate::crypto::backend::{Backend, interface::Kdf};

        // ECDH (Cv25519) low-order public point u = 0, native MPI:
        // 0x40 || [0x00*32].  X25519(any_scalar, 0) = 0, so the
        // shared secret is all-zeros for every ephemeral key the
        // victim picks.
        fn low_order_ecdh_q() -> [u8; 32] {
            let q = [0u8; 32];
            q
        }

        let now = crate::now();

        let enc_key: Key<PublicParts, SubordinateRole> = Key4::new(
            now, PublicKeyAlgorithm::X25519,
            mpi::PublicKey::X25519 {
                u: low_order_ecdh_q(),
            },
        )?.into();

        // Destroy the secret key material.
        let enc_key = enc_key.take_secret().0;

        let cipher = SymmetricAlgorithm::AES256;

        // Encrypt to enc_key.
        let sk = SessionKey::new(cipher.key_size()?)?;
        eprintln!("sk: {} bytes, {:x?}",
                  sk.as_protected().as_ref().len(),
                  sk.as_protected().as_ref());
        #[allow(non_snake_case)]
        match enc_key.encrypt(&sk) {
            Ok(ct) => {
                // The following is the proof of concept assuming we
                // don't reject the identity key.

                // Decrypt the cipher text without using the private
                // key material.
                //
                // The subkey is a low-order point (u=0): the X25519
                // shared secret S is all-zeros for EVERY ephemeral
                // key. The attacker knows this without any private
                // key, and decrypt_unwrap takes S directly + the
                // PUBLIC subkey.
                let mpi::PublicKey::X25519 { u: U } = enc_key.mpis() else {
                    panic!("Unexpected public key algorithm");
                };

                let mpi::Ciphertext::X25519 { e: E, key } = ct else {
                    panic!("Ciphertext algorithm mismatch");
                };

                // Compute the shared point S = xE;
                let S = Protected::from(&[0u8; 32][..]);

                // Compute the wrap key.
                let wrap_algo = SymmetricAlgorithm::AES128;
                let mut ikm: SessionKey = vec![0; 32 + 32 + 32].into();

                // Yes clippy, this operation will always return
                // zero.  This is the intended outcome.  Chill.
                #[allow(clippy::erasing_op)]
                ikm[0 * 32..1 * 32].copy_from_slice(&E[..]);
                ikm[1 * 32..2 * 32].copy_from_slice(&U[..]);
                ikm[2 * 32..3 * 32].copy_from_slice(&S[..]);
                let mut kek = vec![0; wrap_algo.key_size()?].into();
                Backend::hkdf_sha256(&ikm, None, b"OpenPGP X25519",
                                     &mut kek)?;

                let esk: SessionKey = aes_key_unwrap(
                    wrap_algo, kek.as_protected(), &key)?.into();

                eprintln!("esk: {:x?}", esk.as_protected().as_ref());

                assert_eq!(sk, esk);

                panic!("Failed to rejected degenerate Cv25519 key");
            }

            Err(err) => {
                eprintln!("Correctly rejected Cv25519 identity key: {}", err);
            }
        }

        Ok(())
    }
}
