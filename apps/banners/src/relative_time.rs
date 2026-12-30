//! Notice age wording. UTC milliseconds and the notice's local clock time come from the caller.
pub const MINUTE_MS: i64 = 60_000;
const HOUR_MS: i64 = 60 * MINUTE_MS;
pub const DAY_MS: i64 = 24 * HOUR_MS;

/// Keep sub-day ages relative, including across midnight. Older notices use a 24-hour clock.
/// Future timestamps (clock corrections) read "now" until the clock catches up.
pub fn format(created: i64, now: i64, local_hour: u16, local_minute: u16) -> String {
    let age = now.saturating_sub(created).max(0);
    match age {
        ..MINUTE_MS => "now".into(),
        MINUTE_MS..HOUR_MS => format!("{} min ago", age / MINUTE_MS),
        HOUR_MS..DAY_MS => format!("{} h ago", age / HOUR_MS),
        _ => format!("{local_hour:02}:{local_minute:02}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn age_boundaries_and_clock_fallback() {
        for (age, expected) in [
            (-1, "now"),
            (0, "now"),
            (59_999, "now"),
            (MINUTE_MS, "1 min ago"),
            (5 * MINUTE_MS, "5 min ago"),
            (HOUR_MS - 1, "59 min ago"),
            (HOUR_MS, "1 h ago"),
            (DAY_MS - 1, "23 h ago"),
            (DAY_MS, "09:07"),
            (3 * DAY_MS, "09:07"),
        ] {
            assert_eq!(format(0, age, 9, 7), expected);
        }
        assert_eq!(format(i64::MIN, i64::MAX, 23, 59), "23:59");
    }

    #[test]
    fn crossing_midnight_keeps_the_elapsed_age() {
        assert_eq!(
            format(DAY_MS - MINUTE_MS, DAY_MS + MINUTE_MS, 23, 59),
            "2 min ago"
        );
    }
}
