//! Warming a file's syntax up off the UI thread, before the text viewer's first colored frame.

use super::{HL_MAX_LINE_BYTES, Hint, Lines, Syntaxes, load_syntaxes, pick_syntax};
use std::sync::{Arc, mpsc};
use syntect::parsing::ParseState;

/// How many of a file's first lines the loading thread parses to warm its syntax up: about the first screens,
/// where the first frames' rows are. Markdown warms up to this many lines of each code language.
pub(crate) const WARM_LINES: usize = 200;

/// Code to parse ahead, off the UI thread: the syntax `hint` picks and up to `WARM_LINES` lines of text in it.
pub(crate) struct Sample {
    pub hint: Hint,
    pub text: String,
}

/// Loads the syntax set on a background thread, as `load_samples` does, and parses the start of `lines` (the
/// file `hint` names) there before handing the set over. A syntax compiles each of its patterns the first time a
/// line reaches it, and the set is new whenever no preview was holding one, so without this the first colored
/// frame of every newly opened card compiled them on the UI thread: 40 to 70 ms for a 28-line MATLAB file on a
/// quiet laptop and 85 to 120 ms on a busy one, measured 2026-11-15.
pub(super) fn load(hint: &Hint, lines: &Lines) -> mpsc::Receiver<Arc<Syntaxes>> {
    let text: String = (0..lines.len().min(WARM_LINES)).flat_map(|i| [lines.get(i), "\n"]).collect();
    load_samples(vec![Sample { hint: hint.clone(), text }])
}

/// Loads the syntax set on a background thread and parses each sample there before handing the set over, so the
/// UI thread's first highlighting of that code finds its patterns compiled. Markdown's code blocks used to compile
/// theirs on the UI thread the first time a block was laid out (tens of ms).
/// The set stays alive only as long as a receiver's result, or another preview, holds it.
pub(crate) fn load_samples(samples: Vec<Sample>) -> mpsc::Receiver<Arc<Syntaxes>> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let syn = load_syntaxes();
        for sample in &samples {
            let Some(syntax) = pick_syntax(&syn.set, &sample.hint) else { continue };
            let mut state = ParseState::new(syntax);
            for line in sample.text.split_inclusive('\n').filter(|line| line.len() <= HL_MAX_LINE_BYTES) {
                // Only the compiling matters here; a line that fails to parse fails again, and is handled, in `Hl`.
                let _ = state.parse_line(line, &syn.set);
            }
        }
        // A dropped receiver means the preview closed before its syntax set finished loading.
        let _ = tx.send(syn);
    });
    rx
}
