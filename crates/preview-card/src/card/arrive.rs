//! Content that arrives after its card opened (`Content::take_loaded`): a file that had to be fetched, a slow PDF or
//! SVG.

use peep_viewer::{Content, Gfx};

/// Wakes the card's loop, from any thread.
pub(super) type Wake = Box<dyn FnOnce() + Send>;

/// Puts what `content` stood in for in its place, once it has arrived. What arrives can be a stand-in itself (a
/// fetched SVG that is slow to draw), so its own slow work gets a `wake` too.
pub(super) fn take_arrived(content: &mut Box<dyn Content>, gfx: &Gfx, name: &str, wake: impl FnOnce() -> Wake) -> bool {
    let Some(mut arrived) = content.take_loaded(gfx) else { return false };
    arrived.set_name(name);
    arrived.start_loading(wake());
    *content = arrived;
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use peep_viewer::{Renderer, Size};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use windows::{
        Win32::{
            Graphics::Direct2D::ID2D1DeviceContext,
            System::Com::{COINIT_MULTITHREADED, CoInitializeEx},
        },
        core::Result,
    };

    /// A stand-in for `left` more stand-ins, which are done as soon as they are asked. Each runs its wake at once.
    struct StandIn {
        left: usize,
    }

    impl Content for StandIn {
        fn fit(&self, room: Size, _scale: f32) -> Size {
            room
        }
        fn draw(&mut self, _gfx: &Gfx, _dc: &ID2D1DeviceContext, _size: Size) -> Result<()> {
            Ok(())
        }
        fn start_loading(&mut self, wake: Wake) {
            wake();
        }
        fn take_loaded(&mut self, _gfx: &Gfx) -> Option<Box<dyn Content>> {
            let left = self.left.checked_sub(1)?;
            Some(Box::new(StandIn { left }))
        }
    }

    /// The fetched SVG's art used to wait for a look once a second, since nothing gave it a wake.
    #[test]
    fn a_stand_in_that_arrives_gets_a_wake_of_its_own() {
        // SAFETY: this test thread's apartment, which the graphics factories need.
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let gfx = Gfx::with(Renderer::Software).unwrap();
        let woken = Arc::new(AtomicUsize::new(0));
        let mut content: Box<dyn Content> = Box::new(StandIn { left: 2 });
        let mut arrivals = 0;
        while take_arrived(&mut content, &gfx, "a.svg", || {
            let woken = Arc::clone(&woken);
            Box::new(move || _ = woken.fetch_add(1, Ordering::Relaxed))
        }) {
            arrivals += 1;
        }
        assert_eq!((arrivals, woken.load(Ordering::Relaxed)), (2, 2));
    }
}
