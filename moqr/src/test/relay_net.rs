//! A relay with sessions on both ends of each connection, and a transport between them that a
//! test controls.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::time::{Duration, Instant};

use bytes::Bytes;
use moqp::code::{PublishDoneStatusCode, RequestErrorCode, ResetStreamErrorCode};
use moqp::message::{ControlMessage, PublishDone, RequestUpdate, Setup};
use moqp::object::{BeginSubgroupOptions, DataStreamId, ObjectHeader, SubgroupIdFormat, TrackItem};
use moqp::parameter::RequestUpdateParameters;
use moqp::settings::MoQSettings;
use moqp::track::AbsoluteLocation;
use moqp::transport::{StreamId, TransportAction, TransportInput, TransportType};
use moqp::{Command, Error, Event, MoQSession, RequestId, Role, Timed, TrackData, Version};
use sansio::Protocol;

use crate::{MoQRelay, RelayAction, RelaySettings, SessionId, SessionMessage};

/// The streams of one side.
#[derive(Debug, Default)]
struct Direction {
    /// What the other side has not read yet, and whether it was the end.
    waiting: BTreeMap<StreamId, VecDeque<(Bytes, bool)>>,
    written: BTreeMap<StreamId, u64>,
    data_streams: BTreeSet<StreamId>,
    /// That the other side does not read now.
    paused: BTreeSet<StreamId>,
    /// Nobody reads data streams.
    is_stalled: bool,
    /// Everything else overtakes the messages of the requests. They wait.
    is_late: bool,
    is_closed: bool,
}

/// The same stream, seen from the other side.
fn mirrored(stream_id: StreamId) -> StreamId {
    match stream_id {
        StreamId::Local(id) => StreamId::Peer(id),
        StreamId::Peer(id) => StreamId::Local(id),
        other => other,
    }
}

fn input(session: &mut MoQSession, now: Instant, input: TransportInput) {
    session.handle_read(Timed::new(now, input)).unwrap();
}

/// Everything that one session wants to be sent. `true`: there was something.
fn transfer(
    from: &mut MoQSession,
    to: &mut MoQSession,
    there: &mut Direction,
    back: &mut Direction,
    now: Instant,
) -> bool {
    let mut has_moved = false;
    while let Some(action) = from.poll_write() {
        has_moved = true;
        if there.is_closed {
            continue;
        }
        match action.message {
            TransportAction::CreateUniStream { stream_id, .. } => {
                // The first one is the control stream.
                if stream_id != StreamId::Local(0) {
                    there.data_streams.insert(stream_id);
                }
                let stream_id = mirrored(stream_id);
                input(to, now, TransportInput::NewUniStream { stream_id });
            }
            TransportAction::CreateBidiStream { stream_id, .. } => {
                let stream_id = mirrored(stream_id);
                input(to, now, TransportInput::NewBidiStream { stream_id });
            }
            TransportAction::WriteStreamData {
                stream_id,
                data,
                fin,
            } => {
                let waiting = there.waiting.entry(stream_id).or_default();
                waiting.push_back((data, fin));
            }
            TransportAction::ResetStream { stream_id, code } => {
                there.waiting.remove(&stream_id);
                let stream_id = mirrored(stream_id);
                input(to, now, TransportInput::ResetStream { stream_id, code });
            }
            TransportAction::StopSending { stream_id, code } => {
                back.waiting.remove(&mirrored(stream_id));
                let stream_id = mirrored(stream_id);
                input(to, now, TransportInput::StopSending { stream_id, code });
            }
            TransportAction::SetReadable { stream_id, enabled } => {
                if enabled {
                    back.paused.remove(&mirrored(stream_id));
                } else {
                    back.paused.insert(mirrored(stream_id));
                }
            }
            TransportAction::SendDatagram(data) => input(to, now, TransportInput::Datagram(data)),
            TransportAction::CloseSession { code, .. } => {
                there.is_closed = true;
                back.is_closed = true;
                input(to, now, TransportInput::SessionEnd { code: Some(code) });
                input(from, now, TransportInput::SessionEnd { code: None });
            }
            _ => {}
        }
    }
    for stream_id in there.waiting.keys().copied().collect::<Vec<_>>() {
        let is_stalled = there.is_stalled && there.data_streams.contains(&stream_id);
        let is_request =
            stream_id != StreamId::Local(0) && !there.data_streams.contains(&stream_id);
        let is_late = there.is_late && is_request;
        if there.paused.contains(&stream_id) || is_stalled || is_late || there.is_closed {
            continue;
        }
        for (data, fin) in there.waiting.remove(&stream_id).unwrap_or_default() {
            has_moved = true;
            let total = there.written.entry(stream_id).or_default();
            *total += data.len() as u64;
            let total = *total;
            let data = TransportInput::StreamData {
                stream_id: mirrored(stream_id),
                data,
                fin,
            };
            input(to, now, data);
            input(from, now, TransportInput::Written { stream_id, total });
            if fin {
                input(from, now, TransportInput::Finished { stream_id });
            }
        }
    }
    has_moved
}

