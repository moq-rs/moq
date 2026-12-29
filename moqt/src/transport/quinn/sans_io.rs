//! One QUIC connection without I/O, for the core on one side and packets on the other.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::ops::Bound;
use std::time::{Duration, Instant};

use bytes::{Buf, Bytes};
use moqp::{
    ResetStreamErrorCode, SendPriority, SessionCloseErrorCode, StreamId, Timed, TransportAction,
    TransportInput, Version,
};
use quinn_proto::crypto::rustls::HandshakeData;
use quinn_proto::{
    ConnectionError, ConnectionEvent, Dir, EndpointEvent, ReadError, StreamEvent, Transmit, VarInt,
    WriteError,
};

use crate::TransportError;
use crate::runtime::{EcnCodepoint, Packet};
use crate::send_queue::SendQueue;

pub(super) fn to_packet(transmit: &Transmit, contents: Vec<u8>) -> Packet {
    let mut packet = Packet::new(transmit.destination, contents);
    packet.local_ip = transmit.src_ip;
    packet.ecn = transmit.ecn.map(|ecn| match ecn {
        quinn_proto::EcnCodepoint::Ect0 => EcnCodepoint::Ect0,
        quinn_proto::EcnCodepoint::Ect1 => EcnCodepoint::Ect1,
        quinn_proto::EcnCodepoint::Ce => EcnCodepoint::Ce,
    });
    packet
}

/// At most this much is read or written at a time. Then it is the turn of
/// another stream.
const CHUNK: usize = 4 << 10;

/// Data that `quinn-proto` gets beyond its window. There has to be some, or it would
/// think that we have nothing to send. When it is used up, writing goes on after so
/// much is free again: many small writes are slow.
const AHEAD: u64 = 4 << 10;

/// The protocol of a connection. It has no task and no waker.
///
/// `quinn-proto` sends in the order of a number for each stream, and that can only
/// come close to the order of MOQT. It also cannot take data back that has become too
/// old. So it gets only a little more than the network can take now. The rest waits
/// here, where the most important data can overtake it.
#[derive(Debug)]
pub(super) struct SansIoConnection {
    now: Instant,
    connection: quinn_proto::Connection,
    is_connected: bool,
    supports_datagrams: bool,
    /// We have closed it, or the session knows that it has ended.
    is_over: bool,
    /// It has ended, but the session does not know yet: it gets the data first.
    end: Option<Option<SessionCloseErrorCode>>,
    error: Option<TransportError>,

    inputs: VecDeque<Timed<TransportInput>>,
    events: VecDeque<EndpointEvent>,

    streams: HashMap<StreamId, Stream>,
    /// Of the streams that we have opened.
    names: HashMap<quinn_proto::StreamId, StreamId>,
    /// `quinn-proto` cannot say how many streams the peer allows. So one of each kind
    /// is always open already, and the session is told that it may open one more.
    next_uni: Option<quinn_proto::StreamId>,
    next_bidi: Option<quinn_proto::StreamId>,

    readable: VecDeque<StreamId>,
    writable: SendQueue,
    /// When data was written last, by subscriber and publisher priority.
    written_at: BTreeMap<(u8, u8), Instant>,
    max_datagram_size: Option<usize>,
}

#[derive(Debug)]
struct Stream {
    id: quinn_proto::StreamId,
    /// `None`: there is no such direction, or it has ended.
    send: Option<SendHalf>,
    receive: Option<ReceiveHalf>,
}

#[derive(Debug)]
struct SendHalf {
    priority: SendPriority,
    /// What `quinn-proto` has.
    number: i32,
    /// Not written yet.
    buffer: VecDeque<Bytes>,
    fin: bool,
    /// `quinn-proto` will say when it can go on.
    is_blocked: bool,
    written: u64,
}

#[derive(Debug)]
struct ReceiveHalf {
    /// The session wants to have the data.
    is_enabled: bool,
    /// There may be data.
    has_data: bool,
    /// In `readable`.
    is_queued: bool,
}

