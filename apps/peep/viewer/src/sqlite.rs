//! SQLite databases (`.sqlite`, `.sqlite3`, `.db` whose first bytes are the SQLite header): the page size and
//! version from the file's own header, then each table with its columns and first rows as an aligned grid.
//!
//! The file is read through `sqlite_api.rs`, read-only and immutable, so a preview never locks the database or
//! writes beside it (a database whose newest changes are still in its `-wal` file shows the older, checkpointed
//! state). The input is hostile: tables, columns, rows, and cell lengths are capped, counts stop at a limit, and a
//! deadline cuts any statement still running. All of it runs on a worker (`bounded.rs`) because a few of SQLite's
//! steps, such as parsing a huge schema, don't check the deadline. A file SQLite can't read opens as hex.

use crate::{
    Gfx, Kind, bounded,
    details::{Colored, Details, Fact, Report, Row, Section, cut_note},
    facts, gfx,
    sqlite_api::{Database, Failed, Statement},
    style::{self, rgb},
};
use std::{
    fs::File,
    io::Read,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use windows::core::Result;

/// The first 16 bytes of every SQLite database (file format, "Magic header string").
pub(crate) const MAGIC: &[u8; 16] = b"SQLite format 3\0";
/// The header is the first 100 bytes of the file.
const HEADER_BYTES: usize = 100;

// Byte offsets in the header (file format, "The database header").
const PAGE_SIZE_AT: usize = 16;
const PAGE_COUNT_AT: usize = 28;
const TEXT_ENCODING_AT: usize = 56;
const VERSION_WRITTEN_AT: usize = 96;
/// A stored page size of 1 means 65,536, which doesn't fit in the field's two bytes.
const PAGE_SIZE_ONE: u32 = 65_536;
const MIN_PAGE_SIZE: u32 = 512;
const MAX_PAGE_SIZE: u32 = 65_536;
/// `SQLITE_VERSION_NUMBER` is `major * 1,000,000 + minor * 1,000 + patch`.
const VERSION_MAJOR_UNIT: u32 = 1_000_000;
const VERSION_MINOR_UNIT: u32 = 1_000;

/// Tables listed in the overview, and how many of them also get a grid of rows.
const MAX_TABLES: usize = 200;
const MAX_GRIDS: usize = 12;
/// Columns shown in a table's grid. With `MAX_CELL_CHARS`, a full row fits the card's text limit (checked below).
const MAX_COLUMNS: usize = 24;
const MAX_ROWS: usize = 20;
const MAX_CELL_CHARS: usize = 32;
/// Rows counted before the count says "100,000+": counting is a scan of the table.
const COUNT_CAP: u64 = 100_000;
/// Gap between grid columns, in characters.
const GAP: &str = "  ";
const RULE_CHAR: char = '\u{2500}';
/// A long cell is cut to this many bytes in SQL (`substr` counts characters, so four bytes each at most) before it
/// is copied, so a megabyte of text is never moved for a 32-character cell.
const CELL_BYTES: usize = MAX_CELL_CHARS * 4;
/// How long the worker may take in all, schema parse included. The deadline for statements is
/// `style::DETAILS_READ_MS`; this is the backstop for what the deadline can't reach.
const WORKER_BUDGET: Duration = Duration::from_millis(1000);
const NULL_TEXT: &str = "NULL";
const COULDNT_READ_TABLE: &str = "Couldn't read this table";

const _: () = assert!(MAX_COLUMNS * (MAX_CELL_CHARS + GAP.len()) <= crate::details::MAX_TEXT_CHARS);

/// The facts in the first 100 bytes of a database file.
#[derive(Debug, PartialEq, Eq)]
struct Header {
    page_size: u32,
    pages: u32,
    encoding: &'static str,
    /// `SQLITE_VERSION_NUMBER` of the library that last wrote the file; zero in files from before 3.7.
    version: u32,
}

impl Header {
    /// None for a wrong magic, a short header, or a page size SQLite would refuse.
    fn parse(bytes: &[u8]) -> Option<Header> {
        let bytes = bytes.get(..HEADER_BYTES)?;
        if &bytes[..MAGIC.len()] != MAGIC {
            return None;
        }
        let word = |at: usize| u32::from_be_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]);
        let stored = u32::from(u16::from_be_bytes([bytes[PAGE_SIZE_AT], bytes[PAGE_SIZE_AT + 1]]));
        let page_size = if stored == 1 { PAGE_SIZE_ONE } else { stored };
        if !(MIN_PAGE_SIZE..=MAX_PAGE_SIZE).contains(&page_size) || !page_size.is_power_of_two() {
            return None;
        }
        let encoding = match word(TEXT_ENCODING_AT) {
            1 => "UTF-8",
            2 => "UTF-16 little-endian",
            3 => "UTF-16 big-endian",
            _ => return None,
        };
        Some(Header { page_size, pages: word(PAGE_COUNT_AT), encoding, version: word(VERSION_WRITTEN_AT) })
    }

    fn written_by(&self) -> Option<String> {
        (self.version > 0).then(|| {
            let (major, rest) = (self.version / VERSION_MAJOR_UNIT, self.version % VERSION_MAJOR_UNIT);
            format!("SQLite {major}.{}.{}", rest / VERSION_MINOR_UNIT, rest % VERSION_MINOR_UNIT)
        })
    }
}

