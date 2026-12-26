//! State of one connection.

use std::cmp::{max, min};
use std::collections::VecDeque;
use std::io::Read;

use tr_base::net::{AddressFamily, SocketAddress};

use crate::delay::{DelayHistory, is_before_u16, is_before_u32};
use crate::packet::{self, HEADER_LEN, Header, Kind, Packet};
use crate::{Datagram, Event, Failure, Options, SocketId};

/// Largest growth of the congestion window per round trip, in bytes.
const MAX_WINDOW_GROWTH: f64 = 3000.0;
const MIN_WINDOW: usize = 10;
/// After a loss, the window is not halved again for this long.
const WINDOW_DECAY_INTERVAL_MS: u64 = 100;

/// How far ahead of the expected packet a received one may be.
const REORDER_LIMIT: usize = 1024;
/// One slot is kept free for the packet that ends the stream.
const OUTGOING_LIMIT: usize = 1024 - 1;
const SELECTIVE_ACK_BITS: usize = 30;

const DUPLICATE_ACKS_BEFORE_RESEND: u16 = 3;
const RESENDS_PER_ACK: usize = 4;

const INITIAL_TIMEOUT_MS: u64 = 3000;
const MIN_TIMEOUT_MS: u64 = 1000;
const MAX_TIMEOUTS: u32 = 4;
const MAX_CONNECT_TIMEOUTS: u32 = 2;
const CLOSE_DELAY_MS: u64 = 60;

/// Based on the shortest timeouts seen in home routers.
const KEEP_ALIVE_INTERVAL_MS: u64 = 29_000;
const ZERO_WINDOW_PROBE_MS: u64 = 15_000;
const INITIAL_PEER_WINDOW: usize = 255 * PROBE_WINDOW;
const PROBE_WINDOW: usize = 1435;

const MTU_FLOOR: usize = 576;
/// Ethernet minus the headers of IPv4, UDP, GRE, PPPoE and MPPE, and a margin.
const MTU_IPV4: usize = 1500 - 20 - 8 - 24 - 8 - 2 - 36;
/// IPv6 may be tunnelled through Teredo.
const MTU_IPV6: usize = 1280 - 40 - 8;
const MTU_SEARCH_PRECISION: usize = 16;
const MTU_SEARCH_INTERVAL_MS: u64 = 30 * 60 * 1000;

/// Microseconds per 5 seconds. A peer whose clock runs slower than this is penalised, because
/// a slow clock hides delay and takes more than its share of the bandwidth.
const MAX_CLOCK_DRIFT: i64 = -200_000;
const DRIFT_SAMPLE_INTERVAL_MS: u64 = 5000;

/// A peer that ignores the receive window has its packets dropped beyond this many windows.
const READ_BUFFER_WINDOWS: usize = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    SynSent,
    SynReceived,
    Connected,
    /// Connected, and the last write did not fit.
    ConnectedFull,
    /// The peer has closed its side.
    GotFin,
    /// Closed on both sides. Waits a little before it is destroyed.
    DestroyDelay,
    FinSent,
    Reset,
    Destroyed,
}

/// What connections share with their context.
pub struct Shared {
    pub now_ms: u64,
    pub now_us: u64,
    pub datagrams: VecDeque<Datagram>,
    pub events: VecDeque<Event>,
    /// Connections that owe an acknowledgement. May contain some that no longer do.
    pub ack_queue: Vec<SocketId>,
}

/// A packet that was not acknowledged yet, and possibly not sent yet.
struct Outgoing {
    data: Vec<u8>,
    sent_at_us: u64,
    transmissions: u32,
    /// Considered lost, so it no longer counts as in flight.
    needs_resend: bool,
}

impl Outgoing {
    fn payload_len(&self) -> usize {
        self.data.len() - HEADER_LEN
    }

    fn is_in_flight(&self) -> bool {
        self.transmissions > 0 && !self.needs_resend
    }
}

#[derive(Clone, Copy)]
struct Probe {
    seq: u16,
    size: usize,
}

/// Binary search for the largest packet the path accepts. Sizes include the uTP header.
struct Mtu {
    ceiling: usize,
    floor: usize,
    current: usize,
    probe: Option<Probe>,
    search_again_at_ms: u64,
}

impl Mtu {
    fn new(limit: usize, now_ms: u64) -> Self {
        Self {
            ceiling: limit,
            floor: MTU_FLOOR,
            current: limit,
            probe: None,
            search_again_at_ms: now_ms + MTU_SEARCH_INTERVAL_MS,
        }
    }

    fn restart(&mut self, limit: usize, now_ms: u64) {
        self.ceiling = limit;
        self.floor = MTU_FLOOR;
        self.search_again_at_ms = now_ms + MTU_SEARCH_INTERVAL_MS;
    }

    fn probe_arrived(&mut self, probe: Probe, now_ms: u64) {
        self.floor = probe.size;
        self.ceiling = max(self.ceiling, self.floor);
        self.narrow(now_ms);
    }

    fn probe_lost(&mut self, probe: Probe, now_ms: u64) {
        self.ceiling = max(probe.size - 1, self.floor);
        self.narrow(now_ms);
    }

    fn narrow(&mut self, now_ms: u64) {
        self.probe = None;
        self.current = usize::midpoint(self.floor, self.ceiling);
        if self.ceiling - self.floor <= MTU_SEARCH_PRECISION {
            self.current = self.floor;
            self.ceiling = self.floor;
            self.search_again_at_ms = now_ms + MTU_SEARCH_INTERVAL_MS;
        }
    }
}

