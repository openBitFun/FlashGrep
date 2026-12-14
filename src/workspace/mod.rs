mod base;
mod freshness;
mod runtime;
mod search;

use std::{
    io::ErrorKind,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant, SystemTime},
};

use crate::{
    base_snapshot_build::{BaseSnapshotBuildMode, BaseSnapshotBuildOptions},
    config::BuildConfig,
    error::{AppError, Result},
    index_engine::{
        query::QueryFilters, reader::IndexSnapshotReader, WorkspaceBaseSnapshotIndex,
        WorkspaceSearchView,
    },
    path_filter::PathFilter,
    search::SearchResults,
    search_engine::{search_documents, SearchBackend, SearchResponse},
    worktree_diff::IndexWorktreeDiff,
    TokenizerMode,
};

use self::runtime::{
    build_overlay_snapshot_state, diff_against_base_snapshot, merge_search_results,
    reconcile_dirty_paths_against_current_diff, scan_text_repository_files,
};
use self::search::{
    empty_search_results, query_with_remaining_global_limit, search_workspace_view,
    workspace_candidate_paths, workspace_query_request, workspace_visible_paths,
};

/// Options for opening a [`WorkspaceIndex`].
///
/// This facade exposes the current workspace view over a stable base snapshot.
#[derive(Debug, Clone)]
pub struct WorkspaceIndexOptions {
    /// Build-time/index-location configuration for the workspace.
    pub build_config: BuildConfig,
    /// How long a resolved workspace view may answer queries before the worktree is
    /// probed again.
    ///
    /// Resolving the view walks the worktree, which costs more than the query itself, so
    /// a query that arrives within this window answers from the view already resolved and
    /// reports [`WorkspaceViewState::ReadyClean`]. A query that arrives later answers
    /// from the old view, reports [`WorkspaceViewState::ReadyDirty`], and refreshes it in
    /// the background. [`Duration::ZERO`] disables reuse: every query probes the worktree
    /// before it answers, which is what a one-shot caller wants and what a caller that
    /// keeps the facade around does not.
    pub probe_interval: Duration,
}

impl Default for WorkspaceIndexOptions {
    fn default() -> Self {
        Self {
            build_config: BuildConfig::default(),
            probe_interval: DEFAULT_WORKSPACE_PROBE_INTERVAL,
        }
    }
}

impl From<BuildConfig> for WorkspaceIndexOptions {
    fn from(build_config: BuildConfig) -> Self {
        Self {
            build_config,
            ..Self::default()
        }
    }
}

/// How long a resolved workspace view outlives the query that resolved it.
///
/// The daemon probes a repository every `100 ms` without a worktree watcher and every
/// `300 s` with one; a facade that walks the tree on the query's behalf defaults coarser,
/// because the walk is the whole cost it is amortizing.
pub const DEFAULT_WORKSPACE_PROBE_INTERVAL: Duration = Duration::from_millis(250);

/// Whether the view a query was answered from reflects the current worktree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceViewState {
    /// The view was resolved within the probe interval, so it reflects the worktree.
    ReadyClean,
    /// The view is older than the probe interval. The answer reflects the worktree as of
    /// `view_age`, and a refresh is running or about to run.
    ReadyDirty,
}

/// How current the workspace view behind an answer was.
#[derive(Debug, Clone)]
pub struct WorkspaceViewFreshness {
    pub state: WorkspaceViewState,
    /// Base publication the view was resolved against; `None` when the answer came from
    /// a worktree scan because no base snapshot exists.
    pub base_manifest_id: Option<String>,
    pub probe_interval: Duration,
    /// Age of the view when it answered. Zero for a view resolved by this very query.
    pub view_age: Duration,
    /// The last background refresh failed with this message; the view in hand is older
    /// than the probe interval and the error says why it was not replaced.
    pub refresh_error: Option<String>,
}

/// Results of a workspace query plus how current the view behind them was.
#[derive(Debug, Clone)]
pub struct WorkspaceQueryOutcome {
    pub results: SearchResults,
    pub view: WorkspaceViewFreshness,
}

