use super::*;

#[test]
fn srgb_is_recognized_in_version_2_and_version_4_profiles() {
    assert!(names_srgb(b"....desc....sRGB IEC61966-2.1...."));
    assert!(names_srgb(b"....mluc....\x00s\x00R\x00G\x00B\x00_\x00v\x004"));
    assert!(!names_srgb(b"....desc....Display P3...."));
    assert!(!names_srgb(b"....mluc....\x00D\x00i\x00s\x00p\x00l\x00a\x00y\x00 \x00P\x003"));
}

#[test]
fn gif_buffers_reject_empty_huge_and_overflowing_dimensions() {
    assert!(gif_buffer_bytes(0, 1).is_err());
    assert!(gif_buffer_bytes(1, 0).is_err());
    assert!(gif_buffer_bytes(u32::MAX, u32::MAX).is_err());
    assert!(gif_buffer_bytes(65535, 65535).is_err());
    assert_eq!(gif_buffer_bytes(4096, 4096).unwrap(), GIF_BUFFER_BYTES);
    assert!(gif_buffer_bytes(4097, 4096).is_err());
}

#[test]
fn gif_disposal_clips_both_edges_and_overflowing_coordinates() {
    let mut canvas = vec![255; 4 * 3 * BGRA_BYTES_PER_PIXEL];
    for frame in [(5, 0, 2, 2), (0, 4, 2, 2), (u32::MAX, u32::MAX, 2, 2)] {
        clear_gif_rect(&mut canvas, 4, 3, frame);
        assert!(canvas.iter().all(|b| *b == 255));
    }
    clear_gif_rect(&mut canvas, 4, 3, (2, 1, u32::MAX, u32::MAX));
    for y in 0..3 {
        for x in 0..4 {
            let start = (y * 4 + x) * BGRA_BYTES_PER_PIXEL;
            assert_eq!(&canvas[start..start + 4], &[if y >= 1 && x >= 2 { 0 } else { 255 }; 4]);
        }
    }
    assert_eq!(gif_rect(4, 3, (3, 2, 4, 4)), (3..4, 2..3));
}

#[test]
fn orientations_that_turn_the_photo_sideways_swap_its_size() {
    for o in [5, 6, 7, 8] {
        assert!(turns_sideways(transform_for(o)), "orientation {o}");
    }
    for o in [1, 2, 3, 4] {
        assert!(!turns_sideways(transform_for(o)), "orientation {o}");
    }
}

#[test]
fn zoom_reaches_eight_screen_pixels_per_image_pixel_and_never_less_than_fit() {
    // A 4000-pixel-wide photo fit into 1000 DIPs at 1.5 pixels per DIP: 0.375 screen pixels per image pixel.
    let limit = zoom_limit(1000.0, 1.5, 4000.0);
    assert!((limit - style::IMAGE_MAX_ZOOM / 0.375).abs() < 1e-3);
    // A small image shown at actual size (fit is already 1 pixel per pixel) may grow 8x.
    assert_eq!(zoom_limit(200.0, 1.0, 200.0), style::IMAGE_MAX_ZOOM);
    // Fit already past the limit (Stash enlarges small images): no zoom in.
    assert_eq!(zoom_limit(2000.0, 1.0, 100.0), 1.0);
    // Nonsense input keeps the view at fit.
    assert_eq!(zoom_limit(100.0, 1.0, 0.0), 1.0);
    assert_eq!(zoom_limit(f32::NAN, 1.0, 100.0), 1.0);
}

#[test]
fn pixels_turn_square_above_two_screen_pixels_each() {
    assert_eq!(sampling(0.3, false), D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC);
    assert_eq!(sampling(style::IMAGE_PIXELATED_ABOVE, false), D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC);
    assert_eq!(sampling(2.01, false), D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR);
    assert_eq!(sampling(8.0, false), D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR);
    // Crisp (the markup editor's whole zoom): square from exactly 2x; between 1x and 2x, and below, smooth.
    assert_eq!(sampling(2.0, true), D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR);
    assert_eq!(sampling(1.3, true), D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC);
    assert_eq!(sampling(1.0, true), D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC);
    assert_eq!(sampling(0.5, true), D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC);
}

