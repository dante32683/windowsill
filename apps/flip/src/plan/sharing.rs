//! Codec-free planning for the sharing preset. Publishing chooses a free numbered name atomically.
use super::*;

/// Design, For sharing: never enlarge a photo, and cap its long side at 2048 pixels.
pub const SHARING_IMAGE_MAX_SIDE: u32 = 2048;

pub fn sharing_name(input: &Path, target: Format) -> PathBuf {
    beside_name(input, "shared", target)
}

/// `clip (note).ext`, the name of a preset's new file beside `input`.
pub(super) fn beside_name(input: &Path, note: &str, target: Format) -> PathBuf {
    let mut stem = input.file_stem().unwrap_or_default().to_os_string();
    stem.push(format!(" ({note})."));
    stem.push(target.extension());
    input.with_file_name(stem)
}

/// A derived copy, always beside the input; `more` stays false because this is a preset, not a target.
pub fn plan_sharing(input: &Path) -> Result<Plan> {
    let input = std::fs::canonicalize(input)?;
    let detection = detect(&input)?;
    ensure!(
        !detection.animated,
        "sharing an animated image isn't supported"
    );
    let target = match detection.kind {
        Kind::Image | Kind::Heic => Format::Jpg,
        Kind::Video => Format::Mp4,
        _ => bail!("the sharing preset supports images and videos"),
    };
    Ok(Plan {
        output: sharing_name(&input, target),
        input,
        detection,
        target,
        preset: Preset::Sharing,
        more: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_names_preserve_dotted_and_unicode_stems() {
        let input = Path::new("C:/pics/名前.v1.png");
        let shared = sharing_name(input, Format::Jpg);
        assert_eq!(shared, Path::new("C:/pics/名前.v1 (shared).jpg"));
        assert_eq!(
            numbered_name(&shared, 2),
            Path::new("C:/pics/名前.v1 (shared) (2).jpg")
        );
    }

    #[test]
    fn sharing_plan_never_uses_an_existing_name_as_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("a.jpg");
        std::fs::write(&input, b"\xff\xd8\xff").unwrap();
        std::fs::write(dir.path().join("a (shared).jpg"), b"taken").unwrap();
        let plan = plan_sharing(&input).unwrap();
        assert_eq!(plan.output.file_name().unwrap(), "a (shared).jpg");
        assert_eq!(plan.target, Format::Jpg);
        assert_ne!(plan.input, plan.output);
        assert!(!plan.more);
        assert!(super::super::plan(&input, Format::Png, Preset::Sharing).is_err());
    }
}
