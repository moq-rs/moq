//! Two sessions and a transport between them that a test controls: the order of
//! the streams, credit, the size of the pieces, acknowledgements and time.
//!
//! It also checks what every adapter relies on, at every step.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::time::{Duration, Instant};

use bytes::{BufMut, Bytes, BytesMut};
use sansio::Protocol;

use super::hex;
use crate::code::{
    PublishDoneStatusCode, RequestErrorCode, ResetStreamErrorCode, SessionCloseErrorCode,
};
use crate::filter::LocationFilter;
use crate::framer::{Frame, FrameType, StreamContext, parse_frame, parse_raw_frame, write_frame};
use crate::message::{
    ControlMessage, PublishDone, PublishRequest, RequestError, Setup, SubscribeNamespace,
    SubscribeOk, SubscribeRequest,
};
use crate::object::{
    BeginSubgroupOptions, DataStreamId, ObjectHeader, SubgroupIdFormat, TrackConsumer, TrackItem,
};
use crate::parameter::SubscribeParameters;
use crate::settings::MoQSettings;
use crate::track::{FullTrackName, TrackNamespace};
use crate::transport::{
    FlowControlState, SendPriority, StreamId, TransportAction, TransportInput, TransportType,
};
use crate::varint::{Cursor, write_varint};
use crate::{
    Command, Error, Event, MoQSession, Ready, RequestId, Role, SessionAt, Timed, TrackData, Version,
};

pub(super) const ROLES: [Role; 2] = [Role::Client, Role::Server];

pub(super) fn index(role: Role) -> usize {
    match role {
        Role::Client => 0,
        Role::Server => 1,
    }
}

pub(super) fn other(role: Role) -> Role {
    ROLES[1 - index(role)]
}

pub(super) fn encoded(version: Version, frame: Frame) -> Bytes {
    let mut buf = BytesMut::new();
    write_frame(&mut buf, version, StreamContext::None, frame).unwrap();
    buf.freeze()
}

pub(super) fn track(name: &str) -> FullTrackName {
    FullTrackName::new(TrackNamespace::new(["a"]), name.to_owned())
}

/// A request that the session refuses, without asking the application: nothing may have this
/// name (2.4.3).
pub(super) fn refused_request(version: Version, request_id: u64) -> Bytes {
    let subscribe_namespace = SubscribeNamespace::new(TrackNamespace::new(["."]));
    encoded(
        version,
        Frame::SubscribeNamespace {
            request_id,
            subscribe_namespace,
        },
    )
}

pub(super) fn raw_subscribe(version: Version, request_id: u64) -> Bytes {
    let subscribe = SubscribeRequest::new(track("b"));
    encoded(
        version,
        Frame::Subscribe {
            request_id,
            subscribe,
        },
    )
}

pub(super) fn raw_publish(version: Version, request_id: u64, track_alias: u64) -> Bytes {
    let publish = PublishRequest::new(track("b"));
    encoded(
        version,
        Frame::Publish {
            request_id,
            track_alias,
            publish,
        },
    )
}

// ---------------------------------------------------------------------------
// Requests

pub(super) const CANCELLED: ResetStreamErrorCode = ResetStreamErrorCode::CANCELLED;

pub(super) fn subscribe_to(name: &str) -> ControlMessage {
    ControlMessage::Subscribe(SubscribeRequest::new(track(name)))
}

pub(super) fn subscribe_ok() -> ControlMessage {
    ControlMessage::SubscribeOk(SubscribeOk::default())
}

pub(super) fn refused(code: RequestErrorCode) -> ControlMessage {
    ControlMessage::RequestError(RequestError::new(code, "no"))
}

pub(super) fn control(request_id: RequestId, message: ControlMessage) -> Event {
    Event::Control {
        request_id,
        message,
    }
}

/// The code of the REQUEST_ERROR that is the only event.
#[track_caller]
pub(super) fn rejected_with(events: &[Event], id: RequestId) -> RequestErrorCode {
    match events {
        [
            Event::Control {
                request_id,
                message: ControlMessage::RequestError(error),
            },
        ] if *request_id == id => error.error_code,
        events => panic!("{events:?}"),
    }
}

pub(super) fn encoded_on(
    version: Version,
    request: FrameType,
    update: bool,
    frame: Frame,
) -> Bytes {
    let mut buf = BytesMut::new();
    let context = StreamContext::Request { request, update };
    write_frame(&mut buf, version, context, frame).unwrap();
    buf.freeze()
}

#[track_caller]
pub(super) fn created(actions: &[TransportAction]) -> StreamId {
    match actions[0] {
        TransportAction::CreateBidiStream { stream_id, .. } => stream_id,
        ref action => panic!("{action:?}"),
    }
}

// ---------------------------------------------------------------------------
// Track data

pub(super) const A: DataStreamId = DataStreamId::new(1);
pub(super) const B: DataStreamId = DataStreamId::new(2);

pub(super) fn begin(data_stream_id: DataStreamId, group: u64) -> TrackItem {
    TrackItem::BeginSubgroup {
        data_stream_id,
        group,
        subgroup: SubgroupIdFormat::Zero,
        priority: None,
        options: BeginSubgroupOptions {
            contains_last_in_group: false,
            begins_with_first_object: true,
        },
    }
}

pub(super) fn object(
    data_stream_id: DataStreamId,
    group: u64,
    id: u64,
    length: u64,
    at: Instant,
) -> TrackItem {
    let header = ObjectHeader::new(group, id).with_subgroup(0);
    TrackItem::BeginObject {
        data_stream_id,
        header,
        length,
        at,
    }
}

pub(super) fn payload(data_stream_id: DataStreamId, payload: &[u8]) -> TrackItem {
    TrackItem::ObjectPayload {
        data_stream_id,
        payload: Bytes::copy_from_slice(payload),
    }
}

pub(super) fn end_of_subgroup(data_stream_id: DataStreamId) -> TrackItem {
    TrackItem::EndOfSubgroup { data_stream_id }
}

pub(super) fn datagram(group: u64, id: u64, payload: &str, at: Instant) -> TrackItem {
    TrackItem::Datagram {
        header: ObjectHeader::new(group, id),
        payload: Bytes::copy_from_slice(payload.as_bytes()),
        last_in_group: false,
        at,
    }
}

pub(super) fn track_ended() -> TrackItem {
    TrackItem::PublishDone(PublishDone::new(PublishDoneStatusCode::TRACK_ENDED, "bye"))
}

/// What one subscription has got, in a form that is easy to compare: one text
/// for each stream, sorted, because streams have no order among themselves.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Received {
    pub(super) streams: Vec<String>,
    pub(super) datagrams: Vec<String>,
    pub(super) done: Option<PublishDoneStatusCode>,
}

impl Received {
    pub(super) fn new(streams: &[&str], datagrams: &[&str]) -> Self {
        Self {
            streams: streams.iter().map(ToString::to_string).collect(),
            datagrams: datagrams.iter().map(ToString::to_string).collect(),
            done: None,
        }
    }

    pub(super) fn done(mut self, done: PublishDoneStatusCode) -> Self {
        self.done = Some(done);
        self
    }

