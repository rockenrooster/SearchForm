//! Update trust primitives: SHA-256 and RSA PKCS#1 v1.5 signature verification through the
//! operating system's cryptography (CNG), so no cryptographic code ships in the app. The
//! only parsing done here is the public key's container (PEM and its DER structure), in
//! bounds-checked safe code. (WaveForm's `ui\src\update\crypto.rs`, unchanged.)

use std::ffi::c_void;
use std::io::Read;
use std::path::Path;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Security::Cryptography::{
    BCRYPT_PAD_PKCS1, BCRYPT_PKCS1_PADDING_INFO, BCRYPT_RSA_ALGORITHM, BCRYPT_RSAPUBLIC_BLOB, BCRYPT_RSAPUBLIC_MAGIC, BCRYPT_SHA256_ALGORITHM,
    BCryptCloseAlgorithmProvider, BCryptCreateHash, BCryptDestroyHash, BCryptDestroyKey, BCryptExportKey, BCryptFinalizeKeyPair, BCryptFinishHash,
    BCryptGenerateKeyPair, BCryptHashData, BCryptImportKeyPair, BCryptOpenAlgorithmProvider, BCryptSignHash, BCryptVerifySignature,
};

const RSA_ENCRYPTION_OID: [u8; 9] = [0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x01, 0x01];

struct Algorithm(*mut c_void);

impl Algorithm {
    fn open(id: *const u16) -> Option<Self> {
        let mut handle = null_mut();
        (unsafe { BCryptOpenAlgorithmProvider(&mut handle, id, null(), 0) } >= 0 && !handle.is_null()).then_some(Self(handle))
    }
}

impl Drop for Algorithm {
    fn drop(&mut self) {
        unsafe { BCryptCloseAlgorithmProvider(self.0, 0) };
    }
}

struct Key(*mut c_void);

impl Drop for Key {
    fn drop(&mut self) {
        unsafe { BCryptDestroyKey(self.0) };
    }
}

/// An incremental SHA-256, for hashing a download as it streams to disk.
pub struct Sha256 {
    _algorithm: Algorithm,
    hash: *mut c_void,
}

impl Sha256 {
    pub fn new() -> Option<Self> {
        let algorithm = Algorithm::open(BCRYPT_SHA256_ALGORITHM)?;
        let mut hash = null_mut();
        (unsafe { BCryptCreateHash(algorithm.0, &mut hash, null_mut(), 0, null(), 0, 0) } >= 0 && !hash.is_null())
            .then_some(Self { _algorithm: algorithm, hash })
    }

    pub fn update(&mut self, data: &[u8]) {
        for chunk in data.chunks(u32::MAX as usize) {
            unsafe { BCryptHashData(self.hash, chunk.as_ptr(), chunk.len() as u32, 0) };
        }
    }

    pub fn finish(self) -> Option<[u8; 32]> {
        let mut digest = [0u8; 32];
        (unsafe { BCryptFinishHash(self.hash, digest.as_mut_ptr(), digest.len() as u32, 0) } >= 0).then_some(digest)
    }
}

impl Drop for Sha256 {
    fn drop(&mut self) {
        unsafe { BCryptDestroyHash(self.hash) };
    }
}

pub fn sha256(data: &[u8]) -> Option<[u8; 32]> {
    let mut hasher = Sha256::new()?;
    hasher.update(data);
    hasher.finish()
}

pub fn sha256_file(path: &Path) -> std::io::Result<[u8; 32]> {
    let unavailable = || std::io::Error::other("SHA-256 is unavailable");
    let mut hasher = Sha256::new().ok_or_else(unavailable)?;
    let mut file = std::fs::File::open(path)?;
    let mut buffer = vec![0u8; 128 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    hasher.finish().ok_or_else(unavailable)
}

pub fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        text.push(DIGITS[(byte >> 4) as usize] as char);
        text.push(DIGITS[(byte & 0xF) as usize] as char);
    }
    text
}

/// Standard base64 with padding; whitespace is ignored. `None` on any other character.
pub fn base64_decode(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    let mut buffer = 0u32;
    let mut bits = 0u32;
    let mut padding = 0;
    for byte in text.bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => {
                padding += 1;
                continue;
            }
            b' ' | b'\r' | b'\n' | b'\t' => continue,
            _ => return None,
        };
        if padding > 0 {
            return None; // data after padding
        }
        buffer = (buffer << 6) | value as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
        }
    }
    (padding <= 2).then_some(out)
}

