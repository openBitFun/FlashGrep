//! The shared vocabulary of a sharded base snapshot, split into blocks.
//!
//! The shards of a base snapshot overlap heavily, so storing the key table once
//! and per shard only a presence map is smaller than storing `8 + 4` bytes per key
//! per shard. The shared part is the sorted key list and each shard's presence
//! bitmap with its rank table; the shard's own offsets stay in its own
//! `term_dict.bin`, because they move whenever that shard's postings move:
//!
//! ```text
//! directory   = header (28) + shard key counts (4 · S)
//!             + B · [ block slot (4) + key count (4) + digest (12) + Σ_j count (4 · S) ]
//! block       = header (24) + keys (8 · K_b)
//!             + Σ_j [ ceil(K_b / 8) bitmap + 4 · ceil(K_b / 512) ranks ]
//! term_dict   = header (280) + 4 · K_j offsets, indexed by the rank
//! ```
//!
//! A block holds the keys of one [`term_dict_bucket_id`] and one sub-range of that
//! bucket's hashes, so a key's block is a function of the key alone: adding a gram
//! rewrites the one block it lands in, not the whole key table. The key list is
//! ordered by `(slot, key)`, which keeps every shard's offset column a prefix-stable
//! walk of the blocks in order.
//!
//! `offset_index(shard, key)` is one slot lookup, one bisection of a block of
//! `K_b ≈ 384` keys, one bit test and one rank; a key the shard does not post to
//! stops at the bit test. Every file is named after its own bytes, so a publish
//! never rewrites a file a reader may still be mapping: the manifest names the
//! directory, and the directory names the blocks.

use std::{
    fs::{self, File},
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock, Weak},
};

use memmap2::Mmap;

use crate::{
    index_engine::segment::{advise_mmap_random, key_bucket_mix, TermDictEntry},
    AppError, Result,
};

/// A block file: the keys of one bucket sub-range plus every shard's presence map.
pub(crate) const VOCAB_MAGIC: &[u8; 8] = b"CGVOCAB3";
pub(crate) const VOCAB_VERSION: u32 = 3;
/// The directory a manifest names: it maps block slots to block files.
pub(crate) const VOCAB_DIR_MAGIC: &[u8; 8] = b"CGVOCD01";
pub(crate) const VOCAB_DIR_VERSION: u32 = 2;
pub(crate) const VOCAB_FILE_PREFIX: &str = "vocab-";
pub(crate) const VOCAB_DIRECTORY_PREFIX: &str = "vocabdir-";
/// magic + version + sub-blocks + key count + shard count + block count.
pub(crate) const VOCAB_DIR_HEADER_LEN: usize = 28;
/// block slot + key count + digest, plus one presence count per shard.
pub(crate) const VOCAB_DIR_ENTRY_LEN: usize = 20;
/// magic + version + block slot + key count + shard count.
pub(crate) const VOCAB_BLOCK_HEADER_LEN: usize = 24;
const VOCAB_BUCKET_COUNT: usize = 64;
/// Keys per block, nominal: the block is the unit a publish rewrites, so it is
/// sized to about one filesystem block rather than to the whole key table.
pub(crate) const VOCAB_BLOCK_TARGET_KEYS: usize = 384;
/// Blocks per bucket is a power of two, so a snapshot never keeps more than
/// `64 · 8 = 512` block files however large its key table is.
const VOCAB_MAX_SUB_BLOCKS: usize = 8;
/// The rank table stores one absolute rank per 512 bitmap bits.
const RANK_SUPERBLOCK_BITS: usize = 512;

pub(crate) fn bitmap_len(key_count: usize) -> usize {
    key_count.div_ceil(8)
}

pub(crate) fn rank_len(key_count: usize) -> usize {
    4 * key_count.div_ceil(RANK_SUPERBLOCK_BITS)
}

/// Bytes of a block that holds `key_count` keys for `shard_count` shards. The
/// directory carries `key_count` and the reader carries `shard_count`, so this is
/// the whole length check a block needs.
fn block_len(key_count: usize, shard_count: usize) -> usize {
    VOCAB_BLOCK_HEADER_LEN
        + 8 * key_count
        + shard_count * (bitmap_len(key_count) + rank_len(key_count))
}

/// How many sub-blocks each bucket is cut into: the smallest power of two that
/// brings a block under [`VOCAB_BLOCK_TARGET_KEYS`], capped so the file count of a
/// snapshot stays bounded.
pub(crate) fn sub_block_count(key_count: usize) -> usize {
    let mut sub_blocks = 1;
    while sub_blocks < VOCAB_MAX_SUB_BLOCKS
        && key_count.div_ceil(VOCAB_BUCKET_COUNT * sub_blocks) > VOCAB_BLOCK_TARGET_KEYS
    {
        sub_blocks *= 2;
    }
    sub_blocks
}

/// The block a key belongs to: its bucket, then a sub-range of the same hash. Both
/// halves are functions of the key alone, which is what makes a block stable when
/// other keys arrive.
pub(crate) fn block_slot(key: u64, sub_blocks: usize) -> usize {
    let mixed = key_bucket_mix(key);
    let bucket = (mixed as usize) % VOCAB_BUCKET_COUNT;
    let sub = ((mixed >> 6) as usize) % sub_blocks;
    bucket * sub_blocks + sub
}

