#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::{
    fs,
    io::ErrorKind,
    net::TcpListener,
    path::PathBuf,
    process::Command,
    sync::{Arc, Barrier},
    thread,
};

use flashgrep::daemon::{
    daemon_state_file_path,
    protocol::{
        EnsureRepoParams, GlobParams, OpenRepoParams, PathScope, QuerySpec, RepoConfig,
        SearchParams,
    },
    DaemonClient, ManagedDaemonClient,
};
use tempfile::tempdir;

fn supports_managed_daemon_tests() -> bool {
    match TcpListener::bind("127.0.0.1:0") {
        Ok(listener) => {
            drop(listener);
            true
        }
        Err(error) if error.kind() == ErrorKind::PermissionDenied => {
            eprintln!("skipping managed daemon test in restricted environment: {error}");
            false
        }
        Err(error) => panic!("failed to probe managed daemon test support: {error}"),
    }
}

fn ensure_git_repo_with_head(repo_path: &std::path::Path) {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo_path)
        .args(["rev-parse", "--show-toplevel"])
        .stderr(std::process::Stdio::null())
        .output()
        .expect("git rev-parse should run");
    let git_root = if output.status.success() {
        let path = String::from_utf8(output.stdout).expect("git root should decode");
        PathBuf::from(path.trim())
    } else {
        Command::new("git")
            .arg("-C")
            .arg(repo_path)
            .args(["init", "-q"])
            .status()
            .expect("git init should succeed");
        Command::new("git")
            .arg("-C")
            .arg(repo_path)
            .args(["config", "user.email", "test@example.com"])
            .status()
            .expect("git config should succeed");
        Command::new("git")
            .arg("-C")
            .arg(repo_path)
            .args(["config", "user.name", "Test User"])
            .status()
            .expect("git config should succeed");
        repo_path.to_path_buf()
    };

    let has_head = Command::new("git")
        .arg("-C")
        .arg(&git_root)
        .args(["rev-parse", "--verify", "HEAD^{commit}"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .expect("git rev-parse should run")
        .success();
    if !has_head {
        Command::new("git")
            .arg("-C")
            .arg(&git_root)
            .args(["add", "."])
            .status()
            .expect("git add should succeed");
        Command::new("git")
            .arg("-C")
            .arg(&git_root)
            .args(["commit", "--allow-empty", "-qm", "initial"])
            .status()
            .expect("git commit should succeed");
    }
}

#[test]
fn managed_client_spawns_ensures_and_searches() {
    if !supports_managed_daemon_tests() {
        return;
    }
    let temp = tempdir().expect("temp dir should succeed");
    let repo_path = temp.path().join("repo");
    fs::create_dir_all(&repo_path).expect("repo dir should succeed");
    fs::write(repo_path.join("main.rs"), "const NAME: &str = \"HELLO\";\n")
        .expect("write should succeed");
    ensure_git_repo_with_head(&repo_path);

    let managed = ManagedDaemonClient::new().with_daemon_program(env!("CARGO_BIN_EXE_flashgrep"));
    let ensure = managed
        .ensure_repo(EnsureRepoParams {
            repo_path: repo_path.clone(),
            storage_root: None,
            config: RepoConfig::default(),
            refresh: Default::default(),
        })
        .expect("ensure should succeed");
    assert_eq!(ensure.indexed_docs, Some(1));
    assert!(matches!(
        ensure.status.phase,
        flashgrep::daemon::protocol::RepoPhase::ReadyClean
            | flashgrep::daemon::protocol::RepoPhase::ReadyDirty
    ));

    let search = managed
        .search(
            EnsureRepoParams {
                repo_path,
                storage_root: None,
                config: RepoConfig::default(),
                refresh: Default::default(),
            },
            SearchParams {
                repo_id: String::new(),
                query: QuerySpec {
                    freshness: Default::default(),
                    pattern: "HELLO".into(),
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
                    search_mode: flashgrep::daemon::protocol::SearchModeConfig::CountOnly,
                },
                scope: PathScope::default(),
            },
        )
        .expect("search should succeed");

    match search {
        flashgrep::daemon::protocol::Response::SearchCompleted {
            backend,
            results,
            status,
            ..
        } => {
            assert!(matches!(
                backend,
                flashgrep::daemon::protocol::SearchBackend::IndexedClean
            ));
            assert_eq!(results.matched_lines, 1);
            assert!(matches!(
                status.phase,
                flashgrep::daemon::protocol::RepoPhase::ReadyClean
                    | flashgrep::daemon::protocol::RepoPhase::ReadyDirty
            ));
        }
        other => panic!("unexpected response: {other:?}"),
    }

    let client = DaemonClient::new(ensure.addr);
    client
        .send(flashgrep::daemon::protocol::Request::Shutdown)
        .expect("shutdown should succeed");
}

#[test]
fn managed_client_reuses_single_daemon_under_concurrent_ensure() {
    if !supports_managed_daemon_tests() {
        return;
    }
    let temp = tempdir().expect("temp dir should succeed");
    let repo_path = temp.path().join("repo");
    fs::create_dir_all(&repo_path).expect("repo dir should succeed");
    fs::write(repo_path.join("main.rs"), "const NAME: &str = \"HELLO\";\n")
        .expect("write should succeed");
    ensure_git_repo_with_head(&repo_path);

    let ensure_params = EnsureRepoParams {
        repo_path: repo_path.clone(),
        storage_root: None,
        config: RepoConfig::default(),
        refresh: Default::default(),
    };
    let state_file =
        daemon_state_file_path(&ensure_params).expect("state file path should resolve");
    let managed =
        Arc::new(ManagedDaemonClient::new().with_daemon_program(env!("CARGO_BIN_EXE_flashgrep")));
    let barrier = Arc::new(Barrier::new(4));

    let handles = (0..4)
        .map(|_| {
            let managed = Arc::clone(&managed);
            let barrier = Arc::clone(&barrier);
            let ensure_params = ensure_params.clone();
            thread::spawn(move || {
                barrier.wait();
                managed
                    .ensure_repo(ensure_params)
                    .expect("ensure should succeed")
            })
        })
        .collect::<Vec<_>>();

    let ensured = handles
        .into_iter()
        .map(|handle| handle.join().expect("thread should join"))
        .collect::<Vec<_>>();

    let first = ensured.first().expect("ensured repos should exist");
    assert!(ensured
        .iter()
        .all(|repo| repo.addr == first.addr && repo.repo_id == first.repo_id));
    assert!(!state_file.with_extension("lock").exists());

    let client = DaemonClient::new(first.addr.clone());
    client
        .send(flashgrep::daemon::protocol::Request::Shutdown)
        .expect("shutdown should succeed");
}

/// A cold `connect_stream` starts one daemon, not one per retry.
///
/// The connect holds the startup lock until the daemon answers. It used to release the lock
/// at the end of every pass, so the next pass could spawn a second daemon while the first was
/// still binding; the loser's state file was overwritten and nothing could shut it down again,
/// which leaked a process per cold start and paid for a second process start. Counting spawns
/// through a wrapper keeps that visible on the platforms the wrapper runs on.
#[cfg(unix)]
#[test]
fn managed_connect_spawns_one_daemon_for_a_cold_workspace() {
    use std::os::unix::fs::PermissionsExt;

    if !supports_managed_daemon_tests() {
        return;
    }
    let temp = tempdir().expect("temp dir should succeed");
    let repo_path = temp.path().join("repo");
    fs::create_dir_all(&repo_path).expect("repo dir should succeed");
    fs::write(repo_path.join("main.rs"), "const NAME: &str = \"COLD\";\n")
        .expect("write should succeed");
    ensure_git_repo_with_head(&repo_path);

    let spawn_log = temp.path().join("spawns.log");
    let wrapper = temp.path().join("daemon-wrapper.sh");
    fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nprintf 'spawn\\n' >> '{}'\nexec '{}' \"$@\"\n",
            spawn_log.display(),
            env!("CARGO_BIN_EXE_flashgrep"),
        ),
    )
    .expect("wrapper should be written");
    let mut permissions = fs::metadata(&wrapper)
        .expect("wrapper metadata should be available")
        .permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&wrapper, permissions).expect("wrapper should be executable");

    let managed = ManagedDaemonClient::new().with_daemon_program(wrapper.into_os_string());
    let open_params = OpenRepoParams {
        repo_path,
        storage_root: None,
        config: RepoConfig::default(),
        refresh: Default::default(),
    };
    let (_stream, _opened) = managed
        .connect_stream(&open_params)
        .expect("cold connect should start a daemon");

    let opened = managed
        .open_repo(open_params)
        .expect("the daemon the connect started should answer");
    let spawns = fs::read_to_string(&spawn_log).expect("spawn log should be readable");
    let client = DaemonClient::new(opened.addr);
    client
        .send(flashgrep::daemon::protocol::Request::Shutdown)
        .expect("shutdown should succeed");

    assert_eq!(
        spawns.lines().count(),
        1,
        "a cold connect should start exactly one daemon, spawned: {spawns}"
    );
}

