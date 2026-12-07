use std::path::PathBuf;

use crate::error::Result;
use crate::path_utils::{normalize_existing_path, normalize_path_from_cwd};
use crate::search::SearchMode;

pub const DEFAULT_LINE_MATCH_LIMIT: usize = 10_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenizerMode {
    Trigram,
    SparseNgram,
}

impl TokenizerMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Trigram => "trigram",
            Self::SparseNgram => "sparse-ngram",
        }
    }

    pub fn from_byte(value: u8) -> Option<Self> {
        match value {
            1 => Some(Self::Trigram),
            2 => Some(Self::SparseNgram),
            _ => None,
        }
    }

    pub fn to_byte(self) -> u8 {
        match self {
            Self::Trigram => 1,
            Self::SparseNgram => 2,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CorpusMode {
    RespectIgnore,
    NoIgnore,
}

impl CorpusMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RespectIgnore => "ignore",
            Self::NoIgnore => "no-ignore",
        }
    }

    pub fn from_byte(value: u8) -> Option<Self> {
        match value {
            1 => Some(Self::RespectIgnore),
            2 => Some(Self::NoIgnore),
            _ => None,
        }
    }

    pub fn to_byte(self) -> u8 {
        match self {
            Self::RespectIgnore => 1,
            Self::NoIgnore => 2,
        }
    }
}

#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    serde::Serialize,
    serde::Deserialize,
    clap::ValueEnum,
)]
#[serde(rename_all = "snake_case")]
pub enum QueryFreshness {
    /// Answer from the view the owner has published. This is the probe-interval
    /// behaviour: the answer is at most one probe interval (plus one walk) old, and the
    /// owner says how old it is — `ReadyDirty` with `view_age` from the daemon,
    /// `WorkspaceViewState::ReadyDirty` from the in-process facade.
    #[default]
    Published,
    /// Reconcile before answering, which is the same axis at a zero probe interval. Costs
    /// whatever the walk costs, on the query.
    Reconciled,
    /// Skip the index and scan the worktree.
    Filesystem,
}

/// Git is an optional optimization. Filesystem mode never discovers a Git root
/// or uses commit snapshots/membership, even inside an existing worktree.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum GitMode {
    #[default]
    Auto,
    Filesystem,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildConfig {
    pub git_mode: GitMode,
    pub repo_path: PathBuf,
    pub storage_root: PathBuf,
    pub tokenizer: TokenizerMode,
    pub corpus_mode: CorpusMode,
    pub include_hidden: bool,
    pub max_file_size: u64,
    pub min_sparse_len: usize,
    pub max_sparse_len: usize,
}

impl Default for BuildConfig {
    fn default() -> Self {
        Self {
            git_mode: GitMode::Auto,
            repo_path: PathBuf::new(),
            storage_root: PathBuf::new(),
            tokenizer: TokenizerMode::SparseNgram,
            corpus_mode: CorpusMode::RespectIgnore,
            include_hidden: false,
            max_file_size: 8 * 1024 * 1024,
            min_sparse_len: 3,
            max_sparse_len: 8,
        }
    }
}

impl BuildConfig {
    pub(crate) fn normalized(&self) -> Result<Self> {
        Ok(Self {
            git_mode: self.git_mode,
            repo_path: normalize_existing_path(&self.repo_path)?,
            storage_root: normalize_path_from_cwd(&self.storage_root)?,
            tokenizer: self.tokenizer,
            corpus_mode: self.corpus_mode,
            include_hidden: self.include_hidden,
            max_file_size: self.max_file_size,
            min_sparse_len: self.min_sparse_len,
            max_sparse_len: self.max_sparse_len,
        })
    }

    pub(crate) fn normalize_lossy(&self) -> Self {
        self.normalized().unwrap_or_else(|_| self.clone())
    }
}

#[derive(Debug, Clone)]
pub struct QueryConfig {
    pub regex_pattern: String,
    pub patterns: Vec<String>,
    pub case_insensitive: bool,
    pub multiline: bool,
    pub dot_matches_new_line: bool,
    pub fixed_strings: bool,
    pub word_regexp: bool,
    pub line_regexp: bool,
    pub top_k_tokens: usize,
    pub max_count: Option<usize>,
    pub global_max_results: Option<usize>,
    pub search_mode: SearchMode,
}

impl QueryConfig {
    pub(crate) fn planning_pattern(&self) -> std::borrow::Cow<'_, str> {
        use std::borrow::Cow;

        let patterns = if self.patterns.is_empty() {
            std::slice::from_ref(&self.regex_pattern)
        } else {
            &self.patterns
        };
        let as_regex = |pattern: &str| {
            if self.fixed_strings {
                regex::escape(pattern)
            } else {
                pattern.to_owned()
            }
        };
        match patterns {
            [one] if !self.fixed_strings => Cow::Borrowed(one),
            [one] => Cow::Owned(as_regex(one)),
            many => Cow::Owned(
                many.iter()
                    .map(|pattern| format!("(?:{})", as_regex(pattern)))
                    .collect::<Vec<_>>()
                    .join("|"),
            ),
        }
    }

    pub fn effective_global_max_results(&self) -> Option<usize> {
        match self.global_max_results {
            Some(limit) => (limit > 0).then_some(limit),
            None if matches!(self.search_mode, SearchMode::LineMatches) => {
                Some(DEFAULT_LINE_MATCH_LIMIT)
            }
            None => None,
        }
    }
}

impl Default for QueryConfig {
    fn default() -> Self {
        Self {
            regex_pattern: String::new(),
            patterns: Vec::new(),
            case_insensitive: false,
            multiline: false,
            dot_matches_new_line: false,
            fixed_strings: false,
            word_regexp: false,
            line_regexp: false,
            top_k_tokens: 6,
            max_count: None,
            global_max_results: None,
            search_mode: SearchMode::LineMatches,
        }
    }
}
