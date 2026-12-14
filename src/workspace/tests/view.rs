use std::time::Instant;

use super::*;

/// A query inside the probe interval answers from the view the previous one resolved,
/// and reports it as clean because that is what the interval promises.
#[test]
fn a_view_inside_the_probe_interval_answers_without_probing() {
    let repo = TestRepo::new();
    repo.write("tracked.rs", "const NAME: &str = \"BASE\";\n");
    repo.build();
    repo.write("dirty.rs", "const NAME: &str = \"DIRTY\";\n");

    let workspace = WorkspaceIndex::open(WorkspaceIndexOptions {
        build_config: repo.build_config(),
        ..Default::default()
    })
    .expect("workspace should open");

    let first = workspace
        .search_with_filter_outcome(&query("DIRTY"), None)
        .expect("search should run");
    assert_eq!(first.results.matched_lines, 1);
    assert_eq!(first.view.state, WorkspaceViewState::ReadyClean);
    assert_eq!(first.view.view_age, Duration::ZERO);
    let base_manifest_id = first
        .view
        .base_manifest_id
        .clone()
        .expect("a base publication should be named");

    repo.write("dirty.rs", "const NAME: &str = \"DIRTY_TWO\";\n");
    let second = workspace
        .search_with_filter_outcome(&query("DIRTY_TWO"), None)
        .expect("search should run");
    assert_eq!(
        second.results.matched_lines, 0,
        "the resolved view is the worktree as of the first query"
    );
    assert_eq!(second.view.state, WorkspaceViewState::ReadyClean);
    assert_eq!(
        second.view.base_manifest_id.as_deref(),
        Some(&*base_manifest_id)
    );
}

/// A query past the probe interval still answers immediately, but says the view is stale
/// and gets a fresh one in the background.
#[test]
fn a_view_past_the_probe_interval_answers_stale_and_refreshes_behind_it() {
    let repo = TestRepo::new();
    repo.write("tracked.rs", "const NAME: &str = \"BASE\";\n");
    repo.build();

    let workspace = WorkspaceIndex::open(WorkspaceIndexOptions {
        build_config: repo.build_config(),
        probe_interval: Duration::from_millis(50),
    })
    .expect("workspace should open");
    assert_eq!(
        workspace
            .search(&query("DIRTY_TWO"))
            .expect("search should run")
            .matched_lines,
        0
    );

    repo.write("tracked.rs", "const NAME: &str = \"DIRTY_TWO\";\n");
    std::thread::sleep(Duration::from_millis(80));

    let stale = workspace
        .search_with_filter_outcome(&query("DIRTY_TWO"), None)
        .expect("search should run");
    assert_eq!(stale.results.matched_lines, 0);
    assert_eq!(stale.view.state, WorkspaceViewState::ReadyDirty);
    assert!(stale.view.view_age >= Duration::from_millis(50));
    assert!(stale.view.refresh_error.is_none());

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let outcome = workspace
            .search_with_filter_outcome(&query("DIRTY_TWO"), None)
            .expect("search should run");
        if outcome.view.state == WorkspaceViewState::ReadyClean {
            assert_eq!(
                outcome.results.matched_lines, 1,
                "the refreshed view should see the edit"
            );
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the background refresh should replace the view"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// A zero interval is the strong-consistency setting: every query reconciles first, so no
/// answer is stale and none is reported dirty.
#[test]
fn a_zero_probe_interval_reconciles_before_every_answer() {
    let repo = TestRepo::new();
    repo.write("tracked.rs", "const NAME: &str = \"BASE\";\n");
    repo.build();
    repo.write("dirty.rs", "const NAME: &str = \"DIRTY\";\n");

    let workspace = WorkspaceIndex::open(WorkspaceIndexOptions {
        build_config: repo.build_config(),
        probe_interval: Duration::ZERO,
    })
    .expect("workspace should open");
    assert_eq!(
        workspace
            .search(&query("DIRTY_TWO"))
            .expect("search should run")
            .matched_lines,
        0
    );

    repo.write("dirty.rs", "const NAME: &str = \"DIRTY_TWO\";\n");
    let outcome = workspace
        .search_with_filter_outcome(&query("DIRTY_TWO"), None)
        .expect("search should run");
    assert_eq!(outcome.results.matched_lines, 1);
    assert_eq!(outcome.view.state, WorkspaceViewState::ReadyClean);
    assert_eq!(outcome.view.view_age, Duration::ZERO);
}

/// The explicit refresh reports the same shape as a query would, so a caller can reconcile
/// and report it without running a query to find out.
#[test]
fn an_explicit_refresh_reports_a_clean_view() {
    let repo = TestRepo::new();
    repo.write("tracked.rs", "const NAME: &str = \"BASE\";\n");
    repo.build();

    let workspace = WorkspaceIndex::open(WorkspaceIndexOptions {
        build_config: repo.build_config(),
        ..Default::default()
    })
    .expect("workspace should open");
    let freshness = workspace
        .refresh_workspace_view()
        .expect("refresh should succeed");
    assert_eq!(freshness.state, WorkspaceViewState::ReadyClean);
    assert_eq!(
        freshness.probe_interval,
        crate::workspace::DEFAULT_WORKSPACE_PROBE_INTERVAL
    );
    assert!(freshness.base_manifest_id.is_some());
    assert!(freshness.refresh_error.is_none());
}
