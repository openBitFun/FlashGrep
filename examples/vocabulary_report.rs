//! What the shared vocabulary costs and saves on a real corpus.
//!
//! ```text
//! cargo run --release --example vocabulary_report -- <repo> <storage> [min] [max]
//! ```
//!
//! The report answers two questions the complexity document claims:
//!
//! * how many bytes the shared vocabulary plus the per-shard offset columns take,
//!   against the per-shard inline dictionary the same key sets would need;
//! * what one changed document costs the next build, split into the shard it
//!   touches and the vocabulary a rebuild has to publish — and whether an edit
//!   that adds postings but no gram publishes the vocabulary at all.
//!
//! `min`/`max` default to `3`/`8`, the sparse n-gram settings the earlier
//! measurements used, so the numbers line up with them.
#![allow(deprecated)]
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    time::Instant,
};

use flashgrep::{
    BuildConfig, QueryConfig, SearchEngine, SearchMode, SearchPolicy, TokenizerMode,
    WorkspaceIndex, WorkspaceIndexOptions,
};

/// magic 8 + version 4 + flags 4 + key count 4 + shard index 4 + 64 buckets.
const DICT_HEADER_LEN: u64 = 24 + 64 * 4;
const DICT_ENTRY_LEN: u64 = 8 + 4;
/// A shard of a sharded snapshot stores its own offsets and no keys.
const DICT_EXTERNAL_ENTRY_LEN: u64 = 4;
/// magic 8 + version 4 + sub-blocks 4 + key count 4 + shard count 4 + block count 4.
const VOCAB_DIR_HEADER_LEN: u64 = 28;
/// block slot + key count + digest.
const VOCAB_DIR_ENTRY_LEN: u64 = 20;
/// magic 8 + version 4 + slot 4 + key count 4 + shard count 4.
const VOCAB_BLOCK_HEADER_LEN: u64 = 24;
const VOCAB_FILE_PREFIX: &str = "vocab-";
const VOCAB_DIR_PREFIX: &str = "vocabdir-";
const VOCAB_KEY_LEN: u64 = 8;
/// One absolute rank per 512 bitmap bits.
const VOCAB_RANK_BLOCK_BITS: u64 = 512;

