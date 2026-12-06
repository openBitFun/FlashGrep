//! The shared vocabulary of a sharded base snapshot.
//!
//! The shards of a base snapshot overlap heavily, so storing the key table once
//! and per shard only what the shard actually posts to is smaller than storing
//! `8 + 4` bytes per key per shard. The shared part is the sorted key list; the
//! per-shard part is a presence bitmap over the *global* key positions, the rank
//! table that turns a position into an index into the shard's offsets, and the
//! shard's own offsets in global position order:
//!
//! ```text
//! vocab = header (280) + shard key counts (4 · S) + keys (8 · K_g)
//!       + Σ_j [ ceil(K_g / 8) bitmap + 4 · ceil(K_g / 512) ranks + 4 · K_j offsets ]
//! ```
//!
//! `postings_offset(shard, key)` is one bisection of the shared key list, one bit
//! test, one rank and one `u32` read; a key the shard does not post to stops at
//! the bit test. The file is named after its own bytes, so a publish never
//! rewrites a vocabulary a reader may still be mapping: the manifest names the
//! file, and a new vocabulary is a new file.

use std::{
    fs::{self, File},
    io::Write,
    path::Path,
    sync::Arc,
};

use memmap2::Mmap;

use crate::{
    index_engine::segment::{advise_mmap_random, term_dict_bucket_id, TermDictEntry},
    AppError, Result,
};

pub(crate) const VOCAB_MAGIC: &[u8; 8] = b"CGVOCAB1";
pub(crate) const VOCAB_VERSION: u32 = 1;
pub(crate) const VOCAB_FILE_PREFIX: &str = "vocab-";
const VOCAB_BUCKET_COUNT: usize = 64;
/// magic + version + key count + shard count + flags + bucket counts.
pub(crate) const VOCAB_HEADER_LEN: usize = 24 + VOCAB_BUCKET_COUNT * 4;
/// The rank table stores one absolute rank per 512 bitmap bits.
const RANK_SUPERBLOCK_BITS: usize = 512;

pub(crate) fn bitmap_len(key_count: usize) -> usize {
    key_count.div_ceil(8)
}

pub(crate) fn rank_len(key_count: usize) -> usize {
    4 * key_count.div_ceil(RANK_SUPERBLOCK_BITS)
}

/// The builder side: every shard's entries in, one vocabulary file out.
pub(crate) struct VocabularyImage {
    keys: Vec<u64>,
    /// Per shard, the global position of each entry, ascending.
    shard_positions: Vec<Vec<u32>>,
    /// Per shard, the postings offset aligned with `shard_positions`.
    shard_offsets: Vec<Vec<u32>>,
}

impl VocabularyImage {
    pub(crate) fn new(shards: Vec<Vec<TermDictEntry>>) -> Result<Self> {
        let mut keys = Vec::new();
        for entries in &shards {
            keys.extend(entries.iter().map(|entry| entry.key));
        }
        keys.sort_unstable_by_key(|key| (term_dict_bucket_id(*key), *key));
        keys.dedup();

        let mut shard_positions = Vec::with_capacity(shards.len());
        let mut shard_offsets = Vec::with_capacity(shards.len());
        for entries in &shards {
            let mut positions = Vec::with_capacity(entries.len());
            let mut offsets = Vec::with_capacity(entries.len());
            let mut ordered = entries
                .iter()
                .map(|entry| {
                    let position = keys.binary_search_by_key(
                        &(term_dict_bucket_id(entry.key), entry.key),
                        |key| (term_dict_bucket_id(*key), *key),
                    );
                    (position, entry)
                })
                .collect::<Vec<_>>();
            ordered.sort_unstable_by_key(|(position, _)| *position);
            for (position, entry) in ordered {
                let position = position.map_err(|_| {
                    AppError::InvalidIndex(
                        "a shard key is missing from its own shared vocabulary".into(),
                    )
                })?;
                positions.push(u32::try_from(position).map_err(|_| {
                    AppError::ValueOutOfRange("vocabulary position exceeds u32 range".into())
                })?);
                offsets.push(entry.postings_offset);
            }
            shard_positions.push(positions);
            shard_offsets.push(offsets);
        }

        Ok(Self {
            keys,
            shard_positions,
            shard_offsets,
        })
    }

    pub(crate) fn key_count(&self) -> usize {
        self.keys.len()
    }

    pub(crate) fn shard_count(&self) -> usize {
        self.shard_offsets.len()
    }

