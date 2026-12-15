//! SHA-256 and SHA-512 (FIPS 180-4).

#![allow(clippy::indexing_slicing)] // fixed-size arrays indexed by bounded loop counters
#![allow(clippy::unreadable_literal)] // generated constant tables

const K256: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];
const H256: [u32; 8] = [
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
];
const K512: [u64; 80] = [
    0x428a2f98d728ae22,
    0x7137449123ef65cd,
    0xb5c0fbcfec4d3b2f,
    0xe9b5dba58189dbbc,
    0x3956c25bf348b538,
    0x59f111f1b605d019,
    0x923f82a4af194f9b,
    0xab1c5ed5da6d8118,
    0xd807aa98a3030242,
    0x12835b0145706fbe,
    0x243185be4ee4b28c,
    0x550c7dc3d5ffb4e2,
    0x72be5d74f27b896f,
    0x80deb1fe3b1696b1,
    0x9bdc06a725c71235,
    0xc19bf174cf692694,
    0xe49b69c19ef14ad2,
    0xefbe4786384f25e3,
    0x0fc19dc68b8cd5b5,
    0x240ca1cc77ac9c65,
    0x2de92c6f592b0275,
    0x4a7484aa6ea6e483,
    0x5cb0a9dcbd41fbd4,
    0x76f988da831153b5,
    0x983e5152ee66dfab,
    0xa831c66d2db43210,
    0xb00327c898fb213f,
    0xbf597fc7beef0ee4,
    0xc6e00bf33da88fc2,
    0xd5a79147930aa725,
    0x06ca6351e003826f,
    0x142929670a0e6e70,
    0x27b70a8546d22ffc,
    0x2e1b21385c26c926,
    0x4d2c6dfc5ac42aed,
    0x53380d139d95b3df,
    0x650a73548baf63de,
    0x766a0abb3c77b2a8,
    0x81c2c92e47edaee6,
    0x92722c851482353b,
    0xa2bfe8a14cf10364,
    0xa81a664bbc423001,
    0xc24b8b70d0f89791,
    0xc76c51a30654be30,
    0xd192e819d6ef5218,
    0xd69906245565a910,
    0xf40e35855771202a,
    0x106aa07032bbd1b8,
    0x19a4c116b8d2d0c8,
    0x1e376c085141ab53,
    0x2748774cdf8eeb99,
    0x34b0bcb5e19b48a8,
    0x391c0cb3c5c95a63,
    0x4ed8aa4ae3418acb,
    0x5b9cca4f7763e373,
    0x682e6ff3d6b2b8a3,
    0x748f82ee5defb2fc,
    0x78a5636f43172f60,
    0x84c87814a1f0ab72,
    0x8cc702081a6439ec,
    0x90befffa23631e28,
    0xa4506cebde82bde9,
    0xbef9a3f7b2c67915,
    0xc67178f2e372532b,
    0xca273eceea26619c,
    0xd186b8c721c0c207,
    0xeada7dd6cde0eb1e,
    0xf57d4f7fee6ed178,
    0x06f067aa72176fba,
    0x0a637dc5a2c898a6,
    0x113f9804bef90dae,
    0x1b710b35131c471b,
    0x28db77f523047d84,
    0x32caab7b40c72493,
    0x3c9ebe0a15c9bebc,
    0x431d67c49c100d4c,
    0x4cc5d4becb3e42b6,
    0x597f299cfc657e2a,
    0x5fcb6fab3ad6faec,
    0x6c44198c4a475817,
];
const H512: [u64; 8] = [
    0x6a09e667f3bcc908,
    0xbb67ae8584caa73b,
    0x3c6ef372fe94f82b,
    0xa54ff53a5f1d36f1,
    0x510e527fade682d1,
    0x9b05688c2b3e6c1f,
    0x1f83d9abfb41bd6b,
    0x5be0cd19137e2179,
];

