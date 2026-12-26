//! JSON: used for settings, statistics and RPC.
//!
//! Accepts what RapidJSON accepts and writes the same bytes, so files stay identical when a user
//! switches between Transmission versions.

use std::borrow::Cow;

use tr_base::strings::to_utf8;

use crate::{Map, Variant};

/// How deep lists and maps can be nested.
const MAX_DEPTH: usize = 63;

/// How much of the input an error message quotes.
const CONTEXT_LEN: usize = 16;

/// The discriminants are RapidJSON's error codes, which appear in messages.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[repr(u8)]
pub enum Problem {
    #[error("Invalid value.")]
    ValueInvalid = 3,
    #[error("Missing a name for object member.")]
    ObjectMissingName = 4,
    #[error("Missing a colon after a name of object member.")]
    ObjectMissingColon = 5,
    #[error("Missing a comma or '}}' after an object member.")]
    ObjectMissingCommaOrBrace = 6,
    #[error("Missing a comma or ']' after an array element.")]
    ArrayMissingCommaOrBracket = 7,
    #[error("Incorrect hex digit after \\u escape in string.")]
    StringHexInvalid = 8,
    #[error("The surrogate pair in string is invalid.")]
    StringSurrogateInvalid = 9,
    #[error("Invalid escape character in string.")]
    StringEscapeInvalid = 10,
    #[error("Missing a closing quotation mark in string.")]
    StringMissingQuote = 11,
    #[error("Invalid encoding in string.")]
    StringEncodingInvalid = 12,
    #[error("Number too big to be stored in double.")]
    NumberTooBig = 13,
    #[error("Miss fraction part in number.")]
    NumberMissingFraction = 14,
    #[error("Miss exponent in number.")]
    NumberMissingExponent = 15,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("No content")]
    Empty,
    #[error("Max stack depth reached; unable to continue parsing")]
    TooDeep,
    #[error(
        "Couldn't parse JSON at position {position} '{context}': {problem} ({code})",
        code = *problem as u8
    )]
    Syntax {
        position: usize,
        context: String,
        problem: Problem,
    },
}

/// Parses the value at the start of `input`. Data after it is ignored.
///
/// UTF-8, UTF-16 and UTF-32 are detected, with or without a byte order mark.
pub fn parse(input: &[u8]) -> Result<Variant, Error> {
    parse_prefix(input).map(|(value, _)| value)
}

/// Like [`parse`], and also returns how many bytes of UTF-8 text were read.
pub fn parse_prefix(input: &[u8]) -> Result<(Variant, usize), Error> {
    let (text, offset) = decode(input);
    let mut parser = Parser {
        input: &text,
        position: 0,
        depth: 0,
    };
    parser.skip_spaces();
    if parser.peek() == 0 {
        return Err(Error::Empty);
    }
    let value = parser.value()?;
    Ok((value, parser.position + offset))
}

/// Converts the input to UTF-8. Also returns the length of a UTF-8 byte order mark.
///
/// Without a mark, the encoding is guessed from which of the first four bytes are zero.
fn decode(input: &[u8]) -> (Cow<'_, [u8]>, usize) {
    fn utf16(bytes: &[u8], read: fn([u8; 2]) -> u16) -> Vec<u8> {
        let units = bytes.as_chunks().0.iter().map(|unit| read(*unit));
        encode(char::decode_utf16(units).map(Result::ok))
    }

    fn utf32(bytes: &[u8], read: fn([u8; 4]) -> u32) -> Vec<u8> {
        encode(
            bytes
                .as_chunks()
                .0
                .iter()
                .map(|unit| char::from_u32(read(*unit))),
        )
    }

    /// Invalid characters become 0xFF, which the parser rejects.
    fn encode(chars: impl Iterator<Item = Option<char>>) -> Vec<u8> {
        let mut out = Vec::new();
        for ch in chars {
            match ch {
                Some(ch) => out.extend(ch.encode_utf8(&mut [0; 4]).as_bytes()),
                None => out.push(0xFF),
            }
        }
        out
    }

    let Some(&[a, b, c, d]) = input.first_chunk::<4>() else {
        return (input.into(), 0);
    };
    match (a, b, c, d) {
        (0, 0, 0xFE, 0xFF) => (utf32(&input[4..], u32::from_be_bytes).into(), 0),
        (0xFF, 0xFE, 0, 0) => (utf32(&input[4..], u32::from_le_bytes).into(), 0),
        (0xFE, 0xFF, _, _) => (utf16(&input[2..], u16::from_be_bytes).into(), 0),
        (0xFF, 0xFE, _, _) => (utf16(&input[2..], u16::from_le_bytes).into(), 0),
        (0xEF, 0xBB, 0xBF, _) => (input[3..].into(), 3),
        (0, 0, 0, 1..) => (utf32(input, u32::from_be_bytes).into(), 0),
        (0, 1.., 0, 1..) => (utf16(input, u16::from_be_bytes).into(), 0),
        (1.., 0, 0, 0) => (utf32(input, u32::from_le_bytes).into(), 0),
        (1.., 0, 1.., 0) => (utf16(input, u16::from_le_bytes).into(), 0),
        _ => (input.into(), 0),
    }
}

