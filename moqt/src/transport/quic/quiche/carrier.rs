//! Packets and time of one connection of `quiche`.

use std::collections::VecDeque;
use std::fmt;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use quiche::RecvInfo;

use super::config::MAX_PACKET;
use super::endpoint::{Packet, Route};
use super::streams::Sent;
use crate::udp::Transmit;
use crate::{AsyncTimer, AsyncUdpSocket, Runtime, TransportError, UdpPoller};

/// Packets that go to the socket at once, if it can do that.
const MAX_SEGMENTS: usize = 10;

/// After so many packets have come, it is time to answer.
const MAX_RECEIVED: usize = 64;

/// Timers are not more exact than that, so a packet may leave this much too early.
const EARLY: Duration = Duration::from_millis(1);

/// After so much silence, we ask the peer for a sign of life. `quiche` does not do that. It
/// is less if the peer gives up earlier.
const KEEP_ALIVE: Duration = Duration::from_secs(10);

/// Of MOQT.
const NO_ERROR: u64 = 0;

/// A connection of `quiche` with what it lacks: its packets and its time.
pub(super) struct Carrier {
    pub(super) quiche: quiche::Connection,
    /// Why `quiche` or the socket gave up.
    pub(super) error: Option<TransportError>,
    runtime: Arc<dyn Runtime>,
    route: Route,
    socket: Arc<dyn AsyncUdpSocket>,
    poller: Pin<Box<dyn UdpPoller>>,
    /// For `quiche` it is always the same, also if the socket has several.
    local_addr: SocketAddr,
    /// The address that the peer sends to.
    local_ip: Option<IpAddr>,
    received: VecDeque<Packet>,
    outbox: Outbox,
    /// Since the last `take_sent`.
    sent: Sent,
    /// The packet that says that we have closed the connection. `quiche` sends it only once.
    goodbye: Option<(SocketAddr, Vec<u8>)>,
    timer: Option<Pin<Box<dyn AsyncTimer>>>,
    timer_deadline: Option<Instant>,
    keep_alive_at: Option<Instant>,
}

impl fmt::Debug for Carrier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Carrier")
            .field("trace_id", &self.quiche.trace_id())
            .field("stats", &self.quiche.stats())
            .finish_non_exhaustive()
    }
}

/// Packets that the socket has not taken yet, one after the other in `buffer`.
#[derive(Debug, Default)]
struct Outbox {
    buffer: Vec<u8>,
    begin: usize,
    packets: VecDeque<OutgoingPacket>,
}

#[derive(Debug)]
struct OutgoingPacket {
    length: usize,
    to: SocketAddr,
    /// Not before, so that the packets do not all come at once.
    at: Instant,
}

impl Outbox {
    /// How many packets and bytes can go together: of the same size, except for the last
    /// one.
    fn batch(&self, max_segments: usize) -> (usize, usize) {
        let Some(first) = self.packets.front() else {
            return (0, 0);
        };
        let (mut count, mut bytes) = (0, 0);
        for packet in self.packets.iter().take(max_segments) {
            if packet.to != first.to || packet.length > first.length {
                break;
            }
            count += 1;
            bytes += packet.length;
            if packet.length < first.length {
                break;
            }
        }
        (count, bytes)
    }

    fn remove(&mut self, count: usize, bytes: usize) {
        self.packets.drain(..count);
        self.begin += bytes;
        if self.packets.is_empty() {
            self.begin = 0;
        }
    }
}

impl Carrier {
    pub(super) fn new(
        runtime: Arc<dyn Runtime>,
        quiche: quiche::Connection,
        route: Route,
        socket: Arc<dyn AsyncUdpSocket>,
        local_addr: SocketAddr,
    ) -> Self {
        Self {
            quiche,
            error: None,
            runtime,
            route,
            poller: socket.clone().create_io_poller(),
            socket,
            local_addr,
            local_ip: None,
            received: VecDeque::new(),
            outbox: Outbox::default(),
            sent: Sent::default(),
            goodbye: None,
            timer: None,
            timer_deadline: None,
            keep_alive_at: None,
        }
    }