#[test]
fn managed_state_file_uses_git_root_for_repo_subdirectory() {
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

    let root_state_file = daemon_state_file_path(&EnsureRepoParams {
        repo_path: repo_path.clone(),
        storage_root: None,
        config: RepoConfig::default(),
        refresh: Default::default(),
    })
    .expect("root state file should resolve");
    let subdir_state_file = daemon_state_file_path(&EnsureRepoParams {
        repo_path: src_path,
        storage_root: None,
        config: RepoConfig::default(),
        refresh: Default::default(),
    })
    .expect("subdir state file should resolve");

    assert_eq!(subdir_state_file, root_state_file);
    assert_eq!(
        root_state_file,
        fs::canonicalize(repo_path)
            .expect("repo should canonicalize")
            .join(".flashgrep-index-engine")
            .join("daemon-state.json")
    );
}

#[test]
fn managed_subdirectory_request_reuses_the_root_daemon() {
    if !supports_managed_daemon_tests() {
        return;
    }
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

    let managed = ManagedDaemonClient::new().with_daemon_program(env!("CARGO_BIN_EXE_flashgrep"));
    let root = managed
        .ensure_repo(EnsureRepoParams {
            repo_path: repo_path.clone(),
            storage_root: None,
            config: RepoConfig::default(),
            refresh: Default::default(),
        })
        .expect("root ensure should succeed");
    let subdir = managed
        .ensure_repo(EnsureRepoParams {
            repo_path: src_path.clone(),
            storage_root: None,
            config: RepoConfig::default(),
            refresh: Default::default(),
        })
        .expect("subdirectory ensure should succeed");

    assert_eq!(subdir.addr, root.addr, "one daemon serves the worktree");
    assert_eq!(subdir.repo_id, root.repo_id);
    assert_eq!(
        root.repo_id,
        fs::canonicalize(&repo_path)
            .expect("repo should canonicalize")
            .to_string_lossy()
    );
    assert!(
        !src_path.join(".flashgrep-index-engine").exists(),
        "a subdirectory request must not create a second workspace"
    );

    DaemonClient::new(root.addr)
        .send(flashgrep::daemon::protocol::Request::Shutdown)
        .expect("shutdown should succeed");
}

