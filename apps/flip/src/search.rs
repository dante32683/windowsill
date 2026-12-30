//! The quality search behind "Smallest, near-identical" for images. Pure: given the rounds so far it
//! returns the next quality to try or the verdict, so it is tested on scripted score curves without
//! codecs. The rules and numbers are in apps/flip/docs/design.md, "The checks and their thresholds" and
//! "Images: the search".
use serde::Serialize;

/// The mean SSIMULACRA2 a candidate must reach (design: "The checks and their thresholds"). A blind
/// flip test (2026-11-23) found no difference at 80 at fit size, but maybe a trace of color merging at 80
/// zoomed in, so the threshold stays at 85 rather than dropping to 80.
pub const MEAN_THRESHOLD: f64 = 85.0;
/// Top of the aim band: a mean above it passes but spends bytes for nothing, so the search goes on.
pub const BAND_TOP: f64 = 87.0;
/// The score the straight-line prediction aims at: the middle of the band.
pub const AIM: f64 = 86.0;
/// No tile may score under this: a chosen guard so a good average can't hide one bad region.
pub const TILE_FLOOR: f64 = 75.0;
/// A lossy result must save at least this share of the original (design: "Results a preset can have").
pub const SAVING_FLOOR_PERCENT: u64 = 10;
/// Score points gained per quality step, assumed until two rounds have measured the slope.
const DEFAULT_SLOPE: f64 = 1.0;
/// A fail and a pass this close end the search: the pass is as low as the quality is worth taking.
const BRACKET_STEPS: u8 = 2;

/// One encode, decode, and score of a candidate.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct Round {
    pub quality: u8,
    /// Area-weighted mean of the tile scores.
    pub mean: f64,
    /// The lowest tile score.
    pub min: f64,
    pub bytes: u64,
}

impl Round {
    /// Passes the check: the mean threshold and the tile floor.
    pub fn passes(&self) -> bool {
        self.mean >= MEAN_THRESHOLD && self.min >= TILE_FLOOR
    }
    /// Passes and isn't wastefully above the aim: the search stops here.
    pub fn in_band(&self) -> bool {
        self.passes() && self.mean <= BAND_TOP
    }
}

/// The quality range and round cap of one output format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub min_quality: u8,
    pub max_quality: u8,
    pub max_rounds: usize,
}

/// JPEG: 70 to 95, three rounds (design: "Images: the search").
pub const JPEG_LIMITS: Limits = Limits {
    min_quality: 70,
    max_quality: 95,
    max_rounds: 3,
};
/// WebP: 75 to 97, three rounds.
pub const WEBP_LIMITS: Limits = Limits {
    min_quality: 75,
    max_quality: 97,
    max_rounds: 3,
};
/// AVIF: 70 to 95, two rounds (aom is slow).
pub const AVIF_LIMITS: Limits = Limits {
    min_quality: 70,
    max_quality: 95,
    max_rounds: 2,
};

/// What the search wants next.
#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    /// Encode, decode, and score a candidate at this quality.
    Encode(u8),
    Done(Verdict),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verdict {
    /// Index into the rounds of the smallest candidate that passed the check and the saving floor.
    /// None: the file takes the lossless move.
    pub chosen: Option<usize>,
    /// The quality the line through the last two points estimates for the aim: the value to learn.
    /// None when the estimate falls outside the quality range.
    pub learned: Option<u8>,
}

/// True when `bytes` is at most `original` less the saving floor.
pub fn clears_saving_floor(bytes: u64, original: u64) -> bool {
    bytes.saturating_mul(100) <= original.saturating_mul(100 - SAVING_FLOOR_PERCENT)
}

