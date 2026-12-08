use super::*;

#[allow(clippy::too_many_arguments)]
pub(super) fn build_sharded_base_snapshot(
    index_root: &Path,
    build_config: &BuildConfig,
    repo_id: &RepoId,
    repo_root: &Path,
    files: Vec<BaseSnapshotInputFile>,
    previous_snapshot: Option<&ReusableBaseSnapshotShards>,
    head_commit: Option<&str>,
    snapshot_key: &str,
    on_progress: &mut impl FnMut(IndexProgress),
) -> Result<(usize, Vec<WorkspaceBaseSnapshotShardMetadata>)> {
    fs::create_dir_all(index_root)?;
    let _ = FileDeleteStore::open(index_root)?;
    let shard_count = base_snapshot_shard_count(files.iter().map(|file| file.size).sum());
    let shard_builds = partition_base_snapshot_shards(files, shard_count);
    let shard_total = shard_builds.len();
    let total_files = shard_builds
        .iter()
        .map(|shard| shard.files.len())
        .sum::<usize>();
    let tokenizing_progress_total = total_files.max(1);
    let shard_parallelism = base_snapshot_shard_build_parallelism(shard_total);
    report_progress(
        on_progress,
        IndexProgressPhase::Tokenizing,
        if total_files == 0 {
            "No base snapshot shards to build".into()
        } else {
            format!(
                "Tokenizing {total_files} base snapshot file(s) across {shard_total} shard(s) with {shard_parallelism} worker(s)"
            )
        },
        usize::from(total_files == 0),
        Some(tokenizing_progress_total),
    );
    let mut outcomes = Vec::with_capacity(shard_total);
    if shard_total > 0 {
        let (tx, rx) = mpsc::channel();
        let pending_shards = std::sync::Mutex::new(std::collections::VecDeque::from(shard_builds));
        let mut shard_processed = HashMap::<u32, usize>::new();
        let mut completed_shards = 0usize;
        std::thread::scope(|scope| -> Result<()> {
            for _ in 0..shard_parallelism {
                let tx = tx.clone();
                let pending_shards = &pending_shards;
                scope.spawn(move || loop {
                    let Some(shard) = pending_shards
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .pop_front()
                    else {
                        break;
                    };
                    let shard_id = shard.shard_id;
                    let total_files = shard.files.len();
                    let progress_tx = tx.clone();
                    let report_shard_progress = move |processed_files| {
                        let _ = progress_tx.send(ShardBuildMessage::Progress {
                            shard_id,
                            processed_files,
                        });
                    };
                    let outcome = build_or_reuse_base_snapshot_shard(
                        index_root,
                        build_config,
                        repo_id,
                        repo_root,
                        shard,
                        previous_snapshot,
                        &report_shard_progress,
                    );
                    let _ = tx.send(ShardBuildMessage::Finished {
                        shard_id,
                        total_files,
                        outcome,
                    });
                });
            }
            drop(tx);

            while completed_shards < shard_total {
                match rx.recv().map_err(|_| {
                    AppError::Protocol(
                        "base snapshot shard worker exited before sending outcome".into(),
                    )
                })? {
                    ShardBuildMessage::Progress {
                        shard_id,
                        processed_files,
                    } => {
                        let current = shard_processed.entry(shard_id).or_default();
                        if processed_files <= *current {
                            continue;
                        }
                        *current = processed_files;
                        let global_processed = shard_processed.values().sum::<usize>();
                        report_progress(
                            on_progress,
                            IndexProgressPhase::Tokenizing,
                            format!(
                                "Tokenized {global_processed} of {total_files} base snapshot file(s) ({completed_shards} of {shard_total} shards complete)"
                            ),
                            global_processed,
                            Some(tokenizing_progress_total),
                        );
                    }
                    ShardBuildMessage::Finished {
                        shard_id,
                        total_files: shard_total_files,
                        outcome,
                    } => {
                        completed_shards += 1;
                        let current = shard_processed.entry(shard_id).or_default();
                        *current = (*current).max(shard_total_files);
                        let global_processed = shard_processed.values().sum::<usize>();
                        outcomes.push(outcome);
                        report_progress(
                            on_progress,
                            IndexProgressPhase::Tokenizing,
                            format!(
                                "Tokenized {global_processed} of {total_files} base snapshot file(s) ({completed_shards} of {shard_total} shards complete)"
                            ),
                            global_processed,
                            Some(tokenizing_progress_total),
                        );
                    }
                }
            }
            Ok(())
        })?;
    }

    let mut active_segments = Vec::new();
    let mut shard_metadata = Vec::new();
    let mut doc_count = 0usize;
    for outcome in outcomes {
        let outcome = outcome?;
        doc_count = doc_count.saturating_add(outcome.doc_count);
        if let Some(segment_ref) = outcome.segment_ref {
            active_segments.push(segment_ref);
        }
        if let Some(metadata) = outcome.shard_metadata {
            shard_metadata.push(metadata);
        }
    }

    active_segments.sort_unstable_by(|left, right| left.id.0.cmp(&right.id.0));
    let vocabulary = install_base_snapshot_vocabulary(
        index_root,
        &mut active_segments,
        &mut shard_metadata,
        previous_snapshot.and_then(|snapshot| snapshot.vocabulary.as_ref()),
    )?;
    // The same documents can acquire a different offset column when the global
    // vocabulary splits a block or a shard moves between inline and shared form.
    let config_fingerprint = base_snapshot_config_fingerprint(build_config);
    for (slice, shard) in shard_metadata.iter_mut().enumerate() {
        let base_id =
            base_snapshot_segment_id(shard.shard_id, &shard.fingerprint, &config_fingerprint);
        let dir = index_root.join("segments").join(&shard.segment_id);
        let id = match &vocabulary {
            Some(reference) => {
                let subdivisions =
                    crate::index_engine::segment::sub_block_count(reference.key_count as usize);
                SegmentId(format!("{}-v{subdivisions}-{slice}", base_id.0))
            }
            None => base_id,
        };
        if id.0 != shard.segment_id {
            let segment = active_segments
                .iter_mut()
                .find(|s| s.id.0 == shard.segment_id)
                .ok_or_else(|| {
                    AppError::InvalidIndex(format!("missing segment {}", shard.segment_id))
                })?;
            let meta_path = dir.join(SEGMENT_META_FILE);
            let mut meta = crate::index_engine::segment::read_segment_meta(&meta_path)?;
            meta.segment_id = id.clone();
            fs::remove_file(&meta_path)?; // A reused segment may be hard-linked to a live snapshot.
            write_segment_meta(&meta_path, &meta)?;
            fs::rename(&dir, index_root.join("segments").join(&id.0))?;
            shard.segment_id = id.0.clone();
            segment.id = id;
        }
    }
    report_progress(
        on_progress,
        IndexProgressPhase::Writing,
        format!(
            "Writing base snapshot shard manifest for {} segment(s)",
            active_segments.len()
        ),
        0,
        Some(3),
    );
    let committed_seq_no = u64::from(!active_segments.is_empty());
    let source = head_commit
        .map(|head_commit| ManifestSource::GitBase {
            head_commit: head_commit.to_string(),
            config_fingerprint: base_snapshot_config_fingerprint(build_config),
            repo_root: canonical_repo_root(&build_config.repo_path),
            document_count: doc_count,
            parent_manifest_id: None,
            foundation_segment_ids: active_segments
                .iter()
                .map(|segment| segment.id.clone())
                .collect(),
            delta_depth: 0,
            delta_bytes: 0,
        })
        .or_else(|| {
            Some(ManifestSource::FilesystemBase {
                snapshot_key: snapshot_key.to_string(),
                config_fingerprint: base_snapshot_config_fingerprint(build_config),
                repo_root: canonical_repo_root(&build_config.repo_path),
                document_count: doc_count,
            })
        });
    let manifest_store = FileManifestStore::open(index_root)?;
    manifest_store.publish(&Manifest {
        manifest_id: ManifestId(format!(
            "manifest-base-{}-{}",
            snapshot_key,
            delta::next_candidate_nonce()
        )),
        generation: 1,
        created_at_unix_ms: now_unix_ms(),
        committed_seq_no,
        refreshed_seq_no: committed_seq_no,
        writer_epoch: 0,
        schema_fingerprint: SEGMENT_SCHEMA_FINGERPRINT.into(),
        active_segments,
        active_delete_segments: Vec::new(),
        source,
        vocabulary,
    })?;
    report_progress(
        on_progress,
        IndexProgressPhase::Writing,
        "Writing base snapshot metadata",
        1,
        Some(3),
    );

    shard_metadata.sort_unstable_by_key(|shard| shard.shard_id);
    Ok((doc_count, shard_metadata))
}