/// One connection: the session of the client, and that of the relay.
pub(super) struct Link {
    pub(super) client: MoQSession,
    server: MoQSession,
    to_client: Direction,
    to_server: Direction,
    pub(super) events: Vec<Event>,
    pub(super) data: Vec<TrackData>,
    next_request: u64,
    is_known: bool,
}

impl<T> SessionMessage<T> {
    fn map<U>(self, into: impl FnOnce(T) -> U) -> SessionMessage<U> {
        SessionMessage::new(self.session_id, into(self.message))
    }
}

/// The bytes of everything that waits, which is all but the cache.
pub(super) fn waiting_bytes(relay: &MoQRelay) -> usize {
    let backlog = relay.backlog();
    backlog.subgroup_bytes
        + backlog.datagram_bytes
        + backlog.refused_bytes
        + backlog.held_bytes
        + backlog.fetch_bytes
}

/// A hash over all that the relay tells its sessions, to compare two builds of it.
pub(super) struct Record {
    start: Instant,
    pub(super) hash: u64,
    pub(super) entries: u64,
}

impl Record {
    pub(super) fn new(start: Instant) -> Self {
        Self {
            start,
            hash: 0xCBF2_9CE4_8422_2325,
            entries: 0,
        }
    }

    /// FNV-1a, which is the same everywhere.
    fn add(&mut self, text: &str) {
        for byte in text.bytes() {
            self.hash = (self.hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01B3);
        }
    }

    fn note(&mut self, now: Instant, output: &impl std::fmt::Debug) {
        self.entries += 1;
        self.add(&format!("{:?} ", now - self.start));
        // An `Instant` is another one in each run.
        let text = format!("{output:?}");
        let mut parts = text.split("Instant {");
        self.add(parts.next().unwrap_or_default());
        for part in parts {
            self.add(part.split_once('}').map_or("", |(_, rest)| rest));
        }
    }
}

pub(super) struct Net {
    pub(super) relay: MoQRelay,
    pub(super) links: Vec<Link>,
    pub(super) now: Instant,
    /// It costs time, so only some tests keep one.
    pub(super) record: Option<Record>,
    max_cached_bytes: usize,
    /// The program asks for data before commands, which is the wrong order.
    pub(super) asks_data_first: bool,
}

impl Net {
    pub(super) fn new() -> Self {
        Self::with(RelaySettings::default())
    }

    pub(super) fn with(settings: RelaySettings) -> Self {
        let now = Instant::now();
        let max_cached_bytes = settings.cache.map_or(0, |cache| cache.max_cached_bytes);
        Self {
            relay: MoQRelay::new(now, settings),
            links: Vec::new(),
            now,
            record: None,
            max_cached_bytes,
            asks_data_first: false,
        }
    }

    pub(super) fn connect(&mut self, version: Version) -> usize {
        self.connect_with(version, MoQSettings::default())
    }

    /// `settings`: for the session of the relay.
    pub(super) fn connect_with(&mut self, version: Version, settings: MoQSettings) -> usize {
        let session = |role, settings| {
            let transport = TransportType::WebTransport;
            let setup = Setup::default();
            MoQSession::new(self.now, version, role, transport, setup, settings).unwrap()
        };
        let mut client = session(Role::Client, MoQSettings::default());
        let mut server = session(Role::Server, settings);
        for session in [&mut client, &mut server] {
            let additional = 1 << 20;
            input(
                session,
                self.now,
                TransportInput::MaxDatagramSize(Some(1200)),
            );
            input(
                session,
                self.now,
                TransportInput::UniStreamCredit { additional },
            );
            input(
                session,
                self.now,
                TransportInput::BidiStreamCredit { additional },
            );
        }
        self.links.push(Link {
            client,
            server,
            to_client: Direction::default(),
            to_server: Direction::default(),
            events: Vec::new(),
            data: Vec::new(),
            next_request: 0,
            is_known: true,
        });
        let link = self.links.len() - 1;
        assert_eq!(self.relay.add_session(), SessionId(link as u64));
        self.run();
        let events = std::mem::take(&mut self.links[link].events);
        assert!(matches!(&events[..], [Event::Setup(_)]), "{events:?}");
        link
    }