/// The next quality to try, or the verdict, from the rounds so far. `start` is the learned starting point.
pub fn next(rounds: &[Round], start: u8, limits: Limits, original_bytes: u64) -> Step {
    let clamp = |quality: f64| {
        quality
            .round()
            .clamp(f64::from(limits.min_quality), f64::from(limits.max_quality)) as u8
    };
    let tried = |quality: u8| rounds.iter().any(|round| round.quality == quality);
    let done = || Step::Done(verdict(rounds, limits, original_bytes));
    match rounds {
        [] => Step::Encode(clamp(f64::from(start))),
        _ if rounds.len() >= limits.max_rounds => done(),
        [first] => {
            if first.in_band() {
                return done();
            }
            let quality = clamp(f64::from(first.quality) + (AIM - first.mean) / DEFAULT_SLOPE);
            if tried(quality) {
                done()
            } else {
                Step::Encode(quality)
            }
        }
        [.., a, b] => {
            if b.in_band() {
                return done();
            }
            if a.passes() != b.passes() && a.quality.abs_diff(b.quality) <= BRACKET_STEPS {
                return done();
            }
            let mut quality = f64::from(b.quality) + (AIM - b.mean) / slope(a, b);
            // Points on both sides of the aim bracket it: the next guess stays between them.
            if (a.mean - AIM).signum() != (b.mean - AIM).signum() {
                let low = f64::from(a.quality.min(b.quality));
                let high = f64::from(a.quality.max(b.quality));
                quality = quality.clamp(low, high);
            }
            let quality = clamp(quality);
            if tried(quality) {
                done()
            } else {
                Step::Encode(quality)
            }
        }
    }
}

/// Score points per quality step between two rounds. A flat or inverted curve (an odd image, or two
/// rounds at one quality) gives nothing to extrapolate, so the default slope stands in.
fn slope(a: &Round, b: &Round) -> f64 {
    if a.quality == b.quality {
        return DEFAULT_SLOPE;
    }
    let measured = (b.mean - a.mean) / (f64::from(b.quality) - f64::from(a.quality));
    if measured > 0.0 {
        measured
    } else {
        DEFAULT_SLOPE
    }
}

