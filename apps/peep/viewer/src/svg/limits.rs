//! What a hostile SVG could exhaust, found before it is parsed (`chained_depth`) or drawn (`fits_in_memory`). usvg
//! and resvg recurse without a limit along masks, clip paths, and patterns that refer to each other, and resvg holds
//! a bitmap for every open layer; running out of stack or memory ends the whole app.
use resvg::{
    tiny_skia::Transform,
    usvg::{ClipPath, Group, ImageKind, Mask, Node, Paint, Tree, roxmltree},
};

/// The most memory drawing one bitmap may hold in layers: two of the largest resvg opens for a full-size bitmap
/// (`super::MAX_PIXELS`, 25 times over) and room for their masks, as in zoomed-in art inside a clipped group.
const MAX_LAYER_BYTES: u64 = 1024 * 1024 * 1024;
const RGBA_BYTES: f32 = 4.0;
/// resvg cuts a layer to a rectangle five times as wide and as high as the bitmap it draws (`max_filter_bbox`).
const LAYER_REACH: f32 = 5.0;
/// Pixels resvg adds to a layer's width and height for antialiasing (`render_layer`).
const LAYER_MARGIN: f32 = 4.0;

/// Elements drawn from wherever something refers to them, so a chain of them nests.
const REFERRED: &[&str] = &["mask", "clipPath", "pattern", "marker", "filter"];

/// The most levels that masks, clip paths, and the like in `xml` could nest by referring to each other: the depths of
/// all that hold a reference themselves, added up. usvg limits plain nesting on its own, and refuses what isn't XML.
pub(super) fn chained_depth(xml: &str) -> usize {
    let options = roxmltree::ParsingOptions { allow_dtd: true, ..Default::default() };
    let Ok(doc) = roxmltree::Document::parse_with_options(xml, options) else { return 0 };
    /// An element of `REFERRED`: its level in the document, how many levels it holds, and whether it refers to another.
    struct Referred {
        level: usize,
        levels: usize,
        refers: bool,
    }
    let mut referred: Vec<Referred> = Vec::new();
    // Each node's level and the innermost `referred` around it, by node id; a parent's id is lower than its children's.
    let mut places: Vec<(usize, Option<usize>)> = Vec::new();
    let mut deepest = 0;
    let mut images_of_elements = 0;
    // A style sheet can give any element a reference.
    let mut styled = false;
    for node in doc.descendants() {
        let (level, mut around) = node.parent().map_or((0, None), |parent| {
            let (level, around) = places[parent.id().get_usize()];
            (level + 1, around)
        });
        deepest = deepest.max(level);
        if node.is_text() {
            styled |= node.parent().is_some_and(|p| p.tag_name().name() == "style") && node.text().is_some_and(refers);
        }
        if REFERRED.contains(&node.tag_name().name()) {
            around = Some(referred.len());
            referred.push(Referred { level, levels: 0, refers: false });
        }
        let points_away =
            node.attributes().any(|a| refers(a.value()) || (a.name() == "href" && a.value().trim_start().starts_with('#')));
        if points_away && node.tag_name().name() == "feImage" {
            images_of_elements += 1;
        }
        if let Some(around) = around {
            let around = &mut referred[around];
            around.levels = around.levels.max(level - around.level + 1);
            around.refers |= points_away;
        }
        places.push((level, around));
    }
    // An feImage draws an element from anywhere in the document.
    images_of_elements * deepest + referred.iter().filter(|r| r.refers || styled).map(|r| r.levels).sum::<usize>()
}

/// Whether a style or attribute value refers to an element of the document: `url(#id)`, spaces and quotes allowed.
fn refers(value: &str) -> bool {
    value.split("url(").skip(1).any(|rest| rest.trim_start_matches([' ', '\t', '\n', '\r', '"', '\'']).starts_with('#'))
}

/// Whether drawing `tree` under `transform` into a bitmap of `size` pixels keeps its layers within `MAX_LAYER_BYTES`.
pub(super) fn fits_in_memory(tree: &Tree, transform: Transform, size: (u32, u32)) -> bool {
    Drawing::new(size.0 as f32, size.1 as f32).group(tree.root(), transform, 0)
}

/// One bitmap being drawn into, in pixels, and the largest layer resvg opens for it. Each method follows one of
/// resvg's own (`render.rs`, `clip.rs`, `mask.rs`, `path.rs`, and `image.rs`) with `held` bytes of layers already
/// open, never counts less than resvg allocates, and is false as soon as that passes `MAX_LAYER_BYTES`.
#[derive(Clone, Copy)]
struct Drawing {
    width: f32,
    height: f32,
    widest: f32,
    highest: f32,
}

