//! The crossfade on a real compositor, read back with Windows Graphics Capture of the tree's root visual: the
//! pictures are rows of flat patches (straight color and alpha) over a solid backdrop, and the test compares what
//! the compositor shows with the source-over math. Run in a signed-in session (`desktop_`).

use super::*;
use std::time::{Duration, Instant};
use windows::{
    Graphics::{
        Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem},
        DirectX::Direct3D11::IDirect3DDevice,
    },
    UI::Composition::Visual,
    Win32::{
        Foundation::{POINT, RECT},
        Graphics::{
            Direct2D::{Common::D2D_RECT_F, ID2D1DeviceContext},
            Direct3D11::{
                D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
                ID3D11Device, ID3D11Texture2D,
            },
            Dxgi::IDXGIDevice,
        },
        System::{
            Com::{COINIT_APARTMENTTHREADED, CoInitializeEx},
            WinRT::{
                Composition::ICompositionDrawingSurfaceInterop,
                CreateDispatcherQueueController, DQTAT_COM_NONE, DQTYPE_THREAD_CURRENT,
                Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess},
                DispatcherQueueOptions,
            },
        },
        UI::WindowsAndMessaging::{
            CreateWindowExW, DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, TranslateMessage, WINDOW_EX_STYLE, WS_POPUP,
        },
    },
    core::w,
};

/// The backdrop under the pictures: the Smoke glass's dark gray as a solid fill.
const GRAY: f32 = 44.0 / 255.0;
/// One patch's side, and how many patches a picture has.
const PATCH: i32 = 32;
/// Straight color (0-255) and alpha of each patch: black and the alpha photo's ring green at two coverages, a
/// bright ring, the photo's opaque middle, and nothing.
const PATCHES: [([f32; 3], f32); 8] = [
    ([0.0, 0.0, 0.0], 0.5),
    ([0.0, 0.0, 0.0], 0.25),
    ([91.0, 127.0, 92.0], 0.5),
    ([91.0, 127.0, 92.0], 0.25),
    ([255.0, 255.0, 255.0], 0.5),
    ([119.0, 152.0, 124.0], 1.0),
    ([0.0, 0.0, 0.0], 0.0),
    ([200.0, 220.0, 200.0], 0.5),
];
/// How long a frame may take to reach the capture.
const FRAME_WAIT: Duration = Duration::from_secs(3);
/// How long the compositor gets to commit a change before it is captured.
const SETTLE: Duration = Duration::from_millis(250);

struct Bench {
    _queue: windows::System::DispatcherQueueController,
    _gfx: Gfx,
    capture_d3d: ID3D11Device,
    capture_device: IDirect3DDevice,
    tree: Tree,
    card: Px,
}

