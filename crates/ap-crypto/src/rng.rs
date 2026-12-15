//! Random bytes from the operating system (`/dev/urandom`).

use std::fs::File;
use std::io::Read;

use crate::CryptoError;

/// Fills `buf` with cryptographically secure random bytes.
pub fn fill(buf: &mut [u8]) -> Result<(), CryptoError> {
    File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(buf))
        .map_err(|e| CryptoError::Rng(e.to_string()))
}

/// Returns `N` random bytes.
pub fn array<const N: usize>() -> Result<[u8; N], CryptoError> {
    let mut a = [0u8; N];
    fill(&mut a)?;
    Ok(a)
}

#[cfg(test)]
mod tests {
    #[test]
    fn produces_distinct_output() {
        let a = super::array::<32>().unwrap();
        let b = super::array::<32>().unwrap();
        assert_ne!(a, b);
        assert_ne!(a, [0; 32]);
    }
}