    /// Until nothing moves any more.
    pub(super) fn run(&mut self) {
        for round in 0.. {
            assert!(round < 10_000, "it does not come to rest");
            let mut has_moved = false;
            for (index, link) in self.links.iter_mut().enumerate() {
                let session_id = SessionId(index as u64);
                has_moved |= transfer(
                    &mut link.client,
                    &mut link.server,
                    &mut link.to_server,
                    &mut link.to_client,
                    self.now,
                );
                has_moved |= transfer(
                    &mut link.server,
                    &mut link.client,
                    &mut link.to_client,
                    &mut link.to_server,
                    self.now,
                );
                while let Some(event) = link.client.poll_event() {
                    link.events.push(event.message);
                }
                while let Some(data) = link.client.poll_read() {
                    link.data.push(data.message);
                }
                if !link.is_known {
                    continue;
                }
                self.relay.session_ready(session_id);
                loop {
                    if let Some(event) = link.server.poll_event() {
                        if let Event::Closed { .. } = event.message {
                            link.is_known = false;
                        }
                        let event = SessionMessage::new(session_id, event.message);
                        self.relay
                            .handle_event(Timed::new(self.now, event))
                            .unwrap();
                    } else if let Some(data) = link.server.poll_read() {
                        let data = SessionMessage::new(session_id, data.message);
                        self.relay.handle_read(Timed::new(self.now, data)).unwrap();
                    } else {
                        break;
                    }
                    has_moved = true;
                }
            }
            let (links, record) = (&mut self.links, &mut self.record);
            let mut run = |session_id: SessionId, action: Timed<RelayAction>| {
                has_moved = true;
                if let Some(record) = record {
                    record.note(action.now, &(session_id, &action.message));
                }
                let link = &mut links[session_id.0 as usize];
                assert!(link.is_known, "{action:?} for a session that is gone");
                match action.message {
                    RelayAction::Command(command) => {
                        link.server.handle_event(Timed::new(action.now, command))
                    }
                    RelayAction::Data(data) => {
                        link.server.handle_write(Timed::new(action.now, data))
                    }
                }
            };
            while self.asks_data_first {
                let action = match self.relay.poll_write() {
                    Some(data) => Some(data.message.map(RelayAction::Data)),
                    None => self.relay.poll_event().map(|command| {
                        let command = command.message;
                        command.map(RelayAction::Command)
                    }),
                };
                let Some(SessionMessage {
                    session_id,
                    message,
                }) = action
                else {
                    break;
                };
                if let Err(error) = run(session_id, Timed::new(self.now, message.clone())) {
                    self.relay.action_failed(session_id, message, error);
                }
            }
            // However few at a time, all of them come.
            while self.relay.flush(self.now, 7, &mut run) {}
            // Nobody may ever call it again.
            assert_eq!(self.relay.poll_action(), None);
            let cached = self.relay.cache().map_or(0, |cache| cache.cached_bytes());
            assert!(cached <= self.max_cached_bytes, "{cached}");
            // No item is forgotten, and none counts twice.
            let refused = self.relay.backlog().refused_bytes;
            let waiting = waiting_bytes(&self.relay) - refused;
            assert_eq!(waiting, self.relay.counted_bytes());
            if !has_moved {
                return;
            }
        }
    }

    /// Lets time pass, for everybody.
    pub(super) fn wait(&mut self, time: Duration) {
        self.now += time;
        self.relay.handle_timeout(self.now).unwrap();
        for link in &mut self.links {
            link.client.handle_timeout(self.now).unwrap();
            link.server.handle_timeout(self.now).unwrap();
        }
        self.run();
    }

    // --- What a client does

    pub(super) fn try_send(
        &mut self,
        link: usize,
        request_id: RequestId,
        message: ControlMessage,
    ) -> Result<(), Error> {
        let command = Command::Control {
            request_id,
            message,
        };
        let command = Timed::new(self.now, command);
        let result = self.links[link].client.handle_event(command);
        self.run();
        result
    }

    /// An answer, or something else for a request that is there.
    #[track_caller]
    pub(super) fn send(&mut self, link: usize, request_id: RequestId, message: ControlMessage) {
        self.try_send(link, request_id, message).unwrap();
    }

    pub(super) fn next_request(&mut self, link: usize) -> RequestId {
        self.links[link].next_request += 1;
        RequestId::Local(self.links[link].next_request)
    }

    #[track_caller]
    pub(super) fn request(&mut self, link: usize, message: ControlMessage) -> RequestId {
        let request_id = self.next_request(link);
        self.send(link, request_id, message);
        request_id
    }