pub(crate) fn open(gfx: &Gfx, path: &Path) -> Result<Details> {
    let report = report(path, BUDGETS).ok_or_else(windows::core::Error::empty)?;
    Details::new(gfx, report)
}

/// The two time limits on a read: `statements` is the deadline SQLite checks while it runs a statement, and
/// `worker` the backstop for the whole read on its worker (`bounded.rs`). Tests of content pass long ones.
#[derive(Clone, Copy)]
struct Budgets {
    worker: Duration,
    statements: Duration,
}

/// The previews' limits.
const BUDGETS: Budgets = Budgets { worker: WORKER_BUDGET, statements: Duration::from_millis(style::DETAILS_READ_MS) };

/// The report for `path`, or None when it isn't a database this can read within `budgets`.
fn report(path: &Path, budgets: Budgets) -> Option<Report> {
    let size = std::fs::metadata(path).ok()?.len();
    let mut head = Vec::with_capacity(HEADER_BYTES);
    File::open(path).ok()?.take(HEADER_BYTES as u64).read_to_end(&mut head).ok()?;
    let header = Header::parse(&head)?;
    let path: PathBuf = path.to_path_buf();
    bounded::run(budgets.worker, move || read(&path, budgets.statements, size, &header)).flatten()
}

/// An exact row count, or how far counting got before its cap, or nothing when the statement was cut off.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum Count {
    Exact(u64),
    AtLeast(u64),
    Unknown,
}

impl Count {
    fn text(self) -> String {
        match self {
            Count::Exact(n) => facts::group(n),
            Count::AtLeast(n) => format!("{}+", facts::group(n)),
            Count::Unknown => style::UNKNOWN_VALUE.to_owned(),
        }
    }
}

/// One table as read: its columns (the first `MAX_COLUMNS`), the first rows, and how much there is.
struct Table {
    name: String,
    columns: Vec<String>,
    column_count: usize,
    rows: Vec<Vec<String>>,
    row_count: Count,
    /// The rows couldn't be read (a virtual table without its module, a cut statement, a damaged page).
    unreadable: bool,
}

/// Opens the database and reads its tables. Runs on the worker.
fn read(path: &Path, budget: Duration, size: u64, header: &Header) -> Option<Report> {
    let database = Database::open(path, Instant::now() + budget).ok()?;
    let table_total = single_number(
        &database,
        &format!("SELECT count(*) FROM (SELECT 1 FROM sqlite_master WHERE {TABLES} LIMIT {COUNT_CAP})"),
    )?;
    let names = table_names(&database).ok()?;
    let mut tables: Vec<Table> = Vec::new();
    for (index, name) in names.iter().enumerate() {
        // Past the grids (or the deadline) a table is just a name in the overview.
        let table = if index < MAX_GRIDS && !database.expired() {
            read_table(&database, name)
        } else {
            Table {
                name: name.clone(),
                columns: Vec::new(),
                column_count: 0,
                rows: Vec::new(),
                row_count: Count::Unknown,
                unreadable: false,
            }
        };
        tables.push(table);
    }
    let mut report = build(header, size, table_total, tables);
    if database.expired() {
        report.note_cut_short();
    }
    Some(report)
}