fn verdict(rounds: &[Round], limits: Limits, original_bytes: u64) -> Verdict {
    let chosen = rounds
        .iter()
        .enumerate()
        .filter(|(_, round)| round.passes() && clears_saving_floor(round.bytes, original_bytes))
        .min_by_key(|(_, round)| round.bytes)
        .map(|(index, _)| index);
    let estimate = match rounds {
        [] => None,
        [only] => Some(f64::from(only.quality) + (AIM - only.mean) / DEFAULT_SLOPE),
        [.., a, b] => Some(f64::from(b.quality) + (AIM - b.mean) / slope(a, b)),
    };
    let learned = estimate.map(f64::round).and_then(|quality| {
        let in_range =
            quality >= f64::from(limits.min_quality) && quality <= f64::from(limits.max_quality);
        in_range.then_some(quality as u8)
    });
    Verdict { chosen, learned }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ORIGINAL: u64 = 1_000_000;

    fn round(quality: u8, mean: f64, bytes: u64) -> Round {
        Round {
            quality,
            mean,
            min: mean - 5.0,
            bytes,
        }
    }

    /// Runs the search against a scripted curve: quality to (mean, bytes).
    fn run(curve: impl Fn(u8) -> (f64, u64), start: u8, limits: Limits) -> (Vec<Round>, Verdict) {
        let mut rounds = Vec::new();
        loop {
            match next(&rounds, start, limits, ORIGINAL) {
                Step::Encode(quality) => {
                    let (mean, bytes) = curve(quality);
                    rounds.push(round(quality, mean, bytes));
                }
                Step::Done(verdict) => return (rounds, verdict),
            }
        }
    }

    #[test]
    fn a_first_round_in_the_band_passes_in_one_round() {
        let (rounds, verdict) = run(|_| (86.0, 500_000), 82, JPEG_LIMITS);
        assert_eq!(rounds.len(), 1);
        assert_eq!(verdict.chosen, Some(0));
        assert_eq!(verdict.learned, Some(82));
    }

    #[test]
    fn a_fail_and_a_pass_two_steps_apart_end_the_search_on_the_pass() {
        // 80 scores 84 (a fail); the line predicts 82, which scores 88: above the band, but two steps
        // from a fail is as low as the quality goes.
        let curve = |q: u8| match q {
            80 => (84.0, 400_000),
            82 => (88.0, 450_000),
            other => panic!("unexpected quality {other}"),
        };
        let (rounds, verdict) = run(curve, 80, JPEG_LIMITS);
        assert_eq!(rounds.len(), 2);
        assert_eq!(verdict.chosen, Some(1));
    }

    #[test]
    fn a_bracket_takes_a_third_round_between_the_two_points() {
        // Steep curve: 82 scores 80 (fail), the line predicts 88, which scores 92; round 3 lands between.
        let curve = |q: u8| match q {
            82 => (80.0, 400_000),
            88 => (92.0, 700_000),
            85 => (86.5, 550_000),
            other => panic!("unexpected quality {other}"),
        };
        let (rounds, verdict) = run(curve, 82, JPEG_LIMITS);
        assert_eq!(
            rounds.iter().map(|r| r.quality).collect::<Vec<_>>(),
            [82, 88, 85]
        );
        assert_eq!(verdict.chosen, Some(2));
        // The line through (88, 92) and (85, 86.5) estimates 86 at 84.7, so 85.
        assert_eq!(verdict.learned, Some(85));
    }

    #[test]
    fn a_curve_that_never_passes_tries_the_top_of_the_range_once_and_chooses_nothing() {
        let (rounds, verdict) = run(|q| (f64::from(q) - 20.0, 100_000), 82, JPEG_LIMITS);
        assert_eq!(
            rounds.iter().map(|r| r.quality).collect::<Vec<_>>(),
            [82, JPEG_LIMITS.max_quality]
        );
        assert_eq!(verdict.chosen, None);
        // 95 scored 75; the estimate for 86 is above the range, so nothing is learned.
        assert_eq!(verdict.learned, None);
    }

    #[test]
    fn a_flat_curve_uses_the_default_slope_and_the_round_cap_holds() {
        let (rounds, verdict) = run(|_| (84.0, 300_000), 80, JPEG_LIMITS);
        assert_eq!(
            rounds.iter().map(|r| r.quality).collect::<Vec<_>>(),
            [80, 82, 84]
        );
        assert_eq!(verdict.chosen, None);
    }

    #[test]
    fn avif_stops_after_two_rounds() {
        let (rounds, _) = run(|_| (84.0, 300_000), 80, AVIF_LIMITS);
        assert_eq!(rounds.len(), 2);
    }

    #[test]
    fn the_range_clamps_the_start_and_the_predictions() {
        assert_eq!(next(&[], 50, JPEG_LIMITS, ORIGINAL), Step::Encode(70));
        assert_eq!(next(&[], 99, WEBP_LIMITS, ORIGINAL), Step::Encode(97));
        // A pass far above the band at the minimum quality has nowhere to go.
        let floor = [round(70, 96.0, 100_000)];
        assert_eq!(
            next(&floor, 70, JPEG_LIMITS, ORIGINAL),
            Step::Done(Verdict {
                chosen: Some(0),
                learned: None,
            })
        );
        // The estimate for 86 from a score of 96 at 70 would be 60, outside the range: not learned.
        let ceiling = [round(95, 70.0, 900_000)];
        assert!(matches!(
            next(&ceiling, 95, JPEG_LIMITS, ORIGINAL),
            Step::Done(Verdict { chosen: None, .. })
        ));
    }

    #[test]
    fn a_pass_that_misses_the_saving_floor_is_not_chosen() {
        assert!(clears_saving_floor(900_000, ORIGINAL));
        assert!(!clears_saving_floor(900_001, ORIGINAL));
        let (rounds, verdict) = run(|_| (86.0, 950_000), 82, JPEG_LIMITS);
        assert_eq!(rounds.len(), 1);
        assert_eq!(verdict.chosen, None);
        assert_eq!(verdict.learned, Some(82));
    }

    #[test]
    fn the_smallest_passing_candidate_wins_and_the_tile_floor_fails_a_good_mean() {
        let rounds = [
            Round {
                quality: 90,
                mean: 93.0,
                min: 88.0,
                bytes: 800_000,
            },
            Round {
                quality: 83,
                mean: 86.0,
                min: 74.9,
                bytes: 500_000,
            },
            Round {
                quality: 86,
                mean: 89.0,
                min: 80.0,
                bytes: 650_000,
            },
        ];
        assert!(!rounds[1].passes());
        assert!(rounds[0].passes() && !rounds[0].in_band());
        let Step::Done(verdict) = next(&rounds, 90, JPEG_LIMITS, ORIGINAL) else {
            panic!("three rounds must end the search");
        };
        assert_eq!(verdict.chosen, Some(2));
    }

    #[test]
    fn a_measured_slope_replaces_the_default_and_an_inverted_one_does_not() {
        let a = round(80, 80.0, 1);
        let b = round(84, 82.0, 1);
        assert_eq!(slope(&a, &b), 0.5);
        assert_eq!(slope(&b, &a), 0.5);
        let inverted = round(84, 79.0, 1);
        assert_eq!(slope(&a, &inverted), DEFAULT_SLOPE);
        assert_eq!(slope(&a, &a), DEFAULT_SLOPE);
    }
}
