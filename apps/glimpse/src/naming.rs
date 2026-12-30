//! Capture file names: `2026-11-09 14-32-05 Edge.webp` for screenshots, and `.mp4` for recordings.

const MAX_LABEL: usize = 40;

/// Turns an app's description into a short, file-safe label: "Microsoft Edge" becomes "Edge".
pub fn app_label(description: &str) -> Option<String> {
    let mut name = description.trim();
    for prefix in ["Microsoft ", "Windows "] {
        if let Some(rest) = name.strip_prefix(prefix)
            && !rest.trim().is_empty()
        {
            name = rest.trim();
        }
    }
    let cleaned: String = name.chars().filter(|c| !c.is_control() && !r#"<>:"/\|?*"#.contains(*c)).take(MAX_LABEL).collect();
    let cleaned = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let cleaned = cleaned.trim_end_matches(['.', ' ']).to_owned();
    (!cleaned.is_empty()).then_some(cleaned)
}

pub struct Stamp {
    pub year: u16,
    pub month: u16,
    pub day: u16,
    pub hour: u16,
    pub minute: u16,
    pub second: u16,
}

pub fn stem(t: &Stamp, app: Option<&str>) -> String {
    let base = format!("{:04}-{:02}-{:02} {:02}-{:02}-{:02}", t.year, t.month, t.day, t.hour, t.minute, t.second);
    match app {
        Some(a) => format!("{base} {a}"),
        None => base,
    }
}

/// The file name for attempt `n` (0 is the plain name, then `-2`, `-3`, and so on).
pub fn file_name(stem: &str, n: u32, ext: &str) -> String {
    if n == 0 { format!("{stem}.{ext}") } else { format!("{stem}-{}.{ext}", n + 1) }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: Stamp = Stamp { year: 2026, month: 11, day: 9, hour: 14, minute: 32, second: 5 };

    #[test]
    fn name_is_date_first_with_app() {
        assert_eq!(file_name(&stem(&T, Some("Edge")), 0, "png"), "2026-11-09 14-32-05 Edge.png");
        assert_eq!(file_name(&stem(&T, None), 0, "mp4"), "2026-11-09 14-32-05.mp4");
    }

    #[test]
    fn collisions_count_from_two() {
        assert_eq!(file_name("a", 1, "png"), "a-2.png");
    }

    #[test]
    fn labels_are_short_and_safe() {
        assert_eq!(app_label("Microsoft Edge").unwrap(), "Edge");
        assert_eq!(app_label("Windows Explorer").unwrap(), "Explorer");
        assert_eq!(app_label("Foo: Bar/Baz.").unwrap(), "Foo BarBaz");
        assert_eq!(app_label("Microsoft"), Some("Microsoft".to_owned()));
        assert_eq!(app_label(" \t "), None);
        assert_eq!(app_label(&"x".repeat(90)).unwrap().len(), MAX_LABEL);
    }
}
