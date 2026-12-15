//! ChaCha20-Poly1305 authenticated encryption (RFC 8439).
//!
//! `ChaCha20` and `Poly1305` use only additions, rotations, XORs and multiplications on fixed-size
//! words, so this implementation runs in time independent of keys and data.

#![allow(clippy::indexing_slicing)] // fixed-size arrays indexed by bounded loop counters
#![allow(clippy::cast_possible_truncation)] // deliberate truncation of limbs to 32 bits
#![allow(clippy::many_single_char_names)] // names follow RFC 8439

use crate::CryptoError;

/// Key length in bytes.
pub const KEY_LEN: usize = 32;
/// Nonce length in bytes.
pub const NONCE_LEN: usize = 12;
/// Tag length in bytes.
pub const TAG_LEN: usize = 16;

fn le32(b: &[u8]) -> u32 {
    let mut a = [0u8; 4];
    a.copy_from_slice(&b[..4]);
    u32::from_le_bytes(a)
}

fn quarter(s: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize) {
    s[a] = s[a].wrapping_add(s[b]);
    s[d] = (s[d] ^ s[a]).rotate_left(16);
    s[c] = s[c].wrapping_add(s[d]);
    s[b] = (s[b] ^ s[c]).rotate_left(12);
    s[a] = s[a].wrapping_add(s[b]);
    s[d] = (s[d] ^ s[a]).rotate_left(8);
    s[c] = s[c].wrapping_add(s[d]);
    s[b] = (s[b] ^ s[c]).rotate_left(7);
}

/// One 64-byte `ChaCha20` keystream block.
fn block(key: &[u8; KEY_LEN], counter: u32, nonce: &[u8; NONCE_LEN]) -> [u8; 64] {
    let mut init = [0u32; 16];
    init[..4].copy_from_slice(&[0x6170_7865, 0x3320_646e, 0x7962_2d32, 0x6b20_6574]);
    for i in 0..8 {
        init[4 + i] = le32(&key[4 * i..]);
    }
    init[12] = counter;
    for i in 0..3 {
        init[13 + i] = le32(&nonce[4 * i..]);
    }
    let mut s = init;
    for _ in 0..10 {
        quarter(&mut s, 0, 4, 8, 12);
        quarter(&mut s, 1, 5, 9, 13);
        quarter(&mut s, 2, 6, 10, 14);
        quarter(&mut s, 3, 7, 11, 15);
        quarter(&mut s, 0, 5, 10, 15);
        quarter(&mut s, 1, 6, 11, 12);
        quarter(&mut s, 2, 7, 8, 13);
        quarter(&mut s, 3, 4, 9, 14);
    }
    let mut out = [0u8; 64];
    for i in 0..16 {
        out[4 * i..4 * i + 4].copy_from_slice(&s[i].wrapping_add(init[i]).to_le_bytes());
    }
    out
}

/// XORs the `ChaCha20` keystream starting at block `counter` into `data`.
pub fn chacha20_xor(key: &[u8; KEY_LEN], nonce: &[u8; NONCE_LEN], counter: u32, data: &mut [u8]) {
    for (i, chunk) in data.chunks_mut(64).enumerate() {
        #[allow(clippy::cast_possible_truncation)]
        let ks = block(key, counter.wrapping_add(i as u32), nonce);
        for (d, k) in chunk.iter_mut().zip(ks) {
            *d ^= k;
        }
    }
}

/// Poly1305 one-time authenticator (26-bit limbs).
struct Poly1305 {
    r: [u64; 5],
    s: [u64; 4],
    h: [u64; 5],
    pad: [u32; 4],
}

const MASK26: u64 = 0x3ff_ffff;

impl Poly1305 {
    fn new(key: &[u8; 32]) -> Self {
        let r = [
            u64::from(le32(&key[0..])) & 0x3ff_ffff,
            u64::from(le32(&key[3..]) >> 2) & 0x3ff_ff03,
            u64::from(le32(&key[6..]) >> 4) & 0x3ff_c0ff,
            u64::from(le32(&key[9..]) >> 6) & 0x3f0_3fff,
            u64::from(le32(&key[12..]) >> 8) & 0x00f_ffff,
        ];
        let s = [r[1] * 5, r[2] * 5, r[3] * 5, r[4] * 5];
        let pad = [
            le32(&key[16..]),
            le32(&key[20..]),
            le32(&key[24..]),
            le32(&key[28..]),
        ];
        Self {
            r,
            s,
            h: [0; 5],
            pad,
        }
    }