    pub(super) fn of(data: &[TrackData], request_id: RequestId) -> Self {
        let mut streams = BTreeMap::<DataStreamId, String>::new();
        let mut received = Self::default();
        for data in data.iter().filter(|data| data.request_id == request_id) {
            let stream = data.item.data_stream_id();
            let text = stream.map(|id| streams.entry(id).or_default());
            match (&data.item, text) {
                (TrackItem::BeginSubgroup { group, .. }, Some(text)) => {
                    *text += &format!("group {group}:");
                }
                (TrackItem::BeginFill { update, .. }, Some(text)) => {
                    *text += "fill";
                    if let Some(update) = update {
                        *text += &format!(" of {update:?}");
                    }
                    *text += ":";
                }
                (TrackItem::BeginFetch { .. }, Some(text)) => *text += "fetch:",
                (TrackItem::BeginObject { header, length, .. }, Some(text))
                    if text.starts_with('f') =>
                {
                    *text += &format!(" {}.{}/{length}", header.group, header.id);
                }
                (TrackItem::EndOfNonExistentRange { end, .. }, Some(text)) => {
                    *text += &format!(" none to {}.{}", end.group, end.object);
                }
                (TrackItem::EndOfUnknownRange { end, .. }, Some(text)) => {
                    *text += &format!(" unknown to {}.{}", end.group, end.object);
                }
                (TrackItem::EndOfTimedOutRange { end, .. }, Some(text)) => {
                    *text += &format!(" late to {}.{}", end.group, end.object);
                }
                (TrackItem::BeginObject { header, length, .. }, Some(text)) => {
                    *text += &format!(" {}/{length}", header.id);
                }
                (TrackItem::ObjectPayload { payload, .. }, Some(text)) => {
                    *text += &format!(" {}", String::from_utf8_lossy(payload));
                }
                (TrackItem::EndOfSubgroup { .. } | TrackItem::EndOfFetch { .. }, Some(text)) => {
                    *text += " end"
                }
                (TrackItem::Reset { code, .. }, Some(text)) => {
                    *text += &format!(" reset {}", code.0);
                }
                (
                    TrackItem::Datagram {
                        header, payload, ..
                    },
                    None,
                ) => {
                    let payload = String::from_utf8_lossy(payload);
                    let text = format!("{}/{} {payload}", header.group, header.id);
                    received.datagrams.push(text);
                }
                (TrackItem::PublishDone(done), None) => received.done = Some(done.status_code),
                (item, _) => panic!("{item:?}"),
            }
        }
        received.streams = streams.into_values().collect();
        received.streams.sort();
        received.datagrams.sort();
        received
    }
}

// ---------------------------------------------------------------------------
// What always holds

/// Checks what an application relies on, from what it does and what it gets.
/// Each request and each data stream has one end, and nothing comes behind it.
#[derive(Debug, Default)]
struct Invariants {
    open: BTreeMap<RequestId, Kind>,
    /// That we send.
    sending: BTreeSet<(RequestId, DataStreamId)>,
    /// Those of them that we may write to.
    unblocked: BTreeSet<(RequestId, DataStreamId)>,
    /// That we receive, and the payload bytes that are still to come.
    receiving: BTreeMap<(RequestId, DataStreamId), u64>,
    /// FETCHes that have their answer, and those whose stream has ended.
    answered: BTreeSet<RequestId>,
    data_ended: BTreeSet<RequestId>,
    /// The application takes the events of a request apart from its data, so it may see the end of
    /// the data first.
    takes_apart: bool,
    /// The application does things although it has not asked for events. So it may have ended what
    /// they are about. These are the requests.
    ended: Option<BTreeSet<RequestId>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    /// We are the publisher.
    Publisher,
    Subscriber,
    Update,
    /// We asked.
    Fetch,
    /// The peer asked.
    ServedFetch,
    /// From either side, as are those that follow.
    TrackStatus,
    PublishNamespace,
    SubscribeNamespace,
    SubscribeTracks,
}

impl Invariants {
    fn start(&mut self, request_id: RequestId, kind: Kind) {
        let before = self.open.insert(request_id, kind);
        assert_eq!(before, None, "{request_id:?} is there twice");
    }

    #[track_caller]
    fn end(&mut self, request_id: RequestId) {
        let kind = self.open.remove(&request_id);
        assert!(kind.is_some(), "{request_id:?} has ended before");
        if let Some(ended) = &mut self.ended {
            ended.insert(request_id);
        }
        self.answered.remove(&request_id);
        self.data_ended.remove(&request_id);
        let of_request = |(id, _): &(RequestId, _)| *id == request_id;
        assert!(!self.sending.iter().any(of_request), "a stream is open");
        assert!(!self.receiving.keys().any(of_request), "a stream is open");
    }

    /// A FETCH is over when it has both.
    #[track_caller]
    fn answer_fetch(&mut self, request_id: RequestId) {
        assert!(self.answered.insert(request_id), "a second answer");
        if self.data_ended.contains(&request_id) {
            self.end(request_id);
        }
    }

    /// Fills and subgroups do not end their request.
    #[track_caller]
    fn end_data(&mut self, request_id: RequestId) {
        if let Some(Kind::Fetch | Kind::ServedFetch) = self.open.get(&request_id) {
            assert!(self.data_ended.insert(request_id), "a second stream");
            if self.answered.contains(&request_id) {
                self.end(request_id);
            }
        }
    }

    /// The application ended it, so nothing more has to come.
    fn end_by_us(&mut self, request_id: RequestId) {
        self.sending.retain(|(id, _)| *id != request_id);
        self.receiving.retain(|(id, _), _| *id != request_id);
        self.end(request_id);
    }

    fn on_command(&mut self, command: &Command) {
        match command {
            Command::Control {
                request_id,
                message,
            } => match message {
                ControlMessage::Subscribe(_) => self.start(*request_id, Kind::Subscriber),
                ControlMessage::Publish(_) => self.start(*request_id, Kind::Publisher),
                ControlMessage::RequestUpdate(_) => self.start(*request_id, Kind::Update),
                ControlMessage::Fetch(_) => self.start(*request_id, Kind::Fetch),
                ControlMessage::TrackStatus(_) => self.start(*request_id, Kind::TrackStatus),
                ControlMessage::PublishNamespace(_) => {
                    self.start(*request_id, Kind::PublishNamespace);
                }
                ControlMessage::SubscribeNamespace(_) => {
                    self.start(*request_id, Kind::SubscribeNamespace);
                }
                ControlMessage::SubscribeTracks(_) => {
                    self.start(*request_id, Kind::SubscribeTracks);
                }
                ControlMessage::FetchOk(_) => self.answer_fetch(*request_id),
                ControlMessage::RequestUpdateOk(_) | ControlMessage::TrackStatusOk(_) => {
                    self.end(*request_id);
                }
                ControlMessage::RequestError(_) => self.end_by_us(*request_id),
                _ => assert!(self.open.contains_key(request_id)),
            },
            Command::Cancel { request_id, .. } => self.end_by_us(*request_id),
            _ => {}
        }
    }

    /// The application cannot expect this, but it has not asked in time.
    fn is_late(&self, event: &Event) -> bool {
        let request_id = match event {
            Event::Control {
                message: ControlMessage::RequestUpdate(update),
                ..
            } => update.existing_request_id,
            Event::Control { request_id, .. } | Event::Cancel { request_id, .. } => *request_id,
            Event::DeliveryCancelled {
                request_id,
                data_stream_id,
                ..
            } => return !self.sending.contains(&(*request_id, *data_stream_id)),
            _ => return false,
        };
        let ended = self.ended.as_ref();
        ended.is_some_and(|ended| ended.contains(&request_id))
    }

