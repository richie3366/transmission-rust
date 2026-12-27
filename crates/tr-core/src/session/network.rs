//! The connections of the session to the outside, and its main loop.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use log::LevelFilter;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::time::{Interval, MissedTickBehavior, interval, sleep_until, timeout_at};
use tr_base::net::{AddressFamily, Pex, SocketAddress, parse_address};
use tr_base::strings::strip;
use tr_base::types::{Direction, EncryptionMode, LogLevel, PeerFrom, TorrentId};
use tr_base::version::VERSION;
use tr_crypto::random;
use tr_dht::{DEFAULT_BOOTSTRAP_HOSTS, Dht, read_bootstrap_hosts};
use tr_fs::platform::set_umask;
use tr_metainfo::AnnounceList;
use tr_net::lpd::{self, Lpd};
use tr_net::port_forwarding::{self, PortForwarding, Ports};
use tr_net::public_address::{self, PublicAddresses, Query};
use tr_net::sockets::{self, PeerSocketOptions};
use tr_net::udp::{self, UdpSockets};
use tr_net::web;
use tr_peer::manager::{self, NetEvent, PULSE_MS};
use tr_peer::swarm::{Effect, WebseedId};
use tr_peer::webseed::Fetch;
use tr_tracker::announcer::{AnnounceTicket, Notice, Outgoing};
use tr_tracker::udp::{Lookup, Output, Ticket, UdpTrackers};
use tr_tracker::{AnnounceRequest, AnnounceResponse, Event as TrackerEvent, ScrapeResponse};

use super::{Notification, Session};
use crate::disk::Continuation;
use crate::handle::Command;
use crate::settings::SessionSettings;
use crate::shared::{Shared, TrackerSource, unix_time};
use crate::torrent::Problem;
use crate::verify;

const UTP_CHECK_INTERVAL: Duration = Duration::from_millis(50);
const SAVE_INTERVAL: Duration = Duration::from_secs(360);
const SEED_LIMIT_INTERVAL: Duration = Duration::from_secs(10);
const MAX_DATAGRAM_LEN: usize = 65536;
/// How much of a web seed's answer may arrive between two pulses if there is no limit.
const UNLIMITED: usize = 1 << 30;

/// News from background tasks.
pub(crate) enum Internal {
    Verify {
        torrent: TorrentId,
        number: u64,
        event: verify::Event,
    },
    Announced(Option<AnnounceTicket>, AnnounceResponse),
    Scraped(ScrapeResponse),
    /// One of the tasks that the program waits for when it ends is done.
    TaskDone,
    TrackerFound(Lookup, Option<IpAddr>),
    PublicAddress(Query, web::Response),
    Fetched {
        torrent: TorrentId,
        webseed: WebseedId,
        fetch: Fetch,
        response: web::Response,
    },
    DhtNodes(Vec<SocketAddress>),
    Continue(Box<dyn FnOnce(&mut Session) + Send>),
}

/// How much a web seed may send. The session refills it regularly.
#[derive(Default)]
struct Budget {
    /// Negative if more was received than allowed. Otherwise, data that arrives in large parts
    /// would wait forever if the limit is low.
    left: AtomicI64,
    received: AtomicUsize,
}

impl Budget {
    fn refill(&self, bytes: usize) {
        let bytes = i64::try_from(bytes).unwrap_or(i64::MAX);
        let debt = self.left.load(Ordering::Relaxed).min(0);
        self.left.store(bytes.saturating_add(debt), Ordering::Relaxed);
    }
}

impl web::Throttle for Budget {
    fn allowed(&self, bytes: usize) -> usize {
        if self.left.load(Ordering::Relaxed) > 0 { bytes } else { 0 }
    }

    fn received(&self, bytes: usize) {
        let signed = i64::try_from(bytes).unwrap_or(i64::MAX);
        self.left.fetch_sub(signed, Ordering::Relaxed);
        self.received.fetch_add(bytes, Ordering::Relaxed);
    }
}

enum Pending {
    Announce(Option<AnnounceTicket>),
    Scrape,
}

pub(super) struct Network {
    sender: mpsc::UnboundedSender<Internal>,
    receiver: mpsc::UnboundedReceiver<Internal>,
    web: web::Client,
    udp: UdpSockets,
    /// For IPv4 and IPv6.
    listeners: [Option<TcpListener>; 2],
    udp_trackers: UdpTrackers,
    tickets: HashMap<Ticket, Pending>,
    last_ticket: Ticket,
    dht: Option<Dht>,
    lpd: Option<Lpd>,
    /// When torrents were announced to the local network.
    local_announcements: HashMap<TorrentId, Instant>,
    /// `None` once the session has ended.
    forwarding: Option<PortForwarding>,
    forwarding_events: mpsc::UnboundedReceiver<port_forwarding::Event>,
    downloads: HashMap<(TorrentId, WebseedId), Arc<Budget>>,
    pending_tasks: usize,
}