/// Estimates how fast the peer's clock drifts from ours.
struct ClockDrift {
    /// Delays are averaged relative to this one, which avoids problems with wrapping.
    reference: Option<u32>,
    average: i64,
    sum: i64,
    count: i64,
    next_average_at_ms: u64,
    /// Microseconds per 5 seconds.
    drift: i64,
}

impl ClockDrift {
    fn new(now_ms: u64) -> Self {
        Self {
            reference: None,
            average: 0,
            sum: 0,
            count: 0,
            next_average_at_ms: now_ms + DRIFT_SAMPLE_INTERVAL_MS,
            drift: 0,
        }
    }

    fn add(&mut self, delay: u32, now_ms: u64) {
        let reference = *self.reference.get_or_insert(delay);
        let up = delay.wrapping_sub(reference);
        let down = reference.wrapping_sub(delay);
        self.sum += if up < down { i64::from(up) } else { -i64::from(down) };
        self.count += 1;
        if now_ms <= self.next_average_at_ms {
            return;
        }

        let mut previous = self.average;
        self.average = self.sum / self.count;
        self.next_average_at_ms += DRIFT_SAMPLE_INTERVAL_MS;
        self.sum = 0;
        self.count = 0;

        // Only the slope matters. Keeping both averages around zero prevents wrapping.
        let low = min(previous, self.average);
        let high = max(previous, self.average);
        let adjust = if low > 0 {
            -low
        } else if high < 0 {
            -high
        } else {
            0
        };
        #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "wraps")]
        let wrapped = adjust as u32;
        self.reference = Some(reference.wrapping_sub(wrapped));
        self.average += adjust;
        previous += adjust;

        self.drift = (self.drift * 7 + self.average - previous) / 8;
    }

    /// Extra delay to assume for a peer with a slow clock, in microseconds.
    fn penalty(&self) -> i64 {
        if self.drift < MAX_CLOCK_DRIFT { (MAX_CLOCK_DRIFT - self.drift) / 7 } else { 0 }
    }
}

pub struct Socket {
    id: SocketId,
    peer: SocketAddress,
    receive_id: u16,
    send_id: u16,
    state: State,
    /// The owner has closed this connection and is not told about it any more.
    closed: bool,

    send_buffer_limit: usize,
    receive_buffer_limit: usize,
    target_delay_us: u32,

    /// Unacknowledged packets. The last one has sequence number `next_seq - 1`.
    ///
    /// The first entry is always present. Others are `None` once acknowledged selectively.
    outgoing: VecDeque<Option<Outgoing>>,
    next_seq: u16,
    /// Payload bytes in flight.
    in_flight: usize,

    /// Congestion window, in bytes.
    window: usize,
    slow_start: bool,
    slow_start_limit: usize,
    window_decayed_at_ms: u64,
    /// The window only grows if it was used up recently.
    window_filled_at_ms: u64,

    /// The peer's receive window, in bytes.
    peer_window: usize,
    probe_zero_window_at_ms: u64,

    round_trip_ms: Option<u64>,
    round_trip_variance_ms: u64,
    base_timeout_ms: u64,
    timeout_ms: u64,
    timeout_at_ms: Option<u64>,
    timeouts: u32,
    /// Set after a timeout, until the oldest packet was sent again once more.
    fast_timeout: bool,
    duplicate_acks: u16,
    /// Packets before this one are not resent early again.
    fast_resend_seq: u16,

    /// Last packet received in order.
    ack: u16,
    /// Packets after `ack`, starting with the missing `ack + 1`. The last entry is present.
    reordered: VecDeque<Option<Vec<u8>>>,
    fin_seq: Option<u16>,
    read_buffer: VecDeque<u8>,
    advertised_window: usize,
    ack_pending: bool,

    /// The delay to report to the peer.
    reply_delay: u32,
    our_delay: DelayHistory,
    their_delay: DelayHistory,
    drift: ClockDrift,
    sent_at_ms: u64,
    mtu: Mtu,
}

/// Payload acknowledged by one packet.
struct Acked {
    bytes: usize,
    round_trip_us: Option<u64>,
}

impl Acked {
    fn add(&mut self, packet: &Outgoing, now_us: u64) {
        // A packet cannot be acknowledged at the instant it was sent.
        const FALLBACK_US: u64 = 50_000;

        self.bytes += packet.payload_len();
        let elapsed = now_us.saturating_sub(packet.sent_at_us);
        let elapsed = if elapsed == 0 { FALLBACK_US } else { elapsed };
        self.round_trip_us = Some(self.round_trip_us.map_or(elapsed, |best| min(best, elapsed)));
    }
}

fn mtu_limit(peer: &SocketAddress) -> usize {
    match peer.family() {
        AddressFamily::V4 => MTU_IPV4,
        AddressFamily::V6 => MTU_IPV6,
    }
}

fn to_wire_window(bytes: usize) -> u32 {
    u32::try_from(bytes).unwrap_or(u32::MAX)
}

impl Socket {
    /// Opens a connection and sends the first packet.
    pub fn connect(
        id: SocketId,
        peer: SocketAddress,
        receive_id: u16,
        seq: u16,
        options: &Options,
        shared: &mut Shared,
    ) -> Self {
        let send_id = receive_id.wrapping_add(1);
        let mut socket =
            Self::new(id, peer, (receive_id, send_id), State::SynSent, options, shared.now_ms);
        socket.next_seq = seq;
        socket.fast_resend_seq = seq;
        socket.timeout_ms = INITIAL_TIMEOUT_MS;
        socket.timeout_at_ms = Some(shared.now_ms + INITIAL_TIMEOUT_MS);
        // Unlike later packets, the first one carries the ID on which we receive.
        socket.queue_packet(Kind::Syn, receive_id, &[]);
        socket.send_packet(0, shared);
        socket
    }

