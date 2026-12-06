use std::collections::HashSet;

use crate::config::TokenizerMode;

mod sparse;
mod trigram;

#[derive(Debug, Clone)]
pub struct TokenizerOptions {
    pub min_sparse_len: usize,
    pub max_sparse_len: usize,
}

impl Default for TokenizerOptions {
    fn default() -> Self {
        Self {
            min_sparse_len: 3,
            max_sparse_len: 8,
        }
    }
}

pub trait Tokenizer {
    fn collect_document_token_hashes(&self, text: &str, out: &mut Vec<u64>);

    fn collect_query_token_hashes(&self, literal: &str, out: &mut Vec<u64>) {
        self.collect_document_token_hashes(literal, out);
    }
}

pub fn create(mode: TokenizerMode, options: TokenizerOptions) -> Box<dyn Tokenizer + Send + Sync> {
    match mode {
        TokenizerMode::Trigram => Box::new(trigram::TrigramTokenizer),
        TokenizerMode::SparseNgram => Box::new(sparse::SparseNgramTokenizer::new(options)),
    }
}

pub fn hash_token(token: &str) -> u64 {
    u64::from(crc32fast::hash(token.as_bytes()))
}

/// Folds text into the form both documents and query literals are tokenized in.
///
/// The mapping is applied one character at a time so that it stays a string
/// homomorphism: `literal ⊆ document` guarantees
/// `fold(literal) ⊆ fold(document)`, which is exactly what candidate retrieval
/// needs because grams are looked up in the folded form.
///
/// `str::to_lowercase` must not be used here. It applies the Unicode
/// `Final_Sigma` condition, so `"ΑΣ"` folds to `"ας"` while `"ΑΣΣ"` folds to
/// `"ασς"`; a literal that occurs in a document then no longer folds to a
/// substring of the folded document and real matches disappear from the
/// candidate set.
pub(crate) fn fold(text: &str) -> String {
    if text.is_ascii() {
        return text.to_ascii_lowercase();
    }
    text.chars().flat_map(char::to_lowercase).collect()
}

pub fn unique_sorted(tokens: Vec<String>) -> Vec<String> {
    let mut unique = HashSet::with_capacity(tokens.len());
    let mut values = Vec::new();

    for token in tokens {
        if unique.insert(token.clone()) {
            values.push(token);
        }
    }

    values.sort_unstable();
    values
}

/// Guards the homomorphism that candidate retrieval depends on.
#[cfg(test)]
#[allow(clippy::expect_used)]
mod fold_properties {
    use proptest::prelude::*;

    use super::fold;

    /// Mixes the context-sensitive Greek sigma with the characters that make
    /// `str::to_lowercase` diverge, plus multi-byte and combining characters.
    const ALPHABET: &[char] = &[
        'a', 'b', 'i', 'k', 's', 'A', 'I', 'K', 'S', '0', '_', ' ', '.', ':', '/', 'Α', 'Σ', 'σ',
        'ς', 'α', 'Ο', 'İ', 'ß', 'ẞ', 'ſ', '\u{212a}', '€', '日', '\u{0301}',
    ];

    fn text_strategy() -> impl Strategy<Value = String> {
        proptest::collection::vec(proptest::sample::select(ALPHABET), 0..32)
            .prop_map(|chars| chars.into_iter().collect())
    }

    proptest! {
        /// Folding commutes with taking substrings: a literal that occurs in a
        /// document folds to a substring of the folded document, for every
        /// character and every neighbour context.
        #[test]
        fn folding_preserves_substrings(
            doc in text_strategy(),
            start in 0usize..32,
            len in 1usize..14,
        ) {
            let literal = doc.chars().skip(start).take(len).collect::<String>();
            prop_assume!(!literal.is_empty());
            prop_assert!(
                doc.contains(&literal),
                "generated slice must be a substring"
            );
            prop_assert!(
                fold(&doc).contains(&fold(&literal)),
                "literal {:?} occurs in {:?} but its folded form {:?} is not inside {:?}",
                literal,
                doc,
                fold(&literal),
                fold(&doc)
            );
        }
    }

    #[test]
    fn folding_is_not_context_sensitive() {
        // `str::to_lowercase` maps the trailing sigma of "ΑΣ" to "ς" but the
        // medial sigma of "ΑΣΣ" to "σ"; folding one character at a time keeps
        // both sigmas as "σ" so the substring relation survives.
        assert_eq!("ΑΣ".to_lowercase(), "ας");
        assert_eq!(fold("ΑΣ"), "ασ");
        assert_eq!(fold("ΑΣΣ"), "ασσ");
        assert!(fold("ΧΑΣΣΑ").contains(&fold("ΑΣΣ")));
    }

    /// The cost model in `docs/index_complexity_bounds.md` needs the fold to be
    /// length bounded, not just length linear: every other bound multiplies by
    /// the folded length. Exhaustive over every Unicode scalar value, so this is
    /// a proof by exhaustion rather than a sample.
    #[test]
    fn lowercase_expansion_is_bounded() {
        let mut worst_char_count = 0usize;
        let mut worst = (2u64, 3u64, 0x0130u32); // (bytes in, bytes out, code point)
        for code_point in 0..=0x10FFFFu32 {
            let Some(ch) = char::from_u32(code_point) else {
                continue;
            };
            let lowered = ch.to_lowercase().collect::<String>();

            worst_char_count = worst_char_count.max(lowered.chars().count());
            assert!(
                lowered.chars().count() <= 2,
                "U+{code_point:04X} lowers to more than two characters"
            );

            // Three bytes out per two bytes in is the worst case (U+0130).
            let (bytes_in, bytes_out) = (ch.len_utf8() as u64, lowered.len() as u64);
            assert!(
                2 * bytes_out <= 3 * bytes_in,
                "U+{code_point:04X} expands past the three-halves byte bound"
            );
            if bytes_out * worst.0 > worst.1 * bytes_in {
                worst = (bytes_in, bytes_out, code_point);
            }
        }
        assert_eq!(worst_char_count, 2, "the doubling case should still exist");
        assert_eq!(
            worst,
            (2, 3, 0x0130),
            "the worst byte expansion should still be U+0130"
        );
    }
}
