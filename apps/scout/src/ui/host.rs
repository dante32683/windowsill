//! Win32 message translation, event delivery, and invocation helpers.
use super::*;

// Diagnostic WM_COPYDATA payloads are UTF-16 bytes, capped at 64 KiB.
const MAX_DIAGNOSTIC_QUERY_BYTES: u32 = 64 * 1024;
// Keep a hung resident from blocking the diagnostic sender indefinitely.
const DIAGNOSTIC_SEND_TIMEOUT_MS: u32 = 2_000;
// Unicode UTF-16 surrogate ranges are half-open.
const HIGH_SURROGATE_START: u16 = 0xD800;
const SURROGATE_RANGE_BOUNDARY: u16 = 0xDC00;
const SURROGATE_END: u16 = 0xE000;

#[derive(Clone)]
pub(super) enum Event {
    Show,
    Reveal(u64),
    Quit,
    Tick,
    DrivesChanged,
    DevicesChanged,
    Character(char),
    Space(bool),
    Key(u16, bool, bool),
    /// Client point, and whether the pointer really moved (see `sill::pointer`).
    Move(f32, f32, bool),
    Click(f32, f32),
    Release(f32, f32),
    Context(Option<(f32, f32)>),
    Wheel(f32),
    Leave,
    /// The pointer rested for Windows' hover time: More's tooltip shows if it rests there.
    Rest,
    Deactivated,
    /// A press in the shadow's room around the popup: a press outside it, as a press on another window would be.
    Outside,
    CancelPress,
    Query(String),
    /// The window's monitor changed scale (the new DPI), say a display scaling change in Settings.
    DpiChanged(u32),
    /// The preview card's first frame committed (its reveal token).
    PreviewReveal(u64),
    PreviewTick,
    /// Input from the preview card's window (pointer positions in screen pixels).
    Card(preview_card::CardInput),
    /// The same from a card kept on top, with its id (`kept.rs`).
    Kept(u64, preview_card::CardInput),
}
impl Event {
    /// The event's kind, for the motion timing log (`sill::latency::Motion`).
    pub(super) fn name(&self) -> &'static str {
        match self {
            Event::Show => "Show",
            Event::Reveal(_) => "Reveal",
            Event::Quit => "Quit",
            Event::Tick => "Tick",
            Event::DrivesChanged => "DrivesChanged",
            Event::DevicesChanged => "DevicesChanged",
            Event::Character(_) => "Character",
            Event::Space(_) => "Space",
            Event::Key(..) => "Key",
            Event::Move(..) => "Move",
            Event::Click(..) => "Click",
            Event::Release(..) => "Release",
            Event::Context(_) => "Context",
            Event::Wheel(_) => "Wheel",
            Event::Leave => "Leave",
            Event::Rest => "Rest",
            Event::Deactivated => "Deactivated",
            Event::Outside => "Outside",
            Event::CancelPress => "CancelPress",
            Event::Query(_) => "Query",
            Event::DpiChanged(_) => "DpiChanged",
            Event::PreviewReveal(_) => "PreviewReveal",
            Event::PreviewTick => "PreviewTick",
            Event::Card(_) => "Card",
            Event::Kept(..) => "Kept",
        }
    }
}
/// Stable boxed storage passed in WM_NCCREATE. Each window owns its queue and
/// input state; Cell/RefCell borrows end before calls that can reenter WndProc.
pub(super) struct WindowState {
    hwnd: Cell<HWND>,
    events: RefCell<VecDeque<Event>>,
    pub(super) scale: Cell<f32>,
    surrogate: Cell<u16>,
    /// A Space key went down and its own WM_CHAR is still to come; that character is the Space key's, already
    /// handled as `Event::Space`. A space with no key behind it (an on-screen keyboard, an IME, typed text from
    /// SendInput) types normally.
    space_key: Cell<bool>,
    input_cursor: Cell<bool>,
    pub(super) menu_active: Cell<bool>,
    /// The shadow's room around the popup inside its window (`sill::shadow`), so client points map onto the popup.
    pub(super) room: Cell<Room>,
    /// The popup's own size in pixels as last placed (`Popup::size`), for hit tests against the shadow's room.
    pub(super) body: Cell<(i32, i32)>,
}
impl WindowState {
    pub(super) fn new() -> Self {
        Self {
            hwnd: Cell::new(HWND::default()),
            events: RefCell::new(VecDeque::new()),
            scale: Cell::new(1.0),
            surrogate: Cell::new(0),
            space_key: Cell::new(false),
            input_cursor: Cell::new(false),
            menu_active: Cell::new(false),
            room: Cell::new(Room::default()),
            body: Cell::new((0, 0)),
        }
    }
    pub(super) fn push(&self, event: Event) {
        let was_empty = {
            let mut queue = self.events.borrow_mut();
            let empty = queue.is_empty();
            queue.push_back(event);
            empty
        };
        // GetMessage may dispatch sent messages without returning. A posted
        // wake makes the outer loop drain events even without an active timer.
        let hwnd = self.hwnd.get();
        if was_empty
            && !hwnd.is_invalid()
            && let Err(error) = unsafe { PostMessageW(Some(hwnd), WM_DRAIN, WPARAM(0), LPARAM(0)) }
        {
            log(&format!("post event-queue wake: {error}"));
        }
    }
    pub(super) fn next(&self) -> Option<Event> {
        self.events.borrow_mut().pop_front()
    }
    /// True when no event waits, so a handler can defer work that only the last event of a burst needs.
    pub(super) fn is_drained(&self) -> bool {
        self.events.borrow().is_empty()
    }
    fn character(&self, unit: u16) -> Option<char> {
        if (HIGH_SURROGATE_START..SURROGATE_RANGE_BOUNDARY).contains(&unit) {
            self.surrogate.set(unit);
            return None;
        }
        let high = self.surrogate.replace(0);
        let character = if (SURROGATE_RANGE_BOUNDARY..SURROGATE_END).contains(&unit) && high != 0 {
            char::decode_utf16([high, unit]).next()?.ok()?
        } else {
            char::from_u32(u32::from(unit))?
        };
        // The Space key is handled on keydown, where the modifier state belongs to it.
        if character == ' ' && self.space_key.replace(false) {
            return None;
        }
        (!character.is_control()).then_some(character)
    }
    /// A mouse message's client point as DIPs from the popup's own top-left corner, inside the shadow's room.
    fn point(&self, lparam: LPARAM) -> (f32, f32) {
        let (x, y) = self.room.get().body_point(lparam_point(lparam));
        (x as f32 / self.scale.get(), y as f32 / self.scale.get())
    }
    /// What a screen point (a WM_NCHITTEST's) is on: the popup, or the shadow's room around it, which takes no
    /// pointer input of its own (`HTNOWHERE`); a press there closes the popup (`Event::Outside`).
    fn hit(&self, hwnd: HWND, lparam: LPARAM) -> u32 {
        let (x, y) = lparam_point(lparam);
        let mut client = POINT { x, y };
        // SAFETY: `client` is a live stack POINT. On failure it keeps the screen point, which misses the body and
        // reads as the room: the popup then takes no press it can't place.
        let _ = unsafe { ScreenToClient(hwnd, &mut client) };
        if self
            .room
            .get()
            .on_body((client.x, client.y), self.body.get())
        {
            HTCLIENT
        } else {
            HTNOWHERE
        }
    }
}
/// The signed point packed in a mouse message's LPARAM (client pixels, or screen pixels for non-client messages).
fn lparam_point(lparam: LPARAM) -> (i32, i32) {
    (
        i32::from(lparam.0 as i16),
        i32::from((lparam.0 >> 16) as i16),
    )
}
impl WindowState {}
impl Drop for WindowState {
    fn drop(&mut self) {
        // Also covers constructor errors before Popup takes ownership.
        let hwnd = self.hwnd.get();
        if !hwnd.is_invalid() {
            unsafe {
                // Drop cannot report teardown failure; an already-destroyed window needs no cleanup.
                let _ = DestroyWindow(hwnd);
            }
        }
    }
}
pub(super) fn held(key: u16) -> bool {
    unsafe { GetKeyState(i32::from(key)) < 0 }
}

