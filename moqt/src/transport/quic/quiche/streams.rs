//! The streams of one connection of `quiche`, and whose data goes first.

use std::cell::Cell;
use std::collections::{BTreeSet, HashMap, VecDeque};

use bytes::{Buf, BufMut, Bytes, BytesMut};
use moqp::code::ResetStreamErrorCode;
use moqp::transport::{SendPriority, StreamId, TransportAction, TransportInput};
use quiche::{Connection, Error, Shutdown};

use crate::transport::common::send_queue::SendQueue;

/// At most this much is read or written at a time. Then it is the turn of
/// another stream.
const CHUNK: usize = 16 << 10;

/// `quiche` divides what it gets into pieces of this size.
const BLOCK: usize = 4096;

/// After so much, the packets go out before more is written. Until then, more important data
/// can still overtake the rest.
const BURST: usize = 64 << 10;

/// What a packet has besides the data of its one stream, at most: the headers of the packet
/// and of the frame, and the tag of the encryption.
const OVERHEAD: usize = 60;

/// With so much room in the congestion window, `quiche` makes a packet if it has any data.
const ROOM_FOR_ANY: usize = 100;

/// Packets that `quiche` has made.
#[derive(Debug, Default)]
pub(super) struct Sent {
    pub(super) packets: usize,
    pub(super) bytes: usize,
}

/// The streams of one connection, after its handshake. No I/O here.
///
/// All data waits here, where the most important can overtake the rest, and hardly any in
/// `quiche`. That one would take more than it can send: it counts neither the headers of the
/// packets nor what it has to send again. See `Flight`.
#[derive(Debug)]
pub(super) struct Streams {
    inputs: VecDeque<TransportInput>,
    uni: Kind,
    bidi: Kind,
    streams: HashMap<StreamId, Stream>,
    /// Of the streams that we have opened.
    names: HashMap<u64, StreamId>,

    readable: VecDeque<StreamId>,
    /// They have data that the session does not want now.
    paused: BTreeSet<StreamId>,
    /// Nothing comes any more, so nobody can hold back the peer: what is here is all there is.
    is_lost: bool,
    /// Streams that the peer has reset, as `quiche` counts them.
    resets: u64,

    writable: SendQueue,
    flight: Flight,
    /// They have ended, but the peer may not have everything.
    unacknowledged: BTreeSet<StreamId>,
    max_datagram_size: Option<usize>,
}

/// Streams of one kind that we open.
#[derive(Debug)]
struct Kind {
    next_id: u64,
    opened: u64,
    /// How many the session may open, as far as it knows.
    allowed: u64,
}

/// What we know of the data that `quiche` has not sent yet. It does not say that itself.
///
/// Its congestion window only grows if it always has a little more than it can send. So about
/// one packet should wait there, and not much more.
#[derive(Debug)]
struct Flight {
    /// Our first stream, which carries control messages: hardly any data, so its own window
    /// is open. Then `quiche` tells with it what the congestion window has left.
    gauge: Option<u64>,
    /// In the congestion window, or less.
    room: usize,
    /// The whole congestion window.
    window: usize,
    /// Data that waits in `quiche`. It may be less, and that is put right each time that
    /// `quiche` stops sending although there is room.
    waiting: usize,
    /// Written since the last packets went out.
    written: usize,
    has_written: bool,
    /// Streams have waited for datagrams since the last packets.
    has_waited: bool,
    /// The least important that was written so far.
    lowest: u8,
    /// Bytes, as `quiche` counts them.
    lost: u64,
}

impl Flight {
    fn new() -> Self {
        Self {
            gauge: None,
            room: 0,
            window: 0,
            waiting: 0,
            written: 0,
            has_written: false,
            has_waited: false,
            lowest: 0,
            lost: 0,
        }
    }