    fn on_event(&mut self, event: &Event) {
        if self.ended.is_some() && self.is_late(event) {
            return;
        }
        match event {
            Event::Control {
                request_id,
                message,
            } => match message {
                ControlMessage::Subscribe(_) => self.start(*request_id, Kind::Publisher),
                ControlMessage::Publish(_) => self.start(*request_id, Kind::Subscriber),
                ControlMessage::RequestUpdate(update) => {
                    assert!(self.open.contains_key(&update.existing_request_id));
                    self.start(*request_id, Kind::Update);
                }
                ControlMessage::Fetch(_) => self.start(*request_id, Kind::ServedFetch),
                ControlMessage::TrackStatus(_) => self.start(*request_id, Kind::TrackStatus),
                ControlMessage::PublishNamespace(_) => {
                    self.start(*request_id, Kind::PublishNamespace);
                }
                ControlMessage::SubscribeNamespace(_) => {
                    self.start(*request_id, Kind::SubscribeNamespace);
                }
                ControlMessage::SubscribeTracks(_) => {
                    self.start(*request_id, Kind::SubscribeTracks);
                }
                ControlMessage::FetchOk(_) => self.answer_fetch(*request_id),
                ControlMessage::RequestUpdateOk(_) | ControlMessage::TrackStatusOk(_) => {
                    self.end(*request_id);
                }
                ControlMessage::RequestError(_) => {
                    // It ends the stream of a FETCH too.
                    if self.open.get(request_id) == Some(&Kind::Fetch) {
                        self.receiving.retain(|(id, _), _| id != request_id);
                    }
                    self.end(*request_id);
                }
                ControlMessage::SubscribeOk(_)
                | ControlMessage::Goaway(_)
                | ControlMessage::PublishStateNotify(_)
                    if self.takes_apart => {}
                _ => assert!(self.open.contains_key(request_id), "{event:?}"),
            },
            Event::Cancel { request_id, .. } => self.end(*request_id),
            Event::FlowControl {
                request_id,
                data_stream_id,
                state,
            } => {
                // The application may have ended the stream since then.
                let stream = (*request_id, *data_stream_id);
                if self.sending.contains(&stream) {
                    let has_changed = match state {
                        FlowControlState::Unblocked => self.unblocked.insert(stream),
                        FlowControlState::Blocked => self.unblocked.remove(&stream),
                    };
                    assert!(has_changed, "{event:?} says nothing new");
                }
            }
            Event::DeliveryCancelled {
                request_id,
                data_stream_id,
                ..
            } => {
                let was_open = self.sending.remove(&(*request_id, *data_stream_id));
                assert!(was_open, "{event:?} for a stream that has ended");
                self.end_data(*request_id);
            }
            Event::Closed { .. } => {
                // An update that we have not answered ends with its request.
                let is_left = |(id, kind): &(&RequestId, &Kind)| {
                    **kind != Kind::Update || matches!(id, RequestId::Local(_))
                };
                let left: Vec<_> = self.open.iter().filter(is_left).collect();
                assert!(left.is_empty(), "no end for {left:?}");
                assert!(self.sending.is_empty() && self.receiving.is_empty());
            }
            _ => {}
        }
    }

    fn on_write(&mut self, data: &TrackData) {
        let request_id = data.request_id;
        match &data.item {
            TrackItem::BeginSubgroup { data_stream_id, .. }
            | TrackItem::BeginFill { data_stream_id, .. }
            | TrackItem::BeginFetch { data_stream_id } => {
                self.sending.insert((request_id, *data_stream_id));
                self.unblocked.remove(&(request_id, *data_stream_id));
            }
            TrackItem::EndOfSubgroup { data_stream_id }
            | TrackItem::EndOfFetch { data_stream_id }
            | TrackItem::Reset { data_stream_id, .. } => {
                // It may have been cancelled, and then the write did nothing.
                if self.sending.remove(&(request_id, *data_stream_id)) {
                    self.end_data(request_id);
                }
            }
            TrackItem::PublishDone(_) => {
                // Its streams go on until they end.
                self.open.remove(&request_id);
                if let Some(ended) = &mut self.ended {
                    ended.insert(request_id);
                }
            }
            _ => {}
        }
    }

    fn on_read(&mut self, data: &TrackData) {
        let request_id = data.request_id;
        let kind = self.open.get(&request_id);
        let is_open = matches!(kind, Some(Kind::Subscriber | Kind::Fetch));
        assert!(is_open, "{data:?} after the end");
        let stream = data.item.data_stream_id().map(|id| (request_id, id));
        match (&data.item, stream) {
            (
                TrackItem::BeginSubgroup { .. }
                | TrackItem::BeginFill { .. }
                | TrackItem::BeginFetch { .. },
                Some(stream),
            ) => {
                let is_fetch = matches!(data.item, TrackItem::BeginFetch { .. });
                assert_eq!(kind == Some(&Kind::Fetch), is_fetch, "{data:?}");
                let before = self.receiving.insert(stream, 0);
                assert_eq!(before, None, "{data:?} is there twice");
            }
            (TrackItem::BeginObject { length, .. }, Some(stream)) => {
                assert_eq!(self.receiving.insert(stream, *length), Some(0), "{data:?}");
            }
            (TrackItem::ObjectPayload { payload, .. }, Some(stream)) => {
                let missing = self.receiving.get_mut(&stream).expect("not begun");
                *missing = missing.checked_sub(payload.len() as u64).unwrap();
            }
            (
                TrackItem::EndOfNonExistentRange { .. }
                | TrackItem::EndOfUnknownRange { .. }
                | TrackItem::EndOfTimedOutRange { .. },
                Some(stream),
            ) => assert_eq!(self.receiving.get(&stream), Some(&0), "{data:?}"),
            (TrackItem::EndOfSubgroup { .. } | TrackItem::EndOfFetch { .. }, Some(stream)) => {
                assert_eq!(self.receiving.remove(&stream), Some(0), "{data:?}");
                self.end_data(request_id);
            }
            (TrackItem::Reset { .. }, Some(stream)) => {
                assert!(self.receiving.remove(&stream).is_some(), "{data:?}");
                self.end_data(request_id);
            }
            (TrackItem::Datagram { .. }, _) => {}
            (TrackItem::PublishDone(_), _) => self.end(request_id),
            _ => panic!("{data:?} was not asked for"),
        }
    }
}

// ---------------------------------------------------------------------------
// Which step comes next

/// Makes the choices of one run. `Orders` goes through all of them.
#[derive(Debug, Default)]
pub(super) struct Choices {
    script: Vec<usize>,
    /// What was chosen, and out of how many.
    made: Vec<(usize, usize)>,
    /// Choose at random, from this state.
    random: Option<u64>,
}

impl Choices {
    pub(super) fn random(seed: u64) -> Self {
        Self {
            random: Some(seed | 1),
            ..Self::default()
        }
    }

    pub(super) fn next(&mut self, count: usize) -> usize {
        assert!(count > 0);
        if let Some(state) = &mut self.random {
            *state ^= *state << 13;
            *state ^= *state >> 7;
            *state ^= *state << 17;
            return (*state % count as u64) as usize;
        }
        let choice = self.script.get(self.made.len()).copied().unwrap_or(0);
        self.made.push((choice, count));
        choice
    }
}

/// Runs a test once for every sequence of choices. Returns how many there were.
pub(super) fn for_every_order(mut test: impl FnMut(&mut Choices)) -> usize {
    let mut choices = Choices::default();
    for run in 1.. {
        assert!(run < 200_000, "too many orders for one test");
        test(&mut choices);
        // The last choice that has another value takes it; what follows restarts.
        let mut made = std::mem::take(&mut choices.made);
        while made
            .last()
            .is_some_and(|(choice, count)| choice + 1 == *count)
        {
            made.pop();
        }
        let Some((last, _)) = made.last_mut() else {
            return run;
        };
        *last += 1;
        choices.script = made.iter().map(|(choice, _)| *choice).collect();
    }
    unreachable!()
}

/// For tests that have too many orders to try all.
pub(super) fn for_random_orders(count: u64, mut test: impl FnMut(&mut Choices)) {
    for seed in 1..=count {
        test(&mut Choices::random(
            seed.wrapping_mul(0x9E37_79B9_7F4A_7C15),
        ));
    }
}

// ---------------------------------------------------------------------------
// One side

#[derive(Debug)]
pub(super) struct Endpoint {
    pub(super) session: MoQSession,
    /// All but the optional ones, which are in `optional`.
    pub(super) events: Vec<Event>,
    pub(super) optional: Vec<Event>,
    /// What we asked the transport to close with.
    pub(super) close: Option<(SessionCloseErrorCode, String)>,
    pub(super) uni_credit: u64,
    pub(super) bidi_credit: u64,
    /// What the application has read.
    pub(super) data: Vec<TrackData>,
    /// `false`: the application does not call `poll_read`.
    pub(super) reads: bool,
    /// `false`: the application does not ask for events either.
    takes_events: bool,
    invariants: Invariants,
    last_output: Instant,
    last_data: Instant,
    /// Takes what waits in any order, one at a time. `None`: as a driver does.
    pub(super) drain: Option<Choices>,
    /// Takes the output of each request apart, in any order.
    by_request: Option<ByRequest>,
    /// Of all that came out.
    pub(super) record: Option<Record>,
}

