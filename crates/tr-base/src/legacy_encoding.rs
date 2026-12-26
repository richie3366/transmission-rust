//! Guesses the encoding of text that is not UTF-8.
//!
//! Old torrents can hold file names in Shift JIS, Windows-1251 and similar encodings.
//! Transmission for macOS has always guessed, so files on disk have the guessed names.

use std::ptr;

use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::AnyObject;
use objc2_foundation::{
    NSData, NSDictionary, NSLocale, NSNumber, NSString, NSStringEncodingDetectionAllowLossyKey,
    NSStringEncodingDetectionLikelyLanguageKey,
};

/// `None` if no encoding fits without loss.
#[allow(unsafe_code)]
pub(crate) fn guess(bytes: &[u8]) -> Option<String> {
    autoreleasepool(|_| {
        let data = NSData::with_bytes(bytes);
        let lossy: Retained<AnyObject> = NSNumber::new_bool(false).into();
        let language: Retained<AnyObject> = NSLocale::currentLocale().languageCode().into();
        // SAFETY: Both constants are always available on the systems we support.
        let keys = unsafe {
            [NSStringEncodingDetectionAllowLossyKey, NSStringEncodingDetectionLikelyLanguageKey]
        };
        let options = NSDictionary::from_slices(&keys, &[&*lossy, &*language]);

        let mut text: Option<Retained<NSString>> = None;
        // SAFETY: The option values have the documented types, and a null pointer is allowed for
        // the last argument.
        let encoding = unsafe {
            NSString::stringEncodingForData_encodingOptions_convertedString_usedLossyConversion(
                &data,
                Some(&options),
                Some(&mut text),
                ptr::null_mut(),
            )
        };
        text.filter(|_| encoding != 0).map(|text| text.to_string())
    })
}