impl SendHalf {
    fn new(priority: SendPriority) -> Self {
        Self {
            priority,
            number: 0,
            buffer: VecDeque::new(),
            fin: false,
            is_blocked: false,
            written: 0,
        }
    }

    fn has_work(&self) -> bool {
        !self.is_blocked && (self.fin || !self.buffer.is_empty())
    }
}

impl ReceiveHalf {
    fn new(has_data: bool) -> Self {
        Self {
            is_enabled: true,
            has_data,
            is_queued: false,
        }
    }
}

impl SansIoConnection {
    pub(super) fn new(now: Instant, connection: quinn_proto::Connection) -> Self {
        Self {
            now,
            connection,
            is_connected: false,
            supports_datagrams: false,
            is_over: false,
            end: None,
            error: None,
            inputs: VecDeque::new(),
            events: VecDeque::new(),
            streams: HashMap::new(),
            names: HashMap::new(),
            next_uni: None,
            next_bidi: None,
            readable: VecDeque::new(),
            writable: SendQueue::default(),
            written_at: BTreeMap::new(),
            max_datagram_size: None,
        }
    }

    /// Why the connection was lost.
    pub(super) fn error(&self) -> Option<&TransportError> {
        self.error.as_ref()
    }

    /// For statistics.
    pub(super) fn quinn(&self) -> &quinn_proto::Connection {
        &self.connection
    }

    fn input(&mut self, message: TransportInput) {
        self.inputs.push_back(Timed::new(self.now, message));
    }

    fn name(&self, id: quinn_proto::StreamId) -> StreamId {
        // Ours are all in `names`, until they have ended.
        self.names
            .get(&id)
            .copied()
            .unwrap_or(StreamId::Peer(VarInt::from(id).into_inner()))
    }

    // --- What the peer and the network do

    fn poll_connection(&mut self) {
        // It tells which streams can go on now.
        self.connection.set_send_window(self.window(false));
        while let Some(event) = self.connection.poll() {
            match event {
                quinn_proto::Event::Connected => {
                    self.is_connected = true;
                    let max_size = self.connection.datagrams().max_size();
                    self.supports_datagrams = max_size.is_some();
                }
                quinn_proto::Event::ConnectionLost { reason } => {
                    let code = match &reason {
                        ConnectionError::ApplicationClosed(close) => {
                            Some(SessionCloseErrorCode::new(close.error_code.into_inner()))
                        }
                        _ => None,
                    };
                    log::debug!("the connection has ended: {reason}");
                    self.lose(TransportError::new(reason), code);
                }
                quinn_proto::Event::Stream(event) => self.on_stream_event(event),
                quinn_proto::Event::DatagramReceived => {
                    while let Some(datagram) = self.connection.datagrams().recv() {
                        self.input(TransportInput::Datagram(datagram));
                    }
                }
                quinn_proto::Event::HandshakeDataReady | quinn_proto::Event::DatagramsUnblocked => {
                }
            }
        }
        while let Some(event) = self.connection.poll_endpoint_events() {
            self.events.push_back(event);
        }
        if self.is_connected && !self.is_over && self.end.is_none() {
            self.report_limits();
        }
    }

    fn on_stream_event(&mut self, event: StreamEvent) {
        match event {
            StreamEvent::Opened { dir } => {
                while let Some(id) = self.connection.streams().accept(dir) {
                    self.on_new_stream(id, dir);
                }
            }
            StreamEvent::Readable { id } => {
                let stream_id = self.name(id);
                if let Some(receive) = self.receive_half(stream_id) {
                    receive.has_data = true;
                    self.queue_read(stream_id);
                }
            }
            StreamEvent::Writable { id } => {
                let stream_id = self.name(id);
                if let Some(send) = self.send_half(stream_id) {
                    send.is_blocked = false;
                    self.queue_write(stream_id);
                }
            }
            StreamEvent::Finished { id } => {
                let stream_id = self.name(id);
                if self.end_send(stream_id) {
                    self.input(TransportInput::Finished { stream_id });
                }
            }
            StreamEvent::Stopped { id, error_code } => {
                let stream_id = self.name(id);
                if self.send_half(stream_id).is_some() {
                    let code = ResetStreamErrorCode::new(error_code.into_inner());
                    self.input(TransportInput::StopSending { stream_id, code });
                }
            }
            StreamEvent::Available { .. } => {} // See `report_limits`.
        }
    }

