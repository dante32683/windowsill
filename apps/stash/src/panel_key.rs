//! Typed keys that arrive from the keyboard hook instead of the panel's window (the panel never takes focus), turned
//! into the same `Input`s the window procedure makes from `WM_KEYDOWN` and `WM_CHAR`.

use crate::{app::Input, hook};
use std::ops::Range;
use windows::Win32::{
    Foundation::HWND,
    UI::{
        Input::KeyboardAndMouse::{GetKeyboardLayout, ToUnicodeEx, VK_CAPITAL, VK_CONTROL, VK_SHIFT},
        WindowsAndMessaging::GetWindowThreadProcessId,
    },
};

/// Unicode UTF-16 high/low surrogate code-unit ranges.
const HIGH_SURROGATES: Range<u16> = 0xD800..0xDC00;
const LOW_SURROGATES: Range<u16> = 0xDC00..0xE000;
/// The virtual key `SendInput` gives a key sent as a Unicode character (`KEYEVENTF_UNICODE`); the character is in the
/// scan code field.
const VK_PACKET: u16 = 0xE7;
/// `ToUnicodeEx` flag (Windows 10 1607 and later): don't change the keyboard's dead-key state, which would corrupt the
/// next key the target receives.
const TO_UNICODE_KEEP_DEAD_KEY_STATE: u32 = 0x4;
/// Bits of a `GetKeyboardState`-style array entry: set while the key is held, and set while Caps Lock is on.
const KEY_STATE_DOWN: u8 = 0x80;
const KEY_STATE_TOGGLED: u8 = 0x01;
/// Room for the longest string one key can produce (a ligature or a surrogate pair is far shorter).
const CHARS_PER_KEY: usize = 8;

/// One key from the hook: what the message carried.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PanelKey {
    pub vk: u16,
    pub scan: u16,
    pub ctrl: bool,
    pub shift: bool,
    pub caps: bool,
}

impl PanelKey {
    /// From the message's `wparam` and `lparam` (see `hook::KEY_*`).
    pub fn from_message(wparam: usize, lparam: isize) -> Self {
        Self {
            vk: wparam as u16,
            scan: (lparam & 0xFFFF) as u16,
            ctrl: lparam & hook::KEY_CTRL != 0,
            shift: lparam & hook::KEY_SHIFT != 0,
            caps: lparam & hook::KEY_CAPS != 0,
        }
    }
}

/// Joins UTF-16 units that arrive one at a time (a `VK_PACKET` surrogate pair) into characters.
#[derive(Default)]
pub struct Surrogates {
    high: u16,
}

impl Surrogates {
    /// The character `unit` completes, if it completes one. A lone surrogate yields nothing.
    pub fn push(&mut self, unit: u16) -> Option<char> {
        if HIGH_SURROGATES.contains(&unit) {
            self.high = unit;
            return None;
        }
        let high = std::mem::take(&mut self.high);
        let units: &[u16] = if LOW_SURROGATES.contains(&unit) && high != 0 { &[high, unit] } else { &[unit] };
        String::from_utf16(units).ok().and_then(|s| s.chars().next())
    }
}

/// The inputs the panel gets for `key`: a `Key`, then a `Char` for a key that types text. `translate` turns the key
/// into its UTF-16 text under the target's keyboard layout; it isn't called for a Ctrl chord or a `VK_PACKET`, which
/// carries its character already.
pub fn inputs(key: PanelKey, joiner: &mut Surrogates, translate: impl FnOnce(PanelKey) -> Vec<u16>) -> Vec<Input> {
    if key.vk == hook::CLOSES_PANEL {
        return vec![Input::Deactivated];
    }
    if key.vk == VK_PACKET {
        return joiner.push(key.scan).filter(|c| !c.is_control()).map(Input::Char).into_iter().collect();
    }
    let mut out = vec![Input::Key { vk: key.vk, ctrl: key.ctrl, shift: key.shift }];
    if !key.ctrl {
        // A dead key gives no text (plain keys only), and a control character is a key press, not text.
        let mut chars = String::from_utf16_lossy(&translate(key)).chars().filter(|c| !c.is_control()).map(Input::Char).collect();
        out.append(&mut chars);
    }
    out
}

