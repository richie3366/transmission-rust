#![no_main]

use libfuzzer_sys::fuzz_target;
use tr_metainfo::Metainfo;

fuzz_target!(|input: &[u8]| {
    if let Ok(metainfo) = Metainfo::parse(input) {
        for (path, _) in metainfo.files.iter() {
            assert!(path.split('/').all(|part| part != ".."), "{path:?}");
            assert!(!path.contains('\0'), "{path:?}");
        }
        let _ = metainfo.link();
    }
});
