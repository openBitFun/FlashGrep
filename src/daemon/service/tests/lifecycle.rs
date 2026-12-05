use super::*;

#[test]
fn opening_git_repo_ignores_default_storage_root_in_gitignore() {
    let _serial = daemon_test_serial();
    let service = DaemonService::new();
    let temp = tempdir().expect("temp dir should succeed");
    let repo_path = temp.path().join("repo");
    fs::create_dir_all(&repo_path).expect("repo dir should succeed");
    init_git_repo(&repo_path);

    let (_, status) = open_repo(&service, repo_path.clone());
    assert!(matches!(
        status.phase,
        crate::daemon::protocol::RepoPhase::MissingBaseSnapshot
    ));

    let gitignore =
        fs::read_to_string(repo_path.join(".gitignore")).expect(".gitignore read should succeed");
    assert_eq!(gitignore, "/.flashgrep-index-engine/\n");
}

#[test]
fn opening_git_repo_does_not_duplicate_existing_storage_ignore_entry() {
    let _serial = daemon_test_serial();
    let service = DaemonService::new();
    let temp = tempdir().expect("temp dir should succeed");
    let repo_path = temp.path().join("repo");
    fs::create_dir_all(&repo_path).expect("repo dir should succeed");
    init_git_repo(&repo_path);
    fs::write(repo_path.join(".gitignore"), ".flashgrep-index-engine/\n")
        .expect(".gitignore write should succeed");

    let _ = open_repo(&service, repo_path.clone());

    let gitignore =
        fs::read_to_string(repo_path.join(".gitignore")).expect(".gitignore read should succeed");
    assert_eq!(gitignore, ".flashgrep-index-engine/\n");
}

#[test]
fn opening_git_repo_ignores_custom_repo_local_storage_root_in_gitignore() {
    let _serial = daemon_test_serial();
    let service = DaemonService::new();
    let temp = tempdir().expect("temp dir should succeed");
    let repo_path = temp.path().join("repo");
    fs::create_dir_all(repo_path.join("custom")).expect("custom dir should succeed");
    ensure_git_repo_with_head(&repo_path);

    let response = service
        .handle_request_only(Request::OpenRepo {
            params: OpenRepoParams {
                repo_path: repo_path.clone(),
                storage_root: Some(repo_path.join("custom/index")),
                config: RepoConfig::default(),
                refresh: Default::default(),
            },
        })
        .expect("open repo should succeed");
    match response {
        Response::RepoOpened { status, .. } => {
            assert!(matches!(
                status.phase,
                crate::daemon::protocol::RepoPhase::Opening
                    | crate::daemon::protocol::RepoPhase::MissingBaseSnapshot
            ));
        }
        other => panic!("unexpected response: {other:?}"),
    }

    let gitignore =
        fs::read_to_string(repo_path.join(".gitignore")).expect(".gitignore read should succeed");
    assert_eq!(gitignore, "/custom/index/\n");
}

#[test]
fn filesystem_workspace_builds_and_updates_without_a_git_commit() {
    let _serial = daemon_test_serial();
    for unborn in [false, true] {
        let service = DaemonService::new();
        let temp = tempdir().expect("temp");
        let repo_path = temp.path().join("repo");
        fs::create_dir(&repo_path).expect("dir");
        if unborn {
            init_git_repo(&repo_path);
        }
        fs::write(repo_path.join("a.rs"), "ORIGINAL_MARKER\n").expect("file");
        let response = service
            .handle_request_only(Request::OpenRepo {
                params: OpenRepoParams {
                    repo_path: repo_path.clone(),
                    storage_root: None,
                    config: RepoConfig::default(),
                    refresh: Default::default(),
                },
            })
            .expect("plain workspace open");
        let Response::RepoOpened { repo_id, .. } = response else {
            panic!("open response")
        };
        wait_for_status(&service, &repo_id, |s| {
            !matches!(s.phase, crate::daemon::protocol::RepoPhase::Opening)
        });
        build_repo(&service, &repo_id);
        let check = |token: &str, count| {
            let Response::SearchCompleted {
                backend, results, ..
            } = search_repo(&service, &repo_id, token)
            else {
                panic!("search response")
            };
            assert!(
                matches!(
                    backend,
                    SearchBackend::IndexedClean | SearchBackend::IndexedWorkspaceView
                ),
                "{backend:?}"
            );
            assert_eq!(results.searches_with_match, count, "{token}");
        };
        check("ORIGINAL_MARKER", 1);
        let original_mtime = fs::metadata(repo_path.join("a.rs"))
            .unwrap()
            .modified()
            .unwrap();
        fs::write(repo_path.join("a.rs"), "MODIFIED_MARKER\n").unwrap();
        fs::File::options()
            .write(true)
            .open(repo_path.join("a.rs"))
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(original_mtime))
            .unwrap();
        let stats = service
            .repos
            .candidate_dirty_stats_for_tests(
                &repo_id,
                &[fs::canonicalize(repo_path.join("a.rs")).unwrap()],
            )
            .unwrap();
        assert_eq!(
            stats,
            (1, 0, 0),
            "direct events must verify equal-size, equal-mtime edits"
        );
        fs::write(repo_path.join("a.rs"), "CHANGED_MARKER\n").expect("edit");
        fs::write(repo_path.join("b.rs"), "CHANGED_MARKER\n").expect("add");
        refresh_repo(&service, &repo_id, true);
        check("ORIGINAL_MARKER", 0);
        check("CHANGED_MARKER", 2);
        fs::remove_file(repo_path.join("a.rs")).expect("delete");
        refresh_repo(&service, &repo_id, true);
        check("CHANGED_MARKER", 1);
        service.shutdown_all();
        drop(service);
        fs::write(repo_path.join("b.rs"), "OFFLINE_MARKER\n").unwrap();
        fs::write(repo_path.join("c.rs"), "OFFLINE_MARKER\n").unwrap();
        let restarted = DaemonService::new();
        let Response::RepoOpened { repo_id, .. } = restarted
            .handle_request_only(Request::OpenRepo {
                params: OpenRepoParams {
                    repo_path: repo_path.clone(),
                    storage_root: None,
                    config: RepoConfig::default(),
                    refresh: Default::default(),
                },
            })
            .unwrap()
        else {
            panic!("reopen response")
        };
        let (backend, _) = wait_for_search_count(&restarted, &repo_id, "OFFLINE_MARKER", 2);
        assert!(matches!(backend, SearchBackend::IndexedWorkspaceView));
        wait_for_search_count(&restarted, &repo_id, "CHANGED_MARKER", 0);
        restarted.shutdown_all();
        assert_eq!(repo_path.join(".git").exists(), unborn);
    }
}

#[test]
fn opening_bare_git_repo_fails_without_creating_gitignore() {
    let _serial = daemon_test_serial();
    let service = DaemonService::new();
    let temp = tempdir().expect("temp dir should succeed");
    let repo_path = temp.path().join("bare.git");
    fs::create_dir_all(&repo_path).expect("repo dir should succeed");
    let status = std::process::Command::new("git")
        .args(["init", "--bare"])
        .arg(&repo_path)
        .status()
        .expect("git init should run");
    assert!(status.success(), "git init --bare should succeed");

    let error = service
        .handle_request_only(Request::OpenRepo {
            params: OpenRepoParams {
                repo_path: repo_path.clone(),
                storage_root: None,
                config: RepoConfig::default(),
                refresh: Default::default(),
            },
        })
        .expect_err("bare git open should fail");

    assert!(error
        .to_string()
        .contains("a bare Git repository has no workspace files"));
    assert!(!repo_path.join(".gitignore").exists());
}

