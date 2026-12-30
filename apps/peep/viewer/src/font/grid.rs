//! The glyph grid a font without Latin letters (an icon font such as Segoe Fluent Icons, a symbol font such as
//! Wingdings, a script-only font) shows instead of the Latin specimen, which would draw as empty boxes: the first
//! `style::FONT_GRID_MAX_GLYPHS` characters of its character map in code point order, each centered in a cell over
//! its code point in hex. Picked 2026-11-16, open to adjustment.

use crate::style;
use std::mem::ManuallyDrop;
use windows::{
    Win32::Graphics::{
        Direct2D::{Common::D2D_RECT_F, D2D1_DRAW_TEXT_OPTIONS_CLIP, ID2D1DeviceContext, ID2D1SolidColorBrush},
        DirectWrite::{
            DWRITE_FONT_METRICS, DWRITE_GLYPH_METRICS, DWRITE_GLYPH_RUN, DWRITE_MEASURING_MODE_NATURAL, DWRITE_UNICODE_RANGE,
            IDWriteFont, IDWriteFont1, IDWriteFontFace, IDWriteTextFormat,
        },
    },
    core::{Interface, Result},
};
use windows_numerics::Vector2;

/// The letters probed for Latin support; a font with fewer than half of them gets the grid.
const LATIN_PROBE: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
/// Most character-map ranges read. A font lists a few hundred at most (Arial Unicode MS, the largest common one,
/// has under 300); past this the rest are skipped. A chosen bound against a hostile file.
const MAX_RANGES: u32 = 4096;
/// Candidates looked at before blank glyphs (spaces, format controls with no ink) are dropped: four per cell kept.
const CANDIDATES_PER_GLYPH: usize = 4;

/// Whether the font gets the grid: a symbol font (its letters are pictures), or one missing most Latin letters.
pub(super) fn wants_grid(font: &IDWriteFont) -> bool {
    // SAFETY: plain DirectWrite queries on a live font.
    unsafe {
        if font.IsSymbolFont().as_bool() {
            return true;
        }
        let present = LATIN_PROBE.chars().filter(|&c| font.HasCharacter(u32::from(c)).is_ok_and(|has| has.as_bool())).count();
        present * 2 < LATIN_PROBE.chars().count()
    }
}

struct Cell {
    label: Vec<u16>,
    index: u16,
    /// The size the glyph is drawn at: `FONT_GRID_GLYPH_SIZE`, or less for one whose ink wouldn't fit the cell.
    em: f32,
    /// The glyph's baseline origin from the cell's top-left corner, which centers its ink in the glyph band.
    origin: (f32, f32),
}

/// The glyphs a grid shows, and how many characters the font maps in all.
pub(super) struct Glyphs {
    face: IDWriteFontFace,
    cells: Vec<Cell>,
    pub(super) total: u64,
}

/// Where a glyph's ink sits in its cell (`Cell::em` and `Cell::origin`), from its design metrics.
fn place(metrics: &DWRITE_GLYPH_METRICS, units_per_em: f32) -> Option<(f32, (f32, f32))> {
    let ink_w = metrics.advanceWidth as f32 - metrics.leftSideBearing as f32 - metrics.rightSideBearing as f32;
    let ink_h = metrics.advanceHeight as f32 - metrics.topSideBearing as f32 - metrics.bottomSideBearing as f32;
    if ink_w <= 0.0 || ink_h <= 0.0 || units_per_em <= 0.0 {
        return None;
    }
    let band = style::FONT_GRID_CELL_H - style::FONT_GRID_LABEL_H;
    let room = |side: f32| side - 2.0 * style::FONT_GRID_INSET;
    let em = style::FONT_GRID_GLYPH_SIZE
        .min(room(style::FONT_GRID_CELL_W) * units_per_em / ink_w)
        .min(room(band) * units_per_em / ink_h);
    let k = em / units_per_em;
    // DirectWrite measures the black box from the vertical origin, which sits `verticalOriginY` above the baseline
    // (DWRITE_GLYPH_METRICS); the ink's middle is then this far above the baseline.
    let ink_top = metrics.verticalOriginY as f32 - metrics.topSideBearing as f32;
    let middle_above = ink_top - ink_h / 2.0;
    let x = (style::FONT_GRID_CELL_W - ink_w * k) / 2.0 - metrics.leftSideBearing as f32 * k;
    let y = band / 2.0 + middle_above * k;
    Some((em, (x, y)))
}

