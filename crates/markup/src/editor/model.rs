//! Image-space markup, reversible edits, and editor geometry without platform APIs.

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Point {
    pub x: f32,
    pub y: f32,
}

impl Point {
    pub const fn new(x: f32, y: f32) -> Self {
        Self { x, y }
    }

    pub fn clamp(self, bounds: Rect) -> Self {
        let bounds = bounds.normalized();
        Self::new(self.x.clamp(bounds.left, bounds.right), self.y.clamp(bounds.top, bounds.bottom))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
}

impl Rect {
    pub const fn new(left: f32, top: f32, right: f32, bottom: f32) -> Self {
        Self { left, top, right, bottom }
    }

    pub fn between(a: Point, b: Point) -> Self {
        Self::new(a.x.min(b.x), a.y.min(b.y), a.x.max(b.x), a.y.max(b.y))
    }

    pub fn normalized(self) -> Self {
        Self::between(Point::new(self.left, self.top), Point::new(self.right, self.bottom))
    }

    pub fn width(self) -> f32 {
        (self.right - self.left).max(0.0)
    }

    pub fn height(self) -> f32 {
        (self.bottom - self.top).max(0.0)
    }

    pub fn contains(self, point: Point) -> bool {
        point.x >= self.left && point.x <= self.right && point.y >= self.top && point.y <= self.bottom
    }

    pub fn clamp(self, bounds: Rect) -> Self {
        let bounds = bounds.normalized();
        let rect = self.normalized();
        Self::new(
            rect.left.clamp(bounds.left, bounds.right),
            rect.top.clamp(bounds.top, bounds.bottom),
            rect.right.clamp(bounds.left, bounds.right),
            rect.bottom.clamp(bounds.top, bounds.bottom),
        )
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Tool {
    #[default]
    Pen,
    Highlighter,
    Arrow,
    Rect,
    Oval,
    Text,
    Blackout,
    Crop,
    Dropper,
    Select,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Mark {
    pub tool: Tool,
    /// Coordinates always refer to the whole picture, uncropped (and turned, once `Model::turn` has turned it).
    pub points: Vec<Point>,
    /// RGB, encoded as 0xRRGGBB.
    pub color: u32,
    pub thickness: f32,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq)]
enum Operation {
    Add(Mark),
    Crop {
        before: Rect,
        after: Rect,
    },
    Edit {
        index: usize,
        before: Mark,
        after: Mark,
    },
    Remove {
        index: usize,
        mark: Mark,
    },
    /// A quarter turn of the whole picture (`turn.rs`).
    Turn(turn::Turned),
}

#[derive(Clone, Debug)]
pub struct Model {
    pub full: Rect,
    pub crop: Rect,
    pub marks: Vec<Mark>,
    undo: Vec<Operation>,
    redo: Vec<Operation>,
    /// Counts every change to the marks, crop, or turn (a new step, Undo, Redo); it only grows, so two equal
    /// readings mean the same picture (`Layer::unsaved`).
    revision: u64,
    /// Quarter turns clockwise the picture has been turned from the source's upright pixels, 0 to 3 (`turn.rs`).
    /// `full`, `crop`, and every mark are already in the turned picture's pixels; the save turns the source to match.
    turns: u8,
}

impl Model {
    pub fn new(width: u32, height: u32) -> Self {
        let full = Rect::new(0.0, 0.0, width as f32, height as f32);
        Self { full, crop: full, marks: Vec::new(), undo: Vec::new(), redo: Vec::new(), revision: 0, turns: 0 }
    }

    /// Quarter turns clockwise from the source's upright picture, 0 to 3; see the field.
    pub fn turns(&self) -> u8 {
        self.turns
    }

    /// How many changes the marks and crop have had; see the field.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    fn record(&mut self, operation: Operation) {
        self.undo.push(operation);
        self.redo.clear();
        self.revision += 1;
    }

    /// Commit one completed object as one undo step.
    pub fn add(&mut self, mark: Mark) {
        self.record(Operation::Add(mark.clone()));
        self.marks.push(mark);
    }

    /// Crop changes the export bounds, never the original pixels or object coordinates.
    /// Round edges to whole image pixels, matching the exported pixel rectangle.
    /// Empty crops and changes that leave the current bounds unchanged are ignored.
    pub fn set_crop(&mut self, rect: Rect) -> bool {
        let crop = rect.clamp(self.full);
        let crop = Rect::new(crop.left.round(), crop.top.round(), crop.right.round(), crop.bottom.round());
        if crop.width() < 1.0 || crop.height() < 1.0 || crop == self.crop {
            return false;
        }
        self.record(Operation::Crop { before: self.crop, after: crop });
        self.crop = crop;
        true
    }

    /// Record the finished drag of `index`, whose state when the drag began was `before`, as one undo step.
    pub fn commit_edit(&mut self, index: usize, before: Mark) -> bool {
        let after = self.marks[index].clone();
        if after == before {
            return false;
        }
        self.record(Operation::Edit { index, before, after });
        true
    }

    pub fn remove(&mut self, index: usize) {
        let mark = self.marks.remove(index);
        self.record(Operation::Remove { index, mark });
    }

    pub fn undo(&mut self) -> bool {
        let Some(operation) = self.undo.pop() else {
            return false;
        };
        match &operation {
            Operation::Add(_) => {
                self.marks.pop();
            }
            Operation::Crop { before, .. } => self.crop = *before,
            Operation::Edit { index, before, .. } => self.marks[*index] = before.clone(),
            Operation::Remove { index, mark } => self.marks.insert(*index, mark.clone()),
            Operation::Turn(turned) => self.apply_turn(turned, true),
        }
        self.redo.push(operation);
        self.revision += 1;
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some(operation) = self.redo.pop() else {
            return false;
        };
        match &operation {
            Operation::Add(mark) => self.marks.push(mark.clone()),
            Operation::Crop { after, .. } => self.crop = *after,
            Operation::Edit { index, after, .. } => self.marks[*index] = after.clone(),
            Operation::Remove { index, .. } => {
                self.marks.remove(*index);
            }
            Operation::Turn(turned) => self.apply_turn(turned, false),
        }
        self.undo.push(operation);
        self.revision += 1;
        true
    }

    /// Whether the picture differs from the source: a mark, a crop, or a turn that isn't a whole one.
    pub fn changed(&self) -> bool {
        self.crop != self.full || !self.marks.is_empty() || self.turns != 0
    }

    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    /// How many steps Undo can take back, so a `Layer` over pages can tell when a step was recorded.
    pub(crate) fn undo_depth(&self) -> usize {
        self.undo.len()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }
}

mod turn;
pub use turn::{turn_point, turn_rect};

/// `origin` is the view position of original image coordinate (0, 0).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct View {
    pub origin: Point,
    pub zoom: f32,
}

impl View {
    pub fn new(origin: Point, zoom: f32) -> Self {
        Self { origin, zoom: if zoom.is_finite() && zoom > 0.0 { zoom } else { 1.0 } }
    }