struct Parser<'a> {
    input: &'a [u8],
    position: usize,
    depth: usize,
}

impl Parser<'_> {
    /// The current byte, or zero at the end.
    fn peek(&self) -> u8 {
        self.input.get(self.position).copied().unwrap_or(0)
    }

    fn consume(&mut self, byte: u8) -> bool {
        let found = self.peek() == byte;
        self.position += usize::from(found);
        found
    }

    fn skip_spaces(&mut self) {
        while matches!(self.peek(), b' ' | b'\n' | b'\r' | b'\t') {
            self.position += 1;
        }
    }

    fn skip_digits(&mut self) -> bool {
        let begin = self.position;
        while self.peek().is_ascii_digit() {
            self.position += 1;
        }
        self.position > begin
    }

    fn error(&self, problem: Problem) -> Error {
        let begin = self.position.min(self.input.len());
        let end = (begin + CONTEXT_LEN).min(self.input.len());
        let context = String::from_utf8_lossy(&self.input[begin..end]).into_owned();
        Error::Syntax {
            position: begin,
            context,
            problem,
        }
    }

    fn value(&mut self) -> Result<Variant, Error> {
        match self.peek() {
            b'n' => self.word(b"null", Variant::Null),
            b't' => self.word(b"true", Variant::Bool(true)),
            b'f' => self.word(b"false", Variant::Bool(false)),
            b'"' => self.string().map(Variant::Bytes),
            b'{' => self.nested(Self::object),
            b'[' => self.nested(Self::array),
            _ => self.number(),
        }
    }

    fn word(&mut self, word: &[u8], value: Variant) -> Result<Variant, Error> {
        if word.iter().all(|byte| self.consume(*byte)) {
            Ok(value)
        } else {
            Err(self.error(Problem::ValueInvalid))
        }
    }

    fn nested(
        &mut self,
        parse: impl FnOnce(&mut Self) -> Result<Variant, Error>,
    ) -> Result<Variant, Error> {
        if self.depth == MAX_DEPTH {
            return Err(Error::TooDeep);
        }
        self.position += 1;
        self.depth += 1;
        self.skip_spaces();
        let value = parse(self)?;
        self.depth -= 1;
        Ok(value)
    }

    fn array(&mut self) -> Result<Variant, Error> {
        let mut list = Vec::new();
        if self.consume(b']') {
            return Ok(Variant::List(list));
        }
        loop {
            list.push(self.value()?);
            self.skip_spaces();
            if self.consume(b']') {
                return Ok(Variant::List(list));
            }
            if !self.consume(b',') {
                return Err(self.error(Problem::ArrayMissingCommaOrBracket));
            }
            self.skip_spaces();
        }
    }

    fn object(&mut self) -> Result<Variant, Error> {
        let mut map = Map::new();
        if self.consume(b'}') {
            return Ok(Variant::Map(map));
        }
        loop {
            if self.peek() != b'"' {
                return Err(self.error(Problem::ObjectMissingName));
            }
            let key = to_utf8(&self.string()?);
            self.skip_spaces();
            if !self.consume(b':') {
                return Err(self.error(Problem::ObjectMissingColon));
            }
            self.skip_spaces();
            let value = self.value()?;
            map.insert(key, value);
            self.skip_spaces();
            if self.consume(b'}') {
                return Ok(Variant::Map(map));
            }
            if !self.consume(b',') {
                return Err(self.error(Problem::ObjectMissingCommaOrBrace));
            }
            self.skip_spaces();
        }
    }

    fn string(&mut self) -> Result<Vec<u8>, Error> {
        self.position += 1;
        let mut out = Vec::new();
        loop {
            match self.peek() {
                b'"' => {
                    self.position += 1;
                    return Ok(out);
                }
                b'\\' => {
                    self.position += 1;
                    self.escape(&mut out)?;
                }
                0 => return Err(self.error(Problem::StringMissingQuote)),
                1..0x20 => return Err(self.error(Problem::StringEncodingInvalid)),
                0x20..0x80 => {
                    out.push(self.peek());
                    self.position += 1;
                }
                _ => {
                    let rest = &self.input[self.position..];
                    let len = (2..=4)
                        .find(|len| {
                            rest.get(..*len)
                                .is_some_and(|ch| std::str::from_utf8(ch).is_ok())
                        })
                        .ok_or_else(|| self.error(Problem::StringEncodingInvalid))?;
                    out.extend(&rest[..len]);
                    self.position += len;
                }
            }
        }
    }

    fn escape(&mut self, out: &mut Vec<u8>) -> Result<(), Error> {
        let byte = match self.peek() {
            byte @ (b'"' | b'\\' | b'/') => byte,
            b'b' => 0x08,
            b'f' => 0x0C,
            b'n' => b'\n',
            b'r' => b'\r',
            b't' => b'\t',
            b'u' => {
                self.position += 1;
                let ch = self.unicode_escape()?;
                out.extend(ch.encode_utf8(&mut [0; 4]).as_bytes());
                return Ok(());
            }
            _ => return Err(self.error(Problem::StringEscapeInvalid)),
        };
        self.position += 1;
        out.push(byte);
        Ok(())
    }

    /// Parses the digits after `\u`, and a second escape if they are half of a pair.
    fn unicode_escape(&mut self) -> Result<char, Error> {
        let mut units = vec![self.hex4()?];
        if (0xD800..0xDC00).contains(&units[0]) {
            if !self.consume(b'\\') || !self.consume(b'u') {
                return Err(self.error(Problem::StringSurrogateInvalid));
            }
            units.push(self.hex4()?);
        }
        match char::decode_utf16(units).next() {
            Some(Ok(ch)) => Ok(ch),
            _ => Err(self.error(Problem::StringSurrogateInvalid)),
        }
    }

    fn hex4(&mut self) -> Result<u16, Error> {
        let mut value = 0;
        for _ in 0..4 {
            let digit = char::from(self.peek())
                .to_digit(16)
                .ok_or_else(|| self.error(Problem::StringHexInvalid))?;
            value = value * 16 + digit as u16;
            self.position += 1;
        }
        Ok(value)
    }

    fn number(&mut self) -> Result<Variant, Error> {
        let begin = self.position;
        self.consume(b'-');
        // A number that starts with zero has no other whole digits.
        if !self.consume(b'0') && !self.skip_digits() {
            return Err(self.error(Problem::ValueInvalid));
        }

        let mut is_double = false;
        if self.consume(b'.') {
            is_double = true;
            if !self.skip_digits() {
                return Err(self.error(Problem::NumberMissingFraction));
            }
        }
        if self.consume(b'e') || self.consume(b'E') {
            is_double = true;
            if !self.consume(b'+') {
                self.consume(b'-');
            }
            if !self.skip_digits() {
                return Err(self.error(Problem::NumberMissingExponent));
            }
        }

        let text = std::str::from_utf8(&self.input[begin..self.position]).unwrap_or_default();
        if !is_double {
            if let Ok(value) = text.parse::<i64>() {
                return Ok(Variant::Int(value));
            }
            if let Ok(value) = text.parse::<u64>() {
                return Ok(Variant::from(value));
            }
        }
        match text.parse::<f64>() {
            Ok(value) if value.is_finite() => Ok(Variant::Double(value)),
            _ => Err(self.error(Problem::NumberTooBig)),
        }
    }
}

