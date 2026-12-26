//! Basic types shared by every Transmission crate. No I/O happens here.

pub mod bitfield;
pub mod block_info;
pub mod error_text;
pub mod file_piece_map;
pub mod history;
#[cfg(target_os = "macos")]
mod legacy_encoding;
pub mod locale;
pub mod mime;
mod mime_table;
pub mod net;
pub mod num;
pub mod strings;
pub mod types;
pub mod values;
pub mod version;
pub mod wildmat;
