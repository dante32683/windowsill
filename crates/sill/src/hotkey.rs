//! A global key or chord the user can set in an app's settings file: `"Ctrl+Alt+Space"`, `"Win+Shift+S"`, `"F20"`, or
//! `"none"` for no key. Parsing, the canonical spelling, and matching live here so every app reads keys the same way;
//! each app decides how to catch its chord (the low-level hook through [`Chord::matches`], or [`register`]).
//!
//! Spelling: modifiers `Ctrl`, `Alt`, `Shift`, and `Win`, in any order and any case, then one key, joined by `+`.
//! Keys are letters, digits, `F1` to `F24`, `Space`, `Enter`, `Tab`, `Esc`, `Backspace`, `Insert`, `Delete`, `Home`,
//! `End`, `PageUp`, `PageDown`, the arrows, `PrintScreen`, and the punctuation keys by their US names
//! (`` ` - = [ ] \ ; ' , . / ``). A `Display` of a chord is the canonical spelling.

use std::{fmt, str::FromStr};
use windows::{
    Win32::{
        Foundation::HWND,
        UI::Input::KeyboardAndMouse::{
            GetAsyncKeyState, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN,
            RegisterHotKey, VIRTUAL_KEY, VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT,
        },
    },
    core::Result,
};

/// The setting text that turns a key off.
pub const NONE: &str = "none";

/// Win32 virtual-key codes for the keys that aren't a range. The first name is the canonical spelling; the rest are
/// accepted aliases. Letters, digits, and function keys are handled by [`key_from_name`].
const NAMED_KEYS: &[(&[&str], u32)] = &[
    (&["Backspace"], 0x08),
    (&["Tab"], 0x09),
    (&["Enter", "Return"], 0x0D),
    (&["Esc", "Escape"], 0x1B),
    (&["Space"], 0x20),
    (&["PageUp", "PgUp"], 0x21),
    (&["PageDown", "PgDn"], 0x22),
    (&["End"], 0x23),
    (&["Home"], 0x24),
    (&["Left"], 0x25),
    (&["Up"], 0x26),
    (&["Right"], 0x27),
    (&["Down"], 0x28),
    (&["PrintScreen", "PrtSc"], 0x2C),
    (&["Insert", "Ins"], 0x2D),
    (&["Delete", "Del"], 0x2E),
    // The OEM punctuation keys, named for a US layout (the code is the key's position, not its character).
    (&[";"], 0xBA),
    (&["="], 0xBB),
    (&[","], 0xBC),
    (&["-"], 0xBD),
    (&["."], 0xBE),
    (&["/"], 0xBF),
    (&["`"], 0xC0),
    (&["["], 0xDB),
    (&["\\"], 0xDC),
    (&["]"], 0xDD),
    (&["'"], 0xDE),
];
const VK_0: u32 = 0x30;
const VK_A: u32 = 0x41;
const VK_F1: u32 = 0x70;
const FUNCTION_KEYS: u32 = 24;

/// Which modifier keys are down. The hook compares this to a chord's exact modifiers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Modifiers {
    pub win: bool,
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
}

impl Modifiers {
    /// The modifiers down right now, read from the system on each press rather than tracked, so a release a hook never
    /// saw (Win+L) can't leave a chord firing.
    pub fn held() -> Self {
        let down = |key: VIRTUAL_KEY| unsafe { GetAsyncKeyState(i32::from(key.0)) < 0 };
        Self {
            win: down(VK_LWIN) || down(VK_RWIN),
            shift: down(VK_SHIFT),
            ctrl: down(VK_CONTROL),
            alt: down(VK_MENU),
        }
    }
}

/// One key with exact modifiers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Chord {
    pub modifiers: Modifiers,
    /// Win32 virtual-key code.
    pub vk: u32,
}

impl Chord {
    /// A key with no modifiers.
    pub const fn key(vk: u32) -> Self {
        Self {
            modifiers: Modifiers {
                win: false,
                shift: false,
                ctrl: false,
                alt: false,
            },
            vk,
        }
    }

    /// Whether this key press is the chord: the same key with exactly these modifiers down, so Win+Shift+S doesn't
    /// fire on Ctrl+Win+Shift+S. `modifiers.win` is true for either Win key.
    pub fn matches(&self, vk: u32, modifiers: Modifiers) -> bool {
        self.vk == vk && self.modifiers == modifiers
    }

    /// `RegisterHotKey` can't take chords Windows reserves for itself (Win+Shift+S, for one), so a chord with Win is
    /// caught by the low-level hook instead.
    pub fn needs_hook(&self) -> bool {
        self.modifiers.win
    }