/// Writes JSON on one line, without spaces. Map entries are sorted by key.
///
/// The result is valid UTF-8 if every string in `value` is.
#[must_use]
pub fn to_compact(value: &Variant) -> Vec<u8> {
    let mut out = Vec::new();
    write_value(value, None, &mut out);
    out
}

/// Writes JSON with line breaks and four spaces of indentation. Map entries are sorted by key.
///
/// The result is valid UTF-8 if every string in `value` is.
#[must_use]
pub fn to_pretty(value: &Variant) -> Vec<u8> {
    let mut out = Vec::new();
    write_value(value, Some(0), &mut out);
    out
}

/// `indent` is the current depth, or `None` for compact output.
fn write_value(value: &Variant, indent: Option<usize>, out: &mut Vec<u8>) {
    match value {
        Variant::Null => out.extend(b"null"),
        Variant::Bool(value) => out.extend(value.to_string().as_bytes()),
        Variant::Int(value) => out.extend(value.to_string().as_bytes()),
        Variant::Double(value) => write_double(*value, out),
        Variant::Bytes(bytes) => write_string(bytes, out),
        Variant::List(list) => write_container(b"[]", list, indent, out, |item, indent, out| {
            write_value(item, indent, out);
        }),
        Variant::Map(map) => {
            write_container(
                b"{}",
                map.sorted(),
                indent,
                out,
                |(key, item), indent, out| {
                    write_string(key.as_bytes(), out);
                    out.extend(if indent.is_some() { &b": "[..] } else { b":" });
                    write_value(item, indent, out);
                },
            );
        }
    }
}

