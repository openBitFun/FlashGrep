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
shard. That vocabulary is itself a directory over `B ≤ 512` content-addressed blocks
split by key hash, so a publish that adds keys rewrites only the blocks those keys land
in — `11.3×` less vocabulary written on the two-shard corpus for `1.8%` more vocabulary
stored.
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
| `B`, `K_b` | blocks in a vocabulary directory, `B ≤ 512`, and the keys block `b` holds, `Σ_b K_b = K_g` (lemma 9) |
| `T` | the block target of `384` keys that sets `B` from `K_g` (lemma 9) |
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
slot lookup picks a block of `K_g/B` keys, the bisection runs inside it,
`O(log(K_g / B))`, and the offset lookup adds one bit test and one rank, both
`O(1)`.
Since `K_j ≤ K_g ≤ Σ_j K_j`, the class is unchanged and the constant grows by two word
operations per probed key.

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

## Lemma 9 — the shared vocabulary is a directory over content-addressed blocks

**Statement.** A base snapshot with `S ≥ 2` shards stores its key table as one
*directory* of `D = 28 + 4 · S + B · (20 + 4 · S)` bytes plus `B` *block* files, block
`b` holding `K_b` keys in `24 + 8 · K_b + S · (⌈K_b/8⌉ + 4 · ⌈K_b/512⌉)` bytes, with
`Σ_b K_b = K_g`:

```
V = 28 + 4 · S + B · (20 + 4 · S) + Σ_b [ 24 + 8 · K_b + S · ( ⌈K_b/8⌉ + 4 · ⌈K_b/512⌉ ) ]
```

Every shard keeps the external dictionary of lemma 3, `280 + 4 · K_j`, so the
dictionary bytes of the snapshot are `V + Σ_j (280 + 4 · K_j)` against
`S · 280 + 12 · Σ_j K_j` for self-contained dictionaries.

**Proof.** The directory is `magic(8) + version(4) + sub_blocks(4) + key_count(4) +
shard_count(4) + block_count(4) = 28` bytes, then each shard's key total (`4 · S`), then
one entry per block: `slot(4) + key_count(4) + digest(12)` plus that block's per-shard
presence counts (`4 · S`). A block is `magic(8) + version(4) + slot(4) + key_count(4) +
shard_count(4) = 24` bytes, then its own keys at 8 bytes each, then per shard a
`⌈K_b/8⌉`-byte bitmap and `4 · ⌈K_b/512⌉` bytes of ranks.

The ranks inside a block are relative to the block; the offsets of the earlier blocks
are the prefix sums of the directory's per-shard counts, computed once at open. That is
what makes a block a function of its own keys: the position a shard needs is
`base_j(b) + rank_in_block(b, j, key)`, so adding a key to block `b` moves no key in
any other block, where an absolute rank would have shifted every later one. Hence the
corollary below, which is the whole reason for the split.

Which block a key belongs to is a function of the key alone — hash to one of 64
buckets, then to one of `2^i` sub-ranges of the same hash — so the partition of a key
set does not depend on which other keys exist. `sub_blocks` is the smallest power of two
with `K_g / (64 · 2^i) ≤ 384`, capped at 8, which bounds the file count of a snapshot at
`B ≤ 512` ([`sub_block_count`, `block_slot`](../src/index_engine/segment/vocabulary.rs)).

A probe is one bisection of a block's `K_g/B` keys, `log2(K_g/B)` comparisons, then one
bit test, one rank and one `u32` read from the shard's own column: lemma 6's cost with a
slightly shorter bisection, plus one `mmap` the first time a query lands in a block.

**Bound.** Using `⌈x/n⌉ ≤ x/n + 1` once per block and `Σ_b K_b = K_g`,

```
V ≤ 28 + 4 · S + 8 · K_g + 0.133 · S · K_g + B · (44 + 9 · S)
  ≤ 28 + 4 · S + 10.13 · K_g + min(512, K_g/192) · (44 + 9 · S)      (S ≤ 16)
```

The last term is what chunking costs over the single-file layout of the first version,
and it is `O(min(512, K_g/192) · S)` — constant in `K_g` above 98,304 keys, which is why
it cannot move the growth class of theorem 2. The measured overhead reaches 88% of the
bound at two shards (`27,938` bytes against `31,744`, `B = 512`) and 77% at eight
(`22,844` against `29,696`, `B = 256`).

**Corollary (when it pays).** The shared layout beats the inline one iff
`V < 8 · R · K_g` with `R = Σ_j K_j / K_g`, i.e.

```
R > 1 + 0.0166 · S + (44 + 9 · S) · B / (8 · K_g) + (28 + 4 · S) / (8 · K_g)
  ≈ 1.029 + 0.022 · S      with B at its worst case, B = K_g / 192
```

