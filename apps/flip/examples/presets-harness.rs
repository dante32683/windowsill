//! The fixture harness for "Smallest, near-identical" (apps/flip/docs/smart-presets-plan.md, phase 3). It
//! runs on copies in a temp folder and prints Markdown tables for `docs/validation.md`. Build with the
//! `presets` feature (the default):
//!
//! ```text
//! cargo run --release -p flip --example presets-harness -- run <flip.exe> <photo>...
//! cargo run --release -p flip --example presets-harness -- reference <photo>...
//! cargo run --release -p flip --example presets-harness -- metric-memory
//! cargo run --release -p flip --example presets-harness -- flip-set <out dir> <photo>...
//! ```
//!
//! `run`: one `flip convert --preset smallest` process per photo, with its rounds, saving, wall time, and
//! peak working set. `reference`: the tile mean of the two settings the flip test already passed
//! (4:4:4 JPEG 80 and WebP 90), and the crate's whole-image score beside the tile mean where the photo is
//! small enough to score whole. `metric-memory`: the metric's peak bytes per pixel, from a child process
//! that scores one tile against a child that only holds the pixels. `flip-set`: for a blind flip
//! test, each photo encoded at the quality whose tile mean lands nearest 80, 85, and 90.
use anyhow::{Context, Result, bail};
use flip::metric;
use image::{DynamicImage, GenericImageView};
use std::{
    os::windows::io::AsRawHandle,
    path::{Path, PathBuf},
    process::{Child, Command},
    time::Instant,
};

/// Photos up to this many pixels are also scored whole, for the tile-mean comparison.
const WHOLE_SCORE_LIMIT_PIXELS: u64 = 8_500_000;
const MEGAPIXEL: f64 = 1_000_000.0;
const MEBIBYTE: f64 = 1024.0 * 1024.0;
/// Tile sides the memory probe scores: a full tile and the largest joined tile.
const PROBE_SIDES: [u32; 2] = [metric::TILE_SIDE, metric::MAX_TILE_SIDE];

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("run") => run(&args[1..]),
        Some("reference") => reference(&args[1..]),
        Some("metric-memory") => metric_memory(),
        Some("flip-set") => flip_set(&args[1..]),
        Some("breakdown") => breakdown(&args[1..]),
        Some("probe-score") => probe(&args[1..], true),
        Some("probe-hold") => probe(&args[1..], false),
        _ => bail!(
            "usage: run <flip.exe> <photo>... | reference <photo>... | metric-memory | flip-set <dir> <photo>..."
        ),
    }
}

/// Peak working set of a child that has exited, in bytes. The handle stays valid until `child` drops.
fn peak_working_set(child: &Child) -> Result<u64> {
    use windows::Win32::{
        Foundation::HANDLE,
        System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS},
    };
    let mut counters = PROCESS_MEMORY_COUNTERS {
        cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        ..Default::default()
    };
    // SAFETY: the handle is the child's open process handle and the struct is sized by `cb`.
    unsafe {
        K32GetProcessMemoryInfo(HANDLE(child.as_raw_handle()), &mut counters, counters.cb)
            .ok()
            .context("K32GetProcessMemoryInfo")?;
    }
    Ok(counters.PeakWorkingSetSize as u64)
}

/// Megapixels, or "-" for a format the `image` crate can't size (AVIF).
fn megapixels(path: &Path) -> String {
    match image::image_dimensions(path) {
        Ok((w, h)) => format!("{:.1}", f64::from(w) * f64::from(h) / MEGAPIXEL),
        Err(_) => "-".to_owned(),
    }
}

