use tr_metainfo::clients::client_name;

const TESTS: [(&[u8], &str); 47] = [
    (b"-ADB560-", "Advanced Download Manager 11.5.6"),
    (b"-AZ8421-", "Azureus / Vuze 8.4.2.1"),
    (b"-BC0241-", "BitComet 2.41"),
    (b"-BI2300-", "BiglyBT 2.3.0.0"),
    (b"-BL246326", "BitLord 2.4.6-326"),
    (b"-BN0001-", "Baidu Netdisk"),
    (b"-BT791B-", "BitTorrent 7.9.1 (Beta)"),
    (b"-BT791\x00-", "BitTorrent 7.9.1"),
    (b"-BW1293-", "BitTorrent Web 1.2.9"),
    (b"-FC1013-", "FileCroc 1.0.1.3"),
    (b"-FC1013-", "FileCroc 1.0.1.3"),
    (b"-FD51@\xFF-", "Free Download Manager 5.1.x"),
    (b"-FD51R\xFF-", "Free Download Manager 5.1.27"),
    (b"-FD51W\xFF-", "Free Download Manager 5.1.32"),
    (b"-FD51]\xC7-", "Free Download Manager 5.1.x"),
    (b"-FL51FF-", "Folx 5.x"),
    (b"-FW6830-", "FrostWire 6.8.3"),
    (b"-IIO\x10-\x04-", "-IIO%10-%04-"),
    (b"-I\x05O\x08\x03\x01-", "-I%05O%08%03%01-"),
    (b"-KT33D1-", "KTorrent 3.3 Dev 1"),
    (b"-Lr10X0-", "LibreTorrent 1.0.33"),
    (b"-MR1100-", "Miro 1.1.0.0"),
    (b"-PI0091-", "PicoTorrent 0.09.1"),
    (b"-PI0120-", "PicoTorrent 0.12.0"),
    (b"-TB2137-", "Torch Browser"),
    (b"-TR0006-", "Transmission 0.6"),
    (b"-TR0072-", "Transmission 0.72"),
    (b"-TR111Z-", "Transmission 1.11 (Dev)"),
    (b"-TR400B-", "Transmission 4.0.0 (Beta)"),
    (b"-TR4000-", "Transmission 4.0.0"),
    (b"-TR4Az0-", "Transmission 4.10.61"),
    (b"-UT341\x00-", "µTorrent 3.4.1"),
    (b"-UT7a5\x00-", "µTorrent 7.10.5"),
    (b"-UW110Q-", "µTorrent Web 1.1.0"),
    (b"-UW1110Q", "µTorrent Web 1.1.10"),
    (b"-WS1000-", "HTTP Seed"),
    (b"-WW0007-", "WebTorrent 0.0.0.7"),
    (b"-XF9990-", "Xfplay 9.9.9"),
    (b"-XF9992-", "Xfplay 9.9.92"),
    (b"A2-1-18-8-", "aria2 1.18.8"),
    (b"A2-1-2-0-", "aria2 1.2.0"),
    (b"FD6k4SYy9BOU4U4rk3-J", "Free Download Manager 6"),
    (b"S58B-----", "Shad0w 5.8.11"),
    (b"Q1-23-4-", "Queen Bee 1.23.4"),
    (b"TIX0193-", "Tixati 1.93"),
    (
        b"exbc\x008LORD2\x00\x04\x8E\xCE\xD5{\xD7\x10(",
        "BitLord 0.56",
    ),
    (b"exbc\x008zDc\x10-n\x9A\xD6r;3\x9F5\xA9", "BitComet 0.56"),
];

#[test]
fn recognises_clients() {
    for (start, expected) in TESTS {
        // the rest of a peer ID is random
        for fill in [0, b'-', b'0', b'z', 0xFF] {
            let mut id = [fill; 20];
            id[..start.len()].copy_from_slice(start);
            assert_eq!(expected, client_name(&id), "{id:?}");
        }
    }
}

#[test]
fn random_ids_never_panic() {
    let mut state = 0x9E37_79B9_7F4A_7C15_u64;
    let mut random = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state as u8
    };
    for (start, _) in TESTS {
        for _ in 0..500 {
            let mut id: [u8; 20] = std::array::from_fn(|_| random());
            // keep the prefix, so that every version format runs
            let len = start.len().min(3);
            id[..len].copy_from_slice(&start[..len]);
            let _ = client_name(&id);
        }
    }
}
