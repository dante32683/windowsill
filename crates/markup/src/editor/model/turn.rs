//! A quarter turn of the whole picture as one undo step (`crates/preview-card/docs/canvas.md`, section 14). The
//! picture's size, the crop, and every mark's points turn with it, so each mark stays on what it was drawn over. A
//! text mark's letters stay upright, as Greenshot's text boxes do after its Rotate (`TextContainer.Transform` turns
//! the box, not the letters): the center of its box turns with the picture, and the box is kept inside the crop where
//! it fits. Each text mark's anchor before and after is stored, so Undo and Redo put it back exactly.

use super::{Mark, Model, Operation, Point, Rect, Tool};

/// Quarter turns in a whole turn.
const QUARTERS: u8 = 4;

/// One recorded turn: its direction, and each text mark's index with its anchor before and after.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Turned {
    clockwise: bool,
    text: Vec<(usize, Point, Point)>,
}

/// Where `p` lands when a picture whose whole is `full` (top left at the origin) turns a quarter turn: clockwise,
/// (x, y) goes to (H - y, x); the other way, to (y, W - x).
pub fn turn_point(p: Point, full: Rect, clockwise: bool) -> Point {
    if clockwise { Point::new(full.height() - p.y, p.x) } else { Point::new(p.y, full.width() - p.x) }
}

/// `r` turned with the picture (`turn_point` on two opposite corners, which stay opposite).
pub fn turn_rect(r: Rect, full: Rect, clockwise: bool) -> Rect {
    Rect::between(
        turn_point(Point::new(r.left, r.top), full, clockwise),
        turn_point(Point::new(r.right, r.bottom), full, clockwise),
    )
}

/// The start of a span `len` long that begins at `start`, moved to lie within `lo..hi` when it fits there; a span
/// longer than the room starts at `lo`.
fn keep_inside(start: f32, len: f32, lo: f32, hi: f32) -> f32 {
    if len >= hi - lo { lo } else { start.clamp(lo, hi - len) }
}

impl Model {
    /// Turns the picture a quarter turn, clockwise or the other way, as one undo step. `text_box` gives a text
    /// mark's letters' area in image pixels (`Painter::text_bounds`), which stays upright and keeps its center on
    /// the spot it covered.
    pub fn turn(&mut self, clockwise: bool, text_box: impl Fn(&Mark) -> Rect) {
        let full = self.full;
        let crop = turn_rect(self.crop, full, clockwise);
        let text = self
            .marks
            .iter()
            .enumerate()
            .filter(|(_, mark)| mark.tool == Tool::Text)
            .filter_map(|(index, mark)| {
                let anchor = *mark.points.first()?;
                let letters = text_box(mark).normalized();
                let middle = Point::new((letters.left + letters.right) / 2., (letters.top + letters.bottom) / 2.);
                let center = turn_point(middle, full, clockwise);
                let (w, h) = (letters.width(), letters.height());
                let left = keep_inside(center.x - w / 2., w, crop.left, crop.right);
                let top = keep_inside(center.y - h / 2., h, crop.top, crop.bottom);
                Some((index, anchor, Point::new(left + anchor.x - letters.left, top + anchor.y - letters.top)))
            })
            .collect();
        let turned = Turned { clockwise, text };
        self.apply_turn(&turned, false);
        self.record(Operation::Turn(turned));
    }

