use std::path::{Path, PathBuf};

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

/// Resolves a workspace for one request.
pub(super) fn resolve_repo_config(
    repo_path: PathBuf,
    storage_root: Option<PathBuf>,
    config: RepoConfig,
) -> Result<ResolvedRepoConfig> {
    let input = normalize_workspace_input(&repo_path)?;
    let root = resolve_workspace_root(&input, config.git_mode)?;
    assemble_resolved(root, storage_root, config)
}

/// Canonicalizes and validates the input before it names anything, so a deleted directory
/// reports the same error on every request instead of a stale root.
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

/// Widens an already normalized directory to its worktree root. `input` must be canonical.
///
/// `git rev-parse --show-toplevel` answers "the nearest ancestor that holds a `.git`", which is
/// a walk of `stat` calls rather than a question that needs a process. `located_workspace` in
/// the client already relies on that equality to find the daemon's state file, so resolving it
/// here the same way keeps the two answers from disagreeing, and takes a fork/exec off the
/// first open of every daemon — `~10 ms` on macOS.
fn resolve_workspace_root(input: &Path, git_mode: GitMode) -> Result<PathBuf> {
    if git_mode == GitMode::Filesystem {
        return Ok(input.to_path_buf());
    }
    if input.join("HEAD").is_file()
        && input.join("objects").is_dir()
        && crate::process::command("git")
            .arg("-C")
            .arg(input)
            .args(["rev-parse", "--is-bare-repository"])
            .output()
            .is_ok_and(|output| output.status.success() && output.stdout.starts_with(b"true"))
    {
        return Err(AppError::Protocol(
            "a bare Git repository has no workspace files".into(),
        ));
    }
    Ok(input
        .ancestors()
        .find(|ancestor| ancestor.join(".git").exists())
        .map_or_else(|| input.to_path_buf(), Path::to_path_buf))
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

    use super::{resolve_repo_config, RepoConfig};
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
    fn a_nested_directory_resolves_to_the_nearest_worktree_root() {
        let dir = unique_dir("nested-root");
        let root = dir.join("repo");
        let nested = root.join("crates").join("inner").join("src");
        fs::create_dir_all(root.join(".git")).expect("fake worktree");
        fs::create_dir_all(&nested).expect("nested dir");

        let resolved = resolve_repo_config(nested, None, config(GitMode::Auto))
            .expect("resolve nested directory");

        assert_eq!(
            resolved.workspace.root,
            fs::canonicalize(&root).expect("canonical")
        );
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_directory_without_a_worktree_root_is_its_own_root() {
        let dir = unique_dir("no-root");
        let plain = dir.join("plain");
        fs::create_dir_all(&plain).expect("plain dir");

        let resolved = resolve_repo_config(plain.clone(), None, config(GitMode::Auto))
            .expect("resolve plain directory");

        assert_eq!(
            resolved.workspace.root,
            fs::canonicalize(&plain).expect("canonical")
        );
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn head_and_objects_are_valid_worktree_entries() {
        let dir = tempfile::tempdir().unwrap();
        assert!(crate::process::command("git")
            .arg("init")
            .arg(dir.path())
            .output()
            .unwrap()
            .status
            .success());
        fs::write(dir.path().join("HEAD"), "file in the worktree").unwrap();
        fs::create_dir(dir.path().join("objects")).unwrap();
        let resolved = resolve_repo_config(dir.path().into(), None, config(GitMode::Auto)).unwrap();
        assert_eq!(
            resolved.workspace.root,
            fs::canonicalize(dir.path()).unwrap()
        );
    }

    #[test]
    fn a_bare_repository_is_rejected() {
        let dir = unique_dir("bare");
        assert!(crate::process::command("git")
            .args(["init", "--bare"])
            .arg(&dir)
            .output()
            .unwrap()
            .status
            .success());

        let error = resolve_repo_config(dir.clone(), None, config(GitMode::Auto))
            .expect_err("a bare repository has no workspace files");

        assert!(error.to_string().contains("bare Git repository"));
        fs::remove_dir_all(dir).ok();
    }
}
