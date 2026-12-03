//! ECDSA over NIST P-256 with SHA-256 (FIPS 186-5), deterministic nonces (RFC 6979).
//!
//! Field and scalar arithmetic use 4×64-bit Montgomery representation with branch-free reduction;
//! points use projective coordinates and the complete addition formula of Renes, Costello and
//! Batina (2016, algorithm 4 for a = −3), so scalar multiplication is a fixed sequence of additions
//! and constant-time selections.

#![allow(clippy::indexing_slicing)] // fixed 4-limb arrays indexed by bounded counters
#![allow(clippy::cast_possible_truncation)] // limb splitting of u128 products
#![allow(clippy::many_single_char_names)] // names follow the reference formulas

use crate::CryptoError;
use crate::mac::HmacSha256;
use crate::sha2::Sha256;

type Limbs = [u64; 4];

struct Modulus {
    m: Limbs,
    r2: Limbs,
    inv: u64,
}

const P: Modulus = Modulus {
    m: [
        0xffff_ffff_ffff_ffff,
        0x0000_0000_ffff_ffff,
        0,
        0xffff_ffff_0000_0001,
    ],
    r2: [
        0x0000_0000_0000_0003,
        0xffff_fffb_ffff_ffff,
        0xffff_ffff_ffff_fffe,
        0x0000_0004_ffff_fffd,
    ],
    inv: 1,
};
const N: Modulus = Modulus {
    m: [
        0xf3b9_cac2_fc63_2551,
        0xbce6_faad_a717_9e84,
        0xffff_ffff_ffff_ffff,
        0xffff_ffff_0000_0000,
    ],
    r2: [
        0x8324_4c95_be79_eea2,
        0x4699_799c_49bd_6fa6,
        0x2845_b239_2b6b_ec59,
        0x66e1_2d94_f3d9_5620,
    ],
    inv: 0xccd1_c8aa_ee00_bc4f,
};
const B_MONT: Limbs = [
    0xd89c_df62_29c4_bddf,
    0xacf0_05cd_7884_3090,
    0xe5a2_20ab_f721_2ed6,
    0xdc30_061d_0487_4834,
];
const GX_MONT: Limbs = [
    0x79e7_30d4_18a9_143c,
    0x75ba_95fc_5fed_b601,
    0x79fb_732b_7762_2510,
    0x1890_5f76_a537_55c6,
];
const GY_MONT: Limbs = [
    0xddf2_5357_ce95_560a,
    0x8b4a_b8e4_ba19_e45c,
    0xd2e8_8688_dd21_f325,
    0x8571_ff18_2588_5d85,
];
const ONE_MONT: Limbs = [
    1,
    0xffff_ffff_0000_0000,
    0xffff_ffff_ffff_ffff,
    0x0000_0000_ffff_fffe,
];

fn adc(a: u64, b: u64, carry: u64) -> (u64, u64) {
    let s = u128::from(a) + u128::from(b) + u128::from(carry);
    (s as u64, (s >> 64) as u64)
}

fn sbb(a: u64, b: u64, borrow: u64) -> (u64, u64) {
    let d = u128::from(a).wrapping_sub(u128::from(b) + u128::from(borrow));
    (d as u64, (d >> 127) as u64)
}

fn sub4(a: &Limbs, b: &Limbs) -> (Limbs, u64) {
    let mut r = [0u64; 4];
    let mut borrow = 0;
    for i in 0..4 {
        (r[i], borrow) = sbb(a[i], b[i], borrow);
    }
    (r, borrow)
}

fn select(mask: u64, a: &Limbs, b: &Limbs) -> Limbs {
    std::array::from_fn(|i| (a[i] & mask) | (b[i] & !mask))
}

impl Modulus {
    fn add(&self, a: &Limbs, b: &Limbs) -> Limbs {
        let mut s = [0u64; 4];
        let mut carry = 0;
        for i in 0..4 {
            (s[i], carry) = adc(a[i], b[i], carry);
        }
        let (r, borrow) = sub4(&s, &self.m);
        // Keep the reduced value when the sum overflowed or did not borrow.
        let use_r = 0u64.wrapping_sub(carry | (borrow ^ 1));
        select(use_r, &r, &s)
    }

