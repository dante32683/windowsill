//! A document's local images. Their sizes are read as they are laid out; their pixels are decoded on the image
//! viewer's workers (`image/decode.rs`) when the view reaches them or is about to, and let go once it has left them,
//! so a document of any number of images holds only what is on screen and just ahead. The layout refers to a picture
//! by its index here, which outlives the layout: laying the document out again (a new width, the syntax colors)
//! keeps the bitmaps.

use super::layout::{Item, Kind};
use super::size_read::SizeRead;
use super::*;
use crate::image::decode::{self, Pixels};
use windows::Win32::Graphics::Imaging::WICBitmapTransformRotate0;

/// The largest file decoded for one image: a photo collection's biggest, not a poster scan.
const SOURCE_BYTES: u64 = 32 * 1024 * 1024;
/// The most that decoded images may hold beyond the ones in view. Those in view are never refused: the view and
/// `MARKDOWN_IMAGE_MAX_H` bound them.
const CACHE_BYTES: u64 = 32 * 1024 * 1024;
// Bound scaled output, not source dimensions; WIC scales before allocating the bitmap.
const MAX_PIXELS: u64 = 16 * 1024 * 1024;
/// Images per document. Each costs a header read on the card's thread while the document is laid out, and then only
/// its path and size.
const MAX_COUNT: usize = 128;
// DXGI_FORMAT_B8G8R8A8_UNORM stores four one-byte channels.
const BGRA_BYTES_PER_PIXEL: u64 = 4;
/// Images loaded ahead of the view in the direction it last scrolled, however slowly it moves (cohesion rule 14).
const AHEAD_MIN: usize = 2;
/// How long the first draw waits for the images in view, so a card opens with them drawn (cohesion rule 1): the PDF
/// viewer's budget for its first page.
const FIRST_WAIT: Duration = Duration::from_millis(style::PDF_FIRST_PAGE_WAIT_MS);

/// How often a document looks for a size whose wake its host's queue refused.
const WAKE_MISSED_LOOK: Duration = Duration::from_secs(1);

/// Why an image can't be shown, decided once per file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Refused {
    Unreadable,
    Large,
    PastCount,
}

impl Refused {
    pub(super) fn label(self) -> String {
        match self {
            Refused::Unreadable => "Couldn't load image".into(),
            Refused::Large => "Large image omitted".into(),
            Refused::PastCount => format!("Image omitted after the first {MAX_COUNT}"),
        }
    }
}

struct Picture {
    path: PathBuf,
    /// Its size in pixels; None for a file that has to be fetched first (`waiting::needs_wait`), until it has been in
    /// view and `SizeRead` has answered.
    size: Option<(u32, u32)>,
    /// The bitmap and the width it was decoded for.
    shown: Option<(ID2D1Bitmap1, u32)>,
    pending: Option<decode::Pending>,
    /// Why the file couldn't be shown: it isn't tried again until the document is opened again.
    failed: Option<Refused>,
}

/// What to draw in an image's place.
pub(super) enum Look<'a> {
    Bitmap(&'a ID2D1Bitmap1),
    /// Still decoding: its place shows as a quiet panel.
    Waiting,
    /// Its file is being fetched, which can take long enough to say so.
    Fetching,
    Failed(Refused),
}

/// An image the view shows or is heading for, `px` screen pixels wide.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Wanted {
    picture: usize,
    px: u32,
    in_view: bool,
}

#[derive(Default)]
pub(super) struct Pictures {
    list: Vec<Picture>,
    /// What each file became, so a file used twice, or laid out again, is read once.
    known: HashMap<PathBuf, std::result::Result<usize, Refused>>,
    /// Every decode worker was busy with another card's picture: when to ask again.
    ask_again: Option<Instant>,
    /// The file being fetched for its size, one at a time per document.
    reading: Option<SizeRead>,
    /// The first draw has waited (`FIRST_WAIT`).
    opened: bool,
    /// Counts the bitmaps and sizes that landed, so a sliding page drawn without one is drawn again
    /// (`Slide::revision`).
    pub(super) landed: u64,
}

