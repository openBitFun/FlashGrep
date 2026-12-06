# Index Complexity and Storage Bounds

## Status

Formal note for the base-snapshot segment format: upper bounds on build time and on
the size of the files a segment stores, plus the properties the bounds lean on. Every
lemma names the function that implements it and the test that fails if the code stops
matching the statement. Lemmas 3 to 5 are exact identities and are checked against
real indexes, not only fixtures; theorems 1 and 2 compose them per segment and per
workspace, and both are compared against measured workspaces in the evidence section.

A sharded base snapshot now stores its key table once, in a content-addressed
vocabulary its manifest names (lemma 9), so the term-dictionary term of theorem 2
is a vocabulary plus one four-byte offset column per shard instead of `12 · K_j` per
shard.
That changes the coefficient, not the growth class, and the last section measures
both the saving and the write amplification it buys it with.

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
| `K_g` | distinct keys over every shard of a base snapshot, i.e. its vocabulary size; `K_g ≤ Σ_j K_j` |
| `P` | `Σ_d \|T(d)\|`, the total number of posting entries, summed over segments |
| `S` | `Σ_d` encoded source length, see lemmas 5 and 7 |
| `m`, `m_base`, `m_o` | segment count of the workspace, its base snapshot and its overlay; `m = m_base + m_o` |
| `M` | manifest, vocabulary reference and per-segment side files (`path_map.bin`, segment metadata) |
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

## Lemma 3 — `term_dict.bin` is `280 + 12 · K` bytes, or exactly `280`

**Statement.** A dictionary that carries its own keys is `24 + 4 · 64 + 12 · K`
bytes. A shard of a base snapshot that reads the shared vocabulary (lemma 9) keeps
only its own offsets, `280 + 4 · K` bytes.

**Proof.** The writer emits the magic and version (8 + 4), a flags word (4), the key
count (4), the shard's slice index (4), one `u32` per bucket for the 64 buckets
(256), then for every key an 8-byte key and a 4-byte offset into the posting file.
Nothing else is written; posting lengths live in the posting file. With the external
flag set the writer writes no keys: the keys and the shard's presence map live in the
vocabulary, and the four-byte offsets stay here, in global key order, so the rank
lemma 9 returns indexes this column directly.

Implementation: `write_term_dict_file` and `write_external_term_dict`
([`src/index_engine/segment/term_dict.rs`](../src/index_engine/segment/term_dict.rs)).
Enforced by `bounds::term_dict_bytes_follow_the_key_count` and
`single_shard_base_snapshot_keeps_its_dictionary_inline`.

