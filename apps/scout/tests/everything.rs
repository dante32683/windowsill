use scout::{Engine, everything};
use std::{
    fs,
    path::Path,
    thread,
    time::{Duration, Instant},
};

const UNHURRIED: Duration = Duration::from_secs(60);

/// Everything indexes changes asynchronously. It has no SDK notification for a fixture becoming searchable.
fn indexed_fixture(files: &[&str], folders: &[&str]) -> anyhow::Result<tempfile::TempDir> {
    let dir = tempfile::Builder::new()
        .prefix("scout-sdk-test-")
        .tempdir()?;
    for folder in folders {
        fs::create_dir_all(dir.path().join(folder))?;
    }
    for file in files {
        fs::write(dir.path().join(file), "")?;
    }
    let query = format!("path:\"{}\"", dir.path().display());
    let deadline = Instant::now() + UNHURRIED;
    loop {
        let pool = everything::query(&query, 100)?;
        if files.iter().chain(folders).all(|name| {
            let path = dir.path().join(name);
            pool.files.iter().any(|row| Path::new(&row.path) == path)
        }) {
            return Ok(dir);
        }
        anyhow::ensure!(
            Instant::now() < deadline,
            "Everything must index {}",
            dir.path().display()
        );
        thread::sleep(Duration::from_millis(100));
    }
}

fn fixture_engine(dir: &Path) -> Engine {
    Engine {
        ranker: scout::ranking::Ranker::for_home(dir.to_string_lossy().as_ref()),
        history: scout::history::History {
            path: dir.join("picks.jsonl"),
        },
        pool_size: 100,
        index: scout::index::default_index(),
    }
}

fn fixture_scope(dir: &Path) -> String {
    format!(r#"parent:"{}""#, dir.display())
}

#[test]
#[ignore = "requires running Everything 1.5 with the temporary directory indexed"]
fn exact_name_ranks_above_prefix() -> anyhow::Result<()> {
    let dir = indexed_fixture(&["report.txt", "report draft.txt"], &[])?;
    let results = fixture_engine(dir.path()).query_scoped("report", 10, Some(dir.path()))?;
    assert_eq!(results.results.len(), 2);
    assert_eq!(results.results[0].file.name, "report.txt");
    Ok(())
}

#[test]
fn quoted_input() -> anyhow::Result<()> {
    assert_eq!(
        everything::literal_query("sample notes")?,
        "path:\"sample\" \"notes\""
    );
    assert!(everything::literal_query("bad\0text").is_err());
    assert_eq!(everything::literal_query("bad\"text")?, "\"badtext\"");
    assert_eq!(
        everything::literal_query("sample-project README.md")?,
        "path:\"sample-project\" \"README.md\""
    );
    Ok(())
}

#[test]
fn empty_phrases_do_not_search_the_entire_index() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let engine = Engine {
        ranker: scout::ranking::Ranker::for_home("C:\\Users\\alex"),
        history: scout::history::History {
            path: dir.path().join("picks.jsonl"),
        },
        pool_size: 10000,
        index: scout::index::default_index(),
    };
    for text in ["", " ", "\"", "\"\"", "-\"\""] {
        assert!(engine.query(text, 8)?.results.is_empty());
    }
    Ok(())
}

#[test]
#[ignore = "requires Everything 1.5 with the temporary directory indexed"]
fn live_phrases_exclusions_and_type_filters() -> anyhow::Result<()> {
    let dir = indexed_fixture(
        &[
            "syllabus.pdf",
            "syllabus.txt",
            "photo.png",
            "sample notes.txt",
            "report.txt",
            "report draft.txt",
        ],
        &["example"],
    )?;
    let engine = fixture_engine(dir.path());
    let query = |text| engine.query_scoped(text, 100, Some(dir.path()));
    for (text, extensions) in [
        ("pdf syllabus", "pdf"),
        ("img", "png;jpg;jpeg;gif;webp;heic;avif;bmp;tif;tiff;svg"),
    ] {
        let result = query(text)?;
        assert!(!result.results.is_empty(), "{text}");
        for row in result.results {
            let extension = row.file.name.rsplit('.').next().unwrap().to_lowercase();
            assert!(extensions.split(';').any(|ext| ext == extension));
            assert_eq!(row.file.attributes & 0x10, 0);
        }
    }
    let folders = query("folder example")?;
    assert!(!folders.results.is_empty());
    assert!(
        folders
            .results
            .iter()
            .all(|row| row.file.attributes & 0x10 != 0)
    );
    let phrase = query("\"sample notes\"")?;
    assert!(!phrase.results.is_empty());
    assert!(
        phrase
            .results
            .iter()
            .all(|row| row.file.name.to_lowercase().contains("sample notes"))
    );
    let unclosed = query("\"sample notes")?;
    assert_eq!(
        phrase
            .results
            .iter()
            .map(|r| &r.file.path)
            .collect::<Vec<_>>(),
        unclosed
            .results
            .iter()
            .map(|r| &r.file.path)
            .collect::<Vec<_>>()
    );
    let excluded = query("report -draft")?;
    assert!(!excluded.results.is_empty());
    assert!(
        excluded
            .results
            .iter()
            .all(|row| !row.file.path.to_lowercase().contains("draft"))
    );
    Ok(())
}

