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
/// magic 8 + version 4 + key count 4 + shard count 4 + flags 4 + 64 buckets.
const VOCAB_HEADER_LEN: u64 = 24 + 64 * 4;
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
    })
    .expect("open workspace")
}

struct Layout {
    shards: u64,
    global_keys: u64,
    shard_keys: u64,
    vocabulary_bytes: u64,
    marker_bytes: u64,
    postings_bytes: u64,
    docs_bytes: u64,
    other_bytes: u64,
    total_bytes: u64,
}

fn read_layout(root: &Path) -> Layout {
    let vocabularies = directory_files(root)
        .into_iter()
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("vocab-"))
        })
        .collect::<Vec<_>>();
    let vocabulary_bytes = vocabularies
        .iter()
        .map(|path| fs::metadata(path).map(|meta| meta.len()).unwrap_or(0))
        .sum::<u64>();
    let global_keys = vocabularies.first().map_or(0, |path| {
        let header = fs::read(path).expect("vocabulary header");
        u64::from(u32::from_le_bytes(
            header[12..16].try_into().expect("key count"),
        ))
    });

    let mut layout = Layout {
        shards: 0,
        global_keys,
        shard_keys: 0,
        vocabulary_bytes,
        marker_bytes: 0,
        postings_bytes: 0,
        docs_bytes: 0,
        other_bytes: 0,
        total_bytes: 0,
    };
    for directory in segment_directories(root) {
        let bytes = |name: &str| {
            fs::metadata(directory.join(name))
                .map(|meta| meta.len())
                .unwrap_or(0)
        };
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
    let predicated = predict_vocabulary_bytes(layout.shards, layout.global_keys)
        + layout.shards * DICT_HEADER_LEN
        + DICT_EXTERNAL_ENTRY_LEN * layout.shard_keys;

    println!("build_ms={build_ms}");
    println!("shards={}", layout.shards);
    println!("global_keys={}", layout.global_keys);
    println!("shard_own_keys={}", layout.shard_keys);
    println!("vocabulary_bytes={}", layout.vocabulary_bytes);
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
    // probe that is slower than a bisection would show up here.
    let engine = SearchEngine::new(config.clone());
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

/// Lemma 9: the vocabulary holds the keys and the per-shard presence maps, the
/// offset column stays in each shard's dictionary.
fn predict_vocabulary_bytes(shards: u64, global_keys: u64) -> u64 {
    if global_keys == 0 {
        return 0;
    }
    let bitmap = (global_keys + 7) / 8;
    let rank = 4 * global_keys.div_ceil(VOCAB_RANK_BLOCK_BITS);
    VOCAB_HEADER_LEN + 4 * shards + VOCAB_KEY_LEN * global_keys + shards * bitmap + shards * rank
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
    let before = inode_map(root);
    let before_bytes = walk_bytes(root);

    edit();
    let started = Instant::now();
    workspace
        .ensure_base_snapshot()
        .expect("rebuild base snapshot");
    let rebuild_ms = started.elapsed().as_millis();
    let after_vocabulary = vocabulary_name(root);
    let after = inode_map(root);

    let mut rewritten = 0u64;
    let mut by_name: HashMap<String, u64> = HashMap::new();
    let mut rewritten_files = 0u64;
    for (path, (inode, len)) in &after {
        let reused = before
            .get(path)
            .is_some_and(|(previous, _)| previous == inode);
        if reused {
            continue;
        }
        rewritten += len;
        rewritten_files += 1;
        *by_name.entry(file_label(path)).or_default() += len;
    }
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
         rewritten_bytes={rewritten} rewritten_files={rewritten_files} \
         index_bytes_before={before_bytes} index_bytes_after={after_bytes} breakdown={names:?}"
    )
}

fn file_label(path: &Path) -> String {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("unknown");
    if name.starts_with("vocab-") {
        "vocab".to_owned()
    } else {
        name.to_owned()
    }
}

fn vocabulary_name(root: &Path) -> Option<String> {
    directory_files(root)
        .into_iter()
        .filter_map(|path| {
            let name = path.file_name()?.to_str()?.to_owned();
            name.starts_with("vocab-").then_some(name)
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
