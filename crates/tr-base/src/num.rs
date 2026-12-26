//! Parsing and formatting of numbers.

use crate::locale::format_float;
use crate::strings::sep;
use crate::types::{RATIO_INF, RATIO_NA};

/// Parses an integer at the start of `text` and returns it with the remaining text.
///
/// Spaces and a leading `+` are errors, as is a value that does not fit in `T`.
#[must_use]
pub fn parse_int_prefix_radix<T: TryFrom<i128>>(text: &str, radix: u32) -> Option<(T, &str)> {
    let is_signed = T::try_from(-1).is_ok();
    let (negative, digits) = match text.strip_prefix('-') {
        Some(rest) if is_signed => (true, rest),
        _ => (false, text),
    };

    let len = digits
        .bytes()
        .take_while(|byte| char::from(*byte).is_digit(radix))
        .count();
    let (digits, rest) = digits.split_at(len);
    let value = i128::from_str_radix(digits, radix).ok()?;
    let value = if negative { -value } else { value };
    Some((T::try_from(value).ok()?, rest))
}

#[must_use]
pub fn parse_int_prefix<T: TryFrom<i128>>(text: &str) -> Option<(T, &str)> {
    parse_int_prefix_radix(text, 10)
}

/// Parses an integer at the start of `text`. Anything after it is ignored.
#[must_use]
pub fn parse_int<T: TryFrom<i128>>(text: &str) -> Option<T> {
    parse_int_prefix(text).map(|(value, _)| value)
}

/// Parses a decimal number at the start of `text` and returns it with the remaining text.
///
/// Spaces and a leading `+` are errors.
#[must_use]
pub fn parse_float_prefix(text: &str) -> Option<(f64, &str)> {
    let bytes = text.as_bytes();
    let digits_from = |start: usize| {
        bytes
            .get(start..)
            .unwrap_or_default()
            .iter()
            .take_while(|b| b.is_ascii_digit())
            .count()
    };

    let sign = usize::from(bytes.first() == Some(&b'-'));
    for (name, value) in [
        ("infinity", f64::INFINITY),
        ("inf", f64::INFINITY),
        ("nan", f64::NAN),
    ] {
        let end = sign + name.len();
        if bytes
            .get(sign..end)
            .is_some_and(|word| word.eq_ignore_ascii_case(name.as_bytes()))
        {
            return Some((if sign == 1 { -value } else { value }, &text[end..]));
        }
    }

    let whole = digits_from(sign);
    let mut end = sign + whole;
    let mut fraction = 0;
    if bytes.get(end) == Some(&b'.') {
        fraction = digits_from(end + 1);
        if whole + fraction > 0 {
            end += 1 + fraction;
        }
    }
    if whole + fraction == 0 {
        return None;
    }
    if matches!(bytes.get(end), Some(b'e' | b'E')) {
        let sign = usize::from(matches!(bytes.get(end + 1), Some(b'+' | b'-')));
        let exponent = digits_from(end + 1 + sign);
        if exponent > 0 {
            end += 1 + sign + exponent;
        }
    }

    let value: f64 = text[..end].parse().ok()?;
    value.is_finite().then_some((value, &text[end..]))
}

/// Parses a decimal number at the start of `text`. Anything after it is ignored.
#[must_use]
pub fn parse_float(text: &str) -> Option<f64> {
    parse_float_prefix(text).map(|(value, _)| value)
}

/// The largest number of values [`parse_number_range`] returns.
const MAX_RANGE_VALUES: usize = 16 * 1024 * 1024;

/// Expands text such as `1-4,6,9` into a sorted list without duplicates.
///
/// Parsing stops at the first invalid section.
#[must_use]
pub fn parse_number_range(text: &str) -> Vec<i32> {
    fn section(text: &str) -> Option<(i32, i32)> {
        let (low, rest) = parse_int_prefix(text)?;
        if rest.is_empty() {
            return Some((low, low));
        }
        Some((low, parse_int(rest.strip_prefix('-')?)?))
    }

    let mut values = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        let Some((low, high)) = section(sep(&mut rest, &[','])) else {
            break;
        };
        let room = MAX_RANGE_VALUES - values.len();
        values.extend((low..=high).take(room));
    }
    values.sort_unstable();
    values.dedup();
    values
}

/// Cuts `value` to a number of decimals, so that printing it never rounds up.
#[must_use]
pub fn truncate_float(value: f64, decimals: usize) -> f64 {
    let mut text = format!("{value:.15}");
    if let Some(point) = text.find('.') {
        text.truncate(if decimals == 0 {
            point
        } else {
            point + decimals + 1
        });
    }
    text.parse().unwrap_or(0.0)
}

