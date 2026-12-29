//! The adapter for native QUIC, on `quinn-proto`. It does no I/O either.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::convert::Infallible;
use std::net::SocketAddr;
use std::ops::Bound;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::{Buf, Bytes, BytesMut};
use moqp::{
    ResetStreamErrorCode, SendPriority, SessionCloseErrorCode, StreamId, Timed, TransportAction,
    TransportInput, TransportType, Version,
};
use quinn_proto::crypto::rustls::{
    HandshakeData, NoInitialCipherSuite, QuicClientConfig, QuicServerConfig,
};
use quinn_proto::{
    ClientConfig, ConnectError, ConnectionError, ConnectionHandle, DatagramEvent, Dir, Endpoint,
    IdleTimeout, Incoming, ReadError, ServerConfig, StreamEvent, Transmit, TransportConfig, VarInt,
    WriteError,
};

use super::{
    AdapterEvent, Connection, ConnectionEvent, EcnCodepoint, Packet, SessionId, Transport,
};
use crate::send_queue::SendQueue;

/// For the types of the configuration.
pub use quinn_proto;
pub use rustls;

/// All connections of one socket.
///
/// `quinn_proto` uses its number for a connection again. A `SessionId` is never used
/// again.
#[derive(Debug)]
pub struct QuinnTransport {
    now: Instant,
    endpoint: Endpoint,
    client: Option<ClientConfig>,
    session_ids: HashMap<ConnectionHandle, SessionId>,
    handles: HashMap<SessionId, ConnectionHandle>,
    next_session_id: u64,
    packets: VecDeque<Timed<Packet>>,
}

impl QuinnTransport {
    /// For a `MoQClient`. `config` comes from `client_config`.
    pub fn client(now: Instant, config: ClientConfig) -> Self {
        let endpoint = Endpoint::new(Arc::default(), None, false, None);
        Self::new(now, endpoint, Some(config))
    }

    /// For a `MoQServer`. `config` comes from `server_config`.
    pub fn server(now: Instant, config: ServerConfig) -> Self {
        let endpoint = Endpoint::new(Arc::default(), Some(Arc::new(config)), false, None);
        Self::new(now, endpoint, None)
    }

    /// With an endpoint that is configured in another way, for example so that it
    /// does the same on every run, or so that it looks for the path MTU. That needs a
    /// socket that does not let packets be fragmented.
    pub fn new(now: Instant, endpoint: Endpoint, client: Option<ClientConfig>) -> Self {
        Self {
            now,
            endpoint,
            client,
            session_ids: HashMap::new(),
            handles: HashMap::new(),
            next_session_id: 0,
            packets: VecDeque::new(),
        }
    }

    fn add(
        &mut self,
        handle: ConnectionHandle,
        connection: quinn_proto::Connection,
    ) -> (SessionId, QuinnConnection) {
        let session_id = SessionId(self.next_session_id);
        self.next_session_id += 1;
        self.session_ids.insert(handle, session_id);
        self.handles.insert(session_id, handle);
        (session_id, QuinnConnection::new(self.now, connection))
    }

    fn answer(&mut self, transmit: &Transmit, contents: Vec<u8>) {
        let packet = to_packet(transmit, contents);
        self.packets.push_back(Timed::new(self.now, packet));
    }
}

impl Transport for QuinnTransport {
    type Connection = QuinnConnection;
    type Incoming = Incoming;
    type ConnectError = ConnectError;

    fn connect(
        &mut self,
        now: Instant,
        remote: SocketAddr,
        server_name: &str,
    ) -> Result<(SessionId, QuinnConnection), ConnectError> {
        self.now = self.now.max(now);
        let config = self.client.clone();
        let config = config.ok_or(ConnectError::NoDefaultClientConfig)?;
        let connection = self.endpoint.connect(self.now, config, remote, server_name);
        let (handle, connection) = connection?;
        Ok(self.add(handle, connection))
    }

