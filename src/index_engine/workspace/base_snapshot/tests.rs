#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::Command;

use proptest::prelude::*;
use tempfile::TempDir;

use super::{
    base_snapshot_input_files_from_repository_files, estimated_term_entry_bytes,
    merge_sorted_posting_runs, write_sorted_posting_runs, write_spilled_posting_record,
    BaseSnapshotInputFile, PostingBuckets, PostingBucketsState, PostingRecord,
    WorkspaceBaseSnapshotIndex,
};
use crate::base_snapshot_build::BaseSnapshotBuildOptions;
use crate::config::{BuildConfig, CorpusMode, TokenizerMode};
use crate::files::{scan_paths, ScanOptions};
use crate::index_engine::manifest::{FileManifestStore, ManifestSource, ManifestStore};
use crate::index_engine::segment::{
    read_postings_file, read_term_dict_file, vocabulary_directory_blocks, FileSegmentDocTable,
    PostingsStreamWriter, SegmentDocSourceKind, TermDictStreamWriter,
};
#[cfg(unix)]
use crate::index_engine::segment::{TERM_DICT_HEADER_LEN, TERM_FLAG_EXTERNAL};

/// A dictionary entry is a fixed 8-byte term plus its 4-byte postings offset.
const TERM_DICT_ENTRY_LEN: usize = 12;
use crate::index_engine::workspace::base_snapshot::reuse::reusable_base_snapshot_shards;
use crate::index_engine::RepoId;
use crate::progress::{IndexProgress, IndexProgressPhase};

#[test]
fn posting_buckets_keep_postings_in_memory_below_threshold() {
    let temp = TempDir::new().expect("temp dir");
    let mut buckets = PostingBuckets::with_memory_threshold(
        temp.path(),
        estimated_term_entry_bytes(&0x00636261) + std::mem::size_of::<u32>() + 64,
    );
    let terms = vec![0x00636261];

    buckets.append_terms(0, &terms).expect("append");

    assert!(matches!(buckets.state, PostingBucketsState::InMemory(_)));
}

#[test]
fn posting_buckets_spill_and_finish_preserves_postings() {
    let temp = TempDir::new().expect("temp dir");
    let mut buckets = PostingBuckets::with_memory_threshold(temp.path(), 1);
    let terms_a = vec![0x00636261, 0x00666564];
    let terms_b = vec![0x00636261];

    buckets.append_terms(0, &terms_a).expect("append");
    buckets.append_terms(1, &terms_b).expect("append");
    assert!(matches!(buckets.state, PostingBucketsState::Spilled(_)));

    let term_dict_path = temp.path().join("term_dict.bin");
    let postings_path = temp.path().join("postings.bin");
    buckets
        .finish(&term_dict_path, &postings_path)
        .expect("finish");

    let keys = read_term_dict_file(&term_dict_path).expect("read term dict");
    let postings = read_postings_file(&postings_path, &keys).expect("read postings");
    assert_eq!(keys.len(), 2);
    assert_eq!(
        postings
            .get(&0x00636261)
            .expect("posting lookup")
            .as_deref(),
        Some(&[0, 1][..])
    );
    assert_eq!(
        postings
            .get(&0x00666564)
            .expect("posting lookup")
            .as_deref(),
        Some(&[0][..])
    );
    assert!(!temp.path().join("posting-buckets").exists());
}

#[test]
fn spilled_posting_buckets_flush_bounded_buffers() {
    let temp = TempDir::new().expect("temp dir");
    let mut buckets = PostingBuckets::with_memory_threshold(temp.path(), 1);
    let term = 0x0063_6261;
    let records_to_flush = super::BASE_SNAPSHOT_POSTING_BUCKET_BUFFER_BYTES
        / (std::mem::size_of::<u64>() + std::mem::size_of::<u32>())
        + 1;

    for doc_id in 0..records_to_flush as u32 {
        buckets.append_terms(doc_id, &[term]).expect("append");
    }

    let PostingBucketsState::Spilled(spilled) = &buckets.state else {
        panic!("posting buckets should spill");
    };
    assert!(spilled.max_buffered_bucket_bytes() < super::BASE_SNAPSHOT_POSTING_BUCKET_BUFFER_BYTES);
}

#[test]
fn spilled_posting_runs_merge_preserves_postings_across_multiple_runs() {
    let temp = TempDir::new().expect("temp dir");
    let bucket_path = temp.path().join("bucket-000.bin");
    let mut bucket_writer = std::io::BufWriter::new(
        std::fs::File::create(&bucket_path).expect("bucket create should succeed"),
    );
    for record in [
        PostingRecord {
            term: 0x00666564,
            doc_id: 3,
        },
        PostingRecord {
            term: 0x00636261,
            doc_id: 0,
        },
        PostingRecord {
            term: 0x00666564,
            doc_id: 4,
        },
        PostingRecord {
            term: 0x00636261,
            doc_id: 1,
        },
        PostingRecord {
            term: 0x00636261,
            doc_id: 2,
        },
    ] {
        write_spilled_posting_record(&mut bucket_writer, record)
            .expect("write spilled record should succeed");
    }
    use std::io::Write as _;
    bucket_writer.flush().expect("bucket flush should succeed");

    let run_root = temp.path().join("runs");
    std::fs::create_dir_all(&run_root).expect("run root should succeed");
    let run_paths =
        write_sorted_posting_runs(&bucket_path, &run_root, 0, 2).expect("run split should succeed");
    assert!(run_paths.len() > 1);
    std::fs::remove_file(&bucket_path).expect("bucket remove should succeed");

    let term_dict_path = temp.path().join("term_dict.bin");
    let postings_path = temp.path().join("postings.bin");
    let mut term_dict_writer =
        TermDictStreamWriter::create(&term_dict_path).expect("term dict create should succeed");
    let mut postings_writer =
        PostingsStreamWriter::create(&postings_path).expect("postings create should succeed");
    merge_sorted_posting_runs(&run_paths, &mut term_dict_writer, &mut postings_writer)
        .expect("run merge should succeed");
    term_dict_writer
        .finish()
        .expect("term dict finish should succeed");
    postings_writer
        .finish()
        .expect("postings finish should succeed");

    let keys = read_term_dict_file(&term_dict_path).expect("read term dict");
    let postings = read_postings_file(&postings_path, &keys).expect("read postings");
    assert_eq!(keys.len(), 2);
    assert_eq!(
        postings
            .get(&0x00636261)
            .expect("posting lookup")
            .as_deref(),
        Some(&[0, 1, 2][..])
    );
    assert_eq!(
        postings
            .get(&0x00666564)
            .expect("posting lookup")
            .as_deref(),
        Some(&[3, 4][..])
    );
    assert!(run_paths.iter().all(|path| !path.exists()));
}

