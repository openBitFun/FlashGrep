# Index Complexity and Storage Bounds

## Status

Formal note for the base-snapshot segment format: upper bounds on build time and on
the size of the files a segment stores, plus the properties the bounds lean on. Every
lemma names the function that implements it and the test that fails if the code stops
matching the statement. Lemmas 3 to 5 are exact identities and are checked against
real indexes, not only fixtures; theorems 1 and 2 compose them per segment and per
workspace, and both are compared against measured workspaces in the evidence section.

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
| `K_j` | distinct keys of segment `j`; `K` alone means the single-segment count |
| `P` | `Σ_d \|T(d)\|`, the total number of posting entries, summed over segments |
| `S` | `Σ_d` encoded source length, see lemmas 5 and 7 |
| `m`, `m_base`, `m_o` | segment count of the workspace, its base snapshot and its overlay; `m = m_base + m_o` |
| `M` | manifest, marker and per-segment side files (`path_map.bin`, segment metadata) |
| `ρ` | `S / Σ_d b_d`, the measured source compression ratio (lemma 7) |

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

## Theorem 1 — total segment size

Summing lemmas 3 to 5, a segment of `N` documents occupies

```
T = 272 + 12 · K  +  (16 + Σ_t cost(t))  +  (16 + 72 · N + S)
  = 304 + 12 · K + Σ_t cost(t) + 72 · N + S
  ≤ 304 + 17 · K + 5 · P + 72 · N + S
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

**When the five-byte term collapses.** A document id delta is bounded by the
segment's own document count, so in a segment with `N ≤ 128` every delta is at
most 127 and `varint_len` is one byte for every posting entry. Theorem 1 then
sharpens to

```
T = 304 + 17 · K + P + 72 · N + S        (N ≤ 128, exactly)
```

which is not an estimate: every corpus measured below lands on this value byte
for byte. The general five-byte form is what a 16 384-document segment needs.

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

## Lemma 7 — the source term `S` is bounded on both sides, and only structurally from below

**Statement.** With `b_d` the byte length of document `d`,

```
5 · N  ≤  S  ≤  9 · N + Σ_d b_d
```

**Proof.** Every document writes one encoding tag byte and one `u32` length before
its payload, in both branches, so five bytes per document are unavoidable. The
upper branch is lemma 5's `enc(d) ≤ 9 + b_d`: the compressed form adds a second
`u32` for the compressed length, and `maybe_compress_source_bytes` returns the raw
form unless compression saves at least sixteen bytes, so no document can grow
beyond nine bytes of framing.

There is no stronger lower bound to be had. Any lower bound `S ≥ c · Σ_d b_d` with
`c > 0` is false, because a document whose content repeats compresses to a fraction
of its byte length; the only floor that survives is the per-document framing.

Measured ratio `ρ = S / Σ_d b_d`: `0.27` on 14.7 MB of Rust sources, `0.27` on a
2.05 MB subset, and `0.081` on a 2.28 MB corpus of repeated text. Even the weakest of
these sits two orders of magnitude above the `5 · N` floor, which is why `S`
contributes little to the total and why the theorem's `S` term can be taken as
measured rather than bounded.

Enforced by `bounds::overlay_segments_follow_the_same_identities`, which asserts the
`5 · N` floor on a real published overlay segment.

## Lemma 8 — the overlay is the same format, with a bounded segment count

**Statement.** The overlay stores its documents in segments of the same three
files, so lemmas 3 to 5 and theorem 1 apply to every overlay segment unchanged. Its
segment count is bounded by `MergePolicyConfig::max_segments = 12`: the merge policy
returns no merge while `segment_count <= max_segments` and otherwise merges toward
that count.

Implementation: `WorkspaceOverlayIndex::open` builds an `IndexEngine` with the
overlay root and a `64 MiB` merged-segment cap
([`src/index_engine/workspace/overlay.rs:239`](../src/index_engine/workspace/overlay.rs#L239));
the trigger is `merge::policy` ([`src/index_engine/merge/policy.rs:71`](../src/index_engine/merge/policy.rs#L71)).

Two consequences worth stating. The overlay holds live *deltas*, so its `N_o` is the
dirty set, not the corpus: an overlay segment is small and its per-document cost is
the same 72 bytes plus sources. And because deletions are represented by separate
delete segments rather than by rewriting postings, an edit costs one new document
copy plus delete markers, which is a constant factor of the document size.

Enforced by `bounds::overlay_segments_follow_the_same_identities`, which publishes
24 documents through the real overlay path and then checks lemmas 3, 4, 5 and
theorem 1 against the files it wrote.

## Theorem 2 — workspace total

A workspace is a base snapshot plus an overlay, and a base snapshot spreads its
documents over `BASE_SNAPSHOT_SHARD_COUNT = 16` shards
([`src/index_engine/workspace/base_snapshot.rs:130`](../src/index_engine/workspace/base_snapshot.rs#L130)),
each shard a segment. Writing `m = m_base + m_o ≤ 16 + 12 = 28` for the segment
count and summing theorem 1 over the shards,

```
T_ws = Σ_j (304 + 12·K_j + Σ_t cost_j(t) + 72·N_j + S_j)  +  M
     ≤ 304 · m + 17 · Σ_j K_j + 5 · P + 72 · N + S + M
