use super::*;
use flashgrep::daemon::protocol::SearchBackend;
use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Barrier,
    },
    time::{Duration, Instant},
};

const READERS: usize = 4;
const EDIT_GROUPS: usize = 8;
const MARKER: &str = "SOAK_LIVE_MARKER";
const ORIGINAL: &str = "// SOAK_LIVE_MARKER\n";
type Hits = Vec<(PathBuf, Vec<usize>)>;

fn source_path(root: &Path, index: usize) -> PathBuf {
    root.join(format!("package-{:04}/src/unit-{index}.rs", index / 512))
}

fn edit_dir(root: &Path, group: usize) -> PathBuf {
    root.join(format!("editable-{group}/src"))
}

fn write_fixture(root: &Path, files: usize) -> Result<usize> {
    let stable = files - EDIT_GROUPS * 3;
    for index in 0..stable {
        let path = source_path(root, index);
        if index % 512 == 0 {
            fs::create_dir_all(path.parent().unwrap())?;
        }
        fs::write(
            path,
            format!(
                "// generated module\npub fn routine_{index:06}_entry() -> usize {{ {index} }}\n"
            ),
        )?;
    }
    for group in 0..EDIT_GROUPS {
        let dir = edit_dir(root, group);
        fs::create_dir_all(&dir)?;
        for name in ["edited.rs", "removed.rs", "original.rs"] {
            fs::write(dir.join(name), ORIGINAL)?;
        }
    }
    Ok(stable)
}

fn change_workspace(root: &Path, dirty: bool) -> Result<()> {
    for group in 0..EDIT_GROUPS {
        let dir = edit_dir(root, group);
        if dirty {
            fs::write(dir.join("edited.rs"), "// header\r\n// SOAK_LIVE_MARKER")?;
            fs::remove_file(dir.join("removed.rs"))?;
            fs::rename(dir.join("original.rs"), dir.join("renamed.rs"))?;
            fs::write(dir.join("added.rs"), "\n\n// SOAK_LIVE_MARKER\n")?;
        } else {
            fs::write(dir.join("edited.rs"), ORIGINAL)?;
            fs::write(dir.join("removed.rs"), ORIGINAL)?;
            fs::rename(dir.join("renamed.rs"), dir.join("original.rs"))?;
            fs::remove_file(dir.join("added.rs"))?;
        }
    }
    Ok(())
}

fn expected_hits(root: &Path, dirty: bool) -> Hits {
    let entries = if dirty {
        [("added.rs", 3), ("edited.rs", 2), ("renamed.rs", 1)]
    } else {
        [("edited.rs", 1), ("original.rs", 1), ("removed.rs", 1)]
    };
    let mut hits = Vec::new();
    for group in 0..EDIT_GROUPS {
        for (name, line) in entries {
            hits.push((edit_dir(root, group).join(name), vec![line]));
        }
    }
    hits.sort_unstable();
    hits
}

fn hits(service: &EmbeddedSearch, query: SearchParams) -> Result<Hits> {
    let Response::SearchGroupedLineMatchesCompleted {
        backend, results, ..
    } = service.request(Request::SearchGroupedLineMatches { params: query })?
    else {
        panic!("expected grouped search results");
    };
    assert!(
        matches!(
            backend,
            SearchBackend::IndexedClean | SearchBackend::IndexedWorkspaceView
        ),
        "unexpected backend {backend:?}"
    );
    assert!(!results.limit_reached);
    let mut files: Hits = results
        .files
        .into_iter()
        .map(|(p, lines)| (p.into(), lines))
        .collect();
    files.sort_unstable();
    Ok(files)
}

struct StopOnDrop<'a>(&'a AtomicBool);
impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

