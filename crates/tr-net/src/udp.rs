//! The UDP port that uTP, the DHT and UDP trackers share.

use std::io;
use std::net::{IpAddr, SocketAddr};

use socket2::{Protocol, SockRef, Socket, Type};
use tokio::net::UdpSocket;
use tr_base::net::{AddressExt, AddressFamily, SocketAddress};

use crate::sockets::{domain, new_bound_socket, set_type_of_service};

/// One socket serves all uTP connections, so it needs large buffers.
const UTP_RECEIVE_BUFFER: usize = 4 * 1024 * 1024;
const UTP_SEND_BUFFER: usize = 1024 * 1024;
const SMALL_BUFFER: usize = 32 * 1024;

const FAMILIES: [AddressFamily; 2] = [AddressFamily::V4, AddressFamily::V6];

/// The protocol a datagram belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Dht,
    Tracker,
    Utp,
}

/// Tells protocols apart by their first bytes.
///
/// - DHT messages are bencoded maps, so they start with `d`.
/// - Tracker messages start with a 32-bit action from 0 to 3.
/// - uTP packets start with a type from 0 to 4 and the version 1, in four bits each.
#[must_use]
pub fn classify(data: &[u8]) -> Kind {
    match data {
        [b'd', ..] => Kind::Dht,
        [0, 0, 0, 0..=3, _, _, _, _, ..] => Kind::Tracker,
        _ => Kind::Utp,
    }
}

/// Which local addresses to use. A family without an address gets no socket.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Options {
    pub port: u16,
    pub v4: Option<IpAddr>,
    pub v6: Option<IpAddr>,
    pub is_utp_enabled: bool,
    pub type_of_service: u32,
}

/// A socket for each address family.
pub struct UdpSockets {
    /// For IPv4 and IPv6.
    sockets: [Option<UdpSocket>; 2],
    has_route: [bool; 2],
}

impl UdpSockets {
    /// Opens the sockets. Failures are logged, since the program still works without UDP.
    #[must_use]
    pub fn bind(options: &Options) -> Self {
        let sockets = [options.v4, options.v6].map(|ip| {
            let address = SocketAddr::new(ip?, options.port);
            match bind(address, options) {
                Ok(socket) => {
                    log::info!("Bound UDP {} address {address}", address.ip().family());
                    Some(socket)
                }
                Err(error) => {
                    let family = address.ip().family();
                    log::warn!("Couldn't bind {family} socket {address}: {error}");
                    None
                }
            }
        });
        if sockets.iter().all(Option::is_none) {
            log::error!("Couldn't create any UDP sockets.");
        }
        Self { sockets, has_route: [true; 2] }
    }

    /// Without any socket. Everything that is sent is lost.
    #[must_use]
    pub fn closed() -> Self {
        Self { sockets: [None, None], has_route: [false; 2] }
    }

    #[must_use]
    pub fn has(&self, family: AddressFamily) -> bool {
        self.sockets[family as usize].is_some()
    }

    #[must_use]
    pub fn local_address(&self, family: AddressFamily) -> Option<SocketAddress> {
        self.sockets[family as usize].as_ref()?.local_addr().ok().map(SocketAddress::from)
    }

    /// Without a route to the Internet, only this computer can be reached.
    pub fn set_has_route(&mut self, family: AddressFamily, has_route: bool) {
        self.has_route[family as usize] = has_route;
    }

    /// Sends a datagram. It is lost if the family is not available or the system is busy.
    pub fn send(&self, data: &[u8], to: SocketAddress) {
        let family = to.family();
        let Some(socket) = &self.sockets[family as usize] else {
            return;
        };
        if !self.has_route[family as usize] && !to.address.is_loopback() {
            return;
        }
        // Tokio's own function fails until the socket was seen to be ready.
        match SockRef::from(socket).send_to(data, &SocketAddr::from(to).into()) {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) => log::warn!("Couldn't send to {to}: {error}"),
        }
    }

    /// Waits until a datagram can be received.
    pub async fn readable(&self) {
        let wait = async |family: AddressFamily| match &self.sockets[family as usize] {
            // An error is reported again when receiving.
            Some(socket) => drop(socket.readable().await),
            None => std::future::pending().await,
        };
        tokio::select! {
            () = wait(AddressFamily::V4) => {}
            () = wait(AddressFamily::V6) => {}
        }
    }

    /// Receives a datagram without waiting. `None` if there is none.
    pub fn try_receive(&self, buffer: &mut [u8]) -> Option<(usize, SocketAddress)> {
        for family in FAMILIES {
            let Some(socket) = &self.sockets[family as usize] else {
                continue;
            };
            loop {
                match socket.try_recv_from(buffer) {
                    Ok((len, from)) => return Some((len, from.into())),
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                    // Some systems report here that an earlier datagram could not be delivered.
                    Err(error) => log::trace!("Couldn't receive: {error}"),
                }
            }
        }
        None
    }
}

