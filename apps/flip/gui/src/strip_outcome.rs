//! What the two removing actions ("Remove location and camera info" and "Remove audio") say on the card: the
//! title, the line, and each file's row. A file with nothing to remove gets the title alone ("No audio to remove"),
//! since that already says it didn't change.

use crate::outcome::{Batch, Outcome, failure_lead, name, size, status_line};
use std::path::PathBuf;

/// The words that differ between the two actions.
pub struct Words {
    /// A file that carried none of it.
    pub none: &'static str,
    /// What comes off, as in "Removing info from a.jpg".
    pub what: &'static str,
    /// The title for one finished file. "Remove audio" shows "Saved a (no audio).mp4" instead
    /// (`outcome::convert`), since it saves a new file.
    pub one: &'static str,
}
pub const INFO: Words = Words {
    none: "No location or camera info",
    what: "info",
    one: "Removed location and camera info",
};
pub const AUDIO: Words = Words {
    none: "No audio to remove",
    what: "audio",
    one: "Removed audio",
};

/// A row whose file lost some: how many bytes smaller it got.
pub fn removed_detail(before: u64, after: u64) -> String {
    format!("Removed {}", size(before.saturating_sub(after)))
}

/// The card's title and line for a finished batch. `changed` files lost info, `unchanged` had none, and
/// `removed` is the bytes the changed files shrank by.
pub fn outcome(
    words: &Words,
    files: &[PathBuf],
    changed: usize,
    unchanged: usize,
    errors: Vec<String>,
    warnings: Vec<String>,
    removed: u64,
) -> Outcome {
    let total = files.len();
    let sticky = !errors.is_empty() || !warnings.is_empty();
    let what = words.what;
    let title = if changed == 0 && errors.is_empty() {
        words.none.to_owned()
    } else if changed == 0 {
        format!("Couldn't remove {what} from {}", name(files))
    } else if changed < total {
        format!("Removed {what} from {changed} of {total} files")
    } else if total == 1 {
        words.one.to_owned()
    } else {
        format!("Removed {what} from {total} files")
    };
    if changed == 0 {
        let line = status_line(errors.into_iter().chain(warnings));
        return Outcome {
            title,
            line,
            sticky,
            converted: Some((0, total)),
            rows: Vec::new(),
            batch: None,
        };
    }
    let mut lead = Vec::new();
    if !errors.is_empty() {
        lead.push(failure_lead(&errors, total, "couldn't be changed"));
    }
    if unchanged > 0 {
        lead.push(format!("{unchanged} had none"));
    }
    let warning_line = status_line(warnings);
    if !warning_line.is_empty() {
        lead.push(warning_line);
    }
    // One file's line says how much came off; a batch's per-file rows say it, since an Undo of one row would
    // leave a total stale.
    if total == 1 && lead.is_empty() {
        lead.push(format!("Removed {}", size(removed)));
    }
    let lead = lead.join(" · ");
    let batch = Batch {
        title: title.clone(),
        lead: lead.clone(),
        sizes: false,
        sticky,
    };
    Outcome {
        title,
        line: lead,
        sticky,
        converted: Some((changed, total)),
        rows: Vec::new(),
        batch: Some(batch),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files(count: usize) -> Vec<PathBuf> {
        (0..count)
            .map(|i| PathBuf::from(format!("p{i}.jpg")))
            .collect()
    }

    #[test]
    fn one_file_says_what_came_off() {
        let done = outcome(&INFO, &files(1), 1, 0, vec![], vec![], 3_100);
        assert_eq!(done.title, "Removed location and camera info");
        assert_eq!(done.line, "Removed 3.1 KB");
        assert!(!done.sticky);
    }

    #[test]
    fn a_file_with_none_gets_only_the_title() {
        let done = outcome(&INFO, &files(1), 0, 1, vec![], vec![], 0);
        assert_eq!(done.title, "No location or camera info");
        assert_eq!(done.line, "");
        let batch = outcome(&INFO, &files(3), 0, 3, vec![], vec![], 0);
        assert_eq!(batch.line, "");
        assert!(!batch.sticky && batch.batch.is_none());
    }

    #[test]
    fn a_mixed_batch_counts_the_files_and_the_ones_without_any() {
        let done = outcome(&INFO, &files(3), 2, 1, vec![], vec![], 9_000);
        assert_eq!(done.title, "Removed info from 2 of 3 files");
        assert_eq!(done.line, "1 had none");
        let all = outcome(&INFO, &files(3), 3, 0, vec![], vec![], 9_000);
        assert_eq!(all.title, "Removed info from 3 files");
        assert_eq!(all.line, "");
    }

    #[test]
    fn remove_audio_says_audio() {
        let silent = outcome(&AUDIO, &files(1), 0, 1, vec![], vec![], 0);
        assert_eq!(silent.title, "No audio to remove");
        assert_eq!(silent.line, "");
        let failed = vec!["Couldn't finish this file".to_owned()];
        let done = outcome(&AUDIO, &files(1), 0, 0, failed, vec![], 0);
        assert_eq!(done.title, "Couldn't remove audio from p0.jpg");
    }

    #[test]
    fn a_failure_keeps_the_card_up() {
        let done = outcome(
            &INFO,
            &files(1),
            0,
            0,
            vec!["Couldn't keep all of this file's metadata".into()],
            vec![],
            0,
        );
        assert_eq!(done.title, "Couldn't remove info from p0.jpg");
        assert_eq!(done.line, "Couldn't keep all of this file's metadata");
        assert!(done.sticky);
    }

    #[test]
    fn a_batch_without_rows_names_the_first_failure_reason() {
        let errors = vec!["Couldn't keep all of this file's metadata".to_owned()];
        let big = outcome(&INFO, &files(7), 6, 0, errors.clone(), vec![], 9_000);
        assert_eq!(
            big.line,
            "1 couldn't be changed: Couldn't keep all of this file's metadata"
        );
        let small = outcome(&INFO, &files(3), 2, 0, errors, vec![], 9_000);
        assert_eq!(small.line, "1 couldn't be changed");
    }

    #[test]
    fn a_row_says_how_many_bytes_came_off() {
        assert_eq!(removed_detail(10_000, 6_900), "Removed 3.1 KB");
        assert_eq!(removed_detail(10, 20), "Removed 0.0 KB");
    }
}
