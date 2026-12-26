#![allow(clippy::unwrap_used)]

use tr_variant::json::{Error, Problem, parse, parse_prefix, to_compact, to_pretty};
use tr_variant::{Map, Variant};

fn compact(text: &str) -> String {
    String::from_utf8(to_compact(&parse(text.as_bytes()).unwrap())).unwrap()
}

#[test]
fn elements() {
    let input = concat!(
        r#"{ "string": "hello world","#,
        r#"  "escaped": "bell \b formfeed \f linefeed \n carriage return \r tab \t","#,
        r#"  "int": 5, "float": 6.5, "true": true, "false": false, "null": null }"#
    );
    let value = parse(input.as_bytes()).unwrap();
    let map = value.as_map().unwrap();
    assert_eq!(Some("hello world"), map.str("string"));
    assert_eq!(
        Some("bell \x08 formfeed \x0C linefeed \n carriage return \r tab \t"),
        map.str("escaped")
    );
    assert_eq!(Some(5), map.value::<i64>("int"));
    assert_eq!(Some(6.5), map.value::<f64>("float"));
    assert_eq!(Some(true), map.value::<bool>("true"));
    assert_eq!(Some(false), map.value::<bool>("false"));
    assert_eq!(Some(&Variant::Null), map.get("null"));

    let expected = concat!(
        r#"{"escaped":"bell \b formfeed \f linefeed \n carriage return \r tab \t","#,
        r#""false":false,"float":6.5,"int":5,"null":null,"string":"hello world","true":true}"#
    );
    assert_eq!(expected.as_bytes(), to_compact(&value));
}