/// The signed wheel delta is carried in the high word of WM_MOUSEWHEEL's WPARAM.
fn wheel_delta_from_wparam(wparam: WPARAM) -> i16 {
    (wparam.0 >> 16) as u16 as i16
}

/// Validate diagnostic input while its synchronous WM_COPYDATA buffers are still live.
///
/// # Safety
/// When nonnull, `copy_data` must point to a readable `COPYDATASTRUCT`. If it passes the length
/// and pointer checks, its `lpData` must point to readable bytes for the duration of this call.
/// The WndProc caller gets both guarantees from the synchronous WM_COPYDATA send.
unsafe fn validate_debug_query(
    menu_active: bool,
    foreground: bool,
    copy_data: *const COPYDATASTRUCT,
) -> Option<String> {
    if menu_active || !foreground || copy_data.is_null() {
        return None;
    }
    let data = unsafe { &*copy_data };
    if data.dwData != DEBUG_QUERY
        || data.cbData > MAX_DIAGNOSTIC_QUERY_BYTES
        || !(data.cbData as usize).is_multiple_of(size_of::<u16>())
        || data.lpData.is_null()
    {
        return None;
    }
    let unit_count = data.cbData as usize / size_of::<u16>();
    if unit_count == 0 {
        // Preserve the accepted empty diagnostic query without forming a zero-length raw slice.
        return Some(String::new());
    }
    let units = unsafe { std::slice::from_raw_parts(data.lpData.cast::<u16>(), unit_count) };
    String::from_utf16(units.strip_suffix(&[0]).unwrap_or(units)).ok()
}