    /// Answers the first packet of a peer.
    pub fn accept(
        id: SocketId,
        peer: SocketAddress,
        header: &Header,
        seq: u16,
        options: &Options,
        shared: &mut Shared,
    ) -> Self {
        let send_id = header.connection_id;
        let ids = (send_id.wrapping_add(1), send_id);
        let mut socket = Self::new(id, peer, ids, State::SynReceived, options, shared.now_ms);
        socket.ack = header.seq;
        socket.next_seq = seq;
        socket.fast_resend_seq = seq;
        socket.send_ack(shared);
        socket
    }

    fn new(
        id: SocketId,
        peer: SocketAddress,
        (receive_id, send_id): (u16, u16),
        state: State,
        options: &Options,
        now_ms: u64,
    ) -> Self {
        let mtu = Mtu::new(mtu_limit(&peer), now_ms);
        Self {
            id,
            peer,
            receive_id,
            send_id,
            state,
            closed: false,
            send_buffer_limit: options.send_buffer,
            receive_buffer_limit: options.receive_buffer,
            target_delay_us: options.target_delay_us,
            outgoing: VecDeque::new(),
            next_seq: 1,
            in_flight: 0,
            window: mtu.current - HEADER_LEN,
            slow_start: true,
            slow_start_limit: options.send_buffer,
            window_decayed_at_ms: now_ms.saturating_sub(WINDOW_DECAY_INTERVAL_MS),
            window_filled_at_ms: 0,
            peer_window: INITIAL_PEER_WINDOW,
            probe_zero_window_at_ms: 0,
            round_trip_ms: None,
            round_trip_variance_ms: 0,
            base_timeout_ms: INITIAL_TIMEOUT_MS,
            timeout_ms: 0,
            timeout_at_ms: None,
            timeouts: 0,
            fast_timeout: false,
            duplicate_acks: 0,
            fast_resend_seq: 1,
            ack: 0,
            reordered: VecDeque::new(),
            fin_seq: None,
            read_buffer: VecDeque::new(),
            advertised_window: 0,
            ack_pending: false,
            reply_delay: 0,
            our_delay: DelayHistory::new(now_ms),
            their_delay: DelayHistory::new(now_ms),
            drift: ClockDrift::new(now_ms),
            sent_at_ms: now_ms,
            mtu,
        }
    }

    pub fn state(&self) -> State {
        self.state
    }

    pub fn peer(&self) -> SocketAddress {
        self.peer
    }

    pub fn receive_id(&self) -> u16 {
        self.receive_id
    }

    pub fn send_id(&self) -> u16 {
        self.send_id
    }

    pub fn readable(&self) -> usize {
        self.read_buffer.len()
    }

    #[cfg(test)]
    pub fn window(&self) -> usize {
        self.window
    }

    #[cfg(test)]
    pub fn mtu(&self) -> usize {
        self.mtu.current
    }

    fn report(&self, event: Event, shared: &mut Shared) {
        if !self.closed {
            shared.events.push_back(event);
        }
    }

    fn fail(&mut self, failure: Failure, shared: &mut Shared) {
        self.report(Event::Failed(self.id, failure), shared);
    }

    // --- Sending

    /// Payload bytes that fit in one packet.
    fn packet_size(&self) -> usize {
        self.mtu.current - HEADER_LEN
    }

    fn first_seq(&self) -> u16 {
        self.next_seq.wrapping_sub(self.outgoing_len())
    }

    fn outgoing_len(&self) -> u16 {
        u16::try_from(self.outgoing.len()).unwrap_or(u16::MAX)
    }

    fn outgoing_index(&self, seq: u16) -> usize {
        distance(seq, self.first_seq())
    }

    fn free_receive_window(&self) -> usize {
        self.receive_buffer_limit.saturating_sub(self.read_buffer.len())
    }

    fn header(&self, kind: Kind, connection_id: u16) -> Header {
        Header {
            kind,
            connection_id,
            timestamp: 0,
            reply_delay: 0,
            window: to_wire_window(self.advertised_window),
            seq: self.next_seq,
            ack: self.ack,
        }
    }

    fn transmit(&mut self, mut data: Vec<u8>, dont_fragment: bool, shared: &mut Shared) {
        #[expect(clippy::cast_possible_truncation, reason = "the protocol uses the low bits")]
        packet::stamp(&mut data, shared.now_us as u32, self.reply_delay);
        self.sent_at_ms = shared.now_ms;
        shared.datagrams.push_back(Datagram { to: self.peer, data, dont_fragment });
        // Every packet carries the current acknowledgement.
        self.ack_pending = false;
    }

    fn schedule_ack(&mut self, shared: &mut Shared) {
        if !self.ack_pending {
            self.ack_pending = true;
            shared.ack_queue.push(self.id);
        }
    }

    pub fn send_pending_ack(&mut self, shared: &mut Shared) {
        if self.ack_pending {
            self.send_ack(shared);
        }
    }

