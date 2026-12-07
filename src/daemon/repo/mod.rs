use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions},
    io::Write,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Condvar, Mutex, OnceLock, RwLock, Weak,
    },
    thread::JoinHandle,
    time::SystemTime,
};

use crate::{
    config::{BuildConfig, QueryConfig},
    error::{AppError, Result},
    index_engine::WorkspaceSearchView,
    index_engine::{
        manifest::ManifestStore,
        workspace::{
            WorkspaceOverlayIngestBatch, WorkspaceOverlayMergeEvent, WorkspaceOverlayPublication,
            WorkspaceOverlayPublishPolicy, WorkspaceOverlayRuntimeStats,
        },
        RepoId, WorkspaceBaseSnapshotIndex, WorkspaceOverlayIndex,
    },
    path_filter::PathFilterArgs,
    progress::IndexProgressPhase,
    search::SearchResults,
};

use super::{
    protocol::RepoConfig,
    rg_backend::{run_rg_glob, run_rg_search},
    service::ServiceNotificationEvent,
    workspace_location::{ResolvedRepoConfig, WorkspaceDiscovery},
};
mod base;
mod catalog;
mod dirty_catalog;
mod maintenance;
mod membership;
mod observations;
mod overlay;
pub(crate) mod phases;
mod progress_state;
mod query;
mod status;
mod tasks;
mod watch;
mod workspace;

