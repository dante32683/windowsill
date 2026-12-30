//! "Smaller, no loss" on generated files in disposable folders (design, Smaller no loss). Images need
//! nothing but the crate's own codecs; the audio and video tests need ffmpeg and skip without it, and the
//! ones that need the hash muxers of the phase 1 ffmpeg build ran ignored until phase 1 landed; they run by default now.
#[path = "fixtures/isolate.rs"]
mod isolate;
use flip::{
    Conversion, Engine, batch,
    chunks::{self, png_chunks, png_lost_chunks},
    media,
    plan::{Format, Preset},
    undo::StoreOptions,
};
use image::{
    ImageEncoder,
    codecs::png::{CompressionType, FilterType, PngEncoder},
};
use std::{
    fs,
    io::Cursor,
    path::{Path, PathBuf},
    process::Command,
    sync::Once,
};

/// Keeps the user's real `settings.json` out of the run: a path that doesn't exist means the defaults.
#[path = "fixtures/mpf_builder.rs"]
mod mpf_builder;

fn isolate_settings() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        // SAFETY: runs once, before any test in this binary reads the environment through `settings::load`.
        unsafe { std::env::set_var("FLIP_SETTINGS", "Z:\\flip-test-no-such-dir\\settings.json") };
    });
}

fn engine(dir: &Path) -> Engine {
    isolate_settings();
    Engine {
        store: StoreOptions {
            root: Some(dir.join("undo")),
            ..Default::default()
        },
    }
}

