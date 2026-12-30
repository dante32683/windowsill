//! A card's invokable buttons: the close chip, the expand zone, and the copy button.
//! Invocations go through the owning UI thread and carry the pooled surface's generation.
#![allow(non_snake_case, non_upper_case_globals)] // COM method names follow their native interfaces.

use banners::placement::PixelRect;
use std::sync::{
    Arc, Mutex, PoisonError,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use windows::{
    Win32::{
        Foundation::{COLORREF, HWND, LPARAM, LRESULT, S_OK, WPARAM},
        System::{LibraryLoader::GetModuleHandleW, Variant::VARIANT},
        UI::{Accessibility::*, Controls::WM_MOUSELEAVE, WindowsAndMessaging::*},
    },
    core::{
        BSTR, HRESULT, IUnknown, IUnknown_Vtbl, IUnknownImpl, Interface, Result, implement,
        interface, w,
    },
};

/// Posted to the card or chip HWND. WPARAM is the generation; LPARAM is [`Invocation`].
pub use super::messages::card::INVOKE;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(isize)]
pub enum Invocation {
    Dismiss = 0,
    Expand = 1,
    Copy = 2,
}
impl Invocation {
    const ALL: [Self; 3] = [Self::Dismiss, Self::Expand, Self::Copy];
    /// The button an `INVOKE` message's LPARAM names.
    pub fn from_lparam(lparam: LPARAM) -> Option<Self> {
        Self::ALL.into_iter().find(|i| *i as isize == lparam.0)
    }
    /// The name until `Button::set_name` gives another; the copy button's is always its label.
    const fn name(self) -> &'static str {
        match self {
            Self::Dismiss => "Dismiss notification",
            Self::Expand => "Show all",
            Self::Copy => "",
        }
    }
}

struct State {
    hwnd: isize,
    destination: isize,
    invocation: Invocation,
    /// Read on UI Automation's threads, written on the UI thread.
    name: Mutex<String>,
    generation: AtomicUsize,
    available: AtomicBool,
}

// The generated IRawElementProviderSimple trait requires a non-null IUnknown result.
// The native contract instead requires S_OK plus NULL for unsupported patterns, so
// keep that one interface's ABI explicit, using its existing, published IID.
#[interface("d6dd68d1-86fd-4332-8666-9abedea2d24c")]
unsafe trait SimpleProvider: IUnknown {
    fn ProviderOptions(&self, value: *mut ProviderOptions) -> HRESULT;
    fn GetPatternProvider(
        &self,
        pattern: UIA_PATTERN_ID,
        value: *mut *mut std::ffi::c_void,
    ) -> HRESULT;
    fn GetPropertyValue(&self, property: UIA_PROPERTY_ID, value: *mut VARIANT) -> HRESULT;
    fn HostRawElementProvider(&self, value: *mut *mut std::ffi::c_void) -> HRESULT;
}

#[implement(SimpleProvider, IInvokeProvider)]
struct Provider {
    state: Arc<State>,
}

impl State {
    fn name(&self) -> std::sync::MutexGuard<'_, String> {
        // A plain string can't be left half-written, so a poisoned lock still holds a good name.
        self.name.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl SimpleProvider_Impl for Provider_Impl {
    unsafe fn ProviderOptions(&self, value: *mut ProviderOptions) -> HRESULT {
        unsafe { value.write(ProviderOptions_ServerSideProvider) };
        S_OK
    }

    unsafe fn GetPatternProvider(
        &self,
        pattern: UIA_PATTERN_ID,
        value: *mut *mut std::ffi::c_void,
    ) -> HRESULT {
        unsafe { value.write(std::ptr::null_mut()) };
        if pattern == UIA_InvokePatternId {
            let provider = self.to_interface::<IInvokeProvider>();
            unsafe { value.write(provider.into_raw()) };
        }
        S_OK
    }

    unsafe fn GetPropertyValue(&self, property: UIA_PROPERTY_ID, value: *mut VARIANT) -> HRESULT {
        let result = match property {
            UIA_NamePropertyId => VARIANT::from(self.state.name().as_str()),
            UIA_ControlTypePropertyId => VARIANT::from(UIA_ButtonControlTypeId.0),
            UIA_IsKeyboardFocusablePropertyId => VARIANT::from(false),
            UIA_IsEnabledPropertyId => VARIANT::from(self.state.available.load(Ordering::Acquire)),
            UIA_IsControlElementPropertyId | UIA_IsContentElementPropertyId => VARIANT::from(true),
            _ => VARIANT::default(),
        };
        unsafe { value.write(result) };
        S_OK
    }

    unsafe fn HostRawElementProvider(&self, value: *mut *mut std::ffi::c_void) -> HRESULT {
        unsafe { value.write(std::ptr::null_mut()) };
        match unsafe { UiaHostProviderFromHwnd(HWND(self.state.hwnd as *mut _)) } {
            Ok(provider) => {
                unsafe { value.write(provider.into_raw()) };
                S_OK
            }
            Err(error) => error.into(),
        }
    }
}

impl IInvokeProvider_Impl for Provider_Impl {
    fn Invoke(&self) -> Result<()> {
        if self.state.available.load(Ordering::Acquire) {
            let generation = self.state.generation.load(Ordering::Acquire);
            unsafe {
                PostMessageW(
                    Some(HWND(self.state.destination as *mut _)),
                    INVOKE,
                    WPARAM(generation),
                    LPARAM(self.state.invocation as isize),
                )?;
            }
        }
        Ok(())
    }
}

/// UI-thread owner of one button provider; COM calls only read its atomic state.
pub struct Button {
    state: Arc<State>,
    provider: IRawElementProviderSimple,
}
impl Button {
    fn new(hwnd: HWND, destination: HWND, invocation: Invocation) -> Result<Self> {
        let state = Arc::new(State {
            hwnd: hwnd.0 as isize,
            destination: destination.0 as isize,
            invocation,
            name: Mutex::new(invocation.name().into()),
            generation: AtomicUsize::new(0),
            available: AtomicBool::new(false),
        });
        let provider: SimpleProvider = Provider {
            state: state.clone(),
        }
        .into();
        Ok(Self {
            state,
            provider: provider.cast()?,
        })
    }

