//! Disk listings for an empty folder scope; typed searches still use the configured index.
use crate::{
    Candidate, Ranked, SearchResults, names,
    ranking::Score,
    search::{Role, Search, Term},
};
use std::{
    collections::BTreeMap,
    path::Path,
    time::{Instant, UNIX_EPOCH},
};

/// Match the popup's existing 100-result budget, keeping even huge folders bounded in memory.
pub const DIRECTORY_ROW_LIMIT: usize = 100;
// Win32 FILE_ATTRIBUTE_HIDDEN and FILE_ATTRIBUTE_SYSTEM are omitted from folder browsing.
const OMIT_ATTRIBUTES: u32 = 0x2 | 0x4;

pub fn scope(search: &mut Search, folder: &Path) {
    // The trailing separator excludes similarly named siblings. A path term is understood by both indexes.
    let path = names::from_os(folder).replace('/', "\\");
    search.terms.insert(
        0,
        Term {
            text: format!("{}\\", path.trim_end_matches('\\')),
            role: Role::Path,
        },
    );
}

pub fn list(folder: &Path, limit: usize) -> anyhow::Result<SearchResults> {
    let started = Instant::now();
    let cap = limit.min(DIRECTORY_ROW_LIMIT);
    let mut kept = BTreeMap::new();
    let mut total = 0;
    for entry in std::fs::read_dir(folder)? {
        // A locked or just-deleted entry shouldn't hide the rest of the folder, so it is skipped.
        let Ok(entry) = entry else { continue };
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        #[cfg(windows)]
        let attributes = {
            use std::os::windows::fs::MetadataExt;
            metadata.file_attributes()
        };
        #[cfg(not(windows))]
        let attributes = if metadata.is_dir() {
            crate::DIRECTORY_ATTRIBUTE
        } else {
            0
        };
        if attributes & OMIT_ATTRIBUTES != 0 {
            continue;
        }
        total += 1;
        let name = names::from_os(Path::new(&entry.file_name()));
        let path = names::from_os(&entry.path());
        let key = (
            !metadata.is_dir(),
            name.to_lowercase(),
            name.clone(),
            path.clone(),
        );
        kept.insert(
            key,
            Ranked {
                file: Candidate {
                    path,
                    name,
                    attributes,
                    run_count: 0,
                    modified: metadata
                        .modified()
                        .ok()
                        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                        .map(|time| time.as_secs()),
                },
                score: Score::default(),
                line: None,
            },
        );
        if kept.len() > cap {
            kept.pop_last();
        }
    }
    Ok(SearchResults {
        results: kept.into_values().collect(),
        candidates: total,
        truncated: total > cap,
        elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
        retrieval_ms: started.elapsed().as_secs_f64() * 1000.0,
        local_ms: 0.0,
        warnings: vec![],
        index_note: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn listing_is_direct_folders_first_sorted_and_capped() {
        let folder = tempfile::tempdir().unwrap();
        for name in ["z-dir", "a-dir"] {
            std::fs::create_dir(folder.path().join(name)).unwrap();
        }
        std::fs::write(folder.path().join("a-dir/nested"), b"").unwrap();
        for i in (0..DIRECTORY_ROW_LIMIT).rev() {
            std::fs::write(folder.path().join(format!("file-{i:03}")), b"").unwrap();
        }
        let listed = list(folder.path(), usize::MAX).unwrap();
        assert_eq!(listed.results.len(), DIRECTORY_ROW_LIMIT);
        assert_eq!(listed.candidates, DIRECTORY_ROW_LIMIT + 2);
        assert!(listed.truncated);
        let names: Vec<_> = listed
            .results
            .iter()
            .map(|r| r.file.name.as_str())
            .collect();
        assert_eq!(&names[..3], &["a-dir", "z-dir", "file-000"]);
        assert_eq!(names.last(), Some(&"file-097"));
        assert_eq!(
            list(folder.path(), 1).unwrap().results[0].file.name,
            "a-dir"
        );
        assert!(list(folder.path(), 0).unwrap().results.is_empty());
        #[cfg(windows)]
        {
            use windows::{
                Win32::Storage::FileSystem::{
                    FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_SYSTEM, SetFileAttributesW,
                },
                core::HSTRING,
            };
            for (name, attr) in [
                ("a-dir", FILE_ATTRIBUTE_HIDDEN),
                ("file-000", FILE_ATTRIBUTE_SYSTEM),
            ] {
                unsafe {
                    SetFileAttributesW(&HSTRING::from(folder.path().join(name).as_os_str()), attr)
                        .unwrap();
                }
            }
            let listed = list(folder.path(), usize::MAX).unwrap();
            assert_eq!(listed.candidates, DIRECTORY_ROW_LIMIT);
            assert!(!listed.truncated);
            assert_eq!(listed.results[0].file.name, "z-dir");
        }
    }
    #[test]
    fn scope_keeps_kind_and_name_terms_and_bounds_siblings() {
        let mut search = crate::search::parse_search("pdf report");
        scope(&mut search, Path::new(r"C:\my notes"));
        assert_eq!(
            search.everything_syntax(),
            "ext:pdf path:\"C:\\my notes\\\" \"report\""
        );
        assert_eq!(search.terms[1].role, Role::Name);
    }
    #[test]
    fn typed_scope_uses_index_but_does_not_change_ranking() {
        use crate::{
            Engine,
            everything::{Order, Pool},
            history::History,
            index::FileIndex,
            ranking::Ranker,
        };
        use std::sync::{Arc, Mutex};
        #[derive(Debug, Default)]
        struct Index(Mutex<Vec<Search>>);
        impl FileIndex for Index {
            fn search(&self, search: &Search, _: u32, _: Order) -> anyhow::Result<Pool> {
                self.0.lock().unwrap().push(search.clone());
                Ok(Pool {
                    files: vec![Candidate {
                        path: r"C:\notes\deep\report.pdf".into(),
                        name: "report.pdf".into(),
                        modified: None,
                        attributes: 0,
                        run_count: 0,
                    }],
                    total: 1,
                    note: None,
                })
            }
        }
        let folder = tempfile::tempdir().unwrap();
        let index = Arc::new(Index::default());
        let engine = Engine {
            ranker: Ranker::for_home(r"C:\home"),
            history: History::new(folder.path().join("history")),
            pool_size: crate::MAX_POOL_SIZE,
            index: index.clone(),
        };
        let plain = engine.query("pdf report", 100).unwrap();
        let scoped = engine
            .query_scoped("pdf report", 100, Some(Path::new(r"C:\notes")))
            .unwrap();
        assert_eq!(
            plain.results[0].score.total(),
            scoped.results[0].score.total()
        );
        let searches = index.0.lock().unwrap();
        assert_eq!(searches[1].kind, searches[0].kind);
        assert_eq!(&searches[1].terms[1..], searches[0].terms.as_slice());
        assert_eq!(searches[1].terms[0].text, "C:\\notes\\");
        drop(searches);
        // An empty scope reads disk even when the backend would answer an unrelated file.
        let listing = engine.query_scoped("", 100, Some(folder.path())).unwrap();
        assert_eq!(
            listing
                .results
                .iter()
                .map(|row| row.file.name.as_str())
                .collect::<Vec<_>>(),
            ["history"]
        );
        assert_eq!(index.0.lock().unwrap().len(), 2);
    }
}