pub(super) unsafe extern "system" fn procedure(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
) -> LRESULT {
    if msg == WM_NCCREATE {
        let creation = unsafe { &*(lp.0 as *const CREATESTRUCTW) };
        let state = creation.lpCreateParams.cast::<WindowState>();
        if state.is_null() {
            return LRESULT(0);
        }
        unsafe {
            (*state).hwnd.set(hwnd);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, state as isize);
        }
    }
    let pointer = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const WindowState;
    if pointer.is_null() {
        return unsafe { DefWindowProcW(hwnd, msg, wp, lp) };
    }
    // The boxed state outlives the window; WM_NCDESTROY clears the association
    // before its owner can release it. Never hold a mutable borrow across Win32.
    let state = unsafe { &*pointer };
    if msg == WM_NCDESTROY {
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        }
        state.hwnd.set(HWND::default());
        return unsafe { DefWindowProcW(hwnd, msg, wp, lp) };
    }
    // Input notes its queue time for the latency line of whatever it changes (`sill::latency`), since the handling is
    // queued.
    if matches!(
        msg,
        WM_KEYDOWN | WM_SYSKEYDOWN | WM_MOUSEMOVE | WM_LBUTTONDOWN | WM_MOUSEWHEEL
    ) {
        sill::latency::stamp(msg, lp.0);
    } else if msg == WM_CHAR {
        sill::latency::stamp_char();
    }
    match msg {
        WM_NCHITTEST => return LRESULT(state.hit(hwnd, lp) as isize),
        WM_NCLBUTTONDOWN | WM_NCRBUTTONDOWN | WM_NCMBUTTONDOWN if wp.0 == HTNOWHERE as usize => {
            state.push(Event::Outside);
            return LRESULT(0);
        }
        WM_SHOW => state.push(Event::Show),
        WM_HOTKEY if wp.0 as i32 == hotkey::HOTKEY_ID => {
            sill::latency::wait(super::timed::HOTKEY, msg, lp.0);
            state.push(Event::Show);
        }
        WM_REVEAL => state.push(Event::Reveal(wp.0 as u64)),
        WM_CLOSE => state.push(Event::Quit),
        WM_READY => state.push(Event::Tick),
        WM_DEVICECHANGE if wp.0 as u32 == DBT_DEVNODES_CHANGED => {
            state.push(Event::DevicesChanged);
            return LRESULT(1);
        }
        WM_DEVICECHANGE if matches!(wp.0 as u32, DBT_DEVICEARRIVAL | DBT_DEVICEREMOVECOMPLETE) => {
            state.push(Event::DrivesChanged);
            state.push(Event::DevicesChanged);
            return LRESULT(1);
        }
        WM_DRAIN => {}
        WM_PREVIEW_REVEAL => state.push(Event::PreviewReveal(wp.0 as u64)),
        WM_TIMER => {
            if [
                SEARCHING_TIMER,
                INDICATOR_TIMER,
                IDLE_TIMER,
                PREVIEW_TIMER,
                ACTION_TIMER,
                CONTENT_TIMER,
            ]
            .contains(&wp.0)
            {
                unsafe {
                    // The timer may already have been canceled by hide or teardown; this is only cleanup.
                    let _ = KillTimer(Some(hwnd), wp.0);
                }
            }
            state.push(if wp.0 == PREVIEW_TIMER {
                Event::PreviewTick
            } else {
                Event::Tick
            });
        }
        WM_KEYDOWN if wp.0 == VK_SPACE.0 as usize => {
            state.space_key.set(true);
            state.push(Event::Space(held(VK_SHIFT.0)));
            return LRESULT(0);
        }
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            state.push(Event::Key(
                wp.0 as u16,
                held(VK_CONTROL.0),
                held(VK_SHIFT.0),
            ));
            return LRESULT(0);
        }
        WM_CHAR => {
            if let Some(character) = state.character(wp.0 as u16) {
                state.push(Event::Character(character));
            }
            return LRESULT(0);
        }
        WM_ACTIVATE if wp.0 as u16 == WA_INACTIVE as u16 => state.push(Event::Deactivated),
        WM_MOUSEMOVE => {
            let (x, y) = state.point(lp);
            state.input_cursor.set(input_hit(x, y));
            let mut track = TRACKMOUSEEVENT {
                cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: hwnd,
                ..Default::default()
            };
            // Hover tracking is optional; a tracking failure must not stop pointer input.
            unsafe {
                let _ = TrackMouseEvent(&mut track);
            }
            // Over More only: the rest that follows shows its tooltip (`sill::tip::Hover`).
            if more_hit(x, y) {
                sill::tip::arm_hover(hwnd);
            }
            state.push(Event::Move(x, y, sill::pointer::moved()));
        }
        windows::Win32::UI::Controls::WM_MOUSEHOVER => state.push(Event::Rest),
        windows::Win32::UI::Controls::WM_MOUSELEAVE => {
            state.input_cursor.set(false);
            state.push(Event::Leave);
        }
        WM_SETCURSOR => {
            unsafe {
                if let Ok(cursor) = LoadCursorW(
                    None,
                    if state.input_cursor.get() {
                        IDC_IBEAM
                    } else {
                        IDC_ARROW
                    },
                ) {
                    SetCursor(Some(cursor));
                }
            }
            return LRESULT(1);
        }
        WM_LBUTTONDOWN => {
            // Capture delivers the matching release even when the pointer leaves the popup.
            unsafe {
                SetCapture(hwnd);
            }
            let (x, y) = state.point(lp);
            state.push(Event::Click(x, y));
        }
        WM_LBUTTONUP => {
            let (x, y) = state.point(lp);
            state.push(Event::Release(x, y));
            // Queue Release before ReleaseCapture reenters with WM_CAPTURECHANGED.
            unsafe {
                // Capture may already have ended; the queued Release still updates Scout's input state.
                let _ = ReleaseCapture();
            }
        }
        WM_CAPTURECHANGED | WM_CANCELMODE => state.push(Event::CancelPress),
        WM_RBUTTONUP => {
            let (x, y) = state.point(lp);
            state.push(Event::Context(Some((x, y))));
        }
        WM_CONTEXTMENU if lp.0 == -1 => state.push(Event::Context(None)),
        WM_MOUSEWHEEL => state.push(Event::Wheel(f32::from(wheel_delta_from_wparam(wp)))),
        WM_COPYDATA => {
            // Diagnostic input is deliberately accepted only while Scout has the keyboard.
            let foreground = unsafe { GetForegroundWindow() } == hwnd;
            // SAFETY: this callback handles the synchronous WM_COPYDATA send; Windows keeps its
            // structure and payload readable until the callback returns.
            let Some(text) = (unsafe {
                validate_debug_query(
                    state.menu_active.get(),
                    foreground,
                    lp.0 as *const COPYDATASTRUCT,
                )
            }) else {
                return LRESULT(0);
            };
            state.push(Event::Query(text));
            return LRESULT(1);
        }
        // The low word of wParam is the new horizontal DPI. The suggested rectangle isn't used: the popup's own
        // layout (`layout_for_monitor`) places it, so a changed scale lands where a fresh show would.
        WM_DPICHANGED => state.push(Event::DpiChanged(u32::from(wp.0 as u16))),
        _ => return unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
    LRESULT(0)
}

