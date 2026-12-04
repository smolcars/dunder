use std::fmt;

use openssl::bn::BigNumContext;
use openssl::ec::{EcGroup, EcKey, EcPoint};
use openssl::ecdsa::EcdsaSig;
use openssl::nid::Nid;

use crate::hex;

const BECH32_CHARSET: &[u8; 32] = b"qpzry9x8gf2tvdw0s3jn54khce6mua7l";
const BECH32_GEN: [u32; 5] = [0x3b6a57b2, 0x26508e6d, 0x1ea119fa, 0x3d4233dd, 0x2a1462b3];

/// Minimum and maximum hex character lengths accepted for a DER-encoded secp256k1 ECDSA
/// signature in LNURL-auth callbacks (8 to 73 bytes).
pub const MIN_DER_SIG_HEX_LEN: usize = 16;
pub const MAX_DER_SIG_HEX_LEN: usize = 146;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LnurlError {
    InvalidHrp,
    EmptyUrl,
    NonAsciiUrl,
}

impl fmt::Display for LnurlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidHrp => write!(f, "invalid bech32 human-readable part"),
            Self::EmptyUrl => write!(f, "LNURL target URL must not be empty"),
            Self::NonAsciiUrl => write!(f, "LNURL target URL must contain only printable ASCII"),
        }
    }
}

impl std::error::Error for LnurlError {}

/// Encodes `url` as a lowercase Bech32 LNURL (`lnurl1...`) per LUD-01.
///
/// LUD-01 uses standard Bech32 (BIP-173, checksum constant 1) without the 90-character
/// address length limit.
pub fn encode_lnurl(url: &str) -> Result<String, LnurlError> {
    if url.is_empty() {
        return Err(LnurlError::EmptyUrl);
    }
    if !url.bytes().all(|b| (0x21..=0x7e).contains(&b)) {
        return Err(LnurlError::NonAsciiUrl);
    }
    bech32_encode("lnurl", url.as_bytes())
}

/// Encodes arbitrary bytes with lowercase `hrp` using Bech32 (BIP-173).
pub fn bech32_encode(hrp: &str, bytes: &[u8]) -> Result<String, LnurlError> {
    if hrp.is_empty()
        || !hrp
            .bytes()
            .all(|b| (33..=126).contains(&b) && !b.is_ascii_uppercase())
    {
        return Err(LnurlError::InvalidHrp);
    }

    let data = convert_bits_8_to_5(bytes);
    let checksum = create_checksum(hrp, &data);

    let mut out = String::with_capacity(hrp.len() + 1 + data.len() + checksum.len());
    out.push_str(hrp);
    out.push('1');
    for v in data.into_iter().chain(checksum) {
        out.push(BECH32_CHARSET[usize::from(v)] as char);
    }
    Ok(out)
}

fn convert_bits_8_to_5(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity((bytes.len() * 8).div_ceil(5));
    let mut acc: u32 = 0;
    let mut bits: u32 = 0;
    for &b in bytes {
        acc = (acc << 8) | u32::from(b);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(((acc >> bits) & 0x1f) as u8);
        }
    }
    if bits > 0 {
        out.push(((acc << (5 - bits)) & 0x1f) as u8);
    }
    out
}

fn polymod(values: impl IntoIterator<Item = u8>) -> u32 {
    let mut chk: u32 = 1;
    for v in values {
        let top = chk >> 25;
        chk = ((chk & 0x1ff_ffff) << 5) ^ u32::from(v);
        for (i, &gen_val) in BECH32_GEN.iter().enumerate() {
            if (top >> i) & 1 != 0 {
                chk ^= gen_val;
            }
        }
    }
    chk
}

fn create_checksum(hrp: &str, data: &[u8]) -> [u8; 6] {
    let values = hrp
        .bytes()
        .map(|b| b >> 5)
        .chain(std::iter::once(0))
        .chain(hrp.bytes().map(|b| b & 0x1f))
        .chain(data.iter().copied())
        .chain([0u8; 6]);
    let pmod = polymod(values) ^ 1;
    let mut out = [0u8; 6];
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = ((pmod >> (5 * (5 - i))) & 0x1f) as u8;
    }
    out
}

/// Returns `true` iff `pubkey_hex` is a 66-character lowercase hex string encoding a valid
/// compressed secp256k1 public key (prefix `0x02` or `0x03`, point on curve).
pub fn is_valid_compressed_pubkey_hex(pubkey_hex: &str) -> bool {
    if !hex::is_lower_hex(pubkey_hex, 66) {
        return false;
    }
    let Ok(bytes) = hex::decode(pubkey_hex) else {
        return false;
    };
    let Ok(arr): Result<[u8; 33], _> = bytes.try_into() else {
        return false;
    };
    parse_compressed_secp256k1_key(&arr).is_some()
}