fn build_config(repo: &Path, index: &Path) -> BuildConfig {
    BuildConfig {
        git_mode: Default::default(),
        repo_path: repo.to_path_buf(),
        storage_root: index.to_path_buf(),
        tokenizer: TokenizerMode::SparseNgram,
        corpus_mode: CorpusMode::NoIgnore,
        include_hidden: true,
        max_file_size: 1 << 20,
        min_sparse_len: 3,
        max_sparse_len: 8,
    }
}

fn run_git(repo: &Path, args: &[&str]) {
    let status = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .status()
        .expect("git command should launch");
    assert!(
        status.success(),
        "git command failed: git -C {:?} {:?}",
        repo,
        args
    );
}

fn collect_base_input_files(build_config: &BuildConfig) -> Vec<BaseSnapshotInputFile> {
    let files = scan_paths(
        std::slice::from_ref(&build_config.repo_path),
        Some(&build_config.storage_root),
        ScanOptions {
            respect_ignore: false,
            include_hidden: build_config.include_hidden,
            max_file_size: build_config.max_file_size,
            max_depth: None,
            ignore_files: Vec::new(),
        },
        None,
    )
    .expect("scan should succeed");
    base_snapshot_input_files_from_repository_files(&files, &build_config.repo_path)
}

#[test]
fn compatible_legacy_manifest_migrates_source_identity_without_retokenizing() {
    let temp = TempDir::new().expect("temp dir");
    let repo = temp.path().join("repo");
    let storage = temp.path().join("index");
    std::fs::create_dir_all(&repo).expect("repo dir should succeed");
    std::fs::write(
        repo.join("tracked.rs"),
        "const VALUE: &str = \"MIGRATE\";\n",
    )
    .expect("write should succeed");
    run_git(&repo, &["init", "-q"]);
    run_git(
        &repo,
        &["config", "user.email", "flashgrep@example.invalid"],
    );
    run_git(&repo, &["config", "user.name", "Flashgrep Test"]);
    run_git(&repo, &["add", "."]);
    run_git(&repo, &["commit", "-q", "-m", "base"]);
    let build_config = build_config(&repo, &storage);
    WorkspaceBaseSnapshotIndex::build_with_options(
        &build_config,
        &RepoId("repo".into()),
        BaseSnapshotBuildOptions::new().requiring_git_head(),
    )
    .expect("base build should succeed");

    let index_root = WorkspaceBaseSnapshotIndex::index_root(&build_config);
    let store = FileManifestStore::open(&index_root).expect("manifest store should open");
    let mut legacy = store.load_current().expect("current manifest should load");
    let original_segments = legacy.active_segments.clone();
    let original_delete_segments = legacy.active_delete_segments.clone();
    let original_generation = legacy.generation;
    legacy.source = None;
    let current_name = std::fs::read_to_string(index_root.join("CURRENT_MANIFEST"))
        .expect("current pointer should read");
    std::fs::write(
        index_root.join("manifests").join(current_name.trim()),
        serde_json::to_vec_pretty(&legacy).expect("legacy manifest should encode"),
    )
    .expect("legacy manifest should write");

    WorkspaceBaseSnapshotIndex::ensure_manifest_source_identity(&build_config)
        .expect("manifest migration should succeed");
    let migrated = store.load_current().expect("migrated manifest should load");
    assert_eq!(migrated.generation, original_generation + 1);
    assert_eq!(migrated.active_segments, original_segments);
    assert_eq!(migrated.active_delete_segments, original_delete_segments);
    assert!(matches!(
        migrated.source,
        Some(ManifestSource::GitBase {
            document_count: 1,
            delta_depth: 0,
            delta_bytes: 0,
            ..
        })
    ));
    std::fs::write(
        WorkspaceBaseSnapshotIndex::metadata_path(&build_config),
        b"not json",
    )
    .expect("legacy metadata corruption should succeed");
    let metadata = WorkspaceBaseSnapshotIndex::read_snapshot_metadata(&build_config)
        .expect("manifest identity should not depend on legacy metadata")
        .expect("manifest metadata should exist");
    assert_eq!(metadata.doc_count, Some(1));
    assert!(metadata.head_commit.is_some());
    WorkspaceBaseSnapshotIndex::open_read_only(&build_config)
        .expect("base should open without legacy metadata")
        .open_committed()
        .expect("base reader should open without legacy metadata");
}

