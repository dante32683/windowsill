use super::*;
use crate::{ActionSet, CardInput, Config, Look, Reaction, Subject, place, sizes::CardSizes};
use std::time::Duration;
use windows::Win32::{
    System::{
        Ole::OleInitialize,
        WinRT::{CreateDispatcherQueueController, DQTAT_COM_NONE, DQTYPE_THREAD_CURRENT, DispatcherQueueOptions},
    },
    UI::Input::KeyboardAndMouse::{VK_ESCAPE, VK_RETURN},
};

#[test]
fn the_earliest_wake_ignores_none() {
    let now = Instant::now();
    let later = now + Duration::from_secs(1);
    assert_eq!(earliest(None, None), None);
    assert_eq!(earliest(Some(later), None), Some(later));
    assert_eq!(earliest(Some(later), Some(now)), Some(now));
}

// The tests below build real cards on a compositor (hidden, except the last test's two), so they need a desktop
// session. Their names start with `desktop_`, which `check.ps1 -NoDesktop` (the gate over SSH) skips; the desktop
// gate runs them.

fn log(_: &str) {}

fn queue() -> windows::System::DispatcherQueueController {
    // SAFETY: a dispatcher queue for this test's thread, which the card's compositor needs; the caller keeps it.
    unsafe {
        CreateDispatcherQueueController(DispatcherQueueOptions {
            dwSize: size_of::<DispatcherQueueOptions>() as u32,
            threadType: DQTYPE_THREAD_CURRENT,
            apartmentType: DQTAT_COM_NONE,
        })
        .expect("dispatcher queue")
    }
}

fn card(text: &str) -> Card<()> {
    let config = Config {
        reveal: None,
        look: Look::solid(),
        activates: false,
        full_screen: false,
        app_name: Some("Deck test"),
        sizes: CardSizes::default(),
        sized: Box::new(|_, _| {}),
        around_drag: Box::new(|_| {}),
        keep_device: None,
        input: Box::new(|_| {}),
        actions: ActionSet::NONE,
        log,
    };
    let subject = Subject { name: text.into(), ..Subject::default() };
    let text = text.to_owned();
    // OLE for this test's thread, as every host's card thread has (Peep's `main` calls OleInitialize before its first
    // card). Without it, two of the three desktop tests failed with 0x800401F0 "CoInitialize has not been called", a
    // different pair each run (a desktop PC, 2026-11-16): most likely a test passed only while another test's thread held
    // the process's multithreaded apartment, which a thread with no COM of its own joins.
    // SAFETY: initializes this thread only; a second call on it reports that it already is.
    let _ = unsafe { OleInitialize(None) };
    Card::open(config, place::free(place::Monitor::near(None)), subject, (), move |gfx| peep_viewer::open_text(gfx, &text))
        .expect("card")
}

/// Waits out every closing card's motion and runs the deck's turn.
fn settle(deck: &mut Deck<()>) -> Tick {
    if let Some(end) = deck.closed_by() {
        std::thread::sleep(end.saturating_duration_since(Instant::now()) + Duration::from_millis(20));
    }
    deck.tick()
}

struct Host {
    deck: Deck<()>,
    opens: usize,
    open_works: bool,
    /// What `open` answers for the current card (a host that sees to it itself answers `Handled`).
    current_opens: Option<Opened>,
    changes: usize,
    closes: usize,
    keeps: usize,
}

impl Host {
    fn new() -> Host {
        Host { deck: Deck::new(log), opens: 0, open_works: false, current_opens: None, changes: 0, closes: 0, keeps: 0 }
    }
    fn cards(&mut self) -> &mut Deck<()> {
        &mut self.deck
    }
}

impl DeckHost<()> for Host {
    fn deck(&mut self) -> &mut Deck<()> {
        self.cards()
    }
    fn open(&mut self, slot: Slot) -> Opened {
        self.opens += 1;
        match (slot, self.current_opens) {
            (Slot::Current, Some(opened)) => opened,
            _ if self.open_works => Opened::Yes,
            _ => Opened::Failed,
        }
    }
    fn context_menu(&mut self, _: Slot, _: (i32, i32)) -> Result<bool> {
        Ok(true)
    }
    fn more_menu(&mut self, _: Slot) -> Result<Option<Pick>> {
        Ok(None)
    }
    fn changed(&mut self) {
        self.changes += 1;
    }
    fn keep_current(&mut self) -> Result<Option<u64>> {
        self.keeps += 1;
        self.cards().keep_current(|_| Box::new(|_| {}))
    }
    fn close_current(&mut self) {
        self.closes += 1;
        self.cards().retire_current(None);
    }
}