#[test]
fn managed_client_glob_uses_daemon_protocol_scope() {
    if !supports_managed_daemon_tests() {
        return;
    }
    let temp = tempdir().expect("temp dir should succeed");
    let repo_path = temp.path().join("repo");
    fs::create_dir_all(repo_path.join("src")).expect("repo dir should succeed");
    fs::create_dir_all(repo_path.join("tests")).expect("repo dir should succeed");
    fs::write(repo_path.join(".gitignore"), "ignored.rs\n").expect("write should succeed");
    let src = repo_path.join("src/lib.rs");
    fs::write(&src, "const NAME: &str = \"HELLO\";\n").expect("write should succeed");
    fs::write(
        repo_path.join("tests/lib.rs"),
        "const NAME: &str = \"TEST\";\n",
    )
    .expect("write should succeed");
    fs::write(
        repo_path.join("ignored.rs"),
        "const NAME: &str = \"IGNORED\";\n",
    )
    .expect("write should succeed");
    ensure_git_repo_with_head(&repo_path);

    let managed = ManagedDaemonClient::new().with_daemon_program(env!("CARGO_BIN_EXE_flashgrep"));
    let params = EnsureRepoParams {
        repo_path: repo_path.clone(),
        storage_root: None,
        config: RepoConfig::default(),
        refresh: Default::default(),
    };
    let ensured = managed
        .ensure_repo(params.clone())
        .expect("ensure workspace");
    let response = managed
        .glob(
            params,
            GlobParams {
                repo_id: String::new(),
                scope: PathScope {
                    roots: vec![repo_path.join("src")],
                    globs: vec!["*.rs".into()],
                    ..PathScope::default()
                },
            },
        )
        .expect("glob should succeed");

    match response {
        flashgrep::daemon::protocol::Response::GlobCompleted {
            repo_id,
            paths,
            status,
        } => {
            assert_eq!(
                paths,
                vec![fs::canonicalize(src)
                    .expect("canonicalize should succeed")
                    .to_string_lossy()
                    .into_owned()]
            );
            assert_eq!(repo_id, status.repo_id);
        }
        other => panic!("unexpected response: {other:?}"),
    }
    DaemonClient::new(ensured.addr)
        .send(flashgrep::daemon::protocol::Request::Shutdown)
        .expect("shutdown should succeed");
}

