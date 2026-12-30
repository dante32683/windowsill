use super::*;
use std::cell::Cell;
use std::rc::Rc;

const RED: [u8; 4] = [255, 0, 0, 255];
const GREEN: [u8; 4] = [0, 255, 0, 255];
const WHITE: [u8; 4] = [255, 255, 255, 255];
const HALF_BLUE: [u8; 4] = [0, 0, 255, 128];
const CLEAR: [u8; 4] = [0, 0, 0, 0];

fn fill(w: u32, h: u32, rgba: [u8; 4]) -> Vec<u8> {
    rgba.repeat((w * h) as usize)
}

/// The premultiplied BGRA pixel at (x, y) of a `width`-wide canvas.
fn at(canvas: &[u8], width: u32, x: u32, y: u32) -> [u8; 4] {
    let i = ((y * width + x) as usize) * BGRA_BYTES_PER_PIXEL;
    canvas[i..i + 4].try_into().unwrap()
}

fn bgra(rgba: [u8; 4]) -> [u8; 4] {
    let mut out = [0; 4];
    put_premultiplied(&mut out, rgba[0], rgba[1], rgba[2], rgba[3]);
    out
}

struct ApngFrame {
    region: (u32, u32, u32, u32),
    rgba: [u8; 4],
    delay: (u16, u16),
    dispose: png::DisposeOp,
    blend: png::BlendOp,
}

/// Writes an RGBA APNG of `size` with one solid-colored frame per entry; `default` adds a separate default image
/// that is not part of the animation.
fn write_apng(path: &Path, size: (u32, u32), default: Option<[u8; 4]>, frames: &[ApngFrame]) {
    let file = std::io::BufWriter::new(File::create(path).unwrap());
    let mut encoder = png::Encoder::new(file, size.0, size.1);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_animated(frames.len() as u32, 0).unwrap();
    if default.is_some() {
        encoder.set_sep_def_img(true).unwrap();
    }
    let mut writer = encoder.write_header().unwrap();
    if let Some(rgba) = default {
        writer.write_image_data(&fill(size.0, size.1, rgba)).unwrap();
    }
    for frame in frames {
        let (x, y, w, h) = frame.region;
        writer.set_frame_dimension(w, h).unwrap();
        writer.set_frame_position(x, y).unwrap();
        writer.set_frame_delay(frame.delay.0, frame.delay.1).unwrap();
        writer.set_dispose_op(frame.dispose).unwrap();
        writer.set_blend_op(frame.blend).unwrap();
        writer.write_image_data(&fill(w, h, frame.rgba)).unwrap();
    }
    writer.finish().unwrap();
}

fn frame(region: (u32, u32, u32, u32), rgba: [u8; 4], dispose: png::DisposeOp, blend: png::BlendOp) -> ApngFrame {
    ApngFrame { region, rgba, delay: (5, 100), dispose, blend }
}

#[test]
fn apng_frames_follow_each_blend_and_dispose_op() {
    use png::{BlendOp, DisposeOp};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ops.png");
    write_apng(
        &path,
        (4, 4),
        None,
        &[
            frame((0, 0, 4, 4), RED, DisposeOp::None, BlendOp::Source),
            frame((1, 1, 2, 2), HALF_BLUE, DisposeOp::Background, BlendOp::Over),
            frame((0, 0, 1, 1), GREEN, DisposeOp::Previous, BlendOp::Source),
            frame((3, 3, 1, 1), WHITE, DisposeOp::None, BlendOp::Source),
        ],
    );
    let mut apng = Apng::open(&path).unwrap().expect("animated");
    assert_eq!((apng.size(), apng.count()), ((4, 4), 4));
    let mut canvas = vec![0xAB; 4 * 4 * 4];

    assert_eq!(apng.next(&mut canvas).unwrap(), Some(Duration::from_millis(50)));
    assert!((0..4).all(|y| (0..4).all(|x| at(&canvas, 4, x, y) == bgra(RED))), "frame 0 covers the cleared canvas");

    apng.next(&mut canvas).unwrap();
    // OVER: half blue on red, premultiplied: blue 128, red 255 * 127 / 255.
    assert_eq!(at(&canvas, 4, 1, 1), [128, 0, 127, 255]);
    assert_eq!(at(&canvas, 4, 0, 0), bgra(RED));

    apng.next(&mut canvas).unwrap();
    // Frame 1 disposed to transparent black before frame 2 was drawn.
    assert_eq!(at(&canvas, 4, 1, 1), CLEAR);
    assert_eq!(at(&canvas, 4, 2, 2), CLEAR);
    assert_eq!(at(&canvas, 4, 0, 0), bgra(GREEN));

    apng.next(&mut canvas).unwrap();
    // Frame 2 disposed to the canvas before it: red back at (0, 0), the cleared square still clear.
    assert_eq!(at(&canvas, 4, 0, 0), bgra(RED));
    assert_eq!(at(&canvas, 4, 1, 1), CLEAR);
    assert_eq!(at(&canvas, 4, 3, 3), bgra(WHITE));

    assert_eq!(apng.next(&mut canvas).unwrap(), None, "the loop ends after the counted frames");
    apng.rewind().unwrap();
    apng.next(&mut canvas).unwrap();
    assert_eq!(at(&canvas, 4, 3, 3), bgra(RED), "a new loop starts on a cleared canvas");
}

