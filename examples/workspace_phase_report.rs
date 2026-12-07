//! Splits one in-process workspace query into its phases: worktree diff, overlay
//! build, base search, dirty search, merge.
//!
//! It reports both paths a facade can take: what resolving the view costs (the probe,
//! split into phases) and what a query served from an already resolved view costs.
//!
//! `cargo run --release --example workspace_phase_report -- <repo> <min> <max> [storage]`
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::time::Instant;

use flashgrep::{
    BuildConfig, QueryConfig, SearchMode, TokenizerMode, WorkspaceIndex, WorkspaceIndexOptions,
    WorkspaceViewFreshness, WorkspaceViewState,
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
    let query = QueryConfig {
        regex_pattern: "postings_offset".to_owned(),
        patterns: vec!["postings_offset".to_owned()],
        search_mode: SearchMode::CountOnly,
        ..QueryConfig::default()
    };

    let workspace = open_workspace(config.clone());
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

    report_served_queries(&workspace, &query);
    report_cold_open(&config, &query);
}

fn open_workspace(config: BuildConfig) -> WorkspaceIndex {
    WorkspaceIndex::open(WorkspaceIndexOptions {
        build_config: config,
        ..Default::default()
    })
    .expect("open workspace")
}

/// What a query costs when the view is already resolved: no worktree walk, no overlay
/// build, just the base snapshot open and the search over it.
fn report_served_queries(workspace: &WorkspaceIndex, query: &QueryConfig) {
    let mut samples = Vec::new();
    let mut states = (0usize, 0usize);
    let mut freshness: Option<WorkspaceViewFreshness> = None;
    for _ in 0..40 {
        let started = Instant::now();
        let outcome = workspace
            .search_with_filter_outcome(query, None)
            .expect("served search");
        samples.push(started.elapsed().as_secs_f64() * 1e6);
        std::hint::black_box(outcome.results.matched_lines);
        match outcome.view.state {
            WorkspaceViewState::ReadyClean => states.0 += 1,
            WorkspaceViewState::ReadyDirty => states.1 += 1,
        }
        freshness = Some(outcome.view);
    }
    samples.sort_by(|left, right| left.partial_cmp(right).expect("finite"));
    println!(
        "served_ms p50={:.3} p90={:.3} max={:.3}",
        samples[samples.len() / 2] / 1e3,
        samples[samples.len() * 9 / 10] / 1e3,
        samples[samples.len() - 1] / 1e3,
    );
    println!("served_samples_clean={} dirty={}", states.0, states.1);
    if let Some(freshness) = freshness {
        println!(
            "served_view_age_ms={:.3} probe_interval_ms={:.3}",
            freshness.view_age.as_secs_f64() * 1e3,
            freshness.probe_interval.as_secs_f64() * 1e3
        );
    }
}

/// What the first query of a fresh facade costs: it has to resolve the view before it
/// can answer.
fn report_cold_open(config: &BuildConfig, query: &QueryConfig) {
    let workspace = open_workspace(config.clone());
    let started = Instant::now();
    workspace
        .search_with_filter(query, None)
        .expect("cold search");
    println!(
        "cold_open_search_ms={:.3}",
        started.elapsed().as_secs_f64() * 1e3
    );
}