macro_rules! sha2_impl {
    ($name:ident, $word:ty, $k:ident, $h:ident, $block:expr, $out:expr, $rounds:expr,
     $s0:expr, $s1:expr, $b0:expr, $b1:expr, $lenbytes:expr) => {
        /// Streaming hash state.
        #[derive(Clone)]
        pub struct $name {
            state: [$word; 8],
            buf: [u8; $block],
            buf_len: usize,
            total: u128,
        }

        impl Default for $name {
            fn default() -> Self {
                Self::new()
            }
        }

        impl std::fmt::Debug for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(stringify!($name))
            }
        }

        impl $name {
            /// Length of the digest in bytes.
            pub const OUTPUT_LEN: usize = $out;
            /// Length of a block in bytes.
            pub const BLOCK_LEN: usize = $block;

            /// A fresh hash state.
            #[must_use]
            pub fn new() -> Self {
                Self {
                    state: $h,
                    buf: [0; $block],
                    buf_len: 0,
                    total: 0,
                }
            }

            /// Hashes `data` in one call.
            #[must_use]
            pub fn digest(data: &[u8]) -> [u8; $out] {
                let mut h = Self::new();
                h.update(data);
                h.finalize()
            }

            /// Absorbs more input.
            pub fn update(&mut self, mut data: &[u8]) {
                self.total = self.total.wrapping_add(data.len() as u128);
                if self.buf_len > 0 {
                    let take = ($block - self.buf_len).min(data.len());
                    self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
                    self.buf_len += take;
                    data = &data[take..];
                    if self.buf_len == $block {
                        let block = self.buf;
                        self.compress(&block);
                        self.buf_len = 0;
                    }
                }
                let mut chunks = data.chunks_exact($block);
                for block in &mut chunks {
                    let mut b = [0u8; $block];
                    b.copy_from_slice(block);
                    self.compress(&b);
                }
                let rest = chunks.remainder();
                self.buf[..rest.len()].copy_from_slice(rest);
                self.buf_len += rest.len();
            }

            /// Pads, compresses the final block(s) and returns the digest.
            #[must_use]
            pub fn finalize(mut self) -> [u8; $out] {
                let bit_len = self.total.wrapping_mul(8);
                let mut pad = vec![0x80u8];
                let used = (self.buf_len + 1) % $block;
                let zeros = ($block + $block - $lenbytes - used) % $block;
                pad.resize(1 + zeros, 0);
                let len_be = bit_len.to_be_bytes();
                pad.extend_from_slice(&len_be[16 - $lenbytes..]);
                // `update` would count the padding into `total`; restore it afterwards.
                let total = self.total;
                self.update(&pad);
                self.total = total;
                debug_assert_eq!(self.buf_len, 0);
                let mut out = [0u8; $out];
                for (chunk, word) in out
                    .chunks_exact_mut(std::mem::size_of::<$word>())
                    .zip(self.state)
                {
                    chunk.copy_from_slice(&word.to_be_bytes());
                }
                out
            }

            fn compress(&mut self, block: &[u8; $block]) {
                const W: usize = std::mem::size_of::<$word>();
                let mut w = [0 as $word; $rounds];
                for (i, chunk) in block.chunks_exact(W).enumerate() {
                    let mut b = [0u8; W];
                    b.copy_from_slice(chunk);
                    w[i] = <$word>::from_be_bytes(b);
                }
                for i in 16..$rounds {
                    let s0 = w[i - 15].rotate_right($s0.0)
                        ^ w[i - 15].rotate_right($s0.1)
                        ^ (w[i - 15] >> $s0.2);
                    let s1 = w[i - 2].rotate_right($s1.0)
                        ^ w[i - 2].rotate_right($s1.1)
                        ^ (w[i - 2] >> $s1.2);
                    w[i] = w[i - 16]
                        .wrapping_add(s0)
                        .wrapping_add(w[i - 7])
                        .wrapping_add(s1);
                }
                let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
                for i in 0..$rounds {
                    let s1 = e.rotate_right($b1.0) ^ e.rotate_right($b1.1) ^ e.rotate_right($b1.2);
                    let ch = (e & f) ^ (!e & g);
                    let t1 = h
                        .wrapping_add(s1)
                        .wrapping_add(ch)
                        .wrapping_add($k[i])
                        .wrapping_add(w[i]);
                    let s0 = a.rotate_right($b0.0) ^ a.rotate_right($b0.1) ^ a.rotate_right($b0.2);
                    let maj = (a & b) ^ (a & c) ^ (b & c);
                    let t2 = s0.wrapping_add(maj);
                    h = g;
                    g = f;
                    f = e;
                    e = d.wrapping_add(t1);
                    d = c;
                    c = b;
                    b = a;
                    a = t1.wrapping_add(t2);
                }
                for (s, v) in self.state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
                    *s = s.wrapping_add(v);
                }
            }
        }
    };
}

sha2_impl!(
    Sha256,
    u32,
    K256,
    H256,
    64,
    32,
    64,
    (7, 18, 3),
    (17, 19, 10),
    (2, 13, 22),
    (6, 11, 25),
    8
);
sha2_impl!(
    Sha512,
    u64,
    K512,
    H512,
    128,
    64,
    80,
    (1, 8, 7),
    (19, 61, 6),
    (28, 34, 39),
    (14, 18, 41),
    16
);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hex;

    #[test]
    fn sha256_vectors() {
        assert_eq!(
            hex(&Sha256::digest(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex(&Sha256::digest(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn sha512_vectors() {
        assert_eq!(
            hex(&Sha512::digest(b"abc")),
            "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a\
             2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f"
        );
    }

    #[test]
    fn streaming_matches_one_shot_at_every_split() {
        let data: Vec<u8> = (0..300u32).map(|i| (i * 7).to_le_bytes()[0]).collect();
        for split in [0, 1, 55, 56, 63, 64, 65, 111, 112, 127, 128, 129, 299, 300] {
            let mut h = Sha256::new();
            h.update(&data[..split]);
            h.update(&data[split..]);
            assert_eq!(h.finalize(), Sha256::digest(&data), "sha256 split {split}");
            let mut h = Sha512::new();
            h.update(&data[..split]);
            h.update(&data[split..]);
            assert_eq!(h.finalize(), Sha512::digest(&data), "sha512 split {split}");
        }
    }
}
