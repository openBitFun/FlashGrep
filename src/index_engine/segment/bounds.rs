//! Machine checked half of `docs/index_complexity_bounds.md`.
//!
//! The document states size identities for the three segment files and two
//! per-document bounds. Prose drifts away from code, so every lemma that can be
//! checked is checked here against the writers that produce the files, reusing
//! the writer's own helpers instead of a copy of their arithmetic: an encoded
//! source is measured by running `write_source_bytes`, and a posting list by
//! running `encoded_posting_len`.

use std::{collections::HashMap, collections::HashSet, fs, path::Path, sync::Arc};

use proptest::prelude::*;
use tempfile::TempDir;

use crate::{
    config::{BuildConfig, CorpusMode},
    index_engine::{
        config::{EngineConfig, PostingTokenizerConfig},
        segment::{
            build_posting_lists, collect_document_posting_terms, encoded_posting_len,
            write_postings_file, write_segment_documents, write_source_bytes, write_term_dict_file,
            DOCS_FILE,
        },
        workspace::{WorkspaceOverlayIndex, WorkspaceOverlaySnapshotState},
        writer::{IndexDocument, IndexEngine},
        DocKey, RepoId, ShardId,
    },
    search_engine::SearchDocument,
    tokenizer::fold,
    TokenizerMode,
};

/// `CGTERM01` + version + key count, then one `u32` per bucket.
// v6 header: magic, version, flags, key count, shard index, bucket counts.
const TERM_DICT_HEADER_LEN: u64 = 24 + 64 * 4;
/// One 8-byte term key and one 4-byte posting offset.
const TERM_DICT_ENTRY_LEN: u64 = 12;
/// `CGTERM01` + version + term count, then one `u32` length and one encoding
/// byte per term.
const POSTINGS_HEADER_LEN: u64 = 16;
const POSTING_LENGTH_PREFIX_LEN: u64 = 4;
/// `CGDOCS01` + version + document count, then fixed-width records, then the
/// encoded sources.
const DOCS_HEADER_LEN: u64 = 16;
const DOC_RECORD_LEN: u64 = 72;

fn sparse_tokenizer(min_sparse_len: usize, max_sparse_len: usize) -> PostingTokenizerConfig {
    PostingTokenizerConfig {
        mode: TokenizerMode::SparseNgram,
        min_sparse_len,
        max_sparse_len,
    }
}

fn index_document(path: &str, payload: &str) -> IndexDocument {
    IndexDocument {
        key: DocKey {
            repo_id: RepoId("repo".into()),
            logical_path: path.to_string(),
        },
        repo_id: RepoId("repo".into()),
        logical_path: path.to_string(),
        file_name: path.to_string(),
        language: None,
        size: payload.len() as u64,
        modified_at: 0,
        content_hash: [0; 32],
        source_bytes: Arc::from(payload.as_bytes()),
    }
}

fn fixture_documents() -> Vec<IndexDocument> {
    [
        ("alpha.txt", "getUserById returns the user record"),
        (
            "beta.txt",
            "ΛΟΓΟΣ ΣΥΣΤΗΜΑ the final sigma decides nothing here",
        ),
        ("gamma.txt", "getUserByIdΑΣΣ and getUserById again"),
    ]
    .into_iter()
    .map(|(path, payload)| index_document(path, payload))
    .collect()
}

/// Lemma 3: the term dictionary is a constant header plus twelve bytes per key,
/// independent of how long the postings are.
#[test]
fn term_dict_bytes_follow_the_key_count() {
    let temp = TempDir::new().expect("temp dir");
    let path = temp.path().join("term_dict.bin");
    let documents = fixture_documents();
    let posting_lists = build_posting_lists(&documents, &sparse_tokenizer(3, 8));
    write_term_dict_file(&path, &posting_lists).expect("write term dict");

    let bytes = fs::metadata(&path).expect("stat term dict").len();
    let keys = posting_lists.len() as u64;
    assert_eq!(
        bytes,
        TERM_DICT_HEADER_LEN + TERM_DICT_ENTRY_LEN * keys,
        "term dictionary size must not depend on posting lengths"
    );
}

/// Lemma 4: the posting file is a constant header plus, per term, a four-byte
/// length, a one-byte encoding tag and the encoded document ids.
#[test]
fn posting_file_bytes_follow_the_encoded_lengths() {
    let temp = TempDir::new().expect("temp dir");
    let path = temp.path().join("postings.bin");
    let documents = fixture_documents();
    let posting_lists = build_posting_lists(&documents, &sparse_tokenizer(3, 8));
    write_postings_file(&path, &posting_lists).expect("write postings");

    let mut expected = POSTINGS_HEADER_LEN;
    for doc_ids in posting_lists.values() {
        expected += POSTING_LENGTH_PREFIX_LEN;
        expected += encoded_posting_len(doc_ids).expect("encoded posting length") as u64;
    }

    let bytes = fs::metadata(&path).expect("stat postings").len();
    assert_eq!(bytes, expected);
}

