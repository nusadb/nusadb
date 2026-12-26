//! A cheap hasher for maps keyed by ids the engine hands out itself.
//!
//! The standard library's hasher (`SipHash` with a random key) is built for keys an attacker may
//! choose: without the key nobody can pick a set of keys that collide, so a map stays fast even
//! when its keys come from a client. Page ids, row ids and transaction ids never come from a
//! client. The page store allocates page ids from a counter and its free list, row ids and
//! transaction ids come from counters, and a table or index id is minted when it is created, so
//! nobody outside the engine can steer which values a map holds. The maps keyed by them sit on the
//! hottest paths: the page cache directory on every page read and write, the active transaction
//! set on every visibility check, the transaction table on every write. For them the collision
//! resistance buys nothing and its cost is paid on every lookup, so they use [`IdHasher`].
//!
//! A map whose keys a client can influence (names, index keys, prepared transaction ids, anything
//! derived from row data) keeps the standard hasher.
//!
//! The hash is multiply and rotate: each word written is added to the state, which is then
//! multiplied by an odd constant, and [`finish`](IdHasher::finish) rotates the result so that the
//! well-mixed high bits of the product reach the low bits a table picks its bucket from. Without
//! the rotation, ids sharing a power-of-two stride (page ids of a segment, say) would all have
//! the same low bits and crowd into a fraction of the buckets.

use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hasher};

/// The multiplier: odd, with its bits spread evenly, so every input bit moves many output bits.
const MULTIPLIER: u64 = 0xf135_7aea_2e62_a9c5;

/// Hashes engine-minted ids (see the module docs). Not for keys a client can choose.
#[derive(Debug, Default, Clone, Copy)]
pub struct IdHasher {
    hash: u64,
}

impl IdHasher {
    #[inline]
    const fn add(&mut self, word: u64) {
        self.hash = self.hash.wrapping_add(word).wrapping_mul(MULTIPLIER);
    }
}

impl Hasher for IdHasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for chunk in bytes.chunks(8) {
            let mut word = [0u8; 8];
            for (to, from) in word.iter_mut().zip(chunk) {
                *to = *from;
            }
            self.add(u64::from_le_bytes(word));
        }
    }

    #[inline]
    fn write_u8(&mut self, n: u8) {
        self.add(u64::from(n));
    }

    #[inline]
    fn write_u16(&mut self, n: u16) {
        self.add(u64::from(n));
    }

    #[inline]
    fn write_u32(&mut self, n: u32) {
        self.add(u64::from(n));
    }

    #[inline]
    fn write_u64(&mut self, n: u64) {
        self.add(n);
    }

    #[inline]
    fn write_usize(&mut self, n: usize) {
        self.add(n as u64);
    }

    #[inline]
    fn finish(&self) -> u64 {
        self.hash.rotate_left(26)
    }
}

/// Builds an [`IdHasher`] per lookup; stateless, so every map hashes alike.
pub type IdBuildHasher = BuildHasherDefault<IdHasher>;

/// A map keyed by engine-minted ids.
pub type IdMap<K, V> = HashMap<K, V, IdBuildHasher>;

/// A set of engine-minted ids.
pub type IdSet<K> = HashSet<K, IdBuildHasher>;

#[cfg(test)]
mod tests {
    use std::hash::BuildHasher;

    use super::*;

    fn hash(value: u64) -> u64 {
        IdBuildHasher::default().hash_one(value)
    }

    /// Ids with a common power-of-two stride spread over the low bits a table indexes by, as
    /// consecutive ids do: no bucket of a 1,024-bucket table gets much more than its share.
    #[test]
    fn strided_and_consecutive_ids_spread_over_the_low_bits() {
        for stride in [1_u64, 2, 8, 64, 4096, 1 << 20] {
            let mut buckets = vec![0_u32; 1024];
            for i in 0..65_536_u64 {
                buckets[(hash(i * stride) & 1023) as usize] += 1;
            }
            let max = buckets.iter().copied().max().unwrap();
            assert!(
                max < 64 * 2,
                "stride {stride}: a bucket got {max} of an expected 64"
            );
        }
    }

    /// Distinct ids hash apart, and a pair hashes differently from its swap.
    #[test]
    fn distinct_keys_hash_apart() {
        let mut seen = std::collections::HashSet::new();
        for i in 0..100_000_u64 {
            assert!(seen.insert(hash(i)), "collision at {i}");
        }
        let builder = IdBuildHasher::default();
        assert_ne!(
            builder.hash_one((1_u64, 2_u64)),
            builder.hash_one((2_u64, 1_u64))
        );
    }

    /// The maps behave as maps: what goes in comes out.
    #[test]
    fn maps_and_sets_round_trip() {
        let mut map: IdMap<u64, u64> = IdMap::default();
        let mut set: IdSet<(u64, u64)> = IdSet::default();
        for i in 0..10_000_u64 {
            map.insert(i * 8192, i);
            set.insert((i % 7, i));
        }
        for i in 0..10_000_u64 {
            assert_eq!(map.get(&(i * 8192)), Some(&i));
            assert!(set.contains(&(i % 7, i)));
        }
        assert_eq!(map.len(), 10_000);
        assert!(!set.contains(&(8, 1)));
    }
}
