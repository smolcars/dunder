use std::fmt;
use std::io;

use crate::{hex, random};

/// A 32-byte Lightning payment preimage.
///
/// Never prints its bytes in `Debug` output and does not implement `Display` or
/// `Serialize`, so it cannot leak into logs, errors, or HTTP responses.
#[derive(Clone, PartialEq, Eq)]
pub struct Preimage([u8; 32]);

impl Preimage {
    /// Generates a cryptographically random 32-byte preimage from the OS RNG.
    pub fn generate() -> io::Result<Self> {
        Ok(Self(random::random_bytes::<32>()?))
    }

    /// Constructs a preimage from raw bytes.
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// Returns the SHA-256 payment hash of this preimage.
    pub fn payment_hash(&self) -> [u8; 32] {
        openssl::sha::sha256(&self.0)
    }

    /// Returns the payment hash encoded as 64 lowercase hex characters.
    pub fn payment_hash_hex(&self) -> String {
        hex::encode(&self.payment_hash())
    }

    /// Returns the raw 32-byte preimage.
    ///
    /// Restricted to crate-internal callers so preimage bytes only flow to lnd's `SettleInvoice`.
    pub(crate) const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// Parses a 64-character lowercase hex preimage read from the database.
    pub(crate) fn from_hex(raw: &str) -> Option<Self> {
        let bytes = hex::decode(raw).ok()?;
        let arr: [u8; 32] = bytes.try_into().ok()?;
        Some(Self(arr))
    }

    /// Encodes the preimage as 64 lowercase hex characters for database storage.
    pub(crate) fn to_hex(&self) -> String {
        hex::encode(&self.0)
    }
}

impl fmt::Debug for Preimage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_output_is_redacted_and_hash_matches_sha256() {
        let preimage = Preimage::from_bytes([0xab; 32]);
        assert_eq!(format!("{preimage:?}"), "<redacted>");
        assert!(!format!("{preimage:?}").contains("abab"));
        assert_eq!(preimage.payment_hash(), openssl::sha::sha256(&[0xab; 32]));
        assert_eq!(preimage.payment_hash_hex().len(), 64);
    }
}
