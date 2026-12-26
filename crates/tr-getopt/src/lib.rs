//! Command-line parsing for Transmission's tools.
//!
//! The rules differ from the usual Unix ones, and scripts depend on them:
//! - Short names can have several letters, such as `-seq`. The longest match wins.
//! - Short options cannot be combined, and `--` has no special meaning.
//! - Values can follow a space, an equals sign, or a short name directly: `-p9091`.
//! - A word that is itself an option is never taken as the value of the option before it.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arg {
    None,
    /// The text is the argument's name in the help page.
    Optional(&'static str),
    Required(&'static str),
}

/// Describes one option. An empty name means the option does not have that form.
#[derive(Clone, Copy, Debug)]
pub struct Opt<T> {
    pub id: T,
    pub long: &'static str,
    pub short: &'static str,
    pub description: &'static str,
    pub arg: Arg,
}

impl<T> Opt<T> {
    fn arg_label(&self) -> String {
        match self.arg {
            Arg::None => String::new(),
            Arg::Optional(name) => format!("[{name}]"),
            Arg::Required(name) => name.to_owned(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Parsed<'a, T> {
    Option(T, Option<&'a str>),
    /// Not an option: usually a file name.
    Unknown(&'a str),
    /// A required argument is missing.
    MissingArgument,
}

/// Whether the help page was asked for. This can be anywhere, even where a value is expected.
#[must_use]
pub fn wants_help(args: &[String]) -> bool {
    args.iter().any(|arg| arg == "-h" || arg == "--help")
}

/// Iterates over the arguments, without the program name.
pub struct Parser<'a, T> {
    options: &'a [Opt<T>],
    args: &'a [String],
}

impl<'a, T: Copy> Parser<'a, T> {
    #[must_use]
    pub fn new(options: &'a [Opt<T>], args: &'a [String]) -> Self {
        Self { options, args }
    }

    /// Finds the longest option name that matches `word`, and the value attached to it.
    fn find_option(&self, word: &'a str) -> Option<(&'a Opt<T>, Option<&'a str>)> {
        let mut best = None;
        let mut best_len = 0;
        for option in self.options {
            let has_arg = option.arg != Arg::None;
            let long = word
                .strip_prefix("--")
                .and_then(|word| word.strip_prefix(option.long));
            if option.long.len() > best_len
                && let Some(rest) = long
                && (rest.is_empty() || (has_arg && rest.starts_with('=')))
            {
                best_len = option.long.len();
                best = Some((option, rest.strip_prefix('=')));
            }

            let short = word
                .strip_prefix('-')
                .and_then(|word| word.strip_prefix(option.short));
            if option.short.len() > best_len
                && let Some(rest) = short
                && (rest.is_empty() || has_arg)
            {
                best_len = option.short.len();
                let value = rest.strip_prefix('=').unwrap_or(rest);
                best = Some((option, (!rest.is_empty()).then_some(value)));
            }
        }
        best
    }
}

impl<'a, T: Copy> Iterator for Parser<'a, T> {
    type Item = Parsed<'a, T>;

    fn next(&mut self) -> Option<Self::Item> {
        let (word, rest) = self.args.split_first()?;
        self.args = rest;
        let Some((option, attached)) = self.find_option(word) else {
            return Some(Parsed::Unknown(word));
        };
        if option.arg == Arg::None || attached.is_some() {
            return Some(Parsed::Option(option.id, attached));
        }

        match self.args.split_first() {
            Some((value, rest)) if self.find_option(value).is_none() => {
                self.args = rest;
                Some(Parsed::Option(option.id, Some(value)))
            }
            _ if matches!(option.arg, Arg::Required(_)) => Some(Parsed::MissingArgument),
            _ => Some(Parsed::Option(option.id, None)),
        }
    }
}

/// Lays out the help page. `summary` comes first, already filled in.
#[must_use]
pub fn usage<T: Copy>(summary: &str, options: &[Opt<T>]) -> String {
    let mut rows = vec![(
        "h",
        "help",
        String::new(),
        "Display this help page and exit",
    )];
    rows.extend(
        options
            .iter()
            .map(|o| (o.short, o.long, o.arg_label(), o.description)),
    );

    let width = |f: fn(&(&str, &str, String, &str)) -> usize| rows.iter().map(f).max().unwrap_or(0);
    let short_width = width(|row| row.0.len());
    let long_width = width(|row| row.1.len());
    let arg_width = width(|row| row.2.len());
    let indent = short_width + long_width + arg_width + 7;
    let text_width = 80_usize.checked_sub(indent).unwrap_or(usize::MAX);

    let mut out = format!("{summary}\n\nOptions:\n");
    for (short, long, arg, description) in &rows {
        let short_dash = if short.is_empty() { " " } else { "-" };
        let long_dash = if long.is_empty() { "  " } else { "--" };
        out += &format!(
            " {short_dash}{short:<short_width$} {long_dash}{long:<long_width$} {arg:<arg_width$} "
        );

        let mut rest = *description;
        loop {
            let (line, tail) = split_line(rest, text_width);
            out += line;
            out.push('\n');
            rest = tail.trim();
            if rest.is_empty() {
                break;
            }
            out.extend(std::iter::repeat_n(' ', indent));
        }
    }
    out
}

/// Cuts `text` at the last space that fits in `width`.
fn split_line(text: &str, width: usize) -> (&str, &str) {
    if text.len() <= width {
        return (text, "");
    }
    let end = text.floor_char_boundary(width);
    let end = text[..end].rfind(' ').unwrap_or(end);
    text.split_at(end)
}