    #[track_caller]
    pub(super) fn update(
        &mut self,
        link: usize,
        request_id: RequestId,
        params: RequestUpdateParameters,
    ) -> RequestId {
        let update = RequestUpdate::new(request_id, params);
        self.request(link, ControlMessage::RequestUpdate(update))
    }

    #[track_caller]
    pub(super) fn cancel(&mut self, link: usize, request_id: RequestId) {
        self.try_cancel(link, request_id).unwrap();
    }

    pub(super) fn try_cancel(&mut self, link: usize, request_id: RequestId) -> Result<(), Error> {
        let code = Some(ResetStreamErrorCode::CANCELLED);
        let command = Timed::new(self.now, Command::Cancel { request_id, code });
        let result = self.links[link].client.handle_event(command);
        self.run();
        result
    }

    /// Whatever has happened, nothing is left when all sessions are gone.
    #[track_caller]
    pub(super) fn finish(mut self) {
        for link in 0..self.links.len() {
            if self.links[link].is_known {
                self.disconnect(link);
            }
        }
        assert_eq!(self.relay.num_tracks(), 0);
        assert_eq!(waiting_bytes(&self.relay), 0);
        let left = self.relay.leftovers();
        assert!(left.is_empty(), "{left:?}");
    }

    pub(super) fn try_write(
        &mut self,
        link: usize,
        request_id: RequestId,
        item: TrackItem,
    ) -> Result<(), Error> {
        let data = Timed::new(self.now, TrackData::new(request_id, item));
        let result = self.links[link].client.handle_write(data);
        self.run();
        result
    }

    #[track_caller]
    pub(super) fn write(&mut self, link: usize, request_id: RequestId, item: TrackItem) {
        self.try_write(link, request_id, item).unwrap();
    }

    /// A whole group, as one subgroup. It says that nothing else is in the group.
    #[track_caller]
    pub(super) fn group(
        &mut self,
        link: usize,
        request_id: RequestId,
        group: u64,
        objects: &[&str],
    ) {
        let stream = DataStreamId::new(group);
        self.begin(link, request_id, stream, group);
        for (id, text) in objects.iter().enumerate() {
            self.object(link, request_id, stream, group, id as u64, text);
        }
        let end = TrackItem::EndOfSubgroup {
            data_stream_id: stream,
        };
        self.write(link, request_id, end);
    }

    #[track_caller]
    pub(super) fn begin(
        &mut self,
        link: usize,
        request_id: RequestId,
        stream: DataStreamId,
        group: u64,
    ) {
        let options = BeginSubgroupOptions::default()
            .with_contains_last_in_group(true)
            .with_begins_with_first_object(true);
        let begin = TrackItem::BeginSubgroup {
            data_stream_id: stream,
            group,
            subgroup: SubgroupIdFormat::Zero,
            priority: None,
            options,
        };
        self.write(link, request_id, begin);
    }

    #[track_caller]
    pub(super) fn object(
        &mut self,
        link: usize,
        request_id: RequestId,
        stream: DataStreamId,
        group: u64,
        id: u64,
        text: &str,
    ) {
        let header = ObjectHeader::new(group, id).with_subgroup(0);
        self.object_with(link, request_id, stream, header, text);
    }

    #[track_caller]
    pub(super) fn object_with(
        &mut self,
        link: usize,
        request_id: RequestId,
        stream: DataStreamId,
        header: ObjectHeader,
        text: &str,
    ) {
        let begin = TrackItem::BeginObject {
            data_stream_id: stream,
            header,
            length: text.len() as u64,
            at: self.now,
        };
        self.write(link, request_id, begin);
        if !text.is_empty() {
            let payload = TrackItem::ObjectPayload {
                data_stream_id: stream,
                payload: Bytes::copy_from_slice(text.as_bytes()),
            };
            self.write(link, request_id, payload);
        }
    }

    pub(super) fn end(&mut self, link: usize, request_id: RequestId, code: PublishDoneStatusCode) {
        let done = PublishDone::new(code, "bye");
        self.write(link, request_id, TrackItem::PublishDone(done));
    }

    /// Nobody reads the data streams that the relay sends to this client.
    pub(super) fn stall(&mut self, link: usize, is_stalled: bool) {
        self.links[link].to_client.is_stalled = is_stalled;
        self.run();
    }

    /// The client does not read what the relay says about its requests.
    pub(super) fn stop_reading_answers(&mut self, link: usize, is_stopped: bool) {
        self.links[link].to_client.is_late = is_stopped;
        self.run();
    }

    /// The answers of this client are late, but not its data.
    pub(super) fn delay_answers(&mut self, link: usize, is_late: bool) {
        self.links[link].to_server.is_late = is_late;
        self.run();
    }