The eight bytes this costs over the v5 header (272 → 280) buy the flags word and the
slice index; the slice index is what lets one vocabulary answer for all shards.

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
T = 280 + 12 · K  +  (16 + Σ_t cost(t))  +  (16 + 72 · N + S)
  = 312 + 12 · K + Σ_t cost(t) + 72 · N + S
  ≤ 312 + 17 · K + 5 · P + 72 · N + S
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
T = 312 + 17 · K + P + 72 · N + S        (N ≤ 128, exactly)
```

which is not an estimate: every corpus measured below lands on this value byte for
byte. The general five-byte form is what a 16 384-document segment needs. Theorem 1
is stated for a segment that carries its own keys — an overlay segment, a merge
output, or a one-shard snapshot; a shard of a sharded snapshot drops `12 · K_j` and
pays the vocabulary once instead (lemma 9).

## Lemma 6 — query cost

A search for a literal of `c` characters costs, in order: folding `O(c)`; bigram
weights and interval enumeration `O(c · W)`; the covering sort
`O(c · W · log(c · W))`; then, for each covering interval, one bucket lookup plus a
binary search over the bucket's keys, `O(log(K / 64))`, and one posting decode per
candidate document, `O(df_t)`.

In a sharded base snapshot the same probe reads the shared vocabulary (lemma 9): the
bisection runs over the global key list, `O(log(K_g / 64))`, and the offset lookup
adds one bit test and one rank, both `O(1)`. Since `K_j ≤ K_g ≤ Σ_j K_j`, the class is
unchanged and the constant grows by two word operations per probed key.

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

## Lemma 9 — the shared vocabulary is an exact linear function of the key sets

**Statement.** A base snapshot with `S ≥ 2` shards (here `S` is the shard count)
stores its key table in one vocabulary file of exactly

```
V = 280 + 4 · S + 8 · K_g + Σ_j ( ⌈K_g/8⌉ + 4 · ⌈K_g/512⌉ )
```

bytes and gives every shard the external dictionary of lemma 3, `280 + 4 · K_j`, so
the dictionary bytes of the snapshot are `V + Σ_j (280 + 4 · K_j)` against
`S · 280 + 12 · Σ_j K_j` for self-contained dictionaries.

**Proof.** The keys are sorted by `(bucket, key)` and written once, 8 bytes each:
`8 · K_g`. Each shard then needs to answer `postings_offset(key)` for exactly its
own `K_j` keys, which is a presence question and an offset:
- a presence bitmap over the *global* positions, `⌈K_g/8⌉` bytes;
- one absolute rank per 512 bitmap bits, `4 · ⌈K_g/512⌉` bytes, so a rank is one
  read plus a popcount of at most 64 bytes.

The offsets are not here: each shard stores its own, `4 · K_j` bytes, in the same
global key order (lemma 3). The total is the same either way — `4 · Σ_j K_j` is paid
once whichever file holds it — but the split is what decides what a rebuild has to
write, which is the corollary below.

The header is `24 + 4 · 64 = 280` bytes (magic, version, key count, shard count,
flags, 64 bucket counts) and each shard's key count costs one `u32`, `4 · S`. The
file name is a digest of exactly these bytes, so equal key sets give an identical
file and a changed one gives a new name.

A probe is one bisection of the global key list restricted to the key's bucket,
`log2(K_g / 64)` comparisons, then one bit test and one rank that turn the position
into an index, then one `u32` read from the shard's own column; a key the shard does
not post to stops at the bit test. That is lemma 6's cost plus three `O(1)` steps.

**Corollary (when it pays).** Substituting `Σ_j K_j = R · K_g`,

```
V + 280 · S < 280 · S + 12 · Σ_j K_j   ⟺   R > 1 + 0.0166 · S + 35 / K_g
```

using `⌈K_g/8⌉ + 4⌈K_g/512⌉ ≤ 0.1328 · K_g + 1`. One shard never pays: at `S = 1`
the left side is `284 + 12.13 · K_g` against `280 + 12 · K_g`, so the build skips the
file and keeps that dictionary inline. Compare the dense column of the first attempt
below, which needed `R > 1 + S/3` and therefore lost on the two-shard corpus.

**Corollary (the file is a function of the key sets).** `V` is computed from the
sorted keys, each shard's presence bitmap and each shard's key count. An edit that
adds postings but no gram — a longer run of one character, a reordered file — moves
only the offsets, so `V` comes out byte identical and the publish keeps the file it
already has. That is what turns the rewrite cost of such an edit into "the shard
that changed and nothing else"; before the offsets moved out, the same edit
republished the whole vocabulary.

**Where it does not apply.** Overlay segments and merge outputs carry their own keys
(lemma 3's first form): they are single segments, may be read without the base
snapshot's manifest, and nothing deduplicates a `K_j` they do not share.

Implementation: `VocabularyImage::encode` and `Vocabulary::offset_index`
([`src/index_engine/segment/vocabulary.rs`](../src/index_engine/segment/vocabulary.rs)),
installed by `install_base_snapshot_vocabulary`
([`src/index_engine/workspace/base_snapshot/vocabulary_install.rs`](../src/index_engine/workspace/base_snapshot/vocabulary_install.rs)).
Enforced by `vocabulary::tests::sparse_slices_answer_exactly_like_a_map` (a proptest
over random key sets and shard partitions, comparing every probe against a `HashMap`),
`the_vocabulary_is_a_function_of_the_key_sets_alone`, and
`a_document_edit_that_keeps_the_key_set_reuses_the_vocabulary`, which edits one
document of a real two-shard snapshot and checks the vocabulary inode does not move,
`installing_a_vocabulary_preserves_every_shard_lookup`, and
`sharded_base_snapshot_shares_one_vocabulary_across_its_shards`, which builds a real
two-shard snapshot and searches it.

## Theorem 2 — workspace total

A workspace is a base snapshot plus an overlay, and a base snapshot spreads its
documents over `S ≤ 16` shards, each a segment, where `S` comes from the corpus
size ([`src/index_engine/workspace/base_snapshot/reuse.rs:215`](../src/index_engine/workspace/base_snapshot/reuse.rs#L215)).
Writing `m = m_base + m_o ≤ S + 12` for the segment count, summing theorem 1 over the
overlay segments and lemma 9 over the shards,

```
T_ws = Σ_{j ∈ overlay} (312 + 12·K_j + Σ_t cost_j(t) + 72·N_j + S_j)
     + Σ_{j ∈ base}    (312 +  4·K_j + Σ_t cost_j(t) + 72·N_j + S_j)  +  V + M
     ≤ 312 · m + 12 · Σ_inline K_j + 4 · Σ_j K_j + 5 · P + 72 · N + S + V + M
