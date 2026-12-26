//! Number formatting that follows the user's locale.
//!
//! The library starts with the "C" locale. Applications call [`set_number_format`] at startup
//! with what they read from the operating system.

use std::sync::RwLock;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NumberFormat {
    pub decimal_point: String,
    pub thousands_separator: String,
    /// Group sizes from the right. The last size repeats. Empty means no grouping.
    pub grouping: Vec<u8>,
}

impl NumberFormat {
    pub const C: Self = Self {
        decimal_point: String::new(),
        thousands_separator: String::new(),
        grouping: Vec::new(),
    };

    /// Formats `value` with a fixed number of decimals.
    #[must_use]
    pub fn format(&self, value: f64, decimals: usize) -> String {
        let plain = format!("{value:.decimals$}");
        if !value.is_finite() {
            return plain.to_lowercase();
        }

        let (number, fraction) = plain.split_once('.').unwrap_or((&plain, ""));
        let (sign, digits) = match number.strip_prefix('-') {
            Some(digits) => ("-", digits),
            None => ("", number),
        };

        let mut out = format!("{sign}{}", self.group(digits));
        if !fraction.is_empty() {
            out += if self.decimal_point.is_empty() {
                "."
            } else {
                &self.decimal_point
            };
            out += fraction;
        }
        out
    }

    fn group(&self, digits: &str) -> String {
        if self.thousands_separator.is_empty() {
            return digits.to_owned();
        }

        let mut groups = Vec::new();
        let mut rest = digits;
        let mut sizes = self.grouping.iter().map(|size| usize::from(*size));
        let mut size = sizes.next().unwrap_or(0);
        while size > 0 && rest.len() > size {
            let (head, tail) = rest.split_at(rest.len() - size);
            groups.push(tail);
            rest = head;
            size = sizes.next().unwrap_or(size);
        }
        groups.push(rest);
        groups.reverse();
        groups.join(&self.thousands_separator)
    }
}

static NUMBER_FORMAT: RwLock<NumberFormat> = RwLock::new(NumberFormat::C);

pub fn set_number_format(format: NumberFormat) {
    *NUMBER_FORMAT
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = format;
}

/// Formats `value` with a fixed number of decimals in the current locale.
#[must_use]
pub fn format_float(value: f64, decimals: usize) -> String {
    NUMBER_FORMAT
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .format(value, decimals)
}

#[cfg(test)]
mod tests {
    use super::NumberFormat;

    #[test]
    fn formats_for_the_locale() {
        assert_eq!("1234567.89", NumberFormat::C.format(1_234_567.89, 2));

        let french = NumberFormat {
            decimal_point: ",".into(),
            thousands_separator: "\u{202f}".into(),
            grouping: vec![3],
        };
        assert_eq!("1\u{202f}234\u{202f}567,89", french.format(1_234_567.89, 2));
        assert_eq!("-999", french.format(-999.0, 0));

        let indian = NumberFormat {
            decimal_point: ".".into(),
            thousands_separator: ",".into(),
            grouping: vec![3, 2],
        };
        assert_eq!("12,34,567", indian.format(1_234_567.0, 0));
    }
}
