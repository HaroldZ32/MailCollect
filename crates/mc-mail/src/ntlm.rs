//! NTLMv2 client for the on-prem Exchange EWS adapter (MS-NLMP).
//!
//! Written by hand on purpose: the frozen dependency set has no MD4/MD5 crate
//! and no NTLM library (OpenSSL 3 also refuses MD4 by default), so MD4
//! (RFC 1320), MD5 (RFC 1321) and HMAC-MD5 (RFC 2104) live here with their RFC
//! test vectors. Only the EWS adapter uses this module.
//!
//! Security boundaries:
//! - the password exists only as bytes inside this module and is never logged;
//! - every error is a typed [`MailError`] without the password in the text;
//! - the handshake is stateless: the server sends the challenge on every 401,
//!   so the adapter can retry the three-step exchange safely.

use std::io::Read as _;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;

use crate::errors::MailError;

/// The `NTLMSSP\0` protocol signature.
pub const NTLM_SIGNATURE: [u8; 8] = [0x4e, 0x54, 0x4c, 0x4d, 0x53, 0x53, 0x50, 0x00];

/// `UNICODE | OEM | REQUEST_TARGET | NTLM | ALWAYS_SIGN |
/// EXTENDED_SESSIONSECURITY | TARGET_INFO`.
pub const NTLM_FLAGS: u32 = 0x0088_8207;

/// 100 ns intervals between 1601-01-01 (FILETIME epoch) and 1970-01-01.
///
/// The reference TypeScript constant (`11_644_473_600_000_000`) is one decimal
/// digit short — it multiplies the 11,644,473,600 seconds by 10^6 instead of
/// 10^7 — so the timestamp would be off by about 332 years.
/// MS-NLMP §2.2.2.1 wins: the correct value is 116,444,736,000,000,000.
pub const NTLM_TIMESTAMP_EPOCH_OFFSET: u64 = 116_444_736_000_000_000;

/// Optional injection points, used by tests and for the per-account domain.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NtlmOptions {
    /// NTLM domain (`ewsDomain`), empty for a plain username login.
    pub domain: String,
    /// Workstation name sent in Type1/Type3; empty is valid.
    pub workstation: String,
    /// Fixed FILETIME source in Unix milliseconds (tests only).
    pub now_ms: Option<u64>,
    /// Fixed 8-byte client challenge (tests only).
    pub client_challenge: Option<[u8; 8]>,
}

/// A `WWW-Authenticate` verdict.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NtlmChallenge {
    /// The header offered NTLM at all.
    pub offered: bool,
    /// The base64 challenge token, when the header carried one.
    pub token: Option<String>,
}

/// Everything the challenge (Type 2) tells a client.
struct Type2 {
    server_challenge: [u8; 8],
    target_info: Vec<u8>,
}

/// A stateless NTLMv2 client: `negotiate()` produces Type 1,
/// `authenticate(challenge)` produces Type 3.
#[derive(Clone)]
pub struct NtlmClient {
    user: String,
    password: String,
    options: NtlmOptions,
}

impl std::fmt::Debug for NtlmClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NtlmClient")
            .field("user", &self.user)
            .field("options", &self.options)
            .finish_non_exhaustive()
    }
}

impl NtlmClient {
    /// Build a client. The password is moved into the struct and only ever
    /// hashed from there.
    #[must_use]
    pub fn new(user: impl Into<String>, password: impl Into<String>, options: NtlmOptions) -> Self {
        Self {
            user: user.into(),
            password: password.into(),
            options,
        }
    }

    /// The base64 Type 1 (`NEGOTIATE`) message.
    #[must_use]
    pub fn negotiate(&self) -> String {
        BASE64.encode(build_negotiate(
            &self.options.domain,
            &self.options.workstation,
        ))
    }

    /// The base64 Type 3 (`AUTHENTICATE`) message for a server challenge.
    pub fn authenticate(&self, challenge_base64: &str) -> Result<String, MailError> {
        let decoded = BASE64
            .decode(challenge_base64.trim())
            .map_err(|_| protocol("NTLM 挑战不是合法的 base64"))?;
        let type2 = parse_type2(&decoded)?;
        build_authenticate(&self.user, &self.password, &self.options, &type2)
            .map(|bytes| BASE64.encode(bytes))
    }
}