#[test]
fn desktop_kept_cards_get_unique_ids_and_the_deck_owns_their_windows() {
    let _queue = queue();
    let mut deck = Deck::new(log);
    let first = card("first");
    let hwnd = first.hwnd();
    assert!(!deck.owns(hwnd));
    let a = deck.keep(first, |_| Box::new(|_| {})).unwrap();
    let b = deck.keep(card("second"), |_| Box::new(|_| {})).unwrap();
    assert_ne!(a, b);
    assert!(deck.owns(hwnd) && deck.has_kept() && !deck.is_empty());
    assert!(deck.card(a).is_some_and(Card::is_kept));
    assert_eq!(deck.last_kept_rect(), deck.card(b).map(Card::screen_rect));
    // A closed card's id is never handed out again.
    deck.close(b);
    let c = deck.keep(card("third"), |_| Box::new(|_| {})).unwrap();
    assert!(c > b);
}

#[test]
fn desktop_a_closed_card_plays_its_motion_then_goes() {
    let _queue = queue();
    let mut deck = Deck::new(log);
    let a = deck.keep(card("kept"), |_| Box::new(|_| {})).unwrap();
    deck.retire(card("current"), None);
    deck.close(a);
    assert!(!deck.has_kept() && !deck.is_empty(), "both are still closing");
    assert!(deck.card(a).is_none());
    // A closing card takes no keys or clicks (its input window is disabled and cloaked) but still draws its motion.
    for Closing { card, .. } in &deck.closing {
        assert!(crate::window::is_cloaked(card.hwnd()));
        assert!(!crate::window::is_enabled(card.hwnd()));
        assert!(!crate::window::is_cloaked(card.render));
    }
    let tick = settle(&mut deck);
    assert!(deck.is_empty());
    assert_eq!(tick, Tick::default());
}

/// A card shown the way a host shows its current one, so its close motion plays.
fn shown(text: &str) -> Card<()> {
    let mut card = card(text);
    card.show().expect("show");
    card
}

#[test]
fn desktop_the_current_card_is_kept_with_a_new_id() {
    let _queue = queue();
    let mut deck = Deck::new(log);
    assert_eq!(deck.keep_current(|_| Box::new(|_| {})).unwrap(), None);
    deck.set_current(card("current"));
    assert!(deck.has_current() && !deck.is_empty() && deck.at(Slot::Current).is_some());
    let id = deck.keep_current(|_| Box::new(|_| {})).unwrap().expect("kept");
    assert!(deck.current().is_none());
    assert!(deck.card(id).is_some_and(Card::is_kept));
    assert!(deck.at(Slot::Kept(id)).is_some());
    deck.drop_closing_current();
    assert!(deck.card(id).is_some(), "a kept card isn't a closing current one");
}

#[test]
fn desktop_a_retired_current_card_stays_on_screen_until_its_motion_ends() {
    let _queue = queue();
    let mut deck = Deck::new(log);
    // A card never shown just goes.
    deck.set_current(card("never shown"));
    deck.retire_current(None);
    assert!(!deck.current_on_screen() && deck.is_empty());
    // Two closes in a row each play to their own end.
    deck.set_current(shown("first"));
    deck.retire_current(None);
    deck.set_current(shown("second"));
    deck.retire_current(None);
    assert!(deck.current_on_screen() && !deck.has_current());
    assert_eq!(deck.closing.len(), 2);
    settle(&mut deck);
    assert!(!deck.current_on_screen() && deck.is_empty());
    // The idle release cuts a closing current card short and leaves a closing kept one.
    let a = deck.keep(card("kept"), |_| Box::new(|_| {})).unwrap();
    deck.close(a);
    deck.set_current(shown("third"));
    deck.retire_current(None);
    deck.drop_closing_current();
    assert!(!deck.current_on_screen());
    assert_eq!(deck.closing.len(), 1);
    settle(&mut deck);
    assert!(deck.is_empty());
}

#[test]
fn desktop_input_routes_close_open_and_the_menu() {
    let _queue = queue();
    let mut host = Host::new();
    let a = host.cards().keep(card("a"), |_| Box::new(|_| {})).unwrap();
    let b = host.cards().keep(card("b"), |_| Box::new(|_| {})).unwrap();
    let c = host.cards().keep(card("c"), |_| Box::new(|_| {})).unwrap();
    let (a, b, c) = (Slot::Kept(a), Slot::Kept(b), Slot::Kept(c));
    // Open that fails leaves the card up (with "Couldn't open"); one that works closes it.
    input(&mut host, a, CardInput::Key { vk: VK_RETURN.0, repeat: false, ctrl: false, shift: false });
    assert_eq!(host.opens, 1);
    assert!(host.cards().at(a).is_some());
    host.open_works = true;
    input(&mut host, a, CardInput::Key { vk: VK_RETURN.0, repeat: false, ctrl: false, shift: false });
    assert!(host.cards().at(a).is_none());
    // The right-click menu's answer closes its card; Alt+F4 closes the other; Esc closes the last.
    input(&mut host, b, CardInput::Menu(0, 0));
    assert!(host.cards().at(b).is_none());
    input(&mut host, c, CardInput::Key { vk: VK_ESCAPE.0, repeat: false, ctrl: false, shift: false });
    assert!(!host.cards().has_kept());
    assert_eq!(host.changes, 4);
    // Input for a card that is gone does nothing.
    input(&mut host, a, CardInput::Close);
    assert_eq!(host.opens, 2);
    assert_eq!(host.closes, 0, "no current card was closed");
    settle(host.cards());
    assert!(host.cards().is_empty());
}