/// Verifies an LNURL-auth (LUD-04) secp256k1 ECDSA signature.
///
/// - `k1` is the raw 32-byte challenge digest signed directly by the wallet (no extra hash).
/// - `pubkey` must be a 33-byte compressed secp256k1 public key (`0x02` or `0x03` prefix,
///   point on the curve).
/// - `sig_der` must be a strict DER-encoded ECDSA signature with no trailing bytes.
///
/// Any malformed input or OpenSSL error returns `false`.
pub fn verify_lnurl_auth_signature(k1: &[u8; 32], pubkey: &[u8; 33], sig_der: &[u8]) -> bool {
    if sig_der.is_empty() || sig_der.len() * 2 > MAX_DER_SIG_HEX_LEN {
        return false;
    }

    let Some(ec_key) = parse_compressed_secp256k1_key(pubkey) else {
        return false;
    };

    let Ok(sig) = EcdsaSig::from_der(sig_der) else {
        return false;
    };

    // Re-encode to canonical DER and compare byte-for-byte so trailing garbage or
    // non-canonical DER encodings are rejected.
    let Ok(canonical_der) = sig.to_der() else {
        return false;
    };
    if canonical_der.as_slice() != sig_der {
        return false;
    }

    matches!(sig.verify(k1, &ec_key), Ok(true))
}

fn parse_compressed_secp256k1_key(pubkey: &[u8; 33]) -> Option<EcKey<openssl::pkey::Public>> {
    if pubkey[0] != 0x02 && pubkey[0] != 0x03 {
        return None;
    }
    let group = EcGroup::from_curve_name(Nid::SECP256K1).ok()?;
    let mut ctx = BigNumContext::new().ok()?;
    let point = EcPoint::from_bytes(&group, pubkey, &mut ctx).ok()?;
    if point.is_infinity(&group) {
        return None;
    }
    let key = EcKey::from_public_key(&group, &point).ok()?;
    key.check_key().ok()?;
    Some(key)
}

#[cfg(test)]
mod tests {
    use openssl::ec::PointConversionForm;

    use super::*;

    fn generate_secp256k1_keypair() -> (EcKey<openssl::pkey::Private>, [u8; 33]) {
        let group = EcGroup::from_curve_name(Nid::SECP256K1).unwrap();
        let key = EcKey::generate(&group).unwrap();
        let mut ctx = BigNumContext::new().unwrap();
        let pub_bytes = key
            .public_key()
            .to_bytes(&group, PointConversionForm::COMPRESSED, &mut ctx)
            .unwrap();
        let pub_arr: [u8; 33] = pub_bytes.try_into().unwrap();
        (key, pub_arr)
    }

    #[test]
    fn bech32_encodes_published_lud01_vector() {
        // Published LUD-01 vector from https://github.com/lnurl/luds/blob/luds/01.md
        let url = "https://service.com/api?q=3fc3645b439ce8e7f2553a69e5267081d96dcd340693afabe04be7b0ccd178df";
        let expected = "lnurl1dp68gurn8ghj7um9wfmxjcm99e3k7mf0v9cxj0m385ekvcenxc6r2c35xvukxefcv5mkvv34x5ekzd3ev56nyd3hxqurzepexejxxepnxscrvwfnv9nxzcn9xq6xyefhvgcxxcmyxymnserxfq5fns";
        assert_eq!(encode_lnurl(url).unwrap(), expected);
    }

    #[test]
    fn lnurl_auth_signature_verification_accepts_valid_and_rejects_bad_inputs() {
        let (priv_a, pub_a) = generate_secp256k1_keypair();
        let (_priv_b, pub_b) = generate_secp256k1_keypair();
        let k1 = [0x42u8; 32];
        let mut other_k1 = k1;
        other_k1[0] ^= 0x01;

        let sig = EcdsaSig::sign(&k1, &priv_a).unwrap();
        let sig_der = sig.to_der().unwrap();

        // Valid signature verifies.
        assert!(verify_lnurl_auth_signature(&k1, &pub_a, &sig_der));
        assert!(is_valid_compressed_pubkey_hex(&hex::encode(&pub_a)));

        // Same signature with another key is refused.
        assert!(!verify_lnurl_auth_signature(&k1, &pub_b, &sig_der));

        // Same signature with a changed k1 is refused.
        assert!(!verify_lnurl_auth_signature(&other_k1, &pub_a, &sig_der));

        // Truncated DER signature is refused.
        assert!(!verify_lnurl_auth_signature(
            &k1,
            &pub_a,
            &sig_der[..sig_der.len() - 1]
        ));

        // Trailing garbage byte after valid DER is refused.
        let mut with_trailing = sig_der.clone();
        with_trailing.push(0x00);
        assert!(!verify_lnurl_auth_signature(&k1, &pub_a, &with_trailing));

        // Non-DER bytes are refused.
        assert!(!verify_lnurl_auth_signature(&k1, &pub_a, &[0xaa; 64]));
        assert!(!verify_lnurl_auth_signature(&k1, &pub_a, &[]));

        // Key not on the secp256k1 curve is refused:
        // x = 5 has x^3 + 7 = 132 which is a quadratic non-residue mod p (or x >= p).
        let mut not_on_curve = [0xffu8; 33];
        not_on_curve[0] = 0x02;
        assert!(!verify_lnurl_auth_signature(&k1, &not_on_curve, &sig_der));
        assert!(!is_valid_compressed_pubkey_hex(&hex::encode(&not_on_curve)));

        // Wrong prefix (0x04 / 0x00) is refused even for 33 bytes.
        let mut bad_prefix = pub_a;
        bad_prefix[0] = 0x04;
        assert!(!verify_lnurl_auth_signature(&k1, &bad_prefix, &sig_der));
        assert!(!is_valid_compressed_pubkey_hex(&hex::encode(&bad_prefix)));

        // Uppercase hex is refused by is_valid_compressed_pubkey_hex.
        assert!(!is_valid_compressed_pubkey_hex(
            &hex::encode(&pub_a).to_ascii_uppercase()
        ));
    }
}
