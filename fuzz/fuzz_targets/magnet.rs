#![no_main]

use libfuzzer_sys::fuzz_target;
use tr_metainfo::url::Url;
use tr_metainfo::{AnnounceList, Magnet};

fuzz_target!(|text: &str| {
    if let Some(url) = Url::parse(text) {
        let _ = (url.site_name(), url.host_without_brackets(), url.query_entries().count());
    }
    if let Ok(magnet) = Magnet::parse(text) {
        let again = Magnet::parse(&magnet.link()).expect("our own links must be valid");
        assert_eq!(magnet.info_hash, again.info_hash);
        assert_eq!(magnet.webseeds, again.webseeds);
    }
    if let Some(list) = AnnounceList::parse(text) {
        let again = AnnounceList::parse(&list.to_string()).expect("our own lists must be valid");
        assert_eq!(list.len(), again.len());
    }
});
