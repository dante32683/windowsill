//! Calibration and measurement for "Matching a JPEG source" (apps/flip/docs/design.md): a plain
//! conversion from a JPEG takes the source's quality, and WebP and AVIF take the quality that scores the
//! same. Runs on decoded copies in a temp folder and prints Markdown for `docs/validation.md`. Build with
//! the `presets` feature (the default) and the pinned libheif beside the example or in FLIP_HEIF_LIBRARY:
//!
//! ```text
//! cargo run --release -p flip --example jpeg-match -- calibrate <photo>...
//! cargo run --release -p flip --example jpeg-match -- measure <photo>...
//! cargo run --release -p flip --example jpeg-match -- measure-files <jpeg>...
//! ```
//!
//! `calibrate`: each photo, shrunk to at most `REFERENCE_MAX_SIDE` (which also averages away its own
//! compression) is the pristine reference. For each row quality and subsampling, a JPEG from Flip's
//! encoder is scored against it (SSIMULACRA2 tile mean, `flip::metric`). Then binary searches find, for
//! WebP and AVIF, the lowest quality that scores at least as high against the reference (the same
//! quality as the JPEG) and the lowest whose encode of the JPEG's decode scores at least Smallest's
//! threshold against that decode (looks the same as the JPEG); a row takes the larger. Prints every
//! photo's result, then the per-row medians, which `src/plan/jpeg_match.rs` stores.
//!
//! `measure`: each photo, shrunk the same way, is encoded as a 4:2:0 JPEG at each `MEASURE_QUALITIES`
//! (a stand-in for a phone or web JPEG), and that JPEG goes through `flip::images::convert` (the real
//! plain-conversion path) to AVIF, WebP, and JPG, and the AVIF and WebP results back to JPG. Each output
//! is compared with the fixed settings Flip used before (JPEG 90 4:4:4, WebP 95, AVIF 94 4:4:4) by size
//! and by its score against the source JPEG and against the pristine reference. `measure-files` does the
//! same with real JPEG files as the sources, at full size, scored against the source only.
use anyhow::{Context, Result, bail};
use flip::{
    images,
    jpeg_quality::Subsampling,
    metric,
    plan::{self, Format, Preset},
};
use image::DynamicImage;
use std::{
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
};

/// The JPEG qualities the calibration rows hold. Below 50 the IJG scale changes shape; the top rows are
/// where phone cameras sit (Pixel 94 to 97 on the photos checked).
const ROWS: [u8; 11] = [50, 60, 70, 75, 80, 85, 90, 93, 95, 97, 98];
/// Long side of the reference: about the Kodak set's 768 px, so a 12 MP camera JPEG's own artifacts
/// average out and the calibration's AVIF searches stay within minutes (one 768x512 photo, both
/// subsamplings, took 260 s on a desktop PC).
const REFERENCE_MAX_SIDE: u32 = 1024;
/// The source qualities `measure` simulates.
const MEASURE_QUALITIES: [u8; 3] = [75, 85, 95];
/// The fixed values a plain conversion used for every source before matching (apps/flip/docs/design.md).
const FIXED_JPEG: u8 = 90;
const FIXED_WEBP: u8 = 95;
const FIXED_AVIF: u8 = 94;
/// Each photo's metric runs on this many threads; photos run in parallel up to `PARALLEL_PHOTOS`.
const METRIC_THREADS: usize = 2;
const PARALLEL_PHOTOS: usize = 8;
const QUALITY_MIN: u8 = 1;
const QUALITY_MAX: u8 = 100;

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let photos: Vec<PathBuf> = args.iter().skip(1).map(PathBuf::from).collect();
    match args.first().map(String::as_str) {
        Some("calibrate") => calibrate(&photos),
        Some("measure") => measure(&photos),
        Some("measure-files") => measure_files(&photos),
        _ => bail!("usage: calibrate <photo>... | measure <photo>... | measure-files <jpeg>..."),
    }
}

