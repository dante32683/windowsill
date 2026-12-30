//! Graphics have the popup's visible lifetime, plus a short warm-reopen grace.
use super::*;

pub(super) struct Graphics {
    pub(super) compositor: Compositor,
    _target: DesktopWindowTarget,
    /// The whole window: the popup's shadow and, over it, its body. The close fades it, shadow and all.
    pub(super) root: ContainerVisual,
    /// The popup itself (glass and drawing) with its shadow, built for the current scale by `set_scale`.
    pub(super) body: Option<sill::shadow::Body>,
    pub(super) device: CompositionGraphicsDevice,
    pub(super) surface: CompositionDrawingSurface,
    pub(super) text: Text,
}

impl Graphics {
    pub(super) fn new(hwnd: HWND) -> Result<Self> {
        let compositor = Compositor::new()?;
        let root = compositor.CreateContainerVisual()?;
        let device = surface::graphics_device(&compositor)?;
        let surface = device.CreateDrawingSurface(
            Size {
                Width: 1.0,
                Height: 1.0,
            },
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            DirectXAlphaMode::Premultiplied,
        )?;
        let text = Text::new()?;
        // Create the HWND attachment last. Every earlier failure leaves the
        // window unattached, so the next open can retry with a fresh compositor.
        let desktop: ICompositorDesktopInterop = compositor.cast()?;
        let target: DesktopWindowTarget =
            unsafe { desktop.CreateDesktopWindowTarget(hwnd, false)? };
        if let Err(error) = target.SetRoot(&root) {
            // A failed attachment must still release the native HWND target.
            // Preserve the original attachment failure even if cleanup also fails.
            let _ = target.Close();
            return Err(error.into());
        }
        Ok(Self {
            compositor,
            _target: target,
            root,
            body: None,
            device,
            surface,
            text,
        })
    }
}

impl Drop for Graphics {
    fn drop(&mut self) {
        // Close the HWND target explicitly so its composition references cannot
        // keep the old device alive or prevent a new target on the next open.
        // Close is best effort during teardown: a lost device may reject it, and
        // every remaining object still needs its own close attempt.
        let _ = self._target.Close();
        let _ = self.surface.Close();
        let _ = self.device.Close();
        let _ = self.root.Close();
        let _ = self.compositor.Close();
    }
}

impl Popup {
    /// A device or popup-operation failure must not take down the resident host.
    /// Hiding also invalidates reveal callbacks; the next open rebuilds the tree.
    pub(super) fn recover_graphics_error(&mut self, error: &anyhow::Error) {
        log(&format!(
            "popup failed; will rebuild on next open: {error:#}"
        ));
        self.hide();
        // Recovery releases immediately, so cancel the grace timer installed by
        // hide along with status/scroll timers for the abandoned frame.
        unsafe {
            // The abandoned one-shot timers may already have fired; cancellation is idempotent.
            let _ = KillTimer(Some(self.hwnd), IDLE_TIMER);
            let _ = KillTimer(Some(self.hwnd), SEARCHING_TIMER);
            let _ = KillTimer(Some(self.hwnd), INDICATOR_TIMER);
        }
        self.idle_deadline = None;
        self.discard_graphics();
    }

    pub(super) fn graphics(&self) -> Result<&Graphics> {
        self.graphics.as_ref().context("Scout graphics are asleep")
    }

    pub(super) fn schedule_idle_release(&mut self) {
        self.idle_deadline = Some(Instant::now() + IDLE_GRAPHICS_DELAY);
        // If Windows cannot allocate a timer, the host remains usable and just
        // keeps its warm graphics until a later event checks the deadline.
        unsafe {
            SetTimer(
                Some(self.hwnd),
                IDLE_TIMER,
                IDLE_GRAPHICS_DELAY.as_millis() as u32,
                None,
            );
        }
    }

    pub(super) fn release_expired_graphics(&mut self) {
        let Some(deadline) = self.idle_deadline else {
            return;
        };
        if self.visible || self.revealing {
            return;
        }
        let now = Instant::now();
        if now < deadline {
            // WM_TIMER can arrive early or already be queued when the deadline changes.
            unsafe {
                SetTimer(
                    Some(self.hwnd),
                    IDLE_TIMER,
                    deadline.duration_since(now).as_millis() as u32 + 1,
                    None,
                );
            }
            return;
        }
        self.idle_deadline = None;
        self.discard_graphics();
        let memory = sill::memory::finish_idle_release();
        if !hotkey::hook_installed() {
            sill::memory::trim_working_set();
        }
        log("idle graphics released");
        log(&memory);
    }

    pub(super) fn discard_graphics(&mut self) {
        // GPU/icon caches can go cold without forgetting the search return location.
        self.drop_previews();
        self.icon_loader.release_cache();
        self.icons = icon_loader::Cache::new(icon_loader::GPU_CACHE_ENTRIES);
        self.pending_icons = HashMap::new();
        // Keep the small search model through idle graphics release. The next open applies
        // the freshly read retention policy, including edits made while Scout was hidden.
        // The tooltip drew on these graphics.
        self.more_tip.hide();
        self.graphics = None;
        self.scale = 0.0;
        self.timer = false;
    }
}
