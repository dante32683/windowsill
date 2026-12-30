//! JSON shown formatted: a minified `.json` file or a JSON Lines file (`.jsonl`, one value per line) whose lines run
//! long is laid out one member per line with two-space indents, as PowerToys' source preview (which Peep replaces)
//! does with its "Try to format the source for preview" option for JSON and XML. Files that already read well, with
//! no line over `FORMAT_ABOVE_CHARS`, stay as they are, so their line numbers still match the file.
//!
//! The formatter walks the text once without building a tree: it re-indents around the brackets, commas, and colons
//! outside strings and copies strings and numbers through unchanged, so key order and number spellings stay the
//! file's own. It refuses anything that doesn't look like JSON (a top-level scalar, a comment, a bracket that doesn't
//! match) and the text then shows as written. A huge string, such as a base64 image, shows only its start
//! (`ELIDE_ABOVE_CHARS`), since thousands of wrapped rows of it bury the rest of the file.

use crate::facts;

/// A JSON file is formatted only when one of its lines is longer than this many characters. A chosen width: about
/// twice what a card shows on a row, so hand-written files are left alone and minified ones are not.
const FORMAT_ABOVE_CHARS: usize = 200;
/// A string longer than this many characters shows only its first `ELIDED_KEEP_CHARS`, then how many were left
/// out. Chosen so ordinary text values (messages, paths, code) show whole while encoded blobs don't.
const ELIDE_ABOVE_CHARS: usize = 4096;
const ELIDED_KEEP_CHARS: usize = 1024;
/// Nesting deeper than this is refused (shown as written): each level adds an indent to every line inside it.
const MAX_DEPTH: usize = 128;
/// The formatted text may grow to this many times the input, plus `GROWTH_SLACK` bytes, before the file is shown as
/// written instead; indents are what grow it, and ordinary JSON grows by under a half.
const MAX_GROWTH: usize = 3;
const GROWTH_SLACK: usize = 64 * 1024;
const INDENT: &str = "  ";

/// How a JSON file holds its values.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Shape {
    /// One document (`.json`); several values one after another are laid out one after another too.
    Document,
    /// JSON Lines: one value per line, each formatted on its own, and a line that isn't JSON kept as written.
    Lines,
}

/// The shape a file's extension promises, if it is a JSON format.
pub(crate) fn shape(ext: &str) -> Option<Shape> {
    match ext.to_ascii_lowercase().as_str() {
        "json" | "geojson" | "har" => Some(Shape::Document),
        "jsonl" | "ndjson" => Some(Shape::Lines),
        _ => None,
    }
}

/// Formatted text, with what the line-number gutter shows.
pub(crate) struct Formatted {
    pub text: String,
    /// Lines in the file as written, for the title row's facts.
    pub file_lines: usize,
    /// For JSON Lines, the file's line number on the first row of each value and 0 on the rows that continue it, so
    /// the gutter keeps the file's numbering. None for a document, whose formatted lines are numbered in order.
    pub labels: Option<Vec<u32>>,
}

/// `text` formatted, or None when it already reads well or doesn't look like JSON. `cut` means the text ends
/// mid-file (the viewer's read cap), so an unfinished last value is still formatted as far as it goes.
pub(crate) fn format(text: &str, shape: Shape, cut: bool) -> Option<Formatted> {
    let lines = || text.lines().flat_map(|line| line.split('\r'));
    if !lines().any(|line| line.len() > FORMAT_ABOVE_CHARS && line.chars().count() > FORMAT_ABOVE_CHARS) {
        return None;
    }
    let file_lines = lines().count();
    let budget = text.len() * MAX_GROWTH + GROWTH_SLACK;
    let mut out = String::with_capacity(text.len() + text.len() / 2);
    match shape {
        Shape::Document => {
            values(text, &mut out, cut, budget).ok()?;
            Some(Formatted { text: out, file_lines, labels: None })
        }
        Shape::Lines => {
            let mut labels = Vec::new();
            let mut formatted_any = false;
            for (index, line) in lines().enumerate() {
                let start = out.len();
                let last = index + 1 == file_lines;
                if !line.trim().is_empty() && values(line, &mut out, cut && last, budget).is_ok() {
                    formatted_any = true;
                } else {
                    out.truncate(start);
                    out.push_str(line);
                }
                if out.len() > budget {
                    return None;
                }
                labels.push(index as u32 + 1);
                labels.extend(std::iter::repeat_n(0, out[start..].matches('\n').count()));
                out.push('\n');
            }
            out.pop();
            formatted_any.then_some(Formatted { text: out, file_lines, labels: Some(labels) })
        }
    }
}

