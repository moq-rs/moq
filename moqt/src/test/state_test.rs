//! Two sessions with their handles, and between them only the test: no driver, no
//! transport. So it sees what the state keeps, and says when there is room.

use std::collections::{BTreeMap, BTreeSet};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::{Pin, pin};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll, Wake, Waker};

use bytes::Bytes;
use moqp::code::{
    PublishDoneStatusCode, RequestErrorCode, ResetStreamErrorCode, SessionCloseErrorCode,
};
use moqp::message::{
    ControlMessage, Goaway, PublishDone, PublishRequest, RequestUpdateOk, SubscribeNamespace,
    SubscribeNamespaceOk, SubscribeOk, SubscribeRequest,
};
use moqp::object::{BeginSubgroupOptions, DataStreamId, ObjectHeader, SubgroupIdFormat, TrackItem};
use moqp::parameter::RequestUpdateParameters;
use moqp::settings::{BufferingThresholds, MoQSettings};
use moqp::track::{FullTrackName, TrackNamespace};
use moqp::transport::{StreamId, TransportAction, TransportInput, TransportType};
use moqp::{Command, Event, MoQPublishError, RequestId, Role, Timed, TrackData, Version};
use rstest::rstest;

use super::mock_test::{MockRuntime, Wakes, now_or_never};
use crate::mode::{self, Mode};
use crate::session::handles::Handles;
use crate::session::state::{FrontEnd, Handle, MoQTSessionRef, SessionState};
use crate::session::{
    Config, IncomingRequest, MoQTSession, NamespaceEvent, NamespacePublishHandle, Request,
    SessionOutput, StreamPublisher, SubscribeNamespaceHandle, SubscriptionHandle, TrackPublisher,
};
use crate::{Error, Runtime};

pub(super) const CLIENT: usize = 0;
pub(super) const SERVER: usize = 1;
/// The type of the message, in front of it.
const REQUEST_ERROR: u8 = 0x05;
const CANCELLED: ResetStreamErrorCode = ResetStreamErrorCode::CANCELLED;

pub(super) struct Side {
    inner: Arc<MoQTSessionRef>,
    /// By stream: how much the transport has got, and whether that was all.
    written: BTreeMap<StreamId, (u64, bool)>,
    pub(super) closed: Option<SessionCloseErrorCode>,
    /// The streams that this side does not read at the moment.
    paused: BTreeSet<StreamId>,
    /// The requests of the peer that this side has answered with a REQUEST_ERROR, in order.
    refusals: Vec<StreamId>,
}

pub(super) struct Pair {
    pub(super) sides: [Side; 2],
    /// The transport does not say that it has sent anything.
    is_stuck: bool,
}

/// What the peer calls a stream.
fn other(stream_id: StreamId) -> StreamId {
    match stream_id {
        StreamId::Local(id) => StreamId::Peer(id),
        StreamId::Peer(id) => StreamId::Local(id),
        other => panic!("{other:?}"),
    }
}

impl Pair {
    pub(super) fn new(version: Version, config: &Config) -> (Self, MoQTSession, MoQTSession) {
        Self::with_modes(version, config)
    }

    /// Those of the client and of the server.
    fn with_modes<C: Mode, S: Mode>(
        version: Version,
        config: &Config,
    ) -> (Self, MoQTSession<C>, MoQTSession<S>) {
        let runtime = MockRuntime::new();
        let sides = [(Role::Client, C::IS_RAW), (Role::Server, S::IS_RAW)].map(|(role, is_raw)| {
            let quic = TransportType::Quic;
            let core = config.begin(runtime.now(), version, role, quic).unwrap();
            let front = if is_raw {
                FrontEnd::raw()
            } else {
                FrontEnd::handles()
            };
            let inner = Arc::new(MoQTSessionRef::new(runtime.clone(), front));
            let handle = Handle::new(inner.clone());
            inner.with(|state| state.begin(core, None));
            let side = Side {
                inner,
                written: BTreeMap::new(),
                closed: None,
                paused: BTreeSet::new(),
                refusals: Vec::new(),
            };
            (side, handle)
        });
        let [(client, client_handle), (server, server_handle)] = sides;
        let mut pair = Self {
            sides: [client, server],
            is_stuck: false,
        };
        for side in [CLIENT, SERVER] {
            let additional = 100;
            pair.input(side, TransportInput::UniStreamCredit { additional });
            pair.input(side, TransportInput::BidiStreamCredit { additional });
        }
        pair.run();
        let begun = |handle: Handle| {
            let begun = std::future::poll_fn(|_| handle.with(|state| state.poll_begun()));
            let (setup, version) = now_or_never(begun).unwrap();
            (handle, setup, version)
        };
        let client = MoQTSession::new(begun(client_handle));
        (pair, client, MoQTSession::new(begun(server_handle)))
    }

    /// Whether the transport says that it has sent something.
    pub(super) fn set_stuck(&mut self, is_stuck: bool) {
        self.is_stuck = is_stuck;
    }

    pub(super) fn input(&self, side: usize, input: TransportInput) {
        self.sides[side].inner.with(|state| {
            let input = Timed::new(state.now(), input);
            state.handle_input(input, None);
        });
    }

    /// Until nobody has anything to say.
    pub(super) fn run(&mut self) {
        while self.carry(CLIENT) | self.carry(SERVER) {}
        if !self.is_stuck {
            for side in [CLIENT, SERVER] {
                for (stream_id, (total, fin)) in std::mem::take(&mut self.sides[side].written) {
                    self.input(side, TransportInput::Written { stream_id, total });
                    if fin {
                        self.input(side, TransportInput::Finished { stream_id });
                    } else {
                        self.sides[side].written.insert(stream_id, (total, fin));
                    }
                }
            }
            while self.carry(CLIENT) | self.carry(SERVER) {
                self.run();
            }
        }
    }

    fn carry(&mut self, side: usize) -> bool {
        let actions = self.sides[side].inner.with(SessionState::take_actions);
        let has_actions = !actions.is_empty();
        for action in actions {
            let input = match action.message {
                TransportAction::CreateUniStream { stream_id, .. } => {
                    let stream_id = other(stream_id);
                    TransportInput::NewUniStream { stream_id }
                }
                TransportAction::CreateBidiStream { stream_id, .. } => {
                    let stream_id = other(stream_id);
                    TransportInput::NewBidiStream { stream_id }
                }
                TransportAction::WriteStreamData {
                    stream_id,
                    data,
                    fin,
                } => {
                    let written = self.sides[side].written.entry(stream_id).or_default();
                    written.0 += data.len() as u64;
                    written.1 |= fin;
                    let is_request = matches!(stream_id, StreamId::Peer(_));
                    if is_request && data.first() == Some(&REQUEST_ERROR) {
                        self.sides[side].refusals.push(stream_id);
                    }
                    let stream_id = other(stream_id);
                    TransportInput::StreamData {
                        stream_id,
                        data,
                        fin,
                    }
                }
                TransportAction::ResetStream { stream_id, code } => {
                    self.sides[side].written.remove(&stream_id);
                    let stream_id = other(stream_id);
                    TransportInput::ResetStream { stream_id, code }
                }
                TransportAction::StopSending { stream_id, code } => {
                    let stream_id = other(stream_id);
                    TransportInput::StopSending { stream_id, code }
                }
                TransportAction::SetReadable { stream_id, enabled } => {
                    let paused = &mut self.sides[side].paused;
                    if enabled {
                        paused.remove(&stream_id);
                    } else {
                        paused.insert(stream_id);
                    }
                    continue;
                }
                TransportAction::CloseSession { code, .. } => {
                    self.sides[side].closed = Some(code);
                    TransportInput::SessionEnd { code: Some(code) }
                }
                _ => continue,
            };
            self.input(1 - side, input);
        }
        has_actions
    }

