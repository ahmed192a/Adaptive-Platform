//! AES (FIPS 197) with GCM, CTR and CBC modes.
//!
//! The S-box is computed with a constant-time inversion in GF(2^8) instead of a lookup table, and
//! GHASH uses a bitwise multiplication with masks, so neither depends on secret-dependent memory
//! accesses or branches. The price is speed: tens of microseconds per block, which suits keys,
//! configuration and messages rather than bulk data.

#![allow(clippy::indexing_slicing)] // fixed-size state arrays indexed by bounded counters
#![allow(clippy::cast_possible_truncation)] // byte extraction from words

use crate::CryptoError;

fn gf_mul(mut a: u8, mut b: u8) -> u8 {
    let mut p = 0u8;
    for _ in 0..8 {
        p ^= a & 0u8.wrapping_sub(b & 1);
        let hi = a >> 7;
        a = (a << 1) ^ (0x1b & 0u8.wrapping_sub(hi));
        b >>= 1;
    }
    p
}

/// x^254, the multiplicative inverse in GF(2^8) (0 maps to 0).
fn gf_inv(x: u8) -> u8 {
    let x2 = gf_mul(x, x);
    let x3 = gf_mul(x2, x);
    let x6 = gf_mul(x3, x3);
    let x12 = gf_mul(x6, x6);
    let x15 = gf_mul(x12, x3);
    let x30 = gf_mul(x15, x15);
    let x60 = gf_mul(x30, x30);
    let x120 = gf_mul(x60, x60);
    let x240 = gf_mul(x120, x120);
    let x252 = gf_mul(x240, x12);
    gf_mul(x252, x2)
}

fn sbox(x: u8) -> u8 {
    let b = gf_inv(x);
    b ^ b.rotate_left(1) ^ b.rotate_left(2) ^ b.rotate_left(3) ^ b.rotate_left(4) ^ 0x63
}

fn inv_sbox(y: u8) -> u8 {
    gf_inv(y.rotate_left(1) ^ y.rotate_left(3) ^ y.rotate_left(6) ^ 0x05)
}

fn xtime(a: u8) -> u8 {
    (a << 1) ^ (0x1b & 0u8.wrapping_sub(a >> 7))
}

/// An expanded AES key (128, 192 or 256 bits).
#[derive(Clone)]
pub struct Aes {
    round_keys: Vec<[u8; 16]>,
}

impl std::fmt::Debug for Aes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Aes{}", (self.round_keys.len() - 7) * 32)
    }
}

impl Drop for Aes {
    fn drop(&mut self) {
        for k in &mut self.round_keys {
            crate::zeroize(k);
        }
    }
}

impl Aes {
    /// Expands a 16, 24 or 32-byte key.
    pub fn new(key: &[u8]) -> Result<Self, CryptoError> {
        let nk = match key.len() {
            16 | 24 | 32 => key.len() / 4,
            _ => return Err(CryptoError::InvalidKey),
        };
        let rounds = nk + 6;
        let total = 4 * (rounds + 1);
        let mut w: Vec<[u8; 4]> = key
            .chunks_exact(4)
            .map(|c| [c[0], c[1], c[2], c[3]])
            .collect();
        let mut rcon = 1u8;
        for i in nk..total {
            let mut t = w[i - 1];
            if i % nk == 0 {
                t = [sbox(t[1]) ^ rcon, sbox(t[2]), sbox(t[3]), sbox(t[0])];
                rcon = xtime(rcon);
            } else if nk > 6 && i % nk == 4 {
                t = t.map(sbox);
            }
            let prev = w[i - nk];
            w.push([
                prev[0] ^ t[0],
                prev[1] ^ t[1],
                prev[2] ^ t[2],
                prev[3] ^ t[3],
            ]);
        }
        let round_keys = w
            .chunks_exact(4)
            .map(|c| {
                let mut k = [0u8; 16];
                for (j, word) in c.iter().enumerate() {
                    k[4 * j..4 * j + 4].copy_from_slice(word);
                }
                k
            })
            .collect();
        crate::zeroize(w.as_flattened_mut());
        Ok(Self { round_keys })
    }

