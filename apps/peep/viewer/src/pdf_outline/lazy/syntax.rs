//! PDF object syntax (ISO 32000-1, 7.2 and 7.3) for the lazy reader (`super`): one object at a time from a byte slice,
//! built as `lopdf`'s `Object` so the walk reads it exactly as it reads `lopdf`'s own. Nothing here recurses:
//! arrays and dictionaries nest on an explicit stack of at most `MAX_NESTING` levels, and one object holds at most
//! `MAX_VALUES` values, so a hostile object costs time and memory in proportion to its bytes and no more.
//!
//! Every read checks its index, so a slice cut anywhere gives `Fail::Short` (the caller reads a longer window and
//! tries again; a `Cursor::whole` slice's end ends the last token instead) and malformed bytes give `Fail::Bad`;
//! nothing panics.

use lopdf::{Dictionary, Object, ObjectId, StringFormat};

/// The deepest nesting of arrays and dictionaries kept. Real files nest a handful of levels; `lopdf`'s own parser
/// stops at 100 (`reader::MAX_NESTING_DEPTH`).
pub(super) const MAX_NESTING: usize = 64;
/// The most values one object may hold by default, containers included. A page tree node, a name tree leaf, or an
/// object stream's header holds thousands at most. A reader may set fewer (`Cursor::limit`).
pub(super) const MAX_VALUES: usize = 1 << 20;

#[derive(Debug, PartialEq)]
pub(super) enum Fail {
    /// The slice ended inside the object: a longer window may hold it.
    Short,
    /// Not what the syntax allows here.
    Bad(&'static str),
}

pub(super) type Parsed<T> = Result<T, Fail>;

/// A position in a slice of the file.
pub(super) struct Cursor<'a> {
    bytes: &'a [u8],
    pub at: usize,
    /// The values `value` has built, in all its calls on this cursor.
    pub built: usize,
    /// The most values this cursor builds (`MAX_VALUES` unless `limit` set fewer).
    max_values: usize,
    /// Whether the slice is all the data there is (`whole`), so its end ends a token instead of cutting one.
    whole: bool,
}

/// A token of the object syntax. Words are keywords and anything else made of regular characters (`R`, `obj`,
/// `stream`, `true`, junk).
#[derive(Debug, PartialEq)]
enum Token<'a> {
    Integer(i64),
    Real(f32),
    Name(Vec<u8>),
    String(Vec<u8>, StringFormat),
    ArrayStart,
    ArrayEnd,
    DictStart,
    DictEnd,
    Word(&'a [u8]),
}

/// A container being filled: its values so far, and for a dictionary the key read before its value.
enum Open {
    Array(Vec<Object>),
    Dict(Dictionary, Option<Vec<u8>>),
}

fn is_white(byte: u8) -> bool {
    matches!(byte, b'\0' | b'\t' | b'\n' | b'\x0C' | b'\r' | b' ')
}