/// The text `key` types in the keyboard layout of `target`'s thread (the layout the user is typing in), without
/// disturbing dead-key state.
pub fn translate(key: PanelKey, target: HWND) -> Vec<u16> {
    let mut state = [0u8; 256];
    if key.shift {
        state[usize::from(VK_SHIFT.0)] = KEY_STATE_DOWN;
    }
    if key.ctrl {
        state[usize::from(VK_CONTROL.0)] = KEY_STATE_DOWN;
    }
    if key.caps {
        state[usize::from(VK_CAPITAL.0)] = KEY_STATE_TOGGLED;
    }
    let mut buffer = [0u16; CHARS_PER_KEY];
    // SAFETY: both calls only read their arguments and write `buffer`, which is as long as the length passed.
    let count = unsafe {
        let layout = GetKeyboardLayout(GetWindowThreadProcessId(target, None));
        ToUnicodeEx(u32::from(key.vk), u32::from(key.scan), &state, &mut buffer, TO_UNICODE_KEEP_DEAD_KEY_STATE, Some(layout))
    };
    // Zero is no text and a negative count is a dead key; neither types anything.
    buffer[..usize::try_from(count).unwrap_or(0).min(CHARS_PER_KEY)].to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;

    const VK_A: u16 = 0x41;
    const VK_RETURN: u16 = 0x0D;

    fn key(vk: u16) -> PanelKey {
        PanelKey { vk, scan: 0x1E, ctrl: false, shift: false, caps: false }
    }

    fn typed(text: &str) -> impl FnOnce(PanelKey) -> Vec<u16> {
        let units: Vec<u16> = text.encode_utf16().collect();
        move |_| units
    }

    #[test]
    fn a_letter_is_a_key_and_its_character() {
        let got = inputs(key(VK_A), &mut Surrogates::default(), typed("a"));
        assert_eq!(got, vec![Input::Key { vk: VK_A, ctrl: false, shift: false }, Input::Char('a')]);
    }

    #[test]
    fn enter_and_other_control_keys_give_no_character() {
        let got = inputs(key(VK_RETURN), &mut Surrogates::default(), typed("\r"));
        assert_eq!(got, vec![Input::Key { vk: VK_RETURN, ctrl: false, shift: false }]);
    }

    #[test]
    fn a_ctrl_chord_is_only_a_key_and_is_never_translated() {
        let ctrl = PanelKey { ctrl: true, ..key(VK_A) };
        let got = inputs(ctrl, &mut Surrogates::default(), |_| panic!("translated a Ctrl chord"));
        assert_eq!(got, vec![Input::Key { vk: VK_A, ctrl: true, shift: false }]);
    }

    #[test]
    fn a_dead_key_types_nothing_but_is_still_a_key() {
        let got = inputs(key(0xDE), &mut Surrogates::default(), typed(""));
        assert_eq!(got, vec![Input::Key { vk: 0xDE, ctrl: false, shift: false }]);
    }

    #[test]
    fn alt_closes_the_panel() {
        let got = inputs(key(hook::CLOSES_PANEL), &mut Surrogates::default(), typed(""));
        assert_eq!(got, vec![Input::Deactivated]);
    }

    #[test]
    fn a_packet_key_carries_its_character_in_the_scan_code() {
        let packet = PanelKey { scan: u16::from(b'e'), ..key(VK_PACKET) };
        let got = inputs(packet, &mut Surrogates::default(), |_| panic!("translated a packet"));
        assert_eq!(got, vec![Input::Char('e')]);
    }

    #[test]
    fn packet_keys_join_a_surrogate_pair_into_one_character() {
        let mut joiner = Surrogates::default();
        let (high, low) = ('😀'.encode_utf16(&mut [0; 2])[0], '😀'.encode_utf16(&mut [0; 2])[1]);
        let first = inputs(PanelKey { scan: high, ..key(VK_PACKET) }, &mut joiner, |_| unreachable!());
        let second = inputs(PanelKey { scan: low, ..key(VK_PACKET) }, &mut joiner, |_| unreachable!());
        assert!(first.is_empty());
        assert_eq!(second, vec![Input::Char('😀')]);
    }

    #[test]
    fn a_lone_low_surrogate_is_dropped() {
        assert_eq!(Surrogates::default().push(0xDC00), None);
    }

    #[test]
    fn the_message_carries_the_modifier_bits() {
        let lparam = 0x1E | hook::KEY_CTRL | hook::KEY_CAPS;
        let key = PanelKey::from_message(0x41, lparam);
        assert_eq!(key, PanelKey { vk: 0x41, scan: 0x1E, ctrl: true, shift: false, caps: true });
    }
}
