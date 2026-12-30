//! Measures a PDF markup save (`crates/preview-card/docs/canvas.md`, section 13.8's target: a 100-page, 10 to 20 MB
//! PDF with marks on ten pages saves under 120 MiB peak private and under 3 s on a desktop PC).
//!
//! `cargo run --release -p markup --example pdf_save_bench -- make <out.pdf>` writes the sample: 100 Letter pages,
//! each with a 400 x 400 grayscale picture of noise (160 KB that doesn't compress), about 16 MB.
//! `cargo run --release -p markup --example pdf_save_bench -- save <in.pdf> <out.pdf>` reads it, saves a pen
//! stroke, a rectangle, an arrow, and a text mark on every tenth page, and prints the time and the private memory
//! before, at its peak during the save (sampled every millisecond), and after. `save-black` does the same with a
//! Black out on the first page too, so the save rewrites the whole file with that page as a picture; a white page of
//! the asked size stands in for Peep's renderer, whose own device (a few MiB) isn't counted.

use lopdf::{Document, Object, Stream, dictionary};
use markup::model::{Mark, Model, Point, Tool};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

const PAGES: usize = 100;
const NOISE_SIDE: i64 = 400;
const MARKED_EVERY: u32 = 10;
const SAMPLE_EVERY: Duration = Duration::from_millis(1);

fn main() {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("make") => make(&args[2]),
        Some("save") => save(&args[2], &args[3], false),
        Some("save-black") => save(&args[2], &args[3], true),
        _ => eprintln!("usage: pdf_save_bench make <out.pdf> | save <in.pdf> <out.pdf> | save-black <in.pdf> <out.pdf>"),
    }
}

fn make(out: &str) {
    let mut doc = Document::with_version("1.7");
    let pages_id = doc.new_object_id();
    let font = doc.add_object(dictionary! { "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica" });
    let mut seed = 0x2545_f491_4f6c_dd1du64;
    let mut kids = Vec::new();
    for i in 0..PAGES {
        let noise: Vec<u8> = (0..NOISE_SIDE * NOISE_SIDE)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                seed as u8
            })
            .collect();
        let image = doc.add_object(Stream::new(
            dictionary! { "Type" => "XObject", "Subtype" => "Image", "Width" => NOISE_SIDE, "Height" => NOISE_SIDE,
            "ColorSpace" => "DeviceGray", "BitsPerComponent" => 8 },
            noise,
        ));
        let content = format!("q 400 0 0 400 106 200 cm /Im0 Do Q BT /F1 24 Tf 72 720 Td (Page {}) Tj ET", i + 1);
        let content = doc.add_object(Stream::new(dictionary! {}, content.into_bytes()));
        let page = doc.add_object(dictionary! {
            "Type" => "Page", "Parent" => pages_id, "Contents" => content,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Resources" => dictionary! { "Font" => dictionary! { "F1" => font }, "XObject" => dictionary! { "Im0" => image } },
        });
        kids.push(Object::Reference(page));
    }
    doc.objects.insert(pages_id, Object::Dictionary(dictionary! { "Type" => "Pages", "Kids" => kids, "Count" => PAGES as i64 }));
    let catalog = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
    doc.trailer.set("Root", catalog);
    doc.save(out).unwrap();
    println!("wrote {out}: {:.1} MB", std::fs::metadata(out).unwrap().len() as f64 / 1e6);
}

fn mark(tool: Tool, points: &[(f32, f32)]) -> Mark {
    Mark {
        tool,
        points: points.iter().map(|&(x, y)| Point::new(x, y)).collect(),
        color: 0xee3333,
        thickness: 4.0,
        text: String::new(),
    }
}

fn private_mib() -> f64 {
    sill::memory::usage().map_or(0.0, |u| u.private_bytes as f64 / (1024.0 * 1024.0))
}

fn save(input: &str, out: &str, black_out: bool) {
    // SAFETY: COM for this thread, for the text marks' pictures.
    let _ = unsafe { windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED) };
    let models: Vec<(u32, Model)> = (0..PAGES as u32)
        .filter(|p| p % MARKED_EVERY == 0)
        .map(|p| {
            let mut model = Model::new(612, 792);
            let stroke: Vec<(f32, f32)> = (0..500).map(|i| (100.0 + i as f32, 100.0 + (i as f32 / 20.0).sin() * 30.0)).collect();
            model.marks.push(mark(Tool::Pen, &stroke));
            model.marks.push(mark(Tool::Rect, &[(100., 300.), (300., 400.)]));
            model.marks.push(mark(Tool::Arrow, &[(100., 500.), (400., 550.)]));
            let mut text = mark(Tool::Text, &[(100., 650.)]);
            text.text = "Reviewed — see page notes".to_owned();
            text.thickness = 18.0;
            model.marks.push(text);
            if black_out && p == 0 {
                model.marks.push(mark(Tool::Blackout, &[(72., 700.), (300., 740.)]));
            }
            (p, model)
        })
        .collect();
    let before = private_mib();
    let peak = Arc::new(AtomicU64::new(before.to_bits()));
    let done = Arc::new(AtomicBool::new(false));
    let sampler = {
        let (peak, done) = (Arc::clone(&peak), Arc::clone(&done));
        std::thread::spawn(move || {
            while !done.load(Ordering::Relaxed) {
                let now = private_mib();
                if now > f64::from_bits(peak.load(Ordering::Relaxed)) {
                    peak.store(now.to_bits(), Ordering::Relaxed);
                }
                std::thread::sleep(SAMPLE_EVERY);
            }
        })
    };
    let started = Instant::now();
    let original = std::fs::read(input).unwrap();
    let pages: Vec<(u32, &Model)> = models.iter().map(|(p, m)| (*p, m)).collect();
    let white = |_: u32, width: u32, height: u32| {
        Ok(markup::pdf::PagePixels { width, height, bgra: vec![255; width as usize * height as usize * 4] })
    };
    let saved = markup::pdf::save(original, &pages, &white).unwrap();
    std::fs::write(out, &saved).unwrap();
    let took = started.elapsed();
    drop(saved);
    done.store(true, Ordering::Relaxed);
    sampler.join().unwrap();
    std::thread::sleep(Duration::from_millis(200));
    println!(
        "saved {} pages' marks into {:.1} MB in {:.0} ms; private {:.1} MiB before, {:.1} MiB peak, {:.1} MiB after",
        pages.len(),
        std::fs::metadata(out).unwrap().len() as f64 / 1e6,
        took.as_secs_f64() * 1000.0,
        before,
        f64::from_bits(peak.load(Ordering::Relaxed)),
        private_mib()
    );
}
