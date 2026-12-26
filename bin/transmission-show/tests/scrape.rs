//! Scraping, with a tracker on this computer.

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::process::Command;

/// Runs the program with a tracker that gives `answer` once.
fn scrape(answer: &'static [u8]) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bound");
    let port = listener.local_addr().expect("bound").port();
    let announce = format!("http://127.0.0.1:{port}/announce");
    let torrent = format!(
        "d8:announce{}:{announce}4:infod6:lengthi1e4:name1:a12:piece lengthi16384e6:pieces20:\
         aaaaaaaaaaaaaaaaaaaaee",
        announce.len()
    );
    let folder = tempfile::tempdir().expect("a folder");
    let file = folder.path().join("a.torrent");
    std::fs::write(&file, torrent).expect("written");

    let tracker = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accepted");
        let mut lines = BufReader::new(stream.try_clone().expect("cloned")).lines();
        let request = lines.next().expect("a request").expect("text");
        assert!(request.starts_with("GET /scrape?info_hash="), "{request}");
        while lines.next().is_some_and(|line| line.is_ok_and(|line| !line.is_empty())) {}
        stream.write_all(answer).expect("written");
    });
    let output = Command::new(env!("CARGO_BIN_EXE_transmission-show"))
        .arg("--scrape")
        .arg(&file)
        .env("no_proxy", "*")
        .output()
        .expect("started");
    tracker.join().expect("the tracker");
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).expect("text");
    let (_, result) = text.split_once(" ... ").expect("a result");
    result.to_owned()
}

#[test]
fn unknown_torrents_do_not_match() {
    let answer = b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\nd5:filesdee";
    assert_eq!(scrape(answer), "no match\n\n");
}

#[test]
fn errors_are_shown() {
    let answer = b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    assert_eq!(scrape(answer), "error: unexpected response 404 'Not Found'\n\n");
}

#[test]
fn peers_are_counted() {
    // The info-hash of the torrent above.
    let answer = b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n\
        d5:filesd20:\x4d\xe9\xb0\xe9\x85\x5b\x34\x91\x78\xfb\x7a\x42\xf3\x7d\xc0\xf2\xfa\xc3\x01\x8dd8:completei5e10:incompletei7eeee";
    assert_eq!(scrape(answer), "5 seeders, 7 leechers\n\n");
}