    /// Does `turned` (Redo, or the turn itself), or takes it back (`back`, Undo).
    pub(super) fn apply_turn(&mut self, turned: &Turned, back: bool) {
        let clockwise = turned.clockwise != back;
        let full = self.full;
        for point in self.marks.iter_mut().flat_map(|mark| mark.points.iter_mut()) {
            *point = turn_point(*point, full, clockwise);
        }
        self.crop = turn_rect(self.crop, full, clockwise);
        self.full = Rect::new(0., 0., full.height(), full.width());
        self.turns = (self.turns + if clockwise { 1 } else { QUARTERS - 1 }) % QUARTERS;
        for &(index, before, after) in &turned.text {
            if let Some(anchor) = self.marks.get_mut(index).and_then(|mark| mark.points.first_mut()) {
                *anchor = if back { before } else { after };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 200 x 100 picture with a pen stroke, a rectangle, an arrow, a text mark, and a crop.
    fn marked() -> Model {
        let mut model = Model::new(200, 100);
        let mark = |tool, points: &[(f32, f32)], text: &str| Mark {
            tool,
            points: points.iter().map(|&(x, y)| Point::new(x, y)).collect(),
            color: 0xff0000,
            thickness: 4.,
            text: text.to_owned(),
        };
        model.add(mark(Tool::Pen, &[(10., 10.), (20., 15.), (30., 12.)], ""));
        model.add(mark(Tool::Rect, &[(40., 20.), (80., 60.)], ""));
        model.add(mark(Tool::Arrow, &[(150., 80.), (190., 90.)], ""));
        model.add(mark(Tool::Text, &[(100., 40.)], "hi"));
        assert!(model.set_crop(Rect::new(5., 5., 195., 95.)));
        model
    }

    /// Text letters 30 x 10 from the anchor, as `Painter::text_bounds` measures them.
    fn letters(mark: &Mark) -> Rect {
        let at = mark.points[0];
        Rect::new(at.x, at.y, at.x + 30., at.y + 10.)
    }

    fn near(a: Point, b: Point) -> bool {
        (a.x - b.x).abs() < 1e-3 && (a.y - b.y).abs() < 1e-3
    }

    fn same_marks(a: &Model, b: &Model) -> bool {
        a.marks.len() == b.marks.len()
            && a.marks
                .iter()
                .zip(&b.marks)
                .all(|(x, y)| x.points.len() == y.points.len() && x.points.iter().zip(&y.points).all(|(p, q)| near(*p, *q)))
    }

    #[test]
    fn a_clockwise_turn_moves_the_picture_its_crop_and_its_marks() {
        let mut model = marked();
        model.turn(true, letters);
        assert_eq!(model.full, Rect::new(0., 0., 100., 200.));
        assert_eq!(model.turns(), 1);
        // The crop's top left (5, 5) goes to (100 - 5, 5): it becomes the top right corner.
        assert_eq!(model.crop, Rect::new(5., 5., 95., 195.));
        assert!(near(model.marks[0].points[0], Point::new(90., 10.)), "the pen's first point");
        // A shape's two anchors stay opposite corners of the turned box.
        assert_eq!(super::super::mark_bounds(&model.marks[1]), Rect::new(40., 40., 80., 80.));
        assert!(near(model.marks[2].points[1], Point::new(10., 190.)), "the arrow's tip");
        assert!(model.changed());
    }

    #[test]
    fn text_stays_upright_with_its_center_on_the_same_spot() {
        let mut model = marked();
        let before = letters(&model.marks[3]);
        let center =
            turn_point(Point::new((before.left + before.right) / 2., (before.top + before.bottom) / 2.), model.full, true);
        model.turn(true, letters);
        let after = letters(&model.marks[3]);
        assert!(near(Point::new((after.left + after.right) / 2., (after.top + after.bottom) / 2.), center));
        assert_eq!((after.width(), after.height()), (30., 10.), "the letters keep reading across");
    }

    #[test]
    fn text_that_would_stick_out_of_the_crop_moves_inside_it() {
        let mut model = Model::new(200, 100);
        // Wide text low on the right: turned clockwise its center lands 20 pixels from the left of a picture 100 wide,
        // so its 80-pixel box would start past the left edge.
        model.add(Mark { tool: Tool::Text, points: vec![Point::new(150., 75.)], color: 0, thickness: 4., text: "x".into() });
        let wide = |mark: &Mark| {
            let at = mark.points[0];
            Rect::new(at.x, at.y, at.x + 80., at.y + 10.)
        };
        model.turn(true, wide);
        let box_after = wide(&model.marks[0]);
        assert_eq!(box_after.left, 0., "moved inside: {box_after:?}");
        assert!(box_after.right <= 100. && box_after.bottom <= 200., "{box_after:?}");
        // Undo puts it back exactly, though it was moved.
        assert!(model.undo());
        assert_eq!(model.marks[0].points[0], Point::new(150., 75.));
    }

    #[test]
    fn one_to_four_turns_each_way_and_back_undo_and_redo_in_order() {
        for clockwise in [true, false] {
            let start = marked();
            let mut model = start.clone();
            let mut states = vec![model.clone()];
            for n in 1..=4u8 {
                model.turn(clockwise, letters);
                let expected = if clockwise { n % 4 } else { (4 - n % 4) % 4 };
                assert_eq!(model.turns(), expected, "after {n} turns");
                let wide = n % 2 == 0;
                assert_eq!(model.full.width(), if wide { 200. } else { 100. });
                states.push(model.clone());
            }
            // A whole turn is the picture as it was.
            assert_eq!(model.crop, start.crop);
            assert!(same_marks(&model, &start), "four turns come back to the start");
            for n in (0..4).rev() {
                assert!(model.undo());
                assert_eq!(model.full, states[n].full);
                assert_eq!(model.crop, states[n].crop);
                assert_eq!(model.turns(), states[n].turns());
                assert!(same_marks(&model, &states[n]), "undo to {n} turns");
            }
            for state in &states[1..] {
                assert!(model.redo());
                assert_eq!((model.full, model.crop, model.turns()), (state.full, state.crop, state.turns()));
                assert!(same_marks(&model, state));
            }
        }
    }

    #[test]
    fn a_turn_is_a_change_and_a_new_revision_and_a_whole_turn_alone_is_not_a_change() {
        let mut model = Model::new(30, 20);
        let first = model.revision();
        model.turn(false, letters);
        assert!(model.changed() && model.revision() > first && model.can_undo());
        for _ in 0..3 {
            model.turn(false, letters);
        }
        assert!(!model.changed(), "turned all the way round with nothing drawn");
        assert_eq!(model.full, Rect::new(0., 0., 30., 20.));
    }

    #[test]
    fn a_turn_between_other_steps_undoes_in_order() {
        let mut model = Model::new(200, 100);
        model.add(Mark { tool: Tool::Pen, points: vec![Point::new(1., 2.)], color: 0, thickness: 1., text: String::new() });
        model.turn(true, letters);
        model.add(Mark { tool: Tool::Pen, points: vec![Point::new(3., 4.)], color: 0, thickness: 1., text: String::new() });
        assert!(model.undo(), "the second stroke");
        assert_eq!(model.marks.len(), 1);
        assert!(model.undo(), "the turn");
        assert_eq!((model.turns(), model.marks[0].points[0]), (0, Point::new(1., 2.)));
        assert!(model.redo() && model.redo());
        assert_eq!(model.marks[1].points[0], Point::new(3., 4.), "drawn after the turn, in turned pixels");
    }
}