use maintenance::MaintenanceWorkerState;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepoPhase {
    Opening,
    MissingBaseSnapshot,
    BuildingBaseSnapshot,
    ReadyClean,
    ReadyDirty,
    RebuildingBaseSnapshot,
    Degraded,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueryBackend {
    IndexedClean,
    IndexedWorkspaceView,
    RgFallback,
    ScanFallback,
}

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OverlayPublicationFailpoint {
    BeforeOverlayPublish,
    AfterOverlayPublish,
    AfterCatalogReady,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct DirtyStats {
    pub modified: usize,
    pub deleted: usize,
    pub new: usize,
}

impl DirtyStats {
    pub fn is_empty(self) -> bool {
        self.modified == 0 && self.deleted == 0 && self.new == 0
    }
}

#[derive(Debug, Clone)]
pub struct RepoStatus {
    pub repo_id: String,
    pub repo_path: PathBuf,
    pub storage_root: PathBuf,
    pub base_snapshot_root: PathBuf,
    pub workspace_overlay_root: PathBuf,
    pub phase: RepoPhase,
    pub snapshot_key: Option<String>,
    pub base_head_commit: Option<String>,
    pub workspace_head_commit: Option<String>,
    pub overlay_head_commit: Option<String>,
    pub overlay_base_manifest_id: Option<String>,
    pub base_manifest_id: Option<String>,
    pub base_delta_depth: u32,
    pub base_delta_bytes: u64,
    pub base_advance_target_head: Option<String>,
    pub cached_head_count: usize,
    pub base_compaction_recommended: bool,
    pub last_probe_at: Option<SystemTime>,
    pub last_rebuild_at: Option<SystemTime>,
    pub dirty_files: DirtyStats,
    pub active_task_id: Option<String>,
    pub probe_healthy: bool,
    /// A worktree reconcile is still owed, so `dirty_files`, `phase`, and the
    /// published overlay describe the last observed worktree state rather than
    /// the current one.
    pub workspace_probe_pending: bool,
    pub workspace_progress: crate::daemon::protocol::WorkspaceProgress,
    pub last_error: Option<String>,
    /// Failure of the most recent background base-maintenance task (advance or
    /// compaction), kept in its own slot.
    ///
    /// `last_error` is shared with the worktree probe, and a probe succeeds
    /// every few seconds, so a maintenance failure parked there is erased
    /// before a status poller running on a human timescale can observe it.
    /// Only the next maintenance task of the same kind clears this one.
    pub last_maintenance_error: Option<String>,
    pub overlay: Option<WorkspaceOverlayStatus>,
    /// How old the view behind this status is, in the terms the in-process facade reports
    /// as `WorkspaceViewFreshness`. Absent until the repo has a base snapshot to serve.
    pub view: Option<crate::daemon::protocol::RepoViewAge>,
}

#[derive(Debug, Clone)]
pub struct WorkspaceOverlayStatus {
    pub base_manifest_id: Option<String>,
    pub committed_seq_no: u64,
    pub last_seq_no: u64,
    pub uncommitted_ops: u64,
    pub pending_docs: usize,
    pub active_segments: usize,
    pub active_delete_segments: usize,
    pub merge_requested: bool,
    pub merge_running: bool,
    pub merge_attempts: u64,
    pub merge_completed: u64,
    pub merge_failed: u64,
    pub last_merge_error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub enum RepoTaskKind {
    BuildBaseSnapshot,
    RebuildBaseSnapshot,
    AdvanceBaseSnapshot,
    CompactBaseDeltas,
    RefreshWorkspace,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepoTaskState {
    Queued,
    Running,
    Completed,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone)]
pub struct RepoTaskStatus {
    pub task_id: String,
    pub repo_id: String,
    pub kind: RepoTaskKind,
    pub state: RepoTaskState,
    pub phase: Option<IndexProgressPhase>,
    pub message: String,
    pub processed: usize,
    pub total: Option<usize>,
    pub started_at: SystemTime,
    pub updated_at: SystemTime,
    pub finished_at: Option<SystemTime>,
    pub cancellable: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RepoRefreshPolicy {
    pub disable_periodic_reconcile: bool,
    pub base_delta_max_segments: usize,
    pub base_delta_max_delete_segments: usize,
    pub base_delta_max_bytes_ratio: f64,
    pub base_head_cache_entries: usize,

    pub overlay_merge_min_delay_ms: u64,
    pub overlay_merge_retry_delay_ms: u64,
}

impl Default for RepoRefreshPolicy {
    fn default() -> Self {
        Self {
            disable_periodic_reconcile: false,
            base_delta_max_segments: 8,
            base_delta_max_delete_segments: 8,
            base_delta_max_bytes_ratio: 0.10,
            base_head_cache_entries: 4,

            overlay_merge_min_delay_ms: 2_000,
            overlay_merge_retry_delay_ms: 10_000,
        }
    }
}

#[derive(Debug, Clone)]
pub struct OpenRepoRequest {
    pub build_config: BuildConfig,
    pub refresh_policy: RepoRefreshPolicy,
}

#[derive(Debug, Clone)]
pub struct SearchRequest {
    pub freshness: crate::config::QueryFreshness,
    pub repo_id: String,
    pub query: QueryConfig,
    pub path_filter_args: PathFilterArgs,
}

#[derive(Debug, Clone)]
pub struct SearchResponse {
    pub repo_id: String,
    pub backend: QueryBackend,
    pub status: RepoStatus,
    pub results: SearchResults,
}

#[derive(Debug, Clone)]
pub struct GlobRequest {
    pub repo_id: String,
    pub path_filter_args: PathFilterArgs,
}

#[derive(Debug, Clone)]
pub struct GlobResponse {
    pub repo_id: String,
    pub status: RepoStatus,
    pub paths: Vec<String>,
}

pub struct RepoManager {
    repos: Mutex<HashMap<String, Arc<RepoRuntime>>>,
    repo_open_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    discovery: WorkspaceDiscovery,
    next_task_id: AtomicU64,
    notifier: Arc<dyn Fn(ServiceNotificationEvent) + Send + Sync>,
}

impl RepoManager {
    #[allow(dead_code)]
    pub fn new() -> Self {
        Self::with_notifier(Arc::new(|_event| {}))
    }

    pub fn with_notifier(notifier: Arc<dyn Fn(ServiceNotificationEvent) + Send + Sync>) -> Self {
        Self {
            repos: Mutex::new(HashMap::new()),
            repo_open_locks: Mutex::new(HashMap::new()),
            discovery: WorkspaceDiscovery::default(),
            next_task_id: AtomicU64::new(0),
            notifier,
        }
    }

    /// Resolves a request's workspace, remembering the root per input path so a second
    /// open does not pay another `git rev-parse` spawn.
    pub(super) fn resolve_repo_config(
        &self,
        repo_path: PathBuf,
        storage_root: Option<PathBuf>,
        config: RepoConfig,
    ) -> Result<ResolvedRepoConfig> {
        self.discovery.resolve(repo_path, storage_root, config)
    }

    pub fn open_repo(&self, request: OpenRepoRequest) -> Result<RepoStatus> {
        let build_config = request.build_config.normalized()?;
        if build_config.git_mode == crate::config::GitMode::Auto {
            crate::gitignore::ensure_storage_root_ignored(&build_config)?;
        }
        claim_workspace_storage_root(&build_config)?;
        let repo_id = build_config.repo_path.to_string_lossy().into_owned();
        self.with_repo_open_lock(&repo_id, || {
            self.open_repo_locked(repo_id.clone(), build_config, request.refresh_policy)
        })
    }

    fn with_repo_open_lock<T>(
        &self,
        repo_id: &str,
        operation: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        let open_lock = {
            let mut locks = self
                .repo_open_locks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            Arc::clone(
                locks
                    .entry(repo_id.to_owned())
                    .or_insert_with(|| Arc::new(Mutex::new(()))),
            )
        };
        let result = {
            let _guard = open_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            operation()
        };
        let mut locks = self
            .repo_open_locks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if Arc::strong_count(&open_lock) == 2 {
            locks.remove(repo_id);
        }
        result
    }

    fn open_repo_locked(
        &self,
        repo_id: String,
        build_config: BuildConfig,
        refresh_policy: RepoRefreshPolicy,
    ) -> Result<RepoStatus> {
        let (existing_runtime, stale_runtime) = {
            let mut repos = match self.repos.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            match repos.get(&repo_id) {
                Some(existing) if existing.matches_open_request(&build_config, &refresh_policy) => {
                    (Some(Arc::clone(existing)), None)
                }
                Some(_) => (None, repos.remove(&repo_id)),
                None => (None, None),
            }
        };
        if let Some(runtime) = existing_runtime {
            if runtime.observe_git_head_transition()? {
                runtime.schedule_workspace_probe(std::time::Duration::from_millis(0));
            }
            let status = runtime.status_snapshot();
            if status.base_compaction_recommended {
                runtime.schedule_base_compaction();
            }
            return Ok(status);
        }
        if let Some(runtime) = stale_runtime {
            runtime.shutdown();
        }

        let runtime = Arc::new(RepoRuntime::new(
            repo_id.clone(),
            build_config,
            refresh_policy,
            Arc::clone(&self.notifier),
        )?);
        runtime.install_self_handle(Arc::downgrade(&runtime));
        runtime.bootstrap_from_existing_snapshot()?;
        if runtime.status_snapshot().snapshot_key.is_some() {
            // Opening restores the persisted overlay only. The authoritative
            // worktree reconcile walks the whole worktree, so it runs on the
            // maintenance worker and the returned status reports
            // `workspace_probe_pending` until it lands. Dirty counts and phase
            // come from the recovered dirty catalog, so they are last-known
            // state rather than a guess.
            match runtime.restore_persisted_workspace_overlay() {
                Ok(_) => runtime.mark_workspace_probe_pending(),
                Err(error) => runtime.mark_workspace_probe_pending_with_error(format!(
                    "initial workspace restore failed: {error}"
                )),
            }
        }
        {
            let mut repos = self
                .repos
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            repos.insert(repo_id, Arc::clone(&runtime));
        }
        RepoRuntime::start_maintenance_worker(&runtime);
        RepoRuntime::start_workspace_watcher(&runtime);
        if runtime.status_snapshot().snapshot_key.is_some() {
            runtime.schedule_workspace_probe(std::time::Duration::from_millis(0));
        } else {
            runtime.schedule_workspace_probe(runtime.workspace_probe_interval());
        }
        let status = runtime.status_snapshot();
        if status.base_compaction_recommended {
            runtime.schedule_base_compaction();
        }
        Ok(status)
    }

    pub fn get_status(&self, repo_id: &str) -> Result<RepoStatus> {
        Ok(self.repo(repo_id)?.status_snapshot())
    }

    pub fn refresh_repo(&self, repo_id: &str, force: bool) -> Result<RepoStatus> {
        self.repo(repo_id)?.refresh(force)
    }

    pub fn build_base_snapshot(&self, repo_id: &str) -> Result<(usize, RepoStatus)> {
        self.repo(repo_id)?.build_base_snapshot()
    }

    pub fn rebuild_base_snapshot(&self, repo_id: &str) -> Result<(usize, RepoStatus)> {
        self.repo(repo_id)?.rebuild_base_snapshot()
    }

    pub fn start_build_base_snapshot(&self, repo_id: &str) -> Result<RepoTaskStatus> {
        let runtime = self.repo(repo_id)?;
        let task_id = self.allocate_task_id();
        runtime.start_task(task_id, RepoTaskKind::BuildBaseSnapshot)
    }

    pub fn start_rebuild_base_snapshot(&self, repo_id: &str) -> Result<RepoTaskStatus> {
        let runtime = self.repo(repo_id)?;
        let task_id = self.allocate_task_id();
        runtime.start_task(task_id, RepoTaskKind::RebuildBaseSnapshot)
    }

    pub fn get_task_status(&self, task_id: &str) -> Result<RepoTaskStatus> {
        let repos = match self.repos.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        for runtime in repos.values() {
            if let Some(task) = runtime.task_status(task_id) {
                return Ok(task);
            }
        }
        Err(AppError::Protocol(format!("unknown task_id: {task_id}")))
    }

    pub fn cancel_task(&self, task_id: &str) -> Result<bool> {
        let repos = match self.repos.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        for runtime in repos.values() {
            if let Some(accepted) = runtime.cancel_task(task_id) {
                return Ok(accepted);
            }
        }
        Err(AppError::Protocol(format!("unknown task_id: {task_id}")))
    }

    pub fn has_active_tasks(&self) -> bool {
        let repos = match self.repos.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        repos.values().any(|runtime| runtime.has_active_task())
    }

    pub fn search(&self, request: SearchRequest) -> Result<SearchResponse> {
        self.repo(&request.repo_id)?.search(request)
    }

    pub fn glob(&self, request: GlobRequest) -> Result<GlobResponse> {
        self.repo(&request.repo_id)?.glob(request)
    }

    pub fn close_repo(&self, repo_id: &str) -> Result<()> {
        let runtime = {
            let mut repos = match self.repos.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            repos.remove(repo_id)
        };
        match runtime {
            Some(runtime) => {
                runtime.shutdown();
                Ok(())
            }
            None => Err(AppError::Protocol(format!("unknown repo_id: {repo_id}"))),
        }
    }

    pub fn shutdown_all(&self) {
        let runtimes = {
            let mut repos = match self.repos.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            repos
                .drain()
                .map(|(_, runtime)| runtime)
                .collect::<Vec<_>>()
        };
        for runtime in runtimes {
            runtime.shutdown();
        }
    }

    fn repo(&self, repo_id: &str) -> Result<Arc<RepoRuntime>> {
        let repos = match self.repos.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        repos
            .get(repo_id)
            .cloned()
            .ok_or_else(|| AppError::Protocol(format!("unknown repo_id: {repo_id}")))
    }

    #[cfg(test)]
    pub(crate) fn clear_workspace_overlay_engine_for_tests(&self, repo_id: &str) -> Result<()> {
        let runtime = self.repo(repo_id)?;
        // Simulate loss of the engine instance, not a successful publication of
        // an empty overlay, which intentionally changes the published status.
        runtime.drop_workspace_overlay_reader_for_tests();
        runtime.mark_workspace_probe_pending();
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn checkpoint_workspace_overlay_for_tests(&self, repo_id: &str) -> Result<()> {
        self.repo(repo_id)?
            .checkpoint_workspace_overlay_for_shutdown()
    }

    #[cfg(test)]
    pub(crate) fn candidate_dirty_stats_for_tests(
        &self,
        repo_id: &str,
        candidate_paths: &[PathBuf],
    ) -> Result<(usize, usize, usize)> {
        let dirty = self
            .repo(repo_id)?
            .diff_against_base_snapshot_event_paths(candidate_paths)?;
        Ok((dirty.modified.len(), dirty.deleted.len(), dirty.new.len()))
    }

    #[cfg(test)]
    pub(crate) fn has_base_snapshot_engine_for_tests(&self, repo_id: &str) -> Result<bool> {
        let runtime = self.repo(repo_id)?;
        let slot = match runtime.base_snapshot_engine.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        Ok(slot.is_some())
    }

    #[cfg(test)]
    pub(crate) fn mark_workspace_probe_pending_for_tests(&self, repo_id: &str) -> Result<()> {
        let runtime = self.repo(repo_id)?;
        runtime.mark_workspace_probe_pending();
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn workspace_probe_pending_for_tests(&self, repo_id: &str) -> Result<bool> {
        Ok(self.repo(repo_id)?.workspace_probe_pending())
    }

    /// Strands the repo in `phase` with no task behind it, reproducing the state
    /// an aborted task used to leave. Recovery must not depend on a task being
    /// there to finish.
    #[cfg(test)]
    /// `wake_maintenance` requests an immediate probe instead of waiting out the
    /// regular poll interval. Pass `false` to leave the repo stranded, so a caller
    /// can observe how another recovery path behaves before any probe intervenes.
    pub(crate) fn strand_repo_phase_for_tests(
        &self,
        repo_id: &str,
        phase: RepoPhase,
        wake_maintenance: bool,
    ) -> Result<()> {
        let runtime = self.repo(repo_id)?;
        {
            let mut state = match runtime.state.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            state.phase = phase;
            state.active_task_id = None;
        }
        if wake_maintenance {
            runtime.schedule_workspace_probe(std::time::Duration::from_millis(0));
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn workspace_watcher_active_for_tests(&self, repo_id: &str) -> Result<bool> {
        Ok(self.repo(repo_id)?.workspace_watcher_active())
    }

    #[cfg(test)]
    pub(crate) fn clear_published_overlay_paths_cache_for_tests(
        &self,
        repo_id: &str,
    ) -> Result<()> {
        let runtime = self.repo(repo_id)?;
        let mut published_overlay_paths_cache = match runtime.published_overlay_paths_cache.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        *published_overlay_paths_cache = DirtyPathSet::default();
        Ok(())
    }

    fn allocate_task_id(&self) -> String {
        let id = self.next_task_id.fetch_add(1, Ordering::Relaxed) + 1;
        format!("task-{id}")
    }
}

#[cfg(test)]
pub(crate) fn interrupt_overlay_publication_for_tests(
    config: BuildConfig,
    failpoint: OverlayPublicationFailpoint,
    edit: impl FnOnce(),
) {
    // No background publisher can consume the failpoint or repair the overlay
    // before the next service opens the on-disk state.
    let runtime = RepoRuntime::new(
        config.repo_path.to_string_lossy().into_owned(),
        config,
        Default::default(),
        Arc::new(|_| {}),
    )
    .unwrap();
    runtime.build_base_snapshot().unwrap();
    edit();
    *runtime.overlay_publication_failpoint.lock().unwrap() = Some(failpoint);
    let error = runtime.refresh(true).unwrap_err();
    assert!(
        matches!(error, AppError::Protocol(ref msg) if msg == "injected overlay publication interruption"),
        "{failpoint:?}: {error}"
    );
}

fn claim_workspace_storage_root(build_config: &BuildConfig) -> Result<()> {
    fs::create_dir_all(&build_config.storage_root)?;
    let lock_path = build_config.storage_root.join("WORKSPACE_IDENTITY.lock");
    let lock_file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_path)?;
    lock_file.lock()?;

    let identity_path = build_config.storage_root.join("WORKSPACE_IDENTITY");
    let expected = build_config.repo_path.to_string_lossy().into_owned();
    match fs::read_to_string(&identity_path) {
        Ok(actual) if actual.trim_end_matches(['\r', '\n']) == expected => return Ok(()),
        Ok(actual) => {
            return Err(AppError::Protocol(format!(
                "storage root {} is already assigned to workspace {}",
                build_config.storage_root.display(),
                actual.trim()
            )))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }

    let index_root = WorkspaceBaseSnapshotIndex::index_root(build_config);
    let manifest =
        crate::index_engine::manifest::FileManifestStore::open(&index_root)?.load_current()?;
    let existing_root = match manifest.source.as_ref() {
        Some(
            crate::index_engine::manifest::ManifestSource::GitBase { repo_root, .. }
            | crate::index_engine::manifest::ManifestSource::FilesystemBase { repo_root, .. },
        ) => Some(repo_root.as_str()),
        _ => None,
    };
    if let Some(existing_root) = existing_root.filter(|root| *root != expected) {
        return Err(AppError::Protocol(format!(
            "storage root {} contains an index for workspace {}",
            build_config.storage_root.display(),
            existing_root
        )));
    }

    let temporary_path = build_config.storage_root.join("WORKSPACE_IDENTITY.tmp");
    let mut temporary_file = File::create(&temporary_path)?;
    writeln!(temporary_file, "{expected}")?;
    temporary_file.sync_all()?;
    crate::fs_atomic::replace_file(&temporary_path, &identity_path)?;
    Ok(())
}

#[cfg(test)]
mod architecture_regression_tests {
    use super::{claim_workspace_storage_root, BuildConfig, RepoManager};
    use crate::index_engine::{
        manifest::{Manifest, ManifestSource, ManifestStore},
        WorkspaceBaseSnapshotIndex,
    };
    use std::{
        fs,
        path::PathBuf,
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        },
        thread,
        time::Duration,
    };

    #[test]
    fn storage_root_rejects_a_second_workspace_identity() {
        let temp = tempfile::tempdir().expect("temporary directory should be created");
        let storage_root = temp.path().join("shared-index");
        let first = BuildConfig {
            repo_path: temp.path().join("first"),
            storage_root: storage_root.clone(),
            ..BuildConfig::default()
        };
        let second = BuildConfig {
            repo_path: temp.path().join("second"),
            storage_root,
            ..BuildConfig::default()
        };
        fs::create_dir_all(&first.repo_path).expect("first workspace should be created");
        fs::create_dir_all(&second.repo_path).expect("second workspace should be created");

        claim_workspace_storage_root(&first).expect("first workspace should claim the root");
        claim_workspace_storage_root(&first).expect("same workspace should reuse the root");
        assert!(claim_workspace_storage_root(&second).is_err());
    }

    #[test]
    fn storage_root_migrates_legacy_manifest_identity_before_reuse() {
        let temp = tempfile::tempdir().expect("temporary directory should be created");
        let storage_root = temp.path().join("shared-index");
        let first = BuildConfig {
            repo_path: temp.path().join("first"),
            storage_root: storage_root.clone(),
            ..BuildConfig::default()
        };
        let second = BuildConfig {
            repo_path: temp.path().join("second"),
            storage_root,
            ..BuildConfig::default()
        };
        fs::create_dir_all(&first.repo_path).expect("first workspace should be created");
        fs::create_dir_all(&second.repo_path).expect("second workspace should be created");
        let index_root = WorkspaceBaseSnapshotIndex::index_root(&first);
        let store = crate::index_engine::manifest::FileManifestStore::open(&index_root)
            .expect("legacy manifest store should open");
        store
            .publish(&Manifest {
                source: Some(ManifestSource::FilesystemBase {
                    snapshot_key: "snapshot".into(),
                    config_fingerprint: "config".into(),
                    repo_root: first.repo_path.to_string_lossy().into_owned(),
                    document_count: 0,
                }),
                ..Default::default()
            })
            .expect("legacy manifest should publish");

        assert!(claim_workspace_storage_root(&second).is_err());
        claim_workspace_storage_root(&first).expect("matching legacy workspace should migrate");
        assert_eq!(
            fs::read_to_string(first.storage_root.join("WORKSPACE_IDENTITY"))
                .expect("migrated identity should be readable")
                .trim(),
            first.repo_path.to_string_lossy()
        );
    }

    #[test]
    fn concurrent_open_operations_for_one_repo_are_serialized() {
        let manager = Arc::new(RepoManager::new());
        let active = Arc::new(AtomicUsize::new(0));
        let maximum_active = Arc::new(AtomicUsize::new(0));
        let start = Arc::new(std::sync::Barrier::new(3));
        let mut workers = Vec::new();

        for _ in 0..2 {
            let manager = Arc::clone(&manager);
            let active = Arc::clone(&active);
            let maximum_active = Arc::clone(&maximum_active);
            let start = Arc::clone(&start);
            workers.push(thread::spawn(move || {
                start.wait();
                manager
                    .with_repo_open_lock("/workspace/repo", || {
                        let current = active.fetch_add(1, Ordering::SeqCst) + 1;
                        maximum_active.fetch_max(current, Ordering::SeqCst);
                        thread::sleep(Duration::from_millis(10));
                        active.fetch_sub(1, Ordering::SeqCst);
                        Ok::<_, crate::AppError>(())
                    })
                    .expect("serialized open operation should succeed");
            }));
        }
        start.wait();
        for worker in workers {
            worker.join().expect("open worker should complete");
        }

        assert_eq!(maximum_active.load(Ordering::SeqCst), 1);
        assert!(manager
            .repo_open_locks
            .lock()
            .expect("open lock registry should be available")
            .is_empty());
    }

    #[test]
    fn storage_identity_path_is_stable_for_normalized_workspaces() {
        let temp = tempfile::tempdir().expect("temporary directory should be created");
        let repo_path = temp.path().join("repo");
        fs::create_dir_all(&repo_path).expect("workspace should be created");
        let config = BuildConfig {
            repo_path: PathBuf::from(&repo_path),
            storage_root: temp.path().join("index"),
            ..BuildConfig::default()
        }
        .normalized()
        .expect("workspace config should normalize");

        claim_workspace_storage_root(&config).expect("normalized workspace should claim root");
        assert_eq!(
            fs::read_to_string(config.storage_root.join("WORKSPACE_IDENTITY"))
                .expect("workspace identity should be readable")
                .trim(),
            config.repo_path.to_string_lossy()
        );
    }
}

impl Drop for RepoManager {
    fn drop(&mut self) {
        self.shutdown_all();
    }
}

struct RepoRuntime {
    repo_id: String,
    overlay_repo_id: RepoId,
    build_config: BuildConfig,
    workspace_search_view: WorkspaceSearchView,
    base_snapshot_engine: Arc<Mutex<Option<WorkspaceBaseSnapshotIndex>>>,
    cached_base_snapshot_reader: Mutex<Option<crate::index_engine::IndexSnapshotReader>>,
    base_snapshot_catalog: Mutex<Option<CachedBaseSnapshotCatalog>>,
    worktree_observations: Mutex<observations::WorktreeObservations>,
    git_membership_cache: Mutex<membership::GitMembershipCache>,
    workspace_overlay_engine: Mutex<Option<Arc<WorkspaceOverlayIndex>>>,
    dirty_catalog: Mutex<dirty_catalog::DirtyCatalog>,
    dirty_catalog_persist_pending: AtomicBool,
    overlay_write_lock: Mutex<()>,
    workspace_discovery_lock: Mutex<()>,
    #[cfg(test)]
    overlay_publication_failpoint: Mutex<Option<OverlayPublicationFailpoint>>,
    base_delta_max_segments: usize,
    base_delta_max_delete_segments: usize,
    base_delta_max_bytes_ratio: f64,
    base_head_cache_entries: usize,

    disable_periodic_reconcile: bool,
    overlay_merge_min_delay: std::time::Duration,
    overlay_merge_retry_delay: std::time::Duration,
    notifier: Arc<dyn Fn(ServiceNotificationEvent) + Send + Sync>,
    self_handle: OnceLock<Weak<RepoRuntime>>,
    maintenance_worker: Arc<(Mutex<MaintenanceWorkerState>, Condvar)>,
    maintenance_handle: Mutex<Option<JoinHandle<()>>>,
    persistence_handle: Mutex<Option<JoinHandle<()>>>,
    watcher_handle: Mutex<Option<JoinHandle<()>>>,
    state: Mutex<RepoState>,
    published_overlay_paths_cache: Mutex<DirtyPathSet>,
    workspace_event_buffer: Mutex<watch::WorkspaceEventBuffer>,
    workspace_watcher_active: AtomicBool,
    glob_cache: Mutex<GlobCacheState>,
    glob_cache_epoch: AtomicU64,
    active_searches: AtomicU64,
    artifact_gc_lock: RwLock<()>,
    next_background_task_id: AtomicU64,
    workspace_probe_pending: AtomicBool,
    workspace_progress: Mutex<crate::daemon::protocol::WorkspaceProgress>,
    task_handle: Mutex<Option<ActiveTaskHandle>>,
    tasks: Mutex<HashMap<String, Arc<RepoTaskRecord>>>,
    shutting_down: AtomicBool,
}

struct ActiveTaskHandle {
    handle: JoinHandle<()>,
}

#[derive(Debug, Clone)]
struct RepoState {
    phase: RepoPhase,
    snapshot_key: Option<String>,
    base_head_commit: Option<String>,
    observed_head_commit: Option<String>,
    overlay_head_commit: Option<String>,
    overlay_base_manifest_id: Option<String>,
    base_manifest_id: Option<String>,
    cached_head_count: usize,
    base_delta_depth: u32,
    base_delta_bytes: u64,
    base_delete_segment_count: usize,
    base_foundation_bytes: u64,
    last_probe_at: Option<SystemTime>,
    last_rebuild_at: Option<SystemTime>,
    dirty_files: DirtyStats,
    active_task_id: Option<String>,
    probe_healthy: bool,
    last_error: Option<String>,
    last_maintenance_error: Option<String>,
}

struct RepoTaskRecord {
    kind: RepoTaskKind,
    target_head: Option<String>,
    /// Whether starting this task overwrote the repo phase. Tasks that own the
    /// phase must restore it when they finish without succeeding, otherwise the
    /// repo is stranded in a transient phase with no active task.
    owns_repo_phase: bool,
    cancel_requested: AtomicBool,
    state: Mutex<RepoTaskStatus>,
}

#[derive(Debug, Clone)]
struct CachedBaseSnapshotCatalog {
    snapshot_key: String,
    catalog: Arc<crate::index_engine::reader::SnapshotPathCatalog>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct DirtyPathSet {
    modified: std::collections::HashSet<String>,
    deleted: std::collections::HashSet<String>,
    new: std::collections::HashSet<String>,
}

#[derive(Debug, Default)]
struct GlobCacheState {
    epoch: u64,
    entries: HashMap<String, Vec<String>>,
}

impl RepoRuntime {
    fn matches_open_request(
        &self,
        build_config: &BuildConfig,
        refresh_policy: &RepoRefreshPolicy,
    ) -> bool {
        self.build_config == *build_config
            && self.disable_periodic_reconcile == refresh_policy.disable_periodic_reconcile
            && self.base_delta_max_segments == refresh_policy.base_delta_max_segments
            && self.base_delta_max_delete_segments == refresh_policy.base_delta_max_delete_segments
            && self.base_delta_max_bytes_ratio == refresh_policy.base_delta_max_bytes_ratio
            && self.base_head_cache_entries == refresh_policy.base_head_cache_entries
            && self.overlay_merge_min_delay
                == std::time::Duration::from_millis(refresh_policy.overlay_merge_min_delay_ms)
            && self.overlay_merge_retry_delay
                == std::time::Duration::from_millis(refresh_policy.overlay_merge_retry_delay_ms)
    }

    fn new(
        repo_id: String,
        build_config: BuildConfig,
        refresh_policy: RepoRefreshPolicy,
        notifier: Arc<dyn Fn(ServiceNotificationEvent) + Send + Sync>,
    ) -> Result<Self> {
        if !refresh_policy.base_delta_max_bytes_ratio.is_finite()
            || refresh_policy.base_delta_max_bytes_ratio < 0.0
        {
            return Err(AppError::Protocol(
                "base_delta_max_bytes_ratio must be a finite non-negative number".into(),
            ));
        }
        let dirty_catalog_path = dirty_catalog::dirty_catalog_path(&build_config.storage_root);
        let workspace_search_view = WorkspaceSearchView::open(build_config.clone())?;
        Ok(Self {
            overlay_repo_id: RepoId(repo_id.clone()),
            repo_id,
            build_config,
            workspace_search_view,
            base_snapshot_engine: Arc::new(Mutex::new(None)),
            cached_base_snapshot_reader: Mutex::new(None),
            base_snapshot_catalog: Mutex::new(None),
            worktree_observations: Mutex::new(observations::WorktreeObservations::default()),
            git_membership_cache: Mutex::new(Default::default()),
            workspace_overlay_engine: Mutex::new(None),
            dirty_catalog: Mutex::new(dirty_catalog::DirtyCatalog::load(&dirty_catalog_path)?),
            dirty_catalog_persist_pending: AtomicBool::new(false),
            overlay_write_lock: Mutex::new(()),
            workspace_discovery_lock: Mutex::new(()),
            #[cfg(test)]
            overlay_publication_failpoint: Mutex::new(None),
            disable_periodic_reconcile: refresh_policy.disable_periodic_reconcile,
            base_delta_max_segments: refresh_policy.base_delta_max_segments,
            base_delta_max_delete_segments: refresh_policy.base_delta_max_delete_segments,
            base_delta_max_bytes_ratio: refresh_policy.base_delta_max_bytes_ratio,
            base_head_cache_entries: refresh_policy.base_head_cache_entries,

            overlay_merge_min_delay: std::time::Duration::from_millis(
                refresh_policy.overlay_merge_min_delay_ms,
            ),
            overlay_merge_retry_delay: std::time::Duration::from_millis(
                refresh_policy.overlay_merge_retry_delay_ms,
            ),
            notifier,
            self_handle: OnceLock::new(),
            maintenance_worker: Arc::new((
                Mutex::new(MaintenanceWorkerState::default()),
                Condvar::new(),
            )),
            maintenance_handle: Mutex::new(None),
            persistence_handle: Mutex::new(None),
            watcher_handle: Mutex::new(None),
            state: Mutex::new(RepoState::default()),
            published_overlay_paths_cache: Mutex::new(DirtyPathSet::default()),
            workspace_event_buffer: Mutex::new(watch::WorkspaceEventBuffer::default()),
            workspace_watcher_active: AtomicBool::new(false),
            glob_cache: Mutex::new(GlobCacheState::default()),
            glob_cache_epoch: AtomicU64::new(0),
            active_searches: AtomicU64::new(0),
            artifact_gc_lock: RwLock::new(()),
            next_background_task_id: AtomicU64::new(0),
            workspace_probe_pending: AtomicBool::new(false),
            workspace_progress: Mutex::new(crate::daemon::protocol::WorkspaceProgress {
                observed_revision: 1,
                ..Default::default()
            }),
            task_handle: Mutex::new(None),
            tasks: Mutex::new(HashMap::new()),
            shutting_down: AtomicBool::new(false),
        })
    }

    fn install_self_handle(&self, handle: Weak<RepoRuntime>) {
        let _ = self.self_handle.set(handle);
    }
}
