//! What a finished conversion or restore says: the card's title and line, one row per file, and what Undo can
//! still restore. No window code, so the wording and the batch rules are unit-tested.

use crate::{app, strip_outcome};
use flip::{
    Engine,
    plan::{Format, Preset},
};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

// Flip's design.md size policy uses decimal SI units: one kilobyte is 1000 bytes.
const BYTES_PER_KB: u64 = 1_000;
const BYTES_PER_MB: u64 = BYTES_PER_KB * BYTES_PER_KB;
const BYTES_PER_GB: u64 = BYTES_PER_MB * BYTES_PER_KB;

/// One input file's result, for the card's per-file rows.
#[derive(Clone, Debug, PartialEq)]
pub struct RowOutcome {
    /// "a.png → a.webp", or just the file name when it failed or kept its name.
    pub label: String,
    /// The row's second line: why it failed, "renamed: b.webp existed", or the size change.
    pub detail: String,
    /// The output this row's own Undo restores; none when the file failed or can't be undone.
    pub undo: Option<PathBuf>,
    /// The file was converted (or restored). A failed or skipped file is not.
    pub ok: bool,
    /// Input and output size in bytes of a converted file; none for a failed or restored one.
    pub sizes: Option<(u64, u64)>,
}

/// What a finished conversion said about the whole batch. The card keeps saying it after a single-row Undo
/// while some file is still converted (design.md, Per-file rows).
#[derive(Clone, Debug, PartialEq)]
pub struct Batch {
    /// "Converted 3 files to WEBP".
    pub title: String,
    /// What the subtitle says before the restored count and the sizes: "1 couldn't convert", "Canceled", or a
    /// warning. Empty for a clean batch.
    pub lead: String,
    /// Whether the subtitle ends with the sizes of the files still converted.
    pub sizes: bool,
    /// Whether the batch card stays until dismissed.
    pub sticky: bool,
}

pub struct Outcome {
    pub title: String,
    pub line: String,
    pub sticky: bool,
    /// Successful conversions, including those whose Undo journal warned.
    pub converted: Option<(usize, usize)>,
    /// One per input file, in input order. Empty when the work failed before reaching any file.
    pub rows: Vec<RowOutcome>,
    /// Set when a conversion converted at least one file.
    pub batch: Option<Batch>,
}
const PANIC_LINE: &str = "Flip hit an internal error.";
/// A row's status after its Undo put the original back.
pub const RESTORED_DETAIL: &str = "Restored";
/// A row's status after its Undo deleted a "More formats" output (design.md: "Removed").
pub const REMOVED_DETAIL: &str = "Removed";
pub fn guarded(title: String, work: impl FnOnce() -> Outcome) -> Outcome {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)).unwrap_or_else(|_| Outcome {
        title,
        line: PANIC_LINE.to_owned(),
        sticky: true,
        converted: None,
        rows: Vec::new(),
        batch: None,
    })
}
fn file_name(path: &Path) -> String {
    path.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}