#[test]
fn text_is_utf8() {
    let tests = [
        (r#""Letöltések""#, "Letöltések"),
        (r#""\u005C""#, "\\"),
        (r#""Let\u00f6lt\u00e9sek""#, "Letöltések"),
        (r#""Дыскаграфія""#, "Дыскаграфія"),
        (r#""\ud83e\udd14""#, "\u{1F914}"),
        (r#""\/usr\/lib""#, "/usr/lib"),
        (r#""nul\u0000byte""#, "nul\0byte"),
    ];
    for (input, expected) in tests {
        let value = parse(input.as_bytes()).unwrap();
        assert_eq!(Some(expected), value.as_str());
        assert_eq!(value, parse(&to_compact(&value)).unwrap());
    }
    assert_eq!(
        "\"Дыскаграфія\"".as_bytes(),
        to_compact(&"Дыскаграфія".into())
    );
    assert_eq!(
        br#""\u0000\u001F\"\\/""#,
        &to_compact(&"\0\x1F\"\\/".into())[..]
    );
}

#[test]
fn numbers() {
    let tests = [
        ("0", Variant::Int(0)),
        ("-0", Variant::Int(0)),
        ("-9223372036854775808", Variant::Int(i64::MIN)),
        ("9223372036854775807", Variant::Int(i64::MAX)),
        ("18446744073709551615", Variant::Int(-1)),
        (
            "18446744073709551616",
            Variant::Double(18_446_744_073_709_551_616.0),
        ),
        (
            "-9223372036854775809",
            Variant::Double(-9_223_372_036_854_775_809.0),
        ),
        ("1.0", Variant::Double(1.0)),
        ("1e3", Variant::Double(1000.0)),
        ("1E+3", Variant::Double(1000.0)),
        ("25e-1", Variant::Double(2.5)),
    ];
    for (input, expected) in tests {
        assert_eq!(Ok(expected), parse(input.as_bytes()), "{input}");
    }
    // the parser stops after the zero
    assert_eq!(Ok((Variant::Int(0), 1)), parse_prefix(b"01"));
}

#[test]
fn keys() {
    assert_eq!(r#"{"":1}"#, compact(r#"{ "": 1 }"#));
    assert_eq!(r#"{"key":2}"#, compact(r#"{ "key": 1, "key": 2 }"#));
}

#[test]
fn stops_after_one_value() {
    let expected = Variant::from(Map::from_iter([("json1", 1)]));
    assert_eq!(
        Ok((expected.clone(), 14)),
        parse_prefix(br#"{ "json1": 1 }{ "json2": 2 }"#)
    );
    assert_eq!(Ok((expected, 14)), parse_prefix(br#"{ "json1": 1 }"#));
}

#[test]
fn rejects_malformed_text() {
    let tests: [(&[u8], usize, Problem); 21] = [
        (b"nul", 3, Problem::ValueInvalid),
        (b"x", 0, Problem::ValueInvalid),
        (b"-", 1, Problem::ValueInvalid),
        (b"[1,]", 3, Problem::ValueInvalid),
        (b"[1 2]", 3, Problem::ArrayMissingCommaOrBracket),
        (b"[1", 2, Problem::ArrayMissingCommaOrBracket),
        (b"{1:2}", 1, Problem::ObjectMissingName),
        (b"{\"a\":1,}", 7, Problem::ObjectMissingName),
        (b"{\"a\" 1}", 5, Problem::ObjectMissingColon),
        (b"{\"a\":1 2}", 7, Problem::ObjectMissingCommaOrBrace),
        (b"\"a", 2, Problem::StringMissingQuote),
        (b"\"\n\"", 1, Problem::StringEncodingInvalid),
        (b"\"\xFF\"", 1, Problem::StringEncodingInvalid),
        (b"\"\\x\"", 2, Problem::StringEscapeInvalid),
        (b"\"\\u12x4\"", 5, Problem::StringHexInvalid),
        (b"\"\\ud83e\"", 7, Problem::StringSurrogateInvalid),
        (b"\"\\udd14\"", 7, Problem::StringSurrogateInvalid),
        (b"\"\\ud83e\\u0041\"", 13, Problem::StringSurrogateInvalid),
        (b"1.", 2, Problem::NumberMissingFraction),
        (b"1e", 2, Problem::NumberMissingExponent),
        (b"1e999", 5, Problem::NumberTooBig),
    ];
    for (input, expected_position, expected) in tests {
        match parse(input) {
            Err(Error::Syntax {
                position, problem, ..
            }) => {
                assert_eq!(
                    (expected_position, expected),
                    (position, problem),
                    "{input:?}"
                );
            }
            other => panic!("{input:?}: {other:?}"),
        }
    }
    for empty in ["", " ", "\n\t"] {
        assert_eq!(Err(Error::Empty), parse(empty.as_bytes()));
    }
}

#[test]
fn error_message() {
    assert_eq!(
        "Couldn't parse JSON at position 3 '2, 3, 4, 5, 6, 7': \
         Missing a comma or ']' after an array element. (7)",
        parse(b"[1 2, 3, 4, 5, 6, 7, 8]").unwrap_err().to_string()
    );
    assert_eq!("No content", parse(b"").unwrap_err().to_string());
}

#[test]
fn limits_depth() {
    let nested = |depth: usize| "[".repeat(depth) + &"]".repeat(depth);
    assert!(parse(nested(63).as_bytes()).is_ok());
    assert_eq!(Err(Error::TooDeep), parse(nested(64).as_bytes()));
    assert_eq!(Err(Error::TooDeep), parse(nested(1_000_000).as_bytes()));
}

#[test]
fn detects_encodings() {
    let text = r#"{"key":"é🤔"}"#;
    let utf16 = |convert: fn(u16) -> [u8; 2]| -> Vec<u8> {
        text.encode_utf16().flat_map(convert).collect()
    };
    let utf32 = |convert: fn(u32) -> [u8; 4]| -> Vec<u8> {
        text.chars().map(u32::from).flat_map(convert).collect()
    };
    let expected = parse(text.as_bytes()).unwrap();
    let tests = [
        (&b"\xEF\xBB\xBF"[..], text.as_bytes().to_vec()),
        (b"\xFF\xFE", utf16(u16::to_le_bytes)),
        (b"\xFE\xFF", utf16(u16::to_be_bytes)),
        (b"\xFF\xFE\0\0", utf32(u32::to_le_bytes)),
        (b"\0\0\xFE\xFF", utf32(u32::to_be_bytes)),
    ];
    for (mark, bytes) in tests {
        assert_eq!(Ok(&expected), parse(&bytes).as_ref());
        assert_eq!(Ok(&expected), parse(&[mark, &bytes].concat()).as_ref());
    }
}

#[test]
fn pretty_output() {
    let value = parse(br#"{"b":[1,{"c":[]}],"a":{}}"#).unwrap();
    let expected = r#"{
    "a": {},
    "b": [
        1,
        {
            "c": []
        }
    ]
}"#;
    assert_eq!(expected, String::from_utf8(to_pretty(&value)).unwrap());
}