/// Identity and metadata for the current base snapshot.
#[derive(Debug, Clone)]
pub struct BaseSnapshotInfo {
    /// Stable cache key for the base snapshot.
    pub snapshot_key: String,
    /// Root directory that stores base snapshot index data.
    pub base_snapshot_root: PathBuf,
    /// Repository root for this workspace.
    pub repo_path: PathBuf,
    /// Tokenizer used by the base snapshot.
    pub tokenizer: TokenizerMode,
    /// Number of indexed documents in the base snapshot.
    pub doc_count: usize,
    /// Kind of base snapshot identity currently in use.
    pub snapshot_kind: BaseSnapshotKind,
    /// Git `HEAD` commit used for the snapshot when available.
    pub head_commit: Option<String>,
    /// Fingerprint of the build configuration used to materialize the snapshot.
    pub config_fingerprint: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BaseSnapshotKind {
    GitCommit,
    RepositoryFallback,
    Legacy,
}

/// Current observable workspace state.
#[derive(Debug, Clone)]
pub struct IndexStatus {
    /// Metadata for the current base snapshot, if one exists on disk.
    pub base: Option<BaseSnapshotInfo>,
    /// Worktree diff against the base snapshot, if the base index can be opened.
    pub dirty_files: Option<IndexWorktreeDiff>,
}

/// High-level freshness state for the currently opened workspace index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceFreshnessState {
    MissingBaseSnapshot,
    Fresh,
    Stale,
}

/// Structured freshness probe result for external schedulers/orchestrators.
#[derive(Debug, Clone)]
pub struct WorkspaceFreshness {
    /// Probe capture time.
    pub checked_at: SystemTime,
    /// High-level freshness state.
    pub state: WorkspaceFreshnessState,
    /// Active base snapshot key, when available.
    pub base_snapshot_key: Option<String>,
    /// Number of tracked files changed since base snapshot.
    pub modified_files: usize,
    /// Number of tracked files deleted since base snapshot.
    pub deleted_files: usize,
    /// Number of new files missing from base snapshot.
    pub new_files: usize,
}

impl WorkspaceFreshness {
    pub fn is_stale(&self) -> bool {
        self.state == WorkspaceFreshnessState::Stale
    }

    pub fn needs_base_snapshot(&self) -> bool {
        self.state == WorkspaceFreshnessState::MissingBaseSnapshot
    }

    pub fn dirty_file_count(&self) -> usize {
        self.modified_files + self.deleted_files + self.new_files
    }
}

#[derive(Debug, Clone, Default)]
pub struct WorkspaceSearchTimings {
    pub diff: Duration,
    pub overlay_build: Duration,
    pub base_search: Duration,
    pub dirty_search: Duration,
    pub merge: Duration,
    pub total: Duration,
}

#[derive(Debug, Clone)]
pub struct WorkspaceSearchProfile {
    pub diff: IndexWorktreeDiff,
    pub shadowed_base_paths: usize,
    pub dirty_documents: usize,
    pub base_candidate_docs: usize,
    pub base_matched_lines: usize,
    pub dirty_candidate_docs: usize,
    pub dirty_matched_lines: usize,
    pub final_candidate_docs: usize,
    pub final_matched_lines: usize,
    pub timings: WorkspaceSearchTimings,
}

/// High-level workspace facade for base snapshot management and searching
/// against the current effective repository view.
#[derive(Clone)]
pub struct WorkspaceIndex {
    inner: Arc<WorkspaceIndexInner>,
}

impl std::fmt::Debug for WorkspaceIndex {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("WorkspaceIndex")
            .field("repo_path", &self.inner.options.build_config.repo_path)
            .field(
                "storage_root",
                &self.inner.options.build_config.storage_root,
            )
            .field("probe_interval", &self.inner.options.probe_interval)
            .finish_non_exhaustive()
    }
}

/// Read-only workspace query view pinned to one base snapshot and one overlay snapshot.
#[derive(Clone)]
pub struct WorkspaceSnapshot {
    build_config: BuildConfig,
    base_snapshot_key: String,
    base_snapshot: IndexSnapshotReader,
    overlay_snapshot: Option<IndexSnapshotReader>,
}

