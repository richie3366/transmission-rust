use std::cmp::Ordering::{Equal, Greater, Less};
use std::net::SocketAddr;

use tr_base::net::{AddressExt, AddressFamily, Pex, SocketAddress, parse_address};
use tr_base::types::PeerFrom;

#[test]
fn compact_forms() {
    let v4 = [0x0A, 0x0A, 0x0A, 0x05, 0x00, 0x80];
    let v6 = [
        0x10, 0x02, 0x10, 0x35, 0x45, 0x27, 0x35, 0x46, 0x78, 0x54, 0x12, 0x37, 0x32, 0x47, 0x32,
        0x17, 0x1A, 0xE1,
    ];
    let tests = [
        (AddressFamily::V4, &v4[..], "10.10.10.5", 128),
        (
            AddressFamily::V6,
            &v6[..],
            "1002:1035:4527:3546:7854:1237:3247:3217",
            6881,
        ),
    ];

    for (family, bytes, address, port) in tests {
        let parsed = SocketAddress::from_compact(bytes).unwrap();
        assert_eq!(family, parsed.family());
        assert_eq!(address, parsed.address.to_string());
        assert_eq!(port, parsed.port);
        assert_eq!(parsed, SocketAddress::from(SocketAddr::from(parsed)));

        let mut out = Vec::new();
        parsed.write_compact(&mut out);
        assert_eq!(bytes, out);
        assert_eq!(bytes[..bytes.len() - 2], parsed.address.compact());

        let peers = Pex::from_compact(family, bytes, &[]);
        assert_eq!(1, peers.len());
        assert_eq!(parsed, peers[0].socket_address);
        assert_eq!(bytes, Pex::to_compact(&peers));
    }

    assert_eq!(None, SocketAddress::from_compact(&v4[1..]));
    assert_eq!(None, SocketAddress::from_compact(&[]));
}

#[test]
fn pex_flags() {
    let two = [1, 2, 3, 4, 0, 1, 5, 6, 7, 8, 0, 2];
    let flags = |bytes: &[u8], flags: &[u8]| -> Vec<u8> {
        Pex::from_compact(AddressFamily::V4, bytes, flags)
            .iter()
            .map(|pex| pex.flags)
            .collect()
    };
    assert_eq!([7, 9], flags(&two, &[7, 9])[..]);
    assert_eq!([0, 0], flags(&two, &[7])[..]);
    assert_eq!([7], flags(&two[..7], &[7])[..]);
}

#[test]
fn any_address() {
    assert_eq!("0.0.0.0", AddressFamily::V4.any().to_string());
    assert_eq!("::", AddressFamily::V6.any().to_string());
}

#[test]
fn parses_addresses_with_ports() {
    let tests = [
        ("127.0.0.1", Some("127.0.0.1:0")),
        ("127.0.0.1:80", Some("127.0.0.1:80")),
        ("::1", Some("[::1]:0")),
        ("[::1]", Some("[::1]:0")),
        ("[::1]:80", Some("[::1]:80")),
        ("fe80::1%1", Some("[fe80::1]:0")),
        ("127.0.0.1:0", None),
        ("127.0.0.1:65536", None),
        ("127.0.0.1:", None),
        ("127.0.0", None),
        ("[127.0.0.1]:80", None),
        ("[::1", None),
        ("example.com", None),
        ("", None),
    ];
    for (text, expected) in tests {
        let actual = SocketAddress::parse(text).map(|address| address.to_string());
        assert_eq!(expected, actual.as_deref(), "{text}");
    }
}

#[test]
fn compares_addresses() {
    let tests = [
        ("223.18.245.229", "8.8.8.8", Greater),
        ("0.0.0.0", "255.255.255.255", Less),
        ("8.8.8.8", "8.8.8.8", Equal),
        ("8.8.8.8", "2001:0:0eab:dead::a0:abcd:4e", Less),
        (
            "2001:1890:1112:1::20",
            "2001:0:0eab:dead::a0:abcd:4e",
            Greater,
        ),
        (
            "2001:1890:1112:1::20",
            "[2001:0:0eab:dead::a0:abcd:4e]",
            Greater,
        ),
        ("2001:1890:1112:1::20", "2001:1890:1112:1::20", Equal),
        ("2001:1890:1112:1::20", "[2001:1890:1112:1::20]", Equal),
    ];
    for (a, b, expected) in tests {
        assert_eq!(
            expected,
            parse_address(a).unwrap().cmp(&parse_address(b).unwrap()),
            "{a} {b}"
        );
    }
}

#[test]
fn unwraps_mapped_addresses() {
    for native in [
        "1.0.0.0",
        "10.255.0.255",
        "127.0.0.0",
        "169.254.255.255",
        "224.0.0.0",
    ] {
        let mapped = parse_address(&format!("::ffff:{native}")).unwrap();
        assert_eq!(native, mapped.unmapped_ipv4().unwrap().to_string());
    }
    assert_eq!(None, parse_address("1.2.3.4").unwrap().unmapped_ipv4());
    assert_eq!(None, parse_address("2001::").unwrap().unmapped_ipv4());
}

#[test]
fn is_valid_for_peers() {
    let tests = [
        ("1.2.3.4:6881", true),
        ("[2001:db8::1]:6881", true),
        ("0.0.0.0:6881", false),
        ("0.1.2.3:6881", false),
        ("[::]:6881", false),
        ("224.0.0.1:6881", false),
        ("239.255.255.255:6881", false),
        ("[ff02::1]:6881", false),
        ("[fe80::1]:6881", false),
        ("[::ffff:1.2.3.4]:6881", false),
        ("[::ffff:127.0.0.1]:6881", false),
        ("127.0.0.1:6881", false),
        ("[::1]:6881", false),
        ("1.2.3.4", false),
    ];
    for (text, expected) in tests {
        let address = SocketAddress::parse(text).unwrap();
        assert_eq!(
            expected,
            address.is_valid_for_peers(PeerFrom::Tracker),
            "{text}"
        );
    }

    let names_our_host = [PeerFrom::Incoming, PeerFrom::Lpd, PeerFrom::Resume];
    for text in ["127.0.0.1:6881", "[::1]:6881"] {
        let address = SocketAddress::parse(text).unwrap();
        for from in PeerFrom::ALL {
            assert_eq!(
                names_our_host.contains(from),
                address.is_valid_for_peers(*from)
            );
        }
    }
}