fn main() {
    let args = std::env::args().collect::<Vec<_>>();
    let repo = PathBuf::from(&args[1]);
    let storage = PathBuf::from(&args[2]);
    let min = args.get(3).map_or(3, |value| value.parse().expect("min"));
    let max = args.get(4).map_or(8, |value| value.parse().expect("max"));

    let config = BuildConfig {
        repo_path: repo.clone(),
        storage_root: storage.clone(),
        tokenizer: TokenizerMode::SparseNgram,
        min_sparse_len: min,
        max_sparse_len: max,
        ..BuildConfig::default()
    };
    let root = storage.join("base-snapshot");

    println!("repo={} min={min} max={max}", repo.display());
    report_layout(&config, &root);

    // A document full of tokens no shard has seen: the vocabulary has to grow,
    // so this is the case where the shared file is republished.
    let planted = repo.join("zz_vocabulary_report_fresh_keys.rs");
    let fresh = "pub fn vocabulary_report_fresh_keys() -> [&'static str; 4] {
    [\"zzvfreshalpha\", \"zzvfreshbeta\", \"zzvfreshgamma\", \"zzvfreshdelta\"]\n}\n";
    let fresh_report = measure_document_change("fresh-keys", &config, &root, &planted, fresh);
    let _ = fs::remove_file(&planted);
    println!("{fresh_report}");

    // An edit that adds postings but no gram: the same document with a longer run
    // of one character. This is the case the offset column exists for.
    let doc = existing_document(&repo);
    println!("{}", measure_stretched_run(&config, &root, &doc));

    // A document whose tokens the shard already holds: the key set does not
    // move, so the vocabulary must be reused instead of republished.
    let storage_b = storage.with_file_name(format!(
        "{}-same-keys",
        storage
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("storage")
    ));
    let _ = fs::remove_dir_all(&storage_b);
    let same_keys_config = BuildConfig {
        storage_root: storage_b.clone(),
        ..config.clone()
    };
    let same_keys_root = storage_b.join("base-snapshot");
    open_workspace(&same_keys_config)
        .ensure_base_snapshot()
        .expect("build");
    let edited = existing_document(&repo);
    let original = fs::read_to_string(&edited).expect("read the edited file");
    let doubled = format!("{original}\n{original}");
    let repeated_report =
        measure_after_edit("repeated-text", &same_keys_config, &same_keys_root, || {
            fs::write(&edited, &doubled).expect("write the changed document");
        });
    fs::write(&edited, &original).expect("restore the edited file");
    let _ = fs::remove_dir_all(&storage_b);
    println!("{repeated_report}");
}

/// The probe line a stretched-run edit grows: a fixed prefix followed by a run of
/// one character. Stretching the run adds postings without adding a gram, because
/// every gram of a uniform run is already present in the shorter one.
const STRETCHED_RUN_PREFIX: &str = "\n// flashgrep vocabulary probe\nconst PROBE: &str = \"";

fn stretched_document(original: &str, run: usize) -> String {
    format!("{original}{STRETCHED_RUN_PREFIX}{}\";\n", "a".repeat(run))
}

fn measure_stretched_run(config: &BuildConfig, root: &Path, doc: &Path) -> String {
    let original = fs::read_to_string(doc).expect("read the edited file");
    let workspace = open_workspace(config);
    // The first build has to see the probe line, so growing the run later only
    // moves postings.
    fs::write(doc, stretched_document(&original, 40)).expect("plant the probe");
    workspace
        .ensure_base_snapshot()
        .expect("build base snapshot");
    let report = measure_after_edit("no-new-gram", config, root, || {
        fs::write(doc, stretched_document(&original, 120)).expect("stretch the run");
    });
    fs::write(doc, &original).expect("restore the edited file");
    report
}

/// Any document the index already holds, so an edit cannot invent a key.
fn existing_document(repo: &Path) -> PathBuf {
    let mut pending = vec![repo.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let Ok(entries) = fs::read_dir(&directory) else {
            continue;
        };
        let mut paths = entries
            .flatten()
            .map(|entry| entry.path())
            .collect::<Vec<_>>();
        paths.sort();
        for path in paths {
            if path.is_dir() {
                pending.push(path);
                continue;
            }
            if path.extension().and_then(|value| value.to_str()) == Some("rs") {
                return path;
            }
        }
    }
    panic!("the corpus holds no Rust document to edit");
}

fn open_workspace(config: &BuildConfig) -> WorkspaceIndex {
    WorkspaceIndex::open(WorkspaceIndexOptions {
        build_config: config.clone(),
        ..Default::default()
    })
    .expect("open workspace")
}

struct Layout {
    shards: u64,
    global_keys: u64,
    shard_keys: u64,
    vocabulary_bytes: u64,
    directory_bytes: u64,
    block_bytes: u64,
    blocks: u64,
    sub_blocks: u64,
    /// Per block, the key count the directory lists.
    block_key_counts: Vec<u64>,
    marker_bytes: u64,
    postings_bytes: u64,
    docs_bytes: u64,
    other_bytes: u64,
    total_bytes: u64,
}

fn read_layout(root: &Path) -> Layout {
    let files = directory_files(root);
    let vocabulary_bytes = files
        .iter()
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    name.starts_with(VOCAB_FILE_PREFIX) || name.starts_with(VOCAB_DIR_PREFIX)
                })
        })
        .map(|path| fs::metadata(path).map_or(0, |meta| meta.len()))
        .sum::<u64>();
    let directory = files
        .iter()
        .find(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(VOCAB_DIR_PREFIX))
        })
        .map(|path| fs::read(path).expect("vocabulary directory"));

    let (global_keys, sub_blocks, blocks, block_key_counts, directory_bytes) = match &directory {
        None => (0, 0, 0, Vec::new(), 0),
        Some(bytes) => {
            let u32_at = |offset: usize| {
                u64::from(u32::from_le_bytes(
                    bytes[offset..offset + 4].try_into().expect("field"),
                ))
            };
            let sub_blocks = u32_at(12);
            let global_keys = u32_at(16);
            let shards = u32_at(20);
            let blocks = u32_at(24);
            let entries = VOCAB_DIR_HEADER_LEN + 4 * shards;
            let stride = VOCAB_DIR_ENTRY_LEN + 4 * shards;
            let block_key_counts = (0..blocks)
                .map(|block| u32_at((entries + stride * block + 4) as usize))
                .collect::<Vec<_>>();
            let expected = entries + stride * blocks;
            assert_eq!(
                bytes.len() as u64,
                expected,
                "the vocabulary directory has an unexpected size"
            );
            (
                global_keys,
                sub_blocks,
                blocks,
                block_key_counts,
                bytes.len() as u64,
            )
        }
    };

    let mut layout = Layout {
        shards: 0,
        global_keys,
        shard_keys: 0,
        vocabulary_bytes,
        directory_bytes,
        block_bytes: vocabulary_bytes.saturating_sub(directory_bytes),
        blocks,
        sub_blocks,
        block_key_counts,
        marker_bytes: 0,
        postings_bytes: 0,
        docs_bytes: 0,
        other_bytes: 0,
        total_bytes: 0,
    };
    for directory in segment_directories(root) {
        let bytes = |name: &str| fs::metadata(directory.join(name)).map_or(0, |meta| meta.len());
        let dictionary = bytes("term_dict.bin");
        if dictionary == 0 {
            continue;
        }
        layout.shards += 1;
        layout.marker_bytes += dictionary;
        layout.postings_bytes += bytes("postings.bin");
        layout.docs_bytes += bytes("docs.bin");
        let header = fs::read(directory.join("term_dict.bin")).expect("dictionary header");
        let key_count = u64::from(u32::from_le_bytes(
            header[16..20].try_into().expect("key count"),
        ));
        assert_eq!(
            dictionary,
            if u32::from_le_bytes(header[12..16].try_into().expect("flags")) == 1 {
                // A shared shard stores only its offset column.
                DICT_HEADER_LEN + DICT_EXTERNAL_ENTRY_LEN * key_count
            } else {
                DICT_HEADER_LEN + DICT_ENTRY_LEN * key_count
            },
            "dictionary of {} has an unexpected size",
            directory.display()
        );
        layout.shard_keys += key_count;
    }
    walk(root, &mut layout.total_bytes);
    layout.other_bytes = layout
        .total_bytes
        .saturating_sub(layout.vocabulary_bytes)
        .saturating_sub(layout.marker_bytes)
        .saturating_sub(layout.postings_bytes)
        .saturating_sub(layout.docs_bytes);
    layout
}