    fn block(&mut self, m: &[u8; 16], hibit: u64) {
        let [r0, r1, r2, r3, r4] = self.r;
        let [s1, s2, s3, s4] = self.s;
        let h = &mut self.h;
        h[0] += u64::from(le32(&m[0..])) & MASK26;
        h[1] += u64::from(le32(&m[3..]) >> 2) & MASK26;
        h[2] += u64::from(le32(&m[6..]) >> 4) & MASK26;
        h[3] += u64::from(le32(&m[9..]) >> 6) & MASK26;
        h[4] += u64::from(le32(&m[12..]) >> 8) | hibit;
        let [h0, h1, h2, h3, h4] = *h;
        let d0 = h0 * r0 + h1 * s4 + h2 * s3 + h3 * s2 + h4 * s1;
        let mut d1 = h0 * r1 + h1 * r0 + h2 * s4 + h3 * s3 + h4 * s2;
        let mut d2 = h0 * r2 + h1 * r1 + h2 * r0 + h3 * s4 + h4 * s3;
        let mut d3 = h0 * r3 + h1 * r2 + h2 * r1 + h3 * r0 + h4 * s4;
        let mut d4 = h0 * r4 + h1 * r3 + h2 * r2 + h3 * r1 + h4 * r0;
        d1 += d0 >> 26;
        d2 += d1 >> 26;
        d3 += d2 >> 26;
        d4 += d3 >> 26;
        h[0] = (d0 & MASK26) + (d4 >> 26) * 5;
        h[1] = (d1 & MASK26) + (h[0] >> 26);
        h[0] &= MASK26;
        h[2] = d2 & MASK26;
        h[3] = d3 & MASK26;
        h[4] = d4 & MASK26;
    }

    /// Authenticates `data`; a trailing partial block is padded, so call this once per message.
    fn update(&mut self, data: &[u8]) {
        let mut chunks = data.chunks_exact(16);
        for c in &mut chunks {
            let mut b = [0u8; 16];
            b.copy_from_slice(c);
            self.block(&b, 1 << 24);
        }
        let rest = chunks.remainder();
        if !rest.is_empty() {
            let mut b = [0u8; 16];
            b[..rest.len()].copy_from_slice(rest);
            b[rest.len()] = 1;
            self.block(&b, 0);
        }
    }

    fn finalize(self) -> [u8; 16] {
        let mut h = self.h;
        // Full carry.
        for i in 1..5 {
            h[i] += h[i - 1] >> 26;
            h[i - 1] &= MASK26;
        }
        h[0] += (h[4] >> 26) * 5;
        h[4] &= MASK26;
        h[1] += h[0] >> 26;
        h[0] &= MASK26;
        // g = h + 5 - 2^130; select g if it did not underflow.
        let mut g = [0u64; 5];
        g[0] = h[0] + 5;
        for i in 1..5 {
            g[i] = h[i] + (g[i - 1] >> 26);
            g[i - 1] &= MASK26;
        }
        let underflow = (g[4] >> 26) ^ 1; // 1 when h + 5 < 2^130
        g[4] &= MASK26;
        let keep_h = underflow.wrapping_neg(); // all ones when h must be kept
        for i in 0..5 {
            h[i] = (h[i] & keep_h) | (g[i] & !keep_h);
        }
        let words = [
            (h[0] | (h[1] << 26)) & 0xffff_ffff,
            ((h[1] >> 6) | (h[2] << 20)) & 0xffff_ffff,
            ((h[2] >> 12) | (h[3] << 14)) & 0xffff_ffff,
            ((h[3] >> 18) | (h[4] << 8)) & 0xffff_ffff,
        ];
        let mut out = [0u8; 16];
        let mut carry = 0u64;
        for i in 0..4 {
            let f = words[i] + u64::from(self.pad[i]) + carry;
            out[4 * i..4 * i + 4].copy_from_slice(&(f as u32).to_le_bytes());
            carry = f >> 32;
        }
        out
    }
}

/// Poly1305 tag of `data` under the one-time `key`.
#[must_use]
pub fn poly1305(key: &[u8; 32], data: &[u8]) -> [u8; 16] {
    let mut p = Poly1305::new(key);
    p.update(data);
    p.finalize()
}

