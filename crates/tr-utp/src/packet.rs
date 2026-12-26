//! Wire format.

pub const HEADER_LEN: usize = 20;

const VERSION: u8 = 1;
const EXTENSION_SELECTIVE_ACK: u8 = 1;
const EXTENSION_BITS: u8 = 2;
const EXTENSION_BITS_LEN: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Data,
    /// The last packet of a stream.
    Fin,
    /// An acknowledgement without data.
    State,
    Reset,
    Syn,
}

impl Kind {
    fn from_wire(value: u8) -> Option<Self> {
        Some(match value {
            0 => Self::Data,
            1 => Self::Fin,
            2 => Self::State,
            3 => Self::Reset,
            4 => Self::Syn,
            _ => return None,
        })
    }

    fn to_wire(self) -> u8 {
        match self {
            Self::Data => 0,
            Self::Fin => 1,
            Self::State => 2,
            Self::Reset => 3,
            Self::Syn => 4,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    pub kind: Kind,
    pub connection_id: u16,
    /// The sender's clock when the packet left.
    pub timestamp: u32,
    /// The delay the sender measured on the last packet it received.
    pub reply_delay: u32,
    /// Free space in the sender's receive buffer, in bytes.
    pub window: u32,
    pub seq: u16,
    pub ack: u16,
}

impl Header {
    pub fn to_bytes(self) -> Vec<u8> {
        let mut out = Vec::with_capacity(HEADER_LEN);
        out.push((self.kind.to_wire() << 4) | VERSION);
        out.push(0);
        out.extend(self.connection_id.to_be_bytes());
        out.extend(self.timestamp.to_be_bytes());
        out.extend(self.reply_delay.to_be_bytes());
        out.extend(self.window.to_be_bytes());
        out.extend(self.seq.to_be_bytes());
        out.extend(self.ack.to_be_bytes());
        out
    }

    /// Encodes the header followed by a selective acknowledgement.
    pub fn to_bytes_with_selective_ack(self, mask: u32) -> Vec<u8> {
        let mut out = self.to_bytes();
        out[1] = EXTENSION_SELECTIVE_ACK;
        out.extend([0, 4]);
        out.extend(mask.to_le_bytes());
        out
    }
}

/// Updates the fields that change each time a packet is sent.
pub fn stamp(packet: &mut [u8], timestamp: u32, reply_delay: u32) {
    packet[4..8].copy_from_slice(&timestamp.to_be_bytes());
    packet[8..12].copy_from_slice(&reply_delay.to_be_bytes());
}

pub fn set_ack(packet: &mut [u8], ack: u16) {
    packet[18..20].copy_from_slice(&ack.to_be_bytes());
}

pub fn set_window(packet: &mut [u8], window: u32) {
    packet[12..16].copy_from_slice(&window.to_be_bytes());
}

/// A received packet.
#[derive(Debug, PartialEq, Eq)]
pub struct Packet<'a> {
    pub header: Header,
    /// Bit `n` is set when packet `ack + 2 + n` was received.
    pub selective_ack: Option<&'a [u8]>,
    pub payload: &'a [u8],
}

/// Returns whether a datagram has a valid uTP header.
pub fn is_utp(data: &[u8]) -> bool {
    parse_header(data).is_some()
}

fn parse_header(data: &[u8]) -> Option<(Header, u8)> {
    let fixed: &[u8; HEADER_LEN] = data.first_chunk()?;
    let kind = Kind::from_wire(fixed[0] >> 4)?;
    let extension = fixed[1];
    if fixed[0] & 0xf != VERSION || extension > EXTENSION_BITS {
        return None;
    }
    let u16_at = |at: usize| u16::from_be_bytes([fixed[at], fixed[at + 1]]);
    let u32_at =
        |at: usize| u32::from_be_bytes([fixed[at], fixed[at + 1], fixed[at + 2], fixed[at + 3]]);
    let header = Header {
        kind,
        connection_id: u16_at(2),
        timestamp: u32_at(4),
        reply_delay: u32_at(8),
        window: u32_at(12),
        seq: u16_at(16),
        ack: u16_at(18),
    };
    Some((header, extension))
}

/// Parses a datagram. `None` means it is malformed or not uTP.
pub fn parse(data: &[u8]) -> Option<Packet<'_>> {
    let (header, mut extension) = parse_header(data)?;
    let mut rest = &data[HEADER_LEN..];
    let mut selective_ack = None;
    while extension != 0 {
        let (&[next, len], after) = rest.split_first_chunk()?;
        let (body, after) = after.split_at_checked(usize::from(len))?;
        match extension {
            EXTENSION_SELECTIVE_ACK => selective_ack = Some(body),
            EXTENSION_BITS if body.len() != EXTENSION_BITS_LEN => return None,
            _ => {}
        }
        extension = next;
        rest = after;
    }
    Some(Packet { header, selective_ack, payload: rest })
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEADER: Header = Header {
        kind: Kind::Data,
        connection_id: 0x0102,
        timestamp: 0x0304_0506,
        reply_delay: 0x0708_090a,
        window: 0x0b0c_0d0e,
        seq: 0x0f10,
        ack: 0x1112,
    };

    #[test]
    fn header_round_trips() {
        let bytes = HEADER.to_bytes();
        assert_eq!(bytes[..2], [0x01, 0x00]);
        assert_eq!(bytes[2..], (1..=0x12).collect::<Vec<u8>>());
        let packet = parse(&bytes).expect("valid");
        assert_eq!(packet, Packet { header: HEADER, selective_ack: None, payload: &[] });
    }

    #[test]
    fn extensions_are_unpacked() {
        let mut bytes = HEADER.to_bytes_with_selective_ack(0x8000_0001);
        bytes.extend(b"data");
        let packet = parse(&bytes).expect("valid");
        assert_eq!(packet.selective_ack, Some(&[1, 0, 0, 0x80][..]));
        assert_eq!(packet.payload, b"data");
    }

    #[test]
    fn unknown_later_extensions_are_skipped() {
        let mut bytes = HEADER.to_bytes();
        bytes[1] = 1;
        bytes.extend([9, 1, 0xff, 0, 2, 7, 7]);
        bytes.extend(b"x");
        let packet = parse(&bytes).expect("valid");
        assert_eq!(packet.selective_ack, Some(&[0xff][..]));
        assert_eq!(packet.payload, b"x");
    }

    #[test]
    fn malformed_packets_are_rejected() {
        let good = HEADER.to_bytes();
        assert!(parse(&good[..19]).is_none());
        for (index, value) in [(0, 0x51), (0, 0x02), (1, 3), (1, 1), (1, 2)] {
            let mut bad = good.clone();
            bad[index] = value;
            assert!(parse(&bad).is_none(), "{index} {value}");
        }
        let mut short_bits = good.clone();
        short_bits[1] = 2;
        short_bits.extend([0, 1, 0]);
        assert!(parse(&short_bits).is_none());
    }
}