#[test]
#[cfg(unix)]
fn sharded_base_snapshot_reuses_unchanged_segment_files_via_hard_links() {
    let temp = TempDir::new().expect("temp dir");
    let repo = temp.path().join("repo");
    let storage = temp.path().join("index");
    std::fs::create_dir_all(&repo).expect("repo dir should succeed");

    // Two shards, so that one shard can be changed while the other is reused.
    let shard_count = 2;
    super::set_shard_count_override(shard_count);
    let mut shard_paths = std::collections::HashMap::<u32, std::path::PathBuf>::new();
    for index in 0..256 {
        let path = repo.join(format!("file-{index:03}.txt"));
        std::fs::write(&path, format!("TOKEN_{index:03}\n")).expect("write should succeed");
        let shard_id = super::base_snapshot_shard_id(&format!("file-{index:03}.txt"), shard_count);
        shard_paths.entry(shard_id).or_insert(path);
        if shard_paths.len() >= 2 {
            break;
        }
    }
    assert!(
        shard_paths.len() >= 2,
        "expected at least two non-empty shards"
    );

    let build_config = build_config(&repo, &storage);
    let repo_id = RepoId("repo".into());
    WorkspaceBaseSnapshotIndex::build_with_options(
        &build_config,
        &repo_id,
        BaseSnapshotBuildOptions::default(),
    )
    .expect("initial build should succeed");

    let initial_metadata = WorkspaceBaseSnapshotIndex::read_snapshot_metadata(&build_config)
        .expect("metadata read should succeed")
        .expect("metadata should exist");
    assert!(initial_metadata.shards.len() >= 2);

    let changed_shard_id = *shard_paths.keys().min().expect("shard should exist");
    let unchanged_shard_id = *shard_paths
        .keys()
        .filter(|shard_id| **shard_id != changed_shard_id)
        .min()
        .expect("second shard should exist");
    let changed_path = shard_paths
        .get(&changed_shard_id)
        .expect("changed path should exist");
    std::fs::write(changed_path, "CHANGED_TOKEN\n").expect("rewrite should succeed");

    let previous_snapshot = reusable_base_snapshot_shards(&build_config)
        .expect("reusable shards should load")
        .expect("reusable shards should exist");
    let staging_root = temp.path().join("staging");
    let (doc_count, next_shards) = super::build_sharded_base_snapshot(
        &staging_root,
        &build_config,
        &repo_id,
        &repo,
        collect_base_input_files(&build_config),
        Some(&previous_snapshot),
        None,
        "filesystem-test-staging",
        &mut |_| {},
    )
    .expect("staged build should succeed");
    assert!(doc_count > 0);

    let initial_unchanged = initial_metadata
        .shards
        .iter()
        .find(|shard| shard.shard_id == unchanged_shard_id)
        .expect("initial unchanged shard should exist");
    let next_unchanged = next_shards
        .iter()
        .find(|shard| shard.shard_id == unchanged_shard_id)
        .expect("next unchanged shard should exist");
    assert_eq!(initial_unchanged.segment_id, next_unchanged.segment_id);

    let initial_changed = initial_metadata
        .shards
        .iter()
        .find(|shard| shard.shard_id == changed_shard_id)
        .expect("initial changed shard should exist");
    let next_changed = next_shards
        .iter()
        .find(|shard| shard.shard_id == changed_shard_id)
        .expect("next changed shard should exist");
    assert_ne!(initial_changed.fingerprint, next_changed.fingerprint);
    assert_ne!(initial_changed.segment_id, next_changed.segment_id);

    let source_meta = build_config
        .storage_root
        .join("base-snapshot/segments")
        .join(&initial_unchanged.segment_id)
        .join("SEGMENT_META.json");
    let staged_meta = staging_root
        .join("segments")
        .join(&next_unchanged.segment_id)
        .join("SEGMENT_META.json");
    let source_links = std::fs::metadata(&source_meta)
        .expect("source meta should exist")
        .nlink();
    let staged_links = std::fs::metadata(&staged_meta)
        .expect("staged meta should exist")
        .nlink();
    assert!(
        source_links >= 2,
        "expected hard-linked source segment file"
    );
    assert!(
        staged_links >= 2,
        "expected hard-linked staged segment file"
    );
}

#[test]
fn sharded_base_snapshot_reports_incremental_tokenizing_progress() {
    let temp = TempDir::new().expect("temp dir");
    let repo = temp.path().join("repo");
    let storage = temp.path().join("index");
    std::fs::create_dir_all(&repo).expect("repo dir should succeed");

    let shard_count = 2;
    super::set_shard_count_override(shard_count);
    let target_shard_id = 0;
    let mut file_count = 0usize;
    for index in 0..10_000 {
        let file_name = format!("file-{index:05}.txt");
        if super::base_snapshot_shard_id(&file_name, shard_count) != target_shard_id {
            continue;
        }
        std::fs::write(repo.join(&file_name), format!("TOKEN_{index:05}\n"))
            .expect("write should succeed");
        file_count += 1;
        if file_count >= super::BASE_SNAPSHOT_PROGRESS_REPORT_DOCS + 32 {
            break;
        }
    }
    assert!(
        file_count > super::BASE_SNAPSHOT_PROGRESS_REPORT_DOCS,
        "expected enough files in one shard to trigger incremental progress"
    );

    let build_config = build_config(&repo, &storage);
    let repo_id = RepoId("repo".into());
    let staging_root = temp.path().join("staging");
    let mut events = Vec::<IndexProgress>::new();
    let (_doc_count, shard_metadata) = super::build_sharded_base_snapshot(
        &staging_root,
        &build_config,
        &repo_id,
        &repo,
        collect_base_input_files(&build_config),
        None,
        None,
        "filesystem-test-staging",
        &mut |event| events.push(event),
    )
    .expect("staged build should succeed");

    let tokenizing_events = events
        .iter()
        .filter(|event| event.phase == IndexProgressPhase::Tokenizing)
        .cloned()
        .collect::<Vec<_>>();
    assert!(
        !tokenizing_events.is_empty(),
        "expected tokenizing progress events"
    );
    assert_eq!(shard_metadata.len(), 1);
    assert!(tokenizing_events
        .iter()
        .all(|event| event.total == Some(file_count)));
    assert_eq!(
        tokenizing_events.first().map(|event| event.processed),
        Some(0)
    );
    assert!(tokenizing_events.iter().any(|event| {
        event.processed >= super::BASE_SNAPSHOT_PROGRESS_REPORT_DOCS && event.processed < file_count
    }));
    assert_eq!(
        tokenizing_events.last().map(|event| event.processed),
        Some(file_count)
    );
}

#[test]
fn base_snapshot_shard_build_parallelism_is_bounded() {
    assert_eq!(
        super::build_flow::base_snapshot_shard_build_parallelism_for(0, None, 8),
        0
    );
    assert_eq!(
        super::build_flow::base_snapshot_shard_build_parallelism_for(16, None, 2),
        2
    );
    assert_eq!(
        super::build_flow::base_snapshot_shard_build_parallelism_for(16, Some(4), 2),
        4
    );
    assert_eq!(
        super::build_flow::base_snapshot_shard_build_parallelism_for(3, Some(8), 2),
        3
    );
    assert_eq!(
        super::build_flow::base_snapshot_shard_build_parallelism_for(16, Some(0), 0),
        1
    );
}