fn aead_tag(key: &[u8; KEY_LEN], nonce: &[u8; NONCE_LEN], aad: &[u8], ct: &[u8]) -> [u8; TAG_LEN] {
    let block0 = block(key, 0, nonce);
    let mut otk = [0u8; 32];
    otk.copy_from_slice(&block0[..32]);
    // Poly1305 treats a short final chunk specially, so the input is assembled first and
    // authenticated in one pass.
    let padded = |n: usize| n.div_ceil(16) * 16;
    let mut mac_data = Vec::with_capacity(padded(aad.len()) + padded(ct.len()) + 16);
    mac_data.extend_from_slice(aad);
    mac_data.resize(padded(aad.len()), 0);
    mac_data.extend_from_slice(ct);
    mac_data.resize(padded(aad.len()) + padded(ct.len()), 0);
    mac_data.extend_from_slice(&(aad.len() as u64).to_le_bytes());
    mac_data.extend_from_slice(&(ct.len() as u64).to_le_bytes());
    let mut p = Poly1305::new(&otk);
    p.update(&mac_data);
    otk.fill(0);
    p.finalize()
}

/// Encrypts `plaintext` and returns `ciphertext || tag`.
#[must_use]
pub fn seal(key: &[u8; KEY_LEN], nonce: &[u8; NONCE_LEN], aad: &[u8], plaintext: &[u8]) -> Vec<u8> {
    let mut out = plaintext.to_vec();
    chacha20_xor(key, nonce, 1, &mut out);
    let tag = aead_tag(key, nonce, aad, &out);
    out.extend_from_slice(&tag);
    out
}

/// Verifies and decrypts `ciphertext || tag`.
pub fn open(
    key: &[u8; KEY_LEN],
    nonce: &[u8; NONCE_LEN],
    aad: &[u8],
    sealed: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    let split = sealed
        .len()
        .checked_sub(TAG_LEN)
        .ok_or(CryptoError::AuthenticationFailed)?;
    let (ct, tag) = sealed.split_at(split);
    if !crate::ct_eq(&aead_tag(key, nonce, aad, ct), tag) {
        return Err(CryptoError::AuthenticationFailed);
    }
    let mut out = ct.to_vec();
    chacha20_xor(key, nonce, 1, &mut out);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{hex, unhex};

    #[test]
    fn poly1305_rfc8439() {
        let key: [u8; 32] =
            unhex("85d6be7857556d337f4452fe42d506a80103808afb0db2fd4abff6af4149f51b")
                .try_into()
                .unwrap();
        assert_eq!(
            hex(&poly1305(&key, b"Cryptographic Forum Research Group")),
            "a8061dc1305136c6c22b8baf0c0127a9"
        );
    }

    #[test]
    fn aead_rfc8439_section_2_8_2() {
        let key: [u8; 32] = (0x80..=0x9f).collect::<Vec<u8>>().try_into().unwrap();
        let nonce: [u8; 12] = unhex("070000004041424344454647").try_into().unwrap();
        let aad = unhex("50515253c0c1c2c3c4c5c6c7");
        let pt = b"Ladies and Gentlemen of the class of '99: If I could offer you only one tip for the future, sunscreen would be it.";
        let sealed = seal(&key, &nonce, &aad, pt);
        let (ct, tag) = sealed.split_at(pt.len());
        assert_eq!(hex(&ct[..16]), "d31a8d34648e60db7b86afbc53ef7ec2");
        assert_eq!(hex(tag), "1ae10b594f09e26a7e902ecbd0600691");
        assert_eq!(open(&key, &nonce, &aad, &sealed).unwrap(), pt);
    }

    #[test]
    fn tampering_is_detected() {
        let key = [7u8; 32];
        let nonce = [1u8; 12];
        let sealed = seal(&key, &nonce, b"hdr", b"secret");
        for i in 0..sealed.len() {
            let mut bad = sealed.clone();
            bad[i] ^= 1;
            assert_eq!(
                open(&key, &nonce, b"hdr", &bad),
                Err(CryptoError::AuthenticationFailed)
            );
        }
        assert!(open(&key, &nonce, b"other", &sealed).is_err());
        assert!(open(&key, &nonce, b"", &[0; 15]).is_err());
        assert_eq!(
            open(&key, &nonce, b"", &seal(&key, &nonce, b"", b"")).unwrap(),
            b""
        );
    }
}
