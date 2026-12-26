//! NAT Port Mapping Protocol ([RFC 6886](https://www.rfc-editor.org/rfc/rfc6886)).

use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use tokio::net::UdpSocket;
use tokio::time::timeout;

use crate::port_forwarding::{Mapper, Mapping, Ports};

const PORT: u16 = 5351;
const VERSION: u8 = 0;
const OPCODE_PUBLIC_ADDRESS: u8 = 0;
const OPCODE_MAP_TCP: u8 = 2;
const RESPONSE_FLAG: u8 = 0x80;

/// The first wait for an answer. It doubles with every attempt.
const FIRST_TIMEOUT: Duration = Duration::from_millis(250);
const MAX_ATTEMPTS: u32 = 9;
const LIFETIME_SECS: u32 = 3600;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("no router found")]
    NoGateway,
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("the router did not answer")]
    NoAnswer,
    #[error("the router refused with code {0}")]
    Refused(u16),
}

/// Forwards a TCP port through the router that is our default gateway.
#[derive(Default)]
pub struct NatPmp {
    socket: Option<UdpSocket>,
    /// Replaces the default gateway in tests.
    gateway: Option<SocketAddr>,
}

async fn default_gateway() -> Option<SocketAddr> {
    // The lookup reads system tables, which may take a moment.
    let gateway = tokio::task::spawn_blocking(netdev::get_default_gateway).await.ok()?.ok()?;
    let address = gateway.ipv4.first()?;
    Some(SocketAddr::new(IpAddr::V4(*address), PORT))
}

impl NatPmp {
    async fn request(&self, request: &[u8], response_len: usize) -> Result<Vec<u8>, Error> {
        let socket = self.socket.as_ref().ok_or(Error::NoGateway)?;
        let opcode = request[1] | RESPONSE_FLAG;
        let mut wait = FIRST_TIMEOUT;
        for _ in 0..MAX_ATTEMPTS {
            socket.send(request).await?;
            let receive = async {
                let mut buffer = [0; 16];
                loop {
                    let len = socket.recv(&mut buffer).await?;
                    let response = &buffer[..len];
                    if let [VERSION, code, high, low, ..] = *response
                        && code == opcode
                    {
                        return match u16::from_be_bytes([high, low]) {
                            0 if len >= response_len => Ok(response.to_vec()),
                            0 => Err(Error::NoAnswer),
                            result => Err(Error::Refused(result)),
                        };
                    }
                }
            };
            if let Ok(result) = timeout(wait, receive).await {
                return result;
            }
            wait *= 2;
        }
        Err(Error::NoAnswer)
    }

    /// A lifetime of zero removes the mapping.
    async fn map_tcp(&self, ports: Ports, lifetime: u32) -> Result<Mapping, Error> {
        let mut request = vec![VERSION, OPCODE_MAP_TCP, 0, 0];
        request.extend(ports.local.to_be_bytes());
        request.extend(ports.public.to_be_bytes());
        request.extend(lifetime.to_be_bytes());
        let response = self.request(&request, 16).await?;
        let u16_at = |at: usize| u16::from_be_bytes([response[at], response[at + 1]]);
        let lifetime = u32::from_be_bytes([response[12], response[13], response[14], response[15]]);
        Ok(Mapping {
            ports: Ports { local: u16_at(8), public: u16_at(10) },
            renew_after: Duration::from_secs(u64::from(lifetime / 2).max(60)),
        })
    }
}

impl Mapper for NatPmp {
    type Error = Error;
    const NAME: &str = "NAT-PMP";
    const ROUTER_CHOOSES_PORT: bool = true;

    async fn discover(&mut self, _bind_to: IpAddr) -> Result<(), Error> {
        let gateway = match self.gateway {
            Some(gateway) => gateway,
            None => default_gateway().await.ok_or(Error::NoGateway)?,
        };
        let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await?;
        // This also makes the system drop packets from anyone else.
        socket.connect(gateway).await?;
        self.socket = Some(socket);
        let response = self.request(&[VERSION, OPCODE_PUBLIC_ADDRESS], 12).await?;
        let address = Ipv4Addr::new(response[8], response[9], response[10], response[11]);
        log::info!("Found public address '{address}'");
        Ok(())
    }

    async fn map(&mut self, ports: Ports) -> Result<Mapping, Error> {
        // The router chooses the public port. It gets our own as a suggestion.
        self.map_tcp(Ports { local: ports.local, public: ports.local }, LIFETIME_SECS).await
    }

    async fn is_mapped(&mut self, _ports: Ports) -> bool {
        // Renewing is how this protocol checks.
        false
    }

    async fn unmap(&mut self, ports: Ports) -> Result<(), Error> {
        self.map_tcp(ports, 0).await?;
        log::info!("Port {} is no longer forwarded", ports.local);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Answers requests as a router would, except for the first one, which gets lost.
    async fn router(socket: UdpSocket) {
        let mut buffer = [0; 64];
        let mut count = 0;
        loop {
            let (len, from) = socket.recv_from(&mut buffer).await.expect("received");
            count += 1;
            if count == 1 {
                continue;
            }
            let request = &buffer[..len];
            let mut response = vec![0, request[1] | 0x80, 0, 0, 0, 0, 0, 9];
            match request {
                [0, 0] => response.extend([203, 0, 113, 5]),
                [0, 2, 0, 0, local0, local1, _, _, lifetime @ ..] => {
                    if [*local0, *local1] == [0, 1] {
                        response[3] = 2;
                    }
                    response.extend([*local0, *local1]);
                    response.extend(40_000_u16.to_be_bytes());
                    response.extend(lifetime);
                }
                _ => unreachable!("{request:?}"),
            }
            socket.send_to(&response, from).await.expect("sent");
        }
    }

    #[tokio::test]
    async fn ports_are_mapped_and_unmapped() {
        let socket = UdpSocket::bind("127.0.0.1:0").await.expect("bound");
        let gateway = socket.local_addr().expect("bound");
        let router = tokio::spawn(router(socket));
        let mut client = NatPmp { gateway: Some(gateway), socket: None };
        client.discover(Ipv4Addr::UNSPECIFIED.into()).await.expect("found");

        let wanted = Ports { local: 51413, public: 51413 };
        let mapping = client.map(wanted).await.expect("mapped");
        assert_eq!(mapping.ports, Ports { local: 51413, public: 40_000 });
        assert_eq!(mapping.renew_after, Duration::from_secs(1800));
        client.unmap(mapping.ports).await.expect("unmapped");

        let refused = client.map(Ports { local: 1, public: 1 }).await;
        assert!(matches!(refused, Err(Error::Refused(2))));
        router.abort();
    }
}