    /// How much of this may be written: all, or not just a little. `quiche` keeps each piece
    /// until it is acknowledged, and after a loss it looks at all pieces for each of them.
    fn fit(&self, length: usize, max_packet: usize) -> usize {
        let least = (self.window / 64).clamp(max_packet / 2, BLOCK);
        let packets = self.room / max_packet;
        let last = (self.room % max_packet).saturating_sub(OVERHEAD);
        let can_go = packets * (max_packet - OVERHEAD) + last;
        // `quiche` widens the congestion window only if a packet waits for it.
        let may_wait = can_go + max_packet + least;
        let fits = may_wait.saturating_sub(self.waiting);
        if fits < length.min(least) {
            return 0;
        }
        let length = length.min(fits);
        if length > BLOCK {
            length - length % BLOCK
        } else {
            length
        }
    }

    fn on_written(&mut self, length: usize, urgency: u8) {
        self.waiting += length;
        self.written += length;
        self.has_written = true;
        self.lowest = self.lowest.max(urgency);
    }
}

#[derive(Debug)]
struct Stream {
    id: u64,
    /// `None`: there is no such direction, or it has ended.
    send: Option<SendHalf>,
    receive: Option<ReceiveHalf>,
}

#[derive(Debug)]
struct SendHalf {
    priority: SendPriority,
    /// Not written yet.
    buffer: VecDeque<Bytes>,
    fin: bool,
    /// `quiche` will say when it can go on.
    is_blocked: bool,
    /// The peer does not want it, and the session knows.
    is_stopped: bool,
    written: u64,
}

#[derive(Debug)]
struct ReceiveHalf {
    /// The session wants to have the data.
    is_enabled: bool,
    /// In `readable`.
    is_queued: bool,
}

impl Kind {
    fn new(first_id: u64) -> Self {
        Self {
            next_id: first_id,
            opened: 0,
            allowed: 0,
        }
    }

    fn open(&mut self) -> Option<u64> {
        if self.opened == self.allowed {
            return None;
        }
        self.opened += 1;
        let id = self.next_id;
        self.next_id += 4;
        Some(id)
    }

    /// `left`: how many more the peer allows. Returns how many of them are new.
    fn allow(&mut self, left: u64) -> Option<u64> {
        let additional = (self.opened + left).checked_sub(self.allowed)?;
        self.allowed += additional;
        (additional > 0).then_some(additional)
    }
}

impl SendHalf {
    fn new(priority: SendPriority) -> Self {
        Self {
            priority,
            buffer: VecDeque::new(),
            fin: false,
            is_blocked: false,
            is_stopped: false,
            written: 0,
        }
    }

    fn has_work(&self) -> bool {
        !self.is_blocked && (self.fin || !self.buffer.is_empty())
    }
}

impl ReceiveHalf {
    fn new() -> Self {
        Self {
            is_enabled: true,
            is_queued: false,
        }
    }
}

/// Where in `quiche` a stream waits. That matters for what has to be sent again: everything
/// else leaves at once. It knows only 256 levels, so close ones may become equal.
fn urgency(priority: &SendPriority) -> u8 {
    match *priority {
        SendPriority::Control => 0,
        SendPriority::Data {
            subscriber,
            publisher,
            ..
        } => {
            let level = u32::from(u16::from_be_bytes([subscriber, publisher]));
            u8::try_from(2 + level * 253 / 0xffff).unwrap_or(u8::MAX)
        }
        _ => 1,
    }
}

/// What came of an attempt to write.
enum Write {
    /// Perhaps not for this stream, but for others.
    GoesOn,
    /// The network takes no more.
    IsFull,
}

impl Streams {
    pub(super) fn new(quiche: &mut Connection) -> Self {
        let is_server = u64::from(quiche.is_server());
        let mut this = Self {
            inputs: VecDeque::new(),
            uni: Kind::new(2 + is_server),
            bidi: Kind::new(is_server),
            streams: HashMap::new(),
            names: HashMap::new(),
            readable: VecDeque::new(),
            paused: BTreeSet::new(),
            is_lost: false,
            resets: 0,
            writable: SendQueue::default(),
            flight: Flight::new(),
            unacknowledged: BTreeSet::new(),
            max_datagram_size: None,
        };
        this.on_packets(quiche);
        this
    }

