use super::*;
use std::io::Write;

fn gzip(data: &[u8]) -> Vec<u8> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    encoder.write_all(data).unwrap();
    encoder.finish().unwrap()
}

fn base64(data: &[u8]) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut text = String::new();
    for chunk in data.chunks(3) {
        let a = chunk[0] as usize;
        let b = chunk.get(1).copied().unwrap_or(0) as usize;
        let c = chunk.get(2).copied().unwrap_or(0) as usize;
        text.push(ALPHABET[a >> 2] as char);
        text.push(ALPHABET[((a & 3) << 4) | (b >> 4)] as char);
        text.push(if chunk.len() > 1 { ALPHABET[((b & 15) << 2) | (c >> 6)] as char } else { '=' });
        text.push(if chunk.len() > 2 { ALPHABET[c & 63] as char } else { '=' });
    }
    text
}

fn document(href: &str) -> String {
    format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16"><image href="{href}" width="16" height="16"/></svg>"#
    )
}

fn png_header(width: u32, height: u32) -> Arc<Vec<u8>> {
    let mut data = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
    data.extend(width.to_be_bytes());
    data.extend(height.to_be_bytes());
    data.extend([8, 6, 0, 0, 0]); // PNG RGBA8 IHDR; pixels deliberately absent.
    data.extend([0; 4]); // CRC is irrelevant to header-only inspection.
    Arc::new(data)
}

#[test]
fn rejected_references_never_walk_the_filesystem() {
    for href in [r"\\attacker\share\a.png", "//attacker/share/a.png", r"\\?\UNC\attacker\share\a.png", "https://attacker/a.png"] {
        assert!(reference_path(href, Some(Path::new(".")), |_, _| panic!("remote reference reached filesystem walk")).is_none());
        assert!(parse_svg(document(href).as_bytes(), Some(Path::new("."))).unwrap().root().children().is_empty());
    }
}

#[test]
fn embedded_png_dimensions_are_checked_before_decode() {
    let data = png_header(65_536, 65_536);
    let budget = Mutex::new(Budget::default());
    assert!(resolve_image(Arc::clone(&data), &Options::default(), &budget).is_none());
    assert_eq!(budget.lock().unwrap().decoded, 0);
    let href = format!("data:image/png;base64,{}", base64(&data));
    assert!(parse_svg(document(&href).as_bytes(), None).unwrap().root().children().is_empty());
}

#[test]
fn nested_svgz_expansion_uses_the_source_cap() {
    let mut bomb = b"<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"16\" height=\"16\"><!--".to_vec();
    bomb.extend(std::iter::repeat_n(b'x', MAX_SOURCE_BYTES));
    bomb.extend_from_slice(b"--></svg>");
    let compressed = gzip(&bomb);
    assert!(compressed.len() < MAX_SOURCE_BYTES);
    let href = format!("data:image/svg+xml;base64,{}", base64(&compressed));
    assert!(parse_svg(document(&href).as_bytes(), None).unwrap().root().children().is_empty());
}

#[test]
fn local_reference_reads_stop_at_the_source_cap() {
    let dir = tempfile::tempdir().unwrap();
    let file = std::fs::File::create(dir.path().join("large.bin")).unwrap();
    // One byte past the boundary proves refusal without creating a multi-gigabyte file.
    file.set_len(MAX_SOURCE_BYTES as u64 + 1).unwrap();
    drop(file);
    assert!(parse_svg(document("large.bin").as_bytes(), Some(dir.path())).unwrap().root().children().is_empty());
    assert!(capped_read(std::io::repeat(0), MAX_SOURCE_BYTES).is_err());
}

