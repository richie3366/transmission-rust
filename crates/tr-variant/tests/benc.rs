use tr_variant::benc::{Error, Parser, Token, parse, parse_prefix, to_bytes};
use tr_variant::{Map, Variant, json};

#[test]
fn stops_after_one_value() {
    let tests = [
        ("i64e", Ok("i64e"), 4),
        ("li64ei32ei16ee", Ok("li64ei32ei16ee"), 14),
        ("le", Ok("le"), 2),
        ("leee", Ok("le"), 2),
        ("lllee", Err(Error::EndOfData), 5),
        ("d20:", Err(Error::String), 1),
        ("d5:benc1i1eed5:benc2i2ee", Ok("d5:benc1i1ee"), 12),
    ];
    for (input, expected, position) in tests {
        let (value, end) = parse_prefix(input.as_bytes());
        assert_eq!(
            expected.map(|text| text.as_bytes().to_vec()),
            value.map(|v| to_bytes(&v))
        );
        assert_eq!(position, end, "{input}");
    }
}

#[test]
fn round_trips() {
    for text in [
        "llleee",
        "d3:cow3:moo4:spam4:eggse",
        "d4:spaml1:a1:bee",
        "d5:greenli1ei2ei3ee4:spamd1:ai123e3:keyi214eee",
        "d9:publisher3:bob17:publisher-webpage15:www.example.com18:publisher.location4:homee",
        "d8:completei1e8:intervali1800e12:min intervali1800e5:peers0:e",
    ] {
        let value = parse(text.as_bytes()).unwrap();
        assert_eq!(text.as_bytes(), to_bytes(&value));
    }
}

#[test]
fn rejects_malformed_data() {
    let tests = [
        ("", Error::EndOfData),
        (" ", Error::Token),
        ("e", Error::UnexpectedEnd),
        ("d1:ai0e1:be", Error::MissingValue),
        ("di1ei2ee", Error::Key),
        ("dlei2ee", Error::Key),
        ("l1:a1:b1:c", Error::EndOfData),
        ("1:", Error::String),
        // seen in the wild: the length 119 is wrong
        (
            "d14:failure reason119:The tracker was unable to process your request. It may be \
             down, overloaded, under attack or it just does not like you.12:min \
             intervali1800e8:intervali1800e5:peers0:ee\n",
            Error::Token,
        ),
    ];
    for (text, expected) in tests {
        assert_eq!(Err(expected), parse(text.as_bytes()), "{text}");
    }
}

#[test]
fn limits_depth() {
    let nested = |depth: usize| "l".repeat(depth) + &"e".repeat(depth);
    assert!(parse(nested(511).as_bytes()).is_ok());
    assert_eq!(Err(Error::TooDeep), parse(nested(512).as_bytes()));
    assert_eq!(Err(Error::TooDeep), parse(nested(1_000_000).as_bytes()));
}

#[test]
fn sorts_when_writing() {
    let value = parse(b"lld1:bi32e1:ai64eeee").unwrap();
    assert_eq!(b"lld1:ai64e1:bi32eeee", &to_bytes(&value)[..]);
}

#[test]
fn writes_every_type() {
    let list = Variant::List(vec![
        Variant::Null,
        true.into(),
        false.into(),
        2.5.into(),
        Variant::from(&b"\xFF\x00"[..]),
        Map::new().into(),
    ]);
    assert_eq!(b"l0:i1ei0e8:2.5000002:\xFF\x00dee", &to_bytes(&list)[..]);
}

#[test]
fn converts_to_json() {
    let tests = [
        ("i6e", "6"),
        ("d5:helloi1e5:worldi2ee", r#"{"hello":1,"world":2}"#),
        (
            "d5:helloi1e5:worldi2e3:fooli1ei2ei3eee",
            r#"{"foo":[1,2,3],"hello":1,"world":2}"#,
        ),
        (
            "d5:helloi1e5:worldi2e3:fooli1ei2ei3ed1:ai0eeee",
            r#"{"foo":[1,2,3,{"a":0}],"hello":1,"world":2}"#,
        ),
        (
            "d4:argsd6:statusle7:status2lee6:result7:successe",
            r#"{"args":{"status":[],"status2":[]},"result":"success"}"#,
        ),
    ];
    for (input, expected) in tests {
        assert_eq!(
            expected.as_bytes(),
            json::to_compact(&parse(input.as_bytes()).unwrap())
        );
    }
}

#[test]
fn tokens_know_their_position() {
    let input = b"d8:completei3e5:peers0:1:xld1:yi-1eeee";
    let mut parser = Parser::new(input, 8);
    let mut tokens = Vec::new();
    while let Some((token, range)) = parser.next_token().unwrap() {
        tokens.push((token, std::str::from_utf8(&input[range]).unwrap()));
    }
    let expected = [
        (Token::MapStart, "d"),
        (Token::Key(b"complete"), "8:complete"),
        (Token::Int(3), "i3e"),
        (Token::Key(b"peers"), "5:peers"),
        (Token::Bytes(b""), "0:"),
        (Token::Key(b"x"), "1:x"),
        (Token::ListStart, "l"),
        (Token::MapStart, "d"),
        (Token::Key(b"y"), "1:y"),
        (Token::Int(-1), "i-1e"),
        (Token::MapEnd, "e"),
        (Token::ListEnd, "e"),
        (Token::MapEnd, "e"),
    ];
    assert_eq!(expected[..], tokens);
}