/// Why `values` gave up: the text isn't JSON as far as the formatter can tell, or formatting it would grow too big.
#[derive(Debug)]
struct Refused;

/// Formats the JSON values in `src` onto `out`, one after another. Each must be an object or an array.
fn values(src: &str, out: &mut String, cut: bool, budget: usize) -> Result<(), Refused> {
    let bytes = src.as_bytes();
    // The closing bracket each open container expects.
    let mut open: Vec<u8> = Vec::new();
    let mut finished = 0usize;
    let mut i = 0;
    loop {
        i = skip_space(bytes, i);
        let Some(&b) = bytes.get(i) else { break };
        if out.len() > budget {
            return Err(Refused);
        }
        match b {
            b'{' | b'[' => {
                if open.is_empty() && finished > 0 {
                    out.push('\n');
                }
                let close = if b == b'{' { b'}' } else { b']' };
                let next = skip_space(bytes, i + 1);
                if bytes.get(next) == Some(&close) {
                    out.push(char::from(b));
                    out.push(char::from(close));
                    i = next + 1;
                    finished += usize::from(open.is_empty());
                    continue;
                }
                if open.len() >= MAX_DEPTH {
                    return Err(Refused);
                }
                out.push(char::from(b));
                open.push(close);
                new_line(out, open.len());
                i += 1;
            }
            b'}' | b']' => {
                if open.pop() != Some(b) {
                    return Err(Refused);
                }
                new_line(out, open.len());
                out.push(char::from(b));
                i += 1;
                finished += usize::from(open.is_empty());
            }
            b',' if !open.is_empty() => {
                out.push(',');
                new_line(out, open.len());
                i += 1;
            }
            b':' if open.last() == Some(&b'}') => {
                out.push_str(": ");
                i += 1;
            }
            b'"' if !open.is_empty() => match string_end(bytes, i) {
                Some(end) => {
                    push_string(&src[i..end], out);
                    i = end;
                }
                None if cut => {
                    out.push_str(&src[i..]);
                    i = bytes.len();
                }
                None => return Err(Refused),
            },
            _ if !open.is_empty() && is_scalar_byte(b) => {
                let end = bytes[i..].iter().position(|&c| !is_scalar_byte(c)).map_or(bytes.len(), |n| i + n);
                out.push_str(&src[i..end]);
                i = end;
            }
            _ => return Err(Refused),
        }
    }
    // Nothing at all, or a value left open in a file that wasn't cut short.
    if (finished == 0 && open.is_empty()) || (!open.is_empty() && !cut) {
        return Err(Refused);
    }
    Ok(())
}

/// JSON's whitespace: space, tab, line feed, carriage return (RFC 8259, section 2).
fn skip_space(bytes: &[u8], from: usize) -> usize {
    bytes[from.min(bytes.len())..]
        .iter()
        .position(|b| !matches!(b, b' ' | b'\t' | b'\n' | b'\r'))
        .map_or(bytes.len(), |n| from + n)
}

/// The bytes of numbers, `true`, `false`, and `null`.
fn is_scalar_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'+' | b'.')
}

/// The byte just past the string that opens at `start` (a quote), or None when it never closes.
fn string_end(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = start + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'"' => return Some(i + 1),
            _ => i += 1,
        }
    }
    None
}

/// Copies a quoted string, or its start and how much was left out when it is longer than `ELIDE_ABOVE_CHARS`.
fn push_string(quoted: &str, out: &mut String) {
    let inner = &quoted[1..quoted.len() - 1];
    if inner.len() <= ELIDE_ABOVE_CHARS {
        out.push_str(quoted);
        return;
    }
    let total = inner.chars().count();
    if total <= ELIDE_ABOVE_CHARS {
        out.push_str(quoted);
        return;
    }
    let keep = inner.char_indices().nth(ELIDED_KEEP_CHARS).map_or(inner.len(), |(at, _)| at);
    let left_out = facts::group((total - ELIDED_KEEP_CHARS) as u64);
    out.push('"');
    out.push_str(&inner[..keep]);
    out.push_str(&format!("\u{2026} ({left_out} more characters)\""));
}

fn new_line(out: &mut String, depth: usize) {
    out.push('\n');
    for _ in 0..depth {
        out.push_str(INDENT);
    }
}

#[cfg(test)]
mod tests;