#[test]
fn repeated_images_share_byte_pixel_and_count_budgets() {
    let budget = Mutex::new(Budget::default());
    let options = Options::default();
    for _ in 0..4 {
        assert!(resolve_image(png_header(2048, 2048), &options, &budget).is_some());
    }
    assert!(resolve_image(png_header(1, 1), &options, &budget).is_none());
    assert_eq!(budget.lock().unwrap().decoded, MAX_DECODED_BYTES);

    let budget = Mutex::new(Budget::default());
    for _ in 0..4 {
        assert!(charge_bytes(&budget, MAX_SOURCE_BYTES).is_some());
    }
    assert!(charge_bytes(&budget, 1).is_none());

    let svg = b"<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"1\" height=\"1\"><rect width=\"1\" height=\"1\"/></svg>";
    let image = format!(r#"<image href="data:image/svg+xml;base64,{}" width="1" height="1"/>"#, base64(svg));
    let xml =
        format!(r#"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16">{}</svg>"#, image.repeat(MAX_IMAGES + 20));
    let tree = parse_svg(xml.as_bytes(), None).unwrap();
    assert_eq!(tree.root().children().len(), MAX_IMAGES);
}

#[test]
fn nested_images_share_the_aggregate_expansion_budget() {
    let mut svg = b"<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"1\" height=\"1\"><!--".to_vec();
    svg.extend(std::iter::repeat_n(b'x', MAX_SOURCE_BYTES / 2));
    svg.extend_from_slice(b"--><rect width=\"1\" height=\"1\"/></svg>");
    let compressed = gzip(&svg);
    let budget = Mutex::new(Budget::default());
    let options = Options::default();
    while resolve_image(Arc::new(compressed.clone()), &options, &budget).is_some() {}
    assert!(budget.lock().unwrap().bytes <= MAX_DOCUMENT_BYTES);
    assert!(budget.lock().unwrap().bytes > MAX_DOCUMENT_BYTES - MAX_SOURCE_BYTES);
}

#[test]
fn recursive_data_images_stop_at_the_depth_limit() {
    let mut xml =
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"1\" height=\"1\"><rect width=\"1\" height=\"1\"/></svg>".to_string();
    for _ in 0..MAX_IMAGE_DEPTH + 2 {
        xml = document(&format!("data:image/svg+xml;base64,{}", base64(xml.as_bytes())));
    }
    assert!(parse_svg(xml.as_bytes(), None).is_ok());
    let budget = Mutex::new(Budget { depth: MAX_IMAGE_DEPTH, ..Default::default() });
    assert!(!begin_image(&budget));
}
#[test]
fn gif_first_frame_cannot_hide_behind_a_small_canvas() {
    let mut data = b"GIF89a\x01\0\x01\0\x80\0\0".to_vec();
    data.extend([0, 0, 0, 255, 255, 255]); // two-entry global palette
    data.extend([0x2c, 0, 0, 0, 0]); // image descriptor, left/top
    data.extend(u16::MAX.to_le_bytes());
    data.extend(u16::MAX.to_le_bytes());
    data.extend([0, 2, 2, 0x44, 0x01, 0, 0x3b]);
    assert_eq!(imagesize::blob_size(&data).unwrap().width, 1);
    assert_eq!(raster_dimensions(&data), Some((u16::MAX as u64, u16::MAX as u64)));
    assert!(resolve_image(Arc::new(data), &Options::default(), &Mutex::new(Budget::default())).is_none());
}

/// `levels` nested groups with `attributes` around `inside`.
fn nested_groups(levels: usize, attributes: &str, inside: &str) -> String {
    format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"100\" height=\"100\">{}{inside}{}</svg>",
        format!("<g {attributes}>").repeat(levels),
        "</g>".repeat(levels)
    )
}

/// Parses, draws, and drops `xml` on a thread with `stack` bytes; true when it parsed.
fn draws_with_stack(xml: String, stack: usize) -> bool {
    let work = move || {
        let Ok(tree) = parse_svg(xml.as_bytes(), None) else { return false };
        let mut pixels = resvg::tiny_skia::Pixmap::new(100, 100).unwrap();
        resvg::render(&tree, resvg::tiny_skia::Transform::identity(), &mut pixels.as_mut());
        true
    };
    std::thread::Builder::new().stack_size(stack).spawn(work).unwrap().join().unwrap()
}

/// usvg's own limit on nested elements, less the root and the drawn shape.
const DEEPEST_GROUPS: usize = 1020;
const SHAPE: &str = "<rect width=\"9\" height=\"9\"/>";

// A stack overflow ends the test process, as it ended Peep and Stash.
#[test]
fn the_deepest_document_usvg_admits_fits_the_workers_stack() {
    // A transform keeps usvg from folding the groups into one.
    let turned = "transform=\"rotate(1)\"";
    assert!(draws_with_stack(nested_groups(DEEPEST_GROUPS, turned, SHAPE), WORKER_STACK_BYTES));
    let mut xml = nested_groups(DEEPEST_GROUPS, turned, SHAPE);
    for _ in 0..MAX_IMAGE_DEPTH {
        let href = format!("data:image/svg+xml;base64,{}", base64(xml.as_bytes()));
        let image = format!("<image width=\"100\" height=\"100\" href=\"{href}\"/>");
        xml = nested_groups(DEEPEST_GROUPS, turned, &image);
    }
    assert!(draws_with_stack(xml, WORKER_STACK_BYTES));
}

/// `links` masks, each referring to the next and holding `inside`.
fn chained_masks(links: usize, inside: &str) -> String {
    let mask = |i: usize| format!("<mask id=\"m{i}\" mask=\"url(#m{})\">{inside}</mask>", i + 1);
    format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"9\" height=\"9\">{}<g mask=\"url(#m0)\">{SHAPE}</g></svg>",
        (0..links).map(mask).collect::<String>()
    )
}

#[test]
fn a_chain_of_masks_that_would_run_out_of_stack_is_refused() {
    assert!(draws_with_stack(chained_masks(MAX_CHAINED_DEPTH / 2, SHAPE), WORKER_STACK_BYTES));
    assert!(parse_svg(chained_masks(MAX_CHAINED_DEPTH, SHAPE).as_bytes(), None).is_err());
    // Nesting inside the links counts too.
    let deep = format!("{}{SHAPE}{}", "<g>".repeat(100), "</g>".repeat(100));
    assert!(parse_svg(chained_masks(MAX_CHAINED_DEPTH / 100, &deep).as_bytes(), None).is_err());
}