#[test]
fn opening_repo_subdirectory_uses_git_root_identity_and_default_storage() {
    let _serial = daemon_test_serial();
    let service = DaemonService::new();
    let temp = tempdir().expect("temp dir should succeed");
    let repo_path = temp.path().join("repo");
    let src_path = repo_path.join("src");
    fs::create_dir_all(&src_path).expect("repo dir should succeed");
    fs::write(
        src_path.join("lib.rs"),
        "pub const NAME: &str = \"SUBDIR\";\n",
    )
    .expect("write should succeed");
    ensure_git_repo_with_head(&repo_path);

    let (repo_id, status) = open_repo(&service, src_path);
    let canonical_repo = fs::canonicalize(&repo_path).expect("repo should canonicalize");

    assert_eq!(repo_id, canonical_repo.to_string_lossy());
    assert_eq!(status.repo_path, canonical_repo.to_string_lossy());
    assert_eq!(
        status.storage_root,
        canonical_repo
            .join(".flashgrep-index-engine")
            .to_string_lossy()
    );
}

#[test]
fn opening_linked_worktree_uses_git_discovery_and_linked_root_identity() {
    let _serial = daemon_test_serial();
    let service = DaemonService::new();
    let temp = tempdir().expect("temp dir should succeed");
    let repo_path = temp.path().join("repo");
    fs::create_dir_all(&repo_path).expect("repo dir should succeed");
    fs::write(repo_path.join("main.rs"), "const NAME: &str = \"MAIN\";\n")
        .expect("write should succeed");
    ensure_git_repo_with_head(&repo_path);

    let linked_path = temp.path().join("linked");
    let status = std::process::Command::new("git")
        .arg("-C")
        .arg(&repo_path)
        .args(["worktree", "add", "-q", "-b", "linked"])
        .arg(&linked_path)
        .arg("HEAD")
        .status()
        .expect("git worktree add should run");
    assert!(status.success(), "git worktree add should succeed");
    assert!(
        linked_path.join(".git").is_file(),
        "linked worktrees use a .git file, not a .git directory"
    );

    let (repo_id, status) = open_repo(&service, linked_path.clone());
    let canonical_linked = fs::canonicalize(&linked_path).expect("linked worktree should exist");

    assert_eq!(repo_id, canonical_linked.to_string_lossy());
    assert_eq!(status.repo_path, canonical_linked.to_string_lossy());
    assert_eq!(
        status.storage_root,
        canonical_linked
            .join(".flashgrep-index-engine")
            .to_string_lossy()
    );
}

#[test]
fn daemon_reports_missing_index_then_builds_and_searches() {
    let _serial = daemon_test_serial();
    let service = DaemonService::new();
    let temp = tempdir().expect("temp dir should succeed");
    let repo_path = temp.path().join("repo");
    fs::create_dir_all(&repo_path).expect("repo dir should succeed");
    fs::write(
        repo_path.join("main.rs"),
        "const NAME: &str = \"WORKTREE\";\n",
    )
    .expect("write should succeed");

    let (repo_id, status) = open_repo(&service, repo_path.clone());
    assert!(matches!(
        status.phase,
        crate::daemon::protocol::RepoPhase::MissingBaseSnapshot
    ));

    let build = service
        .handle_request_only(Request::BuildBaseSnapshot {
            params: crate::daemon::protocol::RepoRef {
                repo_id: repo_id.clone(),
            },
        })
        .expect("build should succeed");
    let status = match build {
        Response::RepoBaseSnapshotBuilt { status, .. } => status,
        other => panic!("unexpected response: {other:?}"),
    };
    assert!(matches!(
        status.phase,
        crate::daemon::protocol::RepoPhase::ReadyClean
    ));

    let search = search_repo(&service, &repo_id, "WORKTREE");

    match search {
        Response::SearchCompleted {
            backend, results, ..
        } => {
            assert!(matches!(
                backend,
                SearchBackend::IndexedClean | SearchBackend::IndexedWorkspaceView
            ));
            assert_eq!(results.matched_lines, 1);
        }
        other => panic!("unexpected response: {other:?}"),
    }
}

#[test]
fn ready_status_and_search_recover_from_overlay_snapshot_when_published_overlay_paths_cache_is_empty(
) {
    let _serial = daemon_test_serial();
    let service = DaemonService::new();
    let temp = tempdir().expect("temp dir should succeed");
    let repo_path = temp.path().join("repo");
    fs::create_dir_all(&repo_path).expect("repo dir should succeed");
    let tracked = repo_path.join("tracked.rs");
    fs::write(&tracked, "const VALUE: &str = \"BASELINE\";\n").expect("write should succeed");

    let (repo_id, _) = open_repo(&service, repo_path.clone());
    build_repo(&service, &repo_id);

    fs::write(&tracked, "const VALUE: &str = \"SNAPSHOT_DIRTY\";\n")
        .expect("rewrite should succeed");
    let _ = refresh_repo(&service, &repo_id, true);
    let refreshed = wait_for_status(&service, &repo_id, |status| {
        matches!(status.phase, crate::daemon::protocol::RepoPhase::ReadyDirty)
            && status.dirty_files.modified == 1
            && status.dirty_files.deleted == 0
            && status.dirty_files.new == 0
    });
    assert_eq!(refreshed.dirty_files.modified, 1);
    wait_for_workspace_overlay_match_count(&repo_path, "SNAPSHOT_DIRTY", 1);

    clear_published_overlay_paths_cache(&service, &repo_id);

    let status = get_status(&service, &repo_id);
    assert!(matches!(
        status.phase,
        crate::daemon::protocol::RepoPhase::ReadyDirty
    ));
    assert_eq!(status.dirty_files.modified, 1);
    assert_eq!(status.dirty_files.deleted, 0);
    assert_eq!(status.dirty_files.new, 0);

    let (_, status) = wait_for_search_count(&service, &repo_id, "SNAPSHOT_DIRTY", 1);
    assert_eq!(status.dirty_files.modified, 1);
}

#[test]
fn probe_delta_uses_overlay_snapshot_truth_when_published_overlay_paths_cache_is_empty() {
    let _serial = daemon_test_serial();
    let service = DaemonService::new();
    let temp = tempdir().expect("temp dir should succeed");
    let repo_path = temp.path().join("repo");
    fs::create_dir_all(&repo_path).expect("repo dir should succeed");
    let first = repo_path.join("first.rs");
    let second = repo_path.join("second.rs");
    fs::write(&first, "const VALUE: &str = \"BASE_FIRST\";\n").expect("first write should succeed");
    fs::write(&second, "const VALUE: &str = \"BASE_SECOND\";\n")
        .expect("second write should succeed");

    let (repo_id, _) = open_repo(&service, repo_path.clone());
    build_repo(&service, &repo_id);

    fs::write(
        &first,
        "const VALUE: &str = \"FIRST_DIRTY_TOKEN_20260416\";\n",
    )
    .expect("first rewrite should succeed");
    let _ = refresh_repo(&service, &repo_id, true);
    let refreshed = wait_for_status(&service, &repo_id, |status| {
        matches!(status.phase, crate::daemon::protocol::RepoPhase::ReadyDirty)
            && status.dirty_files.modified == 1
            && status.dirty_files.deleted == 0
            && status.dirty_files.new == 0
    });
    assert_eq!(refreshed.dirty_files.modified, 1);
    wait_for_workspace_overlay_match_count(&repo_path, "FIRST_DIRTY_TOKEN_20260416", 1);

    clear_published_overlay_paths_cache(&service, &repo_id);

    fs::write(
        &second,
        "const VALUE: &str = \"SECOND_DIRTY_TOKEN_20260416\";\n",
    )
    .expect("second rewrite should succeed");

    let status = wait_for_status(&service, &repo_id, |status| {
        matches!(status.phase, crate::daemon::protocol::RepoPhase::ReadyDirty)
            && status.dirty_files.modified >= 2
    });
    assert_eq!(status.dirty_files.modified, 2);
    assert_eq!(status.dirty_files.deleted, 0);
    assert_eq!(status.dirty_files.new, 0);

    let _ = wait_for_search_count(&service, &repo_id, "FIRST_DIRTY_TOKEN_20260416", 1);
    let (_, status) = wait_for_search_count(&service, &repo_id, "SECOND_DIRTY_TOKEN_20260416", 1);
    assert_eq!(status.dirty_files.modified, 2);
}