#[test]
fn a_zoomed_decode_stays_inside_the_bitmap_limits() {
    // Photos decode whole.
    assert_eq!(full_decode_width(4000, 3000), 4000);
    // A 100-megapixel image shrinks to the pixel budget, keeping its shape.
    let w = full_decode_width(12_000, 8_000);
    let h = w as u64 * 8_000 / 12_000;
    assert!(w as u64 * h <= MAX_BITMAP_PIXELS && w < 12_000);
    // A thin strip is held to the side limit, not the pixel budget.
    assert_eq!(full_decode_width(100_000, 10), MAX_BITMAP_SIDE);
    assert_eq!(full_decode_width(0, 0), 1);
    let huge = full_decode_width(u32::MAX, u32::MAX);
    assert!((1..=MAX_BITMAP_SIDE).contains(&huge));
}

#[test]
fn a_point_round_trips_image_to_view_to_image_at_fit_and_zoomed_with_pan() {
    let area = Size { w: 1000.0, h: 700.0 };
    let pixels = (4000, 3000);
    // Fit on a 1.5x display, then 2x and 8x panned toward a corner (the pan is held inside the edges).
    let (_, _, fit_w, fit_h) = place(pixels.0 as f32, pixels.1 as f32, area, 1.5, 1.0);
    for (zoom, pan) in [(1.0, (0.0, 0.0)), (2.0, (300.0, -120.0)), (8.0, (-9000.0, 4000.0))] {
        let ((x, y, w, h), held) = placed((fit_w, fit_h), zoom, pan, area);
        assert!((w / h - 4.0 / 3.0).abs() < 1e-3, "the picture keeps its shape");
        assert!(x <= 0.0 + 1e-3 || zoom == 1.0, "a zoomed picture covers the left edge");
        assert!(held.0.abs() <= (w - area.w).max(0.0) / 2.0 + 1e-3);
        let placement = Placement { part: 0, rect: [x, y, x + w, y + h], pixels };
        for p in [(0.0, 0.0), (123.5, 77.25), (3999.0, 2999.0), (-5.0, 3100.0)] {
            let view = placement.to_view(p.0, p.1);
            let back = placement.to_image(view.0, view.1);
            assert!((back.0 - p.0).abs() < 1e-2 && (back.1 - p.1).abs() < 1e-2, "{p:?} came back as {back:?}");
        }
    }
}

#[test]
fn a_cropped_picture_fills_its_place_and_marks_still_map_to_the_whole_pictures_pixels() {
    let area = Size { w: 1000.0, h: 700.0 };
    let pixels = (4000, 3000);
    // The shown part: 1000 x 500 pixels from (1200, 900), laid out as if it were the picture, then zoomed in.
    let window = [1200.0, 900.0, 2200.0, 1400.0];
    let (_, _, fit_w, fit_h) = place(window[2] - window[0], window[3] - window[1], area, 1.0, 1.0);
    assert!((fit_w / fit_h - 2.0).abs() < 1e-3, "the card is laid out for the crop's shape");
    for (zoom, pan) in [(1.0, (0.0, 0.0)), (3.0, (200.0, -50.0))] {
        let (shown, _) = placed((fit_w, fit_h), zoom, pan, area);
        let placement = Placement { part: 0, rect: windowed_rect(shown, window, pixels), pixels };
        // The crop's corners land on the shown rect's corners.
        let (x, y, w, h) = shown;
        for (p, at) in [((window[0], window[1]), (x, y)), ((window[2], window[3]), (x + w, y + h))] {
            let view = placement.to_view(p.0, p.1);
            assert!((view.0 - at.0).abs() < 1e-2 && (view.1 - at.1).abs() < 1e-2, "{p:?} drew at {view:?}");
        }
        for p in [(1200.0, 900.0), (1700.5, 1111.25), (0.0, 0.0), (3999.0, 2999.0)] {
            let view = placement.to_view(p.0, p.1);
            let back = placement.to_image(view.0, view.1);
            assert!((back.0 - p.0).abs() < 1e-2 && (back.1 - p.1).abs() < 1e-2, "{p:?} came back as {back:?}");
        }
    }
}