impl Pictures {
    /// The picture at `path` and its size in pixels, reading its header the first time. A file that has to be fetched
    /// isn't opened here, on the card's thread: it has no size until `take_size` gives it one.
    pub(super) fn add(
        &mut self,
        wic: &IWICImagingFactory,
        path: PathBuf,
    ) -> std::result::Result<(usize, Option<(u32, u32)>), Refused> {
        let known = match self.known.get(&path) {
            Some(known) => *known,
            None if self.list.len() >= MAX_COUNT => return Err(Refused::PastCount),
            None => {
                let size = if crate::waiting::needs_wait(&path).is_some() { Ok(None) } else { read_size(wic, &path).map(Some) };
                let read = size.map(|size| {
                    self.list.push(Picture { path: path.clone(), size, shown: None, pending: None, failed: None });
                    self.list.len() - 1
                });
                self.known.insert(path, read);
                read
            }
        };
        known.map(|picture| (picture, self.list[picture].size))
    }

    /// The picture whose size has come in, and the size, for the layout to make room for (`Laid::resize_picture`).
    pub(super) fn take_size(&mut self, notes: &mut Vec<String>) -> Option<(usize, (u32, u32))> {
        let read = self.reading.as_ref()?;
        let (index, answer) = (read.picture, read.take()?);
        self.reading = None;
        self.landed += 1;
        let picture = &mut self.list[index];
        match answer {
            Ok(size) => {
                picture.size = Some(size);
                Some((index, size))
            }
            Err(refused) => {
                notes.push(format!("markdown: couldn't show {}: {}", picture.path.display(), refused.label()));
                picture.failed = Some(refused);
                None
            }
        }
    }

    /// Takes in finished decodes, lets go of the pictures not in `wanted`, and asks for the missing ones, in order.
    pub(super) fn work(&mut self, dc: &ID2D1DeviceContext, wanted: &[Wanted], notes: &mut Vec<String>) -> Result<()> {
        for picture in &mut self.list {
            if let Some((width, answer)) = picture.pending.as_ref().and_then(|p| p.take().map(|answer| (p.width, answer))) {
                picture.pending = None;
                self.landed += u64::from(picture.land(dc, width, answer, notes)?);
            }
        }
        let keep = |index: usize| wanted.iter().any(|w| w.picture == index);
        for (index, picture) in self.list.iter_mut().enumerate() {
            if !keep(index) {
                picture.shown = None;
                // The worker finishes the one it is on and drops it.
                picture.pending = None;
            }
        }
        self.ask_again = None;
        let mut used = 0;
        for want in wanted {
            let picture = &mut self.list[want.picture];
            let Some(size) = picture.size else {
                // Only an image in view: one nobody scrolled to is never downloaded.
                if want.in_view && picture.failed.is_none() && self.reading.is_none() {
                    match SizeRead::start(want.picture, picture.path.clone()) {
                        Ok(read) => self.reading = Some(read),
                        Err(error) => {
                            notes.push(format!("markdown: an image's size reader didn't start: {error}"));
                            picture.failed = Some(Refused::Unreadable);
                        }
                    }
                }
                continue;
            };
            let Some((width, height)) = scaled(size, want.px) else {
                picture.failed = Some(Refused::Large);
                continue;
            };
            let bytes = u64::from(width) * u64::from(height) * BGRA_BYTES_PER_PIXEL;
            if !fits(used, bytes, want.in_view) {
                (picture.shown, picture.pending) = (None, None);
                continue;
            }
            used += bytes;
            if picture.failed.is_some() || picture.shown.as_ref().is_some_and(|(_, have)| *have >= width) {
                continue;
            }
            if let Some(pending) = &picture.pending {
                if want.in_view {
                    pending.hurry();
                }
                if pending.width >= width {
                    continue;
                }
            }
            let request = decode::Request {
                path: picture.path.clone(),
                upright: size,
                orient: WICBitmapTransformRotate0,
                width,
                judge: false,
                ahead: !want.in_view,
            };
            match decode::Pending::start(request) {
                Ok(Some(pending)) => picture.pending = Some(pending),
                // The workers are busy; one of this document's own brings the next turn when it lands.
                Ok(None) => {
                    if self.list.iter().all(|p| p.pending.is_none()) {
                        self.ask_again = Some(Instant::now() + image::DECODE_POLL);
                    }
                    break;
                }
                Err(error) => {
                    notes.push(format!("markdown: an image's decode worker didn't start: {error}"));
                    self.list[want.picture].failed = Some(Refused::Unreadable);
                }
            }
        }
        Ok(())
    }

