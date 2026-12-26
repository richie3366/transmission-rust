//! Finds out which program a peer uses from its peer ID (BEP 20).

mod table;

use tr_base::num::parse_int_prefix_radix;
use tr_base::strings::to_utf8;
use tr_base::types::PeerId;

/// How a program encodes its version in the peer ID.
#[derive(Clone, Copy, Debug)]
enum Format {
    Amazon,
    Aria2,
    Bitbuddy,
    Bitlord,
    Bitrocket,
    BitsOnWheels,
    BittorrentDna,
    Blizzard,
    Btpd,
    Burst,
    Ctorrent,
    Folx,
    FourDigit,
    Ktorrent,
    Mainline,
    Mediaget,
    Mldonkey,
    NoVersion,
    Opera,
    Picotorrent,
    Plus,
    Qvod,
    ThreeDigit,
    Transmission,
    TwoMajorTwoMinor,
    Utorrent,
    Xbt,
    Xfplay,
    Xtorrent,
}

/// A version digit that continues after `9` with `A` for 10 and `a` for 36.
fn base62(ch: u8) -> String {
    match ch {
        b'0'..=b'9' => (ch - b'0').to_string(),
        b'A'..=b'Z' => (ch - b'A' + 10).to_string(),
        b'a'..=b'z' => (ch - b'a' + 36).to_string(),
        _ => "x".to_owned(),
    }
}

/// The number at the start of `text`, or zero.
fn number(text: &[u8], radix: u32) -> i32 {
    std::str::from_utf8(text)
        .ok()
        .or_else(|| std::str::from_utf8(&text[..1]).ok())
        .and_then(|text| parse_int_prefix_radix(text, radix))
        .map_or(0, |(value, _)| value)
}

fn stage(ch: u8) -> &'static str {
    match ch {
        b'b' | b'B' => " (Beta)",
        b'd' => " (Debug)",
        b'x' | b'X' | b'Z' => " (Dev)",
        _ => "",
    }
}

impl Format {
    /// The text after the program's name.
    fn version(self, id: &PeerId) -> Vec<u8> {
        let digit = |i: usize| base62(id[i]);
        let decimal = |i: usize| number(&id[i..i + 2], 10);
        let digits =
            |range: std::ops::RangeInclusive<usize>| range.map(digit).collect::<Vec<_>>().join(".");
        /// Joins text and raw bytes of the peer ID.
        macro_rules! join {
            ($($part:expr),+) => { [$(AsRef::<[u8]>::as_ref(&$part)),+].concat() };
        }

        match self {
            Self::NoVersion => Vec::new(),
            Self::ThreeDigit => join!(" ", digits(3..=5)),
            Self::FourDigit => join!(" ", digits(3..=6)),
            Self::TwoMajorTwoMinor => format!(" {}.{:02}", decimal(3), decimal(5)).into(),
            Self::Amazon => join!(" ", [id[3]], ".", [id[5]], ".", [id[7]]),
            Self::Aria2 if id[4] == b'-' && id[6] == b'-' && id[8] == b'-' => {
                join!(" ", [id[3]], ".", [id[5]], ".", [id[7]])
            }
            Self::Aria2 if id[4] == b'-' && id[7] == b'-' && id[9] == b'-' => {
                join!(" ", [id[3]], ".", id[5..7], ".", [id[8]])
            }
            Self::Aria2 => Vec::new(),
            Self::Bitbuddy => join!(" ", [id[3]], ".", id[4..7]),
            Self::Bitlord => join!(" ", [id[3]], ".", [id[4]], ".", [id[5]], "-", id[6..9]),
            Self::Bitrocket => join!(" ", [id[3]], ".", [id[4]], " (", id[5..7], ")"),
            Self::BitsOnWheels => match &id[4..7] {
                b"A0B" => b" 1.0.5".to_vec(),
                b"A0C" => b" 1.0.6".to_vec(),
                _ => join!(" ", [id[4]], ".", [id[5]], ".", [id[6]]),
            },
            Self::BittorrentDna => format!(" {}.{}.{}", decimal(3), decimal(5), decimal(7)).into(),
            Self::Blizzard => {
                let (major, minor) = (id[3].cast_signed(), id[4].cast_signed());
                format!(" {}{minor}", i32::from(major) + 1).into()
            }
            Self::Btpd => join!(" ", id[5..8]),
            Self::Burst => join!(" ", [id[5]], ".", [id[7]], ".", [id[9]]),
            Self::Ctorrent => join!(" ", digits(3..=4), ".", id[5..7]),
            Self::Folx => join!(" ", digit(3), ".x"),
            Self::Ktorrent => match id[5] {
                b'D' => join!(" ", digits(3..=4), " Dev ", digit(6)),
                b'R' => join!(" ", digits(3..=4), " RC ", digit(6)),
                _ => join!(" ", digits(3..=5)),
            },
            // `M1-2-3--` or `M1-23-4-`
            Self::Mainline if id[4] == b'-' && id[6] == b'-' => {
                join!(" ", [id[1]], ".", [id[3]], ".", [id[5]])
            }
            Self::Mainline if id[5] == b'-' => {
                join!(" ", [id[1]], ".", id[3..5], ".", [id[6]])
            }
            Self::Mainline => Vec::new(),
            Self::Mediaget => join!(" ", digits(3..=4)),
            Self::Mldonkey => join!(" ", id[3..8]),
            Self::Opera => join!(" ", id[2..6]),
            Self::Picotorrent => join!(" ", digit(3), ".", id[4..6], ".", digit(6)),
            Self::Plus => join!(" ", [id[4]], ".", id[5..7]),
            Self::Qvod => join!(" ", digits(4..=7)),
            Self::Transmission => match &id[3..6] {
                b"000" => join!(" 0.", [id[6]]),
                [b'0', b'0', _] => format!(" 0.{:02}", decimal(5)).into(),
                [..=b'3', _, _] => {
                    format!(" {}.{:02}{}", digit(3), decimal(4), stage(id[6])).into()
                }
                _ => join!(" ", digits(3..=5), stage(id[6])),
            },
            Self::Utorrent => {
                let hex = |i: usize| number(&id[i..=i], 16);
                if id[7] == b'-' {
                    format!(" {}.{}.{}{}", hex(3), hex(4), hex(5), stage(id[6])).into()
                } else {
                    // Longer versions use the place of the final dash.
                    format!(" {}.{}.{}{}", hex(3), hex(4), decimal(5), stage(id[7])).into()
                }
            }
            Self::Xbt => join!(" ", [id[3]], ".", [id[4]], ".", [id[5]], stage(id[6])),
            Self::Xfplay if id[6] == b'0' => join!(" ", digits(3..=5)),
            Self::Xfplay => join!(" ", [id[3]], ".", [id[4]], ".", id[5..7]),
            Self::Xtorrent => join!(" ", digits(3..=4), format!(" ({}", decimal(5))),
        }
    }
}