```

where `P = Σ_j P_j` and `M` is the manifest, the marker and the per-segment side
files (`path_map.bin` and the segment metadata), which are `O(Σ|path| + m)`.

The important term is `Σ_j K_j`. Sharding rebuilds the term dictionary *per shard*,
so a term present in every shard is paid for sixteen times: `Σ_j K_j ≤ 16 · K_global`
in the worst case, and the measured workspace below indeed carries 334 836 keys for
182 documents. The sum is nevertheless contained by the posting volume, because a
key that exists in a shard has at least one posting there:

```
Σ_j K_j ≤ Σ_j P_j = P
```

so `17 · Σ_j K_j ≤ 17 · P` and the workspace total collapses to

```
T_ws ≤ 304 · 28 + 22 · P + 72 · N + S + M = O(P + N + S + M) = O(N · n̄ · W + S + M)
```

Sharding multiplies the term dictionary by up to sixteen, but that factor is
absorbed into a constant on the posting volume, so it does not change the
asymptotics. What it does change is the *coefficient*: at the measured ratio of
`Σ_j K_j / P ≈ 0.56` for the 2.05 MB corpus, the term dictionary is the largest of
the three files, larger than the postings themselves.

**Dense corollary.** When every shard holds at most 128 documents, theorem 1's
sharpened form applies per shard and the workspace bound becomes exact:

```
T_ws = 304 · m + 17 · Σ_j K_j + P + 72 · N + S + M
```

on every corpus measured below.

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

### Published workspaces

The three identities hold exactly on real indexes, which is the check that the
lemmas describe the shipped format rather than a plausible one. These were the
totals a 16-shard workspace produced, summed over its segments, so `K` here is
`Σ_j K_j` rather than a global vocabulary:

| corpus | `min..max` | `Σ_j N_j` | summed `term_dict.bin` | summed `postings.bin` | summed `docs.bin` |
| --- | --- | --- | --- | --- | --- |
| clang/lib, 59 MB | 3..8 | 1696 | 41,180,312 | 28,061,933 | 13,804,458 |
| clang/lib, 59 MB | 5..16 | 1696 | 63,522,884 | 34,953,146 | 13,804,458 |
| Greek, 6.2 MB | 3..8 | 400 | 205,568 | 469,135 | 774,302 |
| Greek, 6.2 MB | 5..16 | 400 | 382,436 | 576,075 | 774,302 |

`min..max`, so `K` here is `Σ_j K_j` and `N` is `Σ_j N_j`, both summed over the
segments of one workspace.

The same builds produced the fold and fallback measurements quoted in
[`src/tokenizer/mod.rs`](../src/tokenizer/mod.rs) and in the pull request that
introduced `tokenizer::fold`. The per-segment identity behind these sums is what
`bounds::term_dict_bytes_follow_the_key_count` and the workspace table below
check directly.

## What the shard count costs

Sharding is the one place where the workspace total departs from a global
dictionary, so it is worth pricing. The policy is
`base_snapshot_shard_id(path) = crc32(path) % 16`
([`src/index_engine/workspace/base_snapshot/reuse.rs:215`](../src/index_engine/workspace/base_snapshot/reuse.rs#L215)),
a fixed constant. Only the term dictionary is duplicated: every document lives in
exactly one shard, so `P` and `N` are identical for any shard count, and the
postings file is unchanged.

Modelling `Σ_j K_j` with the real policy reproduces the measured shard key count
exactly on both corpora below, so the curve is the policy rather than a guess:
[`examples/shard_cost_model.rs`](../examples/shard_cost_model.rs) builds the
snapshot, recovers `Σ_j K_j` from the per-shard file sizes, then replays
`crc32(logical_path) % S` over per-document key sets.

| `S` | Σ_j K_j, 2.33 MB / 213 docs | index MB | Σ_j K_j, 13.97 MB / 1288 docs | index MB | rebuild share |
| --- | --- | --- | --- | --- | --- |
| 1 | 189,502 | 5.90 | 85,369 | 12.76 | 100% |
| 2 | 245,009 | 6.53 | 166,016 | 13.68 | 50% |
| 4 | 312,786 | 7.31 | 314,104 | 15.37 | 25% |
| 8 | 390,425 | 8.20 | 526,913 | 17.81 | 12.5% |
| **16** | **474,185** | **9.16** | **830,811** | **21.29** | **6.2%** |
| 32 | 562,125 | 10.17 | 1,202,866 | 25.55 | 3.1% |

Inflation at `S = 16` is 2.50× on the small corpus and 9.73× on the large one;
against the corpus bytes, the index grows from 0.91× to 1.52× at 13.97 MB and
from 2.53× to 3.93× at 2.33 MB, where 213 files hold 189K distinct keys against
85K for the eight-copy corpus: a corpus with no repeats has far more vocabulary
per byte. Two things push the duplication factor toward `S`:

- more documents per shard means each shard's vocabulary approaches the global
  one, so `Σ_j K_j → S · K_global`; the eight-copy corpus already sits at 61% of
  that limit, while the corpus of 213 distinct files reaches 16%, because a
  shard only covers the vocabulary of the documents that land on it;
- `K_global` grows sublinearly in corpus bytes, so the ratio worsens as a corpus
  grows even before that saturation.

Against that, the shard count buys two things, and only these: build parallelism
across shards, and incremental reuse granularity — a base snapshot rebuild after
one changed file re-tokenizes and rewrites one shard, which is the `rebuild share`
column.

The measured curve says the fixed `S = 16` is over-provisioned for the corpora
that fit in a desktop index. Sizing `S` from the corpus instead — one shard per
one or two megabytes, capped at 16 — would keep the reuse granularity where it
matters and stop paying `12 · (Σ_j K_j − K_global)` bytes for shards whose
vocabularies are near-identical. Alternatively the duplication can be removed
without giving up the shard count by sharing the key table: one global dictionary
at `12 · K_global` plus a `4`-byte offset column per shard costs
`12 · K_global + 4 · Σ_j K_j` instead of `12 · Σ_j K_j`, which on the 13.97 MB
workspace is 4.15 MB against 9.51 MB, a 56% saving at the same shard count.

Neither is implemented; the format stores a full dictionary per segment, and
the numbers above are what that costs.

### Workspaces

Four base snapshots and one published overlay, every one spread over the shard
count the format uses. `bound` is theorem 2 with the five-byte posting term,
`sharp` is the dense corollary, and `Σ_j K_j` is the summed per-shard key count
that sharding inflates:

| corpus | `min..max` | `m` | `N` | `Σ_j K_j` | `P` | `S` | measured | `bound` | slack | `sharp` |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| Rust sources, 2.05 MB | 3..8 | 16 | 182 | 334,836 | 599,519 | 559,449 | 6,894,412 | 9,292,488 | 1.35× | exact |
| Rust sources, 14.7 MB | 3..8 | 16 | 1300 | 834,589 | 4,184,839 | 3,950,890 | 22,534,963 | 39,274,319 | 1.74× | exact |
| Rust sources, 14.7 MB | 5..16 | 16 | 1300 | 985,121 | 2,479,283 | 3,950,890 | 23,388,451 | 33,305,583 | 1.42× | exact |
| repeated text, 2.28 MB | 3..8 | 16 | 120 | 58,896 | 441,720 | 184,680 | 1,660,214 | 3,427,094 | 2.06× | exact |
| overlay, 24 documents | 3..8 | 1 | 24 | 4,427 | 16,887 | 56,824 | 151,588 | 219,136 | 1.45× | exact |

"Exact" means the segment region equals `304·m + 17·Σ_j K_j + P + 72·N + S`
byte for byte, with only the manifest and the per-segment side files left over;
every one of these corpora keeps fewer than 128 documents per shard, so no delta
varint exceeds one byte.

Reading the table:

- The gap to the general bound is entirely the five-byte posting assumption. All
  four corpora encode at `1.00` byte per posting entry, so the general bound is
  1.35× to 2.06× above the actual bytes while the dense corollary is exact. The
  general bound is not loose by accident: it is what a 16 384-document segment
  would need.
- Sharding dominates the small corpora. The 2.05 MB workspace carries 334 836 keys
  for 182 documents — 22 KB of term dictionary per document, because sixteen
  shards each rebuild the vocabulary of the same sources. `12 · Σ_j K_j` is
  4.02 MB of a 6.89 MB index, larger than the postings.
- `S` is not where the bytes go: 0.27 of the corpus in the worst case here, and
  `5 · N = 910` bytes as the only provable floor, three orders of magnitude below
  the measured 559 449.
- The overlay is small by construction: one segment for 24 documents, and the
  merge policy caps the count at 12.

## What this note does not prove

- No wall-clock bound is claimed or tested, only operation counts and procedures.
- The workspace segment count `m ≤ 28` is a steady-state bound. Merges run
  asynchronously, so a burst of ingests can exceed it until the merge lands.
- `S` has no lower bound beyond the per-document framing: a compressible corpus
  can make `S` arbitrarily small relative to its byte length.
- The workspace asymptotics treat `BASE_SNAPSHOT_SHARD_COUNT = 16` and the merge
  policy's `max_segments` as constants. Raising either raises the coefficient,
  not the growth class, but it does raise it linearly.
- The predicate that selects intervals is a *correctness* property (locality), not
  a cost property, and is proven by the tokenizer property tests, not here.
- Nothing here bounds `S` from below, so the theorem says nothing about
  compression ratios.
