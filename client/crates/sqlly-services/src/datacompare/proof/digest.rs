//! Row digests, range checksums and the order-free comparison of two sides.
//!
//! Servers sort text differently, so nothing here depends on the order rows
//! arrive in. Each row becomes a key digest and a row digest; both sides are
//! sorted by digest locally (on disk past a limit) and merged.

use sha2::{Digest as _, Sha256};

use super::canon::Canonical;

/// Half of a SHA-256, which is what the servers' hashes are cut to as well.
pub type Hash = [u8; 16];

fn sha(bytes: &[u8]) -> Hash {
    Sha256::digest(bytes)[..16].try_into().expect("16 of 32")
}

const HEX: &[u8; 16] = b"0123456789abcdef";

/// Digest of a row: SHA-256 over the fixed-width hex digest of each column,
/// with NULL as 32 dashes. Fixed width means `("ab","c")` and `("a","bc")`
/// can never look alike.
pub fn row_digest<'a>(values: impl IntoIterator<Item = &'a Canonical>) -> Hash {
    let mut outer = Sha256::new();
    for value in values {
        let mut part = [b'-'; 32];
        if let Some(bytes) = value {
            for (i, byte) in sha(bytes).iter().enumerate() {
                part[i * 2] = HEX[usize::from(byte >> 4)];
                part[i * 2 + 1] = HEX[usize::from(byte & 15)];
            }
        }
        outer.update(part);
    }
    outer.finalize()[..16].try_into().expect("16 of 32")
}

/// Digest of one canonical text, as the server probe returns it.
pub fn text_digest_hex(text: &str) -> String {
    super::canon::hex(&sha(text.as_bytes()))
}

/// Order-free checksum of a set of rows: the count, and the sum of each
/// 32-bit word of the row digests. Repeated rows add up, so a duplicate that
/// replaced another row is seen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub struct RangeChecksum {
    pub rows: u64,
    pub words: [u64; 4],
}