    fn name(&self, id: u64) -> StreamId {
        // Ours are all in `names`, until they have ended.
        self.names.get(&id).copied().unwrap_or(StreamId::Peer(id))
    }

    // --- What the peer and the network do

    /// After packets have come. Only then `quiche` looks at the congestion window.
    pub(super) fn on_packets(&mut self, quiche: &mut Connection) {
        self.update(quiche);
        self.flight.room = self.capacity(quiche);
        let path = quiche.path_stats().find(|path| path.active);
        self.flight.window = path.map_or(0, |path| path.cwnd);
    }

    /// Bytes that `quiche` would take, of any stream.
    fn capacity(&self, quiche: &mut Connection) -> usize {
        let gauge = self.flight.gauge;
        gauge.map_or(0, |id| quiche.stream_capacity(id).unwrap_or(0))
    }

    /// After packets have come, or time has passed.
    pub(super) fn update(&mut self, quiche: &mut Connection) {
        if let Some(additional) = self.uni.allow(quiche.peer_streams_left_uni()) {
            self.inputs
                .push_back(TransportInput::UniStreamCredit { additional });
        }
        if let Some(additional) = self.bidi.allow(quiche.peer_streams_left_bidi()) {
            self.inputs
                .push_back(TransportInput::BidiStreamCredit { additional });
        }
        let size = quiche.dgram_max_writable_len();
        if self.max_datagram_size != size {
            self.max_datagram_size = size;
            self.inputs.push_back(TransportInput::MaxDatagramSize(size));
        }
        while let Some(id) = quiche.stream_readable_next() {
            self.on_readable(quiche, id);
        }
        while let Some(id) = quiche.stream_writable_next() {
            self.on_writable(quiche, id);
        }
        // `quiche` tells of a stream only when it had no data before. A reset replaces the
        // data, so a paused stream has to be looked at.
        let stats = quiche.stats();
        if self.flight.lost != stats.lost_bytes {
            // It will send that again.
            let lost = stats.lost_bytes.saturating_sub(self.flight.lost);
            self.flight.waiting += usize::try_from(lost).unwrap_or(usize::MAX);
            self.flight.lost = stats.lost_bytes;
        }
        let resets = stats.reset_stream_count_remote;
        if self.resets != resets {
            self.resets = resets;
            for stream_id in std::mem::take(&mut self.paused) {
                self.queue_read(stream_id);
            }
        }
        self.check_acknowledged(quiche);
        while let Some(len) = quiche.dgram_recv_front_len() {
            let mut datagram = vec![0; len];
            if quiche.dgram_recv(&mut datagram).is_err() {
                break;
            }
            self.inputs
                .push_back(TransportInput::Datagram(datagram.into()));
        }
    }

    fn on_readable(&mut self, quiche: &mut Connection, id: u64) {
        let stream_id = self.name(id);
        if !self.streams.contains_key(&stream_id) {
            self.on_new_stream(quiche, id, stream_id);
        }
        self.queue_read(stream_id);
    }

    fn on_new_stream(&mut self, quiche: &mut Connection, id: u64, stream_id: StreamId) {
        let is_uni = id & 2 != 0;
        let priority = SendPriority::Request;
        let send = (!is_uni).then(|| SendHalf::new(priority));
        let receive = Some(ReceiveHalf::new());
        self.streams.insert(stream_id, Stream { id, send, receive });
        if is_uni {
            self.inputs
                .push_back(TransportInput::NewUniStream { stream_id });
        } else {
            self.writable.open(stream_id, &priority);
            set_urgency(quiche, id, &priority);
            self.inputs
                .push_back(TransportInput::NewBidiStream { stream_id });
        }
    }