#[test]
fn workspace_search_uses_transition_fallback_without_base_index() {
    let _serial = daemon_test_serial();
    let service = DaemonService::new();
    let temp = tempdir().expect("temp dir should succeed");
    let repo_path = temp.path().join("repo");
    fs::create_dir_all(&repo_path).expect("repo dir should succeed");
    fs::write(
        repo_path.join("main.rs"),
        "const NAME: &str = \"SCAN_ONLY\";\n",
    )
    .expect("write should succeed");

    let (repo_id, status) = open_repo(&service, repo_path);
    assert!(matches!(
        status.phase,
        crate::daemon::protocol::RepoPhase::MissingBaseSnapshot
    ));

    match service
        .handle_request_only(Request::Search {
            params: crate::daemon::protocol::SearchParams {
                repo_id,
                query: query("SCAN_ONLY"),
                scope: PathScope::default(),
            },
        })
        .expect("search should succeed")
    {
        Response::SearchCompleted {
            backend, results, ..
        } => {
            assert!(matches!(
                backend,
                SearchBackend::RgFallback | SearchBackend::ScanFallback
            ));
            assert_eq!(results.matched_lines, 1);
        }
        other => panic!("unexpected response: {other:?}"),
    }
}

#[test]
fn grouped_line_matches_response_groups_lines_by_path() {
    let _serial = daemon_test_serial();
    let service = DaemonService::new();
    let temp = tempdir().expect("temp dir should succeed");
    let repo_path = temp.path().join("repo");
    fs::create_dir_all(&repo_path).expect("repo dir should succeed");
    fs::write(repo_path.join("main.rs"), "NEEDLE\nskip\nNEEDLE\n")
        .expect("main write should succeed");
    fs::write(repo_path.join("other.rs"), "NEEDLE\n").expect("other write should succeed");

    let (repo_id, _) = open_repo(&service, repo_path);
    build_repo(&service, &repo_id);
    wait_for_status(&service, &repo_id, |status| {
        matches!(
            status.phase,
            crate::daemon::protocol::RepoPhase::ReadyClean
                | crate::daemon::protocol::RepoPhase::ReadyDirty
        )
    });

    match service
        .handle_request_only(Request::SearchGroupedLineMatches {
            params: crate::daemon::protocol::SearchParams {
                repo_id: repo_id.clone(),
                query: query("NEEDLE"),
                scope: PathScope::default(),
            },
        })
        .expect("grouped search should succeed")
    {
        Response::SearchGroupedLineMatchesCompleted { results, .. } => {
            assert_eq!(results.matched_lines, 3);
            assert!(!results.limit_reached);
            assert_eq!(results.summary.files_with_matches, 2);
            assert_eq!(results.summary.top_files.len(), 2);
            assert_eq!(results.summary.top_files[0].matched_lines, 2);
            assert!(results.summary.top_files[0].path.ends_with("main.rs"));
            assert_eq!(results.files.len(), 2);
            let main = results
                .files
                .iter()
                .find(|(path, _)| path.ends_with("main.rs"))
                .expect("main.rs group should be present");
            assert_eq!(main.1, vec![1, 3]);
            let other = results
                .files
                .iter()
                .find(|(path, _)| path.ends_with("other.rs"))
                .expect("other.rs group should be present");
            assert_eq!(other.1, vec![1]);
        }
        other => panic!("unexpected response: {other:?}"),
    }

    match service
        .handle_request_only(Request::SearchLineMatchesCompact {
            params: crate::daemon::protocol::SearchParams {
                repo_id: repo_id.clone(),
                query: query("NEEDLE"),
                scope: PathScope::default(),
            },
        })
        .expect("compact search should succeed")
    {
        Response::SearchLineMatchesCompactCompleted { results } => {
            assert_eq!(results.matched_lines, 3);
            assert!(!results.limit_reached);
            assert_eq!(results.summary.files_with_matches, 2);
            assert_eq!(results.summary.top_files.len(), 2);
            assert_eq!(results.summary.top_files[0].matched_lines, 2);
            assert!(results.summary.top_files[0].path.ends_with("main.rs"));
            assert_eq!(results.files.len(), 2);
            assert!(results
                .files
                .iter()
                .any(|(path, lines)| path.ends_with("main.rs") && lines == &vec![1, 3]));
            assert!(results
                .files
                .iter()
                .any(|(path, lines)| path.ends_with("other.rs") && lines == &vec![1]));
        }
        other => panic!("unexpected response: {other:?}"),
    }

    let mut limited_query = query("NEEDLE");
    limited_query.global_max_results = Some(2);
    match service
        .handle_request_only(Request::SearchLineMatchesCompact {
            params: crate::daemon::protocol::SearchParams {
                repo_id,
                query: limited_query,
                scope: PathScope::default(),
            },
        })
        .expect("limited compact search should succeed")
    {
        Response::SearchLineMatchesCompactCompleted { results } => {
            assert_eq!(results.matched_lines, 2);
            assert!(results.limit_reached);
        }
        other => panic!("unexpected response: {other:?}"),
    }
}

#[test]
fn reopening_repo_reuses_base_snapshot_shard_for_workspace_search() {
    let _serial = daemon_test_serial();
    let setup_service = DaemonService::new();
    let temp = tempdir().expect("temp dir should succeed");
    let repo_path = temp.path().join("repo");
    fs::create_dir_all(&repo_path).expect("repo dir should succeed");
    fs::write(
        repo_path.join("main.rs"),
        "const NAME: &str = \"REOPEN_BASE_SHARD\";\n",
    )
    .expect("write should succeed");

    let (repo_id, _) = open_repo(&setup_service, repo_path.clone());
    build_repo(&setup_service, &repo_id);
    wait_for_status(&setup_service, &repo_id, |status| {
        matches!(
            status.phase,
            crate::daemon::protocol::RepoPhase::ReadyClean
                | crate::daemon::protocol::RepoPhase::ReadyDirty
        )
    });
    setup_service.shutdown_all();

    let service = DaemonService::new();
    let (repo_id, status) = open_repo(&service, repo_path);
    assert!(matches!(
        status.phase,
        crate::daemon::protocol::RepoPhase::ReadyClean
            | crate::daemon::protocol::RepoPhase::ReadyDirty
    ));
    assert_exact_dirty_stats(&status, 0, 0, 0);
    assert!(has_base_snapshot_engine(&service, &repo_id));

    match search_repo(&service, &repo_id, "REOPEN_BASE_SHARD") {
        Response::SearchCompleted {
            backend, results, ..
        } => {
            assert!(matches!(
                backend,
                SearchBackend::IndexedClean | SearchBackend::IndexedWorkspaceView
            ));
            assert_eq!(results.matched_lines, 1);
        }
        other => panic!("unexpected response: {other:?}"),
    }
}

