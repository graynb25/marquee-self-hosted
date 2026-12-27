// Extension storage at rest, headless edition. Values are protected with an
// authenticated cipher keyed by APP_SECRET_KEY from deployment configuration
// before they reach SQLite and stored as `appsec:v1:<base64>`. The payload is
// nonce || ciphertext || tag, with a fresh random nonce per value. The key
// stream and the tag are HMAC-SHA256 constructions over domain separated
// inputs, so a tampered nonce, ciphertext or tag fails closed on decrypt.
//
// A value that starts with `appsec:` or the old desktop family prefix but does
// not parse as v1 is unreadable, never legacy plaintext, so a corrupt row
// cannot be silently returned as ciphertext. Desktop values protected by the
// old operating system mechanism are not readable here by design.

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};

type HmacSha256 = Hmac<Sha256>;

pub const PREFIX: &str = "appsec:v1:";
const LEGACY_FAMILY_PREFIX: &str = "dpapi:";
const NONCE_BYTES: usize = 16;
const TAG_BYTES: usize = 32;
const STREAM_DOMAIN: &[u8] = b"marquee-self-hosted-stream-v1";
const MAC_DOMAIN: &[u8] = b"marquee-self-hosted-mac-v1";
pub const APP_SECRET_KEY_ENV: &str = "APP_SECRET_KEY";

pub fn is_encrypted(value: &str) -> bool {
    value.starts_with(PREFIX)
        || value.starts_with("appsec:")
        || value.starts_with(LEGACY_FAMILY_PREFIX)
}

pub fn encrypt(value: &str) -> Result<String, String> {
    let key = app_key()?;
    encrypt_with_key(&key, value)
}

pub fn decrypt(stored: &str) -> Result<String, String> {
    let key = app_key()?;
    decrypt_with_key(&key, stored)
}

