//! The parent's handling of a child that hangs, writes nonsense, or is no longer wanted. The real child (Peep's exe on
//! real and crafted PDFs) is tested in `apps/peep/tests/pdf_outline.rs`, where Peep's exe is built.
use super::*;

/// A file any test child can be handed as its stdin, which these children ignore: the test binary itself.
fn any_file() -> PathBuf {
    std::env::current_exe().unwrap()
}

/// A child that runs a PowerShell `script` and ignores the page count `read` appends: PowerShell joins the
/// arguments after `-Command` into the script, so the trailing `#` makes them a comment.
fn script(script: &str) -> ChildCommand {
    let args = ["-NoProfile", "-NonInteractive", "-Command", &format!("{script} #")];
    let exe = system32(&["WindowsPowerShell", "v1.0", "powershell.exe"]);
    ChildCommand { exe, args: args.iter().map(Into::into).collect() }
}

/// A Windows tool's full path under System32 (`Job::spawn` takes no bare names).
fn system32(parts: &[&str]) -> PathBuf {
    let root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
    parts.iter().fold(Path::new(&root).join("System32"), |path, part| path.join(part))
}

fn wait(reader: &Reader, patience: Duration) -> Option<Outline> {
    let until = Instant::now() + patience;
    while Instant::now() < until {
        if let Poll::Done(outline) = reader.poll() {
            return Some(outline);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    None
}

const STAMP: Stamp = Stamp { volume: 7, index: 8, len: 1, written: 2 };
/// How long PowerShell may take to start and answer: every positive wait in a test takes `UNHURRIED` (a minute),
/// and the children that must be cut short run longer than it (a two-minute sleep, a five-minute ping).
const START_PATIENCE: Duration = crate::style::UNHURRIED;

/// Off the interactive window station (the gate's SSH session) no child starts on the lowered token, so every read
/// must give no Contents and say so, never retry on Peep's own token; true when that held, and the test has nothing
/// more it can check there. On a desktop (a laptop, the gate's `--desktop` mode) it is false and the test goes on.
fn unavailable_here(outline: &Outline) -> bool {
    if sill::low_rights::interactive_window_station() {
        return false;
    }
    assert!(outline.entries.is_empty());
    assert!(outline.note.contains("couldn't start on its lowered token"), "{}", outline.note);
    true
}

#[test]
fn a_child_past_the_deadline_is_killed() {
    let deadline = Duration::from_millis(1500);
    let started = Instant::now();
    let reader = Reader::start_with(script("Start-Sleep -Seconds 120"), any_file(), 1, STAMP, deadline).unwrap();
    let outline = wait(&reader, deadline + START_PATIENCE).expect("no answer after the deadline");
    if unavailable_here(&outline) {
        return;
    }
    assert!(outline.entries.is_empty());
    assert!(outline.note.contains("took over 1.5 s and was stopped"), "{}", outline.note);
    // The answer came at the deadline, not when the two-minute sleep would have ended.
    // clock: `START_PATIENCE` is `UNHURRIED`; the sleep runs 120 s, past the deadline plus it.
    assert!(started.elapsed() < deadline + START_PATIENCE);
}

#[test]
fn nonsense_and_a_crash_give_no_contents() {
    for (child, why) in [
        // `[Console]::Out.Write`, not `Write-Output`, which ends lines with CR LF.
        (
            script("[Console]::Out.Write('peep-pdf-outline 2' + [char]10 + 'entry 0 0 Half' + [char]10)"),
            "refused: output without the end line",
        ),
        (script("Write-Output 'hello'"), "refused: output without the header"),
        (script("exit 3"), "ended without an answer (exit code 0x3)"),
    ] {
        let reader = Reader::start_with(child, any_file(), 1, STAMP, START_PATIENCE).unwrap();
        let outline = wait(&reader, START_PATIENCE * 2).expect("no answer");
        if unavailable_here(&outline) {
            return;
        }
        assert!(outline.entries.is_empty());
        assert!(outline.note.contains(why), "{} (wanted {why})", outline.note);
    }
}

#[test]
fn a_descendant_holding_the_pipe_is_ended_with_the_child() {
    // cmd starts a five-minute ping in the background, sharing its stdout, and exits at once; `rem` swallows the page
    // count `read` appends.
    let args = ["/c", "start", "/b", "ping", "-n", "300", "127.0.0.1", "&", "rem"];
    let child = ChildCommand { exe: system32(&["cmd.exe"]), args: args.iter().map(Into::into).collect() };
    let started = Instant::now();
    let reader = Reader::start_with(child, any_file(), 1, STAMP, READ_DEADLINE).unwrap();
    let outline = wait(&reader, START_PATIENCE).expect("the read waited on the descendant's pipe");
    if unavailable_here(&outline) {
        return;
    }
    assert!(outline.note.contains("refused"), "{}", outline.note);
    // clock: `START_PATIENCE` is `UNHURRIED`; the ping runs about 300 s, past it.
    assert!(started.elapsed() < START_PATIENCE);
}

#[test]
fn an_answer_for_a_replaced_file_is_dropped() {
    let answer = |stamp| {
        Ok(Ok(wire::Answer {
            stamp,
            entries: vec![Entry { title: "One".into(), depth: 0, page: 0 }],
            note: "read in 1 ms".into(),
        }))
    };
    let job = Job::new(None).unwrap();
    let kept = finish(answer(Some(STAMP)), STAMP, Instant::now(), &job);
    assert_eq!(kept.entries.len(), 1);
    assert!(kept.note.starts_with("pdf contents: 1 entry (read in 1 ms)"), "{}", kept.note);
    // A newer write, and a different file with the same length and last-write time.
    for other in [Stamp { written: 3, ..STAMP }, Stamp { index: 9, ..STAMP }, Stamp { volume: 6, ..STAMP }] {
        let dropped = finish(answer(Some(other)), STAMP, Instant::now(), &job);
        assert!(dropped.entries.is_empty());
        assert!(dropped.note.contains("the file changed after it loaded"), "{}", dropped.note);
    }
    assert!(finish(answer(None), STAMP, Instant::now(), &job).entries.is_empty());
}

/// The arrowing a card does through a folder of big PDFs, without the card: reads of the PDF named in
/// `PEEP_OUTLINE_CANCEL`, by Peep's exe named in `PEEP_EXE`, each dropped part way through its parse, and then one
/// left to finish. Every dropped child must be gone (its read's thread waits for the process to end before it lets
/// go of the job) and the last read must still answer.
#[test]
#[ignore = "a measurement: set PEEP_EXE and PEEP_OUTLINE_CANCEL and run with --ignored --nocapture"]
fn reads_dropped_mid_parse_leave_no_child() {
    let exe = std::env::var_os("PEEP_EXE").expect("PEEP_EXE names Peep's exe");
    let path = PathBuf::from(std::env::var_os("PEEP_OUTLINE_CANCEL").expect("PEEP_OUTLINE_CANCEL names a PDF"));
    let exe = std::path::absolute(exe).expect("PEEP_EXE is a usable path");
    let command = ChildCommand { exe, args: vec![crate::pdf_outline::CHILD_COMMAND.into()] };
    let stamp = Stamp::of_path(&path).unwrap();
    for wait_ms in [0, 30, 60, 120, 250, 500, 1000] {
        let reader = Reader::start_with(command.clone(), path.clone(), usize::MAX, stamp, READ_DEADLINE).unwrap();
        std::thread::sleep(Duration::from_millis(wait_ms));
        let stop = Arc::clone(&reader.stop);
        let dropped = Instant::now();
        drop(reader);
        while Arc::strong_count(&stop) > 1 {
            // clock: a test of the drop beating the deadline, which would end the child anyway.
            assert!(dropped.elapsed() < READ_DEADLINE, "a child dropped after {wait_ms} ms outlived its reader");
            std::thread::sleep(Duration::from_millis(5));
        }
        println!("dropped after {wait_ms} ms: the child was gone {:.0} ms later", dropped.elapsed().as_secs_f64() * 1000.0);
    }
    let reader = Reader::start_with(command, path, usize::MAX, stamp, deadline(stamp.len)).unwrap();
    let outline = wait(&reader, deadline(stamp.len) + START_PATIENCE).expect("no answer");
    println!("the read left to finish: {} entries; {}", outline.entries.len(), outline.note);
    assert!(!outline.entries.is_empty(), "{}", outline.note);
}

#[test]
fn dropping_the_reader_stops_the_child_at_once() {
    let started = Instant::now();
    let reader = Reader::start_with(script("Start-Sleep -Seconds 120"), any_file(), 1, STAMP, READ_DEADLINE).unwrap();
    let stop = Arc::clone(&reader.stop);
    drop(reader);
    // The read's thread lets go of the job once the killed child's pipe closes, well before the deadline would have
    // killed it.
    while Arc::strong_count(&stop) > 1 {
        // clock: a test of the drop beating the deadline, which would end the child anyway.
        assert!(started.elapsed() < READ_DEADLINE, "the child outlived its reader");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_file_the_parent_cannot_open_starts_no_child() {
    let gone = std::env::temp_dir().join("peep-outline-test-not-there.pdf");
    let reader = Reader::start_with(script("exit 0"), gone, 1, STAMP, START_PATIENCE).unwrap();
    let outline = wait(&reader, START_PATIENCE).expect("no answer");
    assert!(outline.entries.is_empty());
    assert!(outline.note.contains("couldn't open the file"), "{}", outline.note);
}

#[test]
fn big_files_get_more_time_and_memory_within_bounds() {
    assert_eq!(deadline(0), READ_DEADLINE);
    assert_eq!(deadline(300 << 20), READ_DEADLINE + Duration::from_secs(30));
    assert_eq!(memory_limit(0), MEMORY_LIMIT);
    assert_eq!(memory_limit(100 << 20), MEMORY_LIMIT + (400 << 20));
    assert_eq!(memory_limit(u64::MAX), MEMORY_LIMIT_MAX);
}

#[test]
fn a_file_read_before_is_remembered_by_its_stamp_and_the_oldest_goes_first() {
    let stamp = |index| Stamp { volume: 1, index, len: 10, written: 20 };
    let entry = Entry { title: "Chapter 1".into(), depth: 0, page: 4 };
    let mut recent = VecDeque::new();
    keep(&mut recent, stamp(1), std::slice::from_ref(&entry));
    assert_eq!(find(&recent, stamp(1)), Some(vec![entry.clone()]));
    assert_eq!(find(&recent, Stamp { written: 21, ..stamp(1) }), None, "a file written since is read afresh");
    for index in 2..=REMEMBERED as u64 + 1 {
        keep(&mut recent, stamp(index), &[]);
    }
    assert_eq!(find(&recent, stamp(1)), None, "the oldest went when the list was full");
    assert_eq!(find(&recent, stamp(2)), Some(Vec::new()), "a file without an outline is remembered too");
}