#[test]
fn desktop_current_input_reaches_the_host() {
    let _queue = queue();
    let mut host = Host::new();
    let current = Slot::Current;
    // A current card that isn't shown yet takes no pointer input and no offered keys.
    host.cards().set_current(card("unshown"));
    assert!(!offer_key(&mut host, Key::new(VK_ESCAPE.0, false, false)));
    assert!(!offer_char(&mut host, 'a'));
    input(&mut host, current, CardInput::Menu(0, 0));
    assert!(host.cards().has_current(), "the menu never showed, so nothing closed it");
    // Close goes to the host's close either way.
    input(&mut host, current, CardInput::Close);
    assert_eq!(host.closes, 1);
    assert!(!host.cards().has_current());
    // Open the host saw to leaves the card to the host; Keep on top is the host's keep.
    host.cards().set_current(shown("shown"));
    host.current_opens = Some(Opened::Handled);
    input(&mut host, current, CardInput::Key { vk: VK_RETURN.0, repeat: false, ctrl: false, shift: false });
    assert_eq!(host.opens, 1);
    assert!(host.cards().has_current() && host.closes == 1);
    // Esc closes the current card the host's way.
    input(&mut host, current, CardInput::Key { vk: VK_ESCAPE.0, repeat: false, ctrl: false, shift: false });
    assert_eq!(host.closes, 2);
    assert!(!host.cards().has_current());
    // An offered key the card has no use for is the host's.
    host.cards().set_current(shown("offered"));
    assert!(!offer_key(&mut host, Key::new(VK_RETURN.0, false, false)));
    route::react(&mut host, current, Reaction::Action(Action::KeepOnTop)).unwrap();
    assert_eq!(host.keeps, 1);
    assert!(!host.cards().has_current() && host.cards().has_kept());
    host.cards().clear();
}

/// The input window at `at` (screen pixels), as the pointer finds it.
fn input_at(at: (i32, i32)) -> HWND {
    // SAFETY: a plain hit-test query.
    unsafe { windows::Win32::UI::WindowsAndMessaging::WindowFromPoint(windows::Win32::Foundation::POINT { x: at.0, y: at.1 }) }
}

/// Runs the cards' turns for `ms`, dispatching this thread's messages, so open motions end and windows settle.
fn run_for(cards: &mut [&mut Card<()>], ms: u64) {
    use windows::Win32::UI::WindowsAndMessaging::{DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, TranslateMessage};
    // clock: a fixed-length run, not a wait.
    let end = Instant::now() + Duration::from_millis(ms);
    while Instant::now() < end {
        let mut msg = MSG::default();
        // SAFETY: a plain message pump on the test's own thread.
        unsafe {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        for card in cards.iter_mut() {
            card.tick().expect("card turn");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// How long a shown card's open motion takes to settle, with room to spare (the motions run a few hundred ms).
const SETTLE_MS: u64 = 900;

// A card opened over a kept one takes the clicks where it is drawn, even when the kept card was raised after the new
// card's windows were made (a host creates its card a turn before showing it; `window::raise`). Both test cards are
// centered on the same monitor, so the new one covers the kept one exactly.
#[test]
fn desktop_a_card_shown_over_a_kept_one_takes_its_clicks() {
    use windows::Win32::UI::WindowsAndMessaging::{HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetWindowPos};
    let _queue = queue();
    let mut kept = card("kept");
    kept.show().unwrap();
    run_for(&mut [&mut kept], SETTLE_MS);
    let mut deck = Deck::new(log);
    let id = deck.keep(kept, |_| Box::new(|_| {})).unwrap();
    let mut fresh = card("new");
    // The kept card is raised between the new card's creation and its show.
    let kept_input = deck.card(id).unwrap().hwnd();
    // SAFETY: the test's own window; only its z-order changes.
    unsafe { SetWindowPos(kept_input, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE) }.unwrap();
    fresh.show().unwrap();
    run_for(&mut [&mut fresh, deck.card_mut(id).unwrap()], SETTLE_MS);
    let (a, b) = (fresh.screen_rect(), deck.card(id).unwrap().screen_rect());
    let (left, right, top) = (a.left.max(b.left), a.right.min(b.right), a.top.max(b.top));
    assert!(left < right && top < a.bottom.min(b.bottom), "the cards overlap: {a:?} and {b:?}");
    // On the title row, where the new card's Keep on top sits over the kept card's own buttons.
    let title_row = ((left + right) / 2, top + 10);
    assert_eq!(input_at(title_row), fresh.hwnd(), "the new card, drawn on top, takes the click");
}
