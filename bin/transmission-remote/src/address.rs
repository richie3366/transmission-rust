//! The first argument, which says where the session is.

use tr_base::num::parse_int_prefix;
use tr_base::types::defaults::{HTTP_SERVER_BASE_PATH, RPC_PORT, RPC_RELATIVE_PATH};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Address {
    pub is_https: bool,
    /// The rest of the address, such as `localhost:9091/transmission/rpc`.
    pub rest: String,
}

/// Parses a number with nothing behind it.
pub fn parse_whole<T: TryFrom<i128>>(text: &str) -> Option<T> {
    parse_int_prefix(text).filter(|(_, rest)| rest.is_empty()).map(|(number, _)| number)
}

impl Default for Address {
    fn default() -> Self {
        Self::of_host("localhost", RPC_PORT)
    }
}

impl Address {
    fn of_host(host: &str, port: u16) -> Self {
        let rest = format!("{host}:{port}{HTTP_SERVER_BASE_PATH}{RPC_RELATIVE_PATH}");
        Self { is_https: false, rest }
    }

    /// Takes a port, a host, both, or an address without its last part `rpc`.
    #[must_use]
    pub fn parse(text: &str) -> Self {
        for (scheme, is_https) in [("http://", false), ("https://", true)] {
            if let Some(rest) = text.strip_prefix(scheme) {
                let rest = format!("{}/{RPC_RELATIVE_PATH}", rest.trim_end_matches('/'));
                return Self { is_https, rest };
            }
        }
        if let Some(port) = parse_whole(text) {
            return Self::of_host("localhost", port);
        }
        match text.split_once(':') {
            None => Self::of_host(text, RPC_PORT),
            Some((host, port)) if !port.contains(':') => match parse_whole(port) {
                Some(port) => Self::of_host(host, port),
                None => Self::default(),
            },
            // Several colons mean IPv6.
            Some(_) if text.starts_with('[') => match text.rsplit_once("]:") {
                Some((host, port)) if let Some(port) = parse_whole(port) => {
                    Self::of_host(&format!("{host}]"), port)
                }
                _ => Self::of_host(text, RPC_PORT),
            },
            Some(_) => Self::of_host(&format!("[{text}]"), RPC_PORT),
        }
    }

    /// The host without a port, and whether there is a user name in the address.
    #[must_use]
    pub fn host(&self) -> (&str, bool) {
        let authority = self.rest.split('/').next().unwrap_or_default();
        let (has_user, host) = match authority.rsplit_once('@') {
            Some((_, host)) => (true, host),
            None => (false, authority),
        };
        let host = match host.strip_prefix('[').and_then(|host| host.split_once(']')) {
            Some((host, _)) => host,
            None => host.split(':').next().unwrap_or_default(),
        };
        (host, has_user)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_can_be_short() {
        for (text, expected) in [
            ("99", "localhost:99/transmission/rpc"),
            ("a.example", "a.example:9091/transmission/rpc"),
            ("a.example:80", "a.example:80/transmission/rpc"),
            ("a.example:x", "localhost:9091/transmission/rpc"),
            ("::1", "[::1]:9091/transmission/rpc"),
            ("[::1]", "[::1]:9091/transmission/rpc"),
            ("[::1]:80", "[::1]:80/transmission/rpc"),
            ("http://a.example/x/", "a.example/x/rpc"),
            ("http://a.example/x", "a.example/x/rpc"),
        ] {
            assert_eq!(Address::parse(text), Address { is_https: false, rest: expected.into() });
        }
        assert!(Address::parse("https://a.example").is_https);
    }

    #[test]
    fn the_host_is_found() {
        assert_eq!(Address::parse("http://me:x@a.example:9/t").host(), ("a.example", true));
        assert_eq!(Address::parse("::1").host(), ("::1", false));
        assert_eq!(Address::default().host(), ("localhost", false));
    }
}
