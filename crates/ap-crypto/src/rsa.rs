//! RSA signatures with SHA-256: PKCS#1 v1.5 and PSS (RFC 8017), and key generation.
//!
//! Modular exponentiation uses Montgomery multiplication and a square-and-multiply-always ladder
//! with constant-time selection, so the private exponent does not steer branches.

#![allow(clippy::indexing_slicing)] // limb vectors indexed within their length
#![allow(clippy::cast_possible_truncation)] // limb splitting of u128 products
#![allow(clippy::many_single_char_names)] // textbook notation: n, e, d, p, q, m, s

use std::cmp::Ordering;

use crate::CryptoError;
use crate::sha2::Sha256;

/// An unsigned big integer, little-endian 64-bit limbs without trailing zero limbs.
#[derive(Clone, PartialEq, Eq, Default)]
pub struct BigUint(Vec<u64>);

impl std::fmt::Debug for BigUint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "BigUint({} bits)", self.bits())
    }
}

impl BigUint {
    fn normalized(mut v: Vec<u64>) -> Self {
        while v.last() == Some(&0) {
            v.pop();
        }
        Self(v)
    }

    /// From big-endian bytes.
    #[must_use]
    pub fn from_be_bytes(b: &[u8]) -> Self {
        let mut limbs = Vec::with_capacity(b.len().div_ceil(8));
        for chunk in b.rchunks(8) {
            let mut w = [0u8; 8];
            w[8 - chunk.len()..].copy_from_slice(chunk);
            limbs.push(u64::from_be_bytes(w));
        }
        Self::normalized(limbs)
    }

    /// Big-endian bytes, left-padded to `len` (or minimal when the value needs more).
    #[must_use]
    pub fn to_be_bytes(&self, len: usize) -> Vec<u8> {
        let mut out: Vec<u8> = self.0.iter().rev().flat_map(|w| w.to_be_bytes()).collect();
        let first = out.iter().position(|&b| b != 0).unwrap_or(out.len());
        out.drain(..first);
        if out.len() < len {
            let mut padded = vec![0; len - out.len()];
            padded.extend_from_slice(&out);
            out = padded;
        }
        out
    }

    fn from_u64(v: u64) -> Self {
        Self::normalized(vec![v])
    }

    /// Number of significant bits.
    #[must_use]
    pub fn bits(&self) -> usize {
        self.0
            .last()
            .map_or(0, |top| self.0.len() * 64 - top.leading_zeros() as usize)
    }

    fn bit(&self, i: usize) -> bool {
        self.0.get(i / 64).is_some_and(|w| (w >> (i % 64)) & 1 == 1)
    }

    fn is_zero(&self) -> bool {
        self.0.is_empty()
    }

    fn add(&self, o: &Self) -> Self {
        let n = self.0.len().max(o.0.len());
        let mut out = Vec::with_capacity(n + 1);
        let mut carry = 0u128;
        for i in 0..n {
            let s = u128::from(*self.0.get(i).unwrap_or(&0))
                + u128::from(*o.0.get(i).unwrap_or(&0))
                + carry;
            out.push(s as u64);
            carry = s >> 64;
        }
        out.push(carry as u64);
        Self::normalized(out)
    }

    /// `self − o`; requires `self ≥ o`.
    fn sub(&self, o: &Self) -> Self {
        let mut out = Vec::with_capacity(self.0.len());
        let mut borrow = 0u128;
        for (i, &a) in self.0.iter().enumerate() {
            let d = u128::from(a).wrapping_sub(u128::from(*o.0.get(i).unwrap_or(&0)) + borrow);
            out.push(d as u64);
            borrow = d >> 127;
        }
        Self::normalized(out)
    }

    fn mul(&self, o: &Self) -> Self {
        let mut out = vec![0u64; self.0.len() + o.0.len()];
        for (i, &a) in self.0.iter().enumerate() {
            let mut carry = 0u128;
            for (j, &b) in o.0.iter().enumerate() {
                let t = u128::from(out[i + j]) + u128::from(a) * u128::from(b) + carry;
                out[i + j] = t as u64;
                carry = t >> 64;
            }
            out[i + o.0.len()] = carry as u64;
        }
        Self::normalized(out)
    }

    fn rem_u64(&self, m: u64) -> u64 {
        self.0
            .iter()
            .rev()
            .fold(0u128, |r, &w| ((r << 64) | u128::from(w)) % u128::from(m)) as u64
    }