#[test]
fn managed_client_can_open_without_ensuring_index() {
    if !supports_managed_daemon_tests() {
        return;
    }
    let temp = tempdir().expect("temp dir should succeed");
    let repo_path = temp.path().join("repo");
    fs::create_dir_all(&repo_path).expect("repo dir should succeed");
    fs::write(repo_path.join("main.rs"), "const NAME: &str = \"HELLO\";\n")
        .expect("write should succeed");
    ensure_git_repo_with_head(&repo_path);

    let managed = ManagedDaemonClient::new().with_daemon_program(env!("CARGO_BIN_EXE_flashgrep"));
    let opened = managed
        .open_repo(OpenRepoParams {
            repo_path,
            storage_root: None,
            config: RepoConfig::default(),
            refresh: Default::default(),
        })
        .expect("open should succeed");
    assert!(matches!(
        opened.status.phase,
        flashgrep::daemon::protocol::RepoPhase::Opening
            | flashgrep::daemon::protocol::RepoPhase::MissingBaseSnapshot
            | flashgrep::daemon::protocol::RepoPhase::ReadyClean
            | flashgrep::daemon::protocol::RepoPhase::ReadyDirty
    ));

    let client = DaemonClient::new(opened.addr);
    client
        .send(flashgrep::daemon::protocol::Request::Shutdown)
        .expect("shutdown should succeed");
}