/// `S58B-----` is Shad0w 5.8.11: a letter, then up to five version digits, padded with dashes.
fn decode_shadow_style(id: &PeerId) -> Option<String> {
    const DIGITS: &[u8; 64] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz.-";

    if &id[6..9] != b"---" {
        return None;
    }
    let name = match id[0] {
        b'A' => "ABC",
        b'O' => "Osprey",
        b'Q' => "BTQueue",
        b'R' => "Tribler",
        b'S' => "Shad0w",
        b'T' => "BitTornado",
        b'U' => "UPnP NAT Bit Torrent",
        _ => return None,
    };
    let len = id[1..6]
        .iter()
        .rposition(|ch| *ch != b'-')
        .map_or(0, |i| i + 1);
    let digits = id[1..=len]
        .iter()
        .map(|ch| {
            DIGITS
                .iter()
                .position(|digit| digit == ch)
                .map(|value| value.to_string())
        })
        .collect::<Option<Vec<_>>>()?;
    Some(format!("{name} {}", digits.join(".")).trim_end().to_owned())
}

/// `exbc` followed by two version bytes. BitLord adds `LORD`.
fn decode_bitcomet_style(id: &PeerId) -> Option<String> {
    let modification = match &id[..4] {
        b"exbc" => "",
        b"FUTB" => "(Solidox Mod) ",
        b"xUTB" => "(Mod 2) ",
        _ => return None,
    };
    let name = if &id[6..10] == b"LORD" {
        "BitLord"
    } else {
        "BitComet"
    };
    Some(format!("{name} {modification}{}.{:02}", id[4], id[5]))
}

/// The name and version of the program that uses `id`.
///
/// If it is not known, the start of the ID is returned with unprintable bytes escaped.
#[must_use]
pub fn client_name(id: &PeerId) -> String {
    if let Some(name) = decode_shadow_style(id).or_else(|| decode_bitcomet_style(id)) {
        return name;
    }
    if id[0] == 0 && &id[2..4] == b"BS" {
        return format!(
            "BitSpirit {}",
            if id[1] == 0 { 1 } else { id[1].cast_signed() }
        );
    }

    let known = table::CLIENTS
        .iter()
        .find(|(prefix, _, _)| id.starts_with(prefix.as_bytes()));
    if let Some((_, name, format)) = known {
        return to_utf8(&[name.as_bytes(), &format.version(id)].concat());
    }

    id[..8]
        .iter()
        .map(|byte| match byte {
            b' '..=b'~' => char::from(*byte).to_string(),
            _ => format!("%{byte:02X}"),
        })
        .collect()
}