/// Runs the thread's messages (the compositor commits through its dispatcher queue) for `time`.
fn pump(time: Duration) {
    let end = Instant::now() + time;
    while Instant::now() < end {
        let mut msg = MSG::default();
        // SAFETY: a plain message loop on this thread, over a live MSG.
        unsafe {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

impl Bench {
    fn new() -> Result<Bench> {
        // SAFETY: COM and a dispatcher queue for this test's thread, which the viewer's device and a compositor need.
        let queue = unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            CreateDispatcherQueueController(DispatcherQueueOptions {
                dwSize: size_of::<DispatcherQueueOptions>() as u32,
                threadType: DQTYPE_THREAD_CURRENT,
                apartmentType: DQTAT_COM_NONE,
            })?
        };
        let gfx = Gfx::new()?;
        let card = Px { x: 0, y: 0, w: PATCH * PATCHES.len() as i32, h: PATCH };
        // A hidden window to target: the capture reads the root visual, not the screen.
        // SAFETY: a plain popup of a system class, never shown, destroyed with the thread.
        let render = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("crossfade test"),
                WS_POPUP,
                0,
                0,
                card.w,
                card.h,
                None,
                None,
                None,
                None,
            )?
        };
        let tree = Tree::new(render, &gfx, Backdrop::Solid(D2D1_COLOR_F { r: GRAY, g: GRAY, b: GRAY, a: 1.0 }), 1.0)?;
        tree.place(card, RECT { left: 0, top: 0, right: card.w, bottom: card.h }, true, 1.0)?;
        tree.root.SetOpacity(1.0)?;
        let capture_d3d = sill::gfx::d3d_device(sill::gfx::Renderer::Hardware, Default::default())?;
        // SAFETY: wraps the live Direct3D device for WinRT.
        let capture_device: IDirect3DDevice =
            unsafe { CreateDirect3D11DeviceFromDXGIDevice(&capture_d3d.cast::<IDXGIDevice>()?)?.cast()? };
        Ok(Bench { _queue: queue, _gfx: gfx, capture_d3d, capture_device, tree, card })
    }

    /// Sizes the front surface to the card and draws `patches` on it.
    fn draw(&self, patches: &[([f32; 3], f32)]) -> Result<()> {
        self.tree.resize_surface(self.card)?;
        // SAFETY: BeginDraw and EndDraw bracket the drawing on this thread.
        unsafe {
            let interop: ICompositionDrawingSurfaceInterop = self.tree.surface().cast()?;
            let mut offset = POINT::default();
            let dc: ID2D1DeviceContext = interop.BeginDraw(None, &mut offset)?;
            dc.Clear(Some(&D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.0, a: 0.0 }));
            for (i, (rgb, a)) in patches.iter().enumerate() {
                let color = D2D1_COLOR_F { r: rgb[0] / 255.0, g: rgb[1] / 255.0, b: rgb[2] / 255.0, a: *a };
                let brush = dc.CreateSolidColorBrush(&color, None)?;
                let left = (offset.x + i as i32 * PATCH) as f32;
                let top = offset.y as f32;
                dc.FillRectangle(&D2D_RECT_F { left, top, right: left + PATCH as f32, bottom: top + PATCH as f32 }, &brush);
            }
            interop.EndDraw()?;
        }
        self.tree.mark_drawn();
        Ok(())
    }

    /// Gives the root and its clip `times` the card's size, as a morph's frame does.
    fn stretch(&self, times: i32) -> Result<()> {
        let size = Vector2 { X: (self.card.w * times) as f32, Y: (self.card.h * times) as f32 };
        self.tree.root.SetSize(size)?;
        self.tree.card_shape.SetSize(size)
    }

    /// The color at the middle of each patch, as the compositor draws the root now at `times` the card's size.
    fn read(&self, times: i32) -> Result<Vec<[f32; 3]>> {
        pump(SETTLE);
        let item = GraphicsCaptureItem::CreateFromVisual(&self.tree.root.cast::<Visual>()?)?;
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &self.capture_device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            1,
            item.Size()?,
        )?;
        let session = pool.CreateCaptureSession(&item)?;
        let _ = session.SetIsBorderRequired(false);
        session.StartCapture()?;
        let end = Instant::now() + FRAME_WAIT;
        let frame = loop {
            if let Ok(frame) = pool.TryGetNextFrame() {
                break frame;
            }
            assert!(Instant::now() < end, "no captured frame in {FRAME_WAIT:?}");
            pump(Duration::from_millis(10));
        };
        // SAFETY: the frame's texture is copied to a CPU-readable one on the capture device and mapped while read.
        let colors = unsafe {
            let texture: ID3D11Texture2D = frame.Surface()?.cast::<IDirect3DDxgiInterfaceAccess>()?.GetInterface()?;
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            texture.GetDesc(&mut desc);
            desc.Usage = D3D11_USAGE_STAGING;
            desc.BindFlags = 0;
            desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            desc.MiscFlags = 0;
            let mut staging = None;
            self.capture_d3d.CreateTexture2D(&desc, None, Some(&mut staging))?;
            let staging = staging.expect("CreateTexture2D fills the texture whenever it returns Ok");
            let context = self.capture_d3d.GetImmediateContext()?;
            context.CopyResource(&staging, &texture);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            let bytes = std::slice::from_raw_parts(mapped.pData as *const u8, (mapped.RowPitch * desc.Height) as usize);
            let (patch, times) = (PATCH as usize, times as usize);
            let y = patch / 2 * times;
            let colors = (0..PATCHES.len())
                .map(|i| {
                    let at = y * mapped.RowPitch as usize + (i * patch + patch / 2) * times * 4;
                    [f32::from(bytes[at + 2]), f32::from(bytes[at + 1]), f32::from(bytes[at])]
                })
                .collect();
            context.Unmap(&staging, 0);
            colors
        };
        let _ = session.Close();
        let _ = pool.Close();
        Ok(colors)
    }
}

