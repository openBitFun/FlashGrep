use regex_syntax::{
    hir::{Hir, HirKind, Repetition},
    parse,
};

use crate::error::{AppError, Result};

const BRANCH_LIMIT: usize = 128;

#[derive(Debug, Clone)]
pub struct QueryPlan {
    pub branches: Vec<QueryBranch>,
    pub fallback_to_scan: bool,
    pub pure_literal_alternation: Option<PureLiteralAlternation>,
}

#[derive(Debug, Clone)]
pub struct QueryBranch {
    pub literals: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PureLiteralAlternation {
    pub literals: Vec<String>,
}

pub fn plan(pattern: &str) -> Result<QueryPlan> {
    let hir = parse(pattern).map_err(|error| AppError::InvalidPattern(error.to_string()))?;
    let pure_literal_alternation = extract_pure_literal_alternation(&hir);
    let extracted = extract(&hir)?;
    if extracted.overflow {
        return Ok(QueryPlan {
            branches: Vec::new(),
            fallback_to_scan: true,
            pure_literal_alternation: None,
        });
    }

    let branches = normalize_branches(extracted.branches);
    let fallback_to_scan =
        branches.is_empty() || branches.iter().any(|branch| branch.literals.is_empty());
    let branches = if fallback_to_scan {
        Vec::new()
    } else {
        branches
    };

    Ok(QueryPlan {
        branches,
        fallback_to_scan,
        pure_literal_alternation,
    })
}

/// ASCII s and k also match long s and the Kelvin sign under Unicode simple
/// folding. Only the remaining ASCII characters can use ASCII-folded postings.
pub(crate) fn ascii_fold_is_exact(ch: char) -> bool {
    ch.is_ascii() && !matches!(ch, 's' | 'S' | 'k' | 'K')
}

pub(crate) fn plan_query(config: &crate::config::QueryConfig) -> Result<QueryPlan> {
    let mut plan = plan(&config.planning_pattern())?;
    if !config.case_insensitive {
        // The index folds documents and literals one character at a time
        // (`tokenizer::fold`), so `literal ⊆ document` already implies
        // `fold(literal) ⊆ fold(document)` for every literal. A case-sensitive
        // literal can therefore be used as a candidate unchanged.
        return Ok(plan);
    }

    // Case-insensitive matching equates characters through Unicode simple
    // folding, which the index fold does not reproduce. Characters outside that
    // fold set split the literal; when a branch loses all of its literals, the
    // caller falls back to a full scan.
    for branch in &mut plan.branches {
        branch.literals = branch
            .literals
            .iter()
            .flat_map(|literal| literal.split(|ch| !ascii_fold_is_exact(ch)))
            .filter(|part| !part.is_empty())
            .map(str::to_owned)
            .collect();
    }
    if plan
        .branches
        .iter()
        .any(|branch| branch.literals.is_empty())
    {
        plan.branches.clear();
        plan.fallback_to_scan = true;
    }
    Ok(plan)
}

#[derive(Debug, Clone)]
struct Extracted {
    branches: Vec<Vec<Part>>,
    overflow: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Part {
    Literal(String),
    Gap,
}

fn extract(hir: &Hir) -> Result<Extracted> {
    let extracted = match hir.kind() {
        HirKind::Empty => Extracted {
            branches: vec![Vec::new()],
            overflow: false,
        },
        HirKind::Literal(literal) => Extracted {
            branches: vec![vec![Part::Literal(
                String::from_utf8_lossy(&literal.0).into_owned(),
            )]],
            overflow: false,
        },
        HirKind::Class(_) | HirKind::Look(_) => Extracted {
            branches: vec![vec![Part::Gap]],
            overflow: false,
        },
        HirKind::Capture(capture) => extract(&capture.sub)?,
        HirKind::Repetition(repetition) => extract_repetition(repetition)?,
        HirKind::Concat(hirs) => extract_concat(hirs)?,
        HirKind::Alternation(hirs) => extract_alternation(hirs)?,
    };
    Ok(extracted)
}

fn extract_pure_literal_alternation(hir: &Hir) -> Option<PureLiteralAlternation> {
    let HirKind::Alternation(branches) = hir.kind() else {
        return None;
    };

    let literals = branches
        .iter()
        .map(extract_pure_literal)
        .collect::<Option<Vec<_>>>()?;
    if literals.is_empty()
        || literals.iter().any(String::is_empty)
        || literals
            .iter()
            .any(|literal| literal.contains(['\n', '\r']))
    {
        return None;
    }

    Some(PureLiteralAlternation { literals })
}

fn extract_pure_literal(hir: &Hir) -> Option<String> {
    match hir.kind() {
        HirKind::Literal(literal) => Some(String::from_utf8_lossy(&literal.0).into_owned()),
        HirKind::Capture(capture) => extract_pure_literal(&capture.sub),
        HirKind::Concat(parts) => {
            let mut literal = String::new();
            for part in parts {
                literal.push_str(&extract_pure_literal(part)?);
            }
            Some(literal)
        }
        _ => None,
    }
}

fn extract_repetition(repetition: &Repetition) -> Result<Extracted> {
    if repetition.min == 0 {
        return Ok(Extracted {
            branches: vec![vec![Part::Gap]],
            overflow: false,
        });
    }
    let mut required = extract(&repetition.sub)?;
    // The first repetition is mandatory. More copies can separate it from
    // the following literal, including for a fixed count greater than one.
    if repetition.max != Some(1) {
        for branch in &mut required.branches {
            branch.push(Part::Gap);
        }
    }
    Ok(required)
}

fn extract_concat(hirs: &[Hir]) -> Result<Extracted> {
    let mut current = Extracted {
        branches: vec![Vec::new()],
        overflow: false,
    };
    for hir in hirs {
        let next = extract(hir)?;
        current = concat(current, next);
        if current.overflow {
            break;
        }
    }
    Ok(current)
}

fn extract_alternation(hirs: &[Hir]) -> Result<Extracted> {
    let mut branches = Vec::new();
    for hir in hirs {
        let extracted = extract(hir)?;
        if extracted.overflow {
            return Ok(extracted);
        }
        branches.extend(extracted.branches);
        if branches.len() > BRANCH_LIMIT {
            return Ok(Extracted {
                branches: Vec::new(),
                overflow: true,
            });
        }
    }
    Ok(Extracted {
        branches,
        overflow: false,
    })
}

fn concat(left: Extracted, right: Extracted) -> Extracted {
    if left.overflow || right.overflow {
        return Extracted {
            branches: Vec::new(),
            overflow: true,
        };
    }

    let mut branches = Vec::new();
    for left_branch in &left.branches {
        for right_branch in &right.branches {
            branches.push(concat_parts(left_branch, right_branch));
            if branches.len() > BRANCH_LIMIT {
                return Extracted {
                    branches: Vec::new(),
                    overflow: true,
                };
            }
        }
    }

    Extracted {
        branches,
        overflow: false,
    }
}

fn concat_parts(left: &[Part], right: &[Part]) -> Vec<Part> {
    let mut merged = left.to_vec();

    if let (Some(Part::Literal(left_literal)), Some(Part::Literal(right_literal))) =
        (merged.last_mut(), right.first())
    {
        left_literal.push_str(right_literal);
        merged.extend_from_slice(&right[1..]);
    } else {
        merged.extend_from_slice(right);
    }

    merged
}

fn normalize_branches(branches: Vec<Vec<Part>>) -> Vec<QueryBranch> {
    let mut normalized: Vec<QueryBranch> = Vec::new();

    for branch in branches {
        let literals = extract_literals(branch);
        let query_branch = QueryBranch { literals };
        if normalized
            .iter()
            .any(|existing| existing == &query_branch || existing.dominates(&query_branch))
        {
            continue;
        }

        normalized.retain(|existing| !query_branch.dominates(existing));
        if !normalized.iter().any(|existing| existing == &query_branch) {
            normalized.push(query_branch);
        }
    }

    normalized
}

fn extract_literals(parts: Vec<Part>) -> Vec<String> {
    let mut literals = Vec::new();
    let mut current = String::new();

    for part in parts {
        match part {
            Part::Literal(text) => current.push_str(&text),
            Part::Gap => {
                if !current.is_empty() {
                    literals.push(std::mem::take(&mut current));
                }
            }
        }
    }

    if !current.is_empty() {
        literals.push(current);
    }

    literals
}

impl PartialEq for QueryBranch {
    fn eq(&self, other: &Self) -> bool {
        self.literals == other.literals
    }
}

impl Eq for QueryBranch {}

impl QueryBranch {
    fn dominates(&self, other: &Self) -> bool {
        self.literals.iter().all(|needle| {
            other
                .literals
                .iter()
                .any(|haystack| haystack.contains(needle))
        })
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::plan;

    #[test]
    fn required_repetitions_keep_separate_required_literals() {
        for pattern in ["foo+bar", "foo{2}bar", "(foo){2,4}bar"] {
            let plan = plan(pattern).expect("pattern should plan");
            assert_eq!(plan.branches[0].literals, vec!["foo", "bar"]);
        }
    }

    #[test]
    fn optional_repetitions_do_not_contribute_required_literals() {
        let plan = plan("foo*bar").expect("pattern should plan");
        assert_eq!(plan.branches[0].literals, vec!["fo", "bar"]);
    }

    #[test]
    fn plan_extracts_literals_from_concat() {
        let plan = plan("foo.*bar").expect("test should succeed");
        assert_eq!(plan.branches.len(), 1);
        assert_eq!(plan.branches[0].literals, vec!["foo", "bar"]);
    }

    #[test]
    fn plan_keeps_alternation_as_branches() {
        let plan = plan("get(User|Account)ById").expect("test should succeed");
        assert_eq!(plan.branches.len(), 2);
        assert_eq!(plan.branches[0].literals, vec!["getUserById"]);
        assert_eq!(plan.branches[1].literals, vec!["getAccountById"]);
        assert!(plan.pure_literal_alternation.is_none());
    }

    #[test]
    fn plan_classifies_pure_literal_alternation_in_original_order() {
        let plan = plan("ab|a").expect("test should succeed");
        assert_eq!(
            plan.pure_literal_alternation
                .expect("test should succeed")
                .literals,
            vec!["ab", "a"]
        );
    }

    #[test]
    fn optional_literals_degrade_to_remaining_required_literal() {
        let plan = plan("(foo)?bar").expect("test should succeed");
        assert_eq!(plan.branches.len(), 1);
        assert_eq!(plan.branches[0].literals, vec!["bar"]);
    }

    #[test]
    fn unicode_property_parses_without_false_literal() {
        let plan = plan(r"\p{Greek}").expect("test should succeed");
        assert!(plan.fallback_to_scan);
        assert!(plan.branches.is_empty());
    }

    #[test]
    fn classes_split_required_literals() {
        let plan = plan(r"foo[0-9]+bar").expect("test should succeed");
        assert_eq!(plan.branches.len(), 1);
        assert_eq!(plan.branches[0].literals, vec!["foo", "bar"]);
    }

    #[test]
    fn look_around_prevents_literal_merging() {
        let plan = plan(r"\bPM_RESUME\b").expect("test should succeed");
        assert_eq!(plan.branches.len(), 1);
        assert_eq!(plan.branches[0].literals, vec!["PM_RESUME"]);
    }
}

/// Property tests for the fold obligation behind indexed candidate generation.
///
/// The index stores lowercased grams for both documents and query literals, so
/// a candidate literal is only usable when
/// `literal ⊆ document ⇒ fold(literal) ⊆ fold(document)`. `tokenizer::fold`
/// guarantees that implication by construction for case-sensitive literals;
/// `ascii_fold_is_exact` extends it to case-insensitive matching. Token
/// locality (that a folded-visible literal yields document-visible grams) is
/// proven separately by the tokenizer property test; together they keep the
/// candidate set a superset of the real matches.
#[cfg(test)]
#[allow(clippy::expect_used)]
mod fold_properties {
    use proptest::prelude::*;

