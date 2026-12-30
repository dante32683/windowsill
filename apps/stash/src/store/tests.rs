use super::*;

fn text(s: &str) -> Body {
    Body::Text { text: s.to_owned(), html: None, rtf: None }
}

fn texts(h: &History) -> Vec<&str> {
    h.entries().iter().filter_map(Entry::text).collect()
}

#[test]
fn newest_first_and_a_repeat_moves_to_the_top() {
    let mut h = History::new(500, 3_600_000);
    h.add(text("a"), String::new(), 1, false);
    h.add(text("b"), String::new(), 2, false);
    assert_eq!(h.add(text("a"), "x.exe".into(), 3, false), Added::Moved(1));
    assert_eq!(texts(&h), ["a", "b"]);
    assert_eq!(h.entries()[0].app, "x.exe");
}

#[test]
fn a_slow_image_lands_in_time_order() {
    let mut h = History::new(500, 3_600_000);
    h.add(text("later"), String::new(), 20, false);
    h.add(Body::Image { hash: 7, width: 1, height: 1 }, String::new(), 10, false);
    assert!(matches!(h.entries()[1].body, Body::Image { .. }));
}

#[test]
fn the_oldest_unpinned_entries_prune_and_pins_and_keys_stay() {
    let mut h = History::new(2, 3_600_000);
    h.add(text("pinned"), String::new(), 1, false);
    h.set_pinned(1, true);
    h.add(text("key"), String::new(), 2, true);
    h.add(text("a"), String::new(), 3, false);
    h.add(text("b"), String::new(), 4, false);
    h.add(text("c"), String::new(), 5, false);
    assert_eq!(texts(&h), ["c", "b", "key", "pinned"]);
}

#[test]
fn keys_expire_after_their_lifetime_and_cannot_be_pinned() {
    let mut h = History::new(500, 1000);
    let Added::New(id) = h.add(text("ghp_x"), String::new(), 0, true) else { panic!() };
    assert!(!h.set_pinned(id, true));
    assert_eq!(h.next_expiry(), Some(1000));
    assert!(!h.expire(999));
    assert!(h.expire(1000));
    assert!(h.entries().is_empty());
}

#[test]
fn key_expiry_does_not_overflow_for_future_times() {
    let mut history = History::new(500, 1000);
    history.add(text("secret"), String::new(), u64::MAX - 1, true);
    assert_eq!(history.next_expiry(), Some(u64::MAX));
    assert!(!history.expire(u64::MAX - 1));
}

#[test]
fn a_key_and_the_same_text_as_a_normal_copy_stay_apart() {
    let mut h = History::new(500, 1000);
    h.add(text("same"), String::new(), 0, true);
    assert!(matches!(h.add(text("same"), String::new(), 1, false), Added::New(_)));
    assert_eq!(h.entries().len(), 2);
}

#[test]
fn clear_keeps_pins() {
    let mut h = History::new(500, 1000);
    h.add(text("a"), String::new(), 0, false);
    h.add(text("b"), String::new(), 1, false);
    h.set_pinned(2, true);
    h.clear();
    assert_eq!(texts(&h), ["b"]);
}