#[test]
fn base_snapshot_low_memory_tuning_prefers_io_over_memory() {
    assert_eq!(
        super::base_snapshot_spilled_bucket_sort_max_records_per_run_for(None, false),
        super::BASE_SNAPSHOT_SPILLED_BUCKET_SORT_MAX_RECORDS_PER_RUN
    );
    assert_eq!(
        super::build_flow::base_snapshot_shard_build_parallelism_for_mode(16, None, 8, true),
        1
    );
    assert_eq!(
        super::base_snapshot_prepare_chunk_docs_for(None, true),
        super::BASE_SNAPSHOT_LOW_MEMORY_PREPARE_CHUNK_DOCS
    );
    assert_eq!(
        super::base_snapshot_in_memory_posting_threshold_bytes_for(None, true),
        super::BASE_SNAPSHOT_LOW_MEMORY_IN_MEMORY_POSTING_THRESHOLD_BYTES
    );
    assert_eq!(
        super::base_snapshot_spilled_bucket_sort_max_records_per_run_for(None, true),
        super::BASE_SNAPSHOT_LOW_MEMORY_SPILLED_BUCKET_SORT_MAX_RECORDS_PER_RUN
    );
}

#[test]
fn base_snapshot_explicit_tuning_overrides_low_memory_defaults() {
    assert_eq!(
        super::base_snapshot_prepare_chunk_docs_for(Some(512), true),
        512
    );
    assert_eq!(
        super::base_snapshot_in_memory_posting_threshold_bytes_for(Some(32 * 1024 * 1024), true),
        32 * 1024 * 1024
    );
    assert_eq!(
        super::base_snapshot_spilled_bucket_sort_max_records_per_run_for(Some(128 * 1024), true),
        128 * 1024
    );
}