    pub(crate) fn encode(&self) -> Result<Vec<u8>> {
        let key_count = u32::try_from(self.keys.len()).map_err(|_| {
            AppError::ValueOutOfRange("vocabulary key count exceeds u32 range".into())
        })?;
        let shard_count = u32::try_from(self.shard_offsets.len()).map_err(|_| {
            AppError::ValueOutOfRange("vocabulary shard count exceeds u32 range".into())
        })?;

        let mut bucket_counts = [0u32; VOCAB_BUCKET_COUNT];
        for key in &self.keys {
            bucket_counts[term_dict_bucket_id(*key)] += 1;
        }

        let mut bytes = Vec::with_capacity(self.encoded_len());
        bytes.write_all(VOCAB_MAGIC)?;
        bytes.write_all(&VOCAB_VERSION.to_le_bytes())?;
        bytes.write_all(&key_count.to_le_bytes())?;
        bytes.write_all(&shard_count.to_le_bytes())?;
        bytes.write_all(&0u32.to_le_bytes())?;
        for count in bucket_counts {
            bytes.write_all(&count.to_le_bytes())?;
        }
        for positions in &self.shard_positions {
            bytes.write_all(&(positions.len() as u32).to_le_bytes())?;
        }
        for key in &self.keys {
            bytes.write_all(&key.to_le_bytes())?;
        }

        for (positions, offsets) in self.shard_positions.iter().zip(&self.shard_offsets) {
            debug_assert_eq!(positions.len(), offsets.len());
            let mut bitmap = vec![0u8; bitmap_len(self.keys.len())];
            for position in positions {
                let position = *position as usize;
                bitmap[position / 8] |= 1 << (position % 8);
            }
            bytes.write_all(&bitmap)?;

            let mut rank = 0u32;
            for superblock in bitmap.chunks(RANK_SUPERBLOCK_BITS / 8) {
                bytes.write_all(&rank.to_le_bytes())?;
                rank += superblock.iter().map(|byte| byte.count_ones()).sum::<u32>();
            }
            for offset in offsets {
                bytes.write_all(&offset.to_le_bytes())?;
            }
        }
        Ok(bytes)
    }

    pub(crate) fn encoded_len(&self) -> usize {
        let key_count = self.keys.len();
        VOCAB_HEADER_LEN
            + 4 * self.shard_positions.len()
            + 8 * key_count
            + self.shard_positions.len() * (bitmap_len(key_count) + rank_len(key_count))
            + 4 * self.shard_offsets.iter().map(Vec::len).sum::<usize>()
    }

    /// Content address: the name is a function of the bytes it names, so a
    /// reader that resolves the manifest's name always sees that exact vocabulary.
    pub(crate) fn file_name(&self) -> Result<String> {
        let bytes = self.encode()?;
        Ok(vocabulary_file_name(&bytes))
    }

    pub(crate) fn write(&self, dir: &Path) -> Result<VocabularyArtifact> {
        let bytes = self.encode()?;
        let name = vocabulary_file_name(&bytes);
        let path = dir.join(&name);
        if fs::metadata(&path).map(|meta| meta.len()).ok() != Some(bytes.len() as u64) {
            fs::write(&path, &bytes)?;
        }
        Ok(VocabularyArtifact {
            name,
            key_count: self.keys.len(),
            shard_count: self.shard_offsets.len(),
            size_bytes: bytes.len() as u64,
        })
    }
}

/// Three crc32 passes over the same bytes with distinct domain prefixes, so a
/// name collision needs all 96 bits to agree before a stale file is reused.
fn vocabulary_file_name(bytes: &[u8]) -> String {
    let mut digest = [0u32; 3];
    for (slot, prefix) in digest.iter_mut().zip([
        b"flashgrep-vocabulary-a".as_slice(),
        b"flashgrep-vocabulary-b".as_slice(),
        b"flashgrep-vocabulary-c".as_slice(),
    ]) {
        let mut hasher = crc32fast::Hasher::new();
        hasher.update(prefix);
        hasher.update(&(bytes.len() as u64).to_le_bytes());
        hasher.update(bytes);
        *slot = hasher.finalize();
    }
    format!(
        "{VOCAB_FILE_PREFIX}{:08x}{:08x}{:08x}.bin",
        digest[0], digest[1], digest[2]
    )
}

pub(crate) struct VocabularyArtifact {
    pub(crate) name: String,
    pub(crate) key_count: usize,
    pub(crate) shard_count: usize,
    pub(crate) size_bytes: u64,
}

/// The reader side: one mmap shared by every shard of the snapshot.
#[derive(Debug)]
pub(crate) struct Vocabulary {
    name: String,
    mmap: Mmap,
    key_count: usize,
    bucket_ranges: [(usize, usize); VOCAB_BUCKET_COUNT],
    shard_key_counts: Vec<u32>,
    shard_slices: Vec<ShardSlice>,
}

