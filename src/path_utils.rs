use std::path::{Path, PathBuf};

use crate::error::Result;

pub(crate) fn normalize_existing_path(path: &Path) -> Result<PathBuf> {
    let absolute = normalize_path_from_cwd(path)?;
    Ok(std::fs::canonicalize(&absolute).unwrap_or(absolute))
}

pub(crate) fn normalize_path_from_cwd(path: &Path) -> Result<PathBuf> {
    let current_dir = std::env::current_dir()?;
    Ok(normalize_path(path, &current_dir))
}

pub(crate) fn normalize_path(path: &Path, current_dir: &Path) -> PathBuf {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        current_dir.join(path)
    };
    let normalized = normalize_lexical_path(&joined);
    std::fs::canonicalize(&normalized).unwrap_or(normalized)
}

pub(crate) fn repo_relative_path(path: &Path, repo_root: &Path) -> String {
    let normalized_path = normalize_lexical_path(path);
    let normalized_root = normalize_lexical_path(repo_root);
    match normalized_path.strip_prefix(&normalized_root) {
        Ok(relative) => logical_path_string(relative),
        Err(_) => normalized_path.to_string_lossy().into_owned(),
    }
}

/// Git tree paths use forward slashes on every platform. Workspace paths
/// must produce the same document keys when files are edited or deleted.
pub(crate) fn logical_path_string(relative: &Path) -> String {
    let path = relative.to_string_lossy();
    #[cfg(windows)]
    {
        path.replace('\\', "/")
    }
    #[cfg(not(windows))]
    {
        path.into_owned()
    }
}

/// IndexEngine callers may supply native document keys. Include the native
/// separator as well as Git's separator when looking up descendants.
pub(crate) fn descendant_prefixes(path: &str) -> impl Iterator<Item = String> {
    let prefix = if path.is_empty() {
        String::new()
    } else {
        format!("{path}/")
    };
    let native = (cfg!(windows) && !path.is_empty()).then(|| format!("{path}\\"));
    std::iter::once(prefix).chain(native)
}

pub(crate) fn resolve_repo_path(repo_root: &Path, path: &str) -> PathBuf {
    let candidate = Path::new(path);
    if candidate.is_absolute() {
        return normalize_lexical_path(candidate);
    }
    normalize_lexical_path(&repo_root.join(candidate))
}

pub(crate) fn normalize_lexical_path(path: &Path) -> PathBuf {
    use std::path::Component;

    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            _ => normalized.push(component.as_os_str()),
        }
    }
    normalized
}
