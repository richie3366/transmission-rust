//! The version, as shown to users, trackers and peers.

/// Semantic version, also used in the HTTP user agent.
pub const VERSION: &str = "4.2.0-dev";

/// The start of our peer ID: major, minor and patch digits, then `Z` for a development build.
pub const PEER_ID_PREFIX: &[u8; 8] = b"-TR420Z-";

/// The version with the source revision, such as `4.2.0-dev (0123456789)`.
///
/// The build sets `TR_REVISION`. Without it the revision is `0`.
#[must_use]
pub fn long_version() -> String {
    format!("{VERSION} ({})", option_env!("TR_REVISION").unwrap_or("0"))
}