    pub(super) fn keep_alive(&mut self) {
        let params = self.quiche.peer_transport_params();
        let idle_timeout = params.map_or(0, |params| params.max_idle_timeout);
        let interval = match idle_timeout {
            0 => KEEP_ALIVE, // The peer never gives up.
            millis => KEEP_ALIVE.min(Duration::from_millis(millis) / 3),
        };
        self.keep_alive_at = Some(self.runtime.now() + interval);
    }

    /// Takes packets, and looks at the clock. `false`: nothing has happened, and the task
    /// will be woken when something does.
    pub(super) fn poll(&mut self, cx: &mut Context<'_>) -> bool {
        self.receive(cx) | self.poll_timer(cx)
    }

    // --- Receiving

    pub(super) fn receive(&mut self, cx: &mut Context<'_>) -> bool {
        if self.received.is_empty() {
            match self.route.inbox().poll(cx) {
                Poll::Pending => return false,
                Poll::Ready(Ok(packets)) => self.received = packets,
                Poll::Ready(Err(error)) => {
                    let is_new = self.error.is_none();
                    self.error.get_or_insert(error);
                    return is_new;
                }
            }
        }
        let count = self.received.len().min(MAX_RECEIVED);
        for mut packet in self.received.drain(..count) {
            self.local_ip = packet.local_ip.or(self.local_ip);
            let info = RecvInfo {
                from: packet.from,
                to: self.local_addr,
            };
            if let Err(error) = self.quiche.recv(&mut packet.data, info) {
                log::debug!("{}: a bad packet: {error}", self.quiche.trace_id());
                // Without a `local_error`, it goes on.
                if self.quiche.local_error().is_some() {
                    self.error.get_or_insert_with(|| TransportError::new(error));
                }
            }
        }
        // Nobody needs them, and they would pile up.
        while self.quiche.path_event_next().is_some() {}
        while self.quiche.retired_scid_next().is_some() {}
        if self.keep_alive_at.is_some() {
            self.keep_alive();
        }
        if let Some((to, packet)) = self.goodbye.take() {
            // The peer still sends, so it may not have got it.
            self.send_again(to, &packet);
            self.goodbye = Some((to, packet));
        }
        true
    }

    fn send_again(&self, to: SocketAddr, packet: &[u8]) {
        let result = self.socket.try_send(&Transmit {
            destination: to,
            ecn: None,
            contents: packet,
            segment_size: None,
            src_ip: self.local_ip,
        });
        if let Err(error) = result {
            log::debug!("a packet was not sent: {error}");
        }
    }

    // --- Sending

    /// `true`: everything has left. `false`: the task will be woken when it can go on.
    pub(super) fn send(&mut self, cx: &mut Context<'_>) -> bool {
        let max_segments = self.socket.max_transmit_segments().clamp(1, MAX_SEGMENTS);
        loop {
            if self.outbox.packets.is_empty() {
                self.fill(max_segments);
            }
            let Some(first) = self.outbox.packets.front() else {
                return true;
            };
            if first.at > self.runtime.now() + EARLY {
                return false; // See `poll_timer`.
            }
            let (to, size) = (first.to, first.length);
            let (count, bytes) = self.outbox.batch(max_segments);
            let result = match self.poller.as_mut().poll_writable(cx) {
                Poll::Pending => return false,
                Poll::Ready(Err(error)) => Err(error),
                Poll::Ready(Ok(())) => {
                    let begin = self.outbox.begin;
                    self.socket.try_send(&Transmit {
                        destination: to,
                        ecn: None,
                        contents: &self.outbox.buffer[begin..begin + bytes],
                        segment_size: (count > 1).then_some(size),
                        src_ip: self.local_ip,
                    })
                }
            };
            match result {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => continue,
                // It is as if the network had lost it.
                Err(error) => log::debug!("a packet was not sent: {error}"),
                Ok(()) => {}
            }
            self.outbox.remove(count, bytes);
        }
    }