/// Lemma 5: the document file is a constant header, a fixed-width record per
/// document, and the encoded sources appended after them.
#[test]
fn document_file_bytes_follow_the_record_layout() {
    let temp = TempDir::new().expect("temp dir");
    let documents = fixture_documents();
    write_segment_documents(temp.path(), &documents).expect("write documents");

    let mut encoded_sources = 0u64;
    for document in &documents {
        // Reuse the writer's encoder so compression and its header stay in the
        // one place that defines them.
        let mut scratch = Vec::new();
        write_source_bytes(&mut scratch, &document.source_bytes).expect("encode source");
        encoded_sources += scratch.len() as u64;
    }

    let bytes = fs::metadata(temp.path().join(DOCS_FILE))
        .expect("stat documents")
        .len();
    assert_eq!(
        bytes,
        DOCS_HEADER_LEN + DOC_RECORD_LEN * documents.len() as u64 + encoded_sources
    );
}

/// Corollary of lemma 4: a delta varint of a `u32` is at most five bytes, so a
/// term with `df` documents costs at most `5 + 5 * df` bytes on disk. This is
/// the step that turns the identity into the upper bound used by the theorem.
#[test]
fn posting_payloads_stay_below_five_bytes_per_document() {
    for df in [1usize, 2, 3, 63, 64, 127, 128, 1000, 100_000] {
        let doc_ids = (0..df as u32).collect::<Vec<_>>();
        let encoded = encoded_posting_len(&doc_ids).expect("encoded posting length");
        assert!(
            encoded <= 1 + 5 * df,
            "posting list of {df} documents encoded to {encoded} bytes"
        );
    }
}

/// Lemma 2: a document emits at most one interval per (left bigram, length in
/// the window) pair, so its term count is bounded by the length of the text it
/// is actually tokenized in. That text is the folded document, not the source:
/// "İİ" is two characters but folds to four, which is why lemma 1 has to be a
/// length bound and not only a linear-time claim.
#[test]
fn document_terms_stay_within_the_interval_bound() {
    // Every left bigram offers at most one right edge per window length, and the
    // window length itself is bounded by the configured span.
    for (min_sparse_len, max_sparse_len) in [(3usize, 8usize), (5, 16), (3, 3), (5, 5)] {
        let tokenizer = sparse_tokenizer(min_sparse_len, max_sparse_len);
        let window =
            max_sparse_len.saturating_sub(2).max(1) - min_sparse_len.saturating_sub(2).max(1) + 1;
        for payload in [
            "",
            "a",
            "getUserById",
            "getUserById and then getUserById again",
            "ΛΟΓΟΣ ΣΥΣΤΗΜΑ ΛΟΓΟΣ",
            "the quick brown fox jumps over the lazy dog",
            "İİ",
        ] {
            let char_len = fold(payload).chars().count();
            let terms = collect_document_posting_terms(payload.as_bytes(), &tokenizer);
            let bound = char_len.saturating_sub(1) * window;
            assert!(
                terms.len() <= bound,
                "{:?} emitted {} terms for {char_len} folded characters with window {window}",
                payload,
                terms.len()
            );
        }
    }
}

proptest! {
    /// The interval bound is a statement about the enumeration, so it has to
    /// hold for arbitrary text and every window in the supported range, not just
    /// the fixtures above.
    #[test]
    fn document_terms_stay_within_the_interval_bound_on_any_text(
        payload in proptest::collection::vec(
            proptest::sample::select(vec![
                'a', 'b', 's', 'k', 'A', 'S', '_', ' ', '.', ':', '/', 'Α', 'Σ', 'σ', 'ς', 'İ',
                'ß', '日', '\u{0301}',
            ]),
            0..48,
        ).prop_map(|chars| chars.into_iter().collect::<String>()),
        min_sparse_len in 3usize..6,
        max_extra in 0usize..14,
    ) {
        let max_sparse_len = min_sparse_len + max_extra;
        let tokenizer = sparse_tokenizer(min_sparse_len, max_sparse_len);
        let window = max_sparse_len.saturating_sub(2).max(1)
            - min_sparse_len.saturating_sub(2).max(1)
            + 1;
        let folded_char_len = fold(&payload).chars().count();
        let terms = collect_document_posting_terms(payload.as_bytes(), &tokenizer);
        prop_assert!(
            terms.len() <= folded_char_len.saturating_sub(1) * window,
            "{} terms for {} folded characters with window {}",
            terms.len(),
            folded_char_len,
            window
        );
    }
}