    pub fn chip(hwnd: HWND) -> Result<Self> {
        Self::new(hwnd, hwnd, Invocation::Dismiss)
    }

    /// Call whenever the surface is shown, hidden, retired, or recycled.
    pub fn update(&self, generation: u64, available: bool) {
        self.state.available.store(false, Ordering::Release);
        self.state
            .generation
            .store(generation as usize, Ordering::Release);
        self.state.available.store(available, Ordering::Release);
    }

    fn set_name(&self, name: &str) {
        let mut current = self.state.name();
        if *current != name {
            name.clone_into(&mut current);
        }
    }

    /// Has a screen reader say `words`, the result of invoking this button.
    fn announce(&self, words: &str) {
        // SAFETY: the provider outlives the call, which only queues the event for listening clients.
        let raised = unsafe {
            UiaRaiseNotificationEvent(
                &self.provider,
                NotificationKind_ActionCompleted,
                NotificationProcessing_MostRecent,
                &BSTR::from(words),
                &BSTR::from("DanteMartin.Banners.CardButton"),
            )
        };
        if let Err(error) = raised {
            super::paths::log(&format!("announce a button's result: {error}"));
        }
    }

    /// Reject queued invokes after the owning surface has changed or disappeared.
    pub fn accepts(&self, generation: usize) -> bool {
        self.state.available.load(Ordering::Acquire)
            && self.state.generation.load(Ordering::Acquire) == generation
    }

    pub fn get_object(&self, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
        (lparam.0 as i32 == UiaRootObjectId).then(|| unsafe {
            UiaReturnRawElementProvider(
                HWND(self.state.hwnd as *mut _),
                wparam,
                lparam,
                &self.provider,
            )
        })
    }
}

/// A transparent child HWND supplies native UIA parentage for a button drawn on the card.
/// It passes all hit tests through to the existing card input implementation.
pub struct CardButton {
    hwnd: HWND,
    button: Box<Button>,
}
impl CardButton {
    pub fn new(card: HWND, invocation: Invocation) -> Result<Self> {
        unsafe {
            let module = GetModuleHandleW(None)?;
            let class = w!("DanteMartin.Banners.CardButton");
            let window_class = WNDCLASSW {
                lpfnWndProc: Some(zone_procedure),
                hInstance: module.into(),
                lpszClassName: class,
                ..Default::default()
            };
            RegisterClassW(&window_class);
            let hwnd = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE,
                class,
                w!("Banners button"),
                WS_CHILD,
                0,
                0,
                0,
                0,
                Some(card),
                None,
                Some(module.into()),
                None,
            )?;
            if let Err(error) = SetLayeredWindowAttributes(hwnd, COLORREF(0), 0, LWA_ALPHA) {
                // Cleanup on an error path; the original error is the one worth reporting.
                let _ = DestroyWindow(hwnd);
                return Err(error);
            }
            let button = match Button::new(hwnd, card, invocation) {
                Ok(button) => Box::new(button),
                Err(error) => {
                    // Cleanup on an error path; the original error is the one worth reporting.
                    let _ = DestroyWindow(hwnd);
                    return Err(error);
                }
            };
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, (&*button as *const Button) as isize);
            Ok(Self { hwnd, button })
        }
    }

    /// Bounds are in the card's client pixels; none hides the button.
    pub fn update(&self, generation: u64, bounds: Option<PixelRect>) -> Result<()> {
        let Some(rect) = bounds else {
            self.hide(generation);
            return Ok(());
        };
        self.button.update(generation, true);
        unsafe {
            SetWindowPos(
                self.hwnd,
                None,
                rect.x,
                rect.y,
                rect.width,
                rect.height,
                SWP_NOACTIVATE | SWP_NOZORDER | SWP_SHOWWINDOW,
            )
        }
    }

    /// Hides the zone and rejects its queued invokes; hiding cannot fail.
    pub fn hide(&self, generation: u64) {
        self.button.update(generation, false);
        unsafe {
            // Returns the previous visibility, not an error.
            let _ = ShowWindow(self.hwnd, SW_HIDE);
        }
    }

    pub fn accepts(&self, generation: usize) -> bool {
        self.button.accepts(generation)
    }
    pub fn set_name(&self, name: &str) {
        self.button.set_name(name);
    }
    pub fn announce(&self, words: &str) {
        self.button.announce(words);
    }
}
impl Drop for CardButton {
    fn drop(&mut self) {
        self.button.state.available.store(false, Ordering::Release);
        unsafe {
            // Drop has no caller to report to; the window dies with its parent card anyway.
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

unsafe extern "system" fn zone_procedure(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_NCHITTEST => return LRESULT(HTTRANSPARENT as isize),
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_ERASEBKGND => return LRESULT(1),
        WM_MOUSEMOVE | WM_MOUSELEAVE => {
            if let Ok(parent) = unsafe { GetParent(hwnd) } {
                unsafe {
                    PostMessageW(Some(parent), message, wparam, lparam).ok();
                }
            }
        }
        WM_GETOBJECT => {
            let button = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const Button;
            if !button.is_null()
                && let Some(result) = unsafe { &*button }.get_object(wparam, lparam)
            {
                return result;
            }
        }
        _ => {}
    }
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}
