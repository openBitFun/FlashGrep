//! What the fixed 16-shard base snapshot costs in term dictionary duplication,
//! and what a shard count chosen from corpus size would cost instead.
//!
//! Builds a base snapshot for `$1` into `$2`, then reports the measured
//! vocabulary duplication and, side by side, the duplication the real shard
//! policy (`crc32(logical_path) % S`) would produce for other shard counts. The
//! model check line is the guard: it has to match `measured:` before the table
//! means anything.
//!
//! ```text
//! cargo run --release --example shard_cost_model -- <repo> <storage> 3 8
//! ```
#![allow(deprecated)]
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::{collections::HashSet, fs, path::PathBuf};

use flashgrep::{
    advanced::scan_repository,
    experimental::{create, TokenizerOptions},
    BuildConfig, TokenizerMode, WorkspaceIndex, WorkspaceIndexOptions,
};

const TERM_DICT_HEADER: u64 = 16 + 64 * 4;
const TERM_DICT_ENTRY: u64 = 12;

fn main() {
    let args = std::env::args().collect::<Vec<_>>();
    let repo = PathBuf::from(&args[1]);
    let storage = PathBuf::from(&args[2]);
    let min_sparse_len = args[3].parse::<usize>().expect("min");
    let max_sparse_len = args[4].parse::<usize>().expect("max");

    let config = BuildConfig {
        repo_path: repo.clone(),
        storage_root: storage.clone(),
        tokenizer: TokenizerMode::SparseNgram,
        min_sparse_len,
        max_sparse_len,
        ..BuildConfig::default()
    };

    let workspace = WorkspaceIndex::open(WorkspaceIndexOptions {
        build_config: config.clone(),
        ..Default::default()
    })
    .expect("open workspace");
    let started = std::time::Instant::now();
    workspace.ensure_base_snapshot().expect("build snapshot");
    let build_ms = started.elapsed().as_millis();

    let mut shard_keys = 0u64;
    let mut shard_term_dict_bytes = 0u64;
    let mut shards = 0u64;
    let mut other_bytes = 0u64;
    let mut entries = fs::read_dir(storage.join("base-snapshot").join("segments"))
        .expect("segments dir")
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect::<Vec<_>>();
    entries.sort();
    for dir in &entries {
        let term_dict = fs::read(dir.join("term_dict.bin")).expect("term dict");
        shard_keys += (term_dict.len() as u64 - TERM_DICT_HEADER) / TERM_DICT_ENTRY;
        shard_term_dict_bytes += term_dict.len() as u64;
        other_bytes += fs::metadata(dir.join("postings.bin"))
            .expect("postings")
            .len();
        other_bytes += fs::metadata(dir.join("docs.bin")).expect("docs").len();
        shards += 1;
    }

    // Per-document key sets, so subset vocabularies can be computed directly.
    let files = scan_repository(&config).expect("scan repository");
    let tokenizer = create(
        TokenizerMode::SparseNgram,
        TokenizerOptions {
            min_sparse_len,
            max_sparse_len,
        },
    );
    let mut per_document = Vec::<(Vec<u64>,)>::new();
    let mut source_bytes = 0u64;
    for file in &files {
        let Ok(bytes) = fs::read(&file.path) else {
            continue;
        };
        source_bytes += bytes.len() as u64;
        let text = fold(&String::from_utf8_lossy(&bytes));
        let mut terms = Vec::new();
        tokenizer.collect_document_token_hashes(&text, &mut terms);
        terms.sort_unstable();
        terms.dedup();
        per_document.push((terms,));
    }

    let documents = per_document.len() as u64;
    let mut global = HashSet::new();
    let mut global_entries = 0u64;
    for (terms,) in &per_document {
        global_entries += terms.len() as u64;
        global.extend(terms.iter().copied());
    }
    let global_keys = global.len() as u64;
    drop(global);

    println!(
        "docs={documents} shards={shards} build_ms={build_ms} source_mb={:.2} global_keys={global_keys} entries={global_entries}",
        source_bytes as f64 / (1024.0 * 1024.0)
    );
    println!(
        "measured: sharded_keys={shard_keys} inflation={:.2}x term_dict={shard_term_dict_bytes} other={other_bytes}",
        shard_keys as f64 / global_keys as f64
    );

    // Exact per-shard key counts for any shard count, using the same policy the
    // builder uses: crc32(logical_path) % shard_count.
    let keyed_documents = files
        .iter()
        .zip(per_document.iter())
        .map(|(file, (terms,))| {
            let logical_path = file.path.strip_prefix(&repo).unwrap_or(&file.path);
            let hash = crc32fast::hash(logical_path.to_string_lossy().as_bytes());
            (hash, terms)
        })
        .collect::<Vec<_>>();
    let sum_keys_for = |shard_count: u32| -> u64 {
        let mut groups = std::collections::HashMap::<u32, HashSet<u64>>::new();
        for (hash, terms) in &keyed_documents {
            groups
                .entry(hash % shard_count)
                .or_default()
                .extend(terms.iter().copied());
        }
        groups.values().map(|keys| keys.len() as u64).sum()
    };
    println!(
        "model check: crc32%{shards} predicts {} keys against {shard_keys} measured",
        sum_keys_for(shards as u32)
    );

    let postings_and_docs = other_bytes;
    let measured_total = shard_term_dict_bytes + postings_and_docs;
    println!();
    println!("S  sum_keys  inflation  term_dict_MB  index_MB*  vs_measured  rebuild_share");
    let mut best = (f64::MAX, 0u32);
    for shard_count in [1u32, 2, 3, 4, 6, 8, 12, 16, 24, 32] {
        let sum_keys = sum_keys_for(shard_count);
        let term_dict = TERM_DICT_HEADER * shard_count as u64 + TERM_DICT_ENTRY * sum_keys;
        let total = term_dict + postings_and_docs;
        if (total as f64) < best.0 {
            best = (total as f64, shard_count);
        }
        println!(
            "{shard_count:<3} {sum_keys:<9} {:<10.2} {:<13.2} {:<9.2} {:.2}x   {:.1}%",
            sum_keys as f64 / global_keys as f64,
            term_dict as f64 / (1024.0 * 1024.0),
            total as f64 / (1024.0 * 1024.0),
            total as f64 / measured_total as f64,
            100.0 / shard_count as f64,
        );
    }
    println!();
    println!("* postings and document tables are held at their measured size, so the");
    println!("  index column prices the term dictionary only; a real build also pays per");
    println!("  (term, shard) list framing, which grows with the shard count.");
    println!(
        "cheapest_s={} index_MB={:.2} (measured {:.2} MB at {shards} shard(s), {:.2}x more)",
        best.1,
        best.0 / (1024.0 * 1024.0),
        measured_total as f64 / (1024.0 * 1024.0),
        measured_total as f64 / best.0,
    );
}

/// Mirrors `tokenizer::fold`, which is crate-private: indexing folds a document
/// one character at a time, so replaying the tokenizer here has to fold the same
/// way for non-ASCII corpora to agree with the index.
fn fold(text: &str) -> String {
    text.chars().flat_map(char::to_lowercase).collect()
}
