//! Bencoding (BEP 3): used for torrents, `.resume` files, trackers and peer messages.

use std::ops::Range;

use tr_base::num::parse_int_prefix;
use tr_base::strings::to_utf8;

use crate::{Key, Map, Variant};

/// Strings this long or longer are rejected.
const MAX_STRING_LEN: usize = 128 * 1024 * 1024;

/// How deep lists and maps can be nested in [`parse`].
const MAX_DEPTH: usize = 511;

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("Malformed benc? Unable to parse integer")]
    Integer,
    #[error("Malformed benc? Unable to parse string")]
    String,
    #[error("Malformed benc? invalid bencoded text")]
    Token,
    #[error("Malformed benc? Dictionary keys must be strings")]
    Key,
    #[error("Premature end-of-dict found. Malformed benc?")]
    MissingValue,
    #[error("Cannot pop empty stack")]
    UnexpectedEnd,
    #[error("Max stack depth reached; unable to continue parsing")]
    TooDeep,
    #[error("premature end-of-data reached")]
    EndOfData,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Token<'a> {
    Int(i64),
    Bytes(&'a [u8]),
    Key(&'a [u8]),
    ListStart,
    ListEnd,
    MapStart,
    MapEnd,
}

#[derive(Clone, Copy, PartialEq)]
enum Container {
    List,
    MapKey,
    MapValue,
}

/// Reads one value as a stream of tokens. Data after that value is left alone.
pub struct Parser<'a> {
    input: &'a [u8],
    position: usize,
    stack: Vec<Container>,
    max_depth: usize,
    done: bool,
}

impl<'a> Parser<'a> {
    #[must_use]
    pub fn new(input: &'a [u8], max_depth: usize) -> Self {
        Self {
            input,
            position: 0,
            stack: Vec::new(),
            max_depth,
            done: false,
        }
    }

    /// How many bytes were read so far.
    #[must_use]
    pub fn position(&self) -> usize {
        self.position
    }

    /// The next token and where it is in the input. `None` once the value is complete.
    pub fn next_token(&mut self) -> Result<Option<(Token<'a>, Range<usize>)>, Error> {
        if self.done {
            return Ok(None);
        }

        let begin = self.position;
        let rest = &self.input[begin..];
        let is_key = self.stack.last() == Some(&Container::MapKey);
        let token = match rest.first() {
            None => return Err(Error::EndOfData),
            Some(b'e') => {
                self.position += 1;
                match self.stack.pop() {
                    None => return Err(Error::UnexpectedEnd),
                    Some(Container::MapValue) => return Err(Error::MissingValue),
                    Some(Container::List) => Token::ListEnd,
                    Some(Container::MapKey) => Token::MapEnd,
                }
            }
            Some(b'0'..=b'9') => {
                let (string, len) = parse_string(rest).ok_or(Error::String)?;
                self.position += len;
                if is_key {
                    Token::Key(string)
                } else {
                    Token::Bytes(string)
                }
            }
            Some(b'i' | b'l' | b'd') if is_key => return Err(Error::Key),
            Some(b'i') => {
                let (value, len) = parse_int(rest).ok_or(Error::Integer)?;
                self.position += len;
                Token::Int(value)
            }
            Some(start @ (b'l' | b'd')) => {
                if self.stack.len() == self.max_depth {
                    return Err(Error::TooDeep);
                }
                self.position += 1;
                let (container, token) = match start {
                    b'l' => (Container::List, Token::ListStart),
                    _ => (Container::MapKey, Token::MapStart),
                };
                self.stack.push(container);
                return Ok(Some((token, begin..self.position)));
            }
            Some(_) => return Err(Error::Token),
        };

        match self.stack.last_mut() {
            None => self.done = true,
            Some(Container::List) => {}
            Some(state @ Container::MapKey) => *state = Container::MapValue,
            Some(state @ Container::MapValue) => *state = Container::MapKey,
        }
        Ok(Some((token, begin..self.position)))
    }
}

/// Parses `i<number>e`. Returns the value and its encoded length.
///
/// Leading zeros are not allowed.
fn parse_int(input: &[u8]) -> Option<(i64, usize)> {
    let end = input.iter().position(|byte| *byte == b'e')?;
    let text = std::str::from_utf8(input.get(1..end)?).ok()?;
    let digits = text.strip_prefix('-').unwrap_or(text);
    if digits.len() > 1 && digits.starts_with('0') {
        return None;
    }
    let (value, rest) = parse_int_prefix(text)?;
    rest.is_empty().then_some((value, end + 1))
}

