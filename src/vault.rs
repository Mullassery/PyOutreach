//! Keeps a secret in the database that did not come from the environment: the
//! token Meta hands out when a business connects its number on a page. It is
//! encrypted with a key that is only in the environment, and bound to what it
//! is for, so a copied row is of no use elsewhere.

use aes_gcm::aead::{Aead, AeadCore, KeyInit, OsRng, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use base64::Engine;
use hkdf::Hkdf;
use sha2::Sha256;

/// One or more keys of at least 32 characters, with commas between. The first
/// one encrypts; the others only read what an earlier one wrote.
pub const KEYS: &str = "PYOUTREACH_VAULT_KEY";

fn ciphers() -> Result<Vec<Aes256Gcm>, String> {
    let raw = std::env::var(KEYS).unwrap_or_default();
    let keys: Vec<&str> = raw.split(',').map(str::trim).filter(|k| !k.is_empty()).collect();
    if keys.is_empty() {
        return Err(format!("{KEYS} is not set on the server"));
    }
    if keys.iter().any(|k| k.len() < 32) {
        return Err(format!("{KEYS} must be at least 32 characters"));
    }
    Ok(keys
        .iter()
        .map(|k| {
            let mut key = [0u8; 32];
            Hkdf::<Sha256>::new(None, k.as_bytes())
                .expand(b"pyoutreach vault 1", &mut key)
                .expect("32 bytes is a valid length");
            Aes256Gcm::new(&key.into())
        })
        .collect())
}

pub fn check() -> Result<(), String> {
    ciphers().map(|_| ())
}

pub fn seal(purpose: &str, secret: &str) -> Result<String, String> {
    let cipher = ciphers()?.remove(0);
    let nonce = Aes256Gcm::generate_nonce(&mut OsRng);
    let payload = Payload {
        msg: secret.as_bytes(),
        aad: purpose.as_bytes(),
    };
    let sealed = cipher.encrypt(&nonce, payload).map_err(|_| "could not encrypt")?;
    Ok(format!("1.{}.{}", B64.encode(nonce), B64.encode(sealed)))
}

pub fn open(purpose: &str, sealed: &str) -> Result<String, String> {
    let bad = || "a stored secret cannot be read: the key it was encrypted with is missing".to_string();
    let mut parts = sealed.split('.');
    let (Some("1"), Some(nonce), Some(text), None) = (parts.next(), parts.next(), parts.next(), parts.next()) else {
        return Err(bad());
    };
    let nonce = B64.decode(nonce).ok().filter(|n| n.len() == 12).ok_or_else(bad)?;
    let text = B64.decode(text).map_err(|_| bad())?;
    ciphers()?
        .iter()
        .find_map(|c| {
            let payload = Payload {
                msg: &text,
                aad: purpose.as_bytes(),
            };
            c.decrypt(Nonce::from_slice(&nonce), payload).ok()
        })
        .and_then(|b| String::from_utf8(b).ok())
        .ok_or_else(bad)
}

/// 32 random bytes, for an address nobody can guess.
pub fn random() -> String {
    use aes_gcm::aead::rand_core::RngCore;
    let mut b = [0u8; 32];
    OsRng.fill_bytes(&mut b);
    B64.encode(b)
}

/// Six digits.
pub fn pin() -> String {
    use aes_gcm::aead::rand_core::RngCore;
    format!("{:06}", OsRng.next_u64() % 1_000_000)
}

#[cfg(test)]
mod tests {
    use super::*;

    // One test, since the environment is shared by all.
    #[test]
    fn what_is_sealed_opens_only_for_its_purpose() {
        std::env::set_var(KEYS, "first-key-of-at-least-32-characters");
        let sealed = seal("a", "secret").unwrap();
        assert!(!sealed.contains("secret") && sealed != seal("a", "secret").unwrap());
        assert_eq!(open("a", &sealed).as_deref(), Ok("secret"));
        assert!(open("b", &sealed).is_err() && open("a", "1.x.y").is_err());
        // A new key goes first, and the old one still reads.
        std::env::set_var(
            KEYS,
            "second-key-of-at-least-32-characters, first-key-of-at-least-32-characters",
        );
        assert_eq!(open("a", &sealed).as_deref(), Ok("secret"));
        std::env::set_var(KEYS, "second-key-of-at-least-32-characters");
        assert!(open("a", &sealed).is_err());
        std::env::set_var(KEYS, "short");
        assert!(check().is_err());
        std::env::remove_var(KEYS);
        assert!(check().is_err());
    }
}
