//! Ed25519 signatures (RFC 8032) and X25519 key agreement (RFC 7748).
//!
//! Field arithmetic follows `TweetNaCl`: elements of GF(2^255 - 19) as sixteen signed 16-bit limbs,
//! with conditional swaps instead of branches so the running time does not depend on secrets.

#![allow(clippy::indexing_slicing)] // fixed-size arrays indexed by bounded loop counters
#![allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // limb packing
#![allow(clippy::many_single_char_names)] // names follow the reference formulas

use crate::CryptoError;
use crate::sha2::Sha512;

type Gf = [i64; 16];

const GF0: Gf = [0; 16];
const GF1: Gf = [1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
const A24: Gf = [0xdb41, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
const D: Gf = [
    0x78a3, 0x1359, 0x4dca, 0x75eb, 0xd8ab, 0x4141, 0x0a4d, 0x0070, 0xe898, 0x7779, 0x4079, 0x8cc7,
    0xfe73, 0x2b6f, 0x6cee, 0x5203,
];
const D2: Gf = [
    0xf159, 0x26b2, 0x9b94, 0xebd6, 0xb156, 0x8283, 0x149a, 0x00e0, 0xd130, 0xeef3, 0x80f2, 0x198e,
    0xfce7, 0x56df, 0xd9dc, 0x2406,
];
const BX: Gf = [
    0xd51a, 0x8f25, 0x2d60, 0xc956, 0xa7b2, 0x9525, 0xc760, 0x692c, 0xdc5c, 0xfdd6, 0xe231, 0xc0a4,
    0x53fe, 0xcd6e, 0x36d3, 0x2169,
];
const BY: Gf = [
    0x6658, 0x6666, 0x6666, 0x6666, 0x6666, 0x6666, 0x6666, 0x6666, 0x6666, 0x6666, 0x6666, 0x6666,
    0x6666, 0x6666, 0x6666, 0x6666,
];
const SQRT_M1: Gf = [
    0xa0b0, 0x4a0e, 0x1b27, 0xc4ee, 0xe478, 0xad2f, 0x1806, 0x2f43, 0xd7a7, 0x3dfb, 0x0099, 0x2b4d,
    0xdf0b, 0x4fc1, 0x2480, 0x2b83,
];
/// The group order L, little endian.
const L: [i64; 32] = [
    0xed, 0xd3, 0xf5, 0x5c, 0x1a, 0x63, 0x12, 0x58, 0xd6, 0x9c, 0xf7, 0xa2, 0xde, 0xf9, 0xde, 0x14,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x10,
];

fn car(o: &mut Gf) {
    for i in 0..16 {
        o[i] += 1 << 16;
        let c = o[i] >> 16;
        if i < 15 {
            o[i + 1] += c - 1;
        } else {
            o[0] += 38 * (c - 1);
        }
        o[i] -= c << 16;
    }
}

/// Swaps `p` and `q` when `b` is 1, in constant time.
fn sel(p: &mut Gf, q: &mut Gf, b: i64) {
    let c = !(b - 1);
    for i in 0..16 {
        let t = c & (p[i] ^ q[i]);
        p[i] ^= t;
        q[i] ^= t;
    }
}

fn pack(n: &Gf) -> [u8; 32] {
    let mut t = *n;
    car(&mut t);
    car(&mut t);
    car(&mut t);
    for _ in 0..2 {
        let mut m = GF0;
        m[0] = t[0] - 0xffed;
        for i in 1..15 {
            m[i] = t[i] - 0xffff - ((m[i - 1] >> 16) & 1);
            m[i - 1] &= 0xffff;
        }
        m[15] = t[15] - 0x7fff - ((m[14] >> 16) & 1);
        let b = (m[15] >> 16) & 1;
        m[14] &= 0xffff;
        sel(&mut t, &mut m, 1 - b);
    }
    let mut o = [0u8; 32];
    for i in 0..16 {
        o[2 * i] = (t[i] & 0xff) as u8;
        o[2 * i + 1] = (t[i] >> 8) as u8;
    }
    o
}

fn unpack(n: &[u8; 32]) -> Gf {
    let mut o = GF0;
    for i in 0..16 {
        o[i] = i64::from(n[2 * i]) + (i64::from(n[2 * i + 1]) << 8);
    }
    o[15] &= 0x7fff;
    o
}

fn neq(a: &Gf, b: &Gf) -> bool {
    !crate::ct_eq(&pack(a), &pack(b))
}

fn parity(a: &Gf) -> u8 {
    pack(a)[0] & 1
}

fn add(a: &Gf, b: &Gf) -> Gf {
    std::array::from_fn(|i| a[i] + b[i])
}

fn sub(a: &Gf, b: &Gf) -> Gf {
    std::array::from_fn(|i| a[i] - b[i])
}

fn mul(a: &Gf, b: &Gf) -> Gf {
    let mut t = [0i64; 31];
    for i in 0..16 {
        for j in 0..16 {
            t[i + j] += a[i] * b[j];
        }
    }
    for i in 0..15 {
        t[i] += 38 * t[i + 16];
    }
    let mut o = GF0;
    o.copy_from_slice(&t[..16]);
    car(&mut o);
    car(&mut o);
    o
}

fn sq(a: &Gf) -> Gf {
    mul(a, a)
}

fn inv(i: &Gf) -> Gf {
    let mut c = *i;
    for a in (0..=253).rev() {
        c = sq(&c);
        if a != 2 && a != 4 {
            c = mul(&c, i);
        }
    }
    c
}

fn pow2523(i: &Gf) -> Gf {
    let mut c = *i;
    for a in (0..=250).rev() {
        c = sq(&c);
        if a != 1 {
            c = mul(&c, i);
        }
    }
    c
}

// ---------------------------------------------------------------------------------------------
// X25519
// ---------------------------------------------------------------------------------------------

/// The X25519 function: `scalar` times the point with u-coordinate `point`.
#[must_use]
pub fn x25519(scalar: &[u8; 32], point: &[u8; 32]) -> [u8; 32] {
    let mut z = *scalar;
    z[31] = (z[31] & 127) | 64;
    z[0] &= 0xf8;
    let x = unpack(point);
    let (mut a, mut b, mut c, mut d) = (GF1, x, GF0, GF1);
    for i in (0..=254usize).rev() {
        let r = i64::from((z[i >> 3] >> (i & 7)) & 1);
        sel(&mut a, &mut b, r);
        sel(&mut c, &mut d, r);
        let mut e = add(&a, &c);
        a = sub(&a, &c);
        c = add(&b, &d);
        b = sub(&b, &d);
        d = sq(&e);
        let f = sq(&a);
        a = mul(&c, &a);
        c = mul(&b, &e);
        e = add(&a, &c);
        a = sub(&a, &c);
        b = sq(&a);
        c = sub(&d, &f);
        a = mul(&c, &A24);
        a = add(&a, &d);
        c = mul(&c, &a);
        a = mul(&d, &f);
        d = mul(&b, &x);
        b = sq(&e);
        sel(&mut a, &mut b, r);
        sel(&mut c, &mut d, r);
    }
    z.fill(0);
    pack(&mul(&a, &inv(&c)))
}

/// The public key for an X25519 private key.
#[must_use]
pub fn x25519_public(private: &[u8; 32]) -> [u8; 32] {
    let mut base = [0u8; 32];
    base[0] = 9;
    x25519(private, &base)
}

/// Shared secret of `private` and the peer's `public` key. Rejects the all-zero result produced
/// by low-order peer keys.
pub fn x25519_agree(private: &[u8; 32], public: &[u8; 32]) -> Result<[u8; 32], CryptoError> {
    let shared = x25519(private, public);
    if crate::ct_eq(&shared, &[0; 32]) {
        return Err(CryptoError::InvalidKey);
    }
    Ok(shared)
}

// ---------------------------------------------------------------------------------------------
// Ed25519
// ---------------------------------------------------------------------------------------------

type Point = [Gf; 4];

fn point_add(p: &mut Point, q: &Point) {
    let a = mul(&sub(&p[1], &p[0]), &sub(&q[1], &q[0]));
    let b = mul(&add(&p[0], &p[1]), &add(&q[0], &q[1]));
    let c = mul(&mul(&p[3], &q[3]), &D2);
    let d0 = mul(&p[2], &q[2]);
    let d = add(&d0, &d0);
    let e = sub(&b, &a);
    let f = sub(&d, &c);
    let g = add(&d, &c);
    let h = add(&b, &a);
    p[0] = mul(&e, &f);
    p[1] = mul(&h, &g);
    p[2] = mul(&g, &f);
    p[3] = mul(&e, &h);
}

fn cswap(p: &mut Point, q: &mut Point, b: i64) {
    for (pi, qi) in p.iter_mut().zip(q.iter_mut()) {
        sel(pi, qi, b);
    }
}

fn pack_point(p: &Point) -> [u8; 32] {
    let zi = inv(&p[2]);
    let tx = mul(&p[0], &zi);
    let ty = mul(&p[1], &zi);
    let mut r = pack(&ty);
    r[31] ^= parity(&tx) << 7;
    r
}

fn scalarmult(q: &mut Point, s: &[u8; 32]) -> Point {
    let mut p: Point = [GF0, GF1, GF1, GF0];
    for i in (0..=255usize).rev() {
        let b = i64::from((s[i / 8] >> (i & 7)) & 1);
        cswap(&mut p, q, b);
        let pc = p;
        point_add(q, &pc);
        let pc = p;
        point_add(&mut p, &pc);
        cswap(&mut p, q, b);
    }
    p
}

fn scalarbase(s: &[u8; 32]) -> Point {
    let mut q: Point = [BX, BY, GF1, mul(&BX, &BY)];
    scalarmult(&mut q, s)
}

/// Reduces a 64-limb little-endian number modulo L into 32 bytes.
fn mod_l(x: &mut [i64; 64]) -> [u8; 32] {
    for i in (32..64).rev() {
        let mut carry = 0;
        let mut j = i - 32;
        while j < i - 12 {
            x[j] += carry - 16 * x[i] * L[j - (i - 32)];
            carry = (x[j] + 128) >> 8;
            x[j] -= carry << 8;
            j += 1;
        }
        x[j] += carry;
        x[i] = 0;
    }
    let mut carry = 0;
    for j in 0..32 {
        x[j] += carry - (x[31] >> 4) * L[j];
        carry = x[j] >> 8;
        x[j] &= 255;
    }
    for j in 0..32 {
        x[j] -= carry * L[j];
    }
    let mut r = [0u8; 32];
    for i in 0..32 {
        x[i + 1] += x[i] >> 8;
        r[i] = (x[i] & 255) as u8;
    }
    r
}

fn reduce(h: &[u8; 64]) -> [u8; 32] {
    let mut x = [0i64; 64];
    for (xi, hi) in x.iter_mut().zip(h) {
        *xi = i64::from(*hi);
    }
    mod_l(&mut x)
}

/// `s < L`, as RFC 8032 requires of the S half of a signature.
fn scalar_is_canonical(s: &[u8; 32]) -> bool {
    for i in (0..32).rev() {
        let l = L[i] as u8;
        if s[i] != l {
            return s[i] < l;
        }
    }
    false
}

/// An Ed25519 key pair derived from a 32-byte seed.
#[derive(Clone)]
pub struct Ed25519Keypair {
    seed: [u8; 32],
    public: [u8; 32],
}

impl std::fmt::Debug for Ed25519Keypair {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Ed25519Keypair {{ public: {} }}",
            crate::hex(&self.public)
        )
    }
}

