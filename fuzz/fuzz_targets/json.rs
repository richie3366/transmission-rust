#![no_main]

use libfuzzer_sys::fuzz_target;
use tr_variant::api_compat::{Style, convert};
use tr_variant::json::{parse, to_compact, to_pretty};

fuzz_target!(|input: &[u8]| {
    if let Ok(mut value) = parse(input) {
        // keys are cut at NUL, so only output is guaranteed to be stable
        let again = parse(&to_compact(&value)).expect("our own output must be valid");
        assert_eq!(to_pretty(&again), to_pretty(&parse(&to_pretty(&again)).expect("valid")));
        convert(&mut value, Style::Tr4);
        convert(&mut value, Style::Tr5);
    }
});