```

where `P = Σ_j P_j`, `Σ_inline K_j` sums only the segments that carry their own keys
(overlay and merge output), and `M` is the manifest, the vocabulary reference and the
per-segment side files (`path_map.bin` and the segment metadata), which are
`O(Σ|path| + m)`. A shard pays `4 · K_j` and no `8 · K_j`: its keys are in the
vocabulary and only its offset column is its own.

The key terms are now split. The shards pay for the vocabulary once, `V`, and
`K_g ≤ Σ_j K_j ≤ P`, because a key that exists in a shard has at least one posting
there. The inline segments pay `12 · K_j` each and `Σ_inline K_j ≤ P` for the same
reason. Together with `V ≤ 344 + 4 · S + 10.2 · K_g` from lemma 9,

```
T_ws ≤ 312 · (S + 12) + 32 · P + 72 · N + S + M + 344 = O(P + N + S + M) = O(N · n̄ · W + S + M)
```

Sharding still frames the postings once per `(term, shard)` — `5 · Σ_j K_j`, hidden
inside the `32 · P` — and it still pays one four-byte offset per `(term, shard)`, but
it no longer multiplies the keys, and none of the factors changes the growth class.
What the coefficient says is that the key table is now a vocabulary plus an offset
column per shard rather than sixteen copies of the same keys, which is what the last
section measures.

**Dense corollary.** When every segment holds at most 128 documents, theorem 1's
sharpened form applies per segment and the workspace bound becomes exact:

```
T_ws = 312 · m + 12 · Σ_inline K_j + 4 · Σ_j K_j + P + 72 · N + S + V + M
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
totals a 16-shard workspace produced with per-shard dictionaries, summed over its
segments, so `K` here is `Σ_j K_j` rather than a global vocabulary; a sharded
workspace built now stores the same postings and documents with `280` per shard
instead of `280 + 12 · K_j` (lemma 9):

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

"Exact" means the segment region equals `312·m + 17·Σ_j K_j + P + 72·N + S` byte
for byte (these workspaces predate the shared vocabulary and were measured with a
`304` per segment, the eight bytes being a header that has since been renumbered),
with only the manifest and the per-segment side files left over;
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
it is worth pricing exactly. Two files grow with the shard count and one does not —
this is the per-shard layout, which the shared vocabulary at the end of this section
then removes the first bullet of:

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

The duplication is now removed instead of tuned: a sharded base snapshot stores one
content-addressed vocabulary and gives every shard the external dictionary of lemma 3.
Two attempts reached the format, and only the second one survived its own
measurements.

### The dense column, which lost on the realistic corpus

The first attempt kept the keys in `keys.bin` and gave every shard a `u32` slot per
*global* key, zero where the shard has no posting:

```
dense = (280 + 8 · K_g) + Σ_j (280 + 4 · K_g)
```

