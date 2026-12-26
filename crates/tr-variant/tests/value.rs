#![allow(clippy::unwrap_used)]

use tr_variant::{FromVariant, Map, Variant, benc, json};

fn from_json(text: &str) -> Variant {
    json::parse(text.as_bytes()).unwrap()
}

fn to_json(value: &Variant) -> String {
    String::from_utf8(json::to_compact(value)).unwrap()
}

#[test]
fn converts_between_types() {
    let int = Variant::from(30);
    assert_eq!(Some(30), int.as_i64());
    assert_eq!(Some(30.0), int.as_f64());
    assert_eq!(None, int.as_bool());
    assert_eq!(None, int.as_str());

    for (value, as_bool) in [
        (Variant::from(true), Some(true)),
        (Variant::from(false), Some(false)),
        (Variant::from(1), Some(true)),
        (Variant::from(0), Some(false)),
        (Variant::from(2), None),
        (Variant::from("true"), Some(true)),
        (Variant::from("false"), Some(false)),
        (Variant::from("1"), None),
        (Variant::from(1.0), None),
    ] {
        assert_eq!(as_bool, value.as_bool(), "{value:?}");
    }

    assert_eq!(Some(1), Variant::from(true).as_i64());
    assert_eq!(None, Variant::from(0.3).as_i64());
    assert_eq!(None, Variant::from("5").as_i64());
    assert_eq!(None, Variant::from(true).as_f64());
    assert_eq!(Some(2.5), Variant::from("2.500000").as_f64());
    assert_eq!(None, Variant::from("this-is-a-string").as_f64());
    assert_eq!(None, Variant::from(&b"\xFF"[..]).as_str());
    assert_eq!(Some(&b"\xFF"[..]), Variant::from(&b"\xFF"[..]).as_bytes());
}

#[test]
fn integers_must_fit() {
    fn check<T: FromVariant + TryFrom<i64> + PartialEq + std::fmt::Debug>() {
        let limits = [i64::from(i8::MIN), 127, 255, -32768, 32767, 65535];
        let wide = [
            i64::from(i32::MIN),
            i64::from(i32::MAX),
            i64::from(u32::MAX),
        ];
        for limit in limits.into_iter().chain(wide) {
            for value in [limit - 1, limit, limit + 1] {
                assert_eq!(
                    T::try_from(value).ok(),
                    T::from_variant(&Variant::Int(value))
                );
            }
        }
    }
    check::<i8>();
    check::<u8>();
    check::<i16>();
    check::<u16>();
    check::<i32>();
    check::<u32>();
    check::<u64>();
}

#[test]
fn merging_maps_keeps_existing_entries() {
    let tests = [
        (
            r#"{"tgt":456}"#,
            r#"{"src":123}"#,
            r#"{"src":123,"tgt":456}"#,
        ),
        (
            r#"{"dup":456,"tgt":1}"#,
            r#"{"dup":789,"src":2}"#,
            r#"{"dup":456,"src":2,"tgt":1}"#,
        ),
        (
            r#"{"dup":{"tgt":1}}"#,
            r#"{"dup":{"src":2}}"#,
            r#"{"dup":{"tgt":1}}"#,
        ),
        (r"[0]", r#"[{"a":1},"x"]"#, r#"[{"a":1},"x"]"#),
    ];
    for (target, source, expected) in tests {
        let mut value = from_json(target);
        value.merge(from_json(source));
        assert_eq!(expected, to_json(&value));
    }
}

#[test]
fn merging_other_types_replaces() {
    let values = ["true", "123", "4.5", "\"foo\"", "null", "{}", "[]"];
    for old in values {
        for new in values {
            let mut value = from_json(old);
            value.merge(from_json(new));
            assert_eq!(new, to_json(&value));
        }
    }
}

#[test]
fn map_entries() {
    let mut map = Map::new();
    assert!(map.is_empty());
    map.insert("a", 1);
    map.insert("b", 2);
    assert!(!map.try_insert("a", 3));
    assert_eq!(Some(1), map.value::<i64>("a"));
    map.insert("a", 3);
    assert_eq!(Some(3), map.value::<i64>("a"));
    assert_eq!(2, map.len());

    map.rename("a", "b");
    assert!(map.contains("a"), "a taken name is not replaced");
    map.rename("a", "c");
    assert_eq!(Some(3), map.value::<i64>("c"));
    map.rename("missing", "d");
    assert!(!map.contains("d"));

    assert_eq!(Some(Variant::Int(2)), map.remove("b"));
    assert_eq!(None, map.remove("b"));
    assert!(!map.contains("b"));
}

#[test]
fn random_bytes_never_panic() {
    let mut state = 0x9E37_79B9_7F4A_7C15_u64;
    let mut random = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    // structural characters reach deeper into the parsers than uniform noise
    let alphabet = b"ilde0123:-[]{}\",\\u.eE+tn \xFF\0";
    for _ in 0..50_000 {
        let len = random() as usize % 64;
        let input: Vec<u8> = (0..len)
            .map(|_| alphabet[random() as usize % alphabet.len()])
            .collect();
        if let Ok(value) = benc::parse(&input) {
            let bytes = benc::to_bytes(&value);
            assert_eq!(bytes, benc::to_bytes(&benc::parse(&bytes).unwrap()));
        }
        if let Ok(value) = json::parse(&input) {
            let bytes = json::to_pretty(&value);
            assert_eq!(value, json::parse(&bytes).unwrap());
        }
    }
}
