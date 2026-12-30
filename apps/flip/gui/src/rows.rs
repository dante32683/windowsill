//! The card's per-file state across a conversion and any Undos after it, and the `View` it turns into.
//! No window code: the rules for what each row and button shows are unit-tested here.

use crate::outcome::{Batch, Outcome, REMOVED_DETAIL, RowOutcome, Undone, batch_line};
use crate::view::{self, Progress, RowDetail, RowView, UndoButton, View};
use std::path::PathBuf;

/// Whether a row's Undo can still be used.
#[derive(Clone, Debug, PartialEq)]
pub enum Undo {
    /// The file failed or has no journal: no button.
    Never,
    /// Undo restores this output.
    Ready(PathBuf),
    /// Already restored: the button stays, dimmed, so the row keeps its size.
    Done,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub label: String,
    /// The second line once the row is settled; empty before.
    pub detail: String,
    pub undo: Undo,
    /// Input and output size in bytes while the file is converted; none if it failed or never converted.
    pub sizes: Option<(u64, u64)>,
}

/// What the worker is doing right now.
#[derive(Clone, Debug, PartialEq)]
pub enum Work {
    Idle,
    /// Converting every file.
    Converting,
    /// Restoring the rows at these indexes; each has a fraction at its position here.
    Restoring(Vec<usize>),
}

/// Everything the card is showing, between a job's start and the card leaving.
pub struct State {
    pub title: String,
    pub line: String,
    pub sticky: bool,
    pub work: Work,
    /// Whether this card ever offers Undo: a conversion card does, a standalone restore card never.
    pub offers_undo: bool,
    /// The header button while converting: Cancel, then Canceling after a click.
    pub cancel: UndoButton,
    pub rows: Vec<Row>,
    /// The finished conversion's own title and subtitle rules, once it has finished.
    pub batch: Option<Batch>,
    /// Every file of the last finished job was converted (or restored), so the track may finish full.
    pub complete: bool,
}

impl State {
    /// Rows that Undo can restore now, as (row index, output path).
    pub fn restorable(&self) -> Vec<(usize, PathBuf)> {
        self.rows
            .iter()
            .enumerate()
            .filter_map(|(i, row)| match &row.undo {
                Undo::Ready(path) => Some((i, path.clone())),
                _ => None,
            })
            .collect()
    }

    /// Takes in a finished conversion: its title, line, and each file's result.
    pub fn finish_conversion(&mut self, outcome: Outcome) {
        self.work = Work::Idle;
        self.complete = all_done(&outcome);
        self.title = outcome.title;
        self.line = outcome.line;
        self.sticky = outcome.sticky;
        self.batch = outcome.batch;
        if outcome.rows.len() == self.rows.len() {
            for (row, result) in self.rows.iter_mut().zip(outcome.rows) {
                row.label = result.label;
                row.detail = result.detail;
                row.undo = result.undo.map_or(Undo::Never, Undo::Ready);
                row.sizes = result.sizes;
            }
        }
    }

    /// Takes in a finished restore of the rows it was started for (`Work::Restoring`).
    pub fn finish_restore(&mut self, outcome: Outcome) {
        let Work::Restoring(targets) = std::mem::replace(&mut self.work, Work::Idle) else {
            return;
        };
        self.complete = all_done(&outcome);
        for (&index, result) in targets.iter().zip(outcome.rows) {
            self.apply_restored(index, result);
        }
        // A clean Undo of some rows leaves the batch's own header while a file is still converted; a
        // failed Undo, or the last file restored, says what the Undo did.
        match (self.batch.clone(), outcome.sticky) {
            (Some(batch), false) if self.still_converted().next().is_some() => {
                let (before, after) = self
                    .still_converted()
                    .fold((0, 0), |(b, a), (before, after)| (b + before, a + after));
                self.line = batch_line(&batch, self.undone(), before, after);
                self.title = batch.title;
                self.sticky = batch.sticky;
            }
            _ => {
                self.title = outcome.title;
                self.line = outcome.line;
                self.sticky = outcome.sticky;
            }
        }
    }

