//! Folder navigation state. Each Right remembers the view it left; Back restores that view's text and position.
use super::*;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct Position {
    pub selected: usize,
    pub scroll: f64,
}
struct Frame {
    path: Option<PathBuf>,
    field: Field,
    position: Position,
}
#[derive(Default)]
pub(super) struct Browse {
    pub path: Option<PathBuf>,
    back: Vec<Frame>,
}
impl Browse {
    pub fn enter(&mut self, path: PathBuf, field: &mut Field, position: Position) {
        self.back.push(Frame {
            path: self.path.take(),
            field: field.clone(),
            position,
        });
        field.clear();
        self.path = Some(path);
        self.label(field);
    }
    pub fn leave(&mut self, field: &mut Field) -> Option<Position> {
        if let Some(frame) = self.back.pop() {
            self.path = frame.path;
            *field = frame.field;
            Some(frame.position)
        } else {
            self.remove(field);
            None
        }
    }
    /// Removing the chip drops the navigation trail but keeps the currently typed search.
    pub fn remove(&mut self, field: &mut Field) {
        let at_start = field.caret == 0;
        *field = Field::with_text(is_label, &field.query());
        if at_start {
            field.home();
        }
        self.path = None;
        self.back.clear();
    }
    /// An invocation over an Explorer folder replaces the old scope, including a type chip, while preserving a kept
    /// query.
    pub fn opened(&mut self, path: Option<PathBuf>, field: &mut Field) {
        self.remove(field);
        self.path = path;
        if self.path.is_some() {
            let text = field.query();
            field.clear();
            self.label(field);
            field.insert(&text);
        }
    }
    fn label(&self, field: &mut Field) {
        if let Some(path) = &self.path {
            let leaf = path.file_name().map(Path::new).unwrap_or(path);
            field.set_context(names::from_os(leaf));
        }
    }
}

pub(super) fn enters(field: &Field, folder_selected: bool, modified: bool) -> bool {
    !modified && !field.all && field.caret == field.text.len() && folder_selected
}
pub(super) fn leaves(field: &Field, scoped: bool, modified: bool) -> bool {
    !modified && !field.all && scoped && field.caret == 0 && field.text.is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn three_levels_restore_text_chip_and_position() {
        let mut state = Browse::default();
        let mut field = Field::with_text(is_label, "folder project");
        let original = field.query();
        for (i, path) in [r"C:\project", r"C:\project\src", r"C:\project\src\inner"]
            .into_iter()
            .enumerate()
        {
            state.enter(
                path.into(),
                &mut field,
                Position {
                    selected: i,
                    scroll: i as f64,
                },
            );
            assert_eq!(field.text, "");
            assert!(field.chip.is_some());
            field.insert("pdf notes");
        }
        for i in (0..3).rev() {
            assert_eq!(
                state.leave(&mut field),
                Some(Position {
                    selected: i,
                    scroll: i as f64
                })
            );
            assert_eq!(field.query(), if i == 0 { &original } else { "pdf notes" });
        }
        assert!(state.path.is_none());
        assert_eq!(field.chip.as_deref(), Some("folder"));
    }
    #[test]
    fn explorer_scope_replaces_old_chip_and_removes_without_a_parent() {
        let mut state = Browse::default();
        let mut field = Field::with_text(is_label, "pdf notes");
        state.opened(Some(r"C:\pdf".into()), &mut field);
        assert_eq!(field.chip.as_deref(), Some("pdf"));
        assert_eq!(field.text, "pdf notes");
        assert_eq!(field.query(), "pdf notes");
        assert_eq!(state.leave(&mut field), None);
        assert!(state.path.is_none());
        assert_eq!(field.query(), "pdf notes");
        state.opened(Some(r"D:\other".into()), &mut field);
        state.opened(None, &mut field);
        assert!(state.path.is_none());
        assert_eq!(field.query(), "pdf notes");
    }
    #[test]
    fn removing_chip_drops_the_trail_but_keeps_current_text() {
        let mut state = Browse::default();
        let mut field = Field::with_text(is_label, "original");
        state.enter(r"C:\first".into(), &mut field, Position::default());
        state.enter(r"C:\first\second".into(), &mut field, Position::default());
        field.insert("pdf report");
        field.home();
        state.remove(&mut field);
        assert!(state.path.is_none());
        assert!(state.back.is_empty());
        assert_eq!(field.query(), "pdf report");
        assert_eq!(field.chip.as_deref(), Some("pdf"));
        assert_eq!(field.caret, 0);
    }
    #[test]
    fn arrows_respect_caret_selection_modifiers_and_row_kind() {
        let mut field = Field::with_text(is_label, "abc");
        assert!(enters(&field, true, false));
        assert!(!enters(&field, false, false));
        assert!(!enters(&field, true, true));
        field.home();
        assert!(!enters(&field, true, false));
        assert!(!leaves(&field, true, false));
        field.clear();
        field.set_context("src".into());
        assert!(leaves(&field, true, false));
        assert!(!leaves(&field, false, false));
        assert!(!leaves(&field, true, true));
        field.select_all();
        assert!(!enters(&field, true, false));
        assert!(!leaves(&field, true, false));
    }
}