    fn sub(&self, a: &Limbs, b: &Limbs) -> Limbs {
        let (d, borrow) = sub4(a, b);
        let mask = 0u64.wrapping_sub(borrow);
        let mut r = [0u64; 4];
        let mut carry = 0;
        for i in 0..4 {
            (r[i], carry) = adc(d[i], self.m[i] & mask, carry);
        }
        r
    }

    fn mul(&self, a: &Limbs, b: &Limbs) -> Limbs {
        let mut t = [0u64; 6];
        for &bi in b {
            let mut c = 0u64;
            for j in 0..4 {
                let v = u128::from(t[j]) + u128::from(a[j]) * u128::from(bi) + u128::from(c);
                t[j] = v as u64;
                c = (v >> 64) as u64;
            }
            let (s, c2) = adc(t[4], c, 0);
            t[4] = s;
            t[5] = c2;
            let k = t[0].wrapping_mul(self.inv);
            let v = u128::from(t[0]) + u128::from(k) * u128::from(self.m[0]);
            let mut c = (v >> 64) as u64;
            for j in 1..4 {
                let v = u128::from(t[j]) + u128::from(k) * u128::from(self.m[j]) + u128::from(c);
                t[j - 1] = v as u64;
                c = (v >> 64) as u64;
            }
            let (s, c3) = adc(t[4], c, 0);
            t[3] = s;
            t[4] = t[5] + c3;
        }
        let lo = [t[0], t[1], t[2], t[3]];
        let (r, borrow) = sub4(&lo, &self.m);
        let use_r = 0u64.wrapping_sub(u64::from(t[4] != 0) | (borrow ^ 1));
        select(use_r, &r, &lo)
    }

    fn to_mont(&self, a: &Limbs) -> Limbs {
        self.mul(a, &self.r2)
    }

    fn out_of_mont(&self, a: &Limbs) -> Limbs {
        self.mul(a, &[1, 0, 0, 0])
    }

    /// `a^(m-2)`, the inverse for prime `m` (the exponent is public).
    fn inv(&self, a: &Limbs) -> Limbs {
        let (e, _) = sub4(&self.m, &[2, 0, 0, 0]);
        let mut r = self.to_mont(&[1, 0, 0, 0]);
        for i in (0..256).rev() {
            r = self.mul(&r, &r);
            if (e[i / 64] >> (i % 64)) & 1 == 1 {
                r = self.mul(&r, a);
            }
        }
        r
    }

    /// Reduces a value below 2·m.
    fn reduce_once(&self, a: &Limbs) -> Limbs {
        let (r, borrow) = sub4(a, &self.m);
        select(0u64.wrapping_sub(borrow ^ 1), &r, a)
    }
}

fn from_be(b: &[u8; 32]) -> Limbs {
    std::array::from_fn(|i| {
        let mut w = [0u8; 8];
        w.copy_from_slice(&b[32 - 8 * (i + 1)..32 - 8 * i]);
        u64::from_be_bytes(w)
    })
}

fn to_be(a: &Limbs) -> [u8; 32] {
    let mut out = [0u8; 32];
    for i in 0..4 {
        out[32 - 8 * (i + 1)..32 - 8 * i].copy_from_slice(&a[i].to_be_bytes());
    }
    out
}

fn is_zero(a: &Limbs) -> bool {
    a.iter().fold(0, |acc, x| acc | x) == 0
}

fn lt(a: &Limbs, m: &Limbs) -> bool {
    sub4(a, m).1 == 1
}

#[derive(Clone, Copy)]
struct Point {
    x: Limbs,
    y: Limbs,
    z: Limbs,
}

const IDENTITY: Point = Point {
    x: [0; 4],
    y: ONE_MONT,
    z: [0; 4],
};
const G: Point = Point {
    x: GX_MONT,
    y: GY_MONT,
    z: ONE_MONT,
};

