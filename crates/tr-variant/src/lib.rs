//! Dynamic values, with the two formats Transmission stores them in: bencoding and JSON.

pub mod api_compat;
mod api_keys;
pub mod benc;
pub mod json;
pub mod json_rpc;
mod value;

pub use value::{FromVariant, Key, Map, Variant};
