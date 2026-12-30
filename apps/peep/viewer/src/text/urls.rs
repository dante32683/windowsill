//! Finding the links in a line of text: http, https, and mailto URLs, without trailing punctuation.
use std::{collections::HashMap, ops::Range};
use windows::Win32::Graphics::DirectWrite::DWRITE_TEXT_RANGE;

/// Keep URL ranges for at most the same number of logical text lines as the row-layout cache.
pub(super) const URL_CACHE_ROWS: usize = super::ROW_CACHE;

/// A line's URL ranges, found once per line and kept for at most `URL_CACHE_ROWS` lines. Lines with no links are kept
/// too (an empty `Vec` doesn't allocate): every wrapped row asks for its whole line's links, so a 180 KB line with
/// none was scanned again for each of its rows on every frame, 50 to 300 ms a wheel frame on a JSON Lines transcript
/// (Peep's log, 2026-11-29).
pub(super) fn cached_urls<'a>(cache: &'a mut HashMap<usize, Vec<Range<usize>>>, line: usize, text: &str) -> &'a [Range<usize>] {
    if !cache.contains_key(&line) && cache.len() >= URL_CACHE_ROWS {
        cache.clear();
    }
    cache.entry(line).or_insert_with(|| urls(text))
}

/// The links of one wrapped row: each URL range that reaches into the bytes `row` of `text`, as a DirectWrite
/// UTF-16 range within the row and its index among the line's URLs.
pub(super) fn row_links(text: &str, urls: &[Range<usize>], row: Range<usize>) -> Vec<(DWRITE_TEXT_RANGE, usize)> {
    let first = urls.partition_point(|url| url.end <= row.start);
    urls.iter()
        .enumerate()
        .skip(first)
        .take_while(|(_, url)| url.start < row.end)
        .map(|(index, url)| {
            let (s, e) = (url.start.max(row.start), url.end.min(row.end));
            (
                DWRITE_TEXT_RANGE {
                    startPosition: text[row.start..s].encode_utf16().count() as u32,
                    length: text[s..e].encode_utf16().count() as u32,
                },
                index,
            )
        })
        .collect()
}

/// Byte ranges in a logical line. Detection runs during drawing, never in a pointer handler.
pub(super) fn urls(text: &str) -> Vec<Range<usize>> {
    let mut found = Vec::new();
    let mut offset = 0;
    while offset < text.len() {
        let rest = &text[offset..];
        let prefix = ["https://", "http://", "mailto:"]
            .into_iter()
            .find(|prefix| rest.get(..prefix.len()).is_some_and(|s| s.eq_ignore_ascii_case(prefix)));
        let boundary = text[..offset]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_alphanumeric() && !matches!(c, '_' | '+' | '-' | '.' | ':' | '/' | '@'));
        if let Some(prefix) = prefix.filter(|_| boundary) {
            let run = rest.find(|c: char| c.is_whitespace() || matches!(c, '\'' | '"' | '<' | '>')).unwrap_or(rest.len());
            let mut end = run;
            let mut excess_closing = rest[..end]
                .bytes()
                .filter(|&b| b == b')')
                .count()
                .saturating_sub(rest[..end].bytes().filter(|&b| b == b'(').count());
            while end > prefix.len() {
                match rest.as_bytes()[end - 1] {
                    b'.' | b',' | b';' => end -= 1,
                    b')' if excess_closing > 0 => {
                        end -= 1;
                        excess_closing -= 1;
                    }
                    _ => break,
                }
            }
            if end > prefix.len() {
                found.push(offset..offset + end);
            }
            offset += run;
        } else {
            offset += rest.chars().next().unwrap().len_utf8();
        }
    }
    found
}
