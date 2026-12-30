//! A link between two hosts, in simulated time.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use moqt::proto::Timed;
use moqt::udp::EcnCodepoint;

#[derive(Debug, Clone)]
pub struct Packet {
    /// Who has sent it.
    pub from: SocketAddr,
    pub ecn: Option<EcnCodepoint>,
    pub contents: Vec<u8>,
}

/// Small and always the same, unlike the generators of a library.
#[derive(Debug, Clone)]
pub struct Rng(pub u64);

impl Rng {
    pub fn next(&mut self) -> u64 {
        // SplitMix64.
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// 32 bytes, for the seed of an endpoint.
    pub fn seed(&mut self) -> [u8; 32] {
        let mut seed = [0; 32];
        for part in seed.chunks_mut(8) {
            part.copy_from_slice(&self.next().to_le_bytes());
        }
        seed
    }
}

/// One direction of a link: a queue in front of a wire.
#[derive(Debug, Clone, Copy)]
pub struct Link {
    pub bits_per_second: u64,
    /// One way.
    pub delay: Duration,
    /// Bytes that can wait. What comes when it is full is lost.
    pub queue: usize,
    /// Of 1000 packets, this many get lost on the wire.
    pub lost_per_mille: u64,
    /// ECN: the queue marks packets when it is a quarter full. In slow start the
    /// sender needs the rest until it knows.
    pub marks: bool,
}

impl Default for Link {
    fn default() -> Self {
        Self {
            bits_per_second: 10_000_000,
            delay: Duration::from_millis(20),
            queue: 64 << 10,
            lost_per_mille: 0,
            marks: false,
        }
    }
}

#[derive(Debug)]
pub struct Pipe {
    pub link: Link,
    rng: Rng,
    /// When the wire has sent all that waits.
    free_at: Instant,
    /// With the time when each arrives. They stay in order.
    under_way: VecDeque<Timed<Packet>>,
    pub lost: u64,
    pub marked: u64,
    pub delivered_bytes: u64,
}

impl Pipe {
    pub fn new(now: Instant, link: Link, rng: Rng) -> Self {
        Self {
            link,
            rng,
            free_at: now,
            under_way: VecDeque::new(),
            lost: 0,
            marked: 0,
            delivered_bytes: 0,
        }
    }

    pub fn send(&mut self, now: Instant, mut packet: Packet) {
        let time_of = |bytes: usize| {
            let nanos = bytes as u64 * 8 * 1_000_000_000 / self.link.bits_per_second;
            Duration::from_nanos(nanos)
        };
        let waiting = self.free_at.saturating_duration_since(now);
        // With headers of IP and UDP.
        let size = packet.contents.len() + 28;
        if waiting + time_of(size) > time_of(self.link.queue) {
            self.lost += 1;
            return;
        }
        let is_filling = 4 * waiting > time_of(self.link.queue);
        if self.link.marks && is_filling && packet.ecn.is_some() {
            packet.ecn = Some(EcnCodepoint::Ce);
            self.marked += 1;
        }
        self.free_at = self.free_at.max(now) + time_of(size);
        if self.rng.next() % 1000 < self.link.lost_per_mille {
            self.lost += 1;
            return;
        }
        let arrival = self.free_at + self.link.delay;
        self.under_way.push_back(Timed::new(arrival, packet));
    }

    pub fn next_arrival(&self) -> Option<Instant> {
        self.under_way.front().map(|packet| packet.now)
    }

    /// What `receive` returns.
    pub fn peek(&self, now: Instant) -> Option<&Packet> {
        let packet = self.under_way.front()?;
        (packet.now <= now).then_some(&packet.message)
    }

    pub fn receive(&mut self, now: Instant) -> Option<Packet> {
        self.peek(now)?;
        let packet = self.under_way.pop_front()?.message;
        self.delivered_bytes += packet.contents.len() as u64;
        Some(packet)
    }
}
