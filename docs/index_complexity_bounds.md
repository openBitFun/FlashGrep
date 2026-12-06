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
documents over `S ≤ 16` shards, each a segment, where `S` comes from the corpus
size ([`src/index_engine/workspace/base_snapshot/reuse.rs:215`](../src/index_engine/workspace/base_snapshot/reuse.rs#L215)).
Writing `m = m_base + m_o ≤ S + 12` for the segment count and summing theorem 1
over the shards,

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
T_ws ≤ 304 · (S + 12) + 22 · P + 72 · N + S + M = O(P + N + S + M) = O(N · n̄ · W + S + M)
```

Sharding multiplies the term dictionary by up to sixteen and frames the postings
once per `(term, shard)`, but both factors are absorbed into a constant on the
posting volume, so neither changes the asymptotics. What they change is the
*coefficient*: the term dictionary and the framing both scale with `Σ_j K_j`, so
the shard count is the parameter that sets how much of a workspace is key table
rather than postings. At sixteen shards the term dictionary is the largest of the
three files on the corpora measured below; at the count the build now derives it
stops being.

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

The same builds produced the fold and fallback measurements quoted in
[`src/tokenizer/mod.rs`](../src/tokenizer/mod.rs) and in the pull request that
introduced `tokenizer::fold`. The per-segment identity behind these sums is what
`bounds::term_dict_bytes_follow_the_key_count` and the workspace table below
check directly.
### Workspaces

Four base snapshots and one published overlay, every base spread over the sixteen
shards that were the fixed assignment when they were built. `bound` is theorem 2
with the five-byte posting term, `sharp` is the dense corollary, and `Σ_j K_j` is
the summed per-shard key count that sharding inflates:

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
  4.02 MB of a 6.89 MB index, larger than the postings. That measurement is what
  the next section acts on: the build no longer asks for sixteen shards on a
  corpus this size.
- `S` is not where the bytes go: 0.27 of the corpus in the worst case here, and
  `5 · N = 910` bytes as the only provable floor, three orders of magnitude below
  the measured 559 449.
- The overlay is small by construction: one segment for 24 documents, and the
  merge policy caps the count at 12.
## What the shard count costs, and the count the build chooses

Sharding is the one place where a workspace departs from a global dictionary, so
it is worth pricing exactly. Two files grow with the shard count and one does not:

- the term dictionary is rebuilt *per shard*, so a term present in `k` shards is
  paid for `k` times: `Σ_j K_j ≤ S · K_global`;
- the postings are framed once per `(term, shard)`, which is why lemma 4 writes
  the file as `P + 5 · Σ_j K_j`: the entries `P` are identical for any shard
  count, because every document lives in exactly one shard (`Σ_j P_j = P`), but
  the five bytes per key are paid per shard;
- the document table is untouched, since `Σ_j N_j = N` and each record is the
  same 72 bytes.

So the count only ever trades key-table bytes for parallelism. A corpus that fits
in a shard does not need sixteen of them, and the build used to always ask for
sixteen. `base_snapshot_shard_count`
([`reuse.rs:215`](../src/index_engine/workspace/base_snapshot/reuse.rs#L215))
sizes it from the corpus instead: one to two megabytes per shard, rounded up to a
power of two, capped at 16. Rounding to a power of two keeps the count still
while a corpus grows — it only moves when the corpus doubles — and deriving it
from the corpus rather than from the host keeps it identical on every machine,
which is what the Chromium shard matrix was protecting when it rejected a
worker-count-derived assignment.

The same three corpora, built twice, once with the count pinned to the previous
constant and once with the policy above:

| corpus | shards | `Σ_j K_j` | term dict | postings + docs | index |
| --- | ---: | ---: | ---: | ---: | ---: |
| 1.75 MB, 161 docs | 16 | 292,581 | 3.35 MB | 2.38 MB | 5.73 MB |
| 1.75 MB, 161 docs | **1** | 85,813 | 0.98 MB | 1.40 MB | **2.38 MB** |
| 2.34 MB, 213 docs | 16 | 476,836 | 5.46 MB | 3.75 MB | 9.21 MB |
| 2.34 MB, 213 docs | **2** | 245,632 | 2.81 MB | 2.64 MB | **5.46 MB** |
| 14.03 MB, 1288 docs | 16 | 834,068 | 9.55 MB | 11.83 MB | 21.38 MB |
| 14.03 MB, 1288 docs | **8** | 529,419 | 6.06 MB | 10.42 MB | **16.48 MB** |

The index shrinks by 58%, 41% and 23% on the three corpora, and the postings file
shrinks with it even though its entry count is identical — the framing term is
the difference. `Σ_j K_j` keeps growing toward `S · K_global` as shards get
bigger, so the curve is not flat: the 14.03 MB corpus still duplicates its 85,813
key vocabulary 6.2 times at eight shards.

Two consequences that are not visible in the table. The count only moves when a
corpus doubles, and each move renumbers the shards, so that build is a full
rebuild: `base_snapshot_reshards_when_the_shard_count_changes` pins the two
layouts and checks that a renumbered shard never reuses a segment from the other
one. And the cap binds above 32 MB, so a 59 MB repository still gets sixteen
shards of 3.7 MB each and sees no change; raising the target or the cap is the
next lever, and it is the same trade at a different scale.

The duplication can also be removed outright instead of tuned. That was built,
measured and left out of the format on this branch; the next two subsections are
the record, because the arithmetic says the idea is worth exactly one shard count
and the publish path says it costs more than the bytes.

### Shared key table: `(280 + 8 · K_global) + Σ_j (280 + 4 · K_global)`

Deduplicating the vocabulary means the shards stop storing keys. In the v6
dictionary each one stores a `u32` per *global* key instead — zero where the shard
has no posting — and the keys themselves live once, in `<snapshot>/keys.bin`. So
the dictionary becomes

    dense = (280 + 8 · K_global) + Σ_j (280 + 4 · K_global)

against the per-shard `Σ_j (272 + 12 · K_j)` of lemma 3. Writing `R = Σ_j K_j / K_global`
for the duplication the shard count produces, the shared table is smaller iff
`3 · R > S + 2`; at one shard it can only add a header, and at eight it needs a
vocabulary duplicated more than 3.3 times. Measured, on the same three corpora,
one build per layout, bytes read off disk and the index-only search path timed
with the same five patterns and warmups on both sides:

| corpus | `S` | `K_global` | `Σ_j K_j` | `R` | `term_dict` + `keys.bin` | index | index-only p50 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | --- |
| 1.85 MB, 162 docs | 1 | 86,631 | 86,631 | 1.00 | 1,039,844 → 1,040,132 (+288) | 2,533,563 → 2,533,851 | 5.13 / 5.22 → 5.33 / 5.55 ms |
| 2.46 MB, 214 docs | 2 | 191,068 | 246,503 | 1.29 | 2,958,580 → 3,057,928 (+3.4%) | 5,764,355 → 5,863,699 (+1.7%) | 6.94 / 7.27 → 6.93 / 6.42 ms |
| 16.9 MB, 1288 docs | 8 | 86,631 | 534,895 | 6.17 | 6,420,916 → 3,467,760 (−46.0%) | 17,556,304 → 14,603,148 (−16.8%) | 33.8 / 41.9 → 42.1 / 39.7 ms |

The 2-shard row is the realistic middle and it loses: `R = 1.29` sits just under
the `(S + 2) / 3 = 1.33` threshold, so the per-shard column costs 542,532 bytes
where the deduplicated keys save 443,480: `+99,052` before the second header,
`+99,348` measured. Only a corpus that repeats most of its vocabulary across
shards pays, and then it pays well — 8 copies of one source tree share 6.17 times,
and the whole index drops 16.8%. The index column
moves by exactly the dictionary delta, because postings and documents are byte
identical: sharding duplicates keys, not postings.

The query path does not move. A probe is one bisection of one table: `log2 86,631
≈ 16.4` comparisons against the `log2 66,862 ≈ 16.0` of the shard's own table at
eight shards, with the same two-level bucket-then-key shape and one offset column
read instead of one key comparison. The measured medians stay inside the
run-to-run spread of a single layout. What does move is the rebuild cost, in the
next subsection.

### Why it is not in the format: the vocabulary is not content addressed

`term_dict.bin` is a published artifact. A segment directory is hard-linked into
the next snapshot, and the publisher refuses to replace a file whose bytes changed
(`immutable base snapshot artifact collision`,
[`build_flow.rs:549`](../src/index_engine/workspace/base_snapshot/build_flow.rs#L549)).
A shared key table breaks that: a shard's column is a function of `K_global`, so
one new gram anywhere in the corpus changes the dictionary of *every* shard,
including shards whose documents did not change. Measured on the 16.9 MB corpus,
adding a single file rewrote `keys.bin` and all eight columns, 3.47 MB of
dictionary where a per-shard layout rebuilds one 0.80 MB dictionary, and the seven
untouched shards then collided at publish time instead of being reused — the guard
firing on a real violation, not a fixture.

Replacing the files in place instead of colliding is worse. `keys.bin` is read by
whatever manifest is current, so a reader that opens the index between replacing
the vocabulary and installing the manifest pairs the old columns with the new key
table and returns the wrong postings. That window is exactly what the manifest
switch exists to close, so a shared vocabulary has to be either content addressed
(`keys-<hash>.bin`, named by the manifest) or folded into the segment id — a change
to the publish path, not to the writer.

### What the same bytes buy with a sparse column

Storing a `K_global`-bit presence map per shard plus its rank structure
(`0.125 · K_global + 0.1875 · K_global`) and the shard's own `4 · K_j` offsets
prices as

    sparse = (280 + 8 · K_global) + Σ_j (280 + 0.3125 · K_global + 4 · K_j)

which on the measured `K_global` and `Σ_j K_j` of the table above is 2.63 MB
against 2.96 MB (−11%) at two shards, 3.05 MB against 6.42 MB (−52%) at eight,
and 1.07 MB against 1.04 MB (+2.6%) at one, where there is nothing to
deduplicate. It is the only form of the idea that is smaller at every shard count
above one, and it inherits the publication constraint unchanged, so it is worth
building only together with the vocabulary naming above.

## What this note does not prove

- No wall-clock bound is claimed or tested, only operation counts and procedures.
- The workspace segment count is bounded by the derived shard count plus the
  overlay's `max_segments`; it is a steady-state bound, and merges run
  asynchronously, so a burst of ingests can exceed it until the merge lands.
- `S` has no lower bound beyond the per-document framing: a compressible corpus
  can make `S` arbitrarily small relative to its byte length.
- The workspace asymptotics treat the shard cap `16` and the merge policy's
  `max_segments` as constants. Raising either raises the coefficient, not the
  growth class, but it does raise it linearly.
- The predicate that selects intervals is a *correctness* property (locality), not
  a cost property, and is proven by the tokenizer property tests, not here.
- Nothing here bounds `S` from below, so the theorem says nothing about
  compression ratios.