    use super::{ascii_fold_is_exact, plan_query};
    use crate::tokenizer::fold;
    use crate::QueryConfig;

    /// Covers every fold hazard the candidate path has to survive: the Greek
    /// final sigma, the simple-fold set behind `ascii_fold_is_exact` (long s
    /// and the Kelvin sign), and a character whose lowercase mapping expands to
    /// several characters.
    const ALPHABET: &[char] = &[
        'a', 'b', 'i', 'k', 's', 'z', 'A', 'I', 'K', 'S', 'Z', '0', '7', '_', ' ', '.', ':', '/',
        'Α', 'Σ', 'σ', 'ς', 'α', 'İ', 'ß', 'ẞ', 'ſ', '\u{212a}', '€', '日', '\u{0301}',
    ];

    fn text_strategy() -> impl Strategy<Value = String> {
        proptest::collection::vec(proptest::sample::select(ALPHABET), 0..28)
            .prop_map(|chars| chars.into_iter().collect())
    }

    fn slice_chars(text: &str, start: usize, len: usize) -> String {
        text.chars().skip(start).take(len).collect()
    }

    fn literal_config(literal: &str, case_insensitive: bool) -> QueryConfig {
        QueryConfig {
            regex_pattern: literal.to_string(),
            fixed_strings: true,
            case_insensitive,
            ..QueryConfig::default()
        }
    }