    /// Of answers, tracks and streams that we write.
    pub(super) fn leftovers(&self, side: usize) -> [usize; 3] {
        let inner = &self.sides[side].inner;
        inner.handles(|handles, _| handles.leftovers())
    }

    #[track_caller]
    pub(super) fn assert_empty(&self) {
        assert_eq!(self.leftovers(CLIENT), [0; 3]);
        assert_eq!(self.leftovers(SERVER), [0; 3]);
    }

    /// The task is gone, but has not closed the session.
    pub(super) fn lose_driver(&self, side: usize) {
        self.sides[side].inner.with(SessionState::set_told);
    }
}

pub(super) fn wants(name: &'static str) -> SubscribeRequest {
    SubscribeRequest::new(FullTrackName::new(TrackNamespace::new(["test"]), name))
}

pub(super) fn next_subscribe(session: &MoQTSession) -> IncomingRequest<SubscribeRequest> {
    match now_or_never(session.next_request()).unwrap().unwrap() {
        Request::Subscribe(request) => request,
        request => panic!("{request:?}"),
    }
}

/// The server publishes.
pub(super) fn subscribed(
    pair: &mut Pair,
    client: &MoQTSession,
    server: &MoQTSession,
) -> (SubscriptionHandle, TrackPublisher) {
    let wakes = Arc::new(Wakes::default());
    let mut subscribe = pin!(client.subscribe(wants("a")));
    assert!(wakes.poll(subscribe.as_mut()).is_pending());
    pair.run();
    let track = next_subscribe(server).accept(SubscribeOk::default());
    pair.run();
    assert!(wakes.take() > 0);
    let Poll::Ready(subscription) = wakes.poll(subscribe.as_mut()) else {
        panic!("it was accepted");
    };
    (subscription.unwrap(), track.unwrap())
}

pub(super) fn begin(
    track: &mut TrackPublisher,
    group: u64,
) -> impl Future<Output = Result<StreamPublisher, Error>> {
    let options = BeginSubgroupOptions::default();
    track.begin_subgroup(group, SubgroupIdFormat::Present(0), None, options)
}

pub(super) fn header(group: u64, object: u64) -> ObjectHeader {
    ObjectHeader::new(group, object).with_subgroup(0)
}

pub(super) fn ended() -> PublishDone {
    PublishDone::new(PublishDoneStatusCode::TRACK_ENDED, "")
}

pub(super) fn zeros(size: usize) -> Bytes {
    Bytes::from(vec![0; size])
}

/// The sizes of all complete objects that are there, and how many streams have ended.
pub(super) fn received(subscription: &mut SubscriptionHandle) -> (Vec<usize>, usize) {
    let wakes = Arc::new(Wakes::default());
    let mut open = BTreeMap::new();
    let (mut objects, mut ended) = (Vec::new(), 0);
    while let Poll::Ready(item) = wakes.poll(pin!(subscription.next())) {
        let Some(item) = item.unwrap() else {
            break; // The track has ended.
        };
        match item {
            TrackItem::BeginObject {
                data_stream_id,
                length,
                ..
            } => {
                open.insert(data_stream_id, (length as usize, 0));
            }
            TrackItem::ObjectPayload {
                data_stream_id,
                payload,
            } => {
                let (length, so_far) = open.get_mut(&data_stream_id).unwrap();
                *so_far += payload.len();
                if so_far == length {
                    objects.push(*length);
                }
            }
            TrackItem::EndOfSubgroup { .. } => ended += 1,
            _ => {}
        }
    }
    (objects, ended)
}

#[rstest]
fn the_last_handle_closes_the_session_at_once(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
) {
    let (mut pair, client, server) = Pair::new(version, &Config::default());
    let (subscription, track) = subscribed(&mut pair, &client, &server);
    drop(client);
    pair.run();
    assert_eq!(pair.sides[CLIENT].closed, None);
    drop(subscription);
    pair.run();
    assert_eq!(
        pair.sides[CLIENT].closed,
        Some(SessionCloseErrorCode::NO_ERROR)
    );
    drop((server, track));
}

/// Only a mistake of ours can panic there. It should not take the others down.
#[test]
fn a_panic_under_the_lock_does_not_end_the_session() {
    let (mut pair, client, server) = Pair::new(Version::Draft22, &Config::default());
    let inner = pair.sides[CLIENT].inner.clone();
    let result = catch_unwind(AssertUnwindSafe(|| inner.with(|_| panic!("a mistake"))));
    assert!(result.is_err());
    let (mut subscription, mut track) = subscribed(&mut pair, &client, &server);
    let mut stream = now_or_never(begin(&mut track, 0)).unwrap();
    pair.run();
    now_or_never(stream.object(header(0, 0), zeros(10))).unwrap();
    pair.run();
    assert_eq!(received(&mut subscription).0, [10]);
}

/// All handles were dropped while the handshake was going on.
#[test]
fn a_session_that_nobody_wants_closes_at_once() {
    let runtime = MockRuntime::new();
    let inner = Arc::new(MoQTSessionRef::new(runtime.clone(), FrontEnd::handles()));
    drop(Handle::new(inner.clone()));
    let config = Config::default();
    let (version, quic) = (Version::Draft22, TransportType::Quic);
    let core = config.begin(runtime.now(), version, Role::Client, quic);
    let actions = inner.with(|state| {
        state.begin(core.unwrap(), None);
        state.take_actions()
    });
    let is_close =
        |action: &Timed<_>| matches!(action.message, TransportAction::CloseSession { .. });
    assert!(actions.iter().any(is_close), "{actions:?}");
}

#[rstest]
fn an_answer_that_nobody_waits_for(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
    #[values(false, true)] is_there: bool,
) {
    let (mut pair, client, server) = Pair::new(version, &Config::default());
    let (mut subscription, mut track) = subscribed(&mut pair, &client, &server);
    let mut updates = track.take_updates().unwrap();
    let wakes = Arc::new(Wakes::default());
    {
        let params = RequestUpdateParameters::default();
        let mut update = pin!(subscription.request_update(params));
        assert!(wakes.poll(update.as_mut()).is_pending());
        assert_eq!(pair.leftovers(CLIENT)[0], 1);
        pair.run();
        if is_there {
            let update = now_or_never(updates.next()).unwrap().unwrap();
            update.accept(RequestUpdateOk::default()).unwrap();
            pair.run();
        }
    }
    if !is_there {
        assert_eq!(pair.leftovers(CLIENT)[0], 1);
        let update = now_or_never(updates.next()).unwrap().unwrap();
        update.accept(RequestUpdateOk::default()).unwrap();
        pair.run();
    }
    assert_eq!(pair.leftovers(CLIENT)[0], 0);
    drop((subscription, track));
    pair.run();
    pair.assert_empty();
}

#[rstest]
fn requests_that_end_before_anybody_has_seen_them(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
) {
    let (mut pair, client, server) = Pair::new(version, &Config::default());
    let wakes = Arc::new(Wakes::default());
    {
        let mut subscribe = pin!(client.subscribe(wants("a")));
        assert!(wakes.poll(subscribe.as_mut()).is_pending());
        pair.run();
    }
    pair.run();
    pair.assert_empty();
    assert!(wakes.poll(pin!(server.next_request())).is_pending());

    // An update, too: it cannot be answered any more.
    let (mut subscription, mut track) = subscribed(&mut pair, &client, &server);
    let params = RequestUpdateParameters::default();
    assert!(
        wakes
            .poll(pin!(subscription.request_update(params)))
            .is_pending()
    );
    pair.run();
    drop(subscription);
    pair.run();
    let mut updates = track.take_updates().unwrap();
    assert!(now_or_never(updates.next()).unwrap().is_none());
    drop(updates);
    drop(track);
    pair.assert_empty();
}

