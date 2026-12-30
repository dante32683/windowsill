use super::*;
use crate::search::parse_search;
use std::{cell::Cell, fs};

fn row(path: &str, size: u64, time: u64, directory: bool) -> Entry {
    Entry {
        path: path.into(),
        folded: fold(path).into(),
        size,
        modified: Some(time),
        attributes: if directory { DIRECTORY_ATTRIBUTE } else { 0 },
    }
}

fn fixture() -> Catalog {
    Catalog {
        entries: vec![
            row(r"E:\Lab\Café 01.PDF", 1024, 2, false),
            row(r"F:\Old\Café 02.pdf", 1025, 1, false),
            row(r"G:\Lab\Mock.pdf", 0, 2, true),
            row(r"G:\Lab\report.rs", 0, 2, false),
        ],
        partial: false,
    }
}

fn find(text: &str) -> Vec<String> {
    let mut files = Vec::new();
    let clock = Clock {
        now: 3,
        midnight: 2,
    };
    assert!(!fixture().include(
        &mut files,
        &parse_search(text),
        &clock,
        Order::Name,
        crate::MAX_POOL_SIZE as usize
    ));
    let mut names: Vec<_> = files.into_iter().map(|f| f.name).collect();
    names.sort();
    names
}

#[test]
fn ordinary_searches_combine_volumes_and_use_the_popup_language() {
    assert_eq!(find("pdf CAFÉ"), ["Café 01.PDF", "Café 02.pdf"]);
    assert_eq!(find("today pdf café"), ["Café 01.PDF"]);
    assert_eq!(find("folder lab mock"), ["Mock.pdf"]);
    assert_eq!(find("café -old"), ["Café 01.PDF"]);
    assert_eq!(find("lab *.p?f -mock"), ["Café 01.PDF"]);
    assert_eq!(find("size:1024..1024 café"), ["Café 01.PDF"]);
    assert_eq!(find("size:empty"), ["report.rs"]);
    assert_eq!(find("code G:/Lab/"), ["report.rs"]);
    assert!(find("folder code").is_empty());
}

#[test]
fn ordinary_terms_ignore_accents_like_the_native_index() {
    let disguised = row(r"E:\Lab\file.pḋf", 1, 2, false);
    assert!(!disguised.matches(&parse_search("pdf"), &[], &Clock::local()));
    assert_eq!(find("cafe"), ["Café 01.PDF", "Café 02.pdf"]);
    assert_eq!(find("cafe\u{301} -old"), ["Café 01.PDF"]);
    assert!(find("pdf -cafe").is_empty());
    assert_eq!(find("café -oĺd"), ["Café 01.PDF"]);
    assert_eq!(find("láB report"), ["report.rs"]);
    assert_eq!(find("code G:/Láb/"), ["report.rs"]);
}

#[test]
fn broad_queries_share_one_bounded_pool_and_report_truncation() {
    let mut files = vec![row(r"C:\a.pdf", 0, 2, false).candidate(); 2];
    let caps = files.len();
    assert!(fixture().include(
        &mut files,
        &parse_search("pdf"),
        &Clock::local(),
        Order::RecentFirst,
        caps
    ));
    assert_eq!(files.len(), caps);
    assert_eq!(files[0].path, r"C:\a.pdf");
    assert_eq!(files[1].path, r"E:\Lab\Café 01.PDF");
}

#[test]
fn folder_scope_does_not_match_siblings_or_another_drive() {
    let mut scoped = parse_search("café");
    crate::browse::scope(&mut scoped, Path::new(r"E:\Lab"));
    let mut files = Vec::new();
    let mut catalog = fixture();
    catalog.entries.push(row(r"E:\Lab2\Café.pdf", 1, 2, false));
    catalog.include(&mut files, &scoped, &Clock::local(), Order::Name, 10);
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].path, r"E:\Lab\Café 01.PDF");
}

