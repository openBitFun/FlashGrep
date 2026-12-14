use std::{
    fs::{self, File},
    io::{ErrorKind, Write},
};

use crate::config::{BuildConfig, GitMode};

/// Called after the index directory has been created and claimed for this workspace.
pub(crate) fn ensure_storage_root_ignored(config: &BuildConfig) -> std::io::Result<()> {
    if config.git_mode != GitMode::Auto || !config.repo_path.join(".git").exists() {
        return Ok(());
    }

    // Resolve any symlinked parents now that the directory exists. Only a strict
    // descendant can own this rule: "*" at the worktree root would hide all files.
    let index = fs::canonicalize(&config.storage_root)?;
    if index == config.repo_path || !index.starts_with(&config.repo_path) {
        return Ok(());
    }

    match File::create_new(index.join(".gitignore")) {
        Ok(mut file) => file.write_all(b"*\n"),
        Err(error) if error.kind() == ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skips_workspace_root_external_storage_and_filesystem_mode() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let repo = root.join("repo");
        fs::create_dir_all(repo.join(".git")).unwrap();
        let local = repo.join("index");
        fs::create_dir(&local).unwrap();
        for (storage_root, git_mode) in [
            (&repo, GitMode::Auto),
            (&root, GitMode::Auto),
            (&local, GitMode::Filesystem),
        ] {
            ensure_storage_root_ignored(&BuildConfig {
                repo_path: repo.clone(),
                storage_root: storage_root.clone(),
                git_mode,
                ..BuildConfig::default()
            })
            .unwrap();
            assert!(!storage_root.join(".gitignore").exists());
        }
    }
}
