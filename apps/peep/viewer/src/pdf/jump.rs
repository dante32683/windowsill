//! A bounded page-number entry. Hosts offer keys before their own Enter and Esc actions.
use crate::style;
use std::time::{Duration, Instant};

/// Windows' PageCount is u32, which needs at most ten decimal digits.
const MAX_PAGE_DIGITS: usize = 10;

#[derive(Default)]
pub(super) struct Jump {
    digits: String,
    deadline: Option<Instant>,
}

impl Jump {
    pub fn expire(&mut self, now: Instant) {
        if self.deadline.is_some_and(|at| at <= now) {
            self.clear();
        }
    }

    pub fn clear(&mut self) {
        self.digits.clear();
        self.deadline = None;
    }

    pub fn push(&mut self, ch: char, now: Instant) -> bool {
        self.expire(now);
        if !ch.is_ascii_digit() {
            return false;
        }
        // PageCount is u32. Limit both storage and parsing, even for a held zero key.
        if self.digits.len() < MAX_PAGE_DIGITS {
            self.digits.push(ch);
        }
        self.deadline = Some(now + Duration::from_millis(style::PDF_JUMP_TIMEOUT_MS));
        true
    }

    pub fn backspace(&mut self, now: Instant) {
        self.digits.pop();
        if self.digits.is_empty() {
            self.clear();
        } else {
            self.deadline = Some(now + Duration::from_millis(style::PDF_JUMP_TIMEOUT_MS));
        }
    }

    pub fn text(&self) -> Option<&str> {
        (!self.digits.is_empty()).then_some(self.digits.as_str())
    }

    pub fn due(&self) -> Option<Instant> {
        self.deadline
    }

    pub fn take(&mut self, count: usize) -> usize {
        // An oversized number goes to the last page; zero goes to the first.
        let page = self.digits.parse::<u64>().unwrap_or(1).clamp(1, count.max(1) as u64);
        self.clear();
        page as usize - 1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parsing_clamps_and_never_grows_with_held_digits() {
        let now = Instant::now();
        let mut jump = Jump::default();
        assert!(!jump.push('x', now));
        for ch in "123".chars() {
            assert!(jump.push(ch, now));
        }
        assert_eq!(jump.take(200), 122);
        assert_eq!(jump.text(), None);
        jump.push('0', now);
        assert_eq!(jump.take(50), 0);
        for _ in 0..1000 {
            jump.push('9', now);
        }
        assert_eq!(jump.text().unwrap().len(), 10);
        assert_eq!(jump.take(50), 49);
    }

    #[test]
    fn timeout_backspace_and_cancel_leave_enter_and_escape_to_the_host() {
        let now = Instant::now();
        let mut jump = Jump::default();
        jump.push('4', now);
        jump.backspace(now);
        assert!(jump.text().is_none());
        assert!(jump.due().is_none());
        jump.push('5', now);
        jump.expire(now + Duration::from_millis(style::PDF_JUMP_TIMEOUT_MS));
        assert!(jump.text().is_none());
        jump.push('3', now);
        jump.clear();
        assert!(jump.text().is_none());
    }
}