#[test]
fn reopening_repo_detects_preexisting_dirty_files_after_the_deferred_probe() {
    let _serial = daemon_test_serial();
    let setup_service = DaemonService::new();
    let temp = tempdir().expect("temp dir should succeed");
    let repo_path = temp.path().join("repo");
    fs::create_dir_all(&repo_path).expect("repo dir should succeed");
    fs::write(
        repo_path.join("main.rs"),
        "const NAME: &str = \"BASELINE\";\n",
    )
    .expect("write should succeed");

    let (repo_id, _) = open_repo(&setup_service, repo_path.clone());
    build_repo(&setup_service, &repo_id);
    wait_for_status(&setup_service, &repo_id, |status| {
        matches!(
            status.phase,
            crate::daemon::protocol::RepoPhase::ReadyClean
                | crate::daemon::protocol::RepoPhase::ReadyDirty
        )
    });
    setup_service.shutdown_all();

    fs::write(
        repo_path.join("added.rs"),
        "const NAME: &str = \"REOPEN_DIRTY_FILE\";\n",
    )
    .expect("write should succeed");

    let service = DaemonService::new();
    let (repo_id, status) = open_repo(&service, repo_path);
    // Opening only restores the persisted overlay, so the edit made while the
    // daemon was closed is still owed: the status says so through
    // `workspace_probe_pending` instead of walking the worktree inline.
    assert!(
        status.workspace_probe_pending,
        "a deferred open must report the reconcile it still owes"
    );
    assert!(has_base_snapshot_engine(&service, &repo_id));

    let status = wait_for_status(&service, &repo_id, |status| {
        !status.workspace_probe_pending
            && matches!(status.phase, crate::daemon::protocol::RepoPhase::ReadyDirty)
    });
    assert_exact_dirty_stats(&status, 0, 0, 1);

    let (backend, search_status) =
        wait_for_search_count(&service, &repo_id, "REOPEN_DIRTY_FILE", 1);
    assert!(matches!(backend, SearchBackend::IndexedWorkspaceView));
    assert_eq!(search_status.dirty_files.new, 1);
}

#[test]
fn reopening_repo_serves_the_restored_overlay_before_the_deferred_probe_lands() {
    let _serial = daemon_test_serial();
    let setup_service = DaemonService::new();
    let temp = tempdir().expect("temp dir should succeed");
    let repo_path = temp.path().join("repo");
    fs::create_dir_all(&repo_path).expect("repo dir should succeed");
    let tracked = repo_path.join("tracked.rs");
    fs::write(&tracked, "const NAME: &str = \"BASELINE\";\n").expect("write should succeed");

    let (repo_id, _) = open_repo(&setup_service, repo_path.clone());
    build_repo(&setup_service, &repo_id);
    wait_for_status(&setup_service, &repo_id, |status| {
        matches!(status.phase, crate::daemon::protocol::RepoPhase::ReadyClean)
    });

    fs::write(&tracked, "const NAME: &str = \"RESTORED_OVERLAY_TOKEN\";\n")
        .expect("rewrite should succeed");
    let dirty = refresh_repo(&setup_service, &repo_id, true);
    assert_exact_dirty_stats(&dirty, 1, 0, 0);
    let _ = wait_for_search_count(&setup_service, &repo_id, "RESTORED_OVERLAY_TOKEN", 1);
    setup_service.shutdown_all();

    let service = DaemonService::new();
    let (repo_id, status) = open_repo(&service, repo_path);
    assert!(
        status.workspace_probe_pending,
        "a deferred open must report the reconcile it still owes"
    );
    // The overlay the previous session persisted is installed at open, so the
    // first search is served from the index instead of waiting for the probe or
    // falling back to a worktree scan.
    let (backend, _) = assert_search_count_now(&service, &repo_id, "RESTORED_OVERLAY_TOKEN", 1);
    assert!(matches!(backend, SearchBackend::IndexedWorkspaceView));
    assert_exact_dirty_stats(&status, 1, 0, 0);

    // A caller that needs authoritative state asks for it, and the refresh both
    // reconciles the worktree and clears the pending flag.
    let refreshed = refresh_repo(&service, &repo_id, false);
    assert!(!refreshed.workspace_probe_pending);
    assert_exact_dirty_stats(&refreshed, 1, 0, 0);
}

#[test]
fn opening_legacy_snapshot_without_base_shard_is_missing_index() {
    let _serial = daemon_test_serial();
    let setup_service = DaemonService::new();
    let temp = tempdir().expect("temp dir should succeed");
    let repo_path = temp.path().join("repo");
    fs::create_dir_all(&repo_path).expect("repo dir should succeed");
    fs::write(
        repo_path.join("main.rs"),
        "const NAME: &str = \"LEGACY_ONLY\";\n",
    )
    .expect("write should succeed");

    let (repo_id, _) = open_repo(&setup_service, repo_path.clone());
    build_repo(&setup_service, &repo_id);
    wait_for_status(&setup_service, &repo_id, |status| {
        matches!(
            status.phase,
            crate::daemon::protocol::RepoPhase::ReadyClean
                | crate::daemon::protocol::RepoPhase::ReadyDirty
        )
    });

    setup_service.shutdown_all();
    fs::remove_dir_all(repo_path.join(".flashgrep-index-engine"))
        .expect("removing base shard should succeed");

    let service = DaemonService::new();
    let (_, status) = open_repo(&service, repo_path);
    assert!(matches!(
        status.phase,
        crate::daemon::protocol::RepoPhase::MissingBaseSnapshot
    ));
}

#[test]
fn daemon_ignores_corrupted_legacy_generation_when_base_snapshot_shard_exists() {
    let _serial = daemon_test_serial();
    let setup_service = DaemonService::new();
    let temp = tempdir().expect("temp dir should succeed");
    let repo_path = temp.path().join("repo");
    fs::create_dir_all(&repo_path).expect("repo dir should succeed");
    fs::write(
        repo_path.join("main.rs"),
        "const NAME: &str = \"WORKTREE\";\n",
    )
    .expect("write should succeed");

    let (repo_id, _) = open_repo(&setup_service, repo_path.clone());
    build_repo(&setup_service, &repo_id);
    let built = wait_for_status(&setup_service, &repo_id, |status| {
        matches!(
            status.phase,
            crate::daemon::protocol::RepoPhase::ReadyClean
                | crate::daemon::protocol::RepoPhase::ReadyDirty
        )
    });

    let storage_root = PathBuf::from(&built.storage_root);
    let generation = "legacy-corrupted";
    let layout = storage_root.join("generations").join(generation);
    fs::create_dir_all(&layout).expect("legacy generation dir should exist");
    fs::write(storage_root.join("CURRENT"), format!("{generation}\n"))
        .expect("legacy current should exist");
    fs::write(layout.join("docs.bin"), b"corrupted").expect("corrupt docs should succeed");

    setup_service.shutdown_all();

    let service = DaemonService::new();
    let (repo_id, status) = open_repo(&service, repo_path);
    assert!(matches!(
        status.phase,
        crate::daemon::protocol::RepoPhase::ReadyClean
            | crate::daemon::protocol::RepoPhase::ReadyDirty
    ));
    match search_repo(&service, &repo_id, "WORKTREE") {
        Response::SearchCompleted { results, .. } => {
            assert_eq!(results.matched_lines, 1);
        }
        other => panic!("unexpected response: {other:?}"),
    }
}

