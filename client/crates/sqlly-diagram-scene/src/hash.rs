//! Deterministic word-wise hashing for cache fingerprints.
//!
//! Everything the scene caches (spatial regions, edge routes, measured card
//! sizes) is validated against a hash of the content it was derived from. The
//! hasher is a fixed multiply-xor construction over 64-bit words with a final
//! avalanche — no `DefaultHasher` (whose per-process seed would make cache
//! hits nondeterministic), no dependency, and byte strings always write their
//! length so `"ab" + "c"` never collides with `"a" + "bc"`.

use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hasher as StdHasher};

use sqlly_diagram_geometry::{Fixed, Point, Rect};
use uuid::Uuid;

/// Fast deterministic hasher for internal lookup maps/sets whose iteration
/// order is never exposed. Eliminates SipHash overhead on `Uuid`-backed IDs
/// and `RouteKey`s.
#[derive(Default)]
pub(crate) struct FastHasher(u64);

impl StdHasher for FastHasher {
    #[inline]
    fn finish(&self) -> u64 {
        let mut h = self.0;
        h ^= h >> 33;
        h = h.wrapping_mul(0xff51_afd7_ed55_8ccd);
        h ^= h >> 33;
        h
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let (chunks, rem) = bytes.as_chunks::<8>();
        for &chunk in chunks {
            let word = u64::from_le_bytes(chunk);
            self.0 = (self.0.rotate_left(5) ^ word).wrapping_mul(0x517c_c1b7_2722_0a95);
        }
        for &b in rem {
            self.0 = (self.0.rotate_left(5) ^ u64::from(b)).wrapping_mul(0x517c_c1b7_2722_0a95);
        }
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.0 = (self.0.rotate_left(5) ^ i).wrapping_mul(0x517c_c1b7_2722_0a95);
    }

    #[inline]
    fn write_i64(&mut self, i: i64) {
        self.write_u64(i as u64);
    }

    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.write_u64(u64::from(i));
    }

    #[inline]
    fn write_u8(&mut self, i: u8) {
        self.write_u64(u64::from(i));
    }
}

pub(crate) type FastMap<K, V> = HashMap<K, V, BuildHasherDefault<FastHasher>>;
pub(crate) type FastSet<K> = HashSet<K, BuildHasherDefault<FastHasher>>;

/// Initial state; any odd constant far from zero works.
const SEED: u64 = 0x7c16_51c2_718e_0f3b;
/// Multiplier for the multiply-xor step.
const K: u64 = 0xf135_7aea_2e62_a9c5;

/// A streaming 64-bit hash. Cheap enough to run over a whole 500-entity
/// document every frame just to learn that nothing changed.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Hasher {
    state: u64,
}

impl Hasher {
    /// A fresh hasher.
    #[inline]
    pub(crate) fn new() -> Self {
        Hasher { state: SEED }
    }

    /// Mixes one word.
    #[inline]
    pub(crate) fn write_u64(&mut self, value: u64) {
        self.state = (self.state.rotate_left(5) ^ value).wrapping_mul(K);
    }

    /// Mixes a signed word.
    #[inline]
    pub(crate) fn write_i64(&mut self, value: i64) {
        self.write_u64(value as u64);
    }

    /// Mixes a small unsigned integer.
    #[inline]
    pub(crate) fn write_usize(&mut self, value: usize) {
        self.write_u64(value as u64);
    }

    /// Mixes a byte.
    #[inline]
    pub(crate) fn write_u8(&mut self, value: u8) {
        self.write_u64(u64::from(value));
    }

    /// Mixes a flag.
    #[inline]
    pub(crate) fn write_bool(&mut self, value: bool) {
        self.write_u8(u8::from(value));
    }

    /// Mixes both halves of a typed ID's UUID.
    #[inline]
    pub(crate) fn write_id(&mut self, id: &Uuid) {
        let bytes = id.as_bytes();
        self.write_u64(u64::from_le_bytes(bytes[0..8].try_into().expect("8 bytes")));
        self.write_u64(u64::from_le_bytes(
            bytes[8..16].try_into().expect("8 bytes"),
        ));
    }

    /// Mixes a byte string, padded to whole words and suffixed with its length.
    #[inline]
    pub(crate) fn write_bytes(&mut self, bytes: &[u8]) {
        let (chunks, rem) = bytes.as_chunks::<8>();
        for &chunk in chunks {
            self.write_u64(u64::from_le_bytes(chunk));
        }
        if !rem.is_empty() {
            let mut buffer = [0u8; 8];
            buffer[..rem.len()].copy_from_slice(rem);
            self.write_u64(u64::from_le_bytes(buffer));
        }
        self.write_usize(bytes.len());
    }

    /// Mixes a UTF-8 string.
    #[inline]
    pub(crate) fn write_str(&mut self, text: &str) {
        self.write_bytes(text.as_bytes());
    }

    /// Mixes a fixed-point coordinate.
    #[inline]
    pub(crate) fn write_fixed(&mut self, value: Fixed) {
        self.write_i64(value.raw());
    }

    /// Mixes a world point.
    #[inline]
    pub(crate) fn write_point(&mut self, point: Point) {
        self.write_fixed(point.x);
        self.write_fixed(point.y);
    }

    /// Mixes a world rect.
    #[inline]
    pub(crate) fn write_rect(&mut self, rect: Rect) {
        self.write_point(rect.origin);
        self.write_fixed(rect.size.w);
        self.write_fixed(rect.size.h);
    }

    /// The finalized 64-bit hash (fmix64 avalanche so low bits are usable).
    #[inline]
    pub(crate) fn finish(&self) -> u64 {
        let mut h = self.state;
        h ^= h >> 33;
        h = h.wrapping_mul(0xff51_afd7_ed55_8ccd);
        h ^= h >> 33;
        h = h.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
        h ^= h >> 33;
        h
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn length_suffix_keeps_concatenations_distinct() {
        let mut a = Hasher::new();
        a.write_str("ab");
        a.write_str("c");
        let mut b = Hasher::new();
        b.write_str("a");
        b.write_str("bc");
        assert_ne!(a.finish(), b.finish(), "word boundaries must not blur");
    }

    #[test]
    fn identical_input_hashes_identically_and_any_change_is_visible() {
        let mut a = Hasher::new();
        a.write_id(&Uuid::from_u128(7));
        a.write_point(Point::new(Fixed::from_raw(1), Fixed::from_raw(2)));
        let mut b = Hasher::new();
        b.write_id(&Uuid::from_u128(7));
        b.write_point(Point::new(Fixed::from_raw(1), Fixed::from_raw(2)));
        assert_eq!(a.finish(), b.finish());

        let mut c = Hasher::new();
        c.write_id(&Uuid::from_u128(7));
        c.write_point(Point::new(Fixed::from_raw(1), Fixed::from_raw(3)));
        assert_ne!(a.finish(), c.finish());
    }

    #[test]
    fn write_bytes_chunks_exact_matches_chunks() {
        let data: Vec<u8> = (0u8..32u8)
            .map(|i| i.wrapping_mul(37).wrapping_add(11))
            .collect();
        for len in 0..=data.len() {
            let slice = &data[..len];
            let mut fast = Hasher::new();
            fast.write_bytes(slice);

            let mut ref_h = Hasher::new();
            for word in slice.chunks(8) {
                let mut buffer = [0u8; 8];
                buffer[..word.len()].copy_from_slice(word);
                ref_h.write_u64(u64::from_le_bytes(buffer));
            }
            ref_h.write_usize(slice.len());
            assert_eq!(fast.finish(), ref_h.finish(), "mismatch at len={len}");
        }
    }
}
