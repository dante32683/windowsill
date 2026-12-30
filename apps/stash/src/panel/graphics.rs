//! The panel's drawing device and composition tree, kept together so an idle release drops all of it at once.

use super::*;

/// Keep every reference to the drawing device in one disposable ownership group.
pub(super) struct PanelGraphics {
    pub(super) compositor: Compositor,
    pub(super) _target: DesktopWindowTarget,
    /// The whole window: the panel's shadow and, over it, its body. The hide fades it, shadow and all.
    pub(super) root: ContainerVisual,
    /// The panel itself (glass and drawing) with its shadow, built for the current scale by `set_scale`.
    pub(super) body: Option<sill::shadow::Body>,
    pub(super) device: CompositionGraphicsDevice,
    pub(super) surface: CompositionDrawingSurface,
}

impl PanelGraphics {
    pub(super) fn new(hwnd: HWND) -> Result<Self> {
        let compositor = Compositor::new()?;
        let target = unsafe { compositor.cast::<ICompositorDesktopInterop>()?.CreateDesktopWindowTarget(hwnd, false)? };
        let root = compositor.CreateContainerVisual()?;
        target.SetRoot(&root)?;
        let device = graphics_device(&compositor)?;
        let surface = device.CreateDrawingSurface(
            Size { Width: 1.0, Height: 1.0 },
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            DirectXAlphaMode::Premultiplied,
        )?;
        Ok(Self { compositor, _target: target, root, body: None, device, surface })
    }
}

impl Drop for PanelGraphics {
    fn drop(&mut self) {
        // Close the desktop target before creating another target for this HWND on a cold open.
        // Cleanup is best effort: ordinary COM releases still run if an explicit Close fails.
        let _ = self._target.Close();
        let _ = self.surface.Close();
        let _ = self.device.Close();
        let _ = self.root.Close();
        let _ = self.compositor.Close();
    }
}