    fn on_writable(&mut self, quiche: &mut Connection, id: u64) {
        let stream_id = self.name(id);
        // If the peer has only just begun it, the session does not know it. Then it hears
        // of the stop when it writes.
        let Some(send) = self.send_half(stream_id) else {
            return;
        };
        send.is_blocked = false;
        match quiche.stream_capacity(id) {
            Err(Error::StreamStopped(code)) => self.on_stopped(stream_id, code),
            _ => self.queue_write(stream_id),
        }
    }

    fn on_stopped(&mut self, stream_id: StreamId, code: u64) {
        let Some(send) = self.send_half(stream_id) else {
            return;
        };
        // `quiche` has reset it already.
        send.buffer.clear();
        send.fin = false;
        let is_known = std::mem::replace(&mut send.is_stopped, true);
        let priority = send.priority;
        self.writable.remove(stream_id, &priority);
        self.unacknowledged.remove(&stream_id);
        if !is_known {
            let code = ResetStreamErrorCode::new(code);
            self.inputs
                .push_back(TransportInput::StopSending { stream_id, code });
        }
    }

    /// `quiche` does not say when the peer has all of a stream, but then it forgets the
    /// stream. One with two directions has to end in both.
    fn check_acknowledged(&mut self, quiche: &mut Connection) {
        let mut finished = Vec::new();
        let mut stopped = Vec::new();
        for stream_id in &self.unacknowledged {
            let Some(stream) = self.streams.get(stream_id) else {
                continue;
            };
            match quiche.stream_capacity(stream.id) {
                Err(Error::InvalidStreamState(_)) => finished.push(*stream_id),
                Err(Error::StreamStopped(code)) => stopped.push((*stream_id, code)),
                _ => {}
            }
        }
        for stream_id in finished {
            self.end_send(stream_id);
            self.inputs
                .push_back(TransportInput::Finished { stream_id });
        }
        for (stream_id, code) in stopped {
            self.on_stopped(stream_id, code);
        }
    }

    /// The peer may have acknowledged our side long ago, or in the same packet. `quiche` forgets
    /// the stream only now, and there may be no other packet after which we would look.
    fn after_read_end(&mut self, quiche: &mut Connection, stream_id: StreamId) {
        if self.unacknowledged.contains(&stream_id) {
            self.check_acknowledged(quiche);
        }
    }

    /// The connection is lost. The session still gets what has arrived, also of streams that it has
    /// paused.
    pub(super) fn read_the_rest(&mut self, quiche: &mut Connection) {
        self.is_lost = true;
        self.update(quiche);
        let mut stream_ids: Vec<_> = self.streams.keys().copied().collect();
        stream_ids.sort_unstable();
        for stream_id in stream_ids {
            self.queue_read(stream_id);
        }
    }

    // --- Streams

    fn send_half(&mut self, stream_id: StreamId) -> Option<&mut SendHalf> {
        self.streams.get_mut(&stream_id)?.send.as_mut()
    }

    fn receive_half(&mut self, stream_id: StreamId) -> Option<&mut ReceiveHalf> {
        self.streams.get_mut(&stream_id)?.receive.as_mut()
    }

    fn create_stream(
        &mut self,
        quiche: &mut Connection,
        stream_id: StreamId,
        is_uni: bool,
        priority: SendPriority,
    ) {
        let kind = if is_uni {
            &mut self.uni
        } else {
            &mut self.bidi
        };
        let Some(id) = kind.open() else {
            log::error!("the session opens {stream_id:?} without credit");
            debug_assert!(false, "a stream without credit");
            return;
        };
        let send = Some(SendHalf::new(priority));
        let receive = (!is_uni).then(ReceiveHalf::new);
        self.streams.insert(stream_id, Stream { id, send, receive });
        self.names.insert(id, stream_id);
        self.writable.open(stream_id, &priority);
        // With this, `quiche` opens it.
        set_urgency(quiche, id, &priority);
        if self.flight.gauge.is_none() {
            self.flight.gauge = Some(id);
            self.flight.room = self.capacity(quiche);
        }
    }

