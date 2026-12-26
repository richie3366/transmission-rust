//! Remote control of a session.
//!
//! [`execute`] runs a request, which may come from the [`server`] or from a program that has the
//! session itself. [`client`] sends requests to others. There are two dialects: JSON-RPC 2.0, and the older one of version 4.

pub mod client;
mod dispatch;
pub mod server;
mod session_fields;
mod session_id;
mod torrent_add;
mod torrent_fields;
mod torrent_set;

pub use dispatch::{Hook, HookEvent, Responder, execute, execute_text};
pub use session_id::SessionId;

/// The version of the interface.
pub const VERSION: &str = "6.1.0";
/// The same as one number, for old clients.
const LEGACY_VERSION: i64 = 18;
const LEGACY_VERSION_MIN: i64 = 14;
