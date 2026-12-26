//! Micro Transport Protocol, as described in [BEP 29](https://www.bittorrent.org/beps/bep_0029.html).
//!
//! uTP carries ordered, reliable streams over UDP. Its congestion control (LEDBAT) measures delay
//! and gives way to other traffic, so transfers do not slow down the user's connection.
//!
//! This crate performs no I/O. The owner of the UDP sockets drives a [`Context`]:
//!
//! 1. Pass received datagrams to [`Context::receive`]. When the UDP socket is drained, call
//!    [`Context::send_pending_acks`].
//! 2. Call [`Context::check_timeouts`] about every 500 ms.
//! 3. After any call, send what [`Context::next_datagram`] returns and handle what
//!    [`Context::next_event`] returns.
//!
//! The implementation is derived from libutp. See `licenses/libutp.txt`.

mod context;
mod delay;
mod packet;
mod socket;
#[cfg(test)]
mod tests;

pub use context::{Context, Options};
pub use packet::is_utp;

use tr_base::net::SocketAddress;

/// Identifies one connection. Never reused within a [`Context`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SocketId(u64);

/// A UDP datagram to send.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Datagram {
    pub to: SocketAddress,
    pub data: Vec<u8>,
    /// Set on packets that probe the largest size the path accepts. Honouring it is optional:
    /// without it, large packets may be fragmented on the way.
    pub dont_fragment: bool,
}

/// Something that happened to a connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    /// A peer opened a connection. It must be closed with [`Context::close`], like any other.
    Accepted { id: SocketId, from: SocketAddress },
    /// A connection opened with [`Context::connect`] is established.
    Connected(SocketId),
    /// Data arrived while the read buffer was empty.
    ///
    /// There is no further event until the buffer has been emptied.
    Readable(SocketId),
    /// Data can be written again after [`Context::write`] accepted less than it was given.
    Writable(SocketId),
    /// The peer closed the connection. Received data can still be read.
    Eof(SocketId),
    /// The connection failed.
    Failed(SocketId, Failure),
}

impl Event {
    /// The connection this is about.
    #[must_use]
    pub fn id(self) -> SocketId {
        match self {
            Self::Accepted { id, .. }
            | Self::Connected(id)
            | Self::Readable(id)
            | Self::Writable(id)
            | Self::Eof(id)
            | Self::Failed(id, _) => id,
        }
    }
}

/// Why a connection failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    Refused,
    Reset,
    TimedOut,
}

impl From<Failure> for std::io::ErrorKind {
    fn from(failure: Failure) -> Self {
        match failure {
            Failure::Refused => Self::ConnectionRefused,
            Failure::Reset => Self::ConnectionReset,
            Failure::TimedOut => Self::TimedOut,
        }
    }
}