#[test]
fn glob_lists_paths_without_requiring_index_and_respects_scope_filters() {
    let _serial = daemon_test_serial();
    let service = DaemonService::new();
    let temp = tempdir().expect("temp dir should succeed");
    let repo_path = temp.path().join("repo");
    fs::create_dir_all(repo_path.join("src")).expect("repo dir should succeed");
    fs::create_dir_all(repo_path.join("tests")).expect("repo dir should succeed");
    fs::write(repo_path.join(".gitignore"), "ignored.rs\n").expect("write should succeed");
    let src = repo_path.join("src/lib.rs");
    let test = repo_path.join("tests/lib.rs");
    fs::write(&src, "pub const NAME: &str = \"SRC\";\n").expect("write should succeed");
    fs::write(&test, "pub const NAME: &str = \"TEST\";\n").expect("write should succeed");
    fs::write(
        repo_path.join("ignored.rs"),
        "pub const NAME: &str = \"IGNORED\";\n",
    )
    .expect("write should succeed");
    init_git_repo(&repo_path);
    assert!(std::process::Command::new("git")
        .arg("-C")
        .arg(&repo_path)
        .args(["add", "-f", "ignored.rs"])
        .status()
        .expect("force-adding ignored file should succeed")
        .success());
    git_commit_all(&repo_path, "initial");

    let (repo_id, _) = open_repo(&service, repo_path.clone());

    let src = fs::canonicalize(src).expect("canonicalize should succeed");
    let test = fs::canonicalize(test).expect("canonicalize should succeed");

    match glob_repo(
        &service,
        &repo_id,
        PathScope {
            globs: vec!["*.rs".into()],
            types: vec!["rust".into()],
            ..PathScope::default()
        },
    ) {
        Response::GlobCompleted { paths, .. } => {
            assert_eq!(
                paths,
                vec![
                    fs::canonicalize(repo_path.join("ignored.rs"))
                        .expect("ignored tracked path should canonicalize")
                        .to_string_lossy()
                        .into_owned(),
                    src.to_string_lossy().into_owned(),
                    test.to_string_lossy().into_owned()
                ]
            );
        }
        other => panic!("unexpected response: {other:?}"),
    }

    match glob_repo(
        &service,
        &repo_id,
        PathScope {
            roots: vec![repo_path.join("src")],
            globs: vec!["*.rs".into()],
            ..PathScope::default()
        },
    ) {
        Response::GlobCompleted { paths, .. } => {
            assert_eq!(paths, vec![src.to_string_lossy().into_owned()]);
        }
        other => panic!("unexpected response: {other:?}"),
    }
}

#[test]
fn scope_roots_must_stay_within_repo_boundary() {
    let _serial = daemon_test_serial();
    let service = DaemonService::new();
    let temp = tempdir().expect("temp dir should succeed");
    let repo_path = temp.path().join("repo");
    fs::create_dir_all(repo_path.join("src")).expect("repo dir should succeed");
    fs::write(
        repo_path.join("src/lib.rs"),
        "pub const NAME: &str = \"SRC\";\n",
    )
    .expect("write should succeed");

    let (repo_id, _) = open_repo(&service, repo_path.clone());
    let outside_root = repo_path
        .parent()
        .expect("repo should have parent")
        .to_path_buf();

    let search_error = service
        .handle_request_only(Request::Search {
            params: crate::daemon::protocol::SearchParams {
                repo_id: repo_id.clone(),
                query: query("SRC"),
                scope: PathScope {
                    roots: vec![outside_root.clone()],
                    ..PathScope::default()
                },
            },
        })
        .expect_err("search should reject roots outside repo");
    assert!(search_error
        .to_string()
        .contains("scope root escapes repo boundary"));

    let glob_error = service
        .handle_request_only(Request::Glob {
            params: GlobParams {
                repo_id,
                scope: PathScope {
                    roots: vec![outside_root],
                    ..PathScope::default()
                },
            },
        })
        .expect_err("glob should reject roots outside repo");
    assert!(glob_error
        .to_string()
        .contains("scope root escapes repo boundary"));
}

#[test]
fn async_base_snapshot_build_returns_task_and_completes() {
    let _serial = daemon_test_serial();
    let service = DaemonService::new();
    let temp = tempdir().expect("temp dir should succeed");
    let repo_path = temp.path().join("repo");
    fs::create_dir_all(&repo_path).expect("repo dir should succeed");
    fs::write(repo_path.join("main.rs"), "const NAME: &str = \"HELLO\";\n")
        .expect("write should succeed");

    let (repo_id, status) = open_repo(&service, repo_path);
    assert!(matches!(
        status.phase,
        crate::daemon::protocol::RepoPhase::MissingBaseSnapshot
    ));

    let started = service
        .handle_request_only(Request::BaseSnapshotBuild {
            params: crate::daemon::protocol::RepoRef {
                repo_id: repo_id.clone(),
            },
        })
        .expect("async build should succeed");
    let task_id = match started {
        Response::TaskStarted { task } => {
            assert_eq!(task.workspace_id, repo_id);
            assert!(matches!(
                task.state,
                TaskState::Queued | TaskState::Running | TaskState::Completed
            ));
            task.task_id
        }
        other => panic!("unexpected response: {other:?}"),
    };

    let repeated = service
        .handle_request_only(Request::BaseSnapshotBuild {
            params: crate::daemon::protocol::RepoRef {
                repo_id: repo_id.clone(),
            },
        })
        .expect("repeated async build should reuse the active task");
    match repeated {
        Response::TaskStarted { task } => assert_eq!(task.task_id, task_id),
        other => panic!("unexpected response: {other:?}"),
    }

    let task = wait_for_task_status(&service, &task_id, |task| {
        matches!(task.state, TaskState::Completed)
    });
    assert!(matches!(
        task.kind,
        crate::daemon::protocol::TaskKind::BuildBaseSnapshot
    ));

    let status = wait_for_status(&service, &repo_id, |status| {
        matches!(status.phase, crate::daemon::protocol::RepoPhase::ReadyClean)
            && status.active_task_id.is_none()
    });
    assert!(status.probe_healthy);

    match search_repo(&service, &repo_id, "HELLO") {
        Response::SearchCompleted { results, .. } => {
            assert_eq!(results.matched_lines, 1);
        }
        other => panic!("unexpected response: {other:?}"),
    }
}

#[test]
fn eventual_search_uses_fallback_while_repo_is_still_opening_or_missing_index() {
    let _serial = daemon_test_serial();
    let service = DaemonService::new();
    let temp = tempdir().expect("temp dir should succeed");
    let repo_path = temp.path().join("repo");
    fs::create_dir_all(&repo_path).expect("repo dir should succeed");
    fs::write(repo_path.join("main.rs"), "const NAME: &str = \"HELLO\";\n")
        .expect("write should succeed");
    init_git_repo(&repo_path);
    git_commit_all(&repo_path, "initial");

    let repo_id = match service
        .handle_request_only(Request::OpenRepo {
            params: OpenRepoParams {
                repo_path: repo_path.clone(),
                storage_root: None,
                config: RepoConfig::default(),
                refresh: Default::default(),
            },
        })
        .expect("open repo should succeed")
    {
        Response::RepoOpened { repo_id, .. } => repo_id,
        other => panic!("unexpected response: {other:?}"),
    };

    match search_repo(&service, &repo_id, "HELLO") {
        Response::SearchCompleted {
            backend, results, ..
        } => {
            assert!(matches!(
                backend,
                SearchBackend::RgFallback | SearchBackend::ScanFallback
            ));
            assert_eq!(results.matched_lines, 1);
        }
        other => panic!("unexpected response: {other:?}"),
    }
}

