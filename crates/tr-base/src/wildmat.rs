//! Shell-style pattern matching with `*`, `?`, `[...]`, `[^...]` and `\`.
//!
//! Used for the RPC whitelists. Follows Rich Salz's `wildmat`.

enum Outcome {
    Match,
    Mismatch,
    /// The text ran out, so no longer star match can succeed either.
    Abort,
}

#[must_use]
pub fn wildmat(text: &str, pattern: &str) -> bool {
    pattern == "*" || matches!(matches(text.as_bytes(), pattern.as_bytes()), Outcome::Match)
}

fn matches(mut text: &[u8], mut pattern: &[u8]) -> Outcome {
    while let Some((&token, rest)) = pattern.split_first() {
        if token == b'*' {
            let after = rest
                .iter()
                .position(|c| *c != b'*')
                .map_or(&[][..], |i| &rest[i..]);
            if after.is_empty() {
                return Outcome::Match;
            }
            for start in 0..text.len() {
                match matches(&text[start..], after) {
                    Outcome::Mismatch => {}
                    outcome => return outcome,
                }
            }
            return Outcome::Abort;
        }

        let Some((&ch, text_rest)) = text.split_first() else {
            return Outcome::Abort;
        };
        pattern = rest;
        let ok = match token {
            b'?' => true,
            b'[' => {
                let (matched, after) = match_class(ch, rest);
                pattern = after;
                matched
            }
            b'\\' => {
                let Some((&literal, after)) = rest.split_first() else {
                    return Outcome::Mismatch;
                };
                pattern = after;
                ch == literal
            }
            literal => ch == literal,
        };
        if !ok {
            return Outcome::Mismatch;
        }
        text = text_rest;
    }
    if text.is_empty() {
        Outcome::Match
    } else {
        Outcome::Mismatch
    }
}

/// Matches `ch` against a class whose `[` was already read. Returns the pattern after the `]`.
fn match_class(ch: u8, mut class: &[u8]) -> (bool, &[u8]) {
    let negated = class.first() == Some(&b'^');
    if negated {
        class = &class[1..];
    }

    let mut matched = false;
    let mut last = None;
    while let Some((&token, rest)) = class.split_first() {
        class = rest;
        match token {
            b']' => break,
            b'-' => {
                let Some((&high, rest)) = class.split_first() else {
                    break;
                };
                class = rest;
                matched |= last.is_some_and(|low| (low..=high).contains(&ch));
                last = Some(high);
            }
            literal => {
                matched |= ch == literal;
                last = Some(literal);
            }
        }
    }
    (matched != negated, class)
}

#[cfg(test)]
mod tests {
    use super::wildmat;

    #[test]
    fn matches_like_a_shell() {
        let tests = [
            ("127.0.0.1", "127.0.0.1", true),
            ("127.0.0.1", "127.0.0.*", true),
            ("127.0.0.1", "127.*.*.*", true),
            ("128.0.0.1", "127.*.*.*", false),
            ("127.0.0.1", "127.0.0.?", true),
            ("127.0.0.12", "127.0.0.?", false),
            ("anything", "*", true),
            ("", "*", true),
            ("", "", true),
            ("a", "", false),
            ("abcxxxxx", "*a*b*c*d", false),
            ("b", "[a-c]", true),
            ("d", "[a-c]", false),
            ("d", "[^a-c]", true),
            ("-", "[a-]", false),
            ("*", "\\*", true),
            ("a", "\\*", false),
            ("a", "[a", true),
        ];
        for (text, pattern, expected) in tests {
            assert_eq!(expected, wildmat(text, pattern), "{text:?} {pattern:?}");
        }
    }
}