/// Appends a line to `%LOCALAPPDATA%\Scout\scout.log` (`sill::log`: stamped, rotating). Best effort. Unit tests
/// don't write it: they would fill the real user's log.
pub fn log(line: &str) {
    if cfg!(test) {
        return;
    }
    if let Some(path) = log_path() {
        sill::log::append(&path, line);
    }
}

/// The log file `log` appends to; None when `LOCALAPPDATA` isn't set.
pub fn log_path() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|root| PathBuf::from(root).join("Scout").join("scout.log"))
}

/// Permission travels from the invoking process to the warmed resident before the show message.
pub(super) fn signal(message: u32) -> Result<bool> {
    unsafe {
        let Some((hwnd, pid)) = sill::single::resident(CLASS) else {
            return Ok(false);
        };
        // Foreground permission is best effort; the resident verifies the actual handoff.
        let _ = AllowSetForegroundWindow(pid);
        PostMessageW(Some(hwnd), message, WPARAM(0), LPARAM(0))?;
        Ok(true)
    }
}
/// Closes the running Scout, waiting for the window of one that is starting or restarting.
pub fn quit() -> Result<()> {
    match Claim::decide(SINGLE_INSTANCE, CLASS, log) {
        Claim::Become => {}
        Claim::Running(..) => {
            signal(WM_CLOSE)?;
        }
        Claim::Starting => bail!(NEVER_READY),
    }
    Ok(())
}
/// Test-only input route; refuses to touch a window unless Scout is foreground.
pub fn debug_query(text: &str) -> Result<()> {
    unsafe {
        let (hwnd, _) = sill::single::resident(CLASS).context("Scout is not running")?;
        ensure!(
            GetForegroundWindow() == hwnd,
            "Scout must be foreground for debug-query"
        );
        let units: Vec<u16> = text.encode_utf16().chain([0]).collect();
        let byte_count = units
            .len()
            .checked_mul(size_of::<u16>())
            .and_then(|bytes| u32::try_from(bytes).ok())
            .context("debug query is too large")?;
        let data = COPYDATASTRUCT {
            dwData: DEBUG_QUERY,
            cbData: byte_count,
            lpData: units.as_ptr() as *mut _,
        };
        let mut result = 0usize;
        let sent = SendMessageTimeoutW(
            hwnd,
            WM_COPYDATA,
            WPARAM(0),
            LPARAM((&data as *const COPYDATASTRUCT) as isize),
            SMTO_ABORTIFHUNG,
            DIAGNOSTIC_SEND_TIMEOUT_MS,
            Some(&mut result),
        );
        ensure!(
            sent.0 != 0 && result == 1,
            "Scout refused the diagnostic query"
        );
    }
    Ok(())
}

