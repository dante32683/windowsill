//! Opt-in, windowless benchmark of the actual retained DirectWrite layout path.
//! Run one fresh process per shape/N: MARKDOWN_BENCH_SHAPE=list|table|paragraph|quote|mixed,
//! MARKDOWN_BENCH_N=<count> cargo test -p peep-viewer --release budget_measure -- --ignored --nocapture.
use super::parse::Li;
use super::*;
use windows::Win32::{
    Graphics::{
        DirectWrite::{DWRITE_FACTORY_TYPE_SHARED, DWriteCreateFactory},
        Imaging::CLSID_WICImagingFactory,
    },
    System::Com::{CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx},
};

fn inline() -> Inline {
    let mut text = Inline::default();
    text.push("A representative task or paragraph with enough words to measure text layout.");
    text
}

#[test]
#[ignore = "measurement only; run each shape/count in a fresh release test process"]
fn budget_measure() -> Result<()> {
    let shape = std::env::var("MARKDOWN_BENCH_SHAPE").expect("shape");
    let n: usize = std::env::var("MARKDOWN_BENCH_N").expect("N").parse().expect("integer N");
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
    }
    let dw = unsafe { DWriteCreateFactory::<IDWriteFactory>(DWRITE_FACTORY_TYPE_SHARED)? };
    let wic = unsafe { CoCreateInstance::<_, IWICImagingFactory>(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)? };
    let blocks = match shape.as_str() {
        "list" => vec![Block::List {
            start: None,
            items: (0..n).map(|_| Li { task: None, blocks: vec![Block::Para(inline())] }).collect(),
        }],
        "table" => {
            const COLS: usize = 10;
            assert!(n >= COLS && n.is_multiple_of(COLS));
            let cell = || {
                let mut s = Inline::default();
                s.push("Cell text");
                s
            };
            vec![Block::Table {
                aligns: vec![Alignment::None; COLS],
                head: (0..COLS).map(|_| cell()).collect(),
                rows: (0..n / COLS - 1).map(|_| (0..COLS).map(|_| cell()).collect()).collect(),
            }]
        }
        "quote" => vec![Block::Quote((0..n).map(|_| Block::Para(inline())).collect())],
        "mixed" => {
            parse(&format!(
                "{}\n|{}\n|{}\n{}\n{}",
                "- A representative task or paragraph with enough words to measure text layout.\n".repeat(500),
                "Cell text|".repeat(10),
                "-|".repeat(10),
                format!("|{}\n", "Cell text|".repeat(10)).repeat(69),
                "A representative task or paragraph with enough words to measure text layout.\n\n".repeat(n)
            ))
            .blocks
        }
        "paragraph" => (0..n).map(|_| Block::Para(inline())).collect(),
        _ => panic!("unknown shape"),
    };
    // `Build` borrows its pictures, so each one gets a set of its own for the whole run.
    let build = || Build {
        dw: &dw,
        wic: &wic,
        syn: None,
        dir: Path::new("D:\\windowsill"),
        pictures: Box::leak(Box::default()),
        items: Vec::new(),
        piece: 0,
    };
    // Warm font discovery outside the measured interval and memory baseline.
    let mut warm = build();
    warm.block(&Block::Para(inline()), 0.0, 700.0, &mut 0.0, false)?;
    drop(warm);
    sill::memory::release_free_heap();
    let before = sill::memory::usage().expect("memory").private_bytes;
    let mut b = build();
    let start = Instant::now();
    let mut first = None;
    let mut y = 0.0;
    for block in &blocks {
        b.block(block, 0.0, 700.0, &mut y, false)?;
        y += BLOCK_GAP;
        if y >= 600.0 && first.is_none() {
            first = Some(start.elapsed());
        }
    }
    let total = start.elapsed();
    let growth = sill::memory::usage().expect("memory").private_bytes.saturating_sub(before);
    println!(
        "BUDGET,{shape},{n},{:.3},{:.3},{:.3}",
        first.unwrap_or(total).as_secs_f64() * 1000.0,
        total.as_secs_f64() * 1000.0,
        growth as f64 / 1048576.0
    );
    std::hint::black_box(&b);
    Ok(())
}

