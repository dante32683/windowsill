//! Page sizes of a PDF, measured after the preview is already up. The card is sized from the first page alone;
//! a worker thread reads every other page's size and sends it back, and until a page's size arrives it is laid out
//! at the first page's shape and left unrendered. Each message carries the generation of the document it was
//! measured for, so a result that outlives its document is dropped instead of applied to another one.

use std::{
    ops::Deref,
    sync::{
        Arc,
        atomic::{AtomicU64, AtomicUsize, Ordering},
        mpsc,
    },
};
use windows::Data::Pdf::PdfDocument;

/// Height divided by width for a page of `width` by `height` points. A page with no size is treated as A4 portrait.
pub(crate) fn aspect_of(width: f32, height: f32) -> f32 {
    if width > 0.0 && height > 0.0 { height / width } else { std::f32::consts::SQRT_2 }
}

/// One page's measured shape, tagged with the document it belongs to.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Measured {
    pub generation: u64,
    pub index: usize,
    pub aspect: f32,
    /// The page's shown width in points, or 0 when it couldn't be read.
    pub width: f32,
}

/// A new number for every opened document, so nothing measured for an earlier one can be mistaken for this one.
pub(crate) fn next_generation() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Points per DIP: `PdfPage::Size` is in DIPs (1/96 inch), and a PDF point is 1/72 inch.
pub(crate) const POINTS_PER_DIP: f32 = 72.0 / 96.0;

/// Each page's height divided by its width, and which of them have really been measured.
pub(crate) struct Aspects {
    generation: u64,
    values: Vec<f32>,
    measured: Vec<bool>,
    /// Each page's shown width in points (after its rotation), 0 until measured or when it couldn't be read.
    widths: Vec<f32>,
}

impl Deref for Aspects {
    type Target = [f32];
    fn deref(&self) -> &[f32] {
        &self.values
    }
}

impl Aspects {
    /// `count` pages of the first page's shape, with only the first one measured; it is `first_width` points wide.
    pub fn new(generation: u64, count: usize, first: f32, first_width: f32) -> Aspects {
        let mut measured = vec![false; count];
        let mut widths = vec![0.0; count];
        if let (Some(first_page), Some(width)) = (measured.first_mut(), widths.first_mut()) {
            *first_page = true;
            *width = first_width;
        }
        Aspects { generation, values: vec![first; count], measured, widths }
    }

    /// Page `index`'s shown size in points, once it is measured and known.
    pub fn points(&self, index: usize) -> Option<(f32, f32)> {
        let width = *self.widths.get(index)?;
        (self.is_measured(index) && width > 0.0).then(|| (width, width * self.values[index]))
    }

    pub fn is_measured(&self, index: usize) -> bool {
        self.measured.get(index).copied().unwrap_or(false)
    }

    pub fn complete(&self) -> bool {
        self.measured.iter().all(|m| *m)
    }

    /// Gives up on measuring: every page keeps the first page's shape and counts as measured.
    pub fn accept_placeholders(&mut self) {
        self.measured.fill(true);
    }

    /// Applies a result. Returns true if it changed a page's shape; a stale, repeated, or out-of-range result
    /// changes nothing.
    pub fn apply(&mut self, result: Measured) -> bool {
        if result.generation != self.generation || result.index >= self.values.len() || self.is_measured(result.index) {
            return false;
        }
        self.measured[result.index] = true;
        self.widths[result.index] = result.width;
        let changed = (self.values[result.index] - result.aspect).abs() > f32::EPSILON;
        self.values[result.index] = result.aspect;
        changed
    }
}

/// The worker's results and a count of them that is cheap to read from `due`.
pub(crate) struct Measurer {
    results: mpsc::Receiver<Measured>,
    sent: Arc<AtomicUsize>,
    received: usize,
}