#[test]
fn eventual_search_prefers_current_snapshot_while_repo_is_still_opening() {
    let _serial = daemon_test_serial();
    let setup_service = DaemonService::new();
    let temp = tempdir().expect("temp dir should succeed");
    let repo_path = temp.path().join("repo");
    fs::create_dir_all(&repo_path).expect("repo dir should succeed");
    for index in 0..256 {
        fs::write(
            repo_path.join(format!("file-{index}.rs")),
            format!("const NAME_{index}: &str = \"HELLO\";\n"),
        )
        .expect("write should succeed");
    }

    match ensure_repo(&setup_service, repo_path.clone()) {
        Response::RepoEnsured { status, .. } => {
            assert!(matches!(
                status.phase,
                crate::daemon::protocol::RepoPhase::ReadyClean
                    | crate::daemon::protocol::RepoPhase::ReadyDirty
            ));
            assert!(status.probe_healthy);
        }
        other => panic!("unexpected response: {other:?}"),
    }
    setup_service.shutdown_all();

    let _serial = daemon_test_serial();
    let service = DaemonService::new();
    let (repo_id, status) = match service
        .handle_request_only(Request::OpenRepo {
            params: OpenRepoParams {
                repo_path: repo_path.clone(),
                storage_root: None,
                config: RepoConfig::default(),
                refresh: Default::default(),
            },
        })
        .expect("open repo should succeed")
    {
        Response::RepoOpened { repo_id, status } => (repo_id, status),
        other => panic!("unexpected response: {other:?}"),
    };
    assert!(matches!(
        status.phase,
        crate::daemon::protocol::RepoPhase::ReadyClean
            | crate::daemon::protocol::RepoPhase::ReadyDirty
    ));

    match search_repo(&service, &repo_id, "HELLO") {
        Response::SearchCompleted {
            backend, results, ..
        } => {
            assert!(
                matches!(backend, SearchBackend::IndexedClean),
                "workspace eventual search should keep using the current snapshot, got {backend:?}"
            );
            assert_eq!(results.matched_lines, 256);
        }
        other => panic!("unexpected response: {other:?}"),
    }
}

#[test]
fn eventual_search_keeps_indexed_reads_while_clean_repo_has_pending_reconcile() {
    let _serial = daemon_test_serial();
    let service = DaemonService::new();
    let temp = tempdir().expect("temp dir should succeed");
    let repo_path = temp.path().join("repo");
    fs::create_dir_all(&repo_path).expect("repo dir should succeed");
    fs::write(
        repo_path.join("tracked.rs"),
        "const NAME: &str = \"BASE_PENDING\";\n",
    )
    .expect("write should succeed");

    let (repo_id, _) = open_repo(&service, repo_path);
    build_repo(&service, &repo_id);

    let status = wait_for_status(&service, &repo_id, |status| {
        matches!(status.phase, crate::daemon::protocol::RepoPhase::ReadyClean)
    });
    assert_exact_dirty_stats(&status, 0, 0, 0);

    mark_workspace_probe_pending(&service, &repo_id);

    match search_repo(&service, &repo_id, "BASE_PENDING") {
        Response::SearchCompleted {
            backend,
            results,
            status,
            ..
        } => {
            assert!(matches!(backend, SearchBackend::IndexedClean));
            assert_eq!(results.matched_lines, 1);
            assert!(matches!(
                status.phase,
                crate::daemon::protocol::RepoPhase::ReadyClean
            ));
            assert_exact_dirty_stats(&status, 0, 0, 0);
        }
        other => panic!("unexpected response: {other:?}"),
    }
}

#[test]
fn clean_indexed_search_does_not_schedule_workspace_probe_for_missing_overlay() {
    let _serial = daemon_test_serial();
    let service = DaemonService::new();
    let temp = tempdir().expect("temp dir should succeed");
    let repo_path = temp.path().join("repo");
    fs::create_dir_all(&repo_path).expect("repo dir should succeed");
    fs::write(
        repo_path.join("tracked.rs"),
        "const NAME: &str = \"BASE_NO_OVERLAY_PROBE\";\n",
    )
    .expect("write should succeed");

    let (repo_id, _) = open_repo(&service, repo_path);
    build_repo(&service, &repo_id);

    let status = wait_for_status(&service, &repo_id, |status| {
        matches!(status.phase, crate::daemon::protocol::RepoPhase::ReadyClean)
            && status.dirty_files.modified == 0
            && status.dirty_files.deleted == 0
            && status.dirty_files.new == 0
    });
    assert_exact_dirty_stats(&status, 0, 0, 0);
    // Clear now publishes an empty generation to preserve old reader backing
    // files. Explicitly remove the reader to exercise this test's missing case.
    service
        .repos
        .drop_workspace_overlay_reader_for_tests(&repo_id)
        .unwrap();

    match search_repo(&service, &repo_id, "BASE_NO_OVERLAY_PROBE") {
        Response::SearchCompleted {
            backend,
            results,
            status,
            ..
        } => {
            assert!(matches!(backend, SearchBackend::IndexedClean));
            assert_eq!(results.matched_lines, 1);
            assert!(matches!(
                status.phase,
                crate::daemon::protocol::RepoPhase::ReadyClean
            ));
        }
        other => panic!("unexpected response: {other:?}"),
    }

    assert!(
        !service
            .repos
            .workspace_probe_pending_for_tests(&repo_id)
            .expect("workspace probe pending check should succeed"),
        "clean indexed search should not schedule a probe solely because overlay is absent"
    );
}

#[test]
fn background_reconcile_recovers_filesystem_changes() {
    let _serial = daemon_test_serial();
    let service = DaemonService::new();
    let temp = tempdir().expect("temp dir should succeed");
    let repo_path = temp.path().join("repo");
    fs::create_dir_all(&repo_path).expect("repo dir should succeed");
    init_git_repo(&repo_path);
    fs::write(
        repo_path.join("tracked.rs"),
        "const NAME: &str = \"BASE_GIT_PENDING\";\n",
    )
    .expect("write should succeed");
    git_commit_all(&repo_path, "initial");

    let (repo_id, _) = open_repo(&service, repo_path);
    build_repo(&service, &repo_id);
    let ready = wait_for_status(&service, &repo_id, |status| {
        matches!(status.phase, crate::daemon::protocol::RepoPhase::ReadyClean)
    });
    assert_eq!(ready.dirty_files.modified, 0);
    assert_eq!(ready.dirty_files.deleted, 0);
    assert_eq!(ready.dirty_files.new, 0);

    mark_workspace_probe_pending(&service, &repo_id);

    let settled = wait_for_status(&service, &repo_id, |status| {
        matches!(status.phase, crate::daemon::protocol::RepoPhase::ReadyClean)
            && !service
                .repos
                .workspace_probe_pending_for_tests(&repo_id)
                .expect("workspace probe pending check should succeed")
    });
    assert_eq!(settled.dirty_files.modified, 0);
    assert_eq!(settled.dirty_files.deleted, 0);
    assert_eq!(settled.dirty_files.new, 0);
}

