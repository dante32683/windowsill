use quick_xml::{
    NsReader,
    encoding::Decoder,
    events::{BytesStart, Event},
    name::ResolveResult,
};
// Ported ToastPictures safety limit: reject pictures larger than 4 MiB.
pub const MAX_PICTURE_BYTES: usize = 4 * 1024 * 1024;
pub fn picture_path(xml: &str) -> Option<String> {
    let mut reader = NsReader::from_str(xml);
    let mut depth = 0usize;
    let mut roots = 0usize;
    let mut source = None;
    let mut found = false;
    loop {
        let decoder = reader.decoder();
        let (namespace, event) = reader.read_resolved_event().ok()?;
        let unbound = matches!(namespace, ResolveResult::Unbound);
        match event {
            Event::Start(e) => {
                if depth == 0 {
                    roots += 1;
                }
                depth += 1;
                if unbound && e.name().as_ref() == b"image" && !found {
                    let (is_logo, src) = logo_source(&e, decoder)?;
                    if is_logo {
                        found = true;
                        source = src;
                    }
                }
            }
            Event::Empty(e) => {
                if depth == 0 {
                    roots += 1;
                }
                if unbound && e.name().as_ref() == b"image" && !found {
                    let (is_logo, src) = logo_source(&e, decoder)?;
                    if is_logo {
                        found = true;
                        source = src;
                    }
                }
            }
            Event::End(_) => {
                depth = depth.checked_sub(1)?;
            }
            Event::Eof => break,
            Event::Text(t) if depth == 0 && !t.as_ref().iter().all(u8::is_ascii_whitespace) => {
                return None;
            }
            _ => {}
        }
    }
    if depth != 0 || roots != 1 {
        return None;
    }
    local_file_path(source?.trim())
}
// Preserve the first appLogoOverride even when it has no src. Malformed
// attributes reject the payload for both Start and Empty elements.
fn logo_source(element: &BytesStart<'_>, decoder: Decoder) -> Option<(bool, Option<String>)> {
    let mut placement = None;
    let mut source = None;
    for attribute in element.attributes() {
        let attribute = attribute.ok()?;
        let value = attribute
            .decode_and_unescape_value(decoder)
            .ok()?
            .into_owned();
        match attribute.key.as_ref() {
            b"placement" => placement = Some(value),
            b"src" => source = Some(value),
            _ => {}
        }
    }
    Some((placement.as_deref() == Some("appLogoOverride"), source))
}
fn local_file_path(s: &str) -> Option<String> {
    if s.starts_with("\\\\") || s.starts_with("//") {
        return None;
    }
    let b = s.as_bytes();
    if b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/')
    {
        return Some(s.replace('/', "\\"));
    }
    let rest = if s
        .get(..8)
        .is_some_and(|p| p.eq_ignore_ascii_case("file:///"))
    {
        &s[8..]
    } else {
        return None;
    };
    let b = rest.as_bytes();
    if b.len() < 3 || !b[0].is_ascii_alphabetic() || b[1] != b':' || b[2] != b'/' {
        return None;
    }
    let mut decoded = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let h = std::str::from_utf8(b.get(i + 1..i + 3)?).ok()?;
            decoded.push(u8::from_str_radix(h, 16).ok()?);
            i += 3;
        } else {
            decoded.push(b[i]);
            i += 1;
        }
    }
    Some(String::from_utf8(decoded).ok()?.replace('/', "\\"))
}
pub fn is_picture(bytes: &[u8]) -> bool {
    bytes.starts_with(&[0x89, 0x50, 0x4e, 0x47])
        || bytes.starts_with(&[0xff, 0xd8, 0xff])
        || bytes.starts_with(b"GIF8")
        || bytes.starts_with(b"BM")
        || (bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP")
}