/// The DER bytes inside a PEM block.
pub fn pem_to_der(pem: &str) -> Option<Vec<u8>> {
    let body: String = pem.lines().map(str::trim).filter(|line| !line.is_empty() && !line.starts_with("-----")).collect();
    base64_decode(&body).filter(|der| !der.is_empty())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RsaPublicKey {
    /// Big-endian, without leading zero bytes.
    pub modulus: Vec<u8>,
    pub exponent: Vec<u8>,
}

/// Reads one DER element: (tag, content, rest).
fn der_element(data: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let (&tag, rest) = data.split_first()?;
    let (&first, rest) = rest.split_first()?;
    let (length, rest) = if first & 0x80 == 0 {
        (first as usize, rest)
    } else {
        let count = (first & 0x7F) as usize;
        if count == 0 || count > 4 || rest.len() < count {
            return None;
        }
        let length = rest[..count].iter().fold(0usize, |length, byte| (length << 8) | *byte as usize);
        (length, &rest[count..])
    };
    (rest.len() >= length).then(|| (tag, &rest[..length], &rest[length..]))
}

fn der_integer(data: &[u8]) -> Option<(Vec<u8>, &[u8])> {
    let (tag, content, rest) = der_element(data)?;
    if tag != 0x02 || content.is_empty() {
        return None;
    }
    let first_significant = content.iter().position(|byte| *byte != 0).unwrap_or(content.len() - 1);
    Some((content[first_significant..].to_vec(), rest))
}

/// Parses an X.509 SubjectPublicKeyInfo holding an RSA key:
/// `SEQUENCE { SEQUENCE { rsaEncryption, NULL }, BIT STRING { SEQUENCE { n, e } } }`.
pub fn parse_public_key_der(der: &[u8]) -> Option<RsaPublicKey> {
    let (tag, info, _) = der_element(der)?;
    if tag != 0x30 {
        return None;
    }
    let (tag, algorithm, rest) = der_element(info)?;
    if tag != 0x30 {
        return None;
    }
    let (tag, oid, _) = der_element(algorithm)?;
    if tag != 0x06 || oid != RSA_ENCRYPTION_OID {
        return None;
    }

    let (tag, bits, _) = der_element(rest)?;
    // A BIT STRING starts with its count of unused bits, which must be zero here.
    if tag != 0x03 || bits.first() != Some(&0) {
        return None;
    }
    let (tag, key, _) = der_element(&bits[1..])?;
    if tag != 0x30 {
        return None;
    }
    let (modulus, rest) = der_integer(key)?;
    let (exponent, _) = der_integer(rest)?;
    (modulus.len() >= 256 && !exponent.is_empty() && exponent.len() <= 8).then_some(RsaPublicKey { modulus, exponent })
}

fn import_public_key(algorithm: &Algorithm, key: &RsaPublicKey) -> Option<Key> {
    // BCRYPT_RSAKEY_BLOB header, then the exponent and the modulus, both big-endian.
    let mut blob = Vec::with_capacity(24 + key.exponent.len() + key.modulus.len());
    for field in [BCRYPT_RSAPUBLIC_MAGIC, (key.modulus.len() * 8) as u32, key.exponent.len() as u32, key.modulus.len() as u32, 0, 0] {
        blob.extend_from_slice(&field.to_le_bytes());
    }
    blob.extend_from_slice(&key.exponent);
    blob.extend_from_slice(&key.modulus);

    let mut handle = null_mut();
    (unsafe { BCryptImportKeyPair(algorithm.0, null_mut(), BCRYPT_RSAPUBLIC_BLOB, &mut handle, blob.as_ptr(), blob.len() as u32, 0) } >= 0 && !handle.is_null())
        .then_some(Key(handle))
}

/// Verifies an RSA PKCS#1 v1.5 signature over the SHA-256 of `message`.
pub fn verify_rsa_sha256(key: &RsaPublicKey, message: &[u8], signature: &[u8]) -> bool {
    let Some(digest) = sha256(message) else {
        return false;
    };
    let Some(algorithm) = Algorithm::open(BCRYPT_RSA_ALGORITHM) else {
        return false;
    };
    let Some(handle) = import_public_key(&algorithm, key) else {
        return false;
    };

    let padding = BCRYPT_PKCS1_PADDING_INFO { pszAlgId: BCRYPT_SHA256_ALGORITHM };
    let status = unsafe {
        BCryptVerifySignature(
            handle.0,
            (&padding as *const BCRYPT_PKCS1_PADDING_INFO).cast(),
            digest.as_ptr(),
            digest.len() as u32,
            signature.as_ptr(),
            signature.len() as u32,
            BCRYPT_PAD_PKCS1,
        )
    };
    status == 0
}

/// True when `signature` is a valid signature of the exact manifest bytes by the key in
/// `public_key_pem`. Fails closed: any malformed input is simply "not valid".
pub fn verify_manifest_signature(manifest: &[u8], signature: &[u8], public_key_pem: &str) -> bool {
    pem_to_der(public_key_pem).and_then(|der| parse_public_key_der(&der)).is_some_and(|key| verify_rsa_sha256(&key, manifest, signature))
}

/// A throwaway key pair, for the self-check and tests: the public half and a signer.
pub struct TestKey {
    _algorithm: Algorithm,
    key: Key,
}

impl TestKey {
    pub fn generate(bits: u32) -> Option<Self> {
        let algorithm = Algorithm::open(BCRYPT_RSA_ALGORITHM)?;
        let mut handle = null_mut();
        if unsafe { BCryptGenerateKeyPair(algorithm.0, &mut handle, bits, 0) } < 0 || handle.is_null() {
            return None;
        }
        let key = Key(handle);
        (unsafe { BCryptFinalizeKeyPair(key.0, 0) } >= 0).then_some(Self { _algorithm: algorithm, key })
    }

    pub fn public_key(&self) -> Option<RsaPublicKey> {
        let mut size = 0u32;
        unsafe { BCryptExportKey(self.key.0, null_mut(), BCRYPT_RSAPUBLIC_BLOB, null_mut(), 0, &mut size, 0) };
        let mut blob = vec![0u8; size as usize];
        if unsafe { BCryptExportKey(self.key.0, null_mut(), BCRYPT_RSAPUBLIC_BLOB, blob.as_mut_ptr(), size, &mut size, 0) } < 0 {
            return None;
        }

        let field = |index: usize| blob.get(index * 4..index * 4 + 4).map(|bytes| u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize);
        let (exponent_length, modulus_length) = (field(2)?, field(3)?);
        let exponent = blob.get(24..24 + exponent_length)?.to_vec();
        let modulus = blob.get(24 + exponent_length..24 + exponent_length + modulus_length)?.to_vec();
        Some(RsaPublicKey { modulus, exponent })
    }

    pub fn sign(&self, message: &[u8]) -> Option<Vec<u8>> {
        let digest = sha256(message)?;
        let padding = BCRYPT_PKCS1_PADDING_INFO { pszAlgId: BCRYPT_SHA256_ALGORITHM };
        let padding_ptr = (&padding as *const BCRYPT_PKCS1_PADDING_INFO).cast::<c_void>();
        let mut size = 0u32;
        unsafe { BCryptSignHash(self.key.0, padding_ptr, digest.as_ptr(), 32, null_mut(), 0, &mut size, BCRYPT_PAD_PKCS1) };
        let mut signature = vec![0u8; size as usize];
        (unsafe { BCryptSignHash(self.key.0, padding_ptr, digest.as_ptr(), 32, signature.as_mut_ptr(), size, &mut size, BCRYPT_PAD_PKCS1) } >= 0).then(|| {
            signature.truncate(size as usize);
            signature
        })
    }
}

/// DER-encodes a public key as SubjectPublicKeyInfo and wraps it in PEM (tests and self-check).
pub fn encode_public_key_pem(key: &RsaPublicKey) -> String {
    fn element(tag: u8, content: &[u8]) -> Vec<u8> {
        let mut out = vec![tag];
        match content.len() {
            length @ 0..=0x7F => out.push(length as u8),
            length @ 0x80..=0xFF => out.extend_from_slice(&[0x81, length as u8]),
            length => out.extend_from_slice(&[0x82, (length >> 8) as u8, length as u8]),
        }
        out.extend_from_slice(content);
        out
    }
    fn integer(value: &[u8]) -> Vec<u8> {
        // A leading zero keeps the value positive when its top bit is set.
        let mut content = Vec::with_capacity(value.len() + 1);
        if value.first().is_some_and(|byte| byte & 0x80 != 0) {
            content.push(0);
        }
        content.extend_from_slice(value);
        element(0x02, &content)
    }

    let rsa_key = element(0x30, &[integer(&key.modulus), integer(&key.exponent)].concat());
    let algorithm = element(0x30, &[element(0x06, &RSA_ENCRYPTION_OID), element(0x05, &[])].concat());
    let bit_string = element(0x03, &[vec![0u8], rsa_key].concat());
    let der = element(0x30, &[algorithm, bit_string].concat());

    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut body = String::new();
    for chunk in der.chunks(3) {
        let bytes = [chunk[0], chunk.get(1).copied().unwrap_or(0), chunk.get(2).copied().unwrap_or(0)];
        let combined = (bytes[0] as u32) << 16 | (bytes[1] as u32) << 8 | bytes[2] as u32;
        body.push(ALPHABET[(combined >> 18) as usize & 63] as char);
        body.push(ALPHABET[(combined >> 12) as usize & 63] as char);
        body.push(if chunk.len() > 1 { ALPHABET[(combined >> 6) as usize & 63] as char } else { '=' });
        body.push(if chunk.len() > 2 { ALPHABET[combined as usize & 63] as char } else { '=' });
    }

    let mut pem = String::from("-----BEGIN PUBLIC KEY-----\n");
    for line in body.as_bytes().chunks(64) {
        pem.push_str(&String::from_utf8_lossy(line));
        pem.push('\n');
    }
    pem.push_str("-----END PUBLIC KEY-----\n");
    pem
}

/// Signs with a fresh key and checks that the signature verifies and a tampered message
/// does not. Run by `--self-check`.
pub fn self_test() -> bool {
    let manifest = br#"{"schemaVersion":1,"version":"1.2.3.4"}"#;
    let tampered = br#"{"schemaVersion":1,"version":"1.2.3.5"}"#;
    let Some(key) = TestKey::generate(2048) else {
        return false;
    };
    let (Some(public_key), Some(signature)) = (key.public_key(), key.sign(manifest)) else {
        return false;
    };
    let pem = encode_public_key_pem(&public_key);
    verify_manifest_signature(manifest, &signature, &pem) && !verify_manifest_signature(tampered, &signature, &pem)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_matches_known_vectors() {
        assert_eq!(hex(&sha256(b"").expect("hash")), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
        assert_eq!(hex(&sha256(b"abc").expect("hash")), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        let mut incremental = Sha256::new().expect("hasher");
        incremental.update(b"a");
        incremental.update(b"bc");
        assert_eq!(incremental.finish(), sha256(b"abc"));
    }

    #[test]
    fn base64_decodes_and_rejects_garbage() {
        assert_eq!(base64_decode("").as_deref(), Some(&[][..]));
        assert_eq!(base64_decode("TQ==").as_deref(), Some(&b"M"[..]));
        assert_eq!(base64_decode("TWE=").as_deref(), Some(&b"Ma"[..]));
        assert_eq!(base64_decode("TW Fu\r\n").as_deref(), Some(&b"Man"[..]));
        assert_eq!(base64_decode("TWFu*"), None);
        assert_eq!(base64_decode("TQ==TQ=="), None);
    }

    #[test]
    fn signatures_verify_and_tampering_is_detected() {
        assert!(self_test());

        let key = TestKey::generate(2048).expect("key");
        let public_key = key.public_key().expect("public key");
        let signature = key.sign(b"payload").expect("signature");
        assert!(verify_rsa_sha256(&public_key, b"payload", &signature));
        assert!(!verify_rsa_sha256(&public_key, b"payloae", &signature));
        let mut bent = signature.clone();
        bent[10] ^= 1;
        assert!(!verify_rsa_sha256(&public_key, b"payload", &bent));
        assert!(!verify_rsa_sha256(&public_key, b"payload", &[]));

        // A different key does not verify it either.
        let other = TestKey::generate(2048).expect("key").public_key().expect("public key");
        assert!(!verify_rsa_sha256(&other, b"payload", &signature));
    }

    #[test]
    fn public_keys_round_trip_through_pem() {
        let public_key = TestKey::generate(2048).expect("key").public_key().expect("public key");
        let pem = encode_public_key_pem(&public_key);
        let parsed = parse_public_key_der(&pem_to_der(&pem).expect("der")).expect("parsed");
        assert_eq!(parsed, public_key);
    }

    #[test]
    fn malformed_keys_and_pem_fail_closed() {
        assert!(!verify_manifest_signature(b"x", &[0; 256], "not a pem"));
        assert!(!verify_manifest_signature(b"x", &[0; 256], "-----BEGIN PUBLIC KEY-----\nAAAA\n-----END PUBLIC KEY-----"));
        assert_eq!(parse_public_key_der(&[]), None);
        assert_eq!(parse_public_key_der(&[0x30, 0x82, 0xFF, 0xFF, 0x00]), None);
        let der = pem_to_der(&encode_public_key_pem(&TestKey::generate(2048).expect("key").public_key().expect("public"))).expect("der");
        for end in 0..der.len() {
            assert_eq!(parse_public_key_der(&der[..end]), None);
        }
    }
}