    /// `work`, and on the document's first draw a bounded wait for the images in view.
    pub(super) fn work_first(&mut self, dc: &ID2D1DeviceContext, wanted: &[Wanted], notes: &mut Vec<String>) -> Result<()> {
        self.work(dc, wanted, notes)?;
        if std::mem::replace(&mut self.opened, true) {
            return Ok(());
        }
        let until = Instant::now() + FIRST_WAIT;
        while let Some(index) = wanted.iter().filter(|w| w.in_view).map(|w| w.picture).find(|i| self.list[*i].pending.is_some()) {
            let picture = &mut self.list[index];
            let Some(pending) = picture.pending.take() else { break };
            let Some(answer) = pending.wait(until.saturating_duration_since(Instant::now())) else {
                picture.pending = Some(pending);
                break;
            };
            self.landed += u64::from(picture.land(dc, pending.width, answer, notes)?);
            self.work(dc, wanted, notes)?;
        }
        Ok(())
    }

    pub(super) fn look(&self, picture: usize) -> Look<'_> {
        let picture = &self.list[picture];
        match &picture.shown {
            Some((bitmap, _)) => Look::Bitmap(bitmap),
            None => match picture.failed {
                Some(refused) => Look::Failed(refused),
                None if picture.size.is_none() => Look::Fetching,
                None => Look::Waiting,
            },
        }
    }

    /// Whether a decode has finished, for a page sliding over its last drawing.
    pub(super) fn arrived(&self) -> bool {
        self.list.iter().any(|p| p.pending.as_ref().is_some_and(decode::Pending::finished))
    }

    /// When the document needs a draw for its images. A decode's end wakes the host itself; the later look covers a
    /// wake its queue refused.
    pub(super) fn due(&self) -> Option<Instant> {
        if self.arrived() || self.reading.as_ref().is_some_and(SizeRead::finished) {
            return Some(Instant::now());
        }
        let decoding = self.list.iter().any(|p| p.pending.is_some()).then(|| Instant::now() + image::DECODE_POLL);
        // A download can run for minutes, so its later look is a slow one.
        let reading = self.reading.is_some().then(|| Instant::now() + WAKE_MISSED_LOOK);
        [decoding, reading, self.ask_again].into_iter().flatten().min()
    }
}

impl Picture {
    /// Takes a decode's answer for `width`. True when it gave a new bitmap. A failure keeps an older, smaller one.
    fn land(&mut self, dc: &ID2D1DeviceContext, width: u32, answer: Result<Pixels>, notes: &mut Vec<String>) -> Result<bool> {
        match answer {
            Ok(pixels) => {
                self.shown = Some((pixels.bitmap(dc)?, width));
                Ok(true)
            }
            Err(error) => {
                notes.push(format!("markdown: couldn't decode {}: {error}", self.path.display()));
                self.failed = Some(Refused::Unreadable);
                Ok(false)
            }
        }
    }
}

pub(super) fn read_size(wic: &IWICImagingFactory, path: &Path) -> std::result::Result<(u32, u32), Refused> {
    if path.metadata().map_err(|_| Refused::Unreadable)?.len() > SOURCE_BYTES {
        return Err(Refused::Large);
    }
    let (mut width, mut height) = (0, 0);
    let frame = image::open_decoder(wic, path).and_then(|decoder| image::pick_frame(&decoder));
    // SAFETY: `GetSize` writes into the two locals.
    frame.and_then(|frame| unsafe { frame.GetSize(&mut width, &mut height) }).map_err(|_| Refused::Unreadable)?;
    if width == 0 || height == 0 {
        return Err(Refused::Unreadable);
    }
    // A sliver whose one-pixel-wide version is already too tall has no size it could be drawn at.
    scaled((width, height), 1).map(|_| (width, height)).ok_or(Refused::Large)
}

