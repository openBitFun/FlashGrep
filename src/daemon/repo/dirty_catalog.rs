use std::{
    collections::{BTreeMap, HashSet},
    fs,
    io::{ErrorKind, Read},
    path::{Path, PathBuf},
    thread,
    time::Duration,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};

use crate::{error::Result, fs_atomic::replace_file, worktree_diff::DirtyPathKind};

use super::{DirtyPathSet, DirtyStats, RepoRuntime};

const DIRTY_CATALOG_VERSION: u32 = 4;
const LEGACY_DIRTY_CATALOG_VERSION: u32 = 1;
const DIRTY_CATALOG_PERSIST_RETRY_ATTEMPTS: usize = 20;
const DIRTY_CATALOG_PERSIST_RETRY_DELAY_MS: u64 = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum DirtyCatalogState {
    Dirty,
    Building,
    ReadyOverlay,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct ObservedFileVersion {
    exists: bool,
    size: Option<u64>,
    modified_at_nanos: Option<u64>,
    #[serde(default)]
    identity: Option<super::observations::FileStamp>,
    #[serde(default)]
    content_crc: Option<u32>,
}

#[derive(Debug, Clone)]
pub(super) struct DirtyCatalogEntry {
    pub(super) kind: DirtyPathKind,
    pub(super) observed_version: ObservedFileVersion,
    pub(super) state: DirtyCatalogState,
    pub(super) last_attempt_at: Option<SystemTime>,
}

#[derive(Debug, Clone, Default)]
pub(super) struct DirtyCatalog {
    entries: BTreeMap<String, DirtyCatalogEntry>,
    generation: u64,
    stats: DirtyStats,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DirtyCatalogFile {
    version: u32,
    entries: Vec<DirtyCatalogFileEntryWire>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LegacyDirtyCatalogFileEntry {
    path: String,
    kind: String,
    observed_version: ObservedFileVersion,
    state: DirtyCatalogState,
    last_attempt_at_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CompactDirtyCatalogFileEntry(
    String,
    String,
    bool,
    Option<u64>,
    Option<u64>,
    DirtyCatalogState,
    Option<u64>,
    #[serde(default)] Option<super::observations::FileStamp>,
    #[serde(default)] Option<u32>,
);

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
enum DirtyCatalogFileEntryWire {
    Compact(CompactDirtyCatalogFileEntry),
    Legacy(LegacyDirtyCatalogFileEntry),
}

impl DirtyCatalog {
    pub(super) fn load(path: &Path) -> Result<Self> {
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(error.into()),
        };
        let parsed = match serde_json::from_slice::<DirtyCatalogFile>(&bytes) {
            Ok(parsed) => parsed,
            Err(_) => {
                quarantine_corrupt_catalog(path)?;
                return Ok(Self::default());
            }
        };
        if !matches!(
            parsed.version,
            DIRTY_CATALOG_VERSION | 3 | 2 | LEGACY_DIRTY_CATALOG_VERSION
        ) {
            quarantine_corrupt_catalog(path)?;
            return Ok(Self::default());
        }

        let mut entries = BTreeMap::new();
        for entry in parsed.entries {
            let (path, kind_value, observed_version, state, last_attempt_at_ms) = match entry {
                DirtyCatalogFileEntryWire::Compact(CompactDirtyCatalogFileEntry(
                    path,
                    kind,
                    exists,
                    size,
                    modified_at_nanos,
                    state,
                    last_attempt_at_ms,
                    identity,
                    content_crc,
                )) => (
                    path,
                    kind,
                    ObservedFileVersion {
                        exists,
                        size,
                        modified_at_nanos,
                        identity,
                        content_crc,
                    },
                    state,
                    last_attempt_at_ms,
                ),
                DirtyCatalogFileEntryWire::Legacy(LegacyDirtyCatalogFileEntry {
                    path,
                    kind,
                    observed_version,
                    state,
                    last_attempt_at_ms,
                }) => (path, kind, observed_version, state, last_attempt_at_ms),
            };
            let Some(kind) = dirty_kind_from_str(&kind_value) else {
                continue;
            };
            entries.insert(
                path,
                DirtyCatalogEntry {
                    kind,
                    observed_version,
                    state,
                    last_attempt_at: last_attempt_at_ms
                        .map(|millis| UNIX_EPOCH + std::time::Duration::from_millis(millis)),
                },
            );
        }
        let stats = dirty_stats_from_entries(entries.values());
        Ok(Self {
            entries,
            generation: 0,
            stats,
        })
    }

    pub(super) fn persist(&self, path: &Path) -> Result<()> {
        let Some(parent) = path.parent() else {
            return Ok(());
        };
        let encoded = serde_json::to_vec(&DirtyCatalogFile {
            version: DIRTY_CATALOG_VERSION,
            entries: self
                .entries
                .iter()
                .map(|(path, entry)| {
                    DirtyCatalogFileEntryWire::Compact(CompactDirtyCatalogFileEntry(
                        path.clone(),
                        dirty_kind_to_str(entry.kind).to_string(),
                        entry.observed_version.exists,
                        entry.observed_version.size,
                        entry.observed_version.modified_at_nanos,
                        entry.state,
                        entry.last_attempt_at.and_then(system_time_millis),
                        entry.observed_version.identity,
                        entry.observed_version.content_crc,
                    ))
                })
                .collect(),
        })
        .map_err(|error| {
            crate::error::AppError::InvalidIndex(format!(
                "failed to encode dirty catalog at {}: {error}",
                path.display()
            ))
        })?;
        let tmp_path = path.with_extension("tmp");
        let started_at = Instant::now();
        persist_dirty_catalog_bytes_with_retry(parent, path, &tmp_path, &encoded)?;
        eprintln!(
            "flashgrep[overlay-metrics][info] stage=persist_catalog elapsed_ms={} bytes={} entries={}",
            started_at.elapsed().as_millis(),
            encoded.len(),
            self.entries.len()
        );
        Ok(())
    }

    pub(super) fn recover_startup(&mut self) {
        for entry in self.entries.values_mut() {
            if matches!(
                entry.state,
                DirtyCatalogState::Building | DirtyCatalogState::Failed
            ) {
                entry.state = DirtyCatalogState::Dirty;
            }
        }
    }

    pub(super) fn reconcile_with_dirty_set(&mut self, dirty: &DirtyPathSet) -> Result<u64> {
        let active_paths = dirty.all_paths();
        let entries_before = self.entries.len();
        self.entries
            .retain(|path, _| active_paths.contains(path.as_str()));
        let mut changed = self.entries.len() != entries_before;

        for (path, kind) in dirty.iter_paths() {
            let previous = self.entries.get(&path).map(|entry| &entry.observed_version);
            let (observed_version, stable_stamp) = observe_file_version(&path, previous)?;
            match self.entries.get_mut(&path) {
                Some(entry)
                    if entry.kind == kind
                        && entry.state == DirtyCatalogState::ReadyOverlay
                        && entry.observed_version == observed_version =>
                {
                    // Once a content check confirms a racy stamp has aged out,
                    // later reconciliations can use just the stable identity.
                    if stable_stamp {
                        entry.observed_version.content_crc = None;
                    }
                }
                Some(entry) => {
                    entry.kind = kind;
                    entry.observed_version = observed_version;
                    entry.state = DirtyCatalogState::Dirty;
                    changed = true;
                }
                None => {
                    self.entries.insert(
                        path,
                        DirtyCatalogEntry {
                            kind,
                            observed_version,
                            state: DirtyCatalogState::Dirty,
                            last_attempt_at: None,
                        },
                    );
                    changed = true;
                }
            }
        }

        if changed {
            self.generation = self.generation.saturating_add(1);
            self.stats = dirty.stats();
        }
        Ok(self.generation)
    }

    pub(super) fn visible_dirty_paths(&self) -> DirtyPathSet {
        let mut dirty = DirtyPathSet::default();
        for (path, entry) in &self.entries {
            match entry.kind {
                DirtyPathKind::Modified => {
                    dirty.modified.insert(path.clone());
                }
                DirtyPathKind::Deleted => {
                    dirty.deleted.insert(path.clone());
                }
                DirtyPathKind::New => {
                    dirty.new.insert(path.clone());
                }
            }
        }
        dirty
    }

    pub(super) fn pending_dirty_paths(&self) -> DirtyPathSet {
        let mut dirty = DirtyPathSet::default();
        for (path, entry) in &self.entries {
            if entry.state != DirtyCatalogState::ReadyOverlay {
                match entry.kind {
                    DirtyPathKind::Modified => {
                        dirty.modified.insert(path.clone());
                    }
                    DirtyPathKind::Deleted => {
                        dirty.deleted.insert(path.clone());
                    }
                    DirtyPathKind::New => {
                        dirty.new.insert(path.clone());
                    }
                }
            }
        }
        dirty
    }

    pub(super) fn dirty_stats(&self) -> DirtyStats {
        self.stats
    }

    #[cfg(test)]
    pub(super) fn matches_ready_versions(&self, dirty: &DirtyPathSet) -> Result<bool> {
        if self.visible_dirty_paths() != *dirty {
            return Ok(false);
        }
        for (path, entry) in &self.entries {
            if entry.state != DirtyCatalogState::ReadyOverlay
                || entry.observed_version
                    != observe_file_version(path, Some(&entry.observed_version))?.0
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub(super) fn mark_building(&mut self, paths: &DirtyPathSet, generation: u64) {
        self.mark_paths(paths, DirtyCatalogState::Building, generation);
    }

    pub(super) fn mark_ready(&mut self, paths: &DirtyPathSet, generation: u64) {
        self.mark_paths(paths, DirtyCatalogState::ReadyOverlay, generation);
    }

    pub(super) fn mark_failed(&mut self, paths: &DirtyPathSet, generation: u64) {
        self.mark_paths(paths, DirtyCatalogState::Failed, generation);
    }

    fn mark_paths(&mut self, paths: &DirtyPathSet, state: DirtyCatalogState, generation: u64) {
        if self.generation != generation {
            return;
        }
        let now = Some(SystemTime::now());
        for path in paths.all_paths() {
            let expected_kind = paths.kind_for_path(path);
            if let Some(entry) = self.entries.get_mut(path) {
                if expected_kind.is_some_and(|kind| kind == entry.kind) {
                    entry.state = state;
                    entry.last_attempt_at = now;
                }
            }
        }
    }
}

fn dirty_stats_from_entries<'a>(
    entries: impl IntoIterator<Item = &'a DirtyCatalogEntry>,
) -> DirtyStats {
    let mut stats = DirtyStats::default();
    for entry in entries {
        match entry.kind {
            DirtyPathKind::Modified => stats.modified += 1,
            DirtyPathKind::Deleted => stats.deleted += 1,
            DirtyPathKind::New => stats.new += 1,
        }
    }
    stats
}

fn persist_dirty_catalog_bytes_with_retry(
    parent: &Path,
    path: &Path,
    tmp_path: &Path,
    encoded: &[u8],
) -> Result<()> {
    for attempt in 0..DIRTY_CATALOG_PERSIST_RETRY_ATTEMPTS {
        match persist_dirty_catalog_bytes(parent, path, tmp_path, encoded) {
            Ok(()) => return Ok(()),
            Err(error) if is_retryable_dirty_catalog_persist_error(&error) => {
                if attempt + 1 == DIRTY_CATALOG_PERSIST_RETRY_ATTEMPTS {
                    return Err(error.into());
                }
                let _ = fs::remove_file(tmp_path);
                thread::sleep(Duration::from_millis(DIRTY_CATALOG_PERSIST_RETRY_DELAY_MS));
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

fn persist_dirty_catalog_bytes(
    parent: &Path,
    path: &Path,
    tmp_path: &Path,
    encoded: &[u8],
) -> std::io::Result<()> {
    fs::create_dir_all(parent)?;
    fs::write(tmp_path, encoded)?;
    replace_file(tmp_path, path)
}

fn is_retryable_dirty_catalog_persist_error(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        ErrorKind::PermissionDenied | ErrorKind::NotFound | ErrorKind::AlreadyExists
    ) || error.raw_os_error() == Some(5)
        || error.raw_os_error() == Some(32)
}

pub(super) fn dirty_catalog_path(storage_root: &Path) -> PathBuf {
    storage_root.join("dirty-catalog.json")
}

impl RepoRuntime {
    pub(super) fn recover_dirty_catalog_for_startup(&self) -> Result<()> {
        let path = dirty_catalog_path(&self.build_config.storage_root);
        let mut catalog = match self.dirty_catalog.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        catalog.recover_startup();
        catalog.persist(&path)
    }

    pub(super) fn reconcile_dirty_catalog(&self, dirty: &DirtyPathSet) -> Result<u64> {
        let mut catalog = match self.dirty_catalog.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        catalog.reconcile_with_dirty_set(dirty)
    }

    pub(super) fn invalidate_observed_dirty_paths(&self, paths: &DirtyPathSet) {
        let mut catalog = self
            .dirty_catalog
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut changed = false;
        for path in paths.all_paths() {
            if let Some(entry) = catalog.entries.get_mut(path) {
                if entry.state == DirtyCatalogState::ReadyOverlay {
                    entry.state = DirtyCatalogState::Dirty;
                    changed = true;
                }
            }
        }
        if changed {
            catalog.generation = catalog.generation.saturating_add(1);
        }
    }

    pub(super) fn persist_dirty_catalog(&self) -> Result<()> {
        let path = dirty_catalog_path(&self.build_config.storage_root);
        let catalog = match self.dirty_catalog.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let result = catalog.persist(&path);
        self.dirty_catalog_persist_pending
            .store(result.is_err(), std::sync::atomic::Ordering::Release);
        result
    }

    pub(super) fn mark_dirty_catalog_building(&self, paths: &DirtyPathSet, generation: u64) {
        let mut catalog = match self.dirty_catalog.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        catalog.mark_building(paths, generation);
        // The previous durable catalog remains the recovery baseline. Keeping the building
        // transition in memory avoids a full-catalog write on every success; startup filesystem
        // reconciliation rediscovers any newer worktree state after a crash.
    }

    pub(super) fn mark_dirty_catalog_ready_in_memory(&self, paths: &DirtyPathSet, generation: u64) {
        let mut catalog = match self.dirty_catalog.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        catalog.mark_ready(paths, generation);
    }

    pub(super) fn mark_dirty_catalog_failed(
        &self,
        paths: &DirtyPathSet,
        generation: u64,
    ) -> Result<()> {
        self.update_dirty_catalog_state(paths, DirtyCatalogState::Failed, generation)
    }

    pub(super) fn dirty_catalog_visible_paths(&self) -> DirtyPathSet {
        let catalog = match self.dirty_catalog.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        catalog.visible_dirty_paths()
    }

    pub(super) fn dirty_catalog_stats(&self) -> DirtyStats {
        let catalog = match self.dirty_catalog.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        catalog.dirty_stats()
    }

    pub(super) fn dirty_catalog_pending_paths(&self) -> DirtyPathSet {
        let catalog = match self.dirty_catalog.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        catalog.pending_dirty_paths()
    }

    pub(super) fn dirty_catalog_generation(&self) -> u64 {
        let catalog = match self.dirty_catalog.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        catalog.generation
    }

    fn update_dirty_catalog_state(
        &self,
        paths: &DirtyPathSet,
        state: DirtyCatalogState,
        generation: u64,
    ) -> Result<()> {
        let path = dirty_catalog_path(&self.build_config.storage_root);
        let mut catalog = match self.dirty_catalog.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        match state {
            DirtyCatalogState::Building => catalog.mark_building(paths, generation),
            DirtyCatalogState::ReadyOverlay => catalog.mark_ready(paths, generation),
            DirtyCatalogState::Failed => catalog.mark_failed(paths, generation),
            DirtyCatalogState::Dirty => {}
        }
        catalog.persist(&path)
    }
}

fn quarantine_corrupt_catalog(path: &Path) -> Result<()> {
    let suffix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    let quarantine = path.with_extension(format!("corrupt-{suffix}.json"));
    match fs::rename(path, quarantine) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn dirty_kind_to_str(kind: DirtyPathKind) -> &'static str {
    match kind {
        DirtyPathKind::Modified => "modified",
        DirtyPathKind::Deleted => "deleted",
        DirtyPathKind::New => "new",
    }
}

fn dirty_kind_from_str(value: &str) -> Option<DirtyPathKind> {
    match value {
        "modified" => Some(DirtyPathKind::Modified),
        "deleted" => Some(DirtyPathKind::Deleted),
        "new" => Some(DirtyPathKind::New),
        _ => None,
    }
}

fn observe_file_version(
    path: &str,
    previous: Option<&ObservedFileVersion>,
) -> Result<(ObservedFileVersion, bool)> {
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            return Ok((
                ObservedFileVersion {
                    exists: false,
                    size: None,
                    modified_at_nanos: None,
                    identity: None,
                    content_crc: None,
                },
                false,
            ));
        }
        Err(error) => return Err(error.into()),
    };
    let identity = super::observations::FileStamp::from_metadata(&metadata);
    let stable = identity.is_some_and(|stamp| stamp.can_cache_at(SystemTime::now()));
    let verify_previous =
        previous.is_some_and(|v| v.identity == identity && v.content_crc.is_some());
    let content_crc = if metadata.is_file() && (!stable || verify_previous) {
        let mut file = fs::File::open(path)?;
        let mut crc = crc32fast::Hasher::new();
        let mut buffer = [0; 16 * 1024];
        loop {
            let len = file.read(&mut buffer)?;
            if len == 0 {
                break;
            }
            crc.update(&buffer[..len]);
        }
        Some(crc.finalize())
    } else {
        None
    };
    Ok((
        ObservedFileVersion {
            exists: true,
            identity,
            size: Some(metadata.len()),
            modified_at_nanos: metadata
                .modified()
                .ok()
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map(|duration| duration.as_nanos().try_into().unwrap_or(u64::MAX)),
            content_crc,
        },
        stable,
    ))
}

fn system_time_millis(time: SystemTime) -> Option<u64> {
    time.duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|duration| duration.as_millis().try_into().ok())
}

trait DirtyPathSetExt {
    fn all_paths(&self) -> HashSet<&str>;
    fn iter_paths(&self) -> Vec<(String, DirtyPathKind)>;
}

impl DirtyPathSetExt for DirtyPathSet {
    fn all_paths(&self) -> HashSet<&str> {
        self.modified
            .iter()
            .chain(self.deleted.iter())
            .chain(self.new.iter())
            .map(String::as_str)
            .collect()
    }

    fn iter_paths(&self) -> Vec<(String, DirtyPathKind)> {
        self.modified
            .iter()
            .map(|path| (path.clone(), DirtyPathKind::Modified))
            .chain(
                self.deleted
                    .iter()
                    .map(|path| (path.clone(), DirtyPathKind::Deleted)),
            )
            .chain(
                self.new
                    .iter()
                    .map(|path| (path.clone(), DirtyPathKind::New)),
            )
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, thread, time::Duration};

    use tempfile::tempdir;

    use super::*;

    #[test]
    fn ready_catalog_versions_short_circuit_only_while_files_are_unchanged() {
        let temp = tempdir().expect("temp dir");
        let path = temp.path().join("tracked.rs");
        fs::write(&path, "const VALUE: &str = \"ONE\";\n").expect("write file");
        let path = path.to_string_lossy().into_owned();
        let dirty = DirtyPathSet {
            modified: HashSet::from([path.clone()]),
            ..DirtyPathSet::default()
        };
        let mut catalog = DirtyCatalog::default();
        catalog
            .reconcile_with_dirty_set(&dirty)
            .expect("reconcile catalog");
        let stats = catalog.dirty_stats();
        assert_eq!((stats.modified, stats.deleted, stats.new), (1, 0, 0));
        catalog.mark_ready(&dirty, catalog.generation);
        assert!(catalog
            .matches_ready_versions(&dirty)
            .expect("validate unchanged file"));

        thread::sleep(Duration::from_millis(2));
        fs::write(&path, "const VALUE: &str = \"TWO-TWO\";\n").expect("rewrite file");
        assert!(!catalog
            .matches_ready_versions(&dirty)
            .expect("validate changed file"));
    }

    #[test]
    fn restored_mtime_invalidates_ready_overlay_and_legacy_catalog_versions() {
        let temp = tempdir().unwrap();
        let file = temp.path().join("file.txt");
        fs::write(&file, "before\n").unwrap();
        let modified = fs::metadata(&file).unwrap().modified().unwrap();
        let dirty = DirtyPathSet {
            modified: HashSet::from([file.to_string_lossy().into_owned()]),
            ..DirtyPathSet::default()
        };
        let mut catalog = DirtyCatalog::default();
        catalog.reconcile_with_dirty_set(&dirty).unwrap();
        catalog.mark_ready(&dirty, catalog.generation);
        let stored = temp.path().join("catalog.json");
        catalog.persist(&stored).unwrap();
        let mut wire: serde_json::Value =
            serde_json::from_slice(&fs::read(&stored).unwrap()).unwrap();
        wire["version"] = 2.into();
        wire["entries"][0].as_array_mut().unwrap().truncate(7);
        fs::write(&stored, serde_json::to_vec(&wire).unwrap()).unwrap();
        let legacy = DirtyCatalog::load(&stored).unwrap();
        assert_eq!(legacy.entries.len(), 1);
        assert!(!legacy.matches_ready_versions(&dirty).unwrap());
        fs::write(&file, "after!\n").unwrap();
        fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(modified))
            .unwrap();
        assert!(!catalog.matches_ready_versions(&dirty).unwrap());
        let generation = catalog.generation;
        assert!(catalog.reconcile_with_dirty_set(&dirty).unwrap() > generation);
        assert!(!catalog.matches_ready_versions(&dirty).unwrap());
    }

    #[test]
    fn persisted_catalog_is_compact_and_round_trips() {
        let temp = tempdir().expect("temp dir");
        let path = temp.path().join("tracked.rs");
        fs::write(&path, "const VALUE: &str = \"ONE\";\n").expect("write file");
        let path = path.to_string_lossy().into_owned();
        let dirty = DirtyPathSet {
            modified: HashSet::from([path]),
            ..DirtyPathSet::default()
        };
        let mut catalog = DirtyCatalog::default();
        catalog
            .reconcile_with_dirty_set(&dirty)
            .expect("reconcile catalog");
        let catalog_path = temp.path().join("dirty-catalog.json");
        catalog.persist(&catalog_path).expect("persist catalog");
        let encoded = fs::read_to_string(&catalog_path).expect("read catalog");
        assert!(!encoded.contains('\n'));
        let loaded = DirtyCatalog::load(&catalog_path).expect("load catalog");
        assert_eq!(loaded.entries.len(), 1);
        let stats = loaded.dirty_stats();
        assert_eq!((stats.modified, stats.deleted, stats.new), (1, 0, 0));
    }
}