    /// Returns its number in `quiche`.
    fn end_send(&mut self, stream_id: StreamId) -> Option<u64> {
        let stream = self.streams.get_mut(&stream_id)?;
        let (id, send) = (stream.id, stream.send.take()?);
        self.writable.close(stream_id, &send.priority);
        self.unacknowledged.remove(&stream_id);
        self.forget_ended(stream_id);
        Some(id)
    }

    fn end_receive(&mut self, stream_id: StreamId) -> Option<u64> {
        let stream = self.streams.get_mut(&stream_id)?;
        let id = stream.id;
        stream.receive.take()?;
        self.paused.remove(&stream_id);
        self.forget_ended(stream_id);
        Some(id)
    }

    fn forget_ended(&mut self, stream_id: StreamId) {
        if let Some(stream) = self.streams.get(&stream_id)
            && stream.send.is_none()
            && stream.receive.is_none()
        {
            self.names.remove(&stream.id);
            self.streams.remove(&stream_id);
        }
    }

    // --- Reading

    fn queue_read(&mut self, stream_id: StreamId) {
        if let Some(receive) = self.receive_half(stream_id)
            && !receive.is_queued
        {
            receive.is_queued = true;
            self.readable.push_back(stream_id);
        }
    }

    /// The next piece of data. Every stream gets its turn.
    fn read(&mut self, quiche: &mut Connection) -> Option<TransportInput> {
        while let Some(stream_id) = self.readable.pop_front() {
            let Some(stream) = self.streams.get_mut(&stream_id) else {
                continue;
            };
            let id = stream.id;
            let Some(receive) = &mut stream.receive else {
                continue;
            };
            receive.is_queued = false;
            // The data can wait, but not the news that there will be no more. An empty read
            // finds that.
            let is_enabled = receive.is_enabled || self.is_lost;
            let max_length = if is_enabled {
                quiche.stream_readable_len(id, CHUNK)
            } else {
                0
            };
            let mut data = BytesMut::with_capacity(max_length);
            match quiche.stream_recv_buf(id, (&mut data).limit(max_length)) {
                Ok((_, true)) => {
                    self.end_receive(stream_id);
                    self.after_read_end(quiche, stream_id);
                    return Some(TransportInput::StreamData {
                        stream_id,
                        data: data.freeze(),
                        fin: true,
                    });
                }
                Ok(_) if !is_enabled => {
                    self.paused.insert(stream_id);
                }
                Ok((length, false)) => {
                    if quiche.stream_readable(id) {
                        self.queue_read(stream_id);
                    }
                    if length > 0 {
                        return Some(TransportInput::StreamData {
                            stream_id,
                            data: data.freeze(),
                            fin: false,
                        });
                    }
                }
                Err(Error::Done) => {}
                Err(Error::StreamReset(code)) => {
                    self.end_receive(stream_id);
                    self.after_read_end(quiche, stream_id);
                    let code = ResetStreamErrorCode::new(code);
                    return Some(TransportInput::ResetStream { stream_id, code });
                }
                Err(error) => {
                    log::debug!("{stream_id:?} cannot be read: {error}");
                    self.end_receive(stream_id);
                    self.after_read_end(quiche, stream_id);
                }
            }
        }
        None
    }

    // --- Writing

    fn queue_write(&mut self, stream_id: StreamId) {
        if let Some(stream) = self.streams.get(&stream_id)
            && let Some(send) = &stream.send
            && send.has_work()
        {
            self.writable.push(stream_id, &send.priority);
        }
    }

    /// As much as the network can take, the most important first.
    pub(super) fn write(&mut self, quiche: &mut Connection) {
        // `quiche` takes turns. But what the session writes after a datagram, for example that
        // the track has ended, must not arrive before it.
        self.flight.has_waited = quiche.dgram_send_queue_len() > 0;
        if self.flight.has_waited {
            return;
        }
        while self.flight.written < BURST
            && let Some(stream_id) = self.writable.first()
        {
            if let Write::IsFull = self.write_chunk(quiche, stream_id) {
                break; // Packets of the peer make room, and then this is called again.
            }
        }
    }