/// The size an image of `size` pixels is decoded at for a place `want` pixels wide: never enlarged, and None past the
/// pixel cap.
fn scaled((width, height): (u32, u32), want: u32) -> Option<(u32, u32)> {
    let w = want.clamp(1, width.max(1));
    let h = (f64::from(height) * f64::from(w) / f64::from(width.max(1))).round().max(1.0) as u32;
    (u64::from(w) * u64::from(h) <= MAX_PIXELS).then_some((w, h))
}

/// Whether another image of `bytes` may be held beside the `used` already wanted. One in view always may.
fn fits(used: u64, bytes: u64, in_view: bool) -> bool {
    in_view || used + bytes <= CACHE_BYTES
}

/// The images to hold for a view from `view.0` to `view.1` (document DIPs), nearest first: those in view, then those
/// between it and `reach`, and, when `toward` gives a direction (true is up), at least `AHEAD_MIN` that way. A picture
/// used more than once is listed once, where it is nearest and as wide as its widest use here: `Pictures::work` holds
/// one bitmap per picture, so a far use mustn't decide over the one in view.
pub(super) fn wanted(items: &[Item], view: (f32, f32), reach: (f32, f32), toward: Option<bool>, scale: f32) -> Vec<Wanted> {
    // Distance from the view: 0 in it, negative above.
    let away = |top: f32, bottom: f32| if bottom < view.0 { bottom - view.0 } else { (top - view.1).max(0.0) };
    let mut near: Vec<(f32, bool, Wanted)> = items
        .iter()
        .filter_map(|item| {
            let Kind::Image { picture, rect } = &item.kind else { return None };
            let px = (((rect.right - rect.left) * scale).ceil() as u32).max(1);
            let distance = away(item.top, item.bottom);
            let reached = item.bottom >= reach.0 && item.top <= reach.1;
            Some((distance, reached, Wanted { picture: *picture, px, in_view: distance == 0.0 }))
        })
        .collect();
    near.sort_by(|a, b| a.0.abs().total_cmp(&b.0.abs()));
    let mut ahead = 0;
    near.retain(|(distance, reached, want)| {
        let on_the_way = !want.in_view && toward.is_some_and(|up| up == (*distance < 0.0));
        ahead += usize::from(on_the_way);
        want.in_view || *reached || on_the_way && ahead <= AHEAD_MIN
    });
    let mut pictures: Vec<Wanted> = Vec::with_capacity(near.len());
    for (_, _, want) in near {
        match pictures.iter_mut().find(|w| w.picture == want.picture) {
            Some(nearer) => nearer.px = nearer.px.max(want.px),
            None => pictures.push(want),
        }
    }
    pictures
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::markdown::layout::Laid;
    use windows::Win32::Graphics::Imaging::{
        CLSID_WICImagingFactory, GUID_ContainerFormatPng, GUID_WICPixelFormat32bppBGRA, WICBitmapEncoderNoCache,
    };
    use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx};

    fn picture(index: usize, top: f32) -> Item {
        Item { top, bottom: top + 100.0, kind: Kind::Image { picture: index, rect: rect(0.0, top, 50.0, top + 100.0) } }
    }

    fn order(wanted: &[Wanted]) -> Vec<(usize, bool)> {
        wanted.iter().map(|w| (w.picture, w.in_view)).collect()
    }

    #[test]
    fn the_view_comes_first_then_two_images_in_the_direction_of_travel() {
        // Images every 500 DIPs; the view shows the one at 2000.
        let items: Vec<Item> = (0..10).map(|i| picture(i, i as f32 * 500.0)).collect();
        let view = (1900.0, 2400.0);
        assert_eq!(order(&wanted(&items, view, view, Some(false), 1.0)), [(4, true), (5, false), (6, false)]);
        assert_eq!(order(&wanted(&items, view, view, Some(true), 1.0)), [(4, true), (3, false), (2, false)]);
        // A fast view reaches further, nearest first, and leaves nothing out between.
        let fast = wanted(&items, view, (1900.0, 4100.0), Some(false), 1.0);
        assert_eq!(order(&fast), [(4, true), (5, false), (6, false), (7, false), (8, false)]);
        // A page drawn for a slide wants exactly its stretch.
        assert_eq!(order(&wanted(&items, view, (1400.0, 2600.0), None, 1.0)), [(4, true), (5, false), (3, false)]);
        assert_eq!(wanted(&items, view, view, None, 1.5)[0].px, 75);
    }

    /// The second use used to be weighed by itself: past the budget, it took away the bitmap of the one in view.
    #[test]
    fn a_picture_used_twice_is_wanted_once_where_it_is_nearest_and_at_its_widest() {
        let mut far = picture(0, 900.0);
        let Kind::Image { rect, .. } = &mut far.kind else { unreachable!() };
        rect.right = 400.0;
        let items = [picture(0, 0.0), picture(1, 500.0), far];
        let want = wanted(&items, (0.0, 200.0), (0.0, 2000.0), Some(false), 1.0);
        assert_eq!(want, [Wanted { picture: 0, px: 400, in_view: true }, Wanted { picture: 1, px: 50, in_view: false }]);
    }

    #[test]
    fn sizes_are_scaled_down_and_capped() {
        assert_eq!(scaled((8000, 6000), 1000), Some((1000, 750)));
        assert_eq!(scaled((10, 12), 1000), Some((10, 12)), "never enlarged");
        assert_eq!(scaled((u32::MAX, u32::MAX), 10), Some((10, 10)));
        assert_eq!(scaled((1, u32::MAX), 1), None);
    }

    #[test]
    fn what_is_in_view_is_never_refused_and_the_rest_keeps_to_the_budget() {
        assert!(fits(CACHE_BYTES, CACHE_BYTES, true));
        assert!(fits(0, CACHE_BYTES, false));
        assert!(!fits(1, CACHE_BYTES, false));
    }

    fn write_png(wic: &IWICImagingFactory, path: &Path, side: u32) {
        // SAFETY: plain WIC calls on objects made here; the pixel buffer outlives the call that reads it.
        unsafe {
            let stream = wic.CreateStream().unwrap();
            let name = HSTRING::from(path.as_os_str());
            stream.InitializeFromFilename(&name, windows::Win32::Foundation::GENERIC_WRITE.0).unwrap();
            let encoder = wic.CreateEncoder(&GUID_ContainerFormatPng, std::ptr::null()).unwrap();
            encoder.Initialize(&stream, WICBitmapEncoderNoCache).unwrap();
            let (mut frame, mut options) = (None, None);
            encoder.CreateNewFrame(&mut frame, &mut options).unwrap();
            let frame = frame.unwrap();
            frame.Initialize(options.as_ref()).unwrap();
            frame.SetSize(side, side).unwrap();
            frame.SetPixelFormat(&mut GUID_WICPixelFormat32bppBGRA.clone()).unwrap();
            frame.WritePixels(side, side * 4, &vec![200u8; (side * side * 4) as usize]).unwrap();
            frame.Commit().unwrap();
            encoder.Commit().unwrap();
        }
    }

    fn factory() -> IWICImagingFactory {
        // SAFETY: this test thread's apartment, and a plain activation in it.
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).unwrap()
        }
    }

    #[test]
    fn one_file_is_read_once_and_a_broken_or_extra_one_says_why() {
        let wic = factory();
        let dir = tempfile::tempdir().unwrap();
        let file = |name: &str| dir.path().join(name);
        write_png(&wic, &file("a.png"), 4);
        std::fs::write(file("broken.png"), b"not a picture").unwrap();
        let mut pictures = Pictures::default();
        assert_eq!(pictures.add(&wic, file("a.png")), Ok((0, Some((4, 4)))));
        assert_eq!(pictures.add(&wic, file("a.png")), Ok((0, Some((4, 4)))));
        assert_eq!(pictures.add(&wic, file("broken.png")), Err(Refused::Unreadable));
        assert_eq!(pictures.list.len(), 1);
        for i in 1..MAX_COUNT {
            let path = file(&format!("{i}.png"));
            std::fs::copy(file("a.png"), &path).unwrap();
            pictures.add(&wic, path).unwrap();
        }
        std::fs::copy(file("a.png"), file("extra.png")).unwrap();
        assert_eq!(pictures.add(&wic, file("extra.png")), Err(Refused::PastCount));
        assert_eq!(Refused::PastCount.label(), "Image omitted after the first 128");
        assert!(pictures.add(&wic, file("a.png")).is_ok(), "one already read still shows");
    }

    /// The old bound let a document's images decode until their files added up to 32 MB, and every later one said it
    /// couldn't load.
    #[test]
    fn every_image_of_a_long_document_decodes_as_the_view_reaches_it_and_goes_once_it_left() {
        let wic = factory();
        let gfx = Gfx::with(crate::Renderer::Software).unwrap();
        // SAFETY: a device context of the test's own device.
        let dc = unsafe { gfx.d2d.CreateDeviceContext(Default::default()) }.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut pictures = Pictures::default();
        let mut notes = Vec::new();
        const COUNT: usize = 40;
        let items: Vec<Item> = (0..COUNT)
            .map(|i| {
                let path = dir.path().join(format!("{i}.png"));
                write_png(&wic, &path, 64);
                picture(pictures.add(&wic, path).unwrap().0, i as f32 * 500.0)
            })
            .collect();
        let held =
            |pictures: &Pictures| -> Vec<usize> { (0..COUNT).filter(|i| matches!(pictures.look(*i), Look::Bitmap(_))).collect() };
        for i in 0..COUNT {
            let view = (i as f32 * 500.0, i as f32 * 500.0 + 100.0);
            let want = wanted(&items, view, view, Some(false), 1.0);
            let deadline = Instant::now() + style::UNHURRIED;
            loop {
                pictures.work(&dc, &want, &mut notes).unwrap();
                if held(&pictures).len() == want.len() || Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(held(&pictures), (i..(i + 1 + AHEAD_MIN).min(COUNT)).collect::<Vec<_>>());
            assert!(pictures.due().is_none(), "nothing left to wait for");
        }
        assert!(notes.is_empty(), "{notes:?}");
    }

    /// Marks `path` as a cloud file that isn't downloaded, as far as `waiting::needs_wait` can tell, or undoes it.
    fn set_offline(path: &Path, offline: bool) {
        use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_OFFLINE, SetFileAttributesW};
        let attributes = if offline { FILE_ATTRIBUTE_OFFLINE } else { FILE_ATTRIBUTE_NORMAL };
        // SAFETY: a plain call on a file of the test's own.
        unsafe { SetFileAttributesW(&HSTRING::from(path.as_os_str()), attributes) }.unwrap();
        assert_eq!(crate::waiting::needs_wait(path).is_some(), offline);
    }

    #[test]
    fn a_file_that_must_be_fetched_is_opened_on_a_worker_and_only_once_in_view() {
        let wic = factory();
        let gfx = Gfx::with(crate::Renderer::Software).unwrap();
        // SAFETY: as above.
        let dc = unsafe { gfx.d2d.CreateDeviceContext(Default::default()) }.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let file = |name: &str| dir.path().join(name);
        write_png(&wic, &file("a.png"), 64);
        std::fs::write(file("broken.png"), b"not a picture").unwrap();
        let (mut pictures, mut notes) = (Pictures::default(), Vec::new());
        for name in ["a.png", "broken.png"] {
            set_offline(&file(name), true);
        }
        // A broken file tells that laying it out didn't open it.
        assert_eq!(pictures.add(&wic, file("a.png")), Ok((0, None)));
        assert_eq!(pictures.add(&wic, file("broken.png")), Ok((1, None)));
        let want = |picture, in_view| Wanted { picture, px: 64, in_view };
        pictures.work(&dc, &[want(0, false), want(1, false)], &mut notes).unwrap();
        assert!(pictures.reading.is_none() && pictures.due().is_none(), "nothing is fetched ahead of the view");
        assert!(matches!(pictures.look(0), Look::Fetching));

        let both = [want(0, true), want(1, true)];
        let deadline = Instant::now() + style::UNHURRIED;
        let mut sized = None;
        while !(matches!(pictures.look(0), Look::Bitmap(_)) && matches!(pictures.look(1), Look::Failed(_))) {
            assert!(Instant::now() < deadline, "{notes:?}");
            sized = sized.or(pictures.take_size(&mut notes));
            pictures.work(&dc, &both, &mut notes).unwrap();
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(sized, Some((0, (64, 64))));
        assert!(matches!(pictures.look(1), Look::Failed(Refused::Unreadable)));
        assert_eq!(pictures.add(&wic, file("a.png")), Ok((0, Some((64, 64)))), "known from now on");
        assert!(pictures.due().is_none());
    }

    #[test]
    fn a_fetched_image_takes_the_place_it_would_have_had() {
        const SIZE: Size = Size { w: 700.0, h: 600.0 };
        let wic = factory();
        let gfx = Gfx::with(crate::Renderer::Software).unwrap();
        // SAFETY: as above.
        let dc = unsafe { gfx.d2d.CreateDeviceContext(Default::default()) }.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.png");
        write_png(&wic, &path, 300);
        let open = || {
            let source = "before\n\n![](a.png)\n\n> quoted\n>\n> ![](a.png)\n\n- [ ] task\n\n---\n\nafter\n\n".to_owned();
            let blocks = document(&source, false);
            let md = Markdown::new(blocks, dir.path().into(), gfx.dwrite.clone(), wic.clone(), Instant::now());
            md.extend(md.col_w(SIZE.w), f32::INFINITY, None).unwrap();
            md
        };
        let places = |md: &Markdown| -> Vec<(f32, f32)> {
            let laid = md.laid.borrow();
            let laid = laid.as_ref().unwrap().1.as_ref().unwrap();
            let rounded = |at: f32| (at * 10.0).round() / 10.0;
            let items = laid.items.iter().map(|item| (rounded(item.top), rounded(item.bottom)));
            items.chain([(rounded(laid.height), 0.0)]).collect()
        };
        let local = open();

        set_offline(&path, true);
        let mut fetched = open();
        assert_ne!(places(&fetched), places(&local));
        let deadline = Instant::now() + style::UNHURRIED;
        while places(&fetched) != places(&local) {
            assert!(Instant::now() < deadline, "{:?}\n{:?}", places(&fetched), places(&local));
            let view = fetched.view(SIZE);
            fetched.fetch(&dc, SIZE, view, None).unwrap();
            std::thread::sleep(Duration::from_millis(1));
            assert!(fetched.begin_frame(SIZE));
        }
        assert_eq!(fetched.top, 0.0);
        set_offline(&path, false);
    }

    #[test]
    fn an_image_that_grows_above_the_view_leaves_what_shows_where_it_is() {
        let mut laid = Laid { height: 700.0, next: 3, items: vec![picture(0, 0.0), picture(1, 300.0), picture(2, 600.0)] };
        // 50 DIPs wide and 100 tall before; 50 by 250 now.
        assert_eq!(laid.resize_picture(0, (50, 250), 200.0), 150.0);
        let tops: Vec<f32> = laid.items.iter().map(|item| item.top).collect();
        assert_eq!((tops, laid.height), (vec![0.0, 450.0, 750.0], 850.0));
        assert_eq!(laid.resize_picture(1, (50, 50), 460.0), 0.0, "one in view grows in place");
        assert_eq!(laid.items[2].top, 700.0);
    }

    #[test]
    fn a_picture_that_fails_to_decode_is_not_tried_again() {
        let wic = factory();
        let gfx = Gfx::with(crate::Renderer::Software).unwrap();
        // SAFETY: as above.
        let dc = unsafe { gfx.d2d.CreateDeviceContext(Default::default()) }.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.png");
        write_png(&wic, &path, 4);
        let mut pictures = Pictures::default();
        let (index, _) = pictures.add(&wic, path.clone()).unwrap();
        // Replaced since its size was read, so the decode refuses it.
        write_png(&wic, &path, 8);
        let want = [Wanted { picture: index, px: 4, in_view: true }];
        let mut notes = Vec::new();
        let deadline = Instant::now() + style::UNHURRIED;
        while !matches!(pictures.look(index), Look::Failed(_)) && Instant::now() < deadline {
            pictures.work(&dc, &want, &mut notes).unwrap();
        }
        assert!(matches!(pictures.look(index), Look::Failed(_)));
        pictures.work(&dc, &want, &mut notes).unwrap();
        assert!(pictures.due().is_none() && notes.len() == 1);
    }
}