/// An application in which each request has an owner.
#[derive(Debug)]
struct ByRequest {
    order: Choices,
    /// Who was told that there is something. Each of them takes what is its own at some time.
    ready: BTreeSet<Ready>,
}

impl ByRequest {
    fn new(order: Choices) -> Self {
        Self {
            order,
            ready: BTreeSet::new(),
        }
    }
}

/// A hash over all output of a session, to compare two builds of it. It costs time, so only some
/// tests keep one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Record {
    start: Instant,
    hash: u64,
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

    pub(super) fn hash(&self) -> u64 {
        self.hash
    }

    /// FNV-1a, which is the same everywhere.
    fn add(&mut self, text: &str) {
        for byte in text.bytes() {
            self.hash = (self.hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01B3);
        }
    }

    fn note(&mut self, now: Option<Instant>, output: &impl std::fmt::Debug) {
        self.entries += 1;
        let since = now.map(|now| now - self.start);
        self.add(&format!("{since:?} "));
        // An `Instant` is another one in each run.
        let text = format!("{output:?}");
        let mut parts = text.split("Instant {");
        self.add(parts.next().unwrap_or_default());
        for part in parts {
            self.add(part.split_once('}').map_or("", |(_, rest)| rest));
        }
    }

    fn note_data(&mut self, data: &Timed<TrackData>) {
        if let TrackItem::BeginObject { at, .. } | TrackItem::Datagram { at, .. } =
            &data.message.item
        {
            // Some are older than the session.
            let age = data.now.saturating_duration_since(*at);
            self.add(&format!("{age:?}"));
        }
        self.note(Some(data.now), &data.message);
    }
}

impl Endpoint {
    pub(super) fn new(session: MoQSession, now: Instant) -> Self {
        Self {
            session,
            events: Vec::new(),
            optional: Vec::new(),
            close: None,
            uni_credit: 0,
            bidi_credit: 0,
            data: Vec::new(),
            reads: true,
            takes_events: true,
            invariants: Invariants::default(),
            last_output: now,
            last_data: now,
            drain: None,
            by_request: None,
            record: None,
        }
    }

    /// Each request has an owner that takes its output.
    pub(super) fn take_by_request(&mut self, order: Choices) {
        self.by_request = Some(ByRequest::new(order));
        self.invariants.takes_apart = true;
    }

    pub(super) fn closed(&self) -> Option<(SessionCloseErrorCode, bool)> {
        match self.events.last() {
            Some(Event::Closed { code, by_peer }) => Some((*code, *by_peer)),
            _ => None,
        }
    }

    fn check_time(&mut self, now: Instant, present: Instant) {
        let is_in_order = self.invariants.takes_apart || self.last_output <= now;
        assert!(is_in_order && now <= present, "{now:?}");
        self.last_output = now;
    }

    /// Requests and updates that the application has to do with.
    pub(super) fn open(&self) -> Vec<(RequestId, Kind)> {
        let open = self.invariants.open.iter();
        open.map(|(id, kind)| (*id, *kind)).collect()
    }

    pub(super) fn is_unblocked(&self, request_id: RequestId, stream: DataStreamId) -> bool {
        self.invariants.unblocked.contains(&(request_id, stream))
    }

    /// Streams that the application has not ended.
    pub(super) fn sending(&self) -> Vec<(RequestId, DataStreamId)> {
        self.invariants.sending.iter().copied().collect()
    }

    pub(super) fn command(&mut self, now: Instant, command: Command) -> Result<(), Error> {
        let result = self.session.handle_event(Timed::new(now, command.clone()));
        if let Some(record) = &mut self.record {
            record.note(None, &result);
        }
        if result.is_ok() {
            self.invariants.on_command(&command);
        }
        result
    }

    pub(super) fn write(&mut self, now: Instant, data: TrackData) -> Result<(), Error> {
        let TrackData { request_id, item } = data.clone();
        let result = self.session.at(now).consume(request_id, item);
        if let Some(record) = &mut self.record {
            record.note(None, &result);
        }
        if result.is_ok() {
            self.invariants.on_write(&data);
        }
        result
    }

    /// Everything that waits, in the order in which a driver takes it. Actions
    /// are returned, the rest is in the fields.
    pub(super) fn poll(&mut self, present: Instant) -> Vec<TransportAction> {
        let mut actions = Vec::new();
        if let Some(mut order) = self.drain.take() {
            self.poll_in_any_order(present, &mut actions, &mut order);
            self.drain = Some(order);
        } else if let Some(mut owners) = self.by_request.take() {
            self.poll_by_request(present, &mut actions, &mut owners);
            self.by_request = Some(owners);
        } else {
            loop {
                let mut is_idle = true;
                while self.poll_action(present, &mut actions) {
                    is_idle = false;
                }
                while self.poll_event(present) {
                    is_idle = false;
                }
                while self.poll_data(present) {
                    is_idle = false;
                }
                if is_idle {
                    break;
                }
            }
        }
        self.session.check_counters();
        if let Some(record) = &mut self.record {
            record.note(self.session.poll_timeout(), &"timeout");
        }
        actions
    }

    /// Until all three have nothing more, whoever was asked last.
    fn poll_in_any_order(
        &mut self,
        present: Instant,
        actions: &mut Vec<TransportAction>,
        order: &mut Choices,
    ) {
        let mut idle = [false; 3];
        while idle != [true; 3] {
            let plane = order.next(3);
            let has_more = match plane {
                0 => self.poll_action(present, actions),
                1 => self.poll_event(present),
                _ => self.poll_data(present),
            };
            if has_more {
                idle = [false; 3];
            }
            idle[plane] = !has_more;
        }
    }

    /// Until nobody has anything left to take.
    fn poll_by_request(
        &mut self,
        present: Instant,
        actions: &mut Vec<TransportAction>,
        owners: &mut ByRequest,
    ) {
        loop {
            while self.poll_action(present, actions) {}
            assert!(!self.session.has_actions());
            owners
                .ready
                .extend(std::iter::from_fn(|| self.session.poll_ready()));
            let can_take = |ready: &&Ready| match ready {
                Ready::Data(_) => self.reads,
                _ => self.takes_events,
            };
            let ready: Vec<_> = owners.ready.iter().filter(can_take).copied().collect();
            if ready.is_empty() {
                break;
            }
            let next = ready[owners.order.next(ready.len())];
            let event = match next {
                Ready::Request => self.session.poll_request(),
                Ready::SessionEvent => self.session.poll_session_event(),
                Ready::Signal(request_id) => self.session.poll_request_event(request_id),
                Ready::Update(request_id) => self.session.poll_request_update(request_id),
                Ready::Data(request_id) => {
                    match self.session.poll_request_data(request_id) {
                        Some(data) => self.take_data(data, present),
                        None => assert!(owners.ready.remove(&next)),
                    }
                    continue;
                }
            };
            match event {
                Some(event) => self.take_event(event, present),
                None => assert!(owners.ready.remove(&next)),
            }
        }
        // Nobody was forgotten. What the others do not read does not hold back the end.
        if self.reads && self.takes_events && self.closed().is_none() {
            assert_eq!(self.session.poll_read(), None);
            let last = self.session.poll_event();
            assert_eq!(
                last.as_ref().map(|it| &it.message),
                self.session.closed().as_ref()
            );
            if let Some(last) = last {
                self.take_event(last, present);
            }
        }
    }

    fn poll_event(&mut self, present: Instant) -> bool {
        if !self.takes_events {
            return false;
        }
        let Some(event) = self.session.poll_event() else {
            return false;
        };
        self.take_event(event, present);
        true
    }

    fn take_event(&mut self, event: Timed<Event>, present: Instant) {
        assert_eq!(self.closed(), None, "{event:?} after `Closed`");
        if let Some(record) = &mut self.record {
            record.note(Some(event.now), &event.message);
        }
        self.invariants.on_event(&event.message);
        match event.message {
            Event::PublisherStats { .. }
            | Event::SubscriberStats { .. }
            | Event::Delivered { .. }
            | Event::Frame { .. }
            | Event::Buffered { .. }
            | Event::Lost { .. } => self.optional.push(event.message),
            message => {
                self.check_time(event.now, present);
                self.events.push(message);
            }
        }
    }

