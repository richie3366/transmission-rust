//! Finds out which addresses we have on the Internet.
//!
//! - The *source* address is the one the system would use to reach the Internet. Having one means
//!   that the address family works.
//! - The *global* address is how others see us. It comes from a web service, or from trackers and
//!   peers, so it is not fully reliable. If it differs from the source address, we are behind NAT.

use std::io;
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

use socket2::{Protocol, Type};
use tr_base::net::{AddressExt, AddressFamily, parse_address};

use crate::sockets::new_bound_socket;

const CHECK_INTERVAL: Duration = Duration::from_secs(30 * 60);
const RETRY_INTERVAL: Duration = Duration::from_secs(30);
const HTTP_OK: u16 = 200;

const FAMILIES: [AddressFamily; 2] = [AddressFamily::V4, AddressFamily::V6];

/// Any global address that is not tunnelled will do. Nothing is sent to it.
fn probe_target(family: AddressFamily) -> SocketAddr {
    let ip = match family {
        AddressFamily::V4 => IpAddr::from([91, 121, 74, 28]),
        AddressFamily::V6 => IpAddr::from([0x2001, 0x1890, 0x1112, 1, 0, 0, 0, 0x20]),
    };
    SocketAddr::new(ip, 6969)
}

/// Asks the system which local address it uses to reach the Internet.
///
/// Connecting a UDP socket only chooses a route. An answer does not prove that anything can be
/// reached.
fn system_source_address(bind_to: IpAddr) -> io::Result<IpAddr> {
    let socket = new_bound_socket(Type::DGRAM, Protocol::UDP, SocketAddr::new(bind_to, 0))?;
    socket.connect(&probe_target(bind_to.family()).into())?;
    let address = socket.local_addr()?.as_socket();
    address.map(|address| address.ip()).ok_or_else(|| io::ErrorKind::Unsupported.into())
}

/// Whether the system has no support at all for an address family.
fn is_unsupported(error: &io::Error) -> bool {
    #[cfg(windows)]
    const CODE: i32 = 10047;
    #[cfg(any(target_os = "linux", target_os = "android"))]
    const CODE: i32 = 97;
    #[cfg(not(any(windows, target_os = "linux", target_os = "android")))]
    const CODE: i32 = 47;
    error.raw_os_error() == Some(CODE)
}

/// Settings for one address family.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Options {
    /// The local address to use, as written by the user. Anything invalid means no preference.
    pub bind_address: String,
    /// Web services that answer with the caller's address. The next is used if one fails.
    pub services: Vec<String>,
}

/// A web page to fetch over a certain address family.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Query {
    pub family: AddressFamily,
    pub url: String,
}

struct Family {
    options: Options,
    is_supported: bool,
    was_checked: bool,
    source: Option<IpAddr>,
    global: Option<IpAddr>,
    /// The services that were not tried yet, while a query is running.
    remaining: Option<Vec<String>>,
    check_at: Instant,
}

pub struct PublicAddresses {
    /// For IPv4 and IPv6.
    families: [Family; 2],
    find_source: fn(IpAddr) -> io::Result<IpAddr>,
}

impl PublicAddresses {
    #[must_use]
    pub fn new(v4: Options, v6: Options, now: Instant) -> Self {
        Self {
            families: [v4, v6].map(|options| Family {
                options,
                is_supported: true,
                was_checked: false,
                source: None,
                global: None,
                remaining: None,
                check_at: now,
            }),
            find_source: system_source_address,
        }
    }

    /// Changes the settings of a family and checks it again.
    pub fn set_options(&mut self, family: AddressFamily, options: Options, now: Instant) {
        let family = &mut self.families[family as usize];
        family.options = options;
        family.check_at = now;
    }

    #[must_use]
    pub fn is_supported(&self, family: AddressFamily) -> bool {
        self.families[family as usize].is_supported
    }

    #[must_use]
    pub fn source(&self, family: AddressFamily) -> Option<IpAddr> {
        self.families[family as usize].source
    }

    #[must_use]
    pub fn global(&self, family: AddressFamily) -> Option<IpAddr> {
        self.families[family as usize].global
    }