    fn send_ack(&mut self, shared: &mut Shared) {
        self.advertised_window = self.free_receive_window();
        let header = self.header(Kind::State, self.send_id);
        let is_closing = !matches!(
            self.state,
            State::SynSent | State::SynReceived | State::Connected | State::ConnectedFull
        );
        let data = if self.reordered.is_empty() || is_closing {
            header.to_bytes()
        } else {
            // The first entry is the missing packet, which the mask leaves out.
            let mask = self
                .reordered
                .iter()
                .skip(1)
                .take(SELECTIVE_ACK_BITS)
                .enumerate()
                .fold(0, |mask, (bit, packet)| mask | (u32::from(packet.is_some()) << bit));
            header.to_bytes_with_selective_ack(mask)
        };
        self.transmit(data, false, shared);
    }

    fn send_keep_alive(&mut self, shared: &mut Shared) {
        // An outdated acknowledgement makes the peer answer.
        self.ack = self.ack.wrapping_sub(1);
        self.send_ack(shared);
        self.ack = self.ack.wrapping_add(1);
    }

    fn queue_packet(&mut self, kind: Kind, connection_id: u16, payload: &[u8]) {
        self.advertised_window = self.free_receive_window();
        let mut data = self.header(kind, connection_id).to_bytes();
        data.extend_from_slice(payload);
        self.outgoing.push_back(Some(Outgoing {
            data,
            sent_at_us: 0,
            transmissions: 0,
            needs_resend: false,
        }));
        self.next_seq = self.next_seq.wrapping_add(1);
    }

    fn send_packet(&mut self, index: usize, shared: &mut Shared) {
        if shared.now_ms > self.mtu.search_again_at_ms {
            self.mtu.restart(mtu_limit(&self.peer), shared.now_ms);
        }
        let seq = self.first_seq().wrapping_add(u16::try_from(index).unwrap_or(u16::MAX));
        let Some(Some(packet)) = self.outgoing.get_mut(index) else {
            return;
        };
        if !packet.is_in_flight() {
            self.in_flight += packet.payload_len();
        }
        let size = packet.data.len();
        // The second copy may be fragmented, so its arrival would prove nothing.
        if packet.transmissions > 0
            && let Some(probe) = self.mtu.probe.take_if(|probe| probe.seq == seq)
        {
            self.mtu.probe_lost(probe, shared.now_ms);
        }
        let is_probe = self.mtu.probe.is_none()
            && packet.transmissions == 0
            && size > self.mtu.floor
            && size <= self.mtu.ceiling;
        if is_probe {
            self.mtu.probe = Some(Probe { seq, size });
        }
        packet.needs_resend = false;
        packet.transmissions += 1;
        packet.sent_at_us = shared.now_us;
        packet::set_ack(&mut packet.data, self.ack);
        let data = packet.data.clone();
        self.transmit(data, is_probe, shared);
    }

    /// Returns whether `bytes` more payload would exceed a window.
    fn is_full(&mut self, bytes: usize, now_ms: u64) -> bool {
        let bytes = min(bytes, self.packet_size());
        let limit = min(self.window, min(self.send_buffer_limit, self.peer_window));
        let full = self.outgoing.len() >= OUTGOING_LIMIT || self.in_flight + bytes > limit;
        if full {
            self.window_filled_at_ms = now_ms;
        }
        full
    }

    /// Sends queued packets that fit in the window.
    fn flush(&mut self, shared: &mut Shared) {
        let packet_size = self.packet_size();
        for index in 0..self.outgoing.len() {
            let Some(Some(packet)) = self.outgoing.get(index) else {
                continue;
            };
            if packet.is_in_flight() {
                continue;
            }
            let payload_len = packet.payload_len();
            if self.is_full(packet_size, shared.now_ms) {
                return;
            }
            // Nagle: a small last packet waits for more data while others are in flight.
            let is_last = index + 1 == self.outgoing.len();
            if !is_last || self.outgoing.len() == 1 || payload_len >= packet_size {
                self.send_packet(index, shared);
            }
        }
    }

    fn start_timer_if_idle(&mut self, now_ms: u64) {
        if self.outgoing.is_empty() {
            self.timeout_ms = self.base_timeout_ms;
            self.timeout_at_ms = Some(now_ms + self.timeout_ms);
        }
    }

    fn send_data(&mut self, mut payload: &[u8], shared: &mut Shared) {
        self.start_timer_if_idle(shared.now_ms);
        let packet_size = self.packet_size();
        if let Some(Some(last)) = self.outgoing.back_mut()
            && last.transmissions == 0
            && last.payload_len() < packet_size
        {
            let (head, tail) =
                payload.split_at(min(payload.len(), packet_size - last.payload_len()));
            last.data.extend_from_slice(head);
            payload = tail;
            self.advertised_window = self.free_receive_window();
            let window = to_wire_window(self.advertised_window);
            if let Some(Some(last)) = self.outgoing.back_mut() {
                packet::set_window(&mut last.data, window);
            }
        }
        if !payload.is_empty() {
            self.queue_packet(Kind::Data, self.send_id, payload);
        }
        self.flush(shared);
    }

    /// Returns how many bytes were accepted.
    pub fn write(&mut self, data: &[u8], shared: &mut Shared) -> usize {
        if self.state != State::Connected || self.closed {
            return 0;
        }
        let packet_size = self.packet_size();
        let mut rest = data;
        while !rest.is_empty() {
            let len = min(rest.len(), packet_size);
            if self.is_full(len, shared.now_ms) {
                break;
            }
            let (head, tail) = rest.split_at(len);
            self.send_data(head, shared);
            rest = tail;
        }
        // The event that ends this state is only reported when room for a full packet appears.
        if !rest.is_empty() && self.is_full(packet_size, shared.now_ms) {
            self.state = State::ConnectedFull;
        }
        data.len() - rest.len()
    }