against `Σ_j (272 + 12 · K_j)`. With `R = Σ_j K_j / K_g` the shared table is smaller
iff `3 · R > S + 2`, so at two shards it needed a vocabulary duplicated more than
1.67 times. The 2.46 MB corpus repeats its vocabulary 1.29 times and therefore
*lost* 99 KB, gaining only a second header and a publish problem. On the 16.9 MB
corpus (`R = 6.17`) it won 46% of the dictionary, but that corpus is eight copies of
one source tree — the shape that makes the idea look better than it is.

The publish problem was the blocker. A shard's dense column is a function of
`K_g`, so one new gram anywhere changes every shard's `term_dict.bin`, including
shards whose documents did not change. `term_dict.bin` is a published artifact: a
segment directory is hard-linked into the next snapshot and the publisher refuses to
replace a file whose bytes changed (`immutable base snapshot artifact collision`,
[`build_flow.rs`](../src/index_engine/workspace/base_snapshot/build_flow.rs)), so the
seven untouched shards collided instead of being reused — the guard firing on a real
violation, not a fixture. Replacing the files in place is worse: `keys.bin` is read
by whatever manifest is current, so a reader that opens the index between replacing
the vocabulary and installing the manifest pairs old columns with a new key table and
returns the wrong postings.

### What landed: the sparse column, content addressed and named by the manifest

Lemma 9's layout avoids the first problem by storing presence, not slots, and the
second by naming the vocabulary after its own bytes:

- the vocabulary is `vocab-<3 × crc32>.bin`, a digest of the keys and presence maps it
  holds, so a publish never mutates one — it adds a new name;
- the manifest carries the name, the key count and the shard count, so a reader that
  opens the old manifest keeps mapping the old vocabulary, and never pairs new keys
  with old offsets;
- a shard's `term_dict.bin` is `280 + 4 · K_j` (lemma 3): the header names the slice
  and the column holds that shard's own offsets, so the file depends on that shard's
  documents alone. An untouched shard publishes the exact bytes it published before
  and the hard-link reuse of the publish path is untouched;
- the superseded vocabulary is removed only after the manifest that names the new one
  is in place ([`vocabulary_install.rs`](../src/index_engine/workspace/base_snapshot/vocabulary_install.rs)).
  A reader still mapping it keeps the bytes; a reader that opens it by path after
  removal gets a retryable miss rather than a mismatched pair.

The offsets were written into the vocabulary first, which costs nothing in bytes —
`4 · Σ_j K_j` is paid whichever file holds the column — and everything in write
amplification: any edit that moved a posting offset rewrote the whole 1.6–2.9 MB
file. The split above is the version that survived, and the rebuild table below is
what decided it.

Both layouts were built once per corpus from the same sources, bytes read off disk,
and the index-only search path timed with the same five patterns and warmups. The
inline column is the counterfactual for the same key sets,
`S · 280 + 12 · Σ_j K_j`:

| corpus | `S` | `K_g` | `Σ_j K_j` | `R` | inline `term_dict` | vocabulary | offset columns | dictionary Δ | index v5 → v7 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |
| 1.85 MB, 162 docs | 1 | — | 86,631 | 1.00 | 1,039,844 | — | 1,039,852 | +8 (header only) | 2,534,055 → 2,533,571 |
| 2.46 MB, 214 docs | 2 | 191,068 | 246,503 | 1.29 | 2,958,596 | 1,579,592 | 986,572 | −13.3% | 5,765,003 → 5,372,054 (−6.8%) |
| 16.9 MB, 1288 docs | 8 | 86,631 | 534,895 | 6.17 | 6,420,980 | 785,432 | 2,141,820 | −54.4% | 17,560,198 → 14,062,758 (−19.9%) |

Every figure is lemma 9's identity to the byte: on the two-shard corpus
`280 + 4·2 + 8·191,068 + 2·(23,884 + 4·374) = 1,579,592` bytes of vocabulary plus
`2 · 280 + 4 · 246,503 = 986,572` of offset columns, which is the same `2,566,164` a
single-file vocabulary takes. The one-shard corpus writes no vocabulary at all, as the
corollary requires, and its index differs from v5 only by the eight-byte header growth
and a few hundred bytes of manifest metadata.

