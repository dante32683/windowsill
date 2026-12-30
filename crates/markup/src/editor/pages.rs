//! A document marked up page by page (a PDF, `crates/preview-card/docs/canvas.md`, section 13.6): one `Model` per
//! page, in that page's points. The `Layer`'s own `model` is the page being drawn on; `Pages` keeps the others and
//! one undo order across all of them, so Ctrl+Z walks back through every page in the order the marks were made.
//! A layer over one picture has no `Pages` and behaves exactly as before.

use super::layer::{Ask, Layer};
use super::model::{Model, Tool};
use super::tool_row::Preferences;
use std::collections::BTreeMap;

pub(crate) struct Pages {
    /// The page `Layer::model` belongs to.
    active: u32,
    /// Every other page drawn on so far.
    others: BTreeMap<u32, Model>,
    /// The page each undoable step went to, oldest first, and the same for the steps undone since.
    undo: Vec<u32>,
    redo: Vec<u32>,
    /// The active model's undo depth when the order last caught up with it (`sync`).
    depth: usize,
    /// Black out is refused: the document is a form, whose field values a page picture wouldn't remove.
    pub(crate) no_black_out: bool,
}

impl Pages {
    /// The changes the other pages' models have had (`Model::revision`).
    pub(crate) fn revisions(&self) -> u64 {
        self.others.values().map(Model::revision).sum()
    }
}

impl Layer {
    /// A layer for a document of pages, starting on page `part`, which is `width` by `height` points.
    pub fn for_pages(part: u32, width: u32, height: u32, prefs: Preferences) -> Self {
        let mut layer = Layer::new(width, height, prefs);
        layer.pages = Some(Pages {
            active: part,
            others: BTreeMap::new(),
            undo: Vec::new(),
            redo: Vec::new(),
            depth: 0,
            no_black_out: false,
        });
        layer
    }

    /// Refuses Black out from now on (a PDF form, `crates/preview-card/docs/canvas.md` section 13.4); if it's the
    /// tool, the Pen takes over. Redraw when the tool changed. Nothing on a layer over one picture.
    pub fn refuse_black_out(&mut self) -> Ask {
        let Some(pages) = self.pages.as_mut() else { return Ask::None };
        pages.no_black_out = true;
        if self.tool == Tool::Blackout { self.select(Tool::Pen) } else { Ask::None }
    }

    /// The page being drawn on, for a layer over pages.
    pub fn page(&self) -> Option<u32> {
        self.pages.as_ref().map(|p| p.active)
    }

    /// Makes page `part` (`width` by `height` points, used when it has no model yet) the one drawn on: open text is
    /// committed, and the selection, a pending crop, and any drag end, so nothing crosses pages. Redraw when it
    /// changed pages; nothing for the page already active or a layer over one picture.
    pub fn focus_page(&mut self, part: u32, width: u32, height: u32) -> Ask {
        if self.pages.as_ref().is_none_or(|p| p.active == part) {
            return Ask::None;
        }
        self.commit_text();
        self.cancel_drag();
        self.selected = None;
        self.pending = None;
        self.sync_pages();
        self.swap_page(part, width, height);
        Ask::Redraw
    }

    /// Every page with marks and its model, in page order, the active one included. A layer over one picture gives
    /// its model as page 0.
    pub fn page_models(&self) -> Vec<(u32, &Model)> {
        let Some(pages) = &self.pages else { return vec![(0, &self.model)] };
        let mut all: Vec<(u32, &Model)> = pages.others.iter().map(|(part, model)| (*part, model)).collect();
        all.push((pages.active, &self.model));
        all.retain(|(_, model)| !model.marks.is_empty());
        all.sort_by_key(|(part, _)| *part);
        all
    }

    /// The model of page `part`, if it has one (the active page always does).
    pub fn page_model(&self, part: u32) -> Option<&Model> {
        match &self.pages {
            Some(pages) if pages.active != part => pages.others.get(&part),
            _ => Some(&self.model),
        }
    }

