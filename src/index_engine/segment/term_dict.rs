use std::{
    collections::HashMap,
    fs::{self, File},
    io::{BufWriter, Cursor, Read, Seek, SeekFrom, Write},
    path::Path,
    sync::Arc,
};

use rayon::prelude::*;

use memmap2::Mmap;

use crate::{
    config::TokenizerMode,
    index_engine::{
        config::PostingTokenizerConfig,
        segment::{advise_mmap_random, encoded_posting_len, Vocabulary},
        writer::IndexDocument,
    },
    tokenizer::{create, fold, TokenizerOptions},
    AppError, Result,
};

pub(crate) const TERM_DICT_MAGIC: &[u8; 8] = b"CGTERM03";
pub(crate) const TERM_DICT_VERSION: u32 = 7;
const POSTING_GRAM_LEN: usize = 3;
const TERM_FLAGS_OFFSET: u64 = 12;
const TERM_COUNT_OFFSET: u64 = 16;
const TERM_SHARD_OFFSET: u64 = 20;
const TERM_DICT_BUCKET_COUNT: usize = 64;
/// magic + version + flags + key count + shard index + bucket counts.
pub(crate) const TERM_DICT_HEADER_LEN: usize = 24 + TERM_DICT_BUCKET_COUNT * 4;
pub(crate) const TERM_DICT_ENTRY_LEN: usize = 12;
/// The dictionary carries no keys and defers to the snapshot vocabulary; what it
/// does carry is its own four-byte postings offset per key.
pub(crate) const TERM_FLAG_EXTERNAL: u32 = 1;
/// Width of one entry of a shard's offset column.
pub(crate) const TERM_DICT_EXTERNAL_ENTRY_LEN: usize = 4;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TermDictionaryStats {
    pub key_count: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TermDictEntry {
    pub key: u64,
    pub postings_offset: u32,
}

/// A segment's view of its term dictionary.
///
/// A self-contained segment (overlay, delta, merge output) stores its keys and
/// offsets inline. A shard of a base snapshot defers the *keys* to the snapshot
/// [`Vocabulary`] and keeps only its own offset column, one `u32` per key it posts
/// to, so the shards never duplicate the key table and the vocabulary never moves
/// when only postings move.
#[derive(Debug)]
pub struct TermDictionary {
    source: DictionarySource,
    count: usize,
}

#[derive(Debug)]
enum DictionarySource {
    Inline {
        mmap: Mmap,
        /// Boxed because the inline variant also owns the mapping and would
        /// otherwise dwarf the shared-vocabulary variant.
        bucket_ranges: Box<[(usize, usize); TERM_DICT_BUCKET_COUNT]>,
    },
    External {
        vocabulary: Arc<Vocabulary>,
        shard: usize,
        /// The shard's own offset column, indexed by the vocabulary's rank.
        mmap: Mmap,
    },
}

pub(crate) fn build_posting_lists(
    documents: &[IndexDocument],
    tokenizer: &PostingTokenizerConfig,
) -> HashMap<u64, Vec<u32>> {
    let mut posting_lists = HashMap::<u64, Vec<u32>>::new();

    let document_terms = documents
        .par_iter()
        .map(|document| {
            let mut unique_terms =
                collect_document_posting_terms(&document.source_bytes, tokenizer)
                    .into_iter()
                    .collect::<Vec<_>>();
            unique_terms.sort_unstable();
            unique_terms.dedup();
            unique_terms
        })
        .collect::<Vec<_>>();

    for (doc_id, unique_terms) in document_terms.into_iter().enumerate() {
        for term in unique_terms {
            posting_lists.entry(term).or_default().push(doc_id as u32);
        }
    }

    posting_lists
}

pub(crate) fn collect_document_posting_terms(
    bytes: &[u8],
    tokenizer: &PostingTokenizerConfig,
) -> Vec<u64> {
    let text = String::from_utf8_lossy(bytes);
    collect_document_posting_terms_from_text(&text, tokenizer)
}

pub(crate) fn collect_document_posting_terms_from_text(
    text: &str,
    tokenizer: &PostingTokenizerConfig,
) -> Vec<u64> {
    collect_posting_terms(text, tokenizer, true)
}

pub(crate) fn collect_query_posting_terms(
    literal: &str,
    tokenizer: &PostingTokenizerConfig,
) -> Vec<u64> {
    collect_posting_terms(literal, tokenizer, false)
}

/// Documents and query literals are folded by the same function before
/// tokenization, which is what keeps the folded literal visible in the folded
/// document. Both sides must call [`fold`] here and nothing else.
fn collect_posting_terms(
    text: &str,
    tokenizer: &PostingTokenizerConfig,
    document_mode: bool,
) -> Vec<u64> {
    let folded = fold(text);
    match tokenizer.mode {
        TokenizerMode::Trigram => extract_trigram_terms(&folded),
        TokenizerMode::SparseNgram => sparse_token_hashes(&folded, tokenizer, document_mode),
    }
}

fn sparse_token_hashes(
    folded: &str,
    tokenizer: &PostingTokenizerConfig,
    document_mode: bool,
) -> Vec<u64> {
    let tokenizer = create(
        tokenizer.mode,
        TokenizerOptions {
            min_sparse_len: tokenizer.min_sparse_len,
            max_sparse_len: tokenizer.max_sparse_len,
        },
    );
    let mut hashes = Vec::new();
    if document_mode {
        tokenizer.collect_document_token_hashes(folded, &mut hashes);
    } else {
        tokenizer.collect_query_token_hashes(folded, &mut hashes);
    }
    hashes
}

fn extract_trigram_terms(folded: &str) -> Vec<u64> {
    let bytes = folded.as_bytes();
    if bytes.len() < POSTING_GRAM_LEN {
        return Vec::new();
    }

    bytes
        .windows(POSTING_GRAM_LEN)
        .map(hash_trigram_window)
        .collect()
}

pub(crate) fn write_term_dict_file<V: AsRef<[u32]>>(
    path: &Path,
    posting_lists: &HashMap<u64, V>,
) -> Result<()> {
    let mut buffer = Vec::new();
    buffer.write_all(TERM_DICT_MAGIC)?;
    write_u32(&mut buffer, TERM_DICT_VERSION)?;
    write_u32(&mut buffer, 0)?;
    let bucket_counts = posting_key_buckets(posting_lists)
        .iter()
        .map(Vec::len)
        .collect::<Vec<_>>();
    let key_count = bucket_counts.iter().sum::<usize>();
    write_u32(
        &mut buffer,
        u32::try_from(key_count).map_err(|_| {
            AppError::ValueOutOfRange("term dictionary key count exceeds u32 range".into())
        })?,
    )?;
    write_u32(&mut buffer, 0)?;
    for bucket_count in bucket_counts {
        write_u32(
            &mut buffer,
            u32::try_from(bucket_count).map_err(|_| {
                AppError::ValueOutOfRange("term dictionary bucket size exceeds u32 range".into())
            })?,
        )?;
    }
    let mut postings_offset = 16u32;
    for key in ordered_posting_keys(posting_lists) {
        write_u64(&mut buffer, key)?;
        write_u32(&mut buffer, postings_offset)?;
        let doc_ids = posting_lists
            .get(&key)
            .ok_or_else(|| AppError::InvalidIndex("posting key missing during write".into()))?;
        let posting_bytes = 4usize
            .checked_add(encoded_posting_len(doc_ids.as_ref())?)
            .ok_or_else(|| AppError::ValueOutOfRange("posting size exceeds usize range".into()))?;
        let posting_bytes = u32::try_from(posting_bytes)
            .map_err(|_| AppError::ValueOutOfRange("posting size exceeds u32 range".into()))?;
        postings_offset = postings_offset
            .checked_add(posting_bytes)
            .ok_or_else(|| AppError::ValueOutOfRange("postings offset exceeds u32 range".into()))?;
    }
    fs::write(path, buffer)?;
    Ok(())
}

/// The dictionary a shard of a sharded snapshot stores: its key count, the slice of
/// the snapshot vocabulary it posts through, and its own postings offsets in
/// global position order. Its bytes depend only on the shard's own documents, so a
/// shard that did not change stays byte identical across builds.
pub(crate) fn write_external_term_dict(
    path: &Path,
    shard_index: u32,
    offsets: &[u32],
) -> Result<()> {
    fs::write(path, external_term_dict_bytes(shard_index, offsets)?)?;
    Ok(())
}

pub(crate) fn external_term_dict_bytes(shard_index: u32, offsets: &[u32]) -> Result<Vec<u8>> {
    let mut buffer =
        Vec::with_capacity(TERM_DICT_HEADER_LEN + TERM_DICT_EXTERNAL_ENTRY_LEN * offsets.len());
    buffer.write_all(TERM_DICT_MAGIC)?;
    write_u32(&mut buffer, TERM_DICT_VERSION)?;
    write_u32(&mut buffer, TERM_FLAG_EXTERNAL)?;
    write_u32(
        &mut buffer,
        u32::try_from(offsets.len()).map_err(|_| {
            AppError::ValueOutOfRange("term dictionary key count exceeds u32 range".into())
        })?,
    )?;
    write_u32(&mut buffer, shard_index)?;
    for _ in 0..TERM_DICT_BUCKET_COUNT {
        write_u32(&mut buffer, 0)?;
    }
    for offset in offsets {
        write_u32(&mut buffer, *offset)?;
    }
    Ok(buffer)
}

pub(crate) fn external_term_dict_offset(mmap: &[u8], index: usize) -> u32 {
    let start = TERM_DICT_HEADER_LEN + TERM_DICT_EXTERNAL_ENTRY_LEN * index;
    u32::from_le_bytes(mmap[start..start + 4].try_into().expect("offset"))
}

pub(crate) fn ordered_posting_keys<V>(posting_lists: &HashMap<u64, V>) -> Vec<u64> {
    posting_key_buckets(posting_lists)
        .into_iter()
        .flatten()
        .collect()
}

pub(crate) struct TermDictStreamWriter {
    writer: BufWriter<File>,
    key_count: u32,
    bucket_counts: [u32; TERM_DICT_BUCKET_COUNT],
}

impl TermDictStreamWriter {
    pub(crate) fn create(path: &Path) -> Result<Self> {
        let mut writer = BufWriter::new(File::create(path)?);
        writer.write_all(TERM_DICT_MAGIC)?;
        write_u32_to(&mut writer, TERM_DICT_VERSION)?;
        write_u32_to(&mut writer, 0)?;
        write_u32_to(&mut writer, 0)?;
        write_u32_to(&mut writer, 0)?;
        for _ in 0..TERM_DICT_BUCKET_COUNT {
            write_u32_to(&mut writer, 0)?;
        }
        Ok(Self {
            writer,
            key_count: 0,
            bucket_counts: [0; TERM_DICT_BUCKET_COUNT],
        })
    }

    pub(crate) fn push_entry(&mut self, key: u64, postings_offset: u32) -> Result<()> {
        write_u64_to(&mut self.writer, key)?;
        write_u32_to(&mut self.writer, postings_offset)?;
        self.key_count = self.key_count.checked_add(1).ok_or_else(|| {
            AppError::ValueOutOfRange("term dictionary key count exceeds u32 range".into())
        })?;
        let bucket_id = term_dict_bucket_id(key);
        self.bucket_counts[bucket_id] =
            self.bucket_counts[bucket_id]
                .checked_add(1)
                .ok_or_else(|| {
                    AppError::ValueOutOfRange(
                        "term dictionary bucket size exceeds u32 range".into(),
                    )
                })?;
        Ok(())
    }

    pub(crate) fn finish(mut self) -> Result<()> {
        self.writer.flush()?;
        self.writer.seek(SeekFrom::Start(TERM_COUNT_OFFSET))?;
        write_u32_to(&mut self.writer, self.key_count)?;
        self.writer.seek(SeekFrom::Current(4))?;
        for bucket_count in self.bucket_counts {
            write_u32_to(&mut self.writer, bucket_count)?;
        }
        self.writer.seek(SeekFrom::End(0))?;
        self.writer.flush()?;
        Ok(())
    }
}

pub(crate) fn read_term_dict_file(path: &Path) -> Result<Vec<TermDictEntry>> {
    read_term_dict_entries(path, None)
}

/// Every entry of a dictionary, whichever way it stores them. `vocabulary` is
/// required for a shard of a sharded snapshot and ignored for a self-contained
/// segment.
pub(crate) fn read_term_dict_entries(
    path: &Path,
    vocabulary: Option<&Arc<Vocabulary>>,
) -> Result<Vec<TermDictEntry>> {
    let bytes = fs::read(path)?;
    let header = TermDictionary::parse_header(&bytes, path)?;
    match header.shard_index {
        Some(shard) => {
            let shard = shard as usize;
            let vocabulary = vocabulary.ok_or_else(|| {
                AppError::InvalidIndex(format!(
                    "segment dictionary {} is a shard of a sharded snapshot, so it needs the snapshot vocabulary",
                    path.display()
                ))
            })?;
            if shard >= vocabulary.shard_count() {
                return Err(AppError::InvalidIndex(format!(
                    "segment dictionary {} names shard {shard} of a {}-shard vocabulary",
                    path.display(),
                    vocabulary.shard_count()
                )));
            }
            if vocabulary.shard_key_count(shard) != header.count {
                return Err(AppError::InvalidIndex(format!(
                    "segment dictionary {} declares {} keys but its vocabulary slice has {}",
                    path.display(),
                    header.count,
                    vocabulary.shard_key_count(shard)
                )));
            }
            let mut entries = Vec::with_capacity(header.count);
            for (index, key) in vocabulary.shard_keys(shard).into_iter().enumerate() {
                entries.push(TermDictEntry {
                    key,
                    postings_offset: external_term_dict_offset(&bytes, index),
                });
            }
            Ok(entries)
        }
        None => {
            let mut cursor = Cursor::new(bytes.as_slice());
            cursor.set_position(TERM_DICT_HEADER_LEN as u64);
            let mut entries = Vec::with_capacity(header.count);
            for _ in 0..header.count {
                entries.push(TermDictEntry {
                    key: read_u64(&mut cursor)?,
                    postings_offset: read_u32(&mut cursor)?,
                });
            }
            Ok(entries)
        }
    }
}

pub(crate) struct TermDictHeader {
    count: usize,
    /// `Some` when the dictionary defers to the snapshot vocabulary.
    pub(crate) shard_index: Option<u32>,
}

impl TermDictionary {
    /// Open a self-contained dictionary. A shard of a sharded snapshot needs
    /// [`Self::open_with`], because its keys and offsets live in the vocabulary.
    pub fn open(path: &Path) -> Result<Self> {
        Self::open_with(path, None)
    }

    pub fn open_with(path: &Path, vocabulary: Option<Arc<Vocabulary>>) -> Result<Self> {
        let file = File::open(path)?;
        let mmap = unsafe { Mmap::map(&file)? };
        advise_mmap_random(&mmap);
        let header = Self::parse_header(&mmap, path)?;
        let shard_index = header.shard_index;
        let source = match shard_index {
            Some(shard) => {
                let vocabulary = vocabulary.ok_or_else(|| {
                    AppError::InvalidIndex(format!(
                        "segment dictionary {} is a shard of a sharded snapshot, so it needs the snapshot vocabulary",
                        path.display()
                    ))
                })?;
                let shard = shard as usize;
                if shard >= vocabulary.shard_count() {
                    return Err(AppError::InvalidIndex(format!(
                        "segment dictionary {} names shard {shard} of a {}-shard vocabulary",
                        path.display(),
                        vocabulary.shard_count()
                    )));
                }
                if vocabulary.shard_key_count(shard) != header.count {
                    return Err(AppError::InvalidIndex(format!(
                        "segment dictionary {} declares {} keys but its vocabulary slice has {}",
                        path.display(),
                        header.count,
                        vocabulary.shard_key_count(shard)
                    )));
                }
                DictionarySource::External {
                    vocabulary,
                    shard,
                    mmap,
                }
            }
            None => DictionarySource::Inline {
                bucket_ranges: Self::bucket_ranges(&mmap)?.into(),
                mmap,
            },
        };
        Ok(Self {
            source,
            count: header.count,
        })
    }

    pub(crate) fn parse_header(bytes: &[u8], path: &Path) -> Result<TermDictHeader> {
        if bytes.len() < TERM_DICT_HEADER_LEN {
            return Err(AppError::InvalidIndex(format!(
                "term dict {} is short: {} bytes",
                path.display(),
                bytes.len()
            )));
        }
        if &bytes[..8] != TERM_DICT_MAGIC {
            return Err(AppError::InvalidIndex("term dict magic mismatch".into()));
        }
        let version = u32::from_le_bytes(bytes[8..12].try_into().expect("version"));
        if version != TERM_DICT_VERSION {
            return Err(AppError::InvalidIndex(format!(
                "unsupported term dict version: {version}"
            )));
        }
        let flags = u32::from_le_bytes(bytes[12..16].try_into().expect("flags"));
        let count = u32::from_le_bytes(bytes[16..20].try_into().expect("key count")) as usize;
        let shard_index = u32::from_le_bytes(bytes[20..24].try_into().expect("shard index"));
        if flags & TERM_FLAG_EXTERNAL == 0 {
            let expected_len = TERM_DICT_HEADER_LEN
                .checked_add(count.checked_mul(TERM_DICT_ENTRY_LEN).ok_or_else(|| {
                    AppError::ValueOutOfRange("term dict size exceeds usize range".into())
                })?)
                .ok_or_else(|| {
                    AppError::ValueOutOfRange("term dict size exceeds usize range".into())
                })?;
            if bytes.len() != expected_len {
                return Err(AppError::InvalidIndex(format!(
                    "term dict size mismatch: expected {expected_len} bytes, got {}",
                    bytes.len()
                )));
            }
            return Ok(TermDictHeader {
                count,
                shard_index: None,
            });
        }
        let expected_len = TERM_DICT_HEADER_LEN
            .checked_add(
                count
                    .checked_mul(TERM_DICT_EXTERNAL_ENTRY_LEN)
                    .ok_or_else(|| {
                        AppError::ValueOutOfRange("term dict size exceeds usize range".into())
                    })?,
            )
            .ok_or_else(|| {
                AppError::ValueOutOfRange("term dict size exceeds usize range".into())
            })?;
        if bytes.len() != expected_len {
            return Err(AppError::InvalidIndex(format!(
                "external term dict must be {expected_len} bytes, got {}",
                bytes.len()
            )));
        }
        Ok(TermDictHeader {
            count,
            shard_index: Some(shard_index),
        })
    }

    fn bucket_ranges(mmap: &[u8]) -> Result<[(usize, usize); TERM_DICT_BUCKET_COUNT]> {
        let count = u32::from_le_bytes(mmap[16..20].try_into().expect("key count")) as usize;
        let mut bucket_ranges = [(0usize, 0usize); TERM_DICT_BUCKET_COUNT];
        let mut cursor_index = 0usize;
        for (bucket, range) in bucket_ranges.iter_mut().enumerate() {
            let start = 24 + bucket * 4;
            let bucket_count =
                u32::from_le_bytes(mmap[start..start + 4].try_into().expect("bucket")) as usize;
            *range = (cursor_index, cursor_index + bucket_count);
            cursor_index += bucket_count;
        }
        if cursor_index != count {
            return Err(AppError::InvalidIndex(format!(
                "term dict bucket count mismatch: expected {count}, got {cursor_index}"
            )));
        }
        Ok(bucket_ranges)
    }

    pub fn len(&self) -> usize {
        self.count
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.count == 0
    }

    pub fn postings_offset(&self, key: u64) -> Option<u32> {
        match &self.source {
            DictionarySource::External {
                vocabulary,
                shard,
                mmap,
            } => {
                let index = vocabulary.offset_index(*shard, key)?;
                Some(external_term_dict_offset(mmap, index))
            }
            DictionarySource::Inline {
                mmap,
                bucket_ranges,
            } => {
                let (mut left, mut right) = bucket_ranges[term_dict_bucket_id(key)];
                while left < right {
                    let mid = left + (right - left) / 2;
                    let start = TERM_DICT_HEADER_LEN + mid * TERM_DICT_ENTRY_LEN;
                    let entry_key =
                        u64::from_le_bytes(mmap[start..start + 8].try_into().expect("entry key"));
                    match entry_key.cmp(&key) {
                        std::cmp::Ordering::Less => left = mid + 1,
                        std::cmp::Ordering::Greater => right = mid,
                        std::cmp::Ordering::Equal => {
                            return Some(u32::from_le_bytes(
                                mmap[start + 8..start + 12]
                                    .try_into()
                                    .expect("entry offset"),
                            ))
                        }
                    }
                }
                None
            }
        }
    }
}

fn write_u32(buffer: &mut Vec<u8>, value: u32) -> Result<()> {
    buffer.write_all(&value.to_le_bytes())?;
    Ok(())
}

fn write_u64(buffer: &mut Vec<u8>, value: u64) -> Result<()> {
    buffer.write_all(&value.to_le_bytes())?;
    Ok(())
}

fn write_u32_to(writer: &mut impl Write, value: u32) -> Result<()> {
    writer.write_all(&value.to_le_bytes())?;
    Ok(())
}

fn write_u64_to(writer: &mut impl Write, value: u64) -> Result<()> {
    writer.write_all(&value.to_le_bytes())?;
    Ok(())
}

fn read_u32(cursor: &mut Cursor<&[u8]>) -> Result<u32> {
    let mut bytes = [0u8; 4];
    cursor.read_exact(&mut bytes)?;
    Ok(u32::from_le_bytes(bytes))
}

fn read_u64(cursor: &mut Cursor<&[u8]>) -> Result<u64> {
    let mut bytes = [0u8; 8];
    cursor.read_exact(&mut bytes)?;
    Ok(u64::from_le_bytes(bytes))
}

/// The bucket a key is filed under, mixed so that neighbouring keys do not share
/// one. The vocabulary uses the same mix for its sub-blocks, so it reads the mixed
/// value once instead of recomputing it.
pub(crate) fn key_bucket_mix(key: u64) -> u64 {
    key ^ (key >> 33) ^ (key >> 17)
}

pub(crate) fn term_dict_bucket_id(key: u64) -> usize {
    (key_bucket_mix(key) as usize) % TERM_DICT_BUCKET_COUNT
}

fn posting_key_buckets<V>(posting_lists: &HashMap<u64, V>) -> Vec<Vec<u64>> {
    let mut buckets = vec![Vec::new(); TERM_DICT_BUCKET_COUNT];
    for key in posting_lists.keys().copied() {
        buckets[term_dict_bucket_id(key)].push(key);
    }
    for bucket in &mut buckets {
        bucket.sort_unstable();
    }
    buckets
}

fn hash_trigram_window(window: &[u8]) -> u64 {
    debug_assert_eq!(window.len(), POSTING_GRAM_LEN);
    let mut bytes = [0u8; 8];
    bytes[..POSTING_GRAM_LEN].copy_from_slice(window);
    u64::from_le_bytes(bytes)
}

#[cfg(test)]
mod tests {
    use super::{
        collect_document_posting_terms, collect_query_posting_terms, write_term_dict_file,
        TermDictionary,
    };
    use crate::{index_engine::config::PostingTokenizerConfig, TokenizerMode};
    use std::collections::HashMap;
    use tempfile::TempDir;

    fn sparse_tokenizer() -> PostingTokenizerConfig {
        PostingTokenizerConfig {
            mode: TokenizerMode::SparseNgram,
            min_sparse_len: 3,
            max_sparse_len: 8,
        }
    }

    #[test]
    fn sparse_documents_emit_build_all_tokens_while_queries_use_covering_tokens() {
        let tokenizer = sparse_tokenizer();
        let document_terms = collect_document_posting_terms(b"getUserById", &tokenizer);
        let query_terms = collect_query_posting_terms("getUserById", &tokenizer);

        assert!(!document_terms.is_empty());
        assert!(!query_terms.is_empty());
        assert!(document_terms.len() > query_terms.len());
        for term in &query_terms {
            assert!(document_terms.contains(term));
        }
    }

    #[test]
    fn mmap_term_dictionary_binary_searches_offsets() {
        let temp = TempDir::new().expect("temp dir");
        let path = temp.path().join("term_dict.bin");
        let posting_lists = HashMap::from([
            (11u64, vec![1u32, 3u32]),
            (22u64, vec![2u32]),
            (33u64, vec![4u32, 5u32, 6u32]),
        ]);
        write_term_dict_file(&path, &posting_lists).expect("write term dict");

        let dict = TermDictionary::open(&path).expect("open term dict");
        assert_eq!(dict.len(), 3);
        assert_eq!(dict.postings_offset(11), Some(16));
        assert_eq!(dict.postings_offset(22), Some(23));
        assert_eq!(dict.postings_offset(33), Some(29));
        assert_eq!(dict.postings_offset(44), None);
    }
}