/// Why the main loop has woken up.
enum Wake {
    Command(Option<Command>),
    Peers(NetEvent),
    Internal(Internal),
    Disk(Continuation),
    Forwarding(port_forwarding::Event),
    Accepted(TcpStream),
    Udp,
    LocalPeer(lpd::Found),
    UtpCheck,
    Pulse,
    Second,
    SeedLimits,
    LocalAnnouncement,
    Save,
    Dht,
    Addresses,
}

struct Timers {
    utp_check: Interval,
    pulse: Interval,
    second: Interval,
    seed_limits: Interval,
    local_announcement: Interval,
    save: Interval,
}

impl Timers {
    fn new() -> Self {
        let timer = |period| {
            let mut timer = interval(period);
            // After the computer has slept, nothing has to be made up for.
            timer.set_missed_tick_behavior(MissedTickBehavior::Delay);
            timer
        };
        Self {
            utp_check: timer(UTP_CHECK_INTERVAL),
            pulse: timer(Duration::from_millis(PULSE_MS)),
            second: timer(Duration::from_secs(1)),
            seed_limits: timer(SEED_LIMIT_INTERVAL),
            local_announcement: timer(lpd::ANNOUNCE_INTERVAL),
            save: timer(SAVE_INTERVAL),
        }
    }
}

fn address_options(settings: &SessionSettings, family: AddressFamily) -> public_address::Options {
    let (bind_address, services) = match family {
        AddressFamily::V4 => (&settings.bind_address_ipv4, &settings.ip_endpoints_ipv4),
        AddressFamily::V6 => (&settings.bind_address_ipv6, &settings.ip_endpoints_ipv6),
    };
    public_address::Options { bind_address: bind_address.clone(), services: services.clone() }
}

pub(super) fn public_addresses(settings: &SessionSettings) -> PublicAddresses {
    let [v4, v6] = AddressFamily::ALL.map(|family| address_options(settings, family));
    PublicAddresses::new(v4, v6, Instant::now())
}

/// Used until the settings are applied for the first time.
pub(super) fn initial_peer_settings() -> manager::Settings {
    manager::Settings {
        encryption: EncryptionMode::EncryptionPreferred,
        allows_tcp: false,
        allows_utp: false,
        transports: Vec::new(),
        peer_limit: 0,
        bind_v4: Ipv4Addr::UNSPECIFIED.into(),
        bind_v6: Ipv6Addr::UNSPECIFIED.into(),
        socket: PeerSocketOptions::default(),
        dht_port: None,
    }
}

/// uTP connections get the same buffers as others.
pub(super) fn utp_options() -> tr_utp::Options {
    let (receive, send) = udp::default_buffer_sizes();
    let default = tr_utp::Options::default();
    tr_utp::Options {
        receive_buffer: receive.unwrap_or(default.receive_buffer),
        send_buffer: send.unwrap_or(default.send_buffer),
        ..default
    }
}

fn web_options(shared: &Shared) -> web::Options {
    let configured = |family| shared.addresses.configured_bind_address(family);
    let specific = |address: &IpAddr| !address.is_unspecified();
    let bind = AddressFamily::ALL.map(|family| configured(family).filter(specific));
    web::Options {
        user_agent: format!("Transmission/{VERSION}"),
        proxy: shared.settings.proxy_url.clone(),
        bind_v4: bind.into_iter().flatten().find_map(|address| match address {
            IpAddr::V4(address) => Some(address),
            IpAddr::V6(_) => None,
        }),
        bind_v6: bind.into_iter().flatten().find_map(|address| match address {
            IpAddr::V6(address) => Some(address),
            IpAddr::V4(_) => None,
        }),
        cookie_file: Some(shared.folders.config.join("cookies.txt")).filter(|path| path.exists()),
    }
}

fn level_filter(level: LogLevel) -> LevelFilter {
    match level {
        LogLevel::Off => LevelFilter::Off,
        LogLevel::Critical | LogLevel::Error => LevelFilter::Error,
        LogLevel::Warn => LevelFilter::Warn,
        LogLevel::Info => LevelFilter::Info,
        LogLevel::Debug => LevelFilter::Debug,
        LogLevel::Trace => LevelFilter::Trace,
    }
}

fn random_port(settings: &SessionSettings) -> u16 {
    let (a, b) = (settings.peer_port_random_low, settings.peer_port_random_high);
    let (low, high) = (a.min(b), a.max(b));
    let offset = random::below(usize::from(high - low) + 1);
    low + u16::try_from(offset).unwrap_or(0)
}

