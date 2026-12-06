# Index Complexity and Storage Bounds

## Status

Formal note for the base-snapshot segment format: upper bounds on build time and on
the size of the three files a segment stores, plus the properties the bounds lean
on. Every lemma names the function that implements it and the test that fails if
the code stops matching the statement. Lemmas 3 to 5 are exact identities and are
checked against real indexes, not only fixtures.

This note covers the *cost* side. The correctness side (candidates are a superset
of the real matches, so no hit can be missed) is covered separately by
[`tests/candidate_completeness.rs`](../tests/candidate_completeness.rs) and the
fold property tests; this document only assumes the predicates those establish.

## Notation

| symbol | meaning |
| --- | --- |
| `N` | documents in the segment |
| `d` | a document, `n_d` = its length in characters, `b_d` = its length in bytes |
| `fold(d)` | the lowercased text both documents and literals are tokenized in (lemma 1) |
| `n'_d` | `\|fold(d)\|` in characters, `n'_d ≤ 2 · n_d` |
| `W` | `max_sparse_len − min_sparse_len + 1` after the bigram shift, i.e. `(max−2) − (min−2) + 1` as computed in `build_all_intervals`; `W = 6` for the default `3..8` |
| `T(d)` | the set of term keys `d` is indexed under |
| `K` | `\|∪_d T(d)\|`, the number of distinct keys (`term_dict.bin` entries) |
| `P` | `Σ_d \|T(d)\|`, the total number of posting entries |
| `S` | `Σ_d` encoded source length, see lemma 5 |

All bounds assume `min_sparse_len ≤ max_sparse_len` and are stated for the sparse
tokenizer. The trigram mode is noted separately because it is where the bounds
come out simplest.

## Lemma 1 — `fold` is a single pass with a bounded expansion

**Statement.** For any `s`, `fold(s)` is computed in `Θ(|s|_bytes)` time and
`O(|s|_bytes)` space, and

```
|fold(s)|_chars ≤ 2 · |s|_chars        |fold(s)|_bytes ≤ 1.5 · |s|_bytes
```

with equality for ASCII input on both counts.

**Proof.** `fold` maps each character independently through `char::to_lowercase`
and concatenates the results, so the work is one pass over the input with no
lookahead and no lookbehind. Per character, the Unicode full lowercase mapping
yields at most two characters, and the worst byte expansion is `U+0130` (two bytes
in, three bytes out, `İ → i◌̇`); both constants are checked by enumerating every
Unicode scalar value, which makes the per-character bound a proof by exhaustion
rather than a sample. Byte-ratio bounds are subadditive over concatenation, which
gives the string bound. The ASCII fast path returns `to_ascii_lowercase`, a
branch per byte with equality on both counts.

