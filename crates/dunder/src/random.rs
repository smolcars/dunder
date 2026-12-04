use std::fs::File;
use std::io::{self, Read};

use crate::hex;

/// Reads `N` cryptographically secure random bytes from the OS.
#[cfg(unix)]
pub fn random_bytes<const N: usize>() -> io::Result<[u8; N]> {
    let mut buf = [0u8; N];
    let mut file = File::open("/dev/urandom")?;
    file.read_exact(&mut buf)?;
    Ok(buf)
}

#[cfg(not(unix))]
compile_error!("random_bytes currently requires a Unix OS providing /dev/urandom");

/// Returns `N` random bytes encoded as `2 * N` lowercase hex characters.
pub fn random_hex<const N: usize>() -> io::Result<String> {
    let bytes = random_bytes::<N>()?;
    Ok(hex::encode(&bytes))
}