/// Parses `<length>:<bytes>`. Returns the bytes and their encoded length.
fn parse_string(input: &[u8]) -> Option<(&[u8], usize)> {
    let digits = input
        .iter()
        .take_while(|byte| byte.is_ascii_digit())
        .count();
    if input.get(digits) != Some(&b':') {
        return None;
    }
    let text = std::str::from_utf8(&input[..digits]).ok()?;
    let (len, _) = parse_int_prefix::<usize>(text)?;
    if len >= MAX_STRING_LEN {
        return None;
    }
    let begin = digits + 1;
    Some((input.get(begin..begin + len)?, begin + len))
}

/// Parses the value at the start of `input`. Data after it is ignored.
pub fn parse(input: &[u8]) -> Result<Variant, Error> {
    parse_prefix(input).0
}

/// Like [`parse`], and also returns how many bytes were read.
pub fn parse_prefix(input: &[u8]) -> (Result<Variant, Error>, usize) {
    let mut parser = Parser::new(input, MAX_DEPTH);
    let result = build(&mut parser);
    (result, parser.position())
}

fn build(parser: &mut Parser<'_>) -> Result<Variant, Error> {
    // Each open container, with the key it will have in its parent.
    let mut stack: Vec<(Variant, Option<Key>)> = Vec::new();
    let mut key: Option<Key> = None;

    while let Some((token, _)) = parser.next_token()? {
        let value = match token {
            Token::Key(bytes) => {
                key = Some(to_utf8(bytes).into());
                continue;
            }
            Token::ListStart => {
                stack.push((Variant::List(Vec::new()), key.take()));
                continue;
            }
            Token::MapStart => {
                stack.push((Variant::Map(Map::new()), key.take()));
                continue;
            }
            Token::Int(value) => Variant::Int(value),
            Token::Bytes(bytes) => Variant::from(bytes),
            Token::ListEnd | Token::MapEnd => {
                let (value, own_key) = stack.pop().ok_or(Error::UnexpectedEnd)?;
                key = own_key;
                value
            }
        };

        match (stack.last_mut(), key.take()) {
            (None, _) => return Ok(value),
            (Some((Variant::List(list), _)), _) => list.push(value),
            (Some((Variant::Map(map), _)), Some(key)) => map.insert(key, value),
            (Some(_), _) => return Err(Error::Key),
        }
    }
    Err(Error::EndOfData)
}

/// Encodes a value. Map entries are sorted by key.
#[must_use]
pub fn to_bytes(value: &Variant) -> Vec<u8> {
    let mut out = Vec::new();
    write_value(value, &mut out);
    out
}

pub fn write_int(value: i64, out: &mut Vec<u8>) {
    out.extend(format!("i{value}e").as_bytes());
}

pub fn write_string(bytes: &[u8], out: &mut Vec<u8>) {
    out.extend(format!("{}:", bytes.len()).as_bytes());
    out.extend(bytes);
}

fn write_value(value: &Variant, out: &mut Vec<u8>) {
    match value {
        Variant::Null => write_string(b"", out),
        Variant::Bool(value) => write_int(i64::from(*value), out),
        Variant::Int(value) => write_int(*value, out),
        // There is no floating point type, so doubles are stored as text.
        Variant::Double(value) => write_string(format!("{value:.6}").as_bytes(), out),
        Variant::Bytes(bytes) => write_string(bytes, out),
        Variant::List(list) => {
            out.push(b'l');
            for item in list {
                write_value(item, out);
            }
            out.push(b'e');
        }
        Variant::Map(map) => {
            out.push(b'd');
            for (key, item) in map.sorted() {
                write_string(key.as_bytes(), out);
                write_value(item, out);
            }
            out.push(b'e');
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ints() {
        assert_eq!(Some((64, 4)), parse_int(b"i64e"));
        assert_eq!(Some((-3, 4)), parse_int(b"i-3e"));
        assert_eq!(Some((0, 3)), parse_int(b"i0e"));
        assert_eq!(Some((64, 4)), parse_int(b"i64ei32e"));
        for bad in [
            "i64", "", "ie", "i-e", "i6z4e", "i-03e", "i04e", "i00e", "i 1e", "i+1e",
        ] {
            assert_eq!(None, parse_int(bad.as_bytes()), "{bad}");
        }
        assert_eq!(None, parse_int(b"i9223372036854775808e"));
    }

    #[test]
    fn parses_strings() {
        assert_eq!(Some((&b"boat"[..], 6)), parse_string(b"4:boat"));
        assert_eq!(Some((&b"boa"[..], 5)), parse_string(b"3:boat"));
        assert_eq!(Some((&b""[..], 2)), parse_string(b"0:"));
        assert_eq!(Some((&b"boat"[..], 7)), parse_string(b"04:boat"));
        for bad in [
            "99999999999999999999:boat",
            "4:boa",
            "4",
            ":",
            "",
            "134217728:",
        ] {
            assert_eq!(None, parse_string(bad.as_bytes()), "{bad}");
        }
    }
}
