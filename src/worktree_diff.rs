use std::{
    collections::{HashMap, HashSet},
    fs,
    path::Path,
};

use crate::{
    config::BuildConfig, error::Result, files::scan_repository,
    index_engine::reader::SnapshotPathCatalog,
};

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct IndexWorktreeDiff {
    pub modified_files: Vec<String>,
    pub deleted_files: Vec<String>,
    pub new_files: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DirtyPathKind {
    Modified,
    Deleted,
    New,
}

impl IndexWorktreeDiff {
    pub fn is_empty(&self) -> bool {
        self.modified_files.is_empty() && self.deleted_files.is_empty() && self.new_files.is_empty()
    }

    pub fn dirty_paths(&self) -> HashSet<&str> {
        self.modified_files
            .iter()
            .chain(self.deleted_files.iter())
            .chain(self.new_files.iter())
            .map(String::as_str)
            .collect()
    }
}

/// Diffs the worktree against the paths a snapshot committed.
///
/// A file copy can preserve both length and mtime. Reconciliation checks the
/// content hash recorded by the snapshot, including for equal-length files.
pub(crate) fn diff_against_snapshot_catalog(
    build_config: &BuildConfig,
    catalog: &SnapshotPathCatalog,
) -> Result<IndexWorktreeDiff> {
    let scanned = scan_repository(build_config)?;
    let mut current = HashMap::with_capacity(scanned.len());
    for file in scanned {
        current.insert(file.path.to_string_lossy().into_owned(), file.size);
    }

    let mut modified_files = Vec::new();
    let mut deleted_files = Vec::new();
    let mut committed_paths = HashSet::with_capacity(catalog.len());
    for (logical_path, entry) in catalog.iter() {
        let path = build_config
            .repo_path
            .join(logical_path)
            .to_string_lossy()
            .into_owned();
        committed_paths.insert(path.clone());
        let Some(&size) = current.get(path.as_str()) else {
            deleted_files.push(path);
            continue;
        };
        match current_file_content_hash(Path::new(&path))? {
            Some(content_hash) if size == entry.size && content_hash == entry.content_hash => {}
            Some(_) => modified_files.push(path),
            // A file the corpus cannot hold any more is gone as far as the index is
            // concerned, which is also how the snapshot treats binary sources.
            None => deleted_files.push(path),
        }
    }

    let mut new_files = Vec::new();
    for path in current.keys() {
        if committed_paths.contains(path) {
            continue;
        }
        if current_file_content_hash(Path::new(path))?.is_some() {
            new_files.push(path.clone());
        }
    }
    modified_files.sort_unstable();
    deleted_files.sort_unstable();
    new_files.sort_unstable();

    Ok(IndexWorktreeDiff {
        modified_files,
        deleted_files,
        new_files,
    })
}

/// Content hash of a text file, or `None` when the file is binary.
///
/// This is the same hash a snapshot records, so a file whose stat moved can still be
/// reported as unchanged when only its metadata did.
fn current_file_content_hash(path: &Path) -> Result<Option<[u8; 32]>> {
    let bytes = fs::read(path)?;
    let probe_len = bytes.len().min(8 * 1024);
    if bytes[..probe_len].contains(&0) {
        return Ok(None);
    }
    let mut content_hash = [0u8; 32];
    let crc = crc32fast::hash(&bytes);
    content_hash[..4].copy_from_slice(&crc.to_le_bytes());
    Ok(Some(content_hash))
}