/// "a.png → a.webp", or the one name when the file kept it (Smaller keeps a file's own name).
pub fn arrow_label(from: &Path, to: &Path) -> String {
    let (from, to) = (file_name(from), file_name(to));
    if from.eq_ignore_ascii_case(&to) {
        from
    } else {
        format!("{from} → {to}")
    }
}
/// "renamed: b.webp existed" when `output` isn't the name `preset` would give `input`, because that
/// name was taken and the output was numbered (design.md, Name clashes).
fn rename_note(input: &Path, output: &Path, preset: Preset) -> Option<String> {
    let extension = output.extension()?;
    let target = extension.to_string_lossy().parse::<Format>();
    let wanted = target
        .ok()
        .and_then(|target| preset.output_beside(input, target))
        .unwrap_or_else(|| input.with_extension(extension));
    let wanted = file_name(&wanted);
    (!wanted.eq_ignore_ascii_case(&file_name(output))).then(|| format!("renamed: {wanted} existed"))
}
/// The name a row shows before its output exists: the name the conversion would take if nothing is in the way.
pub fn planned_label(input: &Path, to: Option<Format>) -> String {
    match to {
        Some(to) => arrow_label(input, &input.with_extension(to.extension())),
        None => file_name(input),
    }
}
pub fn engine() -> Engine {
    Engine {
        store: flip::undo::StoreOptions {
            root: std::env::var_os("FLIP_UNDO_ROOT").map(PathBuf::from),
            ..Default::default()
        },
    }
}
pub fn name(files: &[PathBuf]) -> String {
    if files.len() == 1 {
        files[0]
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned()
    } else {
        format!("{} files", files.len())
    }
}
pub(crate) fn size(n: u64) -> String {
    let (v, unit) = if n >= BYTES_PER_GB {
        (n as f64 / BYTES_PER_GB as f64, "GB")
    } else if n >= BYTES_PER_MB {
        (n as f64 / BYTES_PER_MB as f64, "MB")
    } else {
        (n as f64 / BYTES_PER_KB as f64, "KB")
    };
    format!("{v:.1} {unit}")
}
// Classify native errors before falling back to conservative engine-policy summaries.
// Unknown diagnostics never become card text; the full chain stays in last-run.log.
pub fn short_reason(error: &anyhow::Error) -> &'static str {
    app::log(&format!("{error:#}"));
    for cause in error.chain() {
        if let Some(io) = cause.downcast_ref::<std::io::Error>() {
            return match io.kind() {
                std::io::ErrorKind::PermissionDenied => "Couldn't access this file",
                std::io::ErrorKind::NotFound => "Couldn't find this file or a required converter",
                std::io::ErrorKind::AlreadyExists => "Couldn't replace an existing file",
                _ => "Couldn't read or save this file",
            };
        }
    }
    let detail = format!("{error:#}").to_lowercase();
    if detail.contains(&flip::undo::ADDED_FILE_EDITED.to_lowercase()) {
        "Kept: it was edited since"
    } else if detail.contains("metadata") || detail.contains("exif") || detail.contains("icc") {
        "Couldn't keep all of this file's metadata"
    } else if detail.contains("unsupported")
        || detail.contains("not supported")
        || detail.contains("tone-mapping")
    {
        "Couldn't convert this kind of file safely"
    } else if detail.contains(flip::media::MULTIPLE_AUDIO_TRACKS) {
        "Couldn't convert: more than one audio track"
    } else if detail.contains(flip::media::NO_AUDIO_TRACK) {
        "Couldn't convert: no audio track"
    } else if detail.contains(&flip::tiff::MULTIPLE_PAGES.to_lowercase()) {
        "Couldn't convert: more than one page"
    } else if detail.contains("destination") || detail.contains("collision") {
        "Couldn't replace an existing file"
    } else if detail.contains("libheif") || detail.contains("ffmpeg") || detail.contains("ffprobe")
    {
        "Couldn't use the required converter"
    } else {
        "Couldn't finish this file"
    }
}
pub(crate) fn status_line(messages: impl IntoIterator<Item = String>) -> String {
    let mut unique = Vec::new();
    for message in messages {
        if !unique.contains(&message) {
            unique.push(message);
        }
    }
    // One line is available. Summarize distinct reasons rather than ellipsizing a chain.
    match unique.as_slice() {
        [] => String::new(),
        [one] => one.clone(),
        _ => format!(
            "{}, and {} other {}",
            unique[0],
            unique.len() - 1,
            if unique.len() == 2 { "issue" } else { "issues" }
        ),
    }
}
/// How many files failed, with the first reason when the card shows no per-file rows to give it
/// ("3 couldn't convert: Couldn't finish this file"). A batch with rows keeps the bare count.
pub(crate) fn failure_lead(errors: &[String], total: usize, what: &str) -> String {
    let count = format!("{} {what}", errors.len());
    match errors.first() {
        Some(reason) if !(crate::view::MIN_ROW_FILES..=crate::view::MAX_ROWS).contains(&total) => {
            format!("{count}: {reason}")
        }
        _ => count,
    }
}
fn recovery_notices(engine: &Engine, files: &[PathBuf]) -> Vec<String> {
    let mut messages = Vec::new();
    for file in files {
        match engine.recovery_status(file) {
            Ok(notices) if !notices.is_empty() => {
                app::log(&format!("Recovery: {notices:?}"));
                messages.push("Couldn't recover earlier Undo data. See Flip's last-run.log".into());
            }
            Err(error) => {
                messages.push(short_reason(&error).into());
            }
            _ => {}
        }
    }
    messages
}

fn undo_warning_allows_action(warnings: &[flip::undo::CommitWarning]) -> bool {
    warnings
        .iter()
        .all(|warning| matches!(warning.kind, flip::undo::CommitWarningKind::Pruning))
}

