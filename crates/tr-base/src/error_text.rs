//! Describes system errors in the way Transmission's messages do.

use std::io;

/// The text and number of an error, such as `No such file or directory (2)`.
#[must_use]
pub fn describe(error: &io::Error) -> String {
    let text = error.to_string();
    match error.raw_os_error() {
        Some(code) => {
            let suffix = format!(" (os error {code})");
            format!("{} ({code})", text.strip_suffix(&suffix).unwrap_or(&text))
        }
        None => text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn describes_errors() {
        assert_eq!("oops", describe(&io::Error::other("oops")));
        if cfg!(unix) {
            let error = io::Error::from_raw_os_error(2);
            assert_eq!("No such file or directory (2)", describe(&error));
        }
    }
}
