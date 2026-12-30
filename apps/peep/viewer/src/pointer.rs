//! A captured press activates only when released on its original target.
pub(crate) struct Press<T>(Option<T>);
impl<T> Default for Press<T> {
    fn default() -> Self {
        Self(None)
    }
}
impl<T: Copy + PartialEq> Press<T> {
    pub fn down(&mut self, target: Option<T>) -> bool {
        self.0 = target;
        self.0.is_some()
    }
    pub fn up(&mut self, target: Option<T>) -> Option<T> {
        self.0.take().filter(|original| Some(*original) == target)
    }
    pub fn active(&self, target: Option<T>) -> bool {
        self.0.is_some() && self.0 == target
    }
    pub fn cancel(&mut self) -> bool {
        self.0.take().is_some()
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn release_must_match_original_target_and_capture_loss_cancels() {
        let mut press = Press::default();
        assert!(press.down(Some(1)));
        assert!(!press.active(Some(2)));
        assert_eq!(press.up(Some(2)), None);
        assert_eq!(press.up(Some(1)), None);
        press.down(Some(1));
        assert!(press.active(Some(1)));
        assert_eq!(press.up(Some(1)), Some(1));
        press.down(Some(1));
        assert!(press.cancel());
        assert_eq!(press.up(Some(1)), None);
        press.down(Some(1));
        assert_eq!(press.up(None), None);
    }
}
