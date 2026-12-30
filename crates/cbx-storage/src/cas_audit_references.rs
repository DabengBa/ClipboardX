const REF_BLOOM_WORDS: usize = 8_192; // Fixed 64 KiB bitset (524,288 bits) independent of DB row count.
const REF_BLOOM_BITS: usize = REF_BLOOM_WORDS * 64;

/// Copy ordinary CAS keys without allocating while the SQLite cursor is held.
pub(super) enum ReferenceKey {
    Digest([u8; 64]),
    Other(Box<str>),
}

impl ReferenceKey {
    pub(super) fn capture(value: &str) -> Self {
        match value.as_bytes().try_into() {
            Ok(digest) => Self::Digest(digest),
            Err(_) => Self::Other(value.into()),
        }
    }

    fn bytes(&self) -> &[u8] {
        match self {
            Self::Digest(digest) => digest,
            Self::Other(value) => value.as_bytes(),
        }
    }
}

/// Fixed-size O(1) memory Bloom filter accelerating live-reference checks without retaining an
/// unbounded in-memory `HashSet<String>` across 100k+ reference rows.
///
/// False negatives are impossible for hashes inserted during the completed cursor scan; rare false
/// positives are resolved deterministically against the indexed `GC_BLOB_REFERENCED_EXISTS_SQL`.
pub(super) struct FixedRefBloomFilter {
    words: Box<[u64; REF_BLOOM_WORDS]>,
}

impl FixedRefBloomFilter {
    pub(super) fn new() -> Self {
        Self {
            words: Box::new([0u64; REF_BLOOM_WORDS]),
        }
    }

    fn hashes(key: &[u8]) -> [usize; 3] {
        let mut h1: u64 = 0xcbf2_9ce4_8422_2325;
        let mut h2: u64 = 0x8422_2325_cbf2_9ce4;
        for &b in key {
            let lb = b.to_ascii_lowercase() as u64;
            h1 ^= lb;
            h1 = h1.wrapping_mul(0x0000_0100_0000_01b3);
            h2 = h2
                .wrapping_mul(0x9e37_79b9_7f4a_7c15)
                .wrapping_add(lb ^ 0x55);
        }
        let h3 = h1.wrapping_add(h2.rotate_left(17));
        [
            (h1 as usize) % REF_BLOOM_BITS,
            (h2 as usize) % REF_BLOOM_BITS,
            (h3 as usize) % REF_BLOOM_BITS,
        ]
    }

    pub(super) fn insert(&mut self, key: &ReferenceKey) {
        for bit in Self::hashes(key.bytes()) {
            self.words[bit >> 6] |= 1u64 << (bit & 63);
        }
    }

    pub(super) fn might_contain(&self, key: &str) -> bool {
        Self::hashes(key.as_bytes())
            .into_iter()
            .all(|bit| (self.words[bit >> 6] & (1u64 << (bit & 63))) != 0)
    }
}

#[cfg(test)]
mod tests {
    use super::{FixedRefBloomFilter, ReferenceKey};

    #[test]
    fn reference_batch_preserves_digest_and_nonstandard_key_bytes() {
        for key in [
            "Ab".repeat(32),
            "a".repeat(63),
            "B".repeat(65),
            "é".repeat(32),
            "π".repeat(128),
        ] {
            let captured = ReferenceKey::capture(&key);
            assert_eq!(matches!(captured, ReferenceKey::Digest(_)), key.len() == 64);
            assert_eq!(captured.bytes(), key.as_bytes());
            let mut filter = FixedRefBloomFilter::new();
            filter.insert(&captured);
            assert!(filter.might_contain(&key));
            assert!(filter.might_contain(&key.to_ascii_lowercase()));
        }
    }
}
