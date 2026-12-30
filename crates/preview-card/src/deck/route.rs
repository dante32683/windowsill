//! What a card's input means, for every host: the buttons, the "⋯" and right-click menus, the keys, and Open, on the
//! current card and the kept ones alike (`Slot`). The host's own meanings come in through `DeckHost`.

use super::{Deck, DeckHost, Opened, Slot, edit};
use crate::{Action, CardInput, Reaction, zoom_key};
use peep_viewer::{Key, NavKey};
use windows::{Win32::UI::Input::KeyboardAndMouse::*, core::Result};

/// What a card says when the host couldn't open its file.
const OPEN_FAILED: &str = "Couldn't open";

/// Input from a card's windows. Close and Alt+F4 close it; a right-click shows its menu; keys go to its strip, find
/// box, or editor first, then the host (`DeckHost::key`), then Esc closes it, Enter opens its file, F fills the
/// screen, and the zoom and navigation keys reach its content; pointer input is the card's, and what it asks for
/// (`Reaction`) is done here. A current card that isn't shown yet ignores pointer input.
pub fn input<T>(host: &mut impl DeckHost<T>, slot: Slot, input: CardInput) {
    let log = host.deck().log;
    if let Err(error) = route(host, slot, input) {
        log(&format!("{}: {error}", who(slot)));
    }
    host.changed();
}

/// Offers a key to a current card that never has the keyboard (Scout, Stash) before the host's own meaning: its find
/// box and trim mode take keys while open (`Card::handle_key`), then Ctrl with a zoom key zooms. True when the card
/// used it; a failure drops the card (`DeckHost::current_failed`) and counts as used.
pub fn offer_key<T>(host: &mut impl DeckHost<T>, key: Key) -> bool {
    let Some(card) = host.deck().current_mut().filter(|card| card.shown) else { return false };
    let used = card.handle_key(key).and_then(|used| match zoom_key(key.vk).filter(|_| key.ctrl && !used) {
        Some(zoom) => card.key(zoom).map(|()| true),
        None => Ok(used),
    });
    settle_offer(host, used)
}

/// Offers a typed character to such a current card's find box. True when it took it (or failed, as `offer_key`).
pub fn offer_char<T>(host: &mut impl DeckHost<T>, ch: char) -> bool {
    let Some(card) = host.deck().current_mut().filter(|card| card.shown) else { return false };
    let used = card.type_char(ch);
    settle_offer(host, used)
}

fn settle_offer<T>(host: &mut impl DeckHost<T>, used: Result<bool>) -> bool {
    match used {
        Ok(true) => {
            host.changed();
            true
        }
        Ok(false) => false,
        Err(error) => {
            fail(host, Slot::Current, &error);
            true
        }
    }
}

/// The log's name for a slot's card.
pub(super) fn who(slot: Slot) -> &'static str {
    match slot {
        Slot::Current => "card",
        Slot::Kept(_) => "kept card",
    }
}

/// A card whose input failed is dropped: a kept card with only a log line, the current card with the host's notice.
fn fail<T>(host: &mut impl DeckHost<T>, slot: Slot, error: &windows::core::Error) {
    let log = host.deck().log;
    log(&format!("{} input failed: {error}", who(slot)));
    match slot {
        Slot::Current => {
            host.deck().drop_current();
            host.current_failed();
        }
        Slot::Kept(id) => host.deck().forget(id),
    }
}

/// Closes the card as its Close button does.
fn close<T>(host: &mut impl DeckHost<T>, slot: Slot) {
    match slot {
        Slot::Current => host.close_current(),
        Slot::Kept(id) => host.deck().close(id),
    }
}

/// The card is there and takes pointer input: a current card only once it is shown (kept cards always are).
fn takes_pointer<T>(deck: &Deck<T>, slot: Slot) -> bool {
    deck.at(slot).is_some_and(|card| slot != Slot::Current || card.shown)
}