fn run(args: &[String]) -> Result<()> {
    let (flip, photos) = args
        .split_first()
        .context("run needs <flip.exe> and photos")?;
    println!("| Photo | MP | Rounds (quality: mean / min) | Final | Saving | Time | Peak |");
    println!("| --- | --- | --- | --- | --- | --- | --- |");
    let mut failures = 0;
    for photo in photos {
        let photo = Path::new(photo);
        let temp = tempfile::tempdir()?;
        let copy = temp.path().join(photo.file_name().context("photo name")?);
        std::fs::copy(photo, &copy)?;
        let before = std::fs::metadata(&copy)?.len();
        let started = Instant::now();
        let child = Command::new(flip)
            .args(["convert", "--json", "--preset", "smallest"])
            .arg(&copy)
            .env("FLIP_SETTINGS", temp.path().join("settings.json"))
            .env("FLIP_UNDO_ROOT", temp.path().join("undo"))
            // Its encoding ownership records too, out of the real %LOCALAPPDATA%\Flip\encoding.
            .env("FLIP_ENCODING_ROOT", temp.path().join("encoding"))
            .env(
                flip::learned::PATH_OVERRIDE,
                temp.path().join("learned.json"),
            )
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()?;
        let output = wait_keeping(child)?;
        let elapsed = started.elapsed().as_secs_f64();
        let peak = peak_working_set(&output.child)? as f64 / MEBIBYTE;
        let json: serde_json::Value = serde_json::from_slice(&output.stdout)
            .with_context(|| String::from_utf8_lossy(&output.stderr).into_owned())?;
        let row = &json["results"][0];
        let conversion = &row["conversion"];
        let report = &conversion["smallest"];
        let rounds: Vec<String> = report["rounds"]
            .as_array()
            .map(|r| {
                r.iter()
                    .map(|x| {
                        format!(
                            "{}: {:.1} / {:.1}",
                            x["quality"],
                            x["mean"].as_f64().unwrap_or(0.0),
                            x["min"].as_f64().unwrap_or(0.0)
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        let (final_text, saving) = if let Some(reason) = conversion["unchanged"]["reason"].as_str()
        {
            (
                reason
                    .trim_start_matches("Already as small as it gets: ")
                    .to_owned(),
                "0%".to_owned(),
            )
        } else if let Some(chosen) = report["chosen"].as_object() {
            let after = chosen["bytes"].as_u64().unwrap_or(before);
            (
                format!(
                    "{} → {}",
                    chosen["quality"],
                    conversion["plan"]["target"].as_str().unwrap_or("?")
                ),
                format!(
                    "{:.0}% ({} → {} KB)",
                    100.0 * (1.0 - after as f64 / before as f64),
                    before / 1024,
                    after / 1024
                ),
            )
        } else if let Some(path) = conversion["result"]["output"].as_str() {
            let after = std::fs::metadata(path)?.len();
            (
                format!(
                    "lossless → {}",
                    conversion["plan"]["target"].as_str().unwrap_or("?")
                ),
                format!(
                    "{:.0}% ({} → {} KB)",
                    100.0 * (1.0 - after as f64 / before as f64),
                    before / 1024,
                    after / 1024
                ),
            )
        } else {
            failures += 1;
            (
                row["error"]
                    .as_str()
                    .unwrap_or("missing conversion result")
                    .to_owned(),
                "-".to_owned(),
            )
        };
        println!(
            "| {} | {} | {} | {} | {} | {:.1} s | {:.0} MiB |",
            photo.file_name().unwrap().to_string_lossy(),
            megapixels(photo),
            rounds.join("; "),
            final_text,
            saving,
            elapsed,
            peak
        );
    }
    anyhow::ensure!(failures == 0, "{failures} fixture conversions failed");
    Ok(())
}

struct Finished {
    child: Child,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}
/// `Child::wait_with_output` would consume the child and close its handle; the peak working set needs
/// the handle after the exit, so this waits while keeping it.
fn wait_keeping(mut child: Child) -> Result<Finished> {
    use std::io::Read;
    let mut stdout = Vec::new();
    let mut err = child.stderr.take().context("stderr")?;
    let reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = err.read_to_end(&mut bytes);
        bytes
    });
    child
        .stdout
        .take()
        .context("stdout")?
        .read_to_end(&mut stdout)?;
    child.wait()?;
    let stderr = reader.join().unwrap_or_default();
    Ok(Finished {
        child,
        stdout,
        stderr,
    })
}

fn decode(path: &Path) -> Result<DynamicImage> {
    Ok(image::ImageReader::open(path)?
        .with_guessed_format()?
        .decode()?)
}

/// 4:4:4 JPEG at `quality`, or lossy WebP at `quality` when `webp`, decoded back.
fn encode_reference(image: &DynamicImage, quality: u8, webp: bool) -> Result<(DynamicImage, u64)> {
    let bytes = if webp {
        let rgb = image.to_rgb8();
        let rgba = image.to_rgba8();
        let mut config = webp::WebPConfig::new().map_err(|_| anyhow::anyhow!("WebP config"))?;
        config.quality = f32::from(quality);
        config.method = 2;
        let encoder = if image.color().has_alpha() {
            webp::Encoder::from_rgba(&rgba, image.width(), image.height())
        } else {
            webp::Encoder::from_rgb(&rgb, image.width(), image.height())
        };
        encoder
            .encode_advanced(&config)
            .map_err(|e| anyhow::anyhow!("{e:?}"))?
            .to_vec()
    } else {
        let rgb = image.to_rgb8();
        let mut bytes = Vec::new();
        let mut encoder = jpeg_encoder::Encoder::new(&mut bytes, quality);
        encoder.set_sampling_factor(jpeg_encoder::SamplingFactor::R_4_4_4);
        encoder.encode(
            rgb.as_raw(),
            image.width() as u16,
            image.height() as u16,
            jpeg_encoder::ColorType::Rgb,
        )?;
        bytes
    };
    let decoded = image::load_from_memory(&bytes)?;
    Ok((decoded, bytes.len() as u64))
}

/// The reference encodes are RGB (4:4:4 JPEG and WebP without alpha), so an alpha source is composited
/// over white first; otherwise the tile score would composite the source and not the candidate.
fn over_white(image: DynamicImage) -> DynamicImage {
    if !image.color().has_alpha() {
        return image;
    }
    let rgba = image.to_rgba8();
    DynamicImage::ImageRgb8(image::RgbImage::from_fn(
        rgba.width(),
        rgba.height(),
        |x, y| {
            let [r, g, b, a] = rgba.get_pixel(x, y).0;
            let over = |c: u8| {
                ((u32::from(c) * u32::from(a) + 255 * (255 - u32::from(a)) + 127) / 255) as u8
            };
            image::Rgb([over(r), over(g), over(b)])
        },
    ))
}

fn whole_score(a: &DynamicImage, b: &DynamicImage) -> Result<f64> {
    let (w, h) = a.dimensions();
    let a = a.to_rgb8();
    let b = b.to_rgb8();
    let stride = w as usize * 3;
    let a = fast_ssim2::PixelSlice::new(
        a.as_raw(),
        w,
        h,
        stride,
        fast_ssim2::PixelDescriptor::RGB8_SRGB,
    )
    .map_err(|e| anyhow::anyhow!("{e}"))?;
    let b = fast_ssim2::PixelSlice::new(
        b.as_raw(),
        w,
        h,
        stride,
        fast_ssim2::PixelDescriptor::RGB8_SRGB,
    )
    .map_err(|e| anyhow::anyhow!("{e}"))?;
    fast_ssim2::compute_ssimulacra2(&a, &b).map_err(|e| anyhow::anyhow!("{e}"))
}

fn reference(photos: &[String]) -> Result<()> {
    println!(
        "| Photo | MP | JPEG 80 4:4:4 tile mean / min | whole | WebP 90 tile mean / min | whole |"
    );
    println!("| --- | --- | --- | --- | --- | --- |");
    for photo in photos {
        let path = Path::new(photo);
        let source = over_white(decode(path)?);
        let pixels = u64::from(source.width()) * u64::from(source.height());
        let mut cells = Vec::new();
        for (quality, webp) in [(80, false), (90, true)] {
            let (candidate, _) = encode_reference(&source, quality, webp)?;
            let tiles = metric::score(&source, &candidate, metric::MAX_THREADS)?;
            cells.push(format!("{:.1} / {:.1}", tiles.mean, tiles.min));
            cells.push(if pixels <= WHOLE_SCORE_LIMIT_PIXELS {
                format!("{:.1}", whole_score(&source, &candidate)?)
            } else {
                "-".to_owned()
            });
        }
        println!(
            "| {} | {:.1} | {} |",
            path.file_name().unwrap().to_string_lossy(),
            pixels as f64 / MEGAPIXEL,
            cells.join(" | ")
        );
    }
    Ok(())
}

/// Spawns this executable on `mode` with a square of `side`, and returns its peak working set.
fn probe_peak(mode: &str, side: u32) -> Result<u64> {
    let exe = std::env::current_exe()?;
    let mut child = Command::new(exe)
        .arg(mode)
        .arg(side.to_string())
        .stdout(std::process::Stdio::null())
        .spawn()?;
    let status = child.wait()?;
    if !status.success() {
        bail!("{mode} {side} failed");
    }
    peak_working_set(&child)
}

fn probe(args: &[String], score: bool) -> Result<()> {
    let side: u32 = args.first().context("side")?.parse()?;
    let a = DynamicImage::ImageRgb8(image::RgbImage::from_fn(side, side, |x, y| {
        image::Rgb([(x % 251) as u8, (y % 241) as u8, ((x * y) % 239) as u8])
    }));
    let b = DynamicImage::ImageRgb8(image::RgbImage::from_fn(side, side, |x, y| {
        image::Rgb([
            ((x + 1) % 251) as u8,
            (y % 241) as u8,
            ((x * y + 3) % 239) as u8,
        ])
    }));
    if score {
        let result = metric::score(&a, &b, 1)?;
        println!("{result:?}");
    } else {
        println!("{}", a.width() + b.width());
    }
    Ok(())
}

/// Where a round's time goes on one photo: the JPEG encode, the decode, and the tile score on one and on
/// four threads.
fn breakdown(photos: &[String]) -> Result<()> {
    println!("| Photo | MP | Encode | Decode | Score, 1 thread | Score, 4 threads |");
    println!("| --- | --- | --- | --- | --- | --- |");
    for photo in photos {
        let path = Path::new(photo);
        let source = decode(path)?;
        let rgb = source.to_rgb8();
        let started = Instant::now();
        let mut bytes = Vec::new();
        let mut encoder = jpeg_encoder::Encoder::new(&mut bytes, 85);
        encoder.set_sampling_factor(jpeg_encoder::SamplingFactor::R_4_2_0);
        encoder.set_progressive(true);
        encoder.set_optimized_huffman_tables(true);
        encoder.encode(
            rgb.as_raw(),
            source.width() as u16,
            source.height() as u16,
            jpeg_encoder::ColorType::Rgb,
        )?;
        let encode = started.elapsed().as_secs_f64();
        let started = Instant::now();
        let candidate = image::load_from_memory(&bytes)?;
        let decode = started.elapsed().as_secs_f64();
        let started = Instant::now();
        metric::score(&source, &candidate, 1)?;
        let one = started.elapsed().as_secs_f64();
        let started = Instant::now();
        metric::score(&source, &candidate, 4)?;
        let four = started.elapsed().as_secs_f64();
        println!(
            "| {} | {} | {encode:.2} s | {decode:.2} s | {one:.2} s | {four:.2} s |",
            path.file_name().unwrap().to_string_lossy(),
            megapixels(path)
        );
    }
    Ok(())
}

fn metric_memory() -> Result<()> {
    println!("| Tile side | Hold peak | Score peak | Metric bytes per pixel |");
    println!("| --- | --- | --- | --- |");
    for side in PROBE_SIDES {
        let hold = probe_peak("probe-hold", side)?;
        let scored = probe_peak("probe-score", side)?;
        let pixels = u64::from(side) * u64::from(side);
        println!(
            "| {side} | {:.1} MiB | {:.1} MiB | {:.0} |",
            hold as f64 / MEBIBYTE,
            scored as f64 / MEBIBYTE,
            scored.saturating_sub(hold) as f64 / pixels as f64
        );
    }
    Ok(())
}

/// Writes `<stem>-<score>.<ext>` beside the originals for the three scores, searching the quality whose
/// tile mean lands nearest each, in the photo's own lossy format (JPEG with 4:2:0, as the preset keeps a
/// phone photo's sampling; WebP for a PNG).
fn flip_set(args: &[String]) -> Result<()> {
    let (out, photos) = args
        .split_first()
        .context("flip-set needs <dir> and photos")?;
    let out = PathBuf::from(out);
    std::fs::create_dir_all(&out)?;
    println!("| Photo | Target | Quality | Tile mean / min | Bytes |");
    println!("| --- | --- | --- | --- | --- |");
    for photo in photos {
        let path = Path::new(photo);
        let source = decode(path)?;
        let webp = path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("png"));
        let stem = path.file_stem().unwrap().to_string_lossy();
        for target in [80.0, 85.0, 90.0] {
            let mut best: Option<(u8, metric::Score, Vec<u8>)> = None;
            let (mut low, mut high) = (60u8, 97u8);
            while low <= high {
                let quality = low.midpoint(high);
                let (bytes, candidate) = encode_set(&source, quality, webp)?;
                let score = metric::score(&source, &candidate, metric::MAX_THREADS)?;
                if best
                    .as_ref()
                    .is_none_or(|(_, s, _)| (score.mean - target).abs() < (s.mean - target).abs())
                {
                    best = Some((quality, score, bytes));
                }
                if score.mean < target {
                    low = quality + 1;
                } else if quality == 0 {
                    break;
                } else {
                    high = quality - 1;
                }
            }
            let (quality, score, bytes) = best.context("no candidate")?;
            let name = format!(
                "{stem}-{}.{}",
                target as u8,
                if webp { "webp" } else { "jpg" }
            );
            std::fs::write(out.join(&name), &bytes)?;
            println!(
                "| {} | {} | {quality} | {:.1} / {:.1} | {} |",
                name,
                target,
                score.mean,
                score.min,
                bytes.len()
            );
        }
    }
    Ok(())
}

fn encode_set(image: &DynamicImage, quality: u8, webp: bool) -> Result<(Vec<u8>, DynamicImage)> {
    let bytes = if webp {
        let rgb = image.to_rgb8();
        let rgba = image.to_rgba8();
        let mut config = webp::WebPConfig::new().map_err(|_| anyhow::anyhow!("WebP config"))?;
        config.quality = f32::from(quality);
        config.method = 2;
        // An alpha source keeps its alpha, as the preset does; an RGB-only candidate scored against an
        // alpha original measures the compositing, not the encode (every quality scored -128.9).
        let encoder = if image.color().has_alpha() {
            webp::Encoder::from_rgba(&rgba, image.width(), image.height())
        } else {
            webp::Encoder::from_rgb(&rgb, image.width(), image.height())
        };
        encoder
            .encode_advanced(&config)
            .map_err(|e| anyhow::anyhow!("{e:?}"))?
            .to_vec()
    } else {
        let rgb = image.to_rgb8();
        let mut bytes = Vec::new();
        let mut encoder = jpeg_encoder::Encoder::new(&mut bytes, quality);
        encoder.set_sampling_factor(jpeg_encoder::SamplingFactor::R_4_2_0);
        encoder.set_progressive(true);
        encoder.set_optimized_huffman_tables(true);
        encoder.encode(
            rgb.as_raw(),
            image.width() as u16,
            image.height() as u16,
            jpeg_encoder::ColorType::Rgb,
        )?;
        bytes
    };
    let decoded = image::load_from_memory(&bytes)?;
    Ok((bytes, decoded))
}
