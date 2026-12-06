//! Splits one in-process workspace query into its phases: worktree diff, overlay
//! build, base search, dirty search, merge.
//!
//! `cargo run --release --example workspace_phase_report -- <repo> <min> <max> [storage]`
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::time::Instant;

use flashgrep::{
    BuildConfig, QueryConfig, SearchMode, TokenizerMode, WorkspaceIndex, WorkspaceIndexOptions,
};

fn main() {
    let mut args = std::env::args().skip(1);
    let repo = std::path::PathBuf::from(args.next().expect("repo path"));
    let min_sparse_len = args.next().expect("min").parse::<usize>().unwrap();
    let max_sparse_len = args.next().expect("max").parse::<usize>().unwrap();
    let storage_root = args.next().map_or_else(
        || repo.join(".flashgrep-index-engine"),
        std::path::PathBuf::from,
    );

    let config = BuildConfig {
        repo_path: repo,
        storage_root,
        tokenizer: TokenizerMode::SparseNgram,
        min_sparse_len,
        max_sparse_len,
        ..BuildConfig::default()
    };
    let workspace = WorkspaceIndex::open(WorkspaceIndexOptions {
        build_config: config,
    })
    .expect("open workspace");
    let query = QueryConfig {
        regex_pattern: "postings_offset".to_owned(),
        patterns: vec!["postings_offset".to_owned()],
        search_mode: SearchMode::CountOnly,
        ..QueryConfig::default()
    };

    let started = Instant::now();
    workspace
        .search_with_filter(&query, None)
        .expect("warm-up search");
    println!(
        "first_search_ms={:.3}",
        started.elapsed().as_secs_f64() * 1e3
    );

    let mut totals = [
        ("diff", 0.0f64),
        ("overlay_build", 0.0),
        ("base_search", 0.0),
        ("dirty_search", 0.0),
        ("merge", 0.0),
        ("total", 0.0),
    ];
    let samples = 20;
    for _ in 0..samples {
        let profile = workspace
            .profile_search_with_filter(&query, None)
            .expect("profile search");
        let timings = profile.timings;
        for (index, duration) in [
            timings.diff,
            timings.overlay_build,
            timings.base_search,
            timings.dirty_search,
            timings.merge,
            timings.total,
        ]
        .into_iter()
        .enumerate()
        {
            totals[index].1 += duration.as_secs_f64() * 1e3;
        }
    }
    for (label, total) in totals {
        println!("{label}_ms_mean={:.3}", total / samples as f64);
    }
}