    /// Whether Undo would do something, on any page.
    pub fn can_undo(&self) -> bool {
        match &self.pages {
            Some(pages) => !pages.undo.is_empty() || self.model.undo_depth() > pages.depth,
            None => self.model.can_undo(),
        }
    }

    /// Whether Redo would do something, on any page. A new step since the last undo clears every page's redo.
    pub fn can_redo(&self) -> bool {
        match &self.pages {
            Some(pages) => !pages.redo.is_empty() && self.model.undo_depth() == pages.depth,
            None => self.model.can_redo(),
        }
    }

    /// Whether any page has marks or a crop.
    pub fn changed(&self) -> bool {
        self.model.changed() || self.pages.as_ref().is_some_and(|p| p.others.values().any(Model::changed))
    }

    /// Undoes (or redoes) the last step, on whichever page it was, focusing that page first. True if something
    /// changed.
    pub(crate) fn step_history(&mut self, undo: bool) -> bool {
        if self.pages.is_none() {
            return if undo { self.model.undo() } else { self.model.redo() };
        }
        self.sync_pages();
        let Some(pages) = self.pages.as_mut() else { return false };
        let Some(part) = (if undo { pages.undo.pop() } else { pages.redo.pop() }) else { return false };
        // Every page in the order has a model, so the size is never used.
        self.swap_page(part, 1, 1);
        let changed = if undo { self.model.undo() } else { self.model.redo() };
        if let Some(pages) = self.pages.as_mut() {
            if undo {
                pages.redo.push(part)
            } else {
                pages.undo.push(part)
            }
            pages.depth = self.model.undo_depth();
        }
        changed
    }

    /// Brings the undo order up to date with steps recorded on the active page since the last look: each one is
    /// the active page's, and a new step clears what could be redone.
    fn sync_pages(&mut self) {
        let depth = self.model.undo_depth();
        let Some(pages) = self.pages.as_mut() else { return };
        if depth > pages.depth {
            pages.undo.extend(std::iter::repeat_n(pages.active, depth - pages.depth));
            pages.redo.clear();
        }
        pages.depth = depth;
    }