/// Complete addition for a = −3 (Renes–Costello–Batina 2016, algorithm 4).
fn add(p: &Point, q: &Point) -> Point {
    let f = &P;
    let (x1, y1, z1, x2, y2, z2) = (&p.x, &p.y, &p.z, &q.x, &q.y, &q.z);
    let mut t0 = f.mul(x1, x2);
    let mut t1 = f.mul(y1, y2);
    let mut t2 = f.mul(z1, z2);
    let mut t3 = f.add(x1, y1);
    let mut t4 = f.add(x2, y2);
    t3 = f.mul(&t3, &t4);
    t4 = f.add(&t0, &t1);
    t3 = f.sub(&t3, &t4);
    t4 = f.add(y1, z1);
    let mut x3 = f.add(y2, z2);
    t4 = f.mul(&t4, &x3);
    x3 = f.add(&t1, &t2);
    t4 = f.sub(&t4, &x3);
    x3 = f.add(x1, z1);
    let mut y3 = f.add(x2, z2);
    x3 = f.mul(&x3, &y3);
    y3 = f.add(&t0, &t2);
    y3 = f.sub(&x3, &y3);
    let mut z3 = f.mul(&B_MONT, &t2);
    x3 = f.sub(&y3, &z3);
    z3 = f.add(&x3, &x3);
    x3 = f.add(&x3, &z3);
    z3 = f.sub(&t1, &x3);
    x3 = f.add(&t1, &x3);
    y3 = f.mul(&B_MONT, &y3);
    t1 = f.add(&t2, &t2);
    t2 = f.add(&t1, &t2);
    y3 = f.sub(&y3, &t2);
    y3 = f.sub(&y3, &t0);
    t1 = f.add(&y3, &y3);
    y3 = f.add(&t1, &y3);
    t1 = f.add(&t0, &t0);
    t0 = f.add(&t1, &t0);
    t0 = f.sub(&t0, &t2);
    t1 = f.mul(&t4, &y3);
    t2 = f.mul(&t0, &y3);
    y3 = f.mul(&x3, &z3);
    y3 = f.add(&y3, &t2);
    x3 = f.mul(&t3, &x3);
    x3 = f.sub(&x3, &t1);
    z3 = f.mul(&t4, &z3);
    t1 = f.mul(&t3, &t0);
    z3 = f.add(&z3, &t1);
    Point {
        x: x3,
        y: y3,
        z: z3,
    }
}

fn mul(k: &[u8; 32], p: &Point) -> Point {
    let mut r = IDENTITY;
    for i in (0..256).rev() {
        r = add(&r, &r);
        let t = add(&r, p);
        let mask = 0u64.wrapping_sub(u64::from((k[31 - i / 8] >> (i % 8)) & 1));
        r = Point {
            x: select(mask, &t.x, &r.x),
            y: select(mask, &t.y, &r.y),
            z: select(mask, &t.z, &r.z),
        };
    }
    r
}

/// Affine coordinates (not in Montgomery form), or `None` for the point at infinity.
fn to_affine(p: &Point) -> Option<(Limbs, Limbs)> {
    if is_zero(&p.z) {
        return None;
    }
    let zi = P.inv(&p.z);
    Some((
        P.out_of_mont(&P.mul(&p.x, &zi)),
        P.out_of_mont(&P.mul(&p.y, &zi)),
    ))
}

/// A P-256 public key (an affine point on the curve).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EcdsaPublicKey {
    x: [u8; 32],
    y: [u8; 32],
}

impl EcdsaPublicKey {
    /// Parses the uncompressed SEC 1 encoding `0x04 || x || y` and checks the point is on the curve.
    pub fn from_sec1(bytes: &[u8]) -> Result<Self, CryptoError> {
        let (&[4], rest) = bytes.split_at_checked(1).ok_or(CryptoError::InvalidKey)? else {
            return Err(CryptoError::InvalidKey);
        };
        let (xb, yb) = rest.split_at_checked(32).ok_or(CryptoError::InvalidKey)?;
        let x: [u8; 32] = xb.try_into().map_err(|_| CryptoError::InvalidKey)?;
        let y: [u8; 32] = yb.try_into().map_err(|_| CryptoError::InvalidKey)?;
        let key = Self { x, y };
        key.point().map(|_| key)
    }