    /// The address the user chose, if it fits the family.
    #[must_use]
    pub fn configured_bind_address(&self, family: AddressFamily) -> Option<IpAddr> {
        parse_address(&self.families[family as usize].options.bind_address)
            .filter(|address| address.family() == family)
    }

    /// The local address for our sockets.
    ///
    /// Computers often have several IPv6 addresses. The one that reaches the Internet is the best
    /// choice (BEP 32).
    #[must_use]
    pub fn bind_address(&self, family: AddressFamily) -> IpAddr {
        self.configured_bind_address(family)
            .or_else(|| {
                let source = self.source(family).filter(AddressExt::is_global_unicast);
                source.filter(|_| family == AddressFamily::V6)
            })
            .unwrap_or_else(|| family.any())
    }

    /// Records our global address. Returns false if it cannot be one.
    pub fn set_global(&mut self, address: IpAddr) -> bool {
        if !address.is_global_unicast() {
            return false;
        }
        let global = &mut self.families[address.family() as usize].global;
        if global.replace(address) != Some(address) {
            log::info!("Cached {} global address {address}", address.family());
        }
        true
    }

    /// When to call [`Self::poll`] next. `None` if no family is supported.
    #[must_use]
    pub fn next_wake(&self) -> Option<Instant> {
        self.families
            .iter()
            .filter(|family| family.is_supported)
            .map(|family| family.check_at)
            .min()
    }

    /// Checks the families that are due. The result of each query goes to [`Self::receive`].
    pub fn poll(&mut self, now: Instant) -> Vec<Query> {
        let due = FAMILIES.into_iter().filter(|&family| {
            let family = &self.families[family as usize];
            family.is_supported && now >= family.check_at
        });
        due.collect::<Vec<_>>().into_iter().filter_map(|family| self.check(family, now)).collect()
    }

    fn check(&mut self, family: AddressFamily, now: Instant) -> Option<Query> {
        let bind_to = self.configured_bind_address(family).unwrap_or_else(|| family.any());
        let result = (self.find_source)(bind_to);
        let state = &mut self.families[family as usize];
        state.was_checked = true;
        match result {
            Ok(source) => {
                state.check_at = now + CHECK_INTERVAL;
                if state.source.replace(source) != Some(source) {
                    log::info!("Cached {family} source address {source}");
                }
                if state.remaining.is_some() {
                    // The previous query is still running.
                    return None;
                }
                let mut services = state.options.services.clone();
                services.reverse();
                state.remaining = Some(services);
                self.next_query(family, now)
            }
            Err(error) => {
                state.check_at = now + RETRY_INTERVAL;
                state.source = None;
                state.global = None;
                log::debug!("Couldn't obtain source {family} address: {error}");
                if is_unsupported(&error) {
                    state.is_supported = false;
                    log::info!("Your machine does not support {family}");
                }
                if self.families.iter().all(|state| state.was_checked && state.source.is_none()) {
                    log::error!(
                        "Couldn't obtain source address in any IP protocol, no network \
                         connections possible"
                    );
                }
                None
            }
        }
    }

    fn next_query(&mut self, family: AddressFamily, now: Instant) -> Option<Query> {
        let state = &mut self.families[family as usize];
        if let Some(url) = state.remaining.as_mut().and_then(Vec::pop) {
            return Some(Query { family, url });
        }
        state.remaining = None;
        if !state.options.services.is_empty() {
            state.global = None;
            state.check_at = now + RETRY_INTERVAL;
        }
        None
    }