fn base_snapshot_shard_build_parallelism(shard_total: usize) -> usize {
    let configured = std::env::var("FLASHGREP_BASE_SNAPSHOT_SHARD_WORKERS")
        .ok()
        .and_then(|value| value.parse::<usize>().ok());
    let available = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
    base_snapshot_shard_build_parallelism_for_mode(
        shard_total,
        configured,
        available,
        base_snapshot_low_memory_mode(),
    )
}

pub(super) fn base_snapshot_shard_build_parallelism_for(
    shard_total: usize,
    configured: Option<usize>,
    available_parallelism: usize,
) -> usize {
    base_snapshot_shard_build_parallelism_for_mode(
        shard_total,
        configured,
        available_parallelism,
        false,
    )
}

pub(super) fn base_snapshot_shard_build_parallelism_for_mode(
    shard_total: usize,
    configured: Option<usize>,
    available_parallelism: usize,
    low_memory: bool,
) -> usize {
    if shard_total == 0 {
        return 0;
    }
    configured
        .filter(|workers| *workers > 0)
        .unwrap_or_else(|| {
            if low_memory {
                1
            } else {
                available_parallelism.max(1)
            }
        })
        .clamp(1, shard_total)
}

fn build_or_reuse_base_snapshot_shard(
    index_root: &Path,
    build_config: &BuildConfig,
    repo_id: &RepoId,
    repo_root: &Path,
    shard: BaseSnapshotShardBuild,
    previous_snapshot: Option<&ReusableBaseSnapshotShards>,
    on_progress: &(impl Fn(usize) + Sync),
) -> Result<ShardBuildOutcome> {
    if let Some(reused) = maybe_link_reusable_base_snapshot_shard(
        index_root,
        shard.shard_id,
        &shard.fingerprint,
        previous_snapshot,
    )? {
        on_progress(shard.files.len());
        return Ok(ShardBuildOutcome {
            segment_ref: Some(reused.segment_ref.clone()),
            shard_metadata: Some(WorkspaceBaseSnapshotShardMetadata {
                shard_id: shard.shard_id,
                fingerprint: shard.fingerprint,
                segment_id: reused.segment_ref.id.0,
                doc_count: reused.doc_count,
                size_bytes: reused.segment_ref.size_bytes,
            }),
            doc_count: reused.doc_count,
        });
    }

    let segment_id = base_snapshot_segment_id(
        shard.shard_id,
        &shard.fingerprint,
        &base_snapshot_config_fingerprint(build_config),
    );
    let Some(segment_ref) = build_base_snapshot_segment(
        index_root,
        build_config,
        repo_id,
        repo_root,
        &shard.files,
        segment_id,
        on_progress,
    )?
    else {
        return Ok(ShardBuildOutcome {
            segment_ref: None,
            shard_metadata: None,
            doc_count: 0,
        });
    };

    Ok(ShardBuildOutcome {
        doc_count: segment_ref.doc_count as usize,
        shard_metadata: Some(WorkspaceBaseSnapshotShardMetadata {
            shard_id: shard.shard_id,
            fingerprint: shard.fingerprint,
            segment_id: segment_ref.id.0.clone(),
            doc_count: segment_ref.doc_count as usize,
            size_bytes: segment_ref.size_bytes,
        }),
        segment_ref: Some(segment_ref),
    })
}