#[derive(Debug)]
struct ShardSlice {
    bitmap_start: usize,
    rank_start: usize,
    offsets_start: usize,
}

impl Vocabulary {
    pub(crate) fn open(path: &Path) -> Result<Arc<Self>> {
        let file = File::open(path)?;
        let mmap = unsafe { Mmap::map(&file)? };
        advise_mmap_random(&mmap);
        Self::from_mmap(mmap, path)
    }

    fn from_mmap(mmap: Mmap, path: &Path) -> Result<Arc<Self>> {
        let bytes = &mmap[..];
        if bytes.len() < VOCAB_HEADER_LEN {
            return Err(AppError::InvalidIndex(format!(
                "vocabulary {} is short: {} bytes",
                path.display(),
                bytes.len()
            )));
        }
        if &bytes[..8] != VOCAB_MAGIC {
            return Err(AppError::InvalidIndex("vocabulary magic mismatch".into()));
        }
        let version = u32::from_le_bytes(bytes[8..12].try_into().expect("version"));
        if version != VOCAB_VERSION {
            return Err(AppError::InvalidIndex(format!(
                "unsupported vocabulary version: {version}"
            )));
        }
        let key_count = u32::from_le_bytes(bytes[12..16].try_into().expect("key count")) as usize;
        let shard_count =
            u32::from_le_bytes(bytes[16..20].try_into().expect("shard count")) as usize;

        let mut bucket_ranges = [(0usize, 0usize); VOCAB_BUCKET_COUNT];
        let mut bucket_start = 0usize;
        for (bucket, range) in bucket_ranges.iter_mut().enumerate() {
            let start = 24 + bucket * 4;
            let count =
                u32::from_le_bytes(bytes[start..start + 4].try_into().expect("bucket")) as usize;
            *range = (bucket_start, bucket_start + count);
            bucket_start += count;
        }
        if bucket_start != key_count {
            return Err(AppError::InvalidIndex(format!(
                "vocabulary bucket counts sum to {bucket_start}, not {key_count}"
            )));
        }

        let counts_start = VOCAB_HEADER_LEN;
        let keys_start = counts_start + 4 * shard_count;
        let mut shard_key_counts = Vec::with_capacity(shard_count);
        for shard in 0..shard_count {
            let start = counts_start + 4 * shard;
            shard_key_counts.push(u32::from_le_bytes(
                bytes[start..start + 4].try_into().expect("shard key count"),
            ));
        }

        let bitmap_len = bitmap_len(key_count);
        let rank_len = rank_len(key_count);
        let mut shard_slices = Vec::with_capacity(shard_count);
        let mut cursor = keys_start + 8 * key_count;
        for count in &shard_key_counts {
            shard_slices.push(ShardSlice {
                bitmap_start: cursor,
                rank_start: cursor + bitmap_len,
                offsets_start: cursor + bitmap_len + rank_len,
            });
            cursor += bitmap_len + rank_len + 4 * *count as usize;
        }
        if cursor != bytes.len() {
            return Err(AppError::InvalidIndex(format!(
                "vocabulary size mismatch: expected {cursor} bytes, got {}",
                bytes.len()
            )));
        }

        let vocabulary = Arc::new(Self {
            name: path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default(),
            mmap,
            key_count,
            bucket_ranges,
            shard_key_counts,
            shard_slices,
        });
        for shard in 0..shard_count {
            let present = vocabulary
                .bitmap(shard)
                .iter()
                .map(|byte| byte.count_ones())
                .sum::<u32>();
            if present != vocabulary.shard_key_counts[shard] {
                return Err(AppError::InvalidIndex(format!(
                    "vocabulary shard {shard} marks {present} keys but declares {}",
                    vocabulary.shard_key_counts[shard]
                )));
            }
        }
        Ok(vocabulary)
    }

    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    pub(crate) fn key_count(&self) -> usize {
        self.key_count
    }

    pub(crate) fn shard_count(&self) -> usize {
        self.shard_key_counts.len()
    }

    pub(crate) fn shard_key_count(&self, shard: usize) -> usize {
        self.shard_key_counts[shard] as usize
    }

    pub(crate) fn postings_offset(&self, shard: usize, key: u64) -> Option<u32> {
        let rank = self.rank_of(shard, self.position(key)?)?;
        Some(self.offset_at(shard, rank))
    }

