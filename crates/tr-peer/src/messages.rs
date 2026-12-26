//! Messages between peers, after the handshake.
//!
//! See [BEP 3](https://www.bittorrent.org/beps/bep_0003.html) and, for the fast extension,
//! [BEP 6](https://www.bittorrent.org/beps/bep_0006.html).

use tr_base::block_info::BLOCK_SIZE;
use tr_base::types::PieceIndex;

const LEN_LEN: usize = 4;
/// Piece index and offset.
const PIECE_HEADER_LEN: usize = 8;

/// No message has a reason to be larger, except for a bitfield of a huge torrent.
const MAX_MESSAGE_LEN: usize = 1024 * 1024;

mod id {
    pub const CHOKE: u8 = 0;
    pub const UNCHOKE: u8 = 1;
    pub const INTERESTED: u8 = 2;
    pub const NOT_INTERESTED: u8 = 3;
    pub const HAVE: u8 = 4;
    pub const BITFIELD: u8 = 5;
    pub const REQUEST: u8 = 6;
    pub const PIECE: u8 = 7;
    pub const CANCEL: u8 = 8;
    pub const DHT_PORT: u8 = 9;
    pub const SUGGEST: u8 = 13;
    pub const HAVE_ALL: u8 = 14;
    pub const HAVE_NONE: u8 = 15;
    pub const REJECT: u8 = 16;
    pub const ALLOWED_FAST: u8 = 17;
    pub const EXTENDED: u8 = 20;
}

/// A part of a piece.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BlockRequest {
    pub piece: PieceIndex,
    pub offset: u32,
    pub length: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Message<'a> {
    KeepAlive,
    Choke,
    Unchoke,
    Interested,
    NotInterested,
    Have(PieceIndex),
    Bitfield(&'a [u8]),
    Request(BlockRequest),
    Piece {
        piece: PieceIndex,
        offset: u32,
        data: &'a [u8],
    },
    Cancel(BlockRequest),
    /// The peer's port for the DHT (BEP 5).
    DhtPort(u16),
    // These belong to the fast extension.
    Suggest(PieceIndex),
    HaveAll,
    HaveNone,
    Reject(BlockRequest),
    AllowedFast(PieceIndex),
    /// A message whose ID was agreed on in the extension handshake (BEP 10).
    Extended {
        id: u8,
        payload: &'a [u8],
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("the message is too long")]
    TooLong,
    #[error("the message has an unknown type or the wrong length")]
    Malformed,
}

impl Message<'_> {
    /// Appends the message to `out`.
    pub fn encode(&self, out: &mut Vec<u8>) {
        let start = out.len();
        out.extend([0; LEN_LEN]);
        let request = |request: &BlockRequest| {
            [request.piece, request.offset, request.length].map(u32::to_be_bytes)
        };
        match self {
            Self::KeepAlive => {}
            Self::Choke => out.push(id::CHOKE),
            Self::Unchoke => out.push(id::UNCHOKE),
            Self::Interested => out.push(id::INTERESTED),
            Self::NotInterested => out.push(id::NOT_INTERESTED),
            Self::Have(piece) => {
                out.push(id::HAVE);
                out.extend(piece.to_be_bytes());
            }
            Self::Bitfield(bits) => {
                out.push(id::BITFIELD);
                out.extend_from_slice(bits);
            }
            Self::Request(block) => {
                out.push(id::REQUEST);
                out.extend(request(block).as_flattened());
            }
            Self::Piece { piece, offset, data } => {
                out.push(id::PIECE);
                out.extend(piece.to_be_bytes());
                out.extend(offset.to_be_bytes());
                out.extend_from_slice(data);
            }
            Self::Cancel(block) => {
                out.push(id::CANCEL);
                out.extend(request(block).as_flattened());
            }
            Self::DhtPort(port) => {
                out.push(id::DHT_PORT);
                out.extend(port.to_be_bytes());
            }
            Self::Suggest(piece) => {
                out.push(id::SUGGEST);
                out.extend(piece.to_be_bytes());
            }
            Self::HaveAll => out.push(id::HAVE_ALL),
            Self::HaveNone => out.push(id::HAVE_NONE),
            Self::Reject(block) => {
                out.push(id::REJECT);
                out.extend(request(block).as_flattened());
            }
            Self::AllowedFast(piece) => {
                out.push(id::ALLOWED_FAST);
                out.extend(piece.to_be_bytes());
            }
            Self::Extended { id, payload } => {
                out.extend([id::EXTENDED, *id]);
                out.extend_from_slice(payload);
            }
        }
        let len = u32::try_from(out.len() - start - LEN_LEN).unwrap_or(u32::MAX);
        out[start..start + LEN_LEN].copy_from_slice(&len.to_be_bytes());
    }
}