    // --- Receiving

    pub fn read(&mut self, buffer: &mut [u8], shared: &mut Shared) -> usize {
        // Reading from memory cannot fail.
        let len = self.read_buffer.read(buffer).unwrap_or(0);
        if len > 0 {
            self.update_receive_window(shared);
        }
        len
    }

    /// Tells the peer about free space, but only when there is enough to matter.
    fn update_receive_window(&mut self, shared: &mut Shared) {
        if !matches!(self.state, State::Connected | State::ConnectedFull) {
            return;
        }
        let free = self.free_receive_window();
        let packet_size = self.packet_size();
        let reopened = self.advertised_window < packet_size && free >= packet_size;
        let grew = free.saturating_sub(self.advertised_window) >= self.receive_buffer_limit / 2;
        if reopened || grew {
            self.send_ack(shared);
        }
    }

    fn deliver(&mut self, data: &[u8], shared: &mut Shared) {
        if data.is_empty() || self.closed {
            return;
        }
        if self.read_buffer.is_empty() {
            self.report(Event::Readable(self.id), shared);
        }
        self.read_buffer.extend(data);
    }

    /// Handles a packet other than [`Kind::Reset`].
    pub fn receive(&mut self, packet: &Packet<'_>, shared: &mut Shared) {
        let header = &packet.header;

        // A packet that acknowledges something never sent, or long acknowledged, is forged.
        let last_sent = self.next_seq.wrapping_sub(1);
        let oldest_valid =
            last_sent.wrapping_sub(self.outgoing_len()).wrapping_sub(DUPLICATE_ACKS_BEFORE_RESEND);
        if is_before_u16(last_sent, header.ack) || is_before_u16(header.ack, oldest_valid) {
            return;
        }

        if self.state == State::SynSent {
            self.ack = header.seq.wrapping_sub(1);
        }

        // How many packets past the expected one this is.
        let ahead = usize::from(header.seq.wrapping_sub(self.ack).wrapping_sub(1));
        if ahead >= REORDER_LIMIT {
            let is_recent = ahead > usize::from(u16::MAX) - REORDER_LIMIT;
            if is_recent && header.kind != Kind::State {
                // The peer missed our acknowledgement.
                self.schedule_ack(shared);
            }
            return;
        }

        let newly_acked = header.ack.wrapping_sub(self.first_seq().wrapping_sub(1));
        // More than that is an old acknowledgement.
        let newly_acked =
            if newly_acked > self.outgoing_len() { 0 } else { usize::from(newly_acked) };

        self.count_duplicate_acks(header, shared.now_ms);
        let mut acked = self.measure_acked(newly_acked, shared);
        if let Some(mask) = packet.selective_ack {
            self.measure_selectively_acked(header.ack, mask, &mut acked, shared.now_us);
        }
        self.measure_delay(header, &acked, shared);
        self.handle_ack(header, newly_acked, shared);
        if let Some(mask) = packet.selective_ack {
            self.handle_selective_ack(header.ack, mask, shared);
        }
        self.report_if_writable(shared);

        let can_receive =
            matches!(self.state, State::Connected | State::ConnectedFull | State::FinSent);
        if header.kind != Kind::State && can_receive {
            if header.kind == Kind::Fin && self.fin_seq.is_none() {
                self.fin_seq = Some(header.seq);
            }
            self.receive_payload(header.seq, ahead, packet.payload, shared);
        }
    }

    fn count_duplicate_acks(&mut self, header: &Header, now_ms: u64) {
        if self.outgoing.is_empty() {
            return;
        }
        // Only pure acknowledgements count. Data may be sent for other reasons.
        if header.ack != self.first_seq().wrapping_sub(1) || header.kind != Kind::State {
            self.duplicate_acks = 0;
            return;
        }
        self.duplicate_acks = self.duplicate_acks.saturating_add(1);
        if self.duplicate_acks == DUPLICATE_ACKS_BEFORE_RESEND
            && let Some(probe) = self.mtu.probe.take()
            && header.ack == probe.seq.wrapping_sub(1)
        {
            self.mtu.probe_lost(probe, now_ms);
        }
    }

    /// Adds up packets that `handle_ack` will remove.
    fn measure_acked(&mut self, count: usize, shared: &Shared) -> Acked {
        let mut acked = Acked { bytes: 0, round_trip_us: None };
        let first_seq = self.first_seq();
        for (index, packet) in self.outgoing.iter().take(count).enumerate() {
            let Some(packet) = packet.as_ref().filter(|packet| packet.transmissions > 0) else {
                continue;
            };
            acked.add(packet, shared.now_us);
            if let Some(probe) = self.mtu.probe
                && distance(probe.seq, first_seq) == index
            {
                self.mtu.probe_arrived(probe, shared.now_ms);
            }
        }
        acked
    }

    /// Lists the packets a mask covers, newest first, and whether each one was received.
    ///
    /// The oldest packet is left out: a selective acknowledgement means that it is missing.
    fn covered_by(&self, ack: u16, mask: &[u8]) -> Vec<(usize, bool)> {
        let first_seq = self.first_seq();
        let len = self.outgoing.len();
        (0..mask.len() * 8)
            .rev()
            .map(|bit| (bit, mask[bit / 8] & (1 << (bit % 8)) != 0))
            .filter_map(|(bit, is_set)| {
                let seq = ack.wrapping_add(2).wrapping_add(u16::try_from(bit).ok()?);
                let index = distance(seq, first_seq);
                (index >= 1 && index < len).then_some((index, is_set))
            })
            .collect()
    }