    fn div_u64(&self, m: u64) -> Self {
        let mut out = vec![0u64; self.0.len()];
        let mut r = 0u128;
        for i in (0..self.0.len()).rev() {
            let cur = (r << 64) | u128::from(self.0[i]);
            out[i] = (cur / u128::from(m)) as u64;
            r = cur % u128::from(m);
        }
        Self::normalized(out)
    }
}

impl PartialOrd for BigUint {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for BigUint {
    fn cmp(&self, o: &Self) -> Ordering {
        self.0
            .len()
            .cmp(&o.0.len())
            .then_with(|| self.0.iter().rev().cmp(o.0.iter().rev()))
    }
}

/// Overwrites limbs that held secret values, the same way as [`crate::zeroize`].
fn wipe_limbs(limbs: &mut [u64]) {
    limbs.fill(0);
    std::hint::black_box(&limbs);
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

/// A secret intermediate value (a prime factor, φ, …) that is wiped when dropped.
struct Wiped(BigUint);

impl std::ops::Deref for Wiped {
    type Target = BigUint;
    fn deref(&self) -> &BigUint {
        &self.0
    }
}

impl Drop for Wiped {
    fn drop(&mut self) {
        wipe_limbs(&mut self.0.0);
    }
}

/// Montgomery arithmetic modulo an odd `m`.
struct Mont {
    m: Vec<u64>,
    inv: u64,
    r2: Vec<u64>,
}

impl Mont {
    fn new(m: &BigUint) -> Self {
        let n = m.0.len();
        let m0 = m.0[0];
        let mut inv = 1u64;
        for _ in 0..6 {
            inv = inv.wrapping_mul(2u64.wrapping_sub(m0.wrapping_mul(inv)));
        }
        // R mod m by doubling 1, then R² mod m by doubling R mod m another 64·n times.
        let mut x = BigUint::from_u64(1);
        for _ in 0..2 * 64 * n {
            x = x.add(&x);
            if x >= *m {
                x = x.sub(m);
            }
        }
        let mut r2 = x.0;
        r2.resize(n, 0);
        Self {
            m: m.0.clone(),
            inv: inv.wrapping_neg(),
            r2,
        }
    }

    fn mul(&self, a: &[u64], b: &[u64]) -> Vec<u64> {
        let n = self.m.len();
        let mut t = vec![0u64; n + 2];
        for &bi in b.iter().take(n) {
            let mut c = 0u128;
            for j in 0..n {
                let v = u128::from(t[j]) + u128::from(a[j]) * u128::from(bi) + c;
                t[j] = v as u64;
                c = v >> 64;
            }
            let v = u128::from(t[n]) + c;
            t[n] = v as u64;
            t[n + 1] = (v >> 64) as u64;
            let k = t[0].wrapping_mul(self.inv);
            let v = u128::from(t[0]) + u128::from(k) * u128::from(self.m[0]);
            let mut c = v >> 64;
            for j in 1..n {
                let v = u128::from(t[j]) + u128::from(k) * u128::from(self.m[j]) + c;
                t[j - 1] = v as u64;
                c = v >> 64;
            }
            let v = u128::from(t[n]) + c;
            t[n - 1] = v as u64;
            t[n] = t[n + 1] + (v >> 64) as u64;
        }
        // Conditional final subtraction, branch-free.
        let mut r = vec![0u64; n];
        let mut borrow = 0u128;
        for j in 0..n {
            let d = u128::from(t[j]).wrapping_sub(u128::from(self.m[j]) + borrow);
            r[j] = d as u64;
            borrow = d >> 127;
        }
        let use_r = 0u64.wrapping_sub(u64::from(t[n] != 0) | (borrow as u64 ^ 1));
        let out = (0..n).map(|j| (r[j] & use_r) | (t[j] & !use_r)).collect();
        // With a private exponent, every intermediate product is secret.
        wipe_limbs(&mut t);
        wipe_limbs(&mut r);
        out
    }

    /// `base^exp mod m` for `base < m`.
    fn pow(&self, base: &BigUint, exp: &BigUint) -> BigUint {
        let n = self.m.len();
        let mut b = base.0.clone();
        b.resize(n, 0);
        let mut bm = self.mul(&b, &self.r2);
        wipe_limbs(&mut b);
        let mut one = vec![0u64; n];
        one[0] = 1;
        let mut acc = self.mul(&one, &self.r2);
        for i in (0..exp.bits().max(1)).rev() {
            let mut sq = self.mul(&acc, &acc);
            wipe_limbs(&mut acc);
            let mut with = self.mul(&sq, &bm);
            let mask = 0u64.wrapping_sub(u64::from(exp.bit(i)));
            acc = sq
                .iter()
                .zip(&with)
                .map(|(a, w)| (w & mask) | (a & !mask))
                .collect();
            wipe_limbs(&mut sq);
            wipe_limbs(&mut with);
        }
        let out = BigUint::normalized(self.mul(&acc, &one));
        wipe_limbs(&mut acc);
        wipe_limbs(&mut bm);
        out
    }
}

/// An RSA public key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RsaPublicKey {
    n: BigUint,
    e: BigUint,
}

/// An RSA private key.
#[derive(Clone)]
pub struct RsaPrivateKey {
    public: RsaPublicKey,
    d: BigUint,
}

impl std::fmt::Debug for RsaPrivateKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "RsaPrivateKey({} bits)", self.public.n.bits())
    }
}