    fn on_new_stream(&mut self, id: quinn_proto::StreamId, dir: Dir) {
        let stream_id = StreamId::Peer(VarInt::from(id).into_inner());
        let send = match dir {
            Dir::Uni => None,
            Dir::Bi => Some(SendHalf::new(SendPriority::Request)),
        };
        let stream = Stream {
            id,
            send,
            receive: Some(ReceiveHalf::new(true)),
        };
        self.streams.insert(stream_id, stream);
        self.input(match dir {
            Dir::Uni => TransportInput::NewUniStream { stream_id },
            Dir::Bi => TransportInput::NewBidiStream { stream_id },
        });
        if dir == Dir::Bi {
            self.writable.open(stream_id, &SendPriority::Request);
        }
        self.queue_read(stream_id);
    }

    fn report_limits(&mut self) {
        if self.next_uni.is_none() {
            self.next_uni = self.connection.streams().open(Dir::Uni);
            if self.next_uni.is_some() {
                self.input(TransportInput::UniStreamCredit { additional: 1 });
            }
        }
        if self.next_bidi.is_none() {
            self.next_bidi = self.connection.streams().open(Dir::Bi);
            if self.next_bidi.is_some() {
                self.input(TransportInput::BidiStreamCredit { additional: 1 });
            }
        }
        // It changes when the path does.
        let size = self.connection.datagrams().max_size();
        if self.max_datagram_size != size {
            self.max_datagram_size = size;
            self.input(TransportInput::MaxDatagramSize(size));
        }
    }

    // --- Streams

    fn send_half(&mut self, stream_id: StreamId) -> Option<&mut SendHalf> {
        self.streams.get_mut(&stream_id)?.send.as_mut()
    }

    fn receive_half(&mut self, stream_id: StreamId) -> Option<&mut ReceiveHalf> {
        self.streams.get_mut(&stream_id)?.receive.as_mut()
    }

    fn create_stream(&mut self, stream_id: StreamId, dir: Dir, priority: SendPriority) {
        let next = match dir {
            Dir::Uni => self.next_uni.take(),
            Dir::Bi => self.next_bidi.take(),
        };
        let Some(id) = next else {
            log::error!("the session opens {stream_id:?} without credit");
            debug_assert!(false, "a stream without credit");
            return;
        };
        let receive = match dir {
            Dir::Uni => None,
            Dir::Bi => Some(ReceiveHalf::new(false)),
        };
        let stream = Stream {
            id,
            send: Some(SendHalf::new(priority)),
            receive,
        };
        self.streams.insert(stream_id, stream);
        self.names.insert(id, stream_id);
        self.writable.open(stream_id, &priority);
        self.number_streams(&priority);
    }

    /// `false`: it had ended before.
    fn end_send(&mut self, stream_id: StreamId) -> bool {
        let Some(stream) = self.streams.get_mut(&stream_id) else {
            return false;
        };
        let Some(send) = stream.send.take() else {
            return false;
        };
        self.writable.close(stream_id, &send.priority);
        self.forget_ended(stream_id);
        true
    }

    fn end_receive(&mut self, stream_id: StreamId) -> bool {
        let Some(stream) = self.streams.get_mut(&stream_id) else {
            return false;
        };
        let had_not_ended = stream.receive.take().is_some();
        self.forget_ended(stream_id);
        had_not_ended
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
            && receive.has_data
            && !receive.is_queued
        {
            receive.is_queued = true;
            self.readable.push_back(stream_id);
        }
    }