    fn write_chunk(&mut self, quiche: &mut Connection, stream_id: StreamId) -> Write {
        let Some(stream) = self.streams.get_mut(&stream_id) else {
            return Write::IsFull; // It is not in the queue then.
        };
        let id = stream.id;
        let Some(send) = &mut stream.send else {
            return Write::IsFull;
        };
        let priority = send.priority;
        let urgency = urgency(&priority);
        let data = send.buffer.front().map_or(&[][..], |data| &data[..]);
        let mut data = &data[..data.len().min(CHUNK)];
        let max_packet = quiche.max_send_udp_payload_size();
        // What is more important than all the rest does not wait for it.
        if urgency >= self.flight.lowest {
            let length = self.flight.fit(data.len(), max_packet);
            if length == 0 && !data.is_empty() {
                return Write::IsFull;
            }
            data = &data[..length];
        }
        let length = data.len();
        let is_last = send.buffer.len() <= 1
            && send.buffer.front().is_none_or(|data| data.len() == length)
            && send.fin;
        let written = match quiche.stream_send(id, data, is_last) {
            Ok(written) => written,
            Err(Error::Done) => 0,
            Err(Error::StreamStopped(code)) => {
                self.on_stopped(stream_id, code);
                return Write::GoesOn;
            }
            Err(error) => {
                // The session will reset it, or the connection is lost.
                log::debug!("{stream_id:?} takes no data: {error}");
                send.buffer.clear();
                send.fin = false;
                self.writable.remove(stream_id, &priority);
                return Write::GoesOn;
            }
        };
        if let Some(data) = send.buffer.front_mut() {
            data.advance(written);
            if data.is_empty() {
                send.buffer.pop_front();
            }
        }
        send.written += written as u64;
        let total = send.written;
        // Either the network or the peer takes no more.
        let is_short = written < length;
        let gauge = self.flight.gauge.unwrap_or(id);
        let is_full = is_short && quiche.stream_capacity(gauge).unwrap_or(0) == 0;
        send.is_blocked = is_short && !is_full;
        if is_last && !is_short {
            send.fin = false;
            self.unacknowledged.insert(stream_id);
        }
        if !send.has_work() {
            self.writable.remove(stream_id, &priority);
        }
        if !is_short || written > 0 {
            self.flight.on_written(written, urgency);
        }
        if written > 0 {
            self.writable.on_written(&priority, written);
            if priority != SendPriority::Control {
                self.inputs
                    .push_back(TransportInput::Written { stream_id, total });
            }
        }
        if is_full {
            Write::IsFull
        } else {
            Write::GoesOn
        }
    }

    /// These packets have gone out, and `quiche` makes no more now. Returns whether more can
    /// be written.
    pub(super) fn on_sent(&mut self, sent: Sent) -> bool {
        let flight = &mut self.flight;
        flight.room = flight.room.saturating_sub(sent.bytes);
        let data = sent.bytes.saturating_sub(sent.packets * OVERHEAD);
        flight.waiting = flight.waiting.saturating_sub(data);
        flight.written = 0;
        let mut goes_on = std::mem::take(&mut flight.has_written);
        goes_on |= std::mem::take(&mut flight.has_waited) && sent.packets > 0;
        if flight.room >= ROOM_FOR_ANY && flight.waiting > 0 {
            flight.waiting = 0;
            goes_on = true;
        }
        goes_on
    }

    // --- To and from the session

    pub(super) fn poll_input(&mut self, quiche: &mut Connection) -> Option<TransportInput> {
        let input = self.inputs.pop_front();
        input.or_else(|| self.read(quiche))
    }