    /// Every entry of one shard, ascending by key. This is what the next build
    /// reads to reuse a shard and what the tests compare against a per-shard
    /// dictionary.
    pub(crate) fn entries(&self, shard: usize) -> Result<Vec<TermDictEntry>> {
        let mut entries = Vec::with_capacity(self.shard_key_count(shard));
        let bitmap = self.bitmap(shard);
        let mut rank = 0u32;
        for position in 0..self.key_count {
            if bitmap[position / 8] & (1 << (position % 8)) == 0 {
                continue;
            }
            entries.push(TermDictEntry {
                key: self.key(position),
                postings_offset: self.offset_at(shard, rank),
            });
            rank += 1;
        }
        Ok(entries)
    }

    fn position(&self, key: u64) -> Option<usize> {
        let (mut left, mut right) = self.bucket_ranges[term_dict_bucket_id(key)];
        while left < right {
            let mid = left + (right - left) / 2;
            match self.key(mid).cmp(&key) {
                std::cmp::Ordering::Less => left = mid + 1,
                std::cmp::Ordering::Greater => right = mid,
                std::cmp::Ordering::Equal => return Some(mid),
            }
        }
        None
    }

    fn key(&self, position: usize) -> u64 {
        debug_assert!(position < self.key_count);
        let start = VOCAB_HEADER_LEN + 4 * self.shard_key_counts.len() + 8 * position;
        u64::from_le_bytes(self.mmap[start..start + 8].try_into().expect("key"))
    }

    fn offset_at(&self, shard: usize, rank: u32) -> u32 {
        let start = self.shard_slices[shard].offsets_start + 4 * rank as usize;
        u32::from_le_bytes(self.mmap[start..start + 4].try_into().expect("offset"))
    }

    fn bitmap(&self, shard: usize) -> &[u8] {
        let slice = &self.shard_slices[shard];
        &self.mmap[slice.bitmap_start..slice.rank_start]
    }

    /// `Some(index into the shard's offsets)` when the shard posts to `position`.
    fn rank_of(&self, shard: usize, position: usize) -> Option<u32> {
        let bitmap = self.bitmap(shard);
        if bitmap[position / 8] & (1 << (position % 8)) == 0 {
            return None;
        }
        let slice = &self.shard_slices[shard];
        let superblock = position / RANK_SUPERBLOCK_BITS;
        let rank_start = slice.rank_start + 4 * superblock;
        let mut rank = u32::from_le_bytes(
            self.mmap[rank_start..rank_start + 4]
                .try_into()
                .expect("rank"),
        );

        let superblock_start = superblock * RANK_SUPERBLOCK_BITS;
        let word_start = superblock_start + 64 * ((position - superblock_start) / 64);
        let mut byte = superblock_start / 8;
        while byte + 8 <= word_start / 8 {
            rank += read_word(bitmap, byte).count_ones();
            byte += 8;
        }
        let bit = position - word_start;
        let word = read_word(bitmap, byte);
        let mask = if bit == 64 {
            u64::MAX
        } else {
            (1u64 << bit) - 1
        };
        Some(rank + (word & mask).count_ones())
    }
}

fn read_word(bitmap: &[u8], byte: usize) -> u64 {
    let mut word = [0u8; 8];
    let available = bitmap.len().saturating_sub(byte).min(8);
    word[..available].copy_from_slice(&bitmap[byte..byte + available]);
    u64::from_le_bytes(word)
}

#[cfg(test)]
mod tests {
    use super::{Vocabulary, VocabularyImage};
    use crate::index_engine::segment::TermDictEntry;
    use proptest::prelude::*;
    use std::collections::HashMap;
    use std::fs;

    fn entries(keys: &[(u64, u32)]) -> Vec<TermDictEntry> {
        keys.iter()
            .map(|(key, offset)| TermDictEntry {
                key: *key,
                postings_offset: *offset,
            })
            .collect()
    }

    fn open(image: &VocabularyImage, dir: &std::path::Path) -> std::sync::Arc<Vocabulary> {
        let artifact = image.write(dir).expect("write vocabulary");
        Vocabulary::open(&dir.join(&artifact.name)).expect("open vocabulary")
    }

