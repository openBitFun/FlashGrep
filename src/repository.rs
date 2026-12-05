use std::{fs, io, path::Path};

use crate::{
    config::{BuildConfig, GitMode, QueryConfig},
    index_engine::{
        query::{QueryFilters, QueryRequest},
        reader::IndexSnapshotReader,
        RepoId, WorkspaceBaseSnapshotIndex,
    },
    AppError, LineMatch, Result,
};

/// An indexed view of a directory for in-process search.
///
/// Open the directory once and reuse the handle for repeated queries.
///
/// ```no_run
/// use flashgrep::Repository;
///
/// let repo = Repository::open(".")?;
/// for hit in repo.search(r"fn\s+main\b")? {
///     println!("{}:{}", hit.path, hit.line_number);
/// }
/// # Ok::<(), flashgrep::AppError>(())
/// ```
pub struct Repository {
    snapshot: IndexSnapshotReader,
}

impl Repository {
    /// Opens a directory and synchronously builds or reuses its filesystem index.
    ///
    /// The directory must be writable to store the cache in
    /// `.flashgrep-index-engine/embedded`. Normal ignore rules apply. Open the
    /// directory again to pick up additions, removals, and edits that change file
    /// size or modification time. Existing handles keep their original snapshot.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let repo_path = fs::canonicalize(path)?;
        if !repo_path.is_dir() {
            return Err(AppError::Io(io::Error::new(
                io::ErrorKind::NotADirectory,
                format!("{} is not a directory", repo_path.display()),
            )));
        }

        let repo_id = RepoId(repo_path.to_string_lossy().into_owned());
        let config = BuildConfig {
            storage_root: repo_path.join(".flashgrep-index-engine").join("embedded"),
            repo_path,
            git_mode: GitMode::Filesystem,
            ..BuildConfig::default()
        };
        let snapshot = WorkspaceBaseSnapshotIndex::build_and_open(&config, &repo_id)?;
        Ok(Self { snapshot })
    }

    /// Returns up to 10,000 matching lines for a case-sensitive regex.
    ///
    /// Each hit contains a path relative to the opened directory and a one-based
    /// line number. An empty vector indicates that no lines matched.
    pub fn search(&self, pattern: &str) -> Result<Vec<LineMatch>> {
        let config = QueryConfig {
            regex_pattern: pattern.to_owned(),
            ..QueryConfig::default()
        };
        let query = QueryRequest::from_config(&config, QueryFilters::default(), false);
        Ok(self.snapshot.search(&query)?.flattened_line_matches())
    }
}

#[cfg(test)]
mod tests {
    use super::Repository;

    #[test]
    fn regex_repetition_search_keeps_all_real_matches_as_candidates() {
        let temp = tempfile::tempdir().expect("temporary directory should be created");
        std::fs::write(temp.path().join("sample.txt"), "foooooobar\n")
            .expect("sample file should be written");
        let repository = Repository::open(temp.path()).expect("repository should open");

        let matches = repository
            .search("foo+bar")
            .expect("regular expression should search");
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].line_number, 1);
    }
}
