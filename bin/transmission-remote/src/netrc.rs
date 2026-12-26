//! Reads login data from the file that `curl`, `ftp` and other tools share. See `netrc(5)`.

use std::fs;
use std::path::{Path, PathBuf};

use tr_rpc::client::Credentials;

/// The file that is used if the user names none.
pub fn default_path() -> Option<PathBuf> {
    let home = std::env::home_dir()?;
    let names = if cfg!(windows) { &[".netrc", "_netrc"][..] } else { &[".netrc"] };
    names.iter().map(|name| home.join(name)).find(|path| path.exists())
}

/// Splits the file into words. Quotes keep spaces, and `#` starts a comment.
fn words(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut is_in_macro = false;
    for line in text.lines() {
        // The commands of a macro end with an empty line.
        if is_in_macro {
            is_in_macro = !line.trim().is_empty();
            continue;
        }
        let mut chars = line.chars().peekable();
        while let Some(first) = chars.next() {
            let mut word = String::new();
            match first {
                '#' => break,
                '"' => {
                    while let Some(c) = chars.next().filter(|c| *c != '"') {
                        word.push(if c == '\\' { chars.next().unwrap_or(c) } else { c });
                    }
                }
                _ if first.is_whitespace() => continue,
                _ => {
                    word.push(first);
                    while let Some(c) = chars.next_if(|c| !c.is_whitespace()) {
                        word.push(c);
                    }
                }
            }
            is_in_macro |= word == "macdef";
            words.push(word);
        }
        if is_in_macro {
            // This leaves out the name of the macro.
            while words.last().is_some_and(|word| word != "macdef") {
                words.pop();
            }
            words.pop();
        }
    }
    words
}

fn find_in(text: &str, host: &str) -> Option<Credentials> {
    let mut words = words(text).into_iter();
    let mut found: Option<Credentials> = None;
    while let Some(word) = words.next() {
        match word.as_str() {
            "machine" | "default" => {
                if found.is_some() {
                    break;
                }
                let is_match = word == "default"
                    || words.next().is_some_and(|name| name.eq_ignore_ascii_case(host));
                found = is_match
                    .then(|| Credentials { username: String::new(), password: String::new() });
            }
            "login" | "password" => {
                let value = words.next()?;
                if let Some(found) = &mut found {
                    let is_login = word == "login";
                    *(if is_login { &mut found.username } else { &mut found.password }) = value;
                }
            }
            _ => {}
        }
    }
    found
}

/// Finds the login data for a host. A file that cannot be read counts as empty.
pub fn find(path: &Path, host: &str) -> Option<Credentials> {
    find_in(&fs::read_to_string(path).ok()?, host)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(text: &str, host: &str) -> Option<(String, String)> {
        find_in(text, host).map(|found| (found.username, found.password))
    }

    #[test]
    fn hosts_are_found() {
        const TEXT: &str = "# comment\nmachine a.example login me password secret\n\
                            machine b.example\n  login \"you there\"\n  password \"a\\\"b\"\n\
                            macdef init\ncd /pub\nmachine c.example login no\n\n\
                            machine d.example login x\ndefault login anyone password guest";
        let expect = |login: &str, password: &str| Some((login.to_owned(), password.to_owned()));
        assert_eq!(found(TEXT, "a.example"), expect("me", "secret"));
        assert_eq!(found(TEXT, "B.example"), expect("you there", "a\"b"));
        assert_eq!(found(TEXT, "c.example"), expect("anyone", "guest"));
        assert_eq!(found(TEXT, "d.example"), expect("x", ""));
        assert_eq!(found("machine a.example login x", "b.example"), None);
        assert_eq!(found("machine", "b.example"), None);
    }
}