fn exercise(files: usize, duration: Duration) -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = fs::canonicalize(temp.path())?.join("repo");
    let setup = Instant::now();
    let stable = write_fixture(&root, files)?;
    eprintln!("SOAK fixture files={files} elapsed={:?}", setup.elapsed());

    let service = EmbeddedSearch::new();
    let building = Instant::now();
    let Response::RepoEnsured {
        repo_id,
        indexed_docs,
        ..
    } = service.request(Request::EnsureRepo {
        params: EnsureRepoParams {
            repo_path: root.clone(),
            storage_root: Some(temp.path().join("index")),
            config: RepoConfig {
                git_mode: GitMode::Filesystem,
                ..Default::default()
            },
            refresh: flashgrep::daemon::protocol::RefreshPolicyConfig {
                disable_periodic_reconcile: true,
                ..Default::default()
            },
        },
    })?
    else {
        panic!("expected indexed repository");
    };
    assert_eq!(indexed_docs, Some(files));
    eprintln!(
        "SOAK indexed files={files} elapsed={:?}",
        building.elapsed()
    );
    let published = params(&repo_id, MARKER);
    let clean = expected_hits(&root, false);
    let dirty = expected_hits(&root, true);
    assert_eq!(hits(&service, published.clone())?, clean);

    let stop = AtomicBool::new(false);
    let ready = Barrier::new(READERS + 1);
    let counters = [const { AtomicUsize::new(0) }; READERS];
    let started = Instant::now();
    let mut rounds: usize = 0;
    let mut batch_times = Vec::new();
    thread::scope(|scope| -> Result<()> {
        for (reader, counter) in counters.iter().enumerate() {
            let (service, id, root, ready, stop) = (&service, &repo_id, &root, &ready, &stop);
            scope.spawn(move || {
                let _stop = StopOnDrop(stop);
                ready.wait();
                let mut index = reader;
                while !stop.load(Ordering::Acquire) {
                    let path = source_path(root, index);
                    let mut q = params(id, &format!("routine_{index:06}_entry"));
                    if counter.load(Ordering::Relaxed) % 2 == 0 {
                        q.scope.roots.push(path.parent().unwrap().into());
                    }
                    assert_eq!(
                        hits(service, q).unwrap(),
                        [(path, vec![2])],
                        "reader {reader}, index {index}"
                    );
                    counter.fetch_add(1, Ordering::Relaxed);
                    index = (index + 7919) % stable;
                }
            });
        }
        let _stop = StopOnDrop(&stop);
        ready.wait();
        let mut report = Instant::now();
        let mut previous_reads = [0; READERS];
        while rounds < 4 || started.elapsed() < duration {
            assert!(
                !stop.load(Ordering::Acquire),
                "a reader stopped during round {rounds}"
            );
            let changed = rounds % 2 == 0;
            let expected = if changed { &dirty } else { &clean };
            let editing = Instant::now();
            change_workspace(&root, changed)?;
            let mut last_diagnostic = Instant::now();
            loop {
                let actual = hits(&service, published.clone())?;
                if &actual == expected {
                    break;
                }
                if last_diagnostic.elapsed() >= Duration::from_secs(10) {
                    let Response::RepoStatus { status } =
                        service.request(Request::GetRepoStatus {
                            params: RepoRef {
                                repo_id: repo_id.clone(),
                            },
                        })?
                    else {
                        panic!("expected repository status");
                    };
                    eprintln!(
                        "SOAK waiting round={rounds} elapsed_ms={} matched={} progress={:?} pending={} error={:?}",
                        editing.elapsed().as_millis(), actual.len(), status.workspace_progress,
                        status.workspace_probe_pending, status.last_error,
                    );
                    last_diagnostic = Instant::now();
                }
                assert!(
                    editing.elapsed() < Duration::from_secs(300),
                    "round {rounds} failed to converge: expected {expected:?}, observed {actual:?}"
                );
                thread::sleep(Duration::from_millis(100));
            }
            batch_times.push(editing.elapsed());
            rounds += 1;
            if report.elapsed() >= Duration::from_secs(60) {
                let reads = counters.each_ref().map(|c| c.load(Ordering::Relaxed));
                for (reader, &count) in reads.iter().enumerate() {
                    assert!(
                        count > previous_reads[reader],
                        "reader {reader} made no progress over {:?}",
                        report.elapsed()
                    );
                }
                previous_reads = reads;
                eprintln!(
                    "SOAK progress seconds={} rounds={rounds} reads={reads:?}",
                    started.elapsed().as_secs()
                );
                report = Instant::now();
            }
        }
        Ok(())
    })?;
    let reads = counters.map(AtomicUsize::into_inner);
    assert!(reads.iter().all(|&n| n > 0), "per-reader queries {reads:?}");
    let elapsed = started.elapsed();
    eprintln!("SOAK workload complete");
    let mut final_query = published;
    final_query.query.freshness = QueryFreshness::Reconciled;
    assert_eq!(
        hits(&service, final_query)?,
        if rounds % 2 == 1 { dirty } else { clean }
    );
    service.shutdown();
    batch_times.sort_unstable();
    eprintln!(
        "SOAK passed files={files} seconds={} rounds={rounds} reads={reads:?} p95_batch_ms={} max_batch_ms={}",
        elapsed.as_secs(),
        batch_times[(rounds * 95).div_ceil(100) - 1].as_millis(),
        batch_times[rounds - 1].as_millis()
    );
    Ok(())
}

#[test]
fn concurrent_search_and_edits_smoke() -> Result<()> {
    exercise(128, Duration::ZERO)
}

#[test]
#[ignore = "200,000 files; select a soak duration in the CI workflow"]
fn large_repository_concurrent_search() -> Result<()> {
    let minutes: u64 = std::env::var("FLASHGREP_SOAK_MINUTES")
        .unwrap_or_else(|_| "30".into())
        .parse()
        .expect("integer soak minutes");
    assert!((1..=240).contains(&minutes));
    exercise(200_000, Duration::from_secs(minutes * 60))
}
