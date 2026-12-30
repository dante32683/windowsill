//! Modifier keys read straight from the keyboard, whichever window has focus (Stash's preview never takes it).

use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_CONTROL, VK_SHIFT};

pub(crate) fn ctrl_held() -> bool {
    // GetAsyncKeyState's high bit is the current state.
    unsafe { GetAsyncKeyState(i32::from(VK_CONTROL.0)) < 0 }
}

pub(crate) fn shift_held() -> bool {
    unsafe { GetAsyncKeyState(i32::from(VK_SHIFT.0)) < 0 }
}
