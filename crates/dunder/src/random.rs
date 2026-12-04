use std::io;

use crate::hex;

/// Reads `N` cryptographically secure random bytes from the OS.
pub fn random_bytes<const N: usize>() -> io::Result<[u8; N]> {
    let mut buf = [0u8; N];
    getrandom::getrandom(&mut buf)?;
    Ok(buf)
}

/// Returns `N` random bytes encoded as `2 * N` lowercase hex characters.
pub fn random_hex<const N: usize>() -> io::Result<String> {
    let bytes = random_bytes::<N>()?;
    Ok(hex::encode(&bytes))
}