    /// The uncompressed SEC 1 encoding.
    #[must_use]
    pub fn to_sec1(&self) -> [u8; 65] {
        let mut out = [0u8; 65];
        out[0] = 4;
        out[1..33].copy_from_slice(&self.x);
        out[33..].copy_from_slice(&self.y);
        out
    }

    fn point(&self) -> Result<Point, CryptoError> {
        let (x, y) = (from_be(&self.x), from_be(&self.y));
        if !lt(&x, &P.m) || !lt(&y, &P.m) {
            return Err(CryptoError::InvalidKey);
        }
        let (xm, ym) = (P.to_mont(&x), P.to_mont(&y));
        // y² = x³ − 3x + b
        let rhs = P.add(
            &P.sub(&P.mul(&P.mul(&xm, &xm), &xm), &P.add(&P.add(&xm, &xm), &xm)),
            &B_MONT,
        );
        if P.mul(&ym, &ym) != rhs {
            return Err(CryptoError::InvalidKey);
        }
        Ok(Point {
            x: xm,
            y: ym,
            z: ONE_MONT,
        })
    }

    /// Verifies a signature `r || s` over the SHA-256 hash of `msg`.
    pub fn verify(&self, msg: &[u8], sig: &[u8; 64]) -> Result<(), CryptoError> {
        self.verify_prehashed(&Sha256::digest(msg), sig)
    }

    /// Verifies a signature over a SHA-256 hash.
    pub fn verify_prehashed(&self, hash: &[u8; 32], sig: &[u8; 64]) -> Result<(), CryptoError> {
        let mut rb = [0u8; 32];
        let mut sb = [0u8; 32];
        rb.copy_from_slice(&sig[..32]);
        sb.copy_from_slice(&sig[32..]);
        let (r, s) = (from_be(&rb), from_be(&sb));
        if is_zero(&r) || is_zero(&s) || !lt(&r, &N.m) || !lt(&s, &N.m) {
            return Err(CryptoError::InvalidSignature);
        }
        let z = N.reduce_once(&from_be(hash));
        let w = N.inv(&N.to_mont(&s));
        let u1 = N.out_of_mont(&N.mul(&N.to_mont(&z), &w));
        let u2 = N.out_of_mont(&N.mul(&N.to_mont(&r), &w));
        let point = add(&mul(&to_be(&u1), &G), &mul(&to_be(&u2), &self.point()?));
        let (x, _) = to_affine(&point).ok_or(CryptoError::InvalidSignature)?;
        if N.reduce_once(&x) == r {
            Ok(())
        } else {
            Err(CryptoError::InvalidSignature)
        }
    }
}

/// A P-256 private key.
#[derive(Clone)]
pub struct EcdsaPrivateKey {
    d: [u8; 32],
    public: EcdsaPublicKey,
}

impl std::fmt::Debug for EcdsaPrivateKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "EcdsaPrivateKey {{ public: {} }}",
            crate::hex(&self.public.to_sec1())
        )
    }
}

impl Drop for EcdsaPrivateKey {
    fn drop(&mut self) {
        crate::zeroize(&mut self.d);
    }
}

impl EcdsaPrivateKey {
    /// A key from its scalar, which must lie in `[1, n − 1]`.
    pub fn from_bytes(d: &[u8; 32]) -> Result<Self, CryptoError> {
        let dl = from_be(d);
        if is_zero(&dl) || !lt(&dl, &N.m) {
            return Err(CryptoError::InvalidKey);
        }
        let (x, y) = to_affine(&mul(d, &G)).ok_or(CryptoError::InvalidKey)?;
        Ok(Self {
            d: *d,
            public: EcdsaPublicKey {
                x: to_be(&x),
                y: to_be(&y),
            },
        })
    }

    /// A random key.
    pub fn generate() -> Result<Self, CryptoError> {
        loop {
            if let Ok(k) = Self::from_bytes(&crate::rng::array()?) {
                return Ok(k);
            }
        }
    }

    /// The scalar.
    #[must_use]
    pub fn to_bytes(&self) -> [u8; 32] {
        self.d
    }

    /// The public key.
    #[must_use]
    pub fn public(&self) -> EcdsaPublicKey {
        self.public
    }

