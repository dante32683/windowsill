use crate::plan::Format;
use anyhow::{Result, bail};
use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd, html};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::path::Path;

pub fn convert(input: &str, target: Format) -> Result<String> {
    let mut bytes = Vec::new();
    write_to(input, target, &mut bytes)?;
    Ok(String::from_utf8(bytes)?)
}

/// Stream expanded text to disk and compare a second rendering through a fixed-size read buffer.
/// A space expands fivefold in Markdown; keeping two expanded Strings made two 100 MB jobs
/// retain about 1.72 GB. This path retains the source and parser state, with no expanded copy.
pub(crate) fn write_validated(input: &str, target: Format, path: &Path) -> Result<()> {
    let file = std::fs::File::create(path)?;
    let mut output = BufWriter::new(file);
    write_to(input, target, &mut output)?;
    output.flush()?;
    output.get_ref().sync_all()?;
    drop(output);
    let mut compare = Compare(BufReader::new(std::fs::File::open(path)?));
    write_to(input, target, &mut compare)?;
    let mut extra = [0];
    anyhow::ensure!(compare.0.read(&mut extra)? == 0, "text validation failed");
    Ok(())
}

struct Compare<R>(R);
impl<R: BufRead> Write for Compare<R> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let mut remaining = bytes;
        while !remaining.is_empty() {
            let actual = self.0.fill_buf()?;
            let count = actual.len().min(remaining.len());
            if count == 0 || actual[..count] != remaining[..count] {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "text validation failed",
                ));
            }
            self.0.consume(count);
            remaining = &remaining[count..];
        }
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn write_to(input: &str, target: Format, out: &mut impl Write) -> Result<()> {
    match target {
        Format::Html => {
            html::write_html_io(out, Parser::new_ext(input, Options::all()))?;
            Ok(())
        }
        Format::Txt => {
            let mut newline = false;
            for event in Parser::new_ext(input, Options::all()) {
                match event {
                    Event::Text(t)
                    | Event::Code(t)
                    | Event::InlineMath(t)
                    | Event::DisplayMath(t) => {
                        out.write_all(t.as_bytes())?;
                        newline = t.ends_with('\n');
                    }
                    Event::SoftBreak | Event::HardBreak | Event::Rule => {
                        out.write_all(b"\n")?;
                        newline = true;
                    }
                    Event::End(
                        TagEnd::Paragraph
                        | TagEnd::Heading(_)
                        | TagEnd::Item
                        | TagEnd::CodeBlock
                        | TagEnd::TableRow,
                    ) => {
                        if !newline {
                            out.write_all(b"\n")?;
                            newline = true;
                        }
                    }
                    Event::End(TagEnd::TableCell) => {
                        out.write_all(b"\t")?;
                        newline = false;
                    }
                    Event::TaskListMarker(done) => {
                        out.write_all(if done { b"[x] " } else { b"[ ] " })?;
                        newline = false;
                    }
                    Event::Start(Tag::Image { dest_url, .. }) => {
                        write!(out, "[image: {dest_url}] ")?;
                        newline = false;
                    }
                    _ => (),
                }
            }
            Ok(())
        }
        Format::Md => {
            // Escape every ASCII punctuation mark CommonMark permits escaping.
            // Hard breaks preserve plain-text line boundaries; entities preserve tabs/spaces.
            for line in input.split_inclusive('\n') {
                for c in line.trim_end_matches(['\r', '\n']).chars() {
                    if c == ' ' {
                        out.write_all(b"&#32;")?;
                    } else if c == '\t' {
                        out.write_all(b"&#9;")?;
                    } else {
                        if c.is_ascii_punctuation() {
                            out.write_all(b"\\")?;
                        }
                        out.write_all(c.encode_utf8(&mut [0; 4]).as_bytes())?;
                    }
                }
                if line.ends_with('\n') {
                    out.write_all(b"\n\n")?;
                }
            }
            Ok(())
        }
        _ => bail!("unsupported text target"),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn markdown_and_escape() {
        assert_eq!(
            convert("# Title\n\n**Hello** `world`", Format::Txt).unwrap(),
            "Title\nHello world\n"
        );
        let md = convert("# <a> *raw* & hi", Format::Md).unwrap();
        let html = convert(&md, Format::Html).unwrap();
        assert!(html.contains("# &lt;a&gt; *raw* &amp; hi"));
    }
    #[test]
    fn streaming_output_matches_existing_text_and_validates_large_expansion() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("output");
        for target in [Format::Txt, Format::Md, Format::Html] {
            let input = "# Title\n\n**Hi**\t café & [link](https://example.com)\n";
            write_validated(input, target, &path).unwrap();
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                convert(input, target).unwrap()
            );
        }
        let spaces = " ".repeat(1024 * 1024);
        write_validated(&spaces, Format::Md, &path).unwrap();
        assert_eq!(
            std::fs::metadata(path).unwrap().len(),
            5 * spaces.len() as u64
        );
    }

    #[test]
    fn streaming_validation_rejects_changed_or_truncated_bytes() {
        for actual in [b"wrong".as_slice(), b"righ"] {
            let mut compare = Compare(io::Cursor::new(actual));
            assert!(compare.write_all(b"right").is_err());
        }
    }
}
