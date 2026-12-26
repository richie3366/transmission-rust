use std::collections::{BTreeMap, HashMap, VecDeque};
use std::time::Instant;

use tr_base::net::SocketAddress;

use crate::packet::{self, Header, Kind};
use crate::socket::{Shared, Socket, State};
use crate::{Datagram, Event, SocketId};

const TIMEOUT_CHECK_INTERVAL_MS: u64 = 500;
const MAX_SOCKETS: usize = 3000;

/// How long a reset is remembered, so that it is not sent for every packet of a dead connection.
const RESET_MEMORY_MS: u64 = 10_000;
const RESET_MEMORY_LIMIT: usize = 1000;

/// Settings for new connections.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Options {
    /// Largest number of bytes in flight.
    pub send_buffer: usize,
    /// Largest number of received bytes waiting to be read.
    pub receive_buffer: usize,
    /// Queuing delay the congestion control aims for, in microseconds.
    pub target_delay_us: u32,
}

impl Default for Options {
    fn default() -> Self {
        Self { send_buffer: 1024 * 1024, receive_buffer: 1024 * 1024, target_delay_us: 100_000 }
    }
}

struct SentReset {
    to: SocketAddress,
    connection_id: u16,
    ack: u16,
    at_ms: u64,
}

/// All uTP connections that share a UDP port.
///
/// Every method takes the current time. It must not go backwards.
pub struct Context {
    options: Options,
    random: Box<dyn FnMut() -> u16 + Send>,
    started_at: Instant,
    /// Added to all times, so that packets do not reveal when the program started.
    clock_offset_us: u64,
    sockets: BTreeMap<SocketId, Socket>,
    by_address: HashMap<(SocketAddress, u16), SocketId>,
    next_id: u64,
    resets: Vec<SentReset>,
    checked_at_ms: u64,
    shared: Shared,
}

impl Context {
    #[must_use]
    pub fn new(options: Options, now: Instant) -> Self {
        Self::with_random(options, now, || u16::from_ne_bytes(tr_crypto::random::bytes()))
    }

    /// Like [`Self::new`], with a source of random numbers that tests can repeat.
    #[must_use]
    pub fn with_random(
        options: Options,
        now: Instant,
        mut random: impl FnMut() -> u16 + Send + 'static,
    ) -> Self {
        const HOUR_US: u64 = 3_600_000_000;
        let clock_offset_us = HOUR_US + (u64::from(random()) << 16) + u64::from(random());
        Self {
            options,
            random: Box::new(random),
            started_at: now,
            clock_offset_us,
            sockets: BTreeMap::new(),
            by_address: HashMap::new(),
            next_id: 0,
            resets: Vec::new(),
            checked_at_ms: 0,
            shared: Shared {
                now_ms: 0,
                now_us: 0,
                datagrams: VecDeque::new(),
                events: VecDeque::new(),
                ack_queue: Vec::new(),
            },
        }
    }

    /// Affects connections opened from now on.
    pub fn set_options(&mut self, options: Options) {
        self.options = options;
    }

    fn set_time(&mut self, now: Instant) {
        let elapsed = now.saturating_duration_since(self.started_at).as_micros();
        self.shared.now_us =
            u64::try_from(elapsed).unwrap_or(u64::MAX).saturating_add(self.clock_offset_us);
        self.shared.now_ms = self.shared.now_us / 1000;
    }

    fn new_id(&mut self) -> SocketId {
        self.next_id += 1;
        SocketId(self.next_id)
    }

    fn insert(&mut self, id: SocketId, socket: Socket) {
        self.by_address.insert((socket.peer(), socket.receive_id()), id);
        self.sockets.insert(id, socket);
    }

    /// The number of connections, including closed ones that still have data to deliver.
    #[must_use]
    pub fn len(&self) -> usize {
        self.sockets.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.sockets.is_empty()
    }

    /// Starts to open a connection. The result is reported as an [`Event`].
    pub fn connect(&mut self, to: SocketAddress, now: Instant) -> SocketId {
        self.set_time(now);
        let id = self.new_id();
        let mut receive_id = (self.random)();
        // Terminates, as one address cannot have 65536 connections: `MAX_SOCKETS` is lower and
        // the session opens fewer.
        while self.by_address.contains_key(&(to, receive_id)) {
            receive_id = receive_id.wrapping_add(1);
        }
        let seq = (self.random)();
        let socket = Socket::connect(id, to, receive_id, seq, &self.options, &mut self.shared);
        self.insert(id, socket);
        id
    }

    /// Handles a datagram. Returns false if it is not a valid uTP packet.
    pub fn receive(&mut self, data: &[u8], from: SocketAddress, now: Instant) -> bool {
        self.set_time(now);
        let Some(packet) = packet::parse(data) else {
            return false;
        };
        let header = &packet.header;
        let id = header.connection_id;
        match header.kind {
            Kind::Reset => {
                if let Some(socket) =
                    self.find_either_way(from, id).and_then(|id| self.sockets.get_mut(&id))
                {
                    socket.receive_reset(&mut self.shared);
                }
            }
            Kind::Syn => self.receive_syn(header, from),
            Kind::Data | Kind::Fin | Kind::State => {
                if let Some(socket) =
                    self.by_address.get(&(from, id)).and_then(|id| self.sockets.get_mut(id))
                {
                    socket.receive(&packet, &mut self.shared);
                    #[cfg(debug_assertions)]
                    socket.check_invariants();
                } else {
                    self.send_reset(header, from);
                }
            }
        }
        true
    }

