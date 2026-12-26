//! Takes the number format from the system.

/// Must run before the program starts other threads.
pub fn init() {
    #[cfg(unix)]
    if let Some(format) = system_number_format() {
        tr_base::locale::set_number_format(format);
    }
}

#[cfg(unix)]
#[allow(unsafe_code)]
fn system_number_format() -> Option<tr_base::locale::NumberFormat> {
    use std::ffi::{CStr, c_char};

    // SAFETY: No other thread is running, so nothing else uses the C locale. The result of
    // `localeconv` and its strings stay valid until the locale changes, and are copied here.
    unsafe {
        if libc::setlocale(libc::LC_ALL, c"".as_ptr()).is_null() {
            return None;
        }
        let conventions = libc::localeconv();
        if conventions.is_null() {
            return None;
        }
        let conventions = &*conventions;
        let bytes = |text: *const c_char| {
            if text.is_null() { &[][..] } else { CStr::from_ptr(text).to_bytes() }
        };
        let text = |text| String::from_utf8_lossy(bytes(text)).into_owned();
        Some(tr_base::locale::NumberFormat {
            decimal_point: text(conventions.decimal_point),
            thousands_separator: text(conventions.thousands_sep),
            // `CHAR_MAX` means that no more groups follow.
            grouping: bytes(conventions.grouping)
                .iter()
                .map(|size| if *size >= 0x7F { 0 } else { *size })
                .collect(),
        })
    }
}
