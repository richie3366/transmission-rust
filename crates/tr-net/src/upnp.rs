//! Port mapping with UPnP.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use igd_next::aio::tokio::{Tokio, search_gateway};
use igd_next::aio::{Gateway, Provider};
use igd_next::{GatewayIpVersion, PortMappingProtocol, SearchOptions};
use tokio::net::UdpSocket;

use crate::port_forwarding::{Mapper, Mapping, Ports};

const SEARCH_TIMEOUT: Duration = Duration::from_secs(2);
/// Routers forget mappings when they restart.
const CHECK_INTERVAL: Duration = Duration::from_secs(60);
const PROTOCOLS: [PortMappingProtocol; 2] = [PortMappingProtocol::TCP, PortMappingProtocol::UDP];
/// The mapping stays until it is removed. Many routers do not support anything else.
const NO_EXPIRY: u32 = 0;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("no router with UPnP found: {0}")]
    Search(#[from] igd_next::SearchError),
    #[error("cannot reach the router: {0}")]
    Io(#[from] std::io::Error),
    #[error("the router refused: {0}")]
    Refused(#[from] igd_next::AddPortError),
    #[error("no router was found before")]
    NoGateway,
}

/// Forwards a port for TCP and UDP.
#[derive(Default)]
pub struct Upnp {
    gateway: Option<Gateway<Tokio>>,
    /// Our address in the router's network.
    local_address: Option<IpAddr>,
    /// Replaces the multicast address in tests.
    search_address: Option<SocketAddr>,
}

/// Asks the router whether a port is mapped. The library has no function for this.
async fn is_mapped(gateway: &Gateway<Tokio>, protocol: PortMappingProtocol, port: u16) -> bool {
    const ACTION: &str = "GetSpecificPortMappingEntry";
    let service = &gateway.service_type;
    let url = if gateway.control_url.starts_with("http") {
        gateway.control_url.clone()
    } else {
        format!("http://{}{}", gateway.addr, gateway.control_url)
    };
    let body = format!(
        "<?xml version=\"1.0\"?>\r\n\
         <s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" \
         s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\"><s:Body>\
         <u:{ACTION} xmlns:u=\"{service}\"><NewRemoteHost></NewRemoteHost>\
         <NewExternalPort>{port}</NewExternalPort><NewProtocol>{protocol}</NewProtocol>\
         </u:{ACTION}></s:Body></s:Envelope>\r\n"
    );
    let answer = Tokio::send_async(&url, &format!("\"{service}#{ACTION}\""), &body).await;
    answer.is_ok_and(|text| text.contains("GetSpecificPortMappingEntryResponse"))
}

impl Mapper for Upnp {
    type Error = Error;
    const NAME: &str = "UPnP";
    const ROUTER_CHOOSES_PORT: bool = false;

    async fn discover(&mut self, bind_to: IpAddr) -> Result<(), Error> {
        let mut options = SearchOptions::default();
        if bind_to.is_ipv4() {
            options.bind_addr = SocketAddr::new(bind_to, 0);
        }
        if let Some(address) = self.search_address {
            options.broadcast_address = address;
            options.allowed_gateway_ips = vec![address.ip()];
        }
        options.timeout = Some(SEARCH_TIMEOUT);
        options.single_search_timeout = Some(SEARCH_TIMEOUT);
        options.gateway_ip_version = GatewayIpVersion::V4;
        let gateway = search_gateway(options).await?;
        // Connecting a UDP socket sends nothing. It tells which of our addresses the router sees.
        let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await?;
        socket.connect(gateway.addr).await?;
        let local_address = socket.local_addr()?.ip();
        log::info!("Found Internet Gateway Device '{gateway}'");
        log::info!("Local Address is '{local_address}'");
        self.gateway = Some(gateway);
        self.local_address = Some(local_address);
        Ok(())
    }

    async fn map(&mut self, ports: Ports) -> Result<Mapping, Error> {
        let (Some(gateway), Some(ip)) = (&self.gateway, self.local_address) else {
            return Err(Error::NoGateway);
        };
        let local = SocketAddr::new(ip, ports.local);
        let description = format!("Transmission at {}", ports.local);
        let mut result = Err(Error::NoGateway);
        for protocol in PROTOCOLS {
            match gateway.add_port(protocol, ports.public, local, NO_EXPIRY, &description).await {
                Ok(()) => result = Ok(Mapping { ports, renew_after: CHECK_INTERVAL }),
                Err(error) => {
                    log::debug!("{protocol} port forwarding failed: {error}");
                    // One of both protocols is better than none.
                    result = result.or(Err(error.into()));
                }
            }
        }
        result
    }

    async fn is_mapped(&mut self, ports: Ports) -> bool {
        let Some(gateway) = &self.gateway else {
            return false;
        };
        for protocol in PROTOCOLS {
            if !is_mapped(gateway, protocol, ports.public).await {
                return false;
            }
        }
        true
    }

    async fn unmap(&mut self, ports: Ports) -> Result<(), Error> {
        let Some(gateway) = &self.gateway else {
            return Ok(());
        };
        for protocol in PROTOCOLS {
            if let Err(error) = gateway.remove_port(protocol, ports.public).await {
                log::debug!("Couldn't stop {protocol} port forwarding: {error}");
            }
        }
        log::info!("Stopping port forwarding through '{gateway}'");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    const SERVICE: &str = "urn:schemas-upnp-org:service:WANIPConnection:1";

    fn description() -> String {
        format!(
            "<?xml version=\"1.0\"?><root xmlns=\"urn:schemas-upnp-org:device-1-0\"><device>\
             <deviceType>urn:schemas-upnp-org:device:InternetGatewayDevice:1</deviceType>\
             <deviceList><device>\
             <deviceType>urn:schemas-upnp-org:device:WANDevice:1</deviceType><deviceList><device>\
             <deviceType>urn:schemas-upnp-org:device:WANConnectionDevice:1</deviceType>\
             <serviceList><service><serviceType>{SERVICE}</serviceType>\
             <serviceId>urn:upnp-org:serviceId:WANIPConn1</serviceId>\
             <controlURL>/control</controlURL><eventSubURL>/event</eventSubURL>\
             <SCPDURL>/schema.xml</SCPDURL></service></serviceList></device></deviceList>\
             </device></deviceList></device></root>"
        )
    }

    fn schema() -> String {
        let action = |name: &str, arguments: &[&str]| {
            let list: String = arguments
                .iter()
                .map(|argument| {
                    format!("<argument><name>{argument}</name><direction>in</direction></argument>")
                })
                .collect();
            format!("<action><name>{name}</name><argumentList>{list}</argumentList></action>")
        };
        let mapping = [
            "NewRemoteHost",
            "NewExternalPort",
            "NewProtocol",
            "NewInternalPort",
            "NewInternalClient",
            "NewEnabled",
            "NewPortMappingDescription",
            "NewLeaseDuration",
        ];
        format!(
            "<?xml version=\"1.0\"?><scpd xmlns=\"urn:schemas-upnp-org:service-1-0\"><actionList>\
             {}{}</actionList></scpd>",
            action("AddPortMapping", &mapping),
            action("DeletePortMapping", &mapping[..3]),
        )
    }

    fn between<'a>(text: &'a str, tag: &str) -> &'a str {
        let (_, rest) = text.split_once(&format!("<{tag}>")).unwrap_or_default();
        rest.split_once("</").unwrap_or_default().0
    }

    /// A router that keeps its mappings in a list.
    async fn serve(listener: TcpListener, mappings: Arc<Mutex<Vec<String>>>) {
        loop {
            let (mut stream, _) = listener.accept().await.expect("accepted");
            let mut request = Vec::new();
            let text = loop {
                let mut buffer = [0; 4096];
                let len = stream.read(&mut buffer).await.expect("read");
                request.extend(&buffer[..len]);
                let text = String::from_utf8_lossy(&request).to_ascii_lowercase();
                let wanted = text
                    .split_once("content-length: ")
                    .and_then(|(_, rest)| rest.split_once("\r\n")?.0.parse().ok())
                    .unwrap_or(0);
                if text.split_once("\r\n\r\n").is_some_and(|(_, body)| body.len() >= wanted) {
                    break String::from_utf8_lossy(&request).into_owned();
                }
            };
            let key =
                format!("{} {}", between(&text, "NewProtocol"), between(&text, "NewExternalPort"));
            let response = |action: &str| {
                format!(
                    "<s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\"><s:Body>\
                     <u:{action}Response xmlns:u=\"{SERVICE}\"></u:{action}Response>\
                     </s:Body></s:Envelope>"
                )
            };
            let (status, body) = {
                let mut mappings = mappings.lock().expect("not poisoned");
                if text.starts_with("GET /schema.xml") {
                    ("200 OK", schema())
                } else if text.starts_with("GET ") {
                    ("200 OK", description())
                } else if text.contains("#AddPortMapping") {
                    let client = between(&text, "NewInternalClient");
                    mappings.push(format!(
                        "{key} -> {client}:{} {}",
                        between(&text, "NewInternalPort"),
                        between(&text, "NewPortMappingDescription"),
                    ));
                    ("200 OK", response("AddPortMapping"))
                } else if text.contains("#DeletePortMapping") {
                    mappings.retain(|mapping| !mapping.starts_with(&key));
                    ("200 OK", response("DeletePortMapping"))
                } else if mappings.iter().any(|mapping| mapping.starts_with(&key)) {
                    ("200 OK", response("GetSpecificPortMappingEntry"))
                } else {
                    ("500 Internal Server Error", "<s:Fault></s:Fault>".to_owned())
                }
            };
            let head = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all((head + &body).as_bytes()).await.expect("written");
        }
    }

    async fn answer_searches(socket: UdpSocket, http: SocketAddr) {
        let mut buffer = [0; 1024];
        loop {
            let (_, from) = socket.recv_from(&mut buffer).await.expect("received");
            let answer = format!(
                "HTTP/1.1 200 OK\r\nCACHE-CONTROL: max-age=120\r\n\
                 ST: urn:schemas-upnp-org:device:InternetGatewayDevice:1\r\n\
                 LOCATION: http://{http}/root.xml\r\n\r\n"
            );
            socket.send_to(answer.as_bytes(), from).await.expect("sent");
        }
    }

    #[tokio::test]
    async fn ports_are_mapped_checked_and_unmapped() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bound");
        let http = listener.local_addr().expect("bound");
        let socket = UdpSocket::bind("127.0.0.1:0").await.expect("bound");
        let search_address = socket.local_addr().expect("bound");
        let mappings = Arc::new(Mutex::new(Vec::new()));
        tokio::spawn(serve(listener, mappings.clone()));
        tokio::spawn(answer_searches(socket, http));

        let mut upnp = Upnp { search_address: Some(search_address), ..Upnp::default() };
        upnp.discover(Ipv4Addr::LOCALHOST.into()).await.expect("found");
        let ports = Ports { local: 51413, public: 40_000 };
        assert!(!upnp.is_mapped(ports).await);
        upnp.map(ports).await.expect("mapped");
        assert_eq!(
            *mappings.lock().expect("not poisoned"),
            [
                "TCP 40000 -> 127.0.0.1:51413 Transmission at 51413",
                "UDP 40000 -> 127.0.0.1:51413 Transmission at 51413",
            ]
        );
        assert!(upnp.is_mapped(ports).await);
        upnp.unmap(ports).await.expect("unmapped");
        assert!(mappings.lock().expect("not poisoned").is_empty());
    }
}