fn write_container<T>(
    brackets: &[u8; 2],
    items: impl IntoIterator<Item = T>,
    indent: Option<usize>,
    out: &mut Vec<u8>,
    write_item: impl Fn(T, Option<usize>, &mut Vec<u8>),
) {
    let new_line = |indent: Option<usize>, out: &mut Vec<u8>| {
        if let Some(depth) = indent {
            out.push(b'\n');
            out.resize(out.len() + depth * 4, b' ');
        }
    };

    out.push(brackets[0]);
    let inner = indent.map(|depth| depth + 1);
    let mut is_empty = true;
    for item in items {
        if !is_empty {
            out.push(b',');
        }
        is_empty = false;
        new_line(inner, out);
        write_item(item, inner, out);
    }
    if !is_empty {
        new_line(indent, out);
    }
    out.push(brackets[1]);
}

fn write_string(bytes: &[u8], out: &mut Vec<u8>) {
    out.push(b'"');
    for &byte in bytes {
        let escaped = match byte {
            b'"' => b'"',
            b'\\' => b'\\',
            0x08 => b'b',
            0x0C => b'f',
            b'\n' => b'n',
            b'\r' => b'r',
            b'\t' => b't',
            0..0x20 => {
                out.extend(format!("\\u{byte:04X}").as_bytes());
                continue;
            }
            _ => {
                out.push(byte);
                continue;
            }
        };
        out.extend([b'\\', escaped]);
    }
    out.push(b'"');
}

/// Writes the shortest text that reads back as the same number, always with a `.` or an exponent.
///
/// JSON has no infinity or NaN, so those become `null`.
fn write_double(value: f64, out: &mut Vec<u8>) {
    if !value.is_finite() {
        out.extend(b"null");
        return;
    }

    let scientific = format!("{value:e}");
    let (mantissa, exponent) = scientific.split_once('e').unwrap_or((&scientific, "0"));
    let exponent: i32 = exponent.parse().unwrap_or(0);
    let text = if (-6..21).contains(&exponent) {
        let plain = value.to_string();
        if plain.contains('.') {
            plain
        } else {
            plain + ".0"
        }
    } else {
        format!("{mantissa}e{exponent}")
    };
    out.extend(text.as_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_doubles() {
        let tests = [
            (0.0, "0.0"),
            (-0.0, "-0.0"),
            (1.0, "1.0"),
            (6.5, "6.5"),
            (0.1, "0.1"),
            (-1234.5, "-1234.5"),
            (0.001234, "0.001234"),
            (0.000001, "0.000001"),
            (0.0000001, "1e-7"),
            (1.5e-7, "1.5e-7"),
            (1e20, "100000000000000000000.0"),
            (1e21, "1e21"),
            (1.234e30, "1.234e30"),
            (f64::NAN, "null"),
        ];
        for (value, expected) in tests {
            assert_eq!(
                expected.as_bytes(),
                to_compact(&Variant::Double(value)),
                "{value}"
            );
        }
    }
}
