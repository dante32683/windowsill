//! SSIMULACRA2 over tiles, for "Smallest, near-identical" images. The image is cut into a grid of
//! 512 px tiles (a remainder under 256 px joins its neighbor), every tile is scored with `fast-ssim2` on a
//! few threads, and the result is the area-weighted mean and the minimum. Design:
//! apps/flip/docs/design.md, "The checks and their thresholds".
use anyhow::{Context, Result, ensure};
use fast_ssim2::{PixelDescriptor, PixelSlice, compute_ssimulacra2};
use image::{DynamicImage, GenericImageView};
use rayon::prelude::*;

/// The tile side the grid is cut at.
pub const TILE_SIDE: u32 = 512;
/// A remainder under this joins its neighbor instead of making a thin tile.
pub const MIN_REMAINDER: u32 = 256;
/// The longest a tile side can get: a full tile plus the largest remainder that joins it.
pub const MAX_TILE_SIDE: u32 = TILE_SIDE + MIN_REMAINDER - 1;
/// Tiles are scored on at most this many threads at once.
pub const MAX_THREADS: usize = 4;
/// Peak bytes the metric needs per pixel of the tile it is scoring, with the two RGB tile copies:
/// measured on a laptop as the working-set growth of a process scoring one 512 px and one 767 px tile
/// (113 for both; apps/flip/docs/validation.md, "Smallest, near-identical"). The design's starting
/// figure was 100, from the crate's whole-image 4K benchmark.
pub const METRIC_BYTES_PER_PIXEL: u64 = 113;
/// `image::Rgb8`: red, green, and blue as one byte each, the layout `fast-ssim2` scores.
const RGB_BYTES_PER_PIXEL: usize = 3;
/// 8-bit compositing rounds to nearest: `(c * a + bg * (255 - a) + 127) / 255`.
const CHANNEL_MAX: u32 = u8::MAX as u32;
const COMPOSITE_ROUNDING: u32 = CHANNEL_MAX / 2;
/// Alpha is scored over white and over black, the lower score counting.
const ALPHA_BACKGROUNDS: [u8; 2] = [u8::MAX, 0];

/// One tile of the grid, in pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tile {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl Tile {
    pub fn pixels(&self) -> u64 {
        u64::from(self.width) * u64::from(self.height)
    }
}

/// Cuts one side into spans of `TILE_SIDE`; a remainder under `MIN_REMAINDER` joins the last span.
/// A side shorter than a tile is one span.
pub fn spans(length: u32) -> Vec<(u32, u32)> {
    let full = length / TILE_SIDE;
    let remainder = length % TILE_SIDE;
    if full == 0 {
        return vec![(0, length)];
    }
    let mut spans: Vec<(u32, u32)> = (0..full).map(|i| (i * TILE_SIDE, TILE_SIDE)).collect();
    if remainder >= MIN_REMAINDER {
        spans.push((full * TILE_SIDE, remainder));
    } else if let Some(last) = spans.last_mut() {
        last.1 += remainder;
    }
    spans
}

/// The grid for an image, row by row. Every pixel is in exactly one tile.
pub fn tiles(width: u32, height: u32) -> Vec<Tile> {
    let columns = spans(width);
    spans(height)
        .into_iter()
        .flat_map(|(y, height)| {
            columns.iter().map(move |&(x, width)| Tile {
                x,
                y,
                width,
                height,
            })
        })
        .collect()
}

/// Pixels in the largest tile of the grid, without building it.
pub fn largest_tile_pixels(width: u32, height: u32) -> u64 {
    let longest = |length: u32| {
        spans(length)
            .into_iter()
            .map(|(_, len)| u64::from(len))
            .max()
            .unwrap_or(0)
    };
    longest(width) * longest(height)
}

/// The metric's share of a job's memory estimate: each thread scores one tile at a time.
pub fn memory_estimate(largest_tile_pixels: u64, threads: usize) -> u64 {
    (threads as u64)
        .saturating_mul(largest_tile_pixels)
        .saturating_mul(METRIC_BYTES_PER_PIXEL)
}

/// The most threads, up to `MAX_THREADS`, whose estimate fits in `budget`; at least one, since a
/// job that doesn't fit runs alone instead of never.
pub fn threads_within(largest_tile_pixels: u64, budget: u64) -> usize {
    (1..=MAX_THREADS)
        .rev()
        .find(|&threads| memory_estimate(largest_tile_pixels, threads) <= budget)
        .unwrap_or(1)
}

/// The tile scores pooled: the area-weighted mean and the minimum.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Score {
    pub mean: f64,
    pub min: f64,
}

