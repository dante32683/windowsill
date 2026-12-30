//! All SVG sources, including nested data and disk images, share one document budget.
use super::{FONTS, MAX_PIXELS, MAX_SOURCE_BYTES};
use resvg::usvg::{ImageKind, Options, Tree};
use std::{
    io::Read,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use windows::core::{Error, Result};

// Chosen preview budgets: four source-sized inputs and four RGBA render-sized images per document.
const MAX_DOCUMENT_BYTES: usize = 4 * MAX_SOURCE_BYTES;
const MAX_DECODED_BYTES: usize = 4 * MAX_PIXELS as usize * 4;
// Chosen breadth/depth limits keep many tiny images and recursive data SVGs cheap.
const MAX_IMAGES: usize = 128;
const MAX_IMAGE_DEPTH: usize = 4;
/// The stack of the thread that parses, draws, and drops a document. usvg and resvg recurse once per nested element,
/// nested image, and link in a chain of masks, and running out of stack ends the whole app. A level took 35 KiB in a
/// release build (measured 2026-12-21). usvg refuses more than 1024 nested elements (`parse_xml_node_children`), so a
/// document, its `MAX_IMAGE_DEPTH` nested images, and `MAX_CHAINED_DEPTH` need about 390 MiB.
/// Windows only reserves this address space; memory is used as deep as a document goes.
pub(super) const WORKER_STACK_BYTES: usize = 512 * 1024 * 1024;
/// The most levels masks, clip paths, and the like may nest by referring to each other, across a document and its
/// nested images (`limits::chained_depth`). Real files stay in the hundreds.
const MAX_CHAINED_DEPTH: usize = 6000;
// RFC 1952 ID1/ID2 identify gzip; never let usvg decompress these bytes itself.
const GZIP_SIGNATURE: &[u8] = &[0x1f, 0x8b];

#[derive(Default)]
struct Budget {
    bytes: usize,
    decoded: usize,
    images: usize,
    depth: usize,
    chained: usize,
}

fn capped_read(reader: impl Read, limit: usize) -> std::result::Result<Vec<u8>, crate::PreviewError> {
    let mut data = Vec::new();
    reader.take(limit as u64 + 1).read_to_end(&mut data).map_err(Error::from)?;
    if data.len() > limit {
        return Err(crate::PreviewError::SvgLarge);
    }
    Ok(data)
}

pub(super) fn read_source(reader: Result<impl Read>) -> std::result::Result<Vec<u8>, crate::PreviewError> {
    let reader = reader?;
    capped_read(reader, MAX_SOURCE_BYTES)
}

fn expand(data: &[u8]) -> std::result::Result<Vec<u8>, crate::PreviewError> {
    if data.starts_with(GZIP_SIGNATURE) { read_source(Ok(flate2::read::GzDecoder::new(data))) } else { read_source(Ok(data)) }
}

pub(super) fn parse_svg(data: &[u8], dir: Option<&Path>) -> std::result::Result<Tree, crate::PreviewError> {
    let expanded = expand(data)?;
    let budget = Arc::new(Mutex::new(Budget { bytes: expanded.len(), ..Default::default() }));
    let mut options = Options { resources_dir: dir.map(Path::to_path_buf), ..Default::default() };
    let (own_budget, disk_budget) = (Arc::clone(&budget), Arc::clone(&budget));
    options.image_href_resolver.resolve_string = Box::new(move |href, opts| {
        // Exhausted documents must not keep walking paths for every remaining image.
        if !begin_image(&disk_budget) {
            return None;
        }
        // Refuse non-local text before any path walk, including symlink_metadata.
        let path = reference_path(href, opts.resources_dir.as_deref(), crate::local_ref::reaches_remote_link)?;
        let remaining = MAX_DOCUMENT_BYTES.saturating_sub(disk_budget.lock().unwrap().bytes);
        let file = std::fs::File::open(path).ok()?;
        let data = match capped_read(file, MAX_SOURCE_BYTES.min(remaining)) {
            Ok(data) => data,
            Err(_) => {
                // A refused read still spent I/O; stop further referenced reads for this document.
                disk_budget.lock().unwrap().bytes = MAX_DOCUMENT_BYTES;
                return None;
            }
        };
        resolve_image(Arc::new(data), opts, &disk_budget)
    });
    options.image_href_resolver.resolve_data = Box::new(move |_, data, opts| {
        if !begin_image(&budget) {
            return None;
        }
        resolve_image(data, opts, &budget)
    });
    let select = resvg::usvg::FontResolver::default_font_selector();
    options.font_resolver.select_font = Box::new(move |font, db| {
        *db = Arc::clone(&FONTS);
        select(font, db)
    });
    let text = std::str::from_utf8(&expanded).map_err(|_| Error::empty())?;
    charge_chains(&own_budget, text).ok_or_else(Error::empty)?;
    Tree::from_str(text, &options).map_err(|_| Error::empty().into())
}

fn reference_path(href: &str, dir: Option<&Path>, walk: impl FnOnce(&Path, &Path) -> bool) -> Option<PathBuf> {
    if !crate::local_ref::is_local_reference(href) {
        return None;
    }
    let base = dir.unwrap_or_else(|| Path::new("."));
    if walk(base, Path::new(href)) {
        return None;
    }
    Some(base.join(href))
}

fn begin_image(budget: &Mutex<Budget>) -> bool {
    let mut budget = budget.lock().unwrap();
    if budget.images >= MAX_IMAGES || budget.depth >= MAX_IMAGE_DEPTH || budget.bytes >= MAX_DOCUMENT_BYTES {
        return false;
    }
    budget.images += 1;
    true
}

fn charge_bytes(budget: &Mutex<Budget>, bytes: usize) -> Option<()> {
    let mut budget = budget.lock().unwrap();
    if bytes > MAX_SOURCE_BYTES || bytes > MAX_DOCUMENT_BYTES.saturating_sub(budget.bytes) {
        return None;
    }
    budget.bytes += bytes;
    Some(())
}

fn charge_chains(budget: &Mutex<Budget>, xml: &str) -> Option<()> {
    let mut budget = budget.lock().unwrap();
    budget.chained += super::limits::chained_depth(xml);
    (budget.chained <= MAX_CHAINED_DEPTH).then_some(())
}

fn resolve_image(data: Arc<Vec<u8>>, opts: &Options, budget: &Mutex<Budget>) -> Option<ImageKind> {
    charge_bytes(budget, data.len())?;
    let kind = imagesize::image_type(&data).ok();
    let raster = match kind {
        Some(imagesize::ImageType::Png) => Some(ImageKind::PNG(Arc::clone(&data))),
        Some(imagesize::ImageType::Jpeg) => Some(ImageKind::JPEG(Arc::clone(&data))),
        Some(imagesize::ImageType::Gif) => Some(ImageKind::GIF(Arc::clone(&data))),
        Some(imagesize::ImageType::Webp) => Some(ImageKind::WEBP(Arc::clone(&data))),
        _ => None,
    };
    if let Some(raster) = raster {
        // imagesize reads headers only; resvg has not yet allocated or decoded any pixels.
        let (width, height) = raster_dimensions(&data)?;
        let pixels = width.checked_mul(height)?;
        if pixels == 0 || pixels > MAX_PIXELS {
            return None;
        }
        let decoded = pixels as usize * 4; // resvg's RGBA8 output, including JPEG and GIF.
        let mut budget = budget.lock().unwrap();
        if decoded > MAX_DECODED_BYTES.saturating_sub(budget.decoded) {
            return None;
        }
        budget.decoded += decoded;
        return Some(raster);
    }
    let expanded = if data.starts_with(GZIP_SIGNATURE) {
        let remaining = MAX_DOCUMENT_BYTES.saturating_sub(budget.lock().unwrap().bytes);
        let expanded = match capped_read(flate2::read::GzDecoder::new(data.as_slice()), MAX_SOURCE_BYTES.min(remaining)) {
            Ok(expanded) => expanded,
            Err(_) => {
                budget.lock().unwrap().bytes = MAX_DOCUMENT_BYTES;
                return None;
            }
        };
        charge_bytes(budget, expanded.len())?;
        expanded
    } else {
        data.as_ref().clone()
    };
    charge_chains(budget, std::str::from_utf8(&expanded).ok()?)?;
    // This public usvg entry point disables external files in subdocuments. It receives plain XML,
    // so its uncapped gzip decoder cannot run; recursive data images use our same resolvers/budget.
    budget.lock().unwrap().depth += 1;
    let tree = Tree::from_data_nested(&expanded, opts).ok();
    budget.lock().unwrap().depth -= 1;
    tree.map(ImageKind::SVG)
}

// GIF's logical canvas is not the buffer resvg allocates: its first frame has a separate descriptor.
// Read that descriptor with the same parser as resvg, without decoding the pixel stream.
fn raster_dimensions(data: &[u8]) -> Option<(u64, u64)> {
    if matches!(imagesize::image_type(data).ok(), Some(imagesize::ImageType::Gif)) {
        let mut decoder = gif::DecodeOptions::new().read_info(data).ok()?;
        let frame = decoder.next_frame_info().ok()??;
        Some((u64::from(frame.width), u64::from(frame.height)))
    } else {
        let size = imagesize::blob_size(data).ok()?;
        Some((size.width as u64, size.height as u64))
    }
}

#[cfg(test)]
#[path = "source_tests.rs"]
mod tests;