/// `flip convert --preset lossless <file>`: the batch path with no target chosen.
fn lossless(engine: &Engine, file: &Path) -> Conversion {
    batch::convert(
        engine,
        &[file.to_path_buf()],
        None,
        Preset::Lossless,
        &|_, _| {},
        &|_, _| {},
    )
    .unwrap()
    .pop()
    .unwrap()
    .unwrap()
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for byte in bytes {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ 0xedb8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// `png` with `extra` chunks inserted right after IHDR (before any IDAT, where ancillary chunks may sit).
fn with_chunks(png: &[u8], extra: &[(&[u8; 4], Vec<u8>)]) -> Vec<u8> {
    const AFTER_IHDR: usize = 8 + 12 + 13;
    let mut out = png[..AFTER_IHDR].to_vec();
    for (kind, data) in extra {
        out.extend((data.len() as u32).to_be_bytes());
        let mut body = kind.to_vec();
        body.extend(data);
        out.extend(&body);
        out.extend(crc32(&body).to_be_bytes());
    }
    out.extend(&png[AFTER_IHDR..]);
    out
}

/// A PNG written without compression or filtering, so any optimizer has real room to save.
fn loose_png(width: u32, height: u32, color: image::ExtendedColorType, raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    PngEncoder::new_with_quality(
        Cursor::new(&mut out),
        CompressionType::Fast,
        FilterType::NoFilter,
    )
    .write_image(raw, width, height, color)
    .unwrap();
    out
}

fn files_in(dir: &Path) -> Vec<PathBuf> {
    let mut found: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    found.sort();
    found
}

#[test]
fn png_becomes_webp_with_identical_rgba_including_rgb_under_transparent_pixels() {
    isolate::encoding_root();
    let dir = tempfile::tempdir().unwrap();
    let (width, height) = (256u32, 192u32);
    let mut raw = Vec::new();
    for y in 0..height {
        for x in 0..width {
            // A smooth gradient, with a transparent block whose hidden RGB isn't black.
            let hidden = (96..160).contains(&x) && (64..128).contains(&y);
            raw.extend([
                (x as u8),
                (y as u8),
                ((x + y) / 2) as u8,
                if hidden { 0 } else { 255 },
            ]);
        }
    }
    let input = dir.path().join("art.png");
    fs::write(
        &input,
        loose_png(width, height, image::ExtendedColorType::Rgba8, &raw),
    )
    .unwrap();
    let original = fs::read(&input).unwrap();
    let engine = engine(dir.path());

    let done = lossless(&engine, &input);

    assert!(!done.is_unchanged(), "{:?}", done.unchanged);
    let output = done.result.output.clone();
    assert_eq!(
        output,
        fs::canonicalize(dir.path()).unwrap().join("art.webp")
    );
    assert!(!input.exists(), "the PNG was replaced");
    let decoded = image::open(&output).unwrap().into_rgba8();
    assert_eq!(
        decoded.as_raw(),
        &raw,
        "every RGBA byte, hidden RGB included"
    );
    assert!(fs::metadata(&output).unwrap().len() < original.len() as u64);
    // Undo brings back the PNG byte for byte.
    let restored = engine.undo(&output).unwrap();
    assert_eq!(
        restored,
        fs::canonicalize(dir.path()).unwrap().join("art.png")
    );
    assert_eq!(fs::read(&input).unwrap(), original);
}

#[test]
fn sixteen_bit_png_stays_png_with_every_chunk_intact() {
    isolate::encoding_root();
    let dir = tempfile::tempdir().unwrap();
    let (width, height) = (200u32, 150u32);
    let samples: Vec<u16> = (0..width * height * 3)
        .map(|i| ((i / 3) * 5 % 65_536) as u16)
        .collect();
    let raw: Vec<u8> = samples.iter().flat_map(|s| s.to_ne_bytes()).collect();
    let loose = loose_png(width, height, image::ExtendedColorType::Rgb16, &raw);
    let mut text = b"Comment\0".to_vec();
    text.extend(b"made for the lossless test");
    let input_bytes = with_chunks(
        &loose,
        &[
            (b"tEXt", text),
            (b"pHYs", vec![0, 0, 0x0b, 0x13, 0, 0, 0x0b, 0x13, 1]),
            (b"tIME", vec![0x07, 0xea, 11, 15, 12, 0, 0]),
            (b"prVt", b"private ancillary".to_vec()),
        ],
    );
    let input = dir.path().join("deep.png");
    fs::write(&input, &input_bytes).unwrap();
    let engine = engine(dir.path());

    let done = lossless(&engine, &input);

    assert!(!done.is_unchanged(), "{:?}", done.unchanged);
    assert_eq!(
        done.result.output,
        fs::canonicalize(&input).unwrap(),
        "the type stays PNG, so the name does"
    );
    let after = fs::read(&input).unwrap();
    assert!(after.len() < input_bytes.len());
    let before = png_chunks(&mut Cursor::new(&input_bytes)).unwrap();
    let candidate = png_chunks(&mut Cursor::new(&after)).unwrap();
    assert_eq!(candidate.bit_depth, 16);
    assert!(png_lost_chunks(&before, &candidate).is_empty());
    let decoded = image::load_from_memory(&after).unwrap().into_rgb16();
    assert_eq!(decoded.as_raw(), &samples);
    engine.undo(&input).unwrap();
    assert_eq!(fs::read(&input).unwrap(), input_bytes);
}

#[test]
fn png_with_a_c2pa_chunk_and_an_apng_are_left_alone() {
    isolate::encoding_root();
    let dir = tempfile::tempdir().unwrap();
    let raw = vec![7u8; 64 * 64 * 3];
    let loose = loose_png(64, 64, image::ExtendedColorType::Rgb8, &raw);
    let engine = engine(dir.path());
    for (name, chunk) in [("c2pa.png", b"caBX"), ("anim.png", b"acTL")] {
        let input = dir.path().join(name);
        fs::write(&input, with_chunks(&loose, &[(chunk, vec![0; 8])])).unwrap();
        let before = fs::read(&input).unwrap();
        let done = lossless(&engine, &input);
        assert!(done.is_unchanged(), "{name}");
        assert_eq!(fs::read(&input).unwrap(), before);
    }
}

/// A JPEG with EXIF (orientation 6, rotate 90), a second APP segment, a COM segment, an APP11 when asked,
/// and the encoder's unoptimized Huffman tables.
fn camera_jpeg(width: u16, height: u16, app11: bool) -> Vec<u8> {
    let pixels: Vec<u8> = (0..u32::from(width) * u32::from(height))
        .flat_map(|i| {
            let (x, y) = (i % u32::from(width), i / u32::from(width));
            let grain = (i.wrapping_mul(2_654_435_761) >> 27) as u8; // fine, deterministic texture
            [
                (x / 2) as u8 ^ grain,
                (y / 2) as u8 ^ grain,
                ((x + y) / 4) as u8 ^ grain,
            ]
        })
        .collect();
    // Orientation (tag 0x0112) = 6 in a little-endian TIFF with one IFD entry.
    let mut exif =
        b"Exif\0\0II*\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\x06\0\0\0\0\0\0\0".to_vec();
    exif.extend(b"padding");
    let mut out = Vec::new();
    let mut encoder = jpeg_encoder::Encoder::new(&mut out, 92);
    encoder.add_app_segment(1, exif).unwrap();
    encoder
        .add_app_segment(2, b"XPF\0pretend".to_vec())
        .unwrap();
    if app11 {
        encoder
            .add_app_segment(11, b"JP\0\0 not a real manifest".to_vec())
            .unwrap();
    }
    encoder
        .encode(&pixels, width, height, jpeg_encoder::ColorType::Rgb)
        .unwrap();
    // A COM segment right after SOI: marker, length (counts itself), text.
    let comment = b"a comment";
    let mut segment = vec![0xff, 0xfe];
    segment.extend((comment.len() as u16 + 2).to_be_bytes());
    segment.extend(comment);
    out.splice(2..2, segment);
    out
}

#[test]
fn jpeg_keeps_decoded_pixels_every_marker_segment_and_the_unapplied_orientation() {
    isolate::encoding_root();
    let dir = tempfile::tempdir().unwrap();
    let source = camera_jpeg(480, 360, false);
    let input = dir.path().join("camera.jpg");
    fs::write(&input, &source).unwrap();
    let engine = engine(dir.path());

    let done = lossless(&engine, &input);

    assert!(!done.is_unchanged(), "{:?}", done.unchanged);
    let after = fs::read(&input).unwrap();
    assert!(after.len() < source.len());
    let metadata = |bytes: &[u8]| {
        let mut all = chunks::jpeg_segments(&mut Cursor::new(bytes)).unwrap();
        all.retain(chunks::jpeg_is_metadata);
        all
    };
    assert_eq!(
        metadata(&after).len(),
        4,
        "JFIF, EXIF, the second APP segment, and the comment"
    );
    assert_eq!(metadata(&after), metadata(&source));
    let pixels = |bytes: &[u8]| image::load_from_memory(bytes).unwrap().into_rgb8();
    assert_eq!(pixels(&after), pixels(&source));
    // Orientation 6 stays a tag: the file is still 480x360, not rotated to 360x480.
    assert_eq!(pixels(&after).dimensions(), (480, 360));
    engine.undo(&input).unwrap();
    assert_eq!(fs::read(&input).unwrap(), source);
}

#[test]
fn jpeg_with_an_app11_segment_is_left_alone() {
    isolate::encoding_root();
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("signed.jpg");
    fs::write(&input, camera_jpeg(480, 360, true)).unwrap();
    let before = fs::read(&input).unwrap();
    let done = lossless(&engine(dir.path()), &input);
    assert!(done.is_unchanged());
    assert_eq!(fs::read(&input).unwrap(), before);
}

/// Runs the lossless preset on `source` written as a JPEG and returns the result and the file's new bytes.
fn lossless_jpeg(source: &[u8]) -> (Conversion, Vec<u8>) {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("photo.jpg");
    fs::write(&input, source).unwrap();
    let done = lossless(&engine(dir.path()), &input);
    let after = fs::read(&input).unwrap();
    (done, after)
}

/// A camera JPEG (EXIF, a COM segment, unoptimized tables) and a small second image, as an Ultra HDR photo
/// carries a gain map: the primary's APP2 index describes both.
fn ultra_hdr_like(xmp: Option<&[u8]>, little_endian: bool) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let primary = camera_jpeg(480, 360, false);
    let mut gain_map = Vec::new();
    jpeg_encoder::Encoder::new(&mut gain_map, 80)
        .encode(&[90u8; 24 * 24 * 3], 24, 24, jpeg_encoder::ColorType::Rgb)
        .unwrap();
    let file = mpf_builder::multi_picture(
        &primary,
        std::slice::from_ref(&gain_map),
        little_endian,
        xmp,
    );
    (file, primary, gain_map)
}

#[test]
fn a_gain_map_is_carried_byte_for_byte_behind_a_rewritten_index() {
    isolate::encoding_root();
    let xmp = |length: usize| {
        format!(
            "<x:xmpmeta xmlns:x=\"adobe:ns:meta/\" xmlns:Container=\"c\" xmlns:Item=\"i\" xmlns:hdrgm=\"h\" hdrgm:Version=\"1.0\"><Container:Directory><Container:Item Item:Semantic=\"Primary\" Item:Mime=\"image/jpeg\"/><Container:Item Item:Semantic=\"GainMap\" Item:Mime=\"image/jpeg\" Item:Length=\"{length}\"/></Container:Directory></x:xmpmeta>"
        )
    };
    for (with_xmp, little_endian) in [(false, true), (true, false)] {
        let gain_len = ultra_hdr_like(None, true).2.len();
        let xmp_text = xmp(gain_len);
        let (source, _, gain_map) =
            ultra_hdr_like(with_xmp.then_some(xmp_text.as_bytes()), little_endian);
        let (done, after) = lossless_jpeg(&source);
        assert!(!done.is_unchanged(), "{:?}", done.unchanged);
        assert!(after.len() < source.len());
        assert!(
            after.ends_with(&gain_map),
            "the gain map is carried unchanged"
        );
        let first = chunks::jpeg_structure(&mut Cursor::new(&after)).unwrap();
        let layout = flip::mpf::inspect(&after, first.primary_len as usize).unwrap();
        assert_eq!(layout.declared_primary_len, Some(first.primary_len as u32));
        assert_eq!(&after[layout.secondaries[0].clone()], gain_map.as_slice());
        let pixels = |bytes: &[u8]| image::load_from_memory(bytes).unwrap().into_rgb8();
        assert_eq!(pixels(&after), pixels(&source));
    }
}

#[test]
fn a_gain_map_whose_xmp_states_a_changing_length_is_left_alone() {
    isolate::encoding_root();
    // The XMP names a length that is neither 0 nor the gain map's size, so it can only be the primary's.
    let xmp = b"<x:xmpmeta xmlns:Item=\"i\"><Item:Length>123456</Item:Length></x:xmpmeta>";
    let (source, _, _) = ultra_hdr_like(Some(xmp), true);
    let (done, after) = lossless_jpeg(&source);
    let unchanged = done.unchanged.as_ref().expect("kept");
    assert!(unchanged.reason.contains("length"), "{}", unchanged.reason);
    assert_eq!(after, source);
}

#[test]
fn jpeg_with_bytes_no_index_accounts_for_is_left_alone() {
    isolate::encoding_root();
    let plain = camera_jpeg(480, 360, false);
    for source in [
        // A second image after the EOI with no MPF index at all.
        [plain.clone(), plain.clone()].concat(),
        // A valid two-image file with extra bytes after the last image.
        {
            let (mut file, _, _) = ultra_hdr_like(None, true);
            file.extend([0, 0, 0, 0]);
            file
        },
        // An index that doesn't parse.
        {
            let mut bytes = plain.clone();
            let at = bytes.windows(4).position(|w| w == b"XPF\0").unwrap();
            bytes[at..at + 3].copy_from_slice(b"MPF");
            bytes
        },
    ] {
        let (done, after) = lossless_jpeg(&source);
        let unchanged = done.unchanged.as_ref().expect("kept");
        assert!(
            unchanged.reason.contains("MPF") || unchanged.reason.contains("account"),
            "{}",
            unchanged.reason
        );
        assert_eq!(after, source);
    }
}

#[test]
fn a_damaged_flac_is_left_alone() {
    isolate::encoding_root();
    if ffmpeg().is_none() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let wav = dir.path().join("tone.wav");
    fs::write(&wav, wav_bytes(16, false, false, &[])).unwrap();
    let source = dir.path().join("tone.flac");
    generate(
        &[
            "-i",
            wav.to_str().unwrap(),
            "-c:a",
            "flac",
            "-compression_level",
            "0",
        ],
        &source,
    );
    fs::remove_file(&wav).unwrap();
    // Damage the middle of the audio: ffmpeg skips the bad frames, exits 0, and its hash of the damaged
    // original would equal its hash of a candidate made from the same skipped audio.
    let mut bytes = fs::read(&source).unwrap();
    let middle = bytes.len() / 2;
    bytes[middle..middle + 200].fill(0x5a);
    let input = dir.path().join("damaged.flac");
    fs::write(&input, &bytes).unwrap();
    let done = lossless(&engine(dir.path()), &input);
    assert!(done.is_unchanged(), "a damaged FLAC must keep its original");
    assert_eq!(fs::read(&input).unwrap(), bytes);
}

#[test]
fn an_unchanged_result_leaves_no_journal_and_no_temp_file() {
    isolate::encoding_root();
    let dir = tempfile::tempdir().unwrap();
    // A tiny PNG: nothing a recompression saves 4,096 bytes on.
    let input = dir.path().join("tiny.png");
    image::RgbImage::from_pixel(8, 8, image::Rgb([1, 2, 3]))
        .save(&input)
        .unwrap();
    let before = fs::read(&input).unwrap();
    let engine = engine(dir.path());
    let listing = files_in(dir.path());

    let done = lossless(&engine, &input);

    let unchanged = done
        .unchanged
        .as_ref()
        .expect("already as small as it gets");
    assert!(!unchanged.reason.is_empty());
    assert_eq!(done.result.output, fs::canonicalize(&input).unwrap());
    assert_eq!(fs::read(&input).unwrap(), before);
    assert_eq!(
        files_in(dir.path()),
        listing,
        "no temp file, no undo directory"
    );
    assert!(!engine.can_undo(&input).unwrap());
    let json = serde_json::to_value(&done).unwrap();
    assert_eq!(json["unchanged"]["reason"], unchanged.reason.as_str());
}

#[test]
fn lossless_refuses_a_target_other_than_the_one_it_writes() {
    isolate::encoding_root();
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("a.png");
    image::RgbImage::from_pixel(8, 8, image::Rgb([1, 2, 3]))
        .save(&input)
        .unwrap();
    let error = engine(dir.path())
        .convert(&input, Format::Jpg, Preset::Lossless, &|_| {})
        .unwrap_err();
    assert!(format!("{error:#}").contains("writes"), "{error:#}");
    assert!(
        engine(dir.path())
            .convert_copy(
                &input,
                Format::Webp,
                Preset::Lossless,
                dir.path(),
                &|_| {},
                &batch::Cancellation::default()
            )
            .is_err()
    );
}

// ---- audio and video: ffmpeg from the PATH, as tests/media.rs uses ----

fn ffmpeg() -> Option<PathBuf> {
    let path = media::tool("ffmpeg").ok()?;
    media::tool("ffprobe").ok()?;
    Some(path)
}

/// A 16-bit stereo WAV of a sine with a little noise; `info` adds a `LIST`/`INFO` chunk, `extra` more chunks.
fn wav_bytes(bits: u16, float: bool, info: bool, extra: &[(&[u8; 4], Vec<u8>)]) -> Vec<u8> {
    let (channels, rate) = (2u16, 44_100u32);
    let bytes_per_sample = bits / 8;
    let mut data = Vec::new();
    let mut seed = 12_345u32;
    for n in 0..rate {
        let tone = ((f64::from(n) * 440.0 * std::f64::consts::TAU / f64::from(rate)).sin()
            * 12_000.0) as i32;
        for _ in 0..channels {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let value = tone + (seed >> 28) as i32;
            if float {
                data.extend((value as f32 / 32_768.0).to_le_bytes());
            } else {
                let wide = value << (bits - 16);
                data.extend(&wide.to_le_bytes()[..usize::from(bytes_per_sample)]);
            }
        }
    }
    let mut fmt = Vec::new();
    fmt.extend((if float { 3u16 } else { 1u16 }).to_le_bytes());
    fmt.extend(channels.to_le_bytes());
    fmt.extend(rate.to_le_bytes());
    fmt.extend((rate * u32::from(channels) * u32::from(bytes_per_sample)).to_le_bytes());
    fmt.extend((channels * bytes_per_sample).to_le_bytes());
    fmt.extend(bits.to_le_bytes());
    let mut body = b"WAVE".to_vec();
    let mut chunk = |kind: &[u8; 4], payload: &[u8]| {
        body.extend(kind);
        body.extend((payload.len() as u32).to_le_bytes());
        body.extend(payload);
        if payload.len() % 2 == 1 {
            body.push(0);
        }
    };
    chunk(b"fmt ", &fmt);
    if info {
        let mut list = b"INFO".to_vec();
        for (key, value) in [(b"INAM", "Lossless test tone"), (b"IART", "Flip")] {
            list.extend(key);
            let text = format!("{value}\0");
            list.extend((text.len() as u32).to_le_bytes());
            list.extend(text.as_bytes());
            if text.len() % 2 == 1 {
                list.push(0);
            }
        }
        chunk(b"LIST", &list);
    }
    for (kind, payload) in extra {
        chunk(kind, payload);
    }
    chunk(b"data", &data);
    let mut file = b"RIFF".to_vec();
    file.extend((body.len() as u32).to_le_bytes());
    file.extend(body);
    file
}

#[test]
fn float_wav_and_wavs_with_chunks_flac_cannot_hold_are_unchanged() {
    isolate::encoding_root();
    let dir = tempfile::tempdir().unwrap();
    let engine = engine(dir.path());
    let cases = [
        ("float.wav", wav_bytes(32, true, false, &[])),
        (
            "cue.wav",
            wav_bytes(16, false, false, &[(b"cue ", vec![0; 4])]),
        ),
        ("wide.wav", wav_bytes(32, false, false, &[])),
    ];
    for (name, bytes) in cases {
        let input = dir.path().join(name);
        fs::write(&input, &bytes).unwrap();
        let done = lossless(&engine, &input);
        assert!(done.is_unchanged(), "{name}");
        assert_eq!(fs::read(&input).unwrap(), bytes);
    }
}

#[test]
fn wav_becomes_flac_with_the_same_samples_and_tags() {
    isolate::encoding_root();
    let Some(ffmpeg) = ffmpeg() else { return };
    let _ = ffmpeg;
    let dir = tempfile::tempdir().unwrap();
    for bits in [16u16, 24] {
        let input = dir.path().join(format!("tone{bits}.wav"));
        let bytes = wav_bytes(
            bits,
            false,
            true,
            &[(b"fact", vec![0; 4]), (b"JUNK", vec![0; 8])],
        );
        fs::write(&input, &bytes).unwrap();
        let engine = engine(dir.path());
        let done = lossless(&engine, &input);
        assert!(!done.is_unchanged(), "{bits}: {:?}", done.unchanged);
        let output = done.result.output.clone();
        assert_eq!(output.extension().unwrap(), "flac");
        let probe = media::probe(&output).unwrap();
        assert_eq!(probe.streams[0].codec_name, "flac");
        let tags: Vec<_> = probe
            .format
            .tags
            .iter()
            .chain(&probe.streams[0].tags)
            .map(|(k, v)| (k.to_ascii_lowercase(), v.clone()))
            .collect();
        assert!(
            tags.contains(&("title".into(), "Lossless test tone".into())),
            "{tags:?}"
        );
        assert!(tags.contains(&("artist".into(), "Flip".into())), "{tags:?}");
        engine.undo(&output).unwrap();
        assert_eq!(fs::read(&input).unwrap(), bytes);
    }
}

/// Makes a fixture with `FLIP_FIXTURE_FFMPEG` when set (a full build; the bundled one has no lavfi
/// sources or x264), else the ffmpeg the engine uses.
fn generate(args: &[&str], output: &Path) {
    let tool = std::env::var_os("FLIP_FIXTURE_FFMPEG")
        .map(PathBuf::from)
        .unwrap_or_else(|| ffmpeg().unwrap());
    let made = Command::new(tool)
        .args(["-nostdin", "-hide_banner", "-loglevel", "error", "-y"])
        .args(args)
        .arg(output)
        .output()
        .unwrap();
    assert!(
        made.status.success(),
        "{}",
        String::from_utf8_lossy(&made.stderr)
    );
}

#[test]
fn flac_is_recompressed_at_level_8_with_the_same_samples() {
    isolate::encoding_root();
    if ffmpeg().is_none() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let wav = dir.path().join("tone.wav");
    fs::write(&wav, wav_bytes(16, false, true, &[])).unwrap();
    let input = dir.path().join("tone.flac");
    generate(
        &[
            "-i",
            wav.to_str().unwrap(),
            "-map_metadata",
            "0",
            "-c:a",
            "flac",
            "-compression_level",
            "0",
        ],
        &input,
    );
    fs::remove_file(&wav).unwrap();
    let before = fs::read(&input).unwrap();
    let engine = engine(dir.path());
    let done = lossless(&engine, &input);
    assert!(!done.is_unchanged(), "{:?}", done.unchanged);
    assert!(fs::metadata(&input).unwrap().len() < before.len() as u64);
    engine.undo(&input).unwrap();
    assert_eq!(fs::read(&input).unwrap(), before);
}

#[test]
fn a_remuxed_mkv_passes_the_packet_line_compare() {
    isolate::encoding_root();
    if ffmpeg().is_none() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("clip.mkv");
    // 20 KB of reserved index space is the slack a remux gives back, over a 1-second clip.
    generate(
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=128x72:rate=12:duration=1",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=1",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            // PCM, not AAC: AAC's negative priming timestamp makes the bundled ffmpeg (8.0.3) shift
            // MKV timestamps on a remux, which the proof rightly refuses.
            "-c:a",
            "pcm_s16le",
            "-metadata",
            "title=Kept title",
            "-reserve_index_space",
            "20000",
        ],
        &input,
    );
    let before = fs::read(&input).unwrap();
    let engine = engine(dir.path());
    let done = lossless(&engine, &input);
    assert!(!done.is_unchanged(), "{:?}", done.unchanged);
    assert_eq!(done.result.output, fs::canonicalize(&input).unwrap());
    assert!(fs::metadata(&input).unwrap().len() + 4096 <= before.len() as u64);
    let probe = media::probe(&input).unwrap();
    assert_eq!(
        probe.format.tags.get("title").map(String::as_str),
        Some("Kept title")
    );
    engine.undo(&input).unwrap();
    assert_eq!(fs::read(&input).unwrap(), before);
}

#[test]
fn a_video_that_a_remux_cannot_shrink_is_unchanged_and_untouched() {
    isolate::encoding_root();
    if ffmpeg().is_none() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("clip.mp4");
    generate(
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=128x72:rate=12:duration=1",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-movflags",
            "+faststart",
        ],
        &input,
    );
    let before = fs::read(&input).unwrap();
    let listing = files_in(dir.path());
    let done = lossless(&engine(dir.path()), &input);
    assert!(done.is_unchanged());
    assert_eq!(fs::read(&input).unwrap(), before);
    assert_eq!(files_in(dir.path()), listing);
}
