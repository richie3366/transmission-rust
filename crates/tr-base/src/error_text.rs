//! Describes system errors in the way Transmission's messages do.

use std::io;

/// The text of an error, such as `No such file or directory`.
#[must_use]
pub fn text(error: &io::Error) -> String {
    let text = error.to_string();
    // The standard library adds this to errors of the system.
    let suffix = error.raw_os_error().map(|code| format!(" (os error {code})"));
    let text = suffix.and_then(|suffix| text.strip_suffix(&suffix).map(str::to_owned));
    text.unwrap_or_else(|| error.to_string())
}

/// The text and number of an error, such as `No such file or directory (2)`.
#[must_use]
pub fn describe(error: &io::Error) -> String {
    let text = text(error);
    error.raw_os_error().map_or_else(|| text.clone(), |code| format!("{text} ({code})"))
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