/// A stable identifier for `parts`, unique to this install. It is one-way, so
/// it can be sent to another service without revealing the key or the parts.
pub fn derive_identifier(domain: &str, parts: &[&str]) -> Result<String, String> {
    let key = app_key()?;
    let mut mac = HmacSha256::new_from_slice(&key).expect("hmac accepts any key length");
    for part in std::iter::once(&domain).chain(parts) {
        mac.update(&(part.len() as u64).to_be_bytes());
        mac.update(part.as_bytes());
    }
    let digest = mac.finalize().into_bytes();
    Ok(digest[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

fn derive_app_key(secret: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(b"marquee-self-hosted-app-key-v1");
    hasher.update(secret.as_bytes());
    let digest = hasher.finalize();
    let mut key = [0u8; 32];
    key.copy_from_slice(&digest);
    key
}

fn app_key() -> Result<[u8; 32], String> {
    match std::env::var(APP_SECRET_KEY_ENV) {
        Ok(secret) if !secret.trim().is_empty() => Ok(derive_app_key(&secret)),
        _ => {
            // Test builds only: copied core tests encrypt extension storage
            // without deployment configuration. Production (non-test) builds
            // fail closed here and never reach this fallback, because cfg(test)
            // code is not compiled into the server binary.
            #[cfg(test)]
            {
                let mut key = [0u8; 32];
                for (index, byte) in key.iter_mut().enumerate() {
                    *byte = (index as u8).wrapping_mul(11).wrapping_add(5);
                }
                Ok(key)
            }
            #[cfg(not(test))]
            {
                Err("APP_SECRET_KEY is not set".to_string())
            }
        }
    }
}

fn encrypt_with_key(key: &[u8; 32], value: &str) -> Result<String, String> {
    if value.is_empty() {
        // An empty payload after the version prefix is the canonical empty
        // value and never plaintext.
        return Ok(PREFIX.to_string());
    }
    let mut nonce = [0u8; NONCE_BYTES];
    getrandom::getrandom(&mut nonce).map_err(|_| "nonce generation failed".to_string())?;
    let ciphertext = apply_key_stream(key, &nonce, value.as_bytes());
    let tag = compute_tag(key, &nonce, &ciphertext);
    let mut payload = Vec::with_capacity(NONCE_BYTES + ciphertext.len() + TAG_BYTES);
    payload.extend_from_slice(&nonce);
    payload.extend_from_slice(&ciphertext);
    payload.extend_from_slice(&tag);
    Ok(format!("{PREFIX}{}", BASE64.encode(payload)))
}

fn decrypt_with_key(key: &[u8; 32], stored: &str) -> Result<String, String> {
    let encoded = stored.strip_prefix(PREFIX).ok_or_else(|| {
        if is_encrypted(stored) {
            "unsupported storage encryption version".to_string()
        } else {
            "storage value is not encrypted".to_string()
        }
    })?;
    if encoded.is_empty() {
        return Ok(String::new());
    }
    let payload = BASE64
        .decode(encoded)
        .map_err(|_| "storage ciphertext is not valid base64".to_string())?;
    if payload.len() <= NONCE_BYTES + TAG_BYTES {
        return Err("storage ciphertext is empty".to_string());
    }
    let (nonce, rest) = payload.split_at(NONCE_BYTES);
    let (ciphertext, tag) = rest.split_at(rest.len() - TAG_BYTES);
    let expected = compute_tag(key, nonce, ciphertext);
    if !tags_match(&expected, tag) {
        return Err("storage ciphertext could not be authenticated".to_string());
    }
    let plain = apply_key_stream(key, nonce, ciphertext);
    String::from_utf8(plain).map_err(|_| "storage plaintext is not valid UTF-8".to_string())
}

fn apply_key_stream(key: &[u8; 32], nonce: &[u8], input: &[u8]) -> Vec<u8> {
    let mut output = Vec::with_capacity(input.len());
    let mut counter: u64 = 0;
    while output.len() < input.len() {
        let mut mac = HmacSha256::new_from_slice(key).expect("hmac accepts any key length");
        mac.update(STREAM_DOMAIN);
        mac.update(nonce);
        mac.update(&counter.to_be_bytes());
        let block = mac.finalize().into_bytes();
        let offset = output.len();
        let remaining = input.len() - offset;
        let take = remaining.min(block.len());
        for index in 0..take {
            output.push(input[offset + index] ^ block[index]);
        }
        counter += 1;
    }
    output
}

fn compute_tag(key: &[u8; 32], nonce: &[u8], ciphertext: &[u8]) -> [u8; TAG_BYTES] {
    let mut mac = HmacSha256::new_from_slice(key).expect("hmac accepts any key length");
    mac.update(MAC_DOMAIN);
    mac.update(nonce);
    mac.update(ciphertext);
    let digest = mac.finalize().into_bytes();
    let mut tag = [0u8; TAG_BYTES];
    tag.copy_from_slice(&digest);
    tag
}

fn tags_match(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff: u8 = 0;
    for index in 0..left.len() {
        diff |= left[index] ^ right[index];
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    fn test_key() -> [u8; 32] {
        let mut key = [0u8; 32];
        for (index, byte) in key.iter_mut().enumerate() {
            *byte = (index as u8).wrapping_mul(7).wrapping_add(3);
        }
        key
    }

    fn encrypt_test(value: &str) -> String {
        encrypt_with_key(&test_key(), value).expect("encrypts")
    }

    fn decrypt_test(stored: &str) -> Result<String, String> {
        decrypt_with_key(&test_key(), stored)
    }

    #[test]
    fn round_trips_plaintext_and_unicode() {
        for value in [
            "token-123",
            "Japanese text sample",
            "line\nwith\ttabs and nul\0",
        ] {
            let encrypted = encrypt_test(value);
            assert!(encrypted.starts_with(PREFIX));
            assert!(!encrypted.contains(value));
            assert_eq!(decrypt_test(&encrypted).expect("decrypts"), value);
        }
    }

    #[test]
    fn empty_values_round_trip_without_plaintext() {
        let encrypted = encrypt_test("");
        assert_eq!(encrypted, PREFIX);
        assert_eq!(decrypt_test(&encrypted).expect("decrypts"), "");
    }

    #[test]
    fn malformed_ciphertext_returns_an_error() {
        for stored in [
            "appsec:v1:not base64",
            "appsec:v1:AAAA",
            "appsec:v2:AAAA",
            "appsec:",
            "dpapi:v1:AAAA",
        ] {
            assert!(decrypt_test(stored).is_err(), "{stored} should not decrypt");
        }
    }

    #[test]
    fn plaintext_is_not_encrypted_material() {
        assert!(!is_encrypted("plain token"));
        assert!(decrypt_test("plain token").is_err());
        assert!(is_encrypted(&encrypt_test("plain token")));
    }

    #[test]
    fn each_value_uses_a_fresh_nonce() {
        let first = encrypt_test("same value");
        let second = encrypt_test("same value");
        assert_ne!(first, second);
        assert_eq!(decrypt_test(&first).expect("first decrypts"), "same value");
        assert_eq!(
            decrypt_test(&second).expect("second decrypts"),
            "same value"
        );
    }

    #[test]
    fn tampered_ciphertext_fails_authentication() {
        let encrypted = encrypt_test("protected value");
        let mut payload = BASE64
            .decode(encrypted.strip_prefix(PREFIX).expect("prefix"))
            .expect("base64");
        let flip_at = NONCE_BYTES + 2;
        payload[flip_at] ^= 0x01;
        let tampered = format!("{PREFIX}{}", BASE64.encode(payload));
        assert!(decrypt_test(&tampered).is_err());
    }

    #[test]
    fn wrong_key_fails_authentication() {
        let encrypted = encrypt_test("protected value");
        let mut other = [0u8; 32];
        other.fill(0xAB);
        assert!(decrypt_with_key(&other, &encrypted).is_err());
    }

    #[test]
    fn derived_environment_key_round_trips() {
        // The deployment value is built at runtime in this test only. The
        // production path reads APP_SECRET_KEY and derives the same way via
        // derive_app_key, without this test mutating process environment
        // state that parallel copied-core tests rely on.
        let generated: String = (0u8..48)
            .map(|value| char::from(b'a' + (value % 26)))
            .collect();
        let key = derive_app_key(&generated);
        let encrypted = encrypt_with_key(&key, "environment value").expect("encrypts");
        assert!(encrypted.starts_with(PREFIX));
        assert_eq!(
            decrypt_with_key(&key, &encrypted).expect("decrypts"),
            "environment value"
        );
    }
}