    fn poll_data(&mut self, present: Instant) -> bool {
        if !self.reads {
            return false;
        }
        let Some(data) = self.session.poll_read() else {
            return false;
        };
        self.take_data(data, present);
        true
    }

    fn take_data(&mut self, data: Timed<TrackData>, present: Instant) {
        // The times of different requests have nothing to do with each other.
        let is_in_order = self.invariants.takes_apart || self.last_data <= data.now;
        assert!(is_in_order && data.now <= present);
        self.last_data = data.now;
        assert_eq!(self.closed(), None, "{data:?} after `Closed`");
        if let Some(record) = &mut self.record {
            record.note_data(&data);
        }
        self.invariants.on_read(&data.message);
        self.data.push(data.message);
    }

    fn poll_action(&mut self, present: Instant, actions: &mut Vec<TransportAction>) -> bool {
        let Some(action) = self.session.poll_write() else {
            return false;
        };
        assert!(self.close.is_none(), "an action after CloseSession");
        assert!(action.now <= present);
        if let Some(record) = &mut self.record {
            record.note(Some(action.now), &action.message);
        }
        match &action.message {
            TransportAction::CloseSession { code, reason } => {
                self.close = Some((*code, reason.clone()));
            }
            TransportAction::CreateUniStream { .. } => {
                self.uni_credit = self.uni_credit.checked_sub(1).expect("no credit");
            }
            TransportAction::CreateBidiStream { .. } => {
                self.bidi_credit = self.bidi_credit.checked_sub(1).expect("no credit");
            }
            _ => {}
        }
        actions.push(action.message);
        true
    }
}

// ---------------------------------------------------------------------------
// One session, without the other

pub(super) const CONTROL: StreamId = StreamId::Peer(0);

/// One session, and the test is its peer.
pub(super) struct Solo {
    pub(super) version: Version,
    pub(super) now: Instant,
    pub(super) end: Endpoint,
    pub(super) actions: Vec<TransportAction>,
}

impl Solo {
    pub(super) fn new(version: Version, role: Role) -> Self {
        Self::with(
            version,
            role,
            TransportType::Quic,
            Setup::default(),
            MoQSettings::default(),
        )
        .unwrap()
    }

    pub(super) fn with(
        version: Version,
        role: Role,
        transport_type: TransportType,
        setup: Setup,
        settings: MoQSettings,
    ) -> Result<Self, Error> {
        let now = Instant::now();
        let session = MoQSession::new(now, version, role, transport_type, setup, settings)?;
        let mut solo = Self {
            version,
            now,
            end: Endpoint::new(session, now),
            actions: Vec::new(),
        };
        solo.end.uni_credit = 1;
        solo.input(TransportInput::UniStreamCredit { additional: 1 });
        Ok(solo)
    }

    /// With the peer's SETUP.
    pub(super) fn connected(version: Version, role: Role) -> Self {
        let mut solo = Self::new(version, role);
        solo.uni(CONTROL, &setup(version, Setup::default()), false);
        assert_eq!(solo.end.close, None);
        solo.actions.clear();
        solo
    }

    pub(super) fn input(&mut self, input: TransportInput) {
        let input = Timed::new(self.now, input);
        self.end.session.handle_read(input).unwrap();
        self.actions.extend(self.end.poll(self.now));
    }

    /// What the application has not asked for comes when it does again.
    pub(super) fn set_takes_events(&mut self, takes_events: bool) {
        self.end.takes_events = takes_events;
        self.end.invariants.ended.get_or_insert_default();
        self.actions.extend(self.end.poll(self.now));
    }

    pub(super) fn data(&mut self, stream_id: StreamId, data: &[u8], fin: bool) {
        self.input(TransportInput::StreamData {
            stream_id,
            data: Bytes::copy_from_slice(data),
            fin,
        });
    }

    pub(super) fn uni(&mut self, stream_id: StreamId, data: &[u8], fin: bool) {
        self.input(TransportInput::NewUniStream { stream_id });
        self.data(stream_id, data, fin);
    }

    pub(super) fn bidi(&mut self, stream_id: StreamId, data: &[u8], fin: bool) {
        self.input(TransportInput::NewBidiStream { stream_id });
        self.data(stream_id, data, fin);
    }

    pub(super) fn command(&mut self, command: Command) -> Result<(), Error> {
        let result = self.end.command(self.now, command);
        self.actions.extend(self.end.poll(self.now));
        result
    }

    pub(super) fn control(
        &mut self,
        request_id: RequestId,
        message: ControlMessage,
    ) -> Result<(), Error> {
        self.command(Command::Control {
            request_id,
            message,
        })
    }

    pub(super) fn write(&mut self, request_id: RequestId, item: TrackItem) -> Result<(), Error> {
        let result = self.end.write(self.now, TrackData::new(request_id, item));
        self.actions.extend(self.end.poll(self.now));
        result
    }

    /// Enough streams of both kinds.
    pub(super) fn give_credit(&mut self) {
        self.end.uni_credit += 100;
        self.end.bidi_credit += 100;
        self.input(TransportInput::UniStreamCredit { additional: 100 });
        self.input(TransportInput::BidiStreamCredit { additional: 100 });
    }

    pub(super) fn take_actions(&mut self) -> Vec<TransportAction> {
        std::mem::take(&mut self.actions)
    }

    pub(super) fn wait(&mut self, time: Duration) {
        self.now += time;
        self.end.session.handle_timeout(self.now).unwrap();
        self.actions.extend(self.end.poll(self.now));
    }

    /// The code of a close that was our decision.
    #[track_caller]
    pub(super) fn closed_with(&self) -> SessionCloseErrorCode {
        let (code, _) = self.end.close.as_ref().expect("still open");
        assert_eq!(self.end.closed(), Some((*code, false)));
        *code
    }

    #[track_caller]
    pub(super) fn assert_open(&self) {
        assert_eq!((&self.end.close, self.end.closed()), (&None, None));
    }

    /// All that we wrote to a stream, and whether we ended it.
    pub(super) fn written(&self, stream: StreamId) -> (Bytes, bool) {
        let mut written = (BytesMut::new(), false);
        for action in &self.actions {
            if let TransportAction::WriteStreamData {
                stream_id,
                data,
                fin,
            } = action
                && *stream_id == stream
            {
                written.0.put_slice(data);
                written.1 = *fin;
            }
        }
        (written.0.freeze(), written.1)
    }

    pub(super) fn sent_frames(&self, stream: StreamId, context: StreamContext) -> Vec<Frame> {
        let (mut data, _) = self.written(stream);
        let mut frames = Vec::new();
        while !data.is_empty() {
            let mut cursor = Cursor::new(&data);
            let (raw, _) = parse_raw_frame(&mut cursor).unwrap();
            let len = cursor.position();
            frames.push(parse_frame(self.version, context, &raw).unwrap());
            drop(data.split_to(len));
        }
        frames
    }

    /// The code of the REQUEST_ERROR that ended a request.
    #[track_caller]
    pub(super) fn refused_with(&self, stream: StreamId, request: FrameType) -> RequestErrorCode {
        let context = StreamContext::Request {
            request,
            update: false,
        };
        assert!(self.written(stream).1, "no FIN");
        match &self.sent_frames(stream, context)[..] {
            [Frame::RequestError(error)] => error.error_code,
            frames => panic!("{frames:?}"),
        }
    }
}

pub(super) fn setup(version: Version, setup: Setup) -> Bytes {
    encoded(version, Frame::Setup(setup))
}

pub(super) fn varint(value: u64) -> Bytes {
    let mut buf = BytesMut::new();
    write_varint(&mut buf, value);
    buf.freeze()
}

/// The first Request ID of the peer.
pub(super) fn peer_id(role: Role) -> u64 {
    index(other(role)) as u64
}