fn numbers<const N: usize>(payload: &[u8]) -> Result<[u32; N], Error> {
    let (numbers, []) = payload.as_chunks::<4>() else {
        return Err(Error::Malformed);
    };
    let numbers: &[[u8; 4]; N] = numbers.try_into().map_err(|_| Error::Malformed)?;
    Ok(numbers.map(u32::from_be_bytes))
}

fn block_request(payload: &[u8]) -> Result<BlockRequest, Error> {
    let [piece, offset, length] = numbers(payload)?;
    Ok(BlockRequest { piece, offset, length })
}

fn one(payload: &[u8]) -> Result<u32, Error> {
    numbers::<1>(payload).map(|[number]| number)
}

/// Reads the message at the start of `data`. Returns it with its length, or `None` if it is
/// not complete.
///
/// `piece_count` is unknown until we have the description of the torrent.
pub fn decode(
    data: &[u8],
    piece_count: Option<PieceIndex>,
) -> Result<Option<(Message<'_>, usize)>, Error> {
    let Some((len, rest)) = data.split_first_chunk::<LEN_LEN>() else {
        return Ok(None);
    };
    let len = u32::from_be_bytes(*len) as usize;
    let bitfield_len = piece_count.map(|count| (count as usize).div_ceil(8));
    if len > MAX_MESSAGE_LEN.max(bitfield_len.unwrap_or(0) + 1) {
        return Err(Error::TooLong);
    }
    let Some(message) = rest.get(..len) else {
        return Ok(None);
    };
    let Some((&id, payload)) = message.split_first() else {
        return Ok(Some((Message::KeepAlive, LEN_LEN)));
    };
    let empty = |message| if payload.is_empty() { Ok(message) } else { Err(Error::Malformed) };
    let message = match id {
        id::CHOKE => empty(Message::Choke)?,
        id::UNCHOKE => empty(Message::Unchoke)?,
        id::INTERESTED => empty(Message::Interested)?,
        id::NOT_INTERESTED => empty(Message::NotInterested)?,
        id::HAVE => Message::Have(one(payload)?),
        id::BITFIELD if bitfield_len.is_none_or(|len| len == payload.len()) => {
            Message::Bitfield(payload)
        }
        id::REQUEST => Message::Request(block_request(payload)?),
        id::PIECE if payload.len() <= PIECE_HEADER_LEN + BLOCK_SIZE as usize => {
            let (header, data) =
                payload.split_at_checked(PIECE_HEADER_LEN).ok_or(Error::Malformed)?;
            let [piece, offset] = numbers(header)?;
            Message::Piece { piece, offset, data }
        }
        id::CANCEL => Message::Cancel(block_request(payload)?),
        id::DHT_PORT => {
            let port = payload.try_into().map_err(|_| Error::Malformed)?;
            Message::DhtPort(u16::from_be_bytes(port))
        }
        id::SUGGEST => Message::Suggest(one(payload)?),
        id::HAVE_ALL => empty(Message::HaveAll)?,
        id::HAVE_NONE => empty(Message::HaveNone)?,
        id::REJECT => Message::Reject(block_request(payload)?),
        id::ALLOWED_FAST => Message::AllowedFast(one(payload)?),
        id::EXTENDED => {
            let (&id, payload) = payload.split_first().ok_or(Error::Malformed)?;
            Message::Extended { id, payload }
        }
        _ => return Err(Error::Malformed),
    };
    Ok(Some((message, LEN_LEN + len)))
}