/// The trigram mode is the other side of lemma 2: one term per window.
#[test]
fn trigram_document_terms_are_one_per_window() {
    let tokenizer = PostingTokenizerConfig {
        mode: TokenizerMode::Trigram,
        min_sparse_len: 3,
        max_sparse_len: 8,
    };
    for payload in ["", "ab", "abc", "getUserById", "ΛΟΓΟΣ"] {
        let terms = collect_document_posting_terms(payload.as_bytes(), &tokenizer);
        let expected = payload.len().saturating_sub(2);
        assert_eq!(
            terms.len(),
            expected,
            "{:?} should emit one trigram per byte window",
            payload
        );
    }
}

/// Lemma 8: the overlay is the same segment format, so a workspace total is the
/// sum of its segments plus the manifest. A base snapshot spreads documents over
/// a shard count derived from the corpus and every shard pays its own twelve-byte
/// term dictionary entry per key, which is why the workspace total cannot reuse
/// the single-segment bound with the global key count.
#[test]
fn overlay_segments_follow_the_same_identities() {
    let temp = TempDir::new().expect("temp dir");
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).expect("create repo");
    let config = overlay_build_config(&repo, temp.path());
    let overlay = WorkspaceOverlayIndex::new(
        IndexEngine::open(EngineConfig {
            shard_id: ShardId("overlay-bounds".into()),
            index_root: WorkspaceOverlayIndex::index_root(&config),
            tokenizer: PostingTokenizerConfig::from(&config),
            ..EngineConfig::default()
        })
        .expect("open overlay engine"),
    );

    let repo_id = RepoId("repo".into());
    let mut documents = HashMap::new();
    for index in 0..24 {
        let path = repo.join(format!("src/module{index}.rs"));
        documents.insert(
            path.to_string_lossy().into_owned(),
            SearchDocument::from_loaded_bytes(
                path.to_string_lossy().into_owned(),
                payload_len(index),
                1,
                Arc::<[u8]>::from(overlay_payload(index).into_bytes()),
            ),
        );
    }
    let snapshot =
        WorkspaceOverlaySnapshotState::from_paths(&repo_id, &repo, &documents, &HashSet::new())
            .expect("build overlay snapshot");
    overlay
        .rebuild_snapshot(&snapshot)
        .expect("publish overlay");

    let root = WorkspaceOverlayIndex::index_root(&config);
    let mut segments = 0u64;
    let mut term_dict_bytes = 0u64;
    let mut keys = 0u64;
    let mut postings_bytes = 0u64;
    let mut postings_entries = 0u64;
    let mut docs_bytes = 0u64;
    let mut documents_count = 0u64;
    let mut encoded_sources = 0u64;

    for dir in segment_dirs(&root) {
        segments += 1;
        let segment = read_segment_layout(&dir);
        assert_eq!(
            segment.term_dict_bytes,
            TERM_DICT_HEADER_LEN + TERM_DICT_ENTRY_LEN * segment.keys,
            "overlay term dictionary must keep the segment layout"
        );
        term_dict_bytes += segment.term_dict_bytes;
        keys += segment.keys;
        postings_bytes += segment.postings_bytes;
        postings_entries += segment.postings_entries;
        docs_bytes += segment.docs_bytes;
        documents_count += segment.documents;
        encoded_sources += segment.encoded_sources;
    }

    assert!(segments > 0, "the overlay should have published a segment");
    assert_eq!(documents_count, 24, "every overlay document is stored");

    // Lemma 5 holds on the overlay too, and it is where the source floor lives:
    // every document costs at least a tag and a length.
    assert_eq!(
        docs_bytes,
        DOCS_HEADER_LEN * segments + DOC_RECORD_LEN * documents_count + encoded_sources
    );
    assert!(
        encoded_sources >= 5 * documents_count,
        "each encoded source carries at least a tag and a length"
    );

    // Lemma 4 bounds the posting payload between one and five bytes per entry.
    let payload = postings_bytes - POSTINGS_HEADER_LEN * segments - 5 * keys;
    assert!(
        postings_entries <= payload && payload <= 5 * postings_entries,
        "{postings_entries} postings encoded into {payload} bytes"
    );

    // Theorem 2: the measured workspace equals the sum of its segments, the
    // general bound covers it, and with fewer than 128 documents per segment the
    // dense corollary should hit it exactly.
    let overhead = bytes_outside_segments(&root);
    let measured = term_dict_bytes + postings_bytes + docs_bytes + overhead;
    let bound = segments * (TERM_DICT_HEADER_LEN + POSTINGS_HEADER_LEN + DOCS_HEADER_LEN)
        + 17 * keys
        + 5 * postings_entries
        + DOC_RECORD_LEN * documents_count
        + encoded_sources
        + overhead;
    assert!(
        measured <= bound,
        "overlay measures {measured} bytes against a bound of {bound}"
    );
    let sharp = segments * (TERM_DICT_HEADER_LEN + POSTINGS_HEADER_LEN + DOCS_HEADER_LEN)
        + 17 * keys
        + postings_entries
        + DOC_RECORD_LEN * documents_count
        + encoded_sources
        + overhead;
    assert_eq!(
        measured, sharp,
        "a segment this small should encode every delta in one byte"
    );
    eprintln!(
        "overlay: segments={segments} keys={keys} postings={postings_entries} docs={documents_count} \
sources={encoded_sources} measured={measured} bound={bound}"
    );
}