/// What opening a demanding file costs the card's thread, by shape: parsing up to `MAX_BYTES`, then laying out the
/// first screen. cargo test -p peep-viewer opening_measure -- --ignored --nocapture, with optimization on
/// (`CARGO_PROFILE_DEV_OPT_LEVEL=2` avoids the release profile's slow link).
#[test]
#[ignore = "measurement only; run it alone in an optimized build"]
fn opening_measure() -> Result<()> {
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
    }
    let dw = unsafe { DWriteCreateFactory::<IDWriteFactory>(DWRITE_FACTORY_TYPE_SHARED)? };
    let wic = unsafe { CoCreateInstance::<_, IWICImagingFactory>(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)? };
    const WORDS: &str = "A representative sentence with enough words to wrap. ";
    let fill = |unit: &str, bytes: usize| unit.repeat(bytes.div_ceil(unit.len()));
    let item = |bytes: usize| format!("- {}\n", fill(WORDS, bytes));
    let shapes: Vec<(&str, String)> = vec![
        ("paragraphs", fill(&format!("{}\n\n", WORDS.repeat(6)), MAX_BYTES)),
        ("one paragraph 64 KiB", fill(WORDS, 64 << 10)),
        ("one paragraph 512 KiB", fill(WORDS, 512 << 10)),
        ("one paragraph 4 MiB", fill(WORDS, MAX_BYTES)),
        ("one paragraph 2 MiB", fill(WORDS, 2 << 20)),
        ("one paragraph, 1,000 bold", "**bold** word ".repeat(1000)),
        ("one paragraph, 4,000 bold", "**bold** word ".repeat(4000)),
        ("one paragraph, 16,000 bold", "**bold** word ".repeat(16000)),
        ("one paragraph, 1,000 code", "`code` word ".repeat(1000)),
        ("one paragraph, 4,000 code", "`code` word ".repeat(4000)),
        ("one paragraph, 16,000 code", "`code` word ".repeat(16000)),
        ("one paragraph, 4,000 math", "$a_b$ word ".repeat(4000)),
        ("paragraphs 3 KB", fill(&format!("{}\n\n", fill(WORDS, 3400)), MAX_BYTES)),
        ("one word 4 MiB", fill("x", MAX_BYTES)),
        ("code block 4 MiB", format!("```rust\n{}```\n", fill("let value = compute(1, 2);\n", MAX_BYTES - 20))),
        ("1,000 items of 300 bytes", item(300).repeat(1000)),
        ("1,000 items of 4 KB", item(4000).repeat(1000)),
        ("brackets 4 MiB", fill("[", MAX_BYTES)),
        ("math 512 KiB", fill("$\\frac{a}{b}$ ", 512 << 10)),
    ];
    for (name, text) in shapes {
        sill::memory::release_free_heap();
        let private = || sill::memory::usage().expect("memory").private_bytes as f64 / 1048576.0;
        let before = private();
        let opened_at = Instant::now();
        let doc = Markdown::new(document(&text, false), PathBuf::from("D:\\windowsill"), dw.clone(), wic.clone(), opened_at);
        let laid = Instant::now();
        let ok = doc.extend(700.0, 1000.0, None).is_ok();
        let first = laid.elapsed().as_secs_f64() * 1000.0;
        let ok = doc.extend(700.0, f32::MAX, None).is_ok() && ok;
        println!(
            "OPEN,{name},parse {:.1} ms,first screen {first:.1} ms,whole {:.1} ms,{:.1} MiB,{ok}",
            doc.parse_ms,
            laid.elapsed().as_secs_f64() * 1000.0,
            private() - before
        );
    }
    Ok(())
}