    /// The undone rows, counted by the status each row shows ("Restored" or "Removed").
    fn undone(&self) -> Undone {
        let mut undone = Undone::default();
        for row in self.rows.iter().filter(|r| r.undo == Undo::Done) {
            if row.detail == REMOVED_DETAIL {
                undone.removed += 1;
            } else {
                undone.restored += 1;
            }
        }
        undone
    }

    /// The sizes (input, output) of each file that is converted and not restored.
    fn still_converted(&self) -> impl Iterator<Item = (u64, u64)> + '_ {
        self.rows
            .iter()
            .filter(|row| row.undo != Undo::Done)
            .filter_map(|row| row.sizes)
    }

    fn apply_restored(&mut self, index: usize, result: RowOutcome) {
        let row = &mut self.rows[index];
        row.label = result.label;
        row.detail = result.detail;
        // A failed Undo leaves the row undoable so it can be tried again.
        if result.ok {
            row.undo = Undo::Done;
        }
    }

    /// The header button: Cancel while converting, disabled while restoring, and otherwise Undo when
    /// any row can be restored.
    fn action(&self) -> UndoButton {
        if !self.offers_undo {
            return UndoButton::Absent;
        }
        match self.work {
            Work::Converting => self.cancel,
            Work::Restoring(_) => UndoButton::Disabled,
            Work::Idle if self.restorable().is_empty() => UndoButton::Disabled,
            Work::Idle => UndoButton::Ready,
        }
    }

    fn row_view(&self, index: usize, fractions: &[f64]) -> RowView {
        let row = &self.rows[index];
        let working = match &self.work {
            Work::Idle => None,
            Work::Converting => Some(fractions.get(index).copied()),
            Work::Restoring(targets) => targets
                .iter()
                .position(|t| *t == index)
                .map(|at| fractions.get(at).copied()),
        };
        // Only a measured fraction between nothing and done is progress; the rest wait or have finished.
        let detail = match working {
            Some(Some(f)) if f > 0.0 && f < 1.0 => RowDetail::Progress(f),
            Some(_) => RowDetail::Blank,
            None => RowDetail::Text(row.detail.clone()),
        };
        let undo = match (&row.undo, self.work == Work::Idle) {
            // A card that never offers Undo (a standalone restore) shows no row buttons either.
            _ if !self.offers_undo => UndoButton::Absent,
            (Undo::Never, false) | (Undo::Done, _) => UndoButton::Disabled,
            (Undo::Never, true) => UndoButton::Absent,
            (Undo::Ready(_), true) => UndoButton::Ready,
            (Undo::Ready(_), false) => UndoButton::Disabled,
        };
        RowView {
            name: row.label.clone(),
            detail,
            undo,
            label: view::Label::Undo,
        }
    }

    /// The card's next view. `fractions` are the running job's per-file fractions (one per file while
    /// converting, one per restored row while restoring).
    pub fn view(&self, fractions: &[f64]) -> View {
        let running = self.work != Work::Idle;
        let progress = if !running && self.complete {
            Progress::Complete
        } else if !running {
            Progress::None
        } else {
            measured_fraction(fractions).map_or(Progress::Indeterminate, Progress::Measured)
        };
        let show_rows = (view::MIN_ROW_FILES..=view::MAX_ROWS).contains(&self.rows.len());
        View {
            title: self.title.clone(),
            line: self.line.clone(),
            progress,
            busy: running,
            sticky: self.sticky && !running,
            action: self.action(),
            rows: if show_rows {
                (0..self.rows.len())
                    .map(|i| self.row_view(i, fractions))
                    .collect()
            } else {
                Vec::new()
            },
        }
    }
}

/// Whether every file was converted (or restored). An outcome without rows is a job that couldn't run.
fn all_done(outcome: &Outcome) -> bool {
    !outcome.rows.is_empty() && outcome.rows.iter().all(|row| row.ok)
}