/// Track Alias 7, Group 0, Subgroup 0.
pub(super) fn subgroup() -> Bytes {
    hex("14 07 00 00 80 00 01 'a")
}

pub(super) const ONE_SECOND: Duration = Duration::from_secs(1);

// ---------------------------------------------------------------------------
// The pair

/// One direction of a stream, on its way.
#[derive(Debug, Default)]
struct Half {
    data: VecDeque<u8>,
    fin: bool,
    reset: Option<ResetStreamErrorCode>,
    stop: Option<ResetStreamErrorCode>,
    /// The receiver stopped reading.
    paused: bool,
    /// FIN or reset was sent.
    ended: bool,
    /// A reset was sent, so the transport has thrown the rest away.
    abandoned: bool,
    /// FIN or reset has arrived, or the receiver does not want more.
    done: bool,
    acknowledge: bool,
    /// Bytes that the session handed over, that the receiver took, and that
    /// `Written` has reported.
    handed: u64,
    taken: u64,
    written: u64,
}

#[derive(Debug)]
struct Stream {
    opener: Role,
    bidi: bool,
    /// The name of the stream on the side that opened it.
    local: StreamId,
    announced: bool,
    /// Of the side that opened it.
    priority: SendPriority,
    /// By the side that sends.
    halves: [Half; 2],
}

/// Something that may happen next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Data(u64, Role),
    Reset(u64, Role),
    /// STOP_SENDING for the half that this side sends.
    Stop(u64, Role),
    Acknowledge(u64, Role),
    Written(u64, Role),
    /// The oldest datagram that this side sent.
    Datagram(Role),
    /// This side learns that the connection is closed.
    End(Role),
}

pub(super) struct Pair {
    pub(super) version: Version,
    pub(super) now: Instant,
    pub(super) ends: [Endpoint; 2],
    streams: BTreeMap<u64, Stream>,
    datagrams: [VecDeque<Bytes>; 2],
    end: Option<(Role, SessionCloseErrorCode)>,
    /// Bytes that arrive at once. 0: all that there are.
    pub(super) split: usize,
    pub(super) hold_acknowledgements: bool,
    /// Bytes of each stream that the transport takes before the peer reads them.
    pub(super) window: u64,
    /// `Written` comes when it likes, not at once.
    pub(super) late_written: bool,
    /// No credit: nothing that a session has written on these streams arrives.
    pub(super) withheld: BTreeSet<u64>,
    /// How often a session stopped reading a stream.
    pub(super) pauses: usize,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Options {
    pub(super) settings: MoQSettings,
    pub(super) transport_type: TransportType,
    /// For the client and the server, at the start.
    pub(super) uni_credit: [u64; 2],
    pub(super) bidi_credit: [u64; 2],
}

impl Default for Options {
    fn default() -> Self {
        Self {
            settings: MoQSettings::default(),
            transport_type: TransportType::Quic,
            uni_credit: [10, 10],
            bidi_credit: [10, 10],
        }
    }
}

impl Pair {
    pub(super) fn new(version: Version, options: Options) -> Self {
        let now = Instant::now();
        let ends = ROLES.map(|role| {
            let session = MoQSession::new(
                now,
                version,
                role,
                options.transport_type,
                Setup::default(),
                options.settings,
            );
            Endpoint::new(session.unwrap(), now)
        });
        let mut pair = Self {
            version,
            now,
            ends,
            streams: BTreeMap::new(),
            datagrams: Default::default(),
            end: None,
            split: 0,
            hold_acknowledgements: false,
            window: u64::MAX,
            late_written: false,
            withheld: BTreeSet::new(),
            pauses: 0,
        };
        for role in ROLES {
            pair.input(role, TransportInput::MaxDatagramSize(Some(1200)));
            pair.give_credit(role, options.uni_credit[index(role)]);
            pair.give_bidi_credit(role, options.bidi_credit[index(role)]);
        }
        pair
    }

    /// Both sides have finished the setup.
    pub(super) fn connected(version: Version, options: Options) -> Self {
        let mut pair = Self::new(version, options);
        pair.run(&mut Choices::default());
        for end in &pair.ends {
            assert!(matches!(end.events[..], [Event::Setup(_)]));
            assert_eq!(end.close, None);
        }
        for role in ROLES {
            pair.take_events(role);
        }
        pair
    }

    pub(super) fn end(&mut self, role: Role) -> &mut Endpoint {
        &mut self.ends[index(role)]
    }

    pub(super) fn give_credit(&mut self, role: Role, additional: u64) {
        self.end(role).uni_credit += additional;
        if additional > 0 {
            self.input(role, TransportInput::UniStreamCredit { additional });
        }
    }

    pub(super) fn give_bidi_credit(&mut self, role: Role, additional: u64) {
        self.end(role).bidi_credit += additional;
        if additional > 0 {
            self.input(role, TransportInput::BidiStreamCredit { additional });
        }
    }

    pub(super) fn input(&mut self, role: Role, input: TransportInput) {
        let input = Timed::new(self.now, input);
        self.end(role).session.handle_read(input).unwrap();
        self.collect(role);
    }

    pub(super) fn command(&mut self, role: Role, command: Command) -> Result<(), Error> {
        let now = self.now;
        let result = self.end(role).command(now, command);
        self.collect(role);
        result
    }

    pub(super) fn control(
        &mut self,
        role: Role,
        request_id: RequestId,
        message: ControlMessage,
    ) -> Result<(), Error> {
        self.command(
            role,
            Command::Control {
                request_id,
                message,
            },
        )
    }

    pub(super) fn cancel(&mut self, role: Role, request_id: RequestId) -> Result<(), Error> {
        let code = Some(ResetStreamErrorCode::CANCELLED);
        self.command(role, Command::Cancel { request_id, code })
    }

    pub(super) fn write(
        &mut self,
        role: Role,
        request_id: RequestId,
        item: TrackItem,
    ) -> Result<(), Error> {
        let now = self.now;
        let data = TrackData::new(request_id, item);
        let result = self.end(role).write(now, data);
        self.collect(role);
        result
    }