/// Scores `candidate` against `source`, which must have the same size. An image with alpha is scored
/// composited over white and over black, and the lower mean (with the lower minimum) counts; the
/// caller checks that the alpha itself survived exactly.
pub fn score(source: &DynamicImage, candidate: &DynamicImage, threads: usize) -> Result<Score> {
    ensure!(
        source.dimensions() == candidate.dimensions(),
        "candidate dimensions differ from the source"
    );
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(threads.clamp(1, MAX_THREADS))
        .build()
        .context("metric thread pool")?;
    let grid = tiles(source.width(), source.height());
    let backgrounds: &[Option<u8>] = if source.color().has_alpha() || candidate.color().has_alpha()
    {
        &[Some(ALPHA_BACKGROUNDS[0]), Some(ALPHA_BACKGROUNDS[1])]
    } else {
        &[None]
    };
    let mut worst: Option<Score> = None;
    for &background in backgrounds {
        let scores: Vec<(f64, u64)> = pool.install(|| {
            grid.par_iter()
                .map(|tile| {
                    score_tile(source, candidate, *tile, background).map(|s| (s, tile.pixels()))
                })
                .collect::<Result<_>>()
        })?;
        let total: u64 = scores.iter().map(|(_, pixels)| pixels).sum();
        let mean = scores
            .iter()
            .map(|(score, pixels)| score * (*pixels as f64))
            .sum::<f64>()
            / total as f64;
        let min = scores
            .iter()
            .map(|(score, _)| *score)
            .fold(f64::INFINITY, f64::min);
        let pooled = Score { mean, min };
        worst = Some(match worst {
            Some(earlier) if earlier.mean <= pooled.mean => Score {
                mean: earlier.mean,
                min: earlier.min.min(pooled.min),
            },
            Some(earlier) => Score {
                mean: pooled.mean,
                min: earlier.min.min(pooled.min),
            },
            None => pooled,
        });
    }
    worst.context("image has no tiles")
}

fn score_tile(
    source: &DynamicImage,
    candidate: &DynamicImage,
    tile: Tile,
    background: Option<u8>,
) -> Result<f64> {
    let a = tile_rgb(source, tile, background);
    let b = tile_rgb(candidate, tile, background);
    let stride = tile.width as usize * RGB_BYTES_PER_PIXEL;
    let a = PixelSlice::new(
        &a,
        tile.width,
        tile.height,
        stride,
        PixelDescriptor::RGB8_SRGB,
    )
    .map_err(|e| anyhow::anyhow!("source tile: {e}"))?;
    let b = PixelSlice::new(
        &b,
        tile.width,
        tile.height,
        stride,
        PixelDescriptor::RGB8_SRGB,
    )
    .map_err(|e| anyhow::anyhow!("candidate tile: {e}"))?;
    compute_ssimulacra2(&a, &b).map_err(|e| anyhow::anyhow!("SSIMULACRA2: {e}"))
}