/// The first `FONT_GRID_MAX_GLYPHS` characters the font maps, in code point order, skipping controls and glyphs
/// with no ink.
pub(super) fn collect(font: &IDWriteFont) -> Result<Glyphs> {
    let font1: IDWriteFont1 = font.cast()?;
    let mut count = 0;
    // SAFETY: plain DirectWrite calls on a live font and face; every buffer passed is sized for the count given,
    // and the out-parameters are locals.
    unsafe {
        // Asking with no buffer reports the count (and fails with "buffer too small", which is expected).
        let _too_small = font1.GetUnicodeRanges(None, &mut count);
        let mut ranges = vec![DWRITE_UNICODE_RANGE::default(); count.min(MAX_RANGES) as usize];
        if !ranges.is_empty() {
            font1.GetUnicodeRanges(Some(&mut ranges), &mut count)?;
        }
        let total = ranges.iter().map(|r| u64::from(r.last.saturating_sub(r.first)) + 1).sum();
        let wanted = style::FONT_GRID_MAX_GLYPHS * CANDIDATES_PER_GLYPH;
        let codes: Vec<u32> = ranges
            .iter()
            .flat_map(|r| r.first..=r.last)
            .filter(|&code| char::from_u32(code).is_some_and(|c| !c.is_control() && !c.is_whitespace()))
            .take(wanted)
            .collect();
        let face = font.CreateFontFace()?;
        let mut indices = vec![0u16; codes.len()];
        let mut metrics = vec![DWRITE_GLYPH_METRICS::default(); codes.len()];
        if !codes.is_empty() {
            face.GetGlyphIndices(codes.as_ptr(), codes.len() as u32, indices.as_mut_ptr())?;
            face.GetDesignGlyphMetrics(indices.as_ptr(), indices.len() as u32, metrics.as_mut_ptr(), false)?;
        }
        let mut font_metrics = DWRITE_FONT_METRICS::default();
        face.GetMetrics(&mut font_metrics);
        let units_per_em = f32::from(font_metrics.designUnitsPerEm);
        let cells = codes
            .iter()
            .zip(&indices)
            .zip(&metrics)
            .filter(|((_, index), _)| **index != 0)
            .filter_map(|((code, index), m)| {
                let (em, origin) = place(m, units_per_em)?;
                Some(Cell { label: format!("{code:04X}").encode_utf16().collect(), index: *index, em, origin })
            })
            .take(style::FONT_GRID_MAX_GLYPHS)
            .collect();
        Ok(Glyphs { face, cells, total })
    }
}

impl Glyphs {
    pub(super) fn shown(&self) -> usize {
        self.cells.len()
    }

    /// Columns that fit `width` DIPs, at least one.
    pub(super) fn columns(width: f32) -> usize {
        ((width / style::FONT_GRID_CELL_W).floor() as usize).max(1)
    }

    /// The grid's height with `columns` columns.
    pub(super) fn height(&self, columns: usize) -> f32 {
        self.cells.len().div_ceil(columns) as f32 * style::FONT_GRID_CELL_H
    }

