//! The hash every fingerprint is: SipHash-1-3 keyed with zeros, over bytes Freshet
//! spells itself.
//!
//! A fingerprint is written to `state.json` by one Freshet and read by another, built
//! by another compiler, perhaps for another target (the browser's planner is
//! `wasm32`). So no part of it can be the standard library's to change: Rust leaves
//! both the algorithm of `std`'s `DefaultHasher` and what its own types' `Hash` impls
//! feed a hasher unspecified from one release to the next. This is the algorithm
//! `DefaultHasher` ran when the formats were frozen, written out, and the bytes each
//! value contributes are spelled below. [`FingerprintHasher`] deliberately does not
//! implement [`std::hash::Hasher`]: a value reaches it only through a method that
//! says which bytes it is, so no `.hash()` call can bring a standard-library
//! encoding back in.
//!
//! The encoding, which with the algorithm is the whole contract:
//!
//! * [`write_str`](FingerprintHasher::write_str): the string's UTF-8 bytes, then
//!   `0xff`, a byte UTF-8 never holds, so no two strings in a row can be read as
//!   another two;
//! * [`write_u8`](FingerprintHasher::write_u8),
//!   [`write_u64`](FingerprintHasher::write_u64): the integer's bytes,
//!   little-endian, at its stated width — never a `usize`, whose width is the
//!   target's;
//! * [`write_bytes`](FingerprintHasher::write_bytes): the bytes as they are, with
//!   nothing after them.
//!
//! The stream is hashed as one sequence of bytes, so how it is split across calls
//! never matters.

/// SipHash-1-3, keyed with `k0 = k1 = 0`, over a byte stream: see the
/// [module docs](self).
#[derive(Clone, Debug)]
pub struct FingerprintHasher {
    v0: u64,
    v1: u64,
    v2: u64,
    v3: u64,
    /// Bytes not yet a whole word, the first in the lowest byte.
    tail: u64,
    /// How many bytes `tail` holds, 0 to 7.
    ntail: usize,
    /// How many bytes have been written; its low byte goes into the last block.
    length: u64,
}

impl Default for FingerprintHasher {
    fn default() -> Self {
        Self::new()
    }
}

impl FingerprintHasher {
    /// A hasher that has hashed nothing yet.
    pub fn new() -> Self {
        // SipHash's initial state with both keys zero: the constants as they are.
        Self {
            v0: 0x736f_6d65_7073_6575,
            v1: 0x646f_7261_6e64_6f6d,
            v2: 0x6c79_6765_6e65_7261,
            v3: 0x7465_6462_7974_6573,
            tail: 0,
            ntail: 0,
            length: 0,
        }
    }

    /// `bytes`, as they are.
    pub fn write_bytes(&mut self, bytes: &[u8]) {
        self.length = self.length.wrapping_add(bytes.len() as u64);
        let mut rest = bytes;
        if self.ntail != 0 {
            let fill = (8 - self.ntail).min(rest.len());
            for (i, b) in rest[..fill].iter().enumerate() {
                self.tail |= u64::from(*b) << (8 * (self.ntail + i));
            }
            self.ntail += fill;
            rest = &rest[fill..];
            if self.ntail < 8 {
                return;
            }
            let word = self.tail;
            self.compress(word);
            self.tail = 0;
            self.ntail = 0;
        }
        let (words, remainder) = rest.as_chunks::<8>();
        for word in words {
            self.compress(u64::from_le_bytes(*word));
        }
        for (i, b) in remainder.iter().enumerate() {
            self.tail |= u64::from(*b) << (8 * i);
        }
        self.ntail = remainder.len();
    }

    /// `s`'s UTF-8 bytes, then `0xff`.
    pub fn write_str(&mut self, s: &str) {
        self.write_bytes(s.as_bytes());
        self.write_u8(0xff);
    }

    /// `n`, one byte.
    pub fn write_u8(&mut self, n: u8) {
        self.write_bytes(&[n]);
    }

