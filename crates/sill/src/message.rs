//! The suite's one message box, for failures with no window of the app's own to show them on (start-up, a
//! supervisor's give-up, a standalone preview that can't draw). Every box goes through [`show`], so none can miss
//! `MB_SETFOREGROUND`: a box with no visible owner comes up inactive, possibly behind the user's window, unless it
//! asks for the foreground (Flip's settings failure box in the FlipSettingsOpen journey, 2026-11-26), and a failure
//! nobody sees reads as nothing happening.
//!
//! The box is always ownerless: the callers have no visible window to own it, and a hidden owner (Peep's host)
//! gives Windows nothing to place it by or bring forward.

use windows::{
    Win32::UI::WindowsAndMessaging::{
        MB_ICONERROR, MB_ICONWARNING, MB_OK, MB_SETFOREGROUND, MESSAGEBOX_STYLE, MessageBoxW,
    },
    core::HSTRING,
};

/// The icon a box shows beside its text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Icon {
    /// No icon: a plain report, such as Flip's conversion result when its card couldn't draw.
    None,
    /// Something didn't work but the app goes on (a preview that couldn't show).
    Warning,
    /// The app couldn't start or gave up.
    Error,
}

/// The box's style: one OK button, the icon, and always the request for the foreground.
fn style(icon: Icon) -> MESSAGEBOX_STYLE {
    let icon = match icon {
        Icon::None => MESSAGEBOX_STYLE(0),
        Icon::Warning => MB_ICONWARNING,
        Icon::Error => MB_ICONERROR,
    };
    MB_OK | icon | MB_SETFOREGROUND
}

/// Shows `text` in a box titled `title` with one OK button, and blocks until it's dismissed.
pub fn show(title: &str, text: &str, icon: Icon) {
    // SAFETY: a plain Win32 call with no owner window; both strings outlive it.
    unsafe {
        MessageBoxW(
            None,
            &HSTRING::from(text),
            &HSTRING::from(title),
            style(icon),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_box_asks_for_the_foreground_with_one_ok_button() {
        for icon in [Icon::None, Icon::Warning, Icon::Error] {
            let style = style(icon);
            assert_eq!(style & MB_SETFOREGROUND, MB_SETFOREGROUND, "{icon:?}");
            assert_eq!(
                style.0 & 0xF,
                MB_OK.0,
                "{icon:?}: MB_TYPEMASK holds only OK"
            );
        }
        assert_eq!(style(Icon::Warning) & MB_ICONWARNING, MB_ICONWARNING);
        assert_eq!(style(Icon::Error) & MB_ICONERROR, MB_ICONERROR);
    }
}