#[test]
fn warm_restart_serves_the_restored_view_and_then_settles() {
    if !supports_managed_daemon_tests() {
        return;
    }
    let temp = tempdir().expect("temp dir should succeed");
    let repo_path = temp.path().join("repo");
    fs::create_dir_all(&repo_path).expect("repo dir should succeed");
    fs::write(repo_path.join("main.rs"), "const NAME: &str = \"HELLO\";\n")
        .expect("write should succeed");
    ensure_git_repo_with_head(&repo_path);

    let params = EnsureRepoParams {
        repo_path: repo_path.clone(),
        storage_root: None,
        config: RepoConfig::default(),
        refresh: Default::default(),
    };
    let managed = ManagedDaemonClient::new().with_daemon_program(env!("CARGO_BIN_EXE_flashgrep"));
    let first = managed
        .ensure_repo(params.clone())
        .expect("first ensure should succeed");
    let first_view = first.status.view.expect("a built repo has a view");
    assert!(
        matches!(first_view.probe_interval_ms, 100 | 300_000),
        "the cadence is the watcher backstop or the poll fallback, got {}",
        first_view.probe_interval_ms
    );
    DaemonClient::new(first.addr)
        .send(flashgrep::daemon::protocol::Request::Shutdown)
        .expect("shutdown should succeed");

    // Second daemon on the same storage: the index is published, so the view comes off
    // disk and the worktree walk is owed rather than paid before the first answer.
    let restarted = managed
        .ensure_repo(params.clone())
        .expect("restart should succeed");
    assert_eq!(restarted.indexed_docs, None);
    let restarted_view = restarted.status.view.expect("a restored repo has a view");
    if restarted_view.view_age_ms.is_none() {
        assert!(
            restarted_view.refreshing,
            "a view with no age is a restored view whose probe is still owed"
        );
    }

    let client = DaemonClient::new(restarted.addr.clone());
    let search = |client: &DaemonClient| {
        client
            .search(SearchParams {
                repo_id: restarted.repo_id.clone(),
                query: QuerySpec {
                    freshness: Default::default(),
                    pattern: "HELLO".into(),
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
                    search_mode: flashgrep::daemon::protocol::SearchModeConfig::CountOnly,
                },
                scope: PathScope::default(),
            })
            .expect("search should succeed")
    };
    match search(&client) {
        flashgrep::daemon::protocol::Response::SearchCompleted {
            backend, results, ..
        } => {
            assert!(
                !matches!(
                    backend,
                    flashgrep::daemon::protocol::SearchBackend::ScanFallback
                ),
                "a warm start answers from the restored view, not a scan"
            );
            assert_eq!(results.matched_lines, 1);
        }
        other => panic!("unexpected response: {other:?}"),
    }

    let settled = (0..400)
        .find_map(|_| {
            match client
                .get_repo_status(restarted.repo_id.clone())
                .expect("status should succeed")
            {
                flashgrep::daemon::protocol::Response::RepoStatus { status } => status
                    .view
                    .filter(|view| !view.refreshing && view.view_age_ms.is_some()),
                other => panic!("unexpected response: {other:?}"),
            }
            .or_else(|| {
                thread::sleep(std::time::Duration::from_millis(20));
                None
            })
        })
        .expect("the owed probe should land");
    assert!(settled.probe_interval_ms > 0);

    client
        .send(flashgrep::daemon::protocol::Request::Shutdown)
        .expect("shutdown should succeed");
}

#[test]
fn cli_search_renders_scoped_live_results_and_reports_regex_errors() {
    let root = tempdir().unwrap();
    fs::create_dir(root.path().join("src")).unwrap();
    fs::write(root.path().join("src/lib.rs"), "before\n").unwrap();
    fs::write(root.path().join("lib.rs"), "after\n").unwrap();
    let managed = ManagedDaemonClient::new().with_daemon_program(env!("CARGO_BIN_EXE_flashgrep"));
    let repo = managed
        .ensure_repo(EnsureRepoParams {
            repo_path: root.path().into(),
            storage_root: None,
            config: RepoConfig::default(),
            refresh: Default::default(),
        })
        .unwrap();
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_flashgrep"))
            .args([
                "daemon",
                "search",
                "--addr",
                &repo.addr,
                "--repo-id",
                &repo.repo_id,
                "--freshness",
                "reconciled",
            ])
            .args(args)
            .output()
            .unwrap()
    };
    let renamed = root.path().join("src/renamed file.rs");
    fs::rename(root.path().join("src/lib.rs"), &renamed).unwrap();
    fs::write(&renamed, "skip\r\nAfter AFTER\r\nafter").unwrap();
    let lines = run(&["-i", "-w", "after", "src"]);
    let counts = run(&["-i", "--count-matches", "after", "src"]);
    let missing = run(&["before"]);
    let error = run(&["["]);
    DaemonClient::new(repo.addr)
        .send(flashgrep::daemon::protocol::Request::Shutdown)
        .unwrap();
    for out in [&lines, &counts, &missing] {
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let path = fs::canonicalize(renamed).unwrap();
    let text = String::from_utf8(lines.stdout).unwrap();
    assert_eq!(
        text.lines().collect::<Vec<_>>(),
        [
            format!("{}:2", path.display()),
            format!("{}:3", path.display())
        ]
    );
    let json: serde_json::Value = serde_json::from_slice(&counts.stdout).unwrap();
    assert_eq!(json["result"]["results"]["matched_lines"], 2);
    assert_eq!(json["result"]["results"]["matched_occurrences"], 3);
    assert!(missing.stdout.is_empty());
    assert_eq!(error.status.code(), Some(2));
    assert!(!error.stderr.is_empty());
}