fn report_layout(config: &BuildConfig, root: &Path) {
    let workspace = open_workspace(config);
    let started = Instant::now();
    workspace
        .ensure_base_snapshot()
        .expect("build base snapshot");
    let build_ms = started.elapsed().as_millis();

    let layout = read_layout(root);
    let inline_bytes = if layout.global_keys == 0 {
        layout.marker_bytes
    } else {
        layout.shards * DICT_HEADER_LEN + layout.shard_keys * DICT_ENTRY_LEN
    };
    let stored_dictionary = layout.vocabulary_bytes + layout.marker_bytes;
    let predicated = predict_vocabulary_bytes(&layout)
        + layout.shards * DICT_HEADER_LEN
        + DICT_EXTERNAL_ENTRY_LEN * layout.shard_keys;

    println!("build_ms={build_ms}");
    println!("shards={}", layout.shards);
    println!("global_keys={}", layout.global_keys);
    println!("shard_own_keys={}", layout.shard_keys);
    println!("vocabulary_bytes={}", layout.vocabulary_bytes);
    println!("vocabulary_directory_bytes={}", layout.directory_bytes);
    println!("vocabulary_block_bytes={}", layout.block_bytes);
    println!("vocabulary_blocks={}", layout.blocks);
    println!("vocabulary_sub_blocks={}", layout.sub_blocks);
    println!("marker_bytes={}", layout.marker_bytes);
    println!("stored_dictionary_bytes={stored_dictionary}");
    println!("inline_dictionary_bytes={inline_bytes}");
    println!("predicted_dictionary_bytes={predicated}");
    println!(
        "dictionary_saving_percent={:.2}",
        if inline_bytes == 0 {
            0.0
        } else {
            100.0 * (1.0 - stored_dictionary as f64 / inline_bytes as f64)
        }
    );
    println!("postings_bytes={}", layout.postings_bytes);
    println!("docs_bytes={}", layout.docs_bytes);
    println!("other_bytes={}", layout.other_bytes);
    println!("total_bytes={}", layout.total_bytes);

    // Index-only queries: planning probes the term dictionary, so a vocabulary
    // probe that is slower than a bisection would show up here. The first search
    // also pays for opening the reader, which maps one file per block.
    let engine = SearchEngine::new(config.clone());
    let cold = QueryConfig {
        regex_pattern: "postings_offset".to_owned(),
        patterns: vec!["postings_offset".to_owned()],
        search_mode: SearchMode::CountOnly,
        ..QueryConfig::default()
    };
    let started = Instant::now();
    engine
        .search(&cold, SearchPolicy::IndexOnly)
        .expect("cold search");
    println!(
        "cold_open_search_ms={:.3}",
        started.elapsed().as_secs_f64() * 1e3
    );
    let patterns = [
        "ensure_base_snapshot",
        "segment_publish_fingerprint",
        "postings_offset",
        "fn main",
        "unlikely_symbol_zzz",
    ];
    let mut all = Vec::new();
    for pattern in patterns {
        let query = QueryConfig {
            regex_pattern: pattern.to_owned(),
            patterns: vec![pattern.to_owned()],
            search_mode: SearchMode::CountOnly,
            ..QueryConfig::default()
        };
        for _ in 0..3 {
            engine
                .search(&query, SearchPolicy::IndexOnly)
                .expect("warm search");
        }
        let mut samples = Vec::new();
        for _ in 0..40 {
            let started = Instant::now();
            let results = engine
                .search(&query, SearchPolicy::IndexOnly)
                .expect("search");
            samples.push(started.elapsed().as_secs_f64() * 1e6);
            std::hint::black_box(results);
        }
        samples.sort_by(|left, right| left.partial_cmp(right).expect("finite"));
        println!(
            "query_ms pattern={pattern} p50={:.3} p90={:.3}",
            samples[samples.len() / 2] / 1e3,
            samples[samples.len() * 9 / 10] / 1e3
        );
        all.extend(samples);
    }
    all.sort_by(|left, right| left.partial_cmp(right).expect("finite"));
    println!(
        "query_all_us p50={:.1} p90={:.1}",
        all[all.len() / 2],
        all[all.len() * 9 / 10]
    );
}