/// The photo decoded and shrunk to at most `REFERENCE_MAX_SIDE`, as 8-bit RGB.
fn reference(path: &Path) -> Result<DynamicImage> {
    let image = image::open(path).with_context(|| path.display().to_string())?;
    let image = if image.width().max(image.height()) > REFERENCE_MAX_SIDE {
        image.resize(
            REFERENCE_MAX_SIDE,
            REFERENCE_MAX_SIDE,
            image::imageops::FilterType::Lanczos3,
        )
    } else {
        image
    };
    Ok(DynamicImage::ImageRgb8(image.to_rgb8()))
}

fn decode(bytes: &[u8], target: Format, scratch: &Path) -> Result<DynamicImage> {
    let pixels = if target == Format::Avif {
        let path = scratch.join("decode.avif");
        std::fs::write(&path, bytes)?;
        flip::heif::decode(&path)?.pixels
    } else {
        image::load_from_memory(bytes)?
    };
    Ok(DynamicImage::ImageRgb8(pixels.to_rgb8()))
}

fn score(reference: &DynamicImage, candidate: &DynamicImage) -> Result<f64> {
    Ok(metric::score(reference, candidate, METRIC_THREADS)?.mean)
}

/// One encode: its quality, bytes, and score.
#[derive(Clone, Copy)]
struct Point {
    quality: u8,
    bytes: usize,
    score: f64,
}

/// Encodes `input` as `target` and scores the result against `against`.
fn encode_point(
    input: &DynamicImage,
    against: &DynamicImage,
    target: Format,
    quality: u8,
    subsampling: Subsampling,
    scratch: &Path,
) -> Result<Point> {
    let bytes = images::encode_photo(input, target, quality, subsampling)?;
    let decoded = decode(&bytes, target, scratch)?;
    Ok(Point {
        quality,
        bytes: bytes.len(),
        score: score(against, &decoded)?,
    })
}

/// The lowest quality at which `input` encoded as `target` scores at least `aim` against `against`, by
/// binary search (scores rise with quality, give or take noise a step wide); None when even the top
/// quality falls short.
fn lowest_reaching(
    input: &DynamicImage,
    against: &DynamicImage,
    target: Format,
    subsampling: Subsampling,
    aim: f64,
    scratch: &Path,
) -> Result<Option<Point>> {
    let top = encode_point(input, against, target, QUALITY_MAX, subsampling, scratch)?;
    if top.score < aim {
        return Ok(None);
    }
    let (mut low, mut high, mut best) = (QUALITY_MIN, QUALITY_MAX, top);
    while low < high {
        let middle = low + (high - low) / 2;
        let point = encode_point(input, against, target, middle, subsampling, scratch)?;
        if point.score >= aim {
            best = point;
            high = middle;
        } else {
            low = middle + 1;
        }
    }
    Ok(Some(best))
}

/// The AVIF chroma a plain conversion uses for a JPEG with `subsampling` (`plan::image_preset`).
fn avif_subsampling(subsampling: Subsampling) -> Subsampling {
    if subsampling == Subsampling::S420 {
        Subsampling::S420
    } else {
        Subsampling::S444
    }
}

/// Runs `work` on each photo, `PARALLEL_PHOTOS` at a time, keeping the input order.
fn each_photo<T: Send>(
    photos: &[PathBuf],
    work: impl Fn(&Path) -> Result<T> + Sync,
) -> Result<Vec<T>> {
    let next = AtomicUsize::new(0);
    let results: Vec<std::sync::Mutex<Option<Result<T>>>> =
        photos.iter().map(|_| std::sync::Mutex::new(None)).collect();
    std::thread::scope(|scope| {
        for _ in 0..PARALLEL_PHOTOS.min(photos.len()) {
            scope.spawn(|| {
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some(photo) = photos.get(index) else {
                        break;
                    };
                    let result = work(photo);
                    *results[index].lock().unwrap() = Some(result);
                }
            });
        }
    });
    results
        .into_iter()
        .map(|slot| slot.into_inner().unwrap().expect("every photo ran"))
        .collect()
}