The two-shard row is the one worth keeping in mind: `R = 1.29` clears lemma 9's
threshold `1.033` comfortably, where the dense column's `1.67` was out of reach. The
sparse column wins on any corpus that duplicates its vocabulary by more than a
shard's worth, which is every corpus that has more than one shard.

The postings and document files are byte identical between the layouts — sharding
duplicates keys, not postings — so the whole index delta is the dictionary delta.

### Cost of the change: query path unchanged, rebuild local again

The query path does not move. A probe is one bisection of the global key list inside
the key's bucket, `log2(K_g/64) ≈ 11.6` comparisons on the two-shard corpus against
the `log2(K_j/64) ≈ 11.7` of the shard's own table, then one bit test, one rank and
one `u32` read from the shard's own column. Measured medians over repeated runs, same
corpus, same patterns:

| corpus | index-only p50, v5 | index-only p50, v7 |
| --- | ---: | ---: |
| 1.85 MB (one shard, identical probe in both layouts) | 4.31 / 4.23 / 4.14 ms | 4.15 / 4.17 / 3.89 ms |
| 2.46 MB | 5.52 / 5.75 / 5.50 ms | 5.83 / 5.70 ms |
| 16.9 MB | 31.73 / 31.55 ms | 31.71 / 31.51 ms |

The single-shard row runs the same code in both layouts, so its spread is the noise
floor: ±5%. The other two rows move inside it, which is why no dictionary-probe cost
is claimed beyond lemma 6's operation counts.

The rebuild is where the split shows. Lemma 9's corollary makes the vocabulary a
function of the key sets, so an edit that adds postings but no gram keeps the file, and
a shard's column is a quarter of what a self-contained dictionary costs. Measured on
the same corpora, one changed document, bytes counted by inode change:

| corpus | what the edit adds | rewritten, v5 | rewritten, v7 | of which vocabulary |
| --- | --- | ---: | ---: | ---: |
| 1.85 MB, 1 shard | new grams | 2,534,924 | 2,534,867 | — (inline) |
| 2.46 MB, 2 shards | new grams | 2,914,534 | 3,470,791 | 1,579,922 |
| 2.46 MB, 2 shards | postings only | 2,914,534 | **1,890,330** | — (reused) |
| 16.9 MB, 8 shards | new grams | 2,093,703 | 2,402,612 | 785,848 |
| 16.9 MB, 8 shards | postings only | 2,093,703 | **1,578,122** | — (reused) |

The postings-only rows are the answer to "does the edit stay local": the untouched
shards' `postings.bin`, `docs.bin` and `term_dict.bin` keep their inodes, and the
vocabulary keeps its inode too, so the rebuild writes one shard and a manifest. It
costs 35% less than the per-shard layout did, because the touched shard's dictionary
is `280 + 4 · K_j` instead of `280 + 12 · K_j`. With the offsets in the vocabulary the
same edit wrote 3,972,357 bytes on the two-shard corpus and 4,234,397 on the
eight-shard one — the whole vocabulary, for a change that touched no key.

An edit that does add a gram still pays the vocabulary, and then the total exceeds the
per-shard layout: 3,470,791 against 2,914,534 at two shards, 2,402,612 against
2,093,703 at eight. That is the trade lemma 9's `R` threshold prices for storage only;
the write side depends on how often the corpus gains vocabulary, which is why the two
scenarios are measured separately rather than averaged.

`sharded_base_snapshot_keeps_reused_shards_and_swaps_only_the_vocabulary` and
`a_document_edit_that_keeps_the_key_set_reuses_the_vocabulary` pin both rows.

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
- The vocabulary bounds *storage*, not the bytes a rebuild writes. A change that adds
  a key republishes the whole file — measured, not bounded, in the rebuild table —
  while a change that adds only postings leaves it alone.