    /// The connection is lost.
    pub(super) fn disconnect(&mut self, link: usize) {
        let link = &mut self.links[link];
        link.to_client.is_closed = true;
        link.to_server.is_closed = true;
        for session in [&mut link.client, &mut link.server] {
            input(session, self.now, TransportInput::SessionEnd { code: None });
        }
        self.run();
    }

    // --- What a client gets

    /// The messages since the last call, with their requests.
    pub(super) fn messages(&mut self, link: usize) -> Vec<(RequestId, ControlMessage)> {
        let mut messages = Vec::new();
        self.links[link].events.retain(|event| match event {
            Event::Control {
                request_id,
                message,
            } => {
                messages.push((*request_id, message.clone()));
                false
            }
            _ => true,
        });
        messages
    }

    /// The only message since the last call.
    #[track_caller]
    pub(super) fn message(&mut self, link: usize) -> (RequestId, ControlMessage) {
        let messages = self.messages(link);
        let [message] = &messages[..] else {
            panic!("{messages:?}");
        };
        message.clone()
    }

    #[track_caller]
    pub(super) fn error(&mut self, link: usize) -> RequestErrorCode {
        match self.message(link) {
            (_, ControlMessage::RequestError(error)) => error.error_code,
            other => panic!("{other:?}"),
        }
    }

    /// Whether the request has been cancelled since the last call.
    pub(super) fn is_cancelled(&mut self, link: usize, request_id: RequestId) -> bool {
        let events = &mut self.links[link].events;
        let before = events.len();
        events.retain(
            |event| !matches!(event, Event::Cancel { request_id: id, .. } if *id == request_id),
        );
        events.len() < before
    }

    /// What has come for this request: one text for each stream, in the order of the groups.
    pub(super) fn received(&self, link: usize, request_id: RequestId) -> Vec<String> {
        let mut streams = BTreeMap::<DataStreamId, String>::new();
        let mut order = Vec::new();
        let mut others = Vec::new();
        let data = self.links[link].data.iter();
        for data in data.filter(|data| data.request_id == request_id) {
            let stream = data.item.data_stream_id();
            let is_whole = |text: &String| text.starts_with(['f', 'F']);
            let text = stream.map(|id| {
                if !streams.contains_key(&id) {
                    order.push(id);
                }
                streams.entry(id).or_default()
            });
            let at = |end: &AbsoluteLocation| match end.object {
                u64::MAX => format!("{}.end", end.group),
                id => format!("{}.{id}", end.group),
            };
            match (&data.item, text) {
                (TrackItem::BeginSubgroup { group, .. }, Some(text)) => *text = format!("{group}:"),
                (TrackItem::BeginFetch { .. }, Some(text)) => *text = "fetch:".to_owned(),
                (TrackItem::BeginFill { .. }, Some(text)) => *text = "fill:".to_owned(),
                (TrackItem::BeginObject { header, .. }, Some(text)) if is_whole(text) => {
                    *text += &format!(" {}.{}", header.group, header.id);
                }
                (TrackItem::BeginObject { header, .. }, Some(text)) => {
                    *text += &format!(" {}", header.id);
                }
                (TrackItem::ObjectPayload { payload, .. }, Some(text)) => {
                    let payload = String::from_utf8_lossy(payload);
                    // Long ones are not for reading.
                    *text += &format!("={}", if payload.len() > 20 { "…" } else { &payload });
                }
                (TrackItem::EndOfNonExistentRange { end, .. }, Some(text)) => {
                    *text += &format!(" none-{}", at(end));
                }
                (TrackItem::EndOfUnknownRange { end, .. }, Some(text)) => {
                    *text += &format!(" unknown-{}", at(end));
                }
                (TrackItem::EndOfTimedOutRange { end, .. }, Some(text)) => {
                    *text += &format!(" late-{}", at(end));
                }
                (TrackItem::EndOfSubgroup { .. } | TrackItem::EndOfFetch { .. }, Some(text)) => {
                    *text += " end";
                }
                (TrackItem::Reset { code, .. }, Some(text)) => {
                    *text += &format!(" reset {}", code.name().unwrap_or("?"));
                }
                (TrackItem::Datagram { header, .. }, None) => {
                    others.push(format!("datagram {}.{}", header.group, header.id));
                }
                (TrackItem::PublishDone(done), None) => {
                    others.push(done.status_code.name().unwrap_or("?").to_owned());
                }
                (item, _) => panic!("{item:?}"),
            }
        }
        let texts = order.iter().filter_map(|id| streams.remove(id));
        texts.chain(others).collect()
    }
}
