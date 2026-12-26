//! Messages between nodes, in bencoding.

use tr_base::net::{AddressFamily, SocketAddress};
use tr_base::types::Sha1Digest;
use tr_variant::benc::{self, write_int, write_string};
use tr_variant::{Map, Variant};

use crate::id::NodeId;

const MAX_TRANSACTION_LEN: usize = 128;
const MAX_TOKEN_LEN: usize = 128;
const MAX_NODES: usize = 16;
const MAX_VALUES: usize = 340;

/// Which address families a node should list in its answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Want {
    pub v4: bool,
    pub v6: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Query {
    Ping,
    FindNode {
        target: NodeId,
    },
    /// The hash is `None` if the sender left it out.
    GetPeers {
        info_hash: Option<Sha1Digest>,
    },
    AnnouncePeer {
        info_hash: Option<Sha1Digest>,
        port: Option<u16>,
        token: Vec<u8>,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Reply {
    pub nodes: Vec<(NodeId, SocketAddress)>,
    /// Proves to the sender that we own our address. Needed for an announcement.
    pub token: Vec<u8>,
    pub values: Vec<SocketAddress>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Body {
    Query {
        query: Query,
        want: Option<Want>,
    },
    /// `None` if the list of nodes is malformed.
    Reply(Option<Reply>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Message {
    pub transaction: Vec<u8>,
    pub sender: NodeId,
    pub body: Body,
}

fn digest(map: &Map, key: &str) -> Option<Sha1Digest> {
    map.get(key)?.as_bytes()?.try_into().ok()
}

fn bytes(map: &Map, key: &str, limit: usize) -> Vec<u8> {
    map.get(key)
        .and_then(Variant::as_bytes)
        .filter(|bytes| bytes.len() <= limit)
        .map(<[u8]>::to_vec)
        .unwrap_or_default()
}

fn port(map: &Map, key: &str) -> Option<u16> {
    map.get(key)?.as_i64()?.try_into().ok().filter(|&port| port != 0)
}

fn parse_nodes(map: &Map, family: AddressFamily, out: &mut Vec<(NodeId, SocketAddress)>) -> bool {
    let key = match family {
        AddressFamily::V4 => "nodes",
        AddressFamily::V6 => "nodes6",
    };
    let Some(bytes) = map.get(key).and_then(Variant::as_bytes) else {
        return true;
    };
    let chunks = bytes.chunks_exact(20 + family.compact_len());
    let is_complete = chunks.remainder().is_empty();
    out.extend(chunks.take(MAX_NODES).filter_map(|chunk| {
        let (id, address) = chunk.split_first_chunk()?;
        Some((*id, SocketAddress::from_compact(address)?))
    }));
    is_complete
}

fn parse_reply(map: &Map) -> Option<Reply> {
    let mut nodes = Vec::new();
    let is_valid = parse_nodes(map, AddressFamily::V4, &mut nodes)
        & parse_nodes(map, AddressFamily::V6, &mut nodes);
    let values = map
        .list("values")
        .unwrap_or_default()
        .iter()
        .filter_map(|value| SocketAddress::from_compact(value.as_bytes()?))
        .take(MAX_VALUES)
        .collect();
    is_valid.then(|| Reply { nodes, token: bytes(map, "token", MAX_TOKEN_LEN), values })
}

fn parse_query(message: &Map, args: &Map) -> Option<Body> {
    let info_hash = digest(args, "info_hash").filter(|hash| *hash != [0; 20]);
    let query = match message.get("q")?.as_bytes()? {
        b"ping" => Query::Ping,
        b"find_node" => Query::FindNode { target: digest(args, "target").unwrap_or_default() },
        b"get_peers" => Query::GetPeers { info_hash },
        b"announce_peer" => Query::AnnouncePeer {
            info_hash,
            // `None` stands for the port the message came from.
            port: match port(args, "implied_port") {
                Some(_) => None,
                None => Some(port(args, "port").unwrap_or(0)),
            },
            token: bytes(args, "token", MAX_TOKEN_LEN),
        },
        _ => return None,
    };
    let want = args.list("want").map(|list| {
        let has = |name: &[u8]| list.iter().any(|item| item.as_bytes() == Some(name));
        Want { v4: has(b"n4"), v6: has(b"n6") }
    });
    Some(Body::Query { query, want: want.filter(|want| want.v4 || want.v6) })
}

/// Parses a message. Returns `None` for errors that nodes report, and for anything unusable.
pub fn parse(data: &[u8]) -> Option<Message> {
    let value = benc::parse(data).ok()?;
    let message = value.as_map()?;
    let (arguments, body) = match message.get("y")?.as_bytes()? {
        b"q" => {
            let arguments = message.map("a")?;
            (arguments, parse_query(message, arguments)?)
        }
        b"r" => {
            let arguments = message.map("r")?;
            (arguments, Body::Reply(parse_reply(arguments)))
        }
        _ => return None,
    };
    Some(Message {
        transaction: bytes(message, "t", MAX_TRANSACTION_LEN),
        sender: digest(arguments, "id").filter(|id| *id != [0; 20])?,
        body,
    })
}

fn write_end(kind: &[u8], transaction: &[u8], out: &mut Vec<u8>) {
    write_string(b"t", out);
    write_string(transaction, out);
    write_string(b"y", out);
    write_string(kind, out);
    out.push(b'e');
}

pub fn encode_query(
    my_id: &NodeId,
    query: &Query,
    want: Option<Want>,
    transaction: &[u8],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(160);
    out.extend(b"d1:ad2:id20:");
    out.extend(my_id);
    let write_hash = |key: &[u8], hash: &Option<Sha1Digest>, out: &mut Vec<u8>| {
        write_string(key, out);
        write_string(hash.as_ref().unwrap_or(&[0; 20]), out);
    };
    let name: &[u8] = match query {
        Query::Ping => b"ping",
        Query::FindNode { target } => {
            write_hash(b"target", &Some(*target), &mut out);
            b"find_node"
        }
        Query::GetPeers { info_hash } => {
            write_hash(b"info_hash", info_hash, &mut out);
            b"get_peers"
        }
        Query::AnnouncePeer { info_hash, port, token } => {
            write_hash(b"info_hash", info_hash, &mut out);
            write_string(b"port", &mut out);
            write_int(i64::from(port.unwrap_or(0)), &mut out);
            write_string(b"token", &mut out);
            write_string(token, &mut out);
            b"announce_peer"
        }
    };
    if let Some(want) = want {
        out.extend(b"4:wantl");
        if want.v4 {
            write_string(b"n4", &mut out);
        }
        if want.v6 {
            write_string(b"n6", &mut out);
        }
        out.push(b'e');
    }
    out.push(b'e');
    write_string(b"q", &mut out);
    write_string(name, &mut out);
    write_end(b"q", transaction, &mut out);
    out
}

pub fn encode_reply(my_id: &NodeId, reply: &Reply, transaction: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(512);
    out.extend(b"d1:rd2:id20:");
    out.extend(my_id);
    for (key, family) in [(&b"nodes"[..], AddressFamily::V4), (b"nodes6", AddressFamily::V6)] {
        let mut list = Vec::new();
        for (id, address) in reply.nodes.iter().filter(|(_, node)| node.family() == family) {
            list.extend(id);
            address.write_compact(&mut list);
        }
        if !list.is_empty() {
            write_string(key, &mut out);
            write_string(&list, &mut out);
        }
    }
    if !reply.token.is_empty() {
        write_string(b"token", &mut out);
        write_string(&reply.token, &mut out);
    }
    if !reply.values.is_empty() {
        out.extend(b"6:valuesl");
        for value in &reply.values {
            let mut compact = Vec::with_capacity(18);
            value.write_compact(&mut compact);
            write_string(&compact, &mut out);
        }
        out.push(b'e');
    }
    out.push(b'e');
    write_end(b"r", transaction, &mut out);
    out
}

pub fn encode_error(code: i64, text: &str, transaction: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(128);
    out.extend(b"d1:el");
    write_int(code, &mut out);
    write_string(text.as_bytes(), &mut out);
    out.push(b'e');
    write_end(b"e", transaction, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: NodeId = *b"abcdefghij0123456789";
    const TARGET: NodeId = *b"mnopqrstuvwxyz123456";

    fn address(text: &str) -> SocketAddress {
        SocketAddress::parse(text).expect("valid")
    }

    /// The examples from BEP 5.
    #[test]
    fn queries_match_the_specification() {
        let cases: [(&[u8], Query); 3] = [
            (b"d1:ad2:id20:abcdefghij0123456789e1:q4:ping1:t2:aa1:y1:qe", Query::Ping),
            (
                b"d1:ad2:id20:abcdefghij01234567896:target20:mnopqrstuvwxyz123456e\
                  1:q9:find_node1:t2:aa1:y1:qe",
                Query::FindNode { target: TARGET },
            ),
            (
                b"d1:ad2:id20:abcdefghij01234567899:info_hash20:mnopqrstuvwxyz123456e\
                  1:q9:get_peers1:t2:aa1:y1:qe",
                Query::GetPeers { info_hash: Some(TARGET) },
            ),
        ];
        for (bytes, query) in cases {
            assert_eq!(encode_query(&ID, &query, None, b"aa"), bytes);
            let message = Message {
                transaction: b"aa".to_vec(),
                sender: ID,
                body: Body::Query { query, want: None },
            };
            assert_eq!(parse(bytes), Some(message));
        }
    }

    #[test]
    fn implied_port_overrides_the_port() {
        let bytes = b"d1:ad2:id20:abcdefghij012345678912:implied_porti1e9:info_hash20:\
            mnopqrstuvwxyz1234564:porti6881e5:token8:aoeusnthe1:q13:announce_peer1:t2:aa1:y1:qe";
        let Some(Message { body: Body::Query { query, .. }, .. }) = parse(bytes) else {
            unreachable!("a valid query");
        };
        let token = b"aoeusnth".to_vec();
        assert_eq!(query, Query::AnnouncePeer { info_hash: Some(TARGET), port: None, token });
    }

    #[test]
    fn announcements_round_trip() {
        let query = Query::AnnouncePeer {
            info_hash: Some(TARGET),
            port: Some(6881),
            token: b"token".to_vec(),
        };
        let want = Some(Want { v4: true, v6: true });
        let bytes = encode_query(&ID, &query, want, b"ap01");
        assert_eq!(parse(&bytes).map(|m| m.body), Some(Body::Query { query, want }));
    }

    #[test]
    fn replies_round_trip() {
        let reply = Reply {
            nodes: vec![
                (TARGET, address("10.1.2.3:99")),
                (ID, address("10.1.2.4:100")),
                (TARGET, address("[2001:db8::1]:101")),
            ],
            token: b"aoeusnth".to_vec(),
            values: vec![address("1.2.3.4:5"), address("[2001:db8::2]:6")],
        };
        let bytes = encode_reply(&ID, &reply, b"gp01");
        let message = parse(&bytes).expect("valid");
        assert_eq!(message.body, Body::Reply(Some(reply)));
        assert_eq!(message.transaction, b"gp01");
    }

    #[test]
    fn broken_node_lists_are_noticed() {
        let bytes = b"d1:rd2:id20:abcdefghij01234567895:nodes3:abce1:t2:aa1:y1:re";
        assert_eq!(parse(bytes).map(|message| message.body), Some(Body::Reply(None)));
    }

    #[test]
    fn data_inside_strings_is_not_mistaken_for_fields() {
        let info_hash = *b"1:y1:e2:id20:zzzzzzz";
        let query = Query::GetPeers { info_hash: Some(info_hash) };
        let bytes = encode_query(&ID, &query, None, b"aa");
        assert_eq!(parse(&bytes).map(|message| message.sender), Some(ID));
    }

    #[test]
    fn errors_and_garbage_are_ignored() {
        assert_eq!(encode_error(203, "Bad", b"aa"), b"d1:eli203e3:Bade1:t2:aa1:y1:ee");
        for bytes in [&b"d1:eli203e3:Bade1:t2:aa1:y1:ee"[..], b"d", b"de", b"", b"le", b"i1e"] {
            assert_eq!(parse(bytes), None);
        }
    }
}
