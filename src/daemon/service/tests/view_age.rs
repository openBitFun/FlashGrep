use super::*;
use crate::daemon::protocol::RepoPhase;

/// A repo with no base snapshot has no view to date, and says so by omitting it rather
/// than guessing an age of zero.
#[test]
fn a_repo_without_a_base_snapshot_reports_no_view() {
    let _serial = daemon_test_serial();
    let service = DaemonService::new();
    let temp = tempdir().expect("temp dir should succeed");
    let repo_path = temp.path().join("repo");
    fs::create_dir_all(&repo_path).expect("repo dir should succeed");
    fs::write(
        repo_path.join("tracked.rs"),
        "const VALUE: &str = \"BASE\";\n",
    )
    .expect("write should succeed");

    let (_repo_id, status) = open_repo(&service, repo_path);
    assert!(status.snapshot_key.is_none());
    assert!(status.view.is_none());
}

/// The daemon reports the same three facts the in-process facade reports: the cadence it
/// probes at, how old the view that answered is, and whether a probe is already on its way.
#[test]
fn a_ready_repo_reports_its_probe_interval_and_a_growing_view_age() {
    let _serial = daemon_test_serial();
    let service = DaemonService::new();
    let temp = tempdir().expect("temp dir should succeed");
    let repo_path = temp.path().join("repo");
    fs::create_dir_all(&repo_path).expect("repo dir should succeed");
    fs::write(
        repo_path.join("tracked.rs"),
        "const VALUE: &str = \"BASE\";\n",
    )
    .expect("write should succeed");

    let (repo_id, _) = open_repo(&service, repo_path);
    build_repo(&service, &repo_id);
    let settled = wait_for_status(&service, &repo_id, |status| {
        status
            .view
            .is_some_and(|view| !view.refreshing && view.view_age_ms.is_some())
    });
    let view = settled.view.expect("a ready repo has a view");
    assert!(
        matches!(view.probe_interval_ms, 100 | 300_000),
        "the cadence is either the watcher backstop or the poll fallback, got {}",
        view.probe_interval_ms
    );
    assert!(
        matches!(settled.phase, RepoPhase::ReadyClean | RepoPhase::ReadyDirty),
        "unexpected phase: {:?}",
        settled.phase
    );

    thread::sleep(Duration::from_millis(120));
    let later = get_status(&service, &repo_id)
        .view
        .expect("a ready repo still has a view");
    let age = later.view_age_ms.expect("the settled view has an age");
    if later.refreshing {
        // The poll landed in between, so the age restarted; nothing to compare.
        return;
    }
    assert!(
        age >= view.view_age_ms.expect("settled view age"),
        "the view age grows between probes: {age} after {:?}",
        view.view_age_ms
    );
}