    fn rounds(&self) -> usize {
        self.round_keys.len() - 1
    }

    fn add_round_key(s: &mut [u8; 16], k: &[u8; 16]) {
        for (a, b) in s.iter_mut().zip(k) {
            *a ^= b;
        }
    }

    fn shift_rows(s: &mut [u8; 16]) {
        let t = *s;
        for c in 0..4 {
            for r in 0..4 {
                s[4 * c + r] = t[4 * ((c + r) % 4) + r];
            }
        }
    }

    fn inv_shift_rows(s: &mut [u8; 16]) {
        let t = *s;
        for c in 0..4 {
            for r in 0..4 {
                s[4 * ((c + r) % 4) + r] = t[4 * c + r];
            }
        }
    }

    fn mix_columns(s: &mut [u8; 16]) {
        for c in s.chunks_exact_mut(4) {
            let (a0, a1, a2, a3) = (c[0], c[1], c[2], c[3]);
            let all = a0 ^ a1 ^ a2 ^ a3;
            c[0] ^= all ^ xtime(a0 ^ a1);
            c[1] ^= all ^ xtime(a1 ^ a2);
            c[2] ^= all ^ xtime(a2 ^ a3);
            c[3] ^= all ^ xtime(a3 ^ a0);
        }
    }

    fn inv_mix_columns(s: &mut [u8; 16]) {
        for c in s.chunks_exact_mut(4) {
            let a = [c[0], c[1], c[2], c[3]];
            for r in 0..4 {
                c[r] = gf_mul(a[r], 14)
                    ^ gf_mul(a[(r + 1) % 4], 11)
                    ^ gf_mul(a[(r + 2) % 4], 13)
                    ^ gf_mul(a[(r + 3) % 4], 9);
            }
        }
    }

    /// Encrypts one block in place.
    pub fn encrypt_block(&self, block: &mut [u8; 16]) {
        let n = self.rounds();
        Self::add_round_key(block, &self.round_keys[0]);
        for (round, key) in self.round_keys.iter().enumerate().take(n + 1).skip(1) {
            for b in block.iter_mut() {
                *b = sbox(*b);
            }
            Self::shift_rows(block);
            if round != n {
                Self::mix_columns(block);
            }
            Self::add_round_key(block, key);
        }
    }

    /// Decrypts one block in place.
    pub fn decrypt_block(&self, block: &mut [u8; 16]) {
        let n = self.rounds();
        Self::add_round_key(block, &self.round_keys[n]);
        for round in (0..n).rev() {
            Self::inv_shift_rows(block);
            for b in block.iter_mut() {
                *b = inv_sbox(*b);
            }
            Self::add_round_key(block, &self.round_keys[round]);
            if round != 0 {
                Self::inv_mix_columns(block);
            }
        }
    }
}

fn inc32(counter: &mut [u8; 16]) {
    let mut c = [0u8; 4];
    c.copy_from_slice(&counter[12..]);
    counter[12..].copy_from_slice(&u32::from_be_bytes(c).wrapping_add(1).to_be_bytes());
}

/// CTR mode: XORs the keystream that starts at counter block `iv` (incremented in its last 32
/// bits) into `data`.
pub fn ctr_xor(aes: &Aes, iv: &[u8; 16], data: &mut [u8]) {
    let mut counter = *iv;
    for chunk in data.chunks_mut(16) {
        let mut ks = counter;
        aes.encrypt_block(&mut ks);
        for (d, k) in chunk.iter_mut().zip(ks) {
            *d ^= k;
        }
        inc32(&mut counter);
    }
}