    proptest! {
        /// Every literal the planner keeps is visible in the folded document
        /// whenever the query actually matches it.
        #[test]
        fn planned_candidate_literals_stay_visible_in_the_folded_document(
            doc in text_strategy(),
            start in 0usize..28,
            len in 1usize..14,
            case_insensitive in any::<bool>(),
        ) {
            let query = slice_chars(&doc, start, len);
            prop_assume!(!query.is_empty());

            // "Matches" is deliberately an under-approximation of the real
            // matcher: for case-insensitive queries the alphabet is restricted
            // to characters whose simple-fold orbit is exactly
            // `{ch, ch.to_ascii_uppercase()}`, so folded containment is a real
            // `(?i)` match.
            let matches = if case_insensitive {
                prop_assume!(query.chars().all(ascii_fold_is_exact));
                fold(&doc).contains(&fold(&query))
            } else {
                doc.contains(&query)
            };
            prop_assume!(matches);

            let plan = plan_query(&literal_config(&query, case_insensitive))
                .expect("literal query should plan");
            if plan.fallback_to_scan {
                return Ok(());
            }

            let folded_doc = fold(&doc);
            let visible = plan.branches.iter().any(|branch| {
                !branch.literals.is_empty()
                    && branch
                        .literals
                        .iter()
                        .all(|literal| folded_doc.contains(&fold(literal)))
            });
            prop_assert!(
                visible,
                "query {:?} (case_insensitive={}) matches {:?} but its candidate literals {:?} are not all visible in the folded document",
                query,
                case_insensitive,
                doc,
                plan.branches.iter().map(|branch| branch.literals.clone()).collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn greek_final_sigma_stays_indexable() {
        // "ΑΣΣ" occurs in "ΧΑΣΣΑ". The character-wise index fold maps both to
        // "ασς" and "χασσα", so the literal stays visible and can still prune
        // candidates instead of degrading to a full scan.
        let plan = plan_query(&literal_config("ΑΣΣ", false)).expect("query should plan");
        assert!(!plan.fallback_to_scan);
        assert_eq!(plan.branches.len(), 1);
        assert_eq!(plan.branches[0].literals, vec!["ΑΣΣ"]);
        assert!(fold("ΧΑΣΣΑ").contains(&fold("ΑΣΣ")));
    }

    #[test]
    fn case_sensitive_literals_are_kept_intact() {
        let plan = plan_query(&literal_config("foo_bar", false)).expect("query should plan");
        assert!(!plan.fallback_to_scan);
        assert_eq!(plan.branches.len(), 1);
        assert_eq!(plan.branches[0].literals, vec!["foo_bar"]);
    }

    #[test]
    fn case_insensitive_literals_still_avoid_the_simple_fold_set() {
        let plan = plan_query(&literal_config("ask", true)).expect("query should plan");
        assert!(!plan.fallback_to_scan);
        assert_eq!(plan.branches[0].literals, vec!["a"]);
    }
}