    /// Finds a connection by the ID for either direction. A reset may carry both.
    fn find_either_way(&self, from: SocketAddress, id: u16) -> Option<SocketId> {
        [id, id.wrapping_add(1), id.wrapping_sub(1)].into_iter().find_map(|receive_id| {
            let socket_id = self.by_address.get(&(from, receive_id))?;
            let socket = self.sockets.get(socket_id)?;
            (receive_id == id || socket.send_id() == id).then_some(*socket_id)
        })
    }

    fn receive_syn(&mut self, header: &Header, from: SocketAddress) {
        let receive_id = header.connection_id.wrapping_add(1);
        if let Some(id) = self.by_address.get(&(from, receive_id)) {
            if let Some(socket) = self.sockets.get_mut(id) {
                socket.receive_repeated_syn(header, &mut self.shared);
            }
            return;
        }
        if self.sockets.len() >= MAX_SOCKETS {
            return;
        }
        let id = self.new_id();
        let seq = (self.random)();
        let socket = Socket::accept(id, from, header, seq, &self.options, &mut self.shared);
        self.insert(id, socket);
        self.shared.events.push_back(Event::Accepted { id, from });
    }

    fn send_reset(&mut self, header: &Header, to: SocketAddress) {
        let known = self.resets.iter_mut().find(|sent| {
            sent.connection_id == header.connection_id && sent.to == to && sent.ack == header.seq
        });
        if let Some(sent) = known {
            sent.at_ms = self.shared.now_ms;
            return;
        }
        if self.resets.len() >= RESET_MEMORY_LIMIT {
            return;
        }
        self.resets.push(SentReset {
            to,
            connection_id: header.connection_id,
            ack: header.seq,
            at_ms: self.shared.now_ms,
        });
        let reset = Header {
            kind: Kind::Reset,
            connection_id: header.connection_id,
            timestamp: 0,
            reply_delay: 0,
            window: 0,
            seq: (self.random)(),
            ack: header.seq,
        };
        let data = reset.to_bytes();
        self.shared.datagrams.push_back(Datagram { to, data, dont_fragment: false });
    }

    /// Acknowledges what was received. Call this when the UDP socket has nothing more to read,
    /// so that one packet acknowledges several.
    pub fn send_pending_acks(&mut self, now: Instant) {
        self.set_time(now);
        for id in std::mem::take(&mut self.shared.ack_queue) {
            if let Some(socket) = self.sockets.get_mut(&id) {
                socket.send_pending_ack(&mut self.shared);
            }
        }
    }

    /// Resends lost packets and removes finished connections. Calls that come sooner than 500 ms
    /// after the last one do nothing.
    pub fn check_timeouts(&mut self, now: Instant) {
        self.set_time(now);
        let now_ms = self.shared.now_ms;
        if now_ms.saturating_sub(self.checked_at_ms) < TIMEOUT_CHECK_INTERVAL_MS {
            return;
        }
        self.checked_at_ms = now_ms;
        self.resets.retain(|sent| now_ms.saturating_sub(sent.at_ms) < RESET_MEMORY_MS);
        let shared = &mut self.shared;
        let by_address = &mut self.by_address;
        self.sockets.retain(|_, socket| {
            socket.check_timeouts(shared);
            #[cfg(debug_assertions)]
            socket.check_invariants();
            let keep = socket.state() != State::Destroyed;
            if !keep {
                by_address.remove(&(socket.peer(), socket.receive_id()));
            }
            keep
        });
    }

    /// The next datagram to send.
    pub fn next_datagram(&mut self) -> Option<Datagram> {
        self.shared.datagrams.pop_front()
    }

    pub fn next_event(&mut self) -> Option<Event> {
        self.shared.events.pop_front()
    }

    /// Queues data. Returns how many bytes were accepted, which is zero while not connected.
    ///
    /// If that is less than `data`, [`Event::Writable`] tells when to try again.
    pub fn write(&mut self, id: SocketId, data: &[u8], now: Instant) -> usize {
        self.set_time(now);
        self.sockets.get_mut(&id).map_or(0, |socket| socket.write(data, &mut self.shared))
    }

    /// Takes received data. Returns the number of bytes, zero if there are none.
    pub fn read(&mut self, id: SocketId, buffer: &mut [u8], now: Instant) -> usize {
        self.set_time(now);
        self.sockets.get_mut(&id).map_or(0, |socket| socket.read(buffer, &mut self.shared))
    }

    /// The number of received bytes that wait to be read.
    #[must_use]
    pub fn readable(&self, id: SocketId) -> usize {
        self.sockets.get(&id).map_or(0, Socket::readable)
    }

    /// Closes a connection. There are no more events for it. Accepted data is still delivered.
    pub fn close(&mut self, id: SocketId, now: Instant) {
        self.set_time(now);
        if let Some(socket) = self.sockets.get_mut(&id) {
            socket.close(&mut self.shared);
        }
        self.shared.events.retain(|event| event.id() != id);
    }

    #[cfg(test)]
    pub(crate) fn socket(&self, id: SocketId) -> Option<&Socket> {
        self.sockets.get(&id)
    }

    #[cfg(test)]
    pub(crate) fn socket_ids(&self) -> Vec<SocketId> {
        self.sockets.keys().copied().collect()
    }
}
