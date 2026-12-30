use super::{super::source::parse_svg, *};

fn tree(inside: &str) -> Tree {
    let xml = format!("<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"100\" height=\"100\">{inside}</svg>");
    parse_svg(xml.as_bytes(), None).unwrap()
}

fn fits(inside: &str, scale: f32, size: u32) -> bool {
    fits_in_memory(&tree(inside), Transform::from_scale(scale, scale), (size, size))
}

const SHAPE: &str = "<rect width=\"100\" height=\"100\"/>";

fn nested(levels: usize, open: &str, inside: &str) -> String {
    format!("{}{inside}{}", open.repeat(levels), "</g>".repeat(levels))
}

#[test]
fn ordinary_layers_fit() {
    assert!(fits(SHAPE, 20.0, 2048));
    assert!(fits(&nested(8, "<g opacity=\"0.9\">", SHAPE), 20.0, 2048));
    let clipped = format!("<clipPath id=\"c\">{SHAPE}</clipPath><g clip-path=\"url(#c)\">{SHAPE}</g>");
    assert!(fits(&clipped, 20.0, 2048));
}

/// 100 bitmaps of 16 MiB: each kind of layer that resvg holds while it draws what is inside.
#[test]
fn every_kind_of_nested_layer_counts() {
    let (scale, size) = (20.0, 2048);
    let faded = nested(100, "<g opacity=\"0.9\">", SHAPE);
    assert!(!fits(&faded, scale, size));
    assert!(!fits(&format!("<mask id=\"m\">{faded}</mask><g mask=\"url(#m)\">{SHAPE}</g>"), scale, size));
    let pattern = format!("<pattern id=\"p\" width=\"1\" height=\"1\">{faded}</pattern>");
    assert!(!fits(&format!("{pattern}<rect width=\"100\" height=\"100\" fill=\"url(#p)\"/>"), scale, size));
    for (kind, attribute) in [("mask", "mask"), ("clipPath", "clip-path")] {
        let chain: String =
            (0..100).map(|i| format!("<{kind} id=\"k{i}\" {attribute}=\"url(#k{})\">{SHAPE}</{kind}>", i + 1)).collect();
        assert!(!fits(&format!("{chain}<g {attribute}=\"url(#k0)\">{SHAPE}</g>"), scale, size), "{kind}");
    }
}

#[test]
fn a_layer_reaching_past_the_bitmap_counts_up_to_resvgs_own_limit() {
    // Zoomed in 100 times, one layer is cut to 25 bitmaps; three such nested pass the budget, but not for a small bitmap.
    let three = nested(3, "<g opacity=\"0.9\">", SHAPE);
    assert!(!fits(&three, 100.0, 2048));
    assert!(fits(&three, 100.0, 512));
}

#[test]
fn chains_count_only_what_refers_to_something() {
    let depth = |inside: &str| chained_depth(&format!("<svg xmlns=\"http://www.w3.org/2000/svg\">{inside}</svg>"));
    assert_eq!(depth("<clipPath id=\"a\"><g><rect/></g></clipPath><g clip-path=\"url(#a)\"/>"), 0);
    assert_eq!(depth("<clipPath id=\"a\"><g><rect clip-path=\"url( '#b')\"/></g></clipPath>"), 3);
    assert_eq!(depth("<mask id=\"a\" style=\"mask:url(#b)\"/><mask id=\"b\"><g/></mask>"), 1);
    assert_eq!(depth("<style>.x{mask:url(#b)}</style><mask id=\"a\"/><mask id=\"b\"><g/></mask>"), 3);
    assert_eq!(depth("<style>@font-face{src:url(data:font/woff2;base64,AA)}</style><mask id=\"a\"/>"), 0);
    assert_eq!(depth("<filter id=\"f\"><feImage href=\"#g\"/></filter>"), 2 + 3);
}