    fn measure_selectively_acked(&self, ack: u16, mask: &[u8], acked: &mut Acked, now_us: u64) {
        for (index, is_set) in self.covered_by(ack, mask) {
            if let Some(Some(packet)) = self.outgoing.get(index)
                && is_set
                && packet.transmissions > 0
            {
                acked.add(packet, now_us);
            }
        }
    }

    fn measure_delay(&mut self, header: &Header, acked: &Acked, shared: &Shared) {
        #[expect(clippy::cast_possible_truncation, reason = "the protocol uses the low bits")]
        let now = shared.now_us as u32;
        self.reply_delay =
            if header.timestamp == 0 { 0 } else { now.wrapping_sub(header.timestamp) };
        if self.reply_delay != 0 {
            let before = self.their_delay.base();
            self.their_delay.add(self.reply_delay, shared.now_ms);
            // When the base goes down in one direction, one clock runs faster. The base of the
            // other direction then has to go up.
            const MAX_ADJUSTMENT_US: u32 = 10_000;
            if let (Some(before), Some(after)) = (before, self.their_delay.base())
                && is_before_u32(after, before)
                && before.wrapping_sub(after) <= MAX_ADJUSTMENT_US
            {
                self.our_delay.shift(before.wrapping_sub(after));
            }
        }

        // The peer reports zero, or this maximum, until it has measured something.
        const UNKNOWN_DELAY: u32 = i32::MAX as u32;
        let is_known = header.reply_delay != 0 && header.reply_delay != UNKNOWN_DELAY;
        if is_known {
            self.our_delay.add(header.reply_delay, shared.now_ms);
            self.drift.add(header.reply_delay, shared.now_ms);
        }
        let Some(round_trip_us) = acked.round_trip_us else {
            return;
        };
        // A one-way delay cannot exceed the round trip.
        let round_trip_us = u32::try_from(round_trip_us).unwrap_or(u32::MAX);
        if let excess @ 1.. = self.our_delay.queuing().saturating_sub(round_trip_us) {
            self.our_delay.shift(excess);
        }
        if is_known && acked.bytes > 0 {
            self.adjust_window(acked.bytes, round_trip_us, shared.now_ms);
        }
    }