    /// Signs the SHA-256 hash of `msg`; returns `r || s`.
    #[must_use]
    pub fn sign(&self, msg: &[u8]) -> [u8; 64] {
        self.sign_prehashed(&Sha256::digest(msg))
    }

    /// Signs a SHA-256 hash with an RFC 6979 deterministic nonce.
    #[must_use]
    pub fn sign_prehashed(&self, hash: &[u8; 32]) -> [u8; 64] {
        let z = N.reduce_once(&from_be(hash));
        let h1 = to_be(&z);
        let hmac = |key: &[u8], parts: &[&[u8]]| {
            let mut m = HmacSha256::new(key);
            for p in parts {
                m.update(p);
            }
            m.finalize()
        };
        let mut v = [1u8; 32];
        let mut k = [0u8; 32];
        k = hmac(&k, &[&v, &[0], &self.d, &h1]);
        v = hmac(&k, &[&v]);
        k = hmac(&k, &[&v, &[1], &self.d, &h1]);
        v = hmac(&k, &[&v]);
        loop {
            v = hmac(&k, &[&v]);
            let nonce = from_be(&v);
            if !is_zero(&nonce) && lt(&nonce, &N.m) {
                if let Some(sig) = self.sign_with(&nonce, &z) {
                    return sig;
                }
            }
            k = hmac(&k, &[&v, &[0]]);
            v = hmac(&k, &[&v]);
        }
    }

    fn sign_with(&self, k: &Limbs, z: &Limbs) -> Option<[u8; 64]> {
        let (x, _) = to_affine(&mul(&to_be(k), &G))?;
        let r = N.reduce_once(&x);
        if is_zero(&r) {
            return None;
        }
        let km = N.to_mont(k);
        let rd = N.mul(&N.to_mont(&r), &N.to_mont(&from_be(&self.d)));
        let s = N.out_of_mont(&N.mul(&N.inv(&km), &N.add(&N.to_mont(z), &rd)));
        if is_zero(&s) {
            return None;
        }
        let mut sig = [0u8; 64];
        sig[..32].copy_from_slice(&to_be(&r));
        sig[32..].copy_from_slice(&to_be(&s));
        Some(sig)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{hex, unhex};

    #[test]
    fn rfc6979_a_2_5_sample() {
        let d: [u8; 32] = unhex("c9afa9d845ba75166b5c215767b1d6934e50c3db36e89b127b8a622b120f6721")
            .try_into()
            .unwrap();
        let key = EcdsaPrivateKey::from_bytes(&d).unwrap();
        assert_eq!(
            hex(&key.public().to_sec1()),
            "0460fed4ba255a9d31c961eb74c6356d68c049b8923b61fa6ce669622e60f29fb67903fe1008b8bc99a41ae9e95628bc64f2f1b20c2d7e9f5177a3c294d4462299"
        );
        let sig = key.sign(b"sample");
        assert_eq!(
            hex(&sig),
            "efd48b2aacb6a8fd1140dd9cd45e81d69d2c877b56aaf991c34d0ea84eaf3716f7cb1c942d657c41d436c7a1b6e29f65f3e900dbb9aff4064dc4ab2f843acda8"
        );
        key.public().verify(b"sample", &sig).unwrap();
    }

    #[test]
    fn forgeries_and_bad_keys_are_rejected() {
        let key = EcdsaPrivateKey::generate().unwrap();
        let sig = key.sign(b"msg");
        key.public().verify(b"msg", &sig).unwrap();
        assert!(key.public().verify(b"msh", &sig).is_err());
        for i in [0, 31, 32, 63] {
            let mut bad = sig;
            bad[i] ^= 1;
            assert!(key.public().verify(b"msg", &bad).is_err());
        }
        assert!(key.public().verify(b"msg", &[0; 64]).is_err());
        let mut sec1 = key.public().to_sec1();
        sec1[64] ^= 1;
        assert_eq!(
            EcdsaPublicKey::from_sec1(&sec1),
            Err(CryptoError::InvalidKey)
        );
        assert!(EcdsaPrivateKey::from_bytes(&[0; 32]).is_err());
        assert!(EcdsaPrivateKey::from_bytes(&[0xff; 32]).is_err());
    }
}