fn build_base_snapshot_segment(
    index_root: &Path,
    build_config: &BuildConfig,
    repo_id: &RepoId,
    repo_root: &Path,
    files: &[BaseSnapshotInputFile],
    segment_id: SegmentId,
    on_progress: &(impl Fn(usize) + Sync),
) -> Result<Option<SegmentRef>> {
    let started = std::time::Instant::now();
    let mut builder = BulkBaseSegmentWriter::new(
        index_root,
        segment_id,
        PostingTokenizerConfig::from(build_config),
    )?;
    let processed_files = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut prepare_ms = 0u128;
    let mut append_ms = 0u128;
    let mut prepared_documents = 0usize;
    let mut posting_terms = 0usize;
    let mut source_bytes = 0u64;
    let git_blob_reader = files
        .iter()
        .any(|file| matches!(file.source, BaseSnapshotFileSource::GitObject { .. }))
        .then(|| GitBlobReader::new(repo_root))
        .transpose()?;

    let prepare_chunk_docs = base_snapshot_prepare_chunk_docs();
    for chunk in files.chunks(prepare_chunk_docs) {
        let prepare_started = std::time::Instant::now();
        let prepared = if base_snapshot_prepare_parallel_enabled()
            && should_parallel_prepare_base_documents(chunk)
        {
            let processed_files = Arc::clone(&processed_files);
            chunk
                .par_iter()
                .map(|file| {
                    let prepared = prepare_base_document(
                        repo_id,
                        repo_root,
                        file,
                        &builder.tokenizer,
                        git_blob_reader.as_ref(),
                    );
                    let processed = processed_files
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                        .saturating_add(1);
                    if processed.is_multiple_of(BASE_SNAPSHOT_PROGRESS_REPORT_DOCS)
                        || processed == files.len()
                    {
                        on_progress(processed);
                    }
                    prepared
                })
                .collect::<Vec<_>>()
        } else {
            let processed_files = Arc::clone(&processed_files);
            chunk
                .iter()
                .map(|file| {
                    let prepared = prepare_base_document(
                        repo_id,
                        repo_root,
                        file,
                        &builder.tokenizer,
                        git_blob_reader.as_ref(),
                    );
                    let processed = processed_files
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                        .saturating_add(1);
                    if processed.is_multiple_of(BASE_SNAPSHOT_PROGRESS_REPORT_DOCS)
                        || processed == files.len()
                    {
                        on_progress(processed);
                    }
                    prepared
                })
                .collect::<Vec<_>>()
        };
        prepare_ms = prepare_ms.saturating_add(prepare_started.elapsed().as_millis());

        let append_started = std::time::Instant::now();
        for prepared_document in prepared {
            let Some(prepared_document) = prepared_document? else {
                continue;
            };
            prepared_documents = prepared_documents.saturating_add(1);
            posting_terms = posting_terms.saturating_add(prepared_document.posting_terms.len());
            source_bytes =
                source_bytes.saturating_add(prepared_document.document.source_bytes.len() as u64);
            builder.add_document(prepared_document)?;
        }
        append_ms = append_ms.saturating_add(append_started.elapsed().as_millis());
    }

    let finish_started = std::time::Instant::now();
    let result = builder.finish();
    let finish_ms = finish_started.elapsed().as_millis();
    eprintln!(
        "[flashgrep][base-metrics] stage=build_segment elapsed_ms={} prepare_ms={} append_ms={} finish_ms={} input_files={} documents={} source_bytes={} posting_terms={}",
        started.elapsed().as_millis(),
        prepare_ms,
        append_ms,
        finish_ms,
        files.len(),
        prepared_documents,
        source_bytes,
        posting_terms,
    );
    result
}