#[test]
fn a_cancelled_walk_stops_between_entries_and_a_missing_root_is_harmless() {
    let scratch = tempfile::tempdir().unwrap();
    for name in ["a", "b", "c"] {
        fs::write(scratch.path().join(name), b"").unwrap();
    }
    let mut catalog = Catalog::default();
    let calls = Cell::new(0);
    catalog.walk(scratch.path(), "R:\\", BUDGET, &|| {
        calls.set(calls.get() + 1);
        calls.get() > 2
    });
    assert_eq!(catalog.entries.len(), 1);
    assert_eq!(
        catalog.walk(&scratch.path().join("missing"), "F:\\", BUDGET, &|| false),
        0
    );
    let mut small = Catalog::default();
    assert_eq!(small.walk(scratch.path(), "R:\\", 1, &|| false), 0);
    assert!(small.partial());
}

#[cfg(windows)]
#[test]
fn names_are_read_only_for_the_current_scan_and_skip_hidden_entries() {
    use std::os::windows::fs::OpenOptionsExt;
    use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_HIDDEN;
    let scratch = tempfile::tempdir().unwrap();
    let sub = scratch.path().join("Lab");
    fs::create_dir(&sub).unwrap();
    let file = sub.join("a b.txt");
    fs::write(&file, b"xyz").unwrap();
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .attributes(FILE_ATTRIBUTE_HIDDEN.0)
        .open(sub.join("hidden.txt"))
        .unwrap();
    let snapshot = || {
        let mut c = Catalog::default();
        c.walk(scratch.path(), "R:\\", BUDGET, &|| false);
        c
    };
    let first = snapshot();
    assert_eq!(first.entries.len(), 2);
    assert_eq!(&*first.entries[1].path, r"R:\Lab\a b.txt");
    assert_eq!(first.entries[1].size, 3);
    fs::rename(&file, sub.join("new.txt")).unwrap();
    assert_eq!(&*snapshot().entries[1].path, r"R:\Lab\new.txt");
    fs::remove_file(sub.join("new.txt")).unwrap();
    assert_eq!(snapshot().entries.len(), 1);
}

#[test]
fn replacing_the_first_volume_while_scanning_the_last_excludes_only_the_old_rows() {
    let mut catalog = fixture();
    assert!(catalog.contains_drive(r"e:\Lab\x"));
    assert!(!catalog.contains_drive(r"C:\Users\Example"));
    catalog.discard(b'E');
    assert!(!catalog.contains_drive(r"E:\Lab\x"));
    assert_eq!(catalog.entries.len(), 3);
    assert!(
        catalog
            .entries
            .iter()
            .all(|row| !row.path.starts_with("E:"))
    );
    assert!(catalog.entries.iter().any(|row| row.path.starts_with("F:")));
}

#[test]
fn a_ranked_search_adds_usb_names_without_changing_the_service_or_keeping_a_cache() {
    use crate::{
        Engine, MAX_POOL_SIZE, everything::Pool, history::History, index::FileIndex,
        ranking::Ranker,
    };
    use std::sync::Arc;

    #[derive(Debug)]
    struct Fixed;
    impl FileIndex for Fixed {
        fn search(&self, _: &Search, _: u32, _: Order) -> anyhow::Result<Pool> {
            Ok(Pool {
                files: vec![row(r"C:\local.pdf", 0, 2, false).candidate()],
                total: 1,
                note: None,
            })
        }
    }
    let scratch = tempfile::tempdir().unwrap();
    let engine = Engine {
        ranker: Ranker::for_home(r"C:\Example"),
        history: History::new(scratch.path().join("picks.jsonl")),
        pool_size: MAX_POOL_SIZE,
        index: Arc::new(Fixed),
    };
    let query = |catalog: &Catalog| {
        engine
            .query_with_media("pdf", 10, None, &|| false, catalog)
            .unwrap()
    };
    let with = query(&fixture());
    assert_eq!(with.candidates, 3);
    assert!(with.results.iter().any(|r| r.file.path.starts_with("F:")));
    assert!(!with.truncated);
    assert_eq!(query(&Catalog::default()).candidates, 1);
}

#[cfg(windows)]
#[test]
fn network_folder_scopes_do_no_discovery() {
    let catalog = Catalog::scan(Some(Path::new(r"\\server\share\folder")), || {
        panic!("network scope")
    });
    assert!(catalog.is_empty());
}
