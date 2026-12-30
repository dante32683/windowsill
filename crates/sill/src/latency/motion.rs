//! The pacing of a motion the app's own thread drives frame by frame (Scout's popup slide, fade, and shift; Stash's
//! panel slide and fade), one log line each as it ends. It starts where the interaction's latency line stops
//! (the first visible frame) and covers what follows: when the first frame tick ran, when the window first changed
//! on screen, when it settled, the longest gap between ticks, how many gaps ran over one and a half refreshes (a
//! frame the display showed twice), and the slowest piece of work the window thread did meanwhile. A stall between
//! Scout's first frame and its slide read as lag on a laptop (60 fps recording, 2026-11-17), and nothing in the log
//! showed it. Composition animations run in DWM and have no ticks here to pace.
//!
//! ```text
//! open_motion_ms reveal=12.0 shown=19.1 first_tick=21.0 first_move=21.0 settled=260.3 ticks=40 max_tick_gap=7.1
//!     over_refresh=0 refresh=6.5 slowest=Tick:2.1 cold=false
//! ```

use std::time::Instant;

use super::{cached_refresh_ms, qpc_now};

/// Named moments a motion can record before its first tick (Scout's open has four).
const MARKS: usize = 6;
/// A tick gap over this many refreshes means the display showed one frame twice or more.
const LATE_GAP_REFRESHES: f64 = 1.5;

pub struct Motion {
    name: &'static str,
    /// What the times count from: the show request for an open, the key or click for the others.
    origin: Instant,
    /// Named moments before the first tick, in ms from `origin`.
    marks: [Option<(&'static str, f64)>; MARKS],
    first_tick: Option<f64>,
    first_move: Option<f64>,
    last_tick: Option<Instant>,
    ticks: u32,
    max_gap_ms: f64,
    late_gaps: u32,
    refresh_ms: f64,
    slowest: Option<(&'static str, f64)>,
}

impl Motion {
    pub fn start(name: &'static str, origin: Instant) -> Self {
        Self {
            name,
            origin,
            marks: [None; MARKS],
            first_tick: None,
            first_move: None,
            last_tick: None,
            ticks: 0,
            max_gap_ms: 0.0,
            late_gaps: 0,
            refresh_ms: cached_refresh_ms(qpc_now()),
            slowest: None,
        }
    }

    fn ms(&self) -> f64 {
        self.origin.elapsed().as_secs_f64() * 1000.0
    }

    /// A named moment before the first tick; past `MARKS` of them, the rest are left out.
    pub fn mark(&mut self, label: &'static str) {
        self.mark_at(label, Instant::now());
    }

    /// As [`Motion::mark`], for a moment that came before the motion was made (Scout's first frame, drawn before
    /// it waited for the compositor).
    pub fn mark_at(&mut self, label: &'static str, at: Instant) {
        let at = at.saturating_duration_since(self.origin).as_secs_f64() * 1000.0;
        if let Some(free) = self.marks.iter_mut().find(|mark| mark.is_none()) {
            *free = Some((label, at));
        }
    }

    /// One frame tick; `moved` says whether it changed what the window shows (its place or its opacity).
    pub fn tick(&mut self, moved: bool) {
        let now = Instant::now();
        if let Some(last) = self.last_tick.replace(now) {
            let gap = now.duration_since(last).as_secs_f64() * 1000.0;
            self.max_gap_ms = self.max_gap_ms.max(gap);
            if gap > self.refresh_ms * LATE_GAP_REFRESHES {
                self.late_gaps += 1;
            }
        }
        self.ticks += 1;
        let at = self.ms();
        self.first_tick.get_or_insert(at);
        if moved {
            self.first_move.get_or_insert(at);
        }
    }

    /// A piece of window-thread work (an event, or the wait for the display) that took `ms`.
    pub fn work(&mut self, what: &'static str, ms: f64) {
        if self.slowest.is_none_or(|(_, slowest)| ms > slowest) {
            self.slowest = Some((what, ms));
        }
    }

    /// The log line for a motion that has settled, with `extra` (say `cold=true`) at its end.
    pub fn line(&self, extra: &str) -> String {
        use std::fmt::Write;
        let mut line = format!("{}_motion_ms", self.name);
        for (label, at) in self.marks.iter().flatten() {
            let _ = write!(line, " {label}={at:.1}");
        }
        let time = |t: Option<f64>| t.map_or("none".into(), |t| format!("{t:.1}"));
        let _ = write!(
            line,
            " first_tick={} first_move={} settled={:.1} ticks={} max_tick_gap={:.1} over_refresh={} refresh={:.1}",
            time(self.first_tick),
            time(self.first_move),
            self.ms(),
            self.ticks,
            self.max_gap_ms,
            self.late_gaps,
            self.refresh_ms,
        );
        if let Some((what, ms)) = self.slowest {
            let _ = write!(line, " slowest={what}:{ms:.1}");
        }
        if !extra.is_empty() {
            line += " ";
            line += extra;
        }
        line
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_names_each_moment_and_the_slowest_work() {
        let mut trace = Motion::start("open", Instant::now());
        trace.mark("reveal");
        trace.tick(false);
        trace.work("Tick", 1.0);
        trace.work("Reveal", 4.0);
        trace.work("Key", 2.0);
        trace.tick(true);
        let line = trace.line("cold=false");
        assert!(line.starts_with("open_motion_ms reveal="), "{line}");
        assert!(line.contains(" ticks=2 "), "{line}");
        assert!(line.contains(" over_refresh=0 "), "{line}");
        assert!(line.contains(" slowest=Reveal:4.0 "), "{line}");
        assert!(line.ends_with(" cold=false"), "{line}");
        assert!(!line.contains("first_move=none"), "{line}");
    }

    #[test]
    fn a_motion_that_never_moved_says_so() {
        let mut trace = Motion::start("exit", Instant::now());
        trace.tick(false);
        assert!(trace.line("").contains("first_move=none"));
    }

    #[test]
    fn a_long_gap_counts_as_late() {
        let mut trace = Motion::start("open", Instant::now());
        trace.refresh_ms = 1.0;
        trace.tick(true);
        std::thread::sleep(std::time::Duration::from_millis(5));
        trace.tick(true);
        assert!(trace.line("").contains(" over_refresh=1 "));
    }

    #[test]
    fn marks_past_the_room_are_left_out() {
        let mut trace = Motion::start("open", Instant::now());
        for _ in 0..MARKS + 2 {
            trace.mark("m");
        }
        assert_eq!(trace.line("").matches(" m=").count(), MARKS);
    }
}