impl RangeChecksum {
    pub fn add(&mut self, row: &Hash) {
        self.rows += 1;
        for (sum, word) in self.words.iter_mut().zip(row.as_chunks::<4>().0) {
            // 2^32 rows of 2^32 fit; ranges are far smaller.
            *sum += u64::from(u32::from_be_bytes(*word));
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct RowMark {
    pub key: Hash,
    pub row: Hash,
}

#[cfg(not(target_arch = "wasm32"))]
const MARK_BYTES: usize = 32;

/// What the merge found for one key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyOutcome {
    /// The key is on the source only, this many rows.
    Missing(u64),
    /// The key is on the target only.
    Extra(u64),
    /// One row each side, with different values.
    Changed,
    /// A key that repeats: rows left over on each side after pairing equals.
    Repeated { missing: u64, extra: u64 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub struct DiffCounts {
    pub equal: u64,
    pub missing: u64,
    pub extra: u64,
    pub changed: u64,
    /// Rows, on either side, whose key is shared with another row there.
    pub repeated_keys: u64,
}

impl DiffCounts {
    pub fn differences(&self) -> u64 {
        self.missing + self.extra + self.changed
    }

    pub fn add(&mut self, other: &Self) {
        self.equal += other.equal;
        self.missing += other.missing;
        self.extra += other.extra;
        self.changed += other.changed;
        self.repeated_keys += other.repeated_keys;
    }
}

/// Collects marks in memory and writes sorted runs to one temporary file when
/// there are more than `limit`.
pub struct MarkStore {
    marks: Vec<RowMark>,
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    limit: usize,
    #[cfg(not(target_arch = "wasm32"))]
    spill: Option<Spill>,
    pub checksum: RangeChecksum,
}

#[cfg(not(target_arch = "wasm32"))]
struct Spill {
    file: std::fs::File,
    /// Start and length of each sorted run, in marks.
    runs: Vec<(u64, u64)>,
    written: u64,
}

impl MarkStore {
    pub fn new(limit: usize) -> Self {
        Self {
            marks: Vec::new(),
            limit: limit.max(1),
            #[cfg(not(target_arch = "wasm32"))]
            spill: None,
            checksum: RangeChecksum::default(),
        }
    }

    pub fn push(&mut self, mark: RowMark) -> std::io::Result<()> {
        self.checksum.add(&mark.row);
        self.marks.push(mark);
        #[cfg(not(target_arch = "wasm32"))]
        if self.marks.len() >= self.limit {
            self.write_run()?;
        }
        Ok(())
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn write_run(&mut self) -> std::io::Result<()> {
        use std::io::Write as _;
        if self.marks.is_empty() {
            return Ok(());
        }
        self.marks.sort_unstable();
        let spill = match &mut self.spill {
            Some(spill) => spill,
            None => self.spill.insert(Spill {
                // Unlinked at once: a crash leaves nothing behind.
                file: tempfile::tempfile()?,
                runs: Vec::new(),
                written: 0,
            }),
        };
        let mut writer = std::io::BufWriter::with_capacity(1 << 18, &spill.file);
        for mark in &self.marks {
            writer.write_all(&mark.key)?;
            writer.write_all(&mark.row)?;
        }
        writer.flush()?;
        drop(writer);
        spill.runs.push((spill.written, self.marks.len() as u64));
        spill.written += self.marks.len() as u64;
        self.marks.clear();
        Ok(())
    }

    /// Every mark in digest order.
    fn into_sorted(mut self) -> std::io::Result<Sorted> {
        #[cfg(not(target_arch = "wasm32"))]
        if self.spill.is_some() {
            self.write_run()?;
            return Sorted::from_spill(self.spill.take().expect("spilled"));
        }
        self.marks.sort_unstable();
        Ok(Sorted::Memory(self.marks.into_iter()))
    }
}

enum Sorted {
    Memory(std::vec::IntoIter<RowMark>),
    #[cfg(not(target_arch = "wasm32"))]
    Merge(Box<Merge>),
}

#[cfg(not(target_arch = "wasm32"))]
struct Merge {
    file: std::fs::File,
    runs: Vec<RunCursor>,
    heap: std::collections::BinaryHeap<std::cmp::Reverse<(RowMark, usize)>>,
}

#[cfg(not(target_arch = "wasm32"))]
struct RunCursor {
    /// Next mark to load, and how many the run still holds on disk.
    next: u64,
    left: u64,
    buffer: std::collections::VecDeque<RowMark>,
}

#[cfg(not(target_arch = "wasm32"))]
impl RunCursor {
    const BATCH: u64 = 2_048;

    fn pop(&mut self, file: &mut std::fs::File) -> std::io::Result<Option<RowMark>> {
        use std::io::{Read as _, Seek as _, SeekFrom};
        if self.buffer.is_empty() && self.left > 0 {
            let take = self.left.min(Self::BATCH);
            let mut bytes = vec![0; take as usize * MARK_BYTES];
            file.seek(SeekFrom::Start(self.next * MARK_BYTES as u64))?;
            file.read_exact(&mut bytes)?;
            self.buffer
                .extend(bytes.as_chunks::<MARK_BYTES>().0.iter().map(|b| RowMark {
                    key: b[..16].try_into().expect("16 bytes"),
                    row: b[16..].try_into().expect("16 bytes"),
                }));
            self.next += take;
            self.left -= take;
        }
        Ok(self.buffer.pop_front())
    }
}

impl Sorted {
    #[cfg(not(target_arch = "wasm32"))]
    fn from_spill(spill: Spill) -> std::io::Result<Self> {
        let mut merge = Merge {
            file: spill.file,
            runs: spill
                .runs
                .into_iter()
                .map(|(next, left)| RunCursor {
                    next,
                    left,
                    buffer: std::collections::VecDeque::new(),
                })
                .collect(),
            heap: std::collections::BinaryHeap::new(),
        };
        for i in 0..merge.runs.len() {
            if let Some(mark) = merge.runs[i].pop(&mut merge.file)? {
                merge.heap.push(std::cmp::Reverse((mark, i)));
            }
        }
        Ok(Self::Merge(Box::new(merge)))
    }

    fn next(&mut self) -> std::io::Result<Option<RowMark>> {
        match self {
            Self::Memory(marks) => Ok(marks.next()),
            #[cfg(not(target_arch = "wasm32"))]
            Self::Merge(merge) => {
                let Some(std::cmp::Reverse((mark, run))) = merge.heap.pop() else {
                    return Ok(None);
                };
                if let Some(next) = merge.runs[run].pop(&mut merge.file)? {
                    merge.heap.push(std::cmp::Reverse((next, run)));
                }
                Ok(Some(mark))
            }
        }
    }
}

/// One side's cursor, handing over one key at a time.
struct Side {
    sorted: Sorted,
    head: Option<RowMark>,
}

impl Side {
    fn new(store: MarkStore) -> std::io::Result<Self> {
        let mut sorted = store.into_sorted()?;
        let head = sorted.next()?;
        Ok(Self { sorted, head })
    }

    fn advance(&mut self) -> std::io::Result<()> {
        self.head = self.sorted.next()?;
        Ok(())
    }
}

/// Compare the two sides. `found` is called for every key that differs.
///
/// Rows with equal digests arrive in the same order on both sides, so the
/// walk holds one row per side however often a key repeats.
pub fn compare(
    source: MarkStore,
    target: MarkStore,
    mut found: impl FnMut(Hash, KeyOutcome),
) -> std::io::Result<DiffCounts> {
    let mut counts = DiffCounts::default();
    let (mut a, mut b) = (Side::new(source)?, Side::new(target)?);
    loop {
        let key = match (&a.head, &b.head) {
            (None, None) => return Ok(counts),
            (Some(x), None) | (None, Some(x)) => x.key,
            (Some(x), Some(y)) => x.key.min(y.key),
        };
        let (mut in_a, mut in_b, mut equal) = (0u64, 0u64, 0u64);
        loop {
            let x = a.head.filter(|m| m.key == key);
            let y = b.head.filter(|m| m.key == key);
            match (x, y) {
                (None, None) => break,
                (Some(x), Some(y)) if x.row == y.row => {
                    equal += 1;
                    a.advance()?;
                    b.advance()?;
                    in_a += 1;
                    in_b += 1;
                }
                (Some(x), Some(y)) if x.row < y.row => {
                    in_a += 1;
                    a.advance()?;
                }
                (Some(_), None) => {
                    in_a += 1;
                    a.advance()?;
                }
                _ => {
                    in_b += 1;
                    b.advance()?;
                }
            }
        }
        counts.equal += equal;
        if in_a > 1 {
            counts.repeated_keys += in_a;
        }
        if in_b > 1 {
            counts.repeated_keys += in_b;
        }
        let (missing, extra) = (in_a - equal, in_b - equal);
        let outcome = match (missing, extra) {
            (0, 0) => continue,
            (n, 0) if in_b == 0 => KeyOutcome::Missing(n),
            (0, n) if in_a == 0 => KeyOutcome::Extra(n),
            (1, 1) if in_a == 1 && in_b == 1 => KeyOutcome::Changed,
            (missing, extra) => KeyOutcome::Repeated { missing, extra },
        };
        match &outcome {
            KeyOutcome::Changed => counts.changed += 1,
            _ => {
                counts.missing += missing;
                counts.extra += extra;
            }
        }
        found(key, outcome);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::collections::BTreeMap;

    fn text(value: &str) -> Canonical {
        Some(value.as_bytes().to_vec())
    }

    fn store(rows: &[(u8, u8)], limit: usize) -> MarkStore {
        let mut store = MarkStore::new(limit);
        for (key, value) in rows {
            store
                .push(RowMark {
                    key: sha(&[*key]),
                    row: row_digest([&Some(vec![*key]), &Some(vec![*value])]),
                })
                .unwrap();
        }
        store
    }

    #[test]
    fn neighbouring_columns_cannot_run_together() {
        assert_ne!(
            row_digest([&text("ab"), &text("c")]),
            row_digest([&text("a"), &text("bc")])
        );
        assert_ne!(
            row_digest([&None, &text("")]),
            row_digest([&text(""), &None])
        );
        assert_ne!(row_digest([&None]), row_digest([&text(&"-".repeat(32))]));
    }

    /// The published SHA-256 of "abc", cut to 16 bytes: the same value every
    /// server's own function gives.
    #[test]
    fn the_hash_is_plain_sha_256() {
        assert_eq!(text_digest_hex("abc"), "ba7816bf8f01cfea414140de5dae2223");
    }

    #[test]
    fn repeated_rows_are_counted() {
        // Four copies on one side and two on the other: two are missing.
        let counts = compare(
            store(&[(1, 1); 4], 100),
            store(&[(1, 1); 2], 100),
            |_, outcome| {
                assert_eq!(
                    outcome,
                    KeyOutcome::Repeated {
                        missing: 2,
                        extra: 0
                    }
                )
            },
        )
        .unwrap();
        assert_eq!((counts.equal, counts.missing), (2, 2));
        // A duplicate in place of another row leaves the count right and the
        // content wrong.
        let a = store(&[(1, 1), (2, 2)], 9);
        let b = store(&[(1, 1), (1, 1)], 9);
        assert_eq!(a.checksum.rows, b.checksum.rows);
        assert_ne!(a.checksum, b.checksum);
        assert_eq!(compare(a, b, |_, _| {}).unwrap().differences(), 2);
    }

    /// The obvious in-memory answer, to check the merge against.
    fn expected(a: &[(u8, u8)], b: &[(u8, u8)]) -> DiffCounts {
        let mut keys: BTreeMap<u8, (Vec<u8>, Vec<u8>)> = BTreeMap::new();
        for (k, v) in a {
            keys.entry(*k).or_default().0.push(*v);
        }
        for (k, v) in b {
            keys.entry(*k).or_default().1.push(*v);
        }
        let mut out = DiffCounts::default();
        for (left, mut right) in keys.into_values() {
            let (n, m) = (left.len() as u64, right.len() as u64);
            let mut equal = 0;
            for v in &left {
                if let Some(at) = right.iter().position(|w| w == v) {
                    right.remove(at);
                    equal += 1;
                }
            }
            out.equal += equal;
            out.repeated_keys += if n > 1 { n } else { 0 } + if m > 1 { m } else { 0 };
            if n == 1 && m == 1 && equal == 0 {
                out.changed += 1;
            } else {
                out.missing += n - equal;
                out.extra += m - equal;
            }
        }
        out
    }

    proptest! {
        /// Same answer in memory and spilled, in any arrival order.
        #[test]
        fn merge_matches_the_plain_answer(
            a in prop::collection::vec((0u8..20, 0u8..3), 0..80),
            b in prop::collection::vec((0u8..20, 0u8..3), 0..80),
            limit in 1usize..12,
        ) {
            let want = expected(&a, &b);
            let mut reversed = b.clone();
            reversed.reverse();
            prop_assert_eq!(compare(store(&a, 1_000), store(&b, 1_000), |_, _| {}).unwrap(), want);
            prop_assert_eq!(compare(store(&a, limit), store(&reversed, limit), |_, _| {}).unwrap(), want);
        }

        /// The checksum agrees exactly when the rows do.
        #[test]
        fn checksums_see_every_difference(
            a in prop::collection::vec((0u8..6, 0u8..3), 0..12),
            b in prop::collection::vec((0u8..6, 0u8..3), 0..12),
        ) {
            let (mut x, mut y) = (a.clone(), b.clone());
            x.sort_unstable();
            y.sort_unstable();
            prop_assert_eq!(store(&a, 99).checksum == store(&b, 99).checksum, x == y);
        }
    }
}
