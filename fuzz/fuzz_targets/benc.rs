#![no_main]

use libfuzzer_sys::fuzz_target;
use tr_metainfo::raw::RawTorrent;
use tr_variant::benc::{parse, to_bytes};

fuzz_target!(|input: &[u8]| {
    if let Ok(value) = parse(input) {
        let bytes = to_bytes(&value);
        let again = parse(&bytes).expect("our own output must be valid");
        assert_eq!(bytes, to_bytes(&again));
    }
    if let Ok(torrent) = RawTorrent::parse(input) {
        assert_eq!(Ok(&torrent), RawTorrent::parse(&torrent.to_bytes()).as_ref());
    }
});
