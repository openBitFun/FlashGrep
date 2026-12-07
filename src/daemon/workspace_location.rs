use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex,
    },
};

use crate::{
    config::{BuildConfig, CorpusMode, GitMode, TokenizerMode},
    error::{AppError, Result},
    path_utils::{normalize_existing_path, normalize_path_from_cwd},
};

use super::protocol::{CorpusModeConfig, RepoConfig, TokenizerModeConfig};

/// A workspace exists independently of a VCS. Git discovery can widen an
/// input subdirectory to its worktree root, but a HEAD is not a prerequisite.
#[derive(Debug, Clone)]
pub(super) struct WorkspaceLocation {
    pub(super) root: PathBuf,
}

#[derive(Debug, Clone)]
pub(super) struct ResolvedRepoConfig {
    pub(super) build_config: BuildConfig,
    pub(super) workspace: WorkspaceLocation,
}

impl ResolvedRepoConfig {
    pub(super) fn repo_id(&self) -> String {
        self.workspace.root.to_string_lossy().into_owned()
    }
}

/// Resolves a workspace for one request, uncached. One-shot clients use this; the daemon
/// uses [`WorkspaceDiscovery`], which remembers the answer per input path.
pub(super) fn resolve_repo_config(
    repo_path: PathBuf,
    storage_root: Option<PathBuf>,
    config: RepoConfig,
) -> Result<ResolvedRepoConfig> {
    let input = normalize_workspace_input(&repo_path)?;
    let root = resolve_workspace_root(&input, config.git_mode)?;
    assemble_resolved(root, storage_root, config)
}

/// Workspace roots per input path, for the lifetime of the daemon.
///
/// Resolving a root spawns `git rev-parse --show-toplevel`, which costs a fork/exec —
/// `~10 ms` on macOS, measured — for an answer that only changes when a worktree is
/// created above the directory or the directory itself moves. Every `open_repo` paid it
/// again: the bridge resolves a root to find the daemon's state file, then the daemon
/// resolves it for the open the bridge asks for, then again for the open the client
/// forwards. The daemon remembers the first answer instead.
///
/// The cache is deliberately not invalidated. A directory that becomes a Git worktree
/// after it was opened keeps its old root until a new daemon resolves it; the alternative
/// is expiring entries and paying the spawn again at unpredictable intervals.
#[derive(Debug, Default)]
pub(super) struct WorkspaceDiscovery {
    roots: Mutex<HashMap<(PathBuf, GitMode), PathBuf>>,
    discoveries: AtomicU64,
}

impl WorkspaceDiscovery {
    pub(super) fn resolve(
        &self,
        repo_path: PathBuf,
        storage_root: Option<PathBuf>,
        config: RepoConfig,
    ) -> Result<ResolvedRepoConfig> {
        let input = normalize_workspace_input(&repo_path)?;
        let root = self.root_of(input, config.git_mode)?;
        assemble_resolved(root, storage_root, config)
    }

