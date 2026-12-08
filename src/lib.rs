//! Indexed code search for Rust applications.
//!
//! Use [`Repository`] to open a directory and search it in-process. Use
//! [`daemon::EmbeddedSearch`] for in-process index lifecycle and scoped queries,
//! or [`daemon`] to integrate with a separate FlashGrep process.

#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

mod base_snapshot_build;
mod cli;
mod config;
pub mod daemon;
pub mod error;
#[doc(hidden)]
pub mod experiments;
mod files;
mod fs_atomic;
mod git_snapshot;
mod gitignore;
pub mod index_engine;
mod path_filter;
mod path_utils;
mod planner;
mod process;
mod progress;
mod query_runtime;
mod repository;
mod search;
mod search_engine;
#[cfg(test)]
mod test_support;
mod tokenizer;
mod tools;
mod workspace;
mod worktree_diff;

pub use error::{AppError, Result};
pub use repository::Repository;
pub use search::LineMatch;

#[deprecated(
    note = "Index lifecycle option types remain available for workspace/base snapshot orchestration, but prefer the daemon process API for external integrations."
)]
pub use base_snapshot_build::{BaseSnapshotBuildMode, BaseSnapshotBuildOptions};
#[deprecated(
    note = "Use the daemon process API (`flashgrep::daemon::protocol`); library exports are not the stable external interface."
)]
pub use config::{BuildConfig, CorpusMode, QueryConfig, TokenizerMode};
#[deprecated(
    note = "Use daemon protocol search responses/results; library search models are not the stable external interface."
)]
pub use search::{SearchMode, SearchResults};
#[deprecated(note = "Use the daemon process API instead of direct library search facades.")]
pub use search_engine::{SearchBackend, SearchEngine, SearchPolicy, SearchResponse};
#[deprecated(note = "Use the daemon process API instead of direct workspace library facades.")]
pub use workspace::{
    WorkspaceFreshness, WorkspaceFreshnessState, WorkspaceIndex, WorkspaceIndexOptions,
    WorkspaceQueryOutcome, WorkspaceSearchProfile, WorkspaceSearchTimings, WorkspaceSnapshot,
    WorkspaceViewFreshness, WorkspaceViewState, DEFAULT_WORKSPACE_PROBE_INTERVAL,
};
#[deprecated(
    note = "Use daemon protocol workspace/status APIs; raw worktree diff types are not the stable external contract."
)]
pub use worktree_diff::IndexWorktreeDiff;

/// Expert-facing API surface for advanced integration scenarios.
#[deprecated(
    note = "Advanced library APIs are internal/experimental integration helpers, not the stable external contract; prefer the daemon process API."
)]
pub mod advanced {
    pub use crate::files::{
        read_text_file, repo_relative_path, resolve_repo_path, scan_paths, scan_repository,
        RepositoryFile, ScanOptions,
    };
    pub use crate::path_filter::{normalize_path, PathFilter, PathFilterArgs};
    pub use crate::search::{FileCount, FileMatchCount};
    pub use crate::workspace::{
        BaseSnapshotInfo, BaseSnapshotKind, IndexStatus, WorkspaceSnapshot,
    };
}

/// Unstable or evolving API surface intended for experimentation.
#[deprecated(
    note = "Experimental library APIs are not the stable external contract; prefer the daemon process API."
)]
pub mod experimental {
    pub use crate::planner::{plan, PureLiteralAlternation, QueryBranch, QueryPlan};
    pub use crate::progress::{IndexProgress, IndexProgressPhase};
    pub use crate::tokenizer::{create, hash_token, unique_sorted, Tokenizer, TokenizerOptions};
}

#[doc(hidden)]
pub fn run_cli() -> Result<bool> {
    cli::run()
}