impl Drop for Ed25519Keypair {
    fn drop(&mut self) {
        crate::zeroize(&mut self.seed);
    }
}

fn expand(seed: &[u8; 32]) -> ([u8; 32], [u8; 32]) {
    let d = Sha512::digest(seed);
    let mut a = [0u8; 32];
    let mut prefix = [0u8; 32];
    a.copy_from_slice(&d[..32]);
    prefix.copy_from_slice(&d[32..]);
    a[0] &= 0xf8;
    a[31] &= 127;
    a[31] |= 64;
    (a, prefix)
}

impl Ed25519Keypair {
    /// Derives the key pair from `seed` (the RFC 8032 private key).
    #[must_use]
    pub fn from_seed(seed: &[u8; 32]) -> Self {
        let (mut a, _) = expand(seed);
        let public = pack_point(&scalarbase(&a));
        a.fill(0);
        Self {
            seed: *seed,
            public,
        }
    }

    /// The public key.
    #[must_use]
    pub fn public(&self) -> [u8; 32] {
        self.public
    }

    /// The seed (private key).
    #[must_use]
    pub fn seed(&self) -> &[u8; 32] {
        &self.seed
    }

    /// Signs `msg`.
    #[must_use]
    pub fn sign(&self, msg: &[u8]) -> [u8; 64] {
        let (mut a, mut prefix) = expand(&self.seed);
        let mut h = Sha512::new();
        h.update(&prefix);
        h.update(msg);
        let r = reduce(&h.finalize());
        let big_r = pack_point(&scalarbase(&r));
        let mut h = Sha512::new();
        h.update(&big_r);
        h.update(&self.public);
        h.update(msg);
        let k = reduce(&h.finalize());
        let mut x = [0i64; 64];
        for i in 0..32 {
            x[i] = i64::from(r[i]);
        }
        for i in 0..32 {
            for j in 0..32 {
                x[i + j] += i64::from(k[i]) * i64::from(a[j]);
            }
        }
        let s = mod_l(&mut x);
        a.fill(0);
        prefix.fill(0);
        let mut sig = [0u8; 64];
        sig[..32].copy_from_slice(&big_r);
        sig[32..].copy_from_slice(&s);
        sig
    }
}