#[test]
fn jsonrpc_initialize_and_ping_use_v2_envelope() {
    let _serial = daemon_test_serial();
    let service = DaemonService::new();

    let initialize = service.handle(RequestEnvelope {
        jsonrpc: "2.0".into(),
        id: Some(1),
        request: Request::Initialize {
            params: InitializeParams::default(),
        },
    });
    assert_eq!(initialize.jsonrpc, "2.0");
    assert_eq!(initialize.id, Some(1));
    assert!(initialize.error.is_none());
    match initialize.result.expect("initialize result should exist") {
        Response::InitializeResult {
            protocol_version,
            capabilities,
            ..
        } => {
            assert_eq!(protocol_version, 1);
            assert!(capabilities.workspace_open);
            assert!(capabilities.search_query);
        }
        other => panic!("unexpected response: {other:?}"),
    }

    let ping = service.handle(RequestEnvelope {
        jsonrpc: "2.0".into(),
        id: Some(2),
        request: Request::Ping,
    });
    assert_eq!(ping.jsonrpc, "2.0");
    assert_eq!(ping.id, Some(2));
    match ping.result.expect("ping result should exist") {
        Response::Pong { now_unix_secs } => {
            assert!(now_unix_secs > 0);
        }
        other => panic!("unexpected response: {other:?}"),
    }
}

#[test]
fn ensure_repo_builds_missing_index_once() {
    let _serial = daemon_test_serial();
    let service = DaemonService::new();
    let temp = tempdir().expect("temp dir should succeed");
    let repo_path = temp.path().join("repo");
    fs::create_dir_all(&repo_path).expect("repo dir should succeed");
    fs::write(
        repo_path.join("main.rs"),
        "const NAME: &str = \"WORKTREE\";\n",
    )
    .expect("write should succeed");

    match ensure_repo(&service, repo_path.clone()) {
        Response::RepoEnsured {
            repo_id,
            indexed_docs,
            status,
        } => {
            assert_eq!(
                repo_id,
                fs::canonicalize(&repo_path)
                    .expect("repo should canonicalize")
                    .to_string_lossy()
            );
            assert_eq!(indexed_docs, Some(1));
            assert!(matches!(
                status.phase,
                crate::daemon::protocol::RepoPhase::ReadyClean
                    | crate::daemon::protocol::RepoPhase::ReadyDirty
            ));
        }
        other => panic!("unexpected response: {other:?}"),
    }

    match ensure_repo(&service, repo_path) {
        Response::RepoEnsured {
            indexed_docs,
            status,
            ..
        } => {
            assert_eq!(indexed_docs, None);
            assert!(matches!(
                status.phase,
                crate::daemon::protocol::RepoPhase::ReadyClean
                    | crate::daemon::protocol::RepoPhase::ReadyDirty
            ));
        }
        other => panic!("unexpected response: {other:?}"),
    }
}

#[test]
fn failed_base_snapshot_build_hands_the_repo_phase_back() {
    let _serial = daemon_test_serial();
    let service = DaemonService::new();
    let temp = tempdir().expect("temp dir should succeed");
    let repo_path = temp.path().join("repo");
    fs::create_dir_all(&repo_path).expect("repo dir should succeed");
    fs::write(repo_path.join("main.rs"), "const NAME: &str = \"HELLO\";\n")
        .expect("write should succeed");

    let (repo_id, _) = open_repo(&service, repo_path.clone());

    // A missing Git repository is now a supported filesystem workspace.
    // Instead keep a Git HEAD but point it at an unavailable object, so the
    // selected Git base build must fail rather than invent a source snapshot.
    fs::write(
        repo_path.join(".git/HEAD"),
        "1111111111111111111111111111111111111111\n",
    )
    .expect("writing broken HEAD should succeed");

    let started = service
        .handle_request_only(Request::BaseSnapshotBuild {
            params: crate::daemon::protocol::RepoRef {
                repo_id: repo_id.clone(),
            },
        })
        .expect("async build should start");
    let task_id = match started {
        Response::TaskStarted { task } => task.task_id,
        other => panic!("unexpected response: {other:?}"),
    };

    let task = wait_for_task_status(&service, &task_id, |task| {
        matches!(task.state, TaskState::Failed)
    });
    assert!(task.error.is_some(), "failed build should record an error");

    // The phase must go back to what is actually on disk. Leaving it on
    // `BuildingBaseSnapshot` with no task behind it strands the repo: the
    // maintenance probe and every build entry point are gated on the phase.
    let status = get_status(&service, &repo_id);
    assert!(
        status.active_task_id.is_none(),
        "failed build should clear the active task"
    );
    assert!(
        matches!(
            status.phase,
            crate::daemon::protocol::RepoPhase::MissingBaseSnapshot
        ),
        "failed build should hand the phase back, got {:?}",
        status.phase
    );
    assert!(
        status.last_error.is_some(),
        "failed build should surface the error"
    );
}

#[test]
fn stranded_build_phase_recovers_without_a_task_to_finish_it() {
    let _serial = daemon_test_serial();
    let service = DaemonService::new();
    let temp = tempdir().expect("temp dir should succeed");
    let repo_path = temp.path().join("repo");
    fs::create_dir_all(&repo_path).expect("repo dir should succeed");
    fs::write(repo_path.join("main.rs"), "const NAME: &str = \"HELLO\";\n")
        .expect("write should succeed");

    let (repo_id, _) = open_repo(&service, repo_path.clone());
    build_repo(&service, &repo_id);
    wait_for_status(&service, &repo_id, |status| {
        matches!(
            status.phase,
            crate::daemon::protocol::RepoPhase::ReadyClean
                | crate::daemon::protocol::RepoPhase::ReadyDirty
        )
    });

    strand_repo_phase(
        &service,
        &repo_id,
        crate::daemon::repo::RepoPhase::BuildingBaseSnapshot,
        true,
    );

    // Nothing is going to finish this build, so only the maintenance probe can
    // rescue the repo. It has to be willing to run in a phase it does not
    // normally probe in, otherwise the repo is stuck for good.
    let status = wait_for_status(&service, &repo_id, |status| {
        matches!(
            status.phase,
            crate::daemon::protocol::RepoPhase::ReadyClean
                | crate::daemon::protocol::RepoPhase::ReadyDirty
        )
    });
    assert!(status.active_task_id.is_none());
}

#[test]
fn stranded_repo_without_a_base_snapshot_is_rebuilt_on_ensure() {
    let _serial = daemon_test_serial();
    let service = DaemonService::new();
    let temp = tempdir().expect("temp dir should succeed");
    let repo_path = temp.path().join("repo");
    fs::create_dir_all(&repo_path).expect("repo dir should succeed");
    fs::write(repo_path.join("main.rs"), "const NAME: &str = \"HELLO\";\n")
        .expect("write should succeed");

    let (repo_id, _) = open_repo(&service, repo_path.clone());
    strand_repo_phase(
        &service,
        &repo_id,
        crate::daemon::repo::RepoPhase::BuildingBaseSnapshot,
        // No probe: this test covers the `ensure_repo` recovery path on its own,
        // and a probe would re-derive the phase before the request is handled.
        false,
    );

    // `ensure_repo` used to build only for `MissingBaseSnapshot`, so a repo
    // stranded mid-build never got its index back and every search fell through
    // to the `rg` fallback.
    match ensure_repo(&service, repo_path) {
        Response::RepoEnsured {
            indexed_docs,
            status,
            ..
        } => {
            assert_eq!(indexed_docs, Some(1));
            assert!(matches!(
                status.phase,
                crate::daemon::protocol::RepoPhase::ReadyClean
                    | crate::daemon::protocol::RepoPhase::ReadyDirty
            ));
        }
        other => panic!("unexpected response: {other:?}"),
    }
}