fn name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// One format's answer for one photo and row: the lowest quality meeting each test (None: not even at
/// 100), and the larger of the two, which the table takes.
#[derive(Clone, Copy)]
struct Answer {
    same_score: Option<Point>,
    looks_same: Option<Point>,
}
impl Answer {
    fn quality(&self) -> u8 {
        let q = |p: Option<Point>| p.map_or(QUALITY_MAX, |p| p.quality);
        q(self.same_score).max(q(self.looks_same))
    }
}

struct Calibrated {
    subsampling: Subsampling,
    jpeg: Point,
    webp: Answer,
    avif: Answer,
}

/// Both tests for `target`: from the pristine photo, the JPEG's own score against it ("the same
/// quality"); from the JPEG's decode, `search::MEAN_THRESHOLD` against that decode ("looks the same as
/// the source", Smallest's threshold).
fn answer(
    reference: &DynamicImage,
    source: &DynamicImage,
    jpeg: &Point,
    target: Format,
    subsampling: Subsampling,
    scratch: &Path,
) -> Result<Answer> {
    Ok(Answer {
        same_score: lowest_reaching(
            reference,
            reference,
            target,
            subsampling,
            jpeg.score,
            scratch,
        )?,
        looks_same: lowest_reaching(
            source,
            source,
            target,
            subsampling,
            flip::search::MEAN_THRESHOLD,
            scratch,
        )?,
    })
}

fn calibrate(photos: &[PathBuf]) -> Result<()> {
    let per_photo = each_photo(photos, |photo| {
        let scratch = tempfile::tempdir()?;
        let reference = reference(photo)?;
        let mut rows = Vec::new();
        for subsampling in [Subsampling::S420, Subsampling::S444] {
            for quality in ROWS {
                let bytes = images::encode_photo(&reference, Format::Jpg, quality, subsampling)?;
                let source = decode(&bytes, Format::Jpg, scratch.path())?;
                let jpeg = Point {
                    quality,
                    bytes: bytes.len(),
                    score: score(&reference, &source)?,
                };
                let webp = answer(
                    &reference,
                    &source,
                    &jpeg,
                    Format::Webp,
                    subsampling,
                    scratch.path(),
                )?;
                let avif = answer(
                    &reference,
                    &source,
                    &jpeg,
                    Format::Avif,
                    avif_subsampling(subsampling),
                    scratch.path(),
                )?;
                rows.push(Calibrated {
                    subsampling,
                    jpeg,
                    webp,
                    avif,
                });
            }
        }
        eprintln!("calibrated {}", name(photo));
        Ok((name(photo), reference.width(), reference.height(), rows))
    })?;
    let show = |p: &Option<Point>| {
        p.map_or("-".to_owned(), |p| {
            format!("{} ({:.1})", p.quality, p.score)
        })
    };
    println!(
        "Each format: the lowest quality scoring the JPEG's own score against the pristine photo, then the lowest scoring {} against the JPEG; the table takes the larger. A dash: not even at 100.",
        flip::search::MEAN_THRESHOLD
    );
    println!();
    println!(
        "| Photo | Size | Chroma | JPEG q (score, bytes) | WebP same score | WebP looks same | AVIF same score | AVIF looks same |"
    );
    println!("| --- | --- | --- | --- | --- | --- | --- | --- |");
    for (photo, width, height, rows) in &per_photo {
        for row in rows {
            println!(
                "| {photo} | {width}x{height} | {:?} | {} ({:.1}, {} B) | {} | {} | {} | {} |",
                row.subsampling,
                row.jpeg.quality,
                row.jpeg.score,
                row.jpeg.bytes,
                show(&row.webp.same_score),
                show(&row.webp.looks_same),
                show(&row.avif.same_score),
                show(&row.avif.looks_same)
            );
        }
    }
    println!();
    println!(
        "| Chroma | JPEG q | WebP q median (min to max) | AVIF q median (min to max) | WebP same score / looks same medians | AVIF same score / looks same medians |"
    );
    println!("| --- | --- | --- | --- | --- | --- |");
    for subsampling in [Subsampling::S420, Subsampling::S444] {
        for (index, jpeg_quality) in ROWS.iter().enumerate() {
            let rows: Vec<&Calibrated> = per_photo
                .iter()
                .map(|(_, _, _, rows)| {
                    &rows[usize::from(subsampling == Subsampling::S444) * ROWS.len() + index]
                })
                .collect();
            // The upper median, so an even count rounds toward the finer quality, and the range.
            let spread = |values: Vec<u8>| {
                let mut values = values;
                values.sort_unstable();
                (
                    values[values.len() / 2],
                    values[0],
                    values[values.len() - 1],
                )
            };
            let q = |p: Option<Point>| p.map_or(QUALITY_MAX, |p| p.quality);
            let webp = spread(rows.iter().map(|r| r.webp.quality()).collect());
            let avif = spread(rows.iter().map(|r| r.avif.quality()).collect());
            let parts = |pick: &dyn Fn(&Calibrated) -> Answer| {
                format!(
                    "{} / {}",
                    spread(rows.iter().map(|r| q(pick(r).same_score)).collect()).0,
                    spread(rows.iter().map(|r| q(pick(r).looks_same)).collect()).0
                )
            };
            println!(
                "| {subsampling:?} | {jpeg_quality} | {} ({} to {}) | {} ({} to {}) | {} | {} |",
                webp.0,
                webp.1,
                webp.2,
                avif.0,
                avif.1,
                avif.2,
                parts(&|r| r.webp),
                parts(&|r| r.avif)
            );
        }
    }
    Ok(())
}