impl Drop for RsaPrivateKey {
    fn drop(&mut self) {
        self.d.0.fill(0);
        std::hint::black_box(&self.d);
        std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    }
}

const SHA256_DIGEST_INFO: [u8; 19] = [
    0x30, 0x31, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x01, 0x05,
    0x00, 0x04, 0x20,
];

fn mgf1(seed: &[u8], len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(len + 32);
    let mut counter = 0u32;
    while out.len() < len {
        let mut h = Sha256::new();
        h.update(seed);
        h.update(&counter.to_be_bytes());
        out.extend_from_slice(&h.finalize());
        counter += 1;
    }
    out.truncate(len);
    out
}

impl RsaPublicKey {
    /// A key from its modulus and public exponent (big-endian bytes).
    pub fn new(n: &[u8], e: &[u8]) -> Result<Self, CryptoError> {
        let (n, e) = (BigUint::from_be_bytes(n), BigUint::from_be_bytes(e));
        if n.bits() < 1024 || !n.bit(0) || e.bits() < 2 || !e.bit(0) || e >= n {
            return Err(CryptoError::InvalidKey);
        }
        Ok(Self { n, e })
    }

    /// Modulus length in bytes.
    #[must_use]
    pub fn size(&self) -> usize {
        self.n.bits().div_ceil(8)
    }

    /// The modulus, big-endian.
    #[must_use]
    pub fn modulus(&self) -> Vec<u8> {
        self.n.to_be_bytes(0)
    }

    /// The public exponent, big-endian.
    #[must_use]
    pub fn exponent(&self) -> Vec<u8> {
        self.e.to_be_bytes(0)
    }

    fn open(&self, sig: &[u8]) -> Result<Vec<u8>, CryptoError> {
        if sig.len() != self.size() {
            return Err(CryptoError::InvalidSignature);
        }
        let s = BigUint::from_be_bytes(sig);
        if s >= self.n {
            return Err(CryptoError::InvalidSignature);
        }
        Ok(Mont::new(&self.n).pow(&s, &self.e).to_be_bytes(self.size()))
    }

    /// Verifies an RSASSA-PKCS1-v1_5 signature with SHA-256.
    pub fn verify_pkcs1v15(&self, msg: &[u8], sig: &[u8]) -> Result<(), CryptoError> {
        let em = self.open(sig)?;
        let expected = pkcs1v15_encode(&Sha256::digest(msg), self.size())?;
        if crate::ct_eq(&em, &expected) {
            Ok(())
        } else {
            Err(CryptoError::InvalidSignature)
        }
    }

    /// Verifies an RSASSA-PSS signature with SHA-256, MGF1-SHA-256 and a 32-byte salt.
    pub fn verify_pss(&self, msg: &[u8], sig: &[u8]) -> Result<(), CryptoError> {
        let bad = CryptoError::InvalidSignature;
        let em_bits = self.n.bits() - 1;
        let em_len = em_bits.div_ceil(8);
        let em_full = self.open(sig)?;
        let em = em_full.get(em_full.len() - em_len..).ok_or(bad.clone())?;
        if em.len() < 32 + 32 + 2 || em.last() != Some(&0xbc) {
            return Err(bad);
        }
        let (masked_db, rest) = em.split_at(em_len - 33);
        let h = rest.get(..32).ok_or(bad.clone())?;
        let top_bits = 8 * em_len - em_bits;
        if masked_db.first().is_some_and(|b| b >> (8 - top_bits) != 0) {
            return Err(bad);
        }
        let mut db: Vec<u8> = masked_db
            .iter()
            .zip(mgf1(h, masked_db.len()))
            .map(|(a, b)| a ^ b)
            .collect();
        if let Some(first) = db.first_mut() {
            *first &= 0xff >> top_bits;
        }
        let ps_len = em_len - 32 - 32 - 2;
        if db.get(..ps_len).is_none_or(|ps| ps.iter().any(|&b| b != 0))
            || db.get(ps_len) != Some(&1)
        {
            return Err(bad);
        }
        let salt = db.get(ps_len + 1..).ok_or(bad.clone())?;
        let mut m = Sha256::new();
        m.update(&[0; 8]);
        m.update(&Sha256::digest(msg));
        m.update(salt);
        if crate::ct_eq(&m.finalize(), h) {
            Ok(())
        } else {
            Err(bad)
        }
    }
}