#[test]
fn apng_source_replaces_alpha_and_a_first_previous_acts_as_background() {
    use png::{BlendOp, DisposeOp};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("source.png");
    write_apng(
        &path,
        (2, 1),
        None,
        &[
            frame((0, 0, 2, 1), RED, DisposeOp::Previous, BlendOp::Source),
            frame((1, 0, 1, 1), CLEAR, DisposeOp::None, BlendOp::Source),
        ],
    );
    let mut apng = Apng::open(&path).unwrap().unwrap();
    let mut canvas = vec![0; 2 * 4];
    apng.next(&mut canvas).unwrap();
    apng.next(&mut canvas).unwrap();
    // The first frame's PREVIOUS became BACKGROUND, so (0, 0) was cleared; SOURCE wrote the clear pixel over (1, 0).
    assert_eq!(at(&canvas, 2, 0, 0), CLEAR);
    assert_eq!(at(&canvas, 2, 1, 0), CLEAR);
}

#[test]
fn apng_skips_a_default_image_that_is_not_part_of_the_animation() {
    use png::{BlendOp, DisposeOp};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("default.png");
    let frames = [
        frame((0, 0, 2, 2), GREEN, DisposeOp::None, BlendOp::Source),
        frame((0, 0, 2, 2), RED, DisposeOp::None, BlendOp::Source),
    ];
    write_apng(&path, (2, 2), Some(WHITE), &frames);
    let mut apng = Apng::open(&path).unwrap().unwrap();
    assert_eq!(apng.count(), 2);
    let mut canvas = vec![0; 2 * 2 * 4];
    apng.next(&mut canvas).unwrap();
    assert_eq!(at(&canvas, 2, 0, 0), bgra(GREEN));
    apng.next(&mut canvas).unwrap();
    assert_eq!(at(&canvas, 2, 0, 0), bgra(RED));
    assert_eq!(apng.next(&mut canvas).unwrap(), None);
    apng.rewind().unwrap();
    apng.next(&mut canvas).unwrap();
    assert_eq!(at(&canvas, 2, 1, 1), bgra(GREEN), "rewinding skips the default image again");
}

#[test]
fn a_still_png_is_not_an_animation() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("still.png");
    let mut encoder = png::Encoder::new(File::create(&path).unwrap(), 2, 2);
    encoder.set_color(png::ColorType::Rgba);
    encoder.write_header().unwrap().write_image_data(&fill(2, 2, RED)).unwrap();
    assert!(Apng::open(&path).unwrap().is_none());
}

#[test]
fn delays_follow_the_browser_minimum() {
    assert_eq!(frame_delay(Duration::ZERO), DEFAULT_FRAME_DELAY);
    assert_eq!(frame_delay(Duration::from_millis(19)), DEFAULT_FRAME_DELAY);
    assert_eq!(frame_delay(Duration::from_millis(20)), Duration::from_millis(20));
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("delays.png");
    let mut frames = [
        frame((0, 0, 1, 1), RED, png::DisposeOp::None, png::BlendOp::Source),
        frame((0, 0, 1, 1), GREEN, png::DisposeOp::None, png::BlendOp::Source),
    ];
    // A zero denominator means hundredths of a second.
    frames[0].delay = (25, 0);
    frames[1].delay = (0, 100);
    write_apng(&path, (1, 1), None, &frames);
    let mut apng = Apng::open(&path).unwrap().unwrap();
    let mut canvas = vec![0; 4];
    assert_eq!(apng.next(&mut canvas).unwrap(), Some(Duration::from_millis(250)));
    assert_eq!(apng.next(&mut canvas).unwrap(), Some(DEFAULT_FRAME_DELAY));
}