/// Formats a percentage as `x.xx`, `xx.x` or `xxx`.
#[must_use]
pub fn format_percent(value: f64) -> String {
    if value < 5.0 {
        format_float(truncate_float(value, 2), 2)
    } else if value < 100.0 {
        format_float(truncate_float(value, 1), 1)
    } else {
        format_float(value, 0)
    }
}

/// Returns [`RATIO_INF`] or [`RATIO_NA`] when the denominator is zero.
#[must_use]
pub fn ratio(numerator: u64, denominator: u64) -> f64 {
    match (numerator, denominator) {
        (0, 0) => RATIO_NA,
        (_, 0) => RATIO_INF,
        _ => numerator as f64 / denominator as f64,
    }
}

#[must_use]
pub fn format_ratio(ratio: f64, none: &str, infinity: &str) -> String {
    match ratio.trunc() {
        RATIO_NA => none.to_owned(),
        RATIO_INF => infinity.to_owned(),
        _ => format_percent(ratio),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_integers() {
        assert_eq!(Some((12, "ab")), parse_int_prefix::<i32>("12ab"));
        assert_eq!(Some((-12, "")), parse_int_prefix::<i32>("-12"));
        assert_eq!(None, parse_int::<u32>("-12"));
        assert_eq!(None, parse_int::<u8>("256"));
        assert_eq!(None, parse_int::<i32>(" 1"));
        assert_eq!(None, parse_int::<i32>("+1"));
        assert_eq!(None, parse_int::<i32>(""));
        assert_eq!(
            None,
            parse_int::<u64>("99999999999999999999999999999999999999999999")
        );
        assert_eq!(Some((0o22, "")), parse_int_prefix_radix::<u16>("022", 8));
    }

    #[test]
    fn parses_floats() {
        assert_eq!(Some((1.5, "x")), parse_float_prefix("1.5x"));
        assert_eq!(Some((-0.5, "")), parse_float_prefix("-.5"));
        assert_eq!(Some((5.0, "")), parse_float_prefix("5."));
        assert_eq!(Some((2000.0, "")), parse_float_prefix("2e3"));
        assert_eq!(Some((2.0, "e")), parse_float_prefix("2e"));
        assert_eq!(None, parse_float_prefix("."));
        assert_eq!(None, parse_float_prefix("this-is-a-string"));
        assert_eq!(None, parse_float_prefix("1e999"));
    }

    #[test]
    fn parses_number_ranges() {
        let expected: Vec<i32> = (1..=10).chain([13]).chain(16..=19).collect();
        assert_eq!(expected, parse_number_range("1-10,13,16-19"));
        assert_eq!(
            (1..=7).collect::<Vec<_>>(),
            parse_number_range("1-5,3-7,2-6")
        );
        assert!(parse_number_range("1-Hello").is_empty());
        assert!(parse_number_range("1-").is_empty());
        assert!(parse_number_range("Hello").is_empty());
        assert_eq!(MAX_RANGE_VALUES, parse_number_range("0-2147483647").len());
    }

    #[test]
    fn truncates_floats() {
        assert_eq!("100.00%", format!("{:.2}%", 99.999));
        assert_eq!("99.99%", format!("{:.2}%", truncate_float(99.999, 2)));
        assert_eq!(
            "403650.6562",
            format!("{:.4}", truncate_float(403_650.656_250, 4))
        );
        assert_eq!("2.15", format!("{:.2}", truncate_float(2.15, 2)));
        assert_eq!("2.05", format!("{:.2}", truncate_float(2.05, 2)));
        assert_eq!("3.33", format!("{:.2}", truncate_float(3.333_333, 2)));
        assert_eq!("3", format!("{:.0}", truncate_float(3.333_333, 0)));
        assert_eq!("3", format!("{:.0}", truncate_float(3.9999, 0)));
        assert!(truncate_float(f64::NAN, 2).is_nan());
    }

    #[test]
    fn formats_ratios() {
        let tests = [
            (0.0, "0.00"),
            (0.01, "0.01"),
            (0.1, "0.10"),
            (1.0, "1.00"),
            (1.015, "1.01"),
            (4.99, "4.99"),
            (4.996, "4.99"),
            (5.0, "5.0"),
            (5.09999, "5.0"),
            (5.1, "5.1"),
            (99.99, "99.9"),
            (100.0, "100"),
            (4000.4, "4000"),
            (600_000.0, "600000"),
            (900_000_000.0, "900000000"),
            (RATIO_INF, "inf"),
        ];
        for (input, expected) in tests {
            assert_eq!(expected, format_ratio(input, "None", "inf"));
        }
        assert_eq!("None", format_ratio(RATIO_NA, "None", "Ratio is NaN"));
        assert_eq!(RATIO_NA, ratio(0, 0));
        assert_eq!(RATIO_INF, ratio(1, 0));
        assert_eq!(0.5, ratio(1, 2));
    }
}
