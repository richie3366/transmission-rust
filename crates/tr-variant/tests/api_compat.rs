//! Checks every conversion of the C++ test suite against its exact output.

#![allow(clippy::unwrap_used)]

use tr_variant::api_compat::{Style, convert};
use tr_variant::{Variant, benc, json};

mod api_compat_cases;

pub struct Case {
    name: &'static str,
    input: &'static str,
    style: Style,
    expected: &'static str,
}

fn read(name: &str) -> Vec<u8> {
    std::fs::read(format!("{}/{name}", api_compat_cases::DIR)).unwrap()
}

#[test]
fn converts_documents() {
    for case in &api_compat_cases::CASES {
        let input = read(case.input);
        let is_benc = case.input.ends_with(".benc");
        let mut value = if is_benc {
            benc::parse(&input).unwrap()
        } else {
            json::parse(&input).unwrap()
        };
        convert(&mut value, case.style);

        let actual = if is_benc {
            benc::to_bytes(&value)
        } else {
            json::to_pretty(&value)
        };
        assert_eq!(
            String::from_utf8_lossy(&read(case.expected)),
            String::from_utf8_lossy(&actual),
            "{}",
            case.name
        );
    }
}

#[test]
fn leaves_other_values_alone() {
    let mut value = Variant::from("download-dir");
    convert(&mut value, Style::Tr5);
    assert_eq!(Variant::from("download-dir"), value);
}
