//! TCP sockets for peers, and options shared by all sockets.

use std::io;
use std::net::{IpAddr, SocketAddr};

use socket2::{Domain, Protocol, SockRef, Socket, Type};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tr_base::net::{AddressExt, AddressFamily, SocketAddress};

/// Seeds receive little, so their connections get a small buffer.
const SEED_RECEIVE_BUFFER: usize = 8192;
/// The system lowers this to its own limit.
const LISTEN_BACKLOG: i32 = i32::MAX;

/// Settings for sockets that carry peer traffic.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PeerSocketOptions {
    /// Type of service, which tells routers how important the traffic is.
    pub type_of_service: u32,
    /// TCP congestion control algorithm. Only Linux supports this.
    pub congestion_algorithm: Option<String>,
}

pub(crate) fn domain(family: AddressFamily) -> Domain {
    match family {
        AddressFamily::V4 => Domain::IPV4,
        AddressFamily::V6 => Domain::IPV6,
    }
}

/// Creates a non-blocking socket that can be bound again right after the program restarts.
pub(crate) fn new_bound_socket(
    kind: Type,
    protocol: Protocol,
    address: SocketAddr,
) -> io::Result<Socket> {
    let socket = Socket::new(Domain::for_address(address), kind, Some(protocol))?;
    socket.set_nonblocking(true)?;
    // On Windows this option would let two programs share a port.
    #[cfg(unix)]
    socket.set_reuse_address(true)?;
    if address.is_ipv6() {
        // IPv4 has its own socket.
        socket.set_only_v6(true)?;
    }
    socket.bind(&address.into())?;
    Ok(socket)
}

/// Sets the type of service. Errors do not matter, as routers rarely honour it anyway.
pub(crate) fn set_type_of_service(socket: SockRef<'_>, family: AddressFamily, value: u32) {
    #[cfg(unix)]
    {
        let result = match family {
            AddressFamily::V4 => socket.set_tos_v4(value),
            AddressFamily::V6 => socket.set_tclass_v6(value),
        };
        if let Err(error) = result {
            log::debug!("Can't set type of service '{value}' for {family}: {error}");
        }
    }
    // Windows only allows this through system policy.
    #[cfg(windows)]
    let _ = (socket, family, value);
}

/// Prepares a connected socket, whether we opened it or the peer did.
pub fn configure_peer_socket(stream: &TcpStream, options: &PeerSocketOptions) {
    let Ok(address) = stream.local_addr() else {
        return;
    };
    let socket = SockRef::from(stream);
    #[cfg(target_os = "linux")]
    if let Some(algorithm) = &options.congestion_algorithm
        && let Err(error) = socket.set_tcp_congestion(algorithm.as_bytes())
    {
        log::debug!("Can't set congestion control algorithm '{algorithm}': {error}");
    }
    set_type_of_service(socket, address.ip().family(), options.type_of_service);
}

/// Listens for peers.
pub fn listen(address: SocketAddress) -> io::Result<TcpListener> {
    let socket = new_bound_socket(Type::STREAM, Protocol::TCP, address.into())?;
    socket.set_keepalive(true)?;
    socket.listen(LISTEN_BACKLOG)?;
    TcpListener::from_std(socket.into())
}

/// Connects to a peer from a certain local address.
pub async fn connect(
    to: SocketAddress,
    from: IpAddr,
    we_are_seed: bool,
    options: &PeerSocketOptions,
) -> io::Result<TcpStream> {
    let socket = Socket::new(domain(to.family()), Type::STREAM, Some(Protocol::TCP))?;
    socket.set_nonblocking(true)?;
    if we_are_seed && let Err(error) = socket.set_recv_buffer_size(SEED_RECEIVE_BUFFER) {
        log::debug!("Unable to set the receive buffer: {error}");
    }
    socket.bind(&SocketAddr::new(from, 0).into())?;
    let stream = TcpSocket::from_std_stream(socket.into()).connect(to.into()).await?;
    configure_peer_socket(&stream, options);
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, Ipv6Addr};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    #[tokio::test]
    async fn both_families_share_a_port() {
        let v4 = listen(SocketAddress::new(Ipv4Addr::LOCALHOST.into(), 0)).expect("listening");
        let port = v4.local_addr().expect("bound").port();
        // Machines without IPv6 exist.
        let Ok(v6) = listen(SocketAddress::new(Ipv6Addr::LOCALHOST.into(), port)) else {
            return;
        };
        for (listener, ip) in
            [(&v4, IpAddr::from(Ipv4Addr::LOCALHOST)), (&v6, IpAddr::from(Ipv6Addr::LOCALHOST))]
        {
            let options = PeerSocketOptions {
                type_of_service: 8,
                congestion_algorithm: Some("cubic".to_owned()),
            };
            let to = SocketAddress::new(ip, port);
            let (client, server) =
                tokio::join!(connect(to, ip.family().any(), true, &options), listener.accept());
            let (mut server, _) = server.expect("accepted");
            client.expect("connected").write_all(b"hi").await.expect("sent");
            let mut text = String::new();
            server.read_to_string(&mut text).await.expect("received");
            assert_eq!(text, "hi");
        }
    }

    #[tokio::test]
    async fn refused_connections_are_errors() {
        let listener = listen(SocketAddress::new(Ipv4Addr::LOCALHOST.into(), 0)).expect("bound");
        let to = listener.local_addr().expect("bound").into();
        drop(listener);
        let from = Ipv4Addr::UNSPECIFIED.into();
        let result = connect(to, from, false, &PeerSocketOptions::default()).await;
        assert_eq!(result.expect_err("refused").kind(), io::ErrorKind::ConnectionRefused);
    }
}