fn is_delimiter(byte: u8) -> bool {
    matches!(byte, b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%')
}

fn is_regular(byte: u8) -> bool {
    !is_white(byte) && !is_delimiter(byte)
}

fn hex_digit(byte: u8) -> Option<u8> {
    (byte as char).to_digit(16).map(|digit| digit as u8)
}

impl<'a> Cursor<'a> {
    pub fn new(bytes: &'a [u8], at: usize) -> Cursor<'a> {
        Cursor { bytes, at, built: 0, max_values: MAX_VALUES, whole: false }
    }

    /// The same cursor on a slice that holds all the data: an object stream's last member may end at its end with a
    /// bare number or keyword, which a window cut there couldn't tell from a longer one.
    pub fn whole(self) -> Cursor<'a> {
        Cursor { whole: true, ..self }
    }

    /// The same cursor building at most `max_values` values in all.
    pub fn limit(self, max_values: usize) -> Cursor<'a> {
        Cursor { max_values: max_values.min(MAX_VALUES), ..self }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.at).copied()
    }

    fn next_byte(&mut self) -> Parsed<u8> {
        let byte = self.peek().ok_or(Fail::Short)?;
        self.at += 1;
        Ok(byte)
    }

    /// Skips white space and comments.
    pub fn skip_space(&mut self) {
        while let Some(byte) = self.peek() {
            if is_white(byte) {
                self.at += 1;
            } else if byte == b'%' {
                while self.peek().is_some_and(|byte| byte != b'\r' && byte != b'\n') {
                    self.at += 1;
                }
            } else {
                return;
            }
        }
    }

    /// Whether `word` comes next (after white space), as a whole word; consumes it if so. A slice that ends before the
    /// word could end is `Short`.
    pub fn eat_word(&mut self, word: &[u8]) -> Parsed<bool> {
        self.skip_space();
        let rest = &self.bytes[self.at.min(self.bytes.len())..];
        let found = match rest.get(word.len()) {
            // The byte after the word decides whether it is the whole word.
            Some(&after) => rest.starts_with(word) && !is_regular(after),
            // Whole data ends here, so the word is there only if it is all that is left.
            None if self.whole => rest == word,
            // A window cut here may hold the word, or a longer one, once longer.
            None if word.starts_with(rest) => return Err(Fail::Short),
            None => false,
        };
        if found {
            self.at += word.len();
        }
        Ok(found)
    }

    /// The regular characters from here on, which must end before the slice does.
    fn run(&mut self) -> Parsed<&'a [u8]> {
        let start = self.at;
        while let Some(byte) = self.peek() {
            if !is_regular(byte) {
                return Ok(&self.bytes[start..self.at]);
            }
            self.at += 1;
        }
        if self.whole { Ok(&self.bytes[start..]) } else { Err(Fail::Short) }
    }

    fn token(&mut self) -> Parsed<Token<'a>> {
        self.skip_space();
        match self.next_byte()? {
            b'/' => self.name().map(Token::Name),
            b'(' => self.literal().map(|bytes| Token::String(bytes, StringFormat::Literal)),
            b'<' if self.peek() == Some(b'<') => {
                self.at += 1;
                Ok(Token::DictStart)
            }
            b'<' => self.hex().map(|bytes| Token::String(bytes, StringFormat::Hexadecimal)),
            b'>' if self.next_byte()? == b'>' => Ok(Token::DictEnd),
            b'[' => Ok(Token::ArrayStart),
            b']' => Ok(Token::ArrayEnd),
            byte if byte.is_ascii_digit() || matches!(byte, b'+' | b'-' | b'.') => {
                self.at -= 1;
                self.number()
            }
            byte if is_regular(byte) => {
                self.at -= 1;
                self.run().map(Token::Word)
            }
            _ => Err(Fail::Bad("a delimiter out of place")),
        }
    }

    /// A name after its `/`, with `#xx` escapes decoded (7.3.5).
    fn name(&mut self) -> Parsed<Vec<u8>> {
        let raw = self.run()?;
        let mut name = Vec::with_capacity(raw.len());
        let mut i = 0;
        while let Some(&byte) = raw.get(i) {
            let escaped = (byte == b'#').then(|| Some(hex_digit(*raw.get(i + 1)?)? << 4 | hex_digit(*raw.get(i + 2)?)?));
            match escaped.flatten() {
                Some(decoded) => {
                    name.push(decoded);
                    i += 3;
                }
                None => {
                    name.push(byte);
                    i += 1;
                }
            }
        }
        Ok(name)
    }

    /// A literal string after its `(` (7.3.4.2): balanced parentheses, backslash escapes, and each end of line read
    /// as a line feed.
    fn literal(&mut self) -> Parsed<Vec<u8>> {
        let mut out = Vec::new();
        let mut depth = 1usize;
        loop {
            match self.next_byte()? {
                b'\\' => match self.next_byte()? {
                    b'n' => out.push(b'\n'),
                    b'r' => out.push(b'\r'),
                    b't' => out.push(b'\t'),
                    b'b' => out.push(b'\x08'),
                    b'f' => out.push(b'\x0C'),
                    // A backslash at the end of a line continues the string on the next.
                    b'\r' => {
                        if self.peek() == Some(b'\n') {
                            self.at += 1;
                        }
                    }
                    b'\n' => {}
                    digit @ b'0'..=b'7' => {
                        let mut value = u32::from(digit - b'0');
                        for _ in 0..2 {
                            match self.peek() {
                                Some(next @ b'0'..=b'7') => {
                                    value = value * 8 + u32::from(next - b'0');
                                    self.at += 1;
                                }
                                _ => break,
                            }
                        }
                        // A high-order overflow is ignored (7.3.4.2).
                        out.push(value as u8);
                    }
                    // `\(`, `\)`, `\\`, and an unknown escape, whose backslash is ignored.
                    other => out.push(other),
                },
                b'(' => {
                    depth += 1;
                    out.push(b'(');
                }
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        return Ok(out);
                    }
                    out.push(b')');
                }
                b'\r' => {
                    if self.peek() == Some(b'\n') {
                        self.at += 1;
                    }
                    out.push(b'\n');
                }
                byte => out.push(byte),
            }
        }
    }

    /// A hexadecimal string after its `<` (7.3.4.3): white space ignored, and an odd last digit read as if a 0
    /// followed it.
    fn hex(&mut self) -> Parsed<Vec<u8>> {
        let mut out = Vec::new();
        let mut high: Option<u8> = None;
        loop {
            match self.next_byte()? {
                b'>' => {
                    out.extend(high.map(|high| high << 4));
                    return Ok(out);
                }
                byte if is_white(byte) => {}
                byte => {
                    let digit = hex_digit(byte).ok_or(Fail::Bad("a hexadecimal string with a non-hex character"))?;
                    match high.take() {
                        Some(high) => out.push(high << 4 | digit),
                        None => high = Some(digit),
                    }
                }
            }
        }
    }

    /// An integer or a real (7.3.3). An integer too big for `i64` reads as a real, as it would in a reader that
    /// keeps every number as a float.
    fn number(&mut self) -> Parsed<Token<'a>> {
        let raw = self.run()?;
        let text = std::str::from_utf8(raw).map_err(|_| Fail::Bad("a number that isn't ASCII"))?;
        if !raw.contains(&b'.')
            && let Ok(integer) = text.parse::<i64>()
        {
            return Ok(Token::Integer(integer));
        }
        // Some writers put `--5` or `5.`; a real reads what it can.
        let trimmed = text.trim_start_matches(['+', '-']);
        let negative = text.len() - trimmed.len() > 0 && text.starts_with('-');
        match trimmed.parse::<f32>() {
            Ok(real) if trimmed.bytes().all(|b| b.is_ascii_digit() || b == b'.') => {
                Ok(Token::Real(if negative { -real } else { real }))
            }
            _ => Err(Fail::Bad("a malformed number")),
        }
    }

    /// After an integer `number`: whether a generation and `R` follow, making it a reference (7.3.10); consumes them
    /// if so.
    fn reference_after(&mut self, number: i64) -> Parsed<Option<ObjectId>> {
        let Ok(number) = u32::try_from(number) else { return Ok(None) };
        let start = self.at;
        let found = (|| {
            self.skip_space();
            let digits = self.run()?;
            if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
                return Ok(None);
            }
            // All ASCII digits, so the text is UTF-8; a generation past `u16` is no reference.
            let Some(generation) = std::str::from_utf8(digits).ok().and_then(|g| g.parse::<u16>().ok()) else {
                return Ok(None);
            };
            Ok(self.eat_word(b"R")?.then_some((number, generation)))
        })();
        if !matches!(found, Ok(Some(_))) {
            self.at = start;
        }
        // A slice cut inside the lookahead may still hold a reference once longer.
        found
    }

    /// The header of an indirect object (7.3.10): its number, its generation, and `obj`.
    pub fn object_header(&mut self) -> Parsed<ObjectId> {
        let number = match self.token()? {
            Token::Integer(number) => u32::try_from(number).map_err(|_| Fail::Bad("an object number out of range"))?,
            _ => return Err(Fail::Bad("no object number where an object should start")),
        };
        let generation = match self.token()? {
            Token::Integer(generation) => u16::try_from(generation).map_err(|_| Fail::Bad("a generation out of range"))?,
            _ => return Err(Fail::Bad("no generation after an object number")),
        };
        if !self.eat_word(b"obj")? {
            return Err(Fail::Bad("no `obj` after an object's number"));
        }
        Ok((number, generation))
    }

    /// One whole value, containers and all.
    pub fn value(&mut self) -> Parsed<Object> {
        let mut open: Vec<Open> = Vec::new();
        loop {
            let done = match self.token()? {
                Token::Integer(number) => match self.reference_after(number)? {
                    Some(id) => Object::Reference(id),
                    None => Object::Integer(number),
                },
                Token::Real(real) => Object::Real(real),
                Token::Name(name) => Object::Name(name),
                Token::String(bytes, format) => Object::String(bytes, format),
                Token::ArrayStart | Token::DictStart if open.len() >= MAX_NESTING => {
                    return Err(Fail::Bad("nested past the reader's limit"));
                }
                Token::ArrayStart => {
                    open.push(Open::Array(Vec::new()));
                    continue;
                }
                Token::DictStart => {
                    open.push(Open::Dict(Dictionary::new(), None));
                    continue;
                }
                Token::ArrayEnd => match open.pop() {
                    Some(Open::Array(items)) => Object::Array(items),
                    _ => return Err(Fail::Bad("a `]` that closes nothing")),
                },
                // A key left without a value is dropped, as lenient readers do.
                Token::DictEnd => match open.pop() {
                    Some(Open::Dict(dict, _)) => Object::Dictionary(dict),
                    _ => return Err(Fail::Bad("a `>>` that closes nothing")),
                },
                Token::Word(b"true") => Object::Boolean(true),
                Token::Word(b"false") => Object::Boolean(false),
                Token::Word(b"null") => Object::Null,
                Token::Word(_) => return Err(Fail::Bad("a keyword where a value should be")),
            };
            self.built += 1;
            if self.built > self.max_values {
                return Err(Fail::Bad("an object with more values than the reader keeps"));
            }
            match open.last_mut() {
                None => return Ok(done),
                Some(Open::Array(items)) => items.push(done),
                Some(Open::Dict(dict, key)) => match (key.take(), done) {
                    (Some(key), value) => dict.set(key, value),
                    (None, Object::Name(name)) => *key = Some(name),
                    (None, _) => return Err(Fail::Bad("a dictionary key that isn't a name")),
                },
            }
        }
    }

    /// An unsigned integer token, for cross-reference tables and object stream headers.
    pub fn unsigned(&mut self) -> Parsed<u64> {
        match self.token()? {
            Token::Integer(number) => u64::try_from(number).map_err(|_| Fail::Bad("a negative count or offset")),
            _ => Err(Fail::Bad("no number where one should be")),
        }
    }

    /// After a stream's dictionary: whether `stream` and its end of line follow (7.3.8.1), and where its data starts.
    pub fn stream_start(&mut self) -> Parsed<Option<usize>> {
        if !self.eat_word(b"stream")? {
            return Ok(None);
        }
        // CR LF or LF by the standard; a lone CR from some writers is taken too.
        match self.next_byte()? {
            b'\r' if self.peek() == Some(b'\n') => self.at += 1,
            b'\r' | b'\n' => {}
            _ => self.at -= 1,
        }
        Ok(Some(self.at))
    }
}
