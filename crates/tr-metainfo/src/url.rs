//! Parses URLs, more leniently than the standards ask.

use tr_base::net::parse_address;
use tr_base::num::parse_int;
use tr_base::strings::strip;

/// The parts of `http://example.com:80/over/there?name=ferret#nose`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Url<'a> {
    /// `http`
    pub scheme: &'a str,
    /// `example.com:80`
    pub authority: &'a str,
    /// `example.com`, or `[::1]` with its brackets
    pub host: &'a str,
    /// `80`, or the scheme's default port
    pub port: u16,
    /// `/over/there`
    pub path: &'a str,
    /// `name=ferret`
    pub query: &'a str,
    /// `nose`
    pub fragment: &'a str,
}

fn default_port(scheme: &str) -> Option<u16> {
    match scheme {
        "ftp" => Some(21),
        "http" | "udp" => Some(80),
        "https" => Some(443),
        "sftp" => Some(22),
        _ => None,
    }
}

/// Splits before the first of `delimiters`.
fn split_before<'a>(text: &'a str, delimiters: &[char]) -> (&'a str, &'a str) {
    text.split_at(text.find(delimiters).unwrap_or(text.len()))
}

impl<'a> Url<'a> {
    #[must_use]
    pub fn parse(text: &'a str) -> Option<Self> {
        let text = strip(text);

        // Magnet links often contain unescaped text, so they skip the check for valid characters.
        // They have no authority, but some libraries write an empty one: `magnet:///?xt=...`.
        if let Some(rest) = text.strip_prefix("magnet:")
            && let Some(query) = rest.trim_start_matches('/').strip_prefix('?')
        {
            return Some(Self { scheme: "magnet", query, ..Self::default() });
        }

        let is_valid = |byte: u8| byte.is_ascii_graphic();
        if text.is_empty() || !text.bytes().all(is_valid) {
            return None;
        }

        let mut url = Self::default();
        let (scheme, mut rest) = text.split_once(':').unwrap_or((text, ""));
        if scheme.is_empty() {
            return None;
        }
        url.scheme = scheme;

        if let Some(after) = rest.strip_prefix("//") {
            (url.authority, rest) = split_before(after, &['/', '?', '#']);
            (url.host, url.port) = Self::parse_authority(scheme, url.authority)?;
        }
        (url.path, rest) = split_before(rest, &['?', '#']);
        if let Some(after) = rest.strip_prefix('?') {
            (url.query, rest) = split_before(after, &['#']);
        }
        url.fragment = rest.strip_prefix('#').unwrap_or("");
        Some(url)
    }

    fn parse_authority(scheme: &str, authority: &'a str) -> Option<(&'a str, u16)> {
        let (host, port) = if authority.starts_with('[') {
            authority.split_at(authority.find(']')? + 1)
        } else if authority.matches(':').count() > 1 {
            // An IPv6 address without brackets. Not allowed, but some users write it.
            (authority, "")
        } else {
            split_before(authority, &[':'])
        };

        let port = if port.is_empty() {
            default_port(scheme)?
        } else {
            parse_int(port.strip_prefix(':')?).filter(|port| *port != 0)?
        };
        Some((host, port))
    }

    /// Like [`Self::parse`], but only for schemes that trackers use.
    #[must_use]
    pub fn parse_tracker(text: &'a str) -> Option<Self> {
        Self::parse(text).filter(|url| matches!(url.scheme, "http" | "https" | "udp"))
    }

    /// The host as other libraries expect it: `::1` for `[::1]`.
    #[must_use]
    pub fn host_without_brackets(&self) -> &'a str {
        self.host.strip_prefix('[').and_then(|host| host.strip_suffix(']')).unwrap_or(self.host)
    }

    /// The name that people know a site by: `example` for `www.example.co.uk`.
    ///
    /// IP addresses are returned unchanged.
    #[must_use]
    pub fn site_name(&self) -> &'a str {
        if self.host.is_empty() || parse_address(self.host).is_some() {
            return self.host;
        }
        let lower = self.host.to_ascii_lowercase();
        let skip = psl::domain_str(&lower).map_or(0, |domain| lower.len() - domain.len());
        let domain = &self.host[skip..];
        domain.split_once('.').map_or(domain, |(name, _)| name)
    }

    /// The `key=value` pairs in the query. A missing value is empty.
    pub fn query_entries(&self) -> impl Iterator<Item = (&'a str, &'a str)> + use<'a> {
        self.query.split_terminator('&').map(|entry| entry.split_once('=').unwrap_or((entry, "")))
    }
}

