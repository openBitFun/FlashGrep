use std::{
    env,
    path::{Path, PathBuf},
    sync::atomic::Ordering,
    time::Duration,
};

use crate::{
    config::CorpusMode,
    error::{AppError, Result},
    files::{scan_paths, ScanOptions},
    index_engine::query::QueryFilters,
    path_filter::{normalize_path, PathFilter, PathFilterArgs},
};

use super::{QueryBackend, RepoPhase, RepoRuntime, RepoStatus, SearchRequest, SearchResponse};

struct SearchActivityGuard<'a> {
    runtime: &'a RepoRuntime,
    _artifact_guard: std::sync::RwLockReadGuard<'a, ()>,
}

impl Drop for SearchActivityGuard<'_> {
    fn drop(&mut self) {
        self.runtime.active_searches.fetch_sub(1, Ordering::Relaxed);
    }
}

impl RepoRuntime {
    fn begin_search_activity(&self) -> SearchActivityGuard<'_> {
        let artifact_guard = self
            .artifact_gc_lock
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.active_searches.fetch_add(1, Ordering::Relaxed);
        SearchActivityGuard {
            runtime: self,
            _artifact_guard: artifact_guard,
        }
    }

    #[cfg(test)]
    pub(super) fn drop_workspace_overlay_reader_for_tests(&self) {
        if let Some(old) = self.workspace_overlay_engine.lock().unwrap().take() {
            old.retire();
        }
    }

    pub(super) fn refresh(&self, force: bool) -> Result<RepoStatus> {
        let head_changed = self.observe_git_head_transition()?;
        if force {
            self.refresh_workspace_overlay()?;
        } else if self.workspace_probe_pending() {
            if head_changed || self.branch_transition_pending() {
                self.rebuild_workspace_overlay()?;
            } else if self.workspace_watcher_active() {
                std::thread::sleep(Duration::from_millis(50));
                if self.has_pending_workspace_events() {
                    self.probe_workspace_overlay_from_events()?;
                } else if self.workspace_probe_pending() {
                    self.refresh_workspace_overlay()?;
                }
            } else {
                self.refresh_workspace_overlay()?;
            }
        }
        Ok(self.status_snapshot())
    }

    pub(super) fn search(&self, request: SearchRequest) -> Result<SearchResponse> {
        let mut phases = super::phases::PhaseMarks::start("search");
        let _search_activity = self.begin_search_activity();
        if self.observe_git_head_transition()? {
            self.schedule_workspace_probe(Duration::from_millis(0));
        }
        phases.mark("git_head");
        let scope =
            normalize_repo_scope_args(&self.build_config.repo_path, &request.path_filter_args)?;
        let filter = build_path_filter(&self.build_config.repo_path, &scope)?;
        phases.mark("scope");
        if request.freshness == crate::config::QueryFreshness::Filesystem {
            return Ok(SearchResponse {
                repo_id: self.repo_id.clone(),
                backend: QueryBackend::ScanFallback,
                status: self.status_snapshot(),
                results: self.scan_workspace_search(&request.query, &scope, filter.as_ref())?,
            });
        }
        if request.freshness == crate::config::QueryFreshness::Reconciled {
            let phase = self.status_snapshot().phase;
            if !self.has_active_task()
                && matches!(phase, RepoPhase::ReadyClean | RepoPhase::ReadyDirty)
            {
                self.refresh_workspace_overlay()?;
            } else {
                return Ok(SearchResponse {
                    repo_id: self.repo_id.clone(),
                    backend: QueryBackend::ScanFallback,
                    status: self.status_snapshot(),
                    results: self.scan_workspace_search(&request.query, &scope, filter.as_ref())?,
                });
            }
        }
        let query_filters = QueryFilters::default();
        let status = self.status_snapshot();
        phases.mark("status");
        if self.branch_transition_pending() {
            return self.search_during_transition(&request, &scope, filter.as_ref(), status);
        }
        let can_search_opening_snapshot =
            matches!(status.phase, RepoPhase::Opening) && status.snapshot_key.is_some();
        match status.phase {
            RepoPhase::Opening if !can_search_opening_snapshot => {
                self.search_during_transition(&request, &scope, filter.as_ref(), status)
            }
            RepoPhase::MissingBaseSnapshot
            | RepoPhase::BuildingBaseSnapshot
            | RepoPhase::RebuildingBaseSnapshot => {
                self.search_during_transition(&request, &scope, filter.as_ref(), status)
            }
            RepoPhase::Opening | RepoPhase::ReadyClean | RepoPhase::ReadyDirty => {
                let overlay_engine = match self.workspace_overlay_engine.lock() {
                    Ok(guard) => guard,
                    Err(poisoned) => poisoned.into_inner(),
                }
                .as_ref()
                .cloned();
                let overlay_snapshot = overlay_engine
                    .as_ref()
                    .map(|overlay| match overlay.open_snapshot() {
                        Ok(snapshot) => Ok(Some(snapshot)),
                        Err(AppError::InvalidIndex(_)) => Ok(None),
                        Err(AppError::Io(error))
                            if error.kind() == std::io::ErrorKind::NotFound =>
                        {
                            Ok(None)
                        }
                        Err(error) => Err(error),
                    })
                    .transpose()?
                    .flatten();
                phases.mark("overlay_open");
                let base_snapshot = match self.open_base_snapshot_reader() {
                    Ok(snapshot) => snapshot,
                    Err(AppError::InvalidIndex(_)) => None,
                    Err(AppError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                        None
                    }
                    Err(error) => return Err(error),
                };
                phases.mark("base_open");
                let dirty_stats = self.dirty_catalog_stats();
                let workspace_snapshot = match self
                    .workspace_search_view
                    .open_workspace_query_snapshot(base_snapshot, overlay_snapshot)
                {
                    Ok(snapshot) => snapshot,
                    Err(AppError::InvalidIndex(_)) => {
                        self.enqueue_full_workspace_probe();
                        return self.search_during_transition(
                            &request,
                            &scope,
                            filter.as_ref(),
                            status,
                        );
                    }
                    Err(error) => return Err(error),
                };
                phases.mark("view_open");
                let mut response_status = status.clone();
                super::status::apply_repo_status_dirty_fields(&mut response_status, dirty_stats);
                let backend = if workspace_snapshot.is_dirty() {
                    QueryBackend::IndexedWorkspaceView
                } else {
                    QueryBackend::IndexedClean
                };
                if !dirty_stats.is_empty() && !workspace_snapshot.has_overlay_snapshot() {
                    self.schedule_workspace_probe(Duration::from_millis(0));
                }
                if !workspace_snapshot.has_base_snapshot() {
                    self.schedule_workspace_probe(Duration::from_millis(0));
                    return self.search_during_transition(
                        &request,
                        &scope,
                        filter.as_ref(),
                        response_status,
                    );
                }
                let results = match workspace_snapshot.search(
                    &self.workspace_search_view,
                    &request.query,
                    &query_filters,
                    filter.as_ref(),
                    true,
                ) {
                    Ok(results) => results,
                    Err(AppError::InvalidIndex(_)) => {
                        self.schedule_workspace_probe(Duration::from_millis(0));
                        return self.search_during_transition(
                            &request,
                            &scope,
                            filter.as_ref(),
                            response_status,
                        );
                    }
                    Err(AppError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                        self.schedule_workspace_probe(Duration::from_millis(0));
                        return self.search_during_transition(
                            &request,
                            &scope,
                            filter.as_ref(),
                            response_status,
                        );
                    }
                    Err(error) => return Err(error),
                };
                phases.mark("search");
                phases.finish();
                Ok(SearchResponse {
                    repo_id: self.repo_id.clone(),
                    backend,
                    status: response_status,
                    results,
                })
            }
            RepoPhase::Degraded => Err(AppError::Protocol(
                status
                    .last_error
                    .unwrap_or_else(|| "repo runtime is degraded".into()),
            )),
        }
    }

    pub(super) fn glob(&self, request: super::GlobRequest) -> Result<super::GlobResponse> {
        let scope =
            normalize_repo_scope_args(&self.build_config.repo_path, &request.path_filter_args)?;
        let filter = build_path_filter(&self.build_config.repo_path, &scope)?;
        let cache_key = glob_scope_cache_key(&scope);
        let cache_epoch = self.glob_cache_epoch.load(Ordering::Relaxed);
        if let Some(paths) = self.lookup_glob_cache(cache_epoch, &cache_key) {
            return Ok(super::GlobResponse {
                repo_id: self.repo_id.clone(),
                status: self.status_snapshot(),
                paths,
            });
        }
        let mut paths = match super::run_rg_glob(&self.build_config, &scope, filter.as_ref()) {
            Ok(paths) => paths,
            Err(_) => {
                let roots = scan_roots(&self.build_config.repo_path, &scope);
                let mut paths = scan_paths(
                    &roots,
                    Some(&self.build_config.storage_root),
                    ScanOptions {
                        respect_ignore: matches!(
                            self.build_config.corpus_mode,
                            CorpusMode::RespectIgnore
                        ),
                        include_hidden: self.build_config.include_hidden,
                        max_file_size: self.build_config.max_file_size,
                        max_depth: None,
                        ignore_files: Vec::new(),
                    },
                    filter.as_ref(),
                )?
                .into_iter()
                .map(|file| file.path.to_string_lossy().into_owned())
                .collect::<Vec<_>>();
                paths.sort_unstable();
                paths
            }
        };
        for member in self.git_membership(false)?.iter() {
            let path = crate::path_utils::normalize_lexical_path(
                &self.build_config.repo_path.join(member),
            );
            if filter
                .as_ref()
                .is_some_and(|filter| !filter.matches_file(&path))
                || !self.current_path_matches_corpus(&path)?
            {
                continue;
            }
            paths.push(path.to_string_lossy().into_owned());
        }
        paths.sort_unstable();
        paths.dedup();
        if self.glob_cache_epoch.load(Ordering::Relaxed) == cache_epoch {
            self.store_glob_cache(cache_epoch, cache_key, &paths);
        }
        Ok(super::GlobResponse {
            repo_id: self.repo_id.clone(),
            status: self.status_snapshot(),
            paths,
        })
    }

    pub(super) fn cached_published_overlay_paths(&self) -> super::DirtyPathSet {
        match self.published_overlay_paths_cache.lock() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    pub(super) fn workspace_probe_pending(&self) -> bool {
        self.workspace_probe_pending.load(Ordering::Relaxed)
    }

    pub(super) fn rebuild_dirty_paths_from_overlay_snapshot(
        &self,
        overlay_snapshot: &crate::index_engine::IndexSnapshotReader,
    ) -> Result<super::DirtyPathSet> {
        let visible = overlay_snapshot.visible_keys()?;
        let base_catalog = self.base_snapshot_catalog()?;
        let mut dirty = super::DirtyPathSet::default();

        for key in visible.live {
            let path = self
                .build_config
                .repo_path
                .join(&key.logical_path)
                .to_string_lossy()
                .into_owned();
            if base_catalog
                .as_ref()
                .and_then(|catalog| catalog.get(&key.logical_path))
                .is_some()
            {
                dirty.modified.insert(path);
            } else {
                dirty.new.insert(path);
            }
        }

        for key in visible.deleted {
            if base_catalog
                .as_ref()
                .and_then(|catalog| catalog.get(&key.logical_path))
                .is_some()
            {
                dirty.deleted.insert(
                    self.build_config
                        .repo_path
                        .join(&key.logical_path)
                        .to_string_lossy()
                        .into_owned(),
                );
            }
        }

        Ok(dirty)
    }

    pub(super) fn replace_published_overlay_paths_cache(
        &self,
        published_overlay_paths: super::DirtyPathSet,
    ) {
        let mut cache = match self.published_overlay_paths_cache.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        *cache = published_overlay_paths;
    }

    fn lookup_glob_cache(&self, epoch: u64, key: &str) -> Option<Vec<String>> {
        let mut cache = match self.glob_cache.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if cache.epoch != epoch {
            cache.epoch = epoch;
            cache.entries.clear();
            return None;
        }
        cache.entries.get(key).cloned()
    }

    fn store_glob_cache(&self, epoch: u64, key: String, paths: &[String]) {
        const MAX_GLOB_CACHE_ENTRIES: usize = 32;

        let mut cache = match self.glob_cache.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if cache.epoch != epoch {
            cache.epoch = epoch;
            cache.entries.clear();
        }
        if !cache.entries.contains_key(&key) && cache.entries.len() >= MAX_GLOB_CACHE_ENTRIES {
            cache.entries.clear();
        }
        cache.entries.insert(key, paths.to_vec());
    }

    fn search_during_transition(
        &self,
        request: &SearchRequest,
        scope: &PathFilterArgs,
        filter: Option<&PathFilter>,
        status: RepoStatus,
    ) -> Result<SearchResponse> {
        match super::run_rg_search(&self.build_config, &request.query, scope) {
            Ok(results) => Ok(SearchResponse {
                repo_id: self.repo_id.clone(),
                backend: QueryBackend::RgFallback,
                status: self.status_snapshot(),
                results,
            }),
            Err(error) => {
                if transition_fallback_logging_enabled() {
                    eprintln!(
                        "flashgrep[query][debug] transition rg fallback failed for repo={} phase={} dirty=({},{},{}) pattern={:?}: {error}",
                        self.repo_id,
                        repo_phase_label(status.phase),
                        status.dirty_files.modified,
                        status.dirty_files.deleted,
                        status.dirty_files.new,
                        request.query.regex_pattern
                    );
                }
                Ok(SearchResponse {
                    repo_id: self.repo_id.clone(),
                    backend: QueryBackend::ScanFallback,
                    status: self.status_snapshot(),
                    results: self.scan_workspace_search(&request.query, scope, filter)?,
                })
            }
        }
    }

    fn scan_workspace_search(
        &self,
        query: &crate::config::QueryConfig,
        scope: &PathFilterArgs,
        filter: Option<&PathFilter>,
    ) -> Result<crate::search::SearchResults> {
        let mut files = Vec::new();
        let scopes = (!scope.roots.is_empty()).then_some(scope.roots.as_slice());
        for path in self.workspace_inventory_paths(scopes)? {
            let path = Path::new(&path);
            if filter.is_some_and(|filter| !filter.matches_file(path)) {
                continue;
            }
            let file = match crate::files::repository_file(
                path,
                files.len(),
                self.build_config.max_file_size,
            ) {
                Ok(file) => file,
                Err(AppError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                    continue
                }
                Err(error) => return Err(error),
            };
            if let Some(file) = file {
                match crate::files::is_corpus_text_file(path) {
                    Ok(true) => files.push(file),
                    Ok(false) => {}
                    Err(AppError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                }
            }
        }
        crate::search_engine::search_scanned_files(query, &files)
    }
}

fn repo_phase_label(phase: RepoPhase) -> &'static str {
    match phase {
        RepoPhase::Opening => "opening",
        RepoPhase::MissingBaseSnapshot => "missing_base_snapshot",
        RepoPhase::BuildingBaseSnapshot => "building_base_snapshot",
        RepoPhase::ReadyClean => "ready_clean",
        RepoPhase::ReadyDirty => "ready_dirty",
        RepoPhase::RebuildingBaseSnapshot => "rebuilding_base_snapshot",
        RepoPhase::Degraded => "degraded",
    }
}