fn route<T>(host: &mut impl DeckHost<T>, slot: Slot, input: CardInput) -> Result<()> {
    match input {
        CardInput::Close => close(host, slot),
        CardInput::Menu(x, y) => {
            if takes_pointer(host.deck(), slot) && host.context_menu(slot, (x, y))? {
                close(host, slot);
            }
        }
        CardInput::Key { vk, repeat, ctrl, shift } => key(host, slot, Key { vk, ctrl, shift, repeat })?,
        CardInput::Char(unit) => {
            let deck = host.deck();
            if let Some(ch) = join_surrogate(&mut deck.surrogate, unit)
                && let Some(card) = deck.at_mut(slot)
            {
                card.type_char(ch)?;
            }
        }
        input => {
            if !takes_pointer(host.deck(), slot) {
                return Ok(());
            }
            let Some(card) = host.deck().at_mut(slot) else { return Ok(()) };
            match card.input(input) {
                Ok(reaction) => react(host, slot, reaction)?,
                Err(error) => fail(host, slot, &error),
            }
        }
    }
    Ok(())
}

/// What a card's reaction means.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    Nothing,
    Open,
    Close,
    KeepOnTop,
    More,
    /// Keep the current card on top, then do the action on the kept card (Markup always; Trim on a card that takes
    /// the keyboard, so stepping and Esc leave it alone and its keys reach it).
    KeepThen(Action),
    /// The card's own default for the action (`Card::perform`; Markup through `edit`): Rotate, Trim, Copy text.
    Perform(Action),
}

/// `takes_keyboard` is `Card::activates`: Peep's card outside a file dialog. A file dialog's card, and Scout's and
/// Stash's, trim in place by pointer. Keep on top on a card that is already kept does nothing (its button is Close).
fn step(reaction: Reaction, slot: Slot, takes_keyboard: bool) -> Step {
    let current = slot == Slot::Current;
    match reaction {
        Reaction::None => Step::Nothing,
        Reaction::Open => Step::Open,
        Reaction::Action(Action::Close) => Step::Close,
        Reaction::Action(Action::KeepOnTop) if current => Step::KeepOnTop,
        Reaction::Action(Action::KeepOnTop) => Step::Nothing,
        Reaction::Action(Action::More) => Step::More,
        Reaction::Action(Action::Markup) if current => Step::KeepThen(Action::Markup),
        Reaction::Action(Action::Trim) if current && takes_keyboard => Step::KeepThen(Action::Trim),
        Reaction::Action(action) => Step::Perform(action),
    }
}

pub(super) fn react<T>(host: &mut impl DeckHost<T>, slot: Slot, reaction: Reaction) -> Result<()> {
    let log = host.deck().log;
    let takes_keyboard = host.deck().at(slot).is_some_and(|card| card.activates);
    match step(reaction, slot, takes_keyboard) {
        Step::Nothing => {}
        Step::Open => match host.open(slot) {
            Opened::Yes => close(host, slot),
            Opened::Failed => {
                if let Some(card) = host.deck().at_mut(slot) {
                    card.set_notice(OPEN_FAILED)?;
                }
            }
            Opened::NoFile | Opened::Handled => {}
        },
        Step::Close => close(host, slot),
        Step::KeepOnTop => {
            host.keep_current()?;
        }
        Step::More => {
            if let Some(pick) = host.more_menu(slot)?
                && let Some(card) = host.deck().at_mut(slot)
            {
                match card.pick(pick) {
                    // A button the card's width moved into the menu: as a press on it.
                    Ok(reaction) => return react(host, slot, reaction),
                    Err(error) => log(&format!("card: {}: {error}", pick.label())),
                }
            }
        }
        Step::KeepThen(action) => {
            if let Some(id) = host.keep_current()? {
                perform(host, Slot::Kept(id), action);
            }
        }
        Step::Perform(action) => perform(host, slot, action),
    }
    Ok(())
}

/// The card's own default for `action`, its failure logged (the card says what went wrong in its title row).
fn perform<T>(host: &mut impl DeckHost<T>, slot: Slot, action: Action) {
    let log = host.deck().log;
    let done = match (action, slot) {
        (Action::Markup, Slot::Kept(id)) => edit(host, id),
        _ => host.deck().at_mut(slot).map_or(Ok(()), |card| card.perform(action)),
    };
    if let Err(error) = done {
        log(&format!("card: {}: {error}", action.label()));
    }
}