/// A 12 x 8 JPEG made with WIC, with an EXIF block whose orientation is 6 (turn a quarter clockwise to view).
fn sideways_jpeg(path: &Path) {
    // SAFETY: plain WIC calls on objects made here; the pixel buffer outlives the call that reads it.
    unsafe {
        let wic: IWICImagingFactory = windows::Win32::System::Com::CoCreateInstance(
            &CLSID_WICImagingFactory,
            None,
            windows::Win32::System::Com::CLSCTX_INPROC_SERVER,
        )
        .unwrap();
        let stream = wic.CreateStream().unwrap();
        let plain = path.with_extension("plain.jpg");
        stream.InitializeFromFilename(&HSTRING::from(plain.as_os_str()), windows::Win32::Foundation::GENERIC_WRITE.0).unwrap();
        let encoder = wic.CreateEncoder(&GUID_ContainerFormatJpeg, std::ptr::null()).unwrap();
        encoder.Initialize(&stream, WICBitmapEncoderNoCache).unwrap();
        let mut frame = None;
        encoder.CreateNewFrame(&mut frame, std::ptr::null_mut()).unwrap();
        let frame = frame.unwrap();
        frame.Initialize(None).unwrap();
        frame.SetSize(12, 8).unwrap();
        let mut format = GUID_WICPixelFormat24bppBGR;
        frame.SetPixelFormat(&mut format).unwrap();
        let pixels = vec![128u8; 12 * 8 * 3];
        frame.WritePixels(8, 12 * 3, &pixels).unwrap();
        frame.Commit().unwrap();
        encoder.Commit().unwrap();
        // The encoder and its frame hold the stream, which holds the file open.
        drop((frame, encoder, stream));
        let jpeg = std::fs::read(&plain).unwrap();
        std::fs::remove_file(&plain).unwrap();
        // APP1: "Exif\0\0", a little-endian TIFF header, and one directory entry: Orientation (0x0112), SHORT, 6.
        let mut exif = b"Exif\0\0II*\0\x08\0\0\0\x01\0".to_vec();
        exif.extend_from_slice(&[0x12, 0x01, 3, 0, 1, 0, 0, 0, 6, 0, 0, 0, 0, 0, 0, 0]);
        let length = (exif.len() + 2) as u16;
        let mut out = jpeg[..2].to_vec();
        out.extend_from_slice(&[0xFF, 0xE1]);
        out.extend_from_slice(&length.to_be_bytes());
        out.extend_from_slice(&exif);
        out.extend_from_slice(&jpeg[2..]);
        std::fs::write(path, out).unwrap();
    }
}

#[test]
fn a_sideways_jpeg_decodes_upright_at_full_size() {
    // S_FALSE when the test thread already has COM; either way it's ready.
    let _ = unsafe { windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED) };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sideways.jpg");
    sideways_jpeg(&path);
    let bitmap = decode_upright(&path).unwrap();
    let (mut w, mut h) = (0, 0);
    unsafe { bitmap.GetSize(&mut w, &mut h).unwrap() };
    assert_eq!((w, h), (8, 12), "orientation 6 stands the 12 x 8 picture up");
    assert!(fits_whole_decode(16384, 2048) && !fits_whole_decode(16385, 1) && !fits_whole_decode(8192, 8192));
}

#[test]
fn big_images_shrink_to_fit_and_small_ones_keep_their_pixels() {
    let area = Size { w: 1000.0, h: 800.0 };
    let (x, y, w, h) = place(4000.0, 2000.0, area, 1.0, 1.0);
    assert_eq!((w, h), (1000.0, 500.0));
    assert_eq!((x, y), (0.0, 150.0));
    let (_, _, w, h) = place(200.0, 100.0, area, 2.0, 1.0);
    assert_eq!((w, h), (100.0, 50.0));
    // A higher zoom limit lets a small image grow, still inside the area.
    let (_, _, w, h) = place(200.0, 100.0, area, 2.0, 2.0);
    assert_eq!((w, h), (200.0, 100.0));
}