    /// `n`'s eight bytes, little-endian.
    pub fn write_u64(&mut self, n: u64) {
        self.write_bytes(&n.to_le_bytes());
    }

    /// The hash of everything written so far. Writing may go on after it.
    pub fn finish(&self) -> u64 {
        let mut s = self.clone();
        let last = ((self.length & 0xff) << 56) | self.tail;
        s.v3 ^= last;
        s.round();
        s.v0 ^= last;
        s.v2 ^= 0xff;
        s.round();
        s.round();
        s.round();
        s.v0 ^ s.v1 ^ s.v2 ^ s.v3
    }

    /// One word through the one compression round SipHash-1-3 gives it.
    fn compress(&mut self, m: u64) {
        self.v3 ^= m;
        self.round();
        self.v0 ^= m;
    }

    fn round(&mut self) {
        self.v0 = self.v0.wrapping_add(self.v1);
        self.v1 = self.v1.rotate_left(13);
        self.v1 ^= self.v0;
        self.v0 = self.v0.rotate_left(32);
        self.v2 = self.v2.wrapping_add(self.v3);
        self.v3 = self.v3.rotate_left(16);
        self.v3 ^= self.v2;
        self.v0 = self.v0.wrapping_add(self.v3);
        self.v3 = self.v3.rotate_left(21);
        self.v3 ^= self.v0;
        self.v2 = self.v2.wrapping_add(self.v1);
        self.v1 = self.v1.rotate_left(17);
        self.v1 ^= self.v2;
        self.v2 = self.v2.rotate_left(32);
    }
}

#[cfg(test)]
mod tests {
    use super::FingerprintHasher;

    fn hash(bytes: &[u8]) -> u64 {
        let mut h = FingerprintHasher::new();
        h.write_bytes(bytes);
        h.finish()
    }

    /// SipHash-1-3 with zero keys over the bytes `0, 1, …, n-1`, from an implementation
    /// that is not this one (the `siphasher` crate), at every length the tail handling
    /// has a case for.
    #[test]
    fn it_is_siphash_1_3_with_zero_keys() {
        let input: Vec<u8> = (0..64).collect();
        for (n, want) in [
            (0, 0xd1fb_a762_150c_532c_u64),
            (1, 0x68a9_1412_8e01_e473),
            (7, 0x2f09_8ab0_c751_325a),
            (8, 0xead4_11e6_7ebe_2eea),
            (9, 0x7592_7f9d_9512_4362),
            (15, 0xf30e_b725_bb91_c9ea),
            (16, 0x8972_1884_33a5_c5b7),
            (17, 0x4883_c49a_2c00_9c1d),
            (63, 0x385d_3e39_e5f3_7359),
            (64, 0x75e0_5fd5_bbc8_70c6),
        ] {
            assert_eq!(hash(&input[..n]), want, "{n} bytes");
        }
    }

    #[test]
    fn how_the_stream_is_split_never_matters() {
        let input: Vec<u8> = (0..64).collect();
        for cut in 0..=input.len() {
            for second in cut..=input.len() {
                let mut h = FingerprintHasher::new();
                h.write_bytes(&input[..cut]);
                h.write_bytes(&input[cut..second]);
                h.write_bytes(&input[second..]);
                assert_eq!(h.finish(), hash(&input), "split at {cut} and {second}");
            }
        }
    }

    #[test]
    fn each_value_is_the_bytes_the_docs_name() {
        let mut h = FingerprintHasher::new();
        h.write_str("ab");
        h.write_u8(7);
        h.write_u64(0x0102_0304_0506_0708);
        assert_eq!(
            h.finish(),
            hash(&[b'a', b'b', 0xff, 7, 8, 7, 6, 5, 4, 3, 2, 1])
        );
    }

    #[test]
    fn finishing_does_not_end_the_stream() {
        let mut h = FingerprintHasher::new();
        h.write_bytes(b"first");
        let _ = h.finish();
        h.write_bytes(b" second");
        assert_eq!(h.finish(), hash(b"first second"));
    }
}