    /// Uses the session as a trait. `requests`: those that this sends.
    pub(super) fn at<T>(
        &mut self,
        role: Role,
        requests: &[(RequestId, ControlMessage)],
        action: impl FnOnce(SessionAt<'_>) -> T,
    ) -> T {
        let now = self.now;
        let end = self.end(role);
        let result = action(end.session.at(now));
        for (request_id, message) in requests {
            end.invariants.on_command(&Command::Control {
                request_id: *request_id,
                message: message.clone(),
            });
        }
        self.collect(role);
        result
    }

    /// How many streams this side has opened.
    pub(super) fn streams_of(&self, role: Role) -> usize {
        let is_ours = |stream: &&Stream| stream.opener == role;
        self.streams.values().filter(is_ours).count()
    }

    /// What is under way on the stream that this side wrote to, if there is only
    /// one such stream.
    pub(super) fn last_written(&self, role: Role) -> Bytes {
        let halves = self.streams.values().map(|s| &s.halves[index(role)]);
        let mut data = halves
            .map(|half| &half.data)
            .filter(|data| !data.is_empty());
        let only = data.next().expect("nothing was written");
        assert!(data.next().is_none());
        only.iter().copied().collect()
    }

    /// The network loses the oldest datagram of this side.
    pub(super) fn lose_datagram(&mut self, role: Role) {
        self.datagrams[index(role)].pop_front();
    }

    /// All events since the last call.
    pub(super) fn take_events(&mut self, role: Role) -> Vec<Event> {
        std::mem::take(&mut self.end(role).events)
    }

    pub(super) fn take_data(&mut self, role: Role) -> Vec<TrackData> {
        std::mem::take(&mut self.end(role).data)
    }

    /// So many events wait for an application before the peer has to.
    pub(super) fn limit_events(&mut self, max: usize) {
        for end in &mut self.ends {
            end.session.set_max_events(max);
        }
    }

    pub(super) fn set_takes_events(&mut self, role: Role, takes_events: bool) {
        let end = self.end(role);
        end.takes_events = takes_events;
        end.invariants.ended.get_or_insert_default();
        self.collect(role);
    }

    /// The application reads again.
    pub(super) fn set_reads(&mut self, role: Role, reads: bool) {
        self.end(role).reads = reads;
        self.collect(role);
    }

    pub(super) fn received(&mut self, role: Role, request_id: RequestId) -> Received {
        Received::of(&self.end(role).data, request_id)
    }

    /// The client subscribes to `track("a")`, and the server accepts. Their names
    /// for it are `Local(0)` and `Peer(0)`.
    pub(super) fn subscribed(version: Version, options: Options) -> Self {
        Self::subscribed_with(version, options, SubscribeParameters::default())
    }

    pub(super) fn subscribed_with(
        version: Version,
        options: Options,
        params: SubscribeParameters,
    ) -> Self {
        let mut pair = Self::connected(version, options);
        let subscribe = SubscribeRequest::new(track("a")).with_params(params);
        let message = ControlMessage::Subscribe(subscribe);
        pair.control(Role::Client, RequestId::Local(0), message)
            .unwrap();
        pair.run(&mut Choices::default());
        let message = ControlMessage::SubscribeOk(SubscribeOk::default());
        pair.control(Role::Server, RequestId::Peer(0), message)
            .unwrap();
        pair.run(&mut Choices::default());
        assert!(matches!(
            pair.take_events(Role::Client)[..],
            [Event::Control {
                message: ControlMessage::SubscribeOk(_),
                ..
            }]
        ));
        pair.take_events(Role::Server);
        pair
    }

    /// Nobody closed the session, and nothing of any request is left.
    #[track_caller]
    pub(super) fn assert_clean(&self) {
        let reasons = self.ends.each_ref().map(|end| &end.close);
        assert_eq!(reasons, [&None, &None]);
        for end in &self.ends {
            assert_eq!(end.closed(), None);
            assert_eq!(end.session.leftovers(), []);
        }
    }

    /// Time passes for both.
    pub(super) fn wait(&mut self, time: Duration) {
        self.now += time;
        for role in ROLES {
            let now = self.now;
            self.end(role).session.handle_timeout(now).unwrap();
            self.collect(role);
        }
    }

    /// A stream that the session of this side knows nothing of. It cannot make
    /// requests yet, and never does anything wrong.
    pub(super) fn open_raw(&mut self, role: Role, bidi: bool, data: &[u8], fin: bool) -> u64 {
        let id = self.streams.len() as u64;
        let local = StreamId::Local(1000 + id);
        self.open(role, bidi, local, SendPriority::Request);
        self.write_raw(id, role, data, fin);
        id
    }

    pub(super) fn write_raw(&mut self, id: u64, role: Role, data: &[u8], fin: bool) {
        let half = self.half(id, role);
        assert!(
            !half.ended,
            "{data:02X?} behind the end of stream {id}, fin {fin}"
        );
        half.data.extend(data);
        half.fin |= fin;
        half.ended |= fin;
    }

    /// What this side sent on the stream, and whether it ended it.
    pub(super) fn unread(&mut self, id: u64, role: Role) -> (Vec<u8>, bool) {
        let half = self.half(id, role);
        (half.data.iter().copied().collect(), half.fin)
    }

    fn open(&mut self, opener: Role, bidi: bool, local: StreamId, priority: SendPriority) {
        let stream = Stream {
            opener,
            bidi,
            local,
            announced: false,
            priority,
            halves: Default::default(),
        };
        self.streams.insert(self.streams.len() as u64, stream);
    }

    fn half(&mut self, id: u64, sender: Role) -> &mut Half {
        &mut self.streams.get_mut(&id).unwrap().halves[index(sender)]
    }

    /// The stream as `role` names it.
    fn name(&self, id: u64, role: Role) -> StreamId {
        let stream = &self.streams[&id];
        if stream.opener == role {
            stream.local
        } else {
            StreamId::Peer(id)
        }
    }

    fn find(&self, role: Role, stream_id: StreamId) -> u64 {
        let find = |id: &&u64| self.name(**id, role) == stream_id;
        *self.streams.keys().find(find).expect("an unknown stream")
    }

    fn collect(&mut self, role: Role) {
        let now = self.now;
        for action in self.end(role).poll(now) {
            if self.end.is_some() {
                continue; // The connection is gone.
            }
            match action {
                TransportAction::CreateUniStream {
                    stream_id,
                    priority,
                } => self.open(role, false, stream_id, priority),
                TransportAction::CreateBidiStream {
                    stream_id,
                    priority,
                } => self.open(role, true, stream_id, priority),
                TransportAction::WriteStreamData {
                    stream_id,
                    data,
                    fin,
                } => {
                    let id = self.find(role, stream_id);
                    let stream = &self.streams[&id];
                    assert!(stream.bidi || stream.opener == role);
                    self.write_raw(id, role, &data, fin);
                    self.half(id, role).handed += data.len() as u64;
                }
                TransportAction::ResetStream { stream_id, code } => {
                    let id = self.find(role, stream_id);
                    let half = self.half(id, role);
                    half.abandoned = true;
                    if !half.done {
                        half.reset = Some(code);
                        half.ended = true;
                    }
                }
                TransportAction::StopSending { stream_id, code } => {
                    let id = self.find(role, stream_id);
                    let half = self.half(id, other(role));
                    if !half.done {
                        half.stop = Some(code);
                        half.done = true;
                    }
                }
                TransportAction::SetReadable { stream_id, enabled } => {
                    let id = self.find(role, stream_id);
                    self.half(id, other(role)).paused = !enabled;
                    self.pauses += usize::from(!enabled);
                }
                // Closing throws away all that is under way, as QUIC does.
                TransportAction::CloseSession { code, .. } => {
                    self.streams.clear();
                    self.datagrams = Default::default();
                    self.end = Some((other(role), code));
                }
                TransportAction::SendDatagram(data) => {
                    self.datagrams[index(role)].push_back(data);
                }
                TransportAction::SetPriority {
                    stream_id,
                    priority,
                } => {
                    let id = self.find(role, stream_id);
                    self.streams.get_mut(&id).unwrap().priority = priority;
                }
            }
        }
        self.report_written();
    }

    /// Streams on which `Written` has something new to say.
    fn unreported(&self) -> Vec<(u64, Role)> {
        let mut unreported = Vec::new();
        for (id, stream) in &self.streams {
            for sender in ROLES {
                let half = &stream.halves[index(sender)];
                let is_open = half.reset.is_none() && half.stop.is_none();
                if is_open && self.accepted(half) > half.written {
                    unreported.push((*id, sender));
                }
            }
        }
        unreported
    }

    pub(super) fn request_streams(&self) -> Vec<u64> {
        let requests = self.streams.iter().filter(|(_, stream)| stream.bidi);
        requests.map(|(id, _)| *id).collect()
    }

    /// Of our messages on each request stream.
    pub(super) fn limit_unwritten(&mut self, max: u64) {
        for end in &mut self.ends {
            end.session.set_max_unwritten_request_bytes(max);
        }
    }

    /// Counts what waits on the request streams once more. Returns the most.
    pub(super) fn check_unwritten(&self) -> u64 {
        let mut most = 0;
        for (id, stream) in &self.streams {
            for sender in ROLES {
                let half = &stream.halves[index(sender)];
                let session = &self.ends[index(sender)].session;
                let stream_id = self.name(*id, sender);
                if let Some(unwritten) = session.unwritten_request_bytes(stream_id) {
                    let waits = (half.handed - half.written) * u64::from(!half.abandoned);
                    assert_eq!(unwritten, waits, "{sender:?} {stream_id:?}");
                    most = most.max(unwritten);
                }
            }
        }
        most
    }

    fn accepted(&self, half: &Half) -> u64 {
        half.handed.min(half.taken.saturating_add(self.window))
    }

    fn report_written(&mut self) {
        while !self.late_written
            && let Some((id, sender)) = self.unreported().first().copied()
        {
            self.written(id, sender);
        }
    }

    fn written(&mut self, id: u64, sender: Role) {
        let total = self.accepted(self.streams[&id].halves.get(index(sender)).unwrap());
        self.half(id, sender).written = total;
        let stream_id = self.name(id, sender);
        self.input(sender, TransportInput::Written { stream_id, total });
    }

    /// The latest priorities of the streams that this side has opened.
    pub(super) fn priorities(&self, role: Role) -> Vec<SendPriority> {
        let ours = self.streams.values().filter(|s| s.opener == role);
        ours.map(|stream| stream.priority).collect()
    }

    fn steps(&self) -> Vec<Step> {
        if let Some((role, _)) = self.end {
            let is_closed = self.ends[index(role)].closed().is_some();
            return if is_closed {
                vec![]
            } else {
                vec![Step::End(role)]
            };
        }
        let mut steps = Vec::new();
        for (id, stream) in &self.streams {
            for sender in ROLES {
                let half = &stream.halves[index(sender)];
                if half.reset.is_some() && !half.done {
                    steps.push(Step::Reset(*id, sender));
                } else if !half.done
                    && !half.paused
                    && !self.withheld.contains(id)
                    && (!half.data.is_empty() || half.fin)
                {
                    steps.push(Step::Data(*id, sender));
                }
                if half.stop.is_some() {
                    steps.push(Step::Stop(*id, sender));
                }
                if half.acknowledge && !self.hold_acknowledgements {
                    steps.push(Step::Acknowledge(*id, sender));
                }
            }
        }
        if self.late_written {
            let unreported = self.unreported().into_iter();
            steps.extend(unreported.map(|(id, sender)| Step::Written(id, sender)));
        }
        for sender in ROLES {
            if !self.datagrams[index(sender)].is_empty() {
                steps.push(Step::Datagram(sender));
            }
        }
        steps
    }

    /// `false`: nothing is under way.
    pub(super) fn step(&mut self, choices: &mut Choices) -> bool {
        let steps = self.steps();
        if steps.is_empty() {
            return false;
        }
        match steps[choices.next(steps.len())] {
            Step::Data(id, sender) => {
                let receiver = other(sender);
                self.announce(id, receiver);
                let split = self.split;
                let half = self.half(id, sender);
                let len = match split {
                    0 => half.data.len(),
                    split => split.min(half.data.len()),
                };
                let data = half.data.drain(..len).collect();
                half.taken += len as u64;
                let fin = half.fin && half.data.is_empty();
                half.done = fin;
                half.acknowledge = fin;
                let stream_id = self.name(id, receiver);
                let input = TransportInput::StreamData {
                    stream_id,
                    data,
                    fin,
                };
                self.input(receiver, input);
            }
            Step::Reset(id, sender) => {
                let receiver = other(sender);
                self.announce(id, receiver);
                let half = self.half(id, sender);
                let code = half.reset.take().unwrap();
                half.done = true;
                let stream_id = self.name(id, receiver);
                self.input(receiver, TransportInput::ResetStream { stream_id, code });
            }
            Step::Stop(id, sender) => {
                let code = self.half(id, sender).stop.take().unwrap();
                let stream_id = self.name(id, sender);
                self.input(sender, TransportInput::StopSending { stream_id, code });
            }
            Step::Acknowledge(id, sender) => {
                self.half(id, sender).acknowledge = false;
                let stream_id = self.name(id, sender);
                self.input(sender, TransportInput::Finished { stream_id });
            }
            Step::Written(id, sender) => self.written(id, sender),
            Step::Datagram(sender) => {
                if let Some(data) = self.datagrams[index(sender)].pop_front() {
                    self.input(other(sender), TransportInput::Datagram(data));
                }
            }
            Step::End(role) => {
                let code = self.end.map(|(_, code)| code);
                self.input(role, TransportInput::SessionEnd { code });
            }
        }
        true
    }

    /// Time passes, but nobody tells the sessions.
    pub(super) fn let_time_pass(&mut self, time: Duration) {
        self.now += time;
    }

    pub(super) fn handle_timeout(&mut self, role: Role) {
        let now = self.now;
        self.end(role).session.handle_timeout(now).unwrap();
        self.collect(role);
    }

    /// Changes a byte that is under way, as a peer that breaks the rules would.
    pub(super) fn damage(&mut self, choices: &mut Choices) {
        let halves = self.streams.values_mut().flat_map(|s| &mut s.halves);
        let mut halves: Vec<_> = halves.filter(|half| !half.data.is_empty()).collect();
        if !halves.is_empty() {
            let index = choices.next(halves.len());
            let data = &mut halves[index].data;
            let at = choices.next(data.len().min(40));
            data[at] = [0, 1, 2, 4, 0x7F, 0xFF][choices.next(6)];
        }
    }

    fn announce(&mut self, id: u64, receiver: Role) {
        let stream = self.streams.get_mut(&id).unwrap();
        if stream.opener == receiver || std::mem::replace(&mut stream.announced, true) {
            return;
        }
        let stream_id = StreamId::Peer(id);
        let input = if stream.bidi {
            TransportInput::NewBidiStream { stream_id }
        } else {
            TransportInput::NewUniStream { stream_id }
        };
        self.input(receiver, input);
    }

    /// Only what is on request streams arrives.
    pub(super) fn pump_requests(&mut self) {
        let is_request = |pair: &Self, step: &Step| match step {
            Step::Data(id, _) => pair.streams[id].bidi,
            _ => false,
        };
        while let Some(step) = self.steps().iter().position(|step| is_request(self, step)) {
            let mut choices = Choices {
                script: vec![step],
                ..Choices::default()
            };
            self.step(&mut choices);
        }
    }

    /// Until nothing is under way.
    pub(super) fn run(&mut self, choices: &mut Choices) {
        while self.step(choices) {}
    }
}

// ---------------------------------------------------------------------------
// Data for one session, as the peer writes it

/// Objects 0.. of Subgroup 0, each with one byte of payload: `a`, `b`, ...
pub(super) fn subgroup_of(alias: u8, group: u8, count: u8) -> Vec<u8> {
    let mut data = vec![0x14, alias, group, 0, 0x80];
    for id in 0..count {
        // The ID counts from the object before.
        data.extend([0, 1, b'a' + id]);
    }
    data
}

pub(super) fn raw_datagram(alias: u8, group: u8, id: u8, payload: &str) -> TransportInput {
    let mut data = vec![0, alias, group, id, 0x80];
    data.extend(payload.as_bytes());
    TransportInput::Datagram(data.into())
}

/// The session subscribes to `name`, and the peer answers with this alias.
pub(super) fn subscribe_solo(
    solo: &mut Solo,
    id: u64,
    name: &str,
    filter: Option<LocationFilter>,
) -> StreamId {
    let mut request = SubscribeRequest::new(track(name));
    request.params.filter = filter;
    solo.take_actions();
    solo.control(RequestId::Local(id), ControlMessage::Subscribe(request))
        .unwrap();
    created(&solo.take_actions())
}

pub(super) fn accept(solo: &mut Solo, stream_id: StreamId, track_alias: u64) {
    let frame = Frame::SubscribeOk {
        track_alias,
        subscribe_ok: SubscribeOk::default(),
    };
    let data = encoded_on(solo.version, FrameType::Subscribe, false, frame);
    solo.data(stream_id, &data, false);
}

pub(super) fn finish(solo: &mut Solo, stream_id: StreamId, stream_count: u64) {
    let frame = Frame::PublishDone {
        stream_count: Some(stream_count),
        publish_done: PublishDone::new(PublishDoneStatusCode::TRACK_ENDED, ""),
    };
    let data = encoded_on(solo.version, FrameType::Subscribe, false, frame);
    solo.data(stream_id, &data, true);
}

pub(super) fn stop(id: u64) -> TransportAction {
    TransportAction::StopSending {
        stream_id: StreamId::Peer(id),
        code: CANCELLED,
    }
}

pub(super) fn readable(id: u64, enabled: bool) -> TransportAction {
    TransportAction::SetReadable {
        stream_id: StreamId::Peer(id),
        enabled,
    }
}