    /// Whether the chord's release can open a menu (Win opens Start, Alt focuses the menu bar), which the hook masks
    /// with `hook::mask` after claiming it.
    pub fn needs_mask(&self) -> bool {
        self.modifiers.win || self.modifiers.alt
    }
}

/// Why a setting didn't parse; the text names the part that is wrong.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParseError(String);

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ParseError {}

fn error(text: String) -> ParseError {
    ParseError(text)
}

fn key_from_name(name: &str) -> Option<u32> {
    let mut chars = name.chars();
    if let (Some(c), None) = (chars.next(), chars.next()) {
        if c.is_ascii_alphabetic() {
            return Some(VK_A + u32::from(c.to_ascii_uppercase()) - u32::from(b'A'));
        }
        if c.is_ascii_digit() {
            return Some(VK_0 + u32::from(c) - u32::from(b'0'));
        }
    }
    if let Some(number) = name
        .strip_prefix(['F', 'f'])
        .and_then(|n| n.parse::<u32>().ok())
        && (1..=FUNCTION_KEYS).contains(&number)
        && !name[1..].starts_with('0')
    {
        return Some(VK_F1 + number - 1);
    }
    NAMED_KEYS
        .iter()
        .find(|(names, _)| names.iter().any(|n| n.eq_ignore_ascii_case(name)))
        .map(|(_, vk)| *vk)
}

fn key_name(vk: u32) -> String {
    match vk {
        0x41..=0x5A => char::from((vk - VK_A) as u8 + b'A').to_string(),
        0x30..=0x39 => char::from((vk - VK_0) as u8 + b'0').to_string(),
        _ if (VK_F1..VK_F1 + FUNCTION_KEYS).contains(&vk) => format!("F{}", vk - VK_F1 + 1),
        _ => NAMED_KEYS
            .iter()
            .find(|(_, code)| *code == vk)
            .map_or_else(|| format!("0x{vk:02X}"), |(names, _)| names[0].to_owned()),
    }
}

impl FromStr for Chord {
    type Err = ParseError;

    /// Parses one chord; `"none"` is not a chord (see [`parse_setting`]).
    fn from_str(text: &str) -> std::result::Result<Self, ParseError> {
        let mut modifiers = Modifiers::default();
        let mut key = None;
        for part in text.split('+').map(str::trim) {
            if part.is_empty() {
                return Err(error(format!(
                    "\"{text}\" has an empty part; write keys like Ctrl+Alt+Space"
                )));
            }
            let flag = match part.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => Some(&mut modifiers.ctrl),
                "alt" => Some(&mut modifiers.alt),
                "shift" => Some(&mut modifiers.shift),
                "win" | "windows" => Some(&mut modifiers.win),
                _ => None,
            };
            if let Some(flag) = flag {
                if std::mem::replace(flag, true) {
                    return Err(error(format!("\"{part}\" appears twice in \"{text}\"")));
                }
            } else if let Some(vk) = key_from_name(part) {
                if key.replace(vk).is_some() {
                    return Err(error(format!(
                        "\"{text}\" has more than one key; \"{part}\" is the second"
                    )));
                }
            } else {
                return Err(error(format!(
                    "\"{part}\" in \"{text}\" is not a modifier or a key"
                )));
            }
        }
        match key {
            Some(vk) => Ok(Self { modifiers, vk }),
            None => Err(error(format!("\"{text}\" has no key after the modifiers"))),
        }
    }
}

impl fmt::Display for Chord {
    /// The canonical spelling: Win, Ctrl, Alt, Shift, then the key.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let m = &self.modifiers;
        for (down, name) in [
            (m.win, "Win"),
            (m.ctrl, "Ctrl"),
            (m.alt, "Alt"),
            (m.shift, "Shift"),
        ] {
            if down {
                write!(f, "{name}+")?;
            }
        }
        f.write_str(&key_name(self.vk))
    }
}

/// Parses a setting: a chord, or `"none"` (any case) for no key.
pub fn parse_setting(text: &str) -> std::result::Result<Option<Chord>, ParseError> {
    if text.trim().eq_ignore_ascii_case(NONE) {
        return Ok(None);
    }
    text.parse().map(Some)
}

/// The spelling of a setting: the chord's, or `"none"`.
pub fn setting_label(chord: Option<&Chord>) -> String {
    chord.map_or_else(|| NONE.to_owned(), Chord::to_string)
}