    pub(super) fn take_sent(&mut self) -> Sent {
        std::mem::take(&mut self.sent)
    }

    fn fill(&mut self, max_segments: usize) {
        let now = self.runtime.now();
        self.outbox.buffer.resize(max_segments * MAX_PACKET, 0);
        let mut begin = 0;
        for _ in 0..max_segments {
            let room = &mut self.outbox.buffer[begin..begin + MAX_PACKET];
            let is_closing = self.quiche.local_error().is_some();
            match self.quiche.send(room) {
                Ok((length, info)) => {
                    if is_closing {
                        self.goodbye = Some((info.to, room[..length].to_vec()));
                    }
                    self.outbox.packets.push_back(OutgoingPacket {
                        length,
                        to: info.to,
                        at: info.at,
                    });
                    begin += length;
                    self.sent.packets += 1;
                    self.sent.bytes += length;
                    if info.at > now + EARLY {
                        break;
                    }
                }
                Err(quiche::Error::Done) => break,
                Err(error) => {
                    log::debug!("{}: no packet: {error}", self.quiche.trace_id());
                    self.error.get_or_insert_with(|| TransportError::new(error));
                    let _ = self.quiche.close(false, 1, b""); // INTERNAL_ERROR
                    break;
                }
            }
        }
    }

    // --- Time

    /// Returns whether the time of something has come.
    pub(super) fn poll_timer(&mut self, cx: &mut Context<'_>) -> bool {
        let now = self.runtime.now();
        let next_packet = self.outbox.packets.front().map(|packet| packet.at);
        // If it is due, only the socket can hold it up.
        let next_packet = next_packet.filter(|at| *at > now + EARLY);
        let deadlines = [
            self.quiche.timeout_instant(),
            self.keep_alive_at,
            next_packet,
        ];
        let Some(deadline) = deadlines.into_iter().flatten().min() else {
            self.timer_deadline = None;
            return false;
        };
        if deadline > now {
            let timer = self
                .timer
                .get_or_insert_with(|| self.runtime.new_timer(deadline));
            if self.timer_deadline != Some(deadline) {
                timer.as_mut().reset(deadline);
                self.timer_deadline = Some(deadline);
            }
            if timer.as_mut().poll(cx).is_pending() {
                return false;
            }
        }
        self.timer_deadline = None;
        let now = now.max(deadline);
        if self.quiche.timeout_instant().is_some_and(|at| at <= now) {
            self.quiche.on_timeout();
        }
        if self.keep_alive_at.is_some_and(|at| at <= now) {
            self.keep_alive();
            if let Err(error) = self.quiche.send_ack_eliciting() {
                log::debug!("{}: no sign of life: {error}", self.quiche.trace_id());
            }
        }
        true
    }
}

/// A connection that nobody has any more. It tells the peer, and waits until no more packets
/// can come.
pub(super) struct Farewell(pub(super) Box<Carrier>);

impl Future for Farewell {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let carrier = &mut self.0;
        carrier.keep_alive_at = None;
        loop {
            let has_worked = carrier.poll(cx);
            let has_sent = carrier.send(cx);
            // A client understands us only after our part of the handshake. It has said
            // something: with that we got to know it.
            let can_close = !carrier.quiche.is_server() || carrier.quiche.is_established();
            // `Err`: it has ended already.
            if (can_close || has_sent) && carrier.quiche.close(true, NO_ERROR, b"").is_ok() {
                continue;
            }
            // If the socket has failed, nothing can come.
            if carrier.quiche.is_closed() || carrier.route.inbox().has_failed() {
                return Poll::Ready(());
            }
            // After our goodbye it is over much sooner than the timer knows.
            if !has_worked && !carrier.poll_timer(cx) {
                return Poll::Pending;
            }
        }
    }
}