    /// Handles the answer to a query. Returns another one if it was of no use.
    pub fn receive(
        &mut self,
        query: &Query,
        status: u16,
        body: &[u8],
        now: Instant,
    ) -> Option<Query> {
        let family = query.family;
        let address = std::str::from_utf8(body)
            .ok()
            .and_then(|text| parse_address(text.trim()))
            .filter(|address| status == HTTP_OK && address.family() == family);
        if let Some(address) = address
            && self.set_global(address)
        {
            log::debug!(
                "Successfully updated global {family} address to {address} using {}",
                query.url
            );
            let state = &mut self.families[family as usize];
            state.remaining = None;
            state.check_at = now + CHECK_INTERVAL;
            return None;
        }
        log::debug!(
            "Couldn't obtain global {family} address from {}: HTTP status {status}",
            query.url
        );
        self.next_query(family, now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const V4: AddressFamily = AddressFamily::V4;
    const V6: AddressFamily = AddressFamily::V6;

    fn options(bind_address: &str, services: &[&str]) -> Options {
        Options {
            bind_address: bind_address.to_owned(),
            services: services.iter().map(|&url| url.to_owned()).collect(),
        }
    }

    fn addresses(services: &[&str], now: Instant) -> PublicAddresses {
        let mut addresses = PublicAddresses::new(options("", services), options("", services), now);
        addresses.find_source = |bind_to| match bind_to.family() {
            V4 => Ok(IpAddr::from([192, 168, 1, 2])),
            V6 => Err(io::ErrorKind::NetworkUnreachable.into()),
        };
        addresses
    }

    #[test]
    fn bind_address_must_fit_the_family() {
        for (text, v4, v6) in [
            ("8.8.8.8", "8.8.8.8", "::"),
            ("192.168.133.133", "192.168.133.133", "::"),
            ("fd12:3456:789a:1::1", "0.0.0.0", "fd12:3456:789a:1::1"),
            ("2001:1890:1112:1::20", "0.0.0.0", "2001:1890:1112:1::20"),
            ("asdasd", "0.0.0.0", "::"),
        ] {
            let addresses =
                PublicAddresses::new(options(text, &[]), options(text, &[]), Instant::now());
            assert_eq!(addresses.bind_address(V4).to_string(), v4);
            assert_eq!(addresses.bind_address(V6).to_string(), v6);
        }
    }

    #[test]
    fn only_global_addresses_are_kept() {
        let mut addresses = addresses(&[], Instant::now());
        for (text, expected) in [
            ("8.8.8.8", true),
            ("192.168.133.133", false),
            ("172.16.241.133", false),
            ("2001:1890:1112:1::20", true),
            ("fd12:3456:789a:1::1", true),
        ] {
            let address: IpAddr = text.parse().expect("valid");
            assert_eq!(addresses.set_global(address), expected, "{text}");
            assert_eq!(addresses.global(address.family()) == Some(address), expected, "{text}");
        }
    }

    #[test]
    fn services_are_tried_in_order() {
        let now = Instant::now();
        let mut addresses = addresses(&["one", "two", "three"], now);
        let queries = addresses.poll(now);
        assert_eq!(queries, [Query { family: V4, url: "one".to_owned() }]);
        assert_eq!(addresses.source(V4), Some(IpAddr::from([192, 168, 1, 2])));
        assert_eq!(addresses.source(V6), None);

        let second = addresses.receive(&queries[0], 500, b"8.8.8.8", now).expect("another");
        assert_eq!(second.url, "two");
        let third = addresses.receive(&second, 200, b"10.0.0.1", now).expect("another");
        assert_eq!(third.url, "three");
        assert_eq!(addresses.receive(&third, 200, b" 8.8.8.8\r\n", now), None);
        assert_eq!(addresses.global(V4), Some(IpAddr::from([8, 8, 8, 8])));
    }

    #[test]
    fn failures_are_retried_sooner() {
        let now = Instant::now();
        let mut addresses = addresses(&["one"], now);
        let query = addresses.poll(now).remove(0);
        assert_eq!(addresses.receive(&query, 200, b"2001:1890:1112:1::20", now), None);
        assert_eq!(addresses.global(V4), None);
        assert_eq!(addresses.global(V6), None);
        assert_eq!(addresses.poll(now + Duration::from_secs(29)), []);
        let later = now + Duration::from_secs(30);
        let query = addresses.poll(later).remove(0);
        addresses.receive(&query, 200, b"8.8.8.8", later);
        assert_eq!(addresses.poll(later + Duration::from_secs(29 * 60)), []);
        assert_eq!(addresses.poll(later + Duration::from_secs(30 * 60)).len(), 1);
    }

    #[test]
    fn the_system_is_asked() {
        // Whether there is a route depends on the machine.
        if let Ok(address) = system_source_address(V4.any()) {
            assert!(address.is_ipv4() && !address.is_unspecified());
        }
        if let Ok(address) = system_source_address(V6.any()) {
            assert!(address.is_ipv6() && !address.is_unspecified());
        }
    }
}