#[test]
fn filesystem_mode_keeps_requested_subdirectory_inside_git() {
    let _serial = daemon_test_serial();
    let temp = tempdir().unwrap();
    let parent = temp.path().join("parent");
    fs::create_dir(&parent).unwrap();
    ensure_git_repo_with_head(&parent);
    let root = parent.join("subdirectory");
    fs::create_dir(&root).unwrap();
    fs::write(parent.join("outside.rs"), "SCOPED_MODE_TOKEN\n").unwrap();
    fs::write(root.join("inside.rs"), "SCOPED_MODE_TOKEN\n").unwrap();
    let service = DaemonService::new();
    let Response::RepoOpened { repo_id, .. } = service
        .handle_request_only(Request::OpenRepo {
            params: OpenRepoParams {
                repo_path: root.clone(),
                storage_root: None,
                config: RepoConfig {
                    git_mode: crate::config::GitMode::Filesystem,
                    ..Default::default()
                },
                refresh: Default::default(),
            },
        })
        .unwrap()
    else {
        panic!("open response")
    };
    assert_eq!(PathBuf::from(&repo_id), fs::canonicalize(&root).unwrap());
    build_repo(&service, &repo_id);
    let Response::SearchCompleted {
        backend, results, ..
    } = search_repo(&service, &repo_id, "SCOPED_MODE_TOKEN")
    else {
        panic!("search response")
    };
    assert!(matches!(
        backend,
        SearchBackend::IndexedClean | SearchBackend::IndexedWorkspaceView
    ));
    assert_eq!(results.searches_with_match, 1);
    assert!(!root.join(".gitignore").exists());
    service.shutdown_all();
}

#[test]
fn filesystem_mode_works_without_a_git_program() {
    let _serial = daemon_test_serial();
    for force_filesystem in [false, true] {
        let temp = tempdir().unwrap();
        let root = temp.path().join("repo");
        fs::create_dir_all(&root).unwrap();
        if force_filesystem {
            fs::create_dir_all(root.join(".git/objects")).unwrap();
            fs::write(root.join(".git/HEAD"), "ref: refs/heads/unborn\n").unwrap();
            fs::write(root.join(".git/objects/fake"), "NO_GIT_EXECUTABLE_TOKEN\n").unwrap();
        }
        fs::write(root.join("source.rs"), "NO_GIT_EXECUTABLE_TOKEN\n").unwrap();
        let service = DaemonService::new();
        let Response::RepoOpened { repo_id, .. } = service
            .handle_request_only(Request::OpenRepo {
                params: OpenRepoParams {
                    repo_path: root,
                    storage_root: None,
                    config: RepoConfig {
                        git_mode: if force_filesystem {
                            crate::config::GitMode::Filesystem
                        } else {
                            crate::config::GitMode::Auto
                        },
                        corpus_mode: crate::daemon::protocol::CorpusModeConfig::NoIgnore,
                        include_hidden: true,
                        ..Default::default()
                    },
                    refresh: Default::default(),
                },
            })
            .unwrap()
        else {
            panic!("open response")
        };
        build_repo(&service, &repo_id);
        let Response::SearchCompleted {
            backend, results, ..
        } = search_repo(&service, &repo_id, "NO_GIT_EXECUTABLE_TOKEN")
        else {
            panic!("search response")
        };
        assert!(matches!(
            backend,
            SearchBackend::IndexedClean | SearchBackend::IndexedWorkspaceView
        ));
        assert_eq!(
            results.searches_with_match, 1,
            "Git metadata must not enter the corpus"
        );
        service.shutdown_all();
    }
}

#[test]
#[cfg(unix)]
fn workspace_symlink_policy_matches_across_git_modes_and_refreshes() {
    use std::os::unix::fs::symlink;
    let _serial = daemon_test_serial();
    for mode in 0..4 {
        let temp = tempdir().unwrap();
        let repo_path = temp.path().join("repo");
        let outside = temp.path().join("outside");
        fs::create_dir_all(repo_path.join("nested")).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("file.rs"), "OUTSIDE_SYMLINK_TOKEN\n").unwrap();
        fs::write(repo_path.join("file.rs"), "REGULAR_SYMLINK_TOKEN\n").unwrap();
        fs::write(repo_path.join("nested/file.rs"), "REGULAR_SYMLINK_TOKEN\n").unwrap();
        symlink(outside.join("file.rs"), repo_path.join("linked.rs")).unwrap();
        symlink(outside.join("missing.rs"), repo_path.join("broken.rs")).unwrap();
        if mode != 0 {
            init_git_repo(&repo_path);
            if mode >= 2 {
                git_commit_all(&repo_path, "initial regular files and links");
            }
        }
        let service = DaemonService::new();
        let Response::RepoEnsured { repo_id, .. } = service
            .handle_request_only(Request::EnsureRepo {
                params: EnsureRepoParams {
                    repo_path: repo_path.clone(),
                    storage_root: Some(temp.path().join("index")),
                    config: RepoConfig {
                        git_mode: if mode == 3 {
                            crate::config::GitMode::Filesystem
                        } else {
                            crate::config::GitMode::Auto
                        },
                        ..Default::default()
                    },
                    refresh: Default::default(),
                },
            })
            .unwrap()
        else {
            panic!("ensure response")
        };
        let check = |token, count| {
            let Response::SearchCompleted { results, .. } = search_repo(&service, &repo_id, token)
            else {
                panic!("search response")
            };
            assert_eq!(results.searches_with_match, count, "mode {mode}: {token}");
        };
        refresh_repo(&service, &repo_id, true);
        check("REGULAR_SYMLINK_TOKEN", 2);
        check("OUTSIDE_SYMLINK_TOKEN", 0);
        fs::remove_file(repo_path.join("file.rs")).unwrap();
        symlink(outside.join("file.rs"), repo_path.join("file.rs")).unwrap();
        fs::remove_dir_all(repo_path.join("nested")).unwrap();
        symlink(&outside, repo_path.join("nested")).unwrap();
        let root = fs::canonicalize(&repo_path).unwrap();
        assert_eq!(
            service
                .repos
                .candidate_dirty_stats_for_tests(
                    &repo_id,
                    &[root.join("file.rs"), root.join("nested")]
                )
                .unwrap(),
            (0, 2, 0)
        );
        refresh_repo(&service, &repo_id, true);
        check("REGULAR_SYMLINK_TOKEN", 0);
        check("OUTSIDE_SYMLINK_TOKEN", 0);
        fs::remove_file(repo_path.join("file.rs")).unwrap();
        fs::remove_file(repo_path.join("nested")).unwrap();
        fs::create_dir(repo_path.join("nested")).unwrap();
        fs::write(repo_path.join("file.rs"), "REGULAR_SYMLINK_TOKEN\n").unwrap();
        fs::write(repo_path.join("nested/file.rs"), "REGULAR_SYMLINK_TOKEN\n").unwrap();
        refresh_repo(&service, &repo_id, true);
        check("REGULAR_SYMLINK_TOKEN", 2);
        check("OUTSIDE_SYMLINK_TOKEN", 0);
        service.shutdown_all();
    }
}