    pub fn fit(image: Rect, viewport: Rect, max_zoom: f32) -> Self {
        let zoom = (viewport.width() / image.width().max(1.0)).min(viewport.height() / image.height().max(1.0)).min(max_zoom);
        let mut view = Self::new(Point::default(), zoom);
        view.origin = Point::new(
            viewport.left + (viewport.width() - image.width() * view.zoom) / 2.0 - image.left * view.zoom,
            viewport.top + (viewport.height() - image.height() * view.zoom) / 2.0 - image.top * view.zoom,
        );
        view
    }

    pub fn image_to_view(self, point: Point) -> Point {
        Point::new(self.origin.x + point.x * self.zoom, self.origin.y + point.y * self.zoom)
    }

    pub fn view_to_image(self, point: Point) -> Point {
        Point::new((point.x - self.origin.x) / self.zoom, (point.y - self.origin.y) / self.zoom)
    }

    pub fn rect_to_view(self, rect: Rect) -> Rect {
        Rect::between(
            self.image_to_view(Point::new(rect.left, rect.top)),
            self.image_to_view(Point::new(rect.right, rect.bottom)),
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CropHandle {
    TopLeft,
    Top,
    TopRight,
    Right,
    BottomRight,
    Bottom,
    BottomLeft,
    Left,
    Move,
}

/// Handles in clockwise order, beginning with the upper-left corner.
pub fn crop_handles(rect: Rect) -> [(CropHandle, Point); 8] {
    let x = (rect.left + rect.right) / 2.0;
    let y = (rect.top + rect.bottom) / 2.0;
    [
        (CropHandle::TopLeft, Point::new(rect.left, rect.top)),
        (CropHandle::Top, Point::new(x, rect.top)),
        (CropHandle::TopRight, Point::new(rect.right, rect.top)),
        (CropHandle::Right, Point::new(rect.right, y)),
        (CropHandle::BottomRight, Point::new(rect.right, rect.bottom)),
        (CropHandle::Bottom, Point::new(x, rect.bottom)),
        (CropHandle::BottomLeft, Point::new(rect.left, rect.bottom)),
        (CropHandle::Left, Point::new(rect.left, y)),
    ]
}

/// Use image-space tolerance, e.g. 6 view pixels divided by zoom.
pub fn crop_hit_test(rect: Rect, point: Point, tolerance: f32) -> Option<CropHandle> {
    let tolerance = tolerance.max(0.0);
    // Choose the closest handle when hit areas overlap on a small crop.
    crop_handles(rect)
        .into_iter()
        .filter(|(_, p)| (point.x - p.x).abs() <= tolerance && (point.y - p.y).abs() <= tolerance)
        .min_by(|(_, a), (_, b)| {
            let distance = |p: Point| (point.x - p.x).powi(2) + (point.y - p.y).powi(2);
            distance(*a).total_cmp(&distance(*b))
        })
        .map(|(handle, _)| handle)
        .or_else(|| rect.contains(point).then_some(CropHandle::Move))
}

/// Apply a total drag delta to the crop captured at pointer-down.
pub fn drag_crop(start: Rect, handle: CropHandle, delta: Point, bounds: Rect, min_size: f32) -> Rect {
    let start = start.clamp(bounds);
    let min_width = min_size.max(0.0).min(start.width());
    let min_height = min_size.max(0.0).min(start.height());
    if handle == CropHandle::Move {
        let dx = delta.x.clamp(bounds.left - start.left, bounds.right - start.right);
        let dy = delta.y.clamp(bounds.top - start.top, bounds.bottom - start.bottom);
        return Rect::new(start.left + dx, start.top + dy, start.right + dx, start.bottom + dy);
    }
    let mut result = start;
    if matches!(handle, CropHandle::TopLeft | CropHandle::Left | CropHandle::BottomLeft) {
        result.left = (start.left + delta.x).clamp(bounds.left, start.right - min_width);
    }
    if matches!(handle, CropHandle::TopLeft | CropHandle::Top | CropHandle::TopRight) {
        result.top = (start.top + delta.y).clamp(bounds.top, start.bottom - min_height);
    }
    if matches!(handle, CropHandle::TopRight | CropHandle::Right | CropHandle::BottomRight) {
        result.right = (start.right + delta.x).clamp(start.left + min_width, bounds.right);
    }
    if matches!(handle, CropHandle::BottomLeft | CropHandle::Bottom | CropHandle::BottomRight) {
        result.bottom = (start.bottom + delta.y).clamp(start.top + min_height, bounds.bottom);
    }
    result
}

/// What a drag on a selected mark changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MarkHandle {
    Box(CropHandle),
    Start,
    End,
}

pub fn inflate(rect: Rect, by: f32) -> Rect {
    Rect::new(rect.left - by, rect.top - by, rect.right + by, rect.bottom + by)
}

/// Shapes only use their first and last samples; the rest are the path the pointer happened to take.
fn anchors(mark: &Mark) -> Vec<Point> {
    match (mark.tool, mark.points.first(), mark.points.last()) {
        (Tool::Arrow | Tool::Rect | Tool::Oval | Tool::Blackout, Some(first), Some(last)) => vec![*first, *last],
        _ => mark.points.clone(),
    }
}

fn point_bounds(points: &[Point]) -> Rect {
    let first = points.first().copied().unwrap_or_default();
    points
        .iter()
        .fold(Rect::between(first, first), |r, p| Rect::new(r.left.min(p.x), r.top.min(p.y), r.right.max(p.x), r.bottom.max(p.y)))
}

pub fn mark_bounds(mark: &Mark) -> Rect {
    point_bounds(&anchors(mark))
}

fn segment_distance(p: Point, a: Point, b: Point) -> f32 {
    let (dx, dy) = (b.x - a.x, b.y - a.y);
    let length = dx * dx + dy * dy;
    let t = if length > 0.0 { (((p.x - a.x) * dx + (p.y - a.y) * dy) / length).clamp(0.0, 1.0) } else { 0.0 };
    (p.x - (a.x + t * dx)).hypot(p.y - (a.y + t * dy))
}

/// `bounds` is the mark's area (for text, its measured letters) and `tolerance` is in image coordinates.
pub fn mark_hit(mark: &Mark, bounds: Rect, p: Point, tolerance: f32) -> bool {
    let reach = tolerance + mark.thickness.max(1.0) / 2.0;
    let near_path = |points: &[Point]| match points {
        [only] => segment_distance(p, *only, *only) <= reach,
        _ => points.windows(2).any(|w| segment_distance(p, w[0], w[1]) <= reach),
    };
    match mark.tool {
        Tool::Pen | Tool::Highlighter | Tool::Arrow => near_path(&anchors(mark)),
        Tool::Rect => inflate(bounds, reach).contains(p) && !inflate(bounds, -reach).contains(p),
        Tool::Oval => {
            let (rx, ry) = (bounds.width() / 2.0, bounds.height() / 2.0);
            if rx <= 0.0 || ry <= 0.0 {
                return near_path(&anchors(mark));
            }
            let (dx, dy) = ((p.x - bounds.left - rx) / rx, (p.y - bounds.top - ry) / ry);
            (dx.hypot(dy) - 1.0).abs() * rx.min(ry) <= reach
        }
        Tool::Blackout | Tool::Text => inflate(bounds, tolerance).contains(p),
        Tool::Crop | Tool::Dropper | Tool::Select => false,
    }
}

/// Text only moves, arrows have an end to grab at each tip, and everything else scales by its box.
pub fn mark_handles(mark: &Mark, bounds: Rect) -> Vec<(MarkHandle, Point)> {
    match (mark.tool, mark.points.first(), mark.points.last()) {
        (Tool::Text, ..) => Vec::new(),
        (Tool::Arrow, Some(first), Some(last)) => vec![(MarkHandle::Start, *first), (MarkHandle::End, *last)],
        _ => crop_handles(bounds).into_iter().map(|(h, p)| (MarkHandle::Box(h), p)).collect(),
    }
}

pub fn mark_handle_at(mark: &Mark, bounds: Rect, p: Point, tolerance: f32) -> Option<MarkHandle> {
    mark_handles(mark, bounds)
        .into_iter()
        .filter(|(_, h)| (p.x - h.x).abs() <= tolerance && (p.y - h.y).abs() <= tolerance)
        .min_by(|(_, a), (_, b)| (p.x - a.x).hypot(p.y - a.y).total_cmp(&(p.x - b.x).hypot(p.y - b.y)))
        .map(|(handle, _)| handle)
}

/// Apply a total drag delta to the mark as it was at pointer-down.
pub fn dragged_mark(start: &Mark, handle: MarkHandle, delta: Point, image: Rect) -> Mark {
    let mut mark = start.clone();
    mark.points = anchors(start);
    let handle = match handle {
        MarkHandle::Box(handle) => handle,
        MarkHandle::Start | MarkHandle::End => {
            let index = if handle == MarkHandle::Start { 0 } else { mark.points.len().saturating_sub(1) };
            if let Some(p) = mark.points.get_mut(index) {
                *p = Point::new(p.x + delta.x, p.y + delta.y).clamp(image);
            }
            return mark;
        }
    };
    let before = point_bounds(&mark.points);
    // A stroke that ran off the image stays where it is rather than snapping back inside.
    let bounds = Rect::new(
        image.left.min(before.left),
        image.top.min(before.top),
        image.right.max(before.right),
        image.bottom.max(before.bottom),
    );
    let after = drag_crop(before, handle, delta, bounds, 1.0);
    let sx = if before.width() > 0.0 { after.width() / before.width() } else { 1.0 };
    let sy = if before.height() > 0.0 { after.height() / before.height() } else { 1.0 };
    for p in &mut mark.points {
        *p = Point::new(after.left + (p.x - before.left) * sx, after.top + (p.y - before.top) * sy);
    }
    mark
}

pub fn constrained_endpoint(tool: Tool, start: Point, end: Point, shift: bool) -> Point {
    if !shift {
        return end;
    }
    let dx = end.x - start.x;
    let dy = end.y - start.y;
    match tool {
        Tool::Arrow => {
            let step = std::f32::consts::FRAC_PI_4;
            let angle = (dy.atan2(dx) / step).round() * step;
            let length = dx.hypot(dy);
            Point::new(start.x + angle.cos() * length, start.y + angle.sin() * length)
        }
        Tool::Rect | Tool::Oval | Tool::Blackout => {
            let side = dx.abs().max(dy.abs());
            Point::new(start.x + if dx < 0.0 { -side } else { side }, start.y + if dy < 0.0 { -side } else { side })
        }
        _ => end,
    }
}

/// Shift makes a pen/highlighter stroke straight without losing its freehand samples.
/// Call this on the pending stroke for preview and again when committing it.
pub fn constrained_points(tool: Tool, points: &[Point], shift: bool) -> Vec<Point> {
    if !shift || points.len() < 2 {
        return points.to_vec();
    }
    let first = points[0];
    let last = points[points.len() - 1];
    match tool {
        Tool::Pen | Tool::Highlighter => vec![first, last],
        Tool::Arrow | Tool::Rect | Tool::Oval | Tool::Blackout => {
            vec![first, constrained_endpoint(tool, first, last, true)]
        }
        _ => points.to_vec(),
    }
}

/// Most moves append one sample. Rebuild only a constrained preview or the first move after releasing Shift.
pub fn update_stroke_points(live: &mut Vec<Point>, tool: Tool, raw: &[Point], shift: bool) {
    if shift {
        *live = constrained_points(tool, raw, true);
    } else if live.len() + 1 == raw.len() {
        live.push(raw[raw.len() - 1]);
    } else {
        live.clear();
        live.extend_from_slice(raw);
    }
}

mod text_edit;
pub use text_edit::TextEdit;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn freehand_appends_and_shift_release_restores_every_sample() {
        for tool in [Tool::Pen, Tool::Highlighter] {
            let mut raw = vec![Point::new(0.0, 0.0)];
            let mut live = Vec::with_capacity(5000);
            live.extend_from_slice(&raw);
            let allocation = live.as_ptr();
            for n in 1..1000 {
                raw.push(Point::new(n as f32, (n % 7) as f32));
                update_stroke_points(&mut live, tool, &raw, false);
            }
            assert_eq!(live, raw);
            assert_eq!(live.as_ptr(), allocation, "ordinary moves reuse the stroke allocation");
            raw.push(Point::new(1000.0, 2.0));
            update_stroke_points(&mut live, tool, &raw, true);
            assert_eq!(live, [raw[0], raw[raw.len() - 1]]);
            raw.push(Point::new(1001.0, 3.0));
            update_stroke_points(&mut live, tool, &raw, false);
            assert_eq!(live, raw);
        }
    }

    fn mark(tool: Tool) -> Mark {
        Mark {
            tool,
            points: vec![Point::new(10.0, 12.0), Point::new(25.0, 30.0)],
            color: 0x12_34_56,
            thickness: 4.0,
            text: String::new(),
        }
    }

    fn near(a: f32, b: f32) {
        assert!((a - b).abs() < 0.001, "{a} != {b}");
    }

    #[test]
    fn marks_are_hit_on_what_is_drawn() {
        let rect = Mark { tool: Tool::Rect, ..mark(Tool::Rect) };
        let bounds = mark_bounds(&rect);
        assert!(mark_hit(&rect, bounds, Point::new(10.0, 20.0), 1.0));
        assert!(!mark_hit(&rect, bounds, Point::new(17.0, 21.0), 1.0));
        let arrow = mark(Tool::Arrow);
        assert!(mark_hit(&arrow, mark_bounds(&arrow), Point::new(17.5, 21.0), 1.0));
        assert!(!mark_hit(&arrow, mark_bounds(&arrow), Point::new(25.0, 12.0), 1.0));
        let black = mark(Tool::Blackout);
        assert!(mark_hit(&black, mark_bounds(&black), Point::new(17.0, 21.0), 1.0));
    }

    #[test]
    fn shapes_ignore_the_path_the_pointer_took() {
        let mut rect = mark(Tool::Rect);
        rect.points.insert(1, Point::new(500.0, 500.0));
        assert_eq!(mark_bounds(&rect), Rect::new(10.0, 12.0, 25.0, 30.0));
    }

    #[test]
    fn dragging_moves_scales_and_stops_at_the_image() {
        let image = Rect::new(0.0, 0.0, 100.0, 100.0);
        let start = mark(Tool::Pen);
        let moved = dragged_mark(&start, MarkHandle::Box(CropHandle::Move), Point::new(5.0, 6.0), image);
        assert_eq!(moved.points, vec![Point::new(15.0, 18.0), Point::new(30.0, 36.0)]);
        let stopped = dragged_mark(&start, MarkHandle::Box(CropHandle::Move), Point::new(500.0, 0.0), image);
        near(stopped.points[1].x, 100.0);
        let wider = dragged_mark(&start, MarkHandle::Box(CropHandle::Right), Point::new(15.0, 0.0), image);
        assert_eq!(wider.points, vec![Point::new(10.0, 12.0), Point::new(40.0, 30.0)]);
        let tip = dragged_mark(&mark(Tool::Arrow), MarkHandle::End, Point::new(1.0, 2.0), image);
        assert_eq!(tip.points, vec![Point::new(10.0, 12.0), Point::new(26.0, 32.0)]);
    }

    #[test]
    fn mark_edits_and_removals_undo_in_place() {
        let mut model = Model::new(100, 100);
        model.add(mark(Tool::Pen));
        model.add(mark(Tool::Oval));
        let before = model.marks[0].clone();
        model.marks[0].color = 1;
        assert!(model.commit_edit(0, before.clone()));
        assert!(!model.commit_edit(0, model.marks[0].clone()));
        model.remove(0);
        assert_eq!(model.marks.len(), 1);
        assert!(model.undo());
        assert_eq!(model.marks[0].color, 1);
        assert!(model.undo());
        assert_eq!(model.marks[0], before);
        assert!(model.redo() && model.redo());
        assert_eq!(model.marks[0].tool, Tool::Oval);
    }

    #[test]
    fn rect_geometry_normalizes_and_clamps() {
        let bounds = Rect::new(0.0, 0.0, 100.0, 80.0);
        let rect = Rect::between(Point::new(50.0, 70.0), Point::new(-5.0, 10.0));
        assert_eq!(rect.width(), 55.0);
        assert_eq!(rect.height(), 60.0);
        assert_eq!(rect.clamp(bounds), Rect::new(0.0, 10.0, 50.0, 70.0));
        assert!(bounds.contains(Point::new(100.0, 80.0)));
        assert!(!bounds.contains(Point::new(101.0, 80.0)));
        assert_eq!(Point::new(-10.0, 90.0).clamp(bounds), Point::new(0.0, 80.0));
        assert_eq!(Rect::new(5.0, 5.0, 2.0, 2.0).normalized(), Rect::new(2.0, 2.0, 5.0, 5.0));
    }

    #[test]
    fn every_object_round_trips_through_history() {
        for tool in [Tool::Pen, Tool::Highlighter, Tool::Arrow, Tool::Rect, Tool::Oval, Tool::Text, Tool::Blackout] {
            let mut model = Model::new(100, 80);
            let object = mark(tool);
            assert!(!model.changed());
            assert!(!model.undo());
            assert!(!model.redo());
            model.add(object.clone());
            assert!(model.changed() && model.can_undo());
            assert_eq!(model.marks, vec![object.clone()]);
            assert!(model.undo());
            assert!(!model.changed());
            assert!(model.can_redo());
            assert!(model.redo());
            assert_eq!(model.marks, vec![object]);
        }
    }

    #[test]
    fn crop_preserves_objects_and_history_order() {
        let mut model = Model::new(100, 80);
        let object = mark(Tool::Arrow);
        model.add(object.clone());
        let crop = Rect::new(20.0, 20.0, 60.0, 70.0);
        assert!(model.set_crop(crop));
        assert_eq!(model.full, Rect::new(0.0, 0.0, 100.0, 80.0));
        assert_eq!(model.marks, vec![object.clone()]);
        assert!(model.undo());
        assert_eq!(model.crop, model.full);
        assert_eq!(model.marks, vec![object]);
        assert!(model.undo());
        assert!(!model.changed());
        assert!(model.redo());
        assert!(model.redo());
        assert_eq!(model.crop, crop);
        assert_eq!(model.marks.len(), 1);
    }

    #[test]
    fn new_edits_clear_redo_but_noops_do_not() {
        let mut model = Model::new(100, 80);
        model.add(mark(Tool::Pen));
        model.undo();
        assert!(!model.set_crop(model.full));
        assert!(!model.set_crop(Rect::new(10.0, 10.0, 10.0, 20.0)));
        assert!(model.can_redo());
        model.set_crop(Rect::new(0.0, 0.0, 60.0, 60.0));
        assert!(!model.can_redo());
        model.undo();
        assert!(model.can_redo());
        model.add(mark(Tool::Oval));
        assert!(!model.can_redo());
    }

    #[test]
    fn crop_normalizes_clamps_and_restores_full_bounds() {
        let mut model = Model::new(100, 80);
        assert!(model.set_crop(Rect::new(110.0, 70.0, 20.0, -10.0)));
        assert_eq!(model.crop, Rect::new(20.0, 0.0, 100.0, 70.0));
        assert!(model.set_crop(model.full));
        assert!(!model.changed());
        assert!(model.can_undo());
    }

    #[test]
    fn crop_rounds_to_whole_pixels_and_ignores_rounding_noops() {
        let mut model = Model::new(100, 80);
        assert!(model.set_crop(Rect::new(10.4, 20.6, 90.5, 70.4)));
        assert_eq!(model.crop, Rect::new(10.0, 21.0, 91.0, 70.0));
        assert!(!model.set_crop(Rect::new(10.2, 20.9, 91.1, 70.2)));
        assert_eq!(model.undo.len(), 1);
        assert!(model.undo());
        assert_eq!(model.crop, model.full);
        assert!(!model.set_crop(Rect::new(10.1, 20.1, 10.4, 20.4)));
        assert!(model.can_redo());
        assert!(model.redo());
        assert_eq!(model.crop, Rect::new(10.0, 21.0, 91.0, 70.0));
        assert!(model.set_crop(Rect::new(-0.9, -0.8, 100.8, 80.9)));
        assert_eq!(model.crop, model.full);
    }

    #[test]
    fn operation_history_interleaves_objects_and_crop_without_copying_prior_objects() {
        let mut model = Model::new(100, 80);
        let first = mark(Tool::Pen);
        let second = mark(Tool::Blackout);
        let crop = Rect::new(20.0, 20.0, 70.0, 60.0);
        model.add(first.clone());
        model.set_crop(crop);
        model.add(second.clone());
        assert!(matches!(&model.undo[0], Operation::Add(value) if value == &first));
        assert!(matches!(model.undo[1], Operation::Crop { before, after } if before == model.full && after == crop));
        assert!(matches!(&model.undo[2], Operation::Add(value) if value == &second));
        assert!(model.undo());
        assert_eq!(model.marks, vec![first.clone()]);
        assert_eq!(model.crop, crop);
        assert!(model.undo());
        assert_eq!(model.crop, model.full);
        assert_eq!(model.marks, vec![first.clone()]);
        assert!(model.undo());
        assert!(!model.changed());
        assert!(model.redo());
        assert!(model.redo());
        assert!(model.redo());
        assert_eq!(model.marks, vec![first, second]);
        assert_eq!(model.crop, crop);
    }

    #[test]
    fn view_mapping_round_trips_across_zoom_levels() {
        for zoom in [0.1, 0.5, 1.0, 2.0, 5.0] {
            let view = View::new(Point::new(-40.0, 85.0), zoom);
            let point = Point::new(22.0, 54.0);
            let mapped = view.view_to_image(view.image_to_view(point));
            near(point.x, mapped.x);
            near(point.y, mapped.y);
        }
        assert_eq!(View::new(Point::default(), 0.0).zoom, 1.0);
        assert_eq!(View::new(Point::default(), f32::NAN).zoom, 1.0);
    }

    #[test]
    fn fitting_centers_cropped_image_with_original_coordinates() {
        let crop = Rect::new(20.0, 30.0, 120.0, 80.0);
        let view = View::fit(crop, Rect::new(10.0, 20.0, 410.0, 220.0), 2.0);
        assert_eq!(view.zoom, 2.0);
        assert_eq!(view.rect_to_view(crop), Rect::new(110.0, 70.0, 310.0, 170.0));
    }

    #[test]
    fn all_crop_handles_and_interior_hit_test() {
        let crop = Rect::new(10.0, 20.0, 90.0, 80.0);
        for (handle, point) in crop_handles(crop) {
            assert_eq!(crop_hit_test(crop, point, 5.0), Some(handle));
            assert_eq!(crop_hit_test(crop, Point::new(point.x + 1.0, point.y - 1.0), 5.0), Some(handle));
        }
        assert_eq!(crop_hit_test(crop, Point::new(50.0, 50.0), 5.0), Some(CropHandle::Move));
        assert_eq!(crop_hit_test(crop, Point::new(0.0, 0.0), 5.0), None);
    }

    #[test]
    fn each_crop_handle_moves_only_its_edges() {
        let bounds = Rect::new(0.0, 0.0, 100.0, 100.0);
        let crop = Rect::new(20.0, 20.0, 80.0, 80.0);
        for (handle, expected) in [
            (CropHandle::TopLeft, Rect::new(25.0, 30.0, 80.0, 80.0)),
            (CropHandle::Top, Rect::new(20.0, 30.0, 80.0, 80.0)),
            (CropHandle::TopRight, Rect::new(20.0, 30.0, 85.0, 80.0)),
            (CropHandle::Right, Rect::new(20.0, 20.0, 85.0, 80.0)),
            (CropHandle::BottomRight, Rect::new(20.0, 20.0, 85.0, 90.0)),
            (CropHandle::Bottom, Rect::new(20.0, 20.0, 80.0, 90.0)),
            (CropHandle::BottomLeft, Rect::new(25.0, 20.0, 80.0, 90.0)),
            (CropHandle::Left, Rect::new(25.0, 20.0, 80.0, 80.0)),
            (CropHandle::Move, Rect::new(25.0, 30.0, 85.0, 90.0)),
        ] {
            assert_eq!(drag_crop(crop, handle, Point::new(5.0, 10.0), bounds, 1.0), expected);
        }
    }

    #[test]
    fn crop_resize_stops_at_bounds_and_minimum_size() {
        let bounds = Rect::new(0.0, 0.0, 100.0, 100.0);
        let crop = Rect::new(20.0, 20.0, 80.0, 80.0);
        assert_eq!(
            drag_crop(crop, CropHandle::TopLeft, Point::new(-200.0, -200.0), bounds, 5.0),
            Rect::new(0.0, 0.0, 80.0, 80.0)
        );
        assert_eq!(
            drag_crop(crop, CropHandle::TopLeft, Point::new(200.0, 200.0), bounds, 5.0),
            Rect::new(75.0, 75.0, 80.0, 80.0)
        );
        assert_eq!(
            drag_crop(crop, CropHandle::BottomRight, Point::new(-200.0, -200.0), bounds, 5.0),
            Rect::new(20.0, 20.0, 25.0, 25.0)
        );
        assert_eq!(
            drag_crop(crop, CropHandle::BottomRight, Point::new(200.0, 200.0), bounds, 5.0),
            Rect::new(20.0, 20.0, 100.0, 100.0)
        );
        assert_eq!(drag_crop(crop, CropHandle::Move, Point::new(200.0, -200.0), bounds, 5.0), Rect::new(40.0, 0.0, 100.0, 60.0));
    }

    #[test]
    fn shift_straightens_freehand_without_changing_original_samples() {
        let points = vec![Point::new(0.0, 0.0), Point::new(2.0, 8.0), Point::new(10.0, 10.0)];
        for tool in [Tool::Pen, Tool::Highlighter] {
            assert_eq!(constrained_points(tool, &points, true), vec![points[0], points[2]]);
            assert_eq!(constrained_points(tool, &points, false), points);
        }
        assert!(constrained_points(Tool::Pen, &[], true).is_empty());
        assert_eq!(constrained_points(Tool::Pen, &points[..1], true), points[..1]);
    }

    #[test]
    fn shift_arrows_snap_to_45_degrees_in_every_direction() {
        let start = Point::new(4.0, 7.0);
        for (dx, dy, expected_angle) in [
            (10.0, 1.0, 0.0_f32),
            (10.0, 8.0, 45.0),
            (1.0, 10.0, 90.0),
            (-8.0, 10.0, 135.0),
            (-10.0, 1.0, 180.0),
            (-10.0, -8.0, -135.0),
            (1.0, -10.0, -90.0),
            (10.0, -8.0, -45.0),
        ] {
            let end = constrained_endpoint(Tool::Arrow, start, Point::new(start.x + dx, start.y + dy), true);
            let x = end.x - start.x;
            let y = end.y - start.y;
            near(x.hypot(y), dx.hypot(dy));
            near(y.atan2(x).to_degrees().abs(), expected_angle.abs());
        }
    }

    #[test]
    fn shift_shapes_make_square_or_circle_in_all_quadrants() {
        let start = Point::new(20.0, 20.0);
        for tool in [Tool::Rect, Tool::Oval, Tool::Blackout] {
            for (x, y) in [(30.0, 25.0), (10.0, 25.0), (30.0, 15.0), (10.0, 15.0)] {
                let end = Point::new(x, y);
                let constrained = constrained_endpoint(tool, start, end, true);
                near((constrained.x - start.x).abs(), (constrained.y - start.y).abs());
                assert_eq!((constrained.x - start.x).signum(), (end.x - start.x).signum());
                assert_eq!((constrained.y - start.y).signum(), (end.y - start.y).signum());
                assert_eq!(constrained_endpoint(tool, start, end, false), end);
            }
        }
    }

    #[test]
    fn shift_blackout_constrains_the_completed_points_to_a_square() {
        let points = [Point::new(20.0, 20.0), Point::new(30.0, 25.0)];
        assert_eq!(constrained_points(Tool::Blackout, &points, true), vec![Point::new(20.0, 20.0), Point::new(30.0, 30.0)]);
        assert_eq!(constrained_points(Tool::Blackout, &points, false), points);
    }
}