/// One output of `measure`: its bytes and its scores against the source JPEG and the reference (None
/// for `measure-files`, which has no pristine original).
struct Measured {
    bytes: u64,
    vs_source: f64,
    vs_reference: Option<f64>,
}

fn measured(
    path: &Path,
    target: Format,
    source: &DynamicImage,
    reference: Option<&DynamicImage>,
    scratch: &Path,
) -> Result<Measured> {
    let bytes = std::fs::read(path)?;
    let decoded = decode(&bytes, target, scratch)?;
    Ok(Measured {
        bytes: bytes.len() as u64,
        vs_source: score(source, &decoded)?,
        vs_reference: reference.map(|r| score(r, &decoded)).transpose()?,
    })
}

/// Converts `input` to `target` through Flip's plain conversion into `dir`, returning the output path.
fn convert(input: &Path, target: Format, dir: &Path) -> Result<PathBuf> {
    let plan = plan::plan(input, target, Preset::Normal)?;
    let stem = input.file_stem().unwrap_or_default().to_string_lossy();
    let output = dir.join(format!("{stem}-to.{}", target.extension()));
    images::convert(&plan, &output)?;
    Ok(output)
}

/// The fixed settings' output for `pixels`, written to `dir`.
fn fixed(pixels: &DynamicImage, target: Format, dir: &Path, stem: &str) -> Result<PathBuf> {
    let quality = match target {
        Format::Jpg => FIXED_JPEG,
        Format::Webp => FIXED_WEBP,
        _ => FIXED_AVIF,
    };
    let output = dir.join(format!("{stem}-fixed.{}", target.extension()));
    std::fs::write(
        &output,
        images::encode_photo(pixels, target, quality, Subsampling::S444)?,
    )?;
    Ok(output)
}