/// Decodes a public key into the *negated* point, as verification needs it.
fn unpack_neg(p: &[u8; 32]) -> Option<Point> {
    let z = GF1;
    let y = unpack(p);
    let num0 = sq(&y);
    let den = add(&z, &mul(&num0, &D));
    let num = sub(&num0, &z);
    let den2 = sq(&den);
    let den4 = sq(&den2);
    let den6 = mul(&den4, &den2);
    let mut t = mul(&mul(&den6, &num), &den);
    t = pow2523(&t);
    t = mul(&mul(&mul(&t, &num), &den), &den);
    let mut x = mul(&t, &den);
    if neq(&mul(&sq(&x), &den), &num) {
        x = mul(&x, &SQRT_M1);
    }
    if neq(&mul(&sq(&x), &den), &num) {
        return None;
    }
    if parity(&x) == p[31] >> 7 {
        x = sub(&GF0, &x);
    }
    let t = mul(&x, &y);
    Some([x, y, z, t])
}

/// Verifies an Ed25519 signature.
pub fn ed25519_verify(public: &[u8; 32], msg: &[u8], sig: &[u8; 64]) -> Result<(), CryptoError> {
    let mut r = [0u8; 32];
    let mut s = [0u8; 32];
    r.copy_from_slice(&sig[..32]);
    s.copy_from_slice(&sig[32..]);
    if !scalar_is_canonical(&s) {
        return Err(CryptoError::InvalidSignature);
    }
    let mut q = unpack_neg(public).ok_or(CryptoError::InvalidKey)?;
    let mut h = Sha512::new();
    h.update(&r);
    h.update(public);
    h.update(msg);
    let k = reduce(&h.finalize());
    let mut p = scalarmult(&mut q, &k);
    point_add(&mut p, &scalarbase(&s));
    if crate::ct_eq(&pack_point(&p), &r) {
        Ok(())
    } else {
        Err(CryptoError::InvalidSignature)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{hex, unhex};

    fn arr32(s: &str) -> [u8; 32] {
        unhex(s).try_into().unwrap()
    }

    #[test]
    fn x25519_rfc7748() {
        let alice = arr32("77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a");
        let bob = arr32("5dab087e624a8a4b79e17f8b83800ee66f3bb1292618b6fd1c2f8b27ff88e0eb");
        let alice_pub = x25519_public(&alice);
        let bob_pub = x25519_public(&bob);
        assert_eq!(
            hex(&alice_pub),
            "8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a"
        );
        assert_eq!(
            hex(&bob_pub),
            "de9edb7d7b7dc1b4d35b61c2ece435373f8343c85b78674dadfc7e146f882b4f"
        );
        let shared = "4a5d9d5ba4ce2de1728e3bf480350f25e07e21c947d19e3376f09b3c1e161742";
        assert_eq!(hex(&x25519_agree(&alice, &bob_pub).unwrap()), shared);
        assert_eq!(hex(&x25519_agree(&bob, &alice_pub).unwrap()), shared);
        assert_eq!(x25519_agree(&alice, &[0; 32]), Err(CryptoError::InvalidKey));
    }

    #[test]
    fn ed25519_rfc8032_test1() {
        let kp = Ed25519Keypair::from_seed(&arr32(
            "9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60",
        ));
        assert_eq!(
            hex(&kp.public()),
            "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a"
        );
        let sig = kp.sign(b"");
        assert_eq!(
            hex(&sig),
            "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e065224901555fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b"
        );
        ed25519_verify(&kp.public(), b"", &sig).unwrap();
    }

    #[test]
    fn ed25519_rejects_forgeries() {
        let kp = Ed25519Keypair::from_seed(&[42; 32]);
        let sig = kp.sign(b"firmware v2");
        ed25519_verify(&kp.public(), b"firmware v2", &sig).unwrap();
        assert!(ed25519_verify(&kp.public(), b"firmware v3", &sig).is_err());
        for i in [0, 31, 32, 63] {
            let mut bad = sig;
            bad[i] ^= 0x01;
            assert!(
                ed25519_verify(&kp.public(), b"firmware v2", &bad).is_err(),
                "flip {i}"
            );
        }
        let other = Ed25519Keypair::from_seed(&[43; 32]);
        assert!(ed25519_verify(&other.public(), b"firmware v2", &sig).is_err());
        // S + L is the same scalar but not canonical: must be rejected (malleability).
        let mut malleable = sig;
        let mut carry = 0u16;
        for i in 0..32 {
            let v = u16::from(malleable[32 + i]) + L[i] as u16 + carry;
            malleable[32 + i] = v as u8;
            carry = v >> 8;
        }
        assert_eq!(
            ed25519_verify(&kp.public(), b"firmware v2", &malleable),
            Err(CryptoError::InvalidSignature)
        );
    }
}