pub fn restore(
    files: Vec<PathBuf>,
    skip_unavailable: bool,
    fractions: Arc<Mutex<Vec<f64>>>,
) -> Outcome {
    let engine = engine();
    let mut restored = Vec::new();
    let mut removed = 0;
    let mut errors = Vec::new();
    let mut warnings = recovery_notices(&engine, &files);
    let mut skipped = 0;
    let mut rows = Vec::new();
    for (index, file) in files.iter().enumerate() {
        let failed = |detail: &str| RowOutcome {
            label: file_name(file),
            detail: detail.to_owned(),
            undo: None,
            ok: false,
            sizes: None,
        };
        if skip_unavailable {
            match engine.can_undo(file) {
                Ok(false) => {
                    skipped += 1;
                    rows.push(failed("No Undo available"));
                    continue;
                }
                Ok(true) => {}
                Err(e) => {
                    errors.push(short_reason(&e).to_owned());
                    rows.push(failed(short_reason(&e)));
                    continue;
                }
            }
        }
        match engine.undo_report(file) {
            Ok(result) => {
                for warning in result.warnings {
                    app::log(&warning);
                    warnings.push("Couldn't clean up earlier Undo data".into());
                }
                if let Some(kept) = &result.kept {
                    warnings.push(format!("Kept your edited {}", file_name(kept)));
                }
                rows.push(RowOutcome {
                    label: if result.removed {
                        file_name(file)
                    } else {
                        arrow_label(file, &result.restored)
                    },
                    detail: if result.removed {
                        REMOVED_DETAIL
                    } else {
                        RESTORED_DETAIL
                    }
                    .into(),
                    undo: None,
                    ok: true,
                    sizes: None,
                });
                restored.push(result.restored);
                removed += usize::from(result.removed);
                fractions
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)[index] = 1.0;
                app::wake();
            }
            Err(e) => {
                errors.push(short_reason(&e).to_owned());
                rows.push(failed(short_reason(&e)));
            }
        }
    }
    let mut outcome = restore_outcome(&files, &restored, errors, warnings, skipped);
    outcome.rows = rows;
    // Undoing "More formats" files deletes them; the originals were never replaced.
    if removed > 0 && removed == files.len() && restored.len() == files.len() {
        outcome.title = format!("Removed {}", name(&files));
    }
    outcome
}
fn restore_outcome(
    files: &[PathBuf],
    restored: &[PathBuf],
    errors: Vec<String>,
    warnings: Vec<String>,
    skipped: usize,
) -> Outcome {
    let sticky = !errors.is_empty() || restored.is_empty() || !warnings.is_empty();
    let title = if restored.is_empty() {
        format!("Couldn't restore {}", name(files))
    } else if restored.len() != files.len() {
        format!("Restored {} of {} files", restored.len(), files.len())
    } else {
        format!("Restored {}", name(restored))
    };
    let line = status_line(errors.into_iter().chain(warnings));
    let line = if skipped > 0 {
        format!("{skipped} skipped because Undo isn't available. {line}")
            .trim_end()
            .to_owned()
    } else {
        line
    };
    Outcome {
        title,
        line,
        sticky,
        converted: None,
        rows: Vec::new(),
        batch: None,
    }
}
pub fn target_label(files: &[PathBuf], to: Option<Format>) -> String {
    if let Some(to) = to {
        return to.extension().to_uppercase();
    }
    let mut formats = Vec::new();
    for file in files {
        if let Ok(d) = flip::plan::detect(file) {
            let f = d.source.to_uppercase();
            if !formats.contains(&f) {
                formats.push(f);
            }
        }
    }
    formats.join(", ")
}
pub fn convert(
    files: Vec<PathBuf>,
    to: Option<Format>,
    preset: Preset,
    fractions: Arc<Mutex<Vec<f64>>>,
    format: String,
    cancellation: flip::batch::Cancellation,
) -> Outcome {
    let engine = engine();
    // Measured first: a Smaller conversion replaces its input, which then holds the output's size.
    let sizes_before: Vec<u64> = files
        .iter()
        .map(|p| std::fs::metadata(p).map_or(0, |m| m.len()))
        .collect();
    // Input sizes of the files that converted: the subtitle's sizes cover only those.
    let mut before = 0;
    let mut warnings = recovery_notices(&engine, &files);
    let results = flip::batch::convert_cancellable(
        &engine,
        &files,
        to,
        preset,
        &|i, p| {
            if let Some(f) = p.fraction {
                fractions
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)[i] = f;
                app::wake();
            }
        },
        &|i, success| {
            fractions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)[i] =
                if success { 1.0 } else { 0.0 };
            app::wake();
        },
        &cancellation,
    );
    let removing = match preset {
        Preset::Strip => Some(&strip_outcome::INFO),
        Preset::Mute => Some(&strip_outcome::AUDIO),
        _ => None,
    };
    let mut outputs = Vec::new();
    let mut errors = Vec::new();
    // "More formats" and "Remove audio" outputs are new files beside the originals.
    let mut saved_beside = 0;
    let mut unchanged = 0;
    let mut rows = Vec::new();
    match results {
        Ok(results) => {
            for (index, result) in results.into_iter().enumerate() {
                let input = &files[index];
                let mut row_undo = None;
                match result {
                    Ok(c) if c.is_unchanged() => {
                        unchanged += 1;
                        rows.push(RowOutcome {
                            label: file_name(input),
                            detail: removing.unwrap_or(&strip_outcome::INFO).none.into(),
                            undo: None,
                            ok: false,
                            sizes: None,
                        });
                    }
                    Ok(c) => {
                        if undo_warning_allows_action(&c.result.warnings) {
                            match engine.can_undo(&c.result.output) {
                                Ok(true) => row_undo = Some(c.result.output.clone()),
                                Ok(false) => {
                                    warnings.push("Saved, but Undo isn't available".into())
                                }
                                Err(error) => {
                                    app::log(&format!("Checking Undo: {error:#}"));
                                    warnings.push("Saved, but Undo isn't available".into());
                                }
                            }
                        }
                        for warning in c.result.warnings {
                            app::log(&warning.message);
                            warnings.push(
                                match warning.kind {
                                    flip::undo::CommitWarningKind::JournalFinalization => {
                                        "Saved, but Undo isn't available"
                                    }
                                    flip::undo::CommitWarningKind::Pruning => {
                                        "Couldn't clean up earlier Undo data"
                                    }
                                }
                                .into(),
                            );
                        }
                        saved_beside += usize::from(c.plan.more || preset.saves_beside());
                        let after = std::fs::metadata(&c.result.output).map_or(0, |m| m.len());
                        before += sizes_before[index];
                        rows.push(RowOutcome {
                            label: arrow_label(input, &c.result.output),
                            detail: rename_note(input, &c.result.output, preset).unwrap_or_else(
                                || {
                                    if removing.is_some() {
                                        strip_outcome::removed_detail(sizes_before[index], after)
                                    } else {
                                        format!(
                                            "{} → {} ({})",
                                            size(sizes_before[index]),
                                            size(after),
                                            size_change(sizes_before[index], after)
                                        )
                                    }
                                },
                            ),
                            undo: row_undo,
                            ok: true,
                            sizes: Some((sizes_before[index], after)),
                        });
                        outputs.push(c.result.output);
                    }
                    Err(e) => {
                        let detail = if e.is::<flip::batch::Canceled>() {
                            "Canceled"
                        } else {
                            errors.push(short_reason(&e).to_owned());
                            short_reason(&e)
                        };
                        rows.push(RowOutcome {
                            label: file_name(input),
                            detail: detail.into(),
                            undo: None,
                            ok: false,
                            sizes: None,
                        });
                    }
                }
            }
        }
        Err(e) => errors.push(short_reason(&e).into()),
    }
    let after: u64 = outputs
        .iter()
        .filter_map(|p| std::fs::metadata(p).ok())
        .map(|m| m.len())
        .sum();
    let all_saved_beside =
        errors.is_empty() && !outputs.is_empty() && saved_beside == outputs.len();
    let saved_names = name(&outputs);
    let mut outcome = if let Some(words) = removing {
        strip_outcome::outcome(
            words,
            &files,
            outputs.len(),
            unchanged,
            errors,
            warnings,
            before.saturating_sub(after),
        )
    } else {
        convert_outcome(&files, &outputs, errors, warnings, before, after, &format)
    };
    if all_saved_beside {
        outcome.title = format!("Saved {saved_names}");
        if let Some(batch) = &mut outcome.batch {
            batch.title.clone_from(&outcome.title);
        }
    }
    outcome.rows = rows;
    outcome
}

