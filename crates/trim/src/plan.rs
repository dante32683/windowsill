//! Which pieces of a kept range are copied and which are re-encoded (`docs/trim.md`, Smart cut). A decoder can only
//! start at a keyframe, so the part before the first keyframe inside the range is re-encoded, the stretch from that
//! keyframe to the last keyframe inside the range is copied untouched, and the tail after it is re-encoded; a range
//! with no keyframe strictly inside it is re-encoded whole. Cuts within `TOLERANCE` of a keyframe count as on it.

use crate::{Keep, Seconds};

/// One piece of the trimmed result, in order.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Piece {
    /// Packets copied without decoding; the range starts on a keyframe.
    Copy(Keep),
    /// Frames decoded and encoded again.
    Encode(Keep),
}

/// How close to a keyframe a cut may be to count as on it: half a frame at 240 fps, so timestamps that went
/// through ffprobe's text output (microsecond precision) and float arithmetic still match.
pub const TOLERANCE: Seconds = 1.0 / 480.0;

/// The pieces that make up `keep` of a clip whose keyframes are at `keyframes` (ascending, seconds).
pub fn pieces(keyframes: &[Seconds], keep: Keep) -> Vec<Piece> {
    let on = |a: Seconds, b: Seconds| (a - b).abs() <= TOLERANCE;
    // The first keyframe at or after the start, and the last at or before the end, each snapped within tolerance.
    let first = keyframes
        .iter()
        .copied()
        .find(|&k| k >= keep.start - TOLERANCE);
    let last = keyframes
        .iter()
        .copied()
        .rev()
        .find(|&k| k <= keep.end + TOLERANCE);
    let (Some(first), Some(last)) = (first, last) else {
        return vec![Piece::Encode(keep)];
    };
    if first > last || on(first, last) || first >= keep.end - TOLERANCE {
        // No copyable stretch between two keyframes inside the range.
        return vec![Piece::Encode(keep)];
    }
    let mut out = Vec::with_capacity(3);
    let copy_start = if on(first, keep.start) {
        keep.start
    } else {
        first
    };
    if copy_start > keep.start {
        out.push(Piece::Encode(Keep {
            start: keep.start,
            end: copy_start,
        }));
    }
    let copy_end = if on(last, keep.end) { keep.end } else { last };
    out.push(Piece::Copy(Keep {
        start: copy_start,
        end: copy_end,
    }));
    if copy_end < keep.end {
        out.push(Piece::Encode(Keep {
            start: copy_end,
            end: keep.end,
        }));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEYFRAMES: [Seconds; 5] = [0.0, 2.0, 4.0, 6.0, 8.0];
    fn keep(start: Seconds, end: Seconds) -> Keep {
        Keep { start, end }
    }

    #[test]
    fn ends_between_keyframes_are_encoded_around_a_copy() {
        assert_eq!(
            pieces(&KEYFRAMES, keep(1.0, 7.0)),
            [
                Piece::Encode(keep(1.0, 2.0)),
                Piece::Copy(keep(2.0, 6.0)),
                Piece::Encode(keep(6.0, 7.0))
            ]
        );
    }

    #[test]
    fn a_start_on_a_keyframe_needs_no_leading_encode() {
        assert_eq!(
            pieces(&KEYFRAMES, keep(2.0, 7.0)),
            [Piece::Copy(keep(2.0, 6.0)), Piece::Encode(keep(6.0, 7.0))]
        );
    }

    #[test]
    fn an_end_on_a_keyframe_needs_no_trailing_encode() {
        assert_eq!(
            pieces(&KEYFRAMES, keep(1.0, 6.0)),
            [Piece::Encode(keep(1.0, 2.0)), Piece::Copy(keep(2.0, 6.0))]
        );
    }

    #[test]
    fn both_ends_on_keyframes_copy_everything() {
        assert_eq!(
            pieces(&KEYFRAMES, keep(0.0, 8.0)),
            [Piece::Copy(keep(0.0, 8.0))]
        );
    }

    #[test]
    fn a_range_inside_one_group_of_pictures_is_encoded_whole() {
        assert_eq!(
            pieces(&KEYFRAMES, keep(2.5, 3.5)),
            [Piece::Encode(keep(2.5, 3.5))]
        );
    }

    #[test]
    fn a_range_spanning_one_keyframe_is_encoded_whole() {
        // Copying nothing but a keyframe's own instant gains nothing, so both halves are one encode.
        assert_eq!(
            pieces(&KEYFRAMES, keep(3.0, 5.0)),
            [Piece::Encode(keep(3.0, 5.0))]
        );
    }

    #[test]
    fn a_cut_a_hair_off_a_keyframe_counts_as_on_it() {
        let hair = TOLERANCE / 2.0;
        assert_eq!(
            pieces(&KEYFRAMES, keep(2.0 + hair, 6.0 - hair)),
            [Piece::Copy(keep(2.0 + hair, 6.0 - hair))]
        );
    }

    #[test]
    fn no_keyframes_means_one_encode() {
        assert_eq!(pieces(&[], keep(1.0, 3.0)), [Piece::Encode(keep(1.0, 3.0))]);
    }
}