/// `top` (straight color 0-255, alpha) over the opaque color `under`, source-over in sRGB values: what the
/// compositor shows for a resting picture (measured within a level, 2026-11-23; linear light was 7-40 levels off).
fn over(top: ([f32; 3], f32), under: [f32; 3]) -> [f32; 3] {
    std::array::from_fn(|c| top.0[c] * top.1 + under[c] * (1.0 - top.1))
}

/// The new picture: other colors, other coverages, two patches the same as the old one's, and one going from
/// transparent to opaque.
const NEW_PATCHES: [([f32; 3], f32); 8] = [
    ([0.0, 0.0, 0.0], 0.5),
    ([255.0, 255.0, 255.0], 0.75),
    ([91.0, 127.0, 92.0], 0.5),
    ([200.0, 60.0, 40.0], 0.25),
    ([0.0, 0.0, 0.0], 0.5),
    ([119.0, 152.0, 124.0], 0.5),
    ([30.0, 90.0, 200.0], 1.0),
    ([200.0, 220.0, 200.0], 0.25),
];
/// Levels a captured channel may differ from the math: rounding in the surface, the mix, and the composite.
const TOLERANCE: f32 = 2.0;

fn assert_near(seen: &[[f32; 3]], want: impl Fn(usize) -> [f32; 3], what: &str) {
    for (i, got) in seen.iter().enumerate() {
        let want = want(i);
        for c in 0..3 {
            assert!(
                (got[c] - want[c]).abs() <= TOLERANCE,
                "{what}: patch {i} {PATCHES:?}[{i}] -> {NEW_PATCHES:?}[{i}], channel {c}: saw {got:?}, want {want:?}"
            );
        }
    }
}

/// Every frame of a crossfade is the lerp of the two resting pictures over the backdrop, pixel for pixel: no ring
/// lighter or darker than both, as stacking the old sprite over the new one gave (`blend`). Checked at the fade's
/// start, middle, and end, stretched as a morph stretches it, and after the fade hands over to the new sprite.
#[test]
fn desktop_a_crossfade_lies_between_its_two_pictures() -> Result<()> {
    let mut bench = Bench::new()?;
    let gray = [GRAY * 255.0; 3];
    let lerp = |i: usize, old_share: f32| -> [f32; 3] {
        let (old, new) = (over(PATCHES[i], gray), over(NEW_PATCHES[i], gray));
        std::array::from_fn(|c| old[c] * old_share + new[c] * (1.0 - old_share))
    };
    bench.draw(&PATCHES)?;
    assert_near(&bench.read(1)?, |i| lerp(i, 1.0), "resting old picture");
    assert!(bench.tree.begin_crossfade()?);
    bench.draw(&NEW_PATCHES)?;
    for share in [1.0, 0.5, 0.25, 0.0] {
        blend::set_shares(bench.tree.fade(), share)?;
        assert_near(&bench.read(1)?, |i| lerp(i, share), &format!("old share {share}"));
    }
    // A morph stretches both pictures with the frame.
    blend::set_shares(bench.tree.fade(), 0.5)?;
    bench.stretch(2)?;
    assert_near(&bench.read(2)?, |i| lerp(i, 0.5), "stretched to twice the size");
    bench.stretch(1)?;
    bench.tree.release_outgoing()?;
    assert_near(&bench.read(1)?, |i| lerp(i, 0.0), "resting new picture");
    Ok(())
}