    /// Congestion control: grows the window below the target delay and shrinks it above.
    #[expect(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "windows are far below 2^52 and are clamped"
    )]
    fn adjust_window(&mut self, acked_bytes: usize, round_trip_us: u32, now_ms: u64) {
        let target = f64::from(self.target_delay_us);
        let delay = min(self.our_delay.queuing(), round_trip_us);
        let delay = f64::from(delay) + self.drift.penalty() as f64;

        let window = self.window as f64;
        let acked = acked_bytes as f64;
        let window_factor = acked.min(window) / acked.max(window);
        let mut gain = MAX_WINDOW_GROWTH * window_factor * (target - delay) / target;

        // A transfer that is limited by something else must not build up a huge window.
        const RECENTLY_MS: u64 = 1000;
        if gain > 0.0 && now_ms.saturating_sub(self.window_filled_at_ms) > RECENTLY_MS {
            gain = 0.0;
        }
        let gradual = (window + gain).max(MIN_WINDOW as f64) as usize;

        if self.slow_start {
            let doubled = (window + window_factor * self.packet_size() as f64) as usize;
            if doubled > self.slow_start_limit {
                self.slow_start = false;
            } else if delay > target * 0.9 {
                self.slow_start = false;
                self.slow_start_limit = self.window;
            } else {
                self.window = max(doubled, gradual);
            }
        } else {
            self.window = gradual;
        }
        self.window = max(min(self.window, self.send_buffer_limit), MIN_WINDOW);
    }

    fn handle_ack(&mut self, header: &Header, newly_acked: usize, shared: &mut Shared) {
        self.peer_window = usize::try_from(header.window).unwrap_or(usize::MAX);
        if self.peer_window == 0 {
            self.probe_zero_window_at_ms = shared.now_ms + ZERO_WINDOW_PROBE_MS;
        }

        match (self.state, header.kind) {
            (State::SynReceived, Kind::Data) => self.state = State::Connected,
            (State::SynSent, Kind::State) => {
                self.state = State::Connected;
                self.report(Event::Connected(self.id), shared);
            }
            (State::FinSent, _) if self.outgoing.len() == newly_acked => {
                self.state = State::Destroyed;
            }
            _ => {}
        }

        let next_expected = header.ack.wrapping_add(1);
        if is_before_u16(self.fast_resend_seq, next_expected) {
            self.fast_resend_seq = next_expected;
        }

        for _ in 0..newly_acked {
            if !self.acknowledge(0, shared) {
                break;
            }
            self.outgoing.pop_front();
        }
        // The packets that follow may have been acknowledged selectively.
        while let Some(None) = self.outgoing.front() {
            self.outgoing.pop_front();
        }

        // A small packet that waited for others to arrive can leave now.
        if self.outgoing.len() == 1
            && let Some(Some(packet)) = self.outgoing.front()
            && packet.transmissions == 0
        {
            self.send_packet(0, shared);
        }

        if self.fast_timeout {
            if self.first_seq() == self.fast_resend_seq {
                if let Some(Some(packet)) = self.outgoing.front()
                    && packet.transmissions > 0
                {
                    self.fast_resend_seq = self.fast_resend_seq.wrapping_add(1);
                    self.send_packet(0, shared);
                }
            } else {
                // The packet that timed out was already sent again.
                self.fast_timeout = false;
            }
        }
    }

    /// Removes a packet from the queue. Returns false if it was never sent.
    fn acknowledge(&mut self, index: usize, shared: &Shared) -> bool {
        let Some(slot) = self.outgoing.get_mut(index) else {
            return false;
        };
        let Some(packet) = slot.take_if(|packet| packet.transmissions > 0) else {
            return slot.is_none();
        };
        // It is unknown which copy of a repeated packet arrived.
        if packet.transmissions == 1 {
            let sample = shared.now_us.saturating_sub(packet.sent_at_us) / 1000;
            let average = match self.round_trip_ms {
                None => {
                    self.round_trip_variance_ms = sample / 2;
                    sample
                }
                Some(average) => {
                    let deviation = average.abs_diff(sample);
                    let variance = self.round_trip_variance_ms;
                    self.round_trip_variance_ms = if deviation >= variance {
                        variance + (deviation - variance) / 4
                    } else {
                        variance - (variance - deviation) / 4
                    };
                    average - average / 8 + sample / 8
                }
            };
            self.round_trip_ms = Some(average);
            self.base_timeout_ms = max(average + self.round_trip_variance_ms * 4, MIN_TIMEOUT_MS);
        }
        self.timeout_ms = self.base_timeout_ms;
        self.timeout_at_ms = Some(shared.now_ms + self.timeout_ms);
        self.timeouts = 0;
        if packet.is_in_flight() {
            self.in_flight = self.in_flight.saturating_sub(packet.payload_len());
        }
        true
    }

    fn handle_selective_ack(&mut self, ack: u16, mask: &[u8], shared: &mut Shared) {
        if self.outgoing.is_empty() {
            return;
        }
        // Received packets seen so far. The more there are, the likelier it is that a missing
        // one before them was lost.
        let mut received: u16 = 0;
        let mut lost = Vec::new();
        for (index, is_set) in self.covered_by(ack, mask) {
            received += u16::from(is_set);
            if is_set {
                self.acknowledge(index, shared);
            } else if received >= DUPLICATE_ACKS_BEFORE_RESEND && self.may_resend(index) {
                lost.push(index);
            }
        }
        // The packet right after `ack` is missing by definition.
        let next = self.outgoing_index(ack.wrapping_add(1));
        if received >= DUPLICATE_ACKS_BEFORE_RESEND && self.may_resend(next) {
            lost.push(next);
        }

        for &index in lost.iter().rev().take(RESENDS_PER_ACK) {
            self.send_packet(index, shared);
            let seq = self.first_seq().wrapping_add(u16::try_from(index).unwrap_or(0));
            self.fast_resend_seq = seq.wrapping_add(1);
        }
        if !lost.is_empty() {
            self.halve_window(shared.now_ms);
        }
        self.duplicate_acks = received;
    }

    /// Returns whether a packet was sent, is not acknowledged and was not resent early before.
    fn may_resend(&self, index: usize) -> bool {
        let Some(Some(packet)) = self.outgoing.get(index) else {
            return false;
        };
        let seq = self.first_seq().wrapping_add(u16::try_from(index).unwrap_or(0));
        packet.transmissions > 0 && !is_before_u16(seq, self.fast_resend_seq)
    }

    fn halve_window(&mut self, now_ms: u64) {
        if now_ms.saturating_sub(self.window_decayed_at_ms) >= WINDOW_DECAY_INTERVAL_MS {
            self.window = max(self.window / 2, MIN_WINDOW);
            self.window_decayed_at_ms = now_ms;
            self.slow_start = false;
            self.slow_start_limit = self.window;
        }
    }

    fn report_if_writable(&mut self, shared: &mut Shared) {
        if self.state == State::ConnectedFull && !self.is_full(self.packet_size(), shared.now_ms) {
            self.state = State::Connected;
            self.report(Event::Writable(self.id), shared);
        }
    }

    fn receive_payload(&mut self, seq: u16, ahead: usize, payload: &[u8], shared: &mut Shared) {
        if self.read_buffer.len() > self.receive_buffer_limit * READ_BUFFER_WINDOWS {
            return;
        }
        if ahead > 0 {
            // Nothing can follow the end of the stream.
            if self.fin_seq.is_some_and(|fin| is_before_u16(fin, seq)) {
                return;
            }
            if self.reordered.len() <= ahead {
                self.reordered.resize_with(ahead + 1, || None);
            }
            let slot = &mut self.reordered[ahead];
            if slot.is_none() {
                *slot = Some(payload.to_vec());
                self.schedule_ack(shared);
            }
            return;
        }

        self.accept_payload(payload, shared);
        self.reordered.pop_front();
        while self.fin_seq != Some(self.ack)
            && let Some(Some(_)) = self.reordered.front()
            && let Some(Some(payload)) = self.reordered.pop_front()
        {
            self.accept_payload(&payload, shared);
        }

        if self.fin_seq == Some(self.ack) {
            // Packets beyond the end of the stream are ignored.
            self.reordered.clear();
            if self.state != State::FinSent {
                self.state = State::GotFin;
                self.timeout_at_ms = Some(shared.now_ms + CLOSE_DELAY_MS);
                self.report(Event::Eof(self.id), shared);
            }
            self.send_ack(shared);
        } else {
            self.schedule_ack(shared);
        }
    }

    fn accept_payload(&mut self, payload: &[u8], shared: &mut Shared) {
        self.ack = self.ack.wrapping_add(1);
        if self.state != State::FinSent {
            self.deliver(payload, shared);
        }
    }

    /// Repeats the answer to a connection request. The first one was lost.
    pub fn receive_repeated_syn(&mut self, header: &Header, shared: &mut Shared) {
        if self.state == State::SynReceived && header.seq == self.ack {
            self.send_ack(shared);
        }
    }

    pub fn receive_reset(&mut self, shared: &mut Shared) {
        let failure = if self.state == State::SynSent { Failure::Refused } else { Failure::Reset };
        self.state = if self.state == State::FinSent { State::Destroyed } else { State::Reset };
        self.fail(failure, shared);
    }

    // --- Timers and closing

    pub fn check_timeouts(&mut self, shared: &mut Shared) {
        match self.state {
            State::SynSent
            | State::SynReceived
            | State::Connected
            | State::ConnectedFull
            | State::FinSent => {
                self.flush(shared);
                if self.peer_window == 0 && shared.now_ms >= self.probe_zero_window_at_ms {
                    self.peer_window = PROBE_WINDOW;
                }
                if self.timeout_at_ms.is_some_and(|at| shared.now_ms >= at)
                    && !self.handle_timeout(shared)
                {
                    return;
                }
                self.report_if_writable(shared);
                if matches!(self.state, State::Connected | State::ConnectedFull)
                    && shared.now_ms.saturating_sub(self.sent_at_ms) >= KEEP_ALIVE_INTERVAL_MS
                {
                    self.send_keep_alive(shared);
                }
            }
            State::GotFin | State::DestroyDelay => {
                self.flush(shared);
                if self.timeout_at_ms.is_some_and(|at| shared.now_ms >= at) {
                    self.state = if self.state == State::DestroyDelay {
                        State::Destroyed
                    } else {
                        State::Reset
                    };
                    if !self.outgoing.is_empty() {
                        self.fail(Failure::Reset, shared);
                    }
                }
            }
            State::Reset | State::Destroyed => {}
        }
    }

    /// Handles missing acknowledgements. Returns false if the connection is given up.
    fn handle_timeout(&mut self, shared: &mut Shared) -> bool {
        // If only a probe is missing, it was too big. That says nothing about congestion.
        let mut only_probe_lost = false;
        if let Some(probe) = self.mtu.probe.take()
            && self.outgoing.len() == 1
            && probe.seq == self.first_seq()
        {
            self.mtu.probe_lost(probe, shared.now_ms);
            only_probe_lost = true;
        }

        let is_connecting = self.state == State::SynSent;
        if self.timeouts >= MAX_TIMEOUTS || (is_connecting && self.timeouts >= MAX_CONNECT_TIMEOUTS)
        {
            self.state = if self.state == State::FinSent { State::Destroyed } else { State::Reset };
            self.fail(Failure::TimedOut, shared);
            return false;
        }

        if !only_probe_lost {
            self.timeout_ms = self.timeout_ms.saturating_mul(2);
            self.duplicate_acks = 0;
            let packet_size = self.packet_size();
            if self.outgoing.is_empty() && self.window > packet_size {
                // Idle connections lose their window slowly.
                self.window = max(self.window * 2 / 3, packet_size);
            } else {
                self.window = packet_size;
                self.slow_start = true;
            }
        }
        self.timeout_at_ms = Some(shared.now_ms.saturating_add(self.timeout_ms));

        for packet in self.outgoing.iter_mut().flatten() {
            if packet.is_in_flight() {
                packet.needs_resend = true;
                self.in_flight = self.in_flight.saturating_sub(packet.payload_len());
            }
        }
        if !self.outgoing.is_empty() {
            self.timeouts += 1;
            self.fast_timeout = true;
            self.send_packet(0, shared);
        }
        true
    }

    /// Closes the connection. Data that was already accepted is still delivered.
    pub fn close(&mut self, shared: &mut Shared) {
        if self.closed {
            return;
        }
        self.closed = true;
        self.read_buffer = VecDeque::new();
        self.state = match self.state {
            State::Connected | State::ConnectedFull => {
                self.start_timer_if_idle(shared.now_ms);
                self.queue_packet(Kind::Fin, self.send_id, &[]);
                self.state = State::FinSent;
                self.flush(shared);
                return;
            }
            State::SynSent => {
                self.timeout_at_ms = Some(shared.now_ms + CLOSE_DELAY_MS);
                State::DestroyDelay
            }
            State::GotFin => State::DestroyDelay,
            _ => State::Destroyed,
        };
    }

    #[cfg(debug_assertions)]
    pub fn check_invariants(&self) {
        assert!(!matches!(self.outgoing.front(), Some(None)));
        assert!(!matches!(self.reordered.front(), Some(Some(_))));
        assert!(!matches!(self.reordered.back(), Some(None)));
        let in_flight: usize = self
            .outgoing
            .iter()
            .flatten()
            .filter(|packet| packet.is_in_flight())
            .map(Outgoing::payload_len)
            .sum();
        assert_eq!(in_flight, self.in_flight);
        assert!(self.mtu.floor <= self.mtu.ceiling);
    }
}

/// How many packets `seq` comes after `first_seq`.
fn distance(seq: u16, first_seq: u16) -> usize {
    usize::from(seq.wrapping_sub(first_seq))
}