struct WorkspaceIndexInner {
    options: WorkspaceIndexOptions,
    cached_freshness: Mutex<Option<CachedFreshnessProbe>>,
    cached_view: Mutex<Option<CachedWorkspaceView>>,
    overlay_cache: Mutex<Option<CachedOverlay>>,
    refresh_in_flight: AtomicBool,
    refresh_error: Mutex<Option<String>>,
}

#[derive(Clone)]
struct CachedFreshnessProbe {
    captured_at: Instant,
    probe: WorkspaceFreshness,
}

struct CachedOverlay {
    base_manifest_id: String,
    stamp: u64,
    reader: IndexSnapshotReader,
}

/// Clears the view's single-flight flag when a background refresh leaves scope.
struct RefreshInFlightGuard(Arc<WorkspaceIndexInner>);

impl Drop for RefreshInFlightGuard {
    fn drop(&mut self) {
        self.0.refresh_in_flight.store(false, Ordering::Release);
    }
}

/// The base reader and overlay a resolved view reads from, pinned to the base publication
/// they were resolved against.
#[derive(Clone)]
struct CachedWorkspaceView {
    base_manifest_id: String,
    base_snapshot: IndexSnapshotReader,
    captured_at: Instant,
    overlay: Option<IndexSnapshotReader>,
}

/// A workspace view handed to one query, with the report of how current it was.
struct WorkspaceViewSnapshot {
    overlay: Option<IndexSnapshotReader>,
    freshness: WorkspaceViewFreshness,
}

impl WorkspaceIndex {
    /// Opens a workspace facade over the configured repository and index root.
    pub fn open(options: WorkspaceIndexOptions) -> Result<Self> {
        Ok(Self {
            inner: Arc::new(WorkspaceIndexInner {
                options: WorkspaceIndexOptions {
                    build_config: options.build_config.normalized()?,
                    probe_interval: options.probe_interval,
                },
                cached_freshness: Mutex::new(None),
                cached_view: Mutex::new(None),
                overlay_cache: Mutex::new(None),
                refresh_in_flight: AtomicBool::new(false),
                refresh_error: Mutex::new(None),
            }),
        })
    }

    /// Re-resolves the workspace view and returns how current it now is.
    ///
    /// This is the synchronous reconcile behind a [`WorkspaceViewState::ReadyDirty`]
    /// answer: it walks the worktree, materializes the overlay the diff implies, and
    /// replaces the cached view.
    pub fn refresh_workspace_view(&self) -> Result<WorkspaceViewFreshness> {
        let base_snapshot = self
            .query_base_snapshot()?
            .ok_or_else(|| self.missing_base_snapshot_error())?;
        let base_manifest_id = base_snapshot.manifest().manifest_id.0.clone();
        let view = self.rebuild_workspace_view(&base_snapshot, &base_manifest_id)?;
        Ok(WorkspaceViewFreshness {
            state: WorkspaceViewState::ReadyClean,
            base_manifest_id: Some(view.base_manifest_id),
            probe_interval: self.inner.options.probe_interval,
            view_age: Duration::ZERO,
            refresh_error: None,
        })
    }

    /// Ensures that a base snapshot exists and returns its identity metadata.
    pub fn ensure_base_snapshot(&self) -> Result<BaseSnapshotInfo> {
        self.ensure_base_snapshot_with_options(BaseSnapshotBuildOptions::default())
    }

    pub fn ensure_base_snapshot_with_options(
        &self,
        options: BaseSnapshotBuildOptions<'_>,
    ) -> Result<BaseSnapshotInfo> {
        self.clear_freshness_probe_cache();
        self.clear_workspace_view();
        let _ = WorkspaceBaseSnapshotIndex::build_with_options(
            &self.inner.options.build_config,
            &self.repo_id(),
            BaseSnapshotBuildOptions {
                build_mode: BaseSnapshotBuildMode::ForceRebuildSnapshot,
                ..options
            },
        )?;
        self.base_snapshot_info()
    }