/// Parse one `WWW-Authenticate` header value.
#[must_use]
pub fn parse_challenge(header: Option<&str>) -> NtlmChallenge {
    let Some(header) = header else {
        return NtlmChallenge {
            offered: false,
            token: None,
        };
    };
    let mut offered = false;
    let mut quoted = false;
    let mut escaped = false;
    let challenges = header.split(|ch| {
        if std::mem::take(&mut escaped) {
            return false;
        }
        match ch {
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            ',' => return !quoted,
            _ => {}
        }
        false
    });
    for challenge in challenges {
        let mut parts = challenge.split_ascii_whitespace();
        if !parts
            .next()
            .is_some_and(|scheme| scheme.eq_ignore_ascii_case("NTLM"))
        {
            continue;
        }
        offered = true;
        if let Some(token) = parts.next().filter(|part| {
            part.bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'='))
        }) {
            return NtlmChallenge {
                offered,
                token: Some(token.to_owned()),
            };
        }
    }
    NtlmChallenge {
        offered,
        token: None,
    }
}

/* --------------------------------- MD4 ----------------------------------- */

/// MD4 (RFC 1320), required by the NTLM `NT hash`.
#[must_use]
pub fn md4(input: &[u8]) -> [u8; 16] {
    const ORDER2: [usize; 16] = [0, 4, 8, 12, 1, 5, 9, 13, 2, 6, 10, 14, 3, 7, 11, 15];
    const ORDER3: [usize; 16] = [0, 8, 4, 12, 2, 10, 6, 14, 1, 9, 5, 13, 3, 11, 7, 15];
    const SHIFTS1: [u32; 4] = [3, 7, 11, 19];
    const SHIFTS2: [u32; 4] = [3, 5, 9, 13];
    const SHIFTS3: [u32; 4] = [3, 9, 11, 15];

    let mut a: u32 = 0x6745_2301;
    let mut b: u32 = 0xefcd_ab89;
    let mut c: u32 = 0x98ba_dcfe;
    let mut d: u32 = 0x1032_5476;

    let padded = padded(input);
    for chunk in padded.chunks(64) {
        let mut words = [0u32; 16];
        for (index, word) in words.iter_mut().enumerate() {
            *word = u32::from_le_bytes([
                chunk[index * 4],
                chunk[index * 4 + 1],
                chunk[index * 4 + 2],
                chunk[index * 4 + 3],
            ]);
        }
        let (before_a, before_b, before_c, before_d) = (a, b, c, d);

        for (index, word) in words.iter().copied().enumerate() {
            let shift = SHIFTS1[index % 4];
            match index % 4 {
                0 => {
                    a = a
                        .wrapping_add(f(b, c, d))
                        .wrapping_add(word)
                        .rotate_left(shift)
                }
                1 => {
                    d = d
                        .wrapping_add(f(a, b, c))
                        .wrapping_add(word)
                        .rotate_left(shift)
                }
                2 => {
                    c = c
                        .wrapping_add(f(d, a, b))
                        .wrapping_add(word)
                        .rotate_left(shift)
                }
                _ => {
                    b = b
                        .wrapping_add(f(c, d, a))
                        .wrapping_add(word)
                        .rotate_left(shift)
                }
            }
        }
        for (index, pick) in ORDER2.iter().copied().enumerate() {
            let value = words[pick].wrapping_add(0x5a82_7999);
            let shift = SHIFTS2[index % 4];
            match index % 4 {
                0 => {
                    a = a
                        .wrapping_add(g(b, c, d))
                        .wrapping_add(value)
                        .rotate_left(shift)
                }
                1 => {
                    d = d
                        .wrapping_add(g(a, b, c))
                        .wrapping_add(value)
                        .rotate_left(shift)
                }
                2 => {
                    c = c
                        .wrapping_add(g(d, a, b))
                        .wrapping_add(value)
                        .rotate_left(shift)
                }
                _ => {
                    b = b
                        .wrapping_add(g(c, d, a))
                        .wrapping_add(value)
                        .rotate_left(shift)
                }
            }
        }
        for (index, pick) in ORDER3.iter().copied().enumerate() {
            let value = words[pick].wrapping_add(0x6ed9_eba1);
            let shift = SHIFTS3[index % 4];
            match index % 4 {
                0 => {
                    a = a
                        .wrapping_add(h(b, c, d))
                        .wrapping_add(value)
                        .rotate_left(shift)
                }
                1 => {
                    d = d
                        .wrapping_add(h(a, b, c))
                        .wrapping_add(value)
                        .rotate_left(shift)
                }
                2 => {
                    c = c
                        .wrapping_add(h(d, a, b))
                        .wrapping_add(value)
                        .rotate_left(shift)
                }
                _ => {
                    b = b
                        .wrapping_add(h(c, d, a))
                        .wrapping_add(value)
                        .rotate_left(shift)
                }
            }
        }

        a = a.wrapping_add(before_a);
        b = b.wrapping_add(before_b);
        c = c.wrapping_add(before_c);
        d = d.wrapping_add(before_d);
    }

    let mut digest = [0u8; 16];
    digest[..4].copy_from_slice(&a.to_le_bytes());
    digest[4..8].copy_from_slice(&b.to_le_bytes());
    digest[8..12].copy_from_slice(&c.to_le_bytes());
    digest[12..].copy_from_slice(&d.to_le_bytes());
    digest
}