#[test]
fn a_turned_preview_reads_its_frame_as_the_saved_orientation_tag_does() {
    // Flip's rotate.rs table: the EXIF orientation after a quarter turn clockwise, indexed by the one before.
    const FLIP_TURNED_CLOCKWISE: [u16; 9] = [0, 6, 7, 8, 5, 2, 3, 4, 1];
    // Compared as what they do: WIC writes a vertical flip either as FlipVertical or as Rotate180 | FlipHorizontal.
    let same = |a, b| matrix_of(a) == matrix_of(b);
    for before in 1..=8u16 {
        let after = FLIP_TURNED_CLOCKWISE[before as usize];
        assert!(same(turned(transform_for(before), 1), transform_for(after)), "orientation {before} turned once");
        assert!(same(turned(transform_for(before), 4), transform_for(before)), "a full turn changes nothing");
    }
    // Half and three-quarter turns are the quarter turn repeated.
    let o = transform_for(2);
    assert!(same(turned(o, 2), turned(turned(o, 1), 1)));
    assert!(same(turned(o, 3), turned(turned(turned(o, 1), 1), 1)));
}

/// Waits for a worker decode's answer, as the card's `due` polling does, within a generous bound for a busy test
/// machine.
fn wait_for_answer(pending: &decode::Pending) -> windows::core::Result<decode::Pixels> {
    let deadline = Instant::now() + crate::style::UNHURRIED;
    while !pending.finished() {
        assert!(Instant::now() < deadline, "the decode worker never answered");
        std::thread::sleep(Duration::from_millis(5));
    }
    pending.take().expect("a finished worker has an answer")
}

/// A worker decode's pixels (`wait_for_answer`), which must have decoded.
fn wait_for(pending: &decode::Pending) -> decode::Pixels {
    wait_for_answer(pending).unwrap()
}

#[test]
fn the_worker_decodes_a_sideways_photo_upright_shrunk_and_unbacked() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sideways.jpg");
    let _ = unsafe { windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED) };
    sideways_jpeg(&path);
    let request = |width| decode::Request {
        path: path.clone(),
        upright: (8, 12),
        orient: transform_for(6),
        width,
        judge: true,
        ahead: false,
    };
    let whole = wait_for(&decode::Pending::start(request(8)).unwrap().expect("a free worker"));
    assert_eq!(whole.size, (8, 12), "upright at full size");
    assert_eq!(whole.data.len(), 8 * 12 * BGRA_BYTES_PER_PIXEL);
    assert_eq!(whole.backing, Some(false), "an opaque gray photo draws on the card");
    let half = wait_for(&decode::Pending::start(request(4)).unwrap().expect("a free worker"));
    assert_eq!(half.size, (4, 6), "shrunk before the turn, keeping the upright shape");
    let missing = decode::Request { path: dir.path().join("gone.jpg"), ..request(4) };
    let answer = wait_for_answer(&decode::Pending::start(missing).unwrap().expect("a free worker"));
    assert!(answer.is_err(), "a file that's gone fails the decode instead of hanging");
    let replaced = decode::Request { upright: (8, 16), ..request(8) };
    let answer = wait_for_answer(&decode::Pending::start(replaced).unwrap().expect("a free worker"));
    assert!(answer.is_err(), "a file whose size differs from the one the card read fails rather than decoding past its bounds");
}

#[test]
fn a_stepped_to_picture_gets_ready_without_a_draw_once_prepared() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sideways.jpg");
    let _ = unsafe { windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED) };
    sideways_jpeg(&path);
    let gfx = Gfx::with(Renderer::Software).unwrap();
    let mut image = Image::open(&gfx, &path).unwrap();
    assert!(!image.ready(), "nothing decoded or asked for yet");
    image.prepare(Size { w: 400.0, h: 400.0 }, 1.0);
    let pending = image.pending.as_ref().expect("prepare starts the decode");
    assert_eq!(pending.width, 8, "asked at the width it fits the room at, capped at the picture's own");
    let deadline = Instant::now() + crate::style::UNHURRIED;
    while !image.ready() {
        assert!(Instant::now() < deadline, "the decode never made the picture ready");
        std::thread::sleep(Duration::from_millis(5));
    }
}
