use super::*;

#[test]
fn the_key_map_is_peeps_present_card_keys() {
    let plain = |vk: VIRTUAL_KEY| key_step(vk.0, false, false);
    assert_eq!(plain(VK_ESCAPE), Some(KeyStep::Escape));
    assert_eq!(plain(VK_I), Some(KeyStep::Info));
    assert_eq!(plain(VK_RETURN), Some(KeyStep::Open));
    assert_eq!(plain(VK_F), Some(KeyStep::Full));
    assert_eq!(plain(VK_PRIOR), Some(KeyStep::Nav(NavKey::PageUp)));
    assert_eq!(plain(VK_NEXT), Some(KeyStep::Nav(NavKey::PageDown)));
    assert_eq!(plain(VK_HOME), Some(KeyStep::Nav(NavKey::Home)));
    assert_eq!(plain(VK_END), Some(KeyStep::Nav(NavKey::End)));
    assert_eq!(plain(VK_K), Some(KeyStep::Nav(NavKey::PlayPause)));
    assert_eq!(plain(VK_J), Some(KeyStep::Nav(NavKey::SeekBackward)));
    assert_eq!(plain(VK_L), Some(KeyStep::Nav(NavKey::SeekForward)));
    assert_eq!(plain(VK_M), Some(KeyStep::Nav(NavKey::ToggleMute)));
    assert_eq!(plain(VK_A), None);
    // The zoom keys need Ctrl; Ctrl+F and Ctrl+I are the content's (find), not full screen or File info.
    assert_eq!(plain(VK_OEM_PLUS), None);
    assert_eq!(key_step(VK_OEM_PLUS.0, true, false), Some(KeyStep::Nav(NavKey::ZoomIn)));
    assert_eq!(key_step(VK_0.0, true, true), Some(KeyStep::Nav(NavKey::ZoomFit)));
    assert_eq!(key_step(VK_F.0, true, false), None);
    assert_eq!(key_step(VK_I.0, true, false), None);
    // Ctrl+C asks the host to copy (Glimpse's card after a Save had no Ctrl+C at all); a held one copies once.
    assert_eq!(key_step(VK_C.0, true, false), Some(KeyStep::Copy));
    assert_eq!(key_step(VK_C.0, true, true), None);
    assert_eq!(plain(VK_C), None);
}

#[test]
fn held_keys_repeat_only_scrolling_seeking_and_zoom() {
    for vk in [VK_ESCAPE, VK_I, VK_RETURN, VK_F, VK_K, VK_M] {
        assert_eq!(key_step(vk.0, false, true), None, "{vk:?}");
    }
    for vk in [VK_PRIOR, VK_NEXT, VK_HOME, VK_END, VK_J, VK_L] {
        assert!(key_step(vk.0, false, true).is_some(), "{vk:?}");
    }
}

#[test]
fn the_reaction_table_for_both_slots() {
    let kept = Slot::Kept(7);
    for takes_keyboard in [false, true] {
        for slot in [Slot::Current, kept] {
            let step = |reaction| step(reaction, slot, takes_keyboard);
            assert_eq!(step(Reaction::None), Step::Nothing);
            assert_eq!(step(Reaction::Open), Step::Open);
            assert_eq!(step(Reaction::Action(Action::Close)), Step::Close);
            assert_eq!(step(Reaction::Action(Action::More)), Step::More);
            for action in [Action::Rotate, Action::CopyText] {
                assert_eq!(step(Reaction::Action(action)), Step::Perform(action));
            }
        }
        // A kept card's Keep on top button is Close by now, so a stray press does nothing; Markup and Trim work on it.
        assert_eq!(step(Reaction::Action(Action::KeepOnTop), kept, takes_keyboard), Step::Nothing);
        assert_eq!(step(Reaction::Action(Action::Markup), kept, takes_keyboard), Step::Perform(Action::Markup));
        assert_eq!(step(Reaction::Action(Action::Trim), kept, takes_keyboard), Step::Perform(Action::Trim));
        // The current card is kept first for Markup, always.
        assert_eq!(step(Reaction::Action(Action::KeepOnTop), Slot::Current, takes_keyboard), Step::KeepOnTop);
        assert_eq!(step(Reaction::Action(Action::Markup), Slot::Current, takes_keyboard), Step::KeepThen(Action::Markup));
    }
    // Trim keeps the current card first only when it takes the keyboard (Peep outside a file dialog).
    assert_eq!(step(Reaction::Action(Action::Trim), Slot::Current, true), Step::KeepThen(Action::Trim));
    assert_eq!(step(Reaction::Action(Action::Trim), Slot::Current, false), Step::Perform(Action::Trim));
}

#[test]
fn typed_units_join_surrogate_pairs() {
    let mut pending = None;
    assert_eq!(join_surrogate(&mut pending, u16::from(b'a')), Some('a'));
    // U+1F600 is D83D DE00.
    assert_eq!(join_surrogate(&mut pending, 0xD83D), None);
    assert_eq!(join_surrogate(&mut pending, 0xDE00), Some('\u{1F600}'));
    assert_eq!(pending, None);
    // A lone low half is dropped; a high half followed by a plain character gives way to it.
    assert_eq!(join_surrogate(&mut pending, 0xDE00), None);
    assert_eq!(join_surrogate(&mut pending, 0xD83D), None);
    assert_eq!(join_surrogate(&mut pending, u16::from(b'b')), Some('b'));
    assert_eq!(pending, None);
}