/// Every route from the JPEG at `source_path` (in `dir`), fixed settings against matched, as table rows.
fn routes(
    label: &str,
    source_path: &Path,
    reference: Option<&DynamicImage>,
    dir: &Path,
) -> Result<Vec<String>> {
    let headers = flip::chunks::jpeg_segments(&mut std::io::BufReader::new(std::fs::File::open(
        source_path,
    )?))?;
    let estimate = flip::jpeg_quality::read(&headers).map_or("no estimate".to_owned(), |s| {
        format!(
            "q{}{} {:?}",
            s.quality,
            if s.exact { "" } else { " (sum)" },
            s.subsampling
        )
    });
    let source_bytes = std::fs::metadata(source_path)?.len();
    let source = decode(&std::fs::read(source_path)?, Format::Jpg, dir)?;
    let source_score = reference
        .map(|r| score(r, &source))
        .transpose()?
        .map_or(String::new(), |s| format!(", {s:.1}"));
    let percent = |bytes: u64| 100.0 * bytes as f64 / source_bytes as f64;
    let show = |m: &Measured| {
        format!(
            "{:.0}% ({:.1}{})",
            percent(m.bytes),
            m.vs_source,
            m.vs_reference
                .map_or(String::new(), |r| format!(" / {r:.1}"))
        )
    };
    let row = |route: &str, before: &Measured, after: &Measured| {
        format!(
            "| {label} | {estimate} ({source_bytes} B{source_score}) | {route} | {} | {} |",
            show(before),
            show(after)
        )
    };
    let mut lines = Vec::new();
    for target in [Format::Avif, Format::Webp, Format::Jpg] {
        let ext = target.extension();
        let after_path = convert(source_path, target, dir)?;
        let after = measured(&after_path, target, &source, reference, dir)?;
        let before_path = fixed(&source, target, dir, ext)?;
        let before = measured(&before_path, target, &source, reference, dir)?;
        lines.push(row(
            &format!("JPG to {}", ext.to_uppercase()),
            &before,
            &after,
        ));
        if target != Format::Jpg {
            // Back to JPG: the trip's middle file isn't a JPEG, so this leg uses the fixed values.
            let back_after_path = convert(&after_path, Format::Jpg, dir)?;
            let back_after = measured(&back_after_path, Format::Jpg, &source, reference, dir)?;
            let middle = decode(&std::fs::read(&before_path)?, target, dir)?;
            let back_before_path = fixed(&middle, Format::Jpg, dir, "back")?;
            let back_before = measured(&back_before_path, Format::Jpg, &source, reference, dir)?;
            lines.push(row(
                &format!("JPG to {} to JPG", ext.to_uppercase()),
                &back_before,
                &back_after,
            ));
        }
    }
    Ok(lines)
}

fn print_routes(lines: &[Vec<String>], with_reference: bool) {
    println!(
        "Sizes are a percent of the source JPEG; scores are SSIMULACRA2 tile means against the source JPEG{}.",
        if with_reference {
            " / the pristine reference"
        } else {
            ""
        }
    );
    println!();
    println!(
        "| Photo | Source (estimate, bytes{}) | Route | Fixed settings before | Matched now |",
        if with_reference {
            ", score vs reference"
        } else {
            ""
        }
    );
    println!("| --- | --- | --- | --- | --- |");
    for line in lines.iter().flatten() {
        println!("{line}");
    }
}

fn measure(photos: &[PathBuf]) -> Result<()> {
    let per_photo = each_photo(photos, |photo| {
        let reference = reference(photo)?;
        let mut lines = Vec::new();
        for quality in MEASURE_QUALITIES {
            let dir = tempfile::tempdir()?;
            let source_path = dir.path().join(format!("source-q{quality}.jpg"));
            std::fs::write(
                &source_path,
                images::encode_photo(&reference, Format::Jpg, quality, Subsampling::S420)?,
            )?;
            lines.extend(routes(
                &name(photo),
                &source_path,
                Some(&reference),
                dir.path(),
            )?);
        }
        eprintln!("measured {}", name(photo));
        Ok(lines)
    })?;
    print_routes(&per_photo, true);
    Ok(())
}

/// `measure-files`: each JPEG as it is, at full size, as the source; scores against it only.
fn measure_files(files: &[PathBuf]) -> Result<()> {
    let per_file = each_photo(files, |file| {
        let dir = tempfile::tempdir()?;
        let source_path = dir.path().join("source.jpg");
        std::fs::copy(file, &source_path)?;
        let lines = routes(&name(file), &source_path, None, dir.path())?;
        eprintln!("measured {}", name(file));
        Ok(lines)
    })?;
    print_routes(&per_file, false);
    Ok(())
}
