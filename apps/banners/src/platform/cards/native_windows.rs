//! Native surface creation and routing.
use super::*;

unsafe extern "system" fn procedure(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_NCCALCSIZE if wparam.0 != 0 => return LRESULT(0),
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_SETCURSOR => {
            unsafe {
                if let Ok(cursor) = LoadCursorW(None, IDC_ARROW) {
                    SetCursor(Some(cursor));
                }
            }
            return LRESULT(1);
        }
        WM_ERASEBKGND => return LRESULT(1),
        // A card moved to a monitor at another DPI keeps the physical size the layout gave it: every
        // window is placed and painted at its monitor's scale (`monitor::info`), not at the suggested rect.
        WM_DPICHANGED => return LRESULT(0),
        _ => {}
    }
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const Route;
    if !ptr.is_null() {
        let route = unsafe { &*ptr };
        if message == WM_GETOBJECT
            && let Some(button) = &route.button
            && let Some(result) = button.get_object(wparam, lparam)
        {
            return result;
        }
        if matches!(
            message,
            WM_MOUSEMOVE
                | WM_MOUSEHOVER
                | WM_MOUSELEAVE
                | WM_LBUTTONDOWN
                | WM_LBUTTONUP
                | WM_MBUTTONDOWN
                | WM_RBUTTONUP
                | WM_CAPTURECHANGED
                | accessibility::INVOKE
        ) {
            let mut point = POINT::default();
            unsafe {
                // Fails only off the input desktop (lock or UAC screen), where no pointer
                // input reaches cards; the origin hits no card.
                let _ = GetCursorPos(&mut point);
            }
            if message == WM_MOUSEMOVE {
                unsafe {
                    let mut tracking = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        ..Default::default()
                    };
                    // Without it no WM_MOUSELEAVE arrives, but the frame loop's check_hover
                    // still notices the pointer leaving.
                    let _ = TrackMouseEvent(&mut tracking);
                }
                if route.part == Part::Chip {
                    // The chip's tooltip shows on Windows' hover message (`sill::tip::Hover`).
                    sill::tip::arm_hover(hwnd);
                }
            }
            if message == WM_LBUTTONDOWN {
                unsafe {
                    SetCapture(hwnd);
                }
            }
            INPUT.with(|q| {
                q.borrow_mut().push(Input {
                    index: route.index,
                    part: route.part,
                    message,
                    point,
                    time: Instant::now(),
                    generation: wparam.0,
                    invocation: (message == accessibility::INVOKE)
                        .then(|| Invocation::from_lparam(lparam))
                        .flatten(),
                })
            });
            unsafe {
                // Fails only when the controller is gone (shutdown) or its queue is full;
                // the input waits in INPUT for the next ACTIONS drain.
                let _ = PostMessageW(
                    Some(route.host),
                    crate::platform::messages::controller::ACTIONS,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
            // WM_CAPTURECHANGED is synchronous; let the button-up consume the press first.
            if message == WM_LBUTTONUP {
                unsafe {
                    // Fails only when this window no longer holds capture, the wanted state.
                    let _ = ReleaseCapture();
                }
            }
            return LRESULT(0);
        }
    }
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

/// Owns the pool's windows while `Host::new` builds it, so a failed step destroys every window
/// made so far (including the one a failing `create` just made). `release` hands them to the
/// finished `Host`, whose `Drop` destroys them.
#[derive(Default)]
pub(super) struct PendingWindows(Vec<HWND>);
impl PendingWindows {
    pub(super) fn release(&mut self) {
        self.0.clear();
    }
}
impl Drop for PendingWindows {
    fn drop(&mut self) {
        for hwnd in &self.0 {
            // SAFETY: pool construction failed, so no `Host` or slot owns these windows.
            unsafe {
                // Cleanup on an error path; the construction error is the one worth reporting.
                let _ = DestroyWindow(*hwnd);
            }
        }
    }
}

// GWLP_USERDATA holds these addresses while the vector grows during pool creation.
#[allow(clippy::vec_box)]
pub(super) fn create(
    index: usize,
    part: Part,
    host: HWND,
    routes: &mut Vec<Box<Route>>,
    pending: &mut PendingWindows,
) -> Result<HWND> {
    unsafe {
        let class = w!("DanteMartin.Banners.Surface");
        let module = GetModuleHandleW(None)?;
        let wc = WNDCLASSW {
            lpfnWndProc: Some(procedure),
            hInstance: module.into(),
            lpszClassName: class,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            ..Default::default()
        };
        RegisterClassW(&wc);
        let title = match part {
            Part::Card => w!("Banners card"),
            Part::Sheet => w!("Banners sheet"),
            Part::Chip => w!("Banners dismiss"),
            Part::Strip => w!("Banners edge"),
            Part::Gap => w!("Banners group gap"),
        };
        let layered = matches!(part, Part::Chip | Part::Strip | Part::Gap);
        let ex = WS_EX_NOACTIVATE
            | WS_EX_TOPMOST
            | WS_EX_TOOLWINDOW
            | if layered {
                WS_EX_LAYERED
            } else {
                WS_EX_NOREDIRECTIONBITMAP
            };
        let hwnd = CreateWindowExW(
            ex,
            class,
            title,
            WS_POPUP | if layered { WINDOW_STYLE(0) } else { WS_CAPTION },
            WARM_POSITION_PX,
            WARM_POSITION_PX,
            1,
            1,
            None,
            None,
            Some(module.into()),
            None,
        )?;
        pending.0.push(hwnd);
        if !layered {
            surface::configure_popup(hwnd)?;
        }
        if matches!(part, Part::Strip | Part::Gap) {
            SetLayeredWindowAttributes(
                hwnd,
                windows::Win32::Foundation::COLORREF(0),
                1,
                LWA_ALPHA,
            )?;
        }
        let button = if part == Part::Chip {
            Some(Rc::new(Button::chip(hwnd)?))
        } else {
            None
        };
        let route = Box::new(Route {
            index,
            part,
            host,
            button,
        });
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, (&*route as *const Route) as isize);
        routes.push(route);
        Ok(hwnd)
    }
}