pub(super) fn cleanup_unpublished_base_snapshot_builds(build_config: &BuildConfig) -> Result<()> {
    match fs::read_dir(WorkspaceBaseSnapshotIndex::storage_root(build_config)) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry?;
                let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                    continue;
                };
                if name.starts_with(BASE_SNAPSHOT_BUILD_STAGING_PREFIX)
                    || name.starts_with(BASE_SNAPSHOT_BUILD_STALE_PREFIX)
                {
                    let path = entry.path();
                    if path.is_dir() {
                        let _ = fs::remove_dir_all(path);
                    } else {
                        let _ = fs::remove_file(path);
                    }
                }
            }
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

pub(super) fn next_staging_root(build_config: &BuildConfig) -> PathBuf {
    WorkspaceBaseSnapshotIndex::storage_root(build_config).join(format!(
        "{BASE_SNAPSHOT_BUILD_STAGING_PREFIX}{}-{}",
        std::process::id(),
        now_unix_nanos()
    ))
}

pub(super) fn publish_staged_base_snapshot(
    build_config: &BuildConfig,
    staged_root: &Path,
) -> Result<()> {
    let final_root = WorkspaceBaseSnapshotIndex::index_root(build_config);
    if !final_root.exists() {
        fs::rename(staged_root, &final_root)?;
        return Ok(());
    }

    merge_directory_contents(staged_root, &final_root)?;
    fs::remove_dir_all(staged_root)?;
    Ok(())
}