pub(super) fn bring_forward(hwnd: HWND) -> bool {
    unsafe {
        if SetForegroundWindow(hwnd).as_bool() && GetForegroundWindow() == hwnd {
            // Focus helpers are best effort; the final foreground check decides success.
            let _ = SetFocus(Some(hwnd));
            return true;
        }
        let theirs = GetWindowThreadProcessId(GetForegroundWindow(), None);
        let mine = GetCurrentThreadId();
        let joined =
            theirs != 0 && theirs != mine && AttachThreadInput(mine, theirs, true).as_bool();
        // These focus helpers are best effort; the final foreground check decides success.
        let _ = BringWindowToTop(hwnd);
        let _ = SetForegroundWindow(hwnd);
        let _ = SetFocus(Some(hwnd));
        if joined {
            // Detachment is best effort; the final foreground check determines whether the handoff worked.
            let _ = AttachThreadInput(mine, theirs, false);
        }
        GetForegroundWindow() == hwnd
    }
}

/// Shared by background callbacks. Closing it waits for any post already in
/// progress and prevents every later post, even if Windows recycles the HWND.
#[derive(Clone)]
pub(super) struct UiWake(std::sync::Arc<std::sync::Mutex<Option<isize>>>);

impl UiWake {
    pub(super) fn new(hwnd: HWND) -> Self {
        Self(std::sync::Arc::new(std::sync::Mutex::new(Some(
            hwnd.0 as isize,
        ))))
    }

    pub(super) fn post(&self) {
        let window = self.0.lock().unwrap();
        if let Some(hwnd) = *window
            && let Err(error) =
                unsafe { PostMessageW(Some(HWND(hwnd as *mut _)), WM_READY, WPARAM(0), LPARAM(0)) }
        {
            log(&format!("post background wake: {error}"));
        }
    }

    pub(super) fn close(&self) {
        *self.0.lock().unwrap() = None;
    }