/// The mean of the per-file fractions, or none while nothing has reported yet (so the bar stays indeterminate).
pub fn measured_fraction(fractions: &[f64]) -> Option<f64> {
    if fractions.iter().all(|fraction| *fraction == 0.0) {
        None
    } else {
        Some(fractions.iter().sum::<f64>() / fractions.len() as f64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every converted test row went from 1000 to 600 bytes.
    const SIZE_BEFORE: u64 = 1000;
    const SIZE_AFTER: u64 = 600;
    fn row(label: &str, undo: Undo) -> Row {
        Row {
            label: label.into(),
            detail: String::new(),
            undo,
            sizes: None,
        }
    }
    fn state(n: usize, work: Work) -> State {
        State {
            title: "Converting".into(),
            line: String::new(),
            sticky: false,
            work,
            offers_undo: true,
            cancel: UndoButton::Cancel,
            rows: (0..n)
                .map(|i| row(&format!("{i}.png → {i}.webp"), Undo::Never))
                .collect(),
            batch: None,
            complete: false,
        }
    }
    fn outcome_row(label: &str, ok: bool, undo: Option<&str>) -> RowOutcome {
        RowOutcome {
            label: label.into(),
            detail: if ok {
                "done"
            } else {
                "Couldn't access this file"
            }
            .into(),
            undo: undo.map(PathBuf::from),
            ok,
            sizes: ok.then_some((SIZE_BEFORE, SIZE_AFTER)),
        }
    }
    fn outcome(rows: Vec<RowOutcome>, title: &str, sticky: bool) -> Outcome {
        Outcome {
            title: title.into(),
            line: String::new(),
            sticky,
            converted: None,
            rows,
            batch: None,
        }
    }

    #[test]
    fn progress_is_indeterminate_until_measured() {
        const HALF_COMPLETE: f64 = 0.5;
        assert_eq!(measured_fraction(&[0.0, 0.0]), None);
        assert_eq!(measured_fraction(&[1.0, 0.0]), Some(HALF_COMPLETE));
        let s = state(2, Work::Converting);
        assert_eq!(s.view(&[0.0; 2]).progress, Progress::Indeterminate);
        assert_eq!(s.view(&[0.5, 0.0]).progress, Progress::Measured(0.25));
        assert!(s.view(&[0.0; 2]).busy);
    }

    #[test]
    fn rows_exist_for_two_to_five_files_only() {
        for (n, rows) in [(1, 0), (2, 2), (5, 5), (6, 0), (40, 0)] {
            let v = state(n, Work::Idle).view(&[]);
            assert_eq!(v.rows.len(), rows, "{n} files");
        }
    }

    #[test]
    fn converting_rows_show_only_measured_progress_and_hold_their_button_slot() {
        let s = state(3, Work::Converting);
        let v = s.view(&[0.0, 0.4, 1.0]);
        assert_eq!(v.action, UndoButton::Cancel);
        assert_eq!(v.rows[0].detail, RowDetail::Blank);
        assert_eq!(v.rows[1].detail, RowDetail::Progress(0.4));
        assert_eq!(v.rows[2].detail, RowDetail::Blank);
        assert!(v.rows.iter().all(|r| r.undo == UndoButton::Disabled));
    }

    #[test]
    fn a_finished_conversion_offers_undo_per_file_and_for_all() {
        let mut s = state(3, Work::Converting);
        s.finish_conversion(outcome(
            vec![
                outcome_row("0.png → 0.webp", true, Some("0.webp")),
                outcome_row("1.png", false, None),
                outcome_row("2.png → 2.webp", true, Some("2.webp")),
            ],
            "Converted 2 of 3 files",
            true,
        ));
        let v = s.view(&[]);
        assert!(!v.busy && v.sticky, "a failure stays until dismissed");
        assert_eq!(v.progress, Progress::None);
        assert_eq!(v.action, UndoButton::Ready);
        let undo: Vec<_> = v.rows.iter().map(|r| r.undo).collect();
        assert_eq!(
            undo,
            [UndoButton::Ready, UndoButton::Absent, UndoButton::Ready]
        );
        assert_eq!(
            v.rows[1].detail,
            RowDetail::Text("Couldn't access this file".into())
        );
        assert_eq!(s.restorable().len(), 2);
    }

    #[test]
    fn only_a_job_that_did_every_file_finishes_its_track_full() {
        let finish = |oks: &[bool]| {
            let mut s = state(oks.len().max(1), Work::Converting);
            let rows = oks
                .iter()
                .map(|ok| outcome_row("a", *ok, ok.then_some("a.webp")));
            s.finish_conversion(outcome(rows.collect(), "Converted", false));
            s
        };
        assert_eq!(finish(&[true]).view(&[]).progress, Progress::Complete);
        assert_eq!(finish(&[true, false]).view(&[]).progress, Progress::None);
        assert_eq!(finish(&[false]).view(&[]).progress, Progress::None);
        assert_eq!(finish(&[]).view(&[]).progress, Progress::None);
        // An Undo is a job of its own.
        let mut s = finish(&[true]);
        s.work = Work::Restoring(vec![0]);
        assert_eq!(s.view(&[0.0]).progress, Progress::Indeterminate);
        s.finish_restore(outcome(
            vec![outcome_row("a", false, None)],
            "Couldn't restore a",
            true,
        ));
        assert_eq!(s.view(&[]).progress, Progress::None);
    }

    #[test]
    fn undoing_one_row_leaves_the_others_undoable() {
        let mut s = state(3, Work::Converting);
        s.finish_conversion(outcome(
            (0..3)
                .map(|i| outcome_row(&format!("{i}"), true, Some(&format!("{i}.webp"))))
                .collect(),
            "Converted 3 files",
            false,
        ));
        s.work = Work::Restoring(vec![1]);
        let v = s.view(&[0.5]);
        assert!(v.busy && v.action == UndoButton::Disabled);
        assert_eq!(v.rows[1].detail, RowDetail::Progress(0.5));
        assert!(matches!(v.rows[0].detail, RowDetail::Text(_)));
        assert!(v.rows.iter().all(|r| r.undo == UndoButton::Disabled));
        s.finish_restore(outcome(
            vec![outcome_row("1.webp → 1.png", true, None)],
            "Restored 1.png",
            false,
        ));
        let v = s.view(&[]);
        assert_eq!(v.title, "Restored 1.png");
        assert!(!v.sticky, "a success uses the normal timer");
        assert_eq!(v.action, UndoButton::Ready, "Undo all still has two files");
        assert_eq!(v.rows[1].undo, UndoButton::Disabled);
        assert_eq!(v.rows[0].undo, UndoButton::Ready);
        assert_eq!(
            s.restorable().iter().map(|(i, _)| *i).collect::<Vec<_>>(),
            [0, 2]
        );
    }

    fn batch(title: &str, lead: &str, sticky: bool) -> Batch {
        Batch {
            title: title.into(),
            lead: lead.into(),
            sizes: lead.is_empty() || lead.contains("couldn't"),
            sticky,
        }
    }
    fn finished_batch(rows: Vec<RowOutcome>, batch: Batch) -> State {
        let mut s = state(rows.len(), Work::Converting);
        let mut done = outcome(rows, &batch.title, batch.sticky);
        done.batch = Some(batch);
        s.finish_conversion(done);
        s
    }
    fn undo_rows(s: &mut State, rows: &[usize], restored: Vec<RowOutcome>) {
        s.work = Work::Restoring(rows.to_vec());
        s.finish_restore(outcome(restored, "Restored x", false));
    }

    #[test]
    fn undoing_one_row_keeps_the_batch_title_and_counts_it_in_the_subtitle() {
        let rows = (0..3)
            .map(|i| outcome_row(&format!("{i}"), true, Some(&format!("{i}.webp"))))
            .collect();
        let mut s = finished_batch(rows, batch("Converted 3 files to WEBP", "", false));
        undo_rows(&mut s, &[1], vec![outcome_row("1", true, None)]);
        assert_eq!(s.title, "Converted 3 files to WEBP");
        assert_eq!(s.line, "1 restored · 2.0 KB → 1.2 KB (−40%)");
        assert_eq!(s.rows[1].undo, Undo::Done);
        // The undone row keeps its own status; the last file restored gets the all-restored header.
        undo_rows(&mut s, &[0], vec![outcome_row("0", true, None)]);
        assert_eq!(s.line, "2 restored · 1.0 KB → 0.6 KB (−40%)");
        undo_rows(&mut s, &[2], vec![outcome_row("2", true, None)]);
        assert_eq!(s.title, "Restored x");
    }

    #[test]
    fn the_subtitle_counts_removed_rows_apart_from_restored_ones() {
        let rows = (0..3)
            .map(|i| outcome_row(&format!("{i}"), true, Some(&format!("{i}.mp3"))))
            .collect();
        let mut s = finished_batch(rows, batch("Converted 3 files to MP3", "", false));
        let mut removed = outcome_row("0.mp3", true, None);
        removed.detail = REMOVED_DETAIL.into();
        undo_rows(&mut s, &[0], vec![removed]);
        assert_eq!(s.line, "1 removed · 2.0 KB → 1.2 KB (−40%)");
        let mut restored = outcome_row("1", true, None);
        restored.detail = crate::outcome::RESTORED_DETAIL.into();
        undo_rows(&mut s, &[1], vec![restored]);
        assert_eq!(s.line, "1 restored · 1 removed · 1.0 KB → 0.6 KB (−40%)");
    }

    #[test]
    fn undoing_a_file_of_a_partial_batch_keeps_its_failure_count() {
        let rows = vec![
            outcome_row("0", true, Some("0.webp")),
            outcome_row("1", false, None),
            outcome_row("2", true, Some("2.webp")),
        ];
        let mut s = finished_batch(
            rows,
            batch("Converted 2 of 3 files", "1 couldn't convert", true),
        );
        undo_rows(&mut s, &[0], vec![outcome_row("0", true, None)]);
        assert_eq!(s.title, "Converted 2 of 3 files");
        assert_eq!(
            s.line,
            "1 couldn't convert · 1 restored · 1.0 KB → 0.6 KB (−40%)"
        );
        assert!(s.sticky, "the failure still stays until dismissed");
    }

    #[test]
    fn undo_all_and_a_failed_undo_use_the_undos_own_header() {
        let rows = (0..2)
            .map(|i| outcome_row(&format!("{i}"), true, Some(&format!("{i}.webp"))))
            .collect();
        let mut s = finished_batch(rows, batch("Converted 2 files to WEBP", "", false));
        s.work = Work::Restoring(vec![0, 1]);
        s.finish_restore(outcome(
            vec![outcome_row("0", true, None), outcome_row("1", true, None)],
            "Restored 2 files",
            false,
        ));
        assert_eq!(s.title, "Restored 2 files");
        let rows = (0..2)
            .map(|i| outcome_row(&format!("{i}"), true, Some(&format!("{i}.webp"))))
            .collect();
        let mut s = finished_batch(rows, batch("Converted 2 files to WEBP", "", false));
        s.work = Work::Restoring(vec![0]);
        s.finish_restore(outcome(
            vec![outcome_row("0", false, None)],
            "Couldn't restore 0.webp",
            true,
        ));
        assert_eq!(s.title, "Couldn't restore 0.webp");
        assert!(s.sticky);
    }

    #[test]
    fn a_failed_restore_stays_undoable_and_sticks() {
        let mut s = state(2, Work::Converting);
        s.finish_conversion(outcome(
            vec![
                outcome_row("a", true, Some("a.webp")),
                outcome_row("b", true, Some("b.webp")),
            ],
            "Converted 2 files",
            false,
        ));
        s.work = Work::Restoring(vec![0, 1]);
        s.finish_restore(outcome(
            vec![outcome_row("a", true, None), outcome_row("b", false, None)],
            "Restored 1 of 2 files",
            true,
        ));
        let v = s.view(&[]);
        assert!(v.sticky);
        assert_eq!(v.rows[0].undo, UndoButton::Disabled);
        assert_eq!(v.rows[1].undo, UndoButton::Ready);
        assert_eq!(v.action, UndoButton::Ready);
    }

    #[test]
    fn a_standalone_restore_card_never_offers_undo() {
        let mut s = state(2, Work::Restoring(vec![0, 1]));
        s.offers_undo = false;
        let v = s.view(&[0.0; 2]);
        assert_eq!(v.action, UndoButton::Absent);
        assert!(v.rows.iter().all(|r| r.undo == UndoButton::Absent));
    }

    #[test]
    fn nothing_to_undo_keeps_a_disabled_slot() {
        let s = state(1, Work::Idle);
        assert_eq!(s.view(&[]).action, UndoButton::Disabled);
    }
}