fn overlay_build_config(repo: &Path, storage: &Path) -> BuildConfig {
    BuildConfig {
        repo_path: repo.to_path_buf(),
        storage_root: storage.to_path_buf(),
        tokenizer: TokenizerMode::SparseNgram,
        corpus_mode: CorpusMode::NoIgnore,
        include_hidden: true,
        max_file_size: 1 << 20,
        min_sparse_len: 3,
        max_sparse_len: 8,
        ..BuildConfig::default()
    }
}

fn overlay_payload(index: u64) -> String {
    let mut payload = String::new();
    for line in 0..64 {
        payload.push_str(&format!(
            "fn handler_{index}_{line}() -> u64 {{ {index} + {line} }}\n"
        ));
    }
    payload
}

fn payload_len(index: u64) -> u64 {
    overlay_payload(index).len() as u64
}

fn segment_dirs(root: &Path) -> Vec<std::path::PathBuf> {
    let mut dirs = fs::read_dir(root.join("segments"))
        .map(|entries| {
            entries
                .flatten()
                .filter(|entry| entry.metadata().is_ok_and(|meta| meta.is_dir()))
                .map(|entry| entry.path())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    dirs.sort();
    dirs
}

struct SegmentLayout {
    term_dict_bytes: u64,
    keys: u64,
    postings_bytes: u64,
    postings_entries: u64,
    docs_bytes: u64,
    documents: u64,
    encoded_sources: u64,
}

fn read_segment_layout(dir: &Path) -> SegmentLayout {
    let term_dict = fs::read(dir.join("term_dict.bin")).expect("read term dict");
    assert_ne!(
        u32::from_le_bytes(term_dict[12..16].try_into().expect("flags")),
        1,
        "{} is a shard of a sharded snapshot: its keys live in the vocabulary, so this fixture reader cannot derive them",
        dir.display()
    );
    let postings = fs::read(dir.join("postings.bin")).expect("read postings");
    let docs = fs::read(dir.join(DOCS_FILE)).expect("read documents");

    let term_dict_bytes = term_dict.len() as u64;
    let keys = term_dict_bytes.saturating_sub(TERM_DICT_HEADER_LEN) / TERM_DICT_ENTRY_LEN;

    let mut postings_entries = 0u64;
    for index in 0..keys {
        let entry = TERM_DICT_HEADER_LEN as usize + index as usize * TERM_DICT_ENTRY_LEN as usize;
        let offset =
            u32::from_le_bytes(term_dict[entry + 8..entry + 12].try_into().expect("offset"))
                as usize;
        postings_entries += u64::from(u32::from_le_bytes(
            postings[offset..offset + 4]
                .try_into()
                .expect("posting count"),
        ));
    }

    let documents = u64::from(u32::from_le_bytes(
        docs[12..16].try_into().expect("document count"),
    ));
    let docs_bytes = docs.len() as u64;
    let encoded_sources = docs_bytes - DOCS_HEADER_LEN - DOC_RECORD_LEN * documents;

    SegmentLayout {
        term_dict_bytes,
        keys,
        postings_bytes: postings.len() as u64,
        postings_entries,
        docs_bytes,
        documents,
        encoded_sources,
    }
}

fn bytes_outside_segments(root: &Path) -> u64 {
    fn walk(dir: &Path, segments_root: &Path, total: &mut u64) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path == segments_root {
                continue;
            }
            match entry.metadata() {
                Ok(meta) if meta.is_dir() => walk(&path, segments_root, total),
                Ok(meta) => *total += meta.len(),
                Err(_) => {}
            }
        }
    }

    let mut total = 0;
    walk(root, &root.join("segments"), &mut total);
    total
}
