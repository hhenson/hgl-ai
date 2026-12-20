//! Account fingerprints and hashes. v2's `account_fingerprint` is from
//! `crates/proto/src/usage.rs`. The kit clock provides the stamp from `crates/proto/src/note.rs`.

use sha2::{Digest as _, Sha256};

/// Hex digits of an account fingerprint.
const ACCOUNT_HEX: usize = 12;

/// The first 12 hex digits of the SHA-256 of the vendor's account id: what a record
/// names, never the id itself.
pub fn account_fingerprint(id: &str) -> String {
    let mut h: String = Sha256::digest(id.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    h.truncate(ACCOUNT_HEX);
    h
}

/// The SHA-256 of `bytes`, in hex.
pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::utc_stamp;
    use chrono::{DateTime, Utc};

    #[test]
    fn stamps_and_fingerprints() {
        let t = DateTime::parse_from_rfc3339("2026-12-18T19:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(utc_stamp(t), "20261218T190000Z");
        let f = account_fingerprint("someone@example.com");
        assert_eq!(f.len(), 12);
        assert!(f.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