fn bind(address: SocketAddr, options: &Options) -> io::Result<UdpSocket> {
    let socket = new_bound_socket(Type::DGRAM, Protocol::UDP, address)?;
    let (receive, send) = if options.is_utp_enabled {
        (UTP_RECEIVE_BUFFER, UTP_SEND_BUFFER)
    } else {
        (SMALL_BUFFER, SMALL_BUFFER)
    };
    set_receive_buffer(&socket, receive);
    if let Err(error) = socket.set_send_buffer_size(send) {
        log::debug!("Couldn't set send buffer: {error}");
    }
    set_type_of_service(SockRef::from(&socket), address.ip().family(), options.type_of_service);
    UdpSocket::from_std(socket.into())
}

fn set_receive_buffer(socket: &Socket, size: usize) {
    if let Err(error) = socket.set_recv_buffer_size(size) {
        log::debug!("Couldn't set receive buffer: {error}");
    }
    let actual = socket.recv_buffer_size().unwrap_or(0);
    if actual < size {
        log::debug!("Couldn't set receive buffer: requested {size}, got {actual}");
        if cfg!(target_os = "linux") {
            log::debug!("Please add the line 'net.core.rmem_max = {size}' to /etc/sysctl.conf");
        }
    }
}

/// The system's default buffer sizes for receiving and sending, which uTP connections imitate.
#[must_use]
pub fn default_buffer_sizes() -> (Option<usize>, Option<usize>) {
    let sockets: Vec<_> = FAMILIES
        .into_iter()
        .filter_map(|family| Socket::new(domain(family), Type::DGRAM, None).ok())
        .collect();
    let largest = |size: fn(&Socket) -> io::Result<usize>| {
        sockets.iter().filter_map(|socket| size(socket).ok()).filter(|size| *size > 0).max()
    };
    (largest(Socket::recv_buffer_size), largest(Socket::send_buffer_size))
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use super::*;

    #[test]
    fn protocols_are_told_apart() {
        assert_eq!(classify(b"d1:y1:qe"), Kind::Dht);
        assert_eq!(classify(&[0, 0, 0, 1, 9, 9, 9, 9]), Kind::Tracker);
        assert_eq!(classify(&[0, 0, 0, 4, 9, 9, 9, 9]), Kind::Utp);
        assert_eq!(classify(&[0, 0, 0, 1]), Kind::Utp);
        assert_eq!(classify(&[0x41, 0, 0, 0, 0, 0, 0, 0]), Kind::Utp);
    }

    #[test]
    fn system_buffers_have_a_size() {
        let (receive, send) = default_buffer_sizes();
        assert!(receive.is_some_and(|size| size >= 4096));
        assert!(send.is_some_and(|size| size >= 4096));
    }

    #[tokio::test]
    async fn datagrams_arrive() {
        let options = Options {
            port: 0,
            v4: Some(Ipv4Addr::LOCALHOST.into()),
            v6: None,
            is_utp_enabled: true,
            type_of_service: 0,
        };
        let sockets = [UdpSockets::bind(&options), UdpSockets::bind(&options)];
        let address = |index: usize| sockets[index].local_address(AddressFamily::V4);
        assert!(!sockets[0].has(AddressFamily::V6));
        sockets[0].send(b"hello", address(1).expect("bound"));
        let mut buffer = [0; 64];
        let (len, from) = loop {
            sockets[1].readable().await;
            if let Some(received) = sockets[1].try_receive(&mut buffer) {
                break received;
            }
        };
        assert_eq!(buffer[..len], *b"hello");
        assert_eq!(Some(from), address(0));
        assert_eq!(sockets[1].try_receive(&mut buffer), None);
    }
}