#[test]
fn a_request_that_the_session_refuses() {
    let (mut pair, client, server) = Pair::new(Version::Draft22, &Config::default());
    let wakes = Arc::new(Wakes::default());
    let (subscription, track) = subscribed(&mut pair, &client, &server);
    let mut goaway = pin!(server.goaway(Goaway::default()));
    assert!(wakes.poll(goaway.as_mut()).is_pending());
    pair.run();
    let before = pair.leftovers(CLIENT);
    assert!(now_or_never(client.subscribe(wants("b"))).is_err());
    assert_eq!(pair.leftovers(CLIENT), before);
    drop((subscription, track));
}

/// What a handle has not taken stays in the core, which stops the stream.
#[test]
fn a_full_subscription_goes_on_when_half_of_it_is_gone() {
    let mut config = Config::default();
    let thresholds = &mut config.settings.buffering_thresholds;
    thresholds.per_request_receive = 1000;
    let (mut pair, client, server) = Pair::new(Version::Draft22, &config);
    let (mut subscription, mut track) = subscribed(&mut pair, &client, &server);
    let mut stream = now_or_never(begin(&mut track, 0)).unwrap();
    pair.run();
    let mut written = 0;
    while pair.sides[CLIENT].paused.is_empty() {
        assert!(written < 2000, "{written} bytes, and it does not stop");
        now_or_never(stream.object(header(0, written / 200), zeros(200))).unwrap();
        written += 200;
        pair.run();
    }
    // The headers count, too.
    assert!((600..=1000).contains(&written), "{written}");
    let mut taken = 0;
    while !pair.sides[CLIENT].paused.is_empty() {
        assert!(taken < written, "nothing is left, and it still waits");
        let item = now_or_never(subscription.next()).unwrap().unwrap();
        if let TrackItem::ObjectPayload { payload, .. } = item {
            taken += payload.len() as u64;
        }
        pair.run();
    }
    assert!((200..=600).contains(&taken), "{taken}");
}

/// A stream where the header of the last object fits, but not its payload.
fn write_too_much(pair: &mut Pair, track: &mut TrackPublisher) -> StreamPublisher {
    let mut stream = now_or_never(begin(track, 0)).unwrap();
    pair.run();
    pair.is_stuck = true;
    // Nearly half of `per_stream_send`. Then even a short header is too much.
    now_or_never(stream.object(header(0, 0), zeros(32_762))).unwrap();
    // It is accepted nevertheless, and a writer keeps one payload.
    now_or_never(stream.object(header(0, 1), zeros(50_000))).unwrap();
    pair.run();
    assert_eq!(pending(pair), Some(50_000));
    stream
}

/// How much the first writer of the server has accepted, but not the core.
fn pending(pair: &Pair) -> Option<usize> {
    let inner = &pair.sides[SERVER].inner;
    inner.handles(|handles, _| handles.pending().first().copied())
}

/// A stream with the first 50,000 bytes of an object of 50,003. They are accepted, and there is
/// no room for more.
fn write_a_piece(pair: &mut Pair, track: &mut TrackPublisher) -> StreamPublisher {
    let mut stream = now_or_never(begin(track, 0)).unwrap();
    pair.run();
    pair.is_stuck = true;
    now_or_never(stream.object(header(0, 0), zeros(32_762))).unwrap();
    let at = pair.sides[SERVER].inner.with(|state| state.now());
    now_or_never(stream.begin_object(header(0, 1), 50_003, at)).unwrap();
    now_or_never(stream.object_payload(zeros(50_000))).unwrap();
    assert_eq!(pending(pair), Some(50_000));
    stream
}

#[rstest]
fn the_rest_of_an_object_follows_without_its_publisher(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
) {
    let (mut pair, client, server) = Pair::new(version, &Config::default());
    let (mut subscription, mut track) = subscribed(&mut pair, &client, &server);
    let stream = write_too_much(&mut pair, &mut track);
    stream.end_of_subgroup().unwrap();
    track.publish_done(ended()).unwrap();
    assert_eq!(pair.leftovers(SERVER)[2], 1);
    pair.is_stuck = false;
    pair.run();
    assert_eq!(received(&mut subscription), (vec![32_762, 50_000], 1));
    let end = now_or_never(subscription.next()).unwrap();
    assert!(end.is_none(), "PUBLISH_DONE has come behind them");
    drop(subscription);
    pair.assert_empty();
}

/// The next piece waits for the one before, so that they keep their order. Until then, it is not
/// accepted.
#[test]
fn payload_waits_for_payload() {
    let (mut pair, client, server) = Pair::new(Version::Draft22, &Config::default());
    let (mut subscription, mut track) = subscribed(&mut pair, &client, &server);
    let mut stream = write_a_piece(&mut pair, &mut track);
    let end = Bytes::from_static(b"end");
    drop(stream.object_payload(end.clone()));
    let wakes = Arc::new(Wakes::default());
    for _ in 0..2 {
        let next = pin!(stream.object_payload(end.clone()));
        assert!(wakes.poll(next).is_pending());
    }
    pair.is_stuck = false;
    pair.run();
    assert!(wakes.take() > 0);
    assert_eq!(pending(&pair), None);
    now_or_never(stream.object_payload(end)).unwrap();
    stream.end_of_subgroup().unwrap();
    pair.run();
    assert_eq!(received(&mut subscription), (vec![32_762, 50_003], 1));
}

/// A permit is no place for a piece: it does not matter how often one is given up, and there is
/// still one accepted piece at most.
#[rstest]
fn a_permit_is_for_one_piece(#[values(Version::Draft18, Version::Draft22)] version: Version) {
    let (mut pair, client, server) = Pair::new(version, &Config::default());
    let (mut subscription, mut track) = subscribed(&mut pair, &client, &server);
    let mut stream = now_or_never(begin(&mut track, 0)).unwrap();
    pair.run();
    pair.is_stuck = true;
    now_or_never(stream.object(header(0, 0), zeros(32_762))).unwrap();
    let at = pair.sides[SERVER].inner.with(|state| state.now());
    now_or_never(stream.begin_object(header(0, 1), 50_003, at)).unwrap();

    // There is no room, but nothing waits either.
    drop(now_or_never(stream.await_ready_to_consume()).unwrap());
    assert_eq!(pending(&pair), None);
    let permit = now_or_never(stream.await_ready_to_consume()).unwrap();
    permit.object_payload(zeros(50_000)).unwrap();
    assert_eq!(pending(&pair), Some(50_000));

    // The next one has to wait, and keeps its piece meanwhile.
    drop(stream.await_ready_to_consume());
    let wakes = Arc::new(Wakes::default());
    for _ in 0..2 {
        assert!(
            wakes
                .poll(pin!(stream.await_ready_to_consume()))
                .is_pending()
        );
        assert_eq!(pending(&pair), Some(50_000));
    }
    pair.is_stuck = false;
    pair.run();
    assert!(wakes.take() > 0);
    drop(now_or_never(stream.await_ready_to_consume()).unwrap());

    // One that is refused is not written, and the right one may follow.
    let permit = now_or_never(stream.await_ready_to_consume()).unwrap();
    let too_long = permit.object_payload(zeros(4));
    assert!(matches!(too_long, Err(Error::Api(_))), "{too_long:?}");
    now_or_never(stream.object_payload(zeros(1))).unwrap();
    let permit = now_or_never(stream.await_ready_to_consume()).unwrap();
    permit.object_payload(zeros(2)).unwrap();
    stream.end_of_subgroup().unwrap();
    pair.run();
    assert_eq!(received(&mut subscription), (vec![32_762, 50_003], 1));
}

