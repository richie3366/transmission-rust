//! Identifiers and enums used across the crates.
//!
//! Numeric values are part of the RPC and settings formats.

use std::ops::Range;

/// A 32-bit block index covers torrents of up to 64 TiB with 16 KiB blocks.
pub type BlockIndex = u32;
pub type PieceIndex = u32;
pub type FileIndex = usize;
pub type ByteIndex = u64;

pub type BlockSpan = Range<BlockIndex>;
pub type PieceSpan = Range<PieceIndex>;
pub type FileSpan = Range<FileIndex>;
pub type ByteSpan = Range<ByteIndex>;

pub type TorrentId = i32;
pub type TrackerId = u32;
pub type TrackerTier = u32;

/// Sent to trackers so they can recognise one client on several addresses.
pub type AnnounceKey = u32;

pub type PeerId = [u8; 20];
pub type Sha1Digest = [u8; 20];
pub type Sha256Digest = [u8; 32];

/// Seconds since the Unix epoch.
pub type Timestamp = i64;

/// Ratio of something to nothing when there is nothing on either side.
pub const RATIO_NA: f64 = -1.0;
/// Ratio of something to nothing.
pub const RATIO_INF: f64 = -2.0;

pub const ETA_NOT_AVAILABLE: i64 = -1;
pub const ETA_UNKNOWN: i64 = -2;

/// Defines a fieldless enum with explicit values and a checked conversion from integers.
macro_rules! numeric_enum {
    (
        $(#[$meta:meta])*
        $name:ident: $repr:ty {
            $($(#[$variant_meta:meta])* $variant:ident = $value:expr),+ $(,)?
        }
    ) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
        #[repr($repr)]
        pub enum $name {
            $($(#[$variant_meta])* $variant = $value),+
        }

        impl $name {
            pub const ALL: &'static [Self] = &[$(Self::$variant),+];

            #[must_use]
            pub fn from_i64(value: i64) -> Option<Self> {
                Self::ALL.iter().copied().find(|item| *item as i64 == value)
            }
        }
    };
}

numeric_enum! {
    Direction: u8 {
        /// From us to a peer.
        Up = 0,
        /// From a peer to us.
        Down = 1,
    }
}

numeric_enum! {
    PreferredTransport: u8 {
        Utp = 0,
        Tcp = 1,
    }
}

numeric_enum! {
    FilePreallocation: u8 {
        None = 0,
        Sparse = 1,
        Full = 2,
    }
}

numeric_enum! {
    Completeness: u8 {
        /// Some wanted pieces are missing.
        Leech = 0,
        /// Every piece is present.
        Seed = 1,
        /// Every wanted piece is present, but not every piece.
        PartialSeed = 2,
    }
}

numeric_enum! {
    EncryptionMode: u8 {
        ClearPreferred = 0,
        EncryptionPreferred = 1,
        EncryptionRequired = 2,
    }
}

numeric_enum! {
    /// Which limit applies to a torrent: used for both seed ratio and idle limits.
    LimitMode: u8 {
        /// Follow the session setting.
        Global = 0,
        /// Use the torrent's own value.
        Single = 1,
        /// Seed without a limit.
        Unlimited = 2,
    }
}

numeric_enum! {
    LogLevel: u8 {
        Off = 0,
        /// Prevents Transmission from running.
        Critical = 1,
        /// Could prevent one torrent from running.
        Error = 2,
        /// Smaller problems that do not stop the system.
        Warn = 3,
        /// Information meant for users.
        Info = 4,
        Debug = 5,
        /// High-volume messages, such as peer protocol traces.
        Trace = 6,
    }
}

numeric_enum! {
    /// How a peer address was learned.
    PeerFrom: u8 {
        /// The peer connected to us.
        Incoming = 0,
        /// Local peer discovery.
        Lpd = 1,
        Tracker = 2,
        Dht = 3,
        Pex = 4,
        /// Saved in the `.resume` file.
        Resume = 5,
        /// Given in an extension handshake.
        Ltep = 6,
        /// BEP 55 holepunch.
        Holepunch = 7,
    }
}

numeric_enum! {
    Priority: i8 {
        Low = -1,
        Normal = 0,
        High = 1,
    }
}

numeric_enum! {
    PortForwardingState: u8 {
        Error = 0,
        Unmapped = 1,
        Unmapping = 2,
        Mapping = 3,
        Mapped = 4,
    }
}

numeric_enum! {
    Script: u8 {
        OnTorrentAdded = 0,
        OnTorrentDone = 1,
        OnTorrentDoneSeeding = 2,
    }
}

/// Days of the week as a bit set, as stored in `alt_speed_time_day`.
pub mod sched_day {
    pub const SUNDAY: u8 = 1 << 0;
    pub const MONDAY: u8 = 1 << 1;
    pub const TUESDAY: u8 = 1 << 2;
    pub const WEDNESDAY: u8 = 1 << 3;
    pub const THURSDAY: u8 = 1 << 4;
    pub const FRIDAY: u8 = 1 << 5;
    pub const SATURDAY: u8 = 1 << 6;
    pub const WEEKDAY: u8 = MONDAY | TUESDAY | WEDNESDAY | THURSDAY | FRIDAY;
    pub const WEEKEND: u8 = SUNDAY | SATURDAY;
    pub const ALL: u8 = WEEKDAY | WEEKEND;
}

/// Default values that are part of the documented behaviour.
pub mod defaults {
    pub const BLOCKLIST_FILENAME: &str = "blocklist.bin";
    pub const HTTP_SERVER_BASE_PATH: &str = "/transmission/";
    pub const PEER_LIMIT_GLOBAL: u16 = 200;
    pub const PEER_LIMIT_TORRENT: u16 = 50;
    pub const PEER_PORT: u16 = 51413;
    pub const RPC_PORT: u16 = 9091;
    pub const RPC_WHITELIST: &str = "127.0.0.1,::1";
    pub const RPC_RELATIVE_PATH: &str = "rpc";
    pub const WEB_RELATIVE_PATH: &str = "web/";
    pub const RPC_SESSION_ID_HEADER: &str = "X-Transmission-Session-Id";
    pub const RPC_VERSION_HEADER: &str = "X-Transmission-Rpc-Version";
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enums_convert_from_integers() {
        assert_eq!(Priority::from_i64(-1), Some(Priority::Low));
        assert_eq!(Priority::from_i64(2), None);
        assert_eq!(LogLevel::from_i64(6), Some(LogLevel::Trace));
        assert_eq!(EncryptionMode::from_i64(3), None);
    }
}
