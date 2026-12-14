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
        EnsureRepoParams, OpenRepoParams, PathScope, QuerySpec, RepoConfig, Request, Response,
        SearchModeConfig, SearchParams,
    },
    DaemonClient, EnsuredRepo, ManagedDaemonClient,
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

    report_warm_restart(&managed, &ensured, config, repo, storage_root);
}

/// What a daemon that answers from an already published index costs its first query, and
/// how long the worktree walk it owes takes once it is off the query path.
///
/// This is the warm-start case the in-process facade cannot have: the overlay comes off
/// disk, the walk is owed rather than paid, and the first search answers from the restored
/// view. The second restart times the walk on its own, with no query in flight.
fn report_warm_restart(
    managed: &ManagedDaemonClient,
    ensured: &EnsuredRepo,
    config: RepoConfig,
    repo: std::path::PathBuf,
    storage_root: Option<std::path::PathBuf>,
) {
    DaemonClient::new(ensured.addr.clone())
        .send(Request::Shutdown)
        .expect("shutdown");
    let params = EnsureRepoParams {
        repo_path: repo.clone(),
        storage_root,
        config,
        refresh: Default::default(),
    };

    let started = Instant::now();
    let restarted = managed.ensure_repo(params.clone()).expect("restart");
    println!(
        "restart_ensure_ms={:.3} indexed_docs={:?}",
        started.elapsed().as_secs_f64() * 1e3,
        restarted.indexed_docs
    );
    if let Some(view) = restarted.status.view {
        println!(
            "restart_view probe_interval_ms={} view_age_ms={:?} refreshing={}",
            view.probe_interval_ms, view.view_age_ms, view.refreshing
        );
    }

    let client = DaemonClient::new(restarted.addr.clone());
    // Fresh connections, a request that touches no index at all: whatever this costs is
    // the daemon noticing the connection, not the answer.
    let mut pings = Vec::new();
    for _ in 0..5 {
        let fresh = DaemonClient::new(restarted.addr.clone());
        let started = Instant::now();
        fresh.send(Request::Ping).expect("ping");
        pings.push(started.elapsed().as_secs_f64() * 1e3);
    }
    println!(
        "restart_ping_ms={:?}",
        pings
            .iter()
            .map(|ms| format!("{ms:.2}"))
            .collect::<Vec<_>>()
    );

    // The first answer after a restart: it should serve the restored view while the walk
    // runs behind it, and pay whatever one-time reader warm-up is still owed.
    let mut seq = Vec::new();
    for _ in 0..3 {
        let started = Instant::now();
        let first = client
            .search(count_params(&restarted.repo_id, "postings_offset"))
            .expect("first search");
        seq.push(started.elapsed().as_secs_f64() * 1e3);
        if seq.len() == 1 {
            if let Response::SearchCompleted { status, .. } = first {
                if let Some(view) = status.view {
                    println!(
                        "restart_first_search_view view_age_ms={:?} refreshing={}",
                        view.view_age_ms, view.refreshing
                    );
                }
            }
        }
    }
    println!(
        "restart_first_search_ms={:.3} seq={:?}",
        seq[0],
        seq.iter().map(|ms| format!("{ms:.2}")).collect::<Vec<_>>()
    );

    let mut samples = Vec::new();
    for _ in 0..40 {
        let started = Instant::now();
        let response = client
            .search(count_params(&restarted.repo_id, "postings_offset"))
            .expect("warm search");
        samples.push(started.elapsed().as_secs_f64() * 1e6);
        std::hint::black_box(response);
    }
    samples.sort_by(|left, right| left.partial_cmp(right).expect("finite"));
    println!(
        "restart_query_ms p50={:.3} p90={:.3}",
        samples[samples.len() / 2] / 1e3,
        samples[samples.len() * 9 / 10] / 1e3
    );
    // Steady state, no restart in play: make the daemon owe a walk and time queries that
    // land on top of it. This is the overlap the restart measurement cannot isolate,
    // because there the walk shares the machine with process spawn.
    if let Some(target) = first_file(&repo) {
        let original = std::fs::read(&target).expect("read");
        std::fs::write(&target, &original).expect("touch");
        let started = Instant::now();
        let mut owed = false;
        for _ in 0..2000 {
            if let Response::RepoStatus { status } = client
                .get_repo_status(restarted.repo_id.clone())
                .expect("status")
            {
                if status.view.is_some_and(|view| view.refreshing) {
                    owed = true;
                    break;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let mut during = Vec::new();
        let mut refreshing_samples = 0usize;
        if owed {
            for _ in 0..20 {
                let started = Instant::now();
                let response = client
                    .search(count_params(&restarted.repo_id, "postings_offset"))
                    .expect("overlapped search");
                during.push(started.elapsed().as_secs_f64() * 1e3);
                if let Response::SearchCompleted { status, .. } = response {
                    if status.view.is_some_and(|view| view.refreshing) {
                        refreshing_samples += 1;
                    }
                }
            }
        }
        let walk_started = Instant::now();
        let mut settled = false;
        for _ in 0..4000 {
            if let Response::RepoStatus { status } = client
                .get_repo_status(restarted.repo_id.clone())
                .expect("status")
            {
                if status.view.is_some_and(|view| !view.refreshing) {
                    settled = true;
                    break;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        during.sort_by(|left, right| left.partial_cmp(right).expect("finite"));
        println!(
            "overlap_touch_to_owed_ms={:.3} owed={owed} overlap_probe_ms={:.3} settled={settled}",
            started.elapsed().as_secs_f64() * 1e3 - walk_started.elapsed().as_secs_f64() * 1e3,
            walk_started.elapsed().as_secs_f64() * 1e3,
        );
        if !during.is_empty() {
            during.sort_by(|left, right| left.partial_cmp(right).expect("finite"));
            println!(
                "overlap_query_ms p50={:.3} p90={:.3} max={:.3} refreshing_samples={refreshing_samples}/20",
                during[during.len() / 2],
                during[during.len() * 9 / 10],
                during[during.len() - 1],
            );
        }
        std::fs::write(&target, original).expect("restore");
    }

    client.send(Request::Shutdown).expect("shutdown");

    // A second restart, this time with no query in flight, so the walk runs against an
    // idle daemon and its duration is the daemon's, not the answer's.
    let idle = managed
        .ensure_repo(params)
        .expect("restart for probe timing");
    let idle_client = DaemonClient::new(idle.addr.clone());
    let started = Instant::now();
    let probe_at_restart = idle.status.view.is_some_and(|view| view.refreshing);
    let mut settled = false;
    for _ in 0..4000 {
        if let Response::RepoStatus { status } = idle_client
            .get_repo_status(idle.repo_id.clone())
            .expect("status")
        {
            if status
                .view
                .is_some_and(|view| !view.refreshing && view.view_age_ms.is_some())
            {
                settled = true;
                break;
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    println!(
        "restart_probe_ms={:.3} owed_at_restart={probe_at_restart} settled={settled}",
        started.elapsed().as_secs_f64() * 1e3
    );

    // Same restart, but the first query arrives after the walk landed: what the one-time
    // reader warm-up costs when it is not competing with the probe.
    let started = Instant::now();
    let settled_first = idle_client
        .search(count_params(&idle.repo_id, "postings_offset"))
        .expect("first search after the probe");
    println!(
        "restart_settled_first_search_ms={:.3}",
        started.elapsed().as_secs_f64() * 1e3
    );
    std::hint::black_box(settled_first);
    idle_client.send(Request::Shutdown).expect("shutdown");
}

fn count_params(repo_id: &str, pattern: &str) -> SearchParams {
    SearchParams {
        repo_id: repo_id.to_owned(),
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
    }
}

fn first_file(root: &std::path::Path) -> Option<std::path::PathBuf> {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).ok()? {
            let entry = entry.ok()?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with('.') || name == "target" || name == "node_modules" {
                continue;
            }
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                return Some(path);
            }
        }
    }
    None
}
