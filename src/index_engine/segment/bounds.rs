//! Machine checked half of `docs/index_complexity_bounds.md`.
//!
//! The document states size identities for the three segment files and two
//! per-document bounds. Prose drifts away from code, so every lemma that can be
//! checked is checked here against the writers that produce the files, reusing
//! the writer's own helpers instead of a copy of their arithmetic: an encoded
//! source is measured by running `write_source_bytes`, and a posting list by
//! running `encoded_posting_len`.

use std::{fs, sync::Arc};

use proptest::prelude::*;
use tempfile::TempDir;

use crate::{
    index_engine::{
        config::PostingTokenizerConfig,
        segment::{
            build_posting_lists, collect_document_posting_terms, encoded_posting_len,
            write_postings_file, write_segment_documents, write_source_bytes, write_term_dict_file,
            DOCS_FILE,
        },
        writer::IndexDocument,
        DocKey, RepoId,
    },
    tokenizer::fold,
    TokenizerMode,
};

/// `CGTERM01` + version + key count, then one `u32` per bucket.
const TERM_DICT_HEADER_LEN: u64 = 16 + 64 * 4;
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