At two shards that is `1.074` and the measured `R` is `1.29`; at eight shards `1.209`
against `6.17`. The one-shard case still skips the file entirely and keeps the
dictionary inline (lemma 9's first version, unchanged), because `R = 1` can never clear
the threshold.

**Corollary (a publish rewrites the blocks the new keys land in).** Take a snapshot with
key set `K` and a publish that adds `u` keys. The directory is rewritten either way,
`D` bytes. A key lands in a block chosen by its hash, so the number of blocks that
change is the number of occupied bins,
`touched = B · (1 − (1 − 1/B)^u) ≈ B · (1 − e^{−u/B})`, and each costs
`(K_g/B) · (8 + S/8)` bytes. The single-file layout costs `≈ 8 · K_g + D_single` for the
same publish, so chunking saves a factor

```
8 · K_g / (touched · (K_g/B) · (8 + S/8)) ≈ B / touched
```

and its storage overhead `≤ B · (44 + 9 · S)` is repaid by one publish that touches
fewer than `0.93 · B` blocks at two shards and `0.82 · B` at eight, i.e. by any publish
that adds well under `B` keys. Measured, with `u` read off the directory's key count
before and after:

| corpus | `B` | new keys `u` | `touched` predicted | `touched` measured | vocabulary rewritten |
| --- | ---: | ---: | ---: | ---: | ---: |
| 2.46 MB, 2 shards | 512 | 40 | 38.5 | 40 | 139,934 B (was 1,579,922) |
| 16.9 MB, 8 shards | 256 | 46 | 42.3 | 46 | 155,884 B (was 785,848) |
| 16.9 MB, 8 shards, 3 new grams | 256 | 3 | 3.0 | 3 | 22,788 B |

The model is the reason the split is worth its bytes: `11.3×` less vocabulary written at
two shards and `5.0×` at eight, for `1.8%` and `2.9%` more vocabulary stored.

**Where it does not apply.** Overlay segments and merge outputs carry their own keys
(lemma 3's first form): they are single segments, may be read without the base
snapshot's manifest, and nothing deduplicates a `K_j` they do not share.

Implementation: `VocabularyImage::encode` (directory and blocks),
`Vocabulary::open`/`offset_index` (prefix sums, lazy block mapping, one reader per live
directory) and `vocabulary_directory_blocks` (what the publish sweep keeps), all in
[`src/index_engine/segment/vocabulary.rs`](../src/index_engine/segment/vocabulary.rs),
installed by `install_base_snapshot_vocabulary`
([`src/index_engine/workspace/base_snapshot/vocabulary_install.rs`](../src/index_engine/workspace/base_snapshot/vocabulary_install.rs)).
Enforced by `vocabulary::tests::sparse_slices_answer_exactly_like_a_map` (a proptest
over random key sets, shard partitions and block counts, comparing every probe against a
`HashMap`), `the_vocabulary_is_a_function_of_the_key_sets_alone`,
`one_new_key_rewrites_exactly_one_block`, `the_block_split_tracks_the_key_count`,
`vocabulary_names_its_own_bytes_and_rejects_a_truncated_file`,
`installing_a_vocabulary_preserves_every_shard_lookup`,
`sharded_base_snapshot_shares_one_vocabulary_across_its_shards`, and
`only_the_vocabulary_the_published_manifest_names_survives`.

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
reason. Together with lemma 9's `V ≤ 28 + 4 · S + 10.13 · K_g + 96,256`,
`K_g ≤ P` and `96,256 ≥ min(512, K_g/192) · (44 + 9 · S)` for every `S ≤ 16`,

```
T_ws ≤ 312 · (S + 12) + 30 · P + 72 · N + S + M + 96,284
     = O(P + N + S + M) = O(N · n̄ · W + S + M)
```

Sharding still frames the postings once per `(term, shard)` — `5 · Σ_j K_j`, hidden
inside the `30 · P` — and it still pays one four-byte offset per `(term, shard)`, but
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
Three attempts reached the format, and each one survived only the measurements the
next one was built to fix.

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

### What landed: a sparse column, a directory of blocks, and a manifest that names both

Lemma 9's layout avoids the first problem by storing presence, not slots, and the
second by naming everything after its own bytes:

- the vocabulary is a **directory** `vocabdir-<3 × crc32>.bin` plus `B ≤ 512` **blocks**
  `vocab-<3 × crc32>.bin`, each a digest of its own bytes, so a publish never mutates
  one — it adds new names;
- the manifest carries the directory's name, so a reader that opens the old manifest
  keeps mapping the old vocabulary, and never pairs new keys with old offsets;
- one new key changes the block it hashes into and the directory that lists it, and
  nothing else. That is what turned the failing case of the second version — a publish
  that adds a gram and therefore rewrote all 1.58 MB — into 140 KB;
- a shard's `term_dict.bin` is `280 + 4 · K_j` (lemma 3): the header names the slice
  and the column holds that shard's own offsets, so the file depends on that shard's
  documents alone. An untouched shard publishes the exact bytes it published before
  and the hard-link reuse of the publish path is untouched;
- the superseded directory and the blocks it named are removed only after the manifest
  that names the new one is in place
  ([`vocabulary_install.rs`](../src/index_engine/workspace/base_snapshot/vocabulary_install.rs)).
  A reader still mapping them keeps the bytes; a reader that opens one by path after
  removal gets a retryable miss rather than a mismatched pair.

The offsets were written into the vocabulary first, which costs nothing in bytes —
`4 · Σ_j K_j` is paid whichever file holds the column — and everything in write
amplification: any edit that moved a posting offset rewrote the whole 1.6–2.9 MB
file. Moving the column back to the shards fixed that and left a second version whose
only failing case was an edit that *adds* a gram, which rewrote the whole vocabulary
again. Chunking by key hash fixed that in turn, at the 1.8% of vocabulary the table
below prices it at. Each version is measured in the same run, so the tables carry a
column per version rather than a rewritten history.

All three layouts were built once per corpus from the same sources, bytes read off
disk, and the index-only search path timed with the same five patterns and warmups. The
inline column is the counterfactual for the same key sets,
`S · 280 + 12 · Σ_j K_j`:

| corpus | `S` | `K_g` | `Σ_j K_j` | `R` | inline `term_dict` | vocabulary v7 | vocabulary v8 (dir + blocks) | offset columns | dictionary Δ, v8 | index v5 → v8 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |
| 1.85 MB, 162 docs | 1 | — | 86,631 | 1.00 | 1,039,844 | — | — | 1,039,852 | +8 (header only) | 2,534,055 → 2,533,571 |
| 2.46 MB, 214 docs | 2 | 191,068 | 246,503 | 1.29 | 2,958,596 | 1,579,592 | 1,607,530 = 14,372 + 1,593,158 | 986,572 | −12.3% | 5,765,003 → 5,399,995 (−6.3%) |
| 16.9 MB, 1288 docs | 8 | 86,631 | 534,895 | 6.17 | 6,420,980 | 785,432 | 808,276 = 13,372 + 794,904 | 2,141,820 | −54.1% | 17,560,198 → 14,085,605 (−19.8%) |

Every figure is lemma 9's identity to the byte. On the two-shard corpus the directory is
`28 + 4·2 + 512·28 = 14,372` and the 512 blocks sum to `1,593,158`, so the vocabulary is
`1,607,530` and with `2 · 280 + 4 · 246,503 = 986,572` of offset columns the dictionary
is `2,594,102` — which the example recomputes from the parsed layout before comparing it
with the bytes on disk, so the identity is checked by the measurement itself, not read
off it. The eight-shard corpus nets out at `2,950,096`. The one-shard corpus writes no
vocabulary at all, as the corollary requires, and its index differs from v5 only by the
eight-byte header growth and a few hundred bytes of manifest metadata.

The chunked layout costs `27,938` bytes of vocabulary on the two-shard corpus (`+1.8%`)
and `22,844` on the eight-shard one (`+2.9%`): `0.52%` and `0.16%` of their indexes,
which is lemma 9's `B · (44 + 9 · S)` overhead and buys the block-local rebuild below.

The two-shard row is the one worth keeping in mind: `R = 1.29` clears lemma 9's
threshold `1.074` comfortably, where the dense column's `1.67` was out of reach. The
sparse column wins on any corpus that duplicates its vocabulary by more than a
shard's worth, which is every corpus that has more than one shard. Chunking moves that
threshold by less than five percent of `R`: it costs `B · (44 + 9 · S)` bytes, and the
blocks it buys back are paid for by the first publish that adds fewer than `≈ 0.9 · B`
keys.

The postings and document files are byte identical between the layouts — sharding
duplicates keys, not postings — so the whole index delta is the dictionary delta.

### Cost of the change: query path unchanged, rebuild local again

The query path does not move. A probe is one slot lookup, then one bisection of
`K_g/B ≈ 373` keys inside the block — `8.5` comparisons on the two-shard corpus against
the `log2(K_j/64) ≈ 11.7` of the shard's own table — then one bit test, one rank and one
`u32` read from the shard's own column. Measured medians over repeated runs, same
corpus, same patterns:

| corpus | index-only p50, v5 | index-only p50, v7 | index-only p50, v8 | index-only p50, v8 with one snapshot open |
| --- | ---: | ---: | ---: | ---: |
| 1.85 MB (one shard, identical probe in every layout) | 4.31 / 4.23 / 4.14 ms | 4.15 / 4.17 / 3.89 ms | 4.19 / 4.11 ms | 3.78 / 3.95 / 3.74 ms |
| 2.46 MB | 5.52 / 5.75 / 5.50 ms | 5.83 / 5.70 ms | 5.72 / 5.84 / 5.66 ms | 5.42 / 5.47 / 5.50 ms |
| 16.9 MB | 31.73 / 31.55 ms | 31.71 / 31.51 ms | 31.62 / 31.46 ms | 30.31 / 30.47 / 30.49 ms |

The single-shard row runs the same code in every layout, so its spread is the noise
floor: ±5%. The other two rows move inside it, which is why no dictionary-probe cost
is claimed beyond lemma 6's operation counts.

That parity is a property of the reader, not of the format: reading the directory and
building one slot entry per block is what a search used to spend on mapping one file.
The first version mapped every block when the snapshot was opened and cost `27 ms` per
query instead of `5.7`; mapping blocks on the first probe that lands in one brought it
back, and handing a live directory's reader out again rather than rebuilding it is what
keeps `Vocabulary::open` out of the per-query path at all. A block that is not probed
is never opened, and one that is probed is length-checked against the directory on that
first map.

The last column is the same format with one fewer snapshot open per search. A search
used to open the snapshot twice: once in `SearchEngine::search_with_filter`, only to
learn whether an index existed at all, and once inside the search itself. That check now
reads the manifest, which is where the search starts anyway, so a search opens the
snapshot once. The A/B is the two columns side by side: stashing the change and
re-running the same corpora in the same session gives `5.82 / 5.69 ms` at two shards and
`31.59 / 31.58 ms` at eight, i.e. the `4-5%` in the table is the redundant open and not
machine drift. Nothing about the layout moves, which is why the rebuild rows below are
byte-identical before and after.

The rebuild is where the split shows. Lemma 9's corollary makes each block a function of
the keys it holds, so an edit that adds postings but no gram keeps the directory and
every block, and a shard's column is a quarter of what a self-contained dictionary
costs. Measured on the same corpora, one changed document, bytes counted by inode
change:

| corpus | what the edit adds | rewritten, v5 | rewritten, v7 | rewritten, v8 | blocks rewritten, v8 | of which vocabulary, v8 |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| 1.85 MB, 1 shard | new grams | 2,534,924 | 2,534,867 | 2,534,867 | — | — (inline) |
| 2.46 MB, 2 shards | new grams (`u = 40`) | 2,914,534 | 3,470,791 | **2,030,806** | 40 / 512 | 139,934 |
| 2.46 MB, 2 shards | postings only | 2,914,534 | **1,890,330** | **1,890,333** | 0 / 512 | — (reused) |
| 2.46 MB, 2 shards | text only, no new gram | 2,914,534 | 1,888,276 | 1,888,276 | 0 / 512 | — (reused) |
| 16.9 MB, 8 shards | new grams (`u = 46`) | 2,093,703 | 2,402,612 | **1,772,651** | 46 / 256 | 155,884 |
| 16.9 MB, 8 shards | postings only | 2,093,703 | **1,578,122** | **1,578,125** | 0 / 256 | — (reused) |
| 16.9 MB, 8 shards | text only, 3 new grams | — | — | 1,602,086 | 3 / 256 | 22,788 |

The postings-only rows are the answer to "does the edit stay local": the untouched
shards' `postings.bin`, `docs.bin` and `term_dict.bin` keep their inodes, and the
vocabulary keeps its inode too, so the rebuild writes one shard and a manifest. It
costs 35% less than the per-shard layout did, because the touched shard's dictionary
is `280 + 4 · K_j` instead of `280 + 12 · K_j`. With the offsets in the vocabulary the
same edit wrote 3,972,357 bytes on the two-shard corpus and 4,234,397 on the
eight-shard one — the whole vocabulary, for a change that touched no key.

An edit that does add a gram no longer republishes the vocabulary: the directory names
every block, so the publish writes the blocks the new keys landed in and the directory
that points at them. On the two-shard corpus that is `139,934` bytes of vocabulary
against `1,579,922` — `11.3×` less, and the whole rebuild drops from `3,470,791` to
`2,030,806`, which is now *below* the per-shard layout's `2,914,534`. At eight shards
it is `5.0×` less vocabulary and `1,772,651` against `2,402,612`. Lemma 9's
`B · (1 − e^{−u/B})` model predicts `38.5` touched blocks for `u = 40` and `42.3` for
`u = 46`; the example reports `40` and `46`, so the model is off by one block at two
shards and inside 10% at eight, which is the whole reason the split is worth its
`+1.8%` of vocabulary.

The text-only rows are the check that none of this is bought with a rebuild that no
longer stays local: an edit that gains no key reuses the directory and every block, and
one that gains three grams at eight shards rewrites three blocks and the directory,
`22,788` bytes.

`sharded_base_snapshot_keeps_reused_shards_and_swaps_only_the_vocabulary`,
`a_document_edit_that_keeps_the_key_set_reuses_the_vocabulary` and
`one_new_key_rewrites_exactly_one_block` pin the rows.

### Which entry point pays for the open, and which does not

Lemma 6 counts the work a query does once it holds a reader. The entry point decides
whether it holds one at all, and whether it also pays to make the index consistent with
the worktree. The three shipped paths differ by exactly that:

- `SearchEngine::search_with_filter` keeps one `WorkspaceIndex` for the engine's lifetime
  and searches the view that index already resolved: the base reader, the worktree diff
  and the overlay segments are opened and built once and reused, and a worktree probe
  runs at most once per `probe_interval` rather than per call. The engine opens no
  committed reader of its own — the existence check reads the manifest instead of opening
  the snapshot a second time.
- The daemon keeps a repo runtime whose base reader is created when a publication lands
  (`open_base_snapshot_reader` caches it, publishing clears it) and whose overlay is
  materialized by the dirty-catalog probe, so a warm query opens nothing and diffs
  nothing.
- The MCP bridge is the daemon path: it forwards `search` to a running daemon, and calls
  `open_repo` per tool call, which is a repo-runtime lookup rather than a snapshot open.

Counting the opens directly confirms the split. An env-gated counter on
`IndexReaderFactory::{open_persisted_current, open_committed}`,
`WorkspaceBaseSnapshotIndex::open_read_only` and `Vocabulary::open`, driving the 2.46 MB
corpus through 216 timed `search` requests plus ten `open_repo` requests, records exactly
one `open_persisted_current`, one `open_read_only` and one `Vocabulary::open` for the
whole run — all of them during bootstrap — and 231 `attach_manifest` calls, one per
request plus the bootstrap ones, each of which finds the vocabulary in the reader's
cache rather than opening it. There is no second snapshot open left to remove on that
path.

Splitting an in-process query into its phases shows where its time actually goes, on the
same corpora in the state the daemon left them (dirty catalog, so the diff scans), means
over 20 samples of `postings_offset`, index-only:

| corpus | in-process total | worktree diff | overlay build | base search | dirty search + merge | daemon `search` p50 (p90) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 1.85 MB, one shard | 7.65 ms | 5.02 ms | 1.83 ms | 0.18 ms | 0.04 ms | 0.20 (0.39) ms |
| 2.46 MB, two shards | 9.73 ms | 6.44 ms | 2.08 ms | 0.28 ms | 0.04 ms | 0.22 (0.37) ms |
| 16.9 MB, eight shards | 44.59 ms | 39.46 ms | 2.18 ms | 0.60 ms | 0.05 ms | 0.40 (0.88) ms |

The base search column is the same work lemma 6 counts, and it lands within a factor of
two of the daemon's whole request on every corpus: eight shards cost `0.60 ms` here
against `0.40 ms` over a socket. What the in-process entry point adds is not the query
and not the open — it is the consistency work: a worktree diff plus an overlay build,
`6.9 / 8.5 / 41.6 ms`, which the daemon runs out of band in its dirty-catalog probe and
pays once per publication instead of once per query. The same path's cold open, for
reference, was `7.2 / 26.4 / 41.1 ms` in that session.

These are the numbers before the two rounds below that changed this consistency work; each
of those subsections re-measures the same table.

The lesson for the bounds is that lemma 6's operation count is not where the entry
points diverge: a query that re-derives worktree consistency per call costs what the
diff costs, and no layout choice moves that term. `examples/daemon_search_report`
reproduces the daemon column, `examples/workspace_phase_report` the phase split plus the
served-versus-probe split, and `examples/vocabulary_report` the index-only medians the
table above cross-checks.

### The consistency work does not have to re-read the tree

The daemon serves a published view and reports `ReadyClean`/`ReadyDirty`; the in-process
facade reconciled against the worktree on every query, because a query that landed after
`WorkspaceIndex::snapshot()` had to see the edit made in between. That contract is what
the facade now states instead of what it pays for. What the per-query reconcile was
spending, though, was not the walk:

- The diff read **every file in the repository** and compared a `crc32` of its contents
  against the snapshot, to answer a question the snapshot's own metadata already
  answers. A snapshot records `size` and `modified_at` per path, and the scan reports
  both, so a file whose stat still matches cannot have changed: its recorded hash is
  taken as current and the file is never opened. Only files whose stat moved are read
  and compared by content, which is what keeps a `touch` from looking like an edit.
  Snapshots built from git objects record no modification time, so their files always
  fall through to the content hash.
- The overlay was cleared and republished on every query, even when the dirty set and
  the dirty documents' content were identical to the previous query's. The state the
  publish is built from carries each document's `content_hash`, so it can be stamped:
  `OverlayCache` reuses the materialized reader when the base publication and the stamp
  both match, and replaces the entry otherwise. Stamping the resolved documents rather
  than the dirty path set is what makes this sound — a new file rewritten in place keeps
  the same path set and must not reuse the old overlay, and
  `a_repeat_query_reuses_the_materialized_overlay` pins both halves.
- The remaining walk is a schedule, not a per-query cost. `WorkspaceIndexOptions`
  carries `probe_interval`: a view younger than it answers directly, an older one also
  answers but reports `WorkspaceViewState::ReadyDirty` and is replaced by a background
  probe, and `Duration::ZERO` reconciles before every answer, which is the strong
  consistency a one-shot caller gets. One probe runs at a time; a failure surfaces on
  the next answer as `WorkspaceViewFreshness::refresh_error` instead of being swallowed
  while stale answers keep coming. The default `250 ms` sits between the daemon's `100
  ms` poll fallback and its `300 s` watcher-driven probe, because the walk is the whole
  cost being amortized: an interval shorter than a walk would keep the probe permanently
  in flight.
- Opening the base snapshot was a per-query cost that a published view does not have.
  Opening reads `CURRENT_MANIFEST`, the manifest, and every segment header — on the
  eight-shard corpus that is `1.5 ms` of the `2.1 ms` a served query was still paying.
  A publication replaces the pointer file, so comparing that one small file against the
  publication the cached reader was opened from is enough to know the reader is still
  committed; `WorkspaceBaseSnapshotIndex::committed_manifest_id` reads it and the view
  reuses the reader while it matches.

A/B in one session on identical corpus state, stashing the change, `vocabulary_report`
medians over 40 samples per pattern. The "first fix" column was measured in its own
session, so its absolute values differ slightly from the "before" column re-measured
here:

| corpus | per-query p50: original → first fix → now | cold open + search: original → first fix → now |
| --- | ---: | ---: |
| 1.85 MB, one shard | 4.09 → 1.85 → **0.18 ms** (2.52 before, in this session) | 6.25 → 2.96 → **3.26 ms** |
| 2.46 MB, two shards | 6.10 → 2.43 → **0.21 ms** (2.77 before, in this session) | 7.60 → 3.64 → **4.17 ms** |
| 16.9 MB, eight shards | 32.01 → 13.14 → **0.53 ms** (14.39 before, in this session) | 40.43 → 15.25 → **16.99 ms** |

The same three corpora through `workspace_phase_report`, which splits the probe from the
answer and reports both: a served query is `0.17 / 0.18 / 0.44 ms`, while resolving the
view still costs `1.9 / 2.4 / 11.9 ms` (`11.3 ms` of the last being `scan_repository`
visiting 1296 files). So the walk is unchanged and still the whole of the probe; what
changed is how often a query pays it. Cold open is within noise of the previous round
(`4.13 → 4.16 ms` on two shards, `15.9 → 17.0 ms` on eight): the first query still walks
the tree and opens the snapshot, and that is the price of the first answer.

The stat contract is the same one a build system or `git status` relies on: content that
changes without moving `size` or `modified_at` is reported as unchanged. Every writer
that goes through the filesystem moves `modified_at`; one that restores it deliberately
can still deceive the diff, and `changed content with an unchanged stat` is what the
note's soundness claims do not cover.

### One schedule for all three entry points

The interval is not a facade-only option. It is the same schedule on every path, and each
path reports the state of the view it answered from rather than leaving the caller to
infer it:

- The library states it as `WorkspaceIndexOptions::probe_interval` and reports
  `WorkspaceViewState::ReadyClean`/`ReadyDirty` plus `WorkspaceViewFreshness`.
- The daemon states it as the maintenance worker's cadence — `300 s` while a filesystem
  watcher is delivering events, `100 ms` poll fallback when it is not — and reports
  `RepoStatus::view`, a `RepoViewAge` carrying the resolved `probe_interval_ms`, the age
  of the published view, and whether a probe is in flight. A view restored from disk has
  no age to report, so `view_age_ms` is absent until the first probe lands.
- The MCP bridge is the daemon path and forwards `response.status` unchanged, so
  `status.view` reaches the tool caller as is.
- `QueryFreshness::Reconciled` is the zero-interval end of the same axis, on every path:
  reconcile before answering.

The daemon already behaved this way — `open_repo_locked` restores the persisted overlay,
marks the probe owed, schedules it, and returns `ReadyDirty`, so the walk is never on the
`open` path. What was missing was the report, and the measurements below are what the
report made visible.

### Warm start: does the walk actually leave the query path?

Killing a daemon and restarting it against an existing index, then answering:

| corpus | restart (`ensure`) | view at restart | first answer | warm p50 (p90) | first answer after the walk | steady query during a walk | walk alone, idle daemon |
| --- | ---: | --- | ---: | ---: | ---: | ---: | ---: |
| 1.85 MB, one shard | 220 ms | `300 s`, age 3 ms, `refreshing` | 3.4 ms | 0.24 (0.29) ms | 0.63 ms | 0.23 (0.28) ms, 20/20 refreshing | 8.3 ms |
| 2.46 MB, two shards | 232 ms | `300 s`, age 3 ms, `refreshing` | 1.4 ms | 0.29 (0.36) ms | 0.74 ms | 0.25 (0.28) ms, 20/20 refreshing | 5.2 ms |
| 16.9 MB, eight shards | 195 ms | `300 s`, age 3 ms, `refreshing` | 1.7 ms | 0.52 (0.63) ms | 1.34 ms | 0.50 (0.56) ms, 20/20 refreshing | 16.4 ms |

The restart returns before the walk: `view_age_ms` is a few milliseconds and `refreshing`
is already true, so the overlay came off disk and the walk is owed, not paid. A query
issued mid-walk on a running daemon costs the quiet p50, and all twenty samples per corpus
report `refreshing`, so they were answered during the walk rather than after it.

The first answer used to cost `38–41 ms` on every corpus, and the note attributed that to
"the one-time warm-up of the restored reader". That attribution was wrong, and splitting
it with `FLASHGREP_PHASE_LOG` is what showed it:

| corpus | first request, daemon side | of which `view_open` | of which `search` | warm request, same daemon |
| --- | ---: | ---: | ---: | ---: |
| 1.85 MB, one shard | 3.07 ms | 2.72 ms | 0.34 ms | 0.13 ms |
| 2.46 MB, two shards | 1.04 ms | 0.23 ms | 0.79 ms | 0.17 ms |
| 16.9 MB, eight shards | 1.41 ms | 0.33 ms | 1.06 ms | 0.46 ms |

- `base_open` is `1–3 µs` on the first request: the base reader is already open, because
  the startup probe opened it. It was never a reader open.
- `overlay_open` is `3 µs`, and nothing here reads pages the previous daemon had not just
  written, so it was never a cold page cache either.
- The daemon's own first request was `1.0–3.1 ms` while the client measured `38–41 ms`.
  The difference was on the connection, not in the index: the accept loop ran the listener
  non-blocking and slept `50 ms` on `WouldBlock`, so a fresh connection waited out the
  remainder of a poll before the daemon noticed it at all. A `ping` on a connection nobody
  had used — a request that touches no repo and no index — cost `25–55 ms`, which is the
  poll, measured directly.

The fix is to block in `accept` and wake the loop with a connection of its own on
shutdown, plus `TCP_NODELAY` on both ends because requests and responses are small and
alternate. A fresh-connection ping is now `0.11–0.29 ms`, and the first answer `1.4–3.4 ms`
against a warm `0.24–0.52 ms`. The walk's own measurement moved with it (`8.3 / 5.2 /
16.4 ms` where the table said `34.4 / 30.8 / 40.5`): the poll was inflating that row too,
because the settle poll was a client request like any other.

What is left of the first answer is `view_open` — `attach_manifest` finding the base
reader's vocabulary not yet resident, `0.23–2.72 ms` on the first request and `0 µs` on
every later one. Prewarming it was tried and does not pay: the startup probe is scheduled
at `0 ms` and does attach the vocabulary, but a query issued right after `ensure` returns
wins that race by a wide margin, and doing the attach inside `ensure` moves those
milliseconds from the first answer to the restart rather than removing them. The honest
statement is the measured one: the first answer after a restart costs one vocabulary
attach more than a warm answer, and no mechanism here avoids paying it once.

Removing the poll also changes the comparison this note drew last round: a daemon warm
start's first answer (`3.4 / 1.4 / 1.7 ms`) is now in the same range as the library's cold
open (`2.3 / 2.9 / 13.9 ms`) instead of ten times it, and still pays one attach the
library's `Duration::ZERO` path does not.

`a_new_connection_is_answered_without_waiting_for_a_poll` pins the accept fix by timing
five fresh-connection pings and asserting the median stays under `20 ms`, which is far
above a blocking accept and far below the `50 ms` poll it replaced.

### Every entry point that opened a connection paid it

The poll was not a daemon-internal detail. Anything that opens a connection per call paid
it per call, and the daemon's entry points differ in exactly how many they open. A/B on one
machine, one corpus state, the old binary against this one, with the daemon's pid checked
either side so no run is measuring a restart:

| path | fresh connections | before | after |
| --- | --- | ---: | ---: |
| `flashgrep daemon status` (one process, one request) | 1 | 53.9 ms | 6.3 ms |
| `flashgrep daemon search` | 1 | 54.4 ms | 6.8 ms |
| `flashgrep build` against a warm daemon (ping + ensure) | 2 | 107 ms | 41 ms |
| MCP `search_code`, first call, 1.85 MB | several, once | 194 ms | 47.7 ms |
| MCP `search_code`, first call, 16.9 MB | several, once | 155.9 ms | 44.7 ms |
| MCP `search_code`, warm calls | none | 12 ms | 12 ms |

The arithmetic is the point: one connection cost `~47 ms`, so one connection per process
made a `6 ms` CLI `6.3 ms`, two made it `107 ms`, and the first MCP call came out at `194
ms`, which is its `45 ms` of work plus several of those connections. Five samples per CLI
row and eight per MCP row, medians; the per-run spread was `42–60 ms` before and
`5.8–7.3 ms` after.

The MCP row needs one correction to what this note implied last round. The bridge does not
open a connection per call: `serve_managed_stdio_bridge` opens one stream and pumps both
directions through it, and the MCP server keeps that bridge for the workspace's lifetime.
Warm calls are `12 ms` in both builds, which is the evidence — a per-call connection would
have carried the `47 ms` with it.

The bridge's own start-up was the remaining suspect, and it used to open three streams: a
ping, an `open_repo`, then the stream it pumps. It now opens one. `connect_stream` returns
the single stream and the bridge sends `open_repo` on it before pumping, waiting for the
response with `await_daemon_response` while forwarding any message that is not its reply.
Starting a bridge is one connect plus the open it has to do anyway.

That change is worth `~0.7 ms`, which is the honest number and not the `45 ms` the shape of
the code suggested:

| corpus | build | MCP first call | warm call |
| --- | --- | ---: | ---: |
| 1.85 MB | two/three streams | 43.9 ms | 10.6 ms |
| 1.85 MB | one stream | 43.2 ms | 10.4 ms |
| 16.9 MB | two/three streams | 44.1 ms | 10.8 ms |
| 16.9 MB | one stream | 43.4 ms | 10.9 ms |

Connections were already free after the poll fix: one connect is `0.11–0.29 ms`, so removing
two of them removes under a millisecond. The change is right — the extra streams were dead
weight — but the `45 ms` is not in transport, and the phase log says where it is. Driving
`flashgrep mcp-bridge` directly, without node, on a warm daemon:

```
op=bridge total_us=28457 handshake_us=54 connect_us=18511 open_us=9862 pump_us=30
```

`connect_us` is `18.5 ms` for a connect that costs `0.2 ms`, because `connect_stream` calls
`normalize_open_params`, which calls `resolve_repo_config`, which spawns `git rev-parse
--show-toplevel` to widen a subdirectory to its worktree root. That spawn is `~10 ms` on
this machine (`git rev-parse` itself is `0.00 s` in `time(1)`, so it is fork/exec plus
dynamic linking, not git's work). The daemon then pays it again: every `open_repo` request
re-resolves the same workspace. A raw request loop over one socket, with a `git` wrapper on
`PATH` that logs each spawn:

| request | wall | `git` spawns |
| --- | ---: | ---: |
| `open_repo` | 19.5–27.8 ms | 1 |
| `open_repo` again | 19.5 ms | 1 |
| `get_repo_status` | 0.1 ms | 0 |

So the first MCP call is `5 ms` of process start plus **three** `git rev-parse` spawns for
the same directory — one in the bridge's state-file lookup, one in the daemon's open for the
bridge, one in the daemon's open for the forwarded client request — and roughly `7 ms` of
node IPC and index work.

### The daemon resolves a workspace once

`RepoManager` now owns a `WorkspaceDiscovery` cache keyed by canonical input path and
`git_mode`, so the daemon spawns Git at most once per directory it is asked about.
`resolve_repo_config` is split around the one step that needs Git:
`normalize_workspace_input` (canonicalize and reject a non-directory, cheap and repeated
every request so a deleted directory still errors) and `resolve_workspace_root` (the spawn,
cached). One-shot clients keep the uncached free function — a CLI process that lives for one
request has nothing to cache.

Repeated `open_repo` on one warm daemon, four requests per sample, three interleaved
samples, with the daemon's pid checked against the binary under test before each sample:

| build | open 1 | open 2 | open 3 | open 4 |
| --- | ---: | ---: | ---: | ---: |
| before | 11.4 ms | 10.5 ms | 10.5 ms | 10.3 ms |
| after | 0.4 ms | 0.2 ms | 0.2 ms | 0.2 ms |

`10.5 ms → 0.25 ms` per open request. Every MCP `search_code` call sends an `open_repo` for
its `repo_path`, so this is not only start-up: warm calls were paying the spawn too.

MCP `search_code` through node, three interleaved samples per row, medians:

| corpus | build | first call after `initialize` | warm call |
| --- | --- | ---: | ---: |
| 1.85 MB | before | 51.4 ms | 12.2 ms |
| 1.85 MB | after | 30.7 ms | 1.3 ms |
| 16.9 MB | before | 52.8 ms | 13.8 ms |
| 16.9 MB | after | 33.8 ms | 3.4 ms |

Daemon restart and then the first MCP call, which pays the daemon's own boot before anything
else, moves by one spawn rather than two because the fresh cache misses once:

| corpus | build | first call after restart | first warm call |
| --- | --- | ---: | ---: |
| 1.85 MB | before | 169.1 ms | 12.1 ms |
| 1.85 MB | after | 156.2 ms | 1.3 ms |
| 16.9 MB | before | 168.6 ms | 14.4 ms |
| 16.9 MB | after | 160.2 ms | 4.7 ms |

The cache is not invalidated, and that is a deliberate bound rather than an oversight: a root
only changes when a worktree appears above a directory that is already open, and expiring
entries would put the spawn back at unpredictable intervals. Two requests for an uncached
path can both discover it; the answer is a pure function of the path, so both store the same
root. Three unit tests pin it — a repeated open discovers once, the key includes the path and
`git_mode`, and the one-shot resolver ignores the cache — and
`a_repeated_open_reuses_the_discovered_root` fails if a future change reintroduces a spawn
per open.

### The walk replaced the cache, and the spawn

The cache above amortized a `fork/exec` that turned out not to be necessary: `git rev-parse
--show-toplevel` answers "the nearest ancestor that holds a `.git`", which is a walk of `stat`
calls, and the client's `located_workspace` had been relying on that equality for its own
state-file lookup all along. `resolve_workspace_root` now walks instead of spawning, so the
cache had nothing left to amortize and was removed with it: `RepoManager` resolves on every
request, the answer is never stale, and the unbounded map and its documented non-invalidation
are gone. The bare-repository rejection is now the shape test only (`HEAD` is a file and
`objects/` is a directory at the input root, which a worktree root never has) rather than a
second spawn to confirm it.

Cold first call through the bridge, `FLASHGREP_PHASE_LOG`, six starts per cell on a machine at
load 4–10, outliers from a rebuild and a load spike dropped:

| corpus | `first_call` before | after | `open_us` before | after |
| --- | --- | --- | --- | --- |
| 1.85 MB / 162 files | `29.2–30.7 ms` | `18.5–20.1 ms` | `13.0–13.5 ms` | `3.0–5.4 ms` |
| 16.9 MB / 1296 files | `30.1–39.0 ms` | `20.9–21.6 ms` | `15.6–23.5 ms` | `5.6–6.1 ms` |

`open_us` is now what the same open costs with `--no-git` (`3.3 ms`), which is the whole claim:
no root resolution on any path spawns Git. Against the start of this exercise - `40.4–44.3 ms`
and `38.4–48.1 ms` for the first call - the cold call is roughly half, and what remains is
process start (`~7 ms` for a `serve` binary that binds and writes its state file), the index
attach inside `open`, and node's own boot, none of which a root walk can touch.

Three unit tests moved with the change: a nested directory resolves to its nearest worktree
root, a directory with no `.git` above it is its own root, and a bare repository is rejected
without spawning anything. The two cache tests and the one-shot-ignores-the-cache test are
gone with the cache.

### Clients find a running daemon without Git too

Caching the daemon's resolution left the client half: `ManagedDaemonClient` resolved the
root before it could know where the state file was, and `daemon_state_file_path_from_open`
normalized the already normalized params again, so starting the bridge cost two spawns
before it sent a single request.

Both are gone. `located_workspace` names the state file with `stat` calls: a daemon writes
it into the storage root of the workspace it serves, that root is the nearest worktree above
the input, and filesystem mode never widens. Two shortcuts fall out — an explicit
`storage_root` names the file outright, and no walk is needed at all. The client then sends
the root it found, so the daemon resolves the request to the same workspace the state file
belongs to.

| step | before | after |
| --- | --- | --- |
| bridge `connect` phase, daemon serving | 18.7–21.1 ms | 0.28–0.30 ms |
| `git` spawns per warm MCP call | 2 | 0 |
| `git` spawns per call that starts the daemon | 3 | 2 |

MCP `search_code` through node, interleaved samples, daemon already serving the workspace:

| corpus | build | first call after `initialize` | warm call |
| --- | --- | ---: | ---: |
| 1.85 MB | before | 24.6–27.0 ms | 1.1–1.5 ms |
| 1.85 MB | after | 7.2–8.5 ms | 1.0–1.3 ms |
| 16.9 MB | before | 28.4–31.2 ms | 3.3–4.4 ms |
| 16.9 MB | after | 9.6–12.5 ms | 3.2–5.9 ms |

And when no daemon is running, the bridge starts one, so the daemon's own boot dominates and
the saving is the spawn the cold path no longer repeats:

| corpus | build | first call after `initialize` | warm call |
| --- | --- | ---: | ---: |
| 1.85 MB | before | 144.9–149.6 ms | 1.1–1.2 ms |
| 1.85 MB | after | 133.8–143.4 ms | 1.1–1.6 ms |
| 16.9 MB | before | 151.7–157.8 ms | 4.1–5.8 ms |
| 16.9 MB | after | 143.9–148.2 ms | 4.4–4.7 ms |

The remaining spawn on a cold path is deliberate: a daemon has to write its state file at the
root that every other client will look for, and only Git names that root. Everything after
the first daemon start is stat calls.

`managed_subdirectory_request_reuses_the_root_daemon` pins the contract that matters: an
ensure from `repo/src` reaches the same daemon and returns the same `repo_id` as an ensure
from `repo`, and leaves no storage root behind in the subdirectory.

### Nothing idles the daemon out; the cold start was a sleep

The guess that the daemon exits when idle does not hold. `serve` returns only when
`running` goes false, and the one place that sets it is the `Shutdown` request handler;
`StateFileGuard::drop` removes the state file only if it still names this pid and address, so
a dying daemon cannot delete its successor's file either. Empirically: leave a daemon alone
with no connections and check back.

| idle time | daemon pid | next bridge `connect` |
| --- | --- | --- |
| 0 s | alive | — |
| 30 s | alive | — |
| 60 s | alive | — |
| 90 s | alive | 0.48 ms |

A daemon therefore serves a workspace until the machine or the user stops it, and the
`130 ms` cold first call is paid once per workspace per boot, not per MCP session. What it
really was: `100 ms` of `ManagedDaemonClient`'s retry interval. After spawning, the client
slept a full interval before re-checking the state file, and the interval was chosen when the
daemon's accept loop still polled at `50 ms`. The accept loop blocks now, so the wait was
sleeping through a daemon that had already bound.

The interval is `2 ms` and the cold start drops with it:

| measurement | before | after |
| --- | ---: | ---: |
| bridge `connect` phase, daemon started by the bridge | 116–122 ms | 15.8–25.5 ms |
| bridge `open` phase on that path | 12.5–19.4 ms | 13.0–17.4 ms |
| `search_code` first call, no daemon running, 1.85 MB | 133.6–144.6 ms | 38.9–47.6 ms |
| `search_code` first call, no daemon running, 16.9 MB | 139.9–140.2 ms | 39.2–45.4 ms |
| `flashgrep build`, no daemon running, 1.85 MB | 152.0–157.9 ms | 35.5–52.4 ms |
| `search_code` warm call, 16.9 MB | 9.3–10.3 ms | 9.3–10.3 ms |
| `flashgrep build` warm, 1.85 MB | 5.8–6.7 ms | 6.2–6.5 ms |

What is left of a cold start is the daemon's own work: binding, resolving the root once, and
opening the base snapshot. The direct bridge split shows it (`connect` `15.8–25.5 ms`,
`open` `13.0–17.4 ms`, ten samples). That work now starts from the server's `main` rather
than from the first tool call, so it runs while the client is still finishing its own startup
and the MCP handshake. `the_default_startup_poll_never_outlives_a_daemon_boot` fails if the
interval climbs back.

### The backend boot hides behind the client's handshake, up to a threshold

`mcp/server.js` calls `prewarmBackend()` from `main`, before the stdin read loop. It is the
same `ensureBackend` path a tool call takes, so a call that arrives while the start is in
flight joins that start instead of racing it, and `close` already waits for a pending start
before shutting the child down. A failed start is dropped: `ensureBackend` clears
`backendStart` in its `finally` block, so the first real tool call retries and reports the
error itself.

Whether this pays depends on how long the client waits between `initialize` and the first
`tools/call`, because the handshake window has to be at least as long as the boot. That is a
question about one machine's scheduler as much as about this code, and a workstation that is
never idle cannot answer it, so the numbers below come from the CI runners:
`scripts/bench-mcp-coldstart.py` (run through the `coldstart_runs` input of `ci.yml`) builds
both servers from the same checkout, generates the corpora deterministically, indexes them
once, and shuts the workspace daemon down before every sample. Each column is the median of
five cold starts per cell (`3` on Windows), and `gap` is the pause between the `initialize`
response and the first `tools/call`.

All three runners, one job, `coldstart_runs=5` (`3` on Windows), both columns measured with
the same binary and interleaved run by run inside every cell, first call in ms:

ubuntu-latest:

| corpus | client gap | spawned on demand | prewarmed | initialize (before / after) | warm (before / after) |
| --- | ---: | ---: | ---: | ---: | ---: |
| 1.85 MB | 0 ms | 20.7 | 20.1 (min 19.8) | 33.4 / 34.1 | 3.8 / 4.0 |
| 1.85 MB | 20 ms | 20.3 | 6.4 (min 6.3) | 33.7 / 33.4 | 3.8 / 3.7 |
| 1.85 MB | 40 ms | 20.5 | 6.7 (min 6.5) | 33.1 / 33.3 | 3.9 / 3.6 |
| 1.85 MB | 80 ms | 21.1 | 7.0 (min 6.6) | 33.0 / 33.7 | 3.9 / 3.6 |
| 1.85 MB | 160 ms | 20.5 | 7.0 (min 6.9) | 33.3 / 33.5 | 3.7 / 3.6 |
| 16.9 MB | 0 ms | 34.1 | 34.1 (min 33.6) | 33.1 / 33.4 | 4.0 / 4.0 |
| 16.9 MB | 20 ms | 34.9 | 15.1 (min 13.9) | 33.4 / 33.5 | 4.0 / 4.0 |
| 16.9 MB | 40 ms | 34.8 | 6.4 (min 6.3) | 33.2 / 33.3 | 4.1 / 3.7 |
| 16.9 MB | 80 ms | 34.5 | 6.8 (min 6.4) | 33.3 / 33.1 | 4.0 / 3.7 |
| 16.9 MB | 160 ms | 34.5 | 6.7 (min 6.7) | 33.1 / 33.1 | 4.0 / 3.7 |

macos-latest, visibly noisier - `initialize` alone ranges over `62.9–90.4 ms` before and
`64.8–103.5 ms` after - so only the direction is usable:

| corpus | client gap | spawned on demand | prewarmed | initialize (before / after) | warm (before / after) |
| --- | ---: | ---: | ---: | ---: | ---: |
| 1.85 MB | 0 ms | 38.2 | 33.3 (min 28.4) | 76.5 / 74.4 | 5.1 / 4.9 |
| 1.85 MB | 20 ms | 39.4 | 9.3 (min 6.2) | 62.9 / 92.4 | 5.6 / 4.9 |
| 1.85 MB | 40 ms | 44.4 | 9.1 (min 6.2) | 66.6 / 75.8 | 5.1 / 4.6 |
| 1.85 MB | 80 ms | 52.3 | 13.2 (min 7.1) | 85.5 / 64.8 | 6.6 / 20.3 |
| 1.85 MB | 160 ms | 52.4 | 11.9 (min 6.4) | 69.5 / 78.7 | 6.2 / 7.6 |
| 16.9 MB | 0 ms | 68.6 | 54.0 (min 41.9) | 90.4 / 70.3 | 7.9 / 4.9 |
| 16.9 MB | 20 ms | 61.2 | 7.6 (min 6.1) | 68.1 / 82.2 | 5.4 / 5.6 |
| 16.9 MB | 40 ms | 51.5 | 9.0 (min 6.1) | 66.2 / 73.2 | 5.9 / 5.6 |
| 16.9 MB | 80 ms | 62.1 | 13.5 (min 7.8) | 73.7 / 103.5 | 7.0 / 6.0 |
| 16.9 MB | 160 ms | 60.6 | 9.6 (min 8.6) | 86.1 / 91.1 | 6.8 / 6.5 |

windows-latest, the column the earlier sweeps could not produce:

| corpus | client gap | spawned on demand | prewarmed | initialize (before / after) | warm (before / after) |
| --- | ---: | ---: | ---: | ---: | ---: |
| 1.85 MB | 0 ms | 65.0 | 62.4 (min 60.3) | 44.4 / 44.4 | 4.5 / 4.2 |
| 1.85 MB | 20 ms | 67.2 | 43.1 (min 40.2) | 45.5 / 42.9 | 4.6 / 4.7 |
| 1.85 MB | 40 ms | 65.1 | 17.6 (min 16.9) | 41.6 / 40.7 | 4.3 / 4.5 |
| 1.85 MB | 80 ms | 60.1 | 10.7 (min 7.9) | 40.7 / 40.1 | 4.0 / 3.1 |
| 1.85 MB | 160 ms | 59.8 | 9.6 (min 9.1) | 42.0 / 41.8 | 3.9 / 3.5 |
| 16.9 MB | 0 ms | 69.6 | 70.2 (min 67.2) | 41.5 / 43.3 | 5.9 / 6.7 |
| 16.9 MB | 20 ms | 68.1 | 47.8 (min 45.7) | 40.9 / 42.3 | 6.2 / 5.5 |
| 16.9 MB | 40 ms | 73.4 | 28.8 (min 25.6) | 43.2 / 42.2 | 6.7 / 6.1 |
| 16.9 MB | 80 ms | 75.9 | 14.1 (min 13.7) | 43.8 / 44.9 | 6.5 / 9.1 |
| 16.9 MB | 160 ms | 70.4 | 14.4 (min 10.2) | 44.6 / 42.1 | 5.7 / 5.1 |

Windows was absent from the first version of this section, and the reason is worth keeping:
that sweep ran the whole before-column and then the whole after-column, and the runner drifted
monotonically over the length of the job, so every row was slower than the one before it
whichever server it measured - `219.9 ms` against `909.1 ms` at gap 0 on the small corpus,
growing to `3.1 s` and `5.1 s` by the end. Alternating the two servers run by run inside each
cell is what made the column usable; the numbers above are the first interleaved sweep.

The runner numbers also moved for a reason unrelated to `server.js`: this sweep ran the two
root-resolution changes described below, which took the cold path from two `git` spawns to
none. The same job on the same image measured `29.6` and `43.0 ms` at gap 0 on demand earlier
today; it now measures `20.7` and `34.1 ms`, a drop of `8.9 ms` on both corpora against the
`~10 ms` the local phase log attributes to those two spawns.

Three more interleaved sweeps of the same inputs - `47848832884`, `47862168211` and
`47962203926`, the last on the commit that added this paragraph - say how much of the level is
the runner. Same rows, same job, same image, medians in ms:

| runner | sweep | spawn on demand, gap 0 (1.85 / 16.9 MB) | prewarmed floor (1.85 / 16.9 MB) | `initialize` |
| --- | --- | ---: | ---: | ---: |
| ubuntu | A | 20.7 / 34.1 | 6.4–7.0 / 6.4–6.8 | 33.0–33.7 |
| ubuntu | B | 15.7 / 27.2 | 3.9–5.1 / 4.9–7.3 | 21.9–22.7 |
| ubuntu | C | 20.9 / 33.8 | 6.1–6.9 / 6.1–6.6 | 32.6–33.4 |
| ubuntu | D | 17.6 / 30.6 | 5.1–5.4 / 5.3–5.5 | 26.4–27.5 |
| macOS | A | 38.2 / 68.6 | 9.1–13.2 / 7.6–9.6 | 62.9–90.4 |
| macOS | C | 46.8 / 63.1 | 6.0–9.2 / 7.0–8.1 | 46.3–97.6 |
| macOS | D | 61.9 / 46.5 | 5.9–9.7 / 7.0–12.7 | 56.8–106.1 |
| Windows | A | 65.0 / 69.6 | 9.6–14.4 / 14.1–28.8 | 40.1–45.5 |
| Windows | B | 71.3 / 83.2 | 10.5–12.3 / 16.6–30.5 | 45.8–49.2 |
| Windows | C | 82.3 / 103.2 | 12.5–16.6 / 18.9–31.1 | 60.5–63.9 |
| Windows | D | 67.3 / 69.6 | 8.6–11.6 / 11.2–13.2 | 37.8–45.6 |

`initialize` moves by a third between ubuntu sweeps B and C - `21.9–22.7 ms` against
`32.6–33.4 ms` - which is the runner's own variance and not the server's, since both sweeps run
the same bytes. What survives every sweep is the shape: the demand column is flat in `gap`, the
prewarmed floor sits at a tenth to a third of the demand cell, and the gap at which the floor is
reached tracks the boot. Windows is the platform where that matters most: its cold call is
`60–103 ms` and its `initialize` `38–64 ms`, so a client has to leave roughly `80 ms` between
the handshake and the first tool call before prewarming pays - the largest gap of the three,
and the one place where a client that calls promptly gains nothing at all. Sweep A suggested
`160 ms` for the large corpus; the three sweeps since read `13.2–18.9 ms` at `80 ms` against
`11.2–31.1 ms` at `160 ms`, so `80 ms` is enough and the extra wait buys nothing.

One sweep did not produce numbers: `47848832884` lost both macOS jobs, which GitHub cancelled
after `15m1s` with no `runner_name` and no steps recorded - macOS runner capacity, the same
constraint its annotation warns about. `47862168211` and `47962203926` both re-ran the whole
matrix and came back green on all six jobs (`rust-checks` 2m38s/2m48s/8m10s and
2m39s/2m47s/7m46s, `mcp-coldstart` 4m1s/4m55s/1h4m19s and 4m7s/5m7s/1h3m42s for
ubuntu/macOS/Windows). The second of those is the stamp for this document's own commit.

Two things the harness had to be taught, both of which were visible only after the fact. The
first is that a shutdown has to be *verified*: a daemon that survives a silent failed shutdown
makes the next sample warm, and the column that exists to pay for the boot stops paying for it.
Every cell now waits for the daemon's state file to disappear and fails the job if it does not.
The second is that the throwaway scripts that preceded the harness leaked daemons on this
workstation -- 365 of them accumulated over a day of sweeps, each holding an open index, before
they were noticed. They were not the harness's fault: `connect_stream` spawned one daemon per
retry pass until the one it was waiting for answered (see "A cold connect starts one daemon,
once"), so every cold start on a busy machine leaked at least one. A sweep's own side effects
can outgrow the thing it measures, and they can also be the first evidence of a bug in it.

Three readings of those tables matter.

The spawn-on-demand column is flat in `gap` on all three runners, because the boot is charged
to the tool call whenever it arrives. The prewarmed column falls to a floor and stays there:
`6.4–7.0 ms` on ubuntu, `9.1–13.5 ms` on macOS, `9.6–14.4 ms` on Windows (small corpus). The
floor is set by whatever the first call still pays once the backend is up - the join, the
workspace open, the query - so it sits a few milliseconds above the warm call rather than on
top of it.

Where the fall happens is the boot's own length, and each runner puts it somewhere else:
ubuntu reaches its floor by `20 ms` of gap on the small corpus and `40 ms` on the large one,
macOS by `20–40 ms` (noisy enough that `9.1` at `40 ms` and `13.2` at `80 ms` are the same
reading), and Windows only by `80 ms` on both. The
child is forked only after the requests already on stdin have been answered, so it starts at
about the moment `initialize` returns, and a client whose gap is shorter than the remaining boot
still waits for the rest: `~21 ms` on ubuntu's small corpus at gap 0, `~62 ms` on Windows'.

A client that calls a tool in the same tick as `initialize` therefore gains nothing, and no
reordering inside the server can change that: what is left has to be shaved off the boot
itself (`connect` plus `open` above), not moved again. The order of magnitude is what a real
client does not pay, because `notifications/initialized`, `tools/list` and a model deciding
what to search all land in the gap column.

The handshake itself is not charged for this. In the interleaved sweep `initialize` answers in
`33.0–33.7 ms` without prewarming and `33.1–34.1 ms` with it on ubuntu, and warm calls are
`3.6–4.1 ms` on both sides. That took one correction, visible in the earlier sequential sweep:
the first version started the child synchronously from `main`, which cost `4.6 ms` on every
`initialize` (`28.0 ms` → `32.2–33.1 ms`, unmoved across all five rows) for a request that had
no use for the child. Deferring the start by one turn of the event loop with `setImmediate`
removed that cost and kept the cold-start numbers, because the child still starts long before
any tool call.

`mcp_initialize_prewarms_the_backend_before_the_first_tool_call` pins the mechanism: it sends
only `initialize`, asserts a managed daemon state file appears with no tool call having been
written, and then asserts a real search still succeeds on that prewarmed backend. Reverting
`prewarmBackend()` fails it with "initialize should start the backend before the first tool
call".

`examples/daemon_search_report` reproduces every column: `restart_ensure_ms` and
`restart_view` for the first, `restart_first_search_ms` and `restart_query_ms` for the
answer, `restart_ping_ms` for fresh connections, `overlap_query_ms` with
`refreshing_samples` for the mid-walk case, `restart_probe_ms` for the walk alone, and
`restart_settled_first_search_ms` for the same first answer after the walk landed.
`FLASHGREP_PHASE_LOG=<path>` writes the per-request split above out of the daemon, whose
stderr is detached when it is spawned; the bridge writes the same format under `op=bridge`,
so a reader can separate process start, connection, open and the pump. `warm_restart_serves_the_restored_view_and_then_settles`
and `a_ready_repo_reports_its_probe_interval_and_a_growing_view_age` pin the protocol half.

## The cold path resolved the same root with Git twice

Starting a daemon took two root resolutions on the client side. `located_workspace` walks the
input's ancestors for `.git` with `stat` calls to find the state file and returns the root it
found, and then `connect_stream` threw that answer away and called `normalize_open_params`,
which asks `git rev-parse --show-toplevel` the same question. The daemon resolves the request
again when it serves the open, so the client's second answer was never the one that mattered:
it cost a fork/exec - `~10 ms` in the comment on `WorkspaceDiscovery` - on the one path where
nothing is warm yet, and the connect fell by exactly that much once it was gone.

The request now names what the walk found: `repo_path` is that root and `storage_root` is the
directory the state file lives under, so the daemon resolves to the same workspace from
parameters instead of from the filesystem. `open_repo`'s fast path sends the same shape, one
request type for one question.

Cold first call, `FLASHGREP_PHASE_LOG` on the bridge, four starts per cell on a machine at
load 4–10, one outlier from a rebuild dropped:

| corpus | `first_call` before | after | `connect_us` before | after |
| --- | --- | --- | --- | --- |
| 1.85 MB / 162 files | `40.4–44.3 ms` | `29.2–30.7 ms` | `17.1–19.4 ms` | `6.9–7.6 ms` |
| 16.9 MB / 1296 files | `38.4–48.1 ms` | `30.1–39.0 ms` | `15.0–18.2 ms` | `5.9–7.2 ms` |

The control is the same corpus searched with `--no-git`, where `resolve_workspace_root` never
runs Git: `connect_us` there is `6.9–7.4 ms`. The connect now matches it, which is the whole
claim - the only Git spawn left on this path was the daemon's own, inside `open_us`
(`13.0–23.5 ms` against `3.3 ms` for the same open with `--no-git`), and the daemon stopped
spawning Git for a root as well; see "The walk replaced the cache, and the spawn" above, where
`open_us` falls to `3.0–6.1 ms` and the cold call to `18.5–21.6 ms`.

Validating the input moved with it. `located_workspace` now canonicalizes through
`normalize_workspace_input`, the function the resolver itself uses, so a `--repo` that names a
file still fails the tool call with `workspace must be a directory: …` and fails it before
anything is spawned; `mcp_invalid_default_repo_only_fails_the_tool_call` pins that message.

## A cold connect starts one daemon, once

`ManagedDaemonClient::connect_stream` is the path the stdio bridge uses: one stream for the
life of the bridge process, no ping and no `open_repo` on connections it would throw away.
It is also the only start path that used to spawn inside the outer wait loop rather than
inside the startup-lock block. The guard was dropped at the end of every pass, so the next
pass - two milliseconds later - took the lock again, re-checked the state file, still found
no daemon (the child it had just started was still resolving and binding), and started a
second one. `ensure_repo` and `open_repo` hold the lock across the wait and therefore spawn
once; this one spawned once per pass that beat the bind.

The cost is not the wall clock. The duplicates run in parallel with the daemon that wins, so
the connect itself did not get slower: `16.9–18.2 ms` before the change and `15.0–17.3 ms`
after it on the 16.9 MB corpus over six cold starts on a machine at load 4–10, which is noise
in both directions. The cost is processes nobody can reach. `spawn_daemon` removes the state
file before starting a child, and the child that binds last overwrites it, so every loser
keeps an index open with no address recorded anywhere: no client can shut it down, and it
lives as long as its machine. That is where the 365 `flashgrep serve` processes that had
collected on the development machine came from - one or more per cold start, over a day of
measurements.

The evidence is a count, in both forms:

- `managed_connect_spawns_one_daemon_for_a_cold_workspace` points the client's daemon program
  at a shell wrapper that appends a line and then `exec`s the real binary, connects to a cold
  temporary workspace, and asserts the log holds exactly one line. Without the fix the same
  test records 355 lines before its connect returns.
- Counting `serve` processes whose `--state-file` names the corpus, one MCP first call against
  the 16.9 MB corpus left 2 daemons before the change and 1 after it, with 0 before the call.

The pin is `#[cfg(unix)]` because its daemon program is a shell script. Windows shares the
code path and is covered by the ordinary managed-daemon and MCP server tests, which assert
that a spawned daemon answers and can be shut down; it has no count of its own.

## What this note does not prove

- No wall-clock bound is claimed or tested, only operation counts and procedures.
- The workspace segment count is bounded by the derived shard count plus the
  overlay's `max_segments`; it is a steady-state bound, and merges run
  asynchronously, so a burst of ingests can exceed it until the merge lands.
- `S` has no lower bound beyond the per-document framing: a compressible corpus
  can make `S` arbitrarily small relative to its byte length.
- A `stat` walk assumes a workspace root is the nearest ancestor with `.git`, which matches
  `git rev-parse --show-toplevel` for ordinary worktrees and submodules but not for a
  `GIT_DIR`/`GIT_WORK_TREE` override. Neither the client nor the daemon spawns Git to find a
  root any more, so such an override is not honoured at all: the walk is the definition, and
  nothing here tests a workspace that depends on one.
- The workspace asymptotics treat the shard cap `16` and the merge policy's
  `max_segments` as constants. Raising either raises the coefficient, not the
  growth class, but it does raise it linearly.
- The predicate that selects intervals is a *correctness* property (locality), not
  a cost property, and is proven by the tokenizer property tests, not here.
- Nothing here bounds `S` from below, so the theorem says nothing about
  compression ratios.
- The worktree diff decides content only for files whose size or modification time
  moved, so content rewritten with both restored is reported as unchanged. The index
  bounds are unaffected; the freshness claim is, and nothing here tests for that case.
- The facade's staleness is bounded by `probe_interval` plus the duration of one walk,
  not by zero: a `ReadyDirty` answer reflects the worktree as of `view_age`, and the
  note does not bound how long a refresh takes, only that a query does not wait for it.
  `Duration::ZERO` is the only setting under which every answer is current.
- The vocabulary bounds *storage*, not the bytes a rebuild writes. Lemma 9's
  `B · (1 − e^{−u/B})` model of touched blocks is derived under a uniform hash and
  checked against three measurements; it is not a bound, and an adversarial key set
  could touch every block.
- A view restored from disk carries no age, so the staleness bound above does not apply
  to it until the first probe lands; `RepoStatus::view` reports `view_age_ms: None` and
  `refreshing: true` for exactly that window, and a client that needs currency has to
  wait for it or ask for `Reconciled`.
- The first answer after a daemon restart still costs one vocabulary attach more than a
  warm answer (`0.23–2.72 ms` on the three corpora). This note measures it and shows that
  prewarming does not remove it, but does not bound how long the attach takes on a larger
  vocabulary than these corpora have.
- Hiding the backend boot behind the handshake is a reordering, not a bound on the cold first
  call. It moves the break-even from "the client's gap is longer than the boot" to "the client
  leaves any gap at all": with a gap of `g` the answer arrives at `B` instead of `g + B`, which
  is why every prewarmed row above is lower than its demand row at every non-zero gap - on
  Windows by `15.7 ms` at a 20 ms gap and `42.0 ms` at 40 ms - and why the floor is only reached
  once the gap covers the remaining boot. A client that calls in the same tick gains nothing
  from the reordering, and one that never calls a tool pays for a daemon it does not query.
- Prewarming starts a managed daemon for the server's default repository as soon as the
  process runs, so a client that only ever calls `tools/list`, or that always passes
  `repo_path`, warms a workspace it may never query. Nothing in the server detects that case,
  and nothing here bounds how much that costs beyond one daemon for one root.
- The cold first call's remaining budget is named, not attacked. On the development machine
  the bridge's phase log puts `connect_us` at `5.9–8.0 ms` (process start, bind, state file) and
  `open_us` at `3.0–6.1 ms` (index attach) now that root resolution spawns nothing; on the
  runners node's own `initialize` is `26.4–33.4 ms` on ubuntu, `46.3–106.1 ms` on macOS and
  `37.8–45.6 ms` on Windows, and a Windows first call of `55.7–103.2 ms` is mostly that plus the
  boot. None of it is being reduced further: the runner moves `initialize` by a third between
  sweeps on identical bytes (`21.9–22.7 ms` against `32.6–33.4 ms` on ubuntu), so the few
  milliseconds of lever left are below the measurement's own variance, and nothing measured
  here shows a user-visible cost that would justify the work. Windows is the one platform whose
  cold call is not millisecond-scale; this note records the shape of that gap - a longer boot
  plus a slower node start - rather than a fix for it.