/// Lemma 9: the directory, plus one block per key sub-range. A block holds only
/// its own keys, so the identity is exact once the directory says how many keys
/// each block holds.
fn predict_vocabulary_bytes(layout: &Layout) -> u64 {
    if layout.global_keys == 0 {
        return 0;
    }
    let directory = VOCAB_DIR_HEADER_LEN
        + 4 * layout.shards
        + layout.blocks * (VOCAB_DIR_ENTRY_LEN + 4 * layout.shards);
    let blocks = layout
        .block_key_counts
        .iter()
        .map(|key_count| {
            let key_count = *key_count;
            VOCAB_BLOCK_HEADER_LEN
                + VOCAB_KEY_LEN * key_count
                + layout.shards
                    * (key_count.div_ceil(8) + 4 * key_count.div_ceil(VOCAB_RANK_BLOCK_BITS))
        })
        .sum::<u64>();
    directory + blocks
}

fn measure_document_change(
    scenario: &str,
    config: &BuildConfig,
    root: &Path,
    path: &Path,
    contents: &str,
) -> String {
    open_workspace(config)
        .ensure_base_snapshot()
        .expect("build base snapshot");
    measure_after_edit(scenario, config, root, || {
        fs::write(path, contents).expect("write the changed document");
    })
}

/// Measures one rebuild: the index has to be current, `edit` changes the corpus,
/// and the rebuild is timed and counted by inode change.
fn measure_after_edit(
    scenario: &str,
    config: &BuildConfig,
    root: &Path,
    edit: impl FnOnce(),
) -> String {
    let workspace = open_workspace(config);
    let before_vocabulary = vocabulary_name(root);
    let before_keys = before_vocabulary
        .as_ref()
        .and_then(|name| vocabulary_key_count(&root.join(name)));
    let before = inode_map(root);
    let before_bytes = walk_bytes(root);

    edit();
    let started = Instant::now();
    workspace
        .ensure_base_snapshot()
        .expect("rebuild base snapshot");
    let rebuild_ms = started.elapsed().as_millis();
    let after_vocabulary = vocabulary_name(root);
    let after_keys = after_vocabulary
        .as_ref()
        .and_then(|name| vocabulary_key_count(&root.join(name)));
    let after = inode_map(root);

    let mut rewritten = 0u64;
    let mut by_name: HashMap<String, u64> = HashMap::new();
    let mut rewritten_files = 0u64;
    let mut blocks_rewritten = 0u64;
    for (path, (inode, len)) in &after {
        let reused = before
            .get(path)
            .is_some_and(|(previous, _)| previous == inode);
        if reused {
            continue;
        }
        rewritten += len;
        rewritten_files += 1;
        let label = file_label(path);
        if label == VOCAB_FILE_PREFIX {
            blocks_rewritten += 1;
        }
        *by_name.entry(label).or_default() += len;
    }
    let blocks_total = after
        .keys()
        .filter(|path| file_label(path) == VOCAB_FILE_PREFIX)
        .count() as u64;
    let after_bytes = walk_bytes(root);
    let mut names = by_name.into_iter().collect::<Vec<_>>();
    names.sort();
    let vocabulary_state = match (&before_vocabulary, &after_vocabulary) {
        (None, None) => "absent",
        (Some(before), Some(after)) if before == after => "reused",
        _ => "republished",
    };
    format!(
        "rebuild scenario={scenario} rebuild_ms={rebuild_ms} vocabulary={vocabulary_state} \
         vocabulary_keys_before={} vocabulary_keys_after={} \
         blocks_rewritten={blocks_rewritten} blocks_total={blocks_total} \
         rewritten_bytes={rewritten} rewritten_files={rewritten_files} \
         index_bytes_before={before_bytes} index_bytes_after={after_bytes} breakdown={names:?}",
        before_keys.unwrap_or(0),
        after_keys.unwrap_or(0)
    )
}

