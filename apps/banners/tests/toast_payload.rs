use banners::toast_payload::*;
fn toast(image: &str) -> String {
    format!(
        "<toast><visual><binding template='ToastGeneric'><text>Instagram</text><text>Hi</text>{image}</binding></visual></toast>"
    )
}
#[test]
fn local_logo_override_is_the_picture() {
    for (source, expected) in [
        (
            r"C:\Users\me\Notification Resources\a.tmp",
            r"C:\Users\me\Notification Resources\a.tmp",
        ),
        ("file:///C:/Users/me/a.png", r"C:\Users\me\a.png"),
    ] {
        assert_eq!(
            Some(expected.into()),
            picture_path(&toast(&format!(
                "<image placement='appLogoOverride' src='{source}' hint-crop='none'/>"
            )))
        );
    }
}
#[test]
fn anything_else_has_no_picture() {
    for image in [
        r"<image src='C:\a.png'/>",
        r"<image placement='hero' src='C:\a.png'/>",
        "<image placement='appLogoOverride'/>",
        "<image placement='appLogoOverride' src='https://example.com/a.png'/>",
        "<image placement='appLogoOverride' src='ms-appx:///a.png'/>",
        r"<image placement='appLogoOverride' src='\\server\share\a.png'/>",
        "",
    ] {
        assert_eq!(None, picture_path(&toast(image)), "{image}");
    }
}
#[test]
fn malformed_xml_has_no_picture() {
    assert_eq!(None, picture_path("<toast><visual>"));
}
#[test]
fn only_known_image_formats_count() {
    for (bytes, expected) in [
        (vec![0x89, 0x50, 0x4e, 0x47, 0x0d], true),
        (vec![0xff, 0xd8, 0xff, 0xe0], true),
        (
            vec![0x52, 0x49, 0x46, 0x46, 0, 0, 0, 0, 0x57, 0x45, 0x42, 0x50],
            true,
        ),
        (
            vec![0x52, 0x49, 0x46, 0x46, 0, 0, 0, 0, 0x57, 0x41, 0x56, 0x45],
            false,
        ),
        (vec![0x3c, 0x68, 0x74, 0x6d, 0x6c], false),
        (vec![], false),
    ] {
        assert_eq!(expected, is_picture(&bytes));
    }
}

#[test]
fn start_and_empty_images_keep_the_same_first_logo_policy() {
    for ending in ["/>", "></image>"] {
        let image = format!(r"<image placement='appLogoOverride' src='C:\a.png'{ending}");
        assert_eq!(picture_path(&toast(&image)), Some(r"C:\a.png".into()));
        let missing_first = format!("<image placement='appLogoOverride'{ending}{image}");
        assert_eq!(picture_path(&toast(&missing_first)), None);
        let malformed = format!("<image placement='appLogoOverride' src='&bad;'{ending}");
        assert_eq!(picture_path(&toast(&malformed)), None);
    }
}