/// CBC mode with PKCS#7 padding.
#[must_use]
pub fn cbc_encrypt(aes: &Aes, iv: &[u8; 16], plaintext: &[u8]) -> Vec<u8> {
    let pad = 16 - plaintext.len() % 16;
    let mut data = plaintext.to_vec();
    data.resize(plaintext.len() + pad, u8::try_from(pad).unwrap_or(16));
    let mut prev = *iv;
    for chunk in data.chunks_exact_mut(16) {
        let mut b = [0u8; 16];
        for i in 0..16 {
            b[i] = chunk[i] ^ prev[i];
        }
        aes.encrypt_block(&mut b);
        chunk.copy_from_slice(&b);
        prev = b;
    }
    data
}

/// Decrypts CBC with PKCS#7 padding. Unauthenticated: combine with a MAC (or use GCM) so padding
/// errors cannot be used as an oracle.
pub fn cbc_decrypt(aes: &Aes, iv: &[u8; 16], ciphertext: &[u8]) -> Result<Vec<u8>, CryptoError> {
    if ciphertext.is_empty() || ciphertext.len() % 16 != 0 {
        return Err(CryptoError::InvalidArgument(
            "CBC ciphertext must be whole blocks",
        ));
    }
    let mut out = Vec::with_capacity(ciphertext.len());
    let mut prev = *iv;
    for chunk in ciphertext.chunks_exact(16) {
        let mut b = [0u8; 16];
        b.copy_from_slice(chunk);
        let saved = b;
        aes.decrypt_block(&mut b);
        for i in 0..16 {
            b[i] ^= prev[i];
        }
        out.extend_from_slice(&b);
        prev = saved;
    }
    let pad = usize::from(*out.last().unwrap_or(&0));
    let valid = (1..=16).contains(&pad)
        && out[out.len() - pad..]
            .iter()
            .all(|&p| usize::from(p) == pad);
    if !valid {
        return Err(CryptoError::AuthenticationFailed);
    }
    out.truncate(out.len() - pad);
    Ok(out)
}

fn gf128_mul(x: u128, y: u128) -> u128 {
    let mut z = 0u128;
    let mut v = y;
    for i in 0..128 {
        let bit = (x >> (127 - i)) & 1;
        z ^= v & 0u128.wrapping_sub(bit);
        let lsb = v & 1;
        v = (v >> 1) ^ ((0xE1u128 << 120) & 0u128.wrapping_sub(lsb));
    }
    z
}

fn ghash(h: u128, aad: &[u8], ct: &[u8]) -> u128 {
    let mut y = 0u128;
    for part in [aad, ct] {
        for chunk in part.chunks(16) {
            let mut b = [0u8; 16];
            b[..chunk.len()].copy_from_slice(chunk);
            y = gf128_mul(y ^ u128::from_be_bytes(b), h);
        }
    }
    let lens = (u128::from(aad.len() as u64 * 8) << 64) | u128::from(ct.len() as u64 * 8);
    gf128_mul(y ^ lens, h)
}

fn gcm_parts(aes: &Aes, nonce: &[u8; 12]) -> (u128, [u8; 16]) {
    let mut h = [0u8; 16];
    aes.encrypt_block(&mut h);
    let mut j0 = [0u8; 16];
    j0[..12].copy_from_slice(nonce);
    j0[15] = 1;
    (u128::from_be_bytes(h), j0)
}

fn gcm_tag(aes: &Aes, h: u128, j0: &[u8; 16], aad: &[u8], ct: &[u8]) -> [u8; 16] {
    let mut ek = *j0;
    aes.encrypt_block(&mut ek);
    (ghash(h, aad, ct) ^ u128::from_be_bytes(ek)).to_be_bytes()
}

/// AES-GCM with a 96-bit nonce; returns `ciphertext || tag`.
pub fn gcm_seal(
    key: &[u8],
    nonce: &[u8; 12],
    aad: &[u8],
    plaintext: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    let aes = Aes::new(key)?;
    let (h, j0) = gcm_parts(&aes, nonce);
    let mut ctr = j0;
    inc32(&mut ctr);
    let mut out = plaintext.to_vec();
    ctr_xor(&aes, &ctr, &mut out);
    let tag = gcm_tag(&aes, h, &j0, aad, &out);
    out.extend_from_slice(&tag);
    Ok(out)
}

