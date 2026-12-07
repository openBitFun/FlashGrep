use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
};

use crate::index_engine::reader::IndexSnapshotReader;

/// Reuses a materialized overlay snapshot when a query resolves to the same base
/// publication and the same overlay content as the previous one.
///
/// Publishing an overlay clears `workspace-overlay` and writes the dirty documents
/// again, so an unchanged dirty set rewrites byte-identical segments on every query.
/// The stamp covers the documents and delete keys the overlay would publish, so a hit
/// skips the clear and the rebuild without changing what a query sees: the state says
/// what the content is, and the stamp is derived from it.
///
/// The cache is keyed by index root because a `WorkspaceIndex` is opened per query on
/// some paths (`SearchEngine`), so a per-instance cache would never be reused.
pub(super) struct OverlayCache {
    entries: Mutex<HashMap<PathBuf, CachedOverlay>>,
}

struct CachedOverlay {
    base_manifest_id: String,
    stamp: u64,
    overlay: IndexSnapshotReader,
}

impl OverlayCache {
    pub(super) fn global() -> &'static Self {
        static CACHE: OnceLock<OverlayCache> = OnceLock::new();
        CACHE.get_or_init(|| OverlayCache {
            entries: Mutex::new(HashMap::new()),
        })
    }

    /// The overlay the same base publication and stamp produced, if one is cached.
    pub(super) fn lookup(
        &self,
        index_root: &Path,
        base_manifest_id: &str,
        stamp: u64,
    ) -> Option<IndexSnapshotReader> {
        let entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        entries
            .get(index_root)
            .filter(|cached| cached.base_manifest_id == base_manifest_id && cached.stamp == stamp)
            .map(|cached| cached.overlay.clone())
    }

    pub(super) fn store(
        &self,
        index_root: &Path,
        base_manifest_id: &str,
        stamp: u64,
        overlay: IndexSnapshotReader,
    ) {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        entries.insert(
            index_root.to_path_buf(),
            CachedOverlay {
                base_manifest_id: base_manifest_id.to_owned(),
                stamp,
                overlay,
            },
        );
    }
}
