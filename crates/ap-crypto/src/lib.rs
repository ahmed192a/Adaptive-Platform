//! Cryptography for the Adaptive Platform.
//!
//! * Primitives: [`sha2`] (SHA-256, SHA-512), [`mac`] (HMAC, HKDF, PBKDF2), [`chacha`]
//!   (ChaCha20-Poly1305 AEAD), [`aes`] (AES with GCM, CTR, CBC), [`curve25519`] (Ed25519, X25519),
//!   [`p256`] (ECDSA P-256) and [`rsa`] (PKCS#1 v1.5 and PSS signatures, key generation). Each is
//!   checked against published test vectors and against OpenSSL in the tests.
//! * [`x509`]: certificate parsing and chain validation.
//! * [`rng`]: random bytes from the operating system.
//! * [`keyslot`]: the key storage provider: named slots with an algorithm and usage policy,
//!   persisted encrypted and bound to their policy.
//!
//! The primitives are written without `unsafe` and without data-dependent branches or table
//! lookups. They have not had an independent side-channel review; replace them with audited
//! crates (`RustCrypto`, `ring`) where dependencies are allowed.

pub mod aes;
pub mod chacha;
pub mod curve25519;
pub mod keyslot;
pub mod mac;
pub mod p256;
pub mod rng;
pub mod rsa;
pub mod sha2;
pub mod x509;

use std::fmt;

use ap_core::{AutosarError, DomainId};
use ap_per::PerError;

/// Errors of the crypto cluster.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CryptoError {
    /// A key is malformed or not usable with the operation.
    InvalidKey,
    /// The signature does not verify.
    InvalidSignature,
    /// The ciphertext or its tag was modified.
    AuthenticationFailed,
    /// An argument is out of range.
    InvalidArgument(&'static str),
    /// The slot's usage policy forbids the operation.
    UsageViolation,
    /// No slot of this name is defined.
    UnknownSlot(String),
    /// The slot holds no key.
    EmptySlot,
    /// The key may not leave the slot.
    NotExportable,
    /// The persisted slot failed its integrity check.
    SlotCorrupted(String),
    /// The algorithm does not support the operation.
    Unsupported,
    /// The random number source failed.
    Rng(String),
    /// Persisting a slot failed.
    Storage(String),
    /// A certificate is malformed or does not validate.
    Certificate(String),
}

impl fmt::Display for CryptoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidKey => f.write_str("invalid key"),
            Self::InvalidSignature => f.write_str("invalid signature"),
            Self::AuthenticationFailed => f.write_str("authentication failed"),
            Self::InvalidArgument(why) => write!(f, "invalid argument: {why}"),
            Self::UsageViolation => f.write_str("operation not allowed by the key usage"),
            Self::UnknownSlot(n) => write!(f, "unknown key slot `{n}`"),
            Self::EmptySlot => f.write_str("key slot is empty"),
            Self::NotExportable => f.write_str("key is not exportable"),
            Self::SlotCorrupted(n) => write!(f, "key slot `{n}` is corrupted"),
            Self::Unsupported => f.write_str("operation not supported by the algorithm"),
            Self::Rng(e) => write!(f, "random source failed: {e}"),
            Self::Storage(e) => write!(f, "key storage failed: {e}"),
            Self::Certificate(e) => write!(f, "certificate: {e}"),
        }
    }
}

impl std::error::Error for CryptoError {}

impl From<PerError> for CryptoError {
    fn from(e: PerError) -> Self {
        Self::Storage(e.to_string())
    }
}

impl AutosarError for CryptoError {
    const DOMAIN: DomainId = DomainId(0x8000_0000_0000_0105);
    fn value(&self) -> i32 {
        match self {
            Self::InvalidKey => 1,
            Self::InvalidSignature => 2,
            Self::AuthenticationFailed => 3,
            Self::InvalidArgument(_) => 4,
            Self::UsageViolation => 5,
            Self::UnknownSlot(_) => 6,
            Self::EmptySlot => 7,
            Self::NotExportable => 8,
            Self::SlotCorrupted(_) => 9,
            Self::Unsupported => 10,
            Self::Rng(_) => 11,
            Self::Storage(_) => 12,
            Self::Certificate(_) => 13,
        }
    }
}

/// Compares two byte strings in time that depends only on their lengths.
#[must_use]
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let diff = a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y));
    std::hint::black_box(diff) == 0
}

/// Overwrites `buf` with zeros in a way the optimiser does not remove.
pub fn zeroize(buf: &mut [u8]) {
    buf.fill(0);
    std::hint::black_box(&buf);
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

/// Secret bytes that are zeroed when dropped and never printed.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretBytes(Vec<u8>);

impl SecretBytes {
    /// Takes ownership of `bytes`.
    #[must_use]
    pub fn new(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }

    /// The secret.
    #[must_use]
    pub fn expose(&self) -> &[u8] {
        &self.0
    }

    /// Length in bytes.
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether the secret is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl Drop for SecretBytes {
    fn drop(&mut self) {
        zeroize(&mut self.0);
    }
}

impl fmt::Debug for SecretBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SecretBytes([REDACTED; {}])", self.0.len())
    }
}

/// Lowercase hex encoding.
#[must_use]
pub fn hex(bytes: &[u8]) -> String {
    ap_log::hex(bytes)
}

/// Decodes hex; `None` on odd length or a non-hex digit.
#[must_use]
pub fn from_hex(s: &str) -> Option<Vec<u8>> {
    let s = s.trim();
    if s.len() % 2 != 0 {
        return None;
    }
    s.as_bytes()
        .chunks_exact(2)
        .map(|p| {
            let hi = char::from(*p.first()?).to_digit(16)?;
            let lo = char::from(*p.get(1)?).to_digit(16)?;
            u8::try_from(hi * 16 + lo).ok()
        })
        .collect()
}

#[cfg(test)]
pub(crate) fn unhex(s: &str) -> Vec<u8> {
    from_hex(s).expect("valid hex in test")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ct_eq_and_hex() {
        assert!(ct_eq(b"abc", b"abc"));
        assert!(!ct_eq(b"abc", b"abd"));
        assert!(!ct_eq(b"abc", b"ab"));
        assert_eq!(from_hex("00ff10"), Some(vec![0, 255, 16]));
        assert_eq!(from_hex("0"), None);
        assert_eq!(from_hex("zz"), None);
        assert_eq!(hex(&[1, 0xab]), "01ab");
    }

    #[test]
    fn secrets_are_redacted() {
        let s = SecretBytes::new(vec![1, 2, 3]);
        assert_eq!(format!("{s:?}"), "SecretBytes([REDACTED; 3])");
        assert_eq!(s.expose(), [1, 2, 3]);
    }
}