    fn swap_page(&mut self, part: u32, width: u32, height: u32) {
        let Some(pages) = self.pages.as_mut() else { return };
        if pages.active == part {
            return;
        }
        let next = pages.others.remove(&part).unwrap_or_else(|| Model::new(width, height));
        let previous = std::mem::replace(&mut self.model, next);
        pages.others.insert(pages.active, previous);
        pages.active = part;
        pages.depth = self.model.undo_depth();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::editor::layer::Ask;
    use crate::editor::painter::{Painter, d2d_factory};
    use crate::editor::tool_row::Action;
    use crate::editor::view_map::ViewMap;
    use crate::model::Point;

    fn stroke(layer: &mut Layer, painter: &Painter, at: f32) {
        let view = ViewMap::new((0., 0.), 1., 1.);
        let _ = layer.down(Point::new(at, at), view, painter);
        let _ = layer.move_to(Point::new(at + 10., at + 10.), false);
        let _ = layer.up(Point::new(at + 10., at + 10.), false);
    }

    fn counts(layer: &Layer) -> Vec<(u32, usize)> {
        [0, 1, 2].iter().filter_map(|&p| layer.page_model(p).map(|m| (p, m.marks.len()))).collect()
    }

    #[test]
    fn undo_walks_back_across_pages_in_the_order_the_marks_were_made_and_redo_walks_forward() {
        let painter = Painter::new(d2d_factory().unwrap()).unwrap();
        let mut layer = Layer::for_pages(0, 612, 792, Preferences::default());
        stroke(&mut layer, &painter, 10.);
        assert_eq!(layer.focus_page(2, 612, 792), Ask::Redraw);
        stroke(&mut layer, &painter, 20.);
        assert_eq!(layer.focus_page(0, 612, 792), Ask::Redraw);
        stroke(&mut layer, &painter, 30.);
        assert_eq!(counts(&layer), [(0, 2), (2, 1)]);
        assert!(layer.can_undo() && !layer.can_redo());

        // Undo: page 1's second mark, then page 3's, then page 1's first, focusing each page in turn.
        let _ = layer.action(Action::Undo);
        assert_eq!((layer.page(), counts(&layer)), (Some(0), vec![(0, 1), (2, 1)]));
        let _ = layer.action(Action::Undo);
        assert_eq!((layer.page(), counts(&layer)), (Some(2), vec![(0, 1), (2, 0)]));
        let _ = layer.action(Action::Undo);
        assert_eq!((layer.page(), counts(&layer)), (Some(0), vec![(0, 0), (2, 0)]));
        assert!(!layer.can_undo() && layer.can_redo());
        assert!(!layer.changed());

        // Redo walks forward the same way.
        let _ = layer.action(Action::Redo);
        assert_eq!(counts(&layer), [(0, 1), (2, 0)]);
        let _ = layer.action(Action::Redo);
        assert_eq!((layer.page(), counts(&layer)), (Some(2), vec![(0, 1), (2, 1)]));
        assert_eq!(layer.page_models().iter().map(|(p, m)| (*p, m.marks.len())).collect::<Vec<_>>(), [(0, 1), (2, 1)]);

        // A new mark clears what could be redone, on every page.
        stroke(&mut layer, &painter, 40.);
        assert!(!layer.can_redo());
        let _ = layer.action(Action::Redo);
        assert_eq!(counts(&layer), [(0, 1), (2, 2)]);
    }

    #[test]
    fn a_selection_never_crosses_pages_and_open_text_is_committed_when_another_page_is_pressed() {
        let painter = Painter::new(d2d_factory().unwrap()).unwrap();
        let view = ViewMap::new((0., 0.), 1., 1.);
        let mut layer = Layer::for_pages(0, 612, 792, Preferences::default());
        stroke(&mut layer, &painter, 10.);
        let _ = layer.action(Action::Tool(Tool::Select));
        let _ = layer.down(Point::new(15., 15.), view, &painter);
        let _ = layer.up(Point::new(15., 15.), false);
        assert_eq!(layer.selected, Some(0));
        let _ = layer.focus_page(1, 612, 792);
        assert_eq!(layer.selected, None, "the selection stays behind on its page");

        let _ = layer.action(Action::Tool(Tool::Text));
        let _ = layer.down(Point::new(50., 50.), view, &painter);
        let _ = layer.character('h');
        let _ = layer.character('i');
        let _ = layer.focus_page(0, 612, 792);
        assert!(layer.text.is_none());
        assert_eq!(layer.page_model(1).map(|m| m.marks[0].text.as_str()), Some("hi"));
        assert!(layer.unsaved());
    }

    #[test]
    fn pages_have_no_crop_and_a_form_has_no_black_out() {
        let mut layer = Layer::for_pages(0, 612, 792, Preferences::default());
        assert_eq!(layer.action(Action::Tool(Tool::Crop)), Ask::None);
        assert_eq!(layer.tool(), Tool::Pen);
        let _ = layer.key(windows::Win32::UI::Input::KeyboardAndMouse::VK_B.0, false, false, &|| None);
        assert_eq!(layer.tool(), Tool::Blackout, "Black out is offered on a PDF");
        assert_eq!(layer.refuse_black_out(), Ask::Redraw, "a form takes it away, and the Pen takes over");
        assert_eq!(layer.tool(), Tool::Pen);
        assert_eq!(layer.action(Action::Tool(Tool::Blackout)), Ask::None);
        let _ = layer.key(windows::Win32::UI::Input::KeyboardAndMouse::VK_B.0, false, false, &|| None);
        assert_eq!(layer.tool(), Tool::Pen);
    }

    #[test]
    fn a_layer_over_one_picture_has_no_pages() {
        let mut layer = Layer::new(100, 100, Preferences::default());
        assert_eq!(layer.page(), None);
        assert_eq!(layer.focus_page(3, 10, 10), Ask::None);
        assert_eq!(layer.page_models().len(), 1);
    }
}