    /// Reports the current base snapshot and worktree diff state.
    pub fn status(&self) -> Result<IndexStatus> {
        let base = self.base_snapshot_info().ok();
        let dirty_files = match self.diff_against_worktree() {
            Ok(diff) => Some(diff),
            Err(AppError::Io(error)) if error.kind() == ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        Ok(IndexStatus { base, dirty_files })
    }

    /// Performs a full freshness probe against the current worktree.
    pub fn probe_freshness(&self) -> Result<WorkspaceFreshness> {
        let probe = self.compute_freshness_probe()?;
        self.cache_freshness_probe(probe.clone());
        Ok(probe)
    }

    /// Returns a cached freshness probe when still within `ttl`; otherwise runs
    /// a new full probe.
    pub fn probe_freshness_if_due(&self, ttl: Duration) -> Result<WorkspaceFreshness> {
        if !ttl.is_zero() {
            let cached = match self.inner.cached_freshness.lock() {
                Ok(guard) => guard.clone(),
                Err(poisoned) => poisoned.into_inner().clone(),
            };
            if let Some(cached) = cached {
                if cached.captured_at.elapsed() < ttl {
                    return Ok(cached.probe);
                }
            }
        }

        self.probe_freshness()
    }

    /// Searches the current effective workspace view.
    ///
    /// The view is resolved on the first query and reused for [`Self::probe_interval`]
    /// afterwards; use [`Self::search_with_filter_outcome`] to learn which of the two
    /// happened.
    pub fn search(&self, query: &crate::QueryConfig) -> Result<SearchResults> {
        self.search_with_filter(query, None)
    }

    /// Searches the current effective workspace view with an optional path filter.
    pub fn search_with_filter(
        &self,
        query: &crate::QueryConfig,
        filter: Option<&PathFilter>,
    ) -> Result<SearchResults> {
        Ok(self.search_with_filter_outcome(query, filter)?.results)
    }

    /// Searches the workspace view and reports how current that view was.
    ///
    /// This is the daemon's `ReadyClean`/`ReadyDirty` distinction without the daemon: a
    /// `ReadyDirty` answer was computed from a view older than the probe interval, and the
    /// worktree is being re-probed behind it.
    pub fn search_with_filter_outcome(
        &self,
        query: &crate::QueryConfig,
        filter: Option<&PathFilter>,
    ) -> Result<WorkspaceQueryOutcome> {
        if let Some(base) = self.query_base_snapshot()? {
            return self.search_indexed_view(&base, query, filter);
        }
        Ok(WorkspaceQueryOutcome {
            results: self.scan_search_with_filter(query, filter)?,
            view: WorkspaceViewFreshness {
                state: WorkspaceViewState::ReadyClean,
                base_manifest_id: None,
                probe_interval: self.inner.options.probe_interval,
                view_age: Duration::ZERO,
                refresh_error: None,
            },
        })
    }

    pub(crate) fn search_indexed_view(
        &self,
        base_snapshot: &IndexSnapshotReader,
        query: &crate::QueryConfig,
        filter: Option<&PathFilter>,
    ) -> Result<WorkspaceQueryOutcome> {
        let view = self.workspace_view(base_snapshot)?;
        let search_view = self.workspace_search_view()?;
        let results = search_workspace_view(
            &search_view,
            base_snapshot,
            view.overlay.as_ref(),
            query,
            filter,
        )?;
        Ok(WorkspaceQueryOutcome {
            results,
            view: view.freshness,
        })
    }

    /// Searches the workspace by resolving the view on every call and reports what each
    /// phase cost.
    ///
    /// This is the measurement of what a probe costs, not what a query costs: it always
    /// walks the worktree, whereas [`Self::search_with_filter`] amortizes that walk over
    /// the probe interval. The resolved view is left in the cache, so a following query
    /// answers from it.
    pub fn profile_search_with_filter(
        &self,
        query: &crate::QueryConfig,
        filter: Option<&PathFilter>,
    ) -> Result<WorkspaceSearchProfile> {
        let total_started = Instant::now();
        let base_snapshot = self
            .query_base_snapshot()?
            .ok_or_else(|| self.missing_base_snapshot_error())?;
        let search_view = self.workspace_search_view()?;
        let base_manifest_id = base_snapshot.manifest().manifest_id.0.clone();

        let diff_started = Instant::now();
        let diff = self.diff_against_worktree()?;
        let diff_elapsed = diff_started.elapsed();

        let overlay_started = Instant::now();
        let overlay_snapshot = self.materialize_overlay_snapshot_for_diff(&base_snapshot, &diff)?;
        let overlay_elapsed = overlay_started.elapsed();
        self.install_workspace_view(&base_manifest_id, &base_snapshot, overlay_snapshot.as_ref());

        let workspace_snapshot = search_view
            .open_workspace_query_snapshot(Some(base_snapshot.clone()), overlay_snapshot.clone())?;

        let base_started = Instant::now();
        let base_results = search_view.search_base_snapshot(
            query,
            &QueryFilters::default(),
            filter,
            workspace_snapshot.shadowed_base_paths(),
            workspace_snapshot.base_snapshot(),
            true,
        )?;
        let base_elapsed = base_started.elapsed();

        let dirty_started = Instant::now();
        let dirty_results = match query_with_remaining_global_limit(query, &base_results) {
            Some(dirty_query) if workspace_snapshot.has_overlay_snapshot() => search_view
                .search_overlay_snapshot(
                    &dirty_query,
                    &QueryFilters::default(),
                    filter,
                    workspace_snapshot.overlay_snapshot(),
                )?,
            _ => empty_search_results(),
        };
        let dirty_elapsed = dirty_started.elapsed();

        let merge_started = Instant::now();
        let final_results = if dirty_results.candidate_docs == 0
            && dirty_results.matched_lines == 0
            && dirty_results.matched_occurrences == 0
            && dirty_results.matched_paths.is_empty()
            && dirty_results.line_matches.is_empty()
            && dirty_results.line_match_files.is_empty()
            && dirty_results.file_counts.is_empty()
            && dirty_results.file_match_counts.is_empty()
        {
            base_results.clone()
        } else {
            merge_search_results(base_results.clone(), dirty_results.clone())
        };
        let merge_elapsed = merge_started.elapsed();

        let dirty_documents = diff.modified_files.len() + diff.new_files.len();
        Ok(WorkspaceSearchProfile {
            diff,
            shadowed_base_paths: workspace_snapshot.shadowed_base_paths_len(),
            dirty_documents,
            base_candidate_docs: base_results.candidate_docs,
            base_matched_lines: base_results.matched_lines,
            dirty_candidate_docs: dirty_results.candidate_docs,
            dirty_matched_lines: dirty_results.matched_lines,
            final_candidate_docs: final_results.candidate_docs,
            final_matched_lines: final_results.matched_lines,
            timings: WorkspaceSearchTimings {
                diff: diff_elapsed,
                overlay_build: overlay_elapsed,
                base_search: base_elapsed,
                dirty_search: dirty_elapsed,
                merge: merge_elapsed,
                total: total_started.elapsed(),
            },
        })
    }

    /// Captures a reusable read-only workspace view pinned to the current base
    /// snapshot and the corresponding materialized overlay snapshot.
    pub fn snapshot(&self) -> Result<WorkspaceSnapshot> {
        let base_snapshot = self
            .query_base_snapshot()?
            .ok_or_else(|| self.missing_base_snapshot_error())?;
        let dirty = self.diff_against_worktree()?;
        let base_snapshot_key = self.current_base_snapshot_key()?;
        let overlay_snapshot =
            self.materialize_overlay_snapshot_for_diff(&base_snapshot, &dirty)?;
        self.install_workspace_view(
            &base_snapshot.manifest().manifest_id.0,
            &base_snapshot,
            overlay_snapshot.as_ref(),
        );
        Ok(WorkspaceSnapshot {
            build_config: self.inner.options.build_config.clone(),
            base_snapshot_key,
            base_snapshot,
            overlay_snapshot,
        })
    }

    /// Searches only the current base snapshot and reuses the cached searcher when available.
    pub fn search_snapshot_with_filter(
        &self,
        query: &crate::QueryConfig,
        filter: Option<&PathFilter>,
        allow_scan_fallback: bool,
    ) -> Result<SearchResponse> {
        match self.open_base_snapshot_reader() {
            Ok(base_snapshot) => Ok(SearchResponse {
                backend: SearchBackend::Index,
                results: self.workspace_search_view()?.search_current_snapshot(
                    query,
                    &QueryFilters::default(),
                    filter,
                    Some(&base_snapshot),
                )?,
            }),
            Err(AppError::Io(error)) if error.kind() == ErrorKind::NotFound => {
                if allow_scan_fallback {
                    return Ok(SearchResponse {
                        backend: SearchBackend::Scan,
                        results: self.scan_search_with_filter(query, filter)?,
                    });
                }
                Err(AppError::InvalidIndex(format!(
                    "base snapshot does not exist at {}",
                    self.inner.options.build_config.storage_root.display()
                )))
            }
            Err(error) => Err(error),
        }
    }

    pub fn scan_search_with_filter(
        &self,
        query: &crate::QueryConfig,
        filter: Option<&PathFilter>,
    ) -> Result<SearchResults> {
        search_documents(
            query,
            &scan_text_repository_files(&self.inner.options.build_config, filter)?,
        )
    }

    /// Returns the current full worktree diff. Prefer this only for initialization
    /// or recovery; regular daemon queries should use dirty-path overlays.
    pub fn diff_against_worktree(&self) -> Result<IndexWorktreeDiff> {
        let catalog = self.open_base_path_catalog()?;
        diff_against_base_snapshot(&self.inner.options.build_config, &catalog)
    }

    /// Reconciles a caller-maintained dirty overlay against the current base snapshot.
    pub fn reconcile_dirty_diff(&self, dirty: &IndexWorktreeDiff) -> Result<IndexWorktreeDiff> {
        if dirty.is_empty() {
            return Ok(IndexWorktreeDiff::default());
        }

        let current = self.diff_against_worktree()?;
        Ok(reconcile_dirty_paths_against_current_diff(dirty, &current))
    }

    fn repo_id(&self) -> crate::index_engine::RepoId {
        crate::index_engine::RepoId(
            self.inner
                .options
                .build_config
                .repo_path
                .to_string_lossy()
                .into_owned(),
        )
    }

    fn workspace_search_view(&self) -> Result<WorkspaceSearchView> {
        WorkspaceSearchView::open(self.inner.options.build_config.clone())
    }

    /// The committed base snapshot this query should read, if one exists.
    ///
    /// Opening a snapshot reads the manifest and every segment header, which costs more
    /// than the query over it. A publication replaces the commit pointer, so while the
    /// pointer still names the publication the cached view already opened, that reader is
    /// the committed one and is reused.
    pub(crate) fn query_base_snapshot(&self) -> Result<Option<IndexSnapshotReader>> {
        let committed =
            WorkspaceBaseSnapshotIndex::committed_manifest_id(&self.inner.options.build_config)?;
        if let Some(committed) = committed.as_deref() {
            let guard = self
                .inner
                .cached_view
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(view) = guard
                .as_ref()
                .filter(|view| view.base_manifest_id == committed)
            {
                return Ok(Some(view.base_snapshot.clone()));
            }
        }
        match self.open_base_snapshot_reader() {
            Ok(base_snapshot) => Ok(Some(base_snapshot)),
            Err(AppError::Io(error)) if error.kind() == ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// The view this query should be answered from, plus how current it is.
    ///
    /// A view younger than the probe interval answers directly, and so does an older one,
    /// except that the older one reports [`WorkspaceViewState::ReadyDirty`] and is
    /// replaced by a background probe so the query never pays for the walk. A zero
    /// interval reconciles before every answer and never reports dirty.
    fn workspace_view(&self, base_snapshot: &IndexSnapshotReader) -> Result<WorkspaceViewSnapshot> {
        let base_manifest_id = base_snapshot.manifest().manifest_id.0.clone();
        let probe_interval = self.inner.options.probe_interval;
        if probe_interval.is_zero() {
            let view = self.rebuild_workspace_view(base_snapshot, &base_manifest_id)?;
            return Ok(self.view_snapshot(view, WorkspaceViewState::ReadyClean, Duration::ZERO));
        }

        let cached = {
            let guard = self
                .inner
                .cached_view
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard
                .as_ref()
                .filter(|view| view.base_manifest_id == base_manifest_id)
                .cloned()
        };

        let Some(view) = cached else {
            let view = self.rebuild_workspace_view(base_snapshot, &base_manifest_id)?;
            return Ok(self.view_snapshot(view, WorkspaceViewState::ReadyClean, Duration::ZERO));
        };

        let view_age = view.captured_at.elapsed();
        if view_age < probe_interval {
            return Ok(self.view_snapshot(view, WorkspaceViewState::ReadyClean, view_age));
        }
        self.spawn_view_refresh(base_snapshot, &base_manifest_id);
        Ok(self.view_snapshot(view, WorkspaceViewState::ReadyDirty, view_age))
    }

    fn view_snapshot(
        &self,
        view: CachedWorkspaceView,
        state: WorkspaceViewState,
        view_age: Duration,
    ) -> WorkspaceViewSnapshot {
        let refresh_error = match state {
            WorkspaceViewState::ReadyDirty => self
                .inner
                .refresh_error
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
            WorkspaceViewState::ReadyClean => None,
        };
        WorkspaceViewSnapshot {
            overlay: view.overlay,
            freshness: WorkspaceViewFreshness {
                state,
                base_manifest_id: Some(view.base_manifest_id),
                probe_interval: self.inner.options.probe_interval,
                view_age,
                refresh_error,
            },
        }
    }

    /// Diffs the worktree, materializes the overlay, and installs both as the cached view.
    fn rebuild_workspace_view(
        &self,
        base_snapshot: &IndexSnapshotReader,
        base_manifest_id: &str,
    ) -> Result<CachedWorkspaceView> {
        let diff = diff_against_base_snapshot(
            &self.inner.options.build_config,
            &base_snapshot.path_catalog()?,
        )?;
        let overlay = self.materialize_overlay_snapshot_for_diff(base_snapshot, &diff)?;
        Ok(self.install_workspace_view(base_manifest_id, base_snapshot, overlay.as_ref()))
    }

    /// Drops the cached view, so the next query resolves one from scratch.
    fn clear_workspace_view(&self) {
        *self
            .inner
            .cached_view
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        *self
            .inner
            .refresh_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    fn missing_base_snapshot_error(&self) -> AppError {
        AppError::InvalidIndex(format!(
            "base snapshot does not exist at {}",
            self.inner.options.build_config.storage_root.display()
        ))
    }

    /// Publishes a freshly resolved view as the one queries answer from.
    fn install_workspace_view(
        &self,
        base_manifest_id: &str,
        base_snapshot: &IndexSnapshotReader,
        overlay: Option<&IndexSnapshotReader>,
    ) -> CachedWorkspaceView {
        let view = CachedWorkspaceView {
            base_manifest_id: base_manifest_id.to_owned(),
            base_snapshot: base_snapshot.clone(),
            captured_at: Instant::now(),
            overlay: overlay.cloned(),
        };
        *self
            .inner
            .cached_view
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(view.clone());
        *self
            .inner
            .refresh_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        view
    }

    /// Refreshes the cached view off the query path, dropping the result if it fails.
    ///
    /// A failure is reported on the next answer as
    /// [`WorkspaceViewFreshness::refresh_error`], because a query that keeps serving a
    /// stale view has to say so. Only one refresh runs at a time: the next query that
    /// finds the view stale starts another once this one finishes.
    fn spawn_view_refresh(&self, base_snapshot: &IndexSnapshotReader, base_manifest_id: &str) {
        if self.inner.refresh_in_flight.swap(true, Ordering::AcqRel) {
            return;
        }
        let worker = self.clone();
        let base_snapshot = base_snapshot.clone();
        let base_manifest_id = base_manifest_id.to_owned();
        std::thread::spawn(move || {
            // The flag gates every future refresh, so it has to clear on the way out even
            // if the rebuild panics; otherwise the facade would answer stale forever.
            let _refresh = RefreshInFlightGuard(worker.inner.clone());
            let error = worker
                .rebuild_workspace_view(&base_snapshot, &base_manifest_id)
                .err()
                .map(|error| error.to_string());
            if let Some(error) = error {
                *worker
                    .inner
                    .refresh_error
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(error);
            }
        });
    }

    fn materialize_overlay_snapshot_for_diff(
        &self,
        base_snapshot: &IndexSnapshotReader,
        dirty: &IndexWorktreeDiff,
    ) -> Result<Option<IndexSnapshotReader>> {
        let mut cache = self
            .inner
            .overlay_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if dirty.is_empty() {
            *cache = None;
            return Ok(None);
        }
        let state =
            build_overlay_snapshot_state(&self.repo_id(), &self.inner.options.build_config, dirty)?;
        let base_manifest_id = &base_snapshot.manifest().manifest_id.0;
        let stamp = state.stamp();
        if let Some(cached) = cache
            .as_ref()
            .filter(|entry| &entry.base_manifest_id == base_manifest_id && entry.stamp == stamp)
        {
            return Ok(Some(cached.reader.clone()));
        }
        let overlay = self.materialize_overlay_snapshot_reader(&state)?;
        *cache = Some(CachedOverlay {
            base_manifest_id: base_manifest_id.clone(),
            stamp,
            reader: overlay.clone(),
        });
        Ok(Some(overlay))
    }
}

impl WorkspaceSnapshot {
    pub fn base_snapshot_key(&self) -> &str {
        &self.base_snapshot_key
    }

    pub fn search(&self, query: &crate::QueryConfig) -> Result<SearchResults> {
        self.search_with_filter(query, None)
    }

    pub fn search_with_filter(
        &self,
        query: &crate::QueryConfig,
        filter: Option<&PathFilter>,
    ) -> Result<SearchResults> {
        let search_view = WorkspaceSearchView::open(self.build_config.clone())?;
        let base_info = WorkspaceBaseSnapshotIndex::read_snapshot_metadata(&self.build_config)?
            .ok_or_else(|| {
                AppError::InvalidIndex("base snapshot shard metadata is missing".into())
            })?;
        if base_info.snapshot_key != self.base_snapshot_key {
            return Err(AppError::Protocol(format!(
                "snapshot handle {} is stale; current base snapshot is {}",
                self.base_snapshot_key, base_info.snapshot_key
            )));
        }
        let _base_snapshot = WorkspaceBaseSnapshotIndex::open_if_matching(
            &self.build_config,
            &self.base_snapshot_key,
        )?
        .ok_or_else(|| {
            AppError::InvalidIndex(format!(
                "base snapshot shard marker is missing or stale for {}",
                self.build_config.repo_path.display()
            ))
        })?
        .open_committed()?;
        search_workspace_view(
            &search_view,
            &self.base_snapshot,
            self.overlay_snapshot.as_ref(),
            query,
            filter,
        )
    }

    pub fn visible_paths(&self, filter: Option<&PathFilter>) -> Result<Vec<String>> {
        workspace_visible_paths(
            &self.build_config,
            &self.base_snapshot,
            self.overlay_snapshot.as_ref(),
            filter,
        )
    }

    pub fn candidate_paths(
        &self,
        query: &crate::QueryConfig,
        filter: Option<&PathFilter>,
    ) -> Result<Vec<String>> {
        workspace_candidate_paths(
            &self.build_config,
            &workspace_query_request(query),
            &self.base_snapshot,
            self.overlay_snapshot.as_ref(),
            filter,
        )
    }
}

#[cfg(test)]
mod tests;