fn f(x: u32, y: u32, z: u32) -> u32 {
    (x & y) | (!x & z)
}

fn g(x: u32, y: u32, z: u32) -> u32 {
    (x & y) | (x & z) | (y & z)
}

fn h(x: u32, y: u32, z: u32) -> u32 {
    x ^ y ^ z
}

/* --------------------------------- MD5 ----------------------------------- */

/// MD5 (RFC 1321), required by HMAC-MD5 in NTLMv2.
#[must_use]
pub fn md5(input: &[u8]) -> [u8; 16] {
    const K: [u32; 64] = [
        0xd76a_a478,
        0xe8c7_b756,
        0x2420_70db,
        0xc1bd_ceee,
        0xf57c_0faf,
        0x4787_c62a,
        0xa830_4613,
        0xfd46_9501,
        0x6980_98d8,
        0x8b44_f7af,
        0xffff_5bb1,
        0x895c_d7be,
        0x6b90_1122,
        0xfd98_7193,
        0xa679_438e,
        0x49b4_0821,
        0xf61e_2562,
        0xc040_b340,
        0x265e_5a51,
        0xe9b6_c7aa,
        0xd62f_105d,
        0x0244_1453,
        0xd8a1_e681,
        0xe7d3_fbc8,
        0x21e1_cde6,
        0xc337_07d6,
        0xf4d5_0d87,
        0x455a_14ed,
        0xa9e3_e905,
        0xfcef_a3f8,
        0x676f_02d9,
        0x8d2a_4c8a,
        0xfffa_3942,
        0x8771_f681,
        0x6d9d_6122,
        0xfde5_380c,
        0xa4be_ea44,
        0x4bde_cfa9,
        0xf6bb_4b60,
        0xbebf_bc70,
        0x289b_7ec6,
        0xeaa1_27fa,
        0xd4ef_3085,
        0x0488_1d05,
        0xd9d4_d039,
        0xe6db_99e5,
        0x1fa2_7cf8,
        0xc4ac_5665,
        0xf429_2244,
        0x432a_ff97,
        0xab94_23a7,
        0xfc93_a039,
        0x655b_59c3,
        0x8f0c_cc92,
        0xffef_f47d,
        0x8584_5dd1,
        0x6fa8_7e4f,
        0xfe2c_e6e0,
        0xa301_4314,
        0x4e08_11a1,
        0xf753_7e82,
        0xbd3a_f235,
        0x2ad7_d2bb,
        0xeb86_d391,
    ];
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10,
        15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];

    let mut a0: u32 = 0x6745_2301;
    let mut b0: u32 = 0xefcd_ab89;
    let mut c0: u32 = 0x98ba_dcfe;
    let mut d0: u32 = 0x1032_5476;

    let padded = padded(input);
    for chunk in padded.chunks(64) {
        let mut words = [0u32; 16];
        for (index, word) in words.iter_mut().enumerate() {
            *word = u32::from_le_bytes([
                chunk[index * 4],
                chunk[index * 4 + 1],
                chunk[index * 4 + 2],
                chunk[index * 4 + 3],
            ]);
        }
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);

        for (index, shift) in S.iter().copied().enumerate() {
            let (mixed, pick) = match index {
                0..=15 => ((b & c) | (!b & d), index),
                16..=31 => ((d & b) | (!d & c), (5 * index + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * index + 5) % 16),
                _ => (c ^ (b | !d), (7 * index) % 16),
            };
            let temp = d;
            d = c;
            c = b;
            b = b.wrapping_add(
                a.wrapping_add(mixed)
                    .wrapping_add(K[index])
                    .wrapping_add(words[pick])
                    .rotate_left(shift),
            );
            a = temp;
        }

        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }

    let mut digest = [0u8; 16];
    digest[..4].copy_from_slice(&a0.to_le_bytes());
    digest[4..8].copy_from_slice(&b0.to_le_bytes());
    digest[8..12].copy_from_slice(&c0.to_le_bytes());
    digest[12..].copy_from_slice(&d0.to_le_bytes());
    digest
}

