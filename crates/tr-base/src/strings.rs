//! String helpers, mainly for text of unknown encoding.

/// Removes and returns the text before the first delimiter. The delimiter is dropped.
pub fn sep<'a>(text: &mut &'a str, delimiters: &[char]) -> &'a str {
    let (token, rest) = text.split_once(delimiters).unwrap_or((text, ""));
    *text = rest;
    token
}

/// Removes spaces, tabs, line breaks, vertical tabs and form feeds from both ends.
#[must_use]
pub fn strip(text: &str) -> &str {
    text.trim_matches([' ', '\t', '\n', '\r', '\x0b', '\x0c'])
}

/// Decodes one UTF-8 character at the start of `bytes`.
///
/// On error, returns how many bytes one replacement character stands for.
fn decode(bytes: &[u8]) -> Result<usize, usize> {
    let is_trail = |byte: &u8| byte & 0xC0 == 0x80;
    let len = match bytes[0] {
        0x00..=0x7F => return Ok(1),
        0xC0..=0xDF => 2,
        0xE0..=0xEF => 3,
        0xF0..=0xF7 => 4,
        _ => return Err(1),
    };

    let trail = bytes[1..].iter().take(len - 1).take_while(|byte| is_trail(byte)).count();
    if 1 + trail == bytes.len() && trail < len - 1 {
        return Err(bytes.len());
    }
    if trail == len - 1 && std::str::from_utf8(&bytes[..len]).is_ok() {
        return Ok(len);
    }
    Err(1 + bytes[1..].iter().take_while(|byte| is_trail(byte)).count())
}

/// Replaces each invalid UTF-8 sequence with one `replacement`. Text after a NUL is dropped.
#[must_use]
pub fn replace_invalid_utf8(bytes: &[u8], replacement: char) -> String {
    let end = bytes.iter().position(|byte| *byte == 0).unwrap_or(bytes.len());
    let mut rest = &bytes[..end];
    let mut out = String::with_capacity(rest.len());

    while !rest.is_empty() {
        let len = match decode(rest) {
            Ok(len) => {
                out.push_str(std::str::from_utf8(&rest[..len]).unwrap_or_default());
                len
            }
            Err(len) => {
                out.push(replacement);
                len
            }
        };
        rest = &rest[len..];
    }
    out
}

/// Converts text of unknown encoding to UTF-8. Text after a NUL is dropped.
///
/// On macOS the system first tries to guess the encoding. Anything else becomes U+FFFD.
#[must_use]
pub fn to_utf8(bytes: &[u8]) -> String {
    #[cfg(target_os = "macos")]
    if std::str::from_utf8(bytes).is_err()
        && let Some(mut text) = crate::legacy_encoding::guess(bytes)
    {
        text.truncate(text.find('\0').unwrap_or(text.len()));
        return text;
    }
    replace_invalid_utf8(bytes, char::REPLACEMENT_CHARACTER)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn separates_tokens() {
        let mut text = "token1,token2,token3";
        assert_eq!("token1", sep(&mut text, &[',']));
        assert_eq!("token2", sep(&mut text, &[',', ';']));
        assert_eq!("token3", sep(&mut text, &[',']));
        assert_eq!("", sep(&mut text, &[',']));

        let mut text = "token1;token2";
        assert_eq!("token1;token2", sep(&mut text, &[',']));
        assert_eq!("", sep(&mut text, &[',']));

        let mut text = " token1,token2";
        assert_eq!(" token1", sep(&mut text, &[',']));
        assert_eq!("token2", sep(&mut text, &[',']));
    }

    #[test]
    fn strips_spaces() {
        assert_eq!("", strip("              "));
        assert_eq!("test test", strip("    test test     "));
        assert_eq!("test", strip("\t test\r\n"));
        assert_eq!("test", strip("test"));
    }

    #[test]
    fn replaces_invalid_utf8() {
        assert_eq!("hello world", to_utf8(b"hello world"));
        assert_eq!("hello", to_utf8(b"hello\0world"));

        // valid CP866, invalid UTF-8
        let cp866 = b"\x92\xE0\xE3\xA4\xAD\xAE \xA1\xEB\xE2\xEC \x81\xAE\xA3\xAE\xAC";
        let out = replace_invalid_utf8(cp866, '?');
        assert_eq!(17, out.len());
        assert_eq!(out, to_utf8(out.as_bytes()));

        let text = "Трудно быть Богом";
        assert_eq!(text, to_utf8(text.as_bytes()));

        // fuzzer-generated strings that crashed old versions
        assert_eq!("?", replace_invalid_utf8(b"\xF4\x00\x81\x82", '?'));
        assert_eq!("?3??", replace_invalid_utf8(b"\xF4\x33\x81\x82", '?'));

        // one replacement for each overlong, surrogate, out-of-range or truncated sequence
        assert_eq!("?a", replace_invalid_utf8(b"\xC0\x80a", '?'));
        assert_eq!("?a", replace_invalid_utf8(b"\xED\xA0\x80a", '?'));
        assert_eq!("?a", replace_invalid_utf8(b"\xF4\x90\x80\x80a", '?'));
        assert_eq!("a?", replace_invalid_utf8(b"a\xE2\x82", '?'));
    }

    #[test]
    fn guesses_old_encodings() {
        // "Трудно быть Богом" in CP866
        let cp866 = b"\x92\xE0\xE3\xA4\xAD\xAE \xA1\xEB\xE2\xEC \x81\xAE\xA3\xAE\xAC";
        let text = to_utf8(cp866);
        assert_eq!(text, to_utf8(text.as_bytes()), "converting twice changes nothing");
        if cfg!(not(target_os = "macos")) {
            assert_eq!("\u{FFFD}\u{FFFD}", &text[..6]);
        }
    }
}
