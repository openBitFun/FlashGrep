use std::{fs, path::Path, thread};

use flashgrep::{
    daemon::{
        protocol::{
            EnsureRepoParams, GitMode, GlobParams, PathScope, QueryFreshness, QuerySpec,
            RepoConfig, RepoRef, Request, Response, SearchModeConfig, SearchParams, SearchResults,
        },
        EmbeddedSearch,
    },
    Result,
};

fn ensure(service: &EmbeddedSearch, root: &Path) -> Result<String> {
    let request = Request::EnsureRepo {
        params: EnsureRepoParams {
            repo_path: root.into(),
            storage_root: None,
            config: RepoConfig {
                git_mode: GitMode::Filesystem,
                ..RepoConfig::default()
            },
            refresh: Default::default(),
        },
    };
    match service.request(request)? {
        Response::RepoEnsured { repo_id, .. } => Ok(repo_id),
        other => panic!("unexpected ensure response {other:?}"),
    }
}

fn params(id: &str, pattern: &str) -> SearchParams {
    SearchParams {
        repo_id: id.into(),
        scope: PathScope::default(),
        query: QuerySpec {
            pattern: pattern.into(),
            patterns: Vec::new(),
            freshness: QueryFreshness::Published,
            search_mode: SearchModeConfig::CountMatches,
            fixed_strings: false,
            multiline: false,
            case_insensitive: false,
            word_regexp: false,
            line_regexp: false,
            dot_matches_new_line: false,
            top_k_tokens: 6,
            global_max_results: None,
            max_count: None,
        },
    }
}

fn search(service: &EmbeddedSearch, params: SearchParams) -> Result<SearchResults> {
    match service.request(Request::Search { params })? {
        Response::SearchCompleted { results, .. } => Ok(results),
        other => panic!("unexpected search response {other:?}"),
    }
}

#[test]
fn scoped_results_follow_batch_edits_across_freshness_and_result_modes() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = fs::canonicalize(temp.path())?;
    fs::create_dir(root.join("src"))?;
    fs::write(root.join("src/main.rs"), "marker\n")?;
    fs::write(root.join("src/obsolete.rs"), "marker\n")?;
    fs::write(root.join("src/notes.md"), "marker\n")?;
    fs::write(root.join("tests.rs"), "marker\n")?;

    let service = EmbeddedSearch::new();
    let id = ensure(&service, &root)?;
    let mut query = params(&id, "marker");
    query.scope = PathScope {
        roots: vec!["src".into()],
        globs: vec!["*.rs".into()],
        ..PathScope::default()
    };
    assert_eq!(search(&service, query.clone())?.matched_lines, 2);

    let renamed = root.join("src/新 name.rs");
    fs::rename(root.join("src/main.rs"), &renamed)?;
    fs::write(&renamed, "skip\r\nMARKER marker\r\nmarkerish\r\nmarker")?;
    fs::remove_file(root.join("src/obsolete.rs"))?;
    let added = root.join("src/added.rs");
    fs::write(&added, "marker\n")?;

    query.query.case_insensitive = true;
    query.query.word_regexp = true;
    for freshness in [
        QueryFreshness::Reconciled,
        QueryFreshness::Published,
        QueryFreshness::Filesystem,
    ] {
        query.query.freshness = freshness;
        let result = search(&service, query.clone())?;
        assert_eq!(
            (result.matched_lines, result.matched_occurrences),
            (3, 4),
            "{freshness:?}"
        );
        let mut counts: Vec<_> = result
            .file_match_counts
            .into_iter()
            .map(|f| (std::path::PathBuf::from(f.path), f.matched_occurrences))
            .collect();
        counts.sort();
        assert_eq!(counts, [(added.clone(), 1), (renamed.clone(), 3)]);
    }

    let Response::GlobCompleted { paths, .. } = service.request(Request::Glob {
        params: GlobParams {
            repo_id: id.clone(),
            scope: query.scope.clone(),
        },
    })?
    else {
        panic!("expected glob result")
    };
    let mut paths: Vec<_> = paths.into_iter().map(std::path::PathBuf::from).collect();
    paths.sort();
    assert_eq!(paths, [added, renamed.clone()]);

    query.query.freshness = QueryFreshness::Published;
    query.scope.roots = vec![renamed.clone()];
    let Response::SearchGroupedLineMatchesCompleted { results, .. } =
        service.request(Request::SearchGroupedLineMatches {
            params: query.clone(),
        })?
    else {
        panic!("expected grouped results")
    };
    assert_eq!(
        results.files,
        [(renamed.to_string_lossy().into_owned(), vec![2, 4])]
    );
    query.query.global_max_results = Some(1);
    let Response::SearchLineMatchesCompactCompleted { results } =
        service.request(Request::SearchLineMatchesCompact { params: query })?
    else {
        panic!("expected compact results")
    };
    assert!(results.limit_reached);
    assert_eq!(
        results.files,
        [(renamed.to_string_lossy().into_owned(), vec![2])]
    );
    service.shutdown();
    Ok(())
}

