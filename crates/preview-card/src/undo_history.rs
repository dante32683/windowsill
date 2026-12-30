//! The undo history row Peep, Scout, and Stash show in their About group: "Undo history: 12 files, 3.4 MB" and a
//! Clear action. The card's Rotate, Markup, and Convert, and Flip's own conversions, keep each replaced original in
//! Flip's undo store (`flip::undo`); this is the one place that shows and empties it, so the apps share the row
//! (`docs/actions.md`, Undo history). `sill::about::Row` carries it to the host's menu without `sill` knowing Flip.
//! The hosts also keep the stores expiring (`keep_expiring`), so a Black out's unredacted original goes after its
//! day even when nothing else opens the store.

use flip::undo::{self, StoreOptions};
use sill::about::Row;
use std::{sync::mpsc, time::Duration};

const ITEM: &str = "Clear undo history\u{2026}";
/// What the line says when the stores didn't answer within `READ_BOUND`.
const BUSY: &str = "Undo history: busy";
/// How long a menu waits for the stores' totals before it opens without them. Reading takes each volume's store
/// lock, which a conversion in another process can hold for its whole save, and reads every record.
const READ_BOUND: Duration = Duration::from_millis(250);
/// How often `keep_expiring` drops the records past their retention. A Black out's original is kept a day
/// (`flip::undo::REDACTION_RETENTION`), so it goes within an hour of that.
const EXPIRY_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// The row for a menu about to open: the line is read now, from every volume's store, on a worker the menu waits
/// for at most `READ_BOUND`, and the action empties them. The item is enabled only when the read found files to
/// clear, as Flip's About card grays its Clear. `log` receives a failed read's details, which the host writes to its
/// own log; a failed clear's details come back from `Row::ask_and_run` for the host to log, beside `undo::CLEAR_FAILED`
/// for it to show.
pub fn row(log: impl Fn(&str) + 'static) -> Row {
    let options = StoreOptions::default();
    let (tx, rx) = mpsc::channel();
    let read = options.clone();
    std::thread::spawn(move || {
        let _ = tx.send(undo::totals(&read));
    });
    let (line, enabled) = match rx.recv_timeout(READ_BOUND) {
        Ok(Ok(totals)) => (totals.line(), totals.clearable()),
        Ok(Err(error)) => {
            log(&format!("undo history: {error:#}"));
            (undo::UNREADABLE_LINE.to_owned(), false)
        }
        Err(_) => {
            log(&format!("undo history: no totals within {} ms (a store is busy)", READ_BOUND.as_millis()));
            (BUSY.to_owned(), false)
        }
    };
    Row {
        line,
        item: ITEM,
        enabled,
        question: undo::CLEAR_QUESTION.to_owned(),
        failed: undo::CLEAR_FAILED,
        action: Box::new(move || undo::clear_all(&options).map(|_| ()).map_err(|error| format!("{error:#}"))),
    }
}

/// Starts a worker that drops the undo records past their retention now and every `EXPIRY_INTERVAL`, for the
/// process's life. The hosts call it once at start; `log` gets a failed pass's text.
pub fn keep_expiring(log: fn(&str)) {
    let started = std::thread::Builder::new().name("undo-expiry".into()).spawn(move || {
        loop {
            if let Err(error) = undo::expire_all(&StoreOptions::default()) {
                log(&format!("undo history: expiring: {error:#}"));
            }
            std::thread::sleep(EXPIRY_INTERVAL);
        }
    });
    if let Err(error) = started {
        log(&format!("undo history: couldn't start expiring: {error}"));
    }
}
