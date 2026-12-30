//! The fixed staging name belongs to this installer. Clear it after either a failed copy or a failed
//! replacement, and on uninstall, including when no installed binary remains (scout-index-3).
use super::{STAGED_BINARY, settings};
use anyhow::{Context, Result};
use std::path::Path;

/// Run the complete write-and-replace attempt. Retain the original error if cleanup also fails, and report
/// that failure: a later install or uninstall will retry removing the same fixed name.
pub(super) fn stage(
    target: &Path,
    write_and_replace: impl FnOnce(&Path) -> Result<()>,
) -> Result<()> {
    let staged = target
        .parent()
        .context("no install folder")?
        .join(STAGED_BINARY);
    let result = write_and_replace(&staged);
    if result.is_err()
        && let Err(error) = settings::remove_without_following(&staged)
    {
        eprintln!(
            "couldn't remove failed update {}: {error:#}",
            staged.display()
        );
    }
    result
}

pub(super) fn remove_staged(target: &Path) -> Result<()> {
    let staged = target
        .parent()
        .context("no install folder")?
        .join(STAGED_BINARY);
    settings::remove_without_following(&staged)
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::bail;

    struct Scratch(std::path::PathBuf);

    impl Scratch {
        fn new(label: &str) -> Self {
            let root = std::env::temp_dir()
                .join(format!("scout-index-stage-{label}-{}", std::process::id()));
            std::fs::create_dir(&root).unwrap();
            Self(root)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[test]
    fn failed_copy_and_failed_replacement_remove_staging_and_preserve_installed_files() {
        let root = Scratch::new("failures");
        let target = root.0.join("scout-index.exe");
        let other = root.0.join("scout.exe");
        std::fs::write(&target, "old index").unwrap();
        std::fs::write(&other, "Scout").unwrap();
        for contents in ["partial copy", "complete copy blocked on replacement"] {
            let error = stage(&target, |staged| {
                std::fs::write(staged, contents)?;
                bail!("injected failure");
            })
            .unwrap_err();
            assert_eq!(error.to_string(), "injected failure");
            assert!(!root.0.join(STAGED_BINARY).exists());
            assert_eq!(std::fs::read_to_string(&target).unwrap(), "old index");
            assert_eq!(std::fs::read_to_string(&other).unwrap(), "Scout");
        }
    }

    #[test]
    fn uninstall_clears_staging_even_without_an_installed_binary() {
        let root = Scratch::new("uninstall");
        let target = root.0.join("scout-index.exe");
        std::fs::write(root.0.join(STAGED_BINARY), "failed update").unwrap();
        std::fs::write(root.0.join("scout.exe"), "Scout").unwrap();
        remove_staged(&target).unwrap();
        remove_staged(&target).unwrap();
        assert!(!root.0.join(STAGED_BINARY).exists());
        assert!(root.0.join("scout.exe").exists());
    }

    #[test]
    #[ignore = "creates a Windows file symlink; needs Developer Mode or elevation"]
    fn staged_cleanup_removes_a_link_without_touching_its_target() {
        let root = Scratch::new("link");
        let victim = root.0.join("victim.txt");
        let target = root.0.join("scout-index.exe");
        std::fs::write(&victim, "kept").unwrap();
        std::os::windows::fs::symlink_file(&victim, root.0.join(STAGED_BINARY)).unwrap();
        remove_staged(&target).unwrap();
        assert!(!root.0.join(STAGED_BINARY).exists());
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "kept");
    }
}