/// HMAC-MD5 (RFC 2104), with the standard 64-byte block.
#[must_use]
pub fn hmac_md5(key: &[u8], data: &[u8]) -> [u8; 16] {
    let mut block = [0u8; 64];
    if key.len() > 64 {
        block[..16].copy_from_slice(&md5(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }

    let mut inner = Vec::with_capacity(64 + data.len());
    inner.extend(block.iter().map(|byte| byte ^ 0x36));
    inner.extend_from_slice(data);
    let inner_hash = md5(&inner);

    let mut outer = Vec::with_capacity(80);
    outer.extend(block.iter().map(|byte| byte ^ 0x5c));
    outer.extend_from_slice(&inner_hash);
    md5(&outer)
}

/// UTF-16LE encoding (`to_le_bytes`, not `to_ne_bytes`).
#[must_use]
pub fn utf16le(text: &str) -> Vec<u8> {
    text.encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect::<Vec<u8>>()
}

/// Pad a message the MD4/MD5 way: `0x80`, zeros, 64-bit little-endian bit length.
fn padded(input: &[u8]) -> Vec<u8> {
    let bit_length = (input.len() as u64).wrapping_mul(8);
    let mut buffer = Vec::with_capacity(input.len() + 72);
    buffer.extend_from_slice(input);
    buffer.push(0x80);
    while buffer.len() % 64 != 56 {
        buffer.push(0x00);
    }
    buffer.extend_from_slice(&bit_length.to_le_bytes());
    buffer
}

/* ------------------------------- NTLM wire -------------------------------- */

fn build_negotiate(domain: &str, workstation: &str) -> Vec<u8> {
    let domain_bytes = utf16le(&domain.to_uppercase());
    let workstation_bytes = utf16le(&workstation.to_uppercase());
    let head = 32;
    let mut message = vec![0u8; head + domain_bytes.len() + workstation_bytes.len()];
    message[..8].copy_from_slice(&NTLM_SIGNATURE);
    message[8..12].copy_from_slice(&1u32.to_le_bytes());
    message[12..16].copy_from_slice(&NTLM_FLAGS.to_le_bytes());
    write_security_buffer(&mut message, 16, domain_bytes.len(), head);
    write_security_buffer(
        &mut message,
        24,
        workstation_bytes.len(),
        head + domain_bytes.len(),
    );
    message[head..head + domain_bytes.len()].copy_from_slice(&domain_bytes);
    message[head + domain_bytes.len()..].copy_from_slice(&workstation_bytes);
    message
}

fn parse_type2(bytes: &[u8]) -> Result<Type2, MailError> {
    if bytes.len() < 32 {
        return Err(protocol(
            "NTLM 挑战过短，无法识别（服务器可能只支持 NTLMv1）",
        ));
    }
    if bytes[..8] != NTLM_SIGNATURE {
        return Err(protocol("NTLM 挑战签名不正确"));
    }
    if read_u32(bytes, 8) != 2 {
        return Err(protocol("NTLM 挑战类型不是 CHALLENGE(2)"));
    }
    let mut server_challenge = [0u8; 8];
    server_challenge.copy_from_slice(&bytes[24..32]);
    let mut target_info = Vec::new();
    if bytes.len() >= 48 {
        let length = read_u16(bytes, 40) as usize;
        let offset = read_u32(bytes, 44) as usize;
        if length > 0 && offset + length <= bytes.len() {
            target_info.extend_from_slice(&bytes[offset..offset + length]);
        }
    }
    Ok(Type2 {
        server_challenge,
        target_info,
    })
}

fn build_authenticate(
    user: &str,
    password: &str,
    options: &NtlmOptions,
    type2: &Type2,
) -> Result<Vec<u8>, MailError> {
    let client_challenge = options.client_challenge.unwrap_or_else(random_challenge);
    let now_ms = options.now_ms.unwrap_or_else(current_unix_ms);

    let nt_hash = md4(&utf16le(password));
    let mut identity = utf16le(&user.to_uppercase());
    identity.extend_from_slice(&utf16le(&options.domain));
    let ntlm_v2_hash = hmac_md5(&nt_hash, &identity);

    let timestamp = (now_ms.wrapping_mul(10_000)).wrapping_add(NTLM_TIMESTAMP_EPOCH_OFFSET);
    let mut blob = Vec::with_capacity(28 + type2.target_info.len());
    blob.extend_from_slice(&[0x01, 0x01, 0x00, 0x00]);
    blob.extend_from_slice(&[0u8; 4]);
    blob.extend_from_slice(&timestamp.to_le_bytes());
    blob.extend_from_slice(&client_challenge);
    blob.extend_from_slice(&[0u8; 4]);
    if type2.target_info.is_empty() {
        blob.extend_from_slice(&[0u8; 4]);
    } else {
        blob.extend_from_slice(&type2.target_info);
    }

    let mut challenge_blob = Vec::with_capacity(8 + blob.len());
    challenge_blob.extend_from_slice(&type2.server_challenge);
    challenge_blob.extend_from_slice(&blob);
    let proof = hmac_md5(&ntlm_v2_hash, &challenge_blob);

    let mut nt_response = Vec::with_capacity(16 + blob.len());
    nt_response.extend_from_slice(&proof);
    nt_response.extend_from_slice(&blob);

    let mut lm_input = Vec::with_capacity(16);
    lm_input.extend_from_slice(&type2.server_challenge);
    lm_input.extend_from_slice(&client_challenge);
    let mut lm_response = Vec::with_capacity(24);
    lm_response.extend_from_slice(&hmac_md5(&ntlm_v2_hash, &lm_input));
    lm_response.extend_from_slice(&client_challenge);

    let domain_bytes = utf16le(&options.domain);
    let user_bytes = utf16le(user);
    let workstation_bytes = utf16le(&options.workstation);
    let session_key: [u8; 0] = [];

    let payloads: [&[u8]; 6] = [
        &domain_bytes,
        &user_bytes,
        &workstation_bytes,
        &session_key,
        &lm_response,
        &nt_response,
    ];
    let header = 64;
    let mut offsets = [0usize; 6];
    let mut cursor = header;
    for (slot, payload) in offsets.iter_mut().zip(payloads) {
        *slot = cursor;
        cursor += payload.len();
    }

    let mut message = vec![0u8; cursor];
    message[..8].copy_from_slice(&NTLM_SIGNATURE);
    message[8..12].copy_from_slice(&3u32.to_le_bytes());
    write_security_buffer(&mut message, 12, lm_response.len(), offsets[4]);
    write_security_buffer(&mut message, 20, nt_response.len(), offsets[5]);
    write_security_buffer(&mut message, 28, domain_bytes.len(), offsets[0]);
    write_security_buffer(&mut message, 36, user_bytes.len(), offsets[1]);
    write_security_buffer(&mut message, 44, workstation_bytes.len(), offsets[2]);
    write_security_buffer(&mut message, 52, session_key.len(), offsets[3]);
    message[60..64].copy_from_slice(&NTLM_FLAGS.to_le_bytes());
    for (payload, offset) in payloads.iter().zip(offsets) {
        message[offset..offset + payload.len()].copy_from_slice(payload);
    }
    Ok(message)
}

fn write_security_buffer(buffer: &mut [u8], offset: usize, length: usize, payload_offset: usize) {
    let length = u16::try_from(length).unwrap_or(u16::MAX);
    let payload_offset = u32::try_from(payload_offset).unwrap_or(0);
    buffer[offset..offset + 2].copy_from_slice(&length.to_le_bytes());
    buffer[offset + 2..offset + 4].copy_from_slice(&length.to_le_bytes());
    buffer[offset + 4..offset + 8].copy_from_slice(&payload_offset.to_le_bytes());
}

fn read_u16(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([bytes[offset], bytes[offset + 1]])
}

fn read_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

/// A fresh 8-byte client challenge.
///
/// Prefers `/dev/urandom`; falls back to a process-seeded SipHash digest when
/// the platform has no device file (the challenge is a session nonce, not a
/// key, so this stays acceptable).
fn random_challenge() -> [u8; 8] {
    if let Ok(mut file) = std::fs::File::open("/dev/urandom") {
        let mut bytes = [0u8; 8];
        if file.read_exact(&mut bytes).is_ok() {
            return bytes;
        }
    }
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher as _, Hasher as _};
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u128(current_unix_ms() as u128);
    hasher.write_u32(std::process::id());
    hasher.finish().to_le_bytes()
}

fn current_unix_ms() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

fn protocol(message: impl Into<String>) -> MailError {
    MailError::protocol(message)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    #[test]
    fn md4_matches_rfc1320_vectors() {
        let cases = [
            ("", "31d6cfe0d16ae931b73c59d7e0c089c0"),
            ("abc", "a448017aaf21d8525fc10ae87aa6729d"),
            ("message digest", "d9130a8164549fe818874806e1c7014b"),
            (
                "abcdefghijklmnopqrstuvwxyz",
                "d79e1c308aa5bbcdeea8ed63df412da9",
            ),
        ];
        for (input, expected) in cases {
            assert_eq!(hex(&md4(input.as_bytes())), expected, "MD4({input:?})");
        }
    }

    #[test]
    fn md5_matches_rfc1321_vectors() {
        let cases = [
            ("", "d41d8cd98f00b204e9800998ecf8427e"),
            ("abc", "900150983cd24fb0d6963f7d28e17f72"),
            ("message digest", "f96b697d7cb7938d525a2f31aaf161d0"),
            (
                "abcdefghijklmnopqrstuvwxyz",
                "c3fcd3d76192e4007dfb496cca67e13b",
            ),
        ];
        for (input, expected) in cases {
            assert_eq!(hex(&md5(input.as_bytes())), expected, "MD5({input:?})");
        }
    }

    #[test]
    fn hmac_md5_matches_rfc2202_vectors() {
        let key = [0x0bu8; 16];
        assert_eq!(
            hex(&hmac_md5(&key, b"Hi There")),
            "9294727a3638bb1c13f48ef8158bfc9d"
        );
        assert_eq!(
            hex(&hmac_md5(b"Jefe", b"what do ya want for nothing?")),
            "750c783e6ab0b503eaa86e310a5db738"
        );
    }

    #[test]
    fn type1_is_deterministic_and_carries_uppercase_domain() {
        let client = NtlmClient::new(
            "alice@example.com",
            "s3cret",
            NtlmOptions {
                domain: "CORP".to_owned(),
                ..NtlmOptions::default()
            },
        );
        let encoded = client.negotiate();
        // Cross-checked against an independent implementation (Python/OpenSSL).
        assert_eq!(
            encoded,
            "TlRMTVNTUAABAAAAB4KIAAgACAAgAAAAAAAAACgAAABDAE8AUgBQAA=="
        );
        let bytes = BASE64.decode(&encoded).expect("base64");
        assert_eq!(&bytes[..8], &NTLM_SIGNATURE);
        assert_eq!(read_u32(&bytes, 8), 1);
        assert_eq!(read_u16(&bytes, 16) as usize, utf16le("CORP").len());
    }

    #[test]
    fn type3_matches_the_cross_implementation_fixture() {
        let (challenge_base64, client, expected) = fixture();
        let type3 = client
            .authenticate(&challenge_base64)
            .expect("authenticates");
        assert_eq!(type3, expected);
    }

    #[test]
    fn type3_carries_a_16_byte_nt_proof_str() {
        let (challenge_base64, client, _) = fixture();
        let bytes = BASE64
            .decode(
                client
                    .authenticate(&challenge_base64)
                    .expect("authenticates"),
            )
            .expect("base64");
        assert_eq!(&bytes[..8], &NTLM_SIGNATURE);
        assert_eq!(read_u32(&bytes, 8), 3);
        let nt_length = read_u16(&bytes, 20) as usize;
        assert!(nt_length > 16, "NT response must be proof (16) + blob");
        let nt_offset = read_u32(&bytes, 24) as usize;
        let proof = &bytes[nt_offset..nt_offset + 16];
        assert_eq!(
            hex(proof),
            "dfee144eac343ed3b6263e3b91a8a5d3",
            "cross-checked against an independent implementation"
        );
    }

    #[test]
    fn parse_challenge_reads_bare_and_token_forms() {
        assert_eq!(
            parse_challenge(None),
            NtlmChallenge {
                offered: false,
                token: None
            }
        );
        assert_eq!(
            parse_challenge(Some("Basic realm=\"ews\"")),
            NtlmChallenge {
                offered: false,
                token: None
            }
        );
        assert_eq!(
            parse_challenge(Some("NTLM")),
            NtlmChallenge {
                offered: true,
                token: None
            }
        );
        let token = "TlRMTVNTUAACAAAA";
        assert_eq!(
            parse_challenge(Some(&format!("NTLM {token}"))),
            NtlmChallenge {
                offered: true,
                token: Some(token.to_owned())
            }
        );
        // A token before the NTLM marker belongs to another scheme.
        assert_eq!(
            parse_challenge(Some(&format!("Negotiate abc, NTLM {token}"))),
            NtlmChallenge {
                offered: true,
                token: Some(token.to_owned())
            }
        );
    }

    #[test]
    fn parse_type2_rejects_malformed_challenges() {
        let short = NtlmClient::new("u", "p", NtlmOptions::default());
        assert!(short.authenticate(&BASE64.encode([0u8; 16])).is_err());

        let mut wrong_signature = vec![0u8; 48];
        wrong_signature[8..12].copy_from_slice(&2u32.to_le_bytes());
        assert!(
            short
                .authenticate(&BASE64.encode(&wrong_signature))
                .is_err()
        );

        let mut wrong_type = vec![0u8; 48];
        wrong_type[..8].copy_from_slice(&NTLM_SIGNATURE);
        wrong_type[8..12].copy_from_slice(&1u32.to_le_bytes());
        assert!(short.authenticate(&BASE64.encode(&wrong_type)).is_err());

        assert!(short.authenticate("!!!not-base64!!!").is_err());
    }

    #[test]
    fn the_password_never_appears_in_a_debug_rendering() {
        let client = NtlmClient::new("user", "hunter2", NtlmOptions::default());
        let rendered = format!("{client:?}");
        assert!(!rendered.contains("hunter2"), "{rendered}");
    }

    /// The fixed vector used by the cross-implementation fixtures: an
    /// independent Python/OpenSSL implementation produced the expected base64.
    fn fixture() -> (String, NtlmClient, String) {
        let mut target_info = vec![0x02, 0x00, 0x0c, 0x00];
        target_info.extend_from_slice(&utf16le("CORP"));
        target_info.extend_from_slice(&[0x00, 0x00, 0x00, 0x00]);

        let mut challenge = vec![0u8; 48 + target_info.len()];
        challenge[..8].copy_from_slice(&NTLM_SIGNATURE);
        challenge[8..12].copy_from_slice(&2u32.to_le_bytes());
        challenge[12..16].copy_from_slice(&[0u8; 4]); // empty target name
        challenge[16..20].copy_from_slice(&[0u8; 4]);
        challenge[20..24].copy_from_slice(&NTLM_FLAGS.to_le_bytes());
        challenge[24..32].copy_from_slice(&[0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef]);
        write_security_buffer(&mut challenge, 40, target_info.len(), 48);
        challenge[48..].copy_from_slice(&target_info);

        let client = NtlmClient::new(
            "alice@example.com",
            "s3cret",
            NtlmOptions {
                domain: "CORP".to_owned(),
                workstation: String::new(),
                now_ms: Some(1_762_304_400_000),
                client_challenge: Some([0xaa; 8]),
            },
        );
        let expected = "TlRMTVNTUAADAAAAGAAYAGoAAAA8ADwAggAAAAgACABAAAAAIgAiAEgAAAAAAAAAagAAAAAAAABqAAAAB4KIAEMATwBSAFAAYQBsAGkAYwBlAEAAZQB4AGEAbQBwAGwAZQAuAGMAbwBtAPN1yDzJYQypGP0TZ1cliWSqqqqqqqqqqt/uFE6sND7TtiY+O5GopdMBAQAAAAAAAACouYLvTdwBqqqqqqqqqqoAAAAAAgAMAEMATwBSAFAAAAAAAA==";
        (BASE64.encode(&challenge), client, expected.to_owned())
    }
}