#[test]
fn workspaces_isolate_concurrent_queries_and_recover_from_close_and_shutdown() -> Result<()> {
    let a = tempfile::tempdir()?;
    let b = tempfile::tempdir()?;
    for (root, text) in [(a.path(), "first"), (b.path(), "second")] {
        fs::write(root.join("same.rs"), text)?;
    }
    let service = EmbeddedSearch::new();
    let first = ensure(&service, a.path())?;
    let second = ensure(&service, b.path())?;
    thread::scope(|scope| {
        let first_query = scope.spawn(|| search(&service, params(&first, "first")));
        let other = search(&service, params(&second, "first"))?;
        assert_eq!(other.matched_lines, 0);
        assert_eq!(
            first_query
                .join()
                .unwrap_or_else(|p| std::panic::resume_unwind(p))?
                .matched_lines,
            1
        );
        Ok::<_, flashgrep::AppError>(())
    })?;
    assert!(search(&service, params(&second, "[")).is_err());
    service.request(Request::CloseRepo {
        params: RepoRef {
            repo_id: first.clone(),
        },
    })?;
    assert!(search(&service, params(&first, "first")).is_err());
    assert_eq!(
        search(&service, params(&second, "second"))?.matched_lines,
        1
    );
    service.shutdown();
    assert!(search(&service, params(&second, "second")).is_err());
    fs::write(b.path().join("same.rs"), "after restart")?;
    let id = ensure(&service, b.path())?;
    let mut query = params(&id, "after restart");
    query.query.freshness = QueryFreshness::Reconciled;
    assert_eq!(search(&service, query)?.matched_lines, 1);
    service.shutdown();
    Ok(())
}

#[test]
fn git_subdirectory_search_tracks_checkout_and_uncommitted_files() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let git = |args: &[&str]| -> Result<()> {
        let output = std::process::Command::new("git")
            .current_dir(root)
            .args(args)
            .output()?;
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    };
    git(&["init", "-q", "-b", "baseline"])?;
    // Exercise real checkouts that convert repository LF to worktree CRLF.
    git(&["config", "core.autocrlf", "true"])?;
    git(&["config", "user.name", "FlashGrep Test"])?;
    git(&["config", "user.email", "test@example.com"])?;
    fs::create_dir(root.join("src"))?;
    fs::write(
        root.join(".gitignore"),
        "/.flashgrep-index-engine/\n*.generated\n",
    )?;
    fs::write(root.join("src/app.rs"), "baseline\n")?;
    fs::write(root.join("outside.rs"), "baseline\n")?;
    git(&["add", "."])?;
    git(&["commit", "-qm", "baseline"])?;
    git(&["checkout", "-qb", "feature"])?;
    git(&["mv", "src/app.rs", "src/feature.rs"])?;
    fs::write(root.join("src/feature.rs"), "on feature\n")?;
    git(&["commit", "-qam", "feature"])?;
    git(&["checkout", "-q", "baseline"])?;

    let service = EmbeddedSearch::new();
    let Response::RepoEnsured { repo_id, .. } = service.request(Request::EnsureRepo {
        params: EnsureRepoParams {
            repo_path: root.join("src"),
            storage_root: None,
            config: RepoConfig::default(),
            refresh: Default::default(),
        },
    })?
    else {
        panic!("expected repo_ensured")
    };
    let occurrences = |pattern: &str| -> Result<usize> {
        let mut q = params(&repo_id, pattern);
        q.query.freshness = QueryFreshness::Reconciled;
        Ok(search(&service, q)?.matched_occurrences)
    };
    assert_eq!(occurrences("baseline")?, 2);
    git(&["checkout", "-q", "feature"])?;
    fs::write(root.join("src/untracked.rs"), "on feature\n")?;
    fs::write(root.join("src/ignored.generated"), "on feature\n")?;
    assert_eq!(occurrences("on feature")?, 2);
    assert_eq!(occurrences("baseline")?, 1);
    git(&["checkout", "-q", "baseline"])?;
    assert_eq!(occurrences("on feature")?, 1);
    assert_eq!(occurrences("baseline")?, 2);
    service.shutdown();
    Ok(())
}

#[path = "embedded/soak.rs"]
mod soak;