pub(super) fn report_progress(
    on_progress: &mut impl FnMut(IndexProgress),
    phase: IndexProgressPhase,
    message: impl Into<String>,
    processed: usize,
    total: Option<usize>,
) {
    on_progress(IndexProgress {
        phase,
        message: message.into(),
        processed,
        total,
    });
}

pub(super) fn check_cancel(should_cancel: &mut impl FnMut() -> bool) -> Result<()> {
    if should_cancel() {
        return Err(AppError::Cancelled);
    }
    Ok(())
}

fn merge_directory_contents(source: &Path, destination: &Path) -> Result<()> {
    fs::create_dir_all(destination)?;
    let mut entries = fs::read_dir(source)?.collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(std::fs::DirEntry::file_name);
    let mut current_manifest = None;
    for entry in entries {
        if entry.file_name() == "CURRENT_MANIFEST" {
            current_manifest = Some(entry.path());
            continue;
        }
        let source_path = entry.path();
        let destination_path = destination.join(entry.file_name());
        if source_path.is_dir() {
            if destination_path.exists() {
                merge_directory_contents(&source_path, &destination_path)?;
                fs::remove_dir_all(&source_path)?;
            } else {
                fs::rename(&source_path, &destination_path)?;
            }
            continue;
        }
        let replace = matches!(
            entry.file_name().to_str(),
            Some("BASE_SNAPSHOT_KEY" | "BASE_SNAPSHOT_META.json")
        );
        merge_file(&source_path, &destination_path, replace)?;
    }
    if let Some(source_path) = current_manifest {
        merge_file(&source_path, &destination.join("CURRENT_MANIFEST"), true)?;
    }
    Ok(())
}

fn merge_file(source: &Path, destination: &Path, replace: bool) -> Result<()> {
    if destination.exists() && !replace {
        if fs::read(source)? != fs::read(destination)? {
            return Err(AppError::InvalidIndex(format!(
                "immutable base snapshot artifact collision at {}",
                destination.display()
            )));
        }
        fs::remove_file(source)?;
        return Ok(());
    }

    let parent = destination.parent().ok_or_else(|| {
        AppError::InvalidIndex(format!(
            "base snapshot artifact has no parent: {}",
            destination.display()
        ))
    })?;
    fs::create_dir_all(parent)?;
    let temporary = parent.join(format!(
        ".{}.{}.{}.tmp",
        destination
            .file_name()
            .unwrap_or_default()
            .to_string_lossy(),
        std::process::id(),
        now_unix_nanos()
    ));
    fs::copy(source, &temporary)?;
    crate::fs_atomic::replace_file(&temporary, destination)?;
    fs::remove_file(source)?;
    Ok(())
}

