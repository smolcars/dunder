use std::fmt;

const HEX_LOWER: &[u8; 16] = b"0123456789abcdef";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HexError {
    OddLength(usize),
    InvalidChar { index: usize, byte: u8 },
}

impl fmt::Display for HexError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OddLength(len) => write!(f, "hex string has odd length ({len})"),
            Self::InvalidChar { index, byte } => {
                write!(f, "invalid hex byte 0x{byte:02x} at index {index}")
            }
        }
    }
}

impl std::error::Error for HexError {}

/// Encodes `bytes` as lowercase hexadecimal.
pub fn encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().saturating_mul(2));
    for &b in bytes {
        out.push(HEX_LOWER[(b >> 4) as usize] as char);
        out.push(HEX_LOWER[(b & 0x0f) as usize] as char);
    }
    out
}

/// Decodes a hexadecimal string (accepts both upper and lower case).
pub fn decode(input: &str) -> Result<Vec<u8>, HexError> {
    let bytes = input.as_bytes();
    if !bytes.len().is_multiple_of(2) {
        return Err(HexError::OddLength(bytes.len()));
    }

    let mut out = Vec::with_capacity(bytes.len() / 2);
    let (pairs, _) = bytes.as_chunks::<2>();
    for (pair_idx, pair) in pairs.iter().enumerate() {
        let hi = decode_nibble(pair[0]).ok_or(HexError::InvalidChar {
            index: pair_idx * 2,
            byte: pair[0],
        })?;
        let lo = decode_nibble(pair[1]).ok_or(HexError::InvalidChar {
            index: pair_idx * 2 + 1,
            byte: pair[1],
        })?;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

/// Returns true iff `input` has exact length `expected_len` and contains only lowercase hex digits.
pub fn is_lower_hex(input: &str, expected_len: usize) -> bool {
    input.len() == expected_len
        && input
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn decode_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_case_handling() {
        let raw = [0x00, 0x0f, 0x10, 0xab, 0xff];
        let encoded = encode(&raw);
        assert_eq!(encoded, "000f10abff");
        assert_eq!(decode(&encoded).unwrap(), raw);
        assert_eq!(decode("000F10ABFF").unwrap(), raw);
        assert!(is_lower_hex(&encoded, 10));
        assert!(!is_lower_hex("000F10ABFF", 10));
    }

    #[test]
    fn rejects_malformed_hex() {
        assert_eq!(decode("abc"), Err(HexError::OddLength(3)));
        assert_eq!(
            decode("0g"),
            Err(HexError::InvalidChar {
                index: 1,
                byte: b'g'
            })
        );
        assert_eq!(
            decode("zz"),
            Err(HexError::InvalidChar {
                index: 0,
                byte: b'z'
            })
        );
    }
}
