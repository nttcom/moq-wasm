//! Random hex keys and IDs, and the digests a service stores in place of keys.

use anyhow::{Result, anyhow};
use aws_lc_rs::{
    constant_time::verify_slices_are_equal,
    digest::{SHA256, digest},
};

/// `BYTES` bytes of the system random number generator, as hex. Fails when the
/// generator does.
pub fn random_hex<const BYTES: usize>() -> Result<String> {
    let mut bytes = [0u8; BYTES];
    aws_lc_rs::rand::fill(&mut bytes)
        .map_err(|_| anyhow!("the system random number generator failed"))?;
    Ok(hex(&bytes))
}

/// What to store in place of `key`: its SHA-256, as hex.
pub fn key_digest(key: &str) -> String {
    hex(digest(&SHA256, key.as_bytes()).as_ref())
}

/// Whether `stored` is the digest of `key`, compared in constant time.
pub fn key_matches(stored: &str, key: &str) -> bool {
    verify_slices_are_equal(stored.as_bytes(), key_digest(key).as_bytes()).is_ok()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_digest_matches_only_its_own_key() {
        // Arrange
        let key = random_hex::<32>().unwrap();
        let other = random_hex::<32>().unwrap();

        // Act
        let stored = key_digest(&key);

        // Assert
        assert_eq!(key.len(), 64);
        assert!(key_matches(&stored, &key));
        assert!(!key_matches(&stored, &other));
        assert!(!key_matches(&stored, &stored));
    }
}