Implementation: `tokenizer::fold` ([`src/tokenizer/mod.rs:54`](../src/tokenizer/mod.rs#L54)).
Enforced by `tokenizer::fold_properties::lowercase_expansion_is_bounded`.

The context-freedom this lemma relies on (folding commutes with taking substrings)
is a separate property, `tokenizer::fold_properties::folding_preserves_substrings`;
it is what makes the fold usable as a candidate filter at all and is not needed
for the size bounds.

## Lemma 2 — document terms are linear in the folded document

**Statement.** `|T(d)| ≤ (n'_d − 1) · W`, and document tokenization runs in
`O(n'_d · W)` time with a `Θ(n'_d)` space cost for the bigram weights.

**Proof.** `build_all_intervals` iterates the `n'_d − 1` left bigrams. For each, it
walks at most `max_bigram_span − min_bigram_span + 1 = W` right edges, emitting at
most one interval per pair, and the inner walk only maintains a running maximum
of the bigrams strictly inside the candidate interval. `hash_intervals` then does
`O(1)` work per interval: one CRC32 over the interval's byte slice. Deduplication
downstream only removes elements. The bigram weights themselves are one CRC32 per
overlapping character pair, `Θ(n'_d)` hashing.

Implementation: `build_all_intervals` ([`src/tokenizer/sparse.rs:88`](../src/tokenizer/sparse.rs#L88)),
`build_bigram_weights` ([`src/tokenizer/sparse.rs:69`](../src/tokenizer/sparse.rs#L69)),
`hash_intervals` ([`src/tokenizer/sparse.rs:171`](../src/tokenizer/sparse.rs#L171)),
entered through `collect_posting_terms` ([`src/index_engine/segment/term_dict.rs:102`](../src/index_engine/segment/term_dict.rs#L102)).

Enforced by `index_engine::segment::bounds::document_terms_stay_within_the_interval_bound`
and its proptest over arbitrary text and every window in the supported range.

**Trigram mode.** `|T(d)| = max(0, |fold(d)|_bytes − 2)`, one window per byte:
`bounds::trigram_document_terms_are_one_per_window`.

Two details matter for reading this lemma off the code. First, the bound is in
terms of `n'_d`, not `n_d`: `"İİ"` is two characters and folds to four, and the
proptest found that case before the bound was restated. Composition with lemma 1
gives `|T(d)| ≤ (2 · n_d − 1) · W`. Second, the `min_sparse_len` early return only
shortens the document, so it never breaks the bound.

## Lemma 3 — `term_dict.bin` is exactly `272 + 12 · K` bytes

**Statement.** `|term_dict.bin| = 16 + 4 · 64 + 12 · K`.

**Proof.** The writer emits the magic and version (8 + 4), the key count (4), one
`u32` per bucket for the 64 buckets (256), then for every key an 8-byte key and a
4-byte offset into the posting file. Nothing else is written; posting lengths live
in the posting file.

Implementation: `write_term_dict_file` ([`src/index_engine/segment/term_dict.rs:147`](../src/index_engine/segment/term_dict.rs#L147)).
Enforced by `bounds::term_dict_bytes_follow_the_key_count`.

Because the entry width does not depend on `df`, a term that appears in every
document costs the same 12 bytes here as a term that appears once; its weight
lands in lemma 4 instead.

## Lemma 4 — `postings.bin` is `16 + Σ_t (5 + Σ_i varint(Δ_i))` bytes

**Statement.** For every term `t` with document list `i_1 < … < i_{df}`,

```
cost(t) = 4 + 1 + Σ_{j=1..df} varint_len(Δ_j),   Δ_1 = i_1,  Δ_j = i_j − i_{j−1}
```

and every `u32` delta costs at most 5 bytes, so `cost(t) ≤ 5 + 5 · df` and

```
|postings.bin| ≤ 16 + 5 · K + 5 · P
```

**Proof.** The file is a 16-byte header followed by, per key in key order, a
`u32` length prefix and a payload of one encoding tag byte plus the LEB128 delta
encoding of the strictly increasing document ids. `encoded_posting_len` computes
exactly that sum, and the writer writes exactly what it computes, which is why the
test can compare the file size against the helper's output instead of re-deriving
the arithmetic. `varint_u32_len` yields at most 5 bytes for a `u32`.

Implementation: `write_postings_file` ([`src/index_engine/segment/postings.rs:177`](../src/index_engine/segment/postings.rs#L177)),
`encoded_posting_len` ([`src/index_engine/segment/postings.rs:349`](../src/index_engine/segment/postings.rs#L349)),
`varint_u32_len` ([`src/index_engine/segment/postings.rs:567`](../src/index_engine/segment/postings.rs#L567)).
Enforced by `bounds::posting_file_bytes_follow_the_encoded_lengths` and
`bounds::posting_payloads_stay_below_five_bytes_per_document`.

The bound is loose on purpose: a delta of one, the dense case, costs a single
byte, so a real corpus lands well below five bytes per posting entry. The full
width only materialises for terms that are separated by long stretches of
documents that do not contain them.

## Lemma 5 — `docs.bin` is `16 + 72 · N + S` bytes

**Statement.** `|docs.bin| = 16 + 72 · N + S` where `S = Σ_d enc(d)` is the sum of
the per-document encoded source lengths, and `enc(d) ≤ 9 + b_d`.

**Proof.** The writer emits the magic and version, the document count, then one
record per document in `DOC_RECORD_LEN = 72` bytes (`u32` path index, `u64` source
offset, `u32` source length, `u64` size, `u64` mtime, 32-byte content hash,
one kind byte and 7 bytes of padding), then the encoded sources back to back.
`write_source_bytes` picks between raw and zstd encoding, both of which are a
fixed tag plus a length plus the payload, so the encoded length is at most
`1 + 4 + 4 + b_d` and never depends on the other documents.

Implementation: `write_segment_documents` ([`src/index_engine/segment/format.rs:160`](../src/index_engine/segment/format.rs#L160)),
`write_doc_record` ([`src/index_engine/segment/format.rs:645`](../src/index_engine/segment/format.rs#L645)).
Enforced by `bounds::document_file_bytes_follow_the_record_layout`, which measures
`enc(d)` by running `write_source_bytes` rather than guessing at the compression
decision.

## Theorem — total segment size

Summing lemmas 3 to 5, a segment of `N` documents occupies

```
T = 272 + 12 · K  +  Σ_t cost(t)  +  16 + 72 · N + S
  ≤ 288 + 17 · K + 5 · P + 72 · N + S
```

and by lemma 2, with `W` the constant window factor,

```
K ≤ P ≤ Σ_d (n'_d − 1) · W ≤ Σ_d (2 · n_d − 1) · W
```

so `T = O(K + P + N + S) = O(N · n̄ · W + S)` for average document length `n̄`.
Both the index and the source copy are linear in corpus bytes, with a constant
that grows only with the configured token window. Sizing a corpus at a given
`min_sparse_len..max_sparse_len` therefore needs nothing beyond its document count
and byte size, which is what the builders' preflight estimates assume.

## Lemma 6 — query cost

A search for a literal of `c` characters costs, in order: folding `O(c)`; bigram
weights and interval enumeration `O(c · W)`; the covering sort
`O(c · W · log(c · W))`; then, for each covering interval, one bucket lookup plus a
binary search over the bucket's keys, `O(log(K / 64))`, and one posting decode per
candidate document, `O(df_t)`.

Implementation: `collect_query_sparse_token_hashes` ([`src/tokenizer/sparse.rs:41`](../src/tokenizer/sparse.rs#L41)),
`build_covering_intervals` ([`src/tokenizer/sparse.rs:131`](../src/tokenizer/sparse.rs#L131)),
`TermDictionary::postings_offset` ([`src/index_engine/segment/term_dict.rs:284`](../src/index_engine/segment/term_dict.rs#L284)).

Not enforced by a test: wall-clock assertions on shared machines produce more
false failures than real signal. The covering-selection invariants that make the
enumeration sufficient are covered by `tokenizer::sparse::locality_properties`
instead.

## Assumption — key collisions

Term keys are `u64::from(crc32fast::hash(..))` ([`src/tokenizer/mod.rs:38`](../src/tokenizer/mod.rs#L38)),
so the key space is `2^32` even though the field is 64 bits wide. Two distinct
grams can therefore share a key. Expected collisions for `K` keys are `K² / 2^33`,
about 1.4 × 10³ at the 3.4 M keys of a 59 MB C++ corpus, and the index merges the
colliding posting lists.

This costs index size (fewer distinct keys, lemma 3) and query work (a merged list
is a superset, so more candidates reach verification), but it cannot hide a hit:
hashing is a function of the gram, so a gram in a document always lands in the same
key as the same gram in a query, and merging only unions document ids. `K` in the
bounds above is the number of distinct *keys*, which is why collisions make the
size bounds tighter, never violated. Widening the key would trade index bytes for
verification work; it is not needed for soundness and is not part of this note.

## Evidence

The three identities hold exactly on real indexes, which is the check that the
lemmas describe the shipped format rather than a plausible one. Measured with the
default `3..8` window and `5..16`, `K` recovered from the file size:

| corpus | `min..max` | `N` | `K` | `272 + 12·K` | measured `term_dict.bin` |
| --- | --- | --- | --- | --- | --- |
| clang/lib, 59 MB | 3..8 | 1696 | 3,431,670 | 41,180,312 | 41,180,312 |
| clang/lib, 59 MB | 5..16 | 1696 | 5,293,551 | 63,522,884 | 63,522,884 |
| Greek, 6.2 MB | 3..8 | 400 | 17,108 | 205,568 | 205,568 |
| Greek, 6.2 MB | 5..16 | 400 | 31,847 | 382,436 | 382,436 |

The same builds produced the fold and fallback measurements quoted in
[`src/tokenizer/mod.rs`](../src/tokenizer/mod.rs) and in the pull request that
introduced `tokenizer::fold`.

## What this note does not prove

- No wall-clock bound is claimed or tested, only operation counts and procedures.
- The bounds are stated for one segment. A workspace has several segments plus an
  overlay; the per-segment bound is what the format guarantees, and the workspace
  total is the sum over segments.
- The predicate that selects intervals is a *correctness* property (locality), not
  a cost property, and is proven by the tokenizer property tests, not here.
- Nothing here bounds `S` from below, so the theorem says nothing about
  compression ratios.
