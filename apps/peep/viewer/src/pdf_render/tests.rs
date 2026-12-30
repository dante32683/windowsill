//! Saved markup shows through the card's own page renderer (`crates/preview-card/docs/canvas.md`, section 13.10,
//! steps 1 to 3): marks written by `markup::pdf::save` are drawn by `RenderPageToDeviceContext`, each at its spot,
//! and a blacked-out page, made from this renderer's own picture of it, shows black under the box.

use super::*;
use lopdf::{Document, Object, Stream, dictionary};
use markup::model::{Mark, Model, Point, Tool};

/// A one-page Letter PDF with nothing on it, its media box `media` and rotation `rotate`.
fn blank_pdf(media: [i64; 4], rotate: i64) -> Vec<u8> {
    page_pdf(media, rotate, "")
}

/// A one-page PDF drawing `content` (operators in default user space).
fn page_pdf(media: [i64; 4], rotate: i64, content: &str) -> Vec<u8> {
    let mut doc = Document::with_version("1.7");
    let pages_id = doc.new_object_id();
    let content = doc.add_object(Stream::new(dictionary! {}, content.as_bytes().to_vec()));
    let mut page = dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => media.iter().map(|v| Object::Integer(*v)).collect::<Vec<_>>(),
        "Contents" => content,
    };
    if rotate != 0 {
        page.set("Rotate", rotate);
    }
    let page = doc.add_object(page);
    doc.objects
        .insert(pages_id, Object::Dictionary(dictionary! { "Type" => "Pages", "Kids" => vec![page.into()], "Count" => 1 }));
    let catalog = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
    doc.trailer.set("Root", catalog);
    let mut bytes = Vec::new();
    doc.save_to(&mut bytes).unwrap();
    bytes
}

fn mark(tool: Tool, points: &[(f32, f32)], color: u32, thickness: f32) -> Mark {
    Mark { tool, points: points.iter().map(|&(x, y)| Point::new(x, y)).collect(), color, thickness, text: String::new() }
}

/// (r, g, b) of the rendered pixel at page point (`x`, `y`) of a page shown `shown_w` points wide.
fn at(image: &PageImage, shown_w: f32, x: f32, y: f32) -> (u8, u8, u8) {
    let k = image.width as f32 / shown_w;
    let (px, py) = ((x * k) as usize, (y * k) as usize);
    let i = (py * image.width as usize + px) * 4;
    (image.bgra[i + 2], image.bgra[i + 1], image.bgra[i])
}

fn reddish((r, g, b): (u8, u8, u8)) -> bool {
    r > 180 && g < 120 && b < 120
}

/// Saves `model`'s marks into `original` (a Black out's page drawn by `render_page` from the original, as the card's
/// save does) and renders the saved page 612 pixels wide.
fn render_saved(original: Vec<u8>, model: &Model, name: &str) -> PageImage {
    let dir = tempfile::tempdir().unwrap();
    let before = dir.path().join("before.pdf");
    std::fs::write(&before, &original).unwrap();
    let render = |index: u32, width: u32, _: u32| {
        let image = render_page(&before, index, width).map_err(|e| e.to_string())?;
        Ok(markup::pdf::PagePixels { width: image.width, height: image.height, bgra: image.bgra })
    };
    let saved = markup::pdf::save(original, &[(0, model)], &render).unwrap();
    let path = dir.path().join(name);
    std::fs::write(&path, saved).unwrap();
    render_page(&path, 0, 612).unwrap()
}

fn blackish((r, g, b): (u8, u8, u8)) -> bool {
    r < 40 && g < 40 && b < 40
}

#[test]
fn a_blacked_out_page_shows_black_under_the_box_and_the_rest_of_the_page_as_it_was() {
    // SAFETY: COM for this test thread; S_FALSE when it already has it.
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    // A red band across the page from y 100 to 200 as shown (user space 592 to 692), half of it under the box.
    let original = page_pdf([0, 0, 612, 792], 0, "1 0 0 rg 0 592 612 100 re f");
    let mut model = Model::new(612, 792);
    model.marks = vec![mark(Tool::Blackout, &[(0., 80.), (300., 220.)], 0, 4.)];
    let image = render_saved(original, &model, "blacked.pdf");
    assert!(blackish(at(&image, 612., 150., 150.)), "under the box {:?}", at(&image, 612., 150., 150.));
    assert!(reddish(at(&image, 612., 450., 150.)), "the band beside it {:?}", at(&image, 612., 450., 150.));
    assert_eq!(at(&image, 612., 450., 500.), (255, 255, 255), "paper");
}

