//! End-to-end guard for the no-false-negative property.
//!
//! The indexed path is only allowed to *narrow* work, never to drop a real
//! match, so an indexed search must report every file that literally contains a
//! query literal. This covers the whole chain: query planning, gram extraction,
//! the posting intersection, and the exact regex verifier.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::BTreeSet;
use std::fs;

use flashgrep::Repository;
use proptest::prelude::*;

/// Skewed towards the characters that used to break candidate generation: Greek
/// text where the lowercase mapping of capital sigma depends on its neighbours,
/// plus the Unicode simple-fold set (`ſ`, the Kelvin sign) and a lowercase
/// mapping that expands (`İ`).
const ALPHABET: &[char] = &[
    'Α', 'Σ', 'σ', 'ς', 'α', 'β', 'Ο', '.', '_', ' ', 'a', 'b', 's', 'k', 'S', 'K', 'İ', 'ſ',
    '\u{212a}', 'ß', '0',
];

fn content_strategy() -> impl Strategy<Value = String> {
    proptest::collection::vec(proptest::sample::select(ALPHABET), 0..140)
        .prop_map(|chars| chars.into_iter().collect())
}

fn report_missing(
    temp: &std::path::Path,
    files: &[String],
    literal: &str,
    expected: usize,
) -> usize {
    let repo = Repository::open(temp).expect("repository should open");
    let hits = repo
        .search(&regex::escape(literal))
        .expect("literal search should succeed");
    let found = hits
        .iter()
        .map(|hit| hit.path.clone())
        .collect::<BTreeSet<_>>();
    assert_eq!(
        found.len(),
        expected,
        "literal {literal:?} occurs in {expected} of {files:?} but the indexed search reported {}",
        found.len()
    );
    expected
}

/// `"ΑΣΣ"` occurs in `"ΧΑΣΣΑ"`, but lowercasing is not a string homomorphism:
/// `"ΑΣΣ"` folds to `"ασς"` while `"ΧΑΣΣΑ"` folds to `"χασσα"`. Candidate grams
/// are looked up in the folded form, so this used to return no hits at all.
#[test]
fn greek_final_sigma_is_not_dropped_as_a_candidate() {
    let temp = tempfile::tempdir().expect("temporary directory should be created");
    let content = "ΧΑΣΣΑ\n".to_string();
    fs::write(temp.path().join("greek.txt"), &content).expect("sample file should be written");
    report_missing(temp.path(), std::slice::from_ref(&content), "ΑΣΣ", 1);
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 48, ..ProptestConfig::default() })]

    #[test]
    fn indexed_search_reports_every_file_containing_a_literal(
        files in proptest::collection::vec(content_strategy(), 1..4),
        start in 0usize..140,
        len in 1usize..10,
    ) {
        let temp = tempfile::tempdir().expect("temporary directory should be created");
        for (index, content) in files.iter().enumerate() {
            fs::write(temp.path().join(format!("f{index}.txt")), content)
                .expect("sample file should be written");
        }

        let literal = files[0].chars().skip(start).take(len).collect::<String>();
        prop_assume!(!literal.is_empty());

        let expected = files
            .iter()
            .filter(|content| content.contains(&literal))
            .count();

        prop_assert_eq!(
            report_missing(temp.path(), &files, &literal, expected),
            expected
        );
    }
}