/// Rewrites a finished conversion outcome after a Cancel click. Outcomes
/// without a conversion count (setup failures, Undo) are returned unchanged.
pub fn canceled_outcome(mut outcome: Outcome) -> Outcome {
    let Some((converted, total)) = outcome.converted else {
        return outcome;
    };
    let files = if total == 1 { "file" } else { "files" };
    outcome.title = format!("Converted {converted} of {total} {files}");
    // The batch keeps only its lead (no sizes), so a later single-row Undo says "Canceled" too.
    let lead = outcome
        .batch
        .as_ref()
        .map_or_else(|| outcome.line.clone(), |batch| batch.lead.clone());
    outcome.line = if outcome.sticky && !lead.is_empty() {
        format!("Canceled. {lead}")
    } else {
        "Canceled".into()
    };
    // The card stays while it holds something to act on or read: converted files to undo, or a warning. A cancel
    // that finished nothing and warns of nothing closes on the normal timer; it stayed up until clicked, with no
    // visible way to close it (chosen 2026-11-15).
    let sticky = outcome.sticky || converted > 0;
    if let Some(batch) = &mut outcome.batch {
        batch.title.clone_from(&outcome.title);
        batch.lead.clone_from(&outcome.line);
        batch.sizes = false;
        batch.sticky = sticky;
    }
    outcome.sticky = sticky;
    outcome
}
#[allow(clippy::too_many_arguments)]
fn convert_outcome(
    files: &[PathBuf],
    outputs: &[PathBuf],
    errors: Vec<String>,
    warnings: Vec<String>,
    before: u64,
    after: u64,
    format: &str,
) -> Outcome {
    let sticky = !errors.is_empty() || !warnings.is_empty();
    let title = if !errors.is_empty() {
        if outputs.is_empty() {
            format!("Couldn't convert {}", name(files))
        } else {
            format!("Converted {} of {} files", outputs.len(), files.len())
        }
    } else if files.len() == 1 {
        format!("Converted to {format}")
    } else {
        format!("Converted {} files to {format}", files.len())
    };
    // A batch with a converted file keeps its title and lead through single-row Undos. Warnings alone
    // replace the sizes, as they always have; failures lead the sizes with how many files failed.
    let batch = (!outputs.is_empty()).then(|| {
        let warning_line = status_line(warnings.iter().cloned());
        let (lead, sizes) = if !errors.is_empty() {
            let failed = failure_lead(&errors, files.len(), "couldn't convert");
            let lead = if warning_line.is_empty() {
                failed
            } else {
                format!("{failed} · {warning_line}")
            };
            (lead, true)
        } else {
            (warning_line.clone(), warning_line.is_empty())
        };
        Batch {
            title: title.clone(),
            lead,
            sizes,
            sticky,
        }
    });
    let line = match &batch {
        Some(batch) => batch_line(batch, Undone::default(), before, after),
        None => status_line(errors.into_iter().chain(warnings)),
    };
    Outcome {
        title,
        line,
        sticky,
        converted: Some((outputs.len(), files.len())),
        rows: Vec::new(),
        batch,
    }
}
/// How many of a batch's rows an Undo has put back, counted the way the rows read.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Undone {
    /// Rows reading "Restored": the original is back.
    pub restored: usize,
    /// Rows reading "Removed": a "More formats" output was deleted.
    pub removed: usize,
}