#[test]
#[ignore = "requires Everything 1.5 with the temporary directory indexed"]
fn concurrent_callers_keep_query_results_separate() -> anyhow::Result<()> {
    let dir = indexed_fixture(&["notes.txt", "invoice.txt", "report.txt"], &[])?;
    let folder = fixture_scope(dir.path());
    thread::scope(|scope| {
        let handles: Vec<_> = ["notes.txt", "invoice.txt", "report.txt"]
            .into_iter()
            .map(|text| {
                let folder = &folder;
                scope.spawn(move || -> anyhow::Result<()> {
                    for _ in 0..3 {
                        let query = format!("{folder} {}", everything::literal_query(text)?);
                        let pool = everything::query(&query, 8)?;
                        assert!(pool.total > 0);
                        assert!(!pool.files.is_empty());
                        assert!(
                            pool.files
                                .iter()
                                .all(|file| file.name.to_lowercase().contains(text))
                        );
                    }
                    Ok(())
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap()?;
        }
        anyhow::Ok(())
    })
}

#[test]
#[ignore = "requires Everything 1.5 with the temporary directory indexed"]
fn bad_history_preserves_results_and_reports_warning() -> anyhow::Result<()> {
    let dir = indexed_fixture(&["report.txt"], &[])?;
    let engine = fixture_engine(dir.path());
    std::fs::write(&engine.history.path, "truncated record")?;
    let result = engine.query_scoped("report", 8, Some(dir.path()))?;
    assert!(!result.results.is_empty());
    assert_eq!(result.warnings.len(), 1);
    assert!(result.warnings[0].contains("Skipped 1 damaged"));
    Ok(())
}

#[test]
#[ignore = "requires Everything 1.5 with the temporary directory indexed"]
fn folder_and_filename_context() -> anyhow::Result<()> {
    let dir = indexed_fixture(
        &["sample-project/README.md", "sample-project-old/README.md"],
        &["sample-project", "sample-project-old"],
    )?;
    let result =
        fixture_engine(dir.path()).query_scoped("sample-project README.md", 3, Some(dir.path()))?;
    assert_eq!(
        Path::new(&result.results[0].file.path),
        dir.path().join("sample-project/README.md")
    );
    Ok(())
}

#[test]
#[ignore = "requires Everything 1.5 with the temporary directory indexed"]
fn sdk3_copies_requested_properties_and_reports_cap() -> anyhow::Result<()> {
    let dir = indexed_fixture(&["Cargo.toml"], &["docs"])?;
    let query = fixture_scope(dir.path());
    let pool = everything::query(&query, 100)?;
    assert_eq!(pool.total as usize, pool.files.len());
    let folder = pool
        .files
        .iter()
        .find(|file| file.name == "docs")
        .expect("fixture directory");
    assert_ne!(folder.attributes & 0x10, 0);
    assert!(folder.modified.is_some());
    let manifest = pool
        .files
        .iter()
        .find(|file| file.name == "Cargo.toml")
        .expect("fixture manifest");
    assert_eq!(manifest.attributes & 0x10, 0);
    assert!(manifest.modified.is_some());
    let capped = everything::query(&query, 1)?;
    assert_eq!(capped.files.len(), 1);
    assert!(capped.total > 1);
    Ok(())
}

#[test]
#[ignore = "requires Everything 1.5 with a volume indexed"]
fn sdk3_root_paths_are_absolute() -> anyhow::Result<()> {
    let roots = everything::query("root:", 100)?;
    assert!(!roots.files.is_empty());
    assert!(
        roots
            .files
            .iter()
            .all(|f| std::path::Path::new(&f.path).is_absolute())
    );
    Ok(())
}