    /// The next piece of data. Every stream gets its turn.
    fn read(&mut self) -> Option<TransportInput> {
        while let Some(stream_id) = self.readable.pop_front() {
            let Some(stream) = self.streams.get_mut(&stream_id) else {
                continue;
            };
            let Some(receive) = &mut stream.receive else {
                continue;
            };
            receive.is_queued = false;
            let id = stream.id;
            let mut quic = self.connection.recv_stream(id);
            if !receive.is_enabled {
                // The data can wait, but not the news that there will be no more.
                if let Ok(Some(code)) = quic.received_reset() {
                    return Some(self.on_reset(stream_id, code));
                }
                continue;
            }
            let Ok(mut chunks) = quic.read(true) else {
                self.end_receive(stream_id);
                continue;
            };
            let result = chunks.next(CHUNK);
            // `quinn-proto` notes what it has to tell the peer about it.
            let _ = chunks.finalize();
            let (data, fin) = match result {
                Ok(Some(chunk)) => (chunk.bytes, false),
                Ok(None) => (Bytes::new(), true),
                Err(ReadError::Blocked) => {
                    receive.has_data = false;
                    continue;
                }
                Err(ReadError::Reset(code)) => return Some(self.on_reset(stream_id, code)),
            };
            if fin {
                self.end_receive(stream_id);
            } else {
                self.queue_read(stream_id);
            }
            return Some(TransportInput::StreamData {
                stream_id,
                data,
                fin,
            });
        }
        None
    }