/// Verifies and decrypts `ciphertext || tag`.
pub fn gcm_open(
    key: &[u8],
    nonce: &[u8; 12],
    aad: &[u8],
    sealed: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    let aes = Aes::new(key)?;
    let split = sealed
        .len()
        .checked_sub(16)
        .ok_or(CryptoError::AuthenticationFailed)?;
    let (ct, tag) = sealed.split_at(split);
    let (h, j0) = gcm_parts(&aes, nonce);
    if !crate::ct_eq(&gcm_tag(&aes, h, &j0, aad, ct), tag) {
        return Err(CryptoError::AuthenticationFailed);
    }
    let mut ctr = j0;
    inc32(&mut ctr);
    let mut out = ct.to_vec();
    ctr_xor(&aes, &ctr, &mut out);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{hex, unhex};

    #[test]
    fn sbox_spot_values() {
        assert_eq!(
            (sbox(0x00), sbox(0x01), sbox(0x53), sbox(0xff)),
            (0x63, 0x7c, 0xed, 0x16)
        );
        for x in 0..=255u8 {
            assert_eq!(inv_sbox(sbox(x)), x);
        }
    }

    #[test]
    fn fips197_appendix_c() {
        let pt: [u8; 16] = unhex("00112233445566778899aabbccddeeff")
            .try_into()
            .unwrap();
        for (key_len, ct) in [
            (16usize, "69c4e0d86a7b0430d8cdb78070b4c55a"),
            (24, "dda97ca4864cdfe06eaf70a0ec0d7191"),
            (32, "8ea2b7ca516745bfeafc49904b496089"),
        ] {
            let key: Vec<u8> = (0u8..).take(key_len).collect();
            let aes = Aes::new(&key).unwrap();
            let mut b = pt;
            aes.encrypt_block(&mut b);
            assert_eq!(hex(&b), ct);
            aes.decrypt_block(&mut b);
            assert_eq!(b, pt);
        }
        assert!(Aes::new(&[0; 15]).is_err());
    }

    #[test]
    fn gcm_nist_test_cases_1_and_2() {
        let key = [0u8; 16];
        let nonce = [0u8; 12];
        assert_eq!(
            hex(&gcm_seal(&key, &nonce, b"", b"").unwrap()),
            "58e2fccefa7e3061367f1d57a4e7455a"
        );
        let sealed = gcm_seal(&key, &nonce, b"", &[0; 16]).unwrap();
        assert_eq!(
            hex(&sealed),
            "0388dace60b6a392f328c2b971b2fe78ab6e47d42cec13bdf53a67b21257bddf"
        );
        assert_eq!(gcm_open(&key, &nonce, b"", &sealed).unwrap(), [0; 16]);
        let mut bad = sealed;
        bad[3] ^= 1;
        assert_eq!(
            gcm_open(&key, &nonce, b"", &bad),
            Err(CryptoError::AuthenticationFailed)
        );
    }

    #[test]
    fn cbc_padding_and_errors() {
        let aes = Aes::new(&[9; 32]).unwrap();
        for len in [0, 1, 15, 16, 17, 40] {
            let pt: Vec<u8> = (0..len).map(|i| i as u8).collect();
            let ct = cbc_encrypt(&aes, &[3; 16], &pt);
            assert_eq!(ct.len(), (len / 16 + 1) * 16);
            assert_eq!(cbc_decrypt(&aes, &[3; 16], &ct).unwrap(), pt);
        }
        assert!(cbc_decrypt(&aes, &[3; 16], &[0; 15]).is_err());
        let mut ct = cbc_encrypt(&aes, &[3; 16], b"x");
        ct[15] ^= 0x55;
        assert!(cbc_decrypt(&aes, &[3; 16], &ct).is_err());
    }
}
