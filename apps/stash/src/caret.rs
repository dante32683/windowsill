//! Finds the text cursor of the app the user was in, so the panel opens beside it the way Windows' panel does.
//! Win32 carets are asked for directly; apps that draw their own (Chrome, Word, terminals) are asked through
//! UI Automation on a worker thread, with a short deadline. A late answer belongs to an older request and is dropped.

use std::{
    sync::mpsc::{Receiver, Sender, channel},
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{HWND, POINT, RECT},
        Graphics::Gdi::ClientToScreen,
        System::{
            Com::{CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize, SAFEARRAY},
            Ole::{SafeArrayAccessData, SafeArrayDestroy, SafeArrayGetUBound, SafeArrayUnaccessData},
        },
        UI::{
            Accessibility::{
                CUIAutomation8, IUIAutomation, IUIAutomationTextPattern, IUIAutomationTextPattern2, IUIAutomationTextRange,
                TextUnit_Character, UIA_TextPattern2Id, UIA_TextPatternId,
            },
            WindowsAndMessaging::{GUITHREADINFO, GetCursorPos, GetGUIThreadInfo, GetWindowThreadProcessId},
        },
    },
    core::BOOL,
};

/// How long the panel waits for UI Automation before opening at the pointer instead.
const DEADLINE: Duration = Duration::from_millis(120);
/// Stash's fallback accepts single-line controls, rather than anchoring below a whole editor pane.
const MAX_FALLBACK_CONTROL_HEIGHT: i32 = 120;
/// UI Automation returns each bounding rectangle as left, top, width, and height.
const RECT_COMPONENTS: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Anchor {
    /// The caret's screen rectangle in pixels, or a zero-size box at the pointer.
    pub rect: RECT,
    pub source: Source,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Source {
    Win32Caret,
    Automation,
    Pointer,
}

pub struct Finder {
    ask: Sender<u64>,
    answers: Receiver<(u64, Option<RECT>)>,
    generation: u64,
}

fn win32_caret(target: HWND) -> Option<RECT> {
    unsafe {
        let thread = GetWindowThreadProcessId(target, None);
        let mut info = GUITHREADINFO { cbSize: size_of::<GUITHREADINFO>() as u32, ..Default::default() };
        GetGUIThreadInfo(thread, &mut info).ok()?;
        if info.hwndCaret.is_invalid() || info.rcCaret.bottom <= info.rcCaret.top {
            return None;
        }
        let mut top_left = POINT { x: info.rcCaret.left, y: info.rcCaret.top };
        let mut bottom = POINT { x: info.rcCaret.right, y: info.rcCaret.bottom };
        if !ClientToScreen(info.hwndCaret, &mut top_left).as_bool() || !ClientToScreen(info.hwndCaret, &mut bottom).as_bool() {
            return None;
        }
        Some(RECT { left: top_left.x, top: top_left.y, right: bottom.x.max(top_left.x + 1), bottom: bottom.y })
    }
}

fn first_rect(range: &IUIAutomationTextRange) -> Option<RECT> {
    unsafe {
        let array: *mut SAFEARRAY = range.GetBoundingRectangles().ok()?;
        if array.is_null() {
            return None;
        }
        let upper = SafeArrayGetUBound(array, 1).unwrap_or(-1);
        let mut rect = None;
        if upper >= RECT_COMPONENTS as i32 - 1 {
            let mut data = std::ptr::null_mut();
            if SafeArrayAccessData(array, &mut data).is_ok() {
                let v = std::slice::from_raw_parts(data as *const f64, RECT_COMPONENTS);
                if v[3] > 0.0 {
                    rect = Some(RECT {
                        left: v[0] as i32,
                        top: v[1] as i32,
                        right: (v[0] + v[2].max(1.0)) as i32,
                        bottom: (v[1] + v[3]) as i32,
                    });
                }
                // Balance the successful access; this owned array is never shared or locked elsewhere.
                let _ = SafeArrayUnaccessData(array);
            }
        }
        // The UIA-owned result has been copied and unlocked; no references escape this function.
        let _ = SafeArrayDestroy(array);
        rect
    }
}

/// A caret range has no width, and many apps return no rectangle for it, so widen it to one character.
fn range_rect(range: &IUIAutomationTextRange) -> Option<RECT> {
    first_rect(range).or_else(|| unsafe {
        let wide = range.Clone().ok()?;
        wide.ExpandToEnclosingUnit(TextUnit_Character).ok()?;
        first_rect(&wide).map(|r| RECT { right: r.left + 1, ..r })
    })
}

fn automation_caret(uia: &IUIAutomation) -> Option<RECT> {
    unsafe {
        let element = uia.GetFocusedElement().ok()?;
        if let Ok(text2) = element.GetCurrentPatternAs::<IUIAutomationTextPattern2>(UIA_TextPattern2Id) {
            let mut active = BOOL(0);
            if let Ok(range) = text2.GetCaretRange(&mut active)
                && let Some(rect) = range_rect(&range)
            {
                return Some(rect);
            }
        }
        if let Ok(text) = element.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId)
            && let Ok(selection) = text.GetSelection()
            && selection.Length().unwrap_or(0) > 0
            && let Ok(range) = selection.GetElement(0)
            && let Some(rect) = range_rect(&range)
        {
            return Some(rect);
        }
        // A focused box that isn't a text pattern, like a terminal: open under its top-left corner.
        let bounds = element.CurrentBoundingRectangle().ok()?;
        let height = bounds.bottom - bounds.top;
        (height > 0 && height < MAX_FALLBACK_CONTROL_HEIGHT).then(|| RECT { right: bounds.left + 1, ..bounds })
    }
}

