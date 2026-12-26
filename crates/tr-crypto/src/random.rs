//! Random numbers from a cryptographically secure generator.

use rand::RngExt;

#[must_use]
pub fn bytes<const N: usize>() -> [u8; N] {
    rand::random()
}

pub fn fill(buffer: &mut [u8]) {
    rand::rng().fill(buffer);
}

/// A number from zero up to, but not including, `limit`. Zero if `limit` is zero.
#[must_use]
pub fn below(limit: usize) -> usize {
    if limit == 0 {
        0
    } else {
        rand::rng().random_range(0..limit)
    }
}