impl Measurer {
    /// Starts measuring pages `1..count` of `doc` (page 0 is known). A page that can't be read keeps `placeholder`.
    /// None if the thread can't start.
    pub fn spawn(doc: PdfDocument, generation: u64, count: u32, placeholder: f32) -> Option<Measurer> {
        let (tx, results) = mpsc::channel();
        let sent = Arc::new(AtomicUsize::new(0));
        let worker_sent = Arc::clone(&sent);
        std::thread::Builder::new()
            .name("peep-pdf-sizes".into())
            .spawn(move || {
                for index in 1..count {
                    let size = doc.GetPage(index).and_then(|page| page.Size()).ok();
                    let aspect = size.map_or(placeholder, |size| aspect_of(size.Width, size.Height));
                    let width = size.map_or(0.0, |size| size.Width.max(0.0) * POINTS_PER_DIP);
                    // A closed receiver means the preview ended, so there is nobody left to measure for.
                    if tx.send(Measured { generation, index: index as usize, aspect, width }).is_err() {
                        return;
                    }
                    worker_sent.fetch_add(1, Ordering::Release);
                }
            })
            .ok()?;
        Some(Measurer { results, sent, received: 0 })
    }

    /// True when results are waiting to be applied.
    pub fn has_news(&self) -> bool {
        self.sent.load(Ordering::Acquire) > self.received
    }

    /// Applies everything that has arrived. Returns true if any page's shape changed.
    pub fn drain(&mut self, aspects: &mut Aspects) -> bool {
        let mut changed = false;
        while let Ok(result) = self.results.try_recv() {
            self.received += 1;
            changed |= aspects.apply(result);
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unmeasured_pages_take_the_first_pages_shape() {
        let a = Aspects::new(1, 3, 1.5, 100.0);
        assert_eq!(&*a, &[1.5, 1.5, 1.5]);
        assert!(a.is_measured(0) && !a.is_measured(1) && !a.is_measured(2));
        assert!(!a.complete());
        assert!(Aspects::new(1, 0, 1.5, 100.0).complete());
    }

    #[test]
    fn results_for_another_document_are_dropped() {
        let mut a = Aspects::new(7, 2, 1.5, 100.0);
        assert!(!a.apply(Measured { generation: 6, index: 1, aspect: 0.5, width: 100.0 }));
        assert_eq!(a[1], 1.5);
        assert!(!a.is_measured(1));
        assert!(a.apply(Measured { generation: 7, index: 1, aspect: 0.5, width: 100.0 }));
        assert_eq!(a[1], 0.5);
        assert!(a.complete());
    }

    #[test]
    fn repeated_and_out_of_range_results_change_nothing() {
        let mut a = Aspects::new(1, 2, 1.5, 100.0);
        assert!(a.apply(Measured { generation: 1, index: 1, aspect: 1.0, width: 100.0 }));
        assert!(!a.apply(Measured { generation: 1, index: 1, aspect: 2.0, width: 100.0 }));
        assert!(!a.apply(Measured { generation: 1, index: 0, aspect: 2.0, width: 100.0 }));
        assert!(!a.apply(Measured { generation: 1, index: 9, aspect: 2.0, width: 100.0 }));
        assert_eq!(&*a, &[1.5, 1.0]);
    }

    #[test]
    fn a_page_shaped_like_the_placeholder_is_measured_without_changing_the_layout() {
        let mut a = Aspects::new(1, 2, 1.5, 100.0);
        assert!(!a.apply(Measured { generation: 1, index: 1, aspect: 1.5, width: 100.0 }));
        assert!(a.is_measured(1));
    }

    #[test]
    fn giving_up_marks_every_page_measured() {
        let mut a = Aspects::new(1, 3, 1.5, 100.0);
        a.accept_placeholders();
        assert!(a.complete());
    }

    #[test]
    fn page_sizes_in_points_are_known_once_measured() {
        let mut a = Aspects::new(1, 3, 1.5, 400.0);
        assert_eq!(a.points(0), Some((400.0, 600.0)));
        assert_eq!(a.points(1), None, "not measured yet");
        assert!(a.apply(Measured { generation: 1, index: 1, aspect: 0.5, width: 800.0 }));
        assert_eq!(a.points(1), Some((800.0, 400.0)));
        a.apply(Measured { generation: 1, index: 2, aspect: 1.5, width: 0.0 });
        assert_eq!(a.points(2), None, "a page whose size couldn't be read has no size");
        assert_eq!(a.points(9), None);
    }

    #[test]
    fn generations_are_unique() {
        assert_ne!(next_generation(), next_generation());
    }

    #[test]
    fn pages_without_a_size_are_a4_portrait() {
        assert_eq!(aspect_of(0.0, 100.0), std::f32::consts::SQRT_2);
        assert_eq!(aspect_of(100.0, 150.0), 1.5);
    }
}
