//! A plain conversion from a JPEG matches the source instead of encoding above what it carries
//! (apps/flip/docs/design.md, "Matching a JPEG source"; chosen 2026-11-23). The JPEG output takes the
//! source's estimated quality (`jpeg_quality::read`); WebP and AVIF take the lowest quality that measured
//! as both the same quality as the source and looking the same as it, from the rows below.
//! `image_preset` caps every value at the fixed one a non-JPEG source gets.
use crate::jpeg_quality::{JpegSource, Subsampling};

/// One calibration row: for a source JPEG at `jpeg` with the table's subsampling, the WebP and AVIF
/// qualities a conversion takes. Each is the lowest quality passing both tests, the larger of the two:
/// encoded from the pristine photo, it scores at least the JPEG's own SSIMULACRA2 (tile mean) against
/// that photo (the same quality), and encoded from the JPEG's decode, it scores at least Smallest's
/// threshold, 85, against that decode (it looks the same as the source). AVIF uses 4:2:0 in the 4:2:0
/// table and 4:4:4 in the 4:4:4 one; lossy WebP is always 4:2:0.
struct Row {
    jpeg: u8,
    webp: u8,
    avif: u8,
}

/// Measured 2026-11-23 on a desktop PC with `examples/jpeg-match.rs calibrate` (Flip's own encoders: jpeg-encoder,
/// libwebp method 2, aom speed 6 through the pinned libheif 1.23.7) over 15 photos: the odd-numbered Kodak
/// suite (`kodim01` to `kodim23`, 768x512 film scans Kodak released for unrestricted use) and the
/// `flip-presets` fixtures `fabric.jpg`, `night-city.jpg`, and `macro.jpg` shrunk to 1024 px. Each value
/// is the median over the photos; where a higher row's median came out one or two below the row under
/// it (search noise), it carries the lower row's value up, so a finer source never gets less. Per-photo
/// results and the spread are in apps/flip/docs/validation.md, "Matching a JPEG source". A WebP 100 means
/// the median photo never reached the 4:4:4 JPEG's score even at WebP 100; the cap takes over there.
const MATCH_420: [Row; 11] = [
    row(50, 92, 72),
    row(60, 92, 72),
    row(70, 92, 74),
    row(75, 92, 74),
    row(80, 92, 75),
    row(85, 92, 76),
    row(90, 92, 79),
    row(93, 93, 83),
    row(95, 94, 87),
    row(97, 96, 90),
    row(98, 96, 92),
];
const MATCH_444: [Row; 11] = [
    row(50, 92, 70),
    row(60, 92, 70),
    row(70, 92, 72),
    row(75, 92, 72),
    row(80, 92, 74),
    row(85, 92, 78),
    row(90, 94, 86),
    row(93, 96, 90),
    row(95, 100, 92),
    row(97, 100, 96),
    row(98, 100, 98),
];

const fn row(jpeg: u8, webp: u8, avif: u8) -> Row {
    Row { jpeg, webp, avif }
}

/// The qualities a plain conversion matches a JPEG source with, before the fixed values cap them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Matched {
    pub jpeg: u8,
    pub webp: u8,
    pub avif: u8,
}

/// The source's quality, held to the calibrated range (below its first row the IJG formula changes
/// shape and nothing was measured, so those sources get the first row), and the WebP and AVIF qualities
/// that row interpolates to, rounded up.
pub(super) fn matched(source: &JpegSource) -> Matched {
    // 4:2:2 and 4:4:0 keep more color than 4:2:0, so they take the 4:4:4 rows, the finer of the two.
    let rows: &[Row] = if source.subsampling == Subsampling::S420 {
        &MATCH_420
    } else {
        &MATCH_444
    };
    let first = &rows[0];
    let last = &rows[rows.len() - 1];
    let quality = source.quality.clamp(first.jpeg, last.jpeg);
    let upper = rows
        .iter()
        .position(|row| row.jpeg >= quality)
        .unwrap_or(rows.len() - 1);
    let lower = upper.saturating_sub(1);
    let (low, high) = (&rows[lower], &rows[upper]);
    let between = |a: u8, b: u8| -> u8 {
        if high.jpeg == low.jpeg {
            return b;
        }
        let span = u32::from(high.jpeg - low.jpeg);
        let into = u32::from(quality - low.jpeg);
        // Rows rise (a test checks), and rounding up means a source between two rows never gets less
        // than the line through them.
        let rise = u32::from(b.saturating_sub(a));
        a + (rise * into).div_ceil(span) as u8
    };
    Matched {
        jpeg: quality,
        webp: between(low.webp, high.webp),
        avif: between(low.avif, high.avif),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(quality: u8, subsampling: Subsampling) -> JpegSource {
        JpegSource {
            quality,
            exact: true,
            subsampling,
        }
    }

    #[test]
    fn rows_rise_with_quality() {
        for rows in [&MATCH_420[..], &MATCH_444[..]] {
            for pair in rows.windows(2) {
                assert!(pair[0].jpeg < pair[1].jpeg);
                assert!(pair[0].webp <= pair[1].webp && pair[0].avif <= pair[1].avif);
            }
        }
    }

    #[test]
    fn a_row_maps_to_itself_and_between_rows_rounds_up() {
        for (rows, subsampling) in [
            (&MATCH_420[..], Subsampling::S420),
            (&MATCH_444[..], Subsampling::S444),
        ] {
            for row in rows {
                let m = matched(&source(row.jpeg, subsampling));
                assert_eq!((m.jpeg, m.webp, m.avif), (row.jpeg, row.webp, row.avif));
            }
            for pair in rows.windows(2) {
                for q in pair[0].jpeg..=pair[1].jpeg {
                    let m = matched(&source(q, subsampling));
                    assert_eq!(m.jpeg, q);
                    assert!((pair[0].webp..=pair[1].webp).contains(&m.webp));
                    assert!((pair[0].avif..=pair[1].avif).contains(&m.avif));
                }
            }
        }
    }

    #[test]
    fn sources_outside_the_rows_take_the_nearest_row() {
        let low = matched(&source(20, Subsampling::S420));
        assert_eq!(low.jpeg, MATCH_420[0].jpeg);
        assert_eq!(low.webp, MATCH_420[0].webp);
        let top = MATCH_420.last().unwrap();
        let high = matched(&source(100, Subsampling::S420));
        assert_eq!((high.webp, high.avif), (top.webp, top.avif));
        // 4:2:2 and 4:4:0 take the 4:4:4 rows.
        for subsampling in [Subsampling::S422, Subsampling::S440] {
            assert_eq!(
                matched(&source(80, subsampling)),
                matched(&source(80, Subsampling::S444))
            );
        }
    }
}
