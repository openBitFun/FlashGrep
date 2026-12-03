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