#[test]
fn git_base_snapshot_embeds_immutable_commit_content() {
    let temp = TempDir::new().expect("temp dir");
    let repo = temp.path().join("repo");
    let storage = temp.path().join("index");
    std::fs::create_dir_all(&repo).expect("repo dir should succeed");

    run_git(&repo, &["init", "-q"]);
    run_git(&repo, &["config", "user.email", "test@example.com"]);
    run_git(&repo, &["config", "user.name", "Test User"]);

    std::fs::write(
        repo.join("clean.rs"),
        "const VALUE: &str = \"CLEAN_BASE\";\n",
    )
    .expect("clean write should succeed");
    std::fs::write(
        repo.join("dirty.rs"),
        "const VALUE: &str = \"DIRTY_BASE\";\n",
    )
    .expect("dirty write should succeed");
    run_git(&repo, &["add", "."]);
    run_git(&repo, &["commit", "-qm", "initial"]);
    run_git(&repo, &["config", "core.autocrlf", "true"]);
    std::fs::write(
        repo.join("clean.rs"),
        concat!(r#"const VALUE: &str = "CLEAN_BASE";"#, "\r\n"),
    )
    .unwrap();
    // A clean checkout can have different bytes from the commit (for example CRLF).
    run_git(&repo, &["diff", "--quiet", "--", "clean.rs"]);

    std::fs::write(
        repo.join("dirty.rs"),
        "const VALUE: &str = \"DIRTY_WORKTREE\";\n",
    )
    .expect("dirty rewrite should succeed");

    let build_config = build_config(&repo, &storage);
    let repo_id = RepoId("repo".into());
    WorkspaceBaseSnapshotIndex::build_with_options(
        &build_config,
        &repo_id,
        BaseSnapshotBuildOptions::default(),
    )
    .expect("base snapshot build should succeed");

    let metadata = WorkspaceBaseSnapshotIndex::read_snapshot_metadata(&build_config)
        .expect("metadata read should succeed")
        .expect("metadata should exist");
    let segments_root = build_config.storage_root.join("base-snapshot/segments");
    let mut source_kinds = std::collections::HashMap::<String, SegmentDocSourceKind>::new();
    for shard in metadata.shards {
        let table = FileSegmentDocTable::open(&segments_root.join(&shard.segment_id))
            .expect("segment table should open");
        for doc_id in 0..table.len() {
            let key = table.doc_key(doc_id).expect("doc key should load");
            if key.logical_path == "clean.rs" || key.logical_path == "dirty.rs" {
                let record = table.record(doc_id).expect("doc record should load");
                let bytes = crate::index_engine::segment::read_encoded_source_bytes_view(
                    table.source_slice(doc_id).unwrap(),
                )
                .unwrap()
                .decode()
                .unwrap();
                let content = std::str::from_utf8(&bytes).unwrap();
                assert!(content.contains(if key.logical_path == "clean.rs" {
                    "CLEAN_BASE"
                } else {
                    "DIRTY_BASE"
                }));
                assert!(!content.contains("DIRTY_WORKTREE"));
                assert!(!content.contains('\r'));
                source_kinds.insert(key.logical_path, record.source_kind);
            }
        }
    }

    assert_eq!(
        source_kinds.get("clean.rs"),
        Some(&SegmentDocSourceKind::Inline)
    );
    assert_eq!(
        source_kinds.get("dirty.rs"),
        Some(&SegmentDocSourceKind::Inline)
    );
}

#[test]
fn base_snapshot_build_lock_serializes_independent_callers() {
    let temp = TempDir::new().expect("temp dir");
    let repo = temp.path().join("repo");
    let storage = temp.path().join("index");
    std::fs::create_dir_all(&repo).expect("repo dir should succeed");
    let config = build_config(&repo, &storage);
    let mut never_cancel = || false;
    let first = super::BaseSnapshotBuildLock::acquire(&config, &mut never_cancel)
        .expect("first build lock should succeed");

    let acquired = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let thread_acquired = std::sync::Arc::clone(&acquired);
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let handle = std::thread::spawn(move || {
        started_tx.send(()).expect("started signal should send");
        let mut never_cancel = || false;
        let _second = super::BaseSnapshotBuildLock::acquire(&config, &mut never_cancel)
            .expect("second build lock should succeed");
        thread_acquired.store(true, std::sync::atomic::Ordering::Release);
    });

    started_rx.recv().expect("started signal should arrive");
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert!(!acquired.load(std::sync::atomic::Ordering::Acquire));
    drop(first);
    handle.join().expect("lock waiter should join");
    assert!(acquired.load(std::sync::atomic::Ordering::Acquire));
}

#[test]
fn filesystem_manifest_restores_identity_without_sidecar_or_git() {
    let temp = TempDir::new().unwrap();
    let repo = temp.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    std::fs::write(repo.join("main.rs"), "FILESYSTEM_IDENTITY_MARKER\n").unwrap();
    let config = build_config(&repo, &temp.path().join("index"));
    WorkspaceBaseSnapshotIndex::build_with_options(
        &config,
        &RepoId("repo".into()),
        BaseSnapshotBuildOptions::new(),
    )
    .unwrap();
    let original = WorkspaceBaseSnapshotIndex::read_snapshot_metadata(&config)
        .unwrap()
        .unwrap();
    assert!(original.head_commit.is_none());
    let root = WorkspaceBaseSnapshotIndex::index_root(&config);
    let store = FileManifestStore::open(&root).unwrap();
    let mut legacy = store.load_current().unwrap();
    let segments = legacy.active_segments.clone();
    legacy.source = None;
    let name = std::fs::read_to_string(root.join("CURRENT_MANIFEST")).unwrap();
    std::fs::write(
        root.join("manifests").join(name.trim()),
        serde_json::to_vec(&legacy).unwrap(),
    )
    .unwrap();
    WorkspaceBaseSnapshotIndex::ensure_manifest_source_identity(&config).unwrap();
    let migrated = store.load_current().unwrap();
    assert_eq!(migrated.active_segments, segments);
    assert!(matches!(
        migrated.source,
        Some(ManifestSource::FilesystemBase { .. })
    ));
    std::fs::write(
        WorkspaceBaseSnapshotIndex::metadata_path(&config),
        b"invalid sidecar",
    )
    .unwrap();
    std::fs::remove_file(WorkspaceBaseSnapshotIndex::marker_path(&config)).unwrap();
    let restored = WorkspaceBaseSnapshotIndex::read_snapshot_metadata(&config)
        .unwrap()
        .unwrap();
    assert_eq!(restored.snapshot_key, original.snapshot_key);
    assert_eq!(restored.doc_count, Some(1));
    assert_eq!(restored.config_fingerprint, original.config_fingerprint);
    assert_eq!(restored.repo_root, original.repo_root);
    assert!(restored.revision.is_none());
    assert!(WorkspaceBaseSnapshotIndex::marker_matches(&config, &original.snapshot_key).unwrap());
    let reader = WorkspaceBaseSnapshotIndex::open_read_only(&config)
        .unwrap()
        .open_committed()
        .unwrap();
    assert_eq!(reader.path_catalog().unwrap().len(), 1);
    assert!(!repo.join(".git").exists());
}

#[test]
fn full_rebuild_has_a_distinct_base_publication_identity() {
    let temp = TempDir::new().unwrap();
    let repo = temp.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    std::fs::write(repo.join("source.rs"), "BASE_IDENTITY_TOKEN\n").unwrap();
    let config = build_config(&repo, &temp.path().join("index"));
    WorkspaceBaseSnapshotIndex::build_with_options(
        &config,
        &RepoId("repo".into()),
        BaseSnapshotBuildOptions::new(),
    )
    .unwrap();
    let root = WorkspaceBaseSnapshotIndex::index_root(&config);
    let first = FileManifestStore::open(&root)
        .unwrap()
        .load_current()
        .unwrap();
    WorkspaceBaseSnapshotIndex::rebuild_with_options(
        &config,
        &RepoId("repo".into()),
        BaseSnapshotBuildOptions::new(),
    )
    .unwrap();
    let second = FileManifestStore::open(&root)
        .unwrap()
        .load_current()
        .unwrap();
    assert_ne!(first.manifest_id, second.manifest_id);
    assert_eq!(
        first.source, second.source,
        "same corpus can have a different publication"
    );
}

#[test]
fn base_snapshot_shard_count_follows_the_corpus() {
    let megabyte = 1024 * 1024;
    for (total_bytes, shard_count) in [
        (0, 1),
        (megabyte, 1),
        (2 * megabyte, 1),
        (2 * megabyte + 1, 2),
        (4 * megabyte, 2),
        (4 * megabyte + 1, 4),
        (16 * megabyte, 8),
        (32 * megabyte, 16),
        (64 * megabyte, 16),
        (u64::MAX, 16),
    ] {
        assert_eq!(
            super::base_snapshot_shard_count(total_bytes),
            shard_count,
            "{total_bytes} bytes should spread over {shard_count} shard(s)"
        );
    }
}

proptest! {
    /// A shard covers one to two megabytes of source, so its slice of the
    /// vocabulary is a fraction of the global one rather than a copy of it, and
    /// the count is a power of two below the cap.
    #[test]
    fn shard_count_keeps_shards_between_one_and_two_megabytes(
        total_bytes in 0u64..=256 * 1024 * 1024
    ) {
        let megabyte = 1024 * 1024;
        let shard_count = super::base_snapshot_shard_count(total_bytes);
        prop_assert!(shard_count.is_power_of_two());
        prop_assert!(shard_count <= super::BASE_SNAPSHOT_MAX_SHARD_COUNT);
        if shard_count < super::BASE_SNAPSHOT_MAX_SHARD_COUNT {
            prop_assert!(
                total_bytes <= u64::from(shard_count) * super::BASE_SNAPSHOT_TARGET_SHARD_BYTES
            );
        }
        if shard_count > 1 {
            prop_assert!(total_bytes > u64::from(shard_count) * megabyte);
        }
    }
}

#[test]
fn base_snapshot_reshards_when_the_shard_count_changes() {
    let temp = TempDir::new().expect("temp dir");
    let repo = temp.path().join("repo");
    let storage = temp.path().join("index");
    std::fs::create_dir_all(&repo).expect("repo dir should succeed");

    // Enough names to fill every shard the test asks for.
    let mut names = [Vec::new(), Vec::new(), Vec::new(), Vec::new()];
    for index in 0..10_000 {
        let name = format!("file-{index:05}.txt");
        let quarter = &mut names[super::base_snapshot_shard_id(&name, 4) as usize];
        if quarter.len() < 8 {
            quarter.push(name);
        }
        if names.iter().all(|quarter| quarter.len() == 8) {
            break;
        }
    }
    let names = names.concat();
    assert_eq!(names.len(), 32);
    for name in &names {
        std::fs::write(repo.join(name), format!("{name}\nTOKEN token\n"))
            .expect("write should succeed");
    }

    let build_config = build_config(&repo, &storage);
    let repo_id = RepoId("repo".into());
    super::set_shard_count_override(2);
    WorkspaceBaseSnapshotIndex::build_with_options(
        &build_config,
        &repo_id,
        BaseSnapshotBuildOptions::default(),
    )
    .expect("build should succeed");
    let spread = WorkspaceBaseSnapshotIndex::read_snapshot_metadata(&build_config)
        .expect("metadata should load")
        .expect("metadata should exist");
    assert_eq!(spread.shards.len(), 2);
    assert_eq!(spread.doc_count, Some(names.len()));

    // Merging both shards into one renumbers every document, so no segment from
    // the two-shard layout may be reused, and the document count stays exact.
    super::set_shard_count_override(1);
    WorkspaceBaseSnapshotIndex::rebuild_with_options(
        &build_config,
        &repo_id,
        BaseSnapshotBuildOptions::default(),
    )
    .expect("rebuild should succeed");
    let merged = WorkspaceBaseSnapshotIndex::read_snapshot_metadata(&build_config)
        .expect("metadata should load")
        .expect("metadata should exist");
    assert_eq!(merged.shards.len(), 1);
    assert_eq!(merged.doc_count, Some(names.len()));
    assert!(
        merged.shards.iter().all(|shard| spread
            .shards
            .iter()
            .all(|previous| previous.segment_id != shard.segment_id)),
        "a renumbered shard must not reuse a segment from the other layout"
    );
}

#[test]
fn an_unchanged_shard_can_move_between_inline_and_shared_dictionaries() {
    let temp = TempDir::new().unwrap();
    let repo = temp.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    let config = build_config(&repo, &temp.path().join("index"));
    super::set_shard_count_override(2);
    let name_in = |shard| {
        (0..100)
            .map(|i| format!("{i}.txt"))
            .find(|name| super::base_snapshot_shard_id(name, 2) == shard)
            .unwrap()
    };
    let left = repo.join(name_in(0));
    let right = repo.join(name_in(1));
    std::fs::write(left, "persistent term").unwrap();
    let build = || {
        let reader =
            WorkspaceBaseSnapshotIndex::build_and_open(&config, &RepoId("repo".into())).unwrap();
        reader.path_catalog().unwrap().len()
    };
    assert_eq!(build(), 1);
    std::fs::write(&right, "other term").unwrap();
    assert_eq!(build(), 2);
    std::fs::remove_file(right).unwrap();
    assert_eq!(build(), 1);
}

#[test]
#[cfg(unix)]
fn sharded_base_snapshot_shares_one_vocabulary_across_its_shards() {
    let temp = TempDir::new().expect("temp dir");
    let repo = temp.path().join("repo");
    let storage = temp.path().join("index");
    std::fs::create_dir_all(&repo).expect("repo dir should succeed");

    let shard_count = 2;
    super::set_shard_count_override(shard_count);
    let mut shard_files = std::collections::BTreeMap::<u32, usize>::new();
    for index in 0..200 {
        let file_name = format!("file-{index:03}.txt");
        let shard_id = super::base_snapshot_shard_id(&file_name, shard_count);
        // Every file carries the same token, so the shards overlap in the key
        // table even though their documents differ.
        std::fs::write(
            repo.join(&file_name),
            format!("SHARED_TOKEN_A unique_{index:03}\n"),
        )
        .expect("write should succeed");
        *shard_files.entry(shard_id).or_default() += 1;
        if shard_files.len() == 2 && shard_files.values().all(|count| *count >= 2) {
            break;
        }
    }
    assert_eq!(
        shard_files.len(),
        2,
        "expected documents on both shards before the index is built"
    );

    let build_config = build_config(&repo, &storage);
    let repo_id = RepoId("repo".into());
    WorkspaceBaseSnapshotIndex::build_with_options(
        &build_config,
        &repo_id,
        BaseSnapshotBuildOptions::default(),
    )
    .expect("build should succeed");

    let index_root = WorkspaceBaseSnapshotIndex::index_root(&build_config);
    let manifest = FileManifestStore::open(&index_root)
        .expect("manifest store")
        .load_current()
        .expect("current manifest");
    let reference = manifest
        .vocabulary
        .clone()
        .expect("a two-shard snapshot names a shared vocabulary");
    assert_eq!(reference.shard_count, shard_count as u64);
    assert!(
        index_root.join(&reference.file).exists(),
        "the manifest has to name a vocabulary that is on disk"
    );

    // One directory per snapshot, and the only block files on disk are the ones it
    // names: the shards share blocks rather than each carrying a key table.
    let (mut blocks, directories) = std::fs::read_dir(&index_root)
        .expect("index root")
        .filter_map(std::result::Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .fold((Vec::new(), 0), |(mut blocks, directories), name| {
            if name.starts_with("vocabdir-") {
                (blocks, directories + 1)
            } else if name.starts_with("vocab-") {
                blocks.push(name);
                (blocks, directories)
            } else {
                (blocks, directories)
            }
        });
    assert_eq!(directories, 1, "one vocabulary directory per snapshot");
    let mut listed = vocabulary_directory_blocks(
        &std::fs::read(index_root.join(&reference.file)).expect("vocabulary directory"),
    )
    .expect("directory blocks");
    blocks.sort_unstable();
    listed.sort_unstable();
    assert_eq!(
        blocks, listed,
        "the directory names every block, and no block belongs to one shard"
    );

    let mut shard_indices = Vec::new();
    for segment in &manifest.active_segments {
        let dictionary = std::fs::read(
            index_root
                .join("segments")
                .join(&segment.id.0)
                .join("term_dict.bin"),
        )
        .expect("shard dictionary");
        let key_count = u32::from_le_bytes(dictionary[16..20].try_into().unwrap()) as usize;
        assert_eq!(
            dictionary.len(),
            TERM_DICT_HEADER_LEN + 4 * key_count,
            "a shared shard stores only its offset column"
        );
        assert_eq!(
            u32::from_le_bytes(dictionary[12..16].try_into().unwrap()),
            TERM_FLAG_EXTERNAL
        );
        shard_indices.push(u32::from_le_bytes(dictionary[20..24].try_into().unwrap()));
    }
    shard_indices.sort_unstable();
    assert_eq!(
        shard_indices,
        vec![0, 1],
        "each shard owns one vocabulary slice"
    );

    // The dictionary the shards now read through has to answer exactly like the
    // per-shard dictionaries it replaced, which is what a search exercises.
    let engine = crate::search_engine::SearchEngine::new(build_config.clone());
    let query = crate::QueryConfig {
        regex_pattern: "SHARED_TOKEN_A".into(),
        patterns: vec!["SHARED_TOKEN_A".into()],
        ..crate::QueryConfig::default()
    };
    let response = engine
        .search(&query, crate::SearchPolicy::IndexOnly)
        .expect("index search should succeed");
    assert!(
        response.results.matched_lines > 0,
        "a token every document carries must survive the shared vocabulary"
    );
}

#[test]
#[cfg(unix)]
fn sharded_base_snapshot_keeps_reused_shards_and_swaps_only_the_vocabulary() {
    let temp = TempDir::new().expect("temp dir");
    let repo = temp.path().join("repo");
    let storage = temp.path().join("index");
    std::fs::create_dir_all(&repo).expect("repo dir should succeed");

    let shard_count = 2;
    super::set_shard_count_override(shard_count);
    let mut by_shard = std::collections::BTreeMap::<u32, Vec<String>>::new();
    for index in 0..200 {
        let file_name = format!("file-{index:03}.txt");
        let shard_id = super::base_snapshot_shard_id(&file_name, shard_count);
        std::fs::write(repo.join(&file_name), format!("TOKEN_{index:03}\n"))
            .expect("write should succeed");
        by_shard.entry(shard_id).or_default().push(file_name);
        if by_shard.len() == 2 && by_shard.values().all(|files| files.len() >= 2) {
            break;
        }
    }
    assert_eq!(by_shard.len(), 2);
    let changed_shard = *by_shard.keys().min().expect("shard");
    let untouched_shard = *by_shard.keys().max().expect("shard");
    let untouched_file = by_shard[&untouched_shard][0].clone();

    let build_config = build_config(&repo, &storage);
    let repo_id = RepoId("repo".into());
    WorkspaceBaseSnapshotIndex::build_with_options(
        &build_config,
        &repo_id,
        BaseSnapshotBuildOptions::default(),
    )
    .expect("initial build should succeed");

    let index_root = WorkspaceBaseSnapshotIndex::index_root(&build_config);
    let first_manifest = FileManifestStore::open(&index_root)
        .expect("manifest store")
        .load_current()
        .expect("manifest");
    let first_vocabulary = first_manifest
        .vocabulary
        .clone()
        .expect("shared vocabulary");
    let untouched_segment = first_manifest
        .active_segments
        .iter()
        .map(|segment| segment.id.0.clone())
        .collect::<Vec<_>>();

    let shard_of_segment = |index_root: &Path, segment_id: &str| -> u32 {
        let dictionary = std::fs::read(
            index_root
                .join("segments")
                .join(segment_id)
                .join("term_dict.bin"),
        )
        .expect("marker");
        u32::from_le_bytes(dictionary[20..24].try_into().unwrap())
    };
    let untouched_segment = untouched_segment
        .into_iter()
        .find(|segment_id| shard_of_segment(&index_root, segment_id) == untouched_shard)
        .expect("the untouched shard has a segment");

    let untouched_dir = index_root.join("segments").join(&untouched_segment);
    let untouched_postings_inode = std::fs::metadata(untouched_dir.join("postings.bin"))
        .expect("postings")
        .ino();
    let untouched_marker_inode = std::fs::metadata(untouched_dir.join("term_dict.bin"))
        .expect("marker")
        .ino();

    // A new document in the other shard adds vocabulary, which forces a new
    // vocabulary file but must not touch the shard that did not change.
    let changed_file = by_shard[&changed_shard][0].clone();
    std::fs::write(
        repo.join(&changed_file),
        "TOKEN_CHANGED_ALPHA TOKEN_CHANGED_BETA\n",
    )
    .expect("rewrite should succeed");

    WorkspaceBaseSnapshotIndex::build_with_options(
        &build_config,
        &repo_id,
        BaseSnapshotBuildOptions::default(),
    )
    .expect("second build should succeed");

    let second_manifest = FileManifestStore::open(&index_root)
        .expect("manifest store")
        .load_current()
        .expect("manifest");
    let second_vocabulary = second_manifest
        .vocabulary
        .clone()
        .expect("shared vocabulary");
    assert_ne!(
        second_vocabulary.file, first_vocabulary.file,
        "a new key must produce a new vocabulary name"
    );
    assert!(
        second_manifest
            .active_segments
            .iter()
            .any(|segment| segment.id.0 == untouched_segment),
        "the unchanged shard keeps its segment"
    );
    assert_eq!(
        std::fs::metadata(untouched_dir.join("postings.bin"))
            .expect("postings")
            .ino(),
        untouched_postings_inode,
        "the unchanged shard's postings are hard-linked, not rewritten"
    );
    assert_eq!(
        std::fs::metadata(untouched_dir.join("term_dict.bin"))
            .expect("marker")
            .ino(),
        untouched_marker_inode,
        "the unchanged shard's dictionary marker is the published file"
    );
    assert!(
        index_root.join(&second_vocabulary.file).exists(),
        "the new vocabulary is on disk"
    );

    // Both the old and the new contents are still findable through the new
    // vocabulary, which is the check that the swap is consistent.
    let engine = crate::search_engine::SearchEngine::new(build_config.clone());
    for pattern in ["TOKEN_CHANGED_ALPHA", "TOKEN_CHANGED_BETA"] {
        let query = crate::QueryConfig {
            regex_pattern: pattern.into(),
            patterns: vec![pattern.into()],
            ..crate::QueryConfig::default()
        };
        let response = engine
            .search(&query, crate::SearchPolicy::IndexOnly)
            .expect("index search should succeed");
        assert!(
            response.results.matched_lines > 0,
            "{pattern} must be findable through the new vocabulary"
        );
    }
    let untouched_pattern = std::fs::read_to_string(repo.join(&untouched_file))
        .expect("read the untouched file")
        .trim()
        .to_string();
    let query = crate::QueryConfig {
        regex_pattern: untouched_pattern.clone(),
        patterns: vec![untouched_pattern.clone()],
        ..crate::QueryConfig::default()
    };
    let response = engine
        .search(&query, crate::SearchPolicy::IndexOnly)
        .expect("index search should succeed");
    assert!(
        response.results.matched_lines > 0,
        "the reused shard still answers through the new vocabulary"
    );
}

#[test]
#[cfg(unix)]
fn a_document_edit_that_keeps_the_key_set_reuses_the_vocabulary() {
    let temp = TempDir::new().expect("temp dir");
    let repo = temp.path().join("repo");
    let storage = temp.path().join("index");
    std::fs::create_dir_all(&repo).expect("repo dir should succeed");

    let shard_count = 2;
    super::set_shard_count_override(shard_count);
    let mut by_shard = std::collections::BTreeMap::<u32, Vec<String>>::new();
    for index in 0..400 {
        let file_name = format!("file-{index:03}.txt");
        let shard_id = super::base_snapshot_shard_id(&file_name, shard_count);
        // Every document carries a marker plus a long uniform run, so its grams
        // are a fixed set that survives stretching the run.
        std::fs::write(
            repo.join(&file_name),
            format!("TOKEN_{index:03} {}\n", "a".repeat(40)),
        )
        .expect("write should succeed");
        by_shard.entry(shard_id).or_default().push(file_name);
        if by_shard.len() == 2 && by_shard.values().all(|files| files.len() >= 2) {
            break;
        }
    }
    assert_eq!(by_shard.len(), 2);
    let edited_shard = *by_shard.keys().min().expect("shard");
    let edited_file = by_shard[&edited_shard][0].clone();
    let untouched_shard = *by_shard.keys().max().expect("shard");

    let build_config = build_config(&repo, &storage);
    let repo_id = RepoId("repo".into());
    WorkspaceBaseSnapshotIndex::build_with_options(
        &build_config,
        &repo_id,
        BaseSnapshotBuildOptions::default(),
    )
    .expect("initial build should succeed");

    let index_root = WorkspaceBaseSnapshotIndex::index_root(&build_config);
    let first_manifest = FileManifestStore::open(&index_root)
        .expect("manifest store")
        .load_current()
        .expect("manifest");
    let first_vocabulary = first_manifest
        .vocabulary
        .clone()
        .expect("shared vocabulary");
    let vocabulary_inode = std::fs::metadata(index_root.join(&first_vocabulary.file))
        .expect("vocabulary")
        .ino();

    let shard_of_segment = |segment_id: &str| -> u32 {
        let dictionary = std::fs::read(
            index_root
                .join("segments")
                .join(segment_id)
                .join("term_dict.bin"),
        )
        .expect("dictionary");
        u32::from_le_bytes(dictionary[20..24].try_into().unwrap())
    };
    let untouched_segment = first_manifest
        .active_segments
        .iter()
        .map(|segment| segment.id.0.clone())
        .find(|segment_id| shard_of_segment(segment_id) == untouched_shard)
        .expect("the untouched shard has a segment");
    let untouched_dir = index_root.join("segments").join(&untouched_segment);
    let untouched_inodes = ["postings.bin", "docs.bin", "term_dict.bin"].map(|name| {
        (
            name,
            std::fs::metadata(untouched_dir.join(name))
                .expect("reused shard file")
                .ino(),
        )
    });

    // Stretching the uniform run adds postings but no gram: the shard's key set
    // does not move, so the level above the shards must not move either.
    let edited_marker = edited_file
        .trim_start_matches("file-")
        .trim_end_matches(".txt")
        .to_string();
    std::fs::write(
        repo.join(&edited_file),
        format!("TOKEN_{edited_marker} {}\n", "a".repeat(120)),
    )
    .expect("rewrite should succeed");

    WorkspaceBaseSnapshotIndex::build_with_options(
        &build_config,
        &repo_id,
        BaseSnapshotBuildOptions::default(),
    )
    .expect("second build should succeed");

    let second_manifest = FileManifestStore::open(&index_root)
        .expect("manifest store")
        .load_current()
        .expect("manifest");
    let second_vocabulary = second_manifest
        .vocabulary
        .clone()
        .expect("shared vocabulary");
    assert_eq!(
        second_vocabulary.file, first_vocabulary.file,
        "the vocabulary is a function of the key sets, which did not change"
    );
    assert_eq!(
        std::fs::metadata(index_root.join(&second_vocabulary.file))
            .expect("vocabulary")
            .ino(),
        vocabulary_inode,
        "an unchanged vocabulary keeps the file a reader may be mapping"
    );
    for (name, inode) in untouched_inodes {
        assert_eq!(
            std::fs::metadata(untouched_dir.join(name))
                .expect("reused shard file")
                .ino(),
            inode,
            "{name} of the untouched shard must stay put"
        );
    }

    let engine = crate::search_engine::SearchEngine::new(build_config.clone());
    let query = crate::QueryConfig {
        regex_pattern: "aaaaaa".into(),
        patterns: vec!["aaaaaa".into()],
        ..crate::QueryConfig::default()
    };
    let response = engine
        .search(&query, crate::SearchPolicy::IndexOnly)
        .expect("index search should succeed");
    assert!(
        response.results.matched_lines >= 2,
        "the edited document is still findable through the reused vocabulary"
    );
}

#[test]
#[cfg(unix)]
fn single_shard_base_snapshot_keeps_its_dictionary_inline() {
    let temp = TempDir::new().expect("temp dir");
    let repo = temp.path().join("repo");
    let storage = temp.path().join("index");
    std::fs::create_dir_all(&repo).expect("repo dir should succeed");
    std::fs::write(repo.join("a.txt"), "TOKEN_ALPHA TOKEN_BETA\n").expect("write");
    super::set_shard_count_override(1);

    let build_config = build_config(&repo, &storage);
    let repo_id = RepoId("repo".into());
    WorkspaceBaseSnapshotIndex::build_with_options(
        &build_config,
        &repo_id,
        BaseSnapshotBuildOptions::default(),
    )
    .expect("build should succeed");

    let index_root = WorkspaceBaseSnapshotIndex::index_root(&build_config);
    let manifest = FileManifestStore::open(&index_root)
        .expect("manifest store")
        .load_current()
        .expect("manifest");
    assert!(
        manifest.vocabulary.is_none(),
        "one shard has nothing to deduplicate, so it names no vocabulary"
    );
    assert_eq!(manifest.active_segments.len(), 1);
    let dictionary = std::fs::read(
        index_root
            .join("segments")
            .join(&manifest.active_segments[0].id.0)
            .join("term_dict.bin"),
    )
    .expect("dictionary");
    assert!(
        dictionary.len() > TERM_DICT_HEADER_LEN,
        "the single shard keeps its keys inline"
    );
    let entries = read_term_dict_file(
        &index_root
            .join("segments")
            .join(&manifest.active_segments[0].id.0)
            .join("term_dict.bin"),
    )
    .expect("entries");
    assert_eq!(
        dictionary.len() as u64,
        TERM_DICT_HEADER_LEN as u64 + TERM_DICT_ENTRY_LEN as u64 * entries.len() as u64
    );
}
