//! Times the daemon search path that the MCP bridge drives: one managed daemon,
//! one `open_repo`, then repeated `search` requests over the socket.
//!
//! The counts here are the ones the in-process `SearchEngine` report cannot show:
//! the daemon answers from a reader it opened once at publication, so a warm
//! search pays no snapshot open at all.
//!
//! `cargo run --release --example daemon_search_report -- <repo> <min> <max> [storage]`
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::time::Instant;

use flashgrep::daemon::{
    protocol::{
        EnsureRepoParams, OpenRepoParams, PathScope, QuerySpec, RepoConfig, Response,
        SearchModeConfig, SearchParams,
    },
    DaemonClient, ManagedDaemonClient,
};

fn main() {
    let mut args = std::env::args().skip(1);
    let repo = args.next().expect("repo path");
    let min_sparse_len = args
        .next()
        .expect("min sparse len")
        .parse::<usize>()
        .unwrap();
    let max_sparse_len = args
        .next()
        .expect("max sparse len")
        .parse::<usize>()
        .unwrap();
    let storage_root = args.next().map(std::path::PathBuf::from);
    let repo = std::fs::canonicalize(repo).expect("canonical repo");

    let managed = ManagedDaemonClient::new().with_daemon_program(
        std::env::var("FG_DAEMON_BIN").unwrap_or_else(|_| "flashgrep".to_owned()),
    );
    let config = RepoConfig {
        min_sparse_len,
        max_sparse_len,
        ..RepoConfig::default()
    };

    let started = Instant::now();
    let ensured = managed
        .ensure_repo(EnsureRepoParams {
            repo_path: repo.clone(),
            storage_root: storage_root.clone(),
            config: config.clone(),
            refresh: Default::default(),
        })
        .expect("ensure repo");
    println!(
        "daemon_ensure_ms={:.3} indexed_docs={:?}",
        started.elapsed().as_secs_f64() * 1e3,
        ensured.indexed_docs
    );

    let client = DaemonClient::new(ensured.addr.clone());
    let query = |pattern: &str| SearchParams {
        repo_id: ensured.repo_id.clone(),
        query: QuerySpec {
            freshness: Default::default(),
            pattern: pattern.to_owned(),
            patterns: vec![pattern.to_owned()],
            case_insensitive: false,
            multiline: false,
            dot_matches_new_line: false,
            fixed_strings: false,
            word_regexp: false,
            line_regexp: false,
            top_k_tokens: 6,
            max_count: None,
            global_max_results: None,
            search_mode: SearchModeConfig::CountOnly,
        },
        scope: PathScope::default(),
    };

    let started = Instant::now();
    let cold = client
        .search(query("postings_offset"))
        .expect("cold search");
    let cold_ms = started.elapsed().as_secs_f64() * 1e3;
    match &cold {
        Response::SearchCompleted {
            backend,
            results,
            status,
            ..
        } => println!(
            "daemon_cold_search_ms={cold_ms:.3} backend={backend:?} phase={:?} \
             candidate_docs={} matched_lines={}",
            status.phase, results.candidate_docs, results.matched_lines
        ),
        other => panic!("unexpected cold response: {other:?}"),
    }

    // The MCP bridge re-opens the repo on every tool call, so this is what that
    // call pays on top of the search itself.
    let open_params = OpenRepoParams {
        repo_path: repo.clone(),
        storage_root: storage_root.clone(),
        config: config.clone(),
        refresh: Default::default(),
    };
    let mut opens = Vec::new();
    for _ in 0..10 {
        let started = Instant::now();
        let response = client.open_repo(open_params.clone()).expect("open_repo");
        opens.push(started.elapsed().as_secs_f64() * 1e6);
        std::hint::black_box(response);
    }
    opens.sort_by(|left, right| left.partial_cmp(right).expect("finite"));
    println!(
        "open_repo_ms p50={:.3} p90={:.3}",
        opens[opens.len() / 2] / 1e3,
        opens[opens.len() * 9 / 10] / 1e3
    );

    let patterns = [
        "ensure_base_snapshot",
        "segment_publish_fingerprint",
        "postings_offset",
        "fn main",
        "unlikely_symbol_zzz",
    ];
    let mut all = Vec::new();
    for pattern in patterns {
        for _ in 0..3 {
            client.search(query(pattern)).expect("warm search");
        }
        let mut samples = Vec::new();
        for _ in 0..40 {
            let started = Instant::now();
            let response = client.search(query(pattern)).expect("search");
            samples.push(started.elapsed().as_secs_f64() * 1e6);
            std::hint::black_box(response);
        }
        samples.sort_by(|left, right| left.partial_cmp(right).expect("finite"));
        println!(
            "daemon_query_ms pattern={pattern} p50={:.3} p90={:.3}",
            samples[samples.len() / 2] / 1e3,
            samples[samples.len() * 9 / 10] / 1e3
        );
        all.extend(samples);
    }
    all.sort_by(|left, right| left.partial_cmp(right).expect("finite"));
    println!(
        "daemon_query_all_us p50={:.1} p90={:.1}",
        all[all.len() / 2],
        all[all.len() * 9 / 10]
    );
}
