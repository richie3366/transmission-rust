//! Salted passwords for the RPC server, as stored in `settings.json`.
//!
//! The format is `{`, then the hexadecimal SHA-1 of the password and salt, then the salt.

use crate::encoding::to_hex;
use crate::hash::sha1;
use crate::random;

const PREFIX: &str = "{";
const DIGEST_LEN: usize = 40;

fn with_salt(password: &str, salt: &str) -> String {
    let digest = sha1(&[password.as_bytes(), salt.as_bytes()]);
    format!("{PREFIX}{}{salt}", to_hex(&digest))
}

/// Hashes `password` with a random salt.
#[must_use]
pub fn hash(password: &str) -> String {
    const ALPHABET: &[u8; 64] = b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ./";
    let salt: String = random::bytes::<8>()
        .iter()
        .map(|byte| char::from(ALPHABET[usize::from(byte % 64)]))
        .collect();
    with_salt(password, &salt)
}

/// Whether `text` is a hash, and not a password in plain text.
#[must_use]
pub fn is_hash(text: &str) -> bool {
    text.starts_with(PREFIX) && text.len() >= PREFIX.len() + DIGEST_LEN
}

#[must_use]
pub fn matches(hash: &str, password: &str) -> bool {
    if !is_hash(hash) {
        return false;
    }
    let Some(salt) = hash.get(PREFIX.len() + DIGEST_LEN..) else {
        return false;
    };
    let expected = with_salt(password, salt);
    // The time taken must not reveal how much of the hash was right.
    expected.len() == hash.len()
        && expected
            .bytes()
            .zip(hash.bytes())
            .fold(0, |diff, (a, b)| diff | (a ^ b))
            == 0
}