    #[test]
    fn shared_vocabulary_answers_every_shard_like_its_own_dictionary() {
        let temp = tempfile::tempdir().unwrap();
        let shards = vec![
            entries(&[(1, 10), (2, 11), (3, 12), (10_000, 13)]),
            entries(&[(1, 20), (3, 21), (4, 22)]),
            entries(&[(2, 30), (3, 31), (5, 32), (10_000, 33)]),
        ];
        let image = VocabularyImage::new(shards.clone()).unwrap();
        assert_eq!(image.key_count(), 6);
        let vocabulary = open(&image, temp.path());

        for (shard, expected) in shards.iter().enumerate() {
            assert_eq!(vocabulary.shard_key_count(shard), expected.len());
            let mut entries = vocabulary.entries(shard).unwrap();
            let mut expected = expected.clone();
            entries.sort_by_key(|entry| entry.key);
            expected.sort_by_key(|entry| entry.key);
            assert_eq!(entries, expected, "shard {shard}");
            for entry in &expected {
                assert_eq!(
                    vocabulary.postings_offset(shard, entry.key),
                    Some(entry.postings_offset)
                );
            }
        }
        assert_eq!(vocabulary.postings_offset(2, 10_000), Some(33));
        assert_eq!(vocabulary.postings_offset(1, 10_000), None);
        assert_eq!(vocabulary.postings_offset(0, 4), None);
    }

    #[test]
    fn vocabulary_names_its_own_bytes_and_rejects_a_truncated_file() {
        let temp = tempfile::tempdir().unwrap();
        let first = VocabularyImage::new(vec![entries(&[(1, 10), (2, 11)])]).unwrap();
        let second = VocabularyImage::new(vec![entries(&[(1, 20), (2, 21)])]).unwrap();
        let first_artifact = first.write(temp.path()).unwrap();
        let second_artifact = second.write(temp.path()).unwrap();
        assert_ne!(first_artifact.name, second_artifact.name);
        assert_eq!(first_artifact.name, first.file_name().unwrap());

        let path = temp.path().join(&first_artifact.name);
        let bytes = fs::read(&path).unwrap();
        fs::write(&path, &bytes[..bytes.len() - 1]).unwrap();
        assert!(
            Vocabulary::open(&path).is_err(),
            "a truncated vocabulary must not open"
        );
    }

    #[test]
    fn rank_crosses_superblock_boundaries() {
        let temp = tempfile::tempdir().unwrap();
        // 600 keys span two 512-bit rank superblocks; the narrow shard posts to a
        // key that lives in the second one.
        let wide = (0..600u64)
            .map(|key| (key * 7 + 1, key as u32))
            .collect::<Vec<_>>();
        let narrow = vec![(599u64 * 7 + 1, 999u32)];
        let image = VocabularyImage::new(vec![entries(&wide), entries(&narrow)]).unwrap();
        let vocabulary = open(&image, temp.path());

        assert_eq!(vocabulary.postings_offset(1, 599 * 7 + 1), Some(999));
        assert_eq!(vocabulary.entries(1).unwrap().len(), 1);
        for (key, offset) in &wide {
            assert_eq!(vocabulary.postings_offset(0, *key), Some(*offset));
        }
    }

    proptest! {
        /// The sparse layout is only sound if a bit test plus a rank lands on
        /// exactly the offset a plain map would. This compares every position of
        /// every shard against that map, including keys a shard does not post to
        /// and vocabularies wider than one rank superblock.
        #[test]
        fn sparse_slices_answer_exactly_like_a_map(
            key_pool in prop::collection::hash_set(0u64..4000, 1..600),
            shard_count in 1usize..6,
            draws in prop::collection::vec(prop::collection::vec(any::<u8>(), 1..200), 1..6),
        ) {
            let keys = key_pool.into_iter().collect::<Vec<_>>();
            let shard_draws = draws.iter().take(shard_count).collect::<Vec<_>>();
            prop_assume!(!shard_draws.is_empty());
            let mut shards = Vec::new();
            let mut expected = Vec::new();
            for draw in &shard_draws {
                let mut sorted = keys.clone();
                sorted.sort_unstable();
                let mut entries = Vec::new();
                let mut map = HashMap::new();
                for (index, byte) in draw.iter().enumerate() {
                    let key = sorted[(*byte as usize * 31 + index) % sorted.len()];
                    if map.contains_key(&key) {
                        continue;
                    }
                    let offset = map.len() as u32 + 1;
                    map.insert(key, offset);
                    entries.push(TermDictEntry {
                        key,
                        postings_offset: offset,
                    });
                }
                shards.push(entries);
                expected.push(map);
            }

            let temp = tempfile::tempdir().unwrap();
            let image = VocabularyImage::new(shards).unwrap();
            let vocabulary = open(&image, temp.path());
            for (shard, map) in expected.iter().enumerate() {
                for key in &keys {
                    prop_assert_eq!(
                        vocabulary.postings_offset(shard, *key),
                        map.get(key).copied(),
                        "shard {} key {}",
                        shard,
                        key
                    );
                }
            }
        }
    }
}