async fn accept(listener: Option<&TcpListener>) -> TcpStream {
    loop {
        let Some(listener) = listener else {
            return std::future::pending().await;
        };
        match listener.accept().await {
            Ok((stream, _)) => return stream,
            Err(error) => {
                log::debug!("Couldn't accept a connection: {error}");
                // There may be too many open files. Trying again at once would keep us busy.
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    }
}

async fn receive_locally(lpd: Option<&mut Lpd>) -> lpd::Found {
    match lpd {
        Some(lpd) => lpd.receive().await,
        None => std::future::pending().await,
    }
}

async fn wait_until(time: Option<Instant>) {
    match time {
        Some(time) => sleep_until(time.into()).await,
        None => std::future::pending().await,
    }
}

impl Network {
    pub fn new(shared: &Shared) -> Self {
        let (sender, receiver) = mpsc::unbounded_channel();
        let (forwarding_sender, forwarding_events) = mpsc::unbounded_channel();
        let forwarding =
            PortForwarding::new(port_forwarding::Options::default(), forwarding_sender);
        Self {
            sender,
            receiver,
            web: web::Client::new(web_options(shared)),
            udp: UdpSockets::closed(),
            listeners: [None, None],
            udp_trackers: UdpTrackers::new(),
            tickets: HashMap::new(),
            last_ticket: 0,
            dht: None,
            lpd: None,
            local_announcements: HashMap::new(),
            forwarding: Some(forwarding),
            forwarding_events,
            downloads: HashMap::new(),
            pending_tasks: 0,
        }
    }

    pub fn sender(&self) -> mpsc::UnboundedSender<Internal> {
        self.sender.clone()
    }

    /// Announces a torrent to the local network with the next announcement.
    pub fn announce_locally(&mut self, id: TorrentId) {
        self.local_announcements.remove(&id);
    }

    /// Runs a task that must finish before the program ends.
    fn spawn(&mut self, task: impl Future<Output = ()> + Send + 'static) {
        self.pending_tasks += 1;
        let sender = self.sender();
        tokio::spawn(async move {
            task.await;
            // Nobody listens any more when the program ends.
            let _ = sender.send(Internal::TaskDone);
        });
    }
}

impl Session {
    /// For downloads that do not belong to a torrent.
    #[must_use]
    pub fn web(&self) -> web::Client {
        self.network.web.clone()
    }

    #[must_use]
    pub fn port_forwarding_state(&self) -> tr_base::types::PortForwardingState {
        self.network
            .forwarding
            .as_ref()
            .map_or(tr_base::types::PortForwardingState::Unmapped, PortForwarding::state)
    }

    /// Runs a task in the background, and continues with its result.
    pub fn run_after<T: Send + 'static>(
        &self,
        task: impl Future<Output = T> + Send + 'static,
        then: impl FnOnce(&mut Session, T) + Send + 'static,
    ) {
        let sender = self.network.sender();
        tokio::spawn(async move {
            let result = task.await;
            let then = Box::new(|session: &mut Session| then(session, result));
            // Nobody listens any more when the program ends.
            let _ = sender.send(Internal::Continue(then));
        });
    }

    /// The port that others can connect to.
    #[must_use]
    pub fn public_port(&self) -> u16 {
        self.core.shared.public_port
    }

    /// The port that we listen on.
    #[must_use]
    pub fn local_port(&self) -> u16 {
        self.core.shared.local_port
    }

    // --- Settings

    /// Applies the settings that differ from `old`, or all of them.
    pub(super) fn apply_settings(&mut self, old: Option<&SessionSettings>) {
        fn differs<T: PartialEq>(
            old: Option<&SessionSettings>,
            new: &SessionSettings,
            field: impl Fn(&SessionSettings) -> T,
        ) -> bool {
            old.is_none_or(|old| field(old) != field(new))
        }

        self.core.shared.settings.update_preferred_transports();
        let new = self.core.shared.settings.clone();
        let shared = &mut self.core.shared;
        let now = Instant::now();

        if differs(old, &new, |settings| settings.log_level) {
            log::set_max_level(level_filter(new.log_level));
        }
        if differs(old, &new, |settings| settings.umask) {
            set_umask(new.umask.0);
        }
        let mut has_address_changed = [false; 2];
        for family in AddressFamily::ALL {
            if differs(old, &new, |settings| address_options(settings, family)) {
                shared.addresses.set_options(family, address_options(&new, family), now);
                has_address_changed[family as usize] = true;
            }
        }
        if has_address_changed.contains(&true) {
            self.check_addresses();
        }
        if differs(old, &new, |settings| settings.default_trackers.clone()) {
            let trackers = AnnounceList::parse(&new.default_trackers).unwrap_or_default();
            self.core.shared.default_trackers = trackers;
            let public = self.torrents().filter(|torrent| !torrent.is_private());
            for id in public.map(super::Torrent::id).collect::<Vec<_>>() {
                self.update_trackers(id);
            }
        }
        if differs(old, &new, |settings| settings.blocklist_enabled) {
            self.core.shared.blocklists.set_enabled(new.blocklist_enabled);
            self.on_blocklists_changed();
        }

        let shared = &mut self.core.shared;
        let port = if old.is_none() && new.peer_port_random_on_start {
            random_port(&new)
        } else if old.is_some() && !differs(old, &new, |settings| settings.peer_port) {
            // This may be a random one.
            shared.local_port
        } else {
            new.peer_port
        };
        let has_port_changed = old.is_none() || port != shared.local_port;
        if has_port_changed {
            shared.local_port = port;
            shared.public_port = port;
        }
        shared.update_peer_settings();
        shared.announcer.set_scrapes_paused(new.scrape_paused_torrents_enabled);
        self.network.web.set_options(web_options(shared));

        let has_changed = has_port_changed || has_address_changed.contains(&true);
        if has_changed || differs(old, &new, |settings| settings.tcp_enabled) {
            self.listen();
        }
        if has_changed || differs(old, &new, |settings| settings.utp_enabled) {
            self.open_udp();
        }
        if has_changed || differs(old, &new, |settings| settings.port_forwarding_enabled) {
            self.update_forwarding();
        }
        if has_address_changed.contains(&true)
            || differs(old, &new, |settings| settings.lpd_enabled)
        {
            // The old one must be gone before the new one can use the port.
            self.network.lpd = None;
            if new.lpd_enabled {
                let addresses = &self.core.shared.addresses;
                let bind_to = AddressFamily::ALL.map(|family| addresses.bind_address(family));
                self.network.lpd = Lpd::new(bind_to);
            }
        }
        if has_changed || differs(old, &new, |settings| settings.dht_enabled) {
            self.save_dht();
            self.network.dht = None;
            if new.dht_enabled {
                self.start_dht();
            }
        }
        self.verifier.set_rest(new.sleep_per_seconds_during_verify);
        self.update_session_limits();
        if old.is_some() && has_port_changed {
            self.on_public_port_changed();
        }
    }

    fn listen(&mut self) {
        self.network.listeners = [None, None];
        let shared = &self.core.shared;
        if !shared.settings.tcp_enabled {
            return;
        }
        for family in AddressFamily::ALL {
            if !shared.addresses.is_supported(family) {
                continue;
            }
            let address =
                SocketAddress::new(shared.addresses.bind_address(family), shared.local_port);
            match sockets::listen(address) {
                Ok(listener) => {
                    log::info!("Listening to incoming peer connections on {address}");
                    self.network.listeners[family as usize] = Some(listener);
                }
                Err(error) => log::error!("Couldn't bind port {address}: {error}"),
            }
        }
    }

    fn open_udp(&mut self) {
        // The old sockets must be gone before the new ones can use the port.
        self.network.udp = UdpSockets::closed();
        let shared = &self.core.shared;
        let address = |family| {
            let is_supported = shared.addresses.is_supported(family);
            is_supported.then(|| shared.addresses.bind_address(family))
        };
        self.network.udp = UdpSockets::bind(&udp::Options {
            port: shared.local_port,
            v4: address(AddressFamily::V4),
            v6: address(AddressFamily::V6),
            is_utp_enabled: shared.settings.utp_enabled,
            type_of_service: shared.settings.peer_socket_diffserv.0.into(),
        });
        self.update_routes();
    }

    fn update_forwarding(&mut self) {
        let shared = &self.core.shared;
        if let Some(forwarding) = &self.network.forwarding {
            forwarding.set_options(port_forwarding::Options {
                is_enabled: shared.settings.port_forwarding_enabled,
                ports: Ports { local: shared.local_port, public: shared.public_port },
                bind_to: shared.addresses.bind_address(AddressFamily::V4),
            });
        }
    }

    fn on_forwarding_event(&mut self, event: port_forwarding::Event) {
        match event {
            port_forwarding::Event::StateChanged(_) => {
                self.notify(Notification::PortForwardingChanged);
            }
            port_forwarding::Event::Forwarded(ports) => {
                let shared = &mut self.core.shared;
                // This may be about a port that we have used before.
                if ports.local == shared.local_port && ports.public != shared.public_port {
                    shared.public_port = ports.public;
                    self.update_forwarding();
                    self.on_public_port_changed();
                }
            }
        }
    }

    /// Tells the trackers about our new port.
    fn on_public_port_changed(&mut self) {
        let now = unix_time();
        let running = self.torrents().filter(|torrent| torrent.is_running);
        for id in running.map(super::Torrent::id).collect::<Vec<_>>() {
            self.core.shared.announcer.announce(id, TrackerEvent::Started, now);
        }
    }

    // --- Our own address

    fn check_addresses(&mut self) {
        let queries = self.core.shared.addresses.poll(Instant::now());
        for query in queries {
            self.query_address(query);
        }
        self.update_routes();
    }

    /// Without a route, sending to the Internet would only cause errors.
    fn update_routes(&mut self) {
        for family in AddressFamily::ALL {
            let has_route = self.core.shared.addresses.source(family).is_some();
            self.network.udp.set_has_route(family, has_route);
        }
    }

    fn query_address(&self, query: Query) {
        let (web, sender) = (self.web(), self.network.sender());
        tokio::spawn(async move {
            let request = web::Request {
                family: Some(query.family),
                timeout: Duration::from_secs(30),
                ..web::Request::new(query.url.as_str())
            };
            let response = web.fetch(request).await;
            let _ = sender.send(Internal::PublicAddress(query, response));
        });
    }

    // --- Distributed hash table

    fn start_dht(&mut self) {
        let udp = &self.network.udp;
        let options = tr_dht::Options {
            peer_port: self.core.shared.public_port,
            has_v4: udp.has(AddressFamily::V4),
            has_v6: udp.has(AddressFamily::V6),
        };
        let now = Instant::now();
        let folder = self.config_dir().to_owned();
        self.network.dht = Some(Dht::new(options, tr_dht::State::load(&folder), now));
        let mut hosts = read_bootstrap_hosts(&folder);
        hosts.extend(DEFAULT_BOOTSTRAP_HOSTS.map(|(host, port)| (host.to_owned(), port)));
        let sender = self.network.sender();
        tokio::spawn(async move {
            for (host, port) in hosts {
                let found = tokio::net::lookup_host((host.as_str(), port)).await;
                match found {
                    Ok(nodes) => {
                        let nodes = nodes.map(SocketAddress::from).collect();
                        let _ = sender.send(Internal::DhtNodes(nodes));
                    }
                    Err(error) => log::debug!("Couldn't look up '{host}:{port}': {error}"),
                }
            }
        });
    }

    fn save_dht(&self) {
        let state = self.network.dht.as_ref().and_then(|dht| dht.state(Instant::now()));
        if let Some(state) = state
            && let Err(error) = state.save(self.config_dir())
        {
            log::warn!("Couldn't save the DHT nodes: {error}");
        }
    }

    fn poll_dht(&mut self) {
        let Self { network, core, .. } = self;
        if let Some(dht) = &mut network.dht {
            dht.poll(Instant::now(), || {
                let torrents = core.entries.values().map(|entry| &entry.torrent);
                let is_wanted =
                    |torrent: &&super::Torrent| torrent.is_running && !torrent.is_private();
                torrents.filter(is_wanted).map(super::Torrent::info_hash).collect()
            });
        }
    }

    // --- Local peers

    fn announce_to_local_peers(&mut self) {
        let Some(lpd) = &self.network.lpd else {
            return;
        };
        let public = self.torrents().filter(|torrent| torrent.is_running && !torrent.is_private());
        let torrents: Vec<_> = public
            .map(|torrent| lpd::Torrent {
                info_hash: torrent.info_hash(),
                is_seeding: torrent.is_done(),
                announced_at: self.network.local_announcements.get(&torrent.id()).copied(),
            })
            .collect();
        let now = Instant::now();
        for info_hash in lpd.announce(self.core.shared.public_port, &torrents, now) {
            if let Some(id) = self.find(&info_hash) {
                self.network.local_announcements.insert(id, now);
            }
        }
    }

    fn on_local_peer(&mut self, found: &lpd::Found) {
        for info_hash in &found.info_hashes {
            let torrent = self.find(info_hash).and_then(|id| self.torrent(id));
            if let Some(torrent) = torrent.filter(|torrent| !torrent.is_private()) {
                self.add_peers(torrent.id(), &[found.peer], PeerFrom::Lpd);
            }
        }
    }

    /// Adds peers that somebody has named.
    pub fn add_peers(&mut self, id: TorrentId, peers: &[SocketAddress], from: PeerFrom) {
        let peers: Vec<_> = peers.iter().copied().map(Pex::new).collect();
        self.with_peers(id, |swarm, cx| swarm.add_peers(&peers, from, cx));
    }

    // --- Trackers

    fn contact_trackers(&mut self) {
        let now = unix_time();
        let source =
            TrackerSource { entries: &self.core.entries, port: self.core.shared.public_port };
        for outgoing in self.core.shared.announcer.round(&source, now) {
            match outgoing {
                Outgoing::Announce(ticket, request) => self.send_announcement(ticket, request),
                Outgoing::Scrape(request) => {
                    if is_udp(&request.scrape_url) {
                        let ticket = self.new_ticket(Pending::Scrape);
                        self.network.udp_trackers.scrape(ticket, &request, now);
                        continue;
                    }
                    let (web, sender) = (self.web(), self.network.sender());
                    // Nobody waits for scrapes when the program ends.
                    tokio::spawn(async move {
                        let response = tr_tracker::http::scrape(&web, &request).await;
                        let _ = sender.send(Internal::Scraped(response));
                    });
                }
            }
        }
        self.network.udp_trackers.check_timeouts(now);
    }

    fn new_ticket(&mut self, pending: Pending) -> Ticket {
        self.network.last_ticket += 1;
        self.network.tickets.insert(self.network.last_ticket, pending);
        self.network.last_ticket
    }

    fn send_announcement(&mut self, ticket: Option<AnnounceTicket>, request: AnnounceRequest) {
        let Shared { settings, addresses, .. } = &self.core.shared;
        let announce_ip = strip(&settings.announce_ip);
        let announce_ip = Some(announce_ip)
            .filter(|ip| settings.announce_ip_enabled && !ip.is_empty())
            .map(str::to_owned);
        if is_udp(&request.announce_url) {
            let announce_ip = announce_ip.and_then(|ip| parse_address(&ip));
            let ticket = self.new_ticket(Pending::Announce(ticket));
            self.network.udp_trackers.announce(ticket, &request, announce_ip, unix_time());
            return;
        }
        let global = |family| addresses.global(family);
        let options = tr_tracker::http::Options {
            requires_encryption: settings.encryption == EncryptionMode::EncryptionRequired,
            global_v4: global(AddressFamily::V4).and_then(|address| match address {
                IpAddr::V4(address) => Some(address),
                IpAddr::V6(_) => None,
            }),
            global_v6: global(AddressFamily::V6).and_then(|address| match address {
                IpAddr::V6(address) => Some(address),
                IpAddr::V4(_) => None,
            }),
            announce_ip,
        };
        let (web, sender) = (self.web(), self.network.sender());
        self.network.spawn(async move {
            tr_tracker::http::announce(&web, &request, &options, |response| {
                let _ = sender.send(Internal::Announced(ticket, response));
            })
            .await;
        });
    }

    fn on_announced(&mut self, ticket: Option<AnnounceTicket>, response: AnnounceResponse) {
        let Some(ticket) = ticket else {
            return;
        };
        let notices = self.core.shared.announcer.announce_done(ticket, response, unix_time());
        for notice in notices {
            self.on_notice(ticket.torrent(), notice);
        }
    }

    fn on_scraped(&mut self, response: &ScrapeResponse) {
        for (id, notice) in self.core.shared.announcer.scrape_done(response, unix_time()) {
            self.on_notice(id, notice);
        }
    }

    fn on_notice(&mut self, id: TorrentId, notice: Notice) {
        match notice {
            Notice::Peers(peers) => self.add_peers(id, &peers, PeerFrom::Tracker),
            Notice::ExternalIp(address) => {
                self.core.shared.addresses.set_global(address);
            }
            Notice::Counts { leechers, downloaders, .. } => {
                let has_no_leechers = leechers == Some(0) || downloaders == Some(0);
                let is_private = self.torrent(id).is_some_and(super::Torrent::is_private);
                // Public torrents have peers that no tracker knows.
                if is_private && has_no_leechers {
                    self.with_peers(id, |swarm, _| swarm.on_all_upload_only());
                }
            }
            Notice::Warning { announce_url, text } => {
                if let Some(torrent) = self.torrent_mut(id) {
                    log::warn!("{}: Tracker warning: '{text}'", torrent.name());
                    torrent.problem = Problem::TrackerWarning { announce_url, text };
                }
            }
            Notice::Error { announce_url, text } => {
                if let Some(torrent) = self.torrent_mut(id) {
                    torrent.problem = Problem::TrackerError { announce_url, text };
                }
            }
            Notice::ErrorClear { .. } => {
                if let Some(torrent) = self.torrent_mut(id)
                    && torrent.problem.announce_url().is_some()
                {
                    torrent.problem = Problem::None;
                }
            }
        }
    }

    fn handle_udp_trackers(&mut self) {
        while let Some(output) = self.network.udp_trackers.next_output() {
            match output {
                Output::Datagram { to, data } => self.network.udp.send(&data, to),
                Output::Lookup(lookup) => {
                    let sender = self.network.sender();
                    tokio::spawn(async move {
                        let found =
                            tokio::net::lookup_host((lookup.host.as_str(), lookup.port)).await;
                        let is_right = |address: &IpAddr| {
                            address.is_ipv4() == (lookup.family == AddressFamily::V4)
                        };
                        let address =
                            found.into_iter().flatten().map(|address| address.ip()).find(is_right);
                        let _ = sender.send(Internal::TrackerFound(lookup, address));
                    });
                }
                // There may be a second answer over the other address family.
                Output::Announced(ticket, response) => {
                    if let Some(Pending::Announce(pending)) = self.network.tickets.get(&ticket) {
                        let pending = *pending;
                        self.on_announced(pending, response);
                    }
                }
                Output::Scraped(ticket, response) => {
                    self.network.tickets.remove(&ticket);
                    self.on_scraped(&response);
                }
            }
        }
        if self.network.udp_trackers.is_idle() {
            self.network.tickets.clear();
        }
    }

    // --- Web seeds

    fn fetch_from_webseed(&mut self, torrent: TorrentId, webseed: WebseedId, fetch: Fetch) {
        let budget = self.network.downloads.entry((torrent, webseed)).or_default().clone();
        let (web, sender) = (self.web(), self.network.sender());
        tokio::spawn(async move {
            let request = web::Request {
                range: Some(fetch.range.clone()),
                throttle: Some(budget),
                ..web::Request::new(fetch.url.as_str())
            };
            let response = web.fetch(request).await;
            let _ = sender.send(Internal::Fetched { torrent, webseed, fetch, response });
        });
        self.refill_budgets();
    }

    /// Records what web seeds have sent, and lets them send more.
    fn refill_budgets(&mut self) {
        let downloads: Vec<_> =
            self.network.downloads.iter().map(|(key, budget)| (*key, Arc::clone(budget))).collect();
        for ((torrent, webseed), budget) in downloads {
            let received = budget.received.swap(0, Ordering::Relaxed);
            let left = self.with_peers(torrent, |swarm, cx| {
                swarm.on_webseed_data(webseed, received, cx);
                let node = swarm.webseed_node(webseed)?;
                Some(cx.bandwidth.clamp(node, Direction::Down, UNLIMITED))
            });
            match left.flatten() {
                Some(left) => budget.refill(left),
                // The torrent was stopped. What is still on its way is ignored.
                None => {
                    budget.refill(UNLIMITED);
                    self.network.downloads.remove(&(torrent, webseed));
                }
            }
        }
    }

    // --- Main loop

    async fn wait(
        &mut self,
        commands: &mut mpsc::UnboundedReceiver<Command>,
        timers: &mut Timers,
    ) -> Wake {
        let dht_wake = self.network.dht.as_ref().map(Dht::next_wake);
        let address_wake = self.core.shared.addresses.next_wake();
        let Network { receiver, forwarding_events, listeners, udp, lpd, .. } = &mut self.network;
        let [v4, v6] = &*listeners;
        tokio::select! {
            command = commands.recv() => Wake::Command(command),
            event = self.peers.next_event() => Wake::Peers(event),
            Some(event) = receiver.recv() => Wake::Internal(event),
            Some(result) = self.disk_results.recv() => Wake::Disk(result),
            Some(event) = forwarding_events.recv() => Wake::Forwarding(event),
            stream = accept(v4.as_ref()) => Wake::Accepted(stream),
            stream = accept(v6.as_ref()) => Wake::Accepted(stream),
            () = udp.readable() => Wake::Udp,
            found = receive_locally(lpd.as_mut()) => Wake::LocalPeer(found),
            _ = timers.utp_check.tick() => Wake::UtpCheck,
            _ = timers.pulse.tick() => Wake::Pulse,
            _ = timers.second.tick() => Wake::Second,
            _ = timers.seed_limits.tick() => Wake::SeedLimits,
            _ = timers.local_announcement.tick() => Wake::LocalAnnouncement,
            _ = timers.save.tick() => Wake::Save,
            () = wait_until(dht_wake) => Wake::Dht,
            () = wait_until(address_wake) => Wake::Addresses,
        }
    }

    /// Works until a command ends it, or nobody can send commands any more.
    pub async fn run(mut self, mut commands: mpsc::UnboundedReceiver<Command>) {
        let mut timers = Timers::new();
        let timeout = loop {
            match self.wait(&mut commands, &mut timers).await {
                Wake::Command(Some(Command::Run(action))) => action(&mut self),
                Wake::Command(Some(Command::Close { timeout })) => break timeout,
                Wake::Command(None) => break Duration::ZERO,
                wake => self.handle(wake),
            }
            self.after_event();
        };
        self.close(timeout).await;
    }

    fn handle(&mut self, wake: Wake) {
        match wake {
            Wake::Command(_) => {}
            Wake::Peers(event) => self.peers.handle(event, &mut self.core),
            Wake::Internal(event) => self.on_internal(event),
            Wake::Disk(then) => {
                self.core.shared.disk.on_result();
                then(self);
            }
            Wake::Forwarding(event) => self.on_forwarding_event(event),
            Wake::Accepted(stream) => self.peers.add_incoming(stream, &mut self.core),
            Wake::Udp => self.receive_datagrams(),
            Wake::LocalPeer(found) => self.on_local_peer(&found),
            Wake::UtpCheck => self.peers.check_utp_timeouts(&mut self.core),
            Wake::Pulse => {
                self.peers.pulse(&mut self.core);
                self.refill_budgets();
                self.contact_trackers();
            }
            Wake::Second => {
                if self.core.shared.alt_speeds.check(unix_time()) {
                    self.on_alt_speeds_changed(false);
                }
                self.start_queued();
            }
            Wake::SeedLimits => self.check_seed_limits(),
            Wake::LocalAnnouncement => self.announce_to_local_peers(),
            Wake::Save => self.save(),
            Wake::Dht => self.poll_dht(),
            Wake::Addresses => self.check_addresses(),
        }
    }

    fn on_internal(&mut self, event: Internal) {
        match event {
            Internal::Verify { torrent, number, event } => {
                self.on_verify_event(torrent, number, event);
            }
            Internal::Announced(ticket, response) => self.on_announced(ticket, response),
            Internal::Scraped(response) => self.on_scraped(&response),
            Internal::TaskDone => self.network.pending_tasks -= 1,
            Internal::TrackerFound(lookup, address) => {
                self.network.udp_trackers.resolve(&lookup, address, unix_time());
            }
            Internal::PublicAddress(query, response) => {
                let addresses = &mut self.core.shared.addresses;
                let next =
                    addresses.receive(&query, response.status, &response.body, Instant::now());
                if let Some(query) = next {
                    self.query_address(query);
                }
            }
            Internal::Fetched { torrent, webseed, fetch, response } => {
                self.refill_budgets();
                self.with_peers(torrent, |swarm, cx| {
                    swarm.on_fetched(webseed, fetch.task, response.status, &response.body, cx);
                });
            }
            Internal::Continue(then) => then(self),
            Internal::DhtNodes(nodes) => {
                if let Some(dht) = &mut self.network.dht {
                    dht.add_bootstrap_nodes(nodes, Instant::now());
                }
            }
        }
    }

    fn receive_datagrams(&mut self) {
        /// Other work must get its turn even if data arrives all the time.
        const MAX_DATAGRAMS: usize = 256;
        let mut buffer = vec![0; MAX_DATAGRAM_LEN];
        for _ in 0..MAX_DATAGRAMS {
            let Some((len, from)) = self.network.udp.try_receive(&mut buffer) else {
                break;
            };
            let data = &buffer[..len];
            match udp::classify(data) {
                udp::Kind::Dht => {
                    if let Some(dht) = &mut self.network.dht {
                        dht.receive(data, from, Instant::now());
                    }
                }
                udp::Kind::Tracker => {
                    self.network.udp_trackers.receive(data, from, unix_time());
                }
                udp::Kind::Utp => {
                    self.peers.receive_utp(data, from, &mut self.core);
                }
            }
        }
        self.peers.send_utp_acks();
    }

    /// Does what results from any other work.
    fn after_event(&mut self) {
        self.process_described();
        while let Some((torrent, effect)) = self.peers.next_effect() {
            match effect {
                Effect::DhtNode(node) => {
                    if let Some(dht) = &mut self.network.dht {
                        dht.ping(node);
                    }
                }
                Effect::Fetch(webseed, fetch) => self.fetch_from_webseed(torrent, webseed, fetch),
                // The peer manager does these itself.
                Effect::Close(_) | Effect::Connect(_) => {}
            }
        }
        while let Some(found) = self.network.dht.as_mut().and_then(Dht::next_found_peers) {
            let torrent = self.find(&found.info_hash).and_then(|id| self.torrent(id));
            if let Some(torrent) = torrent.filter(|torrent| !torrent.is_private()) {
                self.add_peers(torrent.id(), &found.peers, PeerFrom::Dht);
            }
        }
        self.handle_udp_trackers();
        while let Some(datagram) = self.peers.next_utp_datagram() {
            self.network.udp.send(&datagram.data, datagram.to);
        }
        while let Some(datagram) = self.network.dht.as_mut().and_then(Dht::next_datagram) {
            self.network.udp.send(&datagram.data, datagram.to);
        }
    }

    // --- Closing

    /// Stops all torrents and tells the trackers, if they answer in time.
    async fn close(mut self, timeout: Duration) {
        log::info!("Transmission version {VERSION} shutting down");
        self.is_closing = true;
        let deadline = tokio::time::Instant::now() + timeout;
        self.network.listeners = [None, None];
        self.network.lpd = None;
        self.save_dht();
        self.network.dht = None;
        let forwarding = self.network.forwarding.take();
        let stop_forwarding = async {
            if let Some(forwarding) = forwarding {
                forwarding.stop().await;
            }
        };

        self.save_queue();
        // The most important farewells go first.
        let mut torrents: Vec<_> =
            self.torrents().map(|torrent| (torrent.downloaded.total(), torrent.id())).collect();
        torrents.sort_unstable_by(|a, b| b.cmp(a));
        for (_, id) in &torrents {
            self.stop_for_exit(*id);
        }
        self.finish_disk_work().await;
        for (_, id) in torrents {
            // The disk may have stored more since.
            self.save_resume_file(id);
            self.forget(id);
        }
        self.core.shared.announcer.begin_stopping();
        self.contact_trackers();
        self.after_event();
        self.core.shared.stats.save(unix_time());

        let say_farewell = async {
            let mut check = interval(Duration::from_millis(500));
            while self.network.pending_tasks > 0 || !self.network.udp_trackers.is_idle() {
                let Network { receiver, udp, .. } = &mut self.network;
                let wake = tokio::select! {
                    Some(event) = receiver.recv() => Wake::Internal(event),
                    () = udp.readable() => Wake::Udp,
                    _ = check.tick() => Wake::Pulse,
                };
                match wake {
                    Wake::Pulse => self.network.udp_trackers.check_timeouts(unix_time()),
                    wake => self.handle(wake),
                }
                self.after_event();
            }
        };
        let everything = async { tokio::join!(say_farewell, stop_forwarding) };
        let everything = pin!(everything);
        if timeout_at(deadline, everything).await.is_err() {
            log::debug!("Not all trackers have answered in time");
        }
    }

    fn stop_for_exit(&mut self, id: TorrentId) {
        if self.torrent(id).is_some_and(|torrent| torrent.is_running) {
            self.stop_now(id);
        } else {
            self.cancel_verify(id);
            self.save_resume_file(id);
        }
    }

    /// Waits until the disk has done everything, so that no data is lost.
    async fn finish_disk_work(&mut self) {
        while !self.core.shared.disk.is_idle() {
            let Some(then) = self.disk_results.recv().await else {
                return;
            };
            self.handle(Wake::Disk(then));
        }
    }
}

fn is_udp(url: &str) -> bool {
    url.starts_with("udp:")
}
