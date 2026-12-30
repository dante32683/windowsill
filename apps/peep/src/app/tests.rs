use super::{card_actions::Reselect, selection::pick, *};
use crate::explorer::Selection;

#[test]
fn external_session_returns_only_to_its_explicit_source() {
    let source = HWND(123usize as *mut _);
    let mut session = Session {
        view: None,
        return_to: Some(source),
        items: vec![PathBuf::from(r"C:\test.txt")],
        names: BTreeMap::new(),
        index: 0,
        subject_lost: false,
        reselect: None,
        thumbs: None,
    };
    assert_eq!(session.return_window(), Some(source));
    session.return_to = None;
    assert_eq!(session.return_window(), None);
}

#[test]
fn failed_and_empty_selections_replay_space_once() {
    for selection in [Err(windows::core::Error::empty()), Ok(Selection::default())] {
        let mut replays = 0;
        assert!(selection_for_preview(selection, || replays += 1).is_none());
        assert_eq!(replays, 1);
    }
    let selected = Selection { items: vec![PathBuf::from("a")], focused: None, ..Selection::default() };
    assert!(selection_for_preview(Ok(selected), || panic!("selected file owns Space")).is_some());
}

#[test]
fn several_selected_files_start_at_the_focused_one() {
    let items = vec![PathBuf::from("a"), PathBuf::from("b"), PathBuf::from("c")];
    let (got, index) =
        pick(Selection { items: items.clone(), focused: Some(PathBuf::from("b")), ..Selection::default() }).unwrap();
    assert_eq!((got.items, index), (items.clone(), 1));
    let (_, index) = pick(Selection { items, focused: Some(PathBuf::from("zzz")), ..Selection::default() }).unwrap();
    assert_eq!(index, 0);
    assert!(pick(Selection::default()).is_none());
}

#[test]
fn shell_names_follow_the_selection_but_files_and_drag_paths_stay_real() {
    let file = PathBuf::from(r"C:\$Recycle.Bin\user\$R123.txt");
    let folder = PathBuf::from(r"C:\$Recycle.Bin\user\$R456");
    let (selection, index) = pick(Selection {
        items: vec![file.clone(), folder.clone()],
        focused: Some(file.clone()),
        names: BTreeMap::from([(file.clone(), "Original.txt".into()), (folder.clone(), "Original folder".into())]),
    })
    .unwrap();
    let mut session = Session {
        view: None,
        return_to: None,
        items: selection.items,
        names: selection.names,
        index,
        subject_lost: false,
        reselect: None,
        thumbs: None,
    };
    let subject = session.subject();
    assert_eq!(subject.name, "Original.txt");
    assert_eq!(subject.file.as_ref(), Some(&file));
    assert!(matches!(subject.drag, Some(preview_card::drag::DragOut::File(path)) if path == file));
    assert_eq!(subject.counter, "1 of 2");
    session.index = 1;
    assert_eq!(session.subject().name, "Original folder");
    assert_eq!(session.current(), folder);
    session.names.clear();
    assert_eq!(session.subject().name, "$R456");
}

#[test]
fn an_empty_selection_keeps_a_lost_file_but_closes_otherwise() {
    let dir = std::env::temp_dir().join(format!("peep-empty-selection-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("previewed.txt");
    std::fs::write(&file, "x").unwrap();
    let session = |items: Vec<PathBuf>| Session {
        view: None,
        return_to: None,
        items,
        names: BTreeMap::new(),
        index: 0,
        subject_lost: false,
        reselect: None,
        thumbs: None,
    };

    // A click on empty space: the file is still there, so the preview closes (in a dialog too).
    assert!(!session(vec![file.clone()]).keeps_preview_without_selection(false));
    assert!(!session(vec![file.clone()]).keeps_preview_without_selection(true));

    // The file was deleted: the card keeps it, and the refresh when the file comes back doesn't close it either.
    std::fs::remove_file(&file).unwrap();
    let mut lost = session(vec![file.clone()]);
    assert!(lost.keeps_preview_without_selection(false));
    std::fs::write(&file, "back").unwrap();
    assert!(lost.keeps_preview_without_selection(false));
    // A dialog's empty selection always closes.
    assert!(!lost.keeps_preview_without_selection(true));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn an_empty_selection_after_the_cards_own_write_keeps_the_card_until_it_is_selected_again() {
    let dir = std::env::temp_dir().join(format!("peep-own-write-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("rotated.png");
    std::fs::write(&file, "x").unwrap();
    let session = |reselect: Option<Reselect>| Session {
        view: None,
        return_to: None,
        items: vec![file.clone()],
        names: BTreeMap::new(),
        index: 0,
        subject_lost: false,
        reselect,
        thumbs: None,
    };
    let pending = |deadline| Some(Reselect { file: file.clone(), deadline });

    // The file still exists, but Explorer dropped it because the card replaced it: the card stays, repeatedly.
    // clock: a far deadline the test never reaches, not a wait.
    let mut written = session(pending(Instant::now() + Duration::from_secs(60)));
    assert!(written.keeps_preview_without_selection(false));
    assert!(written.keeps_preview_without_selection(false));
    // A dialog's list owns the card's lifetime whatever the card wrote.
    assert!(!written.keeps_preview_without_selection(true));

    // Explorer never took the selection back within the patience: the empty selection closes it as before.
    assert!(!session(pending(Instant::now() - Duration::from_secs(1))).keeps_preview_without_selection(false));
    // No own write: a click on empty space still closes it.
    assert!(!session(None).keeps_preview_without_selection(false));

    // The file was deleted after the write: the notice stays through the empty selection as well.
    std::fs::remove_file(&file).unwrap();
    let mut deleted = session(pending(Instant::now() - Duration::from_secs(1)));
    assert!(deleted.keeps_preview_without_selection(false));
    std::fs::remove_dir_all(&dir).unwrap();
}