/// Also if what is there still waits. Otherwise the end would be refused later, and nobody would
/// hear of it.
#[rstest]
fn the_end_of_an_object_that_is_not_complete(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
) {
    let (mut pair, client, server) = Pair::new(version, &Config::default());
    let (mut subscription, mut track) = subscribed(&mut pair, &client, &server);
    let stream = write_a_piece(&mut pair, &mut track);
    assert!(matches!(stream.end_of_subgroup(), Err(Error::Api(_))));
    assert_eq!(pair.leftovers(SERVER)[2], 0);
    track.publish_done(ended()).unwrap();
    pair.is_stuck = false;
    pair.run();
    let mut items = Vec::new();
    while let Some(item) = now_or_never(subscription.next()).unwrap() {
        items.push(item);
    }
    let [.., TrackItem::Reset { code, .. }, TrackItem::PublishDone(_)] = &items[..] else {
        panic!("{items:?}");
    };
    assert_eq!(*code, CANCELLED);
}

/// More than the object has, while there is no room. A piece that is refused is not accepted, so
/// the right one may follow.
#[test]
fn a_piece_that_is_too_long() {
    let (mut pair, client, server) = Pair::new(Version::Draft22, &Config::default());
    let (mut subscription, mut track) = subscribed(&mut pair, &client, &server);
    let mut stream = now_or_never(begin(&mut track, 0)).unwrap();
    pair.run();
    pair.is_stuck = true;
    now_or_never(stream.object(header(0, 0), zeros(32_762))).unwrap();
    let at = pair.sides[SERVER].inner.with(|state| state.now());
    now_or_never(stream.begin_object(header(0, 1), 50_000, at)).unwrap();
    let too_long = now_or_never(stream.object_payload(zeros(50_001)));
    assert!(matches!(too_long, Err(Error::Api(_))), "{too_long:?}");
    assert_eq!(pending(&pair), None);
    now_or_never(stream.object_payload(zeros(50_000))).unwrap();
    assert_eq!(pending(&pair), Some(50_000));
    stream.end_of_subgroup().unwrap();
    pair.is_stuck = false;
    pair.run();
    assert_eq!(received(&mut subscription), (vec![32_762, 50_000], 1));
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum End {
    /// The subscriber cancels.
    Peer,
    Close,
    DriverLost,
}

/// A piece is accepted, and the next one waits for it. Then neither will ever go out.
#[rstest]
fn a_stream_that_ends_with_an_accepted_piece(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
    #[values(End::Peer, End::Close, End::DriverLost)] end: End,
) {
    let (mut pair, client, server) = Pair::new(version, &Config::default());
    let (subscription, mut track) = subscribed(&mut pair, &client, &server);
    let mut stream = write_a_piece(&mut pair, &mut track);
    let wakes = Arc::new(Wakes::default());
    {
        let mut next = pin!(stream.object_payload(Bytes::from_static(b"end")));
        assert!(wakes.poll(next.as_mut()).is_pending());
        match end {
            End::Peer => {
                drop(subscription);
                pair.run();
            }
            End::Close => pair.sides[SERVER].inner.with(SessionState::close),
            End::DriverLost => pair.lose_driver(SERVER),
        }
        assert!(wakes.take() > 0);
        let result = wakes.poll(next);
        let is_right = match &result {
            Poll::Ready(Err(Error::DeliveryCancelled(_))) => end == End::Peer,
            Poll::Ready(Err(Error::Closed { .. })) => end != End::Peer,
            _ => false,
        };
        assert!(is_right, "{result:?}");
    }
    assert_eq!(pending(&pair), None);
    let again = now_or_never(stream.object_payload(Bytes::from_static(b"end")));
    assert!(again.is_err());
    assert!(stream.end_of_subgroup().is_err());
    assert_eq!(pair.leftovers(SERVER)[2], 0);
}

/// The stream ends between the permit and the piece, or while somebody waits for a permit.
#[rstest]
fn a_stream_that_ends_with_a_permit(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
    #[values(End::Peer, End::Close, End::DriverLost)] end: End,
    #[values(false, true)] has_permit: bool,
) {
    let (mut pair, client, server) = Pair::new(version, &Config::default());
    let (subscription, mut track) = subscribed(&mut pair, &client, &server);
    let mut stream = write_a_piece(&mut pair, &mut track);
    if has_permit {
        pair.is_stuck = false;
        pair.run();
    }
    let wakes = Arc::new(Wakes::default());
    let result = {
        let mut wait = pin!(stream.await_ready_to_consume());
        let permit = wakes.poll(wait.as_mut());
        assert_eq!(permit.is_ready(), has_permit);
        match end {
            End::Peer => {
                drop(subscription);
                pair.run();
            }
            End::Close => pair.sides[SERVER].inner.with(SessionState::close),
            End::DriverLost => pair.lose_driver(SERVER),
        }
        match permit {
            Poll::Ready(permit) => permit.unwrap().object_payload(Bytes::from_static(b"end")),
            Poll::Pending => {
                assert!(wakes.take() > 0);
                now_or_never(wait).map(drop)
            }
        }
    };
    let is_right = match &result {
        Err(Error::DeliveryCancelled(_)) => end == End::Peer,
        Err(Error::Closed { .. }) => end != End::Peer,
        _ => false,
    };
    assert!(is_right, "{result:?}");
    assert_eq!(pending(&pair), None);
    assert!(now_or_never(stream.await_ready_to_consume()).is_err());
    drop(stream);
    assert_eq!(pair.leftovers(SERVER)[2], 0);
}

/// The same after the end of the stream: nobody has it any more.
#[rstest]
fn a_session_that_ends_before_the_last_payload(#[values(End::Close, End::DriverLost)] end: End) {
    let (mut pair, client, server) = Pair::new(Version::Draft22, &Config::default());
    let (_subscription, mut track) = subscribed(&mut pair, &client, &server);
    let stream = write_too_much(&mut pair, &mut track);
    stream.end_of_subgroup().unwrap();
    assert_eq!(pair.leftovers(SERVER)[2], 1);
    match end {
        End::Close => pair.sides[SERVER].inner.with(SessionState::close),
        _ => pair.lose_driver(SERVER),
    }
    assert_eq!(pair.leftovers(SERVER)[2], 0);
}

#[rstest]
fn a_stream_that_is_cancelled_after_its_publisher(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
) {
    let (mut pair, client, server) = Pair::new(version, &Config::default());
    let (subscription, mut track) = subscribed(&mut pair, &client, &server);
    let stream = write_too_much(&mut pair, &mut track);
    stream.end_of_subgroup().unwrap();
    drop(subscription);
    pair.run();
    assert_eq!(pair.leftovers(SERVER)[2], 0);
    drop(track);
    pair.assert_empty();
}

/// Both have a payload that is left, and when there is room, it is not enough for both.
#[test]
fn two_streams_that_wait_for_the_same_room() {
    let mut config = Config::default();
    let limits = &mut config.settings.buffering_thresholds;
    limits.per_session_send = 100_000;
    limits.per_stream_send = 1_000_000;
    let (mut pair, client, server) = Pair::new(Version::Draft22, &config);
    let (mut subscription, mut track) = subscribed(&mut pair, &client, &server);
    let mut first = now_or_never(begin(&mut track, 0)).unwrap();
    let mut second = now_or_never(begin(&mut track, 1)).unwrap();
    let mut large = now_or_never(begin(&mut track, 2)).unwrap();
    pair.run();
    pair.is_stuck = true;
    // What the transport has got does not count, but it takes no more than 16 KiB.
    now_or_never(large.object(header(2, 0), zeros(49_990 + (16 << 10)))).unwrap();
    pair.run();
    now_or_never(first.object(header(0, 0), zeros(80_000))).unwrap();
    now_or_never(second.object(header(1, 0), zeros(80_000))).unwrap();
    let pending = |handles: &mut Handles, _: &mut _| handles.pending().len();
    assert_eq!(pair.sides[SERVER].inner.handles(pending), 2);
    large.reset(CANCELLED).unwrap();
    assert_eq!(pair.sides[SERVER].inner.handles(pending), 1);
    pair.is_stuck = false;
    pair.run();
    assert_eq!(pair.sides[SERVER].inner.handles(pending), 0);
    let (sizes, _) = received(&mut subscription);
    assert_eq!(sizes.iter().filter(|size| **size == 80_000).count(), 2);
}

/// Without room for one more header, there is no stream yet.
#[rstest]
fn a_stream_that_cannot_begin_yet(#[values(false, true)] is_reset: bool) {
    let mut config = Config::default();
    let limits = &mut config.settings.buffering_thresholds;
    limits.per_session_send = 100_000;
    limits.per_stream_send = 1_000_000;
    let (mut pair, client, server) = Pair::new(Version::Draft22, &config);
    let (_subscription, mut track) = subscribed(&mut pair, &client, &server);
    let mut stream = now_or_never(begin(&mut track, 0)).unwrap();
    pair.run();
    pair.is_stuck = true;
    now_or_never(stream.object(header(0, 0), zeros(120_000))).unwrap();
    let wakes = Arc::new(Wakes::default());
    let mut next = pin!(begin(&mut track, 1));
    assert!(wakes.poll(next.as_mut()).is_pending());
    assert_eq!(pair.leftovers(SERVER)[2], 1);
    if is_reset {
        stream.reset(CANCELLED).unwrap();
    } else {
        pair.is_stuck = false;
        pair.run();
    }
    assert!(wakes.take() > 0);
    assert!(matches!(wakes.poll(next.as_mut()), Poll::Ready(Ok(_))));
}

/// The runtime has thrown the driver away. Then nothing comes from the core any more.
#[test]
fn nobody_waits_when_the_driver_is_gone() {
    let (mut pair, client, server) = Pair::new(Version::Draft22, &Config::default());
    let (mut subscription, mut track) = subscribed(&mut pair, &client, &server);
    let mut stream = write_too_much(&mut pair, &mut track);

    // Also a request that nobody has fetched is no request any more.
    let wakes: [Arc<Wakes>; 5] = Default::default();
    let mut request = pin!(client.subscribe(wants("b")));
    assert!(wakes[0].poll(request.as_mut()).is_pending());
    pair.run();
    let _ = received(&mut subscription);
    let mut item = pin!(subscription.next());
    assert!(wakes[1].poll(item.as_mut()).is_pending());
    let mut payload = pin!(stream.object(header(0, 2), zeros(1)));
    assert!(wakes[2].poll(payload.as_mut()).is_pending());
    let mut updates = track.take_updates().unwrap();
    let mut update = pin!(updates.next());
    assert!(wakes[3].poll(update.as_mut()).is_pending());
    let mut event = pin!(server.next_event());
    assert!(wakes[4].poll(event.as_mut()).is_pending());

    pair.lose_driver(CLIENT);
    pair.lose_driver(SERVER);
    for wakes in &wakes {
        assert!(wakes.take() > 0);
    }
    let is_closed = |error: &Error| matches!(error, Error::Closed { by_peer: false, .. });
    assert!(matches!(wakes[0].poll(request), Poll::Ready(Err(error)) if is_closed(&error)));
    assert!(matches!(wakes[2].poll(payload), Poll::Ready(Err(error)) if is_closed(&error)));
    assert!(matches!(wakes[3].poll(update), Poll::Ready(Err(error)) if is_closed(&error)));
    assert!(matches!(wakes[4].poll(event), Poll::Ready(Err(error)) if is_closed(&error)));
    assert!(now_or_never(server.next_request()).is_err());
}

/// The same for a relay. What was there before can still be read.
#[test]
fn a_relay_does_not_wait_when_the_driver_is_gone() {
    let (pair, client, relay) = raw_pair(Version::Draft22, &Config::default());
    let wakes = Arc::new(Wakes::default());
    {
        let mut next = pin!(relay.next());
        assert!(wakes.poll(next.as_mut()).is_pending());
        pair.lose_driver(SERVER);
        assert!(wakes.take() > 0);
        let output = wakes.poll(next);
        assert!(
            matches!(
                output,
                Poll::Ready(Err(Error::Closed { by_peer: false, .. }))
            ),
            "{output:?}"
        );
        assert!(relay.is_closed());
    }
    drop((client, relay));

    let (mut pair, client, relay) = raw_pair(Version::Draft22, &Config::default());
    let mut subscribe = pin!(client.subscribe(wants("a")));
    assert!(wakes.poll(subscribe.as_mut()).is_pending());
    pair.run();
    pair.lose_driver(SERVER);
    let output = now_or_never(relay.next()).unwrap();
    assert!(
        matches!(output, Some(SessionOutput::Event(Event::Control { .. }))),
        "{output:?}"
    );
    let code = Some(ResetStreamErrorCode::SESSION_CLOSED);
    let output = now_or_never(relay.next()).unwrap();
    assert!(
        matches!(&output, Some(SessionOutput::Event(Event::Cancel { code: of, .. })) if *of == code),
        "{output:?}"
    );
    assert!(now_or_never(relay.next()).is_err());
}

/// `close` is over when the peer knows, not when the session has ended.
#[test]
fn close_waits_for_the_driver() {
    let (mut pair, client, _server) = Pair::new(Version::Draft22, &Config::default());
    let wakes = Arc::new(Wakes::default());
    let mut close = pin!(client.close());
    assert!(wakes.poll(close.as_mut()).is_pending());
    pair.run();
    assert!(wakes.poll(close.as_mut()).is_pending());
    wakes.take();
    pair.lose_driver(CLIENT);
    assert!(wakes.take() > 0);
    assert!(wakes.poll(close).is_ready());
}

/// Whoever has accepted the subscription ends it with PUBLISH_DONE.
#[rstest]
fn a_track_that_is_dropped(#[values(Version::Draft18, Version::Draft22)] version: Version) {
    let (mut pair, client, server) = Pair::new(version, &Config::default());
    let (mut subscription, track) = subscribed(&mut pair, &client, &server);
    drop(track);
    pair.run();
    let item = now_or_never(subscription.next()).unwrap();
    let Some(TrackItem::PublishDone(done)) = item else {
        panic!("{item:?}");
    };
    assert_eq!(
        done.status_code,
        moqp::code::PublishDoneStatusCode::INTERNAL_ERROR
    );
    assert_eq!(done.reason_phrase, "the publisher has stopped");
    assert!(now_or_never(subscription.next()).unwrap().is_none());
}

// ---------------------------------------------------------------------------
// Requests about namespaces

fn name(fields: &[&'static str]) -> TrackNamespace {
    TrackNamespace::new(fields.iter().copied())
}

/// The client has asked for the namespaces with the prefix `a`.
fn namespaces(
    pair: &mut Pair,
    client: &MoQTSession,
    server: &MoQTSession,
) -> (SubscribeNamespaceHandle, NamespacePublishHandle) {
    let wakes = Arc::new(Wakes::default());
    let mut subscribe = pin!(client.subscribe_namespace(SubscribeNamespace::new(name(&["a"]))));
    assert!(wakes.poll(subscribe.as_mut()).is_pending());
    pair.run();
    let publisher = match now_or_never(server.next_request()).unwrap().unwrap() {
        Request::SubscribeNamespace(request) => request.accept(SubscribeNamespaceOk::default()),
        request => panic!("{request:?}"),
    };
    pair.run();
    assert!(wakes.take() > 0);
    let Poll::Ready(subscription) = wakes.poll(subscribe.as_mut()) else {
        panic!("it was accepted");
    };
    (subscription.unwrap(), publisher.unwrap())
}

/// What waits for a slow application does not grow with the number of changes.
#[rstest]
fn an_application_that_does_not_read_namespaces(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
) {
    let (mut pair, client, server) = Pair::new(version, &Config::default());
    let (mut subscription, mut publisher) = namespaces(&mut pair, &client, &server);
    let (b, c) = (name(&["a", "b"]), name(&["a", "c"]));
    for _ in 0..100 {
        publisher.namespace(&b).unwrap();
        publisher.namespace_done(&b).unwrap();
        pair.run();
    }
    publisher.namespace(&c).unwrap();
    pair.run();
    let next = now_or_never(subscription.next()).unwrap();
    assert_eq!(next, Some(NamespaceEvent::Namespace(c)));
    let wakes = Arc::new(Wakes::default());
    let mut next = Box::pin(subscription.next());
    assert!(wakes.poll(next.as_mut()).is_pending());
    publisher.namespace(&b).unwrap();
    assert_eq!(wakes.take(), 0);
    pair.run();
    assert!(wakes.take() > 0);
    let Poll::Ready(event) = wakes.poll(next.as_mut()) else {
        panic!("it is there");
    };
    assert_eq!(event.unwrap(), Some(NamespaceEvent::Namespace(b)));
    drop(next);
    drop((subscription, publisher));
    pair.run();
    pair.assert_empty();
}

/// The new prefix counts from the answer on, also if nobody looks at the answer.
#[rstest]
fn a_prefix_that_changes(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
    #[values(true, false)] waits: bool,
) {
    let (mut pair, client, server) = Pair::new(version, &Config::default());
    let (mut subscription, mut publisher) = namespaces(&mut pair, &client, &server);
    publisher.namespace(&name(&["a", "b"])).unwrap();
    publisher.namespace(&name(&["a", "c"])).unwrap();
    pair.run();
    let params = RequestUpdateParameters::default().with_track_namespace_prefix(name(&["a", "b"]));
    {
        let wakes = Arc::new(Wakes::default());
        let mut update = pin!(subscription.request_update(params));
        assert!(wakes.poll(update.as_mut()).is_pending());
        pair.run();
        let mut updates = publisher.take_updates().unwrap();
        let request = now_or_never(updates.next()).unwrap().unwrap();
        // Not before we have agreed.
        let error = publisher.namespace(&name(&["b"])).unwrap_err();
        assert!(matches!(error, Error::Api(_)), "{error:?}");
        publisher.namespace(&name(&["a", "d"])).unwrap();
        request.accept(RequestUpdateOk::default()).unwrap();
        assert!(publisher.namespace(&name(&["a", "e"])).is_err());
        publisher.namespace(&name(&["a", "b", "x"])).unwrap();
        if waits {
            pair.run();
            assert!(matches!(wakes.poll(update.as_mut()), Poll::Ready(Ok(_))));
        }
    }
    pair.run();
    for expected in [name(&["a", "b"]), name(&["a", "b", "x"])] {
        let next = now_or_never(subscription.next()).unwrap();
        assert_eq!(next, Some(NamespaceEvent::Namespace(expected)));
    }
    publisher.finish().unwrap();
    pair.run();
    assert_eq!(now_or_never(subscription.next()).unwrap(), None);
    drop(subscription);
    pair.run();
    pair.assert_empty();
}

// --- `MoQTSession<Relay>`

/// The server is one.
fn raw_pair(version: Version, config: &Config) -> (Pair, MoQTSession, MoQTSession<mode::Relay>) {
    Pair::with_modes(version, config)
}

fn control(request_id: RequestId, message: ControlMessage) -> Command {
    Command::Control {
        request_id,
        message,
    }
}

#[rstest]
fn a_relay_gets_everything_as_it_comes(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
) {
    let (mut pair, client, relay) = raw_pair(version, &Config::default());
    let wakes = Arc::new(Wakes::default());
    let mut next = Box::pin(relay.next());
    assert!(wakes.poll(next.as_mut()).is_pending());
    let mut subscribe = pin!(client.subscribe(wants("a")));
    assert!(wakes.poll(subscribe.as_mut()).is_pending());
    pair.run();
    assert!(wakes.take() > 0);
    let Poll::Ready(output) = wakes.poll(next.as_mut()) else {
        panic!("there is a request");
    };
    drop(next);
    let Ok(Some(SessionOutput::Event(Event::Control {
        request_id,
        message,
    }))) = output
    else {
        panic!("{output:?}");
    };
    assert!(matches!(message, ControlMessage::Subscribe(_)));
    assert_eq!(relay.try_next(), None);

    let ok = ControlMessage::SubscribeOk(SubscribeOk::default());
    relay.handle_event(control(request_id, ok)).unwrap();
    let data_stream_id = DataStreamId::new(1);
    let begin = TrackItem::BeginSubgroup {
        data_stream_id,
        group: 0,
        subgroup: SubgroupIdFormat::Present(0),
        priority: None,
        options: BeginSubgroupOptions::default(),
    };
    let begin = TrackData::new(request_id, begin);
    relay.handle_write(begin.clone()).unwrap();
    // It knows this stream already.
    assert!(relay.handle_write(begin).is_err());
    pair.run();
    let Poll::Ready(Ok(subscription)) = wakes.poll(subscribe.as_mut()) else {
        panic!("it was accepted");
    };
    // There is room in the stream.
    let output = now_or_never(relay.next()).unwrap().unwrap();
    assert!(
        matches!(output, SessionOutput::Event(Event::FlowControl { .. })),
        "{output:?}"
    );

    drop(subscription);
    pair.run();
    while let Some(output) = relay.try_next() {
        assert!(matches!(output, SessionOutput::Event(_)), "{output:?}");
    }
    // The end is no output, and it stays.
    let _ = Arc::new(Wakes::default()).poll(pin!(client.close()));
    pair.run();
    assert_eq!(now_or_never(relay.next()).unwrap(), None);
    assert_eq!(now_or_never(relay.next()).unwrap(), None);
    let ok = ControlMessage::SubscribeOk(SubscribeOk::default());
    let error = relay.handle_event(control(request_id, ok));
    assert_eq!(error, Err(moqp::Error::Closed));
}

/// The end of a session does not wait for somebody who reads what came before it.
#[rstest]
fn a_relay_that_does_not_read_can_close(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
    #[values(false, true)] by_peer: bool,
) {
    let (mut pair, client, relay) = raw_pair(version, &Config::default());
    let wakes = Arc::new(Wakes::default());
    let names = ["a", "b", "c"];
    let mut waiting = names.map(|name| Box::pin(client.subscribe(wants(name))));
    for subscribe in &mut waiting {
        assert!(wakes.poll(subscribe.as_mut()).is_pending());
    }
    pair.run();
    let mut close = pin!(async {
        if by_peer {
            client.close().await;
        } else {
            relay.close().await;
        }
    });
    assert!(wakes.poll(close.as_mut()).is_pending());
    pair.run();
    for side in [CLIENT, SERVER] {
        let has_ended = pair.sides[side].inner.with(|state| state.has_ended());
        assert!(has_ended, "{side}");
        // The driver has done its work.
        pair.lose_driver(side);
    }
    assert!(wakes.poll(close.as_mut()).is_ready());
    // What was there is not lost.
    let mut names = names.iter();
    while let Some(output) = now_or_never(relay.next()).unwrap() {
        if let SessionOutput::Event(Event::Control { message, .. }) = output {
            let ControlMessage::Subscribe(subscribe) = message else {
                panic!("{message:?}");
            };
            let name = names.next().expect("there were three");
            assert_eq!(subscribe.full_track_name, wants(name).full_track_name);
        }
    }
    assert_eq!(names.next(), None);
    assert_eq!(now_or_never(relay.next()).unwrap(), None);
}

/// Nothing but one item is outside of the core, so the limits of the core count.
#[test]
fn a_relay_that_does_not_read_holds_up_the_peer() {
    let config = Config::default().with_settings(MoQSettings::default().with_buffering_thresholds(
        BufferingThresholds::default().with_per_session_receive(10_000),
    ));
    let (mut pair, client, relay) = raw_pair(Version::Draft22, &config);
    let wakes = Arc::new(Wakes::default());
    let mut publish = pin!(client.publish(PublishRequest::new(wants("a").full_track_name)));
    assert!(wakes.poll(publish.as_mut()).is_pending());
    pair.run();
    let output = relay.try_next();
    let Some(SessionOutput::Event(Event::Control { request_id, .. })) = output else {
        panic!("{output:?}");
    };
    let ok = ControlMessage::PublishOk(Default::default());
    relay.handle_event(control(request_id, ok)).unwrap();
    pair.run();
    let Poll::Ready(Ok(mut track)) = wakes.poll(publish.as_mut()) else {
        panic!("it was accepted");
    };
    let mut stream = now_or_never(begin(&mut track, 0)).unwrap();
    pair.run();
    let mut is_paused = false;
    for id in 0..20 {
        now_or_never(stream.object(header(0, id), zeros(1000))).unwrap();
        for action in pair.sides[CLIENT].inner.with(SessionState::take_actions) {
            if let TransportAction::WriteStreamData {
                stream_id,
                data,
                fin,
            } = action.message
            {
                let written = pair.sides[CLIENT].written.entry(stream_id).or_default();
                written.0 += data.len() as u64;
                let total = written.0;
                pair.input(CLIENT, TransportInput::Written { stream_id, total });
                let stream_id = other(stream_id);
                let input = TransportInput::StreamData {
                    stream_id,
                    data,
                    fin,
                };
                pair.input(SERVER, input);
            }
        }
        for action in pair.sides[SERVER].inner.with(SessionState::take_actions) {
            is_paused |= matches!(
                action.message,
                TransportAction::SetReadable { enabled: false, .. }
            );
        }
    }
    assert!(is_paused, "the peer may send as much as it likes");
    let mut size = 0;
    while let Some(output) = relay.try_next() {
        if let SessionOutput::Data(TrackData {
            item: TrackItem::ObjectPayload { payload, .. },
            ..
        }) = output
        {
            size += payload.len();
        }
    }
    assert_eq!(size, 20_000);
    let actions = pair.sides[SERVER].inner.with(SessionState::take_actions);
    let is_readable = |action: &Timed<_>| {
        matches!(
            action.message,
            TransportAction::SetReadable { enabled: true, .. }
        )
    };
    assert!(actions.iter().any(is_readable), "{actions:?}");
}

/// The relay hears when it can begin a stream that was refused.
#[test]
fn a_relay_learns_that_there_is_room() {
    let config = Config::default().with_settings(
        MoQSettings::default()
            .with_buffering_thresholds(BufferingThresholds::default().with_per_session_send(1000)),
    );
    let (mut pair, client, relay) = raw_pair(Version::Draft22, &config);
    let wakes = Arc::new(Wakes::default());
    let mut subscribe = pin!(client.subscribe(wants("a")));
    assert!(wakes.poll(subscribe.as_mut()).is_pending());
    pair.run();
    let output = relay.try_next();
    let Some(SessionOutput::Event(Event::Control { request_id, .. })) = output else {
        panic!("{output:?}");
    };
    let ok = ControlMessage::SubscribeOk(SubscribeOk::default());
    relay.handle_event(control(request_id, ok)).unwrap();
    pair.run();
    while relay.try_next().is_some() {}

    let write = |item| relay.handle_write(TrackData::new(request_id, item));
    let begin = |group| TrackItem::BeginSubgroup {
        data_stream_id: DataStreamId::new(group),
        group,
        subgroup: SubgroupIdFormat::Present(0),
        priority: None,
        options: BeginSubgroupOptions::default(),
    };
    pair.is_stuck = true;
    write(begin(0)).unwrap();
    pair.run();
    while relay.try_next().is_some() {}
    write(TrackItem::BeginObject {
        data_stream_id: DataStreamId::new(0),
        header: header(0, 0),
        length: 5000,
        at: pair.sides[SERVER].inner.runtime.now(),
    })
    .unwrap();
    write(TrackItem::ObjectPayload {
        data_stream_id: DataStreamId::new(0),
        payload: zeros(5000),
    })
    .unwrap();
    let too_far_behind = Err(MoQPublishError::TooFarBehind.into());
    assert_eq!(write(begin(1)), too_far_behind);
    pair.run();
    let has_room = || {
        let outputs = std::iter::from_fn(|| relay.try_next());
        let is_room = |output: &SessionOutput| *output == SessionOutput::HasRoom;
        outputs.filter(is_room).count()
    };
    // Nobody is told while there is none, whatever else comes in.
    for size in 1_200..1_210 {
        pair.input(SERVER, TransportInput::MaxDatagramSize(Some(size)));
    }
    assert_eq!(write(begin(2)), too_far_behind);
    assert_eq!(has_room(), 0);
    pair.is_stuck = false;
    pair.run();
    assert_eq!(has_room(), 1);
    write(begin(1)).unwrap();
    // Nobody has to be told twice.
    pair.run();
    assert_eq!(has_room(), 0);
}

/// Nobody answers any more, so whoever still waits hears that.
#[rstest]
fn a_relay_session_that_is_dropped(#[values(Version::Draft18, Version::Draft22)] version: Version) {
    let (mut pair, client, relay) = raw_pair(version, &Config::default());
    let wakes = Arc::new(Wakes::default());
    let mut one = pin!(client.subscribe(wants("a")));
    let mut two = pin!(client.subscribe(wants("b")));
    assert!(wakes.poll(one.as_mut()).is_pending());
    assert!(wakes.poll(two.as_mut()).is_pending());
    pair.run();
    drop(relay);
    pair.run();
    for request in [one, two] {
        let Poll::Ready(Err(error)) = wakes.poll(request) else {
            panic!("no answer");
        };
        assert!(matches!(error, Error::Request(_)), "{error:?}");
    }
    let closed = Some(SessionCloseErrorCode::NO_ERROR);
    assert_eq!(pair.sides[SERVER].closed, closed);
}

/// The reader had one output, and the rest was still in the core. Each request gets one answer,
/// in the order of the requests, and what the peer has cancelled gets none.
#[rstest]
fn a_relay_session_that_is_dropped_refuses_in_order(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
    #[values(None, Some(0), Some(1))] cancelled: Option<usize>,
) {
    let (mut pair, client, relay) = raw_pair(version, &Config::default());
    let wakes = Arc::new(Wakes::default());
    let mut publish = pin!(client.publish(PublishRequest::new(wants("p").full_track_name)));
    assert!(wakes.poll(publish.as_mut()).is_pending());
    let mut subscribes = ["a", "b"].map(|name| Some(Box::pin(client.subscribe(wants(name)))));
    for subscribe in subscribes.iter_mut().flatten() {
        assert!(wakes.poll(subscribe.as_mut()).is_pending());
    }
    pair.run();
    // The PUBLISH was there first. Now `a` is the next output, and `b` is in the core.
    assert!(matches!(
        relay.try_next(),
        Some(SessionOutput::Event(Event::Control {
            message: ControlMessage::Publish(_),
            ..
        }))
    ));
    if let Some(cancelled) = cancelled {
        subscribes[cancelled] = None;
        pair.run();
    }
    drop(relay);
    pair.run();

    // Whoever has read a request had to answer it. So the PUBLISH ends with the session.
    let mut refused = 0;
    for subscribe in subscribes.iter_mut().flatten() {
        let Poll::Ready(Err(Error::Request(error))) = wakes.poll(subscribe.as_mut()) else {
            panic!("no answer");
        };
        assert_eq!(error.error_code, RequestErrorCode::GOING_AWAY);
        refused += 1;
    }
    let refusals = &pair.sides[SERVER].refusals;
    assert_eq!(refusals.len(), refused, "{refusals:?}");
    assert!(refusals.is_sorted(), "{refusals:?}");
    assert!(pair.sides[SERVER].inner.with(|state| state.is_abandoned()));
}

/// A request that comes after the drop is not for this relay any more: its peer should go.
#[rstest]
fn a_request_after_the_drop(#[values(Version::Draft18, Version::Draft22)] version: Version) {
    let (mut pair, client, relay) = raw_pair(version, &Config::default());
    let wakes = Arc::new(Wakes::default());
    // It keeps the session open.
    let mut publish = pin!(client.publish(PublishRequest::new(wants("p").full_track_name)));
    assert!(wakes.poll(publish.as_mut()).is_pending());
    pair.run();
    assert!(relay.try_next().is_some());
    drop(relay);
    pair.run();
    let mut subscribe = pin!(client.subscribe(wants("a")));
    assert!(wakes.poll(subscribe.as_mut()).is_pending());
    pair.run();
    let Poll::Ready(Err(Error::Request(error))) = wakes.poll(subscribe.as_mut()) else {
        panic!("no answer");
    };
    assert_eq!(error.error_code, RequestErrorCode::GOING_AWAY);
    assert_eq!(pair.sides[SERVER].closed, None);
}

/// Nobody reads the data any more, so its track is cancelled. With nothing else open, the session
/// closes at once.
#[rstest]
fn a_relay_session_that_is_dropped_with_data(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
) {
    let (mut pair, client, relay) = raw_pair(version, &Config::default());
    let wakes = Arc::new(Wakes::default());
    let mut publish = pin!(client.publish(PublishRequest::new(wants("a").full_track_name)));
    assert!(wakes.poll(publish.as_mut()).is_pending());
    pair.run();
    let Some(SessionOutput::Event(Event::Control { request_id, .. })) = relay.try_next() else {
        panic!("there is a request");
    };
    let ok = ControlMessage::PublishOk(Default::default());
    relay.handle_event(control(request_id, ok)).unwrap();
    pair.run();
    let Poll::Ready(Ok(mut track)) = wakes.poll(publish.as_mut()) else {
        panic!("it was accepted");
    };
    let mut stream = now_or_never(begin(&mut track, 0)).unwrap();
    pair.run();
    now_or_never(stream.object(header(0, 0), zeros(1000))).unwrap();
    now_or_never(stream.object(header(0, 1), zeros(1000))).unwrap();
    pair.run();
    drop(relay);
    pair.run();
    let mut updates = track.take_updates().unwrap();
    assert!(now_or_never(updates.next()).unwrap().is_none());
    let error = now_or_never(stream.object(header(0, 2), zeros(1))).unwrap_err();
    assert!(
        matches!(error, Error::DeliveryCancelled(_) | Error::Closed { .. }),
        "{error:?}"
    );
    let closed = Some(SessionCloseErrorCode::NO_ERROR);
    assert_eq!(pair.sides[SERVER].closed, closed);
}

// --- Whom the session wakes

/// The waker of a task that looks at the session, as the code of a runtime may.
struct Careful {
    inner: Arc<MoQTSessionRef>,
    was_locked: Arc<AtomicBool>,
}

impl Careful {
    fn check(&self) {
        self.was_locked
            .fetch_or(self.inner.is_locked(), Ordering::Relaxed);
    }
}

impl Wake for Careful {
    fn wake(self: Arc<Self>) {
        self.check();
    }
}

/// The last trace of a task is often its waker, so its future is dropped with it.
impl Drop for Careful {
    fn drop(&mut self) {
        self.check();
    }
}

/// What happens to those who wait.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Turn {
    /// What they wait for comes.
    Comes,
    /// Another task takes their place.
    Replaced,
    /// Their futures are gone, and then the handles go.
    Dropped,
    /// The session ends.
    Ends,
}

/// Wakers run code of the runtime, both when they are woken and when they are dropped. If that
/// uses the session, the session must not be locked.
#[rstest]
fn nobody_is_woken_under_the_lock(
    #[values(Turn::Comes, Turn::Replaced, Turn::Dropped, Turn::Ends)] turn: Turn,
) {
    let (mut pair, client, server) = Pair::new(Version::Draft22, &Config::default());
    let (mut subscription, mut track) = subscribed(&mut pair, &client, &server);
    let mut stream = write_too_much(&mut pair, &mut track);
    let _ = received(&mut subscription);

    let was_locked = Arc::new(AtomicBool::new(false));
    let careful = |side: usize| {
        let inner = pair.sides[side].inner.clone();
        let was_locked = was_locked.clone();
        Waker::from(Arc::new(Careful { inner, was_locked }))
    };
    fn wait<F: Future>(future: Pin<&mut F>, waker: Waker) {
        assert!(future.poll(&mut Context::from_waker(&waker)).is_pending());
    }
    {
        let mut updates = track.take_updates().unwrap();
        let mut answer = pin!(client.subscribe(wants("b")));
        let mut item = pin!(subscription.next());
        let mut update = pin!(updates.next());
        let mut write = pin!(stream.object(header(0, 2), zeros(1)));
        let mut event = pin!(client.next_event());
        for _ in 0..if turn == Turn::Replaced { 2 } else { 1 } {
            wait(answer.as_mut(), careful(CLIENT));
            wait(item.as_mut(), careful(CLIENT));
            wait(event.as_mut(), careful(CLIENT));
            wait(update.as_mut(), careful(SERVER));
            wait(write.as_mut(), careful(SERVER));
            for side in [CLIENT, SERVER] {
                let waker = careful(side);
                let inner = &pair.sides[side].inner;
                inner.with(|state| state.set_driver(&Context::from_waker(&waker)));
            }
        }
        match turn {
            Turn::Comes => {
                pair.is_stuck = false;
                pair.run();
            }
            Turn::Ends => {
                pair.lose_driver(CLIENT);
                pair.lose_driver(SERVER);
            }
            Turn::Replaced | Turn::Dropped => {}
        }
    }
    drop((stream, track, subscription));
    drop((client, server));
    assert!(!was_locked.load(Ordering::Relaxed));
}