fn pointer() -> RECT {
    let mut pt = POINT::default();
    unsafe {
        // If Windows has no accessible pointer position, the zero rectangle still places safely in the work area.
        let _ = GetCursorPos(&mut pt);
    }
    RECT { left: pt.x, top: pt.y, right: pt.x, bottom: pt.y }
}

impl Finder {
    /// Starts the UI Automation thread. Creating the automation object is slow the first time, so it happens now.
    pub fn start() -> Finder {
        let (ask, requests) = channel::<u64>();
        let (reply, answers) = channel();
        std::thread::spawn(move || unsafe {
            let initialized = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
            let uia: Option<IUIAutomation> = if initialized {
                CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER).ok()
            } else {
                crate::app::log("Caret automation could not initialize COM; using the pointer fallback.");
                None
            };
            while let Ok(generation) = requests.recv() {
                let rect = uia.as_ref().and_then(automation_caret);
                if reply.send((generation, rect)).is_err() {
                    break;
                }
            }
            drop(uia);
            if initialized {
                CoUninitialize();
            }
        });
        Finder { ask, answers, generation: 0 }
    }

    pub fn find(&mut self, target: HWND) -> Anchor {
        if let Some(rect) = win32_caret(target) {
            return Anchor { rect, source: Source::Win32Caret };
        }
        self.generation += 1;
        let generation = self.generation;
        if self.ask.send(generation).is_ok() {
            let until = Instant::now() + DEADLINE;
            while let Some(left) = until.checked_duration_since(Instant::now()) {
                match self.answers.recv_timeout(left) {
                    Ok((g, Some(rect))) if g == generation => return Anchor { rect, source: Source::Automation },
                    Ok((g, None)) if g == generation => break,
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
        }
        Anchor { rect: pointer(), source: Source::Pointer }
    }
}

/// Where the panel goes: just below the caret, or above it when there isn't room, kept inside the work area.
pub fn place(anchor: RECT, size: (i32, i32), work: RECT, gap: i32) -> (i32, i32) {
    let (w, h) = size;
    let mut x = anchor.left;
    let mut y = anchor.bottom + gap;
    if y + h > work.bottom {
        y = anchor.top - gap - h;
    }
    if y < work.top {
        y = (work.bottom - h).max(work.top);
    }
    x = x.min(work.right - w).max(work.left);
    (x, y)
}

#[cfg(test)]
mod tests {
    use super::*;

    const WORK: RECT = RECT { left: 0, top: 0, right: 1920, bottom: 1040 };

    #[test]
    fn opens_below_the_caret() {
        let caret = RECT { left: 100, top: 200, right: 101, bottom: 220 };
        assert_eq!(place(caret, (430, 500), WORK, 4), (100, 224));
    }

    #[test]
    fn flips_above_near_the_bottom_and_stays_on_screen() {
        let caret = RECT { left: 1800, top: 900, right: 1801, bottom: 920 };
        assert_eq!(place(caret, (430, 500), WORK, 4), (1490, 396));
    }

    #[test]
    fn a_caret_with_no_room_either_way_pins_to_the_bottom() {
        let caret = RECT { left: 10, top: 300, right: 11, bottom: 320 };
        assert_eq!(place(caret, (430, 900), WORK, 4), (10, 140));
    }
}