#[cfg(test)]
mod tests {
    use super::*;

    const BLOCK: BlockRequest = BlockRequest { piece: 1, offset: 2, length: 3 };

    fn encoded(message: Message<'_>) -> Vec<u8> {
        let mut out = Vec::new();
        message.encode(&mut out);
        out
    }

    #[test]
    fn messages_round_trip() {
        let messages = [
            Message::KeepAlive,
            Message::Choke,
            Message::Unchoke,
            Message::Interested,
            Message::NotInterested,
            Message::Have(7),
            Message::Bitfield(&[1, 2]),
            Message::Request(BLOCK),
            Message::Piece { piece: 1, offset: 2, data: b"data" },
            Message::Cancel(BLOCK),
            Message::DhtPort(6881),
            Message::Suggest(8),
            Message::HaveAll,
            Message::HaveNone,
            Message::Reject(BLOCK),
            Message::AllowedFast(9),
            Message::Extended { id: 3, payload: b"de" },
        ];
        let mut stream = Vec::new();
        for message in &messages {
            message.encode(&mut stream);
        }
        let mut rest = &stream[..];
        for message in messages {
            let (decoded, len) = decode(rest, Some(12)).expect("valid").expect("complete");
            assert_eq!(decoded, message);
            rest = &rest[len..];
        }
        assert_eq!(rest, b"");
    }

    #[test]
    fn the_format_is_right() {
        assert_eq!(encoded(Message::KeepAlive), [0; 4]);
        assert_eq!(encoded(Message::Unchoke), [0, 0, 0, 1, 1]);
        let request = [0, 0, 0, 13, 6, 0, 0, 0, 1, 0, 0, 0, 2, 0, 0, 0, 3];
        assert_eq!(encoded(Message::Request(BLOCK)), request);
        assert_eq!(encoded(Message::DhtPort(258)), [0, 0, 0, 3, 9, 1, 2]);
        assert_eq!(encoded(Message::Extended { id: 1, payload: b"x" }), [0, 0, 0, 3, 20, 1, b'x']);
    }

    #[test]
    fn incomplete_messages_need_more_data() {
        let bytes = encoded(Message::Request(BLOCK));
        for len in 0..bytes.len() {
            assert_eq!(decode(&bytes[..len], None), Ok(None));
        }
    }

    #[test]
    fn malformed_messages_are_errors() {
        for bytes in [
            &[0, 0, 0, 2, 0, 0][..],
            &[0, 0, 0, 1, 4],
            &[0, 0, 0, 1, 7],
            &[0, 0, 0, 1, 20],
            &[0, 0, 0, 1, 99],
            &[0, 0, 0, 3, 5, 0, 0],
            &[0, 0, 0, 4, 9, 0, 0, 0],
        ] {
            assert_eq!(decode(bytes, Some(8)), Err(Error::Malformed), "{bytes:?}");
        }
        let data = vec![0; BLOCK_SIZE as usize + 1];
        let bytes = encoded(Message::Piece { piece: 0, offset: 0, data: &data });
        assert_eq!(decode(&bytes, Some(8)), Err(Error::Malformed));
        assert_eq!(decode(&[0x7f, 0, 0, 0], Some(8)), Err(Error::TooLong));
        // Any length may be right while the number of pieces is unknown.
        assert!(decode(&[0, 0, 0, 3, 5, 0, 0], None).is_ok_and(|message| message.is_some()));
    }

    #[test]
    fn huge_torrents_have_huge_bitfields() {
        let pieces = 16_000_000;
        let bytes = encoded(Message::Bitfield(&vec![0; 2_000_000]));
        assert!(decode(&bytes, Some(pieces)).is_ok_and(|message| message.is_some()));
        assert_eq!(decode(&bytes, Some(8)), Err(Error::TooLong));
    }
}