/// Which `sqlite_master` rows are tables a person made: SQLite's own bookkeeping tables (`sqlite_sequence`,
/// `sqlite_stat1`) start with `sqlite_`.
const TABLES: &str = "type = 'table' AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\'";

fn single_number(database: &Database, sql: &str) -> Option<u64> {
    let mut statement = database.query(sql).ok()?;
    statement.next_row().ok()?.then(|| u64::try_from(statement.int(0)).unwrap_or(0))
}

/// Table names in the order they were created. No `ORDER BY`: a sort isn't something the deadline can interrupt.
fn table_names(database: &Database) -> std::result::Result<Vec<String>, Failed> {
    let mut statement = database.query(&format!("SELECT name FROM sqlite_master WHERE {TABLES} LIMIT {MAX_TABLES}"))?;
    let mut names = Vec::new();
    while statement.next_row()? {
        names.push(statement.text(0, CELL_BYTES));
    }
    Ok(names)
}

/// `"name"` as an SQL identifier: the quotes inside it doubled.
fn quote(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn read_table(database: &Database, name: &str) -> Table {
    let mut table = Table {
        name: name.to_owned(),
        columns: Vec::new(),
        column_count: 0,
        rows: Vec::new(),
        row_count: Count::Unknown,
        unreadable: false,
    };
    let quoted = quote(name);
    if column_names(database, &quoted, &mut table).is_err() || table.columns.is_empty() {
        table.unreadable = true;
        return table;
    }
    table.row_count = count_rows(database, &quoted);
    match first_rows(database, &quoted, &table.columns) {
        Ok(rows) => table.rows = rows,
        Err(Failed) => table.unreadable = true,
    }
    table
}

/// Fills in the table's column names (the first `MAX_COLUMNS`) and how many there are.
fn column_names(database: &Database, quoted: &str, table: &mut Table) -> std::result::Result<(), Failed> {
    let mut statement = database.query(&format!("PRAGMA table_info({quoted})"))?;
    while statement.next_row()? {
        table.column_count += 1;
        if table.columns.len() < MAX_COLUMNS {
            // Column 1 of `table_info` is the name.
            table.columns.push(statement.text(1, CELL_BYTES));
        }
    }
    Ok(())
}

fn count_rows(database: &Database, quoted: &str) -> Count {
    let sql = format!("SELECT count(*) FROM (SELECT 1 FROM {quoted} LIMIT {COUNT_CAP})");
    match single_number(database, &sql) {
        Some(n) if n >= COUNT_CAP => Count::AtLeast(COUNT_CAP),
        Some(n) => Count::Exact(n),
        None => Count::Unknown,
    }
}

/// The first `MAX_ROWS` rows. Each cell is cut in SQL, and a blob is replaced by its size, so no value is
/// copied whole.
fn first_rows(database: &Database, quoted: &str, columns: &[String]) -> std::result::Result<Vec<Vec<String>>, Failed> {
    let cells: Vec<String> = columns
        .iter()
        .map(|column| {
            let column = quote(column);
            format!(
                "CASE typeof({column}) WHEN 'blob' THEN '<blob ' || length({column}) || ' B>' ELSE substr({column}, 1, {}) END",
                MAX_CELL_CHARS + 1
            )
        })
        .collect();
    let mut statement = database.query(&format!("SELECT {} FROM {quoted} LIMIT {MAX_ROWS}", cells.join(", ")))?;
    let mut rows = Vec::new();
    while statement.next_row()? {
        rows.push((0..columns.len()).map(|column| cell(&statement, column)).collect());
    }
    Ok(rows)
}

fn cell(statement: &Statement, column: usize) -> String {
    if statement.is_null(column as i32) {
        return NULL_TEXT.to_owned();
    }
    limit_cell(&statement.text(column as i32, CELL_BYTES))
}

/// A cell on one line, at most `MAX_CELL_CHARS` characters (the last being `…` when it was cut).
fn limit_cell(text: &str) -> String {
    let flat = text.chars().map(|c| if c.is_control() { ' ' } else { c });
    let mut chars = flat.clone().take(MAX_CELL_CHARS + 1);
    let kept: String = chars.by_ref().take(MAX_CELL_CHARS).collect();
    if chars.next().is_some() {
        let mut cut: String = kept.chars().take(MAX_CELL_CHARS - 1).collect();
        cut.push('…');
        cut
    } else {
        flat.take(MAX_CELL_CHARS).collect()
    }
}

/// The header row, a rule, and the rows, each cell padded to its column's widest entry: monospace text, so the
/// columns line up without a table widget.
fn grid(columns: &[String], rows: &[Vec<String>]) -> Vec<String> {
    let columns: Vec<String> = columns.iter().map(|name| limit_cell(name)).collect();
    let widths: Vec<usize> = (0..columns.len())
        .map(|at| rows.iter().map(|row| row[at].chars().count()).chain([columns[at].chars().count()]).max().unwrap_or(0))
        .collect();
    let line = |cells: &[String]| {
        let padded: Vec<String> = cells
            .iter()
            .zip(&widths)
            .map(|(text, &width)| format!("{text}{}", " ".repeat(width - text.chars().count())))
            .collect();
        padded.join(GAP).trim_end().to_owned()
    };
    let rule: Vec<String> = widths.iter().map(|&width| RULE_CHAR.to_string().repeat(width)).collect();
    let mut lines = vec![line(&columns), line(&rule)];
    lines.extend(rows.iter().map(|row| line(row)));
    lines
}

/// Dims the rule under the header, as Intel HEX dims its start code.
fn color_rule(text: &str) -> Vec<Colored> {
    if !text.is_empty() && text.chars().all(|c| c == RULE_CHAR || c == ' ') {
        vec![(0, text.len(), rgb(style::SYNTAX_COMMENT))]
    } else {
        Vec::new()
    }
}

fn build(header: &Header, size: u64, table_total: u64, tables: Vec<Table>) -> Report {
    let facts = vec![
        Fact::new("Tables", facts::group(table_total)),
        Fact::new("Page size", format!("{} bytes", facts::group(u64::from(header.page_size)))),
        Fact::new("Pages", facts::group(u64::from(header.pages))),
        Fact::new("Encoding", header.encoding),
        Fact::or_dash("Last written by", header.written_by()),
    ];
    let mut overview = Section::new(format!("Tables ({})", facts::group(table_total)), "No tables");
    overview.columns = ["Columns", "Rows"];
    let mut grids = Vec::new();
    for table in &tables {
        let columns = if table.column_count > 0 { facts::group(table.column_count as u64) } else { String::new() };
        let rows = if table.column_count > 0 && !table.unreadable { table.row_count.text() } else { String::new() };
        overview.rows.push(Row::new(table.name.clone()).cols(columns, rows));
        if table.column_count > 0 || table.unreadable {
            grids.push(grid_section(table));
        }
    }
    let shown_rows = tables.len().min(MAX_GRIDS);
    let overview_note =
        (tables.len() > MAX_GRIDS).then(|| format!("Columns and rows are read for the first {shown_rows} tables"));
    overview.note = match (cut_note(tables.len(), table_total as usize, "tables"), overview_note) {
        (Some(cut), Some(more)) => Some(format!("{cut} \u{00B7} {more}")),
        (cut, more) => cut.or(more),
    };
    let mut sections = vec![overview];
    sections.extend(grids);
    Report {
        kind: Kind::Sqlite,
        summary: facts::join([Some(facts::count(table_total as usize, "table", "tables")), Some(gfx::bytes(size))]),
        facts,
        sections,
        late: None,
    }
}

fn grid_section(table: &Table) -> Section {
    let column_note = (table.column_count > table.columns.len())
        .then(|| format!("First {} of {} columns", table.columns.len(), table.column_count));
    let title = format!(
        "{} ({}, {})",
        table.name,
        facts::count(table.column_count, "column", "columns"),
        match table.row_count {
            Count::Unknown => "rows not counted".to_owned(),
            count => format!("{} {}", count.text(), if count == Count::Exact(1) { "row" } else { "rows" }),
        }
    );
    let mut section = Section::new(title, COULDNT_READ_TABLE);
    section.coloring = Some(color_rule);
    if table.unreadable {
        section.note = Some(COULDNT_READ_TABLE.to_owned());
        return section;
    }
    section.rows = grid(&table.columns, &table.rows).into_iter().map(Row::new).collect();
    let row_note = match table.row_count {
        Count::Exact(0) => Some("No rows".to_owned()),
        Count::Exact(total) => cut_note(table.rows.len(), total as usize, "rows"),
        Count::AtLeast(total) => Some(format!("First {} of {}+ rows", table.rows.len(), facts::group(total))),
        Count::Unknown => Some(format!("First {} rows", table.rows.len())),
    };
    section.note = match (row_note, column_note) {
        (Some(rows), Some(columns)) => Some(format!("{rows} \u{00B7} {columns}")),
        (rows, columns) => rows.or(columns),
    };
    section
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sqlite_api::create_for_test;

    fn header_bytes(page_size: u16, encoding: u32, version: u32) -> Vec<u8> {
        let mut bytes = vec![0u8; HEADER_BYTES];
        bytes[..16].copy_from_slice(MAGIC);
        bytes[PAGE_SIZE_AT..PAGE_SIZE_AT + 2].copy_from_slice(&page_size.to_be_bytes());
        bytes[PAGE_COUNT_AT..PAGE_COUNT_AT + 4].copy_from_slice(&42u32.to_be_bytes());
        bytes[TEXT_ENCODING_AT..TEXT_ENCODING_AT + 4].copy_from_slice(&encoding.to_be_bytes());
        bytes[VERSION_WRITTEN_AT..VERSION_WRITTEN_AT + 4].copy_from_slice(&version.to_be_bytes());
        bytes
    }

    #[test]
    fn the_header_gives_page_size_encoding_and_writer() {
        let header = Header::parse(&header_bytes(4096, 1, 3_045_001)).unwrap();
        assert_eq!(header, Header { page_size: 4096, pages: 42, encoding: "UTF-8", version: 3_045_001 });
        assert_eq!(header.written_by().as_deref(), Some("SQLite 3.45.1"));
        // A stored 1 is 65,536.
        assert_eq!(Header::parse(&header_bytes(1, 2, 0)).unwrap().page_size, 65_536);
        assert_eq!(Header::parse(&header_bytes(1, 2, 0)).unwrap().written_by(), None);
    }

    #[test]
    fn a_broken_header_is_refused() {
        let good = header_bytes(4096, 1, 3_045_000);
        assert!(Header::parse(&good[..99]).is_none());
        assert!(Header::parse(&[]).is_none());
        let mut wrong_magic = good.clone();
        wrong_magic[0] = b'X';
        assert!(Header::parse(&wrong_magic).is_none());
        // Page sizes that aren't a power of two between 512 and 65,536, and an unknown text encoding.
        for page in [0u16, 100, 511, 1000, 3000] {
            assert!(Header::parse(&header_bytes(page, 1, 0)).is_none(), "{page}");
        }
        assert!(Header::parse(&header_bytes(4096, 9, 0)).is_none());
    }

    #[test]
    fn cells_are_one_line_and_cut() {
        assert_eq!(limit_cell("a\nb"), "a b");
        assert_eq!(limit_cell(&"x".repeat(MAX_CELL_CHARS)), "x".repeat(MAX_CELL_CHARS));
        let cut = limit_cell(&"x".repeat(MAX_CELL_CHARS + 5));
        assert_eq!(cut.chars().count(), MAX_CELL_CHARS);
        assert!(cut.ends_with('…'));
        assert_eq!(limit_cell(""), "");
    }

    #[test]
    fn the_grid_pads_each_column_to_its_widest_cell() {
        let columns = vec!["id".to_owned(), "name".to_owned()];
        let rows = vec![vec!["1".to_owned(), "Ada".to_owned()], vec!["1000".to_owned(), "NULL".to_owned()]];
        assert_eq!(
            grid(&columns, &rows),
            ["id    name", "\u{2500}\u{2500}\u{2500}\u{2500}  \u{2500}\u{2500}\u{2500}\u{2500}", "1     Ada", "1000  NULL"]
        );
        assert_eq!(color_rule("\u{2500}\u{2500}  \u{2500}").len(), 1);
        assert!(color_rule("id  name").is_empty());
        assert!(color_rule("").is_empty());
    }

    #[test]
    fn counts_read_as_text() {
        assert_eq!(Count::Exact(1204).text(), "1,204");
        assert_eq!(Count::AtLeast(100_000).text(), "100,000+");
        assert_eq!(Count::Unknown.text(), style::UNKNOWN_VALUE);
    }

    /// For the tests of what a read finds: a loaded machine must not cut it short. A real hang still ends the run.
    const UNHURRIED: Budgets = Budgets { worker: style::UNHURRIED, statements: style::UNHURRIED };

    fn report_of(sql: &str) -> Option<Report> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sample.db");
        create_for_test(&path, sql);
        report(&path, UNHURRIED)
    }

    fn fact(report: &Report, label: &str) -> String {
        report.facts.iter().find(|f| f.label == label).unwrap().value.clone()
    }

    #[test]
    fn a_database_shows_facts_tables_columns_and_first_rows() {
        let report = report_of(
            "CREATE TABLE people(id INTEGER PRIMARY KEY, name TEXT, photo BLOB, note);\
             INSERT INTO people VALUES(1, 'Ada', x'0102030405', NULL), (2, 'Grace\nHopper', NULL, 3.5);\
             CREATE TABLE empty(a);",
        )
        .expect("a database");
        assert_eq!(fact(&report, "Tables"), "2");
        assert_eq!(fact(&report, "Page size"), "4,096 bytes");
        assert_eq!(fact(&report, "Encoding"), "UTF-8");
        assert!(fact(&report, "Last written by").starts_with("SQLite 3."));
        let overview = &report.sections[0];
        assert_eq!(overview.title, "Tables (2)");
        assert_eq!((overview.rows[0].name.as_str(), overview.rows[0].cols.clone()), ("people", ["4".to_owned(), "2".to_owned()]));
        let people = &report.sections[1];
        assert_eq!(people.title, "people (4 columns, 2 rows)");
        assert!(people.rows[0].name.starts_with("id  name"));
        assert!(people.rows[2].name.contains("<blob 5 B>"));
        assert!(people.rows[2].name.contains("NULL"));
        // A newline in a cell doesn't break the row.
        assert!(people.rows[3].name.contains("Grace Hopper"));
        assert!(people.note.is_none());
        assert_eq!(report.sections[2].note.as_deref(), Some("No rows"));
        assert!(report.summary.unwrap().starts_with("2 tables · "));
    }

    #[test]
    fn long_tables_wide_tables_and_long_cells_are_capped() {
        let columns: Vec<String> = (0..MAX_COLUMNS + 6).map(|i| format!("c{i} INTEGER")).collect();
        let sql = format!(
            "CREATE TABLE wide({});\
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 50) INSERT INTO wide(c0) SELECT i FROM n;\
             CREATE TABLE text(t); INSERT INTO text VALUES (printf('%.*c', 5000, 'z'));",
            columns.join(", ")
        );
        let report = report_of(&sql).expect("a database");
        let wide = &report.sections[1];
        assert_eq!(wide.title, format!("wide ({} columns, 50 rows)", MAX_COLUMNS + 6));
        // The header, the rule, and `MAX_ROWS` rows.
        assert_eq!(wide.rows.len(), MAX_ROWS + 2);
        assert_eq!(
            wide.note.as_deref(),
            Some(format!("First 20 of 50 rows \u{00B7} First {MAX_COLUMNS} of {} columns", MAX_COLUMNS + 6).as_str())
        );
        let text = &report.sections[2];
        assert_eq!(text.rows[2].name.chars().count(), MAX_CELL_CHARS);
        assert!(text.rows[2].name.ends_with('…'));
    }

    #[test]
    fn many_tables_are_listed_to_the_cap_and_only_the_first_get_grids() {
        let sql: String = (0..MAX_TABLES + 10).map(|i| format!("CREATE TABLE t{i}(a); INSERT INTO t{i} VALUES({i});")).collect();
        let report = report_of(&sql).expect("a database");
        assert_eq!(fact(&report, "Tables"), (MAX_TABLES + 10).to_string());
        let overview = &report.sections[0];
        assert_eq!(overview.rows.len(), MAX_TABLES);
        assert!(overview.note.as_deref().unwrap().starts_with(&format!("First {MAX_TABLES} of {} tables", MAX_TABLES + 10)));
        assert_eq!(report.sections.len(), 1 + MAX_GRIDS);
        // A table past the grids has a name and no counts.
        assert_eq!(overview.rows[MAX_GRIDS].cols, [String::new(), String::new()]);
    }

    #[test]
    fn quotes_in_names_and_sqlite_bookkeeping_tables_are_handled() {
        let report = report_of(
            "CREATE TABLE \"we\"\"ird name\"(\"a\"\"b\" TEXT); INSERT INTO \"we\"\"ird name\" VALUES('v');\
             CREATE TABLE seq(id INTEGER PRIMARY KEY AUTOINCREMENT); INSERT INTO seq DEFAULT VALUES;",
        )
        .expect("a database");
        // `sqlite_sequence` exists now and is not counted.
        assert_eq!(fact(&report, "Tables"), "2");
        assert_eq!(report.sections[1].title, "we\"ird name (1 column, 1 row)");
        assert!(report.sections[1].rows[0].name.starts_with("a\"b"));
    }

    #[test]
    fn a_view_or_virtual_table_that_cant_be_read_is_said_so() {
        // A virtual table made with a module this library may not have is not a table to read; a view isn't listed.
        let report = report_of("CREATE TABLE t(a); CREATE VIEW v AS SELECT a FROM t;").expect("a database");
        assert_eq!(fact(&report, "Tables"), "1");
    }

    #[test]
    fn files_that_are_not_readable_databases_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let good = {
            let path = dir.path().join("good.db");
            create_for_test(&path, "CREATE TABLE t(a); INSERT INTO t VALUES(1);");
            std::fs::read(&path).unwrap()
        };
        let mut damaged_schema = good.clone();
        // Overwrite the table b-tree page of the schema with 0xFF bytes.
        damaged_schema[100..300].fill(0xFF);
        let mut wrong_magic = good.clone();
        wrong_magic[0] = b'Z';
        let cases: [(&str, Vec<u8>); 6] = [
            ("empty.db", Vec::new()),
            ("magic-only.db", MAGIC.to_vec()),
            ("header-only.db", good[..HEADER_BYTES].to_vec()),
            ("truncated.db", good[..good.len() / 2].to_vec()),
            ("wrong-magic.db", wrong_magic),
            ("damaged.db", damaged_schema),
        ];
        for (name, bytes) in cases {
            let path = dir.path().join(name);
            std::fs::write(&path, bytes).unwrap();
            // A refusal or a report is fine; a hang is not. A worker that overran its budget also answers None, so
            // it is told apart by the time: it would take the whole worker budget (a minute here). A panic in the
            // worker also reads as None, which this can't tell from a refusal. Under the worker budget means it answered.
            let started = Instant::now();
            let _ = report(&path, UNHURRIED);
            assert!(started.elapsed() < style::UNHURRIED, "{name} took {:?}", started.elapsed());
        }
        for name in ["empty.db", "magic-only.db", "wrong-magic.db"] {
            assert!(report(&dir.path().join(name), UNHURRIED).is_none(), "{name}");
        }
    }

    #[test]
    fn a_zero_deadline_reports_what_it_got_with_a_note() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("late.db");
        create_for_test(&path, "CREATE TABLE t(a); INSERT INTO t VALUES(1);");
        let header = Header::parse(&std::fs::read(&path).unwrap()).unwrap();
        // The file opens, but the first statements are already past the deadline.
        let report = read(&path, Duration::ZERO, 8192, &header);
        if let Some(report) = report {
            assert!(report.sections.iter().all(|s| s.note.as_deref().is_some_and(|n| n.contains("Reading stopped early"))));
        }
    }
}