fn transition_fallback_logging_enabled() -> bool {
    env::var_os("FLASHGREP_LOG_TRANSITION_FALLBACKS").is_some()
}

fn build_path_filter(repo_root: &Path, args: &PathFilterArgs) -> Result<Option<PathFilter>> {
    let has_scope = !args.roots.is_empty()
        || !args.globs.is_empty()
        || !args.iglobs.is_empty()
        || !args.type_add.is_empty()
        || !args.type_clear.is_empty()
        || !args.types.is_empty()
        || !args.type_not.is_empty();
    if !has_scope {
        return Ok(None);
    }
    Ok(Some(PathFilter::new(args.clone(), repo_root)?))
}

fn normalize_repo_scope_args(repo_root: &Path, args: &PathFilterArgs) -> Result<PathFilterArgs> {
    let mut normalized = args.clone();
    normalized.roots = args
        .roots
        .iter()
        .map(|root| {
            let normalized = normalize_path(root, repo_root);
            if normalized == *repo_root || normalized.starts_with(repo_root) {
                Ok(normalized)
            } else {
                Err(AppError::Protocol(format!(
                    "scope root escapes repo boundary: {}",
                    normalized.to_string_lossy()
                )))
            }
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(normalized)
}

fn glob_scope_cache_key(args: &PathFilterArgs) -> String {
    fn append_path_list(key: &mut String, values: &[PathBuf]) {
        for value in values {
            key.push('\u{1f}');
            key.push_str(&value.to_string_lossy());
        }
    }

    fn append_string_list(key: &mut String, values: &[String]) {
        for value in values {
            key.push('\u{1f}');
            key.push_str(value);
        }
    }

    let mut key = String::new();
    append_path_list(&mut key, &args.roots);
    key.push('\u{1e}');
    append_string_list(&mut key, &args.globs);
    key.push('\u{1e}');
    append_string_list(&mut key, &args.iglobs);
    key.push('\u{1e}');
    append_string_list(&mut key, &args.type_add);
    key.push('\u{1e}');
    append_string_list(&mut key, &args.type_clear);
    key.push('\u{1e}');
    append_string_list(&mut key, &args.types);
    key.push('\u{1e}');
    append_string_list(&mut key, &args.type_not);
    key
}

fn scan_roots(repo_root: &Path, args: &PathFilterArgs) -> Vec<PathBuf> {
    if args.roots.is_empty() {
        return vec![repo_root.to_path_buf()];
    }
    args.roots
        .iter()
        .map(|root| normalize_path(root, repo_root))
        .collect()
}

#[cfg(test)]
mod freshness_tests {
    use super::*;
    use crate::config::{BuildConfig, GitMode, QueryConfig, QueryFreshness};
    use std::{fs, sync::Arc};

    fn setup(temp: &tempfile::TempDir) -> RepoRuntime {
        let root = temp.path().join("repo");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("base.rs"), "BASE_TOKEN\n").unwrap();
        let runtime = RepoRuntime::new(
            "repo".into(),
            BuildConfig {
                repo_path: root,
                storage_root: temp.path().join("index"),
                git_mode: GitMode::Filesystem,
                ..Default::default()
            },
            Default::default(),
            Arc::new(|_| {}),
        )
        .unwrap();
        runtime.build_base_snapshot().unwrap();
        runtime
    }

    fn request(freshness: QueryFreshness) -> SearchRequest {
        SearchRequest {
            repo_id: "repo".into(),
            freshness,
            path_filter_args: Default::default(),
            query: QueryConfig {
                regex_pattern: "UNOBSERVED_TOKEN".into(),
                patterns: vec!["UNOBSERVED_TOKEN".into()],
                ..Default::default()
            },
        }
    }

    #[test]
    fn query_freshness_distinguishes_publication_reconciliation_and_direct_scan() {
        let temp = tempfile::tempdir().unwrap();
        let runtime = setup(&temp); // Deliberately no watcher/maintenance worker.
        fs::write(
            runtime.build_config.repo_path.join("new.rs"),
            "UNOBSERVED_TOKEN\n",
        )
        .unwrap();
        let old = runtime.search(request(QueryFreshness::Published)).unwrap();
        assert_eq!(old.results.searches_with_match, 0);
        let disk = runtime.search(request(QueryFreshness::Filesystem)).unwrap();
        assert_eq!(disk.backend, QueryBackend::ScanFallback);
        assert_eq!(disk.results.searches_with_match, 1);
        assert_eq!(
            runtime
                .search(request(QueryFreshness::Published))
                .unwrap()
                .results
                .searches_with_match,
            0
        );
        let fresh = runtime.search(request(QueryFreshness::Reconciled)).unwrap();
        assert_eq!(fresh.backend, QueryBackend::IndexedWorkspaceView);
        assert_eq!(fresh.results.searches_with_match, 1);
        assert_eq!(
            runtime
                .search(request(QueryFreshness::Published))
                .unwrap()
                .results
                .searches_with_match,
            1
        );
        fs::write(
            runtime.build_config.repo_path.join("another.rs"),
            "UNOBSERVED_TOKEN\n",
        )
        .unwrap();
        runtime.refresh(true).unwrap();
        assert_eq!(
            runtime
                .search(request(QueryFreshness::Published))
                .unwrap()
                .results
                .searches_with_match,
            2
        );
    }

    #[test]
    fn clean_indexed_search_does_not_schedule_workspace_probe_for_missing_overlay() {
        let temp = tempfile::tempdir().unwrap();
        let runtime = setup(&temp);
        // A real watcher can independently schedule a probe during the query.
        runtime.drop_workspace_overlay_reader_for_tests();
        assert!(!runtime.workspace_probe_pending());
        assert!(runtime
            .maintenance_worker
            .0
            .lock()
            .unwrap()
            .workspace_probe_due_at
            .is_none());

        let mut search = request(QueryFreshness::Published);
        search.query.regex_pattern = "BASE_TOKEN".into();
        search.query.patterns = vec!["BASE_TOKEN".into()];
        let response = runtime.search(search).unwrap();
        assert_eq!(response.backend, QueryBackend::IndexedClean);
        assert_eq!(response.results.matched_lines, 1);
        assert_eq!(response.status.phase, RepoPhase::ReadyClean);
        assert!(!runtime.workspace_probe_pending());
        assert!(runtime
            .maintenance_worker
            .0
            .lock()
            .unwrap()
            .workspace_probe_due_at
            .is_none());
    }

    #[test]
    fn repeated_file_events_publish_edits_with_unchanged_metadata() {
        let temp = tempfile::tempdir().unwrap();
        let runtime = setup(&temp);
        // Cover both an existing base file and a file introduced into the overlay.
        for name in ["base.rs", "new.rs"] {
            let path = runtime.build_config.repo_path.join(name);
            let original = fs::read(&path).ok();
            fs::write(&path, "UNOBSERVED_TOKEN\n").unwrap();
            let stamp = fs::metadata(&path).unwrap().modified().unwrap();
            for (contents, expected) in [
                ("UNOBSERVED_TOKEN\n", 1),
                ("REPLACED___TOKEN\n", 0),
                ("UNOBSERVED_TOKEN\n", 1),
            ] {
                fs::write(&path, contents).unwrap();
                fs::OpenOptions::new()
                    .write(true)
                    .open(&path)
                    .unwrap()
                    .set_times(fs::FileTimes::new().set_modified(stamp))
                    .unwrap();
                let plan = runtime
                    .plan_overlay_update_from_event_probe(
                        [path.clone()],
                        runtime.observe_workspace_revision(),
                    )
                    .unwrap()
                    .expect("observed dirty contents must be published again");
                runtime.apply_overlay_write_plan(plan).unwrap();
                let response = runtime.search(request(QueryFreshness::Published)).unwrap();
                assert_eq!(response.backend, QueryBackend::IndexedWorkspaceView);
                assert_eq!(
                    response.results.searches_with_match, expected,
                    "{name}: {contents}"
                );
            }
            if let Some(original) = original {
                fs::write(&path, original).unwrap();
            } else {
                fs::remove_file(&path).unwrap();
            }
            let plan = runtime
                .plan_overlay_update_from_event_probe([path], runtime.observe_workspace_revision())
                .unwrap()
                .unwrap();
            runtime.apply_overlay_write_plan(plan).unwrap();
            assert_eq!(
                runtime
                    .search(request(QueryFreshness::Published))
                    .unwrap()
                    .results
                    .searches_with_match,
                0
            );
        }
    }

    #[test]
    fn reconciled_query_returns_publication_error_and_can_retry() {
        let temp = tempfile::tempdir().unwrap();
        let runtime = setup(&temp);
        fs::write(
            runtime.build_config.repo_path.join("new.rs"),
            "UNOBSERVED_TOKEN\n",
        )
        .unwrap();
        *runtime.overlay_publication_failpoint.lock().unwrap() =
            Some(super::super::OverlayPublicationFailpoint::BeforeOverlayPublish);
        assert!(runtime.search(request(QueryFreshness::Reconciled)).is_err());
        assert!(runtime.workspace_probe_pending());
        let repaired = runtime.search(request(QueryFreshness::Reconciled)).unwrap();
        assert_eq!(repaired.results.searches_with_match, 1);
    }

    #[test]
    fn published_query_keeps_the_overlay_until_its_retraction_is_published() {
        let temp = tempfile::tempdir().unwrap();
        let runtime = setup(&temp);
        let tracked = runtime.build_config.repo_path.join("base.rs");
        fs::write(&tracked, "UNOBSERVED_TOKEN\n").unwrap();
        let initial_plan = runtime.plan_overlay_full_rebuild_from_worktree().unwrap();
        runtime.apply_overlay_write_plan(initial_plan).unwrap();
        assert_eq!(
            runtime
                .search(request(QueryFreshness::Published))
                .unwrap()
                .results
                .searches_with_match,
            1
        );

        fs::write(&tracked, "BASE_TOKEN\n").unwrap();
        let retraction = runtime
            .plan_overlay_update_from_incremental_probe()
            .unwrap()
            .expect("restoring a file should produce a retraction plan");
        let progress_before_publication = runtime.workspace_progress_snapshot();
        assert!(
            progress_before_publication.published_revision
                < progress_before_publication.reconciled_revision
        );

        let published = runtime.search(request(QueryFreshness::Published)).unwrap();
        assert_eq!(published.results.searches_with_match, 1);

        runtime.apply_overlay_write_plan(retraction).unwrap();
        assert_eq!(
            runtime
                .search(request(QueryFreshness::Published))
                .unwrap()
                .results
                .searches_with_match,
            0
        );
    }
}