    fn handle_read(&mut self, packet: Timed<Packet>) -> Option<AdapterEvent<Self>> {
        self.now = self.now.max(packet.now);
        let Packet {
            remote,
            local_ip,
            ecn,
            contents,
        } = packet.message;
        let ecn = ecn.map(|ecn| match ecn {
            EcnCodepoint::Ect0 => quinn_proto::EcnCodepoint::Ect0,
            EcnCodepoint::Ect1 => quinn_proto::EcnCodepoint::Ect1,
            EcnCodepoint::Ce => quinn_proto::EcnCodepoint::Ce,
        });
        let data = BytesMut::from(&contents[..]);
        let mut answer = Vec::new();
        let event = self
            .endpoint
            .handle(self.now, remote, local_ip, ecn, data, &mut answer)?;
        match event {
            DatagramEvent::ConnectionEvent(handle, event) => {
                let session_id = self.session_ids.get(&handle)?;
                Some(AdapterEvent::Input(*session_id, event))
            }
            DatagramEvent::NewConnection(incoming) => Some(AdapterEvent::Incoming(incoming)),
            DatagramEvent::Response(transmit) => {
                self.answer(&transmit, answer);
                None
            }
        }
    }

    fn accept(&mut self, now: Instant, incoming: Incoming) -> Option<(SessionId, QuinnConnection)> {
        self.now = self.now.max(now);
        let mut answer = Vec::new();
        match self.endpoint.accept(incoming, self.now, &mut answer, None) {
            Ok((handle, connection)) => Some(self.add(handle, connection)),
            Err(error) => {
                log::debug!("a connection could not be accepted: {}", error.cause);
                if let Some(transmit) = error.response {
                    self.answer(&transmit, answer);
                }
                None
            }
        }
    }

    fn refuse(&mut self, now: Instant, incoming: Incoming) {
        self.now = self.now.max(now);
        let mut answer = Vec::new();
        let transmit = self.endpoint.refuse(incoming, &mut answer);
        self.answer(&transmit, answer);
    }

    fn handle_event(
        &mut self,
        session_id: SessionId,
        event: quinn_proto::EndpointEvent,
    ) -> Option<quinn_proto::ConnectionEvent> {
        let handle = *self.handles.get(&session_id)?;
        if event.is_drained() {
            // The next connection may get this number.
            self.handles.remove(&session_id);
            self.session_ids.remove(&handle);
        }
        self.endpoint.handle_event(handle, event)
    }

    fn poll_write(&mut self) -> Option<Timed<Packet>> {
        self.packets.pop_front()
    }

    fn close(&mut self) {
        self.endpoint.set_server_config(None);
    }
}