/// A key setting as an app starts with it.
#[derive(Debug, PartialEq, Eq)]
pub struct Setting {
    /// The key to use: the setting, or `default` when the setting is absent or didn't parse.
    pub chord: Option<Chord>,
    /// A sentence for the log and the app's notice when the setting didn't parse, naming the setting and the
    /// fallback.
    pub problem: Option<String>,
}

/// Reads a key setting: `value` is the setting's text (None when the file has none, or not text), `name` is its name in
/// the file, and `default` is the spelling to use when it is absent or wrong. `default` must parse.
pub fn read_setting(name: &str, value: Option<&str>, default: &str) -> Setting {
    let fallback = parse_setting(default).expect("a default key parses");
    let Some(text) = value else {
        return Setting {
            chord: fallback,
            problem: None,
        };
    };
    match parse_setting(text) {
        Ok(chord) => Setting {
            chord,
            problem: None,
        },
        Err(why) => Setting {
            chord: fallback,
            problem: Some(format!(
                "Couldn't read \"{name}\": {why}. Using {}.",
                setting_label(fallback.as_ref())
            )),
        },
    }
}

/// Registers `chord` as a global hotkey that posts `WM_HOTKEY` (with `id`) to `window`, ignoring auto-repeat. Fails
/// when another app already holds the key.
pub fn register(window: HWND, id: i32, chord: &Chord) -> Result<()> {
    let m = &chord.modifiers;
    let mut flags = MOD_NOREPEAT;
    for (down, flag) in [
        (m.win, MOD_WIN),
        (m.ctrl, MOD_CONTROL),
        (m.alt, MOD_ALT),
        (m.shift, MOD_SHIFT),
    ] {
        if down {
            flags |= flag;
        }
    }
    unsafe { RegisterHotKey(Some(window), id, flags, chord.vk) }
}

/// What an app tells the user at its next open when `RegisterHotKey` refused `chord`: another app holds it.
/// `setting_key` is the name in the app's settings file and `app` the app's name. Every app uses this wording.
pub fn taken_notice(chord: impl fmt::Display, setting_key: &str, app: &str) -> String {
    format!("{chord} is taken by another app. Change \"{setting_key}\" in {app}'s settings.")
}