fn pkcs1v15_encode(hash: &[u8; 32], k: usize) -> Result<Vec<u8>, CryptoError> {
    let t_len = SHA256_DIGEST_INFO.len() + 32;
    if k < t_len + 11 {
        return Err(CryptoError::InvalidKey);
    }
    let mut em = vec![0x00, 0x01];
    em.resize(k - t_len - 1, 0xff);
    em.push(0);
    em.extend_from_slice(&SHA256_DIGEST_INFO);
    em.extend_from_slice(hash);
    Ok(em)
}

const SMALL_PRIMES: [u64; 54] = [
    3, 5, 7, 11, 13, 17, 19, 23, 29, 31, 37, 41, 43, 47, 53, 59, 61, 67, 71, 73, 79, 83, 89, 97,
    101, 103, 107, 109, 113, 127, 131, 137, 139, 149, 151, 157, 163, 167, 173, 179, 181, 191, 193,
    197, 199, 211, 223, 227, 229, 233, 239, 241, 251, 257,
];

fn is_probable_prime(n: &BigUint, rounds: usize) -> Result<bool, CryptoError> {
    if SMALL_PRIMES.iter().any(|&p| n.rem_u64(p) == 0) {
        return Ok(false);
    }
    let one = BigUint::from_u64(1);
    let n1 = n.sub(&one);
    let s = (0..n1.bits()).find(|&i| n1.bit(i)).unwrap_or(0);
    let mut d = n1.clone();
    for _ in 0..s {
        d = d.div_u64(2);
    }
    let mont = Mont::new(n);
    let len = n.bits().div_ceil(8);
    for _ in 0..rounds {
        let mut buf = vec![0u8; len];
        crate::rng::fill(&mut buf)?;
        if let Some(b) = buf.first_mut() {
            *b &= 0x3f;
        }
        let a = BigUint::from_be_bytes(&buf).add(&BigUint::from_u64(2));
        let mut x = mont.pow(&a, &d);
        if x == one || x == n1 {
            continue;
        }
        let mut composite = true;
        for _ in 1..s {
            x = mont.pow(&x, &BigUint::from_u64(2));
            if x == n1 {
                composite = false;
                break;
            }
        }
        if composite {
            return Ok(false);
        }
    }
    Ok(true)
}

fn random_prime(bits: usize, e: u64) -> Result<BigUint, CryptoError> {
    loop {
        let mut buf = vec![0u8; bits / 8];
        crate::rng::fill(&mut buf)?;
        if let Some(b) = buf.first_mut() {
            *b |= 0xc0; // top two bits: the product has exactly 2·bits bits
        }
        if let Some(b) = buf.last_mut() {
            *b |= 1;
        }
        let p = BigUint::from_be_bytes(&buf);
        crate::zeroize(&mut buf);
        if p.sub(&BigUint::from_u64(1)).rem_u64(e) != 0 && is_probable_prime(&p, 24)? {
            return Ok(p);
        }
    }
}

impl RsaPrivateKey {
    /// Generates a key with a `bits`-bit modulus (2048 or more for real use) and e = 65537.
    pub fn generate(bits: usize) -> Result<Self, CryptoError> {
        const E: u64 = 65_537;
        if bits < 1024 || bits % 64 != 0 {
            return Err(CryptoError::InvalidArgument(
                "RSA size must be a multiple of 64, at least 1024",
            ));
        }
        loop {
            let p = Wiped(random_prime(bits / 2, E)?);
            let q = Wiped(random_prime(bits / 2, E)?);
            if *p == *q {
                continue;
            }
            let one = BigUint::from_u64(1);
            let n = p.mul(&q);
            let (p1, q1) = (Wiped(p.sub(&one)), Wiped(q.sub(&one)));
            let phi = Wiped(p1.mul(&q1));
            // d = (1 + k·φ) / e with k chosen so the division is exact.
            let r = phi.rem_u64(E);
            let Some(k) =
                (1..E).find(|k| (1 + u128::from(*k) * u128::from(r)) % u128::from(E) == 0)
            else {
                continue;
            };
            let k_phi = Wiped(BigUint::from_u64(k).mul(&phi));
            let d = Wiped(one.add(&k_phi)).div_u64(E);
            return Ok(Self {
                public: RsaPublicKey {
                    n,
                    e: BigUint::from_u64(E),
                },
                d,
            });
        }
    }

