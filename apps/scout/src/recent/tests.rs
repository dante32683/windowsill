use super::*;
use crate::search::parse_search;

const DAY: u64 = 86_400;
const CLOCK: Clock = Clock {
    now: 100 * DAY + 3600,
    midnight: 100 * DAY,
};
const PAGE: u32 = 4;

fn file(name: &str, modified: u64) -> Candidate {
    Candidate {
        path: format!(r"C:\x\{name}"),
        name: name.into(),
        modified: Some(modified),
        attributes: 0,
        run_count: 0,
    }
}

/// A newest-first index of these rows, paged as `FileIndex::search_from` is; counts its calls.
struct Source {
    rows: Vec<Candidate>,
    calls: u32,
}

impl Source {
    fn new(rows: Vec<Candidate>) -> Self {
        Self { rows, calls: 0 }
    }

    fn page(&mut self, skip: u32, cap: u32) -> Result<Pool> {
        self.calls += 1;
        let files = self
            .rows
            .iter()
            .skip(skip as usize)
            .take(cap as usize)
            .cloned()
            .collect();
        Ok(Pool {
            files,
            total: self.rows.len() as u32,
            note: None,
        })
    }
}

fn run(text: &str, source: &mut Source, max_pages: u32) -> Gathered {
    gather(&parse_search(text), &CLOCK, PAGE, max_pages, |skip, cap| {
        source.page(skip, cap)
    })
    .unwrap()
}

fn names(gathered: &Gathered) -> Vec<&str> {
    gathered.files.iter().map(|f| f.name.as_str()).collect()
}

#[test]
fn bare_yesterday_skips_a_page_of_today() {
    let today = CLOCK.midnight + 10;
    let yesterday = CLOCK.midnight - 10;
    let mut source = Source::new(vec![
        file("t1", today),
        file("t2", today),
        file("t3", today),
        file("t4", today),
        file("y1", yesterday),
        file("y2", yesterday),
        file("old", CLOCK.midnight - 3 * DAY),
        file("older", CLOCK.midnight - 4 * DAY),
    ]);
    let gathered = run("yesterday", &mut source, 10);
    assert_eq!(names(&gathered), ["y1", "y2"]);
    assert!(!gathered.truncated);
    assert_eq!(source.calls, 2);
}

#[test]
fn reading_stops_at_the_first_row_older_than_the_window() {
    let mut rows: Vec<_> = (0..4)
        .map(|i| file(&format!("t{i}"), CLOCK.midnight + 5))
        .collect();
    rows.push(file("y", CLOCK.midnight - 5));
    rows.push(file("old", CLOCK.midnight - 5 * DAY));
    rows.extend((0..20).map(|i| file(&format!("far{i}"), CLOCK.midnight - 9 * DAY)));
    let mut source = Source::new(rows);
    let gathered = run("yesterday", &mut source, 10);
    assert_eq!(names(&gathered), ["y"]);
    assert!(!gathered.truncated);
    // Page 1 is all today, page 2 holds the old row: no third page.
    assert_eq!(source.calls, 2);
}

#[test]
fn the_page_cap_stops_a_source_that_never_gets_older() {
    let mut source = Source::new(
        (0..100)
            .map(|i| file(&format!("t{i}"), CLOCK.midnight + 5))
            .collect(),
    );
    let gathered = run("yesterday", &mut source, 3);
    assert!(gathered.files.is_empty());
    assert!(gathered.truncated);
    assert_eq!(source.calls, 3);
}

#[test]
fn kept_rows_fill_the_pool() {
    let mut source = Source::new(
        (0..100)
            .map(|i| file(&format!("y{i}"), CLOCK.midnight - 5))
            .collect(),
    );
    let gathered = run("yesterday", &mut source, 10);
    assert_eq!(gathered.files.len(), PAGE as usize);
    assert!(gathered.truncated);
    assert_eq!(source.calls, 1);
}

#[test]
fn a_source_that_runs_out_ends_the_read() {
    let mut source = Source::new(vec![file("t", CLOCK.midnight + 5); 6]);
    let gathered = run("week", &mut source, 10);
    assert_eq!(gathered.files.len(), PAGE as usize);
    // Six rows today, pool of four: the pool filled first.
    assert!(gathered.truncated);
    let mut small = Source::new(vec![file("t", CLOCK.midnight + 5); 3]);
    let gathered = run("week", &mut small, 10);
    assert_eq!(gathered.files.len(), 3);
    assert!(!gathered.truncated);
}

/// Live: how many rows of the installed index, newest first, lie before the start of each date word's window
/// (the pages `MAX_DATE_PAGES` must cover). `cargo test -p scout --lib -- --ignored --nocapture live_page_depth`.
#[test]
#[ignore = "reads the installed index"]
#[cfg(windows)]
fn live_page_depth() {
    use crate::index::FileIndex;
    let index = crate::index::Switch::new(crate::index::Backend::Trial);
    let clock = Clock::local();
    for word in ["today", "yesterday", "week", "month"] {
        let search = parse_search(word);
        let from = search.since.unwrap().window(&clock).0;
        let (mut skip, mut pages) = (0u32, 0);
        loop {
            let order = crate::everything::Order::RecentFirst;
            let page = index.search_from(&search, skip, 10_000, order).unwrap();
            pages += 1;
            let older = page
                .files
                .iter()
                .position(|f| f.modified.is_some_and(|m| m < from));
            skip += page.files.len() as u32;
            if let Some(at) = older {
                println!(
                    "{word}: window ends {} rows in ({pages} pages)",
                    skip - page.files.len() as u32 + at as u32
                );
                break;
            }
            if page.files.len() < 10_000 {
                break;
            }
        }
    }
}