/// What a key means on a card once its strip, find box, editor, and host have passed on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeyStep {
    /// Close the card (a running conversion and File info took Esc before the host saw it).
    Escape,
    Info,
    Open,
    Full,
    Copy,
    Nav(NavKey),
}

/// The shared key map (Peep's present-card keys): Esc, I for File info, Enter, F, Ctrl+C, Ctrl with the zoom keys,
/// PageUp, PageDown, Home, End, and K, J, L, M for media. Held keys repeat only scrolling, seeking, and zoom.
fn key_step(vk: u16, ctrl: bool, repeat: bool) -> Option<KeyStep> {
    let step = match vk {
        k if k == VK_ESCAPE.0 && !repeat => KeyStep::Escape,
        k if k == VK_I.0 && !repeat && !ctrl => KeyStep::Info,
        k if k == VK_RETURN.0 && !repeat => KeyStep::Open,
        k if k == VK_F.0 && !repeat && !ctrl => KeyStep::Full,
        k if k == VK_C.0 && !repeat && ctrl => KeyStep::Copy,
        k if ctrl && zoom_key(k).is_some() => KeyStep::Nav(zoom_key(k)?),
        k if k == VK_PRIOR.0 => KeyStep::Nav(NavKey::PageUp),
        k if k == VK_NEXT.0 => KeyStep::Nav(NavKey::PageDown),
        k if k == VK_END.0 => KeyStep::Nav(NavKey::End),
        k if k == VK_HOME.0 => KeyStep::Nav(NavKey::Home),
        k if k == VK_K.0 && !repeat => KeyStep::Nav(NavKey::PlayPause),
        k if k == VK_J.0 => KeyStep::Nav(NavKey::SeekBackward),
        k if k == VK_L.0 => KeyStep::Nav(NavKey::SeekForward),
        k if k == VK_M.0 && !repeat => KeyStep::Nav(NavKey::ToggleMute),
        _ => return None,
    };
    Some(step)
}

fn key<T>(host: &mut impl DeckHost<T>, slot: Slot, pressed: Key) -> Result<()> {
    let Key { vk, repeat, .. } = pressed;
    let Some(card) = host.deck().at_mut(slot) else { return Ok(()) };
    if !repeat && let Some(reaction) = card.strip_key(vk, pressed.ctrl, pressed.shift)? {
        return react(host, slot, reaction);
    }
    // The editor takes every key while it is on (`handle_key`), so Esc and Enter are the edit's, not the card's.
    if card.handle_key(pressed)? || card.is_editing() {
        return Ok(());
    }
    // Esc stops a conversion, then closes File info, before the host or the map sees it.
    let escape = vk == VK_ESCAPE.0 && !repeat;
    if escape && card.cancel_work() {
        return Ok(());
    }
    if escape && card.info_open() && !pressed.ctrl {
        return card.toggle_info();
    }
    if host.key(slot, pressed)? {
        return Ok(());
    }
    let Some(card) = host.deck().at_mut(slot) else { return Ok(()) };
    match key_step(vk, pressed.ctrl, repeat) {
        None => {}
        Some(KeyStep::Escape) => close(host, slot),
        Some(KeyStep::Info) => card.toggle_info()?,
        Some(KeyStep::Open) => react(host, slot, Reaction::Open)?,
        Some(KeyStep::Full) => card.toggle_full()?,
        Some(KeyStep::Copy) => host.copy(slot)?,
        Some(KeyStep::Nav(nav)) => card.key(nav)?,
    }
    Ok(())
}

/// WM_CHAR delivers UTF-16 units: a high surrogate waits in `pending` for its low half, and a lone half is dropped.
fn join_surrogate(pending: &mut Option<u16>, unit: u16) -> Option<char> {
    const HIGH: std::ops::Range<u16> = 0xD800..0xDC00;
    const LOW: std::ops::Range<u16> = 0xDC00..0xE000;
    match (pending.take(), unit) {
        (Some(high), low) if LOW.contains(&low) => char::decode_utf16([high, low]).next()?.ok(),
        (_, high) if HIGH.contains(&high) => {
            *pending = Some(high);
            None
        }
        // A lone low surrogate is not a character (`from_u32` refuses it).
        (_, unit) => char::from_u32(u32::from(unit)),
    }
}

#[cfg(test)]
mod tests;
