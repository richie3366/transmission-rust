//! Guesses a MIME type from a file name.

use crate::mime_table::MIME_TYPES;

const FALLBACK: &str = "application/octet-stream";

#[must_use]
pub fn mime_type_for_filename(filename: &str) -> &'static str {
    let Some((_, suffix)) = filename.rsplit_once('.') else {
        return FALLBACK;
    };
    let suffix = suffix.to_ascii_lowercase();
    match MIME_TYPES.binary_search_by(|(key, _)| (*key).cmp(&suffix)) {
        // An MP4's type depends on codecs that may not be downloaded yet.
        // Video is by far the most common case in torrents.
        Ok(i) if MIME_TYPES[i].1 == "application/mp4" => "video/mp4",
        Ok(i) => MIME_TYPES[i].1,
        Err(_) => FALLBACK,
    }
}