    fn on_reset(&mut self, stream_id: StreamId, code: VarInt) -> TransportInput {
        self.end_receive(stream_id);
        let code = ResetStreamErrorCode::new(code.into_inner());
        TransportInput::ResetStream { stream_id, code }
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

    /// How much data `quinn-proto` may hold that is not acknowledged yet.
    ///
    /// Data that is more important than other data under way gets more room.
    /// `quinn-proto` sends it first, so it must not wait here until the other data is
    /// through. After a loss that would take long.
    fn window(&self, is_urgent: bool) -> u64 {
        let window = self.connection.congestion_state().window();
        // After a loss it also holds what has to be sent again. A larger window does
        // not use a link better, but data gets too old in it.
        let window = window.saturating_add(window / 4);
        if is_urgent {
            window.saturating_mul(3)
        } else {
            window
        }
    }

    /// Whether less important data may still be under way.
    fn is_urgent(&self, level: (u8, u8)) -> bool {
        let after = (Bound::Excluded(level), Bound::Unbounded);
        let mut less_important = self.written_at.range(after);
        less_important.any(|(_, at)| *at + self.recently() > self.now)
    }

    fn recently(&self) -> Duration {
        3 * self.connection.rtt()
    }

    fn note_written(&mut self, level: (u8, u8)) {
        self.written_at.insert(level, self.now);
        if self.written_at.len() > 16 {
            let (now, recently) = (self.now, self.recently());
            self.written_at.retain(|_, at| *at + recently > now);
        }
    }

    /// As much as the network can take, the most important first.
    fn write(&mut self) {
        while let Some(stream_id) = self.writable.first() {
            let Some(send) = self.send_half(stream_id) else {
                return;
            };
            let priority = send.priority;
            if send.buffer.is_empty() {
                // Only the end is missing.
                send.fin = false;
                self.writable.remove(stream_id, &priority);
                self.finish(stream_id);
            } else {
                self.write_chunk(stream_id, priority);
            }
        }
    }

    fn finish(&mut self, stream_id: StreamId) {
        if let Some(stream) = self.streams.get(&stream_id)
            && let Err(error) = self.connection.send_stream(stream.id).finish()
        {
            log::debug!("{stream_id:?} cannot be finished: {error}");
        }
    }

    fn write_chunk(&mut self, stream_id: StreamId, priority: SendPriority) {
        let level = match priority {
            SendPriority::Data {
                subscriber,
                publisher,
                ..
            } => Some((subscriber, publisher)),
            _ => None,
        };
        let is_urgent = level.is_some_and(|level| self.is_urgent(level));
        // Control messages and requests are small and have no limit.
        let window = match level {
            Some(_) => self.window(is_urgent).saturating_add(AHEAD),
            None => u64::MAX,
        };
        let Some(stream) = self.streams.get_mut(&stream_id) else {
            return;
        };
        let Some(send) = &mut stream.send else {
            return;
        };
        // Headers are small, so there are often several pieces.
        let mut room = CHUNK;
        let mut chunks = Vec::new();
        for data in &send.buffer {
            chunks.push(data.slice(..data.len().min(room)));
            room = room.saturating_sub(data.len());
            if room == 0 {
                break;
            }
        }
        self.connection.set_send_window(window);
        let result = self
            .connection
            .send_stream(stream.id)
            .write_chunks(&mut chunks);
        let written = match result {
            Ok(written) => written.bytes,
            Err(WriteError::Blocked) => {
                send.is_blocked = true;
                0
            }
            Err(error) => {
                // The session will reset it.
                log::debug!("{stream_id:?} takes no data: {error}");
                send.buffer.clear();
                send.fin = false;
                0
            }
        };
        let mut left = written;
        while left > 0
            && let Some(data) = send.buffer.front_mut()
        {
            let len = data.len().min(left);
            data.advance(len);
            left -= len;
            if data.is_empty() {
                send.buffer.pop_front();
            }
        }
        send.written += written as u64;
        let total = send.written;
        if !send.has_work() {
            self.writable.remove(stream_id, &priority);
        }
        if written > 0 {
            self.writable.on_written(&priority, written);
            if let Some(level) = level {
                self.note_written(level);
                self.input(TransportInput::Written { stream_id, total });
            }
        }
    }

    fn set_priority(&mut self, stream_id: StreamId, new: SendPriority) {
        let Some(send) = self.send_half(stream_id) else {
            return;
        };
        let old = std::mem::replace(&mut send.priority, new);
        self.writable.close(stream_id, &old);
        self.writable.open(stream_id, &new);
        self.queue_write(stream_id);
        self.number_streams(&new);
    }

    /// For what `quinn-proto` has already.
    fn number_streams(&mut self, priority: &SendPriority) {
        for (stream_id, number) in self.writable.numbers(priority) {
            if let Some(stream) = self.streams.get_mut(&stream_id)
                && let Some(send) = &mut stream.send
                && send.number != number
            {
                send.number = number;
                let _ = self.connection.send_stream(stream.id).set_priority(number);
            }
        }
    }
}

impl SansIoConnection {
    // --- From and to the network

    /// From the `quinn_proto::Endpoint`, which sorts the packets by connection.
    pub(super) fn handle_event(&mut self, now: Instant, event: ConnectionEvent) {
        self.now = self.now.max(now);
        self.connection.handle_event(event);
    }

    /// For the `quinn_proto::Endpoint`.
    pub(super) fn poll_endpoint_event(&mut self) -> Option<EndpointEvent> {
        self.poll_connection();
        self.events.pop_front()
    }

    pub(super) fn poll_packet(&mut self) -> Option<Packet> {
        let mut contents = Vec::new();
        let transmit = self.connection.poll_transmit(self.now, 1, &mut contents)?;
        Some(to_packet(&transmit, contents))
    }

    pub(super) fn handle_timeout(&mut self, now: Instant) {
        self.now = self.now.max(now);
        self.connection.handle_timeout(self.now);
    }

    pub(super) fn poll_timeout(&mut self) -> Option<Instant> {
        self.connection.poll_timeout()
    }

    // --- To and from the session