/// The tile's pixels as packed RGB, composited over `background` when given. 8-bit RGB and RGBA
/// images are read directly; other layouts go through the generic pixel view.
fn tile_rgb(image: &DynamicImage, tile: Tile, background: Option<u8>) -> Vec<u8> {
    let mut out = Vec::with_capacity(tile.pixels() as usize * RGB_BYTES_PER_PIXEL);
    let composite = |channel: u8, alpha: u8, background: u8| -> u8 {
        let alpha = u32::from(alpha);
        ((u32::from(channel) * alpha
            + u32::from(background) * (CHANNEL_MAX - alpha)
            + COMPOSITE_ROUNDING)
            / CHANNEL_MAX) as u8
    };
    match (image, background) {
        (DynamicImage::ImageRgb8(rgb), _) => {
            for y in tile.y..tile.y + tile.height {
                let row = &rgb.as_raw()
                    [((y * rgb.width() + tile.x) as usize) * RGB_BYTES_PER_PIXEL..]
                    [..tile.width as usize * RGB_BYTES_PER_PIXEL];
                out.extend_from_slice(row);
            }
        }
        (DynamicImage::ImageRgba8(rgba), Some(bg)) => {
            for y in tile.y..tile.y + tile.height {
                for p in rgba.view(tile.x, y, tile.width, 1).pixels() {
                    let [r, g, b, a] = p.2.0;
                    out.extend_from_slice(&[
                        composite(r, a, bg),
                        composite(g, a, bg),
                        composite(b, a, bg),
                    ]);
                }
            }
        }
        (_, _) => {
            for y in tile.y..tile.y + tile.height {
                for x in tile.x..tile.x + tile.width {
                    let [r, g, b, a] = image.get_pixel(x, y).0;
                    match background {
                        Some(bg) => out.extend_from_slice(&[
                            composite(r, a, bg),
                            composite(g, a, bg),
                            composite(b, a, bg),
                        ]),
                        None => out.extend_from_slice(&[r, g, b]),
                    }
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every pixel of a `width` by `height` image is in exactly one tile.
    fn covers_once(width: u32, height: u32) {
        let grid = tiles(width, height);
        let mut hits = vec![0u8; (width as usize) * (height as usize)];
        for tile in &grid {
            assert!(
                tile.width <= MAX_TILE_SIDE && tile.height <= MAX_TILE_SIDE,
                "{tile:?}"
            );
            assert!(tile.width > 0 && tile.height > 0, "{tile:?}");
            for y in tile.y..tile.y + tile.height {
                for x in tile.x..tile.x + tile.width {
                    hits[(y * width + x) as usize] += 1;
                }
            }
        }
        assert!(hits.iter().all(|&h| h == 1), "{width}x{height}");
        assert_eq!(
            largest_tile_pixels(width, height),
            grid.iter().map(Tile::pixels).max().unwrap()
        );
    }

    #[test]
    fn grids_for_odd_sizes_cover_every_pixel_once() {
        for (w, h) in [
            (1, 1),
            (511, 1),
            (513, 513),
            (767, 767),
            (768, 768),
            (1279, 300),
            (1, 1280),
        ] {
            covers_once(w, h);
        }
        assert_eq!(spans(1), [(0, 1)]);
        assert_eq!(spans(511), [(0, 511)]);
        assert_eq!(spans(513), [(0, 513)]);
        assert_eq!(spans(767), [(0, 767)]);
        assert_eq!(spans(768), [(0, 512), (512, 256)]);
        assert_eq!(spans(1279), [(0, 512), (512, 767)]);
        assert_eq!(spans(1280), [(0, 512), (512, 512), (1024, 256)]);
    }

    #[test]
    fn a_50_megapixel_frame_has_bounded_tiles_and_the_estimate_drives_the_thread_count() {
        // 8192 x 6144 is a 50 MP frame: 16 columns, 12 rows, every tile a full 512.
        let (width, height) = (8192, 6144);
        let grid = tiles(width, height);
        assert_eq!(grid.len(), 16 * 12);
        assert_eq!(grid.iter().map(Tile::pixels).sum::<u64>(), 8192 * 6144);
        assert_eq!(largest_tile_pixels(width, height), 512 * 512);
        // 8193 x 6145: the one-pixel remainders join their neighbors.
        assert_eq!(tiles(8193, 6145).len(), 16 * 12);
        assert_eq!(largest_tile_pixels(8193, 6145), 513 * 513);
        // Four threads on the largest possible tile: 4 * 767 * 767 * 100 bytes, about 235 MB.
        let largest = largest_tile_pixels(767, 767);
        assert_eq!(
            memory_estimate(largest, 4),
            4 * 767 * 767 * METRIC_BYTES_PER_PIXEL
        );
        assert_eq!(threads_within(largest, 300_000_000), 4);
        assert_eq!(threads_within(largest, 200_000_000), 3);
        assert_eq!(threads_within(largest, 60_000_000), 1);
        assert_eq!(threads_within(largest, 0), 1);
    }

    #[test]
    fn identical_images_score_100_and_alpha_takes_the_lower_background() {
        let rgb = DynamicImage::ImageRgb8(image::RgbImage::from_fn(600, 300, |x, y| {
            image::Rgb([(x % 256) as u8, (y % 256) as u8, ((x + y) % 256) as u8])
        }));
        let same = score(&rgb, &rgb, 2).unwrap();
        assert_eq!(
            same,
            Score {
                mean: 100.0,
                min: 100.0
            }
        );
        // Transparent pixels hide an RGB change over any background; the alpha check is the caller's.
        let clear = |color: u8| {
            DynamicImage::ImageRgba8(image::RgbaImage::from_fn(64, 64, |x, _| {
                image::Rgba([color, color, color, if x < 32 { 0 } else { 255 }])
            }))
        };
        let a = clear(10);
        let b = clear(10);
        assert_eq!(score(&a, &b, 1).unwrap().mean, 100.0);
        // A visible change scores under 100 on both backgrounds.
        let mut c = clear(10);
        for y in 0..64 {
            c.as_mut_rgba8()
                .unwrap()
                .put_pixel(40, y, image::Rgba([200, 10, 10, 255]));
        }
        let changed = score(&a, &c, 1).unwrap();
        assert!(changed.mean < 100.0 && changed.min <= changed.mean);
        assert!(score(&rgb, &a, 1).is_err());
    }
}