    pub(super) fn handle_action(&mut self, quiche: &mut Connection, action: TransportAction) {
        match action {
            TransportAction::CreateUniStream {
                stream_id,
                priority,
            } => self.create_stream(quiche, stream_id, true, priority),
            TransportAction::CreateBidiStream {
                stream_id,
                priority,
            } => self.create_stream(quiche, stream_id, false, priority),
            TransportAction::WriteStreamData {
                stream_id,
                data,
                fin,
            } => {
                if let Some(send) = self.send_half(stream_id)
                    && !send.is_stopped
                {
                    if !data.is_empty() {
                        send.buffer.push_back(data);
                    }
                    send.fin |= fin;
                    self.queue_write(stream_id);
                }
            }
            TransportAction::SetPriority {
                stream_id,
                priority,
            } => self.set_priority(quiche, stream_id, priority),
            TransportAction::ResetStream { stream_id, code } => {
                if let Some(id) = self.end_send(stream_id) {
                    // An error: it has ended already.
                    let _ = quiche.stream_shutdown(id, Shutdown::Write, code.0);
                }
            }
            TransportAction::StopSending { stream_id, code } => {
                if let Some(id) = self.end_receive(stream_id) {
                    let _ = quiche.stream_shutdown(id, Shutdown::Read, code.0);
                    self.after_read_end(quiche, stream_id);
                }
            }
            TransportAction::SetReadable { stream_id, enabled } => {
                if let Some(receive) = self.receive_half(stream_id) {
                    receive.is_enabled = enabled;
                    self.paused.remove(&stream_id);
                    // Also if not: from now on we only wait for its end.
                    self.queue_read(stream_id);
                }
            }
            TransportAction::SendDatagram(data) => {
                let mut result = quiche.dgram_send(&data);
                if let Err(Error::Done) = result {
                    // There is no room. The oldest one is the least useful.
                    let is_oldest = Cell::new(true);
                    quiche.dgram_purge_outgoing(|_| is_oldest.replace(false));
                    result = quiche.dgram_send(&data);
                }
                if let Err(error) = result {
                    log::debug!("a datagram was not sent: {error}");
                }
            }
            _ => log::error!("an action that this transport does not know"),
        }
    }

    fn set_priority(&mut self, quiche: &mut Connection, stream_id: StreamId, new: SendPriority) {
        let Some(stream) = self.streams.get_mut(&stream_id) else {
            return;
        };
        let id = stream.id;
        let Some(send) = &mut stream.send else {
            return;
        };
        let old = std::mem::replace(&mut send.priority, new);
        self.writable.close(stream_id, &old);
        self.writable.open(stream_id, &new);
        self.queue_write(stream_id);
        set_urgency(quiche, id, &new);
    }
}

fn set_urgency(quiche: &mut Connection, id: u64, priority: &SendPriority) {
    if let Err(error) = quiche.stream_priority(id, urgency(priority), false) {
        log::debug!("stream {id} takes no priority: {error}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PACKET: usize = 1200;

    /// Thousands of small pieces would make `quiche` slow after a loss.
    #[test]
    fn no_small_pieces() {
        let mut flight = Flight::new();
        for window in [14_520, 100_000, 400_000, 10_000_000] {
            flight.window = window;
            let least = (window / 64).clamp(PACKET / 2, BLOCK);
            for room in (0..3 * PACKET).step_by(7) {
                flight.room = room;
                flight.waiting = 0;
                // Until nothing fits: then about a packet waits.
                loop {
                    let length = flight.fit(CHUNK, PACKET);
                    if length == 0 {
                        break;
                    }
                    assert!(length >= least, "{length} of {least}");
                    flight.on_written(length, 2);
                }
                assert!(flight.waiting >= PACKET, "{}", flight.waiting);
                assert!(flight.waiting <= room + PACKET + least);
            }
        }
        // The end of an object may be small.
        flight.waiting = 0;
        assert_eq!(flight.fit(5, PACKET), 5);
    }
}
