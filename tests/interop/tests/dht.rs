//! A private DHT with nodes of both kinds.

use std::io::{BufRead, BufReader};
use std::net::{Ipv4Addr, UdpSocket};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use tr_base::net::SocketAddress;
use tr_dht::{Dht, Options, State};
use tr_interop::cpp::Program;

const NODE: Program = Program {
    name: "dht_node",
    includes: &["third-party"],
    libraries: &["third-party/dht.bld/pfx/lib/libdht.a"],
};

/// Clocks run this much faster than normal.
const SPEED: u32 = 20;
const TIMEOUT: Duration = Duration::from_secs(40);
/// A torrent is only searched every 25 minutes, so the C++ node has to announce its own first.
/// It does so within 60 seconds on the fast clock.
const CPP_HEAD_START: Duration = Duration::from_secs(6);

const FROM_RUST: &str = "announced-from-rust!";
const FROM_CPP: &str = "announced-from-cpp!!";
const RUST_PEER_PORT: u16 = 1111;
const CPP_PEER_PORT: u16 = 2222;

/// The C library refuses loopback addresses, so nodes see this one instead.
const SHOWN: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 1);

/// Stops the C++ program when the test ends.
struct Node {
    child: Child,
    port: u16,
    output: Option<BufReader<ChildStdout>>,
}

impl Node {
    fn start(bootstrap_port: u16, info_hash: &str, peer_port: u16) -> Self {
        let mut child = Command::new(NODE.build())
            .args([&SPEED.to_string(), &bootstrap_port.to_string(), info_hash])
            .arg(peer_port.to_string())
            .stdout(Stdio::piped())
            .spawn()
            .expect("the node program");
        let mut output = BufReader::new(child.stdout.take().expect("piped"));
        let mut line = String::new();
        output.read_line(&mut line).expect("its port");
        Self { child, port: line.trim().parse().expect("a number"), output: Some(output) }
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        // It may have ended already.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
#[ignore = "needs the C++ build"]
fn peers_are_found_across_implementations() {
    let first = Node::start(0, "nothing-to-see-here!", 0);
    let mut nodes: Vec<_> =
        (0..8).map(|_| Node::start(first.port, "nothing-to-see-here!", 0)).collect();
    nodes.push(Node::start(first.port, FROM_CPP, CPP_PEER_PORT));
    let mut searcher = Node::start(first.port, FROM_RUST, 0);

    // A thread waits for the C++ program to find the Rust peer.
    let (sender, receiver) = mpsc::channel();
    let output = searcher.output.take().expect("not taken yet");
    std::thread::spawn(move || {
        for line in output.lines().map_while(Result::ok) {
            // The test may have ended.
            let _ = sender.send(line);
        }
    });

    let udp = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("a UDP port");
    udp.set_read_timeout(Some(Duration::from_millis(5))).expect("supported");
    let start = Instant::now();
    let fast_now = || start + start.elapsed() * SPEED;
    let options = Options { peer_port: RUST_PEER_PORT, has_v4: true, has_v6: false };
    let state = State { nodes: vec![SocketAddress::new(SHOWN.into(), first.port)], ..State::new() };
    let mut dht = Dht::new(options, state, start);

    let torrents = || {
        let mut torrents = vec![FROM_RUST];
        if start.elapsed() > CPP_HEAD_START {
            torrents.push(FROM_CPP);
        }
        torrents.into_iter().map(|hash| hash.as_bytes().try_into().expect("20 bytes")).collect()
    };
    let mut found_by_rust = false;
    let mut found_by_cpp = false;
    let mut buffer = [0; 4096];
    while !(found_by_rust && found_by_cpp) {
        assert!(
            start.elapsed() < TIMEOUT,
            "found by Rust: {found_by_rust}, found by C++: {found_by_cpp}"
        );
        dht.poll(fast_now(), torrents);
        if let Ok((len, from)) = udp.recv_from(&mut buffer) {
            dht.receive(&buffer[..len], SocketAddress::new(SHOWN.into(), from.port()), fast_now());
        }
        while let Some(datagram) = dht.next_datagram() {
            udp.send_to(&datagram.data, (Ipv4Addr::LOCALHOST, datagram.to.port)).expect("sent");
        }
        while let Some(found) = dht.next_found_peers() {
            found_by_rust |= found.info_hash == FROM_CPP.as_bytes()
                && found.peers.contains(&SocketAddress::new(SHOWN.into(), CPP_PEER_PORT));
        }
        found_by_cpp |= receiver.try_iter().any(|line| line == format!("found {RUST_PEER_PORT}"));
    }
}