/// What an app tells the user when Windows refused its keyboard hook, so `chord` can't work. A Win chord that
/// another hook takes first can't be detected.
pub fn hook_refused_notice(chord: impl fmt::Display, app: &str) -> String {
    format!("Windows didn't let {app} use {chord}. Restart {app} to try again.")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chord(text: &str) -> Chord {
        text.parse().unwrap_or_else(|e| panic!("{text}: {e}"))
    }

    #[test]
    fn parses_modifiers_in_any_order_and_case() {
        let c = chord("alt+CTRL+space");
        assert_eq!(c, chord("Ctrl+Alt+Space"));
        assert!(c.modifiers.ctrl && c.modifiers.alt && !c.modifiers.shift && !c.modifiers.win);
        assert_eq!(c.vk, 0x20);
        assert_eq!(chord(" Win + Shift + s "), chord("Shift+Win+S"));
        assert_eq!(chord("Control+Windows+X").to_string(), "Win+Ctrl+X");
    }

    #[test]
    fn parses_every_kind_of_key() {
        assert_eq!(chord("F20").vk, 0x83);
        assert_eq!(chord("f1").vk, 0x70);
        assert_eq!(chord("F24").vk, 0x87);
        assert_eq!(chord("a").vk, 0x41);
        assert_eq!(chord("0").vk, 0x30);
        assert_eq!(chord("PrintScreen").vk, 0x2C);
        assert_eq!(chord("Ctrl+`").vk, 0xC0);
        assert_eq!(chord("Ctrl+\\").vk, 0xDC);
        assert_eq!(chord("Alt+Esc"), chord("Alt+Escape"));
    }

    #[test]
    fn spells_the_canonical_form_and_round_trips() {
        assert_eq!(chord("shift+win+s").to_string(), "Win+Shift+S");
        assert_eq!(chord("shift+alt+c").to_string(), "Alt+Shift+C");
        assert_eq!(chord("space+alt+ctrl").to_string(), "Ctrl+Alt+Space");
        assert_eq!(chord("f20").to_string(), "F20");
        for (names, vk) in NAMED_KEYS {
            let c = Chord::key(*vk);
            assert_eq!(c.to_string(), names[0]);
            assert_eq!(chord(&c.to_string()), c);
        }
        for vk in (VK_A..VK_A + 26)
            .chain(VK_0..VK_0 + 10)
            .chain(VK_F1..VK_F1 + FUNCTION_KEYS)
        {
            let c = Chord {
                modifiers: Modifiers {
                    win: true,
                    shift: true,
                    ctrl: true,
                    alt: true,
                },
                vk,
            };
            assert_eq!(chord(&c.to_string()), c);
        }
    }

    #[test]
    fn rejects_what_is_not_a_chord_and_names_the_bad_part() {
        for bad in [
            "",
            "Ctrl+",
            "+A",
            "Ctrl+Alt",
            "Hyper+X",
            "A+B",
            "Ctrl+Ctrl+A",
            "F0",
            "F25",
            "F01",
            "Ctrl++",
        ] {
            assert!(bad.parse::<Chord>().is_err(), "{bad:?} should be rejected");
        }
        assert!(
            "Hyper+X"
                .parse::<Chord>()
                .unwrap_err()
                .to_string()
                .contains("\"Hyper\"")
        );
        assert!(
            "Ctrl+Alt"
                .parse::<Chord>()
                .unwrap_err()
                .to_string()
                .contains("no key")
        );
        assert!(
            "Ctrl+"
                .parse::<Chord>()
                .unwrap_err()
                .to_string()
                .contains("empty")
        );
        // "none" is a setting, not a chord.
        assert!("none".parse::<Chord>().is_err());
    }

    #[test]
    fn none_means_no_key() {
        assert_eq!(parse_setting("none"), Ok(None));
        assert_eq!(parse_setting(" None "), Ok(None));
        assert_eq!(setting_label(None), "none");
        assert_eq!(setting_label(Some(&chord("F20"))), "F20");
        assert!(parse_setting("Ctrl+").is_err());
    }

    #[test]
    fn matching_needs_exactly_the_chords_modifiers() {
        let c = chord("Win+Shift+S");
        let win_shift = Modifiers {
            win: true,
            shift: true,
            ..Modifiers::default()
        };
        assert!(c.matches(0x53, win_shift));
        assert!(!c.matches(
            0x53,
            Modifiers {
                ctrl: true,
                ..win_shift
            }
        ));
        assert!(!c.matches(
            0x53,
            Modifiers {
                shift: true,
                ..Modifiers::default()
            }
        ));
        assert!(!c.matches(0x53, Modifiers::default()));
        assert!(!c.matches(0x52, win_shift));
        assert!(Chord::key(0x2C).matches(0x2C, Modifiers::default()));
        assert!(!Chord::key(0x2C).matches(
            0x2C,
            Modifiers {
                alt: true,
                ..Modifiers::default()
            }
        ));
    }

    #[test]
    fn win_chords_need_the_hook_and_win_or_alt_chords_the_mask() {
        assert!(chord("Win+V").needs_hook());
        assert!(!chord("Ctrl+Alt+Space").needs_hook());
        assert!(chord("Ctrl+Alt+Space").needs_mask());
        assert!(chord("Win+V").needs_mask());
        assert!(!chord("Ctrl+Shift+V").needs_mask());
    }

    #[test]
    fn a_setting_falls_back_to_the_default_and_says_why() {
        let absent = read_setting("hotkey", None, "Ctrl+Alt+Space");
        assert_eq!(
            absent,
            Setting {
                chord: Some(chord("Ctrl+Alt+Space")),
                problem: None
            }
        );
        let off = read_setting("hotkey", Some("none"), "Ctrl+Alt+Space");
        assert_eq!(
            off,
            Setting {
                chord: None,
                problem: None
            }
        );
        let set = read_setting("hotkey", Some("F20"), "Ctrl+Alt+Space");
        assert_eq!(set.chord, Some(chord("F20")));
        let bad = read_setting("hotkey", Some("Hyper+X"), "Ctrl+Alt+Space");
        assert_eq!(bad.chord, Some(chord("Ctrl+Alt+Space")));
        let problem = bad.problem.unwrap();
        assert!(
            problem.contains("\"hotkey\"")
                && problem.contains("Hyper")
                && problem.ends_with("Using Ctrl+Alt+Space.")
        );
    }

    #[test]
    fn notices_read_the_way_scouts_always_did() {
        let chord: Chord = "Win+F".parse().unwrap();
        assert_eq!(
            taken_notice(chord, "hotkey", "Scout"),
            "Win+F is taken by another app. Change \"hotkey\" in Scout's settings."
        );
        assert_eq!(
            hook_refused_notice(chord, "Scout"),
            "Windows didn't let Scout use Win+F. Restart Scout to try again."
        );
    }
}