fn file_label(path: &Path) -> String {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("unknown");
    if name.starts_with(VOCAB_DIR_PREFIX) {
        "vocab-directory".to_owned()
    } else if name.starts_with(VOCAB_FILE_PREFIX) {
        VOCAB_FILE_PREFIX.to_owned()
    } else {
        name.to_owned()
    }
}

/// The key count a vocabulary directory declares for itself.
fn vocabulary_key_count(path: &Path) -> Option<u64> {
    let bytes = fs::read(path).ok()?;
    let declared = u32::from_le_bytes(bytes.get(16..20)?.try_into().ok()?);
    Some(u64::from(declared))
}

fn vocabulary_name(root: &Path) -> Option<String> {
    directory_files(root)
        .into_iter()
        .filter_map(|path| {
            let name = path.file_name()?.to_str()?.to_owned();
            name.starts_with(VOCAB_DIR_PREFIX).then_some(name)
        })
        .next()
}

fn segment_directories(root: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(root.join("segments")) else {
        return Vec::new();
    };
    let mut directories = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect::<Vec<_>>();
    directories.sort();
    directories
}

fn directory_files(root: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    entries.flatten().map(|entry| entry.path()).collect()
}

fn walk_bytes(dir: &Path) -> u64 {
    let mut total = 0;
    walk(dir, &mut total);
    total
}

fn walk(dir: &Path, total: &mut u64) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = entry.metadata() else { continue };
        if meta.is_dir() {
            walk(&path, total);
        } else {
            *total += meta.len();
        }
    }
}

#[cfg(unix)]
fn inode_map(root: &Path) -> HashMap<PathBuf, (u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let mut map = HashMap::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = entry.metadata() else { continue };
            if meta.is_dir() {
                pending.push(path);
            } else {
                map.insert(path, (meta.ino(), meta.len()));
            }
        }
    }
    map
}

#[cfg(not(unix))]
fn inode_map(_root: &Path) -> HashMap<PathBuf, (u64, u64)> {
    HashMap::new()
}