#[test]
fn failed_asset_write_leaves_the_valid_history_index_unchanged() {
    let dir = std::env::temp_dir().join(format!("stash-failed-save-{}", crate::config::random_id()));
    let mut history = History::new(500, 1000);
    history.add(text("saved"), String::new(), 1, false);
    save(&dir, &mut history, false).unwrap();
    let index = dir.join("history.json");
    let before = fs::read(&index).unwrap();
    // A file where the blob directory must go deterministically refuses the next asset write.
    fs::write(dir.join("blobs"), b"not a directory").unwrap();
    history.add(text(&"x".repeat(INLINE_LIMIT + 1)), String::new(), 2, false);
    assert!(save(&dir, &mut history, false).is_err());
    assert_eq!(fs::read(&index).unwrap(), before);
    assert_eq!(load(&dir, 500, 1000).unwrap().get(1).unwrap().text(), Some("saved"));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_pin_past_the_byte_budget_is_refused_and_existing_pins_stay() {
    let mut h = History::new(500, 1000);
    let big = |c: &str| Body::Text { text: c.repeat(PINNED_BYTES_BUDGET / 2 + 1), html: None, rtf: None };
    let a = h.add(big("a"), String::new(), 1, false).id();
    let b = h.add(big("b"), String::new(), 2, false).id();
    assert!(h.set_pinned(a, true));
    assert!(!h.set_pinned(b, true), "the second large pin goes past the budget");
    assert!(h.set_pinned(a, true), "pinning an entry that is already pinned never counts it twice");
    assert!(h.get(a).unwrap().pinned && !h.get(b).unwrap().pinned);
    assert!(h.set_pinned(a, false) && h.set_pinned(b, true), "unpinning frees the budget");
}

#[test]
fn recopying_a_pin_checks_the_replacement_formatting_budget() {
    let mut h = History::new(500, 1000);
    // Five 12 MiB HTML copies fit the clipboard's 16 MiB field limit and almost fill the 64 MiB pin budget.
    let rich = |text: &str, mib: usize| Body::Text {
        text: text.into(),
        html: Some(Rich::Held("h".repeat(mib * 1024 * 1024))),
        rtf: None,
    };
    for index in 0..5 {
        let id = h.add(rich(&format!("text {index}"), 12), String::new(), index, false).id();
        assert!(h.set_pinned(id, true));
    }
    assert_eq!(h.add(rich("text 0", 16), String::new(), 10, false), Added::FormattingKept(1));
    assert_eq!(h.get(1).unwrap().time, 10);
    assert_eq!(h.get(1).unwrap().budget_bytes(), 12 * 1024 * 1024 + "text 0".len());
    assert!(h.entries().iter().filter(|e| e.pinned).map(Entry::budget_bytes).sum::<usize>() <= PINNED_BYTES_BUDGET);
    assert_eq!(h.add(rich("text 0", 13), String::new(), 11, false), Added::Moved(1));
}

#[test]
fn long_formatting_is_kept_by_name_after_a_save_and_a_load() {
    let dir = std::env::temp_dir().join(format!("stash-rich-{}", crate::config::random_id()));
    let html = "<p>web page</p>".repeat(INLINE_LIMIT);
    let rtf = r"{\rtf1 short}".to_owned();
    let body = Body::Text { text: "web page".into(), html: Some(Rich::Held(html.clone())), rtf: Some(Rich::Held(rtf.clone())) };
    let mut h = History::new(500, 1000);
    h.add(body.clone(), String::new(), 1, false);
    save(&dir, &mut h, false).unwrap();
    let stored = |h: &History| match &h.get(1).unwrap().body {
        Body::Text { html: Some(Rich::Stored { .. }), rtf: Some(Rich::Held(short)), .. } => short == &rtf,
        _ => false,
    };
    assert!(stored(&h), "the save let go of the long HTML and kept the short RTF, which history.json holds inline");
    let index = fs::read(dir.join("history.json")).unwrap();
    let mut back = load(&dir, 500, 1000).unwrap();
    assert!(stored(&back), "a load names the blob without reading it");
    let Body::Text { html: Some(read), .. } = &back.get(1).unwrap().body else { panic!("no HTML") };
    assert_eq!(read.read(&dir).unwrap(), html);
    assert_eq!(read.bytes(), html.len(), "the pin budget still counts stored formatting");
    // An extension is given an entry's plain text (`Entry::text`), which stays in memory.
    assert_eq!(back.get(1).unwrap().text(), Some("web page"));
    // The same copy again is the same entry, and its formatting stays on disk.
    assert_eq!(back.add(body, String::new(), 2, false), Added::Moved(1));
    assert!(stored(&back) && !back.recovered);
    save(&dir, &mut back, false).unwrap();
    let mut first: Value = serde_json::from_slice(&index).unwrap();
    first["entries"][0]["time"] = json!(2);
    let again: Value = serde_json::from_slice(&fs::read(dir.join("history.json")).unwrap()).unwrap();
    assert_eq!(again, first, "a save names the same blob and inline fields as the first one did");
    assert_eq!(fs::read_dir(dir.join("blobs")).unwrap().count(), 1);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_history_written_by_an_earlier_stash_loads_its_formatting() {
    let dir = std::env::temp_dir().join(format!("stash-rich-old-{}", crate::config::random_id()));
    let html = "<b>old</b>".repeat(INLINE_LIMIT);
    let file = rich::blob_name(&html);
    write_bytes_atomic(&rich::blob_path(&dir, &file), html.as_bytes()).unwrap();
    let doc = json!({"version": 1, "entries": [
        {"id": 1, "time": 1, "kind": "text", "text": "old", "htmlFile": file, "rtf": r"{\rtf1 old}"},
        {"id": 2, "time": 2, "kind": "text", "text": "plain"},
    ]});
    fs::write(dir.join("history.json"), doc.to_string()).unwrap();
    let back = load(&dir, 500, 1000).unwrap();
    assert!(!back.recovered);
    let Body::Text { html: Some(read), rtf: Some(rtf), .. } = &back.get(1).unwrap().body else { panic!("formatting lost") };
    assert_eq!(read.read(&dir).unwrap(), html);
    assert_eq!(rtf.read(&dir).unwrap(), r"{\rtf1 old}");
    assert!(matches!(&back.get(2).unwrap().body, Body::Text { html: None, rtf: None, .. }));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn replacing_rich_text_sweeps_only_the_superseded_blob() {
    let dir = std::env::temp_dir().join(format!("stash-recopy-{}", crate::config::random_id()));
    let mut h = History::new(500, 1000);
    let rich = |format: char| Body::Text {
        text: "same text".into(),
        html: Some(Rich::Held(format.to_string().repeat(INLINE_LIMIT + 1))),
        rtf: None,
    };
    h.add(rich('a'), String::new(), 1, false);
    save(&dir, &mut h, false).unwrap();
    let old = fs::read_dir(dir.join("blobs")).unwrap().next().unwrap().unwrap().path();
    h.add(rich('b'), String::new(), 2, false);
    assert!(h.sweep);
    save(&dir, &mut h, false).unwrap();
    assert!(!old.exists());
    assert_eq!(fs::read_dir(dir.join("blobs")).unwrap().count(), 1);
    assert_eq!(load(&dir, 500, 1000).unwrap().get(1).unwrap().body, rich('b'));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_failed_sweep_is_retried_on_the_next_save() {
    use std::os::windows::fs::OpenOptionsExt;
    let dir = std::env::temp_dir().join(format!("stash-sweep-retry-{}", crate::config::random_id()));
    let orphan = image_path(&dir, 7);
    write_bytes_atomic(&orphan, b"held by another program").unwrap();
    let hold = fs::OpenOptions::new().read(true).share_mode(0).open(&orphan).unwrap();
    let mut h = History::new(500, 1000);
    h.sweep = true;
    save(&dir, &mut h, false).unwrap();
    assert!(orphan.exists());
    assert!(h.sweep);
    drop(hold);
    save(&dir, &mut h, false).unwrap();
    assert!(!orphan.exists());
    assert!(!h.sweep);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn the_oldest_keys_go_when_keys_pass_the_byte_budget() {
    let mut h = History::new(500, 1_000_000);
    let big = |c: &str| Body::Text { text: c.repeat(KEY_BYTES_BUDGET / 2 + 1), html: None, rtf: None };
    h.add(big("a"), String::new(), 1, true);
    h.add(text("normal"), String::new(), 2, false);
    h.add(big("b"), String::new(), 3, true);
    assert_eq!(h.entries().iter().filter(|e| e.secret).count(), 1, "the older key made room");
    assert!(h.entries().iter().any(|e| e.text() == Some("normal")), "ordinary entries are untouched");
    assert!(h.entries().iter().find(|e| e.secret).unwrap().text().unwrap().starts_with('b'));
}

#[test]
fn a_lone_surrogate_in_a_copied_path_survives_a_save_and_stays_distinct() {
    use std::{ffi::OsString, os::windows::ffi::OsStringExt};
    let path = |unit: u16| PathBuf::from(OsString::from_wide(&[b'C' as u16, b':' as u16, b'\\' as u16, unit]));
    let (low, high) = (path(0xD800), path(0xD801));
    let dir = std::env::temp_dir().join(format!("stash-test-surrogate-{}", std::process::id()));
    // Test-directory cleanup is best effort; only this fixture's temporary files can remain.
    let _ = fs::remove_dir_all(&dir);
    let mut h = History::new(500, 1000);
    h.add(Body::Files { paths: vec![low.clone()] }, String::new(), 1, false);
    h.add(Body::Files { paths: vec![high.clone()] }, String::new(), 2, false);
    assert_eq!(h.entries().len(), 2, "two names that differ only in a lone surrogate are two entries");
    save(&dir, &mut h, false).unwrap();
    let back = load(&dir, 500, 1000).unwrap();
    let loaded = |id| match &back.get(id).unwrap().body {
        Body::Files { paths } => paths[0].clone(),
        other => panic!("not files: {other:?}"),
    };
    assert_eq!(loaded(1), low);
    assert_eq!(loaded(2), high);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn saves_and_loads_without_keys_and_with_long_text_in_a_blob() {
    let dir = std::env::temp_dir().join(format!("stash-test-{}", std::process::id()));
    // Test-directory cleanup is best effort; only this fixture's temporary files can remain.
    let _ = fs::remove_dir_all(&dir);
    let mut h = History::new(500, 1000);
    let long = "x".repeat(INLINE_LIMIT + 1);
    h.add(Body::Text { text: long.clone(), html: Some(Rich::Held("<b>x</b>".into())), rtf: None }, "a.exe".into(), 5, false);
    h.add(text("ghp_secret"), String::new(), 6, true);
    h.add(Body::Files { paths: vec![PathBuf::from("C:\\x.txt")] }, String::new(), 7, false);
    h.set_pinned(1, true);
    save(&dir, &mut h, false).unwrap();
    let back = load(&dir, 500, 1000).unwrap();
    assert_eq!(back.entries().len(), 2);
    assert!(back.entries().iter().all(|e| !e.secret));
    let first = back.get(1).unwrap();
    assert!(first.pinned);
    assert_eq!(first.text(), Some(long.as_str()));
    assert_eq!(fs::read_dir(dir.join("blobs")).unwrap().count(), 1);
    // A new entry after loading doesn't reuse an id.
    let mut back = back;
    assert!(matches!(back.add(text("new"), String::new(), 9, false), Added::New(id) if id > 3));
    // Test-directory cleanup is best effort; only this fixture's temporary files can remain.
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn loading_drops_saved_keys_and_rewrites_the_file() {
    // Dummy keys in each shape the key rules know: a bare random token and one inside a pair of matching quotes.
    const BARE: &str = "Zx9Qm2Lr7Tb4Wn8Kp3Hs6Vd1Fg5Jc0Ya";
    const QUOTED: &str = "\"ghp_a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5P6q7R8\"";
    let dir = tempfile::tempdir().unwrap();
    let ordinary = [
        json!({ "id": 7, "time": 70, "app": "C:\\a.exe", "pinned": false, "kind": "text", "text": "hello world",
                "html": "<b>hello</b> world" }),
        json!({ "id": 3, "time": 30, "app": "", "pinned": true, "kind": "text", "text": "pinned note" }),
        json!({ "id": 2, "time": 20, "app": "", "pinned": false, "kind": "files", "paths": ["C:\\x.txt"] }),
    ];
    let key = |id: u64, time: u64, text: &str| json!({ "id": id, "time": time, "app": "", "pinned": false, "kind": "text", "text": text });
    let entries = [ordinary[0].clone(), key(6, 60, BARE), ordinary[1].clone(), key(4, 40, QUOTED), ordinary[2].clone()];
    let doc = json!({ "version": HISTORY_VERSION, "entries": entries });
    fs::write(dir.path().join("history.json"), serde_json::to_vec(&doc).unwrap()).unwrap();

    let h = load(dir.path(), 500, 1000).unwrap();
    assert_eq!(h.entries().iter().map(|e| e.id).collect::<Vec<_>>(), [7, 3, 2]);
    assert!(h.get(3).unwrap().pinned);
    assert!(!h.recovered);

    let on_disk = fs::read_to_string(dir.path().join("history.json")).unwrap();
    assert!(!on_disk.contains(BARE) && !on_disk.contains("ghp_"));
    // Ordinary entries are written back field for field, in order.
    let saved: Value = serde_json::from_str(&on_disk).unwrap();
    assert_eq!(saved["entries"].as_array().unwrap(), &ordinary);
}

#[test]
fn a_zero_length_blob_is_rewritten_on_the_next_save() {
    let dir = std::env::temp_dir().join(format!("stash-test-blob-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let long = "x".repeat(INLINE_LIMIT + 1);
    let mut h = History::new(500, 1000);
    h.add(text(&long), String::new(), 1, false);
    save(&dir, &mut h, false).unwrap();
    let blob = fs::read_dir(dir.join("blobs")).unwrap().next().unwrap().unwrap().path();
    fs::write(&blob, b"").unwrap();
    save(&dir, &mut h, false).unwrap();
    assert_eq!(fs::read_to_string(&blob).unwrap(), long);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_history_file_locked_for_a_moment_is_still_read() {
    use std::os::windows::fs::OpenOptionsExt;
    let dir = std::env::temp_dir().join(format!("stash-test-lock-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("history.json");
    fs::write(&path, b"{}").unwrap();
    // share_mode(0) denies every other open, like a scanner holding the file.
    let held = fs::OpenOptions::new().read(true).share_mode(0).open(&path).unwrap();
    assert!(fs::read(&path).is_err());
    let releaser = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        drop(held);
    });
    assert_eq!(read_with_retry(&path, LOAD_RETRIES, Duration::from_millis(50)).unwrap(), b"{}");
    releaser.join().unwrap();
    // A missing file is final, not retried: a retry would wait `UNHURRIED`, so one fails the bound below instead of
    // passing slowly.
    let started = std::time::Instant::now();
    let missing = read_with_retry(&dir.join("absent.json"), LOAD_RETRIES, crate::UNHURRIED);
    assert_eq!(missing.unwrap_err().kind(), io::ErrorKind::NotFound);
    assert!(started.elapsed() < crate::UNHURRIED);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn an_image_whose_file_is_gone_is_recovered() {
    let dir = std::env::temp_dir().join(format!("stash-test-img-{}", std::process::id()));
    // Test-directory cleanup is best effort; only this fixture's temporary files can remain.
    let _ = fs::remove_dir_all(&dir);
    let mut h = History::new(500, 1000);
    h.add(Body::Image { hash: 0xabc, width: 2, height: 2 }, String::new(), 1, false);
    save(&dir, &mut h, false).unwrap();
    let recovered = load(&dir, 500, 1000).unwrap();
    assert!(recovered.recovered);
    assert!(recovered.entries().is_empty());
    // Test-directory cleanup is best effort; only this fixture's temporary files can remain.
    let _ = fs::remove_dir_all(&dir);
}
#[test]
fn incomplete_history_preserves_index_and_assets() {
    let dir = std::env::temp_dir().join(format!("stash-corrupt-{}", std::process::id()));
    fs::create_dir_all(dir.join("images")).unwrap();
    fs::create_dir_all(dir.join("blobs")).unwrap();
    let image = image_path(&dir, 7);
    let blob = dir.join("blobs/kept.txt");
    fs::write(&image, b"image").unwrap();
    fs::write(&blob, b"text").unwrap();
    for original in [
        "{broken".to_owned(),
        json!({"version": 1, "entries": [{"kind": "unknown"}]}).to_string(),
        json!({"version": 1, "entries": [{"id": 1, "time": 1, "kind": "text", "text": "ok", "htmlFile": "missing.txt"}]})
            .to_string(),
    ] {
        fs::write(dir.join("history.json"), &original).unwrap();
        let mut history = load(&dir, 500, 1000).unwrap();
        assert!(history.recovered);
        save(&dir, &mut history, false).unwrap();
        let backups: Vec<_> =
            fs::read_dir(&dir).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().ends_with(".backup.json")).collect();
        assert!(backups.iter().any(|e| fs::read_to_string(e.path()).unwrap() == original));
        history.clear();
        save(&dir, &mut history, false).unwrap();
        assert!(image.exists());
        assert!(blob.exists());
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn recovery_keeps_valid_entries_and_backup_failure_blocks_save() {
    let dir = std::env::temp_dir().join(format!("stash-recovery-{}", crate::config::random_id()));
    fs::create_dir_all(&dir).unwrap();
    let original = json!({"version": 1, "entries": [
        {"id": 7, "time": 1, "kind": "text", "text": "valid"},
        {"kind": "unknown"}
    ]})
    .to_string();
    fs::write(dir.join("history.json"), &original).unwrap();
    let mut history = load(&dir, 500, 1000).unwrap();
    assert_eq!(texts(&history), ["valid"]);
    fs::remove_file(dir.join("history.json")).unwrap();
    fs::create_dir(dir.join("history.json")).unwrap();
    assert!(save(&dir, &mut history, false).is_err());
    assert!(history.backup_pending);
    fs::remove_dir_all(dir.join("history.json")).unwrap();
    fs::write(dir.join("history.json"), original).unwrap();
    save(&dir, &mut history, false).unwrap();
    assert!(!history.backup_pending);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn missing_index_starts_fresh_but_unreadable_index_fails() {
    let dir = std::env::temp_dir().join(format!("stash-unreadable-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    assert!(load(&dir, 500, 1000).unwrap().entries().is_empty());
    fs::create_dir(dir.join("history.json")).unwrap();
    assert!(load(&dir, 500, 1000).is_err());
    fs::remove_dir_all(dir).unwrap();
}
#[test]
fn sweep_preserves_assets_while_a_recovery_backup_exists() {
    let dir = std::env::temp_dir().join(format!("stash-backup-assets-{}", crate::config::random_id()));
    fs::create_dir_all(dir.join("images")).unwrap();
    fs::create_dir_all(dir.join("blobs")).unwrap();
    let assets = ["images/1.png", "images/1.thumb.png", "blobs/1.txt"];
    for asset in assets {
        fs::write(dir.join(asset), b"backup asset").unwrap();
    }
    // Even an unparseable history backup must keep its recoverable assets.
    let backup = dir.join("history.1.test.backup.json");
    fs::write(&backup, b"damaged JSON").unwrap();
    sweep(&dir, &HashSet::new());
    for asset in assets {
        assert!(dir.join(asset).exists());
    }
    fs::remove_file(backup).unwrap();
    sweep(&dir, &HashSet::new());
    for asset in assets {
        assert!(!dir.join(asset).exists());
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn sweep_waits_until_image_jobs_have_committed() {
    let dir = std::env::temp_dir().join(format!("stash-sweep-{}", crate::config::random_id()));
    let mut h = History::new(500, 1000);
    h.add(text("removed"), String::new(), 1, false);
    h.remove(1);
    let pending = image_path(&dir, 7);
    let orphan = image_path(&dir, 8);
    write_bytes_atomic(&pending, b"pending").unwrap();
    write_bytes_atomic(&orphan, b"orphan").unwrap();
    save(&dir, &mut h, true).unwrap();
    assert!(pending.exists());
    assert!(h.sweep);
    h.add(Body::Image { hash: 7, width: 1, height: 1 }, String::new(), 2, false);
    save(&dir, &mut h, false).unwrap();
    assert!(pending.exists());
    assert!(!orphan.exists());
    assert!(!h.sweep);
    fs::remove_dir_all(dir).unwrap();
}

/// Synthetic history for the memory probe: entries copied from web pages and Word, each with a kilobyte of plain
/// text, 20 KiB of HTML, and on every fourth one 40 KiB of RTF, all past `INLINE_LIMIT` so they live in `blobs\`.
const PROBE_ENTRIES: u64 = 500;
const PROBE_TEXT_BYTES: usize = 1024;
const PROBE_HTML_BYTES: usize = 20 * 1024;
const PROBE_RTF_BYTES: usize = 40 * 1024;
const PROBE_RTF_EVERY: u64 = 4;

fn write_probe_history(dir: &Path) {
    let blob = |content: String| {
        let file = format!("{}.txt", hex(fnv(&[content.as_bytes()])));
        write_bytes_atomic(&dir.join("blobs").join(&file), content.as_bytes()).unwrap();
        file
    };
    let filler = |seed: u64, bytes: usize| format!("{seed} ").repeat(bytes)[..bytes].to_owned();
    let entries: Vec<Value> = (1..=PROBE_ENTRIES)
        .map(|id| {
            let mut entry = json!({ "id": id, "time": id, "app": "", "pinned": false, "kind": "text" });
            entry["text"] = json!(filler(id, PROBE_TEXT_BYTES));
            entry["htmlFile"] = json!(blob(format!("<p>{}</p>", filler(id, PROBE_HTML_BYTES))));
            if id % PROBE_RTF_EVERY == 0 {
                entry["rtfFile"] = json!(blob(format!("{{\\rtf1 {}}}", filler(id, PROBE_RTF_BYTES))));
            }
            entry
        })
        .collect();
    let doc = json!({ "version": HISTORY_VERSION, "entries": entries });
    write_bytes_atomic(&dir.join("history.json"), &serde_json::to_vec(&doc).unwrap()).unwrap();
}

fn private_bytes() -> u64 {
    sill::memory::release_free_heap();
    sill::memory::usage().map_or(0, |usage| usage.private_bytes)
}

/// What a loaded history holds in private memory, with no window, hook, or clipboard. It reads a copy of a Stash
/// data folder named by `STASH_PROBE_HISTORY` (only reading it), or else builds the synthetic history above in the
/// temp folder and deletes it afterwards. Run it alone, since other tests' allocations would count:
/// `cargo test -p stash --release --lib idle_memory_of_a_loaded_history -- --ignored --nocapture`
#[test]
#[ignore = "memory measurement; run alone with --nocapture"]
fn idle_memory_of_a_loaded_history() {
    let given = std::env::var_os("STASH_PROBE_HISTORY").map(PathBuf::from);
    let synthetic = std::env::temp_dir().join(format!("stash-memory-probe-{}", crate::config::random_id()));
    let dir = given.clone().unwrap_or_else(|| {
        write_probe_history(&synthetic);
        synthetic.clone()
    });
    let before = private_bytes();
    let started = std::time::Instant::now();
    let history = load(&dir, 500, 3_600_000).expect("the probe history loads");
    let load_ms = started.elapsed().as_secs_f64() * 1000.0;
    let held = private_bytes().saturating_sub(before);
    let rich = history
        .entries()
        .iter()
        .filter(|e| matches!(&e.body, Body::Text { html, rtf, .. } if html.is_some() || rtf.is_some()))
        .count();
    println!(
        "{}: {} entries ({rich} with HTML or RTF) loaded in {load_ms:.0} ms; history holds {} private",
        if given.is_some() { "copied history" } else { "synthetic history" },
        history.entries().len(),
        sill::memory::mib_label(held),
    );
    drop(history);
    if given.is_none() {
        fs::remove_dir_all(&synthetic).unwrap();
    }
}

/// Health stash-9: `save` runs on the window thread, 400 ms after a change, and hashes every long text again to
/// name its blob, then writes and flushes `history.json`. Times the first save (blobs written) and unchanged saves
/// of two synthetic histories in the temp folder: the default 500 entries with large clips (50 of 256 KiB and 5 of
/// 4 MiB, about 32 MiB of text), and the 5,000-entry maximum of short clips.
/// `cargo test -p stash --release --lib health_bench_history_save -- --ignored --nocapture`
#[test]
#[ignore = "timing probe on the temp folder's disk; run with --release --nocapture"]
fn health_bench_history_save() {
    const LARGE_EVERY: u64 = 10;
    const HUGE_EVERY: u64 = 100;
    let filler = |seed: u64, bytes: usize| format!("{seed} ").repeat(bytes)[..bytes].to_owned();
    for (name, entries) in [("large-clips", 500u64), ("max-entries", 5000)] {
        let dir = tempfile::tempdir().unwrap();
        let mut history = History::new(entries as usize, 3_600_000);
        for id in 1..=entries {
            let bytes = match id {
                _ if name == "max-entries" => 200,
                _ if id % HUGE_EVERY == 0 => 4 * 1024 * 1024,
                _ if id % LARGE_EVERY == 0 => 256 * 1024,
                _ => 1024,
            };
            history.add(text(&filler(id, bytes)), String::new(), id, false);
        }
        let mut times = Vec::new();
        for _ in 0..4 {
            let started = std::time::Instant::now();
            save(dir.path(), &mut history, false).unwrap();
            times.push(format!("{:.1}", started.elapsed().as_secs_f64() * 1000.0));
        }
        let index = fs::metadata(dir.path().join("history.json")).unwrap().len();
        println!("stash-9 {name}: entries={entries} index_bytes={index} save_ms first,then unchanged={}", times.join(","));
    }
}