#[test]
fn a_blacked_out_turned_page_comes_back_upright_with_the_box_where_it_was_drawn() {
    // SAFETY: COM for this test thread; S_FALSE when it already has it.
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    // Letter turned a quarter, shown 792 x 612; the red square sits at user (0..100, 0..100), which shows at the top
    // left (shown x = user y, shown y = user x).
    let original = page_pdf([0, 0, 612, 792], 90, "1 0 0 rg 0 0 100 100 re f");
    let mut model = Model::new(792, 612);
    model.marks = vec![mark(Tool::Blackout, &[(400., 300.), (500., 400.)], 0, 4.)];
    let image = render_saved(original, &model, "blacked-turned.pdf");
    assert!(image.width > image.height, "the page stays turned as it showed");
    assert!(reddish(at(&image, 792., 50., 50.)), "the page's own red {:?}", at(&image, 792., 50., 50.));
    assert!(blackish(at(&image, 792., 450., 350.)), "under the box {:?}", at(&image, 792., 450., 350.));
    assert_eq!(at(&image, 792., 650., 500.), (255, 255, 255));
}

#[test]
fn saved_marks_show_at_their_spots_through_the_cards_renderer() {
    // SAFETY: COM for this test thread; S_FALSE when it already has it.
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let red = 0xee3333;
    let mut model = Model::new(612, 792);
    model.marks = vec![
        mark(Tool::Pen, &[(100., 100.), (200., 100.)], red, 8.),
        mark(Tool::Rect, &[(100., 300.), (300., 400.)], red, 8.),
        mark(Tool::Oval, &[(350., 300.), (550., 400.)], red, 8.),
        mark(Tool::Arrow, &[(100., 500.), (400., 500.)], red, 8.),
        mark(Tool::Highlighter, &[(100., 600.), (400., 600.)], 0x3399ff, 24.),
    ];
    let mut text = mark(Tool::Text, &[(100., 680.)], 0x000000, 28.);
    text.text = "Zoë 日本語".to_owned();
    model.marks.push(text);
    let image = render_saved(blank_pdf([0, 0, 612, 792], 0), &model, "marks.pdf");
    assert!(reddish(at(&image, 612., 150., 100.)), "pen {:?}", at(&image, 612., 150., 100.));
    assert!(reddish(at(&image, 612., 100., 350.)), "rectangle's left edge {:?}", at(&image, 612., 100., 350.));
    assert_eq!(at(&image, 612., 200., 350.), (255, 255, 255), "inside the rectangle stays paper");
    assert!(reddish(at(&image, 612., 450., 300.)), "oval's top {:?}", at(&image, 612., 450., 300.));
    assert!(reddish(at(&image, 612., 250., 500.)), "arrow's shaft {:?}", at(&image, 612., 250., 500.));
    assert!(reddish(at(&image, 612., 395., 500.)), "arrow's head {:?}", at(&image, 612., 395., 500.));
    // The highlighter is blue at 35% over white: lighter than the swatch, clearly blue, and see-through.
    let (r, g, b) = at(&image, 612., 250., 600.);
    assert!(b > 240 && r < 220 && r > 120 && g > 150, "highlighter {:?}", (r, g, b));
    // The text's ink is somewhere in its first line.
    let inked = (100..300).any(|x| (682..705).any(|y| at(&image, 612., x as f32, y as f32).0 < 100));
    assert!(inked, "no text ink");
}

#[test]
fn a_mark_on_a_rotated_page_shows_where_it_was_drawn() {
    // SAFETY: COM for this test thread; S_FALSE when it already has it.
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    // Letter turned a quarter: shown 792 wide by 612 tall. Render width 612 is the shown width scaled by 612/792.
    let mut model = Model::new(792, 612);
    model.marks = vec![mark(Tool::Rect, &[(50., 50.), (250., 150.)], 0xee3333, 8.)];
    let image = render_saved(blank_pdf([0, 0, 612, 792], 90), &model, "rotated.pdf");
    assert!(image.width > image.height, "the page renders turned");
    assert!(reddish(at(&image, 792., 50., 100.)), "left edge {:?}", at(&image, 792., 50., 100.));
    assert!(reddish(at(&image, 792., 150., 50.)), "top edge {:?}", at(&image, 792., 150., 50.));
    assert_eq!(at(&image, 792., 400., 400.), (255, 255, 255));
}