/// The builder side: every shard's entries in, one directory plus its blocks out.
pub(crate) struct VocabularyImage {
    key_count: usize,
    shard_count: usize,
    sub_blocks: usize,
    shard_key_counts: Vec<u32>,
    blocks: Vec<BlockImageRequest>,
}

/// One block, already encoded: its slot, its key count, the per-shard presence
/// counts the directory needs to place its ranks, and its bytes.
struct BlockImageRequest {
    slot: u32,
    key_count: usize,
    counts: Vec<u32>,
    bytes: Vec<u8>,
}

impl VocabularyImage {
    /// Returns the image and, per shard, the postings offsets in global position
    /// order — exactly the array the shard writes into its own dictionary, where
    /// the rank of a key indexes it.
    pub(crate) fn new(shards: &[Vec<TermDictEntry>]) -> Result<(Self, Vec<Vec<u32>>)> {
        let mut keys = Vec::new();
        for entries in shards {
            keys.extend(entries.iter().map(|entry| entry.key));
        }
        keys.sort_unstable();
        keys.dedup();
        let sub_blocks = sub_block_count(keys.len());
        Self::build(shards, sub_blocks)
    }

    /// The same, with the block split fixed by the caller. Tests use it to reach
    /// the multi-block paths without planting tens of thousands of keys.
    fn build(shards: &[Vec<TermDictEntry>], sub_blocks: usize) -> Result<(Self, Vec<Vec<u32>>)> {
        debug_assert!(sub_blocks.is_power_of_two() && sub_blocks <= VOCAB_MAX_SUB_BLOCKS);

        let mut keys = Vec::new();
        for entries in shards {
            keys.extend(entries.iter().map(|entry| entry.key));
        }
        keys.sort_unstable_by_key(|key| (block_slot(*key, sub_blocks), *key));
        keys.dedup();

        let mut shard_positions = Vec::with_capacity(shards.len());
        let mut shard_offsets = Vec::with_capacity(shards.len());
        for entries in shards {
            let mut positions = Vec::with_capacity(entries.len());
            let mut offsets = Vec::with_capacity(entries.len());
            let mut ordered = entries
                .iter()
                .map(|entry| {
                    let position = keys.binary_search_by_key(
                        &(block_slot(entry.key, sub_blocks), entry.key),
                        |key| (block_slot(*key, sub_blocks), *key),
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

        let shard_count = shard_positions.len();
        let mut shard_key_counts = Vec::with_capacity(shard_count);
        for positions in &shard_positions {
            shard_key_counts.push(u32::try_from(positions.len()).map_err(|_| {
                AppError::ValueOutOfRange("vocabulary shard key count exceeds u32 range".into())
            })?);
        }

        // Blocks are the runs of equal slot in the ordered key list, and a shard's
        // base inside a block is the number of its keys in the earlier blocks, so
        // the rank a block returns is the index into the shard's own column.
        let mut blocks = Vec::new();
        let mut cursors = vec![0usize; shard_count];
        let mut start = 0;
        while start < keys.len() {
            let slot = block_slot(keys[start], sub_blocks);
            let end =
                start + keys[start..].partition_point(|key| block_slot(*key, sub_blocks) == slot);
            let block_keys = &keys[start..end];

            // Per shard, the positions inside this block: the walk over the ordered
            // key list leaves every block with a contiguous slice of each shard's
            // ascending positions. The bitmap indexes the block, so the positions
            // are rebased onto it, and the block records only its own counts: a
            // rank base here would move every later block whenever a key arrives.
            let mut positions = Vec::with_capacity(shard_count);
            for (shard, shard_positions) in shard_positions.iter().enumerate() {
                let cursor = cursors[shard];
                let mut end_cursor = cursor;
                while end_cursor < shard_positions.len()
                    && (shard_positions[end_cursor] as usize) < end
                {
                    end_cursor += 1;
                }
                let base = start as u32;
                positions.push(
                    shard_positions[cursor..end_cursor]
                        .iter()
                        .map(|position| position - base)
                        .collect::<Vec<u32>>(),
                );
                cursors[shard] = end_cursor;
            }

            let counts = positions.iter().map(|own| own.len() as u32).collect();
            let bytes = block_bytes(slot as u32, block_keys, &positions)?;
            blocks.push(BlockImageRequest {
                slot: slot as u32,
                key_count: block_keys.len(),
                counts,
                bytes,
            });
            start = end;
        }

        let image = Self {
            key_count: keys.len(),
            shard_count,
            sub_blocks,
            shard_key_counts,
            blocks,
        };
        Ok((image, shard_offsets))
    }

    pub(crate) fn key_count(&self) -> usize {
        self.key_count
    }

    pub(crate) fn shard_count(&self) -> usize {
        self.shard_count
    }

    pub(crate) fn block_count(&self) -> usize {
        self.blocks.len()
    }

    pub(crate) fn sub_blocks(&self) -> usize {
        self.sub_blocks
    }

    /// The blocks, in slot order, as `(name, bytes)`.
    pub(crate) fn block_files(&self) -> Vec<(String, &[u8])> {
        self.blocks
            .iter()
            .map(|block| (block_name(&block.bytes), block.bytes.as_slice()))
            .collect()
    }

    /// The directory: it names the blocks and carries the totals a reader checks a
    /// snapshot's shards against.
    pub(crate) fn encode(&self) -> Result<Vec<u8>> {
        let encoded_len = self.encoded_len();
        let mut bytes = Vec::with_capacity(encoded_len);
        bytes.write_all(VOCAB_DIR_MAGIC)?;
        bytes.write_all(&VOCAB_DIR_VERSION.to_le_bytes())?;
        bytes.write_all(
            &u32::try_from(self.sub_blocks)
                .map_err(range_error)?
                .to_le_bytes(),
        )?;
        bytes.write_all(
            &u32::try_from(self.key_count)
                .map_err(range_error)?
                .to_le_bytes(),
        )?;
        bytes.write_all(
            &u32::try_from(self.shard_count)
                .map_err(range_error)?
                .to_le_bytes(),
        )?;
        bytes.write_all(
            &u32::try_from(self.blocks.len())
                .map_err(range_error)?
                .to_le_bytes(),
        )?;
        for count in &self.shard_key_counts {
            bytes.write_all(&count.to_le_bytes())?;
        }
        for block in &self.blocks {
            let digest = content_digest(b"flashgrep-vocabulary-block", &block.bytes);
            bytes.write_all(&block.slot.to_le_bytes())?;
            bytes.write_all(
                &u32::try_from(block.key_count)
                    .map_err(range_error)?
                    .to_le_bytes(),
            )?;
            for word in digest {
                bytes.write_all(&word.to_le_bytes())?;
            }
            for count in &block.counts {
                bytes.write_all(&count.to_le_bytes())?;
            }
        }
        Ok(bytes)
    }

    pub(crate) fn encoded_len(&self) -> usize {
        VOCAB_DIR_HEADER_LEN
            + 4 * self.shard_count
            + self.blocks.len() * (VOCAB_DIR_ENTRY_LEN + 4 * self.shard_count)
    }

    /// Content address: the name is a function of the bytes it names, so a reader
    /// that resolves the manifest's name always sees that exact directory, and
    /// every block name inside it points at the block those keys were encoded in.
    pub(crate) fn file_name(&self) -> Result<String> {
        Ok(directory_name(&self.encode()?))
    }

    pub(crate) fn write(&self, dir: &Path) -> Result<VocabularyArtifact> {
        let mut size_bytes = 0u64;
        for (name, bytes) in self.block_files() {
            size_bytes += write_named_file(dir, &name, bytes)?;
        }
        let directory = self.encode()?;
        let name = directory_name(&directory);
        size_bytes += write_named_file(dir, &name, &directory)?;
        Ok(VocabularyArtifact {
            name,
            key_count: self.key_count,
            shard_count: self.shard_count,
            block_count: self.blocks.len(),
            size_bytes,
        })
    }
}

fn range_error(_: std::num::TryFromIntError) -> AppError {
    AppError::ValueOutOfRange("vocabulary field exceeds u32 range".into())
}

/// Writes a content-addressed file, and returns its length. A file that already
/// holds this content is left alone: its bytes and its name are the same, so the
/// publish path can hard-link it again.
fn write_named_file(dir: &Path, name: &str, bytes: &[u8]) -> Result<u64> {
    let path = dir.join(name);
    match fs::read(&path) {
        Ok(existing) if existing == bytes => {}
        Ok(_) => {
            return Err(AppError::InvalidIndex(format!(
                "vocabulary content collision at {}",
                path.display()
            )))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => fs::write(path, bytes)?,
        Err(error) => return Err(error.into()),
    }
    Ok(bytes.len() as u64)
}

/// One block's bytes: the slot it covers, every shard's base and count inside it,
/// the keys, then each shard's bitmap and ranks.
fn block_bytes(slot: u32, keys: &[u64], positions: &[Vec<u32>]) -> Result<Vec<u8>> {
    let key_count = keys.len();
    let shard_count = positions.len();
    let mut bytes = Vec::with_capacity(block_len(key_count, shard_count));
    bytes.write_all(VOCAB_MAGIC)?;
    bytes.write_all(&VOCAB_VERSION.to_le_bytes())?;
    bytes.write_all(&slot.to_le_bytes())?;
    bytes.write_all(&u32::try_from(key_count).map_err(range_error)?.to_le_bytes())?;
    bytes.write_all(
        &u32::try_from(shard_count)
            .map_err(range_error)?
            .to_le_bytes(),
    )?;
    for key in keys {
        bytes.write_all(&key.to_le_bytes())?;
    }
    for own in positions {
        let mut bitmap = vec![0u8; bitmap_len(key_count)];
        for position in own {
            let position = *position as usize;
            bitmap[position / 8] |= 1 << (position % 8);
        }
        bytes.write_all(&bitmap)?;

        let mut rank = 0u32;
        for superblock in bitmap.chunks(RANK_SUPERBLOCK_BITS / 8) {
            bytes.write_all(&rank.to_le_bytes())?;
            rank += superblock.iter().map(|byte| byte.count_ones()).sum::<u32>();
        }
    }
    Ok(bytes)
}

/// The format reserves twelve bytes for a content address.
fn content_digest(domain: &[u8], bytes: &[u8]) -> [u32; 3] {
    use sha2::{Digest, Sha256};
    let digest = Sha256::new()
        .chain_update(domain)
        .chain_update(bytes)
        .finalize();
    std::array::from_fn(|i| {
        let n = 4 * i;
        u32::from_le_bytes([digest[n], digest[n + 1], digest[n + 2], digest[n + 3]])
    })
}

fn name_with_digest(prefix: &str, digest: [u32; 3]) -> String {
    format!(
        "{prefix}{:08x}{:08x}{:08x}.bin",
        digest[0], digest[1], digest[2]
    )
}

fn block_name(bytes: &[u8]) -> String {
    name_with_digest(
        VOCAB_FILE_PREFIX,
        content_digest(b"flashgrep-vocabulary-block", bytes),
    )
}

fn directory_name(bytes: &[u8]) -> String {
    name_with_digest(
        VOCAB_DIRECTORY_PREFIX,
        content_digest(b"flashgrep-vocabulary-directory", bytes),
    )
}

pub(crate) struct VocabularyArtifact {
    pub(crate) name: String,
    pub(crate) key_count: usize,
    pub(crate) shard_count: usize,
    pub(crate) block_count: usize,
    pub(crate) size_bytes: u64,
}

/// The block files a directory names, in slot order. The publish sweep reads this
/// rather than opening the blocks, because it only has to know what to keep.
pub(crate) fn vocabulary_directory_blocks(bytes: &[u8]) -> Result<Vec<String>> {
    let header = directory_header(bytes)?;
    Ok(directory_entries(bytes, &header)
        .into_iter()
        .map(|entry| entry.name)
        .collect())
}

struct DirectoryHeader {
    sub_blocks: usize,
    key_count: usize,
    shard_count: usize,
    block_count: usize,
    shard_key_counts: Vec<u32>,
    entries_start: usize,
}

struct DirectoryEntry {
    slot: u32,
    key_count: usize,
    name: String,
    counts: Vec<u32>,
}

fn directory_entries(bytes: &[u8], header: &DirectoryHeader) -> Vec<DirectoryEntry> {
    let stride = VOCAB_DIR_ENTRY_LEN + 4 * header.shard_count;
    (0..header.block_count)
        .map(|index| {
            let start = header.entries_start + stride * index;
            let u32_at = |offset: usize| {
                u32::from_le_bytes(
                    bytes[start + offset..start + offset + 4]
                        .try_into()
                        .expect("directory field"),
                )
            };
            let digest = [u32_at(8), u32_at(12), u32_at(16)];
            let counts = (0..header.shard_count)
                .map(|shard| u32_at(VOCAB_DIR_ENTRY_LEN + 4 * shard))
                .collect();
            DirectoryEntry {
                slot: u32_at(0),
                key_count: u32_at(4) as usize,
                name: name_with_digest(VOCAB_FILE_PREFIX, digest),
                counts,
            }
        })
        .collect()
}

fn directory_header(bytes: &[u8]) -> Result<DirectoryHeader> {
    if bytes.len() < VOCAB_DIR_HEADER_LEN {
        return Err(AppError::InvalidIndex(format!(
            "vocabulary directory is short: {} bytes",
            bytes.len()
        )));
    }
    if &bytes[..8] != VOCAB_DIR_MAGIC {
        return Err(AppError::InvalidIndex(
            "vocabulary directory magic mismatch".into(),
        ));
    }
    let version = u32::from_le_bytes(bytes[8..12].try_into().expect("version"));
    if !matches!(version, 1 | VOCAB_DIR_VERSION) {
        return Err(AppError::InvalidIndex(format!(
            "unsupported vocabulary directory version: {version}"
        )));
    }
    let sub_blocks = u32::from_le_bytes(bytes[12..16].try_into().expect("sub blocks")) as usize;
    if !sub_blocks.is_power_of_two() || !(1..=VOCAB_MAX_SUB_BLOCKS).contains(&sub_blocks) {
        return Err(AppError::InvalidIndex(format!(
            "vocabulary asks for {sub_blocks} sub-blocks per bucket"
        )));
    }
    let key_count = u32::from_le_bytes(bytes[16..20].try_into().expect("key count")) as usize;
    let shard_count = u32::from_le_bytes(bytes[20..24].try_into().expect("shard count")) as usize;
    let block_count = u32::from_le_bytes(bytes[24..28].try_into().expect("block count")) as usize;

    let entries_start = VOCAB_DIR_HEADER_LEN + 4 * shard_count;
    let expected = entries_start + (VOCAB_DIR_ENTRY_LEN + 4 * shard_count) * block_count;
    if entries_start > bytes.len() || bytes.len() != expected {
        return Err(AppError::InvalidIndex(format!(
            "vocabulary directory is {expected} bytes, not {}",
            bytes.len()
        )));
    }
    let mut shard_key_counts = Vec::with_capacity(shard_count);
    for shard in 0..shard_count {
        let start = VOCAB_DIR_HEADER_LEN + 4 * shard;
        shard_key_counts.push(u32::from_le_bytes(
            bytes[start..start + 4].try_into().expect("shard key count"),
        ));
    }
    Ok(DirectoryHeader {
        sub_blocks,
        key_count,
        shard_count,
        block_count,
        shard_key_counts,
        entries_start,
    })
}

/// The reader side: the directory, which every probe is resolved against, plus one
/// lazily mapped block per key sub-range.
///
/// Opening a snapshot reads the directory and nothing else: no block is mapped and
/// no block is stat'ed until a probe lands in one. A snapshot holds up to
/// `VOCAB_BUCKET_COUNT * VOCAB_MAX_SUB_BLOCKS` blocks and a search opens the
/// snapshot on every call, so anything per block at open time would cost more than
/// the query it serves.
#[derive(Debug)]
pub(crate) struct Vocabulary {
    _directory_pin: File,
    name: String,
    shard_sub_blocks: usize,
    key_count: usize,
    shard_key_counts: Vec<u32>,
    /// Slot to index into `blocks`, or `u32::MAX` for a slot no key landed in.
    slot_to_block: Vec<u32>,
    blocks: Vec<BlockReader>,
}

#[derive(Debug)]
struct BlockReader {
    slot: u32,
    key_count: usize,
    /// Per shard, how many of that shard's keys live in the earlier blocks.
    base: Vec<u32>,
    /// What the block's own header plus its directory entry say it must be.
    expected_len: usize,
    path: PathBuf,
    mmap: OnceLock<Mmap>,
}

impl BlockReader {
    /// The mapped block, length-checked against the directory the first time a
    /// probe lands in it. The directory was readable when the snapshot was opened,
    /// so the only ways to get here are a truncated or replaced file — either of
    /// which makes the rest of this snapshot's answers meaningless, which is why
    /// this fails loudly instead of reporting an absent key.
    fn mmap(&self) -> &Mmap {
        self.mmap.get_or_init(|| {
            let map = || -> std::io::Result<Mmap> {
                let file = File::open(&self.path)?;
                let mmap = unsafe { Mmap::map(&file)? };
                Ok(mmap)
            };
            let mmap = map().unwrap_or_else(|error| {
                panic!(
                    "vocabulary block {} became unreadable under a live reader: {error}",
                    self.path.display()
                )
            });
            assert_eq!(
                mmap.len(),
                self.expected_len,
                "vocabulary block {} is not the size its directory names",
                self.path.display()
            );
            advise_mmap_random(&mmap);
            mmap
        })
    }

    fn keys_start(&self) -> usize {
        VOCAB_BLOCK_HEADER_LEN
    }

    fn bitmap_start(&self) -> usize {
        self.keys_start() + 8 * self.key_count
    }

    fn rank_start(&self) -> usize {
        self.bitmap_start() + bitmap_len(self.key_count)
    }

    fn key(&self, position: usize) -> u64 {
        let start = self.keys_start() + 8 * position;
        u64::from_le_bytes(self.mmap()[start..start + 8].try_into().expect("block key"))
    }

    fn bitmap(&self, shard: usize) -> &[u8] {
        let stride = bitmap_len(self.key_count) + rank_len(self.key_count);
        let start = self.bitmap_start() + stride * shard;
        &self.mmap()[start..start + bitmap_len(self.key_count)]
    }

    /// `Some(rank inside the block)` when the shard posts to `position`.
    fn rank_in_block(&self, shard: usize, position: usize) -> Option<u32> {
        let bitmap = self.bitmap(shard);
        if bitmap[position / 8] & (1 << (position % 8)) == 0 {
            return None;
        }
        let stride = bitmap_len(self.key_count) + rank_len(self.key_count);
        let rank_base = self.rank_start() + stride * shard;
        let superblock = position / RANK_SUPERBLOCK_BITS;
        let rank_start = rank_base + 4 * superblock;
        let mmap = self.mmap();
        let mut rank = u32::from_le_bytes(
            mmap[rank_start..rank_start + 4]
                .try_into()
                .expect("block rank"),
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

impl Vocabulary {
    /// Opening a vocabulary builds a slot table for every block it names, and a
    /// search opens its snapshot on every call, so the readers a process already
    /// holds are handed out again rather than rebuilt. A directory is named after
    /// its own content, so two opens of one name cannot disagree about the bytes.
    pub(crate) fn open(path: &Path) -> Result<Arc<Self>> {
        if let Some(live) = live_reader(path) {
            return Ok(live);
        }
        let opened = Arc::new(Self::read(path)?);
        remember_reader(path, &opened);
        Ok(opened)
    }

    fn read(path: &Path) -> Result<Self> {
        let directory_pin = File::open(path)?;
        directory_pin.lock_shared()?;
        // Read by path after taking the lock in case vacuum won the open-to-lock race.
        let directory = fs::read(path)?;
        let header = directory_header(&directory)?;
        // A directory is named after its own bytes, which is what lets an open
        // reader be handed out again for the same name. Checking the name here is
        // what makes that reuse safe rather than assumed.
        let named = path.file_name().map(|name| name.to_string_lossy());
        let expected_name = if directory[8..12] == 1u32.to_le_bytes() {
            // Directories written before v2 use three domain-prefixed CRCs.
            let digest = (*b"abc").map(|salt| {
                let mut crc = crc32fast::Hasher::new();
                crc.update(b"flashgrep-vocabulary-directory");
                crc.update(&[salt]);
                crc.update(&(directory.len() as u64).to_le_bytes());
                crc.update(&directory);
                crc.finalize()
            });
            name_with_digest(VOCAB_DIRECTORY_PREFIX, digest)
        } else {
            directory_name(&directory)
        };
        if named.as_deref() != Some(expected_name.as_str()) {
            return Err(AppError::InvalidIndex(format!(
                "vocabulary directory {} does not match its name",
                path.display()
            )));
        }
        let root = path.parent().unwrap_or_else(|| Path::new("."));
        let entries = directory_entries(&directory, &header);

        let slots = VOCAB_BUCKET_COUNT * header.sub_blocks;
        let mut slot_to_block = vec![u32::MAX; slots];
        let mut blocks = Vec::with_capacity(entries.len());
        let mut totals = vec![0u64; header.shard_count];
        let mut previous_slot = None;
        for (index, entry) in entries.iter().enumerate() {
            let slot = entry.slot as usize;
            if slot >= slots {
                return Err(AppError::InvalidIndex(format!(
                    "vocabulary names slot {slot} of {slots}"
                )));
            }
            if previous_slot.is_some_and(|previous| previous >= slot) {
                return Err(AppError::InvalidIndex(
                    "vocabulary blocks are not in slot order".into(),
                ));
            }
            previous_slot = Some(slot);
            slot_to_block[slot] = index as u32;

            let mut base = Vec::with_capacity(header.shard_count);
            for (shard, count) in entry.counts.iter().enumerate() {
                base.push(totals[shard] as u32);
                totals[shard] += u64::from(*count);
            }
            blocks.push(BlockReader {
                slot: entry.slot,
                expected_len: block_len(entry.key_count, header.shard_count),
                key_count: entry.key_count,
                base,
                path: root.join(&entry.name),
                mmap: OnceLock::new(),
            });
        }

        for (shard, total) in totals.iter().enumerate() {
            if *total != u64::from(header.shard_key_counts[shard]) {
                return Err(AppError::InvalidIndex(format!(
                    "vocabulary shard {shard} marks {total} keys but declares {}",
                    header.shard_key_counts[shard]
                )));
            }
        }

        Ok(Self {
            _directory_pin: directory_pin,
            name: path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default(),
            shard_sub_blocks: header.sub_blocks,
            key_count: header.key_count,
            shard_key_counts: header.shard_key_counts,
            slot_to_block,
            blocks,
        })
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

    pub(crate) fn block_count(&self) -> usize {
        self.blocks.len()
    }

    pub(crate) fn sub_blocks(&self) -> usize {
        self.shard_sub_blocks
    }

    /// `Some(index into the shard's own offset column)` when the shard posts to
    /// `key`. The index is the rank, and the column it indexes is the shard's
    /// `term_dict.bin`.
    pub(crate) fn offset_index(&self, shard: usize, key: u64) -> Option<usize> {
        let (block, position) = self.locate(key)?;
        let rank = block.rank_in_block(shard, position)?;
        Some(block.base[shard] as usize + rank as usize)
    }

    /// The keys one shard posts to, in global order, so a caller that owns the
    /// shard's offset column can rebuild its entries.
    pub(crate) fn shard_keys(&self, shard: usize) -> Vec<u64> {
        let mut keys = Vec::with_capacity(self.shard_key_count(shard));
        for block in &self.blocks {
            let bitmap = block.bitmap(shard);
            for position in 0..block.key_count {
                if bitmap[position / 8] & (1 << (position % 8)) == 0 {
                    continue;
                }
                keys.push(block.key(position));
            }
        }
        keys
    }

    /// The block a key lives in and its position inside that block's key list.
    fn locate(&self, key: u64) -> Option<(&BlockReader, usize)> {
        let slot = block_slot(key, self.shard_sub_blocks);
        let index = *self.slot_to_block.get(slot)?;
        if index == u32::MAX {
            return None;
        }
        let block = &self.blocks[index as usize];
        let (mut left, mut right) = (0usize, block.key_count);
        while left < right {
            let mid = left + (right - left) / 2;
            match block.key(mid).cmp(&key) {
                std::cmp::Ordering::Less => left = mid + 1,
                std::cmp::Ordering::Greater => right = mid,
                std::cmp::Ordering::Equal => return Some((block, mid)),
            }
        }
        None
    }
}

/// The readers this process has already built, keyed by directory name. Held
/// weakly: a snapshot that is still being read keeps its vocabulary across queries,
/// and one whose readers are gone is collected without an eviction policy.
static LIVE_READERS: Mutex<Vec<(PathBuf, Weak<Vocabulary>)>> = Mutex::new(Vec::new());

fn live_reader(path: &Path) -> Option<Arc<Vocabulary>> {
    let readers = LIVE_READERS.lock().expect("vocabulary readers");
    readers
        .iter()
        .find(|(name, _)| name == path)
        .and_then(|(_, reader)| reader.upgrade())
}

fn remember_reader(path: &Path, reader: &Arc<Vocabulary>) {
    let mut readers = LIVE_READERS.lock().expect("vocabulary readers");
    readers.retain(|(_, live)| live.strong_count() > 0);
    readers.push((path.to_path_buf(), Arc::downgrade(reader)));
}

fn read_word(bitmap: &[u8], byte: usize) -> u64 {
    let mut word = [0u8; 8];
    let available = bitmap.len().saturating_sub(byte).min(8);
    word[..available].copy_from_slice(&bitmap[byte..byte + available]);
    u64::from_le_bytes(word)
}

#[cfg(test)]
mod tests {
    use super::{
        block_slot, sub_block_count, Vocabulary, VocabularyImage, VOCAB_BLOCK_TARGET_KEYS,
    };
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

    /// The offset of `key` in `shard`, read the way a segment dictionary reads it:
    /// the vocabulary gives the index, the shard's own column gives the value.
    fn lookup(
        vocabulary: &Vocabulary,
        offsets: &[Vec<u32>],
        shard: usize,
        key: u64,
    ) -> Option<u32> {
        vocabulary
            .offset_index(shard, key)
            .map(|index| offsets[shard][index])
    }

    fn spread_keys(count: u64) -> Vec<u64> {
        (0..count)
            .map(|index| index.wrapping_mul(0x9e37_79b9_7f4a_7c15))
            .collect()
    }

    #[test]
    fn shared_vocabulary_answers_every_shard_like_its_own_dictionary() {
        let temp = tempfile::tempdir().unwrap();
        let shards = vec![
            entries(&[(1, 10), (2, 11), (3, 12), (10_000, 13)]),
            entries(&[(1, 20), (3, 21), (4, 22)]),
            entries(&[(2, 30), (3, 31), (5, 32), (10_000, 33)]),
        ];
        let (image, offsets) = VocabularyImage::new(&shards).unwrap();
        assert_eq!(image.key_count(), 6);
        let vocabulary = open(&image, temp.path());

        for (shard, expected) in shards.iter().enumerate() {
            assert_eq!(vocabulary.shard_key_count(shard), expected.len());
            assert_eq!(offsets[shard].len(), expected.len());
            let mut keys = expected.iter().map(|entry| entry.key).collect::<Vec<_>>();
            keys.sort_unstable_by_key(|key| (block_slot(*key, vocabulary.sub_blocks()), *key));
            assert_eq!(vocabulary.shard_keys(shard), keys, "shard {shard}");
            for (index, key) in keys.iter().enumerate() {
                assert_eq!(vocabulary.offset_index(shard, *key), Some(index));
                let expected_offset = expected
                    .iter()
                    .find(|entry| entry.key == *key)
                    .expect("expected entry")
                    .postings_offset;
                assert_eq!(
                    lookup(&vocabulary, &offsets, shard, *key),
                    Some(expected_offset)
                );
            }
        }
        assert_eq!(lookup(&vocabulary, &offsets, 2, 10_000), Some(33));
        assert_eq!(vocabulary.offset_index(1, 10_000), None);
        assert_eq!(vocabulary.offset_index(0, 4), None);
    }

    /// The point of the split: a key arriving in one block leaves every other
    /// block's bytes — and so its file name — untouched.
    #[test]
    fn one_new_key_rewrites_exactly_one_block() {
        let keys = spread_keys(4_000)
            .into_iter()
            .map(|key| (key, 1u32))
            .collect::<Vec<_>>();
        let (before, _) = VocabularyImage::build(&[entries(&keys)], 8).unwrap();
        assert!(before.block_count() > 1, "the fixture has to span blocks");

        let mut extended = keys.clone();
        extended.push((spread_keys(1)[0] | 1 << 63, 2));
        let (after, _) = VocabularyImage::build(&[entries(&extended)], 8).unwrap();

        let before_names = before
            .block_files()
            .into_iter()
            .map(|(name, _)| name)
            .collect::<Vec<_>>();
        let after_names = after
            .block_files()
            .into_iter()
            .map(|(name, _)| name)
            .collect::<Vec<_>>();
        let rewritten = before_names
            .iter()
            .filter(|name| !after_names.contains(name))
            .count();
        assert_eq!(
            rewritten,
            1,
            "one new key changes one block; before {} after {}",
            before_names.len(),
            after_names.len()
        );
        assert_ne!(
            before.file_name().unwrap(),
            after.file_name().unwrap(),
            "the directory names the blocks, so it moves with them"
        );
    }

    #[test]
    fn vocabulary_names_its_own_bytes_and_rejects_a_truncated_file() {
        let temp = tempfile::tempdir().unwrap();
        let (first, _) = VocabularyImage::new(&[entries(&[(1, 10), (2, 11)])]).unwrap();
        let (second, _) = VocabularyImage::new(&[entries(&[(1, 20), (3, 21)])]).unwrap();
        let first_artifact = first.write(temp.path()).unwrap();
        let second_artifact = second.write(temp.path()).unwrap();
        assert_ne!(first_artifact.name, second_artifact.name);
        assert_eq!(first_artifact.name, first.file_name().unwrap());

        // A block cut short after the snapshot was opened is caught the first time a
        // probe lands in it, and a truncated directory is caught when the vocabulary
        // is opened at all.
        let (block_name, block_bytes) = first.block_files().remove(0);
        let block_path = temp.path().join(block_name);
        fs::write(&block_path, &block_bytes[..block_bytes.len() - 1]).unwrap();
        let vocabulary = Vocabulary::open(&temp.path().join(&first_artifact.name)).expect("open");
        let truncated = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            vocabulary.offset_index(0, 1)
        }));
        assert!(
            truncated.is_err(),
            "a probe into a truncated block must fail loudly"
        );
        fs::write(&block_path, block_bytes).unwrap();
        assert!(Vocabulary::open(&temp.path().join(&first_artifact.name)).is_ok());

        // A directory is named after its bytes, so a short one is checked against
        // its own name first and then against the lengths its header declares.
        let directory = first.encode().unwrap();
        let short = &directory[..directory.len() - 1];
        let short_path = temp.path().join(super::directory_name(short));
        fs::write(&short_path, short).unwrap();
        assert!(
            Vocabulary::open(&short_path).is_err(),
            "a truncated directory must not open"
        );

        let misnamed = temp.path().join("vocabdir-000000000000000000000000.bin");
        fs::write(&misnamed, &directory).unwrap();
        assert!(
            Vocabulary::open(&misnamed).is_err(),
            "a directory under another name must not open"
        );
    }

    #[test]
    fn an_existing_same_length_artifact_must_match_its_bytes() {
        let temp = tempfile::tempdir().unwrap();
        let name = super::block_name(b"original");
        fs::write(temp.path().join(&name), b"modified").unwrap();
        assert!(super::write_named_file(temp.path(), &name, b"original").is_err());
    }

    #[test]
    fn the_vocabulary_is_a_function_of_the_key_sets_alone() {
        // Two builds of the same keys with shifted postings: the offsets live in
        // the shard, so the vocabulary has to come out byte identical.
        let (first, first_offsets) =
            VocabularyImage::new(&[entries(&[(1, 10), (2, 11)]), entries(&[(2, 20)])]).unwrap();
        let (second, second_offsets) =
            VocabularyImage::new(&[entries(&[(1, 40), (2, 41)]), entries(&[(2, 50)])]).unwrap();
        assert_eq!(first.encode().unwrap(), second.encode().unwrap());
        assert_eq!(first.file_name().unwrap(), second.file_name().unwrap());
        assert_eq!(
            first
                .block_files()
                .into_iter()
                .map(|(name, bytes)| (name, bytes.to_vec()))
                .collect::<Vec<_>>(),
            second
                .block_files()
                .into_iter()
                .map(|(name, bytes)| (name, bytes.to_vec()))
                .collect::<Vec<_>>(),
        );
        assert_ne!(first_offsets, second_offsets, "the offsets did move");

        // A new key in one shard moves the directory and the block it landed in.
        let (third, _) =
            VocabularyImage::new(&[entries(&[(1, 40), (2, 41), (3, 42)]), entries(&[(2, 50)])])
                .unwrap();
        assert_ne!(first.file_name().unwrap(), third.file_name().unwrap());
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
        let (image, offsets) =
            VocabularyImage::build(&[entries(&wide), entries(&narrow)], 1).unwrap();
        let vocabulary = open(&image, temp.path());

        assert_eq!(lookup(&vocabulary, &offsets, 1, 599 * 7 + 1), Some(999));
        assert_eq!(vocabulary.shard_keys(1).len(), 1);
        for (key, offset) in &wide {
            assert_eq!(lookup(&vocabulary, &offsets, 0, *key), Some(*offset));
        }
    }

    proptest! {
        /// The sparse layout is only sound if a bit test plus a rank lands on
        /// exactly the index a plain map would, from whichever block the key
        /// falls in. This compares every position of every shard against that map,
        /// including keys a shard does not post to and vocabularies wider than one
        /// rank superblock.
        #[test]
        fn sparse_slices_answer_exactly_like_a_map(
            key_pool in prop::collection::hash_set(0u64..4000, 1..600),
            shard_count in 1usize..6,
            sub_blocks in prop::sample::select(vec![1usize, 2, 4, 8]),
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
            let (image, offsets) = VocabularyImage::build(&shards, sub_blocks).unwrap();
            prop_assert_eq!(image.sub_blocks(), sub_blocks);
            let vocabulary = open(&image, temp.path());
            for (shard, map) in expected.iter().enumerate() {
                // The column the shard's dictionary would store holds exactly the
                // offsets of the keys the shard posts to, in global order.
                let mut keys = map.keys().copied().collect::<Vec<_>>();
                keys.sort_unstable_by_key(|key| (block_slot(*key, sub_blocks), *key));
                let column = keys
                    .iter()
                    .map(|key| *map.get(key).expect("offset"))
                    .collect::<Vec<_>>();
                prop_assert_eq!(column.clone(), offsets[shard].clone(), "shard {} column", shard);
                prop_assert_eq!(vocabulary.shard_keys(shard), keys.clone());

                for key in &keys {
                    prop_assert_eq!(
                        vocabulary.offset_index(shard, *key),
                        Some(
                            keys.iter()
                                .position(|candidate| candidate == key)
                                .expect("position")
                        ),
                        "shard {} key {}",
                        shard,
                        key
                    );
                    prop_assert_eq!(
                        lookup(&vocabulary, &offsets, shard, *key),
                        map.get(key).copied()
                    );
                }
            }
            for (shard, map) in expected.iter().enumerate() {
                for key in &keys {
                    if !map.contains_key(key) {
                        prop_assert_eq!(vocabulary.offset_index(shard, *key), None);
                    }
                }
            }
        }
    }

    /// The block split must not depend on how many shards or keys arrive: for a
    /// fixed key set, the block count is the smallest that reaches the target.
    #[test]
    fn the_block_split_tracks_the_key_count() {
        assert_eq!(sub_block_count(0), 1);
        assert_eq!(sub_block_count(VOCAB_BLOCK_TARGET_KEYS * 64), 1);
        assert_eq!(sub_block_count(VOCAB_BLOCK_TARGET_KEYS * 64 + 1), 2);
        assert_eq!(sub_block_count(VOCAB_BLOCK_TARGET_KEYS * 1024), 8);
        assert_eq!(
            sub_block_count(10_000_000),
            8,
            "the file count stays bounded"
        );
    }
}