    pub(super) fn poll_input(&mut self) -> Option<Timed<TransportInput>> {
        self.poll_connection();
        if self.is_over {
            self.inputs.clear();
            return None;
        }
        if self.inputs.is_empty() && self.end.is_none() && self.is_connected {
            self.write();
        }
        if let Some(input) = self.inputs.pop_front() {
            return Some(input);
        }
        let message = match self.read() {
            Some(input) => input,
            None => {
                let code = self.end.take()?;
                self.is_over = true;
                TransportInput::SessionEnd { code }
            }
        };
        Some(Timed::new(self.now, message))
    }

    pub(super) fn handle_action(&mut self, action: Timed<TransportAction>) {
        self.now = self.now.max(action.now);
        if self.is_over {
            return;
        }
        match action.message {
            TransportAction::CreateUniStream {
                stream_id,
                priority,
            } => self.create_stream(stream_id, Dir::Uni, priority),
            TransportAction::CreateBidiStream {
                stream_id,
                priority,
            } => self.create_stream(stream_id, Dir::Bi, priority),
            TransportAction::WriteStreamData {
                stream_id,
                data,
                fin,
            } => {
                if let Some(send) = self.send_half(stream_id) {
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
            } => self.set_priority(stream_id, priority),
            TransportAction::ResetStream { stream_id, code } => {
                if let Some(stream) = self.streams.get(&stream_id) {
                    let id = stream.id;
                    if self.end_send(stream_id) {
                        // An error: it has ended already.
                        let _ = self.connection.send_stream(id).reset(to_var_int(code.0));
                    }
                }
            }
            TransportAction::StopSending { stream_id, code } => {
                if let Some(stream) = self.streams.get(&stream_id) {
                    let id = stream.id;
                    if self.end_receive(stream_id) {
                        let _ = self.connection.recv_stream(id).stop(to_var_int(code.0));
                    }
                }
            }
            TransportAction::SetReadable { stream_id, enabled } => {
                if let Some(receive) = self.receive_half(stream_id) {
                    receive.is_enabled = enabled;
                    if enabled {
                        self.queue_read(stream_id);
                    }
                }
            }
            TransportAction::SendDatagram(data) => {
                // If there is no room, the oldest ones go. They are the least useful.
                if let Err(error) = self.connection.datagrams().send(data, true) {
                    log::debug!("a datagram was not sent: {error}");
                }
            }
            TransportAction::CloseSession { code, reason } => {
                self.is_over = true;
                self.connection
                    .close(self.now, to_var_int(code.0), Bytes::from(reason));
            }
            _ => log::error!("an action that this transport does not know"),
        }
    }

    // --- The end

    /// Without a session. With one, that closes it.
    pub(super) fn close(&mut self, now: Instant) {
        self.now = self.now.max(now);
        if !self.is_over {
            self.is_over = true;
            let code = to_var_int(SessionCloseErrorCode::NO_ERROR.0);
            self.connection.close(self.now, code, Bytes::new());
        }
    }

    /// The first reason counts. The session gets what is here before it learns of this.
    pub(super) fn lose(&mut self, error: TransportError, code: Option<SessionCloseErrorCode>) {
        if self.error.is_none() && !self.is_over {
            self.error = Some(error);
            self.end = Some(code);
        }
    }

    // --- The handshake

    pub(super) fn is_connected(&self) -> bool {
        self.is_connected
    }

    /// By ALPN. `None`: not yet, or none that we know.
    pub(super) fn version(&self) -> Option<Version> {
        let data = self.connection.crypto_session().handshake_data()?;
        let protocol = data.downcast::<HandshakeData>().ok()?.protocol?;
        Version::from_alpn(std::str::from_utf8(&protocol).ok()?)
    }

    #[cfg(test)]
    pub(super) fn has_streams(&self) -> bool {
        !self.streams.is_empty()
    }

    /// Known when the handshake is through.
    pub(super) fn supports_datagrams(&self) -> bool {
        self.supports_datagrams
    }
}

fn to_var_int(code: u64) -> VarInt {
    VarInt::from_u64(code).unwrap_or(VarInt::MAX)
}