/// The subtitle of a batch with some files undone: the lead, "N restored", "N removed", then the sizes of
/// what is still converted ("1 restored · 1 removed · 258.6 KB → 151.0 KB (−42%)").
pub fn batch_line(batch: &Batch, undone: Undone, before: u64, after: u64) -> String {
    let restored_part = (undone.restored > 0).then(|| format!("{} restored", undone.restored));
    let removed_part = (undone.removed > 0).then(|| format!("{} removed", undone.removed));
    let sizes_part = batch.sizes.then(|| {
        format!(
            "{} → {} ({})",
            size(before),
            size(after),
            size_change(before, after)
        )
    });
    let parts: Vec<String> = [
        (!batch.lead.is_empty()).then(|| batch.lead.clone()),
        restored_part,
        removed_part,
        sizes_part,
    ]
    .into_iter()
    .flatten()
    .collect();
    parts.join(" · ")
}
/// "−66%" or "+12%": the honest sign of how a size changed.
fn size_change(before: u64, after: u64) -> String {
    let percent = if before == 0 {
        0.0
    } else {
        (after as f64 / before as f64 - 1.0) * 100.0
    };
    if percent < 0.0 {
        format!("−{:.0}%", -percent)
    } else {
        format!("+{percent:.0}%")
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn canceled_batch_keeps_finished_outputs_and_reports_the_count() {
        let outcome = canceled_outcome(Outcome {
            title: String::new(),
            line: String::new(),
            sticky: false,
            converted: Some((2, 5)),
            rows: Vec::new(),
            batch: None,
        });
        assert_eq!(outcome.title, "Converted 2 of 5 files");
        assert_eq!(outcome.line, "Canceled");
        assert!(outcome.sticky);
    }

    #[test]
    fn cancellation_does_not_hide_recovery_or_conversion_warnings() {
        let outcome = canceled_outcome(Outcome {
            title: String::new(),
            line: "Saved, but Undo isn't available".into(),
            sticky: true,
            converted: Some((0, 1)),
            rows: Vec::new(),
            batch: None,
        });
        assert_eq!(outcome.title, "Converted 0 of 1 file");
        assert_eq!(outcome.line, "Canceled. Saved, but Undo isn't available");
        assert!(outcome.sticky, "a warning keeps the card up");
    }

    #[test]
    fn a_cancel_that_finished_nothing_and_warns_of_nothing_closes_on_the_timer() {
        let outcome = canceled_outcome(Outcome {
            title: String::new(),
            line: String::new(),
            sticky: false,
            converted: Some((0, 1)),
            rows: Vec::new(),
            batch: None,
        });
        assert_eq!(outcome.title, "Converted 0 of 1 file");
        assert_eq!(outcome.line, "Canceled");
        assert!(!outcome.sticky);
    }

    #[test]
    fn cancellation_after_the_last_commit_reports_all_completed_files() {
        let files = vec![PathBuf::from("one.txt"), PathBuf::from("two.txt")];
        let outputs = vec![PathBuf::from("one.md"), PathBuf::from("two.md")];
        let result = convert_outcome(&files, &outputs, Vec::new(), Vec::new(), 20, 20, "MD");
        let result = canceled_outcome(result);
        assert_eq!(result.title, "Converted 2 of 2 files");
        assert_eq!(result.line, "Canceled");
        assert!(result.sticky);
    }
    #[test]
    fn a_partial_batch_reports_the_failure_count_and_only_what_converted() {
        let files = vec![PathBuf::from("a.png"), PathBuf::from("bad.png")];
        let outputs = vec![PathBuf::from("a.webp")];
        let errors = vec!["Couldn't finish this file".to_owned()];
        let (before, after) = (129_200, 75_500);
        let result = convert_outcome(&files, &outputs, errors, Vec::new(), before, after, "WEBP");
        assert_eq!(result.title, "Converted 1 of 2 files");
        assert_eq!(
            result.line,
            "1 couldn't convert · 129.2 KB → 75.5 KB (−42%)"
        );
        assert!(result.sticky);
        // Nothing converted: the failure card names the reason, as before.
        let files = vec![PathBuf::from("bad.png")];
        let errors = vec!["Couldn't finish this file".to_owned()];
        let result = convert_outcome(&files, &[], errors, Vec::new(), 0, 0, "WEBP");
        assert_eq!(result.title, "Couldn't convert bad.png");
        assert_eq!(result.line, "Couldn't finish this file");
    }

    #[test]
    fn a_batch_without_rows_names_the_first_failure_reason() {
        let reason = "Couldn't finish this file";
        let errors = vec![reason.to_owned(), reason.to_owned(), "Other".to_owned()];
        let many: Vec<PathBuf> = (0..8).map(|i| PathBuf::from(format!("{i}.png"))).collect();
        let outputs = vec![PathBuf::from("0.webp")];
        let result = convert_outcome(
            &many,
            &outputs,
            errors.clone(),
            Vec::new(),
            2000,
            1000,
            "WEBP",
        );
        assert!(
            result
                .line
                .starts_with("3 couldn't convert: Couldn't finish this file · ")
        );
        // Rows are shown for two to five files, so those keep the bare count.
        let few = &many[..4];
        let result = convert_outcome(few, &outputs, errors, Vec::new(), 2000, 1000, "WEBP");
        assert!(result.line.starts_with("3 couldn't convert · "));
    }

    #[test]
    fn a_clean_batch_line_is_just_the_sizes() {
        let files = vec![PathBuf::from("a.png"), PathBuf::from("b.png")];
        let outputs = vec![PathBuf::from("a.webp"), PathBuf::from("b.webp")];
        let result = convert_outcome(&files, &outputs, Vec::new(), Vec::new(), 2000, 1000, "WEBP");
        assert_eq!(result.title, "Converted 2 files to WEBP");
        assert_eq!(result.line, "2.0 KB → 1.0 KB (−50%)");
    }

    #[test]
    fn commit_warning_json_stays_a_message() {
        let warning = flip::undo::CommitWarning {
            kind: flip::undo::CommitWarningKind::Pruning,
            message: "Reworded pruning warning".into(),
        };
        assert_eq!(
            serde_json::to_value(&warning).unwrap(),
            "Reworded pruning warning"
        );
        assert!(undo_warning_allows_action(&[warning]));
    }

    #[test]
    fn successful_restore_with_cleanup_warning_keeps_its_title_and_stays_visible() {
        for files in [vec!["a.txt".into()], vec!["a.txt".into(), "b.txt".into()]] {
            let warning = "Warning: a.txt: restored successfully, but undo cleanup failed: denied";
            let outcome = restore_outcome(&files, &files, Vec::new(), vec![warning.into()], 0);
            assert!(outcome.sticky); // cleanup warnings remain visible
            assert!(outcome.title.starts_with("Restored "));
            assert_eq!(outcome.line, warning);
        }
    }

    #[test]
    fn partial_restore_reports_successes_failures_and_skips() {
        let files = vec!["a.txt".into(), "b.txt".into(), "c.txt".into()];
        let outcome = restore_outcome(&files, &files[..1], vec!["b.txt".into()], Vec::new(), 1);
        assert_eq!(outcome.title, "Restored 1 of 3 files");
        assert!(outcome.sticky);
        assert!(outcome.line.contains("b.txt"));
        assert!(outcome.line.contains("1 skipped"));
        let outcome = restore_outcome(&files, &files, Vec::new(), Vec::new(), 0);
        assert_eq!(outcome.title, "Restored 3 files");
        assert!(!outcome.sticky);
    }

    #[test]
    fn issues_fit_the_status_line_and_prune_warnings_keep_undo() {
        assert_eq!(
            status_line(["Couldn't access this file".to_owned()]),
            "Couldn't access this file"
        );
        assert_eq!(
            status_line([
                "a".to_owned(),
                "b".to_owned(),
                "a".to_owned(),
                "c".to_owned()
            ]),
            "a, and 2 other issues"
        );
        assert!(undo_warning_allows_action(&[]));
        assert!(undo_warning_allows_action(&[flip::undo::CommitWarning {
            kind: flip::undo::CommitWarningKind::Pruning,
            message: "Reworded pruning warning".into(),
        }]));
        assert!(!undo_warning_allows_action(&[flip::undo::CommitWarning {
            kind: flip::undo::CommitWarningKind::JournalFinalization,
            message: "Reworded finalization warning".into(),
        }]));
    }

    #[test]
    fn rows_name_the_output_and_note_a_numbered_rename() {
        let (input, output) = (Path::new(r"C:\x\a.png"), Path::new(r"C:\x\a.webp"));
        assert_eq!(arrow_label(input, output), "a.png → a.webp");
        assert_eq!(rename_note(input, output, Preset::Normal), None);
        // The numbered output says which name was taken.
        let numbered = Path::new(r"C:\x\a (2).webp");
        assert_eq!(arrow_label(input, numbered), "a.png → a (2).webp");
        assert_eq!(
            rename_note(input, numbered, Preset::Normal).as_deref(),
            Some("renamed: a.webp existed")
        );
        // "Remove audio" has a name of its own, which is not a rename until it is numbered.
        let (video, silent) = (
            Path::new(r"C:\x\a.mp4"),
            Path::new(r"C:\x\a (no audio).mp4"),
        );
        assert_eq!(rename_note(video, silent, Preset::Mute), None);
        let numbered = Path::new(r"C:\x\a (no audio) (2).mp4");
        assert_eq!(
            rename_note(video, numbered, Preset::Mute).as_deref(),
            Some("renamed: a (no audio).mp4 existed")
        );
        // Smaller keeps the file's own name, so there is nothing to say or to arrow.
        let same = Path::new(r"C:\x\Photo.JPG");
        assert_eq!(arrow_label(same, same), "Photo.JPG");
        assert_eq!(rename_note(same, same, Preset::Smaller), None);
        // The name a row shows before its output exists.
        assert_eq!(planned_label(input, Some(Format::Webp)), "a.png → a.webp");
        assert_eq!(planned_label(input, None), "a.png");
    }
    #[test]
    fn size_change_keeps_its_honest_sign() {
        assert_eq!(size_change(1000, 340), "−66%");
        assert_eq!(size_change(1000, 1120), "+12%");
        assert_eq!(size_change(0, 10), "+0%");
    }
    #[test]
    fn displayed_sizes_use_decimal_units_and_one_decimal() {
        assert_eq!(size(0), "0.0 KB");
        assert_eq!(size(3_200_000), "3.2 MB");
        assert_eq!(size(1_100_000_000), "1.1 GB");
    }
    #[test]
    fn worker_panic_becomes_failure_outcome() {
        let outcome = guarded("Couldn't convert a.png".into(), || panic!("boom"));
        assert!(outcome.sticky);
        assert_eq!(outcome.title, "Couldn't convert a.png");
        assert_eq!(outcome.line, PANIC_LINE);
    }
    #[test]
    fn warning_only_conversion_keeps_its_success_title_and_stays_visible() {
        let files = vec!["a.webp".into()];
        let outputs = vec!["a.png".into()];
        let warning = "Undo pruning needs attention";
        let outcome = convert_outcome(
            &files,
            &outputs,
            Vec::new(),
            vec![warning.into()],
            0,
            0,
            "PNG",
        );
        assert!(outcome.sticky); // warning retains the successful conversion title
        assert_eq!(outcome.title, "Converted to PNG");
        assert!(outcome.line.contains(warning));
    }
    #[test]
    fn conversion_error_is_a_failure() {
        let files = vec!["a.webp".into()];
        let outcome = convert_outcome(
            &files,
            &[],
            vec!["access denied".into()],
            Vec::new(),
            0,
            0,
            "PNG",
        );
        assert!(outcome.sticky);
        assert_eq!(outcome.title, "Couldn't convert a.webp");
        assert_eq!(outcome.line, "access denied");
    }
    #[test]
    fn complete_batch_failure_uses_failure_title_and_deduplicates_reasons() {
        let files = vec!["a.webp".into(), "b.webp".into()];
        let outcome = convert_outcome(
            &files,
            &[],
            vec!["Couldn't access this file".into(); 2],
            Vec::new(),
            0,
            0,
            "PNG",
        );
        assert_eq!(outcome.title, "Couldn't convert 2 files");
        assert_eq!(outcome.line, "Couldn't access this file");
    }
    #[test]
    fn typed_native_reason_survives_context_without_leaking_paths_or_codes() {
        let error = anyhow::Error::new(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
            .context(r"opening C:\private\photo.png (0x80070005)");
        assert_eq!(short_reason(&error), "Couldn't access this file");
        assert_eq!(
            short_reason(&anyhow::anyhow!("unsupported EXIF block")),
            "Couldn't keep all of this file's metadata"
        );
        assert_eq!(
            short_reason(&anyhow::anyhow!("unknown internal code 12345")),
            "Couldn't finish this file"
        );
    }
    #[test]
    fn more_formats_refusals_have_short_reasons() {
        for (message, reason) in [
            (
                flip::media::MULTIPLE_AUDIO_TRACKS,
                "Couldn't convert: more than one audio track",
            ),
            (
                flip::media::NO_AUDIO_TRACK,
                "Couldn't convert: no audio track",
            ),
        ] {
            assert_eq!(short_reason(&anyhow::anyhow!("{message}")), reason);
        }
    }
    #[test]
    fn saved_file_without_undo_is_a_sticky_success_with_a_reason() {
        let files = vec!["a.webp".into()];
        let output = vec!["a.png".into()];
        let outcome = convert_outcome(
            &files,
            &output,
            Vec::new(),
            vec!["Saved, but Undo isn't available".into()],
            100,
            80,
            "PNG",
        );
        assert_eq!(outcome.title, "Converted to PNG");
        assert_eq!(outcome.line, "Saved, but Undo isn't available");
        assert!(outcome.sticky);
    }
    #[test]
    fn recovery_notice_is_available_before_a_new_conversion() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("a.txt");
        std::fs::write(&input, "hello").unwrap();
        let root = dir.path().join("undo");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("bad.json"), "broken").unwrap();
        let engine = Engine {
            store: flip::undo::StoreOptions {
                root: Some(root),
                ..Default::default()
            },
        };
        assert!(!recovery_notices(&engine, &[input]).is_empty());
    }
}
