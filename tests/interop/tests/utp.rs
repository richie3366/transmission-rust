//! Transfers between this uTP implementation and libutp.

use std::io::{BufRead, BufReader};
use std::net::{Ipv4Addr, UdpSocket};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use tr_base::net::SocketAddress;
use tr_interop::cpp::Program;
use tr_utp::{Context, Event, Options, SocketId};

const ECHO: Program = Program {
    name: "utp_echo",
    includes: &["third-party/libutp/include"],
    libraries: &["third-party/libutp.bld/libutp.a"],
};

/// Stops the C++ program when the test ends.
struct Echo {
    child: Child,
    port: u16,
}

impl Echo {
    fn start(args: &[&str]) -> Self {
        let mut child = Command::new(ECHO.build())
            .args(args)
            .stdout(Stdio::piped())
            .spawn()
            .expect("the echo program");
        let mut line = String::new();
        let stdout = child.stdout.take().expect("piped");
        BufReader::new(stdout).read_line(&mut line).expect("its port");
        Self { child, port: line.trim().parse().expect("a number") }
    }

    fn exited_cleanly(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(Some(status)) if status.success())
    }
}

impl Drop for Echo {
    fn drop(&mut self) {
        // It may have ended already.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Endpoint {
    udp: UdpSocket,
    context: Context,
    /// Packets lost in each direction, in a thousand.
    loss: u32,
    random: u32,
    events: Vec<Event>,
}

impl Endpoint {
    fn new(loss: u32) -> Self {
        let udp = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("a UDP port");
        udp.set_read_timeout(Some(Duration::from_millis(5))).expect("supported");
        let context = Context::new(Options::default(), Instant::now());
        Self { udp, context, loss, random: 1, events: Vec::new() }
    }

    fn is_lost(&mut self) -> bool {
        self.random = self.random.wrapping_mul(1_103_515_245).wrapping_add(12_345);
        (self.random >> 16) % 1000 < self.loss
    }

    fn step(&mut self) {
        let mut buffer = [0; 8192];
        for _ in 0..64 {
            while let Some(datagram) = self.context.next_datagram() {
                if !self.is_lost() {
                    let to = (datagram.to.address, datagram.to.port);
                    self.udp.send_to(&datagram.data, to).expect("sent");
                }
            }
            let Ok((len, from)) = self.udp.recv_from(&mut buffer) else {
                break;
            };
            if !self.is_lost() {
                let now = Instant::now();
                assert!(self.context.receive(&buffer[..len], SocketAddress::from(from), now));
            }
        }
        self.context.send_pending_acks(Instant::now());
        self.context.check_timeouts(Instant::now());
        while let Some(event) = self.context.next_event() {
            assert!(!matches!(event, Event::Failed(..)), "{event:?}");
            self.events.push(event);
        }
    }

    fn wait<T>(&mut self, what: &str, mut check: impl FnMut(&mut Self) -> Option<T>) -> T {
        let start = Instant::now();
        loop {
            if let Some(result) = check(self) {
                return result;
            }
            assert!(start.elapsed() < Duration::from_secs(60), "timed out: {what}");
            self.step();
        }
    }

    fn receive(&mut self, id: SocketId, into: &mut Vec<u8>) {
        let mut buffer = [0; 4096];
        while let len @ 1.. = self.context.read(id, &mut buffer, Instant::now()) {
            into.extend(&buffer[..len]);
        }
    }

    fn echo(&mut self, id: SocketId, len: u32) {
        let data: Vec<u8> =
            (0..len).map(|n| n.wrapping_mul(2_654_435_761).to_be_bytes()[0]).collect();
        let mut sent = 0;
        let mut received = Vec::new();
        self.wait("echo", |this| {
            sent += this.context.write(id, &data[sent..], Instant::now());
            this.receive(id, &mut received);
            (received.len() >= data.len()).then_some(())
        });
        assert!(received == data, "the data was damaged");
    }

    fn close(&mut self, id: SocketId, echo: &mut Echo) {
        self.context.close(id, Instant::now());
        self.wait("close", |this| (this.context.is_empty() && echo.exited_cleanly()).then_some(()));
    }
}

fn connect_to_cpp(loss: u32, len: u32) {
    let mut echo = Echo::start(&["listen"]);
    let mut endpoint = Endpoint::new(loss);
    let to = SocketAddress::new(Ipv4Addr::LOCALHOST.into(), echo.port);
    let id = endpoint.context.connect(to, Instant::now());
    endpoint.wait("connect", |this| this.events.contains(&Event::Connected(id)).then_some(()));
    endpoint.echo(id, len);
    endpoint.close(id, &mut echo);
}

fn accept_from_cpp(loss: u32, len: u32) {
    let mut endpoint = Endpoint::new(loss);
    let port = endpoint.udp.local_addr().expect("bound").port();
    let mut echo = Echo::start(&["connect", &port.to_string()]);
    let id = endpoint.wait("accept", |this| {
        this.events.iter().find_map(|event| match event {
            Event::Accepted { id, .. } => Some(*id),
            _ => None,
        })
    });
    let mut greeting = Vec::new();
    endpoint.wait("greeting", |this| {
        this.receive(id, &mut greeting);
        (greeting.len() >= 5).then_some(())
    });
    assert_eq!(greeting, b"hello");
    endpoint.echo(id, len);
    endpoint.close(id, &mut echo);
}

#[test]
#[ignore = "needs the C++ build"]
fn connects_to_libutp() {
    connect_to_cpp(0, 5_000_000);
}

#[test]
#[ignore = "needs the C++ build"]
fn accepts_libutp() {
    accept_from_cpp(0, 5_000_000);
}

#[test]
#[ignore = "needs the C++ build"]
fn connects_to_libutp_with_loss() {
    connect_to_cpp(30, 500_000);
}

#[test]
#[ignore = "needs the C++ build"]
fn accepts_libutp_with_loss() {
    accept_from_cpp(30, 500_000);
}
