use scout::{history::History, ranking::normalize};

#[test]
fn concurrent_picks_are_preserved_and_normalized() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("example.txt");
    std::fs::write(&path, "example")?;
    let history = History::new(dir.path().join("history/picks.jsonl"));
    std::thread::scope(|scope| {
        for _ in 0..8 {
            let history = &history;
            let path = &path;
            scope.spawn(move || history.pick(path, "  Example   Query ").unwrap());
        }
    });
    let (picks, _) = history.read()?;
    assert_eq!(picks.len(), 8);
    assert!(
        picks
            .iter()
            .all(|p| p.query == "example query" && p.path == normalize(&path.to_string_lossy()))
    );
    Ok(())
}

#[test]
fn damaged_history_line_is_skipped_and_not_overwritten() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("example.txt");
    std::fs::write(&path, "example")?;
    let history = History::new(dir.path().join("picks.jsonl"));
    history.pick(&path, "example")?;
    let good = std::fs::read_to_string(&history.path)?;
    let damaged = format!("{{\"half-written\n{good}");
    std::fs::write(&history.path, &damaged)?;
    let (picks, skipped) = history.read()?;
    assert_eq!(picks.len(), 1, "the good pick survives the damaged line");
    assert_eq!(skipped, 1);
    assert_eq!(std::fs::read_to_string(&history.path)?, damaged);
    assert!(history.pick(&dir.path().join("missing"), "q").is_err());
    Ok(())
}

#[test]
fn reads_observe_picks_from_other_instances() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("example.txt");
    std::fs::write(&path, "example")?;
    let history = History::new(dir.path().join("picks.jsonl"));
    history.pick(&path, "first")?;
    assert_eq!(history.read()?.0.len(), 1);
    History::new(history.path.clone()).pick(&path, "second")?;
    assert_eq!(history.read()?.0.len(), 2);
    Ok(())
}

#[test]
fn torn_utf8_line_is_skipped() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("example.txt");
    std::fs::write(&path, "example")?;
    let history = History::new(dir.path().join("picks.jsonl"));
    history.pick(&path, "example")?;
    let good = std::fs::read(&history.path)?;
    // A record torn after the first two bytes of a three-byte UTF-8 character.
    let mut damaged = b"{\"path\":\"\xE2\x82\n".to_vec();
    damaged.extend_from_slice(&good);
    std::fs::write(&history.path, &damaged)?;
    let (picks, skipped) = history.read()?;
    assert_eq!(picks.len(), 1);
    assert_eq!(skipped, 1);
    assert_eq!(std::fs::read(&history.path)?, damaged);
    Ok(())
}

#[test]
fn pick_after_torn_tail_survives() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("example.txt");
    std::fs::write(&path, "example")?;
    let history = History::new(dir.path().join("picks.jsonl"));
    std::fs::write(&history.path, b"{\"half-written")?;
    history.pick(&path, "example")?;
    let (picks, skipped) = history.read()?;
    assert_eq!(picks.len(), 1);
    assert_eq!(skipped, 1);
    assert!(std::fs::read(&history.path)?.starts_with(b"{\"half-written\n"));
    Ok(())
}

#[test]
fn pick_after_valid_line_without_newline_keeps_both() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("example.txt");
    std::fs::write(&path, "example")?;
    let history = History::new(dir.path().join("picks.jsonl"));
    history.pick(&path, "first")?;
    let mut first = std::fs::read(&history.path)?;
    assert_eq!(first.pop(), Some(b'\n'));
    std::fs::write(&history.path, &first)?;
    history.pick(&path, "second")?;
    let (picks, skipped) = history.read()?;
    assert_eq!(picks.len(), 2);
    assert_eq!(skipped, 0);
    Ok(())
}

#[test]
fn separate_processes_append_complete_records_after_a_torn_tail() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("example.txt");
    std::fs::write(&path, "example")?;
    let history = History::new(dir.path().join("picks.jsonl"));
    std::fs::write(&history.path, b"{torn")?;
    let mut children = Vec::new();
    for i in 0..4 {
        let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_scout"));
        command
            .arg("--history")
            .arg(&history.path)
            .arg("pick")
            .arg(&path)
            .arg("--query")
            .arg(format!("process {i}"));
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(windows::Win32::System::Threading::CREATE_NO_WINDOW.0);
        }
        children.push(command.spawn()?);
    }
    for mut child in children {
        assert!(child.wait()?.success());
    }
    let (picks, skipped) = history.read()?;
    assert_eq!(skipped, 1);
    assert_eq!(picks.len(), 4);
    for i in 0..4 {
        assert!(picks.iter().any(|p| p.query == format!("process {i}")));
    }
    Ok(())
}

#[test]
fn first_pick_into_an_empty_file_has_no_blank_record() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("example.txt");
    std::fs::write(&path, "example")?;
    let history = History::new(dir.path().join("picks.jsonl"));
    std::fs::write(&history.path, [])?;
    history.pick(&path, "example")?;
    let bytes = std::fs::read(&history.path)?;
    assert_eq!(bytes.first(), Some(&b'{'));
    assert_eq!(bytes.iter().filter(|&&b| b == b'\n').count(), 1);
    assert_eq!(history.read()?.1, 0);
    Ok(())
}