    /// A key from modulus, public and private exponent (big-endian bytes).
    pub fn from_components(n: &[u8], e: &[u8], d: &[u8]) -> Result<Self, CryptoError> {
        let public = RsaPublicKey::new(n, e)?;
        let d = BigUint::from_be_bytes(d);
        if d.is_zero() || d >= public.n {
            return Err(CryptoError::InvalidKey);
        }
        Ok(Self { public, d })
    }

    /// The public key.
    #[must_use]
    pub fn public(&self) -> &RsaPublicKey {
        &self.public
    }

    fn sign_raw(&self, em: &[u8]) -> Vec<u8> {
        Mont::new(&self.public.n)
            .pow(&BigUint::from_be_bytes(em), &self.d)
            .to_be_bytes(self.public.size())
    }

    /// RSASSA-PKCS1-v1_5 signature with SHA-256.
    pub fn sign_pkcs1v15(&self, msg: &[u8]) -> Result<Vec<u8>, CryptoError> {
        Ok(self.sign_raw(&pkcs1v15_encode(&Sha256::digest(msg), self.public.size())?))
    }

    /// RSASSA-PSS signature with SHA-256, MGF1-SHA-256 and a random 32-byte salt.
    pub fn sign_pss(&self, msg: &[u8]) -> Result<Vec<u8>, CryptoError> {
        let em_bits = self.public.n.bits() - 1;
        let em_len = em_bits.div_ceil(8);
        let salt = crate::rng::array::<32>()?;
        let mut m = Sha256::new();
        m.update(&[0; 8]);
        m.update(&Sha256::digest(msg));
        m.update(&salt);
        let h = m.finalize();
        let mut db = vec![0u8; em_len - 32 - 32 - 2];
        db.push(1);
        db.extend_from_slice(&salt);
        let mut masked: Vec<u8> = db
            .iter()
            .zip(mgf1(&h, db.len()))
            .map(|(a, b)| a ^ b)
            .collect();
        if let Some(first) = masked.first_mut() {
            *first &= 0xff >> (8 * em_len - em_bits);
        }
        masked.extend_from_slice(&h);
        masked.push(0xbc);
        Ok(self.sign_raw(&masked))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bigint_basics() {
        let a = BigUint::from_be_bytes(&[0x01, 0, 0, 0, 0, 0, 0, 0, 0x05]);
        assert_eq!(a.bits(), 65);
        assert_eq!(a.to_be_bytes(0), [0x01, 0, 0, 0, 0, 0, 0, 0, 0x05]);
        assert_eq!(a.add(&a).sub(&a), a);
        assert_eq!(a.mul(&BigUint::from_u64(3)).div_u64(3), a);
        assert_eq!(BigUint::from_u64(1_000_003).rem_u64(1000), 3);
        let m = BigUint::from_u64(1_000_000_007);
        assert_eq!(
            Mont::new(&m).pow(&BigUint::from_u64(2), &BigUint::from_u64(30)),
            BigUint::from_u64(73_741_817)
        );
    }

    #[test]
    fn generated_keys_sign_and_verify() {
        let key = RsaPrivateKey::generate(1024).unwrap();
        assert_eq!(key.public().size(), 128);
        let sig = key.sign_pkcs1v15(b"firmware").unwrap();
        key.public().verify_pkcs1v15(b"firmware", &sig).unwrap();
        assert!(key.public().verify_pkcs1v15(b"firmwarf", &sig).is_err());
        let pss = key.sign_pss(b"firmware").unwrap();
        key.public().verify_pss(b"firmware", &pss).unwrap();
        assert_ne!(pss, key.sign_pss(b"firmware").unwrap(), "random salt");
        let mut bad = pss;
        bad[10] ^= 1;
        assert!(key.public().verify_pss(b"firmware", &bad).is_err());
        assert!(
            key.public().verify_pss(b"firmware", &sig).is_err(),
            "v1.5 is not PSS"
        );
    }

    #[test]
    fn invalid_keys_are_rejected() {
        assert_eq!(
            RsaPublicKey::new(&[0xff; 64], &[1, 0, 1]),
            Err(CryptoError::InvalidKey)
        );
        assert!(RsaPrivateKey::generate(1000).is_err());
    }
}
