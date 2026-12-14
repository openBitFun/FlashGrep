use std::{fs, thread};

use flashgrep::{Repository, Result};

#[test]
fn repository_reuses_the_index_and_opens_a_new_snapshot_after_edits() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    fs::create_dir(root.join("src"))?;
    let source = root.join("src").join("main.rs");
    fs::write(&source, "// example\nfn main() {}\n")?;

    let repo = Repository::open(root)?;
    let hits = repo.search(r"fn\s+main\b")?;
    assert_eq!(hits.len(), 1);
    assert_eq!(
        std::path::Path::new(&hits[0].path),
        std::path::Path::new("src/main.rs")
    );
    assert_eq!(hits[0].line_number, 2);
    assert!(repo.search("does_not_exist")?.is_empty());
    assert!(repo.search("[invalid").is_err());

    let manifest = root.join(".flashgrep-index-engine/embedded/base-snapshot/CURRENT_MANIFEST");
    let original = fs::read(&manifest)?;
    let reused = Repository::open(root)?;
    assert_eq!(reused.search("main")?.len(), 1);
    assert_eq!(fs::read(&manifest)?, original);

    fs::write(&source, "fn renamed() {}\n")?;
    let updated = Repository::open(root)?;
    assert!(updated.search("main")?.is_empty());
    assert_eq!(updated.search("renamed")?[0].line_number, 1);
    assert_eq!(repo.search("main")?[0].line_number, 2);
    Ok(())
}

#[test]
fn concurrent_opens_share_the_initial_build() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    fs::write(root.join("main.rs"), "fn main() {}\n")?;
    thread::scope(|scope| -> Result<()> {
        let first = scope.spawn(|| Repository::open(root)?.search("main"));
        let second = Repository::open(root)?.search("main")?;
        let first = first
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))?;
        assert_eq!(first.len(), 1);
        assert_eq!(second.len(), 1);
        Ok(())
    })
}

fn locations(repo: &Repository, pattern: &str) -> Result<Vec<(std::path::PathBuf, usize)>> {
    let mut hits: Vec<_> = repo
        .search(pattern)?
        .into_iter()
        .map(|hit| (std::path::PathBuf::from(hit.path), hit.line_number))
        .collect();
    hits.sort();
    Ok(hits)
}

#[test]
fn batch_edits_preserve_old_readers_and_reopen_with_exact_new_locations() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let mut original = Vec::new();
    let mut updated = Vec::new();
    for module in 0..16 {
        let dir = std::path::PathBuf::from(format!("模块 {module:02}"));
        fs::create_dir(root.join(&dir))?;
        for file in 0..32 {
            let path = dir.join(format!("source-{file:02}.rs"));
            fs::write(root.join(&path), "fn old_symbol() {}\n")?;
            original.push((path, 1));
        }
    }
    original.sort();
    let old = Repository::open(root)?;
    assert_eq!(locations(&old, "old_symbol")?, original);

    let mut surviving_old = Vec::new();
    for (index, (path, _)) in original.iter().enumerate() {
        let source = root.join(path);
        match index % 4 {
            0 => {
                fs::write(&source, "preamble\r\nnew_symbol new_symbol\r\nnew_symbol")?;
                updated.extend([(path.clone(), 2), (path.clone(), 3)]);
            }
            1 => fs::remove_file(source)?,
            2 => {
                let renamed = path.with_extension("renamed.rs");
                fs::rename(source, root.join(&renamed))?;
                surviving_old.push((renamed, 1));
            }
            _ => surviving_old.push((path.clone(), 1)),
        }
    }
    let added = std::path::PathBuf::from("新 文件.rs");
    fs::write(root.join(&added), "new_symbol")?;
    updated.push((added, 1));
    updated.sort();
    surviving_old.sort();

    let new = Repository::open(root)?;
    assert_eq!(locations(&new, r"\bnew_symbol\b")?, updated);
    assert_eq!(locations(&new, "old_symbol")?, surviving_old);
    assert_eq!(locations(&old, "old_symbol")?, original);
    assert!(old.search("new_symbol")?.is_empty());
    Ok(())
}

#[test]
fn corpus_changes_between_empty_and_populated_snapshots() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    assert!(Repository::open(root.join("missing")).is_err());
    let empty = Repository::open(root)?;
    assert!(empty.search("marker")?.is_empty());
    // .ignore applies to ordinary directories as well as Git worktrees.
    fs::write(root.join(".ignore"), "*.generated\n!keep.generated\n")?;
    for path in ["omit.generated", "keep.generated", ".hidden"] {
        fs::write(root.join(path), "marker\n")?;
    }
    fs::write(root.join("binary.dat"), b"marker\x00")?;
    fs::write(root.join("latin1.txt"), b"skip\r\nmarker\xff")?;
    assert!(Repository::open(root.join("latin1.txt")).is_err());
    let first = Repository::open(root)?;
    assert_eq!(
        locations(&first, "marker")?,
        vec![("keep.generated".into(), 1), ("latin1.txt".into(), 2)]
    );
    fs::write(root.join(".ignore"), "keep.generated\n")?;
    fs::write(root.join("binary.dat"), "marker")?;
    fs::write(root.join("latin1.txt"), b"marker\x00")?;
    let next = Repository::open(root)?;
    assert_eq!(
        locations(&next, "marker")?,
        vec![("binary.dat".into(), 1), ("omit.generated".into(), 1)]
    );
    assert!(empty.search("marker")?.is_empty());
    Ok(())
}

#[test]
fn search_caps_matching_lines_and_recovers_from_invalid_regex() -> Result<()> {
    let temp = tempfile::tempdir()?;
    fs::write(
        temp.path().join("many.txt"),
        "needle needle\n".repeat(10_001),
    )?;
    let repo = Repository::open(temp.path())?;
    assert!(repo.search("(").is_err());
    let actual = locations(&repo, "^needle")?;
    assert_eq!(actual.len(), 10_000);
    for (i, (path, line)) in actual.into_iter().enumerate() {
        assert_eq!(path, std::path::Path::new("many.txt"));
        assert_eq!(line, i + 1);
    }
    Ok(())
}