struct WebpFrame {
    /// Left and top must be even: the container stores them halved.
    region: (u32, u32, u32, u32),
    rgba: [u8; 4],
    duration_ms: u32,
    blend: bool,
    dispose: bool,
}

fn u24(value: u32) -> [u8; 3] {
    let b = value.to_le_bytes();
    [b[0], b[1], b[2]]
}

fn chunk(out: &mut Vec<u8>, name: &[u8; 4], body: &[u8]) {
    out.extend_from_slice(name);
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(body);
    if body.len() % 2 == 1 {
        out.push(0);
    }
}

/// Writes an animated WebP (WebP container specification, "Extended file format"): VP8X, ANIM, then one ANMF per
/// frame wrapping a lossless VP8L bitstream from `image-webp`'s encoder.
fn write_webp(path: &Path, size: (u32, u32), frames: &[WebpFrame]) {
    const ALPHA_FLAG: u8 = 0x10;
    const ANIMATION_FLAG: u8 = 0x02;
    let mut body = b"WEBP".to_vec();
    let mut vp8x = vec![ALPHA_FLAG | ANIMATION_FLAG, 0, 0, 0];
    vp8x.extend_from_slice(&u24(size.0 - 1));
    vp8x.extend_from_slice(&u24(size.1 - 1));
    chunk(&mut body, b"VP8X", &vp8x);
    // An opaque white background color, which a viewer may ignore (Peep clears to transparent).
    chunk(&mut body, b"ANIM", &[255, 255, 255, 255, 0, 0]);
    for frame in frames {
        let (x, y, w, h) = frame.region;
        let mut still = Vec::new();
        image_webp::WebPEncoder::new(&mut still).encode(&fill(w, h, frame.rgba), w, h, image_webp::ColorType::Rgba8).unwrap();
        // The encoder's file is RIFF, size, WEBP, then the VP8L chunk.
        let bitstream = &still[12..];
        let mut anmf = Vec::new();
        for value in [x / 2, y / 2, w - 1, h - 1, frame.duration_ms] {
            anmf.extend_from_slice(&u24(value));
        }
        anmf.push(u8::from(!frame.blend) << 1 | u8::from(frame.dispose));
        anmf.extend_from_slice(bitstream);
        chunk(&mut body, b"ANMF", &anmf);
    }
    let mut file = b"RIFF".to_vec();
    file.extend_from_slice(&(body.len() as u32).to_le_bytes());
    file.extend_from_slice(&body);
    std::fs::write(path, file).unwrap();
}

#[test]
fn webp_frames_follow_each_blend_and_dispose_bit() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ops.webp");
    let frames = [
        WebpFrame { region: (0, 0, 4, 4), rgba: RED, duration_ms: 70, blend: false, dispose: false },
        WebpFrame { region: (2, 2, 2, 2), rgba: HALF_BLUE, duration_ms: 70, blend: true, dispose: true },
        WebpFrame { region: (0, 0, 2, 2), rgba: CLEAR, duration_ms: 0, blend: false, dispose: false },
        WebpFrame { region: (2, 0, 2, 2), rgba: CLEAR, duration_ms: 70, blend: true, dispose: false },
    ];
    write_webp(&path, (4, 4), &frames);
    let mut webp = Webp::open(&path).unwrap().expect("animated");
    assert_eq!((webp.size(), webp.count()), ((4, 4), 4));
    let mut canvas = vec![0; 4 * 4 * 4];
    assert_eq!(webp.next(&mut canvas).unwrap(), Some(Duration::from_millis(70)));
    assert_eq!(at(&canvas, 4, 3, 3), bgra(RED));

    webp.next(&mut canvas).unwrap();
    let blended = at(&canvas, 4, 3, 3);
    assert!(blended[0] > 100 && blended[2] > 100 && blended[3] == 255, "half blue blended over red: {blended:?}");

    assert_eq!(webp.next(&mut canvas).unwrap(), Some(DEFAULT_FRAME_DELAY), "a zero duration shows for 100 ms");
    // Frame 1 disposed to the (transparent) background; frame 2 replaced its square without blending.
    assert_eq!(at(&canvas, 4, 3, 3)[3], 0);
    assert_eq!(at(&canvas, 4, 0, 0)[3], 0);
    assert_eq!(at(&canvas, 4, 0, 3), bgra(RED));

    webp.next(&mut canvas).unwrap();
    // Blending a clear frame leaves what was under it.
    assert_eq!(at(&canvas, 4, 3, 0), bgra(RED));

    assert_eq!(webp.next(&mut canvas).unwrap(), None);
    webp.rewind().unwrap();
    webp.next(&mut canvas).unwrap();
    assert_eq!(at(&canvas, 4, 0, 0), bgra(RED), "a new loop starts over from frame 0");
}

