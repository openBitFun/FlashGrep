use std::time::{Duration, SystemTime};

use super::*;

/// Every tracked file whose size and modification time still match the snapshot is
/// taken as unchanged without being read. Making the file unreadable proves the diff
/// never opens it: the old full-read diff failed here with `PermissionDenied`.
#[cfg(unix)]
#[test]
fn unchanged_files_are_compared_by_stat_instead_of_being_read() {
    use std::os::unix::fs::PermissionsExt;

    let repo = TestRepo::new();
    let tracked = repo.write("tracked.rs", "const NAME: &str = \"BASE\";\n");
    repo.build();

    let original = fs::metadata(&tracked)
        .expect("metadata should succeed")
        .permissions();
    let mut locked = original.clone();
    locked.set_mode(0o000);
    fs::set_permissions(&tracked, locked).expect("permissions should be set");

    let workspace = WorkspaceIndex::open(WorkspaceIndexOptions {
        build_config: repo.build_config(),
        ..Default::default()
    })
    .expect("workspace should open");
    let diff = workspace
        .diff_against_worktree()
        .expect("an unchanged file should not be read");

    fs::set_permissions(&tracked, original).expect("permissions should be restored");
    assert!(diff.is_empty());
}

#[test]
fn rewriting_a_file_with_the_same_content_is_not_a_modification() {
    let repo = TestRepo::new();
    let tracked = repo.write("tracked.rs", "const NAME: &str = \"BASE\";\n");
    repo.build();

    let before = fs::metadata(&tracked)
        .expect("metadata should succeed")
        .modified()
        .expect("mtime should be available");
    std::thread::sleep(Duration::from_millis(20));
    repo.write("tracked.rs", "const NAME: &str = \"BASE\";\n");
    let after = fs::metadata(&tracked)
        .expect("metadata should succeed")
        .modified()
        .expect("mtime should be available");
    assert!(
        after > before,
        "the rewrite has to move the modification time for this test to mean anything"
    );

    let workspace = WorkspaceIndex::open(WorkspaceIndexOptions {
        build_config: repo.build_config(),
        ..Default::default()
    })
    .expect("workspace should open");
    let diff = workspace
        .diff_against_worktree()
        .expect("diff should succeed");

    assert!(diff.is_empty(), "diff was {diff:?}");
}

#[test]
fn changing_content_reports_the_file_as_modified() {
    let repo = TestRepo::new();
    let tracked = repo.write("tracked.rs", "const NAME: &str = \"BASE\";\n");
    repo.build();

    repo.write("tracked.rs", "const NAME: &str = \"CHANGED\";\n");

    let workspace = WorkspaceIndex::open(WorkspaceIndexOptions {
        build_config: repo.build_config(),
        ..Default::default()
    })
    .expect("workspace should open");
    let diff = workspace
        .diff_against_worktree()
        .expect("diff should succeed");

    assert_eq!(diff.modified_files, vec![tracked.to_string_lossy()]);
    assert!(diff.deleted_files.is_empty());
    assert!(diff.new_files.is_empty());
}

#[test]
fn binary_files_are_not_reported_as_new() {
    let repo = TestRepo::new();
    repo.write("tracked.rs", "const NAME: &str = \"BASE\";\n");
    repo.build();

    repo.write_bytes("blob.bin", b"\x00\x01\x02\x03binary");

    let workspace = WorkspaceIndex::open(WorkspaceIndexOptions {
        build_config: repo.build_config(),
        ..Default::default()
    })
    .expect("workspace should open");
    let diff = workspace
        .diff_against_worktree()
        .expect("diff should succeed");

    assert!(diff.is_empty(), "diff was {diff:?}");
}

#[test]
fn deleted_files_are_reported_and_missing_ones_stay_missing() {
    let repo = TestRepo::new();
    let tracked = repo.write("tracked.rs", "const NAME: &str = \"BASE\";\n");
    let removed = repo.write("removed.rs", "const NAME: &str = \"BASE\";\n");
    repo.build();

    fs::remove_file(&removed).expect("remove should succeed");

    let workspace = WorkspaceIndex::open(WorkspaceIndexOptions {
        build_config: repo.build_config(),
        ..Default::default()
    })
    .expect("workspace should open");
    let diff = workspace
        .diff_against_worktree()
        .expect("diff should succeed");

    assert_eq!(diff.deleted_files, vec![removed.to_string_lossy()]);
    assert!(diff.modified_files.is_empty());
    assert!(diff.new_files.is_empty());
    let _ = tracked;
}

/// A repeat query resolves the same base publication and the same diff, so the overlay
/// it already materialized has to be reused instead of cleared and written again, and an
/// edit made inside the probe interval has to wait for the explicit refresh.
#[test]
fn a_repeat_query_reuses_the_materialized_overlay() {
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
    let after_first = overlay_state(&repo.index);
    assert!(
        !after_first.is_empty(),
        "the dirty file should have materialized an overlay"
    );

    let second = workspace
        .search_with_filter_outcome(&query("DIRTY"), None)
        .expect("search should run");
    assert_eq!(second.results.matched_lines, 1);
    assert_eq!(second.view.state, WorkspaceViewState::ReadyClean);
    assert_eq!(
        overlay_state(&repo.index),
        after_first,
        "an unchanged diff should not rewrite the overlay"
    );

    repo.write("dirty.rs", "const NAME: &str = \"DIRTY_TWO\";\n");
    let stale = workspace
        .search_with_filter_outcome(&query("DIRTY_TWO"), None)
        .expect("search should run");
    assert_eq!(
        stale.results.matched_lines, 0,
        "a view inside the probe interval answers for the worktree it saw"
    );
    assert_eq!(stale.view.state, WorkspaceViewState::ReadyClean);

    assert_eq!(
        workspace
            .refresh_workspace_view()
            .expect("refresh should succeed")
            .state,
        WorkspaceViewState::ReadyClean
    );
    assert_eq!(
        workspace
            .search(&query("DIRTY_TWO"))
            .expect("search should run")
            .matched_lines,
        1,
        "the refreshed view should see the edit"
    );
    assert_ne!(
        overlay_state(&repo.index),
        after_first,
        "a changed diff should materialize a new overlay"
    );
}

fn overlay_state(index_root: &std::path::Path) -> Vec<(String, u64, SystemTime)> {
    let root = index_root.join("workspace-overlay");
    let mut state = Vec::new();
    let mut stack = vec![root];
    while let Some(directory) = stack.pop() {
        let Ok(entries) = fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries {
            let entry = entry.expect("directory entry should read");
            let path = entry.path();
            let metadata = entry.metadata().expect("metadata should succeed");
            if metadata.is_dir() {
                stack.push(path);
            } else {
                state.push((
                    path.to_string_lossy().into_owned(),
                    metadata.len(),
                    metadata.modified().expect("mtime should be available"),
                ));
            }
        }
    }
    state.sort();
    state
}