fn to_packet(transmit: &Transmit, contents: Vec<u8>) -> Packet {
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

/// One QUIC connection for one `MoQSession`.
///
/// `quinn-proto` sends in the order of a number for each stream, and that can only
/// come close to the order of MOQT. It also cannot take data back that has become too
/// old. So it gets only a little more than the network can take now. The rest waits
/// here, where the most important data can overtake it.
#[derive(Debug)]
pub struct QuinnConnection {
    now: Instant,
    connection: quinn_proto::Connection,
    is_connected: bool,
    supports_datagrams: bool,
    /// We have closed it, or the session knows that it has ended.
    is_over: bool,
    /// It has ended, but the session does not know yet: it gets the data first.
    end: Option<Option<SessionCloseErrorCode>>,
    error: Option<ConnectionError>,

    inputs: VecDeque<Timed<TransportInput>>,
    events: VecDeque<ConnectionEvent<quinn_proto::EndpointEvent>>,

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

impl QuinnConnection {
    pub fn new(now: Instant, connection: quinn_proto::Connection) -> Self {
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
    pub fn error(&self) -> Option<&ConnectionError> {
        self.error.as_ref()
    }

    /// For statistics.
    pub fn quinn(&self) -> &quinn_proto::Connection {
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
                    self.events.push_back(ConnectionEvent::Connected);
                }
                quinn_proto::Event::ConnectionLost { reason } => {
                    let code = match &reason {
                        ConnectionError::ApplicationClosed(close) => {
                            Some(SessionCloseErrorCode::new(close.error_code.into_inner()))
                        }
                        _ => None,
                    };
                    log::debug!("the connection has ended: {reason}");
                    self.error = Some(reason);
                    self.end = Some(code);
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
            self.events.push_back(ConnectionEvent::Adapter(event));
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

impl sansio::Protocol<Timed<quinn_proto::ConnectionEvent>, Timed<TransportAction>, ()>
    for QuinnConnection
{
    type Rout = Timed<TransportInput>;
    type Wout = Timed<Packet>;
    type Eout = ConnectionEvent<quinn_proto::EndpointEvent>;
    /// A connection that is lost is a `TransportInput::SessionEnd`.
    type Error = Infallible;
    type Time = Instant;

    /// From the `quinn_proto::Endpoint`, which sorts the packets by connection.
    fn handle_read(
        &mut self,
        event: Timed<quinn_proto::ConnectionEvent>,
    ) -> Result<(), Infallible> {
        self.now = self.now.max(event.now);
        self.connection.handle_event(event.message);
        Ok(())
    }

    /// To the session.
    fn poll_read(&mut self) -> Option<Timed<TransportInput>> {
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

    /// From the session.
    fn handle_write(&mut self, action: Timed<TransportAction>) -> Result<(), Infallible> {
        self.now = self.now.max(action.now);
        if self.is_over {
            return Ok(());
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
            _ => log::error!("an action that this adapter does not know"),
        }
        Ok(())
    }

    /// To the network.
    fn poll_write(&mut self) -> Option<Timed<Packet>> {
        let mut contents = Vec::new();
        let transmit = self.connection.poll_transmit(self.now, 1, &mut contents)?;
        let packet = to_packet(&transmit, contents);
        Some(Timed::new(self.now, packet))
    }

    fn poll_event(&mut self) -> Option<Self::Eout> {
        self.poll_connection();
        self.events.pop_front()
    }

    fn handle_timeout(&mut self, now: Instant) -> Result<(), Infallible> {
        self.now = self.now.max(now);
        self.connection.handle_timeout(self.now);
        Ok(())
    }

    fn poll_timeout(&mut self) -> Option<Instant> {
        self.connection.poll_timeout()
    }

    /// Without a session. With one, close that.
    fn close(&mut self, now: Instant) -> Result<(), Infallible> {
        self.now = self.now.max(now);
        if !self.is_over {
            self.is_over = true;
            let code = to_var_int(SessionCloseErrorCode::NO_ERROR.0);
            self.connection.close(self.now, code, Bytes::new());
        }
        Ok(())
    }
}

impl Connection for QuinnConnection {
    type Input = quinn_proto::ConnectionEvent;
    type ToAdapter = quinn_proto::EndpointEvent;

    fn transport_type(&self) -> TransportType {
        TransportType::Quic
    }

    /// By ALPN.
    fn version(&self) -> Option<Version> {
        let data = self.connection.crypto_session().handshake_data()?;
        let protocol = data.downcast::<HandshakeData>().ok()?.protocol?;
        Version::from_alpn(std::str::from_utf8(&protocol).ok()?)
    }

    fn supports_datagrams(&self) -> bool {
        self.supports_datagrams
    }

    fn error(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.error.as_ref().map(|error| error as _)
    }

    fn is_drained(&self) -> bool {
        self.connection.is_drained()
    }
}

fn to_var_int(code: u64) -> VarInt {
    VarInt::from_u64(code).unwrap_or(VarInt::MAX)
}

// --- Configuration

/// Streams of each kind that the peer can have open.
const MAX_STREAMS: u32 = 1024;

/// Received data of one stream that waits in `quinn-proto`.
const STREAM_WINDOW: u32 = 1 << 20;

/// The same for the whole connection. It is much more than the session holds itself,
/// so that streams that nobody reads do not hold up the control messages.
const RECEIVE_WINDOW: u32 = 128 << 20;

/// The settings of `quinn-proto` that suit MOQT. Change them before they go into
/// `client_config` or `server_config`. `send_window` has no effect.
pub fn transport_config() -> TransportConfig {
    let mut config = TransportConfig::default();
    config
        .max_concurrent_uni_streams(MAX_STREAMS.into())
        .max_concurrent_bidi_streams(MAX_STREAMS.into())
        .stream_receive_window(STREAM_WINDOW.into())
        .receive_window(RECEIVE_WINDOW.into())
        // A subscription can be silent for a long time.
        .keep_alive_interval(Some(Duration::from_secs(10)))
        .max_idle_timeout(Some(IdleTimeout::from(VarInt::from_u32(30_000))));
    config
}

fn alpn(versions: &[Version]) -> Vec<Vec<u8>> {
    let names = versions.iter().map(|version| version.alpn());
    names.map(|name| name.as_bytes().to_vec()).collect()
}

/// Offers these versions, by ALPN. The server chooses.
pub fn client_config(
    mut tls: rustls::ClientConfig,
    versions: &[Version],
    transport: TransportConfig,
) -> Result<ClientConfig, NoInitialCipherSuite> {
    tls.alpn_protocols = alpn(versions);
    let tls = QuicClientConfig::try_from(tls)?;
    let mut config = ClientConfig::new(Arc::new(tls));
    config.transport_config(Arc::new(transport));
    Ok(config)
}

/// Accepts these versions, by ALPN. If the client offers several, the first one
/// here wins.
pub fn server_config(
    mut tls: rustls::ServerConfig,
    versions: &[Version],
    transport: TransportConfig,
) -> Result<ServerConfig, NoInitialCipherSuite> {
    tls.alpn_protocols = alpn(versions);
    let tls = QuicServerConfig::try_from(tls)?;
    let mut config = ServerConfig::with_crypto(Arc::new(tls));
    config.transport_config(Arc::new(transport));
    Ok(config)
}

#[cfg(test)]
mod tests {
    use rustls::pki_types::PrivatePkcs8KeyDer;
    use sansio::Protocol;

    use super::*;

    fn adapters(now: Instant) -> (QuinnTransport, QuinnTransport) {
        let made = rcgen::generate_simple_self_signed(["relay.test".to_string()]).unwrap();
        let certificate = made.cert.der().clone();
        let key = PrivatePkcs8KeyDer::from(made.signing_key.serialize_der());
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());

        let mut roots = rustls::RootCertStore::empty();
        roots.add(certificate.clone()).unwrap();
        let tls = rustls::ClientConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let client = client_config(tls, Version::ALL, transport_config()).unwrap();

        let tls = rustls::ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![certificate], key.into())
            .unwrap();
        let server = server_config(tls, Version::ALL, transport_config()).unwrap();
        (
            QuinnTransport::client(now, client),
            QuinnTransport::server(now, server),
        )
    }

    fn address(last: u8) -> SocketAddr {
        SocketAddr::from(([192, 0, 2, last], 4433))
    }

    /// What the connection has for its adapter, and the answers.
    fn settle(
        adapter: &mut QuinnTransport,
        session_id: SessionId,
        connection: &mut QuinnConnection,
    ) {
        while let Some(event) = connection.poll_event() {
            if let ConnectionEvent::Adapter(event) = event
                && let Some(answer) = adapter.handle_event(session_id, event)
            {
                let Ok(()) = connection.handle_read(Timed::new(connection.now, answer));
            }
        }
    }

    #[test]
    fn a_session_id_is_never_used_again() {
        let mut now = Instant::now();
        let (mut client, _) = adapters(now);
        for round in 0..3 {
            let (session_id, mut connection) =
                client.connect(now, address(2), "relay.test").unwrap();
            assert_eq!(session_id, SessionId(round));
            // The library gives this connection the number of the last one.
            assert_eq!(client.handles[&session_id], ConnectionHandle(0));

            let Ok(()) = connection.close(now);
            while let Some(at) = connection.poll_timeout() {
                now = now.max(at);
                let Ok(()) = connection.handle_timeout(now);
                settle(&mut client, session_id, &mut connection);
            }
            assert!(connection.is_drained());
            assert!(client.handles.is_empty() && client.session_ids.is_empty());
        }
    }

    #[test]
    fn a_packet_of_an_unknown_quic_version_gets_an_answer() {
        let now = Instant::now();
        let (_, mut server) = adapters(now);
        let mut contents = vec![0xc0, 0x1a, 0x2a, 0x3a, 0x4a];
        for _ in 0..2 {
            contents.push(8); // A connection ID.
            contents.extend([7; 8]);
        }
        contents.resize(1200, 0);
        let packet = Packet::new(address(1), contents);
        assert!(server.handle_read(Timed::new(now, packet)).is_none());
        let answer = server.poll_write().unwrap().message;
        assert_eq!(answer.remote, address(1));
        assert_eq!(answer.contents[1..5], [0; 4], "version negotiation");
        assert!(server.poll_write().is_none());
    }

    struct Side {
        adapter: QuinnTransport,
        address: SocketAddr,
        connection: Option<(SessionId, QuinnConnection)>,
        inputs: Vec<TransportInput>,
    }

    impl Side {
        fn new(adapter: QuinnTransport, address: SocketAddr) -> Self {
            Self {
                adapter,
                address,
                connection: None,
                inputs: Vec::new(),
            }
        }

        fn action(&mut self, now: Instant, action: TransportAction) {
            let (_, connection) = self.connection.as_mut().unwrap();
            let Ok(()) = connection.handle_write(Timed::new(now, action));
        }

        fn receive(&mut self, now: Instant, packet: Packet) {
            match self.adapter.handle_read(Timed::new(now, packet)) {
                Some(AdapterEvent::Incoming(incoming)) => {
                    self.connection = self.adapter.accept(now, incoming);
                }
                Some(AdapterEvent::Input(_, input)) => {
                    let (_, connection) = self.connection.as_mut().unwrap();
                    let Ok(()) = connection.handle_read(Timed::new(now, input));
                }
                None => {}
            }
        }

        /// What it sends now.
        fn send(&mut self) -> Vec<Packet> {
            let Some((session_id, connection)) = &mut self.connection else {
                return Vec::new();
            };
            settle(&mut self.adapter, *session_id, connection);
            let inputs = std::iter::from_fn(|| connection.poll_read());
            self.inputs.extend(inputs.map(|input| input.message));
            let packets = std::iter::from_fn(|| connection.poll_write());
            let packets = packets.map(|packet| Packet {
                remote: self.address,
                ..packet.message
            });
            packets.collect()
        }
    }

    /// Until neither has anything to say.
    fn run(now: Instant, sides: &mut [Side; 2]) {
        loop {
            let packets = sides.each_mut().map(Side::send);
            if packets.iter().all(Vec::is_empty) {
                return;
            }
            let [a, b] = packets;
            let [first, second] = &mut *sides;
            a.into_iter().for_each(|packet| second.receive(now, packet));
            b.into_iter().for_each(|packet| first.receive(now, packet));
        }
    }

    fn connected(now: Instant) -> [Side; 2] {
        let (client, server) = adapters(now);
        let mut client = Side::new(client, address(1));
        client.connection = client.adapter.connect(now, address(2), "relay.test").ok();
        let mut sides = [client, Side::new(server, address(2))];
        run(now, &mut sides);
        sides
    }

    /// From the client. What each side calls it.
    fn open_stream(now: Instant, sides: &mut [Side; 2]) -> (StreamId, StreamId) {
        let ours = StreamId::Local(0);
        let priority = SendPriority::Request;
        let create = TransportAction::CreateBidiStream {
            stream_id: ours,
            priority,
        };
        sides[0].action(now, create);
        let write = TransportAction::WriteStreamData {
            stream_id: ours,
            data: Bytes::from_static(b"hello"),
            fin: false,
        };
        sides[0].action(now, write);
        run(now, sides);
        let inputs = std::mem::take(&mut sides[1].inputs);
        let new = inputs.iter().find_map(|input| match input {
            TransportInput::NewBidiStream { stream_id } => Some(*stream_id),
            _ => None,
        });
        (ours, new.unwrap())
    }

    /// In both directions of one stream, with the code.
    #[test]
    fn stop_sending_and_reset_reach_the_peer() {
        let now = Instant::now();
        let mut sides = connected(now);
        let (ours, theirs) = open_stream(now, &mut sides);
        sides[0].inputs.clear();
        let stop = |stream_id, code| TransportAction::StopSending {
            stream_id,
            code: ResetStreamErrorCode::new(code),
        };
        sides[1].action(now, stop(theirs, 0x42));
        run(now, &mut sides);
        let stopped = TransportInput::StopSending {
            stream_id: ours,
            code: ResetStreamErrorCode::new(0x42),
        };
        assert_eq!(sides[0].inputs, [stopped]);

        sides[1].inputs.clear();
        let reset = TransportAction::ResetStream {
            stream_id: theirs,
            code: ResetStreamErrorCode::new(0x43),
        };
        sides[0].inputs.clear();
        sides[1].action(now, reset);
        run(now, &mut sides);
        let reset = TransportInput::ResetStream {
            stream_id: ours,
            code: ResetStreamErrorCode::new(0x43),
        };
        assert_eq!(sides[0].inputs, [reset]);
    }

    /// The session acts before it hears that the peer has ended a stream.
    #[test]
    fn late_actions_do_no_harm() {
        let now = Instant::now();
        let mut sides = connected(now);
        let (ours, theirs) = open_stream(now, &mut sides);
        let code = ResetStreamErrorCode::new(1);
        let stop = |stream_id| TransportAction::StopSending { stream_id, code };
        let reset = |stream_id| TransportAction::ResetStream { stream_id, code };
        let write = |stream_id| TransportAction::WriteStreamData {
            stream_id,
            data: Bytes::from_static(b"more"),
            fin: true,
        };
        sides[1].action(now, stop(theirs));
        sides[1].action(now, reset(theirs));
        run(now, &mut sides);
        sides[1].inputs.clear();
        // Nobody wants this any more, and it does not arrive.
        sides[0].action(now, write(ours));
        run(now, &mut sides);
        for _ in 0..2 {
            sides[0].action(now, stop(ours));
            sides[0].action(now, reset(ours));
            sides[1].action(now, write(theirs));
            sides[1].action(now, reset(theirs));
        }
        run(now, &mut sides);
        let is_data = |input: &TransportInput| matches!(input, TransportInput::StreamData { .. });
        assert!(!sides[1].inputs.iter().any(is_data));
        for side in &sides {
            assert!(side.connection.as_ref().unwrap().1.streams.is_empty());
        }

        // The connection still works, until it is closed.
        let close = TransportAction::CloseSession {
            code: SessionCloseErrorCode::new(0x44),
            reason: "enough".to_owned(),
        };
        sides[0].action(now, close);
        sides[0].action(now, write(ours));
        sides[1].inputs.clear();
        run(now, &mut sides);
        let code = Some(SessionCloseErrorCode::new(0x44));
        assert_eq!(sides[1].inputs, [TransportInput::SessionEnd { code }]);
    }
}