    /// Draws the cells whose rows fall inside 0..`view_h`, the grid's top-left at (`x`, `top`) in view DIPs.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn draw(
        &self,
        dc: &ID2D1DeviceContext,
        (x, top): (f32, f32),
        columns: usize,
        view_h: f32,
        ink: &ID2D1SolidColorBrush,
        dim: &ID2D1SolidColorBrush,
        label: &IDWriteTextFormat,
    ) {
        let (cell_w, cell_h) = (style::FONT_GRID_CELL_W, style::FONT_GRID_CELL_H);
        for (n, cell) in self.cells.iter().enumerate() {
            let (cx, cy) = (x + (n % columns) as f32 * cell_w, top + (n / columns) as f32 * cell_h);
            if cy + cell_h < 0.0 || cy > view_h {
                continue;
            }
            let run = DWRITE_GLYPH_RUN {
                fontFace: ManuallyDrop::new(Some(self.face.clone())),
                fontEmSize: cell.em,
                glyphCount: 1,
                glyphIndices: &cell.index,
                ..Default::default()
            };
            let band = cell_h - style::FONT_GRID_LABEL_H;
            let label_box = D2D_RECT_F { left: cx, top: cy + band, right: cx + cell_w, bottom: cy + cell_h };
            // SAFETY: drawing calls on the context of the open drawing session; the run's glyph index and face
            // outlive the call, and the face reference the run holds is released right after.
            unsafe {
                dc.DrawGlyphRun(
                    Vector2 { X: cx + cell.origin.0, Y: cy + cell.origin.1 },
                    &run,
                    None,
                    ink,
                    DWRITE_MEASURING_MODE_NATURAL,
                );
                dc.DrawText(&cell.label, label, &label_box, dim, D2D1_DRAW_TEXT_OPTIONS_CLIP, DWRITE_MEASURING_MODE_NATURAL);
            }
            drop(ManuallyDrop::into_inner(run.fontFace));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metrics(lsb: i32, advance: u32, rsb: i32, tsb: i32, advance_h: u32, bsb: i32, origin_y: i32) -> DWRITE_GLYPH_METRICS {
        DWRITE_GLYPH_METRICS {
            leftSideBearing: lsb,
            advanceWidth: advance,
            rightSideBearing: rsb,
            topSideBearing: tsb,
            advanceHeight: advance_h,
            bottomSideBearing: bsb,
            verticalOriginY: origin_y,
        }
    }

    #[test]
    fn a_glyph_is_centered_in_its_band_by_its_ink() {
        // A 1000-unit em; a 500 x 500 square of ink from x 250 and from 600 above the baseline down to 100.
        let square = metrics(250, 1000, 250, 200, 1000, 300, 800);
        let (em, (x, y)) = place(&square, 1000.0).unwrap();
        assert_eq!(em, style::FONT_GRID_GLYPH_SIZE);
        let k = em / 1000.0;
        // The ink's left edge sits at x + 250k, its width 500k, so it's centered across the cell.
        assert!(((x + 250.0 * k) + 500.0 * k / 2.0 - style::FONT_GRID_CELL_W / 2.0).abs() < 1e-3);
        // Its middle, 350 above the baseline, lands at the band's middle.
        let band = style::FONT_GRID_CELL_H - style::FONT_GRID_LABEL_H;
        assert!((y - 350.0 * k - band / 2.0).abs() < 1e-3);
    }

    #[test]
    fn a_wide_glyph_shrinks_to_its_cell_and_a_blank_one_is_dropped() {
        let wide = metrics(0, 8000, 0, 200, 1000, 300, 800);
        let (em, _) = place(&wide, 1000.0).unwrap();
        assert!(8000.0 * em / 1000.0 <= style::FONT_GRID_CELL_W - 2.0 * style::FONT_GRID_INSET + 1e-3);
        let space = metrics(0, 250, 250, 0, 1000, 1000, 800);
        assert!(place(&space, 1000.0).is_none());
    }

    #[test]
    fn columns_fill_the_width() {
        assert_eq!(Glyphs::columns(style::FONT_GRID_CELL_W * 11.5), 11);
        assert_eq!(Glyphs::columns(1.0), 1);
    }
}