    /// The popup's window handle as an integer, or 0 once closed (`sill::launch::folder_window` then uses the
    /// pointer's monitor).
    pub(super) fn window(&self) -> isize {
        self.0.lock().unwrap().unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn copy_data_for(units: &[u16]) -> COPYDATASTRUCT {
        COPYDATASTRUCT {
            dwData: DEBUG_QUERY,
            cbData: std::mem::size_of_val(units) as u32,
            lpData: units.as_ptr() as *mut _,
        }
    }

    fn wheel_wparam(delta: i16) -> WPARAM {
        WPARAM((delta as u16 as usize) << 16)
    }

    #[test]
    fn wheel_delta_decodes_signed_and_fractional_notches() {
        assert_eq!(wheel_delta_from_wparam(wheel_wparam(120)), 120);
        assert_eq!(wheel_delta_from_wparam(wheel_wparam(-120)), -120);
        assert_eq!(wheel_delta_from_wparam(wheel_wparam(60)), 60);
        assert_eq!(wheel_delta_from_wparam(wheel_wparam(-60)), -60);
    }

    #[test]
    fn diagnostic_query_checks_policy_tag_size_and_utf16() {
        let units = ['s' as u16, 'c' as u16, 0xD83D, 0xDE00, 0];
        let mut data = copy_data_for(&units);
        assert_eq!(
            unsafe { validate_debug_query(false, true, &data) },
            Some("sc😀".into())
        );
        assert_eq!(unsafe { validate_debug_query(true, true, &data) }, None);
        assert_eq!(unsafe { validate_debug_query(false, false, &data) }, None);
        assert_eq!(
            unsafe { validate_debug_query(false, true, std::ptr::null()) },
            None
        );

        data.dwData += 1;
        assert_eq!(unsafe { validate_debug_query(false, true, &data) }, None);
        data.dwData = DEBUG_QUERY;
        data.cbData = 1;
        assert_eq!(unsafe { validate_debug_query(false, true, &data) }, None);
        data.cbData = MAX_DIAGNOSTIC_QUERY_BYTES + size_of::<u16>() as u32;
        assert_eq!(unsafe { validate_debug_query(false, true, &data) }, None);

        let invalid_utf16 = [HIGH_SURROGATE_START];
        data = copy_data_for(&invalid_utf16);
        assert_eq!(unsafe { validate_debug_query(false, true, &data) }, None);
        data.lpData = std::ptr::null_mut();
        data.cbData = 0;
        assert_eq!(unsafe { validate_debug_query(false, true, &data) }, None);
    }

    #[test]
    fn diagnostic_query_accepts_zero_size_with_nonnull_payload_pointer() {
        let empty: [u16; 0] = [];
        let data = copy_data_for(&empty);
        assert_eq!(data.cbData, 0);
        assert_eq!(
            unsafe { validate_debug_query(false, true, &data) },
            Some(String::new())
        );
    }

    #[test]
    fn diagnostic_query_accepts_the_byte_limit() {
        let units = vec![b'x' as u16; MAX_DIAGNOSTIC_QUERY_BYTES as usize / size_of::<u16>()];
        let data = copy_data_for(&units);
        assert_eq!(data.cbData, MAX_DIAGNOSTIC_QUERY_BYTES);
        assert_eq!(
            unsafe { validate_debug_query(false, true, &data) }
                .as_deref()
                .map(str::len),
            Some(units.len())
        );
    }

    #[test]
    fn utf16_input_pairs_surrogates_and_recovers_from_incomplete_pairs() {
        let state = WindowState::new();
        assert_eq!(state.character(0xD83D), None);
        assert_eq!(state.character(0xDE00), Some('😀'));
        assert_eq!(state.character(0xDE00), None);
        assert_eq!(state.character(0xD83D), None);
        assert_eq!(state.character(b'x' as u16), Some('x'));
        assert_eq!(state.character(0xDE00), None);
        assert_eq!(state.character(b'\n' as u16), None);
    }

    #[test]
    fn only_the_space_keys_own_character_is_dropped() {
        let state = WindowState::new();
        // Typed text with no Space key behind it (an on-screen keyboard, an IME) keeps its spaces.
        assert_eq!(state.character(b' ' as u16), Some(' '));
        state.space_key.set(true);
        assert_eq!(state.character(b' ' as u16), None);
        assert_eq!(state.character(b' ' as u16), Some(' '));
    }

    #[test]
    fn windows_keep_events_and_input_state_separate() {
        let first = WindowState::new();
        let second = WindowState::new();
        first.scale.set(2.0);
        first.surrogate.set(0xD83D);
        first.menu_active.set(true);
        first.push(Event::Show);
        second.push(Event::Quit);
        assert!(matches!(first.next(), Some(Event::Show)));
        assert!(first.next().is_none());
        assert!(matches!(second.next(), Some(Event::Quit)));
        assert_eq!(first.point(LPARAM(20)), (10.0, 0.0));
        assert_eq!(second.point(LPARAM(20)), (20.0, 0.0));
        assert_eq!(second.surrogate.get(), 0);
        assert!(!second.menu_active.get());
    }
}