impl Drawing {
    fn new(width: f32, height: f32) -> Drawing {
        Drawing { width, height, widest: width * LAYER_REACH, highest: height * LAYER_REACH }
    }

    fn bytes(&self) -> u64 {
        (self.width * self.height * RGBA_BYTES) as u64
    }

    fn nodes(&self, group: &Group, transform: Transform, held: u64) -> bool {
        group.children().iter().all(|node| match node {
            Node::Group(group) => self.group(group, transform, held),
            Node::Text(text) => self.group(text.flattened(), transform, held),
            Node::Path(path) => {
                let paints = [path.fill().map(|f| f.paint()), path.stroke().map(|s| s.paint())];
                paints.into_iter().flatten().all(|paint| self.paint(paint, transform, held))
            }
            Node::Image(image) => match image.kind() {
                // Drawn into a bitmap as big as this one, which starts over with its own largest layer.
                ImageKind::SVG(tree) => {
                    let held = held + self.bytes();
                    held <= MAX_LAYER_BYTES && Drawing::new(self.width, self.height).group(tree.root(), transform, held)
                }
                // Decoded pictures have their own budget (`source.rs`).
                _ => true,
            },
        })
    }

    fn group(&self, group: &Group, transform: Transform, held: u64) -> bool {
        let transform = transform.pre_concat(group.transform());
        if !group.should_isolate() {
            return self.nodes(group, transform, held);
        }
        let Some(bounds) = group.layer_bounding_box().transform(transform) else { return true };
        // A filtered group is drawn unrotated, where the largest layer can be as wide as both sides together.
        let (widest, highest) = if group.filters().is_empty() {
            (self.widest, self.highest)
        } else {
            (self.widest + self.highest, self.widest + self.highest)
        };
        let layer = Drawing {
            width: (bounds.width().ceil() + LAYER_MARGIN).min(widest),
            height: (bounds.height().ceil() + LAYER_MARGIN).min(highest),
            widest,
            highest,
        };
        let held = held + layer.bytes();
        // A filter keeps the result of each step, and works on a copy or two.
        let steps = group.filters().iter().map(|f| f.primitives().len() as u64 + 2).max().unwrap_or(0);
        held + steps * layer.bytes() <= MAX_LAYER_BYTES
            && layer.nodes(group, transform, held)
            && group.clip_path().is_none_or(|clip| layer.clip(clip, held))
            && group.mask().is_none_or(|mask| layer.mask(mask, transform, held))
    }

    /// Clip paths and masks are drawn into a bitmap as big as the layer they cut, and held as a one-byte mask too.
    fn cut(&self, held: u64) -> u64 {
        held + self.bytes() + self.bytes() / RGBA_BYTES as u64
    }

    fn clip(&self, clip: &ClipPath, held: u64) -> bool {
        let held = self.cut(held);
        held <= MAX_LAYER_BYTES && self.clip_nodes(clip.root(), held) && clip.clip_path().is_none_or(|clip| self.clip(clip, held))
    }

    /// Only a clip path inside a clip path opens another bitmap; the shapes are filled with one color.
    fn clip_nodes(&self, group: &Group, held: u64) -> bool {
        group.children().iter().all(|node| match node {
            Node::Text(text) => self.clip_nodes(text.flattened(), held),
            Node::Group(group) => match group.clip_path() {
                Some(clip) => {
                    let held = held + self.bytes();
                    held <= MAX_LAYER_BYTES && self.clip_nodes(group, held) && self.clip(clip, held)
                }
                None => self.clip_nodes(group, held),
            },
            Node::Path(_) | Node::Image(_) => true,
        })
    }

    fn mask(&self, mask: &Mask, transform: Transform, held: u64) -> bool {
        let held = self.cut(held);
        held <= MAX_LAYER_BYTES
            && self.nodes(mask.root(), transform, held)
            && mask.mask().is_none_or(|mask| self.mask(mask, transform, held))
    }

    fn paint(&self, paint: &Paint, transform: Transform, held: u64) -> bool {
        let Paint::Pattern(pattern) = paint else { return true };
        // resvg draws one tile at the pattern's scale, whatever its size, with this drawing's largest layer.
        let (sx, sy) = transform.pre_concat(pattern.transform()).get_scale();
        let tile =
            Drawing { width: (pattern.rect().width() * sx).round(), height: (pattern.rect().height() * sy).round(), ..*self };
        let held = held.saturating_add(tile.bytes());
        held <= MAX_LAYER_BYTES && tile.nodes(pattern.root(), Transform::from_scale(sx, sy), held)
    }
}

#[cfg(test)]
#[path = "limits_tests.rs"]
mod tests;