#[test]
fn a_still_webp_is_not_an_animation() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("still.webp");
    let mut still = Vec::new();
    image_webp::WebPEncoder::new(&mut still).encode(&fill(2, 2, RED), 2, 2, image_webp::ColorType::Rgba8).unwrap();
    std::fs::write(&path, still).unwrap();
    assert!(Webp::open(&path).unwrap().is_none());
}

/// A source of `frames` frames of `side` x `side` pixels, each filled with its index, that counts its decodes and
/// fails at frame `fail_at`.
struct Counting {
    side: u32,
    frames: u32,
    index: u32,
    fail_at: Option<u32>,
    decodes: Rc<Cell<u32>>,
    rewinds: Rc<Cell<u32>>,
}

impl FrameSource for Counting {
    fn size(&self) -> (u32, u32) {
        (self.side, self.side)
    }
    fn count(&self) -> u32 {
        self.frames
    }
    fn next(&mut self, canvas: &mut [u8]) -> Result<Option<Duration>> {
        if self.index == self.frames {
            return Ok(None);
        }
        if self.fail_at == Some(self.index) {
            return Err(failed("broken frame"));
        }
        canvas.fill(self.index as u8);
        self.index += 1;
        self.decodes.set(self.decodes.get() + 1);
        Ok(Some(Duration::from_millis(40)))
    }
    fn rewind(&mut self) -> Result<()> {
        self.index = 0;
        self.rewinds.set(self.rewinds.get() + 1);
        Ok(())
    }
}

fn counting(side: u32, frames: u32, fail_at: Option<u32>) -> (Player, Rc<Cell<u32>>, Rc<Cell<u32>>) {
    let (decodes, rewinds) = (Rc::new(Cell::new(0)), Rc::new(Cell::new(0)));
    let source = Counting { side, frames, index: 0, fail_at, decodes: decodes.clone(), rewinds: rewinds.clone() };
    (Player::new(Box::new(source)).unwrap(), decodes, rewinds)
}

#[test]
fn a_short_animation_replays_from_its_cache_and_stops_decoding() {
    let (mut player, decodes, rewinds) = counting(8, 3, None);
    for expected in [1, 2, 0, 1, 2, 0, 1] {
        player.advance().unwrap();
        assert_eq!(player.pixels()[0], expected);
    }
    assert_eq!(decodes.get(), 3, "each frame decoded once");
    assert_eq!(rewinds.get(), 0);
    assert!(player.source.is_none() && player.canvas.is_empty(), "the decoder and canvas are freed");
}

#[test]
fn a_long_animation_decodes_each_loop_with_flat_memory() {
    // 1024 x 1024 frames are 4 MiB each, so the cache gives up on the fifth.
    let (mut player, decodes, rewinds) = counting(1024, 6, None);
    for _ in 0..12 {
        player.advance().unwrap();
    }
    assert!(matches!(player.cache, Cache::Off));
    assert_eq!(rewinds.get(), 2);
    assert_eq!(decodes.get(), 13);
    assert_eq!(player.pixels()[0], 0);
}

#[test]
fn a_broken_frame_ends_the_loop_there_and_a_broken_first_frame_refuses_the_animation() {
    let (mut player, _, _) = counting(4, 5, Some(2));
    for expected in [1, 0, 1, 0] {
        player.advance().unwrap();
        assert_eq!(player.pixels()[0], expected);
    }
    assert!(player.note.as_deref().is_some_and(|n| n.contains("after frame 2")));
    let source = Counting { side: 4, frames: 5, index: 0, fail_at: Some(0), decodes: Rc::default(), rewinds: Rc::default() };
    assert!(Player::new(Box::new(source)).is_err());
}
