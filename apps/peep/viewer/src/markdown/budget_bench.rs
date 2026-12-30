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
    let build = || Build {
        dw: &dw,
        wic: &wic,
        syn: None,
        dir: Path::new("D:\\windowsill"),
        images: Vec::new(),
        items: Vec::new(),
        image_source_bytes: 0,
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