#[cfg(test)]
mod publish_tests {
    use super::publish_staged_base_snapshot;
    use crate::config::BuildConfig;
    use std::fs;

    #[test]
    fn failed_merge_keeps_the_previous_manifest_active() {
        let temp = tempfile::tempdir().expect("temporary directory should be created");
        let config = BuildConfig {
            storage_root: temp.path().join("index"),
            ..BuildConfig::default()
        };
        let final_root = config.storage_root.join("base-snapshot");
        let staged_root = config.storage_root.join("base-snapshot.build-test");
        fs::create_dir_all(final_root.join("segments/segment-a"))
            .expect("old segment directory should be created");
        fs::create_dir_all(staged_root.join("segments/segment-a"))
            .expect("staged segment directory should be created");
        fs::create_dir_all(staged_root.join("manifests"))
            .expect("staged manifests directory should be created");
        fs::write(final_root.join("CURRENT_MANIFEST"), "old.json\n")
            .expect("old manifest pointer should be written");
        fs::write(final_root.join("segments/segment-a/data"), "old segment")
            .expect("old segment should be written");
        fs::write(staged_root.join("CURRENT_MANIFEST"), "new.json\n")
            .expect("staged manifest pointer should be written");
        fs::write(staged_root.join("manifests/new.json"), "new manifest")
            .expect("staged manifest should be written");
        fs::write(
            staged_root.join("segments/segment-a/data"),
            "different segment",
        )
        .expect("conflicting segment should be written");

        assert!(publish_staged_base_snapshot(&config, &staged_root).is_err());
        assert_eq!(
            fs::read_to_string(final_root.join("CURRENT_MANIFEST"))
                .expect("previous manifest pointer should remain readable"),
            "old.json\n"
        );
        assert_eq!(
            fs::read_to_string(final_root.join("segments/segment-a/data"))
                .expect("previous segment should remain readable"),
            "old segment"
        );
    }

    #[test]
    fn merge_activates_manifest_after_installing_its_dependencies() {
        let temp = tempfile::tempdir().expect("temporary directory should be created");
        let config = BuildConfig {
            storage_root: temp.path().join("index"),
            ..BuildConfig::default()
        };
        let final_root = config.storage_root.join("base-snapshot");
        let staged_root = config.storage_root.join("base-snapshot.build-test");
        fs::create_dir_all(&final_root)
            .expect("existing base snapshot directory should be created");
        fs::create_dir_all(staged_root.join("manifests"))
            .expect("staged manifests directory should be created");
        fs::create_dir_all(staged_root.join("segments/segment-a"))
            .expect("staged segment directory should be created");
        fs::write(staged_root.join("CURRENT_MANIFEST"), "new.json\n")
            .expect("staged manifest pointer should be written");
        fs::write(staged_root.join("manifests/new.json"), "new manifest")
            .expect("staged manifest should be written");
        fs::write(staged_root.join("segments/segment-a/data"), "new segment")
            .expect("staged segment should be written");

        publish_staged_base_snapshot(&config, &staged_root)
            .expect("staged base snapshot should publish");
        let pointer = fs::read_to_string(final_root.join("CURRENT_MANIFEST"))
            .expect("manifest pointer should be installed");
        assert_eq!(pointer, "new.json\n");
        assert!(final_root.join("manifests").join(pointer.trim()).exists());
        assert_eq!(
            fs::read_to_string(final_root.join("segments/segment-a/data"))
                .expect("segment should be installed"),
            "new segment"
        );
    }
}