/// Whether `text` is a URL for a tracker.
#[must_use]
pub fn is_valid_tracker(text: &str) -> bool {
    Url::parse_tracker(text).is_some()
}

/// Whether `text` is a URL that Transmission can use.
#[must_use]
pub fn is_valid(text: &str) -> bool {
    Url::parse(text)
        .is_some_and(|url| matches!(url.scheme, "http" | "https" | "ftp" | "sftp" | "udp"))
}

/// A tracker's URL without its path and query, which can hold a user's private key.
#[must_use]
pub fn tracker_log_name(text: &str) -> String {
    match Url::parse(text) {
        Some(url) => format!("{}://{}:{}", url.scheme, url.host, url.port),
        None => text.to_owned(),
    }
}

/// Escapes everything except letters, digits and `-_.~`.
#[must_use]
pub fn percent_encode(bytes: &[u8]) -> String {
    encode(bytes, false)
}

/// Escapes the names in a path, and keeps the slashes between them.
#[must_use]
pub fn percent_encode_path(path: &str) -> String {
    let names: Vec<_> = path.split('/').map(|name| percent_encode(name.as_bytes())).collect();
    names.join("/")
}

/// Escapes only what is never allowed in a URL, so a URL stays a URL.
#[must_use]
pub fn percent_encode_url(url: &str) -> String {
    encode(url.as_bytes(), true)
}

fn encode(bytes: &[u8], keep_reserved: bool) -> String {
    let mut out = String::with_capacity(bytes.len());
    for &byte in bytes {
        let is_unreserved = byte.is_ascii_alphanumeric() || b"-_.~".contains(&byte);
        let is_reserved = b"!*();:@&=+$,/?%#[]'".contains(&byte);
        if is_unreserved || (keep_reserved && is_reserved) {
            out.push(char::from(byte));
        } else {
            out += &format!("%{byte:02X}");
        }
    }
    out
}

/// Replaces `%41` with `A`. Invalid escapes are kept as they are.
#[must_use]
pub fn percent_decode(text: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len());
    let mut rest = text.as_bytes();
    while let Some((&byte, tail)) = rest.split_first() {
        let digit = |i: usize| tail.get(i).and_then(|digit| char::from(*digit).to_digit(16));
        if byte == b'%'
            && let (Some(high), Some(low)) = (digit(0), digit(1))
        {
            out.push((high << 4 | low) as u8);
            rest = &tail[2..];
        } else {
            out.push(byte);
            rest = tail;
        }
    }
    out
}

/// The standard text for an HTTP status code. Zero means there was no response.
#[must_use]
pub fn http_status_text(code: u16) -> &'static str {
    match code {
        0 => "No Response",
        101 => "Switching Protocols",
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        203 => "Non-Authoritative Information",
        204 => "No Content",
        205 => "Reset Content",
        206 => "Partial Content",
        300 => "Multiple Choices",
        301 => "Moved Permanently",
        302 => "Found",
        303 => "See Other",
        304 => "Not Modified",
        305 => "Use Proxy",
        306 => " (Unused)",
        307 => "Temporary Redirect",
        400 => "Bad Request",
        401 => "Unauthorized",
        402 => "Payment Required",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        406 => "Not Acceptable",
        407 => "Proxy Authentication Required",
        408 => "Request Timeout",
        409 => "Conflict",
        410 => "Gone",
        411 => "Length Required",
        412 => "Precondition Failed",
        413 => "Request Entity Too Large",
        414 => "Request-URI Too Long",
        415 => "Unsupported Media Type",
        416 => "Requested Range Not Satisfiable",
        417 => "Expectation Failed",
        421 => "Misdirected Request",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        505 => "HTTP Version Not Supported",
        _ => "Unknown Error",
    }
}
