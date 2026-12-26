//! Constants of the JSON-RPC 2.0 protocol, with Transmission's own error codes.

pub const VERSION: &str = "2.0";

macro_rules! error_codes {
    ($($name:ident = $code:expr, $message:expr;)+) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        #[repr(i16)]
        pub enum ErrorCode {
            $($name = $code),+
        }

        impl ErrorCode {
            pub const ALL: &'static [Self] = &[$(Self::$name),+];

            #[must_use]
            pub fn message(self) -> &'static str {
                match self {
                    $(Self::$name => $message),+
                }
            }

            #[must_use]
            pub fn code(self) -> i64 {
                self as i64
            }
        }
    };
}

error_codes! {
    ParseError = -32700, "Parse error";
    InvalidRequest = -32600, "Invalid Request";
    MethodNotFound = -32601, "Method not found";
    InvalidParams = -32602, "Invalid params";
    InternalError = -32603, "Internal error";
    Success = 0, "success";
    SetAnnounceList = 1, "error setting announce list";
    InvalidTrackerList = 2, "Invalid tracker list";
    PathNotAbsolute = 3, "path is not absolute";
    UnrecognizedInfo = 4, "unrecognized info";
    SystemError = 5, "system error";
    FileIndexOutOfRange = 6, "file index out of range";
    PieceIndexOutOfRange = 7, "piece index out of range";
    HttpError = 8, "HTTP error from backend service";
    CorruptTorrent = 9, "invalid or corrupt torrent file";
    InvalidBlocklistData = 10, "couldn't parse any valid blocklist rules";
}
