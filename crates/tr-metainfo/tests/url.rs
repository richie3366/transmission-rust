use tr_metainfo::url::{
    Url, http_status_text, is_valid, is_valid_tracker, percent_decode, percent_encode,
    percent_encode_url, tracker_log_name,
};

/// Checks scheme, host, port, site name, path, query and fragment.
fn check(text: &str, expected: (&str, &str, u16, &str, &str, &str, &str)) {
    let url = Url::parse(text).unwrap_or_else(|| unreachable!("{text}"));
    let actual = (
        url.scheme,
        url.host,
        url.port,
        url.site_name(),
        url.path,
        url.query,
        url.fragment,
    );
    assert_eq!(expected, actual, "{text}");
}

#[test]
fn parses_urls() {
    check("http://1", ("http", "1", 80, "1", "", "", ""));
    let host = "www.some-tracker.org";
    check(
        "http://www.some-tracker.org/some/path",
        ("http", host, 80, "some-tracker", "/some/path", "", ""),
    );
    check(
        "http://www.some-tracker.org:8080/some/path?key=val&foo=bar#fragment",
        (
            "http",
            host,
            8080,
            "some-tracker",
            "/some/path",
            "key=val&foo=bar",
            "fragment",
        ),
    );
    // public suffixes with one dot, and no subdomain
    check(
        "https://www.example.co.uk:8080/some/path",
        (
            "https",
            "www.example.co.uk",
            8080,
            "example",
            "/some/path",
            "",
            "",
        ),
    );
    check(
        "http://some-tracker.co.uk/some/other/path",
        (
            "http",
            "some-tracker.co.uk",
            80,
            "some-tracker",
            "/some/other/path",
            "",
            "",
        ),
    );
    check(
        "https://WWW.Example.COM/",
        ("https", "WWW.Example.COM", 443, "Example", "/", "", ""),
    );
    check(
        "http://localhost/",
        ("http", "localhost", 80, "localhost", "/", "", ""),
    );
    check(
        "https://127.0.0.1:8080/p",
        ("https", "127.0.0.1", 8080, "127.0.0.1", "/p", "", ""),
    );
}

#[test]
fn parses_ipv6_hosts() {
    let bare = "2001:0db8:11a3:09d7:1f34:8a2e:07a0:765d";
    let bracketed = format!("[{bare}]");
    let bracketed = bracketed.as_str();
    let expected = |host, port| ("http", host, port, host, "/announce", "", "");
    check(
        &format!("http://{bracketed}:8080/announce"),
        expected(bracketed, 8080),
    );
    check(
        &format!("http://{bracketed}/announce"),
        expected(bracketed, 80),
    );
    check(&format!("http://{bare}/announce"), expected(bare, 80));
    assert_eq!(
        "::1",
        Url::parse("http://[::1]/").unwrap().host_without_brackets()
    );
    assert_eq!(
        "a.b",
        Url::parse("http://a.b/").unwrap().host_without_brackets()
    );
    assert_eq!(None, Url::parse("http://[::1/"));
}

#[test]
fn rejects_bad_ports() {
    for port in ["invalid", "", "0", "-1", "65536"] {
        assert_eq!(
            None,
            Url::parse(&format!("http://www.some-tracker.org:{port}/some/path"))
        );
    }
    assert_eq!(
        None,
        Url::parse("zzz://www.example.com"),
        "the default port is unknown"
    );
}

#[test]
fn parses_magnet_links() {
    for link in [
        "magnet:?xt=urn:btih:1&dn=A B",
        "magnet://?xt=urn:btih:1&dn=A B",
        "magnet:///?xt=urn:btih:1&dn=A B",
        "  magnet:?xt=urn:btih:1&dn=A B\n",
    ] {
        check(link, ("magnet", "", 0, "", "", "xt=urn:btih:1&dn=A B", ""));
    }
    check("magnet:", ("magnet", "", 0, "", "", "", ""));
}

#[test]
fn query_entries() {
    let url = Url {
        query: "a=1&b=two&c=si&d_has_no_val&e=&f&g=gee",
        ..Url::default()
    };
    let expected = [
        ("a", "1"),
        ("b", "two"),
        ("c", "si"),
        ("d_has_no_val", ""),
        ("e", ""),
        ("f", ""),
        ("g", "gee"),
    ];
    assert_eq!(expected[..], url.query_entries().collect::<Vec<_>>());
    assert_eq!(0, Url::default().query_entries().count());
}

#[test]
fn validity() {
    let tests = [
        ("hello world", false),
        ("http://www.💩.com/announce/", false),
        ("http://www.example.com/announce/", true),
        ("", false),
        ("com", false),
        ("www.example.com", false),
        ("://www.example.com", false),
        ("zzz://www.example.com", false),
        ("https://www.example.com", true),
        ("sftp://www.example.com", true),
    ];
    for (text, expected) in tests {
        assert_eq!(expected, is_valid(text), "{text}");
    }
    assert!(!is_valid_tracker("sftp://www.example.com"));
    assert!(is_valid_tracker("udp://www.example.com"));
}

#[test]
fn log_names_hide_secrets() {
    assert_eq!(
        "https://a.org:443",
        tracker_log_name("https://a.org/secret/announce?key=1")
    );
    assert_eq!("not a url", tracker_log_name("not a url"));
}

#[test]
fn decodes() {
    let tests: [(&str, &[u8]); 14] = [
        ("%-2", b"%-2"),
        ("%6 1", b"%6 1"),
        ("%6", b"%6"),
        ("%", b"%"),
        ("%6%a", b"%6%a"),
        ("%61 ", b"a "),
        ("%61", b"a"),
        ("%61a", b"aa"),
        ("%61b", b"ab"),
        ("%6a", b"j"),
        ("%FF", b"\xFF"),
        ("%FF%00%ff", b"\xFF\x00\xFF"),
        ("%FG", b"%FG"),
        (
            "http%3A%2F%2Fwww.example.com%2F~user%2F%3Ftest%3D1%26test1%3D2",
            b"http://www.example.com/~user/?test=1&test1=2",
        ),
    ];
    for (text, expected) in tests {
        assert_eq!(expected, percent_decode(text), "{text}");
    }
}

#[test]
fn encodes() {
    for (text, expected) in [
        ("192.168.202.101", "192.168.202.101"),
        (
            "[2001:0:0eab:dead::a0:abcd:4e]",
            "%5B2001%3A0%3A0eab%3Adead%3A%3Aa0%3Aabcd%3A4e%5D",
        ),
        ("你好", "%E4%BD%A0%E5%A5%BD"),
        ("Letöltések", "Let%C3%B6lt%C3%A9sek"),
        (
            "Дыскаграфія",
            "%D0%94%D1%8B%D1%81%D0%BA%D0%B0%D0%B3%D1%80%D0%B0%D1%84%D1%96%D1%8F",
        ),
    ] {
        assert_eq!(expected, percent_encode(text.as_bytes()));
    }
    for (text, expected) in [
        (
            "https://example.com/Letöltések",
            "https://example.com/Let%C3%B6lt%C3%A9sek",
        ),
        (
            "https://example.com/Let%C3%B6lt%C3%A9sek",
            "https://example.com/Let%C3%B6lt%C3%A9sek",
        ),
        (
            "udp://你好.com/announce",
            "udp://%E4%BD%A0%E5%A5%BD.com/announce",
        ),
    ] {
        assert_eq!(expected, percent_encode_url(text));
    }
}

#[test]
fn status_text() {
    assert_eq!("OK", http_status_text(200));
    assert_eq!("No Response", http_status_text(0));
    assert_eq!("Unknown Error", http_status_text(999));
}
