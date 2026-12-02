//! HMAC-SHA-256 (RFC 2104), HKDF-SHA-256 (RFC 5869) and PBKDF2-HMAC-SHA-256 (RFC 8018).

use crate::CryptoError;
use crate::sha2::Sha256;

/// Incremental HMAC-SHA-256.
#[derive(Clone, Debug)]
pub struct HmacSha256 {
    inner: Sha256,
    outer: Sha256,
}

impl HmacSha256 {
    /// Starts a MAC with `key` (any length).
    #[must_use]
    pub fn new(key: &[u8]) -> Self {
        let mut block = [0u8; Sha256::BLOCK_LEN];
        let hashed;
        let key = if key.len() > Sha256::BLOCK_LEN {
            hashed = Sha256::digest(key);
            &hashed[..]
        } else {
            key
        };
        for (b, k) in block.iter_mut().zip(key) {
            *b = *k;
        }
        let mut inner = Sha256::new();
        let mut outer = Sha256::new();
        inner.update(&block.map(|b| b ^ 0x36));
        outer.update(&block.map(|b| b ^ 0x5c));
        block.fill(0);
        Self { inner, outer }
    }

    /// Absorbs more data.
    pub fn update(&mut self, data: &[u8]) {
        self.inner.update(data);
    }

    /// Returns the tag.
    #[must_use]
    pub fn finalize(self) -> [u8; 32] {
        let mut outer = self.outer;
        outer.update(&self.inner.finalize());
        outer.finalize()
    }

    /// Checks `tag` in constant time.
    #[must_use]
    pub fn verify(self, tag: &[u8]) -> bool {
        crate::ct_eq(&self.finalize(), tag)
    }
}

/// HMAC-SHA-256 of `data` in one call.
#[must_use]
pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut m = HmacSha256::new(key);
    m.update(data);
    m.finalize()
}

/// HKDF-SHA-256: extracts from `ikm` with `salt`, then expands `info` into `out`.
pub fn hkdf_sha256(
    salt: &[u8],
    ikm: &[u8],
    info: &[u8],
    out: &mut [u8],
) -> Result<(), CryptoError> {
    if out.len() > 255 * 32 {
        return Err(CryptoError::InvalidArgument(
            "HKDF output longer than 255 blocks",
        ));
    }
    let prk = hmac_sha256(salt, ikm);
    let mut previous: Vec<u8> = Vec::new();
    for (counter, chunk) in (1u8..).zip(out.chunks_mut(32)) {
        let mut m = HmacSha256::new(&prk);
        m.update(&previous);
        m.update(info);
        m.update(&[counter]);
        let block = m.finalize();
        chunk.copy_from_slice(block.get(..chunk.len()).unwrap_or(&block));
        previous = block.to_vec();
    }
    Ok(())
}

/// PBKDF2-HMAC-SHA-256 with `iterations` rounds, filling `out`.
pub fn pbkdf2_sha256(
    password: &[u8],
    salt: &[u8],
    iterations: u32,
    out: &mut [u8],
) -> Result<(), CryptoError> {
    if iterations == 0 {
        return Err(CryptoError::InvalidArgument(
            "PBKDF2 needs at least one iteration",
        ));
    }
    let prf = HmacSha256::new(password);
    for (index, chunk) in (1u32..).zip(out.chunks_mut(32)) {
        let mut m = prf.clone();
        m.update(salt);
        m.update(&index.to_be_bytes());
        let mut u = m.finalize();
        let mut t = u;
        for _ in 1..iterations {
            let mut m = prf.clone();
            m.update(&u);
            u = m.finalize();
            for (a, b) in t.iter_mut().zip(u) {
                *a ^= b;
            }
        }
        chunk.copy_from_slice(t.get(..chunk.len()).unwrap_or(&t));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{hex, unhex};

    #[test]
    fn hmac_rfc4231() {
        assert_eq!(
            hex(&hmac_sha256(b"Jefe", b"what do ya want for nothing?")),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        // Test case 6: key longer than the block size.
        assert_eq!(
            hex(&hmac_sha256(
                &[0xaa; 131],
                b"Test Using Larger Than Block-Size Key - Hash Key First"
            )),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );
        let mut m = HmacSha256::new(b"Jefe");
        m.update(b"what do ya want ");
        m.update(b"for nothing?");
        assert!(m.verify(&unhex(
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        )));
    }

    #[test]
    fn hkdf_rfc5869_case1() {
        let mut okm = [0u8; 42];
        hkdf_sha256(
            &unhex("000102030405060708090a0b0c"),
            &[0x0b; 22],
            &unhex("f0f1f2f3f4f5f6f7f8f9"),
            &mut okm,
        )
        .unwrap();
        assert_eq!(
            hex(&okm),
            "3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf34007208d5b887185865"
        );
        assert!(hkdf_sha256(b"", b"", b"", &mut vec![0; 255 * 32 + 1]).is_err());
    }

    #[test]
    fn pbkdf2_matches_reference() {
        // Python: hashlib.pbkdf2_hmac('sha256', b'password', b'salt', 4096, 40).hex()
        let mut out = [0u8; 40];
        pbkdf2_sha256(b"password", b"salt", 4096, &mut out).unwrap();
        assert_eq!(
            hex(&out),
            "c5e478d59288c841aa530db6845c4c8d962893a001ce4e11a4963873aa98134af7ad98c1b458ce3f"
        );
        assert!(pbkdf2_sha256(b"p", b"s", 0, &mut out).is_err());
    }
}