    fn root_of(&self, input: PathBuf, git_mode: GitMode) -> Result<PathBuf> {
        let key = (input, git_mode);
        if let Some(root) = self.lock().get(&key) {
            return Ok(root.clone());
        }
        let root = resolve_workspace_root(&key.0, git_mode)?;
        self.discoveries.fetch_add(1, Ordering::Relaxed);
        // Two requests for a path that is not cached yet can both discover it. The answer
        // is a pure function of the path, so the loser just stores the same root.
        self.lock().insert(key, root.clone());
        Ok(root)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<(PathBuf, GitMode), PathBuf>> {
        // A poisoned mutex here only means another request panicked after a pure lookup.
        self.roots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    #[cfg(test)]
    fn discoveries(&self) -> u64 {
        self.discoveries.load(Ordering::Relaxed)
    }
}

/// Canonicalizes and validates the input before anything cached is keyed on it, so a
/// deleted directory reports the same error on every request instead of a stale root.
pub(super) fn normalize_workspace_input(input_path: &Path) -> Result<PathBuf> {
    let input = normalize_existing_path(input_path)?;
    if !input.is_dir() {
        return Err(AppError::Protocol(format!(
            "workspace must be a directory: {}",
            input.display()
        )));
    }
    Ok(input)
}

fn assemble_resolved(
    root: PathBuf,
    storage_root: Option<PathBuf>,
    config: RepoConfig,
) -> Result<ResolvedRepoConfig> {
    let storage_root = match storage_root {
        Some(storage_root) => normalize_path_from_cwd(&storage_root)?,
        None => root.join(".flashgrep-index-engine"),
    };
    Ok(ResolvedRepoConfig {
        build_config: BuildConfig {
            git_mode: config.git_mode,
            repo_path: root.clone(),
            storage_root,
            tokenizer: tokenizer_mode(config.tokenizer),
            corpus_mode: corpus_mode(config.corpus_mode),
            include_hidden: config.include_hidden,
            max_file_size: config.max_file_size,
            min_sparse_len: config.min_sparse_len,
            max_sparse_len: config.max_sparse_len,
        },
        workspace: WorkspaceLocation { root },
    })
}

/// The only step that needs Git: widens an already normalized directory to its worktree
/// root. `input` must be canonical.
fn resolve_workspace_root(input: &Path, git_mode: GitMode) -> Result<PathBuf> {
    if git_mode == GitMode::Filesystem {
        return Ok(input.to_path_buf());
    }
    // A bare repository is Git's object database, not a source worktree.
    // Keep rejecting that accidental target without requiring Git for
    // ordinary directories or repositories that have not made a commit.
    if input.join("HEAD").is_file() && input.join("objects").is_dir() {
        let bare = crate::process::command("git")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .arg("-C")
            .arg(input)
            .args(["rev-parse", "--is-bare-repository"])
            .output();
        if bare.is_ok_and(|output| output.status.success() && output.stdout.starts_with(b"true")) {
            return Err(AppError::Protocol(
                "a bare Git repository has no workspace files".into(),
            ));
        }
    }
    let git = crate::process::command("git")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .arg("-C")
        .arg(input)
        .args(["rev-parse", "--show-toplevel"])
        .output();
    match git {
        Ok(output) if output.status.success() => {
            // Trim only Git's line terminator, preserving spaces in paths.
            let path = String::from_utf8(output.stdout)
                .map_err(|_| AppError::Protocol("Git worktree path is not UTF-8".into()))?;
            Ok(std::fs::canonicalize(path.trim_end_matches(['\r', '\n']))?)
        }
        _ => Ok(input.to_path_buf()),
    }
}

fn tokenizer_mode(value: TokenizerModeConfig) -> TokenizerMode {
    match value {
        TokenizerModeConfig::Trigram => TokenizerMode::Trigram,
        TokenizerModeConfig::SparseNgram => TokenizerMode::SparseNgram,
    }
}

fn corpus_mode(value: CorpusModeConfig) -> CorpusMode {
    match value {
        CorpusModeConfig::RespectIgnore => CorpusMode::RespectIgnore,
        CorpusModeConfig::NoIgnore => CorpusMode::NoIgnore,
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::{resolve_repo_config, RepoConfig, WorkspaceDiscovery};
    use crate::config::GitMode;
    use crate::daemon::protocol::{CorpusModeConfig, TokenizerModeConfig};

    fn config(git_mode: GitMode) -> RepoConfig {
        RepoConfig {
            git_mode,
            tokenizer: TokenizerModeConfig::SparseNgram,
            corpus_mode: CorpusModeConfig::RespectIgnore,
            include_hidden: false,
            max_file_size: 0,
            min_sparse_len: 0,
            max_sparse_len: 0,
        }
    }

    fn unique_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "flashgrep-discovery-{}-{}-{}",
            name,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_nanos())
                .unwrap_or_default()
        ));
        fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    #[test]
    fn a_repeated_open_reuses_the_discovered_root() {
        let dir = unique_dir("repeat");
        let discovery = WorkspaceDiscovery::default();

        let first = discovery
            .resolve(dir.clone(), None, config(GitMode::Auto))
            .expect("first resolve");
        let second = discovery
            .resolve(dir.clone(), None, config(GitMode::Auto))
            .expect("second resolve");

        assert_eq!(first.workspace.root, second.workspace.root);
        assert_eq!(
            discovery.discoveries(),
            1,
            "the daemon must spawn Git once per input path, not once per open"
        );
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn the_cache_is_keyed_by_input_path_and_git_mode() {
        let dir = unique_dir("keyed");
        let nested = dir.join("nested");
        fs::create_dir_all(&nested).expect("nested dir");
        let discovery = WorkspaceDiscovery::default();

        discovery
            .resolve(dir.clone(), None, config(GitMode::Auto))
            .expect("resolve parent");
        discovery
            .resolve(nested.clone(), None, config(GitMode::Auto))
            .expect("resolve nested");
        discovery
            .resolve(dir.clone(), None, config(GitMode::Filesystem))
            .expect("resolve filesystem mode");

        assert_eq!(
            discovery.discoveries(),
            3,
            "input path and git mode are both part of the key, so all three requests miss"
        );
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn an_uncached_resolve_does_not_consult_the_cache() {
        let dir = unique_dir("uncached");

        let one_shot = resolve_repo_config(dir.clone(), None, config(GitMode::Auto))
            .expect("one-shot resolve");
        let cached = WorkspaceDiscovery::default()
            .resolve(dir.clone(), None, config(GitMode::Auto))
            .expect("cached resolve");

        assert_eq!(one_shot.workspace.root, cached.workspace.root);
        fs::remove_dir_all(dir).ok();
    }
}
